use super::*;
use crate::agent_jobs::JobRunner;
use std::time::{Duration, Instant};

pub(super) struct Runner;
impl JobRunner for Runner {
    fn run(
        &self,
        cwd: &str,
        text: &str,
        stop: &dyn Fn() -> bool,
        emit: &mut dyn FnMut(TurnStreamEvent),
    ) -> Result<String> {
        readonly(cwd, text, || stop(), emit)
    }
}

pub(super) fn readonly(
    cwd: &str,
    text: &str,
    stop: impl Fn() -> bool,
    emit: &mut dyn FnMut(TurnStreamEvent),
) -> Result<String> {
    if stop() {
        return Err(error());
    }
    let started = Instant::now();
    let mut rpc = Rpc::spawn("codex", &["app-server".into()])?;
    let start = rpc.call(
        "thread/start",
        json!({
            "cwd":cwd, "ephemeral":true, "approvalPolicy":"never", "sandbox":"read-only",
            "config":{"web_search":"disabled","features.apps":false,"mcp_servers":{}}
        }),
    )?;
    let thread = &start["thread"];
    let id = field(thread, "id")?;
    check(thread, id, cwd)?;
    if thread["ephemeral"] != true
        || start["sandbox"]["type"] != "readOnly"
        || start["sandbox"]["networkAccess"] == true
        || start["approvalPolicy"] != "never"
    {
        return Err(error());
    }
    let params = json!({"threadId":id,"input":[{"type":"text","text":text,"text_elements":[]}]});
    let last = std::cell::Cell::new(None::<Instant>);
    let cancelled = std::cell::Cell::new(false);
    turn::run(
        &mut rpc,
        params,
        || {
            if last
                .get()
                .is_none_or(|t| t.elapsed() >= Duration::from_millis(250))
            {
                last.set(Some(Instant::now()));
                if stop() {
                    cancelled.set(true)
                }
            }
            started.elapsed() >= Duration::from_secs(300) || cancelled.get()
        },
        emit,
        &mut |_| Ok("decline".into()),
    )
}
