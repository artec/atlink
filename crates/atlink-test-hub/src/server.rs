//! P0 故障注入测试 Hub 服务核心（纯阻塞 std + tungstenite，零 Tokio）。
//!
//! 覆盖全部 7 组 P0 冻结演练接口：
//! - 设备授权流（含恶意 Hub 替换首把公钥、伪造 AAL-2 注入钩子）；
//! - 动态发现与短票过期（`401 ticket_expired` / WS `4401`）vs 单 Agent 长期凭据吊销隔离；
//! - 写前落盘崩溃窗口注入与旧快照 107 对账；
//! - 全封闭两阶段 MCP `/mcp/v0`（`pending_bind` 403 + 断连复用同 RPC ID 防误激活）；
//! - 纯内存草稿（`stopReason` 不落库）、`_cn.at/turn/finalized` 幂等落库与串行 `turnToken` 取消；
//! - 北向 `GET /rooms/:id/sync?afterSeq=` 成员 403 拦截与 WS 分片/帧长边界探针。

use crate::store::{DispatchCrashPoint, HubDeliveryRow, HubRoomMessage, HubStore};
use atlink_core::{
    AssuranceLevel, ChunkReassembler, ClientConfig, DeliveryAckStatus, Ed25519KeyPair,
    Ed25519PublicKey, FrameChunk, HubLeaseTracker, JsonRpcFrame, JsonRpcId, McpCallRequest,
    McpTokenRegistry, RedactedSecret, RelayDecision, RelayDispatchContext, RelayQuotaPolicy,
    SerialCancelDecision, SerialTurnCancelGuard,
    crypto::sign_bind_confirm,
    delivery::{DraftPhase, LeaseHandshakeRequest},
    evaluate_relay_dispatch, split_into_chunks,
    wire::{
        CAP_DELIVERY_FINALIZED, CAP_FRAME_CHUNK, DeviceAuthorizeResponse, DevicePollStatus,
        DeviceTokenPollResponse, EndpointDiscoveryRequest, EndpointDiscoveryResponse,
        METHOD_DELIVERY_ACK, METHOD_FRAME_CHUNK, METHOD_LIFECYCLE_READY,
        METHOD_PERMISSION_RESOLVED, METHOD_TURN_FINALIZED,
    },
};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use tungstenite::Message;
use tungstenite::handshake::server::{ErrorResponse, Request as WsReq, Response as WsResp};
use tungstenite::http::StatusCode;

/// 恶意 Hub 绑定对抗开关（用于门禁 4 实测）。
#[derive(Debug, Clone, Default)]
pub struct EvilBindMode {
    /// 替换手机端宣称的首把公钥，触发本机 SAS 不一致。
    pub replace_owner_pubkey: Option<Ed25519PublicKey>,
    /// 在托管设备流响应中注入伪造 `claimedAssuranceLevel`。
    pub forged_claimed_level: Option<String>,
    /// 让手机端用指定等级签名（如用 `aal2_independent` 签名企图绕过托管流降级）。
    pub sign_with_level: Option<AssuranceLevel>,
}

/// 测试 Hub 控制面命令（下发给指定在线 Agent 的 WS 连接）。
#[derive(Debug, Clone)]
pub enum HubWsCommand {
    /// 发送一条原始 JSON-RPC 帧（如 `session/new`、`session/prompt`、`session/cancel`）。
    SendFrame(JsonRpcFrame),
    /// 触发写前落盘派发（结合指定崩溃点注入）。
    DispatchDelivery {
        delivery_id: String,
        crash: DispatchCrashPoint,
    },
    /// 主动以指定 WS 关闭码关闭该 Agent 连接（如 `4401` / `4001` / `4008`）。
    CloseWithCode { code: u16, reason: String },
}

/// 在线 Agent 连接的观测记录。
#[derive(Debug, Default)]
pub struct AgentObservedEvents {
    pub ws_bytes_written: u64,
    pub lifecycle_ready_count: u32,
    pub cancel_frames_sent: u32,
    pub received_frames: Vec<JsonRpcFrame>,
    pub drafts: HashMap<String, DraftPhase>,
    pub negotiated_frame_chunk: bool,
}

/// 测试 Hub 权限请求自动响应回调类型。
pub type PermissionResponder = Box<dyn Fn(&JsonRpcFrame) -> Option<Value> + Send>;

/// 共享的测试 Hub 状态（可跨 HTTP / WS / MCP 线程并发访问）。
pub struct HubSharedState {
    pub store: HubStore,
    pub http_addr: SocketAddr,
    pub ws_addr: SocketAddr,
    pub room_id: String,
    pub client_config: ClientConfig,
    pub owner_keypair: Ed25519KeyPair,
    pub evil_bind: EvilBindMode,
    pub device_host_pubs: HashMap<String, Ed25519PublicKey>,
    /// 短票映射：`ticket -> (agent_id, ledger_id, instance_id, reported_epoch, conflict_policy, expired)`
    pub tickets: HashMap<String, TicketInfo>,
    pub expire_next_ticket_http_401: bool,
    pub lease_trackers: HashMap<String, HubLeaseTracker>,
    pub mcp_registry: McpTokenRegistry,
    pub mcp_active_turn: HashMap<String, bool>,
    pub cancel_guard: SerialTurnCancelGuard,
    pub relay_policy: RelayQuotaPolicy,
    pub agent_cmd_txs: HashMap<String, Sender<HubWsCommand>>,
    pub observed: HashMap<String, AgentObservedEvents>,
    pub next_conn_seq: u64,
    pub next_ticket_seq: u64,
    pub auto_dispatch_on_ready: bool,
    pub auto_permission_responder: Option<PermissionResponder>,
    /// 默认关闭，表现为不支持 `cn.at/device.registry` 的老 Hub。
    pub device_registry_enabled: bool,
    /// 登记写操作提交成功后丢弃下一次 HTTP 回包，模拟回包丢失。
    pub drop_next_registry_response: bool,
    pub next_registry_seq: u64,
}

#[derive(Debug, Clone)]
pub struct TicketInfo {
    pub agent_id: String,
    pub ledger_id: String,
    pub instance_id: String,
    pub reported_epoch: u64,
    pub conflict_policy: atlink_core::ConflictPolicy,
    pub force_expired: bool,
}

/// 可启动、崩溃重启与观测的本地测试 Hub 实例。
pub struct TestHub {
    pub http_addr: SocketAddr,
    pub ws_addr: SocketAddr,
    pub state: Arc<Mutex<HubSharedState>>,
    shutdown: Arc<AtomicBool>,
    http_thread: Option<JoinHandle<()>>,
    ws_thread: Option<JoinHandle<()>>,
    db_path: PathBuf,
}

impl TestHub {
    /// 启动绑定在 `127.0.0.1:0` 的测试 Hub（底层持久化至 `db_path`，支持关闭后用同一 `db_path` 重启）。
    pub fn start(db_path: PathBuf, owner_keypair: Ed25519KeyPair) -> Result<Self, String> {
        let store = HubStore::open(&db_path).map_err(|e| e.to_string())?;
        let http_listener = TcpListener::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
        let ws_listener = TcpListener::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
        http_listener
            .set_nonblocking(true)
            .map_err(|e| e.to_string())?;
        ws_listener
            .set_nonblocking(true)
            .map_err(|e| e.to_string())?;

        let http_addr = http_listener.local_addr().map_err(|e| e.to_string())?;
        let ws_addr = ws_listener.local_addr().map_err(|e| e.to_string())?;

        let state = Arc::new(Mutex::new(HubSharedState {
            store,
            http_addr,
            ws_addr,
            room_id: "room-default".to_string(),
            client_config: ClientConfig {
                backoff_min_ms: 500,
                backoff_max_ms: 1_000,
                ..ClientConfig::default()
            },
            owner_keypair,
            evil_bind: EvilBindMode::default(),
            device_host_pubs: HashMap::new(),
            tickets: HashMap::new(),
            expire_next_ticket_http_401: false,
            lease_trackers: HashMap::new(),
            mcp_registry: McpTokenRegistry::default(),
            mcp_active_turn: HashMap::new(),
            cancel_guard: SerialTurnCancelGuard::default(),
            relay_policy: RelayQuotaPolicy::default(),
            agent_cmd_txs: HashMap::new(),
            observed: HashMap::new(),
            next_conn_seq: 1,
            next_ticket_seq: 1,
            auto_dispatch_on_ready: true,
            auto_permission_responder: None,
            device_registry_enabled: false,
            drop_next_registry_response: false,
            next_registry_seq: 1,
        }));

        let shutdown = Arc::new(AtomicBool::new(false));
        let http_thread =
            spawn_http_accept_loop(http_listener, Arc::clone(&state), Arc::clone(&shutdown));
        let ws_thread =
            spawn_ws_accept_loop(ws_listener, Arc::clone(&state), Arc::clone(&shutdown));

        Ok(Self {
            http_addr,
            ws_addr,
            state,
            shutdown,
            http_thread: Some(http_thread),
            ws_thread: Some(ws_thread),
            db_path,
        })
    }

    /// 返回 `http://127.0.0.1:<port>` 基础 URL。
    pub fn hub_url(&self) -> String {
        format!("http://{}", self.http_addr)
    }

    /// 返回 `db_path` 供崩溃重启测试复用同一 SQLite 文件。
    pub fn db_path(&self) -> &PathBuf {
        &self.db_path
    }

    /// 向指定在线 Agent 下发控制命令（派发、发帧或以特定关闭码断开）。
    pub fn send_to_agent(&self, agent_id: &str, cmd: HubWsCommand) -> Result<(), String> {
        let guard = self.state.lock().unwrap();
        let tx = guard
            .agent_cmd_txs
            .get(agent_id)
            .ok_or_else(|| format!("agent `{agent_id}` 当前不在线"))?;
        tx.send(cmd)
            .map_err(|_| "agent 连接命令通道已关闭".to_string())
    }

    /// 串行处理用户点击停止卡片的请求（核对 `turnToken`，旧卡片绝不发 `session/cancel`）。
    pub fn request_turn_cancel(
        &self,
        agent_id: &str,
        session_id: &str,
        card_turn_token: &str,
    ) -> SerialCancelDecision {
        let decision = {
            let guard = self.state.lock().unwrap();
            guard
                .cancel_guard
                .evaluate_cancel(agent_id, session_id, card_turn_token)
        };
        if decision == SerialCancelDecision::ForwardSessionCancel {
            let note =
                JsonRpcFrame::notification("session/cancel", json!({ "sessionId": session_id }));
            let _ = self.send_to_agent(agent_id, HubWsCommand::SendFrame(note));
            if let Ok(mut guard) = self.state.lock() {
                guard
                    .observed
                    .entry(agent_id.to_string())
                    .or_default()
                    .cancel_frames_sent += 1;
            }
        }
        decision
    }

    /// 评估接力派发配额（规范 §5.5）。
    pub fn evaluate_relay(&self, ctx: &RelayDispatchContext<'_>) -> RelayDecision {
        let guard = self.state.lock().unwrap();
        evaluate_relay_dispatch(guard.relay_policy, ctx)
    }

    /// 打开或关闭可选设备登记能力。关闭时新路径返回 404，客户端应保持单助手。
    pub fn set_device_registry_enabled(&self, enabled: bool) {
        self.state.lock().unwrap().device_registry_enabled = enabled;
    }

    /// 下一次登记写操作在提交后丢弃回包。
    pub fn drop_next_registry_response(&self) {
        self.state.lock().unwrap().drop_next_registry_response = true;
    }

    pub fn registry_device_count(&self) -> i64 {
        self.state
            .lock()
            .unwrap()
            .store
            .count_devices()
            .unwrap_or(0)
    }

    pub fn registry_active_assistant_count(&self) -> i64 {
        self.state
            .lock()
            .unwrap()
            .store
            .count_active_instances()
            .unwrap_or(0)
    }

    /// 模拟网页端删除助手：只吊销云端登记，不触碰本机文件。
    pub fn revoke_registry_assistant(&self, agent_id: &str) {
        self.state
            .lock()
            .unwrap()
            .store
            .revoke_instance_agent(agent_id)
            .unwrap();
    }

    /// 模拟 Hub 立即崩溃停止（保留磁盘 `hub.sqlite`，可随后用同一 `db_path` 重启）。
    pub fn stop(mut self) {
        self.shutdown.store(true, Ordering::Release);
        if let Some(h) = self.http_thread.take() {
            let _ = h.join();
        }
        if let Some(h) = self.ws_thread.take() {
            let _ = h.join();
        }
    }
}

impl Drop for TestHub {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        if let Some(h) = self.http_thread.take() {
            let _ = h.join();
        }
        if let Some(h) = self.ws_thread.take() {
            let _ = h.join();
        }
    }
}

fn spawn_http_accept_loop(
    listener: TcpListener,
    state: Arc<Mutex<HubSharedState>>,
    shutdown: Arc<AtomicBool>,
) -> JoinHandle<()> {
    thread::spawn(move || {
        while !shutdown.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((stream, _)) => {
                    let st = Arc::clone(&state);
                    thread::spawn(move || handle_http_connection(blocking_stream(stream), st));
                }
                Err(ref e) if e.kind() == ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    })
}

fn handle_http_connection(mut stream: TcpStream, state: Arc<Mutex<HubSharedState>>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let Ok((method, path_and_query, headers, body)) = read_http_request(&mut stream) else {
        return;
    };
    let (path, query) = path_and_query
        .split_once('?')
        .map_or((path_and_query.as_str(), ""), |(p, q)| (p, q));

    let (status, json_body) = if method == "POST" {
        if let Some(resp) = crate::registry::handle_registry_http(&state, path, &headers, &body) {
            resp
        } else {
            match path {
                "/link/v0/device/authorize" => handle_device_authorize(&state, &body),
                "/link/v0/device/token" => handle_device_token(&state, &body),
                "/link/v0/endpoint" => handle_discovery(&state, &headers, &body),
                "/mcp/v0" => handle_mcp_call(&state, &headers, &body),
                _ => (404, json!({ "error": "not_found" })),
            }
        }
    } else {
        match (method.as_str(), path) {
            ("GET", p) if p.starts_with("/rooms/") && p.ends_with("/sync") => {
                handle_room_sync(&state, p, query, &headers)
            }
            _ => (404, json!({ "error": "not_found" })),
        }
    };
    if should_drop_registry_response(&state, path, status) {
        return;
    }
    write_http_json(&mut stream, status, &json_body);
}

fn should_drop_registry_response(
    state: &Arc<Mutex<HubSharedState>>,
    path: &str,
    status: u16,
) -> bool {
    if status != 200 || !path.starts_with("/link/v0/device/registry/") {
        return false;
    }
    if path.ends_with("/challenge") || path.ends_with("/status") {
        return false;
    }
    let mut guard = state.lock().unwrap();
    if guard.drop_next_registry_response {
        guard.drop_next_registry_response = false;
        true
    } else {
        false
    }
}

fn handle_device_authorize(state: &Arc<Mutex<HubSharedState>>, body: &str) -> (u16, Value) {
    let Ok(req) = serde_json::from_str::<Value>(body) else {
        return (400, json!({ "error": "invalid_json" }));
    };
    let Some(pub_hex) = req.get("hostSigningPubKey").and_then(Value::as_str) else {
        return (400, json!({ "error": "missing_host_pub_key" }));
    };
    let Ok(host_pub) = Ed25519PublicKey::from_hex(pub_hex) else {
        return (400, json!({ "error": "invalid_host_pub_key" }));
    };

    let mut guard = state.lock().unwrap();
    let dev_code = format!("dev-{}", guard.device_host_pubs.len() + 1);
    guard.device_host_pubs.insert(dev_code.clone(), host_pub);
    let resp = DeviceAuthorizeResponse {
        device_code: dev_code,
        user_code: "ABCD-1234".into(),
        verification_uri: format!("http://{}/device", guard.http_addr),
        qr_handle: "opaque-qr-handle".into(),
        expires_in: 120,
        poll_interval: 1,
    };
    (200, serde_json::to_value(resp).unwrap())
}

fn handle_device_token(state: &Arc<Mutex<HubSharedState>>, body: &str) -> (u16, Value) {
    let Ok(req) = serde_json::from_str::<Value>(body) else {
        return (400, json!({ "error": "invalid_json" }));
    };
    let dev_code = req.get("deviceCode").and_then(Value::as_str).unwrap_or("");

    let mut guard = state.lock().unwrap();
    let Some(host_pub) = guard.device_host_pubs.get(dev_code).copied() else {
        return (400, json!({ "error": "unknown_device_code" }));
    };

    let sign_level = guard
        .evil_bind
        .sign_with_level
        .unwrap_or(AssuranceLevel::Aal1HubHosted);
    let sig = sign_bind_confirm(&guard.owner_keypair, &host_pub, sign_level);
    let shown_owner_pub = guard
        .evil_bind
        .replace_owner_pubkey
        .unwrap_or_else(|| guard.owner_keypair.public_key());

    let agent_id = format!("ag-{dev_code}");
    let agent_token = format!("tok-{dev_code}");
    let _ = guard.store.upsert_agent(&agent_id, "owner-1", &agent_token);

    let resp = DeviceTokenPollResponse {
        status: DevicePollStatus::Confirmed,
        redirect_url: None,
        agent_id: Some(agent_id),
        agent_token: Some(RedactedSecret::new(agent_token)),
        discovery_url: Some(format!("http://{}/link/v0/endpoint", guard.http_addr)),
        owner_approval_pub_key: Some(shown_owner_pub),
        bind_confirm_sig_base64: Some(sig.to_base64()),
        claimed_assurance_level: guard.evil_bind.forged_claimed_level.clone(),
    };
    (200, serde_json::to_value(resp).unwrap())
}

fn handle_discovery(
    state: &Arc<Mutex<HubSharedState>>,
    headers: &HashMap<String, String>,
    body: &str,
) -> (u16, Value) {
    let Some(token) = extract_bearer_token(headers) else {
        return (401, json!({ "error": "missing_bearer" }));
    };
    let Ok(req) = serde_json::from_str::<EndpointDiscoveryRequest>(body) else {
        return (400, json!({ "error": "invalid_discovery_request" }));
    };

    let mut guard = state.lock().unwrap();
    let Ok(Some((agent_id, _owner_id, revoked))) = guard.store.lookup_agent_by_token(token) else {
        return (401, json!({ "error": "token_revoked" }));
    };
    if revoked {
        return (401, json!({ "error": "token_revoked" }));
    }

    let (_, last_epoch) = guard.store.agent_lease_meta(&agent_id).unwrap_or((None, 0));
    let candidate = last_epoch.max(req.last_committed_lease_epoch) + 1;
    let t_seq = guard.next_ticket_seq;
    guard.next_ticket_seq += 1;
    let ticket = format!("ticket-{agent_id}-{t_seq}");
    let force_expired = guard.expire_next_ticket_http_401;
    if force_expired {
        guard.expire_next_ticket_http_401 = false;
    }

    guard.tickets.insert(
        ticket.clone(),
        TicketInfo {
            agent_id,
            ledger_id: req.ledger_id,
            instance_id: req.instance_id,
            reported_epoch: req.last_committed_lease_epoch,
            conflict_policy: req.conflict_policy,
            force_expired,
        },
    );

    let resp = EndpointDiscoveryResponse {
        ws_url: format!("ws://{}/link/v0/ws", guard.ws_addr),
        connect_ticket: RedactedSecret::new(ticket),
        candidate_lease_epoch: candidate,
        client_config: guard.client_config,
    };
    (200, serde_json::to_value(resp).unwrap())
}

fn handle_mcp_call(
    state: &Arc<Mutex<HubSharedState>>,
    headers: &HashMap<String, String>,
    body: &str,
) -> (u16, Value) {
    let Some(token_id) = extract_bearer_token(headers) else {
        return (403, json!({ "error": "token_revoked" }));
    };
    let Ok(rpc) = serde_json::from_str::<Value>(body) else {
        return (400, json!({ "error": "invalid_json" }));
    };
    let method = rpc.get("method").and_then(Value::as_str).unwrap_or("");
    let tool_name = rpc.pointer("/params/name").and_then(Value::as_str);
    let mentions_count = rpc
        .pointer("/params/arguments/mentions")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);

    let guard = state.lock().unwrap();
    let has_active_turn = guard
        .mcp_active_turn
        .get(token_id)
        .copied()
        .unwrap_or(false);
    match guard.mcp_registry.authorize_call(McpCallRequest {
        token_id,
        mcp_method: method,
        tool_name,
        has_active_turn,
        mentions_count,
    }) {
        Ok(()) => (
            200,
            json!({ "ok": true, "method": method, "tool": tool_name }),
        ),
        Err(err) => {
            let (status, code) = err.http_status_and_code();
            (status, json!({ "error": code }))
        }
    }
}

fn handle_room_sync(
    state: &Arc<Mutex<HubSharedState>>,
    path: &str,
    query: &str,
    headers: &HashMap<String, String>,
) -> (u16, Value) {
    let room_id = path.trim_start_matches("/rooms/").trim_end_matches("/sync");
    let Some(user_id) = headers.get("x-user-id").map(String::as_str) else {
        return (403, json!({ "error": "forbidden_not_member" }));
    };
    let after_seq = query
        .split('&')
        .find_map(|kv| kv.strip_prefix("afterSeq="))
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0);

    let guard = state.lock().unwrap();
    let is_member = guard
        .store
        .is_room_member(room_id, user_id)
        .unwrap_or(false);
    if !is_member {
        return (403, json!({ "error": "forbidden_not_member" }));
    }
    let messages: Vec<HubRoomMessage> = guard
        .store
        .query_room_history_after(room_id, after_seq)
        .unwrap_or_default();
    (200, json!({ "roomId": room_id, "messages": messages }))
}

fn spawn_ws_accept_loop(
    listener: TcpListener,
    state: Arc<Mutex<HubSharedState>>,
    shutdown: Arc<AtomicBool>,
) -> JoinHandle<()> {
    thread::spawn(move || {
        while !shutdown.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((stream, _)) => {
                    let st = Arc::clone(&state);
                    let sd = Arc::clone(&shutdown);
                    thread::spawn(move || handle_ws_client(blocking_stream(stream), st, sd));
                }
                Err(ref e) if e.kind() == ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    })
}

fn accept_ws_handshake_with_lease(
    stream: TcpStream,
    state: &Arc<Mutex<HubSharedState>>,
) -> Option<(tungstenite::WebSocket<TcpStream>, String, String, u64)> {
    let accepted_info: Arc<Mutex<Option<(String, String, u64)>>> = Arc::new(Mutex::new(None));
    let info_ref = Arc::clone(&accepted_info);
    let state_ref = Arc::clone(state);

    let ws = tungstenite::accept_hdr(stream, move |req: &WsReq, mut resp: WsResp| {
        let auth = req
            .headers()
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.strip_prefix("Bearer "))
            .unwrap_or("");
        let mut guard = state_ref.lock().unwrap();
        let Some(ticket) = guard.tickets.remove(auth) else {
            return Err(http_401_error("ticket_expired"));
        };
        if ticket.force_expired {
            return Err(http_401_error("ticket_expired"));
        }

        let conn_seq = guard.next_conn_seq;
        guard.next_conn_seq += 1;
        let conn_id = format!("conn-{conn_seq}");
        let (prev_ledger, prev_epoch) = guard
            .store
            .agent_lease_meta(&ticket.agent_id)
            .unwrap_or((None, 0));

        let tracker = guard
            .lease_trackers
            .entry(ticket.agent_id.clone())
            .or_insert_with(|| HubLeaseTracker {
                last_ledger_id: prev_ledger,
                last_active_lease_epoch: prev_epoch,
                active: None,
                auto_delivery_paused: false,
            });
        let outcome = tracker.commit_ws_handshake(LeaseHandshakeRequest {
            connection_id: conn_id.clone(),
            ledger_id: ticket.ledger_id.clone(),
            instance_id: ticket.instance_id.clone(),
            reported_last_committed_lease_epoch: ticket.reported_epoch,
            conflict_policy: ticket.conflict_policy,
        });
        let committed_epoch = match outcome {
            atlink_core::delivery::LeaseHandshakeOutcome::Accepted {
                committed_lease_epoch,
                ..
            } => committed_lease_epoch,
            atlink_core::delivery::LeaseHandshakeOutcome::RejectedActive { .. } => {
                return Err(http_401_error("lease_active"));
            }
        };
        let _ =
            guard
                .store
                .save_agent_lease_meta(&ticket.agent_id, &ticket.ledger_id, committed_epoch);
        resp.headers_mut().insert(
            "x-atlink-lease-epoch",
            committed_epoch.to_string().parse().unwrap(),
        );
        *info_ref.lock().unwrap() = Some((ticket.agent_id, conn_id, committed_epoch));
        Ok(resp)
    })
    .ok()?;
    let (agent_id, conn_id, lease_epoch) = accepted_info.lock().unwrap().take()?;
    Some((ws, agent_id, conn_id, lease_epoch))
}

fn handle_ws_client(
    stream: TcpStream,
    state: Arc<Mutex<HubSharedState>>,
    shutdown: Arc<AtomicBool>,
) {
    let Some((mut ws, agent_id, conn_id, lease_epoch)) =
        accept_ws_handshake_with_lease(stream, &state)
    else {
        return;
    };
    let _ = ws
        .get_mut()
        .set_read_timeout(Some(Duration::from_millis(30)));

    let (cmd_tx, cmd_rx) = mpsc::channel::<HubWsCommand>();
    let max_frame_bytes = {
        let mut guard = state.lock().unwrap();
        guard.agent_cmd_txs.insert(agent_id.clone(), cmd_tx);
        guard.client_config.clamped().max_frame_bytes as usize
    };

    run_ws_session_loop(
        &mut ws,
        &agent_id,
        &conn_id,
        lease_epoch,
        max_frame_bytes,
        &state,
        &cmd_rx,
        &shutdown,
    );

    // WS 断连：原子作废该连接上的全部 pending_bind MCP 令牌并释放租约槽（AL-I10）
    let mut guard = state.lock().unwrap();
    guard.mcp_registry.revoke_pending_for_connection(&conn_id);
    if let Some(tracker) = guard.lease_trackers.get_mut(&agent_id) {
        tracker.on_connection_closed(&conn_id);
    }
    guard.agent_cmd_txs.remove(&agent_id);
}

#[allow(clippy::too_many_arguments)]
fn run_ws_session_loop(
    ws: &mut tungstenite::WebSocket<TcpStream>,
    agent_id: &str,
    conn_id: &str,
    lease_epoch: u64,
    max_frame_bytes: usize,
    state: &Arc<Mutex<HubSharedState>>,
    cmd_rx: &Receiver<HubWsCommand>,
    shutdown: &Arc<AtomicBool>,
) {
    // 握手后立即下发 initialize（对应规范 §3.4 Step 2）
    let init_req = JsonRpcFrame::request(
        JsonRpcId::String(format!("init-{conn_id}")),
        "initialize",
        json!({
            "protocolVersion": 1,
            "clientCapabilities": {
                "_meta": {
                    CAP_DELIVERY_FINALIZED: true,
                    CAP_FRAME_CHUNK: true
                }
            }
        }),
    );
    if send_ws_frame(ws, &init_req, max_frame_bytes, false, state, agent_id).is_err() {
        return;
    }

    let mut reassembler = ChunkReassembler::new(
        atlink_core::wire::max_reassembled_bytes_for_frame_limit(max_frame_bytes),
    );
    let mut prompt_rpc_to_delivery: HashMap<String, String> = HashMap::new();
    let mut rpc_seq = AtomicU64::new(1);

    while !shutdown.load(Ordering::Acquire) {
        while let Ok(cmd) = cmd_rx.try_recv() {
            if !process_hub_cmd(
                ws,
                cmd,
                agent_id,
                conn_id,
                lease_epoch,
                max_frame_bytes,
                state,
                &mut prompt_rpc_to_delivery,
                &mut rpc_seq,
            ) {
                return;
            }
        }

        match ws.read() {
            Ok(Message::Text(text)) => {
                let Ok(frame) = decode_incoming_frame(text.as_str(), &mut reassembler) else {
                    continue;
                };
                if let Some(frame) = frame {
                    handle_agent_frame(
                        ws,
                        frame,
                        agent_id,
                        conn_id,
                        lease_epoch,
                        max_frame_bytes,
                        state,
                        &mut prompt_rpc_to_delivery,
                        &mut rpc_seq,
                    );
                }
            }
            Ok(Message::Close(_)) => break,
            Ok(_) => {}
            Err(tungstenite::Error::Io(ref e))
                if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(_) => break,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn process_hub_cmd(
    ws: &mut tungstenite::WebSocket<TcpStream>,
    cmd: HubWsCommand,
    agent_id: &str,
    conn_id: &str,
    lease_epoch: u64,
    max_frame_bytes: usize,
    state: &Arc<Mutex<HubSharedState>>,
    prompt_rpc_to_delivery: &mut HashMap<String, String>,
    rpc_seq: &mut AtomicU64,
) -> bool {
    match cmd {
        HubWsCommand::SendFrame(frame) => {
            let chunking = state
                .lock()
                .unwrap()
                .observed
                .get(agent_id)
                .is_some_and(|o| o.negotiated_frame_chunk);
            send_ws_frame(ws, &frame, max_frame_bytes, chunking, state, agent_id).is_ok()
        }
        HubWsCommand::DispatchDelivery { delivery_id, crash } => dispatch_one_delivery(
            ws,
            agent_id,
            conn_id,
            lease_epoch,
            max_frame_bytes,
            state,
            &delivery_id,
            crash,
            prompt_rpc_to_delivery,
            rpc_seq,
        ),
        HubWsCommand::CloseWithCode { code, reason } => {
            let _ = ws.close(Some(tungstenite::protocol::CloseFrame {
                code: tungstenite::protocol::frame::coding::CloseCode::Library(code),
                reason: reason.into(),
            }));
            false
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn dispatch_one_delivery(
    ws: &mut tungstenite::WebSocket<TcpStream>,
    agent_id: &str,
    conn_id: &str,
    lease_epoch: u64,
    max_frame_bytes: usize,
    state: &Arc<Mutex<HubSharedState>>,
    delivery_id: &str,
    crash: DispatchCrashPoint,
    prompt_rpc_to_delivery: &mut HashMap<String, String>,
    rpc_seq: &mut AtomicU64,
) -> bool {
    let (permit, row, chunking) = {
        let mut guard = state.lock().unwrap();
        let Ok(permit) =
            guard
                .store
                .persist_before_write_dispatch(delivery_id, conn_id, lease_epoch, crash)
        else {
            return true;
        };
        let row = guard
            .store
            .list_deliveries(agent_id)
            .ok()
            .and_then(|rows| rows.into_iter().find(|r| r.delivery_id == delivery_id));
        let chunking = guard
            .observed
            .get(agent_id)
            .is_some_and(|o| o.negotiated_frame_chunk);
        (permit, row, chunking)
    };

    let Some(_permit) = permit else {
        // 写前事务未提交或提交后写首字节前崩溃 -> 严格写入 0 字节并断开连接
        return false;
    };
    let Some(row) = row else {
        return true;
    };

    let rpc_id = JsonRpcId::String(format!(
        "prompt-{}",
        rpc_seq.fetch_add(1, Ordering::Relaxed)
    ));
    prompt_rpc_to_delivery.insert(rpc_id.as_key_string(), row.delivery_id.clone());
    let mut params: Value = serde_json::from_str(&row.prompt_json).unwrap_or_else(|_| json!({}));
    if let Some(obj) = params.as_object_mut() {
        obj.insert("sessionId".into(), Value::String(row.session_id.clone()));
        obj.insert("deliveryId".into(), Value::String(row.delivery_id.clone()));
        obj.insert("turnToken".into(), Value::String(row.turn_token.clone()));
    }
    {
        let mut guard = state.lock().unwrap();
        guard
            .cancel_guard
            .start_turn(agent_id, row.session_id, row.turn_token);
        guard
            .observed
            .entry(agent_id.to_string())
            .or_default()
            .drafts
            .insert(row.delivery_id.clone(), DraftPhase::Streaming);
    }

    let frame = JsonRpcFrame::request(rpc_id, "session/prompt", params);
    let sent_ok = send_ws_frame(ws, &frame, max_frame_bytes, chunking, state, agent_id).is_ok();
    if crash == DispatchCrashPoint::AfterWsWriteBeforeAck {
        // 写出后、收 ACK 前等待短暂让对端收到并执行，随后立即断连模拟崩溃
        thread::sleep(Duration::from_millis(80));
        return false;
    }
    sent_ok
}

#[allow(clippy::too_many_arguments)]
fn handle_agent_frame(
    ws: &mut tungstenite::WebSocket<TcpStream>,
    frame: JsonRpcFrame,
    agent_id: &str,
    conn_id: &str,
    lease_epoch: u64,
    max_frame_bytes: usize,
    state: &Arc<Mutex<HubSharedState>>,
    prompt_rpc_to_delivery: &mut HashMap<String, String>,
    rpc_seq: &mut AtomicU64,
) {
    record_observed_frame(state, agent_id, &frame);
    match frame.method.as_deref() {
        Some(METHOD_DELIVERY_ACK) => handle_delivery_ack(state, frame.params),
        Some(METHOD_TURN_FINALIZED) => {
            handle_turn_finalized(ws, state, agent_id, max_frame_bytes, frame);
        }
        Some(METHOD_LIFECYCLE_READY) => {
            handle_lifecycle_ready(
                ws,
                state,
                agent_id,
                conn_id,
                lease_epoch,
                max_frame_bytes,
                frame.params,
                prompt_rpc_to_delivery,
                rpc_seq,
            );
        }
        Some("session/request_permission") => {
            let reply_opt = state
                .lock()
                .unwrap()
                .auto_permission_responder
                .as_ref()
                .and_then(|f| f(&frame));
            if let (Some(id), Some(res)) = (frame.id, reply_opt) {
                let _ = send_ws_frame(
                    ws,
                    &JsonRpcFrame::success(id, res),
                    max_frame_bytes,
                    false,
                    state,
                    agent_id,
                );
            }
        }
        Some(METHOD_PERMISSION_RESOLVED) | Some("$/cancel_request") => {}
        None => handle_agent_response(state, agent_id, frame, prompt_rpc_to_delivery),
        _ => {}
    }
}

fn record_observed_frame(state: &Arc<Mutex<HubSharedState>>, agent_id: &str, frame: &JsonRpcFrame) {
    let mut guard = state.lock().unwrap();
    let obs = guard.observed.entry(agent_id.to_string()).or_default();
    if frame
        .id
        .as_ref()
        .is_some_and(|id| id.as_key_string().starts_with("init-"))
        && let Some(res) = &frame.result
    {
        obs.negotiated_frame_chunk = res
            .pointer("/agentCapabilities/_meta/cn.at~1frame.chunk")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    }
    obs.received_frames.push(frame.clone());
}

fn handle_delivery_ack(state: &Arc<Mutex<HubSharedState>>, params: Option<Value>) {
    let Some(p) = params else { return };
    let Some(did) = p.get("deliveryId").and_then(Value::as_str) else {
        return;
    };
    let status = p
        .get("status")
        .and_then(|v| serde_json::from_value::<DeliveryAckStatus>(v.clone()).ok())
        .unwrap_or(DeliveryAckStatus::Accepted);
    let reason = p
        .get("reason")
        .and_then(Value::as_str)
        .map(ToString::to_string);
    let mut guard = state.lock().unwrap();
    let _ = guard.store.apply_delivery_ack(did, status, reason);
}

fn handle_turn_finalized(
    ws: &mut tungstenite::WebSocket<TcpStream>,
    state: &Arc<Mutex<HubSharedState>>,
    agent_id: &str,
    max_frame_bytes: usize,
    frame: JsonRpcFrame,
) {
    let Some(p) = frame.params else { return };
    let result = accept_finalized(&mut state.lock().unwrap(), agent_id, p);
    if let Some(id) = frame.id {
        let response = match result {
            Ok(seq) => JsonRpcFrame::success(id, json!({ "msgSeq": seq })),
            Err(_) => JsonRpcFrame::error(Some(id), -32603, "finalization failed"),
        };
        let _ = send_ws_frame(ws, &response, max_frame_bytes, false, state, agent_id);
    }
}

fn accept_finalized(guard: &mut HubSharedState, agent_id: &str, p: Value) -> Result<u64, String> {
    let turn: atlink_core::wire::TurnFinalizedParams =
        serde_json::from_value(p).map_err(|e| e.to_string())?;
    if turn.stop_reason.trim().is_empty() || !guard.store.matches_turn(agent_id, &turn)? {
        return Err("终态与已投递的轮次不匹配".into());
    }
    let seq = guard.store.commit_turn_finalized(
        &guard.room_id,
        &turn.delivery_id,
        &turn.stop_reason,
        &turn.final_text,
        turn.truncated,
    )?;
    guard
        .cancel_guard
        .finish_turn(agent_id, &turn.session_id, &turn.turn_token);
    guard
        .observed
        .entry(agent_id.to_string())
        .or_default()
        .drafts
        .insert(turn.delivery_id, DraftPhase::Finalized { msg_seq: seq });
    Ok(seq)
}

#[allow(clippy::too_many_arguments)]
fn handle_lifecycle_ready(
    ws: &mut tungstenite::WebSocket<TcpStream>,
    state: &Arc<Mutex<HubSharedState>>,
    agent_id: &str,
    conn_id: &str,
    lease_epoch: u64,
    max_frame_bytes: usize,
    params: Option<Value>,
    prompt_rpc_to_delivery: &mut HashMap<String, String>,
    rpc_seq: &mut AtomicU64,
) {
    let known: Vec<String> = params
        .as_ref()
        .and_then(|p| p.get("knownInFlightDeliveries"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(ToString::to_string))
                .collect()
        })
        .unwrap_or_default();

    let (ready_rows, auto_dispatch): (Vec<HubDeliveryRow>, bool) = {
        let mut guard = state.lock().unwrap();
        guard
            .observed
            .entry(agent_id.to_string())
            .or_default()
            .lifecycle_ready_count += 1;
        let rows = guard
            .store
            .reconcile_agent_deliveries(agent_id, &known)
            .unwrap_or_default();
        (rows, guard.auto_dispatch_on_ready)
    };

    if auto_dispatch {
        for row in ready_rows {
            let _ = dispatch_one_delivery(
                ws,
                agent_id,
                conn_id,
                lease_epoch,
                max_frame_bytes,
                state,
                &row.delivery_id,
                DispatchCrashPoint::None,
                prompt_rpc_to_delivery,
                rpc_seq,
            );
        }
    }
}

fn handle_agent_response(
    state: &Arc<Mutex<HubSharedState>>,
    agent_id: &str,
    frame: JsonRpcFrame,
    prompt_rpc_to_delivery: &mut HashMap<String, String>,
) {
    let Some(id) = frame.id else { return };
    if let Some(delivery_id) = prompt_rpc_to_delivery.remove(&id.as_key_string())
        && let Some(res) = frame.result
        && let Some(stop_reason) = res.get("stopReason").and_then(Value::as_str)
    {
        // 规范 §4.3：session/prompt 返回 stopReason 严禁抢先写入永久历史库，仅置内存草稿为 awaiting_finalized
        let mut guard = state.lock().unwrap();
        let drafts = &mut guard
            .observed
            .entry(agent_id.to_string())
            .or_default()
            .drafts;
        if !matches!(drafts.get(&delivery_id), Some(DraftPhase::Finalized { .. })) {
            drafts.insert(
                delivery_id,
                DraftPhase::AwaitingFinalized {
                    stop_reason: stop_reason.to_string(),
                },
            );
        }
    }
}

fn decode_incoming_frame(
    text: &str,
    reassembler: &mut ChunkReassembler,
) -> Result<Option<JsonRpcFrame>, String> {
    let frame: JsonRpcFrame = serde_json::from_str(text).map_err(|e| e.to_string())?;
    if frame.method.as_deref() == Some(METHOD_FRAME_CHUNK) {
        let chunk: FrameChunk = serde_json::from_value(frame.params.unwrap_or(Value::Null))
            .map_err(|e| e.to_string())?;
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64);
        if let Some(full) = reassembler
            .push_chunk(&chunk, now_ms)
            .map_err(|e| e.to_string())?
        {
            let inner: JsonRpcFrame = serde_json::from_slice(&full).map_err(|e| e.to_string())?;
            return Ok(Some(inner));
        }
        return Ok(None);
    }
    Ok(Some(frame))
}

fn send_ws_frame(
    ws: &mut tungstenite::WebSocket<TcpStream>,
    frame: &JsonRpcFrame,
    max_frame_bytes: usize,
    chunking: bool,
    state: &Arc<Mutex<HubSharedState>>,
    agent_id: &str,
) -> Result<(), String> {
    let raw = serde_json::to_string(frame).map_err(|e| e.to_string())?;
    if raw.len() <= max_frame_bytes {
        ws.send(Message::Text(raw.clone().into()))
            .map_err(|e| e.to_string())?;
        state
            .lock()
            .unwrap()
            .observed
            .entry(agent_id.to_string())
            .or_default()
            .ws_bytes_written += raw.len() as u64;
        return Ok(());
    }
    if !chunking {
        return Err("frame_exceeds_max_without_chunking".into());
    }
    let chunks = split_into_chunks(
        "hub-chk",
        raw.as_bytes(),
        atlink_core::wire::chunk_payload_limit_for_frame(max_frame_bytes),
    )
    .map_err(|e| e.to_string())?;
    for c in chunks {
        let wrap =
            JsonRpcFrame::notification(METHOD_FRAME_CHUNK, serde_json::to_value(&c).unwrap());
        let encoded = serde_json::to_string(&wrap).unwrap();
        ws.send(Message::Text(encoded.clone().into()))
            .map_err(|e| e.to_string())?;
        state
            .lock()
            .unwrap()
            .observed
            .entry(agent_id.to_string())
            .or_default()
            .ws_bytes_written += encoded.len() as u64;
    }
    Ok(())
}

fn http_401_error(code: &str) -> ErrorResponse {
    let mut resp = ErrorResponse::new(Some(json!({ "error": code }).to_string()));
    *resp.status_mut() = StatusCode::UNAUTHORIZED;
    resp
}

fn extract_bearer_token(headers: &HashMap<String, String>) -> Option<&str> {
    headers
        .get("authorization")
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// macOS 上 `accept` 得到的套接字会继承监听端的非阻塞标志。读请求前必须改回阻塞，否则会在请求字节到达前得到 WouldBlock，对端看到连接被掐断。
fn blocking_stream(stream: TcpStream) -> TcpStream {
    let _ = stream.set_nonblocking(false);
    stream
}

fn read_http_request(
    stream: &mut TcpStream,
) -> Result<(String, String, HashMap<String, String>, String), std::io::Error> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut req_line = String::new();
    reader.read_line(&mut req_line)?;
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("").to_string();

    let mut headers = HashMap::new();
    let mut content_len = 0usize;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line)?;
        if line == "\r\n" || line == "\n" || line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_string();
            if key == "content-length" {
                content_len = val.parse().unwrap_or(0);
            }
            headers.insert(key, val);
        }
    }

    let mut body_bytes = vec![0u8; content_len];
    if content_len > 0 {
        reader.read_exact(&mut body_bytes)?;
    }
    Ok((
        method,
        path,
        headers,
        String::from_utf8_lossy(&body_bytes).into_owned(),
    ))
}

fn write_http_json(stream: &mut TcpStream, status: u16, body: &Value) {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        410 => "Gone",
        429 => "Too Many Requests",
        _ => "Error",
    };
    let payload = body.to_string();
    let resp = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        payload.len()
    );
    let _ = stream.write_all(resp.as_bytes());
}

#[test]
fn finalization_requires_matching_dispatched_turn_and_releases_only_that_turn() {
    let hub = TestHub::start(
        ":memory:".into(),
        Ed25519KeyPair::from_seed(&[1; 32]).unwrap(),
    )
    .unwrap();
    let mut g = hub.state.lock().unwrap();
    g.store.enqueue_delivery("d", "a", "s", "t", "{}").unwrap();
    let p = json!({"deliveryId":"d","sessionId":"s","turnToken":"t","stopReason":"end_turn","finalText":"ok","truncated":false});
    assert!(accept_finalized(&mut g, "a", p.clone()).is_err());
    g.store
        .persist_before_write_dispatch("d", "c", 1, DispatchCrashPoint::None)
        .unwrap();
    g.cancel_guard.start_turn("a", "s", "t");
    assert!(accept_finalized(&mut g, "b", p.clone()).is_err());
    for field in ["deliveryId", "sessionId", "turnToken", "stopReason"] {
        let mut invalid = p.clone();
        invalid[field] = json!(if field == "stopReason" { "" } else { "other" });
        assert!(accept_finalized(&mut g, "a", invalid).is_err());
    }
    assert!(
        g.store
            .query_room_history_after(&g.room_id, 0)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        g.cancel_guard.evaluate_cancel("a", "s", "t"),
        SerialCancelDecision::ForwardSessionCancel
    );
    let seq = accept_finalized(&mut g, "a", p.clone()).unwrap();
    assert_ne!(
        g.cancel_guard.evaluate_cancel("a", "s", "t"),
        SerialCancelDecision::ForwardSessionCancel
    );
    g.cancel_guard.start_turn("a", "s", "next");
    assert_eq!(accept_finalized(&mut g, "a", p).unwrap(), seq);
    assert_eq!(
        g.cancel_guard.evaluate_cancel("a", "s", "next"),
        SerialCancelDecision::ForwardSessionCancel
    );
}
