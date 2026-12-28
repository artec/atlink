//! 阻塞 Worker 线程、存活心跳检测与独立 256 KB 正文累积器封装（零 Tokio）。

use crate::backend::{AgentBackend, BackendPermissionRequest, TurnStreamEvent};
use crate::error::ClientError;
use atlink_core::{
    FinalTextAccumulator, JsonRpcId, OutboundScrubber, ProgressStepRing, SessionMetadata,
    VirtualProjectInfo, wire::TurnFinalizedParams,
};
use serde_json::Value;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// 获取当前 Unix 毫秒时间戳。
pub fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Worker 线程心跳探针：WS 读线程回 Pong 前核对本心跳以防假活（规范 §4.2）。
#[derive(Debug, Clone)]
pub struct WorkerHeartbeat {
    pub(super) current: Arc<Mutex<Option<(String, String)>>>,
    pub(super) reason: Arc<Mutex<Option<String>>>,
    last_beat_ms: Arc<AtomicU64>,
    dead: Arc<AtomicBool>,
    frozen_for_test: Arc<AtomicBool>,
}

impl WorkerHeartbeat {
    /// 初始化活跃心跳。
    pub fn new() -> Self {
        Self {
            current: Default::default(),
            reason: Default::default(),
            last_beat_ms: Arc::new(AtomicU64::new(now_epoch_ms())),
            dead: Arc::new(AtomicBool::new(false)),
            frozen_for_test: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Worker 刷新心跳时间戳。
    pub fn beat(&self) {
        if !self.frozen_for_test.load(Ordering::Acquire) {
            self.last_beat_ms.store(now_epoch_ms(), Ordering::Release);
        }
    }

    /// 标记 Worker 已退出。
    pub fn mark_dead(&self) {
        self.dead.store(true, Ordering::Release);
    }

    /// 仅供测试注入：冻结心跳刷新以验证 Pong 看门狗自断。
    pub fn freeze_for_test(&self, frozen: bool) {
        self.frozen_for_test.store(frozen, Ordering::Release);
    }

    /// 检查 Worker 是否存活且未超过最大心跳静默阈值。
    pub fn is_alive(&self, max_stale_ms: u64) -> bool {
        if self.dead.load(Ordering::Acquire) {
            return false;
        }
        let last = self.last_beat_ms.load(Ordering::Acquire);
        now_epoch_ms().saturating_sub(last) <= max_stale_ms
    }
}

impl Default for WorkerHeartbeat {
    fn default() -> Self {
        Self::new()
    }
}

/// WS 线程发往 Worker 线程的阻塞指令。
pub enum WorkerCommand {
    Controls {
        params: Value,
        write: bool,
        reply_tx: SyncSender<Result<Value, ClientError>>,
    },
    Initialize {
        params: Value,
        reply_tx: SyncSender<Result<Value, ClientError>>,
    },
    CreateSession {
        params: Value,
        reply_tx: SyncSender<Result<Value, ClientError>>,
    },
    LoadOrResumeSession {
        method: String,
        params: Value,
        reply_tx: SyncSender<Result<Value, ClientError>>,
    },
    ListProjects {
        reply_tx: SyncSender<Result<Option<Vec<VirtualProjectInfo>>, ClientError>>,
    },
    ListSessions {
        cwd: String,
        reply_tx: SyncSender<Result<Option<Vec<SessionMetadata>>, ClientError>>,
    },
    RunPrompt {
        rpc_id: JsonRpcId,
        delivery_id: String,
        session_id: String,
        turn_token: String,
        params: Value,
    },
    Shutdown,
}

/// Worker 线程发回 WS 线程的出站事件。
pub enum WorkerOutbound {
    /// 已脱敏的 `session/update` 通知载荷。
    SessionUpdate(Value),
    /// 需由 WS 线程签名并注册单飞槽位的权限请求。
    PermissionRequest {
        request: BackendPermissionRequest,
        expires_at_ms: u64,
        reply_tx: SyncSender<Result<String, ClientError>>,
    },
    /// 单轮 `session/prompt` 执行完成，携带独立累积的 `TurnFinalizedParams`。
    PromptCompleted {
        rpc_id: JsonRpcId,
        finalized: TurnFinalizedParams,
    },
    /// 单轮 `session/prompt` 失败。
    PromptFailed {
        rpc_id: JsonRpcId,
        delivery_id: String,
        message: String,
    },
}

/// Worker 线程运行句柄。
pub struct WorkerHandle {
    pub(crate) control: Option<Arc<dyn crate::backend::ControlHandle>>,
    pub cmd_tx: SyncSender<WorkerCommand>,
    pub outbound_rx: Receiver<WorkerOutbound>,
    pub heartbeat: WorkerHeartbeat,
    pub active_turn: Arc<AtomicBool>,
    join_handle: Option<JoinHandle<()>>,
}

impl WorkerHandle {
    /// 优雅关闭 Worker 线程并回收句柄。
    pub fn shutdown(mut self) {
        let _ = self.cmd_tx.send(WorkerCommand::Shutdown);
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
    }
}

/// 启动专用阻塞 Worker OS 线程运行 `AgentBackend`。
pub fn spawn_backend_worker(
    backend: Box<dyn AgentBackend>,
    scrubber: OutboundScrubber,
    queue_capacity: usize,
    final_text_max_bytes: usize,
) -> WorkerHandle {
    let channel_cap = queue_capacity.saturating_add(4).max(8);
    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<WorkerCommand>(channel_cap);
    let (out_tx, outbound_rx) = mpsc::channel::<WorkerOutbound>();
    let heartbeat = WorkerHeartbeat::new();
    let active_turn = Arc::new(AtomicBool::new(false));

    let control = backend.control_handle();
    let hb_clone = heartbeat.clone();
    let active_clone = Arc::clone(&active_turn);
    let join_handle = thread::spawn(move || {
        worker_loop(
            backend,
            scrubber,
            final_text_max_bytes,
            cmd_rx,
            out_tx,
            hb_clone,
            active_clone,
        );
    });

    WorkerHandle {
        control,
        cmd_tx,
        outbound_rx,
        heartbeat,
        active_turn,
        join_handle: Some(join_handle),
    }
}

fn worker_loop(
    mut backend: Box<dyn AgentBackend>,
    scrubber: OutboundScrubber,
    final_text_max_bytes: usize,
    cmd_rx: Receiver<WorkerCommand>,
    out_tx: Sender<WorkerOutbound>,
    heartbeat: WorkerHeartbeat,
    active_turn: Arc<AtomicBool>,
) {
    loop {
        heartbeat.beat();
        match cmd_rx.recv_timeout(Duration::from_millis(50)) {
            Ok(WorkerCommand::Controls {
                params,
                write,
                reply_tx,
            }) => {
                let result = if write {
                    backend.set_session_control(params)
                } else {
                    backend.session_controls(
                        params["projectId"].as_str().unwrap_or_default(),
                        params["sessionId"].as_str().unwrap_or_default(),
                    )
                };
                let _ = reply_tx.send(result);
            }
            Ok(WorkerCommand::Initialize { params, reply_tx }) => {
                let _ = reply_tx.send(backend.initialize(params));
            }
            Ok(WorkerCommand::CreateSession { params, reply_tx }) => {
                let _ = reply_tx.send(backend.create_session(params));
            }
            Ok(WorkerCommand::LoadOrResumeSession {
                method,
                params,
                reply_tx,
            }) => {
                let _ = reply_tx.send(backend.load_or_resume_session(&method, params));
            }
            Ok(WorkerCommand::ListProjects { reply_tx }) => {
                let _ = reply_tx.send(backend.list_projects());
            }
            Ok(WorkerCommand::ListSessions { cwd, reply_tx }) => {
                let _ = reply_tx.send(backend.list_sessions(&cwd));
            }
            Ok(WorkerCommand::RunPrompt {
                rpc_id,
                delivery_id,
                session_id,
                turn_token,
                params,
            }) => {
                active_turn.store(true, Ordering::Release);
                *heartbeat.current.lock().unwrap() = Some((session_id.clone(), turn_token.clone()));
                execute_prompt_job(
                    backend.as_mut(),
                    &scrubber,
                    final_text_max_bytes,
                    &out_tx,
                    &heartbeat,
                    PromptJobMeta {
                        rpc_id,
                        delivery_id,
                        session_id,
                        turn_token,
                        params,
                    },
                );
                *heartbeat.current.lock().unwrap() = None;
                active_turn.store(false, Ordering::Release);
            }
            Ok(WorkerCommand::Shutdown) | Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
    heartbeat.mark_dead();
}

struct PromptJobMeta {
    rpc_id: JsonRpcId,
    delivery_id: String,
    session_id: String,
    turn_token: String,
    params: Value,
}

fn execute_prompt_job(
    backend: &mut dyn AgentBackend,
    scrubber: &OutboundScrubber,
    final_text_max_bytes: usize,
    out_tx: &Sender<WorkerOutbound>,
    heartbeat: &WorkerHeartbeat,
    job: PromptJobMeta,
) {
    let mut final_acc = FinalTextAccumulator::new(final_text_max_bytes);
    let mut progress_ring = ProgressStepRing::default();
    let mut thought = ThoughtSummary::default();

    let mut emit_event = |ev: TurnStreamEvent| {
        heartbeat.beat();
        match ev {
            TurnStreamEvent::Heartbeat => {}
            TurnStreamEvent::TextDelta(delta) => {
                final_acc.push_str(&scrubber.scrub_text(&delta));
            }
            TurnStreamEvent::ProgressStep(step) => {
                progress_ring.push_step(clean_step(scrubber, &step));
            }
            TurnStreamEvent::SessionUpdate(raw_update) => {
                if raw_update["sessionId"] != job.session_id {
                    return;
                }
                if !thought.forward(scrubber, &raw_update, out_tx) {
                    return;
                }
                let clean = timeline(scrubber, raw_update);
                let _ = out_tx.send(WorkerOutbound::SessionUpdate(clean));
            }
        }
    };

    let mut request_perm = |req: BackendPermissionRequest| -> Result<String, ClientError> {
        ask_permission(req, &job.session_id, out_tx, heartbeat)
    };

    let outcome = backend.run_prompt(job.params, &mut emit_event, &mut request_perm);
    thought.flush(scrubber, &job.session_id, out_tx);
    match outcome {
        Ok(stop_reason) => {
            let (final_text, truncated) = final_acc.finish();
            let finalized = TurnFinalizedParams {
                delivery_id: job.delivery_id,
                session_id: job.session_id,
                turn_token: job.turn_token,
                stop_reason,
                final_text,
                truncated,
                steps_summary: progress_ring.steps(),
            };
            let _ = out_tx.send(WorkerOutbound::PromptCompleted {
                rpc_id: job.rpc_id,
                finalized,
            });
        }
        Err(err) => {
            let _ = out_tx.send(WorkerOutbound::PromptFailed {
                rpc_id: job.rpc_id,
                delivery_id: job.delivery_id,
                message: atlink_core::wire::diagnostic_code(&err.to_string()).into(),
            });
        }
    }
}

fn wait_permission_reply_with_heartbeat(
    reply_rx: &Receiver<Result<String, ClientError>>,
    heartbeat: &WorkerHeartbeat,
    deadline: u64,
) -> Result<String, ClientError> {
    loop {
        heartbeat.beat();
        match reply_rx.recv_timeout(Duration::from_millis(50)) {
            Ok(res) => return res,
            Err(RecvTimeoutError::Timeout) => {
                if now_epoch_ms() >= deadline {
                    return Err(ClientError::Backend("等待权限审批超时".into()));
                }
            }
            Err(RecvTimeoutError::Disconnected) => {
                return Err(ClientError::Backend("权限审批通道已关闭".into()));
            }
        }
    }
}

fn timeline(scrubber: &OutboundScrubber, raw: Value) -> Value {
    use serde_json::json;
    let update = &raw["update"];
    let steps = scrubber.structured_steps(update, now_epoch_ms());
    if steps.is_empty() {
        let mut clean = scrubber.scrub_json(&raw);
        if let Some(u) = clean["update"].as_object_mut() {
            u.remove("structuredSteps");
        }
        return clean;
    }
    // 仅投影白名单键；绝不把思考块沿用普通正文发送。
    let mut u = json!({"sessionUpdate":update["sessionUpdate"],"structuredSteps":steps});
    if update["sessionUpdate"] == "agent_thought_chunk" {
        return json!({"sessionId":raw["sessionId"],"update":u});
    }
    if let Some(title) = update["title"].as_str() {
        u["title"] = json!(scrubber.action_label(title, 256));
    }
    if let Some(id) = update["toolCallId"].as_str() {
        u["toolCallId"] = json!(scrubber.preview_text(id, 128));
    }
    json!({"sessionId":raw["sessionId"],"update":u})
}

fn clean_step(scrubber: &OutboundScrubber, step: &str) -> String {
    if let Some(data) = step.strip_prefix("change ")
        && let Ok(v) = serde_json::from_str::<Value>(data)
        && let (Some(path), Some(a), Some(d)) = (
            v["path"].as_str(),
            v["added"].as_u64(),
            v["removed"].as_u64(),
        )
        && scrubber.path_mapper().virtual_to_host(path).is_ok()
        && scrubber.preview_text(path, 512) == path
    {
        return format!(
            "change {}",
            serde_json::json!({"path":path,"added":a,"removed":d})
        );
    }
    scrubber.action_label(step, 512)
}

fn ask_permission(
    req: BackendPermissionRequest,
    session: &str,
    out_tx: &Sender<WorkerOutbound>,
    heartbeat: &WorkerHeartbeat,
) -> Result<String, ClientError> {
    let (reply_tx, reply_rx) = mpsc::sync_channel(1);
    if req.session_id != session {
        return Err(ClientError::Backend("审批会话不匹配".into()));
    }
    let rejected: Vec<_> = req
        .options
        .iter()
        .filter(|o| {
            matches!(
                o.kind,
                atlink_core::PermissionOptionKind::RejectOnce
                    | atlink_core::PermissionOptionKind::RejectAlways
            )
        })
        .map(|o| o.option_id.clone())
        .collect();
    crate::backend::REASON.set(None);
    heartbeat.reason.lock().unwrap().take();
    let expires_at_ms = now_epoch_ms().saturating_add(req.ttl_ms.max(1_000));
    out_tx
        .send(WorkerOutbound::PermissionRequest {
            request: req,
            expires_at_ms,
            reply_tx,
        })
        .map_err(|_| ClientError::Backend("WS 通道已关闭，无法发送权限请求".into()))?;
    let result = wait_permission_reply_with_heartbeat(&reply_rx, heartbeat, expires_at_ms);
    let note = heartbeat.reason.lock().unwrap().take();
    if result.as_ref().is_ok_and(|id| rejected.contains(id)) {
        crate::backend::REASON.set(note);
    }
    result
}

// 仅在区块结束时发送完整摘要，区块间使用独立标识，避免接收方拼接敏感分片。
// 内存上限 4096 字节，超限后整个区块隐藏，后续分片不可覆盖隐藏状态。
#[derive(Default)]
struct ThoughtSummary {
    text: String,
    started: bool,
    block: u32,
    tail: String,
    overflow: bool,
}
impl ThoughtSummary {
    fn forward(
        &mut self,
        scrubber: &OutboundScrubber,
        raw: &Value,
        out: &Sender<WorkerOutbound>,
    ) -> bool {
        let u = &raw["update"];
        if u["sessionUpdate"] == "agent_thought_chunk" {
            let piece = u["content"]["text"].as_str().unwrap_or_default();
            self.overflow |= self.text.len().saturating_add(piece.len()) > 4096;
            if !self.overflow {
                self.text.push_str(piece);
            }
            return !std::mem::replace(&mut self.started, true) && self.block == 0;
        }
        self.flush(scrubber, raw["sessionId"].as_str().unwrap_or_default(), out);
        true
    }
    fn flush(&mut self, scrubber: &OutboundScrubber, sid: &str, out: &Sender<WorkerOutbound>) {
        if std::mem::take(&mut self.started) {
            let id = if self.block == 0 {
                "thought".to_owned()
            } else {
                format!("thought-{}", self.block)
            };
            self.block = self.block.saturating_add(1);
            let joined = format!("{}{}", self.tail, self.text);
            let split_secret = !self.tail.is_empty()
                && !atlink_core::wire::contains_credentials(&self.tail)
                && atlink_core::wire::contains_credentials(&joined);
            self.tail = joined
                .chars()
                .rev()
                .take(128)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            let pending_value = joined
                .strip_suffix(&self.text)
                .is_some_and(|prior| prior.trim_end().to_lowercase().ends_with("bearer"));
            let text = if self.overflow || split_secret || pending_value {
                "[已隐藏]"
            } else {
                &self.text
            };
            let summary = serde_json::json!({"sessionId":sid,"update":{
                "sessionUpdate":"agent_thought_chunk","structuredSteps":[{
                "id":id,"kind":"thought","title":"","status":"done",
                "updatedAtMs":now_epoch_ms(),"detail":scrubber.thought_summary(text,1024)}]}});
            self.text.clear();
            self.overflow = false;
            let _ = out.send(WorkerOutbound::SessionUpdate(summary));
        }
    }
}
#[test]
fn thought_is_redacted_across_chunk_boundaries() {
    use atlink_core::{DetailLevel, HostOs, VirtualPathMapper};
    let scrub = OutboundScrubber::new(
        DetailLevel::Summary,
        VirtualPathMapper::new(HostOs::Posix, None).unwrap(),
    );
    for (parts, expected) in [
        (["Bea", "rer SAMPLE_VALUE"], "[已隐藏]"),
        (["Bearer ", "SAMPLE_VALUE"], "[已隐藏]"),
        (["先读\n", "文件"], "先读\n文件"),
        (["先读", "文件"], "先读文件"),
    ] {
        let mut thought = ThoughtSummary::default();
        let (tx, rx) = mpsc::channel();
        for part in parts {
            let raw = serde_json::json!({"sessionId":"s","update":{"sessionUpdate":"agent_thought_chunk","content":{"text":part},"title":"SAMPLE_VALUE"}});
            if thought.forward(&scrub, &raw, &tx) {
                assert!(!timeline(&scrub, raw).to_string().contains("SAMPLE_VALUE"));
            }
        }
        assert!(rx.try_recv().is_err());
        thought.forward(
            &scrub,
            &serde_json::json!({"sessionId":"s","update":{"sessionUpdate":"plan"}}),
            &tx,
        );
        let WorkerOutbound::SessionUpdate(v) = rx.try_recv().unwrap() else {
            panic!()
        };
        assert_eq!(v["update"]["structuredSteps"][0]["detail"], expected);
        thought.forward(&scrub,&serde_json::json!({"sessionId":"s","update":{"sessionUpdate":"agent_thought_chunk","content":{"text":"结束"}}}),&tx);
        thought.flush(&scrub, "s", &tx);
        let WorkerOutbound::SessionUpdate(last) = rx.try_recv().unwrap() else {
            panic!()
        };
        assert_eq!(last["update"]["structuredSteps"][0]["detail"], "结束");
        assert_ne!(
            v["update"]["structuredSteps"][0]["id"],
            last["update"]["structuredSteps"][0]["id"]
        );
    }
}

#[test]
fn review_split_thought_across_plan() {
    use atlink_core::{DetailLevel, HostOs, VirtualPathMapper};
    let scrub = OutboundScrubber::new(
        DetailLevel::Summary,
        VirtualPathMapper::new(HostOs::Posix, None).unwrap(),
    );
    let (tx, rx) = mpsc::channel();
    let mut summary = ThoughtSummary::default();
    for part in ["Bea", "rer SAMPLE_VALUE"] {
        summary.forward(&scrub,&serde_json::json!({"sessionId":"s","update":{"sessionUpdate":"agent_thought_chunk","content":{"text":part}}}),&tx);
        summary.forward(
            &scrub,
            &serde_json::json!({"sessionId":"s","update":{"sessionUpdate":"plan"}}),
            &tx,
        );
    }
    assert_eq!(
        rx.try_iter()
            .filter_map(|event| match event {
                WorkerOutbound::SessionUpdate(v) => Some(v),
                _ => None,
            })
            .filter(|v| v.to_string().contains("SAMPLE_VALUE"))
            .count(),
        0
    );
}
