//! 默认只读预览。不写 recovery、不改权限、不搬文件。

use super::error::Result;
use super::inventory::scan_inventory;
use super::journal::{MigrateJournal, load_journal};
use super::ownership::{Ownership, determine_ownership, mixed_history};
use super::preflight::preview_blockers;
use super::sqlite::snapshot_ledger;
use atlink_client::BoundIdentity;
use serde::Serialize;
use std::path::Path;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PreviewReport {
    pub read_only: bool,
    pub already_migrated: bool,
    pub agent_id: String,
    pub ledger_id: String,
    pub last_acked_seq: u64,
    pub lease_epoch: u64,
    pub pending_finalized: u64,
    pub known_files: Vec<String>,
    pub unknown_files: Vec<String>,
    pub adapters_with_files: Vec<String>,
    pub mixed_history: bool,
    pub ownership: String,
    pub needs_confirm: bool,
    pub blockers: Vec<String>,
    pub journal_stage: String,
    pub notes: Vec<String>,
}

pub fn preview_migrate(config_root: &Path, confirm_adapter: Option<&str>) -> Result<PreviewReport> {
    let inv = scan_inventory(config_root)?;
    let journal = load_journal_readonly(config_root);
    let identity = BoundIdentity::load_from_dir(config_root).ok();
    let snap = snapshot_ledger(&config_root.join("ledger.sqlite")).ok();
    let ownership = determine_ownership(&inv, confirm_adapter).unwrap_or(Ownership::Empty);
    Ok(build_report(
        &inv,
        identity.as_ref(),
        snap.as_ref(),
        &ownership,
        &journal,
        preview_blockers(config_root),
    ))
}

fn load_journal_readonly(config_root: &Path) -> MigrateJournal {
    let path = config_root
        .join("recovery")
        .join(super::journal::JOURNAL_FILE);
    if !path.is_file() {
        return MigrateJournal::idle();
    }
    load_journal(config_root).unwrap_or_else(|_| MigrateJournal::idle())
}

fn build_report(
    inv: &super::inventory::Inventory,
    identity: Option<&BoundIdentity>,
    snap: Option<&super::journal::LedgerSnapshot>,
    ownership: &Ownership,
    journal: &MigrateJournal,
    blockers: Vec<String>,
) -> PreviewReport {
    let (ownership_text, needs_confirm) = ownership_label(ownership);
    PreviewReport {
        read_only: true,
        already_migrated: inv.already_migrated,
        agent_id: identity.map(|i| i.agent_id.clone()).unwrap_or_default(),
        ledger_id: identity
            .map(|i| i.ledger_id.clone())
            .or_else(|| snap.map(|s| s.ledger_id.clone()))
            .unwrap_or_default(),
        last_acked_seq: snap.map(|s| s.last_acked_seq).unwrap_or(0),
        lease_epoch: snap.map(|s| s.lease_epoch).unwrap_or(0),
        pending_finalized: snap.map(|s| s.pending_finalized).unwrap_or(0),
        known_files: inv.known.clone(),
        unknown_files: inv.unknown.clone(),
        adapters_with_files: inv.adapters_with_files.clone(),
        mixed_history: mixed_history(inv),
        ownership: ownership_text,
        needs_confirm,
        blockers,
        journal_stage: journal.stage.as_str().into(),
        notes: preview_notes(inv, needs_confirm),
    }
}

fn ownership_label(ownership: &Ownership) -> (String, bool) {
    match ownership {
        Ownership::Unique { adapter_id } if adapter_id.is_empty() => {
            ("unique-single-assistant".into(), false)
        }
        Ownership::Unique { adapter_id } => (format!("unique:{adapter_id}"), false),
        Ownership::NeedsConfirm { adapters } => {
            (format!("needs-confirm:{}", adapters.join(",")), true)
        }
        Ownership::Empty => ("none".into(), false),
    }
}

fn preview_notes(inv: &super::inventory::Inventory, needs_confirm: bool) -> Vec<String> {
    let mut notes = vec![
        "预览只读，不会搬迁文件。".into(),
        "未知文件将留在原处，不会被当成可执行授权。".into(),
        "未升级设备登记时继续单助手，不会把根身份复制到多个实例。".into(),
    ];
    if needs_confirm {
        notes.push("旧目录轮换过多个助手，不能按最后一次显示名归属，需本机确认。".into());
    }
    if mixed_history(inv) {
        notes.push("混杂历史将按原文保留，不会猜测拆分。存疑任务保持暂停。".into());
    }
    notes
}
