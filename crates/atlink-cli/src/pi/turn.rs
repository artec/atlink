use super::*;
use std::time::{Duration, Instant};

pub(super) struct Outcome {
    pub reason: String,
    pub started: bool,
}

pub(super) fn input(p: &Value) -> Result<Value> {
    let blocks = crate::acp_runtime::files::prompt_blocks(p)?;
    Ok(json!({"sessionId":field(p,"sessionId")?,"prompt":blocks}))
}

fn to_pi_payload(params: &Value) -> Result<Value> {
    let mut texts = vec![];
    let mut images = vec![];
    for block in params["prompt"].as_array().ok_or_else(error)? {
        match block["type"].as_str() {
            Some("text") => {
                if let Some(t) = block["text"].as_str()
                    && !t.is_empty()
                {
                    texts.push(t);
                }
            }
            Some("image") => {
                let data = field(block, "data")?;
                let mime = field(block, "mimeType")?;
                images.push(json!({"type":"image","data":data,"mimeType":mime}));
            }
            _ => {}
        }
    }
    let mut message = texts.join("\n\n");
    if message.is_empty() && !images.is_empty() {
        message = "请查看图片。".into();
    }
    if message.is_empty() {
        return Err(error());
    }
    let mut payload = json!({"message": message});
    if !images.is_empty() {
        payload["images"] = Value::Array(images);
    }
    Ok(payload)
}

fn extract_message_text(msg: &Value) -> String {
    match &msg["content"] {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|p| (p["type"] == "text").then(|| p["text"].as_str()).flatten())
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    }
}

#[derive(Default)]
struct Stream {
    accepted: bool,
    saw_text: bool,
    aborted: bool,
}

pub(super) fn run(
    rpc: &mut Rpc,
    params: Value,
    steering: &crate::acp_runtime::steer::Steering,
    stopped: impl Fn() -> bool,
    emit: &mut dyn FnMut(TurnStreamEvent),
) -> Result<Outcome> {
    if stopped() {
        return Ok(Outcome {
            reason: "cancelled".into(),
            started: false,
        });
    }
    let session = field(&params, "sessionId")?;
    let req_id = rpc.start("prompt", to_pi_payload(&params)?)?;
    let mut state = Stream::default();
    let mut interrupted = None;
    let mut beat = Instant::now();
    let mut activity = beat;
    let mut window = steering.open(session);
    loop {
        if !stopped()
            && let Some(p) = window.take()
        {
            rpc.send(json!({"id":window.request_id(),"type":"steer","message":p["text"]}))?;
        }
        if activity.elapsed() > Duration::from_secs(900) {
            return Err(ClientError::Backend("turn_timeout".into()));
        }
        if beat.elapsed() >= Duration::from_secs(1) {
            emit(TurnStreamEvent::Heartbeat);
            beat = Instant::now();
        }
        if stopped() && interrupted.is_none() {
            let _ = rpc.start("abort", json!({}));
            interrupted = Some(Instant::now());
        }
        if interrupted.is_some_and(|t| t.elapsed() > Duration::from_secs(10)) {
            return Err(error());
        }
        let Some(v) = rpc.next()? else { continue };
        if window.matches(&v) {
            window.complete(!stopped() && v["type"] == "response" && v["success"] == true);
            continue;
        }
        activity = Instant::now();
        match v["type"].as_str() {
            Some("response") if v["id"] == req_id => {
                if v["success"] != true {
                    return Err(crate::acp_runtime::process::message_error(&v["error"]));
                }
                state.accepted = true;
                if v["data"]["disposition"] == "handled" {
                    return state.finish(stopped());
                }
            }
            Some("extension_ui_request") => rpc.cancel_ui(&v)?,
            Some("agent_end") if v["willRetry"] != true => {
                return state.finish(stopped() || state.aborted);
            }
            Some("agent_settled") => {
                return state.finish(stopped() || state.aborted || v["aborted"] == true);
            }
            _ if !stopped() => state.note(session, &v, emit)?,
            _ => {}
        }
    }
}

impl Stream {
    fn finish(&self, stopped: bool) -> Result<Outcome> {
        if stopped {
            return Ok(Outcome {
                reason: "cancelled".into(),
                started: self.accepted || self.saw_text,
            });
        }
        if !self.saw_text {
            return Err(error());
        }
        Ok(Outcome {
            reason: "end_turn".into(),
            started: true,
        })
    }
    fn note(
        &mut self,
        session: &str,
        v: &Value,
        emit: &mut dyn FnMut(TurnStreamEvent),
    ) -> Result<()> {
        let update = |data: Value, emit: &mut dyn FnMut(TurnStreamEvent)| {
            emit(TurnStreamEvent::SessionUpdate(
                json!({"sessionId":session,"update":data}),
            ))
        };
        match v["type"].as_str() {
            Some("message_update") => {
                let ev = &v["assistantMessageEvent"];
                let Some(delta) = ev["delta"].as_str().filter(|s| !s.is_empty()) else {
                    return Ok(());
                };
                let kind = match ev["type"].as_str() {
                    Some("text_delta") => {
                        self.saw_text = true;
                        emit(TurnStreamEvent::TextDelta(delta.into()));
                        "agent_message_chunk"
                    }
                    Some("thinking_delta") => "agent_thought_chunk",
                    _ => return Ok(()),
                };
                update(
                    json!({"sessionUpdate":kind,"content":{"type":"text","text":delta}}),
                    emit,
                );
            }
            Some("tool_execution_start" | "tool_execution_end") => {
                let first = v["type"] == "tool_execution_start";
                let status = if first {
                    "in_progress"
                } else if v["isError"] == true {
                    "failed"
                } else {
                    "completed"
                };
                update(
                    json!({"sessionUpdate":if first{"tool_call"}else{"tool_call_update"},"toolCallId":v["toolCallId"],"title":v["toolName"],"status":status}),
                    emit,
                )
            }
            Some("message_end") if v["message"]["role"] == "assistant" => {
                let message = &v["message"];
                if message["stopReason"] == "error" {
                    return Err(crate::acp_runtime::process::message_error(
                        &message["errorMessage"],
                    ));
                }
                self.aborted = message["stopReason"] == "aborted";
                if !self.saw_text {
                    let fallback = extract_message_text(message);
                    if !fallback.is_empty() {
                        self.saw_text = true;
                        emit(TurnStreamEvent::TextDelta(fallback));
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }
}
