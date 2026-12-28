//! `atlink-client` 端到端集成测试（纯阻塞 std TcpListener + tungstenite，零 Tokio）。

use atlink_client::{
    AgentBackend, BindConfirmPrompt, BindDisplayInfo, BindInteraction, BindOptions, BoundIdentity,
    ClientError, LocalLedger, PermissionRequester, ReverseDialConfig, ReverseDialRunner,
    TurnStreamEvent, WorkerHeartbeat, generate_random_hex_id, perform_device_bind,
};
use atlink_core::{
    AssuranceLevel, ClientConfig, DetailLevel, Ed25519KeyPair, HostOs, JsonRpcFrame, JsonRpcId,
    OutboundScrubber, VirtualPathMapper,
    crypto::sign_bind_confirm,
    wire::{
        ClientSoftwareInfo, DeviceAuthorizeResponse, DevicePollStatus, DeviceTokenPollResponse,
        EndpointDiscoveryResponse, METHOD_DELIVERY_ACK, METHOD_LIFECYCLE_DRAIN,
        METHOD_LIFECYCLE_READY, METHOD_TURN_FINALIZED, TurnFinalizedParams,
    },
};
use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;
use tungstenite::Message;
use tungstenite::handshake::server::{Request as WsReq, Response as WsResp};

struct ScriptedBindInteraction {
    accept: bool,
    seen_prompt: Option<BindConfirmPrompt>,
}

impl BindInteraction for ScriptedBindInteraction {
    fn show_device_code(&mut self, info: &BindDisplayInfo) {
        assert!(!info.qr_terminal_art.is_empty());
        assert!(!info.qr_convenience_url.contains(&info.user_code));
    }

    fn confirm_sas(&mut self, prompt: &BindConfirmPrompt) -> Result<bool, ClientError> {
        self.seen_prompt = Some(prompt.clone());
        Ok(self.accept)
    }
}

struct EchoBackend;

impl AgentBackend for EchoBackend {
    fn initialize(&mut self, _params: Value) -> Result<Value, ClientError> {
        Ok(json!({ "protocolVersion": 1, "agentCapabilities": { "loadSession": true } }))
    }

    fn create_session(&mut self, params: Value) -> Result<Value, ClientError> {
        let cwd = params["cwd"].as_str().unwrap_or("");
        if params.get("forceFail").and_then(Value::as_bool) == Some(true) {
            return Err(ClientError::Backend("mock create_session failed".into()));
        }
        Ok(json!({ "sessionId": "sess-1", "resolvedCwd": cwd }))
    }

    fn load_or_resume_session(&mut self, _m: &str, params: Value) -> Result<Value, ClientError> {
        if params["sessionId"] == "redirect" {
            return Ok(json!({"sessionId":"other"}));
        }
        Ok(json!({ "sessionId": params["sessionId"] }))
    }

    fn run_prompt(
        &mut self,
        params: Value,
        emit_event: &mut dyn FnMut(TurnStreamEvent),
        _request_permission: PermissionRequester<'_>,
    ) -> Result<String, ClientError> {
        if params["foreign"] == true {
            emit_event(TurnStreamEvent::SessionUpdate(json!({"sessionId":"other"})));
            let _ = _request_permission(atlink_client::BackendPermissionRequest {
                raw_input: None,
                perm_request_id: None,
                session_id: "other".into(),
                tool_call_id: "tc".into(),
                summary_text: "summary".into(),
                options: vec![],
                ttl_ms: 1000,
            });
        }
        let repeat_kb = params["repeatKb"].as_u64().unwrap_or(1) as usize;
        emit_event(TurnStreamEvent::ProgressStep("step-1".into()));
        emit_event(TurnStreamEvent::TextDelta("X".repeat(repeat_kb * 1024)));
        Ok("end_turn".into())
    }
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "atlink-int-{tag}-{}",
        generate_random_hex_id(6).unwrap()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn read_http_request(stream: &mut TcpStream) -> (String, String, String) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut first = String::new();
    reader.read_line(&mut first).unwrap();
    let mut content_len = 0usize;
    let mut auth = String::new();
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        if line == "\r\n" || line.is_empty() {
            break;
        }
        let lower = line.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("content-length:") {
            content_len = rest.trim().parse().unwrap_or(0);
        }
        if lower.starts_with("authorization:") {
            auth = line.split_once(':').unwrap().1.trim().to_string();
        }
    }
    let mut body = vec![0u8; content_len];
    if content_len > 0 {
        reader.read_exact(&mut body).unwrap();
    }
    (first, auth, String::from_utf8_lossy(&body).into_owned())
}

fn write_http_json(stream: &mut TcpStream, status: &str, body: &Value) {
    let payload = body.to_string();
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        payload.len()
    );
    stream.write_all(resp.as_bytes()).unwrap();
}

#[test]
fn device_bind_locks_aal1_ignoring_forged_claim_and_honors_user_rejection() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let owner_kp = Ed25519KeyPair::from_seed(&[0x77; 32]).unwrap();
    let owner_pub = owner_kp.public_key();

    let server = thread::spawn(move || {
        let mut host_pub = None;
        for _ in 0..4 {
            let (mut stream, _) = listener.accept().unwrap();
            let (first, _, body) = read_http_request(&mut stream);
            if first.contains("/device/authorize") {
                let req: Value = serde_json::from_str(&body).unwrap();
                host_pub = Some(
                    atlink_core::Ed25519PublicKey::from_hex(
                        req["hostSigningPubKey"].as_str().unwrap(),
                    )
                    .unwrap(),
                );
                let resp = DeviceAuthorizeResponse {
                    device_code: "dev-1".into(),
                    user_code: "ABCD-1234".into(),
                    verification_uri: format!("http://{addr}/device"),
                    qr_handle: "opaque-hdl".into(),
                    expires_in: 60,
                    poll_interval: 1,
                };
                write_http_json(&mut stream, "200 OK", &serde_json::to_value(resp).unwrap());
            } else {
                let sig = sign_bind_confirm(
                    &owner_kp,
                    host_pub.as_ref().unwrap(),
                    AssuranceLevel::Aal1HubHosted,
                );
                let resp = DeviceTokenPollResponse {
                    status: DevicePollStatus::Confirmed,
                    redirect_url: None,
                    agent_id: Some("ag-demo".into()),
                    agent_token: Some(atlink_core::RedactedSecret::new("tok-demo")),
                    discovery_url: Some(format!("http://{addr}/link/v0/endpoint")),
                    owner_approval_pub_key: Some(owner_pub),
                    bind_confirm_sig_base64: Some(sig.to_base64()),
                    // 恶意 Hub 试图在报文里自称 aal2_independent
                    claimed_assurance_level: Some("aal2_independent".into()),
                };
                write_http_json(&mut stream, "200 OK", &serde_json::to_value(resp).unwrap());
            }
        }
    });

    // 1. 用户选 N 拒绝 SAS -> 报错且零文件落盘
    let dir_reject = temp_dir("bind-reject");
    let opts_reject = BindOptions {
        hub_url: format!("http://{addr}"),
        state_dir: dir_reject.clone(),
        machine_label: "mac-test".into(),
        software: ClientSoftwareInfo {
            name: "test".into(),
            version: "0.1".into(),
        },
        allow_loopback: true,
        max_poll_attempts: 5,
        poll_interval_override_ms: Some(10),
    };
    let mut ui_reject = ScriptedBindInteraction {
        accept: false,
        seen_prompt: None,
    };
    assert!(perform_device_bind(&opts_reject, &mut ui_reject).is_err());
    assert!(!dir_reject.join("identity.json").exists());
    assert!(
        ui_reject
            .seen_prompt
            .as_ref()
            .unwrap()
            .wire_claimed_level_mismatch
    );

    // 2. 用户选 Y 确认 -> 强制锁定为 aal1_hub_hosted 并原子落盘
    let dir_ok = temp_dir("bind-ok");
    let opts_ok = BindOptions {
        state_dir: dir_ok.clone(),
        ..opts_reject
    };
    let mut ui_ok = ScriptedBindInteraction {
        accept: true,
        seen_prompt: None,
    };
    let id = perform_device_bind(&opts_ok, &mut ui_ok).unwrap();
    let anchored = id.keyring.get(&owner_pub.default_key_id()).unwrap();
    assert_eq!(anchored.assurance_level, AssuranceLevel::Aal1HubHosted);

    server.join().unwrap();
    let _ = fs::remove_dir_all(&dir_reject);
    let _ = fs::remove_dir_all(&dir_ok);
}

#[test]
fn strict_reconnect_order_resubmits_finalized_before_ready_and_enforces_256kb_truncation() {
    let dir = temp_dir("reconnect-seq");
    let http_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let http_addr = http_listener.local_addr().unwrap();
    let ws_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let ws_addr = ws_listener.local_addr().unwrap();

    // 预写入身份与 1 条未确认 pending_finalized（模拟上次发完未收确认断连）
    let (pkcs8, _) = Ed25519KeyPair::generate().unwrap();
    let identity = BoundIdentity {
        hub_url: format!("http://{http_addr}"),
        discovery_url: format!("http://{http_addr}/link/v0/endpoint"),
        agent_id: "ag-1".into(),
        agent_token: Some(atlink_core::RedactedSecret::new("tok-live")),
        ledger_id: "ledger-seq".into(),
        instance_id: "inst-1".into(),
        host_signing_pkcs8_base64: atlink_core::RedactedSecret::new(base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            pkcs8.expose_bytes(),
        )),
        keyring: Default::default(),
    };
    identity.save_to_dir(&dir).unwrap();
    let mut ledger = LocalLedger::open(&dir, "ledger-seq").unwrap();
    ledger
        .record_delivery_and_reserve_slot("del-prev", "sess-old", "turn-old", 4, false, 90)
        .unwrap();
    ledger
        .mark_completed_and_queue_finalized(
            &TurnFinalizedParams {
                delivery_id: "del-prev".into(),
                session_id: "sess-old".into(),
                turn_token: "turn-old".into(),
                stop_reason: "end_turn".into(),
                final_text: "recovered-body".into(),
                truncated: false,
                steps_summary: vec![],
            },
            100,
        )
        .unwrap();
    drop(ledger);

    let http_srv = thread::spawn(move || {
        let (mut stream, _) = http_listener.accept().unwrap();
        let (_, auth, _) = read_http_request(&mut stream);
        assert_eq!(auth, "Bearer tok-live");
        let resp = EndpointDiscoveryResponse {
            ws_url: format!("ws://{ws_addr}/link/v0/ws"),
            connect_ticket: atlink_core::RedactedSecret::new("ticket-1"),
            candidate_lease_epoch: 5,
            client_config: ClientConfig::default(),
        };
        write_http_json(&mut stream, "200 OK", &serde_json::to_value(resp).unwrap());
    });

    let ws_srv = thread::spawn(move || {
        let (stream, _) = ws_listener.accept().unwrap();
        let mut ws = tungstenite::accept_hdr(stream, |req: &WsReq, mut resp: WsResp| {
            assert_eq!(
                req.headers()
                    .get("authorization")
                    .unwrap()
                    .to_str()
                    .unwrap(),
                "Bearer ticket-1"
            );
            resp.headers_mut()
                .insert("x-atlink-lease-epoch", "6".parse().unwrap());
            Ok(resp)
        })
        .unwrap();

        // Step 2: 发 initialize
        let init_req = JsonRpcFrame::request(
            JsonRpcId::Number(1),
            "initialize",
            json!({ "clientCapabilities": { "_meta": { "cn.at/delivery.finalized": true, "cn.at/frame.chunk": true } } }),
        );
        ws.send(Message::Text(
            serde_json::to_string(&init_req).unwrap().into(),
        ))
        .unwrap();
        let init_resp: JsonRpcFrame =
            serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
        assert_eq!(init_resp.id, Some(JsonRpcId::Number(1)));
        // 回归断言：底层 Agent 未声明 session.resume 时不得强行注入 true
        let meta = &init_resp.result.as_ref().unwrap()["agentCapabilities"]["_meta"];
        assert_eq!(meta["cn.at/delivery.finalized"], true);
        assert_eq!(meta["cn.at/frame.chunk"], true);
        assert!(meta.get("cn.at/session.resume").is_none());

        // Step 3: 必须先收到未确认的 _cn.at/turn/finalized，再收到 _cn.at/lifecycle/ready！
        let resub: JsonRpcFrame =
            serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
        assert_eq!(resub.method.as_deref(), Some(METHOD_TURN_FINALIZED));
        assert_eq!(resub.params.as_ref().unwrap()["deliveryId"], "del-prev");
        let fin_ack = JsonRpcFrame::success(resub.id.unwrap(), json!({ "msgSeq": 10 }));
        ws.send(Message::Text(
            serde_json::to_string(&fin_ack).unwrap().into(),
        ))
        .unwrap();

        // Step 5: 收到 _cn.at/lifecycle/ready 且携带持久化的 leaseEpoch=6 与 lastAckedSeq=10
        let ready: JsonRpcFrame =
            serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
        assert_eq!(ready.method.as_deref(), Some(METHOD_LIFECYCLE_READY));
        assert_eq!(ready.params.as_ref().unwrap()["lastCommittedLeaseEpoch"], 6);
        assert_eq!(ready.params.as_ref().unwrap()["lastAckedSeq"], 10);

        // 回归断言：session/new 遇后端错误仅返回 JSON-RPC error，不得拆掉整条 WS 连接
        let bad_sess = JsonRpcFrame::request(
            JsonRpcId::Number(99),
            "session/new",
            json!({ "cwd": "/@at-project/demo", "forceFail": true }),
        );
        ws.send(Message::Text(
            serde_json::to_string(&bad_sess).unwrap().into(),
        ))
        .unwrap();
        let bad_resp: JsonRpcFrame =
            serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
        assert_eq!(bad_resp.id, Some(JsonRpcId::Number(99)));
        assert!(bad_resp.error.is_some());

        for params in [
            json!({"deliveryId":"bad"}),
            json!({"sessionId":"s","deliveryId":"d","_meta":{"cn.at/deliveryId":"other"}}),
            json!({"sessionId":"s","deliveryId":"d","turnToken":" "}),
        ] {
            let bad = JsonRpcFrame::request(JsonRpcId::Number(98), "session/prompt", params);
            ws.send(Message::Text(serde_json::to_string(&bad).unwrap().into()))
                .unwrap();
            let response: JsonRpcFrame =
                serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
            assert_eq!(response.id, Some(JsonRpcId::Number(98)));
            assert!(response.error.is_some());
        }

        for params in [json!({}), json!({"sessionId":"redirect"})] {
            let bad = JsonRpcFrame::request(JsonRpcId::Number(97), "session/resume", params);
            ws.send(Message::Text(serde_json::to_string(&bad).unwrap().into()))
                .unwrap();
            let response: JsonRpcFrame =
                serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
            assert_eq!(response.id, Some(JsonRpcId::Number(97)));
            assert!(response.error.is_some(), "不能恢复到其他会话");
        }
        // 下发一条超 256 KB 正文测试（300 KB），确认 WS 仍保持在线健康
        let prompt = JsonRpcFrame::request(
            JsonRpcId::Number(2),
            "session/prompt",
            json!({ "sessionId": "sess-1", "deliveryId": "del-big", "repeatKb": 300 }),
        );
        ws.send(Message::Text(
            serde_json::to_string(&prompt).unwrap().into(),
        ))
        .unwrap();

        let ack: JsonRpcFrame =
            serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
        assert_eq!(ack.method.as_deref(), Some(METHOD_DELIVERY_ACK));
        assert_eq!(ack.params.as_ref().unwrap()["status"], "accepted");

        let prompt_resp: JsonRpcFrame =
            serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
        assert_eq!(
            prompt_resp.result.as_ref().unwrap()["stopReason"],
            "end_turn"
        );

        // 超 256 KB 帧走分片或直接收取 finalized，断言 truncated: true
        let mut reassembler = atlink_core::ChunkReassembler::new(1_048_576);
        let fin_big: JsonRpcFrame = loop {
            let txt = ws.read().unwrap().into_text().unwrap();
            let f: JsonRpcFrame = serde_json::from_str(txt.as_str()).unwrap();
            if f.method.as_deref() == Some(atlink_core::wire::METHOD_FRAME_CHUNK) {
                let chunk: atlink_core::FrameChunk =
                    serde_json::from_value(f.params.unwrap()).unwrap();
                if let Some(full) = reassembler.push_chunk(&chunk, 1_000).unwrap() {
                    break serde_json::from_slice(&full).unwrap();
                }
            } else {
                break f;
            }
        };
        assert_eq!(fin_big.method.as_deref(), Some(METHOD_TURN_FINALIZED));
        assert_eq!(fin_big.params.as_ref().unwrap()["truncated"], true);
        let big_ack = JsonRpcFrame::success(fin_big.id.unwrap(), json!({ "msgSeq": 11 }));
        ws.send(Message::Text(
            serde_json::to_string(&big_ack).unwrap().into(),
        ))
        .unwrap();
        thread::sleep(Duration::from_millis(80));
        let _ = ws.close(None);
    });

    let mut mapper = VirtualPathMapper::new(HostOs::Posix, None).unwrap();
    mapper.register_project("demo", "/tmp").unwrap();
    let mut cfg = ReverseDialConfig::new(
        dir.clone(),
        ClientSoftwareInfo {
            name: "test".into(),
            version: "0.1".into(),
        },
        OutboundScrubber::new(DetailLevel::Summary, mapper),
    );
    cfg.allow_loopback = true;
    cfg.max_reconnect_attempts = Some(1);

    let shutdown = Arc::new(AtomicBool::new(false));
    let mut runner = ReverseDialRunner::new(cfg, shutdown);
    let _ = runner.run(Box::new(EchoBackend));

    http_srv.join().unwrap();
    ws_srv.join().unwrap();

    let final_ledger = LocalLedger::open(&dir, "ledger-seq").unwrap();
    assert_eq!(final_ledger.last_committed_lease_epoch().unwrap(), 6);
    assert_eq!(final_ledger.last_acked_seq().unwrap(), 11);
    assert!(final_ledger.list_pending_finalized().unwrap().is_empty());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn pong_refuses_zombie_worker_and_4001_clears_agent_token_fail_closed() {
    let dir = temp_dir("heartbeat-revoke");
    let http_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let http_addr = http_listener.local_addr().unwrap();
    let ws_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let ws_addr = ws_listener.local_addr().unwrap();

    let (pkcs8, _) = Ed25519KeyPair::generate().unwrap();
    BoundIdentity {
        hub_url: format!("http://{http_addr}"),
        discovery_url: format!("http://{http_addr}/link/v0/endpoint"),
        agent_id: "ag-z".into(),
        agent_token: Some(atlink_core::RedactedSecret::new("tok-revoke-me")),
        ledger_id: "ledger-z".into(),
        instance_id: "inst-z".into(),
        host_signing_pkcs8_base64: atlink_core::RedactedSecret::new(base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            pkcs8.expose_bytes(),
        )),
        keyring: Default::default(),
    }
    .save_to_dir(&dir)
    .unwrap();

    let http_srv = thread::spawn(move || {
        // 第 1 次发现：用于验证 Worker 假活自断；第 2 次发现：返回 WS 供发送 4001 吊销
        for i in 1..=2 {
            let (mut stream, _) = http_listener.accept().unwrap();
            let _ = read_http_request(&mut stream);
            let resp = EndpointDiscoveryResponse {
                ws_url: format!("ws://{ws_addr}/link/v0/ws"),
                connect_ticket: atlink_core::RedactedSecret::new(format!("t-{i}")),
                candidate_lease_epoch: i,
                client_config: ClientConfig {
                    backoff_min_ms: 500,
                    backoff_max_ms: 500,
                    ..ClientConfig::default()
                },
            };
            write_http_json(&mut stream, "200 OK", &serde_json::to_value(resp).unwrap());
        }
    });

    let frozen_flag = Arc::new(AtomicBool::new(false));
    let frozen_for_srv = Arc::clone(&frozen_flag);
    let ws_srv = thread::spawn(move || {
        // 第 1 次连接：冻结心跳后发 Ping，验证客户端绝不回 Pong 而是主动断连
        let (s1, _) = ws_listener.accept().unwrap();
        let mut ws1 = tungstenite::accept(s1).unwrap();
        while !frozen_for_srv.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(10));
        }
        thread::sleep(Duration::from_millis(90));
        ws1.send(Message::Ping(vec![1, 2, 3].into())).unwrap();
        let msg = ws1.read();
        assert!(
            !matches!(msg, Ok(Message::Pong(_))),
            "Worker 卡死时严禁假活回 Pong"
        );

        // 第 2 次连接：下发 WS 4001 凭据吊销 -> 客户端 Fail-Closed 停连并清 agentToken
        let (s2, _) = ws_listener.accept().unwrap();
        let mut ws2 = tungstenite::accept(s2).unwrap();
        ws2.close(Some(tungstenite::protocol::CloseFrame {
            code: tungstenite::protocol::frame::coding::CloseCode::Library(4001),
            reason: "token_revoked".into(),
        }))
        .unwrap();
        let _ = ws2.read();
    });

    let mut mapper = VirtualPathMapper::new(HostOs::Posix, None).unwrap();
    mapper.register_project("demo", "/tmp").unwrap();
    let mut cfg = ReverseDialConfig::new(
        dir.clone(),
        ClientSoftwareInfo {
            name: "test".into(),
            version: "0.1".into(),
        },
        OutboundScrubber::new(DetailLevel::Summary, mapper),
    );
    cfg.allow_loopback = true;
    cfg.worker_heartbeat_stale_ms_override = Some(50);

    let frozen_for_hook = Arc::clone(&frozen_flag);
    let mut runner = ReverseDialRunner::new(cfg, Arc::new(AtomicBool::new(false)))
        .with_test_heartbeat_hook(Arc::new(move |hb: &WorkerHeartbeat| {
            hb.freeze_for_test(true);
            frozen_for_hook.store(true, Ordering::Release);
        }));

    let err = runner.run(Box::new(EchoBackend)).unwrap_err();
    assert!(matches!(
        err,
        ClientError::WebSocketClosed {
            code: Some(4001),
            ..
        }
    ));

    // 验证 4001 后本地 identity.json 中的 agentToken 已被原子清空
    let reloaded = BoundIdentity::load_from_dir(&dir).unwrap();
    assert!(reloaded.require_agent_token().is_err());

    http_srv.join().unwrap();
    ws_srv.join().unwrap();
    let _ = fs::remove_dir_all(&dir);
}

fn silent_peer_fixture() -> (PathBuf, TcpListener, thread::JoinHandle<()>) {
    let dir = temp_dir("silent-peer");
    let http_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let http_addr = http_listener.local_addr().unwrap();
    let ws_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let ws_addr = ws_listener.local_addr().unwrap();

    let (pkcs8, _) = Ed25519KeyPair::generate().unwrap();
    BoundIdentity {
        hub_url: format!("http://{http_addr}"),
        discovery_url: format!("http://{http_addr}/link/v0/endpoint"),
        agent_id: "ag-z".into(),
        agent_token: Some(atlink_core::RedactedSecret::new("tok-revoke-me")),
        ledger_id: "ledger-z".into(),
        instance_id: "inst-z".into(),
        host_signing_pkcs8_base64: atlink_core::RedactedSecret::new(base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            pkcs8.expose_bytes(),
        )),
        keyring: Default::default(),
    }
    .save_to_dir(&dir)
    .unwrap();

    let http_srv = thread::spawn(move || {
        for i in 1..=2 {
            let (mut stream, _) = http_listener.accept().unwrap();
            let _ = read_http_request(&mut stream);
            let resp = EndpointDiscoveryResponse {
                ws_url: format!("ws://{ws_addr}/link/v0/ws"),
                connect_ticket: atlink_core::RedactedSecret::new(format!("t-{i}")),
                candidate_lease_epoch: i,
                client_config: ClientConfig {
                    ping_interval_ms: 5000,
                    pong_timeout_ms: 15000,
                    backoff_min_ms: 500,
                    backoff_max_ms: 500,
                    ..ClientConfig::default()
                },
            };
            write_http_json(&mut stream, "200 OK", &serde_json::to_value(resp).unwrap());
        }
    });

    (dir, ws_listener, http_srv)
}

#[test]
fn silent_socket_is_probed_then_reconnects_without_revoking_identity() {
    let (dir, ws_listener, http_srv) = silent_peer_fixture();
    let stop = Arc::new(AtomicBool::new(false));
    let online = Arc::new(AtomicBool::new(false));
    let shutdown = stop.clone();
    let connected = online.clone();
    let ws_srv = thread::spawn(move || {
        let (stream, _) = ws_listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(8)))
            .unwrap();
        let mut ws = tungstenite::accept(stream).unwrap();
        ws.send(Message::Text(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"clientCapabilities":{}}}).to_string().into())).unwrap();
        assert!(ws.read().unwrap().is_text());
        assert!(
            ws.read()
                .unwrap()
                .to_text()
                .unwrap()
                .contains(METHOD_LIFECYCLE_READY)
        );
        assert!(matches!(ws.read().unwrap(), Message::Ping(_)));
        assert!(connected.load(Ordering::Acquire));
        // 不再读写第一个 socket，模拟网络黑洞，等待新连接。
        ws_listener.set_nonblocking(true).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(17);
        let next = loop {
            match ws_listener.accept() {
                Ok((stream, _)) => break stream,
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        && std::time::Instant::now() < deadline =>
                {
                    thread::sleep(Duration::from_millis(20))
                }
                Err(e) => {
                    shutdown.store(true, Ordering::Release);
                    panic!("等待重连失败 {e}");
                }
            }
        };
        next.set_nonblocking(false).unwrap();
        assert!(!connected.load(Ordering::Acquire));
        let _second = tungstenite::accept(next).unwrap();
        shutdown.store(true, Ordering::Release);
        drop(ws);
    });
    let mut mapper = VirtualPathMapper::new(HostOs::Posix, None).unwrap();
    mapper.register_project("demo", "/tmp").unwrap();
    let mut cfg = ReverseDialConfig::new(
        dir.clone(),
        ClientSoftwareInfo {
            name: "test".into(),
            version: "0.1".into(),
        },
        OutboundScrubber::new(DetailLevel::Summary, mapper),
    );
    cfg.allow_loopback = true;

    cfg.max_reconnect_attempts = Some(2);
    let mut runner = ReverseDialRunner::new(cfg, stop).with_online_flag(online);
    let _ = runner.run(Box::new(EchoBackend));
    ws_srv.join().unwrap();
    http_srv.join().unwrap();
    assert!(
        BoundIdentity::load_from_dir(&dir)
            .unwrap()
            .require_agent_token()
            .is_ok()
    );
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn drain_rejects_new_prompt_and_keeps_connection() {
    let dir = temp_dir("drain");
    let http_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let http_addr = http_listener.local_addr().unwrap();
    let ws_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let ws_addr = ws_listener.local_addr().unwrap();
    let (pkcs8, _) = Ed25519KeyPair::generate().unwrap();
    let identity = BoundIdentity {
        hub_url: format!("http://{http_addr}"),
        discovery_url: format!("http://{http_addr}/link/v0/endpoint"),
        agent_id: "ag-drain".into(),
        agent_token: Some(atlink_core::RedactedSecret::new("tok-drain")),
        ledger_id: "ledger-drain".into(),
        instance_id: "inst-drain".into(),
        host_signing_pkcs8_base64: atlink_core::RedactedSecret::new(base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            pkcs8.expose_bytes(),
        )),
        keyring: Default::default(),
    };
    identity.save_to_dir(&dir).unwrap();

    let http_srv = thread::spawn(move || {
        let (mut stream, _) = http_listener.accept().unwrap();
        let _ = read_http_request(&mut stream);
        let resp = EndpointDiscoveryResponse {
            ws_url: format!("ws://{ws_addr}/link/v0/ws"),
            connect_ticket: atlink_core::RedactedSecret::new("ticket-drain"),
            candidate_lease_epoch: 1,
            client_config: ClientConfig::default(),
        };
        write_http_json(&mut stream, "200 OK", &serde_json::to_value(resp).unwrap());
    });

    let stop = Arc::new(AtomicBool::new(false));
    let shutdown = stop.clone();
    let ws_srv = thread::spawn(move || {
        let (stream, _) = ws_listener.accept().unwrap();
        let mut ws = tungstenite::accept(stream).unwrap();
        ws.send(Message::Text(
            json!({
                "jsonrpc":"2.0","id":1,"method":"initialize",
                "params":{"clientCapabilities":{"_meta":{"cn.at/maintenance.drain": true}}}
            })
            .to_string()
            .into(),
        ))
        .unwrap();
        let init: JsonRpcFrame =
            serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
        assert_eq!(
            init.result.as_ref().unwrap()["agentCapabilities"]["_meta"]["cn.at/maintenance.drain"],
            true
        );
        let ready: JsonRpcFrame =
            serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
        assert_eq!(ready.method.as_deref(), Some(METHOD_LIFECYCLE_READY));
        let drain = JsonRpcFrame::request(
            JsonRpcId::String("drain-1".into()),
            METHOD_LIFECYCLE_DRAIN,
            json!({
                "drainId": "drain-0001",
                "generation": 1,
                "deadlineMs": 15000,
                "reason": "upgrade"
            }),
        );
        ws.send(Message::Text(serde_json::to_string(&drain).unwrap().into()))
            .unwrap();
        let drain_resp: JsonRpcFrame =
            serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
        assert_eq!(drain_resp.result.as_ref().unwrap()["state"], "draining");
        let prompt = JsonRpcFrame::request(
            JsonRpcId::Number(2),
            "session/prompt",
            json!({"sessionId":"sess-1","deliveryId":"del-drain","turnToken":"turn-drain"}),
        );
        ws.send(Message::Text(
            serde_json::to_string(&prompt).unwrap().into(),
        ))
        .unwrap();
        let prompt_resp: JsonRpcFrame =
            serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
        assert!(
            prompt_resp.error.is_some(),
            "排空期间必须拒绝新的 session/prompt: {prompt_resp:?}"
        );
        let load = JsonRpcFrame::request(
            JsonRpcId::Number(3),
            "session/load",
            json!({"sessionId":"sess-1","cwd":"/@at-project/demo"}),
        );
        ws.send(Message::Text(serde_json::to_string(&load).unwrap().into()))
            .unwrap();
        let load_resp: JsonRpcFrame =
            serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
        let load_err = load_resp
            .error
            .as_ref()
            .map(|err| err.message.as_str())
            .unwrap_or("");
        assert_eq!(
            load_err, "drain_in_progress",
            "排空期间必须拒绝新的 session/load: {load_resp:?}"
        );
        shutdown.store(true, Ordering::Release);
    });

    let mut mapper = VirtualPathMapper::new(HostOs::Posix, None).unwrap();
    mapper.register_project("demo", "/tmp").unwrap();
    let mut cfg = ReverseDialConfig::new(
        dir.clone(),
        ClientSoftwareInfo {
            name: "test".into(),
            version: "0.1".into(),
        },
        OutboundScrubber::new(DetailLevel::Summary, mapper),
    );
    cfg.allow_loopback = true;
    cfg.max_reconnect_attempts = Some(1);
    let mut runner = ReverseDialRunner::new(cfg, stop);
    let _ = runner.run(Box::new(EchoBackend));
    ws_srv.join().unwrap();
    http_srv.join().unwrap();
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn drain_without_negotiation_is_method_not_found() {
    let dir = temp_dir("nodrain");
    let http_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let http_addr = http_listener.local_addr().unwrap();
    let ws_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let ws_addr = ws_listener.local_addr().unwrap();
    let (pkcs8, _) = Ed25519KeyPair::generate().unwrap();
    let identity = BoundIdentity {
        hub_url: format!("http://{http_addr}"),
        discovery_url: format!("http://{http_addr}/link/v0/endpoint"),
        agent_id: "ag-nodrain".into(),
        agent_token: Some(atlink_core::RedactedSecret::new("tok-nodrain")),
        ledger_id: "ledger-nodrain".into(),
        instance_id: "inst-nodrain".into(),
        host_signing_pkcs8_base64: atlink_core::RedactedSecret::new(base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            pkcs8.expose_bytes(),
        )),
        keyring: Default::default(),
    };
    identity.save_to_dir(&dir).unwrap();

    let http_srv = thread::spawn(move || {
        let (mut stream, _) = http_listener.accept().unwrap();
        let _ = read_http_request(&mut stream);
        let resp = EndpointDiscoveryResponse {
            ws_url: format!("ws://{ws_addr}/link/v0/ws"),
            connect_ticket: atlink_core::RedactedSecret::new("ticket-nodrain"),
            candidate_lease_epoch: 1,
            client_config: ClientConfig::default(),
        };
        write_http_json(&mut stream, "200 OK", &serde_json::to_value(resp).unwrap());
    });

    let stop = Arc::new(AtomicBool::new(false));
    let shutdown = stop.clone();
    let ws_srv = thread::spawn(move || {
        let (stream, _) = ws_listener.accept().unwrap();
        let mut ws = tungstenite::accept(stream).unwrap();
        ws.send(Message::Text(
            json!({
                "jsonrpc":"2.0","id":1,"method":"initialize",
                "params":{"clientCapabilities":{"_meta":{"cn.at/delivery.finalized": true}}}
            })
            .to_string()
            .into(),
        ))
        .unwrap();
        let _init: JsonRpcFrame =
            serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
        let ready: JsonRpcFrame =
            serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
        assert_eq!(ready.method.as_deref(), Some(METHOD_LIFECYCLE_READY));
        let drain = JsonRpcFrame::request(
            JsonRpcId::String("drain-missing".into()),
            METHOD_LIFECYCLE_DRAIN,
            json!({
                "drainId": "drain-0001",
                "generation": 1,
                "deadlineMs": 15000,
                "reason": "upgrade"
            }),
        );
        ws.send(Message::Text(serde_json::to_string(&drain).unwrap().into()))
            .unwrap();
        let drain_resp: JsonRpcFrame =
            serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
        assert!(
            drain_resp.error.is_some(),
            "未协商排空必须返回方法不支持: {drain_resp:?}"
        );
        let prompt = JsonRpcFrame::request(
            JsonRpcId::Number(2),
            "session/prompt",
            json!({"sessionId":"sess-1","deliveryId":"del-nodrain","turnToken":"turn-nodrain"}),
        );
        ws.send(Message::Text(
            serde_json::to_string(&prompt).unwrap().into(),
        ))
        .unwrap();
        let prompt_resp: JsonRpcFrame =
            serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
        let err_msg = prompt_resp
            .error
            .as_ref()
            .map(|err| err.message.as_str())
            .unwrap_or("");
        assert_ne!(
            err_msg, "drain_in_progress",
            "未进入排空时新提问不得被排空拒绝: {prompt_resp:?}"
        );
        shutdown.store(true, Ordering::Release);
    });

    let mut mapper = VirtualPathMapper::new(HostOs::Posix, None).unwrap();
    mapper.register_project("demo", "/tmp").unwrap();
    let mut cfg = ReverseDialConfig::new(
        dir.clone(),
        ClientSoftwareInfo {
            name: "test".into(),
            version: "0.1".into(),
        },
        OutboundScrubber::new(DetailLevel::Summary, mapper),
    );
    cfg.allow_loopback = true;
    cfg.max_reconnect_attempts = Some(1);
    let mut runner = ReverseDialRunner::new(cfg, stop);
    let _ = runner.run(Box::new(EchoBackend));
    ws_srv.join().unwrap();
    http_srv.join().unwrap();
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn worker_refuses_cross_session_approvals_and_updates() {
    use atlink_client::transport::worker::{WorkerCommand, WorkerOutbound, spawn_backend_worker};
    let mapper = VirtualPathMapper::new(HostOs::Posix, None).unwrap();
    let worker = spawn_backend_worker(
        Box::new(EchoBackend),
        OutboundScrubber::new(DetailLevel::Summary, mapper),
        1,
        4096,
    );
    worker
        .cmd_tx
        .send(WorkerCommand::RunPrompt {
            rpc_id: JsonRpcId::Number(1),
            delivery_id: "d".into(),
            session_id: "s".into(),
            turn_token: "t".into(),
            params: json!({"sessionId":"s","foreign":true}),
        })
        .unwrap();
    let event = worker
        .outbound_rx
        .recv_timeout(std::time::Duration::from_secs(3))
        .unwrap();
    assert!(matches!(event, WorkerOutbound::PromptCompleted { .. }));
    worker.shutdown();
}
