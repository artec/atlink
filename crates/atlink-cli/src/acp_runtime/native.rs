//! 非 ACP 协议的会话控制。只把 CLI 返回的可选项映射到有界快照。
use super::{Result, controls::*};
use atlink_core::wire::ext::{ControlChoice, SessionControlsSnapshot, SetSessionControl};
use serde_json::{Value, json};

#[derive(Clone, Default)]
pub(crate) struct Selection {
    pub model: Option<String>,
    pub mode: Option<String>,
    pub effort: Option<String>,
}
impl Selection {
    pub fn set(&mut self, p: &SetSessionControl, snapshot: &Value) -> Result<()> {
        let key = match p.key.as_str() {
            "model" => "models",
            "mode" => "modes",
            "reasoningEffort" => "reasoningEffort",
            _ => return Err(denied()),
        };
        if !p.valid()
            || !snapshot[key]
                .as_array()
                .is_some_and(|items| items.iter().any(|x| x["id"] == p.value))
        {
            return Err(denied());
        }
        match key {
            "models" => {
                self.model = Some(p.value.clone());
                self.effort = None;
            }
            "modes" => self.mode = Some(p.value.clone()),
            _ => self.effort = Some(p.value.clone()),
        }
        Ok(())
    }
    pub fn codex(&self, p: &mut Value) {
        if let Some(model) = &self.model {
            p["model"] = json!(model);
        }
        if let Some(effort) = &self.effort {
            p["effort"] = json!(effort);
        }
        if let (Some(mode), Some(model)) = (&self.mode, &self.model) {
            p["collaborationMode"] = json!({"mode":mode,"settings":{"model":model,"reasoning_effort":self.effort,"developer_instructions":null}});
        }
    }
    pub fn claude(&self, cmd: &mut std::process::Command) {
        cmd.args([
            "--permission-mode",
            self.mode.as_deref().unwrap_or("default"),
        ]);
        if let Some(model) = &self.model {
            cmd.args(["--model", model]);
        }
        if let Some(effort) = &self.effort {
            cmd.args(["--effort", effort]);
        }
    }
}

pub(crate) fn choices(rows: Vec<ControlChoice>) -> Option<Vec<ControlChoice>> {
    (!rows.is_empty()).then_some(rows)
}
pub(crate) fn efforts(rows: &Value, current: Option<&str>) -> Option<Vec<ControlChoice>> {
    choices(
        rows.as_array()?
            .iter()
            .filter_map(|x| {
                let id = x.as_str().or_else(|| x["reasoningEffort"].as_str())?;
                choice(id, id, current == Some(id))
            })
            .take(16)
            .collect(),
    )
}

#[derive(Default)]
pub(crate) struct Catalog {
    pub models: Value,
    pub modes: Value,
    pub commands: Value,
}
impl Catalog {
    pub fn snapshot(&self, sel: &Selection) -> Value {
        let mut view = SessionControlsSnapshot::default();
        let mut models = Vec::new();
        for m in self.models.as_array().into_iter().flatten().take(128) {
            let Some(id) = model_id(m) else { continue };
            let selected = sel.model.as_deref() == Some(id);
            let Some(item) = choice(id, m["displayName"].as_str().unwrap_or(id), selected) else {
                continue;
            };
            models.push(item);
            if selected {
                let levels = m
                    .get("supportedEffortLevels")
                    .unwrap_or(&m["supportedReasoningEfforts"]);
                view.reasoning_effort = efforts(levels, sel.effort.as_deref());
            }
        }
        view.models = choices(models);
        view.modes = choices(
            self.modes
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|m| {
                    let id = m["mode"].as_str()?;
                    if !allowed_mode(id) {
                        return None;
                    }
                    choice(
                        id,
                        m["name"].as_str().unwrap_or(id),
                        sel.mode.as_deref() == Some(id),
                    )
                })
                .take(12)
                .collect(),
        );
        view.commands = command_list(&self.commands);
        json!(view)
    }
    pub fn defaults(&self) -> Selection {
        let selected = self.models.as_array().and_then(|xs| {
            xs.iter()
                .find(|m| m["isDefault"] == true || m["value"] == "default")
        });
        Selection {
            model: selected
                .and_then(model_id)
                .filter(|s| safe(s))
                .map(String::from),
            effort: selected
                .and_then(|m| m["defaultReasoningEffort"].as_str())
                .filter(|s| safe(s))
                .map(String::from),
            mode: None,
        }
    }
}

fn model_id(m: &Value) -> Option<&str> {
    m["value"]
        .as_str()
        .or_else(|| m["model"].as_str())
        .or_else(|| m["id"].as_str())
}

#[test]
fn controls_are_from_catalog_and_apply_only_to_next_turn() {
    let catalog = Catalog {
        models: json!([{"model":"small","isDefault":true},{"model":"large","supportedReasoningEfforts":[{"reasoningEffort":"high"}]}]),
        ..Default::default()
    };
    let mut sel = catalog.defaults();
    let mut p = SetSessionControl {
        project_id: "p".into(),
        session_id: "s".into(),
        key: "model".into(),
        value: "fake".into(),
    };
    assert!(sel.set(&p, &catalog.snapshot(&sel)).is_err());
    p.value = "large".into();
    sel.set(&p, &catalog.snapshot(&sel)).unwrap();
    p.key = "reasoningEffort".into();
    p.value = "high".into();
    sel.set(&p, &catalog.snapshot(&sel)).unwrap();
    let mut turn = json!({});
    sel.codex(&mut turn);
    assert_eq!(turn, json!({"model":"large","effort":"high"}));
}
