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
        let mut args: Vec<String> = vec![];
        let mut i = 0;
        while i < self.args.len() {
            let arg = self.args[i].as_str();
            if matches!(
                arg,
                "--approval-mode" | "--permission-mode" | "--allowed-tools"
            ) {
                i += 2;
                continue;
            }
            if arg.starts_with("--approval-mode=")
                || arg == "--login"
                || arg.starts_with("--permission-mode=")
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
        match self.spec.kind {
            super::JobKind::Grok => {
                if let Some(i) = args.iter().position(|s| s == "agent") {
                    args.splice(
                        i..i,
                        [
                            "--sandbox",
                            "read-only",
                            "--tools",
                            "read_file,grep,list_dir",
                            "--disable-web-search",
                        ]
                        .map(String::from),
                    );
                }
            }
            super::JobKind::Antigravity => {
                if !args.iter().any(|a| a == "--sandbox") {
                    args.push("--sandbox".into());
                }
                if !args
                    .iter()
                    .any(|a| a == "--disable-telemetry" || a == "--disable_telemetry")
                {
                    args.push("--disable-telemetry".into());
                }
            }
            super::JobKind::Gemini => args.extend(["--approval-mode".into(), "plan".into()]),
            super::JobKind::DeepSeek => {
                if args.is_empty() {
                    args.extend(["--profile".into(), "acp".into()]);
                }
            }
            _ if !args.iter().any(|a| a == "acp" || a == "--acp") => args.push(
                if self.spec.kind == super::JobKind::Qoder {
                    "--acp"
                } else {
                    "acp"
                }
                .into(),
            ),
            _ => {}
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
        self.execute(false, cwd, text, stop, emit)
    }
    fn run_restricted(
        &self,
        cwd: &str,
        text: &str,
        stop: &dyn Fn() -> bool,
        emit: &mut dyn FnMut(TurnStreamEvent),
    ) -> Result<String> {
        self.execute(true, cwd, text, stop, emit)
    }
}

impl Runner {
    fn execute(
        &self,
        restricted: bool,
        cwd: &str,
        text: &str,
        stop: &dyn Fn() -> bool,
        emit: &mut dyn FnMut(TurnStreamEvent),
    ) -> Result<String> {
        let spec = self.spec;
        if stop() {
            return Err(err(spec));
        }
        let started = Instant::now();
        let mut rpc = Rpc::spawn(&self.program, &self.readonly_args(), Some(cwd), spec)?;
        let created = rpc.call("session/new", json!({"cwd": cwd, "mcpServers": []}))?;
        let id = field(&created, "sessionId", spec)?;
        if spec.kind == super::JobKind::Grok {
            super::grok_replay::check_session(&created, id, cwd)?;
        }
        // 仅旧调度路径容许缺少模式方法。受限交互必须先成功切到 plan。
        let result = rpc.call(
            "session/set_mode",
            json!({"sessionId": id, "modeId": "plan"}),
        );
        if restricted
            || !matches!(&result,Err(super::ClientError::Backend(code)) if code=="mode_unavailable")
        {
            result?;
        }
        let params = json!({"sessionId": id, "prompt": [{"type": "text", "text": text}]});
        let last = std::cell::Cell::new(None::<Instant>);
        let cancelled = std::cell::Cell::new(false);
        let mut answer = String::new();
        let outcome = turn::run(
            &mut rpc,
            params,
            spec,
            &crate::acp_runtime::steer::Steering::default(),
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
}
