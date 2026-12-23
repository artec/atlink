//! 可选设备登记与维护排空（`cn.at/device.registry`、`cn.at/maintenance.drain`）。
//!
//! 协议串仍为 `atlink.v0`。本模块只提供 Sans-I/O 类型、字段校验与新增签名原文，
//! 不改变既有绑定必填字段，也不改写 `ATLINK-BIND-CONFIRM-V0` 等既有规范原文。
//! 缺省未声明能力时保持单助手。永不按 Agent 产品名分支。

use crate::crypto::{Ed25519PublicKey, Ed25519Signature, verify_ed25519};
use crate::error::{CoreError, RedactedSecret};
use crate::trust::AssuranceLevel;
use crate::wire::frames::{METHOD_LIFECYCLE_DRAIN, PROTOCOL_VERSION};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Hub 声明后才允许一次绑定下管理多个独立助手身份。
pub const CAP_DEVICE_REGISTRY: &str = "cn.at/device.registry";
/// 双方协商后才允许维护排空；缺失时自动切换必须推迟。
pub const CAP_MAINTENANCE_DRAIN: &str = "cn.at/maintenance.drain";

pub const PATH_CAPABILITIES: &str = "/link/v0/capabilities";
pub const PATH_REGISTRY_CHALLENGE: &str = "/link/v0/device/registry/challenge";
pub const PATH_REGISTRY_REGISTER: &str = "/link/v0/device/registry/register";
pub const PATH_REGISTRY_ADD: &str = "/link/v0/device/registry/add";
pub const PATH_REGISTRY_RECOVER: &str = "/link/v0/device/registry/recover";
pub const PATH_REGISTRY_RECOVER_DEVICE: &str = "/link/v0/device/registry/recover-device";
pub const PATH_REGISTRY_REVOKE: &str = "/link/v0/device/registry/revoke";
pub const PATH_REGISTRY_UNBIND: &str = "/link/v0/device/registry/unbind";
pub const PATH_REGISTRY_STATUS: &str = "/link/v0/device/registry/status";
pub const PATH_REGISTRY_MAINTENANCE: &str = "/link/v0/device/registry/maintenance";

pub const CHALLENGE_TTL_MS: u64 = 60_000;
pub const CAPABILITY_PROBE_TIMEOUT_MS: u64 = 10_000;
pub const REGISTRY_HTTP_TIMEOUT_MS: u64 = 30_000;
pub const DRAIN_DEADLINE_DEFAULT_MS: u64 = 120_000;
pub const DRAIN_DEADLINE_MIN_MS: u64 = 15_000;
pub const DRAIN_DEADLINE_MAX_MS: u64 = 600_000;

const MAX_OPAQUE_ID_BYTES: usize = 128;

/// Hub 能力缺失时的助手基数。缺省即单助手。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssistantCardinality {
    SingleAssistant,
    DeviceRegistry,
}

/// 登记接口出示的凭据种类。添加兄弟身份只接受设备登记凭据。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegistryCredentialKind {
    FirstBindAgentToken,
    DeviceToken,
    AssistantAgentToken,
}

macro_rules! wire_enum {
    ($name:ident { $($variant:ident => $label:literal),+ }) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
        pub enum $name { $(#[serde(rename = $label)] $variant),+ }
        impl $name {
            pub fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $label),+ }
            }
        }
    };
}

wire_enum!(ChallengePurpose {
    Register => "register",
    Add => "add",
    Recover => "recover",
    RecoverDevice => "recoverDevice",
    Revoke => "revoke",
    Unbind => "unbind",
    Maintenance => "maintenance"
});

wire_enum!(DrainState {
    Idle => "idle",
    Draining => "draining",
    TimedOut => "timed_out"
});

wire_enum!(MaintenanceAction {
    Enter => "enter",
    Exit => "exit",
    Status => "status"
});

/// 不透明协议标识：非空、无控制字符、不超过 128 字节。
pub fn valid_opaque_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_OPAQUE_ID_BYTES
        && id.trim() == id
        && !id.chars().any(char::is_control)
}

/// 仅当值为 JSON `true` 时视为能力开启；缺失或非布尔一律关闭。
pub fn capability_enabled(meta: &Map<String, Value>, key: &str) -> bool {
    meta.get(key).and_then(Value::as_bool) == Some(true)
}

/// 未声明 `cn.at/device.registry` 时保持单助手，禁止假报多助手在线。
pub fn assistant_cardinality(
    hub_capabilities: Option<&Map<String, Value>>,
) -> AssistantCardinality {
    match hub_capabilities {
        Some(meta) if capability_enabled(meta, CAP_DEVICE_REGISTRY) => {
            AssistantCardinality::DeviceRegistry
        }
        _ => AssistantCardinality::SingleAssistant,
    }
}

/// 维护排空须双方同时声明布尔 `true`。
pub fn maintenance_drain_negotiated(
    client_meta: &Map<String, Value>,
    agent_meta: &Map<String, Value>,
) -> bool {
    capability_enabled(client_meta, CAP_MAINTENANCE_DRAIN)
        && capability_enabled(agent_meta, CAP_MAINTENANCE_DRAIN)
}

pub fn clamp_drain_deadline_ms(deadline_ms: u64) -> u64 {
    deadline_ms.clamp(DRAIN_DEADLINE_MIN_MS, DRAIN_DEADLINE_MAX_MS)
}

/// 添加、恢复、吊销、解绑与维护只接受设备登记凭据。
pub fn credential_may_mutate_registry(kind: RegistryCredentialKind) -> bool {
    matches!(kind, RegistryCredentialKind::DeviceToken)
}

/// 首次登记只允许刚完成绑定且尚未引导过的首个助手令牌。设备令牌不得再造设备。
pub fn credential_may_bootstrap_register(kind: RegistryCredentialKind) -> bool {
    matches!(kind, RegistryCredentialKind::FirstBindAgentToken)
}

/// 签名受众：去掉末尾 `/` 的调用方 `hub_url`。
pub fn canonical_hub_audience(hub_url: &str) -> Result<String, CoreError> {
    let audience = hub_url.trim().trim_end_matches('/');
    ensure_signing_field("hub_url", audience)?;
    Ok(audience.to_string())
}

fn ensure_signing_field(name: &'static str, value: &str) -> Result<(), CoreError> {
    if !valid_opaque_id(value) || value.bytes().any(|b| b == b'\n' || b == b'\r' || b == 0) {
        return Err(CoreError::InvalidSigningField(name));
    }
    Ok(())
}

fn bool_token(value: bool) -> &'static str {
    if value { "true" } else { "false" }
}

/// 首次确认授予的登记范围。网页/小程序流不得借此提升信任等级。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeviceRegistryGrant {
    pub add_assistants: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claimed_assurance_level: Option<String>,
}

impl DeviceRegistryGrant {
    /// 登记授权不改变本机已锁定的信任等级。
    pub fn locked_assurance_level(
        &self,
        locally_locked: AssuranceLevel,
    ) -> Result<AssuranceLevel, CoreError> {
        if self.claimed_assurance_level.as_deref() == Some("aal2_independent")
            && locally_locked == AssuranceLevel::Aal1HubHosted
        {
            return Err(CoreError::Aal1CannotEndorseAal2);
        }
        Ok(locally_locked)
    }

    pub fn valid(&self) -> bool {
        self.claimed_assurance_level
            .as_deref()
            .is_none_or(|level| matches!(level, "aal1_hub_hosted" | "aal2_independent"))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HubCapabilityLimits {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_assistants_per_device: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_devices_per_account: Option<u32>,
}

impl HubCapabilityLimits {
    pub fn valid(&self) -> bool {
        self.max_assistants_per_device.is_none_or(|n| n >= 1)
            && self.max_devices_per_account.is_none_or(|n| n >= 1)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HubCapabilitiesRequest {
    pub protocol: String,
}

impl HubCapabilitiesRequest {
    pub fn valid(&self) -> bool {
        self.protocol == PROTOCOL_VERSION
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HubCapabilitiesResponse {
    pub protocol: String,
    #[serde(default)]
    pub capabilities: Map<String, Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits: Option<HubCapabilityLimits>,
}

impl HubCapabilitiesResponse {
    pub fn valid(&self) -> bool {
        self.protocol == PROTOCOL_VERSION
            && self.limits.as_ref().is_none_or(HubCapabilityLimits::valid)
    }

    pub fn cardinality(&self) -> AssistantCardinality {
        assistant_cardinality(Some(&self.capabilities))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RegistryChallengeRequest {
    pub purpose: ChallengePurpose,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_id: Option<String>,
}

impl RegistryChallengeRequest {
    pub fn valid(&self) -> bool {
        match self.purpose {
            ChallengePurpose::Register => self.device_id.as_deref().is_none_or(valid_opaque_id),
            ChallengePurpose::RecoverDevice => {
                self.device_id.as_deref().is_some_and(valid_opaque_id)
            }
            _ => self.device_id.as_deref().is_some_and(valid_opaque_id),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RegistryChallengeResponse {
    pub challenge: String,
    pub expires_at_ms: u64,
    pub purpose: ChallengePurpose,
}

impl RegistryChallengeResponse {
    pub fn valid(&self) -> bool {
        valid_opaque_id(&self.challenge) && self.expires_at_ms > 0
    }
}

/// 登记把账号、设备、实例与公钥绑在一起。`instanceKey` 与连接用 `instanceId` 分开。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeviceRegisterRequest {
    pub instance_key: String,
    pub idempotency_key: String,
    pub device_signing_pub_key: Ed25519PublicKey,
    pub host_signing_pub_key: Ed25519PublicKey,
    pub ledger_id: String,
    pub instance_id: String,
    pub first_agent_id: String,
    pub grant: DeviceRegistryGrant,
    pub challenge: String,
    pub expires_at_ms: u64,
    pub device_sig_base64: String,
}

impl DeviceRegisterRequest {
    pub fn valid(&self) -> bool {
        [
            &self.instance_key,
            &self.idempotency_key,
            &self.ledger_id,
            &self.instance_id,
            &self.first_agent_id,
            &self.challenge,
        ]
        .into_iter()
        .all(|s| valid_opaque_id(s))
            && self.instance_key != self.instance_id
            && self.grant.valid()
            && self.expires_at_ms > 0
            && Ed25519Signature::from_base64(&self.device_sig_base64).is_ok()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeviceRegisterResponse {
    pub device_id: String,
    pub instance_key: String,
    pub agent_id: String,
    pub grant: DeviceRegistryGrant,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_token: Option<RedactedSecret>,
    pub discovery_url: String,
}

impl DeviceRegisterResponse {
    pub fn valid(&self) -> bool {
        valid_opaque_id(&self.device_id)
            && valid_opaque_id(&self.instance_key)
            && valid_opaque_id(&self.agent_id)
            && self.grant.valid()
            && self
                .device_token
                .as_ref()
                .is_none_or(|token| !token.is_empty())
            && !self.discovery_url.is_empty()
    }

    pub fn issued_device_token(&self) -> bool {
        self.device_token
            .as_ref()
            .is_some_and(|token| !token.is_empty())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeviceAddRequest {
    pub device_id: String,
    pub instance_key: String,
    pub idempotency_key: String,
    pub host_signing_pub_key: Ed25519PublicKey,
    pub ledger_id: String,
    pub instance_id: String,
    pub challenge: String,
    pub expires_at_ms: u64,
    pub device_sig_base64: String,
}

impl DeviceAddRequest {
    pub fn valid(&self) -> bool {
        [
            &self.device_id,
            &self.instance_key,
            &self.idempotency_key,
            &self.ledger_id,
            &self.instance_id,
            &self.challenge,
        ]
        .into_iter()
        .all(|s| valid_opaque_id(s))
            && self.instance_key != self.instance_id
            && self.expires_at_ms > 0
            && Ed25519Signature::from_base64(&self.device_sig_base64).is_ok()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeviceAssistantCredential {
    pub device_id: String,
    pub instance_key: String,
    pub agent_id: String,
    pub agent_token: RedactedSecret,
    pub ledger_id: String,
    pub instance_id: String,
    pub discovery_url: String,
}

impl DeviceAssistantCredential {
    pub fn valid(&self) -> bool {
        [
            &self.device_id,
            &self.instance_key,
            &self.agent_id,
            &self.ledger_id,
            &self.instance_id,
        ]
        .into_iter()
        .all(|s| valid_opaque_id(s))
            && !self.agent_token.is_empty()
            && !self.discovery_url.is_empty()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeviceRecoverRequest {
    pub device_id: String,
    pub instance_key: String,
    pub idempotency_key: String,
    pub host_signing_pub_key: Ed25519PublicKey,
    pub challenge: String,
    pub expires_at_ms: u64,
    pub host_sig_base64: String,
}

impl DeviceRecoverRequest {
    pub fn valid(&self) -> bool {
        [
            &self.device_id,
            &self.instance_key,
            &self.idempotency_key,
            &self.challenge,
        ]
        .into_iter()
        .all(|s| valid_opaque_id(s))
            && self.expires_at_ms > 0
            && Ed25519Signature::from_base64(&self.host_sig_base64).is_ok()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeviceRevokeRequest {
    pub device_id: String,
    pub agent_id: String,
    pub challenge: String,
    pub expires_at_ms: u64,
    pub device_sig_base64: String,
}

impl DeviceRevokeRequest {
    pub fn valid(&self) -> bool {
        [&self.device_id, &self.agent_id, &self.challenge]
            .into_iter()
            .all(|s| valid_opaque_id(s))
            && self.expires_at_ms > 0
            && Ed25519Signature::from_base64(&self.device_sig_base64).is_ok()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeviceRevokeResponse {
    pub device_id: String,
    pub agent_id: String,
    pub revoked: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeviceUnbindRequest {
    pub device_id: String,
    pub challenge: String,
    pub expires_at_ms: u64,
    pub device_sig_base64: String,
}

impl DeviceUnbindRequest {
    pub fn valid(&self) -> bool {
        valid_opaque_id(&self.device_id)
            && valid_opaque_id(&self.challenge)
            && self.expires_at_ms > 0
            && Ed25519Signature::from_base64(&self.device_sig_base64).is_ok()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeviceUnbindResponse {
    pub device_id: String,
    pub unbound: bool,
    pub registration_blocked: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeviceStatusRequest {
    pub device_id: String,
}

impl DeviceStatusRequest {
    pub fn valid(&self) -> bool {
        valid_opaque_id(&self.device_id)
    }
}

/// 本机丢失 `deviceToken` 时，凭已登记设备私钥换发新令牌。旧 hash 立即作废。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeviceRecoverTokenRequest {
    pub device_id: String,
    pub challenge: String,
    pub expires_at_ms: u64,
    pub device_sig_base64: String,
}

impl DeviceRecoverTokenRequest {
    pub fn valid(&self) -> bool {
        valid_opaque_id(&self.device_id)
            && valid_opaque_id(&self.challenge)
            && self.expires_at_ms > 0
            && Ed25519Signature::from_base64(&self.device_sig_base64).is_ok()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeviceRecoverTokenResponse {
    pub device_id: String,
    pub device_token: RedactedSecret,
}

impl DeviceRecoverTokenResponse {
    pub fn valid(&self) -> bool {
        valid_opaque_id(&self.device_id) && !self.device_token.is_empty()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeviceAssistantStatus {
    pub instance_key: String,
    pub agent_id: String,
    pub revoked: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeviceStatusResponse {
    pub device_id: String,
    pub grant: DeviceRegistryGrant,
    pub assistants: Vec<DeviceAssistantStatus>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeviceMaintenanceRequest {
    pub device_id: String,
    pub action: MaintenanceAction,
    pub drain_id: String,
    pub generation: u64,
    pub deadline_ms: u64,
    pub challenge: String,
    pub expires_at_ms: u64,
    pub device_sig_base64: String,
}

impl DeviceMaintenanceRequest {
    pub fn valid(&self) -> bool {
        valid_opaque_id(&self.device_id)
            && valid_opaque_id(&self.drain_id)
            && valid_opaque_id(&self.challenge)
            && self.generation >= 1
            && clamp_drain_deadline_ms(self.deadline_ms) == self.deadline_ms
            && self.expires_at_ms > 0
            && Ed25519Signature::from_base64(&self.device_sig_base64).is_ok()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LifecycleDrainParams {
    pub drain_id: String,
    pub generation: u64,
    pub deadline_ms: u64,
    pub reason: String,
}

impl LifecycleDrainParams {
    pub fn valid(&self) -> bool {
        valid_opaque_id(&self.drain_id)
            && self.generation >= 1
            && clamp_drain_deadline_ms(self.deadline_ms) == self.deadline_ms
            && valid_opaque_id(&self.reason)
    }

    pub fn method() -> &'static str {
        METHOD_LIFECYCLE_DRAIN
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LifecycleDrainResult {
    pub drain_id: String,
    pub generation: u64,
    pub state: DrainState,
    pub in_flight_deliveries: u32,
}

impl LifecycleDrainResult {
    pub fn valid_for(&self, req: &LifecycleDrainParams) -> bool {
        req.valid() && self.drain_id == req.drain_id && self.generation == req.generation
    }
}

/// 旧代次不得解除新代次维护。
pub fn drain_generation_accepts(active_generation: u64, request_generation: u64) -> bool {
    request_generation >= active_generation && request_generation >= 1
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RegistryErrorBody {
    pub error: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<u64>,
}

pub fn known_registry_error(code: &str) -> bool {
    matches!(
        code,
        "capability_absent"
            | "invalid_request"
            | "unauthorized"
            | "token_revoked"
            | "device_token_revoked"
            | "agent_token_cannot_register"
            | "grant_scope_denied"
            | "challenge_expired"
            | "challenge_replayed"
            | "instance_key_conflict"
            | "idempotency_mismatch"
            | "device_unbinding"
            | "device_unbound"
            | "instance_revoked"
            | "quota_exceeded"
            | "rate_limited"
            | "drain_unsupported"
            | "stale_drain_generation"
            | "bootstrap_required"
    )
}

fn audience_purpose(hub_url: &str, purpose: &str) -> Result<(String, String), CoreError> {
    Ok((canonical_hub_audience(hub_url)?, purpose.to_string()))
}

/// `ATLINK-DEVICE-REGISTER-V0` 规范原文。不改写既有绑定确认原文。
pub fn device_register_payload(
    req: &DeviceRegisterRequest,
    hub_url: &str,
) -> Result<Vec<u8>, CoreError> {
    ensure_signing_field("instance_key", &req.instance_key)?;
    ensure_signing_field("idempotency_key", &req.idempotency_key)?;
    ensure_signing_field("ledger_id", &req.ledger_id)?;
    ensure_signing_field("instance_id", &req.instance_id)?;
    ensure_signing_field("first_agent_id", &req.first_agent_id)?;
    ensure_signing_field("challenge", &req.challenge)?;
    let (audience, purpose) = audience_purpose(hub_url, ChallengePurpose::Register.as_str())?;
    Ok(format!(
        "ATLINK-DEVICE-REGISTER-V0\n{audience}\n{purpose}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}",
        req.device_signing_pub_key.to_hex_lower(),
        req.first_agent_id,
        req.instance_key,
        req.idempotency_key,
        req.host_signing_pub_key.to_hex_lower(),
        req.ledger_id,
        req.instance_id,
        req.challenge,
        req.expires_at_ms,
        bool_token(req.grant.add_assistants)
    )
    .into_bytes())
}

pub fn device_add_payload(req: &DeviceAddRequest, hub_url: &str) -> Result<Vec<u8>, CoreError> {
    ensure_signing_field("device_id", &req.device_id)?;
    ensure_signing_field("instance_key", &req.instance_key)?;
    ensure_signing_field("idempotency_key", &req.idempotency_key)?;
    ensure_signing_field("ledger_id", &req.ledger_id)?;
    ensure_signing_field("instance_id", &req.instance_id)?;
    ensure_signing_field("challenge", &req.challenge)?;
    let (audience, purpose) = audience_purpose(hub_url, ChallengePurpose::Add.as_str())?;
    Ok(format!(
        "ATLINK-DEVICE-ADD-V0\n{audience}\n{purpose}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}",
        req.device_id,
        req.instance_key,
        req.idempotency_key,
        req.host_signing_pub_key.to_hex_lower(),
        req.ledger_id,
        req.instance_id,
        req.challenge,
        req.expires_at_ms
    )
    .into_bytes())
}

pub fn device_recover_payload(
    req: &DeviceRecoverRequest,
    hub_url: &str,
) -> Result<Vec<u8>, CoreError> {
    ensure_signing_field("device_id", &req.device_id)?;
    ensure_signing_field("instance_key", &req.instance_key)?;
    ensure_signing_field("idempotency_key", &req.idempotency_key)?;
    ensure_signing_field("challenge", &req.challenge)?;
    let (audience, purpose) = audience_purpose(hub_url, ChallengePurpose::Recover.as_str())?;
    Ok(format!(
        "ATLINK-DEVICE-RECOVER-V0\n{audience}\n{purpose}\n{}\n{}\n{}\n{}\n{}\n{}",
        req.device_id,
        req.instance_key,
        req.idempotency_key,
        req.host_signing_pub_key.to_hex_lower(),
        req.challenge,
        req.expires_at_ms
    )
    .into_bytes())
}

pub fn device_recover_token_payload(
    req: &DeviceRecoverTokenRequest,
    hub_url: &str,
) -> Result<Vec<u8>, CoreError> {
    ensure_signing_field("device_id", &req.device_id)?;
    ensure_signing_field("challenge", &req.challenge)?;
    let (audience, purpose) = audience_purpose(hub_url, ChallengePurpose::RecoverDevice.as_str())?;
    Ok(format!(
        "ATLINK-DEVICE-RECOVER-TOKEN-V0\n{audience}\n{purpose}\n{}\n{}\n{}",
        req.device_id, req.challenge, req.expires_at_ms
    )
    .into_bytes())
}

pub fn device_revoke_payload(
    req: &DeviceRevokeRequest,
    hub_url: &str,
) -> Result<Vec<u8>, CoreError> {
    ensure_signing_field("device_id", &req.device_id)?;
    ensure_signing_field("agent_id", &req.agent_id)?;
    ensure_signing_field("challenge", &req.challenge)?;
    let (audience, purpose) = audience_purpose(hub_url, ChallengePurpose::Revoke.as_str())?;
    Ok(format!(
        "ATLINK-DEVICE-REVOKE-V0\n{audience}\n{purpose}\n{}\n{}\n{}\n{}",
        req.device_id, req.agent_id, req.challenge, req.expires_at_ms
    )
    .into_bytes())
}

pub fn device_unbind_payload(
    req: &DeviceUnbindRequest,
    hub_url: &str,
) -> Result<Vec<u8>, CoreError> {
    ensure_signing_field("device_id", &req.device_id)?;
    ensure_signing_field("challenge", &req.challenge)?;
    let (audience, purpose) = audience_purpose(hub_url, ChallengePurpose::Unbind.as_str())?;
    Ok(format!(
        "ATLINK-DEVICE-UNBIND-V0\n{audience}\n{purpose}\n{}\n{}\n{}",
        req.device_id, req.challenge, req.expires_at_ms
    )
    .into_bytes())
}

pub fn device_maintenance_payload(
    req: &DeviceMaintenanceRequest,
    hub_url: &str,
) -> Result<Vec<u8>, CoreError> {
    ensure_signing_field("device_id", &req.device_id)?;
    ensure_signing_field("drain_id", &req.drain_id)?;
    ensure_signing_field("challenge", &req.challenge)?;
    let (audience, purpose) = audience_purpose(hub_url, ChallengePurpose::Maintenance.as_str())?;
    Ok(format!(
        "ATLINK-DEVICE-MAINTENANCE-V0\n{audience}\n{purpose}\n{}\n{}\n{}\n{}\n{}\n{}\n{}",
        req.device_id,
        req.action.as_str(),
        req.drain_id,
        req.generation,
        req.deadline_ms,
        req.challenge,
        req.expires_at_ms
    )
    .into_bytes())
}

pub fn verify_device_signature(
    pub_key: &Ed25519PublicKey,
    payload: &[u8],
    sig_base64: &str,
) -> Result<(), CoreError> {
    let sig = Ed25519Signature::from_base64(sig_base64)?;
    verify_ed25519(pub_key, payload, &sig)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::Ed25519KeyPair;
    use serde_json::json;

    fn sample_grant(add: bool) -> DeviceRegistryGrant {
        DeviceRegistryGrant {
            add_assistants: add,
            claimed_assurance_level: None,
        }
    }

    #[test]
    fn missing_or_non_boolean_capability_means_single_assistant() {
        assert_eq!(
            assistant_cardinality(None),
            AssistantCardinality::SingleAssistant
        );
        assert_eq!(
            assistant_cardinality(Some(&Map::new())),
            AssistantCardinality::SingleAssistant
        );
        let mut meta = Map::new();
        meta.insert(CAP_DEVICE_REGISTRY.into(), json!("true"));
        assert_eq!(
            assistant_cardinality(Some(&meta)),
            AssistantCardinality::SingleAssistant
        );
        meta.insert(CAP_DEVICE_REGISTRY.into(), json!(true));
        assert_eq!(
            assistant_cardinality(Some(&meta)),
            AssistantCardinality::DeviceRegistry
        );
        let mut client = Map::new();
        let mut agent = Map::new();
        assert!(!maintenance_drain_negotiated(&client, &agent));
        client.insert(CAP_MAINTENANCE_DRAIN.into(), json!(true));
        assert!(!maintenance_drain_negotiated(&client, &agent));
        agent.insert(CAP_MAINTENANCE_DRAIN.into(), json!(true));
        assert!(maintenance_drain_negotiated(&client, &agent));
    }

    #[test]
    fn assistant_tokens_cannot_mint_siblings_or_raise_aal() {
        assert!(credential_may_bootstrap_register(
            RegistryCredentialKind::FirstBindAgentToken
        ));
        assert!(!credential_may_bootstrap_register(
            RegistryCredentialKind::DeviceToken
        ));
        assert!(!credential_may_mutate_registry(
            RegistryCredentialKind::FirstBindAgentToken
        ));
        assert!(!credential_may_mutate_registry(
            RegistryCredentialKind::AssistantAgentToken
        ));
        assert!(credential_may_mutate_registry(
            RegistryCredentialKind::DeviceToken
        ));
        let grant = DeviceRegistryGrant {
            add_assistants: true,
            claimed_assurance_level: Some("aal2_independent".into()),
        };
        assert_eq!(
            grant.locked_assurance_level(AssuranceLevel::Aal1HubHosted),
            Err(CoreError::Aal1CannotEndorseAal2)
        );
        assert_eq!(
            sample_grant(true).locked_assurance_level(AssuranceLevel::Aal1HubHosted),
            Ok(AssuranceLevel::Aal1HubHosted)
        );
    }

    #[test]
    fn closed_schema_rejects_unknown_fields_like_other_extensions() {
        let mut v = json!({
            "deviceId": "dev-1",
            "instanceKey": "inst-key-0001",
            "idempotencyKey": "idem-0001",
            "hostSigningPubKey": "d04ab232742bb4ab3a1368bd4615e4e6d0224ab71a016baf8520a332c9778737",
            "ledgerId": "ledger-0001",
            "instanceId": "instance-0001",
            "challenge": "challenge-0001",
            "expiresAtMs": 1_800_000_000_000u64,
            "deviceSigBase64": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=="
        });
        assert!(serde_json::from_value::<DeviceAddRequest>(v.clone()).is_ok());
        v["vendor"] = json!("nope");
        assert!(serde_json::from_value::<DeviceAddRequest>(v).is_err());
    }

    #[test]
    fn drain_deadline_is_clamped_and_stale_generation_rejected() {
        assert_eq!(clamp_drain_deadline_ms(1), DRAIN_DEADLINE_MIN_MS);
        assert_eq!(clamp_drain_deadline_ms(999_999), DRAIN_DEADLINE_MAX_MS);
        assert!(drain_generation_accepts(2, 2));
        assert!(!drain_generation_accepts(3, 2));
        let req = LifecycleDrainParams {
            drain_id: "drain-1".into(),
            generation: 2,
            deadline_ms: DRAIN_DEADLINE_DEFAULT_MS,
            reason: "upgrade".into(),
        };
        assert!(req.valid());
        assert_eq!(LifecycleDrainParams::method(), METHOD_LIFECYCLE_DRAIN);
    }

    #[test]
    fn register_and_add_signatures_bind_device_instance_and_keys() {
        let device = Ed25519KeyPair::from_seed(&[0x51; 32]).unwrap();
        let host = Ed25519KeyPair::from_seed(&[0x11; 32]).unwrap();
        let mut req = DeviceRegisterRequest {
            instance_key: "inst-key-0001".into(),
            idempotency_key: "idem-reg-0001".into(),
            device_signing_pub_key: device.public_key(),
            host_signing_pub_key: host.public_key(),
            ledger_id: "ledger-0001".into(),
            instance_id: "instance-0001".into(),
            first_agent_id: "ag-1".into(),
            grant: sample_grant(true),
            challenge: "challenge-0001".into(),
            expires_at_ms: 1_800_000_060_000,
            device_sig_base64: String::new(),
        };
        let hub = "https://hub.example";
        let payload = device_register_payload(&req, hub).unwrap();
        req.device_sig_base64 = device.sign(&payload).to_base64();
        assert!(req.valid());
        verify_device_signature(&device.public_key(), &payload, &req.device_sig_base64).unwrap();
        assert!(
            verify_device_signature(
                &device.public_key(),
                &device_register_payload(&req, "https://other.example").unwrap(),
                &req.device_sig_base64
            )
            .is_err()
        );
        req.grant.add_assistants = false;
        assert!(
            verify_device_signature(
                &device.public_key(),
                &device_register_payload(&req, hub).unwrap(),
                &req.device_sig_base64
            )
            .is_err()
        );
    }

    fn load_vectors() -> serde_json::Value {
        let raw = include_str!("../../../../spec/vectors/device_registry_v0.json");
        assert!(
            !raw.as_bytes().contains(&b'\r'),
            "device_registry_v0.json 必须是 LF"
        );
        serde_json::from_str(raw).unwrap()
    }

    #[test]
    fn vectors_missing_capability_means_single_assistant() {
        let v = load_vectors();
        assert_eq!(v["capability"], CAP_DEVICE_REGISTRY);
        assert_eq!(v["maintenanceCapability"], CAP_MAINTENANCE_DRAIN);
        assert_eq!(v["protocol"], PROTOCOL_VERSION);
        for case in v["compatibility"].as_array().unwrap() {
            let caps = case["hubCapabilities"].as_object().cloned();
            let mode = assistant_cardinality(caps.as_ref());
            match case["expectedMode"].as_str().unwrap() {
                "single_assistant" => assert_eq!(mode, AssistantCardinality::SingleAssistant),
                "device_registry" => assert_eq!(mode, AssistantCardinality::DeviceRegistry),
                other => panic!("unknown mode {other}"),
            }
        }
        let present: HubCapabilitiesResponse =
            serde_json::from_value(v["capabilities"]["present"]["response"].clone()).unwrap();
        assert!(present.valid());
        assert_eq!(present.cardinality(), AssistantCardinality::DeviceRegistry);
        let absent: HubCapabilitiesResponse =
            serde_json::from_value(v["capabilities"]["absent"]["response"].clone()).unwrap();
        assert_eq!(absent.cardinality(), AssistantCardinality::SingleAssistant);
    }

    #[test]
    fn vectors_register_add_recover_keep_one_identity() {
        let v = load_vectors();
        let register: DeviceRegisterRequest =
            serde_json::from_value(v["register"]["request"].clone()).unwrap();
        assert!(register.valid());
        let hub = v["hubUrl"].as_str().unwrap();
        let payload = device_register_payload(&register, hub).unwrap();
        assert_eq!(
            String::from_utf8(payload.clone()).unwrap(),
            v["signatures"]["register"]["canonical"]
        );
        verify_device_signature(
            &register.device_signing_pub_key,
            &payload,
            &register.device_sig_base64,
        )
        .unwrap();
        let register_resp: DeviceRegisterResponse =
            serde_json::from_value(v["register"]["response"].clone()).unwrap();
        assert!(register_resp.valid());
        assert!(register_resp.grant.add_assistants);

        let add: DeviceAddRequest = serde_json::from_value(v["add"]["request"].clone()).unwrap();
        assert!(add.valid());
        verify_device_signature(
            &register.device_signing_pub_key,
            &device_add_payload(&add, hub).unwrap(),
            &add.device_sig_base64,
        )
        .unwrap();
        let add_resp: DeviceAssistantCredential =
            serde_json::from_value(v["add"]["response"].clone()).unwrap();
        assert!(add_resp.valid());
        assert_ne!(add_resp.agent_id, register_resp.agent_id);

        let recover: DeviceRecoverRequest =
            serde_json::from_value(v["recover"]["request"].clone()).unwrap();
        assert!(recover.valid());
        verify_device_signature(
            &recover.host_signing_pub_key,
            &device_recover_payload(&recover, hub).unwrap(),
            &recover.host_sig_base64,
        )
        .unwrap();
        let recover_resp: DeviceAssistantCredential =
            serde_json::from_value(v["recover"]["response"].clone()).unwrap();
        assert_eq!(recover_resp.agent_id, add_resp.agent_id);
        assert_eq!(recover_resp.instance_key, add.instance_key);
    }

    #[test]
    fn vectors_revoke_unbind_and_drain_signatures() {
        let v = load_vectors();
        let hub = v["hubUrl"].as_str().unwrap();
        let device_pub =
            Ed25519PublicKey::from_hex(v["keys"]["devicePubKey"].as_str().unwrap()).unwrap();
        let revoke: DeviceRevokeRequest =
            serde_json::from_value(v["revoke"]["request"].clone()).unwrap();
        assert!(revoke.valid());
        verify_device_signature(
            &device_pub,
            &device_revoke_payload(&revoke, hub).unwrap(),
            &revoke.device_sig_base64,
        )
        .unwrap();
        let unbind: DeviceUnbindRequest =
            serde_json::from_value(v["unbind"]["request"].clone()).unwrap();
        assert!(unbind.valid());
        verify_device_signature(
            &device_pub,
            &device_unbind_payload(&unbind, hub).unwrap(),
            &unbind.device_sig_base64,
        )
        .unwrap();
        let maint: DeviceMaintenanceRequest =
            serde_json::from_value(v["maintenance"]["request"].clone()).unwrap();
        assert!(maint.valid());
        verify_device_signature(
            &device_pub,
            &device_maintenance_payload(&maint, hub).unwrap(),
            &maint.device_sig_base64,
        )
        .unwrap();
        let drain: LifecycleDrainParams =
            serde_json::from_value(v["drain"]["request"]["params"].clone()).unwrap();
        assert!(drain.valid());
        let drain_result: LifecycleDrainResult =
            serde_json::from_value(v["drain"]["response"]["result"].clone()).unwrap();
        assert!(drain_result.valid_for(&drain));
        assert_eq!(v["drain"]["request"]["method"], METHOD_LIFECYCLE_DRAIN);
    }

    #[test]
    fn vectors_reject_unknown_fields_and_known_errors() {
        let v = load_vectors();
        for item in v["rejectUnknownFields"].as_array().unwrap() {
            let kind = item["type"].as_str().unwrap();
            let input = item["input"].clone();
            let rejected = match kind {
                "addRequest" => serde_json::from_value::<DeviceAddRequest>(input).is_err(),
                "registerRequest" => {
                    serde_json::from_value::<DeviceRegisterRequest>(input).is_err()
                }
                "grant" => serde_json::from_value::<DeviceRegistryGrant>(input).is_err(),
                "drain" => serde_json::from_value::<LifecycleDrainParams>(input).is_err(),
                other => panic!("unknown reject type {other}"),
            };
            assert!(rejected, "应拒绝未知字段：{kind}");
        }
        for err in v["errors"].as_array().unwrap() {
            let body: RegistryErrorBody = serde_json::from_value(err.clone()).unwrap();
            assert!(known_registry_error(&body.error));
        }
    }
}
