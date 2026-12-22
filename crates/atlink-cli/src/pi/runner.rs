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
        let mut args = vec![];
        let mut i = 0;
        while i < self.args.len() {
            match self.args[i].as_str() {
                "--mode" | "--tools" | "--session" | "--session-id" | "--fork" => {
                    i += 2;
                }
                "--no-tools" | "-nt" | "--no-builtin-tools" | "-nbt" | "--continue" | "-c"
                | "--resume" | "-r" | "--no-session" | "--no-extensions" => {
                    i += 1;
                }
                other => {
                    args.push(other.into());
                    i += 1;
                }
            }
        }
        args.extend([
            "--mode".into(),
            "rpc".into(),
            "--no-session".into(),
            "--tools".into(),
            "read,grep,find,ls".into(),
            "--no-extensions".into(),
        ]);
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
    let mut rpc = Rpc::spawn(
        program,
        args,
        cwd,
        &[("PI_OFFLINE", "1"), ("PI_TELEMETRY", "0")],
    )?;
    let params = json!({"sessionId": "job", "prompt": [{"type": "text", "text": text}]});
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
    )?;
    let result = outcome.reason;
    if result == "end_turn" && !answer.trim().is_empty() {
        emit(TurnStreamEvent::TextDelta(answer));
    }
    Ok(result)
}
