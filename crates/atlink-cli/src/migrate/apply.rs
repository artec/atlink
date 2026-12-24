//! 分阶段迁移：切换前失败恢复原目录；切换后只允许一个写者。

use super::error::{MigrateError, Result};
use super::inventory::{list_movable_files, scan_inventory};
use super::journal::{
    FileMove, MigrateJournal, MigrateStage, backup_dir, load_journal, save_journal, stage_dir,
};
use super::ownership::{Ownership, determine_ownership, mixed_history};
use super::sqlite::{
    copy_sqlite_consistent, exclusive_checkpoint, grant_fingerprint, job_row_count,
    pause_jobs_in_db, snapshot_ledger, verify_ledger_copy,
};
use super::switch::{
    finish_message, keep_revoked_token_cleared, refuse_overwrite_if_new_writes, switch_layout,
};
use crate::control::InstanceLock;
use crate::registry::task_hooks;
use crate::service::LedgerLock;
use atlink_client::{BoundIdentity, LEDGER_FILE_NAME, generate_random_hex_id};
use std::fs;
use std::path::Path;

pub use super::switch::restore_original;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FaultInject {
    None,
    After(MigrateStage),
    AfterContentsMoved,
    AfterRootRetired,
}

#[derive(Debug, Clone)]
pub struct MigrateOptions {
    pub confirm_adapter: Option<String>,
    pub fault: FaultInject,
}

impl Default for MigrateOptions {
    fn default() -> Self {
        Self {
            confirm_adapter: None,
            fault: FaultInject::None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct MigrateOutcome {
    pub stage: MigrateStage,
    pub instance_key: String,
    pub agent_id: String,
    pub ledger_id: String,
    pub message: String,
}

struct MigrateLocks {
    _service: InstanceLock,
    _ledger: LedgerLock,
}

fn hold_migrate_locks(config_root: &Path) -> Result<MigrateLocks> {
    let service = InstanceLock::acquire(config_root).map_err(|_| {
        super::error::MigrateError::new("old_process", super::preflight::QUIT_OLD_CONNECTION)
    })?;
    let ledger = LedgerLock::acquire(config_root).map_err(|_| {
        super::error::MigrateError::new("old_process", super::preflight::QUIT_OLD_CONNECTION)
    })?;
    Ok(MigrateLocks {
        _service: service,
        _ledger: ledger,
    })
}

pub fn apply_migrate(config_root: &Path, opts: &MigrateOptions) -> Result<MigrateOutcome> {
    let mut journal = load_journal(config_root)?;
    if journal.stage == MigrateStage::Completed {
        return Ok(outcome(&journal, "迁移已完成，未改写新账本。"));
    }
    let _locks = hold_migrate_locks(config_root)?;
    if journal.stage.is_irreversible() {
        return finish_after_switch(config_root, &mut journal, opts.fault);
    }
    if journal.stage != MigrateStage::Idle {
        return resume_before_switch(config_root, &mut journal, opts);
    }
    start_fresh(config_root, opts)
}

pub fn resume_migrate(config_root: &Path, opts: &MigrateOptions) -> Result<MigrateOutcome> {
    apply_migrate(config_root, opts)
}

fn outcome(journal: &MigrateJournal, message: &str) -> MigrateOutcome {
    MigrateOutcome {
        stage: journal.stage,
        instance_key: journal.instance_key.clone(),
        agent_id: journal.agent_id.clone(),
        ledger_id: journal.ledger_id.clone(),
        message: message.into(),
    }
}

fn start_fresh(config_root: &Path, opts: &MigrateOptions) -> Result<MigrateOutcome> {
    let inv = scan_inventory(config_root)?;
    if inv.already_migrated {
        return Err(MigrateError::new("already", "目录已是新布局，无需再次搬迁"));
    }
    if !inv.has_identity {
        return Err(MigrateError::new(
            "missing_identity",
            "未找到旧版 identity.json",
        ));
    }
    if !inv.has_ledger {
        return Err(MigrateError::new(
            "missing_ledger",
            "缺少 ledger.sqlite，拒绝迁移",
        ));
    }
    let adapter = require_unique_adapter(&inv, opts.confirm_adapter.as_deref())?;
    super::preflight::preflight_apply_holding_locks(config_root)?;
    let identity = BoundIdentity::load_from_dir(config_root)
        .map_err(|e| MigrateError::new("identity", e.to_string()))?;
    let mut journal = new_journal(&identity, &adapter)?;
    persist_stage(
        config_root,
        &mut journal,
        MigrateStage::Preflight,
        opts.fault,
    )?;
    run_before_switch(config_root, &mut journal, opts, mixed_history(&inv))
}

fn require_unique_adapter(
    inv: &super::inventory::Inventory,
    confirm: Option<&str>,
) -> Result<String> {
    match determine_ownership(inv, confirm)? {
        Ownership::Unique { adapter_id } => Ok(adapter_id),
        Ownership::NeedsConfirm { adapters } => Err(MigrateError::new(
            "needs_confirm",
            format!(
                "旧目录轮换过多个助手（{}），不能按最后一次名称归属。请在本机确认原助手后再迁移。",
                adapters.join("、")
            ),
        )),
        Ownership::Empty => Err(MigrateError::new("empty", "没有可迁移的旧身份")),
    }
}

fn new_journal(identity: &BoundIdentity, adapter: &str) -> Result<MigrateJournal> {
    let key = format!(
        "ik{}",
        generate_random_hex_id(16).map_err(|e| MigrateError::new("rng", e.to_string()))?
    );
    Ok(MigrateJournal {
        instance_key: key,
        agent_id: identity.agent_id.clone(),
        ledger_id: identity.ledger_id.clone(),
        adapter_id: adapter.to_string(),
        ..MigrateJournal::idle()
    })
}

fn persist_stage(
    config_root: &Path,
    journal: &mut MigrateJournal,
    stage: MigrateStage,
    fault: FaultInject,
) -> Result<()> {
    journal.stage = stage;
    journal.irreversible = stage.is_irreversible();
    save_journal(config_root, journal)?;
    if fault == FaultInject::After(stage) {
        return Err(MigrateError::new(
            "interrupted",
            format!("迁移在阶段 {} 被中断", stage.as_str()),
        ));
    }
    Ok(())
}

fn resume_before_switch(
    config_root: &Path,
    journal: &mut MigrateJournal,
    opts: &MigrateOptions,
) -> Result<MigrateOutcome> {
    super::preflight::preflight_apply_holding_locks(config_root)?;
    let inv = scan_inventory(config_root)?;
    run_before_switch(config_root, journal, opts, mixed_history(&inv))
}

fn run_before_switch(
    config_root: &Path,
    journal: &mut MigrateJournal,
    opts: &MigrateOptions,
    mixed: bool,
) -> Result<MigrateOutcome> {
    match run_steps(config_root, journal, opts, mixed) {
        Ok(out) => Ok(out),
        Err(err) => {
            if opts.fault == FaultInject::None && !journal.stage.is_irreversible() {
                let _ = restore_original(config_root, journal);
            }
            Err(err)
        }
    }
}

fn run_steps(
    config_root: &Path,
    journal: &mut MigrateJournal,
    opts: &MigrateOptions,
    mixed: bool,
) -> Result<MigrateOutcome> {
    persist_stage(config_root, journal, MigrateStage::Locked, opts.fault)?;
    checkpoint_all(config_root)?;
    persist_stage(config_root, journal, MigrateStage::Checkpointed, opts.fault)?;
    backup_known(config_root)?;
    persist_stage(config_root, journal, MigrateStage::BackedUp, opts.fault)?;
    copy_into_stage(config_root, journal, mixed)?;
    persist_stage(config_root, journal, MigrateStage::Copied, opts.fault)?;
    verify_stage(config_root, journal)?;
    persist_stage(config_root, journal, MigrateStage::Verified, opts.fault)?;
    persist_stage(config_root, journal, MigrateStage::Switching, opts.fault)?;
    switch_layout(config_root, journal, opts.fault)?;
    persist_stage(config_root, journal, MigrateStage::Switched, opts.fault)?;
    finish_after_switch(config_root, journal, opts.fault)
}

fn checkpoint_all(config_root: &Path) -> Result<()> {
    for path in list_movable_files(config_root)? {
        if path.extension().and_then(|s| s.to_str()) == Some("sqlite") {
            exclusive_checkpoint(&path)?;
        }
    }
    Ok(())
}

fn backup_known(config_root: &Path) -> Result<()> {
    let backup = backup_dir(config_root)?;
    for path in list_movable_files(config_root)? {
        let Some(name) = path.file_name() else {
            continue;
        };
        copy_path(&path, &backup.join(name))?;
    }
    Ok(())
}

fn copy_into_stage(config_root: &Path, journal: &mut MigrateJournal, mixed: bool) -> Result<()> {
    let stage = stage_dir(config_root, &journal.instance_key)?;
    journal.files.clear();
    for path in list_movable_files(config_root)? {
        stage_one_file(config_root, journal, &stage, &path)?;
    }
    if mixed {
        pause_foreign_jobs(&stage, &journal.adapter_id)?;
        journal.paused_ambiguous_tasks = true;
    }
    journal.snapshot = Some(snapshot_ledger(&config_root.join(LEDGER_FILE_NAME))?);
    Ok(())
}

fn stage_one_file(
    _config_root: &Path,
    journal: &mut MigrateJournal,
    stage: &Path,
    path: &Path,
) -> Result<()> {
    let Some(name) = path.file_name() else {
        return Ok(());
    };
    let dest = stage.join(name);
    copy_one(path, &dest)?;
    journal.files.push(FileMove {
        name: name.to_string_lossy().into_owned(),
        old_path: path.to_string_lossy().into_owned(),
        new_path: dest.to_string_lossy().into_owned(),
    });
    Ok(())
}

fn copy_one(src: &Path, dst: &Path) -> Result<()> {
    if src.is_dir() {
        return copy_dir(src, dst);
    }
    if src.extension().and_then(|s| s.to_str()) == Some("sqlite") {
        return copy_sqlite_consistent(src, dst);
    }
    if is_sqlite_sidecar(src) {
        return Ok(());
    }
    copy_path(src, dst)
}

fn is_sqlite_sidecar(path: &Path) -> bool {
    path.file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|n| n.ends_with("-wal") || n.ends_with("-shm"))
}

fn copy_path(src: &Path, dst: &Path) -> Result<()> {
    if src.is_dir() {
        return copy_dir(src, dst);
    }
    if let Some(parent) = dst.parent() {
        atlink_client::ensure_secure_dir_0700(parent)
            .map_err(|e| MigrateError::new("copy", e.to_string()))?;
    }
    fs::copy(src, dst)?;
    atlink_client::storage::enforce_file_mode_0600(dst)
        .map_err(|e| MigrateError::new("copy", e.to_string()))
}

fn copy_dir(src: &Path, dst: &Path) -> Result<()> {
    atlink_client::ensure_secure_dir_0700(dst)
        .map_err(|e| MigrateError::new("copy", e.to_string()))?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        super::inventory::reject_symlink(&entry.path())?;
        copy_path(&entry.path(), &dst.join(entry.file_name()))?;
    }
    Ok(())
}

fn pause_foreign_jobs(stage: &Path, adapter_id: &str) -> Result<()> {
    for id in crate::registry::display_order() {
        let Some(hooks) = task_hooks(id) else {
            continue;
        };
        if id == adapter_id {
            continue;
        }
        let _ = pause_jobs_in_db(&stage.join(hooks.jobs_db))?;
    }
    Ok(())
}

fn verify_stage(config_root: &Path, journal: &MigrateJournal) -> Result<()> {
    let stage = stage_dir(config_root, &journal.instance_key)?;
    verify_identity(&stage, journal)?;
    let src = journal
        .snapshot
        .clone()
        .ok_or_else(|| MigrateError::new("verify", "缺少账本快照"))?;
    verify_ledger_copy(&src, &stage.join(LEDGER_FILE_NAME))?;
    verify_grants(config_root, &stage)?;
    verify_job_counts(config_root, &stage)
}

fn verify_identity(stage: &Path, journal: &MigrateJournal) -> Result<()> {
    let identity = BoundIdentity::load_from_dir(stage)
        .map_err(|e| MigrateError::new("verify_identity", e.to_string()))?;
    if identity.agent_id != journal.agent_id || identity.ledger_id != journal.ledger_id {
        return Err(MigrateError::new(
            "verify_identity",
            "迁移副本身份与原记录不一致",
        ));
    }
    Ok(())
}

fn verify_grants(config_root: &Path, stage: &Path) -> Result<()> {
    let src = grant_fingerprint(&config_root.join(LEDGER_FILE_NAME))?;
    let dst = grant_fingerprint(&stage.join(LEDGER_FILE_NAME))?;
    if src != dst {
        return Err(MigrateError::new("grants", "任务授权对账失败"));
    }
    Ok(())
}

fn verify_job_counts(config_root: &Path, stage: &Path) -> Result<()> {
    for id in crate::registry::display_order() {
        let Some(hooks) = task_hooks(id) else {
            continue;
        };
        let src = job_row_count(&config_root.join(hooks.jobs_db))?;
        let dst = job_row_count(&stage.join(hooks.jobs_db))?;
        if src != dst {
            return Err(MigrateError::new("jobs", "任务库行数对账失败"));
        }
    }
    Ok(())
}

fn finish_after_switch(
    config_root: &Path,
    journal: &mut MigrateJournal,
    fault: FaultInject,
) -> Result<MigrateOutcome> {
    if journal.stage == MigrateStage::Switching {
        switch_layout(config_root, journal, FaultInject::None)?;
        persist_stage(config_root, journal, MigrateStage::Switched, fault)?;
    }
    keep_revoked_token_cleared(config_root, journal)?;
    persist_stage(config_root, journal, MigrateStage::Completed, fault)?;
    Ok(outcome(journal, &finish_message()))
}

pub fn refuse_snapshot_overwrite(config_root: &Path, journal: &MigrateJournal) -> Result<()> {
    refuse_overwrite_if_new_writes(config_root, journal)
}
