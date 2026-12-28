use super::*;
use crate::acp_runtime::native::Catalog;

impl CodexBackend {
    pub(super) fn controls(&mut self, project: &str, id: &str) -> Result<Value> {
        let cwd = self.cfg.projects.get(project).ok_or_else(error)?;
        if self.routes.get(id) != Some(cwd) {
            return Err(error());
        }
        if self.catalog.is_none() {
            let rpc = self.rpc()?;
            let result = rpc.call("model/list", json!({"limit":100}))?;
            let modes = rpc
                .call("collaborationMode/list", json!({}))
                .unwrap_or_default();
            self.catalog = Some(Catalog {
                models: result["data"].clone(),
                modes: modes["data"].clone(),
                commands: Value::Null,
            });
        }
        let catalog = self.catalog.as_ref().ok_or_else(error)?;
        let sel = self
            .settings
            .entry(id.into())
            .or_insert_with(|| catalog.defaults());
        let mut snapshot = catalog.snapshot(sel);
        if sel.model.is_none() {
            snapshot.as_object_mut().unwrap().remove("modes");
        }
        if let Some(usage) = self.rpc.as_ref().and_then(|r| r.usage.get(id)) {
            snapshot["contextUsage"] = usage.clone();
        }
        Ok(snapshot)
    }
}
