//! EML 导出编排（DESIGN.md §7.1 / PLAN.md P12b）。
//!
//! - 复用 `service::read::resolve_cli_target` 解析目标（`--id` 为布尔开关，按当前账号
//!   范围解析本地 id / ServerId 唯一前缀并忽略 `-f`；否则按文件夹顺序序号，默认收件箱）；
//! - 只读使用本地 DB：允许 `Store::open` 既有打开/迁移流程，不写任何业务表；
//! - 通过 ItemOperations Fetch（`Body.Type=4` + `MIMESupport=2`）取服务器存储的原始 MIME；
//! - 默认路径 `<data_dir>/eml/<safe_account>-<account_id>/<safe_server_id>.eml`，逐级安全
//!   创建 0700 目录，已存在时原子不覆盖地追加 `-2`/`-3`…；`-o PATH` 允许原子替换；
//! - 错误信息不含原始 MIME/响应片段（transport 错误只保留状态码/上下文）。

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::eas::item_ops;
use crate::eas::transport::CommandTransport;
use crate::error::{Error, Result};
use crate::secure_fs;
use crate::service::attachments::{is_windows_reserved_name, sanitize_file_name};
use crate::service::read::{require_message_exact, resolve_cli_target};
use crate::store::{Account, MessageIdentity, Store};

/// 默认导出目录名（`<data_dir>/eml/...`）。
pub const EXPORT_DIR_NAME: &str = "eml";
/// 默认文件名后缀尝试上限（`base.eml`, `base-2.eml`, ...）。
pub const MAX_EXPORT_FILE_SUFFIX: u32 = 10_000;
const TEMP_PREFIX: &str = ".eas-eml-tmp-";
const TEMP_ATTEMPTS: u32 = 128;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// 一次 EML 导出的结果（仅含本地缓存元数据与实际落盘信息）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportOutcome {
    pub id: i64,
    pub folder_id: i64,
    pub folder_server_id: String,
    pub server_id: String,
    pub subject: Option<String>,
    /// 实际写入的绝对路径。
    pub path: PathBuf,
    /// 实际写入的字节数。
    pub bytes: usize,
    pub body_type: u8,
    pub truncated: bool,
}

#[derive(Debug, Clone)]
enum TargetPlan {
    Explicit(PathBuf),
    Default {
        data_dir: PathBuf,
        account_dir_name: String,
        base_file_name: String,
    },
}

/// 已完成本地解析/校验、尚未联网的导出计划。
#[derive(Debug, Clone)]
pub struct PreparedExport {
    identity: MessageIdentity,
    folder_id: i64,
    folder_server_id: String,
    server_id: String,
    subject: Option<String>,
    request: Vec<u8>,
    plan: TargetPlan,
}

/// 解析目标、校验路径并构造 Fetch 请求（不联网、不写 DB）。
///
/// 路径/目标校验失败会在联网前返回；`-o` 目标为目录/symlink/junction/reparse point
/// 或路径逃逸时报输入错误。
pub fn prepare_export(
    store: &Store,
    account: &Account,
    folder_ref: Option<&str>,
    target: &str,
    by_id: bool,
    out_path: Option<&Path>,
    data_dir: &Path,
) -> Result<PreparedExport> {
    let resolved = match resolve_cli_target(store, account.id, folder_ref, target, by_id) {
        Ok(resolved) => resolved,
        Err(Error::Config(message)) => return Err(Error::Config(add_sync_hint(message))),
        Err(other) => return Err(other),
    };
    let identity = resolved.identity();
    let message = resolved.message;
    let folder = store.folder_by_id(message.folder_id)?.ok_or_else(|| {
        Error::Config(format!(
            "message {} folder row is missing locally; run `eas-cli sync` and retry",
            message.id
        ))
    })?;
    if folder.account_id != account.id {
        return Err(Error::Config(
            "message folder does not belong to the configured account; run `eas-cli sync` and retry"
                .to_string(),
        ));
    }

    let request = item_ops::build_fetch_raw_mime_request(&folder.server_id, &message.server_id)?;

    let plan = match out_path {
        Some(path) => TargetPlan::Explicit(validate_explicit_output_path(path)?),
        None => {
            let data_dir = absolute_path(data_dir)?;
            let safe_account = sanitize_file_name(&account.email.to_ascii_lowercase());
            let account_dir_name = format!("{safe_account}-{}", account.id);
            validate_safe_component(&account_dir_name)?;
            let safe_server_id = sanitize_file_name(&message.server_id);
            let base_file_name = sanitize_file_name(&format!("{safe_server_id}.eml"));
            validate_safe_component(&base_file_name)?;

            let eml_dir = data_dir.join(EXPORT_DIR_NAME);
            let account_dir = eml_dir.join(&account_dir_name);
            validate_existing_real_directory(&data_dir)?;
            validate_existing_real_directory(&eml_dir)?;
            validate_existing_real_directory(&account_dir)?;
            TargetPlan::Default {
                data_dir,
                account_dir_name,
                base_file_name,
            }
        }
    };

    Ok(PreparedExport {
        identity,
        folder_id: folder.id,
        folder_server_id: folder.server_id,
        server_id: message.server_id,
        subject: message.subject,
        request,
        plan,
    })
}

/// 执行 Fetch、严格解析原始 MIME 并落盘。只读 DB（除 `Store::open` 的既有初始化/迁移外）。
pub fn export_eml(
    transport: &dyn CommandTransport,
    store: &Store,
    prepared: PreparedExport,
) -> Result<ExportOutcome> {
    export_eml_with_replace(
        transport,
        store,
        prepared,
        &secure_fs::publish_file_noreplace,
        &secure_fs::replace_file,
    )
}

#[cfg(test)]
fn export_eml_with<P>(
    transport: &dyn CommandTransport,
    store: &Store,
    prepared: PreparedExport,
    publish: &P,
) -> Result<ExportOutcome>
where
    P: Fn(&Path, &Path) -> io::Result<()>,
{
    export_eml_with_replace(
        transport,
        store,
        prepared,
        publish,
        &secure_fs::replace_file,
    )
}

fn export_eml_with_replace<P, R>(
    transport: &dyn CommandTransport,
    store: &Store,
    prepared: PreparedExport,
    publish: &P,
    replace: &R,
) -> Result<ExportOutcome>
where
    P: Fn(&Path, &Path) -> io::Result<()>,
    R: Fn(&Path, &Path) -> io::Result<()>,
{
    let response = transport
        .post("ItemOperations", &prepared.request, true)
        .map_err(mask_transport_error)?;
    let bytes = item_ops::parse_fetch_raw_mime_response(&response)?;

    // 只读复查：Fetch 期间消息被删除或身份变化时明确失败，不写文件。
    let _current = require_message_exact(store, &prepared.identity)?;

    let path = match prepared.plan {
        TargetPlan::Explicit(target) => publish_explicit(&target, &bytes, replace)?,
        TargetPlan::Default {
            data_dir,
            account_dir_name,
            base_file_name,
        } => {
            ensure_secure_dir(&data_dir)?;
            let eml_dir = data_dir.join(EXPORT_DIR_NAME);
            ensure_secure_dir(&eml_dir)?;
            let account_dir = eml_dir.join(&account_dir_name);
            ensure_secure_dir(&account_dir)?;
            publish_default_with(
                &account_dir,
                &base_file_name,
                &bytes,
                MAX_EXPORT_FILE_SUFFIX,
                publish,
            )?
        }
    };

    let bytes_len = bytes.len();
    Ok(ExportOutcome {
        id: prepared.identity.message_id,
        folder_id: prepared.folder_id,
        folder_server_id: prepared.folder_server_id,
        server_id: prepared.server_id,
        subject: prepared.subject,
        path,
        bytes: bytes_len,
        body_type: item_ops::BODY_TYPE_MIME,
        truncated: false,
    })
}

fn add_sync_hint(message: String) -> String {
    if message.contains("sync") {
        return message;
    }
    if message.contains("not found")
        || message.contains("out of range")
        || message.contains("has no messages")
    {
        format!("{message}; run `eas-cli sync` first to download messages")
    } else {
        message
    }
}

fn publish_explicit<R>(target: &Path, bytes: &[u8], replace: &R) -> Result<PathBuf>
where
    R: Fn(&Path, &Path) -> io::Result<()>,
{
    validate_explicit_target_existing(target)?;
    let parent = target
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    ensure_parent_directory(parent)?;
    validate_explicit_target_existing(target)?;
    let temp = create_temp_file(parent, bytes)?;
    let result = replace(&temp, target);
    match result {
        Ok(()) => {
            let _ = fs::remove_file(&temp);
            Ok(target.to_path_buf())
        }
        Err(err) => {
            let _ = fs::remove_file(&temp);
            Err(io_with_context(
                format!("failed to replace output file {}", target.display()),
                err,
            ))
        }
    }
}

fn publish_default_with<P>(
    dir: &Path,
    base_name: &str,
    bytes: &[u8],
    max_candidates: u32,
    publish: &P,
) -> Result<PathBuf>
where
    P: Fn(&Path, &Path) -> io::Result<()>,
{
    validate_safe_component(base_name)?;
    let mut occupied_keys = existing_collision_keys(dir)?;
    let temp = create_temp_file(dir, bytes)?;
    let mut published: Option<PathBuf> = None;
    for index in 1..=max_candidates {
        let candidate_name = candidate_name(base_name, index)?;
        let key = collision_key(&candidate_name);
        let candidate = dir.join(&candidate_name);
        if occupied_keys.contains(&key) || path_entry_exists(&candidate)? {
            continue;
        }
        match publish(&temp, &candidate) {
            Ok(()) => {
                let _ = fs::remove_file(&temp);
                published = Some(candidate);
                break;
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                occupied_keys.insert(key);
                continue;
            }
            Err(err) => {
                let _ = fs::remove_file(&temp);
                return Err(io_with_context(
                    format!(
                        "failed to publish export file {} in {} without overwrite",
                        candidate_name,
                        dir.display()
                    ),
                    err,
                ));
            }
        }
    }
    if let Some(path) = published {
        return Ok(path);
    }
    let _ = fs::remove_file(&temp);
    Err(Error::Config(format!(
        "too many existing export files for {base_name} in {} (limit {max_candidates})",
        dir.display()
    )))
}

fn candidate_name(base_name: &str, index: u32) -> Result<String> {
    let name = if index == 1 {
        base_name.to_string()
    } else {
        let stem = base_name.strip_suffix(".eml").unwrap_or(base_name);
        format!("{stem}-{index}.eml")
    };
    validate_safe_component(&name)?;
    Ok(name)
}

fn validate_safe_component(name: &str) -> Result<()> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
        || name.chars().any(char::is_control)
    {
        return Err(Error::Config(format!(
            "unsafe export path component: {name:?}"
        )));
    }
    let mut components = Path::new(name).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(part)), None) if !part.is_empty() => {}
        _ => {
            return Err(Error::Config(format!(
                "unsafe export path component: {name:?}"
            )))
        }
    }
    if is_windows_reserved_name(name) || name.ends_with(' ') || name.ends_with('.') {
        return Err(Error::Config(format!(
            "unsafe export path component: {name:?}"
        )));
    }
    Ok(())
}

fn existing_collision_keys(dir: &Path) -> Result<HashSet<String>> {
    let mut keys = HashSet::new();
    match fs::read_dir(dir) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry.map_err(|err| {
                    io_with_context(format!("failed to list directory {}", dir.display()), err)
                })?;
                let name = entry.file_name();
                keys.insert(collision_key(&name.to_string_lossy()));
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(io_with_context(
                format!("failed to list directory {}", dir.display()),
                err,
            ))
        }
    }
    Ok(keys)
}

/// 文件名碰撞键：大小写不敏感 + 常见 Latin 预组合字符/组合附加符规范化折叠。
///
/// 作为原子不覆盖发布之外的前置筛选，避免在大小写敏感或 Unicode 规范化敏感的卷上
/// 产生视觉/等价碰撞的文件名；真正的不覆盖保证仍由系统原子发布原语完成。
fn collision_key(name: &str) -> String {
    let lowered = name.to_lowercase();
    let mut out = String::with_capacity(lowered.len());
    for ch in lowered.chars() {
        if ('\u{0300}'..='\u{036F}').contains(&ch) {
            continue;
        }
        match fold_accented(ch) {
            Some(base) => out.push(base),
            None => out.push(ch),
        }
    }
    out
}

fn fold_accented(ch: char) -> Option<char> {
    match ch {
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą' => Some('a'),
        'ç' | 'ć' | 'ĉ' | 'ċ' | 'č' => Some('c'),
        'ď' => Some('d'),
        'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' => Some('e'),
        'ĝ' | 'ğ' | 'ġ' | 'ģ' => Some('g'),
        'ĥ' => Some('h'),
        'ì' | 'í' | 'î' | 'ï' | 'ĩ' | 'ī' | 'ĭ' | 'į' => Some('i'),
        'ĵ' => Some('j'),
        'ķ' => Some('k'),
        'ĺ' | 'ļ' | 'ľ' => Some('l'),
        'ñ' | 'ń' | 'ņ' | 'ň' => Some('n'),
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ō' | 'ŏ' | 'ő' => Some('o'),
        'ŕ' | 'ŗ' | 'ř' => Some('r'),
        'ś' | 'ŝ' | 'ş' | 'š' => Some('s'),
        'ţ' | 'ť' => Some('t'),
        'ù' | 'ú' | 'û' | 'ü' | 'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' => Some('u'),
        'ŵ' => Some('w'),
        'ý' | 'ÿ' | 'ŷ' => Some('y'),
        'ź' | 'ż' | 'ž' => Some('z'),
        _ => None,
    }
}

fn create_temp_file(dir: &Path, bytes: &[u8]) -> Result<PathBuf> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    for _ in 0..TEMP_ATTEMPTS {
        let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let name = format!("{TEMP_PREFIX}{}-{nanos}-{counter}", std::process::id());
        let path = dir.join(name);
        match secure_fs::write_private_file(&path, bytes) {
            Ok(()) => return Ok(path),
            Err(Error::Io(err)) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    Err(Error::Io(io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!(
            "failed to allocate a unique temporary export file in {}",
            dir.display()
        ),
    )))
}

fn validate_explicit_output_path(path: &Path) -> Result<PathBuf> {
    if path.as_os_str().is_empty() {
        return Err(Error::InvalidInput(
            "output path must not be empty".to_string(),
        ));
    }
    let Some(text) = path.to_str() else {
        return Err(Error::InvalidInput(format!(
            "output path is not valid UTF-8: {}",
            path.display()
        )));
    };
    if path.file_name().is_none() {
        return Err(Error::InvalidInput(format!(
            "invalid output path: {}",
            path.display()
        )));
    }
    if text.chars().last().is_some_and(std::path::is_separator) {
        return Err(Error::InvalidInput(format!(
            "invalid output path (must not end with a path separator): {}",
            path.display()
        )));
    }
    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(Error::InvalidInput(format!(
            "invalid output path (must not contain '..'): {}",
            path.display()
        )));
    }
    let absolute = absolute_path(path)?;
    validate_explicit_target_existing(&absolute)?;
    if let Some(parent) = absolute
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        validate_existing_real_directory(parent)?;
    }
    Ok(absolute)
}

fn validate_explicit_target_existing(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if is_reparse_point(&meta)
                || meta.file_type().is_symlink()
                || !meta.file_type().is_file()
            {
                Err(Error::InvalidInput(format!(
                    "refusing to export to {}: target is a directory, symlink, junction, \
                     reparse point, or non-regular file",
                    path.display()
                )))
            } else {
                Ok(())
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(io_with_context(
            format!("failed to inspect output path {}", path.display()),
            err,
        )),
    }
}

fn ensure_parent_directory(parent: &Path) -> Result<()> {
    validate_existing_real_directory(parent)?;
    if !path_entry_exists(parent)? {
        fs::create_dir_all(parent).map_err(|err| {
            io_with_context(
                format!("failed to create directory {}", parent.display()),
                err,
            )
        })?;
    }
    let meta = fs::symlink_metadata(parent).map_err(|err| {
        io_with_context(
            format!("failed to inspect directory {}", parent.display()),
            err,
        )
    })?;
    check_real_directory_metadata(parent, &meta)
}

/// 创建或校验默认导出树的单个目录组件：缺失时用 `create_private_dir` 单级创建
/// （0700 / Windows 私密 DACL）；无论新建或复用，都要求是真实目录（非 symlink/junction/
/// reparse point），并通过不跟随链接的目录句柄校验、收紧为私有权限；无法收紧则拒绝使用。
fn ensure_secure_dir(path: &Path) -> Result<()> {
    ensure_secure_dir_with(path, secure_fs::tighten_dir_permissions)
}

fn ensure_secure_dir_with<F>(path: &Path, tighten: F) -> Result<()>
where
    F: Fn(&Path) -> Result<()>,
{
    validate_existing_ancestors(path)?;
    match fs::symlink_metadata(path) {
        Ok(meta) => check_real_directory_metadata(path, &meta)?,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            match secure_fs::create_private_dir(path) {
                Ok(()) => {}
                Err(create_err) if create_err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(create_err) => {
                    return Err(io_with_context(
                        format!("failed to create directory {}", path.display()),
                        create_err,
                    ))
                }
            }
            let meta = fs::symlink_metadata(path).map_err(|err| {
                io_with_context(
                    format!("failed to inspect directory {}", path.display()),
                    err,
                )
            })?;
            check_real_directory_metadata(path, &meta)?;
        }
        Err(err) => {
            return Err(io_with_context(
                format!("failed to inspect directory {}", path.display()),
                err,
            ))
        }
    }
    tighten(path)
}

/// 若路径已存在，要求它是真实目录（不跟随 symlink）；不存在则允许。
fn validate_existing_real_directory(path: &Path) -> Result<()> {
    validate_existing_ancestors(path)?;
    match fs::symlink_metadata(path) {
        Ok(meta) => check_real_directory_metadata(path, &meta),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(io_with_context(
            format!("failed to inspect directory {}", path.display()),
            err,
        )),
    }
}

#[cfg(windows)]
fn validate_existing_ancestors(path: &Path) -> Result<()> {
    for ancestor in path.ancestors().skip(1) {
        if ancestor.as_os_str().is_empty() {
            continue;
        }
        match fs::symlink_metadata(ancestor) {
            Ok(meta) => check_real_directory_metadata(ancestor, &meta)?,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(io_with_context(
                    format!("failed to inspect directory {}", ancestor.display()),
                    err,
                ))
            }
        }
    }
    Ok(())
}

#[cfg(not(windows))]
fn validate_existing_ancestors(_path: &Path) -> Result<()> {
    Ok(())
}

#[cfg(windows)]
fn is_reparse_point(meta: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

#[cfg(not(windows))]
fn is_reparse_point(_meta: &fs::Metadata) -> bool {
    false
}

fn check_real_directory_metadata(path: &Path, meta: &fs::Metadata) -> Result<()> {
    if meta.file_type().is_dir() && !meta.file_type().is_symlink() && !is_reparse_point(meta) {
        Ok(())
    } else {
        Err(Error::Config(format!(
            "refusing to use export directory that is not a real directory \
             (symlink, junction, reparse point, or non-directory): {}",
            path.display()
        )))
    }
}

fn path_entry_exists(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(io_with_context(
            format!("failed to inspect path {}", path.display()),
            err,
        )),
    }
}

fn absolute_path(path: &Path) -> Result<PathBuf> {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|err| {
                io_with_context(
                    format!("failed to resolve current directory for {}", path.display()),
                    err,
                )
            })?
            .join(path)
    };
    let mut cleaned = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::CurDir => {}
            other => cleaned.push(other.as_os_str()),
        }
    }
    Ok(cleaned)
}

fn io_with_context(context: String, err: io::Error) -> Error {
    Error::Io(io::Error::new(err.kind(), format!("{context}: {err}")))
}

/// 屏蔽 transport 错误中的服务器响应片段/URL 细节，仅保留状态码/上下文。
fn mask_transport_error(err: Error) -> Error {
    const CONTEXT: &str = "ItemOperations raw MIME fetch failed";
    match err {
        Error::Auth(message) => match leading_http_status(&message) {
            Some(code) => Error::Auth(format!(
                "{CONTEXT}: HTTP {code} authentication rejected by EAS server"
            )),
            None => Error::Auth(format!("{CONTEXT}: authentication rejected")),
        },
        Error::Protocol(message) => match leading_http_status(&message) {
            Some(code) if (300..400).contains(&code) => {
                Error::Protocol(format!("{CONTEXT}: HTTP {code} redirect not followed"))
            }
            Some(code) => Error::Protocol(format!("{CONTEXT}: HTTP {code} from EAS server")),
            None => Error::Protocol(format!("{CONTEXT}: protocol error from EAS server")),
        },
        Error::Network(_) => Error::Network(format!("{CONTEXT}: network request failed")),
        Error::Wbxml(_) => Error::Protocol(format!("{CONTEXT}: invalid WBXML response")),
        Error::Config(_) | Error::InvalidInput(_) | Error::Io(_) | Error::Db(_) => {
            Error::Protocol(format!("{CONTEXT}: request failed"))
        }
    }
}

fn leading_http_status(message: &str) -> Option<u16> {
    let rest = message.strip_prefix("HTTP ")?;
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    if digits.is_empty() {
        None
    } else {
        digits.parse::<u16>().ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eas::models::Folder;
    use crate::store::{NewAttachment, NewMessage};
    use crate::wbxml::{encode, tokens, WbxmlNode};
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::sync::atomic::AtomicUsize;
    use std::sync::{Arc, Barrier};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    const PAGE_IO: u8 = tokens::PAGE_ITEM_OPERATIONS;
    const PAGE_ASB: u8 = tokens::PAGE_AIRSYNC_BASE;

    struct TempRoot {
        dir: PathBuf,
    }

    impl TempRoot {
        fn new(name: &str) -> Self {
            let id = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "eas-cli-service-eml-test-{}-{}-{}",
                std::process::id(),
                id,
                name
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self { dir }
        }

        fn path(&self) -> &Path {
            &self.dir
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    enum MockReply {
        Ok(Vec<u8>),
        Err(Error),
    }

    struct MockTransport {
        replies: RefCell<VecDeque<MockReply>>,
        requests: RefCell<Vec<(String, Vec<u8>, bool)>>,
    }

    impl MockTransport {
        fn new(replies: Vec<MockReply>) -> Self {
            Self {
                replies: RefCell::new(VecDeque::from(replies)),
                requests: RefCell::new(Vec::new()),
            }
        }

        fn ok(bytes: Vec<u8>) -> Self {
            Self::new(vec![MockReply::Ok(bytes)])
        }

        fn requests(&self) -> Vec<(String, Vec<u8>, bool)> {
            self.requests.borrow().clone()
        }
    }

    impl CommandTransport for MockTransport {
        fn post(&self, cmd: &str, body: &[u8], idempotent: bool) -> Result<Vec<u8>> {
            self.requests
                .borrow_mut()
                .push((cmd.to_string(), body.to_vec(), idempotent));
            match self.replies.borrow_mut().pop_front() {
                Some(MockReply::Ok(bytes)) => Ok(bytes),
                Some(MockReply::Err(err)) => Err(err),
                None => Err(Error::Network("mock transport exhausted".to_string())),
            }
        }
    }

    struct MutatingTransport<F: Fn()> {
        reply: Vec<u8>,
        after_post: F,
        posts: AtomicUsize,
    }

    impl<F: Fn()> CommandTransport for MutatingTransport<F> {
        fn post(&self, _cmd: &str, _body: &[u8], _idempotent: bool) -> Result<Vec<u8>> {
            self.posts.fetch_add(1, Ordering::SeqCst);
            (self.after_post)();
            Ok(self.reply.clone())
        }
    }

    struct BarrierTransport {
        reply: Vec<u8>,
        barrier: Arc<Barrier>,
    }

    impl CommandTransport for BarrierTransport {
        fn post(&self, _cmd: &str, _body: &[u8], _idempotent: bool) -> Result<Vec<u8>> {
            self.barrier.wait();
            Ok(self.reply.clone())
        }
    }

    fn raw_mime_response(mime: &[u8]) -> Vec<u8> {
        let data = if let Ok(text) = std::str::from_utf8(mime) {
            WbxmlNode::text(PAGE_ASB, "Data", text)
        } else {
            WbxmlNode::opaque(PAGE_ASB, "Data", mime.to_vec())
        };
        raw_mime_response_with_body(WbxmlNode::with_children(
            PAGE_ASB,
            "Body",
            vec![
                WbxmlNode::text(PAGE_ASB, "Type", "4"),
                WbxmlNode::text(PAGE_ASB, "EstimatedDataSize", mime.len().to_string()),
                data,
            ],
        ))
    }

    fn raw_mime_response_with_body(body: WbxmlNode) -> Vec<u8> {
        let properties = WbxmlNode::with_children(PAGE_IO, "Properties", vec![body]);
        let fetch = WbxmlNode::with_children(
            PAGE_IO,
            "Fetch",
            vec![WbxmlNode::text(PAGE_IO, "Status", "1"), properties],
        );
        let root = WbxmlNode::with_children(
            PAGE_IO,
            "ItemOperations",
            vec![
                WbxmlNode::text(PAGE_IO, "Status", "1"),
                WbxmlNode::with_children(PAGE_IO, "Response", vec![fetch]),
            ],
        );
        encode(&root).unwrap()
    }

    fn body_with_type(type_str: &str) -> WbxmlNode {
        WbxmlNode::with_children(
            PAGE_ASB,
            "Body",
            vec![
                WbxmlNode::text(PAGE_ASB, "Type", type_str),
                WbxmlNode::text(PAGE_ASB, "EstimatedDataSize", "5"),
                WbxmlNode::text(PAGE_ASB, "Data", "hello"),
            ],
        )
    }

    struct Fixture {
        root: TempRoot,
        db_path: PathBuf,
        data_dir: PathBuf,
        store: Store,
        account: Account,
        folder_id: i64,
        message_id: i64,
    }

    fn setup_fixture(name: &str) -> Fixture {
        let root = TempRoot::new(name);
        let data_dir = root.path().join("data");
        let db_path = data_dir.join("eas.db");
        let store = Store::open(&db_path).unwrap();
        let account_id = store
            .upsert_account(
                "alice@example.com",
                "mail.example.com",
                "eascli-12345678",
                "eascli",
            )
            .unwrap();
        let folders = store
            .upsert_folders(
                account_id,
                &[
                    Folder {
                        server_id: "1".to_string(),
                        parent_id: "0".to_string(),
                        display_name: "收件箱".to_string(),
                        folder_type: 2,
                    },
                    Folder {
                        server_id: "5".to_string(),
                        parent_id: "0".to_string(),
                        display_name: "垃圾邮件".to_string(),
                        folder_type: 12,
                    },
                ],
            )
            .unwrap();
        let message_id = store
            .upsert_message(
                folders[0].id,
                &NewMessage {
                    server_id: "1:abc".to_string(),
                    subject: Some("Test subject".to_string()),
                    ..NewMessage::default()
                },
            )
            .unwrap();
        let account = store
            .account_by_email("alice@example.com")
            .unwrap()
            .unwrap();
        Fixture {
            root,
            db_path,
            data_dir,
            store,
            account,
            folder_id: folders[0].id,
            message_id,
        }
    }

    fn expected_default_path(data_dir: &Path, account: &Account, safe_server: &str) -> PathBuf {
        data_dir
            .join("eml")
            .join(format!(
                "{}-{}",
                sanitize_file_name(&account.email.to_ascii_lowercase()),
                account.id
            ))
            .join(format!("{safe_server}.eml"))
    }

    #[cfg(unix)]
    fn create_dir_link(link: &Path, target: &Path) {
        std::os::unix::fs::symlink(target, link).unwrap();
    }

    #[cfg(windows)]
    fn create_dir_link(link: &Path, target: &Path) {
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .status()
            .expect("spawn mklink");
        assert!(status.success(), "mklink /J failed: {status}");
    }

    fn temp_files_in(dir: &Path) -> Vec<String> {
        match fs::read_dir(dir) {
            Ok(entries) => entries
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .filter(|name| name.starts_with(TEMP_PREFIX))
                .collect(),
            Err(_) => Vec::new(),
        }
    }

    #[test]
    fn default_export_writes_expected_path_private_permissions_and_exact_bytes() {
        let fixture = setup_fixture("default-ok");
        let mime = "Subject: 测试 ✓\r\nFrom: alice@example.com\r\n\r\nbody  \r\n\r\n";
        let transport = MockTransport::ok(raw_mime_response(mime.as_bytes()));
        let prepared = prepare_export(
            &fixture.store,
            &fixture.account,
            None,
            "1",
            false,
            None,
            &fixture.data_dir,
        )
        .unwrap();
        assert_eq!(
            prepared.request,
            item_ops::build_fetch_raw_mime_request("1", "1:abc").unwrap()
        );
        let outcome = export_eml(&transport, &fixture.store, prepared).expect("export raw MIME");
        let expected = expected_default_path(&fixture.data_dir, &fixture.account, "1_abc");
        assert_eq!(outcome.path, expected);
        assert_eq!(outcome.id, fixture.message_id);
        assert_eq!(outcome.folder_id, fixture.folder_id);
        assert_eq!(outcome.folder_server_id, "1");
        assert_eq!(outcome.server_id, "1:abc");
        assert_eq!(outcome.subject.as_deref(), Some("Test subject"));
        assert_eq!(outcome.bytes, mime.len());
        assert_eq!(outcome.body_type, 4);
        assert!(!outcome.truncated);
        assert_eq!(fs::read(&expected).unwrap(), mime.as_bytes());
        assert!(temp_files_in(expected.parent().unwrap()).is_empty());

        let requests = transport.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].0, "ItemOperations");
        assert!(requests[0].2, "raw MIME fetch must be idempotent");
        assert_eq!(
            requests[0].1,
            item_ops::build_fetch_raw_mime_request("1", "1:abc").unwrap()
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode =
                |path: &Path| fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&fixture.data_dir.join("eml")), 0o700);
            assert_eq!(mode(expected.parent().unwrap()), 0o700);
            assert_eq!(mode(&expected), 0o600);
        }
    }

    #[test]
    fn existing_default_file_is_not_overwritten_and_suffixes_increment() {
        let fixture = setup_fixture("suffix");
        let account_dir = expected_default_path(&fixture.data_dir, &fixture.account, "1_abc")
            .parent()
            .unwrap()
            .to_path_buf();
        fs::create_dir_all(&account_dir).unwrap();
        let base = account_dir.join("1_abc.eml");
        fs::write(&base, b"old content").unwrap();

        let mime1 = "Subject: one\r\n\r\nfirst";
        let mime2 = "Subject: two\r\n\r\nsecond";
        let transport = MockTransport::new(vec![
            MockReply::Ok(raw_mime_response(mime1.as_bytes())),
            MockReply::Ok(raw_mime_response(mime2.as_bytes())),
        ]);
        let p1 = prepare_export(
            &fixture.store,
            &fixture.account,
            None,
            "1",
            false,
            None,
            &fixture.data_dir,
        )
        .unwrap();
        let o1 = export_eml(&transport, &fixture.store, p1).unwrap();
        assert_eq!(o1.path, account_dir.join("1_abc-2.eml"));
        assert_eq!(fs::read(&base).unwrap(), b"old content");
        assert_eq!(fs::read(&o1.path).unwrap(), mime1.as_bytes());

        let p2 = prepare_export(
            &fixture.store,
            &fixture.account,
            None,
            "1",
            false,
            None,
            &fixture.data_dir,
        )
        .unwrap();
        let o2 = export_eml(&transport, &fixture.store, p2).unwrap();
        assert_eq!(o2.path, account_dir.join("1_abc-3.eml"));
        assert_eq!(fs::read(&o2.path).unwrap(), mime2.as_bytes());
        assert!(temp_files_in(&account_dir).is_empty());
    }

    #[test]
    fn default_candidates_avoid_case_unicode_and_cleaned_name_collisions() {
        // 1) 大小写碰撞：已有 1_A_B.eml，目标 1_a_b.eml 必须用 -2。
        let fixture = setup_fixture("case-collision");
        let account_dir = expected_default_path(&fixture.data_dir, &fixture.account, "1_a_b")
            .parent()
            .unwrap()
            .to_path_buf();
        fs::create_dir_all(&account_dir).unwrap();
        fs::write(account_dir.join("1_A_B.eml"), b"keep").unwrap();
        let mut msg = NewMessage {
            server_id: "1:a/b".to_string(),
            ..NewMessage::default()
        };
        msg.server_id = "1:a/b".to_string();
        fixture
            .store
            .upsert_message(
                fixture.folder_id,
                &NewMessage {
                    server_id: "1:a/b".to_string(),
                    ..NewMessage::default()
                },
            )
            .unwrap();
        // 新消息 id 未知：用 --id 的 ServerId 唯一前缀定位。
        let transport = MockTransport::ok(raw_mime_response(b"Subject: slash\r\n\r\nbody"));
        let prepared = prepare_export(
            &fixture.store,
            &fixture.account,
            None,
            "1:a/b",
            true,
            None,
            &fixture.data_dir,
        )
        .unwrap();
        let outcome = export_eml(&transport, &fixture.store, prepared).unwrap();
        assert_eq!(outcome.path, account_dir.join("1_a_b-2.eml"));
        assert_eq!(fs::read(account_dir.join("1_A_B.eml")).unwrap(), b"keep");

        // 2) Unicode 规范化碰撞：已有 NFD 形式的 cafe\u{301}.eml，目标 café（NFC）应使用 -2。
        let fixture = setup_fixture("unicode-collision");
        let account_dir = expected_default_path(&fixture.data_dir, &fixture.account, "café")
            .parent()
            .unwrap()
            .to_path_buf();
        fs::create_dir_all(&account_dir).unwrap();
        fs::write(account_dir.join("cafe\u{301}.eml"), b"keep-nfd").unwrap();
        let store = &fixture.store;
        let folders = store
            .upsert_folders(
                fixture.account.id,
                &[Folder {
                    server_id: "1".to_string(),
                    parent_id: "0".to_string(),
                    display_name: "收件箱".to_string(),
                    folder_type: 2,
                }],
            )
            .unwrap();
        store
            .upsert_message(
                folders[0].id,
                &NewMessage {
                    server_id: "café".to_string(),
                    ..NewMessage::default()
                },
            )
            .unwrap();
        let transport = MockTransport::ok(raw_mime_response(b"Subject: cafe\r\n\r\nbody"));
        let prepared = prepare_export(
            &fixture.store,
            &fixture.account,
            None,
            "café",
            true,
            None,
            &fixture.data_dir,
        )
        .unwrap();
        let outcome = export_eml(&transport, &fixture.store, prepared).unwrap();
        assert_eq!(outcome.path, account_dir.join("café-2.eml"));
        assert_eq!(
            fs::read(account_dir.join("cafe\u{301}.eml")).unwrap(),
            b"keep-nfd"
        );

        // 3) 清洗后同名（slash / backslash 都变成 _）：两个消息依次导出得到 base 与 -2。
        let fixture = setup_fixture("cleaned-collision");
        let folders = fixture
            .store
            .upsert_folders(
                fixture.account.id,
                &[Folder {
                    server_id: "1".to_string(),
                    parent_id: "0".to_string(),
                    display_name: "收件箱".to_string(),
                    folder_type: 2,
                }],
            )
            .unwrap();
        fixture
            .store
            .upsert_message(
                folders[0].id,
                &NewMessage {
                    server_id: "2:x/y".to_string(),
                    ..NewMessage::default()
                },
            )
            .unwrap();
        fixture
            .store
            .upsert_message(
                folders[0].id,
                &NewMessage {
                    server_id: "2:x\\y".to_string(),
                    ..NewMessage::default()
                },
            )
            .unwrap();
        let account_dir = expected_default_path(&fixture.data_dir, &fixture.account, "2_x_y")
            .parent()
            .unwrap()
            .to_path_buf();
        let transport = MockTransport::new(vec![
            MockReply::Ok(raw_mime_response(b"Subject: one\r\n\r\na")),
            MockReply::Ok(raw_mime_response(b"Subject: two\r\n\r\nb")),
        ]);
        let p1 = prepare_export(
            &fixture.store,
            &fixture.account,
            None,
            "2:x/y",
            true,
            None,
            &fixture.data_dir,
        )
        .unwrap();
        let o1 = export_eml(&transport, &fixture.store, p1).unwrap();
        let p2 = prepare_export(
            &fixture.store,
            &fixture.account,
            None,
            "2:x\\y",
            true,
            None,
            &fixture.data_dir,
        )
        .unwrap();
        let o2 = export_eml(&transport, &fixture.store, p2).unwrap();
        assert_eq!(o1.path, account_dir.join("2_x_y.eml"));
        assert_eq!(o2.path, account_dir.join("2_x_y-2.eml"));
        assert_ne!(fs::read(&o1.path).unwrap(), fs::read(&o2.path).unwrap());
    }

    #[test]
    fn sanitized_same_account_names_use_account_id_and_traversal_names_stay_inside() {
        let root = TempRoot::new("accounts");
        let data_dir = root.path().join("data");
        let store = Store::open(&data_dir.join("eas.db")).unwrap();

        let mut accounts = Vec::new();
        for email in ["a/b@example.com", "a?b@example.com", "CON"] {
            let account_id = store
                .upsert_account(email, "mail.example.com", "eascli-12345678", "eascli")
                .unwrap();
            let folders = store
                .upsert_folders(
                    account_id,
                    &[Folder {
                        server_id: "1".to_string(),
                        parent_id: "0".to_string(),
                        display_name: "收件箱".to_string(),
                        folder_type: 2,
                    }],
                )
                .unwrap();
            store
                .upsert_message(
                    folders[0].id,
                    &NewMessage {
                        server_id: "../../evil".to_string(),
                        subject: Some("S".to_string()),
                        ..NewMessage::default()
                    },
                )
                .unwrap();
            accounts.push(store.account_by_email(email).unwrap().expect("account row"));
        }

        let mut paths = Vec::new();
        for account in &accounts {
            let transport = MockTransport::ok(raw_mime_response(b"Subject: x\r\n\r\nbody"));
            let prepared =
                prepare_export(&store, account, None, "1", false, None, &data_dir).unwrap();
            let outcome = export_eml(&transport, &store, prepared).unwrap();
            assert!(outcome.path.is_absolute());
            assert!(outcome.path.starts_with(data_dir.join("eml")));
            assert!(outcome
                .path
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .ends_with(".eml"));
            paths.push(outcome.path);
        }
        assert_ne!(
            paths[0], paths[1],
            "sanitized same account email must not collide"
        );
        assert!(paths[0]
            .parent()
            .unwrap()
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .ends_with(&format!("-{}", accounts[0].id)));
        // Windows 保留名账号/文件被 sanitize 规避。
        assert_eq!(
            paths[2]
                .parent()
                .unwrap()
                .file_name()
                .unwrap()
                .to_str()
                .unwrap(),
            format!("_con-{}", accounts[2].id)
        );

        // Windows 保留名 server_id → _CON.eml。
        let folder = store.folder_by_type(accounts[0].id, 2).unwrap().unwrap();
        store
            .upsert_message(
                folder.id,
                &NewMessage {
                    server_id: "CON".to_string(),
                    ..NewMessage::default()
                },
            )
            .unwrap();
        let transport = MockTransport::ok(raw_mime_response(b"Subject: x\r\n\r\nbody"));
        let prepared =
            prepare_export(&store, &accounts[0], None, "CON", true, None, &data_dir).unwrap();
        let outcome = export_eml(&transport, &store, prepared).unwrap();
        assert_eq!(
            outcome.path.file_name().unwrap().to_str().unwrap(),
            "_CON.eml"
        );
    }

    #[test]
    fn unsafe_default_directory_components_are_rejected_before_fetch() {
        // eml 目录为 symlink。
        let fixture = setup_fixture("symlink-eml");
        let outside = fixture.root.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::create_dir_all(&fixture.data_dir).unwrap();
        create_dir_link(&fixture.data_dir.join("eml"), &outside);
        let err = prepare_export(
            &fixture.store,
            &fixture.account,
            None,
            "1",
            false,
            None,
            &fixture.data_dir,
        )
        .unwrap_err();
        assert!(matches!(err, Error::Config(_)), "err={err}");
        assert!(err.to_string().contains("real directory"), "{err}");
        assert!(fs::read_dir(&outside).unwrap().next().is_none());

        // 账号目录为 symlink。
        let fixture = setup_fixture("symlink-account");
        let outside = fixture.root.path().join("outside-account");
        fs::create_dir_all(&outside).unwrap();
        let eml_dir = fixture.data_dir.join("eml");
        fs::create_dir_all(&eml_dir).unwrap();
        let account_dir_name = format!(
            "{}-{}",
            sanitize_file_name(&fixture.account.email.to_ascii_lowercase()),
            fixture.account.id
        );
        create_dir_link(&eml_dir.join(&account_dir_name), &outside);
        let err = prepare_export(
            &fixture.store,
            &fixture.account,
            None,
            "1",
            false,
            None,
            &fixture.data_dir,
        )
        .unwrap_err();
        assert!(matches!(err, Error::Config(_)), "err={err}");
        assert!(err.to_string().contains("real directory"), "{err}");

        // data_dir 自身为 symlink。
        let mut fixture = setup_fixture("symlink-data");
        let real_data = fixture.root.path().join("real-data");
        // Windows 不允许重命名仍被 SQLite 打开的数据目录；先关闭连接，
        // 建立目录链接后按原路径重新打开。
        drop(fixture.store);
        fs::rename(&fixture.data_dir, &real_data).unwrap();
        create_dir_link(&fixture.data_dir, &real_data);
        fixture.store = Store::open(&fixture.db_path).unwrap();
        let err = prepare_export(
            &fixture.store,
            &fixture.account,
            None,
            "1",
            false,
            None,
            &fixture.data_dir,
        )
        .unwrap_err();
        assert!(matches!(err, Error::Config(_)), "err={err}");

        // 账号目录位置是普通文件。
        let fixture = setup_fixture("file-component");
        let eml_dir = fixture.data_dir.join("eml");
        fs::create_dir_all(&eml_dir).unwrap();
        let account_dir_name = format!(
            "{}-{}",
            sanitize_file_name(&fixture.account.email.to_ascii_lowercase()),
            fixture.account.id
        );
        fs::write(eml_dir.join(account_dir_name), b"not a dir").unwrap();
        let err = prepare_export(
            &fixture.store,
            &fixture.account,
            None,
            "1",
            false,
            None,
            &fixture.data_dir,
        )
        .unwrap_err();
        assert!(matches!(err, Error::Config(_)), "err={err}");
    }

    #[test]
    fn default_directories_are_reused_when_safe() {
        let fixture = setup_fixture("reuse-dirs");
        let transport = MockTransport::new(vec![
            MockReply::Ok(raw_mime_response(b"Subject: 1\r\n\r\na")),
            MockReply::Ok(raw_mime_response(b"Subject: 2\r\n\r\nb")),
        ]);
        let p1 = prepare_export(
            &fixture.store,
            &fixture.account,
            None,
            "1",
            false,
            None,
            &fixture.data_dir,
        )
        .unwrap();
        let o1 = export_eml(&transport, &fixture.store, p1).unwrap();
        let dir = o1.path.parent().unwrap().to_path_buf();
        let p2 = prepare_export(
            &fixture.store,
            &fixture.account,
            None,
            "1",
            false,
            None,
            &fixture.data_dir,
        )
        .unwrap();
        let o2 = export_eml(&transport, &fixture.store, p2).unwrap();
        assert_eq!(o2.path.parent().unwrap(), dir);
        assert_ne!(o1.path, o2.path);
    }

    #[test]
    fn explicit_output_creates_parent_replaces_and_rejects_bad_targets() {
        let fixture = setup_fixture("explicit");
        let out_dir = fixture.root.path().join("out");
        let target = out_dir.join("nested").join("mail.eml");
        let mime = "Subject: explicit\r\n\r\nbody";
        let transport = MockTransport::new(vec![
            MockReply::Ok(raw_mime_response(mime.as_bytes())),
            MockReply::Ok(raw_mime_response(b"Subject: replaced\r\n\r\nnew")),
        ]);
        let p1 = prepare_export(
            &fixture.store,
            &fixture.account,
            None,
            "1",
            false,
            Some(&target),
            &fixture.data_dir,
        )
        .unwrap();
        let o1 = export_eml(&transport, &fixture.store, p1).unwrap();
        assert_eq!(o1.path, target);
        assert_eq!(fs::read(&target).unwrap(), mime.as_bytes());
        assert!(temp_files_in(target.parent().unwrap()).is_empty());

        // 已存在目标文件允许原子替换（不留备份/临时文件）。
        let p2 = prepare_export(
            &fixture.store,
            &fixture.account,
            None,
            "1",
            false,
            Some(&target),
            &fixture.data_dir,
        )
        .unwrap();
        let o2 = export_eml(&transport, &fixture.store, p2).unwrap();
        assert_eq!(o2.path, target);
        assert_eq!(fs::read(&target).unwrap(), b"Subject: replaced\r\n\r\nnew");
        assert!(temp_files_in(target.parent().unwrap()).is_empty());

        // 无效 -o 在 prepare（联网前）拒绝。
        let dir_target = fixture.root.path().join("out");
        fs::create_dir_all(&dir_target).unwrap();
        for bad in [
            dir_target.clone(),
            fixture
                .root
                .path()
                .join("with..dot")
                .join("..")
                .join("x.eml"),
            PathBuf::from(format!(
                "{}separator{}",
                dir_target.join("x").display(),
                std::path::MAIN_SEPARATOR
            )),
            PathBuf::new(),
        ] {
            let err = prepare_export(
                &fixture.store,
                &fixture.account,
                None,
                "1",
                false,
                Some(&bad),
                &fixture.data_dir,
            )
            .unwrap_err();
            assert!(
                matches!(err, Error::InvalidInput(_)),
                "bad={} err={err}",
                bad.display()
            );
        }

        // symlink 目标（含悬空）与 symlink 父目录在 prepare 拒绝。
        let real_file = fixture.root.path().join("real.eml");
        fs::write(&real_file, b"real").unwrap();
        #[cfg(unix)]
        {
            let link_target = fixture.root.path().join("link.eml");
            std::os::unix::fs::symlink(&real_file, &link_target).unwrap();
            let err = prepare_export(
                &fixture.store,
                &fixture.account,
                None,
                "1",
                false,
                Some(&link_target),
                &fixture.data_dir,
            )
            .unwrap_err();
            assert!(matches!(err, Error::InvalidInput(_)), "err={err}");

            let dangling = fixture.root.path().join("dangling.eml");
            std::os::unix::fs::symlink(fixture.root.path().join("missing"), &dangling).unwrap();
            let err = prepare_export(
                &fixture.store,
                &fixture.account,
                None,
                "1",
                false,
                Some(&dangling),
                &fixture.data_dir,
            )
            .unwrap_err();
            assert!(matches!(err, Error::InvalidInput(_)), "err={err}");

            let real_dir = fixture.root.path().join("realdir");
            fs::create_dir_all(&real_dir).unwrap();
            let link_dir = fixture.root.path().join("linkdir");
            std::os::unix::fs::symlink(&real_dir, &link_dir).unwrap();
            let err = prepare_export(
                &fixture.store,
                &fixture.account,
                None,
                "1",
                false,
                Some(&link_dir.join("x.eml")),
                &fixture.data_dir,
            )
            .unwrap_err();
            assert!(matches!(err, Error::Config(_)), "err={err}");
        }
    }

    #[test]
    fn explicit_target_appearing_as_directory_during_fetch_fails_cleanly() {
        let fixture = setup_fixture("explicit-race");
        let target = fixture.root.path().join("race.eml");
        let target_for_hook = target.clone();
        let transport = MutatingTransport {
            reply: raw_mime_response(b"Subject: race\r\n\r\nbody"),
            after_post: move || {
                fs::create_dir_all(&target_for_hook).unwrap();
            },
            posts: AtomicUsize::new(0),
        };
        let prepared = prepare_export(
            &fixture.store,
            &fixture.account,
            None,
            "1",
            false,
            Some(&target),
            &fixture.data_dir,
        )
        .unwrap();
        let err = export_eml(&transport, &fixture.store, prepared).unwrap_err();
        assert!(matches!(err, Error::InvalidInput(_)), "err={err}");
        assert!(target.is_dir());
        assert_eq!(transport.posts.load(Ordering::SeqCst), 1);
        assert!(temp_files_in(fixture.root.path()).is_empty());
    }

    #[test]
    fn db_business_rows_are_not_modified_by_export() {
        let fixture = setup_fixture("readonly-db");
        // 添加附件与 sync_state，覆盖四张业务表。
        let folder = fixture
            .store
            .folder_by_id(fixture.folder_id)
            .unwrap()
            .unwrap();
        fixture
            .store
            .upsert_message(
                folder.id,
                &NewMessage {
                    server_id: "1:with-attach".to_string(),
                    subject: Some("Attach".to_string()),
                    has_attachments: true,
                    attachments: vec![NewAttachment {
                        display_name: Some("a.bin".to_string()),
                        file_reference: "1:with-attach:1".to_string(),
                        size: Some(3),
                        is_inline: false,
                        content_id: None,
                    }],
                    ..NewMessage::default()
                },
            )
            .unwrap();
        fixture
            .store
            .save_sync_key(folder.id, "sync-key-1")
            .unwrap();

        let conn = rusqlite::Connection::open(&fixture.db_path).unwrap();
        let snapshot = |conn: &rusqlite::Connection| {
            ["message", "attachment", "folder", "sync_state"]
                .into_iter()
                .map(|table| {
                    let mut stmt = conn
                        .prepare(&format!("SELECT * FROM {table} ORDER BY 1"))
                        .unwrap();
                    let columns = stmt.column_count();
                    let mut rows = stmt.query([]).unwrap();
                    let mut out = Vec::new();
                    while let Some(row) = rows.next().unwrap() {
                        let mut cells = Vec::new();
                        for index in 0..columns {
                            cells.push(format!("{:?}", row.get_ref(index).unwrap()));
                        }
                        out.push(cells.join("|"));
                    }
                    (table, out)
                })
                .collect::<Vec<_>>()
        };
        let before = snapshot(&conn);
        drop(conn);

        let transport = MockTransport::ok(raw_mime_response(b"Subject: x\r\n\r\nbody"));
        let prepared = prepare_export(
            &fixture.store,
            &fixture.account,
            None,
            "1",
            false,
            None,
            &fixture.data_dir,
        )
        .unwrap();
        export_eml(&transport, &fixture.store, prepared).unwrap();

        let conn = rusqlite::Connection::open(&fixture.db_path).unwrap();
        let after = snapshot(&conn);
        assert_eq!(before, after);
    }

    #[test]
    fn target_resolution_handles_sequence_id_prefix_ambiguity_and_account_scope() {
        let root = TempRoot::new("targets");
        let data_dir = root.path().join("data");
        let store = Store::open(&data_dir.join("eas.db")).unwrap();
        let alice_id = store
            .upsert_account(
                "alice@example.com",
                "mail.example.com",
                "eascli-12345678",
                "eascli",
            )
            .unwrap();
        let bob_id = store
            .upsert_account(
                "bob@example.com",
                "mail.example.com",
                "eascli-87654321",
                "eascli",
            )
            .unwrap();
        let alice_folders = store
            .upsert_folders(
                alice_id,
                &[
                    Folder {
                        server_id: "1".to_string(),
                        parent_id: "0".to_string(),
                        display_name: "收件箱".to_string(),
                        folder_type: 2,
                    },
                    Folder {
                        server_id: "5".to_string(),
                        parent_id: "0".to_string(),
                        display_name: "垃圾邮件".to_string(),
                        folder_type: 12,
                    },
                ],
            )
            .unwrap();
        let bob_folders = store
            .upsert_folders(
                bob_id,
                &[Folder {
                    server_id: "1".to_string(),
                    parent_id: "0".to_string(),
                    display_name: "收件箱".to_string(),
                    folder_type: 2,
                }],
            )
            .unwrap();
        let alice_old = store
            .upsert_message(
                alice_folders[0].id,
                &NewMessage {
                    server_id: "1:alpha-one".to_string(),
                    received_at: Some("2026-12-20T10:00:00Z".to_string()),
                    ..NewMessage::default()
                },
            )
            .unwrap();
        let alice_new = store
            .upsert_message(
                alice_folders[0].id,
                &NewMessage {
                    server_id: "1:alpha-two".to_string(),
                    received_at: Some("2026-12-21T10:00:00Z".to_string()),
                    ..NewMessage::default()
                },
            )
            .unwrap();
        let _alice_junk = store
            .upsert_message(
                alice_folders[1].id,
                &NewMessage {
                    server_id: "5:junk".to_string(),
                    received_at: Some("2026-12-22T10:00:00Z".to_string()),
                    ..NewMessage::default()
                },
            )
            .unwrap();
        let bob_message = store
            .upsert_message(
                bob_folders[0].id,
                &NewMessage {
                    server_id: "1:alpha-bob".to_string(),
                    received_at: Some("2026-12-22T10:00:00Z".to_string()),
                    ..NewMessage::default()
                },
            )
            .unwrap();
        let alice = store
            .account_by_email("alice@example.com")
            .unwrap()
            .unwrap();

        // 默认收件箱 seq 1 = 最新消息。
        let p = prepare_export(&store, &alice, None, "1", false, None, &data_dir).unwrap();
        assert_eq!(p.identity.message_id, alice_new);
        assert_eq!(p.folder_server_id, "1");
        assert_eq!(p.server_id, "1:alpha-two");

        // seq 2 = 较旧消息；-f 指定文件夹。
        let p = prepare_export(&store, &alice, None, "2", false, None, &data_dir).unwrap();
        assert_eq!(p.identity.message_id, alice_old);
        let p = prepare_export(
            &store,
            &alice,
            Some("垃圾邮件"),
            "1",
            false,
            None,
            &data_dir,
        )
        .unwrap();
        assert_eq!(p.folder_server_id, "5");
        assert_eq!(p.server_id, "5:junk");

        // 序号越界提示先 sync。
        let err = prepare_export(&store, &alice, None, "99", false, None, &data_dir).unwrap_err();
        assert!(matches!(err, Error::Config(_)), "err={err}");
        assert!(err.to_string().contains("sync"), "{err}");

        // --id：本地数字 id 精确匹配；忽略 -f。
        let p = prepare_export(
            &store,
            &alice,
            Some("垃圾邮件"),
            &alice_old.to_string(),
            true,
            None,
            &data_dir,
        )
        .unwrap();
        assert_eq!(p.identity.message_id, alice_old);
        assert_eq!(p.folder_server_id, "1");

        // --id：ServerId 唯一前缀。
        let p = prepare_export(&store, &alice, None, "1:alpha-o", true, None, &data_dir).unwrap();
        assert_eq!(p.identity.message_id, alice_old);

        // --id：前缀歧义。
        let err =
            prepare_export(&store, &alice, None, "1:alpha", true, None, &data_dir).unwrap_err();
        assert!(matches!(err, Error::Config(_)), "err={err}");
        assert!(err.to_string().contains("ambiguous"), "{err}");

        // --id：跨账号不可见（ServerId 与本地 id 都只解析当前账号）。
        for target in ["1:alpha-bob", &bob_message.to_string()] {
            let err =
                prepare_export(&store, &alice, None, target, true, None, &data_dir).unwrap_err();
            assert!(matches!(err, Error::Config(_)), "err={err}");
            assert!(err.to_string().contains("sync"), "{err}");
        }
    }

    #[test]
    fn invalid_or_failing_responses_do_not_write_and_do_not_leak_sentinels() {
        let fixture = setup_fixture("failures");
        let sentinel = "SENTINEL_Top-Secret-Header: value";
        let prepared = prepare_export(
            &fixture.store,
            &fixture.account,
            None,
            "1",
            false,
            None,
            &fixture.data_dir,
        )
        .unwrap();

        // 先放一个已有默认文件，验证失败时保留。
        let account_dir = expected_default_path(&fixture.data_dir, &fixture.account, "1_abc")
            .parent()
            .unwrap()
            .to_path_buf();
        fs::create_dir_all(&account_dir).unwrap();
        let base = account_dir.join("1_abc.eml");
        fs::write(&base, b"keep-existing").unwrap();

        let cases = vec![
            (
                MockReply::Err(Error::Auth(format!(
                    "HTTP 401 authentication rejected by EAS server: {sentinel}"
                ))),
                3,
            ),
            (
                MockReply::Err(Error::Protocol(format!(
                    "HTTP 500 from EAS server: {sentinel}"
                ))),
                5,
            ),
            (
                MockReply::Err(Error::Network(format!("HTTP request failed: {sentinel}"))),
                4,
            ),
            (
                MockReply::Err(Error::Protocol(format!(
                    "HTTP 302 redirect not followed: {sentinel}"
                ))),
                5,
            ),
            (
                MockReply::Ok(raw_mime_response_with_body(body_with_type("1"))),
                5,
            ),
            (
                MockReply::Ok(raw_mime_response_with_body(WbxmlNode::with_children(
                    PAGE_ASB,
                    "Body",
                    vec![
                        WbxmlNode::text(PAGE_ASB, "Type", "4"),
                        WbxmlNode::text(PAGE_ASB, "EstimatedDataSize", "0"),
                        WbxmlNode::text(PAGE_ASB, "Data", ""),
                    ],
                ))),
                5,
            ),
            (
                MockReply::Ok(raw_mime_response_with_body(WbxmlNode::with_children(
                    PAGE_ASB,
                    "Body",
                    vec![
                        WbxmlNode::text(PAGE_ASB, "Type", "4"),
                        WbxmlNode::text(PAGE_ASB, "EstimatedDataSize", "999"),
                        WbxmlNode::text(PAGE_ASB, "Truncated", "1"),
                        WbxmlNode::text(PAGE_ASB, "Data", "hello"),
                    ],
                ))),
                5,
            ),
            (
                MockReply::Ok(raw_mime_response_with_body(WbxmlNode::with_children(
                    PAGE_ASB,
                    "Body",
                    vec![
                        WbxmlNode::text(PAGE_ASB, "Type", "4"),
                        WbxmlNode::text(PAGE_ASB, "EstimatedDataSize", "999"),
                        WbxmlNode::text(PAGE_ASB, "Data", "hello"),
                    ],
                ))),
                5,
            ),
            (MockReply::Ok(vec![0x03, 0x01, 0x6A, 0x00, 0xFF, 0xFF]), 5),
            (MockReply::Ok(Vec::new()), 5),
        ];

        for (index, (reply, expected_exit)) in cases.into_iter().enumerate() {
            let transport = MockTransport::new(vec![reply]);
            let err = export_eml(&transport, &fixture.store, prepared.clone()).unwrap_err();
            assert_eq!(err.exit_code(), expected_exit, "case {index} err={err}");
            let message = format!("{err}");
            assert!(
                !message.contains(sentinel),
                "case {index} leaked: {message}"
            );
            assert!(!message.contains("BODY-"), "case {index} leaked: {message}");
            assert_eq!(fs::read(&base).unwrap(), b"keep-existing");
            assert!(
                temp_files_in(&account_dir).is_empty(),
                "case {index} left temp files"
            );
            let names: Vec<String> = fs::read_dir(&account_dir)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            assert_eq!(names, vec!["1_abc.eml".to_string()], "case {index}");
        }

        // 直接检查 transport 错误屏蔽保留上下文/状态码。
        let auth = mask_transport_error(Error::Auth(format!("HTTP 403 denied: {sentinel}")));
        assert!(matches!(auth, Error::Auth(_)));
        assert!(auth.to_string().contains("HTTP 403"), "{auth}");
        assert!(!auth.to_string().contains(sentinel));
        let redirect = mask_transport_error(Error::Protocol(format!("HTTP 302 ... {sentinel}")));
        assert!(redirect.to_string().contains("HTTP 302"), "{redirect}");
        assert!(!redirect.to_string().contains(sentinel));
        let network = mask_transport_error(Error::Network(sentinel.to_string()));
        assert_eq!(network.exit_code(), 4);
        assert!(!network.to_string().contains(sentinel));
    }

    #[test]
    fn publish_failure_preserves_existing_target_and_cleans_temp() {
        let fixture = setup_fixture("publish-fail");
        let account_dir = expected_default_path(&fixture.data_dir, &fixture.account, "1_abc")
            .parent()
            .unwrap()
            .to_path_buf();
        fs::create_dir_all(&account_dir).unwrap();
        let base = account_dir.join("1_abc.eml");
        fs::write(&base, b"old target").unwrap();
        let transport = MockTransport::ok(raw_mime_response(b"Subject: x\r\n\r\nnew bytes"));
        let prepared = prepare_export(
            &fixture.store,
            &fixture.account,
            None,
            "1",
            false,
            None,
            &fixture.data_dir,
        )
        .unwrap();
        let publish = |_source: &Path, _destination: &Path| -> io::Result<()> {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "simulated filesystem without atomic no-replace publish",
            ))
        };
        let err = export_eml_with(&transport, &fixture.store, prepared, &publish).unwrap_err();
        assert!(err.to_string().contains("without overwrite"), "{err}");
        assert_eq!(fs::read(&base).unwrap(), b"old target");
        assert!(temp_files_in(&account_dir).is_empty());
        let names: Vec<String> = fs::read_dir(&account_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["1_abc.eml".to_string()]);
    }

    #[test]
    fn explicit_replace_failure_preserves_existing_target_and_cleans_temp() {
        let fixture = setup_fixture("explicit-replace-fail");
        let out_dir = fixture.root.path().join("out");
        fs::create_dir_all(&out_dir).unwrap();
        let target = out_dir.join("mail.eml");
        fs::write(&target, b"old target").unwrap();
        let transport = MockTransport::ok(raw_mime_response(b"Subject: x\r\n\r\nnew bytes"));
        let prepared = prepare_export(
            &fixture.store,
            &fixture.account,
            None,
            "1",
            false,
            Some(&target),
            &fixture.data_dir,
        )
        .unwrap();
        let replace = |_source: &Path, _destination: &Path| -> io::Result<()> {
            Err(io::Error::other("simulated replace_file failure"))
        };
        let err = export_eml_with_replace(
            &transport,
            &fixture.store,
            prepared,
            &secure_fs::publish_file_noreplace,
            &replace,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("failed to replace output file"),
            "{err}"
        );
        assert_eq!(fs::read(&target).unwrap(), b"old target");
        assert!(temp_files_in(&out_dir).is_empty());
        let names: Vec<String> = fs::read_dir(&out_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["mail.eml".to_string()]);
    }

    #[test]
    fn existing_loose_default_directories_are_tightened_to_private() {
        let fixture = setup_fixture("tighten-existing");
        let eml_dir = fixture.data_dir.join(EXPORT_DIR_NAME);
        let account_dir = expected_default_path(&fixture.data_dir, &fixture.account, "1_abc")
            .parent()
            .unwrap()
            .to_path_buf();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::create_dir_all(&account_dir).unwrap();
            for dir in [&fixture.data_dir, &eml_dir, &account_dir] {
                fs::set_permissions(dir, fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        // Windows：先给 data_dir 设置带 Everyone 且启用继承的宽松 DACL，
        // 再创建子目录让 eml/account 目录继承该宽松 ACE，随后导出应把三者都收紧。
        #[cfg(windows)]
        {
            set_loose_dacl(&fixture.data_dir);
            fs::create_dir_all(&account_dir).unwrap();
            assert_loose_dacl_with_everyone(&eml_dir);
            assert_loose_dacl_with_everyone(&account_dir);
        }
        let mime = b"Subject: loose\r\n\r\nbody";
        let transport = MockTransport::ok(raw_mime_response(mime));
        let prepared = prepare_export(
            &fixture.store,
            &fixture.account,
            None,
            "1",
            false,
            None,
            &fixture.data_dir,
        )
        .unwrap();
        let outcome = export_eml(&transport, &fixture.store, prepared).unwrap();
        assert_eq!(fs::read(&outcome.path).unwrap(), mime);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode =
                |path: &Path| fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&fixture.data_dir), 0o700);
            assert_eq!(mode(&eml_dir), 0o700);
            assert_eq!(mode(&account_dir), 0o700);
            assert_eq!(mode(&outcome.path), 0o600);

            // 目录句柄不跟随链接：symlink 不得被当作目录收紧，其指向的真实目录权限保持不变。
            let real_dir = fixture.root.path().join("real-loose");
            fs::create_dir_all(&real_dir).unwrap();
            fs::set_permissions(&real_dir, fs::Permissions::from_mode(0o755)).unwrap();
            let link = fixture.root.path().join("loose-link");
            std::os::unix::fs::symlink(&real_dir, &link).unwrap();
            let err = secure_fs::tighten_dir_permissions(&link).unwrap_err();
            assert!(matches!(err, Error::Io(_) | Error::Config(_)), "err={err}");
            let real_mode = fs::symlink_metadata(&real_dir)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(real_mode, 0o755);
        }
        #[cfg(windows)]
        {
            for dir in [&fixture.data_dir, &eml_dir, &account_dir] {
                assert_private_windows_dacl(dir);
            }
            assert_private_windows_dacl(&outcome.path);
        }
    }

    #[cfg(windows)]
    #[test]
    fn ensure_secure_dir_rejects_directory_when_dacl_tightening_fails() {
        let fixture = setup_fixture("tighten-fail");
        let eml_dir = fixture.data_dir.join(EXPORT_DIR_NAME);
        let err = ensure_secure_dir_with(&eml_dir, |path| {
            Err(Error::Io(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("simulated DACL apply failure for {}", path.display()),
            )))
        })
        .expect_err("DACL tightening failure must reject directory");
        assert!(
            err.to_string().contains("simulated DACL apply failure"),
            "err={err}"
        );
        assert!(eml_dir.exists());
        assert!(
            fs::read_dir(&eml_dir).unwrap().next().is_none(),
            "no export files may be written when tightening fails"
        );
    }

    #[cfg(windows)]
    fn ps_quote(path: &Path) -> String {
        format!("'{}'", path.display().to_string().replace('\'', "''"))
    }

    #[cfg(windows)]
    fn run_powershell(script: &str) -> String {
        let output = std::process::Command::new("powershell")
            .args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-Command",
                script,
            ])
            .output()
            .expect("run powershell");
        assert!(
            output.status.success(),
            "powershell failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    #[cfg(windows)]
    struct WindowsAclSnapshot {
        current_user: String,
        protected: bool,
        entries: Vec<(String, String)>,
    }

    #[cfg(windows)]
    fn inspect_windows_acl(path: &Path) -> WindowsAclSnapshot {
        let script = format!(
            r#"
$ErrorActionPreference = 'Stop'
Write-Output ("current=" + [System.Security.Principal.WindowsIdentity]::GetCurrent().User.Value)
$acl = Get-Acl -LiteralPath {path}
Write-Output ("protected=" + $acl.AreAccessRulesProtected)
foreach ($rule in $acl.Access) {{
  $sid = try {{ $rule.IdentityReference.Translate([System.Security.Principal.SecurityIdentifier]).Value }} catch {{ $rule.IdentityReference.Value }}
  Write-Output ("ace=" + $sid + "|" + $rule.AccessControlType)
}}
"#,
            path = ps_quote(path),
        );
        let text = run_powershell(&script);
        let current_user = text
            .lines()
            .find_map(|line| line.strip_prefix("current="))
            .unwrap_or_else(|| panic!("missing current user SID in ACL report: {text}"))
            .to_string();
        let protected = text
            .lines()
            .find_map(|line| line.strip_prefix("protected="))
            .map(|value| value == "True")
            .unwrap_or_else(|| panic!("missing protected flag in ACL report: {text}"));
        let entries = text
            .lines()
            .filter_map(|line| line.strip_prefix("ace="))
            .map(|rest| match rest.split_once('|') {
                Some((sid, kind)) => (sid.to_string(), kind.to_string()),
                None => (rest.to_string(), String::new()),
            })
            .collect();
        WindowsAclSnapshot {
            current_user,
            protected,
            entries,
        }
    }

    #[cfg(windows)]
    fn set_loose_dacl(path: &Path) {
        let script = format!(
            r#"
$ErrorActionPreference = 'Stop'
$sid = New-Object System.Security.Principal.SecurityIdentifier -ArgumentList 'S-1-1-0'
$rights = [System.Security.AccessControl.FileSystemRights]::FullControl
$inherit = [System.Security.AccessControl.InheritanceFlags]::ContainerInherit -bor [System.Security.AccessControl.InheritanceFlags]::ObjectInherit
$prop = [System.Security.AccessControl.PropagationFlags]::None
$rule = New-Object System.Security.AccessControl.FileSystemAccessRule -ArgumentList @($sid, $rights, $inherit, $prop, [System.Security.AccessControl.AccessControlType]::Allow)
$acl = Get-Acl -LiteralPath {path}
$acl.SetAccessRuleProtection($false, $true)
$acl.AddAccessRule($rule)
Set-Acl -LiteralPath {path} -AclObject $acl
"#,
            path = ps_quote(path),
        );
        run_powershell(&script);
    }

    #[cfg(windows)]
    fn assert_loose_dacl_with_everyone(path: &Path) {
        let snapshot = inspect_windows_acl(path);
        assert!(
            !snapshot.protected,
            "precondition: DACL should be inherited/unprotected for {}: {:?}",
            path.display(),
            snapshot.entries
        );
        assert!(
            snapshot
                .entries
                .iter()
                .any(|(sid, kind)| sid == "S-1-1-0" && kind == "Allow"),
            "precondition: Everyone ACE should be present for {}: {:?}",
            path.display(),
            snapshot.entries
        );
    }

    #[cfg(windows)]
    fn assert_private_windows_dacl(path: &Path) {
        let snapshot = inspect_windows_acl(path);
        assert!(
            snapshot.protected,
            "DACL must be protected for {}: {:?}",
            path.display(),
            snapshot.entries
        );
        for (sid, kind) in &snapshot.entries {
            assert_eq!(
                kind,
                "Allow",
                "unexpected ACE type on {}: sid={sid}",
                path.display()
            );
        }
        let mut sids: Vec<String> = snapshot
            .entries
            .iter()
            .map(|(sid, _)| sid.clone())
            .collect();
        sids.sort();
        sids.dedup();
        let mut expected = vec![
            snapshot.current_user,
            "S-1-5-18".to_string(),
            "S-1-5-32-544".to_string(),
        ];
        expected.sort();
        expected.dedup();
        assert_eq!(sids, expected, "path={}", path.display());
        assert!(
            !sids.iter().any(|sid| sid == "S-1-1-0"),
            "Everyone must not remain on {}",
            path.display()
        );
    }

    #[test]
    fn default_candidate_exhaustion_errors_and_cleans_temp() {
        let dir = TempRoot::new("exhaust");
        let target_dir = dir.path().join("dir");
        fs::create_dir_all(&target_dir).unwrap();
        fs::write(target_dir.join("base.eml"), b"one").unwrap();
        fs::write(target_dir.join("base-2.eml"), b"two").unwrap();
        let err = publish_default_with(
            &target_dir,
            "base.eml",
            b"payload",
            2,
            &secure_fs::publish_file_noreplace,
        )
        .unwrap_err();
        assert!(matches!(err, Error::Config(_)), "err={err}");
        assert!(err.to_string().contains("limit 2"), "{err}");
        assert_eq!(fs::read(target_dir.join("base.eml")).unwrap(), b"one");
        assert_eq!(fs::read(target_dir.join("base-2.eml")).unwrap(), b"two");
        assert!(temp_files_in(&target_dir).is_empty());
    }

    #[test]
    fn concurrent_default_publishes_do_not_overwrite_each_other() {
        let dir = TempRoot::new("concurrent");
        let target_dir = dir.path().join("dir");
        fs::create_dir_all(&target_dir).unwrap();
        for round in 0..8 {
            let start = Arc::new(Barrier::new(2));
            let payloads = [
                format!("Subject: round-{round}-zero\r\n\r\nAAAA"),
                format!("Subject: round-{round}-one\r\n\r\nBBBB"),
            ];
            let mut handles = Vec::new();
            for payload in payloads.clone() {
                let dir = target_dir.clone();
                let start = Arc::clone(&start);
                handles.push(std::thread::spawn(move || {
                    start.wait();
                    let bytes = payload.as_bytes();
                    publish_default_with(
                        &dir,
                        "1_abc.eml",
                        bytes,
                        MAX_EXPORT_FILE_SUFFIX,
                        &secure_fs::publish_file_noreplace,
                    )
                    .map(|path| (path, bytes.to_vec()))
                }));
            }
            let results: Vec<_> = handles
                .into_iter()
                .map(|handle| handle.join().unwrap().expect("concurrent publish"))
                .collect();
            assert_ne!(results[0].0, results[1].0);
            let mut contents = Vec::new();
            for (path, expected) in &results {
                let actual = fs::read(path).unwrap();
                assert_eq!(&actual, expected);
                contents.push(actual);
            }
            contents.sort();
            assert_eq!(contents.len(), 2);
            assert!(contents.contains(&payloads[0].as_bytes().to_vec()));
            assert!(contents.contains(&payloads[1].as_bytes().to_vec()));
            assert!(temp_files_in(&target_dir).is_empty());
        }
        // 所有并发产物均保留，文件名互不出等价碰撞。
        let names: Vec<String> = fs::read_dir(&target_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        let keys: HashSet<String> = names.iter().map(|name| collision_key(name)).collect();
        assert_eq!(keys.len(), names.len(), "names={names:?}");
        assert_eq!(names.len(), 16);
    }

    #[test]
    fn concurrent_full_exports_to_same_default_target_are_atomic() {
        let fixture = setup_fixture("concurrent-export");
        let prepared = prepare_export(
            &fixture.store,
            &fixture.account,
            None,
            "1",
            false,
            None,
            &fixture.data_dir,
        )
        .unwrap();
        let account_dir = expected_default_path(&fixture.data_dir, &fixture.account, "1_abc")
            .parent()
            .unwrap()
            .to_path_buf();
        let barrier = Arc::new(Barrier::new(2));
        let mimes = [
            "Subject: export-one\r\n\r\n1111",
            "Subject: export-two\r\n\r\n2222",
        ];
        let store_a = Store::open(&fixture.db_path).unwrap();
        let store_b = Store::open(&fixture.db_path).unwrap();
        let mut handles = Vec::new();
        for (store, mime) in [(store_a, mimes[0]), (store_b, mimes[1])] {
            let reply = raw_mime_response(mime.as_bytes());
            let barrier = Arc::clone(&barrier);
            let prepared = prepared.clone();
            handles.push(std::thread::spawn(move || {
                let transport = BarrierTransport { reply, barrier };
                let outcome = export_eml(&transport, &store, prepared).unwrap();
                (outcome.path, mime.as_bytes().to_vec())
            }));
        }
        let results: Vec<_> = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect();
        assert_ne!(results[0].0, results[1].0);
        assert_eq!(results[0].0.parent().unwrap(), account_dir.as_path());
        assert_eq!(results[1].0.parent().unwrap(), account_dir.as_path());
        assert_eq!(fs::read(&results[0].0).unwrap(), results[0].1);
        assert_eq!(fs::read(&results[1].0).unwrap(), results[1].1);
        assert!(temp_files_in(&account_dir).is_empty());
    }

    #[test]
    fn missing_database_is_initialized_then_reports_no_mail_with_sync_hint() {
        let root = TempRoot::new("missing-db");
        let data_dir = root.path().join("data");
        let db_path = data_dir.join("eas.db");
        assert!(!db_path.exists());
        let store = Store::open(&db_path).unwrap();
        assert!(db_path.exists(), "Store::open initializes the DB");
        let account = Account {
            id: 1,
            email: "alice@example.com".to_string(),
            server: "mail.example.com".to_string(),
            device_id: "eascli-12345678".to_string(),
            device_type: "eascli".to_string(),
            created_at: "2026-12-22T00:00:00Z".to_string(),
        };
        for (target, by_id) in [("1", false), ("1", true)] {
            let err =
                prepare_export(&store, &account, None, target, by_id, None, &data_dir).unwrap_err();
            assert!(matches!(err, Error::Config(_)), "err={err}");
            assert!(err.to_string().contains("sync"), "err={err}");
        }
    }

    #[test]
    fn old_schema_database_is_migrated_and_export_succeeds_without_business_writes() {
        let root = TempRoot::new("old-db");
        let data_dir = root.path().join("data");
        fs::create_dir_all(&data_dir).unwrap();
        let db_path = data_dir.join("eas.db");
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute_batch(
                r#"
                CREATE TABLE account (
                    id INTEGER PRIMARY KEY,
                    email TEXT NOT NULL UNIQUE,
                    server TEXT NOT NULL,
                    device_id TEXT NOT NULL,
                    device_type TEXT NOT NULL DEFAULT 'eascli',
                    created_at TEXT NOT NULL
                );
                CREATE TABLE folder (
                    id INTEGER PRIMARY KEY,
                    account_id INTEGER NOT NULL REFERENCES account(id),
                    server_id TEXT NOT NULL,
                    parent_id TEXT NOT NULL DEFAULT '0',
                    name TEXT NOT NULL,
                    type INTEGER NOT NULL DEFAULT 0,
                    last_sync TEXT,
                    UNIQUE(account_id, server_id)
                );
                CREATE TABLE message (
                    id INTEGER PRIMARY KEY,
                    folder_id INTEGER NOT NULL REFERENCES folder(id),
                    server_id TEXT NOT NULL,
                    subject TEXT,
                    from_addr TEXT,
                    to_addrs TEXT,
                    cc_addrs TEXT,
                    received_at TEXT,
                    read INTEGER NOT NULL DEFAULT 0,
                    importance INTEGER NOT NULL DEFAULT 1,
                    message_class TEXT,
                    body_text TEXT,
                    body_state TEXT NOT NULL DEFAULT 'missing',
                    has_attachments INTEGER NOT NULL DEFAULT 0,
                    smime TEXT,
                    UNIQUE(folder_id, server_id)
                );
                INSERT INTO account (id, email, server, device_id, device_type, created_at)
                VALUES (1, 'alice@example.com', 'mail.example.com', 'eascli-12345678', 'eascli', '2026-12-22T00:00:00Z');
                INSERT INTO folder (id, account_id, server_id, parent_id, name, type)
                VALUES (1, 1, '1', '0', '收件箱', 2);
                INSERT INTO message (id, folder_id, server_id, subject)
                VALUES (1, 1, '1:old', 'Old message');
                PRAGMA user_version = 1;
                "#,
            )
            .unwrap();
        }

        let store = Store::open(&db_path).expect("open migrates old schema");
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, crate::store::schema::SCHEMA_VERSION);
        let mut stmt = conn.prepare("PRAGMA table_info(message)").unwrap();
        let columns: Vec<String> = stmt
            .query_map([], |row| row.get::<_, String>(1))
            .unwrap()
            .map(|row| row.unwrap())
            .collect();
        assert!(
            columns.iter().any(|column| column == "body_html"),
            "{columns:?}"
        );
        assert!(
            columns.iter().any(|column| column == "html_state"),
            "{columns:?}"
        );
        drop(stmt);
        drop(conn);

        let account = store
            .account_by_email("alice@example.com")
            .unwrap()
            .unwrap();
        let mime = "Subject: migrated\r\n\r\nbody";
        let transport = MockTransport::ok(raw_mime_response(mime.as_bytes()));
        let prepared = prepare_export(&store, &account, None, "1", false, None, &data_dir)
            .expect("prepare after migration");
        let outcome = export_eml(&transport, &store, prepared).expect("export after migration");
        assert_eq!(
            outcome.path,
            expected_default_path(&data_dir, &account, "1_old")
        );
        assert_eq!(fs::read(&outcome.path).unwrap(), mime.as_bytes());

        // 不存在的序号在迁移后同样提示 sync。
        let err = prepare_export(&store, &account, None, "2", false, None, &data_dir).unwrap_err();
        assert!(err.to_string().contains("sync"), "{err}");
    }
}
