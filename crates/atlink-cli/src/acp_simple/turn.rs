use super::{AdapterSpec, Result, err, field, rpc, rpc::Rpc};
use crate::stdio_acp::{emit_acp_update_events, parse_child_permission_request};
use atlink_client::{PermissionRequester, TurnStreamEvent};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

pub(super) struct Outcome {
    pub reason: String,
    pub started: bool,
}

pub(super) fn input(p: &Value, spec: AdapterSpec) -> Result<Value> {
    let mut blocks = vec![];
    for block in p["prompt"].as_array().ok_or_else(|| err(spec))? {
        if block["type"] != "text" || field(block, "text", spec)?.is_empty() {
            return Err(err(spec));
        }
        blocks.push(json!({"type": "text", "text": block["text"]}));
    }
    if blocks.is_empty() {
        return Err(err(spec));
    }
    Ok(json!({"sessionId": field(p, "sessionId", spec)?, "prompt": blocks}))
}

fn permission(
    rpc: &mut Rpc,
    v: &Value,
    session: &str,
    spec: AdapterSpec,
    stopped: &impl Fn() -> bool,
    request: &mut PermissionRequester<'_>,
) -> Result<()> {
    let p = &v["params"];
    if p["sessionId"] != session {
        return rpc.reject(v);
    }
    let draft = parse_child_permission_request(p);
    let allowed: Vec<_> = draft
        .options
        .iter()
        .filter(|o| {
            !matches!(
                o.kind,
                atlink_core::PermissionOptionKind::Other
                    | atlink_core::PermissionOptionKind::AllowAlways
            )
        })
        .map(|o| o.option_id.clone())
        .collect();
    let choice =
        (!stopped() && !allowed.is_empty() && field(&p["toolCall"], "toolCallId", spec).is_ok())
            .then(|| request(draft).ok())
            .flatten()
            .filter(|id| !stopped() && allowed.contains(id));
    let outcome = match choice {
        Some(option_id) => json!({"outcome": "selected", "optionId": option_id}),
        None => json!({"outcome": "cancelled"}),
    };
    rpc.send(json!({"jsonrpc": "2.0", "id": v["id"], "result": {"outcome": outcome}}))
}

fn finish_prompt(v: Value, spec: AdapterSpec, stopped: bool, saw_text: bool) -> Result<Outcome> {
    let result = rpc::result(v, spec)?;
    let reason = result["stopReason"].as_str().ok_or_else(|| err(spec))?;
    if stopped || reason == "cancelled" {
        return Ok(Outcome {
            reason: "cancelled".into(),
            started: true,
        });
    }
    if reason != "end_turn" || !saw_text {
        return Err(err(spec));
    }
    Ok(Outcome {
        reason: reason.into(),
        started: true,
    })
}

pub(super) fn run(
    rpc: &mut Rpc,
    params: Value,
    spec: AdapterSpec,
    stopped: impl Fn() -> bool,
    emit: &mut dyn FnMut(TurnStreamEvent),
    mut request_permission: PermissionRequester<'_>,
) -> Result<Outcome> {
    let session = field(&params, "sessionId", spec)?.to_owned();
    if stopped() {
        return Ok(Outcome {
            reason: "cancelled".into(),
            started: false,
        });
    }
    let request_id = rpc.start("session/prompt", params)?;
    let mut interrupted = None;
    let mut beat = Instant::now();
    let mut activity = Instant::now();
    let mut saw_text = false;
    loop {
        if activity.elapsed() > Duration::from_secs(900) {
            return Err(err(spec));
        }
        if beat.elapsed() >= Duration::from_secs(1) {
            emit(TurnStreamEvent::Heartbeat);
            beat = Instant::now();
        }
        if stopped() && interrupted.is_none() {
            rpc.send(json!({
                "jsonrpc": "2.0",
                "method": "session/cancel",
                "params": {"sessionId": session}
            }))?;
            interrupted = Some(Instant::now());
        }
        if interrupted.is_some_and(|t| t.elapsed() > Duration::from_secs(10)) {
            return Err(err(spec));
        }
        let Some(v) = rpc.next()? else { continue };
        if v.get("method").is_none() && v["id"] == request_id {
            return finish_prompt(v, spec, stopped(), saw_text);
        }
        if v["params"]["sessionId"] != session {
            rpc.reject(&v)?;
            continue;
        }
        activity = Instant::now();
        match v["method"].as_str() {
            Some("session/request_permission") => {
                permission(rpc, &v, &session, spec, &stopped, &mut request_permission)?
            }
            Some("session/update") if stopped() || v["params"]["_meta"]["isReplay"] == true => {}
            Some("session/update") => emit_acp_update_events(&v["params"], &mut |e| {
                if matches!(&e, TurnStreamEvent::TextDelta(t) if !t.is_empty()) {
                    saw_text = true;
                }
                emit(e);
            }),
            _ => rpc.reject(&v)?,
        }
    }
}
