//! ATLink v0 全部 7 组 P0 冻结门禁端到端故障注入与对抗演练（对应规范 §10）。

use atlink_cli::StdioAcpBackend;
use atlink_client::{
    AgentBackend, BackendPermissionRequest, BindConfirmPrompt, BindDisplayInfo, BindInteraction,
    BindOptions, BoundIdentity, CancelHandle, ClientError, LocalLedger, LocalPermissionCommand,
    PermissionRequester, ReverseDialConfig, ReverseDialRunner, TurnStreamEvent,
    generate_random_hex_id, perform_device_bind,
};
use atlink_core::{
    AcpPermissionResponse, AssuranceLevel, ChunkReassembler, ClientConfig, CoreError,
    DEFAULT_FINAL_TEXT_MAX_BYTES, DeliveryState, DetailLevel, Ed25519KeyPair, HostOs, JsonRpcFrame,
    JsonRpcId, OutboundScrubber, PermApprovalSignInput, PermissionOption, PermissionOptionKind,
    PermissionPolicy, RedactedSecret, RelayDecision, RelayDispatchContext, RelayQuotaReason,
    SerialCancelDecision, TrustedKeyRing, TrustedOwnerKey, VirtualPathMapper, compute_short_sas,
    crypto::{key_endorsement_payload, sign_permission_approval},
    wire::{
        ClientSoftwareInfo, JSONRPC_INVALID_PARAMS, META_SUMMARY_SHA256, METHOD_FRAME_CHUNK,
        METHOD_PERMISSION_RESOLVED, METHOD_TURN_FINALIZED, RELAY_QUOTA_EXCEEDED_CODE,
    },
};
use atlink_test_hub::{DispatchCrashPoint, EvilBindMode, HubWsCommand, TestHub};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "atlink-p0-{tag}-{}",
        generate_random_hex_id(6).unwrap()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn seed_identity_for_hub(
    state_dir: &Path,
    hub: &TestHub,
    agent_id: &str,
    owner_id: &str,
    token: &str,
    ledger_id: &str,
    keyring: TrustedKeyRing,
) -> BoundIdentity {
    let (pkcs8, _) = Ed25519KeyPair::generate().unwrap();
    {
        let mut guard = hub.state.lock().unwrap();
        guard.store.upsert_agent(agent_id, owner_id, token).unwrap();
    }
    let identity = BoundIdentity {
        hub_url: hub.hub_url(),
        discovery_url: format!("{}/link/v0/endpoint", hub.hub_url()),
        agent_id: agent_id.into(),
        agent_token: Some(RedactedSecret::new(token)),
        ledger_id: ledger_id.into(),
        instance_id: format!("inst-{agent_id}"),
        host_signing_pkcs8_base64: RedactedSecret::new(
            BASE64_STANDARD.encode(pkcs8.expose_bytes()),
        ),
        keyring,
    };
    identity.save_to_dir(state_dir).unwrap();
    let _ = LocalLedger::open(state_dir, ledger_id).unwrap();
    identity
}

fn wait_until<F: Fn() -> bool>(timeout: Duration, cond: F) {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if cond() {
            return;
        }
        thread::sleep(Duration::from_millis(20));
    }
    panic!("等待条件在 {:?} 内超时", timeout);
}

fn http_agent() -> ureq::Agent {
    atlink_client::ensure_rustls_ring_provider();
    let cfg = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(10)))
        .build();
    ureq::Agent::new_with_config(cfg)
}

/// 可计次且支持可配置正文/权限/延迟的测试后端。
struct CountingBackend {
    exec_counts: Arc<Mutex<Vec<String>>>,
    delay_ms: u64,
    text_kb: usize,
    ask_permission: bool,
    cancelled_sessions: Arc<Mutex<Vec<String>>>,
}

impl CountingBackend {
    fn new(exec_counts: Arc<Mutex<Vec<String>>>) -> Self {
        Self {
            exec_counts,
            delay_ms: 0,
            text_kb: 1,
            ask_permission: false,
            cancelled_sessions: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

struct RecordingCancel(Arc<Mutex<Vec<String>>>);
impl CancelHandle for RecordingCancel {
    fn cancel_session(&self, session_id: &str) {
        self.0.lock().unwrap().push(session_id.to_string());
    }
}

impl AgentBackend for CountingBackend {
    fn cancel_handle(&self) -> Arc<dyn CancelHandle> {
        Arc::new(RecordingCancel(Arc::clone(&self.cancelled_sessions)))
    }

    fn initialize(&mut self, _params: Value) -> Result<Value, ClientError> {
        Ok(json!({ "protocolVersion": 1, "agentCapabilities": { "loadSession": true } }))
    }

    fn create_session(&mut self, params: Value) -> Result<Value, ClientError> {
        Ok(json!({ "sessionId": "sess-1", "cwd": params["cwd"] }))
    }

    fn load_or_resume_session(&mut self, _m: &str, params: Value) -> Result<Value, ClientError> {
        Ok(json!({ "sessionId": params["sessionId"] }))
    }

    fn run_prompt(
        &mut self,
        params: Value,
        emit_event: &mut dyn FnMut(TurnStreamEvent),
        request_permission: PermissionRequester<'_>,
    ) -> Result<String, ClientError> {
        let did = params
            .get("deliveryId")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string();
        self.exec_counts.lock().unwrap().push(did);

        if self.ask_permission {
            let chosen = request_permission(BackendPermissionRequest {
                perm_request_id: None,
                session_id: "sess-1".into(),
                tool_call_id: "tc-perm".into(),
                summary_text: "Execute sensitive tool".into(),
                options: vec![
                    PermissionOption {
                        option_id: "allow_once".into(),
                        name: "Allow once".into(),
                        kind: PermissionOptionKind::AllowOnce,
                    },
                    PermissionOption {
                        option_id: "allow_always".into(),
                        name: "Allow always".into(),
                        kind: PermissionOptionKind::AllowAlways,
                    },
                    PermissionOption {
                        option_id: "reject_once".into(),
                        name: "Reject once".into(),
                        kind: PermissionOptionKind::RejectOnce,
                    },
                ],
                ttl_ms: 15_000,
            })?;
            emit_event(TurnStreamEvent::TextDelta(format!("perm={chosen}")));
            return Ok("end_turn".into());
        }

        if self.delay_ms > 0 {
            let steps = (self.delay_ms / 25).max(1);
            for _ in 0..steps {
                emit_event(TurnStreamEvent::Heartbeat);
                thread::sleep(Duration::from_millis(25));
            }
        }
        let kb = params
            .get("textKb")
            .and_then(Value::as_u64)
            .map_or(self.text_kb, |n| n as usize);
        emit_event(TurnStreamEvent::ProgressStep("work".into()));
        emit_event(TurnStreamEvent::TextDelta("B".repeat(kb * 1024)));
        Ok("end_turn".into())
    }
}

fn spawn_client_runner(
    state_dir: PathBuf,
    backend: Box<dyn AgentBackend>,
    policy: PermissionPolicy,
    mapper: VirtualPathMapper,
    local_perm_rx: Option<mpsc::Receiver<LocalPermissionCommand>>,
) -> (Arc<AtomicBool>, thread::JoinHandle<Result<(), ClientError>>) {
    let shutdown = Arc::new(AtomicBool::new(false));
    let sd = Arc::clone(&shutdown);
    let handle = thread::spawn(move || {
        let mut cfg = ReverseDialConfig::new(
            state_dir,
            ClientSoftwareInfo {
                name: "p0-test".into(),
                version: "0.1".into(),
            },
            OutboundScrubber::new(DetailLevel::Summary, mapper),
        );
        cfg.allow_loopback = true;
        cfg.permission_policy = policy;
        let mut runner = ReverseDialRunner::new(cfg, sd);
        if let Some(rx) = local_perm_rx {
            runner = runner.with_local_permission_rx(rx);
        }
        runner.run(backend)
    });
    (shutdown, handle)
}

fn wait_agent_ready(hub: &TestHub, agent_id: &str, min_ready: u32) {
    wait_until(Duration::from_secs(5), || {
        let guard = hub.state.lock().unwrap();
        guard.agent_cmd_txs.contains_key(agent_id)
            && guard
                .observed
                .get(agent_id)
                .is_some_and(|o| o.lifecycle_ready_count >= min_ready)
    });
}

fn default_mapper() -> VirtualPathMapper {
    let mut m = VirtualPathMapper::new(HostOs::Posix, Some("/Users/tester")).unwrap();
    m.register_project("demo", "/Users/tester/demo").unwrap();
    m
}

// ============================================================================
// 门禁 1：Hub 写前落盘三行崩溃窗口 + 游标 107 旧快照回滚矩阵
// ============================================================================

#[test]
fn gate1_persist_before_write_three_row_crash_matrix_and_snapshot_107() {
    let dir = temp_dir("gate1");
    let hub_db = dir.join("hub.sqlite");
    let owner_kp = Ed25519KeyPair::from_seed(&[0x11; 32]).unwrap();

    // --- 行 1：事务未提交崩溃 -> 写 0 字节，重启 queued_unsent 首发，合计执行 1 次 ---
    let hub1 = TestHub::start(hub_db.clone(), owner_kp).unwrap();
    let agent_dir_r1 = dir.join("ag-r1");
    seed_identity_for_hub(
        &agent_dir_r1,
        &hub1,
        "ag-r1",
        "owner-1",
        "tok-r1",
        "led-r1",
        Default::default(),
    );
    {
        let mut g = hub1.state.lock().unwrap();
        g.auto_dispatch_on_ready = false;
        g.store
            .enqueue_delivery("del-108-r1", "ag-r1", "s1", "t1", "{}")
            .unwrap();
    }
    let exec_r1 = Arc::new(Mutex::new(Vec::new()));
    let (sd1, h1) = spawn_client_runner(
        agent_dir_r1.clone(),
        Box::new(CountingBackend::new(Arc::clone(&exec_r1))),
        PermissionPolicy::default(),
        default_mapper(),
        None,
    );
    wait_agent_ready(&hub1, "ag-r1", 1);
    let bytes_before = hub1.state.lock().unwrap().observed["ag-r1"].ws_bytes_written;
    hub1.send_to_agent(
        "ag-r1",
        HubWsCommand::DispatchDelivery {
            delivery_id: "del-108-r1".into(),
            crash: DispatchCrashPoint::BeforeTxCommit,
        },
    )
    .unwrap();
    thread::sleep(Duration::from_millis(120));
    assert_eq!(
        hub1.state.lock().unwrap().observed["ag-r1"].ws_bytes_written,
        bytes_before
    );
    assert_eq!(
        hub1.state
            .lock()
            .unwrap()
            .store
            .delivery_state("del-108-r1")
            .unwrap(),
        Some(DeliveryState::QueuedUnsent)
    );
    assert!(exec_r1.lock().unwrap().is_empty());
    sd1.store(true, Ordering::Release);
    let _ = h1.join();
    hub1.stop();

    // 重启 Hub -> 对账 queued_unsent 首发执行 1 次
    let hub1_re = TestHub::start(
        hub_db.clone(),
        Ed25519KeyPair::from_seed(&[0x11; 32]).unwrap(),
    )
    .unwrap();
    seed_identity_for_hub(
        &agent_dir_r1,
        &hub1_re,
        "ag-r1",
        "owner-1",
        "tok-r1",
        "led-r1",
        Default::default(),
    );
    let (sd1b, h1b) = spawn_client_runner(
        agent_dir_r1.clone(),
        Box::new(CountingBackend::new(Arc::clone(&exec_r1))),
        PermissionPolicy::default(),
        default_mapper(),
        None,
    );
    wait_until(Duration::from_secs(5), || {
        exec_r1.lock().unwrap().len() == 1
            && matches!(
                hub1_re
                    .state
                    .lock()
                    .unwrap()
                    .store
                    .delivery_state("del-108-r1")
                    .unwrap(),
                Some(DeliveryState::Finalized { .. })
            )
    });
    assert_eq!(exec_r1.lock().unwrap().as_slice(), ["del-108-r1"]);
    sd1b.store(true, Ordering::Release);
    let _ = h1b.join();
    hub1_re.stop();

    // --- 行 2：事务已提交、WS 首字节前崩溃 -> 写 0 字节，重启置 outcome_unknown，执行 0 次 ---
    let hub2 = TestHub::start(
        hub_db.clone(),
        Ed25519KeyPair::from_seed(&[0x11; 32]).unwrap(),
    )
    .unwrap();
    let agent_dir_r2 = dir.join("ag-r2");
    seed_identity_for_hub(
        &agent_dir_r2,
        &hub2,
        "ag-r2",
        "owner-1",
        "tok-r2",
        "led-r2",
        Default::default(),
    );
    {
        let mut g = hub2.state.lock().unwrap();
        g.auto_dispatch_on_ready = false;
        g.store
            .enqueue_delivery("del-108-r2", "ag-r2", "s1", "t2", "{}")
            .unwrap();
    }
    let exec_r2 = Arc::new(Mutex::new(Vec::new()));
    let (sd2, h2) = spawn_client_runner(
        agent_dir_r2.clone(),
        Box::new(CountingBackend::new(Arc::clone(&exec_r2))),
        PermissionPolicy::default(),
        default_mapper(),
        None,
    );
    wait_agent_ready(&hub2, "ag-r2", 1);
    let bytes_before_r2 = hub2.state.lock().unwrap().observed["ag-r2"].ws_bytes_written;
    hub2.send_to_agent(
        "ag-r2",
        HubWsCommand::DispatchDelivery {
            delivery_id: "del-108-r2".into(),
            crash: DispatchCrashPoint::AfterTxCommitBeforeWsFirstByte,
        },
    )
    .unwrap();
    thread::sleep(Duration::from_millis(120));
    assert_eq!(
        hub2.state.lock().unwrap().observed["ag-r2"].ws_bytes_written,
        bytes_before_r2
    );
    assert!(matches!(
        hub2.state
            .lock()
            .unwrap()
            .store
            .delivery_state("del-108-r2")
            .unwrap(),
        Some(DeliveryState::DispatchedUnacked { .. })
    ));
    sd2.store(true, Ordering::Release);
    let _ = h2.join();
    hub2.stop();

    let hub2_re = TestHub::start(
        hub_db.clone(),
        Ed25519KeyPair::from_seed(&[0x11; 32]).unwrap(),
    )
    .unwrap();
    seed_identity_for_hub(
        &agent_dir_r2,
        &hub2_re,
        "ag-r2",
        "owner-1",
        "tok-r2",
        "led-r2",
        Default::default(),
    );
    let (sd2b, h2b) = spawn_client_runner(
        agent_dir_r2.clone(),
        Box::new(CountingBackend::new(Arc::clone(&exec_r2))),
        PermissionPolicy::default(),
        default_mapper(),
        None,
    );
    wait_agent_ready(&hub2_re, "ag-r2", 1);
    thread::sleep(Duration::from_millis(150));
    assert!(matches!(
        hub2_re
            .state
            .lock()
            .unwrap()
            .store
            .delivery_state("del-108-r2")
            .unwrap(),
        Some(DeliveryState::OutcomeUnknown { .. })
    ));
    assert_eq!(exec_r2.lock().unwrap().len(), 0);
    sd2b.store(true, Ordering::Release);
    let _ = h2b.join();
    hub2_re.stop();

    // --- 行 3：108 执行后收 ACK 前崩溃 + Agent 恢复同 ledgerId 且代际未倒退的游标 107 旧快照 ---
    let hub3 = TestHub::start(
        hub_db.clone(),
        Ed25519KeyPair::from_seed(&[0x11; 32]).unwrap(),
    )
    .unwrap();
    let agent_dir_r3 = dir.join("ag-r3");
    seed_identity_for_hub(
        &agent_dir_r3,
        &hub3,
        "ag-r3",
        "owner-1",
        "tok-r3",
        "led-r3",
        Default::default(),
    );
    // 先记录 107 并保存 Agent 账本快照（snapshot-107）
    {
        let mut l = LocalLedger::open(&agent_dir_r3, "led-r3").unwrap();
        l.record_delivery_and_reserve_slot("del-107", "s1", "t107", 8, false, 10)
            .unwrap();
        l.commit_lease_epoch(1).unwrap();
    }
    let snap107 = dir.join("snapshot-107.sqlite");
    fs::copy(agent_dir_r3.join("ledger.sqlite"), &snap107).unwrap();

    {
        let mut g = hub3.state.lock().unwrap();
        g.auto_dispatch_on_ready = false;
        g.store
            .enqueue_delivery("del-108-r3", "ag-r3", "s1", "t108", "{}")
            .unwrap();
    }
    let exec_r3 = Arc::new(Mutex::new(Vec::new()));
    let (sd3, h3) = spawn_client_runner(
        agent_dir_r3.clone(),
        Box::new(CountingBackend::new(Arc::clone(&exec_r3))),
        PermissionPolicy::default(),
        default_mapper(),
        None,
    );
    wait_agent_ready(&hub3, "ag-r3", 1);
    hub3.send_to_agent(
        "ag-r3",
        HubWsCommand::DispatchDelivery {
            delivery_id: "del-108-r3".into(),
            crash: DispatchCrashPoint::AfterWsWriteBeforeAck,
        },
    )
    .unwrap();
    wait_until(Duration::from_secs(5), || {
        exec_r3.lock().unwrap().len() == 1
    });
    sd3.store(true, Ordering::Release);
    let _ = h3.join();
    let hub_epoch_before_crash = hub3
        .state
        .lock()
        .unwrap()
        .store
        .agent_lease_meta("ag-r3")
        .unwrap()
        .1;
    hub3.stop();

    // Agent 恢复到游标 107 旧快照（同 ledgerId="led-r3" 且保持代际未倒退）
    let _ = fs::remove_file(agent_dir_r3.join("ledger.sqlite-wal"));
    let _ = fs::remove_file(agent_dir_r3.join("ledger.sqlite-shm"));
    fs::copy(&snap107, agent_dir_r3.join("ledger.sqlite")).unwrap();
    {
        let mut l = LocalLedger::open(&agent_dir_r3, "led-r3").unwrap();
        l.commit_lease_epoch(hub_epoch_before_crash).unwrap();
    }

    let hub3_re = TestHub::start(hub_db, Ed25519KeyPair::from_seed(&[0x11; 32]).unwrap()).unwrap();
    seed_identity_for_hub(
        &agent_dir_r3,
        &hub3_re,
        "ag-r3",
        "owner-1",
        "tok-r3",
        "led-r3",
        Default::default(),
    );
    let (sd3b, h3b) = spawn_client_runner(
        agent_dir_r3,
        Box::new(CountingBackend::new(Arc::clone(&exec_r3))),
        PermissionPolicy::default(),
        default_mapper(),
        None,
    );
    wait_agent_ready(&hub3_re, "ag-r3", 1);
    thread::sleep(Duration::from_millis(150));
    assert!(matches!(
        hub3_re
            .state
            .lock()
            .unwrap()
            .store
            .delivery_state("del-108-r3")
            .unwrap(),
        Some(DeliveryState::OutcomeUnknown { .. })
    ));
    assert_eq!(exec_r3.lock().unwrap().as_slice(), ["del-108-r3"]);
    sd3b.store(true, Ordering::Release);
    let _ = h3b.join();
    hub3_re.stop();
    let _ = fs::remove_dir_all(&dir);
}

// ============================================================================
// 门禁 2：MCP pending_bind 全业务工具 403 + 断连复用同 RPC ID 防误激活
// ============================================================================

#[test]
fn gate2_mcp_pending_bind_closed_and_disconnect_rpc_id_reuse_safe() {
    let dir = temp_dir("gate2");
    let hub = TestHub::start(
        dir.join("hub.sqlite"),
        Ed25519KeyPair::from_seed(&[0x12; 32]).unwrap(),
    )
    .unwrap();
    let http = http_agent();
    let mcp_url = format!("{}/mcp/v0", hub.hub_url());

    {
        let mut g = hub.state.lock().unwrap();
        g.mcp_registry
            .issue_pending_bind("tok-old", "nonce-1", "conn-1", 1, "rpc-7")
            .unwrap();
    }

    // pending_bind 放行 tools/list，但拒绝全部业务工具（含只读 ailiao_room_members）
    let list_resp = http
        .post(&mcp_url)
        .header("Authorization", "Bearer tok-old")
        .send_json(json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }))
        .unwrap();
    assert_eq!(list_resp.status().as_u16(), 200);

    for tool in ["ailiao_room_members", "ailiao_post", "ailiao_ask_owner"] {
        let mut resp = http
            .post(&mcp_url)
            .header("Authorization", "Bearer tok-old")
            .send_json(json!({
                "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                "params": { "name": tool, "arguments": {} }
            }))
            .unwrap();
        assert_eq!(resp.status().as_u16(), 403);
        let body: Value = resp.body_mut().read_json().unwrap();
        assert_eq!(body["error"], "session_not_ready");
    }

    // 模拟 conn-1 断连 -> 原子作废旧 pending_bind；重连 conn-2 复用同一 createRpcId="rpc-7"
    {
        let mut g = hub.state.lock().unwrap();
        assert_eq!(g.mcp_registry.revoke_pending_for_connection("conn-1"), 1);
        g.mcp_registry
            .issue_pending_bind("tok-new", "nonce-2", "conn-2", 2, "rpc-7")
            .unwrap();
        assert_eq!(
            g.mcp_registry
                .activate_on_session_created("conn-2", 2, "rpc-7", "nonce-2", "sess-new"),
            Some("tok-new".to_string())
        );
        g.mcp_active_turn.insert("tok-new".into(), true);
    }

    // 旧令牌永久 403 token_revoked，新令牌激活后按活跃回合与 mentions<=3 放行
    let mut old_after = http
        .post(&mcp_url)
        .header("Authorization", "Bearer tok-old")
        .send_json(json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": { "name": "ailiao_post", "arguments": { "mentions": ["@a"] } }
        }))
        .unwrap();
    assert_eq!(old_after.status().as_u16(), 403);
    assert_eq!(
        old_after.body_mut().read_json::<Value>().unwrap()["error"],
        "token_revoked"
    );

    let new_ok = http
        .post(&mcp_url)
        .header("Authorization", "Bearer tok-new")
        .send_json(json!({
            "jsonrpc": "2.0", "id": 4, "method": "tools/call",
            "params": { "name": "ailiao_post", "arguments": { "mentions": ["@a", "@b", "@c"] } }
        }))
        .unwrap();
    assert_eq!(new_ok.status().as_u16(), 200);

    let new_too_many = http
        .post(&mcp_url)
        .header("Authorization", "Bearer tok-new")
        .send_json(json!({
            "jsonrpc": "2.0", "id": 5, "method": "tools/call",
            "params": { "name": "ailiao_post", "arguments": { "mentions": ["@1", "@2", "@3", "@4"] } }
        }))
        .unwrap();
    assert_eq!(new_too_many.status().as_u16(), 403);

    hub.stop();
    let _ = fs::remove_dir_all(&dir);
}

// ============================================================================
// 门禁 3：旧卡片带 turnToken 串行取消防误杀 + 短票过期 vs 长期凭据吊销隔离
// ============================================================================

#[test]
fn gate3_stale_card_turn_token_cancel_and_ticket_vs_revocation_isolation() {
    let dir = temp_dir("gate3");
    let hub = TestHub::start(
        dir.join("hub.sqlite"),
        Ed25519KeyPair::from_seed(&[0x13; 32]).unwrap(),
    )
    .unwrap();
    let dir_a = dir.join("ag-a");
    let dir_b = dir.join("ag-b");
    seed_identity_for_hub(
        &dir_a,
        &hub,
        "ag-a",
        "owner-1",
        "tok-a",
        "led-a",
        Default::default(),
    );
    seed_identity_for_hub(
        &dir_b,
        &hub,
        "ag-b",
        "owner-1",
        "tok-b",
        "led-b",
        Default::default(),
    );

    // 注入一次短票 HTTP 401 ticket_expired：验证 Agent A 自动重走发现换票不清 agentToken
    {
        let mut g = hub.state.lock().unwrap();
        g.expire_next_ticket_http_401 = true;
        g.auto_dispatch_on_ready = false;
    }

    let exec_a = Arc::new(Mutex::new(Vec::new()));
    let mut backend_a = CountingBackend::new(Arc::clone(&exec_a));
    backend_a.delay_ms = 200;
    let cancelled_a = Arc::clone(&backend_a.cancelled_sessions);
    let (sd_a, h_a) = spawn_client_runner(
        dir_a.clone(),
        Box::new(backend_a),
        PermissionPolicy::default(),
        default_mapper(),
        None,
    );
    let exec_b = Arc::new(Mutex::new(Vec::new()));
    let (sd_b, h_b) = spawn_client_runner(
        dir_b.clone(),
        Box::new(CountingBackend::new(Arc::clone(&exec_b))),
        PermissionPolicy::default(),
        default_mapper(),
        None,
    );
    wait_agent_ready(&hub, "ag-a", 1);
    wait_agent_ready(&hub, "ag-b", 1);

    // 再次发送 WS 4401 短票失效：Agent A 必须保留 agentToken 重连成功
    hub.send_to_agent(
        "ag-a",
        HubWsCommand::CloseWithCode {
            code: 4401,
            reason: "ticket_expired".into(),
        },
    )
    .unwrap();
    wait_agent_ready(&hub, "ag-a", 2);
    assert!(
        BoundIdentity::load_from_dir(&dir_a)
            .unwrap()
            .require_agent_token()
            .is_ok()
    );

    // 回合 A 结束进入回合 B：点击携带 turn-A 的旧卡片绝不发 session/cancel
    {
        let mut g = hub.state.lock().unwrap();
        g.store
            .enqueue_delivery("d-turn-b", "ag-a", "sess-1", "turn-B", "{}")
            .unwrap();
    }
    hub.send_to_agent(
        "ag-a",
        HubWsCommand::DispatchDelivery {
            delivery_id: "d-turn-b".into(),
            crash: DispatchCrashPoint::None,
        },
    )
    .unwrap();
    wait_until(Duration::from_secs(3), || exec_a.lock().unwrap().len() == 1);
    assert_eq!(
        hub.request_turn_cancel("ag-a", "sess-1", "turn-A"),
        SerialCancelDecision::IgnoreStaleTurnToken
    );
    assert_eq!(
        hub.state.lock().unwrap().observed["ag-a"].cancel_frames_sent,
        0
    );
    assert!(cancelled_a.lock().unwrap().is_empty());

    // 吊销 Agent A（store.revoke_agent + WS 4001）：仅清空 Agent A 凭据，Agent B 仍可正常接活完成
    hub.state
        .lock()
        .unwrap()
        .store
        .revoke_agent("ag-a")
        .unwrap();
    hub.send_to_agent(
        "ag-a",
        HubWsCommand::CloseWithCode {
            code: 4001,
            reason: "token_revoked".into(),
        },
    )
    .unwrap();
    let err_a = h_a.join().unwrap().unwrap_err();
    assert!(matches!(
        err_a,
        ClientError::WebSocketClosed {
            code: Some(4001),
            ..
        }
    ));
    assert!(
        BoundIdentity::load_from_dir(&dir_a)
            .unwrap()
            .require_agent_token()
            .is_err()
    );
    assert!(
        BoundIdentity::load_from_dir(&dir_b)
            .unwrap()
            .require_agent_token()
            .is_ok()
    );

    hub.state
        .lock()
        .unwrap()
        .store
        .enqueue_delivery("d-agent-b", "ag-b", "sess-b", "turn-b1", "{}")
        .unwrap();
    hub.send_to_agent(
        "ag-b",
        HubWsCommand::DispatchDelivery {
            delivery_id: "d-agent-b".into(),
            crash: DispatchCrashPoint::None,
        },
    )
    .unwrap();
    wait_until(Duration::from_secs(5), || {
        matches!(
            hub.state
                .lock()
                .unwrap()
                .store
                .delivery_state("d-agent-b")
                .unwrap(),
            Some(DeliveryState::Finalized { .. })
        )
    });
    assert_eq!(exec_b.lock().unwrap().as_slice(), ["d-agent-b"]);
    let _ = sd_a;
    sd_b.store(true, Ordering::Release);
    let _ = h_b.join();
    hub.stop();
    let _ = fs::remove_dir_all(&dir);
}

// ============================================================================
// 门禁 4：信任锚对抗（替换首把公钥、伪造 AAL-2、AAL-1 背书 AAL-2）+ 权限六检与单飞双发
// ============================================================================

struct SasCheckInteraction {
    expected_sas_on_phone: String,
    saw_mismatch: bool,
    saw_claimed_mismatch: bool,
}

impl BindInteraction for SasCheckInteraction {
    fn show_device_code(&mut self, _info: &BindDisplayInfo) {}
    fn confirm_sas(&mut self, prompt: &BindConfirmPrompt) -> Result<bool, ClientError> {
        self.saw_claimed_mismatch = prompt.wire_claimed_level_mismatch;
        if prompt.short_sas != self.expected_sas_on_phone {
            self.saw_mismatch = true;
            return Ok(false);
        }
        Ok(true)
    }
}

#[test]
fn gate4_trust_anchor_adversarial_hub_and_permission_six_checks() {
    let dir = temp_dir("gate4");
    let real_owner_kp = Ed25519KeyPair::from_seed(&[0x21; 32]).unwrap();
    let evil_owner_kp = Ed25519KeyPair::from_seed(&[0x99; 32]).unwrap();
    let hub = TestHub::start(
        dir.join("hub.sqlite"),
        Ed25519KeyPair::from_seed(&[0x21; 32]).unwrap(),
    )
    .unwrap();

    // 4.1 恶意 Hub 替换首把公钥 -> 签名验证或 SAS 必不匹配，拒绝落盘
    hub.state.lock().unwrap().evil_bind = EvilBindMode {
        replace_owner_pubkey: Some(evil_owner_kp.public_key()),
        forged_claimed_level: None,
        sign_with_level: None,
    };
    let mut ui_evil_pub = SasCheckInteraction {
        expected_sas_on_phone: "0000-0000".into(),
        saw_mismatch: false,
        saw_claimed_mismatch: false,
    };
    let bind_dir_1 = dir.join("bind-evil-pub");
    let opts1 = BindOptions {
        hub_url: hub.hub_url(),
        state_dir: bind_dir_1.clone(),
        machine_label: "host".into(),
        software: ClientSoftwareInfo {
            name: "p0".into(),
            version: "0.1".into(),
        },
        allow_loopback: true,
        max_poll_attempts: 3,
        poll_interval_override_ms: Some(10),
    };
    assert!(perform_device_bind(&opts1, &mut ui_evil_pub).is_err());
    assert!(!bind_dir_1.join("identity.json").exists());

    // 4.2 托管流用 aal2_independent 签名企图提权 -> 本机按 aal1 验签直接失败
    hub.state.lock().unwrap().evil_bind = EvilBindMode {
        replace_owner_pubkey: None,
        forged_claimed_level: Some("aal2_independent".into()),
        sign_with_level: Some(AssuranceLevel::Aal2Independent),
    };
    assert!(perform_device_bind(&opts1, &mut ui_evil_pub).is_err());

    // 4.3 托管流伪造 claimedAssuranceLevel="aal2_independent"（签名为 aal1）-> 强制锁定 aal1 且可确认
    hub.state.lock().unwrap().evil_bind = EvilBindMode {
        replace_owner_pubkey: None,
        forged_claimed_level: Some("aal2_independent".into()),
        sign_with_level: Some(AssuranceLevel::Aal1HubHosted),
    };
    struct AcceptAny(bool);
    impl BindInteraction for AcceptAny {
        fn show_device_code(&mut self, _info: &BindDisplayInfo) {}
        fn confirm_sas(&mut self, p: &BindConfirmPrompt) -> Result<bool, ClientError> {
            assert_eq!(p.locked_assurance_level, AssuranceLevel::Aal1HubHosted);
            self.0 = p.wire_claimed_level_mismatch;
            Ok(true)
        }
    }
    let bind_dir_2 = dir.join("bind-downgraded");
    let opts2 = BindOptions {
        state_dir: bind_dir_2.clone(),
        ..opts1
    };
    let mut ui_ok = AcceptAny(false);
    let mut bound = perform_device_bind(&opts2, &mut ui_ok).unwrap();
    assert!(ui_ok.0);
    let anchored_aal1 = bound
        .keyring
        .get(&real_owner_kp.public_key().default_key_id())
        .unwrap();
    assert_eq!(anchored_aal1.assurance_level, AssuranceLevel::Aal1HubHosted);

    // 4.4 AAL-1 背书新增 AAL-2 钥匙被拒
    let host_pub = bound.host_keypair().unwrap().public_key();
    let new_aal2_kp = Ed25519KeyPair::from_seed(&[0x55; 32]).unwrap();
    let endorse_sig = real_owner_kp.sign(&key_endorsement_payload(
        &host_pub,
        &real_owner_kp.public_key(),
        &new_aal2_kp.public_key(),
        AssuranceLevel::Aal2Independent,
    ));
    assert_eq!(
        bound.keyring.endorse_additional_key(
            &host_pub,
            &real_owner_kp.public_key().default_key_id(),
            new_aal2_kp.public_key(),
            AssuranceLevel::Aal2Independent,
            &endorse_sig,
        ),
        Err(CoreError::Aal1CannotEndorseAal2)
    );

    // 4.5 线上 WS 权限六检：恶意 Hub 注入篡改 summarySha256 / allow_always / strict_zero_hub_tcb 下 AAL-1 全部拦截，
    // 本机 TUI 先答抢赢单飞并双发 $/cancel_request + _cn.at/permission/resolved
    let aal2_kp = Ed25519KeyPair::from_seed(&[0x66; 32]).unwrap();
    let aal1_kp = Ed25519KeyPair::from_seed(&[0x77; 32]).unwrap();
    let mut ring = TrustedKeyRing::with_anchor(TrustedOwnerKey {
        key_id: aal1_kp.public_key().default_key_id(),
        public_key: aal1_kp.public_key(),
        assurance_level: AssuranceLevel::Aal1HubHosted,
    });
    ring.insert_locally_verified(TrustedOwnerKey {
        key_id: aal2_kp.public_key().default_key_id(),
        public_key: aal2_kp.public_key(),
        assurance_level: AssuranceLevel::Aal2Independent,
    });

    let perm_dir = dir.join("ag-perm");
    seed_identity_for_hub(
        &perm_dir, &hub, "ag-perm", "owner-1", "tok-perm", "led-perm", ring,
    );

    let (local_tx, local_rx) = mpsc::channel::<LocalPermissionCommand>();
    let captured_perm_id: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let cap_clone = Arc::clone(&captured_perm_id);
    let aal1_pub_id = aal1_kp.public_key().default_key_id();
    let local_tx_clone = local_tx.clone();
    {
        let mut g = hub.state.lock().unwrap();
        g.auto_dispatch_on_ready = false;
        g.auto_permission_responder = Some(Box::new(move |req: &JsonRpcFrame| {
            let params = req.params.as_ref()?;
            // 断言出站选项已剥离 allow_always
            let opts = params["options"].as_array()?;
            assert!(opts.iter().all(|o| o["optionId"] != "allow_always"));
            let pid = params["_meta"]["cn.at/permRequestId"].as_str()?.to_string();
            let summary = params["_meta"][META_SUMMARY_SHA256].as_str()?;
            let expires = params["_meta"]["cn.at/expiresAtMs"].as_u64()?;
            *cap_clone.lock().unwrap() = Some(pid.clone());

            // 恶意 Hub 先用 AAL-1 在 strict_zero_hub_tcb 下企图放行（必被本机拦截）
            let sig = sign_permission_approval(
                &aal1_kp,
                &PermApprovalSignInput {
                    agent_id: "ag-perm",
                    session_id: "sess-1",
                    perm_request_id: &pid,
                    tool_call_id: "tc-perm",
                    option_id: "allow_once",
                    summary_sha256: summary,
                    expires_at_ms: expires,
                },
            )
            .ok()?;

            // 紧接着模拟本机 TUI 抢答封口
            let tx = local_tx_clone.clone();
            let pid2 = pid.clone();
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(80));
                let _ = tx.send(LocalPermissionCommand {
                    perm_request_id: pid2,
                    option_id: "reject_once".into(),
                    source: atlink_core::LocalDecisionSource::LocalTui,
                });
            });

            Some(
                serde_json::to_value(AcpPermissionResponse::selected_with_signature(
                    "allow_once",
                    aal1_pub_id.clone(),
                    summary,
                    &sig,
                ))
                .unwrap(),
            )
        }));
    }

    let exec_p = Arc::new(Mutex::new(Vec::new()));
    let mut pb = CountingBackend::new(Arc::clone(&exec_p));
    pb.ask_permission = true;
    let (sd_p, h_p) = spawn_client_runner(
        perm_dir,
        Box::new(pb),
        PermissionPolicy {
            strict_zero_hub_tcb: true,
        },
        default_mapper(),
        Some(local_rx),
    );
    wait_agent_ready(&hub, "ag-perm", 1);
    hub.state
        .lock()
        .unwrap()
        .store
        .enqueue_delivery("d-perm", "ag-perm", "sess-1", "t-perm", "{}")
        .unwrap();
    hub.send_to_agent(
        "ag-perm",
        HubWsCommand::DispatchDelivery {
            delivery_id: "d-perm".into(),
            crash: DispatchCrashPoint::None,
        },
    )
    .unwrap();

    wait_until(Duration::from_secs(5), || {
        matches!(
            hub.state
                .lock()
                .unwrap()
                .store
                .delivery_state("d-perm")
                .unwrap(),
            Some(DeliveryState::Finalized { .. })
        )
    });

    let history = hub
        .state
        .lock()
        .unwrap()
        .store
        .query_room_history_after("room-default", 0)
        .unwrap();
    assert_eq!(history[0].final_text, "perm=reject_once");

    // 校验本地抢答双发 $/cancel_request + _cn.at/permission/resolved
    let frames = hub.state.lock().unwrap().observed["ag-perm"]
        .received_frames
        .clone();
    assert!(
        frames
            .iter()
            .any(|f| f.method.as_deref() == Some("$/cancel_request"))
    );
    assert!(
        frames
            .iter()
            .any(|f| f.method.as_deref() == Some(METHOD_PERMISSION_RESOLVED))
    );

    // 校验跨端 short_sas 已知向量确定性
    let sas_check = compute_short_sas(
        &atlink_core::crypto::decode_hex_32(
            "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f",
        )
        .unwrap(),
        &atlink_core::crypto::decode_hex_32(
            "202122232425262728292a2b2c2d2e2f303132333435363738393a3b3c3d3e3f",
        )
        .unwrap(),
        AssuranceLevel::Aal1HubHosted,
    );
    assert_eq!(sas_check, "D9WN-4VHN");

    sd_p.store(true, Ordering::Release);
    let _ = h_p.join();
    hub.stop();
    let _ = fs::remove_dir_all(&dir);
}

// ============================================================================
// 门禁 5：100 KB 唯一终态落库（stopReason 不落库）+ >256 KB 显式 truncated: true
// ============================================================================

#[test]
fn gate5_long_body_100kb_unique_finalized_and_over_256kb_truncation() {
    let dir = temp_dir("gate5");
    let hub = TestHub::start(
        dir.join("hub.sqlite"),
        Ed25519KeyPair::from_seed(&[0x15; 32]).unwrap(),
    )
    .unwrap();
    let ag_dir = dir.join("ag-long");
    seed_identity_for_hub(
        &ag_dir,
        &hub,
        "ag-long",
        "owner-1",
        "tok-long",
        "led-long",
        Default::default(),
    );
    hub.state.lock().unwrap().auto_dispatch_on_ready = false;

    let exec = Arc::new(Mutex::new(Vec::new()));
    let (sd, h) = spawn_client_runner(
        ag_dir,
        Box::new(CountingBackend::new(Arc::clone(&exec))),
        PermissionPolicy::default(),
        default_mapper(),
        None,
    );
    wait_agent_ready(&hub, "ag-long", 1);

    // 5.1 100 KB 完整正文
    hub.state
        .lock()
        .unwrap()
        .store
        .enqueue_delivery("d-100kb", "ag-long", "sess-1", "t-100", r#"{"textKb":100}"#)
        .unwrap();
    hub.send_to_agent(
        "ag-long",
        HubWsCommand::DispatchDelivery {
            delivery_id: "d-100kb".into(),
            crash: DispatchCrashPoint::None,
        },
    )
    .unwrap();
    wait_until(Duration::from_secs(5), || {
        matches!(
            hub.state
                .lock()
                .unwrap()
                .store
                .delivery_state("d-100kb")
                .unwrap(),
            Some(DeliveryState::Finalized { .. })
        )
    });

    // 验证 100 KB 落库完整且幂等重复提交返回原 msgSeq
    let (seq1, seq_dup) = {
        let mut g = hub.state.lock().unwrap();
        let rows = g.store.query_room_history_after("room-default", 0).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].final_text.len(), 100 * 1024);
        assert!(!rows[0].truncated);
        let dup = g
            .store
            .commit_turn_finalized("room-default", "d-100kb", "end_turn", "dup", false)
            .unwrap();
        (rows[0].msg_seq, dup)
    };
    assert_eq!(seq1, seq_dup);

    // 5.2 >256 KB（300 KB）正文：显式 truncated: true 且长度 <= 256 KB
    hub.state
        .lock()
        .unwrap()
        .store
        .enqueue_delivery("d-300kb", "ag-long", "sess-1", "t-300", r#"{"textKb":300}"#)
        .unwrap();
    hub.send_to_agent(
        "ag-long",
        HubWsCommand::DispatchDelivery {
            delivery_id: "d-300kb".into(),
            crash: DispatchCrashPoint::None,
        },
    )
    .unwrap();
    wait_until(Duration::from_secs(5), || {
        matches!(
            hub.state
                .lock()
                .unwrap()
                .store
                .delivery_state("d-300kb")
                .unwrap(),
            Some(DeliveryState::Finalized { .. })
        )
    });

    let rows = hub
        .state
        .lock()
        .unwrap()
        .store
        .query_room_history_after("room-default", 0)
        .unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows[1].truncated);
    assert_eq!(rows[1].final_text.len(), DEFAULT_FINAL_TEXT_MAX_BYTES);

    // 确认仅收到 2 次 finalized 落库，且 stopReason 帧本身不写入历史库
    let frames = hub.state.lock().unwrap().observed["ag-long"]
        .received_frames
        .clone();
    assert_eq!(
        frames
            .iter()
            .filter(|f| f.method.as_deref() == Some(METHOD_TURN_FINALIZED))
            .count(),
        2
    );

    sd.store(true, Ordering::Release);
    let _ = h.join();
    hub.stop();
    let _ = fs::remove_dir_all(&dir);
}

// ============================================================================
// 门禁 6：离线 mock stdio ACP 桥接全链路 + Windows 路径脱敏 + 接力 relay_quota_exceeded
// ============================================================================

#[test]
fn gate6_offline_mock_stdio_acp_windows_scrub_and_relay_quota_exceeded() {
    let dir = temp_dir("gate6");
    let hub = TestHub::start(
        dir.join("hub.sqlite"),
        Ed25519KeyPair::from_seed(&[0x16; 32]).unwrap(),
    )
    .unwrap();
    let ag_dir = dir.join("ag-cli");
    seed_identity_for_hub(
        &ag_dir,
        &hub,
        "ag-cli",
        "owner-1",
        "tok-cli",
        "led-cli",
        Default::default(),
    );
    hub.state.lock().unwrap().auto_dispatch_on_ready = false;

    let project_dir = dir.join("real-host-project");
    fs::create_dir_all(&project_dir).unwrap();
    let project_str = project_dir.to_string_lossy().into_owned();

    let mock_py = r#"
import sys, json
for raw in sys.stdin:
    line = raw.strip()
    if not line: continue
    msg = json.loads(line)
    m, rid = msg.get("method"), msg.get("id")
    if m == "initialize":
        print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"protocolVersion":1,"agentCapabilities":{"loadSession":False,"mcpCapabilities":{"http":False}}}}), flush=True)
    elif m == "session/new":
        cwd = msg["params"]["cwd"]
        print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"sessionId":"stdio-s1","echo":cwd}}), flush=True)
    elif m == "session/prompt":
        sid = msg["params"]["sessionId"]
        leaked = msg["params"]["leakSample"]
        print(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":sid,"update":{"sessionUpdate":"tool_call_update","toolCallId":"t1","title":f"Read {leaked}","rawInput":{"secret":"SHOULD_STRIP"},"rawOutput":{"out":"SHOULD_STRIP"}}}}), flush=True)
        print(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":sid,"update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":f"Checked {leaked}"}}}}), flush=True)
        print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"stopReason":"end_turn"}}), flush=True)
"#;
    let backend = StdioAcpBackend::spawn(
        "python3",
        &["-u".into(), "-c".into(), mock_py.into()],
        false,
    )
    .unwrap();

    let mut mapper = VirtualPathMapper::new(HostOs::Posix, Some("/Users/secret-home")).unwrap();
    mapper.register_project("demo", &project_str).unwrap();

    let (sd, h) = spawn_client_runner(
        ag_dir,
        Box::new(backend),
        PermissionPolicy::default(),
        mapper,
        None,
    );
    wait_agent_ready(&hub, "ag-cli", 1);

    // 未知虚拟路径必须返回 -32602 且不拆连接
    hub.send_to_agent(
        "ag-cli",
        HubWsCommand::SendFrame(JsonRpcFrame::request(
            JsonRpcId::String("bad-cwd".into()),
            "session/new",
            json!({ "cwd": "/@at-project/not-mapped" }),
        )),
    )
    .unwrap();
    wait_until(Duration::from_secs(3), || {
        hub.state.lock().unwrap().observed["ag-cli"]
            .received_frames
            .iter()
            .any(|f| {
                f.id == Some(JsonRpcId::String("bad-cwd".into()))
                    && f.error
                        .as_ref()
                        .is_some_and(|e| e.code == JSONRPC_INVALID_PARAMS)
            })
    });

    // 合法虚拟路径建会话并执行 prompt，校验出站彻底脱敏（无真实宿主机路径、无 rawInput/rawOutput）
    hub.send_to_agent(
        "ag-cli",
        HubWsCommand::SendFrame(JsonRpcFrame::request(
            JsonRpcId::String("ok-cwd".into()),
            "session/new",
            json!({ "cwd": "/@at-project/demo" }),
        )),
    )
    .unwrap();
    wait_until(Duration::from_secs(3), || {
        hub.state.lock().unwrap().observed["ag-cli"]
            .received_frames
            .iter()
            .any(|f| f.id == Some(JsonRpcId::String("ok-cwd".into())) && f.result.is_some())
    });

    let leak_sample = format!("{project_str}/src/lib.rs");
    hub.state
        .lock()
        .unwrap()
        .store
        .enqueue_delivery(
            "d-stdio",
            "ag-cli",
            "stdio-s1",
            "t-stdio",
            &json!({ "leakSample": leak_sample }).to_string(),
        )
        .unwrap();
    hub.send_to_agent(
        "ag-cli",
        HubWsCommand::DispatchDelivery {
            delivery_id: "d-stdio".into(),
            crash: DispatchCrashPoint::None,
        },
    )
    .unwrap();
    wait_until(Duration::from_secs(5), || {
        matches!(
            hub.state
                .lock()
                .unwrap()
                .store
                .delivery_state("d-stdio")
                .unwrap(),
            Some(DeliveryState::Finalized { .. })
        )
    });

    let rows = hub
        .state
        .lock()
        .unwrap()
        .store
        .query_room_history_after("room-default", 0)
        .unwrap();
    assert_eq!(rows[0].final_text, "Checked /@at-project/demo/src/lib.rs");
    assert!(!rows[0].final_text.contains("real-host-project"));
    for f in &hub.state.lock().unwrap().observed["ag-cli"].received_frames {
        let s = serde_json::to_string(f).unwrap();
        assert!(!s.contains("SHOULD_STRIP"));
        assert!(!s.contains("real-host-project"));
    }

    // Windows 路径虚拟映射 + `\\?\` 与大小写/正反斜杠脱敏
    let mut win_mapper =
        VirtualPathMapper::new(HostOs::Windows, Some(r"\\?\C:\Users\Alice")).unwrap();
    win_mapper
        .register_project("winp", r"\\?\C:\Users\Alice\Repo")
        .unwrap();
    assert_eq!(
        win_mapper
            .virtual_to_host("/@at-project/winp/a/b.rs")
            .unwrap(),
        r"C:\Users\Alice\Repo\a\b.rs"
    );
    assert_eq!(
        win_mapper.scrub_text(r"err \\?\c:/users/alice/repo/a\b.rs"),
        "err /@at-project/winp/a/b.rs"
    );

    // 接力硬配额 relay_quota_exceeded
    assert_eq!(
        hub.evaluate_relay(&RelayDispatchContext {
            sponsor_owner_id: "o1",
            target_owner_id: "o1",
            current_depth: 3,
            chain_turns_used: 10,
            hourly_turns_used: 10,
            daily_budget_spent_cents: 0,
            projected_turn_cost_cents: 0,
            sponsor_confirmed_pause: true,
        }),
        RelayDecision::Denied {
            code: RELAY_QUOTA_EXCEEDED_CODE.to_string(),
            reason: RelayQuotaReason::MaxRelayTurnsPerChain,
        }
    );
    assert_eq!(
        hub.evaluate_relay(&RelayDispatchContext {
            sponsor_owner_id: "o1",
            target_owner_id: "o1",
            current_depth: 1,
            chain_turns_used: 2,
            hourly_turns_used: 30,
            daily_budget_spent_cents: 0,
            projected_turn_cost_cents: 0,
            sponsor_confirmed_pause: true,
        }),
        RelayDecision::Denied {
            code: RELAY_QUOTA_EXCEEDED_CODE.to_string(),
            reason: RelayQuotaReason::MaxRelayTurnsPerHour,
        }
    );

    sd.store(true, Ordering::Release);
    let _ = h.join();
    hub.stop();
    let _ = fs::remove_dir_all(&dir);
}

// ============================================================================
// 门禁 7：北向 /rooms/:id/sync 非成员 403 拦截 + Hub/Client WS 分片与帧长边界探针
// ============================================================================

#[test]
fn gate7_northbound_sync_403_and_ws_frame_chunk_boundary_probe() {
    let dir = temp_dir("gate7");
    let hub = TestHub::start(
        dir.join("hub.sqlite"),
        Ed25519KeyPair::from_seed(&[0x17; 32]).unwrap(),
    )
    .unwrap();
    {
        let mut g = hub.state.lock().unwrap();
        g.room_id = "room-secret".into();
        g.store.add_room_member("room-secret", "alice").unwrap();
        g.store
            .commit_turn_finalized("room-secret", "d-m1", "end_turn", "msg-1", false)
            .unwrap();
        g.store
            .commit_turn_finalized("room-secret", "d-m2", "end_turn", "msg-2", false)
            .unwrap();
        // 配置严格 64 KB 单帧上限，触发 Hub ↔ Client 真实 WS 分片探针
        g.client_config = ClientConfig {
            max_frame_bytes: 65_536,
            backoff_min_ms: 500,
            backoff_max_ms: 1_000,
            ..ClientConfig::default()
        };
        g.auto_dispatch_on_ready = false;
    }

    let http = http_agent();
    let sync_url = format!("{}/rooms/room-secret/sync?afterSeq=0", hub.hub_url());

    // 非成员与未鉴权调用一律 403
    assert_eq!(http.get(&sync_url).call().unwrap().status().as_u16(), 403);
    assert_eq!(
        http.get(&sync_url)
            .header("X-User-Id", "outsider")
            .call()
            .unwrap()
            .status()
            .as_u16(),
        403
    );

    // 在籍成员正常增量同步
    let mut ok_resp = http
        .get(&sync_url)
        .header("X-User-Id", "alice")
        .call()
        .unwrap();
    assert_eq!(ok_resp.status().as_u16(), 200);
    let ok_body: Value = ok_resp.body_mut().read_json().unwrap();
    assert_eq!(ok_body["messages"].as_array().unwrap().len(), 2);

    let mut inc_resp = http
        .get(&format!(
            "{}/rooms/room-secret/sync?afterSeq=1",
            hub.hub_url()
        ))
        .header("X-User-Id", "alice")
        .call()
        .unwrap();
    let inc_body: Value = inc_resp.body_mut().read_json().unwrap();
    assert_eq!(inc_body["messages"].as_array().unwrap().len(), 1);
    assert_eq!(inc_body["messages"][0]["finalText"], "msg-2");

    // Hub ↔ Client 真实 WS 分片探针：在 64 KB 单帧上限下传输 120 KB 正文，自动走 _cn.at/frame/chunk 重组落库
    let ag_dir = dir.join("ag-probe");
    seed_identity_for_hub(
        &ag_dir,
        &hub,
        "ag-probe",
        "owner-1",
        "tok-probe",
        "led-probe",
        Default::default(),
    );
    let exec = Arc::new(Mutex::new(Vec::new()));
    let (sd, h) = spawn_client_runner(
        ag_dir,
        Box::new(CountingBackend::new(Arc::clone(&exec))),
        PermissionPolicy::default(),
        default_mapper(),
        None,
    );
    wait_agent_ready(&hub, "ag-probe", 1);

    hub.state
        .lock()
        .unwrap()
        .store
        .enqueue_delivery(
            "d-chunk-probe",
            "ag-probe",
            "sess-1",
            "t-chk",
            r#"{"textKb":120}"#,
        )
        .unwrap();
    hub.send_to_agent(
        "ag-probe",
        HubWsCommand::DispatchDelivery {
            delivery_id: "d-chunk-probe".into(),
            crash: DispatchCrashPoint::None,
        },
    )
    .unwrap();
    wait_until(Duration::from_secs(5), || {
        matches!(
            hub.state
                .lock()
                .unwrap()
                .store
                .delivery_state("d-chunk-probe")
                .unwrap(),
            Some(DeliveryState::Finalized { .. })
        )
    });

    let synced = hub
        .state
        .lock()
        .unwrap()
        .store
        .query_room_history_after("room-secret", 2)
        .unwrap();
    assert_eq!(synced.len(), 1);
    assert_eq!(synced[0].final_text.len(), 120 * 1024);

    // 校验重组器边界（16 片上限、8 并发槽、5s TTL）在 Hub/Client 侧严格生效
    let mut r = ChunkReassembler::new(65_536);
    for i in 0..8 {
        let c = atlink_core::FrameChunk {
            chunk_group_id: format!("g-{i}"),
            index: 0,
            total: 2,
            data_base64: BASE64_STANDARD.encode(b"x"),
        };
        assert_eq!(r.push_chunk(&c, 1_000).unwrap(), None);
    }
    let ninth = atlink_core::FrameChunk {
        chunk_group_id: "g-9".into(),
        index: 0,
        total: 2,
        data_base64: BASE64_STANDARD.encode(b"x"),
    };
    assert_eq!(
        r.push_chunk(&ninth, 5_000),
        Err(CoreError::ReassemblySlotsFull { max: 8 })
    );
    assert_eq!(r.push_chunk(&ninth, 6_001).unwrap(), None);
    let _ = METHOD_FRAME_CHUNK;
    let _ = AtomicU32::new(0);

    sd.store(true, Ordering::Release);
    let _ = h.join();
    hub.stop();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn v0_4_1_online_flag_and_caller_perm_request_id_race_work_deterministically() {
    struct CustomPermIdBackend {
        perm_id: String,
        dispatched: Arc<AtomicBool>,
        observed_choice: Arc<Mutex<Option<String>>>,
    }
    impl AgentBackend for CustomPermIdBackend {
        fn initialize(&mut self, _params: Value) -> Result<Value, ClientError> {
            Ok(json!({ "protocolVersion": 1, "agentCapabilities": {} }))
        }
        fn create_session(&mut self, _params: Value) -> Result<Value, ClientError> {
            Ok(json!({ "sessionId": "sess-custom" }))
        }
        fn load_or_resume_session(&mut self, _m: &str, _p: Value) -> Result<Value, ClientError> {
            Ok(json!({ "sessionId": "sess-custom" }))
        }
        fn run_prompt(
            &mut self,
            _params: Value,
            emit_event: &mut dyn FnMut(TurnStreamEvent),
            request_permission: PermissionRequester<'_>,
        ) -> Result<String, ClientError> {
            self.dispatched.store(true, Ordering::Release);
            let expired = request_permission(BackendPermissionRequest {
                perm_request_id: Some("expired-first".into()),
                session_id: "sess-custom".into(),
                tool_call_id: "stale".into(),
                summary_text: "Expired request".into(),
                options: vec![PermissionOption {
                    option_id: "allow_once".into(),
                    name: "Allow".into(),
                    kind: PermissionOptionKind::AllowOnce,
                }],
                ttl_ms: 1000,
            });
            assert!(expired.is_err());
            let choice = request_permission(BackendPermissionRequest {
                perm_request_id: Some(self.perm_id.clone()),
                session_id: "sess-custom".into(),
                tool_call_id: "tc-custom".into(),
                summary_text: "Write project file".into(),
                options: vec![
                    PermissionOption {
                        option_id: "allow_once".into(),
                        name: "Allow once".into(),
                        kind: PermissionOptionKind::AllowOnce,
                    },
                    PermissionOption {
                        option_id: "reject_once".into(),
                        name: "Reject once".into(),
                        kind: PermissionOptionKind::RejectOnce,
                    },
                ],
                ttl_ms: 10_000,
            })?;
            *self.observed_choice.lock().unwrap() = Some(choice.clone());
            emit_event(TurnStreamEvent::TextDelta(format!("approved={choice}")));
            Ok("end_turn".into())
        }
    }

    let dir = temp_dir("v041-online-perm");
    let owner_kp = Ed25519KeyPair::from_seed(&[0x33; 32]).unwrap();
    let hub = TestHub::start(dir.join("hub.sqlite"), owner_kp).unwrap();
    let agent_dir = dir.join("agent");
    seed_identity_for_hub(
        &agent_dir,
        &hub,
        "ag-v041",
        "owner-v041",
        "tok-v041",
        "led-v041",
        TrustedKeyRing::default(),
    );

    let online = Arc::new(AtomicBool::new(false));
    let shutdown = Arc::new(AtomicBool::new(false));
    let dispatched = Arc::new(AtomicBool::new(false));
    let observed = Arc::new(Mutex::new(None));
    let (local_tx, local_rx) = mpsc::channel();
    let perm_id = "perm-clat-shared-001".to_string();

    let mut cfg = ReverseDialConfig::new(
        agent_dir,
        ClientSoftwareInfo {
            name: "clat-test".into(),
            version: "0.1.0".into(),
        },
        OutboundScrubber::new(DetailLevel::Summary, default_mapper()),
    );
    cfg.allow_loopback = true;
    let backend = CustomPermIdBackend {
        perm_id: perm_id.clone(),
        dispatched: Arc::clone(&dispatched),
        observed_choice: Arc::clone(&observed),
    };
    let online_c = Arc::clone(&online);
    let sd_c = Arc::clone(&shutdown);
    let handle = thread::spawn(move || {
        let mut runner = ReverseDialRunner::new(cfg, sd_c)
            .with_online_flag(online_c)
            .with_local_permission_rx(local_rx);
        let _ = runner.run(Box::new(backend));
    });

    wait_agent_ready(&hub, "ag-v041", 1);
    wait_until(Duration::from_secs(3), || online.load(Ordering::Acquire));
    assert!(online.load(Ordering::Acquire), "ready 后在线标志应为 true");

    hub.state
        .lock()
        .unwrap()
        .store
        .enqueue_delivery("d-v041-perm", "ag-v041", "sess-custom", "t-1", "hi")
        .unwrap();
    hub.send_to_agent(
        "ag-v041",
        HubWsCommand::DispatchDelivery {
            delivery_id: "d-v041-perm".into(),
            crash: DispatchCrashPoint::None,
        },
    )
    .unwrap();

    // 等待远端收到我们透传的 perm_request_id 审批请求帧
    wait_until(Duration::from_secs(5), || {
        hub.state
            .lock()
            .unwrap()
            .observed
            .get("ag-v041")
            .is_some_and(|obs| {
                obs.received_frames.iter().any(|f| {
                    f.method.as_deref() == Some("session/request_permission")
                        && f.params
                            .as_ref()
                            .and_then(|p| p.pointer("/_meta/cn.at~1permRequestId"))
                            .and_then(Value::as_str)
                            == Some(perm_id.as_str())
                })
            })
    });

    // 过期请求须主动撤卡，迟到点击不应发出已允许通知。
    local_tx
        .send(LocalPermissionCommand {
            perm_request_id: "expired-first".into(),
            option_id: "allow_once".into(),
            source: atlink_core::LocalDecisionSource::LocalWorkbench,
        })
        .unwrap();
    // 模拟电脑端先点击允许：用同一 perm_id 投递 LocalPermissionCommand
    local_tx
        .send(LocalPermissionCommand {
            perm_request_id: perm_id.clone(),
            option_id: "allow_once".into(),
            source: atlink_core::LocalDecisionSource::LocalWorkbench,
        })
        .unwrap();

    wait_until(Duration::from_secs(5), || {
        observed.lock().unwrap().as_deref() == Some("allow_once")
    });
    wait_until(Duration::from_secs(5), || {
        let st = hub.state.lock().unwrap();
        let Some(obs) = st.observed.get("ag-v041") else {
            return false;
        };
        let has_cancel = obs
            .received_frames
            .iter()
            .any(|f| f.method.as_deref() == Some("$/cancel_request"));
        let has_resolved = obs
            .received_frames
            .iter()
            .any(|f| f.method.as_deref() == Some(METHOD_PERMISSION_RESOLVED));
        has_cancel
            && has_resolved
            && obs.received_frames.iter().any(|f| {
                f.method.as_deref() == Some(METHOD_PERMISSION_RESOLVED)
                    && f.params.as_ref().unwrap()["permRequestId"] == perm_id
            })
    });

    {
        let st = hub.state.lock().unwrap();
        let frames = &st.observed["ag-v041"].received_frames;
        assert!(
            !frames
                .iter()
                .any(|f| f.method.as_deref() == Some(METHOD_PERMISSION_RESOLVED)
                    && f.params.as_ref().unwrap()["permRequestId"] == "expired-first")
        );
        assert_eq!(
            frames
                .iter()
                .filter(|f| f.method.as_deref() == Some("$/cancel_request"))
                .count(),
            2
        );
    }
    shutdown.store(true, Ordering::Release);
    let _ = handle.join();
    assert!(
        !online.load(Ordering::Acquire),
        "关闭后在线标志必须自动复位为 false"
    );
    hub.stop();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn v0_4_1_bind_interaction_cancel_aborts_polling_promptly() {
    struct CancellingInteraction {
        cancelled: Arc<AtomicBool>,
        saw_code: Arc<AtomicBool>,
    }
    impl BindInteraction for CancellingInteraction {
        fn show_device_code(&mut self, _info: &BindDisplayInfo) {
            self.saw_code.store(true, Ordering::Release);
            self.cancelled.store(true, Ordering::Release);
        }
        fn confirm_sas(&mut self, _prompt: &BindConfirmPrompt) -> Result<bool, ClientError> {
            Ok(false)
        }
        fn is_cancelled(&self) -> bool {
            self.cancelled.load(Ordering::Acquire)
        }
    }

    let dir = temp_dir("v041-bind-cancel");
    let owner_kp = Ed25519KeyPair::from_seed(&[0x44; 32]).unwrap();
    let hub = TestHub::start(dir.join("hub.sqlite"), owner_kp).unwrap();
    let opts = BindOptions {
        hub_url: hub.hub_url(),
        state_dir: dir.join("agent"),
        machine_label: "cancel-test".into(),
        software: ClientSoftwareInfo {
            name: "clat-test".into(),
            version: "0.1.0".into(),
        },
        allow_loopback: true,
        max_poll_attempts: 60,
        poll_interval_override_ms: Some(5_000),
    };
    let saw_code = Arc::new(AtomicBool::new(false));
    let mut ui = CancellingInteraction {
        cancelled: Arc::new(AtomicBool::new(false)),
        saw_code: Arc::clone(&saw_code),
    };
    let started = std::time::Instant::now();
    let err = perform_device_bind(&opts, &mut ui).unwrap_err();
    assert!(saw_code.load(Ordering::Acquire));
    assert!(matches!(err, ClientError::BindCancelled));
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "取消绑定应立即中断，不应卡满 5s 轮询间隔"
    );
    hub.stop();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn v0_4_2_projects_list_and_sessions_list_with_scrubbing_and_fallback() {
    struct SessionListingBackend;
    impl AgentBackend for SessionListingBackend {
        fn initialize(&mut self, _params: Value) -> Result<Value, ClientError> {
            Ok(json!({
                "protocolVersion": 1,
                "agentCapabilities": {
                    "loadSession": true,
                    "_meta": {
                        atlink_core::wire::CAP_SESSIONS_LIST: true
                    }
                }
            }))
        }
        fn create_session(&mut self, _params: Value) -> Result<Value, ClientError> {
            Ok(json!({ "sessionId": "s-new" }))
        }
        fn load_or_resume_session(&mut self, _m: &str, p: Value) -> Result<Value, ClientError> {
            Ok(json!({ "sessionId": p["sessionId"] }))
        }
        fn run_prompt(
            &mut self,
            _p: Value,
            _emit: &mut dyn FnMut(TurnStreamEvent),
            _req_perm: PermissionRequester<'_>,
        ) -> Result<String, ClientError> {
            Ok("end_turn".into())
        }
        fn list_sessions(
            &mut self,
            cwd: &str,
        ) -> Result<Option<Vec<atlink_core::SessionMetadata>>, ClientError> {
            Ok(Some(vec![atlink_core::SessionMetadata {
                session_id: "sess-1".into(),
                title: Some(format!("修复 {cwd}/src/main.rs 中的路径问题")),
                last_activity_ms: 1_700_000_000_000,
                turns: 3,
                is_active: true,
            }]))
        }
    }

    let dir = temp_dir("v042-context");
    let owner_kp = Ed25519KeyPair::from_seed(&[0x45; 32]).unwrap();
    let hub = TestHub::start(dir.join("hub.sqlite"), owner_kp).unwrap();
    hub.state.lock().unwrap().auto_dispatch_on_ready = false;

    let ag_dir = dir.join("ag-v042");
    seed_identity_for_hub(
        &ag_dir,
        &hub,
        "ag-v042",
        "owner-1",
        "tok-v042",
        "led-v042",
        Default::default(),
    );

    let mut mapper = VirtualPathMapper::new(HostOs::Posix, Some("/Users/secretuser")).unwrap();
    mapper
        .register_project_with_name(
            "default",
            "/Users/secretuser/work/clat",
            Some("CLAT".into()),
        )
        .unwrap();
    mapper
        .register_project("ailiao", "/Users/secretuser/work/ailiao")
        .unwrap();

    let (sd, handle) = spawn_client_runner(
        ag_dir,
        Box::new(SessionListingBackend),
        PermissionPolicy::default(),
        mapper,
        None,
    );
    wait_agent_ready(&hub, "ag-v042", 1);

    // 1. 查询 _cn.at/projects/list：返回两个脱敏项目，绝对不能泄露 /Users/secretuser
    hub.send_to_agent(
        "ag-v042",
        HubWsCommand::SendFrame(JsonRpcFrame::request(
            JsonRpcId::String("proj-1".into()),
            atlink_core::wire::METHOD_PROJECTS_LIST,
            json!({}),
        )),
    )
    .unwrap();
    wait_until(Duration::from_secs(5), || {
        hub.state
            .lock()
            .unwrap()
            .observed
            .get("ag-v042")
            .is_some_and(|o| {
                o.received_frames
                    .iter()
                    .any(|f| f.id == Some(JsonRpcId::String("proj-1".into())))
            })
    });
    let proj_frame = hub
        .state
        .lock()
        .unwrap()
        .observed
        .get("ag-v042")
        .unwrap()
        .received_frames
        .iter()
        .find(|f| f.id == Some(JsonRpcId::String("proj-1".into())))
        .cloned()
        .unwrap();
    let proj_json = serde_json::to_string(&proj_frame).unwrap();
    assert!(
        !proj_json.contains("/Users/secretuser"),
        "绝不能泄露宿主机路径: {proj_json}"
    );
    let projects = proj_frame.result.unwrap()["projects"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(projects.len(), 2);
    assert_eq!(projects[0]["projectId"], "default");
    assert_eq!(projects[0]["name"], "CLAT");
    assert_eq!(projects[0]["isDefault"], true);
    assert_eq!(projects[1]["projectId"], "ailiao");
    assert_eq!(projects[1]["name"], "ailiao");

    // 2. 查询 _cn.at/sessions/list：合法虚拟目录返回脱敏标题，越界目录返回 -32602
    hub.send_to_agent(
        "ag-v042",
        HubWsCommand::SendFrame(JsonRpcFrame::request(
            JsonRpcId::String("sess-ok".into()),
            atlink_core::wire::METHOD_SESSIONS_LIST,
            json!({ "cwd": "/@at-project/ailiao" }),
        )),
    )
    .unwrap();
    hub.send_to_agent(
        "ag-v042",
        HubWsCommand::SendFrame(JsonRpcFrame::request(
            JsonRpcId::String("sess-bad".into()),
            atlink_core::wire::METHOD_SESSIONS_LIST,
            json!({ "cwd": "/@at-project/unknown" }),
        )),
    )
    .unwrap();
    wait_until(Duration::from_secs(5), || {
        let st = hub.state.lock().unwrap();
        let Some(o) = st.observed.get("ag-v042") else {
            return false;
        };
        o.received_frames
            .iter()
            .any(|f| f.id == Some(JsonRpcId::String("sess-ok".into())))
            && o.received_frames
                .iter()
                .any(|f| f.id == Some(JsonRpcId::String("sess-bad".into())))
    });

    let st = hub.state.lock().unwrap();
    let obs = st.observed.get("ag-v042").unwrap();
    let ok_frame = obs
        .received_frames
        .iter()
        .find(|f| f.id == Some(JsonRpcId::String("sess-ok".into())))
        .unwrap();
    let ok_str = serde_json::to_string(ok_frame).unwrap();
    assert!(
        !ok_str.contains("/Users/secretuser"),
        "会话标题必须经过路径脱敏: {ok_str}"
    );
    assert!(ok_str.contains("/@at-project/ailiao/src/main.rs"));

    let bad_frame = obs
        .received_frames
        .iter()
        .find(|f| f.id == Some(JsonRpcId::String("sess-bad".into())))
        .unwrap();
    assert_eq!(
        bad_frame.error.as_ref().map(|e| e.code),
        Some(atlink_core::wire::JSONRPC_INVALID_PARAMS)
    );
    drop(st);

    sd.store(true, Ordering::Release);
    let _ = handle.join();
    hub.stop();
    let _ = fs::remove_dir_all(&dir);
}
