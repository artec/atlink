//! 工作进程启动说明。只保存绝对项目路径和程序路径，不含令牌。

use super::WORKER_SPEC_FILE;
use crate::control::{ControlError, Result, ensure_runtime_dir};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkerSpec {
    pub project_id: String,
    pub project_dir: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub allow_loopback: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub instance_key: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub adapter_id: String,
}

impl WorkerSpec {
    pub fn validate(&self) -> Result<()> {
        if self.project_id.trim().is_empty() || self.project_dir.trim().is_empty() {
            return Err(ControlError::new("invalid_spec", "缺少项目目录"));
        }
        if self.project_id.contains('=') {
            return Err(ControlError::new("invalid_spec", "项目标识不得包含等号"));
        }
        if self.command.trim().is_empty() {
            return Err(ControlError::new("invalid_spec", "缺少助手程序"));
        }
        if !Path::new(&self.project_dir).is_absolute() {
            return Err(ControlError::new("invalid_spec", "项目目录必须是绝对路径"));
        }
        if !self.instance_key.is_empty() {
            atlink_client::instance_dir(Path::new("."), &self.instance_key)
                .map_err(|e| ControlError::new("invalid_spec", e.to_string()))?;
        }
        Ok(())
    }
}

pub fn spec_path(config_root: &Path) -> Result<PathBuf> {
    Ok(ensure_runtime_dir(config_root)?.join(WORKER_SPEC_FILE))
}

pub fn save_worker_spec(config_root: &Path, spec: &WorkerSpec) -> Result<()> {
    spec.validate()?;
    write_spec_file(&spec_path(config_root)?, spec)
}

pub fn load_worker_spec(config_root: &Path) -> Option<WorkerSpec> {
    read_spec_file(&config_root.join("runtime").join(WORKER_SPEC_FILE))
}

pub fn instance_worker_dir(config_root: &Path, instance_key: &str) -> Result<PathBuf> {
    let dir = ensure_runtime_dir(config_root)?
        .join("workers")
        .join(instance_key);
    atlink_client::ensure_secure_dir_0700(&dir)
        .map_err(|e| ControlError::new("worker_dir", e.to_string()))?;
    Ok(dir)
}

pub fn save_instance_spec(config_root: &Path, spec: &WorkerSpec) -> Result<()> {
    spec.validate()?;
    if spec.instance_key.is_empty() {
        return save_worker_spec(config_root, spec);
    }
    let path = instance_worker_dir(config_root, &spec.instance_key)?.join(WORKER_SPEC_FILE);
    write_spec_file(&path, spec)
}

pub fn load_instance_spec(config_root: &Path, instance_key: &str) -> Option<WorkerSpec> {
    let path = config_root
        .join("runtime")
        .join("workers")
        .join(instance_key)
        .join(WORKER_SPEC_FILE);
    read_spec_file(&path)
}

pub fn discover_instance_keys(config_root: &Path) -> Vec<String> {
    let mut keys = Vec::new();
    collect_keys_from_instances_dir(config_root, &mut keys);
    collect_keys_from_worker_dirs(config_root, &mut keys);
    keys.sort();
    keys.dedup();
    keys
}

fn collect_keys_from_instances_dir(config_root: &Path, keys: &mut Vec<String>) {
    let dir = atlink_client::instances_dir(config_root);
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let key = entry.file_name().to_string_lossy().into_owned();
        if atlink_client::instance_dir(config_root, &key).is_ok() {
            keys.push(key);
        }
    }
}

fn collect_keys_from_worker_dirs(config_root: &Path, keys: &mut Vec<String>) {
    let dir = config_root.join("runtime").join("workers");
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let key = entry.file_name().to_string_lossy().into_owned();
        if atlink_client::instance_dir(config_root, &key).is_ok() {
            keys.push(key);
        }
    }
}

fn write_spec_file(path: &Path, spec: &WorkerSpec) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(spec)
        .map_err(|e| ControlError::new("spec_encode", e.to_string()))?;
    atlink_client::atomic_write_0600(path, &bytes)
        .map_err(|e| ControlError::new("spec_write", e.to_string()))
}

fn read_spec_file(path: &Path) -> Option<WorkerSpec> {
    let bytes = std::fs::read(path).ok()?;
    let spec: WorkerSpec = serde_json::from_slice(&bytes).ok()?;
    spec.validate().ok()?;
    Some(spec)
}
