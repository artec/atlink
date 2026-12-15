//! 连接器只读状态。独立协商 `cn.at/connectors`。
//! 这里没有试连、没有工具列表，也没有配置原文。

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const CAP_CONNECTORS: &str = "cn.at/connectors";
pub const CONNECTOR_LIST: &str = "_cn.at/connectors/list";
pub const CONNECTOR_GET: &str = "_cn.at/connectors/get";

const FORBIDDEN_KEYS: &[&str] = &[
    "args",
    "authorization",
    "command",
    "config",
    "cwd",
    "env",
    "headers",
    "projectRoot",
    "project_root",
    "rawInput",
    "rawOutput",
    "secret",
    "token",
    "url",
];

pub fn connector_method(method: &str) -> bool {
    matches!(method, CONNECTOR_LIST | CONNECTOR_GET)
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ConnectorListRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ConnectorGetRequest {
    pub project_id: String,
    pub name: String,
}

pub fn valid_connector_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

impl ConnectorListRequest {
    pub fn valid(&self) -> bool {
        self.project_id
            .as_deref()
            .is_none_or(|id| crate::validate_project_id(id).is_ok())
    }
}

impl ConnectorGetRequest {
    pub fn valid(&self) -> bool {
        crate::validate_project_id(&self.project_id).is_ok() && valid_connector_name(&self.name)
    }
}

/// 出站前拒绝配置、凭据和本机路径。调用方应改返回「暂时不能显示」，不要把原文透出。
pub fn reject_outbound_secrets(value: &Value) -> Result<(), &'static str> {
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                if FORBIDDEN_KEYS.iter().any(|banned| key == *banned) {
                    return Err("outbound_secret");
                }
                reject_outbound_secrets(child)?;
            }
            Ok(())
        }
        Value::Array(items) => {
            for item in items {
                reject_outbound_secrets(item)?;
            }
            Ok(())
        }
        Value::String(text) => {
            if looks_like_secret(text) {
                Err("outbound_secret")
            } else {
                Ok(())
            }
        }
        _ => Ok(()),
    }
}

fn looks_like_secret(text: &str) -> bool {
    const MARKS: &[&str] = &[
        "/Users/",
        "/home/",
        "/private/",
        "/tmp/",
        "/var/",
        "C:/",
        "C:\\",
        "Bearer ",
        "sk-",
    ];
    MARKS.iter().any(|mark| text.contains(mark))
}

#[cfg(test)]
mod connector_protocol_tests {
    use super::*;
    use serde_json::{from_value, json};

    #[test]
    fn connector_requests_reject_config_fields_and_bad_names() {
        let list = json!({"projectId": "desk"});
        assert!(from_value::<ConnectorListRequest>(list.clone()).is_ok_and(|r| r.valid()));
        let mut extra = list;
        extra["env"] = json!({"TOKEN": "x"});
        assert!(from_value::<ConnectorListRequest>(extra).is_err());
        assert!(
            !ConnectorGetRequest {
                project_id: "desk".into(),
                name: "../tool".into(),
            }
            .valid()
        );
        assert!(connector_method(CONNECTOR_GET));
        assert!(!connector_method(super::super::SKILL_COMMIT));
    }

    #[test]
    fn outbound_scrub_blocks_commands_urls_and_home_paths() {
        let clean = json!({"items": [{"name": "docs", "hasCredentials": true}]});
        assert!(reject_outbound_secrets(&clean).is_ok());
        for leaked in [
            json!({"command": "npx"}),
            json!({"url": "https://example.test"}),
            json!({"note": "see /Users/me/key"}),
            json!({"note": "Bearer abcdefgh"}),
            json!({"note": "sk-abcdefghij"}),
        ] {
            assert!(reject_outbound_secrets(&leaked).is_err());
        }
    }
}
