//! 逐实例暂停标记。与全局 `service.json` 的暂停全部、以及 `runtime/user-quit` 分开。

use super::INSTANCE_PAUSE_FILE;
use crate::control::{ControlError, Result, ensure_runtime_dir};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PauseFile {
    #[serde(default)]
    paused_keys: Vec<String>,
}

pub fn pause_path(config_root: &Path) -> Result<PathBuf> {
    Ok(ensure_runtime_dir(config_root)?.join(INSTANCE_PAUSE_FILE))
}

pub fn load_paused_keys(config_root: &Path) -> BTreeSet<String> {
    let path = config_root.join("runtime").join(INSTANCE_PAUSE_FILE);
    let Ok(bytes) = std::fs::read(path) else {
        return BTreeSet::new();
    };
    let parsed: PauseFile = serde_json::from_slice(&bytes).unwrap_or_default();
    parsed.paused_keys.into_iter().collect()
}

pub fn save_paused_keys(config_root: &Path, keys: &BTreeSet<String>) -> Result<()> {
    let body = PauseFile {
        paused_keys: keys.iter().cloned().collect(),
    };
    let bytes = serde_json::to_vec_pretty(&body)
        .map_err(|e| ControlError::new("pause_encode", e.to_string()))?;
    atlink_client::atomic_write_0600(&pause_path(config_root)?, &bytes)
        .map_err(|e| ControlError::new("pause_write", e.to_string()))
}

pub fn instance_is_paused(config_root: &Path, instance_key: &str) -> bool {
    !instance_key.is_empty() && load_paused_keys(config_root).contains(instance_key)
}
