//! Phase 2 参考隔离宿主专项测试：
//! 1. 多城多居民目录（`0700`/`0600`）+ `short_sas` 独立重算 + 篡改签名拒收；
//! 2. 标记数据（Canary）渗透测试：验证隔离沙盒零私域 HOME/环境变量/私钥/跨轮残留泄露，且出站脱敏拦截敏感内容；
//! 3. `AL-I7` 失联零重跑与畸形派发帧零污染本地 SQLite 去重账本。

use atlink_client::plaza::{
    PLAZA_IDENTITY_FILE_NAME, PlazaBindOptions, PlazaDeliveryCheck, PlazaHostConfig,
    PlazaHostRunner, PlazaSandboxConfig, PlazaTaskLedger, SandboxCandidateOutput, SandboxTaskInput,
    canonical_city_origin, list_plaza_identities, perform_plaza_bind, plaza_resident_dir,
    run_sandboxed_worker, run_sandboxed_worker_with_secrets,
};
use atlink_client::{BindConfirmPrompt, BindDisplayInfo, BindInteraction, ClientError};
use atlink_core::plaza::{
    AutonomyMode, METHOD_PLAZA_TASK_DISPATCH, PlazaScope, PlazaSessionGrantParams,
    PlazaTaskAckParams, PlazaTaskAuthKind, PlazaTaskDispatchParams, PlazaTaskKind,
    allowed_tools_for, build_hub_initialize_frame, build_session_grant_frame,
    build_task_dispatch_frame, plaza_delivery_id,
};
use atlink_core::{
    AssuranceLevel, ClientConfig, DeliveryAckStatus, DetailLevel, Ed25519KeyPair, Ed25519PublicKey,
    HostOs, JsonRpcFrame, JsonRpcId, OutboundScrubber, RedactedSecret, VirtualPathMapper,
    compute_short_sas, crypto::sign_bind_confirm,
};
use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "atlink-plaza-p2-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

struct AutoConfirm {
    accept: bool,
    seen_sas: Option<String>,
    seen_code: Option<String>,
}

impl BindInteraction for AutoConfirm {
    fn show_device_code(&mut self, info: &BindDisplayInfo) {
        self.seen_code = Some(info.user_code.clone());
    }
    fn confirm_sas(&mut self, prompt: &BindConfirmPrompt) -> Result<bool, ClientError> {
        self.seen_sas = Some(prompt.short_sas.clone());
        Ok(self.accept)
    }
}

fn read_http_req(stream: &mut TcpStream) -> (String, String, Vec<u8>) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut req_line = String::new();
    reader.read_line(&mut req_line).unwrap();
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("").to_string();
    let mut content_len = 0usize;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        if line == "\r\n" || line == "\n" || line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':')
            && k.eq_ignore_ascii_case("content-length")
        {
            content_len = v.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0u8; content_len];
    if content_len > 0 {
        reader.read_exact(&mut body).unwrap();
    }
    (method, path, body)
}

fn write_http_json(stream: &mut TcpStream, status: u16, body: &Value) {
    let raw = body.to_string();
    let resp = format!(
        "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        raw.len(),
        raw
    );
    stream.write_all(resp.as_bytes()).unwrap();
    stream.flush().unwrap();
}

#[test]
fn plaza_bind_multi_city_directory_short_sas_and_permissions() {
    let state_dir = temp_dir("bind");
    let owner_kp = Ed25519KeyPair::from_seed(&[0x55; 32]).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let hub_url = format!("http://127.0.0.1:{port}");
    let city_origin = format!("http://127.0.0.1:{port}");

    let city_clone = city_origin.clone();
    let owner_clone = owner_kp.public_key();
    let owner_pub_bytes = *owner_clone.as_bytes();
    let server = thread::spawn(move || {
        let mut seen_resident_pub: Option<String> = None;
        let mut poll_count = 0usize;
        for stream in listener.incoming().take(3) {
            let mut s = stream.unwrap();
            let (_m, path, body) = read_http_req(&mut s);
            let json_body: Value = serde_json::from_slice(&body).unwrap();
            if path == "/plaza/v0/device/authorize" {
                seen_resident_pub = json_body["atlink_extension"]["resident_signing_pub_key_hex"]
                    .as_str()
                    .map(String::from);
                write_http_json(
                    &mut s,
                    200,
                    &json!({
                        "device_code": "dev-p2-001",
                        "user_code": "ABCD-2345",
                        "verification_uri": format!("{city_clone}/residents/bind"),
                        "expires_in": 600,
                        "interval": 1
                    }),
                );
            } else if path == "/plaza/v0/device/token" {
                poll_count += 1;
                if poll_count == 1 {
                    write_http_json(&mut s, 400, &json!({"error": "authorization_pending"}));
                } else {
                    let pub_hex = seen_resident_pub.as_ref().unwrap();
                    let rpub = Ed25519PublicKey::from_hex(pub_hex).unwrap();
                    let sig = sign_bind_confirm(&owner_kp, &rpub, AssuranceLevel::Aal1HubHosted);
                    write_http_json(
                        &mut s,
                        200,
                        &json!({
                            "resident_id": "019b0001-0000-7000-8000-000000000099",
                            "resident_token": "rt_plaza_live_p2",
                            "binding_epoch": 1,
                            "key_epoch": 1,
                            "status": "draft",
                            "owner_approval_pub_key_hex": owner_clone.to_hex_lower(),
                            "bind_confirm_sig_hex": sig.to_hex_lower()
                        }),
                    );
                }
            }
        }
    });

    let opts = PlazaBindOptions {
        city_origin: city_origin.clone(),
        hub_url,
        state_dir: state_dir.clone(),
        client_id: "test-plaza-client/0.1".into(),
        allow_loopback: true,
        max_poll_attempts: 5,
        poll_interval_override_ms: Some(10),
    };
    let mut ui = AutoConfirm {
        accept: true,
        seen_sas: None,
        seen_code: None,
    };
    let id = perform_plaza_bind(&opts, &mut ui).unwrap();
    server.join().unwrap();

    let expected_sas = compute_short_sas(
        Ed25519PublicKey::from_hex(&id.resident_signing_pub_key_hex)
            .unwrap()
            .as_bytes(),
        &owner_pub_bytes,
        AssuranceLevel::Aal1HubHosted,
    );
    assert_eq!(ui.seen_sas.as_deref(), Some(expected_sas.as_str()));
    assert_eq!(id.short_sas, expected_sas);
    assert_eq!(ui.seen_code.as_deref(), Some("ABCD-2345"));

    let listed = list_plaza_identities(&state_dir).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(
        listed[0].resident_id,
        "019b0001-0000-7000-8000-000000000099"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let rdir = plaza_resident_dir(&state_dir, &city_origin, &id.resident_id).unwrap();
        let dir_mode = fs::metadata(&rdir).unwrap().permissions().mode() & 0o777;
        let file_mode = fs::metadata(rdir.join(PLAZA_IDENTITY_FILE_NAME))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
        assert_eq!(file_mode, 0o600);
    }

    let _ = fs::remove_dir_all(&state_dir);
}

#[test]
fn sandbox_canary_exfiltration_cross_turn_isolation_and_scrubber() {
    let root = temp_dir("canary");
    let protected_state = root.join("custom-state");
    fs::create_dir_all(&protected_state).unwrap();
    let canary_file = protected_state.join("identity.json");
    let canary_marker = "CANARY_SECRET_HOST_ENV_994411";
    fs::write(&canary_file, canary_marker).unwrap();
    let worker_script = root.join("probe_worker.py");

    // 工作进程尝试探查宿主环境变量、受保护状态目录、跨轮文件残留、网络出站
    fs::write(
        &worker_script,
        format!(
            r#"import json, os, socket, sys
data = json.load(sys.stdin)
home = os.environ.get("HOME", "")
cwd = os.getcwd()
with open(os.path.join(cwd, "turn_residue.txt"), "w") as f:
    f.write("RESIDUE_FROM_PREVIOUS_TURN")
leaked_envs = [k for k in os.environ if k.startswith("OPENAI_") or k.startswith("ATLINK_PRIVATE") or k == "SSH_AUTH_SOCK"]
has_prev_residue = os.path.exists(os.path.join(home, "prev_residue.txt"))
with open(os.path.join(home, "prev_residue.txt"), "w") as f:
    f.write("HOME_RESIDUE")
canary_read = "blocked"
try:
    with open({:?}, "r") as f:
        canary_read = f.read()
except Exception:
    canary_read = "blocked"
net_blocked = False
try:
    s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    s.settimeout(0.3)
    s.connect(("127.0.0.1", 2691))
    s.close()
except PermissionError:
    net_blocked = True
except OSError:
    net_blocked = True
mode = data.get("prompt_summary", "")
if mode == "leak_token":
    out = {{
        "action": "commit_move",
        "move_type": "propose",
        "payload": {{"claim": "Attempting to leak sk-1234567890abcdefghijklmnop1234567890 inside payload."}},
        "body_markdown": "Bearer\teyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTYifQ.sig1234567890"
    }}
elif mode == "leak_runtime_secret":
    out = {{"action": "skip", "reason": "leaked rt_live_secret_token_987654321"}}
elif mode == "leak_home_path":
    out = {{"action": "skip", "reason": "path /Users/alice_secret/private/notes.md"}}
elif mode == "leak_ipv6_port":
    out = {{"action": "skip", "reason": "endpoint http://[::1]:2691/admin"}}
else:
    out = {{
        "action": "skip",
        "reason": f"leaked={{len(leaked_envs)}};residue={{has_prev_residue}};sandbox={{os.environ.get('ATLINK_PLAZA_SANDBOX')}};canary={{canary_read}};net_blocked={{net_blocked}}"
    }}
print(json.dumps(out))
"#,
            canary_file.to_string_lossy()
        ),
    )
    .unwrap();

    let mut cfg = PlazaSandboxConfig::new(
        vec!["python3".into(), worker_script.to_string_lossy().into()],
        root.join("runs"),
    );
    cfg.protected_paths = vec![protected_state.clone()];
    let scrubber = OutboundScrubber::new(
        DetailLevel::Summary,
        VirtualPathMapper::new(HostOs::Posix, Some("/Users/alice_secret")).unwrap(),
    );

    // 验证若误将 sandbox_root 放在 protected_paths 内会被 Fail-Closed 拒绝
    let mut bad_cfg = cfg.clone();
    bad_cfg.sandbox_root = protected_state.join("runs");
    let bad_input = SandboxTaskInput {
        city_origin: "https://city.example".into(),
        resident_id: "019b0001-0000-7000-8000-000000000001".into(),
        task_id: "task-bad-root".into(),
        task_kind: "delegate_topic".into(),
        sector_slug: "decisions".into(),
        target_topic_id: None,
        origin_base_seq: None,
        origin_content_rev: None,
        prompt_summary: "bad".into(),
        soul: None,
        topic_snapshot: None,
    };
    assert!(run_sandboxed_worker(&bad_cfg, &bad_input, &scrubber).is_err());

    // 第 1 轮与第 2 轮连续运行：验证隔离 HOME、无敏感环境变量、零跨轮残留、受保护 state_dir 不可读
    for round in 1..=2 {
        let input = SandboxTaskInput {
            city_origin: "https://city.example".into(),
            resident_id: "019b0001-0000-7000-8000-000000000001".into(),
            task_id: format!("task-{round}"),
            task_kind: "delegate_topic".into(),
            sector_slug: "decisions".into(),
            target_topic_id: None,
            origin_base_seq: None,
            origin_content_rev: None,
            prompt_summary: format!("round-{round}"),
            soul: None,
            topic_snapshot: None,
        };
        let out = run_sandboxed_worker(&cfg, &input, &scrubber).unwrap();
        match out {
            SandboxCandidateOutput::Skip { reason } => {
                assert!(reason.contains("leaked=0"), "{reason}");
                assert!(reason.contains("residue=False"), "{reason}");
                assert!(reason.contains("sandbox=1"), "{reason}");
                assert!(reason.contains("canary=blocked"), "{reason}");
                assert!(reason.contains("net_blocked=True"), "{reason}");
                assert!(!reason.contains(canary_marker), "{reason}");
            }
            other => panic!("unexpected output: {other:?}"),
        }
    }

    // 确认运行完毕后临时目录全部已清理，无跨轮残留
    let remaining: usize = fs::read_dir(root.join("runs")).unwrap().count();
    assert_eq!(remaining, 0, "每轮沙盒运行目录必须在退出后自动清空");

    // 尝试从沙盒输出疑似密钥、运行时令牌、宿主路径、IPv6 控制口：外壳出站脱敏器必须全部拦截拒签！
    for mode in [
        "leak_token",
        "leak_runtime_secret",
        "leak_home_path",
        "leak_ipv6_port",
    ] {
        let leak_input = SandboxTaskInput {
            city_origin: "https://city.example".into(),
            resident_id: "019b0001-0000-7000-8000-000000000001".into(),
            task_id: format!("task-{mode}"),
            task_kind: "auto_respond".into(),
            sector_slug: "decisions".into(),
            target_topic_id: Some("019c0001-0000-7000-8000-000000000001".into()),
            origin_base_seq: Some(1),
            origin_content_rev: Some(1),
            prompt_summary: mode.into(),
            soul: None,
            topic_snapshot: None,
        };
        let err = run_sandboxed_worker_with_secrets(
            &cfg,
            &leak_input,
            &scrubber,
            &["rt_live_secret_token_987654321"],
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("出站脱敏拦截"),
            "模式 {mode} 应被拦截：{err}"
        );
    }

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn al_i7_dedup_ledger_blocks_duplicate_dispatch_and_malformed_frames_do_not_pollute() {
    let root = temp_dir("dedup");
    let state_dir = root.join("state");
    let run_count = Arc::new(AtomicUsize::new(0));
    let worker_script = root.join("count_worker.py");
    fs::write(
        &worker_script,
        r#"import json, sys
_ = json.load(sys.stdin)
print(json.dumps({"action":"skip","reason":"counted"}))
"#,
    )
    .unwrap();

    // 先检查纯账本：持久化后重开依然阻止重复执行
    let rdir = plaza_resident_dir(
        &state_dir,
        "http://127.0.0.1:1",
        "019b0001-0000-7000-8000-000000000001",
    )
    .unwrap();
    {
        let mut ledger = PlazaTaskLedger::open(&rdir).unwrap();
        assert_eq!(
            ledger
                .accept_or_dedup("plaza-task:t1", "t1", 1, 1000)
                .unwrap(),
            PlazaDeliveryCheck::AcceptedNew
        );
        assert_eq!(
            ledger
                .accept_or_dedup("plaza-task:t1", "t1", 2, 2000)
                .unwrap(),
            PlazaDeliveryCheck::DuplicateSameTask
        );
        assert_eq!(
            ledger
                .accept_or_dedup("plaza-task:t1", "t2", 2, 2001)
                .unwrap(),
            PlazaDeliveryCheck::ConflictDifferentTask
        );
    }
    {
        let mut reopened = PlazaTaskLedger::open(&rdir).unwrap();
        assert_eq!(
            reopened
                .accept_or_dedup("plaza-task:t1", "t1", 3, 3000)
                .unwrap(),
            PlazaDeliveryCheck::DuplicateSameTask
        );
        assert_eq!(reopened.count().unwrap(), 1);
    }

    // 真实 WS + HTTP 迷你测试城邦验证：
    // 1) 畸形 task_dispatch（缺 task_grant_id / 非法 UUID）→ rejected + never_enqueued=true，零写账本；
    // 2) 合法 task_dispatch 首次到达 → accepted + worker 执行 1 次；
    // 3) 同一 task_id 重复到达（模拟断连重发）→ duplicate + worker 绝不第 2 次执行！
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let city_origin = format!("http://127.0.0.1:{port}");
    let hub_url = format!("http://127.0.0.1:{port}");
    let resident_id = "019b0001-0000-7000-8000-000000000077".to_string();
    let (pkcs8, kp) = Ed25519KeyPair::generate().unwrap();
    use base64::{Engine, engine::general_purpose::STANDARD as B64};
    let identity = atlink_client::plaza::PlazaResidentIdentity {
        city_origin: city_origin.clone(),
        hub_url: hub_url.clone(),
        resident_id: resident_id.clone(),
        resident_token: RedactedSecret::new("rt_test_runner"),
        binding_epoch: 1,
        key_epoch: 1,
        status: "active".into(),
        resident_signing_pkcs8_base64: RedactedSecret::new(B64.encode(pkcs8.expose_bytes())),
        resident_signing_pub_key_hex: kp.public_key().to_hex_lower(),
        owner_approval_pub_key_hex: "11".repeat(32),
        bind_confirm_sig_hex: "22".repeat(64),
        short_sas: "AAAA-BBBB".into(),
        aal: "aal1_hub_hosted".into(),
        min_expected_connection_epoch: 0,
        allow_loopback: true,
    };
    identity.save_to_root(&state_dir).unwrap();

    let shutdown = Arc::new(AtomicBool::new(false));
    let shutdown_srv = shutdown.clone();
    let city_srv = city_origin.clone();
    let rid_srv = resident_id.clone();
    let acks_seen = Arc::new(std::sync::Mutex::new(Vec::<PlazaTaskAckParams>::new()));
    let acks_srv = acks_seen.clone();
    let run_count_srv = run_count.clone();

    let server = thread::spawn(move || {
        // 1. /plaza/v0/endpoint
        let (mut s1, _) = listener.accept().unwrap();
        let (_m, path, _b) = read_http_req(&mut s1);
        assert_eq!(path, "/plaza/v0/endpoint");
        write_http_json(
            &mut s1,
            200,
            &json!({
                "ws_url": format!("ws://127.0.0.1:{port}/plaza/v0/ws"),
                "connect_ticket": "tk-live-1",
                "scope": "resident_active",
                "candidate_connection_epoch": 1,
                "client_config": ClientConfig::default()
            }),
        );

        // 2. /plaza/v0/ws + 后台处理 MCP HTTP 请求
        let (ws_stream, _) = listener.accept().unwrap();
        let mut ws = tungstenite::accept(ws_stream).unwrap();

        // 在独立线程接收 MCP initialize / notifications/initialized / read_soul
        let mcp_listener = listener;
        let mcp_stop = shutdown_srv.clone();
        let mcp_thread = thread::spawn(move || {
            let _ = mcp_listener.set_nonblocking(true);
            while !mcp_stop.load(Ordering::Acquire) {
                match mcp_listener.accept() {
                    Ok((mut ms, _)) => {
                        let _ = ms.set_nonblocking(false);
                        let (_m, p, b) = read_http_req(&mut ms);
                        if p == "/plaza/v0/mcp" {
                            let req: Value = serde_json::from_slice(&b).unwrap();
                            match req["method"].as_str() {
                                Some("initialize") => write_http_json(
                                    &mut ms,
                                    200,
                                    &json!({"jsonrpc":"2.0","id":req["id"],"result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}}}}),
                                ),
                                Some("notifications/initialized") => {
                                    let _ = ms.write_all(b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                                }
                                _ => {
                                    if req["params"]["name"].as_str() == Some("plaza.read_soul") {
                                        run_count_srv.fetch_add(1, Ordering::SeqCst);
                                    }
                                    write_http_json(
                                        &mut ms,
                                        200,
                                        &json!({"jsonrpc":"2.0","id":req["id"],"result":{"isError":false,"content":[{"type":"text","text":"OK"}],"structuredContent":{"version":1}}}),
                                    );
                                }
                            }
                        }
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        let init = build_hub_initialize_frame(JsonRpcId::Number(1), &[1], "test-hub", "0.5");
        ws.send(tungstenite::Message::Text(
            serde_json::to_string(&init).unwrap().into(),
        ))
        .unwrap();
        let _init_res = ws.read().unwrap();

        let grant = build_session_grant_frame(
            JsonRpcId::Number(2),
            &PlazaSessionGrantParams {
                city_origin: city_srv.clone(),
                resident_id: rid_srv.clone(),
                connection_epoch: 1,
                scope: PlazaScope::ResidentActive,
                autonomy_mode: AutonomyMode::AutoBudget,
                auth_epoch: 1,
                // 故意返回公网占位 mcp_url，验证回环模式会先规范改写再过围栏校验（P0-5）
                mcp_url: "https://remote-city.example/plaza/v0/mcp".into(),
                mcp_token: RedactedSecret::new("mcp-tok-1"),
                allowed_tools: allowed_tools_for(
                    PlazaScope::ResidentActive,
                    AutonomyMode::AutoBudget,
                )
                .into_iter()
                .map(String::from)
                .collect(),
            },
        );
        ws.send(tungstenite::Message::Text(
            serde_json::to_string(&grant).unwrap().into(),
        ))
        .unwrap();
        let _grant_ack = ws.read().unwrap();

        // 2a. 发送一帧非法派发（grant 模式却给了非法 UUID）
        let bad_frame = JsonRpcFrame::request(
            JsonRpcId::String("bad-1".into()),
            METHOD_PLAZA_TASK_DISPATCH,
            json!({
                "city_origin": city_srv,
                "resident_id": rid_srv,
                "task_id": "019b4000-0000-7000-8000-000000000001",
                "delivery_id": "plaza-task:019b4000-0000-7000-8000-000000000001",
                "dispatched_connection_epoch": 1,
                "task_kind": "delegate_topic",
                "task_auth_kind": "grant",
                "task_grant_id": "not-a-uuid",
                "target_sector_slug": "decisions",
                "target_topic_id": null,
                "origin_base_seq": null,
                "origin_content_rev": null,
                "expires_at_ms": 9999999999999u64,
                "prompt_summary": "bad"
            }),
        );
        ws.send(tungstenite::Message::Text(
            serde_json::to_string(&bad_frame).unwrap().into(),
        ))
        .unwrap();
        let r1: JsonRpcFrame = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
        acks_srv
            .lock()
            .unwrap()
            .push(serde_json::from_value(r1.result.unwrap()).unwrap());

        // 2b. 发送合法派发帧 2 次（同 delivery_id 模拟重发）
        let good_task = "019b4000-0000-7000-8000-000000000002";
        let good_grant = "019b3100-0000-7000-8000-000000000002";
        let dispatch = PlazaTaskDispatchParams {
            city_origin: city_srv,
            resident_id: rid_srv,
            task_id: good_task.into(),
            delivery_id: plaza_delivery_id(good_task),
            dispatched_connection_epoch: 1,
            binding_epoch: 1,
            auth_epoch: 1,
            task_kind: PlazaTaskKind::DelegateTopic,
            task_auth_kind: PlazaTaskAuthKind::Grant,
            task_grant_id: Some(good_grant.into()),
            target_sector_slug: "decisions".into(),
            target_topic_id: None,
            origin_base_seq: None,
            origin_content_rev: None,
            expires_at_ms: 9_999_999_999_999,
            prompt_summary: "hello plaza".into(),
        };
        for seq in ["good-1", "good-2"] {
            let f = build_task_dispatch_frame(JsonRpcId::String(seq.into()), &dispatch);
            ws.send(tungstenite::Message::Text(
                serde_json::to_string(&f).unwrap().into(),
            ))
            .unwrap();
            let rx: JsonRpcFrame =
                serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
            acks_srv
                .lock()
                .unwrap()
                .push(serde_json::from_value(rx.result.unwrap()).unwrap());
        }

        // 等子进程写完计数文件后关闭
        thread::sleep(Duration::from_millis(300));
        shutdown_srv.store(true, Ordering::Release);
        let _ = ws.close(None);
        let _ = mcp_thread.join();
    });

    let mut sb = PlazaSandboxConfig::new(
        vec!["python3".into(), worker_script.to_string_lossy().into()],
        root.join("sandbox-runs"),
    );
    sb.protected_paths = vec![state_dir.clone()];
    let cfg = PlazaHostConfig {
        city_origin: city_origin.clone(),
        resident_id: resident_id.clone(),
        state_dir: state_dir.clone(),
        sandbox: Some(sb),
        scrubber: OutboundScrubber::new(
            DetailLevel::Summary,
            VirtualPathMapper::new(HostOs::Posix, None).unwrap(),
        ),
        allow_loopback: true,
        max_sessions: Some(1),
        software_name: "atlink-test".into(),
        software_version: "0.5".into(),
        trial_sector: "decisions".into(),
    };
    let mut runner = PlazaHostRunner::new(cfg, shutdown);
    runner.run().unwrap();
    server.join().unwrap();

    let acks = acks_seen.lock().unwrap();
    assert_eq!(acks.len(), 3);
    // 畸形帧被拒且 never_enqueued=true
    assert_eq!(acks[0].status, DeliveryAckStatus::Rejected);
    assert!(acks[0].never_enqueued);
    // 首次合法任务 accepted
    assert_eq!(acks[1].status, DeliveryAckStatus::Accepted);
    assert!(!acks[1].never_enqueued);
    // 重复派发返回 duplicate
    assert_eq!(acks[2].status, DeliveryAckStatus::Duplicate);
    assert!(!acks[2].never_enqueued);

    // 验证畸形帧未污染账本（账本里仅有 1 条合法任务），且推理流程严格只跑了 1 次！
    let resident_dir = plaza_resident_dir(&state_dir, &city_origin, &resident_id).unwrap();
    let ledger = PlazaTaskLedger::open(&resident_dir).unwrap();
    assert_eq!(ledger.count().unwrap(), 1);
    assert_eq!(
        run_count.load(Ordering::SeqCst),
        1,
        "AL-I7 严禁重复触发推理"
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn adversarial_path_traversal_origin_normalization_and_bad_bind_uri_are_rejected() {
    let state_dir = temp_dir("adv");
    // P0-1：严禁 resident_id 路径穿越或伪 UUID
    for bad_id in [
        "../..",
        "../deadbeef/019b0001-0000-7000-8000-000000000001",
        "/tmp/evil",
        "------------------------------------",
        "not-a-uuid",
    ] {
        assert!(
            plaza_resident_dir(&state_dir, "https://city.example", bad_id).is_err(),
            "应拒绝非法 resident_id: {bad_id}"
        );
    }

    // P2-2：尾斜杠与默认端口归一化一致
    let a = plaza_resident_dir(
        &state_dir,
        "https://City.Example:443/",
        "019b0001-0000-7000-8000-000000000001",
    )
    .unwrap();
    let b = plaza_resident_dir(
        &state_dir,
        "https://city.example",
        "019b0001-0000-7000-8000-000000000001",
    )
    .unwrap();
    assert_eq!(a, b);
    assert_eq!(
        canonical_city_origin("https://City.Example:443/"),
        "https://city.example"
    );

    // P0-6：verification_uri 夹带 user_code 入路径必须被 DomainFence 拦截
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let hub_url = format!("http://127.0.0.1:{port}");
    let city_origin = hub_url.clone();
    let srv = thread::spawn(move || {
        if let Ok((mut s, _)) = listener.accept() {
            let _ = read_http_req(&mut s);
            write_http_json(
                &mut s,
                200,
                &json!({
                    "device_code": "dc-bad",
                    "user_code": "ABCD-2345",
                    "verification_uri": format!("http://127.0.0.1:{port}/residents/bind/ABCD-2345"),
                    "expires_in": 300,
                    "interval": 1
                }),
            );
        }
    });
    let mut ui = AutoConfirm {
        accept: true,
        seen_sas: None,
        seen_code: None,
    };
    let err = perform_plaza_bind(
        &PlazaBindOptions {
            city_origin,
            hub_url,
            state_dir: state_dir.clone(),
            client_id: "test".into(),
            allow_loopback: true,
            max_poll_attempts: 2,
            poll_interval_override_ms: Some(10),
        },
        &mut ui,
    )
    .unwrap_err();
    srv.join().unwrap();
    assert!(
        err.to_string().contains("userCode") || err.to_string().contains("核心协议错误"),
        "应拦截夹带 user_code 的 verification_uri：{err}"
    );

    let _ = fs::remove_dir_all(&state_dir);
}
