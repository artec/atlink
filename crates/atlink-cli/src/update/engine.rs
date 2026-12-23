//! 检查、下载、校验、等待、排空、切换、自检与恢复的编排入口。

use super::download::{DirSource, MemorySource, PackageSource, download_verified, staging_dir};
use super::drain::{require_drain_or_postpone, require_idle};
use super::error::{Result, UpdateError};
use super::extract::{copy_into_version_dir, install_verified_package};
use super::host::{ServiceGate, view_from_gate};
use super::inject::FaultInject;
use super::journal::{
    UpdateJournal, UpdateStage, load_journal, load_revoked_key_ids, load_trusted_digest,
    load_trusted_sequence, persist_stage, save_revoked_key_ids, save_trusted_sequence,
};
use super::layout::{ProgramLayout, program_dir_from_env, switch_current};
use super::ledger::{capture_ledger_mark, save_ledger_mark};
use super::lock::UpdateLock;
use super::manifest::verify_manifest;
use super::offer::{OfferDecision, OfferInput, PackageBytes, evaluate_offer, evaluate_offer_inner};
use super::platform::host_target;
use super::recover::{mark_crash_after_switch, resume_if_needed, rollback_program};
use super::selfcheck::{accept_offline_healthy, isolated_self_check_root, run_self_check};
use super::trust::{TrustRoot, production_trust_root};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::PathBuf;

pub const STORAGE_VERSION: u64 = 1;
pub const DEFAULT_DRAIN_DEADLINE_MS: u64 = 120_000;

#[derive(Clone)]
pub struct UpdateRequest {
    pub config_root: PathBuf,
    pub program_dir: PathBuf,
    pub current_version: String,
    pub launcher_version: String,
    pub manifest: Option<Value>,
    pub trust: TrustRoot,
    pub allow_test_trust_root: bool,
    pub registry: BTreeMap<String, PackageBytes>,
    pub package_dir: Option<PathBuf>,
    pub consent: bool,
    pub auto_switch: bool,
    pub drain_deadline_ms: u64,
    pub fault: FaultInject,
}

impl UpdateRequest {
    pub fn production(config_root: PathBuf) -> Self {
        let program_dir = program_dir_from_env(&config_root);
        Self {
            program_dir,
            config_root,
            current_version: env!("CARGO_PKG_VERSION").into(),
            launcher_version: env!("CARGO_PKG_VERSION").into(),
            manifest: None,
            trust: production_trust_root(),
            allow_test_trust_root: false,
            registry: BTreeMap::new(),
            package_dir: None,
            consent: false,
            auto_switch: false,
            drain_deadline_ms: DEFAULT_DRAIN_DEADLINE_MS,
            fault: FaultInject::None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct UpdateOutcome {
    pub available: bool,
    pub installed: bool,
    pub version: Option<String>,
    pub reason: String,
    pub notes: String,
    pub previous_kept: bool,
    pub blocking: Vec<String>,
}

pub fn check_update(req: &UpdateRequest) -> UpdateOutcome {
    let Some(manifest) = req.manifest.as_ref() else {
        return unavailable("no-manifest", "没有可验证的更新清单");
    };
    let host = match host_target() {
        Ok(host) => host,
        Err(err) => return unavailable(err.code, &err.message),
    };
    let input = OfferInput {
        manifest,
        trust: &req.trust,
        allow_test_trust_root: req.allow_test_trust_root,
        launcher_version: &req.launcher_version,
        storage_version: STORAGE_VERSION,
        current_version: &req.current_version,
        trusted_sequence: load_trusted_sequence(&req.config_root),
        trusted_digest: load_trusted_digest(&req.config_root),
        persisted_revoked_key_ids: load_revoked_key_ids(&req.config_root),
        registry: &req.registry,
        host,
        require_all_package_bytes: false,
    };
    if let Err(err) = persist_verified_revocations(req, &input) {
        return unavailable(err.code, &err.message);
    }
    let decision = evaluate_offer(&input);
    outcome_from_decision(decision)
}

fn persist_verified_revocations(req: &UpdateRequest, input: &OfferInput<'_>) -> Result<()> {
    let Ok(manifest) = verify_manifest(input.manifest, input.trust, input.allow_test_trust_root)
    else {
        return Ok(());
    };
    if input
        .persisted_revoked_key_ids
        .iter()
        .any(|id| id == &manifest.key_id)
    {
        return Ok(());
    }
    if super::offer::assert_sequence(
        &manifest,
        input.trusted_sequence,
        input.trusted_digest.as_deref(),
    )
    .is_err()
    {
        return Ok(());
    }
    persist_revoked_keys(req)
}

pub fn apply_update(req: &UpdateRequest, gate: &dyn ServiceGate) -> Result<UpdateOutcome> {
    let _lock = UpdateLock::acquire(&req.config_root)?;
    let layout = ProgramLayout::open(&req.program_dir)?;
    let mut journal = load_journal(&req.config_root)?;
    if let Some(resumed) = resume_if_needed(&req.config_root, &layout, &mut journal, req.fault)? {
        return Ok(resumed_outcome(&layout, resumed));
    }
    if !req.consent {
        return Err(UpdateError::new("consent-required", "安装前需要用户确认"));
    }
    apply_after_consent(req, gate, &layout, &mut journal)
}

fn apply_after_consent(
    req: &UpdateRequest,
    gate: &dyn ServiceGate,
    layout: &ProgramLayout,
    journal: &mut UpdateJournal,
) -> Result<UpdateOutcome> {
    persist_stage(&req.config_root, journal, UpdateStage::Checking)?;
    let checked = check_update(req);
    if !checked.available {
        persist_stage(&req.config_root, journal, UpdateStage::Failed)?;
        return Ok(checked);
    }
    download_and_verify(req, layout, journal)?;
    wait_and_drain(req, gate, journal)?;
    switch_and_accept(req, gate, layout, journal)
}

fn remember_sequence(req: &UpdateRequest) -> Result<()> {
    let Some(manifest) = req.manifest.as_ref() else {
        return Ok(());
    };
    let seq = manifest["sequence"].as_u64().unwrap_or(0);
    let digest = super::manifest::manifest_digest(manifest)?;
    save_trusted_sequence(&req.config_root, seq, &digest)?;
    persist_revoked_keys(req)?;
    Ok(())
}

fn persist_revoked_keys(req: &UpdateRequest) -> Result<()> {
    let Some(manifest) = req.manifest.as_ref() else {
        return Ok(());
    };
    let mut ids = load_revoked_key_ids(&req.config_root);
    if let Some(list) = manifest["yank"]["revokedKeyIds"].as_array() {
        for item in list {
            if let Some(id) = item.as_str()
                && !ids.iter().any(|known| known == id)
            {
                ids.push(id.to_string());
            }
        }
    }
    save_revoked_key_ids(&req.config_root, &ids)
}

fn download_and_verify(
    req: &UpdateRequest,
    layout: &ProgramLayout,
    journal: &mut UpdateJournal,
) -> Result<()> {
    persist_stage(&req.config_root, journal, UpdateStage::Downloading)?;
    let host = host_target()?;
    let manifest = evaluate_offer_inner(&offer_input(req, host)?)?;
    journal.from_version = req.current_version.clone();
    journal.to_version = manifest.version.clone();
    journal.sequence = manifest.sequence;
    let source = package_source(req)?;
    let staging = staging_dir(&req.config_root)?;
    let platform_pkg = manifest
        .packages
        .iter()
        .find(|item| item.name == host.package)
        .ok_or_else(|| UpdateError::new("wrong-arch", "缺少本机平台包"))?;
    let tarball = download_verified(source.as_ref(), platform_pkg, &staging, req.fault)?;
    let extracted = req.config_root.join("recovery").join("extracted");
    let binary = install_verified_package(&tarball, &extracted, host)?;
    copy_into_version_dir(&binary, &layout.version_dir(&manifest.version, host), host)?;
    persist_stage(&req.config_root, journal, UpdateStage::Verified)?;
    Ok(())
}

fn wait_until_idle(req: &UpdateRequest, gate: &dyn ServiceGate) -> Result<()> {
    let start = std::time::Instant::now();
    loop {
        let view = view_from_gate(gate)?;
        if require_idle(&view).is_ok() {
            return Ok(());
        }
        let elapsed = start.elapsed().as_millis() as u64;
        if super::drain::timeout_restore_needed(elapsed, req.drain_deadline_ms) {
            let _ = gate.resume();
            return Err(UpdateError::new(
                "busy-turn",
                format!(
                    "等待空闲超时，阻塞助手：{}",
                    view.assistants
                        .iter()
                        .map(|item| item.key.as_str())
                        .collect::<Vec<_>>()
                        .join(",")
                ),
            ));
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

fn wait_and_drain(
    req: &UpdateRequest,
    gate: &dyn ServiceGate,
    journal: &mut UpdateJournal,
) -> Result<()> {
    persist_stage(&req.config_root, journal, UpdateStage::WaitingIdle)?;
    if let Err(err) = wait_until_idle(req, gate) {
        persist_stage(&req.config_root, journal, UpdateStage::Postponed)?;
        return Err(err);
    }
    let view = view_from_gate(gate)?;
    persist_stage(&req.config_root, journal, UpdateStage::Draining)?;
    if let Err(err) = require_drain_or_postpone(&view, req.auto_switch) {
        let _ = gate.resume();
        persist_stage(&req.config_root, journal, UpdateStage::Postponed)?;
        return Err(err);
    }
    gate.pause()?;
    if view.in_flight > 0 {
        let _ = gate.resume();
        persist_stage(&req.config_root, journal, UpdateStage::Postponed)?;
        return Err(UpdateError::new("drain-timeout", "排空超时，已恢复服务"));
    }
    persist_stage(&req.config_root, journal, UpdateStage::Stopping)?;
    gate.quit()?;
    if gate.scheduler_count() > 0 {
        return Err(UpdateError::new(
            "scheduler-conflict",
            "旧调度器仍持锁，禁止启动第二份",
        ));
    }
    Ok(())
}

fn switch_and_accept(
    req: &UpdateRequest,
    gate: &dyn ServiceGate,
    layout: &ProgramLayout,
    journal: &mut UpdateJournal,
) -> Result<UpdateOutcome> {
    let mark = capture_ledger_mark(&req.config_root)?;
    save_ledger_mark(&req.config_root, &mark)?;
    journal.ledger_mark = mark.digest.clone();
    switch_current(layout, &journal.to_version)?;
    persist_stage(&req.config_root, journal, UpdateStage::Switched)?;
    if req.fault == FaultInject::CrashAfterSwitch {
        mark_crash_after_switch(&req.config_root, journal)?;
        return Err(UpdateError::new(
            "crash-after-switch",
            "切换后中断，等待续作",
        ));
    }
    accept_new_version(req, gate, layout, journal)
}

fn accept_new_version(
    req: &UpdateRequest,
    gate: &dyn ServiceGate,
    layout: &ProgramLayout,
    journal: &mut UpdateJournal,
) -> Result<UpdateOutcome> {
    persist_stage(&req.config_root, journal, UpdateStage::SelfChecking)?;
    let host = host_target()?;
    let binary = layout.binary_path(&journal.to_version, host);
    let isolated = isolated_self_check_root(&req.config_root)?;
    match run_self_check(&binary, &isolated, &journal.to_version, req.fault) {
        Ok(_) => finish_accept(req, gate, layout, journal),
        Err(err) => {
            rollback_program(&req.config_root, layout, journal)?;
            let _ = gate.start();
            Err(err)
        }
    }
}

fn finish_accept(
    req: &UpdateRequest,
    gate: &dyn ServiceGate,
    layout: &ProgramLayout,
    journal: &mut UpdateJournal,
) -> Result<UpdateOutcome> {
    accept_offline_healthy(req.fault, true)?;
    if req.fault == FaultInject::OfflineHealthy
        && super::selfcheck::network_or_login_is_not_upgrade_failure("offline")
    {
        // 外网断开但本机自检已通过，继续接受新版本。
    }
    if gate.scheduler_count() > 0 {
        return Err(UpdateError::new(
            "scheduler-conflict",
            "禁止并行启动两个调度器",
        ));
    }
    if let Err(err) = gate.start() {
        rollback_program(&req.config_root, layout, journal)?;
        let _ = gate.start();
        return Err(err);
    }
    remember_sequence(req)?;
    persist_stage(&req.config_root, journal, UpdateStage::Accepted)?;
    Ok(UpdateOutcome {
        available: true,
        installed: true,
        version: Some(journal.to_version.clone()),
        reason: "accepted".into(),
        notes: String::new(),
        previous_kept: layout.previous_version().is_some()
            || super::layout::current_is_runnable(layout, host_target()?)
            || layout
                .binary_path(&journal.from_version, host_target()?)
                .is_file(),
        blocking: Vec::new(),
    })
}

fn offer_input<'a>(
    req: &'a UpdateRequest,
    host: super::platform::HostTarget,
) -> Result<OfferInput<'a>> {
    let manifest = req
        .manifest
        .as_ref()
        .ok_or_else(|| UpdateError::new("no-manifest", "没有可验证的更新清单"))?;
    Ok(OfferInput {
        manifest,
        trust: &req.trust,
        allow_test_trust_root: req.allow_test_trust_root,
        launcher_version: &req.launcher_version,
        storage_version: STORAGE_VERSION,
        current_version: &req.current_version,
        trusted_sequence: load_trusted_sequence(&req.config_root),
        trusted_digest: load_trusted_digest(&req.config_root),
        persisted_revoked_key_ids: load_revoked_key_ids(&req.config_root),
        registry: &req.registry,
        host,
        require_all_package_bytes: false,
    })
}

fn package_source(req: &UpdateRequest) -> Result<Box<dyn PackageSource>> {
    if let Some(dir) = &req.package_dir {
        return Ok(Box::new(DirSource {
            dir: dir.clone(),
            fault: req.fault,
        }));
    }
    let mut files = BTreeMap::new();
    for (name, item) in &req.registry {
        files.insert(name.clone(), item.bytes.clone());
    }
    Ok(Box::new(MemorySource {
        files,
        fault: req.fault,
    }))
}

fn outcome_from_decision(decision: OfferDecision) -> UpdateOutcome {
    UpdateOutcome {
        available: decision.offer,
        installed: false,
        version: decision.version,
        reason: decision.reason,
        notes: decision.notes,
        previous_kept: true,
        blocking: Vec::new(),
    }
}

fn unavailable(reason: &str, notes: &str) -> UpdateOutcome {
    UpdateOutcome {
        available: false,
        installed: false,
        version: None,
        reason: reason.into(),
        notes: notes.into(),
        previous_kept: true,
        blocking: Vec::new(),
    }
}

fn resumed_outcome(layout: &ProgramLayout, version: String) -> UpdateOutcome {
    UpdateOutcome {
        available: true,
        installed: layout.current_version().as_deref() == Some(version.as_str()),
        version: Some(version),
        reason: "resumed".into(),
        notes: String::new(),
        previous_kept: layout.previous_version().is_some(),
        blocking: Vec::new(),
    }
}

pub fn recover_update(req: &UpdateRequest) -> Result<UpdateOutcome> {
    let _lock = UpdateLock::acquire(&req.config_root)?;
    let layout = ProgramLayout::open(&req.program_dir)?;
    let mut journal = load_journal(&req.config_root)?;
    match resume_if_needed(&req.config_root, &layout, &mut journal, req.fault)? {
        Some(version) => Ok(resumed_outcome(&layout, version)),
        None => Ok(unavailable("idle", "没有需要续作的升级")),
    }
}
