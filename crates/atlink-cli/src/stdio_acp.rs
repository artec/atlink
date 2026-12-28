//! 通用外部 stdio JSON-RPC 2.0 ACP Agent 桥接后端（AL-I11：零 Agent 名称硬编码）。
//!
//! 使用独立轻量 stdout 读线程 + `recv_timeout(50ms)` 与 `child.try_wait()`，
//! 确保外部 Agent 长时间思考期间持续刷新 Worker 心跳而不误触 Pong 假活自断。

use crate::acp_runtime::{
    controls::{Controls, denied},
    events::*,
    files,
    process::Process,
    steer::Steering,
};
use atlink_client::{
    AgentBackend, CancelHandle, ClientError, PermissionRequester, TurnStreamEvent,
};
use atlink_core::{JsonRpcFrame, JsonRpcId};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::{
    io::Write,
    process::ChildStdin,
    sync::{Arc, Mutex},
};

/// 通过共享子进程 stdin 发送 `session/cancel` 的跨线程取消句柄。
struct StdioCancelHandle {
    stdin: Arc<Mutex<ChildStdin>>,
    steering: Arc<Steering>,
}

impl CancelHandle for StdioCancelHandle {
    fn steer_turn(&self, p: Value) -> Result<Value, ClientError> {
        self.steering.submit(p)
    }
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
    process: Process,
    next_id: i64,
    controls: Controls,
    steering: Arc<Steering>,
    projects: HashMap<String, String>,
    routes: HashMap<String, String>,
    native_image: bool,
}

impl StdioAcpBackend {
    /// 启动目标 stdio ACP 子进程并建立按行分隔的 JSON-RPC 2.0 管道与非阻塞读线程。
    pub fn spawn(
        program: &str,
        args: &[String],
        _inherit_stderr: bool,
    ) -> Result<Self, ClientError> {
        // 不允许把不受控的 stderr 写进服务日志。
        Ok(Self {
            process: Process::spawn(program, args, None)?,
            next_id: 1,
            controls: Default::default(),
            steering: Default::default(),
            projects: Default::default(),
            routes: Default::default(),
            native_image: false,
        })
    }

    pub(crate) fn with_projects(mut self, projects: &[(String, String)]) -> Self {
        self.projects = projects.iter().cloned().collect();
        self
    }

    fn session(&mut self, method: &str, params: Value) -> Result<Value, ClientError> {
        let cwd = params["cwd"].as_str().map(str::to_owned);
        let mut sid = params["sessionId"].as_str().map(str::to_owned);
        let result = self.call_simple_rpc(method, params)?;
        if let Some(id) = result["sessionId"].as_str() {
            if sid.as_deref().is_some_and(|s| s != id) {
                return Err(denied());
            }
            sid = Some(id.to_owned());
        }
        if let (Some(path), Some(id)) = (cwd, sid) {
            if self.routes.get(&id).is_some_and(|prev| prev != &path) {
                return Err(denied());
            }
            self.controls.update(&id, &result);
            self.routes.insert(id, path);
        }
        Ok(result)
    }
    fn alloc_id(&mut self) -> JsonRpcId {
        let id = self.next_id;
        self.next_id += 1;
        JsonRpcId::Number(id)
    }

    fn write_frame(&self, frame: &JsonRpcFrame) -> Result<(), ClientError> {
        self.process.send(serde_json::to_value(frame)?)
    }
    fn read_next_jsonrpc(
        &mut self,
        mut tick: Option<&mut dyn FnMut()>,
    ) -> Result<JsonRpcFrame, ClientError> {
        loop {
            if let Some(v) = self.process.next()? {
                if let Ok(frame) = serde_json::from_value(v) {
                    return Ok(frame);
                }
            } else if let Some(cb) = tick.as_deref_mut() {
                cb();
            }
        }
    }
    fn call_simple_rpc(&mut self, method: &str, params: Value) -> Result<Value, ClientError> {
        let id = self.alloc_id();
        self.write_frame(&JsonRpcFrame::request(id.clone(), method, params))?;
        loop {
            let frame = self.read_next_jsonrpc(None)?;
            if frame.method.as_deref() == Some("session/update")
                && let Some(p) = &frame.params
                && let Some(id) = p["sessionId"].as_str()
            {
                self.controls.update(id, &p["update"]);
            }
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
        let offered: Vec<_> = draft
            .options
            .iter()
            .filter(|o| {
                matches!(
                    o.kind,
                    atlink_core::PermissionOptionKind::AllowOnce
                        | atlink_core::PermissionOptionKind::RejectOnce
                )
            })
            .map(|o| o.option_id.clone())
            .collect();
        let choice = request_permission(draft)
            .ok()
            .filter(|id| offered.contains(id));
        let response = JsonRpcFrame::success(child_req_id, permission_result(choice));
        self.write_frame(&response)
    }
}

impl AgentBackend for StdioAcpBackend {
    fn cancel_handle(&self) -> Arc<dyn CancelHandle> {
        Arc::new(StdioCancelHandle {
            stdin: Arc::clone(&self.process.stdin),
            steering: self.steering.clone(),
        })
    }

    fn initialize(&mut self, mut params: Value) -> Result<Value, ClientError> {
        if let Some(obj) = params.as_object_mut() {
            obj.entry("protocolVersion").or_insert_with(|| json!(1));
        }
        let mut result = self.call_simple_rpc("initialize", params)?;
        self.native_image = result["agentCapabilities"]["promptCapabilities"]["image"] == true;
        if let Some(caps) = result["agentCapabilities"].as_object_mut() {
            let meta = caps.entry("_meta").or_insert_with(|| json!({}));
            if let Some(m) = meta.as_object_mut() {
                for key in [
                    "cn.at/sessions.history",
                    "cn.at/schedules.draft",
                    "cn.at/attachments",
                    "cn.at/activity.publish",
                    atlink_core::wire::ext::CAP_BRIEFINGS_FOLLOWUP,
                ] {
                    m.remove(key);
                }
                m.insert(
                    atlink_core::wire::ext::CAP_SESSION_CONTROLS.into(),
                    json!(true),
                );
            }
        }
        Ok(result)
    }

    fn session_controls(&mut self, project: &str, id: &str) -> Result<Value, ClientError> {
        let cwd = self.projects.get(project).ok_or_else(denied)?;
        if self.routes.get(id) != Some(cwd) {
            return Err(denied());
        }
        Ok(self.controls.snapshot(id))
    }
    fn set_session_control(&mut self, params: Value) -> Result<Value, ClientError> {
        let p: atlink_core::wire::ext::SetSessionControl = serde_json::from_value(params)?;
        self.session_controls(&p.project_id, &p.session_id)?;
        let (method, request) = self.controls.request(&p)?;
        let result = self.call_simple_rpc(method, request)?;
        Ok(self.controls.saved(&p, &result))
    }

    fn create_session(&mut self, mut params: Value) -> Result<Value, ClientError> {
        if let Some(obj) = params.as_object_mut() {
            obj.entry("mcpServers").or_insert_with(|| json!([]));
        }
        self.session("session/new", params)
    }

    fn load_or_resume_session(
        &mut self,
        method: &str,
        mut params: Value,
    ) -> Result<Value, ClientError> {
        if let Some(obj) = params.as_object_mut() {
            obj.entry("mcpServers").or_insert_with(|| json!([]));
        }
        self.session(method, params)
    }

    fn run_prompt(
        &mut self,
        mut params: Value,
        emit_event: &mut dyn FnMut(TurnStreamEvent),
        request_permission: PermissionRequester<'_>,
    ) -> Result<String, ClientError> {
        if params["_meta"]
            .get(atlink_core::wire::ext::CAP_BRIEFINGS_FOLLOWUP)
            .is_some()
        {
            return Err(ClientError::Backend("followup_not_authorized".into()));
        }
        let id = self.alloc_id();
        let sid = params["sessionId"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| ClientError::Backend("缺少目标会话".into()))?
            .to_owned();
        let _files = if params.get("prompt").is_some() {
            params["prompt"] = Value::Array(files::prompt_blocks(&params)?);
            if !self.native_image {
                files::fallback_images(&mut params)?
            } else {
                vec![]
            }
        } else {
            vec![]
        };
        self.write_frame(&JsonRpcFrame::request(id.clone(), "session/prompt", params))?;
        let steering = self.steering.clone();
        let mut window = steering.open(&sid);
        loop {
            if let Some(p) = window.take() {
                self.process.send(json!({"jsonrpc":"2.0","id":window.request_id(),"method":atlink_core::wire::METHOD_STEER,"params":p}))?;
            }
            let Some(v) = self.process.next()? else {
                emit_event(TurnStreamEvent::Heartbeat);
                continue;
            };
            if window.matches(&v) {
                window.complete(v["result"]["accepted"] == true);
                continue;
            }
            let Ok(frame) = serde_json::from_value::<JsonRpcFrame>(v) else {
                continue;
            };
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
                    self.controls.update(&sid, &update_params["update"]);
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

fn extract_rpc_result(_method: &str, frame: JsonRpcFrame) -> Result<Value, ClientError> {
    if let Some(err) = frame.error {
        return Err(ClientError::Backend(
            atlink_core::wire::diagnostic_code(&err.message).into(),
        ));
    }
    Ok(frame.result.unwrap_or_else(|| json!({})))
}
