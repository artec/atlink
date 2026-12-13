//! `atlink-client` 统一错误定义（绝不在错误信息中携带任何凭据或私钥明文，AL-I10）。

use atlink_core::{CoreError, ErrorDisposition};
use std::fmt;

/// 本机阻塞客户端错误类型。
#[derive(Debug)]
pub enum ClientError {
    /// 来自 `atlink-core` 的协议、安全或状态机错误。
    Core(CoreError),
    /// 本地文件系统或原子落盘 I/O 错误。
    Io(std::io::Error),
    /// 本地 SQLite 账本错误。
    Sqlite(rusqlite::Error),
    /// JSON 编解码错误。
    Json(serde_json::Error),
    /// HTTP 端点返回业务失败（附规范 §3.5 错误三分类处置动作，不含凭据原文）。
    HttpStatus {
        status: u16,
        error_code: Option<String>,
        disposition: ErrorDisposition,
    },
    /// HTTP 传输层失败（不含完整请求头与凭据）。
    HttpTransport(String),
    /// WebSocket 关闭或传输失败（附规范 §3.5 处置动作）。
    WebSocketClosed {
        code: Option<u16>,
        reason: String,
        disposition: ErrorDisposition,
    },
    /// 设备绑定流程失败或被拒绝/超时。
    BindFailed(String),
    /// 设备绑定流程被调用方显式取消（如 Web/Desktop 界面点击取消）。
    BindCancelled,
    /// 本地未完成绑定或凭据已被吊销清空。
    MissingCredentials(&'static str),
    /// 后端 Agent 执行或协议交互异常。
    Backend(String),
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Core(e) => write!(f, "核心协议错误：{e}"),
            Self::Io(e) => write!(f, "本机文件 I/O 错误：{e}"),
            Self::Sqlite(e) => write!(f, "本地 SQLite 账本错误：{e}"),
            Self::Json(e) => write!(f, "JSON 序列化/解析错误：{e}"),
            Self::HttpStatus {
                status,
                error_code,
                disposition,
            } => write!(
                f,
                "HTTP 状态错误 status={status} code={error_code:?} disposition={disposition:?}"
            ),
            Self::HttpTransport(msg) => write!(f, "HTTP 传输失败：{msg}"),
            Self::WebSocketClosed {
                code,
                reason,
                disposition,
            } => write!(
                f,
                "WebSocket 连接终止 code={code:?} reason={reason} disposition={disposition:?}"
            ),
            Self::BindFailed(msg) => write!(f, "设备绑定失败：{msg}"),
            Self::BindCancelled => write!(f, "设备绑定已取消"),
            Self::MissingCredentials(msg) => write!(f, "缺少有效本机凭据：{msg}"),
            Self::Backend(msg) => write!(f, "本地 Agent 后端错误：{msg}"),
        }
    }
}

impl std::error::Error for ClientError {}

impl From<CoreError> for ClientError {
    fn from(value: CoreError) -> Self {
        Self::Core(value)
    }
}

impl From<std::io::Error> for ClientError {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value)
    }
}

impl From<rusqlite::Error> for ClientError {
    fn from(value: rusqlite::Error) -> Self {
        Self::Sqlite(value)
    }
}

impl From<serde_json::Error> for ClientError {
    fn from(value: serde_json::Error) -> Self {
        Self::Json(value)
    }
}
