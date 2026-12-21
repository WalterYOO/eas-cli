//! CLI 定义（clap derive）。
//!
//! P2 子命令：`login` / `whoami` / `folders`；全局 `--config PATH`、`--json`。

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
        assert!(parse(&["eas-cli", "sync"]).is_err());
    }
}
