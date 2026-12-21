//! EAS Status 码与可读错误映射（DESIGN.md §4.3 / MS-ASCMD Status）。
//!
//! 覆盖 `1=Success` 及常见错误；未知码保留数字原样输出，不 panic。

use std::fmt;

use crate::error::{Error, Result};

/// EAS Status 成功码。
pub const STATUS_SUCCESS: u16 = 1;

/// EAS 命令响应里的 `Status` 取值。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EasStatus {
    Success,
    ProtocolError,
    InternalServerError,
    /// 同步状态不存在 / SyncKey 失效。
    SyncStateNotFound,
    /// 非法的 SyncKey（FolderSync/Sync）。
    InvalidSyncKey,
    /// Provision 需要设备信息（DeviceInformation）。
    DeviceInformationRequired,
    /// 未收录的 Status 码，保留原始数字。
    Unknown(u16),
}

impl EasStatus {
    pub fn from_code(code: u16) -> Self {
        match code {
            1 => Self::Success,
            2 => Self::ProtocolError,
            3 => Self::InternalServerError,
            4 => Self::SyncStateNotFound,
            9 => Self::InvalidSyncKey,
            165 => Self::DeviceInformationRequired,
            other => Self::Unknown(other),
        }
    }

    pub fn code(self) -> u16 {
        match self {
            Self::Success => 1,
            Self::ProtocolError => 2,
            Self::InternalServerError => 3,
            Self::SyncStateNotFound => 4,
            Self::InvalidSyncKey => 9,
            Self::DeviceInformationRequired => 165,
            Self::Unknown(code) => code,
        }
    }

    pub fn is_success(self) -> bool {
        matches!(self, Self::Success)
    }

    /// 稳定的英文短名（用于日志/JSON/错误信息）。
    pub fn name(self) -> &'static str {
        match self {
            Self::Success => "Success",
            Self::ProtocolError => "ProtocolError",
            Self::InternalServerError => "InternalServerError",
            Self::SyncStateNotFound => "SyncStateNotFound",
            Self::InvalidSyncKey => "InvalidSyncKey",
            Self::DeviceInformationRequired => "DeviceInformationRequired",
            Self::Unknown(_) => "Unknown",
        }
    }

    /// 可读描述；未知码描述里保留原始数字。
    pub fn description(self) -> String {
        match self {
            Self::Success => "success".to_string(),
            Self::ProtocolError => "protocol error (malformed or invalid request)".to_string(),
            Self::InternalServerError => "internal server error".to_string(),
            Self::SyncStateNotFound => "sync state not found (invalid SyncKey)".to_string(),
            Self::InvalidSyncKey => "invalid SyncKey".to_string(),
            Self::DeviceInformationRequired => {
                "device information required by server policy".to_string()
            }
            Self::Unknown(code) => format!("unknown EAS status {code}"),
        }
    }
}

impl fmt::Display for EasStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unknown(code) => write!(f, "Status={code} (unknown EAS status {code})"),
            other => write!(f, "Status={} ({})", other.code(), other.name()),
        }
    }
}

/// 对 Status 码做成功判定；非 1 返回可读的 [`Error::Protocol`]。
pub fn ensure_success(command: &str, code: u16) -> Result<()> {
    let status = EasStatus::from_code(code);
    if status.is_success() {
        Ok(())
    } else {
        Err(status_error(command, code))
    }
}

/// Sync 命令里表示 SyncKey 失效/非法、需要清 key 重新 bootstrap 的 Status 码。
///
/// 4（`SyncStateNotFound`）与 9（`InvalidSyncKey`）来自既有枚举；3 在一般命令里是
/// InternalServerError，但 Sync 实测（2026-12-22 真实服务器，SyncKey=999）返回
/// `Collection{SyncKey="0", Status="3"}`，因此 Sync 编排里也把它归入 key 失效类。
pub fn is_sync_key_invalid(code: u16) -> bool {
    matches!(code, 3 | 4 | 9)
}

/// 把非成功 Status 码转成 [`Error::Protocol`]（命令名 + 状态码 + 描述）。
pub fn status_error(command: &str, code: u16) -> Error {
    let status = EasStatus::from_code(code);
    match status {
        EasStatus::Unknown(raw) => Error::Protocol(format!(
            "{command} failed: Status={raw} ({})",
            status.description()
        )),
        other => Error::Protocol(format!(
            "{command} failed: Status={} ({}: {})",
            other.code(),
            other.name(),
            other.description()
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn success_code() {
        assert_eq!(EasStatus::from_code(1), EasStatus::Success);
        assert!(EasStatus::from_code(1).is_success());
        assert_eq!(EasStatus::from_code(1).name(), "Success");
        assert_eq!(EasStatus::from_code(1).code(), 1);
        assert!(ensure_success("FolderSync", 1).is_ok());
        assert_eq!(EasStatus::Success.to_string(), "Status=1 (Success)");
    }

    #[test]
    fn common_errors() {
        let protocol = EasStatus::from_code(2);
        assert_eq!(protocol, EasStatus::ProtocolError);
        assert!(!protocol.is_success());
        assert!(protocol.description().contains("protocol"));

        let internal = EasStatus::from_code(3);
        assert_eq!(internal, EasStatus::InternalServerError);
        assert!(internal.description().contains("internal"));

        let sync_state = EasStatus::from_code(4);
        assert_eq!(sync_state, EasStatus::SyncStateNotFound);
        assert!(sync_state.description().contains("SyncKey"));

        let invalid_key = EasStatus::from_code(9);
        assert_eq!(invalid_key, EasStatus::InvalidSyncKey);
        assert!(invalid_key.description().contains("SyncKey"));

        let device_info = EasStatus::from_code(165);
        assert_eq!(device_info, EasStatus::DeviceInformationRequired);

        let err = ensure_success("FolderSync", 9).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)));
        let message = err.to_string();
        assert!(message.contains("FolderSync"));
        assert!(message.contains('9'));
        assert!(message.contains("InvalidSyncKey"));
    }

    #[test]
    fn sync_key_invalid_status_class() {
        assert!(is_sync_key_invalid(3));
        assert!(is_sync_key_invalid(4));
        assert!(is_sync_key_invalid(9));
        assert!(!is_sync_key_invalid(1));
        assert!(!is_sync_key_invalid(2));
        assert!(!is_sync_key_invalid(165));
        assert!(!is_sync_key_invalid(999));
    }

    #[test]
    fn unknown_codes_keep_raw_number() {
        let status = EasStatus::from_code(987);
        assert_eq!(status, EasStatus::Unknown(987));
        assert_eq!(status.code(), 987);
        assert_eq!(status.name(), "Unknown");
        assert!(!status.is_success());
        assert!(status.description().contains("987"));
        assert!(status.to_string().contains("987"));

        let err = status_error("Sync", 987);
        let message = err.to_string();
        assert!(message.contains("Sync"));
        assert!(message.contains("987"));
        assert!(matches!(err, Error::Protocol(_)));
    }
}
