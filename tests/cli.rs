//! 发布前 CLI 端到端契约测试（离线）：真实二进制 + 临时配置目录。
//!
//! 覆盖 `--help` / `--version`、clap 用法错误退出码 2、配置/输入错误退出码 1、
//! `--json` 模式下错误不污染 stdout，以及有效配置下 `whoami`/`list` 的离线行为。

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(unix)]
fn set_private_config_permissions(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}

#[cfg(not(unix))]
fn set_private_config_permissions(_path: &Path) {}

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_eas-cli")
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "eas-cli-it-{tag}-{}-{nanos}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn run(args: &[&str], home: Option<&Path>, stdin: Stdio) -> Output {
    let mut cmd = Command::new(bin());
    cmd.args(args).stdin(stdin);
    if let Some(home) = home {
        cmd.env("HOME", home);
        #[cfg(windows)]
        {
            cmd.env("USERPROFILE", home);
            cmd.env("APPDATA", home.join("AppData").join("Roaming"));
            cmd.env("LOCALAPPDATA", home.join("AppData").join("Local"));
        }
    }
    cmd.output().expect("run eas-cli")
}

fn data_dir(home: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        home.join("AppData").join("Local").join("eas-cli")
    }
    #[cfg(not(windows))]
    {
        home.join("Library")
            .join("Application Support")
            .join("eas-cli")
    }
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn help_and_version_work_for_all_commands() {
    let top = run(&["--help"], None, Stdio::null());
    assert_eq!(top.status.code(), Some(0), "stderr={}", stderr(&top));
    assert!(stderr(&top).is_empty(), "stderr={}", stderr(&top));
    let help = stdout(&top);
    for needle in [
        "login",
        "whoami",
        "version",
        "folders",
        "sync",
        "watch",
        "list",
        "read",
        "show",
        "search",
        "attachments",
        "download",
        "export",
        "send",
        "mark",
        "move",
        "delete",
        "smime",
        "certs",
        "--config",
        "--json",
        "--quiet",
    ] {
        assert!(help.contains(needle), "top-level help missing {needle}");
    }
    assert!(
        help.contains("pfx_password_env"),
        "top-level help must document pfx_password_env: {help}"
    );
    assert!(
        help.contains("--pfx-pass-stdin"),
        "top-level help must document --pfx-pass-stdin: {help}"
    );
    assert!(!help.contains("pfx_pass_env"), "{help}");
    assert!(help.contains("--pfx-pass-stdin"), "{help}");
    assert!(!help.contains("--pfx-password-stdin"), "{help}");
    assert!(!help.contains("list/read/show"), "{help}");
    assert!(!help.contains("server_id 1"), "{help}");
    assert!(help.contains("`watch` 抑制"), "{help}");

    for args in [
        vec!["login", "--help"],
        vec!["whoami", "--help"],
        vec!["version", "--help"],
        vec!["folders", "--help"],
        vec!["sync", "--help"],
        vec!["watch", "--help"],
        vec!["list", "--help"],
        vec!["search", "--help"],
        vec!["read", "--help"],
        vec!["show", "--help"],
        vec!["attachments", "--help"],
        vec!["download", "--help"],
        vec!["export", "--help"],
        vec!["send", "--help"],
        vec!["mark", "--help"],
        vec!["move", "--help"],
        vec!["delete", "--help"],
        vec!["smime", "--help"],
        vec!["smime", "show", "--help"],
        vec!["certs", "--help"],
    ] {
        let out = run(&args, None, Stdio::null());
        assert_eq!(out.status.code(), Some(0), "args={args:?}");
        assert!(stderr(&out).is_empty(), "args={args:?}");
        let text = stdout(&out);
        assert!(text.contains("Usage:"), "args={args:?}: {text}");
        assert!(!text.contains("P5 实现"), "stale help: {text}");
    }

    let send_help = run(&["send", "--help"], None, Stdio::null());
    assert_eq!(send_help.status.code(), Some(0));
    let send_text = stdout(&send_help);
    assert!(
        send_text.contains("--pfx-pass-stdin"),
        "send help must document --pfx-pass-stdin: {send_text}"
    );
    assert!(send_text.contains("--pfx-pass-stdin"), "{send_text}");
    assert!(!send_text.contains("--pfx-password-stdin"), "{send_text}");

    let version = run(&["--version"], None, Stdio::null());
    assert_eq!(version.status.code(), Some(0));
    assert!(stderr(&version).is_empty());
    assert!(
        stdout(&version).contains(env!("CARGO_PKG_VERSION")),
        "version={}",
        stdout(&version)
    );

    let missing_home = Path::new("/nonexistent-eas-cli-version-home");
    let version_cmd = run(&["version"], Some(missing_home), Stdio::null());
    assert_eq!(version_cmd.status.code(), Some(0));
    assert!(stderr(&version_cmd).is_empty());
    assert_eq!(
        stdout(&version_cmd).trim(),
        format!("eas-cli {}", env!("CARGO_PKG_VERSION"))
    );

    let version_json = run(&["--json", "version"], Some(missing_home), Stdio::null());
    assert_eq!(version_json.status.code(), Some(0));
    assert!(stderr(&version_json).is_empty());
    let value: serde_json::Value = serde_json::from_str(stdout(&version_json).trim()).unwrap();
    assert_eq!(value["name"], "eas-cli");
    assert_eq!(value["version"], env!("CARGO_PKG_VERSION"));
}

#[test]
fn clap_usage_errors_exit_2_with_clean_stdout() {
    for args in [
        vec!["frobnicate"],
        vec!["login", "--email", "alice@example.com"],
        vec!["send", "--subject", "s"],
        vec!["search", "   "],
    ] {
        let out = run(&args, None, Stdio::null());
        assert_eq!(out.status.code(), Some(2), "args={args:?}");
        assert!(
            out.stdout.is_empty(),
            "args={args:?} polluted stdout: {}",
            stdout(&out)
        );
        let err = stderr(&out);
        assert!(
            err.contains("error:") && err.contains("--help"),
            "args={args:?}: {err}"
        );
    }
}

#[test]
fn config_and_login_input_errors_exit_1_without_stdout_pollution() {
    let tmp = TempDir::new("errors");
    let config = tmp.path().join("missing.toml");
    let config_arg = config.to_str().unwrap();

    let missing = run(
        &["--json", "--config", config_arg, "whoami"],
        Some(tmp.path()),
        Stdio::null(),
    );
    assert_eq!(missing.status.code(), Some(1));
    assert!(missing.stdout.is_empty(), "stdout={}", stdout(&missing));
    let err = stderr(&missing);
    assert!(err.contains("config file not found"), "{err}");
    assert!(err.contains("eas-cli login"), "{err}");

    let bad_email = run(
        &[
            "--json",
            "--config",
            config_arg,
            "login",
            "--email",
            "not-an-email",
            "--server",
            "mail.example.com",
        ],
        Some(tmp.path()),
        Stdio::null(),
    );
    assert_eq!(bad_email.status.code(), Some(1));
    assert!(bad_email.stdout.is_empty());
    assert!(
        stderr(&bad_email).contains("invalid email"),
        "{}",
        stderr(&bad_email)
    );
    assert!(!config.exists(), "invalid login must not write config");

    let bad_server = run(
        &[
            "--json",
            "--config",
            config_arg,
            "login",
            "--email",
            "alice@example.com",
            "--server",
            "https://mail.example.com/path",
        ],
        Some(tmp.path()),
        Stdio::null(),
    );
    assert_eq!(bad_server.status.code(), Some(1));
    assert!(bad_server.stdout.is_empty());
    assert!(
        stderr(&bad_server).contains("invalid server"),
        "{}",
        stderr(&bad_server)
    );
    assert!(!config.exists());

    let empty_stdin = run(
        &[
            "--json",
            "--config",
            config_arg,
            "login",
            "--email",
            "alice@example.com",
            "--server",
            "mail.example.com",
            "--password-stdin",
        ],
        Some(tmp.path()),
        Stdio::null(),
    );
    assert_eq!(empty_stdin.status.code(), Some(1));
    assert!(empty_stdin.stdout.is_empty());
    assert!(
        stderr(&empty_stdin).contains("stdin"),
        "{}",
        stderr(&empty_stdin)
    );
    assert!(!config.exists(), "failed login must not write config");
}

#[test]
fn whoami_and_missing_local_data_work_offline() {
    let tmp = TempDir::new("whoami");
    let config = tmp.path().join("config.toml");
    fs::write(
        &config,
        "[account]\nemail = \"alice@example.com\"\nserver = \"mail.example.com\"\ndevice_id = \"eascli-12345678\"\ndevice_type = \"eascli\"\n",
    )
    .unwrap();
    set_private_config_permissions(&config);
    let config_arg = config.to_str().unwrap();

    let human = run(
        &["--config", config_arg, "whoami"],
        Some(tmp.path()),
        Stdio::null(),
    );
    assert_eq!(human.status.code(), Some(0), "stderr={}", stderr(&human));
    assert!(stderr(&human).is_empty());
    let text = stdout(&human);
    assert!(text.contains("alice@example.com"), "{text}");
    assert!(text.contains("mail.example.com"), "{text}");
    assert!(text.contains("eascli-12345678"), "{text}");

    let json = run(
        &["--json", "--config", config_arg, "whoami"],
        Some(tmp.path()),
        Stdio::null(),
    );
    assert_eq!(json.status.code(), Some(0));
    assert!(stderr(&json).is_empty());
    let value: serde_json::Value = serde_json::from_str(stdout(&json).trim()).unwrap();
    assert_eq!(value["email"], "alice@example.com");
    assert_eq!(value["server"], "mail.example.com");

    let list = run(
        &["--json", "--config", config_arg, "list"],
        Some(tmp.path()),
        Stdio::null(),
    );
    assert_eq!(list.status.code(), Some(1));
    assert!(list.stdout.is_empty(), "stdout={}", stdout(&list));
    let err = stderr(&list);
    assert!(err.contains("no local mailbox data"), "{err}");
    assert!(err.contains("eas-cli sync"), "{err}");
    // 数据库应落在临时 HOME 下，不触碰真实用户目录。
    assert!(data_dir(tmp.path()).is_dir());
}

#[test]
fn watch_validates_heartbeat_and_local_data_offline() {
    let tmp = TempDir::new("watch-errors");
    let config = tmp.path().join("config.toml");
    fs::write(
        &config,
        "[account]\nemail = \"alice@example.com\"\nserver = \"mail.example.com\"\ndevice_id = \"eascli-12345678\"\ndevice_type = \"eascli\"\n",
    )
    .unwrap();
    set_private_config_permissions(&config);
    let config_arg = config.to_str().unwrap();

    // 心跳越界在联网/读取本地库前失败，错误信息含合法范围。
    for bad in ["0", "59", "8001"] {
        let out = run(
            &[
                "--config",
                config_arg,
                "watch",
                "--heartbeat",
                bad,
                "--once",
            ],
            Some(tmp.path()),
            Stdio::null(),
        );
        assert_eq!(out.status.code(), Some(1), "heartbeat={bad}");
        assert!(out.stdout.is_empty(), "stdout={}", stdout(&out));
        let err = stderr(&out);
        assert!(err.contains("60..=8000"), "heartbeat={bad}: {err}");
    }

    // 未同步过本地库：提示先 sync，且不创建本地库/不联网。
    let out = run(
        &["--json", "--config", config_arg, "watch", "--once"],
        Some(tmp.path()),
        Stdio::null(),
    );
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty(), "stdout={}", stdout(&out));
    let err = stderr(&out);
    assert!(err.contains("no local mailbox data"), "{err}");
    assert!(err.contains("eas-cli sync"), "{err}");
    assert!(
        !data_dir(tmp.path()).join("eas.db").exists(),
        "watch must not create a local database"
    );

    // --all 与 -f 互斥为 clap 用法错误（退出码 2）。
    let conflict = run(
        &["--config", config_arg, "watch", "-f", "1", "--all"],
        Some(tmp.path()),
        Stdio::null(),
    );
    assert_eq!(conflict.status.code(), Some(2));
    assert!(conflict.stdout.is_empty());
}

const MAIL_SCHEMA_SQL: &str = r#"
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
CREATE TABLE sync_state (
    folder_id   INTEGER PRIMARY KEY REFERENCES folder(id),
    sync_key    TEXT NOT NULL,
    updated_at  TEXT NOT NULL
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
CREATE TABLE attachment (
    id            INTEGER PRIMARY KEY,
    message_id    INTEGER NOT NULL REFERENCES message(id) ON DELETE CASCADE,
    display_name  TEXT,
    file_reference TEXT NOT NULL,
    size          INTEGER,
    is_inline     INTEGER NOT NULL DEFAULT 0,
    content_id    TEXT,
    local_path    TEXT
);
CREATE TABLE cert_cache (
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
PRAGMA user_version = 1;
"#;

#[allow(clippy::too_many_arguments)]
fn insert_fixture_message(
    conn: &rusqlite::Connection,
    id: i64,
    folder_id: i64,
    server_id: &str,
    subject: &str,
    from_addr: &str,
    received_at: Option<&str>,
    read: bool,
    body_text: &str,
    has_attachments: bool,
    smime: Option<&str>,
) {
    conn.execute(
        "INSERT INTO message (
             id, folder_id, server_id, subject, from_addr, to_addrs, cc_addrs, received_at,
             read, importance, message_class, body_text, body_state, has_attachments, smime
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 1, 'IPM.Note', ?10, 'full', ?11, ?12)",
        rusqlite::params![
            id,
            folder_id,
            server_id,
            subject,
            from_addr,
            r#"["bob@example.com"]"#,
            "[]",
            received_at,
            read,
            body_text,
            has_attachments,
            smime,
        ],
    )
    .unwrap();
}

/// 临时 HOME + 有效 config + 合成本地 SQLite：
/// 收件箱（folder 1）按 received_at DESC, id DESC 的 seq 为：
/// 1=id2 Newest, 2=id4 Tie B, 3=id3 Tie A, 4=id1 Old report, 5=id5 No date（NULL 时间）；
/// 垃圾邮件（folder 2 / server_id 5）有 id6 Junk（本文件夹 seq 1）。
fn setup_mail_fixture(tag: &str) -> (TempDir, PathBuf) {
    let tmp = TempDir::new(tag);
    let config = tmp.path().join("config.toml");
    fs::write(
        &config,
        "[account]\nemail = \"alice@example.com\"\nserver = \"mail.example.com\"\ndevice_id = \"eascli-12345678\"\ndevice_type = \"eascli\"\n",
    )
    .unwrap();
    set_private_config_permissions(&config);

    let data_dir = data_dir(tmp.path());
    fs::create_dir_all(&data_dir).unwrap();
    let conn = rusqlite::Connection::open(data_dir.join("eas.db")).unwrap();
    conn.execute_batch(MAIL_SCHEMA_SQL).unwrap();
    conn.execute(
        "INSERT INTO account (id, email, server, device_id, device_type, created_at)
         VALUES (1, 'alice@example.com', 'mail.example.com', 'eascli-12345678', 'eascli', '2026-12-22T00:00:00Z')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO folder (id, account_id, server_id, parent_id, name, type)
         VALUES (1, 1, '1', '0', '收件箱', 2)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO folder (id, account_id, server_id, parent_id, name, type)
         VALUES (2, 1, '5', '0', '垃圾邮件', 12)",
        [],
    )
    .unwrap();

    insert_fixture_message(
        &conn,
        1,
        1,
        "1:old",
        "Old report",
        "Alice <alice@example.com>",
        Some("2026-12-18T10:00:00Z"),
        false,
        "old body",
        false,
        None,
    );
    insert_fixture_message(
        &conn,
        2,
        1,
        "1:new",
        "Newest",
        "Alice <alice@example.com>",
        Some("2026-12-21T10:00:00Z"),
        false,
        "new body",
        false,
        None,
    );
    insert_fixture_message(
        &conn,
        3,
        1,
        "1:tieA",
        "Tie A",
        "Alice <alice@example.com>",
        Some("2026-12-20T10:00:00Z"),
        true,
        "tie a body",
        true,
        None,
    );
    insert_fixture_message(
        &conn,
        4,
        1,
        "1:tieB",
        "Tie B",
        "Bob <bob@example.com>",
        Some("2026-12-20T10:00:00Z"),
        true,
        "tie b body",
        false,
        None,
    );
    insert_fixture_message(
        &conn,
        5,
        1,
        "1:null",
        "No date",
        "Alice <alice@example.com>",
        None,
        true,
        "null body",
        false,
        Some("signed"),
    );
    insert_fixture_message(
        &conn,
        6,
        2,
        "5:junk",
        "Junk",
        "Alice <alice@example.com>",
        Some("2026-12-25T10:00:00Z"),
        false,
        "junk body",
        false,
        None,
    );
    conn.execute(
        "INSERT INTO attachment (id, message_id, display_name, file_reference, size, is_inline, content_id, local_path)
         VALUES (1, 3, 'report.pdf', '1:tieA:1', 1234, 0, NULL, NULL)",
        [],
    )
    .unwrap();
    (tmp, config)
}

/// 临时 HOME + 两个账号的本地库：当前配置账号 alice（folder 1 / message 1），
/// 另一账号 bob（folder 2 / message 2；ServerId `1:bob`）。用于验证 `--id` 只解析当前账号。
fn setup_two_account_fixture(tag: &str) -> (TempDir, PathBuf) {
    let tmp = TempDir::new(tag);
    let config = tmp.path().join("config.toml");
    fs::write(
        &config,
        "[account]\nemail = \"alice@example.com\"\nserver = \"mail.example.com\"\ndevice_id = \"eascli-12345678\"\ndevice_type = \"eascli\"\n",
    )
    .unwrap();
    set_private_config_permissions(&config);

    let data_dir = data_dir(tmp.path());
    fs::create_dir_all(&data_dir).unwrap();
    let conn = rusqlite::Connection::open(data_dir.join("eas.db")).unwrap();
    conn.execute_batch(MAIL_SCHEMA_SQL).unwrap();
    conn.execute_batch(
        "INSERT INTO account (id, email, server, device_id, device_type, created_at)
         VALUES (1, 'alice@example.com', 'mail.example.com', 'eascli-12345678', 'eascli', '2026-12-22T00:00:00Z');
         INSERT INTO account (id, email, server, device_id, device_type, created_at)
         VALUES (2, 'bob@example.com', 'mail.example.com', 'eascli-87654321', 'eascli', '2026-12-22T00:00:00Z');
         INSERT INTO folder (id, account_id, server_id, parent_id, name, type)
         VALUES (1, 1, '1', '0', '收件箱', 2);
         INSERT INTO folder (id, account_id, server_id, parent_id, name, type)
         VALUES (2, 2, '1', '0', '收件箱', 2);",
    )
    .unwrap();
    insert_fixture_message(
        &conn,
        1,
        1,
        "1:alice",
        "Alice mail",
        "Alice <alice@example.com>",
        Some("2026-12-21T10:00:00Z"),
        false,
        "alice body",
        false,
        None,
    );
    insert_fixture_message(
        &conn,
        2,
        2,
        "1:bob",
        "Bob secret mail",
        "Bob <bob@example.com>",
        Some("2026-12-21T10:00:00Z"),
        false,
        "bob secret body",
        false,
        None,
    );
    (tmp, config)
}

/// 临时 HOME + 有效 config + v2 本地库：id1 仅缓存了完整 HTML（body_text=NULL），
/// id2 为普通纯文本邮件。
fn setup_html_mail_fixture(tag: &str) -> (TempDir, PathBuf) {
    let tmp = TempDir::new(tag);
    let config = tmp.path().join("config.toml");
    fs::write(
        &config,
        "[account]\nemail = \"alice@example.com\"\nserver = \"mail.example.com\"\ndevice_id = \"eascli-12345678\"\ndevice_type = \"eascli\"\n",
    )
    .unwrap();
    set_private_config_permissions(&config);

    let data_dir = data_dir(tmp.path());
    fs::create_dir_all(&data_dir).unwrap();
    let conn = rusqlite::Connection::open(data_dir.join("eas.db")).unwrap();
    conn.execute_batch(MAIL_SCHEMA_SQL).unwrap();
    conn.execute_batch(
        "ALTER TABLE message ADD COLUMN body_html TEXT;
         ALTER TABLE message ADD COLUMN html_state TEXT NOT NULL DEFAULT 'missing';
         PRAGMA user_version = 2;",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO account (id, email, server, device_id, device_type, created_at)
         VALUES (1, 'alice@example.com', 'mail.example.com', 'eascli-12345678', 'eascli', '2026-12-22T00:00:00Z')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO folder (id, account_id, server_id, parent_id, name, type)
         VALUES (1, 1, '1', '0', '收件箱', 2)",
        [],
    )
    .unwrap();
    insert_fixture_message(
        &conn,
        1,
        1,
        "1:html-only",
        "HTML Only",
        "Alice <alice@example.com>",
        Some("2026-12-21T10:00:00Z"),
        false,
        "",
        false,
        None,
    );
    conn.execute(
        "UPDATE message SET body_text = NULL, body_state = 'full',
                body_html = '<html><body><p>Hello <b>HTML</b> &amp; more</p></body></html>',
                html_state = 'full'
         WHERE id = 1",
        [],
    )
    .unwrap();
    insert_fixture_message(
        &conn,
        2,
        1,
        "1:plain",
        "Plain",
        "Alice <alice@example.com>",
        Some("2026-12-20T10:00:00Z"),
        true,
        "plain body",
        false,
        None,
    );
    (tmp, config)
}

fn assert_ok(out: &Output) -> String {
    assert_eq!(out.status.code(), Some(0), "stderr={}", stderr(out));
    assert!(stderr(out).is_empty(), "stderr={}", stderr(out));
    stdout(out)
}

fn assert_fails_with(out: &Output, needle: &str) -> String {
    assert_eq!(
        out.status.code(),
        Some(1),
        "stdout={} stderr={}",
        stdout(out),
        stderr(out)
    );
    assert!(out.stdout.is_empty(), "stdout={}", stdout(out));
    let err = stderr(out);
    assert!(err.contains(needle), "stderr={err}");
    err
}

fn json_out(out: &Output) -> serde_json::Value {
    serde_json::from_str(stdout(out).trim()).unwrap_or_else(|err| {
        panic!("invalid JSON: {err}; stdout={}", stdout(out));
    })
}

#[test]
fn list_shows_seq_reverse_id_and_json_offline() {
    let (tmp, config) = setup_mail_fixture("list-seq");
    let cfg = config.to_str().unwrap();
    let home = Some(tmp.path());

    // 默认表格：`# id 日期 发件人 主题 已读`，seq 1 = 最新。
    let human = run(&["--config", cfg, "list"], home, Stdio::null());
    let text = assert_ok(&human);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 6, "{text}");
    assert_eq!(
        lines[0].split_whitespace().collect::<Vec<_>>(),
        vec!["#", "id", "日期", "发件人", "主题", "已读"]
    );
    let expected = [
        ("1", "2", "Newest"),
        ("2", "4", "Tie B"),
        ("3", "3", "Tie A"),
        ("4", "1", "Old report"),
        ("5", "5", "No date"),
    ];
    for (offset, (seq, id, subject)) in expected.iter().enumerate() {
        let row = lines[offset + 1];
        assert_eq!(
            row.split_whitespace().take(2).collect::<Vec<_>>(),
            vec![*seq, *id],
            "row={row}"
        );
        assert!(row.contains(subject), "row={row}");
        assert!(row.ends_with(if offset == 1 || offset == 2 {
            "已读"
        } else if offset == 0 || offset == 3 {
            "未读"
        } else {
            "已读"
        }));
    }

    // --id 兼容保留为无操作（id 列已始终显示）。
    let with_id = run(&["--config", cfg, "list", "--id"], home, Stdio::null());
    let text_with_id = assert_ok(&with_id);
    assert_eq!(text_with_id, text);

    // --json 每条都带 seq，同时保留 id / server_id。
    let json = run(&["--json", "--config", cfg, "list"], home, Stdio::null());
    let value = json_out(&json);
    let rows = value.as_array().unwrap();
    assert_eq!(rows.len(), 5);
    assert_eq!(
        rows.iter()
            .map(|r| r["seq"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        vec![1, 2, 3, 4, 5]
    );
    assert_eq!(
        rows.iter()
            .map(|r| r["id"].as_i64().unwrap())
            .collect::<Vec<_>>(),
        vec![2, 4, 3, 1, 5]
    );
    assert_eq!(rows[0]["server_id"], "1:new");
    assert_eq!(rows[1]["server_id"], "1:tieB");
    assert_eq!(rows[4]["received_at"], serde_json::Value::Null);

    // --reverse：旧→新展示，seq 不变。
    let reversed = run(&["--config", cfg, "list", "--reverse"], home, Stdio::null());
    let text = assert_ok(&reversed);
    let lines: Vec<&str> = text.lines().collect();
    let rev_expected = [
        ("5", "No date"),
        ("4", "Old report"),
        ("3", "Tie A"),
        ("2", "Tie B"),
        ("1", "Newest"),
    ];
    for (offset, (seq, subject)) in rev_expected.iter().enumerate() {
        let row = lines[offset + 1];
        assert_eq!(row.split_whitespace().next(), Some(*seq), "row={row}");
        assert!(row.contains(subject), "row={row}");
    }

    // --reverse -n 取展示排序后的前 N 条（最旧 N 封）。
    let rev_limit = run(
        &["--config", cfg, "list", "--reverse", "-n", "2"],
        home,
        Stdio::null(),
    );
    let text = assert_ok(&rev_limit);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 3, "{text}");
    assert!(
        lines[1].starts_with('5') && lines[1].contains("No date"),
        "{text}"
    );
    assert!(
        lines[2].starts_with('4') && lines[2].contains("Old report"),
        "{text}"
    );

    let limit = run(
        &["--json", "--config", cfg, "list", "-n", "2"],
        home,
        Stdio::null(),
    );
    let value = json_out(&limit);
    let rows = value.as_array().unwrap();
    assert_eq!(
        rows.iter()
            .map(|r| r["seq"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        vec![1, 2]
    );

    let rev_json = run(
        &["--json", "--config", cfg, "list", "--reverse"],
        home,
        Stdio::null(),
    );
    let value = json_out(&rev_json);
    let rows = value.as_array().unwrap();
    assert_eq!(
        rows.iter()
            .map(|r| r["seq"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        vec![5, 4, 3, 2, 1]
    );
    assert_eq!(
        rows.iter()
            .map(|r| r["id"].as_i64().unwrap())
            .collect::<Vec<_>>(),
        vec![5, 1, 3, 4, 2]
    );

    // --unread 与 -f 文件夹：seq 仍是原始文件夹内排名。
    let unread = run(
        &["--json", "--config", cfg, "list", "--unread"],
        home,
        Stdio::null(),
    );
    let value = json_out(&unread);
    let rows = value.as_array().unwrap();
    assert_eq!(
        rows.iter()
            .map(|r| r["seq"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        vec![1, 4]
    );
    assert_eq!(
        rows.iter()
            .map(|r| r["id"].as_i64().unwrap())
            .collect::<Vec<_>>(),
        vec![2, 1]
    );

    let junk = run(
        &["--json", "--config", cfg, "list", "-f", "5"],
        home,
        Stdio::null(),
    );
    let value = json_out(&junk);
    let rows = value.as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["seq"], 1);
    assert_eq!(rows[0]["id"], 6);
    assert_eq!(rows[0]["server_id"], "5:junk");
}

#[test]
fn read_defaults_to_seq_supports_id_folder_latest_and_reports_errors() {
    let (tmp, config) = setup_mail_fixture("read-seq");
    let cfg = config.to_str().unwrap();
    let home = Some(tmp.path());

    let text = assert_ok(&run(&["--config", cfg, "read", "1"], home, Stdio::null()));
    assert!(text.contains("Subject: Newest"), "{text}");
    assert!(text.contains("new body"), "{text}");

    let text = assert_ok(&run(&["--config", cfg, "read", "2"], home, Stdio::null()));
    assert!(text.contains("Subject: Tie B"), "{text}");
    assert!(text.contains("tie b body"), "{text}");

    let text = assert_ok(&run(
        &["--config", cfg, "read", "-f", "5", "1"],
        home,
        Stdio::null(),
    ));
    assert!(text.contains("Subject: Junk"), "{text}");
    assert!(text.contains("junk body"), "{text}");

    // --id：纯数字优先本地 id（id 1 是 Old report，而非 seq 1 的 Newest）。
    let text = assert_ok(&run(
        &["--config", cfg, "read", "1", "--id"],
        home,
        Stdio::null(),
    ));
    assert!(text.contains("Subject: Old report"), "{text}");
    assert!(text.contains("old body"), "{text}");

    let text = assert_ok(&run(
        &["--config", cfg, "read", "1:ne", "--id"],
        home,
        Stdio::null(),
    ));
    assert!(text.contains("Subject: Newest"), "{text}");

    // --id 在当前账号范围内解析（忽略 -f）。
    let text = assert_ok(&run(
        &["--config", cfg, "read", "-f", "5", "1", "--id"],
        home,
        Stdio::null(),
    ));
    assert!(text.contains("Subject: Old report"), "{text}");

    let ambiguous = run(
        &["--config", cfg, "read", "1:tie", "--id"],
        home,
        Stdio::null(),
    );
    let err = assert_fails_with(&ambiguous, "ambiguous");
    assert!(err.contains("1:tieA") && err.contains("1:tieB"), "{err}");

    // --latest / --latest --reverse / -f。
    let text = assert_ok(&run(
        &["--config", cfg, "read", "--latest"],
        home,
        Stdio::null(),
    ));
    assert!(text.contains("Subject: Newest"), "{text}");
    let text = assert_ok(&run(
        &["--config", cfg, "read", "--latest", "--reverse"],
        home,
        Stdio::null(),
    ));
    assert!(text.contains("Subject: No date"), "{text}");
    let text = assert_ok(&run(
        &["--config", cfg, "read", "-f", "5", "--latest"],
        home,
        Stdio::null(),
    ));
    assert!(text.contains("Subject: Junk"), "{text}");
    let text = assert_ok(&run(
        &["--config", cfg, "read", "-f", "5", "--latest", "--reverse"],
        home,
        Stdio::null(),
    ));
    assert!(text.contains("Subject: Junk"), "{text}");

    // 非法/越界/负数/非数字：退出码 1，stdout 为空，提示清晰。
    let err = assert_fails_with(
        &run(&["--config", cfg, "read", "0"], home, Stdio::null()),
        "sequence number 0",
    );
    assert!(err.contains("start at 1"), "{err}");

    let err = assert_fails_with(
        &run(
            &["--json", "--config", cfg, "read", "99"],
            home,
            Stdio::null(),
        ),
        "sequence 99",
    );
    assert!(err.contains("not found"), "{err}");
    assert!(err.contains("5 message(s)"), "{err}");

    let err = assert_fails_with(
        &run(&["--config", cfg, "read", "-1"], home, Stdio::null()),
        "positive integer",
    );
    assert!(err.contains("negative") || err.contains("-1"), "{err}");

    let err = assert_fails_with(
        &run(&["--config", cfg, "read", "abc"], home, Stdio::null()),
        "--id",
    );
    assert!(err.contains("sequence number"), "{err}");

    // 冲突参数：clap 用法错误（非 0 退出，stdout 为空）。
    for args in [
        vec!["--config", cfg, "read", "1", "--reverse"],
        vec!["--config", cfg, "read", "--latest", "1"],
        vec!["--config", cfg, "read", "--latest", "--id", "1"],
        vec!["--config", cfg, "read", "--reverse"],
    ] {
        let out = run(&args, home, Stdio::null());
        assert_ne!(out.status.code(), Some(0), "args={args:?}");
        assert!(
            out.stdout.is_empty(),
            "args={args:?} stdout={}",
            stdout(&out)
        );
        assert!(!stderr(&out).is_empty(), "args={args:?}");
    }
}

#[test]
fn cli_id_resolution_is_scoped_to_current_account_offline() {
    let (tmp, config) = setup_two_account_fixture("account-scope");
    let cfg = config.to_str().unwrap();
    let home = Some(tmp.path());

    let text = assert_ok(&run(
        &["--config", cfg, "show", "1", "--id"],
        home,
        Stdio::null(),
    ));
    assert!(text.contains("1:alice"), "{text}");

    // 另一账号的本地 id 在所有 CLI 邮件命令上都按未找到拒绝，不泄露内容。
    for args in [
        vec!["--config", cfg, "read", "2", "--id"],
        vec!["--config", cfg, "show", "2", "--id"],
        vec!["--config", cfg, "attachments", "2", "--id"],
        vec!["--config", cfg, "download", "2", "1", "--id"],
        vec!["--config", cfg, "mark", "2", "--id", "--read"],
        vec!["--config", cfg, "move", "2", "--id", "收件箱"],
        vec!["--config", cfg, "delete", "2", "--id"],
    ] {
        let out = run(&args, home, Stdio::null());
        let err = assert_fails_with(&out, "message not found");
        assert!(!err.contains("1:bob"), "args={args:?} err={err}");
        assert!(!err.contains("Bob secret mail"), "args={args:?} err={err}");
    }

    // 另一账号的 ServerId 前缀同样按未找到处理。
    let out = run(
        &["--config", cfg, "read", "1:bob", "--id"],
        home,
        Stdio::null(),
    );
    let err = assert_fails_with(&out, "message not found");
    assert!(!err.contains("bob secret body"), "err={err}");
}

#[test]
fn read_html_shows_raw_html_json_fields_and_default_html_fallback_offline() {
    let (tmp, config) = setup_html_mail_fixture("read-html");
    let cfg = config.to_str().unwrap();
    let home = Some(tmp.path());
    let raw_html = "<html><body><p>Hello <b>HTML</b> &amp; more</p></body></html>";

    // read --html：human 输出原始 HTML（不转文本），头部信息齐全。
    let text = assert_ok(&run(
        &["--config", cfg, "read", "1", "--html"],
        home,
        Stdio::null(),
    ));
    assert!(text.contains("Subject: HTML Only"), "{text}");
    assert!(text.contains(raw_html), "{text}");
    assert!(!text.contains("Hello HTML"), "{text}");
    assert!(!text.contains("hello html"), "{text}");

    // read --html --json：合法 JSON，自定义字段与消息字段都在。
    let out = run(
        &["--json", "--config", cfg, "read", "1", "--html"],
        home,
        Stdio::null(),
    );
    let value = json_out(&out);
    assert_eq!(value["id"], 1);
    assert_eq!(value["subject"], "HTML Only");
    assert_eq!(value["body_state"], "full");
    assert_eq!(value["html_state"], "full");
    assert_eq!(value["body_html"], raw_html);
    assert_eq!(value["html_fetched"], false);
    assert_eq!(value["html_truncated"], false);
    assert_eq!(value["html_fetch_warning"], serde_json::Value::Null);
    assert_eq!(value["html_fallback_used"], false);
    assert_eq!(value["fetched"], false);

    // 默认 read：body_text 为空但已有完整 HTML 缓存 → 离线转成可读文本（不联网、不取凭据）。
    let out = run(
        &["--json", "--config", cfg, "read", "1"],
        home,
        Stdio::null(),
    );
    let value = json_out(&out);
    assert_eq!(value["body_text"], "Hello HTML & more");
    assert_eq!(value["body_state"], "full");
    assert_eq!(value["html_state"], "full");
    assert_eq!(value["body_html"], raw_html);
    assert_eq!(value["html_fallback_used"], true);
    assert_eq!(value["html_fetched"], false);
    assert_eq!(value["html_fetch_warning"], serde_json::Value::Null);
    assert_eq!(value["fetch_warning"], serde_json::Value::Null);
    assert_eq!(value["fetched"], false);
    assert_eq!(value["truncated"], false);

    let text = assert_ok(&run(&["--config", cfg, "read", "1"], home, Stdio::null()));
    assert!(text.contains("Subject: HTML Only"), "{text}");
    assert!(text.contains("Hello HTML & more"), "{text}");
    assert!(!text.contains("<b>"), "{text}");
    assert!(!text.contains("&amp;"), "{text}");

    // 再次读取不改变结果（已写回 body_text，不再触发回退或联网）。
    let out = run(
        &["--json", "--config", cfg, "read", "1"],
        home,
        Stdio::null(),
    );
    let value = json_out(&out);
    assert_eq!(value["body_text"], "Hello HTML & more");
    assert_eq!(value["html_fallback_used"], false);
    assert_eq!(value["html_fetched"], false);

    // 普通纯文本邮件行为不变，JSON 仍包含 additive 的 html_state。
    let text = assert_ok(&run(&["--config", cfg, "read", "2"], home, Stdio::null()));
    assert!(text.contains("Subject: Plain"), "{text}");
    assert!(text.contains("plain body"), "{text}");
    let out = run(
        &["--json", "--config", cfg, "read", "2"],
        home,
        Stdio::null(),
    );
    let value = json_out(&out);
    assert_eq!(value["body_text"], "plain body");
    assert_eq!(value["html_state"], "missing");
    assert!(value.get("body_html").is_some());
    assert_eq!(value["body_html"], serde_json::Value::Null);

    // 无本地数据/参数错误行为与默认 read 一致。
    let err = assert_fails_with(
        &run(
            &["--config", cfg, "read", "99", "--html"],
            home,
            Stdio::null(),
        ),
        "sequence 99",
    );
    assert!(err.contains("not found"), "{err}");
}

#[test]
fn show_outputs_metadata_without_body_for_seq_id_latest_and_folder() {
    let (tmp, config) = setup_mail_fixture("show-seq");
    let cfg = config.to_str().unwrap();
    let home = Some(tmp.path());

    let text = assert_ok(&run(&["--config", cfg, "show", "1"], home, Stdio::null()));
    assert!(text.contains("seq: 1\n"), "{text}");
    assert!(text.contains("id: 2\n"), "{text}");
    assert!(text.contains("server_id: 1:new\n"), "{text}");
    assert!(text.contains("folder_id: 1\n"), "{text}");
    assert!(text.contains("folder_name: 收件箱\n"), "{text}");
    assert!(text.contains("folder_server_id: 1\n"), "{text}");
    assert!(text.contains("subject: Newest\n"), "{text}");
    assert!(text.contains("read: false\n"), "{text}");
    assert!(text.contains("importance: 1\n"), "{text}");
    assert!(text.contains("message_class: IPM.Note\n"), "{text}");
    assert!(text.contains("body_state: full\n"), "{text}");
    assert!(text.contains("has_attachments: false\n"), "{text}");
    assert!(text.contains("smime: -\n"), "{text}");
    assert!(text.contains("attachments: -\n"), "{text}");
    assert!(!text.contains("new body"), "{text}");

    let out = run(
        &["--json", "--config", cfg, "show", "3"],
        home,
        Stdio::null(),
    );
    let raw = assert_ok(&out);
    assert!(!raw.contains("tie a body"), "{raw}");
    let value = json_out(&out);
    assert_eq!(value["seq"], 3);
    assert_eq!(value["id"], 3);
    assert_eq!(value["server_id"], "1:tieA");
    assert_eq!(value["folder_id"], 1);
    assert_eq!(value["folder_name"], "收件箱");
    assert_eq!(value["folder_server_id"], "1");
    assert_eq!(value["received_at"], "2026-12-20T10:00:00Z");
    assert_eq!(value["from_addr"], "Alice <alice@example.com>");
    assert_eq!(value["to_addrs"][0], "bob@example.com");
    assert_eq!(value["cc_addrs"].as_array().unwrap().len(), 0);
    assert_eq!(value["subject"], "Tie A");
    assert_eq!(value["read"], true);
    assert_eq!(value["importance"], 1);
    assert_eq!(value["message_class"], "IPM.Note");
    assert_eq!(value["body_state"], "full");
    assert_eq!(value["has_attachments"], true);
    assert_eq!(value["smime"], serde_json::Value::Null);
    assert_eq!(value["attachments"][0]["id"], 1);
    assert_eq!(value["attachments"][0]["display_name"], "report.pdf");
    assert_eq!(value["attachments"][0]["file_reference"], "1:tieA:1");
    assert_eq!(value["attachments"][0]["size"], 1234);
    assert_eq!(value["attachments"][0]["is_inline"], false);
    assert!(value.get("body_text").is_none());
    assert!(value.get("body").is_none());

    // NULL 时间 + smime 状态。
    let out = run(
        &["--json", "--config", cfg, "show", "5"],
        home,
        Stdio::null(),
    );
    let value = json_out(&out);
    assert_eq!(value["seq"], 5);
    assert_eq!(value["id"], 5);
    assert_eq!(value["received_at"], serde_json::Value::Null);
    assert_eq!(value["smime"], "signed");
    assert_eq!(value["smime_hint"], "S/MIME signed message");

    // --latest / --latest --reverse / -f。
    let out = run(
        &["--json", "--config", cfg, "show", "--latest"],
        home,
        Stdio::null(),
    );
    let value = json_out(&out);
    assert_eq!(value["seq"], 1);
    assert_eq!(value["id"], 2);

    let out = run(
        &["--json", "--config", cfg, "show", "--latest", "--reverse"],
        home,
        Stdio::null(),
    );
    let value = json_out(&out);
    assert_eq!(value["seq"], 5);
    assert_eq!(value["id"], 5);

    let out = run(
        &["--json", "--config", cfg, "show", "-f", "5", "1"],
        home,
        Stdio::null(),
    );
    let value = json_out(&out);
    assert_eq!(value["seq"], 1);
    assert_eq!(value["id"], 6);
    assert_eq!(value["folder_name"], "垃圾邮件");
    assert_eq!(value["folder_server_id"], "5");

    // --id：按所在文件夹计算 seq，且忽略 -f。
    let out = run(
        &["--json", "--config", cfg, "show", "1", "--id"],
        home,
        Stdio::null(),
    );
    let value = json_out(&out);
    assert_eq!(value["id"], 1);
    assert_eq!(value["seq"], 4);
    assert_eq!(value["folder_name"], "收件箱");

    let out = run(
        &["--json", "--config", cfg, "show", "-f", "5", "1", "--id"],
        home,
        Stdio::null(),
    );
    let value = json_out(&out);
    assert_eq!(value["id"], 1);
    assert_eq!(value["seq"], 4);
    assert_eq!(value["folder_name"], "收件箱");

    assert_fails_with(
        &run(&["--config", cfg, "show", "0"], home, Stdio::null()),
        "sequence number 0",
    );
    assert_fails_with(
        &run(
            &["--json", "--config", cfg, "show", "99"],
            home,
            Stdio::null(),
        ),
        "sequence 99",
    );
    assert_fails_with(
        &run(&["--config", cfg, "show", "-1"], home, Stdio::null()),
        "positive integer",
    );
    assert_fails_with(
        &run(&["--config", cfg, "show", "abc"], home, Stdio::null()),
        "--id",
    );
    for args in [
        vec!["--config", cfg, "show", "1", "--reverse"],
        vec!["--config", cfg, "show", "--latest", "1"],
        vec!["--config", cfg, "show", "--reverse"],
    ] {
        let out = run(&args, home, Stdio::null());
        assert_ne!(out.status.code(), Some(0), "args={args:?}");
        assert!(out.stdout.is_empty(), "args={args:?}");
    }
}

#[test]
fn attachments_and_mutating_commands_resolve_seq_and_id_offline() {
    let (tmp, config) = setup_mail_fixture("seq-other");
    let cfg = config.to_str().unwrap();
    let home = Some(tmp.path());

    // attachments：seq 默认 + --id + -f。
    let text = assert_ok(&run(
        &["--config", cfg, "attachments", "3"],
        home,
        Stdio::null(),
    ));
    assert!(text.contains("report.pdf"), "{text}");
    assert!(text.contains("1:tieA:1"), "{text}");
    assert!(text.contains("1234"), "{text}");

    let text = assert_ok(&run(
        &["--config", cfg, "attachments", "1:tieA", "--id"],
        home,
        Stdio::null(),
    ));
    assert!(text.contains("report.pdf"), "{text}");

    let text = assert_ok(&run(
        &["--config", cfg, "attachments", "-f", "5", "1"],
        home,
        Stdio::null(),
    ));
    assert_eq!(text, "no attachments\n");

    assert_fails_with(
        &run(&["--config", cfg, "attachments", "99"], home, Stdio::null()),
        "sequence 99",
    );
    assert_fails_with(
        &run(
            &["--config", cfg, "attachments", "abc"],
            home,
            Stdio::null(),
        ),
        "--id",
    );
    assert_fails_with(
        &run(
            &["--config", cfg, "attachments", "1:tie", "--id"],
            home,
            Stdio::null(),
        ),
        "ambiguous",
    );

    // download：无效 seq / 非数字提示 / --id 不存在都在取凭据前失败。
    assert_fails_with(
        &run(
            &["--config", cfg, "download", "99", "1"],
            home,
            Stdio::null(),
        ),
        "sequence 99",
    );
    assert_fails_with(
        &run(
            &["--config", cfg, "download", "abc", "1"],
            home,
            Stdio::null(),
        ),
        "--id",
    );
    assert_fails_with(
        &run(
            &["--config", cfg, "download", "1:nope", "1", "--id"],
            home,
            Stdio::null(),
        ),
        "not found",
    );

    // mark：seq 解析成功后因本地缺少 SyncKey 在取凭据前失败；--id 同样。
    let err = assert_fails_with(
        &run(
            &["--config", cfg, "mark", "1", "--read"],
            home,
            Stdio::null(),
        ),
        "no local SyncKey",
    );
    assert!(err.contains("收件箱"), "{err}");
    let err = assert_fails_with(
        &run(
            &["--config", cfg, "mark", "1", "--id", "--read"],
            home,
            Stdio::null(),
        ),
        "no local SyncKey",
    );
    assert!(err.contains("收件箱"), "{err}");
    assert_fails_with(
        &run(
            &["--config", cfg, "mark", "99", "--read"],
            home,
            Stdio::null(),
        ),
        "sequence 99",
    );
    assert_fails_with(
        &run(
            &["--config", cfg, "mark", "abc", "--read"],
            home,
            Stdio::null(),
        ),
        "--id",
    );

    // delete：同样在 SyncKey 校验前完成 seq / --id 解析。
    assert_fails_with(
        &run(&["--config", cfg, "delete", "1"], home, Stdio::null()),
        "no local SyncKey",
    );
    assert_fails_with(
        &run(
            &["--config", cfg, "delete", "1", "--id"],
            home,
            Stdio::null(),
        ),
        "no local SyncKey",
    );
    assert_fails_with(
        &run(&["--config", cfg, "delete", "99"], home, Stdio::null()),
        "sequence 99",
    );
    assert_fails_with(
        &run(&["--config", cfg, "delete", "abc"], home, Stdio::null()),
        "--id",
    );

    // move：序列解析到消息后再校验目标文件夹（不取凭据）。
    let err = assert_fails_with(
        &run(
            &["--config", cfg, "move", "1", "不存在文件夹"],
            home,
            Stdio::null(),
        ),
        "folder not found",
    );
    assert!(err.contains("不存在文件夹"), "{err}");
    let err = assert_fails_with(
        &run(
            &["--config", cfg, "move", "1", "--id", "不存在文件夹"],
            home,
            Stdio::null(),
        ),
        "folder not found",
    );
    assert!(err.contains("不存在文件夹"), "{err}");
    assert_fails_with(
        &run(
            &["--config", cfg, "move", "99", "垃圾邮件"],
            home,
            Stdio::null(),
        ),
        "sequence 99",
    );
    assert_fails_with(
        &run(
            &["--config", cfg, "move", "abc", "垃圾邮件"],
            home,
            Stdio::null(),
        ),
        "--id",
    );

    // smime show：seq / --id / -f 解析后命中非 S/MIME 邮件（不联网、不取凭据）。
    for (args, server_id) in [
        (vec!["--config", cfg, "smime", "show", "1"], "1:new"),
        (vec!["--config", cfg, "smime", "show", "1", "--id"], "1:old"),
        (
            vec!["--config", cfg, "smime", "show", "-f", "5", "1"],
            "5:junk",
        ),
    ] {
        let out = run(&args, home, Stdio::null());
        let err = assert_fails_with(&out, "not an S/MIME message");
        assert!(err.contains(server_id), "args={args:?}: {err}");
    }
    assert_fails_with(
        &run(
            &["--config", cfg, "smime", "show", "99"],
            home,
            Stdio::null(),
        ),
        "sequence 99",
    );
    assert_fails_with(
        &run(
            &["--config", cfg, "smime", "show", "abc"],
            home,
            Stdio::null(),
        ),
        "--id",
    );
}

#[test]
fn list_and_search_json_omit_body_html_offline() {
    let (tmp, config) = setup_html_mail_fixture("list-search-html");
    let cfg = config.to_str().unwrap();
    let home = Some(tmp.path());
    let raw_html = "<html><body><p>Hello <b>HTML</b> &amp; more</p></body></html>";

    // list --json：不输出 body_html（即使本地有缓存），也不泄漏原始 HTML；html_state 仍保留。
    let out = run(&["--json", "--config", cfg, "list"], home, Stdio::null());
    let raw = stdout(&out);
    assert!(!raw.contains("body_html"), "stdout={raw}");
    assert!(!raw.contains(raw_html), "stdout={raw}");
    assert!(!raw.contains("<b>HTML</b>"), "stdout={raw}");
    let rows = json_out(&out);
    let rows = rows.as_array().unwrap();
    assert_eq!(rows.len(), 2);
    let html_row = rows.iter().find(|row| row["id"] == 1).unwrap();
    assert_eq!(html_row["html_state"], "full");
    assert!(html_row.get("body_html").is_none());
    assert!(rows.iter().all(|row| row.get("body_html").is_none()));

    // search --json：同样不包含 body_html，仅保留 html_state。
    let out = run(
        &["--json", "--config", cfg, "search", "HTML"],
        home,
        Stdio::null(),
    );
    let raw = stdout(&out);
    assert!(!raw.contains("body_html"), "stdout={raw}");
    assert!(!raw.contains(raw_html), "stdout={raw}");
    assert!(!raw.contains("<b>HTML</b>"), "stdout={raw}");
    let rows = json_out(&out);
    let rows = rows.as_array().unwrap();
    assert!(!rows.is_empty(), "search should match HTML fixture: {raw}");
    assert!(rows.iter().all(|row| row.get("body_html").is_none()));
    assert!(rows.iter().all(|row| row.get("html_state").is_some()));
}

#[test]
fn export_help_documents_options_and_behavior() {
    let out = run(&["export", "--help"], None, Stdio::null());
    assert_eq!(out.status.code(), Some(0), "stderr={}", stderr(&out));
    assert!(stderr(&out).is_empty());
    let text = stdout(&out);
    for needle in [
        "Usage:",
        "export",
        "TARGET",
        "--output",
        "-o",
        "--id",
        "--folder",
        "-f",
        "Body.Type=4",
    ] {
        assert!(
            text.contains(needle),
            "export help missing {needle}: {text}"
        );
    }
}

#[test]
fn export_clap_usage_errors_exit_2_with_clean_stdout() {
    for args in [
        vec!["export"],
        vec!["export", "1", "--bogus"],
        vec!["export", "1", "-o"],
        vec!["export", "1", "-f"],
        vec!["export", "1", "--output"],
        vec!["export", "1", "--output", ""],
    ] {
        let out = run(&args, None, Stdio::null());
        assert_eq!(
            out.status.code(),
            Some(2),
            "args={args:?}: {}",
            stderr(&out)
        );
        assert!(out.stdout.is_empty(), "args={args:?}");
        let err = stderr(&out);
        assert!(
            err.contains("error:") && err.contains("--help"),
            "args={args:?}: {err}"
        );
    }
}

#[test]
fn export_invalid_input_errors_exit_1_without_stdout_or_keychain() {
    let (tmp, config) = setup_mail_fixture("export-invalid-input");
    let config_str = config.to_str().unwrap();
    for target in ["abc", "0", "  "] {
        let out = run(
            &["--config", config_str, "export", target],
            Some(tmp.path()),
            Stdio::null(),
        );
        assert_eq!(
            out.status.code(),
            Some(1),
            "target={target:?}: stderr={}",
            stderr(&out)
        );
        assert!(out.stdout.is_empty(), "target={target:?}");
        assert!(!stderr(&out).is_empty(), "target={target:?}");
    }
}

#[test]
fn export_missing_local_mailbox_exits_1_with_sync_hint() {
    let tmp = TempDir::new("export-missing-db");
    let config = tmp.path().join("config.toml");
    fs::write(
        &config,
        "[account]\nemail = \"nobody@example.com\"\nserver = \"mail.example.com\"\ndevice_id = \"eascli-12345678\"\ndevice_type = \"eascli\"\n",
    )
    .unwrap();
    set_private_config_permissions(&config);
    let out = run(
        &["--config", config.to_str().unwrap(), "export", "1"],
        Some(tmp.path()),
        Stdio::null(),
    );
    assert_eq!(out.status.code(), Some(1), "stderr={}", stderr(&out));
    assert!(out.stdout.is_empty());
    let err = stderr(&out);
    assert!(err.contains("sync"), "stderr must hint sync: {err}");
}

#[test]
fn export_migrates_old_v1_db_and_reports_out_of_range_with_sync_hint() {
    let (tmp, config) = setup_mail_fixture("export-v1-db");
    let out = run(
        &["--config", config.to_str().unwrap(), "export", "999"],
        Some(tmp.path()),
        Stdio::null(),
    );
    assert_eq!(out.status.code(), Some(1), "stderr={}", stderr(&out));
    assert!(out.stdout.is_empty());
    let err = stderr(&out);
    assert!(
        err.contains("out of range") && err.contains("sync"),
        "stderr={err}"
    );

    let conn = rusqlite::Connection::open(data_dir(tmp.path()).join("eas.db")).unwrap();
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 4);
    let columns: Vec<String> = conn
        .prepare("PRAGMA table_info(message)")
        .unwrap()
        .query_map([], |row| row.get::<_, String>(1))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert!(columns.iter().any(|c| c == "body_html"));
    assert!(columns.iter().any(|c| c == "html_state"));
    assert!(columns.iter().any(|c| c == "body_is_html"));
    for column in [
        "internet_message_id",
        "in_reply_to",
        "references_header",
        "reply_to_addr",
    ] {
        assert!(columns.iter().any(|c| c == column), "{columns:?}");
    }
}

#[test]
fn export_by_id_is_scoped_to_current_account_and_never_leaks_other_mail() {
    let (tmp, config) = setup_two_account_fixture("export-cross-account");
    for target in ["2", "1:bob"] {
        let out = run(
            &[
                "--config",
                config.to_str().unwrap(),
                "export",
                "--id",
                target,
            ],
            Some(tmp.path()),
            Stdio::null(),
        );
        assert_eq!(
            out.status.code(),
            Some(1),
            "target={target}: stderr={}",
            stderr(&out)
        );
        assert!(out.stdout.is_empty());
        let err = stderr(&out);
        assert!(
            err.contains("sync") || err.contains("not found"),
            "stderr={err}"
        );
        assert!(!err.contains("Bob secret mail"), "stderr={err}");
        assert!(!err.contains("bob secret body"), "stderr={err}");
        assert!(!err.contains("bob@example.com"), "stderr={err}");
    }
}

#[test]
fn export_rejects_invalid_explicit_output_before_network_or_keychain() {
    let (tmp, config) = setup_mail_fixture("export-bad-output");
    let config_str = config.to_str().unwrap();
    let dir_target = tmp.path().join("existing-dir");
    fs::create_dir_all(&dir_target).unwrap();
    let file_parent = tmp.path().join("blocker");
    fs::write(&file_parent, b"not a dir").unwrap();

    let cases: Vec<Vec<String>> = vec![
        vec![
            "--config".into(),
            config_str.into(),
            "export".into(),
            "1".into(),
            "-o".into(),
            dir_target.to_str().unwrap().into(),
        ],
        vec![
            "--config".into(),
            config_str.into(),
            "export".into(),
            "1".into(),
            "--output".into(),
            file_parent.join("out.eml").to_str().unwrap().into(),
        ],
    ];
    for args in cases {
        let borrowed: Vec<&str> = args.iter().map(String::as_str).collect();
        let out = run(&borrowed, Some(tmp.path()), Stdio::null());
        assert_eq!(
            out.status.code(),
            Some(1),
            "args={args:?}: stderr={}",
            stderr(&out)
        );
        assert!(out.stdout.is_empty(), "args={args:?}");
        let err = stderr(&out);
        assert!(!err.contains("body"), "args={args:?}: {err}");
        assert!(!err.contains("Newest"), "args={args:?}: {err}");
    }
}

#[cfg(windows)]
#[test]
fn windows_config_path_precedence_and_dual_file_warning_offline() {
    let tmp = TempDir::new("win-config-paths");
    let home = tmp.path();
    let canonical = home
        .join("AppData")
        .join("Roaming")
        .join("eas-cli")
        .join("config.toml");
    let legacy = home.join(".config").join("eas-cli").join("config.toml");
    fs::create_dir_all(canonical.parent().unwrap()).unwrap();
    fs::create_dir_all(legacy.parent().unwrap()).unwrap();
    let make = |email: &str| {
        format!(
            "[account]\nemail = \"{email}\"\nserver = \"mail.example.com\"\ndevice_id = \"eascli-12345678\"\ndevice_type = \"eascli\"\n"
        )
    };

    // 仅 legacy 存在时兼容读取。
    fs::write(&legacy, make("legacy@example.com")).unwrap();
    let out = run(&["--json", "whoami"], Some(home), Stdio::null());
    assert_eq!(out.status.code(), Some(0), "stderr={}", stderr(&out));
    assert!(stderr(&out).is_empty(), "stderr={}", stderr(&out));
    let value: serde_json::Value = serde_json::from_str(stdout(&out).trim()).unwrap();
    assert_eq!(value["email"], "legacy@example.com");

    // 两者都存在时优先 APPDATA canonical，并在 stderr 提示一次（JSON stdout 不被污染）。
    fs::write(&canonical, make("appdata@example.com")).unwrap();
    let out = run(&["--json", "whoami"], Some(home), Stdio::null());
    assert_eq!(out.status.code(), Some(0), "stderr={}", stderr(&out));
    let value: serde_json::Value = serde_json::from_str(stdout(&out).trim()).unwrap();
    assert_eq!(value["email"], "appdata@example.com");
    let warning = stderr(&out);
    assert!(warning.contains("using"), "warning={warning}");
    assert!(warning.contains("ignored"), "warning={warning}");

    // 仅 canonical 存在时使用它且不告警。
    fs::remove_file(&legacy).unwrap();
    let out = run(&["--json", "whoami"], Some(home), Stdio::null());
    assert_eq!(out.status.code(), Some(0), "stderr={}", stderr(&out));
    assert!(stderr(&out).is_empty(), "stderr={}", stderr(&out));

    // 两者都不存在时默认报 APPDATA canonical 路径，提示 login。
    fs::remove_file(&canonical).unwrap();
    let out = run(&["--json", "whoami"], Some(home), Stdio::null());
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty(), "stdout={}", stdout(&out));
    let err = stderr(&out);
    assert!(err.contains("eas-cli"), "err={err}");
    assert!(err.contains("config.toml"), "err={err}");

    // --config 覆盖一切。
    let explicit = home.join("explicit.toml");
    fs::write(&explicit, make("explicit@example.com")).unwrap();
    let out = run(
        &["--json", "--config", explicit.to_str().unwrap(), "whoami"],
        Some(home),
        Stdio::null(),
    );
    assert_eq!(out.status.code(), Some(0), "stderr={}", stderr(&out));
    let value: serde_json::Value = serde_json::from_str(stdout(&out).trim()).unwrap();
    assert_eq!(value["email"], "explicit@example.com");
    assert!(stderr(&out).is_empty(), "stderr={}", stderr(&out));
}

fn migrate_fixture_db(tmp: &TempDir, config: &Path) {
    let out = run(
        &["--json", "--config", config.to_str().unwrap(), "list"],
        Some(tmp.path()),
        Stdio::null(),
    );
    assert_ok(&out);
}

fn fixture_conn(tmp: &TempDir) -> rusqlite::Connection {
    rusqlite::Connection::open(data_dir(tmp.path()).join("eas.db")).unwrap()
}

fn cache_reply_headers(
    conn: &rusqlite::Connection,
    id: i64,
    message_id: &str,
    in_reply_to: Option<&str>,
    references: Option<&str>,
    reply_to: Option<&str>,
) {
    conn.execute(
        "UPDATE message SET internet_message_id = ?1, in_reply_to = ?2,
                references_header = ?3, reply_to_addr = ?4 WHERE id = ?5",
        rusqlite::params![message_id, in_reply_to, references, reply_to, id],
    )
    .unwrap();
}

fn seed_draft_row(conn: &rusqlite::Connection, id: i64, server_id: &str) {
    conn.execute(
        "INSERT OR IGNORE INTO folder (id, account_id, server_id, parent_id, name, type)
         VALUES (3, 1, '3', '0', '草稿箱', 3)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO message (
             id, folder_id, server_id, subject, from_addr, to_addrs, cc_addrs, received_at,
             read, importance, message_class, body_text, body_state, has_attachments, smime
         ) VALUES (?1, 3, ?2, 'Draft subject', 'Alice <alice@example.com>',
                   '[\"bob@example.com\"]', '[]', '2026-12-22T10:00:00Z',
                   1, 1, 'IPM.Note', 'draft body', 'full', 0, NULL)",
        rusqlite::params![id, server_id],
    )
    .unwrap();
}

fn assert_reply_json_fields(value: &serde_json::Value) {
    let object = value.as_object().expect("JSON object");
    for key in [
        "reply_to_id",
        "original_server_id",
        "original_message_id",
        "in_reply_to",
        "references",
        "threading_unavailable",
        "warnings",
    ] {
        assert!(object.contains_key(key), "missing {key}: {value}");
    }
}

fn assert_no_reply_json_fields(value: &serde_json::Value) {
    let object = value.as_object().expect("JSON object");
    for key in [
        "reply_to_id",
        "original_server_id",
        "original_message_id",
        "in_reply_to",
        "references",
        "threading_unavailable",
        "warnings",
    ] {
        assert!(!object.contains_key(key), "unexpected {key}: {value}");
    }
}

fn header_value<'a>(value: &'a serde_json::Value, name: &str) -> Option<&'a str> {
    value["headers"].as_array()?.iter().find_map(|header| {
        if header["name"].as_str()?.eq_ignore_ascii_case(name) {
            header["value"].as_str()
        } else {
            None
        }
    })
}

#[test]
fn reply_help_and_reply_cli_option_rules_exit_2() {
    let top = run(&["--help"], None, Stdio::null());
    assert_eq!(top.status.code(), Some(0), "stderr={}", stderr(&top));
    let top_help = stdout(&top);
    assert!(top_help.contains("reply"), "{top_help}");
    assert!(top_help.contains("draft"), "{top_help}");

    let reply_help = run(&["reply", "--help"], None, Stdio::null());
    assert_eq!(
        reply_help.status.code(),
        Some(0),
        "stderr={}",
        stderr(&reply_help)
    );
    let reply_text = stdout(&reply_help);
    for needle in [
        "Usage:",
        "--all",
        "--no-quote",
        "--dry-run",
        "--body-file",
        "--id",
    ] {
        assert!(
            reply_text.contains(needle),
            "reply help missing {needle}: {reply_text}"
        );
    }
    let draft_new_help = run(&["draft", "new", "--help"], None, Stdio::null());
    assert_eq!(
        draft_new_help.status.code(),
        Some(0),
        "stderr={}",
        stderr(&draft_new_help)
    );
    assert!(
        stdout(&draft_new_help).contains("--reply-to"),
        "{}",
        stdout(&draft_new_help)
    );

    for args in [
        vec!["send", "--subject", "s", "--body", "b", "--all"],
        vec!["send", "--subject", "s", "--body", "b", "--no-quote"],
        vec!["draft", "new", "--all"],
        vec!["draft", "new", "--no-quote"],
        vec!["draft", "new", "--body", "b", "--all"],
        vec!["send", "--body", "b"],
        vec!["send", "--subject", "s"],
        vec!["reply", "1", "--subject", "s"],
    ] {
        let out = run(&args, None, Stdio::null());
        assert_eq!(
            out.status.code(),
            Some(2),
            "args={args:?} stderr={}",
            stderr(&out)
        );
        assert!(
            out.stdout.is_empty(),
            "args={args:?} polluted stdout: {}",
            stdout(&out)
        );
        let err = stderr(&out);
        assert!(
            err.contains("error:") && err.contains("--help"),
            "args={args:?}: {err}"
        );
    }
}

#[test]
fn reply_and_reply_to_cli_validation_errors_exit_1_without_echo() {
    let (tmp, config) = setup_mail_fixture("reply-errors");
    let cfg = config.to_str().unwrap();
    let home = Some(tmp.path());

    let out = run(
        &["--config", cfg, "send", "--reply-to", "2", "--no-quote"],
        home,
        Stdio::null(),
    );
    assert_fails_with(
        &out,
        "--no-quote requires a non-empty --body or --body-file",
    );

    let out = run(
        &["--config", cfg, "reply", "1", "--no-quote"],
        home,
        Stdio::null(),
    );
    assert_fails_with(
        &out,
        "--no-quote requires a non-empty --body or --body-file",
    );

    for args in [
        vec!["--config", cfg, "reply", "999", "--dry-run"],
        vec!["--config", cfg, "reply", "0", "--id", "--dry-run"],
        vec!["--config", cfg, "reply", "not-a-seq", "--dry-run"],
        vec!["--config", cfg, "send", "--reply-to", "0", "--body", "x"],
        vec!["--config", cfg, "send", "--reply-to", "-1", "--body", "x"],
        vec!["--config", cfg, "send", "--reply-to", "abc", "--body", "x"],
        vec!["--config", cfg, "send", "--reply-to", "999", "--body", "x"],
        vec!["--config", cfg, "draft", "new", "--reply-to", "0"],
        vec![
            "--config",
            cfg,
            "draft",
            "new",
            "--reply-to",
            "-3",
            "--body",
            "x",
        ],
        vec![
            "--config",
            cfg,
            "draft",
            "new",
            "--reply-to",
            "abc",
            "--body",
            "x",
        ],
        vec![
            "--config",
            cfg,
            "draft",
            "new",
            "--reply-to",
            "999",
            "--body",
            "x",
        ],
        vec!["--config", cfg, "draft", "new", "--body", "x"],
    ] {
        let out = run(&args, home, Stdio::null());
        assert_eq!(
            out.status.code(),
            Some(1),
            "args={args:?} stderr={}",
            stderr(&out)
        );
        assert!(
            out.stdout.is_empty(),
            "args={args:?} stdout={}",
            stdout(&out)
        );
        let err = stderr(&out);
        assert!(!err.contains("old body"), "args={args:?}: {err}");
        assert!(!err.contains("new body"), "args={args:?}: {err}");
    }

    // draft 目标不能作为回复目标（reply / send --reply-to / draft new --reply-to）。
    migrate_fixture_db(&tmp, &config);
    {
        let conn = fixture_conn(&tmp);
        seed_draft_row(&conn, 7, "3:draft");
    }
    for args in [
        vec!["--config", cfg, "reply", "7", "--id", "--dry-run"],
        vec![
            "--config",
            cfg,
            "send",
            "--reply-to",
            "7",
            "--body",
            "x",
            "--dry-run",
        ],
        vec![
            "--config",
            cfg,
            "draft",
            "new",
            "--reply-to",
            "7",
            "--body",
            "x",
        ],
    ] {
        let out = run(&args, home, Stdio::null());
        let err = assert_fails_with(&out, "draft");
        assert!(
            err.contains("cannot be used as a reply target"),
            "args={args:?}: {err}"
        );
        assert!(!err.contains("draft body"), "args={args:?}: {err}");
    }

    // 显式非法地址：任一非法项 exit 1，错误信息不包含原始地址值。
    let secret = "secret-invalid@@example.com";
    for args in [
        vec![
            "--config",
            cfg,
            "send",
            "--to",
            secret,
            "--subject",
            "s",
            "--body",
            "b",
            "--dry-run",
        ],
        vec![
            "--config",
            cfg,
            "send",
            "--reply-to",
            "4",
            "--bcc",
            secret,
            "--dry-run",
        ],
        vec!["--config", cfg, "reply", "2", "--bcc", secret, "--dry-run"],
        vec![
            "--config", cfg, "draft", "new", "--to", secret, "--body", "b",
        ],
        vec![
            "--config",
            cfg,
            "draft",
            "new",
            "--reply-to",
            "4",
            "--cc",
            secret,
            "--body",
            "b",
        ],
        vec!["--config", cfg, "draft", "edit", "1", "--to", secret],
    ] {
        let out = run(&args, home, Stdio::null());
        let err = assert_fails_with(&out, "invalid address in");
        assert!(!err.contains(secret), "args={args:?}: {err}");
    }

    // 混合合法/非法项同样拒绝，不部分接受，且不回显。
    let mixed = format!("bob@example.com, {secret}");
    let out = run(
        &[
            "--config",
            cfg,
            "send",
            "--reply-to",
            "4",
            "--to",
            &mixed,
            "--dry-run",
        ],
        home,
        Stdio::null(),
    );
    let err = assert_fails_with(&out, "invalid address in --to");
    assert!(!err.contains(secret), "{err}");

    // allow_hyphen_values：以 - 开头的值进入值解析，不是 clap 用法错误。
    let out = run(
        &[
            "--config",
            cfg,
            "reply",
            "2",
            "--body",
            "-leading hyphen",
            "--dry-run",
        ],
        home,
        Stdio::null(),
    );
    let text = assert_ok(&out);
    assert!(text.contains("dry run: MIME built, not sent"), "{text}");

    let out = run(
        &[
            "--config",
            cfg,
            "send",
            "--to",
            "-not-an-address",
            "--subject",
            "s",
            "--body",
            "b",
            "--dry-run",
        ],
        home,
        Stdio::null(),
    );
    let err = assert_fails_with(&out, "invalid address in --to");
    assert!(err.contains("--to"), "{err}");

    let missing_cfg = tmp.path().join("missing.toml");
    let out = run(
        &[
            "--config",
            missing_cfg.to_str().unwrap(),
            "draft",
            "new",
            "--reply-to",
            "4",
            "--subject",
            "-leading subject",
        ],
        home,
        Stdio::null(),
    );
    let err = assert_fails_with(&out, "config file not found");
    assert!(!err.contains("at least one field"), "{err}");

    // --reply-to 单独即满足 draft new 的至少一个字段约束；--no-quote 允许空正文。
    for args in [
        vec![
            "--config",
            missing_cfg.to_str().unwrap(),
            "draft",
            "new",
            "--reply-to",
            "4",
            "--no-quote",
        ],
        vec![
            "--config",
            missing_cfg.to_str().unwrap(),
            "draft",
            "new",
            "--reply-to",
            "4",
        ],
    ] {
        let out = run(&args, home, Stdio::null());
        let err = assert_fails_with(&out, "config file not found");
        assert!(!err.contains("at least one field"), "args={args:?}: {err}");
    }
}

#[test]
fn reply_send_reply_to_dry_run_json_human_and_plain_send_json_offline() {
    let (tmp, config) = setup_mail_fixture("reply-dry-run");
    let cfg = config.to_str().unwrap();
    let home = Some(tmp.path());
    migrate_fixture_db(&tmp, &config);
    {
        let conn = fixture_conn(&tmp);
        cache_reply_headers(
            &conn,
            4,
            "<orig-4@example.com>",
            Some("<parent-4@example.com>"),
            Some("<root-4@example.com>"),
            None,
        );
        // id5 缓存了 Message-ID 但本地 From 非法：dry-run 不发网络，仅告警。
        conn.execute(
            "UPDATE message SET from_addr = 'not-an-email' WHERE id = 5",
            [],
        )
        .unwrap();
        cache_reply_headers(
            &conn,
            5,
            "<orig-5@example.com>",
            Some("<parent-5@example.com>"),
            Some("<root-5@example.com>"),
            None,
        );
    }

    let secret_bcc = "secret-bcc@example.com";
    let reply_args = [
        "--json",
        "--config",
        cfg,
        "reply",
        "4",
        "--id",
        "--bcc",
        secret_bcc,
        "--dry-run",
    ];
    let out = run(&reply_args, home, Stdio::null());
    let raw = assert_ok(&out);
    assert!(!raw.contains(secret_bcc), "must not leak bcc: {raw}");
    let value = json_out(&out);
    assert_reply_json_fields(&value);
    assert_eq!(value["reply_to_id"], 4);
    assert_eq!(value["original_server_id"], "1:tieB");
    assert_eq!(value["original_message_id"], "<orig-4@example.com>");
    assert_eq!(value["in_reply_to"], "<orig-4@example.com>");
    assert_eq!(
        value["references"],
        serde_json::json!(["<root-4@example.com>", "<orig-4@example.com>"])
    );
    assert_eq!(value["threading_unavailable"], false);
    assert_eq!(value["warnings"], serde_json::json!([]));
    assert_eq!(value["subject"], "Re: Tie B");
    assert_eq!(value["to"], serde_json::json!(["bob@example.com"]));
    assert_eq!(value["bcc_count"], 1);
    assert!(value.get("warning").is_none());
    let in_reply_to = header_value(&value, "In-Reply-To").expect("In-Reply-To header");
    assert_eq!(in_reply_to, "<orig-4@example.com>");
    let references = header_value(&value, "References").expect("References header");
    assert!(references.contains("<root-4@example.com>"), "{references}");
    assert!(references.contains("<orig-4@example.com>"), "{references}");
    assert!(!value.to_string().contains(secret_bcc));

    // 人类输出包含线程头与 Bcc 脱敏，不包含 threading unavailable/warning 行。
    let human_out = run(
        &[
            "--config",
            cfg,
            "reply",
            "4",
            "--id",
            "--bcc",
            secret_bcc,
            "--dry-run",
        ],
        home,
        Stdio::null(),
    );
    let human = assert_ok(&human_out);
    assert!(!human.contains(secret_bcc), "{human}");
    assert!(human.contains("dry run: MIME built, not sent"), "{human}");
    assert!(
        human.contains("In-Reply-To: <orig-4@example.com>"),
        "{human}"
    );
    assert!(human.contains("References: "), "{human}");
    assert!(human.contains("(1 recipients)"), "{human}");
    assert!(!human.contains("threading unavailable"), "{human}");
    assert!(!human.contains("warning:"), "{human}");

    // send --reply-to 使用同一套回复上下文与 7 字段 JSON。
    let out = run(
        &[
            "--json",
            "--config",
            cfg,
            "send",
            "--reply-to",
            "4",
            "--dry-run",
        ],
        home,
        Stdio::null(),
    );
    let value = json_out(&out);
    assert_eq!(out.status.code(), Some(0), "stderr={}", stderr(&out));
    assert_reply_json_fields(&value);
    assert_eq!(value["reply_to_id"], 4);
    assert_eq!(value["original_server_id"], "1:tieB");
    assert_eq!(value["original_message_id"], "<orig-4@example.com>");
    assert_eq!(value["in_reply_to"], "<orig-4@example.com>");
    assert_eq!(
        value["references"],
        serde_json::json!(["<root-4@example.com>", "<orig-4@example.com>"])
    );
    assert_eq!(value["threading_unavailable"], false);
    assert_eq!(value["warnings"], serde_json::json!([]));
    assert_eq!(value["subject"], "Re: Tie B");
    assert_eq!(
        header_value(&value, "In-Reply-To"),
        Some("<orig-4@example.com>")
    );
    assert!(header_value(&value, "References")
        .unwrap()
        .contains("<orig-4@example.com>"));

    // 无 --reply-to 的普通 send JSON 不变：没有 7 字段，也没有 warning。
    let out = run(
        &[
            "--json",
            "--config",
            cfg,
            "send",
            "--to",
            "bob@example.com",
            "--subject",
            "Plain",
            "--body",
            "hello",
            "--dry-run",
        ],
        home,
        Stdio::null(),
    );
    let value = json_out(&out);
    assert_eq!(out.status.code(), Some(0), "stderr={}", stderr(&out));
    assert_no_reply_json_fields(&value);
    assert!(value.get("warning").is_none());
    assert_eq!(value["subject"], "Plain");
    assert_eq!(value["to"], serde_json::json!(["bob@example.com"]));

    // 缓存缺失的 dry-run：threading_unavailable=true + warning；不联网。
    let out = run(
        &["--json", "--config", cfg, "reply", "2", "--id", "--dry-run"],
        home,
        Stdio::null(),
    );
    let value = json_out(&out);
    assert_eq!(out.status.code(), Some(0), "stderr={}", stderr(&out));
    assert_reply_json_fields(&value);
    assert_eq!(value["reply_to_id"], 2);
    assert_eq!(value["original_server_id"], "1:new");
    assert!(value["original_message_id"].is_null());
    assert!(value["in_reply_to"].is_null());
    assert_eq!(value["references"], serde_json::json!([]));
    assert_eq!(value["threading_unavailable"], true);
    let warnings = value["warnings"].as_array().unwrap();
    assert_eq!(warnings.len(), 1, "{value}");
    assert!(
        warnings[0]
            .as_str()
            .unwrap()
            .contains("threading headers for message 2 are not cached"),
        "{value}"
    );
    let human_out = run(
        &["--config", cfg, "reply", "2", "--id", "--dry-run"],
        home,
        Stdio::null(),
    );
    let human = assert_ok(&human_out);
    assert!(human.contains("threading unavailable: true"), "{human}");
    assert_eq!(
        human
            .matches("warning: threading headers for message 2 are not cached")
            .count(),
        1,
        "{human}"
    );
    assert!(!human.contains("In-Reply-To:"), "{human}");
    assert!(!human.contains("References:"), "{human}");

    // 缓存命中但本地 From 非法：warning，in_reply_to 仍来自缓存。
    let out = run(
        &["--json", "--config", cfg, "reply", "5", "--id", "--dry-run"],
        home,
        Stdio::null(),
    );
    let value = json_out(&out);
    assert_eq!(out.status.code(), Some(0), "stderr={}", stderr(&out));
    assert_eq!(value["in_reply_to"], "<orig-5@example.com>");
    assert_eq!(value["threading_unavailable"], false);
    let warnings = value["warnings"].as_array().unwrap();
    assert_eq!(warnings.len(), 1, "{value}");
    assert!(
        warnings[0]
            .as_str()
            .unwrap()
            .contains("local From address for message 5 is invalid"),
        "{value}"
    );

    // list/search/show JSON 仍不含线程缓存列与 7 字段。
    let out = run(
        &["--json", "--config", cfg, "show", "4", "--id"],
        home,
        Stdio::null(),
    );
    assert_eq!(out.status.code(), Some(0), "stderr={}", stderr(&out));
    let show = json_out(&out);
    assert_no_reply_json_fields(&show);
    for key in [
        "internet_message_id",
        "in_reply_to",
        "references_header",
        "reply_to_addr",
    ] {
        assert!(show.get(key).is_none(), "show leaked {key}: {show}");
    }
    let out = run(&["--json", "--config", cfg, "list"], home, Stdio::null());
    let rows = json_out(&out);
    for row in rows.as_array().unwrap() {
        assert_no_reply_json_fields(row);
        for key in [
            "internet_message_id",
            "in_reply_to",
            "references_header",
            "reply_to_addr",
        ] {
            assert!(row.get(key).is_none(), "list leaked {key}: {row}");
        }
    }
    let out = run(
        &["--json", "--config", cfg, "search", "Tie"],
        home,
        Stdio::null(),
    );
    let rows = json_out(&out);
    for row in rows.as_array().unwrap() {
        assert_no_reply_json_fields(row);
        for key in [
            "internet_message_id",
            "in_reply_to",
            "references_header",
            "reply_to_addr",
        ] {
            assert!(row.get(key).is_none(), "search leaked {key}: {row}");
        }
    }

    // reply-origin 草稿的 draft send --dry-run：从本地草稿行读取线程头，7 字段为 null 语义。
    {
        let conn = fixture_conn(&tmp);
        seed_draft_row(&conn, 8, "3:reply-draft");
        seed_draft_row(&conn, 9, "3:plain-draft");
        cache_reply_headers(
            &conn,
            8,
            "<draft-self@example.com>",
            Some("<orig-draft@example.com>"),
            Some("<orig-draft@example.com>"),
            None,
        );
    }
    let out = run(
        &[
            "--json",
            "--config",
            cfg,
            "draft",
            "send",
            "8",
            "--id",
            "--dry-run",
        ],
        home,
        Stdio::null(),
    );
    let value = json_out(&out);
    assert_eq!(out.status.code(), Some(0), "stderr={}", stderr(&out));
    assert_reply_json_fields(&value);
    assert!(value["reply_to_id"].is_null());
    assert!(value["original_server_id"].is_null());
    assert!(value["original_message_id"].is_null());
    assert_eq!(value["in_reply_to"], "<orig-draft@example.com>");
    assert_eq!(
        value["references"],
        serde_json::json!(["<orig-draft@example.com>"])
    );
    assert_eq!(value["threading_unavailable"], false);
    assert_eq!(value["warnings"], serde_json::json!([]));
    assert!(value.get("warning").is_none());
    let human_out = run(
        &["--config", cfg, "draft", "send", "8", "--id", "--dry-run"],
        home,
        Stdio::null(),
    );
    let human = assert_ok(&human_out);
    assert!(
        human.contains("dry run: draft send plan, not sent"),
        "{human}"
    );
    assert!(!human.contains("threading unavailable"), "{human}");

    let out = run(
        &[
            "--json",
            "--config",
            cfg,
            "draft",
            "send",
            "9",
            "--id",
            "--dry-run",
        ],
        home,
        Stdio::null(),
    );
    let value = json_out(&out);
    assert_eq!(out.status.code(), Some(0), "stderr={}", stderr(&out));
    assert_no_reply_json_fields(&value);
    assert!(value.get("warning").is_none());
}

#[test]
fn no_quote_skips_quote_body_fetch_and_body_option_semantics() {
    let (tmp, config) = setup_mail_fixture("reply-no-quote");
    let cfg = config.to_str().unwrap();
    let home = Some(tmp.path());
    migrate_fixture_db(&tmp, &config);
    {
        let conn = fixture_conn(&tmp);
        cache_reply_headers(
            &conn,
            4,
            "<orig-4@example.com>",
            Some("<parent-4@example.com>"),
            Some("<root-4@example.com>"),
            None,
        );
        conn.execute(
            "UPDATE message SET body_text = NULL, body_state = 'missing' WHERE id = 4",
            [],
        )
        .unwrap();
    }

    for args in [
        vec![
            "--json",
            "--config",
            cfg,
            "reply",
            "4",
            "--id",
            "--no-quote",
            "--body",
            "hello",
            "--dry-run",
        ],
        vec![
            "--json",
            "--config",
            cfg,
            "send",
            "--reply-to",
            "4",
            "--no-quote",
            "--body",
            "hello",
            "--dry-run",
        ],
    ] {
        let out = run(&args, home, Stdio::null());
        let value = json_out(&out);
        assert_eq!(
            out.status.code(),
            Some(0),
            "args={args:?} stderr={}",
            stderr(&out)
        );
        assert_reply_json_fields(&value);
        assert_eq!(value["threading_unavailable"], false);
        assert_eq!(
            value["warnings"],
            serde_json::json!([]),
            "no-quote must not fetch/warn about quote body: args={args:?} value={value}"
        );
        assert_eq!(value["in_reply_to"], "<orig-4@example.com>");
    }

    // --no-quote 下显式空字符串通过 Option 出现校验，但最终正文为空仍由 send/reply 拒绝。
    for args in [
        vec![
            "--config",
            cfg,
            "reply",
            "4",
            "--id",
            "--no-quote",
            "--body",
            "",
            "--dry-run",
        ],
        vec![
            "--config",
            cfg,
            "send",
            "--reply-to",
            "4",
            "--no-quote",
            "--body",
            "",
            "--dry-run",
        ],
    ] {
        let out = run(&args, home, Stdio::null());
        let err = assert_fails_with(&out, "message body is empty");
        assert!(!err.contains("--no-quote requires"), "args={args:?}: {err}");
    }

    // 空白正文也是显式提供的正文（非空字符串），dry-run 允许。
    for args in [
        vec![
            "--json",
            "--config",
            cfg,
            "reply",
            "4",
            "--id",
            "--no-quote",
            "--body",
            "   ",
            "--dry-run",
        ],
        vec![
            "--json",
            "--config",
            cfg,
            "send",
            "--reply-to",
            "4",
            "--no-quote",
            "--body",
            "   ",
            "--dry-run",
        ],
    ] {
        let out = run(&args, home, Stdio::null());
        assert_eq!(
            out.status.code(),
            Some(0),
            "args={args:?} stderr={}",
            stderr(&out)
        );
        let value = json_out(&out);
        assert_eq!(value["warnings"], serde_json::json!([]));
    }
}

#[test]
fn send_reply_to_and_draft_new_distinguish_empty_to_cc_and_bcc_recipients() {
    let (tmp, config) = setup_mail_fixture("reply-empty-bcc");
    let cfg = config.to_str().unwrap();
    let home = Some(tmp.path());
    migrate_fixture_db(&tmp, &config);
    {
        let conn = fixture_conn(&tmp);
        // 消息 1：原邮件 From 为当前账号自身且 To/Cc 为空 → 自动推导为空。
        conn.execute(
            "UPDATE message SET from_addr = 'Alice <alice@example.com>',
                    to_addrs = '[]', cc_addrs = '[]' WHERE id = 1",
            [],
        )
        .unwrap();
        cache_reply_headers(&conn, 1, "<orig-1@example.com>", None, None, None);
        cache_reply_headers(&conn, 4, "<orig-4@example.com>", None, None, None);
    }

    // reply：自动推导为空 + 合法 --bcc → 允许 dry-run 计划。
    let out = run(
        &[
            "--json",
            "--config",
            cfg,
            "reply",
            "1",
            "--id",
            "--bcc",
            "bcc@example.com",
            "--body",
            "x",
            "--dry-run",
        ],
        home,
        Stdio::null(),
    );
    assert_eq!(out.status.code(), Some(0), "stderr={}", stderr(&out));
    let value = json_out(&out);
    assert_eq!(value["sent"], false);
    assert_eq!(value["to"], serde_json::json!([]));
    assert_eq!(value["cc"], serde_json::json!([]));
    assert_eq!(value["bcc_count"], 1);

    // send --reply-to：自动推导为空 + 合法 --bcc → 允许 dry-run 计划。
    let out = run(
        &[
            "--json",
            "--config",
            cfg,
            "send",
            "--reply-to",
            "1",
            "--no-quote",
            "--body",
            "x",
            "--bcc",
            "bcc@example.com",
            "--dry-run",
        ],
        home,
        Stdio::null(),
    );
    assert_eq!(out.status.code(), Some(0), "stderr={}", stderr(&out));
    let value = json_out(&out);
    assert_eq!(value["to"], serde_json::json!([]));
    assert_eq!(value["cc"], serde_json::json!([]));
    assert_eq!(value["bcc_count"], 1);

    // 自动推导为空且无 bcc：仍拒绝（exit 1）。
    let out = run(
        &[
            "--config",
            cfg,
            "send",
            "--reply-to",
            "1",
            "--no-quote",
            "--body",
            "x",
            "--dry-run",
        ],
        home,
        Stdio::null(),
    );
    let err = assert_fails_with(&out, "no recipients could be derived");
    assert!(err.contains("--to/--cc/--bcc"), "{err}");

    // 显式 --to "" 清空自动推导结果：有 bcc 允许。
    let out = run(
        &[
            "--json",
            "--config",
            cfg,
            "send",
            "--reply-to",
            "4",
            "--to",
            "",
            "--no-quote",
            "--body",
            "x",
            "--bcc",
            "bcc@example.com",
            "--dry-run",
        ],
        home,
        Stdio::null(),
    );
    assert_eq!(out.status.code(), Some(0), "stderr={}", stderr(&out));
    let value = json_out(&out);
    assert_eq!(value["to"], serde_json::json!([]));
    assert_eq!(value["cc"], serde_json::json!([]));
    assert_eq!(value["bcc_count"], 1);

    // 显式 --to "" --cc "" 且无 bcc：仍拒绝（exit 1）。
    let out = run(
        &[
            "--config",
            cfg,
            "send",
            "--reply-to",
            "4",
            "--to",
            "",
            "--cc",
            "",
            "--no-quote",
            "--body",
            "x",
            "--dry-run",
        ],
        home,
        Stdio::null(),
    );
    let err = assert_fails_with(
        &out,
        "message has no recipients (To/Cc/Bcc); pass --to/--cc/--bcc",
    );
    assert!(!err.contains("at least one field"), "{err}");

    // draft new --reply-to --to "" --cc ""：接受显式清空（允许空收件人草稿）；
    // 夹具无草稿箱，因此在收件人推导之后才报 drafts folder 缺失。
    let out = run(
        &[
            "--config",
            cfg,
            "draft",
            "new",
            "--reply-to",
            "4",
            "--to",
            "",
            "--cc",
            "",
            "--no-quote",
            "--body",
            "x",
        ],
        home,
        Stdio::null(),
    );
    assert_eq!(out.status.code(), Some(1), "stderr={}", stderr(&out));
    let err = stderr(&out);
    assert!(
        err.contains("drafts folder (type=3) not found locally"),
        "{err}"
    );
    assert!(!err.contains("no recipients"), "{err}");
    assert!(!err.contains("at least one field"), "{err}");
}

#[test]
fn read_p15_human_agent_and_open_print_path_offline() {
    let (tmp, config) = setup_html_mail_fixture("read-p15");
    let cfg = config.to_str().unwrap();
    let home = Some(tmp.path());

    // 默认 human：完整缓存 HTML 不需要凭据/Fetch，管道输出无 ANSI，正文来自 HTML AST。
    let human = run(&["--config", cfg, "read", "1", "--id"], home, Stdio::null());
    let text = assert_ok(&human);
    assert!(text.contains("Subject: HTML Only"), "{text}");
    assert!(text.contains("Hello HTML & more"), "{text}");
    assert!(!text.contains("<b>"), "{text}");
    assert!(!text.contains('\x1b'), "{text}");
    assert!(text.lines().next().unwrap().starts_with("Subject: "));

    // --agent：独立脚本模式输出 schema v1 JSON；不输出旧 body_json 字段。
    let agent = run(
        &["--config", cfg, "read", "1", "--id", "--agent"],
        home,
        Stdio::null(),
    );
    let agent_out = assert_ok(&agent);
    assert!(!agent_out.contains('\x1b'));
    let value: serde_json::Value = serde_json::from_str(agent_out.trim()).unwrap();
    assert_eq!(value["schema_version"], 1);
    assert_eq!(value["body"]["format"], "eas-blocks-v1");
    assert_eq!(value["id"], 1);
    assert_eq!(value["folder"], "收件箱");
    assert_eq!(value["subject"], "HTML Only");
    assert_eq!(value["from"]["address"], "alice@example.com");
    assert_eq!(value["truncated"], false);
    assert!(value.get("body_html").is_none());
    assert!(value["body"]["blocks"]
        .as_array()
        .unwrap()
        .iter()
        .any(|block| block["type"] == "paragraph" && block["text"] == "Hello HTML & more"));

    // --open --print-path：不启动浏览器，stdout 仅一行绝对路径，文件与 CSP/iframe 存在。
    let open = run(
        &[
            "--config",
            cfg,
            "read",
            "1",
            "--id",
            "--open",
            "--print-path",
        ],
        home,
        Stdio::null(),
    );
    let path_out = assert_ok(&open);
    let lines: Vec<&str> = path_out.lines().collect();
    assert_eq!(lines.len(), 1, "stdout={path_out:?}");
    let index_path = PathBuf::from(lines[0]);
    assert!(index_path.is_absolute(), "{path_out}");
    assert!(index_path.ends_with("index.html"));
    assert!(index_path.starts_with(data_dir(tmp.path()).join("preview")));
    assert!(index_path.is_file());
    let index = fs::read_to_string(&index_path).unwrap();
    let body_path = index_path.with_file_name("body.html");
    let body = fs::read_to_string(&body_path).unwrap();
    assert!(index.contains("default-src 'none'"));
    assert!(index.contains("frame-src file:"));
    assert!(index.contains(
        "<iframe id=\"mail-body\" sandbox=\"\" src=\"body.html\" title=\"邮件正文\"></iframe>"
    ));
    assert!(body.contains("default-src 'none'"));
    assert!(body.contains("frame-src 'none'"));
    assert!(body.contains("Hello <b>HTML</b> &amp; more"));
    let marker = index_path.with_file_name(".eas-cli-preview.json");
    let marker_value: serde_json::Value =
        serde_json::from_slice(&fs::read(&marker).unwrap()).unwrap();
    assert_eq!(marker_value["tool"], "eas-cli-preview");
    assert_eq!(marker_value["message_id"], 1);

    // 纯文本且无缓存 HTML：离线凭据失败但有本地正文时降级 exit 0，warning 进入内容输出，stderr 为空。
    let plain = run(
        &["--config", cfg, "read", "2", "--id", "--agent"],
        home,
        Stdio::null(),
    );
    let plain_out = assert_ok(&plain);
    let plain_value: serde_json::Value = serde_json::from_str(plain_out.trim()).unwrap();
    assert_eq!(plain_value["subject"], "Plain");
    assert!(plain_value["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|warning| warning.as_str().unwrap().contains("credentials")));

    // --open --print-path：预览 warnings 写到 stderr，stdout 仍只有一行路径。
    let open_plain = run(
        &[
            "--config",
            cfg,
            "read",
            "2",
            "--id",
            "--open",
            "--print-path",
        ],
        home,
        Stdio::null(),
    );
    assert_eq!(
        open_plain.status.code(),
        Some(0),
        "stderr={}",
        stderr(&open_plain)
    );
    let plain_path_out = stdout(&open_plain);
    let plain_lines: Vec<&str> = plain_path_out.lines().collect();
    assert_eq!(plain_lines.len(), 1, "stdout={plain_path_out:?}");
    let plain_index = PathBuf::from(plain_lines[0]);
    assert!(plain_index.is_file());
    let plain_err = stderr(&open_plain);
    assert!(
        plain_err.contains("eas-cli: warning:"),
        "stderr={plain_err}"
    );
    assert!(plain_err.contains("credentials"), "stderr={plain_err}");
    let plain_index_html = fs::read_to_string(&plain_index).unwrap();
    assert!(plain_index_html.contains("credentials"));
}

#[test]
fn read_p15_mode_combination_errors_exit_2_without_stdout() {
    let (tmp, config) = setup_html_mail_fixture("read-p15-modes");
    let cfg = config.to_str().unwrap();
    let home = Some(tmp.path());
    for args in [
        vec!["--config", cfg, "read", "1", "--agent", "--json"],
        vec!["--config", cfg, "read", "1", "--agent", "--html"],
        vec!["--config", cfg, "read", "1", "--agent", "--open"],
        vec!["--config", cfg, "read", "1", "--open", "--json"],
        vec!["--config", cfg, "read", "1", "--open", "--html"],
        vec!["--config", cfg, "read", "1", "--allow-remote"],
        vec!["--config", cfg, "read", "1", "--print-path"],
        vec!["--config", cfg, "read", "1", "--html", "--agent"],
        // 子命令前的全局 --json 不能绕过与 --agent/--open 的互斥。
        vec!["--json", "--config", cfg, "read", "1", "--agent"],
        vec!["--json", "--config", cfg, "read", "1", "--open"],
        vec!["--config", cfg, "--json", "read", "1", "--agent"],
        vec![
            "--config",
            cfg,
            "--json",
            "read",
            "1",
            "--open",
            "--print-path",
        ],
    ] {
        let out = run(&args, home, Stdio::null());
        assert_eq!(out.status.code(), Some(2), "args={args:?}");
        assert!(
            out.stdout.is_empty(),
            "args={args:?} stdout={}",
            stdout(&out)
        );
        assert!(!stderr(&out).is_empty(), "args={args:?}");
    }
}

#[test]
fn read_p15_global_json_with_html_remains_valid_legacy_json() {
    let (tmp, config) = setup_html_mail_fixture("read-p15-global-json-html");
    let cfg = config.to_str().unwrap();
    let out = run(
        &["--json", "--config", cfg, "read", "1", "--html"],
        Some(tmp.path()),
        Stdio::null(),
    );
    let text = assert_ok(&out);
    let value: serde_json::Value = serde_json::from_str(text.trim()).unwrap();
    assert_eq!(value["subject"], "HTML Only");
    assert!(value.get("body_html").is_some());
}

#[test]
fn send_eml_and_draft_import_validate_from_recipients_conflicts_and_dry_run() {
    let tmp = TempDir::new("eml-import");
    let config = tmp.path().join("config.toml");
    fs::write(
        &config,
        "[account]\nemail = \"alice@example.com\"\nserver = \"mail.example.com\"\ndevice_id = \"eascli-12345678\"\ndevice_type = \"eascli\"\n",
    )
    .unwrap();
    set_private_config_permissions(&config);
    let cfg = config.to_str().unwrap();
    let home = Some(tmp.path());

    let match_bytes = include_bytes!("fixtures/eml_import_match.eml.txt");
    let mismatch_bytes = include_bytes!("fixtures/eml_import_mismatch.eml.txt");
    let match_path = tmp.path().join("match.eml");
    let mismatch_path = tmp.path().join("mismatch.eml");
    fs::write(&match_path, match_bytes).unwrap();
    fs::write(&mismatch_path, mismatch_bytes).unwrap();
    let match_arg = match_path.to_str().unwrap();
    let mismatch_arg = mismatch_path.to_str().unwrap();
    let secret_bcc = "hidden-bcc@example.com";
    let secret_body = "synthetic body from fixture";

    // --eml dry-run JSON：From/收件人/警告，无 Bcc 地址与正文。
    let out = run(
        &[
            "--json",
            "--config",
            cfg,
            "send",
            "--eml",
            match_arg,
            "--dry-run",
        ],
        home,
        Stdio::null(),
    );
    let raw = assert_ok(&out);
    assert!(!raw.contains(secret_bcc), "{raw}");
    assert!(!raw.contains(secret_body), "{raw}");
    let value = json_out(&out);
    assert_eq!(value["sent"], false);
    assert_eq!(value["dry_run"], true);
    assert_eq!(value["to"], serde_json::json!(["bob@example.com"]));
    assert_eq!(value["bcc_count"], 1);
    assert_eq!(value["subject"], "synthetic eml import");
    assert_eq!(value["mime_bytes"], match_bytes.len());
    assert_eq!(value["from_corrected"], false);
    assert_eq!(value["from_original"], "alice@example.com");
    assert_eq!(value["from_final"], "alice@example.com");
    assert!(value["warning"]
        .as_str()
        .unwrap()
        .contains("Message-ID is always rewritten"));
    assert_eq!(
        header_value(&value, "Bcc"),
        Some("(1 recipients)"),
        "{value}"
    );

    let out = run(
        &["--config", cfg, "send", "--eml", match_arg, "--dry-run"],
        home,
        Stdio::null(),
    );
    let human = assert_ok(&out);
    assert!(!human.contains(secret_bcc), "{human}");
    assert!(!human.contains(secret_body), "{human}");
    assert!(human.contains("from_corrected: false"), "{human}");

    // From 不匹配：默认拒绝（exit 1，无 stdout，错误提示账号/检测值/--fix-from）。
    let out = run(
        &["--config", cfg, "send", "--eml", mismatch_arg, "--dry-run"],
        home,
        Stdio::null(),
    );
    assert_eq!(out.status.code(), Some(1), "stderr={}", stderr(&out));
    assert!(out.stdout.is_empty(), "stdout={}", stdout(&out));
    let err = stderr(&out);
    assert!(err.contains("alice@example.com"), "{err}");
    assert!(err.contains("bob@example.com"), "{err}");
    assert!(err.contains("--fix-from"), "{err}");
    assert!(!err.contains(secret_bcc), "{err}");
    assert!(!err.contains(secret_body), "{err}");

    // --fix-from 后仅重写 From，dry-run 输出修正字段。
    let out = run(
        &[
            "--json",
            "--config",
            cfg,
            "send",
            "--eml",
            mismatch_arg,
            "--fix-from",
            "--dry-run",
        ],
        home,
        Stdio::null(),
    );
    let raw = assert_ok(&out);
    assert!(!raw.contains(secret_bcc), "{raw}");
    assert!(!raw.contains(secret_body), "{raw}");
    let value = json_out(&out);
    assert_eq!(value["from_corrected"], true);
    assert_eq!(value["from_original"], "bob@example.com");
    assert_eq!(value["from_final"], "alice@example.com");
    let headers = value["headers"].as_array().expect("headers");
    assert!(headers
        .iter()
        .any(|header| header["name"] == "From" && header["value"] == "alice@example.com"));
    assert!(headers
        .iter()
        .all(|header| !(header["name"] == "From" && header["value"] == "bob@example.com")));

    // clap 冲突与 --fix-from 约束 → exit 2 且无 stdout。
    for extra in [
        vec!["--subject", "s"],
        vec!["--to", "bob@example.com"],
        vec!["--bcc", secret_bcc],
        vec!["--body", "x"],
        vec!["--sign"],
    ] {
        let mut args = vec!["--config", cfg, "send", "--eml", match_arg];
        args.extend(extra.iter().copied());
        let out = run(&args, home, Stdio::null());
        assert_eq!(out.status.code(), Some(2), "args={args:?}");
        assert!(out.stdout.is_empty(), "args={args:?}");
    }
    let out = run(
        &[
            "--config",
            cfg,
            "send",
            "--fix-from",
            "--to",
            "bob@example.com",
            "--subject",
            "s",
            "--body",
            "x",
        ],
        home,
        Stdio::null(),
    );
    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty());

    // 收件人非法/空：exit 1，不泄露地址或正文。
    let invalid_to = tmp.path().join("invalid_to.eml");
    fs::write(
        &invalid_to,
        b"From: alice@example.com\r\nTo: good@example.com, bad item\r\nBcc: hidden-bcc@example.com\r\n\r\nsynthetic body from fixture\r\n",
    )
    .unwrap();
    let out = run(
        &[
            "--config",
            cfg,
            "send",
            "--eml",
            invalid_to.to_str().unwrap(),
            "--dry-run",
        ],
        home,
        Stdio::null(),
    );
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    let err = stderr(&out);
    assert!(err.contains("invalid address item"), "{err}");
    assert!(!err.contains("bad item"), "{err}");
    assert!(!err.contains(secret_bcc), "{err}");
    assert!(!err.contains(secret_body), "{err}");

    let no_recipients = tmp.path().join("no_recipients.eml");
    fs::write(
        &no_recipients,
        b"From: alice@example.com\r\nSubject: none\r\n\r\nsynthetic body from fixture\r\n",
    )
    .unwrap();
    let out = run(
        &[
            "--config",
            cfg,
            "send",
            "--eml",
            no_recipients.to_str().unwrap(),
            "--dry-run",
        ],
        home,
        Stdio::null(),
    );
    assert_eq!(out.status.code(), Some(1));
    let err = stderr(&out);
    assert!(err.contains("no valid top-level recipients"), "{err}");

    let bare_lf = tmp.path().join("bare_lf.eml");
    fs::write(
        &bare_lf,
        b"From: alice@example.com\nTo: bob@example.com\n\nbody\n",
    )
    .unwrap();
    let out = run(
        &[
            "--config",
            cfg,
            "send",
            "--eml",
            bare_lf.to_str().unwrap(),
            "--dry-run",
        ],
        home,
        Stdio::null(),
    );
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("CRLF"), "{}", stderr(&out));

    // draft import：From 拒绝在本地存储/凭据/网络之前；不支持 "-"。
    let out = run(
        &["--config", cfg, "draft", "import", mismatch_arg],
        home,
        Stdio::null(),
    );
    assert_eq!(out.status.code(), Some(1), "stderr={}", stderr(&out));
    assert!(out.stdout.is_empty(), "stdout={}", stdout(&out));
    let err = stderr(&out);
    assert!(err.contains("alice@example.com"), "{err}");
    assert!(err.contains("bob@example.com"), "{err}");
    assert!(err.contains("--fix-from"), "{err}");
    assert!(!err.contains(secret_bcc), "{err}");
    assert!(!err.contains(secret_body), "{err}");

    let out = run(
        &["--config", cfg, "draft", "import", "-"],
        home,
        Stdio::null(),
    );
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    assert!(stderr(&out).contains("standard input"), "{}", stderr(&out));

    let out = run(
        &["--config", cfg, "draft", "import", match_arg, "--fix-from"],
        home,
        Stdio::null(),
    );
    // From 已匹配时 --fix-from 不改字节；测试夹具无本地草稿箱，应在联网前报配置错误。
    assert_eq!(out.status.code(), Some(1), "stderr={}", stderr(&out));
    let err = stderr(&out);
    assert!(
        err.contains("drafts folder") || err.contains("no local mailbox"),
        "{err}"
    );
}
