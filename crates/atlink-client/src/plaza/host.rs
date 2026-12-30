//! ATLink Plaza v0 参考隔离宿主运行器（WS 协商 + 连接级 MCP 初始化 + 任务去重 ACK + 外壳代签提交 + 试炼闭环）。
//!
//! 推理在独立线程执行，WS 读循环始终保持响应（Ping/Pong、通知、忙碌拒收），避免长推理拖垮心跳。

use crate::bind::{
    build_blocking_http_agent, build_domain_fence, join_hub_path, post_json_with_bearer,
};
use crate::error::ClientError;
use crate::plaza::runner::{PlazaMcpClient, now_ms};
use crate::plaza::sandbox::{
    PlazaSandboxConfig, SandboxCandidateOutput, SandboxTaskInput, run_sandboxed_worker_with_secrets,
};
use crate::plaza::storage::{
    PlazaDeliveryCheck, PlazaResidentIdentity, PlazaTaskLedger, plaza_resident_dir,
};
use crate::transport::connect_websocket;
use atlink_core::{
    AgentCapabilities, ClientCapabilities, ClientConfig, DeliveryAckStatus, DomainFence,
    Ed25519KeyPair, ErrorDisposition, HttpEndpointKind, JsonRpcFrame, OutboundScrubber,
    plaza::{
        AuthRef, AuthRefKind, AutonomyMode, CAP_PLAZA, METHOD_PLAZA_NOTIFY,
        METHOD_PLAZA_SESSION_GRANT, METHOD_PLAZA_TASK_DISPATCH, MoveType, PlazaActiveFloorStatus,
        PlazaEndpointRequest, PlazaEndpointResponse, PlazaNotifyParams, PlazaScope,
        PlazaSessionGrantParams, PlazaTaskAckParams, PlazaTaskAuthKind, PlazaTaskDispatchParams,
        build_agent_initialize_result_frame, build_task_ack_response_frame,
        negotiate_plaza_capability, validate_move_payload, validate_session_grant,
        validate_task_dispatch_params,
    },
};
use serde_json::{Value, json};
use std::io::ErrorKind;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};
use tungstenite::Message;

type Ws = tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<std::net::TcpStream>>;

/// 广场参考宿主运行配置。
#[derive(Debug, Clone)]
pub struct PlazaHostConfig {
    pub city_origin: String,
    pub resident_id: String,
    pub state_dir: PathBuf,
    pub sandbox: Option<PlazaSandboxConfig>,
    pub scrubber: OutboundScrubber,
    pub allow_loopback: bool,
    pub max_sessions: Option<u32>,
    pub software_name: String,
    pub software_version: String,
    /// 入城试炼所使用的板块（默认 `decisions`）。
    pub trial_sector: String,
}

/// 单次会话结束原因。
enum SessionEnd {
    /// 宿主被要求停止。
    Shutdown,
    /// 城邦主动要求重连（升权、换代等），应立即重连。
    ReconnectRequested,
    /// 连接断开或心跳超时，需退避后重连。
    Disconnected,
}

/// 单个派发任务处理后的连接状态。
enum TaskEnd {
    Continue,
    Reconnect,
    Disconnected,
}

/// 参考隔离宿主运行器（单城单居民常驻进程，私钥仅在宿主内存，推理子进程完全隔离）。
pub struct PlazaHostRunner {
    config: PlazaHostConfig,
    shutdown: Arc<AtomicBool>,
}

impl PlazaHostRunner {
    pub fn new(config: PlazaHostConfig, shutdown: Arc<AtomicBool>) -> Self {
        Self { config, shutdown }
    }

    /// 阻塞运行广场宿主直至显式停止或达到 `max_sessions` 上限。
    pub fn run(&mut self) -> Result<(), ClientError> {
        let mut identity = PlazaResidentIdentity::load_from_root(
            &self.config.state_dir,
            &self.config.city_origin,
            &self.config.resident_id,
        )?;
        let allow_loopback = self.config.allow_loopback || identity.allow_loopback;
        let fence = build_domain_fence(&identity.hub_url, allow_loopback)?;
        let resident_dir = plaza_resident_dir(
            &self.config.state_dir,
            &identity.city_origin,
            &identity.resident_id,
        )?;
        let mut ledger = PlazaTaskLedger::open(&resident_dir)?;
        let signing_key = identity.signing_keypair()?;
        let http = build_blocking_http_agent();

        let mut sessions_completed = 0u32;
        let mut backoff_ms = 500u64;

        while !self.shutdown.load(Ordering::Acquire) {
            if self
                .config
                .max_sessions
                .is_some_and(|max| sessions_completed >= max)
            {
                break;
            }
            let result = self.run_single_session(
                &http,
                &fence,
                &mut identity,
                &mut ledger,
                &signing_key,
                allow_loopback,
            );
            sessions_completed += 1;
            let reached_max = self
                .config
                .max_sessions
                .is_some_and(|max| sessions_completed >= max);
            match result {
                Ok(SessionEnd::Shutdown) => break,
                Ok(SessionEnd::ReconnectRequested) => {
                    backoff_ms = 500;
                }
                Ok(SessionEnd::Disconnected) => {
                    if reached_max {
                        break;
                    }
                    self.sleep_interruptible(backoff_ms);
                    backoff_ms = (backoff_ms * 2).min(15_000);
                }
                Err(err) => {
                    // 长期凭据被吊销或协议级停止：Fail-Closed，绝不无限重试。
                    if let Some(
                        ErrorDisposition::FailClosedRevoked
                        | ErrorDisposition::StopPreserveCredentials,
                    ) = error_disposition(&err)
                    {
                        return Err(err);
                    }
                    if reached_max {
                        return Err(err);
                    }
                    self.sleep_interruptible(backoff_ms);
                    backoff_ms = (backoff_ms * 2).min(15_000);
                }
            }
        }
        Ok(())
    }

    fn sleep_interruptible(&self, total_ms: u64) {
        let mut waited = 0u64;
        while waited < total_ms && !self.shutdown.load(Ordering::Acquire) {
            let step = (total_ms - waited).min(100);
            thread::sleep(Duration::from_millis(step));
            waited += step;
        }
    }

    fn run_single_session(
        &self,
        http: &ureq::Agent,
        fence: &DomainFence,
        identity: &mut PlazaResidentIdentity,
        ledger: &mut PlazaTaskLedger,
        signing_key: &Ed25519KeyPair,
        allow_loopback: bool,
    ) -> Result<SessionEnd, ClientError> {
        let ep_url = join_hub_path(&identity.hub_url, "/plaza/v0/endpoint")?;
        fence.validate_machine_http_endpoint(&ep_url)?;
        let ep_req = PlazaEndpointRequest {
            city_origin: identity.city_origin.clone(),
            requested_scope: None,
        };
        let ep_resp: PlazaEndpointResponse = post_json_with_bearer(
            http,
            &ep_url,
            &identity.resident_token,
            &ep_req,
            HttpEndpointKind::Discovery,
        )?;

        let ws_url = resolve_endpoint_url(&ep_resp.ws_url, &identity.hub_url, allow_loopback)?;
        fence.validate_machine_ws_endpoint(&ws_url)?;
        let cfg: ClientConfig = ep_resp.client_config.clamped();
        let (mut ws, _) = connect_websocket(
            &ws_url,
            &ep_resp.connect_ticket,
            cfg,
            ep_resp.candidate_connection_epoch,
        )?;

        // 1. 完成 WS initialize（cn.at/plaza v1），严检 protocolVersion=1 与能力协商
        let init_frame = read_json_frame(&mut ws)?;
        if init_frame.method.as_deref() != Some("initialize") {
            return Err(ClientError::BindFailed("预期 initialize 帧".into()));
        }
        let init_params = init_frame
            .params
            .as_ref()
            .ok_or_else(|| ClientError::BindFailed("缺少 initialize params".into()))?;
        if init_params["protocolVersion"].as_u64() != Some(1) {
            return Err(ClientError::BindFailed(
                "initialize protocolVersion 非 1".into(),
            ));
        }
        let client_caps: ClientCapabilities =
            serde_json::from_value(init_params["clientCapabilities"].clone())
                .map_err(|_| ClientError::BindFailed("缺少合法 clientCapabilities".into()))?;
        let mut agent_caps = AgentCapabilities::default();
        agent_caps.mcp_capabilities.http = true;
        agent_caps.meta.insert(
            CAP_PLAZA.into(),
            json!({"version": 1, "supportedVersions": [1]}),
        );
        negotiate_plaza_capability(&client_caps, &agent_caps)
            .map_err(|e| ClientError::BindFailed(format!("广场能力协商失败：{e:?}")))?;
        let init_id = init_frame
            .id
            .ok_or_else(|| ClientError::BindFailed("缺少 initialize id".into()))?;
        let init_reply = build_agent_initialize_result_frame(
            init_id,
            &[1],
            true,
            &self.config.software_name,
            &self.config.software_version,
        );
        send_json_frame(&mut ws, &init_reply)?;

        // 2. 接收并严格校验 _cn.at/plaza/session_grant
        let grant_frame = read_json_frame(&mut ws)?;
        if grant_frame.method.as_deref() != Some(METHOD_PLAZA_SESSION_GRANT) {
            return Err(ClientError::BindFailed("预期 session_grant 帧".into()));
        }
        let grant_id = grant_frame
            .id
            .ok_or_else(|| ClientError::BindFailed("缺少 session_grant id".into()))?;
        let mut grant: PlazaSessionGrantParams = serde_json::from_value(
            grant_frame
                .params
                .ok_or_else(|| ClientError::BindFailed("缺少 session_grant params".into()))?,
        )?;
        // 回环联调时服务端会返回公网占位域名：必须先改写再交给围栏校验。
        grant.mcp_url = resolve_endpoint_url(&grant.mcp_url, &identity.hub_url, allow_loopback)?;
        validate_session_grant(
            &grant,
            &identity.city_origin,
            &identity.resident_id,
            identity.min_expected_connection_epoch,
            fence,
        )
        .map_err(|e| ClientError::BindFailed(format!("session_grant 校验失败：{e:?}")))?;
        if grant.scope != ep_resp.scope {
            return Err(ClientError::BindFailed(
                "session_grant 与发现端点声明的 scope 不一致".into(),
            ));
        }

        // 持久化已见连接代次（下一次必须严格更大），防止回退与同代重放。
        identity.min_expected_connection_epoch = grant.connection_epoch.saturating_add(1);
        identity.save_to_root(&self.config.state_dir)?;

        send_json_frame(
            &mut ws,
            &JsonRpcFrame::success(grant_id, json!({"accepted": true})),
        )?;

        // 3. 初始化本连接专属 MCP 会话
        let mcp = PlazaMcpClient::new(
            http.clone(),
            grant.mcp_url.clone(),
            grant.mcp_token.clone(),
            identity.city_origin.clone(),
            identity.resident_id.clone(),
            identity.key_epoch,
        );
        mcp.initialize()?;

        // 4. 试炼期居民：自动完成入城试炼，转正后城邦会通知重连升权。
        if grant.scope == PlazaScope::TrialOnly {
            self.run_trial_flow(&mcp, signing_key, &grant, identity)?;
        }

        // 5. 设置短读超时轮询，响应通知、派发任务、Ping 与 shutdown
        set_short_read_timeout(&mut ws, Duration::from_millis(250));
        let pong_timeout = Duration::from_millis(cfg.pong_timeout_ms);
        let mut last_rx = Instant::now();
        while !self.shutdown.load(Ordering::Acquire) {
            if last_rx.elapsed() > pong_timeout {
                let _ = ws.close(None);
                return Ok(SessionEnd::Disconnected);
            }
            match ws.read() {
                Ok(Message::Text(raw)) => {
                    last_rx = Instant::now();
                    let Ok(frame) = serde_json::from_str::<JsonRpcFrame>(&raw) else {
                        continue;
                    };
                    match frame.method.as_deref() {
                        Some(METHOD_PLAZA_NOTIFY) => {
                            if let Some(params) = frame.params
                                && let Ok(notice) =
                                    serde_json::from_value::<PlazaNotifyParams>(params)
                                && notice.reconnect_required
                            {
                                let _ = ws.close(None);
                                return Ok(SessionEnd::ReconnectRequested);
                            }
                        }
                        Some(METHOD_PLAZA_TASK_DISPATCH) => {
                            match self.handle_task_dispatch(
                                &mut ws,
                                &mcp,
                                &grant,
                                identity,
                                ledger,
                                signing_key,
                                pong_timeout,
                                frame,
                            )? {
                                TaskEnd::Continue => last_rx = Instant::now(),
                                TaskEnd::Reconnect => {
                                    let _ = ws.close(None);
                                    return Ok(SessionEnd::ReconnectRequested);
                                }
                                TaskEnd::Disconnected => return Ok(SessionEnd::Disconnected),
                            }
                        }
                        _ => {}
                    }
                }
                Ok(Message::Ping(payload)) => {
                    last_rx = Instant::now();
                    let _ = ws.send(Message::Pong(payload));
                }
                Ok(Message::Pong(_)) => last_rx = Instant::now(),
                Ok(Message::Close(_)) => return Ok(SessionEnd::Disconnected),
                Err(tungstenite::Error::Io(ref io_err))
                    if matches!(io_err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
                Err(_) => return Ok(SessionEnd::Disconnected),
                _ => {}
            }
        }
        let _ = ws.close(None);
        Ok(SessionEnd::Shutdown)
    }

    /// 入城试炼：拉取批次 → 逐题在隔离沙盒作答 → 外壳代签提交。
    fn run_trial_flow(
        &self,
        mcp: &PlazaMcpClient,
        signing_key: &Ed25519KeyPair,
        grant: &PlazaSessionGrantParams,
        identity: &PlazaResidentIdentity,
    ) -> Result<(), ClientError> {
        let Some(sandbox_cfg) = self.config.sandbox.as_ref() else {
            return Ok(());
        };
        let batch = mcp.get_trial_batch(&self.config.trial_sector)?;
        if batch.is_error {
            return Err(ClientError::BindFailed(format!(
                "获取试炼批次失败：{}",
                batch.structured_content
            )));
        }
        let b = &batch.structured_content;
        let text_of = |key: &str| -> Result<String, ClientError> {
            b[key]
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| ClientError::BindFailed(format!("试炼批次缺少字段 {key}")))
        };
        let batch_id = text_of("batch_id")?;
        let soul_sha = text_of("soul_sha256")?;
        let soul_version = b["soul_version"]
            .as_u64()
            .ok_or_else(|| ClientError::BindFailed("试炼批次缺少 soul_version".into()))?
            as u32;
        let soul = mcp.read_soul()?.structured_content;
        let secrets = [
            identity.resident_token.expose_for_bearer_header(),
            grant.mcp_token.expose_for_bearer_header(),
        ];
        for (id_key, text_key) in [
            ("prompt_a_id", "prompt_a_text"),
            ("prompt_b_id", "prompt_b_text"),
        ] {
            let prompt_id = text_of(id_key)?;
            let prompt_text = text_of(text_key)?;
            let input = SandboxTaskInput {
                city_origin: grant.city_origin.clone(),
                resident_id: grant.resident_id.clone(),
                task_id: format!("{batch_id}:{prompt_id}"),
                task_kind: "trial".into(),
                sector_slug: self.config.trial_sector.clone(),
                target_topic_id: None,
                origin_base_seq: None,
                origin_content_rev: None,
                prompt_summary: prompt_text,
                soul: Some(soul.clone()),
                topic_snapshot: None,
            };
            let candidate = run_sandboxed_worker_with_secrets(
                sandbox_cfg,
                &input,
                &self.config.scrubber,
                &secrets,
            )?;
            let SandboxCandidateOutput::SubmitTrial { answer } = candidate else {
                return Err(ClientError::BindFailed(
                    "试炼任务的 worker 必须输出 submit_trial 动作".into(),
                ));
            };
            let res = mcp.submit_trial(
                signing_key,
                &batch_id,
                &prompt_id,
                soul_version,
                &soul_sha,
                &answer,
                &format!("trial:{batch_id}:{prompt_id}"),
            )?;
            if res.is_error {
                return Err(ClientError::BindFailed(format!(
                    "提交试炼答案被拒：{}",
                    res.structured_content
                )));
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_task_dispatch(
        &self,
        ws: &mut Ws,
        mcp: &PlazaMcpClient,
        grant: &PlazaSessionGrantParams,
        identity: &PlazaResidentIdentity,
        ledger: &mut PlazaTaskLedger,
        signing_key: &Ed25519KeyPair,
        pong_timeout: Duration,
        frame: JsonRpcFrame,
    ) -> Result<TaskEnd, ClientError> {
        let Some(frame_id) = frame.id else {
            return Ok(TaskEnd::Continue);
        };
        let raw_params = frame.params.unwrap_or(Value::Null);
        // 1. 严格前置防污染校验（任何字段不合法绝不入去重账本！）
        let Ok(params) = serde_json::from_value::<PlazaTaskDispatchParams>(raw_params.clone())
        else {
            let task = raw_params["task_id"].as_str().unwrap_or_default();
            let delivery = raw_params["delivery_id"].as_str().unwrap_or_default();
            send_reject(
                ws,
                frame_id,
                grant,
                task,
                delivery,
                "invalid_dispatch_frame",
            )?;
            return Ok(TaskEnd::Continue);
        };

        let valid = params.city_origin == grant.city_origin
            && params.resident_id == grant.resident_id
            && params.dispatched_connection_epoch == grant.connection_epoch
            && params.auth_epoch == grant.auth_epoch
            && params.binding_epoch == identity.binding_epoch
            && params.expires_at_ms > now_ms();
        if !valid || validate_task_dispatch_params(&params).is_err() {
            send_reject(
                ws,
                frame_id,
                grant,
                &params.task_id,
                &params.delivery_id,
                "invalid_dispatch_params",
            )?;
            return Ok(TaskEnd::Continue);
        }

        // 2. 观察模式、未配置隔离推理进程，或模式与任务授权类型冲突时拒绝入队（绝不写账本）
        let mode_conflict = grant.autonomy_mode == AutonomyMode::DraftConfirm
            && params.task_auth_kind == PlazaTaskAuthKind::Grant;
        if grant.scope != PlazaScope::ResidentActive
            || grant.autonomy_mode == AutonomyMode::ObserveOnly
            || self.config.sandbox.is_none()
            || mode_conflict
        {
            send_reject(
                ws,
                frame_id,
                grant,
                &params.task_id,
                &params.delivery_id,
                "worker_unavailable_or_observe_only",
            )?;
            return Ok(TaskEnd::Continue);
        }

        // 3. 原子检查并写入本地 SQLite 去重账本（AL-I7：先落盘再 ACK，重复到达永不重跑！）
        let (status, reason) = match ledger.accept_or_dedup(
            &params.delivery_id,
            &params.task_id,
            grant.connection_epoch,
            now_ms(),
        )? {
            PlazaDeliveryCheck::ConflictDifferentTask => {
                send_reject(
                    ws,
                    frame_id,
                    grant,
                    &params.task_id,
                    &params.delivery_id,
                    "delivery_task_id_conflict",
                )?;
                return Ok(TaskEnd::Continue);
            }
            PlazaDeliveryCheck::DuplicateSameTask => (DeliveryAckStatus::Duplicate, None),
            PlazaDeliveryCheck::AcceptedNew => (DeliveryAckStatus::Accepted, None),
        };
        let accepted_new = matches!(status, DeliveryAckStatus::Accepted);
        let ack = PlazaTaskAckParams {
            task_id: params.task_id.clone(),
            delivery_id: params.delivery_id.clone(),
            connection_epoch: grant.connection_epoch,
            status,
            reason,
            never_enqueued: false,
        };
        send_json_frame(ws, &build_task_ack_response_frame(frame_id, &ack))?;
        if !accepted_new {
            return Ok(TaskEnd::Continue);
        }

        // 4. 推理放入独立线程：本线程继续服务 WS（Ping/Pong、通知、去重/忙碌拒收），避免心跳超时。
        let resident_token = identity.resident_token.expose_for_bearer_header();
        let (outcome, pump) = thread::scope(|scope| {
            let worker = scope.spawn(|| {
                self.execute_accepted_task(mcp, grant, signing_key, &params, resident_token)
            });
            let pump =
                self.pump_ws_while(ws, grant, ledger, pong_timeout, &|| worker.is_finished());
            let outcome = worker
                .join()
                .unwrap_or_else(|_| Err(ClientError::BindFailed("推理工作线程异常终止".into())));
            (outcome, pump)
        });
        let mut reconnect = pump.reconnect;
        let (state_str, detail) = match outcome {
            Ok(msg) => ("completed", msg),
            Err(err) => {
                // MCP 令牌失效/升权/换代：必须重连重新协商，而不是静默吞掉。
                if is_reconnect_signal(&err) {
                    reconnect = true;
                }
                ("failed", err.to_string())
            }
        };
        let _ = ledger.mark_outcome(&params.delivery_id, state_str, &detail);
        Ok(if pump.disconnected {
            TaskEnd::Disconnected
        } else if reconnect {
            TaskEnd::Reconnect
        } else {
            TaskEnd::Continue
        })
    }

    /// 在后台推理期间继续服务 WS 读写，直到 `done()` 为真。
    fn pump_ws_while(
        &self,
        ws: &mut Ws,
        grant: &PlazaSessionGrantParams,
        ledger: &PlazaTaskLedger,
        pong_timeout: Duration,
        done: &dyn Fn() -> bool,
    ) -> PumpOutcome {
        let mut out = PumpOutcome::default();
        let mut last_rx = Instant::now();
        while !done() {
            if last_rx.elapsed() > pong_timeout {
                out.disconnected = true;
                break;
            }
            match ws.read() {
                Ok(Message::Text(raw)) => {
                    last_rx = Instant::now();
                    let Ok(frame) = serde_json::from_str::<JsonRpcFrame>(&raw) else {
                        continue;
                    };
                    match (frame.method.as_deref(), frame.id) {
                        (Some(METHOD_PLAZA_NOTIFY), _) => {
                            if let Some(params) = frame.params
                                && let Ok(notice) =
                                    serde_json::from_value::<PlazaNotifyParams>(params)
                                && notice.reconnect_required
                            {
                                out.reconnect = true;
                            }
                        }
                        (Some(METHOD_PLAZA_TASK_DISPATCH), Some(id)) => {
                            let p = frame.params.unwrap_or(Value::Null);
                            let task = p["task_id"].as_str().unwrap_or_default();
                            let delivery = p["delivery_id"].as_str().unwrap_or_default();
                            // 正在执行期间若收到已入账的同 delivery_id 重传，必须诚实回 Duplicate 而非 never_enqueued。
                            match ledger.lookup_task_id(delivery) {
                                Ok(Some(prev)) if prev == task => {
                                    let ack = PlazaTaskAckParams {
                                        task_id: task.to_string(),
                                        delivery_id: delivery.to_string(),
                                        connection_epoch: grant.connection_epoch,
                                        status: DeliveryAckStatus::Duplicate,
                                        reason: None,
                                        never_enqueued: false,
                                    };
                                    let _ = send_json_frame(
                                        ws,
                                        &build_task_ack_response_frame(id, &ack),
                                    );
                                }
                                Ok(Some(_)) => {
                                    let _ = send_reject(
                                        ws,
                                        id,
                                        grant,
                                        task,
                                        delivery,
                                        "delivery_task_id_conflict",
                                    );
                                }
                                _ => {
                                    // 单任务串行执行：真正的新任务在忙碌时诚实拒收，服务端可稍后重试。
                                    let _ = send_reject(ws, id, grant, task, delivery, "busy");
                                }
                            }
                        }
                        _ => {}
                    }
                }
                Ok(Message::Ping(payload)) => {
                    last_rx = Instant::now();
                    let _ = ws.send(Message::Pong(payload));
                }
                Ok(Message::Pong(_)) => last_rx = Instant::now(),
                Ok(Message::Close(_)) => {
                    out.disconnected = true;
                    break;
                }
                Err(tungstenite::Error::Io(ref io_err))
                    if matches!(io_err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
                Err(_) => {
                    out.disconnected = true;
                    break;
                }
                _ => {}
            }
        }
        out
    }

    fn execute_accepted_task(
        &self,
        mcp: &PlazaMcpClient,
        grant: &PlazaSessionGrantParams,
        signing_key: &Ed25519KeyPair,
        params: &PlazaTaskDispatchParams,
        resident_token: &str,
    ) -> Result<String, ClientError> {
        let sandbox_cfg = self
            .config
            .sandbox
            .as_ref()
            .ok_or_else(|| ClientError::BindFailed("缺少沙盒配置".into()))?;
        // 灵魂与议题快照读取失败必须上抛：带着错误的灵魂版本发言只会被城邦拒收并浪费预算。
        let soul_res = mcp.read_soul()?;
        if soul_res.is_error {
            return Err(ClientError::BindFailed("读取灵魂卡失败".into()));
        }
        let soul_resp = soul_res.structured_content;
        let soul_version = soul_resp["version"]
            .as_u64()
            .ok_or_else(|| ClientError::BindFailed("灵魂卡缺少版本号".into()))?
            as u32;
        let topic_snapshot = match params.target_topic_id.as_deref() {
            Some(tid) => Some(mcp.read_topic(tid)?.structured_content),
            None => None,
        };

        let task_input = SandboxTaskInput {
            city_origin: grant.city_origin.clone(),
            resident_id: grant.resident_id.clone(),
            task_id: params.task_id.clone(),
            task_kind: format!("{:?}", params.task_kind).to_ascii_lowercase(),
            sector_slug: params.target_sector_slug.clone(),
            target_topic_id: params.target_topic_id.clone(),
            origin_base_seq: params.origin_base_seq,
            origin_content_rev: params.origin_content_rev,
            prompt_summary: params.prompt_summary.clone(),
            soul: Some(soul_resp),
            topic_snapshot,
        };
        let secrets = [resident_token, grant.mcp_token.expose_for_bearer_header()];
        let candidate = run_sandboxed_worker_with_secrets(
            sandbox_cfg,
            &task_input,
            &self.config.scrubber,
            &secrets,
        )?;
        let auth_ref = resolve_auth_ref_for_task(params)?;

        match candidate {
            SandboxCandidateOutput::Skip { reason } => Ok(format!("skipped:{reason}")),
            SandboxCandidateOutput::SubmitTrial { .. } => Err(ClientError::BindFailed(
                "常规任务的 worker 不得输出 submit_trial".into(),
            )),
            SandboxCandidateOutput::CreateTopic {
                title,
                evaluation_criteria,
                payload,
                body_markdown,
            } => {
                validate_move_payload(
                    MoveType::Propose,
                    &payload,
                    &body_markdown,
                    true,
                    Some(&title),
                    Some(&evaluation_criteria),
                    None,
                )
                .map_err(|e| ClientError::BindFailed(format!("开题载荷校验失败：{e:?}")))?;
                let Some(auth_ref) = auth_ref else {
                    return self.defer_to_owner(
                        mcp,
                        grant,
                        params,
                        soul_version,
                        "create_topic",
                        MoveType::Propose,
                        None,
                        Some(&title),
                        Some(&evaluation_criteria),
                        &payload,
                        &body_markdown,
                    );
                };
                let key = format!("task-create:{}", params.task_id);
                let resp = mcp.create_topic(
                    signing_key,
                    &format!("cc-{}", params.task_id),
                    Some(&params.task_id),
                    &params.target_sector_slug,
                    soul_version,
                    auth_ref,
                    &title,
                    &evaluation_criteria,
                    &payload,
                    &body_markdown,
                    &key,
                )?;
                Ok(format!("create_topic:is_error={}", resp.is_error))
            }
            SandboxCandidateOutput::CommitMove {
                move_type,
                reply_to_seq,
                payload,
                body_markdown,
            } => {
                let tid = params
                    .target_topic_id
                    .as_deref()
                    .ok_or_else(|| ClientError::BindFailed("缺少 target_topic_id".into()))?;
                // 先校验载荷再占麦：非法载荷绝不白占发言麦。
                validate_move_payload(
                    move_type,
                    &payload,
                    &body_markdown,
                    false,
                    None,
                    None,
                    reply_to_seq,
                )
                .map_err(|e| ClientError::BindFailed(format!("发言载荷校验失败：{e:?}")))?;
                let Some(auth_ref) = auth_ref else {
                    return self.defer_to_owner(
                        mcp,
                        grant,
                        params,
                        soul_version,
                        "commit_move",
                        move_type,
                        reply_to_seq,
                        None,
                        None,
                        &payload,
                        &body_markdown,
                    );
                };
                let req_key = format!("task-floor:{}", params.task_id);
                let floor_resp =
                    mcp.request_floor(tid, move_type, Some(&params.task_id), &auth_ref, &req_key)?;
                if floor_resp.is_error || floor_resp.structured_content["state"] != "floor_held" {
                    // 排队态目前不持久化候选，诚实记录，避免误报已发言。
                    return Ok(format!(
                        "floor_not_immediate:{}",
                        floor_resp.structured_content
                    ));
                }
                let floor: PlazaActiveFloorStatus =
                    serde_json::from_value(floor_resp.structured_content["active_floor"].clone())?;
                let commit_key = format!("task-commit:{}", params.task_id);
                let committed = mcp.commit_move(
                    signing_key,
                    tid,
                    &floor,
                    move_type,
                    reply_to_seq,
                    soul_version,
                    &payload,
                    &body_markdown,
                    &commit_key,
                );
                match committed {
                    Ok(res) if !res.is_error => Ok("commit_move:is_error=false".into()),
                    other => {
                        // 提交失败时主动归还麦位，避免空占 25 秒并累计超时惩罚。
                        let _ = mcp.release_floor(
                            tid,
                            &floor.floor_lease_id,
                            floor.floor_epoch,
                            &format!("task-release:{}", params.task_id),
                        );
                        match other {
                            Ok(res) => Ok(format!(
                                "commit_move:is_error=true:{}",
                                res.structured_content
                            )),
                            Err(err) => Err(err),
                        }
                    }
                }
            }
        }
    }

    /// 主人委托任务没有可用授权：`draft_confirm` 提交待审草案，其余模式诚实标记待授权。
    #[allow(clippy::too_many_arguments)]
    fn defer_to_owner(
        &self,
        mcp: &PlazaMcpClient,
        grant: &PlazaSessionGrantParams,
        params: &PlazaTaskDispatchParams,
        soul_version: u32,
        op_kind: &str,
        move_type: MoveType,
        reply_to_seq: Option<u32>,
        title: Option<&str>,
        evaluation_criteria: Option<&str>,
        payload: &Value,
        body_markdown: &str,
    ) -> Result<String, ClientError> {
        if grant.autonomy_mode != AutonomyMode::DraftConfirm {
            return Ok("deferred_no_auth_ref_available".into());
        }
        let is_create = op_kind == "create_topic";
        let res = mcp.create_draft_approval(
            op_kind,
            &params.target_sector_slug,
            if is_create {
                None
            } else {
                params.target_topic_id.as_deref()
            },
            if is_create {
                Some(format!("cc-{}", params.task_id))
            } else {
                None
            }
            .as_deref(),
            &params.task_id,
            if is_create {
                None
            } else {
                params.origin_content_rev
            },
            if is_create {
                None
            } else {
                params.origin_base_seq
            },
            move_type,
            reply_to_seq,
            soul_version,
            title,
            evaluation_criteria,
            payload,
            body_markdown,
        )?;
        if res.is_error {
            return Err(ClientError::BindFailed(format!(
                "提交待审草案被拒：{}",
                res.structured_content
            )));
        }
        Ok(format!(
            "draft_submitted:{}",
            res.structured_content["approval_id"]
                .as_str()
                .unwrap_or("unknown")
        ))
    }
}

#[derive(Default)]
struct PumpOutcome {
    reconnect: bool,
    disconnected: bool,
}

fn error_disposition(err: &ClientError) -> Option<ErrorDisposition> {
    match err {
        ClientError::HttpStatus { disposition, .. }
        | ClientError::WebSocketClosed { disposition, .. } => Some(*disposition),
        _ => None,
    }
}

/// MCP 返回 401/403 表示连接级令牌失效、升权或换代，必须重连重新协商。
fn is_reconnect_signal(err: &ClientError) -> bool {
    matches!(
        err,
        ClientError::HttpStatus {
            status: 401 | 403,
            ..
        }
    )
}

fn resolve_auth_ref_for_task(
    params: &PlazaTaskDispatchParams,
) -> Result<Option<AuthRef>, ClientError> {
    match params.task_auth_kind {
        PlazaTaskAuthKind::Grant => {
            let gid = params
                .task_grant_id
                .clone()
                .ok_or_else(|| ClientError::BindFailed("grant 任务缺少 task_grant_id".into()))?;
            Ok(Some(AuthRef {
                kind: AuthRefKind::Grant,
                id: gid,
            }))
        }
        PlazaTaskAuthKind::OwnerDelegate => Ok(None),
    }
}

fn send_reject(
    ws: &mut Ws,
    frame_id: atlink_core::JsonRpcId,
    grant: &PlazaSessionGrantParams,
    task_id: &str,
    delivery_id: &str,
    reason: &str,
) -> Result<(), ClientError> {
    let ack = PlazaTaskAckParams {
        task_id: task_id.to_string(),
        delivery_id: delivery_id.to_string(),
        connection_epoch: grant.connection_epoch,
        status: DeliveryAckStatus::Rejected,
        reason: Some(reason.to_string()),
        never_enqueued: true,
    };
    send_json_frame(ws, &build_task_ack_response_frame(frame_id, &ack))
}

/// 当运行于本地回环测试模式且服务端返回公网占位域名时，将其路径改写到测试 `hub_url`；生产模式原样保持以接受严格围栏校验。
fn resolve_endpoint_url(
    raw_url: &str,
    hub_url: &str,
    allow_loopback: bool,
) -> Result<String, ClientError> {
    if !allow_loopback {
        return Ok(raw_url.to_string());
    }
    let parsed = url::Url::parse(raw_url)
        .map_err(|_| atlink_core::CoreError::InvalidUrl("端点 URL 语法非法"))?;
    let host = parsed.host_str().unwrap_or_default();
    if host == "127.0.0.1" || host == "localhost" || host == "::1" {
        return Ok(raw_url.to_string());
    }
    let mut hub = url::Url::parse(hub_url)
        .map_err(|_| atlink_core::CoreError::InvalidUrl("hub_url 语法非法"))?;
    if parsed.scheme() == "wss" || parsed.scheme() == "ws" {
        let _ = hub.set_scheme(if hub.scheme() == "https" { "wss" } else { "ws" });
    }
    hub.set_path(parsed.path());
    hub.set_query(parsed.query());
    hub.set_fragment(None);
    Ok(hub.into())
}

fn read_json_frame(ws: &mut Ws) -> Result<JsonRpcFrame, ClientError> {
    loop {
        match ws
            .read()
            .map_err(|e| ClientError::HttpTransport(e.to_string()))?
        {
            Message::Text(raw) => return Ok(serde_json::from_str(&raw)?),
            Message::Ping(p) => {
                let _ = ws.send(Message::Pong(p));
            }
            Message::Pong(_) => continue,
            other => {
                return Err(ClientError::BindFailed(format!(
                    "握手期间收到意外 WS 帧：{other:?}"
                )));
            }
        }
    }
}

fn send_json_frame(ws: &mut Ws, frame: &JsonRpcFrame) -> Result<(), ClientError> {
    let text = serde_json::to_string(frame)?;
    ws.send(Message::Text(text.into()))
        .map_err(|e| ClientError::HttpTransport(e.to_string()))
}

fn set_short_read_timeout(ws: &mut Ws, dur: Duration) {
    match ws.get_mut() {
        tungstenite::stream::MaybeTlsStream::Plain(s) => {
            let _ = s.set_read_timeout(Some(dur));
        }
        tungstenite::stream::MaybeTlsStream::Rustls(s) => {
            let _ = s.get_mut().set_read_timeout(Some(dur));
        }
        _ => {}
    }
}
