use super::*;
use std::{
    io::{BufRead, BufReader, Read, Write},
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver, RecvTimeoutError},
    time::{Duration, Instant},
};

pub(super) struct Rpc {
    child: Child,
    diagnostic: crate::acp_runtime::process::Diagnostic,
    inbox: Receiver<Value>,
    id: u64,
    pub session_id: Option<String>,
    pub session_file: Option<String>,
}
impl Rpc {
    pub fn spawn(
        program: &str,
        args: &[String],
        cwd: &str,
        extra_env: &[(&str, &str)],
    ) -> Result<Self> {
        let mut cmd = Command::new(program);
        cmd.args(args)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn()?;
        let mut stdout = BufReader::new(child.stdout.take().ok_or_else(error)?);
        let (tx, inbox) = mpsc::sync_channel(128);
        std::thread::spawn(move || {
            loop {
                let mut line = Vec::new();
                if stdout
                    .by_ref()
                    .take(32 * 1024 * 1024)
                    .read_until(b'\n', &mut line)
                    .is_err()
                    || line.last() != Some(&b'\n')
                {
                    break;
                }
                let Ok(v) = serde_json::from_slice(&line) else {
                    continue;
                };
                if tx.send(v).is_err() {
                    break;
                }
            }
        });
        let mut rpc = Self {
            diagnostic: crate::acp_runtime::process::Diagnostic::watch(&mut child),
            child,
            inbox,
            id: 0,
            session_id: None,
            session_file: None,
        };
        let _ = rpc.refresh_state()?;
        Ok(rpc)
    }
    pub fn exited(&mut self) -> bool {
        !matches!(self.child.try_wait(), Ok(None))
    }
    pub fn send(&mut self, v: Value) -> Result<()> {
        let input = self.child.stdin.as_mut().ok_or_else(error)?;
        writeln!(input, "{v}")
            .and_then(|_| input.flush())
            .map_err(|_| error())
    }
    pub fn next(&mut self) -> Result<Option<Value>> {
        match self.inbox.recv_timeout(Duration::from_millis(200)) {
            Ok(v) => Ok(Some(v)),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(_) => Err(self.diagnostic.failed()),
        }
    }
    pub fn cancel_ui(&mut self, v: &Value) -> Result<()> {
        let interactive = matches!(
            v["method"].as_str(),
            Some("confirm" | "select" | "input" | "editor")
        );
        if interactive && let Some(id) = v["id"].as_str() {
            self.send(json!({
                "type": "extension_ui_response",
                "id": id,
                "cancelled": true
            }))?;
        }
        Ok(())
    }
    pub fn start(&mut self, command: &str, mut payload: Value) -> Result<String> {
        self.id += 1;
        let id = format!("req-{}", self.id);
        let obj = payload.as_object_mut().ok_or_else(error)?;
        obj.insert("id".into(), Value::String(id.clone()));
        obj.insert("type".into(), Value::String(command.into()));
        self.send(payload)?;
        Ok(id)
    }
    pub fn call(&mut self, command: &str, payload: Value) -> Result<Value> {
        let id = self.start(command, payload)?;
        let started = Instant::now();
        while started.elapsed() < Duration::from_secs(30) {
            let Some(v) = self.next()? else { continue };
            if v["type"] == "extension_ui_request" {
                self.cancel_ui(&v)?;
                continue;
            }
            if v["type"] == "response" && v["id"] == id {
                if v["success"] != true {
                    return Err(crate::acp_runtime::process::message_error(&v["error"]));
                }
                return Ok(v.get("data").cloned().unwrap_or_else(|| json!({})));
            }
        }
        Err(error())
    }
    pub fn refresh_state(&mut self) -> Result<(Option<String>, Option<String>)> {
        let data = self.call("get_state", json!({}))?;
        self.session_id = data["sessionId"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        self.session_file = data["sessionFile"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        Ok((self.session_id.clone(), self.session_file.clone()))
    }
}
impl Drop for Rpc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
