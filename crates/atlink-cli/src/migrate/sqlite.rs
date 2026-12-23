//! 排他锁下的 SQLite 检查点、一致性复制与对账。

use super::error::{MigrateError, Result};
use super::journal::LedgerSnapshot;
use rusqlite::{Connection, OpenFlags};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::Read;
use std::path::Path;

pub fn ledger_busy(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    try_exclusive_begin(path).is_err()
}

pub fn try_exclusive_begin(path: &Path) -> Result<Connection> {
    let conn = open_rw(path, 50)?;
    conn.execute_batch("BEGIN EXCLUSIVE; ROLLBACK;")?;
    Ok(conn)
}

pub fn exclusive_checkpoint(path: &Path) -> Result<()> {
    let conn = open_rw(path, 200)?;
    conn.execute_batch("PRAGMA locking_mode = EXCLUSIVE;")?;
    conn.query_row("SELECT 1", [], |_| Ok(()))?;
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
    drop(conn);
    Ok(())
}

fn open_rw(path: &Path, busy_ms: u64) -> Result<Connection> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(std::time::Duration::from_millis(busy_ms))?;
    Ok(conn)
}

pub fn snapshot_ledger(path: &Path) -> Result<LedgerSnapshot> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let ledger_id = meta(&conn, "ledger_id")?;
    let last_acked_seq = meta_u64(&conn, "last_acked_seq")?;
    let lease_epoch = meta_u64(&conn, "last_committed_lease_epoch")?;
    let pending_finalized = count(&conn, "SELECT COUNT(*) FROM pending_finalized")?;
    let delivery_rows = count(&conn, "SELECT COUNT(*) FROM deliveries")?;
    let activity_targets = count_optional(&conn, "activity_targets")?;
    let digest = file_digest(path)?;
    Ok(LedgerSnapshot {
        ledger_id,
        last_acked_seq,
        lease_epoch,
        pending_finalized,
        delivery_rows,
        activity_targets,
        digest,
    })
}

fn meta(conn: &Connection, key: &str) -> Result<String> {
    conn.query_row("SELECT value FROM meta WHERE key=?1", [key], |row| {
        row.get(0)
    })
    .map_err(|e| MigrateError::new("ledger_meta", e.to_string()))
}

fn meta_u64(conn: &Connection, key: &str) -> Result<u64> {
    Ok(meta(conn, key)?.parse().unwrap_or(0))
}

fn count(conn: &Connection, sql: &str) -> Result<u64> {
    let n: i64 = conn.query_row(sql, [], |row| row.get(0))?;
    Ok(n as u64)
}

fn count_optional(conn: &Connection, table: &str) -> Result<u64> {
    let exists: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
        [table],
        |row| row.get(0),
    )?;
    if exists == 0 {
        return Ok(0);
    }
    count(conn, &format!("SELECT COUNT(*) FROM {table}"))
}

pub fn file_digest(path: &Path) -> Result<String> {
    if !path.is_file() {
        return Ok(String::new());
    }
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0_u8; 8192];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

pub fn copy_sqlite_consistent(src: &Path, dst: &Path) -> Result<()> {
    if !src.is_file() {
        return Ok(());
    }
    exclusive_checkpoint(src)?;
    if let Some(parent) = dst.parent() {
        atlink_client::ensure_secure_dir_0700(parent)
            .map_err(|e| MigrateError::new("sqlite_copy", e.to_string()))?;
    }
    fs::copy(src, dst)?;
    atlink_client::storage::enforce_file_mode_0600(dst)
        .map_err(|e| MigrateError::new("sqlite_copy", e.to_string()))?;
    Ok(())
}

pub fn verify_ledger_copy(src: &LedgerSnapshot, dst_path: &Path) -> Result<LedgerSnapshot> {
    let dst = snapshot_ledger(dst_path)?;
    if dst.ledger_id != src.ledger_id {
        return Err(MigrateError::new("ledger_id", "迁移后账本 ID 不一致"));
    }
    if dst.last_acked_seq != src.last_acked_seq
        || dst.lease_epoch != src.lease_epoch
        || dst.pending_finalized != src.pending_finalized
        || dst.delivery_rows != src.delivery_rows
        || dst.activity_targets != src.activity_targets
    {
        return Err(MigrateError::new(
            "ledger_mismatch",
            "迁移后账本序号、租约、待回执或房间归属不一致",
        ));
    }
    Ok(dst)
}

pub fn job_row_count(path: &Path) -> Result<u64> {
    if !path.is_file() {
        return Ok(0);
    }
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    count_optional(&conn, "jobs")
}

pub fn pause_jobs_in_db(path: &Path) -> Result<u64> {
    if !path.is_file() {
        return Ok(0);
    }
    let conn = Connection::open(path)?;
    let mut stmt = conn.prepare("SELECT owner, id, data FROM jobs")?;
    let rows: Vec<(String, String, String)> = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
        .collect::<std::result::Result<_, _>>()?;
    drop(stmt);
    let mut paused = 0u64;
    for (owner, id, data) in rows {
        let mut value: serde_json::Value = serde_json::from_str(&data)?;
        value["phase"] = serde_json::Value::String("paused".into());
        value["next"] = serde_json::Value::Null;
        conn.execute(
            "UPDATE jobs SET data=?1 WHERE owner=?2 AND id=?3",
            rusqlite::params![value.to_string(), owner, id],
        )?;
        paused += 1;
    }
    Ok(paused)
}

pub fn grant_fingerprint(path: &Path) -> Result<String> {
    if !path.is_file() {
        return Ok(String::new());
    }
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let exists: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='activity_fences'",
        [],
        |row| row.get(0),
    )?;
    if exists == 0 {
        return Ok(String::new());
    }
    let mut stmt =
        conn.prepare("SELECT owner, task, cutoff, version FROM activity_fences ORDER BY 1,2")?;
    let rows: Vec<String> = stmt
        .query_map([], |row| {
            Ok(format!(
                "{}:{}:{}:{}",
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?
            ))
        })?
        .collect::<std::result::Result<_, _>>()?;
    Ok(rows.join("|"))
}
