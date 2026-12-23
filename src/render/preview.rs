//! `--open` 本地只读可视化预览（DESIGN.md §6.1.5 / P15f）。
//!
//! 目录布局：`<数据目录>/preview/<account_hash>/`；最终目录
//! `<message_id>-<server_id_hash>/`；临时 `.tmp-<key>-<pid>-<nonce>/`；备份
//! `.old-<key>-<nonce>/`；锁 `.locks/<key>.lock`（持久零字节文件，OS 级排他锁）。
//!
//! 外壳 `index.html` 是受信任页面（全部动态文本 HTML 转义，普通附件 fail-closed）；
//! 正文 `body.html` 是经 DOM allowlist 净化后的原 HTML（或纯文本转义 `<pre>`），由
//! `<iframe id="mail-body" sandbox="" ...>` 隔离，两份文件各带严格 CSP。

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use base64::Engine;
use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::render::{html_escape, sanitize_inline, sanitize_multiline, stable_hash, ReadContent};
use crate::secure_fs;
use crate::store::StoredAttachment;

pub const PREVIEW_RETENTION_DAYS: u64 = 7;
pub const PREVIEW_LOCK_TIMEOUT_SECS: u64 = 30;
pub const PREVIEW_LOCK_POLL_MS: u64 = 100;
pub const PREVIEW_MARKER_FILE: &str = ".eas-cli-preview.json";
pub const PREVIEW_TOOL: &str = "eas-cli-preview";
pub const PREVIEW_MARKER_VERSION: u32 = 1;

pub const MAX_INLINE_IMAGE_COUNT: usize = 100;
pub const MAX_INLINE_IMAGE_BYTES: usize = 10 * 1024 * 1024;
pub const MAX_INLINE_IMAGE_TOTAL_BYTES: usize = 50 * 1024 * 1024;
pub const PREVIEW_OPENABLE_EXTS: [&str; 5] = ["png", "jpg", "jpeg", "gif", "webp"];

pub const SHELL_CSP: &str = "default-src 'none'; img-src data:; style-src 'unsafe-inline'; \
script-src 'none'; base-uri 'none'; form-action 'none'; object-src 'none'; \
connect-src 'none'; frame-src file:";
pub const BODY_CSP: &str = "default-src 'none'; img-src data:; style-src 'unsafe-inline'; \
script-src 'none'; base-uri 'none'; form-action 'none'; object-src 'none'; \
connect-src 'none'; frame-src 'none'";
pub const BODY_CSP_ALLOW_REMOTE: &str = "default-src 'none'; img-src data: https:; \
style-src 'unsafe-inline'; script-src 'none'; base-uri 'none'; form-action 'none'; \
object-src 'none'; connect-src 'none'; frame-src 'none'";

pub const IFRAME_TAG: &str =
    r#"<iframe id="mail-body" sandbox="" src="body.html" title="邮件正文"></iframe>"#;

/// 内嵌图片字节取回回调（生产走 ItemOperations，测试可注入）。
pub type AttachmentFetcher<'a> = dyn Fn(&StoredAttachment) -> Result<Vec<u8>> + 'a;

const HEARTBEAT_NOTE: &str = "自动生成的本地只读预览页；脚本/外部资源默认阻止。";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PreviewMarker {
    pub version: u32,
    pub tool: String,
    pub account_hash: String,
    pub folder_id: i64,
    pub message_id: i64,
    pub server_id: String,
    pub server_id_hash: String,
    pub created_at: String,
}

#[derive(Clone)]
pub struct PreviewRequest<'a> {
    pub content: &'a ReadContent,
    pub data_dir: &'a Path,
    pub account_email: &'a str,
    pub allow_remote: bool,
    /// 非本地内嵌图片的取回回调（测试注入 mock；生产走 ItemOperations）。
    pub fetch_attachment: Option<&'a AttachmentFetcher<'a>>,
    /// 测试注入当前时间（可选）。
    pub now: Option<chrono::DateTime<chrono::Utc>>,
}

#[derive(Debug, Clone)]
pub struct PreviewResult {
    pub index_path: PathBuf,
    #[allow(dead_code)]
    pub key: String,
    #[allow(dead_code)]
    pub warnings: Vec<String>,
    #[allow(dead_code)]
    pub remote_blocked: usize,
}

/// 生成预览页（包含启动清理、持锁、临时目录构建、原子替换）。
pub fn generate_preview(request: &PreviewRequest<'_>) -> Result<PreviewResult> {
    let content = request.content;
    let now = request.now.unwrap_or_else(chrono::Utc::now);
    let data_dir = std::path::absolute(request.data_dir).map_err(|err| {
        Error::Io(std::io::Error::new(
            err.kind(),
            format!(
                "failed to resolve preview data directory {}: {err}",
                request.data_dir.display()
            ),
        ))
    })?;

    let account_hash = stable_hash(request.account_email);
    let server_id_hash = stable_hash(&content.message.server_id);
    let key = format!("{}-{}", content.message.id, server_id_hash);

    let preview_root = data_dir.join("preview");
    ensure_private_directory(&preview_root)?;
    let account_dir = preview_root.join(&account_hash);
    ensure_private_directory(&account_dir)?;
    let locks_dir = account_dir.join(".locks");
    ensure_private_directory(&locks_dir)?;

    let mut warnings = content.warnings.clone();
    match cleanup_previews(&account_dir, &account_hash, now) {
        Ok(cleanup_warnings) => {
            for warning in cleanup_warnings {
                push_warning_unique(&mut warnings, &warning);
            }
        }
        Err(err) => push_warning_unique(&mut warnings, &format!("preview cleanup skipped: {err}")),
    }

    let _lock = PreviewLock::acquire(
        &locks_dir,
        &key,
        Duration::from_secs(PREVIEW_LOCK_TIMEOUT_SECS),
        Duration::from_millis(PREVIEW_LOCK_POLL_MS),
    )?;

    let final_dir = account_dir.join(&key);
    reject_if_link_like(&final_dir)?;

    let nonce = fresh_nonce();
    let temp_name = format!(".tmp-{key}-{}-{nonce}", std::process::id());
    let temp_dir = account_dir.join(&temp_name);
    reject_if_link_like(&temp_dir)?;
    if temp_dir.exists() {
        return Err(Error::Io(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!(
                "preview temp directory already exists: {}",
                temp_dir.display()
            ),
        )));
    }
    secure_fs::create_private_dir(&temp_dir).map_err(|err| {
        Error::Io(std::io::Error::new(
            err.kind(),
            format!(
                "failed to create preview temp directory {}: {err}",
                temp_dir.display()
            ),
        ))
    })?;

    let build_result = (|| -> Result<(usize, Vec<String>)> {
        let mut resolver = InlineResolver::new(content, request.fetch_attachment);
        let (body_fragment, styles, remote_blocked) = if let Some(html) = content.body_html() {
            let mut sanitizer = HtmlSanitizer::new(request.allow_remote, &mut resolver);
            let sanitized = sanitizer.sanitize(html);
            (
                sanitized.fragment,
                sanitized.styles,
                sanitized.remote_blocked,
            )
        } else {
            let text = content.body_text().unwrap_or("");
            (
                format!("<pre>{}</pre>", html_escape(&sanitize_multiline(text))),
                Vec::new(),
                0usize,
            )
        };
        // 先收集内嵌图片解析 warnings，确保它们进入首页头栏。
        for warning in resolver.take_warnings() {
            push_warning_unique(&mut warnings, &warning);
        }
        let body_html = build_body_document(&body_fragment, &styles, request.allow_remote);
        secure_fs::write_private_file(&temp_dir.join("body.html"), body_html.as_bytes())?;

        let mut written_attachments = Vec::new();
        for entry in &content.attachments {
            if entry.source != crate::render::AttachmentSource::SmimeInner {
                continue;
            }
            let number = entry
                .index
                .map(|index| index + 1)
                .unwrap_or(written_attachments.len() + 1);
            let openable_ext = inner_openable_extension(entry);
            let stored_name = match &openable_ext {
                Some(ext) => format!("attachment-{number}.{ext}"),
                None => format!("attachment-{number}.bin"),
            };
            let data = entry.data.as_deref().unwrap_or(&[]);
            secure_fs::write_private_file(&temp_dir.join(&stored_name), data)?;
            written_attachments.push(WrittenAttachment {
                entry,
                stored_name,
                openable: openable_ext.is_some(),
            });
        }

        let index_html = build_index_document(
            content,
            &written_attachments,
            &warnings,
            remote_blocked,
            request.allow_remote,
            &final_dir,
        );
        secure_fs::write_private_file(&temp_dir.join("index.html"), index_html.as_bytes())?;

        let marker = PreviewMarker {
            version: PREVIEW_MARKER_VERSION,
            tool: PREVIEW_TOOL.to_string(),
            account_hash: account_hash.clone(),
            folder_id: content.folder_id,
            message_id: content.message.id,
            server_id: content.message.server_id.clone(),
            server_id_hash: server_id_hash.clone(),
            created_at: now.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        };
        let marker_bytes = serde_json::to_vec_pretty(&marker)
            .map_err(|err| Error::Config(format!("failed to serialize preview marker: {err}")))?;
        secure_fs::write_private_file(&temp_dir.join(PREVIEW_MARKER_FILE), &marker_bytes)?;
        validate_marker_in_dir(&temp_dir, &account_hash, &key)?;

        Ok((remote_blocked, warnings.clone()))
    })();

    let (remote_blocked, mut all_warnings) = match build_result {
        Ok(result) => result,
        Err(err) => {
            let _ = remove_dir_tree(&temp_dir);
            return Err(err);
        }
    };

    // 替换协议：final 存在则先 rename 到 .old-*；temp rename 为 final；失败还原。
    let old_name = format!(".old-{key}-{nonce}");
    let old_dir = account_dir.join(&old_name);
    reject_if_link_like(&old_dir)?;
    let final_exists = match fs::symlink_metadata(&final_dir) {
        Ok(meta) => {
            if is_link_like(&meta) {
                let _ = remove_dir_tree(&temp_dir);
                return Err(Error::Config(format!(
                    "preview directory {} is a symlink/junction/reparse point; refusing to replace",
                    final_dir.display()
                )));
            }
            if !meta.is_dir() {
                let _ = remove_dir_tree(&temp_dir);
                return Err(Error::Config(format!(
                    "preview path {} exists but is not a directory",
                    final_dir.display()
                )));
            }
            true
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
        Err(err) => {
            let _ = remove_dir_tree(&temp_dir);
            return Err(err.into());
        }
    };

    if final_exists {
        fs::rename(&final_dir, &old_dir).map_err(|err| {
            let _ = remove_dir_tree(&temp_dir);
            Error::Io(std::io::Error::new(
                err.kind(),
                format!(
                    "failed to move existing preview {} to backup: {err}",
                    final_dir.display()
                ),
            ))
        })?;
    }
    if let Err(err) = fs::rename(&temp_dir, &final_dir) {
        // 第二步失败：尝试还原旧预览并删除临时目录；还原也失败时保留 .old-* 供启动清理。
        let mut restore_note = String::new();
        if final_exists {
            match fs::rename(&old_dir, &final_dir) {
                Ok(()) => {}
                Err(restore_err) => {
                    restore_note = format!(
                        "; failed to restore previous preview from {}: {restore_err}",
                        old_dir.display()
                    );
                }
            }
        }
        let _ = remove_dir_tree(&temp_dir);
        return Err(Error::Io(std::io::Error::new(
            err.kind(),
            format!(
                "failed to publish preview directory {}: {err}{restore_note}",
                final_dir.display()
            ),
        )));
    }
    if final_exists {
        if let Err(err) = remove_dir_tree(&old_dir) {
            push_warning_unique_to(
                &mut all_warnings,
                &format!(
                    "failed to remove preview backup {}: {err}",
                    old_dir.display()
                ),
            );
        }
    }

    Ok(PreviewResult {
        index_path: final_dir.join("index.html"),
        key,
        warnings: all_warnings,
        remote_blocked,
    })
}

struct WrittenAttachment<'a> {
    entry: &'a crate::render::AttachmentEntry,
    stored_name: String,
    openable: bool,
}

// ---------------------------------------------------------------------------
// 浏览器启动
// ---------------------------------------------------------------------------

#[allow(dead_code)]
pub trait BrowserLauncher {
    fn launch(&self, index_path: &Path) -> Result<()>;
}

#[allow(dead_code)]
pub struct SystemLauncher;

impl BrowserLauncher for SystemLauncher {
    fn launch(&self, index_path: &Path) -> Result<()> {
        system_launch(index_path)
    }
}

/// 注入 launcher 调用；返回是否成功启动。
#[allow(dead_code)]
pub fn launch_with_launcher(index_path: &Path, launcher: &dyn BrowserLauncher) -> bool {
    launcher.launch(index_path).is_ok()
}

pub fn system_launch(index_path: &Path) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        let status = std::process::Command::new("open")
            .arg(index_path)
            .status()
            .map_err(|err| {
                Error::Io(std::io::Error::new(
                    err.kind(),
                    format!("failed to launch browser with `open`: {err}"),
                ))
            })?;
        if status.success() {
            Ok(())
        } else {
            Err(Error::Config(format!(
                "`open` exited with status {status} for {}",
                index_path.display()
            )))
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::UI::Shell::ShellExecuteW;
        let verb: Vec<u16> = "open\0".encode_utf16().collect();
        let file: Vec<u16> = index_path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let result = unsafe {
            ShellExecuteW(
                0,
                verb.as_ptr(),
                file.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                1,
            )
        };
        if result > 32 {
            Ok(())
        } else {
            Err(Error::Config(format!(
                "ShellExecuteW failed for {} (code {result})",
                index_path.display()
            )))
        }
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let status = std::process::Command::new("xdg-open")
            .arg(index_path)
            .status()
            .map_err(|err| {
                Error::Io(std::io::Error::new(
                    err.kind(),
                    format!("failed to launch browser with `xdg-open`: {err}"),
                ))
            })?;
        if status.success() {
            Ok(())
        } else {
            Err(Error::Config(format!(
                "`xdg-open` exited with status {status} for {}",
                index_path.display()
            )))
        }
    }
}

// ---------------------------------------------------------------------------
// 锁与生命周期
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub struct PreviewLock {
    file: File,
    #[allow(dead_code)]
    path: PathBuf,
}

impl PreviewLock {
    pub fn acquire(
        locks_dir: &Path,
        key: &str,
        timeout: Duration,
        poll_interval: Duration,
    ) -> Result<Self> {
        ensure_private_directory(locks_dir)?;
        let path = locks_dir.join(format!("{key}.lock"));
        let file = open_lock_file(&path)?;
        let deadline = Instant::now() + timeout;
        loop {
            match file.try_lock() {
                Ok(()) => {
                    return Ok(Self { file, path });
                }
                Err(_) => {
                    if Instant::now() >= deadline {
                        return Err(Error::Io(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            format!(
                                "timed out waiting for preview lock {} after {}s",
                                path.display(),
                                timeout.as_secs()
                            ),
                        )));
                    }
                    std::thread::sleep(
                        poll_interval
                            .min(Duration::from_millis(100))
                            .max(Duration::from_millis(10)),
                    );
                }
            }
        }
    }

    fn try_acquire(locks_dir: &Path, key: &str) -> Result<Option<Self>> {
        ensure_private_directory(locks_dir)?;
        let path = locks_dir.join(format!("{key}.lock"));
        let file = open_lock_file(&path)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(Self { file, path })),
            Err(_) => Ok(None),
        }
    }
}

impl Drop for PreviewLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

fn open_lock_file(path: &Path) -> Result<File> {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if is_link_like(&meta) {
            return Err(Error::Config(format!(
                "preview lock path {} is a symlink/junction/reparse point",
                path.display()
            )));
        }
        if meta.is_dir() {
            return Err(Error::Config(format!(
                "preview lock path {} is a directory",
                path.display()
            )));
        }
    }
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let file = options.open(path).map_err(|err| {
        Error::Io(std::io::Error::new(
            err.kind(),
            format!("failed to open preview lock file {}: {err}", path.display()),
        ))
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    #[cfg(windows)]
    {
        let _ = secure_fs::tighten_file_permissions(path);
    }
    let meta = file.metadata()?;
    if meta.len() != 0 {
        // 锁文件应为零字节；不截断已有内容（避免破坏其它进程），此处容忍。
    }
    Ok(file)
}

fn fresh_nonce() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as u64)
        .unwrap_or(0);
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{nanos:016x}{counter:08x}")
}

fn parse_final_key(name: &str) -> Option<(i64, String)> {
    let mut parts = name.split('-');
    let id = parts.next()?;
    let hash = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    if id.is_empty() || !id.chars().all(|ch| ch.is_ascii_digit()) {
        return None;
    }
    if hash.len() != 16 || !hash.chars().all(|ch| ch.is_ascii_hexdigit()) {
        return None;
    }
    Some((id.parse().ok()?, hash.to_string()))
}

fn parse_tmp_name(name: &str) -> Option<String> {
    let rest = name.strip_prefix(".tmp-")?;
    let parts: Vec<&str> = rest.splitn(4, '-').collect();
    if parts.len() != 4 {
        return None;
    }
    let (id, hash, pid, nonce) = (parts[0], parts[1], parts[2], parts[3]);
    if id.is_empty()
        || !id.chars().all(|ch| ch.is_ascii_digit())
        || hash.len() != 16
        || !hash.chars().all(|ch| ch.is_ascii_hexdigit())
        || pid.is_empty()
        || !pid.chars().all(|ch| ch.is_ascii_digit())
        || nonce.is_empty()
        || !nonce
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
    {
        return None;
    }
    Some(format!("{id}-{hash}"))
}

fn parse_old_name(name: &str) -> Option<String> {
    let rest = name.strip_prefix(".old-")?;
    let parts: Vec<&str> = rest.splitn(3, '-').collect();
    if parts.len() != 3 {
        return None;
    }
    let (id, hash, nonce) = (parts[0], parts[1], parts[2]);
    if id.is_empty()
        || !id.chars().all(|ch| ch.is_ascii_digit())
        || hash.len() != 16
        || !hash.chars().all(|ch| ch.is_ascii_hexdigit())
        || nonce.is_empty()
        || !nonce
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
    {
        return None;
    }
    Some(format!("{id}-{hash}"))
}

/// 启动清理：处理 `.tmp-*`、`.old-*` 与超过保留期的最终目录；先 try_lock，拿不到跳过。
pub fn cleanup_previews(
    account_dir: &Path,
    account_hash: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<Vec<String>> {
    cleanup_previews_at(account_dir, account_hash, now)
}

fn cleanup_previews_at(
    account_dir: &Path,
    account_hash: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<Vec<String>> {
    let mut warnings = Vec::new();
    let locks_dir = account_dir.join(".locks");
    match fs::symlink_metadata(account_dir) {
        Ok(meta) => {
            if is_link_like(&meta) {
                return Err(Error::Config(format!(
                    "preview account directory {} is a symlink/junction/reparse point",
                    account_dir.display()
                )));
            }
            if !meta.is_dir() {
                return Err(Error::Config(format!(
                    "preview account path {} is not a directory",
                    account_dir.display()
                )));
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(warnings),
        Err(err) => return Err(err.into()),
    }
    ensure_private_directory(&locks_dir)?;
    let entries = match fs::read_dir(account_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(warnings),
        Err(err) => return Err(err.into()),
    };
    let mut names: Vec<String> = Vec::new();
    for entry in entries {
        let Ok(entry) = entry else { continue };
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == ".locks" || name == "." || name == ".." {
            continue;
        }
        names.push(name);
    }
    names.sort();
    for name in names {
        let path = account_dir.join(&name);
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if is_link_like(&meta) || !meta.is_dir() {
            continue;
        }
        if let Some(key) = parse_tmp_name(&name) {
            let Some(_lock) = PreviewLock::try_acquire(&locks_dir, &key)? else {
                continue;
            };
            // 锁内复核条目仍存在且名称格式一致。
            let Ok(recheck) = fs::symlink_metadata(&path) else {
                continue;
            };
            if is_link_like(&recheck)
                || !recheck.is_dir()
                || parse_tmp_name(&name).as_deref() != Some(key.as_str())
            {
                continue;
            }
            if let Err(err) = remove_dir_tree(&path) {
                push_warning_unique_to(
                    &mut warnings,
                    &format!(
                        "failed to remove leftover preview temp {}: {err}",
                        path.display()
                    ),
                );
            }
            continue;
        }
        if let Some(key) = parse_old_name(&name) {
            let Some(_lock) = PreviewLock::try_acquire(&locks_dir, &key)? else {
                continue;
            };
            let Ok(recheck) = fs::symlink_metadata(&path) else {
                continue;
            };
            if is_link_like(&recheck)
                || !recheck.is_dir()
                || parse_old_name(&name).as_deref() != Some(key.as_str())
            {
                continue;
            }
            if !marker_matches_key(&path, account_hash, &key) {
                continue;
            }
            let final_dir = account_dir.join(&key);
            match fs::symlink_metadata(&final_dir) {
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    if let Err(err) = fs::rename(&path, &final_dir) {
                        push_warning_unique_to(
                            &mut warnings,
                            &format!("failed to restore preview backup {}: {err}", path.display()),
                        );
                    }
                }
                Ok(_) => {
                    if let Err(err) = remove_dir_tree(&path) {
                        push_warning_unique_to(
                            &mut warnings,
                            &format!("failed to remove preview backup {}: {err}", path.display()),
                        );
                    }
                }
                Err(_) => {}
            }
            continue;
        }
        if let Some((message_id, _hash)) = parse_final_key(&name) {
            let marker = match read_valid_marker(&path, account_hash, &name, message_id) {
                Some(marker) => marker,
                None => continue,
            };
            let Ok(created) = chrono::DateTime::parse_from_rfc3339(&marker.created_at) else {
                continue;
            };
            let age = now.signed_duration_since(created.with_timezone(&chrono::Utc));
            if age < chrono::Duration::days(PREVIEW_RETENTION_DAYS as i64) {
                continue;
            }
            let Some(_lock) = PreviewLock::try_acquire(&locks_dir, &name)? else {
                continue;
            };
            // 锁内复核 marker 与目录仍在。
            if read_valid_marker(&path, account_hash, &name, message_id).is_none() {
                continue;
            }
            if let Err(err) = remove_dir_tree(&path) {
                push_warning_unique_to(
                    &mut warnings,
                    &format!("failed to remove expired preview {}: {err}", path.display()),
                );
            }
        }
    }
    Ok(warnings)
}

fn marker_matches_key(dir: &Path, account_hash: &str, key: &str) -> bool {
    let Some((message_id, _hash)) = parse_final_key(key) else {
        return false;
    };
    read_valid_marker(dir, account_hash, key, message_id).is_some()
}

fn read_valid_marker(
    dir: &Path,
    account_hash: &str,
    key: &str,
    expected_message_id: i64,
) -> Option<PreviewMarker> {
    let (message_id, server_id_hash) = parse_final_key(key)?;
    if message_id != expected_message_id {
        return None;
    }
    let marker_path = dir.join(PREVIEW_MARKER_FILE);
    let meta = fs::symlink_metadata(&marker_path).ok()?;
    if is_link_like(&meta) || !meta.is_file() {
        return None;
    }
    let bytes = fs::read(&marker_path).ok()?;
    let marker: PreviewMarker = serde_json::from_slice(&bytes).ok()?;
    if marker.version != PREVIEW_MARKER_VERSION
        || marker.tool != PREVIEW_TOOL
        || marker.account_hash != account_hash
        || marker.message_id != message_id
        || marker.server_id_hash != server_id_hash
        || stable_hash(&marker.server_id) != server_id_hash
    {
        return None;
    }
    Some(marker)
}

fn validate_marker_in_dir(dir: &Path, account_hash: &str, key: &str) -> Result<()> {
    let Some((message_id, _)) = parse_final_key(key) else {
        return Err(Error::Config(format!("invalid preview key {key}")));
    };
    if read_valid_marker(dir, account_hash, key, message_id).is_none() {
        return Err(Error::Config(format!(
            "preview marker in {} is missing or does not match directory",
            dir.display()
        )));
    }
    Ok(())
}

fn ensure_private_directory(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if is_link_like(&meta) {
                return Err(Error::Config(format!(
                    "preview path {} is a symlink/junction/reparse point",
                    path.display()
                )));
            }
            if !meta.is_dir() {
                return Err(Error::Config(format!(
                    "preview path {} exists but is not a directory",
                    path.display()
                )));
            }
            secure_fs::tighten_dir_permissions(path)?;
            Ok(())
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            if let Some(parent) = path.parent() {
                if !parent.as_os_str().is_empty() && !parent.exists() {
                    fs::create_dir_all(parent)?;
                }
            }
            match secure_fs::create_private_dir(path) {
                Ok(()) => Ok(()),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                    ensure_private_directory(path)
                }
                Err(err) => Err(Error::Io(std::io::Error::new(
                    err.kind(),
                    format!(
                        "failed to create private directory {}: {err}",
                        path.display()
                    ),
                ))),
            }
        }
        Err(err) => Err(err.into()),
    }
}

fn reject_if_link_like(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if is_link_like(&meta) => Err(Error::Config(format!(
            "preview path {} is a symlink/junction/reparse point",
            path.display()
        ))),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
    }
}

fn is_link_like(meta: &fs::Metadata) -> bool {
    let link_like = meta.file_type().is_symlink();
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        return link_like || meta.file_attributes() & 0x400 != 0;
    }
    #[cfg(not(windows))]
    {
        link_like
    }
}

fn remove_dir_tree(path: &Path) -> std::io::Result<()> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    if is_link_like(&meta) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("refusing to traverse link-like path {}", path.display()),
        ));
    }
    if meta.is_dir() {
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            let child = entry.path();
            let child_meta = fs::symlink_metadata(&child)?;
            if is_link_like(&child_meta) {
                // 只移除链接本身，不跟随。
                if child_meta.is_dir() {
                    let _ = fs::remove_dir(&child);
                } else {
                    let _ = fs::remove_file(&child);
                }
            } else if child_meta.is_dir() {
                remove_dir_tree(&child)?;
            } else {
                fs::remove_file(&child)?;
            }
        }
        fs::remove_dir(path)
    } else {
        fs::remove_file(path)
    }
}

// ---------------------------------------------------------------------------
// 内嵌图片解析与上限
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RasterKind {
    Png,
    Jpeg,
    Gif,
    Webp,
}

impl RasterKind {
    fn from_magic(bytes: &[u8]) -> Option<Self> {
        if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
            return Some(Self::Png);
        }
        if bytes.starts_with(b"\xff\xd8\xff") {
            return Some(Self::Jpeg);
        }
        if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
            return Some(Self::Gif);
        }
        if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
            return Some(Self::Webp);
        }
        None
    }

    fn mime(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::Gif => "image/gif",
            Self::Webp => "image/webp",
        }
    }

    fn allowed_exts(self) -> &'static [&'static str] {
        match self {
            Self::Png => &["png"],
            Self::Jpeg => &["jpg", "jpeg"],
            Self::Gif => &["gif"],
            Self::Webp => &["webp"],
        }
    }

    fn mime_matches(self, mime: &str) -> bool {
        let normalized = normalize_mime(mime);
        match self {
            Self::Jpeg => normalized == "image/jpeg" || normalized == "image/jpg",
            other => normalized == other.mime(),
        }
    }
}

fn normalize_mime(raw: &str) -> String {
    raw.split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

fn normalize_extension(filename: &str) -> Option<String> {
    let base = filename.rsplit(['/', '\\']).next().unwrap_or(filename);
    let (_, ext) = base.rsplit_once('.')?;
    let ext = ext.trim().to_ascii_lowercase();
    if ext.is_empty() {
        None
    } else {
        Some(ext)
    }
}

fn inner_openable_extension(entry: &crate::render::AttachmentEntry) -> Option<String> {
    let filename = entry.inner_filename.as_deref()?;
    let ext = normalize_extension(filename)?;
    if !PREVIEW_OPENABLE_EXTS.contains(&ext.as_str()) {
        return None;
    }
    let mime = entry.mime.as_deref()?;
    let data = entry.data.as_deref()?;
    let kind = RasterKind::from_magic(data)?;
    if !kind.mime_matches(mime) {
        return None;
    }
    if !kind.allowed_exts().contains(&ext.as_str()) {
        return None;
    }
    Some(ext)
}

#[derive(Debug, Clone)]
struct ResolvedCid {
    data_uri: Option<String>,
    name: Option<String>,
    found: bool,
}

struct InlineResolver<'a> {
    content: &'a ReadContent,
    fetch_attachment: Option<&'a AttachmentFetcher<'a>>,
    warnings: Vec<String>,
    cache: HashMap<String, ResolvedCid>,
    unique_count: usize,
    committed_total: usize,
    estimated_total: usize,
}

impl<'a> InlineResolver<'a> {
    fn new(content: &'a ReadContent, fetch_attachment: Option<&'a AttachmentFetcher<'a>>) -> Self {
        Self {
            content,
            fetch_attachment,
            warnings: Vec::new(),
            cache: HashMap::new(),
            unique_count: 0,
            committed_total: 0,
            estimated_total: 0,
        }
    }

    fn take_warnings(&mut self) -> Vec<String> {
        std::mem::take(&mut self.warnings)
    }

    fn resolve(&mut self, raw_cid: &str) -> ResolvedCid {
        let Some(cid) = crate::html_doc::normalize_content_id(raw_cid) else {
            self.push_warning(
                "inline image has an empty Content-ID; showing placeholder".to_string(),
            );
            return ResolvedCid {
                data_uri: None,
                name: None,
                found: false,
            };
        };
        let key = cid.to_ascii_lowercase();
        if let Some(cached) = self.cache.get(&key) {
            return cached.clone();
        }
        let result = self.resolve_uncached(&cid);
        self.cache.insert(key, result.clone());
        result
    }

    fn resolve_uncached(&mut self, cid: &str) -> ResolvedCid {
        let entry = self.find_entry(cid).cloned();
        let name = entry.as_ref().map(|entry| entry.name.clone());
        if self.unique_count >= MAX_INLINE_IMAGE_COUNT {
            self.push_warning(format!(
                "inline image limit reached ({} unique cid); not embedding cid: {cid}",
                MAX_INLINE_IMAGE_COUNT
            ));
            return ResolvedCid {
                data_uri: None,
                name,
                found: entry.is_some(),
            };
        }
        self.unique_count += 1;

        let Some(entry) = entry else {
            self.push_warning(format!("inline image not found for cid: {cid}"));
            return ResolvedCid {
                data_uri: None,
                name: None,
                found: false,
            };
        };

        let source = entry.source;
        let entry_clone = entry;
        let (metadata_size, inner_mime, inner_bytes, pending_attachment) =
            if source == crate::render::AttachmentSource::SmimeInner {
                (
                    Some(entry_clone.size),
                    entry_clone.mime.clone(),
                    Some(entry_clone.data.clone().unwrap_or_default()),
                    None,
                )
            } else {
                let attachment = self
                    .content
                    .message
                    .attachments
                    .iter()
                    .find(|attachment| Some(attachment.id) == entry_clone.id)
                    .cloned();
                let Some(attachment) = attachment else {
                    self.push_warning(format!("inline image attachment is missing for cid: {cid}"));
                    return ResolvedCid {
                        data_uri: None,
                        name,
                        found: true,
                    };
                };
                (attachment.size.map(u64::from), None, None, Some(attachment))
            };

        // 元数据估算超限时不 Fetch/不内嵌。
        if let Some(size) = metadata_size {
            if size > MAX_INLINE_IMAGE_BYTES as u64 {
                self.push_warning(format!(
                    "inline image {} exceeds single-image limit ({} bytes); not embedding",
                    entry_clone.name, MAX_INLINE_IMAGE_BYTES
                ));
                return ResolvedCid {
                    data_uri: None,
                    name,
                    found: true,
                };
            }
            let base = self.committed_total.max(self.estimated_total);
            if base.saturating_add(size as usize) > MAX_INLINE_IMAGE_TOTAL_BYTES {
                self.push_warning(format!(
                    "inline image {} would exceed total inline image limit ({} bytes); not embedding",
                    entry_clone.name, MAX_INLINE_IMAGE_TOTAL_BYTES
                ));
                return ResolvedCid {
                    data_uri: None,
                    name,
                    found: true,
                };
            }
        }

        let bytes_result = if let Some(attachment) = pending_attachment {
            self.load_message_attachment(&attachment)
        } else {
            Ok(inner_bytes.unwrap_or_default())
        };
        let bytes = match bytes_result {
            Ok(bytes) => bytes,
            Err(err) => {
                self.push_warning(format!(
                    "failed to load inline image {} (cid: {cid}): {err}",
                    entry_clone.name
                ));
                return ResolvedCid {
                    data_uri: None,
                    name,
                    found: true,
                };
            }
        };

        if bytes.len() > MAX_INLINE_IMAGE_BYTES {
            self.push_warning(format!(
                "inline image {} exceeds single-image limit ({} bytes); not embedding",
                entry_clone.name, MAX_INLINE_IMAGE_BYTES
            ));
            return ResolvedCid {
                data_uri: None,
                name,
                found: true,
            };
        }
        if self.committed_total.saturating_add(bytes.len()) > MAX_INLINE_IMAGE_TOTAL_BYTES {
            self.push_warning(format!(
                "inline image {} would exceed total inline image limit ({} bytes); not embedding",
                entry_clone.name, MAX_INLINE_IMAGE_TOTAL_BYTES
            ));
            return ResolvedCid {
                data_uri: None,
                name,
                found: true,
            };
        }

        let Some(kind) = RasterKind::from_magic(&bytes) else {
            self.push_warning(format!(
                "inline image {} is not a supported raster image (png/jpeg/gif/webp); showing placeholder",
                entry_clone.name
            ));
            return ResolvedCid {
                data_uri: None,
                name,
                found: true,
            };
        };

        if let Some(mime) = inner_mime.as_deref() {
            if !kind.mime_matches(mime) {
                self.push_warning(format!(
                    "inline image {} MIME ({}) does not match image content; showing placeholder",
                    entry_clone.name, mime
                ));
                return ResolvedCid {
                    data_uri: None,
                    name,
                    found: true,
                };
            }
        }

        self.committed_total += bytes.len();
        self.estimated_total += metadata_size.unwrap_or(bytes.len() as u64) as usize;
        let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
        ResolvedCid {
            data_uri: Some(format!("data:{};base64,{encoded}", kind.mime())),
            name,
            found: true,
        }
    }

    fn load_message_attachment(&self, attachment: &StoredAttachment) -> Result<Vec<u8>> {
        if let Some(local_path) = attachment.local_path.as_deref() {
            if let Ok(bytes) = fs::read(local_path) {
                return Ok(bytes);
            }
        }
        match self.fetch_attachment {
            Some(fetch) => fetch(attachment),
            None => Err(Error::Config(format!(
                "inline image attachment {} is not cached locally and network fetch is unavailable",
                attachment.id
            ))),
        }
    }

    fn find_entry(&self, cid: &str) -> Option<&crate::render::AttachmentEntry> {
        let source = if self.content.authoritative_inner {
            crate::render::AttachmentSource::SmimeInner
        } else {
            crate::render::AttachmentSource::Message
        };
        let exact = self.content.attachments.iter().find(|entry| {
            entry.source == source
                && entry.inline
                && entry
                    .content_id
                    .as_deref()
                    .is_some_and(|value| value == cid)
        });
        exact.or_else(|| {
            self.content.attachments.iter().find(|entry| {
                entry.source == source
                    && entry.inline
                    && entry
                        .content_id
                        .as_deref()
                        .is_some_and(|value| value.eq_ignore_ascii_case(cid))
            })
        })
    }

    fn push_warning(&mut self, warning: String) {
        let cleaned = sanitize_inline(&warning);
        if !cleaned.is_empty() && !self.warnings.contains(&cleaned) {
            self.warnings.push(cleaned);
        }
    }
}

fn push_warning_unique(warnings: &mut Vec<String>, warning: &str) {
    let cleaned = sanitize_inline(warning);
    if !cleaned.is_empty() && !warnings.iter().any(|existing| existing == &cleaned) {
        warnings.push(cleaned);
    }
}

fn push_warning_unique_to(warnings: &mut Vec<String>, warning: &str) {
    push_warning_unique(warnings, warning);
}

// ---------------------------------------------------------------------------
// HTML DOM allowlist 净化
// ---------------------------------------------------------------------------

use scraper::node::Node;
use scraper::{ElementRef, Html};

struct SanitizedDocument {
    fragment: String,
    styles: Vec<String>,
    remote_blocked: usize,
}

struct HtmlSanitizer<'a, 'b> {
    allow_remote: bool,
    resolver: &'a mut InlineResolver<'b>,
    styles: Vec<String>,
    remote_blocked: usize,
}

impl<'a, 'b> HtmlSanitizer<'a, 'b> {
    fn new(allow_remote: bool, resolver: &'a mut InlineResolver<'b>) -> Self {
        Self {
            allow_remote,
            resolver,
            styles: Vec::new(),
            remote_blocked: 0,
        }
    }

    fn sanitize(&mut self, html: &str) -> SanitizedDocument {
        let document = Html::parse_document(html);
        let root = document.root_element();
        if let Some(head) = find_element(root, "head") {
            self.collect_styles_from(head);
        }
        let body = find_element(root, "body").unwrap_or(root);
        let mut out = String::new();
        self.walk_children(body, &mut out);
        SanitizedDocument {
            fragment: out,
            styles: std::mem::take(&mut self.styles),
            remote_blocked: self.remote_blocked,
        }
    }

    fn collect_styles_from(&mut self, el: ElementRef) {
        for child in el.children() {
            if let Some(child_el) = ElementRef::wrap(child) {
                let tag = child_el.value().name().to_ascii_lowercase();
                if tag == "style" {
                    if let Some(css) = sanitize_stylesheet(&collect_element_text(child_el)) {
                        if !css.trim().is_empty() {
                            self.styles.push(css);
                        }
                    }
                } else if !is_drop_entire_tag(&tag) && tag != "body" {
                    self.collect_styles_from(child_el);
                }
            }
        }
    }

    fn walk_children(&mut self, el: ElementRef, out: &mut String) {
        for child in el.children() {
            match child.value() {
                Node::Text(text) => {
                    let cleaned = crate::html_doc::sanitize_text(&text.text);
                    out.push_str(&html_escape(&cleaned));
                }
                Node::Element(_) => {
                    if let Some(child_el) = ElementRef::wrap(child) {
                        self.walk_element(child_el, out);
                    }
                }
                _ => {}
            }
        }
    }

    fn walk_element(&mut self, el: ElementRef, out: &mut String) {
        let tag = el.value().name().to_ascii_lowercase();
        if is_drop_entire_tag(&tag) {
            return;
        }
        if tag == "style" {
            let css_text = collect_element_text(el);
            if let Some(css) = sanitize_stylesheet(&css_text) {
                if !css.trim().is_empty() {
                    self.styles.push(css);
                }
            }
            return;
        }
        if is_unwrap_tag(&tag) {
            self.walk_children(el, out);
            return;
        }
        if !is_allowed_tag(&tag) {
            self.walk_children(el, out);
            return;
        }
        if tag == "img" {
            self.render_image(el, out);
            return;
        }
        if is_void_tag(&tag) {
            out.push('<');
            out.push_str(&tag);
            self.render_common_attrs(el, out, &tag);
            if tag == "a" {
                self.render_anchor_href(el, out);
            }
            out.push('>');
            return;
        }

        out.push('<');
        out.push_str(&tag);
        self.render_common_attrs(el, out, &tag);
        if tag == "a" {
            self.render_anchor_href(el, out);
        }
        out.push('>');
        self.walk_children(el, out);
        out.push_str("</");
        out.push_str(&tag);
        out.push('>');
    }

    fn render_common_attrs(&self, el: ElementRef, out: &mut String, _tag: &str) {
        for (name, value) in el.value().attrs() {
            let lower = name.to_ascii_lowercase();
            if lower == "style" {
                if let Some(css) = sanitize_inline_style(value) {
                    if !css.is_empty() {
                        out.push_str(" style=\"");
                        out.push_str(&html_escape(&css));
                        out.push('"');
                    }
                }
                continue;
            }
            let allowed = matches!(
                lower.as_str(),
                "class"
                    | "title"
                    | "dir"
                    | "lang"
                    | "align"
                    | "valign"
                    | "width"
                    | "height"
                    | "colspan"
                    | "rowspan"
                    | "border"
                    | "cellpadding"
                    | "cellspacing"
                    | "bgcolor"
                    | "color"
                    | "face"
                    | "size"
                    | "start"
                    | "type"
            );
            if !allowed {
                continue;
            }
            let cleaned = sanitize_inline(value);
            if cleaned.is_empty() {
                continue;
            }
            out.push(' ');
            out.push_str(&lower);
            out.push_str("=\"");
            out.push_str(&html_escape(&cleaned));
            out.push('"');
        }
    }

    fn render_anchor_href(&self, el: ElementRef, out: &mut String) {
        if let Some(href) = el.attr("href").and_then(safe_link_url) {
            out.push_str(" href=\"");
            out.push_str(&html_escape(&href));
            out.push_str("\" rel=\"noopener noreferrer\"");
        }
    }

    fn render_image(&mut self, el: ElementRef, out: &mut String) {
        let raw_src = el.attr("src").map(str::trim).unwrap_or("");
        let alt = el.attr("alt").map(sanitize_inline).unwrap_or_default();
        let mut common_attrs = String::new();
        self.render_common_attrs(el, &mut common_attrs, "img");
        let alt_attr = if let Some(alt_raw) = el.attr("alt") {
            format!(" alt=\"{}\"", html_escape(&sanitize_inline(alt_raw)))
        } else {
            String::new()
        };

        if raw_src.is_empty() {
            out.push_str("<img");
            out.push_str(&common_attrs);
            out.push_str(&alt_attr);
            out.push('>');
            return;
        }
        if raw_src
            .get(..4)
            .map(|prefix| prefix.eq_ignore_ascii_case("cid:"))
            .unwrap_or(false)
        {
            let resolved = self.resolver.resolve(raw_src);
            match resolved.data_uri {
                Some(data_uri) => {
                    out.push_str("<img src=\"");
                    out.push_str(&html_escape(&data_uri));
                    out.push('"');
                    out.push_str(&common_attrs);
                    out.push_str(&alt_attr);
                    out.push('>');
                }
                None => {
                    let name = if resolved.found {
                        resolved.name.unwrap_or_else(|| alt.clone())
                    } else if !alt.is_empty() {
                        alt.clone()
                    } else {
                        resolved.name.unwrap_or_else(|| raw_src.to_string())
                    };
                    let name = if name.trim().is_empty() {
                        raw_src.to_string()
                    } else {
                        name
                    };
                    out.push_str("<span class=\"eas-image-placeholder\">[内嵌图片: ");
                    out.push_str(&html_escape(&sanitize_inline(&name)));
                    out.push_str("]</span>");
                }
            }
            return;
        }

        let url = sanitize_url_text(raw_src);
        let lower = url.to_ascii_lowercase();
        let is_https = lower.starts_with("https://");
        let is_http = lower.starts_with("http://");
        if is_http || is_https {
            if self.allow_remote && is_https {
                out.push_str("<img src=\"");
                out.push_str(&html_escape(&url));
                out.push('"');
                out.push_str(&common_attrs);
                out.push_str(&alt_attr);
                out.push('>');
            } else {
                self.remote_blocked += 1;
                out.push_str("<img data-eas-remote-src=\"");
                out.push_str(&html_escape(&url));
                out.push('"');
                out.push_str(&common_attrs);
                out.push_str(&alt_attr);
                out.push('>');
            }
            return;
        }
        // 原始 data:/file:/javascript: 等一律剥离 src，仅保留 img 占位（无 src）。
        out.push_str("<img");
        out.push_str(&common_attrs);
        out.push_str(&alt_attr);
        out.push('>');
    }
}

fn is_drop_entire_tag(tag: &str) -> bool {
    matches!(
        tag,
        "script"
            | "iframe"
            | "frame"
            | "frameset"
            | "object"
            | "embed"
            | "applet"
            | "param"
            | "base"
            | "meta"
            | "link"
            | "title"
            | "svg"
            | "math"
            | "template"
            | "noscript"
            | "canvas"
            | "audio"
            | "video"
            | "source"
            | "track"
            | "input"
            | "select"
            | "textarea"
            | "button"
            | "option"
            | "optgroup"
            | "datalist"
            | "dialog"
    )
}

fn is_unwrap_tag(tag: &str) -> bool {
    matches!(
        tag,
        "form" | "fieldset" | "legend" | "label" | "html" | "head" | "body"
    )
}

fn is_allowed_tag(tag: &str) -> bool {
    matches!(
        tag,
        "p" | "div"
            | "span"
            | "br"
            | "hr"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "strong"
            | "b"
            | "em"
            | "i"
            | "u"
            | "s"
            | "strike"
            | "del"
            | "ins"
            | "sub"
            | "sup"
            | "small"
            | "big"
            | "center"
            | "blockquote"
            | "pre"
            | "code"
            | "kbd"
            | "samp"
            | "var"
            | "tt"
            | "ul"
            | "ol"
            | "li"
            | "dl"
            | "dt"
            | "dd"
            | "table"
            | "thead"
            | "tbody"
            | "tfoot"
            | "tr"
            | "td"
            | "th"
            | "caption"
            | "colgroup"
            | "col"
            | "a"
            | "img"
            | "font"
            | "section"
            | "article"
            | "header"
            | "footer"
            | "main"
            | "aside"
            | "figure"
            | "figcaption"
            | "address"
            | "cite"
            | "q"
            | "abbr"
            | "time"
            | "mark"
            | "wbr"
            | "details"
            | "summary"
    )
}

fn is_void_tag(tag: &str) -> bool {
    matches!(tag, "br" | "hr" | "col" | "wbr")
}

fn find_element<'a>(root: ElementRef<'a>, tag: &str) -> Option<ElementRef<'a>> {
    if root.value().name() == tag {
        return Some(root);
    }
    for child in root.children() {
        if let Some(child_el) = ElementRef::wrap(child) {
            if let Some(found) = find_element(child_el, tag) {
                return Some(found);
            }
        }
    }
    None
}

fn collect_element_text(el: ElementRef) -> String {
    let mut out = String::new();
    for child in el.children() {
        match child.value() {
            Node::Text(text) => out.push_str(&text.text),
            Node::Element(_) => {
                if let Some(child_el) = ElementRef::wrap(child) {
                    let tag = child_el.value().name();
                    if tag == "style" || is_drop_entire_tag(tag) {
                        continue;
                    }
                    out.push_str(&collect_element_text(child_el));
                }
            }
            _ => {}
        }
    }
    out
}

fn sanitize_url_text(raw: &str) -> String {
    let cleaned = crate::html_doc::sanitize_text(raw);
    cleaned
        .chars()
        .filter(|ch| !ch.is_control() && !ch.is_whitespace())
        .collect()
}

fn safe_link_url(raw: &str) -> Option<String> {
    let cleaned = sanitize_url_text(raw);
    if cleaned.is_empty() {
        return None;
    }
    let lower = cleaned.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("mailto:")
    {
        Some(cleaned)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// CSS 净化
// ---------------------------------------------------------------------------

fn sanitize_inline_style(style: &str) -> Option<String> {
    let normalized = normalize_css(style).ok()?;
    let declarations = sanitize_css_declarations_normalized(&normalized).ok()?;
    if declarations.is_empty() {
        None
    } else {
        Some(declarations.join("; "))
    }
}

fn sanitize_stylesheet(css: &str) -> Option<String> {
    let normalized = normalize_css(css).ok()?;
    let chars: Vec<char> = normalized.chars().collect();
    let mut rules = Vec::new();
    let mut index = 0usize;
    while index < chars.len() {
        while index < chars.len() && chars[index].is_whitespace() {
            index += 1;
        }
        if index >= chars.len() {
            break;
        }
        if chars[index] == '@' {
            skip_at_rule(&chars, &mut index);
            continue;
        }
        let selector_start = index;
        let mut quote: Option<char> = None;
        let mut bracket_depth = 0usize;
        while index < chars.len() {
            let ch = chars[index];
            if let Some(q) = quote {
                if ch == q {
                    quote = None;
                }
                index += 1;
                continue;
            }
            match ch {
                '"' | '\'' => {
                    quote = Some(ch);
                    index += 1;
                }
                '[' | '(' => {
                    bracket_depth += 1;
                    index += 1;
                }
                ']' | ')' => {
                    bracket_depth = bracket_depth.saturating_sub(1);
                    index += 1;
                }
                '{' if bracket_depth == 0 => break,
                ';' if bracket_depth == 0 => {
                    // 无块语句（例如畸形规则）丢弃。
                    index += 1;
                    break;
                }
                _ => index += 1,
            }
        }
        if index >= chars.len() {
            break;
        }
        if chars[index] == ';' {
            continue;
        }
        let selector: String = chars[selector_start..index].iter().collect();
        index += 1; // skip '{'
        let block_start = index;
        let mut depth = 1usize;
        let mut block_quote: Option<char> = None;
        while index < chars.len() && depth > 0 {
            let ch = chars[index];
            if let Some(q) = block_quote {
                if ch == q {
                    block_quote = None;
                }
                index += 1;
                continue;
            }
            match ch {
                '"' | '\'' => {
                    block_quote = Some(ch);
                    index += 1;
                }
                '{' => {
                    depth += 1;
                    index += 1;
                }
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                    index += 1;
                }
                _ => index += 1,
            }
        }
        if depth != 0 || index >= chars.len() {
            // 未闭合块：丢弃剩余样式。
            break;
        }
        let block: String = chars[block_start..index].iter().collect();
        index += 1; // skip '}'
        let selector = selector.trim();
        if !is_safe_selector(selector) {
            continue;
        }
        let declarations = match sanitize_css_declarations_normalized(&block) {
            Ok(declarations) => declarations,
            Err(()) => continue,
        };
        if declarations.is_empty() {
            continue;
        }
        rules.push(format!("{selector} {{ {} }}", declarations.join("; ")));
    }
    if rules.is_empty() {
        None
    } else {
        Some(rules.join("\n"))
    }
}

fn skip_at_rule(chars: &[char], index: &mut usize) {
    // 跳过 @-rule：字符串/括号内不切分；遇到顶层 '{' 跳到匹配 '}'，或 ';' 结束。
    let mut quote: Option<char> = None;
    let mut depth = 0usize;
    while *index < chars.len() {
        let ch = chars[*index];
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            }
            *index += 1;
            continue;
        }
        match ch {
            '"' | '\'' => {
                quote = Some(ch);
                *index += 1;
            }
            '(' | '[' => {
                depth += 1;
                *index += 1;
            }
            ')' | ']' => {
                depth = depth.saturating_sub(1);
                *index += 1;
            }
            '{' if depth == 0 => {
                *index += 1;
                let mut brace_depth = 1usize;
                while *index < chars.len() && brace_depth > 0 {
                    match chars[*index] {
                        '{' => brace_depth += 1,
                        '}' => brace_depth -= 1,
                        _ => {}
                    }
                    *index += 1;
                }
                return;
            }
            ';' if depth == 0 => {
                *index += 1;
                return;
            }
            _ => *index += 1,
        }
    }
}

fn is_safe_selector(selector: &str) -> bool {
    if selector.is_empty() || selector.len() > 2048 {
        return false;
    }
    if selector.starts_with('@') {
        return false;
    }
    for ch in selector.chars() {
        if matches!(ch, '<' | '@' | '{' | '}' | '\\' | ';') || ch.is_control() {
            return false;
        }
    }
    !(selector.contains("/*") || selector.contains("*/") || selector.contains("</"))
}

fn normalize_css(input: &str) -> std::result::Result<String, ()> {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len());
    let mut index = 0usize;
    while index < chars.len() {
        let ch = chars[index];
        if ch == '/' && chars.get(index + 1) == Some(&'*') {
            index += 2;
            let mut closed = false;
            while index + 1 < chars.len() {
                if chars[index] == '*' && chars[index + 1] == '/' {
                    index += 2;
                    closed = true;
                    break;
                }
                index += 1;
            }
            if !closed {
                return Err(());
            }
            continue;
        }
        if ch == '\\' {
            index += 1;
            if index >= chars.len() {
                return Err(());
            }
            if chars[index].is_ascii_hexdigit() {
                let mut hex = String::new();
                let mut digits = 0usize;
                while index < chars.len() && digits < 6 && chars[index].is_ascii_hexdigit() {
                    hex.push(chars[index]);
                    index += 1;
                    digits += 1;
                }
                if index < chars.len() && chars[index].is_whitespace() {
                    index += 1;
                }
                let code = u32::from_str_radix(&hex, 16).unwrap_or(0xFFFD);
                if code == 0 {
                    out.push('\u{FFFD}');
                } else if let Some(decoded) = char::from_u32(code) {
                    out.push(decoded);
                } else {
                    out.push('\u{FFFD}');
                }
            } else {
                let escaped = chars[index];
                index += 1;
                if escaped == '\n' || escaped == '\r' {
                    // 行连接符：忽略换行。
                } else {
                    out.push(escaped);
                }
            }
            continue;
        }
        out.push(ch);
        index += 1;
    }
    Ok(crate::html_doc::sanitize_text(&out))
}

fn sanitize_css_declarations_normalized(input: &str) -> std::result::Result<Vec<String>, ()> {
    let parts = split_css_top_level(input, ';')?;
    let mut declarations = Vec::new();
    for part in parts {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let Some(colon) = find_css_colon(part) else {
            // 无法解析为声明：丢弃该声明（不丢弃整个块）。
            continue;
        };
        let property = part[..colon].trim().to_ascii_lowercase();
        let mut value = part[colon + 1..].trim().to_string();
        if !is_allowed_css_property(&property) {
            continue;
        }
        let lower_value = value.to_ascii_lowercase();
        if lower_value.ends_with("!important") {
            value = value[..value.len() - "!important".len()].trim().to_string();
        }
        if value.is_empty() || value.len() > 4096 {
            continue;
        }
        if !is_safe_css_value(&value) {
            continue;
        }
        declarations.push(format!("{property}: {}", value.trim()));
    }
    Ok(declarations)
}

fn split_css_top_level(input: &str, separator: char) -> std::result::Result<Vec<String>, ()> {
    let chars: Vec<char> = input.chars().collect();
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut depth = 0usize;
    let mut index = 0usize;
    while index < chars.len() {
        let ch = chars[index];
        if let Some(q) = quote {
            current.push(ch);
            if ch == '\\' {
                if index + 1 < chars.len() {
                    index += 1;
                    if let Some(next) = chars.get(index) {
                        current.push(*next);
                    }
                }
            } else if ch == q {
                quote = None;
            }
            index += 1;
            continue;
        }
        match ch {
            '"' | '\'' => {
                quote = Some(ch);
                current.push(ch);
            }
            '(' | '[' => {
                depth += 1;
                current.push(ch);
            }
            ')' | ']' => {
                depth = depth.saturating_sub(1);
                current.push(ch);
            }
            c if c == separator && depth == 0 => {
                parts.push(std::mem::take(&mut current));
            }
            _ => current.push(ch),
        }
        index += 1;
    }
    if quote.is_some() || depth != 0 {
        return Err(());
    }
    if !current.is_empty() {
        parts.push(current);
    }
    Ok(parts)
}

fn find_css_colon(input: &str) -> Option<usize> {
    let mut quote: Option<char> = None;
    let mut depth = 0usize;
    for (index, ch) in input.char_indices() {
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            }
            continue;
        }
        match ch {
            '"' | '\'' => quote = Some(ch),
            '(' | '[' => depth += 1,
            ')' | ']' => depth = depth.saturating_sub(1),
            ':' if depth == 0 => return Some(index),
            _ => {}
        }
    }
    None
}

fn is_allowed_css_property(property: &str) -> bool {
    matches!(
        property,
        "color"
            | "background"
            | "background-color"
            | "font"
            | "font-family"
            | "font-size"
            | "font-weight"
            | "font-style"
            | "font-variant"
            | "line-height"
            | "letter-spacing"
            | "text-align"
            | "text-decoration"
            | "text-decoration-color"
            | "text-indent"
            | "text-transform"
            | "white-space"
            | "vertical-align"
            | "display"
            | "width"
            | "height"
            | "max-width"
            | "min-width"
            | "max-height"
            | "min-height"
            | "margin"
            | "margin-top"
            | "margin-right"
            | "margin-bottom"
            | "margin-left"
            | "padding"
            | "padding-top"
            | "padding-right"
            | "padding-bottom"
            | "padding-left"
            | "border"
            | "border-top"
            | "border-right"
            | "border-bottom"
            | "border-left"
            | "border-color"
            | "border-style"
            | "border-width"
            | "border-radius"
            | "border-collapse"
            | "border-spacing"
            | "table-layout"
            | "box-sizing"
            | "overflow"
            | "float"
            | "clear"
            | "list-style-type"
            | "list-style-position"
            | "word-break"
            | "word-wrap"
            | "overflow-wrap"
            | "opacity"
    )
}

fn is_safe_css_value(value: &str) -> bool {
    for ch in value.chars() {
        if matches!(ch, '<' | '>' | '{' | '}' | ';' | '\\' | '@') || ch.is_control() {
            return false;
        }
    }
    if value.contains("/*") || value.contains("*/") {
        return false;
    }
    let compact: String = value
        .chars()
        .filter(|ch| !ch.is_whitespace())
        .flat_map(char::to_lowercase)
        .collect();
    let forbidden = [
        "url(",
        "image-set(",
        "-webkit-image-set(",
        "expression(",
        "javascript:",
        "vbscript:",
        "behavior:",
        "-moz-binding",
        "var(",
        "attr(",
        "data:",
    ];
    !forbidden.iter().any(|token| compact.contains(token))
}

// ---------------------------------------------------------------------------
// 页面生成
// ---------------------------------------------------------------------------

fn build_body_document(fragment: &str, styles: &[String], allow_remote: bool) -> String {
    let csp = if allow_remote {
        BODY_CSP_ALLOW_REMOTE
    } else {
        BODY_CSP
    };
    let mut out = String::new();
    out.push_str("<!DOCTYPE html>\n<html>\n<head>\n<meta charset=\"utf-8\">\n");
    out.push_str(&format!(
        "<meta http-equiv=\"Content-Security-Policy\" content=\"{}\">\n",
        csp
    ));
    out.push_str("<style>html,body{margin:0;padding:16px;}body{font-family:-apple-system,BlinkMacSystemFont,'Segoe UI',sans-serif;line-height:1.45;word-break:break-word;}img{max-width:100%;height:auto;}pre{white-space:pre-wrap;word-break:break-word;font-family:ui-monospace,Menlo,Consolas,monospace;}.eas-image-placeholder{display:inline-block;padding:2px 6px;border:1px solid #c9c9c9;border-radius:4px;color:#666;background:#f6f6f6;font-size:0.9em;}</style>\n");
    for style in styles {
        out.push_str("<style>");
        out.push_str(style);
        out.push_str("</style>\n");
    }
    out.push_str("</head>\n<body>\n");
    out.push_str(fragment);
    out.push_str("\n</body>\n</html>\n");
    out
}

fn build_index_document(
    content: &ReadContent,
    written: &[WrittenAttachment<'_>],
    warnings: &[String],
    remote_blocked: usize,
    allow_remote: bool,
    final_dir: &Path,
) -> String {
    let message = &content.message;
    let subject = message
        .subject
        .as_deref()
        .map(sanitize_inline)
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "(no subject)".to_string());
    let from = message
        .from_addr
        .as_deref()
        .map(sanitize_inline)
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "-".to_string());
    let to = join_header_addresses(&message.to_addrs);
    let cc = join_header_addresses(&message.cc_addrs);
    let date = message
        .received_at
        .as_deref()
        .map(sanitize_inline)
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "-".to_string());
    let smime_text = content
        .smime
        .as_ref()
        .map(|result| sanitize_inline(&smime_status_text(result)))
        .or_else(|| {
            message
                .smime
                .as_deref()
                .map(sanitize_inline)
                .filter(|value| !value.is_empty())
        });

    let mut header_html = String::new();
    header_html.push_str("<header class=\"eas-header\">\n");
    header_html.push_str(&format!("<h1>{}</h1>\n", html_escape(&subject)));
    header_html.push_str("<dl class=\"eas-meta\">\n");
    push_meta_row(&mut header_html, "From", &from);
    push_meta_row(&mut header_html, "To", &to);
    push_meta_row(&mut header_html, "Cc", &cc);
    push_meta_row(&mut header_html, "Date", &date);
    if let Some(smime) = &smime_text {
        push_meta_row(&mut header_html, "S/MIME", smime);
    }
    push_meta_row(&mut header_html, "Folder", &content.folder_name);
    header_html.push_str("</dl>\n");

    if remote_blocked > 0 {
        header_html.push_str(&format!(
            "<p class=\"eas-notice\">已阻止 {} 张远程图片{}。</p>\n",
            remote_blocked,
            if allow_remote {
                "（non-HTTPS 远程资源仍被阻止）"
            } else {
                "（使用 --open --allow-remote 允许 HTTPS 远程图片）"
            }
        ));
    }

    if !content.attachments.is_empty() {
        header_html.push_str("<section class=\"eas-attachments\"><h2>附件</h2><ul>\n");
        for entry in &content.attachments {
            let name = html_escape(&sanitize_inline(&entry.name));
            let size = html_escape(&crate::render::format_bytes(entry.size));
            let inline_tag = if entry.inline { "（内嵌）" } else { "" };
            match entry.source {
                crate::render::AttachmentSource::Message => {
                    let mut extra = String::new();
                    if let Some(local_path) = entry.local_path.as_deref() {
                        extra.push_str(&format!(
                            " <span class=\"eas-path\">本地缓存: {}</span>",
                            html_escape(&sanitize_inline(local_path))
                        ));
                    }
                    if !entry.inline {
                        if let Some(id) = entry.id {
                            extra.push_str(&format!(
                                " <span class=\"eas-hint\"> eas-cli download --id {} {}</span>",
                                message.id, id
                            ));
                        }
                    }
                    header_html.push_str(&format!(
                        "<li><span class=\"eas-name\">{name}</span> <span class=\"eas-size\">({size})</span>{inline_tag}{extra}</li>\n"
                    ));
                }
                crate::render::AttachmentSource::SmimeInner => {
                    let written_entry = written.iter().find(|written_entry| {
                        written_entry.entry.source == entry.source
                            && written_entry.entry.index == entry.index
                    });
                    if let Some(written_entry) = written_entry {
                        let stored = html_escape(&written_entry.stored_name);
                        if written_entry.openable {
                            let file_url =
                                file_url_for(&final_dir.join(&written_entry.stored_name));
                            header_html.push_str(&format!(
                                "<li><a href=\"{}\" rel=\"noopener noreferrer\">{name}</a> <span class=\"eas-size\">({size})</span>{inline_tag} <span class=\"eas-path\">{stored}</span></li>\n",
                                html_escape(&file_url)
                            ));
                        } else {
                            let stored_path = html_escape(&format!(
                                "{}/{}",
                                final_dir.display(),
                                written_entry.stored_name
                            ));
                            header_html.push_str(&format!(
                                "<li><span class=\"eas-name\">{name}</span> <span class=\"eas-size\">({size})</span>{inline_tag} <span class=\"eas-path\">预览目录: {stored_path}（不可直接打开）</span></li>\n"
                            ));
                        }
                    } else {
                        header_html.push_str(&format!(
                            "<li><span class=\"eas-name\">{name}</span> <span class=\"eas-size\">({size})</span>{inline_tag}</li>\n"
                        ));
                    }
                }
            }
        }
        header_html.push_str("</ul></section>\n");
    }

    if !warnings.is_empty() {
        header_html.push_str("<section class=\"eas-warnings\"><h2>Warnings</h2><ul>\n");
        for warning in warnings {
            header_html.push_str(&format!(
                "<li>{}</li>\n",
                html_escape(&sanitize_inline(warning))
            ));
        }
        header_html.push_str("</ul></section>\n");
    }
    header_html.push_str("</header>\n");

    let mut out = String::new();
    out.push_str("<!DOCTYPE html>\n<html lang=\"zh-CN\">\n<head>\n<meta charset=\"utf-8\">\n");
    out.push_str(&format!(
        "<meta http-equiv=\"Content-Security-Policy\" content=\"{}\">\n",
        SHELL_CSP
    ));
    out.push_str("<style>html,body{margin:0;padding:0;background:#f3f4f6;color:#1f2937;font-family:-apple-system,BlinkMacSystemFont,'Segoe UI',sans-serif;}.eas-header{padding:16px 20px;background:#ffffff;border-bottom:1px solid #e5e7eb;}.eas-header h1{margin:0 0 10px;font-size:1.25rem;line-height:1.3;word-break:break-word;}.eas-meta{display:grid;grid-template-columns:max-content 1fr;gap:4px 12px;margin:0;font-size:0.9rem;}.eas-meta dt{font-weight:600;color:#4b5563;}.eas-meta dd{margin:0;word-break:break-word;}.eas-notice{margin:10px 0 0;padding:8px 10px;background:#fef3c7;border:1px solid #f59e0b;border-radius:6px;font-size:0.85rem;}.eas-attachments,.eas-warnings{margin-top:12px;font-size:0.88rem;}.eas-attachments h2,.eas-warnings h2{margin:0 0 6px;font-size:0.95rem;}.eas-attachments ul,.eas-warnings ul{margin:0;padding-left:20px;}.eas-size,.eas-path{color:#6b7280;font-size:0.82rem;}.eas-hint{color:#4b5563;font-family:ui-monospace,Menlo,Consolas,monospace;font-size:0.8rem;}#mail-body{display:block;width:100%;height:75vh;border:0;background:#ffffff;}</style>\n");
    out.push_str(&format!("<title>{}</title>\n", html_escape(&subject)));
    out.push_str("</head>\n<body>\n");
    out.push_str(&header_html);
    out.push_str(IFRAME_TAG);
    out.push_str("\n<noscript>");
    out.push_str(HEARTBEAT_NOTE);
    out.push_str("</noscript>\n</body>\n</html>\n");
    out
}

/// 把预览目录内的本地文件转为 `file://` URL（保留 `/`，转义空格等非安全字符）。
fn file_url_for(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('\\', "/");
    let raw = if cfg!(windows) && !raw.starts_with('/') {
        format!("/{raw}")
    } else {
        raw
    };
    let mut out = String::from("file://");
    for byte in raw.as_bytes() {
        let ch = *byte as char;
        if ch.is_ascii_alphanumeric() || matches!(ch, '/' | '-' | '.' | '_' | '~' | ':') {
            out.push(ch);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn push_meta_row(out: &mut String, label: &str, value: &str) {
    out.push_str(&format!(
        "<dt>{}</dt><dd>{}</dd>\n",
        html_escape(label),
        html_escape(&sanitize_inline(value))
    ));
}

fn join_header_addresses(addresses: &[String]) -> String {
    let joined = addresses
        .iter()
        .map(|address| sanitize_inline(address))
        .filter(|address| !address.is_empty())
        .collect::<Vec<_>>()
        .join(", ");
    if joined.is_empty() {
        "-".to_string()
    } else {
        joined
    }
}

fn smime_status_text(result: &crate::smime::SmimeResult) -> String {
    let kind = match result.kind {
        crate::smime::SmimeKind::Encrypted => "encrypted",
        crate::smime::SmimeKind::Signed => "signed",
    };
    let status = match result.status {
        crate::smime::SmimeStatus::DecryptedAndVerified => "decrypted; signature valid",
        crate::smime::SmimeStatus::Decrypted => "decrypted",
        crate::smime::SmimeStatus::Verified => "signature valid",
        crate::smime::SmimeStatus::VerificationFailed => "signature verification failed",
        crate::smime::SmimeStatus::Unverified => "unverified",
    };
    format!("{kind}; {status}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::test_support::{content_with_html, stored_message};
    use crate::render::{build_read_content, ReadContent, ReadContentInput};
    use crate::smime::{InnerMime, InnerPart, SmimeKind, SmimeResult, SmimeStatus};
    use crate::store::StoredAttachment;
    use base64::Engine;
    use std::cell::RefCell;
    use std::sync::atomic::{AtomicU64, Ordering};

    const PNG_BYTES: &[u8] = b"\x89PNG\r\n\x1a\nsynthetic-png";
    const GIF_BYTES: &[u8] = b"GIF89a-synthetic-gif";
    const WEBP_BYTES: &[u8] = b"RIFF\x10\x00\x00\x00WEBPVP8 synthetic";

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(name: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "eas-cli-preview-test-{}-{}-{name}",
                std::process::id(),
                id
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn attachment(
        id: i64,
        name: &str,
        size: Option<u32>,
        inline: bool,
        cid: Option<&str>,
        local_path: Option<&Path>,
    ) -> StoredAttachment {
        StoredAttachment {
            id,
            display_name: Some(name.to_string()),
            file_reference: format!("ref-{id}"),
            size,
            is_inline: inline,
            content_id: cid.map(str::to_string),
            local_path: local_path.map(|path| path.to_string_lossy().into_owned()),
        }
    }

    fn generate<'a>(
        content: &'a ReadContent,
        dir: &'a Path,
        allow_remote: bool,
        fetch: Option<&'a AttachmentFetcher<'a>>,
    ) -> PreviewResult {
        generate_preview(&PreviewRequest {
            content,
            data_dir: dir,
            account_email: "sender@example.com",
            allow_remote,
            fetch_attachment: fetch,
            now: Some(
                chrono::DateTime::parse_from_rfc3339("2026-01-02T03:04:05Z")
                    .unwrap()
                    .with_timezone(&chrono::Utc),
            ),
        })
        .unwrap()
    }

    fn read(path: &Path) -> String {
        fs::read_to_string(path).unwrap()
    }

    fn body_html(preview: &PreviewResult) -> String {
        read(&preview.index_path.with_file_name("body.html"))
    }

    fn index_html(preview: &PreviewResult) -> String {
        read(&preview.index_path)
    }

    fn inner_content(inner: InnerMime) -> ReadContent {
        let mut message = stored_message();
        message.smime = Some("encrypted".to_string());
        let smime = SmimeResult {
            kind: SmimeKind::Encrypted,
            status: SmimeStatus::Decrypted,
            backend: Some(crate::smime::SmimeBackend::OpensslPfx),
            signer: None,
            body_text: None,
            warning: None,
            error: None,
            body_authoritative: true,
            inner: Some(inner),
        };
        build_read_content(ReadContentInput {
            message,
            folder_name: "Inbox".to_string(),
            folder_id: 7,
            authoritative_inner: true,
            smime: Some(smime),
            extra_warnings: Vec::new(),
            truncated: false,
        })
    }

    #[test]
    fn sanitizer_dom_css_remote_and_header_escaping() {
        let dir = TempDir::new("sanitize");
        let mut message = stored_message();
        message.subject = Some("<img src=x onerror=alert(1)> & \"quote\"".to_string());
        message.from_addr = Some("Evil <evil@example.com>".to_string());
        let html = r#"<!DOCTYPE html><html><head>
            <title>Head Title</title>
            <style>.ok{color:red} @import url(https://evil.example/a.css); .bad{background:url(x)} .keep{font-weight:bold}</style>
            <meta http-equiv="refresh" content="0;url=https://evil.example">
            <link rel="stylesheet" href="https://evil.example/x.css">
            <base href="https://evil.example/">
            </head><body onload="alert(1)">
            <script>alert('script')</script>
            <iframe src="https://evil.example/frame"></iframe>
            <object data="https://evil.example/o"></object>
            <embed src="https://evil.example/e">
            <form action="https://evil.example/f"><input name="x"><button>提交</button></form>
            <!-- comment -->
            <p style="color:red;background-image:url('x');position:fixed;width:10px" onclick="evil()">Hello
              <a href="javascript:alert(1)">bad</a>
              <a href="https://example.com/x" target="_blank" ping="https://evil.example/p">good</a>
              <a href="mailto:user@example.com">mail</a>
            </p>
            <img src="data:image/png;base64,AAAA" onerror="alert(1)" alt="orig-data">
            <img src="https://tracker.example/pixel.png" alt="remote">
            <img src="http://insecure.example/pixel.png" alt="http">
            <img src="cid:missing-cid" alt="missing-alt">
            <svg onload="alert(1)"><script>alert(1)</script></svg>
            <math><mi>x</mi></math>
            <template><p>tpl</p></template>
            <noscript><p>ns</p></noscript>
            <table><tr><td style="background-color:#ff0000">cell</td></tr></table>
            </body></html>"#;
        let content = content_with_html(Some(html), None, message);
        let preview = generate(&content, &dir.path, false, None);
        let body = body_html(&preview);
        let index = index_html(&preview);

        for forbidden in [
            "<script",
            "<iframe",
            "<object",
            "<embed",
            "<form",
            "<input",
            "<button",
            "<base",
            "<link",
            "<svg",
            "<math",
            "<template",
            "<noscript",
            "onload=",
            "onclick=",
            "onerror=",
            "javascript:",
            "data:image/png;base64,AAAA",
            "@import",
            "url(",
            "background-image",
            "position:fixed",
            "target=",
            "ping=",
            "comment",
        ] {
            assert!(
                !body.contains(forbidden),
                "body leaked {forbidden:?}: {body}"
            );
        }
        assert!(body.contains("<p style=\"color: red; width: 10px\">Hello"));
        assert!(body.contains("bad"));
        assert!(
            body.contains("<a href=\"https://example.com/x\" rel=\"noopener noreferrer\">good</a>")
        );
        assert!(body
            .contains("<a href=\"mailto:user@example.com\" rel=\"noopener noreferrer\">mail</a>"));
        assert!(body.contains("data-eas-remote-src=\"https://tracker.example/pixel.png\""));
        assert!(body.contains("data-eas-remote-src=\"http://insecure.example/pixel.png\""));
        assert!(!body.contains("<img src=\"https://tracker.example/pixel.png\""));
        assert!(!body.contains("<img src=\"http://insecure.example/pixel.png\""));
        assert!(body.contains("<img alt=\"orig-data\">"));
        assert!(body.contains("[内嵌图片: missing-alt]"));
        assert!(body.contains("cell"));
        assert!(body.contains("<td style=\"background-color: #ff0000\">cell</td>"));
        assert!(body.contains(".ok { color: red }"), "body={body}");
        assert!(body.contains(".keep { font-weight: bold }"), "body={body}");
        assert!(!body.contains(".bad"));
        assert!(body.contains(BODY_CSP));
        assert!(!body.contains("img-src data: https:"));
        assert_eq!(preview.remote_blocked, 2);

        assert!(index.contains(&format!(
            "<meta http-equiv=\"Content-Security-Policy\" content=\"{SHELL_CSP}\">"
        )));
        assert!(index.contains(IFRAME_TAG));
        assert!(index.contains("已阻止 2 张远程图片"));
        assert!(index.contains("&lt;img src=x onerror=alert(1)&gt; &amp; &quot;quote&quot;"));
        assert!(!index.contains("<img src=x onerror=alert(1)>"));
        assert!(index.contains("inline image not found for cid: missing-cid"));
        assert!(preview
            .warnings
            .iter()
            .any(|warning| warning.contains("missing-cid")));
    }

    #[test]
    fn allow_remote_only_restores_https_images_and_updates_body_csp() {
        let dir = TempDir::new("remote");
        let html =
            r#"<p><img src="https://cdn.example/a.png"><img src="http://x.example/b.png"></p>"#;
        let content = content_with_html(Some(html), None, stored_message());
        let preview = generate(&content, &dir.path, true, None);
        let body = body_html(&preview);
        let index = index_html(&preview);
        assert!(body.contains("<img src=\"https://cdn.example/a.png\">"));
        assert!(body.contains("data-eas-remote-src=\"http://x.example/b.png\""));
        assert!(!body.contains("<img src=\"http://x.example/b.png\""));
        assert!(body.contains(BODY_CSP_ALLOW_REMOTE));
        assert!(index.contains("已阻止 1 张远程图片"));
        assert_eq!(preview.remote_blocked, 1);
    }

    #[test]
    fn message_cid_images_use_local_magic_fetch_and_dedup() {
        let dir = TempDir::new("cid-message");
        let files = TempDir::new("cid-files");
        let png_path = files.path.join("png1.bin");
        let gif_path = files.path.join("gif1.bin");
        let fake_path = files.path.join("fake1.bin");
        let svg_path = files.path.join("svg1.bin");
        fs::write(&png_path, PNG_BYTES).unwrap();
        fs::write(&gif_path, GIF_BYTES).unwrap();
        fs::write(&fake_path, b"not an image").unwrap();
        fs::write(
            &svg_path,
            b"<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>",
        )
        .unwrap();
        let mut message = stored_message();
        message.attachments = vec![
            attachment(
                1,
                "good.png",
                Some(PNG_BYTES.len() as u32),
                true,
                Some("png1"),
                Some(&png_path),
            ),
            attachment(
                2,
                "anim.gif",
                Some(GIF_BYTES.len() as u32),
                true,
                Some("gif1"),
                Some(&gif_path),
            ),
            attachment(
                3,
                "fake.png",
                Some(12),
                true,
                Some("fake1"),
                Some(&fake_path),
            ),
            attachment(
                4,
                "vector.svg",
                Some(50),
                true,
                Some("svg1"),
                Some(&svg_path),
            ),
            attachment(5, "fetched.png", None, true, Some("fetch1"), None),
            attachment(6, "broken.png", Some(4), true, Some("err1"), None),
        ];
        let html = r#"<p>
            <img src="cid:png1" alt="one">
            <img src="cid:PNG1" alt="dup">
            <img src="cid:gif1">
            <img src="cid:fake1">
            <img src="cid:svg1">
            <img src="cid:fetch1">
            <img src="cid:err1">
            <img src="cid:missing1" alt="missing-alt">
        </p>"#;
        let content = content_with_html(Some(html), None, message);
        let fetched: RefCell<Vec<String>> = RefCell::new(Vec::new());
        let fetch = |attachment: &StoredAttachment| -> Result<Vec<u8>> {
            fetched.borrow_mut().push(attachment.file_reference.clone());
            match attachment.file_reference.as_str() {
                "ref-5" => Ok(PNG_BYTES.to_vec()),
                _ => Err(Error::Config("simulated fetch failure".to_string())),
            }
        };
        let preview = generate(&content, &dir.path, false, Some(&fetch));
        let body = body_html(&preview);
        let png_b64 = base64::engine::general_purpose::STANDARD.encode(PNG_BYTES);
        let gif_b64 = base64::engine::general_purpose::STANDARD.encode(GIF_BYTES);
        assert!(body.contains(&format!("data:image/png;base64,{png_b64}")));
        assert!(body.contains(&format!("data:image/gif;base64,{gif_b64}")));
        // 重复 CID 复用同一解析结果（同一 data URI 在各自 img 中出现），只 Fetch 一次。
        assert_eq!(body.matches("data:image/png;base64,").count(), 3);
        assert_eq!(body.matches("data:image/gif;base64,").count(), 1);
        assert!(!body.contains("cid:"));
        assert!(body.contains("[内嵌图片: fake.png]"));
        assert!(body.contains("[内嵌图片: vector.svg]"));
        assert!(body.contains("[内嵌图片: broken.png]"));
        assert!(body.contains("[内嵌图片: missing-alt]"));
        assert_eq!(
            *fetched.borrow(),
            vec!["ref-5".to_string(), "ref-6".to_string()]
        );
        assert!(preview
            .warnings
            .iter()
            .any(|warning| warning.contains("fake.png")
                && warning.contains("not a supported raster")));
        assert!(preview
            .warnings
            .iter()
            .any(|warning| warning.contains("vector.svg")
                && warning.contains("not a supported raster")));
        assert!(preview
            .warnings
            .iter()
            .any(|warning| warning.contains("failed to load inline image broken.png")));
        assert!(preview
            .warnings
            .iter()
            .any(|warning| warning.contains("not found for cid: missing1")));
        let index = index_html(&preview);
        assert!(index.contains("failed to load inline image broken.png"));
    }

    #[test]
    fn inline_image_metadata_limits_and_actual_byte_limit() {
        let dir = TempDir::new("limits-meta");
        let mut message = stored_message();
        message.attachments = vec![attachment(
            1,
            "big-meta.png",
            Some(MAX_INLINE_IMAGE_BYTES as u32 + 1),
            true,
            Some("big1"),
            None,
        )];
        let content = content_with_html(Some("<p><img src=\"cid:big1\"></p>"), None, message);
        let fetch = |_: &StoredAttachment| -> Result<Vec<u8>> {
            panic!("metadata over limit must not fetch");
        };
        let preview = generate(&content, &dir.path, false, Some(&fetch));
        let body = body_html(&preview);
        assert!(body.contains("[内嵌图片: big-meta.png]"));
        assert!(!body.contains("data:image/"));
        assert!(preview
            .warnings
            .iter()
            .any(|warning| warning.contains("exceeds single-image limit")));

        // 总预算：6 张元数据各 9 MiB；第 6 张在 Fetch 前被估算拦截。
        let dir = TempDir::new("limits-total");
        let mut message = stored_message();
        let mut attachments = Vec::new();
        for index in 0..6 {
            attachments.push(attachment(
                index + 1,
                &format!("t{index}.png"),
                Some(9 * 1024 * 1024),
                true,
                Some(&format!("t{index}")),
                None,
            ));
        }
        message.attachments = attachments;
        let html = (0..6)
            .map(|index| format!("<img src=\"cid:t{index}\">"))
            .collect::<String>();
        let content = content_with_html(Some(&format!("<p>{html}</p>")), None, message);
        let calls = RefCell::new(0usize);
        let fetch = |_: &StoredAttachment| -> Result<Vec<u8>> {
            *calls.borrow_mut() += 1;
            Ok(PNG_BYTES.to_vec())
        };
        let preview = generate(&content, &dir.path, false, Some(&fetch));
        assert_eq!(*calls.borrow(), 5);
        assert!(preview
            .warnings
            .iter()
            .any(|warning| warning.contains("total inline image limit")));
        assert!(body_html(&preview).contains("[内嵌图片: t5.png]"));

        // 元数据低报：实际字节超过 10 MiB 时拒绝内嵌。
        let dir = TempDir::new("limits-actual");
        let mut message = stored_message();
        message.attachments = vec![attachment(1, "huge.png", Some(1), true, Some("huge"), None)];
        let content = content_with_html(Some("<p><img src=\"cid:huge\"></p>"), None, message);
        let fetch = |_: &StoredAttachment| -> Result<Vec<u8>> {
            let mut bytes = vec![0u8; MAX_INLINE_IMAGE_BYTES + 1];
            bytes[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
            Ok(bytes)
        };
        let preview = generate(&content, &dir.path, false, Some(&fetch));
        assert!(body_html(&preview).contains("[内嵌图片: huge.png]"));
        assert!(!body_html(&preview).contains("data:image/"));
        assert!(preview
            .warnings
            .iter()
            .any(|warning| warning.contains("exceeds single-image limit")));
    }

    #[test]
    fn inline_image_unique_cid_count_limit_is_100() {
        let dir = TempDir::new("count-limit");
        let html = (0..=MAX_INLINE_IMAGE_COUNT)
            .map(|index| format!("<img src=\"cid:c{index}\">"))
            .collect::<String>();
        let content = content_with_html(Some(&format!("<p>{html}</p>")), None, stored_message());
        let preview = generate(&content, &dir.path, false, None);
        assert!(preview
            .warnings
            .iter()
            .any(|warning| warning.contains("inline image limit reached")));
        assert!(body_html(&preview).contains(&format!("[内嵌图片: cid:c{MAX_INLINE_IMAGE_COUNT}]")));
    }

    #[test]
    fn inner_cid_magic_and_mime_must_agree() {
        let dir = TempDir::new("inner-cid");
        let mut inner = InnerMime {
            html: Some(
                "<p><img src=\"cid:good\" alt=\"good\"><img src=\"cid:bad\" alt=\"bad\"></p>"
                    .to_string(),
            ),
            ..InnerMime::default()
        };
        inner.inline_parts = vec![
            InnerPart {
                content_id: Some("good".to_string()),
                filename: Some("good.png".to_string()),
                mime: "image/png".to_string(),
                size: PNG_BYTES.len(),
                data: PNG_BYTES.to_vec(),
            },
            InnerPart {
                content_id: Some("bad".to_string()),
                filename: Some("bad.png".to_string()),
                mime: "image/png".to_string(),
                size: GIF_BYTES.len(),
                data: GIF_BYTES.to_vec(),
            },
        ];
        let content = inner_content(inner);
        let preview = generate(&content, &dir.path, false, None);
        let body = body_html(&preview);
        assert!(body.contains("data:image/png;base64,"));
        assert!(!body.contains("data:image/gif;base64,"));
        assert!(body.contains("[内嵌图片: bad.png]"));
        assert!(preview
            .warnings
            .iter()
            .any(|warning| warning.contains("does not match image content")));
    }

    #[test]
    fn plain_text_body_is_strictly_escaped_pre() {
        let dir = TempDir::new("plain");
        let mut message = stored_message();
        message.body_text = Some("<b>x</b>\n& \"'\x1b[31m".to_string());
        let content = content_with_html(None, Some("<b>x</b>\n& \"'\x1b[31m"), message);
        let preview = generate(&content, &dir.path, false, None);
        let body = body_html(&preview);
        assert!(
            body.contains("<pre>&lt;b&gt;x&lt;/b&gt;\n&amp; &quot;&#39;</pre>"),
            "body={body}"
        );
        assert!(!body.contains('\x1b'));
        assert!(body.contains(BODY_CSP));
        assert!(index_html(&preview).contains("no HTML body available"));
    }

    fn copy_dir(src: &Path, dst: &Path) {
        fs::create_dir_all(dst).unwrap();
        for entry in fs::read_dir(src).unwrap() {
            let entry = entry.unwrap();
            let target = dst.join(entry.file_name());
            if entry.file_type().unwrap().is_dir() {
                copy_dir(&entry.path(), &target);
            } else {
                fs::copy(entry.path(), target).unwrap();
            }
        }
    }

    fn marker_for(
        account_hash: &str,
        message_id: i64,
        server_id: &str,
        created_at: &str,
    ) -> PreviewMarker {
        PreviewMarker {
            version: PREVIEW_MARKER_VERSION,
            tool: PREVIEW_TOOL.to_string(),
            account_hash: account_hash.to_string(),
            folder_id: 7,
            message_id,
            server_id: server_id.to_string(),
            server_id_hash: stable_hash(server_id),
            created_at: created_at.to_string(),
        }
    }

    fn write_preview_dir(
        account_dir: &Path,
        account_hash: &str,
        message_id: i64,
        server_id: &str,
        created_at: &str,
    ) -> PathBuf {
        let key = format!("{message_id}-{}", stable_hash(server_id));
        let dir = account_dir.join(&key);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("index.html"), "old index").unwrap();
        fs::write(dir.join("body.html"), "old body").unwrap();
        let marker = marker_for(account_hash, message_id, server_id, created_at);
        fs::write(
            dir.join(PREVIEW_MARKER_FILE),
            serde_json::to_vec_pretty(&marker).unwrap(),
        )
        .unwrap();
        dir
    }

    #[test]
    fn message_attachments_fail_closed_without_links_or_bin_copies() {
        let dir = TempDir::new("msg-attach");
        let files = TempDir::new("msg-attach-files");
        let local = files.path.join("cached.pdf");
        fs::write(&local, b"%PDF cached").unwrap();
        let mut message = stored_message();
        message.attachments = vec![attachment(
            55,
            "report.pdf",
            Some(4096),
            false,
            None,
            Some(&local),
        )];
        let content = content_with_html(Some("<p>hi</p>"), None, message);
        let preview = generate(&content, &dir.path, false, None);
        let index = index_html(&preview);
        assert!(!index.contains("<a "), "index={index}");
        assert!(!index.contains("href="), "index={index}");
        assert!(index.contains("report.pdf"));
        assert!(index.contains("4.0 KiB"));
        assert!(index.contains("eas-cli download --id 101 55"));
        assert!(index.contains("本地缓存:"));
        let preview_dir = preview.index_path.parent().unwrap();
        let names: Vec<String> = fs::read_dir(preview_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(!names.iter().any(|name| name.starts_with("attachment-")));
        assert!(names.contains(&"index.html".to_string()));
        assert!(names.contains(&"body.html".to_string()));
        assert!(names.contains(&PREVIEW_MARKER_FILE.to_string()));
    }

    #[test]
    fn inner_attachments_triple_validation_and_path_escape_rejection() {
        let dir = TempDir::new("inner-attach");
        let inner = InnerMime {
            html: Some("<p>inner</p>".to_string()),
            ..InnerMime::default()
        };
        let mut inner = inner;
        inner.inline_parts = vec![
            InnerPart {
                content_id: Some("c1".to_string()),
                filename: Some("photo.png".to_string()),
                mime: "image/png".to_string(),
                size: PNG_BYTES.len(),
                data: PNG_BYTES.to_vec(),
            },
            InnerPart {
                content_id: None,
                filename: Some("evil.txt".to_string()),
                mime: "text/html".to_string(),
                size: 21,
                data: b"<script>alert(1)</script>".to_vec(),
            },
        ];
        inner.attachments = vec![
            InnerPart {
                content_id: None,
                filename: Some("bad.png".to_string()),
                mime: "image/jpeg".to_string(),
                size: PNG_BYTES.len(),
                data: PNG_BYTES.to_vec(),
            },
            InnerPart {
                content_id: None,
                filename: Some("a.pdf".to_string()),
                mime: "application/pdf".to_string(),
                size: 8,
                data: b"%PDF-1.7".to_vec(),
            },
            InnerPart {
                content_id: None,
                filename: Some("x.svg".to_string()),
                mime: "image/svg+xml".to_string(),
                size: 5,
                data: b"<svg>".to_vec(),
            },
            InnerPart {
                content_id: None,
                filename: Some("app.js".to_string()),
                mime: "application/javascript".to_string(),
                size: 8,
                data: b"alert(1)".to_vec(),
            },
            InnerPart {
                content_id: None,
                filename: Some("m.docm".to_string()),
                mime: "application/octet-stream".to_string(),
                size: 4,
                data: b"PK\x03\x04".to_vec(),
            },
            InnerPart {
                content_id: None,
                filename: Some("../escape.webp".to_string()),
                mime: "image/webp".to_string(),
                size: WEBP_BYTES.len(),
                data: WEBP_BYTES.to_vec(),
            },
        ];
        let content = inner_content(inner);
        let preview = generate(&content, &dir.path, false, None);
        let index = index_html(&preview);
        let preview_dir = preview.index_path.parent().unwrap();
        assert_eq!(index.matches("<a ").count(), 2, "index={index}");
        assert!(index.contains("href=\"file://"));
        assert!(index.contains("attachment-1.png"));
        assert!(index.contains("attachment-8.webp"));
        assert!(!index.contains("href=\"attachment-"));
        for n in 2..=7 {
            assert!(
                index.contains(&format!("attachment-{n}.bin")),
                "index={index}"
            );
        }
        assert!(index.contains("不可直接打开"));
        assert!(index.contains("evil.txt"));
        assert!(index.contains("bad.png"));
        // 每个内层附件都写入固定安全名，不使用邮件提供的文件名/路径。
        let png_file = preview_dir.join("attachment-1.png");
        let webp_file = preview_dir.join("attachment-8.webp");
        assert_eq!(fs::read(&png_file).unwrap(), PNG_BYTES);
        assert_eq!(fs::read(&webp_file).unwrap(), WEBP_BYTES);
        for n in 2..=7 {
            assert!(preview_dir.join(format!("attachment-{n}.bin")).is_file());
        }
        assert!(!preview_dir.parent().unwrap().join("escape.webp").exists());
        assert!(!preview_dir.join("photo.png").exists());
        let names: Vec<String> = fs::read_dir(preview_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names.len(), 8 + 3);
    }

    #[test]
    fn marker_permissions_layout_and_csp_are_exact() {
        let dir = TempDir::new("layout");
        let content = content_with_html(Some("<p>one</p>"), None, stored_message());
        let preview = generate(&content, &dir.path, false, None);
        let account_hash = stable_hash("sender@example.com");
        let server_hash = stable_hash("1:EXAMPLE");
        let key = format!("101-{server_hash}");
        let preview_root = dir.path.join("preview");
        let account_dir = preview_root.join(&account_hash);
        let final_dir = account_dir.join(&key);
        assert!(preview.index_path.is_absolute());
        assert_eq!(preview.index_path, final_dir.join("index.html"));
        assert_eq!(preview.key, key);
        assert!(preview.warnings.is_empty());
        assert_eq!(preview.remote_blocked, 0);

        let marker_bytes = fs::read(final_dir.join(PREVIEW_MARKER_FILE)).unwrap();
        let marker: PreviewMarker = serde_json::from_slice(&marker_bytes).unwrap();
        assert_eq!(
            marker,
            PreviewMarker {
                version: 1,
                tool: "eas-cli-preview".to_string(),
                account_hash: account_hash.clone(),
                folder_id: 7,
                message_id: 101,
                server_id: "1:EXAMPLE".to_string(),
                server_id_hash: server_hash.clone(),
                created_at: "2026-01-02T03:04:05Z".to_string(),
            }
        );
        let lock_path = account_dir.join(".locks").join(format!("{key}.lock"));
        assert!(lock_path.is_file());
        assert_eq!(fs::metadata(&lock_path).unwrap().len(), 0);

        let index = index_html(&preview);
        let body = body_html(&preview);
        assert!(index.contains(&format!(
            "<meta http-equiv=\"Content-Security-Policy\" content=\"{SHELL_CSP}\">"
        )));
        assert!(index.contains(IFRAME_TAG));
        assert!(index.contains("<title>示例主题</title>"));
        assert!(body.contains(&format!(
            "<meta http-equiv=\"Content-Security-Policy\" content=\"{BODY_CSP}\">"
        )));
        assert!(!body.contains("frame-src file:"));
        assert!(!index.contains("mail-body\" sandbox=\"allow"));

        let entries: Vec<String> = fs::read_dir(&account_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(entries.contains(&key));
        assert!(entries.contains(&".locks".to_string()));
        assert!(!entries.iter().any(|name| name.starts_with(".tmp-")));
        assert!(!entries.iter().any(|name| name.starts_with(".old-")));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for path in [
                &preview_root,
                &account_dir,
                &final_dir,
                &account_dir.join(".locks"),
            ] {
                let mode = fs::metadata(path).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o700, "{} mode={mode:o}", path.display());
            }
            for file in [
                preview.index_path.clone(),
                final_dir.join("body.html"),
                final_dir.join(PREVIEW_MARKER_FILE),
                lock_path.clone(),
            ] {
                let mode = fs::metadata(&file).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o600, "{} mode={mode:o}", file.display());
            }
        }
    }

    #[test]
    fn reopening_replaces_previous_preview_atomically() {
        let dir = TempDir::new("replace");
        let content_one = content_with_html(Some("<p>one</p>"), None, stored_message());
        let first = generate(&content_one, &dir.path, false, None);
        let content_two = content_with_html(Some("<p>two</p>"), None, stored_message());
        let second = generate_preview(&PreviewRequest {
            content: &content_two,
            data_dir: &dir.path,
            account_email: "sender@example.com",
            allow_remote: false,
            fetch_attachment: None,
            now: Some(
                chrono::DateTime::parse_from_rfc3339("2026-01-03T03:04:05Z")
                    .unwrap()
                    .with_timezone(&chrono::Utc),
            ),
        })
        .unwrap();
        assert_eq!(first.index_path, second.index_path);
        let body = body_html(&second);
        assert!(body.contains("<p>two</p>"));
        assert!(!body.contains("<p>one</p>"));
        let marker: PreviewMarker = serde_json::from_slice(
            &fs::read(second.index_path.with_file_name(PREVIEW_MARKER_FILE)).unwrap(),
        )
        .unwrap();
        assert_eq!(marker.created_at, "2026-01-03T03:04:05Z");
        let account_dir = second.index_path.parent().unwrap().parent().unwrap();
        let entries: Vec<String> = fs::read_dir(account_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(!entries.iter().any(|name| name.starts_with(".old-")));
        assert!(!entries.iter().any(|name| name.starts_with(".tmp-")));
    }

    #[test]
    fn startup_cleanup_handles_tmp_old_retention_and_ignores_invalid_entries() {
        let dir = TempDir::new("cleanup");
        let content = content_with_html(Some("<p>keep</p>"), None, stored_message());
        let preview = generate(&content, &dir.path, false, None);
        let account_hash = stable_hash("sender@example.com");
        let account_dir = preview
            .index_path
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf();
        let final_dir = preview.index_path.parent().unwrap().to_path_buf();
        let key = preview.key.clone();
        let now = chrono::DateTime::parse_from_rfc3339("2026-01-05T00:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);

        // 临时目录清理。
        let temp_dir = account_dir.join(format!(".tmp-{key}-999-deadbeef"));
        fs::create_dir_all(&temp_dir).unwrap();
        fs::write(temp_dir.join("partial"), b"x").unwrap();
        // 无效 marker 的 .old 不恢复也不删除。
        let invalid_old = account_dir.join(format!(".old-{key}-invalid"));
        fs::create_dir_all(&invalid_old).unwrap();
        fs::write(invalid_old.join(PREVIEW_MARKER_FILE), b"{}").unwrap();
        // 不相关目录/文件不动。
        let unrelated_dir = account_dir.join("unrelated");
        fs::create_dir_all(&unrelated_dir).unwrap();
        fs::write(account_dir.join("note.txt"), b"keep").unwrap();

        // 过期与未过期 final、无效 marker 目录。
        let expired = write_preview_dir(
            &account_dir,
            &account_hash,
            202,
            "1:EXPIRED",
            "2025-12-20T00:00:00Z",
        );
        let fresh = write_preview_dir(
            &account_dir,
            &account_hash,
            203,
            "1:FRESH",
            "2026-01-04T00:00:00Z",
        );
        let invalid_final = account_dir.join(format!("204-{}", stable_hash("1:BAD")));
        fs::create_dir_all(&invalid_final).unwrap();
        fs::write(invalid_final.join(PREVIEW_MARKER_FILE), b"not-json").unwrap();
        fs::write(invalid_final.join("keep.txt"), b"keep").unwrap();

        let warnings = cleanup_previews(&account_dir, &account_hash, now).unwrap();
        assert!(warnings.is_empty(), "warnings={warnings:?}");
        assert!(!temp_dir.exists());
        assert!(invalid_old.exists());
        assert!(unrelated_dir.exists());
        assert!(account_dir.join("note.txt").exists());
        assert!(final_dir.exists());
        assert!(!expired.exists());
        assert!(fresh.exists());
        assert!(invalid_final.exists());
        assert!(account_dir
            .join(".locks")
            .join(format!("{key}.lock"))
            .exists());

        // 最终目录缺失且 marker 有效的 .old 应恢复。
        let old_restore = account_dir.join(format!(".old-{key}-restore"));
        fs::rename(&final_dir, &old_restore).unwrap();
        cleanup_previews(&account_dir, &account_hash, now).unwrap();
        assert!(final_dir.exists());
        assert!(!old_restore.exists());

        // 最终目录存在且 marker 有效的 .old 应删除。
        let old_delete = account_dir.join(format!(".old-{key}-delete"));
        copy_dir(&final_dir, &old_delete);
        cleanup_previews(&account_dir, &account_hash, now).unwrap();
        assert!(final_dir.exists());
        assert!(!old_delete.exists());
        // 无效 .old 仍保留。
        assert!(invalid_old.exists());

        // 最终目录缺失且 marker 无效的 .old 不恢复。
        let invalid_key = format!("205-{}", stable_hash("1:INVALIDOLD"));
        let bad_old = account_dir.join(format!(".old-{invalid_key}-bad"));
        fs::create_dir_all(&bad_old).unwrap();
        fs::write(bad_old.join(PREVIEW_MARKER_FILE), b"{}").unwrap();
        cleanup_previews(&account_dir, &account_hash, now).unwrap();
        assert!(bad_old.exists());
        assert!(!account_dir.join(&invalid_key).exists());
    }

    #[test]
    fn cleanup_skips_entries_with_active_lock() {
        let dir = TempDir::new("lock-skip");
        let content = content_with_html(Some("<p>lock</p>"), None, stored_message());
        let preview = generate(&content, &dir.path, false, None);
        let account_dir = preview
            .index_path
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf();
        let account_hash = stable_hash("sender@example.com");
        let locks_dir = account_dir.join(".locks");
        let key = preview.key.clone();
        let temp_dir = account_dir.join(format!(".tmp-{key}-777-active"));
        fs::create_dir_all(&temp_dir).unwrap();
        let lock = PreviewLock::acquire(
            &locks_dir,
            &key,
            Duration::from_secs(1),
            Duration::from_millis(10),
        )
        .unwrap();
        let now = chrono::DateTime::parse_from_rfc3339("2026-01-05T00:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        cleanup_previews(&account_dir, &account_hash, now).unwrap();
        assert!(temp_dir.exists(), "active lock must protect temp dir");
        drop(lock);
        cleanup_previews(&account_dir, &account_hash, now).unwrap();
        assert!(!temp_dir.exists());
        assert!(preview.index_path.exists());
    }

    #[test]
    fn lock_acquire_times_out_without_touching_final_directory() {
        let dir = TempDir::new("lock-timeout");
        let content = content_with_html(Some("<p>lock</p>"), None, stored_message());
        let preview = generate(&content, &dir.path, false, None);
        let locks_dir = preview
            .index_path
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join(".locks");
        let key = preview.key.clone();
        let first = PreviewLock::acquire(
            &locks_dir,
            &key,
            Duration::from_secs(1),
            Duration::from_millis(10),
        )
        .unwrap();
        let err = PreviewLock::acquire(
            &locks_dir,
            &key,
            Duration::from_millis(30),
            Duration::from_millis(10),
        )
        .unwrap_err();
        assert!(
            matches!(&err, Error::Io(io) if io.kind() == std::io::ErrorKind::TimedOut),
            "err={err:?}"
        );
        assert!(preview.index_path.exists());
        let body_before = body_html(&preview);
        assert_eq!(
            body_before,
            read(&preview.index_path.with_file_name("body.html"))
        );
        drop(first);
        let second = PreviewLock::acquire(
            &locks_dir,
            &key,
            Duration::from_millis(100),
            Duration::from_millis(10),
        )
        .unwrap();
        drop(second);
    }

    #[cfg(unix)]
    #[test]
    fn symlink_attacks_are_rejected_without_touching_targets() {
        use std::os::unix::fs::symlink;

        // final 目录为符号链接。
        {
            let dir = TempDir::new("symlink-final");
            let outside = TempDir::new("symlink-outside");
            let victim = outside.path.join("victim.txt");
            fs::write(&victim, b"keep").unwrap();
            let account_hash = stable_hash("sender@example.com");
            let server_hash = stable_hash("1:EXAMPLE");
            let account_dir = dir.path.join("preview").join(&account_hash);
            fs::create_dir_all(&account_dir).unwrap();
            let final_dir = account_dir.join(format!("101-{server_hash}"));
            symlink(&outside.path, &final_dir).unwrap();
            let content = content_with_html(Some("<p>x</p>"), None, stored_message());
            let err = generate_preview(&PreviewRequest {
                content: &content,
                data_dir: &dir.path,
                account_email: "sender@example.com",
                allow_remote: false,
                fetch_attachment: None,
                now: None,
            })
            .unwrap_err();
            assert!(err.to_string().contains("symlink"), "err={err}");
            assert_eq!(fs::read(&victim).unwrap(), b"keep");
        }

        // 锁文件为符号链接。
        {
            let dir = TempDir::new("symlink-lock");
            let outside = TempDir::new("symlink-lock-outside");
            let victim = outside.path.join("victim.txt");
            fs::write(&victim, b"keep").unwrap();
            let account_hash = stable_hash("sender@example.com");
            let server_hash = stable_hash("1:EXAMPLE");
            let account_dir = dir.path.join("preview").join(&account_hash);
            let locks_dir = account_dir.join(".locks");
            fs::create_dir_all(&locks_dir).unwrap();
            let key = format!("101-{server_hash}");
            symlink(&victim, locks_dir.join(format!("{key}.lock"))).unwrap();
            let content = content_with_html(Some("<p>x</p>"), None, stored_message());
            let err = generate_preview(&PreviewRequest {
                content: &content,
                data_dir: &dir.path,
                account_email: "sender@example.com",
                allow_remote: false,
                fetch_attachment: None,
                now: None,
            })
            .unwrap_err();
            assert!(err.to_string().contains("symlink"), "err={err}");
            assert_eq!(fs::read(&victim).unwrap(), b"keep");
            assert!(!account_dir.join(&key).exists());
        }

        // 账号目录为符号链接。
        {
            let dir = TempDir::new("symlink-account");
            let outside = TempDir::new("symlink-account-outside");
            fs::create_dir_all(outside.path.join("victim.txt")).unwrap();
            let account_hash = stable_hash("sender@example.com");
            let preview_root = dir.path.join("preview");
            fs::create_dir_all(&preview_root).unwrap();
            symlink(&outside.path, preview_root.join(&account_hash)).unwrap();
            let content = content_with_html(Some("<p>x</p>"), None, stored_message());
            let err = generate_preview(&PreviewRequest {
                content: &content,
                data_dir: &dir.path,
                account_email: "sender@example.com",
                allow_remote: false,
                fetch_attachment: None,
                now: None,
            })
            .unwrap_err();
            assert!(err.to_string().contains("symlink"), "err={err}");
            assert!(outside.path.join("victim.txt").exists());
            let entries: Vec<_> = fs::read_dir(&outside.path).unwrap().collect();
            assert_eq!(entries.len(), 1);
        }
    }

    #[test]
    fn injectable_launcher_receives_absolute_index_path_and_reports_failure() {
        struct MockLauncher {
            seen: RefCell<Option<PathBuf>>,
            fail: bool,
        }
        impl BrowserLauncher for MockLauncher {
            fn launch(&self, index_path: &Path) -> Result<()> {
                *self.seen.borrow_mut() = Some(index_path.to_path_buf());
                if self.fail {
                    Err(Error::Config("simulated launch failure".to_string()))
                } else {
                    Ok(())
                }
            }
        }
        let path = PathBuf::from("/tmp/eas-preview/index.html");
        let ok = MockLauncher {
            seen: RefCell::new(None),
            fail: false,
        };
        assert!(launch_with_launcher(&path, &ok));
        assert_eq!(ok.seen.borrow().as_deref(), Some(path.as_path()));
        let bad = MockLauncher {
            seen: RefCell::new(None),
            fail: true,
        };
        assert!(!launch_with_launcher(&path, &bad));
        assert_eq!(bad.seen.borrow().as_deref(), Some(path.as_path()));
    }

    #[test]
    fn header_dynamic_text_and_warnings_are_html_escaped() {
        let dir = TempDir::new("header-escape");
        let mut message = stored_message();
        message.subject = Some("<b>S</b> & \"Q\"".to_string());
        message.from_addr = Some("A & B <a@example.com>".to_string());
        message.to_addrs = vec!["<img src=x> <y@example.com>".to_string()];
        message.attachments = vec![attachment(
            3,
            "<script>alert(1)</script>.pdf",
            Some(10),
            false,
            None,
            None,
        )];
        let mut content = content_with_html(Some("<p>ok</p>"), None, message);
        content.warnings.push("<iframe src=x>".to_string());
        let preview = generate(&content, &dir.path, false, None);
        let index = index_html(&preview);
        assert!(index.contains("&lt;b&gt;S&lt;/b&gt; &amp; &quot;Q&quot;"));
        assert!(index.contains("A &amp; B &lt;a@example.com&gt;"));
        assert!(index.contains("&lt;img src=x&gt; &lt;y@example.com&gt;"));
        assert!(index.contains("&lt;script&gt;alert(1)&lt;/script&gt;.pdf"));
        assert!(index.contains("&lt;iframe src=x&gt;"));
        assert!(!index.contains("<b>S</b>"));
        assert!(!index.contains("<script>alert(1)</script>"));
        assert!(!index.contains("<iframe src=x>"));
    }
}
