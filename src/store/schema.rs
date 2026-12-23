//! 建表与最小迁移（DESIGN.md §5.1）。
//!
//! 所有建表语句使用 `IF NOT EXISTS`；当前 schema 版本记录在 `PRAGMA user_version`。
//! 打开连接时必须启用 `PRAGMA foreign_keys = ON`（SQLite 的外键开关是连接级的）。

use std::path::PathBuf;

use rusqlite::Connection;

use crate::error::{Error, Result};

/// 当前 schema 版本（写入 `PRAGMA user_version`）。
///
/// - v1：初始 schema；
/// - v2：`message` 增加 `body_html` / `html_state`（HTML 读信缓存）；
/// - v3：`message` 增加 `body_is_html`（草稿原生正文类型标记）；
/// - v4：`message` 增加 4 个可空线程头缓存列（P14 回复）。
pub const SCHEMA_VERSION: i64 = 4;
/// 数据目录名：macOS 为 `~/Library/Application Support/eas-cli`，
/// Windows 为 `%LOCALAPPDATA%\eas-cli`。
pub const DATA_DIR_NAME: &str = "eas-cli";
pub const DB_FILE_NAME: &str = "eas.db";
pub const ATTACHMENTS_DIR_NAME: &str = "attachments";

/// 新建/确保 schema 存在，并按 `user_version` 执行迁移。
pub fn init(conn: &Connection) -> Result<()> {
    conn.pragma_update(None, "foreign_keys", "ON")?;
    conn.execute_batch(SCHEMA_SQL)?;

    let version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version > SCHEMA_VERSION {
        return Err(Error::Db(format!(
            "database schema version {version} is newer than supported version {SCHEMA_VERSION}"
        )));
    }
    if version == 0 {
        // 新建库：SCHEMA_SQL 已经建出最新完整列。
        conn.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        return Ok(());
    }
    if version < SCHEMA_VERSION {
        migrate(conn, version)?;
        conn.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    }
    Ok(())
}

/// 从旧版本迁移到当前 schema 版本（幂等：已存在的列不重复添加）。
fn migrate(conn: &Connection, from_version: i64) -> Result<()> {
    if from_version < 2 {
        // v1 -> v2：message 增加 HTML 正文缓存列。
        if !message_has_column(conn, "body_html")? {
            conn.execute_batch("ALTER TABLE message ADD COLUMN body_html TEXT;")?;
        }
        if !message_has_column(conn, "html_state")? {
            conn.execute_batch(
                "ALTER TABLE message ADD COLUMN html_state TEXT NOT NULL DEFAULT 'missing';",
            )?;
        }
    }
    if from_version < 3 {
        // v2 -> v3：message 增加草稿原生正文类型列（旧行默认 0=纯文本）。
        if !message_has_column(conn, "body_is_html")? {
            conn.execute_batch(
                "ALTER TABLE message ADD COLUMN body_is_html INTEGER NOT NULL DEFAULT 0;",
            )?;
        }
    }
    if from_version < 4 {
        // v3 -> v4：message 增加 4 个可空线程头缓存列（旧行默认 NULL）。
        for column in [
            "internet_message_id",
            "in_reply_to",
            "references_header",
            "reply_to_addr",
        ] {
            if !message_has_column(conn, column)? {
                conn.execute_batch(&format!("ALTER TABLE message ADD COLUMN {column} TEXT;"))?;
            }
        }
    }
    Ok(())
}

fn message_has_column(conn: &Connection, column: &str) -> Result<bool> {
    let mut stmt = conn.prepare("PRAGMA table_info(message)")?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(1))?;
    for name in rows {
        if name? == column {
            return Ok(true);
        }
    }
    Ok(false)
}

/// 默认数据目录：Windows 优先 `%LOCALAPPDATA%\eas-cli`（回退 `dirs::data_local_dir()`），
/// 其它平台为 `dirs::data_dir()/eas-cli`。
pub fn default_data_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        let base = std::env::var_os("LOCALAPPDATA")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .or_else(dirs::data_local_dir);
        base.map(|dir| dir.join(DATA_DIR_NAME))
    }
    #[cfg(not(windows))]
    {
        dirs::data_dir().map(|dir| dir.join(DATA_DIR_NAME))
    }
}

/// 默认 SQLite 路径：`<数据目录>/eas.db`。
pub fn default_db_path() -> Option<PathBuf> {
    default_data_dir().map(|dir| dir.join(DB_FILE_NAME))
}

/// 附件本地存储目录：`<数据目录>/attachments`（`download` 默认落盘位置）。
pub fn default_attachments_dir() -> Option<PathBuf> {
    default_data_dir().map(|dir| dir.join(ATTACHMENTS_DIR_NAME))
}

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS account (
    id          INTEGER PRIMARY KEY,
    email       TEXT NOT NULL UNIQUE,
    server      TEXT NOT NULL,
    device_id   TEXT NOT NULL,
    device_type TEXT NOT NULL DEFAULT 'eascli',
    created_at  TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS folder (
    id          INTEGER PRIMARY KEY,
    account_id  INTEGER NOT NULL REFERENCES account(id),
    server_id   TEXT NOT NULL,
    parent_id   TEXT NOT NULL DEFAULT '0',
    name        TEXT NOT NULL,
    type        INTEGER NOT NULL DEFAULT 0,
    last_sync   TEXT,
    UNIQUE(account_id, server_id)
);

CREATE TABLE IF NOT EXISTS sync_state (
    folder_id   INTEGER PRIMARY KEY REFERENCES folder(id),
    sync_key    TEXT NOT NULL,
    updated_at  TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS message (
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
    internet_message_id TEXT,
    in_reply_to         TEXT,
    references_header   TEXT,
    reply_to_addr       TEXT,
    has_attachments INTEGER NOT NULL DEFAULT 0,
    smime           TEXT,
    UNIQUE(folder_id, server_id)
);

CREATE TABLE IF NOT EXISTS attachment (
    id            INTEGER PRIMARY KEY,
    message_id    INTEGER NOT NULL REFERENCES message(id) ON DELETE CASCADE,
    display_name  TEXT,
    file_reference TEXT NOT NULL,
    size          INTEGER,
    is_inline     INTEGER NOT NULL DEFAULT 0,
    content_id    TEXT,
    local_path    TEXT
);

CREATE INDEX IF NOT EXISTS idx_message_folder_date ON message(folder_id, received_at DESC);
CREATE INDEX IF NOT EXISTS idx_message_server_id ON message(server_id);
CREATE INDEX IF NOT EXISTS idx_attachment_message ON attachment(message_id);

CREATE TABLE IF NOT EXISTS cert_cache (
    id          INTEGER PRIMARY KEY,
    email       TEXT NOT NULL,
    cert_der    BLOB NOT NULL,
    not_before  TEXT,
    not_after   TEXT,
    subject     TEXT,
    issuer      TEXT,
    source      TEXT NOT NULL,
    fetched_at  TEXT NOT NULL,
    UNIQUE(email, cert_der)
);
"#;
