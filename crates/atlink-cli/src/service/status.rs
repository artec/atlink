//! 工作进程状态落盘。主进程只把匹配当前代次且进程仍在的 ready 视为在线。

use super::WORKER_STATUS_FILE;
use super::spec::instance_worker_dir;
use crate::control::{ControlError, Result, ensure_runtime_dir};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkerStatus {
    pub generation: u64,
    pub online: bool,
    pub phase: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub pid: u32,
    #[serde(default)]
    pub drain_negotiated: bool,
    #[serde(default)]
    pub in_flight: u64,
}

impl WorkerStatus {
    pub fn starting(generation: u64, pid: u32) -> Self {
        Self {
            generation,
            online: false,
            phase: "starting".into(),
            reason: None,
            pid,
            drain_negotiated: false,
            in_flight: 0,
        }
    }
}

pub fn status_path(config_root: &Path) -> Result<PathBuf> {
    Ok(ensure_runtime_dir(config_root)?.join(WORKER_STATUS_FILE))
}

pub fn write_worker_status(config_root: &Path, status: &WorkerStatus) -> Result<()> {
    write_status_file(&status_path(config_root)?, status)
}

pub fn read_worker_status(config_root: &Path) -> Option<WorkerStatus> {
    read_status_file(&config_root.join("runtime").join(WORKER_STATUS_FILE))
}

pub fn write_instance_status(
    config_root: &Path,
    instance_key: &str,
    status: &WorkerStatus,
) -> Result<()> {
    if instance_key.is_empty() {
        return write_worker_status(config_root, status);
    }
    let path = instance_worker_dir(config_root, instance_key)?.join(WORKER_STATUS_FILE);
    write_status_file(&path, status)
}

pub fn read_instance_status(config_root: &Path, instance_key: &str) -> Option<WorkerStatus> {
    if instance_key.is_empty() {
        return read_worker_status(config_root);
    }
    let path = config_root
        .join("runtime")
        .join("workers")
        .join(instance_key)
        .join(WORKER_STATUS_FILE);
    read_status_file(&path)
}

pub fn online_from_status(
    status: Option<&WorkerStatus>,
    generation: u64,
    worker_alive: bool,
) -> bool {
    worker_alive && status.is_some_and(|item| item.generation == generation && item.online)
}

fn write_status_file(path: &Path, status: &WorkerStatus) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(status)
        .map_err(|e| ControlError::new("status_encode", e.to_string()))?;
    atlink_client::atomic_write_0600(path, &bytes)
        .map_err(|e| ControlError::new("status_write", e.to_string()))
}

fn read_status_file(path: &Path) -> Option<WorkerStatus> {
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}
