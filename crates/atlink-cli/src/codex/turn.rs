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
        ttl_ms: 60000,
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
    let mut blocks = vec![];
    for b in p["prompt"].as_array().ok_or_else(error)? {
        if b["type"] != "text" {
            return Err(error());
        }
        blocks.push(json!({"type":"text","text":field(b,"text")?,"text_elements":[]}));
    }
    if blocks.is_empty() {
        return Err(error());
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
    rpc.send(json!({"id":v["id"],"result":{"decision":if yes{"accept"}else{no}}}))
}

pub(super) fn run(
    rpc: &mut Rpc,
    params: Value,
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
    let mut answer = None;
    let mut beat = Instant::now();
    let mut last_activity = Instant::now();
    loop {
        if last_activity.elapsed() > Duration::from_secs(900) {
            return Err(error());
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
        stream.update(id, &v, emit);
        match v["method"].as_str() {
            Some("item/started") if p["item"]["type"] == "commandExecution" => {
                emit(TurnStreamEvent::ProgressStep("正在执行命令".into()))
            }
            Some("item/completed") if is_answer(&p["item"]) => {
                answer = p["item"]["text"].as_str().map(String::from);
            }
            Some("turn/completed") if p["turn"]["id"] == turn => {
                if p["turn"]["status"] == "interrupted" || stopped() {
                    return Ok("cancelled".into());
                }
                if p["turn"]["status"] != "completed" {
                    return Err(error());
                }
                emit(TurnStreamEvent::TextDelta(
                    answer.filter(|s| !s.trim().is_empty()).ok_or_else(error)?,
                ));
                return Ok("end_turn".into());
            }
            _ => {}
        }
    }
}

// 草稿只接收明确标为最终回答的增量。终态另取 item/completed，避免重复拼接。
#[derive(Default)]
struct Stream {
    item: Option<String>,
    pending: String,
}
impl Stream {
    fn update(&mut self, id: &str, v: &Value, emit: &mut dyn FnMut(TurnStreamEvent)) {
        let p = &v["params"];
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
