//! 可选控制面。独立协商，发布不占会话回合，不参与普通消息游标。
//! 生产者和接收者都要在签收前核验相同的强类型载荷。
//! 摘要只用于按事件去重，不能替代对当前连接、租约与发布授权的校验。

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const CAP_ACTIVITY_PUBLISH: &str = "cn.at/activity.publish";
pub const CAP_BRIEFINGS_FOLLOWUP: &str = "cn.at/briefings.followup";
pub const CAP_SCHEDULES_DRAFT: &str = "cn.at/schedules.draft";
pub const REPORT_GAP: &str = "_cn.at/activity/report_gap";

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ActivityGap {
    pub utc_day: i64,
}

pub const REGISTER_GRANT: &str = "_cn.at/activity/register_grant";
pub const PUBLISH: &str = "_cn.at/activity/publish";
pub const RESOLVE_ACTION: &str = "_cn.at/activity/resolve_action";
pub const REVOKE_SCHEDULE: &str = "_cn.at/activity/revoke_schedule";
pub const MAX_BODY_BYTES: usize = 65536;

macro_rules! wire_enum {
    ($name:ident { $($variant:ident => $label:literal),+ }) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
        pub enum $name { $(#[serde(rename=$label)] $variant),+ }
        impl $name {
            pub fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $label),+ }
            }
        }
    };
}

wire_enum!(PublishMode { StatusOnly => "status_only", WithBody => "with_body" });
wire_enum!(ActivityKind { Briefing => "briefing", NeedsYou => "needs_you", Done => "done", Failed => "failed" });
wire_enum!(ActionResolution { Approved => "approved", Denied => "denied", TimedOut => "timed_out", Cancelled => "cancelled" });

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RegisterGrant {
    pub schedule_id: String,
    pub publish_auth_epoch: i64,
    pub expected_revoke_version: i64,
    pub publish_mode: PublishMode,
    pub allow_followup: bool,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RevokeSchedule {
    pub schedule_id: String,
    pub revoked_up_to_auth_epoch: i64,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ResolveAction {
    pub action_id: String,
    pub resolution: ActionResolution,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PublishActivity {
    pub payload: ActivityPublishPayload,
    pub content_sha256: String,
}

/// 仅含标量。按线上键名字典序声明，直接序列化结构体，避免受 Map 的 preserve_order 影响。
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ActivityPublishPayload {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body_markdown: Option<String>,
    pub body_truncated: bool,
    pub kind: ActivityKind,
    pub occurred_at_ms: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin_session_id: Option<String>,
    pub original_bytes: i32,
    pub project_alias: String,
    pub project_id: String,
    pub publish_auth_epoch: i64,
    pub publish_mode: PublishMode,
    pub schedule_id: String,
    pub source_event_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stats_window_label: Option<String>,
    pub summary: String,
    pub title: String,
}

pub fn valid_activity_id(id: &str) -> bool {
    !id.trim().is_empty() && id.len() <= 512 && !id.chars().any(char::is_control)
}

impl ActivityPublishPayload {
    pub fn is_valid(&self) -> bool {
        let briefing = self.kind == ActivityKind::Briefing;
        let action = self.kind == ActivityKind::NeedsYou;
        let ids = [&self.project_id, &self.schedule_id, &self.source_event_id];
        if self.publish_auth_epoch < 1
            || self.publish_auth_epoch == i64::MAX
            || self.occurred_at_ms < 1
            || !ids.into_iter().all(|s| valid_activity_id(s))
            || action != self.action_id.is_some()
            || briefing != self.origin_session_id.is_some()
            || !self.action_id.as_deref().is_none_or(valid_activity_id)
            || !self
                .origin_session_id
                .as_deref()
                .is_none_or(valid_activity_id)
            || self.title.trim().is_empty()
            || self.project_alias.chars().count() > 80
            || self.title.chars().count() > 80
            || self.summary.chars().count() > 500
            || self
                .stats_window_label
                .as_ref()
                .is_some_and(|s| s.chars().count() > 256)
            || [&self.title, &self.project_alias, &self.summary]
                .into_iter()
                .chain(&self.stats_window_label)
                .any(|s| s.contains('\0'))
        {
            return false;
        }
        if !briefing || self.publish_mode == PublishMode::StatusOnly {
            return self.body_markdown.is_none()
                && !self.body_truncated
                && self.original_bytes == 0;
        }
        self.body_markdown.as_ref().is_some_and(|body| {
            !body.trim().is_empty()
                && !body.contains('\0')
                && body.len() <= MAX_BODY_BYTES
                && if self.body_truncated {
                    self.original_bytes > MAX_BODY_BYTES as i32 && body.len() >= MAX_BODY_BYTES - 3
                } else {
                    self.original_bytes == body.len() as i32
                }
        })
    }
}

pub fn canonical_activity_digest(payload: &ActivityPublishPayload) -> String {
    let bytes = serde_json::to_vec(payload).expect("scalar activity fields serialize to JSON");
    format!("{:x}", Sha256::digest(bytes))
}

/// Hub 在已鉴权的连接上提供收件账号。标签只用于展示，不能替代绑定标识。
pub const META_ACTIVITY_RECIPIENT: &str = "cn.at/activity.recipient";
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ActivityRecipient {
    pub agent_id: String,
    pub hub_user_id: String,
    pub owner_account_label: String,
    pub lease_epoch: u64,
}

/// 用全局不复用的绑定与事件原文派生回执（UUIDv8），便于双方独立核验首个 ACK。
pub fn activity_receipt_id(agent: &str, event: &str) -> String {
    let input =
        serde_json::to_vec(&("cn.at/activity.v0", agent, event)).expect("strings serialize");
    let digest = Sha256::digest(input);
    let mut id = [0u8; 16];
    id.copy_from_slice(&digest[..16]);
    id[6] = (id[6] & 0x0f) | 0x80;
    id[8] = (id[8] & 0x3f) | 0x80;
    let hex = crate::crypto::encode_hex_lower(&id);
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AgentCapabilities, ClientCapabilities, negotiate_capabilities};

    #[test]
    fn digest_vectors_and_purity() {
        let vectors: Vec<serde_json::Value> =
            serde_json::from_str(include_str!("../../../../spec/vectors/activity_v0.json"))
                .unwrap();
        for v in vectors {
            let mut p: ActivityPublishPayload = serde_json::from_value(v["input"].clone()).unwrap();
            assert!(p.is_valid());
            assert_eq!(canonical_activity_digest(&p), v["sha256"]);
            assert_eq!(serde_json::to_string(&p).unwrap(), v["canonical"]);
            p.body_markdown = Some("forbidden".into());
            p.publish_mode = PublishMode::StatusOnly;
            assert!(!p.is_valid());
            p.body_markdown = None;
            p.publish_mode = PublishMode::WithBody;
            assert!(!p.is_valid());
        }
    }

    #[test]
    fn extensions_negotiate_independently() {
        let caps = [
            CAP_ACTIVITY_PUBLISH,
            CAP_BRIEFINGS_FOLLOWUP,
            CAP_SCHEDULES_DRAFT,
            CAP_AWAY,
            CAP_MEMORY,
        ];
        for i in 0..32 {
            for j in 0..32 {
                let mut c = ClientCapabilities::default();
                let mut a = AgentCapabilities::default();
                for (bit, key) in caps.iter().enumerate() {
                    if i & (1 << bit) != 0 {
                        c.meta.insert(key.to_string(), true.into());
                    }
                    if j & (1 << bit) != 0 {
                        a.meta.insert(key.to_string(), true.into());
                    }
                }
                let n = negotiate_capabilities(&c, &a);
                assert_eq!(
                    [
                        n.activity_publish,
                        n.briefings_followup,
                        n.schedules_draft,
                        n.away,
                        n.memory,
                    ],
                    [1, 2, 4, 8, 16].map(|b| i & j & b != 0)
                );
                assert!(!n.skills && !n.connectors && !n.attachments);
            }
        }
        // 校验附件、技能、连接器与问答历史独立协商，不与其他扩展互相激活
        for cap in [
            CAP_SKILLS,
            CAP_CONNECTORS,
            CAP_ATTACHMENTS,
            CAP_SESSION_HISTORY,
        ] {
            let mut c = ClientCapabilities::default();
            let mut a = AgentCapabilities::default();
            a.meta.insert(cap.to_string(), true.into());
            assert_eq!(negotiate_capabilities(&c, &a), Default::default());
            a.meta.remove(cap);
            c.meta.insert(cap.to_string(), true.into());
            assert_eq!(negotiate_capabilities(&c, &a), Default::default());
            a.meta.insert(cap.to_string(), true.into());
            let n = negotiate_capabilities(&c, &a);
            assert_eq!(n.skills, cap == CAP_SKILLS);
            assert_eq!(n.session_history, cap == CAP_SESSION_HISTORY);
            assert_eq!(n.connectors, cap == CAP_CONNECTORS);
            assert_eq!(n.attachments, cap == CAP_ATTACHMENTS);
            assert!(!n.away && !n.memory && !n.schedules_draft && !n.activity_publish);
        }
    }
}

pub const PREPARE_FOLLOWUP: &str = "_cn.at/briefings/prepare_followup_session";
pub const FOLLOWUP_SCOPE: &str = "briefing_followup";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FollowupTarget {
    pub briefing_id: String,
    pub project_id: String,
    pub source_event_id: String,
    pub publish_auth_epoch: i64,
    pub content_sha256: String,
}
impl FollowupTarget {
    pub fn valid(&self) -> bool {
        [&self.briefing_id, &self.project_id, &self.source_event_id]
            .iter()
            .all(|s| valid_activity_id(s))
            && (1..i64::MAX).contains(&self.publish_auth_epoch)
            && self.content_sha256.len() == 64
            && self
                .content_sha256
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum FinalReceipt {
    Room(u64),
    Followup,
}
impl FinalReceipt {
    pub fn parse(v: &serde_json::Value, id: &str, followup: bool) -> Option<Self> {
        if v.get("deliveryId").is_some_and(|value| value != id) {
            return None;
        }
        if !followup {
            if v.get("scope").is_some() || v.get("followupSeq").is_some() {
                return None;
            }
            return v["msgSeq"].as_u64().filter(|&n| n > 0).map(Self::Room);
        }
        if v["scope"] != FOLLOWUP_SCOPE || v["deliveryId"] != id || v.get("msgSeq").is_some() {
            return None;
        }
        let valid = match (v.get("status"), v.get("followupSeq")) {
            (None, Some(n)) => n.as_u64().is_some_and(|n| n > 0),
            (Some(s), None) => matches!(s.as_str(), Some("revoked_discarded" | "finalized_purged")),
            _ => false,
        };
        valid.then_some(Self::Followup)
    }
}

mod schedules;
pub use schedules::*;

mod away;
pub use away::*;

mod history;
pub use history::*;
mod memory;
pub use memory::*;

mod skills;
pub use skills::*;

mod connectors;
pub use connectors::*;

mod attachments;
pub use attachments::*;

pub mod controls;
pub use controls::*;
