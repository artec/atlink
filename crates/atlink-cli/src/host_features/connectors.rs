use super::*;
use crate::artifacts::read_file;
const INVALID: (i64, &str) = (400, "invalid_connector");
impl Host {
    pub(super) fn handle_connectors(&self, m: &str, p: Value) -> Reply {
        let (id, name) = match m {
            CONNECTOR_LIST => {
                let q: ConnectorListRequest = serde_json::from_value(p).map_err(|_| INVALID)?;
                if !q.valid() {
                    return Err(INVALID);
                }
                let Some(id) = q.project_id else {
                    return Ok(json!({"projects":self.projects(|_|true)}));
                };
                (id, None)
            }
            CONNECTOR_GET => {
                let q: ConnectorGetRequest = serde_json::from_value(p).map_err(|_| INVALID)?;
                if !q.valid() {
                    return Err(INVALID);
                }
                (q.project_id, Some(q.name))
            }
            _ => return Err(INVALID),
        };
        let g = self.project(&id).map_err(|_| (403, "connector_denied"))?;
        let items = read_file(Path::new(&g.host_dir), Path::new(".mcp.json"), 256 * 1024)
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .map(|v| project_items(&v))
            .unwrap_or_default();
        if let Some(name) = name {
            return items
                .into_iter()
                .find(|v| v["name"] == name)
                .ok_or((404, "connector_not_found"));
        }
        Ok(json!({"items":items}))
    }
}

fn project_items(v: &Value) -> Vec<Value> {
    let Some(map) = v["mcpServers"].as_object() else {
        return vec![];
    };
    map.iter()
        .filter(|(name, _)| valid_connector_name(name))
        .take(64)
        .map(|(name, server)| {
            let transport = if server.get("command").is_some() {
                "local"
            } else if server.get("url").is_some() {
                "remote"
            } else {
                "unknown"
            };
            // 禁止为了刷新而启动用户命令、读取环境变量值或访问远端 URL。
            let disabled = server["disabled"] == true || server["enabled"] == false;
            let saved = ["headers", "env"]
                .iter()
                .filter_map(|field| server[field].as_object())
                .flat_map(|fields| fields.iter())
                .any(|(k, v)| {
                    atlink_core::wire::contains_credentials(&format!("{k}="))
                        && v.as_str()
                            .is_some_and(|value| !value.is_empty() && !value.contains('$'))
                });
            json!({"name":name,"scope":"project","relation":"project",
            "availability":if disabled{"not_connected"}else{"unknown"},
            "transport":transport,"credentials":if saved{"saved"}else{"unknown"}})
        })
        .collect()
}

#[test]
fn projection_never_includes_config() {
    let raw = json!({"mcpServers":{"docs":{"command":"/Users/abc","env":{"AUTH":"Bearer abc"}}}});
    assert!(reject_outbound_secrets(&raw).is_err());
    let items = project_items(&raw);
    assert_eq!(items[0]["name"], "docs");
    assert_eq!(items[0]["credentials"], "saved");
    assert_eq!(
        project_items(&json!({"mcpServers":{"docs":{"disabled":true}}}))[0]["availability"],
        "not_connected"
    );
    assert!(reject_outbound_secrets(&json!(items)).is_ok());
    assert!(
        reject_outbound_secrets(&json!(project_items(
            &json!({"mcpServers":{"sk-secret":{}}})
        )))
        .is_err()
    );
}
