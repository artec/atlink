//! 工作进程：按 layout 与允许环境启动，复用 ReverseDialRunner，并回报真实在线事件。

use super::ledger::LedgerLock;
use super::spec::WorkerSpec;
use super::status::{WorkerStatus, write_instance_status};
use crate::registry::{ConstructRequest, construct_backend};
use crate::runtime::{allowed_child_env, layout_for};
use atlink_client::{
    ReverseDialConfig, ReverseDialRunner, instance_dir, instance_may_accept_work,
    worker_assistant_materials,
};
use atlink_core::{
    DetailLevel, HostOs, OutboundScrubber, VirtualPathMapper, wire::ClientSoftwareInfo,
};
use std::env;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

pub struct WorkerLaunch {
    pub config_root: PathBuf,
    pub generation: u64,
    pub instance_key: String,
    pub spec: WorkerSpec,
}

impl WorkerLaunch {
    pub fn runner_state_dir(&self) -> Result<PathBuf, String> {
        if self.instance_key.is_empty() {
            Ok(self.config_root.clone())
        } else {
            instance_dir(&self.config_root, &self.instance_key).map_err(|e| e.to_string())
        }
    }
}

pub fn run_worker(launch: WorkerLaunch) -> Result<(), String> {
    apply_worker_runtime(&launch.config_root)?;
    refuse_if_cannot_accept(&launch)?;
    let runner_dir = launch.runner_state_dir()?;
    bind_runner_state_dir(&runner_dir);
    let _ledger_lock = LedgerLock::acquire(&runner_dir)?;
    crate::registry::cleanup_attachment_cache(&runner_dir);
    let online = Arc::new(AtomicBool::new(false));
    let drain = Arc::new(AtomicBool::new(false));
    let shutdown = Arc::new(AtomicBool::new(false));
    watch_parent_shutdown(Arc::clone(&shutdown));
    spawn_status_writer(
        &launch,
        runner_dir.clone(),
        Arc::clone(&online),
        Arc::clone(&drain),
        Arc::clone(&shutdown),
    );
    spawn_enablement_watch(&launch, Arc::clone(&shutdown));
    let result = run_reverse_dial(
        &launch,
        &runner_dir,
        Arc::clone(&online),
        Arc::clone(&drain),
        Arc::clone(&shutdown),
    );
    shutdown.store(true, Ordering::Release);
    online.store(false, Ordering::Release);
    drain.store(false, Ordering::Release);
    write_exit_status(
        &launch,
        result
            .as_ref()
            .err()
            .map(|reason| atlink_core::wire::diagnostic_code(reason).into()),
    );
    result
}

fn refuse_if_cannot_accept(launch: &WorkerLaunch) -> Result<(), String> {
    if launch.instance_key.is_empty() {
        return Ok(());
    }
    if instance_may_accept_work(&launch.config_root, &launch.instance_key) {
        let _ = worker_assistant_materials(&launch.config_root, &launch.instance_key)
            .map_err(|e| e.to_string())?;
        return Ok(());
    }
    write_exit_status(launch, Some("instance_not_enabled".into()));
    Err("实例未启用或已吊销，禁止接单".into())
}

fn apply_worker_runtime(config_root: &Path) -> Result<(), String> {
    let layout = layout_for(config_root);
    if layout.service_cwd.is_dir() {
        env::set_current_dir(&layout.service_cwd)
            .map_err(|e| format!("无法进入服务工作目录：{e}"))?;
    }
    for (key, value) in allowed_child_env() {
        unsafe { env::set_var(key, value) };
    }
    unsafe { env::set_var("ATLINK_STATE_DIR", config_root) };
    Ok(())
}

fn bind_runner_state_dir(runner_dir: &Path) {
    // 必须在任何后台线程启动前完成；之后只通过参数传递 runner_dir。
    unsafe { env::set_var("ATLINK_STATE_DIR", runner_dir) };
}

fn watch_parent_shutdown(shutdown: Arc<AtomicBool>) {
    thread::spawn(move || {
        let mut buf = [0_u8; 8];
        let _ = std::io::stdin().read(&mut buf);
        shutdown.store(true, Ordering::Release);
    });
}

fn spawn_status_writer(
    launch: &WorkerLaunch,
    runner_dir: PathBuf,
    online: Arc<AtomicBool>,
    drain: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
) {
    let config_root = launch.config_root.clone();
    let instance_key = launch.instance_key.clone();
    let generation = launch.generation;
    thread::spawn(move || {
        let pid = std::process::id();
        let mut last = None;
        while !stop.load(Ordering::Acquire) {
            let ready = online.load(Ordering::Acquire);
            let negotiated = ready && drain.load(Ordering::Acquire);
            let in_flight = current_in_flight(&runner_dir);
            let stamp = (ready, in_flight, negotiated);
            if last != Some(stamp) {
                let _ = write_instance_status(
                    &config_root,
                    &instance_key,
                    &WorkerStatus {
                        generation,
                        online: ready,
                        phase: if ready { "online" } else { "connecting" }.into(),
                        reason: None,
                        pid,
                        drain_negotiated: negotiated,
                        in_flight,
                    },
                );
                last = Some(stamp);
            }
            thread::sleep(Duration::from_millis(40));
        }
    });
}

fn current_in_flight(runner_dir: &Path) -> u64 {
    let Ok(identity) = atlink_client::BoundIdentity::load_from_dir(runner_dir) else {
        return 0;
    };
    let Ok(ledger) = atlink_client::LocalLedger::open_existing(runner_dir, &identity.ledger_id)
    else {
        return 0;
    };
    ledger
        .known_in_flight_deliveries()
        .map(|ids| ids.len() as u64)
        .unwrap_or(0)
}

fn spawn_enablement_watch(launch: &WorkerLaunch, shutdown: Arc<AtomicBool>) {
    if launch.instance_key.is_empty() {
        return;
    }
    let config_root = launch.config_root.clone();
    let instance_key = launch.instance_key.clone();
    thread::spawn(move || {
        while !shutdown.load(Ordering::Acquire) {
            if !instance_may_accept_work(&config_root, &instance_key) {
                shutdown.store(true, Ordering::Release);
                return;
            }
            thread::sleep(Duration::from_millis(200));
        }
    });
}

fn run_reverse_dial(
    launch: &WorkerLaunch,
    runner_dir: &Path,
    online: Arc<AtomicBool>,
    drain: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
) -> Result<(), String> {
    let _ = write_instance_status(
        &launch.config_root,
        &launch.instance_key,
        &WorkerStatus::starting(launch.generation, std::process::id()),
    );
    let backend = crate::host_features::wrap(
        build_backend(launch, runner_dir)?,
        launch.spec.grants(),
        runner_dir.to_path_buf(),
        scrubber_for(launch)?,
        launch.spec.approval_timeout_secs,
    );
    let reload = Arc::new(AtomicBool::new(false));
    let answers = super::approvals::watch(
        runner_dir.to_owned(),
        launch.spec.clone(),
        reload.clone(),
        shutdown.clone(),
    );
    let mut cfg = ReverseDialConfig::new(
        runner_dir.to_path_buf(),
        software_info(),
        scrubber_for(launch)?,
    );
    cfg.allow_loopback = launch.spec.allow_loopback;
    let mut runner = ReverseDialRunner::new(cfg, shutdown)
        .with_reload_flag(reload)
        .with_local_permission_rx(answers)
        .with_online_flag(online)
        .with_drain_flag(drain);
    runner
        .run(backend)
        .map_err(|e| atlink_core::wire::diagnostic_code(&e.to_string()).to_owned())
}

fn build_backend(
    launch: &WorkerLaunch,
    runner_dir: &Path,
) -> Result<Box<dyn atlink_client::AgentBackend>, String> {
    let projects: Vec<_> = launch
        .spec
        .grants()
        .into_iter()
        .map(|g| (g.project_id, g.host_dir))
        .collect();
    construct_backend(ConstructRequest {
        command: &launch.spec.command,
        args: &launch.spec.args,
        projects: &projects,
        state_dir: runner_dir.to_path_buf(),
        scrubber: scrubber_for(launch)?,
        history: true,
        allow_loopback: launch.spec.allow_loopback,
    })
}

fn scrubber_for(launch: &WorkerLaunch) -> Result<OutboundScrubber, String> {
    let home = env::var("HOME").or_else(|_| env::var("USERPROFILE")).ok();
    let host = if cfg!(windows) {
        HostOs::Windows
    } else {
        HostOs::Posix
    };
    let mut mapper = VirtualPathMapper::new(host, home.as_deref()).map_err(|e| e.to_string())?;
    for g in launch.spec.grants() {
        mapper
            .register_project_with_name(g.project_id, &g.host_dir, Some(g.alias))
            .map_err(|e| e.to_string())?;
    }
    Ok(OutboundScrubber::new(DetailLevel::Summary, mapper))
}

fn software_info() -> ClientSoftwareInfo {
    ClientSoftwareInfo {
        name: "atlink-cli".into(),
        version: env!("CARGO_PKG_VERSION").into(),
    }
}

fn write_exit_status(launch: &WorkerLaunch, reason: Option<String>) {
    let _ = write_instance_status(
        &launch.config_root,
        &launch.instance_key,
        &WorkerStatus {
            generation: launch.generation,
            online: false,
            phase: if reason.is_some() {
                "failed".into()
            } else {
                "exited".into()
            },
            reason,
            pid: std::process::id(),
            drain_negotiated: false,
            in_flight: 0,
        },
    );
}

pub fn parse_worker_args(args: &[String], default_root: PathBuf) -> Result<WorkerLaunch, String> {
    let mut parsed = ParsedWorkerArgs::new(default_root);
    let mut i = 0;
    let mut cmd_slice: Option<&[String]> = None;
    while i < args.len() {
        match args[i].as_str() {
            "--" => {
                cmd_slice = Some(&args[i + 1..]);
                break;
            }
            flag @ ("--state-dir" | "--config-root") => {
                parsed.config_root = PathBuf::from(next_val(args, &mut i, flag)?);
            }
            "--generation" => {
                parsed.generation = next_val(args, &mut i, "--generation")?
                    .parse()
                    .map_err(|_| "generation 必须是数字".to_string())?;
            }
            "--instance-key" => parsed.instance_key = next_val(args, &mut i, "--instance-key")?,
            "--project" => parse_project(&next_val(args, &mut i, "--project")?, &mut parsed.spec)?,
            "--allow-loopback" => parsed.spec.allow_loopback = true,
            other => return Err(format!("未知 worker 参数：{other}")),
        }
        i += 1;
    }
    fill_command(&mut parsed.spec, cmd_slice)?;
    parsed.spec.instance_key = parsed.instance_key.clone();
    if let Some(spec) = super::spec::resolved_spec(&parsed.config_root, &parsed.instance_key)
        .map_err(|e| e.to_string())?
    {
        parsed.spec = spec;
    }
    parsed.spec.validate().map_err(|e| e.to_string())?;
    Ok(WorkerLaunch {
        config_root: parsed.config_root,
        generation: parsed.generation,
        instance_key: parsed.instance_key,
        spec: parsed.spec,
    })
}

struct ParsedWorkerArgs {
    config_root: PathBuf,
    generation: u64,
    instance_key: String,
    spec: WorkerSpec,
}

impl ParsedWorkerArgs {
    fn new(default_root: PathBuf) -> Self {
        Self {
            config_root: default_root,
            generation: 1,
            instance_key: String::new(),
            spec: WorkerSpec {
                projects: vec![],
                approval_timeout_secs: 180,
                assistant_alias: String::new(),
                project_id: "default".into(),
                project_dir: String::new(),
                command: String::new(),
                args: Vec::new(),
                allow_loopback: false,
                instance_key: String::new(),
                adapter_id: String::new(),
            },
        }
    }
}

fn parse_project(raw: &str, spec: &mut WorkerSpec) -> Result<(), String> {
    let (id, dir) = raw
        .split_once('=')
        .ok_or_else(|| "--project 格式须为 <projectId>=<hostDir>".to_string())?;
    spec.project_id = id.to_string();
    spec.project_dir = dir.to_string();
    Ok(())
}

fn fill_command(spec: &mut WorkerSpec, cmd_slice: Option<&[String]>) -> Result<(), String> {
    let cmd = cmd_slice
        .filter(|items| !items.is_empty())
        .ok_or_else(|| "worker 需要 `-- <agent-cmd> [args...]`".to_string())?;
    spec.command = cmd[0].clone();
    spec.args = cmd[1..].to_vec();
    Ok(())
}

fn next_val(args: &[String], idx: &mut usize, flag: &str) -> Result<String, String> {
    *idx += 1;
    args.get(*idx)
        .cloned()
        .ok_or_else(|| format!("参数 {flag} 缺少取值"))
}
