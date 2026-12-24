//! 迁移阶段持久化。每步先落盘再执行；切换后标记不可逆。

use super::error::{MigrateError, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const JOURNAL_FILE: &str = "migrate-journal.json";
pub const BACKUP_DIR: &str = "migrate-backup";
pub const STAGE_DIR: &str = "migrate-stage";
pub const LEGACY_DIR: &str = "legacy-root";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MigrateStage {
    Idle,
    Preflight,
    Locked,
    Checkpointed,
    BackedUp,
    Copied,
    Verified,
    /// 已开始把暂存目录换成实例目录。此阶段起不可回滚到根目录。
    Switching,
    Switched,
    Completed,
}

impl MigrateStage {
    pub fn is_irreversible(self) -> bool {
        matches!(self, Self::Switching | Self::Switched | Self::Completed)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Preflight => "preflight",
            Self::Locked => "locked",
            Self::Checkpointed => "checkpointed",
            Self::BackedUp => "backedUp",
            Self::Copied => "copied",
            Self::Verified => "verified",
            Self::Switching => "switching",
            Self::Switched => "switched",
            Self::Completed => "completed",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileMove {
    pub name: String,
    pub old_path: String,
    pub new_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LedgerSnapshot {
    pub ledger_id: String,
    pub last_acked_seq: u64,
    pub lease_epoch: u64,
    pub pending_finalized: u64,
    pub delivery_rows: u64,
    pub activity_targets: u64,
    pub digest: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MigrateJournal {
    pub stage: MigrateStage,
    pub instance_key: String,
    pub agent_id: String,
    pub ledger_id: String,
    pub adapter_id: String,
    pub irreversible: bool,
    pub files: Vec<FileMove>,
    pub snapshot: Option<LedgerSnapshot>,
    pub paused_ambiguous_tasks: bool,
}

impl MigrateJournal {
    pub fn idle() -> Self {
        Self {
            stage: MigrateStage::Idle,
            instance_key: String::new(),
            agent_id: String::new(),
            ledger_id: String::new(),
            adapter_id: String::new(),
            irreversible: false,
            files: Vec::new(),
            snapshot: None,
            paused_ambiguous_tasks: false,
        }
    }
}

pub fn recovery_dir(config_root: &Path) -> Result<PathBuf> {
    let dir = config_root.join("recovery");
    atlink_client::ensure_secure_dir_0700(&dir)
        .map_err(|e| MigrateError::new("recovery_dir", e.to_string()))?;
    Ok(dir)
}

pub fn journal_path(config_root: &Path) -> PathBuf {
    config_root.join("recovery").join(JOURNAL_FILE)
}

pub fn load_journal(config_root: &Path) -> Result<MigrateJournal> {
    let path = journal_path(config_root);
    if !path.exists() {
        return Ok(MigrateJournal::idle());
    }
    let bytes = std::fs::read(&path)?;
    Ok(serde_json::from_slice(&bytes)?)
}

pub fn save_journal(config_root: &Path, journal: &MigrateJournal) -> Result<()> {
    let dir = recovery_dir(config_root)?;
    let path = dir.join(JOURNAL_FILE);
    let bytes = serde_json::to_vec_pretty(journal)?;
    atlink_client::atomic_write_0600(&path, &bytes)
        .map_err(|e| MigrateError::new("journal_write", e.to_string()))
}

pub fn backup_dir(config_root: &Path) -> Result<PathBuf> {
    let dir = recovery_dir(config_root)?.join(BACKUP_DIR);
    atlink_client::ensure_secure_dir_0700(&dir)
        .map_err(|e| MigrateError::new("backup_dir", e.to_string()))?;
    Ok(dir)
}

pub fn stage_dir(config_root: &Path, instance_key: &str) -> Result<PathBuf> {
    let dir = recovery_dir(config_root)?
        .join(STAGE_DIR)
        .join(instance_key);
    atlink_client::ensure_secure_dir_0700(&dir)
        .map_err(|e| MigrateError::new("stage_dir", e.to_string()))?;
    Ok(dir)
}

pub fn legacy_dir(config_root: &Path) -> Result<PathBuf> {
    let dir = recovery_dir(config_root)?.join(LEGACY_DIR);
    atlink_client::ensure_secure_dir_0700(&dir)
        .map_err(|e| MigrateError::new("legacy_dir", e.to_string()))?;
    Ok(dir)
}
