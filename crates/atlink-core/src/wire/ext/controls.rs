//! 会话控制与运行中追加指令。连接租约由当前 WS 绑定。
use super::*;

pub const CAP_SESSION_CONTROLS: &str = "cn.at/session.controls";
pub const CAP_TURN_STEER: &str = "cn.at/turn.steer";
pub const METHOD_SESSION_CONTROLS: &str = "_cn.at/session/controls";
pub const METHOD_SESSION_SET_CONTROL: &str = "_cn.at/session/set_control";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ControlChoice {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub selected: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContextUsage {
    pub used: u64,
    pub limit: u64,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionControlsSnapshot {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub models: Option<Vec<ControlChoice>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modes: Option<Vec<ControlChoice>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<Vec<ControlChoice>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commands: Option<Vec<ControlChoice>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_usage: Option<ContextUsage>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionControlsQuery {
    pub project_id: String,
    pub session_id: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SetSessionControl {
    pub project_id: String,
    pub session_id: String,
    pub key: String,
    pub value: String,
}

impl SetSessionControl {
    pub fn valid(&self) -> bool {
        crate::validate_project_id(&self.project_id).is_ok()
            && valid_activity_id(&self.session_id)
            && matches!(self.key.as_str(), "model" | "mode" | "reasoningEffort")
            && valid_activity_id(&self.value)
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SteerParams {
    pub session_id: String,
    pub turn_token: String,
    pub text: String,
    pub client_msg_id: String,
}

impl SteerParams {
    pub fn valid(&self) -> bool {
        [&self.session_id, &self.turn_token, &self.client_msg_id]
            .into_iter()
            .all(|s| valid_activity_id(s))
            && !self.text.trim().is_empty()
            && self.text.len() <= 16384
            && !self.text.contains('\0')
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::{AgentCapabilities, ClientCapabilities, negotiate_capabilities};
    use serde_json::{Value, from_value, json};

    #[test]
    fn vectors_and_strict_fields() {
        let v: Value = serde_json::from_str(include_str!(
            "../../../../../spec/vectors/session_controls_v0.json"
        ))
        .unwrap();
        let snap: SessionControlsSnapshot = from_value(v["controls"].clone()).unwrap();
        assert_eq!(json!(snap), v["controls"]);
        assert!(
            from_value::<SetSessionControl>(v[METHOD_SESSION_SET_CONTROL].clone())
                .unwrap()
                .valid()
        );
        let mut steer = v[crate::wire::METHOD_STEER].clone();
        assert!(from_value::<SteerParams>(steer.clone()).unwrap().valid());
        steer["extra"] = json!(true);
        assert!(from_value::<SteerParams>(steer).is_err());
    }

    #[test]
    fn capabilities_are_independent() {
        for bits in 0..16 {
            let mut c = ClientCapabilities::default();
            let mut a = AgentCapabilities::default();
            for (i, key) in [CAP_SESSION_CONTROLS, CAP_TURN_STEER].iter().enumerate() {
                c.meta.insert(key.to_string(), json!(bits & (1 << i) != 0));
                a.meta.insert(key.to_string(), json!(bits & (4 << i) != 0));
            }
            let n = negotiate_capabilities(&c, &a);
            assert_eq!(
                (n.session_controls, n.turn_steer),
                (bits & 5 == 5, bits & 10 == 10)
            );
        }
    }
}
