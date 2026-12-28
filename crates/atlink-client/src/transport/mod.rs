//! 同步阻塞动态发现、WebSocket 反向拨号、§3.4 严格重连序、Pong 心跳自检、
//! 3 秒落盘 ACK、分片重组与权限审批单飞六检引擎（零 Tokio）。

mod activity;
mod session_controls;
use atlink_core::wire::{
    CAP_PERMISSION_PREVIEW, METHOD_STEER,
    ext::{METHOD_SESSION_CONTROLS, METHOD_SESSION_SET_CONTROL},
};
mod control;
use atlink_core::wire::ext::{CAP_BRIEFINGS_FOLLOWUP, PREPARE_FOLLOWUP};
pub mod worker;

use crate::backend::{AgentBackend, BackendPermissionRequest, CancelHandle};
use crate::bind::{
    build_blocking_http_agent, build_domain_fence, ensure_rustls_ring_provider,
    post_json_with_bearer,
};
use crate::error::ClientError;
use crate::storage::{BoundIdentity, LocalLedger, generate_random_hex_id};
use crate::transport::worker::{
    WorkerCommand, WorkerHandle, WorkerHeartbeat, WorkerOutbound, now_epoch_ms,
    spawn_backend_worker,
};
use atlink_core::{
    AcpPermissionOutcome, AcpPermissionResponse, ChunkReassembler, ClientConfig, ConflictPolicy,
    DEFAULT_FINAL_TEXT_MAX_BYTES, DeliveryAckStatus, DomainFence, Ed25519KeyPair, Ed25519Signature,
    ErrorDisposition, FrameChunk, HttpEndpointKind, JsonRpcFrame, JsonRpcId, LocalAckDecision,
    LocalDecisionSource, OutboundScrubber, PROTOCOL_VERSION, PendingPermissionSlot,
    PermRequestSignInput, PermissionPolicy, PermissionSingleFlight, RedactedSecret,
    RemotePermissionApproval, canonical_json, classify_http_error, classify_ws_close,
    crypto::sign_permission_request,
    filter_outbound_permission_options, sha256_hex_lower, split_into_chunks,
    wire::{
        CAP_DELIVERY_FINALIZED, CAP_FRAME_CHUNK, CAP_MAINTENANCE_DRAIN, CAP_PROJECTS_LIST,
        ClientSoftwareInfo, DeliveryAckParams, DrainState, EndpointDiscoveryRequest,
        EndpointDiscoveryResponse, JSONRPC_INVALID_PARAMS, JSONRPC_METHOD_NOT_FOUND,
        LifecycleDrainParams, LifecycleDrainResult, LifecycleReadyParams, META_APPROVAL_KEY_ID,
        META_APPROVAL_SIG, META_EXPIRES_AT_MS, META_HOST_SIG_BASE64, META_SUMMARY_SHA256,
        METHOD_DELIVERY_ACK, METHOD_FRAME_CHUNK, METHOD_LIFECYCLE_DRAIN, METHOD_LIFECYCLE_READY,
        METHOD_PERMISSION_RESOLVED, METHOD_PROJECTS_LIST, METHOD_SESSIONS_LIST,
        METHOD_TURN_FINALIZED, PermissionResolvedParams, TurnFinalizedParams,
        drain_generation_accepts,
    },
};
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::io::ErrorKind;
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::thread;
use std::time::{Duration, Instant};
use tungstenite::client::IntoClientRequest;
use tungstenite::http::header::{AUTHORIZATION, HeaderValue};
use tungstenite::protocol::WebSocketConfig;
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, WebSocket};

type ClientWs = WebSocket<MaybeTlsStream<TcpStream>>;
type HeartbeatHook = Arc<dyn Fn(&WorkerHeartbeat) + Send + Sync>;

/// 本地 TUI/Workbench 抢答权限事件（供单飞封口与双发 `$/cancel_request` + `_cn.at/permission/resolved`）。
#[derive(Debug, Clone)]
pub struct LocalPermissionCommand {
    pub perm_request_id: String,
    pub option_id: String,
    pub source: LocalDecisionSource,
}

/// 反向拨号运行配置。
#[derive(Debug, Clone)]
pub struct ReverseDialConfig {
    pub reload: Arc<AtomicBool>,
    pub state_dir: PathBuf,
    pub software: ClientSoftwareInfo,
    pub conflict_policy: ConflictPolicy,
    pub permission_policy: PermissionPolicy,
    pub scrubber: OutboundScrubber,
    pub queue_capacity: usize,
    pub final_text_max_bytes: usize,
    pub allow_loopback: bool,
    /// 多助手时点名实例。为空则在根凭据或唯一实例之间选择。
    pub instance_key: Option<String>,
    pub max_reconnect_attempts: Option<u32>,
    pub worker_heartbeat_stale_ms_override: Option<u64>,
}

impl ReverseDialConfig {
    /// 创建带默认安全参数的反向拨号配置。
    pub fn new(
        state_dir: PathBuf,
        software: ClientSoftwareInfo,
        scrubber: OutboundScrubber,
    ) -> Self {
        Self {
            reload: Default::default(),
            state_dir,
            software,
            conflict_policy: ConflictPolicy::Reject,
            permission_policy: PermissionPolicy::default(),
            scrubber,
            queue_capacity: 16,
            final_text_max_bytes: DEFAULT_FINAL_TEXT_MAX_BYTES,
            allow_loopback: false,
            instance_key: None,
            max_reconnect_attempts: None,
            worker_heartbeat_stale_ms_override: None,
        }
    }
}

/// 动态发现端点：携带 `Authorization: Bearer <agentToken>`，强制围栏与 `clientConfig` Clamp。
pub fn discover_endpoint(
    http: &ureq::Agent,
    fence: &DomainFence,
    identity: &BoundIdentity,
    ledger: &LocalLedger,
    conflict_policy: ConflictPolicy,
    software: &ClientSoftwareInfo,
) -> Result<(EndpointDiscoveryResponse, ClientConfig), ClientError> {
    let token = identity.require_agent_token()?;
    fence.validate_machine_http_endpoint(&identity.discovery_url)?;

    let req = EndpointDiscoveryRequest {
        protocol: PROTOCOL_VERSION.to_string(),
        ledger_id: ledger.ledger_id()?,
        last_committed_lease_epoch: ledger.last_committed_lease_epoch()?,
        instance_id: identity.instance_id.clone(),
        conflict_policy,
        agent_software: software.clone(),
    };
    let resp: EndpointDiscoveryResponse = post_json_with_bearer(
        http,
        &identity.discovery_url,
        token,
        &req,
        HttpEndpointKind::Discovery,
    )?;

    fence.validate_machine_ws_endpoint(&resp.ws_url)?;
    let clamped = resp.client_config.clamped();
    Ok((resp, clamped))
}

/// 携带 `Authorization: Bearer <connectTicket>` 发起同步阻塞 WebSocket 握手。
pub fn connect_websocket(
    ws_url: &str,
    connect_ticket: &RedactedSecret,
    clamped_config: ClientConfig,
    candidate_lease_epoch: u64,
) -> Result<(ClientWs, u64), ClientError> {
    ensure_rustls_ring_provider();
    let mut request = ws_url
        .into_client_request()
        .map_err(|e| ClientError::HttpTransport(format!("构造 WS 请求失败：{e}")))?;
    let auth_val = HeaderValue::from_str(&connect_ticket.bearer_header_value())
        .map_err(|_| ClientError::MissingCredentials("connectTicket 含非法请求头字符"))?;
    request.headers_mut().insert(AUTHORIZATION, auth_val);

    let max_bytes = clamped_config.max_frame_bytes as usize;
    let mut ws_cfg = WebSocketConfig::default();
    ws_cfg.max_frame_size = Some(max_bytes);
    ws_cfg.max_message_size = Some(max_bytes);

    let (mut ws, response) = tungstenite::client::connect_with_config(request, Some(ws_cfg), 0)
        .map_err(classify_connect_err)?;

    let committed_epoch = response
        .headers()
        .get("x-atlink-lease-epoch")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(candidate_lease_epoch);

    set_ws_timeouts(
        &mut ws,
        Duration::from_millis(clamped_config.pong_timeout_ms),
    )?;
    Ok((ws, committed_epoch))
}

/// 反向拨号客户端运行器（含断线退避重连、短票换新与长期凭据吊销 Fail-Closed 隔离）。
pub struct ReverseDialRunner {
    config: ReverseDialConfig,
    shutdown: Arc<AtomicBool>,
    online: Option<Arc<AtomicBool>>,
    drain: Option<Arc<AtomicBool>>,
    local_perm_rx: Option<Receiver<LocalPermissionCommand>>,
    test_heartbeat_hook: Option<HeartbeatHook>,
}

impl ReverseDialRunner {
    /// 创建运行器实例。
    pub fn new(config: ReverseDialConfig, shutdown: Arc<AtomicBool>) -> Self {
        Self {
            config,
            shutdown,
            online: None,
            drain: None,
            local_perm_rx: None,
            test_heartbeat_hook: None,
        }
    }

    pub fn with_reload_flag(mut self, flag: Arc<AtomicBool>) -> Self {
        self.config.reload = flag;
        self
    }

    /// 绑定在线状态标志：`lifecycle/ready` 发出后置 `true`，断连或退出时自动重置为 `false`。
    pub fn with_online_flag(mut self, online: Arc<AtomicBool>) -> Self {
        self.online = Some(online);
        self
    }

    /// 绑定排空协商标志：双方声明 `cn.at/maintenance.drain` 后置 `true`，断连时重置。
    pub fn with_drain_flag(mut self, drain: Arc<AtomicBool>) -> Self {
        self.drain = Some(drain);
        self
    }

    /// 绑定本地 TUI/Workbench 抢答权限通道（用于单飞双发验证）。
    pub fn with_local_permission_rx(mut self, rx: Receiver<LocalPermissionCommand>) -> Self {
        self.local_perm_rx = Some(rx);
        self
    }

    /// 仅供测试注入：暴露 Worker 心跳句柄以验证假活自断。
    pub fn with_test_heartbeat_hook(mut self, hook: HeartbeatHook) -> Self {
        self.test_heartbeat_hook = Some(hook);
        self
    }

    /// 阻塞运行反向拨号主循环直至显式关闭、达到重试上限或触发不可恢复终止策略。
    pub fn run(&mut self, backend: Box<dyn AgentBackend>) -> Result<(), ClientError> {
        let cred = crate::storage::credential_dir(
            &self.config.state_dir,
            self.config.instance_key.as_deref(),
        )?;
        self.config.state_dir = cred;
        let mut identity = BoundIdentity::load_from_dir(&self.config.state_dir)?;
        let host_kp = identity.host_keypair()?;
        let fence = build_domain_fence(&identity.hub_url, self.config.allow_loopback)?;
        let mut ledger = LocalLedger::open(&self.config.state_dir, &identity.ledger_id)?;
        if ledger.ledger_id()? != identity.ledger_id {
            return Err(ClientError::BindFailed(
                "本机记录和当前连接对不上，请重新接入这台电脑。".into(),
            ));
        }
        let http = build_blocking_http_agent();

        let cancel_handle = backend.cancel_handle();
        let worker = spawn_backend_worker(
            backend,
            self.config.scrubber.clone(),
            self.config.queue_capacity,
            self.config.final_text_max_bytes,
        );
        if let Some(hook) = &self.test_heartbeat_hook {
            hook(&worker.heartbeat);
        }

        let result = self.reconnect_loop(
            &http,
            &fence,
            &mut identity,
            &host_kp,
            &mut ledger,
            &worker,
            cancel_handle,
        );
        worker.shutdown();
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn reconnect_loop(
        &mut self,
        http: &ureq::Agent,
        fence: &DomainFence,
        identity: &mut BoundIdentity,
        host_kp: &Ed25519KeyPair,
        ledger: &mut LocalLedger,
        worker: &WorkerHandle,
        cancel_handle: Arc<dyn CancelHandle>,
    ) -> Result<(), ClientError> {
        let mut attempts: u32 = 0;
        let mut failures: u32 = 0;
        let mut active_sessions: HashSet<String> = HashSet::new();
        let mut last_cfg = ClientConfig::default();

        while !self.shutdown.load(Ordering::Acquire) {
            if self.config.reload.load(Ordering::Acquire)
                && !worker.active_turn.load(Ordering::Acquire)
                && ledger.known_in_flight_deliveries()?.is_empty()
            {
                return Ok(());
            }
            if let Some(max) = self.config.max_reconnect_attempts
                && attempts >= max
            {
                return Ok(());
            }
            attempts += 1;

            let step = self.connect_and_serve_once(
                http,
                fence,
                identity,
                host_kp,
                ledger,
                worker,
                &cancel_handle,
                &mut active_sessions,
                &mut last_cfg,
                &mut failures,
            );
            match step {
                Ok(()) => return Ok(()),
                Err(err) => match disposition_of(&err) {
                    ErrorDisposition::RefreshTicket => continue,
                    ErrorDisposition::FailClosedRevoked => {
                        for sid in &active_sessions {
                            cancel_handle.cancel_session(sid);
                        }
                        identity.clear_agent_token_and_save(&self.config.state_dir)?;
                        crate::registry::mark_instance_revoked_if_registered(
                            &self.config.state_dir,
                            &identity.agent_id,
                        );
                        return Err(err);
                    }
                    ErrorDisposition::StopPreserveCredentials => return Err(err),
                    ErrorDisposition::RetryWithBackoff => {
                        if let Some(max) = self.config.max_reconnect_attempts
                            && attempts >= max
                        {
                            return Err(err);
                        }
                        failures = failures.saturating_add(1);
                        let delay = compute_backoff_ms(last_cfg, failures);
                        sleep_shutdown_interruptible(delay, &self.shutdown);
                    }
                },
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn connect_and_serve_once(
        &mut self,
        http: &ureq::Agent,
        fence: &DomainFence,
        identity: &BoundIdentity,
        host_kp: &Ed25519KeyPair,
        ledger: &mut LocalLedger,
        worker: &WorkerHandle,
        cancel_handle: &Arc<dyn CancelHandle>,
        active_sessions: &mut HashSet<String>,
        last_cfg: &mut ClientConfig,
        failures: &mut u32,
    ) -> Result<(), ClientError> {
        let (disc, clamped) = discover_endpoint(
            http,
            fence,
            identity,
            ledger,
            self.config.conflict_policy,
            &self.config.software,
        )?;
        *last_cfg = clamped;

        let (ws, committed_epoch) = connect_websocket(
            &disc.ws_url,
            &disc.connect_ticket,
            clamped,
            disc.candidate_lease_epoch,
        )?;
        // 握手生效瞬间原子持久化 lastCommittedLeaseEpoch（规范 §3.3）
        ledger.commit_lease_epoch(committed_epoch)?;

        let mut session = ActiveWsSession::new(
            ws,
            clamped,
            identity,
            host_kp,
            ledger,
            worker,
            cancel_handle,
            active_sessions,
            &self.config,
            &self.shutdown,
            self.online.as_deref(),
            self.drain.as_deref(),
            self.local_perm_rx.as_ref(),
        );
        session.run_strict_lifecycle(failures)
    }
}

struct ActiveWsSession<'a> {
    ws: ClientWs,
    last_received: Instant,
    last_probe: Instant,
    clamped: ClientConfig,
    identity: &'a BoundIdentity,
    host_kp: &'a Ed25519KeyPair,
    ledger: &'a mut LocalLedger,
    worker: &'a WorkerHandle,
    cancel_handle: &'a Arc<dyn CancelHandle>,
    active_sessions: &'a mut HashSet<String>,
    config: &'a ReverseDialConfig,
    shutdown: &'a Arc<AtomicBool>,
    online: Option<&'a AtomicBool>,
    drain: Option<&'a AtomicBool>,
    local_perm_rx: Option<&'a Receiver<LocalPermissionCommand>>,
    reassembler: ChunkReassembler,
    perm_sf: PermissionSingleFlight,
    pending_perm_replies: HashMap<String, (JsonRpcId, SyncSender<Result<String, ClientError>>)>,
    pending_perm_by_rpc: HashMap<String, String>,
    pending_finalized_rpcs: HashMap<String, String>,
    next_rpc_seq: u64,
    control: control::Control,
    activity: Option<activity::ActivityPump>,
    extensions: session_controls::Extensions,
    chunking_negotiated: bool,
    drain_negotiated: bool,
    draining: bool,
    drain_generation: u64,
}

impl<'a> ActiveWsSession<'a> {
    #[allow(clippy::too_many_arguments)]
    fn new(
        ws: ClientWs,
        clamped: ClientConfig,
        identity: &'a BoundIdentity,
        host_kp: &'a Ed25519KeyPair,
        ledger: &'a mut LocalLedger,
        worker: &'a WorkerHandle,
        cancel_handle: &'a Arc<dyn CancelHandle>,
        active_sessions: &'a mut HashSet<String>,
        config: &'a ReverseDialConfig,
        shutdown: &'a Arc<AtomicBool>,
        online: Option<&'a AtomicBool>,
        drain: Option<&'a AtomicBool>,
        local_perm_rx: Option<&'a Receiver<LocalPermissionCommand>>,
    ) -> Self {
        Self {
            ws,
            last_received: Instant::now(),
            last_probe: Instant::now(),
            clamped,
            identity,
            host_kp,
            ledger,
            worker,
            cancel_handle,
            active_sessions,
            config,
            shutdown,
            online,
            drain,
            local_perm_rx,
            reassembler: ChunkReassembler::new(
                atlink_core::wire::max_reassembled_bytes_for_frame_limit(
                    clamped.max_frame_bytes as usize,
                ),
            ),
            perm_sf: PermissionSingleFlight::default(),
            pending_perm_replies: HashMap::new(),
            pending_perm_by_rpc: HashMap::new(),
            pending_finalized_rpcs: HashMap::new(),
            next_rpc_seq: 1,
            control: Default::default(),
            activity: None,
            extensions: Default::default(),
            chunking_negotiated: false,
            drain_negotiated: false,
            draining: false,
            drain_generation: 0,
        }
    }

    /// 严格按规范 §3.4 执行重连序：
    /// 1. WS 握手完成（已持久化 `lastCommittedLeaseEpoch`）；
    /// 2. 响应 `initialize`；
    /// 3. 补交本地未确认 `_cn.at/turn/finalized` 并等待确认；
    /// 4. 汇报活跃会话（禁向 Hub 重灌历史）；
    /// 5. 发送 `_cn.at/lifecycle/ready` 后开放新投递。
    fn run_strict_lifecycle(&mut self, failures: &mut u32) -> Result<(), ClientError> {
        let _session_guard = SessionGuard {
            online: self.online,
            drain: self.drain,
        };
        self.await_and_handle_initialize()?;
        self.resubmit_pending_finalized_before_ready()?;
        self.send_lifecycle_ready()?;
        // 只对连续失败退避，历史上成功的连接不能让下一次断线多等一分钟。
        *failures = 0;
        if let Some(flag) = self.online {
            flag.store(true, Ordering::Release);
        }

        while !self.shutdown.load(Ordering::Acquire) {
            self.drain_worker_outbound()?;
            if self.config.reload.load(Ordering::Acquire)
                && !self.worker.active_turn.load(Ordering::Acquire)
                && self.pending_finalized_rpcs.is_empty()
                && self.ledger.known_in_flight_deliveries()?.is_empty()
            {
                break;
            }
            self.drain_local_permissions()?;
            self.drain_control()?;
            self.pump_activity()?;
            if let Some(frame) = self.read_next_frame_poll()? {
                self.dispatch_inbound_frame(frame)?;
            }
        }
        let _ = self.ws.close(None);
        Ok(())
    }

    fn await_and_handle_initialize(&mut self) -> Result<(), ClientError> {
        while !self.shutdown.load(Ordering::Acquire) {
            let Some(frame) = self.read_next_frame_poll()? else {
                continue;
            };
            if frame.method.as_deref() == Some("initialize") {
                let id = frame
                    .id
                    .ok_or_else(|| ClientError::Backend("initialize 请求缺少 id".into()))?;
                let mut params = frame.params.unwrap_or_else(|| json!({}));
                let recipient = activity::take_recipient(&mut params);
                let peer = params.clone();
                self.chunking_negotiated = params
                    .pointer("/clientCapabilities/_meta/cn.at~1frame.chunk")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let result = self
                    .call_worker_sync(|reply_tx| WorkerCommand::Initialize { params, reply_tx })?;
                let mut enriched = attach_atlink_agent_meta(
                    result,
                    self.config.scrubber.path_mapper().has_projects(),
                );
                self.drain_negotiated = drain_caps_negotiated(&peer, &enriched);
                if let Some(flag) = self.drain {
                    flag.store(self.drain_negotiated, Ordering::Release);
                }
                self.prepare_activity(recipient, &mut enriched)?;
                self.configure_control(&peer, &mut enriched);
                self.configure_session_extensions(&peer, &mut enriched);
                self.send_json_frame(&JsonRpcFrame::success(id, enriched))?;
                return Ok(());
            }
        }
        Ok(())
    }

    fn resubmit_pending_finalized_before_ready(&mut self) -> Result<(), ClientError> {
        let pending = self.ledger.list_pending_finalized()?;
        for item in pending {
            let rpc_id = self.alloc_client_rpc_id("fin");
            let rpc_key = rpc_id.as_key_string();
            let delivery_id = item.delivery_id.clone();
            self.pending_finalized_rpcs
                .insert(rpc_key.clone(), delivery_id.clone());
            let frame =
                JsonRpcFrame::request(rpc_id, METHOD_TURN_FINALIZED, serde_json::to_value(&item)?);
            self.send_json_frame(&frame)?;

            while self.pending_finalized_rpcs.contains_key(&rpc_key) {
                if self.shutdown.load(Ordering::Acquire) {
                    return Ok(());
                }
                if let Some(in_frame) = self.read_next_frame_poll()? {
                    self.handle_response_or_control(in_frame)?;
                }
            }
        }
        Ok(())
    }

    fn send_lifecycle_ready(&mut self) -> Result<(), ClientError> {
        let params = LifecycleReadyParams {
            ledger_id: self.ledger.ledger_id()?,
            last_committed_lease_epoch: self.ledger.last_committed_lease_epoch()?,
            last_acked_seq: self.ledger.last_acked_seq()?,
            known_in_flight_deliveries: self.ledger.known_in_flight_deliveries()?,
            active_sessions: self.active_sessions.iter().cloned().collect(),
        };
        let frame =
            JsonRpcFrame::notification(METHOD_LIFECYCLE_READY, serde_json::to_value(&params)?);
        self.send_json_frame(&frame)
    }

    fn dispatch_inbound_frame(&mut self, frame: JsonRpcFrame) -> Result<(), ClientError> {
        if frame.method.is_none() {
            return self.handle_response_or_control(frame);
        }
        match frame.method.as_deref().unwrap_or("") {
            METHOD_SESSION_CONTROLS | METHOD_SESSION_SET_CONTROL | METHOD_STEER => {
                self.session_extension(frame)
            }
            PREPARE_FOLLOWUP => {
                if let Some(id) = frame.id.clone()
                    && self.reject_if_draining(id)?
                {
                    return Ok(());
                }
                self.handle_control(frame)
            }
            method if atlink_core::wire::ext::scoped_method(method) => self.handle_control(frame),
            "session/new" => self.handle_session_create(frame),
            "session/load" | "session/resume" => self.handle_session_load_or_resume(frame),
            "session/prompt" => self.handle_session_prompt(frame),
            METHOD_PROJECTS_LIST => self.handle_projects_list(frame),
            METHOD_SESSIONS_LIST => self.handle_sessions_list(frame),
            METHOD_LIFECYCLE_DRAIN => self.handle_lifecycle_drain(frame),
            "session/cancel" => {
                if let Some(sid) = frame
                    .params
                    .as_ref()
                    .and_then(|p| p.get("sessionId"))
                    .and_then(Value::as_str)
                {
                    self.extensions.cancel(sid);
                    self.cancel_handle.cancel_session(sid);
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn handle_lifecycle_drain(&mut self, frame: JsonRpcFrame) -> Result<(), ClientError> {
        let Some(id) = frame.id else { return Ok(()) };
        if !self.drain_negotiated {
            return self.send_json_frame(&JsonRpcFrame::error(
                Some(id),
                JSONRPC_METHOD_NOT_FOUND,
                "drain_unsupported",
            ));
        }
        let params: LifecycleDrainParams = match frame.params {
            Some(value) => serde_json::from_value(value).unwrap_or(LifecycleDrainParams {
                drain_id: String::new(),
                generation: 0,
                deadline_ms: 0,
                reason: String::new(),
            }),
            None => LifecycleDrainParams {
                drain_id: String::new(),
                generation: 0,
                deadline_ms: 0,
                reason: String::new(),
            },
        };
        if !params.valid() {
            return self.send_json_frame(&JsonRpcFrame::error(
                Some(id),
                JSONRPC_INVALID_PARAMS,
                "invalid_drain",
            ));
        }
        if !drain_generation_accepts(self.drain_generation, params.generation) {
            return self.send_json_frame(&JsonRpcFrame::error(
                Some(id),
                JSONRPC_INVALID_PARAMS,
                "stale_drain_generation",
            ));
        }
        self.draining = true;
        self.drain_generation = params.generation;
        let in_flight = self.ledger.known_in_flight_deliveries()?.len() as u32;
        let result = LifecycleDrainResult {
            drain_id: params.drain_id.clone(),
            generation: params.generation,
            state: DrainState::Draining,
            in_flight_deliveries: in_flight,
        };
        self.send_json_frame(&JsonRpcFrame::success(id, serde_json::to_value(&result)?))
    }

    fn reject_if_draining(&mut self, id: JsonRpcId) -> Result<bool, ClientError> {
        if !self.draining && !self.config.reload.load(Ordering::Acquire) {
            return Ok(false);
        }
        self.send_json_frame(&JsonRpcFrame::error(Some(id), 409, "drain_in_progress"))?;
        Ok(true)
    }

    fn handle_session_create(&mut self, frame: JsonRpcFrame) -> Result<(), ClientError> {
        let Some(id) = frame.id else { return Ok(()) };
        if self.reject_if_draining(id.clone())? {
            return Ok(());
        }
        let mut params = frame.params.unwrap_or_else(|| json!({}));
        if let Err(err) = rewrite_virtual_cwd(&mut params, &self.config.scrubber) {
            return self.send_json_frame(&JsonRpcFrame::error(
                Some(id),
                JSONRPC_INVALID_PARAMS,
                err.to_string(),
            ));
        }
        match self.call_worker_sync(|reply_tx| WorkerCommand::CreateSession { params, reply_tx }) {
            Ok(result) => {
                if let Some(sid) = result.get("sessionId").and_then(Value::as_str) {
                    self.active_sessions.insert(sid.to_string());
                }
                self.send_json_frame(&JsonRpcFrame::success(
                    id,
                    self.config.scrubber.scrub_json(&result),
                ))
            }
            Err(err) => self.send_json_frame(&JsonRpcFrame::error(
                Some(id),
                -32000,
                self.config.scrubber.scrub_text(&err.to_string()),
            )),
        }
    }

    fn handle_session_load_or_resume(&mut self, frame: JsonRpcFrame) -> Result<(), ClientError> {
        let Some(id) = frame.id else { return Ok(()) };
        if self.reject_if_draining(id.clone())? {
            return Ok(());
        }
        let method = frame.method.unwrap_or_default();
        let mut params = frame.params.unwrap_or_else(|| json!({}));
        let Some(target) = params["sessionId"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned)
        else {
            return self.send_json_frame(&JsonRpcFrame::error(
                Some(id),
                JSONRPC_INVALID_PARAMS,
                "missing_session_id",
            ));
        };
        if params.get("cwd").is_some()
            && let Err(err) = rewrite_virtual_cwd(&mut params, &self.config.scrubber)
        {
            return self.send_json_frame(&JsonRpcFrame::error(
                Some(id),
                JSONRPC_INVALID_PARAMS,
                err.to_string(),
            ));
        }
        match self.call_worker_sync(|reply_tx| WorkerCommand::LoadOrResumeSession {
            method,
            params,
            reply_tx,
        }) {
            Ok(result) => {
                // 标准 load 可省略回显；有回显时绝不接受重定向。
                if result.get("sessionId").is_some_and(|v| v != &target) {
                    return self.send_json_frame(&JsonRpcFrame::error(
                        Some(id),
                        -32000,
                        "session_mismatch",
                    ));
                }
                self.active_sessions.insert(target);
                self.send_json_frame(&JsonRpcFrame::success(
                    id,
                    self.config.scrubber.scrub_json(&result),
                ))
            }
            Err(err) => self.send_json_frame(&JsonRpcFrame::error(
                Some(id),
                -32000,
                self.config.scrubber.scrub_text(&err.to_string()),
            )),
        }
    }

    fn handle_projects_list(&mut self, frame: JsonRpcFrame) -> Result<(), ClientError> {
        let Some(id) = frame.id else { return Ok(()) };
        let res = self.call_worker_typed(|reply_tx| WorkerCommand::ListProjects { reply_tx });
        match res {
            Ok(Some(projects)) => {
                let payload = self
                    .config
                    .scrubber
                    .scrub_json(&json!({ "projects": projects }));
                self.send_json_frame(&JsonRpcFrame::success(id, payload))
            }
            Ok(None) => {
                let projects = self.config.scrubber.path_mapper().list_virtual_projects();
                self.send_json_frame(&JsonRpcFrame::success(id, json!({ "projects": projects })))
            }
            Err(err) => self.send_json_frame(&JsonRpcFrame::error(
                Some(id),
                -32000,
                self.config.scrubber.scrub_text(&err.to_string()),
            )),
        }
    }

    fn handle_sessions_list(&mut self, frame: JsonRpcFrame) -> Result<(), ClientError> {
        let Some(id) = frame.id else { return Ok(()) };
        let mut params = frame.params.unwrap_or_else(|| json!({}));
        if let Err(err) = rewrite_virtual_cwd(&mut params, &self.config.scrubber) {
            return self.send_json_frame(&JsonRpcFrame::error(
                Some(id),
                JSONRPC_INVALID_PARAMS,
                err.to_string(),
            ));
        }
        let host_cwd = params
            .get("cwd")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        match self.call_worker_typed(|reply_tx| WorkerCommand::ListSessions {
            cwd: host_cwd,
            reply_tx,
        }) {
            Ok(Some(mut sessions)) => {
                for item in &mut sessions {
                    if let Some(title) = item.title.take() {
                        item.title = Some(self.config.scrubber.scrub_text(&title));
                    }
                }
                self.send_json_frame(&JsonRpcFrame::success(id, json!({ "sessions": sessions })))
            }
            Ok(None) => self.send_json_frame(&JsonRpcFrame::error(
                Some(id),
                JSONRPC_METHOD_NOT_FOUND,
                "backend does not support _cn.at/sessions/list",
            )),
            Err(err) => self.send_json_frame(&JsonRpcFrame::error(
                Some(id),
                -32000,
                self.config.scrubber.scrub_text(&err.to_string()),
            )),
        }
    }

    /// 处理 `session/prompt`：先查去重账本、占队列槽并 SQLite `synchronous=FULL` 落盘，
    /// 提交成功后才准回发 `_cn.at/delivery/ack`（AL-I7）。
    fn handle_session_prompt(&mut self, frame: JsonRpcFrame) -> Result<(), ClientError> {
        let Some(id) = frame.id else { return Ok(()) };
        let params = frame.params.unwrap_or_else(|| json!({}));
        let Some((delivery_id, session_id, turn_token)) = prompt_identity(&params, &id) else {
            return self.send_json_frame(&JsonRpcFrame::error(
                Some(id),
                JSONRPC_INVALID_PARAMS,
                "invalid_prompt_identity",
            ));
        };
        if self.reject_if_draining(id.clone())? {
            return Ok(());
        }
        let active_running = self.worker.active_turn.load(Ordering::Acquire);
        let followup = params["_meta"].get(CAP_BRIEFINGS_FOLLOWUP).is_some();
        if followup && !self.control.followup {
            return self.send_json_frame(&JsonRpcFrame::error(
                Some(id),
                403,
                "followup_not_authorized",
            ));
        }
        let ack_decision = self.ledger.reserve_scoped(
            &delivery_id,
            &session_id,
            &turn_token,
            self.config.queue_capacity,
            active_running,
            now_epoch_ms(),
            followup,
        )?;

        let (status, reason) = match &ack_decision {
            LocalAckDecision::Accepted => (DeliveryAckStatus::Accepted, None),
            LocalAckDecision::BusyQueued => (DeliveryAckStatus::BusyQueued, None),
            LocalAckDecision::Duplicate => (DeliveryAckStatus::Duplicate, None),
            LocalAckDecision::Rejected { reason } => {
                (DeliveryAckStatus::Rejected, Some((*reason).to_string()))
            }
        };
        let ack_params = DeliveryAckParams {
            delivery_id: delivery_id.clone(),
            status,
            reason,
        };
        self.send_json_frame(&JsonRpcFrame::notification(
            METHOD_DELIVERY_ACK,
            serde_json::to_value(&ack_params)?,
        ))?;

        match ack_decision {
            LocalAckDecision::Accepted | LocalAckDecision::BusyQueued => {
                self.extensions.admit(&session_id, &turn_token);
                self.worker
                    .cmd_tx
                    .send(WorkerCommand::RunPrompt {
                        rpc_id: id,
                        delivery_id,
                        session_id,
                        turn_token,
                        params,
                    })
                    .map_err(|_| ClientError::Backend("Worker 通道已断开".into()))?;
            }
            LocalAckDecision::Duplicate => {
                self.send_json_frame(&JsonRpcFrame::error(Some(id), -32001, "duplicate_delivery"))?;
            }
            LocalAckDecision::Rejected { reason } => {
                self.send_json_frame(&JsonRpcFrame::error(Some(id), -32002, reason))?;
            }
        }
        Ok(())
    }

    fn drain_worker_outbound(&mut self) -> Result<(), ClientError> {
        while let Ok(item) = self.worker.outbound_rx.try_recv() {
            match item {
                WorkerOutbound::SessionUpdate(clean) => {
                    self.send_json_frame(&JsonRpcFrame::notification("session/update", clean))?;
                }
                WorkerOutbound::PermissionRequest {
                    request,
                    reply_tx,
                    expires_at_ms,
                } => {
                    self.emit_signed_permission_request(request, expires_at_ms, reply_tx)?;
                }
                WorkerOutbound::PromptCompleted { rpc_id, finalized } => {
                    self.extensions
                        .finish(&finalized.session_id, &finalized.turn_token);
                    self.persist_and_emit_turn_finalized(rpc_id, finalized)?;
                }
                WorkerOutbound::PromptFailed {
                    rpc_id,
                    delivery_id,
                    message,
                } => {
                    // 标记失败释放 SQLite 队列槽位，保留去重记录且不污染 known_in_flight
                    self.ledger.mark_failed(&delivery_id)?;
                    self.send_json_frame(&JsonRpcFrame::error(Some(rpc_id), -32000, message))?;
                }
            }
        }
        Ok(())
    }

    fn persist_and_emit_turn_finalized(
        &mut self,
        prompt_rpc_id: JsonRpcId,
        finalized: TurnFinalizedParams,
    ) -> Result<(), ClientError> {
        // 先原子落盘 pending_finalized 并释放队列槽位，再回发 stopReason 与 _cn.at/turn/finalized
        self.ledger
            .mark_completed_and_queue_finalized(&finalized, now_epoch_ms())?;

        self.send_json_frame(&JsonRpcFrame::success(
            prompt_rpc_id,
            json!({ "stopReason": finalized.stop_reason }),
        ))?;

        let fin_rpc_id = self.alloc_client_rpc_id("fin");
        self.pending_finalized_rpcs
            .insert(fin_rpc_id.as_key_string(), finalized.delivery_id.clone());
        let fin_frame = JsonRpcFrame::request(
            fin_rpc_id,
            METHOD_TURN_FINALIZED,
            serde_json::to_value(&finalized)?,
        );
        self.send_json_frame(&fin_frame)
    }

    fn permission_display(
        &self,
        req: &BackendPermissionRequest,
    ) -> (
        Vec<atlink_core::PermissionOption>,
        String,
        Option<atlink_core::wire::PermissionPreview>,
        String,
    ) {
        let mut filtered = filter_outbound_permission_options(&req.options);
        let scrubber = &self.config.scrubber;
        for o in &mut filtered {
            o.name = scrubber.action_label(&o.name, 128);
        }
        let clean_summary = scrubber.action_label(&req.summary_text, 512);
        let preview = self.extensions.preview.then(|| {
            let input = req.raw_input.as_ref().unwrap_or(&Value::Null);
            scrubber.permission_preview(
                &req.summary_text,
                input,
                req.perm_request_id.as_deref().is_some_and(|id| {
                    self.worker
                        .control
                        .as_ref()
                        .is_some_and(|h| h.allow_detail_preview(id))
                }),
            )
        });
        let summary_sha = preview.as_ref().map_or_else(
            || sha256_hex_lower(clean_summary.as_bytes()),
            |p| sha256_hex_lower(&p.summary_bytes(&clean_summary)),
        );
        (filtered, clean_summary, preview, summary_sha)
    }

    fn emit_signed_permission_request(
        &mut self,
        req: BackendPermissionRequest,
        expires_at_ms: u64,
        reply_tx: SyncSender<Result<String, ClientError>>,
    ) -> Result<(), ClientError> {
        let (filtered, clean_summary, preview, summary_sha) = self.permission_display(&req);
        let canonical_opts = canonical_json(&serde_json::to_value(&filtered)?);
        let perm_request_id = match req.perm_request_id.as_deref().map(str::trim) {
            Some(custom) if !custom.is_empty() => custom.to_string(),
            _ => format!("perm-{}", generate_random_hex_id(8)?),
        };
        if now_epoch_ms() >= expires_at_ms {
            let _ = reply_tx.send(Err(ClientError::Backend("等待权限审批超时".into())));
            return Ok(());
        }

        let host_sig = sign_permission_request(
            self.host_kp,
            &PermRequestSignInput {
                agent_id: &self.identity.agent_id,
                session_id: &req.session_id,
                perm_request_id: &perm_request_id,
                tool_call_id: &req.tool_call_id,
                summary_sha256: &summary_sha,
                canonical_options_json: &canonical_opts,
                expires_at_ms,
            },
        )?;

        self.perm_sf.register(PendingPermissionSlot {
            agent_id: self.identity.agent_id.clone(),
            session_id: req.session_id.clone(),
            perm_request_id: perm_request_id.clone(),
            tool_call_id: req.tool_call_id.clone(),
            summary_sha256: summary_sha.clone(),
            allowed_option_ids: filtered.iter().map(|o| o.option_id.clone()).collect(),
            expires_at_ms,
        })?;

        let rpc_id = self.alloc_client_rpc_id("perm");
        self.pending_perm_by_rpc
            .insert(rpc_id.as_key_string(), perm_request_id.clone());
        self.pending_perm_replies
            .insert(perm_request_id.clone(), (rpc_id.clone(), reply_tx));

        let mut params = json!({
            "sessionId": req.session_id,
            "toolCall": {
                "toolCallId": req.tool_call_id,
                "title": clean_summary,
            },
            "options": filtered,
            "_meta": {
                "cn.at/permRequestId": perm_request_id,
                META_HOST_SIG_BASE64: host_sig.to_base64(),
                META_SUMMARY_SHA256: summary_sha,
                META_EXPIRES_AT_MS: expires_at_ms,
            }
        });
        if let Some(p) = preview {
            params["_meta"]["cn.at/preview"] = json!(p);
        }
        self.send_json_frame(&JsonRpcFrame::request(
            rpc_id,
            "session/request_permission",
            params,
        ))
    }

    fn expire_permissions(&mut self) -> Result<(), ClientError> {
        for id in self.perm_sf.expire_pending(now_epoch_ms()) {
            if let Some((rpc, tx)) = self.pending_perm_replies.remove(&id) {
                self.pending_perm_by_rpc.remove(&rpc.as_key_string());
                let _ = tx.send(Err(ClientError::Backend("等待权限审批超时".into())));
                self.send_json_frame(&JsonRpcFrame::notification(
                    "$/cancel_request",
                    json!({"requestId":rpc}),
                ))?;
            }
        }
        Ok(())
    }

    fn drain_local_permissions(&mut self) -> Result<(), ClientError> {
        self.expire_permissions()?;
        let Some(rx) = self.local_perm_rx else {
            return Ok(());
        };
        while let Ok(cmd) = rx.try_recv() {
            self.expire_permissions()?;
            if let Ok(resolved) =
                self.perm_sf
                    .resolve_local(&cmd.perm_request_id, cmd.source, cmd.option_id.clone())
                && let Some((rpc_id, reply_tx)) =
                    self.pending_perm_replies.remove(&cmd.perm_request_id)
            {
                self.pending_perm_by_rpc.remove(&rpc_id.as_key_string());
                let _ = reply_tx.send(Ok(resolved.option_id.clone()));

                // 本机先裁决：双发 `$/cancel_request` + `_cn.at/permission/resolved`（规范 §7.3）
                self.send_json_frame(&JsonRpcFrame::notification(
                    "$/cancel_request",
                    json!({ "requestId": rpc_id }),
                ))?;
                let note = PermissionResolvedParams {
                    perm_request_id: resolved.perm_request_id,
                    option_id: resolved.option_id,
                    resolved_by: format!("{:?}", resolved.source),
                };
                self.send_json_frame(&JsonRpcFrame::notification(
                    METHOD_PERMISSION_RESOLVED,
                    serde_json::to_value(&note)?,
                ))?;
            }
        }
        Ok(())
    }

    fn handle_response_or_control(&mut self, frame: JsonRpcFrame) -> Result<(), ClientError> {
        if frame.method.is_none() && self.activity_reply(&frame)? {
            return Ok(());
        }
        let Some(id) = frame.id else { return Ok(()) };
        let key = id.as_key_string();

        if let Some(delivery_id) = self.pending_finalized_rpcs.get(&key) {
            let result = frame
                .result
                .filter(|_| frame.error.is_none())
                .ok_or_else(|| ClientError::Backend("终态未获确认".into()))?;
            self.ledger.confirm_receipt(delivery_id, &result)?;
            self.pending_finalized_rpcs.remove(&key);
            return Ok(());
        }

        if let Some(perm_req_id) = self.pending_perm_by_rpc.get(&key).cloned() {
            self.handle_remote_permission_response(&key, &perm_req_id, frame.result);
        }
        Ok(())
    }

    fn handle_remote_permission_response(
        &mut self,
        rpc_key: &str,
        perm_req_id: &str,
        result: Option<Value>,
    ) {
        let Some(res_val) = result else {
            return;
        };
        let Ok(parsed) = serde_json::from_value::<AcpPermissionResponse>(res_val) else {
            return;
        };
        let AcpPermissionOutcome::Selected { option_id } = parsed.outcome else {
            if let Some((_, tx)) = self.pending_perm_replies.remove(perm_req_id) {
                self.pending_perm_by_rpc.remove(rpc_key);
                let _ = tx.send(Err(ClientError::Backend("远端取消权限请求".into())));
            }
            return;
        };

        let Some(sig_b64) = parsed.meta.get(META_APPROVAL_SIG).and_then(Value::as_str) else {
            return;
        };
        let Some(key_id) = parsed
            .meta
            .get(META_APPROVAL_KEY_ID)
            .and_then(Value::as_str)
        else {
            return;
        };
        let Some(sum_sha) = parsed.meta.get(META_SUMMARY_SHA256).and_then(Value::as_str) else {
            return;
        };
        let Ok(sig) = Ed25519Signature::from_base64(sig_b64) else {
            return;
        };

        let eval = self.perm_sf.evaluate_remote_approval(
            &RemotePermissionApproval {
                perm_request_id: perm_req_id.to_string(),
                option_id,
                summary_sha256: sum_sha.to_string(),
                key_id: key_id.to_string(),
                approval_sig: sig,
            },
            &self.identity.keyring,
            self.config.permission_policy,
            now_epoch_ms(),
        );
        match eval {
            Ok(approved) => {
                if let Some((_, tx)) = self.pending_perm_replies.remove(perm_req_id) {
                    self.pending_perm_by_rpc.remove(rpc_key);
                    *self.worker.heartbeat.reason.lock().unwrap() =
                        self.identity.keyring.get(&approved.key_id).and_then(|key| {
                            verified_reason(&key.public_key, sig_b64, &parsed.meta)
                        });
                    let _ = tx.send(Ok(approved.option_id));
                }
            }
            Err(atlink_core::PermissionRejection::Expired) => {
                if let Some((_, tx)) = self.pending_perm_replies.remove(perm_req_id) {
                    self.pending_perm_by_rpc.remove(rpc_key);
                    let _ = tx.send(Err(ClientError::Backend("远端权限审批已超时".into())));
                }
            }
            Err(_) => {}
        }
    }

    // 兼容不主动发 Ping 的旧 Hub。正常收到任意帧即证明入站链路可用。
    fn probe_silent_peer(&mut self) -> Result<(), ClientError> {
        let quiet = self.last_received.elapsed();
        if quiet >= Duration::from_millis(self.clamped.pong_timeout_ms) {
            return Err(ClientError::WebSocketClosed {
                code: None,
                reason: "peer_silent".into(),
                disposition: ErrorDisposition::RetryWithBackoff,
            });
        }
        let interval = Duration::from_millis(self.clamped.ping_interval_ms);
        if quiet >= interval && self.last_probe.elapsed() >= interval {
            self.ws
                .send(Message::Ping(Default::default()))
                .map_err(classify_ws_err)?;
            self.last_probe = Instant::now();
        }
        Ok(())
    }

    fn read_next_frame_poll(&mut self) -> Result<Option<JsonRpcFrame>, ClientError> {
        let stale_limit = self
            .config
            .worker_heartbeat_stale_ms_override
            .unwrap_or_else(|| (self.clamped.pong_timeout_ms / 2).max(2_000));

        let received = self.ws.read();
        if received.is_ok() {
            self.last_received = Instant::now();
        }
        match received {
            Ok(Message::Text(text)) => self.decode_text_or_chunk(text.as_str()),
            Ok(Message::Ping(payload)) => {
                // 回 Pong 前强制核对 Worker 心跳，卡死自断（规范 §4.2）
                if !self.worker.heartbeat.is_alive(stale_limit) {
                    let _ = self.ws.close(None);
                    return Err(ClientError::WebSocketClosed {
                        code: None,
                        reason: "worker_heartbeat_stale".into(),
                        disposition: ErrorDisposition::RetryWithBackoff,
                    });
                }
                self.ws
                    .send(Message::Pong(payload))
                    .map_err(classify_ws_err)?;
                Ok(None)
            }
            Ok(Message::Close(frame)) => {
                let code = frame.as_ref().map(|f| u16::from(f.code));
                let reason = frame
                    .as_ref()
                    .map_or_else(String::new, |f| f.reason.to_string());
                let disposition =
                    code.map_or(ErrorDisposition::RetryWithBackoff, classify_ws_close);
                Err(ClientError::WebSocketClosed {
                    code,
                    reason,
                    disposition,
                })
            }
            Ok(_) => Ok(None),
            Err(tungstenite::Error::Io(ref e))
                if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
            {
                self.probe_silent_peer()?;
                Ok(None)
            }
            Err(err) => Err(classify_ws_err(err)),
        }
    }

    fn decode_text_or_chunk(&mut self, text: &str) -> Result<Option<JsonRpcFrame>, ClientError> {
        let frame: JsonRpcFrame = serde_json::from_str(text)?;
        if frame.method.as_deref() == Some(METHOD_FRAME_CHUNK) {
            let chunk_val = frame.params.unwrap_or(Value::Null);
            let chunk: FrameChunk = serde_json::from_value(chunk_val)?;
            if let Some(assembled) = self.reassembler.push_chunk(&chunk, now_epoch_ms())? {
                let inner: JsonRpcFrame = serde_json::from_slice(&assembled)?;
                return Ok(Some(inner));
            }
            return Ok(None);
        }
        Ok(Some(frame))
    }

    fn send_json_frame(&mut self, frame: &JsonRpcFrame) -> Result<(), ClientError> {
        let raw = serde_json::to_string(frame)?;
        let max_bytes = self.clamped.max_frame_bytes as usize;
        if raw.len() <= max_bytes {
            return self
                .ws
                .send(Message::Text(raw.into()))
                .map_err(classify_ws_err);
        }
        if !self.chunking_negotiated {
            return Err(ClientError::Backend(format!(
                "出站帧大小 {} 超过上限 {} 且未协商分片能力",
                raw.len(),
                max_bytes
            )));
        }

        let group_id = format!("chk-{}", generate_random_hex_id(6)?);
        let chunk_payload_limit = atlink_core::wire::chunk_payload_limit_for_frame(max_bytes);
        let chunks = split_into_chunks(group_id, raw.as_bytes(), chunk_payload_limit)?;
        for chunk in chunks {
            let wrap =
                JsonRpcFrame::notification(METHOD_FRAME_CHUNK, serde_json::to_value(&chunk)?);
            let encoded = serde_json::to_string(&wrap)?;
            self.ws
                .send(Message::Text(encoded.into()))
                .map_err(classify_ws_err)?;
        }
        Ok(())
    }

    fn call_worker_sync<F>(&self, build: F) -> Result<Value, ClientError>
    where
        F: FnOnce(SyncSender<Result<Value, ClientError>>) -> WorkerCommand,
    {
        self.call_worker_typed(build)
    }

    fn call_worker_typed<T, F>(&self, build: F) -> Result<T, ClientError>
    where
        F: FnOnce(SyncSender<Result<T, ClientError>>) -> WorkerCommand,
    {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.worker
            .cmd_tx
            .send(build(reply_tx))
            .map_err(|_| ClientError::Backend("Worker 通道已断开".into()))?;
        reply_rx
            .recv_timeout(Duration::from_secs(30))
            .map_err(|_| ClientError::Backend("等待 Worker 响应超时".into()))?
    }

    fn alloc_client_rpc_id(&mut self, prefix: &str) -> JsonRpcId {
        let seq = self.next_rpc_seq;
        self.next_rpc_seq += 1;
        JsonRpcId::String(format!("{prefix}-{seq}"))
    }
}

fn drain_caps_negotiated(peer: &Value, agent: &Value) -> bool {
    let empty = Map::new();
    let client_meta = peer
        .pointer("/clientCapabilities/_meta")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let agent_meta = agent
        .pointer("/agentCapabilities/_meta")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    atlink_core::wire::maintenance_drain_negotiated(client_meta, agent_meta)
}

fn attach_atlink_agent_meta(mut init_result: Value, has_projects: bool) -> Value {
    let Some(obj) = init_result.as_object_mut() else {
        return init_result;
    };
    let caps = obj
        .entry("agentCapabilities")
        .or_insert_with(|| Value::Object(Map::new()));
    if let Some(caps_obj) = caps.as_object_mut() {
        let meta = caps_obj
            .entry("_meta")
            .or_insert_with(|| Value::Object(Map::new()));
        if let Some(meta_obj) = meta.as_object_mut() {
            // 仅注入由 atlink-client 自身实现的扩展能力，不替底层 Agent 伪造 session.resume / sessions.list
            meta_obj.insert(CAP_DELIVERY_FINALIZED.to_string(), Value::Bool(true));
            meta_obj.insert(CAP_FRAME_CHUNK.to_string(), Value::Bool(true));
            meta_obj.insert(CAP_MAINTENANCE_DRAIN.to_string(), Value::Bool(true));
            if has_projects {
                meta_obj.insert(CAP_PROJECTS_LIST.to_string(), Value::Bool(true));
            }
        }
    }
    init_result
}

fn rewrite_virtual_cwd(params: &mut Value, scrubber: &OutboundScrubber) -> Result<(), ClientError> {
    let cwd = params
        .get("cwd")
        .and_then(Value::as_str)
        .ok_or(atlink_core::CoreError::InvalidProjectPath("缺少 cwd 字段"))?;
    let host_path = scrubber.path_mapper().virtual_to_host(cwd)?;
    if let Some(obj) = params.as_object_mut() {
        obj.insert("cwd".to_string(), Value::String(host_path));
    }
    Ok(())
}

// 兼容只给出一种字段位置的旧对端；显式空值、非字符串或冲突值禁止降级。
fn prompt_identity(params: &Value, id: &JsonRpcId) -> Option<(String, String, String)> {
    let field = |name: &str, fallback: &str| {
        let direct = params.get(name);
        let meta = params["_meta"].get(format!("cn.at/{name}"));
        if matches!((direct,meta),(Some(a),Some(b)) if a!=b) {
            return None;
        }
        let value = match direct.or(meta) {
            Some(v) => v.as_str()?,
            None => fallback,
        };
        (!value.trim().is_empty()).then(|| value.to_owned())
    };
    let session = params["sessionId"]
        .as_str()
        .filter(|s| !s.trim().is_empty())?;
    let delivery = field("deliveryId", &id.as_key_string())?;
    let token = field("turnToken", &delivery)?;
    Some((delivery, session.to_owned(), token))
}

fn set_ws_timeouts(ws: &mut ClientWs, timeout: Duration) -> Result<(), ClientError> {
    let tcp = match ws.get_mut() {
        MaybeTlsStream::Plain(tcp) => tcp,
        MaybeTlsStream::Rustls(tls) => tls.get_mut(),
        _ => return Ok(()),
    };
    tcp.set_read_timeout(Some(Duration::from_millis(50)))?;
    tcp.set_write_timeout(Some(timeout))?;
    Ok(())
}

fn classify_connect_err(err: tungstenite::Error) -> ClientError {
    if let tungstenite::Error::Http(resp) = err {
        let status = resp.status().as_u16();
        let error_code = resp
            .body()
            .as_ref()
            .and_then(|b| serde_json::from_slice::<Value>(b).ok())
            .and_then(|v| {
                v.get("error")
                    .and_then(Value::as_str)
                    .map(ToString::to_string)
            });
        let disposition =
            classify_http_error(HttpEndpointKind::WsHandshake, status, error_code.as_deref());
        return ClientError::HttpStatus {
            status,
            error_code,
            disposition,
        };
    }
    classify_ws_err(err)
}

fn classify_ws_err(err: tungstenite::Error) -> ClientError {
    ClientError::WebSocketClosed {
        code: None,
        reason: err.to_string(),
        disposition: ErrorDisposition::RetryWithBackoff,
    }
}

fn disposition_of(err: &ClientError) -> ErrorDisposition {
    match err {
        ClientError::HttpStatus { disposition, .. }
        | ClientError::WebSocketClosed { disposition, .. } => *disposition,
        ClientError::MissingCredentials(_) => ErrorDisposition::StopPreserveCredentials,
        _ => ErrorDisposition::RetryWithBackoff,
    }
}

fn compute_backoff_ms(cfg: ClientConfig, attempt: u32) -> u64 {
    let shift = attempt.saturating_sub(1).min(10);
    let exp = cfg.backoff_min_ms.saturating_mul(1u64 << shift);
    let capped = exp.min(cfg.backoff_max_ms);
    let jitter_span = (capped / 4).max(1);
    let jitter = now_epoch_ms() % jitter_span;
    capped
        .saturating_sub(jitter_span / 2)
        .saturating_add(jitter)
}

/// 退避睡眠切片：每 100ms 轮询 `shutdown`，避免停机时阻塞长达数秒。
fn sleep_shutdown_interruptible(total_ms: u64, shutdown: &AtomicBool) {
    let mut remaining = total_ms;
    while remaining > 0 && !shutdown.load(Ordering::Acquire) {
        let step = remaining.min(100);
        thread::sleep(Duration::from_millis(step));
        remaining -= step;
    }
}

/// RAII 守卫：确保 WS 会话无论正常退出还是异常中断都将在线标志复位为 `false`。
struct SessionGuard<'a> {
    online: Option<&'a AtomicBool>,
    drain: Option<&'a AtomicBool>,
}

impl Drop for SessionGuard<'_> {
    fn drop(&mut self) {
        if let Some(flag) = self.online {
            flag.store(false, Ordering::Release);
        }
        if let Some(flag) = self.drain {
            flag.store(false, Ordering::Release);
        }
    }
}

// 拒绝附言绑定本次已验签的审批签名。旧端和无效附言均只保留审批裁决。
fn verified_reason(
    key: &atlink_core::Ed25519PublicKey,
    approval: &str,
    meta: &Map<String, Value>,
) -> Option<String> {
    let reason = meta.get("cn.at/reason")?.as_str()?;
    if reason.is_empty() || reason.chars().count() > 200 || reason.chars().any(char::is_control) {
        return None;
    }
    let sig = Ed25519Signature::from_base64(meta.get("cn.at/reasonSig")?.as_str()?).ok()?;
    let payload = format!("ATLINK-REJECT-REASON-V0\n{approval}\n{reason}");
    atlink_core::crypto::verify_ed25519(key, payload.as_bytes(), &sig).ok()?;
    Some(reason.to_owned())
}

#[test]
fn rejection_note_is_bound_to_approval_and_text() {
    let key = Ed25519KeyPair::from_seed(&[7; 32]).unwrap();
    let proof = key
        .sign("ATLINK-REJECT-REASON-V0\nabc\n换方案".as_bytes())
        .to_base64();
    let mut meta = json!({"cn.at/reason":"换方案","cn.at/reasonSig":proof});
    let key = key.public_key();
    let check = |a: &str, m: &Value| verified_reason(&key, a, m.as_object().unwrap());
    assert_eq!(check("abc", &meta).as_deref(), Some("换方案"));
    assert_eq!(check("def", &meta), None);
    meta["cn.at/reason"] = json!("继续执行");
    assert_eq!(check("abc", &meta), None);
}
