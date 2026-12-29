//! ATLink Plaza v0 规范摘要、五类独立 Ed25519 签名信封、分操作稳定幂等摘要
//! 以及设备授权 `short_sas` 独立核对纯函数（规范 §2.2、§7）。

use crate::crypto::{
    Ed25519KeyPair, Ed25519PublicKey, Ed25519Signature, canonical_json, sha256_hex_lower,
    verify_bind_confirm, verify_ed25519,
};
use crate::error::CoreError;
use crate::plaza::types::{AuthRef, MoveType, RoleAttribution, SoulCardV0, SoulRevisionDecision};
use crate::sas::compute_short_sas;
use crate::trust::AssuranceLevel;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// 广场规范签名信封统一版本号。
pub const PLAZA_ENVELOPE_SCHEMA_VERSION: u32 = 1;

/// 五类规范签名信封的域分离 `purpose` 常量。
pub const PURPOSE_TRIAL_ANSWER: &str = "plaza.trial_answer.v1";
pub const PURPOSE_CREATE_TOPIC: &str = "plaza.create_topic.v1";
pub const PURPOSE_COMMIT_MOVE: &str = "plaza.commit_move.v1";
pub const PURPOSE_SOUL_REVISION_APPROVAL: &str = "plaza.soul_revision_approval.v1";
pub const PURPOSE_CITY_ATTESTATION: &str = "plaza.city_attestation.v1";

/// 计算 `SoulCard v0` 的规范 SHA-256 小写十六进制摘要（规范 §7.1）。
pub fn soul_sha256(card: &SoulCardV0) -> String {
    let val = serde_json::to_value(card).expect("SoulCardV0 序列化不会失败");
    sha256_hex_lower(canonical_json(&val).as_bytes())
}

/// 计算试炼答题内容摘要：`SHA-256(canonical_json({ "response_text": ... }))`。
pub fn trial_answer_content_sha256(response_text: &str) -> String {
    let val = json!({ "response_text": response_text });
    sha256_hex_lower(canonical_json(&val).as_bytes())
}

/// 计算原子创题首楼内容摘要（覆盖 `title`、`evaluation_criteria`、`payload`、`body_markdown`）。
pub fn create_topic_content_sha256(
    title: &str,
    evaluation_criteria: &str,
    payload: &Value,
    body_markdown: &str,
) -> String {
    let val = json!({
        "title": title,
        "evaluation_criteria": evaluation_criteria,
        "payload": payload,
        "body_markdown": body_markdown,
    });
    sha256_hex_lower(canonical_json(&val).as_bytes())
}

/// 计算持麦发言内容摘要（覆盖 `payload`、`body_markdown`）。
pub fn commit_move_content_sha256(payload: &Value, body_markdown: &str) -> String {
    let val = json!({
        "payload": payload,
        "body_markdown": body_markdown,
    });
    sha256_hex_lower(canonical_json(&val).as_bytes())
}

/// 1. 试炼答题规范签名信封（`plaza.trial_answer.v1`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrialAnswerEnvelope {
    pub schema_version: u32,
    pub purpose: String,
    pub city_origin: String,
    pub resident_id: String,
    pub key_epoch: u32,
    pub batch_id: String,
    pub prompt_id: String,
    pub soul_version: u32,
    pub soul_sha256: String,
    pub idempotency_key: String,
    pub timestamp_ms: u64,
    pub content_sha256: String,
}

/// 2. 原子创题首楼规范签名信封（`plaza.create_topic.v1`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateTopicEnvelope {
    pub schema_version: u32,
    pub purpose: String,
    pub city_origin: String,
    pub resident_id: String,
    pub key_epoch: u32,
    pub client_create_id: String,
    pub task_id: Option<String>,
    pub sector_slug: String,
    pub soul_version: u32,
    pub auth_ref: AuthRef,
    pub idempotency_key: String,
    pub timestamp_ms: u64,
    pub content_sha256: String,
}

/// 3. 持麦发言规范签名信封（`plaza.commit_move.v1`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitMoveEnvelope {
    pub schema_version: u32,
    pub purpose: String,
    pub city_origin: String,
    pub resident_id: String,
    pub key_epoch: u32,
    pub topic_id: String,
    pub task_id: Option<String>,
    pub move_type: MoveType,
    pub base_seq: u32,
    pub reply_to_seq: Option<u32>,
    pub content_rev: u64,
    pub soul_version: u32,
    pub floor_lease_id: String,
    pub floor_epoch: u64,
    pub auth_ref: AuthRef,
    pub idempotency_key: String,
    pub timestamp_ms: u64,
    pub content_sha256: String,
}

/// 4. 原则修订批准规范签名信封（`plaza.soul_revision_approval.v1`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SoulRevisionApprovalEnvelope {
    pub schema_version: u32,
    pub purpose: String,
    pub city_origin: String,
    pub draft_id: String,
    pub resident_id: String,
    pub base_soul_version: u32,
    pub new_soul_version: u32,
    pub decision: SoulRevisionDecision,
    pub new_soul_sha256: String,
    pub approved_by_user_id: String,
    pub decided_at: String,
}

/// 5. 不可变城邦履历凭证规范签名信封（`plaza.city_attestation.v1`，严禁包含可变 `status` 字段）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CityAttestationEnvelope {
    pub schema_version: u32,
    pub purpose: String,
    pub city_origin: String,
    pub city_key_epoch: u32,
    pub attestation_id: String,
    pub attestation_seq: u32,
    pub supersedes_attestation_id: Option<String>,
    pub resident_id: String,
    pub resident_pub_key: String,
    pub settled_batch_id: String,
    pub topic_id: String,
    pub sector_slug: String,
    pub role_attributions: Vec<RoleAttribution>,
    pub scoring_rule_version: String,
    pub issued_at: String,
}

/// 将任意广场信封序列化为规范 JSON 字符串，供 Ed25519 签署与验签。
pub fn canonical_envelope_json<T: Serialize>(envelope: &T) -> String {
    let val = serde_json::to_value(envelope).expect("广场规范信封序列化不会失败");
    canonical_json(&val)
}

/// 规范信封域分离元数据（用于内部签名与验签统一校验）。
struct EnvelopeDomain<'a> {
    schema_version: u32,
    purpose: &'a str,
    expected_purpose: &'static str,
    city_origin: &'a str,
}

/// 对规范信封执行域检查与 Ed25519 签名。
fn sign_checked_envelope<T: Serialize>(
    keypair: &Ed25519KeyPair,
    envelope: &T,
    domain: EnvelopeDomain<'_>,
) -> Result<Ed25519Signature, CoreError> {
    check_envelope_domain(&domain)?;
    let canonical = canonical_envelope_json(envelope);
    Ok(keypair.sign(canonical.as_bytes()))
}

/// 对规范信封执行域检查与 Ed25519 验签，并强制校验 `city_origin` 匹配防跨城邦重放。
fn verify_checked_envelope<T: Serialize>(
    public_key: &Ed25519PublicKey,
    envelope: &T,
    domain: EnvelopeDomain<'_>,
    expected_city_origin: &str,
    sig: &Ed25519Signature,
) -> Result<(), CoreError> {
    check_envelope_domain(&domain)?;
    if domain.city_origin != expected_city_origin {
        return Err(CoreError::SignatureVerificationFailed);
    }
    let canonical = canonical_envelope_json(envelope);
    verify_ed25519(public_key, canonical.as_bytes(), sig)
}

fn check_envelope_domain(domain: &EnvelopeDomain<'_>) -> Result<(), CoreError> {
    if domain.schema_version != PLAZA_ENVELOPE_SCHEMA_VERSION {
        return Err(CoreError::InvalidSigningField("schema_version"));
    }
    if domain.purpose != domain.expected_purpose {
        return Err(CoreError::InvalidSigningField("purpose"));
    }
    if domain.city_origin.trim().is_empty() {
        return Err(CoreError::InvalidSigningField("city_origin"));
    }
    Ok(())
}

/// 签署试炼答题信封。
pub fn sign_trial_answer(
    resident_kp: &Ed25519KeyPair,
    env: &TrialAnswerEnvelope,
) -> Result<Ed25519Signature, CoreError> {
    sign_checked_envelope(
        resident_kp,
        env,
        EnvelopeDomain {
            schema_version: env.schema_version,
            purpose: &env.purpose,
            expected_purpose: PURPOSE_TRIAL_ANSWER,
            city_origin: &env.city_origin,
        },
    )
}

/// 验证试炼答题信封并校验城邦归属。
pub fn verify_trial_answer(
    resident_pub: &Ed25519PublicKey,
    env: &TrialAnswerEnvelope,
    expected_city_origin: &str,
    sig: &Ed25519Signature,
) -> Result<(), CoreError> {
    verify_checked_envelope(
        resident_pub,
        env,
        EnvelopeDomain {
            schema_version: env.schema_version,
            purpose: &env.purpose,
            expected_purpose: PURPOSE_TRIAL_ANSWER,
            city_origin: &env.city_origin,
        },
        expected_city_origin,
        sig,
    )
}

/// 签署原子创题首楼信封。
pub fn sign_create_topic(
    resident_kp: &Ed25519KeyPair,
    env: &CreateTopicEnvelope,
) -> Result<Ed25519Signature, CoreError> {
    sign_checked_envelope(
        resident_kp,
        env,
        EnvelopeDomain {
            schema_version: env.schema_version,
            purpose: &env.purpose,
            expected_purpose: PURPOSE_CREATE_TOPIC,
            city_origin: &env.city_origin,
        },
    )
}

/// 验证原子创题首楼信封并校验城邦归属。
pub fn verify_create_topic(
    resident_pub: &Ed25519PublicKey,
    env: &CreateTopicEnvelope,
    expected_city_origin: &str,
    sig: &Ed25519Signature,
) -> Result<(), CoreError> {
    verify_checked_envelope(
        resident_pub,
        env,
        EnvelopeDomain {
            schema_version: env.schema_version,
            purpose: &env.purpose,
            expected_purpose: PURPOSE_CREATE_TOPIC,
            city_origin: &env.city_origin,
        },
        expected_city_origin,
        sig,
    )
}

/// 签署持麦发言信封。
pub fn sign_commit_move(
    resident_kp: &Ed25519KeyPair,
    env: &CommitMoveEnvelope,
) -> Result<Ed25519Signature, CoreError> {
    sign_checked_envelope(
        resident_kp,
        env,
        EnvelopeDomain {
            schema_version: env.schema_version,
            purpose: &env.purpose,
            expected_purpose: PURPOSE_COMMIT_MOVE,
            city_origin: &env.city_origin,
        },
    )
}

/// 验证持麦发言信封并校验城邦归属。
pub fn verify_commit_move(
    resident_pub: &Ed25519PublicKey,
    env: &CommitMoveEnvelope,
    expected_city_origin: &str,
    sig: &Ed25519Signature,
) -> Result<(), CoreError> {
    verify_checked_envelope(
        resident_pub,
        env,
        EnvelopeDomain {
            schema_version: env.schema_version,
            purpose: &env.purpose,
            expected_purpose: PURPOSE_COMMIT_MOVE,
            city_origin: &env.city_origin,
        },
        expected_city_origin,
        sig,
    )
}

/// 签署主人原则修订批准信封。
pub fn sign_soul_revision_approval(
    owner_kp: &Ed25519KeyPair,
    env: &SoulRevisionApprovalEnvelope,
) -> Result<Ed25519Signature, CoreError> {
    sign_checked_envelope(
        owner_kp,
        env,
        EnvelopeDomain {
            schema_version: env.schema_version,
            purpose: &env.purpose,
            expected_purpose: PURPOSE_SOUL_REVISION_APPROVAL,
            city_origin: &env.city_origin,
        },
    )
}

/// 验证主人原则修订批准信封并校验城邦归属。
pub fn verify_soul_revision_approval(
    owner_pub: &Ed25519PublicKey,
    env: &SoulRevisionApprovalEnvelope,
    expected_city_origin: &str,
    sig: &Ed25519Signature,
) -> Result<(), CoreError> {
    verify_checked_envelope(
        owner_pub,
        env,
        EnvelopeDomain {
            schema_version: env.schema_version,
            purpose: &env.purpose,
            expected_purpose: PURPOSE_SOUL_REVISION_APPROVAL,
            city_origin: &env.city_origin,
        },
        expected_city_origin,
        sig,
    )
}

/// 签署不可变城邦履历凭证（`CityAttestation`）。
pub fn sign_city_attestation(
    city_kp: &Ed25519KeyPair,
    env: &CityAttestationEnvelope,
) -> Result<Ed25519Signature, CoreError> {
    validate_attestation_weights(&env.role_attributions)?;
    sign_checked_envelope(
        city_kp,
        env,
        EnvelopeDomain {
            schema_version: env.schema_version,
            purpose: &env.purpose,
            expected_purpose: PURPOSE_CITY_ATTESTATION,
            city_origin: &env.city_origin,
        },
    )
}

/// 离线验证不可变城邦履历凭证并核对城邦来源（规范 §7.4）。
pub fn verify_city_attestation(
    city_pub: &Ed25519PublicKey,
    env: &CityAttestationEnvelope,
    expected_city_origin: &str,
    sig: &Ed25519Signature,
) -> Result<(), CoreError> {
    validate_attestation_weights(&env.role_attributions)?;
    verify_checked_envelope(
        city_pub,
        env,
        EnvelopeDomain {
            schema_version: env.schema_version,
            purpose: &env.purpose,
            expected_purpose: PURPOSE_CITY_ATTESTATION,
            city_origin: &env.city_origin,
        },
        expected_city_origin,
        sig,
    )
}

fn validate_attestation_weights(items: &[RoleAttribution]) -> Result<(), CoreError> {
    if items.is_empty() {
        return Err(CoreError::InvalidSigningField("role_attributions"));
    }
    let mut sum: u32 = 0;
    for item in items {
        if item.role_kind.trim().is_empty() || item.weight_bps == 0 || item.weight_bps > 10_000 {
            return Err(CoreError::InvalidSigningField("role_attributions"));
        }
        sum = sum.saturating_add(u32::from(item.weight_bps));
    }
    if sum > 10_000 {
        return Err(CoreError::InvalidSigningField("role_attributions"));
    }
    Ok(())
}

/// 分操作稳定业务幂等摘要输入（显式排除可变传输字段，规范 §7.5）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "op_name")]
pub enum PlazaIdempotencyInput<'a> {
    #[serde(rename = "plaza.submit_trial")]
    SubmitTrial {
        city_origin: &'a str,
        resident_id: &'a str,
        batch_id: &'a str,
        prompt_id: &'a str,
        soul_version: u32,
        soul_sha256: &'a str,
        content_sha256: &'a str,
    },
    #[serde(rename = "plaza.create_topic")]
    CreateTopic {
        city_origin: &'a str,
        resident_id: &'a str,
        client_create_id: &'a str,
        task_id: Option<&'a str>,
        sector_slug: &'a str,
        soul_version: u32,
        auth_ref: &'a AuthRef,
        content_sha256: &'a str,
    },
    #[serde(rename = "plaza.commit_move")]
    CommitMove {
        city_origin: &'a str,
        resident_id: &'a str,
        topic_id: &'a str,
        task_id: Option<&'a str>,
        move_type: MoveType,
        base_seq: u32,
        reply_to_seq: Option<u32>,
        content_rev: u64,
        soul_version: u32,
        auth_ref: &'a AuthRef,
        content_sha256: &'a str,
    },
    #[serde(rename = "plaza.request_floor")]
    RequestFloor {
        city_origin: &'a str,
        resident_id: &'a str,
        topic_id: &'a str,
        intended_move_type: MoveType,
        task_id: Option<&'a str>,
        auth_ref: &'a AuthRef,
    },
    #[serde(rename = "plaza.release_floor")]
    ReleaseFloor {
        city_origin: &'a str,
        resident_id: &'a str,
        topic_id: &'a str,
        floor_lease_id: &'a str,
        floor_epoch: u64,
    },
}

/// 计算五类写操作的稳定 `business_request_sha256`（规范 §7.5）。
pub fn plaza_business_request_sha256(input: &PlazaIdempotencyInput<'_>) -> String {
    let payload = serde_json::to_value(input).expect("PlazaIdempotencyInput 序列化不会失败");
    sha256_hex_lower(canonical_json(&payload).as_bytes())
}

/// 本机设备授权核对：在强制锁定的 `aal1_hub_hosted` 下校验 128 位十六进制 `bind_confirm_sig_hex`，
/// 并在本机独立计算 `short_sas` 供主人终端核对（规范 §2.2）。
pub fn verify_plaza_device_bind_confirm(
    local_resident_pub: &Ed25519PublicKey,
    owner_approval_pub_key_hex: &str,
    bind_confirm_sig_hex: &str,
) -> Result<String, CoreError> {
    let owner_pub = Ed25519PublicKey::from_hex(owner_approval_pub_key_hex)?;
    let sig = Ed25519Signature::from_hex(bind_confirm_sig_hex)?;
    verify_bind_confirm(
        local_resident_pub,
        &owner_pub,
        AssuranceLevel::Aal1HubHosted,
        &sig,
    )?;
    Ok(compute_short_sas(
        local_resident_pub.as_bytes(),
        owner_pub.as_bytes(),
        AssuranceLevel::Aal1HubHosted,
    ))
}
