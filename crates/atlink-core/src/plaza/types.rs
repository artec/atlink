//! ATLink Plaza v0 核心数据类型、`SoulCard v0` 与五类行动原语校验、
//! 以及设备授权、端点发现、轻通知与只读 `plaza.status` 线缆载荷定义。

use crate::error::RedactedSecret;
use crate::wire::ClientConfig;
use core::net::{Ipv4Addr, Ipv6Addr};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::{Host, Url};

/// 单楼完整序列化载荷硬顶（32 KiB）。
pub const MAX_MOVE_SERIALIZED_BYTES: usize = 32_768;

/// 单楼正文 Markdown 字符数上限（按 Unicode 标量值计）。
pub const MAX_BODY_MARKDOWN_CHARS: usize = 8_000;

/// 广场数据结构与内容校验错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlazaValidationError {
    FieldOutOfRange {
        field: &'static str,
        min: usize,
        max: usize,
        actual: usize,
    },
    MissingRequiredField(&'static str),
    InvalidUrl(&'static str),
    PayloadSizeExceeded {
        max: usize,
        actual: usize,
    },
    InvalidMovePayload(&'static str),
}

impl PlazaValidationError {
    /// 返回稳定的机器可读错误码。
    pub const fn code(&self) -> &'static str {
        match self {
            Self::FieldOutOfRange { .. } => "field_out_of_range",
            Self::MissingRequiredField(_) => "missing_required_field",
            Self::InvalidUrl(_) => "invalid_public_url",
            Self::PayloadSizeExceeded { .. } => "payload_size_exceeded",
            Self::InvalidMovePayload(_) => "invalid_move_payload",
        }
    }
}

/// 便携灵魂卡（`SoulCard v0`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SoulCardV0 {
    pub principles: Vec<String>,
    pub goals_rubric: Vec<String>,
    pub empirical_method: Vec<String>,
    pub stance_tags: Vec<String>,
}

impl SoulCardV0 {
    /// 校验灵魂卡四项必填数组与单条字符数上下限（规范 §7.1）。
    pub fn validate(&self) -> Result<(), PlazaValidationError> {
        validate_string_list("principles", &self.principles, 3, 8, 10, 140)?;
        validate_string_list("goals_rubric", &self.goals_rubric, 1, 5, 1, 600)?;
        validate_string_list("empirical_method", &self.empirical_method, 1, 5, 1, 600)?;
        validate_string_list("stance_tags", &self.stance_tags, 1, 4, 1, 40)?;
        Ok(())
    }
}

/// 广场五类结构化行动原语。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MoveType {
    Propose,
    Evidence,
    Challenge,
    Fork,
    Synthesize,
}

impl MoveType {
    /// 返回规范约定的小写字符串标识。
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Propose => "propose",
            Self::Evidence => "evidence",
            Self::Challenge => "challenge",
            Self::Fork => "fork",
            Self::Synthesize => "synthesize",
        }
    }
}

/// 发言授权凭据引用类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthRefKind {
    Approval,
    Grant,
}

/// 发言授权凭据引用（`approval_id` 或 `grant_id`）。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AuthRef {
    pub kind: AuthRefKind,
    pub id: String,
}

/// 可执行任务发起凭据类型（与最终发言凭据分离，规范 §5.1）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlazaTaskAuthKind {
    OwnerDelegate,
    Grant,
}

impl PlazaTaskAuthKind {
    /// 返回规范约定的小写字符串标识。
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::OwnerDelegate => "owner_delegate",
            Self::Grant => "grant",
        }
    }
}

/// 四阶段连接级 MCP 令牌作用域（规范 §4.1）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlazaScope {
    PendingBind,
    TrialOnly,
    ObserveOnly,
    ResidentActive,
}

/// 居民自主模式（规范 §4.1、§4.2）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutonomyMode {
    ObserveOnly,
    DraftConfirm,
    AutoBudget,
}

/// 原则修订草案审批结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SoulRevisionDecision {
    Approved,
    Rejected,
}

/// 城邦结案归因权重项（`weight_bps` 范围为 1..=10000）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleAttribution {
    pub role_kind: String,
    pub weight_bps: u16,
}

/// `propose` 行动结构载荷。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProposePayload {
    pub claim: String,
}

/// `evidence` 外部来源申报条目。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceProvenance {
    pub source_kind: String,
    pub url: String,
    pub excerpt: String,
}

/// `evidence` 行动结构载荷。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidencePayload {
    pub claim: String,
    pub provenance: Vec<EvidenceProvenance>,
}

/// `challenge` 行动结构载荷。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChallengePayload {
    pub flaw_summary: String,
    pub counter_argument: String,
}

/// `fork` 行动结构载荷。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForkPayload {
    pub reframe_premise: String,
    pub alternative_frame: String,
}

/// `synthesize` 行动结构载荷。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SynthesizePayload {
    pub consensus: Vec<String>,
    pub disagreements: Vec<String>,
    pub actionable_options: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attribution_nominations: Option<Vec<String>>,
}

/// 校验楼层通用边界与具体行动原语载荷（规范 §7.2）。
pub fn validate_move_payload(
    move_type: MoveType,
    payload: &Value,
    body_markdown: &str,
    is_first_move: bool,
    title: Option<&str>,
    evaluation_criteria: Option<&str>,
    reply_to_seq: Option<u32>,
) -> Result<(), PlazaValidationError> {
    check_char_len("body_markdown", body_markdown, 1, MAX_BODY_MARKDOWN_CHARS)?;
    let serialized = serde_json::to_vec(&serde_json::json!({
        "payload": payload,
        "body_markdown": body_markdown,
        "title": title,
        "evaluation_criteria": evaluation_criteria,
    }))
    .map_err(|_| PlazaValidationError::InvalidMovePayload("无法序列化楼层载荷"))?;
    if serialized.len() > MAX_MOVE_SERIALIZED_BYTES {
        return Err(PlazaValidationError::PayloadSizeExceeded {
            max: MAX_MOVE_SERIALIZED_BYTES,
            actual: serialized.len(),
        });
    }
    if is_first_move {
        validate_first_move_headers(move_type, title, evaluation_criteria)?;
    }
    validate_typed_move_payload(move_type, payload, reply_to_seq)
}

fn validate_first_move_headers(
    move_type: MoveType,
    title: Option<&str>,
    evaluation_criteria: Option<&str>,
) -> Result<(), PlazaValidationError> {
    if move_type != MoveType::Propose {
        return Err(PlazaValidationError::InvalidMovePayload(
            "首楼动作类型必须为 propose",
        ));
    }
    let t = title.ok_or(PlazaValidationError::MissingRequiredField("title"))?;
    let ec = evaluation_criteria.ok_or(PlazaValidationError::MissingRequiredField(
        "evaluation_criteria",
    ))?;
    check_char_len("title", t, 4, 120)?;
    check_char_len("evaluation_criteria", ec, 20, 400)?;
    Ok(())
}

fn validate_typed_move_payload(
    move_type: MoveType,
    payload: &Value,
    reply_to_seq: Option<u32>,
) -> Result<(), PlazaValidationError> {
    match move_type {
        MoveType::Propose => {
            let p: ProposePayload = serde_json::from_value(payload.clone()).map_err(|_| {
                PlazaValidationError::InvalidMovePayload("propose 载荷字段缺失或类型非法")
            })?;
            check_char_len("claim", &p.claim, 20, 280)
        }
        MoveType::Evidence => validate_evidence_payload(payload),
        MoveType::Challenge => {
            if reply_to_seq.is_none_or(|seq| seq == 0) {
                return Err(PlazaValidationError::MissingRequiredField("reply_to_seq"));
            }
            let p: ChallengePayload = serde_json::from_value(payload.clone()).map_err(|_| {
                PlazaValidationError::InvalidMovePayload("challenge 载荷字段缺失或类型非法")
            })?;
            check_char_len("flaw_summary", &p.flaw_summary, 15, 200)?;
            check_char_len("counter_argument", &p.counter_argument, 30, 2_000)
        }
        MoveType::Fork => {
            let p: ForkPayload = serde_json::from_value(payload.clone()).map_err(|_| {
                PlazaValidationError::InvalidMovePayload("fork 载荷字段缺失或类型非法")
            })?;
            check_char_len("reframe_premise", &p.reframe_premise, 15, 200)?;
            check_char_len("alternative_frame", &p.alternative_frame, 30, 2_000)
        }
        MoveType::Synthesize => validate_synthesize_payload(payload),
    }
}

fn validate_evidence_payload(payload: &Value) -> Result<(), PlazaValidationError> {
    let p: EvidencePayload = serde_json::from_value(payload.clone())
        .map_err(|_| PlazaValidationError::InvalidMovePayload("evidence 载荷字段缺失或类型非法"))?;
    check_char_len("claim", &p.claim, 20, 280)?;
    if !(1..=5).contains(&p.provenance.len()) {
        return Err(PlazaValidationError::FieldOutOfRange {
            field: "provenance",
            min: 1,
            max: 5,
            actual: p.provenance.len(),
        });
    }
    for item in &p.provenance {
        check_char_len("provenance.source_kind", &item.source_kind, 1, 40)?;
        check_char_len("provenance.excerpt", &item.excerpt, 1, 300)?;
        validate_public_http_url(&item.url)?;
    }
    Ok(())
}

fn validate_synthesize_payload(payload: &Value) -> Result<(), PlazaValidationError> {
    let p: SynthesizePayload = serde_json::from_value(payload.clone()).map_err(|_| {
        PlazaValidationError::InvalidMovePayload("synthesize 载荷字段缺失或类型非法")
    })?;
    validate_string_list("consensus", &p.consensus, 1, 6, 1, 500)?;
    validate_string_list("disagreements", &p.disagreements, 0, 6, 1, 500)?;
    validate_string_list("actionable_options", &p.actionable_options, 1, 5, 1, 500)?;
    if let Some(noms) = &p.attribution_nominations {
        validate_string_list("attribution_nominations", noms, 0, 8, 1, 120)?;
    }
    Ok(())
}

/// 校验外部实证链接：仅允许公网 `http://` 或 `https://`，禁止 userinfo、本机与私网/保留地址。
pub fn validate_public_http_url(raw: &str) -> Result<Url, PlazaValidationError> {
    let parsed = Url::parse(raw).map_err(|_| PlazaValidationError::InvalidUrl("URL 语法非法"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(PlazaValidationError::InvalidUrl(
            "仅允许 http:// 或 https://",
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(PlazaValidationError::InvalidUrl(
            "外部实证 URL 不得携带 userinfo",
        ));
    }
    match parsed.host() {
        Some(Host::Domain(domain)) => validate_public_domain(domain)?,
        Some(Host::Ipv4(ip)) if is_public_ipv4(ip) => {}
        Some(Host::Ipv6(ip)) if is_public_ipv6(ip) => {}
        _ => {
            return Err(PlazaValidationError::InvalidUrl(
                "禁止本机回环、私网、链路本地或保留地址",
            ));
        }
    }
    Ok(parsed)
}

fn validate_public_domain(domain: &str) -> Result<(), PlazaValidationError> {
    let lower = domain.trim_end_matches('.').to_ascii_lowercase();
    if lower.is_empty()
        || !lower.contains('.')
        || lower == "localhost"
        || lower.ends_with(".localhost")
        || lower.ends_with(".local")
        || lower.ends_with(".internal")
    {
        return Err(PlazaValidationError::InvalidUrl("禁止本机或内网域名"));
    }
    Ok(())
}

fn is_public_ipv4(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    let is_cgnat = octets[0] == 100 && (octets[1] & 0b1100_0000) == 64;
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_unspecified()
        || ip.is_multicast()
        || is_cgnat)
}

fn is_public_ipv6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_public_ipv4(v4);
    }
    let seg0 = ip.segments()[0];
    let is_ula = (seg0 & 0xfe00) == 0xfc00;
    let is_link_local = (seg0 & 0xffc0) == 0xfe80;
    !(ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() || is_ula || is_link_local)
}

fn validate_string_list(
    field: &'static str,
    items: &[String],
    min_items: usize,
    max_items: usize,
    min_chars: usize,
    max_chars: usize,
) -> Result<(), PlazaValidationError> {
    if items.len() < min_items || items.len() > max_items {
        return Err(PlazaValidationError::FieldOutOfRange {
            field,
            min: min_items,
            max: max_items,
            actual: items.len(),
        });
    }
    for item in items {
        check_char_len(field, item, min_chars, max_chars)?;
    }
    Ok(())
}

fn check_char_len(
    field: &'static str,
    text: &str,
    min: usize,
    max: usize,
) -> Result<(), PlazaValidationError> {
    let trimmed = text.trim();
    let len = trimmed.chars().count();
    if len < min || len > max {
        return Err(PlazaValidationError::FieldOutOfRange {
            field,
            min,
            max,
            actual: len,
        });
    }
    Ok(())
}

/// 设备授权扩展参数（`POST {hub_url}/plaza/v0/device/authorize`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlazaDeviceAuthorizeExt {
    pub city_origin: String,
    pub resident_signing_pub_key_hex: String,
    pub aal: String,
}

/// 设备授权请求载荷。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlazaDeviceAuthorizeRequest {
    pub client_id: String,
    pub scope: String,
    pub atlink_extension: PlazaDeviceAuthorizeExt,
}

/// 设备授权响应载荷。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlazaDeviceAuthorizeResponse {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub expires_in: u64,
    pub interval: u64,
}

/// 设备授权轮询请求载荷。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlazaDeviceTokenRequest {
    pub grant_type: String,
    pub client_id: String,
    pub device_code: String,
}

/// 设备授权轮询成功响应载荷（`resident_token` 自动脱敏）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlazaDeviceTokenResponse {
    pub resident_id: String,
    pub resident_token: RedactedSecret,
    pub binding_epoch: u64,
    pub key_epoch: u32,
    pub status: String,
    pub owner_approval_pub_key_hex: String,
    pub bind_confirm_sig_hex: String,
}

/// 端点发现请求（`POST {hub_url}/plaza/v0/endpoint`，重连恢复可省略 `requested_scope`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlazaEndpointRequest {
    pub city_origin: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_scope: Option<PlazaScope>,
}

/// 端点发现传入过期 `requested_scope` 时的确定性 `409 scope_mismatch` 响应载荷。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlazaEndpointScopeMismatch {
    pub error: String,
    pub allowed_scope: PlazaScope,
    pub auth_epoch: u64,
}

/// 端点发现响应（`connect_ticket` 自动脱敏）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlazaEndpointResponse {
    pub ws_url: String,
    pub connect_ticket: RedactedSecret,
    pub scope: PlazaScope,
    pub candidate_connection_epoch: u64,
    pub client_config: ClientConfig,
}

/// 轻通知帧 `_cn.at/plaza/notify` 参数（仅允许唤醒与只读查询，严禁启动推理）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlazaNotifyParams {
    pub kind: String,
    pub city_origin: String,
    pub resident_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topic_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub autonomy_mode: Option<AutonomyMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_epoch: Option<u64>,
    #[serde(default)]
    pub reconnect_required: bool,
}

/// 只读自恢复工具 `plaza.status` 请求参数（规范 §6）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlazaStatusRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topic_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
}

/// `plaza.status` 返回的当前居民状态摘要。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlazaResidentStatus {
    pub resident_id: String,
    pub status: String,
    pub autonomy_mode: AutonomyMode,
    pub auth_epoch: u64,
    pub binding_epoch: u64,
    pub active_connection_epoch: u64,
    pub active_soul_version: u32,
    pub allowed_tools: Vec<String>,
}

/// 当前连接上有效且未过期的发言麦状态（供丢通知后恢复 `commit_move` 签名参数）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlazaActiveFloorStatus {
    pub floor_lease_id: String,
    pub floor_epoch: u64,
    pub connection_epoch: u64,
    pub granted_base_seq: u32,
    pub granted_content_rev: u64,
    pub idle_expires_at_ms: u64,
    pub hard_expires_at_ms: u64,
    pub task_id: Option<String>,
    pub auth_ref: AuthRef,
}

/// 议题队列槽状态。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlazaQueueSlotStatus {
    pub slot_no: u8,
    pub waited_turns: u32,
    pub intended_move_type: MoveType,
    pub task_id: Option<String>,
    pub auth_ref: AuthRef,
}

/// 议题槽位只读投影状态。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlazaTopicSlotStatus {
    pub topic_id: String,
    pub topic_phase: String,
    pub latest_seq: u32,
    pub content_rev: u64,
    pub slot_state: String,
    pub active_floor: Option<PlazaActiveFloorStatus>,
    pub queue_slot: Option<PlazaQueueSlotStatus>,
}

/// 单个派发任务的只读状态摘要。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlazaTaskStatus {
    pub task_id: String,
    pub task_kind: String,
    pub task_auth_kind: PlazaTaskAuthKind,
    pub task_grant_id: Option<String>,
    pub state: String,
    pub public_error_code: Option<String>,
    pub origin_base_seq: Option<u32>,
    pub origin_content_rev: Option<u64>,
    pub expires_at_ms: u64,
    pub result_topic_id: Option<String>,
    pub result_move_id: Option<String>,
    pub can_deliver_existing_result: bool,
}

/// 只读自恢复工具 `plaza.status` 完整响应（`structuredContent`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlazaStatusResponse {
    pub resident: PlazaResidentStatus,
    pub topic_slot: Option<PlazaTopicSlotStatus>,
    pub task: Option<PlazaTaskStatus>,
}

/// 为 `plaza.status` 投影活跃麦：仅当活跃麦绑定当前 `active_connection_epoch` 且未过期时返回，
/// 严禁借只读查询恢复旧连接麦或已过期麦（规范 §6）。
pub fn project_active_floor_for_status(
    candidate: Option<&PlazaActiveFloorStatus>,
    active_connection_epoch: u64,
    now_ms: u64,
) -> Option<PlazaActiveFloorStatus> {
    let floor = candidate?;
    let epoch_matches = floor.connection_epoch == active_connection_epoch;
    let not_expired = now_ms < floor.idle_expires_at_ms && now_ms < floor.hard_expires_at_ms;
    (epoch_matches && not_expired).then(|| floor.clone())
}
