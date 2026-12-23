use super::{AdapterSpec, Result, err, field, rpc::Rpc, turn};
use crate::agent_jobs::JobRunner;
use atlink_client::TurnStreamEvent;
use serde_json::json;
use std::time::{Duration, Instant};

pub(crate) struct Runner {
    spec: AdapterSpec,
    program: String,
    args: Vec<String>,
}

impl Runner {
    pub(crate) fn new(spec: AdapterSpec, program: &str, args: &[String]) -> Self {
        Self {
            spec,
            program: program.into(),
            args: args.to_vec(),
        }
    }

    pub(crate) fn readonly_args(&self) -> Vec<String> {
        let mut args = vec![];
        let mut i = 0;
        while i < self.args.len() {
            let arg = self.args[i].as_str();
            if matches!(arg, "--permission-mode" | "--allowed-tools") {
                i += 2;
                continue;
            }
            if arg.starts_with("--permission-mode=")
                || arg.starts_with("--allowed-tools=")
                || matches!(
                    arg,
                    "--dangerously-skip-permissions" | "--yolo" | "-y" | "--auto"
                )
            {
                i += 1;
                continue;
            }
            args.push(arg.into());
            i += 1;
        }
        if !args.iter().any(|a| a == "acp" || a == "--acp") {
            args.push("acp".into());
        }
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
        readonly(
            self.spec,
            &self.program,
            &self.readonly_args(),
            cwd,
            text,
            stop,
            emit,
        )
    }
}

fn readonly(
    spec: AdapterSpec,
    program: &str,
    args: &[String],
    cwd: &str,
    text: &str,
    stop: &dyn Fn() -> bool,
    emit: &mut dyn FnMut(TurnStreamEvent),
) -> Result<String> {
    if stop() {
        return Err(err(spec));
    }
    let started = Instant::now();
    let mut rpc = Rpc::spawn(program, args, Some(cwd), spec)?;
    let created = rpc.call("session/new", json!({"cwd": cwd, "mcpServers": []}))?;
    let id = field(&created, "sessionId", spec)?;
    // 严格要求切换到只读 plan 模式，失败时 fail-closed 不继续执行任务。
    rpc.call(
        "session/set_mode",
        json!({"sessionId": id, "modeId": "plan"}),
    )?;
    let params = json!({"sessionId": id, "prompt": [{"type": "text", "text": text}]});
    let last = std::cell::Cell::new(None::<Instant>);
    let cancelled = std::cell::Cell::new(false);
    let mut answer = String::new();
    let outcome = turn::run(
        &mut rpc,
        params,
        spec,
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
        &mut |_| Err(err(spec)),
    )?;
    if outcome.reason == "end_turn" && !answer.trim().is_empty() {
        emit(TurnStreamEvent::TextDelta(answer));
    }
    Ok(outcome.reason)
}
