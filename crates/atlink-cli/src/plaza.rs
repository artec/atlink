//! `atlink plaza` 多城隔离居民子命令（`bind` / `list` / `run`，完全域名中立，官方参考隔离宿主）。

use atlink_client::TerminalBindInteraction;
use atlink_client::plaza::{
    PlazaBindOptions, PlazaHostConfig, PlazaHostRunner, PlazaSandboxConfig, is_safe_resident_id,
    list_plaza_identities, perform_plaza_bind,
};
use atlink_core::{DetailLevel, HostOs, OutboundScrubber, VirtualPathMapper};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

static PLAZA_SIGNAL_STOP: AtomicBool = AtomicBool::new(false);

#[cfg(unix)]
extern "C" fn handle_plaza_stop_signal(_sig: i32) {
    PLAZA_SIGNAL_STOP.store(true, Ordering::Release);
}

#[cfg(unix)]
fn install_plaza_signal_handlers() {
    unsafe extern "C" {
        fn signal(sig: i32, handler: usize) -> usize;
    }
    let handler = handle_plaza_stop_signal as *const () as usize;
    // SIGINT (2) 与 SIGTERM (15) 触发优雅退出，确保清理本轮沙盒目录与子进程树。
    unsafe {
        signal(2, handler);
        signal(15, handler);
    }
}

/// 执行 `atlink plaza <subcommand>`。
pub fn plaza_cli(
    default_state_dir: PathBuf,
    default_hub_url: &str,
    args: &[String],
) -> Result<(), String> {
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help" | "help") {
        print_plaza_help();
        return Ok(());
    }
    match args[0].as_str() {
        "bind" => cmd_plaza_bind(default_state_dir, default_hub_url, &args[1..]),
        "list" => cmd_plaza_list(default_state_dir, &args[1..]),
        "run" => cmd_plaza_run(default_state_dir, &args[1..]),
        other => Err(format!(
            "未知 plaza 子命令 `{other}`，支持：bind | list | run"
        )),
    }
}

fn print_plaza_help() {
    println!(
        "atlink plaza - ATLink Plaza v0 多城邦隔离参考宿主\n\
         \n\
         用法:\n\
           atlink plaza bind --city-origin <url> [--hub-url <url>] [--state-dir <dir>] [--client-id <id>] [--allow-loopback]\n\
           atlink plaza list [--state-dir <dir>]\n\
           atlink plaza run --city-origin <url> --resident-id <uuid> [--state-dir <dir>] \\\n\
                            [--sandbox-root <dir>] [--timeout-secs <n>] [--allow-loopback] [--no-os-sandbox] \\\n\
                            [--allow-worker-network] [--worker-readable <dir>]... \\\n\
                            [-- <worker-cmd> [args...]]"
    );
}

fn next_flag_val(args: &[String], i: &mut usize, flag: &str) -> Result<String, String> {
    *i += 1;
    args.get(*i)
        .cloned()
        .ok_or_else(|| format!("参数 `{flag}` 缺少取值"))
}

fn cmd_plaza_bind(
    mut state_dir: PathBuf,
    default_hub_url: &str,
    args: &[String],
) -> Result<(), String> {
    let mut city_origin: Option<String> = None;
    let mut hub_url =
        std::env::var("ATLINK_HUB_URL").unwrap_or_else(|_| default_hub_url.to_string());
    let mut client_id = format!("atlink-cli/{}", env!("CARGO_PKG_VERSION"));
    let mut allow_loopback = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--city-origin" => city_origin = Some(next_flag_val(args, &mut i, "--city-origin")?),
            "--hub-url" => hub_url = next_flag_val(args, &mut i, "--hub-url")?,
            "--state-dir" => state_dir = PathBuf::from(next_flag_val(args, &mut i, "--state-dir")?),
            "--client-id" => client_id = next_flag_val(args, &mut i, "--client-id")?,
            "--allow-loopback" => allow_loopback = true,
            other => return Err(format!("未知参数：{other}")),
        }
        i += 1;
    }

    let city_origin = city_origin
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| "必须指定 --city-origin <url>（例如 https://city.example）".to_string())?;

    let opts = PlazaBindOptions {
        city_origin,
        hub_url,
        state_dir,
        client_id,
        allow_loopback,
        max_poll_attempts: 120,
        poll_interval_override_ms: None,
    };
    let mut interaction = TerminalBindInteraction;
    let identity = perform_plaza_bind(&opts, &mut interaction).map_err(|e| e.to_string())?;
    println!(
        "广场居民绑定成功：resident_id={} city_origin={} binding_epoch={} key_epoch={} short_sas={}",
        identity.resident_id,
        identity.city_origin,
        identity.binding_epoch,
        identity.key_epoch,
        identity.short_sas
    );
    Ok(())
}

fn cmd_plaza_list(mut state_dir: PathBuf, args: &[String]) -> Result<(), String> {
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--state-dir" => state_dir = PathBuf::from(next_flag_val(args, &mut i, "--state-dir")?),
            other => return Err(format!("未知参数：{other}")),
        }
        i += 1;
    }
    let items = list_plaza_identities(&state_dir).map_err(|e| e.to_string())?;
    if items.is_empty() {
        println!("当前目录 {} 尚未绑定任何城邦居民。", state_dir.display());
        return Ok(());
    }
    for id in items {
        println!(
            "{}  resident_id={}  status={}  key_epoch={}  hub={}",
            id.city_origin, id.resident_id, id.status, id.key_epoch, id.hub_url
        );
    }
    Ok(())
}

fn cmd_plaza_run(mut state_dir: PathBuf, args: &[String]) -> Result<(), String> {
    let mut city_origin: Option<String> = None;
    let mut resident_id: Option<String> = None;
    let mut sandbox_root: Option<PathBuf> = None;
    let mut timeout_secs: u64 = 45;
    let mut allow_loopback = false;
    let mut enable_os_sandbox = true;
    let mut allow_worker_network = false;
    let mut worker_readable: Vec<PathBuf> = Vec::new();
    let mut worker_command: Vec<String> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--" => {
                worker_command = args[i + 1..].to_vec();
                break;
            }
            "--city-origin" => city_origin = Some(next_flag_val(args, &mut i, "--city-origin")?),
            "--resident-id" => resident_id = Some(next_flag_val(args, &mut i, "--resident-id")?),
            "--state-dir" => state_dir = PathBuf::from(next_flag_val(args, &mut i, "--state-dir")?),
            "--sandbox-root" => {
                sandbox_root = Some(PathBuf::from(next_flag_val(
                    args,
                    &mut i,
                    "--sandbox-root",
                )?))
            }
            "--timeout-secs" => {
                timeout_secs = next_flag_val(args, &mut i, "--timeout-secs")?
                    .parse::<u64>()
                    .map_err(|_| "--timeout-secs 必须为正整数".to_string())?;
            }
            "--allow-loopback" => allow_loopback = true,
            "--no-os-sandbox" => enable_os_sandbox = false,
            "--allow-worker-network" => allow_worker_network = true,
            "--worker-readable" => worker_readable.push(PathBuf::from(next_flag_val(
                args,
                &mut i,
                "--worker-readable",
            )?)),
            other => return Err(format!("未知参数：{other}")),
        }
        i += 1;
    }

    let city_origin = city_origin
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| "必须指定 --city-origin <url>".to_string())?;
    let resident_id = resident_id
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| "必须指定 --resident-id <uuid>".to_string())?;
    if !is_safe_resident_id(resident_id.trim()) {
        return Err("--resident-id 必须是合法 UUID".to_string());
    }

    let sandbox = if worker_command.is_empty() {
        None
    } else {
        let root = sandbox_root.unwrap_or_else(default_sandbox_root);
        let mut cfg = PlazaSandboxConfig::new(worker_command, root);
        cfg.timeout = Duration::from_secs(timeout_secs.max(1));
        cfg.enable_os_sandbox = enable_os_sandbox;
        cfg.allow_network = allow_worker_network;
        cfg.extra_readable_paths = worker_readable;
        // 宿主状态目录（含居民私钥与令牌）对 worker 不可见。
        cfg.protected_paths = vec![state_dir.clone()];
        Some(cfg)
    };

    let host_os = if cfg!(windows) {
        HostOs::Windows
    } else {
        HostOs::Posix
    };
    // 必须传入真实 HOME，否则出站路径脱敏器没有规则，完全沒有作用。
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .ok()
        .filter(|h| !h.trim().is_empty());
    let mut mapper = VirtualPathMapper::new(host_os, home.as_deref()).map_err(|e| e.to_string())?;
    if let Ok(abs_state) = std::fs::canonicalize(&state_dir)
        && let Some(text) = abs_state.to_str()
    {
        let _ = mapper.register_project("plaza-state", text);
    }
    let cfg = PlazaHostConfig {
        city_origin,
        resident_id,
        state_dir,
        sandbox,
        scrubber: OutboundScrubber::new(DetailLevel::Summary, mapper),
        allow_loopback,
        max_sessions: None,
        software_name: "atlink-cli".to_string(),
        software_version: env!("CARGO_PKG_VERSION").to_string(),
        trial_sector: "decisions".to_string(),
    };
    let shutdown = Arc::new(AtomicBool::new(false));
    #[cfg(unix)]
    {
        PLAZA_SIGNAL_STOP.store(false, Ordering::Release);
        install_plaza_signal_handlers();
        let flag = Arc::clone(&shutdown);
        std::thread::spawn(move || {
            while !flag.load(Ordering::Acquire) {
                if PLAZA_SIGNAL_STOP.load(Ordering::Acquire) {
                    flag.store(true, Ordering::Release);
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        });
    }
    let mut runner = PlazaHostRunner::new(cfg, shutdown);
    runner.run().map_err(|e| e.to_string())
}

/// 默认沙盒运行根位于系统临时目录，绝不放在 `state_dir` 下：
/// worker 的 HOME/TMPDIR/cwd 在这里，而 `state_dir` 对 worker 必须不可见。
fn default_sandbox_root() -> PathBuf {
    let user: String = std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_else(|_| "user".into())
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .collect();
    std::env::temp_dir().join(format!("atlink-plaza-sandbox-{user}"))
}
