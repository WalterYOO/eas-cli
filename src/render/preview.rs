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
#[cfg(not(windows))]
use std::fs::OpenOptions;
use std::fs::{self, File};
use std::io::Read;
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

const MAX_DOM_DEPTH: usize = 200;
const MAX_DOM_NODES: usize = 50_000;
const MAX_STYLE_TEXT_BYTES: usize = 512 * 1024;
const MAX_TOTAL_STYLE_BYTES: usize = 512 * 1024;
const STYLE_BLOCK_OVERHEAD_BYTES: usize = "<style></style>\n".len();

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

#[cfg_attr(windows, allow(dead_code))]
fn publish_preview_dir_with<F>(
    final_dir: &Path,
    temp_dir: &Path,
    old_dir: &Path,
    final_exists: bool,
    mut rename: F,
) -> std::io::Result<()>
where
    F: FnMut(&Path, &Path) -> std::io::Result<()>,
{
    let result = (|| -> std::io::Result<()> {
        if final_exists {
            rename(final_dir, old_dir).map_err(|err| {
                std::io::Error::new(
                    err.kind(),
                    format!(
                        "failed to move existing preview {} to backup: {err}",
                        final_dir.display()
                    ),
                )
            })?;
        }
        if let Err(err) = rename(temp_dir, final_dir) {
            // 第二步失败：尝试还原旧预览；还原也失败时保留 .old-* 供启动清理。
            let mut restore_note = String::new();
            if final_exists {
                match rename(old_dir, final_dir) {
                    Ok(()) => {}
                    Err(restore_err) => {
                        restore_note = format!(
                            "; failed to restore previous preview from {}: {restore_err}",
                            old_dir.display()
                        );
                    }
                }
            }
            return Err(std::io::Error::new(
                err.kind(),
                format!(
                    "failed to publish preview directory {}: {err}{restore_note}",
                    final_dir.display()
                ),
            ));
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = remove_dir_tree(temp_dir);
    }
    result
}

/// Windows 下持有预览关键目录及祖先链句柄的 RAII 守卫（句柄共享模式不含 DELETE，
/// 防止关键区内祖先/关键目录被重命名或 junction 替换）。非 Windows 为空守卫。
#[cfg(windows)]
struct PreviewDirGuard {
    handles: Vec<secure_fs::WindowsHandle>,
}

#[cfg(windows)]
impl PreviewDirGuard {
    /// `ensure_preview_dirs` 依次压入祖先链、preview、account、.locks；
    /// 倒数第二个是 account 目录句柄（整条链均不共享 DELETE，路径对象不会被替换）。
    fn account_dir_handle(&self) -> &secure_fs::WindowsHandle {
        debug_assert!(self.handles.len() >= 2);
        &self.handles[self.handles.len() - 2]
    }
}

#[cfg(windows)]
impl std::fmt::Debug for PreviewDirGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreviewDirGuard")
            .field("handles", &self.handles.len())
            .finish()
    }
}

#[cfg(not(windows))]
#[derive(Debug)]
struct PreviewDirGuard;

/// Windows：持有临时目录自身句柄（带 DELETE、不共享 DELETE），覆盖构建、发布、回滚与失败清理。
/// 非 Windows：占位（路径级保护由既有 O_NOFOLLOW 逻辑负责）。
#[cfg(windows)]
struct PreviewTempGuard {
    handle: secure_fs::WindowsHandle,
}

#[cfg(not(windows))]
struct PreviewTempGuard;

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
    // 持有 data_dir/preview/<account>/.locks 整条链，覆盖后续清理、构建、发布与回滚。
    let preview_dir_guard = ensure_preview_dirs(&data_dir, &account_hash)?;
    let account_dir = preview_root.join(&account_hash);
    let locks_dir = account_dir.join(".locks");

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
    // 创建临时目录后返回的守卫持有其自身句柄（Windows 下同时固定父目录链），
    // 覆盖构建、发布、回滚与失败清理。
    let temp_guard = create_private_temp_dir(&temp_dir, &preview_dir_guard)?;

    let build_result = (|| -> Result<(usize, Vec<String>)> {
        let mut resolver = InlineResolver::new(content, request.fetch_attachment);
        let (body_fragment, styles, remote_blocked) = if let Some(html) = content.body_html() {
            let mut sanitizer = HtmlSanitizer::new(request.allow_remote, &mut resolver);
            let sanitized = sanitizer.sanitize(html);
            for warning in &sanitized.warnings {
                push_warning_unique(&mut warnings, warning);
            }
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
        write_temp_child(&temp_guard, &temp_dir, "body.html", body_html.as_bytes())?;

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
            write_temp_child(&temp_guard, &temp_dir, &stored_name, data)?;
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
        write_temp_child(&temp_guard, &temp_dir, "index.html", index_html.as_bytes())?;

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
        write_temp_child(&temp_guard, &temp_dir, PREVIEW_MARKER_FILE, &marker_bytes)?;
        validate_temp_marker(&temp_guard, &temp_dir, &account_hash, &key)?;

        Ok((remote_blocked, warnings.clone()))
    })();

    let (remote_blocked, mut all_warnings) = match build_result {
        Ok(result) => result,
        Err(err) => {
            let _ = remove_temp_tree(temp_guard, &temp_dir);
            return Err(err);
        }
    };

    let old_name = format!(".old-{key}-{nonce}");
    let old_dir = account_dir.join(&old_name);

    // 替换协议：final 存在则先 rename 到 .old-*；temp rename 为 final；失败还原。
    // 构建完成后任何错误路径统一清理临时目录，避免遗留含预览内容的 .tmp-*。
    #[cfg(windows)]
    {
        // Windows 发布消费 temp_guard，由句柄相对发布/回滚函数负责失败时的临时目录清理。
        publish_preview_dir_windows(
            preview_dir_guard.account_dir_handle(),
            temp_guard,
            &key,
            &temp_name,
            &old_name,
            &temp_dir,
            &final_dir,
            &old_dir,
            &account_hash,
            &mut all_warnings,
        )?;
    }
    #[cfg(not(windows))]
    {
        let publish_result: Result<()> = (|| {
            reject_if_link_like(&old_dir)?;
            let final_exists = match fs::symlink_metadata(&final_dir) {
                Ok(meta) => {
                    if is_link_like(&meta) {
                        return Err(Error::Config(format!(
                            "preview directory {} is a symlink/junction/reparse point; refusing to replace",
                            final_dir.display()
                        )));
                    }
                    if !meta.is_dir() {
                        return Err(Error::Config(format!(
                            "preview path {} exists but is not a directory",
                            final_dir.display()
                        )));
                    }
                    true
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
                Err(err) => return Err(err.into()),
            };

            if let Err(err) = publish_preview_dir_with(
                &final_dir,
                &temp_dir,
                &old_dir,
                final_exists,
                |from, to| fs::rename(from, to),
            ) {
                return Err(Error::Io(err));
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
            Ok(())
        })();
        if let Err(err) = publish_result {
            let _ = remove_temp_tree(temp_guard, &temp_dir);
            return Err(err);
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
    /// 持有锁目录及其祖先链（Windows 下防止锁路径被 junction 交换）。
    _dir_guard: PreviewDirGuard,
}

impl PreviewLock {
    pub fn acquire(
        locks_dir: &Path,
        key: &str,
        timeout: Duration,
        poll_interval: Duration,
    ) -> Result<Self> {
        let dir_guard = ensure_private_directory(locks_dir)?;
        let path = locks_dir.join(format!("{key}.lock"));
        let file = open_lock_file(&path, &dir_guard)?;
        let deadline = Instant::now() + timeout;
        loop {
            match file.try_lock() {
                Ok(()) => {
                    if let Err(err) = revalidate_locked_file(&file, &path) {
                        let _ = file.unlock();
                        return Err(err);
                    }
                    return Ok(Self {
                        file,
                        path,
                        _dir_guard: dir_guard,
                    });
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
        let dir_guard = ensure_private_directory(locks_dir)?;
        let path = locks_dir.join(format!("{key}.lock"));
        let file = open_lock_file(&path, &dir_guard)?;
        match file.try_lock() {
            Ok(()) => {
                if let Err(err) = revalidate_locked_file(&file, &path) {
                    let _ = file.unlock();
                    return Err(err);
                }
                Ok(Some(Self {
                    file,
                    path,
                    _dir_guard: dir_guard,
                }))
            }
            Err(_) => Ok(None),
        }
    }
}

fn revalidate_locked_file(file: &File, path: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        secure_fs::validate_windows_lock_file_handle(raw_file_handle(file), path)
            .map_err(|err| map_windows_lock_error(err, path))?;
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let meta = file.metadata()?;
        if !meta.is_file() || meta.len() != 0 {
            return Err(Error::Config(format!(
                "preview lock file {} changed type or size while locking",
                path.display()
            )));
        }
        Ok(())
    }
}

#[cfg(windows)]
fn raw_file_handle(file: &File) -> windows_sys::Win32::Foundation::HANDLE {
    use std::os::windows::io::AsRawHandle;
    file.as_raw_handle() as windows_sys::Win32::Foundation::HANDLE
}

impl Drop for PreviewLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

#[cfg(unix)]
fn open_lock_file(path: &Path, _parent_guard: &PreviewDirGuard) -> Result<File> {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    let parent = path.parent().ok_or_else(|| {
        Error::Config(format!(
            "preview lock path {} has no parent directory",
            path.display()
        ))
    })?;
    let name = path.file_name().ok_or_else(|| {
        Error::Config(format!(
            "preview lock path {} has no file name",
            path.display()
        ))
    })?;
    let parent_dir = open_dir_nofollow(parent)?;
    let c_name = CString::new(name.as_bytes()).map_err(|_| {
        Error::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("preview lock path contains NUL byte: {}", path.display()),
        ))
    })?;
    let raw = unsafe {
        libc::openat(
            parent_dir.as_raw_fd(),
            c_name.as_ptr(),
            libc::O_RDWR | libc::O_CREAT | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
            0o600,
        )
    };
    if raw < 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ELOOP) || err.raw_os_error() == Some(libc::ENOTDIR) {
            return Err(Error::Config(format!(
                "preview lock path {} is a symlink/junction/reparse point or not a regular file",
                path.display()
            )));
        }
        return Err(Error::Io(std::io::Error::new(
            err.kind(),
            format!("failed to open preview lock file {}: {err}", path.display()),
        )));
    }
    // SAFETY: openat 返回本次调用新建的 fd。
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: fd 有效，stat 指向已初始化的栈内存。
    if unsafe { libc::fstat(fd.as_raw_fd(), &mut stat) } != 0 {
        let err = std::io::Error::last_os_error();
        return Err(Error::Io(std::io::Error::new(
            err.kind(),
            format!(
                "failed to inspect preview lock file {}: {err}",
                path.display()
            ),
        )));
    }
    if stat.st_mode & libc::S_IFMT != libc::S_IFREG {
        return Err(Error::Config(format!(
            "preview lock path {} is not a regular file",
            path.display()
        )));
    }
    if stat.st_size != 0 {
        return Err(Error::Config(format!(
            "preview lock file {} must be zero bytes (found {} bytes)",
            path.display(),
            stat.st_size
        )));
    }
    secure_fs::tighten_file_permissions_fd(fd.as_raw_fd(), path)?;
    let file = File::from(fd);
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() != 0 {
        return Err(Error::Config(format!(
            "preview lock file {} changed type or size while opening",
            path.display()
        )));
    }
    Ok(file)
}

#[cfg(windows)]
fn map_windows_lock_error(err: std::io::Error, path: &Path) -> Error {
    match err.kind() {
        std::io::ErrorKind::InvalidInput | std::io::ErrorKind::InvalidData => {
            Error::Config(err.to_string())
        }
        _ => Error::Io(std::io::Error::new(
            err.kind(),
            format!("failed to open preview lock file {}: {err}", path.display()),
        )),
    }
}

#[cfg(windows)]
fn open_lock_file(path: &Path, _parent_guard: &PreviewDirGuard) -> Result<File> {
    use windows_sys::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_ALWAYS, OPEN_EXISTING,
        READ_CONTROL, WRITE_DAC,
    };

    if path.parent().is_none() {
        return Err(Error::Config(format!(
            "preview lock path {} has no parent directory",
            path.display()
        )));
    }
    // 调用方传入的 `_parent_guard` 已持有锁目录及祖先目录链（不共享 DELETE），
    // 确保从探测、创建、收紧 ACL 到加锁/复核期间路径不会被重命名或替换。

    // 已有对象先以只读、不跟随链接的方式探测，给出明确的类型/长度错误。
    match secure_fs::open_windows_object_nofollow(
        path,
        FILE_READ_ATTRIBUTES | READ_CONTROL,
        FILE_SHARE_READ | FILE_SHARE_WRITE,
        OPEN_EXISTING,
        true,
    ) {
        Ok(probe) => {
            secure_fs::validate_windows_regular_file_handle(probe.raw(), path)
                .map_err(|err| map_windows_lock_error(err, path))?;
            secure_fs::validate_windows_zero_size_handle(probe.raw(), path)
                .map_err(|err| map_windows_lock_error(err, path))?;
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(map_windows_lock_error(err, path)),
    }

    // 打开/创建对象本身：FILE_FLAG_OPEN_REPARSE_POINT 不跟随链接；不共享 DELETE
    // 以固定锁文件对象。所有属性、大小与 DACL 都在同一句柄上校验/收紧。
    let handle = secure_fs::open_windows_object_nofollow(
        path,
        GENERIC_READ | GENERIC_WRITE | READ_CONTROL | WRITE_DAC | FILE_READ_ATTRIBUTES,
        FILE_SHARE_READ | FILE_SHARE_WRITE,
        OPEN_ALWAYS,
        true,
    )
    .map_err(|err| map_windows_lock_error(err, path))?;
    secure_fs::validate_windows_regular_file_handle(handle.raw(), path)
        .map_err(|err| map_windows_lock_error(err, path))?;
    secure_fs::validate_windows_zero_size_handle(handle.raw(), path)
        .map_err(|err| map_windows_lock_error(err, path))?;
    secure_fs::tighten_windows_handle_permissions(handle.raw(), false, path)
        .map_err(|err| map_windows_lock_error(err, path))?;
    secure_fs::validate_windows_lock_file_handle(handle.raw(), path)
        .map_err(|err| map_windows_lock_error(err, path))?;
    let file = handle.into_file();
    // 打开后复查：句柄仍是普通零字节文件且 DACL 私密。
    secure_fs::validate_windows_lock_file_handle(raw_file_handle(&file), path)
        .map_err(|err| map_windows_lock_error(err, path))?;
    Ok(file)
}

#[cfg(not(any(unix, windows)))]
fn open_lock_file(path: &Path, _parent_guard: &PreviewDirGuard) -> Result<File> {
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
        if !meta.is_file() {
            return Err(Error::Config(format!(
                "preview lock path {} is not a regular file",
                path.display()
            )));
        }
        if meta.len() != 0 {
            return Err(Error::Config(format!(
                "preview lock file {} must be zero bytes (found {} bytes)",
                path.display(),
                meta.len()
            )));
        }
    }
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true);
    let file = options.open(path).map_err(|err| {
        Error::Io(std::io::Error::new(
            err.kind(),
            format!("failed to open preview lock file {}: {err}", path.display()),
        ))
    })?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() != 0 {
        return Err(Error::Config(format!(
            "preview lock path {} must be an empty regular file",
            path.display()
        )));
    }
    secure_fs::tighten_file_permissions(path)?;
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

#[cfg(not(windows))]
fn cleanup_previews_at(
    account_dir: &Path,
    account_hash: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<Vec<String>> {
    let mut warnings = Vec::new();
    let locks_dir = account_dir.join(".locks");
    // 先校验并持有 account_dir 及祖先目录链，再执行任何条目读取/删除/恢复操作。
    let _account_dir_guard = match validate_account_dir_chain(account_dir) {
        Ok(guard) => guard,
        Err(Error::Io(err)) if err.kind() == std::io::ErrorKind::NotFound => return Ok(warnings),
        Err(err) => return Err(err),
    };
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
    let _locks_dir_guard = ensure_private_directory(&locks_dir)?;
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

#[cfg(windows)]
fn map_windows_preview_dir_error(err: std::io::Error, path: &Path) -> Error {
    let message = err.to_string();
    if message.contains("reparse point") {
        Error::Config(format!(
            "preview directory {} is a symlink/junction/reparse point; refusing to replace",
            path.display()
        ))
    } else if message.contains("not a directory") {
        Error::Config(format!(
            "preview path {} exists but is not a directory",
            path.display()
        ))
    } else {
        Error::Io(std::io::Error::new(
            err.kind(),
            format!(
                "failed to validate preview directory {}: {err}",
                path.display()
            ),
        ))
    }
}

/// 句柄相对发布：全程持有 account 目录句柄与临时目录句柄（临时 handle 带 DELETE
/// 且不共享 DELETE，直到发布/回滚结束才释放），所有打开、校验、rename、删除均以
/// 已固定句柄相对执行，不解析裸路径，因此不存在 reparse/junction 交换窗口。
#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
fn publish_preview_dir_windows(
    account_handle: &secure_fs::WindowsHandle,
    temp_guard: PreviewTempGuard,
    final_name: &str,
    temp_name: &str,
    old_name: &str,
    temp_dir: &Path,
    final_dir: &Path,
    old_dir: &Path,
    account_hash: &str,
    warnings: &mut Vec<String>,
) -> Result<()> {
    use std::ffi::OsStr;
    use std::io;
    use windows_sys::Win32::Storage::FileSystem::{
        DELETE, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE,
        FILE_TRAVERSE, READ_CONTROL, SYNCHRONIZE,
    };

    let temp_raw = temp_guard.handle.raw();
    let prevalidate = (|| -> Result<(u32, u64)> {
        secure_fs::validate_windows_directory_handle(temp_raw, temp_dir).map_err(|err| {
            Error::Io(io::Error::new(
                err.kind(),
                format!(
                    "preview temp directory {} is not a safe directory: {err}",
                    temp_dir.display()
                ),
            ))
        })?;
        validate_marker_in_handle(temp_raw, temp_dir, account_hash, final_name)?;
        secure_fs::windows_handle_identity(temp_raw, temp_dir).map_err(|err| {
            Error::Io(io::Error::new(
                err.kind(),
                format!(
                    "failed to inspect preview temp directory {}: {err}",
                    temp_dir.display()
                ),
            ))
        })
    })();
    let temp_identity = match prevalidate {
        Ok(identity) => identity,
        Err(err) => {
            let _ = remove_temp_tree(temp_guard, temp_dir);
            return Err(err);
        }
    };

    let final_access = DELETE
        | FILE_LIST_DIRECTORY
        | FILE_TRAVERSE
        | FILE_READ_ATTRIBUTES
        | READ_CONTROL
        | SYNCHRONIZE;
    let final_handle = match secure_fs::open_windows_relative_nofollow(
        account_handle.raw(),
        OsStr::new(final_name),
        final_dir,
        final_access,
        FILE_SHARE_READ | FILE_SHARE_WRITE,
        secure_fs::WindowsRelativeKind::Any,
    ) {
        Ok(handle) => Some(handle),
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => {
            let _ = remove_temp_tree(temp_guard, temp_dir);
            return Err(Error::Io(io::Error::new(
                err.kind(),
                format!(
                    "failed to open existing preview directory {}: {err}",
                    final_dir.display()
                ),
            )));
        }
    };

    let mut old_handle = None;
    if let Some(handle) = final_handle {
        if let Err(err) = secure_fs::validate_windows_directory_handle(handle.raw(), final_dir) {
            drop(handle);
            let _ = remove_temp_tree(temp_guard, temp_dir);
            return Err(map_windows_preview_dir_error(err, final_dir));
        }
        let old_identity = match secure_fs::windows_handle_identity(handle.raw(), final_dir) {
            Ok(identity) => identity,
            Err(err) => {
                drop(handle);
                let _ = remove_temp_tree(temp_guard, temp_dir);
                return Err(Error::Io(io::Error::new(
                    err.kind(),
                    format!(
                        "failed to inspect existing preview directory {}: {err}",
                        final_dir.display()
                    ),
                )));
            }
        };
        if let Err(err) = secure_fs::rename_windows_handle_relative(
            handle.raw(),
            account_handle.raw(),
            OsStr::new(old_name),
            old_dir,
        ) {
            drop(handle);
            let _ = remove_temp_tree(temp_guard, temp_dir);
            return Err(Error::Io(io::Error::new(
                err.kind(),
                format!(
                    "failed to move existing preview {} to backup: {err}",
                    final_dir.display()
                ),
            )));
        }
        // rename 后立即在同一句柄上复核目录类型与对象身份（volume serial + file index）。
        let recheck = (|| -> io::Result<()> {
            let identity = secure_fs::windows_handle_identity(handle.raw(), old_dir)?;
            if identity != old_identity {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "directory identity changed during backup rename",
                ));
            }
            secure_fs::validate_windows_directory_handle(handle.raw(), old_dir)
        })();
        if let Err(err) = recheck {
            let mut restore_note = String::new();
            if let Err(restore_err) = secure_fs::rename_windows_handle_relative(
                handle.raw(),
                account_handle.raw(),
                OsStr::new(final_name),
                final_dir,
            ) {
                restore_note = format!(
                    "; failed to restore previous preview from {}: {restore_err}",
                    old_dir.display()
                );
            }
            drop(handle);
            let _ = remove_temp_tree(temp_guard, temp_dir);
            return Err(Error::Io(io::Error::new(
                err.kind(),
                format!(
                    "preview backup {} validation failed: {err}{restore_note}",
                    old_dir.display()
                ),
            )));
        }
        old_handle = Some(handle);
    }

    if let Err(err) = secure_fs::rename_windows_handle_relative(
        temp_raw,
        account_handle.raw(),
        OsStr::new(final_name),
        final_dir,
    ) {
        let mut restore_note = String::new();
        if let Some(old) = old_handle.take() {
            if let Err(restore_err) = secure_fs::rename_windows_handle_relative(
                old.raw(),
                account_handle.raw(),
                OsStr::new(final_name),
                final_dir,
            ) {
                restore_note = format!(
                    "; failed to restore previous preview from {}: {restore_err}",
                    old_dir.display()
                );
            }
            drop(old);
        }
        let _ = remove_temp_tree(temp_guard, temp_dir);
        return Err(Error::Io(io::Error::new(
            err.kind(),
            format!(
                "failed to publish preview directory {}: {err}{restore_note}",
                final_dir.display()
            ),
        )));
    }

    // 此时 temp 句柄随 rename 指向 final；rename 后复核目录类型、对象身份与 marker。
    let postvalidate = (|| -> Result<()> {
        let identity = secure_fs::windows_handle_identity(temp_raw, final_dir).map_err(|err| {
            Error::Io(io::Error::new(
                err.kind(),
                format!(
                    "failed to inspect published preview directory {}: {err}",
                    final_dir.display()
                ),
            ))
        })?;
        if identity != temp_identity {
            return Err(Error::Config(format!(
                "published preview directory {} identity changed during rename",
                final_dir.display()
            )));
        }
        secure_fs::validate_windows_directory_handle(temp_raw, final_dir).map_err(|err| {
            Error::Io(io::Error::new(
                err.kind(),
                format!(
                    "published preview directory {} is not a safe directory: {err}",
                    final_dir.display()
                ),
            ))
        })?;
        validate_marker_in_handle(temp_raw, final_dir, account_hash, final_name)
    })();
    if let Err(err) = postvalidate {
        match secure_fs::rename_windows_handle_relative(
            temp_raw,
            account_handle.raw(),
            OsStr::new(temp_name),
            temp_dir,
        ) {
            Ok(()) => {
                // 已退回 .tmp-*，恢复旧预览并正常清理临时目录。
                let mut restore_note = String::new();
                if let Some(old) = old_handle.take() {
                    if let Err(restore_err) = secure_fs::rename_windows_handle_relative(
                        old.raw(),
                        account_handle.raw(),
                        OsStr::new(final_name),
                        final_dir,
                    ) {
                        restore_note = format!(
                            "; failed to restore previous preview from {}: {restore_err}",
                            old_dir.display()
                        );
                    }
                    drop(old);
                }
                let _ = remove_temp_tree(temp_guard, temp_dir);
                return Err(Error::Config(format!(
                    "preview publish validation failed for {}: {err}{restore_note}",
                    final_dir.display()
                )));
            }
            Err(rollback_err) => {
                // 无法退回 .tmp-* 时不通过 temp 句柄删除（它当前指向 final），保留对象并
                // 关闭句柄；旧备份句柄也仅关闭，留给后续启动清理恢复/删除。
                drop(temp_guard);
                if let Some(old) = old_handle.take() {
                    drop(old);
                }
                return Err(Error::Io(io::Error::new(
                    rollback_err.kind(),
                    format!(
                        "failed to publish preview directory {}: validation failed ({err}) and rollback rename to {} failed: {rollback_err}",
                        final_dir.display(),
                        temp_dir.display()
                    ),
                )));
            }
        }
    }

    if let Some(old) = old_handle.take() {
        if let Err(err) = secure_fs::delete_windows_tree_handle(old.raw(), old_dir) {
            push_warning_unique_to(
                warnings,
                &format!(
                    "failed to remove preview backup {}: {err}",
                    old_dir.display()
                ),
            );
        }
        // 关闭句柄触发删除（若已成功标记）。
        drop(old);
    }
    // temp 句柄随 temp->final rename 指向 final，仅关闭、不标记删除。
    drop(temp_guard);
    Ok(())
}

#[cfg(windows)]
fn open_relative_preview_dir_for_cleanup(
    account_handle: &secure_fs::WindowsHandle,
    name: &str,
    path: &Path,
    delete_access: bool,
) -> Option<secure_fs::WindowsHandle> {
    use windows_sys::Win32::Storage::FileSystem::{
        DELETE, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE,
        FILE_TRAVERSE, READ_CONTROL, SYNCHRONIZE,
    };

    let mut desired =
        FILE_LIST_DIRECTORY | FILE_TRAVERSE | FILE_READ_ATTRIBUTES | READ_CONTROL | SYNCHRONIZE;
    if delete_access {
        desired |= DELETE;
    }
    let handle = secure_fs::open_windows_relative_nofollow(
        account_handle.raw(),
        std::ffi::OsStr::new(name),
        path,
        desired,
        FILE_SHARE_READ | FILE_SHARE_WRITE,
        secure_fs::WindowsRelativeKind::Directory,
    )
    .ok()?;
    secure_fs::validate_windows_directory_handle(handle.raw(), path).ok()?;
    Some(handle)
}

#[cfg(windows)]
fn cleanup_previews_at(
    account_dir: &Path,
    account_hash: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<Vec<String>> {
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, READ_CONTROL,
        SYNCHRONIZE,
    };

    let mut warnings = Vec::new();
    let absolute_account = std::path::absolute(account_dir).map_err(|err| {
        Error::Io(std::io::Error::new(
            err.kind(),
            format!(
                "failed to resolve preview account directory {}: {err}",
                account_dir.display()
            ),
        ))
    })?;
    let locks_dir = absolute_account.join(".locks");
    // 固定 account_dir 及祖先链（不共享 DELETE），后续相对打开/枚举/删除不会经过可替换路径。
    let _account_chain_guard = match open_dir_chain_pinned_windows(&absolute_account) {
        Ok(guard) => guard,
        Err(Error::Io(err)) if err.kind() == std::io::ErrorKind::NotFound => return Ok(warnings),
        Err(err) => return Err(err),
    };
    let account_handle = match open_existing_private_dir_handle_windows(&absolute_account) {
        Ok(handle) => handle,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(warnings),
        Err(err) => return Err(map_windows_dir_error(err, &absolute_account)),
    };
    let _locks_dir_guard = ensure_private_directory(&locks_dir)?;
    let raw_names =
        secure_fs::list_windows_directory_names(account_handle.raw(), &absolute_account).map_err(
            |err| {
                Error::Io(std::io::Error::new(
                    err.kind(),
                    format!(
                        "failed to enumerate preview account directory {}: {err}",
                        absolute_account.display()
                    ),
                ))
            },
        )?;
    let mut names: Vec<String> = raw_names
        .into_iter()
        .map(|name| name.to_string_lossy().into_owned())
        .collect();
    names.sort();
    for name in names {
        if name == ".locks" || name == "." || name == ".." {
            continue;
        }
        let path = absolute_account.join(&name);
        if let Some(key) = parse_tmp_name(&name) {
            let Some(_lock) = PreviewLock::try_acquire(&locks_dir, &key)? else {
                continue;
            };
            let Some(handle) =
                open_relative_preview_dir_for_cleanup(&account_handle, &name, &path, true)
            else {
                continue;
            };
            if parse_tmp_name(&name).as_deref() != Some(key.as_str()) {
                continue;
            }
            if let Err(err) = secure_fs::delete_windows_tree_handle(handle.raw(), &path) {
                push_warning_unique_to(
                    &mut warnings,
                    &format!(
                        "failed to remove leftover preview temp {}: {err}",
                        path.display()
                    ),
                );
            }
            drop(handle);
            continue;
        }
        if let Some(key) = parse_old_name(&name) {
            let Some(_lock) = PreviewLock::try_acquire(&locks_dir, &key)? else {
                continue;
            };
            let Some(handle) =
                open_relative_preview_dir_for_cleanup(&account_handle, &name, &path, true)
            else {
                continue;
            };
            if parse_old_name(&name).as_deref() != Some(key.as_str()) {
                continue;
            }
            if !marker_matches_key_handle(handle.raw(), &path, account_hash, &key) {
                continue;
            }
            let final_name = key.as_str();
            let final_path = absolute_account.join(final_name);
            let final_exists = match secure_fs::open_windows_relative_nofollow(
                account_handle.raw(),
                std::ffi::OsStr::new(final_name),
                &final_path,
                FILE_READ_ATTRIBUTES | READ_CONTROL | SYNCHRONIZE,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                secure_fs::WindowsRelativeKind::Any,
            ) {
                Ok(_) => true,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
                Err(_) => continue,
            };
            if !final_exists {
                if let Err(err) = secure_fs::rename_windows_handle_relative(
                    handle.raw(),
                    account_handle.raw(),
                    std::ffi::OsStr::new(final_name),
                    &final_path,
                ) {
                    push_warning_unique_to(
                        &mut warnings,
                        &format!("failed to restore preview backup {}: {err}", path.display()),
                    );
                }
            } else if let Err(err) = secure_fs::delete_windows_tree_handle(handle.raw(), &path) {
                push_warning_unique_to(
                    &mut warnings,
                    &format!("failed to remove preview backup {}: {err}", path.display()),
                );
            }
            drop(handle);
            continue;
        }
        if let Some((message_id, _hash)) = parse_final_key(&name) {
            let Some(initial) =
                open_relative_preview_dir_for_cleanup(&account_handle, &name, &path, false)
            else {
                continue;
            };
            let marker = read_valid_marker_from_handle(
                initial.raw(),
                &path,
                account_hash,
                &name,
                message_id,
            );
            drop(initial);
            let Some(marker) = marker else {
                continue;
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
            let Some(handle) =
                open_relative_preview_dir_for_cleanup(&account_handle, &name, &path, true)
            else {
                continue;
            };
            if read_valid_marker_from_handle(handle.raw(), &path, account_hash, &name, message_id)
                .is_none()
            {
                continue;
            }
            if let Err(err) = secure_fs::delete_windows_tree_handle(handle.raw(), &path) {
                push_warning_unique_to(
                    &mut warnings,
                    &format!("failed to remove expired preview {}: {err}", path.display()),
                );
            }
            drop(handle);
        }
    }
    Ok(warnings)
}

#[cfg(not(windows))]
fn marker_matches_key(dir: &Path, account_hash: &str, key: &str) -> bool {
    let Some((message_id, _hash)) = parse_final_key(key) else {
        return false;
    };
    read_valid_marker(dir, account_hash, key, message_id).is_some()
}

#[cfg(windows)]
const MAX_PREVIEW_MARKER_BYTES: usize = 64 * 1024;

fn parse_valid_marker(
    bytes: &[u8],
    account_hash: &str,
    key: &str,
    expected_message_id: i64,
) -> Option<PreviewMarker> {
    let (message_id, server_id_hash) = parse_final_key(key)?;
    if message_id != expected_message_id {
        return None;
    }
    let marker: PreviewMarker = serde_json::from_slice(bytes).ok()?;
    if marker.version != PREVIEW_MARKER_VERSION
        || marker.tool != PREVIEW_TOOL
        || marker.account_hash != account_hash
        || marker.folder_id <= 0
        || marker.message_id != message_id
        || marker.server_id_hash != server_id_hash
        || stable_hash(&marker.server_id) != server_id_hash
        || chrono::DateTime::parse_from_rfc3339(&marker.created_at).is_err()
    {
        return None;
    }
    Some(marker)
}

#[cfg(not(windows))]
fn read_valid_marker(
    dir: &Path,
    account_hash: &str,
    key: &str,
    expected_message_id: i64,
) -> Option<PreviewMarker> {
    let marker_path = dir.join(PREVIEW_MARKER_FILE);
    let meta = fs::symlink_metadata(&marker_path).ok()?;
    if is_link_like(&meta) || !meta.is_file() {
        return None;
    }
    let bytes = fs::read(&marker_path).ok()?;
    parse_valid_marker(&bytes, account_hash, key, expected_message_id)
}

#[cfg(windows)]
fn read_valid_marker_from_handle(
    dir_handle: windows_sys::Win32::Foundation::HANDLE,
    dir_display: &Path,
    account_hash: &str,
    key: &str,
    expected_message_id: i64,
) -> Option<PreviewMarker> {
    let marker_display = dir_display.join(PREVIEW_MARKER_FILE);
    let bytes = secure_fs::read_windows_relative_regular_file(
        dir_handle,
        std::ffi::OsStr::new(PREVIEW_MARKER_FILE),
        &marker_display,
        MAX_PREVIEW_MARKER_BYTES,
    )
    .ok()?;
    parse_valid_marker(&bytes, account_hash, key, expected_message_id)
}

#[cfg(windows)]
fn marker_matches_key_handle(
    dir_handle: windows_sys::Win32::Foundation::HANDLE,
    dir_display: &Path,
    account_hash: &str,
    key: &str,
) -> bool {
    let Some((message_id, _hash)) = parse_final_key(key) else {
        return false;
    };
    read_valid_marker_from_handle(dir_handle, dir_display, account_hash, key, message_id).is_some()
}

#[cfg(not(windows))]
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

#[cfg(windows)]
fn validate_marker_in_handle(
    dir_handle: windows_sys::Win32::Foundation::HANDLE,
    dir_display: &Path,
    account_hash: &str,
    key: &str,
) -> Result<()> {
    let Some((message_id, _)) = parse_final_key(key) else {
        return Err(Error::Config(format!("invalid preview key {key}")));
    };
    if read_valid_marker_from_handle(dir_handle, dir_display, account_hash, key, message_id)
        .is_none()
    {
        return Err(Error::Config(format!(
            "preview marker in {} is missing or does not match directory",
            dir_display.display()
        )));
    }
    Ok(())
}

#[cfg(windows)]
fn validate_temp_marker(
    temp_guard: &PreviewTempGuard,
    temp_dir: &Path,
    account_hash: &str,
    key: &str,
) -> Result<()> {
    validate_marker_in_handle(temp_guard.handle.raw(), temp_dir, account_hash, key)
}

#[cfg(not(windows))]
fn validate_temp_marker(
    _temp_guard: &PreviewTempGuard,
    temp_dir: &Path,
    account_hash: &str,
    key: &str,
) -> Result<()> {
    validate_marker_in_dir(temp_dir, account_hash, key)
}

#[cfg(windows)]
fn write_temp_child(
    temp_guard: &PreviewTempGuard,
    temp_dir: &Path,
    name: &str,
    bytes: &[u8],
) -> Result<()> {
    secure_fs::write_private_file_relative_windows(
        temp_guard.handle.raw(),
        std::ffi::OsStr::new(name),
        &temp_dir.join(name),
        bytes,
    )
}

#[cfg(not(windows))]
fn write_temp_child(
    _temp_guard: &PreviewTempGuard,
    temp_dir: &Path,
    name: &str,
    bytes: &[u8],
) -> Result<()> {
    secure_fs::write_private_file(&temp_dir.join(name), bytes)
}

#[cfg(windows)]
fn remove_temp_tree(temp_guard: PreviewTempGuard, temp_dir: &Path) -> std::io::Result<()> {
    let result = secure_fs::delete_windows_tree_handle(temp_guard.handle.raw(), temp_dir);
    // 关闭根目录句柄以完成删除标记（FileDispositionInfo/Ex）。
    drop(temp_guard);
    result
}

#[cfg(not(windows))]
fn remove_temp_tree(_temp_guard: PreviewTempGuard, temp_dir: &Path) -> std::io::Result<()> {
    remove_dir_tree(temp_dir)
}

#[cfg(unix)]
fn open_dir_nofollow(path: &Path) -> Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut options = OpenOptions::new();
    options
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC);
    let file = options.open(path).map_err(|err| {
        if err.raw_os_error() == Some(libc::ELOOP) || err.raw_os_error() == Some(libc::ENOTDIR) {
            Error::Config(format!(
                "preview path {} is a symlink/junction/reparse point or not a directory",
                path.display()
            ))
        } else if err.kind() == std::io::ErrorKind::NotFound {
            Error::Io(std::io::Error::new(
                err.kind(),
                format!("preview directory {} does not exist: {err}", path.display()),
            ))
        } else {
            Error::Io(std::io::Error::new(
                err.kind(),
                format!(
                    "failed to open preview directory {} without following links: {err}",
                    path.display()
                ),
            ))
        }
    })?;
    let meta = file.metadata()?;
    if !meta.is_dir() {
        return Err(Error::Config(format!(
            "preview path {} exists but is not a directory",
            path.display()
        )));
    }
    Ok(file)
}

#[cfg(unix)]
fn open_or_create_private_child_dir(
    parent: &File,
    name: &std::ffi::OsStr,
    display: &Path,
) -> Result<File> {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    let c_name = CString::new(name.as_bytes()).map_err(|_| {
        Error::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("preview path contains NUL byte: {}", display.display()),
        ))
    })?;
    let parent_fd = parent.as_raw_fd();
    loop {
        let raw = unsafe {
            libc::openat(
                parent_fd,
                c_name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if raw >= 0 {
            // SAFETY: openat 返回本次调用新建的 fd。
            let fd = unsafe { OwnedFd::from_raw_fd(raw) };
            secure_fs::tighten_dir_permissions_fd(fd.as_raw_fd(), display)?;
            return Ok(File::from(fd));
        }
        let err = std::io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::ENOENT) => {
                let made = unsafe { libc::mkdirat(parent_fd, c_name.as_ptr(), 0o700) };
                if made != 0 {
                    let mkerr = std::io::Error::last_os_error();
                    if mkerr.raw_os_error() == Some(libc::EEXIST) {
                        continue;
                    }
                    return Err(Error::Io(std::io::Error::new(
                        mkerr.kind(),
                        format!(
                            "failed to create private directory {}: {mkerr}",
                            display.display()
                        ),
                    )));
                }
                continue;
            }
            Some(libc::ELOOP) | Some(libc::ENOTDIR) => {
                return Err(Error::Config(format!(
                    "preview path {} is a symlink/junction/reparse point or not a directory",
                    display.display()
                )))
            }
            _ => {
                return Err(Error::Io(std::io::Error::new(
                    err.kind(),
                    format!(
                        "failed to open preview directory {} without following links: {err}",
                        display.display()
                    ),
                )))
            }
        }
    }
}

#[cfg(unix)]
fn ensure_private_chain(root: &Path, components: &[&str]) -> Result<()> {
    if !root.exists() {
        fs::create_dir_all(root)?;
    }
    let mut dir = open_dir_nofollow(root)?;
    let mut current = root.to_path_buf();
    for component in components {
        current.push(component);
        dir = open_or_create_private_child_dir(&dir, std::ffi::OsStr::new(component), &current)?;
    }
    Ok(())
}

#[cfg(unix)]
fn ensure_preview_dirs(data_dir: &Path, account_hash: &str) -> Result<PreviewDirGuard> {
    ensure_private_chain(data_dir, &["preview", account_hash, ".locks"])?;
    Ok(PreviewDirGuard)
}

#[cfg(windows)]
fn windows_path_prefixes(path: &Path) -> Vec<PathBuf> {
    use std::path::Component;
    let mut prefixes = Vec::new();
    let mut current = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(_) => {
                current.push(component.as_os_str());
                continue;
            }
            Component::RootDir | Component::Normal(_) | Component::ParentDir => {
                current.push(component.as_os_str());
            }
            Component::CurDir => continue,
        }
        if !current.as_os_str().is_empty() {
            prefixes.push(current.clone());
        }
    }
    prefixes
}

#[cfg(windows)]
fn map_windows_dir_error(err: std::io::Error, path: &Path) -> Error {
    match err.kind() {
        std::io::ErrorKind::InvalidInput | std::io::ErrorKind::InvalidData => {
            Error::Config(err.to_string())
        }
        std::io::ErrorKind::NotFound => Error::Io(std::io::Error::new(
            err.kind(),
            format!("preview directory {} does not exist: {err}", path.display()),
        )),
        _ => Error::Io(std::io::Error::new(
            err.kind(),
            format!(
                "failed to open preview directory {} without following links: {err}",
                path.display()
            ),
        )),
    }
}

#[cfg(windows)]
fn open_pinned_dir_readonly_windows(path: &Path) -> Result<secure_fs::WindowsHandle> {
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING, READ_CONTROL,
    };
    let handle = secure_fs::open_windows_object_nofollow(
        path,
        FILE_READ_ATTRIBUTES | READ_CONTROL,
        FILE_SHARE_READ | FILE_SHARE_WRITE,
        OPEN_EXISTING,
        true,
    )
    .map_err(|err| map_windows_dir_error(err, path))?;
    secure_fs::validate_windows_directory_handle(handle.raw(), path)
        .map_err(|err| map_windows_dir_error(err, path))?;
    Ok(handle)
}

/// 从盘符/UNC 根开始逐级以 `FILE_FLAG_OPEN_REPARSE_POINT` 打开并持有全部祖先目录句柄；
/// 不共享 DELETE，使整条目录链在校验与后续操作期间不能被重命名或替换。
#[cfg(windows)]
fn open_dir_chain_pinned_windows(path: &Path) -> Result<PreviewDirGuard> {
    let absolute = std::path::absolute(path).map_err(|err| {
        Error::Io(std::io::Error::new(
            err.kind(),
            format!("failed to resolve preview path {}: {err}", path.display()),
        ))
    })?;
    let mut handles = Vec::new();
    for prefix in windows_path_prefixes(&absolute) {
        handles.push(open_pinned_dir_readonly_windows(&prefix)?);
    }
    Ok(PreviewDirGuard { handles })
}

/// 先逐级打开/创建普通目录祖先链并持有所有句柄；创建缺失子目录前其父目录已在
/// 守卫内固定（不共享 DELETE），避免按路径创建时被祖先 junction 交换。
#[cfg(windows)]
fn ensure_normal_dir_prefix_chain_windows(absolute: &Path) -> Result<PreviewDirGuard> {
    let mut handles = Vec::new();
    for prefix in windows_path_prefixes(absolute) {
        let handle = match open_pinned_dir_readonly_windows(&prefix) {
            Ok(handle) => handle,
            Err(Error::Io(err)) if err.kind() == std::io::ErrorKind::NotFound => {
                if handles.is_empty() {
                    return Err(Error::Io(std::io::Error::new(
                        err.kind(),
                        format!(
                            "preview directory root {} does not exist: {err}",
                            prefix.display()
                        ),
                    )));
                }
                match fs::create_dir(&prefix) {
                    Ok(()) => {}
                    Err(create_err) if create_err.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(create_err) => {
                        return Err(Error::Io(std::io::Error::new(
                            create_err.kind(),
                            format!(
                                "failed to create preview directory {}: {create_err}",
                                prefix.display()
                            ),
                        )))
                    }
                }
                open_pinned_dir_readonly_windows(&prefix)?
            }
            Err(err) => return Err(err),
        };
        handles.push(handle);
    }
    Ok(PreviewDirGuard { handles })
}

#[cfg(windows)]
fn open_existing_private_dir_handle_windows(
    path: &Path,
) -> std::io::Result<secure_fs::WindowsHandle> {
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ADD_FILE, FILE_ADD_SUBDIRECTORY, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES,
        FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TRAVERSE, OPEN_EXISTING, READ_CONTROL, SYNCHRONIZE,
        WRITE_DAC,
    };
    // account 句柄同时作为后续句柄相对打开/创建/枚举的根，需带目录列表与新建子项权限；
    // 共享模式不含 DELETE，使目录在校验与发布期间不能被替换。
    let handle = secure_fs::open_windows_object_nofollow(
        path,
        FILE_LIST_DIRECTORY
            | FILE_ADD_FILE
            | FILE_ADD_SUBDIRECTORY
            | FILE_TRAVERSE
            | FILE_READ_ATTRIBUTES
            | READ_CONTROL
            | WRITE_DAC
            | SYNCHRONIZE,
        FILE_SHARE_READ | FILE_SHARE_WRITE,
        OPEN_EXISTING,
        true,
    )?;
    secure_fs::validate_windows_directory_handle(handle.raw(), path)?;
    secure_fs::tighten_windows_handle_permissions(handle.raw(), true, path)?;
    secure_fs::validate_windows_directory_handle(handle.raw(), path)?;
    Ok(handle)
}

#[cfg(windows)]
fn open_or_create_private_dir_handle_windows(path: &Path) -> Result<secure_fs::WindowsHandle> {
    loop {
        match open_existing_private_dir_handle_windows(path) {
            Ok(handle) => return Ok(handle),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                match secure_fs::create_private_dir(path) {
                    Ok(()) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(err) => {
                        return Err(Error::Io(std::io::Error::new(
                            err.kind(),
                            format!(
                                "failed to create private directory {}: {err}",
                                path.display()
                            ),
                        )))
                    }
                }
            }
            Err(err) => return Err(map_windows_dir_error(err, path)),
        }
    }
}

#[cfg(windows)]
fn ensure_preview_dirs(data_dir: &Path, account_hash: &str) -> Result<PreviewDirGuard> {
    let absolute = std::path::absolute(data_dir).map_err(|err| {
        Error::Io(std::io::Error::new(
            err.kind(),
            format!(
                "failed to resolve preview data directory {}: {err}",
                data_dir.display()
            ),
        ))
    })?;
    let mut guard = ensure_normal_dir_prefix_chain_windows(&absolute)?;
    let mut current = absolute;
    for component in ["preview", account_hash, ".locks"] {
        current.push(component);
        // 父目录链已在 guard 中固定；按路径创建/打开子目录不会经过可被替换的祖先。
        guard
            .handles
            .push(open_or_create_private_dir_handle_windows(&current)?);
    }
    Ok(guard)
}

#[cfg(not(any(unix, windows)))]
fn ensure_preview_dirs(data_dir: &Path, account_hash: &str) -> Result<PreviewDirGuard> {
    let preview_root = data_dir.join("preview");
    ensure_private_directory(&preview_root)?;
    let account_dir = preview_root.join(account_hash);
    ensure_private_directory(&account_dir)?;
    let locks_dir = account_dir.join(".locks");
    ensure_private_directory(&locks_dir)?;
    Ok(PreviewDirGuard)
}

#[cfg(unix)]
fn ensure_private_directory(path: &Path) -> Result<PreviewDirGuard> {
    let parent = path.parent().ok_or_else(|| {
        Error::Config(format!(
            "preview path {} has no parent directory",
            path.display()
        ))
    })?;
    let name = path.file_name().ok_or_else(|| {
        Error::Config(format!("preview path {} has no file name", path.display()))
    })?;
    let parent_dir = open_dir_nofollow(parent)?;
    let _child = open_or_create_private_child_dir(&parent_dir, name, path)?;
    Ok(PreviewDirGuard)
}

#[cfg(windows)]
fn ensure_private_directory(path: &Path) -> Result<PreviewDirGuard> {
    let parent = path.parent().ok_or_else(|| {
        Error::Config(format!(
            "preview path {} has no parent directory",
            path.display()
        ))
    })?;
    let mut guard = open_dir_chain_pinned_windows(parent)?;
    guard
        .handles
        .push(open_or_create_private_dir_handle_windows(path)?);
    Ok(guard)
}

#[cfg(not(any(unix, windows)))]
fn ensure_private_directory(path: &Path) -> Result<PreviewDirGuard> {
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
            Ok(PreviewDirGuard)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            match secure_fs::create_private_dir(path) {
                Ok(()) => Ok(PreviewDirGuard),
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

#[cfg(unix)]
fn create_private_temp_dir(
    temp_dir: &Path,
    _account_guard: &PreviewDirGuard,
) -> Result<PreviewTempGuard> {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    let parent = temp_dir.parent().ok_or_else(|| {
        Error::Config(format!(
            "preview temp path {} has no parent directory",
            temp_dir.display()
        ))
    })?;
    let name = temp_dir.file_name().ok_or_else(|| {
        Error::Config(format!(
            "preview temp path {} has no file name",
            temp_dir.display()
        ))
    })?;
    let parent_dir = open_dir_nofollow(parent)?;
    let c_name = CString::new(name.as_bytes()).map_err(|_| {
        Error::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "preview temp path contains NUL byte: {}",
                temp_dir.display()
            ),
        ))
    })?;
    let made = unsafe { libc::mkdirat(parent_dir.as_raw_fd(), c_name.as_ptr(), 0o700) };
    if made != 0 {
        let err = std::io::Error::last_os_error();
        return Err(Error::Io(std::io::Error::new(
            err.kind(),
            format!(
                "failed to create preview temp directory {}: {err}",
                temp_dir.display()
            ),
        )));
    }
    let raw = unsafe {
        libc::openat(
            parent_dir.as_raw_fd(),
            c_name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if raw < 0 {
        let err = std::io::Error::last_os_error();
        let _ = fs::remove_dir(temp_dir);
        return Err(Error::Io(std::io::Error::new(
            err.kind(),
            format!(
                "failed to open new preview temp directory {}: {err}",
                temp_dir.display()
            ),
        )));
    }
    // SAFETY: openat 返回本次调用新建的 fd。
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    if let Err(err) = secure_fs::tighten_dir_permissions_fd(fd.as_raw_fd(), temp_dir) {
        drop(fd);
        let _ = fs::remove_dir(temp_dir);
        return Err(err);
    }
    Ok(PreviewTempGuard)
}

#[cfg(windows)]
fn create_private_temp_dir(
    temp_dir: &Path,
    account_guard: &PreviewDirGuard,
) -> Result<PreviewTempGuard> {
    let name = temp_dir.file_name().ok_or_else(|| {
        Error::Config(format!(
            "preview temp path {} has no file name",
            temp_dir.display()
        ))
    })?;
    // 以已固定的 account 目录句柄为根相对创建 temp，返回的句柄带 DELETE 且不共享
    // DELETE，全程持有以阻止 temp 被替换；上层 preview_dir_guard 同时固定祖先链。
    let handle = secure_fs::create_windows_private_relative_dir(
        account_guard.account_dir_handle().raw(),
        name,
        temp_dir,
    )
    .map_err(|err| {
        Error::Io(std::io::Error::new(
            err.kind(),
            format!(
                "failed to create preview temp directory {}: {err}",
                temp_dir.display()
            ),
        ))
    })?;
    Ok(PreviewTempGuard { handle })
}

#[cfg(not(any(unix, windows)))]
fn create_private_temp_dir(
    temp_dir: &Path,
    _account_guard: &PreviewDirGuard,
) -> Result<PreviewTempGuard> {
    secure_fs::create_private_dir(temp_dir).map_err(|err| {
        Error::Io(std::io::Error::new(
            err.kind(),
            format!(
                "failed to create preview temp directory {}: {err}",
                temp_dir.display()
            ),
        ))
    })?;
    Ok(PreviewTempGuard)
}

#[cfg(unix)]
fn validate_account_dir_chain(account_dir: &Path) -> Result<PreviewDirGuard> {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    let parent = account_dir.parent().ok_or_else(|| {
        Error::Config(format!(
            "preview account path {} has no parent directory",
            account_dir.display()
        ))
    })?;
    let name = account_dir.file_name().ok_or_else(|| {
        Error::Config(format!(
            "preview account path {} has no file name",
            account_dir.display()
        ))
    })?;
    let parent_dir = open_dir_nofollow(parent)?;
    let c_name = CString::new(name.as_bytes()).map_err(|_| {
        Error::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("preview path contains NUL byte: {}", account_dir.display()),
        ))
    })?;
    let raw = unsafe {
        libc::openat(
            parent_dir.as_raw_fd(),
            c_name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if raw < 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ELOOP) || err.raw_os_error() == Some(libc::ENOTDIR) {
            return Err(Error::Config(format!(
                "preview account directory {} is a symlink/junction/reparse point or not a directory",
                account_dir.display()
            )));
        }
        return Err(Error::Io(std::io::Error::new(
            err.kind(),
            format!(
                "failed to open preview account directory {}: {err}",
                account_dir.display()
            ),
        )));
    }
    // SAFETY: openat 返回本次调用新建的 fd。
    let _fd = unsafe { OwnedFd::from_raw_fd(raw) };
    Ok(PreviewDirGuard)
}

#[cfg(windows)]
#[allow(dead_code)]
fn validate_account_dir_chain(account_dir: &Path) -> Result<PreviewDirGuard> {
    open_dir_chain_pinned_windows(account_dir)
}

#[cfg(not(any(unix, windows)))]
fn validate_account_dir_chain(_account_dir: &Path) -> Result<PreviewDirGuard> {
    Ok(PreviewDirGuard)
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
        link_like || meta.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        link_like
    }
}

#[cfg(not(windows))]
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

/// Windows 清理入口：固定父目录链后相对打开候选目录（不跟随 reparse），
/// 通过目录句柄枚举并标记子树删除；不做“路径复查后再递归路径删除”。
#[cfg(windows)]
#[allow(dead_code)]
fn remove_dir_tree(path: &Path) -> std::io::Result<()> {
    use std::io;
    use windows_sys::Win32::Storage::FileSystem::{
        DELETE, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE,
        FILE_TRAVERSE, READ_CONTROL, SYNCHRONIZE,
    };

    let absolute = std::path::absolute(path)?;
    let parent = absolute.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("path {} has no parent directory", path.display()),
        )
    })?;
    let name = absolute.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("path {} has no file name", path.display()),
        )
    })?;
    let parent_guard = match open_dir_chain_pinned_windows(parent) {
        Ok(guard) => guard,
        Err(Error::Io(err)) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(Error::Io(err)) => return Err(err),
        Err(Error::Config(message)) => {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, message))
        }
        Err(err) => return Err(io::Error::other(err.to_string())),
    };
    let parent_handle = parent_guard.handles.last().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("path {} has no pinned parent handle", path.display()),
        )
    })?;
    let handle = match secure_fs::open_windows_relative_nofollow(
        parent_handle.raw(),
        name,
        &absolute,
        DELETE
            | FILE_LIST_DIRECTORY
            | FILE_TRAVERSE
            | FILE_READ_ATTRIBUTES
            | READ_CONTROL
            | SYNCHRONIZE,
        FILE_SHARE_READ | FILE_SHARE_WRITE,
        secure_fs::WindowsRelativeKind::Any,
    ) {
        Ok(handle) => handle,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    if let Err(err) = secure_fs::validate_windows_directory_handle(handle.raw(), &absolute) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "refusing to traverse link-like path {}: {err}",
                absolute.display()
            ),
        ));
    }
    secure_fs::delete_windows_tree_handle(handle.raw(), &absolute)?;
    // 关闭根目录句柄以完成删除标记（FileDispositionInfo/Ex）。
    drop(handle);
    Ok(())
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
        let entry_index = self.find_entry_index(&cid);
        // 统一按实际命中的附件 canonical CID 缓存：大小写回退与后续精确请求共享同一结果，
        // 避免重复读取/编码与重复计入 unique_count。
        let cache_key = entry_index
            .and_then(|index| {
                self.content.attachments[index]
                    .content_id
                    .as_deref()
                    .and_then(crate::html_doc::normalize_content_id)
            })
            .unwrap_or_else(|| cid.clone());
        if let Some(cached) = self.cache.get(&cache_key) {
            return cached.clone();
        }
        let result = self.resolve_uncached(&cid, entry_index);
        self.cache.insert(cache_key, result.clone());
        result
    }

    fn resolve_uncached(&mut self, cid: &str, entry_index: Option<usize>) -> ResolvedCid {
        let Some(entry_index) = entry_index else {
            if self.unique_count >= MAX_INLINE_IMAGE_COUNT {
                self.push_warning(format!(
                    "inline image limit reached ({} unique cid); not embedding cid: {cid}",
                    MAX_INLINE_IMAGE_COUNT
                ));
                return ResolvedCid {
                    data_uri: None,
                    name: None,
                    found: false,
                };
            }
            self.unique_count += 1;
            self.push_warning(format!("inline image not found for cid: {cid}"));
            return ResolvedCid {
                data_uri: None,
                name: None,
                found: false,
            };
        };
        let (name, source) = {
            let entry = &self.content.attachments[entry_index];
            (entry.name.clone(), entry.source)
        };
        if self.unique_count >= MAX_INLINE_IMAGE_COUNT {
            self.push_warning(format!(
                "inline image limit reached ({} unique cid); not embedding cid: {cid}",
                MAX_INLINE_IMAGE_COUNT
            ));
            return ResolvedCid {
                data_uri: None,
                name: Some(name),
                found: true,
            };
        }
        self.unique_count += 1;

        let (metadata_size, inner_mime, pending_attachment) =
            if source == crate::render::AttachmentSource::SmimeInner {
                let (metadata_size, mime, data_len) = {
                    let entry = &self.content.attachments[entry_index];
                    (
                        entry.size,
                        entry.mime.clone().unwrap_or_default(),
                        entry.data.as_ref().map_or(0, Vec::len),
                    )
                };
                if data_len > MAX_INLINE_IMAGE_BYTES {
                    self.push_warning(format!(
                        "inline image {} exceeds single-image limit ({} bytes); not embedding",
                        name, MAX_INLINE_IMAGE_BYTES
                    ));
                    return ResolvedCid {
                        data_uri: None,
                        name: Some(name),
                        found: true,
                    };
                }
                let metadata_size = Some(metadata_size.max(data_len as u64));
                (metadata_size, Some(mime), None)
            } else {
                let entry_id = self.content.attachments[entry_index].id;
                let attachment = self
                    .content
                    .message
                    .attachments
                    .iter()
                    .find(|attachment| Some(attachment.id) == entry_id)
                    .cloned();
                let Some(attachment) = attachment else {
                    self.push_warning(format!("inline image attachment is missing for cid: {cid}"));
                    return ResolvedCid {
                        data_uri: None,
                        name: Some(name),
                        found: true,
                    };
                };
                (attachment.size.map(u64::from), None, Some(attachment))
            };

        // 元数据估算超限时不 Fetch/不内嵌。
        if let Some(size) = metadata_size {
            if size > MAX_INLINE_IMAGE_BYTES as u64 {
                self.push_warning(format!(
                    "inline image {} exceeds single-image limit ({} bytes); not embedding",
                    name, MAX_INLINE_IMAGE_BYTES
                ));
                return ResolvedCid {
                    data_uri: None,
                    name: Some(name),
                    found: true,
                };
            }
            let base = self.committed_total.max(self.estimated_total);
            if base.saturating_add(size as usize) > MAX_INLINE_IMAGE_TOTAL_BYTES {
                self.push_warning(format!(
                    "inline image {} would exceed total inline image limit ({} bytes); not embedding",
                    name, MAX_INLINE_IMAGE_TOTAL_BYTES
                ));
                return ResolvedCid {
                    data_uri: None,
                    name: Some(name),
                    found: true,
                };
            }
        }

        let bytes_result = if let Some(attachment) = pending_attachment {
            self.load_message_attachment(&attachment)
        } else {
            Ok(self.content.attachments[entry_index]
                .data
                .clone()
                .unwrap_or_default())
        };
        let bytes = match bytes_result {
            Ok(bytes) => bytes,
            Err(err) => {
                self.push_warning(format!(
                    "failed to load inline image {} (cid: {cid}): {err}",
                    name
                ));
                return ResolvedCid {
                    data_uri: None,
                    name: Some(name),
                    found: true,
                };
            }
        };

        if bytes.len() > MAX_INLINE_IMAGE_BYTES {
            self.push_warning(format!(
                "inline image {} exceeds single-image limit ({} bytes); not embedding",
                name, MAX_INLINE_IMAGE_BYTES
            ));
            return ResolvedCid {
                data_uri: None,
                name: Some(name),
                found: true,
            };
        }
        if self.committed_total.saturating_add(bytes.len()) > MAX_INLINE_IMAGE_TOTAL_BYTES {
            self.push_warning(format!(
                "inline image {} would exceed total inline image limit ({} bytes); not embedding",
                name, MAX_INLINE_IMAGE_TOTAL_BYTES
            ));
            return ResolvedCid {
                data_uri: None,
                name: Some(name),
                found: true,
            };
        }

        let Some(kind) = RasterKind::from_magic(&bytes) else {
            self.push_warning(format!(
                "inline image {} is not a supported raster image (png/jpeg/gif/webp); showing placeholder",
                name
            ));
            return ResolvedCid {
                data_uri: None,
                name: Some(name),
                found: true,
            };
        };

        if let Some(mime) = inner_mime.as_deref() {
            let normalized_mime = normalize_mime(mime);
            if normalized_mime.is_empty() {
                self.push_warning(format!(
                    "inline image {} has an empty MIME type; showing placeholder",
                    name
                ));
                return ResolvedCid {
                    data_uri: None,
                    name: Some(name),
                    found: true,
                };
            }
            if !kind.mime_matches(&normalized_mime) {
                self.push_warning(format!(
                    "inline image {} MIME ({}) does not match image content; showing placeholder",
                    name, mime
                ));
                return ResolvedCid {
                    data_uri: None,
                    name: Some(name),
                    found: true,
                };
            }
        }

        self.committed_total += bytes.len();
        self.estimated_total += metadata_size.unwrap_or(bytes.len() as u64) as usize;
        let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
        ResolvedCid {
            data_uri: Some(format!("data:{};base64,{encoded}", kind.mime())),
            name: Some(name),
            found: true,
        }
    }

    fn load_message_attachment(&self, attachment: &StoredAttachment) -> Result<Vec<u8>> {
        if let Some(local_path) = attachment.local_path.as_deref() {
            match read_image_file_limited(Path::new(local_path)) {
                Ok(bytes) => return Ok(bytes),
                Err(Error::Config(message)) => return Err(Error::Config(message)),
                Err(_) => {}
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

    fn source_for_lookup(&self) -> crate::render::AttachmentSource {
        if self.content.authoritative_inner {
            crate::render::AttachmentSource::SmimeInner
        } else {
            crate::render::AttachmentSource::Message
        }
    }

    fn find_entry_index(&self, cid: &str) -> Option<usize> {
        crate::render::find_cid_attachment_index(
            &self.content.attachments,
            self.source_for_lookup(),
            true,
            cid,
        )
    }

    fn push_warning(&mut self, warning: String) {
        let cleaned = sanitize_inline(&warning);
        if !cleaned.is_empty() && !self.warnings.contains(&cleaned) {
            self.warnings.push(cleaned);
        }
    }
}

fn read_image_file_limited(path: &Path) -> Result<Vec<u8>> {
    let file = File::open(path).map_err(|err| {
        Error::Io(std::io::Error::new(
            err.kind(),
            format!("failed to open inline image {}: {err}", path.display()),
        ))
    })?;
    let meta = file.metadata().map_err(|err| {
        Error::Io(std::io::Error::new(
            err.kind(),
            format!("failed to inspect inline image {}: {err}", path.display()),
        ))
    })?;
    if !meta.is_file() {
        return Err(Error::Config(format!(
            "inline image {} is not a regular file",
            path.display()
        )));
    }
    if meta.len() > MAX_INLINE_IMAGE_BYTES as u64 {
        return Err(Error::Config(format!(
            "inline image {} exceeds single-image limit ({} bytes)",
            path.display(),
            MAX_INLINE_IMAGE_BYTES
        )));
    }
    let mut bytes = Vec::new();
    file.take(MAX_INLINE_IMAGE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| {
            Error::Io(std::io::Error::new(
                err.kind(),
                format!("failed to read inline image {}: {err}", path.display()),
            ))
        })?;
    if bytes.len() > MAX_INLINE_IMAGE_BYTES {
        return Err(Error::Config(format!(
            "inline image {} exceeds single-image limit ({} bytes)",
            path.display(),
            MAX_INLINE_IMAGE_BYTES
        )));
    }
    Ok(bytes)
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
    warnings: Vec<String>,
}

struct HtmlSanitizer<'a, 'b> {
    allow_remote: bool,
    resolver: &'a mut InlineResolver<'b>,
    styles: Vec<String>,
    style_bytes_used: usize,
    style_budget_exceeded: bool,
    remote_blocked: usize,
    warnings: Vec<String>,
}

impl<'a, 'b> HtmlSanitizer<'a, 'b> {
    fn new(allow_remote: bool, resolver: &'a mut InlineResolver<'b>) -> Self {
        Self {
            allow_remote,
            resolver,
            styles: Vec::new(),
            style_bytes_used: 0,
            style_budget_exceeded: false,
            remote_blocked: 0,
            warnings: Vec::new(),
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
        self.walk_iterative(body, &mut out);
        SanitizedDocument {
            fragment: out,
            styles: std::mem::take(&mut self.styles),
            remote_blocked: self.remote_blocked,
            warnings: std::mem::take(&mut self.warnings),
        }
    }

    fn note_traversal_limit(&mut self, reason: &str) {
        push_warning_unique(
            &mut self.warnings,
            &format!("HTML sanitization degraded: {reason}; remaining content skipped"),
        );
    }

    fn note_css_remote(&mut self, css: &str) {
        let count = count_remote_css_resources(css);
        if count > 0 {
            self.remote_blocked += count;
            push_warning_unique(
                &mut self.warnings,
                &format!("blocked {count} remote resource(s) referenced in CSS"),
            );
        }
    }

    fn note_style_budget_exceeded(&mut self) {
        if !self.style_budget_exceeded {
            self.style_budget_exceeded = true;
            push_warning_unique(
                &mut self.warnings,
                "CSS style byte budget exceeded; remaining style blocks skipped",
            );
        }
    }

    /// 收集单个 `<style>` 块；在净化/克隆/入队前检查累计预算。返回 false 表示预算已耗尽，
    /// 后续 style 块都被跳过。
    fn collect_style_block(&mut self, el: ElementRef) -> bool {
        if self.style_budget_exceeded {
            return false;
        }
        let used = self.style_bytes_used;
        if used >= MAX_TOTAL_STYLE_BYTES
            || MAX_TOTAL_STYLE_BYTES - used <= STYLE_BLOCK_OVERHEAD_BYTES
        {
            self.note_style_budget_exceeded();
            return false;
        }
        let remaining = MAX_TOTAL_STYLE_BYTES - used - STYLE_BLOCK_OVERHEAD_BYTES;
        let limit = remaining.min(MAX_STYLE_TEXT_BYTES);
        let (css_text, truncated) = collect_element_text_with_limit(el, limit);
        if truncated {
            self.note_style_budget_exceeded();
            return false;
        }
        self.note_css_remote(&css_text);
        if let Some(css) = sanitize_stylesheet(&css_text) {
            if !css.trim().is_empty() {
                let cost = STYLE_BLOCK_OVERHEAD_BYTES.saturating_add(css.len());
                if cost > remaining {
                    self.note_style_budget_exceeded();
                    return false;
                }
                self.style_bytes_used += cost;
                self.styles.push(css);
            }
        }
        true
    }

    fn collect_styles_from(&mut self, head: ElementRef) {
        let mut stack: Vec<ElementTask> = Vec::new();
        push_element_children(&mut stack, head, 0);
        let mut visited = 0usize;
        while let Some(task) = stack.pop() {
            let (el, depth) = match task {
                ElementTask::Children { next, depth } => {
                    let Some(node) = next else { continue };
                    if let Some(sibling) = node.next_sibling() {
                        stack.push(ElementTask::Children {
                            next: Some(sibling),
                            depth,
                        });
                    }
                    let Some(child_el) = ElementRef::wrap(node) else {
                        continue;
                    };
                    (child_el, depth)
                }
                ElementTask::Element(el, depth) => (el, depth),
            };
            visited += 1;
            if visited > MAX_DOM_NODES {
                self.note_traversal_limit("node budget exceeded while collecting styles");
                break;
            }
            if depth > MAX_DOM_DEPTH {
                self.note_traversal_limit("depth limit exceeded while collecting styles");
                continue;
            }
            let tag = el.value().name().to_ascii_lowercase();
            if tag == "style" {
                if !self.collect_style_block(el) {
                    break;
                }
            } else if !is_drop_entire_tag(&tag) && tag != "body" {
                push_element_children(&mut stack, el, depth);
            }
        }
    }

    fn walk_iterative(&mut self, root: ElementRef, out: &mut String) {
        let mut stack: Vec<WalkTask> = Vec::new();
        push_walk_children(&mut stack, root, 0);
        let mut visited = 0usize;
        while let Some(task) = stack.pop() {
            match task {
                WalkTask::Children { next, depth } => {
                    let Some(node) = next else { continue };
                    if let Some(sibling) = node.next_sibling() {
                        stack.push(WalkTask::Children {
                            next: Some(sibling),
                            depth,
                        });
                    }
                    match node.value() {
                        Node::Text(_) => stack.push(WalkTask::Text(node)),
                        Node::Element(_) => {
                            if let Some(child_el) = ElementRef::wrap(node) {
                                stack.push(WalkTask::Element(child_el, depth));
                            }
                        }
                        _ => {}
                    }
                }
                WalkTask::CloseTag(tag) => {
                    out.push_str("</");
                    out.push_str(&tag);
                    out.push('>');
                }
                WalkTask::Text(node) => {
                    visited += 1;
                    if visited > MAX_DOM_NODES {
                        self.note_traversal_limit("node budget exceeded");
                        break;
                    }
                    if let Node::Text(text) = node.value() {
                        let cleaned = crate::html_doc::sanitize_text(&text.text);
                        out.push_str(&html_escape(&cleaned));
                    }
                }
                WalkTask::Element(el, depth) => {
                    visited += 1;
                    if visited > MAX_DOM_NODES {
                        self.note_traversal_limit("node budget exceeded");
                        break;
                    }
                    if depth > MAX_DOM_DEPTH {
                        self.note_traversal_limit("depth limit exceeded");
                        continue;
                    }
                    let tag = el.value().name().to_ascii_lowercase();
                    if is_drop_entire_tag(&tag) {
                        continue;
                    }
                    if tag == "style" {
                        let _ = self.collect_style_block(el);
                        continue;
                    }
                    if is_unwrap_tag(&tag) || !is_allowed_tag(&tag) {
                        push_walk_children(&mut stack, el, depth);
                        continue;
                    }
                    if tag == "img" {
                        self.render_image(el, out);
                        continue;
                    }
                    if is_void_tag(&tag) {
                        out.push('<');
                        out.push_str(&tag);
                        self.render_common_attrs(el, out, &tag);
                        if tag == "a" {
                            self.render_anchor_attrs(el, out);
                        }
                        out.push('>');
                        continue;
                    }
                    out.push('<');
                    out.push_str(&tag);
                    self.render_common_attrs(el, out, &tag);
                    if tag == "a" {
                        self.render_anchor_attrs(el, out);
                    }
                    out.push('>');
                    stack.push(WalkTask::CloseTag(tag));
                    push_walk_children(&mut stack, el, depth);
                }
            }
        }
    }

    fn render_common_attrs(&mut self, el: ElementRef, out: &mut String, _tag: &str) {
        for (name, value) in el.value().attrs() {
            let lower = name.to_ascii_lowercase();
            if lower == "style" {
                self.note_css_remote(value);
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

    fn render_anchor_attrs(&self, el: ElementRef, out: &mut String) {
        // 正文位于 sandbox iframe 内（无 allow-top-navigation），保留允许协议的 href
        // 以便链接可用且不会离开预览页；不输出 target，并固定 rel 防止 opener 泄漏。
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
        let is_remote = is_remote_resource_url(&url);
        if is_remote {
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

type DomNodeRef<'a> = <ElementRef<'a> as std::ops::Deref>::Target;

enum ElementTask<'a> {
    Element(ElementRef<'a>, usize),
    Children {
        next: Option<DomNodeRef<'a>>,
        depth: usize,
    },
}

enum WalkTask<'a> {
    Element(ElementRef<'a>, usize),
    Text(DomNodeRef<'a>),
    CloseTag(String),
    Children {
        next: Option<DomNodeRef<'a>>,
        depth: usize,
    },
}

fn push_element_children<'a>(stack: &mut Vec<ElementTask<'a>>, el: ElementRef<'a>, depth: usize) {
    if let Some(first) = el.first_child() {
        stack.push(ElementTask::Children {
            next: Some(first),
            depth: depth + 1,
        });
    }
}

fn push_walk_children<'a>(stack: &mut Vec<WalkTask<'a>>, el: ElementRef<'a>, depth: usize) {
    if let Some(first) = el.first_child() {
        stack.push(WalkTask::Children {
            next: Some(first),
            depth: depth + 1,
        });
    }
}

fn find_element<'a>(root: ElementRef<'a>, tag: &str) -> Option<ElementRef<'a>> {
    let mut stack: Vec<ElementTask<'a>> = vec![ElementTask::Element(root, 0)];
    let mut visited = 0usize;
    while let Some(task) = stack.pop() {
        let (el, depth) = match task {
            ElementTask::Children { next, depth } => {
                let Some(node) = next else { continue };
                if let Some(sibling) = node.next_sibling() {
                    stack.push(ElementTask::Children {
                        next: Some(sibling),
                        depth,
                    });
                }
                let Some(child_el) = ElementRef::wrap(node) else {
                    continue;
                };
                (child_el, depth)
            }
            ElementTask::Element(el, depth) => (el, depth),
        };
        visited += 1;
        if visited > MAX_DOM_NODES {
            return None;
        }
        if el.value().name() == tag {
            return Some(el);
        }
        if depth >= MAX_DOM_DEPTH {
            continue;
        }
        push_element_children(&mut stack, el, depth);
    }
    None
}

#[cfg(test)]
fn collect_element_text(el: ElementRef) -> String {
    collect_element_text_with_limit(el, MAX_STYLE_TEXT_BYTES).0
}

fn collect_element_text_with_limit(el: ElementRef, limit: usize) -> (String, bool) {
    enum Task<'a> {
        Element(ElementRef<'a>, usize),
        Text(DomNodeRef<'a>),
        Children {
            next: Option<DomNodeRef<'a>>,
            depth: usize,
        },
    }
    fn push_children<'a>(stack: &mut Vec<Task<'a>>, el: ElementRef<'a>, depth: usize) {
        if let Some(first) = el.first_child() {
            stack.push(Task::Children {
                next: Some(first),
                depth: depth + 1,
            });
        }
    }
    let mut out = String::new();
    let mut truncated = false;
    let mut stack: Vec<Task<'_>> = Vec::new();
    push_children(&mut stack, el, 0);
    let mut visited = 0usize;
    while let Some(task) = stack.pop() {
        match task {
            Task::Children { next, depth } => {
                let Some(node) = next else { continue };
                if let Some(sibling) = node.next_sibling() {
                    stack.push(Task::Children {
                        next: Some(sibling),
                        depth,
                    });
                }
                match node.value() {
                    Node::Text(_) => stack.push(Task::Text(node)),
                    Node::Element(_) => {
                        if let Some(child_el) = ElementRef::wrap(node) {
                            stack.push(Task::Element(child_el, depth));
                        }
                    }
                    _ => {}
                }
            }
            Task::Text(node) => {
                visited += 1;
                if visited > MAX_DOM_NODES {
                    break;
                }
                if let Node::Text(text) = node.value() {
                    let raw: &str = &text.text;
                    if raw.is_empty() {
                        continue;
                    }
                    let remaining = limit.saturating_sub(out.len());
                    if remaining == 0 {
                        truncated = true;
                        break;
                    }
                    if raw.len() <= remaining {
                        out.push_str(raw);
                    } else {
                        let mut end = remaining;
                        while end > 0 && !raw.is_char_boundary(end) {
                            end -= 1;
                        }
                        out.push_str(&raw[..end]);
                        truncated = true;
                        break;
                    }
                }
            }
            Task::Element(child_el, depth) => {
                visited += 1;
                if visited > MAX_DOM_NODES || depth > MAX_DOM_DEPTH {
                    continue;
                }
                let tag = child_el.value().name();
                if tag == "style" || is_drop_entire_tag(tag) {
                    continue;
                }
                push_children(&mut stack, child_el, depth);
            }
        }
    }
    (out, truncated)
}

fn is_remote_resource_url(raw: &str) -> bool {
    let cleaned = sanitize_url_text(raw);
    let lower = cleaned.to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://") || cleaned.starts_with("//")
}

fn count_remote_css_resources(css: &str) -> usize {
    let normalized = normalize_css(css).unwrap_or_else(|_| css.to_string());
    let chars: Vec<char> = normalized.chars().collect();
    let mut count = 0usize;
    let mut index = 0usize;
    while index < chars.len() {
        let ch = chars[index];
        if ch == '@' {
            let (name, end) = read_css_ident(&chars, index + 1);
            if name.eq_ignore_ascii_case("import") {
                index = end;
                // 跳过字符串/url() 由通用扫描处理；@import 后的裸字符串需单独识别。
                while index < chars.len() && chars[index].is_whitespace() {
                    index += 1;
                }
                if index < chars.len() && (chars[index] == '"' || chars[index] == '\'') {
                    let (value, next) = read_css_string(&chars, index);
                    if is_remote_resource_url(&value) {
                        count += 1;
                    }
                    index = next;
                }
                continue;
            }
            index = end;
            continue;
        }
        if ch == '"' || ch == '\'' {
            let (_, next) = read_css_string(&chars, index);
            index = next;
            continue;
        }
        if is_css_ident_start(ch) {
            let (name, ident_end) = read_css_ident(&chars, index);
            let mut j = ident_end;
            while j < chars.len() && chars[j].is_whitespace() {
                j += 1;
            }
            if j < chars.len() && chars[j] == '(' {
                if let Some(close) = find_matching_css_paren(&chars, j) {
                    let lower = name.to_ascii_lowercase();
                    if lower == "url" {
                        let raw: String = chars[j + 1..close].iter().collect();
                        let arg = strip_css_quotes(raw.trim());
                        if is_remote_resource_url(arg) {
                            count += 1;
                        }
                        index = close + 1;
                        continue;
                    }
                    if lower == "image-set" || lower == "-webkit-image-set" || lower == "image" {
                        count += count_remote_css_args(&chars[j + 1..close]);
                        index = close + 1;
                        continue;
                    }
                    // 其他函数（如 linear-gradient）继续扫描其参数，避免漏掉嵌套 url()。
                    index = j + 1;
                    continue;
                }
            }
            index = ident_end;
            continue;
        }
        index += 1;
    }
    count
}

fn count_remote_css_args(chars: &[char]) -> usize {
    let mut count = 0usize;
    let mut index = 0usize;
    while index < chars.len() {
        let ch = chars[index];
        if ch == '"' || ch == '\'' {
            let (value, next) = read_css_string(chars, index);
            if is_remote_resource_url(&value) {
                count += 1;
            }
            index = next;
            continue;
        }
        if is_css_ident_start(ch) {
            let (name, ident_end) = read_css_ident(chars, index);
            let mut j = ident_end;
            while j < chars.len() && chars[j].is_whitespace() {
                j += 1;
            }
            if j < chars.len() && chars[j] == '(' {
                if let Some(close) = find_matching_css_paren(chars, j) {
                    let lower = name.to_ascii_lowercase();
                    if lower == "url" {
                        let raw: String = chars[j + 1..close].iter().collect();
                        if is_remote_resource_url(strip_css_quotes(raw.trim())) {
                            count += 1;
                        }
                    } else if lower == "image-set"
                        || lower == "-webkit-image-set"
                        || lower == "image"
                    {
                        count += count_remote_css_args(&chars[j + 1..close]);
                    }
                    index = close + 1;
                    continue;
                }
            }
            index = ident_end;
            continue;
        }
        index += 1;
    }
    count
}

fn is_css_ident_start(ch: char) -> bool {
    ch.is_ascii_alphabetic() || ch == '-' || ch == '_'
}

fn read_css_ident(chars: &[char], start: usize) -> (String, usize) {
    let mut end = start;
    while end < chars.len()
        && (chars[end].is_ascii_alphanumeric() || matches!(chars[end], '-' | '_'))
    {
        end += 1;
    }
    (chars[start..end].iter().collect(), end)
}

fn read_css_string(chars: &[char], start: usize) -> (String, usize) {
    let quote = chars[start];
    let mut value = String::new();
    let mut index = start + 1;
    while index < chars.len() {
        if chars[index] == quote {
            index += 1;
            break;
        }
        value.push(chars[index]);
        index += 1;
    }
    (value, index)
}

fn find_matching_css_paren(chars: &[char], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut quote: Option<char> = None;
    let mut index = open;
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
            '"' | '\'' => quote = Some(ch),
            '(' => depth += 1,
            ')' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(index);
                }
            }
            _ => {}
        }
        index += 1;
    }
    None
}

fn strip_css_quotes(raw: &str) -> &str {
    if raw.len() >= 2 {
        let bytes = raw.as_bytes();
        if (bytes[0] == b'"' && bytes[raw.len() - 1] == b'"')
            || (bytes[0] == b'\'' && bytes[raw.len() - 1] == b'\'')
        {
            return &raw[1..raw.len() - 1];
        }
    }
    raw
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
    out.push_str("<style>html,body{margin:0;padding:16px;}body{font-family:-apple-system,BlinkMacSystemFont,'Segoe UI',sans-serif;line-height:1.45;word-break:break-word;}img{max-width:100%;height:auto;}pre{white-space:pre-wrap;word-break:break-word;font-family:ui-monospace,Menlo,Consolas,monospace;}.eas-image-placeholder{display:inline-block;padding:2px 6px;border:1px solid #c9c9c9;border-radius:4px;color:#666;background:#f6f6f6;font-size:0.9em;}a[href]{color:#1d4ed8;text-decoration:underline;cursor:default;}</style>\n");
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
    let raw = if raw
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("//?/UNC/"))
    {
        format!("//{}", &raw[8..])
    } else if let Some(rest) = raw.strip_prefix("//?/") {
        rest.to_string()
    } else {
        raw
    };
    if let Some(host_and_path) = raw.strip_prefix("//") {
        if !host_and_path.is_empty() && !host_and_path.starts_with('/') {
            return encode_file_url(host_and_path, "file://");
        }
    }
    let raw = if !raw.starts_with('/') || looks_like_windows_drive(&raw) {
        format!("/{raw}")
    } else {
        raw
    };
    encode_file_url(&raw, "file://")
}

fn looks_like_windows_drive(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'/' || bytes[2] == b'\\')
}

fn encode_file_url(raw: &str, prefix: &str) -> String {
    let mut out = String::from(prefix);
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
              <a href="http://example.com/a?x=1&amp;y=&quot;q&quot;" target="_top" rel="opener">http</a>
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
        assert!(body.contains(
            "<a href=\"http://example.com/a?x=1&amp;y=&quot;q&quot;\" rel=\"noopener noreferrer\">http</a>"
        ));
        assert!(!body.contains("href=\"javascript:"), "body={body}");
        assert!(!body.contains("data-eas-link"), "body={body}");
        assert_eq!(
            body.matches(" rel=\"noopener noreferrer\"").count(),
            3,
            "body={body}"
        );
        assert!(!body.contains("rel=\"opener\""), "body={body}");
        assert!(!body.contains("target="), "body={body}");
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
        assert_eq!(preview.remote_blocked, 3);

        assert!(index.contains(&format!(
            "<meta http-equiv=\"Content-Security-Policy\" content=\"{SHELL_CSP}\">"
        )));
        assert!(index.contains(IFRAME_TAG));
        assert!(index.contains("已阻止 3 张远程图片"));
        assert!(index.contains("&lt;img src=x onerror=alert(1)&gt; &amp; &quot;quote&quot;"));
        assert!(!index.contains("<img src=x onerror=alert(1)>"));
        assert!(index.contains("inline image not found for cid: missing-cid"));
        assert!(preview
            .warnings
            .iter()
            .any(|warning| warning.contains("missing-cid")));
        assert!(preview
            .warnings
            .iter()
            .any(|warning| warning.contains("referenced in CSS") && warning.contains("blocked 1")));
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
    fn inner_cid_empty_mime_is_not_embedded() {
        let dir = TempDir::new("inner-cid-empty-mime");
        let mut inner = InnerMime {
            html: Some(
                "<p><img src=\"cid:empty\" alt=\"empty\"><img src=\"cid:blank\" alt=\"blank\">\
                 <img src=\"cid:spaces\" alt=\"spaces\">\
                 <img src=\"cid:semicolon\" alt=\"semicolon\"></p>"
                    .to_string(),
            ),
            ..InnerMime::default()
        };
        inner.inline_parts = vec![
            InnerPart {
                content_id: Some("empty".to_string()),
                filename: Some("empty.png".to_string()),
                mime: String::new(),
                size: PNG_BYTES.len(),
                data: PNG_BYTES.to_vec(),
            },
            InnerPart {
                content_id: Some("blank".to_string()),
                filename: Some("blank.png".to_string()),
                mime: " ; charset=utf-8".to_string(),
                size: PNG_BYTES.len(),
                data: PNG_BYTES.to_vec(),
            },
            InnerPart {
                content_id: Some("spaces".to_string()),
                filename: Some("spaces.png".to_string()),
                mime: "   ".to_string(),
                size: PNG_BYTES.len(),
                data: PNG_BYTES.to_vec(),
            },
            InnerPart {
                content_id: Some("semicolon".to_string()),
                filename: Some("semicolon.png".to_string()),
                mime: "; charset=utf-8".to_string(),
                size: PNG_BYTES.len(),
                data: PNG_BYTES.to_vec(),
            },
        ];
        let content = inner_content(inner);
        let preview = generate(&content, &dir.path, false, None);
        let body = body_html(&preview);
        assert!(!body.contains("data:image/"), "body={body}");
        for filename in ["empty.png", "blank.png", "spaces.png", "semicolon.png"] {
            assert!(
                body.contains(&format!("[内嵌图片: {filename}]")),
                "missing placeholder for {filename}: body={body}"
            );
        }
        assert_eq!(
            preview
                .warnings
                .iter()
                .filter(|warning| warning.contains("empty MIME type"))
                .count(),
            4,
            "warnings={:?}",
            preview.warnings
        );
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
        // body 内链接点击只能在 sandbox iframe 内尝试导航；外壳 CSP 的 frame-src file:
        // 只允许同源本地预览文件，阻止 iframe 被导航到 https 等远程页面（顶层外壳不离开）。
        assert!(SHELL_CSP
            .split(';')
            .any(|directive| directive.trim() == "frame-src file:"));
        assert!(!SHELL_CSP.contains("frame-src *"));
        assert!(!SHELL_CSP.contains("frame-src https:"));
        assert!(IFRAME_TAG.contains("sandbox=\"\""));
        assert!(!IFRAME_TAG.to_ascii_lowercase().contains("sandbox=\"allow"));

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
    fn publish_second_rename_failure_restores_backup_and_cleans_temp() {
        let root = TempDir::new("publish-rollback-ok");
        let final_dir = root.path.join("final");
        let temp_dir = root.path.join("temp");
        let old_dir = root.path.join("old");
        fs::create_dir_all(&final_dir).unwrap();
        fs::write(final_dir.join("index.html"), b"old").unwrap();
        fs::create_dir_all(&temp_dir).unwrap();
        fs::write(temp_dir.join("index.html"), b"new").unwrap();
        let mut calls = 0;
        let result = publish_preview_dir_with(&final_dir, &temp_dir, &old_dir, true, |from, to| {
            calls += 1;
            if calls == 2 {
                Err(std::io::Error::other("injected second rename failure"))
            } else {
                fs::rename(from, to)
            }
        });
        let err = result.expect_err("second rename failure must fail publish");
        assert!(
            err.to_string().contains("injected second rename failure"),
            "{err}"
        );
        assert_eq!(calls, 3);
        assert_eq!(fs::read(final_dir.join("index.html")).unwrap(), b"old");
        assert!(!old_dir.exists());
        assert!(!temp_dir.exists());
    }

    #[test]
    fn publish_second_rename_failure_with_failed_restore_preserves_old_dir() {
        let root = TempDir::new("publish-rollback-fail");
        let final_dir = root.path.join("final");
        let temp_dir = root.path.join("temp");
        let old_dir = root.path.join("old");
        fs::create_dir_all(&final_dir).unwrap();
        fs::write(final_dir.join("index.html"), b"old").unwrap();
        fs::create_dir_all(&temp_dir).unwrap();
        fs::write(temp_dir.join("index.html"), b"new").unwrap();
        let mut calls = 0;
        let result = publish_preview_dir_with(&final_dir, &temp_dir, &old_dir, true, |from, to| {
            calls += 1;
            match calls {
                2 => Err(std::io::Error::other("injected second rename failure")),
                3 => Err(std::io::Error::other("injected restore failure")),
                _ => fs::rename(from, to),
            }
        });
        let err = result.expect_err("failed restore must still fail publish");
        assert!(
            err.to_string()
                .contains("failed to restore previous preview"),
            "{err}"
        );
        assert_eq!(calls, 3);
        assert!(!final_dir.exists());
        assert!(!temp_dir.exists());
        assert_eq!(fs::read(old_dir.join("index.html")).unwrap(), b"old");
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
    fn old_backup_marker_field_mismatches_are_not_restored() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-01-05T00:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let account_hash = stable_hash("sender@example.com");
        let message_id = 301i64;
        let server_id = "1:MISMATCH";
        let key = format!("{message_id}-{}", stable_hash(server_id));
        type Mutation = (&'static str, fn(&mut PreviewMarker));
        let mutations: Vec<Mutation> = vec![
            ("version", |m| m.version = 99),
            ("tool", |m| m.tool = "other-tool".to_string()),
            ("account_hash", |m| {
                m.account_hash = stable_hash("other@example.com")
            }),
            ("folder_id", |m| m.folder_id = 0),
            ("message_id", |m| m.message_id += 1),
            ("server_id", |m| m.server_id = "1:OTHER".to_string()),
            ("server_id_hash", |m| {
                m.server_id_hash = stable_hash("1:OTHER")
            }),
            ("created_at", |m| m.created_at = "not-a-date".to_string()),
        ];
        for (label, mutate) in mutations {
            let dir = TempDir::new(&format!("old-marker-{label}"));
            let account_dir = dir.path.join("preview").join(&account_hash);
            let final_dir = write_preview_dir(
                &account_dir,
                &account_hash,
                message_id,
                server_id,
                "2026-01-04T00:00:00Z",
            );
            let mut marker: PreviewMarker =
                serde_json::from_slice(&fs::read(final_dir.join(PREVIEW_MARKER_FILE)).unwrap())
                    .unwrap();
            mutate(&mut marker);
            let old_dir = account_dir.join(format!(".old-{key}-mismatch"));
            fs::rename(&final_dir, &old_dir).unwrap();
            fs::write(
                old_dir.join(PREVIEW_MARKER_FILE),
                serde_json::to_vec_pretty(&marker).unwrap(),
            )
            .unwrap();
            let warnings = cleanup_previews(&account_dir, &account_hash, now).unwrap();
            assert!(warnings.is_empty(), "{label}: warnings={warnings:?}");
            assert!(
                old_dir.exists(),
                "{label}: mismatched .old must not be deleted"
            );
            assert!(
                !final_dir.exists(),
                "{label}: mismatched .old must not be restored"
            );
        }
    }

    #[test]
    fn cleanup_validates_account_and_locks_guards_before_touching_entries() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-01-05T00:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let account_hash = stable_hash("sender@example.com");

        // 账号目录缺失时 cleanup 是 no-op，且不会创建任何目录。
        let dir = TempDir::new("cleanup-missing-account");
        let missing_account = dir.path.join("preview").join(&account_hash);
        let warnings = cleanup_previews(&missing_account, &account_hash, now).unwrap();
        assert!(warnings.is_empty());
        assert!(!dir.path.join("preview").exists());

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;

            // 账号目录本身是符号链接：必须在读取条目/获取锁之前拒绝，且不触碰链接目标。
            let dir = TempDir::new("cleanup-account-symlink");
            let outside = TempDir::new("cleanup-account-outside");
            fs::write(outside.path.join("victim.txt"), b"keep").unwrap();
            let preview_root = dir.path.join("preview");
            fs::create_dir_all(&preview_root).unwrap();
            let account_dir = preview_root.join(&account_hash);
            symlink(&outside.path, &account_dir).unwrap();
            let err = cleanup_previews(&account_dir, &account_hash, now).unwrap_err();
            assert!(err.to_string().contains("symlink"), "err={err}");
            assert_eq!(fs::read(outside.path.join("victim.txt")).unwrap(), b"keep");
            assert!(!outside.path.join(".locks").exists());

            // `.locks` 是符号链接：在读取/删除账号目录条目之前拒绝，不写入链接目标。
            let dir = TempDir::new("cleanup-locks-symlink");
            let outside = TempDir::new("cleanup-locks-outside");
            let account_dir = dir.path.join("preview").join(&account_hash);
            fs::create_dir_all(&account_dir).unwrap();
            let stale = account_dir.join(format!(
                ".tmp-101-{}-999-deadbeef",
                stable_hash("1:EXAMPLE")
            ));
            fs::create_dir_all(&stale).unwrap();
            fs::write(stale.join("partial"), b"x").unwrap();
            symlink(&outside.path, account_dir.join(".locks")).unwrap();
            let err = cleanup_previews(&account_dir, &account_hash, now).unwrap_err();
            assert!(err.to_string().contains("symlink"), "err={err}");
            assert!(
                stale.exists(),
                "entry must not be touched before locks guard"
            );
            let entries: Vec<_> = fs::read_dir(&outside.path).unwrap().collect();
            assert!(
                entries.is_empty(),
                "locks symlink target must stay untouched"
            );
        }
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
            let entries: Vec<String> = fs::read_dir(&account_dir)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            assert!(
                !entries.iter().any(|name| name.starts_with(".tmp-")),
                "post-build error left temp dirs: {entries:?}"
            );
            assert!(
                !entries.iter().any(|name| name.starts_with(".old-")),
                "post-build error left backup dirs: {entries:?}"
            );
        }

        // preview 祖先目录为符号链接。
        {
            let dir = TempDir::new("symlink-preview-root");
            let outside = TempDir::new("symlink-preview-outside");
            symlink(&outside.path, dir.path.join("preview")).unwrap();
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
            let entries: Vec<_> = fs::read_dir(&outside.path).unwrap().collect();
            assert!(entries.is_empty());
        }

        // .locks 目录为符号链接。
        {
            let dir = TempDir::new("symlink-locks");
            let outside = TempDir::new("symlink-locks-outside");
            let account_hash = stable_hash("sender@example.com");
            let account_dir = dir.path.join("preview").join(&account_hash);
            fs::create_dir_all(&account_dir).unwrap();
            symlink(&outside.path, account_dir.join(".locks")).unwrap();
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
            let entries: Vec<_> = fs::read_dir(&outside.path).unwrap().collect();
            assert!(entries.is_empty());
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

    #[cfg(unix)]
    #[test]
    fn lock_file_must_be_regular_zero_byte_and_rejects_fifo_nonzero_and_dir() {
        use std::os::unix::fs::PermissionsExt;
        let content = content_with_html(Some("<p>x</p>"), None, stored_message());
        let account_hash = stable_hash("sender@example.com");
        let server_hash = stable_hash("1:EXAMPLE");
        let key = format!("101-{server_hash}");

        // 非零长度普通文件。
        {
            let data_dir = TempDir::new("lock-nonzero");
            let account_dir = data_dir.path.join("preview").join(&account_hash);
            let locks_dir = account_dir.join(".locks");
            fs::create_dir_all(&locks_dir).unwrap();
            let lock_path = locks_dir.join(format!("{key}.lock"));
            fs::write(&lock_path, b"x").unwrap();
            let err = generate_preview(&PreviewRequest {
                content: &content,
                data_dir: &data_dir.path,
                account_email: "sender@example.com",
                allow_remote: false,
                fetch_attachment: None,
                now: None,
            })
            .unwrap_err();
            assert!(err.to_string().contains("zero bytes"), "err={err}");
            assert!(!account_dir.join(&key).exists());
        }

        // 目录占用锁路径。
        {
            let data_dir = TempDir::new("lock-dir");
            let account_dir = data_dir.path.join("preview").join(&account_hash);
            let locks_dir = account_dir.join(".locks");
            fs::create_dir_all(locks_dir.join(format!("{key}.lock"))).unwrap();
            let err = generate_preview(&PreviewRequest {
                content: &content,
                data_dir: &data_dir.path,
                account_email: "sender@example.com",
                allow_remote: false,
                fetch_attachment: None,
                now: None,
            })
            .unwrap_err();
            assert!(
                err.to_string().contains("not a regular file")
                    || err.to_string().contains("directory"),
                "err={err}"
            );
            assert!(!account_dir.join(&key).exists());
        }

        // FIFO 占用锁路径（O_NONBLOCK 打开后按非普通文件 fail-closed）。
        {
            let data_dir = TempDir::new("lock-fifo");
            let account_dir = data_dir.path.join("preview").join(&account_hash);
            let locks_dir = account_dir.join(".locks");
            fs::create_dir_all(&locks_dir).unwrap();
            let lock_path = locks_dir.join(format!("{key}.lock"));
            let status = std::process::Command::new("mkfifo")
                .arg(&lock_path)
                .status()
                .unwrap();
            assert!(status.success());
            let err = generate_preview(&PreviewRequest {
                content: &content,
                data_dir: &data_dir.path,
                account_email: "sender@example.com",
                allow_remote: false,
                fetch_attachment: None,
                now: None,
            })
            .unwrap_err();
            assert!(err.to_string().contains("not a regular file"), "err={err}");
            assert!(!account_dir.join(&key).exists());
        }

        // 通过句柄收紧权限，且异常锁文件不被修改。
        {
            let data_dir = TempDir::new("lock-perm");
            let account_dir = data_dir.path.join("preview").join(&account_hash);
            let locks_dir = account_dir.join(".locks");
            fs::create_dir_all(&locks_dir).unwrap();
            let ok = generate_preview(&PreviewRequest {
                content: &content,
                data_dir: &data_dir.path,
                account_email: "sender@example.com",
                allow_remote: false,
                fetch_attachment: None,
                now: None,
            });
            assert!(ok.is_ok());
            let lock_path = locks_dir.join(format!("{key}.lock"));
            assert_eq!(
                fs::metadata(&lock_path).unwrap().permissions().mode() & 0o777,
                0o600
            );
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
    fn protocol_relative_and_css_remote_resources_are_blocked_and_counted() {
        let dir = TempDir::new("remote-proto-css");
        let html = r#"<p>
            <img src="//tracker.example/proto.png" alt="proto">
            <span style="background: url(//cdn.example/inline.png)">inline</span>
            <style>
              @import "https://evil.example/import.css";
              .a { background-image: url(https://cdn.example/a.png); }
              .b { background-image: image-set("http://cdn.example/b.png" 1x, url(//cdn.example/c.png) 2x); }
            </style>
            <b>visible</b>
        </p>"#;
        let content = content_with_html(Some(html), None, stored_message());
        for allow_remote in [false, true] {
            let preview = generate(&content, &dir.path, allow_remote, None);
            let body = body_html(&preview);
            assert!(body.contains("data-eas-remote-src=\"//tracker.example/proto.png\""));
            assert!(!body.contains("<img src=\"//tracker.example/proto.png\""));
            assert!(!body.contains("url("), "body={body}");
            assert!(!body.contains("image-set"), "body={body}");
            assert!(!body.contains("@import"), "body={body}");
            assert!(!body.contains("evil.example"), "body={body}");
            assert!(body.contains("<b>visible</b>"));
            // 1 img + 1 inline + 1 @import + 1 url() + 1 image-set string + 1 image-set url()
            assert_eq!(preview.remote_blocked, 6, "allow_remote={allow_remote}");
            let index = index_html(&preview);
            assert!(index.contains("已阻止 6 张远程图片"));
            assert!(preview
                .warnings
                .iter()
                .any(|warning| warning.contains("referenced in CSS")));
        }
    }

    #[test]
    fn deep_and_large_dom_traversal_degrades_with_warning() {
        let dir = TempDir::new("deep-dom");
        let depth = MAX_DOM_DEPTH + 20;
        let mut html = String::from("<html><body>");
        for _ in 0..depth {
            html.push_str("<div>");
        }
        html.push_str("deep-text");
        for _ in 0..depth {
            html.push_str("</div>");
        }
        html.push_str("</body></html>");
        let content = content_with_html(Some(&html), None, stored_message());
        let preview = generate(&content, &dir.path, false, None);
        assert!(preview
            .warnings
            .iter()
            .any(|warning| warning.contains("depth limit exceeded")));
        assert!(!body_html(&preview).contains("deep-text"));
    }

    #[test]
    fn single_oversized_style_text_node_is_capped_before_copying() {
        let oversized = "x".repeat(MAX_STYLE_TEXT_BYTES + 128);
        let html = format!(
            "<!doctype html><html><head><style>{oversized}</style></head><body></body></html>"
        );
        let document = scraper::Html::parse_document(&html);
        let style = find_element(document.root_element(), "style").expect("style element");
        let text = collect_element_text(style);
        assert_eq!(text.len(), MAX_STYLE_TEXT_BYTES);
        assert!(text.bytes().all(|byte| byte == b'x'));

        let multibyte = "中".repeat(MAX_STYLE_TEXT_BYTES / 3 + 10);
        let html = format!(
            "<!doctype html><html><head><style>{multibyte}</style></head><body></body></html>"
        );
        let document = scraper::Html::parse_document(&html);
        let style = find_element(document.root_element(), "style").expect("style element");
        let text = collect_element_text(style);
        assert!(text.len() <= MAX_STYLE_TEXT_BYTES);
        assert_eq!(text.len(), (MAX_STYLE_TEXT_BYTES / 3) * 3);
        assert!(text.chars().all(|ch| ch == '中'));
    }

    #[test]
    fn multiple_style_blocks_share_cumulative_byte_budget() {
        let rule = ".aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa{color:red}";
        let block = rule.repeat(20);
        let block_count = 800;
        let mut html = String::from("<!doctype html><html><head>");
        for _ in 0..block_count {
            html.push_str("<style>");
            html.push_str(&block);
            html.push_str("</style>");
        }
        html.push_str("</head><body><p>style-budget-ok</p></body></html>");
        let dir = TempDir::new("style-total");
        let content = content_with_html(Some(&html), None, stored_message());
        let preview = generate(&content, &dir.path, false, None);
        assert!(
            preview
                .warnings
                .iter()
                .any(|warning| warning.contains("style") && warning.contains("budget")),
            "warnings={:?}",
            preview.warnings
        );
        let body = body_html(&preview);
        assert!(body.contains("style-budget-ok"));
        let mut user_style_count = 0usize;
        let mut user_style_bytes = 0usize;
        let mut rest = body.as_str();
        while let Some(start) = rest.find("<style>") {
            let after = &rest[start + "<style>".len()..];
            let Some(end) = after.find("</style>") else {
                break;
            };
            let css = &after[..end];
            if !css.starts_with("html,body") {
                user_style_count += 1;
                user_style_bytes += css.len();
            }
            rest = &after[end + "</style>".len()..];
        }
        assert!(user_style_count > 0, "expected at least one style block");
        assert!(
            user_style_count < block_count,
            "style blocks should be truncated: {user_style_count}/{block_count}"
        );
        assert!(
            user_style_bytes <= MAX_TOTAL_STYLE_BYTES,
            "user style bytes {user_style_bytes} exceeded budget {MAX_TOTAL_STYLE_BYTES}"
        );
    }

    #[test]
    fn wide_node_tree_degrades_at_node_budget() {
        let dir = TempDir::new("wide-dom");
        let count = MAX_DOM_NODES + 100;
        let mut html = String::with_capacity(16 + count * 14);
        html.push_str("<html><body>");
        for _ in 0..count {
            html.push_str("<span>x</span>");
        }
        html.push_str("<p>tail-marker</p></body></html>");
        let content = content_with_html(Some(&html), None, stored_message());
        let preview = generate(&content, &dir.path, false, None);
        assert!(preview
            .warnings
            .iter()
            .any(|warning| warning.contains("node budget exceeded")));
        let body = body_html(&preview);
        assert!(!body.contains("tail-marker"));
        assert!(body.matches("<span>").count() < count);
    }

    #[test]
    fn file_url_for_handles_unc_extended_and_local_paths() {
        assert_eq!(
            file_url_for(Path::new("/tmp/a b#c.txt")),
            "file:///tmp/a%20b%23c.txt"
        );
        assert_eq!(
            file_url_for(Path::new(r"\\server\share\dir\a b.txt")),
            "file://server/share/dir/a%20b.txt"
        );
        assert_eq!(
            file_url_for(Path::new(r"\\?\UNC\server\share\a.txt")),
            "file://server/share/a.txt"
        );
        assert_eq!(
            file_url_for(Path::new(r"\\?\C:\dir\a.txt")),
            "file:///C:/dir/a.txt"
        );
    }

    #[test]
    fn cid_exact_match_wins_over_ascii_case_fallback_in_both_orders() {
        let png = base64::engine::general_purpose::STANDARD.encode(PNG_BYTES);
        let gif = base64::engine::general_purpose::STANDARD.encode(GIF_BYTES);
        let html = r#"<p><img src="cid:cidX"><img src="cid:CIDX"><img src="cid:Cidx"></p>"#;
        for (order, fallback_name) in [
            (
                [(1, "lower.png", "cidX"), (2, "upper.gif", "CIDX")],
                "lower.png",
            ),
            (
                [(2, "upper.gif", "CIDX"), (1, "lower.png", "cidX")],
                "upper.gif",
            ),
        ] {
            let dir = TempDir::new("cid-exact");
            let mut message = stored_message();
            message.attachments = order
                .iter()
                .map(|(id, name, cid)| {
                    attachment(
                        *id,
                        name,
                        Some(if *name == "lower.png" {
                            PNG_BYTES.len() as u32
                        } else {
                            GIF_BYTES.len() as u32
                        }),
                        true,
                        Some(cid),
                        None,
                    )
                })
                .collect();
            let content = content_with_html(Some(html), None, message);
            let fetched: RefCell<Vec<String>> = RefCell::new(Vec::new());
            let fetch = |attachment: &StoredAttachment| -> Result<Vec<u8>> {
                fetched.borrow_mut().push(attachment.file_reference.clone());
                if attachment.file_reference == "ref-1" {
                    Ok(PNG_BYTES.to_vec())
                } else {
                    Ok(GIF_BYTES.to_vec())
                }
            };
            let preview = generate(&content, &dir.path, false, Some(&fetch));
            let body = body_html(&preview);
            assert!(body.contains(&format!("data:image/png;base64,{png}")));
            assert!(body.contains(&format!("data:image/gif;base64,{gif}")));
            let png_pos = body.find(&format!("data:image/png;base64,{png}")).unwrap();
            let gif_pos = body.find(&format!("data:image/gif;base64,{gif}")).unwrap();
            assert!(
                png_pos < gif_pos,
                "exact cid order must be preserved: {order:?}"
            );
            assert_eq!(body.matches("data:image/").count(), 3, "order={order:?}");
            // 第三个仅大小写不同的 CID 走回退，命中附件顺序中的首个附件；
            // 回退结果按实际匹配的 canonical CID 缓存，不会再次读取。
            let expected_png = if fallback_name == "lower.png" { 2 } else { 1 };
            assert_eq!(
                body.matches("data:image/png;base64,").count(),
                expected_png,
                "order={order:?}"
            );
            assert_eq!(
                body.matches("data:image/gif;base64,").count(),
                3 - expected_png,
                "order={order:?}"
            );
            assert_eq!(
                *fetched.borrow(),
                vec!["ref-1".to_string(), "ref-2".to_string()],
                "order={order:?}"
            );
        }
    }

    #[test]
    fn cid_fallback_first_exact_later_reuses_canonical_cache() {
        let dir = TempDir::new("cid-fallback-cache");
        let mut message = stored_message();
        message.attachments = vec![attachment(
            1,
            "lower.png",
            Some(PNG_BYTES.len() as u32),
            true,
            Some("a"),
            None,
        )];
        let html = r#"<p><img src="cid:A"><img src="cid:a"></p>"#;
        let content = content_with_html(Some(html), None, message);
        let fetched: RefCell<Vec<String>> = RefCell::new(Vec::new());
        let fetch = |attachment: &StoredAttachment| -> Result<Vec<u8>> {
            fetched.borrow_mut().push(attachment.file_reference.clone());
            Ok(PNG_BYTES.to_vec())
        };
        let preview = generate(&content, &dir.path, false, Some(&fetch));
        let body = body_html(&preview);
        assert_eq!(body.matches("data:image/png;base64,").count(), 2);
        assert_eq!(*fetched.borrow(), vec!["ref-1".to_string()]);
        assert!(preview
            .warnings
            .iter()
            .all(|warning| !warning.contains("not found for cid")));
    }

    #[test]
    fn local_cid_image_oversize_is_rejected_without_full_read() {
        use std::io::{Seek, SeekFrom, Write};
        let dir = TempDir::new("cid-local-oversize");
        let files = TempDir::new("cid-local-oversize-files");
        let path = files.path.join("huge.bin");
        let mut file = File::create(&path).unwrap();
        file.write_all(b"\x89PNG\r\n\x1a\n").unwrap();
        file.set_len(MAX_INLINE_IMAGE_BYTES as u64 + 1).unwrap();
        file.seek(SeekFrom::Start(0)).unwrap();
        file.flush().unwrap();
        let mut message = stored_message();
        // 数据库元数据低报，但本地文件真实大小超限，应按限长读取拒绝。
        message.attachments = vec![attachment(
            1,
            "huge-local.png",
            Some(1),
            true,
            Some("huge"),
            Some(&path),
        )];
        let content = content_with_html(Some("<p><img src=\"cid:huge\"></p>"), None, message);
        let preview = generate(&content, &dir.path, false, None);
        assert!(body_html(&preview).contains("[内嵌图片: huge-local.png]"));
        assert!(!body_html(&preview).contains("data:image/"));
        assert!(preview
            .warnings
            .iter()
            .any(|warning| warning.contains("exceeds single-image limit")));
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

    #[cfg(windows)]
    fn windows_junction(link: &Path, target: &Path) {
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .status()
            .expect("spawn mklink /J");
        assert!(status.success(), "mklink /J failed: {status}");
    }

    #[cfg(windows)]
    #[test]
    fn windows_preview_rejects_junction_chain_lock_reparse_and_nonzero_lock() {
        let content = content_with_html(Some("<p>x</p>"), None, stored_message());
        let account_hash = stable_hash("sender@example.com");
        let server_hash = stable_hash("1:EXAMPLE");
        let key = format!("101-{server_hash}");

        // validate_account_dir_chain 不再 no-op：祖先目录为 junction 时直接拒绝。
        {
            let base = TempDir::new("win-chain-base");
            let outside = TempDir::new("win-chain-outside");
            let real_account = outside.path.join(&account_hash);
            fs::create_dir_all(&real_account).unwrap();
            windows_junction(&base.path.join("preview"), &outside.path);
            let account_dir = base.path.join("preview").join(&account_hash);
            let err = validate_account_dir_chain(&account_dir).unwrap_err();
            let text = err.to_string();
            assert!(
                text.contains("symlink") || text.contains("reparse"),
                "err={err}"
            );
        }

        // preview 根目录为 junction：目录创建/校验 fail-closed，且不写入外部目录。
        {
            let dir = TempDir::new("win-junction-preview");
            let outside = TempDir::new("win-junction-preview-outside");
            windows_junction(&dir.path.join("preview"), &outside.path);
            let err = generate_preview(&PreviewRequest {
                content: &content,
                data_dir: &dir.path,
                account_email: "sender@example.com",
                allow_remote: false,
                fetch_attachment: None,
                now: None,
            })
            .unwrap_err();
            let text = err.to_string();
            assert!(
                text.contains("symlink") || text.contains("reparse"),
                "err={err}"
            );
            assert!(fs::read_dir(&outside.path).unwrap().next().is_none());
        }

        // 锁路径为 junction：OPEN_REPARSE_POINT 句柄拒绝，不跟随到目标。
        {
            let dir = TempDir::new("win-junction-lock");
            let outside = TempDir::new("win-junction-lock-outside");
            let account_dir = dir.path.join("preview").join(&account_hash);
            let locks_dir = account_dir.join(".locks");
            fs::create_dir_all(&locks_dir).unwrap();
            windows_junction(&locks_dir.join(format!("{key}.lock")), &outside.path);
            let err = generate_preview(&PreviewRequest {
                content: &content,
                data_dir: &dir.path,
                account_email: "sender@example.com",
                allow_remote: false,
                fetch_attachment: None,
                now: None,
            })
            .unwrap_err();
            let text = err.to_string();
            assert!(
                text.contains("symlink") || text.contains("reparse"),
                "err={err}"
            );
            assert!(fs::read_dir(&outside.path).unwrap().next().is_none());
            assert!(!account_dir.join(&key).exists());
        }

        // 非零长度锁文件：在收紧 ACL/加锁前拒绝，且不修改原内容。
        {
            let dir = TempDir::new("win-lock-nonzero");
            let account_dir = dir.path.join("preview").join(&account_hash);
            let locks_dir = account_dir.join(".locks");
            fs::create_dir_all(&locks_dir).unwrap();
            let lock_path = locks_dir.join(format!("{key}.lock"));
            fs::write(&lock_path, b"x").unwrap();
            let err = generate_preview(&PreviewRequest {
                content: &content,
                data_dir: &dir.path,
                account_email: "sender@example.com",
                allow_remote: false,
                fetch_attachment: None,
                now: None,
            })
            .unwrap_err();
            assert!(err.to_string().contains("zero bytes"), "err={err}");
            assert_eq!(fs::read(&lock_path).unwrap(), b"x");
            assert!(!account_dir.join(&key).exists());
        }
    }
}
