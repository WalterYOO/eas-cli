//! 本地 SQLite 存储层（DESIGN.md §5.1）。
//!
//! - 默认数据库 `~/Library/Application Support/eas-cli/eas.db`（[`default_db_path`]）；
//!   测试必须显式传临时路径给 [`Store::open`]，不触碰真实 DB。
//! - `message.to_addrs` / `message.cc_addrs` 以 JSON 字符串数组形式存储（`["a@b","c@d"]`），
//!   读出时解析回 `Vec<String>`。
//! - 时间统一存 ISO-8601 UTC 文本；`received_at` 保留服务器 `DateReceived` 原文。
//! - 附件集合以最新同步为准：upsert message 时先删旧附件再插入（按 `file_reference` 去重，
//!   并尽量保留已有 `local_path`）。

pub mod cert_cache;
pub mod schema;

pub use cert_cache::CertCacheMeta;

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;

use rusqlite::types::Value;
use rusqlite::{params, params_from_iter, Connection, OptionalExtension, Row};
use serde::Serialize;

use crate::eas::models::{folder_type_name, Folder, PresentFields};
use crate::error::{Error, Result};

pub use schema::{default_attachments_dir, default_db_path};

/// `message.body_state` 取值。
pub const BODY_STATE_MISSING: &str = "missing";
pub const BODY_STATE_PARTIAL: &str = "partial";
pub const BODY_STATE_FULL: &str = "full";
/// `draft import` 的持久 sentinel：edit/send 始终拒绝；Sync/read/reply 可更新正文等字段但不清除。
pub const BODY_STATE_IMPORT_INCOMPLETE: &str = "import-incomplete";

/// 统一的“非空白 HTML”判定：与 `body_text` / `choose_body` 的 trim 判空语义一致。
/// 仅含空白的 HTML（例如 `"   "`）视为没有可用正文。
pub(crate) fn is_non_whitespace_html(html: &str) -> bool {
    !html.trim().is_empty()
}

/// HTML 缓存写入结果：区分“身份不匹配”“输入为空白未更新”和“已更新”。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HtmlUpdateOutcome {
    /// 完整身份匹配，已按合并语义写入（已有 `full` 时不降级）。
    Updated,
    /// 完整身份匹配，但输入 HTML 为空/仅空白，未更新任何列。
    SkippedBlank,
    /// 消息不存在或完整身份（账号/文件夹/ServerId）已变化，未更新。
    NotFound,
}

/// 当前 UTC 时间，ISO-8601 秒精度（`2026-12-22T08:00:00Z`）。
pub fn now_utc_iso() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Account {
    pub id: i64,
    pub email: String,
    pub server: String,
    pub device_id: String,
    pub device_type: String,
    pub created_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StoredFolder {
    pub id: i64,
    pub account_id: i64,
    pub server_id: String,
    pub parent_id: String,
    pub name: String,
    pub folder_type: u8,
    pub last_sync: Option<String>,
}

impl StoredFolder {
    pub fn type_name(&self) -> String {
        folder_type_name(self.folder_type)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StoredAttachment {
    pub id: i64,
    pub display_name: Option<String>,
    pub file_reference: String,
    pub size: Option<u32>,
    pub is_inline: bool,
    pub content_id: Option<String>,
    pub local_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StoredMessage {
    pub id: i64,
    pub folder_id: i64,
    pub server_id: String,
    pub subject: Option<String>,
    pub from_addr: Option<String>,
    pub to_addrs: Vec<String>,
    pub cc_addrs: Vec<String>,
    pub received_at: Option<String>,
    pub read: bool,
    pub importance: u8,
    pub message_class: Option<String>,
    pub body_text: Option<String>,
    pub body_state: String,
    /// 缓存的原始 HTML 正文；不在 `StoredMessage` 通用 JSON 中序列化（避免
    /// `list --json` / `search --json` 被大体积 HTML 膨胀），仅由 `read` 输出显式包含。
    #[serde(skip_serializing)]
    pub body_html: Option<String>,
    /// HTML 正文状态：missing / partial / full（与 `body_state` 取值一致）。
    pub html_state: String,
    /// 正文是否为原生 HTML（CLI 创建/编辑草稿时记录；外部草稿按 Fetch Type 1/2 比较补全）。
    pub body_is_html: bool,
    /// 该邮件自身 Message-ID（canonical `<...>`；schema v4，按需 MIME Fetch 后缓存）。
    /// 不在 `list/search/show` JSON 中序列化。
    #[serde(skip_serializing)]
    pub internet_message_id: Option<String>,
    /// 该邮件自身 In-Reply-To 头（canonical `<...>`）；草稿行上为草稿/发信自己的线程头。
    #[serde(skip_serializing)]
    pub in_reply_to: Option<String>,
    /// 该邮件自身 References 头（canonical 空格分隔 `<...>` 列表）；草稿行上为发信自己的线程头。
    #[serde(skip_serializing)]
    pub references_header: Option<String>,
    /// 该邮件自身 Reply-To 头的唯一裸 addr-spec。
    #[serde(skip_serializing)]
    pub reply_to_addr: Option<String>,
    pub has_attachments: bool,
    pub smime: Option<String>,
    pub attachments: Vec<StoredAttachment>,
}

impl StoredMessage {
    /// 把 `references_header` 按空白拆成 token 列表（无则为空数组）。
    pub fn references_tokens(&self) -> Vec<String> {
        self.references_header
            .as_deref()
            .map(|value| {
                value
                    .split_whitespace()
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    }
}

/// 单个文件夹的本地消息计数（`folders` 子命令与统计使用）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct FolderStats {
    pub total: u32,
    pub unread: u32,
}

/// 本地搜索结果：消息字段与 `list` 一致，额外附带所在文件夹信息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SearchResult {
    #[serde(flatten)]
    pub message: StoredMessage,
    pub folder_server_id: String,
    pub folder_name: String,
}

/// 带文件夹内顺序序号（1 = 最新）的列表项；JSON 输出时与原消息字段平铺。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SeqMessage {
    pub seq: u32,
    #[serde(flatten)]
    pub message: StoredMessage,
}

/// 已解析消息的完整本地身份：状态变更与正文/附件写入必须同时匹配全部字段，
/// 避免 SQLite 复用 `INTEGER PRIMARY KEY` 后误改另一账号的新行。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageIdentity {
    pub account_id: i64,
    pub folder_id: i64,
    pub message_id: i64,
    pub server_id: String,
}

impl MessageIdentity {
    pub fn new(account_id: i64, message: &StoredMessage) -> Self {
        Self {
            account_id,
            folder_id: message.folder_id,
            message_id: message.id,
            server_id: message.server_id.clone(),
        }
    }
}

/// [`Store::get_message_by_ref`] 的查找结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MessageLookup {
    Found(Box<StoredMessage>),
    NotFound,
    /// ServerId 前缀匹配到多条消息。
    Ambiguous(Vec<StoredMessage>),
}

/// [`Store::relocate_message`] 的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RelocateOutcome {
    /// 源消息行已原地更新 `folder_id` / `server_id`（本地 id、正文与附件不变）。
    Moved,
    /// 目标文件夹已存在相同 `(folder_id, new_server_id)` 的消息行：
    /// 保留目标行、删除源行（目标行及其附件/`local_path` 优先）。
    Merged { target_message_id: i64 },
}

/// [`Store::apply_delete_local_update`] 的结果（与 SyncKey 保存同事务提交）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeleteLocalOutcome {
    /// 软删除后本地行已移动到已删除文件夹（保留附件/正文/`local_path`）。
    Relocated {
        folder_id: i64,
        new_server_id: String,
    },
    /// 已删除文件夹中已存在同 ServerId 行：保留目标行，删除源行。
    Merged {
        kept_message_id: i64,
        new_server_id: String,
    },
    /// 已从本地删除源行（永久删除，或无法推导/缺少已删除文件夹时的软删除）。
    Deleted,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewAttachment {
    pub display_name: Option<String>,
    pub file_reference: String,
    pub size: Option<u32>,
    pub is_inline: bool,
    pub content_id: Option<String>,
}

/// 写入/更新一条消息的输入。
///
/// `present` 标记本次输入显式提供的字段：新行缺失字段使用结构体中的默认值；
/// 已有行只更新 present 为 true 的字段，避免 Sync `Change` 的局部字段覆盖本地数据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewMessage {
    pub server_id: String,
    pub subject: Option<String>,
    pub from_addr: Option<String>,
    pub to_addrs: Vec<String>,
    pub cc_addrs: Vec<String>,
    pub received_at: Option<String>,
    pub read: bool,
    pub importance: u8,
    pub message_class: Option<String>,
    pub body_text: Option<String>,
    pub body_state: String,
    pub has_attachments: bool,
    pub smime: Option<String>,
    pub attachments: Vec<NewAttachment>,
    pub present: PresentFields,
}

impl Default for NewMessage {
    fn default() -> Self {
        Self {
            server_id: String::new(),
            subject: None,
            from_addr: None,
            to_addrs: Vec::new(),
            cc_addrs: Vec::new(),
            received_at: None,
            read: false,
            importance: 1,
            message_class: None,
            body_text: None,
            body_state: BODY_STATE_MISSING.to_string(),
            has_attachments: false,
            smime: None,
            attachments: Vec::new(),
            present: PresentFields::all(),
        }
    }
}

pub struct Store {
    conn: Connection,
    #[cfg(test)]
    test_fail_get_message_by_server_id_countdown: std::cell::Cell<u32>,
    #[cfg(test)]
    test_fail_get_sync_key_countdown: std::cell::Cell<u32>,
}

impl Store {
    /// 测试辅助：执行任意 SQL（如注入 SQLite trigger 模拟本地写入失败）。
    #[cfg(test)]
    pub(crate) fn execute_batch_for_test(&self, sql: &str) -> Result<()> {
        self.conn
            .execute_batch(sql)
            .map_err(|err| Error::Db(format!("test SQL failed: {err}")))
    }

    /// 测试辅助：让第 `successful_calls + 1` 次 `get_message_by_server_id` 返回 Err。
    #[cfg(test)]
    pub(crate) fn fail_get_message_by_server_id_after(&self, successful_calls: u32) {
        self.test_fail_get_message_by_server_id_countdown
            .set(successful_calls);
    }

    /// 测试辅助：让第 `successful_calls + 1` 次 `get_sync_key` 返回 Err。
    #[cfg(test)]
    pub(crate) fn fail_get_sync_key_after(&self, successful_calls: u32) {
        self.test_fail_get_sync_key_countdown.set(successful_calls);
    }

    /// 打开（必要时创建父目录与 schema）指定路径的 SQLite 数据库。
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent).map_err(|err| {
                Error::Db(format!(
                    "failed to create database directory {}: {err}",
                    parent.display()
                ))
            })?;
        }
        let conn = Connection::open(path).map_err(|err| {
            Error::Db(format!("failed to open database {}: {err}", path.display()))
        })?;
        schema::init(&conn).map_err(|err| match err {
            Error::Db(message) => Error::Db(format!("database {}: {message}", path.display())),
            other => other,
        })?;
        Ok(Self {
            conn,
            #[cfg(test)]
            test_fail_get_message_by_server_id_countdown: std::cell::Cell::new(u32::MAX),
            #[cfg(test)]
            test_fail_get_sync_key_countdown: std::cell::Cell::new(u32::MAX),
        })
    }

    // ---- account ----

    /// 按 email upsert 账号，返回本地 account id（保留已有 id 与 created_at）。
    pub fn upsert_account(
        &self,
        email: &str,
        server: &str,
        device_id: &str,
        device_type: &str,
    ) -> Result<i64> {
        let now = now_utc_iso();
        self.conn.execute(
            "INSERT INTO account (email, server, device_id, device_type, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(email) DO UPDATE SET
                 server = excluded.server,
                 device_id = excluded.device_id,
                 device_type = excluded.device_type",
            params![email.trim(), server.trim(), device_id, device_type, now],
        )?;
        let id: i64 = self.conn.query_row(
            "SELECT id FROM account WHERE email = ?1",
            params![email.trim()],
            |row| row.get(0),
        )?;
        Ok(id)
    }

    pub fn account_by_email(&self, email: &str) -> Result<Option<Account>> {
        let account = self
            .conn
            .query_row(
                "SELECT id, email, server, device_id, device_type, created_at
                 FROM account WHERE email = ?1",
                params![email.trim()],
                |row| {
                    Ok(Account {
                        id: row.get(0)?,
                        email: row.get(1)?,
                        server: row.get(2)?,
                        device_id: row.get(3)?,
                        device_type: row.get(4)?,
                        created_at: row.get(5)?,
                    })
                },
            )
            .optional()?;
        Ok(account)
    }

    // ---- folder ----

    /// 按 `(account_id, server_id)` upsert 文件夹（保留本地 id 与 last_sync），
    /// 返回该账号当前全部文件夹。
    pub fn upsert_folders(&self, account_id: i64, folders: &[Folder]) -> Result<Vec<StoredFolder>> {
        let tx = self.conn.unchecked_transaction()?;
        for folder in folders {
            tx.execute(
                "INSERT INTO folder (account_id, server_id, parent_id, name, type)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(account_id, server_id) DO UPDATE SET
                     parent_id = excluded.parent_id,
                     name = excluded.name,
                     type = excluded.type",
                params![
                    account_id,
                    folder.server_id,
                    folder.parent_id,
                    folder.display_name,
                    folder.folder_type
                ],
            )?;
        }
        tx.commit()?;
        self.list_folders(account_id)
    }

    pub fn list_folders(&self, account_id: i64) -> Result<Vec<StoredFolder>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, account_id, server_id, parent_id, name, type, last_sync
             FROM folder WHERE account_id = ?1 ORDER BY id ASC",
        )?;
        let rows = stmt.query_map(params![account_id], map_folder)?;
        let mut folders = Vec::new();
        for row in rows {
            folders.push(row?);
        }
        Ok(folders)
    }

    pub fn folder_by_id(&self, folder_id: i64) -> Result<Option<StoredFolder>> {
        let folder = self
            .conn
            .query_row(
                "SELECT id, account_id, server_id, parent_id, name, type, last_sync
                 FROM folder WHERE id = ?1",
                params![folder_id],
                map_folder,
            )
            .optional()?;
        Ok(folder)
    }

    #[cfg(test)]
    pub fn folder_by_server_id(
        &self,
        account_id: i64,
        server_id: &str,
    ) -> Result<Option<StoredFolder>> {
        let folder = self
            .conn
            .query_row(
                "SELECT id, account_id, server_id, parent_id, name, type, last_sync
                 FROM folder WHERE account_id = ?1 AND server_id = ?2",
                params![account_id, server_id],
                map_folder,
            )
            .optional()?;
        Ok(folder)
    }

    pub fn folder_by_type(&self, account_id: i64, folder_type: u8) -> Result<Option<StoredFolder>> {
        let folder = self
            .conn
            .query_row(
                "SELECT id, account_id, server_id, parent_id, name, type, last_sync
                 FROM folder WHERE account_id = ?1 AND type = ?2 ORDER BY id ASC LIMIT 1",
                params![account_id, folder_type],
                map_folder,
            )
            .optional()?;
        Ok(folder)
    }

    /// 按 server_id 或显示名（大小写不敏感）查找文件夹。优先精确 server_id。
    pub fn find_folder_by_name_or_id(
        &self,
        account_id: i64,
        query: &str,
    ) -> Result<Option<StoredFolder>> {
        let query = query.trim();
        if query.is_empty() {
            return Ok(None);
        }
        let folders = self.list_folders(account_id)?;
        if let Some(folder) = folders.iter().find(|f| f.server_id == query) {
            return Ok(Some(folder.clone()));
        }
        let needle = query.to_lowercase();
        if let Some(folder) = folders
            .iter()
            .find(|f| f.name.trim().to_lowercase() == needle)
        {
            return Ok(Some(folder.clone()));
        }
        if let Some(folder) = folders
            .iter()
            .find(|f| f.server_id.to_lowercase() == needle)
        {
            return Ok(Some(folder.clone()));
        }
        Ok(None)
    }

    pub fn update_folder_last_sync(&self, folder_id: i64, timestamp: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE folder SET last_sync = ?1 WHERE id = ?2",
            params![timestamp, folder_id],
        )?;
        Ok(())
    }

    /// 按 `folder.server_id` 统计该账号下每个文件夹的本地消息总数与未读数（`read=0`）。
    ///
    /// 没有消息的文件夹也返回 `total=0, unread=0`；账号无文件夹时返回空 map。
    pub fn folder_stats_by_server_id(
        &self,
        account_id: i64,
    ) -> Result<HashMap<String, FolderStats>> {
        let mut stmt = self.conn.prepare(
            "SELECT f.server_id, COUNT(m.id),
                    COALESCE(SUM(CASE WHEN m.read = 0 THEN 1 ELSE 0 END), 0)
             FROM folder f
             LEFT JOIN message m ON m.folder_id = f.id
             WHERE f.account_id = ?1
             GROUP BY f.server_id",
        )?;
        let rows = stmt.query_map(params![account_id], |row| {
            let server_id: String = row.get(0)?;
            let total: i64 = row.get(1)?;
            let unread: i64 = row.get(2)?;
            Ok((
                server_id,
                FolderStats {
                    total: u32::try_from(total.max(0)).unwrap_or(u32::MAX),
                    unread: u32::try_from(unread.max(0)).unwrap_or(u32::MAX),
                },
            ))
        })?;
        let mut stats = HashMap::new();
        for row in rows {
            let (server_id, value) = row?;
            stats.insert(server_id, value);
        }
        Ok(stats)
    }

    // ---- sync_state ----

    pub fn get_sync_key(&self, folder_id: i64) -> Result<Option<String>> {
        #[cfg(test)]
        {
            let remaining = self.test_fail_get_sync_key_countdown.get();
            if remaining == 0 {
                return Err(Error::Db(
                    "injected get_sync_key failure (test)".to_string(),
                ));
            }
            if remaining != u32::MAX {
                self.test_fail_get_sync_key_countdown.set(remaining - 1);
            }
        }
        let key = self
            .conn
            .query_row(
                "SELECT sync_key FROM sync_state WHERE folder_id = ?1",
                params![folder_id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(key)
    }

    pub fn save_sync_key(&self, folder_id: i64, sync_key: &str) -> Result<()> {
        save_sync_key_on(&self.conn, folder_id, sync_key, &now_utc_iso())
    }

    pub fn clear_sync_key(&self, folder_id: i64) -> Result<()> {
        self.conn.execute(
            "DELETE FROM sync_state WHERE folder_id = ?1",
            params![folder_id],
        )?;
        Ok(())
    }

    // ---- message ----

    /// 按 `(folder_id, server_id)` upsert 消息（幂等），并替换附件集合。返回本地 message id。
    #[cfg(test)]
    pub fn upsert_message(&self, folder_id: i64, message: &NewMessage) -> Result<i64> {
        let tx = self.conn.unchecked_transaction()?;
        let id = upsert_message_on(&tx, folder_id, message)?;
        tx.commit()?;
        Ok(id)
    }

    /// 在单个事务里应用一页 Sync：可选保存新 SyncKey → upsert adds/changes → delete → 更新 last_sync。
    ///
    /// 先写 SyncKey 与数据同事务提交，避免中断后状态不一致。
    pub fn apply_sync_page(
        &self,
        folder_id: i64,
        sync_key: Option<&str>,
        adds: &[NewMessage],
        changes: &[NewMessage],
        deletes: &[String],
        last_sync: &str,
    ) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        if let Some(key) = sync_key {
            save_sync_key_on(&tx, folder_id, key, last_sync)?;
        }
        for message in adds.iter().chain(changes.iter()) {
            upsert_message_on(&tx, folder_id, message)?;
        }
        for server_id in deletes {
            delete_message_on(&tx, folder_id, server_id)?;
        }
        tx.execute(
            "UPDATE folder SET last_sync = ?1 WHERE id = ?2",
            params![last_sync, folder_id],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// 按 `(folder_id, server_id)` 删除消息（附件级联删除）。返回删除行数。
    #[cfg(test)]
    pub fn delete_message(&self, folder_id: i64, server_id: &str) -> Result<usize> {
        delete_message_on(&self.conn, folder_id, server_id)
    }

    /// 原子保存草稿 SyncKey 并写入/更新一条本地草稿行（含 `body_is_html` 标记），
    /// 并在同一事务里写入草稿行的线程头（`in_reply_to` / `references_header`；`None` 保持 NULL）。
    ///
    /// upsert 语义与 [`Store::upsert_message`] 一致（按 `(folder_id, server_id)` 幂等）；
    /// 本地写入失败时事务整体回滚（含 SyncKey）。
    #[allow(clippy::too_many_arguments)]
    pub fn apply_draft_insert_with_headers(
        &self,
        folder_id: i64,
        sync_key: &str,
        message: &NewMessage,
        body_is_html: bool,
        body_html: Option<&str>,
        in_reply_to: Option<&str>,
        references_header: Option<&str>,
    ) -> Result<i64> {
        let tx = self.conn.unchecked_transaction()?;
        save_sync_key_on(&tx, folder_id, sync_key, &now_utc_iso())?;
        let message_id = upsert_message_on(&tx, folder_id, message)?;
        tx.execute(
            "UPDATE message SET body_is_html = ?1 WHERE id = ?2",
            params![if body_is_html { 1 } else { 0 }, message_id],
        )?;
        if let Some(html) = body_html.filter(|html| is_non_whitespace_html(html)) {
            tx.execute(
                "UPDATE message SET body_html = ?1, html_state = ?2 WHERE id = ?3",
                params![html, BODY_STATE_FULL, message_id],
            )?;
        }
        if in_reply_to.is_some() || references_header.is_some() {
            tx.execute(
                "UPDATE message SET in_reply_to = ?1, references_header = ?2 WHERE id = ?3",
                params![in_reply_to, references_header, message_id],
            )?;
        }
        tx.commit()?;
        Ok(message_id)
    }

    /// 写入按需 MIME Fetch 缓存的原邮件线程头（identity-check）。
    ///
    /// 仅当完整身份仍匹配时更新；消息消失/id 被复用返回 `false`（调用方报错不写）。
    pub fn update_message_threading_headers(
        &self,
        expected: &MessageIdentity,
        internet_message_id: &str,
        in_reply_to: Option<&str>,
        references_header: Option<&str>,
        reply_to_addr: Option<&str>,
    ) -> Result<bool> {
        let updated = self.conn.execute(
            "UPDATE message SET internet_message_id = ?1, in_reply_to = ?2,
                    references_header = ?3, reply_to_addr = ?4
             WHERE id = ?5 AND folder_id = ?6 AND server_id = ?7
               AND folder_id IN (SELECT id FROM folder WHERE account_id = ?8 AND id = ?6)",
            params![
                internet_message_id,
                in_reply_to,
                references_header,
                reply_to_addr,
                expected.message_id,
                expected.folder_id,
                expected.server_id,
                expected.account_id
            ],
        )?;
        if updated == 1 {
            Ok(true)
        } else if updated == 0 {
            Ok(false)
        } else {
            Err(Error::Db(format!(
                "updating threading headers for message {} affected {updated} rows",
                expected.message_id
            )))
        }
    }

    /// 记录/更新消息原生正文是否为 HTML（完整身份匹配）。返回是否找到该消息。
    pub fn set_message_body_is_html(
        &self,
        expected: &MessageIdentity,
        body_is_html: bool,
    ) -> Result<bool> {
        let updated = self.conn.execute(
            "UPDATE message SET body_is_html = ?1
             WHERE id = ?2 AND folder_id = ?3 AND server_id = ?4
               AND folder_id IN (SELECT id FROM folder WHERE account_id = ?5 AND id = ?3)",
            params![
                if body_is_html { 1 } else { 0 },
                expected.message_id,
                expected.folder_id,
                expected.server_id,
                expected.account_id
            ],
        )?;
        if updated == 1 {
            Ok(true)
        } else if updated == 0 {
            Ok(false)
        } else {
            Err(Error::Db(format!(
                "updating body_is_html for message {} affected {updated} rows",
                expected.message_id
            )))
        }
    }

    /// 更新消息正文并标记 `body_state='full'`。返回是否找到该消息。
    pub fn update_message_body(&self, expected: &MessageIdentity, body_text: &str) -> Result<bool> {
        self.update_message_body_with_state(expected, body_text, BODY_STATE_FULL)
    }

    /// 更新消息正文与状态（例如 Fetch 截断时保存部分正文，不标记 full）。
    /// 仅当消息仍匹配完整身份时更新。
    pub fn update_message_body_with_state(
        &self,
        expected: &MessageIdentity,
        body_text: &str,
        body_state: &str,
    ) -> Result<bool> {
        let updated = self.conn.execute(
            "UPDATE message SET body_text = ?1,
                    body_state = CASE WHEN body_state = ?2 THEN body_state ELSE ?3 END
             WHERE id = ?4 AND folder_id = ?5 AND server_id = ?6
               AND folder_id IN (SELECT id FROM folder WHERE account_id = ?7 AND id = ?5)",
            params![
                body_text,
                BODY_STATE_IMPORT_INCOMPLETE,
                body_state,
                expected.message_id,
                expected.folder_id,
                expected.server_id,
                expected.account_id
            ],
        )?;
        if updated == 1 {
            Ok(true)
        } else if updated == 0 {
            Ok(false)
        } else {
            Err(Error::Db(format!(
                "updating message {} affected {updated} rows",
                expected.message_id
            )))
        }
    }

    /// 更新 HTML 正文与 `html_state`（不降级：已有 `full` 不会被 partial/missing 覆盖；
    /// 空/仅空白 HTML 不覆盖已有内容，但身份匹配时返回 [`HtmlUpdateOutcome::SkippedBlank`]）。
    /// 先按完整身份定位：不存在/身份不匹配返回 [`HtmlUpdateOutcome::NotFound`]。
    pub fn update_message_html(
        &self,
        expected: &MessageIdentity,
        body_html: &str,
        html_state: &str,
    ) -> Result<HtmlUpdateOutcome> {
        let tx = self.conn.unchecked_transaction()?;
        let Some((old_html, old_state)) = tx
            .query_row(
                "SELECT m.body_html, m.html_state FROM message m
                 JOIN folder f ON f.id = m.folder_id
                 WHERE m.id = ?1 AND m.folder_id = ?2 AND m.server_id = ?3 AND f.account_id = ?4",
                params![
                    expected.message_id,
                    expected.folder_id,
                    expected.server_id,
                    expected.account_id
                ],
                |row| Ok((row.get::<_, Option<String>>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()?
        else {
            return Ok(HtmlUpdateOutcome::NotFound);
        };
        if !is_non_whitespace_html(body_html) {
            return Ok(HtmlUpdateOutcome::SkippedBlank);
        }
        let (new_html, new_state) =
            merge_html(old_html.as_deref(), &old_state, body_html, html_state);
        let updated = tx.execute(
            "UPDATE message SET body_html = ?1, html_state = ?2
             WHERE id = ?3 AND folder_id = ?4 AND server_id = ?5
               AND folder_id IN (SELECT id FROM folder WHERE account_id = ?6 AND id = ?4)",
            params![
                new_html,
                new_state,
                expected.message_id,
                expected.folder_id,
                expected.server_id,
                expected.account_id
            ],
        )?;
        if updated != 1 {
            return Err(Error::Db(format!(
                "updating HTML for message {} affected {updated} rows",
                expected.message_id
            )));
        }
        tx.commit()?;
        Ok(HtmlUpdateOutcome::Updated)
    }

    /// 在同一事务里更新 HTML 正文/状态与回退转换出的纯文本正文/状态。
    ///
    /// 合并语义与 [`Store::update_message_html`] / [`Store::update_message_body_with_state`]
    /// 一致：`html_state='full'` 不降级；已有非空 `body_text` 时遵循 `full` 不降级。
    /// 空/仅空白 HTML 不更新任何列（身份匹配返回 [`HtmlUpdateOutcome::SkippedBlank`]）；
    /// 仅匹配完整身份，不存在/身份不匹配返回 [`HtmlUpdateOutcome::NotFound`]。
    pub fn update_message_html_and_body(
        &self,
        expected: &MessageIdentity,
        body_html: &str,
        html_state: &str,
        body_text: &str,
        body_state: &str,
    ) -> Result<HtmlUpdateOutcome> {
        let tx = self.conn.unchecked_transaction()?;
        let Some((old_html, old_html_state, old_body, old_body_state)) = tx
            .query_row(
                "SELECT m.body_html, m.html_state, m.body_text, m.body_state FROM message m
                 JOIN folder f ON f.id = m.folder_id
                 WHERE m.id = ?1 AND m.folder_id = ?2 AND m.server_id = ?3 AND f.account_id = ?4",
                params![
                    expected.message_id,
                    expected.folder_id,
                    expected.server_id,
                    expected.account_id
                ],
                |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, String>(3)?,
                    ))
                },
            )
            .optional()?
        else {
            return Ok(HtmlUpdateOutcome::NotFound);
        };
        if !is_non_whitespace_html(body_html) {
            return Ok(HtmlUpdateOutcome::SkippedBlank);
        }
        let (new_html, new_html_state) =
            merge_html(old_html.as_deref(), &old_html_state, body_html, html_state);
        let import_incomplete = old_body_state == BODY_STATE_IMPORT_INCOMPLETE;
        let old_body_is_empty = old_body
            .as_deref()
            .is_none_or(|text| text.trim().is_empty());
        let (new_body, raw_new_body_state) = if old_body_is_empty {
            if body_text.is_empty() {
                (old_body, old_body_state)
            } else {
                (Some(body_text.to_string()), body_state.to_string())
            }
        } else {
            merge_body(
                &old_body_state,
                old_body.as_deref(),
                body_state,
                Some(body_text),
            )
        };
        let new_body_state = if import_incomplete {
            BODY_STATE_IMPORT_INCOMPLETE.to_string()
        } else {
            raw_new_body_state
        };
        let updated = tx.execute(
            "UPDATE message SET body_html = ?1, html_state = ?2, body_text = ?3, body_state = ?4
             WHERE id = ?5 AND folder_id = ?6 AND server_id = ?7
               AND folder_id IN (SELECT id FROM folder WHERE account_id = ?8 AND id = ?6)",
            params![
                new_html,
                new_html_state,
                new_body,
                new_body_state,
                expected.message_id,
                expected.folder_id,
                expected.server_id,
                expected.account_id
            ],
        )?;
        if updated != 1 {
            return Err(Error::Db(format!(
                "updating HTML/body for message {} affected {updated} rows",
                expected.message_id
            )));
        }
        tx.commit()?;
        Ok(HtmlUpdateOutcome::Updated)
    }

    /// 记录附件已下载到本地的路径。
    ///
    /// 必须同时匹配 `attachment.id`、`message_id`、`file_reference` 以及消息的完整
    /// 账号/文件夹/ServerId 身份；影响行数不为 1（附件或宿主消息已变化/不存在）时
    /// 返回错误，调用方必须按失败处理并清理/还原已写文件。
    pub fn update_attachment_local_path(
        &self,
        expected: &MessageIdentity,
        attachment_id: i64,
        file_reference: &str,
        local_path: &str,
    ) -> Result<bool> {
        if !std::path::Path::new(local_path).is_absolute() {
            return Err(Error::Config(format!(
                "local attachment path must be absolute: {local_path:?}"
            )));
        }
        let updated = self.conn.execute(
            "UPDATE attachment
             SET local_path = ?1
             WHERE id = ?2 AND message_id = ?3 AND file_reference = ?4
               AND EXISTS (
                   SELECT 1 FROM message m JOIN folder f ON f.id = m.folder_id
                   WHERE m.id = ?3 AND m.folder_id = ?5 AND m.server_id = ?6
                     AND f.account_id = ?7
               )",
            params![
                local_path,
                attachment_id,
                expected.message_id,
                file_reference,
                expected.folder_id,
                expected.server_id,
                expected.account_id
            ],
        )?;
        if updated == 1 {
            Ok(true)
        } else if updated == 0 {
            Err(Error::Config(format!(
                "attachment row not found or message identity changed for attachment {attachment_id} \
                 in message {}; run `eas-cli sync` and retry",
                expected.message_id
            )))
        } else {
            Err(Error::Db(format!(
                "updating attachment {attachment_id} affected {updated} rows"
            )))
        }
    }

    /// 清除本地草稿正文/HTML 缓存与原生 HTML 标记（远端草稿已删除但本地行暂未清理时，
    /// 强制后续 edit/send 重新从服务器 Fetch，避免用陈旧本地内容重复发送）。
    pub fn invalidate_local_message_body(&self, expected: &MessageIdentity) -> Result<bool> {
        let updated = self.conn.execute(
            "UPDATE message SET body_html = NULL, html_state = ?1, body_is_html = 0
             WHERE id = ?2 AND folder_id = ?3 AND server_id = ?4
               AND folder_id IN (SELECT id FROM folder WHERE account_id = ?5 AND id = ?3)",
            params![
                BODY_STATE_MISSING,
                expected.message_id,
                expected.folder_id,
                expected.server_id,
                expected.account_id
            ],
        )?;
        match updated {
            0 => Ok(false),
            1 => Ok(true),
            other => Err(Error::Db(format!(
                "invalidating local body cache for message {} affected {other} rows",
                expected.message_id
            ))),
        }
    }

    /// 仅清理本地草稿行（含附件；不访问服务器、不更新 SyncKey）。
    ///
    /// 用于远端草稿已删除但本地清理失败后的显式恢复（`draft delete --local`）。
    pub fn purge_local_message(&self, expected: &MessageIdentity) -> Result<bool> {
        let tx = self.conn.unchecked_transaction()?;
        let deleted = delete_message_by_id_on(&tx, expected)?;
        tx.commit()?;
        Ok(deleted)
    }

    #[cfg(test)]
    pub fn get_message(&self, message_id: i64) -> Result<Option<StoredMessage>> {
        let mut base = self
            .conn
            .query_row(
                &format!("SELECT {MESSAGE_COLUMNS} FROM message WHERE id = ?1"),
                params![message_id],
                map_message_base,
            )
            .optional()?;
        if let Some(message) = &mut base {
            message.attachments = attachments_for(&self.conn, message.id)?;
        }
        Ok(base)
    }

    /// 按 `<id>` 查找消息：纯数字先按本地 message id（若存在），否则按 ServerId 唯一前缀。
    #[cfg(test)]
    pub fn get_message_by_ref(&self, id_or_server_id_prefix: &str) -> Result<MessageLookup> {
        let query = id_or_server_id_prefix.trim();
        if query.is_empty() {
            return Ok(MessageLookup::NotFound);
        }
        if query.chars().all(|ch| ch.is_ascii_digit()) {
            if let Ok(id) = query.parse::<i64>() {
                if let Some(message) = self.get_message(id)? {
                    return Ok(MessageLookup::Found(Box::new(message)));
                }
            }
        }
        let matches = self.find_messages_by_server_id_prefix(query, None)?;
        match matches.len() {
            0 => Ok(MessageLookup::NotFound),
            1 => Ok(MessageLookup::Found(Box::new(
                matches.into_iter().next().expect("one match"),
            ))),
            _ => Ok(MessageLookup::Ambiguous(matches)),
        }
    }

    /// 按 `<id>` 查找**当前账号**的消息：纯数字先按本地 message id（若存在，且属于该账号），
    /// 否则按该账号文件夹内 ServerId 唯一前缀。其他账号的消息视为不存在。
    pub fn get_message_by_ref_for_account(
        &self,
        account_id: i64,
        id_or_server_id_prefix: &str,
    ) -> Result<MessageLookup> {
        let query = id_or_server_id_prefix.trim();
        if query.is_empty() {
            return Ok(MessageLookup::NotFound);
        }
        if query.chars().all(|ch| ch.is_ascii_digit()) {
            if let Ok(id) = query.parse::<i64>() {
                if let Some(message) = self.get_message_for_account(account_id, id)? {
                    return Ok(MessageLookup::Found(Box::new(message)));
                }
            }
        }
        let matches = self.find_messages_by_server_id_prefix_for_account(account_id, query)?;
        match matches.len() {
            0 => Ok(MessageLookup::NotFound),
            1 => Ok(MessageLookup::Found(Box::new(
                matches.into_iter().next().expect("one match"),
            ))),
            _ => Ok(MessageLookup::Ambiguous(matches)),
        }
    }

    /// 按本地 message id 查找消息，但仅当它属于 `account_id` 的文件夹。
    pub fn get_message_for_account(
        &self,
        account_id: i64,
        message_id: i64,
    ) -> Result<Option<StoredMessage>> {
        let mut message = self
            .conn
            .query_row(
                &format!(
                    "SELECT {MESSAGE_COLUMNS} FROM message \
                     WHERE id = ?1 AND folder_id IN (SELECT id FROM folder WHERE account_id = ?2)"
                ),
                params![message_id, account_id],
                map_message_base,
            )
            .optional()?;
        if let Some(message) = &mut message {
            message.attachments = attachments_for(&self.conn, message.id)?;
        }
        Ok(message)
    }

    /// 按完整身份精确查找消息（id + folder_id + server_id + account_id）。
    ///
    /// 任一字段不匹配（包括 id 被复用）都返回 `None`；供状态变更/正文/附件写入前
    /// 复查已解析的消息身份。
    pub fn get_message_exact(&self, expected: &MessageIdentity) -> Result<Option<StoredMessage>> {
        let mut message = self
            .conn
            .query_row(
                &format!(
                    "SELECT {SEARCH_MESSAGE_COLUMNS} FROM message m \
                     JOIN folder f ON f.id = m.folder_id \
                     WHERE m.id = ?1 AND m.folder_id = ?2 AND m.server_id = ?3 \
                       AND f.account_id = ?4"
                ),
                params![
                    expected.message_id,
                    expected.folder_id,
                    expected.server_id,
                    expected.account_id
                ],
                map_message_base,
            )
            .optional()?;
        if let Some(message) = &mut message {
            message.attachments = attachments_for(&self.conn, message.id)?;
        }
        Ok(message)
    }

    /// ServerId 唯一前缀匹配，限定 `account_id` 自己的文件夹。精确、区分大小写。
    pub fn find_messages_by_server_id_prefix_for_account(
        &self,
        account_id: i64,
        prefix: &str,
    ) -> Result<Vec<StoredMessage>> {
        if prefix.is_empty() {
            return Ok(Vec::new());
        }
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {MESSAGE_COLUMNS} FROM message
             WHERE folder_id IN (SELECT id FROM folder WHERE account_id = ?2)
               AND substr(server_id, 1, length(?1)) = ?1
             ORDER BY id ASC"
        ))?;
        let rows = stmt.query_map(params![prefix, account_id], map_message_base)?;
        let mut messages = Vec::new();
        for row in rows {
            messages.push(row?);
        }
        for message in &mut messages {
            message.attachments = attachments_for(&self.conn, message.id)?;
        }
        Ok(messages)
    }

    pub fn get_message_by_server_id(
        &self,
        folder_id: i64,
        server_id: &str,
    ) -> Result<Option<StoredMessage>> {
        #[cfg(test)]
        {
            let remaining = self.test_fail_get_message_by_server_id_countdown.get();
            if remaining == 0 {
                return Err(Error::Db(
                    "injected get_message_by_server_id failure (test)".to_string(),
                ));
            }
            if remaining != u32::MAX {
                self.test_fail_get_message_by_server_id_countdown
                    .set(remaining - 1);
            }
        }
        let mut base = self
            .conn
            .query_row(
                &format!(
                    "SELECT {MESSAGE_COLUMNS} FROM message WHERE folder_id = ?1 AND server_id = ?2"
                ),
                params![folder_id, server_id],
                map_message_base,
            )
            .optional()?;
        if let Some(message) = &mut base {
            message.attachments = attachments_for(&self.conn, message.id)?;
        }
        Ok(base)
    }

    /// ServerId 唯一前缀匹配（可选限定 folder）。精确、区分大小写。
    #[cfg(test)]
    pub fn find_messages_by_server_id_prefix(
        &self,
        prefix: &str,
        folder_id: Option<i64>,
    ) -> Result<Vec<StoredMessage>> {
        if prefix.is_empty() {
            return Ok(Vec::new());
        }
        let mut messages = Vec::new();
        match folder_id {
            Some(folder_id) => {
                let mut stmt = self.conn.prepare(&format!(
                    "SELECT {MESSAGE_COLUMNS} FROM message
                     WHERE folder_id = ?1 AND substr(server_id, 1, length(?2)) = ?2
                     ORDER BY id ASC"
                ))?;
                let rows = stmt.query_map(params![folder_id, prefix], map_message_base)?;
                for row in rows {
                    messages.push(row?);
                }
            }
            None => {
                let mut stmt = self.conn.prepare(&format!(
                    "SELECT {MESSAGE_COLUMNS} FROM message
                     WHERE substr(server_id, 1, length(?1)) = ?1
                     ORDER BY id ASC"
                ))?;
                let rows = stmt.query_map(params![prefix], map_message_base)?;
                for row in rows {
                    messages.push(row?);
                }
            }
        }
        for message in &mut messages {
            message.attachments = attachments_for(&self.conn, message.id)?;
        }
        Ok(messages)
    }

    /// 列出文件夹内消息，按 `received_at DESC, id DESC` 排序。
    ///
    /// `search` 对 subject / from_addr / body_text 做大小写不敏感（ASCII）LIKE。
    #[cfg(test)]
    pub fn list_messages(
        &self,
        folder_id: i64,
        unread_only: bool,
        limit: Option<u32>,
        search: Option<&str>,
    ) -> Result<Vec<StoredMessage>> {
        let mut sql = format!("SELECT {MESSAGE_COLUMNS} FROM message WHERE folder_id = ?1");
        let mut params_vec: Vec<Value> = vec![Value::Integer(folder_id)];
        if unread_only {
            sql.push_str(" AND read = 0");
        }
        if let Some(term) = search.map(str::trim).filter(|term| !term.is_empty()) {
            let pattern = format!("%{}%", escape_like(term));
            sql.push_str(
                " AND (subject LIKE ? ESCAPE '\\' OR from_addr LIKE ? ESCAPE '\\' \
                 OR body_text LIKE ? ESCAPE '\\')",
            );
            for _ in 0..3 {
                params_vec.push(Value::Text(pattern.clone()));
            }
        }
        sql.push_str(" ORDER BY received_at DESC, id DESC");
        let limit_value: i64 = limit.map(i64::from).unwrap_or(-1);
        sql.push_str(" LIMIT ?");
        params_vec.push(Value::Integer(limit_value));

        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(params_vec.iter()), map_message_base)?;
        let mut messages = Vec::new();
        for row in rows {
            messages.push(row?);
        }
        for message in &mut messages {
            message.attachments = attachments_for(&self.conn, message.id)?;
        }
        Ok(messages)
    }

    /// 列出文件夹内消息并附带顺序序号（按 `received_at DESC, id DESC` 排名，最新 = 1）。
    ///
    /// 序号在过滤（unread/search）与 `limit` 之前对整个文件夹计算，因此过滤结果仍保留
    /// 原始序号；`reverse` 只改变展示顺序（`received_at ASC, id ASC`，即降序的逆序），
    /// 不改变序号。
    pub fn list_messages_ranked(
        &self,
        folder_id: i64,
        unread_only: bool,
        limit: Option<u32>,
        search: Option<&str>,
        reverse: bool,
    ) -> Result<Vec<SeqMessage>> {
        let mut sql = format!(
            "WITH ranked AS (\
                 SELECT id, ROW_NUMBER() OVER ( \
                     PARTITION BY folder_id ORDER BY received_at DESC, id DESC \
                 ) AS seq \
                 FROM message WHERE folder_id = ?1\
             ) \
             SELECT ranked.seq, {SEARCH_MESSAGE_COLUMNS} \
             FROM ranked JOIN message m ON m.id = ranked.id \
             WHERE 1 = 1"
        );
        let mut params_vec: Vec<Value> = vec![Value::Integer(folder_id)];
        if unread_only {
            sql.push_str(" AND m.read = 0");
        }
        if let Some(term) = search.map(str::trim).filter(|term| !term.is_empty()) {
            let pattern = format!("%{}%", escape_like(term));
            sql.push_str(
                " AND (m.subject LIKE ? ESCAPE '\\' OR m.from_addr LIKE ? ESCAPE '\\' \
                 OR m.body_text LIKE ? ESCAPE '\\')",
            );
            for _ in 0..3 {
                params_vec.push(Value::Text(pattern.clone()));
            }
        }
        if reverse {
            sql.push_str(" ORDER BY m.received_at ASC, m.id ASC");
        } else {
            sql.push_str(" ORDER BY m.received_at DESC, m.id DESC");
        }
        let limit_value: i64 = limit.map(i64::from).unwrap_or(-1);
        sql.push_str(" LIMIT ?");
        params_vec.push(Value::Integer(limit_value));

        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(params_vec.iter()), |row| {
            let raw_seq: i64 = row.get(0)?;
            let message = map_message_base_at(row, 1)?;
            Ok(SeqMessage {
                seq: u32::try_from(raw_seq).unwrap_or(0),
                message,
            })
        })?;
        let mut messages = Vec::new();
        for row in rows {
            messages.push(row?);
        }
        for item in &mut messages {
            item.message.attachments = attachments_for(&self.conn, item.message.id)?;
        }
        Ok(messages)
    }

    /// 文件夹内消息总数。
    pub fn message_count(&self, folder_id: i64) -> Result<u32> {
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM message WHERE folder_id = ?1",
            params![folder_id],
            |row| row.get(0),
        )?;
        Ok(u32::try_from(count).unwrap_or(u32::MAX))
    }

    /// 计算消息在其文件夹内的顺序序号（1 = 最新）；消息不存在返回 `None`。
    pub fn message_seq(&self, folder_id: i64, message_id: i64) -> Result<Option<u32>> {
        let raw: Option<i64> = self
            .conn
            .query_row(
                "SELECT seq FROM (\
                     SELECT id, ROW_NUMBER() OVER ( \
                         ORDER BY received_at DESC, id DESC \
                     ) AS seq \
                     FROM message WHERE folder_id = ?1\
                 ) WHERE id = ?2",
                params![folder_id, message_id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(raw.and_then(|value| u32::try_from(value).ok()))
    }

    /// 按顺序序号（1-based，最新 = 1）取文件夹内消息；越界返回 `None`。
    pub fn message_by_seq(&self, folder_id: i64, seq: u32) -> Result<Option<StoredMessage>> {
        if seq == 0 {
            return Ok(None);
        }
        let offset = i64::from(seq - 1);
        let mut message = self
            .conn
            .query_row(
                &format!(
                    "SELECT {MESSAGE_COLUMNS} FROM message WHERE folder_id = ?1 \
                     ORDER BY received_at DESC, id DESC LIMIT 1 OFFSET ?2"
                ),
                params![folder_id, offset],
                map_message_base,
            )
            .optional()?;
        if let Some(message) = &mut message {
            message.attachments = attachments_for(&self.conn, message.id)?;
        }
        Ok(message)
    }

    /// 本地搜索：对 subject / from_addr / body_text 做大小写不敏感（ASCII）LIKE，
    /// `%` / `_` / `\` 按字面匹配（与 [`Store::list_messages`] 的 `--search` 语义一致）。
    ///
    /// - `account_id`：限定该账号下的文件夹（默认跨全部本地文件夹）；
    /// - `folder_id`：给出时只搜索该文件夹；
    /// - `query` 为空（或纯空白）返回 [`Error::InvalidInput`]；
    /// - 排序 `received_at DESC, id DESC`，`limit` 省略时不限制。
    pub fn search_messages(
        &self,
        account_id: i64,
        folder_id: Option<i64>,
        unread_only: bool,
        limit: Option<u32>,
        query: &str,
    ) -> Result<Vec<SearchResult>> {
        let term = query.trim();
        if term.is_empty() {
            return Err(Error::InvalidInput(
                "search query must not be empty".to_string(),
            ));
        }
        let mut sql = format!(
            "SELECT {SEARCH_MESSAGE_COLUMNS}, f.server_id, f.name \
             FROM message m JOIN folder f ON f.id = m.folder_id \
             WHERE f.account_id = ?"
        );
        let mut params_vec: Vec<Value> = vec![Value::Integer(account_id)];
        if let Some(folder_id) = folder_id {
            sql.push_str(" AND m.folder_id = ?");
            params_vec.push(Value::Integer(folder_id));
        }
        if unread_only {
            sql.push_str(" AND m.read = 0");
        }
        let pattern = format!("%{}%", escape_like(term));
        sql.push_str(
            " AND (m.subject LIKE ? ESCAPE '\\' OR m.from_addr LIKE ? ESCAPE '\\' \
             OR m.body_text LIKE ? ESCAPE '\\')",
        );
        for _ in 0..3 {
            params_vec.push(Value::Text(pattern.clone()));
        }
        sql.push_str(" ORDER BY m.received_at DESC, m.id DESC LIMIT ?");
        let limit_value: i64 = limit.map(i64::from).unwrap_or(-1);
        params_vec.push(Value::Integer(limit_value));

        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(params_vec.iter()), |row| {
            let message = map_message_base(row)?;
            let folder_server_id: String = row.get(22)?;
            let folder_name: String = row.get(23)?;
            Ok(SearchResult {
                message,
                folder_server_id,
                folder_name,
            })
        })?;
        let mut results = Vec::new();
        for row in rows {
            results.push(row?);
        }
        for result in &mut results {
            result.message.attachments = attachments_for(&self.conn, result.message.id)?;
        }
        Ok(results)
    }

    // ---- 状态变更 ----

    /// 更新消息已读状态（仅匹配完整身份）。返回是否找到并更新该消息。
    #[cfg(test)]
    pub fn update_message_read(&self, expected: &MessageIdentity, read: bool) -> Result<bool> {
        update_message_read_on(&self.conn, expected, read)
    }

    /// 原子提交 mark 的本地更新：保存响应 SyncKey 与更新 `message.read`。
    ///
    /// 消息已消失或身份变化（id 被另一账号/文件夹复用）时返回错误且**不修改**
    /// SyncKey/消息（事务回滚）；任一步失败同样整体回滚。
    pub fn apply_mark_local_update(
        &self,
        expected: &MessageIdentity,
        sync_key: &str,
        read: bool,
    ) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        let updated = update_message_read_on(&tx, expected, read)?;
        if !updated {
            return Err(message_identity_changed_error(expected));
        }
        save_sync_key_on(&tx, expected.folder_id, sync_key, &now_utc_iso())?;
        tx.commit()?;
        Ok(())
    }

    /// 原子提交 delete 的本地更新：保存响应 SyncKey 与删除/relocate 本地消息。
    ///
    /// 消息已消失或身份变化时返回错误且不修改 SyncKey（事务回滚）；
    /// 任一步失败同样整体回滚。
    pub fn apply_delete_local_update(
        &self,
        expected: &MessageIdentity,
        sync_key: &str,
        permanent: bool,
    ) -> Result<DeleteLocalOutcome> {
        let tx = self.conn.unchecked_transaction()?;
        let message_row: Option<(i64, String)> = tx
            .query_row(
                "SELECT m.folder_id, m.server_id FROM message m
                 JOIN folder f ON f.id = m.folder_id
                 WHERE m.id = ?1 AND m.folder_id = ?2 AND m.server_id = ?3
                   AND f.account_id = ?4",
                params![
                    expected.message_id,
                    expected.folder_id,
                    expected.server_id,
                    expected.account_id
                ],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((source_folder_id, message_server_id)) = message_row else {
            return Err(message_identity_changed_error(expected));
        };

        let outcome = if permanent {
            if delete_message_by_id_on(&tx, expected)? {
                DeleteLocalOutcome::Deleted
            } else {
                return Err(Error::Db(format!(
                    "deleting message {} affected 0 rows",
                    expected.message_id
                )));
            }
        } else {
            let source_folder: Option<(i64, String)> = tx
                .query_row(
                    "SELECT account_id, server_id FROM folder WHERE id = ?1",
                    params![source_folder_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            let Some((account_id, source_folder_server_id)) = source_folder else {
                return Err(Error::Db(format!(
                    "message {} references missing folder {}",
                    expected.message_id, source_folder_id
                )));
            };
            let deleted_folder = deleted_folder_for_account_on(&tx, account_id)?;
            let relocated = match deleted_folder {
                Some((deleted_folder_id, deleted_folder_server_id)) => derive_deleted_server_id(
                    &source_folder_server_id,
                    &message_server_id,
                    &deleted_folder_server_id,
                )
                .and_then(|new_server_id| {
                    // 源已在已删除文件夹里（或推导出的新 ServerId 与原 ServerId 相同）：
                    // 不能做 no-op relocate，按本地删除处理。
                    if source_folder_id == deleted_folder_id
                        || source_folder_server_id == deleted_folder_server_id
                        || new_server_id == message_server_id
                    {
                        return None;
                    }
                    Some((deleted_folder_id, new_server_id))
                }),
                None => None,
            };
            if let Some((deleted_folder_id, new_server_id)) = relocated {
                match relocate_message_on(&tx, expected, deleted_folder_id, &new_server_id)? {
                    RelocateOutcome::Moved => DeleteLocalOutcome::Relocated {
                        folder_id: deleted_folder_id,
                        new_server_id,
                    },
                    RelocateOutcome::Merged { target_message_id } => DeleteLocalOutcome::Merged {
                        kept_message_id: target_message_id,
                        new_server_id,
                    },
                }
            } else if delete_message_by_id_on(&tx, expected)? {
                DeleteLocalOutcome::Deleted
            } else {
                return Err(Error::Db(format!(
                    "deleting message {} affected 0 rows",
                    expected.message_id
                )));
            }
        };

        save_sync_key_on(&tx, source_folder_id, sync_key, &now_utc_iso())?;
        tx.commit()?;
        Ok(outcome)
    }

    /// 把消息行移动到目标文件夹并更新 ServerId。
    ///
    /// 直接更新 `message.folder_id`/`server_id`（不删重建），因此本地 message id、
    /// 正文、元数据与附件（含 `attachment.local_path`）都保持不变。
    /// 源消息必须仍匹配 `expected` 的完整身份，目标文件夹必须属于同一账号。
    ///
    /// - `new_server_id` 为空 → [`Error::InvalidInput`]；
    /// - 目标 folder 不存在或属于其它账号 → [`Error::InvalidInput`]；
    /// - 源消息不存在/身份已变化 → 错误；
    /// - 目标文件夹已存在相同 `(folder_id, new_server_id)` 的消息行 →
    ///   保留目标行、删除源行（源行附件随外键级联删除），返回
    ///   [`RelocateOutcome::Merged`]，不会触发 UNIQUE 冲突。
    pub fn relocate_message(
        &self,
        expected: &MessageIdentity,
        dest_folder_id: i64,
        new_server_id: &str,
    ) -> Result<RelocateOutcome> {
        let tx = self.conn.unchecked_transaction()?;
        let outcome = relocate_message_on(&tx, expected, dest_folder_id, new_server_id)?;
        tx.commit()?;
        Ok(outcome)
    }

    /// 按完整身份删除消息（附件级联删除）。返回是否找到并删除。
    #[cfg(test)]
    pub fn delete_message_by_id(&self, expected: &MessageIdentity) -> Result<bool> {
        delete_message_by_id_on(&self.conn, expected)
    }
}

fn map_folder(row: &Row<'_>) -> rusqlite::Result<StoredFolder> {
    let raw_type: i64 = row.get(5)?;
    Ok(StoredFolder {
        id: row.get(0)?,
        account_id: row.get(1)?,
        server_id: row.get(2)?,
        parent_id: row.get(3)?,
        name: row.get(4)?,
        folder_type: u8::try_from(raw_type).unwrap_or(0),
        last_sync: row.get(6)?,
    })
}

const MESSAGE_COLUMNS: &str = "id, folder_id, server_id, subject, from_addr, to_addrs, cc_addrs, \
     received_at, read, importance, message_class, body_text, body_state, has_attachments, smime, \
     body_html, html_state, body_is_html, internet_message_id, in_reply_to, references_header, \
     reply_to_addr";

/// 与 [`MESSAGE_COLUMNS`] 顺序一致，但带 `m.` 表别名供 join 查询使用。
const SEARCH_MESSAGE_COLUMNS: &str = "m.id, m.folder_id, m.server_id, m.subject, m.from_addr, \
     m.to_addrs, m.cc_addrs, m.received_at, m.read, m.importance, m.message_class, m.body_text, \
     m.body_state, m.has_attachments, m.smime, m.body_html, m.html_state, m.body_is_html, \
     m.internet_message_id, m.in_reply_to, m.references_header, m.reply_to_addr";

fn map_message_base(row: &Row<'_>) -> rusqlite::Result<StoredMessage> {
    map_message_base_at(row, 0)
}

fn map_message_base_at(row: &Row<'_>, offset: usize) -> rusqlite::Result<StoredMessage> {
    let to_addrs_json: Option<String> = row.get(offset + 5)?;
    let cc_addrs_json: Option<String> = row.get(offset + 6)?;
    let raw_read: i64 = row.get(offset + 8)?;
    let raw_importance: i64 = row.get(offset + 9)?;
    let raw_has_attachments: i64 = row.get(offset + 13)?;
    let raw_body_is_html: i64 = row.get(offset + 17)?;
    Ok(StoredMessage {
        id: row.get(offset)?,
        folder_id: row.get(offset + 1)?,
        server_id: row.get(offset + 2)?,
        subject: row.get(offset + 3)?,
        from_addr: row.get(offset + 4)?,
        to_addrs: decode_addr_list(to_addrs_json),
        cc_addrs: decode_addr_list(cc_addrs_json),
        received_at: row.get(offset + 7)?,
        read: raw_read != 0,
        importance: u8::try_from(raw_importance).unwrap_or(1),
        message_class: row.get(offset + 10)?,
        body_text: row.get(offset + 11)?,
        body_state: row.get(offset + 12)?,
        has_attachments: raw_has_attachments != 0,
        smime: row.get(offset + 14)?,
        body_html: row.get(offset + 15)?,
        html_state: row.get(offset + 16)?,
        body_is_html: raw_body_is_html != 0,
        internet_message_id: row.get(offset + 18)?,
        in_reply_to: row.get(offset + 19)?,
        references_header: row.get(offset + 20)?,
        reply_to_addr: row.get(offset + 21)?,
        attachments: Vec::new(),
    })
}

fn encode_addr_list(addrs: &[String]) -> Result<String> {
    serde_json::to_string(addrs).map_err(|err| Error::Db(format!("encode address list: {err}")))
}

fn decode_addr_list(raw: Option<String>) -> Vec<String> {
    let Some(raw) = raw else {
        return Vec::new();
    };
    if raw.trim().is_empty() {
        return Vec::new();
    }
    match serde_json::from_str::<Vec<String>>(&raw) {
        Ok(list) => list,
        Err(_) => raw
            .split([',', ';'])
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .map(str::to_string)
            .collect(),
    }
}

fn message_identity_changed_error(expected: &MessageIdentity) -> Error {
    Error::Config(format!(
        "message {} no longer exists or has changed locally; run `eas-cli sync` and retry",
        expected.message_id
    ))
}

fn save_sync_key_on(
    conn: &Connection,
    folder_id: i64,
    sync_key: &str,
    updated_at: &str,
) -> Result<()> {
    let affected = conn.execute(
        "INSERT INTO sync_state (folder_id, sync_key, updated_at)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(folder_id) DO UPDATE SET
             sync_key = excluded.sync_key,
             updated_at = excluded.updated_at",
        params![folder_id, sync_key, updated_at],
    )?;
    if affected != 1 {
        return Err(Error::Db(format!(
            "saving SyncKey for folder {folder_id} affected {affected} rows"
        )));
    }
    Ok(())
}

fn update_message_read_on(
    conn: &Connection,
    expected: &MessageIdentity,
    read: bool,
) -> Result<bool> {
    let updated = conn.execute(
        "UPDATE message SET read = ?1
         WHERE id = ?2 AND folder_id = ?3 AND server_id = ?4
           AND folder_id IN (SELECT id FROM folder WHERE account_id = ?5 AND id = ?3)",
        params![
            read,
            expected.message_id,
            expected.folder_id,
            expected.server_id,
            expected.account_id
        ],
    )?;
    if updated > 1 {
        return Err(Error::Db(format!(
            "updating read state for message {} affected {updated} rows",
            expected.message_id
        )));
    }
    Ok(updated == 1)
}

fn deleted_folder_for_account_on(
    conn: &Connection,
    account_id: i64,
) -> Result<Option<(i64, String)>> {
    let by_type: Option<(i64, String)> = conn
        .query_row(
            "SELECT id, server_id FROM folder
             WHERE account_id = ?1 AND type = 4 ORDER BY id ASC LIMIT 1",
            params![account_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    if by_type.is_some() {
        return Ok(by_type);
    }
    let by_server_id = conn
        .query_row(
            "SELECT id, server_id FROM folder WHERE account_id = ?1 AND server_id = '4'",
            params![account_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    Ok(by_server_id)
}

pub(crate) fn derive_deleted_server_id(
    src_folder_server_id: &str,
    src_server_id: &str,
    deleted_folder_server_id: &str,
) -> Option<String> {
    if src_folder_server_id.is_empty() || deleted_folder_server_id.is_empty() {
        return None;
    }
    let prefix = format!("{src_folder_server_id}:");
    let suffix = src_server_id.strip_prefix(&prefix)?;
    if suffix.is_empty() {
        return None;
    }
    Some(format!("{deleted_folder_server_id}:{suffix}"))
}

fn relocate_message_on(
    conn: &Connection,
    expected: &MessageIdentity,
    dest_folder_id: i64,
    new_server_id: &str,
) -> Result<RelocateOutcome> {
    let new_server_id = new_server_id.trim();
    if new_server_id.is_empty() {
        return Err(Error::InvalidInput(
            "destination server_id must not be empty".to_string(),
        ));
    }
    let dest_account: Option<i64> = conn
        .query_row(
            "SELECT account_id FROM folder WHERE id = ?1",
            params![dest_folder_id],
            |row| row.get(0),
        )
        .optional()?;
    let Some(dest_account) = dest_account else {
        return Err(Error::InvalidInput(format!(
            "destination folder not found: id {dest_folder_id}"
        )));
    };
    if dest_account != expected.account_id {
        return Err(Error::InvalidInput(format!(
            "destination folder {dest_folder_id} does not belong to the current account"
        )));
    }
    let source_exists: bool = conn.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM message m JOIN folder f ON f.id = m.folder_id
             WHERE m.id = ?1 AND m.folder_id = ?2 AND m.server_id = ?3 AND f.account_id = ?4
         )",
        params![
            expected.message_id,
            expected.folder_id,
            expected.server_id,
            expected.account_id
        ],
        |row| row.get(0),
    )?;
    if !source_exists {
        return Err(message_identity_changed_error(expected));
    }
    let existing_target: Option<i64> = conn
        .query_row(
            "SELECT id FROM message WHERE folder_id = ?1 AND server_id = ?2",
            params![dest_folder_id, new_server_id],
            |row| row.get(0),
        )
        .optional()?;
    match existing_target {
        Some(target_id) if target_id != expected.message_id => {
            let deleted = conn.execute(
                "DELETE FROM message
                 WHERE id = ?1 AND folder_id = ?2 AND server_id = ?3
                   AND folder_id IN (SELECT id FROM folder WHERE account_id = ?4 AND id = ?2)",
                params![
                    expected.message_id,
                    expected.folder_id,
                    expected.server_id,
                    expected.account_id
                ],
            )?;
            if deleted != 1 {
                return Err(Error::Db(format!(
                    "merging message {} affected {deleted} rows",
                    expected.message_id
                )));
            }
            Ok(RelocateOutcome::Merged {
                target_message_id: target_id,
            })
        }
        _ => {
            let updated = conn.execute(
                "UPDATE message SET folder_id = ?1, server_id = ?2
                 WHERE id = ?3 AND folder_id = ?4 AND server_id = ?5
                   AND folder_id IN (SELECT id FROM folder WHERE account_id = ?6 AND id = ?4)",
                params![
                    dest_folder_id,
                    new_server_id,
                    expected.message_id,
                    expected.folder_id,
                    expected.server_id,
                    expected.account_id
                ],
            )?;
            if updated != 1 {
                return Err(Error::Db(format!(
                    "relocating message {} affected {updated} rows",
                    expected.message_id
                )));
            }
            Ok(RelocateOutcome::Moved)
        }
    }
}

fn delete_message_by_id_on(conn: &Connection, expected: &MessageIdentity) -> Result<bool> {
    let deleted = conn.execute(
        "DELETE FROM message
         WHERE id = ?1 AND folder_id = ?2 AND server_id = ?3
           AND folder_id IN (SELECT id FROM folder WHERE account_id = ?4 AND id = ?2)",
        params![
            expected.message_id,
            expected.folder_id,
            expected.server_id,
            expected.account_id
        ],
    )?;
    if deleted > 1 {
        return Err(Error::Db(format!(
            "deleting message {} affected {deleted} rows",
            expected.message_id
        )));
    }
    Ok(deleted == 1)
}

fn upsert_message_on(conn: &Connection, folder_id: i64, message: &NewMessage) -> Result<i64> {
    let existing = conn
        .query_row(
            &format!(
                "SELECT {MESSAGE_COLUMNS} FROM message WHERE folder_id = ?1 AND server_id = ?2"
            ),
            params![folder_id, message.server_id],
            map_message_base,
        )
        .optional()?;

    let is_new = existing.is_none();
    let message_id = match existing {
        None => {
            let to_addrs = encode_addr_list(&message.to_addrs)?;
            let cc_addrs = encode_addr_list(&message.cc_addrs)?;
            let received_at = normalize_received_at(message.received_at.as_deref());
            conn.execute(
                "INSERT INTO message (
                     folder_id, server_id, subject, from_addr, to_addrs, cc_addrs, received_at,
                     read, importance, message_class, body_text, body_state, has_attachments, smime
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
                params![
                    folder_id,
                    message.server_id,
                    message.subject,
                    message.from_addr,
                    to_addrs,
                    cc_addrs,
                    received_at,
                    message.read,
                    message.importance,
                    message.message_class,
                    message.body_text,
                    message.body_state,
                    message.has_attachments,
                    message.smime,
                ],
            )?;
            conn.query_row(
                "SELECT id FROM message WHERE folder_id = ?1 AND server_id = ?2",
                params![folder_id, message.server_id],
                |row| row.get(0),
            )?
        }
        Some(current) => {
            let present = message.present;
            let subject = if present.subject {
                message.subject.clone()
            } else {
                current.subject
            };
            let from_addr = if present.from {
                message.from_addr.clone()
            } else {
                current.from_addr
            };
            let to_addrs = if present.to {
                message.to_addrs.clone()
            } else {
                current.to_addrs
            };
            let cc_addrs = if present.cc {
                message.cc_addrs.clone()
            } else {
                current.cc_addrs
            };
            let received_at = if present.date_received {
                normalize_received_at(message.received_at.as_deref()).map(str::to_string)
            } else {
                current.received_at
            };
            let read = if present.read {
                message.read
            } else {
                current.read
            };
            let importance = if present.importance {
                message.importance
            } else {
                current.importance
            };
            let message_class = if present.message_class {
                message.message_class.clone()
            } else {
                current.message_class
            };
            let old_body_text = current.body_text;
            let old_body_state = current.body_state;
            let import_incomplete = old_body_state == BODY_STATE_IMPORT_INCOMPLETE;
            let (body_text, mut body_state) = if present.body {
                merge_body(
                    &old_body_state,
                    old_body_text.as_deref(),
                    &message.body_state,
                    message.body_text.as_deref(),
                )
            } else {
                (old_body_text.clone(), old_body_state.clone())
            };
            // 导入的原始草稿受持久保护：body_state='import-incomplete' 是持久 sentinel，
            // Sync/read/reply 可以照常更新正文、HTML 与附件，但绝不清除 sentinel。
            if import_incomplete {
                body_state = BODY_STATE_IMPORT_INCOMPLETE.to_string();
            }
            // Sync 本次带 body 时无法仅凭 body_text/body_state 判断 HTML 是否变化
            //（远端 HTML 变了但转文本相同，Sync 仍可能返回相同的 text/FULL）。
            // 因此只要本次带 body 就清除旧 HTML 缓存与原生 HTML 标记，强制后续
            // read/show/export 重新获取，绝不沿用可能陈旧的 body_html。
            let body_present = present.body;
            let (body_html, html_state, body_is_html) = if body_present {
                (None, BODY_STATE_MISSING.to_string(), false)
            } else {
                (
                    current.body_html.clone(),
                    current.html_state.clone(),
                    current.body_is_html,
                )
            };
            let has_attachments = if present.attachments {
                message.has_attachments
            } else {
                current.has_attachments
            };
            let smime = message.smime.clone().or(current.smime);
            let to_addrs = encode_addr_list(&to_addrs)?;
            let cc_addrs = encode_addr_list(&cc_addrs)?;
            conn.execute(
                "UPDATE message SET
                     subject = ?1,
                     from_addr = ?2,
                     to_addrs = ?3,
                     cc_addrs = ?4,
                     received_at = ?5,
                     read = ?6,
                     importance = ?7,
                     message_class = ?8,
                     body_text = ?9,
                     body_state = ?10,
                     has_attachments = ?11,
                     smime = ?12,
                     body_html = ?13,
                     html_state = ?14,
                     body_is_html = ?15
                 WHERE id = ?16",
                params![
                    subject,
                    from_addr,
                    to_addrs,
                    cc_addrs,
                    received_at,
                    read,
                    importance,
                    message_class,
                    body_text,
                    body_state,
                    has_attachments,
                    smime,
                    body_html,
                    html_state,
                    if body_is_html { 1 } else { 0 },
                    current.id,
                ],
            )?;
            current.id
        }
    };

    // 仅当响应显式包含 Attachments（或新行）时替换附件集合；
    // 仅按相同 file_reference 且为绝对路径保留 local_path；绝不以同名沿用旧字节。
    let replace_attachments = is_new || message.present.attachments;
    if replace_attachments {
        let mut existing_by_ref: HashMap<String, Option<String>> = HashMap::new();
        {
            let mut stmt = conn.prepare(
                "SELECT file_reference, local_path FROM attachment WHERE message_id = ?1",
            )?;
            let rows = stmt.query_map(params![message_id], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
            })?;
            for row in rows {
                let (file_reference, local_path) = row?;
                existing_by_ref.insert(file_reference, local_path);
            }
        }
        conn.execute(
            "DELETE FROM attachment WHERE message_id = ?1",
            params![message_id],
        )?;
        let mut seen = HashSet::new();
        for attachment in &message.attachments {
            if attachment.file_reference.trim().is_empty() {
                continue;
            }
            if !seen.insert(attachment.file_reference.clone()) {
                continue;
            }
            let local_path = existing_by_ref
                .get(&attachment.file_reference)
                .cloned()
                .flatten()
                .filter(|path| std::path::Path::new(path).is_absolute());
            conn.execute(
                "INSERT INTO attachment (
                     message_id, display_name, file_reference, size, is_inline, content_id, local_path
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    message_id,
                    attachment.display_name,
                    attachment.file_reference,
                    attachment.size.map(i64::from),
                    attachment.is_inline,
                    attachment.content_id,
                    local_path,
                ],
            )?;
        }
    }
    Ok(message_id)
}

fn normalize_received_at(raw: Option<&str>) -> Option<&str> {
    raw.map(str::trim).filter(|value| !value.is_empty())
}

/// 合并 HTML 状态：与 [`merge_body`] 语义一致——空/仅空白 HTML 不覆盖；已有 full 永不降级；
/// `missing` 不覆盖已有 `partial`。
fn merge_html(
    old_html: Option<&str>,
    old_state: &str,
    new_html: &str,
    new_state: &str,
) -> (Option<String>, String) {
    if !is_non_whitespace_html(new_html) {
        return (old_html.map(str::to_string), old_state.to_string());
    }
    if old_state == BODY_STATE_FULL && new_state != BODY_STATE_FULL {
        return (old_html.map(str::to_string), BODY_STATE_FULL.to_string());
    }
    match new_state {
        BODY_STATE_FULL => (Some(new_html.to_string()), BODY_STATE_FULL.to_string()),
        BODY_STATE_PARTIAL => (Some(new_html.to_string()), BODY_STATE_PARTIAL.to_string()),
        BODY_STATE_MISSING => {
            if old_state == BODY_STATE_PARTIAL {
                (old_html.map(str::to_string), BODY_STATE_PARTIAL.to_string())
            } else {
                (None, BODY_STATE_MISSING.to_string())
            }
        }
        other => (Some(new_html.to_string()), other.to_string()),
    }
}

fn merge_body(
    old_state: &str,
    old_text: Option<&str>,
    new_state: &str,
    new_text: Option<&str>,
) -> (Option<String>, String) {
    if old_state == BODY_STATE_FULL && new_state != BODY_STATE_FULL {
        return (old_text.map(str::to_string), BODY_STATE_FULL.to_string());
    }
    match new_state {
        BODY_STATE_FULL => (new_text.map(str::to_string), BODY_STATE_FULL.to_string()),
        BODY_STATE_PARTIAL => {
            let text = new_text
                .map(str::to_string)
                .or_else(|| old_text.map(str::to_string));
            (text, BODY_STATE_PARTIAL.to_string())
        }
        BODY_STATE_MISSING => {
            if old_state == BODY_STATE_PARTIAL {
                (old_text.map(str::to_string), BODY_STATE_PARTIAL.to_string())
            } else {
                (None, BODY_STATE_MISSING.to_string())
            }
        }
        other => (new_text.map(str::to_string), other.to_string()),
    }
}

fn delete_message_on(conn: &Connection, folder_id: i64, server_id: &str) -> Result<usize> {
    let deleted = conn.execute(
        "DELETE FROM message WHERE folder_id = ?1 AND server_id = ?2",
        params![folder_id, server_id],
    )?;
    Ok(deleted)
}

fn attachments_for(conn: &Connection, message_id: i64) -> Result<Vec<StoredAttachment>> {
    let mut stmt = conn.prepare(
        "SELECT id, display_name, file_reference, size, is_inline, content_id, local_path
         FROM attachment WHERE message_id = ?1 ORDER BY id ASC",
    )?;
    let rows = stmt.query_map(params![message_id], |row| {
        let raw_size: Option<i64> = row.get(3)?;
        let raw_inline: i64 = row.get(4)?;
        Ok(StoredAttachment {
            id: row.get(0)?,
            display_name: row.get(1)?,
            file_reference: row.get(2)?,
            size: raw_size.and_then(|value| u32::try_from(value).ok()),
            is_inline: raw_inline != 0,
            content_id: row.get(5)?,
            local_path: row.get(6)?,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

fn escape_like(term: &str) -> String {
    let mut out = String::with_capacity(term.len());
    for ch in term.chars() {
        match ch {
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(test)]
fn test_abs_path(name: &str) -> String {
    std::env::temp_dir()
        .join("eas-cli-store-path-tests")
        .join(name)
        .to_string_lossy()
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempDb {
        dir: PathBuf,
        path: PathBuf,
    }

    impl TempDb {
        fn new(name: &str) -> Self {
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "eas-cli-store-test-{}-{}-{}",
                std::process::id(),
                id,
                name
            ));
            let _ = fs::remove_dir_all(&dir);
            let path = dir.join("nested").join("eas.db");
            Self { dir, path }
        }
    }

    impl Drop for TempDb {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn sample_folder(server_id: &str, name: &str, folder_type: u8) -> Folder {
        Folder {
            server_id: server_id.to_string(),
            parent_id: "0".to_string(),
            display_name: name.to_string(),
            folder_type,
        }
    }

    fn sample_message(server_id: &str) -> NewMessage {
        NewMessage {
            server_id: server_id.to_string(),
            subject: Some("Hello".to_string()),
            from_addr: Some("Alice <alice@example.com>".to_string()),
            to_addrs: vec![
                "bob@example.com".to_string(),
                "carol@example.com".to_string(),
            ],
            cc_addrs: vec!["dave@example.com".to_string()],
            received_at: Some("2026-12-20T10:00:00.000Z".to_string()),
            read: false,
            importance: 2,
            message_class: Some("IPM.Note".to_string()),
            body_text: Some("body text".to_string()),
            body_state: BODY_STATE_FULL.to_string(),
            has_attachments: false,
            smime: None,
            attachments: Vec::new(),
            present: PresentFields::all(),
        }
    }

    fn setup() -> (TempDb, Store, i64, i64) {
        let db = TempDb::new("setup");
        let store = Store::open(&db.path).expect("open store");
        let account_id = store
            .upsert_account(
                "alice@example.com",
                "mail.example.com",
                "eascli-12345678",
                "eascli",
            )
            .expect("upsert account");
        let folders = store
            .upsert_folders(account_id, &[sample_folder("1", "收件箱", 2)])
            .expect("upsert folders");
        let folder_id = folders[0].id;
        (db, store, account_id, folder_id)
    }

    fn identity_for(store: &Store, message_id: i64) -> MessageIdentity {
        let message = store.get_message(message_id).unwrap().unwrap();
        let folder = store.folder_by_id(message.folder_id).unwrap().unwrap();
        MessageIdentity::new(folder.account_id, &message)
    }

    fn missing_identity(account_id: i64, folder_id: i64) -> MessageIdentity {
        MessageIdentity {
            account_id,
            folder_id,
            message_id: 999_999,
            server_id: "1:missing".to_string(),
        }
    }

    #[test]
    fn open_creates_schema_and_reopen_is_idempotent() {
        let db = TempDb::new("schema");
        assert!(!db.path.exists());
        {
            let store = Store::open(&db.path).expect("open");
            let version: i64 = store
                .conn
                .query_row("PRAGMA user_version", [], |row| row.get(0))
                .unwrap();
            assert_eq!(version, schema::SCHEMA_VERSION);
            let fk: i64 = store
                .conn
                .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
                .unwrap();
            assert_eq!(fk, 1);
            for table in [
                "account",
                "folder",
                "sync_state",
                "message",
                "attachment",
                "cert_cache",
            ] {
                let count: i64 = store
                    .conn
                    .query_row(
                        "SELECT count(*) FROM sqlite_master WHERE type='table' AND name=?1",
                        params![table],
                        |row| row.get(0),
                    )
                    .unwrap();
                assert_eq!(count, 1, "missing table {table}");
            }
            store
                .upsert_account(
                    "alice@example.com",
                    "mail.example.com",
                    "eascli-12345678",
                    "eascli",
                )
                .unwrap();
        }
        assert!(db.path.is_file());
        // 重开不丢数据。
        let store = Store::open(&db.path).expect("reopen");
        assert!(store
            .account_by_email("alice@example.com")
            .unwrap()
            .is_some());
    }

    #[test]
    fn default_paths_end_with_expected_names() {
        if let Some(path) = default_db_path() {
            assert!(path.ends_with("eas-cli/eas.db"));
        }
        if let Some(path) = default_attachments_dir() {
            assert!(path.ends_with("eas-cli/attachments"));
        }
    }

    #[test]
    fn upsert_account_is_idempotent_and_updates_fields() {
        let db = TempDb::new("account");
        let store = Store::open(&db.path).unwrap();
        let first = store
            .upsert_account(
                "alice@example.com",
                "mail.example.com",
                "eascli-aaaaaaaa",
                "eascli",
            )
            .unwrap();
        let created_at = store
            .account_by_email("alice@example.com")
            .unwrap()
            .unwrap()
            .created_at;
        let second = store
            .upsert_account(
                "alice@example.com",
                "new.example.com",
                "eascli-bbbbbbbb",
                "other",
            )
            .unwrap();
        assert_eq!(first, second);
        let account = store
            .account_by_email("alice@example.com")
            .unwrap()
            .unwrap();
        assert_eq!(account.id, first);
        assert_eq!(account.server, "new.example.com");
        assert_eq!(account.device_id, "eascli-bbbbbbbb");
        assert_eq!(account.device_type, "other");
        assert_eq!(account.created_at, created_at);
        assert!(store
            .account_by_email("nobody@example.com")
            .unwrap()
            .is_none());
    }

    #[test]
    fn upsert_folders_preserves_local_ids_and_lists() {
        let db = TempDb::new("folders");
        let store = Store::open(&db.path).unwrap();
        let account_id = store
            .upsert_account(
                "alice@example.com",
                "mail.example.com",
                "eascli-12345678",
                "eascli",
            )
            .unwrap();
        let first = store
            .upsert_folders(
                account_id,
                &[
                    sample_folder("1", "收件箱", 2),
                    sample_folder("5", "垃圾邮件", 12),
                ],
            )
            .unwrap();
        assert_eq!(first.len(), 2);
        let inbox_id = first[0].id;
        let junk_id = first[1].id;

        let second = store
            .upsert_folders(
                account_id,
                &[
                    sample_folder("1", "Inbox Renamed", 2),
                    sample_folder("3", "已发送", 5),
                ],
            )
            .unwrap();
        assert_eq!(second.len(), 3);
        let inbox = second.iter().find(|f| f.server_id == "1").unwrap();
        assert_eq!(inbox.id, inbox_id);
        assert_eq!(inbox.name, "Inbox Renamed");
        assert_eq!(
            second.iter().find(|f| f.server_id == "5").unwrap().id,
            junk_id
        );

        assert_eq!(
            store
                .find_folder_by_name_or_id(account_id, "1")
                .unwrap()
                .unwrap()
                .id,
            inbox_id
        );
        assert_eq!(
            store
                .find_folder_by_name_or_id(account_id, "inbox renamed")
                .unwrap()
                .unwrap()
                .id,
            inbox_id
        );
        assert_eq!(
            store.folder_by_type(account_id, 5).unwrap().unwrap().name,
            "已发送"
        );
        assert!(store
            .find_folder_by_name_or_id(account_id, "missing")
            .unwrap()
            .is_none());
        assert_eq!(
            store.folder_by_id(inbox_id).unwrap().unwrap().server_id,
            "1"
        );
    }

    #[test]
    fn sync_key_save_get_clear() {
        let (_db, store, _aid, folder_id) = setup();
        assert_eq!(store.get_sync_key(folder_id).unwrap(), None);
        store.save_sync_key(folder_id, "10").unwrap();
        assert_eq!(
            store.get_sync_key(folder_id).unwrap().as_deref(),
            Some("10")
        );
        store.save_sync_key(folder_id, "11").unwrap();
        assert_eq!(
            store.get_sync_key(folder_id).unwrap().as_deref(),
            Some("11")
        );
        store.clear_sync_key(folder_id).unwrap();
        assert_eq!(store.get_sync_key(folder_id).unwrap(), None);
        // 再次 clear 不报错。
        store.clear_sync_key(folder_id).unwrap();
    }

    #[test]
    fn upsert_message_is_idempotent_and_updates_fields() {
        let (_db, store, _aid, folder_id) = setup();
        let mut message = sample_message("server-1");
        let id = store.upsert_message(folder_id, &message).unwrap();
        let stored = store.get_message(id).unwrap().unwrap();
        assert_eq!(stored.server_id, "server-1");
        assert_eq!(stored.subject.as_deref(), Some("Hello"));
        assert_eq!(
            stored.to_addrs,
            vec!["bob@example.com", "carol@example.com"]
        );
        assert_eq!(stored.cc_addrs, vec!["dave@example.com"]);
        assert!(!stored.read);
        assert_eq!(stored.importance, 2);
        assert_eq!(stored.body_state, BODY_STATE_FULL);

        message.subject = Some("Updated".to_string());
        message.read = true;
        message.importance = 1;
        message.body_text = Some("new body".to_string());
        let id2 = store.upsert_message(folder_id, &message).unwrap();
        assert_eq!(id, id2);
        let stored = store.get_message(id).unwrap().unwrap();
        assert_eq!(stored.subject.as_deref(), Some("Updated"));
        assert!(stored.read);
        assert_eq!(stored.importance, 1);
        assert_eq!(stored.body_text.as_deref(), Some("new body"));

        // (folder_id, server_id) 唯一：同 server_id 不同 folder 是新消息。
        let other_folder = store
            .upsert_folders(
                store
                    .account_by_email("alice@example.com")
                    .unwrap()
                    .unwrap()
                    .id,
                &[sample_folder("5", "垃圾邮件", 12)],
            )
            .unwrap()
            .into_iter()
            .find(|f| f.server_id == "5")
            .unwrap();
        let other_id = store.upsert_message(other_folder.id, &message).unwrap();
        assert_ne!(id, other_id);
    }

    #[test]
    fn upsert_message_replaces_attachments_and_preserves_local_path() {
        let (_db, store, _aid, folder_id) = setup();
        let mut message = sample_message("server-att");
        message.attachments = vec![
            NewAttachment {
                display_name: Some("a.txt".to_string()),
                file_reference: "ref-a".to_string(),
                size: Some(10),
                is_inline: false,
                content_id: None,
            },
            NewAttachment {
                display_name: Some("a-dup.txt".to_string()),
                file_reference: "ref-a".to_string(),
                size: Some(11),
                is_inline: true,
                content_id: Some("cid-1".to_string()),
            },
            NewAttachment {
                display_name: Some("b.pdf".to_string()),
                file_reference: "ref-b".to_string(),
                size: None,
                is_inline: true,
                content_id: Some("cid-2".to_string()),
            },
        ];
        message.has_attachments = true;
        let id = store.upsert_message(folder_id, &message).unwrap();
        let stored = store.get_message(id).unwrap().unwrap();
        assert_eq!(stored.attachments.len(), 2);
        assert_eq!(stored.attachments[0].display_name.as_deref(), Some("a.txt"));
        assert_eq!(stored.attachments[0].file_reference, "ref-a");
        assert_eq!(stored.attachments[0].size, Some(10));
        assert!(!stored.attachments[0].is_inline);
        assert_eq!(stored.attachments[1].display_name.as_deref(), Some("b.pdf"));
        assert_eq!(stored.attachments[1].content_id.as_deref(), Some("cid-2"));
        assert!(stored.has_attachments);

        // 模拟已下载的 local_path。
        let existing_local_path = test_abs_path("eas-attachments/x/ref-a");
        store
            .conn
            .execute(
                "UPDATE attachment SET local_path = ?1 WHERE file_reference = 'ref-a'",
                [&existing_local_path],
            )
            .unwrap();

        // 重新同步：ref-a 保留 local_path，ref-b 消失，ref-c 新增。
        message.attachments = vec![
            NewAttachment {
                display_name: Some("a.txt".to_string()),
                file_reference: "ref-a".to_string(),
                size: Some(12),
                is_inline: false,
                content_id: None,
            },
            NewAttachment {
                display_name: Some("c.txt".to_string()),
                file_reference: "ref-c".to_string(),
                size: Some(3),
                is_inline: false,
                content_id: None,
            },
        ];
        let id2 = store.upsert_message(folder_id, &message).unwrap();
        assert_eq!(id, id2);
        let stored = store.get_message(id).unwrap().unwrap();
        assert_eq!(stored.attachments.len(), 2);
        let ref_a = stored
            .attachments
            .iter()
            .find(|a| a.file_reference == "ref-a")
            .unwrap();
        assert_eq!(
            ref_a.local_path.as_deref(),
            Some(existing_local_path.as_str())
        );
        assert_eq!(ref_a.size, Some(12));
        assert!(stored
            .attachments
            .iter()
            .any(|a| a.file_reference == "ref-c"));

        // 空附件列表清空旧附件。
        message.attachments.clear();
        message.has_attachments = false;
        store.upsert_message(folder_id, &message).unwrap();
        assert!(store
            .get_message(id)
            .unwrap()
            .unwrap()
            .attachments
            .is_empty());
    }

    #[test]
    fn delete_message_cascades_attachments() {
        let (_db, store, _aid, folder_id) = setup();
        let mut message = sample_message("server-del");
        message.attachments = vec![NewAttachment {
            display_name: Some("a.txt".to_string()),
            file_reference: "ref-a".to_string(),
            size: Some(1),
            is_inline: false,
            content_id: None,
        }];
        let id = store.upsert_message(folder_id, &message).unwrap();

        assert_eq!(store.delete_message(folder_id, "other").unwrap(), 0);
        assert_eq!(store.delete_message(folder_id, "server-del").unwrap(), 1);
        assert!(store.get_message(id).unwrap().is_none());
        let attachment_count: i64 = store
            .conn
            .query_row("SELECT count(*) FROM attachment", [], |row| row.get(0))
            .unwrap();
        assert_eq!(attachment_count, 0);
        // 再次删除无副作用。
        assert_eq!(store.delete_message(folder_id, "server-del").unwrap(), 0);
    }

    #[test]
    fn update_message_body_marks_full() {
        let (_db, store, aid, folder_id) = setup();
        let mut message = sample_message("server-body");
        message.body_text = Some("part".to_string());
        message.body_state = BODY_STATE_PARTIAL.to_string();
        let id = store.upsert_message(folder_id, &message).unwrap();
        assert!(store
            .update_message_body(&identity_for(&store, id), "full body")
            .unwrap());
        let stored = store.get_message(id).unwrap().unwrap();
        assert_eq!(stored.body_text.as_deref(), Some("full body"));
        assert_eq!(stored.body_state, BODY_STATE_FULL);
        assert!(!store
            .update_message_body(&missing_identity(aid, folder_id), "x")
            .unwrap());
    }

    #[test]
    fn import_incomplete_sentinel_survives_body_html_reply_and_sync_updates() {
        let (_db, store, _aid, folder_id) = setup();
        let mut message = sample_message("import-sentinel");
        message.body_text = Some("projection".to_string());
        message.body_state = BODY_STATE_IMPORT_INCOMPLETE.to_string();
        let id = store.upsert_message(folder_id, &message).unwrap();
        let identity = identity_for(&store, id);

        assert!(store.update_message_body(&identity, "read full").unwrap());
        let stored = store.get_message(id).unwrap().unwrap();
        assert_eq!(stored.body_text.as_deref(), Some("read full"));
        assert_eq!(stored.body_state, BODY_STATE_IMPORT_INCOMPLETE);

        assert!(store
            .update_message_body_with_state(&identity, "reply partial", BODY_STATE_PARTIAL)
            .unwrap());
        let stored = store.get_message(id).unwrap().unwrap();
        assert_eq!(stored.body_text.as_deref(), Some("reply partial"));
        assert_eq!(stored.body_state, BODY_STATE_IMPORT_INCOMPLETE);

        assert_eq!(
            store
                .update_message_html_and_body(
                    &identity,
                    "<p>reply html</p>",
                    BODY_STATE_FULL,
                    "reply html text",
                    BODY_STATE_FULL,
                )
                .unwrap(),
            HtmlUpdateOutcome::Updated
        );
        let stored = store.get_message(id).unwrap().unwrap();
        assert_eq!(stored.body_html.as_deref(), Some("<p>reply html</p>"));
        assert_eq!(stored.html_state, BODY_STATE_FULL);
        assert_eq!(stored.body_text.as_deref(), Some("reply html text"));
        assert_eq!(stored.body_state, BODY_STATE_IMPORT_INCOMPLETE);

        assert_eq!(
            store
                .update_message_html(&identity, "<p>html only</p>", BODY_STATE_FULL)
                .unwrap(),
            HtmlUpdateOutcome::Updated
        );
        let stored = store.get_message(id).unwrap().unwrap();
        assert_eq!(stored.body_html.as_deref(), Some("<p>html only</p>"));
        assert_eq!(stored.body_state, BODY_STATE_IMPORT_INCOMPLETE);

        let mut sync = sample_message("import-sentinel");
        sync.body_text = Some("sync body".to_string());
        sync.body_state = BODY_STATE_FULL.to_string();
        sync.has_attachments = true;
        assert_eq!(store.upsert_message(folder_id, &sync).unwrap(), id);
        let stored = store.get_message(id).unwrap().unwrap();
        assert_eq!(stored.body_text.as_deref(), Some("sync body"));
        assert!(stored.has_attachments);
        assert_eq!(stored.body_state, BODY_STATE_IMPORT_INCOMPLETE);
    }

    #[test]
    fn list_messages_filters_orders_and_searches() {
        let (_db, store, _aid, folder_id) = setup();
        let mut first = sample_message("m1");
        first.subject = Some("Alpha report".to_string());
        first.from_addr = Some("alice@example.com".to_string());
        first.received_at = Some("2026-12-18T10:00:00.000Z".to_string());
        first.read = false;
        first.body_text = Some("quarterly numbers".to_string());
        store.upsert_message(folder_id, &first).unwrap();

        let mut second = sample_message("m2");
        second.subject = Some("Beta 100%".to_string());
        second.from_addr = Some("bob@example.com".to_string());
        second.received_at = Some("2026-12-20T10:00:00.000Z".to_string());
        second.read = true;
        second.body_text = Some("hello world".to_string());
        store.upsert_message(folder_id, &second).unwrap();

        let mut third = sample_message("m3");
        third.subject = Some("Gamma".to_string());
        third.from_addr = Some("carol@example.com".to_string());
        third.received_at = Some("2026-12-20T10:00:00.000Z".to_string());
        third.read = false;
        third.body_text = Some("secret body".to_string());
        store.upsert_message(folder_id, &third).unwrap();

        let all = store.list_messages(folder_id, false, None, None).unwrap();
        assert_eq!(
            all.iter().map(|m| m.server_id.as_str()).collect::<Vec<_>>(),
            vec!["m3", "m2", "m1"]
        );
        let limited = store
            .list_messages(folder_id, false, Some(2), None)
            .unwrap();
        assert_eq!(limited.len(), 2);
        assert_eq!(limited[0].server_id, "m3");

        let unread = store.list_messages(folder_id, true, None, None).unwrap();
        assert_eq!(
            unread
                .iter()
                .map(|m| m.server_id.as_str())
                .collect::<Vec<_>>(),
            vec!["m3", "m1"]
        );

        let by_subject = store
            .list_messages(folder_id, false, None, Some("report"))
            .unwrap();
        assert_eq!(by_subject.len(), 1);
        assert_eq!(by_subject[0].server_id, "m1");

        let by_from = store
            .list_messages(folder_id, false, None, Some("BOB@"))
            .unwrap();
        assert_eq!(by_from.len(), 1);
        assert_eq!(by_from[0].server_id, "m2");

        let by_body = store
            .list_messages(folder_id, false, None, Some("secret"))
            .unwrap();
        assert_eq!(by_body.len(), 1);
        assert_eq!(by_body[0].server_id, "m3");

        // LIKE 通配符按字面量处理。
        let percent = store
            .list_messages(folder_id, false, None, Some("100%"))
            .unwrap();
        assert_eq!(percent.len(), 1);
        assert_eq!(percent[0].server_id, "m2");
        assert!(
            store
                .list_messages(folder_id, false, None, Some("%"))
                .unwrap()
                .len()
                == 1
        );
        assert!(store
            .list_messages(folder_id, false, None, Some("notthere"))
            .unwrap()
            .is_empty());
        assert_eq!(
            store
                .list_messages(folder_id, false, Some(0), None)
                .unwrap()
                .len(),
            0
        );
    }

    #[test]
    fn sequence_numbering_orders_ranks_and_isolates_folders() {
        let (_db, store, account_id, inbox_id) = setup();
        let junk_id = store
            .upsert_folders(account_id, &[sample_folder("5", "垃圾邮件", 12)])
            .unwrap()
            .into_iter()
            .find(|folder| folder.server_id == "5")
            .unwrap()
            .id;
        let insert = |folder_id: i64,
                      server_id: &str,
                      received_at: Option<&str>,
                      read: bool,
                      subject: &str| {
            let mut message = sample_message(server_id);
            message.received_at = received_at.map(str::to_string);
            message.read = read;
            message.subject = Some(subject.to_string());
            store.upsert_message(folder_id, &message).unwrap()
        };
        let id_new = insert(
            inbox_id,
            "m-new",
            Some("2026-12-21T00:00:00Z"),
            false,
            "needle newest",
        );
        let id_tie_a = insert(
            inbox_id,
            "m-tie-a",
            Some("2026-12-20T10:00:00Z"),
            true,
            "tie a",
        );
        let id_tie_b = insert(
            inbox_id,
            "m-tie-b",
            Some("2026-12-20T10:00:00Z"),
            false,
            "tie b",
        );
        let id_old = insert(
            inbox_id,
            "m-old",
            Some("2026-12-18T00:00:00Z"),
            false,
            "old",
        );
        let id_null = insert(inbox_id, "m-null", None, false, "no date");
        let id_junk = insert(
            junk_id,
            "j-new",
            Some("2027-01-01T00:00:00Z"),
            false,
            "junk",
        );

        let all = store
            .list_messages_ranked(inbox_id, false, None, None, false)
            .unwrap();
        assert_eq!(
            all.iter().map(|item| item.seq).collect::<Vec<_>>(),
            vec![1, 2, 3, 4, 5]
        );
        assert_eq!(
            all.iter()
                .map(|item| item.message.server_id.as_str())
                .collect::<Vec<_>>(),
            vec!["m-new", "m-tie-b", "m-tie-a", "m-old", "m-null"]
        );
        assert_eq!(
            all.iter().map(|item| item.message.id).collect::<Vec<_>>(),
            vec![id_new, id_tie_b, id_tie_a, id_old, id_null]
        );
        // JSON 平铺：同时含 seq 与原消息字段。
        let value = serde_json::to_value(&all[0]).unwrap();
        assert_eq!(value["seq"], 1);
        assert_eq!(value["id"], id_new);
        assert_eq!(value["server_id"], "m-new");
        assert_eq!(value["folder_id"], inbox_id);

        // --reverse：旧→新（NULL 时间在降序最后，因此逆序最前），seq 仍为降序排名。
        let reversed = store
            .list_messages_ranked(inbox_id, false, None, None, true)
            .unwrap();
        assert_eq!(
            reversed
                .iter()
                .map(|item| item.message.server_id.as_str())
                .collect::<Vec<_>>(),
            vec!["m-null", "m-old", "m-tie-a", "m-tie-b", "m-new"]
        );
        assert_eq!(
            reversed.iter().map(|item| item.seq).collect::<Vec<_>>(),
            vec![5, 4, 3, 2, 1]
        );

        // -n 在展示排序后取前 N 条。
        let top2 = store
            .list_messages_ranked(inbox_id, false, Some(2), None, false)
            .unwrap();
        assert_eq!(
            top2.iter()
                .map(|item| (item.seq, item.message.server_id.as_str()))
                .collect::<Vec<_>>(),
            vec![(1, "m-new"), (2, "m-tie-b")]
        );
        let oldest2 = store
            .list_messages_ranked(inbox_id, false, Some(2), None, true)
            .unwrap();
        assert_eq!(
            oldest2
                .iter()
                .map(|item| (item.seq, item.message.server_id.as_str()))
                .collect::<Vec<_>>(),
            vec![(5, "m-null"), (4, "m-old")]
        );

        // 过滤不改变 seq。
        let unread = store
            .list_messages_ranked(inbox_id, true, None, None, false)
            .unwrap();
        assert_eq!(
            unread
                .iter()
                .map(|item| (item.seq, item.message.server_id.as_str()))
                .collect::<Vec<_>>(),
            vec![(1, "m-new"), (2, "m-tie-b"), (4, "m-old"), (5, "m-null")]
        );
        let searched = store
            .list_messages_ranked(inbox_id, false, None, Some("old"), false)
            .unwrap();
        assert_eq!(
            searched
                .iter()
                .map(|item| (item.seq, item.message.server_id.as_str()))
                .collect::<Vec<_>>(),
            vec![(4, "m-old")]
        );

        // 单条按 seq 查找与反查（含越界/0/NULL 时间排在最后）。
        assert_eq!(
            store.message_by_seq(inbox_id, 1).unwrap().unwrap().id,
            id_new
        );
        assert_eq!(
            store.message_by_seq(inbox_id, 5).unwrap().unwrap().id,
            id_null
        );
        assert!(store.message_by_seq(inbox_id, 0).unwrap().is_none());
        assert!(store.message_by_seq(inbox_id, 6).unwrap().is_none());
        assert_eq!(store.message_seq(inbox_id, id_new).unwrap(), Some(1));
        assert_eq!(store.message_seq(inbox_id, id_null).unwrap(), Some(5));
        assert_eq!(store.message_seq(inbox_id, id_junk).unwrap(), None);
        assert_eq!(
            store.message_by_seq(junk_id, 1).unwrap().unwrap().id,
            id_junk
        );
        assert_eq!(store.message_seq(junk_id, id_junk).unwrap(), Some(1));
        assert_eq!(store.message_count(inbox_id).unwrap(), 5);
        assert_eq!(store.message_count(junk_id).unwrap(), 1);
        assert_eq!(
            store
                .list_messages_ranked(junk_id, false, None, None, false)
                .unwrap()
                .iter()
                .map(|item| item.message.id)
                .collect::<Vec<_>>(),
            vec![id_junk]
        );
    }

    #[test]
    fn server_id_prefix_lookup() {
        let (_db, store, _aid, folder_id) = setup();
        for sid in ["1:abc", "1:abd", "2:xyz"] {
            store
                .upsert_message(folder_id, &sample_message(sid))
                .unwrap();
        }
        let unique = store.find_messages_by_server_id_prefix("2:", None).unwrap();
        assert_eq!(unique.len(), 1);
        assert_eq!(unique[0].server_id, "2:xyz");

        let many = store
            .find_messages_by_server_id_prefix("1:ab", None)
            .unwrap();
        assert_eq!(many.len(), 2);

        assert!(store
            .find_messages_by_server_id_prefix("", None)
            .unwrap()
            .is_empty());
        assert!(store
            .find_messages_by_server_id_prefix("nope", None)
            .unwrap()
            .is_empty());

        // 大小写敏感前缀。
        assert!(store
            .find_messages_by_server_id_prefix("1:A", None)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn apply_sync_page_is_atomic_and_updates_key_and_last_sync() {
        let (_db, store, _aid, folder_id) = setup();
        let mut m1 = sample_message("a");
        m1.attachments = vec![NewAttachment {
            display_name: Some("x".to_string()),
            file_reference: "ref-x".to_string(),
            size: Some(1),
            is_inline: false,
            content_id: None,
        }];
        let m2 = sample_message("b");
        store
            .apply_sync_page(
                folder_id,
                Some("20"),
                &[m1],
                &[m2],
                &[],
                "2026-12-22T01:02:03Z",
            )
            .unwrap();
        assert_eq!(
            store.get_sync_key(folder_id).unwrap().as_deref(),
            Some("20")
        );
        assert_eq!(
            store
                .folder_by_id(folder_id)
                .unwrap()
                .unwrap()
                .last_sync
                .as_deref(),
            Some("2026-12-22T01:02:03Z")
        );
        assert_eq!(
            store
                .list_messages(folder_id, false, None, None)
                .unwrap()
                .len(),
            2
        );

        // 删除与 key 更新同一事务。
        store
            .apply_sync_page(
                folder_id,
                Some("21"),
                &[],
                &[],
                &["a".to_string(), "missing".to_string()],
                "2026-12-22T01:03:00Z",
            )
            .unwrap();
        assert_eq!(
            store.get_sync_key(folder_id).unwrap().as_deref(),
            Some("21")
        );
        let remaining = store.list_messages(folder_id, false, None, None).unwrap();
        assert_eq!(
            remaining
                .iter()
                .map(|m| m.server_id.as_str())
                .collect::<Vec<_>>(),
            vec!["b"]
        );

        // sync_key 为 None 时保留原 key。
        store
            .apply_sync_page(folder_id, None, &[], &[], &[], "2026-12-22T01:04:00Z")
            .unwrap();
        assert_eq!(
            store.get_sync_key(folder_id).unwrap().as_deref(),
            Some("21")
        );
    }
    #[test]
    fn partial_message_update_preserves_absent_fields_body_attachments_and_local_path() {
        let (_db, store, _aid, folder_id) = setup();
        let mut message = sample_message("server-partial");
        message.subject = Some("Original subject".to_string());
        message.body_text = Some("full original body".to_string());
        message.body_state = BODY_STATE_FULL.to_string();
        message.attachments = vec![NewAttachment {
            display_name: Some("a.txt".to_string()),
            file_reference: "ref-a".to_string(),
            size: Some(10),
            is_inline: false,
            content_id: None,
        }];
        message.has_attachments = true;
        let id = store.upsert_message(folder_id, &message).unwrap();
        store
            .conn
            .execute(
                "UPDATE attachment SET local_path = 'attachments/x/ref-a' WHERE message_id = ?1",
                params![id],
            )
            .unwrap();

        // 只显式提供 Read=true 的局部更新：其余字段、正文、附件全部保持。
        let read_only = NewMessage {
            server_id: "server-partial".to_string(),
            read: true,
            present: PresentFields {
                read: true,
                ..PresentFields::none()
            },
            ..NewMessage::default()
        };
        assert_eq!(store.upsert_message(folder_id, &read_only).unwrap(), id);
        let stored = store.get_message(id).unwrap().unwrap();
        assert!(stored.read);
        assert_eq!(stored.subject.as_deref(), Some("Original subject"));
        assert_eq!(
            stored.from_addr.as_deref(),
            Some("Alice <alice@example.com>")
        );
        assert_eq!(
            stored.to_addrs,
            vec![
                "bob@example.com".to_string(),
                "carol@example.com".to_string()
            ]
        );
        assert_eq!(stored.cc_addrs, vec!["dave@example.com".to_string()]);
        assert_eq!(stored.importance, 2);
        assert_eq!(stored.message_class.as_deref(), Some("IPM.Note"));
        assert_eq!(stored.body_text.as_deref(), Some("full original body"));
        assert_eq!(stored.body_state, BODY_STATE_FULL);
        assert!(stored.has_attachments);
        assert_eq!(stored.attachments.len(), 1);
        assert_eq!(
            stored.attachments[0].local_path.as_deref(),
            Some("attachments/x/ref-a")
        );

        // 局部 Body 为 partial/missing 不得把已有 full 降级。
        for state in [BODY_STATE_PARTIAL, BODY_STATE_MISSING] {
            let body_patch = NewMessage {
                server_id: "server-partial".to_string(),
                body_text: None,
                body_state: state.to_string(),
                present: PresentFields {
                    body: true,
                    ..PresentFields::none()
                },
                ..NewMessage::default()
            };
            store.upsert_message(folder_id, &body_patch).unwrap();
            let stored = store.get_message(id).unwrap().unwrap();
            assert_eq!(stored.body_state, BODY_STATE_FULL);
            assert_eq!(stored.body_text.as_deref(), Some("full original body"));
            assert_eq!(stored.attachments.len(), 1);
        }

        // 显式 Read=0 必须更新为未读。
        let unread = NewMessage {
            server_id: "server-partial".to_string(),
            read: false,
            present: PresentFields {
                read: true,
                ..PresentFields::none()
            },
            ..NewMessage::default()
        };
        store.upsert_message(folder_id, &unread).unwrap();
        assert!(!store.get_message(id).unwrap().unwrap().read);

        // 显式 Attachments 替换集合；file_reference 变化时不得按同名复用 local_path。
        let attachments_patch = NewMessage {
            server_id: "server-partial".to_string(),
            has_attachments: true,
            attachments: vec![NewAttachment {
                display_name: Some("a.txt".to_string()),
                file_reference: "ref-a-new".to_string(),
                size: Some(11),
                is_inline: false,
                content_id: None,
            }],
            present: PresentFields {
                attachments: true,
                ..PresentFields::none()
            },
            ..NewMessage::default()
        };
        store.upsert_message(folder_id, &attachments_patch).unwrap();
        let stored = store.get_message(id).unwrap().unwrap();
        assert_eq!(stored.attachments.len(), 1);
        assert_eq!(stored.attachments[0].file_reference, "ref-a-new");
        assert_eq!(stored.attachments[0].local_path, None);

        // Body 完整升级/更新：full 显式提供新正文时更新。
        let full_patch = NewMessage {
            server_id: "server-partial".to_string(),
            body_text: Some("full updated body".to_string()),
            body_state: BODY_STATE_FULL.to_string(),
            present: PresentFields {
                body: true,
                ..PresentFields::none()
            },
            ..NewMessage::default()
        };
        store.upsert_message(folder_id, &full_patch).unwrap();
        let stored = store.get_message(id).unwrap().unwrap();
        assert_eq!(stored.body_text.as_deref(), Some("full updated body"));
        assert_eq!(stored.body_state, BODY_STATE_FULL);
    }

    #[test]
    fn partial_update_without_attachments_preserves_existing_attachments() {
        let (_db, store, _aid, folder_id) = setup();
        let mut message = sample_message("server-att-keep");
        message.attachments = vec![NewAttachment {
            display_name: Some("a.txt".to_string()),
            file_reference: "ref-a".to_string(),
            size: Some(10),
            is_inline: false,
            content_id: None,
        }];
        message.has_attachments = true;
        let id = store.upsert_message(folder_id, &message).unwrap();
        store
            .conn
            .execute(
                "UPDATE attachment SET local_path = 'attachments/x/ref-a' WHERE message_id = ?1",
                params![id],
            )
            .unwrap();

        let subject_only = NewMessage {
            server_id: "server-att-keep".to_string(),
            subject: Some("Changed".to_string()),
            present: PresentFields {
                subject: true,
                ..PresentFields::none()
            },
            ..NewMessage::default()
        };
        store.upsert_message(folder_id, &subject_only).unwrap();
        let stored = store.get_message(id).unwrap().unwrap();
        assert_eq!(stored.subject.as_deref(), Some("Changed"));
        assert!(stored.has_attachments);
        assert_eq!(stored.attachments.len(), 1);
        assert_eq!(stored.attachments[0].file_reference, "ref-a");
        assert_eq!(
            stored.attachments[0].local_path.as_deref(),
            Some("attachments/x/ref-a")
        );
    }

    #[test]
    fn apply_sync_page_rollback_leaves_key_messages_and_last_sync_unchanged() {
        let (_db, store, _aid, folder_id) = setup();
        let old = sample_message("old");
        store
            .apply_sync_page(
                folder_id,
                Some("10"),
                &[old],
                &[],
                &[],
                "2026-12-22T01:00:00Z",
            )
            .unwrap();

        store
            .conn
            .execute_batch(
                "CREATE TRIGGER inject_failure BEFORE INSERT ON message
                 WHEN NEW.server_id = 'boom'
                 BEGIN SELECT RAISE(ABORT, 'injected failure'); END;",
            )
            .unwrap();

        let good = sample_message("good");
        let boom = sample_message("boom");
        let err = store
            .apply_sync_page(
                folder_id,
                Some("99"),
                &[good, boom],
                &[],
                &["old".to_string()],
                "2026-12-22T02:00:00Z",
            )
            .expect_err("injected write failure should fail page");
        assert!(matches!(err, Error::Db(_)), "got {err:?}");

        // 整页事务回滚：新 key、last_sync、旧消息与已写入的前一条新消息均保持原状。
        assert_eq!(
            store.get_sync_key(folder_id).unwrap().as_deref(),
            Some("10")
        );
        assert_eq!(
            store
                .folder_by_id(folder_id)
                .unwrap()
                .unwrap()
                .last_sync
                .as_deref(),
            Some("2026-12-22T01:00:00Z")
        );
        let messages = store.list_messages(folder_id, false, None, None).unwrap();
        assert_eq!(
            messages
                .iter()
                .map(|m| m.server_id.as_str())
                .collect::<Vec<_>>(),
            vec!["old"]
        );
    }

    #[test]
    fn folder_stats_counts_total_and_unread_per_folder_and_account() {
        let (_db, store, account_id, inbox_id) = setup();
        let folders = store
            .upsert_folders(
                account_id,
                &[
                    sample_folder("5", "垃圾邮件", 12),
                    sample_folder("3", "已发送", 5),
                ],
            )
            .unwrap();
        let junk_id = folders.iter().find(|f| f.server_id == "5").unwrap().id;
        let mut unread = sample_message("inbox-unread");
        unread.read = false;
        store.upsert_message(inbox_id, &unread).unwrap();
        let mut read = sample_message("inbox-read");
        read.read = true;
        store.upsert_message(inbox_id, &read).unwrap();
        let mut junk = sample_message("junk-unread");
        junk.read = false;
        store.upsert_message(junk_id, &junk).unwrap();

        // 另一个账号的数据不能混入。
        let other_account = store
            .upsert_account(
                "bob@example.com",
                "mail.example.com",
                "eascli-87654321",
                "eascli",
            )
            .unwrap();
        let other_folders = store
            .upsert_folders(other_account, &[sample_folder("1", "收件箱", 2)])
            .unwrap();
        let mut other_msg = sample_message("other-inbox");
        other_msg.read = false;
        store
            .upsert_message(other_folders[0].id, &other_msg)
            .unwrap();

        let stats = store.folder_stats_by_server_id(account_id).unwrap();
        assert_eq!(
            stats.get("1"),
            Some(&FolderStats {
                total: 2,
                unread: 1
            })
        );
        assert_eq!(
            stats.get("5"),
            Some(&FolderStats {
                total: 1,
                unread: 1
            })
        );
        assert_eq!(
            stats.get("3"),
            Some(&FolderStats {
                total: 0,
                unread: 0
            })
        );

        let other_stats = store.folder_stats_by_server_id(other_account).unwrap();
        assert_eq!(other_stats.len(), 1);
        assert_eq!(
            other_stats.get("1"),
            Some(&FolderStats {
                total: 1,
                unread: 1
            })
        );

        // 不存在的账号返回空统计。
        assert!(store.folder_stats_by_server_id(999_999).unwrap().is_empty());
    }

    #[test]
    fn search_messages_cross_folder_filters_and_literal_wildcards() {
        let (_db, store, account_id, inbox_id) = setup();
        let folders = store
            .upsert_folders(account_id, &[sample_folder("5", "垃圾邮件", 12)])
            .unwrap();
        let junk_id = folders.iter().find(|f| f.server_id == "5").unwrap().id;

        let mut inbox_report = sample_message("1:report");
        inbox_report.subject = Some("Quarterly REPORT draft".to_string());
        inbox_report.from_addr = Some("Alice <alice@example.com>".to_string());
        inbox_report.body_text = Some("plain body".to_string());
        inbox_report.received_at = Some("2026-12-20T10:00:00.000Z".to_string());
        inbox_report.read = true;
        let inbox_report_id = store.upsert_message(inbox_id, &inbox_report).unwrap();

        let mut inbox_chinese = sample_message("1:chinese");
        inbox_chinese.subject = Some("中文通知".to_string());
        inbox_chinese.from_addr = Some("bob@example.com".to_string());
        inbox_chinese.body_text = Some("会议纪要 100% 完成".to_string());
        inbox_chinese.received_at = Some("2026-12-21T10:00:00.000Z".to_string());
        inbox_chinese.read = false;
        inbox_chinese.has_attachments = true;
        inbox_chinese.attachments = vec![NewAttachment {
            display_name: Some("纪要.txt".to_string()),
            file_reference: "1:chinese:1".to_string(),
            size: Some(12),
            is_inline: false,
            content_id: None,
        }];
        let inbox_chinese_id = store.upsert_message(inbox_id, &inbox_chinese).unwrap();

        let mut junk_report = sample_message("5:spam");
        junk_report.subject = Some("report spam".to_string());
        junk_report.from_addr = Some("spam@example.com".to_string());
        junk_report.body_text = Some("Buy _now_ today".to_string());
        junk_report.received_at = Some("2026-12-22T10:00:00.000Z".to_string());
        junk_report.read = false;
        let junk_report_id = store.upsert_message(junk_id, &junk_report).unwrap();

        // 另一个账号的匹配消息不得出现在结果中。
        let other_account = store
            .upsert_account(
                "bob@example.com",
                "mail.example.com",
                "eascli-87654321",
                "eascli",
            )
            .unwrap();
        let other_folders = store
            .upsert_folders(other_account, &[sample_folder("1", "收件箱", 2)])
            .unwrap();
        let mut other = sample_message("other:report");
        other.subject = Some("report other account".to_string());
        store.upsert_message(other_folders[0].id, &other).unwrap();

        // 跨文件夹、大小写不敏感、按 received_at DESC 排序。
        let hits = store
            .search_messages(account_id, None, false, None, "RePoRt")
            .unwrap();
        assert_eq!(
            hits.iter()
                .map(|hit| hit.message.server_id.as_str())
                .collect::<Vec<_>>(),
            vec!["5:spam", "1:report"]
        );
        assert_eq!(hits[0].folder_server_id, "5");
        assert_eq!(hits[0].folder_name, "垃圾邮件");
        assert_eq!(hits[1].folder_server_id, "1");
        assert_eq!(hits[1].folder_name, "收件箱");

        // 限定文件夹：只命中垃圾邮件。
        let hits = store
            .search_messages(account_id, Some(junk_id), false, None, "report")
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].message.id, junk_report_id);

        // 未读过滤：inbox_report 已读，仅剩垃圾邮件（以及未读中文若匹配）。
        let hits = store
            .search_messages(account_id, None, true, None, "report")
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].message.id, junk_report_id);

        // limit 限制最少的一个。
        let hits = store
            .search_messages(account_id, None, false, Some(1), "report")
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].message.id, junk_report_id);

        // 中文关键词 + 附件随结果返回。
        let hits = store
            .search_messages(account_id, None, false, None, "会议")
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].message.id, inbox_chinese_id);
        assert_eq!(hits[0].message.attachments.len(), 1);
        assert_eq!(hits[0].message.attachments[0].file_reference, "1:chinese:1");

        // from_addr 匹配。
        let hits = store
            .search_messages(account_id, None, false, None, "ALICE@EXAMPLE")
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].message.id, inbox_report_id);

        // `%` / `_` 按字面匹配，不作通配符。
        let percent = store
            .search_messages(account_id, None, false, None, "100%")
            .unwrap();
        assert_eq!(percent.len(), 1);
        assert_eq!(percent[0].message.id, inbox_chinese_id);
        let only_percent = store
            .search_messages(account_id, None, false, None, "%")
            .unwrap();
        assert_eq!(only_percent.len(), 1);
        assert_eq!(only_percent[0].message.id, inbox_chinese_id);
        let underscore = store
            .search_messages(account_id, None, false, None, "_now_")
            .unwrap();
        assert_eq!(underscore.len(), 1);
        assert_eq!(underscore[0].message.id, junk_report_id);

        // 无结果与空 query。
        assert!(store
            .search_messages(account_id, None, false, None, "no-such-term")
            .unwrap()
            .is_empty());
        for bad in ["", "   "] {
            let err = store
                .search_messages(account_id, None, false, None, bad)
                .expect_err("empty query must fail");
            assert!(matches!(err, Error::InvalidInput(_)), "got {err:?}");
        }

        // JSON schema：消息字段与 list 一致，并带文件夹信息。
        let value = serde_json::to_value(&only_percent[0]).unwrap();
        assert_eq!(value["id"], inbox_chinese_id);
        assert_eq!(value["subject"], "中文通知");
        assert_eq!(value["read"], false);
        assert_eq!(value["folder_server_id"], "1");
        assert_eq!(value["folder_name"], "收件箱");
        assert!(value.get("folders_extra").is_none());
    }

    #[test]
    fn v1_database_migrates_to_v2_preserving_data_and_rejects_newer() {
        let db = TempDb::new("migrate_v1");
        fs::create_dir_all(db.path.parent().unwrap()).unwrap();
        const V1_SCHEMA_SQL: &str = r#"
CREATE TABLE account (
    id          INTEGER PRIMARY KEY,
    email       TEXT NOT NULL UNIQUE,
    server      TEXT NOT NULL,
    device_id   TEXT NOT NULL,
    device_type TEXT NOT NULL DEFAULT 'eascli',
    created_at  TEXT NOT NULL
);
CREATE TABLE folder (
    id          INTEGER PRIMARY KEY,
    account_id  INTEGER NOT NULL REFERENCES account(id),
    server_id   TEXT NOT NULL,
    parent_id   TEXT NOT NULL DEFAULT '0',
    name        TEXT NOT NULL,
    type        INTEGER NOT NULL DEFAULT 0,
    last_sync   TEXT,
    UNIQUE(account_id, server_id)
);
CREATE TABLE message (
    id              INTEGER PRIMARY KEY,
    folder_id       INTEGER NOT NULL REFERENCES folder(id),
    server_id       TEXT NOT NULL,
    subject         TEXT,
    from_addr       TEXT,
    to_addrs        TEXT,
    cc_addrs        TEXT,
    received_at     TEXT,
    read            INTEGER NOT NULL DEFAULT 0,
    importance      INTEGER NOT NULL DEFAULT 1,
    message_class   TEXT,
    body_text       TEXT,
    body_state      TEXT NOT NULL DEFAULT 'missing',
    has_attachments INTEGER NOT NULL DEFAULT 0,
    smime           TEXT,
    UNIQUE(folder_id, server_id)
);
PRAGMA user_version = 1;
"#;
        {
            let conn = Connection::open(&db.path).unwrap();
            conn.execute_batch(V1_SCHEMA_SQL).unwrap();
            conn.execute_batch(
                "INSERT INTO account (id, email, server, device_id, device_type, created_at)
                 VALUES (1, 'alice@example.com', 'mail.example.com', 'eascli-12345678', 'eascli', '2026-12-22T00:00:00Z');
                 INSERT INTO folder (id, account_id, server_id, parent_id, name, type)
                 VALUES (1, 1, '1', '0', '收件箱', 2);
                 INSERT INTO message (
                     id, folder_id, server_id, subject, from_addr, to_addrs, cc_addrs, received_at,
                     read, importance, message_class, body_text, body_state, has_attachments, smime
                 ) VALUES (
                     1, 1, '1:old', 'Legacy', 'Alice <alice@example.com>', '[\"bob@example.com\"]', '[]',
                     '2026-12-20T10:00:00Z', 0, 1, 'IPM.Note', 'legacy body', 'full', 0, NULL
                 );",
            )
            .unwrap();
        }

        {
            let store = Store::open(&db.path).expect("open v1 database");
            let version: i64 = store
                .conn
                .query_row("PRAGMA user_version", [], |row| row.get(0))
                .unwrap();
            assert_eq!(version, schema::SCHEMA_VERSION);
            assert_eq!(version, 4);
            let mut columns = Vec::new();
            {
                let mut stmt = store.conn.prepare("PRAGMA table_info(message)").unwrap();
                let rows = stmt.query_map([], |row| row.get::<_, String>(1)).unwrap();
                for name in rows {
                    columns.push(name.unwrap());
                }
            }
            assert!(columns.contains(&"body_html".to_string()), "{columns:?}");
            assert!(columns.contains(&"html_state".to_string()), "{columns:?}");
            assert!(columns.contains(&"body_is_html".to_string()), "{columns:?}");
            for column in [
                "internet_message_id",
                "in_reply_to",
                "references_header",
                "reply_to_addr",
            ] {
                assert!(columns.contains(&column.to_string()), "{columns:?}");
            }
            let message = store.get_message(1).unwrap().unwrap();
            assert_eq!(message.subject.as_deref(), Some("Legacy"));
            assert_eq!(message.body_text.as_deref(), Some("legacy body"));
            assert_eq!(message.body_state, BODY_STATE_FULL);
            assert_eq!(message.body_html, None);
            assert_eq!(message.html_state, BODY_STATE_MISSING);
            assert!(!message.body_is_html);
            let listed = store.list_messages(1, false, None, None).unwrap();
            assert_eq!(listed.len(), 1);
            assert_eq!(listed[0].body_text.as_deref(), Some("legacy body"));
        }

        // 再次打开正常且幂等。
        let store = Store::open(&db.path).expect("reopen migrated database");
        let version: i64 = store
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, 4);
        assert_eq!(version, schema::SCHEMA_VERSION);

        // 高于当前版本的数据库仍报错。
        store.conn.pragma_update(None, "user_version", 99).unwrap();
        drop(store);
        let err = match Store::open(&db.path) {
            Ok(_) => panic!("newer schema must fail"),
            Err(err) => err,
        };
        assert!(matches!(err, Error::Db(_)), "got {err:?}");
        assert!(err.to_string().contains("newer"), "{err}");
    }

    #[test]
    fn v2_database_migrates_to_v3_preserving_data_and_is_idempotent() {
        let db = TempDb::new("migrate_v2_v3");
        fs::create_dir_all(db.path.parent().unwrap()).unwrap();
        const V2_SCHEMA_SQL: &str = r#"
CREATE TABLE account (
    id          INTEGER PRIMARY KEY,
    email       TEXT NOT NULL UNIQUE,
    server      TEXT NOT NULL,
    device_id   TEXT NOT NULL,
    device_type TEXT NOT NULL DEFAULT 'eascli',
    created_at  TEXT NOT NULL
);
CREATE TABLE folder (
    id          INTEGER PRIMARY KEY,
    account_id  INTEGER NOT NULL REFERENCES account(id),
    server_id   TEXT NOT NULL,
    parent_id   TEXT NOT NULL DEFAULT '0',
    name        TEXT NOT NULL,
    type        INTEGER NOT NULL DEFAULT 0,
    last_sync   TEXT,
    UNIQUE(account_id, server_id)
);
CREATE TABLE message (
    id              INTEGER PRIMARY KEY,
    folder_id       INTEGER NOT NULL REFERENCES folder(id),
    server_id       TEXT NOT NULL,
    subject         TEXT,
    from_addr       TEXT,
    to_addrs        TEXT,
    cc_addrs        TEXT,
    received_at     TEXT,
    read            INTEGER NOT NULL DEFAULT 0,
    importance      INTEGER NOT NULL DEFAULT 1,
    message_class   TEXT,
    body_text       TEXT,
    body_state      TEXT NOT NULL DEFAULT 'missing',
    body_html       TEXT,
    html_state      TEXT NOT NULL DEFAULT 'missing',
    has_attachments INTEGER NOT NULL DEFAULT 0,
    smime           TEXT,
    UNIQUE(folder_id, server_id)
);
PRAGMA user_version = 2;
"#;
        {
            let conn = Connection::open(&db.path).unwrap();
            conn.execute_batch(V2_SCHEMA_SQL).unwrap();
            conn.execute_batch(
                r#"INSERT INTO account (id, email, server, device_id, device_type, created_at)
                 VALUES (1, 'alice@example.com', 'mail.example.com', 'eascli-12345678', 'eascli', '2026-12-22T00:00:00Z');
                 INSERT INTO folder (id, account_id, server_id, parent_id, name, type)
                 VALUES (1, 1, '2', '0', '草稿箱', 3);
                 INSERT INTO message (
                     id, folder_id, server_id, subject, from_addr, to_addrs, cc_addrs, received_at,
                     read, importance, message_class, body_text, body_state, body_html, html_state,
                     has_attachments, smime
                 ) VALUES (
                     7, 1, '2:legacy-draft', 'Legacy Draft', 'alice@example.com', '["bob@example.com"]', '[]',
                     '2026-12-20T10:00:00Z', 1, 1, 'IPM.Note', 'legacy body', 'full',
                     '<b>legacy</b>', 'full', 0, NULL
                 );"#,
            )
            .unwrap();
        }

        let store = Store::open(&db.path).expect("open v2 database");
        let version: i64 = store
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, 4);
        assert_eq!(version, schema::SCHEMA_VERSION);
        let message = store.get_message(7).unwrap().unwrap();
        assert_eq!(message.subject.as_deref(), Some("Legacy Draft"));
        assert_eq!(message.body_text.as_deref(), Some("legacy body"));
        assert_eq!(message.body_html.as_deref(), Some("<b>legacy</b>"));
        assert_eq!(message.html_state, BODY_STATE_FULL);
        assert!(!message.body_is_html, "existing rows default to 0");
        assert_eq!(message.to_addrs, vec!["bob@example.com".to_string()]);
        drop(store);

        // 再次打开：幂等，保留数据与 v4 版本。
        let store = Store::open(&db.path).expect("reopen v4 database");
        let version: i64 = store
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, 4);
        let message = store.get_message(7).unwrap().unwrap();
        assert_eq!(message.body_text.as_deref(), Some("legacy body"));
        assert!(!message.body_is_html);
    }

    #[test]
    fn html_update_methods_merge_without_downgrade_and_sync_preserves_html() {
        let (db, store, aid, folder_id) = setup();
        let id = store
            .upsert_message(folder_id, &sample_message("html-1"))
            .unwrap();
        let stored = store.get_message(id).unwrap().unwrap();
        assert_eq!(stored.body_html, None);
        assert_eq!(stored.html_state, BODY_STATE_MISSING);
        let value = serde_json::to_value(&stored).unwrap();
        assert!(value.get("body_html").is_none(), "{value}");
        assert_eq!(value["html_state"], BODY_STATE_MISSING);

        // partial 可升级到 full。
        assert_eq!(
            store
                .update_message_html(&identity_for(&store, id), "<p>part</p>", BODY_STATE_PARTIAL)
                .unwrap(),
            HtmlUpdateOutcome::Updated
        );
        let stored = store.get_message(id).unwrap().unwrap();
        assert_eq!(stored.body_html.as_deref(), Some("<p>part</p>"));
        assert_eq!(stored.html_state, BODY_STATE_PARTIAL);
        assert_eq!(
            store
                .update_message_html(&identity_for(&store, id), "<p>full</p>", BODY_STATE_FULL)
                .unwrap(),
            HtmlUpdateOutcome::Updated
        );
        let stored = store.get_message(id).unwrap().unwrap();
        assert_eq!(stored.body_html.as_deref(), Some("<p>full</p>"));
        assert_eq!(stored.html_state, BODY_STATE_FULL);
        // body_html 不出现在 StoredMessage 通用 JSON 中（由 read 输出显式提供）。
        let value = serde_json::to_value(&stored).unwrap();
        assert!(value.get("body_html").is_none(), "{value}");
        assert_eq!(value["html_state"], BODY_STATE_FULL);
        let raw = serde_json::to_string(&stored).unwrap();
        assert!(!raw.contains("<p>full</p>"), "{raw}");

        // full 不被 partial/missing/空 HTML 降级或覆盖。
        assert_eq!(
            store
                .update_message_html(
                    &identity_for(&store, id),
                    "<p>short</p>",
                    BODY_STATE_PARTIAL
                )
                .unwrap(),
            HtmlUpdateOutcome::Updated
        );
        let stored = store.get_message(id).unwrap().unwrap();
        assert_eq!(stored.body_html.as_deref(), Some("<p>full</p>"));
        assert_eq!(stored.html_state, BODY_STATE_FULL);
        assert_eq!(
            store
                .update_message_html(
                    &identity_for(&store, id),
                    "<p>missing</p>",
                    BODY_STATE_MISSING
                )
                .unwrap(),
            HtmlUpdateOutcome::Updated
        );
        assert_eq!(
            store.get_message(id).unwrap().unwrap().body_html.as_deref(),
            Some("<p>full</p>")
        );
        assert_eq!(
            store
                .update_message_html(&identity_for(&store, id), "", BODY_STATE_PARTIAL)
                .unwrap(),
            HtmlUpdateOutcome::SkippedBlank
        );
        assert_eq!(
            store.get_message(id).unwrap().unwrap().body_html.as_deref(),
            Some("<p>full</p>")
        );
        assert_eq!(
            store
                .update_message_html(
                    &missing_identity(aid, folder_id),
                    "<p>x</p>",
                    BODY_STATE_FULL
                )
                .unwrap(),
            HtmlUpdateOutcome::NotFound
        );

        // Sync/upsert 更新正文时必须作废旧 HTML 缓存，避免发送/编辑使用陈旧内容。
        let mut incoming = sample_message("html-1");
        incoming.body_text = Some("synced body".to_string());
        incoming.body_state = BODY_STATE_FULL.to_string();
        store.upsert_message(folder_id, &incoming).unwrap();
        let stored = store.get_message(id).unwrap().unwrap();
        assert_eq!(stored.body_text.as_deref(), Some("synced body"));
        assert_eq!(stored.body_html, None);
        assert_eq!(stored.html_state, BODY_STATE_MISSING);

        // 删除消息后 HTML 也随行删除。
        assert_eq!(store.delete_message(folder_id, "html-1").unwrap(), 1);
        assert!(store.get_message(id).unwrap().is_none());

        // 合并正文 + HTML（回退转换写回），语义与单独更新一致。
        let id2 = store
            .upsert_message(
                folder_id,
                &NewMessage {
                    server_id: "html-2".to_string(),
                    body_text: None,
                    body_state: BODY_STATE_MISSING.to_string(),
                    ..NewMessage::default()
                },
            )
            .unwrap();
        assert_eq!(
            store
                .update_message_html_and_body(
                    &identity_for(&store, id2),
                    "<p>Hello</p>",
                    BODY_STATE_FULL,
                    "Hello",
                    BODY_STATE_FULL
                )
                .unwrap(),
            HtmlUpdateOutcome::Updated
        );
        let stored = store.get_message(id2).unwrap().unwrap();
        assert_eq!(stored.body_html.as_deref(), Some("<p>Hello</p>"));
        assert_eq!(stored.html_state, BODY_STATE_FULL);
        assert_eq!(stored.body_text.as_deref(), Some("Hello"));
        assert_eq!(stored.body_state, BODY_STATE_FULL);
        assert_eq!(
            store
                .update_message_html_and_body(
                    &identity_for(&store, id2),
                    "<p>cut</p>",
                    BODY_STATE_PARTIAL,
                    "cut",
                    BODY_STATE_PARTIAL
                )
                .unwrap(),
            HtmlUpdateOutcome::Updated
        );
        let stored = store.get_message(id2).unwrap().unwrap();
        assert_eq!(stored.body_html.as_deref(), Some("<p>Hello</p>"));
        assert_eq!(stored.html_state, BODY_STATE_FULL);
        assert_eq!(stored.body_text.as_deref(), Some("Hello"));
        assert_eq!(stored.body_state, BODY_STATE_FULL);
        assert_eq!(
            store
                .update_message_html_and_body(
                    &identity_for(&store, id2),
                    "",
                    BODY_STATE_FULL,
                    "x",
                    BODY_STATE_FULL
                )
                .unwrap(),
            HtmlUpdateOutcome::SkippedBlank
        );

        // merge_html 与 merge_body 一致：missing 不覆盖已有 partial（非空 HTML 也不行）。
        let id3 = store
            .upsert_message(
                folder_id,
                &NewMessage {
                    server_id: "html-3".to_string(),
                    body_text: None,
                    body_state: BODY_STATE_MISSING.to_string(),
                    ..NewMessage::default()
                },
            )
            .unwrap();
        assert_eq!(
            store
                .update_message_html(
                    &identity_for(&store, id3),
                    "<p>partial kept</p>",
                    BODY_STATE_PARTIAL
                )
                .unwrap(),
            HtmlUpdateOutcome::Updated
        );
        assert_eq!(
            store
                .update_message_html(
                    &identity_for(&store, id3),
                    "<p>missing must not replace</p>",
                    BODY_STATE_MISSING
                )
                .unwrap(),
            HtmlUpdateOutcome::Updated
        );
        let stored = store.get_message(id3).unwrap().unwrap();
        assert_eq!(stored.body_html.as_deref(), Some("<p>partial kept</p>"));
        assert_eq!(stored.html_state, BODY_STATE_PARTIAL);
        // 从 missing 写 missing 同样不保存非空 HTML（与 merge_body 一致）。
        let id4 = store
            .upsert_message(
                folder_id,
                &NewMessage {
                    server_id: "html-4".to_string(),
                    body_text: None,
                    body_state: BODY_STATE_MISSING.to_string(),
                    ..NewMessage::default()
                },
            )
            .unwrap();
        assert_eq!(
            store
                .update_message_html(
                    &identity_for(&store, id4),
                    "<p>ghost</p>",
                    BODY_STATE_MISSING
                )
                .unwrap(),
            HtmlUpdateOutcome::Updated
        );
        let stored = store.get_message(id4).unwrap().unwrap();
        assert_eq!(stored.body_html, None);
        assert_eq!(stored.html_state, BODY_STATE_MISSING);
        drop(store);
        drop(db);
    }

    #[test]
    fn whitespace_html_is_not_cached_or_marked_full() {
        let (_db, store, _aid, folder_id) = setup();
        let id = store
            .upsert_message(folder_id, &sample_message("ws-html-1"))
            .unwrap();
        let identity = identity_for(&store, id);
        // 仅空白 HTML 即使状态为 full 也不落库。
        assert_eq!(
            store
                .update_message_html(&identity, "   \n\t", BODY_STATE_FULL)
                .unwrap(),
            HtmlUpdateOutcome::SkippedBlank
        );
        let stored = store.get_message(id).unwrap().unwrap();
        assert_eq!(stored.body_html, None);
        assert_eq!(stored.html_state, BODY_STATE_MISSING);
        // 空白输入也必须先校验身份：身份不匹配返回 NotFound 而非 SkippedBlank。
        assert_eq!(
            store
                .update_message_html(&missing_identity(_aid, folder_id), "   ", BODY_STATE_FULL)
                .unwrap(),
            HtmlUpdateOutcome::NotFound
        );

        // 已有 partial 时，仅空白 HTML 不覆盖旧内容。
        assert_eq!(
            store
                .update_message_html(&identity, "<p>partial kept</p>", BODY_STATE_PARTIAL)
                .unwrap(),
            HtmlUpdateOutcome::Updated
        );
        assert_eq!(
            store
                .update_message_html(&identity, " \t\n", BODY_STATE_FULL)
                .unwrap(),
            HtmlUpdateOutcome::SkippedBlank
        );
        let stored = store.get_message(id).unwrap().unwrap();
        assert_eq!(stored.body_html.as_deref(), Some("<p>partial kept</p>"));
        assert_eq!(stored.html_state, BODY_STATE_PARTIAL);

        // update_message_html_and_body 同样在仅空白 HTML 时不更新任何列。
        let id2 = store
            .upsert_message(
                folder_id,
                &NewMessage {
                    server_id: "ws-html-2".to_string(),
                    body_text: Some("old body".to_string()),
                    body_state: BODY_STATE_PARTIAL.to_string(),
                    ..sample_message("ws-html-2")
                },
            )
            .unwrap();
        let identity2 = identity_for(&store, id2);
        assert_eq!(
            store
                .update_message_html_and_body(
                    &identity2,
                    "   ",
                    BODY_STATE_FULL,
                    "new body",
                    BODY_STATE_FULL,
                )
                .unwrap(),
            HtmlUpdateOutcome::SkippedBlank
        );
        assert_eq!(
            store
                .update_message_html_and_body(
                    &missing_identity(_aid, folder_id),
                    "   ",
                    BODY_STATE_FULL,
                    "new body",
                    BODY_STATE_FULL,
                )
                .unwrap(),
            HtmlUpdateOutcome::NotFound
        );
        let stored = store.get_message(id2).unwrap().unwrap();
        assert_eq!(stored.body_html, None);
        assert_eq!(stored.html_state, BODY_STATE_MISSING);
        assert_eq!(stored.body_text.as_deref(), Some("old body"));
        assert_eq!(stored.body_state, BODY_STATE_PARTIAL);

        // merge_html 自身也拒绝仅空白新值，绝不把状态改为 full。
        assert_eq!(
            merge_html(None, BODY_STATE_MISSING, "   \n", BODY_STATE_FULL),
            (None, BODY_STATE_MISSING.to_string())
        );
        assert_eq!(
            merge_html(
                Some("<p>keep</p>"),
                BODY_STATE_FULL,
                "\t ",
                BODY_STATE_PARTIAL
            ),
            (Some("<p>keep</p>".to_string()), BODY_STATE_FULL.to_string())
        );

        // 草稿落库路径也不把仅空白 HTML 标成 full。
        let draft_id = store
            .apply_draft_insert_with_headers(
                folder_id,
                "sync-ws-html",
                &sample_message("ws-html-draft"),
                true,
                Some("   "),
                None,
                None,
            )
            .unwrap();
        let draft = store.get_message(draft_id).unwrap().unwrap();
        assert_eq!(draft.body_html, None);
        assert_eq!(draft.html_state, BODY_STATE_MISSING);
    }

    #[test]
    fn relative_attachment_paths_are_rejected_and_dropped_on_resync() {
        let (_db, store, _aid, folder_id) = setup();
        let mut message = sample_message("rel-path");
        message.has_attachments = true;
        message.attachments = vec![NewAttachment {
            display_name: Some("a.txt".to_string()),
            file_reference: "ref-a".to_string(),
            size: Some(5),
            is_inline: false,
            content_id: None,
        }];
        let id = store.upsert_message(folder_id, &message).unwrap();
        let stored = store.get_message(id).unwrap().unwrap();
        let identity = identity_for(&store, id);
        let attachment_id = stored.attachments[0].id;

        // 写入 API 拒绝相对路径（可能被 symlink/工作目录替换）。
        let err = store
            .update_attachment_local_path(&identity, attachment_id, "ref-a", "attachments/x/ref-a")
            .expect_err("relative local_path must be rejected");
        assert!(matches!(err, Error::Config(_)), "{err:?}");
        assert_eq!(
            store.get_message(id).unwrap().unwrap().attachments[0].local_path,
            None
        );

        // 即使旧库中残留相对路径，重新同步同一 FileReference 也不得沿用。
        store
            .conn
            .execute(
                "UPDATE attachment SET local_path = 'attachments/x/ref-a' WHERE id = ?1",
                params![attachment_id],
            )
            .unwrap();
        let same = store.upsert_message(folder_id, &message).unwrap();
        assert_eq!(same, id);
        assert_eq!(
            store.get_message(id).unwrap().unwrap().attachments[0].local_path,
            None
        );
    }

    #[test]
    fn v3_database_migrates_to_v4_preserving_data_and_is_idempotent() {
        let db = TempDb::new("migrate_v3_v4");
        fs::create_dir_all(db.path.parent().unwrap()).unwrap();
        const V3_SCHEMA_SQL: &str = r#"
CREATE TABLE account (
    id          INTEGER PRIMARY KEY,
    email       TEXT NOT NULL UNIQUE,
    server      TEXT NOT NULL,
    device_id   TEXT NOT NULL,
    device_type TEXT NOT NULL DEFAULT 'eascli',
    created_at  TEXT NOT NULL
);
CREATE TABLE folder (
    id          INTEGER PRIMARY KEY,
    account_id  INTEGER NOT NULL REFERENCES account(id),
    server_id   TEXT NOT NULL,
    parent_id   TEXT NOT NULL DEFAULT '0',
    name        TEXT NOT NULL,
    type        INTEGER NOT NULL DEFAULT 0,
    last_sync   TEXT,
    UNIQUE(account_id, server_id)
);
CREATE TABLE message (
    id              INTEGER PRIMARY KEY,
    folder_id       INTEGER NOT NULL REFERENCES folder(id),
    server_id       TEXT NOT NULL,
    subject         TEXT,
    from_addr       TEXT,
    to_addrs        TEXT,
    cc_addrs        TEXT,
    received_at     TEXT,
    read            INTEGER NOT NULL DEFAULT 0,
    importance      INTEGER NOT NULL DEFAULT 1,
    message_class   TEXT,
    body_text       TEXT,
    body_state      TEXT NOT NULL DEFAULT 'missing',
    body_html       TEXT,
    html_state      TEXT NOT NULL DEFAULT 'missing',
    body_is_html    INTEGER NOT NULL DEFAULT 0,
    has_attachments INTEGER NOT NULL DEFAULT 0,
    smime           TEXT,
    UNIQUE(folder_id, server_id)
);
PRAGMA user_version = 3;
"#;
        {
            let conn = Connection::open(&db.path).unwrap();
            conn.execute_batch(V3_SCHEMA_SQL).unwrap();
            conn.execute_batch(
                r#"INSERT INTO account (id, email, server, device_id, device_type, created_at)
                 VALUES (1, 'alice@example.com', 'mail.example.com', 'eascli-12345678', 'eascli', '2026-12-22T00:00:00Z');
                 INSERT INTO folder (id, account_id, server_id, parent_id, name, type)
                 VALUES (1, 1, '1', '0', '收件箱', 2);
                 INSERT INTO message (
                     id, folder_id, server_id, subject, from_addr, to_addrs, cc_addrs, received_at,
                     read, importance, message_class, body_text, body_state, body_html, html_state,
                     body_is_html, has_attachments, smime
                 ) VALUES (
                     3, 1, '1:v3', 'V3 Message', 'Alice <alice@example.com>', '["bob@example.com"]', '[]',
                     '2026-12-20T10:00:00Z', 0, 1, 'IPM.Note', 'v3 body', 'full',
                     '<p>v3</p>', 'full', 1, 0, NULL
                 );"#,
            )
            .unwrap();
        }
        let store = Store::open(&db.path).expect("open v3 db");
        let version: i64 = store
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, 4);
        let mut columns = Vec::new();
        {
            let mut stmt = store.conn.prepare("PRAGMA table_info(message)").unwrap();
            for name in stmt.query_map([], |row| row.get::<_, String>(1)).unwrap() {
                columns.push(name.unwrap());
            }
        }
        for column in [
            "internet_message_id",
            "in_reply_to",
            "references_header",
            "reply_to_addr",
        ] {
            assert!(columns.contains(&column.to_string()), "{columns:?}");
        }
        let message = store.get_message(3).unwrap().unwrap();
        assert_eq!(message.subject.as_deref(), Some("V3 Message"));
        assert_eq!(message.body_text.as_deref(), Some("v3 body"));
        assert!(message.body_is_html);
        assert_eq!(message.internet_message_id, None);
        assert_eq!(message.in_reply_to, None);
        assert_eq!(message.references_header, None);
        assert_eq!(message.reply_to_addr, None);
        drop(store);

        // 幂等重开。
        let store = Store::open(&db.path).expect("reopen v4 db");
        let version: i64 = store
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, 4);
        assert_eq!(
            store.get_message(3).unwrap().unwrap().body_text.as_deref(),
            Some("v3 body")
        );
    }

    #[test]
    fn threading_header_cache_is_identity_checked_and_preserved_by_sync_upsert() {
        let (_db, store, account_id, folder_id) = setup();
        let id = store
            .upsert_message(folder_id, &sample_message("threading-1"))
            .unwrap();
        let identity = identity_for(&store, id);
        assert!(store
            .update_message_threading_headers(
                &identity,
                "<orig@example.com>",
                Some("<parent@example.com>"),
                Some("<r1@example.com> <r2@example.com>"),
                Some("Reply@Example.com"),
            )
            .unwrap());
        let stored = store.get_message(id).unwrap().unwrap();
        assert_eq!(
            stored.internet_message_id.as_deref(),
            Some("<orig@example.com>")
        );
        assert_eq!(stored.in_reply_to.as_deref(), Some("<parent@example.com>"));
        assert_eq!(
            stored.references_header.as_deref(),
            Some("<r1@example.com> <r2@example.com>")
        );
        assert_eq!(stored.reply_to_addr.as_deref(), Some("Reply@Example.com"));
        assert_eq!(
            stored.references_tokens(),
            vec![
                "<r1@example.com>".to_string(),
                "<r2@example.com>".to_string()
            ]
        );

        // 普通同步 upsert（全字段 PresentFields）不得覆盖线程头缓存列。
        let mut replacement = sample_message("threading-1");
        replacement.subject = Some("Changed".to_string());
        replacement.body_text = Some("changed body".to_string());
        assert_eq!(store.upsert_message(folder_id, &replacement).unwrap(), id);
        let stored = store.get_message(id).unwrap().unwrap();
        assert_eq!(stored.subject.as_deref(), Some("Changed"));
        assert_eq!(
            stored.internet_message_id.as_deref(),
            Some("<orig@example.com>")
        );
        assert_eq!(stored.in_reply_to.as_deref(), Some("<parent@example.com>"));
        assert_eq!(
            stored.references_header.as_deref(),
            Some("<r1@example.com> <r2@example.com>")
        );
        assert_eq!(stored.reply_to_addr.as_deref(), Some("Reply@Example.com"));

        // 身份不匹配（错误 account / server_id）时返回 false 且不修改。
        let mut wrong_server = identity.clone();
        wrong_server.server_id = "1:other".to_string();
        assert!(!store
            .update_message_threading_headers(&wrong_server, "<bad@example.com>", None, None, None,)
            .unwrap());
        let stored = store.get_message(id).unwrap().unwrap();
        assert_eq!(
            stored.internet_message_id.as_deref(),
            Some("<orig@example.com>")
        );
        let mut wrong_account = identity.clone();
        wrong_account.account_id = account_id + 100;
        assert!(
            !store
                .update_message_threading_headers(
                    &wrong_account,
                    "<bad@example.com>",
                    None,
                    None,
                    None,
                )
                .unwrap()
        );
        assert_eq!(
            store
                .get_message(id)
                .unwrap()
                .unwrap()
                .internet_message_id
                .as_deref(),
            Some("<orig@example.com>")
        );

        // 通用 JSON（list/search 复用 StoredMessage）不暴露线程头列。
        let value = serde_json::to_value(store.get_message(id).unwrap().unwrap()).unwrap();
        for key in [
            "internet_message_id",
            "in_reply_to",
            "references_header",
            "reply_to_addr",
        ] {
            assert!(value.get(key).is_none(), "key={key}: {value}");
        }
        let raw_json = serde_json::to_string(&value).unwrap();
        assert!(!raw_json.contains("orig@example.com"), "{raw_json}");
        let searched = store
            .search_messages(account_id, None, false, Some(10), "Changed")
            .unwrap();
        assert_eq!(searched.len(), 1);
        let search_json = serde_json::to_value(&searched[0]).unwrap();
        assert!(search_json.get("internet_message_id").is_none());
    }

    #[test]
    fn draft_insert_with_headers_persists_reply_origin_columns() {
        let (_db, store, account_id, folder_id) = setup();
        let result = store
            .apply_draft_insert_with_headers(
                folder_id,
                "sync-key-1",
                &sample_message("draft-1"),
                false,
                None,
                Some("<parent@example.com>"),
                Some("<r1@example.com> <parent@example.com>"),
            )
            .unwrap();
        let message = store.get_message(result).unwrap().unwrap();
        assert_eq!(message.in_reply_to.as_deref(), Some("<parent@example.com>"));
        assert_eq!(
            message.references_header.as_deref(),
            Some("<r1@example.com> <parent@example.com>")
        );
        assert_eq!(message.internet_message_id, None);
        assert_eq!(message.reply_to_addr, None);
        assert_eq!(message.folder_id, folder_id);
        let _ = account_id;
    }
}

#[cfg(test)]
mod mutation_tests {
    use super::*;
    use crate::eas::models::Folder;
    use rusqlite::params;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempDb {
        dir: PathBuf,
        path: PathBuf,
    }

    impl TempDb {
        fn new(name: &str) -> Self {
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "eas-cli-store-mutation-test-{}-{}-{}",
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

    struct Folders {
        inbox: StoredFolder,
        junk: StoredFolder,
        deleted: StoredFolder,
    }

    fn setup(name: &str) -> (TempDb, Store, Folders) {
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
                    Folder {
                        server_id: "4".to_string(),
                        parent_id: "0".to_string(),
                        display_name: "已删除".to_string(),
                        folder_type: 4,
                    },
                ],
            )
            .expect("upsert folders");
        let by_server = |server_id: &str| {
            folders
                .iter()
                .find(|folder| folder.server_id == server_id)
                .cloned()
                .unwrap_or_else(|| panic!("missing folder {server_id}"))
        };
        let folders = Folders {
            inbox: by_server("1"),
            junk: by_server("5"),
            deleted: by_server("4"),
        };
        (db, store, folders)
    }

    fn setup_second_account(store: &Store) -> (i64, StoredFolder) {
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

    fn identity_for(store: &Store, message_id: i64) -> MessageIdentity {
        let message = store.get_message(message_id).unwrap().unwrap();
        let folder = store.folder_by_id(message.folder_id).unwrap().unwrap();
        MessageIdentity::new(folder.account_id, &message)
    }

    fn missing_identity(account_id: i64, folder_id: i64) -> MessageIdentity {
        MessageIdentity {
            account_id,
            folder_id,
            message_id: 999_999,
            server_id: "1:missing".to_string(),
        }
    }

    fn message_with_attachment(server_id: &str) -> NewMessage {
        NewMessage {
            server_id: server_id.to_string(),
            subject: Some("State change".to_string()),
            from_addr: Some("Alice <alice@example.com>".to_string()),
            to_addrs: vec!["bob@example.com".to_string()],
            cc_addrs: vec!["carol@example.com".to_string()],
            received_at: Some("2026-12-20T10:00:00.000Z".to_string()),
            read: false,
            importance: 2,
            message_class: Some("IPM.Note".to_string()),
            body_text: Some("body text".to_string()),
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

    #[test]
    fn update_message_read_returns_found_flag() {
        let (_db, store, folders) = setup("read");
        let id = store
            .upsert_message(folders.inbox.id, &message_with_attachment("1:abc"))
            .unwrap();
        assert!(!store.get_message(id).unwrap().unwrap().read);

        let expected = identity_for(&store, id);
        assert!(store.update_message_read(&expected, true).unwrap());
        assert!(store.get_message(id).unwrap().unwrap().read);
        assert!(store.update_message_read(&expected, false).unwrap());
        assert!(!store.get_message(id).unwrap().unwrap().read);

        assert!(!store
            .update_message_read(
                &missing_identity(folders.inbox.account_id, folders.inbox.id),
                true
            )
            .unwrap());
    }

    #[test]
    fn relocate_message_preserves_fields_and_attachments_local_path() {
        let (_db, store, folders) = setup("relocate");
        let id = store
            .upsert_message(folders.inbox.id, &message_with_attachment("1:abc"))
            .unwrap();
        let original = store.get_message(id).unwrap().unwrap();
        assert_eq!(original.attachments.len(), 1);
        let att_id = original.attachments[0].id;
        let expected = MessageIdentity::new(folders.inbox.account_id, &original);
        let local_path = test_abs_path("attachments/report.pdf");
        assert!(store
            .update_attachment_local_path(
                &expected,
                att_id,
                &original.attachments[0].file_reference,
                &local_path
            )
            .unwrap());

        let outcome = store
            .relocate_message(&expected, folders.junk.id, "5:abc")
            .unwrap();
        assert_eq!(outcome, RelocateOutcome::Moved);

        let moved = store.get_message(id).unwrap().unwrap();
        assert_eq!(moved.id, id);
        assert_eq!(moved.folder_id, folders.junk.id);
        assert_eq!(moved.server_id, "5:abc");
        assert_eq!(moved.subject.as_deref(), Some("State change"));
        assert_eq!(
            moved.from_addr.as_deref(),
            Some("Alice <alice@example.com>")
        );
        assert_eq!(moved.to_addrs, vec!["bob@example.com".to_string()]);
        assert_eq!(moved.cc_addrs, vec!["carol@example.com".to_string()]);
        assert_eq!(
            moved.received_at.as_deref(),
            Some("2026-12-20T10:00:00.000Z")
        );
        assert!(!moved.read);
        assert_eq!(moved.importance, 2);
        assert_eq!(moved.message_class.as_deref(), Some("IPM.Note"));
        assert_eq!(moved.body_text.as_deref(), Some("body text"));
        assert_eq!(moved.body_state, BODY_STATE_FULL);
        assert!(moved.has_attachments);
        assert_eq!(moved.smime, None);
        assert_eq!(moved.attachments.len(), 1);
        assert_eq!(moved.attachments[0].id, att_id);
        assert_eq!(
            moved.attachments[0].display_name.as_deref(),
            Some("report.pdf")
        );
        assert_eq!(
            moved.attachments[0].local_path.as_deref(),
            Some(local_path.as_str())
        );
    }

    #[test]
    fn relocate_message_conflict_keeps_target_row() {
        let (_db, store, folders) = setup("conflict");
        let target_id = store
            .upsert_message(folders.junk.id, &message_with_attachment("5:abc"))
            .unwrap();
        let source_id = store
            .upsert_message(folders.inbox.id, &message_with_attachment("1:abc"))
            .unwrap();
        assert_ne!(target_id, source_id);

        let source_identity = identity_for(&store, source_id);
        let outcome = store
            .relocate_message(&source_identity, folders.junk.id, "5:abc")
            .unwrap();
        assert_eq!(
            outcome,
            RelocateOutcome::Merged {
                target_message_id: target_id
            }
        );
        assert!(store.get_message(source_id).unwrap().is_none());
        let remaining: i64 = store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM attachment WHERE message_id = ?1",
                params![source_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(remaining, 0);
        let kept = store.get_message(target_id).unwrap().unwrap();
        assert_eq!(kept.folder_id, folders.junk.id);
        assert_eq!(kept.server_id, "5:abc");

        // 同一行重复 relocate 到相同 folder/server_id 是 no-op Moved。
        let outcome = store
            .relocate_message(&identity_for(&store, target_id), folders.junk.id, "5:abc")
            .unwrap();
        assert_eq!(outcome, RelocateOutcome::Moved);
    }

    #[test]
    fn relocate_message_rejects_invalid_inputs_and_missing_message() {
        let (_db, store, folders) = setup("relocate_err");
        let id = store
            .upsert_message(folders.inbox.id, &message_with_attachment("1:abc"))
            .unwrap();

        let expected = identity_for(&store, id);
        let err = store
            .relocate_message(&expected, folders.junk.id, "")
            .unwrap_err();
        assert!(matches!(err, Error::InvalidInput(_)));
        let err = store
            .relocate_message(&expected, folders.junk.id, "   ")
            .unwrap_err();
        assert!(matches!(err, Error::InvalidInput(_)));
        let err = store
            .relocate_message(&expected, 999_999, "5:abc")
            .unwrap_err();
        assert!(matches!(err, Error::InvalidInput(_)));

        let err = store
            .relocate_message(
                &missing_identity(folders.inbox.account_id, folders.inbox.id),
                folders.junk.id,
                "5:abc",
            )
            .unwrap_err();
        assert!(matches!(err, Error::Config(_)), "{err:?}");
        let still = store.get_message(id).unwrap().unwrap();
        assert_eq!(still.folder_id, folders.inbox.id);
        assert_eq!(still.server_id, "1:abc");
    }

    #[test]
    fn delete_message_by_id_removes_row_and_attachments() {
        let (_db, store, folders) = setup("delete");
        let id = store
            .upsert_message(folders.inbox.id, &message_with_attachment("1:abc"))
            .unwrap();

        let expected = identity_for(&store, id);
        assert!(store.delete_message_by_id(&expected).unwrap());
        assert!(store.get_message(id).unwrap().is_none());
        let remaining: i64 = store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM attachment WHERE message_id = ?1",
                params![id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(remaining, 0);
        assert!(!store.delete_message_by_id(&expected).unwrap());
        assert!(!store
            .delete_message_by_id(&missing_identity(
                folders.inbox.account_id,
                folders.inbox.id
            ))
            .unwrap());
    }

    #[test]
    fn apply_mark_local_update_is_atomic_on_missing_and_failure() {
        let (_db, store, folders) = setup("apply_mark_atomic");
        let id = store
            .upsert_message(folders.inbox.id, &message_with_attachment("1:abc"))
            .unwrap();
        store.save_sync_key(folders.inbox.id, "K1").unwrap();

        // 消息不存在/身份不匹配：报错，SyncKey 与消息均不变。
        let err = store
            .apply_mark_local_update(
                &missing_identity(folders.inbox.account_id, folders.inbox.id),
                "K2",
                true,
            )
            .unwrap_err();
        assert!(matches!(err, Error::Config(_)), "{err:?}");
        assert_eq!(
            store.get_sync_key(folders.inbox.id).unwrap().as_deref(),
            Some("K1")
        );
        assert!(!store.get_message(id).unwrap().unwrap().read);

        let expected = identity_for(&store, id);
        // 成功：SyncKey 与 read 同一事务提交。
        store
            .apply_mark_local_update(&expected, "K2", true)
            .unwrap();
        assert_eq!(
            store.get_sync_key(folders.inbox.id).unwrap().as_deref(),
            Some("K2")
        );
        assert!(store.get_message(id).unwrap().unwrap().read);

        // 写 SyncKey 失败：已执行的消息更新随事务回滚，SyncKey 保持 K2。
        store
            .conn
            .execute_batch(
                "CREATE TRIGGER fail_sync_update BEFORE UPDATE ON sync_state
                 BEGIN SELECT RAISE(ABORT, 'forced sync key failure'); END;",
            )
            .unwrap();
        let err = store
            .apply_mark_local_update(&expected, "K3", false)
            .unwrap_err();
        assert!(matches!(err, Error::Db(_)), "{err:?}");
        assert_eq!(
            store.get_sync_key(folders.inbox.id).unwrap().as_deref(),
            Some("K2")
        );
        assert!(store.get_message(id).unwrap().unwrap().read);
    }

    #[test]
    fn apply_delete_local_update_missing_message_leaves_sync_key_unchanged() {
        let (_db, store, folders) = setup("apply_delete_missing");
        store.save_sync_key(folders.inbox.id, "K1").unwrap();

        for permanent in [false, true] {
            let err = store
                .apply_delete_local_update(
                    &missing_identity(folders.inbox.account_id, folders.inbox.id),
                    "K2",
                    permanent,
                )
                .unwrap_err();
            assert!(matches!(err, Error::Config(_)), "{err:?}");
            assert_eq!(
                store.get_sync_key(folders.inbox.id).unwrap().as_deref(),
                Some("K1")
            );
        }
    }

    #[test]
    fn apply_delete_local_update_rolls_back_on_failure() {
        let (_db, store, folders) = setup("apply_delete_atomic");
        let id = store
            .upsert_message(folders.inbox.id, &message_with_attachment("1:abc"))
            .unwrap();
        store.save_sync_key(folders.inbox.id, "K1").unwrap();
        store
            .conn
            .execute_batch(
                "CREATE TRIGGER fail_message_update BEFORE UPDATE ON message
                 BEGIN SELECT RAISE(ABORT, 'forced message failure'); END;",
            )
            .unwrap();
        let expected = identity_for(&store, id);
        let err = store
            .apply_delete_local_update(&expected, "K2", false)
            .unwrap_err();
        assert!(matches!(err, Error::Db(_)), "{err:?}");
        assert_eq!(
            store.get_sync_key(folders.inbox.id).unwrap().as_deref(),
            Some("K1")
        );
        let unchanged = store.get_message(id).unwrap().unwrap();
        assert_eq!(unchanged.folder_id, folders.inbox.id);
        assert_eq!(unchanged.server_id, "1:abc");
    }

    #[test]
    fn sqlite_id_reuse_rejects_stale_message_and_attachment_identity() {
        let (_db, store, folders) = setup("reuse_stale");
        let id_a = store
            .upsert_message(folders.inbox.id, &message_with_attachment("1:a"))
            .unwrap();
        let original_a = store.get_message(id_a).unwrap().unwrap();
        let att_a_id = original_a.attachments[0].id;
        let expected_a = identity_for(&store, id_a);

        // 同步删除 A 后再插入 B；SQLite 会复用 message.id / attachment.id。
        store
            .apply_sync_page(
                folders.inbox.id,
                None,
                &[],
                &[],
                &["1:a".to_string()],
                "2026-12-20T10:01:00.000Z",
            )
            .unwrap();
        let mut b = message_with_attachment("1:b");
        b.subject = Some("B replacement".to_string());
        b.body_text = Some("B body".to_string());
        b.attachments[0].file_reference = "1:b:1".to_string();
        store
            .apply_sync_page(
                folders.inbox.id,
                Some("K-b"),
                &[b],
                &[],
                &[],
                "2026-12-20T10:02:00.000Z",
            )
            .unwrap();
        let MessageLookup::Found(b) = store.get_message_by_ref("1:b").unwrap() else {
            panic!("replacement message B should exist");
        };
        assert_eq!(b.id, id_a, "SQLite should reuse the deleted message id");
        assert_eq!(b.attachments.len(), 1);
        let att_b_id = b.attachments[0].id;
        let att_b_ref = b.attachments[0].file_reference.clone();
        assert_eq!(att_b_id, att_a_id, "attachment id should be reused too");

        // 所有使用旧 A 身份的写路径都必须失败/返回 false，不能改到 B。
        assert!(!store
            .update_message_body(&expected_a, "stale body")
            .unwrap());
        assert!(!store
            .update_message_body_with_state(&expected_a, "stale body", BODY_STATE_PARTIAL)
            .unwrap());
        assert_eq!(
            store
                .update_message_html(&expected_a, "<p>stale</p>", BODY_STATE_FULL)
                .unwrap(),
            HtmlUpdateOutcome::NotFound
        );
        assert_eq!(
            store
                .update_message_html_and_body(
                    &expected_a,
                    "<p>stale</p>",
                    BODY_STATE_FULL,
                    "stale body",
                    BODY_STATE_FULL,
                )
                .unwrap(),
            HtmlUpdateOutcome::NotFound
        );
        assert!(!store.update_message_read(&expected_a, true).unwrap());
        let stale_path = test_abs_path("stale.pdf");
        assert!(matches!(
            store
                .update_attachment_local_path(
                    &expected_a,
                    att_a_id,
                    &original_a.attachments[0].file_reference,
                    &stale_path,
                )
                .unwrap_err(),
            Error::Config(_)
        ));
        assert!(matches!(
            store
                .update_attachment_local_path(&expected_a, att_b_id, &att_b_ref, &stale_path)
                .unwrap_err(),
            Error::Config(_)
        ));
        assert!(matches!(
            store
                .apply_mark_local_update(&expected_a, "K-stale-mark", true)
                .unwrap_err(),
            Error::Config(_)
        ));
        for permanent in [false, true] {
            assert!(matches!(
                store
                    .apply_delete_local_update(&expected_a, "K-stale-delete", permanent)
                    .unwrap_err(),
                Error::Config(_)
            ));
        }
        assert!(matches!(
            store
                .relocate_message(&expected_a, folders.junk.id, "5:b")
                .unwrap_err(),
            Error::Config(_)
        ));

        let reloaded = store.get_message(id_a).unwrap().unwrap();
        assert_eq!(reloaded.subject.as_deref(), Some("B replacement"));
        assert_eq!(reloaded.body_text.as_deref(), Some("B body"));
        assert_eq!(reloaded.body_state, BODY_STATE_FULL);
        assert_eq!(reloaded.html_state, BODY_STATE_MISSING);
        assert!(reloaded.body_html.is_none());
        assert!(!reloaded.read);
        assert_eq!(reloaded.folder_id, folders.inbox.id);
        assert_eq!(reloaded.server_id, "1:b");
        assert_eq!(reloaded.attachments.len(), 1);
        assert_eq!(reloaded.attachments[0].local_path, None);
        assert_eq!(
            store.get_sync_key(folders.inbox.id).unwrap().as_deref(),
            Some("K-b")
        );

        // B 的完整身份仍可正常操作。
        let expected_b = identity_for(&store, id_a);
        assert!(store.update_message_body(&expected_b, "B updated").unwrap());
        let b_pdf = test_abs_path("b.pdf");
        assert!(store
            .update_attachment_local_path(&expected_b, att_b_id, &att_b_ref, &b_pdf)
            .unwrap());
        store
            .apply_mark_local_update(&expected_b, "K-b2", true)
            .unwrap();
        let updated_b = store.get_message_exact(&expected_b).unwrap().unwrap();
        assert_eq!(updated_b.body_text.as_deref(), Some("B updated"));
        assert!(updated_b.read);
        assert_eq!(
            updated_b.attachments[0].local_path.as_deref(),
            Some(b_pdf.as_str())
        );
    }

    #[test]
    fn cross_account_identity_is_rejected_even_when_ids_and_server_ids_match() {
        let (_db, store, folders) = setup("cross_account");
        let (account2, inbox2) = setup_second_account(&store);
        let id_a = store
            .upsert_message(folders.inbox.id, &message_with_attachment("1:a"))
            .unwrap();
        let original_a = store.get_message(id_a).unwrap().unwrap();
        let att_a_id = original_a.attachments[0].id;

        // 删除账号 1 的 A 后，在账号 2 插入相同 ServerId 的消息，复用 message/attachment id。
        store
            .apply_sync_page(
                folders.inbox.id,
                None,
                &[],
                &[],
                &["1:a".to_string()],
                "2026-12-20T10:01:00.000Z",
            )
            .unwrap();
        store
            .apply_sync_page(
                inbox2.id,
                Some("K-account2"),
                &[message_with_attachment("1:a")],
                &[],
                &[],
                "2026-12-20T10:02:00.000Z",
            )
            .unwrap();
        let MessageLookup::Found(b) = store
            .get_message_by_ref_for_account(account2, "1:a")
            .unwrap()
        else {
            panic!("account 2 message should exist");
        };
        assert_eq!(b.id, id_a);
        assert_eq!(b.folder_id, inbox2.id);
        assert_eq!(b.attachments[0].id, att_a_id);
        let ref_b = b.attachments[0].file_reference.clone();
        let expected_b = identity_for(&store, b.id);

        // 构造“folder_id/message_id/server_id 与 B 一致，但 account_id 仍为账号 1”的伪造身份。
        let forged = MessageIdentity {
            account_id: folders.inbox.account_id,
            ..expected_b.clone()
        };
        assert_ne!(folders.inbox.account_id, account2);
        assert!(store.get_message_exact(&forged).unwrap().is_none());
        let forged_pdf = test_abs_path("forged.pdf");
        assert!(matches!(
            store
                .update_attachment_local_path(&forged, att_a_id, &ref_b, &forged_pdf)
                .unwrap_err(),
            Error::Config(_)
        ));
        assert!(!store.update_message_read(&forged, true).unwrap());
        assert!(!store.update_message_body(&forged, "forged body").unwrap());
        assert!(matches!(
            store
                .apply_mark_local_update(&forged, "K-forged", true)
                .unwrap_err(),
            Error::Config(_)
        ));
        for permanent in [false, true] {
            assert!(matches!(
                store
                    .apply_delete_local_update(&forged, "K-forged", permanent)
                    .unwrap_err(),
                Error::Config(_)
            ));
        }
        assert!(matches!(
            store
                .relocate_message(&forged, folders.junk.id, "5:a")
                .unwrap_err(),
            Error::Config(_)
        ));

        let untouched = store.get_message_exact(&expected_b).unwrap().unwrap();
        assert_eq!(untouched.body_text.as_deref(), Some("body text"));
        assert!(!untouched.read);
        assert_eq!(untouched.attachments[0].local_path, None);
        assert_eq!(
            store.get_sync_key(inbox2.id).unwrap().as_deref(),
            Some("K-account2")
        );
        assert_eq!(store.get_sync_key(folders.inbox.id).unwrap(), None);

        // 正确账号身份可更新。
        let b_pdf = test_abs_path("b.pdf");
        assert!(store
            .update_attachment_local_path(&expected_b, att_a_id, &ref_b, &b_pdf)
            .unwrap());
        assert_eq!(
            store
                .get_message_exact(&expected_b)
                .unwrap()
                .unwrap()
                .attachments[0]
                .local_path
                .as_deref(),
            Some(b_pdf.as_str())
        );
    }

    #[test]
    fn apply_mark_rolls_back_when_update_is_ignored_by_trigger() {
        let (_db, store, folders) = setup("mark_ignore");
        let id = store
            .upsert_message(folders.inbox.id, &message_with_attachment("1:ignored"))
            .unwrap();
        store.save_sync_key(folders.inbox.id, "K1").unwrap();
        let expected = identity_for(&store, id);
        store
            .conn
            .execute_batch(
                "CREATE TRIGGER ignore_read_update BEFORE UPDATE OF read ON message
                 BEGIN SELECT RAISE(IGNORE); END;",
            )
            .unwrap();
        let err = store
            .apply_mark_local_update(&expected, "K2", true)
            .unwrap_err();
        assert!(matches!(err, Error::Config(_) | Error::Db(_)), "{err:?}");
        assert_eq!(
            store.get_sync_key(folders.inbox.id).unwrap().as_deref(),
            Some("K1")
        );
        assert!(!store.get_message(id).unwrap().unwrap().read);
    }

    #[test]
    fn apply_mark_rolls_back_when_sync_key_write_is_ignored_by_trigger() {
        let (_db, store, folders) = setup("sync_key_ignore");
        let id = store
            .upsert_message(folders.inbox.id, &message_with_attachment("1:ignored"))
            .unwrap();
        store.save_sync_key(folders.inbox.id, "K1").unwrap();
        let expected = identity_for(&store, id);
        store
            .conn
            .execute_batch(
                "CREATE TRIGGER ignore_sync_update BEFORE UPDATE ON sync_state
                 BEGIN SELECT RAISE(IGNORE); END;",
            )
            .unwrap();
        let err = store
            .apply_mark_local_update(&expected, "K2", true)
            .unwrap_err();
        assert!(matches!(err, Error::Db(_)), "{err:?}");
        assert_eq!(
            store.get_sync_key(folders.inbox.id).unwrap().as_deref(),
            Some("K1")
        );
        assert!(!store.get_message(id).unwrap().unwrap().read);
    }

    #[test]
    fn apply_delete_and_relocate_reject_ignored_sql_writes() {
        let (_db, store, folders) = setup("delete_ignore");
        let id = store
            .upsert_message(folders.inbox.id, &message_with_attachment("1:ignored"))
            .unwrap();
        store.save_sync_key(folders.inbox.id, "K1").unwrap();
        let expected = identity_for(&store, id);

        // 永久删除被 TRIGGER RAISE(IGNORE) 跳过：必须报错并回滚 SyncKey。
        store
            .conn
            .execute_batch(
                "CREATE TRIGGER ignore_message_delete BEFORE DELETE ON message
                 BEGIN SELECT RAISE(IGNORE); END;",
            )
            .unwrap();
        let err = store
            .apply_delete_local_update(&expected, "K2", true)
            .unwrap_err();
        assert!(matches!(err, Error::Db(_)), "{err:?}");
        assert_eq!(
            store.get_sync_key(folders.inbox.id).unwrap().as_deref(),
            Some("K1")
        );
        assert!(store.get_message(id).unwrap().is_some());

        // 软删除走 merge 分支时 DELETE 同样被跳过：报错且源/目标/SyncKey 不变。
        let target_id = store
            .upsert_message(folders.deleted.id, &message_with_attachment("4:ignored"))
            .unwrap();
        let err = store
            .apply_delete_local_update(&expected, "K3", false)
            .unwrap_err();
        assert!(matches!(err, Error::Db(_)), "{err:?}");
        assert_eq!(
            store.get_sync_key(folders.inbox.id).unwrap().as_deref(),
            Some("K1")
        );
        assert!(store.get_message(id).unwrap().is_some());
        assert!(store.get_message(target_id).unwrap().is_some());

        // 软删除走 relocate 分支时 UPDATE 被跳过：报错并回滚。
        store
            .conn
            .execute_batch("DROP TRIGGER ignore_message_delete;")
            .unwrap();
        // 删除冲突目标，使软删除走 UPDATE relocate 分支。
        let target_identity = identity_for(&store, target_id);
        assert!(store.delete_message_by_id(&target_identity).unwrap());
        store
            .conn
            .execute_batch(
                "CREATE TRIGGER ignore_message_update BEFORE UPDATE ON message
                 BEGIN SELECT RAISE(IGNORE); END;",
            )
            .unwrap();
        let err = store
            .apply_delete_local_update(&expected, "K4", false)
            .unwrap_err();
        assert!(matches!(err, Error::Db(_)), "{err:?}");
        assert_eq!(
            store.get_sync_key(folders.inbox.id).unwrap().as_deref(),
            Some("K1")
        );
        let unchanged = store.get_message(id).unwrap().unwrap();
        assert_eq!(unchanged.folder_id, folders.inbox.id);
        assert_eq!(unchanged.server_id, "1:ignored");

        // 直接 relocate 同样验证 UPDATE 行数。
        let err = store
            .relocate_message(&expected, folders.junk.id, "5:ignored")
            .unwrap_err();
        assert!(matches!(err, Error::Db(_)), "{err:?}");
        let unchanged = store.get_message(id).unwrap().unwrap();
        assert_eq!(unchanged.folder_id, folders.inbox.id);
        assert_eq!(unchanged.server_id, "1:ignored");
    }
}
