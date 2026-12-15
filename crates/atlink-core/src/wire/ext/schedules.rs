//! Non-inference control surface. There are no activation, resume or approval methods.
use super::*;

pub const SCHEDULE_LIST: &str = "_cn.at/schedules/list";
pub const SCHEDULE_CREATE: &str = "_cn.at/schedules/create_draft";
pub const SCHEDULE_PAUSE: &str = "_cn.at/schedules/pause";
pub const SCHEDULE_DELETE: &str = "_cn.at/schedules/delete_draft";
pub const SCHEDULE_CONNECTION: &str = "cn.at/schedules.connection";

pub fn schedule_method(method: &str) -> bool {
    matches!(
        method,
        SCHEDULE_LIST | SCHEDULE_CREATE | SCHEDULE_PAUSE | SCHEDULE_DELETE
    )
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ScheduleConnection {
    pub agent_id: String,
    pub connection_id: String,
    pub lease_epoch: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ScheduleControl {
    pub connection: ScheduleConnection,
    pub rpc_id: String,
    pub expires_at_ms: u64,
    /// Hub snapshot for the bound agent, never supplied by an HTTP caller.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub active_grants: std::collections::BTreeMap<String, i64>,
    pub request: serde_json::Value,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum ScheduleTimeRule {
    OnceAt {
        at_ms: i64,
    },
    FixedInterval {
        anchor_ms: i64,
        every_ms: u64,
    },
    Daily {
        hour: u8,
        minute: u8,
        timezone: String,
    },
    Weekly {
        weekday: u8,
        hour: u8,
        minute: u8,
        timezone: String,
    },
}
impl ScheduleTimeRule {
    pub fn valid(&self) -> bool {
        let calendar =
            |h: u8, m: u8, t: &str| h < 24 && m < 60 && t.len() <= 128 && valid_activity_id(t);
        match self {
            Self::OnceAt { at_ms } => *at_ms > 0,
            Self::FixedInterval {
                every_ms,
                anchor_ms,
            } => *anchor_ms >= 0 && (1_000..=31_622_400_000).contains(every_ms),
            Self::Daily {
                hour,
                minute,
                timezone,
            } => calendar(*hour, *minute, timezone),
            Self::Weekly {
                weekday,
                hour,
                minute,
                timezone,
            } => (1..=7).contains(weekday) && calendar(*hour, *minute, timezone),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CreateScheduleDraft {
    pub project_id: String,
    pub client_request_id: String,
    pub requested_at_ms: i64,
    pub title: String,
    pub instruction: String,
    pub time: ScheduleTimeRule,
    #[serde(default)]
    pub previous_day: bool,
}
impl CreateScheduleDraft {
    pub fn valid(&self) -> bool {
        valid_activity_id(&self.project_id)
            && valid_activity_id(&self.client_request_id)
            && self.client_request_id.len() <= 128
            && valid_activity_id(&self.title)
            && self.title.len() <= 256
            && !self.instruction.trim().is_empty()
            && self.instruction.len() <= 16384
            && !self.instruction.contains('\0')
            && self.time.valid()
            && (!self.previous_day
                || matches!(
                    self.time,
                    ScheduleTimeRule::Daily { .. } | ScheduleTimeRule::Weekly { .. }
                ))
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ScheduleMutation {
    pub project_id: String,
    pub id: String,
    pub revision: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ScheduleList {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{from_value, json, to_value};
    #[test]
    fn schedule_wire_preserves_milliseconds_and_refuses_authority_fields() {
        let input = json!({"projectId":"p","clientRequestId":"r","requestedAtMs":1100,
            "title":"demo","instruction":"read","previousDay":false,
            "time":{"kind":"fixed_interval","anchorMs":1234,"everyMs":1500}});
        let draft: CreateScheduleDraft = from_value(input.clone()).unwrap();
        assert!(draft.valid());
        assert_eq!(to_value(draft).unwrap(), input);
        for field in [
            "budget",
            "session",
            "sessionId",
            "model",
            "modelProfile",
            "paidCalls",
            "confirm",
        ] {
            let mut v = input.clone();
            v[field] = json!(1);
            assert!(from_value::<CreateScheduleDraft>(v).is_err());
        }
        for (ms, ok) in [
            (999, false),
            (1000, true),
            (31622400000u64, true),
            (31622400001, false),
        ] {
            let mut v = input.clone();
            v["time"]["everyMs"] = json!(ms);
            assert_eq!(from_value::<CreateScheduleDraft>(v).unwrap().valid(), ok);
        }
        assert!(
            from_value::<ScheduleTimeRule>(
                json!({"kind":"weekly","weekday":[1,2],"hour":9,"minute":0,"timezone":"UTC"})
            )
            .is_err()
        );
        for method in ["confirm", "resume", "review", "delete"] {
            assert!(!schedule_method(&format!("_cn.at/schedules/{method}")));
        }
    }
}
