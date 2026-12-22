//! 错误类型与退出码（DESIGN.md §6）。

use thiserror::Error;

#[derive(Debug, Error)]
pub enum Error {
    #[error("configuration error: {0}")]
    Config(String),

    #[error("invalid input: {0}")]
    InvalidInput(String),

    #[error("authentication failed: {0}")]
    Auth(String),

    #[error("network error: {0}")]
    Network(String),

    #[error("protocol error: {0}")]
    Protocol(String),

    #[error("WBXML error: {0}")]
    Wbxml(#[from] crate::wbxml::WbxmlError),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("database error: {0}")]
    Db(String),
}

impl From<rusqlite::Error> for Error {
    fn from(err: rusqlite::Error) -> Self {
        Self::Db(err.to_string())
    }
}

impl Error {
    /// 退出码：0 成功；1 一般/配置/数据库错误；2 用法错误（clap）；
    /// 3 认证失败；4 网络错误；5 协议/服务器 Status 错误；信号中断为 128+signal（130/143）。
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::Config(_) | Self::InvalidInput(_) | Self::Io(_) | Self::Db(_) => 1,
            Self::Auth(_) => 3,
            Self::Network(_) => 4,
            Self::Protocol(_) | Self::Wbxml(_) => 5,
        }
    }
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_codes_match_design_table() {
        assert_eq!(Error::Config("x".to_string()).exit_code(), 1);
        assert_eq!(Error::InvalidInput("x".to_string()).exit_code(), 1);
        assert_eq!(Error::Io(std::io::Error::other("x")).exit_code(), 1);
        assert_eq!(Error::Db("x".to_string()).exit_code(), 1);
        assert_eq!(Error::Auth("x".to_string()).exit_code(), 3);
        assert_eq!(Error::Network("x".to_string()).exit_code(), 4);
        assert_eq!(Error::Protocol("x".to_string()).exit_code(), 5);
        assert_eq!(
            Error::Wbxml(crate::wbxml::WbxmlError::UnexpectedEof).exit_code(),
            5
        );
    }

    #[test]
    fn error_display_messages_are_prefixed_by_category() {
        assert!(Error::Config("bad".to_string())
            .to_string()
            .starts_with("configuration error:"));
        assert!(Error::Auth("bad".to_string())
            .to_string()
            .starts_with("authentication failed:"));
        assert!(Error::Network("bad".to_string())
            .to_string()
            .starts_with("network error:"));
        assert!(Error::Protocol("bad".to_string())
            .to_string()
            .starts_with("protocol error:"));
        assert!(Error::InvalidInput("bad".to_string())
            .to_string()
            .starts_with("invalid input:"));
        assert!(Error::Db("bad".to_string())
            .to_string()
            .starts_with("database error:"));
    }
}
