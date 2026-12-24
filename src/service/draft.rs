//! 草稿编排（DESIGN.md §4.3「草稿（P11）」/ §6 CLI）。
//!
//! - `draft new`：Sync Add + `AirSyncBase.Body{Type=4, Data=完整 RFC822 MIME}`；
//! - `draft edit`：替换式编辑（Sync Add 新草稿 → Sync Delete 旧草稿，Change 对草稿不生效）；
//! - `draft send`：复用 P5/P8 SendMail + S/MIME 管线，成功后永久删除草稿；
//! - `draft delete`：Sync Delete（`DeletesAsMoves=0`）永久删除；
//! - 草稿箱按 Folder Type=3 解析，Drafts Sync 固定 `FilterType=0`；
//! - 变更请求非幂等、不自动重试；`Collection/Status=3` 直接报错并提示先 sync。

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Utc};

use crate::config::SmimeConfig;
use crate::eas::draft as proto;
use crate::eas::item_ops;
use crate::eas::models::PresentFields;
use crate::eas::sync::{self as eas_sync, SyncRequestParams};
use crate::eas::transport::{CommandTransport, RawMailTransport};
use crate::eml_import;
use crate::error::{Error, Result};
use crate::html_text::html_to_text;
use crate::mime::{self, MimeAttachment, OutgoingMail};
use crate::service::attachments;
use crate::service::read::{self, ResolvedTarget};
use crate::service::send as send_service;
use crate::service::sync::{self as sync_service, SyncOptions};
use crate::smime::{CommandRunner, SignMode};
use crate::store::{
    self, is_non_whitespace_html, HtmlUpdateOutcome, MessageIdentity, NewMessage, Store,
    StoredAttachment, StoredFolder, StoredMessage, BODY_STATE_FULL, BODY_STATE_IMPORT_INCOMPLETE,
    BODY_STATE_MISSING,
};

/// 草稿箱 Folder Type。
pub const DRAFT_FOLDER_TYPE: u8 = 3;
/// 草稿正文 Fetch 截断大小（DESIGN.md §4.3 草稿/HTML 读取）。
const DRAFT_FETCH_TRUNCATION_SIZE: u32 = item_ops::DEFAULT_FETCH_TRUNCATION_SIZE;

static CLIENT_ID_COUNTER: AtomicU64 = AtomicU64::new(0);

/// `draft new` 输入（附件为本地路径；不提供 Bcc）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftNewParams {
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub subject: String,
    pub body: String,
    pub html: bool,
    pub attachments: Vec<PathBuf>,
    /// 回复线程头；`None`/空表示普通草稿。
    pub in_reply_to: Option<String>,
    pub references: Vec<String>,
}

/// `draft edit` 附件更新语义。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DraftAttachmentEdit {
    /// 省略 `--attach`：保留现有附件。
    Keep,
    /// `--attach PATH...`：替换全部附件。
    Replace(Vec<PathBuf>),
    /// `--no-attach`：清空附件。
    Clear,
}

/// `draft edit` 输入：`None` 表示字段不变，`Some("")`/`Some(vec![])` 表示清空。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftEditParams {
    pub to: Option<Vec<String>>,
    pub cc: Option<Vec<String>>,
    pub subject: Option<String>,
    pub body: Option<String>,
    pub html: Option<bool>,
    pub attachments: DraftAttachmentEdit,
}

impl DraftEditParams {
    fn has_changes(&self) -> bool {
        self.to.is_some()
            || self.cc.is_some()
            || self.subject.is_some()
            || self.body.is_some()
            || self.html.is_some()
            || !matches!(self.attachments, DraftAttachmentEdit::Keep)
    }
}

/// 附件元信息（dry-run 计划与输出使用；不包含附件字节）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftAttachmentInfo {
    pub name: String,
    pub size: Option<u32>,
}

/// 已校验/构造好的新草稿计划（尚不触碰网络与凭据）。
#[derive(Debug)]
pub struct PreparedDraftNew {
    folder: StoredFolder,
    from: String,
    to: Vec<String>,
    cc: Vec<String>,
    subject: String,
    body: String,
    html: bool,
    attachments: Vec<MimeAttachment>,
    in_reply_to: Option<String>,
    references: Vec<String>,
    mime: Vec<u8>,
    /// `draft import` 的本地行投影（普通 `draft new` 为 `None`）。
    import_projection: Option<ImportLocalProjection>,
    /// 仅用于错误脱敏的顶层 Bcc 原始值/显示名/地址/非法项（`draft import`；普通 `draft new` 为空）。
    redaction_bcc: Vec<String>,
}

/// 从原始 MIME 提取的导入本地投影（不完整，用于 `draft show`/警告/拒绝重建）。
#[derive(Debug, Clone, PartialEq, Eq)]
struct ImportLocalProjection {
    body_text: Option<String>,
    body_is_html: bool,
    has_attachments: bool,
    smime: Option<String>,
    /// 最终 MIME 的全部正文候选（原始 plain/HTML 与可读文本），仅用于错误脱敏。
    redaction_bodies: Vec<String>,
}

/// 已校验/读取本地替换附件后的编辑计划（尚不触碰网络与凭据）。
#[derive(Debug)]
pub struct PreparedDraftEdit {
    account_id: i64,
    folder: StoredFolder,
    identity: MessageIdentity,
    from: String,
    to: Option<Vec<String>>,
    cc: Option<Vec<String>>,
    subject: Option<String>,
    body: Option<String>,
    html: Option<bool>,
    attachments: PreparedEditAttachments,
}

#[derive(Debug)]
enum PreparedEditAttachments {
    Keep,
    Replace(Vec<MimeAttachment>),
    Clear,
}

/// 已解析目标后的删除计划。
#[derive(Debug)]
pub struct PreparedDraftDelete {
    folder: StoredFolder,
    identity: MessageIdentity,
}

/// `draft send` 的计划（dry-run 与正式发送共用；不联网、不取密码）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftSendPlan {
    pub account_id: i64,
    pub folder: StoredFolder,
    pub identity: MessageIdentity,
    pub message: StoredMessage,
    pub from: String,
    pub bcc: Vec<String>,
}

impl DraftSendPlan {
    /// 本地记录的附件元信息（dry-run 计划输出用，不取服务器附件）。
    pub fn attachment_infos(&self) -> Vec<DraftAttachmentInfo> {
        attachment_infos(&self.message)
    }
}

/// 新建草稿结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftNewOutcome {
    pub message_id: Option<i64>,
    pub server_id: String,
    pub folder: String,
    pub folder_server_id: String,
    pub subject: String,
    pub body_is_html: bool,
    pub attachments: Vec<DraftAttachmentInfo>,
    pub sync_key: Option<String>,
    pub warning: Option<String>,
}

/// 已校验/读取原始 EML 后的导入计划（尚不触碰网络与凭据）。
#[derive(Debug)]
pub struct PreparedDraftImport {
    new: PreparedDraftNew,
    bytes: usize,
    from_corrected: bool,
    from_original: Option<String>,
    from_final: String,
}

/// 原始 EML 导入草稿结果（部分失败时仍为 `Ok`，沿用 `draft new` 的 warning 语义）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftImportOutcome {
    pub message_id: Option<i64>,
    pub server_id: String,
    pub bytes: usize,
    pub from_corrected: bool,
    pub from_original: Option<String>,
    pub from_final: String,
    pub warning: Option<String>,
}

/// 替换式编辑结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftEditOutcome {
    pub message_id: Option<i64>,
    pub server_id: String,
    pub old_server_id: String,
    pub old_draft_deleted: bool,
    pub folder: String,
    pub folder_server_id: String,
    pub subject: String,
    pub body_is_html: bool,
    pub attachments: Vec<DraftAttachmentInfo>,
    pub sync_key: Option<String>,
    pub warning: Option<String>,
    /// 新草稿行继承的线程头（用于 reply-origin 输出；普通草稿为空）。
    pub in_reply_to: Option<String>,
    pub references: Vec<String>,
}

/// 删除草稿结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftDeleteOutcome {
    pub message_id: i64,
    pub server_id: String,
    pub folder: String,
    pub folder_server_id: String,
    pub sync_key: Option<String>,
    /// 远端 Delete 是否成功（`--local` 恢复时为 false）。
    pub deleted: bool,
    /// 本地草稿行是否已移除。
    pub local_removed: bool,
    pub warning: Option<String>,
}

/// 发送草稿结果（部分失败时仍为 `Ok`，退出码 0）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftSendOutcome {
    pub message_id: i64,
    pub server_id: String,
    pub folder: String,
    pub folder_server_id: String,
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub bcc_count: usize,
    pub subject: String,
    pub body_is_html: bool,
    pub attachments: Vec<DraftAttachmentInfo>,
    pub mode: Option<String>,
    pub sent: bool,
    pub draft_deleted: bool,
    /// 本地草稿行是否已随远端删除一并移除。
    pub local_removed: bool,
    pub sync_key: Option<String>,
    pub warning: Option<String>,
    /// 草稿行上的线程头（reply-origin 输出用；普通草稿为空）。
    pub in_reply_to: Option<String>,
    pub references: Vec<String>,
}

fn generate_client_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let counter = CLIENT_ID_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = u64::from(std::process::id());
    let seed = (nanos as u64)
        ^ ((nanos >> 64) as u64)
        ^ pid.rotate_left(17)
        ^ counter.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    let mix = |mut value: u64| -> u64 {
        value ^= value >> 33;
        value = value.wrapping_mul(0xff51_afd7_ed55_8ccd);
        value ^= value >> 33;
        value = value.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
        value ^ (value >> 33)
    };
    let a = mix(seed);
    let b = mix(seed ^ 0xA5A5_5A5A_1234_5678);
    let part1 = (a >> 32) as u32;
    let part2 = ((a >> 16) & 0xffff) as u16;
    let part3 = ((a & 0x0fff) as u16) | 0x4000;
    let part4 = (((b >> 48) & 0x3fff) as u16) | 0x8000;
    let part5 = b & 0xffff_ffff_ffff;
    format!("{part1:08x}-{part2:04x}-{part3:04x}-{part4:04x}-{part5:012x}")
}

fn with_context(err: Error, context: &str) -> Error {
    match err {
        Error::Protocol(message) => Error::Protocol(format!("{context}: {message}")),
        Error::Network(message) => Error::Network(format!("{context}: {message}")),
        Error::Auth(message) => Error::Auth(format!("{context}: {message}")),
        Error::Config(message) => Error::Config(format!("{context}: {message}")),
        Error::InvalidInput(message) => Error::InvalidInput(format!("{context}: {message}")),
        Error::Db(message) => Error::Db(format!("{context}: {message}")),
        Error::Wbxml(err) => Error::Protocol(format!("{context}: {err}")),
        Error::Io(err) => Error::Io(std::io::Error::new(err.kind(), format!("{context}: {err}"))),
    }
}

fn resolve_drafts_folder(store: &Store, account_id: i64) -> Result<StoredFolder> {
    store
        .folder_by_type(account_id, DRAFT_FOLDER_TYPE)?
        .ok_or_else(|| {
            Error::Config(
                "drafts folder (type=3) not found locally; run `eas-cli sync --all` first"
                    .to_string(),
            )
        })
}

fn resolve_draft_target(
    store: &Store,
    account_id: i64,
    folder: &StoredFolder,
    target: &str,
    by_id: bool,
) -> Result<ResolvedTarget> {
    let resolved = read::resolve_cli_target(
        store,
        account_id,
        Some(folder.server_id.as_str()),
        target,
        by_id,
    )?;
    if resolved.message.folder_id != folder.id {
        return Err(Error::InvalidInput(format!(
            "message {} is not in the drafts folder \"{}\" (server_id {})",
            match &resolved.seq {
                Some(seq) => format!("#{seq}"),
                None => format!("id {}", resolved.message.id),
            },
            folder.name,
            folder.server_id
        )));
    }
    Ok(resolved)
}

fn attachment_name(attachment: &StoredAttachment, index: usize) -> String {
    attachment
        .display_name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("attachment-{}", index + 1))
}

fn attachment_infos(message: &StoredMessage) -> Vec<DraftAttachmentInfo> {
    message
        .attachments
        .iter()
        .enumerate()
        .map(|(index, attachment)| DraftAttachmentInfo {
            name: attachment_name(attachment, index),
            size: attachment.size,
        })
        .collect()
}

fn read_local_attachments(paths: &[PathBuf]) -> Result<Vec<MimeAttachment>> {
    let mut attachments = Vec::with_capacity(paths.len());
    for path in paths {
        let file_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty())
            .ok_or_else(|| {
                Error::InvalidInput(format!(
                    "attachment path has no valid UTF-8 file name: {}",
                    path.display()
                ))
            })?
            .to_string();
        let data = fs::read(path).map_err(|err| {
            Error::InvalidInput(format!(
                "failed to read attachment {}: {err}",
                path.display()
            ))
        })?;
        attachments.push(MimeAttachment {
            file_name,
            content_type: None,
            data,
            is_inline: false,
            content_id: None,
        });
    }
    Ok(attachments)
}

fn draft_sync_options(options: &SyncOptions) -> SyncOptions {
    let mut effective = options.clone();
    effective.folder = None;
    effective.all = false;
    effective.filter_type = proto::DRAFTS_FILTER_TYPE;
    effective
}

fn ensure_drafts_sync_key(
    store: &Store,
    transport: &dyn CommandTransport,
    folder: &StoredFolder,
    options: &SyncOptions,
    redact: &dyn Fn(Error) -> Error,
) -> Result<String> {
    if let Some(key) = store.get_sync_key(folder.id)? {
        let trimmed = key.trim();
        if !trimmed.is_empty() && trimmed != "0" {
            return Ok(trimmed.to_string());
        }
    }
    let options = draft_sync_options(options);
    let request = eas_sync::build_request(&SyncRequestParams {
        sync_key: "0",
        collection_id: &folder.server_id,
        window_size: options.window_size,
        filter_type: proto::DRAFTS_FILTER_TYPE,
        truncation_size: options.truncation_size,
    })
    .map_err(|err| with_context(err, "Draft SyncKey bootstrap"))?;
    let bytes = transport
        .post_without_response_snippet("Sync", &request, true)
        .map_err(|err| with_context(redact(err), "Draft SyncKey bootstrap"))?;
    if bytes.is_empty() {
        return Err(Error::Protocol(
            "Draft SyncKey bootstrap failed: empty Sync response".to_string(),
        ));
    }
    let response = proto::parse_bootstrap_response(&bytes, &folder.server_id)?;
    let key = response.sync_key.trim();
    if key.is_empty() || key == "0" {
        return Err(Error::Protocol(
            "Draft SyncKey bootstrap failed: response SyncKey is empty or 0".to_string(),
        ));
    }
    store.save_sync_key(folder.id, key)?;
    Ok(key.to_string())
}

fn post_draft_add(
    store: &Store,
    transport: &dyn CommandTransport,
    folder: &StoredFolder,
    options: &SyncOptions,
    mime: &[u8],
    redact: &dyn Fn(Error) -> Error,
) -> Result<proto::DraftAddOutcome> {
    let key = ensure_drafts_sync_key(store, transport, folder, options, redact)?;
    let client_id = generate_client_id();
    let request = proto::build_add_request(&key, &folder.server_id, Some(client_id.as_str()), mime)
        .map_err(|err| with_context(err, "Draft Sync Add"))?;
    let response = transport
        .post_without_response_snippet("Sync", &request, false)
        .map_err(|err| with_context(redact(err), "Draft Sync Add"))?;
    proto::parse_add_response(&response, &folder.server_id, Some(client_id.as_str()))
        .map_err(|err| with_context(err, "Draft Sync Add"))
}

fn post_draft_delete(
    store: &Store,
    transport: &dyn CommandTransport,
    folder: &StoredFolder,
    server_id: &str,
    options: &SyncOptions,
    redact: &dyn Fn(Error) -> Error,
) -> Result<proto::DraftDeleteOutcome> {
    let key = ensure_drafts_sync_key(store, transport, folder, options, redact)?;
    let request = proto::build_delete_request(&key, &folder.server_id, server_id)
        .map_err(|err| with_context(err, "Draft Sync Delete"))?;
    let response = transport
        .post_without_response_snippet("Sync", &request, false)
        .map_err(|err| with_context(redact(err), "Draft Sync Delete"))?;
    proto::parse_delete_response(&response, &folder.server_id, server_id)
        .map_err(|err| with_context(err, "Draft Sync Delete"))
}

enum DraftReadbackWarning {
    MaxPages,
    Failed(Error),
}

const DRAFT_READBACK_MAX_PAGES_WARNING: &str =
    "draft incremental sync stopped at max pages; run `eas-cli sync -f 草稿箱` to refresh local state";

fn draft_readback_failure_warning(redacted_error: &str) -> String {
    format!(
        "draft incremental sync failed: {redacted_error}; run `eas-cli sync -f 草稿箱` to refresh local state"
    )
}

fn readback_draft_folder(
    store: &Store,
    transport: &dyn CommandTransport,
    folder: &StoredFolder,
    options: &SyncOptions,
) -> Option<DraftReadbackWarning> {
    let options = draft_sync_options(options);
    match sync_service::sync_one_folder(store, transport, folder, &options, &mut |_| {}) {
        Ok(summary) => summary
            .hit_max_pages
            .then_some(DraftReadbackWarning::MaxPages),
        Err(err) => Some(DraftReadbackWarning::Failed(err)),
    }
}

/// 针对本次 Add 新建的 ServerId 恢复请求已知的原生正文类型标记。
///
/// 增量 Sync 读回新增草稿时会携带 body，B1 失效保护会清空 `body_is_html` 与
/// HTML 缓存。这里只写回本次请求已知的 `body_is_html`（不伪造 `body_html` 缓存，
/// 保持待 Fetch），且只作用于该 ServerId。失败以 `Err(detail)` 返回，由调用方
/// 转为“远端已成功”的部分成功 warning，绝不返回 Err 诱导重试 Add。
fn restore_draft_body_is_html(
    store: &Store,
    folder_id: i64,
    account_id: i64,
    server_id: &str,
    known_body_is_html: bool,
) -> std::result::Result<(), String> {
    let message = match store.get_message_by_server_id(folder_id, server_id) {
        Ok(Some(message)) => message,
        Ok(None) => return Err("the new local row was not found locally".to_string()),
        Err(err) => return Err(format!("reading the new local row failed: {err}")),
    };
    if message.body_is_html == known_body_is_html {
        return Ok(());
    }
    let identity = MessageIdentity::new(account_id, &message);
    match store.set_message_body_is_html(&identity, known_body_is_html) {
        Ok(true) => Ok(()),
        Ok(false) => Err(format!(
            "message {} changed locally while restoring body type",
            message.id
        )),
        Err(err) => Err(format!("writing body_is_html failed: {err}")),
    }
}

struct FallbackDraft<'a> {
    server_id: &'a str,
    from: &'a str,
    to: &'a [String],
    cc: &'a [String],
    subject: &'a str,
    body: &'a str,
    html: bool,
    has_attachments: bool,
}

fn fallback_new_message(draft: &FallbackDraft<'_>) -> NewMessage {
    let (body_text, body_state) = if draft.html {
        let text = html_to_text(draft.body);
        if text.is_empty() {
            (None, BODY_STATE_MISSING.to_string())
        } else {
            (Some(text), BODY_STATE_FULL.to_string())
        }
    } else {
        (Some(draft.body.to_string()), BODY_STATE_FULL.to_string())
    };
    NewMessage {
        server_id: draft.server_id.to_string(),
        subject: Some(draft.subject.to_string()),
        from_addr: Some(draft.from.to_string()),
        to_addrs: draft.to.to_vec(),
        cc_addrs: draft.cc.to_vec(),
        received_at: Some(store::now_utc_iso()),
        read: true,
        importance: 1,
        message_class: Some("IPM.Note".to_string()),
        body_text,
        body_state,
        has_attachments: draft.has_attachments,
        smime: None,
        attachments: Vec::new(),
        present: PresentFields::all(),
    }
}

fn import_projection_message(
    prepared: &PreparedDraftNew,
    server_id: &str,
    projection: &ImportLocalProjection,
) -> NewMessage {
    NewMessage {
        server_id: server_id.to_string(),
        subject: Some(prepared.subject.clone()),
        from_addr: Some(prepared.from.clone()),
        to_addrs: prepared.to.clone(),
        cc_addrs: prepared.cc.clone(),
        received_at: Some(store::now_utc_iso()),
        read: true,
        importance: 1,
        message_class: Some("IPM.Note".to_string()),
        body_text: projection.body_text.clone(),
        body_state: BODY_STATE_IMPORT_INCOMPLETE.to_string(),
        has_attachments: projection.has_attachments,
        smime: projection.smime.clone(),
        attachments: Vec::new(),
        present: PresentFields::all(),
    }
}

fn stored_or_request_attachment_infos(
    stored: Option<&StoredMessage>,
    fallback: &[MimeAttachment],
) -> Vec<DraftAttachmentInfo> {
    if let Some(message) = stored.filter(|message| !message.attachments.is_empty()) {
        return attachment_infos(message);
    }
    fallback
        .iter()
        .map(|attachment| DraftAttachmentInfo {
            name: attachment.file_name.clone(),
            size: Some(attachment.data.len().min(u32::MAX as usize) as u32),
        })
        .collect()
}

fn combine_warnings(first: Option<String>, second: Option<String>) -> Option<String> {
    match (first, second) {
        (Some(a), Some(b)) if a == b => Some(a),
        (Some(a), Some(b)) => Some(format!("{a}; {b}")),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

fn pending_attachment_warning(message: &StoredMessage) -> Option<String> {
    (message.has_attachments && message.attachments.is_empty()).then(|| {
        if message.body_state == BODY_STATE_IMPORT_INCOMPLETE {
            "draft attachment metadata is not available locally yet; run `eas-cli sync -f 草稿箱` to refresh attachment metadata for read/show/export; imported raw drafts remain protected from `draft edit`/`draft send` (use `send --eml` or `export`)".to_string()
        } else {
            "draft attachment metadata is not available locally yet; run `eas-cli sync -f 草稿箱` before `draft send` or `draft edit`".to_string()
        }
    })
}

fn ensure_import_projection_ready(message: &StoredMessage, _operation: &str) -> Result<()> {
    if message.body_state == BODY_STATE_IMPORT_INCOMPLETE {
        return Err(Error::Config(format!(
            "draft {} was imported from raw EML and cannot be used with `draft edit` or `draft send` \
             (they rebuild the MIME and are not byte-preserving); use `eas-cli send --eml <FILE>`, \
             `eas-cli export`, or another mail client instead; `sync` will not clear this protection",
            message.id
        )));
    }
    Ok(())
}

fn ensure_attachment_metadata_ready(message: &StoredMessage, operation: &str) -> Result<()> {
    if message.has_attachments && message.attachments.is_empty() {
        return Err(Error::Config(format!(
            "draft {} has attachments on the server but their metadata is not available locally; run `eas-cli sync -f 草稿箱` before `draft {operation}`",
            message.id
        )));
    }
    if let Some(attachment) = message
        .attachments
        .iter()
        .find(|attachment| attachment.file_reference.trim().is_empty())
    {
        return Err(Error::Config(format!(
            "draft {} has an attachment with empty FileReference; run `eas-cli sync -f 草稿箱` before `draft {operation}` (attachment {})",
            message.id, attachment.id
        )));
    }
    Ok(())
}

fn is_smime_attachment_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    lower == "smime.p7m"
        || lower == "smime.p7s"
        || lower.ends_with(".p7m")
        || lower.ends_with(".p7s")
        || lower.contains("smime.p7")
}

fn is_smime_draft(message: &StoredMessage) -> bool {
    if message
        .smime
        .as_deref()
        .is_some_and(|value| !value.trim().is_empty())
    {
        return true;
    }
    message.attachments.iter().any(|attachment| {
        attachment
            .display_name
            .as_deref()
            .is_some_and(is_smime_attachment_name)
            || attachment
                .content_id
                .as_deref()
                .is_some_and(is_smime_attachment_name)
    })
}

fn reject_smime_draft(message: &StoredMessage, operation: &str) -> Result<()> {
    if is_smime_draft(message) {
        return Err(Error::InvalidInput(format!(
            "draft {} appears to be S/MIME signed or encrypted; `draft {operation}` is not supported for S/MIME drafts. Use `draft delete` to remove it or `smime show` to read it",
            message.id
        )));
    }
    Ok(())
}

fn attachment_infos_from_mime(attachments: &[MimeAttachment]) -> Vec<DraftAttachmentInfo> {
    attachments
        .iter()
        .map(|attachment| DraftAttachmentInfo {
            name: attachment.file_name.clone(),
            size: Some(attachment.data.len().min(u32::MAX as usize) as u32),
        })
        .collect()
}

fn redact_draft_error(err: Error, mail: &OutgoingMail, additional_bodies: &[String]) -> Error {
    send_service::redact_sensitive_mail_error_with_bodies(err, mail, additional_bodies)
}

// ---------------------------------------------------------------------------
// 正文读取与原生类型判定
// ---------------------------------------------------------------------------

fn fetch_draft_body(
    transport: &dyn CommandTransport,
    folder_server_id: &str,
    server_id: &str,
    body_type: u8,
) -> Result<String> {
    let request = item_ops::build_fetch_body_request_with_type(
        folder_server_id,
        server_id,
        DRAFT_FETCH_TRUNCATION_SIZE,
        body_type,
    )?;
    let response = transport
        .post("ItemOperations", &request, true)
        .map_err(|err| with_context(err, "Draft Fetch"))?;
    let fetched = item_ops::parse_fetch_body_response(&response)
        .map_err(|err| with_context(err, "Draft Fetch"))?;
    if fetched.body_type != Some(body_type) {
        return Err(Error::Protocol(format!(
            "draft body fetch returned unexpected Body Type {:?} (expected {body_type}); \
             cannot safely edit or send the draft",
            fetched.body_type_raw.as_deref().unwrap_or("<missing>")
        )));
    }
    if fetched.truncated {
        return Err(Error::Protocol(format!(
            "draft body fetch was truncated (estimated {} bytes, got {} bytes; limit {} bytes); \
             cannot safely edit or send a truncated draft",
            fetched.estimated_data_size,
            fetched.data.as_deref().map(str::len).unwrap_or(0),
            DRAFT_FETCH_TRUNCATION_SIZE
        )));
    }
    fetched.data.ok_or_else(|| {
        Error::Protocol(format!(
            "draft body fetch response missing AirSyncBase:Body/Data node for Type={body_type} \
             (node absent); cannot safely edit or send the draft"
        ))
    })
}

struct DraftContent {
    body: String,
    is_html: bool,
}

fn load_draft_content(
    store: &Store,
    transport: &dyn CommandTransport,
    account_id: i64,
    message: &StoredMessage,
) -> Result<DraftContent> {
    let expected = MessageIdentity::new(account_id, message);
    let folder = store.folder_by_id(message.folder_id)?.ok_or_else(|| {
        Error::Db(format!(
            "message {} references missing folder {}",
            message.id, message.folder_id
        ))
    })?;

    if message.body_is_html {
        if message.html_state == BODY_STATE_FULL {
            if let Some(html) = message
                .body_html
                .as_deref()
                .filter(|html| is_non_whitespace_html(html))
            {
                return Ok(DraftContent {
                    body: html.to_string(),
                    is_html: true,
                });
            }
        }
        let html = fetch_draft_body(
            transport,
            &folder.server_id,
            &message.server_id,
            item_ops::BODY_TYPE_HTML,
        )?;
        if !is_non_whitespace_html(&html) {
            // Data 节点存在但为空/仅空白：不能把草稿当 HTML 并返回空正文。若 Type=1 有内容，
            // 回退为纯文本；两者都空则是无法安全判定/编辑的空正文，明确报错。
            let text = fetch_draft_body(
                transport,
                &folder.server_id,
                &message.server_id,
                item_ops::BODY_TYPE_TEXT,
            )?;
            if text.is_empty() {
                return Err(Error::Protocol(format!(
                    "draft body fetch returned AirSyncBase:Body/Data node present but empty \
                     for both Type=2 and Type=1 (message {}); cannot safely edit or send the draft",
                    message.id
                )));
            }
            if !store.update_message_body(&expected, &text)? {
                return Err(Error::Db(format!(
                    "message {} changed locally while caching body text",
                    message.id
                )));
            }
            if !store.set_message_body_is_html(&expected, false)? {
                return Err(Error::Db(format!(
                    "message {} changed locally while caching body type",
                    message.id
                )));
            }
            return Ok(DraftContent {
                body: text,
                is_html: false,
            });
        }
        match store.update_message_html(&expected, &html, BODY_STATE_FULL)? {
            HtmlUpdateOutcome::Updated => {}
            HtmlUpdateOutcome::SkippedBlank => {
                return Err(Error::Db(format!(
                    "message {} returned blank HTML while caching HTML body",
                    message.id
                )));
            }
            HtmlUpdateOutcome::NotFound => {
                return Err(Error::Db(format!(
                    "message {} changed locally while caching HTML body",
                    message.id
                )));
            }
        }
        if !store.set_message_body_is_html(&expected, true)? {
            return Err(Error::Db(format!(
                "message {} changed locally while caching body type",
                message.id
            )));
        }
        return Ok(DraftContent {
            body: html,
            is_html: true,
        });
    }

    // 本地标记为纯文本（含同步得到的未知状态）：比较 Fetch Type=1 与 Type=2 内容判定。
    // 服务器对纯文本草稿的 Type=2 返回原文，对 HTML 草稿返回原始 HTML；不同→HTML。
    let text = fetch_draft_body(
        transport,
        &folder.server_id,
        &message.server_id,
        item_ops::BODY_TYPE_TEXT,
    )?;
    let raw = fetch_draft_body(
        transport,
        &folder.server_id,
        &message.server_id,
        item_ops::BODY_TYPE_HTML,
    )?;
    // 仅当 Type=2 非空白且与 Type=1 不同才判为 HTML：Type=2 节点存在但为空/仅空白
    // 而 Type=1 非空时是纯文本，绝不标记 HTML 或返回空正文。
    if is_non_whitespace_html(&raw) && raw != text {
        if !store.update_message_body(&expected, &text)? {
            return Err(Error::Db(format!(
                "message {} changed locally while caching body text",
                message.id
            )));
        }
        match store.update_message_html(&expected, &raw, BODY_STATE_FULL)? {
            HtmlUpdateOutcome::Updated => {}
            HtmlUpdateOutcome::SkippedBlank => {
                return Err(Error::Db(format!(
                    "message {} returned blank HTML while caching HTML body",
                    message.id
                )));
            }
            HtmlUpdateOutcome::NotFound => {
                return Err(Error::Db(format!(
                    "message {} changed locally while caching HTML body",
                    message.id
                )));
            }
        }
        if !store.set_message_body_is_html(&expected, true)? {
            return Err(Error::Db(format!(
                "message {} changed locally while caching body type",
                message.id
            )));
        }
        Ok(DraftContent {
            body: raw,
            is_html: true,
        })
    } else {
        if !store.update_message_body(&expected, &text)? {
            return Err(Error::Db(format!(
                "message {} changed locally while caching body text",
                message.id
            )));
        }
        if !store.set_message_body_is_html(&expected, false)? {
            return Err(Error::Db(format!(
                "message {} changed locally while caching body type",
                message.id
            )));
        }
        Ok(DraftContent {
            body: text,
            is_html: false,
        })
    }
}

// ---------------------------------------------------------------------------
// draft new
// ---------------------------------------------------------------------------

/// 校验并构造新草稿（读取附件/构造 MIME；不联网、不需要凭据）。
pub fn prepare_new(
    store: &Store,
    account_id: i64,
    from: &str,
    params: &DraftNewParams,
) -> Result<PreparedDraftNew> {
    let folder = resolve_drafts_folder(store, account_id)?;
    let attachments = read_local_attachments(&params.attachments)?;
    let mail = OutgoingMail {
        from: from.to_string(),
        to: params.to.clone(),
        cc: params.cc.clone(),
        bcc: Vec::new(),
        subject: params.subject.clone(),
        body: params.body.clone(),
        html: params.html,
        attachments: attachments.clone(),
        in_reply_to: params.in_reply_to.clone(),
        references: params.references.clone(),
    };
    let mime = mime::build_draft_mail(&mail)?;
    Ok(PreparedDraftNew {
        folder,
        from: from.to_string(),
        to: params.to.clone(),
        cc: params.cc.clone(),
        subject: params.subject.clone(),
        body: params.body.clone(),
        html: params.html,
        attachments,
        in_reply_to: params.in_reply_to.clone(),
        references: params.references.clone(),
        mime,
        import_projection: None,
        redaction_bcc: Vec::new(),
    })
}

/// 执行 Sync Add 建草稿、写本地并做一次增量 Sync 读回。
pub fn execute_new(
    store: &Store,
    transport: &dyn CommandTransport,
    prepared: &PreparedDraftNew,
    options: &SyncOptions,
) -> Result<DraftNewOutcome> {
    execute_new_inner(store, transport, prepared, options, true)
}

fn execute_new_inner(
    store: &Store,
    transport: &dyn CommandTransport,
    prepared: &PreparedDraftNew,
    options: &SyncOptions,
    restore_known_body_type: bool,
) -> Result<DraftNewOutcome> {
    let import_projection = prepared.import_projection.as_ref();
    let redaction_mail = OutgoingMail {
        from: prepared.from.clone(),
        to: prepared.to.clone(),
        cc: prepared.cc.clone(),
        bcc: prepared.redaction_bcc.clone(),
        subject: prepared.subject.clone(),
        body: import_projection
            .and_then(|projection| projection.body_text.clone())
            .unwrap_or_else(|| prepared.body.clone()),
        html: prepared.html,
        attachments: Vec::new(),
        in_reply_to: prepared.in_reply_to.clone(),
        references: prepared.references.clone(),
    };
    let redaction_bodies = import_projection
        .map(|projection| projection.redaction_bodies.as_slice())
        .unwrap_or(&[]);
    let redact = |err: Error| redact_draft_error(err, &redaction_mail, redaction_bodies);
    let operation = if import_projection.is_some() {
        "draft import"
    } else {
        "draft new"
    };
    let projection_html = import_projection
        .map(|projection| projection.body_is_html)
        .unwrap_or(prepared.html);
    let add = post_draft_add(
        store,
        transport,
        &prepared.folder,
        options,
        &prepared.mime,
        &redact,
    )?;
    let partial_new = |warning: String| DraftNewOutcome {
        message_id: None,
        server_id: add.server_id.clone(),
        folder: prepared.folder.name.clone(),
        folder_server_id: prepared.folder.server_id.clone(),
        subject: prepared.subject.clone(),
        body_is_html: projection_html,
        attachments: attachment_infos_from_mime(&prepared.attachments),
        sync_key: Some(add.sync_key.clone()),
        warning: Some(warning),
    };
    // 远端 Add 已成功：此后的本地读取/冲突检查失败都不能返回 Err（否则脚本重试会重复建草稿）。
    match store.get_message_by_server_id(prepared.folder.id, &add.server_id) {
        Ok(Some(_)) => {
            return Ok(partial_new(format!(
                "draft {} was created on server, but the returned ServerId already exists locally; \
                 refusing to overwrite the local draft. Do not retry `{operation}` (it would create another draft). \
                 Run `eas-cli sync -f 草稿箱` first to reconcile local state; if a local row is stale, purge it with \
                 `eas-cli draft delete {} --id --local` after confirming the remote draft.",
                add.server_id, add.server_id
            )));
        }
        Err(err) => {
            return Ok(partial_new(format!(
                "draft {} was created on server, but checking local rows failed: {err}; the local row was not written. \
                 Do not retry `{operation}` (it would create another draft). Run `eas-cli sync -f 草稿箱` to import the draft \
                 and its attachment metadata; if a stale local row needs cleanup, use `--local` recovery \
                 (`eas-cli draft delete {} --id --local`).",
                add.server_id, add.server_id
            )));
        }
        Ok(None) => {}
    }
    let new_message = if let Some(projection) = import_projection {
        import_projection_message(prepared, &add.server_id, projection)
    } else {
        fallback_new_message(&FallbackDraft {
            server_id: &add.server_id,
            from: &prepared.from,
            to: &prepared.to,
            cc: &prepared.cc,
            subject: &prepared.subject,
            body: &prepared.body,
            html: prepared.html,
            has_attachments: !prepared.attachments.is_empty(),
        })
    };
    let body_html = if import_projection.is_some() {
        None
    } else {
        prepared.html.then_some(prepared.body.as_str())
    };
    let references_header =
        (!prepared.references.is_empty()).then(|| prepared.references.join(" "));
    let fallback_id = match store.apply_draft_insert_with_headers(
        prepared.folder.id,
        &add.sync_key,
        &new_message,
        projection_html,
        body_html,
        prepared.in_reply_to.as_deref(),
        references_header.as_deref(),
    ) {
        Ok(id) => id,
        Err(err) => {
            // 远端 Add 已成功：保留远端结果并退出 0，避免脚本重试造成重复草稿。
            return Ok(DraftNewOutcome {
                message_id: None,
                server_id: add.server_id.clone(),
                folder: prepared.folder.name.clone(),
                folder_server_id: prepared.folder.server_id.clone(),
                subject: prepared.subject.clone(),
                body_is_html: projection_html,
                attachments: attachment_infos_from_mime(&prepared.attachments),
                sync_key: Some(add.sync_key.clone()),
                warning: Some(format!(
                    "draft {} was created on server, but saving it locally failed: {err}; the local row was not written. \
                     Do not retry `{operation}` (it would create another draft). Run `eas-cli sync -f 草稿箱` to import the draft and its attachment metadata, then verify attachments before sending.",
                    add.server_id
                )),
            });
        }
    };

    let readback_warning =
        readback_draft_folder(store, transport, &prepared.folder, options).map(|warning| {
            match warning {
                DraftReadbackWarning::MaxPages => DRAFT_READBACK_MAX_PAGES_WARNING.to_string(),
                DraftReadbackWarning::Failed(err) => {
                    let redacted = redact(err).to_string();
                    draft_readback_failure_warning(&redacted)
                }
            }
        });
    // 读回增量 Sync 会以 Add 事件返回新草稿并携带 body，触发 B1 清空
    // body_is_html/HTML 缓存；在读取最终本地行前恢复本次请求已知的原生类型。
    let body_type_warning = if restore_known_body_type {
        match restore_draft_body_is_html(
            store,
            prepared.folder.id,
            prepared.folder.account_id,
            &add.server_id,
            prepared.html,
        ) {
            Ok(()) => None,
            Err(detail) => Some(format!(
                "draft {} was created on server (local insert id {}) but restoring its native body type (body_is_html={}) locally failed: {detail}; the local row may have a stale type marker. Do not retry `{operation}` (it would create another draft). Run `eas-cli sync -f 草稿箱` to refresh local state; if a local row needs cleanup, use `--local` recovery (`eas-cli draft delete {} --id --local`).",
                add.server_id, fallback_id, prepared.html, add.server_id
            )),
        }
    } else {
        None
    };
    let (stored, stored_read_warning) =
        match store.get_message_by_server_id(prepared.folder.id, &add.server_id) {
            Ok(stored) => (stored, None),
            Err(err) => (
                None,
                Some(format!(
                    "draft {} was created on server and saved locally as id {}, but reading the new local row failed: {err}. \
                     Do not retry `{operation}` (it would create another draft). Run `eas-cli sync -f 草稿箱` to refresh local state; \
                     if a local row needs cleanup, use `--local` recovery (`eas-cli draft delete {} --id --local`) after confirming the remote draft.",
                    add.server_id, fallback_id, add.server_id
                )),
            ),
        };
    let warning = combine_warnings(
        combine_warnings(
            combine_warnings(readback_warning, body_type_warning),
            stored_read_warning,
        ),
        stored.as_ref().and_then(pending_attachment_warning),
    );
    let (message_id, subject, body_is_html, attachments) = match stored.as_ref() {
        Some(message) => (
            Some(message.id),
            message
                .subject
                .clone()
                .unwrap_or_else(|| prepared.subject.clone()),
            message.body_is_html,
            stored_or_request_attachment_infos(Some(message), &prepared.attachments),
        ),
        None => (
            Some(fallback_id),
            prepared.subject.clone(),
            projection_html,
            stored_or_request_attachment_infos(None, &prepared.attachments),
        ),
    };
    let (sync_key, sync_key_warning) = match store.get_sync_key(prepared.folder.id) {
        Ok(key) => (key, None),
        Err(err) => (
            Some(add.sync_key.clone()).filter(|key| !key.is_empty()),
            Some(format!(
                "draft {} was created on server, but reading the local sync key failed: {err}; using the Add response SyncKey. \
                 Do not retry `{operation}` (it would create another draft). Run `eas-cli sync -f 草稿箱` to refresh local state; \
                 if a local row needs cleanup, use `--local` recovery (`eas-cli draft delete {} --id --local`).",
                add.server_id, add.server_id
            )),
        ),
    };
    let warning = combine_warnings(warning, sync_key_warning);
    Ok(DraftNewOutcome {
        message_id,
        server_id: add.server_id,
        folder: prepared.folder.name.clone(),
        folder_server_id: prepared.folder.server_id.clone(),
        subject,
        body_is_html,
        attachments,
        sync_key,
        warning,
    })
}

// ---------------------------------------------------------------------------
// draft import（P13b：原始 EML → Sync Add Body.Type=4；字节保真）
// ---------------------------------------------------------------------------

/// 校验并构造导入草稿计划（只读本地 DB；不联网、不需要凭据）。
///
/// 最终 MIME 原样进入 `AirSyncBase:Body{Type=4, Data}`；本地行元数据（subject/from/to/cc）
/// 从顶层头提取，供部分失败回退与后续展示参考。
pub fn prepare_import(
    store: &Store,
    account_id: i64,
    account_email: &str,
    prepared: eml_import::PreparedRawEml,
) -> Result<PreparedDraftImport> {
    let folder = resolve_drafts_folder(store, account_id)?;
    let subject = eml_import::top_level_subject(&prepared.mime)?;
    let (to, cc) = eml_import::top_level_to_cc_addresses(&prepared.mime)?;
    let redaction_bcc = eml_import::top_level_bcc_redaction_terms(&prepared.mime)?;
    let metadata = eml_import::inspect_raw_mime(&prepared.mime)?;
    let projection = ImportLocalProjection {
        body_text: metadata.body_text,
        body_is_html: metadata.body_is_html,
        has_attachments: !metadata.attachments.is_empty() || metadata.attachments_unknown,
        smime: metadata.smime,
        redaction_bodies: metadata.body_candidates,
    };
    let bytes = prepared.mime.len();
    let from_corrected = prepared.from_corrected;
    let from_original = prepared.from_original.clone();
    let from_final = prepared.from_final.clone();
    let new = PreparedDraftNew {
        folder,
        from: account_email.to_string(),
        to,
        cc,
        subject,
        body: String::new(),
        html: false,
        attachments: Vec::new(),
        in_reply_to: None,
        references: Vec::new(),
        mime: prepared.mime,
        import_projection: Some(projection),
        redaction_bcc,
    };
    Ok(PreparedDraftImport {
        new,
        bytes,
        from_corrected,
        from_original,
        from_final,
    })
}

/// 执行导入草稿的 Sync Add、本地行插入与增量读回。
///
/// Sync Add 非幂等：请求错误/超时不自动重试；网络/协议错误附带「结果可能未知，检查草稿箱」提示。
/// 远端 Add 成功后的本地失败沿用 `draft new` 的 warning 语义（不返回 Err）。
pub fn execute_import(
    store: &Store,
    transport: &dyn CommandTransport,
    prepared: &PreparedDraftImport,
    options: &SyncOptions,
) -> Result<DraftImportOutcome> {
    let outcome = execute_new_inner(store, transport, &prepared.new, options, false)
        .map_err(add_unknown_result_hint)?;
    Ok(DraftImportOutcome {
        message_id: outcome.message_id,
        server_id: outcome.server_id,
        bytes: prepared.bytes,
        from_corrected: prepared.from_corrected,
        from_original: prepared.from_original.clone(),
        from_final: prepared.from_final.clone(),
        warning: outcome.warning,
    })
}

fn add_unknown_result_hint(err: Error) -> Error {
    const HINT: &str = "draft import is not retried automatically; the server result may be unknown, check the Drafts folder before retrying";
    match err {
        Error::Network(message) => Error::Network(format!("{message}; {HINT}")),
        Error::Protocol(message) => Error::Protocol(format!("{message}; {HINT}")),
        other => other,
    }
}

// ---------------------------------------------------------------------------
// draft edit
// ---------------------------------------------------------------------------

/// 校验目标与修改项，读取本地替换附件（不联网、不改本地、不需要凭据）。
pub fn prepare_edit(
    store: &Store,
    account_id: i64,
    from: &str,
    target: &str,
    by_id: bool,
    params: &DraftEditParams,
) -> Result<PreparedDraftEdit> {
    if !params.has_changes() {
        return Err(Error::InvalidInput(
            "draft edit requires at least one change (--to/--cc/--subject/--body/--body-file/--html/--text/--attach/--no-attach)"
                .to_string(),
        ));
    }
    let folder = resolve_drafts_folder(store, account_id)?;
    let resolved = resolve_draft_target(store, account_id, &folder, target, by_id)?;
    let identity = resolved.identity();
    let message = resolved.message;
    ensure_import_projection_ready(&message, "edit")?;
    reject_smime_draft(&message, "edit")?;
    if matches!(params.attachments, DraftAttachmentEdit::Keep) {
        ensure_attachment_metadata_ready(&message, "edit")?;
    }

    let attachments = match &params.attachments {
        DraftAttachmentEdit::Keep => PreparedEditAttachments::Keep,
        DraftAttachmentEdit::Replace(paths) => {
            if paths.is_empty() {
                return Err(Error::InvalidInput(
                    "draft edit --attach requires at least one path; use --no-attach to clear attachments"
                        .to_string(),
                ));
            }
            PreparedEditAttachments::Replace(read_local_attachments(paths)?)
        }
        DraftAttachmentEdit::Clear => PreparedEditAttachments::Clear,
    };

    // 在联网/取密码前校验显式字段与附件名（允许草稿没有收件人）。
    let merged_to = params
        .to
        .clone()
        .unwrap_or_else(|| message.to_addrs.clone());
    let merged_cc = params
        .cc
        .clone()
        .unwrap_or_else(|| message.cc_addrs.clone());
    let merged_subject = params
        .subject
        .clone()
        .unwrap_or_else(|| message.subject.clone().unwrap_or_default());
    let merged_html = params.html.unwrap_or(message.body_is_html);
    let merged_in_reply_to = message.in_reply_to.clone();
    let merged_references = message.references_tokens();
    let skeleton_attachments: Vec<MimeAttachment> = match &attachments {
        PreparedEditAttachments::Keep => message
            .attachments
            .iter()
            .enumerate()
            .map(|(index, attachment)| MimeAttachment {
                file_name: attachment_name(attachment, index),
                content_type: None,
                data: Vec::new(),
                is_inline: attachment.is_inline,
                content_id: attachment.content_id.clone(),
            })
            .collect(),
        PreparedEditAttachments::Replace(items) => items.clone(),
        PreparedEditAttachments::Clear => Vec::new(),
    };
    let skeleton = OutgoingMail {
        from: from.to_string(),
        to: merged_to,
        cc: merged_cc,
        bcc: Vec::new(),
        subject: merged_subject,
        body: String::new(),
        html: merged_html,
        attachments: skeleton_attachments,
        in_reply_to: merged_in_reply_to.clone(),
        references: merged_references.clone(),
    };
    mime::validate_draft_mail(&skeleton)?;

    Ok(PreparedDraftEdit {
        account_id,
        folder,
        identity,
        from: from.to_string(),
        to: params.to.clone(),
        cc: params.cc.clone(),
        subject: params.subject.clone(),
        body: params.body.clone(),
        html: params.html,
        attachments,
    })
}

fn load_existing_attachments(
    store: &Store,
    transport: &dyn CommandTransport,
    account_id: i64,
    message: &StoredMessage,
) -> Result<Vec<MimeAttachment>> {
    let current = store.get_message_exact(&MessageIdentity::new(account_id, message))?;
    let message = current.ok_or_else(|| {
        Error::Config(format!(
            "draft {} changed locally; run `eas-cli sync -f 草稿箱` and retry",
            message.id
        ))
    })?;
    ensure_attachment_metadata_ready(&message, "edit")?;
    let mut attachments = Vec::with_capacity(message.attachments.len());
    for (index, attachment) in message.attachments.iter().enumerate() {
        let data =
            attachments::load_draft_attachment_bytes(transport, attachment).map_err(|err| {
                with_context(
                    err,
                    &format!(
                        "failed to load draft attachment \"{}\"",
                        attachment_name(attachment, index)
                    ),
                )
            })?;
        attachments.push(MimeAttachment {
            file_name: attachment_name(attachment, index),
            content_type: None,
            data,
            is_inline: attachment.is_inline,
            content_id: attachment.content_id.clone(),
        });
    }
    Ok(attachments)
}

/// 执行替换式编辑：Add 新草稿 → Delete 旧草稿；部分失败按 DESIGN 语义返回 Ok。
pub fn execute_edit(
    store: &Store,
    transport: &dyn CommandTransport,
    prepared: &PreparedDraftEdit,
    options: &SyncOptions,
) -> Result<DraftEditOutcome> {
    let refreshed = store
        .get_message_exact(&prepared.identity)?
        .ok_or_else(|| {
            Error::Config(format!(
                "message {} no longer exists or has changed locally; run `eas-cli sync` and retry",
                prepared.identity.message_id
            ))
        })?;
    ensure_import_projection_ready(&refreshed, "edit")?;
    reject_smime_draft(&refreshed, "edit")?;

    // 仅在未提供新正文（或需要沿旧正文保留）时 Fetch 旧正文；显式替换正文时
    // 直接使用新正文与本地原生类型标记，避免旧正文截断阻塞覆盖。
    let content = if prepared.body.is_none() {
        Some(load_draft_content(
            store,
            transport,
            prepared.account_id,
            &refreshed,
        )?)
    } else {
        None
    };

    let merged_to = prepared
        .to
        .clone()
        .unwrap_or_else(|| refreshed.to_addrs.clone());
    let merged_cc = prepared
        .cc
        .clone()
        .unwrap_or_else(|| refreshed.cc_addrs.clone());
    let merged_subject = prepared
        .subject
        .clone()
        .unwrap_or_else(|| refreshed.subject.clone().unwrap_or_default());
    let merged_body = prepared
        .body
        .clone()
        .or_else(|| content.as_ref().map(|value| value.body.clone()))
        .unwrap_or_default();
    let merged_html = prepared.html.unwrap_or_else(|| {
        content
            .as_ref()
            .map(|value| value.is_html)
            .unwrap_or(refreshed.body_is_html)
    });
    let merged_in_reply_to = refreshed.in_reply_to.clone();
    let merged_references = refreshed.references_tokens();

    let attachments = match &prepared.attachments {
        PreparedEditAttachments::Keep => {
            load_existing_attachments(store, transport, prepared.account_id, &refreshed)?
        }
        PreparedEditAttachments::Replace(items) => items.clone(),
        PreparedEditAttachments::Clear => Vec::new(),
    };
    let draft_mail = OutgoingMail {
        from: prepared.from.clone(),
        to: merged_to.clone(),
        cc: merged_cc.clone(),
        bcc: Vec::new(),
        subject: merged_subject.clone(),
        body: merged_body.clone(),
        html: merged_html,
        attachments: attachments.clone(),
        in_reply_to: merged_in_reply_to.clone(),
        references: merged_references.clone(),
    };
    let mime = mime::build_draft_mail(&draft_mail)?;
    let redact = |err: Error| send_service::redact_sensitive_mail_error(err, &draft_mail);

    // Add 失败：旧草稿保持不变，直接报错。
    let add = post_draft_add(store, transport, &prepared.folder, options, &mime, &redact)?;
    // 远端 Add 已成功：任何本地冲突/读取失败都返回 Ok（退出 0），绝不删除旧草稿，
    // 避免脚本重试 `draft edit` 再建一份新草稿。
    let partial_edit = |reason: String| {
        DraftEditOutcome {
        message_id: None,
        server_id: add.server_id.clone(),
        old_server_id: prepared.identity.server_id.clone(),
        old_draft_deleted: false,
        folder: prepared.folder.name.clone(),
        folder_server_id: prepared.folder.server_id.clone(),
        subject: merged_subject.clone(),
        body_is_html: merged_html,
        attachments: attachment_infos_from_mime(&attachments),
        sync_key: Some(add.sync_key.clone()),
        warning: Some(format!(
            "new draft {} was created on server, but {reason}; the old draft {} was not deleted and local rows were preserved. \
             Do not retry `draft edit` (it would create another draft). Run `eas-cli sync -f 草稿箱` first to reconcile local state; \
             if a local row is stale, use `--local` recovery (`eas-cli draft delete {} --id --local`) after confirming remote state.",
            add.server_id, prepared.identity.server_id, prepared.identity.server_id
        )),
        in_reply_to: merged_in_reply_to.clone(),
        references: merged_references.clone(),
    }
    };
    if add.server_id == prepared.identity.server_id {
        return Ok(partial_edit(
            "Sync Add returned a ServerId identical to the old draft; refusing to delete the old draft or overwrite its local row"
                .to_string(),
        ));
    }
    match store.get_message_by_server_id(prepared.folder.id, &add.server_id) {
        Ok(Some(_)) => {
            return Ok(partial_edit(
                "the returned ServerId already exists locally; refusing to delete the old draft or overwrite local rows"
                    .to_string(),
            ));
        }
        Err(err) => {
            return Ok(partial_edit(format!(
                "checking local rows failed: {err}; refusing to delete the old draft or overwrite local rows"
            )));
        }
        Ok(None) => {}
    }

    let new_message = fallback_new_message(&FallbackDraft {
        server_id: &add.server_id,
        from: &prepared.from,
        to: &merged_to,
        cc: &merged_cc,
        subject: &merged_subject,
        body: &merged_body,
        html: merged_html,
        has_attachments: !attachments.is_empty(),
    });
    let body_html = merged_html.then_some(merged_body.as_str());
    let references_header = (!merged_references.is_empty()).then(|| merged_references.join(" "));
    let fallback_id = match store.apply_draft_insert_with_headers(
        prepared.folder.id,
        &add.sync_key,
        &new_message,
        merged_html,
        body_html,
        merged_in_reply_to.as_deref(),
        references_header.as_deref(),
    ) {
        Ok(id) => id,
        Err(err) => {
            // 新草稿已在服务器创建；不删除旧草稿、保留本地旧行，退出 0 并给出恢复命令。
            return Ok(DraftEditOutcome {
                message_id: None,
                server_id: add.server_id.clone(),
                old_server_id: prepared.identity.server_id.clone(),
                old_draft_deleted: false,
                folder: prepared.folder.name.clone(),
                folder_server_id: prepared.folder.server_id.clone(),
                subject: merged_subject.clone(),
                body_is_html: merged_html,
                attachments: attachment_infos_from_mime(&attachments),
                sync_key: Some(add.sync_key.clone()),
                warning: Some(format!(
                    "new draft {} was created on server, but saving it locally failed: {err}; the old draft {} was kept (not deleted) and local rows were preserved. Do not retry `draft edit` (it would create another draft). Run `eas-cli sync -f 草稿箱` to import the new draft, then delete the old draft with `eas-cli draft delete {} --id` if needed.",
                    add.server_id, prepared.identity.server_id, prepared.identity.server_id
                )),
                in_reply_to: merged_in_reply_to.clone(),
                references: merged_references.clone(),
            });
        }
    };

    // Add 成功：立即 Delete 旧 ServerId（失败不重试 Add，保留新旧两行并 warning）。
    let mut old_draft_deleted = false;
    let mut warning: Option<String>;
    let mut final_key = add.sync_key.clone();
    match post_draft_delete(
        store,
        transport,
        &prepared.folder,
        &prepared.identity.server_id,
        options,
        &redact,
    ) {
        Ok(delete) => {
            final_key = delete.sync_key.clone();
            match store.apply_delete_local_update(&prepared.identity, &delete.sync_key, true) {
                Ok(_) => {
                    old_draft_deleted = true;
                    warning = readback_draft_folder(store, transport, &prepared.folder, options)
                        .map(|warning| match warning {
                            DraftReadbackWarning::MaxPages => {
                                DRAFT_READBACK_MAX_PAGES_WARNING.to_string()
                            }
                            DraftReadbackWarning::Failed(err) => {
                                let redacted = redact(err).to_string();
                                draft_readback_failure_warning(&redacted)
                            }
                        });
                }
                Err(err) => {
                    // 服务器旧草稿已删；不再返回错误以免脚本重跑重复 Add。
                    old_draft_deleted = true;
                    let _ = store.invalidate_local_message_body(&prepared.identity);
                    warning = Some(format!(
                        "new draft {} created and old draft {} deleted on server, but removing the old local row failed: {err}; the local row is stale. Run `eas-cli draft delete {} --id --local` to purge it; do not retry `draft edit` or send the old draft.",
                        add.server_id,
                        prepared.identity.server_id,
                        prepared.identity.server_id
                    ));
                }
            }
        }
        Err(err) => {
            let err_text = err.to_string();
            warning = Some(format!(
                "new draft {} was created, but deleting old draft {} failed: {err_text}; \
                 local rows for both drafts were kept. Run `eas-cli draft delete {} --id` to remove the old draft manually; \
                 run `eas-cli sync -f 草稿箱` to refresh local state. Do not retry `draft edit`.",
                add.server_id, prepared.identity.server_id, prepared.identity.server_id
            ));
        }
    }

    // 读回增量 Sync 的 Add 事件带 body 会触发 B1 清空 body_is_html/HTML 缓存；
    // 在读取最终本地行前恢复本次请求已知的原生类型（仅写类型标记，不伪造缓存）。
    if let Err(detail) = restore_draft_body_is_html(
        store,
        prepared.folder.id,
        prepared.account_id,
        &add.server_id,
        merged_html,
    ) {
        warning = combine_warnings(
            warning,
            Some(format!(
                "new draft {} was created on server (local insert id {}) and old draft {} was {}; restoring its native body type (body_is_html={}) locally failed: {detail}; the local row may have a stale type marker. Do not retry `draft edit` (it would create another draft). Run `eas-cli sync -f 草稿箱` to refresh local state; if a local row is stale, use `--local` recovery (`eas-cli draft delete {} --id --local`) after confirming remote state.",
                add.server_id,
                fallback_id,
                prepared.identity.server_id,
                if old_draft_deleted { "deleted" } else { "kept" },
                merged_html,
                prepared.identity.server_id
            )),
        );
    }
    let stored_result = store.get_message_by_server_id(prepared.folder.id, &add.server_id);
    if let Err(err) = &stored_result {
        warning = combine_warnings(
            warning,
            Some(format!(
                "new draft {} was created on server (local insert id {}) and old draft {} was {}; reading the new local row failed: {err}. \
                 Do not retry `draft edit` (it would create another draft). Run `eas-cli sync -f 草稿箱` to refresh local state; \
                 if a local row is stale, use `--local` recovery (`eas-cli draft delete {} --id --local`) after confirming remote state.",
                add.server_id,
                fallback_id,
                prepared.identity.server_id,
                if old_draft_deleted { "deleted" } else { "kept" },
                prepared.identity.server_id
            )),
        );
    }
    let stored = stored_result.ok().flatten();
    warning = combine_warnings(
        warning,
        stored.as_ref().and_then(pending_attachment_warning),
    );
    let fallback_key = Some(final_key).filter(|key| !key.is_empty());
    let (message_id, subject, body_is_html, output_attachments, sync_key) = match stored.as_ref() {
        Some(message) => {
            let sync_key = match store.get_sync_key(prepared.folder.id) {
                Ok(key) => key,
                Err(err) => {
                    warning = combine_warnings(
                        warning,
                        Some(format!(
                            "new draft {} was created on server, but reading the local sync key failed: {err}; using the Sync response key. \
                             Do not retry `draft edit` (it would create another draft). Run `eas-cli sync -f 草稿箱` to refresh local state; \
                             if a local row is stale, use `--local` recovery (`eas-cli draft delete {} --id --local`) after confirming remote state.",
                            add.server_id, prepared.identity.server_id
                        )),
                    );
                    fallback_key
                }
            };
            (
                Some(message.id),
                message
                    .subject
                    .clone()
                    .unwrap_or_else(|| merged_subject.clone()),
                message.body_is_html,
                stored_or_request_attachment_infos(Some(message), &attachments),
                sync_key,
            )
        }
        None => (
            Some(fallback_id),
            merged_subject.clone(),
            merged_html,
            stored_or_request_attachment_infos(None, &attachments),
            fallback_key,
        ),
    };
    Ok(DraftEditOutcome {
        message_id,
        server_id: add.server_id,
        old_server_id: prepared.identity.server_id.clone(),
        old_draft_deleted,
        folder: prepared.folder.name.clone(),
        folder_server_id: prepared.folder.server_id.clone(),
        subject,
        body_is_html,
        attachments: output_attachments,
        sync_key,
        warning,
        in_reply_to: merged_in_reply_to,
        references: merged_references,
    })
}

// ---------------------------------------------------------------------------
// draft send
// ---------------------------------------------------------------------------

/// 解析并校验发送草稿所需本地信息（不联网、不取密码、不读 pfx/证书、不 Fetch）。
pub fn prepare_send(
    store: &Store,
    account_id: i64,
    from: &str,
    target: &str,
    by_id: bool,
    bcc: Vec<String>,
) -> Result<DraftSendPlan> {
    let folder = resolve_drafts_folder(store, account_id)?;
    let resolved = resolve_draft_target(store, account_id, &folder, target, by_id)?;
    let identity = resolved.identity();
    let message = resolved.message;
    ensure_import_projection_ready(&message, "send")?;
    reject_smime_draft(&message, "send")?;
    ensure_attachment_metadata_ready(&message, "send")?;
    if message.to_addrs.is_empty() && message.cc_addrs.is_empty() && bcc.is_empty() {
        return Err(Error::InvalidInput(
            "draft send requires at least one recipient (To/Cc/--bcc)".to_string(),
        ));
    }
    let skeleton = OutgoingMail {
        from: from.to_string(),
        to: message.to_addrs.clone(),
        cc: message.cc_addrs.clone(),
        bcc: bcc.clone(),
        subject: message.subject.clone().unwrap_or_default(),
        body: String::new(),
        html: message.body_is_html,
        attachments: Vec::new(),
        in_reply_to: message.in_reply_to.clone(),
        references: message.references_tokens(),
    };
    mime::validate_outgoing_mail(&skeleton)?;
    Ok(DraftSendPlan {
        account_id,
        folder,
        identity,
        message,
        from: from.to_string(),
        bcc,
    })
}

/// 发送草稿并尝试永久删除草稿。
///
/// - 正文/附件读取或 SendMail 失败：返回错误，草稿保留；
/// - SendMail 成功但删草稿失败：返回 `Ok`（`sent=true, draft_deleted=false` + warning），
///   不重试 SendMail，保留本地草稿行。
#[allow(clippy::too_many_arguments)]
pub fn execute_send(
    store: &Store,
    command_transport: &dyn CommandTransport,
    raw_transport: &dyn RawMailTransport,
    runner: &dyn CommandRunner,
    plan: &DraftSendPlan,
    mode: SignMode,
    smime_config: &SmimeConfig,
    pfx_pass_override: Option<&str>,
    now: DateTime<Utc>,
    save_in_sent_items: bool,
    options: &SyncOptions,
) -> Result<DraftSendOutcome> {
    let message = store
        .get_message_exact(&plan.identity)?
        .ok_or_else(|| {
            Error::Config(format!(
                "draft {} no longer exists or has changed locally; run `eas-cli sync -f 草稿箱` and retry",
                plan.identity.message_id
            ))
        })?;
    ensure_import_projection_ready(&message, "send")?;
    reject_smime_draft(&message, "send")?;
    ensure_attachment_metadata_ready(&message, "send")?;
    let content = load_draft_content(store, command_transport, plan.account_id, &message)?;

    let mut attachments = Vec::with_capacity(message.attachments.len());
    for (index, attachment) in message.attachments.iter().enumerate() {
        let data = attachments::load_draft_attachment_bytes(command_transport, attachment)
            .map_err(|err| {
                with_context(
                    err,
                    &format!(
                        "failed to load draft attachment \"{}\"",
                        attachment_name(attachment, index)
                    ),
                )
            })?;
        attachments.push(MimeAttachment {
            file_name: attachment_name(attachment, index),
            content_type: None,
            data,
            is_inline: attachment.is_inline,
            content_id: attachment.content_id.clone(),
        });
    }

    let mail = OutgoingMail {
        from: plan.from.clone(),
        to: message.to_addrs.clone(),
        cc: message.cc_addrs.clone(),
        bcc: plan.bcc.clone(),
        subject: message.subject.clone().unwrap_or_default(),
        body: content.body,
        html: content.is_html,
        attachments,
        in_reply_to: message.in_reply_to.clone(),
        references: message.references_tokens(),
    };
    if mail.to.is_empty() && mail.cc.is_empty() && mail.bcc.is_empty() {
        return Err(Error::InvalidInput(
            "draft send requires at least one recipient (To/Cc/--bcc)".to_string(),
        ));
    }

    // SendMail 非幂等、不重试；失败直接返回错误，保留草稿。
    let prepared = send_service::send_secure_mail(
        command_transport,
        raw_transport,
        store,
        runner,
        &mail,
        mode,
        smime_config,
        pfx_pass_override,
        now,
        save_in_sent_items,
    )?;
    let redact = |err: Error| send_service::redact_sensitive_mail_error(err, &mail);

    let (draft_deleted, local_removed, sync_key, warning) = match post_draft_delete(
        store,
        command_transport,
        &plan.folder,
        &plan.identity.server_id,
        options,
        &redact,
    ) {
        Ok(delete) => {
            let sync_key = Some(delete.sync_key.clone());
            match store.apply_delete_local_update(&plan.identity, &delete.sync_key, true) {
                Ok(_) => (true, true, sync_key, None),
                Err(err) => {
                    // 服务器草稿已删；清缓存防止残留本地行再次发送；退出码仍为 0。
                    let _ = store.invalidate_local_message_body(&plan.identity);
                    let err_text = send_service::redact_sensitive_text(&err.to_string(), &mail);
                    let warning = format!(
                        "message was sent and the draft was deleted on server, but removing the local draft row failed: {err_text}; the local row is now stale and its cached body was invalidated. Do not re-run `draft send` (it would send the message again). Run `eas-cli draft delete {} --id --local` to purge the stale local row.",
                        plan.identity.server_id
                    );
                    (true, false, sync_key, Some(warning))
                }
            }
        }
        Err(err) => {
            let err_text = err.to_string();
            (
                false,
                false,
                None,
                Some(format!(
                    "message was sent, but deleting the draft failed: {err_text}; the local draft row was kept. \
                     Refresh with `eas-cli sync -f 草稿箱` and run `eas-cli draft delete {} --id` manually; \
                     do not re-run `draft send` (it would send the message again).",
                    plan.identity.server_id
                )),
            )
        }
    };

    let output_attachments: Vec<DraftAttachmentInfo> = prepared
        .mail
        .attachments
        .iter()
        .map(|attachment| DraftAttachmentInfo {
            name: attachment.file_name.clone(),
            size: Some(attachment.data.len().min(u32::MAX as usize) as u32),
        })
        .collect();
    Ok(DraftSendOutcome {
        message_id: plan.identity.message_id,
        server_id: plan.identity.server_id.clone(),
        folder: plan.folder.name.clone(),
        folder_server_id: plan.folder.server_id.clone(),
        to: prepared.mail.to.clone(),
        cc: prepared.mail.cc.clone(),
        bcc_count: prepared.mail.bcc.len(),
        subject: prepared.mail.subject.clone(),
        body_is_html: prepared.mail.html,
        attachments: output_attachments,
        mode: if mode == SignMode::Plain {
            None
        } else {
            Some(mode.as_str().to_string())
        },
        sent: true,
        draft_deleted,
        local_removed,
        sync_key,
        warning,
        in_reply_to: message.in_reply_to.clone(),
        references: message.references_tokens(),
    })
}

// ---------------------------------------------------------------------------
// draft delete
// ---------------------------------------------------------------------------

/// 解析删除目标（不联网、不需要凭据）。
pub fn prepare_delete(
    store: &Store,
    account_id: i64,
    target: &str,
    by_id: bool,
) -> Result<PreparedDraftDelete> {
    let folder = resolve_drafts_folder(store, account_id)?;
    let resolved = resolve_draft_target(store, account_id, &folder, target, by_id)?;
    let identity = resolved.identity();
    Ok(PreparedDraftDelete { folder, identity })
}

fn passthrough_error(err: Error) -> Error {
    err
}

/// 执行 Sync Delete（`DeletesAsMoves=0`）永久删除并清理本地行/附件。
pub fn execute_delete(
    store: &Store,
    transport: &dyn CommandTransport,
    prepared: &PreparedDraftDelete,
    options: &SyncOptions,
) -> Result<DraftDeleteOutcome> {
    let delete = post_draft_delete(
        store,
        transport,
        &prepared.folder,
        &prepared.identity.server_id,
        options,
        &passthrough_error,
    )?;
    let (local_removed, warning) = match store.apply_delete_local_update(
        &prepared.identity,
        &delete.sync_key,
        true,
    ) {
        Ok(_) => (true, None),
        Err(err) => {
            let _ = store.invalidate_local_message_body(&prepared.identity);
            (
                    false,
                    Some(format!(
                        "draft {} was deleted on server, but removing the local draft row failed: {err}; the local row is stale and its cached body was invalidated. Do not send or retry `draft delete` against the server; run `eas-cli draft delete {} --id --local` to purge the local row.",
                        prepared.identity.server_id, prepared.identity.server_id
                    )),
                )
        }
    };
    Ok(DraftDeleteOutcome {
        message_id: prepared.identity.message_id,
        server_id: prepared.identity.server_id.clone(),
        folder: prepared.folder.name.clone(),
        folder_server_id: prepared.folder.server_id.clone(),
        sync_key: Some(delete.sync_key),
        deleted: true,
        local_removed,
        warning,
    })
}

/// 显式恢复：仅清理本地草稿行（不访问服务器、不更新 SyncKey）。
pub fn execute_delete_local_only(
    store: &Store,
    prepared: &PreparedDraftDelete,
) -> Result<DraftDeleteOutcome> {
    if !store.purge_local_message(&prepared.identity)? {
        return Err(Error::Config(format!(
            "local draft row {} no longer exists or has changed; run `eas-cli sync -f 草稿箱` and retry",
            prepared.identity.message_id
        )));
    }
    Ok(DraftDeleteOutcome {
        message_id: prepared.identity.message_id,
        server_id: prepared.identity.server_id.clone(),
        folder: prepared.folder.name.clone(),
        folder_server_id: prepared.folder.server_id.clone(),
        sync_key: None,
        deleted: false,
        local_removed: true,
        warning: Some(format!(
            "removed local draft row {} without contacting the server; the remote draft may still exist",
            prepared.identity.server_id
        )),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::SmimeConfig;
    use crate::eas::models::Folder;
    use crate::smime::SystemRunner;
    use crate::store::NewAttachment;
    use crate::wbxml::{self, encode, tokens, WbxmlNode};
    use base64::Engine;
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicU64, Ordering};

    const PAGE_AS: u8 = tokens::PAGE_AIRSYNC;
    const PAGE_EMAIL: u8 = tokens::PAGE_EMAIL;
    const PAGE_ASB: u8 = tokens::PAGE_AIRSYNC_BASE;
    const PAGE_IO: u8 = tokens::PAGE_ITEM_OPERATIONS;

    const STATUS3_RESPONSE_FIXTURE: &[u8] =
        include_bytes!("../../tests/fixtures/draft_collection_status3_response.wbxml");

    enum MockReply {
        Ok(Vec<u8>),
        Err(String),
        AuthErr(String),
        AddEcho {
            collection_id: String,
            server_id: String,
            sync_key: String,
            status: u8,
        },
        DeleteEcho {
            collection_id: String,
            server_id: String,
            sync_key: String,
            status: u8,
        },
    }

    struct MockTransport {
        replies: RefCell<VecDeque<MockReply>>,
        requests: RefCell<Vec<(String, Vec<u8>, bool)>>,
        sent: RefCell<Vec<(Vec<u8>, bool)>>,
        send_fail: Cell<bool>,
        send_error: RefCell<Option<String>>,
    }

    impl MockTransport {
        fn new(replies: Vec<MockReply>) -> Self {
            Self {
                replies: RefCell::new(VecDeque::from(replies)),
                requests: RefCell::new(Vec::new()),
                sent: RefCell::new(Vec::new()),
                send_fail: Cell::new(false),
                send_error: RefCell::new(None),
            }
        }

        fn failing_send_with_echo(replies: Vec<MockReply>, message: &str) -> Self {
            let transport = Self::new(replies);
            *transport.send_error.borrow_mut() = Some(message.to_string());
            transport
        }

        fn failing_send(replies: Vec<MockReply>) -> Self {
            let transport = Self::new(replies);
            transport.send_fail.set(true);
            transport
        }

        fn sync_requests(&self) -> Vec<(Vec<u8>, bool)> {
            self.requests
                .borrow()
                .iter()
                .filter(|(cmd, _, _)| cmd == "Sync")
                .map(|(_, body, idempotent)| (body.clone(), *idempotent))
                .collect()
        }

        fn item_ops_requests(&self) -> Vec<Vec<u8>> {
            self.requests
                .borrow()
                .iter()
                .filter(|(cmd, _, _)| cmd == "ItemOperations")
                .map(|(_, body, _)| body.clone())
                .collect()
        }

        fn sent_mail(&self) -> Vec<(Vec<u8>, bool)> {
            self.sent.borrow().clone()
        }
    }

    impl CommandTransport for MockTransport {
        fn post(&self, cmd: &str, body: &[u8], idempotent: bool) -> Result<Vec<u8>> {
            self.requests
                .borrow_mut()
                .push((cmd.to_string(), body.to_vec(), idempotent));
            let reply =
                self.replies.borrow_mut().pop_front().ok_or_else(|| {
                    Error::Network(format!("mock transport exhausted before {cmd}"))
                })?;
            match reply {
                MockReply::Ok(bytes) => Ok(bytes),
                MockReply::Err(message) => Err(Error::Network(message)),
                MockReply::AuthErr(message) => Err(Error::Auth(message)),
                MockReply::AddEcho {
                    collection_id,
                    server_id,
                    sync_key,
                    status,
                } => {
                    let client_id = request_add_client_id(body);
                    Ok(add_response_for(
                        &collection_id,
                        client_id.as_deref(),
                        &server_id,
                        status,
                        &sync_key,
                    ))
                }
                MockReply::DeleteEcho {
                    collection_id,
                    server_id,
                    sync_key,
                    status,
                } => Ok(delete_response_for(
                    &collection_id,
                    &server_id,
                    status,
                    &sync_key,
                )),
            }
        }
    }

    impl RawMailTransport for MockTransport {
        fn send_mail(&self, raw_mime: &[u8], save_in_sent_items: bool) -> Result<()> {
            self.sent
                .borrow_mut()
                .push((raw_mime.to_vec(), save_in_sent_items));
            if let Some(message) = self.send_error.borrow().clone() {
                return Err(Error::Network(message));
            }
            if self.send_fail.get() {
                return Err(Error::Network("mock SendMail failure".to_string()));
            }
            Ok(())
        }
    }

    fn configure_reply(replies: Vec<MockReply>) -> MockTransport {
        MockTransport::new(replies)
    }

    fn add_echo_for(collection_id: &str, server_id: &str, sync_key: &str, status: u8) -> MockReply {
        MockReply::AddEcho {
            collection_id: collection_id.to_string(),
            server_id: server_id.to_string(),
            sync_key: sync_key.to_string(),
            status,
        }
    }

    fn add_echo(server_id: &str, sync_key: &str, status: u8) -> MockReply {
        add_echo_for("2", server_id, sync_key, status)
    }

    fn delete_echo_for(
        collection_id: &str,
        server_id: &str,
        sync_key: &str,
        status: u8,
    ) -> MockReply {
        MockReply::DeleteEcho {
            collection_id: collection_id.to_string(),
            server_id: server_id.to_string(),
            sync_key: sync_key.to_string(),
            status,
        }
    }

    fn delete_echo(server_id: &str, sync_key: &str, status: u8) -> MockReply {
        delete_echo_for("2", server_id, sync_key, status)
    }

    fn find_node<'a>(node: &'a WbxmlNode, page: u8, name: &str) -> Option<&'a WbxmlNode> {
        if node.page == page && node.name == Some(name) {
            return Some(node);
        }
        node.children
            .iter()
            .find_map(|child| find_node(child, page, name))
    }

    fn contains_page(node: &WbxmlNode, page: u8) -> bool {
        node.page == page || node.children.iter().any(|child| contains_page(child, page))
    }

    fn request_collection_node(body: &[u8]) -> WbxmlNode {
        let nodes = wbxml::decode(body).expect("decode Sync request");
        let root = &nodes[0];
        root.child_named(PAGE_AS, "Collections")
            .and_then(|node| node.child_named(PAGE_AS, "Collection"))
            .expect("Collection in request")
            .clone()
    }

    fn request_sync_key(body: &[u8]) -> String {
        request_collection_node(body)
            .child_named(PAGE_AS, "SyncKey")
            .and_then(WbxmlNode::text_value)
            .expect("SyncKey")
            .to_string()
    }

    fn request_filter_type(body: &[u8]) -> String {
        request_collection_node(body)
            .child_named(PAGE_AS, "Options")
            .and_then(|node| node.child_named(PAGE_AS, "FilterType"))
            .and_then(WbxmlNode::text_value)
            .expect("FilterType")
            .to_string()
    }

    fn request_add_client_id(body: &[u8]) -> Option<String> {
        let nodes = wbxml::decode(body).ok()?;
        let root = nodes.first()?;
        find_node(root, PAGE_AS, "ClientId")
            .and_then(WbxmlNode::text_value)
            .map(str::to_string)
    }

    fn request_add_mime(body: &[u8]) -> String {
        let nodes = wbxml::decode(body).expect("decode Add request");
        let body_node = find_node(&nodes[0], PAGE_ASB, "Body").expect("Body node");
        assert_eq!(
            body_node
                .child_named(PAGE_ASB, "Type")
                .and_then(WbxmlNode::text_value),
            Some("4")
        );
        body_node
            .child_named(PAGE_ASB, "Data")
            .and_then(WbxmlNode::text_value)
            .expect("Body Data")
            .to_string()
    }

    fn request_delete_server_id(body: &[u8]) -> String {
        let nodes = wbxml::decode(body).expect("decode Delete request");
        find_node(&nodes[0], PAGE_AS, "Delete")
            .and_then(|node| node.child_named(PAGE_AS, "ServerId"))
            .and_then(WbxmlNode::text_value)
            .expect("Delete ServerId")
            .to_string()
    }

    fn request_deletes_as_moves(body: &[u8]) -> String {
        request_collection_node(body)
            .child_named(PAGE_AS, "DeletesAsMoves")
            .and_then(WbxmlNode::text_value)
            .expect("DeletesAsMoves")
            .to_string()
    }

    fn collection_status_response(sync_key: &str, status: &str) -> Vec<u8> {
        let collection = WbxmlNode::with_children(
            PAGE_AS,
            "Collection",
            vec![
                WbxmlNode::text(PAGE_AS, "SyncKey", sync_key),
                WbxmlNode::text(PAGE_AS, "CollectionId", "2"),
                WbxmlNode::text(PAGE_AS, "Status", status),
            ],
        );
        let root = WbxmlNode::with_children(
            PAGE_AS,
            "Sync",
            vec![WbxmlNode::with_children(
                PAGE_AS,
                "Collections",
                vec![collection],
            )],
        );
        encode(&root).expect("encode Sync response")
    }

    fn add_response_for(
        collection_id: &str,
        client_id: Option<&str>,
        server_id: &str,
        status: u8,
        sync_key: &str,
    ) -> Vec<u8> {
        let mut add_children = Vec::new();
        if let Some(client_id) = client_id {
            add_children.push(WbxmlNode::text(PAGE_AS, "ClientId", client_id));
        }
        add_children.push(WbxmlNode::text(PAGE_AS, "ServerId", server_id));
        add_children.push(WbxmlNode::text(PAGE_AS, "Status", status.to_string()));
        let responses = WbxmlNode::with_children(
            PAGE_AS,
            "Responses",
            vec![WbxmlNode::with_children(PAGE_AS, "Add", add_children)],
        );
        let collection = WbxmlNode::with_children(
            PAGE_AS,
            "Collection",
            vec![
                WbxmlNode::text(PAGE_AS, "SyncKey", sync_key),
                WbxmlNode::text(PAGE_AS, "CollectionId", collection_id),
                WbxmlNode::text(PAGE_AS, "Status", "1"),
                responses,
            ],
        );
        let root = WbxmlNode::with_children(
            PAGE_AS,
            "Sync",
            vec![WbxmlNode::with_children(
                PAGE_AS,
                "Collections",
                vec![collection],
            )],
        );
        encode(&root).expect("encode Add response")
    }

    fn delete_response_for(
        collection_id: &str,
        server_id: &str,
        status: u8,
        sync_key: &str,
    ) -> Vec<u8> {
        let item = WbxmlNode::with_children(
            PAGE_AS,
            "Delete",
            vec![
                WbxmlNode::text(PAGE_AS, "ServerId", server_id),
                WbxmlNode::text(PAGE_AS, "Status", status.to_string()),
            ],
        );
        let responses = WbxmlNode::with_children(PAGE_AS, "Responses", vec![item]);
        let collection = WbxmlNode::with_children(
            PAGE_AS,
            "Collection",
            vec![
                WbxmlNode::text(PAGE_AS, "SyncKey", sync_key),
                WbxmlNode::text(PAGE_AS, "CollectionId", collection_id),
                WbxmlNode::text(PAGE_AS, "Status", "1"),
                responses,
            ],
        );
        let root = WbxmlNode::with_children(
            PAGE_AS,
            "Sync",
            vec![WbxmlNode::with_children(
                PAGE_AS,
                "Collections",
                vec![collection],
            )],
        );
        encode(&root).expect("encode Delete response")
    }

    fn sync_readback_response(sync_key: &str, commands: Vec<WbxmlNode>) -> Vec<u8> {
        sync_readback_response_for("2", sync_key, commands)
    }

    fn sync_readback_response_for(
        collection_id: &str,
        sync_key: &str,
        commands: Vec<WbxmlNode>,
    ) -> Vec<u8> {
        let mut collection_children = vec![
            WbxmlNode::text(PAGE_AS, "SyncKey", sync_key),
            WbxmlNode::text(PAGE_AS, "CollectionId", collection_id),
            WbxmlNode::text(PAGE_AS, "Status", "1"),
        ];
        if !commands.is_empty() {
            collection_children.push(WbxmlNode::with_children(PAGE_AS, "Commands", commands));
        }
        let root = WbxmlNode::with_children(
            PAGE_AS,
            "Sync",
            vec![WbxmlNode::with_children(
                PAGE_AS,
                "Collections",
                vec![WbxmlNode::with_children(
                    PAGE_AS,
                    "Collection",
                    collection_children,
                )],
            )],
        );
        encode(&root).expect("encode Sync response")
    }

    fn readback_add(
        server_id: &str,
        subject: &str,
        to: &str,
        body: &str,
        attachment: Option<(&str, &str, u32)>,
    ) -> WbxmlNode {
        let mut app_children = vec![
            WbxmlNode::text(PAGE_EMAIL, "Subject", subject),
            WbxmlNode::text(PAGE_EMAIL, "From", "Alice <alice@example.com>"),
            WbxmlNode::text(PAGE_EMAIL, "To", to),
            WbxmlNode::text(PAGE_EMAIL, "DateReceived", "2026-12-23T10:00:00.000Z"),
            WbxmlNode::text(PAGE_EMAIL, "Read", "1"),
            WbxmlNode::text(PAGE_EMAIL, "Importance", "1"),
            WbxmlNode::text(PAGE_EMAIL, "MessageClass", "IPM.Note"),
            WbxmlNode::with_children(
                PAGE_ASB,
                "Body",
                vec![
                    WbxmlNode::text(PAGE_ASB, "Type", "1"),
                    WbxmlNode::text(PAGE_ASB, "Data", body),
                    WbxmlNode::text(PAGE_ASB, "EstimatedDataSize", body.len().to_string()),
                ],
            ),
        ];
        if let Some((name, file_reference, size)) = attachment {
            app_children.push(WbxmlNode::with_children(
                PAGE_ASB,
                "Attachments",
                vec![WbxmlNode::with_children(
                    PAGE_ASB,
                    "Attachment",
                    vec![
                        WbxmlNode::text(PAGE_ASB, "DisplayName", name),
                        WbxmlNode::text(PAGE_ASB, "FileReference", file_reference),
                        WbxmlNode::text(PAGE_ASB, "EstimatedDataSize", size.to_string()),
                        WbxmlNode::text(PAGE_ASB, "IsInline", "0"),
                        WbxmlNode::text(PAGE_ASB, "Method", "1"),
                    ],
                )],
            ));
        }
        WbxmlNode::with_children(
            PAGE_AS,
            "Add",
            vec![
                WbxmlNode::text(PAGE_AS, "ServerId", server_id),
                WbxmlNode::with_children(PAGE_AS, "ApplicationData", app_children),
            ],
        )
    }

    fn fetch_body_response(data: &str, body_type: u8, truncated: bool, status: &str) -> Vec<u8> {
        let body = WbxmlNode::with_children(
            PAGE_ASB,
            "Body",
            vec![
                WbxmlNode::text(PAGE_ASB, "Type", body_type.to_string()),
                WbxmlNode::text(PAGE_ASB, "Data", data),
                WbxmlNode::text(PAGE_ASB, "Truncated", if truncated { "1" } else { "0" }),
                WbxmlNode::text(PAGE_ASB, "EstimatedDataSize", data.len().to_string()),
            ],
        );
        let fetch = WbxmlNode::with_children(
            PAGE_IO,
            "Fetch",
            vec![
                WbxmlNode::text(PAGE_IO, "Status", status),
                WbxmlNode::text(PAGE_AS, "CollectionId", "2"),
                WbxmlNode::text(PAGE_AS, "ServerId", "2:old"),
                WbxmlNode::with_children(PAGE_IO, "Properties", vec![body]),
            ],
        );
        let root = WbxmlNode::with_children(
            PAGE_IO,
            "ItemOperations",
            vec![
                WbxmlNode::text(PAGE_IO, "Status", "1"),
                WbxmlNode::with_children(PAGE_IO, "Response", vec![fetch]),
            ],
        );
        encode(&root).expect("encode Fetch body response")
    }

    fn fetch_body_response_custom(
        data: Option<&str>,
        body_type: Option<&str>,
        truncated: bool,
        status: &str,
    ) -> Vec<u8> {
        let mut body_children = Vec::new();
        if let Some(body_type) = body_type {
            body_children.push(WbxmlNode::text(PAGE_ASB, "Type", body_type));
        }
        if let Some(data) = data {
            body_children.push(WbxmlNode::text(PAGE_ASB, "Data", data));
        }
        body_children.push(WbxmlNode::text(
            PAGE_ASB,
            "Truncated",
            if truncated { "1" } else { "0" },
        ));
        body_children.push(WbxmlNode::text(
            PAGE_ASB,
            "EstimatedDataSize",
            data.map(str::len).unwrap_or(0).to_string(),
        ));
        let body = WbxmlNode::with_children(PAGE_ASB, "Body", body_children);
        let fetch = WbxmlNode::with_children(
            PAGE_IO,
            "Fetch",
            vec![
                WbxmlNode::text(PAGE_IO, "Status", status),
                WbxmlNode::text(PAGE_AS, "CollectionId", "2"),
                WbxmlNode::text(PAGE_AS, "ServerId", "2:old"),
                WbxmlNode::with_children(PAGE_IO, "Properties", vec![body]),
            ],
        );
        let root = WbxmlNode::with_children(
            PAGE_IO,
            "ItemOperations",
            vec![
                WbxmlNode::text(PAGE_IO, "Status", "1"),
                WbxmlNode::with_children(PAGE_IO, "Response", vec![fetch]),
            ],
        );
        encode(&root).expect("encode custom Fetch body response")
    }

    fn bootstrap_response_with(
        top_status: Option<&str>,
        sync_key: Option<&str>,
        collection_id: Option<&str>,
        collection_status: Option<&str>,
    ) -> Vec<u8> {
        let mut collection_children = Vec::new();
        if let Some(key) = sync_key {
            collection_children.push(WbxmlNode::text(PAGE_AS, "SyncKey", key));
        }
        if let Some(id) = collection_id {
            collection_children.push(WbxmlNode::text(PAGE_AS, "CollectionId", id));
        }
        if let Some(status) = collection_status {
            collection_children.push(WbxmlNode::text(PAGE_AS, "Status", status));
        }
        let collection = WbxmlNode::with_children(PAGE_AS, "Collection", collection_children);
        let mut root_children = Vec::new();
        if let Some(status) = top_status {
            root_children.push(WbxmlNode::text(PAGE_AS, "Status", status));
        }
        root_children.push(WbxmlNode::with_children(
            PAGE_AS,
            "Collections",
            vec![collection],
        ));
        encode(&WbxmlNode::with_children(PAGE_AS, "Sync", root_children))
            .expect("encode bootstrap response")
    }

    fn fetch_attachment_response(bytes: &[u8]) -> Vec<u8> {
        let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
        let fetch = WbxmlNode::with_children(
            PAGE_IO,
            "Fetch",
            vec![
                WbxmlNode::text(PAGE_IO, "Status", "1"),
                WbxmlNode::with_children(
                    PAGE_IO,
                    "Properties",
                    vec![WbxmlNode::text(PAGE_IO, "Data", encoded)],
                ),
            ],
        );
        let root = WbxmlNode::with_children(
            PAGE_IO,
            "ItemOperations",
            vec![
                WbxmlNode::text(PAGE_IO, "Status", "1"),
                WbxmlNode::with_children(PAGE_IO, "Response", vec![fetch]),
            ],
        );
        encode(&root).expect("encode Fetch attachment response")
    }

    fn request_fetch_body_type(body: &[u8]) -> String {
        let nodes = wbxml::decode(body).expect("decode Fetch request");
        find_node(&nodes[0], PAGE_ASB, "BodyPreference")
            .and_then(|node| node.child_named(PAGE_ASB, "Type"))
            .and_then(WbxmlNode::text_value)
            .expect("BodyPreference Type")
            .to_string()
    }

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempDb {
        dir: PathBuf,
        path: PathBuf,
    }

    impl TempDb {
        fn new(name: &str) -> Self {
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "eas-cli-service-draft-test-{}-{}-{}",
                std::process::id(),
                id,
                name
            ));
            let _ = fs::remove_dir_all(&dir);
            let path = dir.join("eas.db");
            Self { dir, path }
        }
    }

    impl Drop for TempDb {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn setup_drafts(name: &str, key: Option<&str>) -> (TempDb, Store, i64, StoredFolder) {
        setup_drafts_with_server_id(name, key, "2")
    }

    fn setup_drafts_with_server_id(
        name: &str,
        key: Option<&str>,
        server_id: &str,
    ) -> (TempDb, Store, i64, StoredFolder) {
        let db = TempDb::new(name);
        fs::create_dir_all(&db.dir).unwrap();
        let store = Store::open(&db.path).unwrap();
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
                    server_id: server_id.to_string(),
                    parent_id: "0".to_string(),
                    display_name: "草稿箱".to_string(),
                    folder_type: DRAFT_FOLDER_TYPE,
                }],
            )
            .unwrap();
        let folder = folders.into_iter().next().unwrap();
        if let Some(key) = key {
            store.save_sync_key(folder.id, key).unwrap();
        }
        (db, store, account_id, folder)
    }

    fn default_options() -> SyncOptions {
        SyncOptions {
            folder: None,
            all: false,
            filter_type: 6,
            window_size: 25,
            max_pages: 40,
            truncation_size: eas_sync::DEFAULT_TRUNCATION_SIZE,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn seed_draft(
        store: &Store,
        account_id: i64,
        folder_id: i64,
        server_id: &str,
        subject: &str,
        to: &[&str],
        cc: &[&str],
        body_text: Option<&str>,
        body_state: &str,
        body_is_html: bool,
        body_html: Option<&str>,
        attachments: Vec<NewAttachment>,
    ) -> StoredMessage {
        let message = NewMessage {
            server_id: server_id.to_string(),
            subject: Some(subject.to_string()),
            from_addr: Some("Alice <alice@example.com>".to_string()),
            to_addrs: to.iter().map(|value| value.to_string()).collect(),
            cc_addrs: cc.iter().map(|value| value.to_string()).collect(),
            received_at: Some("2026-12-23T09:00:00Z".to_string()),
            read: true,
            importance: 1,
            message_class: Some("IPM.Note".to_string()),
            body_text: body_text.map(str::to_string),
            body_state: body_state.to_string(),
            has_attachments: !attachments.is_empty(),
            smime: None,
            attachments,
            present: PresentFields::all(),
        };
        let id = store.upsert_message(folder_id, &message).unwrap();
        let stored = store.get_message(id).unwrap().unwrap();
        let identity = MessageIdentity::new(account_id, &stored);
        if body_is_html {
            store.set_message_body_is_html(&identity, true).unwrap();
        }
        if let Some(html) = body_html {
            if !html.is_empty() {
                store
                    .update_message_html(&identity, html, BODY_STATE_FULL)
                    .unwrap();
            }
        }
        store.get_message(id).unwrap().unwrap()
    }

    fn assert_import_guard_blocks_edit_and_send(store: &Store, account_id: i64, id: i64) {
        let edit_err = prepare_edit(
            store,
            account_id,
            "alice@example.com",
            &id.to_string(),
            true,
            &plain_draft_params(Some("edited"), None),
        )
        .expect_err("imported draft must reject edit");
        let edit_text = edit_err.to_string();
        assert!(edit_text.contains("draft edit"), "{edit_text}");
        assert!(edit_text.contains("draft send"), "{edit_text}");
        assert!(edit_text.contains("send --eml"), "{edit_text}");
        assert!(edit_text.contains("export"), "{edit_text}");
        assert!(
            edit_text.contains("`sync` will not clear this protection"),
            "{edit_text}"
        );
        assert!(!edit_text.contains("sync -f 草稿箱"), "{edit_text}");

        let send_err = prepare_send(
            store,
            account_id,
            "alice@example.com",
            &id.to_string(),
            true,
            Vec::new(),
        )
        .expect_err("imported draft must reject send");
        let send_text = send_err.to_string();
        assert!(send_text.contains("draft edit"), "{send_text}");
        assert!(send_text.contains("draft send"), "{send_text}");
        assert!(send_text.contains("send --eml"), "{send_text}");
        assert!(send_text.contains("export"), "{send_text}");
        assert!(
            send_text.contains("`sync` will not clear this protection"),
            "{send_text}"
        );
        assert!(!send_text.contains("sync -f 草稿箱"), "{send_text}");
    }

    fn reply_context_for(
        store: &Store,
        account_id: i64,
        message: &StoredMessage,
    ) -> crate::service::reply::ReplyContext {
        let folder = store.folder_by_id(message.folder_id).unwrap().unwrap();
        crate::service::reply::ReplyContext {
            reply_to_id: message.id,
            original_server_id: message.server_id.clone(),
            original_message_id: message.internet_message_id.clone(),
            in_reply_to: message.internet_message_id.clone(),
            references: message.references_tokens(),
            threading_unavailable: false,
            warnings: Vec::new(),
            resolved_from: Some("alice@example.com".to_string()),
            reply_to_addr: message.reply_to_addr.clone(),
            original_received_at: message.received_at.clone(),
            original_subject: message.subject.clone(),
            original_to: message.to_addrs.clone(),
            original_cc: message.cc_addrs.clone(),
            identity: MessageIdentity::new(account_id, message),
            folder_server_id: folder.server_id,
            original: message.clone(),
        }
    }

    fn plain_draft_params(subject: Option<&str>, body: Option<&str>) -> DraftEditParams {
        DraftEditParams {
            to: None,
            cc: None,
            subject: subject.map(str::to_string),
            body: body.map(str::to_string),
            html: None,
            attachments: DraftAttachmentEdit::Keep,
        }
    }

    fn new_params(
        to: &[&str],
        cc: &[&str],
        subject: &str,
        body: &str,
        html: bool,
        attachments: Vec<PathBuf>,
    ) -> DraftNewParams {
        DraftNewParams {
            to: to.iter().map(|value| value.to_string()).collect(),
            cc: cc.iter().map(|value| value.to_string()).collect(),
            subject: subject.to_string(),
            body: body.to_string(),
            html,
            attachments,
            in_reply_to: None,
            references: Vec::new(),
        }
    }

    fn assert_no_secret(err: &Error, secret: &str) {
        assert!(
            !err.to_string().contains(secret),
            "error must not contain secret/body: {err}"
        );
    }

    #[test]
    fn new_bootstraps_missing_sync_key_then_adds_reads_back_and_saves_local_row() {
        let (db, store, account_id, folder) = setup_drafts("new_success", None);
        let attachment_path = db.dir.join("note.txt");
        fs::write(&attachment_path, b"abc").unwrap();
        let params = new_params(
            &["bob@example.com"],
            &["carol@example.com"],
            "hi draft",
            "hello body",
            false,
            vec![attachment_path],
        );
        let prepared =
            prepare_new(&store, account_id, "alice@example.com", &params).expect("prepare new");
        let mime = String::from_utf8(prepared.mime.clone()).unwrap();
        assert!(mime.contains("From: <alice@example.com>"));
        assert!(mime.contains("Subject: hi draft"));
        assert!(mime.contains("Content-Type: multipart/mixed"));
        assert!(mime.contains("note.txt"));
        assert!(!mime.contains("Bcc:"));

        let readback = sync_readback_response(
            "201",
            vec![readback_add(
                "2:new",
                "hi draft normalized",
                "bob@example.com",
                "hello body",
                Some(("note.txt", "2:new:1", 3)),
            )],
        );
        let transport = configure_reply(vec![
            MockReply::Ok(collection_status_response("200", "1")),
            add_echo("2:new", "200", 1),
            MockReply::Ok(readback),
        ]);
        let outcome =
            execute_new(&store, &transport, &prepared, &default_options()).expect("execute new");

        assert_eq!(outcome.server_id, "2:new");
        assert_eq!(outcome.folder, "草稿箱");
        assert_eq!(outcome.subject, "hi draft normalized");
        assert!(!outcome.body_is_html);
        assert!(outcome.warning.is_none(), "{:?}", outcome.warning);
        assert_eq!(outcome.attachments.len(), 1);
        assert_eq!(outcome.attachments[0].name, "note.txt");
        assert_eq!(outcome.attachments[0].size, Some(3));

        let requests = transport.sync_requests();
        assert_eq!(requests.len(), 3);
        assert_eq!(request_sync_key(&requests[0].0), "0");
        assert_eq!(request_filter_type(&requests[0].0), "0");
        assert!(requests[0].1, "bootstrap Sync must be idempotent");
        assert_eq!(request_sync_key(&requests[1].0), "200");
        assert!(!requests[1].1, "Add must not be retried");
        let add_nodes = wbxml::decode(&requests[1].0).unwrap();
        assert!(!contains_page(&add_nodes[0], PAGE_EMAIL));
        let add_collection = request_collection_node(&requests[1].0);
        assert_eq!(
            add_collection
                .child_named(PAGE_AS, "DeletesAsMoves")
                .and_then(WbxmlNode::text_value),
            Some("0")
        );
        assert_eq!(
            add_collection
                .child_named(PAGE_AS, "GetChanges")
                .and_then(WbxmlNode::text_value),
            Some("0")
        );
        assert_eq!(request_filter_type(&requests[2].0), "0");
        assert_eq!(request_sync_key(&requests[2].0), "200");

        assert_eq!(
            store.get_sync_key(folder.id).unwrap().as_deref(),
            Some("201")
        );
        let stored = store
            .get_message_by_server_id(folder.id, "2:new")
            .unwrap()
            .expect("local draft row");
        assert_eq!(stored.subject.as_deref(), Some("hi draft normalized"));
        assert_eq!(stored.body_text.as_deref(), Some("hello body"));
        assert_eq!(stored.attachments.len(), 1);
        assert_eq!(stored.attachments[0].file_reference, "2:new:1");
        assert!(!stored.body_is_html);
    }

    #[test]
    fn new_bootstrap_failure_leaves_local_unchanged_and_does_not_add() {
        let (_db, store, account_id, folder) = setup_drafts("new_bootstrap_fail", None);
        let params = new_params(&["bob@example.com"], &[], "s", "b", false, Vec::new());
        let prepared =
            prepare_new(&store, account_id, "alice@example.com", &params).expect("prepare");
        let transport = MockTransport::new(vec![MockReply::Err("bootstrap down".to_string())]);
        let err = execute_new(&store, &transport, &prepared, &default_options())
            .expect_err("bootstrap should fail");
        assert!(err.to_string().contains("bootstrap"), "{err}");
        assert_eq!(transport.sync_requests().len(), 1);
        assert!(store.get_sync_key(folder.id).unwrap().is_none());
        assert_eq!(store.message_count(folder.id).unwrap(), 0);
    }

    #[test]
    fn new_add_failure_does_not_write_local_and_is_not_retried() {
        let (_db, store, account_id, folder) = setup_drafts("new_add_fail", Some("10"));
        let params = new_params(
            &["bob@example.com"],
            &[],
            "s",
            "secret body",
            false,
            Vec::new(),
        );
        let prepared =
            prepare_new(&store, account_id, "alice@example.com", &params).expect("prepare");
        let transport = MockTransport::new(vec![add_echo("2:ignored", "10", 5)]);
        let err = execute_new(&store, &transport, &prepared, &default_options())
            .expect_err("Add failure should error");
        assert!(matches!(err, Error::Protocol(_)), "got {err:?}");
        assert_no_secret(&err, "secret body");
        let sync = transport.sync_requests();
        assert_eq!(sync.len(), 1);
        assert!(!sync[0].1);
        assert_eq!(store.message_count(folder.id).unwrap(), 0);
        assert_eq!(
            store.get_sync_key(folder.id).unwrap().as_deref(),
            Some("10")
        );
    }

    #[test]
    fn add_invalid_sync_key_status3_errors_directly_and_never_replays_add() {
        let (_db, store, account_id, folder) = setup_drafts("new_status3", Some("10"));
        let params = new_params(&["bob@example.com"], &[], "s", "b", false, Vec::new());
        let prepared =
            prepare_new(&store, account_id, "alice@example.com", &params).expect("prepare");
        let transport = MockTransport::new(vec![MockReply::Ok(STATUS3_RESPONSE_FIXTURE.to_vec())]);
        let err = execute_new(&store, &transport, &prepared, &default_options())
            .expect_err("status 3 should fail");
        let message = err.to_string();
        assert!(message.contains("SyncKey is invalid"), "{message}");
        assert!(message.contains("sync -f 草稿箱"), "{message}");
        let sync = transport.sync_requests();
        assert_eq!(sync.len(), 1, "must not replay Add after status 3");
        assert!(!sync[0].1);
        assert_eq!(store.message_count(folder.id).unwrap(), 0);
        assert_eq!(
            store.get_sync_key(folder.id).unwrap().as_deref(),
            Some("10")
        );
    }

    #[test]
    fn new_readback_failure_keeps_created_draft_and_warns_without_retrying_add() {
        let (_db, store, account_id, folder) = setup_drafts("new_readback_fail", Some("10"));
        let params = new_params(
            &["bob@example.com"],
            &[],
            "subject",
            "secret body",
            false,
            Vec::new(),
        );
        let prepared =
            prepare_new(&store, account_id, "alice@example.com", &params).expect("prepare");
        let transport = MockTransport::new(vec![
            add_echo("2:new", "10", 1),
            MockReply::Err("readback network down echoed secret body".to_string()),
        ]);
        let outcome =
            execute_new(&store, &transport, &prepared, &default_options()).expect("created");
        assert_eq!(outcome.server_id, "2:new");
        let warning = outcome.warning.expect("warning");
        assert!(warning.contains("sync -f 草稿箱"), "{warning}");
        assert!(warning.contains("[redacted]"), "{warning}");
        assert_no_secret(&Error::Protocol(warning), "secret body");
        let sync = transport.sync_requests();
        assert_eq!(sync.len(), 2);
        assert!(!sync[0].1);
        let stored = store
            .get_message_by_server_id(folder.id, "2:new")
            .unwrap()
            .expect("fallback row");
        assert_eq!(stored.subject.as_deref(), Some("subject"));
        assert_eq!(stored.body_text.as_deref(), Some("secret body"));
        assert_eq!(
            store.get_sync_key(folder.id).unwrap().as_deref(),
            Some("10")
        );
    }

    #[test]
    fn import_add_request_carries_final_mime_bytes_and_reports_from_fields() {
        let (_db, store, account_id, folder) = setup_drafts("import_success", Some("10"));
        let raw = concat!(
            "From: Bob\r\n",
            "  <bob@example.com>\r\n",
            "To: bob@example.com\r\n",
            "Cc: carol@example.com\r\n",
            "Bcc: hidden@example.com\r\n",
            "Subject: imported subject\r\n",
            "Date: Mon, 24 Dec 2026 00:00:00 +0000\r\n",
            "Message-ID: <import-1@example.com>\r\n",
            "\r\n",
            "import body\r\n"
        )
        .as_bytes()
        .to_vec();
        let prepared_eml =
            eml_import::prepare_raw_eml(&raw, "alice@example.com", true).expect("prepare eml");
        assert!(prepared_eml.from_corrected);
        let expected_mime = String::from_utf8(prepared_eml.mime.clone()).unwrap();
        let prepared = prepare_import(&store, account_id, "alice@example.com", prepared_eml)
            .expect("prepare import");
        let transport = configure_reply(vec![
            add_echo("2:imp", "10", 1),
            MockReply::Ok(sync_readback_response("201", Vec::new())),
        ]);
        let outcome = execute_import(&store, &transport, &prepared, &default_options())
            .expect("execute import");
        assert_eq!(outcome.server_id, "2:imp");
        assert_eq!(outcome.bytes, expected_mime.len());
        assert!(outcome.from_corrected);
        assert_eq!(outcome.from_original.as_deref(), Some("bob@example.com"));
        assert_eq!(outcome.from_final, "alice@example.com");
        assert!(outcome.warning.is_none(), "{:?}", outcome.warning);
        assert!(outcome.message_id.is_some());

        let sync = transport.sync_requests();
        assert_eq!(sync.len(), 2);
        assert!(!sync[0].1, "Add must not be retried");
        let added_mime = request_add_mime(&sync[0].0);
        assert_eq!(added_mime, expected_mime);
        assert!(added_mime.contains("From: alice@example.com\r\n"));
        assert!(added_mime.contains("Bcc: hidden@example.com\r\n"));
        assert!(added_mime.contains("import body\r\n"));
        assert!(added_mime.contains("Message-ID: <import-1@example.com>\r\n"));

        let stored = store
            .get_message_by_server_id(folder.id, "2:imp")
            .unwrap()
            .expect("local imported draft row");
        assert_eq!(stored.subject.as_deref(), Some("imported subject"));
        assert_eq!(stored.from_addr.as_deref(), Some("alice@example.com"));
        assert_eq!(stored.to_addrs, vec!["bob@example.com".to_string()]);
        assert_eq!(stored.cc_addrs, vec!["carol@example.com".to_string()]);
        assert_eq!(stored.body_state, BODY_STATE_IMPORT_INCOMPLETE);
        assert_ne!(stored.body_state, BODY_STATE_FULL);
        assert_eq!(stored.body_text.as_deref(), Some("import body\r\n"));
        assert!(!stored.body_is_html);
        assert_eq!(stored.html_state, BODY_STATE_MISSING);
        assert!(!stored.has_attachments);
        assert!(stored.attachments.is_empty());

        // 未 sync 刷新的导入投影不允许 edit/send 按不完整内容重建。
        let edit_params = plain_draft_params(Some("edited"), None);
        let edit_err = prepare_edit(
            &store,
            account_id,
            "alice@example.com",
            &stored.id.to_string(),
            true,
            &edit_params,
        )
        .expect_err("imported incomplete projection must reject edit");
        let edit_message = edit_err.to_string();
        assert!(
            edit_message.contains("imported from raw EML"),
            "{edit_message}"
        );
        assert!(
            edit_message.contains("`sync` will not clear this protection"),
            "{edit_message}"
        );
        assert!(edit_message.contains("send --eml"), "{edit_message}");
        assert!(edit_message.contains("export"), "{edit_message}");

        let send_err = prepare_send(
            &store,
            account_id,
            "alice@example.com",
            &stored.id.to_string(),
            true,
            Vec::new(),
        )
        .expect_err("imported incomplete projection must reject send");
        let send_message = send_err.to_string();
        assert!(
            send_message.contains("imported from raw EML"),
            "{send_message}"
        );
        assert!(
            send_message.contains("not byte-preserving"),
            "{send_message}"
        );
        assert!(
            send_message.contains("`sync` will not clear this protection"),
            "{send_message}"
        );
    }

    #[test]
    fn import_matched_from_sends_original_bytes_and_failure_is_not_retried() {
        let mime_text =
            "From: Alice <alice@example.com>\r\nTo: bob@example.com\r\nSubject: s\r\n\r\nbody\r\n";
        let raw = mime_text.as_bytes().to_vec();
        let prepared_eml =
            eml_import::prepare_raw_eml(&raw, "alice@example.com", false).expect("prepare eml");
        assert!(!prepared_eml.from_corrected);
        assert_eq!(prepared_eml.mime, raw);
        assert_eq!(
            prepared_eml.from_original.as_deref(),
            Some("alice@example.com")
        );

        let (_db, store, account_id, folder) = setup_drafts("import_add_fail", Some("10"));
        let prepared = prepare_import(&store, account_id, "alice@example.com", prepared_eml)
            .expect("prepare import");
        let transport = MockTransport::new(vec![add_echo("2:ignored", "10", 5)]);
        let err = execute_import(&store, &transport, &prepared, &default_options())
            .expect_err("Add failure should error");
        assert!(matches!(err, Error::Protocol(_)), "got {err:?}");
        let message = err.to_string();
        assert!(message.contains("not retried automatically"), "{message}");
        assert!(message.contains("Drafts folder"), "{message}");
        let sync = transport.sync_requests();
        assert_eq!(sync.len(), 1);
        assert!(!sync[0].1);
        assert_eq!(store.message_count(folder.id).unwrap(), 0);

        let (_db2, store2, account_id2, folder2) = setup_drafts("import_add_timeout", Some("10"));
        let raw2 = mime_text.as_bytes().to_vec();
        let prepared_eml2 =
            eml_import::prepare_raw_eml(&raw2, "alice@example.com", false).expect("prepare eml");
        let prepared2 = prepare_import(&store2, account_id2, "alice@example.com", prepared_eml2)
            .expect("prepare import");
        let transport2 = MockTransport::new(vec![MockReply::Err("request timed out".to_string())]);
        let err = execute_import(&store2, &transport2, &prepared2, &default_options())
            .expect_err("timeout should error");
        assert!(matches!(err, Error::Network(_)), "got {err:?}");
        let message = err.to_string();
        assert!(message.contains("may be unknown"), "{message}");
        assert!(message.contains("Drafts folder"), "{message}");
        assert_eq!(transport2.sync_requests().len(), 1);
        assert_eq!(store2.message_count(folder2.id).unwrap(), 0);
    }

    #[test]
    fn import_local_failure_returns_server_id_with_warning_and_from_fields() {
        let (_db, store, account_id, folder) = setup_drafts("import_local_conflict", Some("10"));
        seed_draft(
            &store,
            account_id,
            folder.id,
            "2:dup",
            "existing",
            &[],
            &[],
            Some("existing body"),
            BODY_STATE_FULL,
            false,
            None,
            Vec::new(),
        );
        let raw =
            b"From: alice@example.com\r\nTo: bob@example.com\r\nSubject: imported\r\n\r\nbody\r\n";
        let prepared_eml =
            eml_import::prepare_raw_eml(raw, "alice@example.com", false).expect("prepare eml");
        let prepared = prepare_import(&store, account_id, "alice@example.com", prepared_eml)
            .expect("prepare import");
        let transport = MockTransport::new(vec![add_echo("2:dup", "10", 1)]);
        let outcome = execute_import(&store, &transport, &prepared, &default_options())
            .expect("partial local failure is warning");
        assert_eq!(outcome.message_id, None);
        assert_eq!(outcome.server_id, "2:dup");
        assert_eq!(outcome.from_final, "alice@example.com");
        assert!(!outcome.from_corrected);
        let warning = outcome.warning.expect("warning");
        assert!(warning.contains("already exists locally"), "{warning}");
        assert!(warning.contains("Do not retry `draft import`"), "{warning}");
        assert!(!warning.contains("draft new"), "{warning}");
        assert_eq!(transport.sync_requests().len(), 1);
    }

    #[test]
    fn import_readback_failure_keeps_incomplete_projection_and_blocks_edit_send() {
        let (_db, store, account_id, folder) = setup_drafts("import_readback_fail", Some("10"));
        let raw = b"From: alice@example.com\r\nTo: bob@example.com\r\nSubject: readback\r\n\r\nimport plain body\r\n";
        let prepared_eml =
            eml_import::prepare_raw_eml(raw, "alice@example.com", false).expect("prepare eml");
        let prepared = prepare_import(&store, account_id, "alice@example.com", prepared_eml)
            .expect("prepare import");
        let transport = MockTransport::new(vec![
            add_echo("2:imp", "10", 1),
            MockReply::Err("readback network down".to_string()),
        ]);
        let outcome = execute_import(&store, &transport, &prepared, &default_options())
            .expect("partial readback is Ok");
        assert_eq!(outcome.server_id, "2:imp");
        let warning = outcome.warning.expect("readback warning");
        assert!(warning.contains("sync -f 草稿箱"), "{warning}");
        assert_eq!(transport.sync_requests().len(), 2);

        let stored = store
            .get_message_by_server_id(folder.id, "2:imp")
            .unwrap()
            .expect("fallback import row");
        assert_eq!(stored.body_state, BODY_STATE_IMPORT_INCOMPLETE);
        assert_eq!(stored.body_text.as_deref(), Some("import plain body\r\n"));
        assert!(!stored.has_attachments);
        assert!(stored.attachments.is_empty());

        // edit/send 对整个 import sentinel 始终拒绝；不提示先 sync。
        let edit_err = prepare_edit(
            &store,
            account_id,
            "alice@example.com",
            &stored.id.to_string(),
            true,
            &plain_draft_params(Some("edited"), None),
        )
        .expect_err("edit must reject import projection");
        let edit_message = edit_err.to_string();
        assert!(edit_message.contains("send --eml"), "{edit_message}");
        assert!(edit_message.contains("export"), "{edit_message}");
        assert!(
            edit_message.contains("`sync` will not clear this protection"),
            "{edit_message}"
        );
        assert!(!edit_message.contains("sync -f 草稿箱"), "{edit_message}");
        let send_err = prepare_send(
            &store,
            account_id,
            "alice@example.com",
            &stored.id.to_string(),
            true,
            Vec::new(),
        )
        .expect_err("send must reject import projection");
        let send_message = send_err.to_string();
        assert!(send_message.contains("send --eml"), "{send_message}");
        assert!(
            send_message.contains("`sync` will not clear this protection"),
            "{send_message}"
        );
        assert!(!send_message.contains("sync -f 草稿箱"), "{send_message}");
    }

    #[test]
    fn import_readback_never_clears_guard_even_when_fields_complete() {
        // 读回 Add 事件只带正文/Subject/From/To，缺 Cc 与 Attachments：guard 必须保留。
        {
            let (_db, store, account_id, folder) =
                setup_drafts("import_partial_readback", Some("10"));
            let raw = concat!(
                "From: alice@example.com\r\n",
                "To: bob@example.com\r\n",
                "Cc: carol@example.com\r\n",
                "Subject: guarded\r\n",
                "MIME-Version: 1.0\r\n",
                "Content-Type: multipart/mixed; boundary=\"mix\"\r\n",
                "\r\n",
                "--mix\r\n",
                "Content-Type: text/html; charset=utf-8\r\n",
                "\r\n",
                "<p>html body</p>\r\n",
                "--mix\r\n",
                "Content-Type: image/png\r\n",
                "Content-Disposition: attachment; filename=\"pic.png\"\r\n",
                "\r\n",
                "png\r\n",
                "--mix--\r\n"
            );
            let prepared_eml =
                eml_import::prepare_raw_eml(raw.as_bytes(), "alice@example.com", false)
                    .expect("prepare eml");
            let prepared = prepare_import(&store, account_id, "alice@example.com", prepared_eml)
                .expect("prepare import");
            let readback = sync_readback_response(
                "201",
                vec![readback_add(
                    "2:partial",
                    "guarded",
                    "bob@example.com",
                    "server text body",
                    None,
                )],
            );
            let transport = configure_reply(vec![
                add_echo("2:partial", "10", 1),
                MockReply::Ok(readback),
            ]);
            execute_import(&store, &transport, &prepared, &default_options())
                .expect("execute import");
            let stored = store
                .get_message_by_server_id(folder.id, "2:partial")
                .unwrap()
                .expect("import row");
            assert_eq!(stored.body_state, BODY_STATE_IMPORT_INCOMPLETE);
            assert_eq!(stored.body_text.as_deref(), Some("server text body"));
            assert!(
                !stored.body_is_html,
                "sync body updates projection normally"
            );
            assert_eq!(stored.html_state, BODY_STATE_MISSING);
            assert!(
                stored.has_attachments,
                "missing Attachments must keep has_attachments state"
            );
            assert!(stored.attachments.is_empty());
            assert_eq!(stored.cc_addrs, vec!["carol@example.com".to_string()]);

            let send_err = prepare_send(
                &store,
                account_id,
                "alice@example.com",
                &stored.id.to_string(),
                true,
                Vec::new(),
            )
            .expect_err("partial readback must not clear import guard");
            assert!(
                send_err.to_string().contains("imported from raw EML"),
                "{send_err}"
            );
            let edit_err = prepare_edit(
                &store,
                account_id,
                "alice@example.com",
                &stored.id.to_string(),
                true,
                &plain_draft_params(Some("edited"), None),
            )
            .expect_err("partial readback must block edit");
            assert!(
                edit_err.to_string().contains("imported from raw EML"),
                "{edit_err}"
            );
        }

        // 读回包含完整投影字段且正文 full：sentinel 仍然持久保留，edit/send 继续拒绝。
        {
            let (_db, store, account_id, folder) =
                setup_drafts("import_complete_readback", Some("10"));
            let raw = concat!(
                "From: alice@example.com\r\n",
                "To: bob@example.com\r\n",
                "Subject: complete\r\n",
                "\r\n",
                "original plain body\r\n"
            );
            let prepared_eml =
                eml_import::prepare_raw_eml(raw.as_bytes(), "alice@example.com", false)
                    .expect("prepare eml");
            let prepared = prepare_import(&store, account_id, "alice@example.com", prepared_eml)
                .expect("prepare import");
            let readback = sync_readback_response(
                "201",
                vec![readback_add(
                    "2:complete",
                    "complete",
                    "bob@example.com",
                    "server full body",
                    None,
                )],
            );
            let transport = configure_reply(vec![
                add_echo("2:complete", "10", 1),
                MockReply::Ok(readback),
            ]);
            execute_import(&store, &transport, &prepared, &default_options())
                .expect("execute import");
            let stored = store
                .get_message_by_server_id(folder.id, "2:complete")
                .unwrap()
                .expect("import row");
            assert_eq!(stored.body_state, BODY_STATE_IMPORT_INCOMPLETE);
            assert_eq!(stored.body_text.as_deref(), Some("server full body"));
            assert!(!stored.has_attachments);
            let send_err = prepare_send(
                &store,
                account_id,
                "alice@example.com",
                &stored.id.to_string(),
                true,
                Vec::new(),
            )
            .expect_err("complete readback must not clear import guard");
            assert!(
                send_err
                    .to_string()
                    .contains("`sync` will not clear this protection"),
                "{send_err}"
            );
            let edit_err = prepare_edit(
                &store,
                account_id,
                "alice@example.com",
                &stored.id.to_string(),
                true,
                &plain_draft_params(Some("edited"), None),
            )
            .expect_err("complete readback must not clear import guard");
            assert!(
                edit_err
                    .to_string()
                    .contains("`sync` will not clear this protection"),
                "{edit_err}"
            );
        }
    }

    #[test]
    fn import_guard_persists_across_repeated_sync_read_html_and_reply_backfill() {
        let (_db, store, account_id, folder) = setup_drafts("import_guard_persist", Some("10"));
        let raw = concat!(
            "From: alice@example.com\r\n",
            "To: bob@example.com\r\n",
            "Cc: carol@example.com\r\n",
            "Subject: guarded sync\r\n",
            "MIME-Version: 1.0\r\n",
            "Content-Type: multipart/mixed; boundary=\"mix\"\r\n",
            "\r\n",
            "--mix\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n",
            "\r\n",
            "original imported body\r\n",
            "--mix\r\n",
            "Content-Type: application/pdf; name=\"doc.pdf\"\r\n",
            "Content-Disposition: attachment; filename=\"doc.pdf\"\r\n",
            "Content-Transfer-Encoding: base64\r\n",
            "\r\n",
            "aGVsbG8=\r\n",
            "--mix--\r\n"
        );
        let prepared_eml = eml_import::prepare_raw_eml(raw.as_bytes(), "alice@example.com", false)
            .expect("prepare eml");
        let prepared = prepare_import(&store, account_id, "alice@example.com", prepared_eml)
            .expect("prepare import");
        let transport = configure_reply(vec![
            add_echo("2:old", "10", 1),
            MockReply::Ok(sync_readback_response(
                "101",
                vec![readback_add(
                    "2:old",
                    "guarded sync",
                    "bob@example.com",
                    "first sync body",
                    None,
                )],
            )),
            MockReply::Ok(sync_readback_response(
                "102",
                vec![readback_add(
                    "2:old",
                    "guarded sync",
                    "bob@example.com",
                    "second sync body",
                    None,
                )],
            )),
            MockReply::Ok(sync_readback_response(
                "103",
                vec![readback_add(
                    "2:old",
                    "guarded sync",
                    "bob@example.com",
                    "third sync body",
                    None,
                )],
            )),
            MockReply::Ok(fetch_body_response("read plain body", 1, false, "1")),
            MockReply::Ok(fetch_body_response("<p>read html body</p>", 2, false, "1")),
            MockReply::Ok(fetch_body_response("reply fetched body", 1, false, "1")),
        ]);
        execute_import(&store, &transport, &prepared, &default_options()).expect("execute import");
        let stored = store
            .get_message_by_server_id(folder.id, "2:old")
            .unwrap()
            .expect("import row");
        assert_eq!(stored.body_state, BODY_STATE_IMPORT_INCOMPLETE);
        assert_eq!(stored.body_text.as_deref(), Some("first sync body"));
        assert!(stored.has_attachments);
        assert_eq!(stored.cc_addrs, vec!["carol@example.com".to_string()]);
        assert_import_guard_blocks_edit_and_send(&store, account_id, stored.id);

        // 连续两次额外增量 Sync 均不解除 sentinel，正文照常更新。
        assert!(readback_draft_folder(&store, &transport, &folder, &default_options()).is_none());
        let stored = store
            .get_message_by_server_id(folder.id, "2:old")
            .unwrap()
            .expect("import row");
        assert_eq!(stored.body_state, BODY_STATE_IMPORT_INCOMPLETE);
        assert_eq!(stored.body_text.as_deref(), Some("second sync body"));
        assert!(stored.has_attachments);
        assert_eq!(stored.cc_addrs, vec!["carol@example.com".to_string()]);
        assert_import_guard_blocks_edit_and_send(&store, account_id, stored.id);

        assert!(readback_draft_folder(&store, &transport, &folder, &default_options()).is_none());
        let stored = store
            .get_message_by_server_id(folder.id, "2:old")
            .unwrap()
            .expect("import row");
        assert_eq!(stored.body_state, BODY_STATE_IMPORT_INCOMPLETE);
        assert_eq!(stored.body_text.as_deref(), Some("third sync body"));
        assert!(stored.has_attachments);
        assert_import_guard_blocks_edit_and_send(&store, account_id, stored.id);

        // read 正文回填：正文更新，sentinel 保留。
        let identity = MessageIdentity::new(account_id, &stored);
        let mut current = stored.clone();
        let read_outcome = crate::service::read::ensure_read_body(
            &store,
            &identity,
            &transport,
            &mut current,
            false,
        )
        .expect("read imported draft");
        assert!(read_outcome.warning.is_none(), "{:?}", read_outcome.warning);
        assert_eq!(current.body_text.as_deref(), Some("read plain body"));
        assert_eq!(current.body_state, BODY_STATE_IMPORT_INCOMPLETE);
        let stored = store
            .get_message_by_server_id(folder.id, "2:old")
            .unwrap()
            .expect("import row");
        assert_eq!(stored.body_text.as_deref(), Some("read plain body"));
        assert_eq!(stored.body_state, BODY_STATE_IMPORT_INCOMPLETE);
        assert_import_guard_blocks_edit_and_send(&store, account_id, stored.id);

        // read --html：HTML 缓存照常写入，sentinel 保留。
        let mut current = stored.clone();
        let html_outcome = crate::service::read::ensure_html_read(
            &store,
            &identity,
            &transport,
            &mut current,
            false,
        )
        .expect("read html imported draft");
        assert!(html_outcome.warning.is_none(), "{:?}", html_outcome.warning);
        assert_eq!(current.body_html.as_deref(), Some("<p>read html body</p>"));
        assert_eq!(current.html_state, BODY_STATE_FULL);
        assert_eq!(current.body_state, BODY_STATE_IMPORT_INCOMPLETE);
        let stored = store
            .get_message_by_server_id(folder.id, "2:old")
            .unwrap()
            .expect("import row");
        assert_eq!(stored.body_html.as_deref(), Some("<p>read html body</p>"));
        assert_eq!(stored.html_state, BODY_STATE_FULL);
        assert_eq!(stored.body_state, BODY_STATE_IMPORT_INCOMPLETE);
        assert_import_guard_blocks_edit_and_send(&store, account_id, stored.id);

        // reply 引用正文回填：正文更新，sentinel 保留。
        let ctx = reply_context_for(&store, account_id, &stored);
        let quote = crate::service::reply::fetch_quote_body(&store, &transport, &ctx, false)
            .expect("reply quote body");
        assert_eq!(quote.body.as_deref(), Some("reply fetched body"));
        let stored = store
            .get_message_by_server_id(folder.id, "2:old")
            .unwrap()
            .expect("import row");
        assert_eq!(stored.body_text.as_deref(), Some("reply fetched body"));
        assert_eq!(stored.body_state, BODY_STATE_IMPORT_INCOMPLETE);
        assert_import_guard_blocks_edit_and_send(&store, account_id, stored.id);
    }

    #[test]
    fn import_empty_body_and_attachment_only_drafts_remain_readable_and_deletable() {
        // 空正文导入：read/show 可读，delete 可用。
        {
            let (_db, store, account_id, folder) = setup_drafts("import_empty_body", Some("10"));
            let raw = b"From: alice@example.com\r\nTo: bob@example.com\r\nSubject: empty\r\n\r\n";
            let prepared_eml =
                eml_import::prepare_raw_eml(raw, "alice@example.com", false).expect("prepare eml");
            let prepared = prepare_import(&store, account_id, "alice@example.com", prepared_eml)
                .expect("prepare import");
            let transport = configure_reply(vec![
                add_echo("2:old", "10", 1),
                MockReply::Ok(sync_readback_response("11", Vec::new())),
                MockReply::Ok(fetch_body_response("read empty body", 1, false, "1")),
                delete_echo("2:old", "12", 1),
            ]);
            execute_import(&store, &transport, &prepared, &default_options())
                .expect("execute import");
            let stored = store
                .get_message_by_server_id(folder.id, "2:old")
                .unwrap()
                .expect("import row");
            assert_eq!(stored.body_state, BODY_STATE_IMPORT_INCOMPLETE);
            assert_eq!(stored.subject.as_deref(), Some("empty"));
            assert_eq!(stored.body_text, None);
            assert!(!stored.has_attachments);
            // show 只读取本地行，不因 sentinel 拒绝。
            assert_eq!(stored.body_state, BODY_STATE_IMPORT_INCOMPLETE);
            let identity = MessageIdentity::new(account_id, &stored);
            let mut current = stored.clone();
            crate::service::read::ensure_read_body(
                &store,
                &identity,
                &transport,
                &mut current,
                false,
            )
            .expect("read empty imported draft");
            assert_eq!(current.body_state, BODY_STATE_IMPORT_INCOMPLETE);
            let stored = store.get_message(stored.id).unwrap().unwrap();
            assert_eq!(stored.body_state, BODY_STATE_IMPORT_INCOMPLETE);
            assert_eq!(stored.body_text.as_deref(), Some("read empty body"));
            assert_import_guard_blocks_edit_and_send(&store, account_id, stored.id);

            let prepared_delete = prepare_delete(&store, account_id, &stored.id.to_string(), true)
                .expect("delete prep");
            let outcome = execute_delete(&store, &transport, &prepared_delete, &default_options())
                .expect("delete imported draft");
            assert!(outcome.deleted);
            assert!(outcome.local_removed);
            assert!(store
                .get_message_by_server_id(folder.id, "2:old")
                .unwrap()
                .is_none());
        }

        // 纯附件导入：无正文但附件标记/保护保留，read/show 可读，delete 可用。
        {
            let (_db, store, account_id, folder) =
                setup_drafts("import_attachment_only", Some("10"));
            let raw = concat!(
                "From: alice@example.com\r\n",
                "To: bob@example.com\r\n",
                "Subject: attachment only\r\n",
                "MIME-Version: 1.0\r\n",
                "Content-Type: multipart/mixed; boundary=\"mix\"\r\n",
                "\r\n",
                "--mix\r\n",
                "Content-Type: application/pdf; name=\"only.pdf\"\r\n",
                "Content-Disposition: attachment; filename=\"only.pdf\"\r\n",
                "Content-Transfer-Encoding: base64\r\n",
                "\r\n",
                "aGVsbG8=\r\n",
                "--mix--\r\n"
            );
            let prepared_eml =
                eml_import::prepare_raw_eml(raw.as_bytes(), "alice@example.com", false)
                    .expect("prepare eml");
            let prepared = prepare_import(&store, account_id, "alice@example.com", prepared_eml)
                .expect("prepare import");
            let transport = configure_reply(vec![
                add_echo("2:old", "10", 1),
                MockReply::Ok(sync_readback_response("11", Vec::new())),
                MockReply::Ok(fetch_body_response(
                    "attachment-only read body",
                    1,
                    false,
                    "1",
                )),
                delete_echo("2:old", "12", 1),
            ]);
            let outcome = execute_import(&store, &transport, &prepared, &default_options())
                .expect("execute import");
            let warning = outcome.warning.expect("pending attachment warning");
            assert!(
                warning.contains("attachment metadata is not available locally yet"),
                "{warning}"
            );
            assert!(
                warning.contains("remain protected from `draft edit`/`draft send`"),
                "{warning}"
            );
            assert!(
                !warning.contains("before `draft send` or `draft edit`"),
                "{warning}"
            );
            let stored = store
                .get_message_by_server_id(folder.id, "2:old")
                .unwrap()
                .expect("import row");
            assert_eq!(stored.body_state, BODY_STATE_IMPORT_INCOMPLETE);
            assert_eq!(stored.subject.as_deref(), Some("attachment only"));
            assert_eq!(stored.body_text, None);
            assert!(stored.has_attachments);
            assert!(stored.attachments.is_empty());
            let identity = MessageIdentity::new(account_id, &stored);
            let mut current = stored.clone();
            crate::service::read::ensure_read_body(
                &store,
                &identity,
                &transport,
                &mut current,
                false,
            )
            .expect("read attachment-only imported draft");
            assert_eq!(current.body_state, BODY_STATE_IMPORT_INCOMPLETE);
            let stored = store.get_message(stored.id).unwrap().unwrap();
            assert_eq!(stored.body_state, BODY_STATE_IMPORT_INCOMPLETE);
            assert_eq!(
                stored.body_text.as_deref(),
                Some("attachment-only read body")
            );
            assert!(stored.has_attachments);
            assert_import_guard_blocks_edit_and_send(&store, account_id, stored.id);

            let prepared_delete = prepare_delete(&store, account_id, &stored.id.to_string(), true)
                .expect("delete prep");
            let outcome = execute_delete(&store, &transport, &prepared_delete, &default_options())
                .expect("delete attachment-only imported draft");
            assert!(outcome.deleted);
            assert!(outcome.local_removed);
            assert!(store
                .get_message_by_server_id(folder.id, "2:old")
                .unwrap()
                .is_none());
        }
    }

    #[test]
    fn import_readback_error_redacts_import_body_and_top_level_bcc() {
        let (_db, store, account_id, _folder) = setup_drafts("import_redact", Some("10"));
        let raw = concat!(
            "From: alice@example.com\r\n",
            "To: bob@example.com\r\n",
            "Bcc: hidden-import-bcc@example.com\r\n",
            "Subject: redact\r\n",
            "\r\n",
            "super-secret-import-body-value\r\n"
        );
        let prepared_eml = eml_import::prepare_raw_eml(raw.as_bytes(), "alice@example.com", false)
            .expect("prepare eml");
        let prepared = prepare_import(&store, account_id, "alice@example.com", prepared_eml)
            .expect("prepare import");
        let transport = configure_reply(vec![
            add_echo("2:redact", "10", 1),
            MockReply::Err(
                "readback echoed body super-secret-import-body-value and bcc hidden-import-bcc@example.com"
                    .to_string(),
            ),
        ]);
        let outcome = execute_import(&store, &transport, &prepared, &default_options())
            .expect("readback failure is partial Ok");
        let warning = outcome.warning.expect("warning");
        assert!(
            !warning.contains("super-secret-import-body-value"),
            "{warning}"
        );
        assert!(
            !warning.contains("hidden-import-bcc@example.com"),
            "{warning}"
        );
        assert!(warning.contains("[redacted]"), "{warning}");
    }

    #[test]
    fn import_smime_draft_reports_import_protection_before_smime_rejection() {
        let (_db, store, account_id, folder) = setup_drafts("import_smime_order", Some("10"));
        let raw = concat!(
            "From: alice@example.com\r\n",
            "To: bob@example.com\r\n",
            "Subject: signed import\r\n",
            "MIME-Version: 1.0\r\n",
            "Content-Type: multipart/signed; protocol=\"application/pkcs7-signature\"; boundary=\"sig\"\r\n",
            "\r\n",
            "--sig\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n",
            "\r\n",
            "signed body\r\n",
            "--sig\r\n",
            "Content-Type: application/pkcs7-signature; name=\"smime.p7s\"\r\n",
            "\r\n",
            "c2lnbmF0dXJl\r\n",
            "--sig--\r\n"
        );
        let prepared_eml = eml_import::prepare_raw_eml(raw.as_bytes(), "alice@example.com", false)
            .expect("prepare eml");
        let prepared = prepare_import(&store, account_id, "alice@example.com", prepared_eml)
            .expect("prepare import");
        let transport = configure_reply(vec![
            add_echo("2:smime", "10", 1),
            MockReply::Ok(sync_readback_response("11", Vec::new())),
        ]);
        execute_import(&store, &transport, &prepared, &default_options()).expect("execute import");
        let stored = store
            .get_message_by_server_id(folder.id, "2:smime")
            .unwrap()
            .expect("import row");
        assert_eq!(stored.body_state, BODY_STATE_IMPORT_INCOMPLETE);
        assert_eq!(stored.smime.as_deref(), Some("signed"));

        let assert_import_error = |message: &str| {
            assert!(message.contains("imported from raw EML"), "{message}");
            assert!(message.contains("draft edit"), "{message}");
            assert!(message.contains("draft send"), "{message}");
            assert!(message.contains("send --eml"), "{message}");
            assert!(message.contains("export"), "{message}");
            assert!(
                message.contains("`sync` will not clear this protection"),
                "{message}"
            );
            assert!(!message.contains("S/MIME signed or encrypted"), "{message}");
        };

        let edit_err = prepare_edit(
            &store,
            account_id,
            "alice@example.com",
            &stored.id.to_string(),
            true,
            &plain_draft_params(Some("edited"), None),
        )
        .expect_err("prepare edit must reject imported S/MIME draft as import");
        assert_import_error(&edit_err.to_string());

        let identity = MessageIdentity::new(account_id, &stored);
        let prepared_edit = PreparedDraftEdit {
            account_id,
            folder: folder.clone(),
            identity: identity.clone(),
            from: "alice@example.com".to_string(),
            to: None,
            cc: None,
            subject: Some("edited".to_string()),
            body: Some("edited body".to_string()),
            html: Some(false),
            attachments: PreparedEditAttachments::Clear,
        };
        let edit_transport = MockTransport::new(vec![]);
        let edit_exec_err =
            execute_edit(&store, &edit_transport, &prepared_edit, &default_options())
                .expect_err("execute edit must reject imported S/MIME draft as import");
        assert_import_error(&edit_exec_err.to_string());

        let send_err = prepare_send(
            &store,
            account_id,
            "alice@example.com",
            &stored.id.to_string(),
            true,
            Vec::new(),
        )
        .expect_err("prepare send must reject imported S/MIME draft as import");
        assert_import_error(&send_err.to_string());

        let plan = DraftSendPlan {
            account_id,
            folder: folder.clone(),
            identity,
            message: stored.clone(),
            from: "alice@example.com".to_string(),
            bcc: Vec::new(),
        };
        let send_transport = MockTransport::new(vec![]);
        let send_exec_err = execute_send(
            &store,
            &send_transport,
            &send_transport,
            &SystemRunner,
            &plan,
            SignMode::Plain,
            &SmimeConfig::default(),
            None,
            Utc::now(),
            true,
            &default_options(),
        )
        .expect_err("execute send must reject imported S/MIME draft as import");
        assert_import_error(&send_exec_err.to_string());
        assert!(send_transport.item_ops_requests().is_empty());
        assert!(send_transport.sent_mail().is_empty());
    }

    #[test]
    fn import_readback_error_redacts_unselected_html_body_candidate() {
        let (_db, store, account_id, _folder) = setup_drafts("import_redact_html", Some("10"));
        let raw = concat!(
            "From: alice@example.com\r\n",
            "To: bob@example.com\r\n",
            "Subject: alternate\r\n",
            "MIME-Version: 1.0\r\n",
            "Content-Type: multipart/alternative; boundary=\"alt\"\r\n",
            "\r\n",
            "--alt\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n",
            "\r\n",
            "visible plain body\r\n",
            "--alt\r\n",
            "Content-Type: text/html; charset=utf-8\r\n",
            "\r\n",
            "<p>HTML-ONLY-SECRET-42</p>\r\n",
            "--alt--\r\n"
        );
        let prepared_eml = eml_import::prepare_raw_eml(raw.as_bytes(), "alice@example.com", false)
            .expect("prepare eml");
        let prepared = prepare_import(&store, account_id, "alice@example.com", prepared_eml)
            .expect("prepare import");
        let transport = configure_reply(vec![
            add_echo("2:alt", "10", 1),
            MockReply::Err(
                "readback echoed body HTML-ONLY-SECRET-42 and raw <p>HTML-ONLY-SECRET-42</p>"
                    .to_string(),
            ),
        ]);
        let outcome = execute_import(&store, &transport, &prepared, &default_options())
            .expect("readback failure is partial Ok");
        let warning = outcome.warning.expect("warning");
        assert!(!warning.contains("HTML-ONLY-SECRET-42"), "{warning}");
        assert!(warning.contains("[redacted]"), "{warning}");
    }

    #[test]
    fn import_readback_error_redacts_bcc_display_name_and_invalid_item() {
        let (_db, store, account_id, _folder) = setup_drafts("import_redact_bcc_terms", Some("10"));
        let raw = concat!(
            "From: alice@example.com\r\n",
            "To: bob@example.com\r\n",
            "Bcc: Secret Display <hidden-bcc@example.com>, broken-bcc-item\r\n",
            "Subject: bcc terms\r\n",
            "\r\n",
            "body\r\n"
        );
        let prepared_eml = eml_import::prepare_raw_eml(raw.as_bytes(), "alice@example.com", false)
            .expect("prepare eml");
        let prepared = prepare_import(&store, account_id, "alice@example.com", prepared_eml)
            .expect("prepare import");
        let transport = configure_reply(vec![
            add_echo("2:bcc", "10", 1),
            MockReply::Err(
                "readback display Secret Display; address hidden-bcc@example.com; invalid broken-bcc-item"
                    .to_string(),
            ),
        ]);
        let outcome = execute_import(&store, &transport, &prepared, &default_options())
            .expect("readback failure is partial Ok");
        let warning = outcome.warning.expect("warning");
        assert!(!warning.contains("Secret Display"), "{warning}");
        assert!(!warning.contains("hidden-bcc@example.com"), "{warning}");
        assert!(!warning.contains("broken-bcc-item"), "{warning}");
        assert!(warning.contains("[redacted]"), "{warning}");
    }

    #[test]
    fn import_readback_error_redacts_adjacent_encoded_word_bcc_display_name() {
        let (_db, store, account_id, _folder) =
            setup_drafts("import_redact_bcc_encoded_words", Some("10"));
        let raw = concat!(
            "From: alice@example.com\r\n",
            "To: bob@example.com\r\n",
            "Bcc: =?UTF-8?Q?Hidden?= =?UTF-8?Q?Name?= <hidden-bcc@example.com>\r\n",
            "Subject: encoded bcc\r\n",
            "\r\n",
            "body\r\n"
        );
        let prepared_eml = eml_import::prepare_raw_eml(raw.as_bytes(), "alice@example.com", false)
            .expect("prepare eml");
        let prepared = prepare_import(&store, account_id, "alice@example.com", prepared_eml)
            .expect("prepare import");
        let transport = configure_reply(vec![
            add_echo("2:encbcc", "10", 1),
            MockReply::Err(
                "readback display HiddenName and Hidden Name; address hidden-bcc@example.com"
                    .to_string(),
            ),
        ]);
        let outcome = execute_import(&store, &transport, &prepared, &default_options())
            .expect("readback failure is partial Ok");
        let warning = outcome.warning.expect("warning");
        assert!(!warning.contains("HiddenName"), "{warning}");
        assert!(!warning.contains("Hidden Name"), "{warning}");
        assert!(!warning.contains("hidden-bcc@example.com"), "{warning}");
        assert!(warning.contains("[redacted]"), "{warning}");
    }

    #[test]
    fn import_readback_error_redacts_folded_crlf_bcc_display_name() {
        let (_db, store, account_id, _folder) =
            setup_drafts("import_redact_folded_bcc", Some("10"));
        let raw = concat!(
            "From: alice@example.com\r\n",
            "To: bob@example.com\r\n",
            "Bcc: =?UTF-8?Q?Hidden?=\r\n =?UTF-8?Q?Name?= <hidden-bcc@example.com>\r\n",
            "Subject: folded bcc\r\n",
            "\r\n",
            "body\r\n"
        );
        let prepared_eml = eml_import::prepare_raw_eml(raw.as_bytes(), "alice@example.com", false)
            .expect("prepare eml");
        let prepared = prepare_import(&store, account_id, "alice@example.com", prepared_eml)
            .expect("prepare import");
        let transport = configure_reply(vec![
            add_echo("2:foldedbcc", "10", 1),
            MockReply::Err(
                "readback echoed folded Bcc Hidden   Name and HiddenName; address hidden-bcc@example.com"
                    .to_string(),
            ),
        ]);
        let outcome = execute_import(&store, &transport, &prepared, &default_options())
            .expect("readback failure is partial Ok");
        let warning = outcome.warning.expect("warning");
        assert!(!warning.contains("Hidden   Name"), "{warning}");
        assert!(!warning.contains("HiddenName"), "{warning}");
        assert!(!warning.contains("Hidden Name"), "{warning}");
        assert!(!warning.contains("hidden-bcc@example.com"), "{warning}");
        assert!(warning.contains("[redacted]"), "{warning}");
    }

    #[test]
    fn import_readback_error_redacts_second_plain_body_part() {
        let (_db, store, account_id, _folder) =
            setup_drafts("import_redact_second_plain", Some("10"));
        let raw = concat!(
            "From: alice@example.com\r\n",
            "To: bob@example.com\r\n",
            "Subject: multiple text parts\r\n",
            "MIME-Version: 1.0\r\n",
            "Content-Type: multipart/mixed; boundary=\"mix\"\r\n",
            "\r\n",
            "--mix\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n",
            "\r\n",
            "visible first body\r\n",
            "--mix\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n",
            "\r\n",
            "SECOND-PLAIN-SECRET-99\r\n",
            "--mix--\r\n"
        );
        let prepared_eml = eml_import::prepare_raw_eml(raw.as_bytes(), "alice@example.com", false)
            .expect("prepare eml");
        let prepared = prepare_import(&store, account_id, "alice@example.com", prepared_eml)
            .expect("prepare import");
        let transport = configure_reply(vec![
            add_echo("2:multipart", "10", 1),
            MockReply::Err("readback echoed body SECOND-PLAIN-SECRET-99".to_string()),
        ]);
        let outcome = execute_import(&store, &transport, &prepared, &default_options())
            .expect("readback failure is partial Ok");
        let warning = outcome.warning.expect("warning");
        assert!(!warning.contains("SECOND-PLAIN-SECRET-99"), "{warning}");
        assert!(warning.contains("[redacted]"), "{warning}");
    }

    #[test]
    fn import_attachment_and_html_samples_populate_partial_projection() {
        // 带附件样本：has_attachments 必须为 true（元数据不可用），提示 sync，禁止 edit/send。
        {
            let (_db, store, account_id, folder) = setup_drafts("import_attach", Some("10"));
            let raw = concat!(
                "From: alice@example.com\r\n",
                "To: bob@example.com\r\n",
                "Subject: with attachment\r\n",
                "MIME-Version: 1.0\r\n",
                "Content-Type: multipart/mixed; boundary=\"mix\"\r\n",
                "\r\n",
                "--mix\r\n",
                "Content-Type: text/plain; charset=utf-8\r\n",
                "\r\n",
                "attachment body\r\n",
                "--mix\r\n",
                "Content-Type: application/pdf; name=\"doc.pdf\"\r\n",
                "Content-Disposition: attachment; filename=\"doc.pdf\"\r\n",
                "Content-Transfer-Encoding: base64\r\n",
                "\r\n",
                "aGVsbG8=\r\n",
                "--mix--\r\n"
            );
            let prepared_eml =
                eml_import::prepare_raw_eml(raw.as_bytes(), "alice@example.com", false)
                    .expect("prepare eml");
            let prepared = prepare_import(&store, account_id, "alice@example.com", prepared_eml)
                .expect("prepare import");
            let transport = configure_reply(vec![
                add_echo("2:att", "10", 1),
                MockReply::Ok(sync_readback_response("201", Vec::new())),
            ]);
            let outcome = execute_import(&store, &transport, &prepared, &default_options())
                .expect("execute import");
            let warning = outcome.warning.expect("pending attachment warning");
            assert!(
                warning.contains("attachment metadata is not available locally yet"),
                "{warning}"
            );
            let stored = store
                .get_message_by_server_id(folder.id, "2:att")
                .unwrap()
                .expect("import row");
            assert_eq!(stored.body_state, BODY_STATE_IMPORT_INCOMPLETE);
            assert_eq!(stored.body_text.as_deref(), Some("attachment body"));
            assert!(stored.has_attachments);
            assert!(stored.attachments.is_empty());
            let send_err = prepare_send(
                &store,
                account_id,
                "alice@example.com",
                &stored.id.to_string(),
                true,
                Vec::new(),
            )
            .expect_err("attachment import projection rejected");
            assert!(
                send_err.to_string().contains("imported from raw EML"),
                "{send_err}"
            );
            let edit_err = prepare_edit(
                &store,
                account_id,
                "alice@example.com",
                &stored.id.to_string(),
                true,
                &DraftEditParams {
                    to: None,
                    cc: None,
                    subject: None,
                    body: None,
                    html: None,
                    attachments: DraftAttachmentEdit::Clear,
                },
            )
            .expect_err("clear-attachment edit still rejects incomplete projection");
            assert!(edit_err.to_string().contains("send --eml"), "{edit_err}");
        }

        // HTML 样本：正文提取为文本、body_is_html 标记但不伪造 full/HTML 缓存。
        {
            let (_db, store, account_id, folder) = setup_drafts("import_html", Some("10"));
            let raw = concat!(
                "From: alice@example.com\r\n",
                "To: bob@example.com\r\n",
                "Subject: html\r\n",
                "Content-Type: text/html; charset=utf-8\r\n",
                "\r\n",
                "<p>HTML only body</p>\r\n"
            );
            let prepared_eml =
                eml_import::prepare_raw_eml(raw.as_bytes(), "alice@example.com", false)
                    .expect("prepare eml");
            let prepared = prepare_import(&store, account_id, "alice@example.com", prepared_eml)
                .expect("prepare import");
            let transport = configure_reply(vec![
                add_echo("2:html", "10", 1),
                MockReply::Ok(sync_readback_response("201", Vec::new())),
            ]);
            execute_import(&store, &transport, &prepared, &default_options())
                .expect("execute import");
            let stored = store
                .get_message_by_server_id(folder.id, "2:html")
                .unwrap()
                .expect("import row");
            assert_eq!(stored.body_state, BODY_STATE_IMPORT_INCOMPLETE);
            assert!(stored.body_is_html);
            assert_eq!(stored.html_state, BODY_STATE_MISSING);
            assert_eq!(stored.body_html, None);
            let body = stored.body_text.expect("html text");
            assert!(body.contains("HTML only body"), "{body}");
        }
    }

    #[test]
    fn import_partial_db_warnings_reference_draft_import_operation() {
        // (1) 本地插入失败。
        {
            let (_db, store, account_id, folder) = setup_drafts("import_insert_fail", Some("10"));
            store
                .execute_batch_for_test(
                    "CREATE TRIGGER fail_import_insert BEFORE INSERT ON message
                     BEGIN
                         SELECT RAISE(ABORT, 'injected import insert failure');
                     END;",
                )
                .unwrap();
            let raw = b"From: alice@example.com\r\nTo: bob@example.com\r\nSubject: s\r\n\r\nb\r\n";
            let prepared_eml =
                eml_import::prepare_raw_eml(raw, "alice@example.com", false).expect("prepare eml");
            let prepared = prepare_import(&store, account_id, "alice@example.com", prepared_eml)
                .expect("prepare import");
            let transport = configure_reply(vec![add_echo("2:ins", "10", 1)]);
            let outcome = execute_import(&store, &transport, &prepared, &default_options())
                .expect("insert failure must be partial Ok");
            assert_eq!(outcome.message_id, None);
            let warning = outcome.warning.expect("warning");
            assert!(warning.contains("saving it locally failed"), "{warning}");
            assert!(warning.contains("Do not retry `draft import`"), "{warning}");
            assert!(!warning.contains("draft new"), "{warning}");
            assert_eq!(store.message_count(folder.id).unwrap(), 0);
        }

        // (2) 最终读取新行失败。
        {
            let (_db, store, account_id, folder) = setup_drafts("import_read_row_fail", Some("10"));
            let raw = b"From: alice@example.com\r\nTo: bob@example.com\r\nSubject: s\r\n\r\nb\r\n";
            let prepared_eml =
                eml_import::prepare_raw_eml(raw, "alice@example.com", false).expect("prepare eml");
            let prepared = prepare_import(&store, account_id, "alice@example.com", prepared_eml)
                .expect("prepare import");
            let transport = configure_reply(vec![
                add_echo("2:read", "10", 1),
                MockReply::Ok(sync_readback_response("11", Vec::new())),
            ]);
            store.fail_get_message_by_server_id_after(1);
            let outcome = execute_import(&store, &transport, &prepared, &default_options())
                .expect("read failure must be partial Ok");
            store.fail_get_message_by_server_id_after(u32::MAX);
            let warning = outcome.warning.expect("warning");
            assert!(
                warning.contains("reading the new local row failed"),
                "{warning}"
            );
            assert!(warning.contains("Do not retry `draft import`"), "{warning}");
            assert!(!warning.contains("draft new"), "{warning}");
            assert_eq!(store.message_count(folder.id).unwrap(), 1);
        }

        // (3) 最终读取 SyncKey 失败。
        {
            let (_db, store, account_id, _folder) =
                setup_drafts("import_read_key_fail", Some("10"));
            let raw = b"From: alice@example.com\r\nTo: bob@example.com\r\nSubject: s\r\n\r\nb\r\n";
            let prepared_eml =
                eml_import::prepare_raw_eml(raw, "alice@example.com", false).expect("prepare eml");
            let prepared = prepare_import(&store, account_id, "alice@example.com", prepared_eml)
                .expect("prepare import");
            let transport = configure_reply(vec![
                add_echo("2:key", "10", 1),
                MockReply::Ok(sync_readback_response("11", Vec::new())),
            ]);
            store.fail_get_sync_key_after(2);
            let outcome = execute_import(&store, &transport, &prepared, &default_options())
                .expect("sync key failure must be partial Ok");
            store.fail_get_sync_key_after(u32::MAX);
            let warning = outcome.warning.expect("warning");
            assert!(
                warning.contains("reading the local sync key failed"),
                "{warning}"
            );
            assert!(warning.contains("Do not retry `draft import`"), "{warning}");
            assert!(!warning.contains("draft new"), "{warning}");
        }
    }

    #[test]
    fn edit_plain_replaces_fields_adds_new_draft_deletes_old_and_reads_back() {
        let (_db, store, account_id, folder) = setup_drafts("edit_plain", Some("10"));
        let old = seed_draft(
            &store,
            account_id,
            folder.id,
            "2:old",
            "old subject",
            &["bob@example.com"],
            &["carol@example.com"],
            Some("old body"),
            BODY_STATE_FULL,
            false,
            None,
            Vec::new(),
        );
        let params = plain_draft_params(Some("new subject"), Some("new secret body"));
        let prepared = prepare_edit(&store, account_id, "alice@example.com", "1", false, &params)
            .expect("prepare edit");
        let transport = configure_reply(vec![
            add_echo("2:new", "10", 1),
            delete_echo("2:old", "11", 1),
            MockReply::Ok(sync_readback_response("12", Vec::new())),
        ]);
        let outcome =
            execute_edit(&store, &transport, &prepared, &default_options()).expect("execute edit");
        assert!(outcome.old_draft_deleted);
        assert_eq!(outcome.server_id, "2:new");
        assert_eq!(outcome.old_server_id, "2:old");
        assert_eq!(outcome.subject, "new subject");
        assert!(!outcome.body_is_html);
        assert!(outcome.warning.is_none(), "{:?}", outcome.warning);
        assert_eq!(outcome.sync_key.as_deref(), Some("12"));

        // 显式提供新正文时不读取旧正文，也不做任何 ItemOperations Fetch。
        let item_ops = transport.item_ops_requests();
        assert!(item_ops.is_empty(), "explicit body must skip old Fetch");

        let sync = transport.sync_requests();
        assert_eq!(sync.len(), 3);
        assert!(!sync[0].1, "Add must not be retried");
        assert!(request_add_mime(&sync[0].0).contains("Subject: new subject"));
        assert!(request_add_mime(&sync[0].0).contains("new secret body"));
        assert_eq!(request_sync_key(&sync[0].0), "10");
        assert!(!sync[1].1, "Delete must not be retried");
        assert_eq!(request_delete_server_id(&sync[1].0), "2:old");
        assert_eq!(request_deletes_as_moves(&sync[1].0), "0");
        assert_eq!(request_sync_key(&sync[1].0), "10");
        assert_eq!(request_filter_type(&sync[2].0), "0");
        assert_eq!(request_sync_key(&sync[2].0), "11");

        assert_eq!(
            store.get_sync_key(folder.id).unwrap().as_deref(),
            Some("12")
        );
        assert!(store
            .get_message_by_server_id(folder.id, "2:old")
            .unwrap()
            .is_none());
        let new_row = store
            .get_message_by_server_id(folder.id, "2:new")
            .unwrap()
            .expect("new local draft");
        assert_ne!(new_row.id, old.id);
        assert_eq!(new_row.subject.as_deref(), Some("new subject"));
        assert_eq!(new_row.body_text.as_deref(), Some("new secret body"));
        assert!(!new_row.body_is_html);
    }

    #[test]
    fn edit_html_cached_keeps_html_and_existing_attachments_from_local_and_fetch() {
        let (db, store, account_id, folder) = setup_drafts("edit_html_attach", Some("10"));
        let local_path = db.dir.join("local.txt");
        fs::write(&local_path, b"localdata").unwrap();
        let old = seed_draft(
            &store,
            account_id,
            folder.id,
            "2:old",
            "old subject",
            &["bob@example.com"],
            &[],
            Some("old html text"),
            BODY_STATE_FULL,
            true,
            Some("<b>old html</b>"),
            vec![
                NewAttachment {
                    display_name: Some("local.txt".to_string()),
                    file_reference: "2:old:1".to_string(),
                    size: Some(9),
                    is_inline: false,
                    content_id: None,
                },
                NewAttachment {
                    display_name: Some("remote.txt".to_string()),
                    file_reference: "2:old:2".to_string(),
                    size: Some(10),
                    is_inline: true,
                    content_id: Some("cid-remote@example.com".to_string()),
                },
            ],
        );
        let identity = MessageIdentity::new(account_id, &old);
        let local_att = old
            .attachments
            .iter()
            .find(|att| att.file_reference == "2:old:1")
            .unwrap();
        store
            .update_attachment_local_path(
                &identity,
                local_att.id,
                &local_att.file_reference,
                local_path.to_str().unwrap(),
            )
            .unwrap();

        let params = plain_draft_params(Some("updated html draft"), None);
        let prepared = prepare_edit(&store, account_id, "alice@example.com", "1", false, &params)
            .expect("prepare edit");
        let transport = configure_reply(vec![
            MockReply::Ok(fetch_attachment_response(b"localdata")),
            MockReply::Ok(fetch_attachment_response(b"remotedata")),
            add_echo("2:new", "10", 1),
            delete_echo("2:old", "11", 1),
            MockReply::Ok(sync_readback_response("12", Vec::new())),
        ]);
        let outcome =
            execute_edit(&store, &transport, &prepared, &default_options()).expect("execute edit");
        assert!(outcome.old_draft_deleted);
        assert!(outcome.body_is_html);
        assert_eq!(outcome.server_id, "2:new");
        assert_eq!(outcome.attachments.len(), 2);
        assert_eq!(outcome.attachments[0].name, "local.txt");
        assert_eq!(outcome.attachments[0].size, Some(9));
        assert_eq!(outcome.attachments[1].name, "remote.txt");
        assert_eq!(outcome.attachments[1].size, Some(10));

        // 正文使用缓存 HTML，无需正文 Fetch；两个附件都必须按 FileReference 重新 Fetch。
        let item_ops = transport.item_ops_requests();
        assert_eq!(item_ops.len(), 2);
        let all_text: String = item_ops
            .iter()
            .map(|body| String::from_utf8_lossy(body).into_owned())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(all_text.contains("2:old:1"), "{all_text}");
        assert!(all_text.contains("2:old:2"), "{all_text}");

        let sync = transport.sync_requests();
        let mime = request_add_mime(&sync[0].0);
        assert!(mime.contains("Content-Type: multipart/mixed"), "{mime}");
        assert!(mime.contains("text/html"), "{mime}");
        assert!(mime.contains("<b>old html</b>"), "{mime}");
        assert!(mime.contains("local.txt"), "{mime}");
        assert!(mime.contains("remote.txt"), "{mime}");
        assert!(mime.contains("multipart/related"), "{mime}");
        assert!(
            mime.to_ascii_lowercase()
                .contains("content-disposition: inline"),
            "{mime}"
        );
        assert!(
            mime.contains("Content-ID: <cid-remote@example.com>"),
            "{mime}"
        );
        let local_b64 = base64::engine::general_purpose::STANDARD.encode(b"localdata");
        let remote_b64 = base64::engine::general_purpose::STANDARD.encode(b"remotedata");
        assert!(mime.contains(&local_b64), "{mime}");
        assert!(mime.contains(&remote_b64), "{mime}");
    }

    #[test]
    fn edit_clears_fields_switches_html_to_text_and_clears_attachments() {
        let (_db, store, account_id, folder) = setup_drafts("edit_clear", Some("10"));
        seed_draft(
            &store,
            account_id,
            folder.id,
            "2:old",
            "old subject",
            &["bob@example.com"],
            &["carol@example.com"],
            Some("old text"),
            BODY_STATE_FULL,
            true,
            Some("<b>old html</b>"),
            vec![NewAttachment {
                display_name: Some("old.txt".to_string()),
                file_reference: "2:old:1".to_string(),
                size: Some(3),
                is_inline: false,
                content_id: None,
            }],
        );
        let params = DraftEditParams {
            to: Some(Vec::new()),
            cc: Some(Vec::new()),
            subject: Some(String::new()),
            body: None,
            html: Some(false),
            attachments: DraftAttachmentEdit::Clear,
        };
        let prepared = prepare_edit(&store, account_id, "alice@example.com", "1", false, &params)
            .expect("prepare edit");
        let transport = configure_reply(vec![
            add_echo("2:new", "10", 1),
            delete_echo("2:old", "11", 1),
            MockReply::Ok(sync_readback_response("12", Vec::new())),
        ]);
        let outcome =
            execute_edit(&store, &transport, &prepared, &default_options()).expect("execute edit");
        assert!(!outcome.body_is_html);
        assert_eq!(outcome.subject, "");
        assert!(outcome.attachments.is_empty());
        assert!(transport.item_ops_requests().is_empty());
        let sync = transport.sync_requests();
        let mime = request_add_mime(&sync[0].0);
        let headers = mime::parse_headers(mime.as_bytes());
        assert!(!headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("To")));
        assert!(!headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("Cc")));
        assert!(headers
            .iter()
            .any(|(name, value)| name.eq_ignore_ascii_case("Subject") && value.is_empty()));
        assert!(headers
            .iter()
            .any(|(name, value)| name.eq_ignore_ascii_case("Content-Type")
                && value.starts_with("text/plain")));
        assert!(!mime.contains("multipart/mixed"), "{mime}");
        assert!(!mime.contains("old.txt"), "{mime}");
        assert!(mime.contains("<b>old html</b>"), "{mime}");
    }

    #[test]
    fn edit_external_html_is_detected_and_cached_and_add_failure_keeps_old_draft() {
        let (_db, store, account_id, folder) = setup_drafts("edit_detect_fail", Some("10"));
        let old = seed_draft(
            &store,
            account_id,
            folder.id,
            "2:old",
            "old subject",
            &["bob@example.com"],
            &[],
            None,
            BODY_STATE_MISSING,
            false,
            None,
            Vec::new(),
        );
        let params = plain_draft_params(Some("changed subject"), None);
        let prepared = prepare_edit(&store, account_id, "alice@example.com", "1", false, &params)
            .expect("prepare edit");
        let transport = configure_reply(vec![
            MockReply::Ok(fetch_body_response("hello", 1, false, "1")),
            MockReply::Ok(fetch_body_response("<b>hello</b>", 2, false, "1")),
            add_echo("2:new", "10", 5),
        ]);
        let err = execute_edit(&store, &transport, &prepared, &default_options())
            .expect_err("Add failure should error");
        assert!(matches!(err, Error::Protocol(_)), "got {err:?}");
        assert_no_secret(&err, "hello");

        // Fetch Type=1/2 内容不同 → HTML；缓存 body_html/body_is_html，旧行身份不变。
        let stored = store.get_message(old.id).unwrap().unwrap();
        assert!(stored.body_is_html);
        assert_eq!(stored.body_html.as_deref(), Some("<b>hello</b>"));
        assert_eq!(stored.body_text.as_deref(), Some("hello"));
        assert_eq!(stored.server_id, "2:old");
        assert_eq!(store.message_count(folder.id).unwrap(), 1);
        assert_eq!(
            store.get_sync_key(folder.id).unwrap().as_deref(),
            Some("10")
        );
        let sync = transport.sync_requests();
        assert_eq!(sync.len(), 1, "no Delete or retry after Add failure");
        assert!(!sync[0].1);
        let mime = request_add_mime(&sync[0].0);
        assert!(mime.contains("Content-Type: text/html"), "{mime}");
        assert!(mime.contains("<b>hello</b>"), "{mime}");
        let item_ops = transport.item_ops_requests();
        assert_eq!(item_ops.len(), 2);
        assert_eq!(request_fetch_body_type(&item_ops[0]), "1");
        assert_eq!(request_fetch_body_type(&item_ops[1]), "2");
    }

    #[test]
    fn edit_old_delete_failure_returns_partial_success_without_replaying_add() {
        let (_db, store, account_id, folder) = setup_drafts("edit_delete_fail", Some("10"));
        seed_draft(
            &store,
            account_id,
            folder.id,
            "2:old",
            "old subject",
            &["bob@example.com"],
            &[],
            Some("old body"),
            BODY_STATE_FULL,
            false,
            None,
            Vec::new(),
        );
        let params = plain_draft_params(Some("new subject"), Some("new secret body"));
        let prepared = prepare_edit(&store, account_id, "alice@example.com", "1", false, &params)
            .expect("prepare edit");
        let transport = configure_reply(vec![
            add_echo("2:new", "10", 1),
            delete_echo("2:old", "10", 2),
        ]);
        let outcome = execute_edit(&store, &transport, &prepared, &default_options())
            .expect("partial success should be Ok");
        assert!(!outcome.old_draft_deleted);
        assert_eq!(outcome.server_id, "2:new");
        assert_eq!(outcome.old_server_id, "2:old");
        let warning = outcome.warning.expect("warning");
        assert!(
            warning.contains("eas-cli draft delete 2:old --id"),
            "{warning}"
        );
        assert!(warning.contains("Do not retry"), "{warning}");
        assert_no_secret(&Error::Protocol(warning), "new secret body");

        // 新旧本地行都保留；不重试 Add，也不做 readback。
        assert!(store
            .get_message_by_server_id(folder.id, "2:old")
            .unwrap()
            .is_some());
        let new_row = store
            .get_message_by_server_id(folder.id, "2:new")
            .unwrap()
            .expect("new local row");
        assert_eq!(new_row.subject.as_deref(), Some("new subject"));
        assert_eq!(store.message_count(folder.id).unwrap(), 2);
        assert_eq!(
            store.get_sync_key(folder.id).unwrap().as_deref(),
            Some("10")
        );
        let sync = transport.sync_requests();
        assert_eq!(sync.len(), 2, "one Add + one Delete only");
        assert!(!sync[0].1);
        assert!(!sync[1].1);
        assert_eq!(request_delete_server_id(&sync[1].0), "2:old");
        assert_eq!(request_deletes_as_moves(&sync[1].0), "0");
    }

    #[test]
    fn edit_replace_attachments_replaces_all_and_does_not_fetch_old_ones() {
        let (db, store, account_id, folder) = setup_drafts("edit_replace_attach", Some("10"));
        let new_path = db.dir.join("new.txt");
        fs::write(&new_path, b"newatt").unwrap();
        seed_draft(
            &store,
            account_id,
            folder.id,
            "2:old",
            "old subject",
            &["bob@example.com"],
            &[],
            Some("old body"),
            BODY_STATE_FULL,
            false,
            None,
            vec![NewAttachment {
                display_name: Some("old.txt".to_string()),
                file_reference: "2:old:1".to_string(),
                size: Some(3),
                is_inline: false,
                content_id: None,
            }],
        );
        let params = DraftEditParams {
            to: None,
            cc: None,
            subject: Some("subject".to_string()),
            body: None,
            html: None,
            attachments: DraftAttachmentEdit::Replace(vec![new_path]),
        };
        let prepared = prepare_edit(&store, account_id, "alice@example.com", "1", false, &params)
            .expect("prepare edit");
        let transport = configure_reply(vec![
            MockReply::Ok(fetch_body_response("old body", 1, false, "1")),
            MockReply::Ok(fetch_body_response("old body", 2, false, "1")),
            add_echo("2:new", "10", 1),
            delete_echo("2:old", "11", 1),
            MockReply::Ok(sync_readback_response("12", Vec::new())),
        ]);
        let outcome =
            execute_edit(&store, &transport, &prepared, &default_options()).expect("execute edit");
        assert!(outcome.old_draft_deleted);
        assert_eq!(outcome.attachments.len(), 1);
        assert_eq!(outcome.attachments[0].name, "new.txt");
        assert_eq!(outcome.attachments[0].size, Some(6));
        // 只做正文两次 Fetch，不 Fetch 旧附件。
        assert_eq!(transport.item_ops_requests().len(), 2);
        let sync = transport.sync_requests();
        let mime = request_add_mime(&sync[0].0);
        assert!(mime.contains("new.txt"), "{mime}");
        assert!(!mime.contains("old.txt"), "{mime}");
        let new_b64 = base64::engine::general_purpose::STANDARD.encode(b"newatt");
        assert!(mime.contains(&new_b64), "{mime}");
    }

    #[test]
    fn edit_without_changes_is_rejected_as_invalid_input() {
        let (_db, store, account_id, folder) = setup_drafts("edit_no_changes", Some("10"));
        seed_draft(
            &store,
            account_id,
            folder.id,
            "2:old",
            "old subject",
            &["bob@example.com"],
            &[],
            Some("old body"),
            BODY_STATE_FULL,
            false,
            None,
            Vec::new(),
        );
        let params = plain_draft_params(None, None);
        let err = prepare_edit(&store, account_id, "alice@example.com", "1", false, &params)
            .expect_err("no changes should error");
        assert!(matches!(err, Error::InvalidInput(_)), "got {err:?}");
        assert!(err.to_string().contains("at least one change"), "{err}");
    }

    #[test]
    fn edit_and_delete_reject_missing_local_drafts() {
        let (_db, store, account_id, _folder) = setup_drafts("missing_row", Some("10"));
        let params = plain_draft_params(Some("s"), None);
        let err = prepare_edit(&store, account_id, "alice@example.com", "1", false, &params)
            .expect_err("missing draft should error");
        assert!(matches!(err, Error::Config(_)), "got {err:?}");
        let err = prepare_delete(&store, account_id, "missing", true)
            .expect_err("missing id should error");
        assert!(matches!(err, Error::Config(_)), "got {err:?}");
    }

    #[test]
    fn send_success_deletes_draft_locally_and_remotely_without_leaking_bcc() {
        let (_db, store, account_id, folder) = setup_drafts("send_success", Some("10"));
        seed_draft(
            &store,
            account_id,
            folder.id,
            "2:old",
            "draft subject",
            &["bob@example.com"],
            &["carol@example.com"],
            Some("draft body"),
            BODY_STATE_FULL,
            false,
            None,
            vec![NewAttachment {
                display_name: Some("file.txt".to_string()),
                file_reference: "2:old:1".to_string(),
                size: Some(4),
                is_inline: false,
                content_id: None,
            }],
        );
        let plan = prepare_send(
            &store,
            account_id,
            "alice@example.com",
            "1",
            false,
            vec!["hidden-bcc@example.com".to_string()],
        )
        .expect("prepare send");
        let transport = configure_reply(vec![
            MockReply::Ok(fetch_body_response("draft body", 1, false, "1")),
            MockReply::Ok(fetch_body_response("draft body", 2, false, "1")),
            MockReply::Ok(fetch_attachment_response(b"data")),
            delete_echo("2:old", "11", 1),
        ]);
        let outcome = execute_send(
            &store,
            &transport,
            &transport,
            &SystemRunner,
            &plan,
            SignMode::Plain,
            &SmimeConfig::default(),
            None,
            Utc::now(),
            true,
            &default_options(),
        )
        .expect("send draft");
        assert!(outcome.sent);
        assert!(outcome.draft_deleted);
        assert!(outcome.warning.is_none(), "{:?}", outcome.warning);
        assert_eq!(outcome.bcc_count, 1);
        assert_eq!(outcome.to, vec!["bob@example.com".to_string()]);
        assert_eq!(outcome.cc, vec!["carol@example.com".to_string()]);
        assert_eq!(outcome.subject, "draft subject");
        assert!(!outcome.body_is_html);
        assert_eq!(outcome.attachments.len(), 1);
        assert_eq!(outcome.attachments[0].name, "file.txt");
        assert_eq!(outcome.attachments[0].size, Some(4));
        assert_eq!(outcome.mode, None);
        assert!(!format!("{outcome:?}").contains("hidden-bcc@example.com"));

        assert!(store
            .get_message_by_server_id(folder.id, "2:old")
            .unwrap()
            .is_none());
        assert_eq!(
            store.get_sync_key(folder.id).unwrap().as_deref(),
            Some("11")
        );
        let sync = transport.sync_requests();
        assert_eq!(sync.len(), 1);
        assert!(!sync[0].1, "Delete must not be retried");
        assert_eq!(request_delete_server_id(&sync[0].0), "2:old");
        assert_eq!(request_deletes_as_moves(&sync[0].0), "0");
        assert_eq!(request_sync_key(&sync[0].0), "10");

        let sent = transport.sent_mail();
        assert_eq!(sent.len(), 1);
        let (raw_mime, save_in_sent_items) = &sent[0];
        assert!(*save_in_sent_items);
        let headers = mime::parse_headers(raw_mime);
        assert!(headers.iter().any(
            |(name, value)| name.eq_ignore_ascii_case("From") && value == "<alice@example.com>"
        ));
        assert!(headers
            .iter()
            .any(|(name, value)| name.eq_ignore_ascii_case("Subject") && value == "draft subject"));
        let bcc = headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("Bcc"))
            .map(|(_, value)| value.clone());
        assert!(bcc
            .as_deref()
            .unwrap_or("")
            .contains("hidden-bcc@example.com"));
        let mime_text = String::from_utf8_lossy(raw_mime);
        assert!(mime_text.contains("file.txt"), "{mime_text}");
        let file_b64 = base64::engine::general_purpose::STANDARD.encode(b"data");
        assert!(mime_text.contains(&file_b64), "{mime_text}");
    }

    #[test]
    fn send_cached_html_draft_skips_body_fetch_and_sends_html() {
        let (_db, store, account_id, folder) = setup_drafts("send_html", Some("10"));
        seed_draft(
            &store,
            account_id,
            folder.id,
            "2:old",
            "html subject",
            &["bob@example.com"],
            &[],
            Some("html text"),
            BODY_STATE_FULL,
            true,
            Some("<b>hello html</b>"),
            Vec::new(),
        );
        let plan = prepare_send(
            &store,
            account_id,
            "alice@example.com",
            "1",
            false,
            Vec::new(),
        )
        .expect("prepare send");
        let transport = configure_reply(vec![delete_echo("2:old", "11", 1)]);
        let outcome = execute_send(
            &store,
            &transport,
            &transport,
            &SystemRunner,
            &plan,
            SignMode::Plain,
            &SmimeConfig::default(),
            None,
            Utc::now(),
            true,
            &default_options(),
        )
        .expect("send draft");
        assert!(outcome.sent && outcome.draft_deleted);
        assert!(outcome.body_is_html);
        assert!(transport.item_ops_requests().is_empty());
        let sent = transport.sent_mail();
        assert_eq!(sent.len(), 1);
        let mime_text = String::from_utf8_lossy(&sent[0].0);
        assert!(mime_text.contains("text/html"), "{mime_text}");
        assert!(mime_text.contains("<b>hello html</b>"), "{mime_text}");
    }

    #[test]
    fn send_failure_keeps_draft_and_does_not_delete_or_retry() {
        let (_db, store, account_id, folder) = setup_drafts("send_fail", Some("10"));
        seed_draft(
            &store,
            account_id,
            folder.id,
            "2:old",
            "draft subject",
            &["bob@example.com"],
            &[],
            Some("secret draft body"),
            BODY_STATE_FULL,
            false,
            None,
            Vec::new(),
        );
        let plan = prepare_send(
            &store,
            account_id,
            "alice@example.com",
            "1",
            false,
            Vec::new(),
        )
        .expect("prepare send");
        let transport = MockTransport::failing_send(vec![
            MockReply::Ok(fetch_body_response("secret draft body", 1, false, "1")),
            MockReply::Ok(fetch_body_response("secret draft body", 2, false, "1")),
        ]);
        let err = execute_send(
            &store,
            &transport,
            &transport,
            &SystemRunner,
            &plan,
            SignMode::Plain,
            &SmimeConfig::default(),
            None,
            Utc::now(),
            true,
            &default_options(),
        )
        .expect_err("SendMail failure should error");
        assert!(matches!(err, Error::Network(_)), "got {err:?}");
        assert_no_secret(&err, "secret draft body");
        assert_eq!(transport.sent_mail().len(), 1, "SendMail must not retry");
        assert!(
            transport.sync_requests().is_empty(),
            "must not delete draft"
        );
        assert!(store
            .get_message_by_server_id(folder.id, "2:old")
            .unwrap()
            .is_some());
        assert_eq!(
            store.get_sync_key(folder.id).unwrap().as_deref(),
            Some("10")
        );
    }

    #[test]
    fn send_success_delete_failure_returns_ok_partial_and_never_resends() {
        let (_db, store, account_id, folder) = setup_drafts("send_delete_fail", Some("10"));
        seed_draft(
            &store,
            account_id,
            folder.id,
            "2:old",
            "draft subject",
            &["bob@example.com"],
            &[],
            Some("secret draft body"),
            BODY_STATE_FULL,
            false,
            None,
            Vec::new(),
        );
        let plan = prepare_send(
            &store,
            account_id,
            "alice@example.com",
            "1",
            false,
            Vec::new(),
        )
        .expect("prepare send");
        let transport = configure_reply(vec![
            MockReply::Ok(fetch_body_response("secret draft body", 1, false, "1")),
            MockReply::Ok(fetch_body_response("secret draft body", 2, false, "1")),
            delete_echo("2:old", "10", 2),
        ]);
        let outcome = execute_send(
            &store,
            &transport,
            &transport,
            &SystemRunner,
            &plan,
            SignMode::Plain,
            &SmimeConfig::default(),
            None,
            Utc::now(),
            true,
            &default_options(),
        )
        .expect("partial success must be Ok");
        assert!(outcome.sent);
        assert!(!outcome.draft_deleted);
        assert!(!outcome.local_removed);
        let warning = outcome.warning.expect("warning");
        assert!(warning.contains("message was sent"), "{warning}");
        assert!(
            warning.contains("eas-cli draft delete 2:old --id"),
            "{warning}"
        );
        assert!(warning.contains("do not re-run `draft send`"), "{warning}");
        assert_no_secret(&Error::Protocol(warning), "secret draft body");
        assert_eq!(
            transport.sent_mail().len(),
            1,
            "SendMail must not be retried"
        );
        let sync = transport.sync_requests();
        assert_eq!(sync.len(), 1, "one Delete attempt, no automatic retry");
        assert!(!sync[0].1);
        assert!(store
            .get_message_by_server_id(folder.id, "2:old")
            .unwrap()
            .is_some());
        assert_eq!(
            store.get_sync_key(folder.id).unwrap().as_deref(),
            Some("10")
        );
    }

    #[test]
    fn send_requires_recipient_and_missing_row_rejected_before_network() {
        let (_db, store, account_id, folder) = setup_drafts("send_recipients", Some("10"));
        seed_draft(
            &store,
            account_id,
            folder.id,
            "2:old",
            "draft subject",
            &[],
            &[],
            Some("body"),
            BODY_STATE_FULL,
            false,
            None,
            Vec::new(),
        );
        let err = prepare_send(
            &store,
            account_id,
            "alice@example.com",
            "1",
            false,
            Vec::new(),
        )
        .expect_err("no recipient should error");
        assert!(matches!(err, Error::InvalidInput(_)), "got {err:?}");
        assert!(err.to_string().contains("at least one recipient"), "{err}");

        // 仅 --bcc 也满足收件人要求（dry-run/plan 只记录数量，不联网）。
        let plan = prepare_send(
            &store,
            account_id,
            "alice@example.com",
            "1",
            false,
            vec!["hidden-bcc@example.com".to_string()],
        )
        .expect("bcc recipient");
        assert_eq!(plan.bcc.len(), 1);
        assert_eq!(plan.attachment_infos().len(), 0);

        let err = prepare_send(
            &store,
            account_id,
            "alice@example.com",
            "missing",
            true,
            vec!["bob@example.com".to_string()],
        )
        .expect_err("missing draft row should error");
        assert!(matches!(err, Error::Config(_)), "got {err:?}");
    }

    #[test]
    fn delete_success_removes_local_row_and_attachments_and_saves_key() {
        let (_db, store, account_id, folder) = setup_drafts("delete_success", Some("10"));
        let old = seed_draft(
            &store,
            account_id,
            folder.id,
            "2:old",
            "draft subject",
            &["bob@example.com"],
            &[],
            Some("body"),
            BODY_STATE_FULL,
            false,
            None,
            vec![NewAttachment {
                display_name: Some("file.txt".to_string()),
                file_reference: "2:old:1".to_string(),
                size: Some(3),
                is_inline: false,
                content_id: None,
            }],
        );
        assert_eq!(old.attachments.len(), 1);
        let prepared = prepare_delete(&store, account_id, "1", false).expect("prepare delete");
        let transport = configure_reply(vec![delete_echo("2:old", "11", 1)]);
        let outcome = execute_delete(&store, &transport, &prepared, &default_options())
            .expect("delete draft");
        assert_eq!(outcome.message_id, old.id);
        assert_eq!(outcome.server_id, "2:old");
        assert_eq!(outcome.folder, "草稿箱");
        assert_eq!(outcome.sync_key.as_deref(), Some("11"));
        assert!(store.get_message(old.id).unwrap().is_none());
        assert_eq!(store.message_count(folder.id).unwrap(), 0);
        assert_eq!(
            store.get_sync_key(folder.id).unwrap().as_deref(),
            Some("11")
        );
        let sync = transport.sync_requests();
        assert_eq!(sync.len(), 1);
        assert!(!sync[0].1, "Delete must not be retried");
        assert_eq!(request_delete_server_id(&sync[0].0), "2:old");
        assert_eq!(request_deletes_as_moves(&sync[0].0), "0");
    }

    #[test]
    fn delete_bootstraps_missing_sync_key_before_deleting() {
        let (_db, store, account_id, folder) = setup_drafts("delete_bootstrap", None);
        seed_draft(
            &store,
            account_id,
            folder.id,
            "2:old",
            "draft subject",
            &["bob@example.com"],
            &[],
            Some("body"),
            BODY_STATE_FULL,
            false,
            None,
            Vec::new(),
        );
        let prepared = prepare_delete(&store, account_id, "1", false).expect("prepare delete");
        let transport = configure_reply(vec![
            MockReply::Ok(collection_status_response("20", "1")),
            delete_echo("2:old", "21", 1),
        ]);
        execute_delete(&store, &transport, &prepared, &default_options()).expect("delete");
        let sync = transport.sync_requests();
        assert_eq!(sync.len(), 2);
        assert_eq!(request_sync_key(&sync[0].0), "0");
        assert_eq!(request_filter_type(&sync[0].0), "0");
        assert!(sync[0].1, "bootstrap Sync is idempotent");
        assert_eq!(request_sync_key(&sync[1].0), "20");
        assert!(!sync[1].1);
        assert_eq!(
            store.get_sync_key(folder.id).unwrap().as_deref(),
            Some("21")
        );
        assert_eq!(store.message_count(folder.id).unwrap(), 0);
    }

    #[test]
    fn delete_failure_leaves_local_row_and_sync_key_untouched() {
        let (_db, store, account_id, folder) = setup_drafts("delete_fail", Some("10"));
        let old = seed_draft(
            &store,
            account_id,
            folder.id,
            "2:old",
            "draft subject",
            &["bob@example.com"],
            &[],
            Some("secret body"),
            BODY_STATE_FULL,
            false,
            None,
            Vec::new(),
        );
        let prepared = prepare_delete(&store, account_id, "1", false).expect("prepare delete");
        let transport = MockTransport::new(vec![MockReply::Err("delete timeout".to_string())]);
        let err = execute_delete(&store, &transport, &prepared, &default_options())
            .expect_err("delete failure should error");
        assert!(matches!(err, Error::Network(_)), "got {err:?}");
        assert_no_secret(&err, "secret body");
        assert!(store.get_message(old.id).unwrap().is_some());
        assert_eq!(
            store.get_sync_key(folder.id).unwrap().as_deref(),
            Some("10")
        );
        let sync = transport.sync_requests();
        assert_eq!(sync.len(), 1);
        assert!(!sync[0].1);
    }
    #[test]
    fn pending_attachment_metadata_refuses_send_and_edit_keep_but_delete_allowed() {
        let (_db, store, account_id, folder) = setup_drafts("pending-attach", Some("10"));
        let old = seed_draft(
            &store,
            account_id,
            folder.id,
            "2:old",
            "subject",
            &["bob@example.com"],
            &[],
            Some("body"),
            BODY_STATE_FULL,
            false,
            None,
            Vec::new(),
        );
        store
            .execute_batch_for_test(&format!(
                "UPDATE message SET has_attachments = 1 WHERE id = {};",
                old.id
            ))
            .unwrap();
        let params = plain_draft_params(Some("changed"), None);
        let err = prepare_edit(&store, account_id, "alice@example.com", "1", false, &params)
            .expect_err("edit keep must refuse pending attachment metadata");
        assert!(matches!(err, Error::Config(_)), "got {err:?}");
        assert!(err.to_string().contains("sync -f"), "{err}");

        let err = prepare_send(
            &store,
            account_id,
            "alice@example.com",
            "1",
            false,
            Vec::new(),
        )
        .expect_err("send must refuse pending attachment metadata");
        assert!(matches!(err, Error::Config(_)), "got {err:?}");
        assert!(err.to_string().contains("sync -f"), "{err}");

        // Delete 不读取附件字节，仍允许删除。
        let prepared = prepare_delete(&store, account_id, "1", false).expect("prepare delete");
        let transport = configure_reply(vec![delete_echo("2:old", "11", 1)]);
        let outcome = execute_delete(&store, &transport, &prepared, &default_options())
            .expect("delete pending draft");
        assert!(outcome.deleted && outcome.local_removed);
        assert!(store.get_message(old.id).unwrap().is_none());
    }

    #[test]
    fn new_with_attachment_and_failed_readback_refuses_send_until_sync() {
        let (db, store, account_id, folder) = setup_drafts("pending-new", Some("10"));
        let attachment = db.dir.join("note.txt");
        fs::write(&attachment, b"abc").unwrap();
        let params = new_params(
            &["bob@example.com"],
            &[],
            "subject",
            "secret body",
            false,
            vec![attachment],
        );
        let prepared =
            prepare_new(&store, account_id, "alice@example.com", &params).expect("prepare");
        let transport = MockTransport::new(vec![
            add_echo("2:new", "10", 1),
            MockReply::Err("readback down".to_string()),
        ]);
        let outcome =
            execute_new(&store, &transport, &prepared, &default_options()).expect("created");
        let warning = outcome.warning.expect("warning");
        assert!(
            warning.contains("attachment metadata is not available"),
            "{warning}"
        );
        let stored = store
            .get_message_by_server_id(folder.id, "2:new")
            .unwrap()
            .expect("fallback row");
        assert!(stored.has_attachments);
        assert!(stored.attachments.is_empty());

        let err = prepare_send(
            &store,
            account_id,
            "alice@example.com",
            "1",
            false,
            Vec::new(),
        )
        .expect_err("send must refuse fallback row with pending attachments");
        assert!(matches!(err, Error::Config(_)), "got {err:?}");
        assert!(err.to_string().contains("sync -f"), "{err}");

        let params = plain_draft_params(Some("changed"), None);
        let err = prepare_edit(&store, account_id, "alice@example.com", "1", false, &params)
            .expect_err("edit keep must refuse fallback row with pending attachments");
        assert!(matches!(err, Error::Config(_)), "got {err:?}");
        assert!(err.to_string().contains("sync -f"), "{err}");
    }

    #[test]
    fn draft_fetch_strictly_validates_type_data_truncation_and_status() {
        let cases = vec![
            (
                "missing-data",
                MockReply::Ok(fetch_body_response_custom(None, Some("1"), false, "1")),
                "Data",
            ),
            (
                "missing-type",
                MockReply::Ok(fetch_body_response_custom(Some("old"), None, false, "1")),
                "Body Type",
            ),
            (
                "wrong-type",
                MockReply::Ok(fetch_body_response_custom(
                    Some("old"),
                    Some("2"),
                    false,
                    "1",
                )),
                "Body Type",
            ),
            (
                "truncated",
                MockReply::Ok(fetch_body_response_custom(
                    Some("old"),
                    Some("1"),
                    true,
                    "1",
                )),
                "truncated",
            ),
            (
                "bad-status",
                MockReply::Ok(fetch_body_response_custom(
                    Some("old"),
                    Some("1"),
                    false,
                    "5",
                )),
                "5",
            ),
        ];
        for (name, reply, needle) in cases {
            let (_db, store, account_id, folder) = setup_drafts(name, Some("10"));
            seed_draft(
                &store,
                account_id,
                folder.id,
                "2:old",
                "subject",
                &["bob@example.com"],
                &[],
                Some("old"),
                BODY_STATE_FULL,
                false,
                None,
                Vec::new(),
            );
            let params = plain_draft_params(Some("changed"), None);
            let prepared =
                prepare_edit(&store, account_id, "alice@example.com", "1", false, &params)
                    .expect("prepare edit");
            let transport = configure_reply(vec![reply]);
            let err = execute_edit(&store, &transport, &prepared, &default_options())
                .expect_err("invalid Fetch body must fail");
            assert!(matches!(err, Error::Protocol(_)), "{name}: {err:?}");
            assert!(err.to_string().contains(needle), "{name}: {err}");
            assert!(transport.sync_requests().is_empty(), "{name}: must not Add");
        }

        // 认证类错误必须保持 Error::Auth，不得被包装成 Protocol。
        let (_db, store, account_id, folder) = setup_drafts("fetch-auth", Some("10"));
        seed_draft(
            &store,
            account_id,
            folder.id,
            "2:old",
            "subject",
            &["bob@example.com"],
            &[],
            Some("old"),
            BODY_STATE_FULL,
            false,
            None,
            Vec::new(),
        );
        let params = plain_draft_params(Some("changed"), None);
        let prepared = prepare_edit(&store, account_id, "alice@example.com", "1", false, &params)
            .expect("prepare edit");
        let transport = MockTransport::new(vec![MockReply::AuthErr("auth down".to_string())]);
        let err = execute_edit(&store, &transport, &prepared, &default_options())
            .expect_err("auth failure");
        assert!(matches!(err, Error::Auth(_)), "got {err:?}");
        assert!(transport.sync_requests().is_empty());
    }

    #[test]
    fn sync_body_update_invalidates_cached_html_before_send() {
        let (_db, store, account_id, folder) = setup_drafts("sync-invalidate-html", Some("10"));
        seed_draft(
            &store,
            account_id,
            folder.id,
            "2:old",
            "subject",
            &["bob@example.com"],
            &[],
            Some("old body"),
            BODY_STATE_FULL,
            true,
            Some("<b>old html</b>"),
            Vec::new(),
        );
        // 同一 ServerId 的 Sync 更新正文，旧 HTML 缓存必须失效。
        let update = NewMessage {
            server_id: "2:old".to_string(),
            body_text: Some("new remote body".to_string()),
            body_state: BODY_STATE_FULL.to_string(),
            present: PresentFields {
                body: true,
                ..PresentFields::none()
            },
            ..NewMessage::default()
        };
        store.upsert_message(folder.id, &update).unwrap();
        let stored = store
            .get_message_by_server_id(folder.id, "2:old")
            .unwrap()
            .unwrap();
        assert_eq!(stored.body_html, None);
        assert_eq!(stored.html_state, BODY_STATE_MISSING);

        let plan = prepare_send(
            &store,
            account_id,
            "alice@example.com",
            "1",
            false,
            Vec::new(),
        )
        .expect("prepare send");
        let transport = configure_reply(vec![
            MockReply::Ok(fetch_body_response("new remote body", 1, false, "1")),
            MockReply::Ok(fetch_body_response("new remote body", 2, false, "1")),
            delete_echo("2:old", "11", 1),
        ]);
        let outcome = execute_send(
            &store,
            &transport,
            &transport,
            &SystemRunner,
            &plan,
            SignMode::Plain,
            &SmimeConfig::default(),
            None,
            Utc::now(),
            true,
            &default_options(),
        )
        .expect("send refreshed draft");
        assert!(outcome.sent && outcome.draft_deleted);
        assert!(outcome.local_removed);
        let sent = transport.sent_mail();
        assert_eq!(sent.len(), 1);
        let mime_text = String::from_utf8_lossy(&sent[0].0);
        assert!(mime_text.contains("new remote body"), "{mime_text}");
        assert!(!mime_text.contains("old html"), "{mime_text}");
    }

    #[test]
    fn edit_and_new_add_server_id_conflict_returns_partial_success_without_overwrite() {
        let (_db, store, account_id, folder) = setup_drafts("edit-conflict", Some("10"));
        seed_draft(
            &store,
            account_id,
            folder.id,
            "2:old",
            "old subject",
            &["bob@example.com"],
            &[],
            Some("old body"),
            BODY_STATE_FULL,
            false,
            None,
            Vec::new(),
        );
        let other = seed_draft(
            &store,
            account_id,
            folder.id,
            "2:other",
            "other subject",
            &["carol@example.com"],
            &[],
            Some("other body"),
            BODY_STATE_FULL,
            false,
            None,
            Vec::new(),
        );
        let params = plain_draft_params(Some("new subject"), Some("new body"));
        let prepared = prepare_edit(
            &store,
            account_id,
            "alice@example.com",
            "2:old",
            true,
            &params,
        )
        .expect("prepare edit");

        for conflict in ["2:old", "2:other"] {
            let transport = configure_reply(vec![add_echo(conflict, "10", 1)]);
            let outcome = execute_edit(&store, &transport, &prepared, &default_options())
                .expect("remote Add succeeded; ServerId conflict must return partial Ok");
            assert_eq!(outcome.message_id, None, "{conflict}");
            assert_eq!(outcome.server_id, conflict, "{conflict}");
            assert_eq!(outcome.old_server_id, "2:old", "{conflict}");
            assert!(!outcome.old_draft_deleted, "{conflict}");
            let warning = outcome.warning.expect("warning");
            assert!(warning.contains("created on server"), "{warning}");
            assert!(warning.contains("Do not retry `draft edit`"), "{warning}");
            assert!(warning.contains("sync -f 草稿箱"), "{warning}");
            assert!(warning.contains("--local"), "{warning}");
            assert!(
                warning.contains("not deleted") || warning.contains("old draft"),
                "{warning}"
            );
            let sync = transport.sync_requests();
            assert_eq!(sync.len(), 1, "only Add, no Delete after conflict");
            let old_row = store
                .get_message_by_server_id(folder.id, "2:old")
                .unwrap()
                .expect("old row preserved");
            assert_eq!(old_row.subject.as_deref(), Some("old subject"));
            let other_row = store
                .get_message_by_server_id(folder.id, "2:other")
                .unwrap()
                .expect("other row preserved");
            assert_eq!(other_row.subject.as_deref(), Some("other subject"));
            assert_eq!(other_row.body_text.as_deref(), Some("other body"));
            assert_eq!(store.message_count(folder.id).unwrap(), 2);
        }
        assert!(store.get_message(other.id).unwrap().is_some());

        // new 同样以 Ok + warning 返回冲突，不覆盖本地行、退出 0。
        let params = new_params(&["bob@example.com"], &[], "s", "b", false, Vec::new());
        let prepared_new =
            prepare_new(&store, account_id, "alice@example.com", &params).expect("prepare new");
        let transport = configure_reply(vec![add_echo("2:other", "10", 1)]);
        let outcome = execute_new(&store, &transport, &prepared_new, &default_options())
            .expect("remote Add succeeded; local conflict must return partial Ok");
        assert_eq!(outcome.message_id, None);
        assert_eq!(outcome.server_id, "2:other");
        assert_eq!(outcome.sync_key.as_deref(), Some("10"));
        let warning = outcome.warning.expect("warning");
        assert!(warning.contains("created on server"), "{warning}");
        assert!(warning.contains("already exists locally"), "{warning}");
        assert!(warning.contains("Do not retry `draft new`"), "{warning}");
        assert!(warning.contains("sync -f 草稿箱"), "{warning}");
        assert!(warning.contains("--local"), "{warning}");
        assert_eq!(
            transport.sync_requests().len(),
            1,
            "no readback local overwrite after conflict"
        );
        let other_row = store
            .get_message_by_server_id(folder.id, "2:other")
            .unwrap()
            .expect("other row preserved");
        assert_eq!(other_row.subject.as_deref(), Some("other subject"));
        assert_eq!(store.message_count(folder.id).unwrap(), 2);
    }

    #[test]
    fn bootstrap_anomalies_error_without_saving_key_and_do_not_add() {
        let anomalies: Vec<(&str, Vec<u8>)> = vec![
            (
                "top-status3",
                bootstrap_response_with(Some("3"), Some("1"), Some("2"), Some("1")),
            ),
            (
                "collection-status3",
                bootstrap_response_with(Some("1"), Some("1"), Some("2"), Some("3")),
            ),
            (
                "collection-mismatch",
                bootstrap_response_with(None, Some("1"), Some("9"), Some("1")),
            ),
            (
                "collection-missing",
                bootstrap_response_with(None, Some("1"), None, Some("1")),
            ),
            (
                "key-zero",
                bootstrap_response_with(None, Some("0"), Some("2"), Some("1")),
            ),
            (
                "key-missing",
                bootstrap_response_with(None, None, Some("2"), Some("1")),
            ),
            (
                "status-missing",
                bootstrap_response_with(None, Some("1"), Some("2"), None),
            ),
        ];
        for (name, bytes) in anomalies {
            let (_db, store, account_id, folder) = setup_drafts(name, None);
            let params = new_params(&["bob@example.com"], &[], "s", "b", false, Vec::new());
            let prepared =
                prepare_new(&store, account_id, "alice@example.com", &params).expect("prepare");
            let transport = configure_reply(vec![MockReply::Ok(bytes)]);
            let err = execute_new(&store, &transport, &prepared, &default_options())
                .expect_err("anomalous bootstrap must fail");
            assert!(matches!(err, Error::Protocol(_)), "{name}: {err:?}");
            assert_eq!(transport.sync_requests().len(), 1, "{name}: no Add");
            assert!(store.get_sync_key(folder.id).unwrap().is_none(), "{name}");
            assert_eq!(store.message_count(folder.id).unwrap(), 0, "{name}");
        }
    }

    #[test]
    fn send_redacts_body_and_bcc_echoed_in_sendmail_error_and_delete_warning() {
        let (_db, store, account_id, folder) = setup_drafts("echo-redact", Some("10"));
        seed_draft(
            &store,
            account_id,
            folder.id,
            "2:old",
            "subject",
            &["bob@example.com"],
            &[],
            Some("super secret body text"),
            BODY_STATE_FULL,
            false,
            None,
            Vec::new(),
        );
        let bcc = vec!["hidden-recipient@example.com".to_string()];
        let plan = prepare_send(
            &store,
            account_id,
            "alice@example.com",
            "1",
            false,
            bcc.clone(),
        )
        .expect("prepare send");

        let echo =
            "HTTP 500 echoed body: super secret body text and bcc hidden-recipient@example.com";
        let transport = MockTransport::failing_send_with_echo(
            vec![
                MockReply::Ok(fetch_body_response("super secret body text", 1, false, "1")),
                MockReply::Ok(fetch_body_response("super secret body text", 2, false, "1")),
            ],
            echo,
        );
        let err = execute_send(
            &store,
            &transport,
            &transport,
            &SystemRunner,
            &plan,
            SignMode::Plain,
            &SmimeConfig::default(),
            None,
            Utc::now(),
            true,
            &default_options(),
        )
        .expect_err("SendMail failure");
        assert!(matches!(err, Error::Network(_)), "got {err:?}");
        let text = err.to_string();
        assert!(!text.contains("super secret body text"), "{text}");
        assert!(!text.contains("hidden-recipient@example.com"), "{text}");
        assert!(text.contains("[redacted]"), "{text}");
        assert!(store
            .get_message_by_server_id(folder.id, "2:old")
            .unwrap()
            .is_some());

        // 发送成功但删草稿返回服务端回显错误：warning 同样脱敏。
        let transport = configure_reply(vec![
            MockReply::Ok(fetch_body_response("super secret body text", 1, false, "1")),
            MockReply::Ok(fetch_body_response("super secret body text", 2, false, "1")),
            MockReply::Err(echo.to_string()),
        ]);
        let outcome = execute_send(
            &store,
            &transport,
            &transport,
            &SystemRunner,
            &plan,
            SignMode::Plain,
            &SmimeConfig::default(),
            None,
            Utc::now(),
            true,
            &default_options(),
        )
        .expect("sent with delete warning");
        assert!(outcome.sent && !outcome.draft_deleted);
        let warning = outcome.warning.expect("warning");
        assert!(!warning.contains("super secret body text"), "{warning}");
        assert!(
            !warning.contains("hidden-recipient@example.com"),
            "{warning}"
        );
        assert!(warning.contains("[redacted]"), "{warning}");
    }

    #[test]
    fn draft_errors_and_warnings_redact_short_echoed_body_at_all_call_sites() {
        let secret = "秘密";
        let echo = "HTTP 500 echoed: 秘密";

        // (1) draft new 的 Add 传输错误：分类不变、本地 context 保留、正文不泄漏。
        {
            let (_db, store, account_id, folder) = setup_drafts("short-echo-new-add", Some("10"));
            let params = new_params(&["bob@example.com"], &[], "s", secret, false, Vec::new());
            let prepared =
                prepare_new(&store, account_id, "alice@example.com", &params).expect("prepare");
            let transport = MockTransport::new(vec![MockReply::Err(echo.to_string())]);
            let err = execute_new(&store, &transport, &prepared, &default_options())
                .expect_err("Add transport failure");
            assert!(matches!(err, Error::Network(_)), "got {err:?}");
            let text = err.to_string();
            assert!(!text.contains(secret), "{text}");
            assert!(text.contains("[redacted]"), "{text}");
            assert!(text.contains("Draft Sync Add"), "{text}");
            assert_eq!(transport.sync_requests().len(), 1);
            assert_eq!(store.message_count(folder.id).unwrap(), 0);
        }

        // (2) draft edit 的 Add 传输错误：分类不变、旧草稿保留、不泄漏正文。
        {
            let (_db, store, account_id, folder) = setup_drafts("short-echo-edit-add", Some("10"));
            seed_draft(
                &store,
                account_id,
                folder.id,
                "2:old",
                "old subject",
                &["bob@example.com"],
                &[],
                Some("old body"),
                BODY_STATE_FULL,
                false,
                None,
                Vec::new(),
            );
            let params = plain_draft_params(Some("new subject"), Some(secret));
            let prepared = prepare_edit(
                &store,
                account_id,
                "alice@example.com",
                "2:old",
                true,
                &params,
            )
            .expect("prepare edit");
            let transport = MockTransport::new(vec![MockReply::Err(echo.to_string())]);
            let err = execute_edit(&store, &transport, &prepared, &default_options())
                .expect_err("edit Add transport failure");
            assert!(matches!(err, Error::Network(_)), "got {err:?}");
            let text = err.to_string();
            assert!(!text.contains(secret), "{text}");
            assert!(text.contains("[redacted]"), "{text}");
            assert!(text.contains("Draft Sync Add"), "{text}");
            assert_eq!(transport.sync_requests().len(), 1);
            assert!(store
                .get_message_by_server_id(folder.id, "2:old")
                .unwrap()
                .is_some());
        }

        // (3) draft send 的 SendMail 回显错误：分类不变、正文不泄漏、草稿保留。
        {
            let (_db, store, account_id, folder) = setup_drafts("short-echo-send-mail", Some("10"));
            seed_draft(
                &store,
                account_id,
                folder.id,
                "2:old",
                "draft subject",
                &["bob@example.com"],
                &[],
                Some(secret),
                BODY_STATE_FULL,
                false,
                None,
                Vec::new(),
            );
            let plan = prepare_send(
                &store,
                account_id,
                "alice@example.com",
                "1",
                false,
                Vec::new(),
            )
            .expect("prepare send");
            let transport = MockTransport::failing_send_with_echo(
                vec![
                    MockReply::Ok(fetch_body_response(secret, 1, false, "1")),
                    MockReply::Ok(fetch_body_response(secret, 2, false, "1")),
                ],
                echo,
            );
            let err = execute_send(
                &store,
                &transport,
                &transport,
                &SystemRunner,
                &plan,
                SignMode::Plain,
                &SmimeConfig::default(),
                None,
                Utc::now(),
                true,
                &default_options(),
            )
            .expect_err("SendMail echoed failure");
            assert!(matches!(err, Error::Network(_)), "got {err:?}");
            let text = err.to_string();
            assert!(text.ends_with("[redacted]"), "{text}");
            assert!(!text.contains("HTTP 500 echoed"), "{text}");
            assert!(!text.contains(secret), "{text}");
            assert!(store
                .get_message_by_server_id(folder.id, "2:old")
                .unwrap()
                .is_some());
        }

        // (4) 发送成功但删草稿回显短正文：warning 脱敏且保留恢复指引。
        {
            let (_db, store, account_id, folder) =
                setup_drafts("short-echo-send-delete", Some("10"));
            seed_draft(
                &store,
                account_id,
                folder.id,
                "2:old",
                "draft subject",
                &["bob@example.com"],
                &[],
                Some(secret),
                BODY_STATE_FULL,
                false,
                None,
                Vec::new(),
            );
            let plan = prepare_send(
                &store,
                account_id,
                "alice@example.com",
                "1",
                false,
                Vec::new(),
            )
            .expect("prepare send");
            let transport = configure_reply(vec![
                MockReply::Ok(fetch_body_response(secret, 1, false, "1")),
                MockReply::Ok(fetch_body_response(secret, 2, false, "1")),
                MockReply::Err(echo.to_string()),
            ]);
            let outcome = execute_send(
                &store,
                &transport,
                &transport,
                &SystemRunner,
                &plan,
                SignMode::Plain,
                &SmimeConfig::default(),
                None,
                Utc::now(),
                true,
                &default_options(),
            )
            .expect("partial success must be Ok");
            assert!(outcome.sent);
            assert!(!outcome.draft_deleted && !outcome.local_removed);
            let warning = outcome.warning.expect("warning");
            assert!(!warning.contains(secret), "{warning}");
            assert!(warning.contains("[redacted]"), "{warning}");
            assert!(warning.contains("message was sent"), "{warning}");
            assert!(warning.contains("do not re-run `draft send`"), "{warning}");
            assert!(
                warning.contains("eas-cli draft delete 2:old --id"),
                "{warning}"
            );
            assert!(warning.contains("sync -f 草稿箱"), "{warning}");
            assert!(store
                .get_message_by_server_id(folder.id, "2:old")
                .unwrap()
                .is_some());
        }

        // (5) edit 删旧草稿回显短正文：Ok 部分成功、warning 脱敏且保留恢复指引。
        {
            let (_db, store, account_id, folder) =
                setup_drafts("short-echo-edit-delete", Some("10"));
            seed_draft(
                &store,
                account_id,
                folder.id,
                "2:old",
                "old subject",
                &["bob@example.com"],
                &[],
                Some("old body"),
                BODY_STATE_FULL,
                false,
                None,
                Vec::new(),
            );
            let params = plain_draft_params(Some("new subject"), Some(secret));
            let prepared = prepare_edit(
                &store,
                account_id,
                "alice@example.com",
                "2:old",
                true,
                &params,
            )
            .expect("prepare edit");
            let transport = configure_reply(vec![
                add_echo("2:new", "10", 1),
                MockReply::Err(echo.to_string()),
            ]);
            let outcome = execute_edit(&store, &transport, &prepared, &default_options())
                .expect("remote Add succeeded; delete failure must be partial Ok");
            assert!(!outcome.old_draft_deleted);
            let warning = outcome.warning.expect("warning");
            assert!(!warning.contains(secret), "{warning}");
            assert!(warning.contains("[redacted]"), "{warning}");
            assert!(warning.contains("new draft 2:new"), "{warning}");
            assert!(
                warning.contains("deleting old draft 2:old failed"),
                "{warning}"
            );
            assert!(warning.contains("Do not retry `draft edit`"), "{warning}");
            assert!(warning.contains("sync -f 草稿箱"), "{warning}");
            assert!(store
                .get_message_by_server_id(folder.id, "2:old")
                .unwrap()
                .is_some());
        }

        // (6) readback 增量 Sync 回显短正文：warning 脱敏且保留 sync 指引。
        {
            let (_db, store, account_id, folder) = setup_drafts("short-echo-readback", Some("10"));
            let params = new_params(
                &["bob@example.com"],
                &[],
                "subject",
                secret,
                false,
                Vec::new(),
            );
            let prepared =
                prepare_new(&store, account_id, "alice@example.com", &params).expect("prepare");
            let transport = configure_reply(vec![
                add_echo("2:new", "10", 1),
                MockReply::Err(echo.to_string()),
            ]);
            let outcome = execute_new(&store, &transport, &prepared, &default_options())
                .expect("created; readback warning must be Ok");
            let warning = outcome.warning.expect("warning");
            assert!(!warning.contains(secret), "{warning}");
            assert!(warning.contains("[redacted]"), "{warning}");
            assert!(
                warning.contains("draft incremental sync failed"),
                "{warning}"
            );
            assert!(warning.contains("sync -f 草稿箱"), "{warning}");
            assert!(store
                .get_message_by_server_id(folder.id, "2:new")
                .unwrap()
                .is_some());
        }

        // (7) 删除本地行失败 warning（服务端已删）不含正文时保留本地诊断与 --local 恢复指引。
        {
            let (_db, store, account_id, folder) =
                setup_drafts("short-echo-send-local-cleanup", Some("10"));
            seed_draft(
                &store,
                account_id,
                folder.id,
                "2:old",
                "subject",
                &["bob@example.com"],
                &[],
                Some(secret),
                BODY_STATE_FULL,
                false,
                None,
                Vec::new(),
            );
            store
                .execute_batch_for_test(
                    "CREATE TRIGGER fail_send_delete_local BEFORE DELETE ON message
                     WHEN OLD.server_id = '2:old'
                     BEGIN SELECT RAISE(ABORT, 'injected short-body cleanup failure'); END;",
                )
                .unwrap();
            let plan = prepare_send(
                &store,
                account_id,
                "alice@example.com",
                "1",
                false,
                Vec::new(),
            )
            .expect("prepare send");
            let transport = configure_reply(vec![
                MockReply::Ok(fetch_body_response(secret, 1, false, "1")),
                MockReply::Ok(fetch_body_response(secret, 2, false, "1")),
                delete_echo("2:old", "11", 1),
            ]);
            let outcome = execute_send(
                &store,
                &transport,
                &transport,
                &SystemRunner,
                &plan,
                SignMode::Plain,
                &SmimeConfig::default(),
                None,
                Utc::now(),
                true,
                &default_options(),
            )
            .expect("sent with local cleanup warning");
            assert!(outcome.sent && outcome.draft_deleted && !outcome.local_removed);
            let warning = outcome.warning.expect("warning");
            assert!(!warning.contains(secret), "{warning}");
            assert!(
                warning.contains("injected short-body cleanup failure"),
                "{warning}"
            );
            assert!(!warning.contains("[redacted]"), "{warning}");
            assert!(warning.contains("Do not re-run `draft send`"), "{warning}");
            assert!(
                warning.contains("draft delete 2:old --id --local"),
                "{warning}"
            );
            assert_eq!(store.message_count(folder.id).unwrap(), 1);
        }

        // (8) 正常本地错误在短正文下仍保留原有信息（SyncKey invalid / S/MIME / 无收件人）。
        {
            let (_db, store, account_id, _folder) =
                setup_drafts("short-body-local-errors", Some("10"));
            let params = new_params(&["bob@example.com"], &[], "s", secret, false, Vec::new());
            let prepared =
                prepare_new(&store, account_id, "alice@example.com", &params).expect("prepare");
            let transport =
                MockTransport::new(vec![MockReply::Ok(STATUS3_RESPONSE_FIXTURE.to_vec())]);
            let err = execute_new(&store, &transport, &prepared, &default_options())
                .expect_err("status 3 must remain an error");
            assert!(matches!(err, Error::Protocol(_)), "got {err:?}");
            let text = err.to_string();
            assert!(text.contains("SyncKey is invalid"), "{text}");
            assert!(text.contains("sync -f 草稿箱"), "{text}");
            assert!(!text.contains(secret), "{text}");
        }
        {
            let (_db, store, account_id, folder) =
                setup_drafts("short-body-smime-error", Some("10"));
            seed_draft(
                &store,
                account_id,
                folder.id,
                "2:old",
                "subject",
                &["bob@example.com"],
                &[],
                Some(secret),
                BODY_STATE_FULL,
                false,
                None,
                vec![NewAttachment {
                    display_name: Some("smime.p7m".to_string()),
                    file_reference: "2:old:1".to_string(),
                    size: Some(1),
                    is_inline: false,
                    content_id: None,
                }],
            );
            let err = prepare_send(
                &store,
                account_id,
                "alice@example.com",
                "1",
                false,
                Vec::new(),
            )
            .expect_err("S/MIME send rejected");
            assert!(matches!(err, Error::InvalidInput(_)), "got {err:?}");
            assert!(err.to_string().contains("S/MIME"), "{err}");
            let params = plain_draft_params(Some("changed"), None);
            let err = prepare_edit(
                &store,
                account_id,
                "alice@example.com",
                "2:old",
                true,
                &params,
            )
            .expect_err("S/MIME edit rejected");
            assert!(matches!(err, Error::InvalidInput(_)), "got {err:?}");
            assert!(err.to_string().contains("S/MIME"), "{err}");
        }
        {
            let (_db, store, account_id, folder) =
                setup_drafts("short-body-no-recipient-error", Some("10"));
            seed_draft(
                &store,
                account_id,
                folder.id,
                "2:old",
                "subject",
                &[],
                &[],
                Some(secret),
                BODY_STATE_FULL,
                false,
                None,
                Vec::new(),
            );
            let err = prepare_send(
                &store,
                account_id,
                "alice@example.com",
                "1",
                false,
                Vec::new(),
            )
            .expect_err("no recipient rejected");
            assert!(matches!(err, Error::InvalidInput(_)), "got {err:?}");
            assert!(err.to_string().contains("at least one recipient"), "{err}");
        }
    }

    #[test]
    fn short_body_non_echo_errors_keep_diagnostic_details_and_classification() {
        // Bootstrap 网络错误不含短正文：保留详情与 Network 分类，不整段脱敏。
        {
            let (_db, store, account_id, folder) =
                setup_drafts("short-body-non-echo-bootstrap", None);
            let params = new_params(&["bob@example.com"], &[], "s", "x", false, Vec::new());
            let prepared =
                prepare_new(&store, account_id, "alice@example.com", &params).expect("prepare");
            let transport =
                MockTransport::new(vec![MockReply::Err("connection refused".to_string())]);
            let err = execute_new(&store, &transport, &prepared, &default_options())
                .expect_err("bootstrap failure");
            assert!(matches!(err, Error::Network(_)), "got {err:?}");
            let text = err.to_string();
            assert!(text.contains("Draft SyncKey bootstrap"), "{text}");
            assert!(text.contains("connection refused"), "{text}");
            assert!(!text.contains("[redacted]"), "{text}");
            assert_eq!(transport.sync_requests().len(), 1);
            assert!(store.get_sync_key(folder.id).unwrap().is_none());
            assert_eq!(store.message_count(folder.id).unwrap(), 0);
        }

        // Add 网络错误不含短正文：保留详情与 Network 分类。
        {
            let (_db, store, account_id, folder) =
                setup_drafts("short-body-non-echo-add", Some("10"));
            let params = new_params(&["bob@example.com"], &[], "s", "x", false, Vec::new());
            let prepared =
                prepare_new(&store, account_id, "alice@example.com", &params).expect("prepare");
            let transport =
                MockTransport::new(vec![MockReply::Err("connection reset by peer".to_string())]);
            let err = execute_new(&store, &transport, &prepared, &default_options())
                .expect_err("Add failure");
            assert!(matches!(err, Error::Network(_)), "got {err:?}");
            let text = err.to_string();
            assert!(text.contains("Draft Sync Add"), "{text}");
            assert!(text.contains("connection reset by peer"), "{text}");
            assert!(!text.contains("[redacted]"), "{text}");
            assert_eq!(transport.sync_requests().len(), 1);
            assert_eq!(store.message_count(folder.id).unwrap(), 0);
        }

        // 短正文 + SyncKey 失效：保留原有诊断与恢复指引及 Protocol 分类。
        {
            let (_db, store, account_id, _folder) =
                setup_drafts("short-body-non-echo-status3", Some("10"));
            let params = new_params(&["bob@example.com"], &[], "s", "x", false, Vec::new());
            let prepared =
                prepare_new(&store, account_id, "alice@example.com", &params).expect("prepare");
            let transport =
                MockTransport::new(vec![MockReply::Ok(STATUS3_RESPONSE_FIXTURE.to_vec())]);
            let err = execute_new(&store, &transport, &prepared, &default_options())
                .expect_err("status 3");
            assert!(matches!(err, Error::Protocol(_)), "got {err:?}");
            let text = err.to_string();
            assert!(text.contains("SyncKey is invalid"), "{text}");
            assert!(text.contains("sync -f 草稿箱"), "{text}");
            assert!(!text.contains("[redacted]"), "{text}");
        }

        // SendMail 网络错误不含短正文：保留详情与 Network 分类、草稿保留。
        {
            let (_db, store, account_id, folder) =
                setup_drafts("short-body-non-echo-send", Some("10"));
            seed_draft(
                &store,
                account_id,
                folder.id,
                "2:old",
                "draft subject",
                &["bob@example.com"],
                &[],
                Some("x"),
                BODY_STATE_FULL,
                false,
                None,
                Vec::new(),
            );
            let plan = prepare_send(
                &store,
                account_id,
                "alice@example.com",
                "1",
                false,
                Vec::new(),
            )
            .expect("prepare send");
            let transport = MockTransport::failing_send_with_echo(
                vec![
                    MockReply::Ok(fetch_body_response("x", 1, false, "1")),
                    MockReply::Ok(fetch_body_response("x", 2, false, "1")),
                ],
                "connection refused",
            );
            let err = execute_send(
                &store,
                &transport,
                &transport,
                &SystemRunner,
                &plan,
                SignMode::Plain,
                &SmimeConfig::default(),
                None,
                Utc::now(),
                true,
                &default_options(),
            )
            .expect_err("SendMail failure");
            assert!(matches!(err, Error::Network(_)), "got {err:?}");
            let text = err.to_string();
            assert!(text.contains("connection refused"), "{text}");
            assert!(!text.contains("[redacted]"), "{text}");
            assert!(store
                .get_message_by_server_id(folder.id, "2:old")
                .unwrap()
                .is_some());
        }
    }

    #[test]
    fn draft_redacts_normalized_truncated_and_html_escaped_server_echoes() {
        let long = "L".repeat(300);
        let cases = [
            (
                "secret\tmore".to_string(),
                "HTTP 500 echoed: secret more".to_string(),
            ),
            (
                long.clone(),
                format!("HTTP 500 echoed: {}...", "L".repeat(256)),
            ),
            (
                "secret & more".to_string(),
                "HTTP 500 echoed: secret &amp; more".to_string(),
            ),
            ("a&b".to_string(), "HTTP 500 echoed: a&amp;b".to_string()),
        ];
        for (index, (body, echo)) in cases.iter().enumerate() {
            let (_db, store, account_id, folder) =
                setup_drafts(&format!("draft-redact-transforms-{index}"), Some("10"));
            let params = new_params(&["bob@example.com"], &[], "s", body, false, Vec::new());
            let prepared =
                prepare_new(&store, account_id, "alice@example.com", &params).expect("prepare");
            let transport = MockTransport::new(vec![MockReply::Err(echo.clone())]);
            let err = execute_new(&store, &transport, &prepared, &default_options())
                .expect_err("echoed server error");
            assert!(matches!(err, Error::Network(_)), "got {err:?}");
            let text = err.to_string();
            assert!(text.contains("Draft Sync Add"), "{text}");
            assert!(text.contains("[redacted]"), "{text}");
            assert!(!text.contains("secret"), "{text}");
            assert!(!text.contains("&amp;"), "{text}");
            assert!(!text.contains("a&b"), "{text}");
            assert!(!text.contains(&long[..32]), "{text}");
            assert_eq!(store.message_count(folder.id).unwrap(), 0);
        }

        // 短敏感串未命中时保留本地诊断文本与错误分类。
        let (_db, store, account_id, _folder) = setup_drafts("draft-redact-non-echo", Some("10"));
        let params = new_params(&["bob@example.com"], &[], "s", "a&b", false, Vec::new());
        let prepared =
            prepare_new(&store, account_id, "alice@example.com", &params).expect("prepare");
        let transport = MockTransport::new(vec![MockReply::Err("connection refused".to_string())]);
        let err = execute_new(&store, &transport, &prepared, &default_options())
            .expect_err("network failure");
        assert!(matches!(err, Error::Network(_)), "got {err:?}");
        let text = err.to_string();
        assert!(text.contains("Draft Sync Add"), "{text}");
        assert!(text.contains("connection refused"), "{text}");
        assert!(!text.contains("[redacted]"), "{text}");
    }

    #[test]
    fn real_transport_draft_add_and_edit_500_never_echo_transformed_body() {
        use crate::eas::transport::{
            test_support::{MockResponse, MockServer},
            Scheme, Transport, TransportConfig,
        };
        use std::time::Duration;

        let long = "L".repeat(300);
        let cases = [
            (
                "secret\tmore".to_string(),
                false,
                "HTTP 500 echoed: secret\tmore".to_string(),
            ),
            (long.clone(), false, format!("HTTP 500 echoed: {long}")),
            (
                "secret & more".to_string(),
                true,
                "HTTP 500 echoed: secret &amp; more".to_string(),
            ),
            (
                "a&b".to_string(),
                true,
                "HTTP 500 echoed: a&amp;b".to_string(),
            ),
        ];
        let make_transport = |server: &MockServer| {
            Transport::new(
                TransportConfig::new(
                    server.host(),
                    "alice@example.com",
                    "fake-pass-123",
                    "eascli-draft-test",
                    "eascli",
                )
                .with_scheme(Scheme::Http)
                .with_timeout(Duration::from_secs(2))
                .with_retry(3, Duration::ZERO),
            )
        };
        let assert_no_leak = |text: &str, body: &str| {
            assert!(!text.contains("echoed"), "{text}");
            assert!(!text.contains("secret"), "{text}");
            assert!(!text.contains("&amp;"), "{text}");
            assert!(!text.contains("a&b"), "{text}");
            assert!(!text.contains(&long[..32]), "{text}");
            assert!(!text.contains(body), "{text}");
        };

        for (index, (body, html, response)) in cases.iter().enumerate() {
            let server = MockServer::start(vec![MockResponse::status(500, response.clone())]);
            let transport = make_transport(&server);
            let (_db, store, account_id, folder) =
                setup_drafts(&format!("real-draft-new-{index}"), Some("10"));
            let params = new_params(
                &["bob@example.com"],
                &[],
                "subject",
                body,
                *html,
                Vec::new(),
            );
            let prepared =
                prepare_new(&store, account_id, "alice@example.com", &params).expect("prepare");
            let err = execute_new(&store, &transport, &prepared, &default_options())
                .expect_err("Add HTTP 500");
            assert!(matches!(err, Error::Protocol(_)), "got {err:?}");
            let text = err.to_string();
            assert!(text.contains("500"), "{text}");
            assert!(text.contains("Draft Sync Add"), "{text}");
            assert_no_leak(&text, body);
            assert_eq!(server.request_count(), 1, "Add must not retry");
            assert_eq!(store.message_count(folder.id).unwrap(), 0);
            assert_eq!(
                store.get_sync_key(folder.id).unwrap().as_deref(),
                Some("10")
            );
        }

        for (index, (body, html, response)) in cases.iter().enumerate() {
            let server = MockServer::start(vec![MockResponse::status(500, response.clone())]);
            let transport = make_transport(&server);
            let (_db, store, account_id, folder) =
                setup_drafts(&format!("real-draft-edit-{index}"), Some("10"));
            seed_draft(
                &store,
                account_id,
                folder.id,
                "2:old",
                "old subject",
                &["bob@example.com"],
                &[],
                Some("old body"),
                BODY_STATE_FULL,
                false,
                None,
                Vec::new(),
            );
            let params = DraftEditParams {
                to: None,
                cc: None,
                subject: Some("new subject".to_string()),
                body: Some(body.clone()),
                html: Some(*html),
                attachments: DraftAttachmentEdit::Keep,
            };
            let prepared = prepare_edit(
                &store,
                account_id,
                "alice@example.com",
                "2:old",
                true,
                &params,
            )
            .expect("prepare edit");
            let err = execute_edit(&store, &transport, &prepared, &default_options())
                .expect_err("edit Add HTTP 500");
            assert!(matches!(err, Error::Protocol(_)), "got {err:?}");
            let text = err.to_string();
            assert!(text.contains("500"), "{text}");
            assert!(text.contains("Draft Sync Add"), "{text}");
            assert_no_leak(&text, body);
            assert_eq!(server.request_count(), 1, "edit Add must not retry");
            assert_eq!(store.message_count(folder.id).unwrap(), 1);
            assert!(store
                .get_message_by_server_id(folder.id, "2:old")
                .unwrap()
                .is_some());
        }

        // Delete 写请求同样不回显响应体摘要。
        {
            let server = MockServer::start(vec![MockResponse::status(
                500,
                "HTTP 500 echoed: secret &amp; more",
            )]);
            let transport = make_transport(&server);
            let (_db, store, account_id, folder) =
                setup_drafts("real-draft-delete-500", Some("10"));
            seed_draft(
                &store,
                account_id,
                folder.id,
                "2:old",
                "old subject",
                &["bob@example.com"],
                &[],
                Some("old body"),
                BODY_STATE_FULL,
                false,
                None,
                Vec::new(),
            );
            let prepared = prepare_delete(&store, account_id, "1", false).expect("prepare delete");
            let err = execute_delete(&store, &transport, &prepared, &default_options())
                .expect_err("Delete HTTP 500");
            assert!(matches!(err, Error::Protocol(_)), "got {err:?}");
            let text = err.to_string();
            assert!(text.contains("500"), "{text}");
            assert!(!text.contains("echoed"), "{text}");
            assert!(!text.contains("secret"), "{text}");
            assert!(!text.contains("&amp;"), "{text}");
            assert_eq!(server.request_count(), 1, "Delete must not retry");
            assert_eq!(store.message_count(folder.id).unwrap(), 1);
        }
    }

    #[test]
    fn real_transport_draft_add_302_never_echoes_location() {
        use crate::eas::transport::{
            test_support::{MockResponse, MockServer},
            Scheme, Transport, TransportConfig,
        };
        use std::time::Duration;

        let location = "http://evil.example/next?body=secret%09more&html=secret%20%26%20more&bcc=hidden%40example.com&raw=hidden@example.com";
        let make_transport = |server: &MockServer| {
            Transport::new(
                TransportConfig::new(
                    server.host(),
                    "alice@example.com",
                    "fake-pass-123",
                    "eascli-draft-test",
                    "eascli",
                )
                .with_scheme(Scheme::Http)
                .with_timeout(Duration::from_secs(2))
                .with_retry(3, Duration::ZERO),
            )
        };
        let assert_no_location_leak = |text: &str| {
            assert!(text.contains("302"), "{text}");
            assert!(text.contains("redirect not followed"), "{text}");
            for forbidden in [
                "Location",
                "evil.example",
                "/next",
                "secret",
                "secret%09more",
                "secret%20%26%20more",
                "hidden",
                "hidden%40example.com",
                "hidden@example.com",
            ] {
                assert!(!text.contains(forbidden), "{forbidden}: {text}");
            }
        };

        // draft new 的 Sync Add 返回 3xx：不跟随、不重试、不回显 Location。
        {
            let server = MockServer::start(vec![
                MockResponse::status(302, "echoed secret more").header("Location", location),
                MockResponse::ok(Vec::new()),
            ]);
            let transport = make_transport(&server);
            let (_db, store, account_id, folder) = setup_drafts("real-draft-new-302", Some("10"));
            let params = new_params(
                &["bob@example.com"],
                &[],
                "subject",
                "secret\tmore",
                false,
                Vec::new(),
            );
            let prepared =
                prepare_new(&store, account_id, "alice@example.com", &params).expect("prepare");
            let err = execute_new(&store, &transport, &prepared, &default_options())
                .expect_err("Add 302");
            assert!(matches!(err, Error::Protocol(_)), "got {err:?}");
            let text = err.to_string();
            assert!(text.contains("Draft Sync Add"), "{text}");
            assert_no_location_leak(&text);
            assert_eq!(server.request_count(), 1, "Add must not retry/follow");
            assert_eq!(store.message_count(folder.id).unwrap(), 0);
        }

        // draft edit 的 Sync Add 返回 3xx：同样不回显 Location，旧草稿保留。
        {
            let server = MockServer::start(vec![
                MockResponse::status(302, "echoed secret more").header("Location", location),
                MockResponse::ok(Vec::new()),
            ]);
            let transport = make_transport(&server);
            let (_db, store, account_id, folder) = setup_drafts("real-draft-edit-302", Some("10"));
            seed_draft(
                &store,
                account_id,
                folder.id,
                "2:old",
                "old subject",
                &["bob@example.com"],
                &[],
                Some("old body"),
                BODY_STATE_FULL,
                false,
                None,
                Vec::new(),
            );
            let params = DraftEditParams {
                to: None,
                cc: None,
                subject: Some("new subject".to_string()),
                body: Some("secret & more".to_string()),
                html: Some(true),
                attachments: DraftAttachmentEdit::Keep,
            };
            let prepared = prepare_edit(
                &store,
                account_id,
                "alice@example.com",
                "2:old",
                true,
                &params,
            )
            .expect("prepare edit");
            let err = execute_edit(&store, &transport, &prepared, &default_options())
                .expect_err("edit Add 302");
            assert!(matches!(err, Error::Protocol(_)), "got {err:?}");
            let text = err.to_string();
            assert!(text.contains("Draft Sync Add"), "{text}");
            assert_no_location_leak(&text);
            assert_eq!(server.request_count(), 1, "edit Add must not retry/follow");
            assert_eq!(store.message_count(folder.id).unwrap(), 1);
            assert!(store
                .get_message_by_server_id(folder.id, "2:old")
                .unwrap()
                .is_some());
        }
    }

    #[test]
    fn draft_send_and_edit_preserve_display_name_addresses() {
        let (_db, store, account_id, folder) = setup_drafts("display-names", Some("10"));
        seed_draft(
            &store,
            account_id,
            folder.id,
            "2:old",
            "subject",
            &["Bob <bob@example.com>"],
            &["Carol Smith <carol@example.com>"],
            Some("hello"),
            BODY_STATE_FULL,
            false,
            None,
            Vec::new(),
        );
        let plan = prepare_send(
            &store,
            account_id,
            "Alice <alice@example.com>",
            "1",
            false,
            Vec::new(),
        )
        .expect("prepare send");
        let transport = configure_reply(vec![
            MockReply::Ok(fetch_body_response("hello", 1, false, "1")),
            MockReply::Ok(fetch_body_response("hello", 2, false, "1")),
            delete_echo("2:old", "11", 1),
        ]);
        let outcome = execute_send(
            &store,
            &transport,
            &transport,
            &SystemRunner,
            &plan,
            SignMode::Plain,
            &SmimeConfig::default(),
            None,
            Utc::now(),
            true,
            &default_options(),
        )
        .expect("send");
        assert!(outcome.sent);
        assert!(outcome.draft_deleted && outcome.local_removed);
        let sent = transport.sent_mail();
        let mime_text = String::from_utf8_lossy(&sent[0].0);
        assert!(
            mime_text.contains("Bob") && mime_text.contains("bob@example.com"),
            "{mime_text}"
        );
        assert!(
            mime_text.contains("Carol Smith") && mime_text.contains("carol@example.com"),
            "{mime_text}"
        );

        // edit 显式正文（不 Fetch 旧正文）也必须保留显示名。
        let (_db, store, account_id, folder) = setup_drafts("display-names-edit", Some("10"));
        seed_draft(
            &store,
            account_id,
            folder.id,
            "2:old",
            "subject",
            &["Bob <bob@example.com>"],
            &[],
            Some("hello"),
            BODY_STATE_FULL,
            false,
            None,
            Vec::new(),
        );
        let params = plain_draft_params(Some("new subject"), Some("new body"));
        let prepared = prepare_edit(&store, account_id, "alice@example.com", "1", false, &params)
            .expect("prepare edit");
        let transport = configure_reply(vec![
            add_echo("2:new", "10", 1),
            delete_echo("2:old", "11", 1),
            MockReply::Ok(sync_readback_response("12", Vec::new())),
        ]);
        execute_edit(&store, &transport, &prepared, &default_options()).expect("edit");
        let sync = transport.sync_requests();
        let mime = request_add_mime(&sync[0].0);
        assert!(
            mime.contains("Bob") && mime.contains("bob@example.com"),
            "{mime}"
        );
    }

    #[test]
    fn draft_send_builds_inline_attachment_with_content_id() {
        let (_db, store, account_id, folder) = setup_drafts("send-inline", Some("10"));
        seed_draft(
            &store,
            account_id,
            folder.id,
            "2:old",
            "subject",
            &["bob@example.com"],
            &[],
            Some("hello"),
            BODY_STATE_FULL,
            true,
            Some("<b>hello</b>"),
            vec![NewAttachment {
                display_name: Some("image.png".to_string()),
                file_reference: "2:old:1".to_string(),
                size: Some(7),
                is_inline: true,
                content_id: Some("cid-image@example.com".to_string()),
            }],
        );
        let plan = prepare_send(
            &store,
            account_id,
            "alice@example.com",
            "1",
            false,
            Vec::new(),
        )
        .expect("prepare send");
        let transport = configure_reply(vec![
            MockReply::Ok(fetch_attachment_response(b"imgdata")),
            delete_echo("2:old", "11", 1),
        ]);
        let outcome = execute_send(
            &store,
            &transport,
            &transport,
            &SystemRunner,
            &plan,
            SignMode::Plain,
            &SmimeConfig::default(),
            None,
            Utc::now(),
            true,
            &default_options(),
        )
        .expect("send inline");
        assert!(outcome.sent && outcome.draft_deleted && outcome.local_removed);
        let sent = transport.sent_mail();
        let mime_text = String::from_utf8_lossy(&sent[0].0);
        assert!(mime_text.contains("multipart/related"), "{mime_text}");
        assert!(
            mime_text
                .to_ascii_lowercase()
                .contains("content-disposition: inline"),
            "{mime_text}"
        );
        assert!(
            mime_text.contains("Content-ID: <cid-image@example.com>"),
            "{mime_text}"
        );
        let b64 = base64::engine::general_purpose::STANDARD.encode(b"imgdata");
        assert!(mime_text.contains(&b64), "{mime_text}");
    }
    #[test]
    fn smime_drafts_reject_edit_and_send_but_allow_delete() {
        for (name, smime_flag) in [("smime-flag", true), ("smime-attachment", false)] {
            let (_db, store, account_id, folder) = setup_drafts(name, Some("10"));
            let attachments = if smime_flag {
                Vec::new()
            } else {
                vec![NewAttachment {
                    display_name: Some("smime.p7m".to_string()),
                    file_reference: "2:old:1".to_string(),
                    size: Some(1),
                    is_inline: false,
                    content_id: None,
                }]
            };
            let old = seed_draft(
                &store,
                account_id,
                folder.id,
                "2:old",
                "subject",
                &["bob@example.com"],
                &[],
                Some("body"),
                BODY_STATE_FULL,
                false,
                None,
                attachments,
            );
            if smime_flag {
                store
                    .execute_batch_for_test(&format!(
                        "UPDATE message SET smime = 'signed' WHERE id = {};",
                        old.id
                    ))
                    .unwrap();
            }
            let params = plain_draft_params(Some("changed"), None);
            let err = prepare_edit(&store, account_id, "alice@example.com", "1", false, &params)
                .expect_err("S/MIME edit must be rejected");
            assert!(matches!(err, Error::InvalidInput(_)), "{name}: {err:?}");
            assert!(err.to_string().contains("S/MIME"), "{name}: {err}");

            let err = prepare_send(
                &store,
                account_id,
                "alice@example.com",
                "1",
                false,
                Vec::new(),
            )
            .expect_err("S/MIME send must be rejected");
            assert!(matches!(err, Error::InvalidInput(_)), "{name}: {err:?}");
            assert!(err.to_string().contains("S/MIME"), "{name}: {err}");

            let prepared = prepare_delete(&store, account_id, "1", false).expect("delete allowed");
            let transport = configure_reply(vec![delete_echo("2:old", "11", 1)]);
            let outcome = execute_delete(&store, &transport, &prepared, &default_options())
                .expect("delete S/MIME draft");
            assert!(outcome.deleted && outcome.local_removed);
        }
    }

    #[test]
    fn new_local_insert_failure_returns_remote_result_without_retry_warning() {
        let (_db, store, account_id, folder) = setup_drafts("db-new-insert-fail", Some("10"));
        let params = new_params(&["bob@example.com"], &[], "s", "b", false, Vec::new());
        let prepared =
            prepare_new(&store, account_id, "alice@example.com", &params).expect("prepare");
        store
            .execute_batch_for_test(
                "CREATE TRIGGER fail_draft_new_insert BEFORE INSERT ON message
                 WHEN NEW.server_id = '2:new'
                 BEGIN SELECT RAISE(ABORT, 'injected new insert failure'); END;",
            )
            .unwrap();
        let transport = configure_reply(vec![add_echo("2:new", "10", 1)]);
        let outcome = execute_new(&store, &transport, &prepared, &default_options())
            .expect("remote Add succeeded; local failure must be preserved as Ok");
        assert_eq!(outcome.message_id, None);
        assert_eq!(outcome.server_id, "2:new");
        assert_eq!(outcome.sync_key.as_deref(), Some("10"));
        let warning = outcome.warning.expect("warning");
        assert!(warning.contains("Do not retry"), "{warning}");
        assert!(warning.contains("created on server"), "{warning}");
        assert!(warning.contains("sync -f 草稿箱"), "{warning}");
        assert_eq!(
            transport.sync_requests().len(),
            1,
            "no readback after local failure"
        );
        assert_eq!(store.message_count(folder.id).unwrap(), 0);
    }

    #[test]
    fn edit_local_insert_failure_keeps_old_draft_and_does_not_delete() {
        let (_db, store, account_id, folder) = setup_drafts("db-edit-insert-fail", Some("10"));
        seed_draft(
            &store,
            account_id,
            folder.id,
            "2:old",
            "old subject",
            &["bob@example.com"],
            &[],
            Some("old body"),
            BODY_STATE_FULL,
            false,
            None,
            Vec::new(),
        );
        let params = plain_draft_params(Some("new subject"), Some("new body"));
        let prepared = prepare_edit(&store, account_id, "alice@example.com", "1", false, &params)
            .expect("prepare edit");
        store
            .execute_batch_for_test(
                "CREATE TRIGGER fail_draft_edit_insert BEFORE INSERT ON message
                 WHEN NEW.server_id = '2:new'
                 BEGIN SELECT RAISE(ABORT, 'injected edit insert failure'); END;",
            )
            .unwrap();
        let transport = configure_reply(vec![add_echo("2:new", "10", 1)]);
        let outcome = execute_edit(&store, &transport, &prepared, &default_options())
            .expect("new draft created remotely; local failure must be Ok");
        assert_eq!(outcome.message_id, None);
        assert_eq!(outcome.server_id, "2:new");
        assert_eq!(outcome.old_server_id, "2:old");
        assert!(!outcome.old_draft_deleted);
        let warning = outcome.warning.expect("warning");
        assert!(warning.contains("Do not retry"), "{warning}");
        assert!(warning.contains("draft delete 2:old --id"), "{warning}");
        assert_eq!(
            transport.sync_requests().len(),
            1,
            "no Delete after local insert failure"
        );
        assert!(store
            .get_message_by_server_id(folder.id, "2:old")
            .unwrap()
            .is_some());
        assert_eq!(store.message_count(folder.id).unwrap(), 1);
    }

    #[test]
    fn edit_delete_local_failure_keeps_stale_row_invalidates_cache_and_warns_recovery() {
        let (_db, store, account_id, folder) = setup_drafts("db-edit-delete-fail", Some("10"));
        let old = seed_draft(
            &store,
            account_id,
            folder.id,
            "2:old",
            "old subject",
            &["bob@example.com"],
            &[],
            Some("old body"),
            BODY_STATE_FULL,
            true,
            Some("<b>old html</b>"),
            Vec::new(),
        );
        let params = plain_draft_params(Some("new subject"), Some("new body"));
        let prepared = prepare_edit(&store, account_id, "alice@example.com", "1", false, &params)
            .expect("prepare edit");
        store
            .execute_batch_for_test(
                "CREATE TRIGGER fail_delete_old_local BEFORE DELETE ON message
                 WHEN OLD.server_id = '2:old'
                 BEGIN SELECT RAISE(ABORT, 'injected delete local failure'); END;",
            )
            .unwrap();
        let transport = configure_reply(vec![
            add_echo("2:new", "10", 1),
            delete_echo("2:old", "11", 1),
        ]);
        let outcome = execute_edit(&store, &transport, &prepared, &default_options())
            .expect("remote delete succeeded; local cleanup failure must be Ok");
        assert!(outcome.old_draft_deleted);
        assert!(outcome.message_id.is_some());
        let warning = outcome.warning.expect("warning");
        assert!(
            warning.contains("draft delete 2:old --id --local"),
            "{warning}"
        );
        assert!(warning.contains("do not retry"), "{warning}");
        assert!(store
            .get_message_by_server_id(folder.id, "2:new")
            .unwrap()
            .is_some());
        let stale = store
            .get_message(old.id)
            .unwrap()
            .expect("stale old row kept");
        assert_eq!(stale.body_html, None);
        assert_eq!(stale.html_state, BODY_STATE_MISSING);
        assert_eq!(store.message_count(folder.id).unwrap(), 2);
    }

    #[test]
    fn send_local_delete_failure_preserves_sent_result_and_prevents_duplicate_send() {
        let (_db, store, account_id, folder) = setup_drafts("db-send-delete-fail", Some("10"));
        let old = seed_draft(
            &store,
            account_id,
            folder.id,
            "2:old",
            "subject",
            &["bob@example.com"],
            &[],
            Some("hello"),
            BODY_STATE_FULL,
            false,
            None,
            Vec::new(),
        );
        store
            .execute_batch_for_test(
                "CREATE TRIGGER fail_send_delete_local BEFORE DELETE ON message
                 WHEN OLD.server_id = '2:old'
                 BEGIN SELECT RAISE(ABORT, 'injected send cleanup failure'); END;",
            )
            .unwrap();
        let plan = prepare_send(
            &store,
            account_id,
            "alice@example.com",
            "1",
            false,
            Vec::new(),
        )
        .expect("prepare send");
        let transport = configure_reply(vec![
            MockReply::Ok(fetch_body_response("hello", 1, false, "1")),
            MockReply::Ok(fetch_body_response("hello", 2, false, "1")),
            delete_echo("2:old", "11", 1),
        ]);
        let outcome = execute_send(
            &store,
            &transport,
            &transport,
            &SystemRunner,
            &plan,
            SignMode::Plain,
            &SmimeConfig::default(),
            None,
            Utc::now(),
            true,
            &default_options(),
        )
        .expect("sent with local cleanup warning");
        assert!(outcome.sent && outcome.draft_deleted);
        assert!(!outcome.local_removed);
        let warning = outcome.warning.expect("warning");
        assert!(warning.contains("Do not re-run"), "{warning}");
        assert!(
            warning.contains("draft delete 2:old --id --local"),
            "{warning}"
        );
        assert_eq!(transport.sent_mail().len(), 1);
        let stale = store.get_message(old.id).unwrap().expect("stale row kept");
        assert_eq!(stale.body_html, None);
        assert_eq!(stale.html_state, BODY_STATE_MISSING);

        // 再次发送必须在 Fetch 正文阶段失败，不得重发邮件。
        let plan2 = prepare_send(
            &store,
            account_id,
            "alice@example.com",
            "1",
            false,
            Vec::new(),
        )
        .expect("prepare retry");
        let transport2 = MockTransport::new(Vec::new());
        let err = execute_send(
            &store,
            &transport2,
            &transport2,
            &SystemRunner,
            &plan2,
            SignMode::Plain,
            &SmimeConfig::default(),
            None,
            Utc::now(),
            true,
            &default_options(),
        )
        .expect_err("stale row must fail before resend");
        assert!(matches!(err, Error::Network(_)), "got {err:?}");
        assert!(transport2.sent_mail().is_empty(), "must not send duplicate");
    }

    #[test]
    fn delete_local_failure_can_be_recovered_with_local_only_purge() {
        let (_db, store, account_id, folder) = setup_drafts("db-delete-recover", Some("10"));
        let old = seed_draft(
            &store,
            account_id,
            folder.id,
            "2:old",
            "subject",
            &["bob@example.com"],
            &[],
            Some("hello"),
            BODY_STATE_FULL,
            false,
            None,
            Vec::new(),
        );
        store
            .execute_batch_for_test(
                "CREATE TRIGGER fail_delete_local_recovery BEFORE DELETE ON message
                 WHEN OLD.server_id = '2:old'
                 BEGIN SELECT RAISE(ABORT, 'injected delete cleanup failure'); END;",
            )
            .unwrap();
        let prepared = prepare_delete(&store, account_id, "1", false).expect("prepare delete");
        let transport = configure_reply(vec![delete_echo("2:old", "11", 1)]);
        let outcome = execute_delete(&store, &transport, &prepared, &default_options())
            .expect("remote delete succeeded with local warning");
        assert!(outcome.deleted);
        assert!(!outcome.local_removed);
        let warning = outcome.warning.expect("warning");
        assert!(
            warning.contains("draft delete 2:old --id --local"),
            "{warning}"
        );
        assert!(store.get_message(old.id).unwrap().is_some());
        assert_eq!(
            store.get_sync_key(folder.id).unwrap().as_deref(),
            Some("10")
        );

        store
            .execute_batch_for_test("DROP TRIGGER fail_delete_local_recovery;")
            .unwrap();
        let recovered = execute_delete_local_only(&store, &prepared)
            .expect("local-only recovery must not need network");
        assert!(!recovered.deleted);
        assert!(recovered.local_removed);
        let warning = recovered.warning.expect("warning");
        assert!(
            warning.contains("without contacting the server"),
            "{warning}"
        );
        assert!(store.get_message(old.id).unwrap().is_none());
        assert_eq!(
            store.get_sync_key(folder.id).unwrap().as_deref(),
            Some("10")
        );
    }

    #[test]
    fn new_html_readback_with_body_keeps_known_html_type_and_cache_pending() {
        for (name, body) in [
            ("new-html-readback-tags", "<b>hello</b>"),
            ("new-html-readback-no-tags", "hello"),
        ] {
            let (_db, store, account_id, folder) = setup_drafts(name, Some("10"));
            seed_draft(
                &store,
                account_id,
                folder.id,
                "2:other",
                "external draft",
                &["carol@example.com"],
                &[],
                Some("other body"),
                BODY_STATE_FULL,
                false,
                None,
                Vec::new(),
            );
            let params = new_params(
                &["bob@example.com"],
                &[],
                "html subject",
                body,
                true,
                Vec::new(),
            );
            let prepared =
                prepare_new(&store, account_id, "alice@example.com", &params).expect("prepare new");
            let readback = sync_readback_response(
                "11",
                vec![readback_add(
                    "2:new",
                    "html subject",
                    "bob@example.com",
                    body,
                    None,
                )],
            );
            let transport =
                configure_reply(vec![add_echo("2:new", "10", 1), MockReply::Ok(readback)]);
            let outcome = execute_new(&store, &transport, &prepared, &default_options())
                .expect("execute new html");
            assert!(outcome.body_is_html, "{name}: {outcome:?}");
            assert!(outcome.warning.is_none(), "{name}: {:?}", outcome.warning);
            let stored = store
                .get_message_by_server_id(folder.id, "2:new")
                .unwrap()
                .expect("new local row");
            assert!(stored.body_is_html, "{name}");
            assert_eq!(stored.body_text.as_deref(), Some(body), "{name}");
            assert_eq!(
                stored.body_html, None,
                "{name}: Sync 带 body 后不应伪造 HTML 缓存"
            );
            assert_eq!(stored.html_state, BODY_STATE_MISSING, "{name}");
            // 仅恢复本次新增 ServerId 的类型标记，不改动其他已有行。
            let other = store
                .get_message_by_server_id(folder.id, "2:other")
                .unwrap()
                .expect("other row");
            assert!(!other.body_is_html, "{name}");
            assert_eq!(other.body_text.as_deref(), Some("other body"), "{name}");

            // 后续 edit --subject（保留正文）必须走 HTML Type=2 Fetch 路径，不降级为纯文本。
            let edit_params = plain_draft_params(Some("changed subject"), None);
            let edit_prepared = prepare_edit(
                &store,
                account_id,
                "alice@example.com",
                "2:new",
                true,
                &edit_params,
            )
            .expect("prepare html keep edit");
            let edit_transport = configure_reply(vec![
                MockReply::Ok(fetch_body_response(body, 2, false, "1")),
                add_echo("2:new2", "12", 1),
                delete_echo("2:new", "13", 1),
                MockReply::Ok(sync_readback_response("14", Vec::new())),
            ]);
            let edit_outcome =
                execute_edit(&store, &edit_transport, &edit_prepared, &default_options())
                    .expect("edit html draft");
            assert!(edit_outcome.body_is_html, "{name}: {edit_outcome:?}");
            assert!(edit_outcome.old_draft_deleted, "{name}");
            let item_ops = edit_transport.item_ops_requests();
            assert_eq!(
                item_ops.len(),
                1,
                "{name}: HTML keep 只应 Fetch Type=2，不应比较 Type=1"
            );
            assert_eq!(request_fetch_body_type(&item_ops[0]), "2", "{name}");
            let sync = edit_transport.sync_requests();
            let mime = request_add_mime(&sync[0].0);
            assert!(
                mime.to_ascii_lowercase()
                    .contains("content-type: text/html"),
                "{name}: {mime}"
            );
            assert!(mime.contains(body), "{name}: {mime}");
        }
    }

    #[test]
    fn edit_html_readback_with_body_keeps_known_html_type() {
        for (name, body) in [
            ("edit-html-readback-tags", "<p>edited html</p>"),
            ("edit-html-readback-no-tags", "hello"),
        ] {
            let (_db, store, account_id, folder) = setup_drafts(name, Some("10"));
            seed_draft(
                &store,
                account_id,
                folder.id,
                "2:old",
                "old subject",
                &["bob@example.com"],
                &[],
                Some("old body"),
                BODY_STATE_FULL,
                false,
                None,
                Vec::new(),
            );
            let params = DraftEditParams {
                to: None,
                cc: None,
                subject: Some("new subject".to_string()),
                body: Some(body.to_string()),
                html: Some(true),
                attachments: DraftAttachmentEdit::Keep,
            };
            let prepared = prepare_edit(
                &store,
                account_id,
                "alice@example.com",
                "2:old",
                true,
                &params,
            )
            .expect("prepare edit html");
            let readback = sync_readback_response(
                "13",
                vec![readback_add(
                    "2:new",
                    "new subject",
                    "bob@example.com",
                    body,
                    None,
                )],
            );
            let transport = configure_reply(vec![
                add_echo("2:new", "10", 1),
                delete_echo("2:old", "11", 1),
                MockReply::Ok(readback),
            ]);
            let outcome = execute_edit(&store, &transport, &prepared, &default_options())
                .expect("execute edit html");
            assert!(outcome.body_is_html, "{name}: {outcome:?}");
            assert!(outcome.old_draft_deleted, "{name}");
            assert!(outcome.warning.is_none(), "{name}: {:?}", outcome.warning);
            let stored = store
                .get_message_by_server_id(folder.id, "2:new")
                .unwrap()
                .expect("new local row");
            assert!(stored.body_is_html, "{name}");
            assert_eq!(stored.body_text.as_deref(), Some(body), "{name}");
            assert_eq!(stored.body_html, None, "{name}");
            assert_eq!(stored.html_state, BODY_STATE_MISSING, "{name}");
            assert!(store
                .get_message_by_server_id(folder.id, "2:old")
                .unwrap()
                .is_none());
        }
    }

    #[test]
    fn readback_body_type_restore_write_failure_returns_partial_success_warning() {
        // draft new：本地行已写入，readback 清空标记后恢复写回失败 → Ok + warning。
        {
            let (_db, store, account_id, folder) =
                setup_drafts("restore-write-fail-new", Some("10"));
            let params = new_params(
                &["bob@example.com"],
                &[],
                "subject",
                "hello",
                true,
                Vec::new(),
            );
            let prepared =
                prepare_new(&store, account_id, "alice@example.com", &params).expect("prepare");
            store
                .execute_batch_for_test(
                    "CREATE TABLE restore_attempts (n INTEGER);
                     CREATE TRIGGER fail_restore_body_is_html BEFORE UPDATE OF body_is_html ON message
                     WHEN NEW.server_id = '2:new' AND OLD.body_is_html = 0 AND NEW.body_is_html = 1
                     BEGIN
                         INSERT INTO restore_attempts (n) VALUES (1);
                         SELECT RAISE(ABORT, 'injected restore body_is_html failure')
                         WHERE (SELECT COUNT(*) FROM restore_attempts) >= 2;
                     END;",
                )
                .unwrap();
            let readback = sync_readback_response(
                "11",
                vec![readback_add(
                    "2:new",
                    "subject",
                    "bob@example.com",
                    "hello",
                    None,
                )],
            );
            let transport =
                configure_reply(vec![add_echo("2:new", "10", 1), MockReply::Ok(readback)]);
            let outcome = execute_new(&store, &transport, &prepared, &default_options())
                .expect("remote Add succeeded; restore write failure must be partial Ok");
            assert_eq!(outcome.server_id, "2:new");
            assert!(outcome.message_id.is_some(), "{outcome:?}");
            let warning = outcome.warning.expect("warning");
            assert!(
                warning.contains("restoring its native body type"),
                "{warning}"
            );
            assert!(warning.contains("body_is_html=true"), "{warning}");
            assert!(warning.contains("Do not retry `draft new`"), "{warning}");
            assert!(warning.contains("sync -f 草稿箱"), "{warning}");
            assert!(warning.contains("--local"), "{warning}");
            let stored = store
                .get_message_by_server_id(folder.id, "2:new")
                .unwrap()
                .expect("row inserted");
            assert!(!stored.body_is_html, "restore write failed so marker stale");
            assert_eq!(stored.body_html, None);
            assert_eq!(stored.html_state, BODY_STATE_MISSING);
            assert_eq!(store.message_count(folder.id).unwrap(), 1);
        }

        // draft edit：同样 Ok + warning，旧草稿已删除、新行保留。
        {
            let (_db, store, account_id, folder) =
                setup_drafts("restore-write-fail-edit", Some("10"));
            seed_draft(
                &store,
                account_id,
                folder.id,
                "2:old",
                "old subject",
                &["bob@example.com"],
                &[],
                Some("old body"),
                BODY_STATE_FULL,
                false,
                None,
                Vec::new(),
            );
            let params = DraftEditParams {
                to: None,
                cc: None,
                subject: Some("new subject".to_string()),
                body: Some("hello".to_string()),
                html: Some(true),
                attachments: DraftAttachmentEdit::Keep,
            };
            let prepared = prepare_edit(
                &store,
                account_id,
                "alice@example.com",
                "2:old",
                true,
                &params,
            )
            .expect("prepare edit");
            store
                .execute_batch_for_test(
                    "CREATE TABLE restore_attempts (n INTEGER);
                     CREATE TRIGGER fail_restore_body_is_html BEFORE UPDATE OF body_is_html ON message
                     WHEN NEW.server_id = '2:new' AND OLD.body_is_html = 0 AND NEW.body_is_html = 1
                     BEGIN
                         INSERT INTO restore_attempts (n) VALUES (1);
                         SELECT RAISE(ABORT, 'injected restore body_is_html failure')
                         WHERE (SELECT COUNT(*) FROM restore_attempts) >= 2;
                     END;",
                )
                .unwrap();
            let readback = sync_readback_response(
                "13",
                vec![readback_add(
                    "2:new",
                    "new subject",
                    "bob@example.com",
                    "hello",
                    None,
                )],
            );
            let transport = configure_reply(vec![
                add_echo("2:new", "10", 1),
                delete_echo("2:old", "11", 1),
                MockReply::Ok(readback),
            ]);
            let outcome = execute_edit(&store, &transport, &prepared, &default_options())
                .expect("remote Add/Delete succeeded; restore write failure must be partial Ok");
            assert_eq!(outcome.server_id, "2:new");
            assert!(outcome.message_id.is_some());
            assert!(outcome.old_draft_deleted);
            let warning = outcome.warning.expect("warning");
            assert!(
                warning.contains("restoring its native body type"),
                "{warning}"
            );
            assert!(warning.contains("body_is_html=true"), "{warning}");
            assert!(warning.contains("Do not retry `draft edit`"), "{warning}");
            assert!(warning.contains("sync -f 草稿箱"), "{warning}");
            assert!(warning.contains("--local"), "{warning}");
            let stored = store
                .get_message_by_server_id(folder.id, "2:new")
                .unwrap()
                .expect("new row inserted");
            assert!(!stored.body_is_html);
            assert_eq!(stored.body_html, None);
            assert_eq!(stored.html_state, BODY_STATE_MISSING);
            assert!(store
                .get_message_by_server_id(folder.id, "2:old")
                .unwrap()
                .is_none());
        }
    }

    #[test]
    fn sync_same_plain_text_with_changed_html_invalidates_cached_html_before_send() {
        let (_db, store, account_id, folder) =
            setup_drafts("sync-same-text-html-change", Some("10"));
        let old = seed_draft(
            &store,
            account_id,
            folder.id,
            "2:old",
            "subject",
            &["bob@example.com"],
            &[],
            Some("same body"),
            BODY_STATE_FULL,
            true,
            Some("<b>old html</b>"),
            Vec::new(),
        );
        // 远端 HTML 已变化但转出的纯文本相同：Sync 仍携带 body，必须作废旧 HTML 缓存。
        let update = NewMessage {
            server_id: "2:old".to_string(),
            body_text: Some("same body".to_string()),
            body_state: BODY_STATE_FULL.to_string(),
            present: PresentFields {
                body: true,
                ..PresentFields::none()
            },
            ..NewMessage::default()
        };
        store.upsert_message(folder.id, &update).unwrap();
        let stored = store.get_message(old.id).unwrap().unwrap();
        assert_eq!(stored.body_text.as_deref(), Some("same body"));
        assert_eq!(stored.body_html, None);
        assert_eq!(stored.html_state, BODY_STATE_MISSING);
        assert!(!stored.body_is_html);

        let plan = prepare_send(
            &store,
            account_id,
            "alice@example.com",
            "1",
            false,
            Vec::new(),
        )
        .expect("prepare send");
        let transport = configure_reply(vec![
            MockReply::Ok(fetch_body_response("same body", 1, false, "1")),
            MockReply::Ok(fetch_body_response("<i>new html</i>", 2, false, "1")),
            delete_echo("2:old", "11", 1),
        ]);
        let outcome = execute_send(
            &store,
            &transport,
            &transport,
            &SystemRunner,
            &plan,
            SignMode::Plain,
            &SmimeConfig::default(),
            None,
            Utc::now(),
            true,
            &default_options(),
        )
        .expect("send must refetch changed HTML");
        assert!(outcome.sent && outcome.draft_deleted && outcome.local_removed);
        assert!(outcome.body_is_html);
        let sent = transport.sent_mail();
        assert_eq!(sent.len(), 1);
        let mime_text = String::from_utf8_lossy(&sent[0].0);
        assert!(mime_text.contains("<i>new html</i>"), "{mime_text}");
        assert!(!mime_text.contains("<b>old html</b>"), "{mime_text}");
        let item_ops = transport.item_ops_requests();
        assert_eq!(item_ops.len(), 2, "must refetch Type=1 and Type=2");
        assert_eq!(request_fetch_body_type(&item_ops[0]), "1");
        assert_eq!(request_fetch_body_type(&item_ops[1]), "2");
    }

    #[test]
    fn new_post_add_db_read_failures_return_partial_success_with_sync_and_local_hints() {
        // (1) Add 后的 ServerId 冲突检查读取失败。
        {
            let (_db, store, account_id, folder) =
                setup_drafts("new-read-collision-fail", Some("10"));
            let params = new_params(&["bob@example.com"], &[], "s", "b", false, Vec::new());
            let prepared =
                prepare_new(&store, account_id, "alice@example.com", &params).expect("prepare");
            let transport = configure_reply(vec![add_echo("2:new", "10", 1)]);
            store.fail_get_message_by_server_id_after(0);
            let outcome = execute_new(&store, &transport, &prepared, &default_options())
                .expect("remote Add succeeded; read failure must be partial Ok");
            store.fail_get_message_by_server_id_after(u32::MAX);
            assert_eq!(outcome.message_id, None);
            assert_eq!(outcome.server_id, "2:new");
            assert_eq!(outcome.sync_key.as_deref(), Some("10"));
            let warning = outcome.warning.expect("warning");
            assert!(warning.contains("created on server"), "{warning}");
            assert!(warning.contains("checking local rows failed"), "{warning}");
            assert!(warning.contains("Do not retry `draft new`"), "{warning}");
            assert!(warning.contains("sync -f 草稿箱"), "{warning}");
            assert!(warning.contains("--local"), "{warning}");
            assert_eq!(transport.sync_requests().len(), 1);
            assert_eq!(store.message_count(folder.id).unwrap(), 0);
        }

        // (2) 写入本地行后，最终读取该行失败。
        {
            let (_db, store, account_id, folder) = setup_drafts("new-read-row-fail", Some("10"));
            let params = new_params(&["bob@example.com"], &[], "s", "b", false, Vec::new());
            let prepared =
                prepare_new(&store, account_id, "alice@example.com", &params).expect("prepare");
            let transport = configure_reply(vec![
                add_echo("2:new", "10", 1),
                MockReply::Ok(sync_readback_response("11", Vec::new())),
            ]);
            store.fail_get_message_by_server_id_after(1);
            let outcome = execute_new(&store, &transport, &prepared, &default_options())
                .expect("remote Add succeeded; final read failure must be partial Ok");
            store.fail_get_message_by_server_id_after(u32::MAX);
            assert_eq!(outcome.server_id, "2:new");
            assert!(outcome.message_id.is_some(), "inserted row id preserved");
            assert_eq!(outcome.sync_key.as_deref(), Some("11"));
            let warning = outcome.warning.expect("warning");
            assert!(warning.contains("created on server"), "{warning}");
            assert!(
                warning.contains("reading the new local row failed"),
                "{warning}"
            );
            assert!(warning.contains("Do not retry `draft new`"), "{warning}");
            assert!(warning.contains("sync -f 草稿箱"), "{warning}");
            assert!(warning.contains("--local"), "{warning}");
            assert_eq!(store.message_count(folder.id).unwrap(), 1);
        }

        // (3) 写入本地行后，最终读取 SyncKey 失败。
        {
            let (_db, store, account_id, folder) = setup_drafts("new-read-key-fail", Some("10"));
            let params = new_params(&["bob@example.com"], &[], "s", "b", false, Vec::new());
            let prepared =
                prepare_new(&store, account_id, "alice@example.com", &params).expect("prepare");
            let transport = configure_reply(vec![
                add_echo("2:new", "10", 1),
                MockReply::Ok(sync_readback_response("11", Vec::new())),
            ]);
            store.fail_get_sync_key_after(2);
            let outcome = execute_new(&store, &transport, &prepared, &default_options())
                .expect("remote Add succeeded; sync key read failure must be partial Ok");
            store.fail_get_sync_key_after(u32::MAX);
            assert_eq!(outcome.server_id, "2:new");
            assert!(outcome.message_id.is_some());
            assert_eq!(outcome.sync_key.as_deref(), Some("10"));
            let warning = outcome.warning.expect("warning");
            assert!(warning.contains("created on server"), "{warning}");
            assert!(
                warning.contains("reading the local sync key failed"),
                "{warning}"
            );
            assert!(warning.contains("Do not retry `draft new`"), "{warning}");
            assert!(warning.contains("sync -f 草稿箱"), "{warning}");
            assert!(warning.contains("--local"), "{warning}");
            assert_eq!(store.message_count(folder.id).unwrap(), 1);
            assert_eq!(
                store.get_sync_key(folder.id).unwrap().as_deref(),
                Some("11")
            );
        }
    }

    #[test]
    fn edit_post_add_db_read_failures_preserve_old_draft_and_return_partial_success() {
        // (1) Add 后的 ServerId 冲突检查读取失败：不得删除旧草稿。
        {
            let (_db, store, account_id, folder) =
                setup_drafts("edit-read-collision-fail", Some("10"));
            seed_draft(
                &store,
                account_id,
                folder.id,
                "2:old",
                "old subject",
                &["bob@example.com"],
                &[],
                Some("old body"),
                BODY_STATE_FULL,
                false,
                None,
                Vec::new(),
            );
            let params = plain_draft_params(Some("new subject"), Some("new body"));
            let prepared =
                prepare_edit(&store, account_id, "alice@example.com", "1", false, &params)
                    .expect("prepare edit");
            let transport = configure_reply(vec![add_echo("2:new", "10", 1)]);
            store.fail_get_message_by_server_id_after(0);
            let outcome = execute_edit(&store, &transport, &prepared, &default_options())
                .expect("remote Add succeeded; read failure must be partial Ok");
            store.fail_get_message_by_server_id_after(u32::MAX);
            assert_eq!(outcome.message_id, None);
            assert_eq!(outcome.server_id, "2:new");
            assert_eq!(outcome.old_server_id, "2:old");
            assert!(!outcome.old_draft_deleted);
            let warning = outcome.warning.expect("warning");
            assert!(warning.contains("created on server"), "{warning}");
            assert!(warning.contains("checking local rows failed"), "{warning}");
            assert!(
                warning.contains("old draft 2:old was not deleted"),
                "{warning}"
            );
            assert!(warning.contains("Do not retry `draft edit`"), "{warning}");
            assert!(warning.contains("sync -f 草稿箱"), "{warning}");
            assert!(warning.contains("--local"), "{warning}");
            assert_eq!(
                transport.sync_requests().len(),
                1,
                "no Delete after read failure"
            );
            let old_row = store
                .get_message_by_server_id(folder.id, "2:old")
                .unwrap()
                .expect("old row preserved");
            assert_eq!(old_row.subject.as_deref(), Some("old subject"));
            assert_eq!(store.message_count(folder.id).unwrap(), 1);
        }

        // (2) 新旧行写入/删除后，最终读取新本地行失败。
        {
            let (_db, store, account_id, folder) = setup_drafts("edit-read-row-fail", Some("10"));
            seed_draft(
                &store,
                account_id,
                folder.id,
                "2:old",
                "old subject",
                &["bob@example.com"],
                &[],
                Some("old body"),
                BODY_STATE_FULL,
                false,
                None,
                Vec::new(),
            );
            let params = plain_draft_params(Some("new subject"), Some("new body"));
            let prepared =
                prepare_edit(&store, account_id, "alice@example.com", "1", false, &params)
                    .expect("prepare edit");
            let transport = configure_reply(vec![
                add_echo("2:new", "10", 1),
                delete_echo("2:old", "11", 1),
                MockReply::Ok(sync_readback_response("12", Vec::new())),
            ]);
            store.fail_get_message_by_server_id_after(1);
            let outcome = execute_edit(&store, &transport, &prepared, &default_options())
                .expect("remote Add/Delete succeeded; final read failure must be partial Ok");
            store.fail_get_message_by_server_id_after(u32::MAX);
            assert_eq!(outcome.server_id, "2:new");
            assert!(outcome.message_id.is_some());
            assert!(outcome.old_draft_deleted);
            assert_eq!(outcome.sync_key.as_deref(), Some("11"));
            let warning = outcome.warning.expect("warning");
            assert!(warning.contains("created on server"), "{warning}");
            assert!(
                warning.contains("reading the new local row failed"),
                "{warning}"
            );
            assert!(warning.contains("Do not retry `draft edit`"), "{warning}");
            assert!(warning.contains("sync -f 草稿箱"), "{warning}");
            assert!(warning.contains("--local"), "{warning}");
            assert!(store
                .get_message_by_server_id(folder.id, "2:old")
                .unwrap()
                .is_none());
            assert!(store
                .get_message_by_server_id(folder.id, "2:new")
                .unwrap()
                .is_some());
        }

        // (3) 最终读取 SyncKey 失败。
        {
            let (_db, store, account_id, folder) = setup_drafts("edit-read-key-fail", Some("10"));
            seed_draft(
                &store,
                account_id,
                folder.id,
                "2:old",
                "old subject",
                &["bob@example.com"],
                &[],
                Some("old body"),
                BODY_STATE_FULL,
                false,
                None,
                Vec::new(),
            );
            let params = plain_draft_params(Some("new subject"), Some("new body"));
            let prepared =
                prepare_edit(&store, account_id, "alice@example.com", "1", false, &params)
                    .expect("prepare edit");
            let transport = configure_reply(vec![
                add_echo("2:new", "10", 1),
                delete_echo("2:old", "11", 1),
                MockReply::Ok(sync_readback_response("12", Vec::new())),
            ]);
            store.fail_get_sync_key_after(3);
            let outcome = execute_edit(&store, &transport, &prepared, &default_options())
                .expect("remote Add/Delete succeeded; sync key read failure must be partial Ok");
            store.fail_get_sync_key_after(u32::MAX);
            assert_eq!(outcome.server_id, "2:new");
            assert!(outcome.message_id.is_some());
            assert!(outcome.old_draft_deleted);
            assert_eq!(outcome.sync_key.as_deref(), Some("11"));
            let warning = outcome.warning.expect("warning");
            assert!(warning.contains("created on server"), "{warning}");
            assert!(
                warning.contains("reading the local sync key failed"),
                "{warning}"
            );
            assert!(warning.contains("Do not retry `draft edit`"), "{warning}");
            assert!(warning.contains("sync -f 草稿箱"), "{warning}");
            assert!(warning.contains("--local"), "{warning}");
            assert_eq!(
                store.get_sync_key(folder.id).unwrap().as_deref(),
                Some("12")
            );
        }
    }

    #[test]
    fn present_empty_type2_data_is_plain_text_for_edit_and_send() {
        // edit keep 正文：Type=1 非空 + Type=2 节点存在但为空 <Data/> 必须是纯文本，不能当 HTML/空正文。
        {
            let (_db, store, account_id, folder) = setup_drafts("present-empty-edit", Some("10"));
            let old = seed_draft(
                &store,
                account_id,
                folder.id,
                "2:old",
                "old subject",
                &["bob@example.com"],
                &[],
                Some("old body"),
                BODY_STATE_FULL,
                false,
                None,
                Vec::new(),
            );
            let params = plain_draft_params(Some("changed subject"), None);
            let prepared =
                prepare_edit(&store, account_id, "alice@example.com", "1", false, &params)
                    .expect("prepare edit");
            let transport = configure_reply(vec![
                MockReply::Ok(fetch_body_response("plain from type1", 1, false, "1")),
                MockReply::Ok(fetch_body_response_custom(Some(""), Some("2"), false, "1")),
                add_echo("2:new", "10", 5),
            ]);
            let err = execute_edit(&store, &transport, &prepared, &default_options())
                .expect_err("Add failure ends edit after content detection");
            assert!(matches!(err, Error::Protocol(_)), "got {err:?}");
            let stored = store.get_message(old.id).unwrap().unwrap();
            assert!(!stored.body_is_html);
            assert_eq!(stored.body_html, None);
            assert_eq!(stored.html_state, BODY_STATE_MISSING);
            assert_eq!(stored.body_text.as_deref(), Some("plain from type1"));
            let item_ops = transport.item_ops_requests();
            assert_eq!(item_ops.len(), 2);
            assert_eq!(request_fetch_body_type(&item_ops[0]), "1");
            assert_eq!(request_fetch_body_type(&item_ops[1]), "2");
            let sync = transport.sync_requests();
            let mime = request_add_mime(&sync[0].0);
            assert!(mime.contains("plain from type1"), "{mime}");
            assert!(
                !mime
                    .to_ascii_lowercase()
                    .contains("content-type: text/html"),
                "{mime}"
            );
        }

        // send：同样按纯文本发送，不能发送空正文或误标 HTML。
        {
            let (_db, store, account_id, folder) = setup_drafts("present-empty-send", Some("10"));
            seed_draft(
                &store,
                account_id,
                folder.id,
                "2:old",
                "subject",
                &["bob@example.com"],
                &[],
                Some("old body"),
                BODY_STATE_FULL,
                false,
                None,
                Vec::new(),
            );
            let plan = prepare_send(
                &store,
                account_id,
                "alice@example.com",
                "1",
                false,
                Vec::new(),
            )
            .expect("prepare send");
            let transport = configure_reply(vec![
                MockReply::Ok(fetch_body_response("plain from type1", 1, false, "1")),
                MockReply::Ok(fetch_body_response_custom(Some(""), Some("2"), false, "1")),
                delete_echo("2:old", "11", 1),
            ]);
            let outcome = execute_send(
                &store,
                &transport,
                &transport,
                &SystemRunner,
                &plan,
                SignMode::Plain,
                &SmimeConfig::default(),
                None,
                Utc::now(),
                true,
                &default_options(),
            )
            .expect("send present-empty Type=2 plain draft");
            assert!(outcome.sent && outcome.draft_deleted && outcome.local_removed);
            assert!(!outcome.body_is_html);
            let sent = transport.sent_mail();
            let mime = String::from_utf8_lossy(&sent[0].0);
            assert!(mime.contains("plain from type1"), "{mime}");
            assert!(
                !mime
                    .to_ascii_lowercase()
                    .contains("content-type: text/html"),
                "{mime}"
            );
        }

        // 本地标记为 HTML 但无缓存：Type=2 空时回退 Type=1 非空纯文本，绝不返回空正文。
        {
            let (_db, store, account_id, folder) =
                setup_drafts("present-empty-html-fallback", Some("10"));
            seed_draft(
                &store,
                account_id,
                folder.id,
                "2:old",
                "subject",
                &["bob@example.com"],
                &[],
                Some("old body"),
                BODY_STATE_FULL,
                true,
                None,
                Vec::new(),
            );
            let plan = prepare_send(
                &store,
                account_id,
                "alice@example.com",
                "1",
                false,
                Vec::new(),
            )
            .expect("prepare send");
            let transport = configure_reply(vec![
                MockReply::Ok(fetch_body_response_custom(Some(""), Some("2"), false, "1")),
                MockReply::Ok(fetch_body_response("fallback plain text", 1, false, "1")),
                delete_echo("2:old", "11", 1),
            ]);
            let outcome = execute_send(
                &store,
                &transport,
                &transport,
                &SystemRunner,
                &plan,
                SignMode::Plain,
                &SmimeConfig::default(),
                None,
                Utc::now(),
                true,
                &default_options(),
            )
            .expect("send fallback plain draft");
            assert!(outcome.sent && outcome.draft_deleted && outcome.local_removed);
            assert!(!outcome.body_is_html);
            let sent = transport.sent_mail();
            let mime = String::from_utf8_lossy(&sent[0].0);
            assert!(mime.contains("fallback plain text"), "{mime}");
            assert!(
                !mime
                    .to_ascii_lowercase()
                    .contains("content-type: text/html"),
                "{mime}"
            );
            let item_ops = transport.item_ops_requests();
            assert_eq!(request_fetch_body_type(&item_ops[0]), "2");
            assert_eq!(request_fetch_body_type(&item_ops[1]), "1");
        }
    }

    #[test]
    fn present_whitespace_type2_data_is_plain_text_for_edit_and_send() {
        // edit keep 正文：Type=1 非空 + Type=2 仅空白必须是纯文本，不能先写 body 再误报身份变化。
        {
            let (_db, store, account_id, folder) = setup_drafts("present-ws-edit", Some("10"));
            let old = seed_draft(
                &store,
                account_id,
                folder.id,
                "2:old",
                "old subject",
                &["bob@example.com"],
                &[],
                Some("old body"),
                BODY_STATE_FULL,
                false,
                None,
                Vec::new(),
            );
            let params = plain_draft_params(Some("changed subject"), None);
            let prepared =
                prepare_edit(&store, account_id, "alice@example.com", "1", false, &params)
                    .expect("prepare edit");
            let transport = configure_reply(vec![
                MockReply::Ok(fetch_body_response("plain from type1", 1, false, "1")),
                MockReply::Ok(fetch_body_response_custom(
                    Some("   \n\t"),
                    Some("2"),
                    false,
                    "1",
                )),
                add_echo("2:new", "10", 5),
            ]);
            let err = execute_edit(&store, &transport, &prepared, &default_options())
                .expect_err("Add failure ends edit after content detection");
            assert!(matches!(err, Error::Protocol(_)), "got {err:?}");
            let stored = store.get_message(old.id).unwrap().unwrap();
            assert!(!stored.body_is_html);
            assert_eq!(stored.body_html, None);
            assert_eq!(stored.html_state, BODY_STATE_MISSING);
            assert_eq!(stored.body_text.as_deref(), Some("plain from type1"));
            let item_ops = transport.item_ops_requests();
            assert_eq!(item_ops.len(), 2);
            assert_eq!(request_fetch_body_type(&item_ops[0]), "1");
            assert_eq!(request_fetch_body_type(&item_ops[1]), "2");
            let sync = transport.sync_requests();
            let mime = request_add_mime(&sync[0].0);
            assert!(mime.contains("plain from type1"), "{mime}");
            assert!(
                !mime
                    .to_ascii_lowercase()
                    .contains("content-type: text/html"),
                "{mime}"
            );
        }

        // send：同样按纯文本发送，不能发送空正文、误标 HTML 或误报身份变化。
        {
            let (_db, store, account_id, folder) = setup_drafts("present-ws-send", Some("10"));
            seed_draft(
                &store,
                account_id,
                folder.id,
                "2:old",
                "subject",
                &["bob@example.com"],
                &[],
                Some("old body"),
                BODY_STATE_FULL,
                false,
                None,
                Vec::new(),
            );
            let plan = prepare_send(
                &store,
                account_id,
                "alice@example.com",
                "1",
                false,
                Vec::new(),
            )
            .expect("prepare send");
            let transport = configure_reply(vec![
                MockReply::Ok(fetch_body_response("plain from type1", 1, false, "1")),
                MockReply::Ok(fetch_body_response_custom(
                    Some("   \n\t"),
                    Some("2"),
                    false,
                    "1",
                )),
                delete_echo("2:old", "11", 1),
            ]);
            let outcome = execute_send(
                &store,
                &transport,
                &transport,
                &SystemRunner,
                &plan,
                SignMode::Plain,
                &SmimeConfig::default(),
                None,
                Utc::now(),
                true,
                &default_options(),
            )
            .expect("send present-whitespace Type=2 plain draft");
            assert!(outcome.sent && outcome.draft_deleted && outcome.local_removed);
            assert!(!outcome.body_is_html);
            let sent = transport.sent_mail();
            let mime = String::from_utf8_lossy(&sent[0].0);
            assert!(mime.contains("plain from type1"), "{mime}");
            assert!(
                !mime
                    .to_ascii_lowercase()
                    .contains("content-type: text/html"),
                "{mime}"
            );
        }
    }

    #[test]
    fn draft_body_fetch_diagnostics_distinguish_missing_node_from_present_empty() {
        // Data 节点缺失。
        {
            let (_db, store, account_id, folder) = setup_drafts("diag-missing-data", Some("10"));
            seed_draft(
                &store,
                account_id,
                folder.id,
                "2:old",
                "subject",
                &["bob@example.com"],
                &[],
                Some("old body"),
                BODY_STATE_FULL,
                false,
                None,
                Vec::new(),
            );
            let params = plain_draft_params(Some("changed"), None);
            let prepared =
                prepare_edit(&store, account_id, "alice@example.com", "1", false, &params)
                    .expect("prepare edit");
            let transport = configure_reply(vec![MockReply::Ok(fetch_body_response_custom(
                None,
                Some("1"),
                false,
                "1",
            ))]);
            let err = execute_edit(&store, &transport, &prepared, &default_options())
                .expect_err("missing Data node must error");
            let text = err.to_string();
            assert!(
                text.contains("missing AirSyncBase:Body/Data node"),
                "{text}"
            );
            assert!(text.contains("node absent"), "{text}");
            assert!(!text.contains("present but empty"), "{text}");
            assert!(transport.sync_requests().is_empty());
        }

        // Data 节点存在但为空，且 Type=2/Type=1 均为空。
        {
            let (_db, store, account_id, folder) = setup_drafts("diag-present-empty", Some("10"));
            seed_draft(
                &store,
                account_id,
                folder.id,
                "2:old",
                "subject",
                &["bob@example.com"],
                &[],
                Some("old body"),
                BODY_STATE_FULL,
                true,
                None,
                Vec::new(),
            );
            let params = plain_draft_params(Some("changed"), None);
            let prepared =
                prepare_edit(&store, account_id, "alice@example.com", "1", false, &params)
                    .expect("prepare edit");
            let transport = configure_reply(vec![
                MockReply::Ok(fetch_body_response_custom(Some(""), Some("2"), false, "1")),
                MockReply::Ok(fetch_body_response_custom(Some(""), Some("1"), false, "1")),
            ]);
            let err = execute_edit(&store, &transport, &prepared, &default_options())
                .expect_err("present-empty both bodies must error");
            let text = err.to_string();
            assert!(text.contains("present but empty"), "{text}");
            assert!(!text.contains("node absent"), "{text}");
            let item_ops = transport.item_ops_requests();
            assert_eq!(item_ops.len(), 2);
            assert_eq!(request_fetch_body_type(&item_ops[0]), "2");
            assert_eq!(request_fetch_body_type(&item_ops[1]), "1");
            assert!(transport.sync_requests().is_empty());
        }
    }

    #[test]
    fn draft_commands_use_non_default_drafts_server_id_in_bootstrap_add_and_readback() {
        let (_db, store, account_id, folder) =
            setup_drafts_with_server_id("non-default-drafts", None, "7");
        let params = new_params(&["bob@example.com"], &[], "s", "b", false, Vec::new());
        let prepared =
            prepare_new(&store, account_id, "alice@example.com", &params).expect("prepare");
        let transport = configure_reply(vec![
            MockReply::Ok(bootstrap_response_with(
                None,
                Some("1"),
                Some("7"),
                Some("1"),
            )),
            add_echo_for("7", "7:new", "2", 1),
            MockReply::Ok(sync_readback_response_for("7", "3", Vec::new())),
        ]);
        let outcome = execute_new(&store, &transport, &prepared, &default_options())
            .expect("non-default drafts collection");
        assert!(outcome.message_id.is_some());
        assert_eq!(outcome.folder_server_id, "7");
        assert_eq!(outcome.sync_key.as_deref(), Some("3"));
        let sync = transport.sync_requests();
        assert_eq!(sync.len(), 3);
        for (body, _) in &sync {
            let collection = request_collection_node(body);
            assert_eq!(
                collection
                    .child_named(PAGE_AS, "CollectionId")
                    .and_then(WbxmlNode::text_value),
                Some("7")
            );
        }
        assert_eq!(store.get_sync_key(folder.id).unwrap().as_deref(), Some("3"));
    }

    #[test]
    fn draft_targets_in_other_folders_are_rejected_by_id() {
        let (_db, store, account_id, folder) = setup_drafts("cross-folder-target", Some("10"));
        let _ = folder;
        let inbox = store
            .upsert_folders(
                account_id,
                &[Folder {
                    server_id: "1".to_string(),
                    parent_id: "0".to_string(),
                    display_name: "收件箱".to_string(),
                    folder_type: 2,
                }],
            )
            .unwrap()
            .into_iter()
            .find(|folder| folder.server_id == "1")
            .unwrap();
        let message = NewMessage {
            server_id: "1:inbox1".to_string(),
            subject: Some("inbox mail".to_string()),
            to_addrs: vec!["bob@example.com".to_string()],
            body_text: Some("body".to_string()),
            body_state: BODY_STATE_FULL.to_string(),
            present: PresentFields::all(),
            ..NewMessage::default()
        };
        let inbox_id = store.upsert_message(inbox.id, &message).unwrap();

        let params = plain_draft_params(Some("changed"), None);
        let err = prepare_edit(
            &store,
            account_id,
            "alice@example.com",
            &inbox_id.to_string(),
            true,
            &params,
        )
        .expect_err("edit must reject non-drafts target");
        assert!(matches!(err, Error::InvalidInput(_)), "got {err:?}");
        assert!(err.to_string().contains("drafts folder"), "{err}");

        let err = prepare_send(
            &store,
            account_id,
            "alice@example.com",
            &inbox_id.to_string(),
            true,
            Vec::new(),
        )
        .expect_err("send must reject non-drafts target");
        assert!(matches!(err, Error::InvalidInput(_)), "got {err:?}");
        assert!(err.to_string().contains("drafts folder"), "{err}");

        let err = prepare_delete(&store, account_id, &inbox_id.to_string(), true)
            .expect_err("delete must reject non-drafts target");
        assert!(matches!(err, Error::InvalidInput(_)), "got {err:?}");
        assert!(err.to_string().contains("drafts folder"), "{err}");
    }
    #[test]
    fn edit_keep_refetches_changed_file_reference_and_never_uses_stale_local_path() {
        let (db, store, account_id, folder) = setup_drafts("refetch-changed-ref", Some("10"));
        let local_file = db.dir.join("old-local.bin");
        fs::write(&local_file, b"OLD-LOCAL").unwrap();
        let old = seed_draft(
            &store,
            account_id,
            folder.id,
            "2:old",
            "subject",
            &["bob@example.com"],
            &[],
            Some("old body"),
            BODY_STATE_FULL,
            false,
            None,
            vec![NewAttachment {
                display_name: Some("a.txt".to_string()),
                file_reference: "2:old:1".to_string(),
                size: Some(9),
                is_inline: false,
                content_id: None,
            }],
        );
        let old_attachment = old.attachments[0].clone();
        let identity = MessageIdentity::new(account_id, &old);
        store
            .update_attachment_local_path(
                &identity,
                old_attachment.id,
                &old_attachment.file_reference,
                local_file.to_str().unwrap(),
            )
            .unwrap();
        assert_eq!(
            store.get_message(old.id).unwrap().unwrap().attachments[0]
                .local_path
                .as_deref(),
            local_file.to_str()
        );

        // Sync 更新：同名但 FileReference 已变化，旧 local_path 必须弃用。
        let update = NewMessage {
            server_id: "2:old".to_string(),
            has_attachments: true,
            attachments: vec![NewAttachment {
                display_name: Some("a.txt".to_string()),
                file_reference: "2:old:new".to_string(),
                size: Some(7),
                is_inline: false,
                content_id: None,
            }],
            present: PresentFields {
                attachments: true,
                ..PresentFields::none()
            },
            ..NewMessage::default()
        };
        store.upsert_message(folder.id, &update).unwrap();
        let updated = store.get_message(old.id).unwrap().unwrap();
        assert_eq!(updated.attachments[0].file_reference, "2:old:new");
        assert_eq!(updated.attachments[0].local_path, None);

        let params = plain_draft_params(Some("new subject"), Some("new body"));
        let prepared = prepare_edit(&store, account_id, "alice@example.com", "1", false, &params)
            .expect("prepare edit");
        let transport = configure_reply(vec![
            MockReply::Ok(fetch_attachment_response(b"NEWDATA")),
            add_echo("2:new", "10", 1),
            delete_echo("2:old", "11", 1),
            MockReply::Ok(sync_readback_response("12", Vec::new())),
        ]);
        let outcome =
            execute_edit(&store, &transport, &prepared, &default_options()).expect("edit keep");
        assert_eq!(outcome.attachments[0].name, "a.txt");
        assert_eq!(outcome.attachments[0].size, Some(7));
        let item_ops = transport.item_ops_requests();
        assert_eq!(item_ops.len(), 1);
        let item_text = String::from_utf8_lossy(&item_ops[0]);
        assert!(item_text.contains("2:old:new"), "{item_text}");
        assert!(!item_text.contains("2:old:1"), "{item_text}");
        let sync = transport.sync_requests();
        let mime = request_add_mime(&sync[0].0);
        let new_b64 = base64::engine::general_purpose::STANDARD.encode(b"NEWDATA");
        let old_b64 = base64::engine::general_purpose::STANDARD.encode(b"OLD-LOCAL");
        assert!(mime.contains(&new_b64), "{mime}");
        assert!(!mime.contains(&old_b64), "{mime}");
    }

    fn set_draft_reply_headers(
        store: &Store,
        account_id: i64,
        message_id: i64,
        in_reply_to: &str,
        references: &[&str],
    ) {
        let message = store.get_message(message_id).unwrap().unwrap();
        let identity = MessageIdentity::new(account_id, &message);
        let references_header = if references.is_empty() {
            None
        } else {
            Some(references.join(" "))
        };
        assert!(store
            .update_message_threading_headers(
                &identity,
                "<draft-origin@example.com>",
                Some(in_reply_to),
                references_header.as_deref(),
                None,
            )
            .unwrap());
    }

    #[test]
    fn new_with_reply_headers_writes_mime_and_local_row_and_survives_readback() {
        let (_db, store, account_id, folder) = setup_drafts("new_reply_headers", Some("10"));
        let mut params = new_params(
            &["bob@example.com"],
            &[],
            "Re: Hello",
            "quoted reply body",
            false,
            Vec::new(),
        );
        params.in_reply_to = Some("<orig@example.com>".to_string());
        params.references = vec![
            "<r1@example.com>".to_string(),
            "<orig@example.com>".to_string(),
        ];
        let prepared =
            prepare_new(&store, account_id, "alice@example.com", &params).expect("prepare");
        let mime = String::from_utf8(prepared.mime.clone()).unwrap();
        assert!(mime.contains("In-Reply-To: <orig@example.com>"), "{mime}");
        assert!(
            mime.contains("References: <r1@example.com> <orig@example.com>")
                || mime.contains("References: <r1@example.com>\r\n\t <orig@example.com>"),
            "{mime}"
        );

        let transport = configure_reply(vec![
            add_echo("2:new", "10", 1),
            MockReply::Ok(sync_readback_response("11", Vec::new())),
        ]);
        let outcome = execute_new(&store, &transport, &prepared, &default_options()).expect("new");
        assert!(outcome.warning.is_none());
        let stored = store
            .get_message_by_server_id(folder.id, "2:new")
            .unwrap()
            .expect("local row");
        assert_eq!(stored.in_reply_to.as_deref(), Some("<orig@example.com>"));
        assert_eq!(
            stored.references_header.as_deref(),
            Some("<r1@example.com> <orig@example.com>")
        );
        let sync = transport.sync_requests();
        assert!(request_add_mime(&sync[0].0).contains("In-Reply-To: <orig@example.com>"));
    }

    #[test]
    fn new_with_reply_headers_fallback_local_row_keeps_headers_when_readback_fails() {
        let (_db, store, account_id, folder) = setup_drafts("new_reply_fallback", Some("10"));
        let mut params = new_params(
            &["bob@example.com"],
            &[],
            "Re: Hello",
            "body",
            false,
            Vec::new(),
        );
        params.in_reply_to = Some("<orig@example.com>".to_string());
        params.references = vec!["<orig@example.com>".to_string()];
        let prepared =
            prepare_new(&store, account_id, "alice@example.com", &params).expect("prepare");
        let transport = MockTransport::new(vec![
            add_echo("2:new", "10", 1),
            MockReply::Err("readback down".to_string()),
        ]);
        let outcome = execute_new(&store, &transport, &prepared, &default_options()).expect("new");
        assert!(outcome.warning.is_some());
        let stored = store
            .get_message_by_server_id(folder.id, "2:new")
            .unwrap()
            .expect("fallback row");
        assert_eq!(stored.in_reply_to.as_deref(), Some("<orig@example.com>"));
        assert_eq!(
            stored.references_header.as_deref(),
            Some("<orig@example.com>")
        );
    }

    #[test]
    fn edit_reply_origin_inherits_headers_in_mime_local_row_and_partial_outcome() {
        let (_db, store, account_id, folder) = setup_drafts("edit_reply_headers", Some("10"));
        let old = seed_draft(
            &store,
            account_id,
            folder.id,
            "2:old",
            "Re: Hello",
            &["bob@example.com"],
            &[],
            Some("old body"),
            BODY_STATE_FULL,
            false,
            None,
            Vec::new(),
        );
        set_draft_reply_headers(
            &store,
            account_id,
            old.id,
            "<orig@example.com>",
            &["<r1@example.com>", "<orig@example.com>"],
        );
        let params = plain_draft_params(Some("Re: Updated"), Some("new body"));
        let prepared = prepare_edit(&store, account_id, "alice@example.com", "1", false, &params)
            .expect("prepare edit");
        let transport = configure_reply(vec![
            add_echo("2:new", "10", 1),
            delete_echo("2:old", "11", 1),
            MockReply::Ok(sync_readback_response("12", Vec::new())),
        ]);
        let outcome =
            execute_edit(&store, &transport, &prepared, &default_options()).expect("edit");
        assert_eq!(outcome.in_reply_to.as_deref(), Some("<orig@example.com>"));
        assert_eq!(
            outcome.references,
            vec![
                "<r1@example.com>".to_string(),
                "<orig@example.com>".to_string()
            ]
        );
        let sync = transport.sync_requests();
        let mime = request_add_mime(&sync[0].0);
        assert!(mime.contains("In-Reply-To: <orig@example.com>"), "{mime}");
        assert!(
            mime.contains("References: <r1@example.com> <orig@example.com>")
                || mime.contains("References: <r1@example.com>\r\n\t <orig@example.com>"),
            "{mime}"
        );
        let stored = store
            .get_message_by_server_id(folder.id, "2:new")
            .unwrap()
            .expect("new row");
        assert_eq!(stored.in_reply_to.as_deref(), Some("<orig@example.com>"));
        assert_eq!(
            stored.references_header.as_deref(),
            Some("<r1@example.com> <orig@example.com>")
        );

        // partial edit（Add 返回与旧 ServerId 相同）：outcome 仍带线程头供 7 字段 JSON。
        let old2 = seed_draft(
            &store,
            account_id,
            folder.id,
            "2:old2",
            "Re: Again",
            &["bob@example.com"],
            &[],
            Some("old body 2"),
            BODY_STATE_FULL,
            false,
            None,
            Vec::new(),
        );
        set_draft_reply_headers(
            &store,
            account_id,
            old2.id,
            "<orig2@example.com>",
            &["<orig2@example.com>"],
        );
        let prepared2 = prepare_edit(
            &store,
            account_id,
            "alice@example.com",
            &old2.id.to_string(),
            true,
            &plain_draft_params(Some("Re: Again edited"), Some("new body 2")),
        )
        .expect("prepare partial");
        let transport2 = configure_reply(vec![add_echo("2:old2", "10", 1)]);
        let partial = execute_edit(&store, &transport2, &prepared2, &default_options())
            .expect("partial edit returns Ok");
        assert_eq!(partial.in_reply_to.as_deref(), Some("<orig2@example.com>"));
        assert_eq!(partial.references, vec!["<orig2@example.com>".to_string()]);
        assert!(partial.warning.is_some());
    }

    #[test]
    fn send_rebuilds_mime_with_reply_headers_from_local_draft_row() {
        let (_db, store, account_id, folder) = setup_drafts("send_reply_headers", Some("10"));
        let draft = seed_draft(
            &store,
            account_id,
            folder.id,
            "2:old",
            "Re: Hello",
            &["bob@example.com"],
            &[],
            Some("draft body"),
            BODY_STATE_FULL,
            false,
            None,
            Vec::new(),
        );
        set_draft_reply_headers(
            &store,
            account_id,
            draft.id,
            "<orig@example.com>",
            &["<r1@example.com>", "<orig@example.com>"],
        );
        let plan = prepare_send(
            &store,
            account_id,
            "alice@example.com",
            "1",
            false,
            Vec::new(),
        )
        .expect("prepare send");
        assert_eq!(
            plan.message.in_reply_to.as_deref(),
            Some("<orig@example.com>")
        );
        assert_eq!(
            plan.message.references_tokens(),
            vec![
                "<r1@example.com>".to_string(),
                "<orig@example.com>".to_string()
            ]
        );
        let transport = configure_reply(vec![
            MockReply::Ok(fetch_body_response("draft body", 1, false, "1")),
            MockReply::Ok(fetch_body_response("draft body", 2, false, "1")),
            delete_echo("2:old", "11", 1),
        ]);
        let outcome = execute_send(
            &store,
            &transport,
            &transport,
            &SystemRunner,
            &plan,
            SignMode::Plain,
            &SmimeConfig::default(),
            None,
            Utc::now(),
            true,
            &default_options(),
        )
        .expect("send draft");
        assert_eq!(outcome.in_reply_to.as_deref(), Some("<orig@example.com>"));
        assert_eq!(
            outcome.references,
            vec![
                "<r1@example.com>".to_string(),
                "<orig@example.com>".to_string()
            ]
        );
        let sent = transport.sent_mail();
        assert_eq!(sent.len(), 1);
        let raw = &sent[0].0;
        let headers = mime::parse_headers(raw);
        let value = |name: &str| {
            headers
                .iter()
                .find(|(header, _)| header.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.as_str())
        };
        assert_eq!(value("In-Reply-To"), Some("<orig@example.com>"));
        assert_eq!(
            value("References"),
            Some("<r1@example.com> <orig@example.com>")
        );
        assert!(outcome.draft_deleted);
    }

    #[test]
    fn ordinary_draft_keeps_old_wire_format_without_threading_headers_or_columns() {
        let (_db, store, account_id, folder) = setup_drafts("ordinary_headers", Some("10"));
        let params = new_params(
            &["bob@example.com"],
            &[],
            "Plain",
            "body",
            false,
            Vec::new(),
        );
        let prepared =
            prepare_new(&store, account_id, "alice@example.com", &params).expect("prepare");
        let mime = String::from_utf8(prepared.mime.clone()).unwrap();
        assert!(!mime.contains("In-Reply-To"));
        assert!(!mime.contains("References"));
        let transport = configure_reply(vec![
            add_echo("2:new", "10", 1),
            MockReply::Ok(sync_readback_response("11", Vec::new())),
        ]);
        let outcome = execute_new(&store, &transport, &prepared, &default_options()).expect("new");
        assert!(outcome.warning.is_none());
        let stored = store
            .get_message_by_server_id(folder.id, "2:new")
            .unwrap()
            .unwrap();
        assert_eq!(stored.internet_message_id, None);
        assert_eq!(stored.in_reply_to, None);
        assert_eq!(stored.references_header, None);
        assert_eq!(stored.reply_to_addr, None);
    }
}
