//! 逐实例工作进程槽位：代次、失败预算、退避与进程回收。

use super::MAX_START_FAILURES;
use super::ledger::ledger_lock_held;
use super::spec::WorkerSpec;
use super::status::{online_from_status, read_instance_status};
use crate::control::{ControlError, Result};
use crate::runtime::{allowed_child_env, layout_for};
use atlink_client::instance_may_accept_work;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

pub struct WorkerProc {
    pub child: Child,
    pub stdin: Option<ChildStdin>,
}

pub struct InstanceSlot {
    pub key: String,
    pub spec: WorkerSpec,
    pub generation: u64,
    pub start_failures: u32,
    pub last_exit: Option<String>,
    pub last_failure: Option<String>,
    pub worker: Option<WorkerProc>,
    pub next_spawn_at: Instant,
    pub paused: bool,
    pub blocked: Option<String>,
}

impl InstanceSlot {
    pub fn new(key: String, spec: WorkerSpec) -> Self {
        Self {
            key,
            spec,
            generation: 0,
            start_failures: 0,
            last_exit: None,
            last_failure: None,
            worker: None,
            next_spawn_at: Instant::now(),
            paused: false,
            blocked: None,
        }
    }

    pub fn alive(&self) -> bool {
        self.worker.is_some()
    }

    pub fn online(&self, config_root: &Path) -> bool {
        let status = read_instance_status(config_root, &self.key);
        online_from_status(status.as_ref(), self.generation, self.alive())
    }

    pub fn pid(&self) -> Option<u32> {
        self.worker.as_ref().map(|item| item.child.id())
    }
}

pub fn runner_dir(config_root: &Path, instance_key: &str) -> PathBuf {
    if instance_key.is_empty() {
        config_root.to_path_buf()
    } else {
        atlink_client::instance_dir(config_root, instance_key)
            .unwrap_or_else(|_| config_root.join("instances").join(instance_key))
    }
}

pub fn refresh_block_reason(slot: &mut InstanceSlot, config_root: &Path) {
    if slot.key.is_empty() {
        slot.blocked = None;
        return;
    }
    if instance_may_accept_work(config_root, &slot.key) {
        slot.blocked = None;
        return;
    }
    slot.blocked = Some("instance_not_enabled".into());
}

pub fn may_spawn(
    slot: &InstanceSlot,
    config_root: &Path,
    global_paused: bool,
    quitting: bool,
) -> bool {
    if quitting || global_paused || slot.paused || slot.alive() {
        return false;
    }
    if slot.start_failures >= MAX_START_FAILURES {
        return false;
    }
    if Instant::now() < slot.next_spawn_at {
        return false;
    }
    if !slot.key.is_empty() && !instance_may_accept_work(config_root, &slot.key) {
        return false;
    }
    let dir = runner_dir(config_root, &slot.key);
    !ledger_lock_held(&dir)
}

pub fn spawn_slot(
    slot: &mut InstanceSlot,
    config_root: &Path,
    worker_program: Option<&Path>,
    service_program: Option<&Path>,
) -> Result<()> {
    slot.generation = slot.generation.saturating_add(1);
    let mut child = spawn_worker_process(config_root, slot, worker_program, service_program)?;
    let stdin = child.stdin.take();
    slot.worker = Some(WorkerProc { child, stdin });
    slot.last_failure = None;
    Ok(())
}

pub fn reap_slot(slot: &mut InstanceSlot, config_root: &Path, count_failure: bool) {
    let Some(proc) = slot.worker.as_mut() else {
        return;
    };
    match proc.child.try_wait() {
        Ok(Some(status)) => finish_exit(slot, config_root, format!("{status}"), count_failure),
        Ok(None) => {}
        Err(err) => {
            slot.last_failure = Some(err.to_string());
            slot.worker = None;
        }
    }
}

fn finish_exit(slot: &mut InstanceSlot, config_root: &Path, status: String, count_failure: bool) {
    slot.last_exit = Some(status);
    if count_failure {
        slot.last_failure = read_instance_status(config_root, &slot.key)
            .and_then(|item| item.reason)
            .or_else(|| Some("worker_exited".into()));
        if slot.last_failure.as_deref() != Some("instance_not_enabled") {
            slot.start_failures = slot.start_failures.saturating_add(1);
            slot.next_spawn_at = Instant::now() + backoff(slot.start_failures);
        }
    }
    slot.worker = None;
}

pub fn stop_slot(slot: &mut InstanceSlot, reason: &str) {
    let Some(mut proc) = slot.worker.take() else {
        return;
    };
    if let Some(mut stdin) = proc.stdin.take() {
        let _ = stdin.write_all(b"stop\n");
    }
    wait_or_kill(&mut proc);
    slot.last_exit = Some(reason.into());
}

fn wait_or_kill(proc: &mut WorkerProc) {
    let deadline = Instant::now() + Duration::from_millis(800);
    while Instant::now() < deadline {
        if proc.child.try_wait().ok().flatten().is_some() {
            return;
        }
        thread::sleep(Duration::from_millis(20));
    }
    let _ = proc.child.kill();
    let _ = proc.child.wait();
}

fn backoff(failures: u32) -> Duration {
    let shift = failures.min(5);
    Duration::from_millis(50_u64.saturating_mul(1 << shift))
}

fn spawn_worker_process(
    config_root: &Path,
    slot: &InstanceSlot,
    worker_program: Option<&Path>,
    service_program: Option<&Path>,
) -> Result<Child> {
    let layout = layout_for(config_root);
    let program = worker_program
        .or(service_program)
        .map(Path::to_path_buf)
        .unwrap_or_else(|| layout.program_path.clone());
    let mut cmd = Command::new(&program);
    cmd.current_dir(&layout.service_cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .env_clear();
    for (key, value) in worker_env(config_root) {
        cmd.env(key, value);
    }
    if worker_program.is_none() {
        cmd.args(worker_args(config_root, slot));
    } else {
        cmd.args(&slot.spec.args);
    }
    hide_worker_console(&mut cmd);
    let child = cmd
        .spawn()
        .map_err(|e| ControlError::new("worker_spawn", e.to_string()))?;
    attach_worker_job(&child)?;
    Ok(child)
}

fn hide_worker_console(cmd: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(crate::platform::windows::hidden_spawn_flags());
    }
    #[cfg(not(windows))]
    {
        let _ = cmd;
    }
}

fn attach_worker_job(child: &Child) -> Result<()> {
    #[cfg(windows)]
    {
        crate::platform::windows::assign_spawned_worker(child)
    }
    #[cfg(not(windows))]
    {
        let _ = child;
        Ok(())
    }
}

fn worker_args(config_root: &Path, slot: &InstanceSlot) -> Vec<String> {
    let mut args = vec![
        "service".into(),
        "worker".into(),
        "--state-dir".into(),
        config_root.to_string_lossy().into_owned(),
        "--generation".into(),
        slot.generation.to_string(),
        "--project".into(),
        format!("{}={}", slot.spec.project_id, slot.spec.project_dir),
    ];
    if !slot.key.is_empty() {
        args.push("--instance-key".into());
        args.push(slot.key.clone());
    }
    if slot.spec.allow_loopback {
        args.push("--allow-loopback".into());
    }
    args.push("--".into());
    args.push(slot.spec.command.clone());
    args.extend(slot.spec.args.clone());
    args
}

fn worker_env(root: &Path) -> Vec<(String, String)> {
    let mut env = allowed_child_env();
    env.insert(
        "ATLINK_STATE_DIR".into(),
        root.to_string_lossy().into_owned(),
    );
    env.into_iter().collect()
}

pub fn actual_state(
    paused: bool,
    online: bool,
    alive: bool,
    failure: Option<&str>,
    desired_running: bool,
) -> &'static str {
    if paused {
        "paused"
    } else if online {
        "online"
    } else if failure.is_some() && !alive {
        "failed"
    } else if alive {
        "connecting"
    } else if desired_running {
        "starting"
    } else {
        "stopped"
    }
}
