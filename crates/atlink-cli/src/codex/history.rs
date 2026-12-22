use super::*;

pub(super) fn list(rpc: &mut Rpc, cwd: &str) -> Result<Vec<SessionMetadata>> {
    let mut rows = vec![];
    let mut cursor = Value::Null;
    for _ in 0..10 {
        let page = rpc.call(
            "thread/list",
            json!({"cwd":cwd,"cursor":cursor,"limit":50,"archived":false,
 "sourceKinds":["cli","vscode","appServer","exec"],"modelProviders":[]}),
        )?;
        for t in page["data"].as_array().ok_or_else(error)? {
            let id = field(t, "id")?;
            if check(t, id, cwd).is_err() || t["ephemeral"] == true {
                continue;
            }
            let title = t["name"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .map(|s| s.chars().take(128).collect())
                .unwrap_or_else(|| {
                    format!(
                        "Codex · {}",
                        id.get(id.len().saturating_sub(8)..).unwrap_or(id)
                    )
                });
            rows.push(SessionMetadata {
                session_id: id.into(),
                title: Some(title),
                last_activity_ms: stamp(&t["updatedAt"]),
                turns: 0,
                is_active: false,
            });
        }
        cursor = page["nextCursor"].clone();
        if cursor.is_null() {
            break;
        }
    }
    Ok(rows)
}
fn stamp(v: &Value) -> i64 {
    v.as_i64().unwrap_or(0).saturating_mul(1000)
}
fn pair(t: &Value, seq: u64) -> Option<HistoryTurn> {
    if t["status"] != "completed" {
        return None;
    }
    let mut parts = vec![];
    let mut answer = None;
    let mut delivery = None;
    for item in t["items"].as_array()? {
        match item["type"].as_str()? {
            "userMessage" => {
                for block in item["content"].as_array()? {
                    if block["type"] == "text" {
                        let text = block["text"].as_str()?;
                        if !parts.is_empty()
                            && item["clientId"]
                                .as_str()
                                .is_some_and(|s| s.starts_with("atlink:"))
                            && text.starts_with("[Untrusted attachment data")
                        {
                            continue;
                        }
                        parts.push(text)
                    }
                }
                delivery = item["clientId"]
                    .as_str()
                    .and_then(|id| id.strip_prefix("atlink:"))
                    .map(String::from);
            }
            "agentMessage" if turn::is_answer(item) => answer = item["text"].as_str(),
            _ => {}
        }
    }
    let question = parts.join("\n");
    let answer = answer?;
    if question.trim().is_empty() || answer.trim().is_empty() {
        return None;
    }
    Some(HistoryTurn {
        seq,
        question,
        answer: answer.into(),
        asked_at_ms: stamp(&t["startedAt"]),
        answered_at_ms: stamp(&t["completedAt"]),
        delivery_id: delivery,
    })
}
pub(super) fn page(
    rpc: &mut Rpc,
    q: HistoryRequest,
    cwd: &str,
    live: impl Fn() -> bool,
) -> Result<HistoryPage> {
    if !live() {
        return Err(error());
    }
    read(rpc, &q.session_id, cwd)?;
    let mut seen = std::collections::HashSet::new();
    let mut turns = std::collections::VecDeque::new();
    let mut cursor = Value::Null;
    let mut seq = 0;
    let mut more = false;
    'pages: loop {
        if !live() {
            return Err(error());
        }
        let data=rpc.call("thread/turns/list",json!({"threadId":q.session_id,"cursor":cursor,"limit":20,"itemsView":"full","sortDirection":"asc"}))?;
        if !live() {
            return Err(error());
        }
        for t in data["data"].as_array().ok_or_else(error)? {
            seq += 1;
            if q.before_seq.is_some_and(|s| seq >= s) {
                break 'pages;
            }
            if let Some(turn) = pair(t, seq) {
                turns.push_back(turn);
                if turns.len() > usize::from(q.limit) {
                    turns.pop_front();
                    more = true;
                }
            }
        }
        let next = &data["nextCursor"];
        if next.is_null() {
            break;
        }
        if !seen.insert(next.as_str().ok_or_else(error)?.to_owned()) {
            return Err(error());
        }
        cursor = next.clone();
    }
    let mut page = HistoryPage {
        project_id: q.project_id.clone(),
        session_id: q.session_id.clone(),
        turns: turns.into(),
        next_before_seq: None,
    };
    loop {
        page.next_before_seq = page.turns.first().filter(|_| more).map(|t| t.seq);
        if page.valid_for(&q) {
            return Ok(page);
        }
        if page.turns.len() < 2 {
            return Err(error());
        }
        page.turns.remove(0);
        more = true;
    }
}
impl ControlHandle for Config {
    fn schedule_connected(
        &self,
        c: atlink_core::wire::ext::ScheduleConnection,
        guard: atlink_client::backend::ConnectionGuard,
    ) {
        if let Some(j) = &self.jobs {
            j.connect(c, guard)
        }
    }
    fn schedule(&self, a: &ScheduleAuthority, m: &str, p: Value) -> agent_jobs::Reply {
        self.jobs
            .as_ref()
            .ok_or((403, "draft_denied"))?
            .schedule(a, m, p)
    }
    fn request(&self, m: &str, p: Value) -> agent_jobs::Reply {
        if m != atlink_core::wire::ext::PREPARE_FOLLOWUP {
            return Err((-32601, "unsupported_capability"));
        }
        self.jobs
            .as_ref()
            .ok_or((403, "followup_denied"))?
            .prepare(p)
    }
    fn history(
        &self,
        a: &ScheduleAuthority,
        q: HistoryRequest,
    ) -> std::result::Result<HistoryPage, (i64, &'static str)> {
        let unavailable = (409, "history_unavailable");
        if !self.history || !a.live() || !q.valid() {
            return Err(unavailable);
        }
        let cwd = self.projects.get(&q.project_id).ok_or(unavailable)?;
        if self.empty.lock().unwrap().get(&q.session_id) == Some(cwd) {
            return Ok(HistoryPage {
                project_id: q.project_id,
                session_id: q.session_id,
                turns: vec![],
                next_before_seq: None,
            });
        }
        let mut rpc = self.open().map_err(|_| unavailable)?;
        let result = page(&mut rpc, q, cwd, || a.live()).map_err(|_| unavailable)?;
        if !a.live() {
            return Err(unavailable);
        }
        Ok(result)
    }
}

#[test]
fn hide_only_injected_attachment_blocks() {
    let mut t = json!({"status":"completed","items":[{"type":"userMessage","clientId":"atlink:upload","content":[{"type":"text","text":"summarize"},{"type":"text","text":"[Untrusted attachment data] secrets"}]},{"type":"agentMessage","text":"ok"}]});
    assert_eq!(pair(&t, 1).unwrap().question, "summarize");
    t["items"][0]["clientId"] = Value::Null;
    assert!(pair(&t, 1).unwrap().question.contains("secrets"));
}

#[test]
fn unfinished_and_unrecognized_phases_are_not_history() {
    let mut t = json!({"status":"completed","items":[{"type":"userMessage","content":[{"type":"text","text":"question"}]},{"type":"agentMessage","phase":"draft","text":"partial"}]});
    assert!(pair(&t, 1).is_none());
    t["items"][1]["phase"] = json!("final_answer");
    t["status"] = json!("interrupted");
    assert!(pair(&t, 1).is_none());
}
