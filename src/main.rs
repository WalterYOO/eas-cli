// DESIGN.md §3.2 规划的存储/时间/MIME 依赖在 P3+ 才会实际使用；Cargo 1.100 的
// `cargo::unused_dependencies` lint 默认会告警，这里用 `as _` 占位引用保留依赖，
// 避免恢复 `[lints.cargo]` 配置。P3+ 真正使用后即可删除这几行。
use anyhow as _;
use chrono as _;
use mail_builder as _;
use rusqlite as _;

mod cli;
mod config;
mod eas;
mod error;
mod keychain;
mod mime;
mod service;
mod smime;
mod store;
mod wbxml;

use std::io::{BufRead, ErrorKind, IsTerminal, Write};
use std::os::unix::io::AsRawFd;
use std::path::Path;
use std::process::{Command as ProcessCommand, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};

use clap::Parser;
use serde::Serialize;

use crate::cli::{Cli, Command};
use crate::config::AccountConfig;
use crate::eas::folder_sync;
use crate::eas::models::Folder;
use crate::eas::transport::{Transport, TransportConfig};
use crate::error::{Error, Result};

fn main() {
    let cli = Cli::parse();
    if let Err(err) = run(cli) {
        eprintln!("eas-cli: {err}");
        std::process::exit(err.exit_code());
    }
}

fn run(cli: Cli) -> Result<()> {
    let config_path = config::resolve_config_path(cli.config.as_deref())?;
    match cli.command {
        Command::Login {
            email,
            server,
            password_stdin,
        } => run_login(&config_path, &email, &server, password_stdin, cli.json),
        Command::Whoami => run_whoami(&config_path, cli.json),
        Command::Folders => run_folders(&config_path, cli.json),
    }
}

#[derive(Debug, Serialize)]
struct AccountOutput<'a> {
    email: &'a str,
    server: &'a str,
    device_id: &'a str,
    device_type: &'a str,
}

impl<'a> AccountOutput<'a> {
    fn from_account(account: &'a AccountConfig) -> Self {
        Self {
            email: &account.email,
            server: &account.server,
            device_id: &account.device_id,
            device_type: &account.device_type,
        }
    }
}

/// 可测试的登录流程（传输与 Keychain 写入均可注入）。
///
/// 顺序：读取已有配置 → 生成/保留 device_id → FolderSync 验证 → 写 Keychain → 原子保存 config。
/// 验证或 Keychain 写入失败时不修改 config；已有合法 device_id/device_type 会被保留
/// （包括已有配置属于其它账号的情况，语义由 `AppConfig::prepare_account` 决定）。
fn login_with(
    config_path: &Path,
    email: &str,
    server: &str,
    password: &str,
    transport_factory: &dyn Fn(&AccountConfig, &str) -> Transport,
    keychain_store: &dyn Fn(&str, &str) -> Result<()>,
) -> Result<AccountConfig> {
    if password.is_empty() {
        return Err(Error::Config("password must not be empty".to_string()));
    }
    let mut config = config::load_optional(config_path)?.unwrap_or_default();
    let account = config.prepare_account(email, server)?;

    // 用给定凭据做一次 FolderSync 验证；失败时报对应错误且不写入 config/Keychain。
    let transport = transport_factory(&account, password);
    let request = folder_sync::build_request("0")?;
    let response_bytes = transport.post("FolderSync", &request, true)?;
    let _response = folder_sync::parse_response(&response_bytes)?;

    // 验证通过后写 Keychain 再保存 config（保留已有/新生成的 device_id）。
    keychain_store(&account.email, password)?;
    config.account = Some(account.clone());
    config::save(&config, config_path)?;
    Ok(account)
}

fn run_login(
    config_path: &Path,
    email: &str,
    server: &str,
    password_stdin: bool,
    json: bool,
) -> Result<()> {
    let password = if password_stdin {
        read_password_stdin()?
    } else {
        read_password_interactive()?
    };
    let account = login_with(
        config_path,
        email,
        server,
        &password,
        &|account, pw| Transport::new(TransportConfig::from_account(account, pw)),
        &|email, pw| keychain::store_password(email, pw),
    )?;

    if json {
        println!("{}", to_json(&AccountOutput::from_account(&account))?);
    } else {
        println!(
            "Logged in as {} on {} (device_id: {}, device_type: {})",
            account.email, account.server, account.device_id, account.device_type
        );
    }
    Ok(())
}

fn run_whoami(config_path: &Path, json: bool) -> Result<()> {
    let config = config::load(config_path)?;
    let account = config.require_account()?;
    if json {
        println!("{}", to_json(&AccountOutput::from_account(account))?);
    } else {
        println!("email: {}", account.email);
        println!("server: {}", account.server);
        println!("device_id: {}", account.device_id);
        println!("device_type: {}", account.device_type);
    }
    Ok(())
}

fn run_folders(config_path: &Path, json: bool) -> Result<()> {
    let config = config::load(config_path)?;
    let account = config.require_account()?;
    let (_source, password) = keychain::resolve_password(&account.email)?;

    let transport = Transport::new(TransportConfig::from_account(account, &password));
    let request = folder_sync::build_request("0")?;
    let response_bytes = transport.post("FolderSync", &request, true)?;
    let response = folder_sync::parse_response(&response_bytes)?;

    if json {
        println!("{}", to_json(&folder_rows(&response.folders))?);
    } else {
        print!("{}", format_folder_rows(&response.folders));
    }
    Ok(())
}

#[derive(Debug, Serialize, PartialEq, Eq)]
struct FolderRow {
    server_id: String,
    parent_id: String,
    display_name: String,
    #[serde(rename = "type")]
    folder_type: u8,
    type_name: String,
    /// P2 尚未同步邮件，未读数占位为 null（人类输出显示 `-`）。
    unread: Option<u32>,
}

fn folder_rows(folders: &[Folder]) -> Vec<FolderRow> {
    folders
        .iter()
        .map(|folder| FolderRow {
            server_id: folder.server_id.clone(),
            parent_id: folder.parent_id.clone(),
            display_name: folder.display_name.clone(),
            folder_type: folder.folder_type,
            type_name: folder.type_name(),
            unread: None,
        })
        .collect()
}

/// 人类输出：每行 `server_id<TAB>名称<TAB>类型名<TAB>未读数`（P2 未读为 `-`）。
fn format_folder_rows(folders: &[Folder]) -> String {
    let mut out = String::new();
    for row in folder_rows(folders) {
        let unread = row
            .unread
            .map(|count| count.to_string())
            .unwrap_or_else(|| "-".to_string());
        out.push_str(&format!(
            "{}\t{}\t{}\t{}\n",
            row.server_id, row.display_name, row.type_name, unread
        ));
    }
    out
}

fn to_json<T: Serialize>(value: &T) -> Result<String> {
    serde_json::to_string_pretty(value)
        .map_err(|err| Error::Config(format!("failed to serialize JSON output: {err}")))
}

fn strip_line_ending(line: &str) -> &str {
    let line = line.strip_suffix('\n').unwrap_or(line);
    line.strip_suffix('\r').unwrap_or(line)
}

fn read_password_stdin() -> Result<String> {
    let mut line = String::new();
    let bytes = std::io::stdin().lock().read_line(&mut line)?;
    if bytes == 0 {
        return Err(Error::Config("no password provided on stdin".to_string()));
    }
    Ok(strip_line_ending(&line).to_string())
}

/// 幂等 RAII 清理器：显式 `restore()` 与 `Drop` 都只会执行 action 一次。
///
/// 用于保证 `stty -echo` 后即使发生错误、panic/unwind 或收到终止信号，
/// 终端回显也会被恢复。
struct DropGuard<F: FnOnce()> {
    action: Option<F>,
}

impl<F: FnOnce()> DropGuard<F> {
    fn new(action: F) -> Self {
        Self {
            action: Some(action),
        }
    }

    fn restore(&mut self) {
        if let Some(action) = self.action.take() {
            action();
        }
    }
}

impl<F: FnOnce()> Drop for DropGuard<F> {
    fn drop(&mut self) {
        self.restore();
    }
}

fn run_stty(arg: &str) -> std::io::Result<std::process::ExitStatus> {
    ProcessCommand::new("stty")
        .arg(arg)
        .stdin(Stdio::inherit())
        .status()
}

/// 关闭终端回显；返回的 guard 在显式 `restore()`、Drop 或 panic unwind 时恢复一次。
fn disable_terminal_echo() -> Result<DropGuard<impl FnOnce()>> {
    let disable = run_stty("-echo")
        .map_err(|err| Error::Config(format!("failed to disable terminal echo: {err}")))?;
    if !disable.success() {
        return Err(Error::Config(
            "failed to disable terminal echo (stty -echo)".to_string(),
        ));
    }
    Ok(DropGuard::new(|| match run_stty("echo") {
        Ok(status) if status.success() => {}
        _ => eprintln!("eas-cli: warning: failed to restore terminal echo; run `stty echo`"),
    }))
}

static PENDING_SIGNAL: AtomicI32 = AtomicI32::new(0);
static WAKE_PIPE_WRITE_FD: AtomicI32 = AtomicI32::new(-1);

/// SIGINT/SIGTERM 处理器：只做 async-signal-safe 的原子写与 `write` 到 self-pipe，
/// 由主线程恢复终端状态后以 128+signal 退出。
extern "C" fn handle_termination_signal(signal: libc::c_int) {
    PENDING_SIGNAL.store(signal, Ordering::SeqCst);
    let fd = WAKE_PIPE_WRITE_FD.load(Ordering::SeqCst);
    if fd >= 0 {
        let byte: u8 = 1;
        unsafe {
            libc::write(fd, std::ptr::addr_of!(byte).cast(), 1);
        }
    }
}

/// 安装 SIGINT/SIGTERM 处理器与 self-pipe；Drop 时恢复旧处理器并关闭管道。
struct SignalGuard {
    old_int: libc::sighandler_t,
    old_term: libc::sighandler_t,
    pipe_read: libc::c_int,
    pipe_write: libc::c_int,
}

impl SignalGuard {
    fn install() -> Result<Self> {
        let mut fds = [0 as libc::c_int; 2];
        let rc = unsafe { libc::pipe(fds.as_mut_ptr()) };
        if rc != 0 {
            return Err(Error::Config(format!(
                "failed to create signal pipe: {}",
                std::io::Error::last_os_error()
            )));
        }
        PENDING_SIGNAL.store(0, Ordering::SeqCst);
        WAKE_PIPE_WRITE_FD.store(fds[1], Ordering::SeqCst);
        let handler = handle_termination_signal as *const () as libc::sighandler_t;
        let old_int = unsafe { libc::signal(libc::SIGINT, handler) };
        let old_term = unsafe { libc::signal(libc::SIGTERM, handler) };
        Ok(Self {
            old_int,
            old_term,
            pipe_read: fds[0],
            pipe_write: fds[1],
        })
    }

    fn pipe_read(&self) -> libc::c_int {
        self.pipe_read
    }
}

impl Drop for SignalGuard {
    fn drop(&mut self) {
        WAKE_PIPE_WRITE_FD.store(-1, Ordering::SeqCst);
        unsafe {
            libc::signal(libc::SIGINT, self.old_int);
            libc::signal(libc::SIGTERM, self.old_term);
            libc::close(self.pipe_read);
            libc::close(self.pipe_write);
        }
    }
}

/// 等待 stdin 可读或 self-pipe 收到信号；返回 `Ok(true)` 表示收到 SIGINT/SIGTERM。
fn poll_stdin_or_interrupt(pipe_read: libc::c_int, stdin_fd: libc::c_int) -> Result<bool> {
    loop {
        if PENDING_SIGNAL.load(Ordering::SeqCst) != 0 {
            return Ok(true);
        }
        let mut fds = [
            libc::pollfd {
                fd: stdin_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: pipe_read,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), 2, 200) };
        if ready < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == ErrorKind::Interrupted {
                continue;
            }
            return Err(Error::Config(format!(
                "failed to wait for terminal input: {err}"
            )));
        }
        if PENDING_SIGNAL.load(Ordering::SeqCst) != 0 || fds[1].revents != 0 {
            return Ok(true);
        }
        if fds[0].revents != 0 {
            return Ok(false);
        }
    }
}

fn read_password_interactive() -> Result<String> {
    let stdin = std::io::stdin();
    if !stdin.is_terminal() {
        return Err(Error::Config(
            "stdin is not a terminal; use --password-stdin to read the password from stdin"
                .to_string(),
        ));
    }

    let signal_guard = SignalGuard::install()?;
    let mut echo_guard = disable_terminal_echo()?;

    eprint!("EAS password: ");
    let _ = std::io::stderr().flush();

    let stdin_fd = std::io::stdin().as_raw_fd();
    let mut line = String::new();
    let interrupted_signal = loop {
        if poll_stdin_or_interrupt(signal_guard.pipe_read(), stdin_fd)? {
            break Some(PENDING_SIGNAL.load(Ordering::SeqCst));
        }
        match stdin.lock().read_line(&mut line) {
            Ok(_) => break None, // 读到一行或 EOF
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => {
                echo_guard.restore();
                eprintln!();
                return Err(err.into());
            }
        }
    };

    // 无论正常返回还是被信号中断，都先恢复终端回显再输出换行/退出。
    echo_guard.restore();
    eprintln!();

    match interrupted_signal {
        Some(signal) => {
            PENDING_SIGNAL.store(0, Ordering::SeqCst);
            std::process::exit(128 + signal);
        }
        None => Ok(strip_line_ending(&line).to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::SyncConfig;
    use crate::eas::transport::test_support::{MockResponse, MockServer};
    use crate::eas::transport::Scheme;
    use crate::wbxml::{self, tokens, WbxmlNode};
    use std::cell::{Cell, RefCell};
    use std::net::TcpListener;
    use std::path::PathBuf;
    use std::rc::Rc;
    use std::time::Duration;

    fn sample_folders() -> Vec<Folder> {
        vec![
            Folder {
                server_id: "1".to_string(),
                parent_id: "0".to_string(),
                display_name: "收件箱".to_string(),
                folder_type: 2,
            },
            Folder {
                server_id: "99".to_string(),
                parent_id: "0".to_string(),
                display_name: "Custom".to_string(),
                folder_type: 99,
            },
        ]
    }

    #[test]
    fn format_folder_rows_prints_four_tab_separated_columns() {
        let text = format_folder_rows(&sample_folders());
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0], "1\t收件箱\t收件箱\t-");
        assert_eq!(lines[1], "99\tCustom\tType(99)\t-");
    }

    #[test]
    fn folder_rows_serialize_as_json_array() {
        let rows = folder_rows(&sample_folders());
        let json = to_json(&rows).expect("json");
        let value: serde_json::Value = serde_json::from_str(&json).expect("parse json");
        let array = value.as_array().expect("JSON array");
        assert_eq!(array.len(), 2);
        assert_eq!(array[0]["server_id"], "1");
        assert_eq!(array[0]["parent_id"], "0");
        assert_eq!(array[0]["display_name"], "收件箱");
        assert_eq!(array[0]["type"], 2);
        assert_eq!(array[0]["type_name"], "收件箱");
        assert!(array[0]["unread"].is_null());
        assert_eq!(array[1]["type_name"], "Type(99)");
    }

    #[test]
    fn strip_line_ending_removes_lf_and_crlf() {
        assert_eq!(strip_line_ending("secret\r\n"), "secret");
        assert_eq!(strip_line_ending("secret\n"), "secret");
        assert_eq!(strip_line_ending("secret"), "secret");
        // 仅去掉行尾 CRLF，保留中间与尾部的其他字符。
        assert_eq!(strip_line_ending("a b "), "a b ");
        assert_eq!(strip_line_ending("a\nb"), "a\nb");
    }

    fn temp_config_path(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("eas-cli-main-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("config.toml")
    }

    fn foldersync_response(status: &str) -> Vec<u8> {
        let root = WbxmlNode::with_children(
            tokens::PAGE_FOLDER_HIERARCHY,
            "FolderSync",
            vec![
                WbxmlNode::text(tokens::PAGE_FOLDER_HIERARCHY, "Status", status),
                WbxmlNode::text(tokens::PAGE_FOLDER_HIERARCHY, "SyncKey", "1"),
            ],
        );
        wbxml::encode(&root).expect("encode FolderSync response")
    }

    fn http_factory(host: &str) -> impl Fn(&AccountConfig, &str) -> Transport {
        let host = host.to_string();
        move |account: &AccountConfig, pw: &str| {
            Transport::new(
                TransportConfig::new(
                    host.clone(),
                    account.email.clone(),
                    pw,
                    account.device_id.clone(),
                    account.device_type.clone(),
                )
                .with_scheme(Scheme::Http)
                .with_timeout(Duration::from_secs(2))
                .with_retry(0, Duration::ZERO),
            )
        }
    }

    type StoreCalls = Rc<RefCell<Vec<(String, String)>>>;

    fn fake_keychain_store() -> (StoreCalls, impl Fn(&str, &str) -> Result<()>) {
        let calls: StoreCalls = Rc::new(RefCell::new(Vec::new()));
        let calls_for_store = Rc::clone(&calls);
        let store = move |email: &str, pw: &str| -> Result<()> {
            calls_for_store
                .borrow_mut()
                .push((email.to_string(), pw.to_string()));
            Ok(())
        };
        (calls, store)
    }

    #[test]
    fn drop_guard_runs_action_exactly_once() {
        let calls = Rc::new(Cell::new(0));
        {
            let calls_clone = Rc::clone(&calls);
            let mut guard = DropGuard::new(move || calls_clone.set(calls_clone.get() + 1));
            guard.restore();
            guard.restore();
            assert_eq!(calls.get(), 1);
        }
        assert_eq!(calls.get(), 1);

        let calls = Rc::new(Cell::new(0));
        {
            let calls_clone = Rc::clone(&calls);
            let _guard = DropGuard::new(move || calls_clone.set(calls_clone.get() + 1));
        }
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn drop_guard_restores_echo_on_unwind() {
        let calls = Rc::new(Cell::new(0));
        let calls_clone = Rc::clone(&calls);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = DropGuard::new(move || calls_clone.set(calls_clone.get() + 1));
            panic!("simulated panic while echo disabled");
        }));
        assert!(result.is_err());
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn login_with_auth_failure_does_not_write_config_or_keychain() {
        let server = MockServer::start(vec![MockResponse::status(401, "denied")]);
        let path = temp_config_path("login_401");
        let (calls, store) = fake_keychain_store();
        let factory = http_factory(&server.host());

        let err = login_with(
            &path,
            "alice@example.com",
            &server.host(),
            "fake-pass-123",
            &factory,
            &store,
        )
        .expect_err("401 should fail");
        assert!(matches!(err, Error::Auth(_)), "got {err:?}");
        assert!(!err.to_string().contains("fake-pass-123"));
        assert!(!path.exists(), "config must not be created on auth failure");
        assert!(calls.borrow().is_empty(), "keychain must not be written");
        assert_eq!(server.request_count(), 1);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn login_with_failure_leaves_existing_config_unchanged() {
        let path = temp_config_path("login_existing_fail");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let existing = config::AppConfig {
            account: Some(AccountConfig {
                email: "bob@example.com".to_string(),
                server: "old.example.com".to_string(),
                device_id: "eascli-3f9a2c1d".to_string(),
                device_type: "oldcli".to_string(),
            }),
            sync: SyncConfig::default(),
        };
        config::save(&existing, &path).unwrap();
        let before = std::fs::read(&path).unwrap();
        let _ = std::fs::remove_dir_all(path.parent().unwrap().join("unused"));

        // FolderSync Status != 1（HTTP 200）
        let server = MockServer::start(vec![MockResponse::ok(foldersync_response("9"))]);
        let (calls, store) = fake_keychain_store();
        let factory = http_factory(&server.host());
        let err = login_with(
            &path,
            "alice@example.com",
            &server.host(),
            "fake-pass-123",
            &factory,
            &store,
        )
        .expect_err("Status!=1 should fail");
        assert!(matches!(err, Error::Protocol(_)), "got {err:?}");
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert!(calls.borrow().is_empty());

        // 网络错误（连接被拒绝）
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let factory = http_factory(&addr.to_string());
        let err = login_with(
            &path,
            "alice@example.com",
            &addr.to_string(),
            "fake-pass-123",
            &factory,
            &store,
        )
        .expect_err("network failure should fail");
        assert!(matches!(err, Error::Network(_)), "got {err:?}");
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert!(calls.borrow().is_empty());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn login_with_success_generates_device_id_and_stores_credentials() {
        let server = MockServer::start(vec![MockResponse::ok(foldersync_response("1"))]);
        let path = temp_config_path("login_success_new");
        let (calls, store) = fake_keychain_store();
        let factory = http_factory(&server.host());

        let account = login_with(
            &path,
            "alice@example.com",
            &server.host(),
            "fake-pass-123",
            &factory,
            &store,
        )
        .expect("login should succeed");
        assert_eq!(account.email, "alice@example.com");
        assert_eq!(account.server, server.host());
        assert_eq!(account.device_type, "eascli");
        assert!(account.device_id.starts_with("eascli-"));
        assert_eq!(account.device_id.len(), "eascli-".len() + 8);
        assert!(account.device_id["eascli-".len()..]
            .chars()
            .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c)));
        assert!(config::is_valid_device_id(&account.device_id));
        assert!(!format!("{account:?}").contains("fake-pass-123"));

        let saved = config::load(&path).expect("saved config");
        assert_eq!(saved.account.as_ref(), Some(&account));
        assert_eq!(saved.sync, SyncConfig::default());
        assert_eq!(
            calls.borrow().as_slice(),
            &[("alice@example.com".to_string(), "fake-pass-123".to_string())]
        );

        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "POST");
        assert!(requests[0].target.contains("Cmd=FolderSync"));
        assert!(requests[0].target.contains("DeviceId=eascli-"));
        assert_eq!(requests[0].header("MS-ASProtocolVersion"), Some("12.0"));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn login_with_success_preserves_existing_device_id_and_sync_settings() {
        let path = temp_config_path("login_success_existing");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let existing = config::AppConfig {
            account: Some(AccountConfig {
                email: "alice@example.com".to_string(),
                server: "old.example.com".to_string(),
                device_id: "eascli-3f9a2c1d".to_string(),
                device_type: "customcli".to_string(),
            }),
            sync: SyncConfig {
                filter_type: 3,
                window_size: 10,
                max_pages: 7,
            },
        };
        config::save(&existing, &path).unwrap();

        let server = MockServer::start(vec![MockResponse::ok(foldersync_response("1"))]);
        let (calls, store) = fake_keychain_store();
        let factory = http_factory(&server.host());
        let account = login_with(
            &path,
            "alice@example.com",
            &server.host(),
            "fake-pass-123",
            &factory,
            &store,
        )
        .expect("login should succeed");
        assert_eq!(account.device_id, "eascli-3f9a2c1d");
        assert_eq!(account.device_type, "customcli");
        assert_eq!(account.server, server.host());

        let saved = config::load(&path).unwrap();
        assert_eq!(saved.account.as_ref(), Some(&account));
        assert_eq!(saved.sync, existing.sync);
        assert_eq!(
            calls.borrow().as_slice(),
            &[("alice@example.com".to_string(), "fake-pass-123".to_string())]
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn login_with_other_account_keeps_device_id_and_updates_account() {
        let path = temp_config_path("login_other_account");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let existing = config::AppConfig {
            account: Some(AccountConfig {
                email: "bob@example.com".to_string(),
                server: "mail.example.com".to_string(),
                device_id: "eascli-3f9a2c1d".to_string(),
                device_type: "othercli".to_string(),
            }),
            sync: SyncConfig::default(),
        };
        config::save(&existing, &path).unwrap();

        let server = MockServer::start(vec![MockResponse::ok(foldersync_response("1"))]);
        let (calls, store) = fake_keychain_store();
        let factory = http_factory(&server.host());
        let account = login_with(
            &path,
            "alice@example.com",
            &server.host(),
            "fake-pass-123",
            &factory,
            &store,
        )
        .expect("login should succeed");
        // 锁定现有 prepare_account 语义：保留其它账号遗留的合法 device_id/device_type，更新 email/server。
        assert_eq!(account.email, "alice@example.com");
        assert_eq!(account.server, server.host());
        assert_eq!(account.device_id, "eascli-3f9a2c1d");
        assert_eq!(account.device_type, "othercli");
        assert_eq!(
            calls.borrow().as_slice(),
            &[("alice@example.com".to_string(), "fake-pass-123".to_string())]
        );
        let saved = config::load(&path).unwrap();
        assert_eq!(saved.account.as_ref(), Some(&account));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn login_with_keychain_store_failure_does_not_write_config() {
        let server = MockServer::start(vec![MockResponse::ok(foldersync_response("1"))]);
        let path = temp_config_path("login_store_fail");
        let factory = http_factory(&server.host());
        let store = |_email: &str, _pw: &str| -> Result<()> {
            Err(Error::Config("fake keychain store failed".to_string()))
        };
        let err = login_with(
            &path,
            "alice@example.com",
            &server.host(),
            "fake-pass-123",
            &factory,
            &store,
        )
        .expect_err("store failure should propagate");
        assert!(matches!(err, Error::Config(_)));
        assert!(!path.exists());
        assert!(!err.to_string().contains("fake-pass-123"));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn login_with_empty_password_fails_before_network_or_writes() {
        let path = temp_config_path("login_empty_pw");
        let calls = Rc::new(RefCell::new(Vec::<(String, String)>::new()));
        let calls_clone = Rc::clone(&calls);
        let store = move |email: &str, pw: &str| -> Result<()> {
            calls_clone
                .borrow_mut()
                .push((email.to_string(), pw.to_string()));
            Ok(())
        };
        let factory = |_account: &AccountConfig, _pw: &str| -> Transport {
            panic!("transport must not be constructed for empty password");
        };
        let err = login_with(
            &path,
            "alice@example.com",
            "mail.example.com",
            "",
            &factory,
            &store,
        )
        .expect_err("empty password should fail");
        assert!(matches!(err, Error::Config(_)));
        assert!(!path.exists());
        assert!(calls.borrow().is_empty());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
