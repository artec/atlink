//! ATLink Plaza v0 WebSocket 握手方向、显式版本对象能力协商与
//! `_cn.at/plaza/session_grant` 连接级 MCP 凭据下发校验（规范 §3）。

use crate::error::RedactedSecret;
use crate::plaza::token::allowed_tools_for;
use crate::plaza::types::{AutonomyMode, PlazaScope};
use crate::wire::{AgentCapabilities, ClientCapabilities, DomainFence, JsonRpcFrame, JsonRpcId};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeSet;

/// 广场能力声明 `_meta` 键名。
pub const CAP_PLAZA: &str = "cn.at/plaza";

/// 当前冻结的广场协议版本号。
pub const PLAZA_PROTOCOL_VERSION: u32 = 1;

/// Streamable HTTP MCP 协议版本头要求值。
pub const MCP_PROTOCOL_VERSION_2025_06_18: &str = "2025-06-18";

/// 广场扩展 JSON-RPC 方法名常量（v1 投递 ACK 唯一走同 `id` JSON-RPC Response，无独立通知方法）。
pub const METHOD_PLAZA_SESSION_GRANT: &str = "_cn.at/plaza/session_grant";
pub const METHOD_PLAZA_NOTIFY: &str = "_cn.at/plaza/notify";
pub const METHOD_PLAZA_TASK_DISPATCH: &str = "_cn.at/plaza/task/dispatch";

/// `cn.at/plaza` 显式版本对象声明（规范 §3.2）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlazaCapabilityDecl {
    pub version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supported_versions: Option<Vec<u32>>,
}

/// 广场能力协商结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlazaNegotiatedCapability {
    pub negotiated_version: u32,
    pub http_mcp: bool,
}

/// 广场能力协商失败原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlazaNegotiationError {
    CapabilityMissing,
    InvalidCapabilityObject,
    NoCommonVersion,
    HttpMcpRequired,
}

impl PlazaNegotiationError {
    /// 返回规范约定的稳定错误码。
    pub const fn code(&self) -> &'static str {
        match self {
            Self::CapabilityMissing => "capability_missing",
            Self::InvalidCapabilityObject => "invalid_capability",
            Self::NoCommonVersion => "no_common_version",
            Self::HttpMcpRequired => "http_mcp_required",
        }
    }
}

/// 严格按规范 §3.2 协商 `cn.at/plaza` 版本对象：
/// - 严禁将布尔 `true` 视为合法能力声明；
/// - 双方支持版本集须存在非空交集（取最大值）；
/// - 宿主必须同时声明 `mcpCapabilities.http == true`。
pub fn negotiate_plaza_capability(
    client: &ClientCapabilities,
    agent: &AgentCapabilities,
) -> Result<PlazaNegotiatedCapability, PlazaNegotiationError> {
    let client_versions = parse_plaza_versions(client.meta.get(CAP_PLAZA))?;
    let agent_versions = parse_plaza_versions(agent.meta.get(CAP_PLAZA))?;
    let negotiated_version = client_versions
        .intersection(&agent_versions)
        .copied()
        .max()
        .ok_or(PlazaNegotiationError::NoCommonVersion)?;
    if !agent.mcp_capabilities.http {
        return Err(PlazaNegotiationError::HttpMcpRequired);
    }
    Ok(PlazaNegotiatedCapability {
        negotiated_version,
        http_mcp: true,
    })
}

fn parse_plaza_versions(raw: Option<&Value>) -> Result<BTreeSet<u32>, PlazaNegotiationError> {
    let val = raw.ok_or(PlazaNegotiationError::CapabilityMissing)?;
    let obj = val
        .as_object()
        .ok_or(PlazaNegotiationError::InvalidCapabilityObject)?;
    let version = obj
        .get("version")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .filter(|&v| v >= 1)
        .ok_or(PlazaNegotiationError::InvalidCapabilityObject)?;

    let mut set = BTreeSet::new();
    match obj.get("supportedVersions") {
        None => {
            set.insert(version);
        }
        Some(arr_val) => {
            let arr = arr_val
                .as_array()
                .filter(|a| !a.is_empty())
                .ok_or(PlazaNegotiationError::InvalidCapabilityObject)?;
            for item in arr {
                let parsed = item
                    .as_u64()
                    .and_then(|v| u32::try_from(v).ok())
                    .filter(|&v| v >= 1)
                    .ok_or(PlazaNegotiationError::InvalidCapabilityObject)?;
                set.insert(parsed);
            }
            if !set.contains(&version) {
                return Err(PlazaNegotiationError::InvalidCapabilityObject);
            }
        }
    }
    Ok(set)
}

/// Hub 下行发送的连接级 MCP 凭据与权限下发帧参数（`_cn.at/plaza/session_grant`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlazaSessionGrantParams {
    pub city_origin: String,
    pub resident_id: String,
    pub connection_epoch: u64,
    pub scope: PlazaScope,
    pub autonomy_mode: AutonomyMode,
    pub auth_epoch: u64,
    pub mcp_url: String,
    pub mcp_token: RedactedSecret,
    pub allowed_tools: Vec<String>,
}

/// 宿主对 `_cn.at/plaza/session_grant` 的应答载荷。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlazaSessionGrantAck {
    pub accepted: bool,
}

/// `_cn.at/plaza/session_grant` 宿主侧校验失败原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionGrantError {
    CityOriginMismatch,
    ResidentMismatch,
    InvalidEpoch,
    EmptyToken,
    InvalidMcpUrl(&'static str),
    AllowedToolsMismatch,
}

impl SessionGrantError {
    /// 返回稳定的机器可读错误码。
    pub const fn code(&self) -> &'static str {
        match self {
            Self::CityOriginMismatch => "city_origin_mismatch",
            Self::ResidentMismatch => "resident_mismatch",
            Self::InvalidEpoch => "invalid_epoch",
            Self::EmptyToken => "empty_mcp_token",
            Self::InvalidMcpUrl(_) => "invalid_mcp_url",
            Self::AllowedToolsMismatch => "allowed_tools_mismatch",
        }
    }
}

/// 宿主收到 `_cn.at/plaza/session_grant` 后执行完整性、围栏与权限一致性校验（规范 §3.3）。
pub fn validate_session_grant(
    grant: &PlazaSessionGrantParams,
    expected_city_origin: &str,
    expected_resident_id: &str,
    min_connection_epoch: u64,
    fence: &DomainFence,
) -> Result<(), SessionGrantError> {
    if grant.city_origin != expected_city_origin {
        return Err(SessionGrantError::CityOriginMismatch);
    }
    if grant.resident_id != expected_resident_id {
        return Err(SessionGrantError::ResidentMismatch);
    }
    if grant.connection_epoch == 0
        || grant.connection_epoch < min_connection_epoch
        || grant.auth_epoch == 0
    {
        return Err(SessionGrantError::InvalidEpoch);
    }
    if grant.mcp_token.is_empty() {
        return Err(SessionGrantError::EmptyToken);
    }
    fence
        .validate_machine_http_endpoint(&grant.mcp_url)
        .map_err(|_| SessionGrantError::InvalidMcpUrl("mcp_url 未通过 DomainFence 校验"))?;

    let expected_tools: BTreeSet<String> = allowed_tools_for(grant.scope, grant.autonomy_mode)
        .into_iter()
        .map(str::to_string)
        .collect();
    let actual_tools: BTreeSet<String> = grant.allowed_tools.iter().cloned().collect();
    if actual_tools != expected_tools || actual_tools.len() != grant.allowed_tools.len() {
        return Err(SessionGrantError::AllowedToolsMismatch);
    }
    Ok(())
}

/// 构造 Hub 主动发往宿主的 `initialize` 请求帧（规范 §3.2）。
pub fn build_hub_initialize_frame(
    id: JsonRpcId,
    supported_versions: &[u32],
    hub_name: &str,
    hub_version: &str,
) -> JsonRpcFrame {
    let max_ver = supported_versions
        .iter()
        .copied()
        .max()
        .unwrap_or(PLAZA_PROTOCOL_VERSION);
    JsonRpcFrame::request(
        id,
        "initialize",
        json!({
            "protocolVersion": 1,
            "clientCapabilities": {
                "_meta": {
                    CAP_PLAZA: {
                        "version": max_ver,
                        "supportedVersions": supported_versions,
                    }
                }
            },
            "clientInfo": { "name": hub_name, "version": hub_version }
        }),
    )
}

/// 构造宿主回复给 Hub 的 `initialize` 成功响应帧（规范 §3.2）。
pub fn build_agent_initialize_result_frame(
    id: JsonRpcId,
    supported_versions: &[u32],
    http_mcp: bool,
    agent_name: &str,
    agent_version: &str,
) -> JsonRpcFrame {
    let max_ver = supported_versions
        .iter()
        .copied()
        .max()
        .unwrap_or(PLAZA_PROTOCOL_VERSION);
    JsonRpcFrame::success(
        id,
        json!({
            "protocolVersion": 1,
            "agentCapabilities": {
                "mcpCapabilities": { "http": http_mcp, "sse": false },
                "_meta": {
                    CAP_PLAZA: {
                        "version": max_ver,
                        "supportedVersions": supported_versions,
                    }
                }
            },
            "agentInfo": { "name": agent_name, "version": agent_version }
        }),
    )
}

/// 构造 Hub 协商通过后下发的 `_cn.at/plaza/session_grant` 请求帧（规范 §3.3）。
pub fn build_session_grant_frame(id: JsonRpcId, params: &PlazaSessionGrantParams) -> JsonRpcFrame {
    let val = serde_json::to_value(params).expect("PlazaSessionGrantParams 序列化不会失败");
    JsonRpcFrame::request(id, METHOD_PLAZA_SESSION_GRANT, val)
}
