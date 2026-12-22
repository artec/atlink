use super::*;
use rusqlite::{Connection, params};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashSet, VecDeque},
    io::Read,
};

pub(super) struct Deliveries {
    db: Mutex<Connection>,
}
impl Deliveries {
    pub fn open(dir: &Path) -> Result<Self> {
        let path = dir.join("gemini-history.sqlite");
        let db = Connection::open(&path)?;
        atlink_client::storage::enforce_file_mode_0600(&path)?;
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS deliveries(session TEXT,turn_index INTEGER,delivery TEXT,PRIMARY KEY(session,turn_index));\
             CREATE TABLE IF NOT EXISTS hidden(session TEXT,turn_index INTEGER,PRIMARY KEY(session,turn_index));",
        )?;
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
    fn for_session(&self, session: &str) -> Result<HashMap<u64, String>> {
        let db = self.db.lock().unwrap();
        let mut statement =
            db.prepare("SELECT turn_index,delivery FROM deliveries WHERE session=?")?;
        let rows = statement.query_map([session], |row| {
            Ok((row.get::<_, i64>(0)? as u64, row.get::<_, String>(1)?))
        })?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }
}

pub(super) fn list_rpc(rpc: &mut Rpc, cwd: &str) -> Result<Vec<SessionMetadata>> {
    let mut rows = vec![];
    let mut cursor = Value::Null;
    for _ in 0..10 {
        let mut params = json!({"cwd": cwd});
        if !cursor.is_null() {
            params["cursor"] = cursor.clone();
        }
        let page = rpc.call("session/list", params)?;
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
                .unwrap_or_else(|| fallback_title(id));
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

fn fallback_title(id: &str) -> String {
    format!(
        "Gemini · {}",
        id.chars()
            .skip(id.chars().count().saturating_sub(8))
            .collect::<String>()
    )
}

fn stamp(v: &Value) -> i64 {
    v.as_str()
        .and_then(|s| s.parse::<jiff::Timestamp>().ok())
        .map(|t| t.as_millisecond().max(0))
        .unwrap_or(0)
}

fn chunk_text(update: &Value) -> &str {
    let content = &update["content"];
    if content["type"].as_str() == Some("text") {
        content["text"].as_str().unwrap_or("")
    } else {
        content.as_str().unwrap_or("")
    }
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

fn extract_message_text(v: &Value) -> String {
    let content = &v["content"];
    if let Some(s) = content.as_str() {
        return s.to_owned();
    }
    if let Some(arr) = content.as_array() {
        return arr
            .iter()
            .filter_map(|part| {
                if let Some(s) = part.as_str() {
                    Some(s)
                } else if part["type"].is_null() || part["type"] == "text" {
                    part["text"].as_str()
                } else {
                    None
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
    }
    String::new()
}

struct DiskSession {
    id: String,
    title: Option<String>,
    last_activity_ms: i64,
    turns: Vec<HistoryTurn>,
}

fn parse_disk_session(path: &Path, live: &impl Fn() -> bool) -> Option<DiskSession> {
    if !live() || !path.symlink_metadata().ok()?.is_file() {
        return None;
    }
    let file = std::fs::File::open(path).ok()?;
    let mut raw = Vec::new();
    file.take(32 * 1024 * 1024).read_to_end(&mut raw).ok()?;
    if raw.len() >= 32 * 1024 * 1024 || !live() {
        return None;
    }
    let is_jsonl = path.extension().and_then(|e| e.to_str()) == Some("jsonl");
    let (id, summary, updated, messages) = if is_jsonl {
        parse_jsonl_records(&raw)?
    } else {
        let v: Value = serde_json::from_slice(&raw).ok()?;
        let id = v["sessionId"].as_str()?.to_owned();
        let summary = v["summary"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .map(|s| s.chars().take(128).collect());
        let updated = stamp(&v["lastUpdated"]).max(stamp(&v["startTime"]));
        let messages = v["messages"].as_array()?.clone();
        (id, summary, updated, messages)
    };
    let mut seq = 0_u64;
    let mut turns = Vec::new();
    let mut pending: Option<(u64, String, i64)> = None;
    let mut first_question = None;
    let mut last_activity_ms = updated;
    for msg in &messages {
        if !live() {
            return None;
        }
        let kind = msg["type"].as_str().unwrap_or("");
        let at = stamp(&msg["timestamp"]);
        last_activity_ms = last_activity_ms.max(at);
        match kind {
            "user" => {
                let q = clean_question(&extract_message_text(msg));
                if q.trim().is_empty() || q.trim_start().starts_with("<session_context>") {
                    continue;
                }
                seq += 1;
                if first_question.is_none() {
                    first_question =
                        Some(q.lines().next().unwrap_or("").chars().take(128).collect());
                }
                pending = Some((seq, q, at));
            }
            "gemini" => {
                let ans = extract_message_text(msg);
                if !ans.trim().is_empty()
                    && let Some((turn_seq, question, asked_at_ms)) = pending.take()
                {
                    turns.push(HistoryTurn {
                        seq: turn_seq,
                        question,
                        answer: ans,
                        asked_at_ms,
                        answered_at_ms: at,
                        delivery_id: None,
                    });
                }
            }
            _ => {}
        }
    }
    let title = summary
        .or(first_question)
        .filter(|s: &String| !s.trim().is_empty());
    Some(DiskSession {
        id,
        title,
        last_activity_ms,
        turns,
    })
}

fn parse_jsonl_records(raw: &[u8]) -> Option<(String, Option<String>, i64, Vec<Value>)> {
    let mut id = None;
    let mut summary = None;
    let mut updated = 0_i64;
    let mut messages = Vec::new();
    for line in raw.split(|&b| b == b'\n') {
        if line.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        if let Some(s) = v["sessionId"].as_str() {
            id = Some(s.to_owned());
        }
        if let Some(s) = v["summary"].as_str().filter(|s| !s.trim().is_empty()) {
            summary = Some(s.chars().take(128).collect());
        }
        updated = updated
            .max(stamp(&v["lastUpdated"]))
            .max(stamp(&v["startTime"]));
        if let Some(set_msgs) = v["$set"]["messages"].as_array() {
            messages = set_msgs.clone();
        } else if matches!(v["type"].as_str(), Some("user" | "gemini")) {
            messages.push(v);
        }
    }
    Some((id?, summary, updated, messages))
}

impl Config {
    fn chat_dirs(&self, cwd: &str) -> Vec<PathBuf> {
        let Some(home) = &self.gemini_home else {
            return vec![];
        };
        let tmp = home.join("tmp");
        if tmp.is_symlink() || !tmp.is_dir() {
            return vec![];
        }
        let hash = format!("{:x}", Sha256::digest(cwd.as_bytes()));
        let mut dirs = Vec::new();
        let Ok(entries) = tmp.read_dir() else {
            return vec![];
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_symlink() || !path.is_dir() {
                continue;
            }
            let name_matches = entry.file_name().to_str() == Some(hash.as_str());
            let root_matches = std::fs::read_to_string(path.join(".project_root"))
                .ok()
                .and_then(|s| canonical(s.trim()).ok())
                .is_some_and(|p| p == cwd);
            if name_matches || root_matches {
                let chats = path.join("chats");
                if !chats.is_symlink() && chats.is_dir() {
                    dirs.push(chats);
                }
            }
        }
        dirs
    }

    pub(super) fn list_disk(&self, cwd: &str) -> Result<Vec<SessionMetadata>> {
        if self.allowed(cwd)? != cwd {
            return Err(error());
        }
        let mut by_id: HashMap<String, SessionMetadata> = HashMap::new();
        for dir in self.chat_dirs(cwd) {
            let Ok(entries) = dir.read_dir() else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let name = entry.file_name();
                let Some(name_str) = name.to_str() else {
                    continue;
                };
                if !name_str.starts_with("session-")
                    || !(name_str.ends_with(".json") || name_str.ends_with(".jsonl"))
                {
                    continue;
                }
                let Some(parsed) = parse_disk_session(&path, &|| true) else {
                    continue;
                };
                let meta = SessionMetadata {
                    session_id: parsed.id.clone(),
                    title: Some(parsed.title.unwrap_or_else(|| fallback_title(&parsed.id))),
                    last_activity_ms: parsed.last_activity_ms,
                    turns: parsed.turns.len() as u64,
                    is_active: false,
                };
                by_id
                    .entry(parsed.id)
                    .and_modify(|cur| {
                        if meta.last_activity_ms >= cur.last_activity_ms {
                            *cur = meta.clone();
                        }
                    })
                    .or_insert(meta);
            }
        }
        let mut rows: Vec<_> = by_id.into_values().collect();
        rows.sort_by_key(|m| std::cmp::Reverse(m.last_activity_ms));
        rows.truncate(500);
        Ok(rows)
    }

    pub(super) fn read_disk_history(
        &self,
        cwd: &str,
        q: &HistoryRequest,
        live: &impl Fn() -> bool,
    ) -> Result<Option<HistoryPage>> {
        let mut best: Option<DiskSession> = None;
        for dir in self.chat_dirs(cwd) {
            let Ok(entries) = dir.read_dir() else {
                continue;
            };
            for entry in entries.flatten() {
                if !live() {
                    return Err(error());
                }
                let path = entry.path();
                let Some(name_str) = entry.file_name().to_str().map(str::to_owned) else {
                    continue;
                };
                if !name_str.starts_with("session-")
                    || !(name_str.ends_with(".json") || name_str.ends_with(".jsonl"))
                {
                    continue;
                }
                if let Some(parsed) = parse_disk_session(&path, live)
                    && parsed.id == q.session_id
                    && best
                        .as_ref()
                        .is_none_or(|cur| parsed.last_activity_ms >= cur.last_activity_ms)
                {
                    best = Some(parsed);
                }
            }
        }
        let Some(session) = best else {
            return Ok(None);
        };
        let hidden = self
            .deliveries
            .as_ref()
            .map(|d| d.hidden(&q.session_id))
            .transpose()?
            .unwrap_or_default();
        let ids = self
            .deliveries
            .as_ref()
            .map(|d| d.for_session(&q.session_id))
            .transpose()?
            .unwrap_or_default();
        let mut eligible: VecDeque<_> = session
            .turns
            .into_iter()
            .filter(|t| {
                q.before_seq.is_none_or(|before| t.seq < before) && !hidden.contains(&(t.seq - 1))
            })
            .map(|mut t| {
                t.delivery_id = ids.get(&(t.seq - 1)).cloned();
                t
            })
            .collect();
        Ok(Some(paginate(q, &mut eligible)?))
    }
}

fn paginate(q: &HistoryRequest, eligible: &mut VecDeque<HistoryTurn>) -> Result<HistoryPage> {
    let mut more = eligible.len() > usize::from(q.limit);
    while eligible.len() > usize::from(q.limit) {
        eligible.pop_front();
    }
    let mut page = HistoryPage {
        project_id: q.project_id.clone(),
        session_id: q.session_id.clone(),
        turns: std::mem::take(eligible).into(),
        next_before_seq: None,
    };
    loop {
        page.next_before_seq = page.turns.first().filter(|_| more).map(|t| t.seq);
        if page.valid_for(q) {
            return Ok(page);
        }
        if page.turns.len() < 2 {
            return Err(error());
        }
        page.turns.remove(0);
        more = true;
    }
}

#[derive(Default)]
struct Pending {
    seq: u64,
    question: String,
    answer: String,
    has_answer: bool,
    asked: i64,
    answered: i64,
}

#[derive(Default)]
struct Replay {
    seq: u64,
    current: Pending,
    turns: VecDeque<HistoryTurn>,
}
impl Replay {
    fn flush(&mut self, q: &HistoryRequest, hidden: &HashSet<u64>) {
        if self.current.seq > 0
            && self.current.has_answer
            && q.before_seq.is_none_or(|before| self.current.seq < before)
            && !hidden.contains(&(self.current.seq - 1))
        {
            let question = clean_question(&self.current.question);
            if !question.trim().is_empty() && !self.current.answer.trim().is_empty() {
                self.turns.push_back(HistoryTurn {
                    seq: self.current.seq,
                    question,
                    answer: std::mem::take(&mut self.current.answer),
                    asked_at_ms: self.current.asked,
                    answered_at_ms: self.current.answered,
                    delivery_id: None,
                });
                if self.turns.len() > usize::from(q.limit) + 1 {
                    self.turns.pop_front();
                }
            }
        }
        self.current = Pending::default();
    }

    fn note(&mut self, frame: &Value, q: &HistoryRequest, hidden: &HashSet<u64>) {
        if frame["method"] != "session/update" || frame["params"]["sessionId"] != q.session_id {
            return;
        }
        let update = &frame["params"]["update"];
        let kind = update["sessionUpdate"].as_str().unwrap_or("");
        let text = chunk_text(update);
        let at = frame["params"]["_meta"]["agentTimestampMs"]
            .as_i64()
            .unwrap_or(0);
        match kind {
            "user_message_chunk" => {
                if self.current.seq == 0 || self.current.has_answer {
                    if self.current.seq > 0 {
                        self.flush(q, hidden);
                    }
                    self.seq += 1;
                    self.current = Pending {
                        seq: self.seq,
                        question: text.into(),
                        asked: at,
                        ..Pending::default()
                    };
                } else {
                    self.current.question.push_str(text);
                }
            }
            "agent_message_chunk" if self.current.seq != 0 => {
                self.current.answer.push_str(text);
                self.current.has_answer = true;
                self.current.answered = at;
            }
            _ => {}
        }
    }
}

pub(super) fn load_and_count(rpc: &mut Rpc, id: &str, cwd: &str) -> Result<u64> {
    let mut seq = 0_u64;
    let mut in_user = false;
    rpc.call_with(
        "session/load",
        json!({"sessionId": id, "cwd": cwd, "mcpServers": []}),
        |frame| {
            if frame["method"] == "session/update" && frame["params"]["sessionId"] == id {
                match frame["params"]["update"]["sessionUpdate"].as_str() {
                    Some("user_message_chunk") => {
                        if !in_user {
                            seq += 1;
                            in_user = true;
                        }
                    }
                    Some("agent_message_chunk") => in_user = false,
                    _ => {}
                }
            }
            Ok(())
        },
    )?;
    rpc.loaded.insert(id.into());
    Ok(seq)
}

pub(super) fn page_rpc(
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
    rpc.call_with(
        "session/load",
        json!({"sessionId": q.session_id, "cwd": cwd, "mcpServers": []}),
        |frame| {
            if !live() {
                return Err(error());
            }
            replay.note(frame, &q, &hidden);
            Ok(())
        },
    )?;
    replay.flush(&q, &hidden);
    if !live() {
        return Err(error());
    }
    let ids = deliveries
        .map(|d| d.for_session(&q.session_id))
        .transpose()?
        .unwrap_or_default();
    for turn in &mut replay.turns {
        turn.delivery_id = ids.get(&(turn.seq - 1)).cloned();
    }
    paginate(&q, &mut replay.turns)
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
        if let Some(disk_page) = self
            .read_disk_history(cwd, &q, &|| a.live())
            .map_err(|_| unavailable)?
        {
            if !a.live() {
                return Err(unavailable);
            }
            return Ok(disk_page);
        }
        let mut rpc = self.open(cwd).map_err(|_| unavailable)?;
        let result = page_rpc(&mut rpc, self.deliveries.as_ref(), q, cwd, || a.live())
            .map_err(|_| unavailable)?;
        if !a.live() {
            return Err(unavailable);
        }
        Ok(result)
    }
}
