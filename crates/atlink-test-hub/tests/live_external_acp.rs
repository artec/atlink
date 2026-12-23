//! P0 门禁 6 真机联调套件：实跑 `agy acp`、`codex-acp` 与 `grok agent stdio`（备选 `opencode acp`）
//! 经 `atlink-cli::StdioAcpBackend` + `atlink-client::ReverseDialRunner` + `atlink-test-hub`
//! 全链路互通并输出脱敏实测记录。
//!
//! 运行方式：`cargo test -p atlink-test-hub --test live_external_acp -- --ignored --nocapture`

use atlink_cli::StdioAcpBackend;
use atlink_client::{
    AgentBackend, BoundIdentity, LocalLedger, ReverseDialConfig, ReverseDialRunner,
    generate_random_hex_id,
};
use atlink_core::{
    DeliveryState, DetailLevel, Ed25519KeyPair, HostOs, JsonRpcFrame, JsonRpcId, OutboundScrubber,
    PermissionPolicy, RedactedSecret, VirtualPathMapper, wire::ClientSoftwareInfo,
};
use atlink_test_hub::{DispatchCrashPoint, HubWsCommand, TestHub};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use serde_json::{Value, json};
use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

fn wait_until<F: Fn() -> bool>(timeout: Duration, cond: F) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if cond() {
            return true;
        }
        thread::sleep(Duration::from_millis(50));
    }
    false
}

fn run_live_acp_smoke(label: &str, program: &str, args: &[&str]) {
    run_live_smoke(label, program, args, false)
}
fn run_live_smoke(label: &str, program: &str, args: &[&str], native_grok: bool) {
    let suffix = generate_random_hex_id(6).unwrap();
    let dir = std::env::temp_dir().join(format!("atlink-live-{label}-{suffix}"));
    let proj_dir = dir.join("sandbox-project");
    fs::create_dir_all(&proj_dir).unwrap();
    fs::write(proj_dir.join("README.md"), "# ATLink Live Probe\n").unwrap();

    let hub = TestHub::start(
        dir.join("hub.sqlite"),
        Ed25519KeyPair::from_seed(&[0x31; 32]).unwrap(),
    )
    .unwrap();
    hub.state.lock().unwrap().auto_dispatch_on_ready = false;

    let agent_id = format!("live-{label}");
    let token = format!("tok-live-{label}");
    hub.state
        .lock()
        .unwrap()
        .store
        .upsert_agent(&agent_id, "owner-live", &token)
        .unwrap();

    let (pkcs8, _) = Ed25519KeyPair::generate().unwrap();
    let state_dir = dir.join("client-state");
    BoundIdentity {
        hub_url: hub.hub_url(),
        discovery_url: format!("{}/link/v0/endpoint", hub.hub_url()),
        agent_id: agent_id.clone(),
        agent_token: Some(RedactedSecret::new(token)),
        ledger_id: format!("led-{label}"),
        instance_id: format!("inst-{label}"),
        host_signing_pkcs8_base64: RedactedSecret::new(
            BASE64_STANDARD.encode(pkcs8.expose_bytes()),
        ),
        keyring: Default::default(),
    }
    .save_to_dir(&state_dir)
    .unwrap();
    let _ = LocalLedger::open(&state_dir, &format!("led-{label}")).unwrap();

    let home = std::env::var("HOME").ok();
    let mut mapper = VirtualPathMapper::new(HostOs::Posix, home.as_deref()).unwrap();
    mapper
        .register_project("probe", &proj_dir.to_string_lossy())
        .unwrap();
    let scrubber = OutboundScrubber::new(DetailLevel::Summary, mapper);

    let arg_vec: Vec<String> = args.iter().map(|s| s.to_string()).collect();
    let backend: Box<dyn AgentBackend> = if program == "claude" && args.is_empty() {
        let projects = [("probe".into(), proj_dir.to_string_lossy().into_owned())];
        Box::new(
            atlink_cli::claude::ClaudeBackend::new(&projects, true)
                .and_then(|backend| backend.with_state(state_dir.clone(), scrubber.clone()))
                .expect("启动 Claude Code 后端失败"),
        )
    } else if native_grok {
        let projects = [("probe".into(), proj_dir.to_string_lossy().into_owned())];
        Box::new(
            atlink_cli::grok::GrokBackend::new(program, &arg_vec, &projects, true)
                .and_then(|backend| backend.with_state(state_dir.clone(), scrubber.clone()))
                .unwrap_or_else(|e| panic!("启动 Grok 专属后端失败：{e}")),
        )
    } else if program == "agy" && args == ["acp"] {
        let projects = [("probe".into(), proj_dir.to_string_lossy().into_owned())];
        Box::new(
            atlink_cli::antigravity::AntigravityBackend::new(program, &arg_vec, &projects, true)
                .and_then(|backend| backend.with_state(state_dir.clone(), scrubber.clone()))
                .unwrap_or_else(|e| panic!("启动 Antigravity 专属后端失败：{e}")),
        )
    } else if program == "gemini" && args == ["--acp"] {
        let projects = [("probe".into(), proj_dir.to_string_lossy().into_owned())];
        Box::new(
            atlink_cli::gemini::GeminiBackend::new(program, &arg_vec, &projects, true)
                .and_then(|backend| backend.with_state(state_dir.clone(), scrubber.clone()))
                .unwrap_or_else(|e| panic!("启动 Gemini 专属后端失败：{e}")),
        )
    } else if program == "opencode" && args == ["acp"] {
        let projects = [("probe".into(), proj_dir.to_string_lossy().into_owned())];
        Box::new(
            atlink_cli::opencode::OpenCodeBackend::new(program, &arg_vec, &projects, true)
                .and_then(|backend| backend.with_state(state_dir.clone(), scrubber.clone()))
                .unwrap_or_else(|e| panic!("启动 OpenCode 专属后端失败：{e}")),
        )
    } else if program == "pi" && args == ["--mode", "rpc"] {
        let projects = [("probe".into(), proj_dir.to_string_lossy().into_owned())];
        Box::new(
            atlink_cli::pi::PiBackend::new(program, &arg_vec, &projects, true)
                .and_then(|backend| backend.with_state(state_dir.clone(), scrubber.clone()))
                .unwrap_or_else(|e| panic!("启动 Pi 专属后端失败：{e}")),
        )
    } else if program == "dsh" && (args == ["acp"] || args == ["--profile", "acp"]) {
        let projects = [("probe".into(), proj_dir.to_string_lossy().into_owned())];
        Box::new(
            atlink_cli::deepseek::DeepSeekBackend::new(program, &arg_vec, &projects, true)
                .and_then(|backend| backend.with_state(state_dir.clone(), scrubber.clone()))
                .unwrap_or_else(|e| panic!("启动 DeepSeek 专属后端失败：{e}")),
        )
    } else if program == "qodercli" && (args == ["--acp"] || args == ["acp"]) {
        let projects = [("probe".into(), proj_dir.to_string_lossy().into_owned())];
        Box::new(
            atlink_cli::qoder::QoderBackend::new(program, &arg_vec, &projects, true)
                .and_then(|backend| backend.with_state(state_dir.clone(), scrubber.clone()))
                .unwrap_or_else(|e| panic!("启动 Qoder 专属后端失败：{e}")),
        )
    } else if program == "mcode" && args == ["acp"] {
        let projects = [("probe".into(), proj_dir.to_string_lossy().into_owned())];
        Box::new(
            atlink_cli::minimax::MiniMaxBackend::new(program, &arg_vec, &projects, true)
                .and_then(|backend| backend.with_state(state_dir.clone(), scrubber.clone()))
                .unwrap_or_else(|e| panic!("启动 MiniMax 专属后端失败：{e}")),
        )
    } else if program == "kimi" && args == ["acp"] {
        let projects = [("probe".into(), proj_dir.to_string_lossy().into_owned())];
        Box::new(
            atlink_cli::kimi::KimiBackend::new(program, &arg_vec, &projects, true)
                .and_then(|backend| backend.with_state(state_dir.clone(), scrubber.clone()))
                .unwrap_or_else(|e| panic!("启动 Kimi 专属后端失败：{e}")),
        )
    } else {
        Box::new(
            StdioAcpBackend::spawn(program, &arg_vec, false)
                .unwrap_or_else(|e| panic!("启动真机外部 ACP `{label}` ({program}) 失败：{e}")),
        )
    };

    let shutdown = Arc::new(AtomicBool::new(false));
    let sd = Arc::clone(&shutdown);
    let mut cfg = ReverseDialConfig::new(
        state_dir,
        ClientSoftwareInfo {
            name: "atlink-cli-live-probe".into(),
            version: "0.1.0".into(),
        },
        scrubber,
    );
    cfg.allow_loopback = true;
    cfg.permission_policy = PermissionPolicy::default();

    let handle = thread::spawn(move || {
        let mut runner = ReverseDialRunner::new(cfg, sd);
        runner.run(backend)
    });

    // 1. 等待 initialize 与 _cn.at/lifecycle/ready 完成
    let ready = wait_until(Duration::from_secs(30), || {
        let g = hub.state.lock().unwrap();
        g.agent_cmd_txs.contains_key(&agent_id)
            && g.observed
                .get(&agent_id)
                .is_some_and(|o| o.lifecycle_ready_count >= 1)
    });
    assert!(ready, "[{label}] 等待 initialize + lifecycle/ready 超时");

    // 提取脱敏 initialize 能力
    let init_caps: Value = {
        let g = hub.state.lock().unwrap();
        g.observed[&agent_id]
            .received_frames
            .iter()
            .find(|f| {
                f.id.as_ref()
                    .is_some_and(|id| id.as_key_string().starts_with("init-"))
            })
            .and_then(|f| f.result.clone())
            .unwrap_or(Value::Null)
    };
    println!(
        "[LIVE:{label}] initialize negotiated protocolVersion={} agentCapabilities={}",
        init_caps["protocolVersion"], init_caps["agentCapabilities"]
    );

    // 2. 使用虚拟路径 /@at-project/probe 创建会话
    hub.send_to_agent(
        &agent_id,
        HubWsCommand::SendFrame(JsonRpcFrame::request(
            JsonRpcId::String("live-sess-new".into()),
            "session/new",
            json!({ "cwd": "/@at-project/probe", "mcpServers": [] }),
        )),
    )
    .unwrap();

    let sess_ok = wait_until(Duration::from_secs(30), || {
        hub.state.lock().unwrap().observed[&agent_id]
            .received_frames
            .iter()
            .any(|f| f.id == Some(JsonRpcId::String("live-sess-new".into())))
    });
    assert!(sess_ok, "[{label}] session/new 超时");

    let sess_frame = hub.state.lock().unwrap().observed[&agent_id]
        .received_frames
        .iter()
        .find(|f| f.id == Some(JsonRpcId::String("live-sess-new".into())))
        .cloned()
        .unwrap();
    assert!(
        sess_frame.error.is_none(),
        "[{label}] session/new 返回错误：{:?}",
        sess_frame.error
    );
    let session_id = sess_frame
        .result
        .as_ref()
        .and_then(|r| r.get("sessionId"))
        .and_then(Value::as_str)
        .expect("session/new 应返回 sessionId")
        .to_string();
    println!(
        "[LIVE:{label}] session/new via /@at-project/probe succeeded (sessionId redacted len={})",
        session_id.len()
    );

    // 3. 发送轻量只读 prompt 验证完整回合 + _cn.at/turn/finalized 落库 + 无本机路径泄漏
    let delivery_id = format!("d-live-{label}");
    hub.state
        .lock()
        .unwrap()
        .store
        .enqueue_delivery(
            &delivery_id,
            &agent_id,
            &session_id,
            &format!("t-live-{label}"),
            &json!({
                "prompt": [{
                    "type": "text",
                    "text": "Reply with exactly the single token: ATLINK_P0_OK (do not run any tools)."
                }]
            })
            .to_string(),
        )
        .unwrap();
    hub.send_to_agent(
        &agent_id,
        HubWsCommand::DispatchDelivery {
            delivery_id: delivery_id.clone(),
            crash: DispatchCrashPoint::None,
        },
    )
    .unwrap();

    let finalized = wait_until(Duration::from_secs(90), || {
        let g = hub.state.lock().unwrap();
        if let Some(err_frame) = g.observed.get(&agent_id).and_then(|o| {
            o.received_frames.iter().find(|f| {
                f.method.is_none()
                    && f.error.is_some()
                    && f.id
                        .as_ref()
                        .is_some_and(|id| id.as_key_string().starts_with("prompt-"))
            })
        }) {
            panic!("[{label}] session/prompt 返回错误：{:?}", err_frame.error);
        }
        matches!(
            g.store.delivery_state(&delivery_id).unwrap(),
            Some(DeliveryState::Finalized { .. })
        )
    });
    assert!(
        finalized,
        "[{label}] 等待 session/prompt + _cn.at/turn/finalized 超时"
    );

    let rows = hub
        .state
        .lock()
        .unwrap()
        .store
        .query_room_history_after("room-default", 0)
        .unwrap();
    assert_eq!(rows.len(), 1);
    let msg = &rows[0];
    let proj_raw = proj_dir.to_string_lossy();
    assert!(
        !msg.final_text.contains(proj_raw.as_ref()),
        "[{label}] 出站正文不得泄漏宿主机真实路径"
    );
    if let Some(h) = &home {
        assert!(
            !msg.final_text.contains(h.as_str()),
            "[{label}] 出站正文不得泄漏 $HOME"
        );
    }
    println!(
        "[LIVE:{label}] finalized msgSeq={} stopReason={} truncated={} textLen={} preview={:?}",
        msg.msg_seq,
        msg.stop_reason,
        msg.truncated,
        msg.final_text.len(),
        msg.final_text.chars().take(80).collect::<String>()
    );

    shutdown.store(true, Ordering::Release);
    let _ = handle.join();
    hub.stop();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
#[ignore = "真机外部 ACP 联调：请运行 cargo test -p atlink-test-hub --test live_external_acp -- --ignored --nocapture"]
fn live_gate6_agy_acp_roundtrip() {
    run_live_acp_smoke("agy-acp", "agy", &["acp"]);
}

#[test]
#[ignore = "真机外部 ACP 联调：gemini --acp"]
fn live_gate6_gemini_acp_roundtrip() {
    run_live_acp_smoke("gemini-acp", "gemini", &["--acp"]);
}

#[test]
#[ignore = "真机外部 ACP 联调：请运行 cargo test -p atlink-test-hub --test live_external_acp -- --ignored --nocapture"]
fn live_gate6_codex_acp_roundtrip() {
    run_live_acp_smoke("codex-acp", "codex-acp", &[]);
}

#[test]
#[ignore = "真机外部 ACP 联调：opencode acp"]
fn live_gate6_opencode_acp_roundtrip() {
    run_live_acp_smoke("opencode-acp", "opencode", &["acp"]);
}

#[test]
#[ignore = "真机原生 RPC 联调：pi --mode rpc"]
fn live_gate6_pi_rpc_roundtrip() {
    run_live_acp_smoke("pi-rpc", "pi", &["--mode", "rpc"]);
}

#[test]
#[ignore = "真机外部 ACP 联调：dsh acp"]
fn live_gate6_deepseek_acp_roundtrip() {
    run_live_acp_smoke("deepseek-acp", "dsh", &["acp"]);
}

#[test]
#[ignore = "真机外部 ACP 联调：qodercli --acp"]
fn live_gate6_qoder_acp_roundtrip() {
    run_live_acp_smoke("qoder-acp", "qodercli", &["--acp"]);
}

#[test]
#[ignore = "真机外部 ACP 联调：MiniMax (mcode acp)"]
fn live_gate6_minimax_acp_roundtrip() {
    run_live_acp_smoke("minimax-acp", "mcode", &["acp"]);
}

#[test]
#[ignore = "真机外部 ACP 联调：Kimi (kimi acp)"]
fn live_gate6_kimi_acp_roundtrip() {
    run_live_acp_smoke("kimi-acp", "kimi", &["acp"]);
}

#[test]
#[ignore = "真机外部 ACP 联调：grok agent stdio"]
fn live_gate6_grok_acp_roundtrip() {
    run_live_smoke(
        "grok-native",
        "grok",
        &["--no-auto-update", "agent", "stdio"],
        true,
    );
}

#[test]
#[ignore = "由 claude_local.py 启动本地模拟 Messages 服务"]
fn local_claude_roundtrip() {
    assert!(
        std::env::var("ANTHROPIC_BASE_URL")
            .unwrap()
            .starts_with("http://127.0.0.1:")
    );
    assert_eq!(std::env::var("ANTHROPIC_API_KEY").unwrap(), "test-only");
    run_live_smoke("claude-native", "claude", &[], false);
}
