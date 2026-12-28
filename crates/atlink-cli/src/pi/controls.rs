use super::*;
use crate::acp_runtime::{
    controls::{choice, command_list},
    native::{choices, efforts},
};
use atlink_core::wire::ext::SessionControlsSnapshot;
impl PiBackend {
    pub(super) fn controls(&mut self, project: &str, id: &str) -> Result<Value> {
        let cwd = self.cfg.projects.get(project).cloned().ok_or_else(error)?;
        if self.routes.get(id) != Some(&cwd) {
            return Err(error());
        }
        self.ensure_active(id, &cwd)?;
        let rpc = self.rpc_for(&cwd)?;
        let state = rpc.call("get_state", json!({}))?;
        if state["sessionId"] != id || state["isStreaming"] == true {
            return Err(error());
        }
        let data = rpc.call("get_available_models", json!({}))?;
        let models = choices(
            data["models"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|item| {
                    let model = item["id"].as_str()?;
                    let provider = item["provider"].as_str().filter(|s| !s.contains('/'))?;
                    let selected =
                        state["model"]["id"] == model && state["model"]["provider"] == provider;
                    choice(
                        &format!("{provider}/{model}"),
                        item["name"].as_str().unwrap_or(model),
                        selected,
                    )
                })
                .take(128)
                .collect(),
        );
        let levels = rpc
            .call("get_available_thinking_levels", json!({}))
            .unwrap_or_default();
        let commands = rpc.call("get_commands", json!({})).unwrap_or_default();
        Ok(json!(SessionControlsSnapshot {
            models,
            commands: command_list(&commands["commands"]),
            reasoning_effort: efforts(&levels["levels"], state["thinkingLevel"].as_str()),
            ..Default::default()
        }))
    }
}
