use super::*;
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
        if self.fresh(&q.session_id, cwd) {
            return Ok(HistoryPage {
                project_id: q.project_id,
                session_id: q.session_id,
                turns: vec![],
                next_before_seq: None,
            });
        }
        let id = q.session_id.clone();
        let result = self
            .read(cwd, &id, Some(&q), || a.live())
            .map_err(|_| unavailable)?;
        if !a.live() {
            return Err(unavailable);
        }
        result.page(q).map_err(|_| unavailable)
    }
}
use rusqlite::{Connection, params};
use std::io::{BufRead, BufReader, Read};
pub(super) struct Deliveries(Mutex<Connection>);
impl Deliveries {
    pub fn open(dir: &Path) -> Result<Self> {
        let path = dir.join("claude-deliveries.sqlite");
        let db = Connection::open(&path)?;
        atlink_client::storage::enforce_file_mode_0600(&path)?;
        db.execute_batch("CREATE TABLE IF NOT EXISTS deliveries(root TEXT,session TEXT,uuid TEXT,delivery TEXT,PRIMARY KEY(root,session,uuid))")?;
        Ok(Self(Mutex::new(db)))
    }
    pub fn save(&self, cwd: &str, id: &str, uid: &str, d: &str) -> Result<()> {
        self.0.lock().unwrap().execute(
            "INSERT INTO deliveries VALUES(?,?,?,?)",
            params![cwd, id, uid, d],
        )?;
        Ok(())
    }
    fn ids(&self, cwd: &str, id: &str) -> Result<HashMap<String, String>> {
        let db = self.0.lock().unwrap();
        let mut sql =
            db.prepare("SELECT uuid,delivery FROM deliveries WHERE root=? AND session=?")?;
        Ok(sql
            .query_map([cwd, id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<std::result::Result<_, _>>()?)
    }
}
fn valid(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}
fn text(v: &Value) -> String {
    let c = &v["message"]["content"];
    if let Some(t) = c.as_str() {
        return t.to_owned();
    }
    c.as_array()
        .into_iter()
        .flatten()
        .filter(|b| b["type"] == "text")
        .filter_map(|b| b["text"].as_str())
        .filter(|t| !t.starts_with("[Untrusted attachment data"))
        .collect::<Vec<_>>()
        .join("\n")
}
#[derive(Default)]
pub(super) struct Transcript {
    title: Option<String>,
    last: i64,
    turns: Vec<HistoryTurn>,
    completed: u64,
    seq: u64,
    pending: Option<(String, String, i64)>,
    seen: bool,
}
impl Transcript {
    fn add(&mut self, v: &Value, cwd: &str, id: &str) -> Result<()> {
        if v["isSidechain"] == true {
            return Ok(());
        }
        let kind = v["type"].as_str().unwrap_or("");
        if (kind == "custom-title" || (kind == "ai-title" && self.title.is_none()))
            && v["sessionId"] == id
        {
            self.title = v[if kind == "custom-title" {
                "customTitle"
            } else {
                "aiTitle"
            }]
            .as_str()
            .map(|s| s.chars().take(120).collect());
            return Ok(());
        }
        if !matches!(kind, "user" | "assistant") {
            return Ok(());
        }
        if v["sessionId"] != id || v["cwd"] != cwd {
            return Err(error());
        }
        self.seen = true;
        let at = v["timestamp"]
            .as_str()
            .and_then(|s| s.parse::<jiff::Timestamp>().ok())
            .map_or(0, |t| t.as_millisecond().max(0));
        self.last = self.last.max(at);
        if kind == "user" {
            if v["message"]["content"]
                .as_array()
                .is_some_and(|a| a.iter().any(|b| b["type"] == "tool_result"))
            {
                return Ok(());
            }
            self.pending = None;
            if v["isMeta"] == true
                || v["isCompactSummary"] == true
                || v["toolUseResult"].is_object()
            {
                return Ok(());
            }
            let question = text(v);
            if question.trim().is_empty()
                || [
                    "<command-",
                    "<local-command-",
                    "<task-notification>",
                    "<system-reminder>",
                    "<ide_",
                    "<bash-",
                    "<teammate-message",
                ]
                .iter()
                .any(|prefix| question.starts_with(prefix))
                || question.starts_with("[Request interrupted")
            {
                return Ok(());
            }
            self.seq += 1;
            self.pending = Some((field(v, "uuid")?.into(), question, at));
        } else if v["isApiErrorMessage"] == true {
            self.pending = None;
        } else if completed(&v["message"]) {
            let answer = text(v);
            if !answer.trim().is_empty()
                && let Some((uid, question, asked_at_ms)) = self.pending.take()
            {
                self.completed += 1;
                self.turns.push(HistoryTurn {
                    seq: self.seq,
                    question,
                    answer,
                    asked_at_ms,
                    answered_at_ms: at,
                    delivery_id: Some(uid),
                });
            }
        } else if !v["message"]["stop_reason"].is_null()
            && v["message"]["stop_reason"] != "tool_use"
        {
            self.pending = None;
        }
        Ok(())
    }
    pub(super) fn page(self, q: HistoryRequest) -> Result<HistoryPage> {
        let mut turns = self.turns;
        turns.retain(|t| q.before_seq.is_none_or(|s| t.seq < s));
        let skip = turns.len().saturating_sub(q.limit as usize);
        let mut more = skip > 0;
        let mut p = HistoryPage {
            session_id: q.session_id.clone(),
            project_id: q.project_id.clone(),
            turns: turns.split_off(skip),
            next_before_seq: None,
        };
        loop {
            p.next_before_seq = p.turns.first().filter(|_| more).map(|t| t.seq);
            if p.valid_for(&q) {
                return Ok(p);
            }
            if p.turns.len() < 2 {
                return Err(error());
            }
            p.turns.remove(0);
            more = true;
        }
    }
}
impl Config {
    pub(super) fn folder(&self, cwd: &str) -> Result<PathBuf> {
        if self.allowed(cwd)? != cwd {
            return Err(error());
        }
        let slug: String = cwd
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let projects = self.home.join("projects");
        let path = if slug.len() <= 200 {
            projects.join(slug)
        } else {
            let mut matches = projects
                .read_dir()?
                .flatten()
                .filter(|d| d.file_name().to_string_lossy().starts_with(&slug[..200]));
            let dir = matches.next().ok_or_else(error)?.path();
            if matches.next().is_some() {
                return Err(error());
            }
            dir
        };
        if projects.is_symlink() || path.is_symlink() {
            return Err(error());
        }
        Ok(path)
    }
    pub(super) fn read(
        &self,
        cwd: &str,
        id: &str,
        q: Option<&HistoryRequest>,
        live: impl Fn() -> bool,
    ) -> Result<Transcript> {
        if !valid(id) {
            return Err(error());
        }
        let path = self.folder(cwd)?.join(format!("{id}.jsonl"));
        if !path.symlink_metadata()?.is_file() {
            return Err(error());
        }
        let mut reader = BufReader::new(std::fs::File::open(path)?);
        let mut body = Vec::new();
        let mut transcript = Transcript::default();
        loop {
            if !live() {
                return Err(error());
            }
            body.clear();
            if reader
                .by_ref()
                .take(32 * 1024 * 1024)
                .read_until(b'\n', &mut body)?
                == 0
            {
                break;
            }
            if !body.ends_with(b"\n") {
                return Err(error());
            }
            let v: Value = serde_json::from_slice(&body).map_err(|_| error())?;
            transcript.add(&v, cwd, id)?;
            // 即使已过游标也要检查其余记录的归属，只保留本页和一条前序记录。
            if let Some(q) = q {
                if transcript
                    .turns
                    .last()
                    .is_some_and(|t| q.before_seq.is_some_and(|before| t.seq >= before))
                {
                    transcript.turns.pop();
                }
                if transcript.turns.len() > q.limit as usize + 1 {
                    transcript.turns.remove(0);
                }
            } else {
                transcript.turns.clear();
            }
        }
        if !transcript.seen {
            return Err(error());
        }
        if q.is_some() {
            let mut deliveries = self
                .deliveries
                .as_ref()
                .map(|db| db.ids(cwd, id))
                .transpose()?
                .unwrap_or_default();
            for turn in &mut transcript.turns {
                turn.delivery_id = turn
                    .delivery_id
                    .take()
                    .and_then(|uid| deliveries.remove(&uid))
            }
        }
        Ok(transcript)
    }
    pub(super) fn list(&self, cwd: &str) -> Result<Vec<SessionMetadata>> {
        let folder = self.folder(cwd)?;
        if !folder.try_exists()? {
            return Ok(vec![]);
        }
        let mut rows = Vec::new();
        for f in folder.read_dir()?.flatten() {
            let name = f.file_name();
            let Some(id) = name.to_str().and_then(|s| s.strip_suffix(".jsonl")) else {
                continue;
            };
            if let Ok(t) = self.read(cwd, id, None, || true) {
                rows.push(SessionMetadata {
                    session_id: id.into(),
                    title: t.title.or_else(|| Some(format!("Claude · {}", &id[28..]))),
                    last_activity_ms: t.last,
                    turns: t.completed,
                    is_active: false,
                })
            }
        }
        rows.sort_by_key(|m| std::cmp::Reverse(m.last_activity_ms));
        rows.truncate(500);
        Ok(rows)
    }
}

#[test]
fn failed_turn_does_not_claim_a_later_answer() {
    let mut t = Transcript::default();
    let user = json!({"type":"user","cwd":"p","sessionId":"s","uuid":"u","message":{"content":"question"}});
    let answer = json!({"type":"assistant","cwd":"p","sessionId":"s","message":{"content":"late","stop_reason":"end_turn"}});
    for reason in ["max_tokens", "refusal"] {
        t.add(&user, "p", "s").unwrap();
        let mut partial = answer.clone();
        partial["message"]["stop_reason"] = json!(reason);
        t.add(&partial, "p", "s").unwrap();
        t.add(&answer, "p", "s").unwrap();
        assert!(t.turns.is_empty());
    }
}
