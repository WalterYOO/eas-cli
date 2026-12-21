//! CLI 定义（clap derive）。P1 仅骨架，子命令在 P2+ 补全。
#![allow(dead_code)]

use std::path::PathBuf;

use clap::Parser;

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
}
