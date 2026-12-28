//! ACP v1 JSON-RPC 2.0 帧、`_cn.at/*` 扩展方法名、能力协商与权限响应结构（规范 §1、§2、§3、§5、§7、§8）。
//!
//! 严格遵守 AL-I11（协议层永不认 Agent 名称）与 AL-I13（永不含渠道专有字段）。

use crate::crypto::{Ed25519PublicKey, Ed25519Signature};
use crate::delivery::{ConflictPolicy, DeliveryAckStatus};
use crate::error::RedactedSecret;
use crate::wire::config::ClientConfig;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// ATLink v0 协议标识。
pub const PROTOCOL_VERSION: &str = "atlink.v0";

/// 扩展能力 `_meta` 命名空间前缀。
pub const CAPABILITY_META_PREFIX: &str = "cn.at/";
pub const CAP_DELIVERY_FINALIZED: &str = "cn.at/delivery.finalized";
pub const CAP_FRAME_CHUNK: &str = "cn.at/frame.chunk";
pub const CAP_SESSION_RESUME: &str = "cn.at/session.resume";
pub const CAP_PROJECTS_LIST: &str = "cn.at/projects.list";
pub const CAP_SESSIONS_LIST: &str = "cn.at/sessions.list";
pub const META_FORCE_NEW_SESSION: &str = "cn.at/forceNewSession";
pub const META_APPROVAL_SIG: &str = "cn.at/approvalSig";
pub const META_APPROVAL_KEY_ID: &str = "cn.at/approvalKeyId";
pub const META_SUMMARY_SHA256: &str = "cn.at/summarySha256";
pub const META_HOST_SIG_BASE64: &str = "cn.at/hostSigBase64";
pub const META_EXPIRES_AT_MS: &str = "cn.at/expiresAtMs";

/// 规范 §8 平台扩展方法名常量表。
pub const METHOD_LIFECYCLE_READY: &str = "_cn.at/lifecycle/ready";
pub const METHOD_LIFECYCLE_GOODBYE: &str = "_cn.at/lifecycle/goodbye";
pub const METHOD_LIFECYCLE_DRAIN: &str = "_cn.at/lifecycle/drain";
pub const METHOD_LIFECYCLE_CONFIG: &str = "_cn.at/lifecycle/config";
pub const METHOD_DELIVERY_ACK: &str = "_cn.at/delivery/ack";
pub const METHOD_TURN_FINALIZED: &str = "_cn.at/turn/finalized";
pub const METHOD_PROJECTS_LIST: &str = "_cn.at/projects/list";
pub const METHOD_SESSIONS_LIST: &str = "_cn.at/sessions/list";
pub const METHOD_PRESENCE: &str = "_cn.at/presence";
pub const METHOD_JOBS_NOTIFY: &str = "_cn.at/jobs/notify";
pub const METHOD_PERMISSION_RESOLVED: &str = "_cn.at/permission/resolved";
pub const METHOD_STEER: &str = "_cn.at/steer";
pub const METHOD_FRAME_CHUNK: &str = "_cn.at/frame/chunk";

/// 标准 JSON-RPC 2.0 错误码：方法不支持（用于未实现可选扩展能力的后端）。
pub const JSONRPC_METHOD_NOT_FOUND: i64 = -32601;

/// 标准 JSON-RPC 2.0 错误码：参数非法（用于未知项目或非法虚拟路径，规范 §5.2）。
pub const JSONRPC_INVALID_PARAMS: i64 = -32602;

/// 脱敏虚拟项目描述（供 `_cn.at/projects/list` 返回，严禁携带宿主机绝对路径）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VirtualProjectInfo {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_mode: Option<String>,
    /// 同设备同一规范目录的接力标识，缺省时不允许自动关联。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff_key: Option<String>,
    pub project_id: String,
    pub name: String,
    pub is_default: bool,
}

/// 轻量会话目录元数据（供 `_cn.at/sessions/list` 返回，严禁携带聊天正文）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionMetadata {
    pub session_id: String,
    pub title: Option<String>,
    pub last_activity_ms: i64,
    pub turns: u64,
    pub is_active: bool,
}

/// JSON-RPC 2.0 请求 ID。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum JsonRpcId {
    Number(i64),
    String(String),
}

impl JsonRpcId {
    /// 转为稳定字符串键，供 MCP `createRpcId` 匹配等场景使用。
    pub fn as_key_string(&self) -> String {
        match self {
            Self::Number(n) => n.to_string(),
            Self::String(s) => s.clone(),
        }
    }
}

/// JSON-RPC 2.0 错误对象。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JsonRpcError {
    pub code: i64,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

/// JSON-RPC 2.0 通用帧（请求、通知或响应）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JsonRpcFrame {
    pub jsonrpc: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<JsonRpcId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<JsonRpcError>,
}

impl JsonRpcFrame {
    /// 构造标准 JSON-RPC 2.0 请求帧。
    pub fn request(id: JsonRpcId, method: impl Into<String>, params: Value) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            id: Some(id),
            method: Some(method.into()),
            params: Some(params),
            result: None,
            error: None,
        }
    }

    /// 构造标准 JSON-RPC 2.0 通知帧（无 id）。
    pub fn notification(method: impl Into<String>, params: Value) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            id: None,
            method: Some(method.into()),
            params: Some(params),
            result: None,
            error: None,
        }
    }

    /// 构造标准 JSON-RPC 2.0 成功响应帧。
    pub fn success(id: JsonRpcId, result: Value) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            id: Some(id),
            method: None,
            params: None,
            result: Some(result),
            error: None,
        }
    }

    /// 构造标准 JSON-RPC 2.0 错误响应帧。
    pub fn error(id: Option<JsonRpcId>, code: i64, message: impl Into<String>) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            id,
            method: None,
            params: None,
            result: None,
            error: Some(JsonRpcError {
                code,
                message: message.into(),
                data: None,
            }),
        }
    }
}

/// ACP MCP 传输能力声明。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpCapabilities {
    #[serde(default)]
    pub http: bool,
    #[serde(default)]
    pub sse: bool,
}

/// Hub（JSON-RPC Client）能力声明。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientCapabilities {
    #[serde(rename = "_meta", default)]
    pub meta: Map<String, Value>,
}

/// Agent（JSON-RPC Server）能力声明。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentCapabilities {
    #[serde(default)]
    pub load_session: bool,
    #[serde(default)]
    pub mcp_capabilities: McpCapabilities,
    #[serde(rename = "_meta", default)]
    pub meta: Map<String, Value>,
}

/// 严格按双方 `capabilities` 与 `_meta["cn.at/*"]` 协商出的连接特性（永不按 Agent 名称分支）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NegotiatedCapabilities {
    pub session_controls: bool,
    pub turn_steer: bool,
    pub activity_publish: bool,
    pub briefings_followup: bool,
    pub schedules_draft: bool,
    pub away: bool,
    pub memory: bool,
    pub session_history: bool,
    pub skills: bool,
    pub connectors: bool,
    pub attachments: bool,
    /// 双方均声明 `cn.at/delivery.finalized == true` 时，历史库仅由 `_cn.at/turn/finalized` 落库。
    pub delivery_finalized: bool,
    /// Agent 声明 `mcpCapabilities.http == true` 时才下发 HTTP `mcpServers`，否则降级为空数组。
    pub http_mcp: bool,
    /// 双方均支持 `_cn.at/frame/chunk` 分片传输。
    pub frame_chunking: bool,
    /// 双方均支持 `session/resume` 恢复而不重灌历史。
    pub session_resume: bool,
    /// Agent 支持 `session/load`。
    pub load_session: bool,
    /// 双方均支持 `_cn.at/projects/list` 虚拟项目目录查询。
    pub projects_list: bool,
    /// 双方均支持 `_cn.at/sessions/list` 轻量会话元数据查询。
    pub sessions_list: bool,
}

/// 根据标准 ACP 能力与 `_meta["cn.at/*"]` 计算协商结果，未声明自动降级。
pub fn negotiate_capabilities(
    client: &ClientCapabilities,
    agent: &AgentCapabilities,
) -> NegotiatedCapabilities {
    let both_meta_true = |key: &str| {
        client.meta.get(key).and_then(Value::as_bool) == Some(true)
            && agent.meta.get(key).and_then(Value::as_bool) == Some(true)
    };

    NegotiatedCapabilities {
        session_controls: both_meta_true(super::ext::CAP_SESSION_CONTROLS),
        turn_steer: both_meta_true(super::ext::CAP_TURN_STEER),
        activity_publish: both_meta_true(super::ext::CAP_ACTIVITY_PUBLISH),
        briefings_followup: both_meta_true(super::ext::CAP_BRIEFINGS_FOLLOWUP),
        schedules_draft: both_meta_true(super::ext::CAP_SCHEDULES_DRAFT),
        away: both_meta_true(super::ext::CAP_AWAY),
        memory: both_meta_true(super::ext::CAP_MEMORY),
        session_history: both_meta_true(super::ext::CAP_SESSION_HISTORY),
        skills: both_meta_true(super::ext::CAP_SKILLS),
        connectors: both_meta_true(super::ext::CAP_CONNECTORS),
        attachments: both_meta_true(super::ext::CAP_ATTACHMENTS),
        delivery_finalized: both_meta_true(CAP_DELIVERY_FINALIZED),
        http_mcp: agent.mcp_capabilities.http,
        frame_chunking: both_meta_true(CAP_FRAME_CHUNK),
        session_resume: both_meta_true(CAP_SESSION_RESUME),
        load_session: agent.load_session,
        projects_list: both_meta_true(CAP_PROJECTS_LIST),
        sessions_list: both_meta_true(CAP_SESSIONS_LIST),
    }
}

/// 设备授权请求（`POST {hub_url}/link/v0/device/authorize`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceAuthorizeRequest {
    pub client_info: ClientSoftwareInfo,
    pub machine_label: String,
    pub ledger_id: String,
    pub host_signing_pub_key: Ed25519PublicKey,
}

/// 客户端软件元信息（仅用于观测，不参与协议能力分支）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientSoftwareInfo {
    pub name: String,
    pub version: String,
}

/// 设备授权响应。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceAuthorizeResponse {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub qr_handle: String,
    pub expires_in: u64,
    pub poll_interval: u64,
}

/// 设备授权轮询状态（规范 §2.1）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DevicePollStatus {
    Pending,
    Scanned,
    Redirect,
    Confirmed,
    Expired,
    Denied,
}

/// 设备授权轮询响应（注意：即便报文携带 `claimedAssuranceLevel`，本机必须彻底忽略）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceTokenPollResponse {
    pub status: DevicePollStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub redirect_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_token: Option<RedactedSecret>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub discovery_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner_approval_pub_key: Option<Ed25519PublicKey>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bind_confirm_sig_base64: Option<String>,
    /// 不可信自称字段：仅用于检测恶意 Hub 提权企图并告警，严禁用于本机裁定。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub claimed_assurance_level: Option<String>,
}

/// 动态发现请求（`POST {discoveryUrl}`，鉴权通过 `Authorization: Bearer` 传递）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EndpointDiscoveryRequest {
    pub protocol: String,
    pub ledger_id: String,
    pub last_committed_lease_epoch: u64,
    pub instance_id: String,
    pub conflict_policy: ConflictPolicy,
    pub agent_software: ClientSoftwareInfo,
}

/// 动态发现响应。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EndpointDiscoveryResponse {
    pub ws_url: String,
    pub connect_ticket: RedactedSecret,
    pub candidate_lease_epoch: u64,
    pub client_config: ClientConfig,
}

/// `_cn.at/lifecycle/ready` 参数（规范 §3.4）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LifecycleReadyParams {
    pub ledger_id: String,
    pub last_committed_lease_epoch: u64,
    pub last_acked_seq: u64,
    pub known_in_flight_deliveries: Vec<String>,
    pub active_sessions: Vec<String>,
}

/// `_cn.at/delivery/ack` 参数（规范 §4.2）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeliveryAckParams {
    pub delivery_id: String,
    pub status: DeliveryAckStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// `_cn.at/turn/finalized` 幂等终态落库参数（规范 §4.3）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnFinalizedParams {
    pub delivery_id: String,
    pub session_id: String,
    pub turn_token: String,
    pub stop_reason: String,
    pub final_text: String,
    pub truncated: bool,
    #[serde(default)]
    pub steps_summary: Vec<String>,
}

/// `_cn.at/permission/resolved` 通知参数（本机先裁决后双发，规范 §7.3）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionResolvedParams {
    pub perm_request_id: String,
    pub option_id: String,
    pub resolved_by: String,
}

/// 现行 ACP 标准权限响应结构：`{"outcome":{"outcome":"selected","optionId":"..."},"_meta":{...}}`（规范 §7.2）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcpPermissionResponse {
    pub outcome: AcpPermissionOutcome,
    #[serde(rename = "_meta", default)]
    pub meta: Map<String, Value>,
}

/// ACP 权限结果枚举。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum AcpPermissionOutcome {
    Selected {
        #[serde(rename = "optionId")]
        option_id: String,
    },
    Cancelled,
}

impl AcpPermissionResponse {
    /// 构造带 `_meta["cn.at/approvalSig"]` 的标准 ACP 权限选中响应。
    pub fn selected_with_signature(
        option_id: impl Into<String>,
        key_id: impl Into<String>,
        summary_sha256: impl Into<String>,
        sig: &Ed25519Signature,
    ) -> Self {
        let mut meta = Map::new();
        meta.insert(
            META_APPROVAL_SIG.to_string(),
            Value::String(sig.to_base64()),
        );
        meta.insert(
            META_APPROVAL_KEY_ID.to_string(),
            Value::String(key_id.into()),
        );
        meta.insert(
            META_SUMMARY_SHA256.to_string(),
            Value::String(summary_sha256.into()),
        );
        Self {
            outcome: AcpPermissionOutcome::Selected {
                option_id: option_id.into(),
            },
            meta,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::Ed25519KeyPair;
    use serde_json::json;

    #[test]
    fn capability_negotiation_downgrades_gracefully_without_agent_name_checks() {
        let mut client = ClientCapabilities::default();
        client
            .meta
            .insert(CAP_DELIVERY_FINALIZED.into(), Value::Bool(true));
        client
            .meta
            .insert(CAP_FRAME_CHUNK.into(), Value::Bool(true));

        // 最小 L0 Agent：未声明任何扩展与 HTTP MCP
        let minimal_agent = AgentCapabilities::default();
        let neg = negotiate_capabilities(&client, &minimal_agent);
        assert!(!neg.delivery_finalized);
        assert!(!neg.http_mcp);
        assert!(!neg.frame_chunking);
        assert!(!neg.session_resume);

        // 全能力 Agent
        let mut rich_agent = AgentCapabilities {
            load_session: true,
            mcp_capabilities: McpCapabilities {
                http: true,
                sse: false,
            },
            meta: Map::new(),
        };
        rich_agent
            .meta
            .insert(CAP_DELIVERY_FINALIZED.into(), Value::Bool(true));
        rich_agent
            .meta
            .insert(CAP_FRAME_CHUNK.into(), Value::Bool(true));
        let neg_rich = negotiate_capabilities(&client, &rich_agent);
        assert!(neg_rich.delivery_finalized);
        assert!(neg_rich.http_mcp);
        assert!(neg_rich.frame_chunking);
        assert!(neg_rich.load_session);
    }

    #[test]
    fn acp_permission_response_matches_exact_wire_schema() {
        let kp = Ed25519KeyPair::from_seed(&[0x33; 32]).unwrap();
        let sig = kp.sign(b"test");
        let resp = AcpPermissionResponse::selected_with_signature(
            "allow_once",
            "ed25519:abc",
            "deadbeef",
            &sig,
        );
        let v = serde_json::to_value(&resp).unwrap();
        assert_eq!(
            v["outcome"],
            json!({"outcome": "selected", "optionId": "allow_once"})
        );
        assert_eq!(v["_meta"][META_APPROVAL_SIG], json!(sig.to_base64()));
        assert_eq!(v["_meta"][META_APPROVAL_KEY_ID], json!("ed25519:abc"));
    }
}
