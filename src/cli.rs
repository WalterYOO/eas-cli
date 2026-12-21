//! CLI 定义（clap derive）。
//!
//! 子命令：`login` / `whoami` / `folders`（P2）、`sync` / `list` / `read`（P3）、
//! `attachments` / `download`（P4）、`send`（P5）、`mark` / `move` / `delete`（P6）、
//! `search`（P7）；全局 `--config PATH`、`--json`、`--quiet`。

use std::path::PathBuf;

use clap::{Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(
    name = "eas-cli",
    version,
    about = "macOS CLI email client for EAS 12.0"
)]
pub struct Cli {
    /// 配置文件路径（默认 ~/.config/eas-cli/config.toml）
    #[arg(long, global = true, value_name = "PATH")]
    pub config: Option<PathBuf>,

    /// 以 JSON 输出
    #[arg(long, global = true)]
    pub json: bool,

    /// 静默模式：`sync` 抑制 stderr 进度与 stdout 汇总（与 --json 同用时仍输出 JSON；错误仍写 stderr）
    #[arg(short = 'q', long = "quiet", global = true)]
    pub quiet: bool,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand, PartialEq, Eq)]
pub enum Command {
    /// 配置账号并把密码存入 Keychain
    Login {
        /// 邮箱地址
        #[arg(long, value_name = "EMAIL")]
        email: String,

        /// EAS 服务器主机名（如 newmail.example.com）
        #[arg(long, value_name = "SERVER")]
        server: String,

        /// 从标准输入读取密码（第一行），用于自动化；省略时交互式不回显输入
        #[arg(long)]
        password_stdin: bool,
    },

    /// 显示当前账号 / 服务器 / device_id（不联网）
    Whoami,

    /// 列出文件夹（server_id / 名称 / 类型 / 未读数）
    Folders,

    /// 同步邮件到本地 SQLite（默认收件箱）
    Sync {
        /// 指定文件夹（server_id 或显示名）；默认收件箱
        #[arg(
            short = 'f',
            long = "folder",
            value_name = "NAME",
            conflicts_with = "all"
        )]
        folder: Option<String>,

        /// 同步所有邮件类型文件夹（收件箱/草稿/已删除/已发送/垃圾邮件）
        #[arg(long = "all")]
        all: bool,
    },

    /// 列出本地缓存的邮件（默认按时间倒序）
    List {
        /// 指定文件夹（server_id 或显示名）；默认收件箱
        #[arg(short = 'f', long = "folder", value_name = "NAME")]
        folder: Option<String>,

        /// 仅显示未读邮件
        #[arg(long = "unread")]
        unread: bool,

        /// 最多显示条数
        #[arg(short = 'n', long = "limit", value_name = "N", default_value_t = 20)]
        limit: u32,

        /// 本地搜索（subject / from / body）
        #[arg(long = "search", value_name = "TEXT")]
        search: Option<String>,
    },

    /// 本地搜索邮件（subject / from / body，大小写不敏感；默认跨全部本地文件夹）
    Search {
        /// 搜索关键词（非空；subject / from / body 子串匹配）
        #[arg(value_name = "QUERY", value_parser = parse_non_empty_query)]
        query: String,

        /// 限定单个文件夹（server_id 或显示名）；省略时搜索全部本地文件夹
        #[arg(short = 'f', long = "folder", value_name = "NAME")]
        folder: Option<String>,

        /// 仅显示未读邮件
        #[arg(long = "unread")]
        unread: bool,

        /// 最多显示条数
        #[arg(short = 'n', long = "limit", value_name = "N", default_value_t = 20)]
        limit: u32,
    },

    /// 读取邮件（本地 id 或 ServerId 唯一前缀）；正文不全时自动 Fetch 全文
    Read {
        /// 本地 message id 或 ServerId（唯一前缀）
        id: String,

        /// 强制重新通过 ItemOperations Fetch 取全文
        #[arg(long = "fetch")]
        fetch: bool,
    },

    /// 列出邮件附件（本地 message id 或 ServerId 唯一前缀）
    Attachments {
        /// 本地 message id 或 ServerId（唯一前缀）
        id: String,
    },

    /// 下载邮件附件（ItemOperations Fetch，写入 attachments 目录或 -o PATH）
    Download {
        /// 本地 message id 或 ServerId（唯一前缀）
        id: String,

        /// 本地 attachment id 或 file_reference（唯一前缀）
        attach_id: String,

        /// 保存路径（省略时写入默认 attachments 目录；给出时自动创建父目录）
        #[arg(short = 'o', long = "output", value_name = "PATH")]
        output: Option<PathBuf>,
    },

    /// 通过 EAS 12.0 SendMail 发送邮件（raw MIME）
    #[command(group(
        clap::ArgGroup::new("body_source")
            .required(true)
            .args(["body", "body_file"])
    ))]
    Send {
        /// 收件人地址（可重复，或用逗号分隔多个）
        #[arg(long = "to", value_name = "ADDR", value_delimiter = ',')]
        to: Vec<String>,

        /// 抄送地址（可重复，或用逗号分隔多个）
        #[arg(long = "cc", value_name = "ADDR", value_delimiter = ',')]
        cc: Vec<String>,

        /// 密送地址（可重复，或用逗号分隔多个）；写入 MIME 的 Bcc 头供服务器路由，CLI 输出只显示数量不展示地址
        #[arg(long = "bcc", value_name = "ADDR", value_delimiter = ',')]
        bcc: Vec<String>,

        /// 邮件主题
        #[arg(long = "subject", value_name = "TEXT")]
        subject: String,

        /// 正文文本（与 --body-file 二选一）
        #[arg(long = "body", value_name = "TEXT", conflicts_with = "body_file")]
        body: Option<String>,

        /// 从文件读取正文（UTF-8；`-` 表示标准输入；与 --body 二选一）
        #[arg(long = "body-file", value_name = "PATH", conflicts_with = "body")]
        body_file: Option<PathBuf>,

        /// 正文按 text/html 发送（默认 text/plain）
        #[arg(long = "html")]
        html: bool,

        /// 添加附件（可重复）
        #[arg(long = "attach", value_name = "PATH")]
        attach: Vec<PathBuf>,

        /// 只构造并打印 MIME 头/摘要，不联网、不取密码
        #[arg(long = "dry-run")]
        dry_run: bool,

        /// 不要求服务器保存已发送副本（默认 SaveInSentItems=1）
        #[arg(long = "no-save-sent")]
        no_save_sent: bool,

        /// 对邮件做 S/MIME 签名（opaque signed-data）
        #[arg(long = "sign")]
        sign: bool,

        /// 对邮件做 S/MIME 加密（收件人证书从 cache/GAL 获取）
        #[arg(long = "encrypt")]
        encrypt: bool,

        /// 覆盖配置中的 PKCS#12 身份文件路径
        #[arg(long = "pfx", value_name = "PATH")]
        pfx: Option<PathBuf>,

        /// 从标准输入读取一行作为 PKCS#12 密码（不能与 --body-file - 同用）
        #[arg(long = "pfx-password-stdin")]
        pfx_password_stdin: bool,
    },

    /// 查询收件人 S/MIME 证书（缓存优先，缺失时查询 GAL）
    Certs {
        /// 收件人邮箱地址（可重复，或用逗号分隔多个）
        #[arg(value_name = "EMAIL", required = true, value_delimiter = ',')]
        emails: Vec<String>,

        /// 强制重新向 GAL 查询并更新缓存
        #[arg(long = "refresh")]
        refresh: bool,
    },

    /// 标记邮件已读/未读（Sync Commands.Change）
    #[command(group(
        clap::ArgGroup::new("mark_state")
            .required(true)
            .args(["read", "unread"])
    ))]
    Mark {
        /// 本地 message id 或 ServerId（唯一前缀）
        id: String,

        /// 标记为已读（与 --unread 二选一）
        #[arg(long = "read", conflicts_with = "unread")]
        read: bool,

        /// 标记为未读（与 --read 二选一）
        #[arg(long = "unread", conflicts_with = "read")]
        unread: bool,
    },

    /// 移动邮件到指定文件夹（MoveItems）
    Move {
        /// 本地 message id 或 ServerId（唯一前缀）
        id: String,

        /// 目标文件夹（显示名如 垃圾邮件，或 server_id 如 5）
        folder: String,
    },

    /// 删除邮件（默认移入已删除；--permanent 永久删除）
    Delete {
        /// 本地 message id 或 ServerId（唯一前缀）
        id: String,

        /// 永久删除（DeletesAsMoves=0），不进入已删除文件夹
        #[arg(long = "permanent")]
        permanent: bool,
    },

    /// S/MIME：解密 / 验签后显示邮件
    Smime {
        #[command(subcommand)]
        action: SmimeAction,
    },
}

#[derive(Debug, Subcommand, PartialEq, Eq)]
pub enum SmimeAction {
    /// 解密/验签并显示指定邮件（钥匙串身份或 [smime] pfx）
    Show {
        /// 本地 message id 或 ServerId（唯一前缀）
        id: String,
    },
}

/// 空（或纯空白）搜索关键词在 clap 解析阶段拒绝，返回用法错误（退出码 2）。
fn parse_non_empty_query(raw: &str) -> Result<String, String> {
    if raw.trim().is_empty() {
        Err("search query must not be empty".to_string())
    } else {
        Ok(raw.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(args)
    }

    #[test]
    fn parses_login_with_password_stdin() {
        let cli = parse(&[
            "eas-cli",
            "login",
            "--email",
            "alice@example.com",
            "--server",
            "mail.example.com",
            "--password-stdin",
        ])
        .expect("parse login");
        assert!(!cli.json);
        assert!(cli.config.is_none());
        assert_eq!(
            cli.command,
            Command::Login {
                email: "alice@example.com".to_string(),
                server: "mail.example.com".to_string(),
                password_stdin: true,
            }
        );
    }

    #[test]
    fn parses_login_without_password_stdin() {
        let cli = parse(&[
            "eas-cli",
            "--json",
            "login",
            "--email",
            "alice@example.com",
            "--server",
            "mail.example.com",
        ])
        .expect("parse login");
        assert!(cli.json);
        assert_eq!(
            cli.command,
            Command::Login {
                email: "alice@example.com".to_string(),
                server: "mail.example.com".to_string(),
                password_stdin: false,
            }
        );
    }

    #[test]
    fn parses_global_options_before_or_after_subcommand() {
        let cli = parse(&["eas-cli", "--config", "/tmp/eas.toml", "whoami", "--json"])
            .expect("parse whoami");
        assert_eq!(cli.config, Some(PathBuf::from("/tmp/eas.toml")));
        assert!(cli.json);
        assert_eq!(cli.command, Command::Whoami);

        let cli =
            parse(&["eas-cli", "folders", "--config", "/tmp/other.toml"]).expect("parse folders");
        assert_eq!(cli.config, Some(PathBuf::from("/tmp/other.toml")));
        assert!(!cli.json);
        assert_eq!(cli.command, Command::Folders);
    }

    #[test]
    fn parses_folders_json() {
        let cli = parse(&["eas-cli", "folders", "--json"]).expect("parse folders");
        assert!(cli.json);
        assert_eq!(cli.command, Command::Folders);
    }

    #[test]
    fn parses_sync_default_folder_and_all() {
        let cli = parse(&["eas-cli", "sync"]).expect("parse sync");
        assert_eq!(
            cli.command,
            Command::Sync {
                folder: None,
                all: false,
            }
        );

        let cli = parse(&["eas-cli", "sync", "-f", "收件箱"]).expect("parse sync -f");
        assert_eq!(
            cli.command,
            Command::Sync {
                folder: Some("收件箱".to_string()),
                all: false,
            }
        );

        let cli = parse(&["eas-cli", "sync", "--folder", "5", "--json"]).expect("parse sync f");
        assert!(cli.json);
        assert_eq!(
            cli.command,
            Command::Sync {
                folder: Some("5".to_string()),
                all: false,
            }
        );

        let cli = parse(&["eas-cli", "sync", "--all"]).expect("parse sync --all");
        assert_eq!(
            cli.command,
            Command::Sync {
                folder: None,
                all: true,
            }
        );

        // -f 与 --all 互斥。
        assert!(parse(&["eas-cli", "sync", "-f", "1", "--all"]).is_err());
    }

    #[test]
    fn parses_list_defaults_and_all_flags() {
        let cli = parse(&["eas-cli", "list"]).expect("parse list");
        assert_eq!(
            cli.command,
            Command::List {
                folder: None,
                unread: false,
                limit: 20,
                search: None,
            }
        );

        let cli = parse(&[
            "eas-cli",
            "list",
            "-f",
            "垃圾邮件",
            "--unread",
            "-n",
            "5",
            "--search",
            "report",
            "--json",
        ])
        .expect("parse list flags");
        assert!(cli.json);
        assert_eq!(
            cli.command,
            Command::List {
                folder: Some("垃圾邮件".to_string()),
                unread: true,
                limit: 5,
                search: Some("report".to_string()),
            }
        );

        let cli = parse(&["eas-cli", "list", "--limit", "100"]).expect("parse list --limit");
        assert_eq!(
            cli.command,
            Command::List {
                folder: None,
                unread: false,
                limit: 100,
                search: None,
            }
        );
        assert!(parse(&["eas-cli", "list", "-n", "not-a-number"]).is_err());
    }

    #[test]
    fn parses_read_with_id_and_fetch() {
        let cli = parse(&["eas-cli", "read", "42"]).expect("parse read");
        assert_eq!(
            cli.command,
            Command::Read {
                id: "42".to_string(),
                fetch: false,
            }
        );

        let cli = parse(&["eas-cli", "read", "1:abc", "--fetch", "--json"]).expect("parse read");
        assert!(cli.json);
        assert_eq!(
            cli.command,
            Command::Read {
                id: "1:abc".to_string(),
                fetch: true,
            }
        );

        assert!(parse(&["eas-cli", "read"]).is_err());
    }

    #[test]
    fn parses_smime_show_with_json() {
        let cli = parse(&["eas-cli", "smime", "show", "1:abc"]).expect("parse smime show");
        assert!(!cli.json);
        assert_eq!(
            cli.command,
            Command::Smime {
                action: SmimeAction::Show {
                    id: "1:abc".to_string(),
                },
            }
        );

        let cli =
            parse(&["eas-cli", "smime", "show", "42", "--json"]).expect("parse smime show --json");
        assert!(cli.json);
        assert_eq!(
            cli.command,
            Command::Smime {
                action: SmimeAction::Show {
                    id: "42".to_string(),
                },
            }
        );
        assert!(parse(&["eas-cli", "smime"]).is_err());
        assert!(parse(&["eas-cli", "smime", "show"]).is_err());
        assert!(parse(&["eas-cli", "smime", "unknown", "1"]).is_err());
    }

    #[test]
    fn parses_attachments_and_download() {
        let cli = parse(&["eas-cli", "attachments", "42"]).expect("parse attachments");
        assert_eq!(
            cli.command,
            Command::Attachments {
                id: "42".to_string(),
            }
        );

        let cli = parse(&["eas-cli", "attachments", "1:abc", "--json"]).expect("parse attachments");
        assert!(cli.json);
        assert_eq!(
            cli.command,
            Command::Attachments {
                id: "1:abc".to_string(),
            }
        );

        let cli = parse(&["eas-cli", "download", "42", "7"]).expect("parse download");
        assert_eq!(
            cli.command,
            Command::Download {
                id: "42".to_string(),
                attach_id: "7".to_string(),
                output: None,
            }
        );

        let cli = parse(&[
            "eas-cli",
            "--json",
            "download",
            "1:abc",
            "1:abc:1",
            "-o",
            "/tmp/out.bin",
        ])
        .expect("parse download -o");
        assert!(cli.json);
        assert_eq!(
            cli.command,
            Command::Download {
                id: "1:abc".to_string(),
                attach_id: "1:abc:1".to_string(),
                output: Some(PathBuf::from("/tmp/out.bin")),
            }
        );

        let cli = parse(&["eas-cli", "download", "42", "7", "--output", "x.bin"])
            .expect("parse download --output");
        assert_eq!(
            cli.command,
            Command::Download {
                id: "42".to_string(),
                attach_id: "7".to_string(),
                output: Some(PathBuf::from("x.bin")),
            }
        );

        assert!(parse(&["eas-cli", "attachments"]).is_err());
        assert!(parse(&["eas-cli", "download", "42"]).is_err());
    }

    #[test]
    fn login_requires_email_and_server() {
        assert!(parse(&["eas-cli", "login"]).is_err());
        assert!(parse(&["eas-cli", "login", "--email", "a@b.com"]).is_err());
        assert!(parse(&["eas-cli", "login", "--server", "mail.example.com"]).is_err());
    }

    #[test]
    fn missing_subcommand_is_error() {
        assert!(parse(&["eas-cli"]).is_err());
        assert!(parse(&["eas-cli", "--json"]).is_err());
    }

    #[test]
    fn unknown_subcommand_is_error() {
        assert!(parse(&["eas-cli", "frobnicate"]).is_err());
    }
    #[test]
    fn parses_send_with_body_and_default_flags() {
        let cli = parse(&[
            "eas-cli",
            "send",
            "--to",
            "bob@example.com",
            "--subject",
            "hello",
            "--body",
            "body text",
        ])
        .expect("parse send");
        assert_eq!(
            cli.command,
            Command::Send {
                to: vec!["bob@example.com".to_string()],
                cc: Vec::new(),
                bcc: Vec::new(),
                subject: "hello".to_string(),
                body: Some("body text".to_string()),
                body_file: None,
                html: false,
                attach: Vec::new(),
                dry_run: false,
                no_save_sent: false,
                sign: false,
                encrypt: false,
                pfx: None,
                pfx_password_stdin: false,
            }
        );
    }

    #[test]
    fn parses_send_repeated_and_comma_separated_lists_and_flags() {
        let cli = parse(&[
            "eas-cli",
            "send",
            "--to",
            "a@example.com,b@example.com",
            "--to",
            "c@example.com",
            "--cc",
            "d@example.com,e@example.com",
            "--bcc",
            "f@example.com",
            "--subject",
            "测试",
            "--body-file",
            "body.txt",
            "--html",
            "--attach",
            "a.txt",
            "--attach",
            "b.pdf",
            "--dry-run",
            "--no-save-sent",
        ])
        .expect("parse send flags");
        assert_eq!(
            cli.command,
            Command::Send {
                to: vec![
                    "a@example.com".to_string(),
                    "b@example.com".to_string(),
                    "c@example.com".to_string(),
                ],
                cc: vec!["d@example.com".to_string(), "e@example.com".to_string()],
                bcc: vec!["f@example.com".to_string()],
                subject: "测试".to_string(),
                body: None,
                body_file: Some(PathBuf::from("body.txt")),
                html: true,
                attach: vec![PathBuf::from("a.txt"), PathBuf::from("b.pdf")],
                dry_run: true,
                no_save_sent: true,
                sign: false,
                encrypt: false,
                pfx: None,
                pfx_password_stdin: false,
            }
        );
    }

    #[test]
    fn send_requires_subject_and_exactly_one_body_source() {
        assert!(parse(&["eas-cli", "send", "--to", "a@example.com", "--body", "x"]).is_err());
        assert!(parse(&["eas-cli", "send", "--to", "a@example.com", "--subject", "s"]).is_err());
        assert!(parse(&[
            "eas-cli",
            "send",
            "--subject",
            "s",
            "--body",
            "x",
            "--body-file",
            "f"
        ])
        .is_err());
    }

    #[test]
    fn parses_certs_command() {
        let cli = parse(&[
            "eas-cli",
            "certs",
            "a@example.com,b@example.com",
            "c@example.com",
            "--refresh",
            "--json",
        ])
        .expect("parse certs");
        assert!(cli.json);
        assert_eq!(
            cli.command,
            Command::Certs {
                emails: vec![
                    "a@example.com".to_string(),
                    "b@example.com".to_string(),
                    "c@example.com".to_string(),
                ],
                refresh: true,
            }
        );

        let cli = parse(&["eas-cli", "certs", "a@example.com"]).expect("parse certs default");
        assert_eq!(
            cli.command,
            Command::Certs {
                emails: vec!["a@example.com".to_string()],
                refresh: false,
            }
        );
        assert!(parse(&["eas-cli", "certs"]).is_err());
    }

    #[test]
    fn parses_send_smime_flags() {
        let cli = parse(&[
            "eas-cli",
            "send",
            "--to",
            "bob@example.com",
            "--subject",
            "s",
            "--body",
            "b",
            "--sign",
            "--encrypt",
            "--pfx",
            "id.p12",
            "--pfx-password-stdin",
        ])
        .expect("parse smime send");
        assert_eq!(
            cli.command,
            Command::Send {
                to: vec!["bob@example.com".to_string()],
                cc: Vec::new(),
                bcc: Vec::new(),
                subject: "s".to_string(),
                body: Some("b".to_string()),
                body_file: None,
                html: false,
                attach: Vec::new(),
                dry_run: false,
                no_save_sent: false,
                sign: true,
                encrypt: true,
                pfx: Some(PathBuf::from("id.p12")),
                pfx_password_stdin: true,
            }
        );
    }

    #[test]
    fn send_allows_empty_body_text() {
        let cli = parse(&["eas-cli", "send", "--subject", "s", "--body", ""])
            .expect("empty body is still a body");
        match cli.command {
            Command::Send {
                body, body_file, ..
            } => {
                assert_eq!(body.as_deref(), Some(""));
                assert!(body_file.is_none());
            }
            other => panic!("unexpected command {other:?}"),
        }
    }

    #[test]
    fn list_search_help_matches_searchable_fields() {
        let err = parse(&["eas-cli", "list", "--help"]).expect_err("help exits");
        let help = err.to_string();
        assert!(help.contains("subject / from / body"), "help={help}");
        assert!(
            !help.contains("subject / from / body / to"),
            "help must not mention to_addrs search: {help}"
        );
    }

    #[test]
    fn parses_mark_read_and_unread() {
        let cli = parse(&["eas-cli", "mark", "42", "--read"]).expect("parse mark read");
        assert_eq!(
            cli.command,
            Command::Mark {
                id: "42".to_string(),
                read: true,
                unread: false,
            }
        );

        let cli = parse(&["eas-cli", "mark", "1:abc", "--unread", "--json"]).expect("mark unread");
        assert!(cli.json);
        assert_eq!(
            cli.command,
            Command::Mark {
                id: "1:abc".to_string(),
                read: false,
                unread: true,
            }
        );

        // 必须二选一，且不能同时给出。
        assert!(parse(&["eas-cli", "mark", "42"]).is_err());
        assert!(parse(&["eas-cli", "mark", "42", "--read", "--unread"]).is_err());
        assert!(parse(&["eas-cli", "mark", "--read"]).is_err());
    }

    #[test]
    fn parses_move_and_delete() {
        let cli = parse(&["eas-cli", "move", "42", "垃圾邮件"]).expect("parse move");
        assert_eq!(
            cli.command,
            Command::Move {
                id: "42".to_string(),
                folder: "垃圾邮件".to_string(),
            }
        );

        let cli = parse(&["eas-cli", "--json", "move", "1:abc", "5"]).expect("move server id");
        assert!(cli.json);
        assert_eq!(
            cli.command,
            Command::Move {
                id: "1:abc".to_string(),
                folder: "5".to_string(),
            }
        );
        assert!(parse(&["eas-cli", "move", "42"]).is_err());

        let cli = parse(&["eas-cli", "delete", "42"]).expect("parse delete");
        assert_eq!(
            cli.command,
            Command::Delete {
                id: "42".to_string(),
                permanent: false,
            }
        );

        let cli = parse(&["eas-cli", "delete", "42", "--permanent", "--json"])
            .expect("parse permanent delete");
        assert!(cli.json);
        assert_eq!(
            cli.command,
            Command::Delete {
                id: "42".to_string(),
                permanent: true,
            }
        );
        assert!(parse(&["eas-cli", "delete"]).is_err());
    }

    #[test]
    fn parses_search_defaults_and_flags() {
        let cli = parse(&["eas-cli", "search", "report"]).expect("parse search");
        assert!(!cli.json);
        assert!(!cli.quiet);
        assert_eq!(
            cli.command,
            Command::Search {
                query: "report".to_string(),
                folder: None,
                unread: false,
                limit: 20,
            }
        );

        let cli = parse(&[
            "eas-cli",
            "--json",
            "search",
            "年度总结",
            "-f",
            "垃圾邮件",
            "--unread",
            "-n",
            "5",
        ])
        .expect("parse search flags");
        assert!(cli.json);
        assert_eq!(
            cli.command,
            Command::Search {
                query: "年度总结".to_string(),
                folder: Some("垃圾邮件".to_string()),
                unread: true,
                limit: 5,
            }
        );

        let cli = parse(&["eas-cli", "search", "x", "--limit", "1", "--folder", "1"])
            .expect("parse search long flags");
        match cli.command {
            Command::Search { limit, folder, .. } => {
                assert_eq!(limit, 1);
                assert_eq!(folder.as_deref(), Some("1"));
            }
            other => panic!("unexpected command {other:?}"),
        }

        assert!(parse(&["eas-cli", "search"]).is_err());
        assert!(parse(&["eas-cli", "search", ""]).is_err());
        assert!(parse(&["eas-cli", "search", "   "]).is_err());
        assert!(parse(&["eas-cli", "search", "x", "-n", "nope"]).is_err());
    }

    #[test]
    fn parses_global_quiet_and_sync_flags() {
        let cli = parse(&["eas-cli", "--quiet", "sync"]).expect("parse --quiet");
        assert!(cli.quiet);
        assert!(!cli.json);
        assert_eq!(
            cli.command,
            Command::Sync {
                folder: None,
                all: false,
            }
        );

        let cli = parse(&["eas-cli", "sync", "--all", "--json", "-q"]).expect("parse -q");
        assert!(cli.quiet);
        assert!(cli.json);
        assert_eq!(
            cli.command,
            Command::Sync {
                folder: None,
                all: true,
            }
        );

        // -q 不与其它短选项冲突，可放在子命令后。
        let cli = parse(&["eas-cli", "list", "-q", "-n", "3"]).expect("parse list -q");
        assert!(cli.quiet);
        match cli.command {
            Command::List { limit, .. } => assert_eq!(limit, 3),
            other => panic!("unexpected command {other:?}"),
        }
    }
}
