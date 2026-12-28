use super::*;

impl Config {
    pub(super) fn sessions_for(&self, rpc: &mut Rpc, cwd: &str) -> Result<Vec<SessionMetadata>> {
        if self.spec.kind == JobKind::Gemini
            && !rpc.init["agentCapabilities"]["sessionCapabilities"]["list"].is_object()
        {
            return self.list_disk(cwd);
        }
        history::list(rpc, cwd, self.spec)
    }
}

pub(super) fn is_child(v: &Value) -> bool {
    !v["_meta"]["opencode/child-session"].is_null()
}

impl SimpleAcpBackend {
    pub(crate) fn rpc(&mut self) -> Result<&mut Rpc> {
        let cwd = self
            .active_cwd
            .clone()
            .or_else(|| self.cfg.projects.values().next().cloned())
            .ok_or_else(|| err(self.cfg.spec))?;
        self.rpc_for(&cwd)
    }
    pub(super) fn rpc_for(&mut self, cwd: &str) -> Result<&mut Rpc> {
        let spec = self.cfg.spec;
        if self.rpc.as_mut().is_some_and(Rpc::exited) || self.active_cwd.as_deref() != Some(cwd) {
            self.rpc = None;
            self.cfg.empty.lock().unwrap().clear();
        }
        if self.rpc.is_none() {
            self.rpc = Some(self.cfg.open(Some(cwd))?);
            self.active_cwd = Some(cwd.into());
        }
        self.rpc.as_mut().ok_or_else(|| err(spec))
    }
    pub(super) fn verify_route(&mut self, id: &str, cwd: &str) -> Result<()> {
        if self.cfg.projects.len() == 1 || self.routes.get(id).is_some_and(|dir| dir == cwd) {
            return Ok(());
        }
        let cfg = self.cfg.clone();
        if cfg
            .sessions_for(self.rpc_for(cwd)?, cwd)?
            .iter()
            .any(|s| s.session_id == id)
        {
            return Ok(());
        }
        Err(err(cfg.spec))
    }
    pub(super) fn bind(&mut self, cwd: String, id: String) -> Result<Value> {
        if self.routes.get(&id).is_some_and(|old| old != &cwd) {
            return Err(err(self.cfg.spec));
        }
        self.routes.insert(id.clone(), cwd.clone());
        self.selected.insert(cwd, id.clone());
        Ok(json!({"sessionId":id}))
    }
    pub(super) fn attach(&mut self, method: &str, id: &str, cwd: &str) -> Result<u64> {
        let cfg = self.cfg.clone();
        let rpc = self.rpc_for(cwd)?;
        let params = json!({"sessionId":id,"cwd":cwd,"mcpServers":[]});
        if cfg.spec.kind == JobKind::Grok {
            let result = rpc.call(method, params)?;
            grok_replay::check_session(&result, id, cwd)?;
            return grok_replay::turn_count(&result).ok_or_else(|| err(cfg.spec));
        }
        if rpc.needs_local_history() {
            rpc.call("session/resume", params)?;
            rpc.loaded.insert(id.into());
            return cfg
                .deliveries
                .as_ref()
                .map_or(Ok(0), |d| d.next_turn_index(id));
        }
        history::load_and_count(rpc, id, cwd)
    }
    pub(super) fn ensure_loaded(&mut self, id: &str, cwd: &str) -> Result<u64> {
        if self.cfg.spec.kind == JobKind::Grok || !self.rpc_for(cwd)?.loaded.contains(id) {
            let count = self.attach("session/resume", id, cwd)?;
            self.turn_counts.insert(id.into(), count);
        }
        Ok(self.turn_counts.get(id).copied().unwrap_or(0))
    }
}
