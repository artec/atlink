use super::*;
use atlink_client::BackendPermissionRequest;
use atlink_core::{PermissionOption, PermissionOptionKind};
use std::time::{Duration, Instant};

fn approval(v: &Value, request: PermissionRequester<'_>) -> Result<bool> {
    let p = &v["params"];
    let summary = match field(v, "method")? {
        "item/commandExecution/requestApproval" => format!("执行命令：{}", field(p, "command")?),
        "item/fileChange/requestApproval" => format!("允许本次文件修改：{}", field(p, "reason")?),
        _ => return Ok(false),
    };
    let choice = request(BackendPermissionRequest {
        perm_request_id: None,
        session_id: field(p, "threadId")?.into(),
        tool_call_id: field(p, "itemId")?.into(),
        summary_text: summary,
        ttl_ms: 180000,
        raw_input: Some(crate::acp_runtime::events::preview_input(p)),
        options: vec![
            PermissionOption {
                option_id: "accept".into(),
                name: "仅允许一次".into(),
                kind: PermissionOptionKind::AllowOnce,
            },
            PermissionOption {
                option_id: "decline".into(),
                name: "拒绝".into(),
                kind: PermissionOptionKind::RejectOnce,
            },
        ],
    })?;
    Ok(choice == "accept")
}
// 旧版 app-server 没有 phase。已标明阶段时只认可最终回答。
pub(super) fn is_answer(item: &Value) -> bool {
    item["type"] == "agentMessage" && (item["phase"].is_null() || item["phase"] == "final_answer")
}

pub(super) fn input(p: &Value) -> Result<Value> {
    let mut blocks = crate::acp_runtime::files::prompt_blocks(p)?;
    for b in &mut blocks {
        *b = if b["type"] == "image" {
            json!({"type":"image","url":format!("data:{};base64,{}",field(b,"mimeType")?,field(b,"data")?)})
        } else {
            json!({"type":"text","text":field(b,"text")?,"text_elements":[]})
        };
    }
    let mut params = json!({"threadId":field(p,"sessionId")?,"input":blocks});
    if let Some(d) = p["_meta"]["cn.at/deliveryId"]
        .as_str()
        .or_else(|| p["deliveryId"].as_str())
    {
        params["clientUserMessageId"] = json!(format!("atlink:{d}"));
    }
    Ok(params)
}
fn respond(
    rpc: &mut Rpc,
    v: &Value,
    stopped: &impl Fn() -> bool,
    permission: PermissionRequester<'_>,
) -> Result<()> {
    if !matches!(
        v["method"].as_str(),
        Some("item/commandExecution/requestApproval" | "item/fileChange/requestApproval")
    ) {
        return rpc.reject(v);
    }
    // 限定决策时只使用本次给出的选项，不扩大授权范围。
    let choices = &v["params"]["availableDecisions"];
    let offered = |choice: &str| {
        choices.is_null()
            || choices
                .as_array()
                .is_some_and(|items| items.iter().any(|d| d == choice))
    };
    let no = if offered("decline") {
        "decline"
    } else if offered("cancel") {
        "cancel"
    } else {
        return rpc.reject(v);
    };
    let yes =
        offered("accept") && !stopped() && approval(v, permission).unwrap_or(false) && !stopped();
    let mut result = json!({"decision":if yes{"accept"}else{no}});
    if let Some(reason) = atlink_client::take_rejection_reason() {
        result["_meta"] = json!({"cn.at/rejectionReason":reason});
    }
    rpc.send(json!({"id":v["id"],"result":result}))
}

pub(super) fn run(
    rpc: &mut Rpc,
    params: Value,
    steering: &crate::acp_runtime::steer::Steering,
    stopped: impl Fn() -> bool,
    emit: &mut dyn FnMut(TurnStreamEvent),
    mut permission: PermissionRequester<'_>,
) -> Result<String> {
    let thread = field(&params, "threadId")?.to_owned();
    let id = thread.as_str();
    if stopped() {
        return Ok("cancelled".into());
    }
    let start = rpc.call("turn/start", params)?;
    let turn = field(&start["turn"], "id")?;
    let mut stream = Stream::default();
    let mut interrupted = None;

    let mut beat = Instant::now();
    let mut last_activity = Instant::now();
    let mut window = steering.open(id);
    loop {
        if !stopped()
            && let Some(p) = window.take()
        {
            rpc.send(json!({"method":"turn/steer","id":window.request_id(),"params":{"threadId":id,"expectedTurnId":turn,"input":[{"type":"text","text":p["text"],"text_elements":[]}]}}))?;
        }
        if last_activity.elapsed() > Duration::from_secs(900) {
            return Err(ClientError::Backend("turn_timeout".into()));
        }
        if beat.elapsed() >= Duration::from_secs(1) {
            emit(TurnStreamEvent::Heartbeat);
            beat = Instant::now()
        }
        if stopped() && interrupted.is_none() {
            rpc.send(json!({"method":"turn/interrupt","id":"stop","params":{"threadId":id,"turnId":turn}}))?;
            interrupted = Some(Instant::now());
        }
        if interrupted.is_some_and(|t| t.elapsed() > Duration::from_secs(10)) {
            return Err(error());
        }
        let Some(v) = rpc.next()? else { continue };
        if window.matches(&v) {
            window.complete(!stopped() && v["result"]["turnId"] == turn);
            continue;
        }
        let p = &v["params"];
        let target = if v["method"] == "turn/completed" {
            &p["turn"]["id"]
        } else {
            &p["turnId"]
        };
        if p["threadId"] != id || *target != turn {
            rpc.reject(&v)?;
            continue;
        }
        last_activity = Instant::now();
        if v.get("id").is_some() {
            respond(rpc, &v, &stopped, &mut permission)?;
            continue;
        }
        if stopped() && v["method"] != "turn/completed" {
            continue;
        }
        stream.note(rpc, id, &v, emit);
        if let Some(reason) = stream.finish(&v, stopped(), emit)? {
            return Ok(reason);
        }
    }
}

// 草稿只接收明确标为最终回答的增量。终态另取 item/completed，避免重复拼接。
#[derive(Default)]
struct Stream {
    answer: Option<String>,
    item: Option<String>,
    pending: String,
}
impl Stream {
    fn finish(
        &mut self,
        v: &Value,
        stopped: bool,
        emit: &mut dyn FnMut(TurnStreamEvent),
    ) -> Result<Option<String>> {
        let p = &v["params"];
        match v["method"].as_str() {
            Some("item/started") if p["item"]["type"] == "commandExecution" => {
                emit(TurnStreamEvent::ProgressStep("正在执行命令".into()))
            }
            Some("item/completed") if is_answer(&p["item"]) => {
                self.answer = p["item"]["text"].as_str().map(String::from)
            }
            Some("turn/completed") => {
                if p["turn"]["status"] == "interrupted" || stopped {
                    return Ok(Some("cancelled".into()));
                }
                if p["turn"]["status"] != "completed" {
                    return Err(crate::acp_runtime::process::message_error(
                        &p["turn"]["error"],
                    ));
                }
                emit(TurnStreamEvent::TextDelta(
                    self.answer
                        .take()
                        .filter(|s| !s.trim().is_empty())
                        .ok_or_else(error)?,
                ));
                return Ok(Some("end_turn".into()));
            }
            _ => {}
        }
        Ok(None)
    }
    fn note(&mut self, rpc: &mut Rpc, id: &str, v: &Value, emit: &mut dyn FnMut(TurnStreamEvent)) {
        if v["method"] == "thread/tokenUsage/updated" {
            let data = &v["params"]["tokenUsage"];
            if let (Some(used), Some(limit)) = (
                data["last"]["totalTokens"].as_u64(),
                data["modelContextWindow"].as_u64(),
            ) {
                rpc.usage
                    .insert(id.into(), json!({"used":used,"limit":limit}));
            }
        }
        self.update(id, v, emit);
    }
    fn update(&mut self, id: &str, v: &Value, emit: &mut dyn FnMut(TurnStreamEvent)) {
        let p = &v["params"];
        if let Some(update) = timeline(v) {
            emit(TurnStreamEvent::SessionUpdate(
                json!({"sessionId":id,"update":update}),
            ));
        }
        match v["method"].as_str() {
            Some("item/started")
                if p["item"]["type"] == "agentMessage" && p["item"]["phase"] == "final_answer" =>
            {
                self.item = p["item"]["id"].as_str().map(String::from);
                self.pending.clear();
            }
            Some("item/agentMessage/delta")
                if self.item.as_ref().is_some_and(|item| p["itemId"] == *item) =>
            {
                self.pending.push_str(p["delta"].as_str().unwrap_or(""));
                // 保留完整的非空白片段，避免将项目路径拆成两个未脱敏的增量。
                if let Some(end) = self.pending.rfind(char::is_whitespace) {
                    let end = end + self.pending[end..].chars().next().unwrap().len_utf8();
                    let text: String = self.pending.drain(..end).collect();
                    emit(TurnStreamEvent::SessionUpdate(
                        json!({"sessionId":id,"update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":text}}}),
                    ));
                }
                if self.pending.len() > 262144 {
                    self.item = None;
                    self.pending.clear();
                }
            }
            _ => {}
        }
    }
}

fn timeline(v: &Value) -> Option<Value> {
    let p = &v["params"];
    let item = &p["item"];
    match v["method"].as_str()? {
        "item/reasoning/summaryTextDelta" => Some(
            json!({"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":p["delta"]}}),
        ),
        "turn/plan/updated" => {
            let entries:Vec<_>=p["plan"].as_array()?.iter().take(64).map(|s|json!({
                "content":s["step"],"status":if s["status"]=="inProgress"{"in_progress"}else{s["status"].as_str().unwrap_or("pending")}
            })).collect();
            Some(json!({"sessionUpdate":"plan","entries":entries}))
        }
        method @ ("item/started" | "item/completed") => {
            let title = match item["type"].as_str()? {
                "commandExecution" => "执行命令",
                "fileChange" => "修改文件",
                "mcpToolCall" | "dynamicToolCall" => "调用工具",
                "webSearch" => "搜索",
                "imageGeneration" => "生成图片",
                "collabAgentToolCall" => "委派任务",
                _ => return None,
            };
            let start = method == "item/started";
            let status = if start {
                "in_progress"
            } else if matches!(
                item["status"].as_str(),
                Some("failed" | "declined" | "cancelled")
            ) {
                "failed"
            } else {
                "completed"
            };
            Some(
                json!({"sessionUpdate":if start{"tool_call"}else{"tool_call_update"},"toolCallId":item["id"],"title":title,"status":status}),
            )
        }
        _ => None,
    }
}

#[test]
fn timeline_does_not_include_tool_arguments_or_private_reasoning() {
    let event = |m| {
        timeline(
            &json!({"method":m,"params":{"item":{"id":"a","type":"commandExecution","command":"sk-sensitive"}}}),
        )
    };
    let start = event("item/started").unwrap();
    let end = event("item/completed").unwrap();
    assert_eq!(start["toolCallId"], end["toolCallId"]);
    assert_eq!(end["status"], "completed");
    assert!(!start.to_string().contains("sensitive"));
    assert!(event("item/reasoning/textDelta").is_none());
}
