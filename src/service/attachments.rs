//! 附件列表与下载（DESIGN.md §4.3 ItemOperations Fetch / §5.1 attachment / §6 CLI）。
//!
//! - 列表与下载接收已解析的完整消息身份（账号 + 文件夹 + 本地 id + ServerId），
//!   在 service 层精确复查，不按全局前缀重查；
//! - 下载按 `FileReference` 发起 ItemOperations Fetch（幂等），base64 解码后落盘；
//! - 默认落盘目录：`{attachments_dir}/{safe_server_id_dir(message.server_id)}/{safe_display_name}`，
//!   文件名/目录名经过严格 sanitize，路径不逃逸 attachments 目录；
//! - 重名（或 sanitize 后同名）自动追加 `-2`、`-3`…；重下同一附件复用其 `local_path`。

use std::collections::HashSet;
use std::ffi::OsString;
#[cfg(unix)]
use std::fs::File;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;

use crate::eas::item_ops;
use crate::eas::transport::CommandTransport;
use crate::error::{Error, Result};
use crate::service::read::require_message_exact;
use crate::store::{MessageIdentity, Store, StoredAttachment, StoredMessage};

/// sanitize 后为空/非法时的兜底文件名。
pub const FALLBACK_FILE_NAME: &str = "attachment";
/// `server_id` 无法安全转成目录名时的兜底目录名。
pub const FALLBACK_SERVER_DIR: &str = "unknown";

const MAX_FILE_NAME_CHARS: usize = 180;
const MAX_FILE_NAME_BYTES: usize = 240;
const MAX_SERVER_DIR_CHARS: usize = 128;
const MAX_DUPLICATE_SUFFIX: u32 = 10_000;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Windows 保留设备名（大小写不敏感，带任意扩展名时同样保留）。
const WINDOWS_RESERVED_NAMES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// 判断文件名是否命中 Windows 保留设备名（比较第一个点之前、去尾部空格的 stem）。
pub(crate) fn is_windows_reserved_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or("");
    let stem = stem.trim_end_matches(|ch: char| ch.is_whitespace());
    let upper = stem.to_ascii_uppercase();
    WINDOWS_RESERVED_NAMES.contains(&upper.as_str())
}

/// 避免命中保留设备名：前缀 `_`，保持仍为单层文件名。
fn avoid_windows_reserved_name(name: String) -> String {
    if is_windows_reserved_name(&name) {
        format!("_{name}")
    } else {
        name
    }
}

/// 把服务器给的附件 display_name 清洗成安全的单层文件名。
///
/// 两平台使用同一套保守规则：
/// - `/`、`\`、NUL、控制字符与 Windows 非法字符 `< > : " | ? *` 替换为 `_`；
/// - 去掉 `..` 序列与首尾空白/点；
/// - 保留中文/Unicode 正常字符；
/// - Windows 保留名（`CON`/`PRN`/`AUX`/`NUL`/`COM1-9`/`LPT1-9`，含扩展名）前缀 `_`；
/// - 空、纯点或清洗后为空 → [`FALLBACK_FILE_NAME`]；
/// - 限制长度（字符数与 UTF-8 字节数）。
pub fn sanitize_file_name(name: &str) -> String {
    let mut cleaned = String::with_capacity(name.len());
    for ch in name.chars() {
        if ch == '\0'
            || ch.is_control()
            || matches!(ch, '/' | '\\' | '<' | '>' | ':' | '"' | '|' | '?' | '*')
        {
            cleaned.push('_');
        } else {
            cleaned.push(ch);
        }
    }
    let trimmed = cleaned.trim_matches(|ch: char| ch.is_whitespace() || ch == '.');
    if trimmed.is_empty() {
        return FALLBACK_FILE_NAME.to_string();
    }
    let trimmed = avoid_windows_reserved_name(trimmed.replace("..", "_"));
    let out = truncate_file_name(&trimmed);
    let out = out.trim_matches(|ch: char| ch.is_whitespace() || ch == '.');
    if out.is_empty() || out == "." || out == ".." {
        FALLBACK_FILE_NAME.to_string()
    } else {
        avoid_windows_reserved_name(out.to_string())
    }
}

/// 截断到长度上限；空间允许时保留扩展名（`<stem>-长截断<ext>` 的保扩展名语义）。
fn truncate_file_name(name: &str) -> String {
    if name.chars().count() <= MAX_FILE_NAME_CHARS && name.len() <= MAX_FILE_NAME_BYTES {
        return name.to_string();
    }
    let (stem, extension) = split_name(name);
    let ext_chars = extension.chars().count();
    let ext_bytes = extension.len();
    if !stem.is_empty() && ext_chars < MAX_FILE_NAME_CHARS && ext_bytes < MAX_FILE_NAME_BYTES {
        let max_chars = MAX_FILE_NAME_CHARS - ext_chars;
        let max_bytes = MAX_FILE_NAME_BYTES - ext_bytes;
        let mut truncated_stem = String::new();
        for (count, ch) in stem.chars().enumerate() {
            if count >= max_chars || truncated_stem.len() + ch.len_utf8() > max_bytes {
                break;
            }
            truncated_stem.push(ch);
        }
        let truncated_stem =
            truncated_stem.trim_end_matches(|ch: char| ch.is_whitespace() || ch == '.');
        if !truncated_stem.is_empty() {
            return format!("{truncated_stem}{extension}");
        }
    }
    let mut out = String::new();
    for (count, ch) in name.chars().enumerate() {
        if count >= MAX_FILE_NAME_CHARS || out.len() + ch.len_utf8() > MAX_FILE_NAME_BYTES {
            break;
        }
        out.push(ch);
    }
    out
}

/// 把 message `server_id` 清洗成安全的单层目录名。
///
/// 只保留 ASCII 字母数字与 `-_.`，其它字符替换为 `_`；去掉 `..` 与首尾点；
/// 空/纯点 → [`FALLBACK_SERVER_DIR`]；限制长度。
pub fn safe_server_id_dir(server_id: &str) -> String {
    let mut cleaned = String::with_capacity(server_id.len());
    for ch in server_id.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
            cleaned.push(ch);
        } else {
            cleaned.push('_');
        }
    }
    let trimmed = cleaned.trim_matches(|ch: char| ch == '.' || ch.is_whitespace());
    if trimmed.is_empty() {
        return FALLBACK_SERVER_DIR.to_string();
    }
    let trimmed: String = trimmed
        .replace("..", "_")
        .chars()
        .take(MAX_SERVER_DIR_CHARS)
        .collect();
    let trimmed = trimmed.trim_matches('.');
    if trimmed.is_empty() {
        FALLBACK_SERVER_DIR.to_string()
    } else {
        avoid_windows_reserved_name(trimmed.to_string())
    }
}

/// 附件列表结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentList {
    pub message: StoredMessage,
    pub attachments: Vec<StoredAttachment>,
}

/// 列出消息的附件（仅匹配已解析的完整消息身份）。
pub fn list_attachments(store: &Store, expected: &MessageIdentity) -> Result<AttachmentList> {
    let message = require_message_exact(store, expected)?;
    let attachments = message.attachments.clone();
    Ok(AttachmentList {
        message,
        attachments,
    })
}

/// 在一次下载的结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DownloadOutcome {
    /// 保存路径（与写入 DB 的 `attachment.local_path` 一致）。
    pub path: String,
    /// 实际写入的字节数。
    pub bytes: usize,
    /// 响应字节数与 Sync 元数据 `size` 不一致。
    pub size_mismatch: bool,
    /// 非致命警告（例如 size mismatch）。
    pub warning: Option<String>,
    /// 更新了 `local_path` 的附件记录。
    pub attachment: StoredAttachment,
}

/// 在消息附件中按本地 attachment id 或 FileReference（精确/唯一前缀）查找附件。
pub fn resolve_attachment(message: &StoredMessage, attach_ref: &str) -> Result<StoredAttachment> {
    let query = attach_ref.trim();
    if query.is_empty() {
        return Err(Error::Config("attachment id must not be empty".to_string()));
    }
    if message.attachments.is_empty() {
        return Err(Error::Config(format!(
            "message {} has no attachments; run `eas-cli sync` if it was synced before attachments were known",
            message.id
        )));
    }
    if query.chars().all(|ch| ch.is_ascii_digit()) {
        if let Ok(id) = query.parse::<i64>() {
            if let Some(found) = message
                .attachments
                .iter()
                .find(|attachment| attachment.id == id)
            {
                return Ok(found.clone());
            }
        }
    }

    let exact: Vec<&StoredAttachment> = message
        .attachments
        .iter()
        .filter(|attachment| attachment.file_reference == query)
        .collect();
    if exact.len() == 1 {
        return Ok(exact[0].clone());
    }
    if exact.len() > 1 {
        return Err(ambiguous_attachment_error(message, query, &exact));
    }

    let matches: Vec<&StoredAttachment> = message
        .attachments
        .iter()
        .filter(|attachment| attachment.file_reference.starts_with(query))
        .collect();
    match matches.len() {
        0 => Err(Error::Config(format!(
            "attachment not found in message {}: {query}; run `eas-cli attachments --id {}` to list available attachments",
            message.id, message.id
        ))),
        1 => Ok(matches[0].clone()),
        _ => Err(ambiguous_attachment_error(message, query, &matches)),
    }
}

fn ambiguous_attachment_error(
    message: &StoredMessage,
    query: &str,
    matches: &[&StoredAttachment],
) -> Error {
    let candidates: Vec<String> = matches
        .iter()
        .take(8)
        .map(|attachment| {
            format!(
                "id={} file_reference={}",
                attachment.id, attachment.file_reference
            )
        })
        .collect();
    let suffix = if matches.len() > 8 { ", ..." } else { "" };
    Error::Config(format!(
        "ambiguous attachment reference \"{query}\" in message {}: matches {} attachments: {}{suffix}; \
         use a longer file_reference prefix or the local attachment id",
        message.id,
        matches.len(),
        candidates.join("; ")
    ))
}

/// 读取草稿现有附件字节：始终按 `file_reference` 用 ItemOperations Fetch 取回。
///
/// 草稿发送/编辑不能信任本地缓存路径（相对路径、符号链接替换、同名不同
/// FileReference 都可能指向无关文件），因此不使用 `local_path`，确保字节与
/// 当前 FileReference 绑定。不修改数据库/文件。
pub(crate) fn load_draft_attachment_bytes(
    transport: &dyn CommandTransport,
    attachment: &StoredAttachment,
) -> Result<Vec<u8>> {
    if attachment.file_reference.trim().is_empty() {
        return Err(Error::Config(
            "draft attachment metadata is missing a FileReference; run `eas-cli sync -f 草稿箱` before editing or sending"
                .to_string(),
        ));
    }
    let request = item_ops::build_fetch_attachment_request(&attachment.file_reference)?;
    let response = transport.post("ItemOperations", &request, true)?;
    item_ops::parse_fetch_attachment_response(&response)
}

/// 通过 ItemOperations Fetch 下载附件并落盘，更新 DB `attachment.local_path`。
///
/// - 仅接受已解析的完整消息身份，并在 Fetch 前后与 DB 写入时精确校验（id 复用/
///   跨账号变化时明确失败，不访问另一账号数据）；
/// - `out_path` 为 `Some` 时写到用户指定路径（空/根/含 `..`/非 UTF-8 路径在 Fetch 前拒绝；
///   父目录不存在会自动创建）；
/// - 否则写到 `attachments_dir/<safe_server_id_dir(server_id)>/<sanitize_file_name(display_name)>`；
///   `attachments_dir` 与该子目录必须是真实目录（symlink/文件会被拒绝）；
/// - Fetch/解析失败时不写文件、不更新 DB；
/// - 同一目标文件的默认路径选择、覆盖/回滚按父目录串行化（Unix 下为进程内互斥 +
///   父目录 `flock`，可同机跨进程；非 Unix 下仅进程内互斥，不提供跨进程保证），
///   备份在锁内原子创建；DB 更新失败时仅在当前文件仍是本次写入内容时恢复旧内容，若当前文件
///   已被其它写入改变则保留不覆盖，备份缺失时也绝不先删除当前文件；
/// - 响应字节数与 `attachment.size` 不一致返回 `size_mismatch=true` 与 warning；
///   空 Data 且 `size` 未知也返回 warning（不静默当正常 0 字节）。
pub fn download_attachment(
    transport: &dyn CommandTransport,
    store: &Store,
    expected: &MessageIdentity,
    attach_ref: &str,
    out_path: Option<&Path>,
    attachments_dir: &Path,
) -> Result<DownloadOutcome> {
    download_attachment_impl(
        transport,
        store,
        expected,
        attach_ref,
        out_path,
        attachments_dir,
        || {},
    )
}

fn download_attachment_impl<F: FnOnce()>(
    transport: &dyn CommandTransport,
    store: &Store,
    expected: &MessageIdentity,
    attach_ref: &str,
    out_path: Option<&Path>,
    attachments_dir: &Path,
    after_write: F,
) -> Result<DownloadOutcome> {
    let message = require_message_exact(store, expected)?;
    let attachment = resolve_attachment(&message, attach_ref)?;

    // 路径与参数校验提前到网络请求之前（非法 -o / 非 UTF-8 / 危险目录不触发 Fetch）。
    // 显式 `-o` 路径（含相对路径，先基于当前目录展开）的父目录及祖先
    // junction/reparse point 在联网前校验。默认输出目录此时只做只读校验、不创建目录；
    // 真正的目标文件名在获取锁并读取最新消息快照后再选择，避免并发下载同一
    // display_name 互相覆盖。
    let explicit_target = if let Some(path) = out_path {
        validate_output_path(path)?;
        let resolved = resolve_explicit_output_path(path)?;
        if let Some(parent) = resolved.parent().filter(|p| !p.as_os_str().is_empty()) {
            validate_existing_real_directory(parent)?;
        }
        Some(resolved)
    } else {
        validate_default_target_parent(&message, attachments_dir)?;
        None
    };

    let request = item_ops::build_fetch_attachment_request(&attachment.file_reference)?;
    let response = transport.post("ItemOperations", &request, true)?;
    let bytes = item_ops::parse_fetch_attachment_response(&response)?;

    // Fetch 期间消息/附件可能已被删除或 id 被复用；创建目录/加锁前先按完整身份复查。
    let refreshed = require_message_exact(store, expected)?;
    let attachment = require_current_attachment(&refreshed, &attachment, expected)?;

    let lock_dir = if let Some(resolved) = &explicit_target {
        prepare_target_parent(resolved, true, attachments_dir)?;
        resolved
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf()
    } else {
        prepare_default_target_parent(&refreshed, attachments_dir)?;
        attachments_dir.join(safe_server_id_dir(&refreshed.server_id))
    };
    let _lock = acquire_download_lock(&lock_dir)?;

    // 持锁后基于最新精确身份快照重新解析附件并选择目标路径；锁覆盖
    // “选择路径 → 备份/写入 → 更新 DB/回滚”全流程。
    let fresh_message = require_message_exact(store, expected)?;
    let attachment = require_current_attachment(&fresh_message, &attachment, expected)?;
    let target = choose_target_path(
        &fresh_message,
        &attachment,
        explicit_target.as_deref(),
        attachments_dir,
    )?;
    let target = if target.is_absolute() {
        target
    } else {
        std::env::current_dir()
            .map_err(|err| {
                io_with_context(
                    format!(
                        "failed to resolve current directory for {}",
                        target.display()
                    ),
                    err,
                )
            })?
            .join(&target)
    };
    let path_string = target.to_str().map(str::to_string).ok_or_else(|| {
        Error::Config(format!(
            "output path is not valid UTF-8: {}",
            target.display()
        ))
    })?;

    let target_existed = path_entry_exists(&target)?;
    let backup = if target_existed {
        Some(back_up_existing_target(&target)?)
    } else {
        None
    };

    if let Err(write_err) = write_atomic(&target, &bytes) {
        if let Some(backup) = &backup {
            return match restore_existing_target(&target, backup, &bytes) {
                Ok(()) => Err(write_err),
                Err(restore_msg) => Err(Error::Io(std::io::Error::other(format!(
                    "{write_err}; additionally failed to restore previous file: {restore_msg}"
                )))),
            };
        }
        return Err(write_err);
    }

    after_write();

    match store.update_attachment_local_path(
        expected,
        attachment.id,
        &attachment.file_reference,
        &path_string,
    ) {
        Ok(true) => {
            if let Some(backup) = &backup {
                if let Err(err) = fs::remove_file(backup) {
                    return Err(Error::Io(std::io::Error::new(
                        err.kind(),
                        format!(
                            "recorded local_path for attachment {} and wrote {}, \
                             but failed to remove backup file {}: {err}",
                            attachment.id,
                            target.display(),
                            backup.display()
                        ),
                    )));
                }
            }
        }
        Ok(false) => {
            return Err(local_path_update_error(
                attachment.id,
                &target,
                &path_string,
                backup.as_deref(),
                &bytes,
                "attachment row not found or message identity changed",
            ));
        }
        Err(err) => {
            return Err(local_path_update_error(
                attachment.id,
                &target,
                &path_string,
                backup.as_deref(),
                &bytes,
                &err.to_string(),
            ));
        }
    }

    let mut stored = attachment.clone();
    stored.local_path = Some(path_string.clone());

    let bytes_len = bytes.len();
    let expected_size = attachment.size;
    let size_mismatch = expected_size.is_some_and(|size| u64::from(size) != bytes_len as u64);
    let label = attachment
        .display_name
        .as_deref()
        .filter(|name| !name.trim().is_empty())
        .unwrap_or(&attachment.file_reference);
    let warning = if size_mismatch {
        Some(format!(
            "attachment {} ({}) size mismatch: Sync metadata says {} bytes, fetched {} bytes",
            attachment.id,
            label,
            expected_size.unwrap_or_default(),
            bytes_len
        ))
    } else if bytes_len == 0 && expected_size.is_none() {
        Some(format!(
            "attachment {} ({}) response Data is empty (0 bytes) and Sync metadata has no size; saved empty file",
            attachment.id, label
        ))
    } else {
        None
    };

    Ok(DownloadOutcome {
        path: path_string,
        bytes: bytes_len,
        size_mismatch,
        warning,
        attachment: stored,
    })
}

static DOWNLOAD_MUTEX: Mutex<()> = Mutex::new(());

/// 同一目标目录内覆盖/回滚与默认文件名选择的串行化锁。
///
/// Unix：进程内全局互斥 + 对目标父目录 `flock`，可在同一主机跨进程串行化。
/// 非 Unix：仅进程内全局互斥（没有跨进程文件锁）；同时备份/回滚流程存在跨进程窗口，
/// 不能依赖本锁防止其它进程并发修改同一路径。
struct DownloadLock {
    _process_guard: MutexGuard<'static, ()>,
    #[cfg(unix)]
    _dir_file: File,
}

#[cfg(unix)]
impl Drop for DownloadLock {
    fn drop(&mut self) {
        use std::os::unix::io::AsRawFd;
        unsafe {
            libc::flock(self._dir_file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

fn acquire_download_lock(dir: &Path) -> Result<DownloadLock> {
    let process_guard = DOWNLOAD_MUTEX
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        let dir_file = File::open(dir).map_err(|err| {
            io_with_context(
                format!("failed to open directory {} for locking", dir.display()),
                err,
            )
        })?;
        loop {
            let result = unsafe { libc::flock(dir_file.as_raw_fd(), libc::LOCK_EX) };
            if result == 0 {
                break;
            }
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(io_with_context(
                format!("failed to lock directory {}", dir.display()),
                err,
            ));
        }
        Ok(DownloadLock {
            _process_guard: process_guard,
            _dir_file: dir_file,
        })
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        Ok(DownloadLock {
            _process_guard: process_guard,
        })
    }
}

fn require_current_attachment(
    message: &StoredMessage,
    attachment: &StoredAttachment,
    expected: &MessageIdentity,
) -> Result<StoredAttachment> {
    message
        .attachments
        .iter()
        .find(|candidate| {
            candidate.id == attachment.id && candidate.file_reference == attachment.file_reference
        })
        .cloned()
        .ok_or_else(|| {
            Error::Config(format!(
                "attachment {} is no longer available in message {}; run `eas-cli sync` and retry",
                attachment.id, expected.message_id
            ))
        })
}

/// DB `local_path` 更新失败后的错误构造与清理/还原策略。
///
/// 本次新建的文件仅在内容仍是本次写入时删除；若目标在下载前已存在，仅在当前文件
/// 仍是本次写入内容时恢复备份，否则保留当前文件与备份；备份缺失时绝不先删除当前文件。
fn local_path_update_error(
    attachment_id: i64,
    target: &Path,
    path_string: &str,
    backup: Option<&Path>,
    written_bytes: &[u8],
    reason: &str,
) -> Error {
    if let Some(backup) = backup {
        return match restore_existing_target(target, backup, written_bytes) {
            Ok(()) => Error::Db(format!(
                "failed to record local_path for attachment {attachment_id}: {reason}; \
                 restored previous file at {path_string}"
            )),
            Err(restore_msg) => Error::Db(format!(
                "failed to record local_path for attachment {attachment_id}: {reason}; \
                 failed to restore previous file at {path_string}: {restore_msg}"
            )),
        };
    }
    match remove_written_target_if_unchanged(target, written_bytes) {
        Ok(()) => Error::Db(format!(
            "failed to record local_path for attachment {attachment_id}: {reason}; \
             removed written file {path_string}"
        )),
        Err(RemoveWrittenError::AlreadyMissing) => Error::Db(format!(
            "failed to record local_path for attachment {attachment_id}: {reason}; \
             written file {path_string} was already removed"
        )),
        Err(RemoveWrittenError::Other(message)) => Error::Db(format!(
            "failed to record local_path for attachment {attachment_id}: {reason}; \
             failed to remove written file {path_string}: {message}"
        )),
    }
}

enum RemoveWrittenError {
    AlreadyMissing,
    Other(String),
}

fn remove_written_target_if_unchanged(
    target: &Path,
    written_bytes: &[u8],
) -> std::result::Result<(), RemoveWrittenError> {
    match fs::read(target) {
        Ok(current) if current == written_bytes => match fs::remove_file(target) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                Err(RemoveWrittenError::AlreadyMissing)
            }
            Err(err) => Err(RemoveWrittenError::Other(err.to_string())),
        },
        Ok(_) => Err(RemoveWrittenError::Other(format!(
            "file {} was changed by another writer; kept it",
            target.display()
        ))),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            Err(RemoveWrittenError::AlreadyMissing)
        }
        Err(err) => Err(RemoveWrittenError::Other(format!(
            "failed to verify written file {}: {err}",
            target.display()
        ))),
    }
}

/// 在目标同目录原子创建唯一备份占位并改名已有目标文件，返回备份路径。
///
/// 调用方须持有对应的 [`DownloadLock`]。Unix 下该锁通过父目录 `flock` 跨进程生效；
/// 非 Unix 下只有进程内互斥，备份/写入/回滚期间存在跨进程竞争窗口。
fn back_up_existing_target(target: &Path) -> Result<PathBuf> {
    let meta = fs::symlink_metadata(target).map_err(|err| {
        io_with_context(format!("failed to inspect path {}", target.display()), err)
    })?;
    if meta.file_type().is_dir() {
        return Err(Error::Io(std::io::Error::other(format!(
            "failed to write attachment to {}: target is a directory",
            target.display()
        ))));
    }
    let backup = claim_unique_backup_path(target)?;
    #[cfg(unix)]
    let rename_result = fs::rename(target, &backup);
    #[cfg(not(unix))]
    let rename_result = {
        // 非 Unix：无跨进程目录锁，仅依赖进程内 DownloadLock；此替换步骤存在跨进程窗口。
        let _ = fs::remove_file(&backup);
        fs::rename(target, &backup)
    };
    if let Err(err) = rename_result {
        let _ = fs::remove_file(&backup);
        return Err(io_with_context(
            format!(
                "failed to back up existing file {} before overwriting",
                target.display()
            ),
            err,
        ));
    }
    Ok(backup)
}

/// 用 `create_new` 占位保证备份路径唯一（pid + 时间 + 计数器），避免先检测再 rename 竞争。
fn claim_unique_backup_path(target: &Path) -> Result<PathBuf> {
    let file_name = target
        .file_name()
        .ok_or_else(|| Error::Config(format!("invalid output path: {}", target.display())))?;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    for _ in 0..100 {
        let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let mut backup_name = OsString::from(".");
        backup_name.push(file_name);
        backup_name.push(format!(".bak-{}-{}-{}", std::process::id(), nanos, counter));
        let candidate = target.with_file_name(backup_name);
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => {
                drop(file);
                return Ok(candidate);
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(io_with_context(
                    format!("failed to reserve backup path for {}", target.display()),
                    err,
                ))
            }
        }
    }
    Err(Error::Io(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        format!("failed to allocate a backup path for {}", target.display()),
    )))
}

/// 校验当前目标仍是本次写入的内容后，用备份原子替换恢复旧文件。
///
/// 备份缺失时绝不先删除当前目标；当前内容被其它写入改变时保留当前文件与备份并报错。
/// Unix 下由父目录 `flock` 串行化同机跨进程操作；非 Unix 下只有进程内互斥，
/// 备份与恢复步骤存在跨进程窗口。
fn restore_existing_target(
    target: &Path,
    backup: &Path,
    written_bytes: &[u8],
) -> std::result::Result<(), String> {
    match fs::symlink_metadata(backup) {
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(format!(
                "backup file {} is missing; keeping current file at {} unchanged",
                backup.display(),
                target.display()
            ))
        }
        Err(err) => {
            return Err(format!(
                "failed to inspect backup {}: {err}; keeping current file at {} unchanged",
                backup.display(),
                target.display()
            ))
        }
    }
    match fs::symlink_metadata(target) {
        Ok(meta) => {
            if meta.file_type().is_dir() {
                return Err(format!(
                    "current path {} is a directory; keeping it and backup {}",
                    target.display(),
                    backup.display()
                ));
            }
            match fs::read(target) {
                Ok(current) if current == written_bytes => {}
                Ok(_) => {
                    return Err(format!(
                        "current file {} was changed by another writer; kept it and backup {}",
                        target.display(),
                        backup.display()
                    ))
                }
                Err(err) => {
                    return Err(format!(
                        "failed to verify current file {}: {err}; kept it and backup {}",
                        target.display(),
                        backup.display()
                    ))
                }
            }
            #[cfg(not(unix))]
            {
                // 非 Unix：无跨进程目录锁；删除当前目标与 rename 备份之间仅进程内互斥，
                // 存在跨进程回滚窗口。
                if let Err(err) = fs::remove_file(target) {
                    return Err(format!(
                        "failed to remove written file {}: {err}; previous file remains at {}",
                        target.display(),
                        backup.display()
                    ));
                }
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(format!(
                "failed to inspect current file {}: {err}; backup remains at {}",
                target.display(),
                backup.display()
            ))
        }
    }
    fs::rename(backup, target).map_err(|err| {
        format!(
            "failed to move backup {} back to {}: {err}",
            backup.display(),
            target.display()
        )
    })
}

fn validate_default_target_parent(message: &StoredMessage, attachments_dir: &Path) -> Result<()> {
    validate_existing_real_directory(attachments_dir)?;
    let dir = attachments_dir.join(safe_server_id_dir(&message.server_id));
    validate_existing_real_directory(&dir)?;
    Ok(())
}

fn choose_target_path(
    message: &StoredMessage,
    attachment: &StoredAttachment,
    out_path: Option<&Path>,
    attachments_dir: &Path,
) -> Result<PathBuf> {
    if let Some(path) = out_path {
        validate_output_path(path)?;
        return Ok(path.to_path_buf());
    }

    validate_default_target_parent(message, attachments_dir)?;
    let dir = attachments_dir.join(safe_server_id_dir(&message.server_id));

    let display = attachment.display_name.as_deref().unwrap_or("");
    let base = sanitize_file_name(display);

    let mut blocked: HashSet<PathBuf> = HashSet::new();
    for sibling in &message.attachments {
        if sibling.id == attachment.id {
            continue;
        }
        if let Some(local) = &sibling.local_path {
            blocked.insert(PathBuf::from(local));
        }
    }
    let current = attachment.local_path.as_deref().map(PathBuf::from);
    choose_unique_path(&dir, &base, &blocked, current.as_deref())
}

/// 将显式 `-o` 路径基于当前工作目录展开，便于校验当前目录及其祖先。
fn resolve_explicit_output_path(path: &Path) -> Result<PathBuf> {
    if path.is_absolute() {
        return Ok(path.to_path_buf());
    }
    let cwd = std::env::current_dir().map_err(|err| {
        io_with_context(
            format!(
                "failed to resolve current directory for output path {}",
                path.display()
            ),
            err,
        )
    })?;
    Ok(cwd.join(path))
}

fn validate_output_path(path: &Path) -> Result<()> {
    if path.as_os_str().is_empty() {
        return Err(Error::Config("output path must not be empty".to_string()));
    }
    let Some(text) = path.to_str() else {
        return Err(Error::Config(format!(
            "output path is not valid UTF-8: {}",
            path.display()
        )));
    };
    if path.file_name().is_none() {
        return Err(Error::Config(format!(
            "invalid output path: {}",
            path.display()
        )));
    }
    if text.chars().last().is_some_and(std::path::is_separator) {
        return Err(Error::Config(format!(
            "invalid output path (must not end with a path separator): {}",
            path.display()
        )));
    }
    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(Error::Config(format!(
            "invalid output path (must not contain '..'): {}",
            path.display()
        )));
    }
    Ok(())
}

fn prepare_target_parent(
    target: &Path,
    explicit_output: bool,
    attachments_dir: &Path,
) -> Result<()> {
    if explicit_output {
        if let Some(parent) = target.parent().filter(|p| !p.as_os_str().is_empty()) {
            ensure_real_directory(parent)?;
        }
        return Ok(());
    }
    ensure_real_directory(attachments_dir)?;
    if let Some(parent) = target.parent() {
        ensure_real_directory(parent)?;
    }
    Ok(())
}

fn prepare_default_target_parent(message: &StoredMessage, attachments_dir: &Path) -> Result<()> {
    ensure_real_directory(attachments_dir)?;
    ensure_real_directory(&attachments_dir.join(safe_server_id_dir(&message.server_id)))?;
    Ok(())
}

fn choose_unique_path(
    dir: &Path,
    base_name: &str,
    blocked: &HashSet<PathBuf>,
    current: Option<&Path>,
) -> Result<PathBuf> {
    validate_single_component(base_name)?;
    let (stem, extension) = split_name(base_name);
    // 两平台统一按大小写不敏感判断冲突（Windows 文件系统默认如此）。
    let mut occupied_names: HashSet<String> = HashSet::new();
    for sibling in blocked {
        if sibling.parent() == Some(dir) {
            if let Some(name) = sibling.file_name() {
                occupied_names.insert(name.to_string_lossy().to_lowercase());
            }
        }
    }
    match fs::read_dir(dir) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry.map_err(|err| {
                    io_with_context(format!("failed to list directory {}", dir.display()), err)
                })?;
                occupied_names.insert(entry.file_name().to_string_lossy().to_lowercase());
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(io_with_context(
                format!("failed to list directory {}", dir.display()),
                err,
            ))
        }
    }
    for index in 1..=MAX_DUPLICATE_SUFFIX {
        let candidate_name = if index == 1 {
            base_name.to_string()
        } else {
            format!("{stem}-{index}{extension}")
        };
        validate_single_component(&candidate_name)?;
        let candidate = dir.join(&candidate_name);
        let owned_by_current = current == Some(candidate.as_path());
        let case_insensitive_occupied =
            occupied_names.contains(&candidate_name.to_lowercase()) && !owned_by_current;
        let occupied = blocked.contains(&candidate)
            || case_insensitive_occupied
            || path_entry_exists(&candidate)? && !owned_by_current;
        if !occupied {
            return Ok(candidate);
        }
    }
    Err(Error::Config(format!(
        "too many duplicate attachment names in {}",
        dir.display()
    )))
}

fn split_name(name: &str) -> (&str, &str) {
    match name.rsplit_once('.') {
        Some((stem, _extension)) if !stem.is_empty() => (stem, &name[stem.len()..]),
        _ => (name, ""),
    }
}

fn validate_single_component(name: &str) -> Result<()> {
    let mut components = Path::new(name).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(part)), None) if !part.is_empty() => Ok(()),
        _ => Err(Error::Config(format!(
            "unsafe attachment file name: {name:?}"
        ))),
    }
}

/// Windows 上逐级检查已存在的祖先目录，拒绝路径中途的 junction/reparse point。
#[cfg(windows)]
fn validate_existing_ancestors(path: &Path) -> Result<()> {
    for ancestor in path.ancestors().skip(1) {
        if ancestor.as_os_str().is_empty() {
            continue;
        }
        match fs::symlink_metadata(ancestor) {
            Ok(meta) => check_real_directory_metadata(ancestor, &meta)?,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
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

/// 若路径已存在，要求它是真实目录（`symlink_metadata` 不跟随 symlink）；不存在则允许。
fn validate_existing_real_directory(path: &Path) -> Result<()> {
    validate_existing_ancestors(path)?;
    match fs::symlink_metadata(path) {
        Ok(meta) => check_real_directory_metadata(path, &meta),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(io_with_context(
            format!("failed to inspect directory {}", path.display()),
            err,
        )),
    }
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
    if meta.file_type().is_dir() && !is_reparse_point(meta) {
        Ok(())
    } else {
        Err(Error::Config(format!(
            "refusing to use attachment directory that is not a real directory \
             (symlink, junction, reparse point, or non-directory): {}",
            path.display()
        )))
    }
}

/// 创建（如缺失）并校验目录为真实目录，拒绝 symlink/普通文件。
///
/// 说明：`symlink_metadata` 检查与后续写入之间仍有极小的 TOCTOU 窗口；当前通过
/// 写入前再次校验 + 临时文件 `create_new` + 同目录 `rename`（替换最终目录项而非跟随
/// 最终文件名 symlink）降低风险，更严格的 `openat`/`O_NOFOLLOW` 目录句柄暂未引入。
fn ensure_real_directory(path: &Path) -> Result<()> {
    validate_existing_ancestors(path)?;
    match fs::symlink_metadata(path) {
        Ok(meta) => check_real_directory_metadata(path, &meta),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(path).map_err(|err| {
                io_with_context(
                    format!("failed to create directory {}", path.display()),
                    err,
                )
            })?;
            let meta = fs::symlink_metadata(path).map_err(|err| {
                io_with_context(
                    format!("failed to inspect directory {}", path.display()),
                    err,
                )
            })?;
            check_real_directory_metadata(path, &meta)
        }
        Err(err) => Err(io_with_context(
            format!("failed to inspect directory {}", path.display()),
            err,
        )),
    }
}

/// 路径自身是否存在（不跟随 symlink；断链 symlink 也算已存在）。
fn path_entry_exists(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(io_with_context(
            format!("failed to inspect path {}", path.display()),
            err,
        )),
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let file_name = path
        .file_name()
        .ok_or_else(|| Error::Config(format!("invalid output path: {}", path.display())))?;
    let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut temp_name = OsString::from(".");
    temp_name.push(file_name);
    temp_name.push(format!(".tmp-{}-{}", std::process::id(), counter));
    let temp_path = path.with_file_name(temp_name);
    write_atomic_with_temp(path, bytes, &temp_path)
}

fn write_atomic_with_temp(path: &Path, bytes: &[u8], temp_path: &Path) -> Result<()> {
    if temp_path.parent() != path.parent() {
        return Err(Error::Config(format!(
            "temporary file {} must be in the same directory as {}",
            temp_path.display(),
            path.display()
        )));
    }
    let mut created = false;
    let result = (|| -> std::io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(temp_path)?;
        created = true;
        file.write_all(bytes)?;
        file.flush()?;
        file.sync_all()?;
        drop(file);
        crate::secure_fs::replace_file(temp_path, path)?;
        Ok(())
    })();
    if let Err(err) = result {
        // 只有本次成功创建了临时文件才清理；create_new 因 AlreadyExists 失败时
        // 不得删除预存的临时文件/符号链接。
        if created {
            let _ = fs::remove_file(temp_path);
        }
        return Err(io_with_context(
            format!("failed to write attachment to {}", path.display()),
            err,
        ));
    }
    Ok(())
}

fn io_with_context(context: String, err: std::io::Error) -> Error {
    Error::Io(std::io::Error::new(err.kind(), format!("{context}: {err}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eas::models::Folder;
    use crate::service::read::resolve_message;
    use crate::store::NewAttachment;
    use crate::store::NewMessage;
    use crate::wbxml::{encode, tokens, WbxmlNode};
    use base64::Engine;
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Barrier};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    const PAGE_IO: u8 = tokens::PAGE_ITEM_OPERATIONS;

    struct TempRoot {
        dir: PathBuf,
    }

    impl TempRoot {
        fn new(name: &str) -> Self {
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "eas-cli-service-attachments-test-{}-{}-{}",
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

        fn attachments_dir(&self) -> PathBuf {
            self.dir.join("attachments")
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    enum MockReply {
        Ok(Vec<u8>),
        Err(String),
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
                Some(MockReply::Err(message)) => Err(Error::Network(message)),
                None => Ok(Vec::new()),
            }
        }
    }

    fn attachment_response(data: Option<WbxmlNode>) -> Vec<u8> {
        attachment_response_statuses("1", Some("1"), data)
    }

    fn attachment_response_statuses(
        top_status: &str,
        fetch_status: Option<&str>,
        data: Option<WbxmlNode>,
    ) -> Vec<u8> {
        let mut fetch_children = Vec::new();
        if let Some(status) = fetch_status {
            fetch_children.push(WbxmlNode::text(PAGE_IO, "Status", status));
        }
        let properties = match data {
            Some(data) => WbxmlNode::with_children(PAGE_IO, "Properties", vec![data]),
            None => WbxmlNode::new(PAGE_IO, "Properties"),
        };
        fetch_children.push(properties);
        let fetch = WbxmlNode::with_children(PAGE_IO, "Fetch", fetch_children);
        let root = WbxmlNode::with_children(
            PAGE_IO,
            "ItemOperations",
            vec![
                WbxmlNode::text(PAGE_IO, "Status", top_status),
                WbxmlNode::with_children(PAGE_IO, "Response", vec![fetch]),
            ],
        );
        encode(&root).unwrap()
    }

    fn success_response(content: &[u8]) -> Vec<u8> {
        attachment_response(Some(WbxmlNode::text(
            PAGE_IO,
            "Data",
            base64::engine::general_purpose::STANDARD.encode(content),
        )))
    }

    fn new_attachment(
        display_name: Option<&str>,
        file_reference: &str,
        size: Option<u32>,
    ) -> NewAttachment {
        NewAttachment {
            display_name: display_name.map(str::to_string),
            file_reference: file_reference.to_string(),
            size,
            is_inline: false,
            content_id: None,
        }
    }

    fn setup_with_message(
        name: &str,
        attachments: Vec<NewAttachment>,
        server_id: &str,
    ) -> (TempRoot, Store, i64, i64) {
        let root = TempRoot::new(name);
        let store = Store::open(&root.path().join("eas.db")).unwrap();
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
                &[Folder {
                    server_id: "1".to_string(),
                    parent_id: "0".to_string(),
                    display_name: "收件箱".to_string(),
                    folder_type: 2,
                }],
            )
            .unwrap();
        let message_id = store
            .upsert_message(
                folders[0].id,
                &NewMessage {
                    server_id: server_id.to_string(),
                    subject: Some("Test".to_string()),
                    has_attachments: !attachments.is_empty(),
                    attachments,
                    ..NewMessage::default()
                },
            )
            .unwrap();
        (root, store, folders[0].id, message_id)
    }

    fn stored_attachment(store: &Store, message_id: i64, attachment_id: i64) -> StoredAttachment {
        store
            .get_message(message_id)
            .unwrap()
            .unwrap()
            .attachments
            .into_iter()
            .find(|attachment| attachment.id == attachment_id)
            .unwrap()
    }

    fn identity_for_message(store: &Store, message_id: i64) -> MessageIdentity {
        let message = store.get_message(message_id).unwrap().unwrap();
        let folder = store.folder_by_id(message.folder_id).unwrap().unwrap();
        MessageIdentity::new(folder.account_id, &message)
    }

    fn identity_for_ref(store: &Store, message_ref: &str) -> MessageIdentity {
        let message = resolve_message(store, message_ref).unwrap();
        let folder = store.folder_by_id(message.folder_id).unwrap().unwrap();
        MessageIdentity::new(folder.account_id, &message)
    }

    fn setup_second_inbox(store: &Store) -> (i64, i64) {
        let account_id = store
            .upsert_account(
                "bob@example.com",
                "mail.example.com",
                "eascli-87654321",
                "eascli",
            )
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
        (account_id, folders[0].id)
    }

    fn sensitive_replacement(server_id: &str, file_reference: &str) -> NewMessage {
        NewMessage {
            server_id: server_id.to_string(),
            subject: Some("Sensitive B".to_string()),
            has_attachments: true,
            attachments: vec![new_attachment(Some("same.bin"), file_reference, Some(3))],
            ..NewMessage::default()
        }
    }

    struct MutatingTransport<'a> {
        store: &'a Store,
        reply: Vec<u8>,
        after_post: Box<dyn Fn(&Store)>,
        posts: RefCell<usize>,
    }

    impl CommandTransport for MutatingTransport<'_> {
        fn post(&self, _cmd: &str, _body: &[u8], _idempotent: bool) -> Result<Vec<u8>> {
            *self.posts.borrow_mut() += 1;
            (self.after_post)(self.store);
            Ok(self.reply.clone())
        }
    }

    struct SignalTransport {
        reply: Vec<u8>,
        fetched: Arc<AtomicBool>,
    }

    impl CommandTransport for SignalTransport {
        fn post(&self, _cmd: &str, _body: &[u8], _idempotent: bool) -> Result<Vec<u8>> {
            self.fetched.store(true, Ordering::SeqCst);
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

    fn create_dir_link(link: &Path, target: &Path) {
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).unwrap();
        }
        #[cfg(windows)]
        {
            let status = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .status()
                .expect("spawn mklink");
            assert!(status.success(), "mklink /J failed: {status}");
        }
    }

    #[test]
    fn sanitize_file_name_handles_traversal_controls_and_unicode() {
        assert_eq!(sanitize_file_name("../evil"), "_evil");
        assert_eq!(sanitize_file_name("a/b"), "a_b");
        assert_eq!(sanitize_file_name("a\\b"), "a_b");
        assert_eq!(sanitize_file_name(".."), FALLBACK_FILE_NAME);
        assert_eq!(sanitize_file_name("."), FALLBACK_FILE_NAME);
        assert_eq!(sanitize_file_name(""), FALLBACK_FILE_NAME);
        assert_eq!(sanitize_file_name("   ...   "), FALLBACK_FILE_NAME);
        assert_eq!(sanitize_file_name("  .hidden.  "), "hidden");
        assert_eq!(sanitize_file_name("报告 2026.pdf"), "报告 2026.pdf");
        let cleaned = sanitize_file_name("bad\0name\n\t.txt");
        assert!(!cleaned.chars().any(char::is_control));
        assert!(!cleaned.contains('/'));
        assert!(!cleaned.contains(".."));
        assert!(cleaned.ends_with(".txt"));

        let long = format!("{}.txt", "a".repeat(500));
        let cleaned = sanitize_file_name(&long);
        assert!(cleaned.chars().count() <= MAX_FILE_NAME_CHARS);
        assert!(cleaned.len() <= MAX_FILE_NAME_BYTES);
        assert!(!cleaned.is_empty());
        assert!(cleaned.ends_with(".txt"));
    }

    #[test]
    fn sanitize_file_name_applies_windows_rules_cross_platform() {
        assert_eq!(
            sanitize_file_name("a<b>c:d\"e|f?g*h.txt"),
            "a_b_c_d_e_f_g_h.txt"
        );
        // 末尾点/空格被剥离（Windows 不接受结尾点或空格）。
        assert_eq!(sanitize_file_name("  report.pdf...   "), "report.pdf");
        assert_eq!(sanitize_file_name("name. "), "name");

        // 保留设备名（含大小写与扩展名）前缀 `_`；普通相似名不受影响。
        for reserved in [
            "CON",
            "con",
            "PRN.txt",
            "aux.log",
            "NUL",
            "COM1",
            "com9.bin",
            "LPT1",
            "lpt9.tar.gz",
        ] {
            let cleaned = sanitize_file_name(reserved);
            assert!(cleaned.starts_with('_'), "raw={reserved} cleaned={cleaned}");
        }
        for allowed in ["CONSOLE.txt", "COM10.log", "LPT0", "auxiliary.txt"] {
            assert_eq!(sanitize_file_name(allowed), allowed);
        }
        assert_eq!(sanitize_file_name("CON"), "_CON");

        // server_id 目录名同样规避保留名。
        assert_eq!(safe_server_id_dir("CON"), "_CON");
        assert_eq!(safe_server_id_dir("com1.txt"), "_com1.txt");
    }

    #[test]
    fn choose_unique_path_uses_case_insensitive_collisions() {
        let root = TempRoot::new("ci-collision");
        let dir = root.path();
        let blocked = HashSet::new();
        fs::write(dir.join("A.TXT"), b"first").unwrap();
        let chosen = choose_unique_path(dir, "a.txt", &blocked, None).unwrap();
        assert_eq!(chosen, dir.join("a-2.txt"));
        fs::write(dir.join("A-2.txt"), b"second").unwrap();
        let chosen = choose_unique_path(dir, "a.txt", &blocked, None).unwrap();
        assert_eq!(chosen, dir.join("a-3.txt"));

        // 自己的既有路径按精确路径复用，即使磁盘上大小写不同也不覆盖他人。
        let current = dir.join("a.txt");
        let chosen = choose_unique_path(dir, "a.txt", &blocked, Some(&current)).unwrap();
        assert_eq!(chosen, dir.join("a.txt"));
    }

    #[test]
    fn safe_server_id_dir_keeps_only_safe_single_component() {
        assert_eq!(safe_server_id_dir("1:msg1"), "1_msg1");
        assert_eq!(safe_server_id_dir("abc-123_x.y"), "abc-123_x.y");
        assert_eq!(safe_server_id_dir(".."), FALLBACK_SERVER_DIR);
        assert_eq!(safe_server_id_dir("..."), FALLBACK_SERVER_DIR);
        assert_eq!(safe_server_id_dir(""), FALLBACK_SERVER_DIR);
        assert_eq!(safe_server_id_dir("abc/def"), "abc_def");

        for raw in ["1:abc+def/../x", "1/../../etc", "a+b:c", "."] {
            let dir = safe_server_id_dir(raw);
            assert!(!dir.is_empty(), "raw={raw}");
            assert!(!dir.contains('/'), "raw={raw} dir={dir}");
            assert!(!dir.contains('\\'), "raw={raw} dir={dir}");
            assert!(!dir.contains(".."), "raw={raw} dir={dir}");
            assert!(!dir.starts_with('.'), "raw={raw} dir={dir}");
            assert_eq!(Path::new(&dir).components().count(), 1, "raw={raw}");
        }
        let long = "a".repeat(500);
        assert!(safe_server_id_dir(&long).chars().count() <= MAX_SERVER_DIR_CHARS);
    }

    #[test]
    fn list_attachments_returns_message_and_attachments() {
        let (_root, store, _folder_id, message_id) = setup_with_message(
            "list",
            vec![
                new_attachment(Some("report.pdf"), "1:msg1:1", Some(100)),
                new_attachment(Some("smime.p7s"), "1:msg1:2", Some(2665)),
            ],
            "1:msg1",
        );
        let list = list_attachments(&store, &identity_for_ref(&store, "1:msg1")).unwrap();
        assert_eq!(list.message.id, message_id);
        assert_eq!(list.attachments.len(), 2);
        assert_eq!(
            list.attachments[0].display_name.as_deref(),
            Some("report.pdf")
        );
        assert_eq!(list.attachments[0].file_reference, "1:msg1:1");
        assert_eq!(list.attachments[0].size, Some(100));
        assert!(!list.attachments[0].is_inline);
        assert!(list.attachments[0].local_path.is_none());
        assert_eq!(
            list.attachments[1].display_name.as_deref(),
            Some("smime.p7s")
        );

        let by_local = list_attachments(&store, &identity_for_message(&store, message_id)).unwrap();
        assert_eq!(by_local.message.id, message_id);
        let by_prefix = list_attachments(&store, &identity_for_ref(&store, "1:msg1")).unwrap();
        assert_eq!(by_prefix.attachments.len(), 2);
        assert!(list_attachments(
            &store,
            &MessageIdentity {
                account_id: 1,
                folder_id: 1,
                message_id: 999_999,
                server_id: "missing".to_string()
            }
        )
        .is_err());
    }

    #[test]
    fn download_default_path_writes_content_and_updates_local_path() {
        let content = b"hello synthetic attachment\n";
        let (root, store, _folder_id, message_id) = setup_with_message(
            "download-default",
            vec![
                new_attachment(Some("报告.pdf"), "1:msg1:1", Some(content.len() as u32)),
                new_attachment(Some("smime.p7s"), "1:msg1:2", Some(content.len() as u32)),
            ],
            "1:msg1",
        );
        let transport = MockTransport::new(vec![
            MockReply::Ok(success_response(content)),
            MockReply::Ok(success_response(content)),
        ]);
        let attachments_dir = root.attachments_dir();
        let first = stored_attachment(&store, message_id, 1);
        let outcome = download_attachment(
            &transport,
            &store,
            &identity_for_ref(&store, "1:msg1"),
            &first.id.to_string(),
            None,
            &attachments_dir,
        )
        .unwrap();

        let expected_path = attachments_dir.join("1_msg1").join("报告.pdf");
        assert_eq!(PathBuf::from(&outcome.path), expected_path);
        assert_eq!(outcome.bytes, content.len());
        assert!(!outcome.size_mismatch);
        assert!(outcome.warning.is_none());
        assert_eq!(
            outcome.attachment.local_path.as_deref(),
            Some(outcome.path.as_str())
        );
        assert_eq!(fs::read(&expected_path).unwrap(), content);
        assert_eq!(
            stored_attachment(&store, message_id, first.id)
                .local_path
                .as_deref(),
            Some(outcome.path.as_str())
        );

        // 请求走 ItemOperations Fetch 且幂等。
        let requests = transport.requests();
        assert_eq!(requests[0].0, "ItemOperations");
        assert!(requests[0].2);
        assert_eq!(
            requests[0].1,
            item_ops::build_fetch_attachment_request("1:msg1:1").unwrap()
        );

        // 第二个附件用 FileReference 唯一前缀匹配。
        let outcome2 = download_attachment(
            &transport,
            &store,
            &identity_for_ref(&store, "1:msg1"),
            "1:msg1:2",
            None,
            &attachments_dir,
        )
        .unwrap();
        let expected_path2 = attachments_dir.join("1_msg1").join("smime.p7s");
        assert_eq!(PathBuf::from(&outcome2.path), expected_path2);
        assert_eq!(fs::read(&expected_path2).unwrap(), content);
        assert_eq!(
            stored_attachment(&store, message_id, outcome2.attachment.id)
                .local_path
                .as_deref(),
            Some(outcome2.path.as_str())
        );
    }

    #[test]
    fn download_with_output_path_creates_parent_and_writes_there() {
        let content = b"explicit output";
        let (root, store, _folder_id, message_id) = setup_with_message(
            "download-out",
            vec![new_attachment(Some("a.txt"), "1:msg1:1", None)],
            "1:msg1",
        );
        let transport = MockTransport::new(vec![MockReply::Ok(success_response(content))]);
        let out_path = root.path().join("nested").join("dir").join("custom.bin");
        assert!(!out_path.parent().unwrap().exists());

        let outcome = download_attachment(
            &transport,
            &store,
            &identity_for_ref(&store, "1:msg1"),
            &stored_attachment(&store, message_id, 1).id.to_string(),
            Some(&out_path),
            &root.attachments_dir(),
        )
        .unwrap();
        assert_eq!(PathBuf::from(&outcome.path), out_path);
        assert_eq!(outcome.bytes, content.len());
        assert_eq!(fs::read(&out_path).unwrap(), content);
        assert!(!root.attachments_dir().exists());
        assert_eq!(
            stored_attachment(&store, message_id, 1)
                .local_path
                .as_deref(),
            Some(outcome.path.as_str())
        );
    }

    #[test]
    fn download_duplicate_display_names_get_suffixes() {
        let (root, store, _folder_id, message_id) = setup_with_message(
            "download-dup",
            vec![
                new_attachment(Some("a.txt"), "1:msg1:1", Some(3)),
                new_attachment(Some("a.txt"), "1:msg1:2", Some(3)),
            ],
            "1:msg1",
        );
        let transport = MockTransport::new(vec![
            MockReply::Ok(success_response(b"one")),
            MockReply::Ok(success_response(b"two")),
        ]);
        let attachments_dir = root.attachments_dir();
        let first = download_attachment(
            &transport,
            &store,
            &identity_for_ref(&store, "1:msg1"),
            "1:msg1:1",
            None,
            &attachments_dir,
        )
        .unwrap();
        let second = download_attachment(
            &transport,
            &store,
            &identity_for_ref(&store, "1:msg1"),
            "1:msg1:2",
            None,
            &attachments_dir,
        )
        .unwrap();
        let dir = attachments_dir.join("1_msg1");
        assert_eq!(PathBuf::from(&first.path), dir.join("a.txt"));
        assert_eq!(PathBuf::from(&second.path), dir.join("a-2.txt"));
        assert_eq!(fs::read(dir.join("a.txt")).unwrap(), b"one");
        assert_eq!(fs::read(dir.join("a-2.txt")).unwrap(), b"two");
        assert_ne!(first.attachment.id, second.attachment.id);
        assert_eq!(
            stored_attachment(&store, message_id, first.attachment.id)
                .local_path
                .as_deref(),
            Some(first.path.as_str())
        );
        assert_eq!(
            stored_attachment(&store, message_id, second.attachment.id)
                .local_path
                .as_deref(),
            Some(second.path.as_str())
        );
    }

    #[test]
    fn download_does_not_overwrite_unowned_file_and_reuses_own_path() {
        let (root, store, _folder_id, message_id) = setup_with_message(
            "download-occupied",
            vec![new_attachment(Some("a.txt"), "1:msg1:1", Some(3))],
            "1:msg1",
        );
        let dir = root.attachments_dir().join("1_msg1");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("a.txt"), b"keep").unwrap();

        let transport = MockTransport::new(vec![
            MockReply::Ok(success_response(b"new")),
            MockReply::Ok(success_response(b"new")),
        ]);
        let attachments_dir = root.attachments_dir();
        let first = download_attachment(
            &transport,
            &store,
            &identity_for_ref(&store, "1:msg1"),
            "1:msg1:1",
            None,
            &attachments_dir,
        )
        .unwrap();
        assert_eq!(PathBuf::from(&first.path), dir.join("a-2.txt"));
        assert_eq!(fs::read(dir.join("a.txt")).unwrap(), b"keep");
        assert_eq!(fs::read(dir.join("a-2.txt")).unwrap(), b"new");

        // 同一附件重下复用自己的 local_path（覆盖自己的文件）。
        let again = download_attachment(
            &transport,
            &store,
            &identity_for_ref(&store, "1:msg1"),
            &stored_attachment(&store, message_id, first.attachment.id)
                .id
                .to_string(),
            None,
            &attachments_dir,
        )
        .unwrap();
        assert_eq!(again.path, first.path);
        assert_eq!(fs::read(dir.join("a-2.txt")).unwrap(), b"new");
        assert_eq!(fs::read(dir.join("a.txt")).unwrap(), b"keep");
        let leftovers: Vec<String> = dir_entries(&dir)
            .into_iter()
            .filter(|name| name.contains(".tmp-") || name.contains(".bak-"))
            .collect();
        assert!(leftovers.is_empty(), "leftovers={leftovers:?}");
    }

    #[test]
    fn download_sanitizes_malicious_display_names_and_stays_inside_dir() {
        let content = b"safe";
        let (root, store, _folder_id, _message_id) = setup_with_message(
            "download-sanitize",
            vec![
                new_attachment(Some("../evil"), "1:msg1:1", None),
                new_attachment(Some(".."), "1:msg1:2", None),
            ],
            "1:msg1",
        );
        let transport = MockTransport::new(vec![
            MockReply::Ok(success_response(content)),
            MockReply::Ok(success_response(content)),
        ]);
        let attachments_dir = root.attachments_dir();
        let first = download_attachment(
            &transport,
            &store,
            &identity_for_ref(&store, "1:msg1"),
            "1:msg1:1",
            None,
            &attachments_dir,
        )
        .unwrap();
        let first_path = PathBuf::from(&first.path);
        let expected_dir = attachments_dir.join("1_msg1");
        assert_eq!(first_path, expected_dir.join("_evil"));
        assert_eq!(first_path.parent(), Some(expected_dir.as_path()));
        assert!(first_path.starts_with(&attachments_dir));
        assert_eq!(fs::read(&first_path).unwrap(), content);
        assert!(!root.path().join("evil").exists());
        assert!(!attachments_dir.join("evil").exists());

        let second = download_attachment(
            &transport,
            &store,
            &identity_for_ref(&store, "1:msg1"),
            "1:msg1:2",
            None,
            &attachments_dir,
        )
        .unwrap();
        assert_eq!(
            PathBuf::from(&second.path),
            expected_dir.join(FALLBACK_FILE_NAME)
        );
        assert_eq!(fs::read(&second.path).unwrap(), content);
    }

    #[test]
    fn download_sanitizes_malicious_server_id_into_single_dir() {
        let server_id = "../../etc/../1:abc+def";
        let content = b"x";
        let (root, store, _folder_id, _message_id) = setup_with_message(
            "download-server-id",
            vec![new_attachment(Some("f.txt"), "ref:1", Some(1))],
            server_id,
        );
        let transport = MockTransport::new(vec![MockReply::Ok(success_response(content))]);
        let attachments_dir = root.attachments_dir();
        let outcome = download_attachment(
            &transport,
            &store,
            &identity_for_ref(&store, server_id),
            "ref:1",
            None,
            &attachments_dir,
        )
        .unwrap();
        let path = PathBuf::from(&outcome.path);
        let relative = path.strip_prefix(&attachments_dir).unwrap();
        let components: Vec<_> = relative.components().collect();
        assert_eq!(components.len(), 2);
        assert_eq!(
            components[0],
            Component::Normal(std::ffi::OsStr::new(&safe_server_id_dir(server_id)))
        );
        assert_eq!(
            components[1],
            Component::Normal(std::ffi::OsStr::new("f.txt"))
        );
        assert!(components.iter().all(|c| !matches!(
            c,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )));
        assert_eq!(fs::read(&path).unwrap(), content);
    }

    #[test]
    fn download_fetch_errors_do_not_write_file_or_update_db() {
        let (root, store, _folder_id, message_id) = setup_with_message(
            "download-errors",
            vec![new_attachment(Some("x.txt"), "1:msg1:1", Some(3))],
            "1:msg1",
        );
        let replies = vec![
            MockReply::Ok(
                include_bytes!("../../tests/fixtures/fetch_attachment_status_error.wbxml").to_vec(),
            ),
            MockReply::Ok(
                include_bytes!("../../tests/fixtures/fetch_attachment_fetch_status_error.wbxml")
                    .to_vec(),
            ),
            MockReply::Ok(
                include_bytes!("../../tests/fixtures/fetch_attachment_invalid_base64.wbxml")
                    .to_vec(),
            ),
            MockReply::Err("connection refused".to_string()),
        ];
        let transport = MockTransport::new(replies);
        let attachments_dir = root.attachments_dir();
        let target = attachments_dir.join("1_msg1").join("x.txt");

        for _ in 0..4 {
            let err = download_attachment(
                &transport,
                &store,
                &identity_for_ref(&store, "1:msg1"),
                "1:msg1:1",
                None,
                &attachments_dir,
            )
            .unwrap_err();
            assert!(matches!(err, Error::Protocol(_) | Error::Network(_)));
            assert!(!target.exists());
            assert!(stored_attachment(&store, message_id, 1)
                .local_path
                .is_none());
        }
        // 目录都不应被创建。
        assert!(!attachments_dir.exists());
    }

    #[test]
    fn download_reports_size_mismatch_as_warning_not_failure() {
        let content = b"hi";
        let (root, store, _folder_id, message_id) = setup_with_message(
            "download-mismatch",
            vec![new_attachment(Some("small.bin"), "1:msg1:1", Some(999))],
            "1:msg1",
        );
        let transport = MockTransport::new(vec![MockReply::Ok(success_response(content))]);
        let attachments_dir = root.attachments_dir();
        let outcome = download_attachment(
            &transport,
            &store,
            &identity_for_ref(&store, "1:msg1"),
            "1:msg1:1",
            None,
            &attachments_dir,
        )
        .unwrap();
        assert!(outcome.size_mismatch);
        assert_eq!(outcome.bytes, content.len());
        let warning = outcome.warning.as_deref().expect("warning");
        assert!(warning.contains("999"), "warning={warning}");
        assert!(warning.contains('2'), "warning={warning}");
        assert_eq!(fs::read(&outcome.path).unwrap(), content);
        assert_eq!(
            stored_attachment(&store, message_id, 1)
                .local_path
                .as_deref(),
            Some(outcome.path.as_str())
        );
    }

    #[test]
    fn download_accepts_empty_attachment_data() {
        let (root, store, _folder_id, _message_id) = setup_with_message(
            "download-empty",
            vec![new_attachment(Some("empty.bin"), "1:msg1:1", Some(0))],
            "1:msg1",
        );
        let transport = MockTransport::new(vec![MockReply::Ok(attachment_response(Some(
            WbxmlNode::text(PAGE_IO, "Data", ""),
        )))]);
        let attachments_dir = root.attachments_dir();
        let outcome = download_attachment(
            &transport,
            &store,
            &identity_for_ref(&store, "1:msg1"),
            "1:msg1:1",
            None,
            &attachments_dir,
        )
        .unwrap();
        assert_eq!(outcome.bytes, 0);
        assert!(!outcome.size_mismatch);
        assert!(outcome.warning.is_none());
        assert_eq!(fs::read(&outcome.path).unwrap(), Vec::<u8>::new());
    }

    #[test]
    fn resolve_attachment_errors_are_readable() {
        let (_root, store, _folder_id, _message_id) = setup_with_message(
            "resolve-errors",
            vec![
                new_attachment(Some("a.txt"), "1:msg1:1", None),
                new_attachment(Some("b.txt"), "1:msg1:2", None),
            ],
            "1:msg1",
        );
        let message = list_attachments(&store, &identity_for_ref(&store, "1:msg1"))
            .unwrap()
            .message;
        let err = resolve_attachment(&message, "1:msg1:").unwrap_err();
        assert!(err.to_string().contains("ambiguous"));
        let err = resolve_attachment(&message, "nope").unwrap_err();
        assert!(err.to_string().contains("not found"));
        assert!(
            err.to_string()
                .contains(&format!("eas-cli attachments --id {}", message.id)),
            "{err}"
        );
        let err = resolve_attachment(&message, "   ").unwrap_err();
        assert!(err.to_string().contains("must not be empty"));
        // 本地 id 不存在时回落到 file_reference 前缀。
        let by_id = resolve_attachment(&message, &message.attachments[0].id.to_string()).unwrap();
        assert_eq!(by_id.file_reference, "1:msg1:1");

        let (_root2, store2, _folder2, _message2) =
            setup_with_message("resolve-none", vec![], "1:noatt");
        let no_att = list_attachments(&store2, &identity_for_ref(&store2, "1:noatt"))
            .unwrap()
            .message;
        let err = resolve_attachment(&no_att, "1").unwrap_err();
        assert!(err.to_string().contains("no attachments"));
    }

    fn install_trigger(root: &TempRoot, sql: &str) {
        let conn = rusqlite::Connection::open(root.path().join("eas.db")).unwrap();
        conn.execute_batch(sql).unwrap();
    }

    fn dir_entries(dir: &Path) -> Vec<String> {
        match fs::read_dir(dir) {
            Ok(entries) => entries
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect(),
            Err(_) => Vec::new(),
        }
    }

    #[test]
    fn download_db_update_failure_removes_new_file_and_reports_error() {
        let content = b"new";
        let (root, store, _folder_id, message_id) = setup_with_message(
            "db-fail",
            vec![new_attachment(Some("report.txt"), "1:msg1:1", Some(3))],
            "1:msg1",
        );
        install_trigger(
            &root,
            "CREATE TRIGGER fail_attachment_update BEFORE UPDATE ON attachment \
             BEGIN SELECT RAISE(ABORT, 'forced-failure'); END;",
        );
        let transport = MockTransport::new(vec![MockReply::Ok(success_response(content))]);
        let attachments_dir = root.attachments_dir();
        let target = attachments_dir.join("1_msg1").join("report.txt");

        let err = download_attachment(
            &transport,
            &store,
            &identity_for_ref(&store, "1:msg1"),
            "1:msg1:1",
            None,
            &attachments_dir,
        )
        .unwrap_err();
        assert!(matches!(err, Error::Db(_)));
        let message = err.to_string();
        assert!(message.contains("failed to record local_path"));
        assert!(message.contains("forced-failure"), "message={message}");
        assert!(
            message.contains("removed written file"),
            "message={message}"
        );
        assert!(!target.exists());
        assert!(dir_entries(&attachments_dir.join("1_msg1")).is_empty());
        assert!(stored_attachment(&store, message_id, 1)
            .local_path
            .is_none());
    }

    #[test]
    fn download_db_update_missing_row_is_failure_and_removes_new_file() {
        let content = b"new";
        let (root, store, _folder_id, message_id) = setup_with_message(
            "db-skip",
            vec![new_attachment(Some("report.txt"), "1:msg1:1", Some(3))],
            "1:msg1",
        );
        install_trigger(
            &root,
            "CREATE TRIGGER skip_attachment_update BEFORE UPDATE ON attachment \
             BEGIN SELECT RAISE(IGNORE); END;",
        );
        let transport = MockTransport::new(vec![MockReply::Ok(success_response(content))]);
        let attachments_dir = root.attachments_dir();
        let target = attachments_dir.join("1_msg1").join("report.txt");

        let err = download_attachment(
            &transport,
            &store,
            &identity_for_ref(&store, "1:msg1"),
            "1:msg1:1",
            None,
            &attachments_dir,
        )
        .unwrap_err();
        assert!(matches!(err, Error::Db(_)));
        let message = err.to_string();
        assert!(
            message.contains("attachment row not found"),
            "message={message}"
        );
        assert!(
            message.contains("removed written file"),
            "message={message}"
        );
        assert!(!target.exists());
        assert!(dir_entries(&attachments_dir.join("1_msg1")).is_empty());
        assert!(stored_attachment(&store, message_id, 1)
            .local_path
            .is_none());
    }

    #[test]
    fn download_db_update_failure_restores_preexisting_output_and_removes_backup() {
        let (root, store, _folder_id, message_id) = setup_with_message(
            "db-fail-existing",
            vec![new_attachment(Some("a.txt"), "1:msg1:1", Some(3))],
            "1:msg1",
        );
        install_trigger(
            &root,
            "CREATE TRIGGER fail_attachment_update BEFORE UPDATE ON attachment \
             BEGIN SELECT RAISE(ABORT, 'forced-failure'); END;",
        );
        let out = root.path().join("existing.bin");
        fs::write(&out, b"old").unwrap();
        let transport = MockTransport::new(vec![MockReply::Ok(success_response(b"new"))]);

        let err = download_attachment(
            &transport,
            &store,
            &identity_for_ref(&store, "1:msg1"),
            "1:msg1:1",
            Some(&out),
            &root.attachments_dir(),
        )
        .unwrap_err();
        assert!(matches!(err, Error::Db(_)));
        let message = err.to_string();
        assert!(
            message.contains("restored previous file at"),
            "message={message}"
        );
        assert!(message.contains("existing.bin"), "message={message}");
        assert!(message.contains("forced-failure"), "message={message}");
        assert_eq!(fs::read(&out).unwrap(), b"old");
        assert!(stored_attachment(&store, message_id, 1)
            .local_path
            .is_none());
        let leftovers: Vec<String> = dir_entries(root.path())
            .into_iter()
            .filter(|name| name.contains(".tmp-") || name.contains(".bak-"))
            .collect();
        assert!(leftovers.is_empty(), "leftovers={leftovers:?}");
    }

    #[test]
    fn download_db_update_missing_row_restores_preexisting_output() {
        let (root, store, _folder_id, message_id) = setup_with_message(
            "db-skip-existing",
            vec![new_attachment(Some("a.txt"), "1:msg1:1", Some(3))],
            "1:msg1",
        );
        install_trigger(
            &root,
            "CREATE TRIGGER skip_attachment_update BEFORE UPDATE ON attachment \
             BEGIN SELECT RAISE(IGNORE); END;",
        );
        let out = root.path().join("existing.bin");
        fs::write(&out, b"old").unwrap();
        let transport = MockTransport::new(vec![MockReply::Ok(success_response(b"new"))]);

        let err = download_attachment(
            &transport,
            &store,
            &identity_for_ref(&store, "1:msg1"),
            "1:msg1:1",
            Some(&out),
            &root.attachments_dir(),
        )
        .unwrap_err();
        assert!(matches!(err, Error::Db(_)));
        let message = err.to_string();
        assert!(
            message.contains("attachment row not found"),
            "message={message}"
        );
        assert!(
            message.contains("restored previous file at"),
            "message={message}"
        );
        assert_eq!(fs::read(&out).unwrap(), b"old");
        assert!(stored_attachment(&store, message_id, 1)
            .local_path
            .is_none());
        let leftovers: Vec<String> = dir_entries(root.path())
            .into_iter()
            .filter(|name| name.contains(".tmp-") || name.contains(".bak-"))
            .collect();
        assert!(leftovers.is_empty(), "leftovers={leftovers:?}");
    }

    #[test]
    fn download_rejects_symlinked_attachments_dir() {
        let (root, store, _folder_id, message_id) = setup_with_message(
            "symlink-attachments-dir",
            vec![new_attachment(Some("a.txt"), "1:msg1:1", Some(3))],
            "1:msg1",
        );
        let outside = root.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        create_dir_link(&root.attachments_dir(), &outside);
        let transport = MockTransport::new(vec![]);

        let err = download_attachment(
            &transport,
            &store,
            &identity_for_ref(&store, "1:msg1"),
            "1:msg1:1",
            None,
            &root.attachments_dir(),
        )
        .unwrap_err();
        assert!(matches!(err, Error::Config(_)));
        assert!(
            err.to_string().contains("not a real directory"),
            "err={err}"
        );
        assert!(transport.requests().is_empty());
        assert!(dir_entries(&outside).is_empty());
        assert!(stored_attachment(&store, message_id, 1)
            .local_path
            .is_none());
    }

    #[test]
    fn download_rejects_symlinked_server_id_subdir() {
        let (root, store, _folder_id, message_id) = setup_with_message(
            "symlink-server-dir",
            vec![new_attachment(Some("a.txt"), "1:msg1:1", Some(3))],
            "1:msg1",
        );
        let attachments_dir = root.attachments_dir();
        fs::create_dir_all(&attachments_dir).unwrap();
        let outside = root.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        create_dir_link(&attachments_dir.join("1_msg1"), &outside);
        let transport = MockTransport::new(vec![]);

        let err = download_attachment(
            &transport,
            &store,
            &identity_for_ref(&store, "1:msg1"),
            "1:msg1:1",
            None,
            &attachments_dir,
        )
        .unwrap_err();
        assert!(matches!(err, Error::Config(_)));
        assert!(
            err.to_string().contains("not a real directory"),
            "err={err}"
        );
        assert!(transport.requests().is_empty());
        assert!(dir_entries(&outside).is_empty());
        assert!(stored_attachment(&store, message_id, 1)
            .local_path
            .is_none());
    }

    #[cfg(windows)]
    #[test]
    fn download_rejects_directory_under_ancestor_junction() {
        let (root, store, _folder_id, message_id) = setup_with_message(
            "ancestor-junction",
            vec![new_attachment(Some("a.txt"), "1:msg1:1", Some(3))],
            "1:msg1",
        );
        let outside = root.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        let linked = root.path().join("linked");
        create_dir_link(&linked, &outside);
        let attachments_dir = linked.join("attachments");
        let transport = MockTransport::new(vec![]);

        let err = download_attachment(
            &transport,
            &store,
            &identity_for_ref(&store, "1:msg1"),
            "1:msg1:1",
            None,
            &attachments_dir,
        )
        .unwrap_err();
        assert!(matches!(err, Error::Config(_)), "err={err}");
        assert!(
            err.to_string().contains("not a real directory"),
            "err={err}"
        );
        assert!(transport.requests().is_empty());
        assert!(!outside.join("attachments").exists());
        assert!(stored_attachment(&store, message_id, 1)
            .local_path
            .is_none());
    }

    #[cfg(windows)]
    #[test]
    fn download_explicit_output_rejects_ancestor_junction() {
        let (root, store, _folder_id, message_id) = setup_with_message(
            "explicit-output-junction",
            vec![new_attachment(Some("a.txt"), "1:msg1:1", Some(3))],
            "1:msg1",
        );
        let outside = root.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        let linked = root.path().join("linked");
        create_dir_link(&linked, &outside);
        let out_path = linked.join("nested").join("out.bin");
        let transport = MockTransport::new(vec![]);

        let err = download_attachment(
            &transport,
            &store,
            &identity_for_ref(&store, "1:msg1"),
            "1:msg1:1",
            Some(&out_path),
            &root.attachments_dir(),
        )
        .unwrap_err();
        assert!(matches!(err, Error::Config(_)), "err={err}");
        assert!(
            err.to_string().contains("not a real directory"),
            "err={err}"
        );
        assert!(transport.requests().is_empty());
        assert!(!outside.join("nested").exists());
        assert!(stored_attachment(&store, message_id, 1)
            .local_path
            .is_none());
    }

    #[cfg(windows)]
    struct CwdGuard(PathBuf);

    #[cfg(windows)]
    impl Drop for CwdGuard {
        fn drop(&mut self) {
            let _ = std::env::set_current_dir(&self.0);
        }
    }

    #[cfg(windows)]
    #[test]
    fn download_relative_explicit_output_rejects_junction_cwd_and_ancestors() {
        static CWD_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _lock = CWD_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        let (root, store, _folder_id, message_id) = setup_with_message(
            "relative-explicit-output-junction",
            vec![new_attachment(Some("a.txt"), "1:msg1:1", Some(3))],
            "1:msg1",
        );
        let outside = root.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        let linked = root.path().join("linked");
        create_dir_link(&linked, &outside);
        let original_cwd = std::env::current_dir().unwrap();
        let _cwd_guard = CwdGuard(original_cwd);
        std::env::set_current_dir(&linked).unwrap();
        let transport = MockTransport::new(vec![]);

        for relative in [
            PathBuf::from("out.bin"),
            PathBuf::from("nested").join("out.bin"),
        ] {
            let err = download_attachment(
                &transport,
                &store,
                &identity_for_ref(&store, "1:msg1"),
                "1:msg1:1",
                Some(&relative),
                &root.attachments_dir(),
            )
            .unwrap_err();
            assert!(
                matches!(err, Error::Config(_)),
                "relative={relative:?} err={err}"
            );
            assert!(
                err.to_string().contains("not a real directory"),
                "relative={relative:?} err={err}"
            );
            assert!(transport.requests().is_empty());
            assert!(!outside.join("out.bin").exists());
            assert!(!outside.join("nested").exists());
            assert!(stored_attachment(&store, message_id, 1)
                .local_path
                .is_none());
        }
    }

    #[test]
    fn invalid_output_paths_are_rejected_before_fetch() {
        let (root, store, _folder_id, message_id) = setup_with_message(
            "invalid-out",
            vec![new_attachment(Some("a.txt"), "1:msg1:1", Some(3))],
            "1:msg1",
        );
        let transport = MockTransport::new(vec![]);
        #[cfg(unix)]
        let non_utf8 = {
            use std::os::unix::ffi::OsStringExt;
            PathBuf::from(std::ffi::OsString::from_vec(vec![b'x', 0xff]))
        };
        #[cfg(windows)]
        let non_utf8 = {
            use std::os::windows::ffi::OsStringExt;
            PathBuf::from(std::ffi::OsString::from_wide(&[0x78, 0xD800]))
        };
        let cases = [
            PathBuf::from(""),
            PathBuf::from("/"),
            PathBuf::from("../x.bin"),
            PathBuf::from("a/../b.bin"),
            PathBuf::from("dir/"),
            non_utf8,
        ];
        for case in cases {
            let err = download_attachment(
                &transport,
                &store,
                &identity_for_ref(&store, "1:msg1"),
                "1:msg1:1",
                Some(&case),
                &root.attachments_dir(),
            )
            .unwrap_err();
            assert!(matches!(err, Error::Config(_)), "case={case:?} err={err}");
        }
        assert!(transport.requests().is_empty());
        assert!(!root.attachments_dir().exists());
        assert!(stored_attachment(&store, message_id, 1)
            .local_path
            .is_none());
    }

    #[test]
    fn download_empty_data_without_metadata_size_warns() {
        let (root, store, _folder_id, message_id) = setup_with_message(
            "empty-unknown-size",
            vec![new_attachment(Some("unknown.bin"), "1:msg1:1", None)],
            "1:msg1",
        );
        let transport = MockTransport::new(vec![MockReply::Ok(attachment_response(Some(
            WbxmlNode::text(PAGE_IO, "Data", ""),
        )))]);
        let attachments_dir = root.attachments_dir();
        let outcome = download_attachment(
            &transport,
            &store,
            &identity_for_ref(&store, "1:msg1"),
            "1:msg1:1",
            None,
            &attachments_dir,
        )
        .unwrap();
        assert_eq!(outcome.bytes, 0);
        assert!(!outcome.size_mismatch);
        let warning = outcome.warning.as_deref().expect("warning");
        assert!(warning.contains("empty"), "warning={warning}");
        assert!(warning.contains("no size"), "warning={warning}");
        assert_eq!(fs::read(&outcome.path).unwrap(), Vec::<u8>::new());
        assert_eq!(
            stored_attachment(&store, message_id, 1)
                .local_path
                .as_deref(),
            Some(outcome.path.as_str())
        );
    }

    #[test]
    fn download_missing_or_blank_display_name_uses_fallback_with_suffix() {
        let (root, store, _folder_id, message_id) = setup_with_message(
            "fallback-name",
            vec![
                new_attachment(None, "1:msg1:1", Some(1)),
                new_attachment(Some("   "), "1:msg1:2", Some(1)),
            ],
            "1:msg1",
        );
        let transport = MockTransport::new(vec![
            MockReply::Ok(success_response(b"a")),
            MockReply::Ok(success_response(b"b")),
        ]);
        let attachments_dir = root.attachments_dir();
        let dir = attachments_dir.join("1_msg1");
        let first = download_attachment(
            &transport,
            &store,
            &identity_for_ref(&store, "1:msg1"),
            "1:msg1:1",
            None,
            &attachments_dir,
        )
        .unwrap();
        let second = download_attachment(
            &transport,
            &store,
            &identity_for_ref(&store, "1:msg1"),
            "1:msg1:2",
            None,
            &attachments_dir,
        )
        .unwrap();
        assert_eq!(PathBuf::from(&first.path), dir.join(FALLBACK_FILE_NAME));
        assert_eq!(
            PathBuf::from(&second.path),
            dir.join(format!("{FALLBACK_FILE_NAME}-2"))
        );
        assert_eq!(fs::read(dir.join(FALLBACK_FILE_NAME)).unwrap(), b"a");
        assert_eq!(
            fs::read(dir.join(format!("{FALLBACK_FILE_NAME}-2"))).unwrap(),
            b"b"
        );
        assert_eq!(
            stored_attachment(&store, message_id, first.attachment.id)
                .local_path
                .as_deref(),
            Some(first.path.as_str())
        );
        assert_eq!(
            stored_attachment(&store, message_id, second.attachment.id)
                .local_path
                .as_deref(),
            Some(second.path.as_str())
        );
    }

    #[test]
    fn write_atomic_keeps_preexisting_temp_and_cleans_own_temp_on_failure() {
        let root = TempRoot::new("write-atomic");
        let dir = root.path();
        let target = dir.join("target.bin");

        // create_new 因预存临时文件失败时不得删除该文件。
        let temp = dir.join(".target.bin.tmp-fixed");
        fs::write(&temp, b"sentinel").unwrap();
        let err = write_atomic_with_temp(&target, b"data", &temp).unwrap_err();
        assert!(matches!(err, Error::Io(_)));
        assert_eq!(fs::read(&temp).unwrap(), b"sentinel");
        assert!(!target.exists());
        fs::remove_file(&temp).unwrap();

        // 预存临时路径是 symlink 时同样不能删除链接或其目标。
        #[cfg(unix)]
        {
            let outside = dir.join("sentinel.txt");
            fs::write(&outside, b"outside").unwrap();
            let temp_link = dir.join(".target.bin.tmp-link");
            std::os::unix::fs::symlink(&outside, &temp_link).unwrap();
            let err = write_atomic_with_temp(&target, b"data", &temp_link).unwrap_err();
            assert!(matches!(err, Error::Io(_)));
            assert!(fs::symlink_metadata(&temp_link)
                .unwrap()
                .file_type()
                .is_symlink());
            assert_eq!(fs::read(&outside).unwrap(), b"outside");
            assert!(!target.exists());
            fs::remove_file(&temp_link).unwrap();
        }

        // 成功创建临时文件后 rename 失败（目标是目录）→ 清理本次创建的临时文件。
        let target_dir = dir.join("as-dir");
        fs::create_dir_all(&target_dir).unwrap();
        let err = write_atomic(&target_dir, b"data").unwrap_err();
        assert!(matches!(err, Error::Io(_)));
        assert!(target_dir.is_dir());
        let leftovers: Vec<String> = dir_entries(dir)
            .into_iter()
            .filter(|name| name.contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "leftovers={leftovers:?}");
    }

    #[test]
    fn stale_identity_after_cross_account_reuse_fails_without_fetch_or_write() {
        let (root, store, folder_id, id_a) = setup_with_message(
            "stale-cross-account",
            vec![new_attachment(Some("same.bin"), "1:abc:1", Some(3))],
            "1:abc",
        );
        let expected_a = identity_for_message(&store, id_a);
        let att_a_id = stored_attachment(&store, id_a, 1).id;

        store
            .apply_sync_page(
                folder_id,
                None,
                &[],
                &[],
                &["1:abc".to_string()],
                "2026-12-20T10:01:00.000Z",
            )
            .unwrap();
        let (_account2, folder2) = setup_second_inbox(&store);
        let id_b = store
            .upsert_message(folder2, &sensitive_replacement("1:abc", "1:abc:1"))
            .unwrap();
        assert_eq!(id_b, id_a, "SQLite should reuse the deleted message id");
        let b = store.get_message(id_b).unwrap().unwrap();
        assert_eq!(b.attachments[0].id, att_a_id);

        let err = list_attachments(&store, &expected_a).unwrap_err();
        assert!(matches!(err, Error::Config(_)), "{err:?}");
        assert!(!err.to_string().contains("Sensitive B"), "{err}");
        assert!(!err.to_string().contains("bob@example.com"), "{err}");

        let out = root.path().join("out.bin");
        let transport = MockTransport::new(vec![]);
        let err = download_attachment(
            &transport,
            &store,
            &expected_a,
            "1:abc:1",
            Some(&out),
            &root.attachments_dir(),
        )
        .unwrap_err();
        assert!(matches!(err, Error::Config(_)), "{err:?}");
        assert!(!err.to_string().contains("Sensitive B"), "{err}");
        assert!(transport.requests().is_empty());
        assert!(!out.exists());
        let leftovers: Vec<String> = dir_entries(root.path())
            .into_iter()
            .filter(|name| name.contains(".tmp-") || name.contains(".bak-"))
            .collect();
        assert!(leftovers.is_empty(), "leftovers={leftovers:?}");
        assert_eq!(
            store.get_message(id_b).unwrap().unwrap().attachments[0].local_path,
            None
        );

        // 账号 2 自己解析出的身份可正常列出并下载。
        let expected_b = identity_for_message(&store, id_b);
        let listed = list_attachments(&store, &expected_b).unwrap();
        assert_eq!(listed.attachments.len(), 1);
        assert_eq!(listed.attachments[0].file_reference, "1:abc:1");
        let transport = MockTransport::new(vec![MockReply::Ok(success_response(b"BBB"))]);
        let outcome = download_attachment(
            &transport,
            &store,
            &expected_b,
            "1:abc:1",
            Some(&out),
            &root.attachments_dir(),
        )
        .unwrap();
        assert_eq!(outcome.bytes, 3);
        assert_eq!(fs::read(&out).unwrap(), b"BBB");
        assert_eq!(
            store.get_message(id_b).unwrap().unwrap().attachments[0]
                .local_path
                .as_deref(),
            Some(out.to_str().unwrap())
        );
    }

    #[test]
    fn download_rejects_identity_change_during_fetch_before_writing() {
        let (root, store, folder_id, id_a) = setup_with_message(
            "mutation-during-fetch",
            vec![new_attachment(Some("same.bin"), "1:abc:1", Some(3))],
            "1:abc",
        );
        let expected_a = identity_for_message(&store, id_a);
        let (_account2, folder2) = setup_second_inbox(&store);
        let out = root.path().join("out.bin");
        let transport = MutatingTransport {
            store: &store,
            reply: success_response(b"AAA"),
            after_post: Box::new(move |store: &Store| {
                store
                    .apply_sync_page(
                        folder_id,
                        None,
                        &[],
                        &[],
                        &["1:abc".to_string()],
                        "2026-12-20T10:01:00.000Z",
                    )
                    .unwrap();
                store
                    .apply_sync_page(
                        folder2,
                        Some("K-b"),
                        &[sensitive_replacement("1:abc", "1:abc:1")],
                        &[],
                        &[],
                        "2026-12-20T10:02:00.000Z",
                    )
                    .unwrap();
            }),
            posts: RefCell::new(0),
        };

        let err = download_attachment(
            &transport,
            &store,
            &expected_a,
            "1:abc:1",
            Some(&out),
            &root.attachments_dir(),
        )
        .unwrap_err();
        assert!(matches!(err, Error::Config(_)), "{err:?}");
        assert!(!err.to_string().contains("Sensitive B"), "{err}");
        assert!(!err.to_string().contains("bob@example.com"), "{err}");
        assert_eq!(*transport.posts.borrow(), 1);
        assert!(!out.exists());
        let leftovers: Vec<String> = dir_entries(root.path())
            .into_iter()
            .filter(|name| name.contains(".tmp-") || name.contains(".bak-"))
            .collect();
        assert!(leftovers.is_empty(), "leftovers={leftovers:?}");
        let b = store.get_message(id_a).unwrap().unwrap();
        assert_eq!(b.folder_id, folder2);
        assert_eq!(b.subject.as_deref(), Some("Sensitive B"));
        assert_eq!(b.attachments[0].local_path, None);
    }

    #[test]
    fn concurrent_downloads_same_target_serialize_rollback_and_success() {
        let (root, store, folder_id, id_a) = setup_with_message(
            "concurrent-rollback",
            vec![new_attachment(Some("same.bin"), "1:a:1", Some(3))],
            "1:a",
        );
        let id_b = store
            .upsert_message(
                folder_id,
                &NewMessage {
                    server_id: "1:b".to_string(),
                    subject: Some("B".to_string()),
                    has_attachments: true,
                    attachments: vec![new_attachment(Some("same.bin"), "1:b:1", Some(3))],
                    ..NewMessage::default()
                },
            )
            .unwrap();
        let identity_a = identity_for_message(&store, id_a);
        let identity_b = identity_for_message(&store, id_b);
        let out = root.path().join("out.bin");
        fs::write(&out, b"old").unwrap();
        install_trigger(
            &root,
            &format!(
                "CREATE TRIGGER fail_first_attachment_update BEFORE UPDATE ON attachment \
                 WHEN OLD.message_id = {id_a} \
                 BEGIN SELECT RAISE(ABORT, 'forced-first-failure'); END;"
            ),
        );

        let db_path = root.path().join("eas.db");
        let store_a = Store::open(&db_path).unwrap();
        let store_b = Store::open(&db_path).unwrap();
        let attachments_dir = root.attachments_dir();
        let barrier = Arc::new(Barrier::new(2));
        let second_fetched = Arc::new(AtomicBool::new(false));
        let second_done = Arc::new(AtomicBool::new(false));

        let barrier_first = Arc::clone(&barrier);
        let fetched_first = Arc::clone(&second_fetched);
        let done_first = Arc::clone(&second_done);
        let out_first = out.clone();
        let dir_first = attachments_dir.clone();
        let first = std::thread::spawn(move || {
            let transport = MockTransport::new(vec![MockReply::Ok(success_response(b"AAA"))]);
            let hook = move || {
                barrier_first.wait();
                let started = std::time::Instant::now();
                while !fetched_first.load(Ordering::SeqCst) {
                    assert!(
                        started.elapsed() < std::time::Duration::from_secs(5),
                        "second download did not fetch in time"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                std::thread::sleep(std::time::Duration::from_millis(120));
                assert!(
                    !done_first.load(Ordering::SeqCst),
                    "second download must wait for the target lock"
                );
            };
            download_attachment_impl(
                &transport,
                &store_a,
                &identity_a,
                "1:a:1",
                Some(&out_first),
                &dir_first,
                hook,
            )
        });

        let barrier_second = Arc::clone(&barrier);
        let fetched_second = Arc::clone(&second_fetched);
        let done_second = Arc::clone(&second_done);
        let out_second = out.clone();
        let dir_second = attachments_dir.clone();
        let second = std::thread::spawn(move || {
            let transport = SignalTransport {
                reply: success_response(b"BBB"),
                fetched: fetched_second,
            };
            barrier_second.wait();
            let result = download_attachment(
                &transport,
                &store_b,
                &identity_b,
                "1:b:1",
                Some(&out_second),
                &dir_second,
            );
            done_second.store(true, Ordering::SeqCst);
            result
        });

        let first_result = first.join().expect("first thread panicked");
        let second_result = second.join().expect("second thread panicked");
        let first_err = first_result.unwrap_err();
        assert!(matches!(first_err, Error::Db(_)), "{first_err:?}");
        let first_msg = first_err.to_string();
        assert!(
            first_msg.contains("forced-first-failure"),
            "message={first_msg}"
        );
        let second_outcome = second_result.expect("second download should succeed");
        assert_eq!(second_outcome.bytes, 3);
        assert_eq!(second_outcome.path, out.to_str().unwrap());
        assert_eq!(fs::read(&out).unwrap(), b"BBB");

        let verify = Store::open(&db_path).unwrap();
        assert_eq!(fs::read(&out).unwrap(), b"BBB");
        assert_eq!(
            verify.get_message(id_a).unwrap().unwrap().attachments[0].local_path,
            None
        );
        assert_eq!(
            verify.get_message(id_b).unwrap().unwrap().attachments[0]
                .local_path
                .as_deref(),
            Some(out.to_str().unwrap())
        );
        let leftovers: Vec<String> = dir_entries(root.path())
            .into_iter()
            .filter(|name| name.contains(".tmp-") || name.contains(".bak-"))
            .collect();
        assert!(leftovers.is_empty(), "leftovers={leftovers:?}");
    }

    #[test]
    fn concurrent_default_downloads_same_display_name_get_distinct_paths() {
        let (root, store, _folder_id, message_id) = setup_with_message(
            "concurrent-default-names",
            vec![
                new_attachment(Some("same.bin"), "1:msg1:1", Some(3)),
                new_attachment(Some("same.bin"), "1:msg1:2", Some(3)),
            ],
            "1:msg1",
        );
        let identity = identity_for_message(&store, message_id);
        let attachments_dir = root.attachments_dir();
        let db_path = root.path().join("eas.db");
        let barrier = Arc::new(Barrier::new(2));

        let spawn_download = |attach_ref: &'static str, reply: &'static [u8]| {
            let identity = identity.clone();
            let attachments_dir = attachments_dir.clone();
            let db_path = db_path.clone();
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                let store = Store::open(&db_path).unwrap();
                let transport = BarrierTransport {
                    reply: success_response(reply),
                    barrier,
                };
                download_attachment(
                    &transport,
                    &store,
                    &identity,
                    attach_ref,
                    None,
                    &attachments_dir,
                )
            })
        };

        let first = spawn_download("1:msg1:1", b"AAA");
        let second = spawn_download("1:msg1:2", b"BBB");
        let first = first.join().expect("first thread panicked").unwrap();
        let second = second.join().expect("second thread panicked").unwrap();

        assert_ne!(
            first.path, second.path,
            "same display name must not collide"
        );
        assert_eq!(first.attachment.file_reference, "1:msg1:1");
        assert_eq!(second.attachment.file_reference, "1:msg1:2");
        assert_eq!(fs::read(&first.path).unwrap(), b"AAA");
        assert_eq!(fs::read(&second.path).unwrap(), b"BBB");
        assert_eq!(
            PathBuf::from(&first.path).parent(),
            Some(attachments_dir.join("1_msg1").as_path())
        );
        assert_eq!(
            PathBuf::from(&second.path).parent(),
            Some(attachments_dir.join("1_msg1").as_path())
        );

        let verify = Store::open(&db_path).unwrap();
        let stored = verify.get_message(message_id).unwrap().unwrap();
        for outcome in [&first, &second] {
            let row = stored
                .attachments
                .iter()
                .find(|attachment| attachment.id == outcome.attachment.id)
                .expect("attachment row");
            assert_eq!(row.local_path.as_deref(), Some(outcome.path.as_str()));
        }
        assert_ne!(
            stored.attachments[0].local_path,
            stored.attachments[1].local_path
        );
        let dir = attachments_dir.join("1_msg1");
        let leftovers: Vec<String> = dir_entries(&dir)
            .into_iter()
            .filter(|name| name.contains(".tmp-") || name.contains(".bak-"))
            .collect();
        assert!(leftovers.is_empty(), "leftovers={leftovers:?}");
    }

    #[test]
    fn rollback_missing_backup_keeps_current_file_and_reports_error() {
        let (root, store, _folder_id, message_id) = setup_with_message(
            "backup-missing",
            vec![new_attachment(Some("a.bin"), "1:msg1:1", Some(3))],
            "1:msg1",
        );
        install_trigger(
            &root,
            "CREATE TRIGGER fail_attachment_update BEFORE UPDATE ON attachment \
             BEGIN SELECT RAISE(ABORT, 'forced-failure'); END;",
        );
        let out = root.path().join("target.bin");
        fs::write(&out, b"old").unwrap();
        let parent = root.path().to_path_buf();
        let after_write = move || {
            let mut removed = 0;
            for entry in fs::read_dir(&parent).unwrap() {
                let entry = entry.unwrap();
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.starts_with(".target.bin.bak-") {
                    fs::remove_file(entry.path()).unwrap();
                    removed += 1;
                }
            }
            assert_eq!(removed, 1, "expected exactly one backup file");
        };
        let transport = MockTransport::new(vec![MockReply::Ok(success_response(b"new"))]);
        let err = download_attachment_impl(
            &transport,
            &store,
            &identity_for_ref(&store, "1:msg1"),
            "1:msg1:1",
            Some(&out),
            &root.attachments_dir(),
            after_write,
        )
        .unwrap_err();
        assert!(matches!(err, Error::Db(_)), "{err:?}");
        let message = err.to_string();
        assert!(message.contains("backup file"), "message={message}");
        assert!(
            message.contains("keeping current file"),
            "message={message}"
        );
        assert_eq!(fs::read(&out).unwrap(), b"new");
        assert_eq!(stored_attachment(&store, message_id, 1).local_path, None);
        let leftovers: Vec<String> = dir_entries(root.path())
            .into_iter()
            .filter(|name| name.contains(".tmp-") || name.contains(".bak-"))
            .collect();
        assert!(leftovers.is_empty(), "leftovers={leftovers:?}");
    }

    #[test]
    fn rollback_does_not_overwrite_content_changed_by_another_writer() {
        let (root, store, _folder_id, message_id) = setup_with_message(
            "backup-changed-target",
            vec![new_attachment(Some("a.bin"), "1:msg1:1", Some(3))],
            "1:msg1",
        );
        install_trigger(
            &root,
            "CREATE TRIGGER fail_attachment_update BEFORE UPDATE ON attachment \
             BEGIN SELECT RAISE(ABORT, 'forced-failure'); END;",
        );
        let out = root.path().join("target.bin");
        fs::write(&out, b"old").unwrap();
        let out_for_hook = out.clone();
        let after_write = move || {
            fs::write(&out_for_hook, b"OTHER").unwrap();
        };
        let transport = MockTransport::new(vec![MockReply::Ok(success_response(b"new"))]);
        let err = download_attachment_impl(
            &transport,
            &store,
            &identity_for_ref(&store, "1:msg1"),
            "1:msg1:1",
            Some(&out),
            &root.attachments_dir(),
            after_write,
        )
        .unwrap_err();
        assert!(matches!(err, Error::Db(_)), "{err:?}");
        let message = err.to_string();
        assert!(
            message.contains("changed by another writer"),
            "message={message}"
        );
        assert!(message.contains("kept it and backup"), "message={message}");
        assert_eq!(fs::read(&out).unwrap(), b"OTHER");
        let backups: Vec<_> = dir_entries(root.path())
            .into_iter()
            .filter(|name| name.starts_with(".target.bin.bak-"))
            .collect();
        assert_eq!(backups.len(), 1, "backups={backups:?}");
        assert_eq!(fs::read(root.path().join(&backups[0])).unwrap(), b"old");
        assert_eq!(stored_attachment(&store, message_id, 1).local_path, None);
        let temp_leftovers: Vec<String> = dir_entries(root.path())
            .into_iter()
            .filter(|name| name.contains(".tmp-"))
            .collect();
        assert!(temp_leftovers.is_empty(), "leftovers={temp_leftovers:?}");
    }

    #[test]
    fn download_rejects_directory_target_without_touching_directory() {
        let (root, store, _folder_id, message_id) = setup_with_message(
            "directory-target",
            vec![new_attachment(Some("a.bin"), "1:msg1:1", Some(3))],
            "1:msg1",
        );
        let target_dir = root.path().join("outdir");
        fs::create_dir_all(&target_dir).unwrap();
        fs::write(target_dir.join("sentinel"), b"keep").unwrap();
        let transport = MockTransport::new(vec![MockReply::Ok(success_response(b"new"))]);
        let err = download_attachment(
            &transport,
            &store,
            &identity_for_ref(&store, "1:msg1"),
            "1:msg1:1",
            Some(&target_dir),
            &root.attachments_dir(),
        )
        .unwrap_err();
        assert!(matches!(err, Error::Io(_)), "{err:?}");
        assert!(err.to_string().contains("target is a directory"), "{err}");
        assert!(target_dir.is_dir());
        assert_eq!(fs::read(target_dir.join("sentinel")).unwrap(), b"keep");
        assert_eq!(dir_entries(&target_dir), vec!["sentinel".to_string()]);
        assert_eq!(stored_attachment(&store, message_id, 1).local_path, None);
        let leftovers: Vec<String> = dir_entries(root.path())
            .into_iter()
            .filter(|name| name.contains(".tmp-") || name.contains(".bak-"))
            .collect();
        assert!(leftovers.is_empty(), "leftovers={leftovers:?}");
    }
}
