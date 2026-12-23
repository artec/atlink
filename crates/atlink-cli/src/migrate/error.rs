//! 迁移错误。消息面向本机用户，不含令牌或完整凭据。

use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrateError {
    pub code: &'static str,
    pub message: String,
}

impl MigrateError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl fmt::Display for MigrateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for MigrateError {}

impl From<std::io::Error> for MigrateError {
    fn from(err: std::io::Error) -> Self {
        Self::new("io", err.to_string())
    }
}

impl From<rusqlite::Error> for MigrateError {
    fn from(err: rusqlite::Error) -> Self {
        Self::new("sqlite", err.to_string())
    }
}

impl From<serde_json::Error> for MigrateError {
    fn from(err: serde_json::Error) -> Self {
        Self::new("json", err.to_string())
    }
}

pub type Result<T> = std::result::Result<T, MigrateError>;
