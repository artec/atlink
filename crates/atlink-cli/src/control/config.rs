//! 原子配置存储骨架。先校验，再落盘，最后才允许调用方应用。

use super::{ControlError, Result, canonical_config_root};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const CONFIG_FILE_NAME: &str = "service.json";
pub const CONFIG_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ServiceConfig {
    pub schema_version: u32,
    pub revision: u64,
    pub desired_state: String,
    pub paused: bool,
    #[serde(default)]
    pub instances: Vec<InstanceConfig>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct InstanceConfig {
    pub instance_key: String,
    pub adapter_id: String,
    pub enabled: bool,
}

impl Default for ServiceConfig {
    fn default() -> Self {
        Self {
            schema_version: CONFIG_SCHEMA_VERSION,
            revision: 1,
            desired_state: "stopped".into(),
            paused: false,
            instances: Vec::new(),
        }
    }
}

impl ServiceConfig {
    pub fn validate(&self) -> Result<()> {
        if self.schema_version != CONFIG_SCHEMA_VERSION {
            return Err(ControlError::new("unsupported_schema", "配置版本不受支持"));
        }
        if self.revision == 0 {
            return Err(ControlError::new("invalid_revision", "修订号必须从 1 开始"));
        }
        match self.desired_state.as_str() {
            "stopped" | "running" | "paused" => {}
            _ => return Err(ControlError::new("invalid_state", "期望状态不合法")),
        }
        let mut seen = std::collections::BTreeSet::new();
        for inst in &self.instances {
            if inst.instance_key.trim().is_empty() || inst.adapter_id.trim().is_empty() {
                return Err(ControlError::new("invalid_instance", "实例键或适配器为空"));
            }
            if crate::registry::record(&inst.adapter_id).is_none() {
                return Err(ControlError::new("unknown_adapter", "适配器不受支持"));
            }
            if !seen.insert(inst.instance_key.clone()) {
                return Err(ControlError::new("duplicate_instance", "实例键重复"));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct ConfigStore {
    root: PathBuf,
    path: PathBuf,
}

impl ConfigStore {
    pub fn open(config_root: &Path) -> Result<Self> {
        let root = canonical_config_root(config_root)?;
        Ok(Self {
            path: root.join(CONFIG_FILE_NAME),
            root,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn load_or_default(&self) -> Result<ServiceConfig> {
        if !self.path.exists() {
            return Ok(ServiceConfig::default());
        }
        let bytes = std::fs::read(&self.path)
            .map_err(|e| ControlError::new("config_read", e.to_string()))?;
        let cfg: ServiceConfig = serde_json::from_slice(&bytes)
            .map_err(|e| ControlError::new("config_parse", e.to_string()))?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn save_atomic(&self, cfg: &ServiceConfig) -> Result<()> {
        cfg.validate()?;
        let bytes = serde_json::to_vec_pretty(cfg)
            .map_err(|e| ControlError::new("config_encode", e.to_string()))?;
        atlink_client::atomic_write_0600(&self.path, &bytes)
            .map_err(|e| ControlError::new("config_write", e.to_string()))
    }

    pub fn save_next(&self, mut cfg: ServiceConfig) -> Result<ServiceConfig> {
        self.save_if_revision(cfg.revision, {
            cfg.revision = cfg.revision.saturating_add(1);
            cfg
        })
    }

    pub fn save_if_revision(
        &self,
        expected_revision: u64,
        cfg: ServiceConfig,
    ) -> Result<ServiceConfig> {
        let current = self.load_or_default()?;
        if self.path.exists() && current.revision != expected_revision {
            return Err(ControlError::new("revision_conflict", "配置修订已变化"));
        }
        if cfg.revision != expected_revision.saturating_add(1) && self.path.exists() {
            return Err(ControlError::new("invalid_revision", "下一修订号不连续"));
        }
        self.save_atomic(&cfg)?;
        Ok(cfg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::test_support::short_temp_root;

    #[test]
    fn atomic_save_roundtrip_and_revision_bump() {
        let root = short_temp_root("cfg");
        let store = ConfigStore::open(&root).unwrap();
        let first = store.load_or_default().unwrap();
        assert_eq!(first.revision, 1);
        store.save_atomic(&first).unwrap();
        let mut next = first.clone();
        next.desired_state = "running".into();
        let saved = store.save_next(next).unwrap();
        assert_eq!(saved.revision, 2);
        let loaded = store.load_or_default().unwrap();
        assert_eq!(loaded.desired_state, "running");
        assert_eq!(loaded.revision, 2);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rejects_unknown_desired_state_before_write() {
        let root = short_temp_root("cfgbad");
        let store = ConfigStore::open(&root).unwrap();
        let cfg = ServiceConfig {
            desired_state: "explode".into(),
            ..ServiceConfig::default()
        };
        let err = store.save_atomic(&cfg).unwrap_err();
        assert_eq!(err.code, "invalid_state");
        assert!(!root.join(CONFIG_FILE_NAME).exists());
        let _ = std::fs::remove_dir_all(&root);
    }
}
