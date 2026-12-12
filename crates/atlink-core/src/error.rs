//! ATLink 核心错误类型、连接错误三分类与凭据日志脱敏封装。

use serde::{Deserialize, Serialize};
use std::fmt;

/// WebSocket 业务关闭码常量（对应规范 §3.5）。
pub const WS_CLOSE_ABNORMAL: u16 = 1006;
pub const WS_CLOSE_SERVICE_RESTART: u16 = 1012;
pub const WS_CLOSE_TRY_AGAIN_LATER: u16 = 1013;
pub const WS_CLOSE_TOKEN_REVOKED: u16 = 4001;
pub const WS_CLOSE_FORBIDDEN: u16 = 4003;
pub const WS_CLOSE_ACK_TIMEOUT: u16 = 4008;
pub const WS_CLOSE_LEASE_SUPERSEDED: u16 = 4009;
pub const WS_CLOSE_LEASE_ACTIVE: u16 = 4010;
pub const WS_CLOSE_TICKET_EXPIRED: u16 = 4401;

/// 凭据脱敏字符串包装器：禁止在 Debug / Display 中泄漏真实令牌（AL-I10）。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RedactedSecret(String);

impl RedactedSecret {
    /// 构造受保护的凭据字符串。
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// 显式读取明文，仅允许用于构造 Authorization: Bearer 请求头。
    pub fn expose_for_bearer_header(&self) -> &str {
        &self.0
    }

    /// 构造标准 Bearer 认证头内容。
    pub fn bearer_header_value(&self) -> String {
        format!("Bearer {}", self.0)
    }

    /// 判断凭据是否为空。
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Debug for RedactedSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl fmt::Display for RedactedSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

/// 受保护的字节敏感数据（如私钥 PKCS#8），禁止进入日志与 Debug 输出。
#[derive(Clone, PartialEq, Eq)]
pub struct RedactedBytes(Vec<u8>);

impl RedactedBytes {
    /// 构造敏感字节容器。
    pub fn new(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }

    /// 显式读取内部敏感字节（仅用于本机 0600 落盘或载入密钥）。
    pub fn expose_bytes(&self) -> &[u8] {
        &self.0
    }
}

impl fmt::Debug for RedactedBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[REDACTED_BYTES:{}]", self.0.len())
    }
}

/// ATLink 核心库统一错误类型（绝不携带令牌或私钥明文）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoreError {
    /// 十六进制编码格式非法。
    InvalidHex,
    /// Base64 编码格式非法。
    InvalidBase64,
    /// 公钥或私钥长度不合法。
    InvalidKeyLength { expected: usize, actual: usize },
    /// 签名长度不合法。
    InvalidSignatureLength { expected: usize, actual: usize },
    /// 密码学密钥构建或生成失败。
    CryptoKeyError(&'static str),
    /// Ed25519 验签失败。
    SignatureVerificationFailed,
    /// 签名原文域包含非法控制字符（如换行或空字节）。
    InvalidSigningField(&'static str),
    /// Crockford Base32 验证码格式不合法。
    InvalidUserCode,
    /// AAL-1 托管钥匙严禁背书新增 AAL-2 独立钥匙（AL-I1）。
    Aal1CannotEndorseAal2,
    /// 主人在终端拒绝本次绑定确认。
    OwnerRejectedBind,
    /// 审批钥匙未在本机锚定。
    UntrustedKey(String),
    /// 试图重复添加已存在的 `keyId`（禁止静默覆盖）。
    DuplicateKeyId(String),
    /// 持久化写前事务未确认提交，禁止发放写出许可（AL-I7）。
    PersistCommitUnconfirmed,
    /// 状态机非法转换。
    InvalidStateTransition(&'static str),
    /// URL 语法非法或协议不受支持。
    InvalidUrl(&'static str),
    /// 端点违反同主机/同子域/同可注册父域围栏。
    DomainFenceViolation(&'static str),
    /// URL 携带了严禁入 URL 的凭据或验证码（AL-I10）。
    CredentialInUrl(&'static str),
    /// 单帧分片数超过 16 片上限。
    ChunkCountExceeded { max: u16, actual: usize },
    /// 单连接并发分片重组槽已满（上限 8 组）。
    ReassemblySlotsFull { max: usize },
    /// 分片帧字段非法或冲突。
    InvalidChunk(&'static str),
    /// 分片重组后体积超过配置上限。
    ReassembledSizeExceeded { max: usize, actual: usize },
    /// 虚拟路径或宿主机白名单路径非法（应映射为 JSON-RPC -32602）。
    InvalidProjectPath(&'static str),
    /// 未命中本机项目白名单（应映射为 JSON-RPC -32602）。
    UnknownProjectId(String),
}

impl fmt::Display for CoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidHex => f.write_str("十六进制格式非法"),
            Self::InvalidBase64 => f.write_str("Base64 格式非法"),
            Self::InvalidKeyLength { expected, actual } => {
                write!(f, "密钥长度非法：期望 {expected} 字节，实际 {actual} 字节")
            }
            Self::InvalidSignatureLength { expected, actual } => {
                write!(f, "签名长度非法：期望 {expected} 字节，实际 {actual} 字节")
            }
            Self::CryptoKeyError(msg) => write!(f, "密钥操作失败：{msg}"),
            Self::SignatureVerificationFailed => f.write_str("Ed25519 验签失败"),
            Self::InvalidSigningField(field) => write!(f, "签名字段包含非法控制字符：{field}"),
            Self::InvalidUserCode => f.write_str("userCode 不符合 8 位 Crockford Base32 规范"),
            Self::Aal1CannotEndorseAal2 => {
                f.write_str("aal1_hub_hosted 钥匙无权背书新增 aal2_independent 钥匙")
            }
            Self::OwnerRejectedBind => f.write_str("主人未确认终端 SAS 校验，已中止绑定"),
            Self::UntrustedKey(key_id) => write!(f, "未锚定的审批钥匙：{key_id}"),
            Self::DuplicateKeyId(key_id) => write!(f, "审批钥匙 keyId 已存在，禁止覆盖：{key_id}"),
            Self::PersistCommitUnconfirmed => {
                f.write_str("写前持久化事务未确认提交，禁止写出首字节")
            }
            Self::InvalidStateTransition(msg) => write!(f, "非法状态转换：{msg}"),
            Self::InvalidUrl(msg) => write!(f, "URL 校验失败：{msg}"),
            Self::DomainFenceViolation(msg) => write!(f, "域名围栏拦截：{msg}"),
            Self::CredentialInUrl(msg) => write!(f, "凭据严禁出现在 URL 中：{msg}"),
            Self::ChunkCountExceeded { max, actual } => {
                write!(f, "分片数超限：最大 {max} 片，实际需要 {actual} 片")
            }
            Self::ReassemblySlotsFull { max } => {
                write!(f, "单连接并发重组槽已满（上限 {max} 组）")
            }
            Self::InvalidChunk(msg) => write!(f, "分片数据非法：{msg}"),
            Self::ReassembledSizeExceeded { max, actual } => {
                write!(f, "重组帧大小超限：最大 {max} 字节，实际 {actual} 字节")
            }
            Self::InvalidProjectPath(msg) => write!(f, "项目路径非法：{msg}"),
            Self::UnknownProjectId(id) => write!(f, "未在白名单中找到项目：{id}"),
        }
    }
}

impl std::error::Error for CoreError {}

/// HTTP 端点分类，用于区分短票过期与长期凭据吊销。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpEndpointKind {
    /// WebSocket 建连握手（携带 30s 短票 connectTicket）。
    WsHandshake,
    /// 动态发现端点（携带长期 agentToken）。
    Discovery,
    /// 设备授权流端点。
    DeviceFlow,
    /// MCP Streamable HTTP 端点。
    Mcp,
}

/// 连接与协议错误处置动作（对应规范 §3.5）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorDisposition {
    /// 仅重走发现换取新 connectTicket，保留 agentToken 不停运行。
    RefreshTicket,
    /// 长期凭据失效：Fail-Closed 停连、取消归属运行、清本地 agentToken。
    FailClosedRevoked,
    /// 租约互斥或协议/未知 4xxx 错误：停止自动重连，保留凭据告警。
    StopPreserveCredentials,
    /// ACK 超时或瞬时网络/服务抖动：带抖动指数退避重走发现重连。
    RetryWithBackoff,
}

/// 按规范 §3.5 对 HTTP 状态码与结构化错误码执行分类。
pub fn classify_http_error(
    endpoint: HttpEndpointKind,
    status: u16,
    error_code: Option<&str>,
) -> ErrorDisposition {
    if status == 401 {
        return match (endpoint, error_code) {
            (HttpEndpointKind::WsHandshake, Some("ticket_expired")) => {
                ErrorDisposition::RefreshTicket
            }
            (HttpEndpointKind::Discovery, Some("token_revoked"))
            | (HttpEndpointKind::Discovery, _) => ErrorDisposition::FailClosedRevoked,
            (HttpEndpointKind::WsHandshake, Some("token_revoked")) => {
                ErrorDisposition::FailClosedRevoked
            }
            (HttpEndpointKind::WsHandshake, _) => ErrorDisposition::RefreshTicket,
            _ => ErrorDisposition::StopPreserveCredentials,
        };
    }

    if status == 429 || (500..=599).contains(&status) {
        return ErrorDisposition::RetryWithBackoff;
    }

    if status == 403 && endpoint == HttpEndpointKind::Discovery {
        return ErrorDisposition::FailClosedRevoked;
    }

    ErrorDisposition::StopPreserveCredentials
}

/// 按规范 §3.5 对 WebSocket 关闭码执行分类。
pub fn classify_ws_close(close_code: u16) -> ErrorDisposition {
    match close_code {
        WS_CLOSE_TICKET_EXPIRED => ErrorDisposition::RefreshTicket,
        WS_CLOSE_TOKEN_REVOKED | WS_CLOSE_FORBIDDEN => ErrorDisposition::FailClosedRevoked,
        WS_CLOSE_ACK_TIMEOUT
        | WS_CLOSE_ABNORMAL
        | WS_CLOSE_SERVICE_RESTART
        | WS_CLOSE_TRY_AGAIN_LATER => ErrorDisposition::RetryWithBackoff,
        WS_CLOSE_LEASE_SUPERSEDED | WS_CLOSE_LEASE_ACTIVE => {
            ErrorDisposition::StopPreserveCredentials
        }
        4000..=4999 => ErrorDisposition::StopPreserveCredentials,
        _ => ErrorDisposition::RetryWithBackoff,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacted_secret_never_leaks_in_debug_or_display() {
        let secret = RedactedSecret::new("super-secret-agent-token");
        assert_eq!(format!("{secret}"), "[REDACTED]");
        assert_eq!(format!("{secret:?}"), "[REDACTED]");
        assert!(!format!("{secret:?}").contains("super-secret"));
        assert_eq!(
            secret.bearer_header_value(),
            "Bearer super-secret-agent-token"
        );
    }

    #[test]
    fn error_classification_isolates_ticket_expiry_from_token_revocation() {
        assert_eq!(
            classify_http_error(HttpEndpointKind::WsHandshake, 401, Some("ticket_expired")),
            ErrorDisposition::RefreshTicket
        );
        assert_eq!(
            classify_ws_close(WS_CLOSE_TICKET_EXPIRED),
            ErrorDisposition::RefreshTicket
        );

        assert_eq!(
            classify_http_error(HttpEndpointKind::Discovery, 401, Some("token_revoked")),
            ErrorDisposition::FailClosedRevoked
        );
        assert_eq!(
            classify_ws_close(WS_CLOSE_TOKEN_REVOKED),
            ErrorDisposition::FailClosedRevoked
        );
        assert_eq!(
            classify_ws_close(WS_CLOSE_FORBIDDEN),
            ErrorDisposition::FailClosedRevoked
        );

        assert_eq!(
            classify_ws_close(WS_CLOSE_LEASE_ACTIVE),
            ErrorDisposition::StopPreserveCredentials
        );
        assert_eq!(
            classify_ws_close(WS_CLOSE_LEASE_SUPERSEDED),
            ErrorDisposition::StopPreserveCredentials
        );
        assert_eq!(
            classify_ws_close(4999),
            ErrorDisposition::StopPreserveCredentials
        );

        assert_eq!(
            classify_ws_close(WS_CLOSE_ACK_TIMEOUT),
            ErrorDisposition::RetryWithBackoff
        );
        assert_eq!(
            classify_http_error(HttpEndpointKind::Discovery, 503, None),
            ErrorDisposition::RetryWithBackoff
        );
        assert_eq!(
            classify_http_error(HttpEndpointKind::Discovery, 429, None),
            ErrorDisposition::RetryWithBackoff
        );
    }
}
