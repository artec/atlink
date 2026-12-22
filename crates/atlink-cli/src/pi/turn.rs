use super::*;
use std::time::{Duration, Instant};

pub(super) struct Outcome {
    pub reason: String,
    pub started: bool,
}

pub(super) fn input(p: &Value) -> Result<Value> {
    let mut blocks = vec![];
    for block in p["prompt"].as_array().ok_or_else(error)? {
        if block["type"] != "text" || field(block, "text")?.is_empty() {
            return Err(error());
        }
        blocks.push(json!({"type":"text","text":block["text"]}));
    }
    if blocks.is_empty() {
        return Err(error());
    }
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
    let message = texts.join("\n\n");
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

pub(super) fn run(
    rpc: &mut Rpc,
    params: Value,
    stopped: impl Fn() -> bool,
    emit: &mut dyn FnMut(TurnStreamEvent),
) -> Result<Outcome> {
    if stopped() {
        return Ok(Outcome {
            reason: "cancelled".into(),
            started: false,
        });
    }
    let payload = to_pi_payload(&params)?;
    let req_id = rpc.start("prompt", payload)?;
    let mut accepted = false;
    let mut interrupted = None;
    let mut beat = Instant::now();
    let mut activity = Instant::now();
    let mut saw_text = false;
    let mut last_stop_reason: Option<String> = None;

    loop {
        if activity.elapsed() > Duration::from_secs(900) {
            return Err(error());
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
        activity = Instant::now();
        match v["type"].as_str() {
            Some("response") if v["id"] == req_id => {
                if v["success"] != true {
                    return Err(error());
                }
                accepted = true;
                if v["data"]["disposition"].as_str() == Some("handled") {
                    if stopped() {
                        return Ok(Outcome {
                            reason: "cancelled".into(),
                            started: true,
                        });
                    }
                    if !saw_text {
                        return Err(error());
                    }
                    return Ok(Outcome {
                        reason: "end_turn".into(),
                        started: true,
                    });
                }
            }
            Some("extension_ui_request") => rpc.cancel_ui(&v)?,
            Some("message_update") if !stopped() => {
                let ev = &v["assistantMessageEvent"];
                match ev["type"].as_str() {
                    Some("text_delta") => {
                        if let Some(delta) = ev["delta"].as_str()
                            && !delta.is_empty()
                        {
                            saw_text = true;
                            emit(TurnStreamEvent::TextDelta(delta.into()));
                        }
                    }
                    Some("thinking_delta") => {
                        if let Some(delta) = ev["delta"].as_str()
                            && !delta.is_empty()
                        {
                            emit(TurnStreamEvent::SessionUpdate(json!({
                                "sessionUpdate": "agent_thought_chunk",
                                "content": {"type": "text", "text": delta}
                            })));
                        }
                    }
                    _ => {}
                }
            }
            Some("tool_execution_start") if !stopped() => {
                let tool_id = v["toolCallId"].as_str().unwrap_or("tool");
                let title = v["toolName"].as_str().unwrap_or("tool");
                emit(TurnStreamEvent::SessionUpdate(json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": tool_id,
                    "title": title,
                    "status": "in_progress"
                })));
            }
            Some("tool_execution_end") if !stopped() => {
                let tool_id = v["toolCallId"].as_str().unwrap_or("tool");
                let title = v["toolName"].as_str().unwrap_or("tool");
                let status = if v["isError"] == true {
                    "failed"
                } else {
                    "completed"
                };
                emit(TurnStreamEvent::SessionUpdate(json!({
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": tool_id,
                    "title": title,
                    "status": status
                })));
            }
            Some("message_end") if v["message"]["role"] == "assistant" => {
                if let Some(reason) = v["message"]["stopReason"].as_str() {
                    last_stop_reason = Some(reason.into());
                }
                if !stopped() && !saw_text {
                    let fallback = extract_message_text(&v["message"]);
                    if !fallback.is_empty() {
                        saw_text = true;
                        emit(TurnStreamEvent::TextDelta(fallback));
                    }
                }
            }
            Some("agent_end") => {
                if v["willRetry"] == true {
                    continue;
                }
                if stopped() || last_stop_reason.as_deref() == Some("aborted") {
                    return Ok(Outcome {
                        reason: "cancelled".into(),
                        started: accepted || saw_text,
                    });
                }
                if last_stop_reason.as_deref() == Some("error") || !saw_text {
                    return Err(error());
                }
                return Ok(Outcome {
                    reason: "end_turn".into(),
                    started: true,
                });
            }
            Some("agent_settled") => {
                if stopped() || v["aborted"] == true {
                    return Ok(Outcome {
                        reason: "cancelled".into(),
                        started: accepted || saw_text,
                    });
                }
                if !saw_text {
                    return Err(error());
                }
                return Ok(Outcome {
                    reason: "end_turn".into(),
                    started: true,
                });
            }
            _ => {}
        }
    }
}
