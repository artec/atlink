//! 检查、下载、校验、等待、排空、切换、自检与恢复的编排入口。

use super::download::{DirSource, MemorySource, PackageSource, download_verified, staging_dir};
use super::drain::{require_drain_or_postpone, require_idle};
use super::error::{Result, UpdateError};
use super::extract::{copy_executable_atomic, copy_into_version_dir, install_verified_package};
#[cfg(target_os = "macos")]
use super::extract::{find_macos_app, install_macos_app_atomic};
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
use super::remote::{
    HttpPackageSource, RemoteUpdateConfig, fetch_remote_manifest, probe_release_packages,
};
use super::selfcheck::{accept_offline_healthy, isolated_self_check_root, run_self_check};
use super::trust::{TrustRoot, assert_trust_root, production_trust_root};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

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
    pub remote: Option<RemoteUpdateConfig>,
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
            remote: Some(RemoteUpdateConfig::production()),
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
    let resolved = match resolve_request_sources(req) {
        Ok(resolved) => resolved,
        Err(err) => return unavailable(err.code, &err.message),
    };
    let Some(manifest) = resolved.manifest.as_ref() else {
        return unavailable("no-manifest", "没有可验证的更新清单");
    };
    let host = match host_target() {
        Ok(host) => host,
        Err(err) => return unavailable(err.code, &err.message),
    };
    let input = OfferInput {
        manifest,
        trust: &resolved.trust,
        allow_test_trust_root: resolved.allow_test_trust_root,
        launcher_version: &resolved.launcher_version,
        storage_version: STORAGE_VERSION,
        current_version: &resolved.current_version,
        trusted_sequence: load_trusted_sequence(&resolved.config_root),
        trusted_digest: load_trusted_digest(&resolved.config_root),
        persisted_revoked_key_ids: load_revoked_key_ids(&resolved.config_root),
        registry: &resolved.registry,
        host,
        require_all_package_bytes: false,
    };
    if let Err(err) = persist_verified_revocations(&resolved, &input) {
        return unavailable(err.code, &err.message);
    }
    let decision = evaluate_offer(&input);
    outcome_from_decision(decision)
}

/// 解析在线更新源：先检内置信任根（为空立即拒绝且不发请求），再验清单签名，最后查 npmjs 五包公开状态。
fn resolve_request_sources(req: &UpdateRequest) -> Result<UpdateRequest> {
    let mut resolved = req.clone();
    let fetched_remote = resolved.manifest.is_none();
    if fetched_remote {
        let Some(remote) = resolved.remote.as_ref() else {
            return Err(UpdateError::new("no-manifest", "没有可验证的更新清单"));
        };
        assert_trust_root(&resolved.trust, resolved.allow_test_trust_root)?;
        resolved.manifest = Some(fetch_remote_manifest(remote)?);
    }
    if fetched_remote
        && resolved.registry.is_empty()
        && resolved.package_dir.is_none()
        && let (Some(manifest), Some(remote)) =
            (resolved.manifest.as_ref(), resolved.remote.as_ref())
    {
        let verified = verify_manifest(manifest, &resolved.trust, resolved.allow_test_trust_root)?;
        if super::manifest::compare_stable_version(&verified.version, &resolved.current_version)
            .is_ok_and(|ord| ord > 0)
        {
            resolved.registry = probe_release_packages(remote, &verified)?;
        }
    }
    Ok(resolved)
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
    let resolved = match resolve_request_sources(req) {
        Ok(resolved) => resolved,
        Err(err) => {
            persist_stage(&req.config_root, journal, UpdateStage::Failed)?;
            return Ok(unavailable(err.code, &err.message));
        }
    };
    let checked = check_update(&resolved);
    if !checked.available {
        persist_stage(&req.config_root, journal, UpdateStage::Failed)?;
        return Ok(checked);
    }
    ensure_bootstrap_program_layout(&resolved, layout)?;
    download_and_verify(&resolved, layout, journal)?;
    let was_paused = wait_and_drain(&resolved, gate, journal)?;
    switch_and_accept(&resolved, gate, layout, journal, was_paused)
}

/// 确保配置根下已安装稳定的常驻入口（macOS 优先已签名 `ATLink.app/Contents/MacOS/ATLink`，其余为 `ATLink`）。
///
/// - 若 `runtime/install.json` 已记录入口：入口缺失则拒绝覆盖并返回 `missing-binary`，否则原样沿用；
/// - 若尚未安装稳定入口，则原子复制当前二进制（及随包已签名的 `ATLink.app`）到稳定目录，脱离 `_npx` 临时缓存。
pub fn ensure_stable_program_installed(config_root: &Path) -> Result<PathBuf> {
    atlink_client::ensure_secure_dir_0700(config_root)
        .map_err(|e| UpdateError::new("bootstrap", e.to_string()))?;
    let program_dir = program_dir_from_env(config_root);
    if let Some(recorded) = read_recorded_install_program(config_root) {
        if !recorded.is_file() {
            return Err(UpdateError::new(
                "missing-binary",
                format!(
                    "已安装程序不在记录路径 `{}`。请重新定位稳定入口后再打开。",
                    recorded.display()
                ),
            ));
        }
        let canon_prog_dir = program_dir
            .canonicalize()
            .unwrap_or_else(|_| program_dir.clone());
        let canon_recorded = recorded.canonicalize().unwrap_or_else(|_| recorded.clone());
        if recorded.starts_with(&program_dir) || canon_recorded.starts_with(&canon_prog_dir) {
            let layout = ProgramLayout::open(&program_dir)?;
            ensure_version_entry(&layout)?;
        }
        return Ok(recorded);
    }
    install_current_exe_into_program_dir(config_root, &program_dir)
}

fn read_recorded_install_program(config_root: &Path) -> Option<PathBuf> {
    let record_path = config_root.join("runtime").join("install.json");
    let bytes = std::fs::read(record_path).ok()?;
    let value: Value = serde_json::from_slice(&bytes).ok()?;
    for key in ["launcherPath", "programPath"] {
        if let Some(raw) = value.get(key).and_then(Value::as_str) {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                return Some(PathBuf::from(trimmed));
            }
        }
    }
    None
}

fn install_current_exe_into_program_dir(config_root: &Path, program_dir: &Path) -> Result<PathBuf> {
    let exe = current_executable_path()?;
    super::download::refuse_unverified_run(&exe)?;
    let layout = ProgramLayout::open(program_dir)?;
    let host = host_target()?;
    let version = env!("CARGO_PKG_VERSION");
    if !layout.binary_path(version, host).is_file() {
        copy_into_version_dir(&exe, &layout.version_dir(version, host), host)?;
    }
    ensure_named_launcher(&layout, &exe)?;
    try_sync_macos_app(config_root, &layout, &exe);
    if !super::layout::current_is_runnable(&layout, host) {
        super::layout::write_pointer(&layout, super::layout::CURRENT_FILE, version)?;
    }
    let target = super::layout::preferred_launcher_path(&layout);
    let canonical_target = target.canonicalize().unwrap_or_else(|_| target.clone());
    write_bootstrap_install_record(config_root, &canonical_target, true)?;
    Ok(canonical_target)
}

fn ensure_named_launcher(layout: &ProgramLayout, exe: &Path) -> Result<()> {
    let launcher = super::layout::launcher_path(layout);
    if !launcher.is_file() {
        copy_executable_atomic(exe, &launcher)?;
    }
    Ok(())
}

fn try_sync_macos_app(config_root: &Path, layout: &ProgramLayout, exe: &Path) {
    #[cfg(target_os = "macos")]
    {
        let mut candidates = Vec::new();
        if let Some(parent) = exe.parent() {
            candidates.push(parent);
        }
        let extracted = config_root.join("recovery").join("extracted");
        let dest = super::layout::macos_app_path(layout);
        for root in candidates
            .into_iter()
            .chain(std::iter::once(extracted.as_path()))
        {
            if let Some(src_app) = find_macos_app(root)
                && install_macos_app_atomic(&src_app, &dest, true).is_ok()
            {
                break;
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = (config_root, layout, exe);
}

fn ensure_version_entry(layout: &ProgramLayout) -> Result<()> {
    let host = host_target()?;
    if super::layout::current_is_runnable(layout, host) {
        return Ok(());
    }
    let exe = current_executable_path()?;
    super::download::refuse_unverified_run(&exe)?;
    let version = env!("CARGO_PKG_VERSION");
    if !layout.binary_path(version, host).is_file() {
        copy_into_version_dir(&exe, &layout.version_dir(version, host), host)?;
    }
    super::layout::write_pointer(layout, super::layout::CURRENT_FILE, version)
}

fn current_executable_path() -> Result<PathBuf> {
    std::env::current_exe()
        .ok()
        .map(|path| path.canonicalize().unwrap_or(path))
        .ok_or_else(|| UpdateError::new("bootstrap", "无法定位当前运行程序"))
}

/// 首次一键升级时若尚未初始化 `~/.atlink/program/`，自动复制当前稳定可执行文件建立 `launcher` 与可回退旧版。
fn ensure_bootstrap_program_layout(req: &UpdateRequest, layout: &ProgramLayout) -> Result<()> {
    if layout.current_version().is_some() {
        return Ok(());
    }
    let exe = current_executable_path()?;
    let exe_str = exe.to_string_lossy();
    if ["/_npx/", "/.npm/", "/npm-cache/", "/node_modules/"]
        .iter()
        .any(|marker| exe_str.contains(marker))
    {
        return Err(UpdateError::new(
            "unstable-launcher",
            "当前正从临时 npx/node_modules 缓存运行，请先安装稳定入口再升级",
        ));
    }
    let host = host_target()?;
    let current_dir = layout.version_dir(&req.current_version, host);
    copy_into_version_dir(&exe, &current_dir, host)?;
    let launcher = super::layout::launcher_path(layout);
    if !launcher.is_file() {
        copy_executable_atomic(&exe, &launcher)?;
    }
    super::layout::write_pointer(layout, super::layout::CURRENT_FILE, &req.current_version)?;
    write_bootstrap_install_record(&req.config_root, &launcher, false)?;
    Ok(())
}

fn write_bootstrap_install_record(
    config_root: &Path,
    launcher: &Path,
    overwrite: bool,
) -> Result<()> {
    let runtime_dir = config_root.join("runtime");
    let record_path = runtime_dir.join("install.json");
    if !overwrite && record_path.is_file() {
        return Ok(());
    }
    atlink_client::ensure_secure_dir_0700(&runtime_dir)
        .map_err(|e| UpdateError::new("bootstrap", e.to_string()))?;
    let cwd = config_root
        .canonicalize()
        .unwrap_or_else(|_| config_root.to_path_buf());
    let launcher_text = crate::platform::windows::windows_tray::strip_windows_verbatim_prefix(
        &launcher.to_string_lossy(),
    );
    let cwd_text = crate::platform::windows::windows_tray::strip_windows_verbatim_prefix(
        &cwd.to_string_lossy(),
    );
    let body = serde_json::json!({
        "launcherPath": launcher_text,
        "programPath": launcher_text,
        "serviceCwd": cwd_text,
    });
    atlink_client::atomic_write_0600(&record_path, body.to_string().as_bytes())
        .map_err(|e| UpdateError::new("bootstrap", e.to_string()))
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
    #[cfg(target_os = "macos")]
    if let Some(src_app) = find_macos_app(&extracted) {
        let dest_app = super::layout::macos_app_path(layout);
        install_macos_app_atomic(&src_app, &dest_app, !req.allow_test_trust_root)?;
    }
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
) -> Result<bool> {
    persist_stage(&req.config_root, journal, UpdateStage::WaitingIdle)?;
    if let Err(err) = wait_until_idle(req, gate) {
        persist_stage(&req.config_root, journal, UpdateStage::Postponed)?;
        return Err(err);
    }
    let view = view_from_gate(gate)?;
    let was_paused = view.paused;
    persist_stage(&req.config_root, journal, UpdateStage::Draining)?;
    if let Err(err) = require_drain_or_postpone(&view, req.auto_switch) {
        let _ = gate.resume();
        persist_stage(&req.config_root, journal, UpdateStage::Postponed)?;
        return Err(err);
    }
    gate.pause()?;
    if view.in_flight > 0 {
        if !was_paused {
            let _ = gate.resume();
        }
        persist_stage(&req.config_root, journal, UpdateStage::Postponed)?;
        return Err(UpdateError::new("drain-timeout", "排空超时，已恢复服务"));
    }
    persist_stage(&req.config_root, journal, UpdateStage::Stopping)?;
    if let Err(err) = gate.quit() {
        if !was_paused {
            let _ = gate.resume();
        }
        return Err(err);
    }
    if gate.scheduler_count() > 0 {
        return Err(UpdateError::new(
            "scheduler-conflict",
            "旧调度器仍持锁，禁止启动第二份",
        ));
    }
    Ok(was_paused)
}

fn switch_and_accept(
    req: &UpdateRequest,
    gate: &dyn ServiceGate,
    layout: &ProgramLayout,
    journal: &mut UpdateJournal,
    was_paused: bool,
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
    accept_new_version(req, gate, layout, journal, was_paused)
}

fn accept_new_version(
    req: &UpdateRequest,
    gate: &dyn ServiceGate,
    layout: &ProgramLayout,
    journal: &mut UpdateJournal,
    was_paused: bool,
) -> Result<UpdateOutcome> {
    persist_stage(&req.config_root, journal, UpdateStage::SelfChecking)?;
    let host = host_target()?;
    let binary = layout.binary_path(&journal.to_version, host);
    let isolated = isolated_self_check_root(&req.config_root)?;
    match run_self_check(&binary, &isolated, &journal.to_version, req.fault) {
        Ok(_) => finish_accept(req, gate, layout, journal, was_paused),
        Err(err) => {
            eprintln!("[atlink-update] 新版本自检失败，正在回滚：{err}");
            rollback_program(&req.config_root, layout, journal)?;
            if let Err(restart_err) = gate.start() {
                eprintln!("[atlink-update] 回滚后重启旧服务失败：{restart_err}");
            } else if !was_paused {
                let _ = gate.resume();
            }
            Err(err)
        }
    }
}

fn finish_accept(
    req: &UpdateRequest,
    gate: &dyn ServiceGate,
    layout: &ProgramLayout,
    journal: &mut UpdateJournal,
    was_paused: bool,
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
        eprintln!("[atlink-update] 启动新版本服务失败，正在回滚：{err}");
        rollback_program(&req.config_root, layout, journal)?;
        if let Err(restart_err) = gate.start() {
            eprintln!("[atlink-update] 回滚后重启旧服务失败：{restart_err}");
        } else if !was_paused {
            let _ = gate.resume();
        }
        return Err(err);
    }
    if !was_paused {
        let _ = gate.resume();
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
    let host = host_target()?;
    let has_in_memory_host = req
        .registry
        .get(host.package)
        .is_some_and(|entry| !entry.bytes.is_empty());
    if has_in_memory_host {
        let mut files = BTreeMap::new();
        for (name, item) in &req.registry {
            files.insert(name.clone(), item.bytes.clone());
        }
        return Ok(Box::new(MemorySource {
            files,
            fault: req.fault,
        }));
    }
    if let Some(remote) = &req.remote {
        return Ok(Box::new(HttpPackageSource {
            config: remote.clone(),
            fault: req.fault,
        }));
    }
    Ok(Box::new(MemorySource {
        files: BTreeMap::new(),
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
