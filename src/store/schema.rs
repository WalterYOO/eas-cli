//! 建表与最小迁移（DESIGN.md §5.1）。
#![allow(dead_code)]
//!
//! 所有建表语句使用 `IF NOT EXISTS`；当前 schema 版本记录在 `PRAGMA user_version`。
//! 打开连接时必须启用 `PRAGMA foreign_keys = ON`（SQLite 的外键开关是连接级的）。

use std::path::PathBuf;

use rusqlite::Connection;

use crate::error::{Error, Result};

/// 当前 schema 版本（写入 `PRAGMA user_version`）。
pub const SCHEMA_VERSION: i64 = 1;
/// 数据目录名：`~/Library/Application Support/eas-cli`（macOS 的 `dirs::data_dir()`）。
pub const DATA_DIR_NAME: &str = "eas-cli";
pub const DB_FILE_NAME: &str = "eas.db";
pub const ATTACHMENTS_DIR_NAME: &str = "attachments";

/// 新建/确保 schema 存在，并按 `user_version` 做最小版本检查。
pub fn init(conn: &Connection) -> Result<()> {
    conn.pragma_update(None, "foreign_keys", "ON")?;
    conn.execute_batch(SCHEMA_SQL)?;

    let version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version == 0 {
        conn.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    } else if version > SCHEMA_VERSION {
        return Err(Error::Db(format!(
            "database schema version {version} is newer than supported version {SCHEMA_VERSION}"
        )));
    }
    Ok(())
}

/// 默认数据目录：`dirs::data_dir()/eas-cli`。
pub fn default_data_dir() -> Option<PathBuf> {
    dirs::data_dir().map(|dir| dir.join(DATA_DIR_NAME))
}

/// 默认 SQLite 路径：`~/Library/Application Support/eas-cli/eas.db`。
pub fn default_db_path() -> Option<PathBuf> {
    default_data_dir().map(|dir| dir.join(DB_FILE_NAME))
}

/// 附件本地存储目录：`~/Library/Application Support/eas-cli/attachments`（P4 下载用）。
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
