//! 凭据存取（P2 实现）。
//!
//! P1 选择直接调用 macOS `security` CLI 存取通用密码项，不引入 `keyring` crate：
//! service = `eas-cli`，account = `{email}`；`EAS_PASSWORD` 环境变量可覆盖。
#![allow(dead_code)]

pub const KEYCHAIN_SERVICE: &str = "eas-cli";
pub const PASSWORD_ENV: &str = "EAS_PASSWORD";
