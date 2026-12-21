//! 仅选择本机预设。作用域绑定虚拟项目，禁止任意命令、路径和用户自定义规则。
use super::*;

pub const CAP_AWAY: &str = "cn.at/away";
pub const AWAY_GET: &str = "_cn.at/away/get";
pub const AWAY_SET: &str = "_cn.at/away/set";
pub fn away_method(method: &str) -> bool {
    matches!(method, AWAY_GET | AWAY_SET)
}
pub fn scoped_method(method: &str) -> bool {
    schedule_method(method)
        || away_method(method)
        || memory_method(method)
        || method == HISTORY_READ
        || library_method(method)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AwayProfile {
    Strict,
    ReadOnly,
    Reports,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AwayQuery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AwayChange {
    pub project_id: String,
    pub revision: String,
    pub profile: AwayProfile,
    pub minutes: u16,
}

impl AwayChange {
    pub fn valid(&self) -> bool {
        crate::validate_project_id(&self.project_id).is_ok()
            && valid_activity_id(&self.revision)
            && match self.profile {
                AwayProfile::Strict => self.minutes == 0,
                _ => matches!(self.minutes, 15 | 30 | 60),
            }
    }
}

#[test]
fn away_permits_only_fixed_presets_and_durations() {
    use serde_json::{from_value, json};
    let mut p = json!({"projectId":"p","revision":"v1","profile":"reports","minutes":15});
    let ok = |v| from_value::<AwayChange>(v).is_ok_and(|c| c.valid());
    assert!(ok(p.clone()));
    for (key, value) in [
        ("minutes", json!(0)),
        ("minutes", json!(61)),
        ("profile", json!("strict")),
        ("profile", json!("full_access")),
        ("projectId", json!("../p")),
        ("command", json!("extra")),
    ] {
        let mut q = p.clone();
        q[key] = value;
        assert!(!ok(q));
    }
    p["profile"] = json!("strict");
    p["minutes"] = json!(0);
    assert!(ok(p));
    assert!(!schedule_method(AWAY_SET));
    assert!(!away_method(SCHEDULE_CREATE));
}
