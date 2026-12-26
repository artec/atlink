//! ATLink 通用外部 Agent 反向拨号桥接 CLI（对应 `@artec/atlink`）。

use atlink_cli::{ConstructRequest, construct_backend};
use atlink_client::{
    BindOptions, BoundIdentity, LocalLedger, ReverseDialConfig, ReverseDialRunner,
    TerminalBindInteraction, bind_independent_owner_key,
};
use atlink_core::{
    ConflictPolicy, DetailLevel, Ed25519PublicKey, Ed25519Signature, HostOs, OutboundScrubber,
    PermissionPolicy, VirtualPathMapper, wire::ClientSoftwareInfo,
};
use std::env;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

mod panel;

/// 官方默认接入域（仅作 CLI 默认值，可通过 `--hub-url` 或 `ATLINK_HUB_URL` 指向任意自托管 Hub）。
const DEFAULT_HUB_URL: &str = "https://link.at.cn";

fn main() -> ExitCode {
    atlink_cli::platform::windows::detach_console_if_background();
    if let Some(code) = atlink_cli::update::dispatch_current_if_launcher() {
        return code;
    }
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() || args[0] == "open" || args[0] == "--once" || args[0] == "--temporary" {
        let open_args = if args.first().map(String::as_str) == Some("open") {
            &args[1..]
        } else {
            args.as_slice()
        };
        return match cmd_open(open_args) {
            Ok(()) => ExitCode::SUCCESS,
            Err(msg) => {
                eprintln!("{msg}");
                ExitCode::FAILURE
            }
        };
    }
    if matches!(args[0].as_str(), "-h" | "--help" | "help") {
        print_help();
        return ExitCode::SUCCESS;
    }
    if matches!(args[0].as_str(), "-V" | "--version") {
        println!("atlink {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }

    let res = match args[0].as_str() {
        "bind" => cmd_bind(&args[1..]),
        "connect" => cmd_connect(&args[1..]),
        "trust-key" => cmd_trust_key(&args[1..]),
        "run" => cmd_run(&args[1..]),
        "service" => cmd_service(&args[1..]),
        "update" => cmd_update(&args[1..]),
        "migrate" => cmd_migrate(&args[1..]),
        "codex-tasks" => guarded_tasks(atlink_cli::codex::tasks_cli, &args[1..]),
        "claude-tasks" => guarded_tasks(atlink_cli::claude::tasks_cli, &args[1..]),
        "grok-tasks" => guarded_tasks(atlink_cli::grok::tasks_cli, &args[1..]),
        "agy-tasks" => guarded_tasks(atlink_cli::antigravity::tasks_cli, &args[1..]),
        "gemini-tasks" => guarded_tasks(atlink_cli::gemini::tasks_cli, &args[1..]),
        "opencode-tasks" => guarded_tasks(atlink_cli::opencode::tasks_cli, &args[1..]),
        "pi-tasks" => guarded_tasks(atlink_cli::pi::tasks_cli, &args[1..]),
        "deepseek-tasks" => guarded_tasks(atlink_cli::deepseek::tasks_cli, &args[1..]),
        "qoder-tasks" => guarded_tasks(atlink_cli::qoder::tasks_cli, &args[1..]),
        "minimax-tasks" => guarded_tasks(atlink_cli::minimax::tasks_cli, &args[1..]),
        "kimi-tasks" => guarded_tasks(atlink_cli::kimi::tasks_cli, &args[1..]),
        "status" => cmd_status(&args[1..]),
        other => Err(format!(
            "未知子命令 `{other}`，请运行 `atlink --help` 查看用法"
        )),
    };

    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("[atlink] 错误：{msg}");
            ExitCode::FAILURE
        }
    }
}

fn print_help() {
    println!(
        "atlink {} - ATLink v0 开放反向拨号 ACP 通用桥接器\n\
         \n\
         用法:\n\
           atlink connect\n\
           atlink bind [--hub-url <url>] [--state-dir <dir>] [--machine-label <label>]\n\
           atlink trust-key --aal2 --pub-key <hex> --sig <b64> [--state-dir <dir>]\n\
           atlink run [--state-dir <dir>] [--project <id>=<dir>]... [--detail summary|detailed] \\\n\
                      [--strict-zero-hub-tcb] [--conflict reject|takeover] -- <agent-cmd> [args...]\n\
           atlink codex-tasks list | enable <id> | pause <id> [--state-dir <dir>] [--instance-key <key>]\n\
           atlink claude-tasks list | enable <id> | pause <id> [--state-dir <dir>] [--instance-key <key>]\n\
           atlink grok-tasks list | enable <id> | pause <id> [--state-dir <dir>] [--instance-key <key>]\n\
           atlink agy-tasks list | enable <id> | pause <id> [--state-dir <dir>] [--instance-key <key>]\n\
           atlink gemini-tasks list | enable <id> | pause <id> [--state-dir <dir>] [--instance-key <key>]\n\
           atlink opencode-tasks list | enable <id> | pause <id> [--state-dir <dir>] [--instance-key <key>]\n\
           atlink pi-tasks list | enable <id> | pause <id> [--state-dir <dir>] [--instance-key <key>]\n\
           atlink deepseek-tasks list | enable <id> | pause <id> [--state-dir <dir>] [--instance-key <key>]\n\
           atlink qoder-tasks list | enable <id> | pause <id> [--state-dir <dir>] [--instance-key <key>]\n\
           atlink minimax-tasks list | enable <id> | pause <id> [--state-dir <dir>] [--instance-key <key>]\n\
           atlink kimi-tasks list | enable <id> | pause <id> [--state-dir <dir>] [--instance-key <key>]\n\
           atlink status [--state-dir <dir>]\n\
           atlink open [--once]\n\
           atlink service status|locate|wake|run|start|stop|restart|install|uninstall|update [--state-dir <dir>]\n\
           atlink update [--check] [--yes] [--recover] [--state-dir <dir>]\n\
           atlink migrate [preview|apply|resume] [--state-dir <dir>] [--confirm-adapter <id>]\n\
           atlink --version | --help",
        env!("CARGO_PKG_VERSION")
    );
}

fn default_state_dir() -> PathBuf {
    atlink_cli::runtime::user_config_root()
}

fn guard_writer(state_dir: &std::path::Path) -> Result<(), String> {
    atlink_cli::runtime::reject_if_writer_conflict(state_dir)
}

fn guarded_tasks(
    run: fn(PathBuf, &[String]) -> Result<(), String>,
    args: &[String],
) -> Result<(), String> {
    guard_writer(&default_state_dir())?;
    run(default_state_dir(), args)
}

fn current_host_os() -> HostOs {
    if cfg!(windows) {
        HostOs::Windows
    } else {
        HostOs::Posix
    }
}

fn software_info() -> ClientSoftwareInfo {
    ClientSoftwareInfo {
        name: "atlink-cli".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
    }
}

/// 网页连接时把所选助手写进电脑名称，列表里能直接认出是哪一个。
fn panel_machine_label(agent_label: &str) -> String {
    let host = env::var("HOSTNAME").unwrap_or_default();
    let host = host.trim();
    if host.is_empty() || host == "这台电脑" || host == "local-machine" {
        agent_label.to_string()
    } else {
        format!("{agent_label} · {host}")
    }
}

fn cmd_bind(args: &[String]) -> Result<(), String> {
    let mut hub_url = env::var("ATLINK_HUB_URL").unwrap_or_else(|_| DEFAULT_HUB_URL.to_string());
    let mut state_dir = default_state_dir();
    let mut machine_label = env::var("HOSTNAME").unwrap_or_else(|_| "local-machine".to_string());
    let mut allow_loopback = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--hub-url" => {
                hub_url = next_flag_val(args, &mut i, "--hub-url")?;
            }
            "--state-dir" => {
                state_dir = PathBuf::from(next_flag_val(args, &mut i, "--state-dir")?);
            }
            "--machine-label" => {
                machine_label = next_flag_val(args, &mut i, "--machine-label")?;
            }
            "--allow-loopback" => allow_loopback = true,
            other => {
                return Err(format!(
                    "未知参数：{other}（网页设备流强制锁定 aal1_hub_hosted；如需配对 AAL-2 请使用 `atlink trust-key --aal2`）"
                ));
            }
        }
        i += 1;
    }

    let was_running = atlink_cli::service::stop_service_for_exclusive_write(&state_dir)?;
    let result = bind_with_writer_guard(&state_dir, &hub_url, &machine_label, allow_loopback);
    let restarted = if was_running {
        atlink_cli::service::start_detached_service(&state_dir, &[])
    } else {
        Ok(())
    };
    match (result, restarted) {
        (Ok(()), Ok(())) => {
            if was_running {
                println!(
                    "这台电脑已连接，常驻服务已恢复。请重新运行 npx @artec/atlink 打开管理页。"
                );
            } else {
                println!("这台电脑已连接。");
            }
            Ok(())
        }
        (Err(err), Ok(())) => Err(err),
        (Ok(()), Err(restart_err)) => {
            Err(format!("这台电脑已连接，但常驻服务恢复失败：{restart_err}"))
        }
        (Err(err), Err(restart_err)) => Err(format!("{err}；常驻服务恢复失败：{restart_err}")),
    }
}

fn bind_with_writer_guard(
    state_dir: &Path,
    hub_url: &str,
    machine_label: &str,
    allow_loopback: bool,
) -> Result<(), String> {
    guard_writer(state_dir)?;
    let opts = BindOptions {
        hub_url: hub_url.to_string(),
        state_dir: state_dir.to_path_buf(),
        machine_label: machine_label.to_string(),
        software: software_info(),
        allow_loopback: atlink_cli::bind::bind_allow_loopback(hub_url, allow_loopback),
        max_poll_attempts: 120,
        poll_interval_override_ms: None,
    };
    let mut ui = TerminalBindInteraction;
    atlink_cli::bind::bind_and_register(&opts, &mut ui, None)?;
    Ok(())
}

fn cmd_service(args: &[String]) -> Result<(), String> {
    let (root, rest) = split_service_root(args)?;
    if rest.first().map(String::as_str) == Some("run") {
        return cmd_service_run(&root, &rest[1..]);
    }
    if rest.first().map(String::as_str) == Some("update") {
        return atlink_cli::update::run_cli(&rest[1..], root);
    }
    atlink_cli::runtime::run_service_cli(args, default_state_dir())
}

fn cmd_update(args: &[String]) -> Result<(), String> {
    atlink_cli::update::run_cli(args, default_state_dir())
}

fn cmd_migrate(args: &[String]) -> Result<(), String> {
    atlink_cli::migrate::run_cli(args, default_state_dir())
}

fn split_service_root(args: &[String]) -> Result<(PathBuf, Vec<String>), String> {
    let mut root = default_state_dir();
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

fn cmd_service_run(root: &std::path::Path, args: &[String]) -> Result<(), String> {
    let prepared = atlink_cli::service::prepare_run(root, args)?;
    if !prepared.skip_panel {
        start_resident_panel(prepared.host.auth(), root)?;
        #[cfg(target_os = "macos")]
        {
            return serve_with_macos_tray(prepared.host, root);
        }
    }
    prepared.host.serve_until_quit().map_err(|e| e.to_string())
}

#[cfg(target_os = "macos")]
fn serve_with_macos_tray(
    host: atlink_cli::service::ServiceHost,
    root: &std::path::Path,
) -> Result<(), String> {
    let stop_flag = Arc::new(AtomicBool::new(false));
    let thread_stop = Arc::clone(&stop_flag);
    let host_handle = std::thread::spawn(move || {
        let result = host.serve_until_quit().map_err(|e| e.to_string());
        thread_stop.store(true, std::sync::atomic::Ordering::Release);
        result
    });
    if let Err(err) = atlink_cli::platform::run_macos_tray(root, stop_flag) {
        eprintln!("[atlink] 菜单栏图标未启动（继续无托盘运行）：{err}");
    }
    host_handle
        .join()
        .map_err(|_| "服务主线程异常退出".to_string())?
}

fn start_resident_panel(
    auth: atlink_cli::control::ManagementAuth,
    root: &std::path::Path,
) -> Result<(), String> {
    let listener = panel::bind_resident_listener()?;
    let panel = Arc::new(panel::Panel::new());
    let gate = Arc::new(panel::ResidentGate::with_auth_and_root(
        auth,
        root.to_path_buf(),
    ));
    std::thread::spawn(move || {
        let _ = panel::serve_resident_panel_on(listener, panel, gate);
    });
    Ok(())
}

fn cmd_open(args: &[String]) -> Result<(), String> {
    let once = atlink_cli::runtime::wants_once(args)?;
    let state_dir = default_state_dir();
    if once {
        guard_writer(&state_dir)?;
        let panel = Arc::new(panel::Panel::new());
        return panel::serve_panel(panel);
    }
    ensure_and_wake_resident(&state_dir)
}

fn ensure_and_wake_resident(state_dir: &std::path::Path) -> Result<(), String> {
    let current = atlink_cli::runtime::current_program_path();
    let installed = atlink_cli::update::installed_current_binary(state_dir);
    let mut locate = atlink_cli::runtime::locate_service(state_dir);
    let use_current_build = match installed.as_ref() {
        Some(installed) => installed != &current,
        None => locate.program_missing,
    };
    if locate.program_missing && !use_current_build {
        return Err(atlink_cli::runtime::try_wake_installed(state_dir)
            .err()
            .unwrap_or_else(|| "已安装程序缺失，请重新定位稳定入口后再打开。".into()));
    }
    if locate.ipc_up {
        let running_current = atlink_cli::runtime::live_service_program(state_dir)
            .is_some_and(|program| program == current);
        if !use_current_build || running_current {
            match atlink_cli::runtime::try_wake_installed(state_dir) {
                Ok(Some(wake)) => {
                    atlink_cli::runtime::present_management_wake(&wake);
                    return Ok(());
                }
                Ok(None) => {}
                // 残留的失效套接字且服务锁未占用时，允许继续拉起常驻服务并覆盖陈旧套接字。
                Err(_) if !locate.lock_held => {}
                Err(err) => return Err(err),
            }
        } else {
            atlink_cli::service::stop_service_for_exclusive_write(state_dir)?;
            locate = atlink_cli::runtime::locate_service(state_dir);
        }
    }
    if locate.lock_held {
        return Err(atlink_cli::runtime::writer_conflict_message());
    }
    if use_current_build {
        atlink_cli::service::start_detached_service_with_program(state_dir, &[], &current)?;
    } else {
        atlink_cli::update::ensure_stable_program_installed(state_dir)
            .map_err(|e| e.to_string())?;
        atlink_cli::service::start_detached_service(state_dir, &[])?;
    }
    let wake = atlink_cli::runtime::try_wake_installed(state_dir)?
        .ok_or_else(|| "常驻服务已启动但未能获取管理页地址。".to_string())?;
    println!("ATLink 常驻服务已启动（关闭终端后仍会在后台与菜单栏保持运行）。");
    atlink_cli::runtime::present_management_wake(&wake);
    Ok(())
}

fn panel_connect(panel: Arc<panel::Panel>) -> Result<(), String> {
    let project = panel
        .state
        .lock()
        .map_err(|_| "连接页状态不可用".to_string())?
        .project_dir
        .clone();
    if project.is_empty() {
        return Err("请先选择文件夹。".into());
    }
    let (agent_id, agent_label) = {
        let state = panel
            .state
            .lock()
            .map_err(|_| "连接页状态不可用".to_string())?;
        (state.agent_id.clone(), state.agent_label.clone())
    };
    let agent = atlink_cli::connect::found_agent_for_panel(
        &atlink_cli::detect_agents_on_path(),
        &agent_id,
        &agent_label,
    )
    .cloned()
    .ok_or_else(|| "请先选择要连接的助手。".to_string())?;
    let state_dir = default_state_dir();
    panel.state.lock().expect("panel state").task_agent =
        panel_task_agent(atlink_cli::registry::dedicated_for_command(&agent.command));
    prepare_selected_assistant(Arc::clone(&panel), &state_dir, agent.id)?;
    let run_args = panel_run_args(&project, &agent, &state_dir)?;
    match run_panel_bridge(Arc::clone(&panel), &run_args) {
        Ok(()) => Ok(()),
        Err(err) if err.contains("token_revoked") => {
            panel.set_phase("binding", "这台电脑之前的连接已经失效，请重新确认。");
            bind_for_panel(Arc::clone(&panel), &state_dir)?;
            let run_args = panel_run_args(&project, &agent, &state_dir)?;
            run_panel_bridge(panel, &run_args)
        }
        Err(_) => Err("连接没有成功，请再点一次「连接」。".into()),
    }
}

fn prepare_selected_assistant(
    panel: Arc<panel::Panel>,
    state_dir: &std::path::Path,
    adapter_id: &str,
) -> Result<(), String> {
    match atlink_cli::registry::launch_plan(state_dir, adapter_id)? {
        atlink_cli::registry::LaunchPlan::Ready(_) => Ok(()),
        atlink_cli::registry::LaunchPlan::ClaimFirst(key) => {
            atlink_cli::service::remember_instance_adapter(state_dir, &key, adapter_id)
        }
        atlink_cli::registry::LaunchPlan::NeedsBind => {
            panel.set_phase("binding", "正在准备连接，请稍候。");
            bind_for_panel(panel, state_dir)
        }
    }
}

fn panel_run_args(
    project: &str,
    agent: &atlink_cli::FoundAgent,
    state_dir: &std::path::Path,
) -> Result<Vec<String>, String> {
    let instance_key = match atlink_cli::registry::launch_plan(state_dir, agent.id)? {
        atlink_cli::registry::LaunchPlan::Ready(key) => key,
        atlink_cli::registry::LaunchPlan::ClaimFirst(key) => {
            atlink_cli::service::remember_instance_adapter(state_dir, &key, agent.id)?;
            Some(key)
        }
        atlink_cli::registry::LaunchPlan::NeedsBind => {
            return Err("重新接入后仍找不到这个助手。".into());
        }
    };
    let mut run_args = vec![
        "--project".into(),
        format!("default={project}"),
        "--".into(),
        agent.command.clone(),
    ];
    run_args.extend(agent.args.iter().cloned());
    atlink_cli::registry::prepend_instance_key(&mut run_args, instance_key.as_deref());
    Ok(run_args)
}

fn run_panel_bridge(panel: Arc<panel::Panel>, run_args: &[String]) -> Result<(), String> {
    panel.set_phase(
        atlink_cli::service::panel_online_phase(false),
        "正在连接，请稍候。",
    );
    let online = Arc::new(AtomicBool::new(false));
    let done = Arc::new(AtomicBool::new(false));
    spawn_online_watch(Arc::clone(&panel), Arc::clone(&online), Arc::clone(&done));
    let result = cmd_run_with_online(run_args, Some(Arc::clone(&online)));
    done.store(true, std::sync::atomic::Ordering::Release);
    result
}

fn spawn_online_watch(panel: Arc<panel::Panel>, online: Arc<AtomicBool>, done: Arc<AtomicBool>) {
    std::thread::spawn(move || {
        while !done.load(std::sync::atomic::Ordering::Acquire) {
            if online.load(std::sync::atomic::Ordering::Acquire) {
                panel.set_phase(
                    atlink_cli::service::panel_online_phase(true),
                    "已经连上。请回到助手列表，在左侧点这台电脑。",
                );
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(40));
        }
    });
}

fn bind_for_panel(panel: Arc<panel::Panel>, state_dir: &std::path::Path) -> Result<(), String> {
    let agent_label = panel
        .state
        .lock()
        .map_err(|_| "连接页状态不可用".to_string())?
        .agent_label
        .clone();
    let opts = BindOptions {
        hub_url: env::var("ATLINK_HUB_URL").unwrap_or_else(|_| DEFAULT_HUB_URL.to_string()),
        state_dir: state_dir.to_path_buf(),
        machine_label: panel_machine_label(&agent_label),
        software: software_info(),
        allow_loopback: atlink_cli::bind::bind_allow_loopback(
            &env::var("ATLINK_HUB_URL").unwrap_or_else(|_| DEFAULT_HUB_URL.to_string()),
            false,
        ),
        max_poll_attempts: 120,
        poll_interval_override_ms: None,
    };
    let agent_id = panel
        .state
        .lock()
        .map_err(|_| "连接页状态不可用".to_string())?
        .agent_id
        .clone();
    let mut ui = panel::PanelBindInteraction::new(panel);
    let adapter =
        atlink_cli::connect::adapter_id_for_panel(&atlink_cli::detect_agents_on_path(), &agent_id);
    atlink_cli::bind::bind_and_register(&opts, &mut ui, adapter.as_deref())?;
    Ok(())
}

fn cmd_connect(args: &[String]) -> Result<(), String> {
    if !args.is_empty() {
        return Err("connect 不需要额外参数。请在项目文件夹里直接运行 atlink connect".into());
    }
    guard_writer(&default_state_dir())?;
    let agents = atlink_cli::detect_agents_on_path();
    let agent = choose_agent(&agents)?;
    let state_dir = default_state_dir();
    match atlink_cli::registry::launch_plan(&state_dir, agent.id)? {
        atlink_cli::registry::LaunchPlan::NeedsBind => {
            println!("第一次使用，先把这台电脑连到你的账号。");
            bind_selected(&state_dir, Some(agent.id))?;
        }
        atlink_cli::registry::LaunchPlan::ClaimFirst(key) => {
            atlink_cli::service::remember_instance_adapter(&state_dir, &key, agent.id)?;
            println!("这台电脑已经连接过，接着启动助手。");
        }
        atlink_cli::registry::LaunchPlan::Ready(_) => {
            println!("这台电脑已经连接过，接着启动助手。");
        }
    }
    let instance_key = match atlink_cli::registry::launch_plan(&state_dir, agent.id)? {
        atlink_cli::registry::LaunchPlan::Ready(key) => key,
        atlink_cli::registry::LaunchPlan::ClaimFirst(key) => {
            atlink_cli::service::remember_instance_adapter(&state_dir, &key, agent.id)?;
            Some(key)
        }
        atlink_cli::registry::LaunchPlan::NeedsBind => {
            return Err("接入完成后仍找不到这个助手。".into());
        }
    };
    let project = env::current_dir().map_err(|e| format!("无法读取当前文件夹：{e}"))?;
    println!("正在启动 {}。请不要关闭这个窗口。", agent.label);
    println!("然后打开 https://my.at.cn ，左侧会出现这台电脑。");
    let mut run_args = vec![
        "--project".into(),
        format!("default={}", project.display()),
        "--".into(),
        agent.command,
    ];
    run_args.extend(agent.args);
    atlink_cli::registry::prepend_instance_key(&mut run_args, instance_key.as_deref());
    cmd_run(&run_args)
}

fn bind_selected(state_dir: &std::path::Path, adapter_id: Option<&str>) -> Result<(), String> {
    let hub_url = env::var("ATLINK_HUB_URL").unwrap_or_else(|_| DEFAULT_HUB_URL.to_string());
    let opts = BindOptions {
        hub_url: hub_url.clone(),
        state_dir: state_dir.to_path_buf(),
        machine_label: env::var("HOSTNAME").unwrap_or_else(|_| "local-machine".to_string()),
        software: software_info(),
        allow_loopback: atlink_cli::bind::bind_allow_loopback(&hub_url, false),
        max_poll_attempts: 120,
        poll_interval_override_ms: None,
    };
    let mut ui = TerminalBindInteraction;
    atlink_cli::bind::bind_and_register(&opts, &mut ui, adapter_id)?;
    println!("这台电脑已连接。");
    Ok(())
}

fn choose_agent(agents: &[atlink_cli::FoundAgent]) -> Result<atlink_cli::FoundAgent, String> {
    match agents {
        [] => Err("这台电脑上没有找到可连接的助手。请先安装 agy 或 Codex。".into()),
        [only] => {
            println!("将连接 {}。", only.label);
            Ok(only.clone())
        }
        many => {
            println!("这台电脑上有这些助手：");
            for (index, agent) in many.iter().enumerate() {
                println!("{}. {}", index + 1, agent.label);
            }
            eprint!("输入编号：");
            let mut line = String::new();
            std::io::stdin()
                .read_line(&mut line)
                .map_err(|e| format!("无法读取输入：{e}"))?;
            let choice: usize = line
                .trim()
                .parse()
                .map_err(|_| "请输入列表里的编号".to_string())?;
            many.get(choice.saturating_sub(1))
                .cloned()
                .ok_or_else(|| "请输入列表里的编号".to_string())
        }
    }
}

/// 经非网页独立渠道锚定 `aal2_independent` 主人审批公钥（AL-I1）。
fn cmd_trust_key(args: &[String]) -> Result<(), String> {
    let mut state_dir = default_state_dir();
    let mut instance_key = None;
    let mut aal2_confirmed = false;
    let mut pub_key_hex: Option<String> = None;
    let mut sig_b64: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--aal2" => aal2_confirmed = true,
            "--pub-key" => pub_key_hex = Some(next_flag_val(args, &mut i, "--pub-key")?),
            "--sig" => sig_b64 = Some(next_flag_val(args, &mut i, "--sig")?),
            "--state-dir" => state_dir = PathBuf::from(next_flag_val(args, &mut i, "--state-dir")?),
            "--instance-key" => {
                instance_key = Some(next_flag_val(args, &mut i, "--instance-key")?);
            }
            other => return Err(format!("未知参数：{other}")),
        }
        i += 1;
    }

    if !aal2_confirmed {
        return Err("必须显式指定 `--aal2` 以在终端确认独立验证器配对".into());
    }
    let pub_key = Ed25519PublicKey::from_hex(
        pub_key_hex
            .as_deref()
            .ok_or_else(|| "缺少 `--pub-key <hex>`".to_string())?,
    )
    .map_err(|e| e.to_string())?;
    let sig = Ed25519Signature::from_base64(
        sig_b64
            .as_deref()
            .ok_or_else(|| "缺少 `--sig <b64>`".to_string())?,
    )
    .map_err(|e| e.to_string())?;

    let cred = atlink_client::credential_dir(&state_dir, instance_key.as_deref())
        .map_err(|e| e.to_string())?;
    let mut identity = BoundIdentity::load_from_dir(&cred).map_err(|e| e.to_string())?;
    let mut ui = TerminalBindInteraction;
    let key_id = bind_independent_owner_key(&mut identity, &cred, pub_key, &sig, &mut ui)
        .map_err(|e| e.to_string())?;
    println!("已锚定 aal2_independent 独立审批钥匙：keyId={key_id}");
    Ok(())
}

fn cmd_run(args: &[String]) -> Result<(), String> {
    cmd_run_with_online(args, None)
}

fn cmd_run_with_online(args: &[String], online: Option<Arc<AtomicBool>>) -> Result<(), String> {
    let parsed = parse_run_args(args)?;
    guard_writer(&parsed.state_dir)?;
    let home = env::var("HOME").or_else(|_| env::var("USERPROFILE")).ok();
    let mut mapper =
        VirtualPathMapper::new(current_host_os(), home.as_deref()).map_err(|e| e.to_string())?;
    for (proj_id, host_dir) in &parsed.projects {
        mapper
            .register_project(proj_id, host_dir)
            .map_err(|e| e.to_string())?;
    }

    let scrubber = OutboundScrubber::new(parsed.detail_level, mapper);
    let cred = atlink_cli::registry::run_state_dir(
        &parsed.state_dir,
        &parsed.agent_cmd,
        parsed.instance_key.as_deref(),
    )?;
    let mut cfg = ReverseDialConfig::new(cred.clone(), software_info(), scrubber);
    cfg.conflict_policy = parsed.conflict_policy;
    cfg.permission_policy = PermissionPolicy {
        strict_zero_hub_tcb: parsed.strict_zero_hub_tcb,
    };
    cfg.allow_loopback = parsed.allow_loopback;

    let backend = construct_backend(ConstructRequest {
        command: &parsed.agent_cmd,
        args: &parsed.agent_args,
        projects: &parsed.projects,
        state_dir: cred,
        scrubber: cfg.scrubber.clone(),
        history: !parsed.strict_zero_hub_tcb,
        allow_loopback: parsed.allow_loopback,
    })?;
    let mut runner = ReverseDialRunner::new(cfg, Arc::new(AtomicBool::new(false)));
    if let Some(flag) = online {
        runner = runner.with_online_flag(flag);
    }
    runner.run(backend).map_err(|e| e.to_string())
}

struct RunArgs {
    state_dir: PathBuf,
    projects: Vec<(String, String)>,
    detail_level: DetailLevel,
    strict_zero_hub_tcb: bool,
    conflict_policy: ConflictPolicy,
    allow_loopback: bool,
    instance_key: Option<String>,
    agent_cmd: String,
    agent_args: Vec<String>,
}

fn parse_run_args(args: &[String]) -> Result<RunArgs, String> {
    let mut state_dir = default_state_dir();
    let mut projects = Vec::new();
    let mut detail_level = DetailLevel::Summary;
    let mut strict_zero_hub_tcb = false;
    let mut conflict_policy = ConflictPolicy::Reject;
    let mut allow_loopback = false;
    let mut instance_key = None;

    let mut i = 0;
    let mut cmd_slice: Option<&[String]> = None;
    while i < args.len() {
        match args[i].as_str() {
            "--" => {
                cmd_slice = Some(&args[i + 1..]);
                break;
            }
            "--state-dir" => {
                state_dir = PathBuf::from(next_flag_val(args, &mut i, "--state-dir")?);
            }
            "--project" => {
                let raw = next_flag_val(args, &mut i, "--project")?;
                let (id, dir) = raw
                    .split_once('=')
                    .ok_or_else(|| "--project 格式须为 <projectId>=<hostDir>".to_string())?;
                projects.push((id.to_string(), dir.to_string()));
            }
            "--detail" => {
                let raw = next_flag_val(args, &mut i, "--detail")?;
                detail_level = match raw.as_str() {
                    "summary" => DetailLevel::Summary,
                    "detailed" => DetailLevel::Detailed,
                    _ => return Err("--detail 仅支持 summary 或 detailed".into()),
                };
            }
            "--strict-zero-hub-tcb" => strict_zero_hub_tcb = true,
            "--conflict" => {
                let raw = next_flag_val(args, &mut i, "--conflict")?;
                conflict_policy = match raw.as_str() {
                    "reject" => ConflictPolicy::Reject,
                    "takeover" => ConflictPolicy::Takeover,
                    _ => return Err("--conflict 仅支持 reject 或 takeover".into()),
                };
            }
            "--allow-loopback" => allow_loopback = true,
            "--instance-key" => {
                instance_key = Some(next_flag_val(args, &mut i, "--instance-key")?);
            }
            other => return Err(format!("未知参数：{other}")),
        }
        i += 1;
    }

    let cmd = cmd_slice.filter(|s| !s.is_empty()).ok_or_else(|| {
        "请通过 `-- <agent-cmd> [args...]` 指定要桥接的 stdio ACP 命令".to_string()
    })?;
    Ok(RunArgs {
        state_dir,
        projects,
        detail_level,
        strict_zero_hub_tcb,
        conflict_policy,
        allow_loopback,
        instance_key,
        agent_cmd: cmd[0].clone(),
        agent_args: cmd[1..].to_vec(),
    })
}

fn cmd_status(args: &[String]) -> Result<(), String> {
    let mut state_dir = default_state_dir();
    let mut instance_key = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--state-dir" => state_dir = PathBuf::from(next_flag_val(args, &mut i, "--state-dir")?),
            "--instance-key" => {
                instance_key = Some(next_flag_val(args, &mut i, "--instance-key")?);
            }
            other => return Err(format!("未知参数：{other}")),
        }
        i += 1;
    }

    let cred = atlink_client::credential_dir(&state_dir, instance_key.as_deref())
        .map_err(|e| e.to_string())?;
    let id = BoundIdentity::load_from_dir(&cred).map_err(|e| e.to_string())?;
    let ledger = LocalLedger::open(&cred, &id.ledger_id).map_err(|e| e.to_string())?;
    let epoch = ledger.last_committed_lease_epoch().unwrap_or(0);
    let pending_fin = ledger.list_pending_finalized().map_or(0, |v| v.len());
    println!("hubUrl                 : {}", id.hub_url);
    println!("agentId                : {}", id.agent_id);
    println!("ledgerId               : {}", id.ledger_id);
    println!(
        "tokenPresent           : {}",
        id.require_agent_token().is_ok()
    );
    println!("lastCommittedLeaseEpoch: {epoch}");
    println!("pendingFinalizedCount  : {pending_fin}");
    println!("anchoredKeysCount      : {}", id.keyring.len());
    Ok(())
}

fn panel_task_agent(id: Option<atlink_cli::DedicatedId>) -> Option<panel::TaskAgent> {
    Some(match id? {
        atlink_cli::DedicatedId::Codex => panel::TaskAgent::Codex,
        atlink_cli::DedicatedId::Claude => panel::TaskAgent::Claude,
        atlink_cli::DedicatedId::Grok => panel::TaskAgent::Grok,
        atlink_cli::DedicatedId::Antigravity => panel::TaskAgent::Antigravity,
        atlink_cli::DedicatedId::Gemini => panel::TaskAgent::Gemini,
        atlink_cli::DedicatedId::OpenCode => panel::TaskAgent::OpenCode,
        atlink_cli::DedicatedId::Pi => panel::TaskAgent::Pi,
        atlink_cli::DedicatedId::DeepSeek => panel::TaskAgent::DeepSeek,
        atlink_cli::DedicatedId::Qoder => panel::TaskAgent::Qoder,
        atlink_cli::DedicatedId::MiniMax => panel::TaskAgent::MiniMax,
        atlink_cli::DedicatedId::Kimi => panel::TaskAgent::Kimi,
    })
}

fn next_flag_val(args: &[String], idx: &mut usize, flag: &str) -> Result<String, String> {
    *idx += 1;
    args.get(*idx)
        .cloned()
        .ok_or_else(|| format!("参数 {flag} 缺少取值"))
}
