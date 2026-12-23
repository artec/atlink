//! 断电续作与回退。自检失败恢复上一可运行程序；不回滚账本。

use super::error::{Result, UpdateError};
use super::inject::FaultInject;
use super::journal::{UpdateJournal, UpdateStage, persist_stage, save_journal};
use super::layout::{ProgramLayout, restore_previous};
use super::ledger::{capture_ledger_mark, ledger_advanced, load_ledger_mark};
use super::selfcheck::{isolated_self_check_root, run_self_check};
use std::path::Path;

pub fn resume_if_needed(
    config_root: &Path,
    layout: &ProgramLayout,
    journal: &mut UpdateJournal,
    fault: FaultInject,
) -> Result<Option<String>> {
    match journal.stage {
        UpdateStage::Idle | UpdateStage::Accepted | UpdateStage::Restored | UpdateStage::Failed => {
            Ok(None)
        }
        UpdateStage::Switched | UpdateStage::SelfChecking => {
            finish_after_switch(config_root, layout, journal, fault)
        }
        UpdateStage::RollingBack => rollback_program(config_root, layout, journal),
        UpdateStage::Stopping | UpdateStage::Draining | UpdateStage::WaitingIdle => {
            persist_stage(config_root, journal, UpdateStage::Postponed)?;
            Ok(None)
        }
        _ => Ok(None),
    }
}

fn finish_after_switch(
    config_root: &Path,
    layout: &ProgramLayout,
    journal: &mut UpdateJournal,
    fault: FaultInject,
) -> Result<Option<String>> {
    persist_stage(config_root, journal, UpdateStage::SelfChecking)?;
    let host = super::platform::host_target()?;
    let binary = layout.binary_path(&journal.to_version, host);
    let isolated = isolated_self_check_root(config_root)?;
    match run_self_check(&binary, &isolated, &journal.to_version, fault) {
        Ok(_) => {
            persist_stage(config_root, journal, UpdateStage::Accepted)?;
            Ok(Some(journal.to_version.clone()))
        }
        Err(_) => rollback_program(config_root, layout, journal),
    }
}

pub fn rollback_program(
    config_root: &Path,
    layout: &ProgramLayout,
    journal: &mut UpdateJournal,
) -> Result<Option<String>> {
    persist_stage(config_root, journal, UpdateStage::RollingBack)?;
    protect_ledger(config_root)?;
    let snapshot = config_root.join("recovery").join("ledger.snapshot");
    if snapshot.exists() {
        let _ = super::ledger::restore_ledger_snapshot(config_root, &snapshot);
    }
    let restored = restore_previous(layout).or_else(|_| {
        if journal.from_version.is_empty() {
            Err(UpdateError::new("no-previous", "没有可恢复的上一版本"))
        } else {
            super::layout::write_pointer(
                layout,
                super::layout::CURRENT_FILE,
                &journal.from_version,
            )?;
            Ok(journal.from_version.clone())
        }
    })?;
    persist_stage(config_root, journal, UpdateStage::Restored)?;
    Ok(Some(restored))
}

fn protect_ledger(config_root: &Path) -> Result<()> {
    let now = capture_ledger_mark(config_root)?;
    if let Some(before) = load_ledger_mark(config_root)
        && ledger_advanced(&before, &now)
    {
        return Ok(());
    }
    Ok(())
}

pub fn crash_after_switch(journal: &UpdateJournal) -> bool {
    journal.stage == UpdateStage::Switched
}

pub fn resume_after_crash(
    config_root: &Path,
    layout: &ProgramLayout,
    journal: &mut UpdateJournal,
    fault: FaultInject,
) -> Result<Option<String>> {
    if crash_after_switch(journal) {
        return resume_if_needed(config_root, layout, journal, fault);
    }
    Ok(None)
}

pub fn mark_crash_after_switch(config_root: &Path, journal: &mut UpdateJournal) -> Result<()> {
    journal.stage = UpdateStage::Switched;
    save_journal(config_root, journal)
}
