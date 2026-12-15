//! ATLink 通用外部 Agent 反向拨号桥接 CLI（对应 `@artec/atlink`）。

use atlink_cli::StdioAcpBackend;
use atlink_client::{
    BindOptions, BoundIdentity, LocalLedger, ReverseDialConfig, ReverseDialRunner,
    TerminalBindInteraction, bind_independent_owner_key, perform_device_bind,
};
use atlink_core::{
    ConflictPolicy, DetailLevel, Ed25519PublicKey, Ed25519Signature, HostOs, OutboundScrubber,
    PermissionPolicy, VirtualPathMapper, wire::ClientSoftwareInfo,
};
use std::env;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

/// 官方默认接入域（仅作 CLI 默认值，可通过 `--hub-url` 或 `ATLINK_HUB_URL` 指向任意自托管 Hub）。
const DEFAULT_HUB_URL: &str = "https://link.at.cn";

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help" | "help") {
        print_help();
        return ExitCode::SUCCESS;
    }
    if matches!(args[0].as_str(), "-V" | "--version") {
        println!("atlink {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }

    let res = match args[0].as_str() {
        "bind" => cmd_bind(&args[1..]),
        "trust-key" => cmd_trust_key(&args[1..]),
        "run" => cmd_run(&args[1..]),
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
           atlink bind [--hub-url <url>] [--state-dir <dir>] [--machine-label <label>]\n\
           atlink trust-key --aal2 --pub-key <hex> --sig <b64> [--state-dir <dir>]\n\
           atlink run [--state-dir <dir>] [--project <id>=<dir>]... [--detail summary|detailed] \\\n\
                      [--strict-zero-hub-tcb] [--conflict reject|takeover] -- <agent-cmd> [args...]\n\
           atlink status [--state-dir <dir>]\n\
           atlink --version | --help",
        env!("CARGO_PKG_VERSION")
    );
}

fn default_state_dir() -> PathBuf {
    if let Ok(dir) = env::var("ATLINK_STATE_DIR")
        && !dir.trim().is_empty()
    {
        return PathBuf::from(dir);
    }
    env::var("HOME")
        .or_else(|_| env::var("USERPROFILE"))
        .map(|h| PathBuf::from(h).join(".atlink"))
        .unwrap_or_else(|_| PathBuf::from(".atlink"))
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

    let opts = BindOptions {
        hub_url,
        state_dir,
        machine_label,
        software: software_info(),
        allow_loopback,
        max_poll_attempts: 120,
        poll_interval_override_ms: None,
    };
    let mut ui = TerminalBindInteraction;
    let id = perform_device_bind(&opts, &mut ui).map_err(|e| e.to_string())?;
    println!(
        "绑定完成（aal1_hub_hosted）：agentId={} ledgerId={}",
        id.agent_id, id.ledger_id
    );
    Ok(())
}

/// 经非网页独立渠道锚定 `aal2_independent` 主人审批公钥（AL-I1）。
fn cmd_trust_key(args: &[String]) -> Result<(), String> {
    let mut state_dir = default_state_dir();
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

    let mut identity = BoundIdentity::load_from_dir(&state_dir).map_err(|e| e.to_string())?;
    let mut ui = TerminalBindInteraction;
    let key_id = bind_independent_owner_key(&mut identity, &state_dir, pub_key, &sig, &mut ui)
        .map_err(|e| e.to_string())?;
    println!("已锚定 aal2_independent 独立审批钥匙：keyId={key_id}");
    Ok(())
}

fn cmd_run(args: &[String]) -> Result<(), String> {
    let parsed = parse_run_args(args)?;
    let home = env::var("HOME").or_else(|_| env::var("USERPROFILE")).ok();
    let mut mapper =
        VirtualPathMapper::new(current_host_os(), home.as_deref()).map_err(|e| e.to_string())?;
    for (proj_id, host_dir) in &parsed.projects {
        mapper
            .register_project(proj_id, host_dir)
            .map_err(|e| e.to_string())?;
    }

    let scrubber = OutboundScrubber::new(parsed.detail_level, mapper);
    let mut cfg = ReverseDialConfig::new(parsed.state_dir, software_info(), scrubber);
    cfg.conflict_policy = parsed.conflict_policy;
    cfg.permission_policy = PermissionPolicy {
        strict_zero_hub_tcb: parsed.strict_zero_hub_tcb,
    };
    cfg.allow_loopback = parsed.allow_loopback;

    let backend = StdioAcpBackend::spawn(&parsed.agent_cmd, &parsed.agent_args, true)
        .map_err(|e| e.to_string())?;
    let mut runner = ReverseDialRunner::new(cfg, Arc::new(AtomicBool::new(false)));
    runner.run(Box::new(backend)).map_err(|e| e.to_string())
}

struct RunArgs {
    state_dir: PathBuf,
    projects: Vec<(String, String)>,
    detail_level: DetailLevel,
    strict_zero_hub_tcb: bool,
    conflict_policy: ConflictPolicy,
    allow_loopback: bool,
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
        agent_cmd: cmd[0].clone(),
        agent_args: cmd[1..].to_vec(),
    })
}

fn cmd_status(args: &[String]) -> Result<(), String> {
    let mut state_dir = default_state_dir();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--state-dir" => state_dir = PathBuf::from(next_flag_val(args, &mut i, "--state-dir")?),
            other => return Err(format!("未知参数：{other}")),
        }
        i += 1;
    }

    let id = BoundIdentity::load_from_dir(&state_dir).map_err(|e| e.to_string())?;
    let ledger = LocalLedger::open(&state_dir, &id.ledger_id).map_err(|e| e.to_string())?;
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

fn next_flag_val(args: &[String], idx: &mut usize, flag: &str) -> Result<String, String> {
    *idx += 1;
    args.get(*idx)
        .cloned()
        .ok_or_else(|| format!("参数 {flag} 缺少取值"))
}
