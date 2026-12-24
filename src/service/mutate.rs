//! 邮件状态变更业务编排（PLAN.md P6）：标记已读/未读、移动、删除。
//!
//! - 标记已读/未读：Sync `Commands.Change{ApplicationData{Email.Read}}`（`DeletesAsMoves=0`）；
//! - 删除：Sync `Commands.Delete{ServerId}`（默认 `DeletesAsMoves=1` 软删除，`--permanent` 为 0）；
//! - 移动：MoveItems（page 5）。
//!
//! 三者都是**非幂等**操作：`transport.post(..., false)`，不得自动重试；只有响应成功校验通过
//! 之后才更新本地 DB（网络/协议失败不改变本地数据）。本地写入（SyncKey 与消息状态/删除/relocate）
//! 在同一个 SQLite 事务中原子提交；但网络/协议异常时服务器可能已执行操作，本地不能假定服务器未变更。
//!
//! 本地 DB 更新按主控实测的服务器行为立即执行（Move 后服务器 Sync 不报告 Delete/Add 事件）：
//! - mark：更新 `message.read` 并保存响应里的 SyncKey；
//! - move：`relocate_message` 原地更新 `folder_id`/`server_id`，保留附件/正文/`local_path`；
//! - delete：软删除优先把本地行 relocate 到已删除文件夹（server_id 前缀换成已删除文件夹
//!   server_id，保留本地数据），无法推导时删除源行；永久删除直接删除源行。

use crate::eas::r#move as move_proto;
use crate::eas::status;
use crate::eas::sync::{self, MutationKind, MutationResponse};
use crate::eas::transport::CommandTransport;
use crate::error::{Error, Result};
use crate::service::read::require_message_exact;
#[cfg(test)]
use crate::service::read::resolve_message;
use crate::store::{
    DeleteLocalOutcome, MessageIdentity, RelocateOutcome, Store, StoredFolder, StoredMessage,
};

/// 允许作为移动目标（且类型为邮件类）的文件夹类型：通用 1 + Inbox/Drafts/Deleted/Sent/Junk。
pub const MAIL_FOLDER_TYPES: [u8; 6] = [1, 2, 3, 4, 5, 12];

/// `mark` 结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarkOutcome {
    /// 更新后的本地消息（含新的 `read`）。
    pub message: StoredMessage,
    pub read: bool,
    /// 响应里的 SyncKey（已写入 `sync_state`）。
    pub sync_key: Option<String>,
    /// `Responses/Change` 的逐项 Status（成功为 1）。
    pub item_status: u8,
}

/// `move` 结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MoveMessageOutcome {
    pub message_id: i64,
    pub src_msg_id: String,
    pub dst_msg_id: String,
    pub src_folder: StoredFolder,
    pub dest_folder: StoredFolder,
    /// 本地行更新结果（Moved / Merged / NotFound）。
    pub local_update: RelocateOutcome,
}

/// `delete` 的本地更新说明。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeleteLocalUpdate {
    /// 软删除后本地行已移动到已删除文件夹（保留附件/正文/`local_path`）。
    Relocated {
        message_id: i64,
        folder_id: i64,
        server_id: String,
    },
    /// 已删除文件夹中已存在同 ServerId 行：保留目标行，删除源行。
    Merged { kept_message_id: i64 },
    /// 已从本地删除源行（永久删除，或无法推导/缺少已删除文件夹时的软删除）。
    Deleted,
}

/// `delete` 结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeleteOutcome {
    pub message: StoredMessage,
    pub permanent: bool,
    /// 软删除本地 relocate 后的新 ServerId（如 `4:<suffix>`）；永久删除或无法推导时为 None。
    pub new_server_id: Option<String>,
    pub local_update: DeleteLocalUpdate,
    /// 响应里的 SyncKey（已写入 `sync_state`）。
    pub sync_key: Option<String>,
    /// `Responses/Delete` 的逐项 Status（成功为 1）。
    pub item_status: u8,
}

/// 文件夹类型是否可作为邮件移动目标（拒绝联系人/日历等非邮件文件夹）。
pub fn is_mail_folder_type(folder_type: u8) -> bool {
    MAIL_FOLDER_TYPES.contains(&folder_type)
}

fn folder_for_message(store: &Store, message: &StoredMessage) -> Result<StoredFolder> {
    store.folder_by_id(message.folder_id)?.ok_or_else(|| {
        Error::Db(format!(
            "message {} references missing folder {}",
            message.id, message.folder_id
        ))
    })
}

fn require_sync_key(store: &Store, folder: &StoredFolder) -> Result<String> {
    store.get_sync_key(folder.id)?.ok_or_else(|| {
        Error::Config(format!(
            "no local SyncKey for folder \"{}\" (server_id {}); run `eas-cli sync` first",
            folder.name, folder.server_id
        ))
    })
}

fn validate_mutation_success(
    response: &MutationResponse,
    expected_kind: MutationKind,
    expected_server_id: &str,
    context: &str,
) -> Result<u8> {
    response
        .validate_overall_status()
        .map_err(|err| with_context(err, context))?;
    if response.sync_key.trim().is_empty() {
        return Err(Error::Protocol(format!(
            "{context}: Sync mutation response missing non-empty SyncKey"
        )));
    }
    let item = response
        .item_results
        .iter()
        .find(|item| item.kind == expected_kind && item.server_id == expected_server_id)
        .ok_or_else(|| {
            Error::Protocol(format!(
                "{context}: Sync mutation response has no {} result for ServerId {:?}",
                expected_kind.as_str(),
                expected_server_id
            ))
        })?;
    if item.status != status::STATUS_SUCCESS as u8 {
        return Err(with_context(
            status::status_error(
                &format!("Sync {}", expected_kind.as_str()),
                item.status as u16,
            ),
            context,
        ));
    }
    Ok(item.status)
}

/// `prepare_mark` 的本地校验与请求准备结果（不含凭据/网络）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedMark {
    identity: MessageIdentity,
    message: StoredMessage,
    folder: StoredFolder,
    read: bool,
    request: Vec<u8>,
}

/// 本地校验并构造标记已读/未读请求：按已解析身份精确复查消息、源文件夹与本地
/// SyncKey，再编码请求。不访问网络、不解析凭据；供 CLI 在取密码之前先行失败。
pub fn prepare_mark(store: &Store, expected: &MessageIdentity, read: bool) -> Result<PreparedMark> {
    let message = require_message_exact(store, expected)?;
    let folder = folder_for_message(store, &message)?;
    let sync_key = require_sync_key(store, &folder)?;
    let request = sync::build_change_read_request(
        &sync_key,
        &folder.server_id,
        &message.server_id,
        read,
        false,
    )?;
    Ok(PreparedMark {
        identity: expected.clone(),
        message,
        folder,
        read,
        request,
    })
}

/// 执行已准备好的标记请求：响应必须整体 Status=1、含非空 SyncKey 且目标 Change 项 Status=1；
/// 成功后在同一 SQLite 事务中保存响应 SyncKey 并更新本地 `read`（本地写入失败整体回滚）。
/// 网络/协议异常时服务器可能已执行操作，本地不能假定服务器未变更。
pub fn execute_mark(
    transport: &dyn CommandTransport,
    store: &Store,
    prepared: PreparedMark,
) -> Result<MarkOutcome> {
    let PreparedMark {
        identity,
        message,
        folder: _folder,
        read,
        request,
    } = prepared;
    let bytes = transport
        .post("Sync", &request, false)
        .map_err(|err| with_context(err, "Sync mark"))?;
    let response =
        sync::parse_mutation_response(&bytes).map_err(|err| with_context(err, "Sync mark"))?;
    let item_status =
        validate_mutation_success(&response, MutationKind::Change, &message.server_id, "mark")?;

    store.apply_mark_local_update(&identity, &response.sync_key, read)?;
    let refreshed = store.get_message_exact(&identity)?.ok_or_else(|| {
        Error::Db(format!(
            "message {} not found after updating read state",
            message.id
        ))
    })?;
    Ok(MarkOutcome {
        message: refreshed,
        read,
        sync_key: Some(response.sync_key),
        item_status,
    })
}

/// 标记消息已读/未读。
///
/// 需要源文件夹已有本地 SyncKey（否则提示先运行 `eas-cli sync`）。成功后在同一事务中保存
/// 响应 SyncKey 并更新本地 `read`（本地失败整体回滚）；网络/协议异常时服务器可能已执行操作。
#[cfg(test)]
fn test_identity_for_ref(store: &Store, message_ref: &str) -> Result<MessageIdentity> {
    let message = resolve_message(store, message_ref)?;
    let folder = folder_for_message(store, &message)?;
    Ok(MessageIdentity::new(folder.account_id, &message))
}

#[cfg(test)]
pub fn mark_message(
    transport: &dyn CommandTransport,
    store: &Store,
    message_ref: &str,
    read: bool,
) -> Result<MarkOutcome> {
    let identity = test_identity_for_ref(store, message_ref)?;
    let prepared = prepare_mark(store, &identity, read)?;
    execute_mark(transport, store, prepared)
}

/// `prepare_move` 的本地校验与请求准备结果（不含凭据/网络）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedMove {
    identity: MessageIdentity,
    message: StoredMessage,
    src_folder: StoredFolder,
    dest_folder: StoredFolder,
    request: Vec<u8>,
}

/// 本地校验并构造移动请求：按已解析身份精确复查消息/源文件夹与目标文件夹
/// （拒绝未知、非邮件或同文件夹目标）。不访问网络、不解析凭据；供 CLI 在取密码之前先行失败。
pub fn prepare_move(
    store: &Store,
    expected: &MessageIdentity,
    dest_folder_ref: &str,
) -> Result<PreparedMove> {
    let message = require_message_exact(store, expected)?;
    let src_folder = folder_for_message(store, &message)?;
    let dest_ref = dest_folder_ref.trim();
    if dest_ref.is_empty() {
        return Err(Error::InvalidInput(
            "destination folder must not be empty".to_string(),
        ));
    }
    let dest_folder = store
        .find_folder_by_name_or_id(src_folder.account_id, dest_ref)?
        .ok_or_else(|| {
            Error::Config(format!(
                "folder not found: {dest_ref}; run `eas-cli sync` to refresh local folders"
            ))
        })?;
    if !is_mail_folder_type(dest_folder.folder_type) {
        return Err(Error::InvalidInput(format!(
            "destination folder \"{}\" (server_id {}, type={} {}) is not a mail folder; cannot move messages there",
            dest_folder.name,
            dest_folder.server_id,
            dest_folder.folder_type,
            dest_folder.type_name()
        )));
    }
    if dest_folder.id == src_folder.id || dest_folder.server_id == src_folder.server_id {
        return Err(Error::InvalidInput(format!(
            "source and destination folders are the same: \"{}\" (server_id {})",
            src_folder.name, src_folder.server_id
        )));
    }

    let request = move_proto::build_move_request(
        &message.server_id,
        &src_folder.server_id,
        &dest_folder.server_id,
    )?;
    Ok(PreparedMove {
        identity: expected.clone(),
        message,
        src_folder,
        dest_folder,
        request,
    })
}

/// 执行已准备好的移动请求；成功后按服务器返回的 `DstMsgId` 立即更新本地 DB
/// （保留附件/正文/`local_path`）。网络/协议失败不修改本地 DB。
pub fn execute_move(
    transport: &dyn CommandTransport,
    store: &Store,
    prepared: PreparedMove,
) -> Result<MoveMessageOutcome> {
    let PreparedMove {
        identity,
        message,
        src_folder,
        dest_folder,
        request,
    } = prepared;
    let bytes = transport
        .post("MoveItems", &request, false)
        .map_err(|err| with_context(err, "MoveItems"))?;
    let outcome =
        move_proto::parse_move_response(&bytes).map_err(|err| with_context(err, "MoveItems"))?;
    if outcome.src_msg_id != message.server_id {
        return Err(Error::Protocol(format!(
            "MoveItems response SrcMsgId mismatch: expected {:?}, got {:?}",
            message.server_id, outcome.src_msg_id
        )));
    }
    let local_update = store.relocate_message(&identity, dest_folder.id, &outcome.dst_msg_id)?;
    Ok(MoveMessageOutcome {
        message_id: message.id,
        src_msg_id: outcome.src_msg_id,
        dst_msg_id: outcome.dst_msg_id,
        src_folder,
        dest_folder,
        local_update,
    })
}

/// 移动消息到目标文件夹（显示名 / server_id）。
///
/// 本地找不到目标文件夹、目标是非邮件类型文件夹、或源与目标相同都会在发请求前拒绝。
/// 成功后按服务器返回的 `DstMsgId` 立即更新本地 DB（保留附件/正文/`local_path`）；
/// 网络/协议失败不修改本地 DB。
#[cfg(test)]
pub fn move_message(
    transport: &dyn CommandTransport,
    store: &Store,
    message_ref: &str,
    dest_folder_ref: &str,
) -> Result<MoveMessageOutcome> {
    let identity = test_identity_for_ref(store, message_ref)?;
    let prepared = prepare_move(store, &identity, dest_folder_ref)?;
    execute_move(transport, store, prepared)
}

/// `prepare_delete` 的本地校验与请求准备结果（不含凭据/网络）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedDelete {
    identity: MessageIdentity,
    message: StoredMessage,
    folder: StoredFolder,
    request: Vec<u8>,
    permanent: bool,
}

/// 本地校验并构造删除请求：按已解析身份精确复查消息、源文件夹与本地 SyncKey，
/// 再编码请求。不访问网络、不解析凭据；供 CLI 在取密码之前先行失败。
pub fn prepare_delete(
    store: &Store,
    expected: &MessageIdentity,
    permanent: bool,
) -> Result<PreparedDelete> {
    let message = require_message_exact(store, expected)?;
    let folder = folder_for_message(store, &message)?;
    let sync_key = require_sync_key(store, &folder)?;
    let request =
        sync::build_delete_request(&sync_key, &folder.server_id, &message.server_id, !permanent)?;
    Ok(PreparedDelete {
        identity: expected.clone(),
        message,
        folder,
        request,
        permanent,
    })
}

/// 执行已准备好的删除请求：响应必须整体 Status=1、含非空 SyncKey 且目标 Delete 项 Status=1；
/// 成功后在同一 SQLite 事务中保存响应 SyncKey 并立即更新本地 DB（本地写入失败整体回滚）。
/// 网络/协议异常时服务器可能已执行操作，本地不能假定服务器未变更。
pub fn execute_delete(
    transport: &dyn CommandTransport,
    store: &Store,
    prepared: PreparedDelete,
) -> Result<DeleteOutcome> {
    let PreparedDelete {
        identity,
        message,
        folder: _folder,
        request,
        permanent,
    } = prepared;
    let bytes = transport
        .post("Sync", &request, false)
        .map_err(|err| with_context(err, "Sync delete"))?;
    let response =
        sync::parse_mutation_response(&bytes).map_err(|err| with_context(err, "Sync delete"))?;
    let context = if permanent {
        "delete permanent"
    } else {
        "delete"
    };
    let item_status =
        validate_mutation_success(&response, MutationKind::Delete, &message.server_id, context)?;

    let local_outcome =
        store.apply_delete_local_update(&identity, &response.sync_key, permanent)?;
    let (new_server_id, local_update) = match local_outcome {
        DeleteLocalOutcome::Relocated {
            folder_id,
            new_server_id,
        } => (
            Some(new_server_id.clone()),
            DeleteLocalUpdate::Relocated {
                message_id: message.id,
                folder_id,
                server_id: new_server_id,
            },
        ),
        DeleteLocalOutcome::Merged {
            kept_message_id,
            new_server_id,
        } => (
            Some(new_server_id),
            DeleteLocalUpdate::Merged { kept_message_id },
        ),
        DeleteLocalOutcome::Deleted => (None, DeleteLocalUpdate::Deleted),
    };
    Ok(DeleteOutcome {
        message,
        permanent,
        new_server_id,
        local_update,
        sync_key: Some(response.sync_key),
        item_status,
    })
}

/// 删除消息：`permanent=false` 软删除（`DeletesAsMoves=1`，进已删除），
/// `permanent=true` 永久删除（`DeletesAsMoves=0`）。
///
/// 成功后在同一事务中保存响应 SyncKey 并立即更新本地 DB（本地失败整体回滚）；
/// 网络/协议异常时服务器可能已执行操作。
#[cfg(test)]
pub fn delete_message(
    transport: &dyn CommandTransport,
    store: &Store,
    message_ref: &str,
    permanent: bool,
) -> Result<DeleteOutcome> {
    let identity = test_identity_for_ref(store, message_ref)?;
    let prepared = prepare_delete(store, &identity, permanent)?;
    execute_delete(transport, store, prepared)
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

    #[cfg(windows)]
    const LOCAL_ATTACHMENT_PATH: &str = r"C:\tmp\attachments\report.pdf";
    #[cfg(not(windows))]
    const LOCAL_ATTACHMENT_PATH: &str = "/tmp/attachments/report.pdf";
    use crate::eas::models::{Folder, PresentFields};
    use crate::store::{
        derive_deleted_server_id, MessageLookup, NewAttachment, NewMessage, Store, StoredFolder,
        BODY_STATE_FULL,
    };
    use crate::wbxml::{self, tokens, WbxmlNode};
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    const PAGE_AS: u8 = tokens::PAGE_AIRSYNC;
    const PAGE_EMAIL: u8 = tokens::PAGE_EMAIL;
    const PAGE_MOVE: u8 = tokens::PAGE_MOVE;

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
                None => Err(Error::Network(format!(
                    "mock transport exhausted before {cmd}"
                ))),
            }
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
                "eas-cli-mutate-test-{}-{}-{}",
                std::process::id(),
                id,
                name
            ));
            let _ = std::fs::remove_dir_all(&dir);
            let path = dir.join("eas.db");
            Self { dir, path }
        }
    }

    impl Drop for TempDb {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    struct TestEnv {
        _db: TempDb,
        store: Store,
        inbox: StoredFolder,
        junk: StoredFolder,
        deleted: Option<StoredFolder>,
        contacts: StoredFolder,
    }

    fn setup(name: &str, include_deleted: bool) -> TestEnv {
        let db = TempDb::new(name);
        let store = Store::open(&db.path).expect("open store");
        let account_id = store
            .upsert_account(
                "alice@example.com",
                "mail.example.com",
                "eascli-12345678",
                "eascli",
            )
            .expect("upsert account");
        let mut folders = vec![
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
            Folder {
                server_id: "Contact:DEFAULT".to_string(),
                parent_id: "0".to_string(),
                display_name: "CONTACTS".to_string(),
                folder_type: 9,
            },
        ];
        if include_deleted {
            folders.push(Folder {
                server_id: "4".to_string(),
                parent_id: "0".to_string(),
                display_name: "已删除".to_string(),
                folder_type: 4,
            });
        }
        let stored = store.upsert_folders(account_id, &folders).expect("upsert");
        let by_server = |server_id: &str| {
            stored
                .iter()
                .find(|folder| folder.server_id == server_id)
                .cloned()
                .unwrap_or_else(|| panic!("missing folder {server_id}"))
        };
        TestEnv {
            _db: db,
            store,
            inbox: by_server("1"),
            junk: by_server("5"),
            deleted: if include_deleted {
                Some(by_server("4"))
            } else {
                None
            },
            contacts: by_server("Contact:DEFAULT"),
        }
    }

    fn sample_message(server_id: &str) -> NewMessage {
        NewMessage {
            server_id: server_id.to_string(),
            subject: Some("状态变更测试".to_string()),
            from_addr: Some("Alice <alice@example.com>".to_string()),
            to_addrs: vec!["bob@example.com".to_string()],
            cc_addrs: vec!["carol@example.com".to_string()],
            received_at: Some("2026-12-20T10:00:00.000Z".to_string()),
            read: false,
            importance: 2,
            message_class: Some("IPM.Note".to_string()),
            body_text: Some("synthetic body".to_string()),
            body_state: BODY_STATE_FULL.to_string(),
            has_attachments: true,
            smime: None,
            attachments: vec![NewAttachment {
                display_name: Some("report.pdf".to_string()),
                file_reference: format!("{server_id}:1"),
                size: Some(2048),
                is_inline: false,
                content_id: Some("cid-1".to_string()),
            }],
            present: PresentFields::all(),
        }
    }

    fn insert_message(env: &TestEnv, folder: &StoredFolder, server_id: &str) -> (i64, i64) {
        let id = env
            .store
            .upsert_message(folder.id, &sample_message(server_id))
            .expect("insert message");
        let message = env.store.get_message(id).unwrap().unwrap();
        let att_id = message.attachments[0].id;
        let identity = MessageIdentity::new(folder.account_id, &message);
        env.store
            .update_attachment_local_path(
                &identity,
                att_id,
                &message.attachments[0].file_reference,
                LOCAL_ATTACHMENT_PATH,
            )
            .unwrap();
        (id, att_id)
    }

    fn setup_second_inbox(store: &Store) -> (i64, StoredFolder) {
        let account_id = store
            .upsert_account(
                "bob@example.com",
                "mail.example.com",
                "eascli-87654321",
                "eascli",
            )
            .expect("upsert second account");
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
            .expect("upsert second account folders");
        (account_id, folders.into_iter().next().expect("inbox"))
    }

    fn mutation_response_custom(
        top_status: Option<&str>,
        sync_key: Option<&str>,
        status: Option<&str>,
        items: Vec<(MutationKind, &str, &str)>,
    ) -> Vec<u8> {
        let mut children = Vec::new();
        if let Some(sync_key) = sync_key {
            children.push(WbxmlNode::text(PAGE_AS, "SyncKey", sync_key));
        }
        children.push(WbxmlNode::text(PAGE_AS, "CollectionId", "1"));
        if let Some(status) = status {
            children.push(WbxmlNode::text(PAGE_AS, "Status", status));
        }
        if !items.is_empty() {
            let responses = items
                .into_iter()
                .map(|(kind, server_id, item_status)| {
                    let name = match kind {
                        MutationKind::Change => "Change",
                        MutationKind::Delete => "Delete",
                    };
                    WbxmlNode::with_children(
                        PAGE_AS,
                        name,
                        vec![
                            WbxmlNode::text(PAGE_AS, "ServerId", server_id),
                            WbxmlNode::text(PAGE_AS, "Status", item_status),
                        ],
                    )
                })
                .collect();
            children.push(WbxmlNode::with_children(PAGE_AS, "Responses", responses));
        }
        let mut root_children = Vec::new();
        if let Some(top_status) = top_status {
            root_children.push(WbxmlNode::text(PAGE_AS, "Status", top_status));
        }
        root_children.push(WbxmlNode::with_children(
            PAGE_AS,
            "Collections",
            vec![WbxmlNode::with_children(PAGE_AS, "Collection", children)],
        ));
        let root = WbxmlNode::with_children(PAGE_AS, "Sync", root_children);
        wbxml::encode(&root).expect("encode mutation response")
    }

    fn mutation_response(
        status: &str,
        sync_key: &str,
        items: Vec<(MutationKind, &str, &str)>,
    ) -> Vec<u8> {
        mutation_response_custom(None, Some(sync_key), Some(status), items)
    }

    fn move_response(src_msg_id: &str, status: &str, dst_msg_id: Option<&str>) -> Vec<u8> {
        let mut children = vec![
            WbxmlNode::text(PAGE_MOVE, "SrcMsgId", src_msg_id),
            WbxmlNode::text(PAGE_MOVE, "Status", status),
        ];
        if let Some(dst) = dst_msg_id {
            children.push(WbxmlNode::text(PAGE_MOVE, "DstMsgId", dst));
        }
        let root = WbxmlNode::with_children(
            PAGE_MOVE,
            "MoveItems",
            vec![WbxmlNode::with_children(PAGE_MOVE, "Response", children)],
        );
        wbxml::encode(&root).expect("encode move response")
    }

    fn decode_root(body: &[u8]) -> WbxmlNode {
        let nodes = wbxml::decode(body).expect("decode request");
        nodes.into_iter().next().expect("request root")
    }

    fn collection_of(root: &WbxmlNode) -> &WbxmlNode {
        root.child_named(PAGE_AS, "Collections")
            .and_then(|node| node.child_named(PAGE_AS, "Collection"))
            .expect("Collection in Sync request")
    }

    fn text(node: &WbxmlNode, page: u8, name: &str) -> Option<String> {
        node.child_named(page, name)
            .and_then(WbxmlNode::text_value)
            .map(str::to_string)
    }

    #[test]
    fn mark_read_and_unread_saves_sync_key_and_updates_db() {
        let env = setup("mark", true);
        env.store.save_sync_key(env.inbox.id, "101").unwrap();
        let (id, _) = insert_message(&env, &env.inbox, "1:abc");

        let mock = MockTransport::new(vec![MockReply::Ok(mutation_response(
            "1",
            "102",
            vec![(MutationKind::Change, "1:abc", "1")],
        ))]);
        let outcome = mark_message(&mock, &env.store, "1:abc", true).expect("mark read");

        let requests = mock.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].0, "Sync");
        assert!(!requests[0].2, "mark must be non-idempotent");
        let root = decode_root(&requests[0].1);
        assert_eq!(root.name, Some("Sync"));
        let collection = collection_of(&root);
        assert_eq!(text(collection, PAGE_AS, "SyncKey").as_deref(), Some("101"));
        assert_eq!(
            text(collection, PAGE_AS, "CollectionId").as_deref(),
            Some("1")
        );
        assert_eq!(
            text(collection, PAGE_AS, "DeletesAsMoves").as_deref(),
            Some("0")
        );
        assert_eq!(
            text(collection, PAGE_AS, "GetChanges").as_deref(),
            Some("0")
        );
        assert!(collection.child_named(PAGE_AS, "Options").is_none());
        let commands = collection
            .child_named(PAGE_AS, "Commands")
            .expect("Commands");
        let change = commands.child_named(PAGE_AS, "Change").expect("Change");
        assert_eq!(text(change, PAGE_AS, "ServerId").as_deref(), Some("1:abc"));
        let app_data = change
            .child_named(PAGE_AS, "ApplicationData")
            .expect("ApplicationData");
        assert_eq!(text(app_data, PAGE_EMAIL, "Read").as_deref(), Some("1"));

        assert_eq!(
            env.store.get_sync_key(env.inbox.id).unwrap().as_deref(),
            Some("102")
        );
        assert!(env.store.get_message(id).unwrap().unwrap().read);
        assert!(outcome.read);
        assert_eq!(outcome.message.id, id);
        assert!(outcome.message.read);
        assert_eq!(outcome.sync_key.as_deref(), Some("102"));
        assert_eq!(outcome.item_status, 1);

        // 再次标记未读（用本地 id 解析），响应 SyncKey 保持不变也要保存。
        let mock2 = MockTransport::new(vec![MockReply::Ok(mutation_response(
            "1",
            "102",
            vec![(MutationKind::Change, "1:abc", "1")],
        ))]);
        let outcome2 =
            mark_message(&mock2, &env.store, &id.to_string(), false).expect("mark unread");
        let requests2 = mock2.requests();
        assert_eq!(requests2.len(), 1);
        let root2 = decode_root(&requests2[0].1);
        let collection2 = collection_of(&root2);
        assert_eq!(
            text(collection2, PAGE_AS, "SyncKey").as_deref(),
            Some("102")
        );
        let commands2 = collection2
            .child_named(PAGE_AS, "Commands")
            .expect("Commands");
        let change2 = commands2.child_named(PAGE_AS, "Change").expect("Change");
        let app_data2 = change2
            .child_named(PAGE_AS, "ApplicationData")
            .expect("ApplicationData");
        assert_eq!(text(app_data2, PAGE_EMAIL, "Read").as_deref(), Some("0"));
        assert!(!env.store.get_message(id).unwrap().unwrap().read);
        assert!(!outcome2.read);
        assert_eq!(
            env.store.get_sync_key(env.inbox.id).unwrap().as_deref(),
            Some("102")
        );
    }

    #[test]
    fn mark_item_or_overall_status_error_leaves_db_unchanged() {
        let env = setup("mark_err", true);
        env.store.save_sync_key(env.inbox.id, "101").unwrap();
        let (id, _) = insert_message(&env, &env.inbox, "1:abc");

        let mock = MockTransport::new(vec![MockReply::Ok(mutation_response(
            "1",
            "102",
            vec![(MutationKind::Change, "1:abc", "2")],
        ))]);
        let err = mark_message(&mock, &env.store, "1:abc", true).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)), "{err:?}");
        assert!(err.to_string().contains("Status=2"), "{err}");
        assert_eq!(
            env.store.get_sync_key(env.inbox.id).unwrap().as_deref(),
            Some("101")
        );
        assert!(!env.store.get_message(id).unwrap().unwrap().read);

        let mock = MockTransport::new(vec![MockReply::Ok(mutation_response(
            "2",
            "102",
            vec![(MutationKind::Change, "1:abc", "1")],
        ))]);
        let err = mark_message(&mock, &env.store, "1:abc", true).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)), "{err:?}");
        assert!(err.to_string().contains("Status=2"), "{err}");
        assert_eq!(
            env.store.get_sync_key(env.inbox.id).unwrap().as_deref(),
            Some("101")
        );
        assert!(!env.store.get_message(id).unwrap().unwrap().read);
    }

    #[test]
    fn mark_missing_responses_or_target_item_is_protocol_error() {
        let env = setup("mark_missing", true);
        env.store.save_sync_key(env.inbox.id, "101").unwrap();
        let (id, _) = insert_message(&env, &env.inbox, "1:abc");

        let mock = MockTransport::new(vec![MockReply::Ok(mutation_response("1", "102", vec![]))]);
        let err = mark_message(&mock, &env.store, "1:abc", true).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)), "{err:?}");
        assert!(err.to_string().contains("no Change result"), "{err}");
        assert_eq!(
            env.store.get_sync_key(env.inbox.id).unwrap().as_deref(),
            Some("101")
        );
        assert!(!env.store.get_message(id).unwrap().unwrap().read);

        let mock = MockTransport::new(vec![MockReply::Ok(mutation_response(
            "1",
            "102",
            vec![(MutationKind::Change, "1:other", "1")],
        ))]);
        let err = mark_message(&mock, &env.store, "1:abc", true).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)), "{err:?}");
        assert!(err.to_string().contains("no Change result"), "{err}");
        assert!(!env.store.get_message(id).unwrap().unwrap().read);
    }

    #[test]
    fn mark_without_local_sync_key_fails_before_network() {
        let env = setup("mark_nokey", true);
        let (id, _) = insert_message(&env, &env.inbox, "1:abc");
        let mock = MockTransport::new(vec![]);
        let err = mark_message(&mock, &env.store, "1:abc", true).unwrap_err();
        assert!(matches!(err, Error::Config(_)), "{err:?}");
        assert!(err.to_string().contains("eas-cli sync"), "{err}");
        assert!(mock.requests().is_empty());
        assert!(!env.store.get_message(id).unwrap().unwrap().read);
    }

    #[test]
    fn move_success_updates_local_row_and_preserves_attachment_local_path() {
        let env = setup("move", true);
        let (id, att_id) = insert_message(&env, &env.inbox, "1:abc");

        let mock = MockTransport::new(vec![MockReply::Ok(move_response(
            "1:abc",
            "3",
            Some("5:abc"),
        ))]);
        let outcome = move_message(&mock, &env.store, "1:abc", "垃圾邮件").expect("move");

        let requests = mock.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].0, "MoveItems");
        assert!(!requests[0].2, "move must be non-idempotent");
        let root = decode_root(&requests[0].1);
        assert_eq!(root.page, PAGE_MOVE);
        assert_eq!(root.name, Some("MoveItems"));
        let mv = root.child_named(PAGE_MOVE, "Move").expect("Move");
        assert_eq!(text(mv, PAGE_MOVE, "SrcMsgId").as_deref(), Some("1:abc"));
        assert_eq!(text(mv, PAGE_MOVE, "SrcFldId").as_deref(), Some("1"));
        assert_eq!(text(mv, PAGE_MOVE, "DstFldId").as_deref(), Some("5"));

        assert_eq!(outcome.message_id, id);
        assert_eq!(outcome.src_msg_id, "1:abc");
        assert_eq!(outcome.dst_msg_id, "5:abc");
        assert_eq!(outcome.src_folder.id, env.inbox.id);
        assert_eq!(outcome.dest_folder.id, env.junk.id);
        assert_eq!(outcome.local_update, RelocateOutcome::Moved);

        let moved = env.store.get_message(id).unwrap().unwrap();
        assert_eq!(moved.folder_id, env.junk.id);
        assert_eq!(moved.server_id, "5:abc");
        assert_eq!(moved.subject.as_deref(), Some("状态变更测试"));
        assert_eq!(moved.body_text.as_deref(), Some("synthetic body"));
        assert_eq!(moved.body_state, BODY_STATE_FULL);
        assert_eq!(moved.attachments.len(), 1);
        assert_eq!(moved.attachments[0].id, att_id);
        assert_eq!(
            moved.attachments[0].local_path.as_deref(),
            Some(LOCAL_ATTACHMENT_PATH)
        );

        // 用本地 id + 数字 server_id 目标（"1"）移回收件箱。
        let mock2 = MockTransport::new(vec![MockReply::Ok(move_response(
            "5:abc",
            "3",
            Some("1:abc"),
        ))]);
        let outcome2 = move_message(&mock2, &env.store, &id.to_string(), "1").expect("move back");
        let requests2 = mock2.requests();
        let root2 = decode_root(&requests2[0].1);
        let mv2 = root2.child_named(PAGE_MOVE, "Move").expect("Move");
        assert_eq!(text(mv2, PAGE_MOVE, "SrcFldId").as_deref(), Some("5"));
        assert_eq!(text(mv2, PAGE_MOVE, "DstFldId").as_deref(), Some("1"));
        assert_eq!(outcome2.dest_folder.id, env.inbox.id);
        let back = env.store.get_message(id).unwrap().unwrap();
        assert_eq!(back.folder_id, env.inbox.id);
        assert_eq!(back.server_id, "1:abc");
    }

    #[test]
    fn move_rejects_missing_non_mail_and_same_folder_without_request() {
        let env = setup("move_reject", true);
        insert_message(&env, &env.inbox, "1:abc");

        let mock = MockTransport::new(vec![]);

        let err = move_message(&mock, &env.store, "1:abc", "不存在的文件夹").unwrap_err();
        assert!(matches!(err, Error::Config(_)), "{err:?}");
        assert!(err.to_string().contains("folder not found"), "{err}");
        assert!(err.to_string().contains("eas-cli sync"), "{err}");

        let err = move_message(&mock, &env.store, "1:abc", "CONTACTS").unwrap_err();
        assert!(matches!(err, Error::InvalidInput(_)), "{err:?}");
        assert!(err.to_string().contains("not a mail folder"), "{err}");
        assert_eq!(env.contacts.folder_type, 9);

        let err = move_message(&mock, &env.store, "1:abc", "收件箱").unwrap_err();
        assert!(matches!(err, Error::InvalidInput(_)), "{err:?}");
        assert!(err.to_string().contains("same"), "{err}");

        let err = move_message(&mock, &env.store, "1:abc", "1").unwrap_err();
        assert!(matches!(err, Error::InvalidInput(_)), "{err:?}");
        assert!(err.to_string().contains("same"), "{err}");

        assert!(mock.requests().is_empty());
    }

    #[test]
    fn move_failure_and_src_mismatch_leave_local_db_unchanged() {
        let env = setup("move_fail", true);
        let (id, att_id) = insert_message(&env, &env.inbox, "1:abc");

        for status in ["2", "4", "7"] {
            let mock =
                MockTransport::new(vec![MockReply::Ok(move_response("1:abc", status, None))]);
            let err = move_message(&mock, &env.store, "1:abc", "垃圾邮件").unwrap_err();
            assert!(matches!(err, Error::Protocol(_)), "{err:?}");
            assert!(
                err.to_string().contains(&format!("Status={status}")),
                "{err}"
            );
            let unchanged = env.store.get_message(id).unwrap().unwrap();
            assert_eq!(unchanged.folder_id, env.inbox.id);
            assert_eq!(unchanged.server_id, "1:abc");
            assert_eq!(
                unchanged.attachments[0].local_path.as_deref(),
                Some(LOCAL_ATTACHMENT_PATH)
            );
            assert_eq!(unchanged.attachments[0].id, att_id);
        }

        // 响应成功但 SrcMsgId 与请求不一致：拒绝更新本地 DB。
        let mock = MockTransport::new(vec![MockReply::Ok(move_response(
            "1:other",
            "3",
            Some("5:abc"),
        ))]);
        let err = move_message(&mock, &env.store, "1:abc", "垃圾邮件").unwrap_err();
        assert!(matches!(err, Error::Protocol(_)), "{err:?}");
        assert!(err.to_string().contains("mismatch"), "{err}");
        let unchanged = env.store.get_message(id).unwrap().unwrap();
        assert_eq!(unchanged.folder_id, env.inbox.id);
        assert_eq!(unchanged.server_id, "1:abc");
    }

    #[test]
    fn delete_soft_moves_local_row_to_deleted_folder() {
        let env = setup("delete_soft", true);
        let deleted = env.deleted.clone().expect("deleted folder");
        env.store.save_sync_key(env.inbox.id, "107").unwrap();
        let (id, att_id) = insert_message(&env, &env.inbox, "1:abc");

        let mock = MockTransport::new(vec![MockReply::Ok(mutation_response(
            "1",
            "108",
            vec![(MutationKind::Delete, "1:abc", "1")],
        ))]);
        let outcome = delete_message(&mock, &env.store, "1:abc", false).expect("soft delete");

        let requests = mock.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].0, "Sync");
        assert!(!requests[0].2, "delete must be non-idempotent");
        let root = decode_root(&requests[0].1);
        let collection = collection_of(&root);
        assert_eq!(text(collection, PAGE_AS, "SyncKey").as_deref(), Some("107"));
        assert_eq!(
            text(collection, PAGE_AS, "CollectionId").as_deref(),
            Some("1")
        );
        assert_eq!(
            text(collection, PAGE_AS, "DeletesAsMoves").as_deref(),
            Some("1")
        );
        assert_eq!(
            text(collection, PAGE_AS, "GetChanges").as_deref(),
            Some("0")
        );
        let commands = collection
            .child_named(PAGE_AS, "Commands")
            .expect("Commands");
        let delete = commands.child_named(PAGE_AS, "Delete").expect("Delete");
        assert_eq!(text(delete, PAGE_AS, "ServerId").as_deref(), Some("1:abc"));

        assert!(!outcome.permanent);
        assert_eq!(outcome.new_server_id.as_deref(), Some("4:abc"));
        assert_eq!(outcome.sync_key.as_deref(), Some("108"));
        assert_eq!(outcome.item_status, 1);
        assert_eq!(
            outcome.local_update,
            DeleteLocalUpdate::Relocated {
                message_id: id,
                folder_id: deleted.id,
                server_id: "4:abc".to_string(),
            }
        );
        assert_eq!(
            env.store.get_sync_key(env.inbox.id).unwrap().as_deref(),
            Some("108")
        );

        let moved = env.store.get_message(id).unwrap().unwrap();
        assert_eq!(moved.folder_id, deleted.id);
        assert_eq!(moved.server_id, "4:abc");
        assert_eq!(moved.subject.as_deref(), Some("状态变更测试"));
        assert_eq!(moved.body_text.as_deref(), Some("synthetic body"));
        assert_eq!(moved.attachments.len(), 1);
        assert_eq!(moved.attachments[0].id, att_id);
        assert_eq!(
            moved.attachments[0].local_path.as_deref(),
            Some(LOCAL_ATTACHMENT_PATH)
        );
    }

    #[test]
    fn delete_soft_without_deleted_folder_or_unparseable_server_id_deletes_local_row() {
        let env = setup("delete_soft_nodeleted", false);
        env.store.save_sync_key(env.inbox.id, "107").unwrap();
        let (id, _) = insert_message(&env, &env.inbox, "1:abc");
        let mock = MockTransport::new(vec![MockReply::Ok(mutation_response(
            "1",
            "108",
            vec![(MutationKind::Delete, "1:abc", "1")],
        ))]);
        let outcome = delete_message(&mock, &env.store, "1:abc", false).expect("soft delete");
        assert_eq!(outcome.new_server_id, None);
        assert_eq!(outcome.local_update, DeleteLocalUpdate::Deleted);
        assert!(env.store.get_message(id).unwrap().is_none());
        assert_eq!(
            env.store.get_sync_key(env.inbox.id).unwrap().as_deref(),
            Some("108")
        );

        // 有已删除文件夹，但消息 ServerId 不符合 `<src_folder>:<suffix>` 格式 → 删除源行。
        let env2 = setup("delete_soft_badid", true);
        env2.store.save_sync_key(env2.inbox.id, "107").unwrap();
        let (id2, _) = insert_message(&env2, &env2.inbox, "weird-id");
        let mock2 = MockTransport::new(vec![MockReply::Ok(mutation_response(
            "1",
            "108",
            vec![(MutationKind::Delete, "weird-id", "1")],
        ))]);
        let outcome2 = delete_message(&mock2, &env2.store, "weird-id", false).expect("soft delete");
        assert_eq!(outcome2.new_server_id, None);
        assert_eq!(outcome2.local_update, DeleteLocalUpdate::Deleted);
        assert!(env2.store.get_message(id2).unwrap().is_none());

        assert_eq!(
            derive_deleted_server_id("1", "1:abc", "4").as_deref(),
            Some("4:abc")
        );
        assert_eq!(derive_deleted_server_id("1", "1:", "4"), None);
        assert_eq!(derive_deleted_server_id("1", "5:abc", "4"), None);
        assert_eq!(derive_deleted_server_id("1", "weird", "4"), None);
    }

    #[test]
    fn delete_permanent_removes_local_row() {
        let env = setup("delete_permanent", true);
        env.store.save_sync_key(env.inbox.id, "107").unwrap();
        let (id, _) = insert_message(&env, &env.inbox, "1:abc");

        let mock = MockTransport::new(vec![MockReply::Ok(mutation_response(
            "1",
            "109",
            vec![(MutationKind::Delete, "1:abc", "1")],
        ))]);
        let outcome = delete_message(&mock, &env.store, "1:abc", true).expect("permanent delete");

        let requests = mock.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].0, "Sync");
        assert!(!requests[0].2);
        let root = decode_root(&requests[0].1);
        let collection = collection_of(&root);
        assert_eq!(
            text(collection, PAGE_AS, "DeletesAsMoves").as_deref(),
            Some("0")
        );
        let commands = collection
            .child_named(PAGE_AS, "Commands")
            .expect("Commands");
        let delete = commands.child_named(PAGE_AS, "Delete").expect("Delete");
        assert_eq!(text(delete, PAGE_AS, "ServerId").as_deref(), Some("1:abc"));

        assert!(outcome.permanent);
        assert_eq!(outcome.new_server_id, None);
        assert_eq!(outcome.local_update, DeleteLocalUpdate::Deleted);
        assert_eq!(outcome.sync_key.as_deref(), Some("109"));
        assert!(env.store.get_message(id).unwrap().is_none());
        assert_eq!(
            env.store.get_sync_key(env.inbox.id).unwrap().as_deref(),
            Some("109")
        );
    }

    #[test]
    fn delete_failure_leaves_local_db_unchanged() {
        let env = setup("delete_fail", true);
        env.store.save_sync_key(env.inbox.id, "107").unwrap();
        let (id, _) = insert_message(&env, &env.inbox, "1:abc");

        let mock = MockTransport::new(vec![MockReply::Ok(mutation_response(
            "1",
            "108",
            vec![(MutationKind::Delete, "1:abc", "2")],
        ))]);
        let err = delete_message(&mock, &env.store, "1:abc", false).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)), "{err:?}");
        assert!(err.to_string().contains("Status=2"), "{err}");
        assert_eq!(
            env.store.get_sync_key(env.inbox.id).unwrap().as_deref(),
            Some("107")
        );
        let unchanged = env.store.get_message(id).unwrap().unwrap();
        assert_eq!(unchanged.folder_id, env.inbox.id);
        assert_eq!(unchanged.server_id, "1:abc");
        assert_eq!(
            unchanged.attachments[0].local_path.as_deref(),
            Some(LOCAL_ATTACHMENT_PATH)
        );

        let mock = MockTransport::new(vec![MockReply::Ok(mutation_response(
            "2",
            "108",
            vec![(MutationKind::Delete, "1:abc", "1")],
        ))]);
        let err = delete_message(&mock, &env.store, "1:abc", true).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)), "{err:?}");
        assert!(err.to_string().contains("Status=2"), "{err}");
        assert_eq!(
            env.store.get_sync_key(env.inbox.id).unwrap().as_deref(),
            Some("107")
        );
        assert!(env.store.get_message(id).unwrap().is_some());

        let mock = MockTransport::new(vec![MockReply::Ok(mutation_response("1", "108", vec![]))]);
        let err = delete_message(&mock, &env.store, "1:abc", false).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)), "{err:?}");
        assert!(err.to_string().contains("no Delete result"), "{err}");
        assert!(env.store.get_message(id).unwrap().is_some());
    }

    #[test]
    fn delete_without_local_sync_key_fails_before_network() {
        let env = setup("delete_nokey", true);
        let (id, _) = insert_message(&env, &env.inbox, "1:abc");
        let mock = MockTransport::new(vec![]);
        let err = delete_message(&mock, &env.store, "1:abc", false).unwrap_err();
        assert!(matches!(err, Error::Config(_)), "{err:?}");
        assert!(err.to_string().contains("eas-cli sync"), "{err}");
        assert!(mock.requests().is_empty());
        assert!(env.store.get_message(id).unwrap().is_some());
    }

    #[test]
    fn mark_status_validation_checks_top_and_collection_explicitly() {
        // 顶层缺失 + Collection=1 成功。
        let env = setup("mark_top_missing", true);
        env.store.save_sync_key(env.inbox.id, "101").unwrap();
        let (_id, _) = insert_message(&env, &env.inbox, "1:abc");
        let mock = MockTransport::new(vec![MockReply::Ok(mutation_response_custom(
            None,
            Some("102"),
            Some("1"),
            vec![(MutationKind::Change, "1:abc", "1")],
        ))]);
        let outcome = mark_message(&mock, &env.store, "1:abc", true).expect("missing top ok");
        assert!(outcome.message.read);
        assert_eq!(
            env.store.get_sync_key(env.inbox.id).unwrap().as_deref(),
            Some("102")
        );

        // 顶层 Status=2 + Collection Status=1：必须失败且不改本地 DB。
        let env = setup("mark_top_error", true);
        env.store.save_sync_key(env.inbox.id, "101").unwrap();
        let (id, _) = insert_message(&env, &env.inbox, "1:abc");
        let mock = MockTransport::new(vec![MockReply::Ok(mutation_response_custom(
            Some("2"),
            Some("102"),
            Some("1"),
            vec![(MutationKind::Change, "1:abc", "1")],
        ))]);
        let err = mark_message(&mock, &env.store, "1:abc", true).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)), "{err:?}");
        assert!(err.to_string().contains("Status=2"), "{err}");
        assert_eq!(
            env.store.get_sync_key(env.inbox.id).unwrap().as_deref(),
            Some("101")
        );
        assert!(!env.store.get_message(id).unwrap().unwrap().read);

        // 顶层 Status=1 + Collection Status=2：必须失败且不改本地 DB。
        let env = setup("mark_collection_error", true);
        env.store.save_sync_key(env.inbox.id, "101").unwrap();
        let (id, _) = insert_message(&env, &env.inbox, "1:abc");
        let mock = MockTransport::new(vec![MockReply::Ok(mutation_response_custom(
            Some("1"),
            Some("102"),
            Some("2"),
            vec![(MutationKind::Change, "1:abc", "1")],
        ))]);
        let err = mark_message(&mock, &env.store, "1:abc", true).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)), "{err:?}");
        assert!(err.to_string().contains("Status=2"), "{err}");
        assert_eq!(
            env.store.get_sync_key(env.inbox.id).unwrap().as_deref(),
            Some("101")
        );
        assert!(!env.store.get_message(id).unwrap().unwrap().read);

        // 删除同样校验：顶层 Status=2 + Collection=1 不改本地 DB。
        let env = setup("delete_top_error", true);
        env.store.save_sync_key(env.inbox.id, "107").unwrap();
        let (id, _) = insert_message(&env, &env.inbox, "1:abc");
        let mock = MockTransport::new(vec![MockReply::Ok(mutation_response_custom(
            Some("2"),
            Some("108"),
            Some("1"),
            vec![(MutationKind::Delete, "1:abc", "1")],
        ))]);
        let err = delete_message(&mock, &env.store, "1:abc", false).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)), "{err:?}");
        assert!(err.to_string().contains("Status=2"), "{err}");
        assert_eq!(
            env.store.get_sync_key(env.inbox.id).unwrap().as_deref(),
            Some("107")
        );
        let unchanged = env.store.get_message(id).unwrap().unwrap();
        assert_eq!(unchanged.folder_id, env.inbox.id);
        assert_eq!(unchanged.server_id, "1:abc");
    }

    #[test]
    fn mutation_missing_or_empty_sync_key_is_protocol_error_and_db_unchanged() {
        for sync_key in [None, Some(""), Some("   ")] {
            let env = setup("mark_missing_key_resp", true);
            env.store.save_sync_key(env.inbox.id, "101").unwrap();
            let (id, _) = insert_message(&env, &env.inbox, "1:abc");
            let mock = MockTransport::new(vec![MockReply::Ok(mutation_response_custom(
                None,
                sync_key,
                Some("1"),
                vec![(MutationKind::Change, "1:abc", "1")],
            ))]);
            let err = mark_message(&mock, &env.store, "1:abc", true).unwrap_err();
            assert!(matches!(err, Error::Protocol(_)), "{err:?}");
            assert!(err.to_string().contains("SyncKey"), "{err}");
            assert_eq!(
                env.store.get_sync_key(env.inbox.id).unwrap().as_deref(),
                Some("101")
            );
            assert!(!env.store.get_message(id).unwrap().unwrap().read);
        }

        let env = setup("delete_missing_key_resp", true);
        env.store.save_sync_key(env.inbox.id, "107").unwrap();
        let (id, _) = insert_message(&env, &env.inbox, "1:abc");
        let mock = MockTransport::new(vec![MockReply::Ok(mutation_response_custom(
            None,
            None,
            Some("1"),
            vec![(MutationKind::Delete, "1:abc", "1")],
        ))]);
        let err = delete_message(&mock, &env.store, "1:abc", false).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)), "{err:?}");
        assert!(err.to_string().contains("SyncKey"), "{err}");
        assert_eq!(
            env.store.get_sync_key(env.inbox.id).unwrap().as_deref(),
            Some("107")
        );
        let unchanged = env.store.get_message(id).unwrap().unwrap();
        assert_eq!(unchanged.folder_id, env.inbox.id);
        assert_eq!(unchanged.server_id, "1:abc");
    }

    #[test]
    fn network_and_malformed_protocol_errors_leave_db_unchanged() {
        let env = setup("network_err", true);
        env.store.save_sync_key(env.inbox.id, "101").unwrap();
        let (id, att_id) = insert_message(&env, &env.inbox, "1:abc");

        let mock = MockTransport::new(vec![MockReply::Err("connection reset".to_string())]);
        let err = mark_message(&mock, &env.store, "1:abc", true).unwrap_err();
        assert!(matches!(err, Error::Network(_)), "{err:?}");
        assert_eq!(
            env.store.get_sync_key(env.inbox.id).unwrap().as_deref(),
            Some("101")
        );
        assert!(!env.store.get_message(id).unwrap().unwrap().read);

        let mock = MockTransport::new(vec![MockReply::Err("connection reset".to_string())]);
        let err = move_message(&mock, &env.store, "1:abc", "垃圾邮件").unwrap_err();
        assert!(matches!(err, Error::Network(_)), "{err:?}");
        let unchanged = env.store.get_message(id).unwrap().unwrap();
        assert_eq!(unchanged.folder_id, env.inbox.id);
        assert_eq!(unchanged.server_id, "1:abc");
        assert_eq!(unchanged.attachments[0].id, att_id);
        assert_eq!(
            unchanged.attachments[0].local_path.as_deref(),
            Some(LOCAL_ATTACHMENT_PATH)
        );

        let mock = MockTransport::new(vec![MockReply::Err("connection reset".to_string())]);
        let err = delete_message(&mock, &env.store, "1:abc", false).unwrap_err();
        assert!(matches!(err, Error::Network(_)), "{err:?}");
        assert_eq!(
            env.store.get_sync_key(env.inbox.id).unwrap().as_deref(),
            Some("101")
        );
        assert!(env.store.get_message(id).unwrap().is_some());

        // 响应不是合法 WBXML → Protocol 错误，同样不得改动本地 DB / SyncKey。
        let mock = MockTransport::new(vec![MockReply::Ok(b"not wbxml".to_vec())]);
        let err = mark_message(&mock, &env.store, "1:abc", true).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)), "{err:?}");
        assert_eq!(
            env.store.get_sync_key(env.inbox.id).unwrap().as_deref(),
            Some("101")
        );
        assert!(!env.store.get_message(id).unwrap().unwrap().read);

        let mock = MockTransport::new(vec![MockReply::Ok(b"not wbxml".to_vec())]);
        let err = delete_message(&mock, &env.store, "1:abc", false).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)), "{err:?}");
        assert_eq!(
            env.store.get_sync_key(env.inbox.id).unwrap().as_deref(),
            Some("101")
        );
        assert!(env.store.get_message(id).unwrap().is_some());

        let mock = MockTransport::new(vec![MockReply::Ok(b"not wbxml".to_vec())]);
        let err = move_message(&mock, &env.store, "1:abc", "垃圾邮件").unwrap_err();
        assert!(matches!(err, Error::Protocol(_)), "{err:?}");
        let unchanged = env.store.get_message(id).unwrap().unwrap();
        assert_eq!(unchanged.folder_id, env.inbox.id);
        assert_eq!(unchanged.server_id, "1:abc");
    }

    #[test]
    fn soft_delete_from_deleted_folder_removes_local_row() {
        let env = setup("delete_from_deleted", true);
        let deleted = env.deleted.clone().expect("deleted folder");
        env.store.save_sync_key(deleted.id, "107").unwrap();
        let (id, _) = insert_message(&env, &deleted, "4:abc");

        let mock = MockTransport::new(vec![MockReply::Ok(mutation_response(
            "1",
            "108",
            vec![(MutationKind::Delete, "4:abc", "1")],
        ))]);
        let outcome = delete_message(&mock, &env.store, "4:abc", false)
            .expect("soft delete from deleted folder");

        let requests = mock.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].0, "Sync");
        assert!(!requests[0].2);
        let root = decode_root(&requests[0].1);
        let collection = collection_of(&root);
        assert_eq!(text(collection, PAGE_AS, "SyncKey").as_deref(), Some("107"));
        assert_eq!(
            text(collection, PAGE_AS, "CollectionId").as_deref(),
            Some("4")
        );
        assert_eq!(
            text(collection, PAGE_AS, "DeletesAsMoves").as_deref(),
            Some("1")
        );
        let commands = collection
            .child_named(PAGE_AS, "Commands")
            .expect("Commands");
        let delete = commands.child_named(PAGE_AS, "Delete").expect("Delete");
        assert_eq!(text(delete, PAGE_AS, "ServerId").as_deref(), Some("4:abc"));

        // 源已是已删除文件夹：不能 no-op relocate，按删除处理且本地不残留。
        assert!(!outcome.permanent);
        assert_eq!(outcome.new_server_id, None);
        assert_eq!(outcome.local_update, DeleteLocalUpdate::Deleted);
        assert_eq!(outcome.sync_key.as_deref(), Some("108"));
        assert!(env.store.get_message(id).unwrap().is_none());
        assert_eq!(
            env.store.get_sync_key(deleted.id).unwrap().as_deref(),
            Some("108")
        );
    }

    #[test]
    fn prepare_functions_validate_locally_without_network() {
        let env = setup("prepare_local", true);
        let (id, _) = insert_message(&env, &env.inbox, "1:abc");

        let identity = test_identity_for_ref(&env.store, "1:abc").unwrap();
        let err = prepare_mark(&env.store, &identity, true).unwrap_err();
        assert!(matches!(err, Error::Config(_)), "{err:?}");
        assert!(err.to_string().contains("eas-cli sync"), "{err}");

        let err = prepare_delete(
            &env.store,
            &test_identity_for_ref(&env.store, &id.to_string()).unwrap(),
            false,
        )
        .unwrap_err();
        assert!(matches!(err, Error::Config(_)), "{err:?}");

        let err = prepare_move(&env.store, &identity, "不存在").unwrap_err();
        assert!(matches!(err, Error::Config(_)), "{err:?}");

        let err = prepare_move(&env.store, &identity, "CONTACTS").unwrap_err();
        assert!(matches!(err, Error::InvalidInput(_)), "{err:?}");

        let missing = MessageIdentity {
            account_id: env.inbox.account_id,
            folder_id: env.inbox.id,
            message_id: i64::MAX,
            server_id: "missing-id".to_string(),
        };
        let err = prepare_mark(&env.store, &missing, true).unwrap_err();
        assert!(matches!(err, Error::Config(_)), "{err:?}");
    }

    #[test]
    fn execute_after_message_disappeared_errors_without_updating_sync_key() {
        let env = setup("execute_gone", true);
        env.store.save_sync_key(env.inbox.id, "101").unwrap();
        let (id, _) = insert_message(&env, &env.inbox, "1:abc");
        let identity = test_identity_for_ref(&env.store, "1:abc").unwrap();
        let prepared_mark = prepare_mark(&env.store, &identity, true).unwrap();
        let prepared_move = prepare_move(&env.store, &identity, "垃圾邮件").unwrap();
        let prepared_delete = prepare_delete(&env.store, &identity, false).unwrap();

        env.store
            .apply_sync_page(
                env.inbox.id,
                Some("200"),
                &[],
                &[],
                &["1:abc".to_string()],
                "2026-12-20T10:01:00.000Z",
            )
            .unwrap();
        assert!(env.store.get_message(id).unwrap().is_none());

        let mock_mark = MockTransport::new(vec![MockReply::Ok(mutation_response(
            "1",
            "201",
            vec![(MutationKind::Change, "1:abc", "1")],
        ))]);
        let err = execute_mark(&mock_mark, &env.store, prepared_mark).unwrap_err();
        assert!(matches!(err, Error::Config(_)), "{err:?}");
        assert_eq!(
            env.store.get_sync_key(env.inbox.id).unwrap().as_deref(),
            Some("200")
        );

        let mock_move = MockTransport::new(vec![MockReply::Ok(move_response(
            "1:abc",
            "3",
            Some("5:abc"),
        ))]);
        let err = execute_move(&mock_move, &env.store, prepared_move).unwrap_err();
        assert!(matches!(err, Error::Config(_)), "{err:?}");
        assert_eq!(mock_move.requests().len(), 1);

        let mock_delete = MockTransport::new(vec![MockReply::Ok(mutation_response(
            "1",
            "202",
            vec![(MutationKind::Delete, "1:abc", "1")],
        ))]);
        let err = execute_delete(&mock_delete, &env.store, prepared_delete).unwrap_err();
        assert!(matches!(err, Error::Config(_)), "{err:?}");
        assert_eq!(
            env.store.get_sync_key(env.inbox.id).unwrap().as_deref(),
            Some("200")
        );
        assert!(env.store.get_message(id).unwrap().is_none());
    }

    #[test]
    fn stale_identity_after_same_account_id_reuse_is_rejected_everywhere() {
        let env = setup("reuse_same_account", true);
        env.store.save_sync_key(env.inbox.id, "101").unwrap();
        let (id_a, _) = insert_message(&env, &env.inbox, "1:a");
        let expected_a = test_identity_for_ref(&env.store, "1:a").unwrap();
        let prepared_mark = prepare_mark(&env.store, &expected_a, true).unwrap();
        let prepared_move = prepare_move(&env.store, &expected_a, "垃圾邮件").unwrap();
        let prepared_soft_delete = prepare_delete(&env.store, &expected_a, false).unwrap();
        let prepared_hard_delete = prepare_delete(&env.store, &expected_a, true).unwrap();

        // 同步删除 A，再插入 B（server_id 不同）；SQLite 复用 message.id。
        env.store
            .apply_sync_page(
                env.inbox.id,
                None,
                &[],
                &[],
                &["1:a".to_string()],
                "2026-12-20T10:01:00.000Z",
            )
            .unwrap();
        let mut replacement = sample_message("1:b");
        replacement.subject = Some("Replacement B".to_string());
        replacement.body_text = Some("replacement body".to_string());
        replacement.attachments[0].file_reference = "1:b:1".to_string();
        env.store
            .apply_sync_page(
                env.inbox.id,
                Some("200"),
                &[replacement],
                &[],
                &[],
                "2026-12-20T10:02:00.000Z",
            )
            .unwrap();
        let b = env.store.get_message_by_ref("1:b").unwrap();
        let MessageLookup::Found(b) = b else {
            panic!("replacement should exist");
        };
        assert_eq!(
            b.id, id_a,
            "id must be reused for this test to be meaningful"
        );

        let mock_mark = MockTransport::new(vec![MockReply::Ok(mutation_response(
            "1",
            "201",
            vec![(MutationKind::Change, "1:a", "1")],
        ))]);
        let err = execute_mark(&mock_mark, &env.store, prepared_mark).unwrap_err();
        assert!(matches!(err, Error::Config(_)), "{err:?}");
        assert!(!err.to_string().contains("1:b"), "{err}");
        assert!(!err.to_string().contains("Replacement B"), "{err}");

        let mock_move =
            MockTransport::new(vec![MockReply::Ok(move_response("1:a", "3", Some("5:a")))]);
        let err = execute_move(&mock_move, &env.store, prepared_move).unwrap_err();
        assert!(matches!(err, Error::Config(_)), "{err:?}");

        let mock_delete = MockTransport::new(vec![MockReply::Ok(mutation_response(
            "1",
            "202",
            vec![(MutationKind::Delete, "1:a", "1")],
        ))]);
        let err = execute_delete(&mock_delete, &env.store, prepared_soft_delete).unwrap_err();
        assert!(matches!(err, Error::Config(_)), "{err:?}");

        let mock_delete = MockTransport::new(vec![MockReply::Ok(mutation_response(
            "1",
            "203",
            vec![(MutationKind::Delete, "1:a", "1")],
        ))]);
        let err = execute_delete(&mock_delete, &env.store, prepared_hard_delete).unwrap_err();
        assert!(matches!(err, Error::Config(_)), "{err:?}");

        // 用旧身份重新 prepare 也在本地直接失败。
        let err = prepare_mark(&env.store, &expected_a, true).unwrap_err();
        assert!(matches!(err, Error::Config(_)), "{err:?}");
        let err = prepare_move(&env.store, &expected_a, "垃圾邮件").unwrap_err();
        assert!(matches!(err, Error::Config(_)), "{err:?}");
        let err = prepare_delete(&env.store, &expected_a, false).unwrap_err();
        assert!(matches!(err, Error::Config(_)), "{err:?}");

        let untouched = env.store.get_message(id_a).unwrap().unwrap();
        assert_eq!(untouched.server_id, "1:b");
        assert_eq!(untouched.subject.as_deref(), Some("Replacement B"));
        assert_eq!(untouched.body_text.as_deref(), Some("replacement body"));
        assert!(!untouched.read);
        assert_eq!(untouched.folder_id, env.inbox.id);
        assert_eq!(
            env.store.get_sync_key(env.inbox.id).unwrap().as_deref(),
            Some("200")
        );

        // B 的完整身份仍可正常 mark。
        let expected_b = MessageIdentity::new(env.inbox.account_id, &untouched);
        let prepared_b = prepare_mark(&env.store, &expected_b, true).unwrap();
        let mock_b = MockTransport::new(vec![MockReply::Ok(mutation_response(
            "1",
            "204",
            vec![(MutationKind::Change, "1:b", "1")],
        ))]);
        let outcome = execute_mark(&mock_b, &env.store, prepared_b).unwrap();
        assert!(outcome.message.read);
        assert_eq!(outcome.sync_key.as_deref(), Some("204"));
        assert!(env.store.get_message(id_a).unwrap().unwrap().read);
    }

    #[test]
    fn cross_account_id_reuse_cannot_access_or_leak_other_account_message() {
        let env = setup("reuse_cross_account", true);
        env.store.save_sync_key(env.inbox.id, "101").unwrap();
        let (id_a, _) = insert_message(&env, &env.inbox, "1:a");
        let expected_a = test_identity_for_ref(&env.store, "1:a").unwrap();
        let prepared_mark = prepare_mark(&env.store, &expected_a, true).unwrap();
        let prepared_move = prepare_move(&env.store, &expected_a, "垃圾邮件").unwrap();
        let prepared_delete = prepare_delete(&env.store, &expected_a, true).unwrap();

        env.store
            .apply_sync_page(
                env.inbox.id,
                None,
                &[],
                &[],
                &["1:a".to_string()],
                "2026-12-20T10:01:00.000Z",
            )
            .unwrap();
        let (account2, inbox2) = setup_second_inbox(&env.store);
        let mut b = sample_message("1:a");
        b.subject = Some("Sensitive B".to_string());
        b.body_text = Some("secret body".to_string());
        env.store
            .apply_sync_page(
                inbox2.id,
                Some("300"),
                &[b],
                &[],
                &[],
                "2026-12-20T10:02:00.000Z",
            )
            .unwrap();
        let MessageLookup::Found(b) = env
            .store
            .get_message_by_ref_for_account(account2, "1:a")
            .unwrap()
        else {
            panic!("account 2 message should exist");
        };
        assert_eq!(b.id, id_a, "second account should reuse the deleted id");
        assert_eq!(b.folder_id, inbox2.id);

        let mock_mark = MockTransport::new(vec![MockReply::Ok(mutation_response(
            "1",
            "301",
            vec![(MutationKind::Change, "1:a", "1")],
        ))]);
        let err = execute_mark(&mock_mark, &env.store, prepared_mark).unwrap_err();
        assert!(matches!(err, Error::Config(_)), "{err:?}");
        assert!(!err.to_string().contains("bob@example.com"), "{err}");
        assert!(!err.to_string().contains("Sensitive B"), "{err}");
        assert!(!err.to_string().contains("secret body"), "{err}");

        let mock_move =
            MockTransport::new(vec![MockReply::Ok(move_response("1:a", "3", Some("5:a")))]);
        let err = execute_move(&mock_move, &env.store, prepared_move).unwrap_err();
        assert!(matches!(err, Error::Config(_)), "{err:?}");
        assert!(!err.to_string().contains("Sensitive B"), "{err}");

        let mock_delete = MockTransport::new(vec![MockReply::Ok(mutation_response(
            "1",
            "302",
            vec![(MutationKind::Delete, "1:a", "1")],
        ))]);
        let err = execute_delete(&mock_delete, &env.store, prepared_delete).unwrap_err();
        assert!(matches!(err, Error::Config(_)), "{err:?}");

        let err = prepare_mark(&env.store, &expected_a, true).unwrap_err();
        assert!(matches!(err, Error::Config(_)), "{err:?}");
        let err = prepare_move(&env.store, &expected_a, "垃圾邮件").unwrap_err();
        assert!(matches!(err, Error::Config(_)), "{err:?}");
        let err = prepare_delete(&env.store, &expected_a, false).unwrap_err();
        assert!(matches!(err, Error::Config(_)), "{err:?}");

        let untouched = env
            .store
            .get_message_exact(&MessageIdentity::new(account2, &b))
            .unwrap()
            .unwrap();
        assert_eq!(untouched.subject.as_deref(), Some("Sensitive B"));
        assert_eq!(untouched.body_text.as_deref(), Some("secret body"));
        assert!(!untouched.read);
        assert_eq!(untouched.folder_id, inbox2.id);
        assert_eq!(untouched.server_id, "1:a");
        assert_eq!(
            env.store.get_sync_key(inbox2.id).unwrap().as_deref(),
            Some("300")
        );
        assert_eq!(
            env.store.get_sync_key(env.inbox.id).unwrap().as_deref(),
            Some("101")
        );

        // 账号 2 自己解析出的身份可正常操作。
        let expected_b = MessageIdentity::new(account2, &untouched);
        let prepared_b = prepare_mark(&env.store, &expected_b, true).unwrap();
        let mock_b = MockTransport::new(vec![MockReply::Ok(mutation_response(
            "1",
            "303",
            vec![(MutationKind::Change, "1:a", "1")],
        ))]);
        let outcome = execute_mark(&mock_b, &env.store, prepared_b).unwrap();
        assert!(outcome.message.read);
        assert_eq!(outcome.sync_key.as_deref(), Some("303"));
        assert!(
            env.store
                .get_message_exact(&expected_b)
                .unwrap()
                .unwrap()
                .read
        );
    }
}
