//! `atlink update` 与 `atlink service update` 共用入口。普通升级不依赖 Node。

use super::engine::{UpdateRequest, apply_update, check_update, recover_update};
use super::host::{IpcGate, MemoryGate, ipc_available};
use super::inject::FaultInject;
use super::layout::program_dir_from_env;
use super::offer::PackageBytes;
use super::platform::{MAIN_PACKAGE, RELEASE_PACKAGES, host_target};
use super::selfcheck::{isolated_self_check_root, run_self_check};
use super::trust::production_trust_root;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub fn run_cli(args: &[String], default_root: PathBuf) -> Result<(), String> {
    let parsed = parse_args(args, default_root)?;
    if parsed.self_check {
        return run_local_self_check(&parsed);
    }
    if parsed.recover {
        return print_outcome(recover_update(&build_request(&parsed)?).map_err(|e| e.to_string())?);
    }
    let req = build_request(&parsed)?;
    if parsed.check_only {
        let outcome = check_update(&req);
        print_check(&outcome);
        return Ok(());
    }
    apply_from_cli(&parsed, req)
}

struct CliArgs {
    root: PathBuf,
    check_only: bool,
    consent: bool,
    recover: bool,
    self_check: bool,
    auto_switch: bool,
    manifest: Option<PathBuf>,
    package_dir: Option<PathBuf>,
    manifest_url: Option<String>,
    registry_url: Option<String>,
    fault: FaultInject,
}

fn parse_args(args: &[String], default_root: PathBuf) -> Result<CliArgs, String> {
    let mut parsed = CliArgs {
        root: default_root,
        check_only: false,
        consent: false,
        recover: false,
        self_check: false,
        auto_switch: false,
        manifest: None,
        package_dir: None,
        manifest_url: None,
        registry_url: None,
        fault: FaultInject::None,
    };
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--state-dir" => parsed.root = take_path(args, &mut i, "--state-dir")?,
            "--manifest" => parsed.manifest = Some(take_path(args, &mut i, "--manifest")?),
            "--package-dir" => parsed.package_dir = Some(take_path(args, &mut i, "--package-dir")?),
            "--manifest-url" => {
                parsed.manifest_url = Some(take_str(args, &mut i, "--manifest-url")?)
            }
            "--registry-url" => {
                parsed.registry_url = Some(take_str(args, &mut i, "--registry-url")?)
            }
            "--check" => parsed.check_only = true,
            "--yes" => parsed.consent = true,
            "--recover" => parsed.recover = true,
            "--self-check" => parsed.self_check = true,
            "--auto" => parsed.auto_switch = true,
            "--inject" => {
                return Err("正式升级入口不接受故障注入参数。".into());
            }
            other => return Err(format!("未知 update 参数 `{other}`")),
        }
        i += 1;
    }
    Ok(parsed)
}

fn take_str(args: &[String], i: &mut usize, flag: &str) -> Result<String, String> {
    *i += 1;
    args.get(*i)
        .cloned()
        .ok_or_else(|| format!("参数 {flag} 缺少取值"))
}

fn take_path(args: &[String], i: &mut usize, flag: &str) -> Result<PathBuf, String> {
    *i += 1;
    args.get(*i)
        .map(PathBuf::from)
        .ok_or_else(|| format!("参数 {flag} 缺少取值"))
}

fn build_request(parsed: &CliArgs) -> Result<UpdateRequest, String> {
    let mut req = UpdateRequest::production(parsed.root.clone());
    req.program_dir = program_dir_from_env(&parsed.root);
    req.consent = parsed.consent;
    req.auto_switch = parsed.auto_switch;
    req.fault = parsed.fault;
    req.package_dir = parsed.package_dir.clone();
    req.trust = production_trust_root();
    if let Some(remote) = req.remote.as_mut() {
        if let Some(url) = &parsed.manifest_url {
            remote.manifest_url = url.clone();
        }
        if let Some(url) = &parsed.registry_url {
            remote.registry_url = url.clone();
        }
    }
    if let Some(path) = &parsed.manifest {
        req.manifest = Some(read_json(path)?);
    }
    if let Some(dir) = &parsed.package_dir {
        req.registry = load_local_registry(dir, req.manifest.as_ref())?;
    }
    Ok(req)
}

fn apply_from_cli(parsed: &CliArgs, mut req: UpdateRequest) -> Result<(), String> {
    if !parsed.consent {
        return Err("安装更新需要 `--yes` 确认。可用 `--check` 只检查。".into());
    }
    req.consent = true;
    let outcome = if ipc_available(&parsed.root) {
        apply_update(&req, &IpcGate { root: &parsed.root })
    } else if crate::runtime::locate_service(&parsed.root).lock_held {
        return Err(
            "常驻服务仍持有锁但本机控制通道不可达。请先停止服务或等待服务恢复后再更新。".into(),
        );
    } else {
        apply_update(
            &req,
            &MemoryGate {
                snapshot: idle_snapshot(),
                paused: false,
                schedulers: 0,
                started: 0,
            },
        )
    }
    .map_err(|e| e.to_string())?;
    print_outcome(outcome)
}

fn idle_snapshot() -> Value {
    serde_json::json!({
        "paused": true,
        "online": false,
        "actualState": "stopped",
        "drainNegotiated": false,
        "inFlight": 0,
        "instances": []
    })
}

fn run_local_self_check(parsed: &CliArgs) -> Result<(), String> {
    let isolated = isolated_self_check_root(&parsed.root).map_err(|e| e.to_string())?;
    let binary = std::env::current_exe().map_err(|e| e.to_string())?;
    let report = run_self_check(&binary, &isolated, env!("CARGO_PKG_VERSION"), parsed.fault)
        .map_err(|e| e.to_string())?;
    println!("self-check ok {}", report.version);
    Ok(())
}

fn print_check(outcome: &super::engine::UpdateOutcome) {
    println!(
        "available : {}",
        if outcome.available { "yes" } else { "no" }
    );
    println!("installed : no");
    println!("reason    : {}", outcome.reason);
    if let Some(version) = &outcome.version {
        println!("version   : {version}");
    }
}

fn print_outcome(outcome: super::engine::UpdateOutcome) -> Result<(), String> {
    println!(
        "available : {}",
        if outcome.available { "yes" } else { "no" }
    );
    println!(
        "installed : {}",
        if outcome.installed { "yes" } else { "no" }
    );
    println!("reason    : {}", outcome.reason);
    if let Some(version) = outcome.version {
        println!("version   : {version}");
    }
    if !outcome.notes.is_empty() {
        println!("notes     : {}", outcome.notes);
    }
    if outcome.available
        || outcome.reason == "complete"
        || outcome.reason == "accepted"
        || outcome.reason == "idle"
    {
        Ok(())
    } else {
        Err(outcome.reason)
    }
}

fn read_json(path: &Path) -> Result<Value, String> {
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    serde_json::from_slice(&bytes).map_err(|e| e.to_string())
}

fn load_local_registry(
    dir: &Path,
    manifest: Option<&Value>,
) -> Result<BTreeMap<String, PackageBytes>, String> {
    let mut out = BTreeMap::new();
    let version = manifest
        .and_then(|item| item["version"].as_str())
        .unwrap_or("");
    for name in RELEASE_PACKAGES {
        let file = super::manifest::tarball_filename(name, version);
        let path = dir.join(file);
        if let Ok(bytes) = std::fs::read(&path) {
            out.insert(
                name.into(),
                PackageBytes {
                    status: "published".into(),
                    bytes,
                    reported_digest: None,
                },
            );
        }
    }
    let _ = MAIN_PACKAGE;
    let _ = host_target();
    Ok(out)
}
