//! 错误类型与退出码（DESIGN.md §6）。
#![allow(dead_code)]

use thiserror::Error;

#[derive(Debug, Error)]
pub enum Error {
    #[error("not implemented: {0}")]
    NotImplemented(&'static str),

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
    /// 退出码：0 成功；1 一般错误；2 用法错误（clap）；3 认证失败；4 网络错误；5 协议错误。
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::NotImplemented(_)
            | Self::Config(_)
            | Self::InvalidInput(_)
            | Self::Io(_)
            | Self::Db(_) => 1,
            Self::Auth(_) => 3,
            Self::Network(_) => 4,
            Self::Protocol(_) | Self::Wbxml(_) => 5,
        }
    }
}

pub type Result<T, E = Error> = std::result::Result<T, E>;
