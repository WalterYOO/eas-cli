//! 配置模型与路径（P2 实现读写与默认值推导）。
#![allow(dead_code)]

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

pub const APP_NAME: &str = "eas-cli";
pub const DEFAULT_CONFIG_RELATIVE_PATH: &str = ".config/eas-cli/config.toml";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AppConfig {
    pub account: Option<AccountConfig>,
    pub sync: SyncConfig,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AccountConfig {
    pub email: String,
    pub server: String,
    pub device_id: String,
    pub device_type: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncConfig {
    pub filter_type: u8,
    pub window_size: u32,
    pub max_pages: u32,
}

impl Default for SyncConfig {
    fn default() -> Self {
        Self {
            filter_type: 6,
            window_size: 25,
            max_pages: 40,
        }
    }
}

/// 默认配置文件路径（P2 使用）。
pub fn default_config_path() -> Option<PathBuf> {
    dirs::home_dir().map(|home| home.join(DEFAULT_CONFIG_RELATIVE_PATH))
}
