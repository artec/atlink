//! 账本保护：回退只恢复程序，不回滚已提交投递或撤销，也不用旧快照覆盖新账本。

use super::error::{Result, UpdateError};
use super::journal::{LEDGER_MARK_FILE, recovery_dir};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LedgerMark {
    pub path: String,
    pub size: u64,
    pub digest: String,
}

pub fn capture_ledger_mark(config_root: &Path) -> Result<LedgerMark> {
    let files = collect_ledger_files(config_root)?;
    if files.is_empty() {
        return Ok(LedgerMark {
            path: config_root.to_string_lossy().into(),
            size: 0,
            digest: String::new(),
        });
    }
    let mut hasher = Sha256::new();
    let mut size = 0_u64;
    for path in &files {
        hash_file(path, &mut hasher, &mut size)?;
    }
    Ok(LedgerMark {
        path: config_root.to_string_lossy().into(),
        size,
        digest: hex_lower(&hasher.finalize()),
    })
}

fn collect_ledger_files(config_root: &Path) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    push_ledger_family(config_root, &mut files);
    let instances = config_root.join("instances");
    if instances.is_dir() {
        let mut keys: Vec<_> = fs::read_dir(&instances)
            .map_err(|e| UpdateError::new("ledger-read", e.to_string()))?
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path())
            .collect();
        keys.sort();
        for dir in keys {
            if dir.is_dir() {
                push_ledger_family(&dir, &mut files);
            }
        }
    }
    Ok(files)
}

fn push_ledger_family(dir: &Path, files: &mut Vec<PathBuf>) {
    for name in ["ledger.sqlite", "ledger.sqlite-wal", "ledger.sqlite-shm"] {
        let path = dir.join(name);
        if path.is_file() {
            files.push(path);
        }
    }
}

fn hash_file(path: &Path, hasher: &mut Sha256, size: &mut u64) -> Result<()> {
    hasher.update(path.to_string_lossy().as_bytes());
    let mut file = File::open(path).map_err(|e| UpdateError::new("ledger-read", e.to_string()))?;
    let mut buf = [0_u8; 8192];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| UpdateError::new("ledger-read", e.to_string()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        *size = size.saturating_add(n as u64);
    }
    Ok(())
}

fn hex_lower(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn save_ledger_mark(config_root: &Path, mark: &LedgerMark) -> Result<()> {
    let path = recovery_dir(config_root)?.join(LEDGER_MARK_FILE);
    let bytes = serde_json::to_vec_pretty(mark)
        .map_err(|e| UpdateError::new("ledger-mark", e.to_string()))?;
    atlink_client::atomic_write_0600(&path, &bytes)
        .map_err(|e| UpdateError::new("ledger-mark", e.to_string()))
}

pub fn load_ledger_mark(config_root: &Path) -> Option<LedgerMark> {
    let path = config_root.join("recovery").join(LEDGER_MARK_FILE);
    let bytes = fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

pub fn ledger_advanced(before: &LedgerMark, now: &LedgerMark) -> bool {
    now.size > before.size || (!now.digest.is_empty() && now.digest != before.digest)
}

pub fn refuse_old_snapshot_overwrite(config_root: &Path, snapshot: &Path) -> Result<()> {
    let current = capture_ledger_mark(config_root)?;
    let Some(before) = load_ledger_mark(config_root) else {
        return Ok(());
    };
    if ledger_advanced(&before, &current) {
        return Err(UpdateError::new(
            "ledger-advanced",
            "账本已有新写入，禁止用旧快照覆盖",
        ));
    }
    let _ = snapshot;
    Ok(())
}

pub fn restore_ledger_snapshot(config_root: &Path, snapshot: &Path) -> Result<()> {
    refuse_old_snapshot_overwrite(config_root, snapshot)?;
    Err(UpdateError::new(
        "ledger-rollback-forbidden",
        "更新回退不得覆盖账本或撤销记录",
    ))
}
