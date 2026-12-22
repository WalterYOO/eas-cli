//! 读信（DESIGN.md §4.4 / §6）：解析 `<id>`，正文不全时 ItemOperations Fetch 全文并落库。
//!
//! `<id>` 解析顺序：
//! 1. 纯数字先按本地 message id 查找（若存在）；
//! 2. 否则按 ServerId 唯一前缀匹配（全局）；不唯一给出候选列表报错，找不到给出可读错误。
//!
//! Fetch 失败时不丢本地已有正文：保留原 `body_text` / `body_state`，在结果里返回可读 warning。

use crate::eas::item_ops;
use crate::eas::transport::CommandTransport;
use crate::error::{Error, Result};
use crate::store::{MessageLookup, Store, StoredMessage, BODY_STATE_FULL, BODY_STATE_PARTIAL};

/// 读信结果。
#[derive(Debug, Clone)]
#[cfg(test)]
pub struct ReadOutcome {
    pub message: StoredMessage,
    /// 本次是否成功发起了 ItemOperations Fetch。
    pub fetched: bool,
    /// Fetch 返回的正文是否被截断（`Body/Truncated=1`）。
    pub truncated: bool,
    /// Fetch 失败或正文不完整时的可读警告（本地内容仍保留在 `message` 中）。
    pub fetch_warning: Option<String>,
}

/// Fetch 结果（不包含消息本身，便于 CLI 按需延迟解析凭据/创建 transport）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchOutcome {
    pub fetched: bool,
    pub truncated: bool,
    pub warning: Option<String>,
}

/// 是否需要 Fetch 全文：`--fetch` 强制，或 `body_state != full`。
pub fn needs_fetch(message: &StoredMessage, force_fetch: bool) -> bool {
    force_fetch || message.body_state != BODY_STATE_FULL
}

/// 解析 `<id>`（本地数字 id 优先，其次 ServerId 唯一前缀）。
pub fn resolve_message(store: &Store, query: &str) -> Result<StoredMessage> {
    let query = query.trim();
    if query.is_empty() {
        return Err(Error::Config("message id must not be empty".to_string()));
    }

    match store.get_message_by_ref(query)? {
        MessageLookup::Found(message) => Ok(*message),
        MessageLookup::NotFound => Err(Error::Config(format!(
            "message not found: {query}; run `eas-cli sync` to download messages and `eas-cli list` to see local ids"
        ))),
        MessageLookup::Ambiguous(matches) => {
            let count = matches.len();
            let mut candidates = Vec::new();
            for message in matches.iter().take(8) {
                let folder_name = store
                    .folder_by_id(message.folder_id)?
                    .map(|folder| folder.name)
                    .unwrap_or_else(|| format!("folder {}", message.folder_id));
                candidates.push(format!(
                    "id={} server_id={} folder={}",
                    message.id, message.server_id, folder_name
                ));
            }
            let suffix = if count > 8 { ", ..." } else { "" };
            Err(Error::Config(format!(
                "ambiguous message id prefix \"{query}\": matches {count} messages: {}{suffix}; \
                 use a longer ServerId prefix or the local id",
                candidates.join("; ")
            )))
        }
    }
}

/// CLI 命令解析得到的邮件 target（消息 + 所在文件夹内顺序序号）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedTarget {
    pub message: StoredMessage,
    /// 顺序序号（1 = 文件夹内最新）；`--id` 模式按消息所在文件夹计算。
    pub seq: Option<u32>,
}

/// 解析默认的顺序序号 target：1-based 正整数，0/负数/越界/非数字均报错。
///
/// 非数字错误会提示加 `--id` 才能按本地 id / ServerId 前缀解析。
pub fn parse_seq_target(raw: &str) -> Result<u32> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(Error::InvalidInput(
            "message target must not be empty; expected a sequence number \
             (1 = newest in folder), or pass --id to resolve by local message id / ServerId prefix"
                .to_string(),
        ));
    }
    if let Some(digits) = trimmed.strip_prefix('-') {
        if !digits.is_empty() && digits.chars().all(|ch| ch.is_ascii_digit()) {
            return Err(Error::InvalidInput(format!(
                "invalid sequence number \"{raw}\": must be a positive integer (1 = newest in folder)"
            )));
        }
    }
    if !trimmed.chars().all(|ch| ch.is_ascii_digit()) {
        return Err(Error::InvalidInput(format!(
            "invalid message target \"{raw}\": expected a sequence number \
             (1 = newest in folder), or pass --id to resolve by local message id / ServerId prefix"
        )));
    }
    let value: u64 = trimmed.parse().map_err(|_| {
        Error::InvalidInput(format!("invalid sequence number \"{raw}\": out of range"))
    })?;
    if value == 0 {
        return Err(Error::InvalidInput(
            "invalid sequence number 0: sequence numbers start at 1 (1 = newest in folder)"
                .to_string(),
        ));
    }
    u32::try_from(value).map_err(|_| {
        Error::InvalidInput(format!("invalid sequence number \"{raw}\": out of range"))
    })
}

/// 按 CLI 约定解析邮件 target：默认按文件夹内顺序序号（`folder_ref` 省略为收件箱）；
/// `by_id = true` 时走原有本地 message id / ServerId 唯一前缀全局解析（忽略 `folder_ref`）。
pub fn resolve_cli_target(
    store: &Store,
    account_id: i64,
    folder_ref: Option<&str>,
    target: &str,
    by_id: bool,
) -> Result<ResolvedTarget> {
    if by_id {
        let message = resolve_message(store, target)?;
        let seq = store.message_seq(message.folder_id, message.id)?;
        return Ok(ResolvedTarget { message, seq });
    }
    let seq = parse_seq_target(target)?;
    let folder = crate::service::sync::resolve_folder(store, account_id, folder_ref)?;
    let message = match store.message_by_seq(folder.id, seq)? {
        Some(message) => message,
        None => {
            let count = store.message_count(folder.id)?;
            return Err(Error::Config(format!(
                "message sequence {seq} not found in folder \"{}\" (server_id {}): out of range (folder has {count} message(s))",
                folder.name, folder.server_id
            )));
        }
    };
    Ok(ResolvedTarget {
        message,
        seq: Some(seq),
    })
}

/// 解析 `--latest`：当前文件夹最新一封（seq 1）；`oldest = true`（`--latest --reverse`）
/// 取最旧一封（当前文件夹中最大的 seq）。
pub fn resolve_latest_target(
    store: &Store,
    account_id: i64,
    folder_ref: Option<&str>,
    oldest: bool,
) -> Result<ResolvedTarget> {
    let folder = crate::service::sync::resolve_folder(store, account_id, folder_ref)?;
    let count = store.message_count(folder.id)?;
    if count == 0 {
        return Err(Error::Config(format!(
            "folder \"{}\" (server_id {}) has no messages",
            folder.name, folder.server_id
        )));
    }
    let seq = if oldest { count } else { 1 };
    let message = store.message_by_seq(folder.id, seq)?.ok_or_else(|| {
        Error::Db(format!(
            "message at sequence {seq} disappeared from folder {}",
            folder.id
        ))
    })?;
    Ok(ResolvedTarget {
        message,
        seq: Some(seq),
    })
}

/// 若需要则通过 ItemOperations Fetch 取全文，更新 DB 与内存里的消息。
///
/// 网络/协议错误不会直接返回 `Err`，而是返回带 `warning` 的 [`FetchOutcome`]，
/// 保留本地已有正文；数据库错误才返回 `Err`。
///
/// 只有非空 `Data` 且未截断才更新为 `body_state='full'`：
/// - `Truncated=1`：不标记 full（必要时保存截断文本为 partial），返回 warning 与 `truncated=true`；
/// - `Data` 缺失/为空（例如已知 S/MIME 加密邮件）：保持原 `body_state`/正文，返回 warning/hint；
/// - 已知 S/MIME 加密邮件的自动 Fetch 不请求服务器，保留 `smime_hint`。
pub fn ensure_full_body(
    store: &Store,
    transport: &dyn CommandTransport,
    message: &mut StoredMessage,
    force_fetch: bool,
) -> Result<FetchOutcome> {
    if !needs_fetch(message, force_fetch) {
        return Ok(FetchOutcome {
            fetched: false,
            truncated: false,
            warning: None,
        });
    }

    let encrypted = is_smime_encrypted(message);
    if encrypted && !force_fetch {
        return Ok(FetchOutcome {
            fetched: false,
            truncated: false,
            warning: Some(format!(
                "message {} is S/MIME encrypted; skipping body fetch and keeping existing body state",
                message.server_id
            )),
        });
    }

    let folder = store.folder_by_id(message.folder_id)?.ok_or_else(|| {
        Error::Db(format!(
            "message {} references missing folder {}",
            message.id, message.folder_id
        ))
    })?;
    let request =
        item_ops::build_fetch_body_request_default(&folder.server_id, &message.server_id)?;

    let result = transport
        .post("ItemOperations", &request, true)
        .and_then(|bytes| item_ops::parse_fetch_body_response(&bytes));

    match result {
        Ok(fetched_body) => {
            let truncated = fetched_body.truncated;
            let data = fetched_body.data;
            if encrypted {
                return Ok(FetchOutcome {
                    fetched: true,
                    truncated,
                    warning: Some(format!(
                        "fetched body for message {} is S/MIME encrypted; keeping existing body state",
                        message.server_id
                    )),
                });
            }
            if truncated {
                if let Some(text) = data.as_deref().filter(|text| !text.is_empty()) {
                    if message.body_state != BODY_STATE_FULL {
                        store.update_message_body_with_state(
                            message.id,
                            text,
                            BODY_STATE_PARTIAL,
                        )?;
                        message.body_text = Some(text.to_string());
                        message.body_state = BODY_STATE_PARTIAL.to_string();
                    }
                }
                return Ok(FetchOutcome {
                    fetched: true,
                    truncated: true,
                    warning: Some(format!(
                        "fetched body for message {} is truncated (estimated {} bytes, got {} bytes); keeping partial content",
                        message.server_id,
                        fetched_body.estimated_data_size,
                        data.as_deref().map(str::len).unwrap_or(0)
                    )),
                });
            }
            match data {
                Some(text) if !text.is_empty() => {
                    store.update_message_body(message.id, &text)?;
                    message.body_text = Some(text);
                    message.body_state = BODY_STATE_FULL.to_string();
                    Ok(FetchOutcome {
                        fetched: true,
                        truncated: false,
                        warning: None,
                    })
                }
                data => {
                    let reason = if data.is_some() {
                        "empty Data"
                    } else {
                        "missing Data"
                    };
                    let warning = match smime_hint(message) {
                        Some(hint) => format!(
                            "fetched body for message {} has {reason} ({hint}); keeping existing body state",
                            message.server_id
                        ),
                        None => format!(
                            "fetched body for message {} has {reason}; keeping existing body state",
                            message.server_id
                        ),
                    };
                    Ok(FetchOutcome {
                        fetched: true,
                        truncated: false,
                        warning: Some(warning),
                    })
                }
            }
        }
        Err(err) => Ok(FetchOutcome {
            fetched: false,
            truncated: false,
            warning: Some(format!(
                "failed to fetch full body for message {}: {err}; keeping locally cached content",
                message.server_id
            )),
        }),
    }
}

/// 便捷组合：解析 `<id>` + Fetch（带 mock transport 的 service 测试与调用方使用）。
#[cfg(test)]
pub fn read_message(
    store: &Store,
    transport: &dyn CommandTransport,
    query: &str,
    force_fetch: bool,
) -> Result<ReadOutcome> {
    let mut message = resolve_message(store, query)?;
    let fetch = ensure_full_body(store, transport, &mut message, force_fetch)?;
    Ok(ReadOutcome {
        message,
        fetched: fetch.fetched,
        truncated: fetch.truncated,
        fetch_warning: fetch.warning,
    })
}

/// 按 `smime` 字段与附件名（basename 精确匹配 `.p7m` / `.p7s`）判断 S/MIME 类型。
fn smime_kind_from_message(message: &StoredMessage) -> Option<crate::smime::SmimeKind> {
    let names = message.attachments.iter().flat_map(|attachment| {
        [
            attachment.display_name.as_deref(),
            Some(attachment.file_reference.as_str()),
        ]
        .into_iter()
        .flatten()
    });
    crate::smime::detect_kind_from_names(message.smime.as_deref(), names)
}

/// 判断是否已知为 S/MIME 加密邮件（字段或 `smime.p7m` 附件）。
pub fn is_smime_encrypted(message: &StoredMessage) -> bool {
    smime_kind_from_message(message) == Some(crate::smime::SmimeKind::Encrypted)
}

/// S/MIME 提示。
///
/// 依据 `message.smime`（旧数据库未记录时为 NULL）或附件名 `smime.p7m` / `smime.p7s` 判断；
/// 只描述已知类型，不承诺具体阶段或处理结果。
pub fn smime_hint(message: &StoredMessage) -> Option<&'static str> {
    match smime_kind_from_message(message) {
        Some(crate::smime::SmimeKind::Encrypted) => Some("S/MIME encrypted message"),
        Some(crate::smime::SmimeKind::Signed) => Some("S/MIME signed message"),
        None => match message.smime.as_deref() {
            Some(_) => Some("S/MIME message"),
            None => None,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eas::models::Folder;
    use crate::eas::transport::CommandTransport;
    use crate::store::{NewMessage, BODY_STATE_MISSING, BODY_STATE_PARTIAL};
    use crate::wbxml::{self, encode, tokens, WbxmlNode};
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    const PAGE_IO: u8 = tokens::PAGE_ITEM_OPERATIONS;
    const PAGE_AS: u8 = tokens::PAGE_AIRSYNC;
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

    fn fetch_response(status: &str, body: Option<&str>) -> Vec<u8> {
        let mut props = vec![WbxmlNode::text(tokens::PAGE_EMAIL, "Subject", "Test")];
        if let Some(body) = body {
            props.push(WbxmlNode::with_children(
                PAGE_ASB,
                "Body",
                vec![
                    WbxmlNode::text(PAGE_ASB, "Type", "1"),
                    WbxmlNode::text(PAGE_ASB, "Data", body),
                ],
            ));
        }
        let fetch = WbxmlNode::with_children(
            PAGE_IO,
            "Fetch",
            vec![
                WbxmlNode::text(PAGE_IO, "Status", status),
                WbxmlNode::text(PAGE_AS, "CollectionId", "1"),
                WbxmlNode::text(PAGE_AS, "ServerId", "1:abc"),
                WbxmlNode::with_children(PAGE_IO, "Properties", props),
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
        encode(&root).expect("encode fetch response")
    }

    fn fetch_response_body_node(status: &str, body: Option<WbxmlNode>) -> Vec<u8> {
        let mut props = vec![WbxmlNode::text(tokens::PAGE_EMAIL, "Subject", "Test")];
        if let Some(body) = body {
            props.push(body);
        }
        let fetch = WbxmlNode::with_children(
            PAGE_IO,
            "Fetch",
            vec![
                WbxmlNode::text(PAGE_IO, "Status", status),
                WbxmlNode::text(PAGE_AS, "CollectionId", "1"),
                WbxmlNode::text(PAGE_AS, "ServerId", "1:abc"),
                WbxmlNode::with_children(PAGE_IO, "Properties", props),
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
        encode(&root).expect("encode fetch response")
    }

    fn body_node(children: Vec<WbxmlNode>) -> WbxmlNode {
        WbxmlNode::with_children(PAGE_ASB, "Body", children)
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
                "eas-cli-service-read-test-{}-{}-{}",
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

    fn setup(name: &str) -> (TempDb, Store, i64) {
        let db = TempDb::new(name);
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
                    server_id: "1".to_string(),
                    parent_id: "0".to_string(),
                    display_name: "收件箱".to_string(),
                    folder_type: 2,
                }],
            )
            .unwrap();
        (db, store, folders[0].id)
    }

    fn insert_message(
        store: &Store,
        folder_id: i64,
        server_id: &str,
        body_state: &str,
        body_text: Option<&str>,
    ) -> i64 {
        store
            .upsert_message(
                folder_id,
                &NewMessage {
                    server_id: server_id.to_string(),
                    subject: Some(format!("Subject {server_id}")),
                    from_addr: Some("Alice <alice@example.com>".to_string()),
                    to_addrs: vec!["bob@example.com".to_string()],
                    cc_addrs: vec![],
                    received_at: Some("2026-12-20T10:00:00.000Z".to_string()),
                    read: false,
                    importance: 1,
                    message_class: Some("IPM.Note".to_string()),
                    body_text: body_text.map(str::to_string),
                    body_state: body_state.to_string(),
                    has_attachments: false,
                    smime: None,
                    attachments: vec![],
                    present: crate::eas::models::PresentFields::all(),
                },
            )
            .unwrap()
    }

    #[test]
    fn partial_body_triggers_fetch_and_full_does_not_refetch() {
        let (_db, store, folder_id) = setup("fetch_partial");
        let id = insert_message(&store, folder_id, "1:abc", BODY_STATE_PARTIAL, Some("part"));
        let transport =
            MockTransport::new(vec![MockReply::Ok(fetch_response("1", Some("full body")))]);

        let outcome = read_message(&store, &transport, &id.to_string(), false).expect("read");
        assert!(outcome.fetched);
        assert!(outcome.fetch_warning.is_none());
        assert_eq!(outcome.message.body_text.as_deref(), Some("full body"));
        assert_eq!(outcome.message.body_state, BODY_STATE_FULL);

        let stored = store.get_message(id).unwrap().unwrap();
        assert_eq!(stored.body_text.as_deref(), Some("full body"));
        assert_eq!(stored.body_state, BODY_STATE_FULL);

        let requests = transport.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].0, "ItemOperations");
        assert!(requests[0].2, "fetch must be idempotent");
        let nodes = wbxml::decode(&requests[0].1).expect("decode fetch request");
        let root = &nodes[0];
        let fetch = root.child_named(PAGE_IO, "Fetch").expect("Fetch element");
        assert_eq!(
            fetch
                .child_named(PAGE_IO, "Store")
                .and_then(WbxmlNode::text_value),
            Some("Mailbox")
        );
        assert_eq!(
            fetch
                .child_named(PAGE_AS, "CollectionId")
                .and_then(WbxmlNode::text_value),
            Some("1")
        );
        assert_eq!(
            fetch
                .child_named(PAGE_AS, "ServerId")
                .and_then(WbxmlNode::text_value),
            Some("1:abc")
        );
        assert_eq!(
            fetch
                .find(PAGE_ASB, "TruncationSize")
                .and_then(WbxmlNode::text_value),
            Some("50000")
        );

        // 已 full：不再 Fetch。
        let outcome2 = read_message(&store, &transport, "1:abc", false).expect("read full");
        assert!(!outcome2.fetched);
        assert!(outcome2.fetch_warning.is_none());
        assert_eq!(outcome2.message.body_text.as_deref(), Some("full body"));
        assert_eq!(transport.requests().len(), 1);
    }

    #[test]
    fn missing_body_fetches_and_force_fetch_refetches() {
        let (_db, store, folder_id) = setup("fetch_missing");
        let id = insert_message(&store, folder_id, "1:xyz", BODY_STATE_MISSING, None);
        let transport = MockTransport::new(vec![
            MockReply::Ok(fetch_response("1", Some("first"))),
            MockReply::Ok(fetch_response("1", Some("second"))),
        ]);

        let outcome = read_message(&store, &transport, &id.to_string(), false).unwrap();
        assert!(outcome.fetched);
        assert_eq!(outcome.message.body_text.as_deref(), Some("first"));

        // 已 full，但 --fetch 强制重新取。
        let outcome = read_message(&store, &transport, &id.to_string(), true).unwrap();
        assert!(outcome.fetched);
        assert_eq!(outcome.message.body_text.as_deref(), Some("second"));
        assert_eq!(transport.requests().len(), 2);
        assert_eq!(
            store.get_message(id).unwrap().unwrap().body_text.as_deref(),
            Some("second")
        );
    }

    #[test]
    fn fetch_failure_keeps_local_body_and_returns_warning() {
        let (_db, store, folder_id) = setup("fetch_fail");
        let id = insert_message(
            &store,
            folder_id,
            "1:abc",
            BODY_STATE_PARTIAL,
            Some("local part"),
        );

        // 协议错误（Fetch Status=9）。
        let transport = MockTransport::new(vec![MockReply::Ok(fetch_response("9", Some("x")))]);
        let outcome = read_message(&store, &transport, &id.to_string(), false).unwrap();
        assert!(!outcome.fetched);
        let warning = outcome.fetch_warning.expect("warning");
        assert!(warning.contains("failed to fetch"));
        assert!(warning.contains('9'));
        assert_eq!(outcome.message.body_text.as_deref(), Some("local part"));
        assert_eq!(outcome.message.body_state, BODY_STATE_PARTIAL);
        let stored = store.get_message(id).unwrap().unwrap();
        assert_eq!(stored.body_text.as_deref(), Some("local part"));
        assert_eq!(stored.body_state, BODY_STATE_PARTIAL);

        // 网络错误。
        let transport = MockTransport::new(vec![MockReply::Err("connection refused".to_string())]);
        let outcome = read_message(&store, &transport, "1:abc", false).unwrap();
        assert!(!outcome.fetched);
        let warning = outcome.fetch_warning.expect("warning");
        assert!(warning.contains("connection refused"));
        assert_eq!(outcome.message.body_text.as_deref(), Some("local part"));
    }

    #[test]
    fn resolve_prefers_local_id_then_server_id_prefix() {
        let (_db, store, folder_id) = setup("resolve");
        let first_id = insert_message(&store, folder_id, "zzz-server", BODY_STATE_FULL, Some("a"));
        let second_id = insert_message(&store, folder_id, "1:abc", BODY_STATE_FULL, Some("b"));
        let third_id = insert_message(&store, folder_id, "1:abd", BODY_STATE_FULL, Some("c"));
        let fourth_id = insert_message(&store, folder_id, "999xyz", BODY_STATE_FULL, Some("d"));
        assert_eq!(first_id, 1);
        assert_eq!(second_id, 2);

        // 纯数字优先按本地 id（即便有 ServerId 以 "1" 开头）。
        let by_local = resolve_message(&store, "1").unwrap();
        assert_eq!(by_local.server_id, "zzz-server");

        // ServerId 唯一前缀。
        let by_prefix = resolve_message(&store, "999").unwrap();
        assert_eq!(by_prefix.server_id, "999xyz");
        assert_eq!(by_prefix.id, fourth_id);

        // 唯一前缀（含冒号）。
        let by_prefix = resolve_message(&store, "1:ab").unwrap_err();
        // "1:abc" 与 "1:abd" 两个匹配 → ambiguous。
        assert!(matches!(by_prefix, Error::Config(_)));
        assert!(by_prefix.to_string().contains("ambiguous"));
        assert!(by_prefix.to_string().contains("1:abc"));
        assert!(by_prefix.to_string().contains("1:abd"));

        assert_eq!(resolve_message(&store, "1:abc").unwrap().id, second_id);
        assert_eq!(resolve_message(&store, "1:abd").unwrap().id, third_id);

        let missing = resolve_message(&store, "does-not-exist").unwrap_err();
        assert!(matches!(missing, Error::Config(_)));
        assert!(missing.to_string().contains("not found"));
        let empty = resolve_message(&store, "   ").unwrap_err();
        assert!(matches!(empty, Error::Config(_)));
    }

    #[test]
    fn parse_seq_target_validates_positive_one_based_values() {
        assert_eq!(parse_seq_target("1").unwrap(), 1);
        assert_eq!(parse_seq_target(" 12 ").unwrap(), 12);
        assert_eq!(parse_seq_target("4294967295").unwrap(), u32::MAX);

        for invalid in ["0", "-1", "-99", "abc", "", "   ", "1.5", "4294967296"] {
            let err = parse_seq_target(invalid).unwrap_err();
            assert!(matches!(err, Error::InvalidInput(_)), "{invalid}: {err}");
        }
        let hint = parse_seq_target("abc").unwrap_err().to_string();
        assert!(hint.contains("--id"), "{hint}");
        assert!(
            parse_seq_target("0")
                .unwrap_err()
                .to_string()
                .contains("start at 1"),
            "{}",
            parse_seq_target("0").unwrap_err()
        );
        assert!(parse_seq_target("-1")
            .unwrap_err()
            .to_string()
            .contains("positive integer"));
        assert!(parse_seq_target("4294967296")
            .unwrap_err()
            .to_string()
            .contains("out of range"));
    }

    #[test]
    fn resolve_cli_target_uses_folder_seq_latest_and_id_compatibility() {
        let (_db, store, inbox_id) = setup("cli_target");
        let account_id = store
            .account_by_email("alice@example.com")
            .unwrap()
            .unwrap()
            .id;
        let folders = store
            .upsert_folders(
                account_id,
                &[
                    Folder {
                        server_id: "5".to_string(),
                        parent_id: "0".to_string(),
                        display_name: "垃圾邮件".to_string(),
                        folder_type: 12,
                    },
                    Folder {
                        server_id: "6".to_string(),
                        parent_id: "0".to_string(),
                        display_name: "空文件夹".to_string(),
                        folder_type: 3,
                    },
                ],
            )
            .unwrap();
        let junk_id = folders
            .iter()
            .find(|folder| folder.server_id == "5")
            .unwrap()
            .id;
        let empty_id = folders
            .iter()
            .find(|folder| folder.server_id == "6")
            .unwrap()
            .id;
        let insert = |folder_id: i64, server_id: &str, received_at: &str, subject: &str| {
            store
                .upsert_message(
                    folder_id,
                    &NewMessage {
                        server_id: server_id.to_string(),
                        subject: Some(subject.to_string()),
                        from_addr: Some("Alice <alice@example.com>".to_string()),
                        received_at: Some(received_at.to_string()),
                        body_text: Some("full body".to_string()),
                        body_state: BODY_STATE_FULL.to_string(),
                        present: crate::eas::models::PresentFields::all(),
                        ..NewMessage::default()
                    },
                )
                .unwrap()
        };
        let id_new = insert(inbox_id, "1:new", "2026-12-21T00:00:00Z", "Newest");
        let _id_tie_a = insert(inbox_id, "1:tieA", "2026-12-20T10:00:00Z", "Tie A");
        let id_tie_b = insert(inbox_id, "1:tieB", "2026-12-20T10:00:00Z", "Tie B");
        let id_old = insert(inbox_id, "1:old", "2026-12-18T00:00:00Z", "Old");
        let _id_junk = insert(junk_id, "5:junk", "2027-01-01T00:00:00Z", "Junk newest");

        // 默认收件箱 + 由新到旧序号。
        let first = resolve_cli_target(&store, account_id, None, "1", false).unwrap();
        assert_eq!(first.message.id, id_new);
        assert_eq!(first.message.server_id, "1:new");
        assert_eq!(first.seq, Some(1));
        let second = resolve_cli_target(&store, account_id, None, "2", false).unwrap();
        assert_eq!(second.message.id, id_tie_b);
        assert_eq!(second.seq, Some(2));

        // -f 指定文件夹决定序号作用域。
        let junk_first =
            resolve_cli_target(&store, account_id, Some("垃圾邮件"), "1", false).unwrap();
        assert_eq!(junk_first.message.server_id, "5:junk");
        assert_eq!(junk_first.seq, Some(1));
        let junk_by_id =
            resolve_cli_target(&store, account_id, Some("垃圾邮件"), "5", false).unwrap_err();
        assert!(
            junk_by_id.to_string().contains("sequence 5"),
            "{junk_by_id}"
        );

        // 非法/越界 target。
        let non_numeric = resolve_cli_target(&store, account_id, None, "abc", false).unwrap_err();
        assert!(matches!(non_numeric, Error::InvalidInput(_)));
        assert!(non_numeric.to_string().contains("--id"));
        let out_of_range = resolve_cli_target(&store, account_id, None, "9", false).unwrap_err();
        assert!(matches!(out_of_range, Error::Config(_)));
        assert!(out_of_range.to_string().contains("message sequence 9"));
        assert!(out_of_range.to_string().contains("收件箱"));

        // --id 兼容旧语义：本地 id 优先、ServerId 唯一前缀、歧义报错；忽略 -f。
        let by_local = resolve_cli_target(
            &store,
            account_id,
            Some("垃圾邮件"),
            &id_old.to_string(),
            true,
        )
        .unwrap();
        assert_eq!(by_local.message.id, id_old);
        assert_eq!(by_local.seq, Some(4));
        let by_prefix =
            resolve_cli_target(&store, account_id, Some("垃圾邮件"), "1:ne", true).unwrap();
        assert_eq!(by_prefix.message.id, id_new);
        assert_eq!(by_prefix.seq, Some(1));
        let ambiguous = resolve_cli_target(&store, account_id, None, "1:tie", true).unwrap_err();
        assert!(ambiguous.to_string().contains("ambiguous"), "{ambiguous}");
        assert!(ambiguous.to_string().contains("1:tieA"));
        assert!(ambiguous.to_string().contains("1:tieB"));
        let missing = resolve_cli_target(&store, account_id, None, "1:nope", true).unwrap_err();
        assert!(missing.to_string().contains("not found"), "{missing}");

        // --latest / --latest --reverse（最旧）。
        let latest = resolve_latest_target(&store, account_id, None, false).unwrap();
        assert_eq!(latest.message.id, id_new);
        assert_eq!(latest.seq, Some(1));
        let oldest = resolve_latest_target(&store, account_id, None, true).unwrap();
        assert_eq!(oldest.message.id, id_old);
        assert_eq!(oldest.seq, Some(4));
        let junk_latest =
            resolve_latest_target(&store, account_id, Some("垃圾邮件"), false).unwrap();
        assert_eq!(junk_latest.message.server_id, "5:junk");
        assert_eq!(junk_latest.seq, Some(1));
        let empty = resolve_latest_target(&store, account_id, Some("空文件夹"), false).unwrap_err();
        assert!(empty.to_string().contains("no messages"), "{empty}");
        assert_eq!(store.message_count(empty_id).unwrap(), 0);
    }

    #[test]
    fn smime_hint_detects_field_and_attachment_names() {
        let mut message = StoredMessage {
            id: 1,
            folder_id: 1,
            server_id: "1:abc".to_string(),
            subject: None,
            from_addr: None,
            to_addrs: vec![],
            cc_addrs: vec![],
            received_at: None,
            read: false,
            importance: 1,
            message_class: None,
            body_text: None,
            body_state: BODY_STATE_MISSING.to_string(),
            has_attachments: false,
            smime: None,
            attachments: vec![],
        };
        assert!(smime_hint(&message).is_none());

        message.smime = Some("encrypted".to_string());
        assert_eq!(smime_hint(&message), Some("S/MIME encrypted message"));
        message.smime = Some("signed".to_string());
        assert_eq!(smime_hint(&message), Some("S/MIME signed message"));
        message.smime = Some("other".to_string());
        assert_eq!(smime_hint(&message), Some("S/MIME message"));
        message.smime = None;

        message.attachments = vec![crate::store::StoredAttachment {
            id: 1,
            display_name: Some("smime.p7m".to_string()),
            file_reference: "ref".to_string(),
            size: None,
            is_inline: false,
            content_id: None,
            local_path: None,
        }];
        assert_eq!(smime_hint(&message), Some("S/MIME encrypted message"));
        assert!(is_smime_encrypted(&message));

        message.attachments = vec![crate::store::StoredAttachment {
            id: 2,
            display_name: Some("smime.p7s".to_string()),
            file_reference: "ref2".to_string(),
            size: None,
            is_inline: false,
            content_id: None,
            local_path: None,
        }];
        assert_eq!(smime_hint(&message), Some("S/MIME signed message"));
        assert!(!is_smime_encrypted(&message));

        // `.p7m.txt` 不是 S/MIME 附件名。
        message.attachments = vec![crate::store::StoredAttachment {
            id: 4,
            display_name: Some("smime.p7m.txt".to_string()),
            file_reference: "ref4".to_string(),
            size: None,
            is_inline: false,
            content_id: None,
            local_path: None,
        }];
        assert!(smime_hint(&message).is_none());
        assert!(!is_smime_encrypted(&message));

        message.attachments = vec![crate::store::StoredAttachment {
            id: 3,
            display_name: Some("report.pdf".to_string()),
            file_reference: "ref3".to_string(),
            size: None,
            is_inline: false,
            content_id: None,
            local_path: None,
        }];
        assert!(smime_hint(&message).is_none());
    }
    #[test]
    fn truncated_fetch_keeps_partial_state_and_warns() {
        let (_db, store, folder_id) = setup("fetch_truncated");
        let id = insert_message(
            &store,
            folder_id,
            "1:abc",
            BODY_STATE_PARTIAL,
            Some("local part"),
        );
        let truncated_body = body_node(vec![
            WbxmlNode::text(PAGE_ASB, "Type", "1"),
            WbxmlNode::text(PAGE_ASB, "EstimatedDataSize", "500"),
            WbxmlNode::text(PAGE_ASB, "Truncated", "1"),
            WbxmlNode::text(PAGE_ASB, "Data", "new partial"),
        ]);
        let transport = MockTransport::new(vec![MockReply::Ok(fetch_response_body_node(
            "1",
            Some(truncated_body),
        ))]);

        let outcome = read_message(&store, &transport, &id.to_string(), false).unwrap();
        assert!(outcome.fetched);
        assert!(outcome.truncated);
        let warning = outcome.fetch_warning.expect("truncated warning");
        assert!(warning.contains("truncated"), "warning={warning}");
        assert_eq!(outcome.message.body_state, BODY_STATE_PARTIAL);
        assert_eq!(outcome.message.body_text.as_deref(), Some("new partial"));
        let stored = store.get_message(id).unwrap().unwrap();
        assert_eq!(stored.body_state, BODY_STATE_PARTIAL);
        assert_eq!(stored.body_text.as_deref(), Some("new partial"));

        // 已有 full 强制 Fetch 遇到截断时不得降级，保留原 full 正文。
        let full_id = insert_message(
            &store,
            folder_id,
            "1:full",
            BODY_STATE_FULL,
            Some("already full"),
        );
        let truncated_body = body_node(vec![
            WbxmlNode::text(PAGE_ASB, "Type", "1"),
            WbxmlNode::text(PAGE_ASB, "EstimatedDataSize", "500"),
            WbxmlNode::text(PAGE_ASB, "Truncated", "1"),
            WbxmlNode::text(PAGE_ASB, "Data", "short"),
        ]);
        let transport = MockTransport::new(vec![MockReply::Ok(fetch_response_body_node(
            "1",
            Some(truncated_body),
        ))]);
        let outcome = read_message(&store, &transport, &full_id.to_string(), true).unwrap();
        assert!(outcome.truncated);
        assert!(outcome.fetch_warning.is_some());
        assert_eq!(outcome.message.body_state, BODY_STATE_FULL);
        assert_eq!(outcome.message.body_text.as_deref(), Some("already full"));
    }

    #[test]
    fn empty_or_missing_fetch_data_keeps_existing_state_and_warns() {
        let (_db, store, folder_id) = setup("fetch_empty_data");
        let id = insert_message(
            &store,
            folder_id,
            "1:abc",
            BODY_STATE_PARTIAL,
            Some("local part"),
        );

        // 显式空 Data：不写 full，不覆盖本地正文。
        let empty_body = body_node(vec![
            WbxmlNode::text(PAGE_ASB, "Type", "1"),
            WbxmlNode::text(PAGE_ASB, "EstimatedDataSize", "0"),
            WbxmlNode::text(PAGE_ASB, "Data", ""),
        ]);
        let transport = MockTransport::new(vec![MockReply::Ok(fetch_response_body_node(
            "1",
            Some(empty_body),
        ))]);
        let outcome = read_message(&store, &transport, &id.to_string(), false).unwrap();
        assert!(outcome.fetched);
        assert!(!outcome.truncated);
        let warning = outcome.fetch_warning.expect("empty Data warning");
        assert!(warning.contains("empty Data"), "warning={warning}");
        assert_eq!(outcome.message.body_state, BODY_STATE_PARTIAL);
        assert_eq!(outcome.message.body_text.as_deref(), Some("local part"));
        let stored = store.get_message(id).unwrap().unwrap();
        assert_eq!(stored.body_state, BODY_STATE_PARTIAL);
        assert_eq!(stored.body_text.as_deref(), Some("local part"));

        // Data 节点缺失：同样保持原状态并给出提示。
        let missing_body = body_node(vec![
            WbxmlNode::text(PAGE_ASB, "Type", "1"),
            WbxmlNode::text(PAGE_ASB, "EstimatedDataSize", "0"),
        ]);
        let transport = MockTransport::new(vec![MockReply::Ok(fetch_response_body_node(
            "1",
            Some(missing_body),
        ))]);
        let outcome = read_message(&store, &transport, "1:abc", false).unwrap();
        assert!(outcome.fetched);
        let warning = outcome.fetch_warning.expect("missing Data warning");
        assert!(warning.contains("missing Data"), "warning={warning}");
        assert_eq!(outcome.message.body_state, BODY_STATE_PARTIAL);
        assert_eq!(outcome.message.body_text.as_deref(), Some("local part"));
    }

    #[test]
    fn smime_encrypted_automatic_fetch_skips_and_keeps_accurate_hint() {
        let (_db, store, folder_id) = setup("fetch_smime");
        let id = store
            .upsert_message(
                folder_id,
                &NewMessage {
                    server_id: "1:enc".to_string(),
                    subject: Some("Encrypted".to_string()),
                    body_text: None,
                    body_state: BODY_STATE_MISSING.to_string(),
                    has_attachments: true,
                    attachments: vec![crate::store::NewAttachment {
                        display_name: Some("smime.p7m".to_string()),
                        file_reference: "ref-p7m".to_string(),
                        size: Some(0),
                        is_inline: false,
                        content_id: None,
                    }],
                    ..NewMessage::default()
                },
            )
            .unwrap();
        let transport = MockTransport::new(vec![]);
        let outcome = read_message(&store, &transport, &id.to_string(), false).unwrap();
        assert!(!outcome.fetched);
        let warning = outcome.fetch_warning.expect("smime warning");
        assert!(warning.contains("S/MIME encrypted"), "warning={warning}");
        assert!(!warning.contains("P8"), "warning={warning}");
        assert!(
            warning.contains("keeping existing body state"),
            "warning={warning}"
        );
        assert_eq!(outcome.message.body_state, BODY_STATE_MISSING);
        assert!(transport.requests().is_empty());
        let hint = smime_hint(&outcome.message).expect("smime hint");
        assert_eq!(hint, "S/MIME encrypted message");
        assert!(!hint.contains("P8"));
        let stored = store.get_message(id).unwrap().unwrap();
        assert_eq!(stored.body_state, BODY_STATE_MISSING);
    }

    #[test]
    fn raw_fetch_fixture_updates_full_body() {
        let (_db, store, folder_id) = setup("fetch_raw_fixture");
        let id = insert_message(
            &store,
            folder_id,
            "1:1001",
            BODY_STATE_PARTIAL,
            Some("old part"),
        );
        let raw = include_bytes!("../../tests/fixtures/fetch_body_raw.wbxml").to_vec();
        let transport = MockTransport::new(vec![MockReply::Ok(raw)]);
        let outcome = read_message(&store, &transport, &id.to_string(), false).unwrap();
        assert!(outcome.fetched);
        assert!(!outcome.truncated);
        assert!(outcome.fetch_warning.is_none());
        assert_eq!(
            outcome.message.body_text.as_deref(),
            Some("Full synthetic body....")
        );
        assert_eq!(outcome.message.body_state, BODY_STATE_FULL);
        assert_eq!(
            store.get_message(id).unwrap().unwrap().body_state,
            BODY_STATE_FULL
        );
    }
}
