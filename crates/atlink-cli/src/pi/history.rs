use super::*;
use rusqlite::{Connection, params};
use std::{
    collections::HashSet,
    fs,
    io::{BufRead, BufReader},
};

const MAX_SESSION_BYTES: u64 = 32 * 1024 * 1024;

pub(super) struct Deliveries {
    db: Mutex<Connection>,
}
impl Deliveries {
    pub fn open(dir: &Path) -> Result<Self> {
        let path = dir.join("pi-history.sqlite");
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

pub(super) struct DiskSession {
    pub meta: SessionMetadata,
    pub path: PathBuf,
    pub turns: Vec<HistoryTurn>,
}

/// Pi 会话目录编码：去除前导路径分隔符，并将 `/`、`\`、`:` 替换为 `-`，首尾包裹 `--`。
pub(super) fn encode_cwd(cwd: &str) -> String {
    let trimmed = cwd.trim_start_matches(['/', '\\']);
    let encoded: String = trimmed
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' => '-',
            other => other,
        })
        .collect();
    format!("--{encoded}--")
}

fn stamp_iso(v: &Value) -> i64 {
    v.as_str()
        .and_then(|s| s.parse::<jiff::Timestamp>().ok())
        .map(|t| t.as_millisecond())
        .unwrap_or(0)
}

fn extract_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|p| (p["type"] == "text").then(|| p["text"].as_str()).flatten())
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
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

fn active_branch(entries: Vec<Value>) -> Vec<Value> {
    let has_tree = entries.iter().any(|e| e["id"].is_string());
    if !has_tree {
        return entries;
    }
    let mut by_id = HashMap::new();
    let mut last_id = None;
    for entry in &entries {
        if let Some(id) = entry["id"].as_str() {
            by_id.insert(id.to_owned(), entry.clone());
            last_id = Some(id.to_owned());
        }
    }
    let Some(mut cur) = last_id else {
        return entries;
    };
    let mut seen = HashSet::new();
    let mut chain = vec![];
    while seen.insert(cur.clone()) {
        let Some(entry) = by_id.remove(&cur) else {
            break;
        };
        let parent = entry["parentId"].as_str().map(str::to_owned);
        chain.push(entry);
        match parent {
            Some(p) => cur = p,
            None => break,
        }
    }
    chain.reverse();
    chain
}

fn parse_session_file(path: &Path, expected_cwd: &str) -> Option<DiskSession> {
    let meta = fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_SESSION_BYTES {
        return None;
    }
    let file = fs::File::open(path).ok()?;
    let reader = BufReader::new(file);
    let mut lines = reader.lines();
    let header_line = lines.next()?.ok()?;
    let header: Value = serde_json::from_str(&header_line).ok()?;
    if header["type"] != "session" {
        return None;
    }
    let session_id = header["id"].as_str()?.to_owned();
    let file_cwd = header["cwd"].as_str()?;
    if canonical(file_cwd).ok().as_deref() != Some(expected_cwd) {
        return None;
    }
    let mut last_ms = stamp_iso(&header["timestamp"]);
    let mut custom_title: Option<String> = None;
    let mut entries = vec![];
    for line in lines {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let Ok(entry) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let ts = stamp_iso(&entry["timestamp"]);
        if ts > last_ms {
            last_ms = ts;
        }
        if entry["type"] == "session_info"
            && let Some(name) = entry["name"].as_str().filter(|s| !s.trim().is_empty())
        {
            custom_title = Some(name.chars().take(128).collect());
        }
        entries.push(entry);
    }

    let branch = active_branch(entries);
    let mut turns = vec![];
    let mut seq = 0_u64;
    let mut cur_q = String::new();
    let mut cur_a = String::new();
    let mut has_q = false;
    let mut has_a = false;
    let mut asked = 0_i64;
    let mut answered = 0_i64;
    let mut first_q: Option<String> = None;

    let flush = |seq: u64,
                 cur_q: &mut String,
                 cur_a: &mut String,
                 has_a: bool,
                 asked: i64,
                 answered: i64,
                 turns: &mut Vec<HistoryTurn>| {
        if seq > 0 && has_a {
            let question = clean_question(cur_q);
            if !question.trim().is_empty() && !cur_a.trim().is_empty() {
                turns.push(HistoryTurn {
                    seq,
                    question,
                    answer: std::mem::take(cur_a),
                    asked_at_ms: asked,
                    answered_at_ms: answered,
                    delivery_id: None,
                });
            }
        }
        cur_q.clear();
        cur_a.clear();
    };

    for entry in branch {
        if entry["type"] != "message" {
            continue;
        }
        let msg = &entry["message"];
        let ts = msg["timestamp"]
            .as_i64()
            .unwrap_or_else(|| stamp_iso(&entry["timestamp"]));
        if ts > last_ms {
            last_ms = ts;
        }
        match msg["role"].as_str() {
            Some("user") => {
                if has_q {
                    flush(
                        seq, &mut cur_q, &mut cur_a, has_a, asked, answered, &mut turns,
                    );
                }
                let text = extract_text(&msg["content"]);
                if first_q.is_none() {
                    let cleaned = clean_question(&text);
                    if !cleaned.trim().is_empty() {
                        first_q = Some(cleaned.trim().chars().take(128).collect());
                    }
                }
                seq += 1;
                cur_q = text;
                has_q = true;
                has_a = false;
                asked = ts;
                answered = 0;
            }
            Some("assistant") if has_q => {
                let text = extract_text(&msg["content"]);
                if !text.trim().is_empty() {
                    if !cur_a.is_empty() {
                        cur_a.push_str("\n\n");
                    }
                    cur_a.push_str(&text);
                    has_a = true;
                    answered = ts;
                }
            }
            _ => {}
        }
    }
    if has_q {
        flush(
            seq, &mut cur_q, &mut cur_a, has_a, asked, answered, &mut turns,
        );
    }

    let title = custom_title.or(first_q).unwrap_or_else(|| {
        format!(
            "Pi · {}",
            session_id
                .chars()
                .skip(session_id.chars().count().saturating_sub(8))
                .collect::<String>()
        )
    });
    Some(DiskSession {
        meta: SessionMetadata {
            session_id,
            title: Some(title),
            last_activity_ms: last_ms,
            turns: turns.len() as u64,
            is_active: false,
        },
        path: path.to_path_buf(),
        turns,
    })
}

pub(super) fn scan_sessions(agent_dir: &Path, cwd: &str) -> Result<Vec<DiskSession>> {
    let dir = agent_dir.join("sessions").join(encode_cwd(cwd));
    if !dir.is_dir() {
        return Ok(vec![]);
    }
    let mut rows = vec![];
    let entries = fs::read_dir(&dir).map_err(|_| error())?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("jsonl") {
            continue;
        }
        if let Some(session) = parse_session_file(&path, cwd) {
            rows.push(session);
        }
    }
    rows.sort_by_key(|a| std::cmp::Reverse(a.meta.last_activity_ms));
    Ok(rows)
}

pub(super) fn read_disk_history(
    agent_dir: &Path,
    cwd: &str,
    deliveries: Option<&Deliveries>,
    q: HistoryRequest,
) -> Result<HistoryPage> {
    let sessions = scan_sessions(agent_dir, cwd)?;
    let Some(session) = sessions
        .into_iter()
        .find(|s| s.meta.session_id == q.session_id)
    else {
        return Err(error());
    };
    let hidden = deliveries
        .map(|d| d.hidden(&q.session_id))
        .transpose()?
        .unwrap_or_default();
    let ids = deliveries
        .map(|d| d.for_session(&q.session_id))
        .transpose()?
        .unwrap_or_default();
    let mut eligible: Vec<HistoryTurn> = session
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
    let limit = usize::from(q.limit);
    let mut more = eligible.len() > limit;
    if eligible.len() > limit {
        let drop_n = eligible.len() - limit;
        eligible.drain(..drop_n);
    }
    let mut page = HistoryPage {
        project_id: q.project_id.clone(),
        session_id: q.session_id.clone(),
        turns: eligible,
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
        let agent_dir = self.agent_dir.as_deref().ok_or(unavailable)?;
        let result = read_disk_history(agent_dir, cwd, self.deliveries.as_ref(), q)
            .map_err(|_| unavailable)?;
        if !a.live() {
            return Err(unavailable);
        }
        Ok(result)
    }
}
