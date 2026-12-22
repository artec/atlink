use super::*;
use rusqlite::{Connection, params};
use std::collections::{HashSet, VecDeque};

pub(super) struct Deliveries {
    db: Mutex<Connection>,
}
impl Deliveries {
    pub fn open(dir: &Path) -> Result<Self> {
        let path = dir.join("grok-history.sqlite");
        let db = Connection::open(&path)?;
        atlink_client::storage::enforce_file_mode_0600(&path)?;
        db.execute_batch("CREATE TABLE IF NOT EXISTS deliveries(session TEXT,turn_index INTEGER,delivery TEXT,PRIMARY KEY(session,turn_index));CREATE TABLE IF NOT EXISTS hidden(session TEXT,turn_index INTEGER,PRIMARY KEY(session,turn_index));")?;
        Ok(Self { db: Mutex::new(db) })
    }
    pub fn record(&self, session: &str, turn_index: u64, delivery: &str) -> Result<()> {
        let turn_index = i64::try_from(turn_index).map_err(|_| error())?;
        let mut db = self.db.lock().unwrap();
        let tx = db.transaction()?;
        tx.execute(
            "INSERT OR REPLACE INTO deliveries VALUES(?,?,?)",
            params![session, turn_index, delivery],
        )?;
        tx.execute(
            "DELETE FROM hidden WHERE session=? AND turn_index=?",
            params![session, turn_index],
        )?;
        tx.commit()?;
        Ok(())
    }
    pub fn hide(&self, session: &str, turn_index: u64) -> Result<()> {
        let turn_index = i64::try_from(turn_index).map_err(|_| error())?;
        let mut db = self.db.lock().unwrap();
        let tx = db.transaction()?;
        tx.execute(
            "INSERT OR REPLACE INTO hidden VALUES(?,?)",
            params![session, turn_index],
        )?;
        tx.execute(
            "DELETE FROM deliveries WHERE session=? AND turn_index=?",
            params![session, turn_index],
        )?;
        tx.commit()?;
        Ok(())
    }
    fn hidden(&self, session: &str) -> Result<HashSet<u64>> {
        let db = self.db.lock().unwrap();
        let mut statement = db.prepare("SELECT turn_index FROM hidden WHERE session=?")?;
        let rows = statement.query_map([session], |row| Ok(row.get::<_, i64>(0)? as u64))?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }
    fn for_session(&self, session: &str) -> Result<std::collections::HashMap<u64, String>> {
        let db = self.db.lock().unwrap();
        let mut statement =
            db.prepare("SELECT turn_index,delivery FROM deliveries WHERE session=?")?;
        let rows = statement.query_map([session], |row| {
            Ok((row.get::<_, i64>(0)? as u64, row.get::<_, String>(1)?))
        })?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }
}

pub(super) fn list(rpc: &mut Rpc, cwd: &str) -> Result<Vec<SessionMetadata>> {
    let mut rows = vec![];
    let mut cursor = Value::Null;
    for _ in 0..10 {
        let page = rpc.call("session/list", json!({"cursor":cursor,"limit":50}))?;
        for item in page["sessions"].as_array().ok_or_else(error)? {
            let id = field(item, "sessionId")?;
            let native_cwd = field(item, "cwd")?;
            if canonical(native_cwd).ok().as_deref() != Some(cwd) {
                continue;
            }
            let title = item["title"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .map(|s| s.chars().take(128).collect())
                .unwrap_or_else(|| {
                    format!(
                        "Grok · {}",
                        id.chars()
                            .skip(id.chars().count().saturating_sub(8))
                            .collect::<String>()
                    )
                });
            rows.push(SessionMetadata {
                session_id: id.into(),
                title: Some(title),
                last_activity_ms: stamp(&item["updatedAt"]),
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
    v.as_str()
        .and_then(|s| s.parse::<jiff::Timestamp>().ok())
        .map(|t| t.as_millisecond())
        .unwrap_or(0)
}

#[derive(Default)]
struct Pending {
    seq: u64,
    question: String,
    answer: String,
    asked: i64,
    answered: i64,
}
fn finish(pending: &mut Pending, turns: &mut VecDeque<HistoryTurn>) {
    let question = clean_question(&pending.question);
    if !question.trim().is_empty() && !pending.answer.trim().is_empty() {
        turns.push_back(HistoryTurn {
            seq: pending.seq,
            question,
            answer: std::mem::take(&mut pending.answer),
            asked_at_ms: pending.asked,
            answered_at_ms: pending.answered,
            delivery_id: None,
        });
    }
    *pending = Pending::default();
}
fn clean_question(text: &str) -> String {
    let mut text = text.to_owned();
    while let Some(start) = text.find("[Untrusted attachment data]\n") {
        let Some(end) = text[start..].find("\n[End attachment]") else {
            break;
        };
        text.replace_range(start..start + end + "\n[End attachment]".len(), "");
    }
    text.lines()
        .filter(|line| !line.starts_with("[Untrusted attachment data:"))
        .collect::<Vec<_>>()
        .join("\n")
}
#[derive(Default)]
struct Replay {
    seq: u64,
    current: Pending,
    turns: VecDeque<HistoryTurn>,
}
impl Replay {
    fn note(&mut self, frame: &Value, q: &HistoryRequest, hidden: &HashSet<u64>) {
        if frame["params"]["_meta"]["isReplay"] != true
            || frame["params"]["sessionId"] != q.session_id
        {
            return;
        }
        let update = &frame["params"]["update"];
        let kind = update["sessionUpdate"].as_str().unwrap_or("");
        // Grok 重放正文走 ACP，完成标志走独立的扩展通知。
        let method = if kind == "turn_completed" {
            "_x.ai/session/update"
        } else {
            "session/update"
        };
        if frame["method"] != method {
            return;
        }
        let text = update["content"]["text"].as_str().unwrap_or("");
        let at = frame["params"]["_meta"]["agentTimestampMs"]
            .as_i64()
            .unwrap_or(0);
        match kind {
            "user_message_chunk" => {
                self.seq += 1;
                self.current = Pending {
                    seq: self.seq,
                    question: text.into(),
                    asked: at,
                    ..Pending::default()
                };
            }
            "turn_completed" if update["stop_reason"] == "end_turn" => {
                if self.current.seq > 0
                    && q.before_seq.is_none_or(|before| self.seq < before)
                    && !hidden.contains(&(self.seq - 1))
                {
                    finish(&mut self.current, &mut self.turns);
                    if self.turns.len() > usize::from(q.limit) + 1 {
                        self.turns.pop_front();
                    }
                }
                self.current = Pending::default();
            }
            "turn_completed" => self.current = Pending::default(),
            "agent_message_chunk" if self.current.seq != 0 => {
                self.current.answer.push_str(text);
                self.current.answered = at;
            }
            _ => {}
        }
    }
}

pub(super) fn page(
    rpc: &mut Rpc,
    deliveries: Option<&Deliveries>,
    q: HistoryRequest,
    cwd: &str,
    live: impl Fn() -> bool,
) -> Result<HistoryPage> {
    if !live() {
        return Err(error());
    }
    let hidden = deliveries
        .map(|d| d.hidden(&q.session_id))
        .transpose()?
        .unwrap_or_default();
    let mut replay = Replay::default();
    let result = rpc.call_with(
        "session/load",
        json!({"sessionId":q.session_id,"cwd":cwd,"mcpServers":[]}),
        |frame| {
            if !live() {
                return Err(error());
            }
            replay.note(frame, &q, &hidden);
            Ok(())
        },
    )?;
    check_session(&result, &q.session_id, cwd)?;
    if !live() || turn_count(&result) != Some(replay.seq) {
        return Err(error());
    }
    let mut eligible = replay.turns;
    let ids = deliveries
        .map(|d| d.for_session(&q.session_id))
        .transpose()?
        .unwrap_or_default();
    for turn in &mut eligible {
        turn.delivery_id = ids.get(&(turn.seq - 1)).cloned();
    }
    let more = eligible.len() > usize::from(q.limit);
    while eligible.len() > usize::from(q.limit) {
        eligible.pop_front();
    }
    let mut page = HistoryPage {
        project_id: q.project_id.clone(),
        session_id: q.session_id.clone(),
        turns: eligible.into(),
        next_before_seq: None,
    };
    let mut more = more;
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
        let result = page(&mut rpc, self.deliveries.as_ref(), q, cwd, || a.live())
            .map_err(|_| unavailable)?;
        if !a.live() {
            return Err(unavailable);
        }
        Ok(result)
    }
}
