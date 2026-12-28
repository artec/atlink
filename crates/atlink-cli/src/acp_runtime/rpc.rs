use super::process::{Process, message_error};
use super::{AdapterSpec, Result};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    time::{Duration, Instant},
};
pub(crate) struct Rpc {
    process: Process,
    id: u64,
    pub(super) spec: AdapterSpec,
    pub init: Value,
    pub controls: super::controls::Controls,
    pub loaded: HashSet<String>,
}

impl Rpc {
    pub fn spawn(
        program: &str,
        args: &[String],
        cwd: Option<&str>,
        spec: AdapterSpec,
    ) -> Result<Self> {
        let mut rpc = Self {
            process: Process::spawn(program, args, cwd)?,
            id: 0,
            spec,
            init: Value::Null,
            controls: Default::default(),
            loaded: HashSet::new(),
        };
        rpc.init = rpc.call(
            "initialize",
            json!({
                "protocolVersion": 1,
                "clientCapabilities": {
                    "fs": {"readTextFile": false, "writeTextFile": false},
                    "terminal": false
                }
            }),
        )?;
        Ok(rpc)
    }

    pub fn needs_local_history(&self) -> bool {
        self.spec.kind == super::JobKind::DeepSeek
            && self.init["agentCapabilities"]["loadSession"] != true
            && self.init["agentCapabilities"]["load_session"] != true
    }
    pub fn exited(&mut self) -> bool {
        self.process.exited()
    }
    pub fn send(&mut self, v: Value) -> Result<()> {
        self.process.send(v)
    }
    pub fn next(&mut self) -> Result<Option<Value>> {
        self.process.next()
    }

    pub fn reject(&mut self, v: &Value) -> Result<()> {
        if v.get("method").is_some() && v.get("id").is_some() {
            self.send(json!({
                "jsonrpc": "2.0",
                "id": v["id"],
                "error": {"code": -32601, "message": "unsupported"}
            }))?;
        }
        Ok(())
    }

    pub fn start(&mut self, method: &str, params: Value) -> Result<u64> {
        self.id += 1;
        let id = self.id;
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))?;
        Ok(id)
    }

    pub fn call_with(
        &mut self,
        method: &str,
        params: Value,
        mut note: impl FnMut(&Value) -> Result<()>,
    ) -> Result<Value> {
        let sid = params["sessionId"].as_str().map(String::from);
        let id = self.start(method, params)?;
        let started = Instant::now();
        while started.elapsed() < Duration::from_secs(30) {
            let Some(v) = self.next()? else { continue };
            if v.get("method").is_none() && v["id"] == id {
                // 缺少原生模式切换时，沿用已声明的兼容钩子，审批回调仍一律拒绝。
                if method == "session/set_mode"
                    && v["error"]["code"] == -32601
                    && matches!(
                        self.spec.kind,
                        super::JobKind::DeepSeek | super::JobKind::Qoder | super::JobKind::Gemini
                    )
                {
                    return Err(super::ClientError::Backend("mode_unavailable".into()));
                }
                let result = result(v, self.spec)?;
                if let Some(id) = sid.as_deref().or_else(|| result["sessionId"].as_str()) {
                    self.controls.update(id, &result);
                }
                return Ok(result);
            }
            self.reject(&v)?;
            if v["method"] == "session/update"
                && let Some(id) = v["params"]["sessionId"].as_str()
            {
                self.controls.update(id, &v["params"]["update"]);
            }
            note(&v)?;
        }
        Err(super::ClientError::Backend("turn_timeout".into()))
    }

    pub fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        self.call_with(method, params, |_| Ok(()))
    }
}

pub(super) fn result(v: Value, _spec: AdapterSpec) -> Result<Value> {
    if v.get("error").is_some() {
        return Err(message_error(&v["error"]));
    }
    Ok(v.get("result").cloned().unwrap_or_else(|| json!({})))
}
