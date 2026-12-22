//! 通用外部 stdio JSON-RPC 2.0 ACP Agent 桥接后端（AL-I11：零 Agent 名称硬编码）。
//!
//! 使用独立轻量 stdout 读线程 + `recv_timeout(50ms)` 与 `child.try_wait()`，
//! 确保外部 Agent 长时间思考期间持续刷新 Worker 心跳而不误触 Pong 假活自断。

use atlink_client::{
    AgentBackend, BackendPermissionRequest, CancelHandle, ClientError, PermissionRequester,
    TurnStreamEvent,
};
use atlink_core::{JsonRpcFrame, JsonRpcId, PermissionOption, PermissionOptionKind};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// 通过共享子进程 stdin 发送 `session/cancel` 的跨线程取消句柄。
struct StdioCancelHandle {
    stdin: Arc<Mutex<ChildStdin>>,
}

impl CancelHandle for StdioCancelHandle {
    fn cancel_session(&self, session_id: &str) {
        let note = JsonRpcFrame::notification("session/cancel", json!({ "sessionId": session_id }));
        if let Ok(line) = serde_json::to_string(&note)
            && let Ok(mut guard) = self.stdin.lock()
        {
            let _ = writeln!(guard, "{line}");
            let _ = guard.flush();
        }
    }
}

/// 通用 stdio ACP 桥接后端：直接透传任意标准 ACP 子进程（如 `agy acp`、`codex-acp`、mock ACP）。
pub struct StdioAcpBackend {
    child: Child,
    stdin: Arc<Mutex<ChildStdin>>,
    stdout_rx: Receiver<Result<String, std::io::Error>>,
    _reader_thread: JoinHandle<()>,
    next_id: i64,
}

impl StdioAcpBackend {
    /// 启动目标 stdio ACP 子进程并建立按行分隔的 JSON-RPC 2.0 管道与非阻塞读线程。
    pub fn spawn(
        program: &str,
        args: &[String],
        inherit_stderr: bool,
    ) -> Result<Self, ClientError> {
        let mut cmd = Command::new(program);
        cmd.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(if inherit_stderr {
                Stdio::inherit()
            } else {
                Stdio::null()
            });

        let mut child = cmd.spawn().map_err(|e| {
            ClientError::Backend(format!("启动外部 ACP 进程 `{program}` 失败：{e}"))
        })?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| ClientError::Backend("无法接管子进程 stdin".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| ClientError::Backend("无法接管子进程 stdout".into()))?;

        let (tx, stdout_rx) = mpsc::channel();
        let reader_thread = spawn_stdout_reader(stdout, tx);

        Ok(Self {
            child,
            stdin: Arc::new(Mutex::new(stdin)),
            stdout_rx,
            _reader_thread: reader_thread,
            next_id: 1,
        })
    }

    fn alloc_id(&mut self) -> JsonRpcId {
        let id = self.next_id;
        self.next_id += 1;
        JsonRpcId::Number(id)
    }

    fn write_frame(&self, frame: &JsonRpcFrame) -> Result<(), ClientError> {
        let encoded = serde_json::to_string(frame)?;
        let mut guard = self
            .stdin
            .lock()
            .map_err(|_| ClientError::Backend("子进程 stdin 锁已中毒".into()))?;
        writeln!(guard, "{encoded}")?;
        guard.flush()?;
        Ok(())
    }

    fn read_next_jsonrpc(
        &mut self,
        mut on_wait_tick: Option<&mut dyn FnMut()>,
    ) -> Result<JsonRpcFrame, ClientError> {
        loop {
            match self.stdout_rx.recv_timeout(Duration::from_millis(50)) {
                Ok(Ok(line)) => {
                    let trimmed = line.trim();
                    if trimmed.is_empty() || !trimmed.starts_with('{') {
                        continue;
                    }
                    if let Ok(frame) = serde_json::from_str::<JsonRpcFrame>(trimmed) {
                        return Ok(frame);
                    }
                }
                Ok(Err(io_err)) => return Err(ClientError::Io(io_err)),
                Err(RecvTimeoutError::Timeout) => {
                    if let Some(status) = self.child.try_wait()? {
                        return Err(ClientError::Backend(format!(
                            "外部 ACP 子进程已意外退出：{status}"
                        )));
                    }
                    if let Some(cb) = on_wait_tick.as_deref_mut() {
                        cb();
                    }
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(ClientError::Backend(
                        "外部 ACP 子进程 stdout 已意外关闭".into(),
                    ));
                }
            }
        }
    }

    fn call_simple_rpc(&mut self, method: &str, params: Value) -> Result<Value, ClientError> {
        let id = self.alloc_id();
        self.write_frame(&JsonRpcFrame::request(id.clone(), method, params))?;
        loop {
            let frame = self.read_next_jsonrpc(None)?;
            if frame.method.is_none() && frame.id.as_ref() == Some(&id) {
                return extract_rpc_result(method, frame);
            }
        }
    }

    fn handle_child_permission_request(
        &self,
        frame: JsonRpcFrame,
        request_permission: PermissionRequester<'_>,
    ) -> Result<(), ClientError> {
        let Some(child_req_id) = frame.id else {
            return Ok(());
        };
        let params = frame.params.unwrap_or_else(|| json!({}));
        let draft = parse_child_permission_request(&params);
        let response = match request_permission(draft) {
            Ok(option_id) => JsonRpcFrame::success(
                child_req_id,
                json!({ "outcome": { "outcome": "selected", "optionId": option_id } }),
            ),
            Err(_) => JsonRpcFrame::success(
                child_req_id,
                json!({ "outcome": { "outcome": "cancelled" } }),
            ),
        };
        self.write_frame(&response)
    }
}

fn spawn_stdout_reader(
    stdout: ChildStdout,
    tx: mpsc::Sender<Result<String, std::io::Error>>,
) -> JoinHandle<()> {
    thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut buf = String::new();
        loop {
            buf.clear();
            match reader.read_line(&mut buf) {
                Ok(0) => break,
                Ok(_) => {
                    if tx.send(Ok(buf.clone())).is_err() {
                        break;
                    }
                }
                Err(err) => {
                    let _ = tx.send(Err(err));
                    break;
                }
            }
        }
    })
}

impl Drop for StdioAcpBackend {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl AgentBackend for StdioAcpBackend {
    fn cancel_handle(&self) -> Arc<dyn CancelHandle> {
        Arc::new(StdioCancelHandle {
            stdin: Arc::clone(&self.stdin),
        })
    }

    fn initialize(&mut self, mut params: Value) -> Result<Value, ClientError> {
        if let Some(obj) = params.as_object_mut() {
            obj.entry("protocolVersion").or_insert_with(|| json!(1));
        }
        self.call_simple_rpc("initialize", params)
    }

    fn create_session(&mut self, mut params: Value) -> Result<Value, ClientError> {
        if let Some(obj) = params.as_object_mut() {
            obj.entry("mcpServers").or_insert_with(|| json!([]));
        }
        self.call_simple_rpc("session/new", params)
    }

    fn load_or_resume_session(
        &mut self,
        method: &str,
        mut params: Value,
    ) -> Result<Value, ClientError> {
        if let Some(obj) = params.as_object_mut() {
            obj.entry("mcpServers").or_insert_with(|| json!([]));
        }
        self.call_simple_rpc(method, params)
    }

    fn run_prompt(
        &mut self,
        params: Value,
        emit_event: &mut dyn FnMut(TurnStreamEvent),
        request_permission: PermissionRequester<'_>,
    ) -> Result<String, ClientError> {
        let id = self.alloc_id();
        let sid = params["sessionId"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| ClientError::Backend("缺少目标会话".into()))?
            .to_owned();
        self.write_frame(&JsonRpcFrame::request(id.clone(), "session/prompt", params))?;
        loop {
            let mut beat = || emit_event(TurnStreamEvent::Heartbeat);
            let frame = self.read_next_jsonrpc(Some(&mut beat))?;
            if frame.method.is_none() && frame.id.as_ref() == Some(&id) {
                let res = extract_rpc_result("session/prompt", frame)?;
                let stop_reason = res
                    .get("stopReason")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| ClientError::Backend("外部 ACP 缺少 stopReason".into()))?
                    .to_string();
                return Ok(stop_reason);
            }
            let matches = frame.params.as_ref().is_some_and(|p| p["sessionId"] == sid);
            match frame.method.as_deref() {
                Some("session/update") if matches => {
                    let update_params = frame.params.unwrap_or(Value::Null);
                    emit_acp_update_events(&update_params, emit_event);
                }
                Some("session/request_permission") => {
                    if matches {
                        self.handle_child_permission_request(frame, request_permission)?;
                    } else if let Some(id) = frame.id {
                        self.write_frame(&JsonRpcFrame::success(
                            id,
                            json!({"outcome":{"outcome":"cancelled"}}),
                        ))?;
                    }
                }
                _ => {}
            }
        }
    }
}

fn extract_rpc_result(method: &str, frame: JsonRpcFrame) -> Result<Value, ClientError> {
    if let Some(err) = frame.error {
        return Err(ClientError::Backend(format!(
            "外部 ACP `{method}` 返回错误 ({}): {}",
            err.code, err.message
        )));
    }
    Ok(frame.result.unwrap_or_else(|| json!({})))
}

pub(crate) fn emit_acp_update_events(
    update_params: &Value,
    emit_event: &mut dyn FnMut(TurnStreamEvent),
) {
    let update = update_params.get("update").unwrap_or(update_params);
    let kind = update
        .get("sessionUpdate")
        .and_then(Value::as_str)
        .unwrap_or("");

    if kind == "agent_message_chunk"
        && let Some(text) = extract_chunk_text(update)
    {
        emit_event(TurnStreamEvent::TextDelta(text.to_string()));
    } else if matches!(kind, "tool_call" | "tool_call_update") {
        let title = update
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("tool_call");
        emit_event(TurnStreamEvent::ProgressStep(title.to_string()));
    }
    emit_event(TurnStreamEvent::SessionUpdate(update_params.clone()));
}

fn extract_chunk_text(update: &Value) -> Option<&str> {
    let content = update.get("content")?;
    if content.get("type").and_then(Value::as_str) == Some("text") {
        return content.get("text").and_then(Value::as_str);
    }
    content.as_str()
}

pub(crate) fn parse_child_permission_request(params: &Value) -> BackendPermissionRequest {
    let session_id = params
        .get("sessionId")
        .and_then(Value::as_str)
        .unwrap_or("default")
        .to_string();
    let tool_call = params.get("toolCall");
    let tool_call_id = tool_call
        .and_then(|t| t.get("toolCallId"))
        .and_then(Value::as_str)
        .unwrap_or("tc-unknown")
        .to_string();
    let summary_text = tool_call
        .and_then(|t| t.get("title"))
        .and_then(Value::as_str)
        .unwrap_or("Permission required")
        .to_string();

    let options = params
        .get("options")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| {
                    let option_id = v.get("optionId")?.as_str()?.to_string();
                    let name = v
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or(&option_id)
                        .to_string();
                    let kind = match v.get("kind").and_then(Value::as_str).unwrap_or("") {
                        "allow_once" => PermissionOptionKind::AllowOnce,
                        "allow_always" => PermissionOptionKind::AllowAlways,
                        "reject_once" => PermissionOptionKind::RejectOnce,
                        "reject_always" => PermissionOptionKind::RejectAlways,
                        _ => PermissionOptionKind::Other,
                    };
                    Some(PermissionOption {
                        option_id,
                        name,
                        kind,
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    BackendPermissionRequest {
        perm_request_id: None,
        session_id,
        tool_call_id,
        summary_text,
        options,
        ttl_ms: 60_000,
    }
}
