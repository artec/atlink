use super::*;
use crate::agent_jobs::JobRunner;
use std::time::{Duration, Instant};

pub(super) struct Runner {
    program: String,
    args: Vec<String>,
}
impl Runner {
    pub fn new(program: &str, args: &[String]) -> Self {
        Self {
            program: program.into(),
            args: args.to_vec(),
        }
    }
    pub(super) fn readonly_args(&self) -> Vec<String> {
        let mut args = Vec::new();
        let mut skip_next = false;
        for arg in &self.args {
            if skip_next {
                skip_next = false;
                continue;
            }
            if arg == "--yolo" || arg == "-y" || arg.starts_with("--approval-mode=") {
                continue;
            }
            if arg == "--approval-mode" {
                skip_next = true;
                continue;
            }
            args.push(arg.clone());
        }
        args.push("--approval-mode".into());
        args.push("plan".into());
        args
    }
}
impl JobRunner for Runner {
    fn run(
        &self,
        cwd: &str,
        text: &str,
        stop: &dyn Fn() -> bool,
        emit: &mut dyn FnMut(TurnStreamEvent),
    ) -> Result<String> {
        readonly(&self.program, &self.readonly_args(), cwd, text, stop, emit)
    }
}
fn readonly(
    program: &str,
    args: &[String],
    cwd: &str,
    text: &str,
    stop: &dyn Fn() -> bool,
    emit: &mut dyn FnMut(TurnStreamEvent),
) -> Result<String> {
    if stop() {
        return Err(error());
    }
    let started = Instant::now();
    let mut rpc = Rpc::spawn(program, args, cwd)?;
    let created = rpc.call("session/new", json!({"cwd": cwd, "mcpServers": []}))?;
    let id = field(&created, "sessionId")?;
    let _ = rpc.call(
        "session/set_mode",
        json!({"sessionId": id, "modeId": "plan"}),
    );
    let params = json!({"sessionId": id, "prompt": [{"type": "text", "text": text}]});
    let last = std::cell::Cell::new(None::<Instant>);
    let cancelled = std::cell::Cell::new(false);
    let mut answer = String::new();
    let outcome = turn::run(
        &mut rpc,
        params,
        || {
            if last
                .get()
                .is_none_or(|t| t.elapsed() >= Duration::from_millis(250))
            {
                last.set(Some(Instant::now()));
                if stop() {
                    cancelled.set(true);
                }
            }
            started.elapsed() >= Duration::from_secs(300) || cancelled.get()
        },
        &mut |event| match event {
            TurnStreamEvent::TextDelta(text) => answer.push_str(&text),
            TurnStreamEvent::SessionUpdate(_) => {}
            other => emit(other),
        },
        &mut |_| Err(error()),
    )?;
    let result = outcome.reason;
    if result == "end_turn" && !answer.trim().is_empty() {
        emit(TurnStreamEvent::TextDelta(answer));
    }
    Ok(result)
}
