//! 共用 JSON 行管道。子进程 stderr 只能转换为白名单诊断码。
use super::{ClientError, Result};
use serde_json::Value;
use std::{
    io::{BufRead, BufReader, Read, Write},
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        Arc, Mutex,
        mpsc::{self, Receiver, RecvTimeoutError},
    },
    time::Duration,
};

#[derive(Default)]
pub(crate) struct Diagnostic(
    Option<std::thread::JoinHandle<()>>,
    Arc<Mutex<Option<&'static str>>>,
);

impl Diagnostic {
    pub(crate) fn watch(child: &mut Child) -> Self {
        let Some(stderr) = child.stderr.take() else {
            return Self::default();
        };
        let code = Arc::new(Mutex::new(None));
        let state = code.clone();
        let task = std::thread::spawn(move || {
            let mut reader = BufReader::new(stderr);
            loop {
                let mut bytes = Vec::new();
                if !matches!(reader.by_ref().take(8192).read_until(b'\n',&mut bytes),Ok(n) if n>0) {
                    break;
                }
                let label = atlink_core::wire::diagnostic_code(&String::from_utf8_lossy(&bytes));
                if label != "process_crashed" {
                    *state.lock().unwrap() = Some(label);
                }
            }
        });
        Self(Some(task), code)
    }
    pub(crate) fn failed(&mut self) -> ClientError {
        if self.0.as_ref().is_some_and(|t| t.is_finished())
            && let Some(t) = self.0.take()
        {
            let _ = t.join();
        }
        ClientError::Backend(self.1.lock().unwrap().unwrap_or("process_crashed").into())
    }
}
pub(crate) fn message_error(v: &Value) -> ClientError {
    let raw = v
        .as_str()
        .or_else(|| v["message"].as_str())
        .unwrap_or_default();
    ClientError::Backend(atlink_core::wire::diagnostic_code(raw).into())
}

pub(crate) struct Process {
    child: Child,
    pub stdin: Arc<Mutex<ChildStdin>>,
    inbox: Receiver<Value>,
    diagnostic: Diagnostic,
}
impl Process {
    pub fn spawn(program: &str, args: &[String], cwd: Option<&str>) -> Result<Self> {
        let mut cmd = Command::new(program);
        cmd.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        let mut child = cmd.spawn()?;
        let stdin = Arc::new(Mutex::new(child.stdin.take().expect("已设置管道")));
        let diagnostic = Diagnostic::watch(&mut child);
        let mut stdout = BufReader::new(child.stdout.take().expect("已设置管道"));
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
                if let Ok(v) = serde_json::from_slice::<Value>(&line)
                    && v.is_object()
                    && tx.send(v).is_err()
                {
                    break;
                }
            }
        });
        Ok(Self {
            child,
            stdin,
            inbox,
            diagnostic,
        })
    }
    pub fn exited(&mut self) -> bool {
        !matches!(self.child.try_wait(), Ok(None))
    }
    pub fn send(&self, v: Value) -> Result<()> {
        let mut input = self
            .stdin
            .lock()
            .map_err(|_| ClientError::Backend("process_crashed".into()))?;
        writeln!(input, "{v}")?;
        input.flush()?;
        Ok(())
    }
    pub fn next(&mut self) -> Result<Option<Value>> {
        match self.inbox.recv_timeout(Duration::from_millis(50)) {
            Ok(v) => Ok(Some(v)),
            Err(RecvTimeoutError::Timeout) if !self.exited() => Ok(None),
            Err(_) => Err(self.diagnostic.failed()),
        }
    }
}
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
