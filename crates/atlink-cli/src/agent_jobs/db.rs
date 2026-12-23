use super::*;
pub(super) struct Scope {
    pub ledger: LocalLedger,
    pub target: ActivityTarget,
    pub key: String,
}
impl Scope {
    pub fn new(dir: &Path, b: &BoundIdentity) -> Result<Self> {
        let ledger = LocalLedger::open_existing(dir, &b.ledger_id)?;
        let target = ledger.activity_target(b)?;
        let key =
            serde_json::to_string(&(&b.hub_url, &b.agent_id, &b.ledger_id, &target.hub_user_id))?;
        Ok(Self {
            key,
            ledger,
            target,
        })
    }
}
#[derive(Serialize, Deserialize, Clone)]
pub(super) struct Task {
    pub id: String,
    pub root: String,
    pub d: CreateScheduleDraft,
    pub revision: u64,
    pub phase: String,
    pub used: u32,
    pub next: Option<i64>,
    pub epoch: i64,
    pub version: i64,
    #[serde(default)]
    pub run: String,
}
impl Task {
    pub fn limit(&self) -> u32 {
        if matches!(self.d.time, ScheduleTimeRule::OnceAt { .. }) {
            1
        } else {
            30
        }
    }
    pub fn pause(&mut self) {
        self.phase = "paused".into();
        self.next = None;
    }
    fn summary(&self, granted: bool) -> Value {
        json!({"id":self.id,"revision":self.revision,"phase":self.phase,"title":self.d.title,"time":self.d.time,"remainingRuns":self.limit()-self.used,"nextAtMs":self.next,"blocked":null,"canDelete":self.phase=="draft","canPause":self.phase=="enabled"&&granted,
 "budget":{"max_runs":self.limit(),"max_seconds":self.limit()*300,"run_seconds":300,"max_tokens":0,"run_tokens":0,"max_paid_web_calls":0,"run_paid_web_calls":0}})
    }
}
pub(super) fn open(dir: &Path, kind: JobKind) -> Result<Connection> {
    let path = dir.join(kind.database());
    let db = Connection::open(&path)?;
    atlink_client::storage::enforce_file_mode_0600(&path)?;
    db.execute_batch("CREATE TABLE IF NOT EXISTS jobs(owner TEXT,id TEXT,data TEXT,PRIMARY KEY(owner,id));
 CREATE TABLE IF NOT EXISTS reports(owner TEXT,event TEXT,data TEXT,pending INTEGER,PRIMARY KEY(owner,event));")?;
    Ok(db)
}
pub(super) fn load(db: &Connection, k: &str) -> Result<Vec<Task>> {
    let mut st = db.prepare("SELECT data FROM jobs WHERE owner=? ORDER BY rowid DESC")?;
    st.query_map([k], |r| r.get::<_, String>(0))?
        .map(|x| Ok(serde_json::from_str(&x?)?))
        .collect()
}
pub(super) fn save(db: &Connection, k: &str, t: &Task) -> Result<()> {
    db.execute(
        "INSERT OR REPLACE INTO jobs VALUES(?,?,?)",
        params![k, t.id, serde_json::to_string(t)?],
    )?;
    Ok(())
}
pub(super) fn control(
    db: &Connection,
    k: &str,
    projects: &HashMap<String, String>,
    grants: &std::collections::BTreeMap<String, i64>,
    m: &str,
    p: Value,
    now: i64,
) -> Reply {
    let mut all = load(db, k).map_err(|_| BUSY)?;
    let granted = |t: &Task| grants.get(&t.id) == Some(&t.epoch);
    if m == SCHEDULE_LIST {
        let q: ScheduleList = serde_json::from_value(p).map_err(|_| INVALID)?;
        let Some(id) = q.project_id else {
            return Err(INVALID);
        };
        let root = projects.get(&id).ok_or(DENIED)?;
        return Ok(
            json!({"tasks":all.iter().filter(|t|t.d.project_id==id&&t.root==*root&&t.phase!="deleted").map(|t|t.summary(granted(t))).collect::<Vec<_>>()}),
        );
    }
    if m == SCHEDULE_CREATE {
        let d: CreateScheduleDraft = serde_json::from_value(p).map_err(|_| INVALID)?;
        let root = projects.get(&d.project_id).ok_or(DENIED)?;
        if !d.valid() || !(now - 900000..=now + 120000).contains(&d.requested_at_ms) {
            return Err(INVALID);
        }
        if let Some(t) = all
            .iter()
            .find(|t| t.d.client_request_id == d.client_request_id)
        {
            if t.root != *root || t.phase == "deleted" || json!(t.d) != json!(d) {
                return Err((409, "draft_conflict"));
            }
            return Ok(json!({"task":t.summary(granted(t))}));
        }
        if time::next(&d.time, now).is_none() {
            return Err(INVALID);
        }
        if all
            .iter()
            .filter(|t| t.phase != "deleted" && t.phase != "exhausted")
            .count()
            >= 16
            || all
                .iter()
                .filter(|t| t.d.requested_at_ms > now - 3600000)
                .count()
                >= 64
        {
            return Err((429, "schedule_capacity"));
        }
        let t = Task {
            id: atlink_client::generate_random_hex_id(16).map_err(|_| BUSY)?,
            d,
            root: root.clone(),
            revision: 1,
            phase: "draft".into(),
            used: 0,
            next: None,
            epoch: 0,
            version: 0,
            run: String::new(),
        };
        save(db, k, &t).map_err(|_| BUSY)?;
        return Ok(json!({"task":t.summary(false)}));
    }
    let q: ScheduleMutation = serde_json::from_value(p).map_err(|_| INVALID)?;
    let t = all
        .iter_mut()
        .find(|t| {
            t.id == q.id
                && t.d.project_id == q.project_id
                && projects.get(&q.project_id) == Some(&t.root)
        })
        .ok_or(DENIED)?;
    if t.revision != q.revision {
        return Err((409, "stale_revision"));
    }
    match m {
        SCHEDULE_DELETE if t.phase == "draft" => {
            t.phase = "deleted".into();
            t.d.instruction.clear()
        }
        SCHEDULE_PAUSE if t.phase == "enabled" && granted(t) => t.pause(),
        _ => return Err(DENIED),
    }
    t.revision += 1;
    save(db, k, t).map_err(|_| BUSY)?;
    Ok(json!({"ok":true}))
}
