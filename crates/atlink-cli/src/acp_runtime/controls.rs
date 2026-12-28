//! 标准 ACP 控制项白名单转换。选项值必须来自这次会话的实际声明。
use super::*;
use atlink_core::wire::ext::{
    ContextUsage, ControlChoice, SessionControlsSnapshot, SetSessionControl,
};

#[derive(Default)]
pub(crate) struct Controls {
    sessions: HashMap<String, State>,
}

#[derive(Default)]
struct State {
    snapshot: SessionControlsSnapshot,
    config: HashMap<&'static str, String>,
}

pub(crate) fn denied() -> ClientError {
    ClientError::Backend("control_denied".into())
}

pub(crate) fn safe(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    !s.trim().is_empty()
        && s.len() <= 128
        && !s.chars().any(char::is_control)
        && !s.starts_with(['/', '.', '~', '-'])
        && !s.contains(['\\', '='])
        && !atlink_core::wire::contains_credentials(s)
        && s.split_once(':').is_none_or(|(model, tag)| {
            model.len() > 1
                && !tag.is_empty()
                && tag
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b'_'))
                && !matches!(
                    model.to_ascii_lowercase().as_str(),
                    "data" | "file" | "http" | "https" | "javascript" | "mailto" | "ssh"
                )
        })
        && ![
            "bearer", "sk-", "token", "password", "secret", "api_key", "key=", "..", "$home",
        ]
        .iter()
        .any(|x| lower.contains(x))
}

pub(crate) fn choice(id: &str, label: &str, selected: bool) -> Option<ControlChoice> {
    if !safe(id) {
        return None;
    }
    Some(ControlChoice {
        id: id.into(),
        label: if safe(label) { label } else { id }.into(),
        selected,
    })
}

pub(crate) fn allowed_mode(id: &str) -> bool {
    matches!(
        id,
        "default" | "ask" | "plan" | "normal" | "read_only" | "readonly" | "read-only"
    )
}

pub(crate) fn command_list(v: &Value) -> Option<Vec<ControlChoice>> {
    let rows: Vec<_> = v
        .as_array()?
        .iter()
        .filter_map(|item| {
            let name = item
                .as_str()
                .or_else(|| item["name"].as_str())?
                .trim_start_matches('/');
            if !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
            {
                return None;
            }
            choice(name, name, false)
        })
        .take(64)
        .collect();
    (!rows.is_empty()).then_some(rows)
}

fn set_selected(items: &mut Option<Vec<ControlChoice>>, id: &str) {
    for item in items.iter_mut().flatten() {
        item.selected = item.id == id;
    }
}

impl State {
    fn options(&mut self, key: &str) -> Option<&mut Option<Vec<ControlChoice>>> {
        match key {
            "model" => Some(&mut self.snapshot.models),
            "mode" => Some(&mut self.snapshot.modes),
            "reasoningEffort" => Some(&mut self.snapshot.reasoning_effort),
            _ => None,
        }
    }
    fn set_choices(&mut self, key: &str, items: &Value, id_key: &str, selected: &Value) {
        let Some(arr) = items.as_array() else {
            return;
        };
        let choices: Vec<_> = arr
            .iter()
            .filter_map(|i| {
                let id = i[id_key].as_str()?;
                if key == "mode" && !allowed_mode(id) {
                    return None;
                }
                choice(id, i["name"].as_str().unwrap_or(id), selected == id)
            })
            .take(128)
            .collect();
        if let Some(target) = self.options(key) {
            *target = (!choices.is_empty()).then_some(choices);
        }
    }
    fn update(&mut self, v: &Value) {
        let models = &v["models"];
        self.set_choices(
            "model",
            &models["availableModels"],
            "modelId",
            &models["currentModelId"],
        );
        let modes = &v["modes"];
        self.set_choices(
            "mode",
            &modes["availableModes"],
            "id",
            &modes["currentModeId"],
        );
        if let Some(options) = v["configOptions"].as_array() {
            for k in self.config.keys().copied().collect::<Vec<_>>() {
                if let Some(slot) = self.options(k) {
                    *slot = None;
                }
            }
            self.config.clear();
            for item in options {
                let Some(id) = item["id"].as_str().filter(|s| safe(s)) else {
                    continue;
                };
                let key = match item["category"].as_str().unwrap_or(id) {
                    "model" => "model",
                    "mode" => "mode",
                    "thought_level" | "reasoning_effort" | "reasoningEffort" => "reasoningEffort",
                    _ => continue,
                };
                if item["type"] != "select" {
                    continue;
                }
                self.config.insert(key, id.into());
                self.set_choices(key, &item["options"], "value", &item["currentValue"]);
            }
        }
        if let Some(id) = v["currentModeId"].as_str() {
            set_selected(&mut self.snapshot.modes, id);
        }
        if v["availableCommands"].is_array() {
            self.snapshot.commands = command_list(&v["availableCommands"]);
        }
        if let (Some(used), Some(limit)) =
            (v["used"].as_u64(), v["size"].as_u64().filter(|n| *n > 0))
        {
            self.snapshot.context_usage = Some(ContextUsage { used, limit });
        }
    }
}

impl Controls {
    pub(crate) fn update(&mut self, id: &str, v: &Value) {
        if !id.is_empty() && (self.sessions.len() < 512 || self.sessions.contains_key(id)) {
            self.sessions.entry(id.to_owned()).or_default().update(v);
        }
    }
    pub(crate) fn snapshot(&self, id: &str) -> Value {
        self.sessions
            .get(id)
            .map_or_else(|| json!({}), |s| json!(s.snapshot))
    }
    pub(crate) fn request(&mut self, p: &SetSessionControl) -> Result<(&'static str, Value)> {
        let id = &p.session_id;
        let state = self.sessions.get_mut(id).ok_or_else(denied)?;
        if !p.valid()
            || !state
                .options(&p.key)
                .and_then(|x| x.as_ref())
                .is_some_and(|xs| xs.iter().any(|x| x.id == p.value))
        {
            return Err(denied());
        }
        if let Some(config) = state.config.get(p.key.as_str()) {
            return Ok((
                "session/set_config_option",
                json!({"sessionId":id,"configId":config,"value":p.value}),
            ));
        }
        match p.key.as_str() {
            "model" => Ok((
                "session/set_model",
                json!({"sessionId":id,"modelId":p.value}),
            )),
            "mode" => Ok(("session/set_mode", json!({"sessionId":id,"modeId":p.value}))),
            _ => Err(denied()),
        }
    }
    pub(crate) fn saved(&mut self, p: &SetSessionControl, result: &Value) -> Value {
        if let Some(state) = self.sessions.get_mut(&p.session_id) {
            if let Some(slot) = state.options(&p.key) {
                set_selected(slot, &p.value);
            }
            state.update(result);
        }
        self.snapshot(&p.session_id)
    }
}

impl SimpleAcpBackend {
    pub(super) fn scoped(&mut self, project: &str, id: &str) -> Result<&mut Rpc> {
        let path = self.cfg.projects.get(project).cloned().ok_or_else(denied)?;
        if self.routes.get(id) != Some(&path) {
            return Err(denied());
        }
        self.rpc_for(&path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn session_options_are_scoped_fail_closed_and_refresh() {
        let mut state = Controls::default();
        state.update("a",&json!({"configOptions":[{"category":"mode","id":"permission","type":"select","currentValue":"ask","options":[{"value":"ask"},{"value":"plan"},{"value":"bypassPermissions"}]}],"availableCommands":[{"name":"compact"}],"used":10,"size":100}));
        let mut q = SetSessionControl {
            project_id: "project".into(),
            session_id: "b".into(),
            key: "mode".into(),
            value: "plan".into(),
        };
        assert!(state.request(&q).is_err());
        q.session_id = "a".into();
        let (method, p) = state.request(&q).unwrap();
        assert_eq!(method, "session/set_config_option");
        assert_eq!(p["configId"], "permission");
        let v = state.saved(&q, &json!({}));
        assert_eq!(v["modes"][1]["selected"], true);
        assert_eq!(v["commands"][0]["id"], "compact");
        assert_eq!(v["contextUsage"]["limit"], 100);
        q.value = "bypassPermissions".into();
        assert!(state.request(&q).is_err());
        state.update("a", &json!({"configOptions":[]}));
        assert!(state.snapshot("a")["modes"].is_null());
    }
}

#[test]
fn review_model_tags() {
    for id in ["qwen2.5:7b", "deepseek-r1:14b", "llama3:8b-instruct"] {
        assert!(safe(id));
    }
    for bad in [
        "https://bad",
        "data:abc",
        "file:/tmp/f",
        "C:/tmp",
        "javascript:x",
    ] {
        assert!(!safe(bad));
    }
}
