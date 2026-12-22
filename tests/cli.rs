//! 发布前 CLI 端到端契约测试（离线）：真实二进制 + 临时配置目录。
//!
//! 覆盖 `--help` / `--version`、clap 用法错误退出码 2、配置/输入错误退出码 1、
//! `--json` 模式下错误不污染 stdout，以及有效配置下 `whoami`/`list` 的离线行为。

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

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
    }
    cmd.output().expect("run eas-cli")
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
        "folders",
        "sync",
        "list",
        "read",
        "search",
        "attachments",
        "download",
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

    for args in [
        vec!["login", "--help"],
        vec!["whoami", "--help"],
        vec!["folders", "--help"],
        vec!["sync", "--help"],
        vec!["list", "--help"],
        vec!["search", "--help"],
        vec!["read", "--help"],
        vec!["attachments", "--help"],
        vec!["download", "--help"],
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

    let version = run(&["--version"], None, Stdio::null());
    assert_eq!(version.status.code(), Some(0));
    assert!(stderr(&version).is_empty());
    assert!(
        stdout(&version).contains(env!("CARGO_PKG_VERSION")),
        "version={}",
        stdout(&version)
    );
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
    fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).unwrap();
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
    assert!(tmp
        .path()
        .join("Library/Application Support/eas-cli")
        .is_dir());
}
