//! 读信（DESIGN.md §4.4 / §6）：解析 `<id>`，正文不全时 ItemOperations Fetch 全文并落库。
//!
//! `<id>` 解析顺序：
//! 1. 纯数字先按本地 message id 查找（若存在）；
//! 2. 否则按 ServerId 唯一前缀匹配（全局）；不唯一给出候选列表报错，找不到给出可读错误。
//!
//! Fetch 失败时不丢本地已有正文：保留原 `body_text` / `body_state`，在结果里返回可读 warning。

#![allow(dead_code)]

use crate::eas::item_ops;
use crate::eas::transport::CommandTransport;
use crate::error::{Error, Result};
use crate::store::{MessageLookup, Store, StoredMessage, BODY_STATE_FULL, BODY_STATE_PARTIAL};

/// 读信结果。
#[derive(Debug, Clone)]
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
        MessageLookup::NotFound => Err(Error::Config(format!("message not found: {query}"))),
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

/// 若需要则通过 ItemOperations Fetch 取全文，更新 DB 与内存里的消息。
///
/// 网络/协议错误不会直接返回 `Err`，而是返回带 `warning` 的 [`FetchOutcome`]，
/// 保留本地已有正文；数据库错误才返回 `Err`。
///
/// 只有非空 `Data` 且未截断才更新为 `body_state='full'`：
/// - `Truncated=1`：不标记 full（必要时保存截断文本为 partial），返回 warning 与 `truncated=true`；
/// - `Data` 缺失/为空（例如已知 S/MIME 加密邮件）：保持原 `body_state`/正文，返回 warning/hint；
/// - 已知 S/MIME 加密邮件的自动 Fetch 不请求服务器，保持 P8 `smime_hint`。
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
                "message {} is S/MIME encrypted; decryption is supported in P8; keeping existing body state",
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
                let hint = smime_hint(message)
                    .unwrap_or("S/MIME encrypted message; decryption is supported in P8");
                return Ok(FetchOutcome {
                    fetched: true,
                    truncated,
                    warning: Some(format!(
                        "fetched body for message {} is S/MIME encrypted ({hint}); keeping existing body state",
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

/// 判断是否已知为 S/MIME 加密邮件（字段或 `smime.p7m` 附件）。
pub fn is_smime_encrypted(message: &StoredMessage) -> bool {
    if message.smime.as_deref() == Some("encrypted") {
        return true;
    }
    message.attachments.iter().any(|attachment| {
        let mut names = Vec::new();
        if let Some(name) = &attachment.display_name {
            names.push(name.to_lowercase());
        }
        names.push(attachment.file_reference.to_lowercase());
        names.iter().any(|name| {
            name.ends_with("smime.p7m") || name.contains("smime.p7m") || name.ends_with(".p7m")
        })
    })
}

/// S/MIME 提示（P3 不解密/验签，只提示 P8 支持）。
///
/// 依据 `message.smime`（P8 之前为 NULL）或附件名 `smime.p7m` / `smime.p7s` 判断。
pub fn smime_hint(message: &StoredMessage) -> Option<&'static str> {
    match message.smime.as_deref() {
        Some("encrypted") => {
            return Some("S/MIME encrypted message; decryption is supported in P8");
        }
        Some("signed") => {
            return Some("S/MIME signed message; signature verification is supported in P8");
        }
        Some(_) => {
            return Some("S/MIME message; decryption/verification is supported in P8");
        }
        None => {}
    }
    let mut signed = false;
    for attachment in &message.attachments {
        let mut names: Vec<String> = Vec::new();
        if let Some(name) = &attachment.display_name {
            names.push(name.to_lowercase());
        }
        names.push(attachment.file_reference.to_lowercase());
        for name in names {
            if name.ends_with("smime.p7m") || name.contains("smime.p7m") || name.ends_with(".p7m") {
                return Some("S/MIME encrypted message; decryption is supported in P8");
            }
            if name.ends_with("smime.p7s") || name.contains("smime.p7s") || name.ends_with(".p7s") {
                signed = true;
            }
        }
    }
    if signed {
        Some("S/MIME signed message; signature verification is supported in P8")
    } else {
        None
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
        assert!(smime_hint(&message).unwrap().contains("P8"));
        message.smime = Some("signed".to_string());
        assert!(smime_hint(&message).unwrap().contains("P8"));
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
        assert!(smime_hint(&message).unwrap().contains("encrypted"));

        message.attachments = vec![crate::store::StoredAttachment {
            id: 2,
            display_name: Some("smime.p7s".to_string()),
            file_reference: "ref2".to_string(),
            size: None,
            is_inline: false,
            content_id: None,
            local_path: None,
        }];
        assert!(smime_hint(&message).unwrap().contains("signed"));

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
    fn smime_encrypted_automatic_fetch_skips_and_keeps_p8_hint() {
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
        assert!(warning.contains("S/MIME"), "warning={warning}");
        assert!(warning.contains("P8"), "warning={warning}");
        assert_eq!(outcome.message.body_state, BODY_STATE_MISSING);
        assert!(transport.requests().is_empty());
        let hint = smime_hint(&outcome.message).expect("P8 hint");
        assert!(hint.contains("encrypted") && hint.contains("P8"));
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
