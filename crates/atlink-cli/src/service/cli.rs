//! `atlink service run|start|stop|worker` 入口。不安装系统启动项。

use super::host::{ServiceHost, ServiceOptions, save_spec_from_cli};
use super::spec::WorkerSpec;
use super::worker::{parse_worker_args, run_worker};
use crate::control::contract::{ControlOp, ControlRequest};
use crate::control::ipc::IpcClient;
use crate::runtime::layout_for;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

pub fn run_cli(args: &[String], default_root: PathBuf) -> Result<(), String> {
    let (root, rest) = split_state_dir(args, default_root)?;
    let Some(op) = rest.first().map(String::as_str) else {
        return Err(service_usage());
    };
    match op {
        "run" => run_main(&root, &rest[1..]),
        "start" => start_detached(&root, &rest[1..], None),
        "stop" => stop_service(&root),
        "worker" => run_worker_cli(&rest[1..], root),
        "enable" => enable_cli(&root, &rest[1..]),
        "disable" => disable_cli(&root, &rest[1..]),
        other => Err(format!(
            "未知 service 子命令 `{other}`。{}",
            service_usage()
        )),
    }
}

pub fn run_main(root: &Path, args: &[String]) -> Result<(), String> {
    let prepared = prepare_run(root, args)?;
    prepared.host.serve_until_quit().map_err(|e| e.to_string())
}

pub struct PreparedRun {
    pub host: ServiceHost,
    pub skip_panel: bool,
}

pub fn prepare_run(root: &Path, args: &[String]) -> Result<PreparedRun, String> {
    ignore_hup();
    persist_cli_spec(root, args)?;
    let skip_panel = skip_panel(args) || ServiceHost::skip_panel_requested();
    let mut options = ServiceOptions::new(root.to_path_buf());
    options.skip_panel = skip_panel;
    let host = ServiceHost::start(options).map_err(|e| e.to_string())?;
    #[cfg(windows)]
    if !skip_panel {
        let _ = crate::platform::windows::spawn_tray_process(root);
    }
    Ok(PreparedRun { host, skip_panel })
}

pub fn run_worker_cli(args: &[String], default_root: PathBuf) -> Result<(), String> {
    let launch = parse_worker_args(args, default_root)?;
    run_worker(launch)
}

fn persist_cli_spec(root: &Path, args: &[String]) -> Result<(), String> {
    if let Some(spec) = spec_from_args(args)? {
        save_spec_from_cli(root, &spec).map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn spec_from_args(args: &[String]) -> Result<Option<WorkerSpec>, String> {
    let mut project = None;
    let mut allow_loopback = false;
    let mut instance_key = String::new();
    let mut adapter_id = String::new();
    let mut i = 0;
    let mut cmd: Option<&[String]> = None;
    while i < args.len() {
        match args[i].as_str() {
            "--" => {
                cmd = Some(&args[i + 1..]);
                break;
            }
            "--project" => {
                i += 1;
                project = args.get(i).cloned();
            }
            "--instance-key" => {
                i += 1;
                instance_key = args.get(i).cloned().unwrap_or_default();
            }
            "--adapter-id" => {
                i += 1;
                adapter_id = args.get(i).cloned().unwrap_or_default();
            }
            "--allow-loopback" | "--no-panel" | "--background" => {
                if args[i] == "--allow-loopback" {
                    allow_loopback = true;
                }
            }
            other if other.starts_with("--") => {
                return Err(format!("未知参数：{other}"));
            }
            _ => {}
        }
        i += 1;
    }
    let Some(raw) = project else {
        return Ok(None);
    };
    let (id, dir) = raw
        .split_once('=')
        .ok_or_else(|| "--project 格式须为 <projectId>=<hostDir>".to_string())?;
    let cmd = cmd
        .filter(|items| !items.is_empty())
        .ok_or_else(|| "常驻运行需要 `-- <agent-cmd> [args...]`".to_string())?;
    Ok(Some(WorkerSpec {
        projects: vec![],
        approval_timeout_secs: 180,
        assistant_alias: String::new(),
        project_id: id.into(),
        project_dir: dir.into(),
        command: resolve_program(&cmd[0]),
        args: cmd[1..].to_vec(),
        allow_loopback,
        instance_key,
        adapter_id,
    }))
}

fn enable_cli(root: &Path, args: &[String]) -> Result<(), String> {
    let parsed = parse_enable_args(args)?;
    if ipc_hello_ok(root) {
        return configure_via_ipc(root, &parsed, true);
    }
    let _lock = crate::control::InstanceLock::acquire(root).map_err(|err| err.to_string())?;
    super::assistants::enable_assistant(
        root,
        &parsed.adapter_id,
        &parsed.project_id,
        &parsed.project_dir,
        parsed.allow_loopback,
    )?;
    Ok(())
}

fn disable_cli(root: &Path, args: &[String]) -> Result<(), String> {
    let adapter_id = args
        .windows(2)
        .find(|pair| pair[0] == "--adapter-id")
        .map(|pair| pair[1].clone())
        .ok_or_else(|| "需要 --adapter-id".to_string())?;
    if ipc_hello_ok(root) {
        return configure_via_ipc(
            root,
            &EnableArgs {
                adapter_id,
                project_id: "default".into(),
                project_dir: String::new(),
                allow_loopback: false,
            },
            false,
        );
    }
    let _lock = crate::control::InstanceLock::acquire(root).map_err(|err| err.to_string())?;
    super::assistants::disable_assistant(root, &adapter_id).map(|_| ())
}

fn fresh_configure_operation(adapter_id: &str) -> String {
    let suffix = atlink_client::generate_random_hex_id(8).unwrap_or_else(|_| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|dur| dur.as_nanos().to_string())
            .unwrap_or_else(|_| "0".into())
    });
    format!("cli-configure-{adapter_id}-{suffix}")
}

struct EnableArgs {
    adapter_id: String,
    project_id: String,
    project_dir: String,
    allow_loopback: bool,
}

fn parse_enable_args(args: &[String]) -> Result<EnableArgs, String> {
    let mut adapter_id = String::new();
    let mut project_id = "default".to_string();
    let mut project_dir = String::new();
    let mut allow_loopback = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--adapter-id" => {
                i += 1;
                adapter_id = args.get(i).cloned().unwrap_or_default();
            }
            "--project" => {
                i += 1;
                let raw = args.get(i).cloned().unwrap_or_default();
                let (id, dir) = raw
                    .split_once('=')
                    .ok_or_else(|| "--project 格式须为 <projectId>=<hostDir>".to_string())?;
                project_id = id.into();
                project_dir = dir.into();
            }
            "--allow-loopback" => allow_loopback = true,
            other => return Err(format!("未知参数：{other}")),
        }
        i += 1;
    }
    if adapter_id.is_empty() || project_dir.is_empty() {
        return Err("enable 需要 --adapter-id 与 --project <id>=<dir>".into());
    }
    Ok(EnableArgs {
        adapter_id,
        project_id,
        project_dir,
        allow_loopback,
    })
}

fn configure_via_ipc(root: &Path, parsed: &EnableArgs, enabled: bool) -> Result<(), String> {
    let snap = ipc_call(root, ControlOp::Snapshot, None, None)?;
    let mut req = ControlRequest::new(ControlOp::Configure, ipc_root(root));
    req.operation_id = Some(fresh_configure_operation(&parsed.adapter_id));
    req.expected_revision = Some(snap.revision);
    req.payload = serde_json::json!({
        "adapterId": parsed.adapter_id,
        "enabled": enabled,
        "projectId": parsed.project_id,
        "projectDir": parsed.project_dir,
        "allowLoopback": parsed.allow_loopback,
    });
    let resp = IpcClient::call(root, &req).map_err(|err| err.to_string())?;
    if resp.ok {
        Ok(())
    } else {
        Err(resp.error.unwrap_or_else(|| "configure_failed".into()))
    }
}

fn skip_panel(args: &[String]) -> bool {
    args.iter().any(|item| item == "--no-panel")
}

fn resolve_program(command: &str) -> String {
    let path = Path::new(command);
    if path.is_absolute() {
        return command.to_string();
    }
    if let Some(found) = find_on_path(command) {
        return found;
    }
    command.to_string()
}

fn find_on_path(name: &str) -> Option<String> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate.to_string_lossy().into_owned());
        }
    }
    None
}

/// 在后台脱离终端拉起常驻服务并等待本机 IPC 就绪。
pub fn start_detached_service(root: &Path, args: &[String]) -> Result<(), String> {
    start_detached(root, args, None)
}

/// 用调用方指定的可执行文件启动常驻服务（用于本地调试构建覆盖旧安装）。
pub fn start_detached_service_with_program(
    root: &Path,
    args: &[String],
    program: &Path,
) -> Result<(), String> {
    start_detached(root, args, Some(program))
}

/// 需要独占写锁的命令（如 `atlink bind`）在服务运行时先经 IPC 安全停止常驻服务。
pub fn stop_service_for_exclusive_write(root: &Path) -> Result<bool, String> {
    let locate = crate::runtime::locate_service(root);
    if !locate.running {
        return Ok(false);
    }
    if !locate.ipc_up {
        return Err(crate::runtime::writer_conflict_message());
    }
    let snap = match ipc_call(root, ControlOp::Snapshot, None, None) {
        Ok(snap) => snap,
        Err(_) if !crate::runtime::locate_service(root).lock_held => return Ok(false),
        Err(err) => return Err(err),
    };
    if !snap.ok {
        return Err("无法读取运行中的常驻服务状态".into());
    }
    let stopped = ipc_call(
        root,
        ControlOp::Quit,
        Some(snap.revision),
        Some("cli-exclusive-stop"),
    )?;
    if !stopped.ok {
        return Err(format!(
            "停止常驻服务失败：{}",
            stopped.error.unwrap_or_else(|| "unknown".into())
        ));
    }
    // 无面板服务不持有 9527，不能等另一个配置根的管理页退出。旧服务仍按有面板处理。
    let wait_panel = snap
        .result
        .as_ref()
        .and_then(|v| v["panelEnabled"].as_bool())
        .unwrap_or(true);
    wait_for_service_stopped(root, wait_panel, Duration::from_secs(8))?;
    Ok(true)
}

/// 等待目标配置根的常驻服务彻底释放实例锁、IPC 套接字与（可选的）`127.0.0.1:9527` 管理页端口。
pub fn wait_for_service_stopped(
    root: &Path,
    wait_panel: bool,
    timeout: Duration,
) -> Result<(), String> {
    let deadline = Instant::now() + timeout;
    let panel_addr = std::net::SocketAddr::from(([127, 0, 0, 1], crate::control::PANEL_PORT));
    while Instant::now() < deadline {
        let panel_busy = wait_panel
            && std::net::TcpStream::connect_timeout(&panel_addr, Duration::from_millis(50)).is_ok();
        if !crate::runtime::locate_service(root).running && !panel_busy {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(40));
    }
    Err("常驻服务未能及时停止，请稍后重试。".into())
}

fn start_detached(
    root: &Path,
    args: &[String],
    program_override: Option<&Path>,
) -> Result<(), String> {
    atlink_client::ensure_secure_dir_0700(root).map_err(|e| format!("无法准备配置目录：{e}"))?;
    persist_cli_spec(root, args)?;
    if ipc_hello_ok(root) {
        return Ok(());
    }
    let layout = layout_for(root);
    let cwd = if layout.service_cwd.is_dir() {
        layout.service_cwd.clone()
    } else {
        root.to_path_buf()
    };
    let forwarded_args: Vec<&String> = args
        .iter()
        .filter(|arg| arg.as_str() != "--background")
        .collect();
    let program = program_override
        .map(Path::to_path_buf)
        .unwrap_or_else(|| layout.program_path.clone());
    let mut cmd = Command::new(program);
    cmd.arg("service")
        .arg("run")
        .arg("--state-dir")
        .arg(root)
        .args(&forwarded_args)
        .env("ATLINK_STATE_DIR", root)
        .current_dir(&cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    detach_from_terminal(&mut cmd);
    let mut child = cmd.spawn().map_err(|e| format!("无法启动常驻服务：{e}"))?;
    wait_for_ipc_with_child(root, &mut child)
}

fn stop_service(root: &Path) -> Result<(), String> {
    if !ipc_hello_ok(root) {
        return Ok(());
    }
    let snap = ipc_call(root, ControlOp::Snapshot, None, None)?;
    let rev = snap.revision;
    let resp = ipc_call(root, ControlOp::Quit, Some(rev), Some("cli-stop"))?;
    if resp.ok {
        Ok(())
    } else {
        Err(format!(
            "停止服务失败：{}",
            resp.error.unwrap_or_else(|| "unknown".into())
        ))
    }
}

fn wait_for_ipc_with_child(root: &Path, child: &mut std::process::Child) -> Result<(), String> {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(8) {
        if ipc_hello_ok(root) {
            return Ok(());
        }
        if let Ok(Some(status)) = child.try_wait() {
            // 若并发启动时另一进程刚接管并拉起服务，仍视为启动成功。
            thread::sleep(Duration::from_millis(80));
            if ipc_hello_ok(root) {
                return Ok(());
            }
            return Err(format!(
                "常驻服务启动后提前退出（{status}）。请确认 127.0.0.1:9527 未被其他进程占用后重试。"
            ));
        }
        thread::sleep(Duration::from_millis(40));
    }
    Err("常驻服务启动后仍无法连接本机 IPC。".into())
}

fn ipc_hello_ok(root: &Path) -> bool {
    ipc_call(root, ControlOp::Hello, None, None)
        .map(|resp| resp.ok)
        .unwrap_or(false)
}

fn ipc_call(
    root: &Path,
    op: ControlOp,
    revision: Option<u64>,
    operation_id: Option<&str>,
) -> Result<crate::control::ControlResponse, String> {
    let mut req = ControlRequest::new(op, ipc_root(root));
    req.expected_revision = revision;
    req.operation_id = operation_id.map(str::to_string);
    IpcClient::call(root, &req).map_err(|e| e.to_string())
}

fn ipc_root(root: &Path) -> String {
    root.canonicalize()
        .unwrap_or_else(|_| root.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

fn split_state_dir(
    args: &[String],
    default_root: PathBuf,
) -> Result<(PathBuf, Vec<String>), String> {
    let mut root = default_root;
    let mut rest = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--state-dir" {
            i += 1;
            let value = args
                .get(i)
                .ok_or_else(|| "参数 --state-dir 缺少取值".to_string())?;
            root = PathBuf::from(value);
        } else {
            rest.push(args[i].clone());
        }
        i += 1;
    }
    Ok((root, rest))
}

fn service_usage() -> String {
    "用法：atlink service status|locate|wake|run|start|stop [--state-dir <dir>]".into()
}

#[cfg(unix)]
fn ignore_hup() {
    unsafe extern "C" {
        fn signal(sig: i32, handler: usize) -> usize;
    }
    unsafe {
        signal(1, 1);
    }
}

#[cfg(not(unix))]
fn ignore_hup() {}

#[cfg(unix)]
fn detach_from_terminal(cmd: &mut Command) {
    use std::os::unix::process::CommandExt;
    unsafe {
        cmd.pre_exec(|| {
            unsafe extern "C" {
                fn setsid() -> i32;
            }
            if setsid() < 0 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
}

#[cfg(windows)]
fn detach_from_terminal(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    cmd.creation_flags(crate::platform::windows::hidden_spawn_flags());
}

#[cfg(not(any(unix, windows)))]
fn detach_from_terminal(_cmd: &mut Command) {}
