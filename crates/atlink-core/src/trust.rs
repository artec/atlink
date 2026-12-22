//! 信任等级本地单方裁定（AL-I1）、钥匙背书约束与权限审批六检/单飞状态机（规范 §2.1、§7）。

use crate::crypto::{
    Ed25519PublicKey, Ed25519Signature, PermApprovalSignInput, key_endorsement_payload,
    verify_bind_confirm, verify_ed25519, verify_permission_approval,
};
use crate::error::CoreError;
use crate::sas::compute_short_sas;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

/// 主人审批钥匙的信任等级（由本机按绑定渠道单方裁定，绝不轻信报文自称）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AssuranceLevel {
    /// 经 Hub 托管网页或小程序设备授权流绑定的钥匙。
    #[serde(rename = "aal1_hub_hosted")]
    Aal1HubHosted,
    /// 由主人在本机终端经非网页独立渠道主动配对的零 Hub 权限 TCB 钥匙。
    #[serde(rename = "aal2_independent")]
    Aal2Independent,
}

impl AssuranceLevel {
    /// 返回协议规范精确 ASCII 字符串。
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Aal1HubHosted => "aal1_hub_hosted",
            Self::Aal2Independent => "aal2_independent",
        }
    }

    /// 严格解析规范字符串（仅用于读取本机持久化状态或静态测试向量）。
    pub fn parse_strict(raw: &str) -> Result<Self, CoreError> {
        match raw {
            "aal1_hub_hosted" => Ok(Self::Aal1HubHosted),
            "aal2_independent" => Ok(Self::Aal2Independent),
            _ => Err(CoreError::InvalidSigningField("bound_assurance_level")),
        }
    }
}

/// 本机发起绑定时使用的渠道类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindingChannel {
    /// 网页或小程序设备授权流：本机无条件强制锁定为 `aal1_hub_hosted`。
    HubHostedWebOrMiniProgram,
    /// 本机终端非网页独立渠道（如 `atlink-aal2://` 或离线公钥导入）：允许主人主动选择等级。
    IndependentTerminalChannel { requested_level: AssuranceLevel },
}

impl BindingChannel {
    /// 单方裁定本次绑定的锁定信任等级（AL-I1）。
    pub const fn locked_assurance_level(&self) -> AssuranceLevel {
        match self {
            Self::HubHostedWebOrMiniProgram => AssuranceLevel::Aal1HubHosted,
            Self::IndependentTerminalChannel { requested_level } => *requested_level,
        }
    }
}

/// 已锚定在本机 `0600` 信任存储中的主人审批公钥。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrustedOwnerKey {
    pub key_id: String,
    pub public_key: Ed25519PublicKey,
    pub assurance_level: AssuranceLevel,
}

/// 待终端主人 `[y/N]` 核对的绑定上下文（在向 Hub 发请求前本地锁定等级）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingBindCeremony {
    host_signing_pub_key: Ed25519PublicKey,
    locked_assurance_level: AssuranceLevel,
}

/// 已通过签名校验、等待主人在电脑终端核对 SAS 并 `[y/N]` 确认的预览结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedBindPreview {
    pub owner_approval_pub_key: Ed25519PublicKey,
    pub locked_assurance_level: AssuranceLevel,
    pub short_sas: String,
    /// 若 Hub 报文附带了与本机锁定等级不符的自称字段，置为 true 供终端告警（绝不采用自称值）。
    pub wire_claimed_level_mismatch: bool,
}

impl PendingBindCeremony {
    /// 按绑定渠道在本地预先锁定 `boundAssuranceLevel`。
    pub const fn new(host_signing_pub_key: Ed25519PublicKey, channel: BindingChannel) -> Self {
        Self {
            host_signing_pub_key,
            locked_assurance_level: channel.locked_assurance_level(),
        }
    }

    /// 获取本机预先裁定的锁定信任等级。
    pub const fn locked_assurance_level(&self) -> AssuranceLevel {
        self.locked_assurance_level
    }

    /// 校验设备绑定确认签名并计算本机 `short_sas`，彻底忽略报文自称等级（AL-I1）。
    pub fn verify_confirmation(
        &self,
        owner_approval_pub_key: Ed25519PublicKey,
        bind_confirm_sig: &Ed25519Signature,
        wire_claimed_assurance: Option<&str>,
    ) -> Result<VerifiedBindPreview, CoreError> {
        verify_bind_confirm(
            &self.host_signing_pub_key,
            &owner_approval_pub_key,
            self.locked_assurance_level,
            bind_confirm_sig,
        )?;

        let short_sas = compute_short_sas(
            self.host_signing_pub_key.as_bytes(),
            owner_approval_pub_key.as_bytes(),
            self.locked_assurance_level,
        );
        let wire_claimed_level_mismatch = wire_claimed_assurance
            .is_some_and(|claimed| claimed != self.locked_assurance_level.as_str());

        Ok(VerifiedBindPreview {
            owner_approval_pub_key,
            locked_assurance_level: self.locked_assurance_level,
            short_sas,
            wire_claimed_level_mismatch,
        })
    }
}

impl VerifiedBindPreview {
    /// 必须由主人在电脑终端明确 `[y/N]` 确认后，才产出可落盘的 `TrustedOwnerKey`。
    pub fn finalize_after_owner_confirmation(
        self,
        owner_confirmed: bool,
    ) -> Result<TrustedOwnerKey, CoreError> {
        if !owner_confirmed {
            return Err(CoreError::OwnerRejectedBind);
        }
        Ok(TrustedOwnerKey {
            key_id: self.owner_approval_pub_key.default_key_id(),
            public_key: self.owner_approval_pub_key,
            assurance_level: self.locked_assurance_level,
        })
    }
}

/// 本机已锚定的主人审批钥匙环，强制实施钥匙背书等级不可越权规则。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustedKeyRing {
    keys: HashMap<String, TrustedOwnerKey>,
}

impl TrustedKeyRing {
    /// 创建包含首把已锚定钥匙的钥匙环。
    pub fn with_anchor(anchor: TrustedOwnerKey) -> Self {
        let mut ring = Self::default();
        ring.keys.insert(anchor.key_id.clone(), anchor);
        ring
    }

    /// 按 `keyId` 查询已锚定钥匙。
    pub fn get(&self, key_id: &str) -> Option<&TrustedOwnerKey> {
        self.keys.get(key_id)
    }

    /// 列出全部已锚定钥匙。
    pub fn len(&self) -> usize {
        self.keys.len()
    }

    /// 判断钥匙环是否为空。
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// 直接导入由本机终端独立渠道确认的新钥匙。
    pub fn insert_locally_verified(&mut self, key: TrustedOwnerKey) {
        self.keys.insert(key.key_id.clone(), key);
    }

    /// 显式吊销一把已锚定的审批钥匙，返回被移除的记录。
    pub fn revoke_key(&mut self, key_id: &str) -> Option<TrustedOwnerKey> {
        self.keys.remove(key_id)
    }

    /// 由已有钥匙背书新增一把设备钥匙：
    /// 1. 严禁 `aal1_hub_hosted` 背书 `aal2_independent`（AL-I1）；
    /// 2. 签名原文绑定 `host_signing_pub_key`，防止同一主人名下跨 Agent 重放；
    /// 3. 禁止静默覆盖已存在的 `key_id`。
    pub fn endorse_additional_key(
        &mut self,
        host_signing_pub_key: &Ed25519PublicKey,
        endorser_key_id: &str,
        new_pub_key: Ed25519PublicKey,
        requested_level: AssuranceLevel,
        endorsement_sig: &Ed25519Signature,
    ) -> Result<TrustedOwnerKey, CoreError> {
        let endorser = self
            .keys
            .get(endorser_key_id)
            .ok_or_else(|| CoreError::UntrustedKey(endorser_key_id.to_string()))?;

        if endorser.assurance_level == AssuranceLevel::Aal1HubHosted
            && requested_level == AssuranceLevel::Aal2Independent
        {
            return Err(CoreError::Aal1CannotEndorseAal2);
        }

        let new_key_id = new_pub_key.default_key_id();
        if self.keys.contains_key(&new_key_id) {
            return Err(CoreError::DuplicateKeyId(new_key_id));
        }

        let payload = key_endorsement_payload(
            host_signing_pub_key,
            &endorser.public_key,
            &new_pub_key,
            requested_level,
        );
        verify_ed25519(&endorser.public_key, &payload, endorsement_sig)?;

        let added = TrustedOwnerKey {
            key_id: new_key_id.clone(),
            public_key: new_pub_key,
            assurance_level: requested_level,
        };
        self.keys.insert(new_key_id, added.clone());
        Ok(added)
    }
}

/// 本机权限策略配置（对应规范 §7.1）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionPolicy {
    /// 为 true 时强制拒绝一切 `aal1_hub_hosted` 远程放行，仅接受 `aal2_independent`。
    pub strict_zero_hub_tcb: bool,
}

/// ACP 权限选项类别。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionOptionKind {
    AllowOnce,
    AllowAlways,
    RejectOnce,
    RejectAlways,
    #[serde(other)]
    Other,
}

/// ACP 权限选项定义。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionOption {
    pub option_id: String,
    pub name: String,
    pub kind: PermissionOptionKind,
}

/// 判断给定选项是否属于严禁远程使用的 `allow_always`（AL-I4）。
pub fn is_forbidden_allow_always(option_id: &str, kind: Option<&PermissionOptionKind>) -> bool {
    if matches!(kind, Some(PermissionOptionKind::AllowAlways)) {
        return true;
    }
    let normalized = option_id.trim().to_ascii_lowercase().replace('-', "_");
    normalized == "allow_always"
}

/// 出站 `session/request_permission` 前剔除一切 `allow_always` 选项（规范 §7.2）。
pub fn filter_outbound_permission_options(options: &[PermissionOption]) -> Vec<PermissionOption> {
    options
        .iter()
        .filter(|opt| !is_forbidden_allow_always(&opt.option_id, Some(&opt.kind)))
        .cloned()
        .collect()
}

/// 本地审批来源（单飞槽位竞争方）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalDecisionSource {
    LocalTui,
    LocalWorkbench,
}

/// 待裁决权限请求槽位（由本机创建并记录权威字段）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingPermissionSlot {
    pub agent_id: String,
    pub session_id: String,
    pub perm_request_id: String,
    pub tool_call_id: String,
    pub summary_sha256: String,
    pub allowed_option_ids: Vec<String>,
    pub expires_at_ms: u64,
}

/// 远端主人返回的审批响应载荷（供本机六检校验）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemotePermissionApproval {
    pub perm_request_id: String,
    pub option_id: String,
    pub summary_sha256: String,
    pub key_id: String,
    pub approval_sig: Ed25519Signature,
}

/// 本地先裁决后的结果，指示调用方双发 `$/cancel_request` + `_cn.at/permission/resolved`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalResolutionResult {
    pub perm_request_id: String,
    pub option_id: String,
    pub source: LocalDecisionSource,
    pub emit_cancel_request: bool,
    pub emit_permission_resolved: bool,
}

/// 通过六检并封口成功的远端审批结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovedRemotePermission {
    pub perm_request_id: String,
    pub option_id: String,
    pub key_id: String,
    pub assurance_level: AssuranceLevel,
}

/// 权限六检拦截原因（全部按 Fail-Closed 拒绝处理）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PermissionRejection {
    /// 槽位不存在、已被先答封口或属于历史重放。
    AlreadyResolvedOrUnknown,
    /// 已超过本机权威 `expiresAtMs`。
    Expired,
    /// 明确禁止 `allow_always`（AL-I4）。
    AllowAlwaysForbidden,
    /// 选项不在本次请求允许列表内。
    OptionNotAllowed,
    /// 签名钥匙未在本机 SAS 锚定。
    UntrustedKey,
    /// `strict_zero_hub_tcb = true` 下拦截 `aal1_hub_hosted` 钥匙。
    BlockedByStrictZeroHubTcb,
    /// 审批携带的 `summarySha256` 与本机记录不一致。
    SummaryDigestMismatch,
    /// Ed25519 签名验证失败或签名域非法。
    InvalidSignature,
}

/// 权限审批单飞与六检协调器（规范 §7.3）。
#[derive(Debug, Default)]
pub struct PermissionSingleFlight {
    pending: HashMap<String, PendingPermissionSlot>,
    resolved_ids: HashSet<String>,
}

impl PermissionSingleFlight {
    /// 注册一条待审批槽位（自动剔除误传的 `allow_always` 选项并拒绝复用历史 ID）。
    pub fn register(&mut self, mut slot: PendingPermissionSlot) -> Result<(), CoreError> {
        if self.pending.contains_key(&slot.perm_request_id)
            || self.resolved_ids.contains(&slot.perm_request_id)
        {
            return Err(CoreError::InvalidStateTransition(
                "perm_request_id 重复或已封口",
            ));
        }
        slot.allowed_option_ids
            .retain(|id| !is_forbidden_allow_always(id, None));
        self.pending.insert(slot.perm_request_id.clone(), slot);
        Ok(())
    }

    /// 按调用方传入的本机时钟封口到期请求，返回需要撤卡的编号。
    pub fn expire_pending(&mut self, now_ms: u64) -> Vec<String> {
        let expired: Vec<_> = self
            .pending
            .extract_if(|_, slot| now_ms >= slot.expires_at_ms)
            .map(|(id, _)| id)
            .collect();
        self.resolved_ids.extend(expired.iter().cloned());
        expired
    }

    /// 本地 TUI / Workbench 先裁决并立即封口，指示双发取消与已解决通知。
    pub fn resolve_local(
        &mut self,
        perm_request_id: &str,
        source: LocalDecisionSource,
        option_id: impl Into<String>,
    ) -> Result<LocalResolutionResult, PermissionRejection> {
        let slot = self
            .pending
            .get(perm_request_id)
            .ok_or(PermissionRejection::AlreadyResolvedOrUnknown)?;
        let option_id = option_id.into();
        if is_forbidden_allow_always(&option_id, None) {
            return Err(PermissionRejection::AllowAlwaysForbidden);
        }
        if !slot.allowed_option_ids.contains(&option_id) {
            return Err(PermissionRejection::OptionNotAllowed);
        }
        self.pending.remove(perm_request_id);
        self.resolved_ids.insert(perm_request_id.to_string());
        Ok(LocalResolutionResult {
            perm_request_id: perm_request_id.to_string(),
            option_id,
            source,
            emit_cancel_request: true,
            emit_permission_resolved: true,
        })
    }

    /// 对远端审批执行本机六检：
    /// ① 查单飞与重放；② 查本机超时；③ 拒 `allow_always` 与未知选项；
    /// ④ 查本机 SAS 锚定钥匙及 `strict_zero_hub_tcb`；⑤ 验 `summarySha256` 与签名；⑥ 任一失败即拒。
    pub fn evaluate_remote_approval(
        &mut self,
        approval: &RemotePermissionApproval,
        keyring: &TrustedKeyRing,
        policy: PermissionPolicy,
        now_ms: u64,
    ) -> Result<ApprovedRemotePermission, PermissionRejection> {
        let Some(slot) = self.pending.get(&approval.perm_request_id) else {
            return Err(PermissionRejection::AlreadyResolvedOrUnknown);
        };

        if now_ms >= slot.expires_at_ms {
            self.pending.remove(&approval.perm_request_id);
            self.resolved_ids.insert(approval.perm_request_id.clone());
            return Err(PermissionRejection::Expired);
        }

        if is_forbidden_allow_always(&approval.option_id, None) {
            return Err(PermissionRejection::AllowAlwaysForbidden);
        }
        if !slot
            .allowed_option_ids
            .iter()
            .any(|id| id == &approval.option_id)
        {
            return Err(PermissionRejection::OptionNotAllowed);
        }

        let trusted_key = keyring
            .get(&approval.key_id)
            .ok_or(PermissionRejection::UntrustedKey)?;
        if policy.strict_zero_hub_tcb
            && trusted_key.assurance_level == AssuranceLevel::Aal1HubHosted
        {
            return Err(PermissionRejection::BlockedByStrictZeroHubTcb);
        }

        if approval.summary_sha256 != slot.summary_sha256 {
            return Err(PermissionRejection::SummaryDigestMismatch);
        }

        let sign_input = PermApprovalSignInput {
            agent_id: &slot.agent_id,
            session_id: &slot.session_id,
            perm_request_id: &slot.perm_request_id,
            tool_call_id: &slot.tool_call_id,
            option_id: &approval.option_id,
            summary_sha256: &slot.summary_sha256,
            expires_at_ms: slot.expires_at_ms,
        };
        verify_permission_approval(&trusted_key.public_key, &sign_input, &approval.approval_sig)
            .map_err(|_| PermissionRejection::InvalidSignature)?;

        self.pending.remove(&approval.perm_request_id);
        self.resolved_ids.insert(approval.perm_request_id.clone());

        Ok(ApprovedRemotePermission {
            perm_request_id: approval.perm_request_id.clone(),
            option_id: approval.option_id.clone(),
            key_id: trusted_key.key_id.clone(),
            assurance_level: trusted_key.assurance_level,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::{
        Ed25519KeyPair, sha256_hex_lower, sign_bind_confirm, sign_permission_approval,
    };

    #[test]
    fn hosted_bind_ignores_forged_aal2_claim_and_rejects_aal2_signed_payload() {
        let host_kp = Ed25519KeyPair::from_seed(&[0x01; 32]).unwrap();
        let owner_kp = Ed25519KeyPair::from_seed(&[0x02; 32]).unwrap();
        let ceremony = PendingBindCeremony::new(
            host_kp.public_key(),
            BindingChannel::HubHostedWebOrMiniProgram,
        );

        // 攻击 1：托管页用 aal2_independent 签名企图提权 -> 本机强制按 aal1 验签直接失败
        let forged_aal2_sig = sign_bind_confirm(
            &owner_kp,
            &host_kp.public_key(),
            AssuranceLevel::Aal2Independent,
        );
        assert_eq!(
            ceremony.verify_confirmation(
                owner_kp.public_key(),
                &forged_aal2_sig,
                Some("aal2_independent")
            ),
            Err(CoreError::SignatureVerificationFailed)
        );

        // 攻击 2：签名是 aal1，但恶意 Hub 报文自称 aal2_independent -> 忽略自称，锁定为 aal1
        let aal1_sig = sign_bind_confirm(
            &owner_kp,
            &host_kp.public_key(),
            AssuranceLevel::Aal1HubHosted,
        );
        let preview = ceremony
            .verify_confirmation(owner_kp.public_key(), &aal1_sig, Some("aal2_independent"))
            .unwrap();
        assert_eq!(
            preview.locked_assurance_level,
            AssuranceLevel::Aal1HubHosted
        );
        assert!(preview.wire_claimed_level_mismatch);

        // 主人拒绝 [y/N] 不可落盘
        assert_eq!(
            preview.clone().finalize_after_owner_confirmation(false),
            Err(CoreError::OwnerRejectedBind)
        );
        let anchored = preview.finalize_after_owner_confirmation(true).unwrap();
        assert_eq!(anchored.assurance_level, AssuranceLevel::Aal1HubHosted);
    }

    #[test]
    fn aal1_cannot_endorse_aal2_and_endorsement_binds_host_and_blocks_overwrite() {
        let host_a = Ed25519KeyPair::from_seed(&[0x10; 32]).unwrap();
        let host_b = Ed25519KeyPair::from_seed(&[0x20; 32]).unwrap();
        let aal1_kp = Ed25519KeyPair::from_seed(&[0x03; 32]).unwrap();
        let aal2_kp = Ed25519KeyPair::from_seed(&[0x04; 32]).unwrap();
        let new_kp = Ed25519KeyPair::from_seed(&[0x05; 32]).unwrap();

        let mut ring = TrustedKeyRing::with_anchor(TrustedOwnerKey {
            key_id: aal1_kp.public_key().default_key_id(),
            public_key: aal1_kp.public_key(),
            assurance_level: AssuranceLevel::Aal1HubHosted,
        });

        let payload = key_endorsement_payload(
            &host_a.public_key(),
            &aal1_kp.public_key(),
            &new_kp.public_key(),
            AssuranceLevel::Aal2Independent,
        );
        let sig = aal1_kp.sign(&payload);
        assert_eq!(
            ring.endorse_additional_key(
                &host_a.public_key(),
                &aal1_kp.public_key().default_key_id(),
                new_kp.public_key(),
                AssuranceLevel::Aal2Independent,
                &sig,
            ),
            Err(CoreError::Aal1CannotEndorseAal2)
        );

        ring.insert_locally_verified(TrustedOwnerKey {
            key_id: aal2_kp.public_key().default_key_id(),
            public_key: aal2_kp.public_key(),
            assurance_level: AssuranceLevel::Aal2Independent,
        });
        let aal2_payload = key_endorsement_payload(
            &host_a.public_key(),
            &aal2_kp.public_key(),
            &new_kp.public_key(),
            AssuranceLevel::Aal2Independent,
        );
        let aal2_sig = aal2_kp.sign(&aal2_payload);

        // 跨 Agent（host_b）重放同一背书签名必须验签失败
        assert_eq!(
            ring.endorse_additional_key(
                &host_b.public_key(),
                &aal2_kp.public_key().default_key_id(),
                new_kp.public_key(),
                AssuranceLevel::Aal2Independent,
                &aal2_sig,
            ),
            Err(CoreError::SignatureVerificationFailed)
        );

        // 本 Agent（host_a）首次背书成功，重复背书禁止静默覆盖，吊销后允许重新锚定
        let added = ring
            .endorse_additional_key(
                &host_a.public_key(),
                &aal2_kp.public_key().default_key_id(),
                new_kp.public_key(),
                AssuranceLevel::Aal2Independent,
                &aal2_sig,
            )
            .unwrap();
        assert_eq!(added.assurance_level, AssuranceLevel::Aal2Independent);
        assert_eq!(
            ring.endorse_additional_key(
                &host_a.public_key(),
                &aal2_kp.public_key().default_key_id(),
                new_kp.public_key(),
                AssuranceLevel::Aal1HubHosted,
                &aal2_sig,
            ),
            Err(CoreError::DuplicateKeyId(added.key_id.clone()))
        );
        assert!(ring.revoke_key(&added.key_id).is_some());
        assert!(ring.get(&added.key_id).is_none());
    }

    fn sign_test_approval(
        kp: &Ed25519KeyPair,
        id: &str,
        opt: &str,
        summary: &str,
    ) -> RemotePermissionApproval {
        let sig = sign_permission_approval(
            kp,
            &PermApprovalSignInput {
                agent_id: "ag-1",
                session_id: "sess-1",
                perm_request_id: id,
                tool_call_id: "tc-1",
                option_id: opt,
                summary_sha256: summary,
                expires_at_ms: 10_000,
            },
        )
        .unwrap();
        RemotePermissionApproval {
            perm_request_id: id.into(),
            option_id: opt.into(),
            summary_sha256: summary.into(),
            key_id: kp.public_key().default_key_id(),
            approval_sig: sig,
        }
    }

    fn make_test_slot(id: &str, summary: &str) -> PendingPermissionSlot {
        PendingPermissionSlot {
            agent_id: "ag-1".into(),
            session_id: "sess-1".into(),
            perm_request_id: id.into(),
            tool_call_id: "tc-1".into(),
            summary_sha256: summary.into(),
            allowed_option_ids: vec![
                "allow_once".into(),
                "reject_once".into(),
                "allow_always".into(),
            ],
            expires_at_ms: 10_000,
        }
    }

    #[test]
    fn local_decisions_must_use_offered_options() {
        let mut sf = PermissionSingleFlight::default();
        sf.register(make_test_slot("p", "summary")).unwrap();
        for id in ["allow_always", "unknown"] {
            assert!(
                sf.resolve_local("p", LocalDecisionSource::LocalTui, id)
                    .is_err()
            );
        }
        assert!(
            sf.resolve_local("p", LocalDecisionSource::LocalTui, "reject_once")
                .is_ok()
        );
    }

    #[test]
    fn permission_six_checks_block_adversarial_approvals() {
        let aal1_kp = Ed25519KeyPair::from_seed(&[0x0A; 32]).unwrap();
        let aal2_kp = Ed25519KeyPair::from_seed(&[0x0B; 32]).unwrap();
        let mut ring = TrustedKeyRing::with_anchor(TrustedOwnerKey {
            key_id: aal1_kp.public_key().default_key_id(),
            public_key: aal1_kp.public_key(),
            assurance_level: AssuranceLevel::Aal1HubHosted,
        });
        ring.insert_locally_verified(TrustedOwnerKey {
            key_id: aal2_kp.public_key().default_key_id(),
            public_key: aal2_kp.public_key(),
            assurance_level: AssuranceLevel::Aal2Independent,
        });

        let summary = sha256_hex_lower(b"rm -rf /tmp/test");
        let mut sf = PermissionSingleFlight::default();
        sf.register(make_test_slot("p-1", &summary)).unwrap();

        let allow_always = sign_test_approval(&aal2_kp, "p-1", "allow_always", &summary);
        assert_eq!(
            sf.evaluate_remote_approval(&allow_always, &ring, PermissionPolicy::default(), 5_000),
            Err(PermissionRejection::AllowAlwaysForbidden)
        );

        let tampered_sum = sign_test_approval(&aal2_kp, "p-1", "allow_once", "deadbeef");
        assert_eq!(
            sf.evaluate_remote_approval(&tampered_sum, &ring, PermissionPolicy::default(), 5_000),
            Err(PermissionRejection::SummaryDigestMismatch)
        );

        let aal1_ok = sign_test_approval(&aal1_kp, "p-1", "allow_once", &summary);
        assert_eq!(
            sf.evaluate_remote_approval(
                &aal1_ok,
                &ring,
                PermissionPolicy {
                    strict_zero_hub_tcb: true
                },
                5_000
            ),
            Err(PermissionRejection::BlockedByStrictZeroHubTcb)
        );
    }

    #[test]
    fn permission_single_flight_blocks_replay_expiry_and_concurrent_race() {
        let aal2_kp = Ed25519KeyPair::from_seed(&[0x0B; 32]).unwrap();
        let ring = TrustedKeyRing::with_anchor(TrustedOwnerKey {
            key_id: aal2_kp.public_key().default_key_id(),
            public_key: aal2_kp.public_key(),
            assurance_level: AssuranceLevel::Aal2Independent,
        });
        let summary = sha256_hex_lower(b"cargo test");
        let mut sf = PermissionSingleFlight::default();

        // 合法审批封口后，同槽重放被拒
        sf.register(make_test_slot("p-1", &summary)).unwrap();
        let ok = sign_test_approval(&aal2_kp, "p-1", "allow_once", &summary);
        let approved = sf
            .evaluate_remote_approval(
                &ok,
                &ring,
                PermissionPolicy {
                    strict_zero_hub_tcb: true,
                },
                5_000,
            )
            .unwrap();
        assert_eq!(approved.assurance_level, AssuranceLevel::Aal2Independent);
        assert_eq!(
            sf.evaluate_remote_approval(&ok, &ring, PermissionPolicy::default(), 5_001),
            Err(PermissionRejection::AlreadyResolvedOrUnknown)
        );

        // 超时拦截
        sf.register(make_test_slot("p-2", &summary)).unwrap();
        let expired = sign_test_approval(&aal2_kp, "p-2", "allow_once", &summary);
        assert_eq!(
            sf.evaluate_remote_approval(&expired, &ring, PermissionPolicy::default(), 10_000),
            Err(PermissionRejection::Expired)
        );

        // 本地 TUI 先答封口，双发取消与已解决通知，后续远端抢答失败
        sf.register(make_test_slot("p-3", &summary)).unwrap();
        let local = sf
            .resolve_local("p-3", LocalDecisionSource::LocalTui, "reject_once")
            .unwrap();
        assert!(local.emit_cancel_request && local.emit_permission_resolved);
        let late = sign_test_approval(&aal2_kp, "p-3", "allow_once", &summary);
        assert_eq!(
            sf.evaluate_remote_approval(&late, &ring, PermissionPolicy::default(), 5_000),
            Err(PermissionRejection::AlreadyResolvedOrUnknown)
        );
    }

    #[test]
    fn outbound_permission_filter_strips_allow_always() {
        let opts = vec![
            PermissionOption {
                option_id: "allow_once".into(),
                name: "Allow once".into(),
                kind: PermissionOptionKind::AllowOnce,
            },
            PermissionOption {
                option_id: "allow_always".into(),
                name: "Allow always".into(),
                kind: PermissionOptionKind::AllowAlways,
            },
            PermissionOption {
                option_id: "reject_once".into(),
                name: "Reject once".into(),
                kind: PermissionOptionKind::RejectOnce,
            },
        ];
        let filtered = filter_outbound_permission_options(&opts);
        assert_eq!(filtered.len(), 2);
        assert!(filtered.iter().all(|o| o.option_id != "allow_always"));
    }
}
