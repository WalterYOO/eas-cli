//! 同步编排（DESIGN.md §4.4）：FolderSync 确保本地文件夹 → Sync 循环翻页 → 事务落库。
//!
//! - 先 `FolderSync(SyncKey=0)` upsert folder 表（保留本地 folder id 与已有 sync key）。
//! - 每个文件夹从 `sync_state` 取 key（无则 `"0"`）；`SyncKey=0` 的纯握手响应（只返回新 key、
//!   无 Commands/MoreAvailable）会自动再请求一次以拉取首批数据。
//! - 每页在单个事务里：保存新 SyncKey、upsert Add/Change、删除 Delete、更新 `folder.last_sync`。
//! - SyncKey 失效类 Status（3/4/9，见 [`crate::eas::status::is_sync_key_invalid`]）→ 清 key、
//!   从 `"0"` 重新 bootstrap 一次；仍失败返回可读错误。
//! - `MoreAvailable` 持续用新 key 翻页，最多 `max_pages` 页。
//! - 空 HTTP body（服务器无变化）视为无变化，保留原 SyncKey。

use serde::Serialize;
use std::time::Instant;

use crate::config::{AccountConfig, SyncConfig};
use crate::eas::folder_sync;
use crate::eas::models::{Body, MailHeader};
use crate::eas::status::{self, EasStatus};
use crate::eas::sync::{self, SyncRequestParams, DEFAULT_TRUNCATION_SIZE};
use crate::eas::transport::CommandTransport;
use crate::error::{Error, Result};
use crate::store::{
    self, NewAttachment, NewMessage, Store, StoredFolder, BODY_STATE_FULL, BODY_STATE_MISSING,
    BODY_STATE_PARTIAL,
};

/// 邮件类文件夹的 EAS Type（Inbox/Drafts/Deleted/Sent/Junk）。
pub const MAIL_FOLDER_TYPES: [u8; 5] = [2, 3, 4, 5, 12];

/// 同步选项（来自 CLI + `[sync]` 配置）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncOptions {
    /// `-f NAME`：server_id 或显示名；`None` 默认收件箱（type=2）。
    pub folder: Option<String>,
    /// `--all`：同步所有邮件类型文件夹（type 2,3,4,5,12）。
    pub all: bool,
    pub filter_type: u8,
    pub window_size: u32,
    pub max_pages: u32,
    pub truncation_size: u32,
}

impl SyncOptions {
    pub fn from_sync_config(sync: &SyncConfig) -> Self {
        Self {
            folder: None,
            all: false,
            filter_type: sync.filter_type,
            window_size: sync.window_size,
            max_pages: sync.max_pages,
            truncation_size: DEFAULT_TRUNCATION_SIZE,
        }
    }
}

/// 单个文件夹的同步汇总。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FolderSyncSummary {
    pub folder_id: i64,
    pub folder: String,
    pub server_id: String,
    pub folder_type: u8,
    pub adds: usize,
    pub updates: usize,
    pub deletes: usize,
    pub pages: u32,
    pub final_sync_key: Option<String>,
    pub hit_max_pages: bool,
    /// 是否因 SyncKey 失效自动重新 bootstrap 过。
    pub rebootstrapped: bool,
}

/// 一次 `sync` 命令的汇总。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SyncOutcome {
    pub folders: Vec<FolderSyncSummary>,
    /// 整个同步流程耗时（毫秒，非负整数）。
    pub elapsed_ms: u64,
}

/// 执行同步：FolderSync 确保本地文件夹，然后同步选中的文件夹。
#[cfg(test)]
pub fn sync_folders(
    store: &Store,
    transport: &dyn CommandTransport,
    account: &AccountConfig,
    options: &SyncOptions,
) -> Result<SyncOutcome> {
    sync_folders_with_progress(store, transport, account, options, &mut |_| {})
}

/// 与 [`sync_folders`] 相同，但向 `on_progress` 报告简洁进度（每个文件夹一次 +
/// 需要翻页时每后续页一次）。进度文本不含任何凭据。
pub fn sync_folders_with_progress(
    store: &Store,
    transport: &dyn CommandTransport,
    account: &AccountConfig,
    options: &SyncOptions,
    on_progress: &mut dyn FnMut(&str),
) -> Result<SyncOutcome> {
    let started = Instant::now();
    let account_id = store.upsert_account(
        &account.email,
        &account.server,
        &account.device_id,
        &account.device_type,
    )?;

    // 先做 FolderSync(SyncKey=0) 覆盖/补齐本地文件夹表。
    let folder_request = folder_sync::build_request("0")?;
    let folder_bytes = transport
        .post("FolderSync", &folder_request, true)
        .map_err(|err| with_context(err, "FolderSync"))?;
    let folder_response = folder_sync::parse_response(&folder_bytes)
        .map_err(|err| with_context(err, "FolderSync"))?;
    store.upsert_folders(account_id, &folder_response.folders)?;

    let targets: Vec<StoredFolder> = if options.all {
        store
            .list_folders(account_id)?
            .into_iter()
            .filter(|folder| MAIL_FOLDER_TYPES.contains(&folder.folder_type))
            .collect()
    } else {
        vec![resolve_folder(
            store,
            account_id,
            options.folder.as_deref(),
        )?]
    };

    let mut summaries = Vec::with_capacity(targets.len());
    for folder in &targets {
        on_progress(&format!(
            "syncing {} ({})...",
            folder.name, folder.server_id
        ));
        summaries.push(sync_one_folder(
            store,
            transport,
            folder,
            options,
            on_progress,
        )?);
    }
    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    Ok(SyncOutcome {
        folders: summaries,
        elapsed_ms,
    })
}

/// 解析目标文件夹：指定 server_id / 显示名（大小写不敏感）/ 类型名；默认收件箱（type=2）。
pub fn resolve_folder(store: &Store, account_id: i64, query: Option<&str>) -> Result<StoredFolder> {
    if let Some(query) = query.map(str::trim).filter(|query| !query.is_empty()) {
        if let Some(folder) = store.find_folder_by_name_or_id(account_id, query)? {
            return Ok(folder);
        }
        let lower = query.to_lowercase();
        if matches!(lower.as_str(), "inbox" | "收件箱") {
            if let Some(folder) = store.folder_by_type(account_id, 2)? {
                return Ok(folder);
            }
        }
        let folders = store.list_folders(account_id)?;
        if let Some(folder) = folders
            .iter()
            .find(|folder| folder.type_name().to_lowercase() == lower)
        {
            return Ok(folder.clone());
        }
        return Err(Error::Config(format!(
            "folder not found: {query}; available folders: {} (run `eas-cli sync` to refresh folders)",
            format_available_folders(&folders)
        )));
    }

    if let Some(folder) = store.folder_by_type(account_id, 2)? {
        return Ok(folder);
    }
    let folders = store.list_folders(account_id)?;
    if let Some(folder) = folders.iter().find(|folder| {
        matches!(
            folder.name.trim().to_lowercase().as_str(),
            "收件箱" | "inbox"
        )
    }) {
        return Ok(folder.clone());
    }
    Err(Error::Config(format!(
        "inbox folder not found; available folders: {}",
        format_available_folders(&folders)
    )))
}

fn format_available_folders(folders: &[StoredFolder]) -> String {
    if folders.is_empty() {
        return "(none)".to_string();
    }
    folders
        .iter()
        .map(|folder| {
            format!(
                "{} [server_id={}, type={}]",
                folder.name, folder.server_id, folder.folder_type
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}

pub(crate) fn sync_one_folder(
    store: &Store,
    transport: &dyn CommandTransport,
    folder: &StoredFolder,
    options: &SyncOptions,
    on_progress: &mut dyn FnMut(&str),
) -> Result<FolderSyncSummary> {
    let mut key = store
        .get_sync_key(folder.id)?
        .unwrap_or_else(|| "0".to_string());
    let mut rebootstrap_done = false;
    let mut bootstrap_handshake_done = false;
    let mut hit_max_pages = false;
    let mut data_pages: u32 = 0;
    let mut adds = 0usize;
    let mut updates = 0usize;
    let mut deletes = 0usize;
    let max_pages = options.max_pages.max(1);
    // 草稿箱固定 FilterType=0：FilterType=6 会隐藏超过 3 个月的草稿（含 `sync --all`）。
    let effective_filter_type = if folder.folder_type == 3 {
        crate::eas::draft::DRAFTS_FILTER_TYPE
    } else {
        options.filter_type
    };

    loop {
        let page_context = format!(
            "Sync folder \"{}\" (server_id {}, page {})",
            folder.name,
            folder.server_id,
            data_pages + 1
        );
        let requested_key = key.clone();
        let request = sync::build_request(&SyncRequestParams {
            sync_key: &requested_key,
            collection_id: &folder.server_id,
            window_size: options.window_size,
            filter_type: effective_filter_type,
            truncation_size: options.truncation_size,
        })
        .map_err(|err| with_context(err, &page_context))?;

        let bytes = transport
            .post("Sync", &request, true)
            .map_err(|err| with_context(err, &page_context))?;

        // 空 body（服务器无变化）：保留原 SyncKey，但仍更新 folder.last_sync。
        if bytes.is_empty() {
            let now = store::now_utc_iso();
            store.update_folder_last_sync(folder.id, &now)?;
            break;
        }

        let response =
            sync::parse_response(&bytes).map_err(|err| with_context(err, &page_context))?;

        if response.status == status::STATUS_SUCCESS {
            let new_key = response.sync_key.clone();
            let effective_key = new_key.clone().unwrap_or_else(|| key.clone());
            let new_adds: Vec<NewMessage> = response
                .adds
                .iter()
                .map(mail_header_to_new_message)
                .collect();
            let new_changes: Vec<NewMessage> = response
                .changes
                .iter()
                .map(mail_header_to_new_message)
                .collect();
            let now = store::now_utc_iso();
            store.apply_sync_page(
                folder.id,
                new_key.as_deref(),
                &new_adds,
                &new_changes,
                &response.deletes,
                &now,
            )?;
            adds += new_adds.len();
            updates += new_changes.len();
            deletes += response.deletes.len();
            key = effective_key;

            let had_commands =
                !new_adds.is_empty() || !new_changes.is_empty() || !response.deletes.is_empty();
            // SyncKey=0 的纯握手响应（只给新 key）需要再用新 key 请求一次拉数据。
            let is_bootstrap_handshake = requested_key == "0"
                && !had_commands
                && !response.more_available
                && new_key.as_deref().is_some_and(|value| value != "0");
            if is_bootstrap_handshake && !bootstrap_handshake_done {
                bootstrap_handshake_done = true;
                continue;
            }

            data_pages += 1;
            if response.more_available {
                if data_pages >= max_pages {
                    hit_max_pages = true;
                    break;
                }
                on_progress(&format!(
                    "syncing {} ({}) page {}...",
                    folder.name,
                    folder.server_id,
                    data_pages + 1
                ));
                continue;
            }
            break;
        } else if status::is_sync_key_invalid(response.status) {
            if rebootstrap_done {
                let status = EasStatus::from_code(response.status);
                return Err(Error::Protocol(format!(
                    "{page_context}: Sync failed with Status={} ({}: {}) even after re-bootstrapping from SyncKey=0",
                    status.code(),
                    status.name(),
                    status.description()
                )));
            }
            rebootstrap_done = true;
            store.clear_sync_key(folder.id)?;
            key = "0".to_string();
            // 重新从 SyncKey=0 握手时，必须重新允许一次纯握手响应，
            // 否则会跳过新 key 的数据页（尤其是本次前面已完成初始握手或翻页中途失效）。
            bootstrap_handshake_done = false;
            continue;
        } else {
            return Err(with_context(
                status::status_error("Sync", response.status),
                &page_context,
            ));
        }
    }

    Ok(FolderSyncSummary {
        folder_id: folder.id,
        folder: folder.name.clone(),
        server_id: folder.server_id.clone(),
        folder_type: folder.folder_type,
        adds,
        updates,
        deletes,
        pages: data_pages,
        final_sync_key: Some(key.clone()),
        hit_max_pages,
        rebootstrapped: rebootstrap_done,
    })
}

/// 把协议层 [`MailHeader`] 转成落库输入；根据附件名 `smime.p7m` / `smime.p7s`
/// 标记 `smime` 为 `"encrypted"` / `"signed"`（无 S/MIME 附件保持 NULL）。
///
/// 保留字段 presence：缺失字段不会在 upsert 已有消息时覆盖旧值。空 `Data` 不写入正文，
/// 也不视为 `full`。
pub fn mail_header_to_new_message(header: &MailHeader) -> NewMessage {
    let state = body_state(header.body.as_ref());
    let body_text = header
        .body
        .as_ref()
        .and_then(|body| body.data.as_deref())
        .filter(|text| !text.is_empty())
        .map(str::to_string);
    let attachments: Vec<NewAttachment> = header
        .attachments
        .iter()
        .map(|attachment| NewAttachment {
            display_name: attachment.display_name.clone(),
            file_reference: attachment.file_reference.clone(),
            size: attachment.estimated_data_size,
            is_inline: attachment.is_inline,
            content_id: attachment.content_id.clone(),
        })
        .collect();
    let smime = crate::smime::detect_kind_from_names(
        None,
        header.attachments.iter().flat_map(|attachment| {
            [
                attachment.display_name.as_deref(),
                Some(attachment.file_reference.as_str()),
            ]
            .into_iter()
            .flatten()
        }),
    )
    .map(|kind| kind.as_str().to_string());
    NewMessage {
        server_id: header.server_id.clone(),
        subject: header.subject.clone(),
        from_addr: header.from.clone(),
        to_addrs: header.to.clone(),
        cc_addrs: header.cc.clone(),
        received_at: header.date_received.clone(),
        read: header.read,
        importance: header.importance,
        message_class: header.message_class.clone(),
        body_text,
        body_state: state.to_string(),
        has_attachments: !attachments.is_empty(),
        smime,
        attachments,
        present: header.present,
    }
}

/// `body_state` 判定：full / partial / missing。
///
/// 只有非空 `Data` 且未截断才是 full；截断或 `EstimatedDataSize>0` 但 Data 缺失/为空为
/// partial；其余（包括显式空 `Data`）为 missing。
pub fn body_state(body: Option<&Body>) -> &'static str {
    match body {
        None => BODY_STATE_MISSING,
        Some(body) => {
            let has_nonempty_data = body.data.as_deref().is_some_and(|text| !text.is_empty());
            if !body.truncated && has_nonempty_data {
                BODY_STATE_FULL
            } else if body.truncated || body.estimated_data_size > 0 {
                BODY_STATE_PARTIAL
            } else {
                BODY_STATE_MISSING
            }
        }
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eas::models::Attachment;
    use crate::eas::transport::CommandTransport;
    use crate::wbxml::{self, encode, tokens, WbxmlNode};
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    const PAGE_FH: u8 = tokens::PAGE_FOLDER_HIERARCHY;
    const PAGE_AS: u8 = tokens::PAGE_AIRSYNC;
    const PAGE_EMAIL: u8 = tokens::PAGE_EMAIL;
    const PAGE_ASB: u8 = tokens::PAGE_AIRSYNC_BASE;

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

        fn sync_keys(&self) -> Vec<String> {
            self.requests
                .borrow()
                .iter()
                .filter(|(cmd, _, _)| cmd == "Sync")
                .map(|(_, body, _)| request_sync_key(body))
                .collect()
        }

        fn sync_collection_ids(&self) -> Vec<String> {
            self.requests
                .borrow()
                .iter()
                .filter(|(cmd, _, _)| cmd == "Sync")
                .map(|(_, body, _)| request_collection_id(body))
                .collect()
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
                None => Err(Error::Network(format!(
                    "mock transport exhausted before {cmd}"
                ))),
            }
        }
    }

    fn ok(bytes: Vec<u8>) -> MockReply {
        MockReply::Ok(bytes)
    }

    fn request_sync_key(body: &[u8]) -> String {
        let nodes = wbxml::decode(body).expect("decode Sync request");
        let root = &nodes[0];
        let collection = root
            .child_named(PAGE_AS, "Collections")
            .and_then(|node| node.child_named(PAGE_AS, "Collection"))
            .expect("Collection in Sync request");
        collection
            .child_named(PAGE_AS, "SyncKey")
            .and_then(WbxmlNode::text_value)
            .expect("SyncKey in Sync request")
            .to_string()
    }

    fn request_collection_id(body: &[u8]) -> String {
        let nodes = wbxml::decode(body).expect("decode Sync request");
        let root = &nodes[0];
        let collection = root
            .child_named(PAGE_AS, "Collections")
            .and_then(|node| node.child_named(PAGE_AS, "Collection"))
            .expect("Collection in Sync request");
        collection
            .child_named(PAGE_AS, "CollectionId")
            .and_then(WbxmlNode::text_value)
            .expect("CollectionId in Sync request")
            .to_string()
    }

    fn request_filter_type(body: &[u8]) -> String {
        let nodes = wbxml::decode(body).expect("decode Sync request");
        let root = &nodes[0];
        root.child_named(PAGE_AS, "Collections")
            .and_then(|node| node.child_named(PAGE_AS, "Collection"))
            .and_then(|node| node.child_named(PAGE_AS, "Options"))
            .and_then(|node| node.child_named(PAGE_AS, "FilterType"))
            .and_then(WbxmlNode::text_value)
            .expect("FilterType in Sync request")
            .to_string()
    }

    fn foldersync_response(folders: &[(&str, &str, u8)]) -> Vec<u8> {
        let adds: Vec<WbxmlNode> = folders
            .iter()
            .map(|(server_id, name, folder_type)| {
                WbxmlNode::with_children(
                    PAGE_FH,
                    "Add",
                    vec![
                        WbxmlNode::text(PAGE_FH, "ServerId", *server_id),
                        WbxmlNode::text(PAGE_FH, "ParentId", "0"),
                        WbxmlNode::text(PAGE_FH, "DisplayName", *name),
                        WbxmlNode::text(PAGE_FH, "Type", folder_type.to_string()),
                    ],
                )
            })
            .collect();
        let mut children = vec![
            WbxmlNode::text(PAGE_FH, "Status", "1"),
            WbxmlNode::text(PAGE_FH, "SyncKey", "1"),
        ];
        if !adds.is_empty() {
            children.push(WbxmlNode::with_children(PAGE_FH, "Changes", adds));
        }
        encode(&WbxmlNode::with_children(PAGE_FH, "FolderSync", children)).expect("encode")
    }

    fn body_node(data: Option<&str>, estimated: u32, truncated: Option<bool>) -> WbxmlNode {
        let mut children = vec![
            WbxmlNode::text(PAGE_ASB, "Type", "1"),
            WbxmlNode::text(PAGE_ASB, "EstimatedDataSize", estimated.to_string()),
        ];
        if let Some(truncated) = truncated {
            children.push(WbxmlNode::text(
                PAGE_ASB,
                "Truncated",
                if truncated { "1" } else { "0" },
            ));
        }
        if let Some(data) = data {
            children.push(WbxmlNode::text(PAGE_ASB, "Data", data));
        }
        WbxmlNode::with_children(PAGE_ASB, "Body", children)
    }

    fn app_data(subject: &str, body: Option<WbxmlNode>, attachments: Vec<WbxmlNode>) -> WbxmlNode {
        let mut children = vec![
            WbxmlNode::text(PAGE_EMAIL, "Subject", subject),
            WbxmlNode::text(PAGE_EMAIL, "From", "Alice <alice@example.com>"),
            WbxmlNode::text(PAGE_EMAIL, "To", "bob@example.com, carol@example.com"),
            WbxmlNode::text(PAGE_EMAIL, "DateReceived", "2026-12-20T10:00:00.000Z"),
            WbxmlNode::text(PAGE_EMAIL, "Read", "0"),
            WbxmlNode::text(PAGE_EMAIL, "Importance", "1"),
            WbxmlNode::text(PAGE_EMAIL, "MessageClass", "IPM.Note"),
        ];
        if let Some(body) = body {
            children.push(body);
        }
        if !attachments.is_empty() {
            children.push(WbxmlNode::with_children(
                PAGE_ASB,
                "Attachments",
                attachments,
            ));
        }
        WbxmlNode::with_children(PAGE_AS, "ApplicationData", children)
    }

    fn attachment_node(name: &str, file_reference: &str, size: u32) -> WbxmlNode {
        WbxmlNode::with_children(
            PAGE_ASB,
            "Attachment",
            vec![
                WbxmlNode::text(PAGE_ASB, "DisplayName", name),
                WbxmlNode::text(PAGE_ASB, "FileReference", file_reference),
                WbxmlNode::text(PAGE_ASB, "EstimatedDataSize", size.to_string()),
                WbxmlNode::text(PAGE_ASB, "IsInline", "0"),
                WbxmlNode::text(PAGE_ASB, "Method", "1"),
            ],
        )
    }

    fn add_node(server_id: &str, app: WbxmlNode) -> WbxmlNode {
        WbxmlNode::with_children(
            PAGE_AS,
            "Add",
            vec![WbxmlNode::text(PAGE_AS, "ServerId", server_id), app],
        )
    }

    fn change_node(server_id: &str, app: WbxmlNode) -> WbxmlNode {
        WbxmlNode::with_children(
            PAGE_AS,
            "Change",
            vec![WbxmlNode::text(PAGE_AS, "ServerId", server_id), app],
        )
    }

    fn delete_node(server_id: &str) -> WbxmlNode {
        WbxmlNode::with_children(
            PAGE_AS,
            "Delete",
            vec![WbxmlNode::text(PAGE_AS, "ServerId", server_id)],
        )
    }

    fn sync_response(
        collection_id: &str,
        status: &str,
        sync_key: &str,
        more_available: bool,
        commands: Vec<WbxmlNode>,
    ) -> Vec<u8> {
        let mut collection_children = vec![
            WbxmlNode::text(PAGE_AS, "SyncKey", sync_key),
            WbxmlNode::text(PAGE_AS, "CollectionId", collection_id),
            WbxmlNode::text(PAGE_AS, "Status", status),
        ];
        if more_available {
            collection_children.push(WbxmlNode::new(PAGE_AS, "MoreAvailable"));
        }
        if !commands.is_empty() {
            collection_children.push(WbxmlNode::with_children(PAGE_AS, "Commands", commands));
        }
        let collections = WbxmlNode::with_children(
            PAGE_AS,
            "Collections",
            vec![WbxmlNode::with_children(
                PAGE_AS,
                "Collection",
                collection_children,
            )],
        );
        let root = WbxmlNode::with_children(PAGE_AS, "Sync", vec![collections]);
        encode(&root).expect("encode Sync response")
    }

    fn test_account() -> AccountConfig {
        AccountConfig {
            email: "alice@example.com".to_string(),
            server: "mail.example.com".to_string(),
            device_id: "eascli-12345678".to_string(),
            device_type: "eascli".to_string(),
        }
    }

    fn default_options() -> SyncOptions {
        SyncOptions {
            folder: None,
            all: false,
            filter_type: 6,
            window_size: 25,
            max_pages: 40,
            truncation_size: DEFAULT_TRUNCATION_SIZE,
        }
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
                "eas-cli-service-sync-test-{}-{}-{}",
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

    fn seed_folder_key(store: &Store, key: &str) -> i64 {
        let account = test_account();
        let account_id = store
            .upsert_account(
                &account.email,
                &account.server,
                &account.device_id,
                &account.device_type,
            )
            .unwrap();
        let folders = store
            .upsert_folders(
                account_id,
                &[crate::eas::models::Folder {
                    server_id: "1".to_string(),
                    parent_id: "0".to_string(),
                    display_name: "收件箱".to_string(),
                    folder_type: 2,
                }],
            )
            .unwrap();
        let folder_id = folders[0].id;
        store.save_sync_key(folder_id, key).unwrap();
        folder_id
    }

    #[test]
    fn bootstrap_handshake_paginates_and_writes_messages() {
        let db = TempDb::new("flow");
        let store = Store::open(&db.path).unwrap();
        let folder_sync = foldersync_response(&[("1", "收件箱", 2)]);

        let page1 = sync_response(
            "1",
            "1",
            "11",
            true,
            vec![
                add_node(
                    "1:full",
                    app_data(
                        "Full message",
                        Some(body_node(Some("hello"), 5, Some(false))),
                        vec![attachment_node("a.txt", "ref-a", 10)],
                    ),
                ),
                change_node(
                    "1:chg",
                    app_data(
                        "Partial change",
                        Some(body_node(Some("prefix"), 500, Some(true))),
                        vec![],
                    ),
                ),
                delete_node("1:gone"),
            ],
        );
        let page2 = sync_response(
            "1",
            "1",
            "12",
            false,
            vec![
                add_node(
                    "1:partial",
                    app_data("Missing data", Some(body_node(None, 100, None)), vec![]),
                ),
                add_node("1:missing", app_data("No body", None, vec![])),
            ],
        );
        let transport = MockTransport::new(vec![
            ok(folder_sync),
            ok(sync_response("1", "1", "10", false, vec![])), // bootstrap handshake
            ok(page1),
            ok(page2),
        ]);

        let outcome = sync_folders(&store, &transport, &test_account(), &default_options())
            .expect("sync succeeds");
        assert_eq!(outcome.folders.len(), 1);
        let summary = &outcome.folders[0];
        assert_eq!(summary.folder, "收件箱");
        assert_eq!(summary.server_id, "1");
        assert_eq!(summary.adds, 3);
        assert_eq!(summary.updates, 1);
        assert_eq!(summary.deletes, 1);
        assert_eq!(summary.pages, 2);
        assert_eq!(summary.final_sync_key.as_deref(), Some("12"));
        assert!(!summary.hit_max_pages);
        assert!(!summary.rebootstrapped);

        assert_eq!(
            transport
                .requests()
                .iter()
                .map(|(cmd, _, _)| cmd.as_str())
                .collect::<Vec<_>>(),
            vec!["FolderSync", "Sync", "Sync", "Sync"]
        );
        assert_eq!(
            transport.sync_keys(),
            vec!["0".to_string(), "10".to_string(), "11".to_string()]
        );
        assert_eq!(transport.sync_collection_ids(), vec!["1", "1", "1"]);

        let account_id = store
            .account_by_email("alice@example.com")
            .unwrap()
            .unwrap()
            .id;
        let folder = store.folder_by_server_id(account_id, "1").unwrap().unwrap();
        assert_eq!(
            store.get_sync_key(folder.id).unwrap().as_deref(),
            Some("12")
        );
        assert!(folder.last_sync.is_some());

        let full = store
            .get_message_by_server_id(folder.id, "1:full")
            .unwrap()
            .expect("full message");
        assert_eq!(full.subject.as_deref(), Some("Full message"));
        assert_eq!(full.from_addr.as_deref(), Some("Alice <alice@example.com>"));
        assert_eq!(
            full.to_addrs,
            vec![
                "bob@example.com".to_string(),
                "carol@example.com".to_string()
            ]
        );
        assert_eq!(
            full.received_at.as_deref(),
            Some("2026-12-20T10:00:00.000Z")
        );
        assert!(!full.read);
        assert_eq!(full.body_text.as_deref(), Some("hello"));
        assert_eq!(full.body_state, BODY_STATE_FULL);
        assert!(full.has_attachments);
        assert_eq!(full.attachments.len(), 1);
        assert_eq!(full.attachments[0].display_name.as_deref(), Some("a.txt"));
        assert_eq!(full.attachments[0].file_reference, "ref-a");
        assert_eq!(full.attachments[0].size, Some(10));
        assert!(full.smime.is_none());

        let partial_truncated = store
            .get_message_by_server_id(folder.id, "1:chg")
            .unwrap()
            .unwrap();
        assert_eq!(partial_truncated.body_state, BODY_STATE_PARTIAL);
        assert_eq!(partial_truncated.body_text.as_deref(), Some("prefix"));

        let partial_no_data = store
            .get_message_by_server_id(folder.id, "1:partial")
            .unwrap()
            .unwrap();
        assert_eq!(partial_no_data.body_state, BODY_STATE_PARTIAL);
        assert!(partial_no_data.body_text.is_none());

        let missing = store
            .get_message_by_server_id(folder.id, "1:missing")
            .unwrap()
            .unwrap();
        assert_eq!(missing.body_state, BODY_STATE_MISSING);
        assert!(!missing.has_attachments);

        // 第二轮增量：使用已存的 key "12"，服务器无变化。
        let transport2 = MockTransport::new(vec![
            ok(foldersync_response(&[("1", "收件箱", 2)])),
            ok(sync_response("1", "1", "13", false, vec![])),
        ]);
        let outcome2 = sync_folders(&store, &transport2, &test_account(), &default_options())
            .expect("incremental sync");
        assert_eq!(outcome2.folders[0].adds, 0);
        assert_eq!(outcome2.folders[0].updates, 0);
        assert_eq!(outcome2.folders[0].deletes, 0);
        assert_eq!(outcome2.folders[0].final_sync_key.as_deref(), Some("13"));
        assert_eq!(transport2.sync_keys(), vec!["12".to_string()]);
        assert_eq!(
            store.get_sync_key(folder.id).unwrap().as_deref(),
            Some("13")
        );
    }

    #[test]
    fn invalid_sync_key_status_3_rebootstraps_once() {
        let db = TempDb::new("rebootstrap3");
        let store = Store::open(&db.path).unwrap();
        let folder_id = seed_folder_key(&store, "50");

        let transport = MockTransport::new(vec![
            ok(foldersync_response(&[("1", "收件箱", 2)])),
            // 旧 key 失效：真实服务器返回 Collection Status=3, SyncKey="0"。
            ok(sync_response("1", "3", "0", false, vec![])),
            // 从 "0" 重新 bootstrap（握手）。
            ok(sync_response("1", "1", "60", false, vec![])),
            // 新 key 拉数据。
            ok(sync_response(
                "1",
                "1",
                "61",
                false,
                vec![add_node(
                    "1:new",
                    app_data(
                        "After bootstrap",
                        Some(body_node(Some("ok"), 2, None)),
                        vec![],
                    ),
                )],
            )),
        ]);

        let outcome = sync_folders(&store, &transport, &test_account(), &default_options())
            .expect("sync recovers from status 3");
        assert!(outcome.folders[0].rebootstrapped);
        assert_eq!(outcome.folders[0].adds, 1);
        assert_eq!(outcome.folders[0].final_sync_key.as_deref(), Some("61"));
        assert_eq!(
            transport.sync_keys(),
            vec!["50".to_string(), "0".to_string(), "60".to_string()]
        );
        assert_eq!(
            store.get_sync_key(folder_id).unwrap().as_deref(),
            Some("61")
        );
        let messages = store.list_messages(folder_id, false, None, None).unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].server_id, "1:new");
    }

    #[test]
    fn invalid_sync_key_status_4_and_9_rebootstrap_once() {
        for code in ["4", "9"] {
            let db = TempDb::new(&format!("rebootstrap{code}"));
            let store = Store::open(&db.path).unwrap();
            seed_folder_key(&store, "50");
            let transport = MockTransport::new(vec![
                ok(foldersync_response(&[("1", "收件箱", 2)])),
                ok(sync_response("1", code, "0", false, vec![])),
                ok(sync_response("1", "1", "2", false, vec![])),
                ok(sync_response("1", "1", "3", false, vec![])),
            ]);
            let outcome = sync_folders(&store, &transport, &test_account(), &default_options())
                .expect("recovers");
            assert!(outcome.folders[0].rebootstrapped);
            assert_eq!(
                transport.sync_keys(),
                vec!["50".to_string(), "0".to_string(), "2".to_string()]
            );
        }
    }

    #[test]
    fn invalid_sync_key_twice_returns_readable_error() {
        let db = TempDb::new("rebootstrap_fail");
        let store = Store::open(&db.path).unwrap();
        seed_folder_key(&store, "50");
        let transport = MockTransport::new(vec![
            ok(foldersync_response(&[("1", "收件箱", 2)])),
            ok(sync_response("1", "3", "0", false, vec![])),
            ok(sync_response("1", "9", "0", false, vec![])),
        ]);
        let err = sync_folders(&store, &transport, &test_account(), &default_options())
            .expect_err("second failure should surface");
        assert!(matches!(err, Error::Protocol(_)), "got {err:?}");
        let message = err.to_string();
        assert!(message.contains("收件箱"));
        assert!(message.contains("Status=9"));
        assert!(message.contains("re-bootstrapping"));
        assert_eq!(transport.sync_keys(), vec!["50", "0"]);
    }

    #[test]
    fn max_pages_stops_loop_and_flags_hit() {
        let db = TempDb::new("max_pages");
        let store = Store::open(&db.path).unwrap();
        seed_folder_key(&store, "5");
        let transport = MockTransport::new(vec![
            ok(foldersync_response(&[("1", "收件箱", 2)])),
            ok(sync_response(
                "1",
                "1",
                "6",
                true,
                vec![add_node("1:a", app_data("A", None, vec![]))],
            )),
            ok(sync_response(
                "1",
                "1",
                "7",
                true,
                vec![add_node("1:b", app_data("B", None, vec![]))],
            )),
        ]);
        let mut options = default_options();
        options.max_pages = 2;
        let outcome = sync_folders(&store, &transport, &test_account(), &options)
            .expect("max pages stop is not an error");
        assert!(outcome.folders[0].hit_max_pages);
        assert_eq!(outcome.folders[0].pages, 2);
        assert_eq!(outcome.folders[0].adds, 2);
        assert_eq!(outcome.folders[0].final_sync_key.as_deref(), Some("7"));
        assert_eq!(transport.sync_keys(), vec!["5", "6"]);
    }

    #[test]
    fn empty_sync_body_keeps_existing_key() {
        let db = TempDb::new("empty_body");
        let store = Store::open(&db.path).unwrap();
        let folder_id = seed_folder_key(&store, "9");
        let transport = MockTransport::new(vec![
            ok(foldersync_response(&[("1", "收件箱", 2)])),
            ok(Vec::new()),
        ]);
        let outcome = sync_folders(&store, &transport, &test_account(), &default_options())
            .expect("empty body is no change");
        assert_eq!(outcome.folders[0].adds, 0);
        assert_eq!(outcome.folders[0].updates, 0);
        assert_eq!(outcome.folders[0].deletes, 0);
        assert_eq!(outcome.folders[0].pages, 0);
        assert_eq!(outcome.folders[0].final_sync_key.as_deref(), Some("9"));
        assert_eq!(store.get_sync_key(folder_id).unwrap().as_deref(), Some("9"));
        // 成功空响应也更新 folder.last_sync。
        assert!(store
            .folder_by_id(folder_id)
            .unwrap()
            .unwrap()
            .last_sync
            .is_some());
    }

    #[test]
    fn non_invalid_status_is_protocol_error_with_folder_context() {
        let db = TempDb::new("status_error");
        let store = Store::open(&db.path).unwrap();
        seed_folder_key(&store, "5");
        let transport = MockTransport::new(vec![
            ok(foldersync_response(&[("1", "收件箱", 2)])),
            ok(sync_response("1", "2", "0", false, vec![])),
        ]);
        let err = sync_folders(&store, &transport, &test_account(), &default_options())
            .expect_err("status 2 should fail");
        assert!(matches!(err, Error::Protocol(_)), "got {err:?}");
        let message = err.to_string();
        assert!(message.contains("收件箱"));
        assert!(message.contains("server_id 1"));
        assert!(message.contains("page 1"));
        assert!(message.contains("Status=2"));
    }

    #[test]
    fn transport_error_has_folder_context() {
        let db = TempDb::new("transport_error");
        let store = Store::open(&db.path).unwrap();
        seed_folder_key(&store, "5");
        let transport = MockTransport::new(vec![
            ok(foldersync_response(&[("1", "收件箱", 2)])),
            MockReply::Err("connection refused".to_string()),
        ]);
        let err = sync_folders(&store, &transport, &test_account(), &default_options())
            .expect_err("transport error should propagate");
        assert!(matches!(err, Error::Network(_)), "got {err:?}");
        let message = err.to_string();
        assert!(message.contains("收件箱"));
        assert!(message.contains("page 1"));
        assert!(message.contains("connection refused"));
    }

    #[test]
    fn folder_selection_default_name_id_and_unknown() {
        let folders = foldersync_response(&[
            ("1", "收件箱", 2),
            ("2", "草稿箱", 3),
            ("3", "已发送", 5),
            ("4", "已删除", 4),
            ("5", "垃圾邮件", 12),
            ("Contact:DEFAULT", "CONTACTS", 9),
        ]);

        // 默认 → 收件箱（type=2）。
        let db = TempDb::new("select_default");
        let store = Store::open(&db.path).unwrap();
        let transport = MockTransport::new(vec![
            ok(folders.clone()),
            ok(sync_response("1", "1", "10", false, vec![])),
            ok(sync_response("1", "1", "11", false, vec![])),
        ]);
        sync_folders(&store, &transport, &test_account(), &default_options()).unwrap();
        assert_eq!(transport.sync_collection_ids(), vec!["1", "1"]);

        // 按显示名。
        let db = TempDb::new("select_name");
        let store = Store::open(&db.path).unwrap();
        let transport = MockTransport::new(vec![
            ok(folders.clone()),
            ok(sync_response("5", "1", "20", false, vec![])),
            ok(sync_response("5", "1", "21", false, vec![])),
        ]);
        let mut options = default_options();
        options.folder = Some("垃圾邮件".to_string());
        sync_folders(&store, &transport, &test_account(), &options).unwrap();
        assert_eq!(transport.sync_collection_ids(), vec!["5", "5"]);

        // 按 server_id（含大小写不敏感）。
        let db = TempDb::new("select_id");
        let store = Store::open(&db.path).unwrap();
        let transport = MockTransport::new(vec![
            ok(folders.clone()),
            ok(sync_response("3", "1", "30", false, vec![])),
            ok(sync_response("3", "1", "31", false, vec![])),
        ]);
        let mut options = default_options();
        options.folder = Some("3".to_string());
        sync_folders(&store, &transport, &test_account(), &options).unwrap();
        assert_eq!(transport.sync_collection_ids(), vec!["3", "3"]);

        // 按类型名（已发送）。
        let db = TempDb::new("select_type_name");
        let store = Store::open(&db.path).unwrap();
        let transport = MockTransport::new(vec![
            ok(folders.clone()),
            ok(sync_response("3", "1", "40", false, vec![])),
            ok(sync_response("3", "1", "41", false, vec![])),
        ]);
        let mut options = default_options();
        options.folder = Some("已发送".to_string());
        sync_folders(&store, &transport, &test_account(), &options).unwrap();
        assert_eq!(transport.sync_collection_ids(), vec!["3", "3"]);

        // 文件夹不存在：可读错误列出可选文件夹。
        let db = TempDb::new("select_unknown");
        let store = Store::open(&db.path).unwrap();
        let transport = MockTransport::new(vec![ok(folders)]);
        let mut options = default_options();
        options.folder = Some("不存在".to_string());
        let err = sync_folders(&store, &transport, &test_account(), &options)
            .expect_err("unknown folder");
        assert!(matches!(err, Error::Config(_)), "got {err:?}");
        let message = err.to_string();
        assert!(message.contains("不存在"));
        assert!(message.contains("收件箱"));
        assert!(message.contains("垃圾邮件"));
    }

    #[test]
    fn all_syncs_only_mail_folders() {
        let db = TempDb::new("sync_all");
        let store = Store::open(&db.path).unwrap();
        let account = test_account();
        let account_id = store
            .upsert_account(
                &account.email,
                &account.server,
                &account.device_id,
                &account.device_type,
            )
            .unwrap();
        let folders = [
            ("1", "收件箱", 2),
            ("2", "草稿箱", 3),
            ("3", "已发送", 5),
            ("4", "已删除", 4),
            ("5", "垃圾邮件", 12),
            ("Contact:DEFAULT", "CONTACTS", 9),
            ("Event:DEFAULT", "CALENDAR", 8),
        ];
        let upserted = store
            .upsert_folders(
                account_id,
                &folders
                    .iter()
                    .map(|(id, name, folder_type)| crate::eas::models::Folder {
                        server_id: id.to_string(),
                        parent_id: "0".to_string(),
                        display_name: name.to_string(),
                        folder_type: *folder_type,
                    })
                    .collect::<Vec<_>>(),
            )
            .unwrap();
        for folder in &upserted {
            store.save_sync_key(folder.id, "50").unwrap();
        }
        let folder_sync = foldersync_response(&folders);
        let mut replies = vec![ok(folder_sync)];
        for _ in 0..5 {
            replies.push(ok(sync_response("1", "1", "51", false, vec![])));
        }
        let transport = MockTransport::new(replies);
        let mut options = default_options();
        options.all = true;
        let outcome = sync_folders(&store, &transport, &account, &options).unwrap();
        assert_eq!(outcome.folders.len(), 5);
        let types: Vec<u8> = outcome.folders.iter().map(|f| f.folder_type).collect();
        assert_eq!(types, vec![2, 3, 5, 4, 12]);
        assert_eq!(
            transport.sync_collection_ids(),
            vec!["1", "2", "3", "4", "5"]
        );
    }

    #[test]
    fn body_state_three_states() {
        assert_eq!(body_state(None), BODY_STATE_MISSING);
        assert_eq!(
            body_state(Some(&Body {
                body_type: 1,
                estimated_data_size: 5,
                truncated: false,
                data: Some("hi".to_string()),
            })),
            BODY_STATE_FULL
        );
        assert_eq!(
            body_state(Some(&Body {
                body_type: 1,
                estimated_data_size: 5,
                truncated: true,
                data: Some("hi".to_string()),
            })),
            BODY_STATE_PARTIAL
        );
        assert_eq!(
            body_state(Some(&Body {
                body_type: 1,
                estimated_data_size: 500,
                truncated: false,
                data: None,
            })),
            BODY_STATE_PARTIAL
        );
        assert_eq!(
            body_state(Some(&Body {
                body_type: 1,
                estimated_data_size: 0,
                truncated: false,
                data: None,
            })),
            BODY_STATE_MISSING
        );
        // 显式空 Data 不是完整正文：estimated=0 → missing，estimated>0 → partial。
        assert_eq!(
            body_state(Some(&Body {
                body_type: 1,
                estimated_data_size: 0,
                truncated: false,
                data: Some(String::new()),
            })),
            BODY_STATE_MISSING
        );
        assert_eq!(
            body_state(Some(&Body {
                body_type: 1,
                estimated_data_size: 100,
                truncated: false,
                data: Some(String::new()),
            })),
            BODY_STATE_PARTIAL
        );
    }

    #[test]
    fn mail_header_conversion_maps_attachments_and_smime_null() {
        let header = MailHeader {
            server_id: "1:abc".to_string(),
            subject: Some("S".to_string()),
            from: Some("a@example.com".to_string()),
            to: vec!["b@example.com".to_string()],
            cc: vec![],
            date_received: Some("2026-12-20T10:00:00.000Z".to_string()),
            read: true,
            importance: 2,
            message_class: Some("IPM.Note".to_string()),
            body: Some(Body {
                body_type: 1,
                estimated_data_size: 3,
                truncated: false,
                data: Some("abc".to_string()),
            }),
            attachments: vec![Attachment {
                display_name: Some("f.txt".to_string()),
                file_reference: "ref".to_string(),
                estimated_data_size: Some(7),
                is_inline: true,
                method: Some(1),
                content_id: Some("cid".to_string()),
            }],
            present: crate::eas::models::PresentFields::all(),
        };
        let message = mail_header_to_new_message(&header);
        assert_eq!(message.server_id, "1:abc");
        assert_eq!(message.body_state, BODY_STATE_FULL);
        assert_eq!(message.body_text.as_deref(), Some("abc"));
        assert!(message.has_attachments);
        assert!(message.smime.is_none());
        assert_eq!(message.attachments.len(), 1);
        assert_eq!(message.attachments[0].file_reference, "ref");
        assert_eq!(message.attachments[0].size, Some(7));
        assert!(message.attachments[0].is_inline);
        assert_eq!(message.attachments[0].content_id.as_deref(), Some("cid"));
        let _ = Attachment::default();
    }

    #[test]
    fn mail_header_conversion_marks_smime_attachment_kind() {
        let header_for = |display_name: &str, file_reference: &str| MailHeader {
            server_id: "1:smime".to_string(),
            subject: Some("S/MIME".to_string()),
            from: Some("a@example.com".to_string()),
            to: vec!["b@example.com".to_string()],
            cc: vec![],
            date_received: None,
            read: false,
            importance: 1,
            message_class: None,
            body: Some(Body {
                body_type: 1,
                estimated_data_size: 0,
                truncated: false,
                data: Some(String::new()),
            }),
            attachments: vec![Attachment {
                display_name: Some(display_name.to_string()),
                file_reference: file_reference.to_string(),
                estimated_data_size: Some(100),
                is_inline: false,
                method: None,
                content_id: None,
            }],
            present: crate::eas::models::PresentFields::all(),
        };

        let encrypted = mail_header_to_new_message(&header_for("smime.p7m", "1:smime:1"));
        assert_eq!(encrypted.smime.as_deref(), Some("encrypted"));
        assert_eq!(encrypted.body_state, BODY_STATE_MISSING);

        let signed = mail_header_to_new_message(&header_for("smime.p7s", "1:smime:2"));
        assert_eq!(signed.smime.as_deref(), Some("signed"));
        assert_eq!(signed.body_state, BODY_STATE_MISSING);

        // 无 S/MIME 附件保持旧行为（NULL）。
        let plain = mail_header_to_new_message(&header_for("report.pdf", "1:smime:3"));
        assert!(plain.smime.is_none());
    }
    fn seed_full_message(store: &Store, folder_id: i64, server_id: &str) -> i64 {
        let attachments = vec![NewAttachment {
            display_name: Some("a.txt".to_string()),
            file_reference: "ref-a".to_string(),
            size: Some(10),
            is_inline: false,
            content_id: None,
        }];
        store
            .upsert_message(
                folder_id,
                &NewMessage {
                    server_id: server_id.to_string(),
                    subject: Some("Keep subject".to_string()),
                    from_addr: Some("Alice <alice@example.com>".to_string()),
                    to_addrs: vec!["bob@example.com".to_string()],
                    cc_addrs: vec!["carol@example.com".to_string()],
                    received_at: Some("2026-12-20T10:00:00.000Z".to_string()),
                    read: false,
                    importance: 2,
                    message_class: Some("IPM.Note".to_string()),
                    body_text: Some("Keep body".to_string()),
                    body_state: BODY_STATE_FULL.to_string(),
                    has_attachments: true,
                    smime: None,
                    attachments,
                    present: crate::eas::models::PresentFields::all(),
                },
            )
            .unwrap()
    }

    fn partial_app(children: Vec<WbxmlNode>) -> WbxmlNode {
        WbxmlNode::with_children(PAGE_AS, "ApplicationData", children)
    }

    #[test]
    fn change_only_read_preserves_fields_body_and_attachments_then_read_zero() {
        let db = TempDb::new("change_read");
        let store = Store::open(&db.path).unwrap();
        let folder_id = seed_folder_key(&store, "10");
        let message_id = seed_full_message(&store, folder_id, "1:keep");

        let transport = MockTransport::new(vec![
            ok(foldersync_response(&[("1", "收件箱", 2)])),
            ok(sync_response(
                "1",
                "1",
                "11",
                false,
                vec![change_node(
                    "1:keep",
                    partial_app(vec![WbxmlNode::text(PAGE_EMAIL, "Read", "1")]),
                )],
            )),
        ]);
        let outcome =
            sync_folders(&store, &transport, &test_account(), &default_options()).unwrap();
        assert_eq!(outcome.folders[0].updates, 1);

        let stored = store.get_message(message_id).unwrap().unwrap();
        assert!(stored.read);
        assert_eq!(stored.subject.as_deref(), Some("Keep subject"));
        assert_eq!(
            stored.from_addr.as_deref(),
            Some("Alice <alice@example.com>")
        );
        assert_eq!(stored.to_addrs, vec!["bob@example.com".to_string()]);
        assert_eq!(stored.cc_addrs, vec!["carol@example.com".to_string()]);
        assert_eq!(
            stored.received_at.as_deref(),
            Some("2026-12-20T10:00:00.000Z")
        );
        assert_eq!(stored.importance, 2);
        assert_eq!(stored.message_class.as_deref(), Some("IPM.Note"));
        assert_eq!(stored.body_text.as_deref(), Some("Keep body"));
        assert_eq!(stored.body_state, BODY_STATE_FULL);
        assert_eq!(stored.attachments.len(), 1);
        assert_eq!(stored.attachments[0].file_reference, "ref-a");

        // 显式 Read=0 更新为未读，其余字段仍保持不变。
        let transport2 = MockTransport::new(vec![
            ok(foldersync_response(&[("1", "收件箱", 2)])),
            ok(sync_response(
                "1",
                "1",
                "12",
                false,
                vec![change_node(
                    "1:keep",
                    partial_app(vec![WbxmlNode::text(PAGE_EMAIL, "Read", "0")]),
                )],
            )),
        ]);
        sync_folders(&store, &transport2, &test_account(), &default_options()).unwrap();
        let stored = store.get_message(message_id).unwrap().unwrap();
        assert!(!stored.read);
        assert_eq!(stored.subject.as_deref(), Some("Keep subject"));
        assert_eq!(stored.body_text.as_deref(), Some("Keep body"));
        assert_eq!(stored.body_state, BODY_STATE_FULL);
        assert_eq!(stored.attachments.len(), 1);
    }

    #[test]
    fn change_updates_body_and_attachments_then_partial_readd_keeps_full() {
        let db = TempDb::new("change_body_att");
        let store = Store::open(&db.path).unwrap();
        let folder_id = seed_folder_key(&store, "10");
        let message_id = seed_full_message(&store, folder_id, "1:keep");
        // 让现有消息已读，后续局部更新不带 Read 时应保持。
        store
            .upsert_message(
                folder_id,
                &NewMessage {
                    server_id: "1:keep".to_string(),
                    read: true,
                    present: crate::eas::models::PresentFields {
                        read: true,
                        ..crate::eas::models::PresentFields::none()
                    },
                    ..NewMessage::default()
                },
            )
            .unwrap();

        let change_app = partial_app(vec![
            body_node(Some("Updated body"), 12, Some(false)),
            WbxmlNode::with_children(
                PAGE_ASB,
                "Attachments",
                vec![attachment_node("b.pdf", "ref-b", 20)],
            ),
        ]);
        let transport = MockTransport::new(vec![
            ok(foldersync_response(&[("1", "收件箱", 2)])),
            ok(sync_response(
                "1",
                "1",
                "11",
                false,
                vec![change_node("1:keep", change_app)],
            )),
        ]);
        sync_folders(&store, &transport, &test_account(), &default_options()).unwrap();
        let stored = store.get_message(message_id).unwrap().unwrap();
        assert!(stored.read, "absent Read must be preserved");
        assert_eq!(stored.subject.as_deref(), Some("Keep subject"));
        assert_eq!(stored.body_text.as_deref(), Some("Updated body"));
        assert_eq!(stored.body_state, BODY_STATE_FULL);
        assert_eq!(stored.attachments.len(), 1);
        assert_eq!(stored.attachments[0].file_reference, "ref-b");
        assert_eq!(stored.attachments[0].display_name.as_deref(), Some("b.pdf"));

        // re-Add 同一 ServerId，仅带 Subject 和截断 partial Body：
        // 字段按 presence 更新，但已有 full 正文与附件不得被覆盖/降级。
        let readd_app = partial_app(vec![
            WbxmlNode::text(PAGE_EMAIL, "Subject", "Readded subject"),
            body_node(Some("short"), 500, Some(true)),
        ]);
        let transport2 = MockTransport::new(vec![
            ok(foldersync_response(&[("1", "收件箱", 2)])),
            ok(sync_response(
                "1",
                "1",
                "12",
                false,
                vec![add_node("1:keep", readd_app)],
            )),
        ]);
        let outcome2 =
            sync_folders(&store, &transport2, &test_account(), &default_options()).unwrap();
        assert_eq!(outcome2.folders[0].adds, 1);
        let stored = store.get_message(message_id).unwrap().unwrap();
        assert_eq!(stored.subject.as_deref(), Some("Readded subject"));
        assert!(stored.read);
        assert_eq!(stored.body_text.as_deref(), Some("Updated body"));
        assert_eq!(stored.body_state, BODY_STATE_FULL);
        assert_eq!(stored.attachments.len(), 1);
        assert_eq!(stored.attachments[0].file_reference, "ref-b");
    }

    #[test]
    fn sync_body_state_treats_empty_data_as_not_full() {
        let db = TempDb::new("empty_data_state");
        let store = Store::open(&db.path).unwrap();
        let folder_id = seed_folder_key(&store, "5");
        let transport = MockTransport::new(vec![
            ok(foldersync_response(&[("1", "收件箱", 2)])),
            ok(sync_response(
                "1",
                "1",
                "6",
                false,
                vec![
                    add_node(
                        "1:empty-zero",
                        app_data("Empty zero", Some(body_node(Some(""), 0, None)), vec![]),
                    ),
                    add_node(
                        "1:empty-est",
                        app_data("Empty est", Some(body_node(Some(""), 100, None)), vec![]),
                    ),
                    add_node(
                        "1:truncated",
                        app_data(
                            "Truncated",
                            Some(body_node(Some("partial text"), 500, Some(true))),
                            vec![],
                        ),
                    ),
                    add_node(
                        "1:missing-zero",
                        app_data("Missing zero", Some(body_node(None, 0, None)), vec![]),
                    ),
                ],
            )),
        ]);
        sync_folders(&store, &transport, &test_account(), &default_options()).unwrap();

        let empty_zero = store
            .get_message_by_server_id(folder_id, "1:empty-zero")
            .unwrap()
            .unwrap();
        assert_eq!(empty_zero.body_state, BODY_STATE_MISSING);
        assert!(empty_zero.body_text.is_none());

        let empty_est = store
            .get_message_by_server_id(folder_id, "1:empty-est")
            .unwrap()
            .unwrap();
        assert_eq!(empty_est.body_state, BODY_STATE_PARTIAL);
        assert!(empty_est.body_text.is_none());

        let truncated = store
            .get_message_by_server_id(folder_id, "1:truncated")
            .unwrap()
            .unwrap();
        assert_eq!(truncated.body_state, BODY_STATE_PARTIAL);
        assert_eq!(truncated.body_text.as_deref(), Some("partial text"));

        let missing = store
            .get_message_by_server_id(folder_id, "1:missing-zero")
            .unwrap()
            .unwrap();
        assert_eq!(missing.body_state, BODY_STATE_MISSING);
        assert!(missing.body_text.is_none());
    }

    #[test]
    fn mid_pagination_invalid_key_rebootstraps_and_resets_handshake() {
        let db = TempDb::new("rebootstrap_mid_pages");
        let store = Store::open(&db.path).unwrap();
        let folder_id = seed_folder_key(&store, "10");
        store.clear_sync_key(folder_id).unwrap();

        let transport = MockTransport::new(vec![
            ok(foldersync_response(&[("1", "收件箱", 2)])),
            // 初始 SyncKey=0 纯握手。
            ok(sync_response("1", "1", "20", false, vec![])),
            // 第一页数据后仍有 MoreAvailable。
            ok(sync_response(
                "1",
                "1",
                "21",
                true,
                vec![add_node("1:a", app_data("A", None, vec![]))],
            )),
            // 翻页中途 key 失效。
            ok(sync_response("1", "4", "0", false, vec![])),
            // 重新 bootstrap：从 SyncKey=0 再握手一次（必须重新触发）。
            ok(sync_response("1", "1", "30", false, vec![])),
            // 用新 key 拉取后续数据页。
            ok(sync_response(
                "1",
                "1",
                "31",
                false,
                vec![add_node("1:b", app_data("B", None, vec![]))],
            )),
        ]);
        let outcome = sync_folders(&store, &transport, &test_account(), &default_options())
            .expect("mid-pagination key invalidation should recover");
        assert!(outcome.folders[0].rebootstrapped);
        assert_eq!(outcome.folders[0].adds, 2);
        assert_eq!(outcome.folders[0].pages, 2);
        assert_eq!(outcome.folders[0].final_sync_key.as_deref(), Some("31"));
        assert_eq!(
            transport.sync_keys(),
            vec![
                "0".to_string(),
                "20".to_string(),
                "21".to_string(),
                "0".to_string(),
                "30".to_string()
            ]
        );
        assert_eq!(
            store.get_sync_key(folder_id).unwrap().as_deref(),
            Some("31")
        );
        let messages = store.list_messages(folder_id, false, None, None).unwrap();
        assert_eq!(messages.len(), 2);
        assert!(messages.iter().any(|m| m.server_id == "1:a"));
        assert!(messages.iter().any(|m| m.server_id == "1:b"));
    }

    #[test]
    fn incremental_delete_existing_missing_and_repeated_is_idempotent() {
        let db = TempDb::new("incremental_delete");
        let store = Store::open(&db.path).unwrap();
        let folder_id = seed_folder_key(&store, "10");
        let keep_id = seed_full_message(&store, folder_id, "1:keep");
        let gone_id = seed_full_message(&store, folder_id, "1:gone");

        let transport = MockTransport::new(vec![
            ok(foldersync_response(&[("1", "收件箱", 2)])),
            ok(sync_response(
                "1",
                "1",
                "11",
                false,
                vec![
                    change_node(
                        "1:keep",
                        partial_app(vec![WbxmlNode::text(PAGE_EMAIL, "Read", "1")]),
                    ),
                    delete_node("1:gone"),
                    // 本地不存在 / 已移动导致重复 Delete：不得报错。
                    delete_node("1:not-in-this-folder"),
                ],
            )),
        ]);
        let outcome =
            sync_folders(&store, &transport, &test_account(), &default_options()).unwrap();
        assert_eq!(outcome.folders[0].updates, 1);
        assert_eq!(outcome.folders[0].deletes, 2);

        let keep = store.get_message(keep_id).unwrap().unwrap();
        assert!(keep.read);
        assert_eq!(keep.subject.as_deref(), Some("Keep subject"));
        assert_eq!(keep.body_text.as_deref(), Some("Keep body"));
        assert_eq!(keep.attachments.len(), 1);
        assert!(store.get_message(gone_id).unwrap().is_none());

        // 下一轮再次返回同一 Delete（例如上次响应已应用但客户端重放）仍幂等。
        let transport2 = MockTransport::new(vec![
            ok(foldersync_response(&[("1", "收件箱", 2)])),
            ok(sync_response(
                "1",
                "1",
                "12",
                false,
                vec![delete_node("1:gone")],
            )),
        ]);
        let outcome2 =
            sync_folders(&store, &transport2, &test_account(), &default_options()).unwrap();
        assert_eq!(outcome2.folders[0].deletes, 1);
        assert_eq!(outcome2.folders[0].final_sync_key.as_deref(), Some("12"));
        assert!(store.get_message(gone_id).unwrap().is_none());
        assert!(store.get_message(keep_id).unwrap().is_some());
    }

    #[test]
    fn all_sync_applies_incremental_adds_to_each_mail_folder() {
        let db = TempDb::new("sync_all_data");
        let store = Store::open(&db.path).unwrap();
        let transport = MockTransport::new(vec![
            ok(foldersync_response(&[
                ("1", "收件箱", 2),
                ("5", "垃圾邮件", 12),
                ("Contact:DEFAULT", "CONTACTS", 9),
            ])),
            ok(sync_response(
                "1",
                "1",
                "11",
                false,
                vec![add_node("1:new", app_data("Inbox new", None, vec![]))],
            )),
            ok(sync_response(
                "5",
                "1",
                "21",
                false,
                vec![add_node("5:junk", app_data("Junk new", None, vec![]))],
            )),
        ]);
        let mut options = default_options();
        options.all = true;
        let outcome = sync_folders(&store, &transport, &test_account(), &options).unwrap();
        assert_eq!(outcome.folders.len(), 2);
        assert_eq!(outcome.folders[0].server_id, "1");
        assert_eq!(outcome.folders[0].adds, 1);
        assert_eq!(outcome.folders[1].server_id, "5");
        assert_eq!(outcome.folders[1].adds, 1);
        assert_eq!(transport.sync_collection_ids(), vec!["1", "5"]);

        let account_id = store
            .account_by_email("alice@example.com")
            .unwrap()
            .unwrap()
            .id;
        let inbox = store.folder_by_server_id(account_id, "1").unwrap().unwrap();
        let junk = store.folder_by_server_id(account_id, "5").unwrap().unwrap();
        assert!(store
            .get_message_by_server_id(inbox.id, "1:new")
            .unwrap()
            .is_some());
        assert!(store
            .get_message_by_server_id(junk.id, "5:junk")
            .unwrap()
            .is_some());
        assert!(store
            .get_message_by_server_id(inbox.id, "5:junk")
            .unwrap()
            .is_none());
    }

    #[test]
    fn progress_reports_folder_and_extra_pages_and_elapsed_ms_is_serialized() {
        let db = TempDb::new("progress");
        let store = Store::open(&db.path).unwrap();
        seed_folder_key(&store, "10");
        let transport = MockTransport::new(vec![
            ok(foldersync_response(&[("1", "收件箱", 2)])),
            ok(sync_response(
                "1",
                "1",
                "11",
                true,
                vec![add_node("1:a", app_data("A", None, vec![]))],
            )),
            ok(sync_response(
                "1",
                "1",
                "12",
                false,
                vec![add_node("1:b", app_data("B", None, vec![]))],
            )),
        ]);
        let mut events = Vec::new();
        let outcome = sync_folders_with_progress(
            &store,
            &transport,
            &test_account(),
            &default_options(),
            &mut |message| events.push(message.to_string()),
        )
        .expect("sync with progress");
        assert_eq!(
            events,
            vec![
                "syncing 收件箱 (1)...".to_string(),
                "syncing 收件箱 (1) page 2...".to_string(),
            ]
        );
        assert_eq!(outcome.folders[0].adds, 2);
        assert_eq!(outcome.folders[0].pages, 2);
        let value = serde_json::to_value(&outcome).unwrap();
        assert!(value["elapsed_ms"].is_u64());
        assert!(value["elapsed_ms"].is_number());
    }
    #[test]
    fn drafts_folder_sync_always_uses_filter_type_zero() {
        let db = TempDb::new("drafts_filter");
        let store = Store::open(&db.path).unwrap();
        let account = test_account();
        let account_id = store
            .upsert_account(
                &account.email,
                &account.server,
                &account.device_id,
                &account.device_type,
            )
            .unwrap();
        let folders = store
            .upsert_folders(
                account_id,
                &[
                    crate::eas::models::Folder {
                        server_id: "1".to_string(),
                        parent_id: "0".to_string(),
                        display_name: "收件箱".to_string(),
                        folder_type: 2,
                    },
                    crate::eas::models::Folder {
                        server_id: "2".to_string(),
                        parent_id: "0".to_string(),
                        display_name: "草稿箱".to_string(),
                        folder_type: 3,
                    },
                ],
            )
            .unwrap();
        let inbox = &folders[0];
        let drafts = &folders[1];
        store.save_sync_key(inbox.id, "10").unwrap();
        store.save_sync_key(drafts.id, "20").unwrap();

        // 即使配置 filter_type=6，草稿箱请求也必须使用 FilterType=0；收件箱保持配置值。
        let transport = MockTransport::new(vec![ok(Vec::new()), ok(Vec::new())]);
        let options = default_options();
        let mut progress = |_message: &str| {};
        sync_one_folder(&store, &transport, drafts, &options, &mut progress).expect("sync drafts");
        sync_one_folder(&store, &transport, inbox, &options, &mut progress).expect("sync inbox");
        let requests = transport.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(request_filter_type(&requests[0].1), "0");
        assert_eq!(request_filter_type(&requests[1].1), "6");
    }
}
