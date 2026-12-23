//! 升级阶段持久化。每步先落盘再执行，断电后按阶段续作。

use super::error::{Result, UpdateError};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const JOURNAL_FILE: &str = "update-journal.json";
pub const SEQUENCE_FILE: &str = "update-sequence";
pub const SEQUENCE_DIGEST_FILE: &str = "update-sequence-digest";
pub const REVOKED_KEYS_FILE: &str = "revoked-key-ids.json";
pub const LEDGER_MARK_FILE: &str = "ledger-mark.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum UpdateStage {
    Idle,
    Checking,
    Downloading,
    Verified,
    WaitingIdle,
    Draining,
    Stopping,
    Switched,
    SelfChecking,
    Accepted,
    RollingBack,
    Restored,
    Postponed,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateJournal {
    pub stage: UpdateStage,
    pub from_version: String,
    pub to_version: String,
    pub sequence: u64,
    pub drain_generation: u64,
    pub ledger_mark: String,
    pub started_service: bool,
}

impl UpdateJournal {
    pub fn idle(current: &str) -> Self {
        Self {
            stage: UpdateStage::Idle,
            from_version: current.into(),
            to_version: current.into(),
            sequence: 0,
            drain_generation: 0,
            ledger_mark: String::new(),
            started_service: false,
        }
    }
}

pub fn recovery_dir(config_root: &Path) -> Result<PathBuf> {
    let dir = config_root.join("recovery");
    atlink_client::ensure_secure_dir_0700(&dir)
        .map_err(|e| UpdateError::new("recovery-dir", e.to_string()))?;
    Ok(dir)
}

pub fn load_journal(config_root: &Path) -> Result<UpdateJournal> {
    let path = recovery_dir(config_root)?.join(JOURNAL_FILE);
    if !path.exists() {
        return Ok(UpdateJournal::idle(""));
    }
    let bytes =
        std::fs::read(&path).map_err(|e| UpdateError::new("journal-read", e.to_string()))?;
    serde_json::from_slice(&bytes).map_err(|e| UpdateError::new("journal-read", e.to_string()))
}

pub fn save_journal(config_root: &Path, journal: &UpdateJournal) -> Result<()> {
    let path = recovery_dir(config_root)?.join(JOURNAL_FILE);
    let bytes = serde_json::to_vec_pretty(journal)
        .map_err(|e| UpdateError::new("journal-write", e.to_string()))?;
    atlink_client::atomic_write_0600(&path, &bytes)
        .map_err(|e| UpdateError::new("journal-write", e.to_string()))
}

pub fn load_trusted_sequence(config_root: &Path) -> u64 {
    let path = config_root.join("recovery").join(SEQUENCE_FILE);
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| text.trim().parse().ok())
        .unwrap_or(0)
}

pub fn load_trusted_digest(config_root: &Path) -> Option<String> {
    let path = config_root.join("recovery").join(SEQUENCE_DIGEST_FILE);
    std::fs::read_to_string(path)
        .ok()
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty())
}

pub fn save_trusted_sequence(config_root: &Path, sequence: u64, digest: &str) -> Result<()> {
    let dir = recovery_dir(config_root)?;
    atlink_client::atomic_write_0600(&dir.join(SEQUENCE_FILE), sequence.to_string().as_bytes())
        .map_err(|e| UpdateError::new("sequence-write", e.to_string()))?;
    atlink_client::atomic_write_0600(&dir.join(SEQUENCE_DIGEST_FILE), digest.as_bytes())
        .map_err(|e| UpdateError::new("sequence-write", e.to_string()))
}

pub fn load_revoked_key_ids(config_root: &Path) -> Vec<String> {
    let path = config_root.join("recovery").join(REVOKED_KEYS_FILE);
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

pub fn save_revoked_key_ids(config_root: &Path, ids: &[String]) -> Result<()> {
    let path = recovery_dir(config_root)?.join(REVOKED_KEYS_FILE);
    let bytes = serde_json::to_vec_pretty(ids)
        .map_err(|e| UpdateError::new("revoked-keys", e.to_string()))?;
    atlink_client::atomic_write_0600(&path, &bytes)
        .map_err(|e| UpdateError::new("revoked-keys", e.to_string()))
}

pub fn persist_stage(
    config_root: &Path,
    journal: &mut UpdateJournal,
    stage: UpdateStage,
) -> Result<()> {
    journal.stage = stage;
    save_journal(config_root, journal)
}
