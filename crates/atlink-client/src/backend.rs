//! 通用本地 Agent 后端抽象接口（供 `atlink-cli` stdio ACP 桥接、`clat` 宿主机与测试夹具共用）。

use crate::error::ClientError;
use atlink_core::{PermissionOption, SessionMetadata, VirtualProjectInfo};
use serde_json::Value;
use std::sync::Arc;

/// 单轮 `session/prompt` 执行期间后端产出的流式事件。
#[derive(Debug, Clone)]
pub enum TurnStreamEvent {
    /// 后端仍在等待存活子进程输出时的轻量保活心跳（仅刷新 `WorkerHeartbeat`，不产生 WS 帧）。
    Heartbeat,
    /// 正文输出增量（物理写入独立的 256 KB `FinalTextAccumulator`，不受进度缓冲丢旧影响）。
    TextDelta(String),
    /// 进度步骤摘要（写入 32 步有界 `ProgressStepRing`）。
    ProgressStep(String),
    /// 标准 ACP `session/update` 参数对象（出站前统一经 `OutboundScrubber` 脱敏）。
    SessionUpdate(Value),
}

/// 后端发出的权限审批请求草稿（由 `atlink-client` 剥离 `allow_always` 并签 `hostSigBase64`）。
#[derive(Debug, Clone)]
pub struct BackendPermissionRequest {
    /// 仅供本机提取白名单字段，不直接序列化。
    pub raw_input: Option<Value>,
    /// 可选的调用方指定审批 ID（缺省 `None` 时由 `atlink-client` 自动生成；
    /// 供 `CLAT` 等宿主机与本地审批表共用同一 ID 实现双面首答即赢单飞仲裁）。
    pub perm_request_id: Option<String>,
    pub session_id: String,
    pub tool_call_id: String,
    pub summary_text: String,
    pub options: Vec<PermissionOption>,
    pub ttl_ms: u64,
}

/// 权限请求执行器的回调句柄（屏蔽底层传输与单飞细节）。
pub type PermissionRequester<'a> =
    &'a mut dyn FnMut(BackendPermissionRequest) -> Result<String, ClientError>;

/// 跨线程取消句柄，供 WS 读线程在 Worker 执行 `run_prompt` 期间立即下发 `session/cancel`。
pub trait CancelHandle: Send + Sync {
    fn steer_turn(&self, _params: Value) -> Result<Value, ClientError> {
        unsupported()
    }
    /// 取消指定会话当前活跃回合。
    fn cancel_session(&self, session_id: &str);
}

/// 空取消句柄（供无需取消语义的简单测试后端使用）。
pub struct NoopCancelHandle;

impl CancelHandle for NoopCancelHandle {
    fn cancel_session(&self, _session_id: &str) {}
}

/// 通用 Agent 后端 trait（严禁按 Agent 名称做协议分支，全部能力通过 `initialize` 协商）。
pub trait AgentBackend: Send {
    /// 受限回合只能进入独立只读执行器，未提供实现时禁止回退至普通会话。
    fn run_readonly(
        &mut self,
        _project: &str,
        _session: &str,
        _text: &str,
        _emit: &mut dyn FnMut(TurnStreamEvent),
    ) -> Result<String, ClientError> {
        Err(ClientError::Backend("readonly_unavailable".into()))
    }

    fn session_controls(
        &mut self,
        _project_id: &str,
        _session_id: &str,
    ) -> Result<Value, ClientError> {
        unsupported()
    }
    fn set_session_control(&mut self, _params: Value) -> Result<Value, ClientError> {
        unsupported()
    }
    fn steer_turn(&self, params: Value) -> Result<Value, ClientError> {
        self.cancel_handle().steer_turn(params)
    }

    fn control_handle(&self) -> Option<Arc<dyn ControlHandle>> {
        None
    }

    /// 返回可供 WS 读线程并发触发 `session/cancel` 的取消句柄。
    fn cancel_handle(&self) -> Arc<dyn CancelHandle> {
        Arc::new(NoopCancelHandle)
    }

    /// 处理 ACP `initialize` 请求并返回标准 JSON-RPC result（包含 `agentCapabilities`）。
    fn initialize(&mut self, params: Value) -> Result<Value, ClientError>;

    /// 处理 ACP `session/new`（`cwd` 已从 `/@at-project/<projectId>` 重写为宿主机真实路径）。
    fn create_session(&mut self, params: Value) -> Result<Value, ClientError>;

    /// 处理 ACP `session/load` 或 `session/resume`。
    fn load_or_resume_session(&mut self, method: &str, params: Value)
    -> Result<Value, ClientError>;

    /// 可选：返回自定义脱敏虚拟项目目录；默认返回 `Ok(None)`，由 `atlink-client` 从 `VirtualPathMapper` 自动生成。
    fn list_projects(&mut self) -> Result<Option<Vec<VirtualProjectInfo>>, ClientError> {
        Ok(None)
    }

    /// 可选：返回指定宿主机项目目录下的轻量会话目录元数据（严禁返回聊天正文）；默认 `Ok(None)` 表示不支持。
    fn list_sessions(&mut self, _cwd: &str) -> Result<Option<Vec<SessionMetadata>>, ClientError> {
        Ok(None)
    }

    /// 执行一次 `session/prompt` 回合，返回最终 `stopReason`（如 `"end_turn"` / `"cancelled"`）。
    fn run_prompt(
        &mut self,
        params: Value,
        emit_event: &mut dyn FnMut(TurnStreamEvent),
        request_permission: PermissionRequester<'_>,
    ) -> Result<String, ClientError>;
}

/// 非推理控制入口，部署者仅在具备对应权威状态时实现。
pub trait ControlHandle: Send + Sync {
    /// 仅本机配置可以放行，忽略子进程或远端提交的同名字段。
    fn allow_detail_preview(&self, _perm: &str) -> bool {
        false
    }
    /// 文件回传须独立协商附件能力，不能从定时任务能力推断。
    fn attachments_connected(
        &self,
        _connection: atlink_core::wire::ext::ScheduleConnection,
        _guard: ConnectionGuard,
    ) {
    }
    /// 只在任务与动态发布均协商成功后通知调度宿主。连接失效后不得再启动工作。
    fn schedule_connected(
        &self,
        _connection: atlink_core::wire::ext::ScheduleConnection,
        _guard: ConnectionGuard,
    ) {
    }

    fn away(
        &self,
        _authority: &ScheduleAuthority,
        _method: &str,
        _request: Value,
    ) -> Result<Value, (i64, &'static str)> {
        Err((-32601, "unsupported_capability"))
    }
    /// 只读问答。宿主须独立检查本机授权、绑定、项目和会话。
    fn history(
        &self,
        _authority: &ScheduleAuthority,
        _request: atlink_core::wire::ext::HistoryRequest,
    ) -> Result<atlink_core::wire::ext::HistoryPage, (i64, &'static str)> {
        Err((-32601, "unsupported_capability"))
    }
    fn memory(
        &self,
        _authority: &ScheduleAuthority,
        _method: &str,
        _request: Value,
    ) -> Result<Value, (i64, &'static str)> {
        Err((-32601, "unsupported_capability"))
    }
    fn skills(
        &self,
        _authority: &ScheduleAuthority,
        _method: &str,
        _request: Value,
    ) -> Result<Value, (i64, &'static str)> {
        Err((-32601, "unsupported_capability"))
    }
    fn connectors(
        &self,
        _authority: &ScheduleAuthority,
        _method: &str,
        _request: Value,
    ) -> Result<Value, (i64, &'static str)> {
        Err((-32601, "unsupported_capability"))
    }
    fn schedule(
        &self,
        _authority: &ScheduleAuthority,
        _method: &str,
        _request: Value,
    ) -> Result<Value, (i64, &'static str)> {
        Err((-32601, "unsupported_capability"))
    }
    fn request(&self, method: &str, params: Value) -> Result<Value, (i64, &'static str)>;
}

/// Transport-issued authority. The handler must check liveness again inside
/// its write lock, after any potentially blocking project selection.
pub struct ScheduleAuthority {
    pub hub_url: String,
    pub connection: atlink_core::wire::ext::ScheduleConnection,
    pub rpc_id: String,
    pub active_grants: std::collections::BTreeMap<String, i64>,
    pub(crate) expires_at_ms: u64,
    pub(crate) closed: Arc<std::sync::atomic::AtomicBool>,
}
/// 原连接关闭后立即作废。此句柄不能构造新控制请求。
#[derive(Clone)]
pub struct ConnectionGuard(pub(crate) Arc<std::sync::atomic::AtomicBool>);

impl ConnectionGuard {
    pub fn connected(&self) -> bool {
        !self.0.load(std::sync::atomic::Ordering::Acquire)
    }
}

impl ScheduleAuthority {
    pub fn connection_guard(&self) -> ConnectionGuard {
        ConnectionGuard(self.closed.clone())
    }

    pub fn live(&self) -> bool {
        !self.closed.load(std::sync::atomic::Ordering::Acquire)
            && crate::transport::worker::now_epoch_ms() < self.expires_at_ms
    }
}

fn unsupported() -> Result<Value, ClientError> {
    Err(ClientError::Backend("unsupported_capability".into()))
}

thread_local! {
    pub(crate) static REASON: std::cell::RefCell<Option<String>>=const{std::cell::RefCell::new(None)};
}
/// 拒绝说明只在正在等待的后端线程消费一次，绝不作为授权依据。
pub fn take_rejection_reason() -> Option<String> {
    REASON.take()
}
