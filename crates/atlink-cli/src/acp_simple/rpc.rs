use super::{AdapterSpec, Result, err};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    io::{BufRead, BufReader, Read, Write},
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver, RecvTimeoutError},
    time::{Duration, Instant},
};

pub(super) struct Rpc {
    child: Child,
    inbox: Receiver<Value>,
    id: u64,
    spec: AdapterSpec,
    pub init: Value,
    pub loaded: HashSet<String>,
}

impl Rpc {
    pub fn spawn(
        program: &str,
        args: &[String],
        cwd: Option<&str>,
        spec: AdapterSpec,
    ) -> Result<Self> {
        let mut cmd = Command::new(program);
        cmd.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        let mut child = cmd.spawn()?;
        let mut stdout = BufReader::new(child.stdout.take().ok_or_else(|| err(spec))?);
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
            child,
            inbox,
            id: 0,
            spec,
            init: Value::Null,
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

    pub fn exited(&mut self) -> bool {
        !matches!(self.child.try_wait(), Ok(None))
    }

    pub fn send(&mut self, v: Value) -> Result<()> {
        let input = self.child.stdin.as_mut().ok_or_else(|| err(self.spec))?;
        writeln!(input, "{v}")
            .and_then(|_| input.flush())
            .map_err(|_| err(self.spec))
    }

    pub fn next(&mut self) -> Result<Option<Value>> {
        match self.inbox.recv_timeout(Duration::from_millis(200)) {
            Ok(v) => Ok(Some(v)),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(_) => Err(err(self.spec)),
        }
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
        let id = self.start(method, params)?;
        let started = Instant::now();
        while started.elapsed() < Duration::from_secs(30) {
            let Some(v) = self.next()? else { continue };
            if v.get("method").is_none() && v["id"] == id {
                return result(v, self.spec);
            }
            self.reject(&v)?;
            note(&v)?;
        }
        Err(err(self.spec))
    }

    pub fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        self.call_with(method, params, |_| Ok(()))
    }
}

pub(super) fn result(v: Value, spec: AdapterSpec) -> Result<Value> {
    if v.get("error").is_some() {
        return Err(err(spec));
    }
    Ok(v.get("result").cloned().unwrap_or_else(|| json!({})))
}

impl Drop for Rpc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
