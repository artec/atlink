//! 统一走 Configure 的认证、操作重放与修订检查；禁止从网页提交任意启动命令。
use super::*;
use crate::service::{approvals, projects, spec, supervise::runner_dir};
use atlink_client::{BoundIdentity, DeviceRegistrationRecord, RegistryClientOptions};

fn denied() -> ControlError {
    ControlError::new("invalid_instance", "助手无效或已撤销")
}

impl ServiceHost {
    pub(super) fn settings(&mut self, req: &ControlRequest) -> ControlResponse {
        let key = req.instance_key.as_deref().unwrap_or("");
        let result = match req.payload["action"].as_str() {
            Some("rename") => {
                self.rename(req.payload["machineLabel"].as_str().unwrap_or("").trim())
            }
            Some("projects") => self.update_projects(key, &req.payload),
            Some("answer") if self.slots.get(key).is_some_and(InstanceSlot::alive) => {
                approvals::answer(&runner_dir(&self.root, key), &req.payload)
            }
            Some("toggle") => self.toggle_instance(key, &req.payload),
            Some("reconnect") => self.reconnect(key, &req.payload),
            _ => Err(denied()),
        };
        match result {
            Ok(()) => {
                self.reload_slots();
                self.snapshot()
            }
            Err(e) => ControlResponse::err(self.config.revision, self.generation, e.code),
        }
    }

    fn update_projects(&mut self, key: &str, payload: &Value) -> Result<()> {
        let mut cfg = self.slots.get(key).ok_or_else(denied)?.spec.clone();
        let grants = serde_json::from_value(payload["projects"].clone())
            .map_err(|_| ControlError::new("invalid_spec", "授权表格式无效"))?;
        let timeout = payload["approvalTimeoutSecs"].as_u64().ok_or_else(denied)?;
        cfg.replace_projects(grants, timeout)?;
        self.persist()?;
        let dir = runner_dir(&self.root, key);
        spec::save_project_change(&self.root, &dir, &cfg)?;
        let slot = self.slots.get_mut(key).ok_or_else(denied)?;
        slot.spec = cfg;
        slot.start_failures = 0;
        slot.next_spawn_at = std::time::Instant::now();
        Ok(())
    }

    fn toggle_instance(&mut self, key: &str, payload: &Value) -> Result<()> {
        let enabled = payload["enabled"].as_bool().ok_or_else(denied)?;
        let slot = self.slots.get(key).ok_or_else(denied)?;
        let mut row =
            atlink_client::InstanceEnablement::load(&self.root, key).map_err(|_| denied())?;
        if key.is_empty()
            || row.instance_key != key
            || row.revoked
            || payload["adapterId"] != slot.spec.adapter_id
        {
            return Err(denied());
        }
        row.enabled = enabled;
        row.save(&self.root).map_err(|_| denied())?;
        if let Some(item) = self
            .config
            .instances
            .iter_mut()
            .find(|i| i.instance_key == key)
        {
            item.enabled = enabled
        }
        if !enabled {
            if let Some(slot) = self.slots.get_mut(key) {
                stop_slot(slot, "disabled")
            }
        } else if !self.config.paused {
            self.config.desired_state = "running".into();
        }
        self.persist()
    }

    fn profile_options(&self) -> Result<RegistryClientOptions> {
        let device =
            DeviceRegistrationRecord::load_from_state_dir(&self.root).map_err(|_| denied())?;
        Ok(RegistryClientOptions {
            allow_loopback: resume_allows_loopback(&self.root, &device.hub_url),
            hub_url: device.hub_url,
            state_dir: self.root.clone(),
        })
    }

    fn rename(&mut self, label: &str) -> Result<()> {
        if !projects::valid_name(label) {
            return Err(ControlError::new("invalid_name", "名称不可用"));
        }
        let opts = self.profile_options()?;
        atlink_client::registry::rename_registered_device(&opts, label)
            .map_err(|_| ControlError::new("rename_failed", "无法在云端修改电脑名称"))?;
        self.persist()?;
        atlink_client::atomic_write_0600(&self.root.join("computer-label"), label.as_bytes())
            .map_err(|_| ControlError::new("save_failed", "保存名称失败"))
    }

    fn reconnect(&mut self, key: &str, payload: &Value) -> Result<()> {
        let mut cfg = self.slots.get(key).ok_or_else(denied)?.spec.clone();
        let opts = self.profile_options()?;
        let entries = atlink_client::registry::device_candidates(&opts).map_err(|_| denied())?;
        let list = entries["assistants"].as_array().ok_or_else(denied)?;
        let dir = atlink_client::instance_dir(&self.root, key).map_err(|_| denied())?;
        let identity = BoundIdentity::load_from_dir(&dir).map_err(|_| denied())?;
        let current = list
            .iter()
            .find(|it| it["instanceKey"] == key && it["agentId"] == identity.agent_id)
            .ok_or_else(denied)?;
        let conflict =
            || ControlError::new("instance_conflict", "该助手在线、名称重复或无法重新连接");
        match payload["choice"].as_str() {
            Some("replace") => {
                if current["online"] != false || self.slots[key].alive() {
                    return Err(conflict());
                }
                atlink_client::recover_device_assistant(&opts, &identity, key)
                    .map_err(|_| conflict())?;
            }
            Some("add") => {
                let alias = payload["alias"].as_str().unwrap_or("").trim();
                if !projects::valid_name(alias)
                    || list.iter().any(|v| v["assistantLabel"] == alias)
                    || self
                        .slots
                        .values()
                        .any(|slot| slot.spec.assistant_alias == alias)
                {
                    return Err(conflict());
                }
                let (_, _, new_key) = atlink_client::add_assistant_for_registered_device(&opts)
                    .map_err(|_| conflict())?;
                cfg.instance_key = new_key;
                cfg.assistant_alias = alias.into();
                // 新实例只授权确认框列出的默认目录，不复制旧助手的可选权限。
                let mut primary = cfg
                    .grants()
                    .into_iter()
                    .find(|g| g.is_default)
                    .ok_or_else(denied)?;
                primary.allow_remote_memory = false;
                primary.allow_remote_skills = false;
                primary.allow_user_skills = false;
                primary.detail_preview = "strict_summary".into();
                primary.allow_artifacts = false;
                cfg.projects = vec![primary];
                cfg.approval_timeout_secs = 180;
                spec::save_instance_spec(&self.root, &cfg)?;
            }
            _ => return Err(conflict()),
        }
        crate::service::remember_instance_adapter(&self.root, &cfg.instance_key, &cfg.adapter_id)
            .map_err(|_| denied())?;
        self.absorb_disk_instances();
        self.paused_keys.remove(&cfg.instance_key);
        save_paused_keys(&self.root, &self.paused_keys)?;
        if !self.config.paused {
            self.config.desired_state = "running".into()
        }
        self.persist()
    }
}
