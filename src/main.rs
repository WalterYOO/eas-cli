//! `eas-cli` 入口（DESIGN.md §6）：解析 CLI，分发子命令，统一错误输出与退出码。

mod address;
mod cli;
mod config;
mod eas;
mod eml_import;
mod error;
// P15b 独立模块：解析入口由后续 15c–15f 接入，当前仅单测使用。
#[allow(dead_code)]
mod html_doc;
mod html_text;
mod keychain;
mod mime;
mod render;
mod secure_fs;
mod service;
mod smime;
#[cfg(any(windows, test))]
mod smime_windows;
mod store;
mod terminal;
mod wbxml;

use std::collections::HashMap;
use std::io::{BufRead, Read, Write};
use std::path::{Path, PathBuf};

use clap::{CommandFactory, Parser};
use serde::Serialize;

use crate::cli::{Cli, Command, DraftAction, SmimeAction};
use crate::config::AccountConfig;
use crate::eas::folder_sync;
use crate::eas::models::Folder;
use crate::eas::ping;
use crate::eas::transport::{CommandTransport, RawMailTransport, Transport, TransportConfig};
use crate::error::{Error, Result};
use crate::service::attachments as attachments_service;
use crate::service::certs as certs_service;
use crate::service::draft as draft_service;
use crate::service::eml as eml_service;
use crate::service::mutate as mutate_service;
use crate::service::read as read_service;
use crate::service::read_modes;
use crate::service::reply as reply_service;
use crate::service::send as send_service;
use crate::service::smime as smime_service;
use crate::service::sync as sync_service;
use crate::service::watch as watch_service;
use crate::smime::{SignMode, SmimeKind, SmimeResult, SmimeStatus, SystemRunner};
use crate::store::{
    is_non_whitespace_html, FolderStats, MessageIdentity, SearchResult, SeqMessage, Store,
    StoredAttachment, StoredMessage,
};
use crate::terminal::read_secret_interactive;
#[cfg(test)]
use crate::terminal::DropGuard;

fn main() {
    let cli = Cli::parse();
    if let Err(message) = validate_cli_usage(&cli) {
        Cli::command()
            .error(clap::error::ErrorKind::ArgumentConflict, message)
            .exit();
    }
    if let Err(err) = run(cli) {
        eprintln!("eas-cli: {err}");
        std::process::exit(err.exit_code());
    }
}

/// 全局 `--json` 可出现在子命令前，绕过 clap 子命令参数的 conflicts 声明；
/// 在入口显式拒绝与 P15 模式互斥的组合，按用法错误（exit 2）处理。
fn validate_cli_usage(cli: &Cli) -> std::result::Result<(), String> {
    if let Command::Read { agent, open, .. } = &cli.command {
        if cli.json && (*agent || *open) {
            return Err(
                "the argument '--json' cannot be used with '--agent' or '--open' for `read` \
                 (use `--html --json` for legacy JSON output)"
                    .to_string(),
            );
        }
    }
    Ok(())
}

fn run(cli: Cli) -> Result<()> {
    if matches!(cli.command, Command::Version) {
        return run_version(cli.json);
    }
    let resolved_config = config::resolve_config_path_detailed(cli.config.as_deref())?;
    if let Some(warning) = &resolved_config.warning {
        eprintln!("eas-cli: warning: {warning}");
    }
    let config_path = resolved_config.path;
    match cli.command {
        Command::Login {
            email,
            server,
            password_stdin,
        } => run_login(&config_path, &email, &server, password_stdin, cli.json),
        Command::Whoami => run_whoami(&config_path, cli.json),
        Command::Version => unreachable!("version is handled before config resolution"),
        Command::Folders => run_folders(&config_path, cli.json),
        Command::Sync { folder, all } => {
            run_sync(&config_path, folder.as_deref(), all, cli.json, cli.quiet)
        }
        Command::Watch {
            folder,
            all,
            heartbeat,
            once,
        } => run_watch(
            &config_path,
            &folder,
            all,
            heartbeat,
            once,
            cli.json,
            cli.quiet,
        ),
        Command::List {
            folder,
            unread,
            limit,
            search,
            by_id: _,
            reverse,
        } => run_list(
            &config_path,
            folder.as_deref(),
            unread,
            limit,
            search.as_deref(),
            reverse,
            cli.json,
        ),
        Command::Search {
            query,
            folder,
            unread,
            limit,
        } => run_search(
            &config_path,
            &query,
            folder.as_deref(),
            unread,
            limit,
            cli.json,
        ),
        Command::Read {
            target,
            by_id,
            latest,
            reverse,
            folder,
            fetch,
            html,
            agent,
            open,
            allow_remote,
            print_path,
        } => run_read(
            &config_path,
            target.as_deref(),
            by_id,
            latest,
            reverse,
            folder.as_deref(),
            fetch,
            html,
            cli.json,
            agent,
            open,
            allow_remote,
            print_path,
        ),
        Command::Show {
            target,
            by_id,
            latest,
            reverse,
            folder,
        } => run_show(
            &config_path,
            target.as_deref(),
            by_id,
            latest,
            reverse,
            folder.as_deref(),
            cli.json,
        ),
        Command::Attachments {
            target,
            by_id,
            folder,
        } => run_attachments(&config_path, &target, by_id, folder.as_deref(), cli.json),
        Command::Download {
            target,
            attach_id,
            output,
            by_id,
            folder,
        } => run_download(
            &config_path,
            &target,
            by_id,
            folder.as_deref(),
            &attach_id,
            output.as_deref(),
            cli.json,
        ),
        Command::Export {
            target,
            output,
            by_id,
            folder,
        } => run_export(
            &config_path,
            &target,
            by_id,
            folder.as_deref(),
            output.as_deref(),
            cli.json,
        ),
        Command::Send {
            to,
            cc,
            bcc,
            subject,
            reply_to,
            all,
            no_quote,
            body,
            body_file,
            html,
            attach,
            dry_run,
            no_save_sent,
            sign,
            encrypt,
            pfx,
            pfx_pass_stdin,
            eml,
            fix_from,
        } => run_send(
            &config_path,
            SendInput {
                to,
                cc,
                bcc,
                subject,
                reply_to,
                all,
                no_quote,
                body,
                body_file,
                html,
                attach,
                dry_run,
                no_save_sent,
                sign,
                encrypt,
                pfx,
                pfx_pass_stdin,
                eml,
                fix_from,
            },
            cli.json,
        ),
        Command::Reply {
            target,
            by_id,
            folder,
            body,
            body_file,
            html,
            attach,
            bcc,
            all,
            no_quote,
            dry_run,
            no_save_sent,
            sign,
            encrypt,
            pfx,
            pfx_pass_stdin,
        } => run_reply(
            &config_path,
            ReplyInput {
                target,
                by_id,
                folder,
                body,
                body_file,
                html,
                attach,
                bcc,
                all,
                no_quote,
                dry_run,
                no_save_sent,
                sign,
                encrypt,
                pfx,
                pfx_pass_stdin,
            },
            cli.json,
        ),
        Command::Certs { emails, refresh } => run_certs(&config_path, &emails, refresh, cli.json),
        Command::Mark {
            target,
            by_id,
            folder,
            read,
            unread,
        } => run_mark(
            &config_path,
            &target,
            by_id,
            folder.as_deref(),
            read && !unread,
            cli.json,
        ),
        Command::Move {
            target,
            destination,
            by_id,
            folder,
        } => run_move(
            &config_path,
            &target,
            by_id,
            folder.as_deref(),
            &destination,
            cli.json,
        ),
        Command::Delete {
            target,
            by_id,
            folder,
            permanent,
        } => run_delete(
            &config_path,
            &target,
            by_id,
            folder.as_deref(),
            permanent,
            cli.json,
        ),
        Command::Draft { action } => run_draft_action(&config_path, action, cli.json),
        Command::Smime { action } => match action {
            SmimeAction::Show {
                target,
                by_id,
                folder,
            } => run_smime_show(&config_path, &target, by_id, folder.as_deref(), cli.json),
        },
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

/// 校验登录密码：非空、非纯空白、不含控制字符；不打印密码，保留首尾空格原样。
fn validate_login_password(password: &str) -> Result<()> {
    if password.is_empty() {
        return Err(Error::Config(
            "password must not be empty; provide a non-empty password (use --password-stdin for scripts)"
                .to_string(),
        ));
    }
    if password.chars().all(char::is_whitespace) {
        return Err(Error::Config(
            "password must not be whitespace-only".to_string(),
        ));
    }
    if password.chars().any(char::is_control) {
        return Err(Error::Config(
            "password must not contain control characters".to_string(),
        ));
    }
    Ok(())
}

/// 登录流程结果（供 UI 提示与单测检查）。
#[derive(Debug, Clone, PartialEq, Eq)]
struct LoginOutcome {
    account: AccountConfig,
    /// 已有配置属于其它账号时的替换提示（旧 Keychain 条目保留）。
    replacement_notice: Option<String>,
}

/// 可测试的登录流程（传输与 Keychain 写入均可注入）。
///
/// 顺序：校验密码/账号输入 → 读取已有配置 → 生成/保留 device_id → FolderSync 验证
/// → 写 Keychain → 原子保存 config（0600）。
/// 验证或 Keychain 写入失败时不修改 config。同账号保留已有合法 `device_id`；
/// 不同账号生成新 `device_id` 并在结果中带 `replaced_account` 供 stderr 提示。
fn login_with(
    config_path: &Path,
    email: &str,
    server: &str,
    password: &str,
    transport_factory: &dyn Fn(&AccountConfig, &str) -> Transport,
    keychain_store: &dyn Fn(&str, &str) -> Result<()>,
) -> Result<LoginOutcome> {
    validate_login_password(password)?;
    let email = config::normalize_email(email)?;
    let server = config::normalize_server(server)?;
    let mut config = config::load_optional(config_path)?.unwrap_or_default();
    let replacement_notice = config.account_replacement_notice(&email);
    let account = config.prepare_account(&email, &server)?;

    // 用给定凭据做一次 FolderSync 验证；失败时报对应错误且不写入 config/Keychain。
    let transport = transport_factory(&account, password);
    let request = folder_sync::build_request("0")?;
    let response_bytes = transport.post("FolderSync", &request, true)?;
    let _response = folder_sync::parse_response(&response_bytes)?;

    // 验证通过后写 Keychain 再保存 config（保留已有/新生成的 device_id）。
    keychain_store(&account.email, password)?;
    config.account = Some(account.clone());
    config::save(&config, config_path)?;
    Ok(LoginOutcome {
        account,
        replacement_notice,
    })
}

fn run_login(
    config_path: &Path,
    email: &str,
    server: &str,
    password_stdin: bool,
    json: bool,
) -> Result<()> {
    // 先校验账号输入，避免交互输入密码后才发现 --email/--server 非法。
    let email = config::normalize_email(email)?;
    let server = config::normalize_server(server)?;
    let password = if password_stdin {
        read_password_stdin()?
    } else {
        read_password_interactive()?
    };
    validate_login_password(&password)?;
    let outcome = login_with(
        config_path,
        &email,
        &server,
        &password,
        &|account, pw| Transport::new(TransportConfig::from_account(account, pw)),
        &|email, pw| keychain::store_password(email, pw),
    )?;

    if let Some(notice) = &outcome.replacement_notice {
        eprintln!("eas-cli: note: {notice}");
    }
    let account = &outcome.account;
    if json {
        println!("{}", to_json(&AccountOutput::from_account(account))?);
    } else {
        println!(
            "Logged in as {} on {} (device_id: {}, device_type: {})",
            account.email, account.server, account.device_id, account.device_type
        );
    }
    Ok(())
}

#[derive(Serialize)]
struct VersionOutput {
    name: &'static str,
    version: &'static str,
}

fn run_version(json: bool) -> Result<()> {
    let output = VersionOutput {
        name: "eas-cli",
        version: env!("CARGO_PKG_VERSION"),
    };
    if json {
        println!("{}", to_json(&output)?);
    } else {
        println!("{} {}", output.name, output.version);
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
    let stats = load_folder_stats_optional(store::default_db_path().as_deref(), &account.email);

    if json {
        println!("{}", to_json(&folder_rows(&response.folders, &stats))?);
    } else {
        print!("{}", format_folder_rows(&response.folders, &stats));
    }
    Ok(())
}

fn missing_directory_error(what: &str) -> Error {
    let hint = if cfg!(windows) {
        "set LOCALAPPDATA or USERPROFILE"
    } else {
        "set HOME"
    };
    Error::Config(format!("cannot determine {what} ({hint})"))
}

fn open_store() -> Result<Store> {
    let path = store::default_db_path().ok_or_else(|| missing_directory_error("data directory"))?;
    Store::open(&path)
}

/// 尽力读取本地 DB 的文件夹统计：DB 不存在、打不开、或当前账号无本地数据时返回空 map
/// （调用方按 total=0 / unread=0 处理，不因缺少本地库报错）。
fn load_folder_stats_optional(db_path: Option<&Path>, email: &str) -> HashMap<String, FolderStats> {
    let Some(path) = db_path else {
        return HashMap::new();
    };
    if !path.is_file() {
        return HashMap::new();
    }
    let Ok(store) = Store::open(path) else {
        return HashMap::new();
    };
    local_folder_stats(&store, email).unwrap_or_default()
}

fn local_folder_stats(store: &Store, email: &str) -> Result<HashMap<String, FolderStats>> {
    match store.account_by_email(email)? {
        Some(account) => store.folder_stats_by_server_id(account.id),
        None => Ok(HashMap::new()),
    }
}

fn local_account(store: &Store, account: &AccountConfig) -> Result<store::Account> {
    store.account_by_email(&account.email)?.ok_or_else(|| {
        Error::Config(format!(
            "no local mailbox data for {}; run `eas-cli sync` first",
            account.email
        ))
    })
}

/// 默认 seq 模式下在读取配置/打开数据库/联网之前校验 target 形态。
fn validate_target_input(target: &str, by_id: bool) -> Result<()> {
    if by_id {
        Ok(())
    } else {
        read_service::parse_seq_target(target).map(|_| ())
    }
}

/// 解析邮件 target：默认按文件夹内顺序序号（`folder` 省略为收件箱）；
/// `by_id = true` 时在当前账号范围内沿用原有本地 id / ServerId 唯一前缀解析。
fn resolve_cli_target(
    store: &Store,
    account: &AccountConfig,
    folder: Option<&str>,
    target: &str,
    by_id: bool,
) -> Result<read_service::ResolvedTarget> {
    let local = local_account(store, account)?;
    read_service::resolve_cli_target(store, local.id, folder, target, by_id)
}

/// 解析 `--latest`（`oldest = true` 为 `--latest --reverse` 的最旧一封）。
fn resolve_cli_latest(
    store: &Store,
    account: &AccountConfig,
    folder: Option<&str>,
    oldest: bool,
) -> Result<read_service::ResolvedTarget> {
    let local = local_account(store, account)?;
    read_service::resolve_latest_target(store, local.id, folder, oldest)
}

fn run_sync(
    config_path: &Path,
    folder: Option<&str>,
    all: bool,
    json: bool,
    quiet: bool,
) -> Result<()> {
    let config = config::load(config_path)?;
    let account = config.require_account()?;
    let (_source, password) = keychain::resolve_password(&account.email)?;
    let store = open_store()?;
    let transport = Transport::new(TransportConfig::from_account(account, &password));

    let mut options = sync_service::SyncOptions::from_sync_config(&config.sync);
    options.folder = folder.map(str::to_string);
    options.all = all;
    let show_progress = sync_progress_enabled(json, quiet);
    let outcome = sync_service::sync_folders_with_progress(
        &store,
        &transport,
        account,
        &options,
        &mut |message| {
            if show_progress {
                eprintln!("{}", sanitize_cell(message));
            }
        },
    )?;

    if let Some(text) = sync_output_text(&outcome, json, quiet)? {
        print!("{text}");
    }
    Ok(())
}

/// 进度（stderr）只在非 `--json` 且非 `--quiet` 时输出，stdout 只保留结果。
fn sync_progress_enabled(json: bool, quiet: bool) -> bool {
    !json && !quiet
}

/// `--json` 始终输出 JSON（即使同时给 `--quiet`）；human 汇总在 `--quiet` 时抑制。
fn sync_output_text(
    outcome: &sync_service::SyncOutcome,
    json: bool,
    quiet: bool,
) -> Result<Option<String>> {
    if json {
        Ok(Some(format!("{}\n", to_json(outcome)?)))
    } else if quiet {
        Ok(None)
    } else {
        Ok(Some(format_sync_outcome(outcome)))
    }
}
fn run_watch(
    config_path: &Path,
    folders: &[String],
    all: bool,
    heartbeat: u32,
    once: bool,
    json: bool,
    quiet: bool,
) -> Result<()> {
    // 心跳越界在读取配置/凭据/联网前失败。
    ping::validate_heartbeat(heartbeat)?;
    let config = config::load(config_path)?;
    let account = config.require_account()?;
    let db_path =
        store::default_db_path().ok_or_else(|| missing_directory_error("data directory"))?;
    if !db_path.is_file() {
        return Err(Error::Config(format!(
            "no local mailbox data for {}; run `eas-cli sync` first",
            account.email
        )));
    }
    let store = Store::open(&db_path)?;
    // 目标文件夹解析/校验（本地 DB 读取、名称解析、默认收件箱、--all）必须在读取
    // Keychain 密码和联网之前完成；配置/目标错误时不触碰 Keychain。
    let targets = watch_service::resolve_watch_targets(&store, account, folders, all)?;
    let (_source, password) = keychain::resolve_password(&account.email)?;
    let (ping_config, sync_config) = watch_transport_configs(account, &password, heartbeat);
    let ping_transport = Transport::new(ping_config);
    let sync_transport = Transport::new(sync_config);
    let base_sync = sync_service::SyncOptions::from_sync_config(&config.sync);
    let options = watch_service::WatchOptions {
        folders: folders.to_vec(),
        all,
        heartbeat,
        once,
        max_rounds: None,
    };
    let mut reporter = StdioWatchReporter {
        json,
        quiet,
        out: std::io::stdout(),
        err: std::io::stderr(),
    };
    watch_service::WatchRunner {
        store: &store,
        ping_transport: &ping_transport,
        sync_transport: &sync_transport,
        account,
        options: &options,
        base_sync: &base_sync,
        resolved_targets: Some(&targets),
    }
    .run(&mut reporter)
}
/// Ping 无变化时服务端会挂满整个心跳，读超时必须大于 heartbeat（预留 15s）。
fn watch_ping_timeout(heartbeat: u32) -> std::time::Duration {
    std::time::Duration::from_secs(u64::from(heartbeat) + 15)
}
/// 构造 watch 使用的两份传输配置：ping 用 `heartbeat + 15s` 超时，sync 保持默认。
fn watch_transport_configs(
    account: &AccountConfig,
    password: &str,
    heartbeat: u32,
) -> (TransportConfig, TransportConfig) {
    let sync_config = TransportConfig::from_account(account, password);
    let mut ping_config = sync_config.clone();
    ping_config.timeout = watch_ping_timeout(heartbeat);
    (ping_config, sync_config)
}
/// `watch` 输出：`--json` 输出 NDJSON（每行一个 JSON 对象，flush）；人类可读
/// 启动信息/进度写 stderr，同步摘要写 stdout；`--quiet` 抑制人类可读输出。
type StdioWatchReporter = WatchOutput<std::io::Stdout, std::io::Stderr>;

struct WatchOutput<W: Write, E: Write> {
    json: bool,
    quiet: bool,
    out: W,
    err: E,
}

impl<W: Write, E: Write> watch_service::WatchReporter for WatchOutput<W, E> {
    fn event(&mut self, event: &watch_service::WatchEvent) -> Result<()> {
        if self.json {
            let line = watch_service::event_json_line(event)?;
            writeln!(self.out, "{line}")?;
            self.out.flush()?;
            return Ok(());
        }
        match event {
            watch_service::WatchEvent::Started { heartbeat, folders } => {
                if !self.quiet {
                    writeln!(
                        self.err,
                        "{}",
                        watch_service::format_started_human(*heartbeat, folders)
                    )?;
                }
            }
            watch_service::WatchEvent::Sync { summary, .. } => {
                if !self.quiet {
                    writeln!(self.out, "{}", watch_service::format_sync_human(summary))?;
                    self.out.flush()?;
                }
            }
            watch_service::WatchEvent::NoChanges => {
                if !self.quiet {
                    writeln!(self.out, "no changes")?;
                    self.out.flush()?;
                }
            }
        }
        Ok(())
    }

    fn progress(&mut self, message: &str) {
        if !self.json && !self.quiet {
            let _ = writeln!(self.err, "{}", sanitize_cell(message));
        }
    }

    fn warning(&mut self, message: &str) {
        let _ = writeln!(self.err, "warning: {}", sanitize_cell(message));
    }
}

#[allow(clippy::too_many_arguments)]
fn run_list(
    config_path: &Path,
    folder: Option<&str>,
    unread: bool,
    limit: u32,
    search: Option<&str>,
    reverse: bool,
    json: bool,
) -> Result<()> {
    let config = config::load(config_path)?;
    let account = config.require_account()?;
    let store = open_store()?;
    let local = local_account(&store, account)?;
    let folder = sync_service::resolve_folder(&store, local.id, folder)?;
    let messages = store.list_messages_ranked(folder.id, unread, Some(limit), search, reverse)?;

    if json {
        println!("{}", to_json(&messages)?);
    } else {
        print!("{}", format_message_table(&messages));
    }
    Ok(())
}

fn run_search(
    config_path: &Path,
    query: &str,
    folder: Option<&str>,
    unread: bool,
    limit: u32,
    json: bool,
) -> Result<()> {
    let config = config::load(config_path)?;
    let account = config.require_account()?;
    let store = open_store()?;
    print!(
        "{}",
        search_output(&store, account, query, folder, unread, limit, json)?
    );
    Ok(())
}

/// 可测试的搜索输出生成：默认跨账号下全部本地文件夹；`folder` 给定时复用仓库解析规则。
fn search_output(
    store: &Store,
    account: &AccountConfig,
    query: &str,
    folder: Option<&str>,
    unread: bool,
    limit: u32,
    json: bool,
) -> Result<String> {
    let local = local_account(store, account)?;
    let folder_id = match folder {
        Some(name) => Some(sync_service::resolve_folder(store, local.id, Some(name))?.id),
        None => None,
    };
    let results = store.search_messages(local.id, folder_id, unread, Some(limit), query)?;
    if json {
        Ok(format!("{}\n", to_json(&results)?))
    } else {
        Ok(format_search_table(&results))
    }
}

#[allow(clippy::too_many_arguments)]
fn run_read(
    config_path: &Path,
    target: Option<&str>,
    by_id: bool,
    latest: bool,
    reverse: bool,
    folder: Option<&str>,
    force_fetch: bool,
    html: bool,
    json: bool,
    agent: bool,
    open: bool,
    allow_remote: bool,
    print_path: bool,
) -> Result<()> {
    if json && (agent || open) {
        return Err(Error::InvalidInput(
            "--json cannot be combined with --agent or --open for `read`".to_string(),
        ));
    }
    if let Some(target) = target {
        if !latest {
            validate_target_input(target, by_id)?;
        }
    }
    let config = config::load(config_path)?;
    let account = config.require_account()?;
    let store = open_store()?;
    let resolved = if latest {
        resolve_cli_latest(&store, account, folder, reverse)?
    } else {
        resolve_cli_target(&store, account, folder, target.unwrap_or_default(), by_id)?
    };
    let smime_identity = resolved.identity();
    let mut message = resolved.message;
    let resolve_password =
        |email: &str| keychain::resolve_password(email).map(|(_source, password)| password);

    // P15 新模式：默认 human、--agent、--open（--json / --html 仍走旧兼容路径，
    // 其中 --html --json 必须保持旧 JSON 语义）。
    if !json && !html {
        return run_read_p15(
            &config,
            account,
            &store,
            &smime_identity,
            &resolve_password,
            force_fetch,
            agent,
            open,
            allow_remote,
            print_path,
        );
    }

    let fetch_outcome = fetch_for_read_mode(
        &store,
        account,
        &mut message,
        force_fetch,
        html,
        &resolve_password,
    )?;

    if let Some(warning) = &fetch_outcome.warning {
        eprintln!("eas-cli: warning: {warning}");
    }
    if let Some(warning) = &fetch_outcome.html_warning {
        eprintln!("eas-cli: warning: {warning}");
    }
    let smime_hint = read_service::smime_hint(&message);
    let smime_result = crate::smime::detect_smime(&message).map(|kind| {
        process_smime_for_message(
            &config,
            &store,
            account,
            &smime_identity,
            &message,
            &resolve_password,
        )
        .unwrap_or_else(|err| smime_service::SmimeOutcome {
            result: SmimeResult::error_result(kind, err.to_string()),
            fetched: false,
        })
        .result
    });
    if json {
        let output = ReadOutput {
            message: &message,
            fetched: fetch_outcome.fetched,
            truncated: fetch_outcome.truncated,
            fetch_warning: fetch_outcome.warning.as_deref(),
            html_fetched: fetch_outcome.html_fetched,
            html_truncated: fetch_outcome.html_truncated,
            html_fetch_warning: fetch_outcome.html_warning.as_deref(),
            html_fallback_used: fetch_outcome.html_fallback_used,
            smime_hint,
            smime: smime_result.as_ref(),
        };
        println!("{}", to_json(&output)?);
    } else if html {
        print!(
            "{}",
            format_html_message_detail(&message, smime_hint, smime_result.as_ref())
        );
    } else {
        print!(
            "{}",
            format_message_detail_with_smime(&message, smime_hint, smime_result.as_ref())
        );
    }
    Ok(())
}

struct MainP15Services<'a> {
    config: &'a config::AppConfig,
    account: &'a AccountConfig,
    resolve_credentials: &'a dyn Fn(&str) -> Result<String>,
    #[cfg(test)]
    transport_override: Option<&'a dyn CommandTransport>,
}

impl<'a> MainP15Services<'a> {
    fn new(
        config: &'a config::AppConfig,
        account: &'a AccountConfig,
        resolve_credentials: &'a dyn Fn(&str) -> Result<String>,
    ) -> Self {
        Self {
            config,
            account,
            resolve_credentials,
            #[cfg(test)]
            transport_override: None,
        }
    }

    #[cfg(test)]
    fn with_transport(
        config: &'a config::AppConfig,
        account: &'a AccountConfig,
        resolve_credentials: &'a dyn Fn(&str) -> Result<String>,
        transport: &'a dyn CommandTransport,
    ) -> Self {
        Self {
            config,
            account,
            resolve_credentials,
            transport_override: Some(transport),
        }
    }
}

impl read_modes::P15Services for MainP15Services<'_> {
    fn fetch_outer_html(
        &self,
        store: &Store,
        expected: &MessageIdentity,
        message: &mut StoredMessage,
        force_fetch: bool,
    ) -> Result<read_service::FetchOutcome> {
        let password = (self.resolve_credentials)(&self.account.email)?;
        #[cfg(test)]
        if let Some(transport) = self.transport_override {
            return read_service::ensure_p15_html_body(
                store,
                expected,
                transport,
                message,
                force_fetch,
            );
        }
        let transport = Transport::new(TransportConfig::from_account(self.account, &password));
        read_service::ensure_p15_html_body(store, expected, &transport, message, force_fetch)
    }

    fn load_smime_bytes(
        &self,
        store: &Store,
        expected: &MessageIdentity,
        message: &StoredMessage,
        kind: SmimeKind,
        mode: smime_service::SmimeLoadMode,
    ) -> Result<smime_service::SmimeBytes> {
        if mode == smime_service::SmimeLoadMode::LocalOnly
            || (mode == smime_service::SmimeLoadMode::LocalPreferred
                && smime_service::has_local_smime_candidate(message, kind))
        {
            return smime_service::load_smime_attachment_bytes(
                store,
                expected,
                None,
                message,
                kind,
                smime_service::SmimeLoadMode::LocalPreferred,
            );
        }
        let password = (self.resolve_credentials)(&self.account.email)?;
        #[cfg(test)]
        if let Some(transport) = self.transport_override {
            return smime_service::load_smime_attachment_bytes(
                store,
                expected,
                Some(transport),
                message,
                kind,
                mode,
            );
        }
        let transport = Transport::new(TransportConfig::from_account(self.account, &password));
        smime_service::load_smime_attachment_bytes(
            store,
            expected,
            Some(&transport),
            message,
            kind,
            mode,
        )
    }

    fn decrypt_encrypted(&self, bytes: &[u8], fetched: bool) -> smime_service::SmimeOutcome {
        smime_service::decrypt_encrypted_bytes(bytes, &self.config.smime, &SystemRunner, fetched)
    }

    fn verify_signed(
        &self,
        message: &StoredMessage,
        bytes: &[u8],
        fetched: bool,
    ) -> smime_service::SmimeOutcome {
        smime_service::verify_signed_bytes(
            message,
            bytes,
            &self.config.smime,
            &SystemRunner,
            fetched,
            crate::smime::MAX_MIME_TOTAL_BYTES,
        )
    }

    fn smime_error_result(
        &self,
        kind: SmimeKind,
        message: &StoredMessage,
        error: &str,
    ) -> SmimeResult {
        smime_service::smime_error_result(kind, message, &self.config.smime, error)
    }
}

#[allow(clippy::too_many_arguments)]
fn run_read_p15(
    config: &config::AppConfig,
    account: &AccountConfig,
    store: &Store,
    expected: &MessageIdentity,
    resolve_credentials: &dyn Fn(&str) -> Result<String>,
    force_fetch: bool,
    agent: bool,
    open: bool,
    allow_remote: bool,
    print_path: bool,
) -> Result<()> {
    let services = MainP15Services::new(config, account, resolve_credentials);
    let content = read_modes::load_p15_content(store, expected, force_fetch, &services)?;

    if open {
        let data_dir = store::schema::default_data_dir().ok_or_else(|| {
            Error::Config("cannot determine data directory for preview".to_string())
        })?;
        let transport_cell = std::cell::RefCell::new(None::<Transport>);
        let fetch_attachment = |attachment: &StoredAttachment| -> Result<Vec<u8>> {
            let mut cached = transport_cell.borrow_mut();
            if cached.is_none() {
                let password = resolve_credentials(&account.email)?;
                *cached = Some(Transport::new(TransportConfig::from_account(
                    account, &password,
                )));
            }
            attachments_service::load_draft_attachment_bytes(
                cached.as_ref().expect("transport initialized"),
                attachment,
            )
        };
        let fetch_ref: &dyn Fn(&StoredAttachment) -> Result<Vec<u8>> = &fetch_attachment;
        let preview = render::preview::generate_preview(&render::preview::PreviewRequest {
            content: &content,
            data_dir: &data_dir,
            account_email: &account.email,
            allow_remote,
            fetch_attachment: Some(fetch_ref),
            now: None,
        })?;
        for warning in &preview.warnings {
            eprintln!("eas-cli: warning: {warning}");
        }
        if print_path {
            println!("{}", preview.index_path.display());
            return Ok(());
        }
        match render::preview::system_launch(&preview.index_path) {
            Ok(()) => println!("opened: {}", preview.index_path.display()),
            Err(err) => {
                eprintln!("eas-cli: warning: failed to open browser: {err}");
                println!("preview: {}", preview.index_path.display());
            }
        }
        return Ok(());
    }

    if agent {
        let output = render::agent::render_agent_json(&content)?;
        println!("{output}");
    } else {
        let options = render::text::TextRenderOptions::from_env();
        print!("{}", render::text::render_text(&content, &options));
    }
    Ok(())
}

#[derive(Debug, Serialize)]
struct ShowOutput<'a> {
    seq: u32,
    id: i64,
    folder_id: i64,
    folder_name: &'a str,
    folder_server_id: &'a str,
    server_id: &'a str,
    received_at: Option<&'a str>,
    from_addr: Option<&'a str>,
    to_addrs: &'a [String],
    cc_addrs: &'a [String],
    subject: Option<&'a str>,
    read: bool,
    importance: u8,
    message_class: Option<&'a str>,
    body_state: &'a str,
    has_attachments: bool,
    smime: Option<&'a str>,
    smime_hint: Option<&'static str>,
    attachments: &'a [StoredAttachment],
}

/// 查看邮件元信息：只读本地 SQLite，不 Fetch、不联网、不取凭据、不输出正文。
#[allow(clippy::too_many_arguments)]
fn run_show(
    config_path: &Path,
    target: Option<&str>,
    by_id: bool,
    latest: bool,
    reverse: bool,
    folder: Option<&str>,
    json: bool,
) -> Result<()> {
    if let Some(target) = target {
        if !latest {
            validate_target_input(target, by_id)?;
        }
    }
    let config = config::load(config_path)?;
    let account = config.require_account()?;
    let store = open_store()?;
    let resolved = if latest {
        resolve_cli_latest(&store, account, folder, reverse)?
    } else {
        resolve_cli_target(&store, account, folder, target.unwrap_or_default(), by_id)?
    };
    let message = resolved.message;
    let folder = store.folder_by_id(message.folder_id)?.ok_or_else(|| {
        Error::Db(format!(
            "message {} references missing folder {}",
            message.id, message.folder_id
        ))
    })?;
    let seq = match resolved.seq {
        Some(seq) => seq,
        None => store
            .message_seq(message.folder_id, message.id)?
            .ok_or_else(|| Error::Db(format!("message {} has no sequence", message.id)))?,
    };
    let smime_status = message.smime.clone().or_else(|| {
        crate::smime::detect_smime(&message).map(|kind| match kind {
            SmimeKind::Encrypted => "encrypted".to_string(),
            SmimeKind::Signed => "signed".to_string(),
        })
    });
    let smime_hint = read_service::smime_hint(&message);
    let output = ShowOutput {
        seq,
        id: message.id,
        folder_id: folder.id,
        folder_name: &folder.name,
        folder_server_id: &folder.server_id,
        server_id: &message.server_id,
        received_at: message.received_at.as_deref(),
        from_addr: message.from_addr.as_deref(),
        to_addrs: &message.to_addrs,
        cc_addrs: &message.cc_addrs,
        subject: message.subject.as_deref(),
        read: message.read,
        importance: message.importance,
        message_class: message.message_class.as_deref(),
        body_state: &message.body_state,
        has_attachments: message.has_attachments,
        smime: smime_status.as_deref(),
        smime_hint,
        attachments: &message.attachments,
    };
    if json {
        println!("{}", to_json(&output)?);
    } else {
        print!("{}", format_show_output(&output));
    }
    Ok(())
}

fn format_show_output(output: &ShowOutput<'_>) -> String {
    let join_list = |items: &[String]| {
        if items.is_empty() {
            "-".to_string()
        } else {
            sanitize_cell(&items.join(", "))
        }
    };
    let mut out = String::new();
    out.push_str(&format!("seq: {}\n", output.seq));
    out.push_str(&format!("id: {}\n", output.id));
    out.push_str(&format!("server_id: {}\n", sanitize_cell(output.server_id)));
    out.push_str(&format!("folder_id: {}\n", output.folder_id));
    out.push_str(&format!(
        "folder_name: {}\n",
        sanitize_cell(output.folder_name)
    ));
    out.push_str(&format!(
        "folder_server_id: {}\n",
        sanitize_cell(output.folder_server_id)
    ));
    out.push_str(&format!(
        "received_at: {}\n",
        sanitize_cell(output.received_at.unwrap_or("-"))
    ));
    out.push_str(&format!(
        "from_addr: {}\n",
        sanitize_cell(output.from_addr.unwrap_or("-"))
    ));
    out.push_str(&format!("to_addrs: {}\n", join_list(output.to_addrs)));
    out.push_str(&format!("cc_addrs: {}\n", join_list(output.cc_addrs)));
    out.push_str(&format!(
        "subject: {}\n",
        sanitize_cell(output.subject.unwrap_or("(no subject)"))
    ));
    out.push_str(&format!("read: {}\n", output.read));
    out.push_str(&format!("importance: {}\n", output.importance));
    out.push_str(&format!(
        "message_class: {}\n",
        sanitize_cell(output.message_class.unwrap_or("-"))
    ));
    out.push_str(&format!(
        "body_state: {}\n",
        sanitize_cell(output.body_state)
    ));
    out.push_str(&format!("has_attachments: {}\n", output.has_attachments));
    out.push_str(&format!(
        "smime: {}\n",
        sanitize_cell(output.smime.unwrap_or("-"))
    ));
    if let Some(hint) = output.smime_hint {
        out.push_str(&format!("smime_hint: {}\n", sanitize_cell(hint)));
    }
    if output.attachments.is_empty() {
        out.push_str("attachments: -\n");
    } else {
        out.push_str(&format!("attachments: {}\n", output.attachments.len()));
        for attachment in output.attachments {
            out.push_str(&format!(
                "  - id={} display_name={} file_reference={} size={} is_inline={} content_id={} local_path={}\n",
                attachment.id,
                sanitize_cell(attachment.display_name.as_deref().unwrap_or("-")),
                sanitize_cell(&attachment.file_reference),
                attachment
                    .size
                    .map(|size| size.to_string())
                    .unwrap_or_else(|| "-".to_string()),
                attachment.is_inline,
                sanitize_cell(attachment.content_id.as_deref().unwrap_or("-")),
                sanitize_cell(attachment.local_path.as_deref().unwrap_or("-")),
            ));
        }
    }
    out
}

struct UnavailableTransport;

impl CommandTransport for UnavailableTransport {
    fn post(&self, _cmd: &str, _body: &[u8], _idempotent: bool) -> Result<Vec<u8>> {
        Err(Error::Auth(
            "credentials are not available to fetch the S/MIME attachment".to_string(),
        ))
    }
}

/// 走 S/MIME 解密/验签管线：本地已有可读 S/MIME 附件时不解析凭据、不联网；
/// 否则才解析凭据并通过 Transport Fetch 附件。失败结果放在 `SmimeOutcome.result.error`。
fn process_smime_for_message(
    config: &config::AppConfig,
    store: &Store,
    account: &AccountConfig,
    expected: &MessageIdentity,
    message: &StoredMessage,
    resolve_credentials: &dyn Fn(&str) -> Result<String>,
) -> Result<smime_service::SmimeOutcome> {
    let current = read_service::require_message_exact(store, expected)?;
    if message.id != expected.message_id
        || message.folder_id != expected.folder_id
        || message.server_id != expected.server_id
    {
        return Err(Error::Config(format!(
            "message {} no longer exists or has changed locally; run `eas-cli sync` and retry",
            expected.message_id
        )));
    }
    let kind = crate::smime::detect_smime(&current).ok_or_else(|| {
        Error::InvalidInput(format!(
            "message {} ({}) is not an S/MIME message",
            current.id, current.server_id
        ))
    })?;
    let runner = SystemRunner;
    if smime_service::has_local_smime_attachment(&current) {
        return smime_service::decrypt_message(
            store,
            expected,
            &UnavailableTransport,
            &current,
            &config.smime,
            &runner,
        );
    }
    match resolve_credentials(&account.email) {
        Ok(password) => {
            let transport = Transport::new(TransportConfig::from_account(account, &password));
            smime_service::decrypt_message(
                store,
                expected,
                &transport,
                &current,
                &config.smime,
                &runner,
            )
        }
        Err(err) => Ok(smime_service::SmimeOutcome {
            result: SmimeResult {
                kind,
                status: SmimeStatus::Unverified,
                backend: if kind == SmimeKind::Signed {
                    Some(crate::smime::verify_backend(&config.smime))
                } else {
                    None
                },
                signer: None,
                body_text: if kind == SmimeKind::Signed {
                    current.body_text.clone()
                } else {
                    None
                },
                warning: None,
                error: Some(format!(
                    "cannot fetch S/MIME attachment for {}: failed to resolve credentials: {err}",
                    account.email
                )),
                body_authoritative: false,
                inner: None,
            },
            fetched: false,
        }),
    }
}

fn run_smime_show(
    config_path: &Path,
    target: &str,
    by_id: bool,
    folder: Option<&str>,
    json: bool,
) -> Result<()> {
    validate_target_input(target, by_id)?;
    let config = config::load(config_path)?;
    let account = config.require_account()?;
    let store = open_store()?;
    let resolved = resolve_cli_target(&store, account, folder, target, by_id)?;
    let smime_identity = resolved.identity();
    let mut message = resolved.message;
    let kind = crate::smime::detect_smime(&message).ok_or_else(|| {
        Error::InvalidInput(format!(
            "message {} ({}) is not an S/MIME message",
            message.id, message.server_id
        ))
    })?;
    let resolve_password =
        |email: &str| keychain::resolve_password(email).map(|(_source, password)| password);
    let fetch_outcome = fetch_for_read(&store, account, &mut message, false, &resolve_password)?;
    if let Some(warning) = &fetch_outcome.warning {
        eprintln!("eas-cli: warning: {warning}");
    }
    let outcome = match process_smime_for_message(
        &config,
        &store,
        account,
        &smime_identity,
        &message,
        &resolve_password,
    ) {
        Ok(outcome) => outcome,
        Err(err) => smime_service::SmimeOutcome {
            result: SmimeResult::error_result(kind, err.to_string()),
            fetched: false,
        },
    };
    if json {
        let output = SmimeShowOutput {
            message: SmimeMessageSummary::from_message(&message),
            smime: &outcome.result,
            fetched: fetch_outcome.fetched || outcome.fetched,
            fetch_warning: fetch_outcome.warning.as_deref(),
        };
        println!("{}", to_json(&output)?);
    } else {
        print!(
            "{}",
            format_message_detail_with_smime(&message, None, Some(&outcome.result))
        );
    }
    Ok(())
}

fn run_attachments(
    config_path: &Path,
    target: &str,
    by_id: bool,
    folder: Option<&str>,
    json: bool,
) -> Result<()> {
    validate_target_input(target, by_id)?;
    let config = config::load(config_path)?;
    let account = config.require_account()?;
    let store = open_store()?;
    let resolved = resolve_cli_target(&store, account, folder, target, by_id)?;
    let identity = resolved.identity();
    let list = attachments_service::list_attachments(&store, &identity)?;

    if json {
        println!("{}", to_json(&list.attachments)?);
    } else {
        print!("{}", format_attachment_table(&list.attachments));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn run_download(
    config_path: &Path,
    target: &str,
    by_id: bool,
    folder: Option<&str>,
    attach_id: &str,
    out_path: Option<&Path>,
    json: bool,
) -> Result<()> {
    validate_target_input(target, by_id)?;
    let config = config::load(config_path)?;
    let account = config.require_account()?;
    let store = open_store()?;
    let resolved = resolve_cli_target(&store, account, folder, target, by_id)?;
    let identity = resolved.identity();
    let (_source, password) = keychain::resolve_password(&account.email)?;
    let attachments_dir = store::default_attachments_dir()
        .ok_or_else(|| missing_directory_error("attachments directory"))?;
    let transport = Transport::new(TransportConfig::from_account(account, &password));
    let outcome = attachments_service::download_attachment(
        &transport,
        &store,
        &identity,
        attach_id,
        out_path,
        &attachments_dir,
    )?;

    if json {
        let output = DownloadOutput {
            path: &outcome.path,
            bytes: outcome.bytes,
            size_mismatch: outcome.size_mismatch,
            warning: outcome.warning.as_deref(),
            attachment: &outcome.attachment,
        };
        println!("{}", to_json(&output)?);
    } else {
        print!("{}", format_download_outcome(&outcome));
    }
    Ok(())
}

#[derive(Debug, Serialize)]
struct ExportOutput<'a> {
    id: i64,
    folder_id: i64,
    folder_server_id: &'a str,
    server_id: &'a str,
    subject: Option<&'a str>,
    path: &'a str,
    bytes: usize,
    body_type: u8,
    truncated: bool,
}

impl<'a> ExportOutput<'a> {
    fn from_outcome(outcome: &'a eml_service::ExportOutcome, path: &'a str) -> Self {
        Self {
            id: outcome.id,
            folder_id: outcome.folder_id,
            folder_server_id: &outcome.folder_server_id,
            server_id: &outcome.server_id,
            subject: outcome.subject.as_deref(),
            path,
            bytes: outcome.bytes,
            body_type: outcome.body_type,
            truncated: outcome.truncated,
        }
    }
}

fn render_export_output(outcome: &eml_service::ExportOutcome, json: bool) -> Result<String> {
    let path = outcome.path.to_str().ok_or_else(|| {
        Error::Config(format!(
            "export path is not valid UTF-8: {}",
            outcome.path.display()
        ))
    })?;
    if json {
        let output = ExportOutput::from_outcome(outcome, path);
        Ok(format!("{}\n", to_json(&output)?))
    } else {
        Ok(format!(
            "Exported {} bytes to {}\n",
            outcome.bytes,
            outcome.path.display()
        ))
    }
}

fn run_export(
    config_path: &Path,
    target: &str,
    by_id: bool,
    folder: Option<&str>,
    out_path: Option<&Path>,
    json: bool,
) -> Result<()> {
    validate_target_input(target, by_id)?;
    let config = config::load(config_path)?;
    let account = config.require_account()?;
    let store = open_store()?;
    let local = local_account(&store, account)?;
    let data_dir = store::schema::default_data_dir()
        .ok_or_else(|| missing_directory_error("data directory"))?;
    let prepared =
        eml_service::prepare_export(&store, &local, folder, target, by_id, out_path, &data_dir)?;
    let (_source, password) = keychain::resolve_password(&account.email)?;
    let transport = Transport::new(TransportConfig::from_account(account, &password));
    let outcome = eml_service::export_eml(&transport, &store, prepared)?;
    print!("{}", render_export_output(&outcome, json)?);
    Ok(())
}

fn run_mark(
    config_path: &Path,
    target: &str,
    by_id: bool,
    folder: Option<&str>,
    read: bool,
    json: bool,
) -> Result<()> {
    validate_target_input(target, by_id)?;
    let config = config::load(config_path)?;
    let account = config.require_account()?;
    let store = open_store()?;
    let resolved = resolve_cli_target(&store, account, folder, target, by_id)?;
    let identity = resolved.identity();
    // 先做本地校验（消息身份 / 本地 SyncKey / 请求编码），再解析凭据，避免白问密码。
    let prepared = mutate_service::prepare_mark(&store, &identity, read)?;
    let (_source, password) = keychain::resolve_password(&account.email)?;
    let transport = Transport::new(TransportConfig::from_account(account, &password));
    let outcome = mutate_service::execute_mark(&transport, &store, prepared)?;
    if json {
        let output = MarkOutput::from_outcome(&outcome);
        println!("{}", to_json(&output)?);
    } else {
        print!("{}", format_mark_outcome(&outcome));
    }
    Ok(())
}

fn run_move(
    config_path: &Path,
    target: &str,
    by_id: bool,
    folder: Option<&str>,
    destination: &str,
    json: bool,
) -> Result<()> {
    validate_target_input(target, by_id)?;
    let config = config::load(config_path)?;
    let account = config.require_account()?;
    let store = open_store()?;
    let resolved = resolve_cli_target(&store, account, folder, target, by_id)?;
    let identity = resolved.identity();
    // 先做本地校验（消息身份 / 目标文件夹 / 请求编码），再解析凭据。
    let prepared = mutate_service::prepare_move(&store, &identity, destination)?;
    let (_source, password) = keychain::resolve_password(&account.email)?;
    let transport = Transport::new(TransportConfig::from_account(account, &password));
    let outcome = mutate_service::execute_move(&transport, &store, prepared)?;
    if json {
        let output = MoveOutput::from_outcome(&outcome);
        println!("{}", to_json(&output)?);
    } else {
        print!("{}", format_move_outcome(&outcome));
    }
    Ok(())
}

fn run_delete(
    config_path: &Path,
    target: &str,
    by_id: bool,
    folder: Option<&str>,
    permanent: bool,
    json: bool,
) -> Result<()> {
    validate_target_input(target, by_id)?;
    let config = config::load(config_path)?;
    let account = config.require_account()?;
    let store = open_store()?;
    let resolved = resolve_cli_target(&store, account, folder, target, by_id)?;
    let identity = resolved.identity();
    // 先做本地校验（消息身份 / 本地 SyncKey / 请求编码），再解析凭据。
    let prepared = mutate_service::prepare_delete(&store, &identity, permanent)?;
    let (_source, password) = keychain::resolve_password(&account.email)?;
    let transport = Transport::new(TransportConfig::from_account(account, &password));
    let outcome = mutate_service::execute_delete(&transport, &store, prepared)?;
    if json {
        let output = DeleteOutput::from_outcome(&outcome);
        println!("{}", to_json(&output)?);
    } else {
        print!("{}", format_delete_outcome(&outcome));
    }
    Ok(())
}

#[derive(Debug, Serialize)]
struct MarkOutput<'a> {
    operation: &'static str,
    message_id: i64,
    server_id: &'a str,
    read: bool,
    sync_key: Option<&'a str>,
    item_status: u8,
}

impl<'a> MarkOutput<'a> {
    fn from_outcome(outcome: &'a mutate_service::MarkOutcome) -> Self {
        Self {
            operation: "mark",
            message_id: outcome.message.id,
            server_id: &outcome.message.server_id,
            read: outcome.read,
            sync_key: outcome.sync_key.as_deref(),
            item_status: outcome.item_status,
        }
    }
}

#[derive(Debug, Serialize)]
struct MoveOutput<'a> {
    operation: &'static str,
    message_id: i64,
    server_id: &'a str,
    src_folder: &'a str,
    src_folder_server_id: &'a str,
    dest_folder: &'a str,
    dest_folder_id: i64,
    dest_folder_server_id: &'a str,
    dst_server_id: &'a str,
    local_update: &'static str,
    kept_message_id: Option<i64>,
}

impl<'a> MoveOutput<'a> {
    fn from_outcome(outcome: &'a mutate_service::MoveMessageOutcome) -> Self {
        let (local_update, kept_message_id) = relocate_local_update_detail(&outcome.local_update);
        Self {
            operation: "move",
            message_id: outcome.message_id,
            server_id: &outcome.src_msg_id,
            src_folder: &outcome.src_folder.name,
            src_folder_server_id: &outcome.src_folder.server_id,
            dest_folder: &outcome.dest_folder.name,
            dest_folder_id: outcome.dest_folder.id,
            dest_folder_server_id: &outcome.dest_folder.server_id,
            dst_server_id: &outcome.dst_msg_id,
            local_update,
            kept_message_id,
        }
    }
}

#[derive(Debug, Serialize)]
struct DeleteOutput<'a> {
    operation: &'static str,
    message_id: i64,
    server_id: &'a str,
    permanent: bool,
    new_server_id: Option<&'a str>,
    local_update: &'static str,
    local_message_id: Option<i64>,
    sync_key: Option<&'a str>,
    item_status: u8,
}

impl<'a> DeleteOutput<'a> {
    fn from_outcome(outcome: &'a mutate_service::DeleteOutcome) -> Self {
        let (local_update, local_message_id) = delete_local_update_detail(&outcome.local_update);
        Self {
            operation: "delete",
            message_id: outcome.message.id,
            server_id: &outcome.message.server_id,
            permanent: outcome.permanent,
            new_server_id: outcome.new_server_id.as_deref(),
            local_update,
            local_message_id,
            sync_key: outcome.sync_key.as_deref(),
            item_status: outcome.item_status,
        }
    }
}

fn relocate_local_update_detail(
    outcome: &crate::store::RelocateOutcome,
) -> (&'static str, Option<i64>) {
    match outcome {
        crate::store::RelocateOutcome::Moved => ("moved", None),
        crate::store::RelocateOutcome::Merged { target_message_id } => {
            ("merged", Some(*target_message_id))
        }
    }
}

fn delete_local_update_detail(
    update: &mutate_service::DeleteLocalUpdate,
) -> (&'static str, Option<i64>) {
    match update {
        mutate_service::DeleteLocalUpdate::Relocated { message_id, .. } => {
            ("relocated", Some(*message_id))
        }
        mutate_service::DeleteLocalUpdate::Merged { kept_message_id } => {
            ("merged", Some(*kept_message_id))
        }
        mutate_service::DeleteLocalUpdate::Deleted => ("deleted", None),
    }
}

fn format_mark_outcome(outcome: &mutate_service::MarkOutcome) -> String {
    let state = if outcome.read { "read" } else { "unread" };
    let mut line = format!(
        "marked message {} ({}) as {state}",
        outcome.message.id,
        sanitize_cell(&outcome.message.server_id)
    );
    if let Some(key) = &outcome.sync_key {
        line.push_str(&format!(", sync_key={}", sanitize_cell(key)));
    }
    line.push('\n');
    line
}

fn format_move_outcome(outcome: &mutate_service::MoveMessageOutcome) -> String {
    let (label, kept_message_id) = relocate_local_update_detail(&outcome.local_update);
    let mut line = format!(
        "moved message {} ({}) to {} [server_id={}], dst_server_id={}, local {label}",
        outcome.message_id,
        sanitize_cell(&outcome.src_msg_id),
        sanitize_cell(&outcome.dest_folder.name),
        sanitize_cell(&outcome.dest_folder.server_id),
        sanitize_cell(&outcome.dst_msg_id)
    );
    if let Some(kept) = kept_message_id {
        line.push_str(&format!(" (message {kept})"));
    }
    line.push('\n');
    line
}

fn format_delete_outcome(outcome: &mutate_service::DeleteOutcome) -> String {
    let (label, local_message_id) = delete_local_update_detail(&outcome.local_update);
    let scope = if outcome.permanent {
        "permanently"
    } else {
        "to deleted items"
    };
    let mut line = format!(
        "deleted message {} ({}) {scope}",
        outcome.message.id,
        sanitize_cell(&outcome.message.server_id)
    );
    if let Some(new_id) = &outcome.new_server_id {
        line.push_str(&format!(", new_server_id={}", sanitize_cell(new_id)));
    }
    line.push_str(&format!(", local {label}"));
    if let Some(id) = local_message_id {
        line.push_str(&format!(" (message {id})"));
    }
    if let Some(key) = &outcome.sync_key {
        line.push_str(&format!(", sync_key={}", sanitize_cell(key)));
    }
    line.push('\n');
    line
}

#[derive(Debug, Serialize)]
struct DownloadOutput<'a> {
    path: &'a str,
    bytes: usize,
    size_mismatch: bool,
    warning: Option<&'a str>,
    #[serde(flatten)]
    attachment: &'a StoredAttachment,
}

/// `send` 子命令的参数集合（从 clap 提取，便于 `--dry-run` 等路径单测）。
#[derive(Debug, Default)]
struct SendInput {
    to: Option<Vec<String>>,
    cc: Option<Vec<String>>,
    bcc: Vec<String>,
    subject: Option<String>,
    reply_to: Option<String>,
    all: bool,
    no_quote: bool,
    body: Option<String>,
    body_file: Option<PathBuf>,
    html: bool,
    attach: Vec<PathBuf>,
    dry_run: bool,
    no_save_sent: bool,
    sign: bool,
    encrypt: bool,
    pfx: Option<PathBuf>,
    pfx_pass_stdin: bool,
    eml: Option<PathBuf>,
    fix_from: bool,
}

/// `reply` 子命令参数集合。
#[derive(Debug, Default)]
struct ReplyInput {
    target: String,
    by_id: bool,
    folder: Option<String>,
    body: Option<String>,
    body_file: Option<PathBuf>,
    html: bool,
    attach: Vec<PathBuf>,
    bcc: Vec<String>,
    all: bool,
    no_quote: bool,
    dry_run: bool,
    no_save_sent: bool,
    sign: bool,
    encrypt: bool,
    pfx: Option<PathBuf>,
    pfx_pass_stdin: bool,
}

/// 回复相关输出字段（固定 7 个；仅回复命令 / --reply-to / reply-origin 草稿输出）。
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
struct ReplyOutputFields {
    reply_to_id: Option<i64>,
    original_server_id: Option<String>,
    original_message_id: Option<String>,
    in_reply_to: Option<String>,
    references: Vec<String>,
    threading_unavailable: bool,
    warnings: Vec<String>,
}

impl ReplyOutputFields {
    fn from_context(ctx: &reply_service::ReplyContext, warnings: Vec<String>) -> Self {
        Self {
            reply_to_id: Some(ctx.reply_to_id),
            original_server_id: Some(ctx.original_server_id.clone()),
            original_message_id: ctx.original_message_id.clone(),
            in_reply_to: ctx.in_reply_to.clone(),
            references: ctx.references.clone(),
            threading_unavailable: ctx.threading_unavailable,
            warnings,
        }
    }

    fn from_draft(
        in_reply_to: Option<&str>,
        references: &[String],
        warning: Option<&str>,
    ) -> Option<Self> {
        if in_reply_to.is_none() && references.is_empty() {
            return None;
        }
        Some(Self {
            reply_to_id: None,
            original_server_id: None,
            original_message_id: None,
            in_reply_to: in_reply_to.map(str::to_string),
            references: references.to_vec(),
            threading_unavailable: false,
            warnings: warning
                .map(|value| vec![value.to_string()])
                .unwrap_or_default(),
        })
    }
}

/// dry-run 下禁止任何网络/凭据访问的占位 transport。
struct NeverTransport;

impl CommandTransport for NeverTransport {
    fn post(&self, _cmd: &str, _body: &[u8], _idempotent: bool) -> Result<Vec<u8>> {
        Err(Error::Config(
            "internal error: network transport must not be used in dry-run".to_string(),
        ))
    }
}

impl RawMailTransport for NeverTransport {
    fn send_mail(&self, _raw_mime: &[u8], _save_in_sent_items: bool) -> Result<()> {
        Err(Error::Config(
            "internal error: network transport must not be used in dry-run".to_string(),
        ))
    }
}

/// 首次实际使用网络时才解析 Keychain 凭据并创建 [`Transport`] 的懒加载包装。
///
/// 用于 `reply` / `send --reply-to` / `draft new --reply-to`：本地校验（显式地址、
/// 收件人、附件、MIME）失败时不会触碰凭据库；dry-run 使用 [`NeverTransport`]。
struct LazyTransport<'a> {
    account: &'a AccountConfig,
    transport: std::cell::RefCell<Option<Transport>>,
}

impl<'a> LazyTransport<'a> {
    fn new(account: &'a AccountConfig) -> Self {
        Self {
            account,
            transport: std::cell::RefCell::new(None),
        }
    }

    fn with<R>(&self, f: impl FnOnce(&Transport) -> Result<R>) -> Result<R> {
        if self.transport.borrow().is_none() {
            let (_source, password) = keychain::resolve_password(&self.account.email)?;
            let transport = Transport::new(TransportConfig::from_account(self.account, &password));
            *self.transport.borrow_mut() = Some(transport);
        }
        let borrow = self.transport.borrow();
        let transport = borrow.as_ref().expect("transport initialized above");
        f(transport)
    }
}

impl CommandTransport for LazyTransport<'_> {
    fn post(&self, cmd: &str, body: &[u8], idempotent: bool) -> Result<Vec<u8>> {
        self.with(|transport| Transport::post(transport, cmd, body, idempotent))
    }

    fn post_without_response_snippet(
        &self,
        cmd: &str,
        body: &[u8],
        idempotent: bool,
    ) -> Result<Vec<u8>> {
        self.with(|transport| {
            Transport::post_without_response_snippet(transport, cmd, body, idempotent)
        })
    }

    fn post_limited(
        &self,
        cmd: &str,
        body: &[u8],
        idempotent: bool,
        max_response_bytes: usize,
    ) -> Result<Vec<u8>> {
        self.with(|transport| {
            Transport::post_limited(transport, cmd, body, idempotent, max_response_bytes)
        })
    }
}

impl RawMailTransport for LazyTransport<'_> {
    fn send_mail(&self, raw_mime: &[u8], save_in_sent_items: bool) -> Result<()> {
        self.with(|transport| Transport::send_mail(transport, raw_mime, save_in_sent_items))
    }
}

fn validate_send_pfx_flags(
    dry_run: bool,
    pfx_pass_stdin: bool,
    uses_pfx_identity: bool,
) -> Result<()> {
    if pfx_pass_stdin {
        if dry_run {
            return Err(Error::Config(
                "--pfx-pass-stdin cannot be used with --dry-run (dry-run does not read PKCS#12 passwords)".to_string(),
            ));
        }
        if !uses_pfx_identity {
            return Err(Error::Config(
                "--pfx-pass-stdin requires S/MIME signing or encryption with a PKCS#12 identity (--pfx or [smime] pfx_path)".to_string(),
            ));
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn send_prepared_with_mode(
    store: Option<&Store>,
    mode: SignMode,
    smime_config: &crate::config::SmimeConfig,
    pfx_pass_override: Option<&str>,
    dry_run: bool,
    no_save_sent: bool,
    params: &send_service::SendParams,
    command_transport: &dyn CommandTransport,
    raw_transport: &dyn RawMailTransport,
) -> Result<SendOutput> {
    if dry_run {
        let prepared = if mode == SignMode::Plain {
            send_service::dry_run(params)?
        } else {
            send_service::dry_run_secure(params, mode)?
        };
        return Ok(send_output_from_prepared(&prepared, false, true, mode));
    }
    if mode == SignMode::Plain {
        let prepared = send_service::send_message(raw_transport, params, !no_save_sent)?;
        Ok(send_output_from_prepared(&prepared, true, false, mode))
    } else {
        let store = store.ok_or_else(|| {
            Error::Config("internal error: S/MIME send requires local store".to_string())
        })?;
        let runner = SystemRunner;
        let now = chrono::Utc::now();
        let prepared = send_service::send_secure_message(
            command_transport,
            raw_transport,
            store,
            &runner,
            params,
            mode,
            smime_config,
            pfx_pass_override,
            now,
            !no_save_sent,
        )?;
        Ok(send_output_from_prepared(&prepared, true, false, mode))
    }
}

#[derive(Debug, Serialize)]
struct MimeHeader {
    name: String,
    value: String,
}

#[derive(Debug, Serialize)]
struct SendOutput {
    sent: bool,
    dry_run: bool,
    to: Vec<String>,
    cc: Vec<String>,
    bcc_count: usize,
    subject: String,
    attachments: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    headers: Option<Vec<MimeHeader>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mime_bytes: Option<usize>,
    #[serde(flatten)]
    reply: Option<ReplyOutputFields>,
    #[serde(flatten)]
    eml: Option<EmlSendOutputFields>,
}

/// `send --eml` 额外输出字段（普通 `send` 不输出）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct EmlSendOutputFields {
    from_corrected: bool,
    from_original: Option<String>,
    from_final: String,
    /// S/MIME 不透明信封或无法可靠解析 multipart 时为 true（`attachments` 未知）。
    #[serde(skip_serializing_if = "Option::is_none")]
    attachments_unknown: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    warning: Option<String>,
}

const EML_SEND_SERVER_WARNING: &str = "EAS server behavior (13a): Message-ID is always rewritten and missing Date is filled with current time; resending the same original Message-ID may be silently dropped; Bcc headers are stripped on delivery and Bcc delivery independence is unverified; original DKIM-Signature headers are kept but not guaranteed valid after rewriting; large messages can take minutes; HTTP 200 does not confirm delivery.";

fn run_send(config_path: &Path, input: SendInput, json: bool) -> Result<()> {
    let text = execute_send(config_path, &input, json)?;
    print!("{text}");
    Ok(())
}

fn run_reply(config_path: &Path, input: ReplyInput, json: bool) -> Result<()> {
    let text = execute_reply(config_path, &input, json)?;
    print!("{text}");
    Ok(())
}

/// 解析 stdin 上的 PKCS#12 密码（一行）；空行或 EOF 报错且不打印密码。
fn read_pfx_pass_stdin() -> Result<String> {
    let value = read_password_stdin()?;
    if value.is_empty() {
        return Err(Error::Config(
            "empty PKCS#12 password received on stdin".to_string(),
        ));
    }
    Ok(value)
}

/// 执行发信（返回将打印到 stdout 的文本）：
/// - `--dry-run`：只构造 MIME、打印头/摘要，不解析密码、不创建 transport、不联网、
///   不查证书、不读 pfx；S/MIME 模式打印计划模式与外层头摘要（Bcc 仅数量）；
/// - 否则解析凭据、创建 [`Transport`] 并通过 `SendMail` 发送（不自动重试）；
///   S/MIME 模式按 [`send_service::send_secure_message`] 查证书/签名/加密后发送。
struct ReplySendRequest<'a> {
    store: &'a Store,
    account: &'a AccountConfig,
    local_id: i64,
    message: &'a StoredMessage,
    dry_run: bool,
    no_save_sent: bool,
    mode: SignMode,
    smime_config: &'a crate::config::SmimeConfig,
    pfx_pass_stdin: bool,
    html: bool,
    attach: &'a [PathBuf],
    all: bool,
    no_quote: bool,
    user_body: Option<String>,
    subject_override: Option<String>,
    to_override: Option<Vec<String>>,
    cc_override: Option<Vec<String>>,
    bcc: Vec<String>,
}

fn reply_send_request(req: &ReplySendRequest<'_>, json: bool) -> Result<String> {
    let lazy = if req.dry_run {
        None
    } else {
        Some(LazyTransport::new(req.account))
    };
    let never = NeverTransport;
    let command: &dyn CommandTransport = match &lazy {
        Some(transport) => transport,
        None => &never,
    };
    let raw: &dyn RawMailTransport = match &lazy {
        Some(transport) => transport,
        None => &never,
    };
    reply_send_request_with_transport(req, command, raw, json)
}

fn reply_send_request_with_transport(
    req: &ReplySendRequest<'_>,
    command: &dyn CommandTransport,
    raw: &dyn RawMailTransport,
    json: bool,
) -> Result<String> {
    let ctx =
        reply_service::build_context(req.store, command, req.local_id, req.message, req.dry_run)?;
    let recipients = reply_service::derive_recipients(
        &ctx,
        &req.account.email,
        req.all,
        req.to_override.clone(),
        req.cc_override.clone(),
        false,
        !req.bcc.is_empty(),
    )?;
    let quote =
        reply_service::quote_body_for_reply(req.store, command, &ctx, req.dry_run, req.no_quote)?;
    let composed = reply_service::compose_reply_body(
        req.user_body.as_deref(),
        quote.body.as_deref(),
        req.html,
        req.no_quote,
        ctx.original_received_at.as_deref(),
        ctx.resolved_from.as_deref(),
    );
    if composed.is_empty() {
        return Err(Error::InvalidInput(
            "message body is empty; provide --body/--body-file or allow quoting the original"
                .to_string(),
        ));
    }
    let subject = req
        .subject_override
        .clone()
        .unwrap_or_else(|| reply_service::reply_subject(ctx.original_subject.as_deref()));
    let warnings = reply_service::combine_warnings(&[
        ctx.warnings.clone(),
        recipients.warnings.clone(),
        quote.warnings.clone(),
    ]);
    let params = send_service::SendParams {
        from: req.account.email.clone(),
        to: recipients.to,
        cc: recipients.cc,
        bcc: req.bcc.clone(),
        subject,
        body: composed,
        html: req.html,
        attachments: req.attach.to_vec(),
        in_reply_to: ctx.in_reply_to.clone(),
        references: ctx.references.clone(),
    };
    let pfx_pass = if req.pfx_pass_stdin {
        Some(read_pfx_pass_stdin()?)
    } else {
        None
    };
    let mut output = send_prepared_with_mode(
        Some(req.store),
        req.mode,
        req.smime_config,
        pfx_pass.as_deref(),
        req.dry_run,
        req.no_save_sent,
        &params,
        command,
        raw,
    )?;
    output.reply = Some(ReplyOutputFields::from_context(&ctx, warnings));
    render_send_output(&output, json)
}

fn validate_no_quote_body(no_quote: bool, user_body: Option<&str>) -> Result<()> {
    if no_quote && user_body.is_none() {
        return Err(Error::InvalidInput(
            "--no-quote requires a non-empty --body or --body-file".to_string(),
        ));
    }
    Ok(())
}

fn execute_reply(config_path: &Path, input: &ReplyInput, json: bool) -> Result<String> {
    validate_target_input(&input.target, input.by_id)?;
    if input.pfx_pass_stdin && input.body_file.as_deref() == Some(Path::new("-")) {
        return Err(Error::InvalidInput(
            "--pfx-pass-stdin cannot be combined with --body-file - (both read stdin)".to_string(),
        ));
    }
    let bcc = reply_service::parse_explicit_addresses("--bcc", &input.bcc)?;
    let config = config::load(config_path)?;
    let account = config.require_account()?;
    let user_body = resolve_optional_body_text(input.body.as_deref(), input.body_file.as_deref())?;
    validate_no_quote_body(input.no_quote, user_body.as_deref())?;
    let mode = send_service::resolve_send_mode(input.sign, input.encrypt, &config.smime);
    let mut smime_config = config.smime.clone();
    if let Some(pfx) = &input.pfx {
        smime_config.pfx_path = Some(pfx.clone());
    }
    let uses_pfx_identity =
        (mode.needs_sign() || mode.needs_encrypt()) && smime_config.pfx_path.is_some();
    validate_send_pfx_flags(input.dry_run, input.pfx_pass_stdin, uses_pfx_identity)?;

    let store = open_store()?;
    let local = local_account(&store, account)?;
    let resolved = resolve_cli_target(
        &store,
        account,
        input.folder.as_deref(),
        &input.target,
        input.by_id,
    )?;
    reply_service::reject_draft_origin(&store, &resolved.message)?;
    let request = ReplySendRequest {
        store: &store,
        account,
        local_id: local.id,
        message: &resolved.message,
        dry_run: input.dry_run,
        no_save_sent: input.no_save_sent,
        mode,
        smime_config: &smime_config,
        pfx_pass_stdin: input.pfx_pass_stdin,
        html: input.html,
        attach: &input.attach,
        all: input.all,
        no_quote: input.no_quote,
        user_body,
        subject_override: None,
        to_override: None,
        cc_override: None,
        bcc,
    };
    reply_send_request(&request, json)
}

struct EmlSendRequest<'a> {
    account: &'a AccountConfig,
    prepared: &'a eml_import::PreparedRawEml,
    recipients: &'a eml_import::RawRecipients,
    subject: &'a str,
    dry_run: bool,
    no_save_sent: bool,
}

fn eml_send_request(req: &EmlSendRequest<'_>, json: bool) -> Result<String> {
    if req.dry_run {
        let never = NeverTransport;
        eml_send_request_with_transport(req, &never, json)
    } else {
        let lazy = LazyTransport::new(req.account);
        eml_send_request_with_transport(req, &lazy, json)
    }
}

fn eml_send_request_with_transport(
    req: &EmlSendRequest<'_>,
    transport: &dyn RawMailTransport,
    json: bool,
) -> Result<String> {
    let metadata = eml_import::inspect_raw_mime(&req.prepared.mime)?;
    let attachments = metadata.attachments;
    let attachments_unknown = metadata.attachments_unknown.then_some(true);
    let eml_fields = EmlSendOutputFields {
        from_corrected: req.prepared.from_corrected,
        from_original: req.prepared.from_original.clone(),
        from_final: req.prepared.from_final.clone(),
        attachments_unknown,
        warning: Some(EML_SEND_SERVER_WARNING.to_string()),
    };
    let bcc_count = req.recipients.bcc.len();
    if req.dry_run {
        let headers = crate::mime::parse_headers(&req.prepared.mime)
            .into_iter()
            .map(|(name, value)| {
                let value = if name.eq_ignore_ascii_case("Bcc") {
                    format!("({bcc_count} recipients)")
                } else {
                    value
                };
                MimeHeader { name, value }
            })
            .collect();
        let output = SendOutput {
            sent: false,
            dry_run: true,
            to: req.recipients.to.clone(),
            cc: req.recipients.cc.clone(),
            bcc_count,
            subject: req.subject.to_string(),
            attachments,
            mode: None,
            headers: Some(headers),
            mime_bytes: Some(req.prepared.mime.len()),
            reply: None,
            eml: Some(eml_fields),
        };
        return render_send_output(&output, json);
    }
    send_service::send_raw_eml(transport, &req.prepared.mime, !req.no_save_sent)?;
    let output = SendOutput {
        sent: true,
        dry_run: false,
        to: req.recipients.to.clone(),
        cc: req.recipients.cc.clone(),
        bcc_count,
        subject: req.subject.to_string(),
        attachments,
        mode: None,
        headers: None,
        mime_bytes: None,
        reply: None,
        eml: Some(eml_fields),
    };
    render_send_output(&output, json)
}

fn execute_send_eml(
    config_path: &Path,
    input: &SendInput,
    path: &Path,
    json: bool,
) -> Result<String> {
    if input.to.is_some()
        || input.cc.is_some()
        || !input.bcc.is_empty()
        || input.subject.is_some()
        || input.reply_to.is_some()
        || input.all
        || input.no_quote
        || input.body.is_some()
        || input.body_file.is_some()
        || input.html
        || !input.attach.is_empty()
        || input.sign
        || input.encrypt
        || input.pfx.is_some()
        || input.pfx_pass_stdin
    {
        return Err(Error::InvalidInput(
            "--eml cannot be combined with recipient/content/S/MIME options (--to/--cc/--bcc/--subject/--reply-to/--all/--no-quote/--body/--body-file/--html/--attach/--sign/--encrypt/--pfx/--pfx-pass-stdin)".to_string(),
        ));
    }
    let raw = eml_import::read_raw_eml_file(path)?;
    eml_import::validate_raw_eml(&raw)?;
    let config = config::load(config_path)?;
    let account = config.require_account()?;
    let prepared = eml_import::prepare_raw_eml(&raw, &account.email, input.fix_from)?;
    let recipients = eml_import::parse_top_level_recipients(&prepared.mime)?;
    let subject = eml_import::top_level_subject(&prepared.mime)?;
    let request = EmlSendRequest {
        account,
        prepared: &prepared,
        recipients: &recipients,
        subject: &subject,
        dry_run: input.dry_run,
        no_save_sent: input.no_save_sent,
    };
    eml_send_request(&request, json)
}

fn execute_send(config_path: &Path, input: &SendInput, json: bool) -> Result<String> {
    if let Some(eml_path) = &input.eml {
        return execute_send_eml(config_path, input, eml_path, json);
    }
    if input.fix_from {
        return Err(Error::InvalidInput("--fix-from requires --eml".to_string()));
    }
    if input.pfx_pass_stdin && input.body_file.as_deref() == Some(Path::new("-")) {
        return Err(Error::InvalidInput(
            "--pfx-pass-stdin cannot be combined with --body-file - (both read stdin)".to_string(),
        ));
    }
    let to_override = reply_service::parse_explicit_override("--to", input.to.as_deref())?;
    let cc_override = reply_service::parse_explicit_override("--cc", input.cc.as_deref())?;
    let bcc = reply_service::parse_explicit_addresses("--bcc", &input.bcc)?;
    let config = config::load(config_path)?;
    let account = config.require_account()?;
    let mode = send_service::resolve_send_mode(input.sign, input.encrypt, &config.smime);
    let mut smime_config = config.smime.clone();
    if let Some(pfx) = &input.pfx {
        smime_config.pfx_path = Some(pfx.clone());
    }
    let uses_pfx_identity =
        (mode.needs_sign() || mode.needs_encrypt()) && smime_config.pfx_path.is_some();
    validate_send_pfx_flags(input.dry_run, input.pfx_pass_stdin, uses_pfx_identity)?;

    if let Some(reply_to) = &input.reply_to {
        let user_body =
            resolve_optional_body_text(input.body.as_deref(), input.body_file.as_deref())?;
        validate_no_quote_body(input.no_quote, user_body.as_deref())?;
        let store = open_store()?;
        let local = local_account(&store, account)?;
        let message = reply_service::resolve_local_message_for_reply(&store, local.id, reply_to)?;
        let request = ReplySendRequest {
            store: &store,
            account,
            local_id: local.id,
            message: &message,
            dry_run: input.dry_run,
            no_save_sent: input.no_save_sent,
            mode,
            smime_config: &smime_config,
            pfx_pass_stdin: input.pfx_pass_stdin,
            html: input.html,
            attach: &input.attach,
            all: input.all,
            no_quote: input.no_quote,
            user_body,
            subject_override: input.subject.clone(),
            to_override,
            cc_override,
            bcc,
        };
        return reply_send_request(&request, json);
    }

    let subject = input.subject.clone().ok_or_else(|| {
        Error::InvalidInput("send requires --subject (or --reply-to)".to_string())
    })?;
    let body_text = resolve_body_text(input.body.as_deref(), input.body_file.as_deref())?;
    let params = send_service::SendParams {
        from: account.email.clone(),
        to: to_override.unwrap_or_default(),
        cc: cc_override.unwrap_or_default(),
        bcc,
        subject,
        body: body_text,
        html: input.html,
        attachments: input.attach.clone(),
        in_reply_to: None,
        references: Vec::new(),
    };
    let output = if input.dry_run {
        let never = NeverTransport;
        send_prepared_with_mode(
            None,
            mode,
            &smime_config,
            None,
            true,
            input.no_save_sent,
            &params,
            &never,
            &never,
        )?
    } else if mode == SignMode::Plain {
        let (_source, password) = keychain::resolve_password(&account.email)?;
        let transport = Transport::new(TransportConfig::from_account(account, &password));
        send_prepared_with_mode(
            None,
            mode,
            &smime_config,
            None,
            false,
            input.no_save_sent,
            &params,
            &transport,
            &transport,
        )?
    } else {
        let pfx_pass = if input.pfx_pass_stdin {
            Some(read_pfx_pass_stdin()?)
        } else {
            None
        };
        let (_source, password) = keychain::resolve_password(&account.email)?;
        let transport = Transport::new(TransportConfig::from_account(account, &password));
        let store = open_store()?;
        send_prepared_with_mode(
            Some(&store),
            mode,
            &smime_config,
            pfx_pass.as_deref(),
            false,
            input.no_save_sent,
            &params,
            &transport,
            &transport,
        )?
    };
    render_send_output(&output, json)
}

fn render_send_output(output: &SendOutput, json: bool) -> Result<String> {
    if json {
        Ok(format!("{}\n", to_json(output)?))
    } else {
        Ok(format_send_output(output))
    }
}

/// 构造 CLI 输出。EAS raw `SendMail` 没有独立信封参数，raw MIME 必须带 `Bcc` 头才能由
/// 服务器路由 Bcc 收件人；但 CLI 的用户可见输出不展示 Bcc 地址：dry-run 头摘要里把
/// `Bcc` 头的值脱敏为 `(N recipients)`，JSON 只给 `bcc_count`。
fn send_output_from_prepared(
    prepared: &send_service::PreparedMail,
    sent: bool,
    include_headers: bool,
    mode: SignMode,
) -> SendOutput {
    let mail = &prepared.mail;
    let bcc_count = mail.bcc.len();
    let headers = if include_headers {
        Some(
            crate::mime::parse_headers(&prepared.raw_mime)
                .into_iter()
                .map(|(name, value)| {
                    let value = if name.eq_ignore_ascii_case("Bcc") {
                        format!("({bcc_count} recipients)")
                    } else {
                        value
                    };
                    MimeHeader { name, value }
                })
                .collect(),
        )
    } else {
        None
    };
    SendOutput {
        sent,
        dry_run: !sent,
        to: mail.to.clone(),
        cc: mail.cc.clone(),
        bcc_count,
        subject: mail.subject.clone(),
        attachments: mail
            .attachments
            .iter()
            .map(|attachment| attachment.file_name.clone())
            .collect(),
        mode: if mode == SignMode::Plain {
            None
        } else {
            Some(mode.as_str().to_string())
        },
        headers,
        mime_bytes: if include_headers {
            Some(prepared.raw_mime.len())
        } else {
            None
        },
        reply: None,
        eml: None,
    }
}

fn append_reply_human(out: &mut String, reply: &ReplyOutputFields, existing_warning: Option<&str>) {
    if reply.threading_unavailable {
        out.push_str("threading unavailable: true\n");
    }
    for warning in &reply.warnings {
        if existing_warning == Some(warning.as_str()) {
            continue;
        }
        out.push_str(&format!("warning: {}\n", sanitize_cell(warning)));
    }
}

fn format_send_output(output: &SendOutput) -> String {
    let mut out = String::new();
    let eml_attachments_unknown = output
        .eml
        .as_ref()
        .and_then(|eml| eml.attachments_unknown)
        .unwrap_or(false);
    let append_attachments = |out: &mut String| {
        if eml_attachments_unknown {
            out.push_str("Attachments: unknown\n");
        } else if output.attachments.is_empty() {
            out.push_str("Attachments: 0\n");
        } else {
            let names = output
                .attachments
                .iter()
                .map(|name| sanitize_cell(name))
                .collect::<Vec<_>>()
                .join(", ");
            out.push_str(&format!(
                "Attachments: {} ({})\n",
                output.attachments.len(),
                names
            ));
        }
    };
    if output.dry_run {
        out.push_str("dry run: MIME built, not sent\n");
        if let Some(mode) = &output.mode {
            out.push_str(&format!("Mode: {mode}\n"));
        }
        if let Some(headers) = &output.headers {
            for header in headers {
                out.push_str(&format!("{}: {}\n", header.name, header.value));
            }
        }
        append_attachments(&mut out);
        out.push_str(&format!(
            "MIME size: {} bytes\n",
            output.mime_bytes.unwrap_or(0)
        ));
    } else {
        let total = output.to.len() + output.cc.len() + output.bcc_count;
        out.push_str(&format!("sent: 1 message (to {total} recipients)\n"));
        if output.eml.is_some() {
            append_attachments(&mut out);
        }
    }
    if let Some(reply) = &output.reply {
        append_reply_human(&mut out, reply, None);
    }
    if let Some(eml) = &output.eml {
        out.push_str(&format!("from_corrected: {}\n", eml.from_corrected));
        out.push_str(&format!(
            "from_original: {}\n",
            eml.from_original.as_deref().unwrap_or("(none)")
        ));
        out.push_str(&format!("from_final: {}\n", sanitize_cell(&eml.from_final)));
        if let Some(warning) = &eml.warning {
            out.push_str(&format!("warning: {}\n", sanitize_cell(warning)));
        }
    }
    out
}

#[derive(Debug, Serialize)]
struct CertOutputEntry {
    email: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    subject: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    issuer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    not_before: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    not_after: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    fingerprint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

fn build_cert_output_entries(outcome: &certs_service::CertLookupOutcome) -> Vec<CertOutputEntry> {
    let found: HashMap<&str, &certs_service::RecipientCert> = outcome
        .found
        .iter()
        .map(|cert| (cert.email.as_str(), cert))
        .collect();
    let missing: HashMap<&str, &certs_service::MissingCert> = outcome
        .missing
        .iter()
        .map(|item| (item.email.as_str(), item))
        .collect();
    outcome
        .requested
        .iter()
        .map(|email| match found.get(email.as_str()) {
            Some(cert) => CertOutputEntry {
                email: email.clone(),
                subject: Some(cert.subject.clone()),
                issuer: Some(cert.issuer.clone()),
                not_before: Some(certs_service::format_utc(cert.not_before)),
                not_after: Some(certs_service::format_utc(cert.not_after)),
                fingerprint: Some(cert.fingerprint_sha256.clone()),
                source: Some(cert.source.clone()),
                error: None,
            },
            None => CertOutputEntry {
                email: email.clone(),
                subject: None,
                issuer: None,
                not_before: None,
                not_after: None,
                fingerprint: None,
                source: None,
                error: Some(
                    missing
                        .get(email.as_str())
                        .map(|item| item.reason.clone())
                        .unwrap_or_else(|| "no certificate available".to_string()),
                ),
            },
        })
        .collect()
}

fn format_certs_output(outcome: &certs_service::CertLookupOutcome) -> String {
    let mut out = String::new();
    for entry in build_cert_output_entries(outcome) {
        if let Some(error) = &entry.error {
            out.push_str(&format!("{}\n  error: {error}\n", entry.email));
            continue;
        }
        out.push_str(&format!("{}\n", entry.email));
        out.push_str(&format!(
            "  subject: {}\n",
            entry.subject.as_deref().unwrap_or("")
        ));
        out.push_str(&format!(
            "  issuer: {}\n",
            entry.issuer.as_deref().unwrap_or("")
        ));
        out.push_str(&format!(
            "  validity: {} ~ {}\n",
            entry.not_before.as_deref().unwrap_or(""),
            entry.not_after.as_deref().unwrap_or("")
        ));
        out.push_str(&format!(
            "  source: {}\n",
            entry.source.as_deref().unwrap_or("")
        ));
        out.push_str(&format!(
            "  fingerprint: SHA256 {}\n",
            entry.fingerprint.as_deref().unwrap_or("")
        ));
    }
    out
}

fn render_certs_output(outcome: &certs_service::CertLookupOutcome, json: bool) -> Result<String> {
    if json {
        let entries = build_cert_output_entries(outcome);
        Ok(format!("{}\n", to_json(&entries)?))
    } else {
        Ok(format_certs_output(outcome))
    }
}

fn certs_missing_error(outcome: &certs_service::CertLookupOutcome) -> Option<Error> {
    if outcome.missing.is_empty() {
        return None;
    }
    let details: Vec<String> = outcome
        .missing
        .iter()
        .map(|item| format!("{} ({})", item.email, item.reason))
        .collect();
    Some(Error::InvalidInput(format!(
        "no usable S/MIME certificate for: {}",
        details.join("; ")
    )))
}

fn run_certs(config_path: &Path, emails: &[String], refresh: bool, json: bool) -> Result<()> {
    let config = config::load(config_path)?;
    let account = config.require_account()?;
    let addresses = split_addresses(emails);
    let (_source, password) = keychain::resolve_password(&account.email)?;
    let store = open_store()?;
    let transport = Transport::new(TransportConfig::from_account(account, &password));
    let runner = SystemRunner;
    let now = chrono::Utc::now();
    let preference = if refresh {
        certs_service::CertSourcePreference::RefreshGal
    } else {
        certs_service::CertSourcePreference::CacheFirst
    };
    let mut outcome = certs_service::lookup_recipient_certs(
        &transport, &store, &runner, &addresses, preference, now,
    )?;
    certs_service::apply_own_pfx_fallback(
        &mut outcome,
        &account.email,
        &config.smime,
        None,
        &runner,
        now,
    )?;
    let text = render_certs_output(&outcome, json)?;
    print!("{text}");
    if let Some(err) = certs_missing_error(&outcome) {
        return Err(err);
    }
    Ok(())
}

/// 把 clap 收到的重复/逗号分隔地址展开为去空白、去空项的列表。
fn split_addresses(values: &[String]) -> Vec<String> {
    values
        .iter()
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .collect()
}

/// 解析正文来源：`--body TEXT` 或 `--body-file PATH`（`-` 读 stdin）。
fn resolve_body_text(body: Option<&str>, body_file: Option<&Path>) -> Result<String> {
    match (body, body_file) {
        (Some(text), None) => Ok(text.to_string()),
        (None, Some(path)) if path == Path::new("-") => {
            let mut text = String::new();
            std::io::stdin().lock().read_to_string(&mut text)?;
            Ok(text)
        }
        (None, Some(path)) => std::fs::read_to_string(path).map_err(|err| {
            Error::InvalidInput(format!(
                "failed to read body file {}: {err}",
                path.display()
            ))
        }),
        (None, None) => Err(Error::InvalidInput(
            "either --body or --body-file is required".to_string(),
        )),
        (Some(_), Some(_)) => Err(Error::InvalidInput(
            "--body and --body-file cannot be used together".to_string(),
        )),
    }
}

/// 解析凭据并在需要时 Fetch 正文（默认读信：纯文本优先，空则回退 HTML）；
/// 凭据解析遇到 Auth 错误且本地已有正文/HTML 缓存时降级为 warning，仍输出本地缓存内容
/// （本地无内容时继续返回错误）。
fn fetch_for_read(
    store: &Store,
    account: &AccountConfig,
    message: &mut StoredMessage,
    force_fetch: bool,
    resolve_credentials: &dyn Fn(&str) -> Result<String>,
) -> Result<read_service::ReadFetchOutcome> {
    fetch_for_read_mode(
        store,
        account,
        message,
        force_fetch,
        false,
        resolve_credentials,
    )
}

/// `fetch_for_read` 的统一实现：`html = true` 对应 `read --html`（HTML 读信；
/// `--fetch` 同时强制刷新纯文本与 HTML）。
fn fetch_for_read_mode(
    store: &Store,
    account: &AccountConfig,
    message: &mut StoredMessage,
    force_fetch: bool,
    html: bool,
    resolve_credentials: &dyn Fn(&str) -> Result<String>,
) -> Result<read_service::ReadFetchOutcome> {
    let account_id = store
        .account_by_email(&account.email)?
        .ok_or_else(|| Error::Config(format!("account {} is not configured", account.email)))?
        .id;
    let expected = MessageIdentity::new(account_id, message);
    read_service::require_message_exact(store, &expected)?;
    let body_empty = message
        .body_text
        .as_deref()
        .is_none_or(|text| text.trim().is_empty());
    let html_cached = message
        .body_html
        .as_deref()
        .is_some_and(is_non_whitespace_html);
    let encrypted = read_service::is_smime_encrypted(message);

    if html {
        let need_html = read_service::needs_html_fetch(message, force_fetch);
        if !need_html && !force_fetch {
            return Ok(read_service::ReadFetchOutcome::default());
        }
        if encrypted && !force_fetch {
            return Ok(read_service::ReadFetchOutcome {
                html_warning: Some(format!(
                    "message {} is S/MIME encrypted; skipping HTML body fetch and keeping existing HTML state",
                    message.server_id
                )),
                ..read_service::ReadFetchOutcome::default()
            });
        }
    } else {
        let need_plain = read_service::needs_fetch(message, force_fetch);
        if !body_empty && !need_plain {
            return Ok(read_service::ReadFetchOutcome::default());
        }
        if body_empty
            && !need_plain
            && html_cached
            && !read_service::needs_html_fetch(message, false)
        {
            // 纯文本为空但已有完整 HTML 缓存：本地转换，不联网、不取凭据。
            let html_fallback_used = read_service::apply_html_fallback(store, &expected, message)?;
            return Ok(read_service::ReadFetchOutcome {
                html_fallback_used,
                ..read_service::ReadFetchOutcome::default()
            });
        }
        let need_html = body_empty && read_service::needs_html_fetch(message, false);
        if !need_plain && !need_html {
            return Ok(read_service::ReadFetchOutcome::default());
        }
        // 已知 S/MIME 加密邮件的自动 Fetch 不需要服务器正文，也不需要密码库凭据：
        // 直接返回提示，保证离线本地已有 p7m 时仍可解密。
        if encrypted && !force_fetch {
            return Ok(read_service::ReadFetchOutcome {
                warning: Some(format!(
                    "message {} is S/MIME encrypted; skipping body fetch and keeping existing body state",
                    message.server_id
                )),
                ..read_service::ReadFetchOutcome::default()
            });
        }
    }

    let local_smime_available = smime_service::has_local_smime_attachment(message);
    let local_content_available = !body_empty || html_cached || local_smime_available;
    match resolve_credentials(&account.email) {
        Ok(password) => {
            let transport = Transport::new(TransportConfig::from_account(account, &password));
            if html {
                read_service::ensure_html_read(store, &expected, &transport, message, force_fetch)
            } else {
                read_service::ensure_read_body(store, &expected, &transport, message, force_fetch)
            }
        }
        Err(err) if matches!(err, Error::Auth(_)) && local_content_available => {
            let html_fallback_used = if html {
                false
            } else {
                read_service::apply_html_fallback(store, &expected, message)?
            };
            let warning = if html && !html_cached && !body_empty {
                format!(
                    "failed to resolve credentials for {}: {err}; no cached HTML, showing locally cached plain-text body",
                    account.email
                )
            } else if html && html_cached {
                format!(
                    "failed to resolve credentials for {}: {err}; showing cached HTML",
                    account.email
                )
            } else {
                format!(
                    "failed to resolve credentials for {}: {err}; showing locally cached content",
                    account.email
                )
            };
            Ok(read_service::ReadFetchOutcome {
                warning: Some(warning),
                html_fallback_used,
                ..read_service::ReadFetchOutcome::default()
            })
        }
        Err(err) => Err(err),
    }
}

#[derive(Debug)]
struct ReadOutput<'a> {
    message: &'a StoredMessage,
    fetched: bool,
    truncated: bool,
    fetch_warning: Option<&'a str>,
    html_fetched: bool,
    html_truncated: bool,
    html_fetch_warning: Option<&'a str>,
    html_fallback_used: bool,
    smime_hint: Option<&'static str>,
    smime: Option<&'a SmimeResult>,
}

/// 手写序列化：`StoredMessage` 自带 `smime: Option<String>` 字段，直接 flatten 再追加
/// `smime` 结果字段会产生重复 key。这里把消息字段摊平后移除消息自带的 `smime`，
/// 无 S/MIME 结果时回填原值（通常为 null，保持旧 JSON 兼容），有结果时写入结构化对象。
impl<'a> Serialize for ReadOutput<'a> {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::{Error as _, SerializeMap};
        let mut message_value = serde_json::to_value(self.message).map_err(S::Error::custom)?;
        let original_smime = match &mut message_value {
            serde_json::Value::Object(map) => map.remove("smime"),
            _ => None,
        };
        let mut map = serializer.serialize_map(None)?;
        if let serde_json::Value::Object(entries) = message_value {
            for (key, value) in entries {
                map.serialize_entry(&key, &value)?;
            }
        }
        // `StoredMessage` 通用序列化刻意跳过 `body_html`（避免 list/search JSON 膨胀）；
        // `read` 输出显式包含该字段：无缓存时写 null，key 始终存在。
        map.serialize_entry("body_html", &self.message.body_html)?;
        map.serialize_entry("fetched", &self.fetched)?;
        map.serialize_entry("truncated", &self.truncated)?;
        map.serialize_entry("fetch_warning", &self.fetch_warning)?;
        map.serialize_entry("html_fetched", &self.html_fetched)?;
        map.serialize_entry("html_truncated", &self.html_truncated)?;
        map.serialize_entry("html_fetch_warning", &self.html_fetch_warning)?;
        map.serialize_entry("html_fallback_used", &self.html_fallback_used)?;
        map.serialize_entry("smime_hint", &self.smime_hint)?;
        match self.smime {
            Some(result) => map.serialize_entry("smime", result)?,
            None => {
                map.serialize_entry("smime", &original_smime.unwrap_or(serde_json::Value::Null))?
            }
        }
        map.end()
    }
}

#[derive(Debug, Serialize)]
struct SmimeMessageSummary<'a> {
    id: i64,
    server_id: &'a str,
    subject: Option<&'a str>,
    from_addr: Option<&'a str>,
    received_at: Option<&'a str>,
    body_state: &'a str,
}

impl<'a> SmimeMessageSummary<'a> {
    fn from_message(message: &'a StoredMessage) -> Self {
        Self {
            id: message.id,
            server_id: &message.server_id,
            subject: message.subject.as_deref(),
            from_addr: message.from_addr.as_deref(),
            received_at: message.received_at.as_deref(),
            body_state: &message.body_state,
        }
    }
}

#[derive(Debug, Serialize)]
struct SmimeShowOutput<'a> {
    message: SmimeMessageSummary<'a>,
    smime: &'a SmimeResult,
    fetched: bool,
    fetch_warning: Option<&'a str>,
}

fn format_sync_outcome(outcome: &sync_service::SyncOutcome) -> String {
    if outcome.folders.is_empty() {
        return "no mail folders to sync\n".to_string();
    }
    let mut out = String::new();
    for folder in &outcome.folders {
        let key = folder.final_sync_key.as_deref().unwrap_or("-");
        out.push_str(&format!(
            "{} ({}): adds={} updates={} deletes={} pages={} sync_key={}",
            folder.folder,
            folder.server_id,
            folder.adds,
            folder.updates,
            folder.deletes,
            folder.pages,
            key
        ));
        if folder.rebootstrapped {
            out.push_str(" (re-bootstrapped)");
        }
        out.push_str(&format!(" ({} ms)\n", outcome.elapsed_ms));
        if folder.hit_max_pages {
            out.push_str(
                "warning: reached max_pages with MoreAvailable still set; run `eas-cli sync` again to continue\n",
            );
        }
    }
    out
}

fn format_received_local(raw: Option<&str>, format: &str) -> String {
    match raw.map(str::trim).filter(|value| !value.is_empty()) {
        None => "-".to_string(),
        Some(text) => match chrono::DateTime::parse_from_rfc3339(text) {
            Ok(datetime) => datetime
                .with_timezone(&chrono::Local)
                .format(format)
                .to_string(),
            Err(_) => text.to_string(),
        },
    }
}

fn sanitize_cell(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last_was_space = false;
    for ch in text.chars() {
        let ch = if ch.is_control() || ch.is_whitespace() {
            ' '
        } else {
            ch
        };
        if ch == ' ' {
            if !last_was_space {
                out.push(' ');
            }
            last_was_space = true;
        } else {
            out.push(ch);
            last_was_space = false;
        }
    }
    out.trim().to_string()
}

fn display_width(text: &str) -> usize {
    text.chars().map(char_width).sum()
}

fn char_width(ch: char) -> usize {
    let code = ch as u32;
    if ch.is_control() {
        return 0;
    }
    // 组合附加符号宽度 0。
    if matches!(code, 0x0300..=0x036F | 0x1AB0..=0x1AFF | 0x20D0..=0x20FF) {
        return 0;
    }
    if code < 0x1100 {
        return 1;
    }
    // CJK、全角、韩文等常见宽字符按 2 列处理。
    if matches!(
        code,
        0x1100..=0x115F
            | 0x2E80..=0xA4CF
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE30..=0xFE6F
            | 0xFF00..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x1F300..=0x1FAFF
            | 0x20000..=0x3FFFD
    ) {
        2
    } else {
        1
    }
}

fn truncate_to_width(text: &str, max_width: usize) -> String {
    if display_width(text) <= max_width {
        return text.to_string();
    }
    if max_width == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut used = 0usize;
    for ch in text.chars() {
        let width = char_width(ch);
        if used + width + 1 > max_width {
            break;
        }
        out.push(ch);
        used += width;
    }
    out.push('…');
    out
}

fn pad_to_width(text: &str, width: usize) -> String {
    let current = display_width(text);
    let mut out = text.to_string();
    if current < width {
        out.push_str(&" ".repeat(width - current));
    }
    out
}

/// 搜索结果的 human 表格：`id / 文件夹 / 日期 / 发件人 / 主题 / 已读`。
fn format_search_table(results: &[SearchResult]) -> String {
    if results.is_empty() {
        return "no messages found\n".to_string();
    }
    const FOLDER_MAX_WIDTH: usize = 16;
    const FROM_MAX_WIDTH: usize = 28;
    const SUBJECT_MAX_WIDTH: usize = 40;
    let headers = ["id", "文件夹", "日期", "发件人", "主题", "已读"];
    let rows: Vec<[String; 6]> = results
        .iter()
        .map(|result| {
            let message = &result.message;
            let folder = sanitize_cell(&result.folder_name);
            let from = sanitize_cell(message.from_addr.as_deref().unwrap_or("-"));
            let subject = sanitize_cell(message.subject.as_deref().unwrap_or("(no subject)"));
            [
                message.id.to_string(),
                truncate_to_width(&folder, FOLDER_MAX_WIDTH),
                format_received_local(message.received_at.as_deref(), "%Y-%m-%d %H:%M"),
                truncate_to_width(&from, FROM_MAX_WIDTH),
                truncate_to_width(&subject, SUBJECT_MAX_WIDTH),
                if message.read { "已读" } else { "未读" }.to_string(),
            ]
        })
        .collect();

    let mut widths = [0usize; 6];
    for (index, header) in headers.iter().enumerate() {
        widths[index] = display_width(header);
    }
    for row in &rows {
        for (index, cell) in row.iter().enumerate() {
            widths[index] = widths[index].max(display_width(cell));
        }
    }

    let mut out = String::new();
    let header_cells: Vec<String> = headers
        .iter()
        .enumerate()
        .map(|(index, header)| {
            if index + 1 == headers.len() {
                header.to_string()
            } else {
                pad_to_width(header, widths[index])
            }
        })
        .collect();
    out.push_str(&header_cells.join("  "));
    out.push('\n');
    for row in &rows {
        let cells: Vec<String> = row
            .iter()
            .enumerate()
            .map(|(index, cell)| {
                if index + 1 == row.len() {
                    cell.clone()
                } else {
                    pad_to_width(cell, widths[index])
                }
            })
            .collect();
        out.push_str(&cells.join("  "));
        out.push('\n');
    }
    out
}

fn format_message_table(messages: &[SeqMessage]) -> String {
    const FROM_MAX_WIDTH: usize = 28;
    const SUBJECT_MAX_WIDTH: usize = 40;
    let headers = ["#", "id", "日期", "发件人", "主题", "已读"];
    let rows: Vec<Vec<String>> = messages
        .iter()
        .map(|item| {
            let message = &item.message;
            let from = sanitize_cell(message.from_addr.as_deref().unwrap_or("-"));
            let subject = sanitize_cell(message.subject.as_deref().unwrap_or("(no subject)"));
            vec![
                item.seq.to_string(),
                message.id.to_string(),
                format_received_local(message.received_at.as_deref(), "%Y-%m-%d %H:%M"),
                truncate_to_width(&from, FROM_MAX_WIDTH),
                truncate_to_width(&subject, SUBJECT_MAX_WIDTH),
                if message.read { "已读" } else { "未读" }.to_string(),
            ]
        })
        .collect();

    let column_count = headers.len();
    let mut widths = vec![0usize; column_count];
    for (index, header) in headers.iter().enumerate() {
        widths[index] = display_width(header);
    }
    for row in &rows {
        for (index, cell) in row.iter().enumerate() {
            widths[index] = widths[index].max(display_width(cell));
        }
    }

    let mut out = String::new();
    let header_cells: Vec<String> = headers
        .iter()
        .enumerate()
        .map(|(index, header)| {
            if index + 1 == column_count {
                header.to_string()
            } else {
                pad_to_width(header, widths[index])
            }
        })
        .collect();
    out.push_str(&header_cells.join("  "));
    out.push('\n');
    for row in &rows {
        let cells: Vec<String> = row
            .iter()
            .enumerate()
            .map(|(index, cell)| {
                if index + 1 == column_count {
                    cell.clone()
                } else {
                    pad_to_width(cell, widths[index])
                }
            })
            .collect();
        out.push_str(&cells.join("  "));
        out.push('\n');
    }
    out
}

/// 正文的最小终端控制字符清理：保留正常换行与制表符，移除 ESC 等控制字符
/// （防止终端转义序列注入）；CRLF/孤立 CR 归一为 LF。
fn sanitize_body_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push('\n');
            }
            '\n' | '\t' => out.push(ch),
            ch if ch.is_control() => {}
            ch => out.push(ch),
        }
    }
    out
}

fn format_attachment_table(attachments: &[StoredAttachment]) -> String {
    if attachments.is_empty() {
        return "no attachments\n".to_string();
    }
    const NAME_MAX_WIDTH: usize = 40;
    let headers = ["id", "display_name", "size", "file_reference", "local_path"];
    let rows: Vec<[String; 5]> = attachments
        .iter()
        .map(|attachment| {
            let raw_name = attachment.display_name.as_deref().unwrap_or("");
            let name = sanitize_cell(raw_name);
            let name = if name.is_empty() {
                "-".to_string()
            } else {
                truncate_to_width(&name, NAME_MAX_WIDTH)
            };
            let size = attachment
                .size
                .map(|size| size.to_string())
                .unwrap_or_else(|| "-".to_string());
            let local_path = attachment
                .local_path
                .as_deref()
                .map(sanitize_cell)
                .filter(|path| !path.is_empty())
                .unwrap_or_else(|| "-".to_string());
            [
                attachment.id.to_string(),
                name,
                size,
                sanitize_cell(&attachment.file_reference),
                local_path,
            ]
        })
        .collect();

    let mut widths = [0usize; 5];
    for (index, header) in headers.iter().enumerate() {
        widths[index] = display_width(header);
    }
    for row in &rows {
        for (index, cell) in row.iter().enumerate() {
            widths[index] = widths[index].max(display_width(cell));
        }
    }

    let mut out = String::new();
    let header_cells: Vec<String> = headers
        .iter()
        .enumerate()
        .map(|(index, header)| {
            if index + 1 == headers.len() {
                header.to_string()
            } else {
                pad_to_width(header, widths[index])
            }
        })
        .collect();
    out.push_str(&header_cells.join("  "));
    out.push('\n');
    for row in &rows {
        let cells: Vec<String> = row
            .iter()
            .enumerate()
            .map(|(index, cell)| {
                if index + 1 == row.len() {
                    cell.clone()
                } else {
                    pad_to_width(cell, widths[index])
                }
            })
            .collect();
        out.push_str(&cells.join("  "));
        out.push('\n');
    }
    out
}

fn format_download_outcome(outcome: &attachments_service::DownloadOutcome) -> String {
    let mut out = format!(
        "Saved: {}\nBytes: {}\n",
        sanitize_cell(&outcome.path),
        outcome.bytes
    );
    if let Some(warning) = &outcome.warning {
        out.push_str(&format!("Warning: {}\n", sanitize_cell(warning)));
    }
    out
}

fn format_attachment_summary(message: &StoredMessage) -> String {
    let count = message.attachments.len();
    if count == 0 {
        return "0".to_string();
    }
    let names: Vec<String> = message
        .attachments
        .iter()
        .map(|attachment| {
            let raw = attachment
                .display_name
                .as_deref()
                .filter(|name| !name.trim().is_empty())
                .unwrap_or(&attachment.file_reference);
            sanitize_cell(raw)
        })
        .filter(|name| !name.is_empty())
        .collect();
    if names.is_empty() {
        count.to_string()
    } else {
        format!("{count} ({})", names.join(", "))
    }
}

fn push_message_headers(out: &mut String, message: &StoredMessage) {
    let to = if message.to_addrs.is_empty() {
        "-".to_string()
    } else {
        sanitize_cell(&message.to_addrs.join(", "))
    };
    let cc = if message.cc_addrs.is_empty() {
        "-".to_string()
    } else {
        sanitize_cell(&message.cc_addrs.join(", "))
    };
    out.push_str(&format!(
        "ID: {} (ServerId: {})\n",
        message.id,
        sanitize_cell(&message.server_id)
    ));
    out.push_str(&format!(
        "From: {}\n",
        sanitize_cell(message.from_addr.as_deref().unwrap_or("-"))
    ));
    out.push_str(&format!("To: {to}\n"));
    out.push_str(&format!("Cc: {cc}\n"));
    out.push_str(&format!(
        "Subject: {}\n",
        sanitize_cell(message.subject.as_deref().unwrap_or("(no subject)"))
    ));
    out.push_str(&format!(
        "Date: {}\n",
        sanitize_cell(&format_received_local(
            message.received_at.as_deref(),
            "%Y-%m-%d %H:%M:%S %:z"
        ))
    ));
    out.push_str(&format!(
        "Attachments: {}\n",
        format_attachment_summary(message)
    ));
}

fn push_body_text(out: &mut String, body: Option<&str>) {
    match body {
        Some(text) if !text.is_empty() => {
            let text = sanitize_body_text(text);
            out.push_str(&text);
            if !text.ends_with('\n') {
                out.push('\n');
            }
        }
        _ => out.push_str("(empty body)\n"),
    }
}

fn format_message_detail(message: &StoredMessage, smime_hint: Option<&str>) -> String {
    let mut out = String::new();
    push_message_headers(&mut out, message);
    if let Some(hint) = smime_hint {
        out.push_str(&format!("Note: {}\n", sanitize_cell(hint)));
    }
    out.push('\n');
    push_body_text(&mut out, message.body_text.as_deref());
    out
}

fn format_smime_status_line(result: &SmimeResult) -> String {
    let kind = match result.kind {
        SmimeKind::Encrypted => "encrypted",
        SmimeKind::Signed => "signed",
    };
    let status = match result.status {
        SmimeStatus::DecryptedAndVerified => "decrypted; signature valid",
        SmimeStatus::Decrypted => "decrypted",
        SmimeStatus::Verified => "signature valid",
        SmimeStatus::VerificationFailed => "signature verification failed",
        SmimeStatus::Unverified => "unverified",
    };
    let mut line = format!("S/MIME: {kind}; {status}");
    if let Some(signer) = &result.signer {
        if let Some(subject) = signer
            .subject
            .as_deref()
            .filter(|value| !value.trim().is_empty())
        {
            line.push_str(&format!("; signer: {subject}"));
        } else if let Some(email) = signer
            .email
            .as_deref()
            .filter(|value| !value.trim().is_empty())
        {
            line.push_str(&format!("; signer: {email}"));
        }
    }
    line
}

fn format_message_detail_with_smime(
    message: &StoredMessage,
    smime_hint: Option<&str>,
    smime: Option<&SmimeResult>,
) -> String {
    let Some(result) = smime else {
        return format_message_detail(message, smime_hint);
    };
    let mut out = String::new();
    push_message_headers(&mut out, message);
    out.push_str(&sanitize_cell(&format_smime_status_line(result)));
    out.push('\n');
    if let Some(warning) = &result.warning {
        out.push_str(&format!("S/MIME warning: {}\n", sanitize_cell(warning)));
    }
    if let Some(error) = &result.error {
        out.push_str(&format!("S/MIME error: {}\n", sanitize_cell(error)));
    }
    let degraded = result.error.is_some()
        || matches!(
            result.status,
            SmimeStatus::VerificationFailed | SmimeStatus::Unverified
        );
    if degraded {
        if let Some(hint) = smime_hint {
            out.push_str(&format!("Note: {}\n", sanitize_cell(hint)));
        }
    }
    out.push('\n');
    let body = if result.body_authoritative {
        result.body_text.as_deref()
    } else {
        result.body_text.as_deref().or(message.body_text.as_deref())
    };
    push_body_text(&mut out, body);
    out
}

/// `read --html` 的 human 输出：邮件头 + S/MIME 状态（沿用现有逻辑）+ 原始 HTML 正文。
fn format_html_message_detail(
    message: &StoredMessage,
    smime_hint: Option<&str>,
    smime: Option<&SmimeResult>,
) -> String {
    let mut out = String::new();
    push_message_headers(&mut out, message);
    if let Some(result) = smime {
        out.push_str(&sanitize_cell(&format_smime_status_line(result)));
        out.push('\n');
        if let Some(warning) = &result.warning {
            out.push_str(&format!("S/MIME warning: {}\n", sanitize_cell(warning)));
        }
        if let Some(error) = &result.error {
            out.push_str(&format!("S/MIME error: {}\n", sanitize_cell(error)));
        }
        let degraded = result.error.is_some()
            || matches!(
                result.status,
                SmimeStatus::VerificationFailed | SmimeStatus::Unverified
            );
        if degraded {
            if let Some(hint) = smime_hint {
                out.push_str(&format!("Note: {}\n", sanitize_cell(hint)));
            }
        }
    } else if let Some(hint) = smime_hint {
        out.push_str(&format!("Note: {}\n", sanitize_cell(hint)));
    }
    out.push('\n');
    if let Some(result) = smime.filter(|result| result.body_authoritative) {
        // 权威正文（opaque signedData 或成功解密的内层载荷）是唯一可信来源，
        // 忽略缓存的外部 HTML/正文。
        push_body_text(&mut out, result.body_text.as_deref());
        return out;
    }
    let html = message
        .body_html
        .as_deref()
        .filter(|html| is_non_whitespace_html(html));
    if html.is_some() {
        push_body_text(&mut out, html);
    } else if let Some(result) = smime {
        push_body_text(
            &mut out,
            result.body_text.as_deref().or(message.body_text.as_deref()),
        );
    } else if let Some(text) = message
        .body_text
        .as_deref()
        .filter(|text| !text.trim().is_empty())
    {
        // 无 HTML 缓存但本地有纯文本时展示纯文本兜底（与降级警告语义一致）。
        push_body_text(&mut out, Some(text));
    } else {
        out.push_str("(empty body)\n");
    }
    out
}

#[derive(Debug, Serialize, PartialEq, Eq)]
struct FolderRow {
    server_id: String,
    parent_id: String,
    display_name: String,
    #[serde(rename = "type")]
    folder_type: u8,
    type_name: String,
    /// 本地 DB 中该文件夹的消息总数；无本地数据时为 0。
    total: u32,
    /// 本地 DB 中该文件夹的未读消息数（`read=0`）；无本地数据时回退为服务器值/0
    /// （当前服务器 FolderSync 响应不含未读数，因此为 0）。
    unread: u32,
}

fn folder_rows(folders: &[Folder], stats: &HashMap<String, FolderStats>) -> Vec<FolderRow> {
    folders
        .iter()
        .map(|folder| {
            let counts = stats.get(&folder.server_id).copied().unwrap_or_default();
            FolderRow {
                server_id: folder.server_id.clone(),
                parent_id: folder.parent_id.clone(),
                display_name: folder.display_name.clone(),
                folder_type: folder.folder_type,
                type_name: folder.type_name(),
                total: counts.total,
                unread: counts.unread,
            }
        })
        .collect()
}

/// 人类输出：每行 `server_id<TAB>名称<TAB>类型名<TAB>总数<TAB>未读数`
/// （沿用原有 tab 分隔风格；文本列清洗控制字符）。
fn format_folder_rows(folders: &[Folder], stats: &HashMap<String, FolderStats>) -> String {
    let mut out = String::new();
    for row in folder_rows(folders, stats) {
        out.push_str(&format!(
            "{}\t{}\t{}\t{}\t{}\n",
            sanitize_cell(&row.server_id),
            sanitize_cell(&row.display_name),
            sanitize_cell(&row.type_name),
            row.total,
            row.unread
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

/// 从 reader 读取第一行（去掉一个行尾 LF/CRLF/CR）；EOF 返回带提示的错误。
/// 空行返回空串（由调用方按场景校验并给出错误，不打印密码内容）。
fn read_password_line<R: BufRead>(reader: &mut R) -> Result<String> {
    let mut line = String::new();
    let bytes = reader.read_line(&mut line)?;
    if bytes == 0 {
        return Err(Error::Config(
            "no password provided on stdin; pipe the password as the first line when using --password-stdin"
                .to_string(),
        ));
    }
    Ok(strip_line_ending(&line).to_string())
}

fn read_password_stdin() -> Result<String> {
    let mut stdin = std::io::stdin().lock();
    read_password_line(&mut stdin)
}

fn read_password_interactive() -> Result<String> {
    read_secret_interactive(
        "EAS password: ",
        "stdin is not a terminal; use --password-stdin to read the password from stdin",
    )
}

// ---------------------------------------------------------------------------
// 草稿命令（P11b）
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
struct DraftNewInput {
    to: Option<Vec<String>>,
    cc: Option<Vec<String>>,
    bcc: Vec<String>,
    reply_to: Option<String>,
    all: bool,
    no_quote: bool,
    subject: Option<String>,
    body: Option<String>,
    body_file: Option<PathBuf>,
    html: bool,
    attach: Vec<PathBuf>,
}

#[derive(Debug, Default)]
struct DraftEditInput {
    target: String,
    to: Option<Vec<String>>,
    cc: Option<Vec<String>>,
    bcc: Vec<String>,
    subject: Option<String>,
    body: Option<String>,
    body_file: Option<PathBuf>,
    html: bool,
    text: bool,
    attach: Vec<PathBuf>,
    no_attach: bool,
    by_id: bool,
}

#[derive(Debug, Default)]
struct DraftSendInput {
    target: String,
    bcc: Vec<String>,
    sign: bool,
    encrypt: bool,
    pfx: Option<PathBuf>,
    pfx_pass_stdin: bool,
    dry_run: bool,
    by_id: bool,
}

#[derive(Debug, Default)]
struct DraftDeleteInput {
    target: String,
    by_id: bool,
    local: bool,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
struct DraftAttachmentOutput {
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    size: Option<u32>,
}

impl DraftAttachmentOutput {
    fn from_info(info: &draft_service::DraftAttachmentInfo) -> Self {
        Self {
            name: info.name.clone(),
            size: info.size,
        }
    }

    fn from_infos(infos: &[draft_service::DraftAttachmentInfo]) -> Vec<Self> {
        infos.iter().map(Self::from_info).collect()
    }
}

#[derive(Debug, Serialize)]
struct DraftNewOutput {
    operation: &'static str,
    id: Option<i64>,
    server_id: String,
    folder: String,
    folder_server_id: String,
    subject: String,
    body_is_html: bool,
    attachments: Vec<DraftAttachmentOutput>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sync_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    warning: Option<String>,
    #[serde(flatten)]
    reply: Option<ReplyOutputFields>,
}

impl DraftNewOutput {
    fn from_outcome(outcome: &draft_service::DraftNewOutcome) -> Self {
        Self {
            operation: "draft_new",
            id: outcome.message_id,
            server_id: outcome.server_id.clone(),
            folder: outcome.folder.clone(),
            folder_server_id: outcome.folder_server_id.clone(),
            subject: outcome.subject.clone(),
            body_is_html: outcome.body_is_html,
            attachments: DraftAttachmentOutput::from_infos(&outcome.attachments),
            sync_key: outcome.sync_key.clone(),
            warning: outcome.warning.clone(),
            reply: None,
        }
    }
}

const DRAFT_IMPORT_NOTE: &str = "Imported raw drafts are permanently protected in this CLI: `draft edit`/`draft send` are always rejected because they rebuild the MIME from local fields (not byte-preserving; Bcc/Date/Message-ID may be lost); `sync` will not clear this protection. Inspect the stored raw MIME with `export` or send the original bytes with `send --eml`.";

#[derive(Debug, Serialize)]
struct DraftImportOutput {
    operation: &'static str,
    id: Option<i64>,
    server_id: String,
    bytes: usize,
    from_corrected: bool,
    from_original: Option<String>,
    from_final: String,
    note: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    warning: Option<String>,
}

fn format_draft_import_output(output: &DraftImportOutput) -> String {
    let mut out = String::new();
    let id = output
        .id
        .map(|value| value.to_string())
        .unwrap_or_else(|| "(not saved locally)".to_string());
    out.push_str(&format!(
        "draft imported: id {}, server_id {}, bytes {}\n",
        id,
        sanitize_cell(&output.server_id),
        output.bytes
    ));
    out.push_str(&format!("from_corrected: {}\n", output.from_corrected));
    out.push_str(&format!(
        "from_original: {}\n",
        output.from_original.as_deref().unwrap_or("(none)")
    ));
    out.push_str(&format!(
        "from_final: {}\n",
        sanitize_cell(&output.from_final)
    ));
    out.push_str(&format!("note: {}\n", output.note));
    if let Some(warning) = &output.warning {
        out.push_str(&format!("warning: {}\n", sanitize_cell(warning)));
    }
    out
}

#[derive(Debug, Serialize)]
struct DraftEditOutput {
    operation: &'static str,
    id: Option<i64>,
    server_id: String,
    old_server_id: String,
    old_draft_deleted: bool,
    folder: String,
    folder_server_id: String,
    subject: String,
    body_is_html: bool,
    attachments: Vec<DraftAttachmentOutput>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sync_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    warning: Option<String>,
    #[serde(flatten)]
    reply: Option<ReplyOutputFields>,
}

impl DraftEditOutput {
    fn from_outcome(outcome: &draft_service::DraftEditOutcome) -> Self {
        Self {
            operation: "draft_edit",
            id: outcome.message_id,
            server_id: outcome.server_id.clone(),
            old_server_id: outcome.old_server_id.clone(),
            old_draft_deleted: outcome.old_draft_deleted,
            folder: outcome.folder.clone(),
            folder_server_id: outcome.folder_server_id.clone(),
            subject: outcome.subject.clone(),
            body_is_html: outcome.body_is_html,
            attachments: DraftAttachmentOutput::from_infos(&outcome.attachments),
            sync_key: outcome.sync_key.clone(),
            warning: outcome.warning.clone(),
            reply: ReplyOutputFields::from_draft(
                outcome.in_reply_to.as_deref(),
                &outcome.references,
                outcome.warning.as_deref(),
            ),
        }
    }
}

#[derive(Debug, Serialize)]
struct DraftDeleteOutput {
    operation: &'static str,
    id: i64,
    server_id: String,
    folder: String,
    folder_server_id: String,
    permanent: bool,
    deleted: bool,
    local_removed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    sync_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    warning: Option<String>,
}

impl DraftDeleteOutput {
    fn from_outcome(outcome: &draft_service::DraftDeleteOutcome) -> Self {
        Self {
            operation: "draft_delete",
            id: outcome.message_id,
            server_id: outcome.server_id.clone(),
            folder: outcome.folder.clone(),
            folder_server_id: outcome.folder_server_id.clone(),
            permanent: outcome.deleted,
            deleted: outcome.deleted,
            local_removed: outcome.local_removed,
            sync_key: outcome.sync_key.clone(),
            warning: outcome.warning.clone(),
        }
    }
}

#[derive(Debug, Serialize)]
struct DraftSendOutput {
    operation: &'static str,
    sent: bool,
    dry_run: bool,
    draft_deleted: bool,
    local_removed: bool,
    id: i64,
    server_id: String,
    folder: String,
    folder_server_id: String,
    to: Vec<String>,
    cc: Vec<String>,
    bcc_count: usize,
    subject: String,
    body_is_html: bool,
    attachments: Vec<DraftAttachmentOutput>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sync_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    warning: Option<String>,
    #[serde(flatten)]
    reply: Option<ReplyOutputFields>,
}

fn draft_mode_label(mode: SignMode) -> Option<String> {
    if mode == SignMode::Plain {
        None
    } else {
        Some(mode.as_str().to_string())
    }
}

impl DraftSendOutput {
    fn from_plan(plan: &draft_service::DraftSendPlan, mode: SignMode) -> Self {
        Self {
            operation: "draft_send",
            sent: false,
            dry_run: true,
            draft_deleted: false,
            local_removed: false,
            id: plan.identity.message_id,
            server_id: plan.identity.server_id.clone(),
            folder: plan.folder.name.clone(),
            folder_server_id: plan.folder.server_id.clone(),
            to: plan.message.to_addrs.clone(),
            cc: plan.message.cc_addrs.clone(),
            bcc_count: plan.bcc.len(),
            subject: plan.message.subject.clone().unwrap_or_default(),
            body_is_html: plan.message.body_is_html,
            attachments: DraftAttachmentOutput::from_infos(&plan.attachment_infos()),
            mode: draft_mode_label(mode),
            sync_key: None,
            warning: None,
            reply: ReplyOutputFields::from_draft(
                plan.message.in_reply_to.as_deref(),
                &plan.message.references_tokens(),
                None,
            ),
        }
    }

    fn from_outcome(outcome: &draft_service::DraftSendOutcome) -> Self {
        Self {
            operation: "draft_send",
            sent: outcome.sent,
            dry_run: false,
            draft_deleted: outcome.draft_deleted,
            local_removed: outcome.local_removed,
            id: outcome.message_id,
            server_id: outcome.server_id.clone(),
            folder: outcome.folder.clone(),
            folder_server_id: outcome.folder_server_id.clone(),
            to: outcome.to.clone(),
            cc: outcome.cc.clone(),
            bcc_count: outcome.bcc_count,
            subject: outcome.subject.clone(),
            body_is_html: outcome.body_is_html,
            attachments: DraftAttachmentOutput::from_infos(&outcome.attachments),
            mode: outcome.mode.clone(),
            sync_key: outcome.sync_key.clone(),
            warning: outcome.warning.clone(),
            reply: ReplyOutputFields::from_draft(
                outcome.in_reply_to.as_deref(),
                &outcome.references,
                outcome.warning.as_deref(),
            ),
        }
    }
}

fn format_attachments_line(attachments: &[DraftAttachmentOutput]) -> String {
    if attachments.is_empty() {
        return "Attachments: 0\n".to_string();
    }
    let items: Vec<String> = attachments
        .iter()
        .map(|attachment| match attachment.size {
            Some(size) => format!("{} ({} bytes)", sanitize_cell(&attachment.name), size),
            None => sanitize_cell(&attachment.name),
        })
        .collect();
    format!(
        "Attachments: {} ({})\n",
        attachments.len(),
        items.join(", ")
    )
}

fn format_draft_new_output(output: &DraftNewOutput) -> String {
    let mut out = String::new();
    let id = output
        .id
        .map(|value| value.to_string())
        .unwrap_or_else(|| "(not saved locally)".to_string());
    out.push_str(&format!(
        "draft created: id {}, server_id {}\n",
        id,
        sanitize_cell(&output.server_id)
    ));
    out.push_str(&format!(
        "Folder: {} ({})\n",
        sanitize_cell(&output.folder),
        sanitize_cell(&output.folder_server_id)
    ));
    out.push_str(&format!("Subject: {}\n", sanitize_cell(&output.subject)));
    out.push_str(&format!("body_is_html={}\n", output.body_is_html));
    out.push_str(&format_attachments_line(&output.attachments));
    if let Some(warning) = &output.warning {
        out.push_str(&format!("warning: {}\n", sanitize_cell(warning)));
    }
    if let Some(reply) = &output.reply {
        append_reply_human(&mut out, reply, output.warning.as_deref());
    }
    out
}

fn format_draft_edit_output(output: &DraftEditOutput) -> String {
    let mut out = String::new();
    let id = output
        .id
        .map(|value| value.to_string())
        .unwrap_or_else(|| "(not saved locally)".to_string());
    out.push_str(&format!(
        "draft edited: id {}, new server_id {}, old server_id {}\n",
        id,
        sanitize_cell(&output.server_id),
        sanitize_cell(&output.old_server_id)
    ));
    out.push_str(&format!("old_draft_deleted={}\n", output.old_draft_deleted));
    out.push_str(&format!(
        "Folder: {} ({})\n",
        sanitize_cell(&output.folder),
        sanitize_cell(&output.folder_server_id)
    ));
    out.push_str(&format!("Subject: {}\n", sanitize_cell(&output.subject)));
    out.push_str(&format!("body_is_html={}\n", output.body_is_html));
    out.push_str(&format_attachments_line(&output.attachments));
    if let Some(warning) = &output.warning {
        out.push_str(&format!("warning: {}\n", sanitize_cell(warning)));
    }
    if let Some(reply) = &output.reply {
        append_reply_human(&mut out, reply, output.warning.as_deref());
    }
    out
}

fn format_draft_delete_output(output: &DraftDeleteOutput) -> String {
    let mut out = String::new();
    if output.deleted {
        out.push_str(&format!(
            "draft deleted: id {}, server_id {}\n",
            output.id,
            sanitize_cell(&output.server_id)
        ));
    } else {
        out.push_str(&format!(
            "draft local row removed: id {}, server_id {}\n",
            output.id,
            sanitize_cell(&output.server_id)
        ));
    }
    out.push_str(&format!(
        "Folder: {} ({})\n",
        sanitize_cell(&output.folder),
        sanitize_cell(&output.folder_server_id)
    ));
    out.push_str(&format!("deleted={}\n", output.deleted));
    out.push_str(&format!("local_removed={}\n", output.local_removed));
    if let Some(warning) = &output.warning {
        out.push_str(&format!("warning: {}\n", sanitize_cell(warning)));
    }
    out
}

fn format_draft_send_output(output: &DraftSendOutput) -> String {
    let mut out = String::new();
    if output.dry_run {
        out.push_str("dry run: draft send plan, not sent\n");
    } else {
        out.push_str(&format!("sent={}\n", output.sent));
        out.push_str(&format!("draft_deleted={}\n", output.draft_deleted));
        out.push_str(&format!("local_removed={}\n", output.local_removed));
    }
    out.push_str(&format!(
        "Draft: id {}, server_id {}\n",
        output.id,
        sanitize_cell(&output.server_id)
    ));
    out.push_str(&format!(
        "Folder: {} ({})\n",
        sanitize_cell(&output.folder),
        sanitize_cell(&output.folder_server_id)
    ));
    if output.to.is_empty() {
        out.push_str("To: (none)\n");
    } else {
        let to: Vec<String> = output.to.iter().map(|addr| sanitize_cell(addr)).collect();
        out.push_str(&format!("To: {}\n", to.join(", ")));
    }
    if output.cc.is_empty() {
        out.push_str("Cc: (none)\n");
    } else {
        let cc: Vec<String> = output.cc.iter().map(|addr| sanitize_cell(addr)).collect();
        out.push_str(&format!("Cc: {}\n", cc.join(", ")));
    }
    // Bcc 永远只显示数量，不展示地址。
    out.push_str(&format!("Bcc: {} recipient(s)\n", output.bcc_count));
    out.push_str(&format!("Subject: {}\n", sanitize_cell(&output.subject)));
    out.push_str(&format!("body_is_html={}\n", output.body_is_html));
    out.push_str(&format_attachments_line(&output.attachments));
    if let Some(mode) = &output.mode {
        out.push_str(&format!("Mode: {}\n", sanitize_cell(mode)));
    }
    if let Some(warning) = &output.warning {
        out.push_str(&format!("warning: {}\n", sanitize_cell(warning)));
    }
    if let Some(reply) = &output.reply {
        append_reply_human(&mut out, reply, output.warning.as_deref());
    }
    out
}

fn resolve_optional_body_text(
    body: Option<&str>,
    body_file: Option<&Path>,
) -> Result<Option<String>> {
    match (body, body_file) {
        (Some(text), None) => Ok(Some(text.to_string())),
        (None, Some(path)) if path == Path::new("-") => {
            let mut text = String::new();
            std::io::stdin().lock().read_to_string(&mut text)?;
            Ok(Some(text))
        }
        (None, Some(path)) => std::fs::read_to_string(path).map(Some).map_err(|err| {
            Error::InvalidInput(format!(
                "failed to read body file {}: {err}",
                path.display()
            ))
        }),
        (None, None) => Ok(None),
        (Some(_), Some(_)) => Err(Error::InvalidInput(
            "--body and --body-file cannot be used together".to_string(),
        )),
    }
}

fn reject_draft_bcc(command: &str, bcc: &[String]) -> Result<()> {
    if bcc.is_empty() {
        return Ok(());
    }
    Err(Error::InvalidInput(format!(
        "draft {command} does not support --bcc (EAS Sync does not return Bcc); \
         use `eas-cli draft send <TARGET> --bcc <ADDR>` when sending the draft"
    )))
}

fn run_draft_action(config_path: &Path, action: DraftAction, json: bool) -> Result<()> {
    let text = match action {
        DraftAction::New {
            to,
            cc,
            bcc,
            reply_to,
            all,
            no_quote,
            subject,
            body,
            body_file,
            html,
            attach,
        } => execute_draft_new(
            config_path,
            &DraftNewInput {
                to,
                cc,
                bcc,
                reply_to,
                all,
                no_quote,
                subject,
                body,
                body_file,
                html,
                attach,
            },
            json,
        )?,
        DraftAction::Import { file, fix_from } => {
            execute_draft_import(config_path, &file, fix_from, json)?
        }
        DraftAction::Edit {
            target,
            to,
            cc,
            bcc,
            subject,
            body,
            body_file,
            html,
            text,
            attach,
            no_attach,
            by_id,
        } => execute_draft_edit(
            config_path,
            &DraftEditInput {
                target,
                to,
                cc,
                bcc,
                subject,
                body,
                body_file,
                html,
                text,
                attach,
                no_attach,
                by_id,
            },
            json,
        )?,
        DraftAction::Send {
            target,
            bcc,
            sign,
            encrypt,
            pfx,
            pfx_pass_stdin,
            dry_run,
            by_id,
        } => execute_draft_send(
            config_path,
            &DraftSendInput {
                target,
                bcc,
                sign,
                encrypt,
                pfx,
                pfx_pass_stdin,
                dry_run,
                by_id,
            },
            json,
        )?,
        DraftAction::Delete {
            target,
            by_id,
            local,
        } => execute_draft_delete(
            config_path,
            &DraftDeleteInput {
                target,
                by_id,
                local,
            },
            json,
        )?,
    };
    print!("{text}");
    Ok(())
}

fn execute_draft_new(config_path: &Path, input: &DraftNewInput, json: bool) -> Result<String> {
    reject_draft_bcc("new", &input.bcc)?;
    if input.to.is_none()
        && input.cc.is_none()
        && input.subject.is_none()
        && input.body.is_none()
        && input.body_file.is_none()
        && input.attach.is_empty()
        && input.reply_to.is_none()
    {
        return Err(Error::InvalidInput(
            "draft new requires at least one field (--to/--cc/--subject/--body/--body-file/--attach/--reply-to)"
                .to_string(),
        ));
    }
    let to_override = reply_service::parse_explicit_override("--to", input.to.as_deref())?;
    let cc_override = reply_service::parse_explicit_override("--cc", input.cc.as_deref())?;
    let config = config::load(config_path)?;
    let account = config.require_account()?;
    let user_body = resolve_optional_body_text(input.body.as_deref(), input.body_file.as_deref())?;
    let store = open_store()?;
    let local = local_account(&store, account)?;
    let sync_options = sync_service::SyncOptions::from_sync_config(&config.sync);

    let output = if let Some(reply_to) = &input.reply_to {
        let message = reply_service::resolve_local_message_for_reply(&store, local.id, reply_to)?;
        let lazy = LazyTransport::new(account);
        let ctx = reply_service::build_context(&store, &lazy, local.id, &message, false)?;
        let recipients = reply_service::derive_recipients(
            &ctx,
            &account.email,
            input.all,
            to_override,
            cc_override,
            true,
            false,
        )?;
        let quote =
            reply_service::quote_body_for_reply(&store, &lazy, &ctx, false, input.no_quote)?;
        let body = reply_service::compose_reply_body(
            user_body.as_deref(),
            quote.body.as_deref(),
            input.html,
            input.no_quote,
            ctx.original_received_at.as_deref(),
            ctx.resolved_from.as_deref(),
        );
        let subject = input
            .subject
            .clone()
            .unwrap_or_else(|| reply_service::reply_subject(ctx.original_subject.as_deref()));
        let warnings_before_outcome = reply_service::combine_warnings(&[
            ctx.warnings.clone(),
            recipients.warnings.clone(),
            quote.warnings.clone(),
        ]);
        let params = draft_service::DraftNewParams {
            to: recipients.to,
            cc: recipients.cc,
            subject,
            body,
            html: input.html,
            attachments: input.attach.clone(),
            in_reply_to: ctx.in_reply_to.clone(),
            references: ctx.references.clone(),
        };
        // 本地校验/附件读取/MIME 构造在首次联网/取密码前完成。
        let prepared = draft_service::prepare_new(&store, local.id, &account.email, &params)?;
        let outcome = draft_service::execute_new(&store, &lazy, &prepared, &sync_options)?;
        let mut output = DraftNewOutput::from_outcome(&outcome);
        let mut warnings = warnings_before_outcome;
        if let Some(warning) = &outcome.warning {
            warnings.push(warning.clone());
        }
        let warnings = reply_service::merge_warnings(warnings.iter().map(String::as_str));
        output.reply = Some(ReplyOutputFields::from_context(&ctx, warnings));
        output
    } else {
        let params = draft_service::DraftNewParams {
            to: to_override.unwrap_or_default(),
            cc: cc_override.unwrap_or_default(),
            subject: input.subject.clone().unwrap_or_default(),
            body: user_body.unwrap_or_default(),
            html: input.html,
            attachments: input.attach.clone(),
            in_reply_to: None,
            references: Vec::new(),
        };
        // 本地校验/附件读取/MIME 构造在取密码前完成。
        let prepared = draft_service::prepare_new(&store, local.id, &account.email, &params)?;
        let (_source, password) = keychain::resolve_password(&account.email)?;
        let transport = Transport::new(TransportConfig::from_account(account, &password));
        let outcome = draft_service::execute_new(&store, &transport, &prepared, &sync_options)?;
        DraftNewOutput::from_outcome(&outcome)
    };
    if json {
        Ok(format!("{}\n", to_json(&output)?))
    } else {
        Ok(format_draft_new_output(&output))
    }
}

fn execute_draft_import(
    config_path: &Path,
    file: &Path,
    fix_from: bool,
    json: bool,
) -> Result<String> {
    // 文件读取/结构/From 校验全部在本地存储、凭据与网络之前完成。
    let raw = eml_import::read_raw_eml_file(file)?;
    eml_import::validate_raw_eml(&raw)?;
    let config = config::load(config_path)?;
    let account = config.require_account()?;
    let prepared_eml = eml_import::prepare_raw_eml(&raw, &account.email, fix_from)?;
    let store = open_store()?;
    let local = local_account(&store, account)?;
    let sync_options = sync_service::SyncOptions::from_sync_config(&config.sync);
    let prepared = draft_service::prepare_import(&store, local.id, &account.email, prepared_eml)?;
    let lazy = LazyTransport::new(account);
    let outcome = draft_service::execute_import(&store, &lazy, &prepared, &sync_options)?;
    let output = DraftImportOutput {
        operation: "draft_import",
        id: outcome.message_id,
        server_id: outcome.server_id,
        bytes: outcome.bytes,
        from_corrected: outcome.from_corrected,
        from_original: outcome.from_original,
        from_final: outcome.from_final,
        note: DRAFT_IMPORT_NOTE,
        warning: outcome.warning,
    };
    if json {
        Ok(format!("{}\n", to_json(&output)?))
    } else {
        Ok(format_draft_import_output(&output))
    }
}

fn execute_draft_edit(config_path: &Path, input: &DraftEditInput, json: bool) -> Result<String> {
    reject_draft_bcc("edit", &input.bcc)?;
    if input.html && input.text {
        return Err(Error::InvalidInput(
            "--html and --text cannot be used together".to_string(),
        ));
    }
    if input.no_attach && !input.attach.is_empty() {
        return Err(Error::InvalidInput(
            "--attach and --no-attach cannot be used together".to_string(),
        ));
    }
    validate_target_input(&input.target, input.by_id)?;
    let config = config::load(config_path)?;
    let account = config.require_account()?;
    let body = resolve_optional_body_text(input.body.as_deref(), input.body_file.as_deref())?;
    let attachments = if input.no_attach {
        draft_service::DraftAttachmentEdit::Clear
    } else if !input.attach.is_empty() {
        draft_service::DraftAttachmentEdit::Replace(input.attach.clone())
    } else {
        draft_service::DraftAttachmentEdit::Keep
    };
    let html = if input.html {
        Some(true)
    } else if input.text {
        Some(false)
    } else {
        None
    };
    let edit_to = match &input.to {
        Some(values) => Some(reply_service::parse_explicit_addresses("--to", values)?),
        None => None,
    };
    let edit_cc = match &input.cc {
        Some(values) => Some(reply_service::parse_explicit_addresses("--cc", values)?),
        None => None,
    };
    let params = draft_service::DraftEditParams {
        to: edit_to,
        cc: edit_cc,
        subject: input.subject.clone(),
        body,
        html,
        attachments,
    };
    let store = open_store()?;
    let local = local_account(&store, account)?;
    // 本地校验/替换附件读取/字段与附件名校验在取密码前完成。
    let prepared = draft_service::prepare_edit(
        &store,
        local.id,
        &account.email,
        &input.target,
        input.by_id,
        &params,
    )?;
    let (_source, password) = keychain::resolve_password(&account.email)?;
    let transport = Transport::new(TransportConfig::from_account(account, &password));
    let sync_options = sync_service::SyncOptions::from_sync_config(&config.sync);
    let outcome = draft_service::execute_edit(&store, &transport, &prepared, &sync_options)?;
    let output = DraftEditOutput::from_outcome(&outcome);
    if json {
        Ok(format!("{}\n", to_json(&output)?))
    } else {
        Ok(format_draft_edit_output(&output))
    }
}

fn execute_draft_send(config_path: &Path, input: &DraftSendInput, json: bool) -> Result<String> {
    validate_target_input(&input.target, input.by_id)?;
    let config = config::load(config_path)?;
    let account = config.require_account()?;
    let mode = send_service::resolve_send_mode(input.sign, input.encrypt, &config.smime);
    let mut smime_config = config.smime.clone();
    if let Some(pfx) = &input.pfx {
        smime_config.pfx_path = Some(pfx.clone());
    }
    let uses_pfx_identity =
        (mode.needs_sign() || mode.needs_encrypt()) && smime_config.pfx_path.is_some();
    if input.pfx_pass_stdin {
        if input.dry_run {
            return Err(Error::Config(
                "--pfx-pass-stdin cannot be used with --dry-run (dry-run does not read PKCS#12 passwords)"
                    .to_string(),
            ));
        }
        if !uses_pfx_identity {
            return Err(Error::Config(
                "--pfx-pass-stdin requires S/MIME signing or encryption with a PKCS#12 identity (--pfx or [smime] pfx_path)"
                    .to_string(),
            ));
        }
    }
    let store = open_store()?;
    let local = local_account(&store, account)?;
    let plan = draft_service::prepare_send(
        &store,
        local.id,
        &account.email,
        &input.target,
        input.by_id,
        reply_service::parse_explicit_addresses("--bcc", &input.bcc)?,
    )?;
    if input.dry_run {
        let output = DraftSendOutput::from_plan(&plan, mode);
        return if json {
            Ok(format!("{}\n", to_json(&output)?))
        } else {
            Ok(format_draft_send_output(&output))
        };
    }
    let sync_options = sync_service::SyncOptions::from_sync_config(&config.sync);
    let pfx_password = if input.pfx_pass_stdin {
        Some(read_pfx_pass_stdin()?)
    } else {
        None
    };
    let (_source, password) = keychain::resolve_password(&account.email)?;
    let transport = Transport::new(TransportConfig::from_account(account, &password));
    let runner = SystemRunner;
    let now = chrono::Utc::now();
    let outcome = draft_service::execute_send(
        &store,
        &transport,
        &transport,
        &runner,
        &plan,
        mode,
        &smime_config,
        pfx_password.as_deref(),
        now,
        true,
        &sync_options,
    )?;
    let output = DraftSendOutput::from_outcome(&outcome);
    if json {
        Ok(format!("{}\n", to_json(&output)?))
    } else {
        Ok(format_draft_send_output(&output))
    }
}

fn execute_draft_delete(
    config_path: &Path,
    input: &DraftDeleteInput,
    json: bool,
) -> Result<String> {
    validate_target_input(&input.target, input.by_id)?;
    let config = config::load(config_path)?;
    let account = config.require_account()?;
    let store = open_store()?;
    let local = local_account(&store, account)?;
    let prepared = draft_service::prepare_delete(&store, local.id, &input.target, input.by_id)?;
    let outcome = if input.local {
        draft_service::execute_delete_local_only(&store, &prepared)?
    } else {
        let (_source, password) = keychain::resolve_password(&account.email)?;
        let transport = Transport::new(TransportConfig::from_account(account, &password));
        let sync_options = sync_service::SyncOptions::from_sync_config(&config.sync);
        draft_service::execute_delete(&store, &transport, &prepared, &sync_options)?
    };
    let output = DraftDeleteOutput::from_outcome(&outcome);
    if json {
        Ok(format!("{}\n", to_json(&output)?))
    } else {
        Ok(format_draft_delete_output(&output))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::SyncConfig;
    use crate::eas::transport::test_support::{MockResponse, MockServer};
    use crate::eas::transport::Scheme;
    use crate::service::watch::WatchReporter;
    use crate::store::NewMessage;
    use crate::wbxml::{self, tokens, WbxmlNode};
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;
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
    fn format_folder_rows_prints_five_tab_separated_columns_with_counts() {
        let mut stats = HashMap::new();
        stats.insert(
            "1".to_string(),
            FolderStats {
                total: 12,
                unread: 3,
            },
        );
        let text = format_folder_rows(&sample_folders(), &stats);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0], "1\t收件箱\t收件箱\t12\t3");
        assert_eq!(lines[1], "99\tCustom\tType(99)\t0\t0");
    }

    #[test]
    fn folder_rows_sanitize_control_chars_in_human_output() {
        let folders = vec![Folder {
            server_id: "1\u{7}".to_string(),
            parent_id: "0".to_string(),
            display_name: "收件\n箱\u{1b}[31m".to_string(),
            folder_type: 2,
        }];
        let text = format_folder_rows(&folders, &HashMap::new());
        assert_eq!(text.lines().count(), 1);
        assert!(!text.contains('\u{7}'));
        assert!(!text.contains('\u{1b}'));
        assert_eq!(text, "1\t收件 箱 [31m\t收件箱\t0\t0\n");
    }

    #[test]
    fn folder_rows_serialize_as_json_array() {
        let mut stats = HashMap::new();
        stats.insert(
            "1".to_string(),
            FolderStats {
                total: 5,
                unread: 2,
            },
        );
        let rows = folder_rows(&sample_folders(), &stats);
        let json = to_json(&rows).expect("json");
        let value: serde_json::Value = serde_json::from_str(&json).expect("parse json");
        let array = value.as_array().expect("JSON array");
        assert_eq!(array.len(), 2);
        assert_eq!(array[0]["server_id"], "1");
        assert_eq!(array[0]["parent_id"], "0");
        assert_eq!(array[0]["display_name"], "收件箱");
        assert_eq!(array[0]["type"], 2);
        assert_eq!(array[0]["type_name"], "收件箱");
        assert_eq!(array[0]["total"], 5);
        assert_eq!(array[0]["unread"], 2);
        assert_eq!(array[1]["type_name"], "Type(99)");
        assert_eq!(array[1]["total"], 0);
        assert_eq!(array[1]["unread"], 0);
    }

    #[test]
    fn folder_stats_handle_local_data_missing_account_and_missing_db() {
        let dir = std::env::temp_dir().join(format!(
            "eas-cli-main-test-{}-folder-stats",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("eas.db");
        let store = Store::open(&db_path).unwrap();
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
        let folder_id = folders[0].id;
        store
            .upsert_message(
                folder_id,
                &crate::store::NewMessage {
                    server_id: "1:a".to_string(),
                    read: false,
                    ..crate::store::NewMessage::default()
                },
            )
            .unwrap();
        store
            .upsert_message(
                folder_id,
                &crate::store::NewMessage {
                    server_id: "1:b".to_string(),
                    read: true,
                    ..crate::store::NewMessage::default()
                },
            )
            .unwrap();

        let stats = local_folder_stats(&store, "alice@example.com").unwrap();
        assert_eq!(
            stats.get("1"),
            Some(&FolderStats {
                total: 2,
                unread: 1
            })
        );
        // 无该账号数据 → 空统计（展示时 total/unread 为 0）。
        assert!(local_folder_stats(&store, "bob@example.com")
            .unwrap()
            .is_empty());
        assert!(load_folder_stats_optional(Some(&db_path), "alice@example.com").contains_key("1"));
        assert!(load_folder_stats_optional(Some(&db_path), "bob@example.com").is_empty());

        // DB 不存在 / 路径不存在 / 未给出路径都不报错，返回空统计。
        let missing = dir.join("missing.db");
        assert!(load_folder_stats_optional(Some(&missing), "alice@example.com").is_empty());
        assert!(load_folder_stats_optional(Some(&dir), "alice@example.com").is_empty());
        assert!(load_folder_stats_optional(None, "alice@example.com").is_empty());
        assert!(!missing.exists(), "stats loading must not create a DB");
        let _ = std::fs::remove_dir_all(&dir);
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
            "mail.example.com",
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
            smime: config::SmimeConfig::default(),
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
            "mail.example.com",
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
            "mail.example.com",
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

        let outcome = login_with(
            &path,
            "alice@example.com",
            "mail.example.com",
            "fake-pass-123",
            &factory,
            &store,
        )
        .expect("login should succeed");
        let account = outcome.account.clone();
        assert_eq!(account.email, "alice@example.com");
        assert_eq!(account.server, "mail.example.com");
        assert_eq!(account.device_type, "eascli");
        assert!(account.device_id.starts_with("eascli-"));
        assert_eq!(account.device_id.len(), "eascli-".len() + 8);
        assert!(account.device_id["eascli-".len()..]
            .chars()
            .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c)));
        assert!(config::is_valid_device_id(&account.device_id));
        assert!(!format!("{account:?}").contains("fake-pass-123"));
        assert!(outcome.replacement_notice.is_none());

        let saved = config::load(&path).expect("saved config");
        assert_eq!(saved.account.as_ref(), Some(&account));
        assert_eq!(saved.sync, SyncConfig::default());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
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
            smime: config::SmimeConfig::default(),
        };
        config::save(&existing, &path).unwrap();

        let server = MockServer::start(vec![MockResponse::ok(foldersync_response("1"))]);
        let (calls, store) = fake_keychain_store();
        let factory = http_factory(&server.host());
        let outcome = login_with(
            &path,
            "alice@example.com",
            "mail.example.com",
            "fake-pass-123",
            &factory,
            &store,
        )
        .expect("login should succeed");
        let account = outcome.account.clone();
        assert_eq!(account.device_id, "eascli-3f9a2c1d");
        assert_eq!(account.device_type, "customcli");
        assert_eq!(account.server, "mail.example.com");
        assert!(outcome.replacement_notice.is_none());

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
    fn login_with_other_account_replaces_account_with_new_device_id_and_notice() {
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
            smime: config::SmimeConfig::default(),
        };
        config::save(&existing, &path).unwrap();

        let server = MockServer::start(vec![MockResponse::ok(foldersync_response("1"))]);
        let (calls, store) = fake_keychain_store();
        let factory = http_factory(&server.host());
        let outcome = login_with(
            &path,
            "  ALICE@Example.com ",
            " Mail.Example.COM ",
            "fake-pass-123",
            &factory,
            &store,
        )
        .expect("login should succeed");
        // 不同账号：替换配置中的账号，生成新 device_id（保留设备级 device_type），并给出替换提示。
        assert_eq!(outcome.account.email, "alice@example.com");
        assert_eq!(outcome.account.server, "mail.example.com");
        assert_ne!(outcome.account.device_id, "eascli-3f9a2c1d");
        assert!(config::is_valid_device_id(&outcome.account.device_id));
        assert_eq!(outcome.account.device_type, "othercli");
        assert!(outcome
            .replacement_notice
            .as_deref()
            .is_some_and(|notice| notice.contains("bob@example.com")));
        assert_eq!(
            calls.borrow().as_slice(),
            &[("alice@example.com".to_string(), "fake-pass-123".to_string())]
        );
        let saved = config::load(&path).unwrap();
        assert_eq!(saved.account.as_ref(), Some(&outcome.account));
        let notice = existing
            .account_replacement_notice(&outcome.account.email)
            .expect("notice");
        assert!(notice.contains("bob@example.com"));
        assert!(notice.contains("alice@example.com"));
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
            "mail.example.com",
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
        assert!(err.to_string().contains("must not be empty"));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn login_with_rejects_bad_password_values_without_network() {
        let path = temp_config_path("login_bad_pw");
        let calls = Rc::new(RefCell::new(Vec::<(String, String)>::new()));
        let calls_clone = Rc::clone(&calls);
        let store = move |email: &str, pw: &str| -> Result<()> {
            calls_clone
                .borrow_mut()
                .push((email.to_string(), pw.to_string()));
            Ok(())
        };
        let factory = |_account: &AccountConfig, _pw: &str| -> Transport {
            panic!("transport must not be constructed for invalid password");
        };
        for bad in ["   ", "\t", "line\rbreak", "bad\u{0}pass"] {
            let err = login_with(
                &path,
                "alice@example.com",
                "mail.example.com",
                bad,
                &factory,
                &store,
            )
            .expect_err("bad password should fail");
            assert!(matches!(err, Error::Config(_)), "got {err:?}");
            assert!(
                !format!("{err} | {err:?}").contains(bad),
                "error leaked password value"
            );
            assert!(!path.exists());
            assert!(calls.borrow().is_empty());
        }
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn login_with_rejects_bad_inputs_before_network_or_writes() {
        let path = temp_config_path("login_bad_inputs");
        let factory = |_account: &AccountConfig, _pw: &str| -> Transport {
            panic!("transport must not be constructed for invalid login input");
        };
        let calls = Rc::new(RefCell::new(Vec::<(String, String)>::new()));
        let calls_clone = Rc::clone(&calls);
        let store = move |email: &str, pw: &str| -> Result<()> {
            calls_clone
                .borrow_mut()
                .push((email.to_string(), pw.to_string()));
            Ok(())
        };

        let bad_cases = [
            ("not-an-email", "mail.example.com", "invalid email address"),
            (
                "alice@example.com",
                "https://mail.example.com",
                "URL scheme",
            ),
            ("alice@example.com", "mail.example.com:443", "port"),
            ("alice@example.com", "mail.example.com/path", "path"),
            ("alice@example.com", "bad server", "whitespace"),
        ];
        for (email, server, needle) in bad_cases {
            let err = login_with(&path, email, server, "fake-secret-value", &factory, &store)
                .expect_err("invalid login input should fail");
            assert!(matches!(err, Error::Config(_)), "got {err:?}");
            let message = err.to_string();
            assert!(
                message.contains(needle),
                "case {email}/{server}: message={message}"
            );
            assert!(!message.contains("fake-secret-value"));
            assert!(!path.exists());
            assert!(calls.borrow().is_empty());
        }
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn read_password_line_reads_first_line_only_and_handles_eof() {
        let mut input = std::io::Cursor::new(b"first-line\nsecond-line\n".to_vec());
        assert_eq!(read_password_line(&mut input).unwrap(), "first-line");

        let mut crlf = std::io::Cursor::new(b"with-crlf\r\nignored".to_vec());
        assert_eq!(read_password_line(&mut crlf).unwrap(), "with-crlf");

        let mut no_newline = std::io::Cursor::new(b"only-line".to_vec());
        assert_eq!(read_password_line(&mut no_newline).unwrap(), "only-line");

        let mut empty_line = std::io::Cursor::new(b"\nsecond".to_vec());
        assert_eq!(read_password_line(&mut empty_line).unwrap(), "");

        let mut eof = std::io::Cursor::new(Vec::new());
        let err = read_password_line(&mut eof).expect_err("EOF should fail");
        assert!(matches!(err, Error::Config(_)), "got {err:?}");
        assert!(err.to_string().contains("--password-stdin"));
    }

    #[test]
    fn login_with_keychain_failure_keeps_existing_config_unchanged() {
        let path = temp_config_path("login_store_fail_existing");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let existing = config::AppConfig {
            account: Some(AccountConfig {
                email: "alice@example.com".to_string(),
                server: "old.example.com".to_string(),
                device_id: "eascli-3f9a2c1d".to_string(),
                device_type: "customcli".to_string(),
            }),
            sync: SyncConfig::default(),
            smime: config::SmimeConfig::default(),
        };
        config::save(&existing, &path).unwrap();
        let before = std::fs::read(&path).unwrap();

        let server = MockServer::start(vec![MockResponse::ok(foldersync_response("1"))]);
        let factory = http_factory(&server.host());
        let store = |_email: &str, _pw: &str| -> Result<()> {
            Err(Error::Config("fake keychain store failed".to_string()))
        };
        let err = login_with(
            &path,
            "alice@example.com",
            "mail.example.com",
            "fake-pass-123",
            &factory,
            &store,
        )
        .expect_err("store failure should propagate");
        assert!(matches!(err, Error::Config(_)));
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert!(!err.to_string().contains("fake-pass-123"));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    fn sample_stored_message(id: i64) -> StoredMessage {
        StoredMessage {
            id,
            folder_id: 1,
            server_id: format!("1:msg{id}"),
            subject: Some(
                "A very long subject line that should be truncated in the list table output"
                    .to_string(),
            ),
            from_addr: Some("Alice Example <alice@example.com>".to_string()),
            to_addrs: vec![
                "bob@example.com".to_string(),
                "carol@example.com".to_string(),
            ],
            cc_addrs: vec![],
            received_at: Some("2026-12-20T10:00:00.000Z".to_string()),
            read: false,
            importance: 1,
            message_class: Some("IPM.Note".to_string()),
            body_text: Some("Hello body".to_string()),
            body_state: "full".to_string(),
            body_html: None,
            html_state: "missing".to_string(),
            body_is_html: false,
            has_attachments: false,
            smime: None,
            attachments: vec![],
            internet_message_id: None,
            in_reply_to: None,
            references_header: None,
            reply_to_addr: None,
        }
    }

    fn persist_stored_message(store: &Store, message: StoredMessage) -> StoredMessage {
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
        let local_paths: Vec<Option<String>> = message
            .attachments
            .iter()
            .map(|attachment| attachment.local_path.clone())
            .collect();
        let id = store
            .upsert_message(
                folders[0].id,
                &NewMessage {
                    server_id: message.server_id,
                    subject: message.subject,
                    from_addr: message.from_addr,
                    to_addrs: message.to_addrs,
                    cc_addrs: message.cc_addrs,
                    received_at: message.received_at,
                    read: message.read,
                    importance: message.importance,
                    message_class: message.message_class,
                    body_text: message.body_text,
                    body_state: message.body_state,
                    has_attachments: !message.attachments.is_empty(),
                    smime: message.smime,
                    attachments: message
                        .attachments
                        .iter()
                        .map(|attachment| crate::store::NewAttachment {
                            display_name: attachment.display_name.clone(),
                            file_reference: attachment.file_reference.clone(),
                            size: attachment.size,
                            is_inline: attachment.is_inline,
                            content_id: attachment.content_id.clone(),
                        })
                        .collect(),
                    present: crate::eas::models::PresentFields::all(),
                },
            )
            .unwrap();
        let mut stored = store.get_message(id).unwrap().unwrap();
        if local_paths.iter().any(Option::is_some) {
            let identity = MessageIdentity::new(account_id, &stored);
            for (attachment, local_path) in stored.attachments.iter().zip(local_paths) {
                if let Some(local_path) = local_path {
                    assert!(store
                        .update_attachment_local_path(
                            &identity,
                            attachment.id,
                            &attachment.file_reference,
                            &local_path,
                        )
                        .unwrap());
                }
            }
            stored = store.get_message(id).unwrap().unwrap();
        }
        stored
    }

    #[test]
    fn truncation_and_width_helpers_handle_cjk() {
        assert_eq!(display_width("abc"), 3);
        assert_eq!(display_width("收件箱"), 6);
        assert_eq!(truncate_to_width("abcdef", 4), "abc…");
        assert_eq!(truncate_to_width("收件箱邮件", 5), "收件…");
        assert_eq!(truncate_to_width("abc", 4), "abc");
        assert_eq!(truncate_to_width("abc", 0), "");
        assert_eq!(pad_to_width("收件", 5), "收件 ");
        assert_eq!(sanitize_cell(" a\n b\t c "), "a b c");
    }

    #[test]
    fn format_message_table_has_seq_and_id_headers_truncated_subject_and_read_column() {
        let unread = sample_stored_message(1);
        let mut read = sample_stored_message(2);
        read.subject = Some("Short".to_string());
        read.read = true;
        read.received_at = Some("not-a-date".to_string());
        let rows = vec![
            SeqMessage {
                seq: 2,
                message: unread.clone(),
            },
            SeqMessage {
                seq: 1,
                message: read,
            },
        ];
        let table = format_message_table(&rows);
        let lines: Vec<&str> = table.lines().collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(
            lines[0].split_whitespace().collect::<Vec<_>>(),
            vec!["#", "id", "日期", "发件人", "主题", "已读"]
        );
        assert_eq!(
            lines[1].split_whitespace().take(2).collect::<Vec<_>>(),
            vec!["2", "1"]
        );
        assert!(lines[1].contains('…'));
        assert!(lines[1].ends_with("未读"));
        assert_eq!(
            lines[2].split_whitespace().take(2).collect::<Vec<_>>(),
            vec!["1", "2"]
        );
        assert!(lines[2].contains("Short"));
        assert!(lines[2].contains("not-a-date"));
        assert!(lines[2].ends_with("已读"));

        assert_eq!(format_message_table(&[]).lines().count(), 1);
    }

    #[test]
    fn show_output_formats_metadata_attachments_and_never_includes_body() {
        let mut message = sample_stored_message(5);
        message.folder_id = 3;
        message.body_text = Some("TOP SECRET BODY".to_string());
        message.has_attachments = true;
        message.read = true;
        message.importance = 2;
        message.smime = Some("encrypted".to_string());
        message.attachments = vec![StoredAttachment {
            id: 9,
            display_name: Some("report.pdf".to_string()),
            file_reference: "1:msg5:1".to_string(),
            size: Some(1234),
            is_inline: false,
            content_id: None,
            local_path: None,
        }];
        let output = ShowOutput {
            seq: 2,
            id: message.id,
            folder_id: 3,
            folder_name: "收件箱",
            folder_server_id: "1",
            server_id: &message.server_id,
            received_at: message.received_at.as_deref(),
            from_addr: message.from_addr.as_deref(),
            to_addrs: &message.to_addrs,
            cc_addrs: &message.cc_addrs,
            subject: message.subject.as_deref(),
            read: message.read,
            importance: message.importance,
            message_class: message.message_class.as_deref(),
            body_state: &message.body_state,
            has_attachments: message.has_attachments,
            smime: message.smime.as_deref(),
            smime_hint: read_service::smime_hint(&message),
            attachments: &message.attachments,
        };
        let json = to_json(&output).expect("show json");
        assert!(!json.contains("TOP SECRET BODY"), "{json}");
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["seq"], 2);
        assert_eq!(value["id"], 5);
        assert_eq!(value["server_id"], "1:msg5");
        assert_eq!(value["folder_id"], 3);
        assert_eq!(value["folder_name"], "收件箱");
        assert_eq!(value["folder_server_id"], "1");
        assert_eq!(value["received_at"], "2026-12-20T10:00:00.000Z");
        assert_eq!(value["from_addr"], "Alice Example <alice@example.com>");
        assert_eq!(value["to_addrs"][0], "bob@example.com");
        assert_eq!(value["to_addrs"][1], "carol@example.com");
        assert_eq!(value["cc_addrs"].as_array().unwrap().len(), 0);
        assert!(value["subject"].as_str().unwrap().contains("long subject"));
        assert_eq!(value["read"], true);
        assert_eq!(value["importance"], 2);
        assert_eq!(value["message_class"], "IPM.Note");
        assert_eq!(value["body_state"], "full");
        assert_eq!(value["has_attachments"], true);
        assert_eq!(value["smime"], "encrypted");
        assert_eq!(value["smime_hint"], "S/MIME encrypted message");
        assert_eq!(value["attachments"][0]["id"], 9);
        assert_eq!(value["attachments"][0]["display_name"], "report.pdf");
        assert_eq!(value["attachments"][0]["file_reference"], "1:msg5:1");
        assert_eq!(value["attachments"][0]["size"], 1234);
        assert!(value.get("body_text").is_none());
        assert!(value.get("body").is_none());

        let human = format_show_output(&output);
        assert!(!human.contains("TOP SECRET BODY"), "{human}");
        assert!(human.contains("seq: 2\n"));
        assert!(human.contains("id: 5\n"));
        assert!(human.contains("server_id: 1:msg5\n"));
        assert!(human.contains("folder_id: 3\n"));
        assert!(human.contains("folder_name: 收件箱\n"));
        assert!(human.contains("folder_server_id: 1\n"));
        assert!(human.contains("to_addrs: bob@example.com, carol@example.com\n"));
        assert!(human.contains("cc_addrs: -\n"));
        assert!(human.contains("read: true\n"));
        assert!(human.contains("importance: 2\n"));
        assert!(human.contains("body_state: full\n"));
        assert!(human.contains("has_attachments: true\n"));
        assert!(human.contains("smime: encrypted\n"));
        assert!(human.contains("attachments: 1\n"));
        assert!(human.contains("report.pdf"));
    }

    #[test]
    fn show_output_renders_import_incomplete_empty_and_attachment_only_state() {
        let mut message = sample_stored_message(9);
        message.subject = Some("imported empty".to_string());
        message.body_text = None;
        message.body_state = crate::store::BODY_STATE_IMPORT_INCOMPLETE.to_string();
        message.has_attachments = true;
        let output = ShowOutput {
            seq: 1,
            id: message.id,
            folder_id: message.folder_id,
            folder_name: "草稿箱",
            folder_server_id: "2",
            server_id: &message.server_id,
            received_at: message.received_at.as_deref(),
            from_addr: message.from_addr.as_deref(),
            to_addrs: &message.to_addrs,
            cc_addrs: &message.cc_addrs,
            subject: message.subject.as_deref(),
            read: message.read,
            importance: message.importance,
            message_class: message.message_class.as_deref(),
            body_state: &message.body_state,
            has_attachments: message.has_attachments,
            smime: message.smime.as_deref(),
            smime_hint: read_service::smime_hint(&message),
            attachments: &message.attachments,
        };
        let json = to_json(&output).expect("show json");
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["body_state"], "import-incomplete");
        assert_eq!(value["has_attachments"], true);
        assert_eq!(value["folder_name"], "草稿箱");
        let human = format_show_output(&output);
        assert!(human.contains("body_state: import-incomplete\n"), "{human}");
        assert!(human.contains("has_attachments: true\n"), "{human}");
        assert!(human.contains("subject: "), "{human}");
    }

    #[test]
    fn format_message_detail_prints_headers_date_attachments_and_body() {
        let mut message = sample_stored_message(7);
        message.received_at = Some("not-a-date".to_string());
        message.attachments = vec![crate::store::StoredAttachment {
            id: 1,
            display_name: Some("smime.p7m".to_string()),
            file_reference: "ref".to_string(),
            size: None,
            is_inline: false,
            content_id: None,
            local_path: None,
        }];
        message.body_text = None;
        let hint = read_service::smime_hint(&message);
        assert!(hint.is_some());
        let detail = format_message_detail(&message, hint);
        assert!(detail.contains("ID: 7 (ServerId: 1:msg7)"));
        assert!(detail.contains("From: Alice Example <alice@example.com>"));
        assert!(detail.contains("To: bob@example.com, carol@example.com"));
        assert!(detail.contains("Cc: -"));
        assert!(detail.contains("Subject: A very long subject"));
        assert!(detail.contains("Date: not-a-date"));
        assert!(detail.contains("Attachments: 1"));
        assert!(detail.contains("Note: S/MIME encrypted"));
        assert!(detail.contains("(empty body)"));

        // RFC3339 UTC 会转换为本地时区显示。
        message.received_at = Some("2026-12-20T10:00:00Z".to_string());
        let local = format_received_local(message.received_at.as_deref(), "%Y-%m-%d %H:%M:%S %:z");
        assert!(local.starts_with("2026-12-20 ") || local.starts_with("2026-12-21 "));
        assert_eq!(format_received_local(None, "%Y"), "-");
    }

    #[test]
    fn format_message_detail_with_smime_shows_status_signer_and_decrypted_body() {
        let mut message = sample_stored_message(8);
        message.attachments = vec![StoredAttachment {
            id: 1,
            display_name: Some("smime.p7m".to_string()),
            file_reference: "ref-p7m".to_string(),
            size: Some(3),
            is_inline: false,
            content_id: None,
            local_path: None,
        }];
        message.body_text = None;
        let hint = read_service::smime_hint(&message);
        let result = SmimeResult {
            kind: SmimeKind::Encrypted,
            status: SmimeStatus::DecryptedAndVerified,
            backend: Some(crate::smime::SmimeBackend::OpensslPfx),
            signer: Some(crate::smime::SignerInfo {
                subject: Some("CN=Alice, emailAddress=alice@example.com".to_string()),
                issuer: Some("CN=Test CA".to_string()),
                email: Some("alice@example.com".to_string()),
            }),
            body_text: Some("Decrypted body line".to_string()),
            warning: Some("certificate chain was not verified".to_string()),
            error: None,
            body_authoritative: false,
            inner: None,
        };
        let detail = format_message_detail_with_smime(&message, hint, Some(&result));
        assert!(detail.contains("ID: 8 (ServerId: 1:msg8)"));
        assert!(detail.contains("S/MIME: encrypted; decrypted; signature valid; signer: CN=Alice"));
        assert!(detail.contains("S/MIME warning: certificate chain was not verified"));
        assert!(detail.contains("Decrypted body line"));
        assert!(!detail.contains("Note: S/MIME encrypted"));
        assert!(!detail.contains("(empty body)"));
        // 状态行位于头部下方、正文上方。
        let status_pos = detail.find("S/MIME: encrypted").unwrap();
        let body_pos = detail.find("Decrypted body line").unwrap();
        assert!(status_pos < body_pos);

        // 解密失败/不可用时保留旧提示并输出 S/MIME error。
        let failed = SmimeResult {
            kind: SmimeKind::Encrypted,
            status: SmimeStatus::Unverified,
            backend: None,
            signer: None,
            body_text: None,
            warning: None,
            error: Some("failed to decrypt: keychain locked".to_string()),
            body_authoritative: false,
            inner: None,
        };
        let detail = format_message_detail_with_smime(&message, hint, Some(&failed));
        assert!(detail.contains("S/MIME: encrypted; unverified"));
        assert!(detail.contains("S/MIME error: failed to decrypt"));
        assert!(detail.contains("Note: S/MIME encrypted"));
        assert!(detail.contains("(empty body)"));

        // 无 smime 结果时与旧格式一致。
        assert_eq!(
            format_message_detail_with_smime(&message, hint, None),
            format_message_detail(&message, hint)
        );
    }

    #[test]
    fn opaque_authoritative_empty_body_suppresses_cached_body_and_html() {
        let mut message = sample_stored_message(9);
        message.body_text = Some("stale external body".to_string());
        message.body_html = Some("<p>stale external html</p>".to_string());
        message.html_state = "full".to_string();
        let hint = read_service::smime_hint(&message);
        let authoritative = SmimeResult {
            kind: SmimeKind::Signed,
            status: SmimeStatus::Verified,
            backend: Some(crate::smime::SmimeBackend::Openssl),
            signer: None,
            body_text: None,
            warning: None,
            error: None,
            body_authoritative: true,
            inner: None,
        };
        let detail = format_message_detail_with_smime(&message, hint, Some(&authoritative));
        assert!(
            detail.contains("S/MIME: signed; signature valid"),
            "{detail}"
        );
        assert!(detail.contains("(empty body)"), "{detail}");
        assert!(!detail.contains("stale external body"), "{detail}");

        let html_detail = format_html_message_detail(&message, hint, Some(&authoritative));
        assert!(html_detail.contains("(empty body)"), "{html_detail}");
        assert!(
            !html_detail.contains("stale external html"),
            "{html_detail}"
        );
        assert!(
            !html_detail.contains("stale external body"),
            "{html_detail}"
        );

        let authoritative_body = SmimeResult {
            body_text: Some("Verified embedded body".to_string()),
            ..authoritative
        };
        let html_detail = format_html_message_detail(&message, hint, Some(&authoritative_body));
        assert!(
            html_detail.contains("Verified embedded body"),
            "{html_detail}"
        );
        assert!(
            !html_detail.contains("stale external html"),
            "{html_detail}"
        );
        assert!(
            !html_detail.contains("stale external body"),
            "{html_detail}"
        );
    }

    #[test]
    fn encrypted_authoritative_body_suppresses_cached_body_and_html() {
        let mut message = sample_stored_message(10);
        message.body_text = Some("stale external body".to_string());
        message.body_html = Some("<p>stale external html</p>".to_string());
        message.html_state = "full".to_string();
        let hint = read_service::smime_hint(&message);
        let authoritative = SmimeResult {
            kind: SmimeKind::Encrypted,
            status: SmimeStatus::DecryptedAndVerified,
            backend: Some(crate::smime::SmimeBackend::Openssl),
            signer: None,
            body_text: None,
            warning: None,
            error: None,
            body_authoritative: true,
            inner: None,
        };
        let detail = format_message_detail_with_smime(&message, hint, Some(&authoritative));
        assert!(
            detail.contains("S/MIME: encrypted; decrypted; signature valid"),
            "{detail}"
        );
        assert!(detail.contains("(empty body)"), "{detail}");
        assert!(!detail.contains("stale external body"), "{detail}");
        let html_detail = format_html_message_detail(&message, hint, Some(&authoritative));
        assert!(html_detail.contains("(empty body)"), "{html_detail}");
        assert!(
            !html_detail.contains("stale external html"),
            "{html_detail}"
        );
        assert!(
            !html_detail.contains("stale external body"),
            "{html_detail}"
        );
    }

    #[test]
    fn smime_status_line_covers_all_statuses() {
        let base = SmimeResult {
            kind: SmimeKind::Signed,
            status: SmimeStatus::Verified,
            backend: Some(crate::smime::SmimeBackend::Openssl),
            signer: Some(crate::smime::SignerInfo {
                subject: None,
                issuer: None,
                email: Some("alice@example.com".to_string()),
            }),
            body_text: None,
            warning: None,
            error: None,
            body_authoritative: false,
            inner: None,
        };
        assert_eq!(
            format_smime_status_line(&base),
            "S/MIME: signed; signature valid; signer: alice@example.com"
        );
        for (status, expected) in [
            (
                SmimeStatus::DecryptedAndVerified,
                "decrypted; signature valid",
            ),
            (SmimeStatus::Decrypted, "encrypted; decrypted"),
            (
                SmimeStatus::VerificationFailed,
                "signature verification failed",
            ),
            (SmimeStatus::Unverified, "unverified"),
        ] {
            let mut result = base.clone();
            result.kind = SmimeKind::Encrypted;
            result.status = status;
            result.signer = None;
            let line = format_smime_status_line(&result);
            assert!(line.contains(expected), "line={line}");
        }
    }

    #[test]
    fn format_sync_outcome_prints_counts_key_and_max_pages_hint() {
        let outcome = sync_service::SyncOutcome {
            folders: vec![
                sync_service::FolderSyncSummary {
                    folder_id: 1,
                    folder: "收件箱".to_string(),
                    server_id: "1".to_string(),
                    folder_type: 2,
                    adds: 3,
                    updates: 1,
                    deletes: 2,
                    pages: 4,
                    final_sync_key: Some("12".to_string()),
                    hit_max_pages: false,
                    rebootstrapped: true,
                },
                sync_service::FolderSyncSummary {
                    folder_id: 2,
                    folder: "已发送".to_string(),
                    server_id: "3".to_string(),
                    folder_type: 5,
                    adds: 0,
                    updates: 0,
                    deletes: 0,
                    pages: 2,
                    final_sync_key: None,
                    hit_max_pages: true,
                    rebootstrapped: false,
                },
            ],
            elapsed_ms: 250,
        };
        let text = format_sync_outcome(&outcome);
        assert!(text.contains(
            "收件箱 (1): adds=3 updates=1 deletes=2 pages=4 sync_key=12 (re-bootstrapped)"
        ));
        assert!(text.contains("已发送 (3): adds=0 updates=0 deletes=0 pages=2 sync_key=-"));
        assert!(text.contains("(250 ms)"));
        assert!(text.contains("max_pages"));
        assert_eq!(
            format_sync_outcome(&sync_service::SyncOutcome {
                folders: vec![],
                elapsed_ms: 0,
            }),
            "no mail folders to sync\n"
        );

        // JSON schema 含非负整数 elapsed_ms。
        let json = to_json(&outcome).expect("sync json");
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["elapsed_ms"], 250);
        assert!(value["elapsed_ms"].is_u64());
    }

    #[test]
    fn sync_quiet_and_json_output_modes() {
        let outcome = sync_service::SyncOutcome {
            folders: vec![],
            elapsed_ms: 7,
        };
        // --quiet 抑制进度与 human 汇总。
        assert!(!sync_progress_enabled(false, true));
        assert!(!sync_progress_enabled(true, true));
        assert!(!sync_progress_enabled(true, false));
        assert!(sync_progress_enabled(false, false));

        assert!(sync_output_text(&outcome, false, true)
            .expect("render")
            .is_none());
        let human = sync_output_text(&outcome, false, false)
            .expect("render")
            .expect("human output");
        assert!(human.contains("no mail folders to sync"));
        // --json 与 --quiet 同用仍输出 JSON。
        let json = sync_output_text(&outcome, true, true)
            .expect("render")
            .expect("json output");
        let value: serde_json::Value = serde_json::from_str(&json).expect("valid json");
        assert_eq!(value["elapsed_ms"], 7);
        let json = sync_output_text(&outcome, true, false)
            .expect("render")
            .expect("json output");
        assert!(json.contains("\"elapsed_ms\": 7"));
    }
    fn sample_watch_events() -> Vec<watch_service::WatchEvent> {
        vec![
            watch_service::WatchEvent::Started {
                heartbeat: 60,
                folders: vec![watch_service::WatchFolder {
                    server_id: "1".to_string(),
                    name: "收件箱".to_string(),
                }],
            },
            watch_service::WatchEvent::Sync {
                folder_server_id: "1".to_string(),
                summary: sync_service::FolderSyncSummary {
                    folder_id: 1,
                    folder: "收件箱".to_string(),
                    server_id: "1".to_string(),
                    folder_type: 2,
                    adds: 2,
                    updates: 1,
                    deletes: 0,
                    pages: 1,
                    final_sync_key: Some("11".to_string()),
                    hit_max_pages: false,
                    rebootstrapped: false,
                },
            },
            watch_service::WatchEvent::NoChanges,
        ]
    }
    fn memory_watch_output(json: bool, quiet: bool) -> WatchOutput<Vec<u8>, Vec<u8>> {
        WatchOutput {
            json,
            quiet,
            out: Vec::new(),
            err: Vec::new(),
        }
    }
    #[test]
    fn watch_output_json_writes_valid_ndjson_even_with_quiet() {
        let events = sample_watch_events();
        for quiet in [false, true] {
            let mut output = memory_watch_output(true, quiet);
            for event in &events {
                output.event(event).expect("event");
            }
            output.progress("syncing 收件箱 (1)...");
            output.warning("ignored 999");
            assert!(
                output.err.starts_with(b"warning:"),
                "json mode must not print human startup/progress: {}",
                String::from_utf8_lossy(&output.err)
            );
            let text = String::from_utf8(output.out).expect("utf8 stdout");
            let lines: Vec<&str> = text.lines().collect();
            assert_eq!(lines.len(), events.len());
            let parsed: Vec<serde_json::Value> = lines
                .iter()
                .map(|line| serde_json::from_str(line).expect("valid NDJSON line"))
                .collect();
            assert_eq!(parsed[0]["event"], "started");
            assert_eq!(parsed[0]["heartbeat"], 60);
            assert_eq!(parsed[0]["folders"][0]["server_id"], "1");
            assert_eq!(parsed[1]["event"], "sync");
            assert_eq!(parsed[1]["folder_server_id"], "1");
            assert_eq!(parsed[1]["summary"]["adds"], 2);
            assert_eq!(parsed[1]["summary"]["pages"], 1);
            assert_eq!(parsed[2]["event"], "no_changes");
            assert!(text.ends_with('\n'));
        }
    }
    #[test]
    fn watch_output_human_quiet_suppresses_started_sync_and_progress() {
        let mut output = memory_watch_output(false, true);
        for event in sample_watch_events() {
            output.event(&event).expect("event");
        }
        output.progress("syncing 收件箱 (1)...");
        output.warning("ignored 999");
        assert!(
            output.out.is_empty(),
            "quiet must suppress stdout summaries"
        );
        let err = String::from_utf8(output.err).expect("utf8 stderr");
        assert!(!err.contains("watching"), "{err}");
        assert!(!err.contains("adds="), "{err}");
        assert!(!err.contains("syncing"), "{err}");
        assert!(err.contains("warning: ignored 999"), "{err}");
    }
    #[test]
    fn watch_output_human_prints_started_to_stderr_and_summary_to_stdout() {
        let mut output = memory_watch_output(false, false);
        for event in sample_watch_events() {
            output.event(&event).expect("event");
        }
        output.progress("syncing 收件箱 (1)...");
        let out = String::from_utf8(output.out).expect("utf8 stdout");
        let err = String::from_utf8(output.err).expect("utf8 stderr");
        assert!(err.contains("watching 1 folder(s)"), "{err}");
        assert!(err.contains("收件箱 (1)"), "{err}");
        assert!(err.contains("heartbeat=60s"), "{err}");
        assert!(err.contains("syncing 收件箱 (1)..."), "{err}");
        assert!(
            out.contains("收件箱 (1): adds=2 updates=1 deletes=0 pages=1"),
            "{out}"
        );
        assert!(out.contains("no changes"), "{out}");
    }
    #[test]
    fn watch_transport_configs_set_ping_timeout_and_keep_sync_default() {
        let account = AccountConfig {
            email: "alice@example.com".to_string(),
            server: "mail.example.com".to_string(),
            device_id: "eascli-12345678".to_string(),
            device_type: "eascli".to_string(),
        };
        for heartbeat in [60u32, 300, 8000] {
            let (ping_config, sync_config) =
                watch_transport_configs(&account, "fake-secret", heartbeat);
            assert_eq!(
                ping_config.timeout,
                std::time::Duration::from_secs(u64::from(heartbeat) + 15)
            );
            assert_eq!(ping_config.timeout, watch_ping_timeout(heartbeat));
            assert_eq!(sync_config.timeout, crate::eas::transport::DEFAULT_TIMEOUT);
            assert_eq!(sync_config.timeout, Duration::from_secs(30));
            assert_eq!(ping_config.server, sync_config.server);
            assert_eq!(ping_config.email, sync_config.email);
            assert_eq!(ping_config.device_id, sync_config.device_id);
            assert_eq!(ping_config.max_retries, sync_config.max_retries);
            assert!(!format!("{ping_config:?}").contains("fake-secret"));
            assert!(!format!("{sync_config:?}").contains("fake-secret"));
        }
    }
    #[test]
    fn format_message_detail_sanitizes_control_chars_and_summarizes_attachments() {
        let mut message = sample_stored_message(8);
        message.subject = Some("Sub\x1b]0;evil\x07ject".to_string());
        message.from_addr = Some("Alice\x1b[31m <alice@example.com>".to_string());
        message.to_addrs = vec!["bob\x07@example.com".to_string()];
        message.body_text = Some("line1\r\nline2\tindented\x1b[31mred\x1b[0m\nend".to_string());
        message.attachments = vec![crate::store::StoredAttachment {
            id: 1,
            display_name: Some("a\x1b[31m.txt".to_string()),
            file_reference: "ref".to_string(),
            size: None,
            is_inline: false,
            content_id: None,
            local_path: None,
        }];
        let detail = format_message_detail(&message, None);
        assert!(!detail.contains('\x1b'), "ESC must be stripped: {detail:?}");
        assert!(!detail.contains('\x07'), "BEL must be stripped: {detail:?}");
        assert!(detail.contains("line1\nline2\tindented[31mred[0m\nend"));
        assert!(detail.contains("Attachments: 1 (a [31m.txt)"));
    }

    #[test]
    fn fetch_for_read_degrades_auth_failure_when_local_body_exists() {
        let dir = std::env::temp_dir().join(format!(
            "eas-cli-main-test-{}-fetch-degrade",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Store::open(&dir.join("eas.db")).unwrap();
        let account = AccountConfig {
            email: "alice@example.com".to_string(),
            server: "mail.example.com".to_string(),
            device_id: "eascli-12345678".to_string(),
            device_type: "eascli".to_string(),
        };

        let mut sample = sample_stored_message(1);
        sample.body_state = "partial".to_string();
        sample.body_text = Some("locally cached body".to_string());
        let mut message = persist_stored_message(&store, sample);
        let calls = Cell::new(0);
        let outcome = fetch_for_read(&store, &account, &mut message, false, &|_email| {
            calls.set(calls.get() + 1);
            Err(Error::Auth("no password stored".to_string()))
        })
        .expect("auth failure should degrade when local body exists");
        assert!(!outcome.fetched);
        assert!(!outcome.truncated);
        let warning = outcome.warning.expect("degrade warning");
        assert!(warning.contains("credentials"), "warning={warning}");
        assert!(warning.contains("cached"), "warning={warning}");
        assert_eq!(message.body_text.as_deref(), Some("locally cached body"));
        assert_eq!(message.body_state, "partial");
        assert_eq!(calls.get(), 1);

        // 本地没有正文时 Auth 错误仍然返回错误。
        let mut empty_sample = sample_stored_message(2);
        empty_sample.body_state = "missing".to_string();
        empty_sample.body_text = None;
        let mut empty = persist_stored_message(&store, empty_sample);
        let err = fetch_for_read(&store, &account, &mut empty, false, &|_email| {
            Err(Error::Auth("no password stored".to_string()))
        })
        .expect_err("missing local body should surface auth error");
        assert!(matches!(err, Error::Auth(_)), "got {err:?}");

        // 仅空白 HTML（即使 html_state=full）不算可用本地内容：Auth 错误仍返回。
        let mut whitespace_sample = sample_stored_message(3);
        whitespace_sample.body_state = "missing".to_string();
        whitespace_sample.body_text = None;
        let whitespace = persist_stored_message(&store, whitespace_sample);
        store
            .execute_batch_for_test(&format!(
                "UPDATE message SET body_html = '   ', html_state = 'full' WHERE id = {};",
                whitespace.id
            ))
            .unwrap();
        let mut whitespace = store.get_message(whitespace.id).unwrap().unwrap();
        let err = fetch_for_read(&store, &account, &mut whitespace, false, &|_email| {
            Err(Error::Auth("no password stored".to_string()))
        })
        .expect_err("whitespace html must not count as local content");
        assert!(matches!(err, Error::Auth(_)), "got {err:?}");

        // 非 Auth 错误即使本地有正文也不降级。
        let err = fetch_for_read(&store, &account, &mut message, false, &|_email| {
            Err(Error::Config("config failure".to_string()))
        })
        .expect_err("non-auth error should propagate");
        assert!(matches!(err, Error::Config(_)), "got {err:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    struct P15MockTransport {
        replies: RefCell<VecDeque<Vec<u8>>>,
        requests: RefCell<Vec<(String, Vec<u8>, bool)>>,
    }

    impl P15MockTransport {
        fn new(replies: Vec<Vec<u8>>) -> Self {
            Self {
                replies: RefCell::new(VecDeque::from(replies)),
                requests: RefCell::new(Vec::new()),
            }
        }
    }

    impl CommandTransport for P15MockTransport {
        fn post(&self, cmd: &str, body: &[u8], idempotent: bool) -> Result<Vec<u8>> {
            self.requests
                .borrow_mut()
                .push((cmd.to_string(), body.to_vec(), idempotent));
            self.replies
                .borrow_mut()
                .pop_front()
                .ok_or_else(|| Error::Protocol(format!("unexpected mock post {cmd}")))
        }
    }

    fn p15_html_fetch_response(html: &str) -> Vec<u8> {
        let body = WbxmlNode::with_children(
            tokens::PAGE_AIRSYNC_BASE,
            "Body",
            vec![
                WbxmlNode::text(tokens::PAGE_AIRSYNC_BASE, "Type", "2"),
                WbxmlNode::text(tokens::PAGE_AIRSYNC_BASE, "Data", html),
            ],
        );
        let fetch = WbxmlNode::with_children(
            tokens::PAGE_ITEM_OPERATIONS,
            "Fetch",
            vec![
                WbxmlNode::text(tokens::PAGE_ITEM_OPERATIONS, "Status", "1"),
                WbxmlNode::text(tokens::PAGE_AIRSYNC, "CollectionId", "1"),
                WbxmlNode::text(tokens::PAGE_AIRSYNC, "ServerId", "1:msg"),
                WbxmlNode::with_children(tokens::PAGE_ITEM_OPERATIONS, "Properties", vec![body]),
            ],
        );
        let root = WbxmlNode::with_children(
            tokens::PAGE_ITEM_OPERATIONS,
            "ItemOperations",
            vec![
                WbxmlNode::text(tokens::PAGE_ITEM_OPERATIONS, "Status", "1"),
                WbxmlNode::with_children(tokens::PAGE_ITEM_OPERATIONS, "Response", vec![fetch]),
            ],
        );
        wbxml::encode(&root).expect("encode HTML fetch response")
    }

    fn p15_attachment_fetch_response(payload: &[u8]) -> Vec<u8> {
        use base64::Engine;
        let encoded = base64::engine::general_purpose::STANDARD.encode(payload);
        let fetch = WbxmlNode::with_children(
            tokens::PAGE_ITEM_OPERATIONS,
            "Fetch",
            vec![
                WbxmlNode::text(tokens::PAGE_ITEM_OPERATIONS, "Status", "1"),
                WbxmlNode::with_children(
                    tokens::PAGE_ITEM_OPERATIONS,
                    "Properties",
                    vec![WbxmlNode::text(
                        tokens::PAGE_ITEM_OPERATIONS,
                        "Data",
                        encoded,
                    )],
                ),
            ],
        );
        let root = WbxmlNode::with_children(
            tokens::PAGE_ITEM_OPERATIONS,
            "ItemOperations",
            vec![
                WbxmlNode::text(tokens::PAGE_ITEM_OPERATIONS, "Status", "1"),
                WbxmlNode::with_children(tokens::PAGE_ITEM_OPERATIONS, "Response", vec![fetch]),
            ],
        );
        wbxml::encode(&root).expect("encode attachment fetch response")
    }

    fn p15_fetch_request_body_type(request: &[u8]) -> Option<String> {
        let nodes = wbxml::decode(request).expect("decode ItemOperations request");
        let root = nodes
            .iter()
            .find(|node| node.name == Some("ItemOperations"))?;
        let preference = root.find(tokens::PAGE_AIRSYNC_BASE, "BodyPreference")?;
        preference
            .child_named(tokens::PAGE_AIRSYNC_BASE, "Type")
            .and_then(WbxmlNode::text_value)
            .map(str::to_string)
    }

    fn p15_fetch_request_file_reference(request: &[u8]) -> Option<String> {
        let nodes = wbxml::decode(request).expect("decode ItemOperations request");
        let root = nodes
            .iter()
            .find(|node| node.name == Some("ItemOperations"))?;
        root.find(tokens::PAGE_AIRSYNC_BASE, "FileReference")
            .and_then(WbxmlNode::text_value)
            .map(str::to_string)
    }

    #[test]
    fn p15_main_fetch_outer_html_requests_type2_for_detached_with_encrypted_hint() {
        let dir = std::env::temp_dir().join(format!(
            "eas-cli-main-test-{}-p15-detached-outer-fetch",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Store::open(&dir.join("eas.db")).unwrap();
        let account = AccountConfig {
            email: "alice@example.com".to_string(),
            server: "mail.example.com".to_string(),
            device_id: "eascli-12345678".to_string(),
            device_type: "eascli".to_string(),
        };
        let cases = [
            ("field-missing", Some("encrypted"), None, false),
            ("p7m-missing", None, None, false),
            ("field-whitespace", Some("encrypted"), Some("   "), false),
            ("p7m-whitespace-force", None, Some("   "), true),
        ];
        for (index, (case, smime, whitespace_html, force_fetch)) in cases.into_iter().enumerate() {
            let mut sample = sample_stored_message(30 + index as i64);
            sample.server_id = format!("1:detached-{case}");
            sample.body_text = Some("outer plain".to_string());
            sample.body_state = "full".to_string();
            sample.smime = smime.map(str::to_string);
            sample.attachments = vec![StoredAttachment {
                id: 1,
                display_name: Some("smime.p7m".to_string()),
                file_reference: format!("ref-{case}"),
                size: Some(20),
                is_inline: false,
                content_id: None,
                local_path: None,
            }];
            let persisted = persist_stored_message(&store, sample);
            if let Some(whitespace) = whitespace_html {
                store
                    .execute_batch_for_test(&format!(
                        "UPDATE message SET body_html = '{}', html_state = 'full' WHERE id = {};",
                        whitespace, persisted.id
                    ))
                    .unwrap();
            }
            let mut message = store.get_message(persisted.id).unwrap().unwrap();
            let folder = store.folder_by_id(message.folder_id).unwrap().unwrap();
            let identity = MessageIdentity::new(folder.account_id, &message);
            let transport =
                P15MockTransport::new(vec![p15_html_fetch_response("<p>fetched fresh HTML</p>")]);
            let config = config::AppConfig::default();
            let credential_calls = Cell::new(0);
            let resolve_credentials = |email: &str| {
                assert_eq!(email, "alice@example.com");
                credential_calls.set(credential_calls.get() + 1);
                Ok("dummy-credential".to_string())
            };
            let services = MainP15Services::with_transport(
                &config,
                &account,
                &resolve_credentials,
                &transport,
            );
            let outcome = <MainP15Services as read_modes::P15Services>::fetch_outer_html(
                &services,
                &store,
                &identity,
                &mut message,
                force_fetch,
            )
            .unwrap_or_else(|err| panic!("case={case} fetch failed: {err}"));
            assert!(outcome.fetched, "case={case}");
            assert_eq!(outcome.warning, None, "case={case}");
            assert_eq!(credential_calls.get(), 1, "case={case}");
            let requests = transport.requests.borrow();
            assert_eq!(requests.len(), 1, "case={case}");
            assert_eq!(requests[0].0, "ItemOperations", "case={case}");
            assert_eq!(
                p15_fetch_request_body_type(&requests[0].1).as_deref(),
                Some("2"),
                "case={case}"
            );
            assert_eq!(
                message.body_html.as_deref(),
                Some("<p>fetched fresh HTML</p>"),
                "case={case}"
            );
            let stored = store.get_message(message.id).unwrap().unwrap();
            assert_eq!(
                stored.body_html.as_deref(),
                Some("<p>fetched fresh HTML</p>"),
                "case={case}"
            );
            assert_eq!(stored.html_state, "full", "case={case}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn p15_main_load_smime_bytes_uses_kind_candidate_for_local_availability() {
        let dir = std::env::temp_dir().join(format!(
            "eas-cli-main-test-{}-p15-kind-candidate",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p7s = dir.join("smime.p7s");
        std::fs::write(&p7s, b"\x30\x82\x01\x00").unwrap();
        let store = Store::open(&dir.join("eas.db")).unwrap();
        let account = AccountConfig {
            email: "alice@example.com".to_string(),
            server: "mail.example.com".to_string(),
            device_id: "eascli-12345678".to_string(),
            device_type: "eascli".to_string(),
        };
        let mut sample = sample_stored_message(40);
        sample.server_id = "1:local-p7s-uncached-p7m".to_string();
        sample.body_text = None;
        sample.body_state = "missing".to_string();
        sample.smime = Some("encrypted".to_string());
        sample.attachments = vec![
            StoredAttachment {
                id: 1,
                display_name: Some("smime.p7s".to_string()),
                file_reference: "ref-p7s".to_string(),
                size: Some(4),
                is_inline: false,
                content_id: None,
                local_path: Some(p7s.to_string_lossy().into_owned()),
            },
            StoredAttachment {
                id: 2,
                display_name: Some("smime.p7m".to_string()),
                file_reference: "ref-p7m".to_string(),
                size: Some(10),
                is_inline: false,
                content_id: None,
                local_path: None,
            },
        ];
        let message = persist_stored_message(&store, sample);
        let folder = store.folder_by_id(message.folder_id).unwrap().unwrap();
        let identity = MessageIdentity::new(folder.account_id, &message);
        let payload = b"server-p7m-bytes";
        let transport = P15MockTransport::new(vec![p15_attachment_fetch_response(payload)]);
        let config = config::AppConfig::default();
        let credential_calls = Cell::new(0);
        let resolve_credentials = |email: &str| {
            assert_eq!(email, "alice@example.com");
            credential_calls.set(credential_calls.get() + 1);
            Ok("dummy-credential".to_string())
        };
        let services =
            MainP15Services::with_transport(&config, &account, &resolve_credentials, &transport);
        let loaded = <MainP15Services as read_modes::P15Services>::load_smime_bytes(
            &services,
            &store,
            &identity,
            &message,
            SmimeKind::Encrypted,
            smime_service::SmimeLoadMode::LocalPreferred,
        )
        .expect("candidate .p7m is not cached; should resolve credentials and fetch");
        assert_eq!(credential_calls.get(), 1);
        assert!(loaded.fetched);
        assert!(!loaded.from_local);
        assert_eq!(loaded.bytes.unwrap(), payload.as_slice());
        let requests = transport.requests.borrow();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].0, "ItemOperations");
        assert_eq!(
            p15_fetch_request_file_reference(&requests[0].1).as_deref(),
            Some("ref-p7m")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn p15_load_smime_bytes_preserves_auth_error_category() {
        let dir = std::env::temp_dir().join(format!(
            "eas-cli-main-test-{}-p15-smime-auth",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Store::open(&dir.join("eas.db")).unwrap();
        let account = AccountConfig {
            email: "alice@example.com".to_string(),
            server: "mail.example.com".to_string(),
            device_id: "eascli-12345678".to_string(),
            device_type: "eascli".to_string(),
        };
        let mut sample = sample_stored_message(3);
        sample.body_text = None;
        sample.body_state = "missing".to_string();
        sample.smime = Some("encrypted".to_string());
        sample.attachments = vec![crate::store::StoredAttachment {
            id: 1,
            display_name: Some("smime.p7m".to_string()),
            file_reference: "1:msg3:1".to_string(),
            size: Some(10),
            is_inline: false,
            content_id: None,
            local_path: None,
        }];
        let message = persist_stored_message(&store, sample);
        let folder = store.folder_by_id(message.folder_id).unwrap().unwrap();
        let identity = MessageIdentity::new(folder.account_id, &message);
        let config = config::AppConfig::default();
        let services = MainP15Services::new(&config, &account, &|_email| {
            Err(Error::Auth("no password stored".to_string()))
        });
        let err = <MainP15Services as read_modes::P15Services>::load_smime_bytes(
            &services,
            &store,
            &identity,
            &message,
            SmimeKind::Encrypted,
            smime_service::SmimeLoadMode::LocalPreferred,
        )
        .expect_err("credential failure must remain Error::Auth");
        assert!(matches!(err, Error::Auth(_)), "got {err:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fetch_for_read_rejects_stale_and_cross_account_identity_before_credentials() {
        let dir = std::env::temp_dir().join(format!(
            "eas-cli-main-test-{}-stale-identity",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Store::open(&dir.join("eas.db")).unwrap();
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
        let folder_id = folders[0].id;
        let id_a = store
            .upsert_message(
                folder_id,
                &NewMessage {
                    server_id: "1:abc".to_string(),
                    subject: Some("A".to_string()),
                    body_text: Some("part A".to_string()),
                    body_state: "partial".to_string(),
                    ..NewMessage::default()
                },
            )
            .unwrap();
        let mut message_a = store.get_message(id_a).unwrap().unwrap();
        let account = AccountConfig {
            email: "alice@example.com".to_string(),
            server: "mail.example.com".to_string(),
            device_id: "eascli-12345678".to_string(),
            device_type: "eascli".to_string(),
        };

        store
            .apply_sync_page(
                folder_id,
                None,
                &[],
                &[],
                &["1:abc".to_string()],
                "2026-12-20T10:01:00.000Z",
            )
            .unwrap();
        let account2 = store
            .upsert_account(
                "bob@example.com",
                "mail.example.com",
                "eascli-87654321",
                "eascli",
            )
            .unwrap();
        let folders2 = store
            .upsert_folders(
                account2,
                &[Folder {
                    server_id: "1".to_string(),
                    parent_id: "0".to_string(),
                    display_name: "收件箱".to_string(),
                    folder_type: 2,
                }],
            )
            .unwrap();
        let id_b = store
            .upsert_message(
                folders2[0].id,
                &NewMessage {
                    server_id: "1:abc".to_string(),
                    subject: Some("Sensitive B".to_string()),
                    body_text: Some("Sensitive B body".to_string()),
                    body_state: "missing".to_string(),
                    ..NewMessage::default()
                },
            )
            .unwrap();
        assert_eq!(id_b, id_a, "SQLite should reuse the deleted message id");

        let calls = Cell::new(0);
        let err = fetch_for_read(&store, &account, &mut message_a, false, &|_email| {
            calls.set(calls.get() + 1);
            Ok("should-not-be-used".to_string())
        })
        .expect_err("stale identity must fail");
        assert!(matches!(err, Error::Config(_)), "{err:?}");
        assert!(!err.to_string().contains("Sensitive B"), "{err}");
        assert!(!err.to_string().contains("bob@example.com"), "{err}");
        assert_eq!(calls.get(), 0);

        // 即使把另一账号的当前消息快照交给当前账号的读取入口，也必须在取凭据前拒绝。
        let mut message_b = store.get_message(id_b).unwrap().unwrap();
        let err = fetch_for_read(&store, &account, &mut message_b, false, &|_email| {
            calls.set(calls.get() + 1);
            Ok("should-not-be-used".to_string())
        })
        .expect_err("cross-account snapshot must fail");
        assert!(matches!(err, Error::Config(_)), "{err:?}");
        assert_eq!(calls.get(), 0);
        let b = store.get_message(id_b).unwrap().unwrap();
        assert_eq!(b.subject.as_deref(), Some("Sensitive B"));
        assert_eq!(b.body_text.as_deref(), Some("Sensitive B body"));
        assert_eq!(b.body_state, "missing");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fetch_for_read_mode_handles_html_cache_and_credential_degradation() {
        let dir = std::env::temp_dir().join(format!(
            "eas-cli-main-test-{}-html-mode",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Store::open(&dir.join("eas.db")).unwrap();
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
        let folder_id = folders[0].id;
        let message_id = store
            .upsert_message(
                folder_id,
                &NewMessage {
                    server_id: "1:html-cached".to_string(),
                    body_text: None,
                    body_state: "full".to_string(),
                    ..NewMessage::default()
                },
            )
            .unwrap();
        let account_id = store.folder_by_id(folder_id).unwrap().unwrap().account_id;
        let identity =
            MessageIdentity::new(account_id, &store.get_message(message_id).unwrap().unwrap());
        store
            .update_message_html(&identity, "<p>Cached <b>HTML</b></p>", "full")
            .unwrap();
        let account = AccountConfig {
            email: "alice@example.com".to_string(),
            server: "mail.example.com".to_string(),
            device_id: "eascli-12345678".to_string(),
            device_type: "eascli".to_string(),
        };

        // 默认读信：已有完整 HTML 缓存时本地转换，不联网、不取凭据。
        let mut message = store.get_message(message_id).unwrap().unwrap();
        let calls = Cell::new(0);
        let outcome = fetch_for_read(&store, &account, &mut message, false, &|_email| {
            calls.set(calls.get() + 1);
            Err(Error::Auth("no password stored".to_string()))
        })
        .expect("cached html fallback should work offline");
        assert_eq!(calls.get(), 0);
        assert!(outcome.html_fallback_used);
        assert!(!outcome.html_fetched);
        assert_eq!(message.body_text.as_deref(), Some("Cached HTML"));
        assert_eq!(message.body_state, "full");
        assert_eq!(
            store
                .get_message(message_id)
                .unwrap()
                .unwrap()
                .body_text
                .as_deref(),
            Some("Cached HTML")
        );

        // --html 且 html_state=full：离线不取凭据。
        let mut message = store.get_message(message_id).unwrap().unwrap();
        let calls = Cell::new(0);
        let outcome = fetch_for_read_mode(&store, &account, &mut message, false, true, &|_email| {
            calls.set(calls.get() + 1);
            Err(Error::Auth("no password stored".to_string()))
        })
        .unwrap();
        assert_eq!(calls.get(), 0);
        assert!(!outcome.html_fetched);
        assert!(outcome.html_warning.is_none());
        assert_eq!(
            message.body_html.as_deref(),
            Some("<p>Cached <b>HTML</b></p>")
        );

        // --html 且 HTML 仅 partial：需要联网；Auth 失败时若本地已有缓存则降级。
        let partial_id = store
            .upsert_message(
                folder_id,
                &NewMessage {
                    server_id: "1:partial-html".to_string(),
                    body_text: Some("Plain fallback".to_string()),
                    body_state: "full".to_string(),
                    ..NewMessage::default()
                },
            )
            .unwrap();
        let partial_identity =
            MessageIdentity::new(account_id, &store.get_message(partial_id).unwrap().unwrap());
        store
            .update_message_html(&partial_identity, "<p>partial</p>", "partial")
            .unwrap();
        let mut message = store.get_message(partial_id).unwrap().unwrap();
        assert_eq!(message.html_state, "partial");
        let calls = Cell::new(0);
        let outcome = fetch_for_read_mode(&store, &account, &mut message, false, true, &|_email| {
            calls.set(calls.get() + 1);
            Err(Error::Auth("no password stored".to_string()))
        })
        .expect("auth failure should degrade when cached html exists");
        assert_eq!(calls.get(), 1);
        let warning = outcome.html_warning.or(outcome.warning).expect("warning");
        assert!(warning.contains("credentials"), "warning={warning}");
        assert!(warning.contains("cached HTML"), "warning={warning}");
        assert_eq!(message.body_html.as_deref(), Some("<p>partial</p>"));
        assert_eq!(message.html_state, "partial");
        let stored = store.get_message(partial_id).unwrap().unwrap();
        assert_eq!(stored.body_html.as_deref(), Some("<p>partial</p>"));
        assert_eq!(stored.html_state, "partial");

        // --html 且只有纯文本缓存 + Auth 失败：警告明确说明无 HTML 缓存，human 输出展示纯文本兜底。
        let plain_id = store
            .upsert_message(
                folder_id,
                &NewMessage {
                    server_id: "1:plain-only".to_string(),
                    body_text: Some("Plain cached body".to_string()),
                    body_state: "full".to_string(),
                    ..NewMessage::default()
                },
            )
            .unwrap();
        let mut plain = store.get_message(plain_id).unwrap().unwrap();
        let calls = Cell::new(0);
        let outcome = fetch_for_read_mode(&store, &account, &mut plain, false, true, &|_email| {
            calls.set(calls.get() + 1);
            Err(Error::Auth("no password stored".to_string()))
        })
        .expect("auth failure should degrade to cached plain text");
        assert_eq!(calls.get(), 1);
        let warning = outcome.html_warning.or(outcome.warning).expect("warning");
        assert!(warning.contains("credentials"), "warning={warning}");
        assert!(warning.contains("no cached HTML"), "warning={warning}");
        assert!(warning.contains("plain-text"), "warning={warning}");
        assert!(plain.body_html.is_none());
        let detail = format_html_message_detail(&plain, None, None);
        assert!(detail.contains("Plain cached body"), "{detail}");
        assert!(!detail.contains("(empty body)"), "{detail}");

        // 本地既无正文也无 HTML 缓存：Auth 错误照常返回。
        let empty_id = store
            .upsert_message(
                folder_id,
                &NewMessage {
                    server_id: "1:no-local".to_string(),
                    body_text: None,
                    body_state: "missing".to_string(),
                    ..NewMessage::default()
                },
            )
            .unwrap();
        let mut empty = store.get_message(empty_id).unwrap().unwrap();
        let err = fetch_for_read_mode(&store, &account, &mut empty, false, true, &|_email| {
            Err(Error::Auth("no password stored".to_string()))
        })
        .expect_err("no local content should surface auth error");
        assert!(matches!(err, Error::Auth(_)), "got {err:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fetch_for_read_skips_credentials_for_encrypted_smime() {
        let dir = std::env::temp_dir().join(format!(
            "eas-cli-main-test-{}-smime-offline",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Store::open(&dir.join("eas.db")).unwrap();
        let account = AccountConfig {
            email: "alice@example.com".to_string(),
            server: "mail.example.com".to_string(),
            device_id: "eascli-12345678".to_string(),
            device_type: "eascli".to_string(),
        };
        let mut sample = sample_stored_message(3);
        sample.attachments = vec![StoredAttachment {
            id: 1,
            display_name: Some("smime.p7m".to_string()),
            file_reference: "ref-p7m".to_string(),
            size: Some(0),
            is_inline: false,
            content_id: None,
            local_path: None,
        }];
        sample.body_state = "missing".to_string();
        sample.body_text = None;
        let mut message = persist_stored_message(&store, sample);
        let calls = Cell::new(0);
        let outcome = fetch_for_read(&store, &account, &mut message, false, &|_email| {
            calls.set(calls.get() + 1);
            Err(Error::Auth("no password stored".to_string()))
        })
        .expect("encrypted auto-fetch should not need credentials");
        assert!(!outcome.fetched);
        assert_eq!(calls.get(), 0, "must not resolve credentials");
        let warning = outcome.warning.expect("smime warning");
        assert!(warning.contains("S/MIME encrypted"), "warning={warning}");
        assert!(!warning.contains("P8"), "warning={warning}");
        assert!(
            warning.contains("keeping existing body state"),
            "warning={warning}"
        );
        assert_eq!(message.body_state, "missing");

        // --fetch 仍走原有网络路径并需要凭据（此处在凭据解析阶段返回 Auth 错误）。
        let err = fetch_for_read(&store, &account, &mut message, true, &|_email| {
            calls.set(calls.get() + 1);
            Err(Error::Auth("no password stored".to_string()))
        })
        .expect_err("force fetch should surface credential error");
        assert!(matches!(err, Error::Auth(_)), "got {err:?}");
        assert_eq!(calls.get(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fetch_for_read_degrades_auth_for_signed_smime_with_local_attachment() {
        let dir = std::env::temp_dir().join(format!(
            "eas-cli-main-test-{}-signed-offline",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p7s = dir.join("smime.p7s");
        std::fs::write(&p7s, b"\x30\x82\x01\x00").unwrap();
        let store = Store::open(&dir.join("eas.db")).unwrap();
        let account = AccountConfig {
            email: "alice@example.com".to_string(),
            server: "mail.example.com".to_string(),
            device_id: "eascli-12345678".to_string(),
            device_type: "eascli".to_string(),
        };
        let mut sample = sample_stored_message(4);
        sample.attachments = vec![StoredAttachment {
            id: 1,
            display_name: Some("smime.p7s".to_string()),
            file_reference: "ref-p7s".to_string(),
            size: Some(4),
            is_inline: false,
            content_id: None,
            local_path: Some(p7s.to_string_lossy().into_owned()),
        }];
        sample.body_state = "missing".to_string();
        sample.body_text = None;
        let mut message = persist_stored_message(&store, sample);
        assert!(smime_service::has_local_smime_attachment(&message));
        let outcome = fetch_for_read(&store, &account, &mut message, false, &|_email| {
            Err(Error::Auth("no password stored".to_string()))
        })
        .expect("auth failure should degrade when local p7s exists");
        assert!(!outcome.fetched);
        assert!(outcome.warning.unwrap().contains("cached"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn process_smime_for_message_reports_credential_error_without_crashing() {
        let dir = std::env::temp_dir().join(format!(
            "eas-cli-main-test-{}-smime-cred",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Store::open(&dir.join("eas.db")).unwrap();
        let account = AccountConfig {
            email: "alice@example.com".to_string(),
            server: "mail.example.com".to_string(),
            device_id: "eascli-12345678".to_string(),
            device_type: "eascli".to_string(),
        };
        let mut message = sample_stored_message(5);
        message.attachments = vec![StoredAttachment {
            id: 1,
            display_name: Some("smime.p7m".to_string()),
            file_reference: "ref-p7m".to_string(),
            size: Some(10),
            is_inline: false,
            content_id: None,
            local_path: None,
        }];
        let message = persist_stored_message(&store, message);
        let account_id = store
            .account_by_email(&account.email)
            .unwrap()
            .expect("account")
            .id;
        let identity = MessageIdentity::new(account_id, &message);
        let config = config::AppConfig::default();
        let outcome =
            process_smime_for_message(&config, &store, &account, &identity, &message, &|_email| {
                Err(Error::Auth("no password stored".to_string()))
            })
            .expect("should degrade to error outcome");
        assert_eq!(outcome.result.kind, SmimeKind::Encrypted);
        assert_eq!(outcome.result.status, SmimeStatus::Unverified);
        let error = outcome.result.error.expect("error");
        assert!(
            error.contains("failed to resolve credentials"),
            "error={error}"
        );
        assert!(!outcome.fetched);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_output_json_includes_truncated_and_fetch_warning() {
        let message = sample_stored_message(4);
        let output = ReadOutput {
            message: &message,
            fetched: true,
            truncated: true,
            fetch_warning: Some("truncated body"),
            html_fetched: false,
            html_truncated: false,
            html_fetch_warning: None,
            html_fallback_used: false,
            smime_hint: None,
            smime: None,
        };
        let json = to_json(&output).expect("serialize read output");
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["fetched"], true);
        assert_eq!(value["truncated"], true);
        assert_eq!(value["fetch_warning"], "truncated body");
        assert_eq!(value["id"], 4);
        assert_eq!(value["html_fetched"], false);
        assert_eq!(value["html_truncated"], false);
        assert_eq!(value["html_fetch_warning"], serde_json::Value::Null);
        assert_eq!(value["html_fallback_used"], false);
        assert_eq!(value["html_state"], "missing");
        // read 输出始终包含 body_html 字段：无缓存时为 null（key 不省略）。
        assert!(value.get("body_html").is_some());
        assert_eq!(value["body_html"], serde_json::Value::Null);
        // 无 S/MIME 时 smime 保持消息原值（null），旧 JSON 语义兼容。
        assert_eq!(value["smime"], serde_json::Value::Null);
    }

    #[test]
    fn read_output_json_includes_html_fields_and_raw_html() {
        let mut message = sample_stored_message(4);
        message.body_html = Some("<p>Hello <b>HTML</b></p>".to_string());
        message.html_state = "full".to_string();
        let output = ReadOutput {
            message: &message,
            fetched: false,
            truncated: false,
            fetch_warning: None,
            html_fetched: true,
            html_truncated: true,
            html_fetch_warning: Some("html truncated"),
            html_fallback_used: true,
            smime_hint: None,
            smime: None,
        };
        let value: serde_json::Value = serde_json::from_str(&to_json(&output).unwrap()).unwrap();
        assert_eq!(value["id"], 4);
        assert_eq!(value["html_state"], "full");
        assert_eq!(value["body_html"], "<p>Hello <b>HTML</b></p>");
        assert_eq!(value["html_fetched"], true);
        assert_eq!(value["html_truncated"], true);
        assert_eq!(value["html_fetch_warning"], "html truncated");
        assert_eq!(value["html_fallback_used"], true);
        // 旧字段保持不变。
        assert_eq!(value["fetched"], false);
        assert_eq!(value["truncated"], false);
        assert_eq!(value["fetch_warning"], serde_json::Value::Null);
        assert_eq!(value["body_text"], "Hello body");
    }

    #[test]
    fn format_html_message_detail_prints_raw_html_and_preserves_smime_lines() {
        let mut message = sample_stored_message(8);
        message.body_html = Some("<div>Raw <b>HTML</b></div>".to_string());
        message.html_state = "full".to_string();
        let detail = format_html_message_detail(&message, None, None);
        assert!(detail.contains("Subject: A very long subject"), "{detail}");
        assert!(
            detail.contains("<div>Raw <b>HTML</b></div>"),
            "raw HTML must be printed untransformed: {detail}"
        );
        assert!(!detail.contains("Raw HTML"), "{detail}");

        message.body_html = None;
        message.body_text = None;
        let smime = SmimeResult {
            kind: SmimeKind::Encrypted,
            status: SmimeStatus::Decrypted,
            backend: Some(crate::smime::SmimeBackend::OpensslPfx),
            signer: None,
            body_text: Some("Decrypted body".to_string()),
            warning: None,
            error: None,
            body_authoritative: false,
            inner: None,
        };
        let detail =
            format_html_message_detail(&message, Some("S/MIME encrypted message"), Some(&smime));
        assert!(detail.contains("S/MIME: encrypted; decrypted"), "{detail}");
        assert!(detail.contains("Decrypted body"), "{detail}");
    }

    #[test]
    fn read_output_json_includes_smime_result_and_smime_show_shape() {
        let message = sample_stored_message(4);
        let smime = SmimeResult {
            kind: SmimeKind::Encrypted,
            status: SmimeStatus::Decrypted,
            backend: Some(crate::smime::SmimeBackend::OpensslPfx),
            signer: None,
            body_text: Some("Decrypted body".to_string()),
            warning: Some("certificate chain was not verified".to_string()),
            error: None,
            body_authoritative: false,
            inner: None,
        };
        let output = ReadOutput {
            message: &message,
            fetched: false,
            truncated: false,
            fetch_warning: None,
            html_fetched: false,
            html_truncated: false,
            html_fetch_warning: None,
            html_fallback_used: false,
            smime_hint: Some("S/MIME encrypted message"),
            smime: Some(&smime),
        };
        let value: serde_json::Value = serde_json::from_str(&to_json(&output).unwrap()).unwrap();
        assert_eq!(value["id"], 4);
        assert_eq!(value["smime"]["kind"], "encrypted");
        assert_eq!(value["smime"]["status"], "decrypted");
        assert_eq!(value["smime"]["backend"], "openssl_pfx");
        assert_eq!(value["smime"]["body_text"], "Decrypted body");
        assert_eq!(
            value["smime"]["warning"],
            "certificate chain was not verified"
        );

        let show = SmimeShowOutput {
            message: SmimeMessageSummary::from_message(&message),
            smime: &smime,
            fetched: true,
            fetch_warning: Some("body fetch warning"),
        };
        let value: serde_json::Value = serde_json::from_str(&to_json(&show).unwrap()).unwrap();
        assert_eq!(value["message"]["id"], 4);
        assert_eq!(value["message"]["server_id"], "1:msg4");
        assert_eq!(value["message"]["body_state"], "full");
        assert_eq!(value["smime"]["status"], "decrypted");
        assert_eq!(value["fetched"], true);
        assert_eq!(value["fetch_warning"], "body fetch warning");
    }

    #[test]
    fn format_attachment_table_lists_rows_and_empty_state() {
        assert_eq!(format_attachment_table(&[]), "no attachments\n");

        let attachments = vec![
            StoredAttachment {
                id: 3,
                display_name: Some("smime.p7s".to_string()),
                file_reference: "1:abc:1".to_string(),
                size: Some(2665),
                is_inline: false,
                content_id: None,
                local_path: Some("/tmp/attachments/1_abc/smime.p7s".to_string()),
            },
            StoredAttachment {
                id: 4,
                display_name: Some(format!("bad\nname_{}", "x".repeat(100))),
                file_reference: "1:abc:2".to_string(),
                size: None,
                is_inline: true,
                content_id: Some("cid".to_string()),
                local_path: None,
            },
        ];
        let table = format_attachment_table(&attachments);
        let lines: Vec<&str> = table.lines().collect();
        assert_eq!(lines.len(), 3);
        assert!(lines[0].contains("id"));
        assert!(lines[0].contains("display_name"));
        assert!(lines[0].contains("local_path"));
        assert!(lines[1].contains("smime.p7s"));
        assert!(lines[1].contains("2665"));
        assert!(lines[1].contains("1:abc:1"));
        assert!(lines[1].contains("/tmp/attachments/1_abc/smime.p7s"));
        assert!(!lines[2].contains('\n'));
        assert!(lines[2].contains("…"));
        // 无 local_path 显示 '-'。
        let id_pos = lines[2].find('4').unwrap();
        let tail = &lines[2][id_pos..];
        assert!(tail.ends_with('-'));
    }

    #[test]
    fn format_download_outcome_prints_path_bytes_and_warning() {
        let attachment = StoredAttachment {
            id: 1,
            display_name: Some("a.txt".to_string()),
            file_reference: "ref".to_string(),
            size: Some(10),
            is_inline: false,
            content_id: None,
            local_path: Some("/tmp/a.txt".to_string()),
        };
        let outcome = attachments_service::DownloadOutcome {
            path: "/tmp/a.txt".to_string(),
            bytes: 4,
            size_mismatch: false,
            warning: None,
            attachment: attachment.clone(),
        };
        let text = format_download_outcome(&outcome);
        assert!(text.contains("Saved: /tmp/a.txt"));
        assert!(text.contains("Bytes: 4"));
        assert!(!text.contains("Warning"));

        let outcome = attachments_service::DownloadOutcome {
            size_mismatch: true,
            warning: Some("size mismatch: expected 10, got 4".to_string()),
            ..outcome
        };
        let text = format_download_outcome(&outcome);
        assert!(text.contains("Warning: size mismatch"));
    }

    #[test]
    fn download_output_json_includes_path_bytes_mismatch_and_attachment() {
        let attachment = StoredAttachment {
            id: 7,
            display_name: Some("报告.pdf".to_string()),
            file_reference: "1:abc:1".to_string(),
            size: Some(4),
            is_inline: false,
            content_id: None,
            local_path: Some("/tmp/报告.pdf".to_string()),
        };
        let output = DownloadOutput {
            path: "/tmp/报告.pdf",
            bytes: 4,
            size_mismatch: true,
            warning: Some("size mismatch"),
            attachment: &attachment,
        };
        let json = to_json(&output).expect("json");
        let value: serde_json::Value = serde_json::from_str(&json).expect("parse json");
        assert_eq!(value["path"], "/tmp/报告.pdf");
        assert_eq!(value["bytes"], 4);
        assert_eq!(value["size_mismatch"], true);
        assert_eq!(value["warning"], "size mismatch");
        assert_eq!(value["id"], 7);
        assert_eq!(value["display_name"], "报告.pdf");
        assert_eq!(value["file_reference"], "1:abc:1");
        assert_eq!(value["local_path"], "/tmp/报告.pdf");
    }

    #[test]
    fn cli_parses_send_subcommand_from_main_tests() {
        let cli = Cli::try_parse_from([
            "eas-cli",
            "send",
            "--to",
            "a@example.com,b@example.com",
            "--to",
            "c@example.com",
            "--subject",
            "s",
            "--body",
            "hi",
        ])
        .expect("parse send");
        match cli.command {
            Command::Send {
                to,
                subject,
                body,
                dry_run,
                ..
            } => {
                assert_eq!(
                    to,
                    Some(vec![
                        "a@example.com,b@example.com".to_string(),
                        "c@example.com".to_string()
                    ])
                );
                assert_eq!(subject.as_deref(), Some("s"));
                assert_eq!(body.as_deref(), Some("hi"));
                assert!(!dry_run);
            }
            other => panic!("unexpected command {other:?}"),
        }
    }

    fn write_send_test_config(name: &str) -> PathBuf {
        let path = temp_config_path(name);
        let config = config::AppConfig {
            account: Some(AccountConfig {
                email: "alice@example.com".to_string(),
                server: "mail.example.com".to_string(),
                device_id: "eascli-3f9a2c1d".to_string(),
                device_type: "eascli".to_string(),
            }),
            sync: SyncConfig::default(),
            smime: config::SmimeConfig::default(),
        };
        config::save(&config, &path).expect("save test config");
        path
    }

    #[test]
    fn send_dry_run_prints_mime_headers_without_bcc_address() {
        let path = write_send_test_config("send_dry_run");
        let dir = path.parent().unwrap().to_path_buf();
        let attachment = dir.join("报告.txt");
        std::fs::write(&attachment, b"attachment bytes").expect("write attachment");

        let input = SendInput {
            to: Some(vec!["bob@example.com".to_string()]),
            cc: Some(vec!["carol@example.com".to_string()]),
            bcc: vec!["hidden-bcc@example.com".to_string()],
            subject: Some("eas-cli 测试".to_string()),
            body: Some("hello from rust".to_string()),
            body_file: None,
            html: false,
            attach: vec![attachment],
            dry_run: true,
            no_save_sent: false,
            ..SendInput::default()
        };

        // dry-run 不解析凭据、不联网：即使 EAS_PASSWORD/PATH 无关也必须成功。
        let output = execute_send(&path, &input, false).expect("dry run");
        assert!(output.contains("From: <alice@example.com>"), "{output}");
        assert!(output.contains("To: <bob@example.com>"), "{output}");
        assert!(output.contains("Cc: <carol@example.com>"), "{output}");
        assert!(output.contains("Subject: =?utf-8?"), "{output}");
        assert!(output.contains("MIME-Version: 1.0"), "{output}");
        assert!(output.contains("multipart/mixed"), "{output}");
        assert!(output.contains("Bcc: (1 recipients)"), "{output}");
        assert!(output.contains("报告.txt"), "{output}");
        assert!(output.contains("Attachments: 1"), "{output}");
        assert!(!output.contains("hidden-bcc@example.com"), "{output}");
        assert!(!output.contains("Basic "), "{output}");
        assert!(!output.contains("base64,"), "must not dump attachment data");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn send_dry_run_json_has_summary_and_no_bcc_address() {
        let path = write_send_test_config("send_dry_run_json");
        let dir = path.parent().unwrap().to_path_buf();
        let input = SendInput {
            to: Some(vec!["bob@example.com".to_string()]),
            cc: None,
            bcc: vec!["hidden-bcc@example.com".to_string()],
            subject: Some("测试".to_string()),
            body: Some("body".to_string()),
            body_file: None,
            html: true,
            attach: Vec::new(),
            dry_run: true,
            no_save_sent: false,
            ..SendInput::default()
        };

        let output = execute_send(&path, &input, true).expect("dry run json");
        assert!(!output.contains("hidden-bcc@example.com"));
        let value: serde_json::Value = serde_json::from_str(&output).expect("json");
        assert_eq!(value["sent"], false);
        assert_eq!(value["dry_run"], true);
        assert_eq!(value["to"][0], "bob@example.com");
        assert_eq!(value["bcc_count"], 1);
        assert_eq!(value["subject"], "测试");
        assert_eq!(value["attachments"].as_array().unwrap().len(), 0);
        let headers = value["headers"].as_array().expect("headers array");
        assert!(headers
            .iter()
            .any(|header| header["name"] == "From" && header["value"] == "<alice@example.com>"));
        assert!(headers.iter().any(|header| header["name"] == "Subject"));
        let bcc_headers: Vec<_> = headers
            .iter()
            .filter(|header| header["name"] == "Bcc")
            .collect();
        assert_eq!(bcc_headers.len(), 1);
        assert_eq!(bcc_headers[0]["value"], "(1 recipients)");
        assert!(headers
            .iter()
            .all(|header| header["value"] != "hidden-bcc@example.com"));
        assert!(value["mime_bytes"].as_u64().unwrap() > 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn send_success_output_mentions_bcc_only_as_count() {
        let output = SendOutput {
            sent: true,
            dry_run: false,
            to: vec!["bob@example.com".to_string()],
            cc: Vec::new(),
            bcc_count: 2,
            subject: "s".to_string(),
            attachments: Vec::new(),
            mode: None,
            headers: None,
            mime_bytes: None,
            reply: None,
            eml: None,
        };
        let text = format_send_output(&output);
        assert_eq!(text, "sent: 1 message (to 3 recipients)\n");
    }

    #[test]
    fn send_service_raw_mime_keeps_bcc_header_for_routing() {
        // raw MIME 交给服务器的字节必须包含 Bcc 头（EAS raw SendMail 无独立信封参数）。
        let params = send_service::SendParams {
            from: "alice@example.com".to_string(),
            to: Vec::new(),
            cc: Vec::new(),
            bcc: vec!["hidden-bcc@example.com".to_string()],
            subject: "s".to_string(),
            body: "body".to_string(),
            html: false,
            attachments: Vec::new(),
            in_reply_to: None,
            references: Vec::new(),
        };
        let prepared = send_service::dry_run(&params).expect("dry run");
        let headers = crate::mime::parse_headers(&prepared.raw_mime);
        let bcc = headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("Bcc"))
            .map(|(_, value)| value.clone());
        assert_eq!(bcc.as_deref(), Some("<hidden-bcc@example.com>"));
    }

    #[test]
    fn send_dry_run_without_body_or_body_file_errors() {
        let path = write_send_test_config("send_missing_body");
        let dir = path.parent().unwrap().to_path_buf();
        let input = SendInput {
            to: Some(vec!["bob@example.com".to_string()]),
            subject: Some("s".to_string()),
            dry_run: true,
            ..SendInput::default()
        };
        let err = execute_send(&path, &input, false).expect_err("missing body");
        assert!(matches!(err, Error::InvalidInput(_)), "got {err:?}");
        assert!(err.to_string().contains("--body"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn send_dry_run_secure_prints_mode_outer_headers_and_masks_bcc() {
        let path = write_send_test_config("send_dry_run_secure");
        let dir = path.parent().unwrap().to_path_buf();
        let mut cfg = config::load(&path).expect("load config");
        cfg.smime = config::SmimeConfig {
            default_mode: Some(SignMode::Encrypt),
            ..config::SmimeConfig::default()
        };
        config::save(&cfg, &path).expect("save config");

        let base_input = SendInput {
            to: Some(vec!["bob@example.com".to_string()]),
            cc: None,
            bcc: vec!["hidden-bcc@example.com".to_string()],
            subject: Some("中文 S/MIME".to_string()),
            body: Some("hello".to_string()),
            dry_run: true,
            ..SendInput::default()
        };

        // 无显式 flag 时取 [smime] default_mode = encrypt；dry-run 不读 pfx/不联网。
        let output = execute_send(&path, &base_input, false).expect("dry run encrypt");
        assert!(output.contains("Mode: encrypt"), "{output}");
        assert!(output.contains("Content-Type: application/pkcs7-mime; smime-type=enveloped-data; name=\"smime.p7m\""), "{output}");
        assert!(
            output.contains("Content-Disposition: attachment; filename=\"smime.p7m\""),
            "{output}"
        );
        assert!(
            output.contains("Content-Transfer-Encoding: base64"),
            "{output}"
        );
        assert!(output.contains("Bcc: (1 recipients)"), "{output}");
        assert!(!output.contains("hidden-bcc@example.com"), "{output}");

        // 显式 --sign 覆盖配置默认值。
        let sign_input = SendInput {
            sign: true,
            ..base_input
        };
        let output = execute_send(&path, &sign_input, false).expect("dry run sign");
        assert!(output.contains("Mode: sign"), "{output}");
        assert!(
            output.contains("smime-type=signed-data; name=\"smime.p7s\""),
            "{output}"
        );
        assert!(output.contains("filename=\"smime.p7s\""), "{output}");

        // --sign --encrypt → sign_encrypt，外层为 enveloped-data。
        let both_input = SendInput {
            sign: true,
            encrypt: true,
            ..send_input_clone(&sign_input)
        };
        let json = execute_send(&path, &both_input, true).expect("dry run both json");
        assert!(!json.contains("hidden-bcc@example.com"), "{json}");
        let value: serde_json::Value = serde_json::from_str(&json).expect("json");
        assert_eq!(value["mode"], "sign_encrypt");
        assert_eq!(value["bcc_count"], 1);
        let headers = value["headers"].as_array().expect("headers");
        assert!(headers.iter().any(|header| {
            header["name"] == "Content-Type"
                && header["value"]
                    == "application/pkcs7-mime; smime-type=enveloped-data; name=\"smime.p7m\""
        }));
        assert!(headers
            .iter()
            .any(|header| header["name"] == "Bcc" && header["value"] == "(1 recipients)"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn send_input_clone(input: &SendInput) -> SendInput {
        SendInput {
            to: input.to.clone(),
            cc: input.cc.clone(),
            bcc: input.bcc.clone(),
            subject: input.subject.clone(),
            reply_to: input.reply_to.clone(),
            all: input.all,
            no_quote: input.no_quote,
            body: input.body.clone(),
            body_file: input.body_file.clone(),
            html: input.html,
            attach: input.attach.clone(),
            dry_run: input.dry_run,
            no_save_sent: input.no_save_sent,
            sign: input.sign,
            encrypt: input.encrypt,
            pfx: input.pfx.clone(),
            pfx_pass_stdin: input.pfx_pass_stdin,
            eml: input.eml.clone(),
            fix_from: input.fix_from,
        }
    }

    #[test]
    fn send_pfx_stdin_conflicts_with_body_file_stdin() {
        let path = write_send_test_config("send_pfx_stdin_conflict");
        let dir = path.parent().unwrap().to_path_buf();
        let input = SendInput {
            to: Some(vec!["bob@example.com".to_string()]),
            subject: Some("s".to_string()),
            body_file: Some(PathBuf::from("-")),
            dry_run: true,
            sign: true,
            pfx_pass_stdin: true,
            ..SendInput::default()
        };
        let err = execute_send(&path, &input, false).expect_err("stdin conflict");
        assert!(matches!(err, Error::InvalidInput(_)), "got {err:?}");
        let message = err.to_string();
        assert!(message.contains("--pfx-pass-stdin"), "{message}");
        assert!(message.contains("--body-file -"), "{message}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn send_pfx_stdin_is_rejected_in_plain_and_dry_run_modes() {
        let path = write_send_test_config("send_pfx_stdin_unused");
        let dir = path.parent().unwrap().to_path_buf();
        for (dry_run, sign) in [(true, false), (false, false), (true, true)] {
            let input = SendInput {
                to: Some(vec!["bob@example.com".to_string()]),
                subject: Some("s".to_string()),
                body: Some("hello".to_string()),
                dry_run,
                sign,
                pfx_pass_stdin: true,
                ..SendInput::default()
            };
            let err = execute_send(&path, &input, false).expect_err("unused pfx stdin");
            assert!(matches!(err, Error::Config(_)), "got {err:?}");
            assert!(err.to_string().contains("--pfx-pass-stdin"), "err={err}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn write_eml_text(dir: &Path, name: &str, text: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, text.as_bytes()).expect("write eml");
        path
    }

    #[test]
    fn send_eml_dry_run_outputs_from_fields_and_masks_bcc_without_credentials() {
        let path = write_send_test_config("send_eml_dry_run");
        let dir = path.parent().unwrap().to_path_buf();
        let eml = concat!(
            "From: ALICE@example.com\r\n",
            "To: bob@example.com\r\n",
            "Cc: carol@example.com\r\n",
            "Bcc: hidden-bcc@example.com\r\n",
            "Subject: eml subject\r\n",
            "Date: Mon, 24 Dec 2026 00:00:00 +0000\r\n",
            "Message-ID: <eml-dry@example.com>\r\n",
            "\r\n",
            "secret body\r\n"
        );
        let eml_path = write_eml_text(&dir, "match.eml", eml);
        let input = SendInput {
            eml: Some(eml_path.clone()),
            dry_run: true,
            ..SendInput::default()
        };

        let human = execute_send(&path, &input, false).expect("eml dry run human");
        assert!(human.contains("dry run: MIME built, not sent"), "{human}");
        assert!(human.contains("From: ALICE@example.com"), "{human}");
        assert!(human.contains("To: bob@example.com"), "{human}");
        assert!(human.contains("Cc: carol@example.com"), "{human}");
        assert!(human.contains("Bcc: (1 recipients)"), "{human}");
        assert!(!human.contains("hidden-bcc@example.com"), "{human}");
        assert!(!human.contains("secret body"), "{human}");
        assert!(human.contains("from_corrected: false"), "{human}");
        assert!(
            human.contains("from_original: ALICE@example.com"),
            "{human}"
        );
        assert!(human.contains("from_final: alice@example.com"), "{human}");
        assert!(human.contains("warning: EAS server behavior"), "{human}");
        assert!(
            human.contains(&format!("MIME size: {} bytes", eml.len())),
            "{human}"
        );

        let json = execute_send(&path, &input, true).expect("eml dry run json");
        assert!(!json.contains("hidden-bcc@example.com"), "{json}");
        assert!(!json.contains("secret body"), "{json}");
        let value: serde_json::Value = serde_json::from_str(&json).expect("json");
        assert_eq!(value["sent"], false);
        assert_eq!(value["dry_run"], true);
        assert_eq!(value["to"], serde_json::json!(["bob@example.com"]));
        assert_eq!(value["cc"], serde_json::json!(["carol@example.com"]));
        assert_eq!(value["bcc_count"], 1);
        assert_eq!(value["subject"], "eml subject");
        assert_eq!(value["mime_bytes"], eml.len());
        assert_eq!(value["from_corrected"], false);
        assert_eq!(value["from_original"], "ALICE@example.com");
        assert_eq!(value["from_final"], "alice@example.com");
        assert!(value["warning"]
            .as_str()
            .unwrap()
            .contains("Message-ID is always rewritten"));
        assert_eq!(value["attachments"].as_array().unwrap().len(), 0);
        let headers = value["headers"].as_array().expect("headers array");
        assert!(headers
            .iter()
            .any(|header| header["name"] == "From" && header["value"] == "ALICE@example.com"));
        assert!(headers
            .iter()
            .any(|header| header["name"] == "Bcc" && header["value"] == "(1 recipients)"));
        assert!(headers
            .iter()
            .all(|header| header["value"] != "hidden-bcc@example.com"));

        // From 不匹配：默认拒绝；--fix-from 后 dry-run 显示修正结果。
        let mismatch = concat!(
            "From: Bob\r\n",
            "  <bob@example.com>\r\n",
            "To: bob@example.com\r\n",
            "Bcc: hidden-bcc@example.com\r\n",
            "Subject: mismatch\r\n",
            "\r\n",
            "secret body\r\n"
        );
        let mismatch_path = write_eml_text(&dir, "mismatch.eml", mismatch);
        let rejected = execute_send(
            &path,
            &SendInput {
                eml: Some(mismatch_path.clone()),
                dry_run: true,
                ..SendInput::default()
            },
            false,
        )
        .expect_err("mismatch must be rejected");
        assert!(
            matches!(rejected, Error::InvalidInput(_)),
            "got {rejected:?}"
        );
        let message = rejected.to_string();
        assert!(message.contains("alice@example.com"), "{message}");
        assert!(message.contains("bob@example.com"), "{message}");
        assert!(message.contains("--fix-from"), "{message}");
        assert!(!message.contains("hidden-bcc@example.com"), "{message}");
        assert!(!message.contains("secret body"), "{message}");

        let fixed_json = execute_send(
            &path,
            &SendInput {
                eml: Some(mismatch_path),
                fix_from: true,
                dry_run: true,
                ..SendInput::default()
            },
            true,
        )
        .expect("fixed dry run json");
        assert!(
            !fixed_json.contains("hidden-bcc@example.com"),
            "{fixed_json}"
        );
        let value: serde_json::Value = serde_json::from_str(&fixed_json).expect("json");
        assert_eq!(value["from_corrected"], true);
        assert_eq!(value["from_original"], "bob@example.com");
        assert_eq!(value["from_final"], "alice@example.com");
        let headers = value["headers"].as_array().expect("headers array");
        assert!(headers
            .iter()
            .any(|header| header["name"] == "From" && header["value"] == "alice@example.com"));
        assert!(headers
            .iter()
            .all(|header| !(header["name"] == "From" && header["value"] == "bob@example.com")));
        assert!(!fixed_json.contains("secret body"), "{fixed_json}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn send_eml_rejects_invalid_recipients_conflicts_and_bad_inputs_before_transport() {
        let path = write_send_test_config("send_eml_reject");
        let dir = path.parent().unwrap().to_path_buf();

        let conflict = execute_send(
            &path,
            &SendInput {
                eml: Some(dir.join("missing.eml")),
                subject: Some("s".to_string()),
                dry_run: true,
                ..SendInput::default()
            },
            false,
        )
        .expect_err("conflict");
        assert!(
            conflict.to_string().contains("--eml cannot be combined"),
            "{conflict}"
        );

        let stdin = execute_send(
            &path,
            &SendInput {
                eml: Some(PathBuf::from("-")),
                dry_run: true,
                ..SendInput::default()
            },
            false,
        )
        .expect_err("stdin path");
        assert!(stdin.to_string().contains("standard input"), "{stdin}");

        let invalid_to = write_eml_text(
            &dir,
            "invalid_to.eml",
            "From: alice@example.com\r\nTo: good@example.com, bad item\r\n\r\nbody\r\n",
        );
        let err = execute_send(
            &path,
            &SendInput {
                eml: Some(invalid_to),
                dry_run: true,
                ..SendInput::default()
            },
            false,
        )
        .expect_err("invalid recipient");
        assert!(
            err.to_string()
                .contains("invalid address item in top-level To header"),
            "{err}"
        );
        assert!(!err.to_string().contains("bad item"), "{err}");

        let invalid_bcc = write_eml_text(
            &dir,
            "invalid_bcc.eml",
            "From: alice@example.com\r\nTo: good@example.com\r\nBcc: hidden@example.com, bad item\r\n\r\nbody\r\n",
        );
        let err = execute_send(
            &path,
            &SendInput {
                eml: Some(invalid_bcc),
                dry_run: true,
                ..SendInput::default()
            },
            false,
        )
        .expect_err("invalid bcc");
        assert!(!err.to_string().contains("hidden@example.com"), "{err}");
        assert!(!err.to_string().contains("bad item"), "{err}");

        let empty_recipients = write_eml_text(
            &dir,
            "no_recipients.eml",
            "From: alice@example.com\r\nSubject: no recipients\r\n\r\nbody\r\n",
        );
        let err = execute_send(
            &path,
            &SendInput {
                eml: Some(empty_recipients),
                dry_run: true,
                ..SendInput::default()
            },
            false,
        )
        .expect_err("empty recipients");
        assert!(
            err.to_string().contains("no valid top-level recipients"),
            "{err}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    struct MockRawEmlTransport {
        sent: RefCell<Vec<(Vec<u8>, bool)>>,
        error: RefCell<Option<String>>,
    }

    impl MockRawEmlTransport {
        fn new() -> Self {
            Self {
                sent: RefCell::new(Vec::new()),
                error: RefCell::new(None),
            }
        }
    }

    impl RawMailTransport for MockRawEmlTransport {
        fn send_mail(&self, raw_mime: &[u8], save_in_sent_items: bool) -> Result<()> {
            self.sent
                .borrow_mut()
                .push((raw_mime.to_vec(), save_in_sent_items));
            if let Some(message) = self.error.borrow().clone() {
                return Err(Error::Network(message));
            }
            Ok(())
        }
    }

    #[test]
    fn send_eml_mock_transport_sends_final_bytes_once_and_hints_on_network_error() {
        let account = AccountConfig {
            email: "alice@example.com".to_string(),
            server: "mail.example.com".to_string(),
            device_id: "eascli-12345678".to_string(),
            device_type: "eascli".to_string(),
        };
        let raw = concat!(
            "From: Bob <bob@example.com>\r\n",
            "To: bob@example.com\r\n",
            "Cc: carol@example.com\r\n",
            "Bcc: hidden-bcc@example.com\r\n",
            "Subject: corrected\r\n",
            "\r\n",
            "secret body\r\n"
        )
        .as_bytes()
        .to_vec();
        let prepared =
            eml_import::prepare_raw_eml(&raw, "alice@example.com", true).expect("prepare eml");
        assert!(prepared.from_corrected);
        let recipients =
            eml_import::parse_top_level_recipients(&prepared.mime).expect("recipients");
        let subject = eml_import::top_level_subject(&prepared.mime).expect("subject");
        let request = EmlSendRequest {
            account: &account,
            prepared: &prepared,
            recipients: &recipients,
            subject: &subject,
            dry_run: false,
            no_save_sent: false,
        };
        let transport = MockRawEmlTransport::new();
        let output = eml_send_request_with_transport(&request, &transport, true)
            .expect("mock send succeeds");
        assert!(!output.contains("hidden-bcc@example.com"), "{output}");
        assert!(!output.contains("secret body"), "{output}");
        let value: serde_json::Value = serde_json::from_str(&output).expect("json");
        assert_eq!(value["sent"], true);
        assert_eq!(value["dry_run"], false);
        assert_eq!(value["to"], serde_json::json!(["bob@example.com"]));
        assert_eq!(value["cc"], serde_json::json!(["carol@example.com"]));
        assert_eq!(value["bcc_count"], 1);
        assert_eq!(value["subject"], "corrected");
        assert_eq!(value["from_corrected"], true);
        assert_eq!(value["from_original"], "bob@example.com");
        assert_eq!(value["from_final"], "alice@example.com");
        assert!(value["warning"].as_str().unwrap().contains("HTTP 200"));
        assert!(value.get("headers").is_none());
        assert!(value.get("mime_bytes").is_none());
        assert_eq!(
            transport.sent.borrow().as_slice(),
            &[(prepared.mime.clone(), true)]
        );

        let no_save = EmlSendRequest {
            no_save_sent: true,
            ..EmlSendRequest {
                account: &account,
                prepared: &prepared,
                recipients: &recipients,
                subject: &subject,
                dry_run: false,
                no_save_sent: false,
            }
        };
        let transport = MockRawEmlTransport::new();
        eml_send_request_with_transport(&no_save, &transport, true).expect("no-save send");
        assert!(!transport.sent.borrow()[0].1);

        let transport = MockRawEmlTransport::new();
        *transport.error.borrow_mut() = Some("request timed out".to_string());
        let err = eml_send_request_with_transport(&request, &transport, false)
            .expect_err("network error");
        assert!(matches!(err, Error::Network(_)), "got {err:?}");
        let message = err.to_string();
        assert!(message.contains("not retried automatically"), "{message}");
        assert!(message.contains("may already have accepted"), "{message}");
        assert_eq!(transport.sent.borrow().len(), 1, "must not retry SendMail");

        // From 拒绝发生在构造请求前：没有 SendMail 调用。
        let rejected_transport = MockRawEmlTransport::new();
        let err = eml_import::prepare_raw_eml(&raw, "alice@example.com", false)
            .expect_err("mismatch rejected");
        assert!(matches!(err, Error::InvalidInput(_)), "got {err:?}");
        assert!(rejected_transport.sent.borrow().is_empty());
    }

    #[test]
    fn send_eml_output_enumerates_attachments_and_marks_opaque_smime_unknown() {
        let account = AccountConfig {
            email: "alice@example.com".to_string(),
            server: "mail.example.com".to_string(),
            device_id: "eascli-12345678".to_string(),
            device_type: "eascli".to_string(),
        };
        let with_attachments = concat!(
            "From: alice@example.com\r\n",
            "To: bob@example.com\r\n",
            "Subject: attachments\r\n",
            "MIME-Version: 1.0\r\n",
            "Content-Type: multipart/mixed; boundary=\"mix\"\r\n",
            "\r\n",
            "--mix\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n",
            "\r\n",
            "secret attachment body\r\n",
            "--mix\r\n",
            "Content-Type: application/pdf; name=\"doc.pdf\"\r\n",
            "Content-Disposition: attachment; filename=\"doc.pdf\"\r\n",
            "Content-Transfer-Encoding: base64\r\n",
            "\r\n",
            "aGVsbG8=\r\n",
            "--mix\r\n",
            "Content-Type: text/plain; name=\"notes.txt\"\r\n",
            "Content-Disposition: attachment; filename=\"notes.txt\"\r\n",
            "\r\n",
            "notes content\r\n",
            "--mix--\r\n"
        );
        let prepared =
            eml_import::prepare_raw_eml(with_attachments.as_bytes(), "alice@example.com", false)
                .expect("prepare eml");
        let recipients =
            eml_import::parse_top_level_recipients(&prepared.mime).expect("recipients");
        let subject = eml_import::top_level_subject(&prepared.mime).expect("subject");
        let dry_run = EmlSendRequest {
            account: &account,
            prepared: &prepared,
            recipients: &recipients,
            subject: &subject,
            dry_run: true,
            no_save_sent: false,
        };
        let never = NeverTransport;
        let human = eml_send_request_with_transport(&dry_run, &never, false)
            .expect("attachments dry run human");
        assert!(
            human.contains("Attachments: 2 (doc.pdf, notes.txt)"),
            "{human}"
        );
        assert!(!human.contains("secret attachment body"), "{human}");
        let json = eml_send_request_with_transport(&dry_run, &never, true)
            .expect("attachments dry run json");
        assert!(!json.contains("secret attachment body"), "{json}");
        let value: serde_json::Value = serde_json::from_str(&json).expect("json");
        assert_eq!(
            value["attachments"],
            serde_json::json!(["doc.pdf", "notes.txt"])
        );
        assert!(value.get("attachments_unknown").is_none(), "{json}");

        let send = EmlSendRequest {
            dry_run: false,
            ..EmlSendRequest {
                account: &account,
                prepared: &prepared,
                recipients: &recipients,
                subject: &subject,
                dry_run: true,
                no_save_sent: false,
            }
        };
        let transport = MockRawEmlTransport::new();
        let human =
            eml_send_request_with_transport(&send, &transport, false).expect("formal human");
        assert!(
            human.contains("Attachments: 2 (doc.pdf, notes.txt)"),
            "{human}"
        );
        let json = eml_send_request_with_transport(&send, &transport, true).expect("formal json");
        let value: serde_json::Value = serde_json::from_str(&json).expect("json");
        assert_eq!(value["sent"], true);
        assert_eq!(
            value["attachments"],
            serde_json::json!(["doc.pdf", "notes.txt"])
        );
        assert!(value.get("attachments_unknown").is_none(), "{json}");
        assert_eq!(transport.sent.borrow().len(), 2);

        // S/MIME 不透明信封：附件无法枚举，明确 unknown 而不是伪造 0。
        let opaque = concat!(
            "From: alice@example.com\r\n",
            "To: bob@example.com\r\n",
            "Subject: opaque\r\n",
            "Content-Type: application/pkcs7-mime; smime-type=enveloped-data; name=\"smime.p7m\"\r\n",
            "Content-Transfer-Encoding: base64\r\n",
            "\r\n",
            "U1lOVEhFVElD\r\n"
        );
        let prepared = eml_import::prepare_raw_eml(opaque.as_bytes(), "alice@example.com", false)
            .expect("prepare opaque");
        let recipients =
            eml_import::parse_top_level_recipients(&prepared.mime).expect("recipients");
        let subject = eml_import::top_level_subject(&prepared.mime).expect("subject");
        let dry_run = EmlSendRequest {
            account: &account,
            prepared: &prepared,
            recipients: &recipients,
            subject: &subject,
            dry_run: true,
            no_save_sent: false,
        };
        let human =
            eml_send_request_with_transport(&dry_run, &never, false).expect("opaque dry run human");
        assert!(human.contains("Attachments: unknown"), "{human}");
        assert!(!human.contains("Attachments: 0"), "{human}");
        let json =
            eml_send_request_with_transport(&dry_run, &never, true).expect("opaque dry run json");
        let value: serde_json::Value = serde_json::from_str(&json).expect("json");
        assert_eq!(value["attachments"], serde_json::json!([]));
        assert_eq!(value["attachments_unknown"], true);
    }

    #[test]
    fn draft_import_output_serializes_from_bytes_note_warning_and_no_bcc() {
        let output = DraftImportOutput {
            operation: "draft_import",
            id: Some(7),
            server_id: "2:import".to_string(),
            bytes: 123,
            from_corrected: true,
            from_original: None,
            from_final: "alice@example.com".to_string(),
            note: DRAFT_IMPORT_NOTE,
            warning: Some("local row not written".to_string()),
        };
        let json = to_json(&output).expect("json");
        let value: serde_json::Value = serde_json::from_str(&json).expect("parse");
        assert_eq!(value["operation"], "draft_import");
        assert_eq!(value["id"], 7);
        assert_eq!(value["server_id"], "2:import");
        assert_eq!(value["bytes"], 123);
        assert_eq!(value["from_corrected"], true);
        assert!(value.get("from_original").is_some());
        assert!(value["from_original"].is_null());
        assert_eq!(value["from_final"], "alice@example.com");
        assert!(value["note"].as_str().unwrap().contains("draft edit"));
        assert!(value["note"].as_str().unwrap().contains("draft send"));
        assert!(value["note"]
            .as_str()
            .unwrap()
            .contains("sync` will not clear"));
        assert!(value["note"].as_str().unwrap().contains("export"));
        assert!(value["note"].as_str().unwrap().contains("send --eml"));
        assert_eq!(value["warning"], "local row not written");

        let human = format_draft_import_output(&output);
        assert!(
            human.contains("draft imported: id 7, server_id 2:import, bytes 123"),
            "{human}"
        );
        assert!(human.contains("from_corrected: true"), "{human}");
        assert!(human.contains("from_original: (none)"), "{human}");
        assert!(human.contains("from_final: alice@example.com"), "{human}");
        assert!(human.contains("note: "), "{human}");
        assert!(human.contains("warning: local row not written"), "{human}");
    }

    #[test]
    fn certs_output_formats_found_missing_human_json_and_missing_error() {
        let not_before = chrono::DateTime::parse_from_rfc3339("2025-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let not_after = chrono::DateTime::parse_from_rfc3339("2030-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let outcome = certs_service::CertLookupOutcome {
            requested: vec![
                "alice@example.com".to_string(),
                "bob@example.com".to_string(),
            ],
            found: vec![certs_service::RecipientCert {
                email: "alice@example.com".to_string(),
                cert_der: b"not-shown-in-output".to_vec(),
                subject: "CN=Alice".to_string(),
                issuer: "CN=Test CA".to_string(),
                not_before,
                not_after,
                fingerprint_sha256: "aa11bb22".to_string(),
                source: "gal".to_string(),
            }],
            missing: vec![certs_service::MissingCert {
                email: "bob@example.com".to_string(),
                reason: "not found in GAL".to_string(),
            }],
        };

        let human = render_certs_output(&outcome, false).expect("human certs");
        assert!(human.contains("alice@example.com"), "{human}");
        assert!(human.contains("  subject: CN=Alice"), "{human}");
        assert!(human.contains("  issuer: CN=Test CA"), "{human}");
        assert!(
            human.contains("  validity: 2025-01-01T00:00:00Z ~ 2030-01-01T00:00:00Z"),
            "{human}"
        );
        assert!(human.contains("  source: gal"), "{human}");
        assert!(human.contains("  fingerprint: SHA256 aa11bb22"), "{human}");
        assert!(human.contains("bob@example.com"), "{human}");
        assert!(human.contains("  error: not found in GAL"), "{human}");
        assert!(!human.contains("not-shown-in-output"), "{human}");

        let json = render_certs_output(&outcome, true).expect("json certs");
        let value: serde_json::Value = serde_json::from_str(&json).expect("json");
        let entries = value.as_array().expect("array");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0]["email"], "alice@example.com");
        assert_eq!(entries[0]["subject"], "CN=Alice");
        assert_eq!(entries[0]["issuer"], "CN=Test CA");
        assert_eq!(entries[0]["not_before"], "2025-01-01T00:00:00Z");
        assert_eq!(entries[0]["not_after"], "2030-01-01T00:00:00Z");
        assert_eq!(entries[0]["fingerprint"], "aa11bb22");
        assert_eq!(entries[0]["source"], "gal");
        assert!(entries[0].get("error").is_none());
        assert_eq!(entries[1]["email"], "bob@example.com");
        assert_eq!(entries[1]["error"], "not found in GAL");
        assert!(entries[1].get("subject").is_none());
        assert!(entries[1].get("fingerprint").is_none());
        assert!(!json.contains("not-shown-in-output"));

        let err = certs_missing_error(&outcome).expect("missing error");
        assert!(matches!(err, Error::InvalidInput(_)), "got {err:?}");
        let message = err.to_string();
        assert!(message.contains("bob@example.com"), "{message}");
        assert!(message.contains("not found in GAL"), "{message}");
        assert!(!message.contains("alice@example.com"), "{message}");

        let only_found = certs_service::CertLookupOutcome {
            requested: outcome.requested.clone(),
            found: outcome.found.clone(),
            missing: Vec::new(),
        };
        assert!(certs_missing_error(&only_found).is_none());
    }

    #[test]
    fn resolve_body_text_reads_body_file_and_reports_io_errors() {
        assert_eq!(
            resolve_body_text(Some("inline"), None).expect("inline body"),
            "inline"
        );
        let path = temp_config_path("send_body_file").with_file_name("body.txt");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "file body").unwrap();
        assert_eq!(
            resolve_body_text(None, Some(&path)).expect("file body"),
            "file body"
        );
        let missing = path.with_file_name("missing.txt");
        let err = resolve_body_text(None, Some(&missing)).expect_err("missing file");
        assert!(matches!(err, Error::InvalidInput(_)));
        assert!(err.to_string().contains("missing.txt"));
        assert!(resolve_body_text(None, None).is_err());
        assert!(resolve_body_text(Some("x"), Some(&path)).is_err());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn cli_parses_mark_move_delete_subcommands_from_main_tests() {
        let cli = Cli::try_parse_from(["eas-cli", "mark", "42", "--read"]).expect("parse mark");
        assert_eq!(
            cli.command,
            Command::Mark {
                target: "42".to_string(),
                by_id: false,
                folder: None,
                read: true,
                unread: false,
            }
        );
        assert!(Cli::try_parse_from(["eas-cli", "mark", "42"]).is_err());
        assert!(Cli::try_parse_from(["eas-cli", "mark", "42", "--read", "--unread"]).is_err());

        let cli = Cli::try_parse_from(["eas-cli", "--json", "move", "1:abc", "垃圾邮件"])
            .expect("parse move");
        assert!(cli.json);
        assert_eq!(
            cli.command,
            Command::Move {
                target: "1:abc".to_string(),
                destination: "垃圾邮件".to_string(),
                by_id: false,
                folder: None,
            }
        );
        assert!(Cli::try_parse_from(["eas-cli", "move", "42"]).is_err());

        let cli =
            Cli::try_parse_from(["eas-cli", "delete", "42", "--permanent"]).expect("parse delete");
        assert_eq!(
            cli.command,
            Command::Delete {
                target: "42".to_string(),
                by_id: false,
                folder: None,
                permanent: true,
            }
        );
        assert!(Cli::try_parse_from(["eas-cli", "delete"]).is_err());
    }

    #[test]
    fn mark_move_delete_outputs_serialize_and_format() {
        // mark
        let mut message = sample_stored_message(7);
        message.server_id = "1:abc".to_string();
        message.read = true;
        let mark = mutate_service::MarkOutcome {
            message,
            read: true,
            sync_key: Some("102".to_string()),
            item_status: 1,
        };
        let output = MarkOutput::from_outcome(&mark);
        let json = to_json(&output).expect("mark json");
        let value: serde_json::Value = serde_json::from_str(&json).expect("parse json");
        assert_eq!(value["operation"], "mark");
        assert_eq!(value["message_id"], 7);
        assert_eq!(value["server_id"], "1:abc");
        assert_eq!(value["read"], true);
        assert_eq!(value["sync_key"], "102");
        assert_eq!(value["item_status"], 1);
        assert_eq!(
            format_mark_outcome(&mark),
            "marked message 7 (1:abc) as read, sync_key=102\n"
        );

        // move
        let src_folder = crate::store::StoredFolder {
            id: 1,
            account_id: 1,
            server_id: "1".to_string(),
            parent_id: "0".to_string(),
            name: "收件箱".to_string(),
            folder_type: 2,
            last_sync: None,
        };
        let dest_folder = crate::store::StoredFolder {
            id: 2,
            account_id: 1,
            server_id: "5".to_string(),
            parent_id: "0".to_string(),
            name: "垃圾邮件".to_string(),
            folder_type: 12,
            last_sync: None,
        };
        let move_outcome = mutate_service::MoveMessageOutcome {
            message_id: 7,
            src_msg_id: "1:abc".to_string(),
            dst_msg_id: "5:abc".to_string(),
            src_folder,
            dest_folder,
            local_update: crate::store::RelocateOutcome::Moved,
        };
        let output = MoveOutput::from_outcome(&move_outcome);
        let json = to_json(&output).expect("move json");
        let value: serde_json::Value = serde_json::from_str(&json).expect("parse json");
        assert_eq!(value["operation"], "move");
        assert_eq!(value["message_id"], 7);
        assert_eq!(value["server_id"], "1:abc");
        assert_eq!(value["src_folder"], "收件箱");
        assert_eq!(value["dest_folder"], "垃圾邮件");
        assert_eq!(value["dest_folder_id"], 2);
        assert_eq!(value["dest_folder_server_id"], "5");
        assert_eq!(value["dst_server_id"], "5:abc");
        assert_eq!(value["local_update"], "moved");
        assert!(value["kept_message_id"].is_null());
        assert_eq!(
            format_move_outcome(&move_outcome),
            "moved message 7 (1:abc) to 垃圾邮件 [server_id=5], dst_server_id=5:abc, local moved\n"
        );

        // delete（软删除 + relocate）
        let mut message = sample_stored_message(7);
        message.server_id = "1:abc".to_string();
        let delete_outcome = mutate_service::DeleteOutcome {
            message,
            permanent: false,
            new_server_id: Some("4:abc".to_string()),
            local_update: mutate_service::DeleteLocalUpdate::Relocated {
                message_id: 7,
                folder_id: 4,
                server_id: "4:abc".to_string(),
            },
            sync_key: Some("108".to_string()),
            item_status: 1,
        };
        let output = DeleteOutput::from_outcome(&delete_outcome);
        let json = to_json(&output).expect("delete json");
        let value: serde_json::Value = serde_json::from_str(&json).expect("parse json");
        assert_eq!(value["operation"], "delete");
        assert_eq!(value["message_id"], 7);
        assert_eq!(value["server_id"], "1:abc");
        assert_eq!(value["permanent"], false);
        assert_eq!(value["new_server_id"], "4:abc");
        assert_eq!(value["local_update"], "relocated");
        assert_eq!(value["local_message_id"], 7);
        assert_eq!(value["sync_key"], "108");
        assert_eq!(value["item_status"], 1);
        assert_eq!(
            format_delete_outcome(&delete_outcome),
            "deleted message 7 (1:abc) to deleted items, new_server_id=4:abc, local relocated (message 7), sync_key=108\n"
        );

        // 永久删除
        let permanent_outcome = mutate_service::DeleteOutcome {
            message: delete_outcome.message.clone(),
            permanent: true,
            new_server_id: None,
            local_update: mutate_service::DeleteLocalUpdate::Deleted,
            sync_key: None,
            item_status: 1,
        };
        assert_eq!(
            format_delete_outcome(&permanent_outcome),
            "deleted message 7 (1:abc) permanently, local deleted\n"
        );
    }

    #[test]
    fn mutation_human_output_sanitizes_control_chars() {
        let mut message = sample_stored_message(7);
        message.server_id = "1:evil\u{7}id\nnext".to_string();
        let mark = mutate_service::MarkOutcome {
            message,
            read: false,
            sync_key: Some("102\u{1B}[31m".to_string()),
            item_status: 1,
        };
        let line = format_mark_outcome(&mark);
        assert_eq!(line.matches('\n').count(), 1, "line={line:?}");
        assert!(
            line.starts_with("marked message 7 (1:evil id next) as unread"),
            "{line:?}"
        );
        assert!(
            !line.contains('\u{7}') && !line.contains('\u{1B}'),
            "{line:?}"
        );
    }

    #[test]
    fn mark_service_updates_local_db_from_main_tests() {
        use crate::eas::models::PresentFields;
        use crate::eas::transport::CommandTransport;
        use crate::store::NewMessage;
        use std::cell::RefCell;

        struct RecordingTransport {
            requests: RefCell<Vec<(String, Vec<u8>, bool)>>,
        }

        impl CommandTransport for RecordingTransport {
            fn post(&self, cmd: &str, body: &[u8], idempotent: bool) -> Result<Vec<u8>> {
                self.requests
                    .borrow_mut()
                    .push((cmd.to_string(), body.to_vec(), idempotent));
                let root = WbxmlNode::with_children(
                    tokens::PAGE_AIRSYNC,
                    "Sync",
                    vec![WbxmlNode::with_children(
                        tokens::PAGE_AIRSYNC,
                        "Collections",
                        vec![WbxmlNode::with_children(
                            tokens::PAGE_AIRSYNC,
                            "Collection",
                            vec![
                                WbxmlNode::text(tokens::PAGE_AIRSYNC, "SyncKey", "102"),
                                WbxmlNode::text(tokens::PAGE_AIRSYNC, "CollectionId", "1"),
                                WbxmlNode::text(tokens::PAGE_AIRSYNC, "Status", "1"),
                                WbxmlNode::with_children(
                                    tokens::PAGE_AIRSYNC,
                                    "Responses",
                                    vec![WbxmlNode::with_children(
                                        tokens::PAGE_AIRSYNC,
                                        "Change",
                                        vec![
                                            WbxmlNode::text(
                                                tokens::PAGE_AIRSYNC,
                                                "ServerId",
                                                "1:abc",
                                            ),
                                            WbxmlNode::text(tokens::PAGE_AIRSYNC, "Status", "1"),
                                        ],
                                    )],
                                ),
                            ],
                        )],
                    )],
                );
                Ok(wbxml::encode(&root).expect("encode mutation response"))
            }
        }

        let config_path = temp_config_path("mark_service");
        let dir = config_path.parent().unwrap().to_path_buf();
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(&dir.join("eas.db")).expect("open store");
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
        let folder_id = folders[0].id;
        store.save_sync_key(folder_id, "101").unwrap();
        let id = store
            .upsert_message(
                folder_id,
                &NewMessage {
                    server_id: "1:abc".to_string(),
                    subject: Some("s".to_string()),
                    body_text: Some("b".to_string()),
                    body_state: "full".to_string(),
                    present: PresentFields::all(),
                    ..NewMessage::default()
                },
            )
            .unwrap();

        let transport = RecordingTransport {
            requests: RefCell::new(Vec::new()),
        };
        let outcome =
            mutate_service::mark_message(&transport, &store, "1:abc", true).expect("mark");
        assert_eq!(outcome.message.id, id);
        assert!(outcome.message.read);
        assert!(store.get_message(id).unwrap().unwrap().read);
        assert_eq!(
            store.get_sync_key(folder_id).unwrap().as_deref(),
            Some("102")
        );
        let requests = transport.requests.borrow();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].0, "Sync");
        assert!(!requests[0].2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn search_output_formats_tables_bytes_and_filters() {
        let dir = std::env::temp_dir().join(format!(
            "eas-cli-main-test-{}-search-output",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(&dir.join("eas.db")).unwrap();
        let account = AccountConfig {
            email: "alice@example.com".to_string(),
            server: "mail.example.com".to_string(),
            device_id: "eascli-12345678".to_string(),
            device_type: "eascli".to_string(),
        };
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
                ],
            )
            .unwrap();
        let inbox_id = folders.iter().find(|f| f.server_id == "1").unwrap().id;
        let junk_id = folders.iter().find(|f| f.server_id == "5").unwrap().id;
        store
            .upsert_message(
                inbox_id,
                &crate::store::NewMessage {
                    server_id: "1:report".to_string(),
                    subject: Some("Report 中文".to_string()),
                    from_addr: Some("Alice <alice@example.com>".to_string()),
                    received_at: Some("2026-12-20T10:00:00.000Z".to_string()),
                    read: true,
                    body_text: Some("body".to_string()),
                    ..crate::store::NewMessage::default()
                },
            )
            .unwrap();
        store
            .upsert_message(
                junk_id,
                &crate::store::NewMessage {
                    server_id: "5:report".to_string(),
                    subject: Some("Report junk".to_string()),
                    from_addr: Some("spam@example.com".to_string()),
                    received_at: Some("2026-12-22T10:00:00.000Z".to_string()),
                    read: false,
                    body_text: Some("body".to_string()),
                    ..crate::store::NewMessage::default()
                },
            )
            .unwrap();

        // human：跨文件夹、按时间倒序、含文件夹列。
        let text = search_output(&store, &account, "report", None, false, 20, false).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 3);
        assert!(lines[0].contains("文件夹"));
        assert!(lines[1].contains("垃圾邮件"));
        assert!(lines[1].ends_with("未读"));
        assert!(lines[2].contains("收件箱"));
        assert!(lines[2].contains("Report 中文"));
        assert!(lines[2].ends_with("已读"));

        // folder 限定 + unread + limit。
        let text =
            search_output(&store, &account, "report", Some("垃圾邮件"), true, 1, false).unwrap();
        assert_eq!(text.lines().count(), 2);
        assert!(text.contains("Report junk"));
        assert!(!text.contains("Report 中文"));

        // 无结果提示为空。
        assert_eq!(
            search_output(&store, &account, "nothing-matches", None, false, 20, false).unwrap(),
            "no messages found\n"
        );

        // JSON 数组：消息字段 + folder_server_id/folder_name。
        let json = search_output(&store, &account, "report", None, false, 20, true).unwrap();
        let value: serde_json::Value = serde_json::from_str(&json).expect("search json");
        let array = value.as_array().expect("array");
        assert_eq!(array.len(), 2);
        assert_eq!(array[0]["server_id"], "5:report");
        assert_eq!(array[0]["folder_server_id"], "5");
        assert_eq!(array[0]["folder_name"], "垃圾邮件");
        assert_eq!(array[1]["folder_server_id"], "1");
        assert_eq!(array[1]["folder_name"], "收件箱");
        assert!(array[0]["id"].is_i64());
        assert!(array[0]["attachments"].is_array());

        let empty_json =
            search_output(&store, &account, "nothing-matches", None, false, 20, true).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&empty_json).unwrap(),
            serde_json::json!([])
        );

        // 未知文件夹可读错误。
        let err = search_output(&store, &account, "report", Some("不存在"), false, 20, false)
            .expect_err("unknown folder");
        assert!(err.to_string().contains("不存在"));

        // 空 query（绕过 clap 直接调用 service 层）报输入错误。
        let err = search_output(&store, &account, "   ", None, false, 20, false)
            .expect_err("empty query");
        assert!(matches!(err, Error::InvalidInput(_)), "got {err:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn format_search_table_sanitizes_and_truncates_columns() {
        let mut message = sample_stored_message(9);
        message.subject = Some(format!("bad\x1b[31m\nsubject {}", "x".repeat(60)));
        message.from_addr = Some("Alice\nBob".to_string());
        let result = SearchResult {
            message,
            folder_server_id: "1".to_string(),
            folder_name: format!("长文件夹名\x07{}", "名".repeat(20)),
        };
        let table = format_search_table(&[result]);
        let lines: Vec<&str> = table.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(!table.contains('\x1b'));
        assert!(!table.contains('\x07'));
        assert!(lines[0].contains("文件夹"));
        assert!(lines[1].contains("…"));
        assert!(lines[1].ends_with("未读"));
        assert_eq!(format_search_table(&[]), "no messages found\n");
    }

    #[test]
    fn error_output_never_contains_credentials_or_auth_header() {
        let marker = "SENSITIVE_MARKER_987654321";
        let leaked_body = format!("password={marker}&Authorization=Basic {marker}&token={marker}");
        let server = MockServer::start(vec![MockResponse::status(401, leaked_body)]);
        let path = temp_config_path("auth_leak_audit");
        let (calls, store) = fake_keychain_store();
        let factory = http_factory(&server.host());
        let err = login_with(
            &path,
            "alice@example.com",
            "mail.example.com",
            marker,
            &factory,
            &store,
        )
        .expect_err("401 should fail");
        let rendered = format!("{err} | {err:?}");
        assert!(!rendered.contains(marker), "leaked: {rendered}");
        assert!(matches!(err, Error::Auth(_)), "got {err:?}");
        assert!(calls.borrow().is_empty());
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn export_human_and_json_output_match_contract() {
        let path = std::path::PathBuf::from("/tmp/data/eml/alice@example.com-1/1_abc.eml");
        let outcome = eml_service::ExportOutcome {
            id: 7,
            folder_id: 1,
            folder_server_id: "1".to_string(),
            server_id: "1:abc".to_string(),
            subject: Some("SECRET_SUBJECT_SENTINEL".to_string()),
            path: path.clone(),
            bytes: 42,
            body_type: 4,
            truncated: false,
        };
        let human = render_export_output(&outcome, false).unwrap();
        assert_eq!(
            human,
            "Exported 42 bytes to /tmp/data/eml/alice@example.com-1/1_abc.eml\n"
        );
        assert!(!human.contains("SECRET_SUBJECT_SENTINEL"));

        let json_text = render_export_output(&outcome, true).unwrap();
        let value: serde_json::Value = serde_json::from_str(json_text.trim()).unwrap();
        let object = value.as_object().unwrap();
        let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec![
                "body_type",
                "bytes",
                "folder_id",
                "folder_server_id",
                "id",
                "path",
                "server_id",
                "subject",
                "truncated"
            ]
        );
        assert_eq!(object["id"], 7);
        assert_eq!(object["folder_id"], 1);
        assert_eq!(object["folder_server_id"], "1");
        assert_eq!(object["server_id"], "1:abc");
        assert_eq!(object["subject"], "SECRET_SUBJECT_SENTINEL");
        assert_eq!(object["path"], path.to_str().unwrap());
        assert_eq!(object["bytes"], 42);
        assert_eq!(object["body_type"], 4);
        assert_eq!(object["truncated"], false);

        let null_subject = eml_service::ExportOutcome {
            subject: None,
            ..outcome
        };
        let json_null: serde_json::Value =
            serde_json::from_str(render_export_output(&null_subject, true).unwrap().trim())
                .unwrap();
        assert!(json_null["subject"].is_null());
        assert!(json_null.as_object().unwrap().contains_key("subject"));
    }

    #[test]
    fn cli_parses_draft_subcommands_and_option_rules() {
        let cli = Cli::try_parse_from([
            "eas-cli",
            "draft",
            "new",
            "--to",
            "a@example.com,b@example.com",
            "--to",
            "c@example.com",
            "--cc",
            "d@example.com",
            "--subject",
            "s",
            "--body",
            "hi",
            "--html",
            "--attach",
            "/tmp/a.txt",
        ])
        .expect("parse draft new");
        match cli.command {
            Command::Draft {
                action:
                    DraftAction::New {
                        to,
                        cc,
                        bcc,
                        reply_to,
                        all,
                        no_quote,
                        subject,
                        body,
                        body_file,
                        html,
                        attach,
                    },
            } => {
                assert_eq!(
                    to,
                    Some(vec![
                        "a@example.com,b@example.com".to_string(),
                        "c@example.com".to_string()
                    ])
                );
                assert_eq!(cc, Some(vec!["d@example.com".to_string()]));
                assert!(reply_to.is_none());
                assert!(!all);
                assert!(!no_quote);
                assert!(bcc.is_empty());
                assert_eq!(subject.as_deref(), Some("s"));
                assert_eq!(body.as_deref(), Some("hi"));
                assert!(body_file.is_none());
                assert!(html);
                assert_eq!(attach, vec![PathBuf::from("/tmp/a.txt")]);
            }
            other => panic!("unexpected command {other:?}"),
        }

        let cli = Cli::try_parse_from([
            "eas-cli",
            "draft",
            "edit",
            "2",
            "--to",
            "",
            "--subject",
            "",
            "--html",
            "--attach",
            "x",
            "--attach",
            "y",
            "--id",
        ])
        .expect("parse draft edit");
        match cli.command {
            Command::Draft {
                action:
                    DraftAction::Edit {
                        target,
                        to,
                        cc,
                        bcc,
                        subject,
                        body,
                        body_file,
                        html,
                        text,
                        attach,
                        no_attach,
                        by_id,
                    },
            } => {
                assert_eq!(target, "2");
                let to = to.expect("to present");
                assert!(split_addresses(&to).is_empty(), "empty --to clears: {to:?}");
                assert!(cc.is_none());
                assert!(bcc.is_empty());
                assert_eq!(subject.as_deref(), Some(""));
                assert!(body.is_none());
                assert!(body_file.is_none());
                assert!(html);
                assert!(!text);
                assert_eq!(attach, vec![PathBuf::from("x"), PathBuf::from("y")]);
                assert!(!no_attach);
                assert!(by_id);
            }
            other => panic!("unexpected command {other:?}"),
        }

        let cli = Cli::try_parse_from([
            "eas-cli",
            "draft",
            "send",
            "3",
            "--bcc",
            "secret1@example.com,secret2@example.com",
            "--sign",
            "--encrypt",
            "--pfx",
            "/tmp/id.pfx",
            "--pfx-pass-stdin",
            "--dry-run",
            "--id",
        ])
        .expect("parse draft send");
        match cli.command {
            Command::Draft {
                action:
                    DraftAction::Send {
                        target,
                        bcc,
                        sign,
                        encrypt,
                        pfx,
                        pfx_pass_stdin,
                        dry_run,
                        by_id,
                    },
            } => {
                assert_eq!(target, "3");
                assert_eq!(
                    bcc,
                    vec!["secret1@example.com,secret2@example.com".to_string()]
                );
                assert!(sign);
                assert!(encrypt);
                assert_eq!(pfx, Some(PathBuf::from("/tmp/id.pfx")));
                assert!(pfx_pass_stdin);
                assert!(dry_run);
                assert!(by_id);
            }
            other => panic!("unexpected command {other:?}"),
        }

        let cli = Cli::try_parse_from(["eas-cli", "draft", "delete", "4", "--id"])
            .expect("parse draft delete");
        match cli.command {
            Command::Draft {
                action: DraftAction::Delete { target, by_id, .. },
            } => {
                assert_eq!(target, "4");
                assert!(by_id);
            }
            other => panic!("unexpected command {other:?}"),
        }

        assert!(Cli::try_parse_from(["eas-cli", "draft", "new", "--body", "a"]).is_ok());
        assert!(Cli::try_parse_from([
            "eas-cli",
            "draft",
            "new",
            "--body",
            "a",
            "--body-file",
            "b"
        ])
        .is_err());
        assert!(
            Cli::try_parse_from(["eas-cli", "draft", "edit", "1", "--html", "--text"]).is_err()
        );
        assert!(Cli::try_parse_from([
            "eas-cli",
            "draft",
            "edit",
            "1",
            "--attach",
            "a",
            "--no-attach"
        ])
        .is_err());
        assert!(Cli::try_parse_from([
            "eas-cli",
            "draft",
            "edit",
            "1",
            "--body",
            "a",
            "--body-file",
            "b"
        ])
        .is_err());
    }

    #[test]
    fn draft_new_edit_reject_bcc_and_new_requires_a_field_before_network_or_config() {
        let missing = Path::new("/nonexistent/eas-cli-draft-test.toml");
        let err = execute_draft_new(missing, &DraftNewInput::default(), false)
            .expect_err("draft new with no fields");
        assert!(matches!(err, Error::InvalidInput(_)), "got {err:?}");
        assert!(err.to_string().contains("at least one field"));

        let secret = "secret-bcc@example.com";
        let err = execute_draft_new(
            missing,
            &DraftNewInput {
                to: Some(vec!["to@example.com".to_string()]),
                bcc: vec![secret.to_string()],
                ..Default::default()
            },
            false,
        )
        .expect_err("draft new rejects bcc");
        assert!(matches!(err, Error::InvalidInput(_)), "got {err:?}");
        let text = err.to_string();
        assert!(text.contains("draft send <TARGET> --bcc"), "{text}");
        assert!(!text.contains(secret), "must not echo bcc address: {text}");

        let err = execute_draft_edit(
            missing,
            &DraftEditInput {
                target: "1".to_string(),
                bcc: vec![secret.to_string()],
                ..Default::default()
            },
            false,
        )
        .expect_err("draft edit rejects bcc");
        assert!(matches!(err, Error::InvalidInput(_)), "got {err:?}");
        let text = err.to_string();
        assert!(text.contains("draft send <TARGET> --bcc"), "{text}");
        assert!(!text.contains(secret), "must not echo bcc address: {text}");

        // 非法 target 在加载配置之前就报错。
        let err = execute_draft_edit(
            missing,
            &DraftEditInput {
                target: "not-a-sequence".to_string(),
                subject: Some("x".to_string()),
                ..Default::default()
            },
            false,
        )
        .expect_err("invalid target");
        assert!(matches!(err, Error::InvalidInput(_)), "got {err:?}");
    }

    #[test]
    fn draft_new_edit_delete_outputs_include_json_fields_and_human_status() {
        let new_outcome = draft_service::DraftNewOutcome {
            message_id: Some(11),
            server_id: "2:add-1".to_string(),
            folder: "草稿箱".to_string(),
            folder_server_id: "2".to_string(),
            subject: "Hello".to_string(),
            body_is_html: true,
            attachments: vec![draft_service::DraftAttachmentInfo {
                name: "note.txt".to_string(),
                size: Some(5),
            }],
            sync_key: Some("sk-new".to_string()),
            warning: None,
        };
        let output = DraftNewOutput::from_outcome(&new_outcome);
        let json = to_json(&output).expect("new json");
        let value: serde_json::Value = serde_json::from_str(&json).expect("parse new json");
        assert_eq!(value["operation"], "draft_new");
        assert_eq!(value["id"], 11);
        assert_eq!(value["server_id"], "2:add-1");
        assert_eq!(value["folder"], "草稿箱");
        assert_eq!(value["folder_server_id"], "2");
        assert_eq!(value["subject"], "Hello");
        assert_eq!(value["body_is_html"], true);
        assert_eq!(value["attachments"][0]["name"], "note.txt");
        assert_eq!(value["attachments"][0]["size"], 5);
        assert_eq!(value["sync_key"], "sk-new");
        assert!(value.get("warning").is_none());
        let human = format_draft_new_output(&output);
        assert!(human.contains("draft created: id 11, server_id 2:add-1"));
        assert!(human.contains("Folder: 草稿箱 (2)"));
        assert!(human.contains("Subject: Hello"));
        assert!(human.contains("body_is_html=true"));
        assert!(human.contains("Attachments: 1 (note.txt (5 bytes))"));

        let edit_outcome = draft_service::DraftEditOutcome {
            message_id: Some(12),
            server_id: "2:add-2".to_string(),
            old_server_id: "2:add-1".to_string(),
            old_draft_deleted: false,
            folder: "草稿箱".to_string(),
            folder_server_id: "2".to_string(),
            subject: "Hello 2".to_string(),
            body_is_html: false,
            attachments: vec![],
            sync_key: Some("sk-edit".to_string()),
            warning: Some(
                "new draft saved but deleting old draft failed; old draft remains".to_string(),
            ),
            in_reply_to: None,
            references: Vec::new(),
        };
        let output = DraftEditOutput::from_outcome(&edit_outcome);
        let json = to_json(&output).expect("edit json");
        let value: serde_json::Value = serde_json::from_str(&json).expect("parse edit json");
        assert_eq!(value["operation"], "draft_edit");
        assert_eq!(value["id"], 12);
        assert_eq!(value["server_id"], "2:add-2");
        assert_eq!(value["old_server_id"], "2:add-1");
        assert_eq!(value["old_draft_deleted"], false);
        assert_eq!(value["folder"], "草稿箱");
        assert_eq!(value["folder_server_id"], "2");
        assert_eq!(value["subject"], "Hello 2");
        assert_eq!(value["body_is_html"], false);
        assert_eq!(value["sync_key"], "sk-edit");
        assert_eq!(
            value["warning"],
            "new draft saved but deleting old draft failed; old draft remains"
        );
        let human = format_draft_edit_output(&output);
        assert!(human.contains("draft edited: id 12, new server_id 2:add-2, old server_id 2:add-1"));
        assert!(human.contains("old_draft_deleted=false"));
        assert!(human.contains("body_is_html=false"));
        assert!(human.contains("Attachments: 0"));
        assert!(human.contains("warning: new draft saved"));

        let delete_outcome = draft_service::DraftDeleteOutcome {
            message_id: 12,
            server_id: "2:add-2".to_string(),
            folder: "草稿箱".to_string(),
            folder_server_id: "2".to_string(),
            sync_key: Some("sk-delete".to_string()),
            deleted: true,
            local_removed: true,
            warning: None,
        };
        let output = DraftDeleteOutput::from_outcome(&delete_outcome);
        let json = to_json(&output).expect("delete json");
        let value: serde_json::Value = serde_json::from_str(&json).expect("parse delete json");
        assert_eq!(value["operation"], "draft_delete");
        assert_eq!(value["id"], 12);
        assert_eq!(value["server_id"], "2:add-2");
        assert_eq!(value["folder"], "草稿箱");
        assert_eq!(value["folder_server_id"], "2");
        assert_eq!(value["permanent"], true);
        assert_eq!(value["sync_key"], "sk-delete");
        let human = format_draft_delete_output(&output);
        assert!(human.contains("draft deleted: id 12, server_id 2:add-2"));
        assert!(human.contains("Folder: 草稿箱 (2)"));
    }

    #[test]
    fn draft_send_dry_run_and_partial_failure_outputs_never_leak_bcc_addresses() {
        let folder = crate::store::StoredFolder {
            id: 1,
            account_id: 1,
            server_id: "2".to_string(),
            parent_id: "0".to_string(),
            name: "草稿箱".to_string(),
            folder_type: 3,
            last_sync: None,
        };
        let mut message = sample_stored_message(21);
        message.to_addrs = vec!["to@example.com".to_string()];
        message.cc_addrs = vec!["cc@example.com".to_string()];
        message.subject = Some("Quarterly".to_string());
        let identity = crate::store::MessageIdentity::new(1, &message);
        let plan = draft_service::DraftSendPlan {
            account_id: 1,
            folder,
            identity,
            message,
            from: "me@example.com".to_string(),
            bcc: vec![
                "secret-bcc-1@example.com".to_string(),
                "secret-bcc-2@example.com".to_string(),
            ],
        };
        let output = DraftSendOutput::from_plan(&plan, SignMode::Plain);
        let json = to_json(&output).expect("send plan json");
        let value: serde_json::Value = serde_json::from_str(&json).expect("parse send plan json");
        assert_eq!(value["operation"], "draft_send");
        assert_eq!(value["sent"], false);
        assert_eq!(value["dry_run"], true);
        assert_eq!(value["draft_deleted"], false);
        assert_eq!(value["local_removed"], false);
        assert_eq!(value["id"], 21);
        assert_eq!(value["server_id"], "1:msg21");
        assert_eq!(value["folder"], "草稿箱");
        assert_eq!(value["folder_server_id"], "2");
        assert_eq!(value["to"][0], "to@example.com");
        assert_eq!(value["cc"][0], "cc@example.com");
        assert_eq!(value["bcc_count"], 2);
        assert_eq!(value["subject"], "Quarterly");
        assert_eq!(value["body_is_html"], false);
        assert!(value.get("mode").is_none());
        assert!(value.get("warning").is_none());
        assert!(!json.contains("secret-bcc"), "json leaked bcc: {json}");
        let human = format_draft_send_output(&output);
        assert!(human.contains("dry run: draft send plan, not sent"));
        assert!(human.contains("Bcc: 2 recipient(s)"));
        assert!(human.contains("To: to@example.com"));
        assert!(human.contains("Cc: cc@example.com"));
        assert!(!human.contains("secret-bcc"), "human leaked bcc: {human}");

        // 带 S/MIME mode 的 dry-run 输出 mode 字段。
        let signed = DraftSendOutput::from_plan(&plan, SignMode::SignEncrypt);
        let value: serde_json::Value =
            serde_json::from_str(&to_json(&signed).expect("signed json")).expect("parse");
        assert_eq!(value["mode"], "sign_encrypt");

        let warning = "message sent but deleting draft failed; do not re-run draft send; \
                       delete manually with `eas-cli draft delete 21 --id`";
        let outcome = draft_service::DraftSendOutcome {
            message_id: 21,
            server_id: "1:msg21".to_string(),
            folder: "草稿箱".to_string(),
            folder_server_id: "2".to_string(),
            to: vec!["to@example.com".to_string()],
            cc: vec!["cc@example.com".to_string()],
            bcc_count: 2,
            subject: "Quarterly".to_string(),
            body_is_html: true,
            attachments: vec![draft_service::DraftAttachmentInfo {
                name: "report.pdf".to_string(),
                size: Some(42),
            }],
            mode: Some("sign".to_string()),
            sent: true,
            draft_deleted: false,
            local_removed: false,
            sync_key: Some("sk-send".to_string()),
            warning: Some(warning.to_string()),
            in_reply_to: None,
            references: Vec::new(),
        };
        let output = DraftSendOutput::from_outcome(&outcome);
        let json = to_json(&output).expect("send outcome json");
        let value: serde_json::Value = serde_json::from_str(&json).expect("parse outcome json");
        assert_eq!(value["operation"], "draft_send");
        assert_eq!(value["sent"], true);
        assert_eq!(value["dry_run"], false);
        assert_eq!(value["draft_deleted"], false);
        assert_eq!(value["local_removed"], false);
        assert_eq!(value["id"], 21);
        assert_eq!(value["server_id"], "1:msg21");
        assert_eq!(value["folder"], "草稿箱");
        assert_eq!(value["folder_server_id"], "2");
        assert_eq!(value["to"][0], "to@example.com");
        assert_eq!(value["cc"][0], "cc@example.com");
        assert_eq!(value["bcc_count"], 2);
        assert_eq!(value["subject"], "Quarterly");
        assert_eq!(value["body_is_html"], true);
        assert_eq!(value["attachments"][0]["name"], "report.pdf");
        assert_eq!(value["attachments"][0]["size"], 42);
        assert_eq!(value["mode"], "sign");
        assert_eq!(value["sync_key"], "sk-send");
        assert_eq!(value["warning"], warning);
        assert!(!json.contains("secret-bcc"));
        let human = format_draft_send_output(&output);
        assert!(human.contains("sent=true"));
        assert!(human.contains("draft_deleted=false"));
        assert!(human.contains("local_removed=false"));
        assert!(human.contains("Bcc: 2 recipient(s)"));
        assert!(human.contains("Mode: sign"));
        assert!(human.contains("warning: message sent but deleting draft failed"));
        assert!(!human.contains("secret-bcc"));
    }

    #[test]
    fn draft_send_output_reports_local_removed_true_and_false_with_recovery_warning() {
        let mut outcome = draft_service::DraftSendOutcome {
            message_id: 31,
            server_id: "2:msg31".to_string(),
            folder: "草稿箱".to_string(),
            folder_server_id: "2".to_string(),
            to: vec!["to@example.com".to_string()],
            cc: Vec::new(),
            bcc_count: 0,
            subject: "Local cleanup".to_string(),
            body_is_html: false,
            attachments: Vec::new(),
            mode: None,
            sent: true,
            draft_deleted: true,
            local_removed: false,
            sync_key: Some("sk-31".to_string()),
            warning: Some(
                "message was sent and the draft was deleted on server, but removing the local draft row failed; \
                 do not re-run `draft send`. Run `eas-cli draft delete 2:msg31 --id --local` to purge the stale local row."
                    .to_string(),
            ),
            in_reply_to: None,
            references: Vec::new(),
        };
        let output = DraftSendOutput::from_outcome(&outcome);
        let json = to_json(&output).expect("local cleanup json");
        let value: serde_json::Value =
            serde_json::from_str(&json).expect("parse local cleanup json");
        assert_eq!(value["sent"], true);
        assert_eq!(value["draft_deleted"], true);
        assert_eq!(value["local_removed"], false);
        assert!(value["warning"]
            .as_str()
            .unwrap()
            .contains("draft delete 2:msg31 --id --local"));
        let human = format_draft_send_output(&output);
        assert!(human.contains("sent=true\n"), "{human}");
        assert!(human.contains("draft_deleted=true\n"), "{human}");
        assert!(human.contains("local_removed=false\n"), "{human}");
        assert!(
            human.contains("warning: message was sent and the draft was deleted on server"),
            "{human}"
        );
        assert!(
            human.contains("eas-cli draft delete 2:msg31 --id --local"),
            "{human}"
        );

        // 正常发送并清理本地行：local_removed=true 且无 warning。
        outcome.local_removed = true;
        outcome.warning = None;
        let output = DraftSendOutput::from_outcome(&outcome);
        let json = to_json(&output).expect("normal json");
        let value: serde_json::Value = serde_json::from_str(&json).expect("parse normal json");
        assert_eq!(value["draft_deleted"], true);
        assert_eq!(value["local_removed"], true);
        assert!(value.get("warning").is_none(), "{value}");
        let human = format_draft_send_output(&output);
        assert!(human.contains("local_removed=true\n"), "{human}");
        assert!(!human.contains("warning:"), "{human}");
    }
    #[test]
    fn draft_partial_and_local_recovery_outputs_are_nullable_and_explicit() {
        let new_outcome = draft_service::DraftNewOutcome {
            message_id: None,
            server_id: "2:add-9".to_string(),
            folder: "草稿箱".to_string(),
            folder_server_id: "2".to_string(),
            subject: "Partial".to_string(),
            body_is_html: false,
            attachments: Vec::new(),
            sync_key: Some("sk-new".to_string()),
            warning: Some("draft 2:add-9 was created on server; Do not retry".to_string()),
        };
        let output = DraftNewOutput::from_outcome(&new_outcome);
        let value: serde_json::Value =
            serde_json::from_str(&to_json(&output).expect("new json")).expect("parse new json");
        assert!(value["id"].is_null());
        assert_eq!(value["server_id"], "2:add-9");
        let human = format_draft_new_output(&output);
        assert!(human.contains("(not saved locally)"), "{human}");
        assert!(human.contains("warning: "), "{human}");

        let edit_outcome = draft_service::DraftEditOutcome {
            message_id: None,
            server_id: "2:add-10".to_string(),
            old_server_id: "2:old".to_string(),
            old_draft_deleted: false,
            folder: "草稿箱".to_string(),
            folder_server_id: "2".to_string(),
            subject: "Partial edit".to_string(),
            body_is_html: false,
            attachments: Vec::new(),
            sync_key: Some("sk-edit".to_string()),
            warning: Some("new draft created locally failed; Do not retry".to_string()),
            in_reply_to: None,
            references: Vec::new(),
        };
        let output = DraftEditOutput::from_outcome(&edit_outcome);
        let value: serde_json::Value =
            serde_json::from_str(&to_json(&output).expect("edit json")).expect("parse edit json");
        assert!(value["id"].is_null());
        assert_eq!(value["old_draft_deleted"], false);
        let human = format_draft_edit_output(&output);
        assert!(human.contains("old_draft_deleted=false"), "{human}");
        assert!(human.contains("(not saved locally)"), "{human}");

        let delete_outcome = draft_service::DraftDeleteOutcome {
            message_id: 44,
            server_id: "2:old".to_string(),
            folder: "草稿箱".to_string(),
            folder_server_id: "2".to_string(),
            sync_key: None,
            deleted: false,
            local_removed: true,
            warning: Some("removed local draft row without contacting server".to_string()),
        };
        let output = DraftDeleteOutput::from_outcome(&delete_outcome);
        let value: serde_json::Value =
            serde_json::from_str(&to_json(&output).expect("delete json"))
                .expect("parse delete json");
        assert_eq!(value["permanent"], false);
        assert_eq!(value["deleted"], false);
        assert_eq!(value["local_removed"], true);
        let human = format_draft_delete_output(&output);
        assert!(human.contains("draft local row removed"), "{human}");
        assert!(human.contains("deleted=false"), "{human}");
        assert!(human.contains("local_removed=true"), "{human}");
        assert!(human.contains("warning: "), "{human}");
    }

    fn sample_reply_fields() -> ReplyOutputFields {
        ReplyOutputFields {
            reply_to_id: Some(4),
            original_server_id: Some("1:tieB".to_string()),
            original_message_id: Some("<orig@example.com>".to_string()),
            in_reply_to: Some("<orig@example.com>".to_string()),
            references: vec![
                "<root@example.com>".to_string(),
                "<orig@example.com>".to_string(),
            ],
            threading_unavailable: false,
            warnings: vec!["derived warning".to_string()],
        }
    }

    fn assert_reply_fields(value: &serde_json::Value, expected_id: Option<i64>) {
        for key in [
            "reply_to_id",
            "original_server_id",
            "original_message_id",
            "in_reply_to",
            "references",
            "threading_unavailable",
            "warnings",
        ] {
            assert!(
                value.as_object().unwrap().contains_key(key),
                "missing {key}: {value}"
            );
        }
        assert_eq!(
            value["reply_to_id"],
            expected_id.map_or(serde_json::Value::Null, |id| id.into())
        );
    }

    fn assert_no_reply_fields(value: &serde_json::Value) {
        for key in [
            "reply_to_id",
            "original_server_id",
            "original_message_id",
            "in_reply_to",
            "references",
            "threading_unavailable",
            "warnings",
        ] {
            assert!(
                !value.as_object().unwrap().contains_key(key),
                "unexpected {key}: {value}"
            );
        }
    }

    #[test]
    fn validate_no_quote_body_checks_option_presence_only() {
        assert!(validate_no_quote_body(true, None).is_err());
        assert!(validate_no_quote_body(true, Some("")).is_ok());
        assert!(validate_no_quote_body(true, Some("   ")).is_ok());
        assert!(validate_no_quote_body(false, None).is_ok());
    }

    #[test]
    fn send_output_serializes_reply_fields_only_when_reply_context_is_present() {
        let base = SendOutput {
            sent: false,
            dry_run: true,
            to: vec!["bob@example.com".to_string()],
            cc: Vec::new(),
            bcc_count: 0,
            subject: "Re: Hello".to_string(),
            attachments: Vec::new(),
            mode: None,
            headers: None,
            mime_bytes: None,
            reply: None,
            eml: None,
        };
        let ordinary: serde_json::Value =
            serde_json::from_str(&to_json(&base).expect("json")).expect("parse");
        assert_no_reply_fields(&ordinary);
        assert!(ordinary.get("warning").is_none());

        let mut reply_output = base;
        reply_output.reply = Some(sample_reply_fields());
        let value: serde_json::Value =
            serde_json::from_str(&to_json(&reply_output).expect("json")).expect("parse");
        assert_reply_fields(&value, Some(4));
        assert_eq!(value["original_server_id"], "1:tieB");
        assert_eq!(value["original_message_id"], "<orig@example.com>");
        assert_eq!(value["in_reply_to"], "<orig@example.com>");
        assert_eq!(
            value["references"],
            serde_json::json!(["<root@example.com>", "<orig@example.com>"])
        );
        assert_eq!(value["threading_unavailable"], false);
        assert_eq!(value["warnings"], serde_json::json!(["derived warning"]));
        assert!(value.get("warning").is_none());

        let human = format_send_output(&reply_output);
        assert!(human.contains("warning: derived warning"), "{human}");
        assert_eq!(
            human.matches("warning: derived warning").count(),
            1,
            "{human}"
        );
        assert!(!human.contains("threading unavailable"), "{human}");
    }

    #[test]
    fn reply_human_output_prints_threading_unavailable_and_warnings_without_duplicates() {
        let mut reply = sample_reply_fields();
        reply.threading_unavailable = true;
        reply.warnings = vec!["same warning".to_string(), "other warning".to_string()];
        let mut human = String::new();
        append_reply_human(&mut human, &reply, Some("same warning"));
        assert!(human.contains("threading unavailable: true\n"), "{human}");
        assert_eq!(human.matches("warning: same warning").count(), 0, "{human}");
        assert_eq!(
            human.matches("warning: other warning").count(),
            1,
            "{human}"
        );

        // 草稿输出已有单数 warning 行，复数 warnings 中同一 warning 不重复打印。
        let outcome = draft_service::DraftEditOutcome {
            message_id: Some(7),
            server_id: "2:add-7".to_string(),
            old_server_id: "2:old".to_string(),
            old_draft_deleted: false,
            folder: "草稿箱".to_string(),
            folder_server_id: "2".to_string(),
            subject: "Re: Hello".to_string(),
            body_is_html: false,
            attachments: Vec::new(),
            sync_key: Some("sk".to_string()),
            warning: Some("old draft delete failed".to_string()),
            in_reply_to: Some("<orig@example.com>".to_string()),
            references: vec!["<orig@example.com>".to_string()],
        };
        let output = DraftEditOutput::from_outcome(&outcome);
        let value: serde_json::Value =
            serde_json::from_str(&to_json(&output).expect("json")).expect("parse");
        assert_reply_fields(&value, None);
        assert!(value["reply_to_id"].is_null());
        assert!(value["original_server_id"].is_null());
        assert!(value["original_message_id"].is_null());
        assert_eq!(value["in_reply_to"], "<orig@example.com>");
        assert_eq!(
            value["references"],
            serde_json::json!(["<orig@example.com>"])
        );
        assert_eq!(value["threading_unavailable"], false);
        assert_eq!(
            value["warnings"],
            serde_json::json!(["old draft delete failed"])
        );
        assert_eq!(value["warning"], "old draft delete failed");
        let human = format_draft_edit_output(&output);
        assert_eq!(
            human.matches("warning: old draft delete failed").count(),
            1,
            "{human}"
        );
        assert!(!human.contains("threading unavailable"), "{human}");
        let no_warning = draft_service::DraftEditOutcome {
            warning: None,
            ..outcome.clone()
        };
        let value: serde_json::Value = serde_json::from_str(
            &to_json(&DraftEditOutput::from_outcome(&no_warning)).expect("json"),
        )
        .expect("parse");
        assert_eq!(value["warnings"], serde_json::json!([]));
        assert!(value.get("warning").is_none());
    }

    #[test]
    fn draft_send_and_new_outputs_keep_reply_fields_nullable_and_warning_mapping() {
        let send_outcome = draft_service::DraftSendOutcome {
            message_id: 8,
            server_id: "2:draft".to_string(),
            folder: "草稿箱".to_string(),
            folder_server_id: "2".to_string(),
            to: vec!["bob@example.com".to_string()],
            cc: Vec::new(),
            bcc_count: 1,
            subject: "Re: Hello".to_string(),
            body_is_html: false,
            attachments: Vec::new(),
            mode: None,
            sent: true,
            draft_deleted: false,
            local_removed: false,
            sync_key: Some("sk".to_string()),
            warning: Some("draft delete failed".to_string()),
            in_reply_to: Some("<orig@example.com>".to_string()),
            references: vec!["<orig@example.com>".to_string()],
        };
        let output = DraftSendOutput::from_outcome(&send_outcome);
        let value: serde_json::Value =
            serde_json::from_str(&to_json(&output).expect("json")).expect("parse");
        assert_reply_fields(&value, None);
        assert!(value["reply_to_id"].is_null());
        assert!(value["original_server_id"].is_null());
        assert!(value["original_message_id"].is_null());
        assert_eq!(value["threading_unavailable"], false);
        assert_eq!(
            value["warnings"],
            serde_json::json!(["draft delete failed"])
        );
        assert_eq!(value["warning"], "draft delete failed");
        assert_eq!(value["bcc_count"], 1);
        assert!(!value.to_string().contains("bcc@example.com"));
        let human = format_draft_send_output(&output);
        assert_eq!(
            human.matches("warning: draft delete failed").count(),
            1,
            "{human}"
        );

        let ordinary_send = draft_service::DraftSendOutcome {
            in_reply_to: None,
            references: Vec::new(),
            warning: None,
            ..send_outcome
        };
        let value: serde_json::Value = serde_json::from_str(
            &to_json(&DraftSendOutput::from_outcome(&ordinary_send)).expect("json"),
        )
        .expect("parse");
        assert_no_reply_fields(&value);

        let new_outcome = draft_service::DraftNewOutcome {
            message_id: Some(9),
            server_id: "2:new".to_string(),
            folder: "草稿箱".to_string(),
            folder_server_id: "2".to_string(),
            subject: "Plain".to_string(),
            body_is_html: false,
            attachments: Vec::new(),
            sync_key: None,
            warning: Some("readback failed".to_string()),
        };
        let output = DraftNewOutput::from_outcome(&new_outcome);
        let value: serde_json::Value =
            serde_json::from_str(&to_json(&output).expect("json")).expect("parse");
        assert_no_reply_fields(&value);
        assert_eq!(value["warning"], "readback failed");
        let human = format_draft_new_output(&output);
        assert_eq!(
            human.matches("warning: readback failed").count(),
            1,
            "{human}"
        );

        // draft new --reply-to 的 7 字段由上下文填充，而非草稿 outcome。
        let mut reply_new = output;
        reply_new.reply = Some(ReplyOutputFields {
            reply_to_id: Some(4),
            original_server_id: Some("1:tieB".to_string()),
            original_message_id: Some("<orig@example.com>".to_string()),
            in_reply_to: Some("<orig@example.com>".to_string()),
            references: vec!["<orig@example.com>".to_string()],
            threading_unavailable: false,
            warnings: vec!["from context".to_string()],
        });
        let value: serde_json::Value =
            serde_json::from_str(&to_json(&reply_new).expect("json")).expect("parse");
        assert_reply_fields(&value, Some(4));
        assert_eq!(value["warnings"], serde_json::json!(["from context"]));
        assert_eq!(value["warning"], "readback failed");
        let human = format_draft_new_output(&reply_new);
        assert!(human.contains("warning: readback failed"), "{human}");
        assert!(human.contains("warning: from context"), "{human}");
    }

    // ---------------- reply_send_request 服务编排（mock transport） ----------------

    struct MockReplyTransport {
        post_replies: RefCell<VecDeque<std::result::Result<Vec<u8>, Error>>>,
        limited_replies: RefCell<VecDeque<std::result::Result<Vec<u8>, Error>>>,
        post_calls: RefCell<Vec<String>>,
        limited_calls: RefCell<Vec<(String, usize)>>,
        sent: RefCell<Vec<(Vec<u8>, bool)>>,
        send_error: RefCell<Option<String>>,
    }

    impl MockReplyTransport {
        fn new() -> Self {
            Self {
                post_replies: RefCell::new(VecDeque::new()),
                limited_replies: RefCell::new(VecDeque::new()),
                post_calls: RefCell::new(Vec::new()),
                limited_calls: RefCell::new(Vec::new()),
                sent: RefCell::new(Vec::new()),
                send_error: RefCell::new(None),
            }
        }

        fn with_post_reply(mut self, reply: std::result::Result<Vec<u8>, Error>) -> Self {
            self.post_replies.get_mut().push_back(reply);
            self
        }

        fn with_limited_reply(mut self, reply: std::result::Result<Vec<u8>, Error>) -> Self {
            self.limited_replies.get_mut().push_back(reply);
            self
        }

        fn with_send_error(mut self, message: &str) -> Self {
            *self.send_error.get_mut() = Some(message.to_string());
            self
        }

        fn sent(&self) -> Vec<(Vec<u8>, bool)> {
            self.sent.borrow().clone()
        }
    }

    impl CommandTransport for MockReplyTransport {
        fn post(&self, cmd: &str, _body: &[u8], _idempotent: bool) -> Result<Vec<u8>> {
            self.post_calls.borrow_mut().push(cmd.to_string());
            self.post_replies
                .borrow_mut()
                .pop_front()
                .unwrap_or_else(|| {
                    Err(Error::Protocol(format!(
                        "unexpected post {cmd} in reply send test"
                    )))
                })
        }

        fn post_limited(
            &self,
            cmd: &str,
            _body: &[u8],
            _idempotent: bool,
            max_response_bytes: usize,
        ) -> Result<Vec<u8>> {
            self.limited_calls
                .borrow_mut()
                .push((cmd.to_string(), max_response_bytes));
            self.limited_replies
                .borrow_mut()
                .pop_front()
                .unwrap_or_else(|| {
                    Err(Error::Protocol(format!(
                        "unexpected post_limited {cmd} in reply send test"
                    )))
                })
        }
    }

    impl RawMailTransport for MockReplyTransport {
        fn send_mail(&self, raw_mime: &[u8], save_in_sent_items: bool) -> Result<()> {
            self.sent
                .borrow_mut()
                .push((raw_mime.to_vec(), save_in_sent_items));
            if let Some(message) = self.send_error.borrow().as_deref() {
                Err(Error::Protocol(message.to_string()))
            } else {
                Ok(())
            }
        }
    }

    struct ReplySendFixture {
        dir: PathBuf,
        store: Store,
        account: AccountConfig,
        account_id: i64,
        message: StoredMessage,
    }

    impl Drop for ReplySendFixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn reply_send_fixture(name: &str, cached_threading: bool) -> ReplySendFixture {
        let config_path = temp_config_path(name);
        let dir = config_path.parent().unwrap().to_path_buf();
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(&dir.join("eas.db")).unwrap();
        let account = AccountConfig {
            email: "alice@example.com".to_string(),
            server: "mail.example.com".to_string(),
            device_id: "eascli-12345678".to_string(),
            device_type: "eascli".to_string(),
        };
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
                &[Folder {
                    server_id: "1".to_string(),
                    parent_id: "0".to_string(),
                    display_name: "收件箱".to_string(),
                    folder_type: 2,
                }],
            )
            .unwrap();
        let id = store
            .upsert_message(
                folders[0].id,
                &NewMessage {
                    server_id: "1:orig".to_string(),
                    subject: Some("Original subject".to_string()),
                    from_addr: Some("Sender <sender@example.com>".to_string()),
                    to_addrs: vec!["bob@example.com".to_string()],
                    cc_addrs: vec!["carol@example.com".to_string()],
                    received_at: Some("2026-12-20T10:00:00Z".to_string()),
                    read: false,
                    importance: 1,
                    message_class: Some("IPM.Note".to_string()),
                    body_text: Some("original body line".to_string()),
                    body_state: "full".to_string(),
                    has_attachments: false,
                    smime: None,
                    attachments: Vec::new(),
                    present: crate::eas::models::PresentFields::all(),
                },
            )
            .unwrap();
        let message = store.get_message(id).unwrap().unwrap();
        if cached_threading {
            let identity = MessageIdentity::new(account_id, &message);
            assert!(store
                .update_message_threading_headers(
                    &identity,
                    "<orig@example.com>",
                    Some("<parent@example.com>"),
                    Some("<root@example.com>"),
                    None,
                )
                .unwrap());
        }
        let message = store.get_message(id).unwrap().unwrap();
        ReplySendFixture {
            dir,
            store,
            account,
            account_id,
            message,
        }
    }

    fn reply_send_request_for<'a>(
        fixture: &'a ReplySendFixture,
        smime_config: &'a crate::config::SmimeConfig,
    ) -> ReplySendRequest<'a> {
        ReplySendRequest {
            store: &fixture.store,
            account: &fixture.account,
            local_id: fixture.account_id,
            message: &fixture.message,
            dry_run: false,
            no_save_sent: false,
            mode: SignMode::Plain,
            smime_config,
            pfx_pass_stdin: false,
            html: false,
            attach: &[],
            all: true,
            no_quote: false,
            user_body: Some("my reply".to_string()),
            subject_override: None,
            to_override: None,
            cc_override: None,
            bcc: Vec::new(),
        }
    }

    fn reply_send_set_original_addresses(
        fixture: &mut ReplySendFixture,
        from: Option<&str>,
        to: &[&str],
        cc: &[&str],
    ) {
        let present = crate::eas::models::PresentFields {
            subject: false,
            from: true,
            to: true,
            cc: true,
            date_received: false,
            read: false,
            importance: false,
            message_class: false,
            body: false,
            attachments: false,
        };
        fixture
            .store
            .upsert_message(
                fixture.message.folder_id,
                &NewMessage {
                    server_id: fixture.message.server_id.clone(),
                    subject: None,
                    from_addr: from.map(str::to_string),
                    to_addrs: to.iter().map(|value| value.to_string()).collect(),
                    cc_addrs: cc.iter().map(|value| value.to_string()).collect(),
                    received_at: None,
                    read: false,
                    importance: 1,
                    message_class: None,
                    body_text: None,
                    body_state: "missing".to_string(),
                    has_attachments: false,
                    smime: None,
                    attachments: Vec::new(),
                    present,
                },
            )
            .unwrap();
        fixture.message = fixture
            .store
            .get_message(fixture.message.id)
            .unwrap()
            .unwrap();
    }

    fn raw_header(raw: &[u8], name: &str) -> Option<String> {
        crate::mime::parse_headers(raw)
            .into_iter()
            .find(|(header, _)| header.eq_ignore_ascii_case(name))
            .map(|(_, value)| value)
    }

    fn raw_body_text(raw: &[u8]) -> String {
        let text = String::from_utf8_lossy(raw);
        let (sep, len) = if let Some(index) = text.find("\r\n\r\n") {
            (index, 4)
        } else if let Some(index) = text.find("\n\n") {
            (index, 2)
        } else {
            panic!("MIME missing header/body separator: {text}");
        };
        text[sep + len..].to_string()
    }

    fn decode_outer_payload(raw: &[u8]) -> Vec<u8> {
        use base64::Engine as _;
        let body = raw_body_text(raw);
        let compact: Vec<u8> = body
            .bytes()
            .filter(|byte| !byte.is_ascii_whitespace())
            .collect();
        base64::engine::general_purpose::STANDARD
            .decode(compact)
            .expect("decode S/MIME base64 payload")
    }

    fn openssl_available_for_main_tests() -> bool {
        let Ok(version) = std::process::Command::new("openssl")
            .arg("version")
            .output()
        else {
            return false;
        };
        if !version.status.success() {
            return false;
        }
        let text = String::from_utf8_lossy(&version.stdout);
        if text.contains("LibreSSL") || !text.contains("OpenSSL") {
            return false;
        }
        let Some(token) = text.split_whitespace().nth(1) else {
            return false;
        };
        let mut parts = token.split('.');
        let major: u32 = parts.next().and_then(|part| part.parse().ok()).unwrap_or(0);
        let minor: u32 = parts.next().and_then(|part| part.parse().ok()).unwrap_or(0);
        if major < 3 || (major == 3 && minor < 5) {
            return false;
        }
        let Ok(help) = std::process::Command::new("openssl")
            .args(["req", "-help"])
            .output()
        else {
            return false;
        };
        let mut help_text = String::from_utf8_lossy(&help.stdout).into_owned();
        help_text.push_str(&String::from_utf8_lossy(&help.stderr));
        help_text.contains("-not_before") && help_text.contains("-not_after")
    }

    fn run_openssl_main(dir: &Path, args: &[&str], env: &[(&str, &str)]) {
        let mut command = std::process::Command::new("openssl");
        command.args(args).current_dir(dir);
        for (key, value) in env {
            command.env(key, value);
        }
        let output = command.output().expect("spawn openssl");
        assert!(
            output.status.success(),
            "openssl {:?} failed: stdout={} stderr={}",
            args,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    struct MainTestIdentity {
        cert_der: Vec<u8>,
        pfx: Option<PathBuf>,
    }

    fn gen_main_identity(
        dir: &Path,
        name: &str,
        email: &str,
        pfx_password: Option<&str>,
    ) -> MainTestIdentity {
        let key_pem = dir.join(format!("{name}.key"));
        let cert_pem = dir.join(format!("{name}.pem"));
        let der_path = dir.join(format!("{name}.der"));
        run_openssl_main(
            dir,
            &[
                "req",
                "-x509",
                "-newkey",
                "rsa:2048",
                "-nodes",
                "-keyout",
                &key_pem.to_string_lossy(),
                "-out",
                &cert_pem.to_string_lossy(),
                "-subj",
                &format!("/CN={name}/emailAddress={email}"),
                "-addext",
                &format!("subjectAltName=email:{email}"),
                "-addext",
                "extendedKeyUsage=emailProtection",
                "-addext",
                "keyUsage=digitalSignature,keyEncipherment",
                "-not_before",
                "20250101000000Z",
                "-not_after",
                "20300101000000Z",
            ],
            &[],
        );
        run_openssl_main(
            dir,
            &[
                "x509",
                "-in",
                &cert_pem.to_string_lossy(),
                "-outform",
                "DER",
                "-out",
                &der_path.to_string_lossy(),
            ],
            &[],
        );
        let cert_der = std::fs::read(&der_path).unwrap();
        let pfx = pfx_password.map(|secret| {
            let pfx_path = dir.join(format!("{name}.p12"));
            run_openssl_main(
                dir,
                &[
                    "pkcs12",
                    "-export",
                    "-out",
                    &pfx_path.to_string_lossy(),
                    "-inkey",
                    &key_pem.to_string_lossy(),
                    "-in",
                    &cert_pem.to_string_lossy(),
                    "-passout",
                    "env:MAIN_TEST_PFX_PW",
                ],
                &[("MAIN_TEST_PFX_PW", secret)],
            );
            pfx_path
        });
        MainTestIdentity { cert_der, pfx }
    }

    fn resolve_response_for_main(entries: &[(&str, &[u8])]) -> Vec<u8> {
        use base64::Engine as _;
        let page = tokens::PAGE_RESOLVE_RECIPIENTS;
        let mut children = vec![WbxmlNode::text(page, "Status", "1")];
        for (email, der) in entries {
            let b64 = base64::engine::general_purpose::STANDARD.encode(der);
            let recipient = WbxmlNode::with_children(
                page,
                "Recipient",
                vec![
                    WbxmlNode::text(page, "Type", "1"),
                    WbxmlNode::text(page, "DisplayName", "Test"),
                    WbxmlNode::text(page, "EmailAddress", *email),
                    WbxmlNode::with_children(
                        page,
                        "Certificates",
                        vec![
                            WbxmlNode::text(page, "Status", "1"),
                            WbxmlNode::text(page, "CertificateCount", "1"),
                            WbxmlNode::text(page, "Certificate", b64),
                        ],
                    ),
                ],
            );
            children.push(WbxmlNode::with_children(
                page,
                "Response",
                vec![
                    WbxmlNode::text(page, "To", *email),
                    WbxmlNode::text(page, "Status", "1"),
                    recipient,
                ],
            ));
        }
        wbxml::encode(&WbxmlNode::with_children(
            page,
            "ResolveRecipients",
            children,
        ))
        .unwrap()
    }

    fn mime_fetch_body_missing_type(mime: &str) -> Vec<u8> {
        let body = WbxmlNode::with_children(
            tokens::PAGE_AIRSYNC_BASE,
            "Body",
            vec![WbxmlNode::text(tokens::PAGE_AIRSYNC_BASE, "Data", mime)],
        );
        let fetch = WbxmlNode::with_children(
            tokens::PAGE_ITEM_OPERATIONS,
            "Fetch",
            vec![
                WbxmlNode::text(tokens::PAGE_ITEM_OPERATIONS, "Status", "1"),
                WbxmlNode::text(tokens::PAGE_AIRSYNC, "CollectionId", "1"),
                WbxmlNode::text(tokens::PAGE_AIRSYNC, "ServerId", "1:orig"),
                WbxmlNode::with_children(tokens::PAGE_ITEM_OPERATIONS, "Properties", vec![body]),
            ],
        );
        let root = WbxmlNode::with_children(
            tokens::PAGE_ITEM_OPERATIONS,
            "ItemOperations",
            vec![
                WbxmlNode::text(tokens::PAGE_ITEM_OPERATIONS, "Status", "1"),
                WbxmlNode::with_children(tokens::PAGE_ITEM_OPERATIONS, "Response", vec![fetch]),
            ],
        );
        wbxml::encode(&root).unwrap()
    }

    #[test]
    fn reply_send_request_plain_reply_sends_derived_recipients_subject_body_and_threading() {
        let fixture = reply_send_fixture("reply_send_plain", true);
        let smime_config = crate::config::SmimeConfig::default();
        let req = reply_send_request_for(&fixture, &smime_config);
        let transport = MockReplyTransport::new();
        let output = reply_send_request_with_transport(&req, &transport, &transport, false)
            .expect("reply send");
        assert!(output.contains("sent: 1 message"), "{output}");
        assert!(!output.contains("warning:"), "{output}");
        assert!(transport.post_calls.borrow().is_empty());
        assert!(transport.limited_calls.borrow().is_empty());
        let sent = transport.sent();
        assert_eq!(sent.len(), 1);
        assert!(sent[0].1, "SaveInSentItems default true");

        let raw = &sent[0].0;
        assert_eq!(
            raw_header(raw, "In-Reply-To").as_deref(),
            Some("<orig@example.com>")
        );
        assert_eq!(
            raw_header(raw, "References").as_deref(),
            Some("<root@example.com> <orig@example.com>")
        );
        assert_eq!(
            raw_header(raw, "Subject").as_deref(),
            Some("Re: Original subject")
        );
        let to = raw_header(raw, "To").expect("To header");
        assert!(to.contains("sender@example.com"), "{to}");
        assert!(to.contains("bob@example.com"), "{to}");
        assert!(!to.contains("carol@example.com"), "{to}");
        let cc = raw_header(raw, "Cc").expect("Cc header");
        assert!(cc.contains("carol@example.com"), "{cc}");
        let body = raw_body_text(raw);
        assert!(body.contains("my reply"), "{body}");
        assert!(body.contains("original body line"), "{body}");
        assert!(body.contains("wrote:"), "{body}");
    }

    #[test]
    fn reply_send_request_send_reply_to_applies_explicit_overrides_and_threading() {
        let fixture = reply_send_fixture("send_reply_to_plain", true);
        let smime_config = crate::config::SmimeConfig::default();
        let mut req = reply_send_request_for(&fixture, &smime_config);
        req.all = false;
        req.no_quote = true;
        req.user_body = Some("direct reply body".to_string());
        req.subject_override = Some("Custom reply subject".to_string());
        req.to_override = Some(vec!["override@example.com".to_string()]);
        req.cc_override = Some(vec!["copy@example.com".to_string()]);
        req.bcc = vec!["secret-bcc@example.com".to_string()];
        let transport = MockReplyTransport::new();
        let output = reply_send_request_with_transport(&req, &transport, &transport, true)
            .expect("send --reply-to");
        let value: serde_json::Value = serde_json::from_str(output.trim()).unwrap();
        assert_eq!(value["sent"], true);
        assert_eq!(value["to"], serde_json::json!(["override@example.com"]));
        assert_eq!(value["cc"], serde_json::json!(["copy@example.com"]));
        assert_eq!(value["bcc_count"], 1);
        assert_eq!(value["reply_to_id"], fixture.message.id);
        assert_eq!(value["original_server_id"], "1:orig");
        assert_eq!(value["original_message_id"], "<orig@example.com>");
        assert_eq!(value["in_reply_to"], "<orig@example.com>");
        assert_eq!(
            value["references"],
            serde_json::json!(["<root@example.com>", "<orig@example.com>"])
        );
        assert_eq!(value["warnings"], serde_json::json!([]));
        assert!(!output.contains("secret-bcc@example.com"));
        assert!(transport.post_calls.borrow().is_empty());

        let sent = transport.sent();
        assert_eq!(sent.len(), 1);
        let raw = &sent[0].0;
        assert_eq!(
            raw_header(raw, "In-Reply-To").as_deref(),
            Some("<orig@example.com>")
        );
        assert_eq!(
            raw_header(raw, "References").as_deref(),
            Some("<root@example.com> <orig@example.com>")
        );
        assert_eq!(
            raw_header(raw, "Subject").as_deref(),
            Some("Custom reply subject")
        );
        assert!(raw_header(raw, "To")
            .unwrap()
            .contains("override@example.com"));
        assert!(raw_header(raw, "Cc").unwrap().contains("copy@example.com"));
        assert!(raw_header(raw, "Bcc")
            .unwrap()
            .contains("secret-bcc@example.com"));
        let body = raw_body_text(raw);
        assert!(body.contains("direct reply body"), "{body}");
        assert!(!body.contains("original body line"), "{body}");
    }

    #[test]
    fn reply_send_request_allows_bcc_only_recipients_for_reply_and_send_reply_to() {
        let smime_config = crate::config::SmimeConfig::default();

        // reply：自动推导为空（原邮件 From 自身、To/Cc 空）+ 仅 --bcc → 可发送。
        let mut fixture = reply_send_fixture("reply_bcc_only", true);
        reply_send_set_original_addresses(
            &mut fixture,
            Some("Alice <alice@example.com>"),
            &[],
            &[],
        );
        let mut req = reply_send_request_for(&fixture, &smime_config);
        req.all = false;
        req.no_quote = true;
        req.user_body = Some("bcc only reply".to_string());
        req.bcc = vec!["secret-bcc@example.com".to_string()];
        let transport = MockReplyTransport::new();
        let output = reply_send_request_with_transport(&req, &transport, &transport, true)
            .expect("reply with bcc only");
        let value: serde_json::Value = serde_json::from_str(output.trim()).unwrap();
        assert_eq!(value["sent"], true);
        assert_eq!(value["to"], serde_json::json!([]));
        assert_eq!(value["cc"], serde_json::json!([]));
        assert_eq!(value["bcc_count"], 1);
        assert!(!output.contains("secret-bcc@example.com"));
        let sent = transport.sent();
        assert_eq!(sent.len(), 1);
        assert!(raw_header(&sent[0].0, "Bcc")
            .unwrap()
            .contains("secret-bcc@example.com"));

        // send --reply-to：自动推导为空 + 仅 --bcc → dry-run 计划成功。
        let mut req = reply_send_request_for(&fixture, &smime_config);
        req.all = false;
        req.no_quote = true;
        req.dry_run = true;
        req.user_body = Some("bcc only dry run".to_string());
        req.bcc = vec!["secret-bcc@example.com".to_string()];
        let transport = MockReplyTransport::new();
        let output = reply_send_request_with_transport(&req, &transport, &transport, true)
            .expect("send --reply-to dry-run with bcc only");
        let value: serde_json::Value = serde_json::from_str(output.trim()).unwrap();
        assert_eq!(value["sent"], false);
        assert_eq!(value["dry_run"], true);
        assert_eq!(value["to"], serde_json::json!([]));
        assert_eq!(value["cc"], serde_json::json!([]));
        assert_eq!(value["bcc_count"], 1);
        assert!(transport.sent().is_empty());

        // 显式 --to "" --cc "" 清空非空自动结果：有 bcc 允许；无 bcc 仍 InvalidInput（exit 1）。
        let explicit_fixture = reply_send_fixture("send_reply_to_explicit_empty", true);
        let mut explicit = reply_send_request_for(&explicit_fixture, &smime_config);
        explicit.all = false;
        explicit.no_quote = true;
        explicit.dry_run = true;
        explicit.user_body = Some("explicit empty to/cc".to_string());
        explicit.to_override = Some(Vec::new());
        explicit.cc_override = Some(Vec::new());
        explicit.bcc = vec!["secret-bcc@example.com".to_string()];
        let transport = MockReplyTransport::new();
        let output = reply_send_request_with_transport(&explicit, &transport, &transport, true)
            .expect("explicit empty to/cc with bcc");
        let value: serde_json::Value = serde_json::from_str(output.trim()).unwrap();
        assert_eq!(value["bcc_count"], 1);
        assert_eq!(value["to"], serde_json::json!([]));
        assert_eq!(value["cc"], serde_json::json!([]));

        explicit.bcc.clear();
        let err = reply_send_request_with_transport(&explicit, &transport, &transport, true)
            .expect_err("explicit empty to/cc without bcc");
        assert!(matches!(err, Error::InvalidInput(_)), "{err:?}");
        assert_eq!(err.exit_code(), 1);
        let text = err.to_string();
        assert!(
            text.contains("message has no recipients (To/Cc/Bcc); pass --to/--cc/--bcc"),
            "{text}"
        );
    }

    #[test]
    fn reply_send_request_sendmail_failure_is_propagated_and_never_retried() {
        let fixture = reply_send_fixture("reply_send_fail", true);
        let smime_config = crate::config::SmimeConfig::default();
        let req = reply_send_request_for(&fixture, &smime_config);
        let transport = MockReplyTransport::new().with_send_error("SendMail HTTP 500 failed");
        let err = reply_send_request_with_transport(&req, &transport, &transport, false)
            .expect_err("SendMail failure");
        assert!(matches!(err, Error::Protocol(_)), "{err:?}");
        assert!(err.to_string().contains("SendMail HTTP 500"), "{err}");
        assert_eq!(transport.sent().len(), 1, "SendMail must not retry");
        assert!(transport.post_calls.borrow().is_empty());
    }

    #[test]
    fn reply_send_request_fetch_failure_or_invalid_mime_never_calls_sendmail() {
        let smime_config = crate::config::SmimeConfig::default();
        for (name, reply, expected) in [
            (
                "reply_send_fetch_err",
                Err(Error::Protocol("MIME fetch failed".to_string())),
                "MIME fetch failed",
            ),
            (
                "reply_send_fetch_invalid",
                Ok(mime_fetch_body_missing_type(
                    "Message-ID: <orig@example.com>\r\n\r\nbody",
                )),
                "missing Type",
            ),
        ] {
            let fixture = reply_send_fixture(name, false);
            let req = reply_send_request_for(&fixture, &smime_config);
            let transport = MockReplyTransport::new().with_limited_reply(reply);
            let err = reply_send_request_with_transport(&req, &transport, &transport, false)
                .expect_err("MIME fetch/validation must fail before SendMail");
            assert!(matches!(err, Error::Protocol(_)), "{err:?}");
            assert!(err.to_string().contains(expected), "{err}");
            assert!(transport.sent().is_empty(), "zero SendMail calls expected");
            assert_eq!(transport.limited_calls.borrow().len(), 1);
            assert_eq!(transport.limited_calls.borrow()[0].0, "ItemOperations");
            assert_eq!(
                transport.limited_calls.borrow()[0].1,
                crate::eas::transport::MAX_MIME_FETCH_RESPONSE_BYTES
            );
        }
    }

    #[test]
    fn reply_send_request_smime_sign_and_encrypt_keep_threading_headers_outer_and_inner() {
        if !openssl_available_for_main_tests() {
            eprintln!("skipping: OpenSSL 3.5+ with -not_before/-not_after is unavailable");
            return;
        }
        let fixture = reply_send_fixture("reply_send_smime", true);
        let dir = fixture.dir.clone();

        // 仅签名：外层与 CMS 内层都保留线程头。
        let sign_secret = "main-sign-pfx-secret";
        let alice = gen_main_identity(&dir, "alice", "alice@example.com", Some(sign_secret));
        let sign_pfx = alice.pfx.clone().unwrap();
        let env_name = "EAS_TEST_MAIN_SIGN_PFX_PW";
        std::env::set_var(env_name, sign_secret);
        let sign_smime = crate::config::SmimeConfig {
            pfx_path: Some(sign_pfx),
            pfx_password_env: Some(env_name.to_string()),
            ..crate::config::SmimeConfig::default()
        };
        let mut req = reply_send_request_for(&fixture, &sign_smime);
        req.mode = SignMode::Sign;
        req.all = false;
        req.to_override = Some(vec!["bob@example.com".to_string()]);
        req.cc_override = Some(Vec::new());
        let transport = MockReplyTransport::new();
        let result = reply_send_request_with_transport(&req, &transport, &transport, false);
        std::env::remove_var(env_name);
        result.expect("S/MIME sign send");
        assert!(transport.post_calls.borrow().is_empty());
        let sent = transport.sent();
        assert_eq!(sent.len(), 1);
        let outer = &sent[0].0;
        assert_eq!(
            raw_header(outer, "Content-Type").as_deref(),
            Some("application/pkcs7-mime; smime-type=signed-data; name=\"smime.p7s\"")
        );
        assert_eq!(
            raw_header(outer, "In-Reply-To").as_deref(),
            Some("<orig@example.com>")
        );
        assert_eq!(
            raw_header(outer, "References").as_deref(),
            Some("<root@example.com> <orig@example.com>")
        );
        let signed_der = decode_outer_payload(outer);
        let signed_path = dir.join("reply-signed.p7s");
        std::fs::write(&signed_path, &signed_der).unwrap();
        run_openssl_main(
            &dir,
            &[
                "cms",
                "-verify",
                "-binary",
                "-inform",
                "DER",
                "-noverify",
                "-in",
                &signed_path.to_string_lossy(),
                "-out",
                "reply-verified.eml",
            ],
            &[],
        );
        let inner =
            String::from_utf8_lossy(&std::fs::read(dir.join("reply-verified.eml")).unwrap())
                .into_owned();
        assert!(inner.contains("In-Reply-To: <orig@example.com>"), "{inner}");
        assert!(
            inner.contains("References: <root@example.com> <orig@example.com>"),
            "{inner}"
        );
        assert!(inner.contains("To: <bob@example.com>"), "{inner}");
        assert!(inner.contains("Subject: Re: Original subject"), "{inner}");
        assert!(inner.contains("my reply"), "{inner}");

        // 仅加密：外层与解密后的内层都保留线程头。
        let encrypt_secret = "main-encrypt-pfx-secret";
        let alice_cert = gen_main_identity(&dir, "enc-alice", "alice@example.com", None);
        let bob = gen_main_identity(&dir, "enc-bob", "bob@example.com", Some(encrypt_secret));
        let bob_pfx = bob.pfx.clone().unwrap();
        let response = resolve_response_for_main(&[
            ("alice@example.com", &alice_cert.cert_der),
            ("bob@example.com", &bob.cert_der),
        ]);
        let encrypt_smime = crate::config::SmimeConfig::default();
        let mut req = reply_send_request_for(&fixture, &encrypt_smime);
        req.mode = SignMode::Encrypt;
        req.all = false;
        req.no_quote = true;
        req.user_body = Some("encrypted reply body".to_string());
        req.to_override = Some(vec!["bob@example.com".to_string()]);
        req.cc_override = Some(Vec::new());
        let transport = MockReplyTransport::new().with_post_reply(Ok(response));
        reply_send_request_with_transport(&req, &transport, &transport, false)
            .expect("S/MIME encrypt send");
        assert_eq!(transport.post_calls.borrow().len(), 1);
        assert_eq!(transport.post_calls.borrow()[0], "ResolveRecipients");
        let sent = transport.sent();
        assert_eq!(sent.len(), 1);
        let outer = &sent[0].0;
        assert_eq!(
            raw_header(outer, "Content-Type").as_deref(),
            Some("application/pkcs7-mime; smime-type=enveloped-data; name=\"smime.p7m\"")
        );
        assert_eq!(
            raw_header(outer, "In-Reply-To").as_deref(),
            Some("<orig@example.com>")
        );
        assert_eq!(
            raw_header(outer, "References").as_deref(),
            Some("<root@example.com> <orig@example.com>")
        );
        let encrypted_der = decode_outer_payload(outer);
        let bob_config = crate::config::SmimeConfig {
            pfx_path: Some(bob_pfx),
            ..crate::config::SmimeConfig::default()
        };
        let decrypted = crate::smime::decrypt_p7m_bytes_with_password(
            &encrypted_der,
            &bob_config,
            Some(encrypt_secret),
            &crate::smime::SystemRunner,
        )
        .expect("decrypt reply S/MIME");
        let inner = String::from_utf8_lossy(&decrypted.bytes).into_owned();
        assert!(inner.contains("In-Reply-To: <orig@example.com>"), "{inner}");
        assert!(
            inner.contains("References: <root@example.com> <orig@example.com>"),
            "{inner}"
        );
        assert!(inner.contains("To: <bob@example.com>"), "{inner}");
        assert!(inner.contains("Subject: Re: Original subject"), "{inner}");
        assert!(inner.contains("encrypted reply body"), "{inner}");
    }
}
