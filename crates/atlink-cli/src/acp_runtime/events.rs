use atlink_client::{BackendPermissionRequest, TurnStreamEvent};
use atlink_core::{PermissionOption, PermissionOptionKind};
use serde_json::{Value, json};

pub(crate) fn emit_acp_update_events(
    update_params: &Value,
    emit_event: &mut dyn FnMut(TurnStreamEvent),
) {
    let update = update_params.get("update").unwrap_or(update_params);
    let kind = update
        .get("sessionUpdate")
        .and_then(Value::as_str)
        .unwrap_or("");

    if kind == "agent_message_chunk"
        && let Some(text) = extract_chunk_text(update)
    {
        emit_event(TurnStreamEvent::TextDelta(text.to_string()));
    } else if matches!(kind, "tool_call" | "tool_call_update") {
        let title = update
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("tool_call");
        // 原始工具标题不能冒充宿主采集的 Git 变更记录。
        let label = if title.trim_start().starts_with("change ") {
            format!("tool: {title}")
        } else {
            title.to_owned()
        };
        emit_event(TurnStreamEvent::ProgressStep(label));
    }
    emit_event(TurnStreamEvent::SessionUpdate(update_params.clone()));
}

fn extract_chunk_text(update: &Value) -> Option<&str> {
    let content = update.get("content")?;
    if content.get("type").and_then(Value::as_str) == Some("text") {
        return content.get("text").and_then(Value::as_str);
    }
    content.as_str()
}

pub(crate) fn parse_child_permission_request(params: &Value) -> BackendPermissionRequest {
    let session_id = params
        .get("sessionId")
        .and_then(Value::as_str)
        .unwrap_or("default")
        .to_string();
    let tool_call = params.get("toolCall");
    let tool_call_id = tool_call
        .and_then(|t| t.get("toolCallId"))
        .and_then(Value::as_str)
        .unwrap_or("tc-unknown")
        .to_string();
    let summary_text = tool_call
        .and_then(|t| t.get("title"))
        .and_then(Value::as_str)
        .unwrap_or("Permission required")
        .to_string();

    let options = params
        .get("options")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| {
                    let option_id = v.get("optionId")?.as_str()?.to_string();
                    let name = v
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or(&option_id)
                        .to_string();
                    let kind = match v.get("kind").and_then(Value::as_str).unwrap_or("") {
                        "allow_once" => PermissionOptionKind::AllowOnce,
                        "allow_always" => PermissionOptionKind::AllowAlways,
                        "reject_once" => PermissionOptionKind::RejectOnce,
                        "reject_always" => PermissionOptionKind::RejectAlways,
                        _ => PermissionOptionKind::Other,
                    };
                    Some(PermissionOption {
                        option_id,
                        name,
                        kind,
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    BackendPermissionRequest {
        perm_request_id: None,
        session_id,
        tool_call_id,
        summary_text,
        options,
        ttl_ms: 180_000,
        raw_input: tool_call.map(preview_input),
    }
}

pub(crate) fn permission_result(option_id: Option<String>) -> Value {
    let outcome = match option_id {
        Some(id) => json!({"outcome":"selected","optionId":id}),
        None => json!({"outcome":"cancelled"}),
    };
    let mut response = json!({"outcome":outcome});
    if let Some(reason) = atlink_client::take_rejection_reason() {
        response["_meta"] = json!({"cn.at/rejectionReason":reason});
    }
    response
}

pub(crate) fn preview_input(input: &Value) -> Value {
    let mut raw = input.clone();
    if let Some(obj) = raw.as_object_mut() {
        obj.remove("safeSummary");
    }
    raw
}
