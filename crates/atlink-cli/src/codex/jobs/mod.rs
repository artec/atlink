//! 调度只接受显式映射的目录。控制、执行和发布均核对当前绑定与连接。
use super::*;
use atlink_client::{
    BoundIdentity, LocalLedger,
    backend::ConnectionGuard,
    storage::activity::{ActivityOperation, ActivityOutcome, ActivityTarget},
};
use atlink_core::{OutboundScrubber, wire::ext::*};
use rusqlite::{Connection, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
mod db;
pub(super) mod runtime;
mod time;
use db::*;
pub(super) type Reply = std::result::Result<Value, (i64, &'static str)>;
const DENIED: (i64, &str) = (403, "draft_denied");
const INVALID: (i64, &str) = (400, "invalid_schedule");
const BUSY: (i64, &str) = (409, "control_busy");

pub(super) struct Jobs {
    dir: PathBuf,
    b: BoundIdentity,
    projects: HashMap<String, String>,
    scrubber: OutboundScrubber,
    replies: Mutex<std::collections::VecDeque<(String, String, String)>>,
    live: Mutex<Option<(ScheduleConnection, ConnectionGuard)>>,
}
impl Jobs {
    pub(super) fn new(
        dir: PathBuf,
        scrubber: OutboundScrubber,
        projects: HashMap<String, String>,
    ) -> Result<Self> {
        let b = BoundIdentity::load_from_dir(&dir)?;
        Ok(Self {
            dir,
            b,
            projects,
            scrubber,
            replies: Mutex::default(),
            live: Mutex::default(),
        })
    }
    pub(super) fn identity(&self) -> Result<BoundIdentity> {
        let b = BoundIdentity::load_from_dir(&self.dir)?;
        b.require_agent_token()?;
        if b.agent_id != self.b.agent_id
            || b.ledger_id != self.b.ledger_id
            || b.agent_token != self.b.agent_token
            || b.hub_url != self.b.hub_url
        {
            return Err(error());
        }
        Ok(b)
    }
    fn active(&self, c: &ScheduleConnection) -> bool {
        self.live
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|(cur, g)| cur == c && g.connected())
    }
    fn scope(&self, c: &ScheduleConnection) -> Result<Scope> {
        let b = self.identity()?;
        let s = Scope::new(&self.dir, &b)?;
        if b.agent_id != c.agent_id
            || s.ledger.last_committed_lease_epoch()? != c.lease_epoch
            || !self.active(c)
        {
            return Err(error());
        }
        Ok(s)
    }
    fn mapped(&self, t: &Task) -> bool {
        self.projects.get(&t.d.project_id) == Some(&t.root)
            && canonical(&t.root).ok().as_ref() == Some(&t.root)
    }
    pub(super) fn schedule(&self, a: &ScheduleAuthority, m: &str, p: Value) -> Reply {
        let s = self.scope(&a.connection).map_err(|_| DENIED)?;
        if !a.live() || a.hub_url != self.b.hub_url {
            return Err(DENIED);
        }
        let mut db = open(&self.dir).map_err(|_| BUSY)?;
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| BUSY)?;
        if m == SCHEDULE_LIST
            && serde_json::from_value::<ScheduleList>(p.clone())
                .is_ok_and(|q| q.project_id.is_none())
        {
            if !a.live() {
                return Err(DENIED);
            }
            return Ok(json!({"projects":self.scrubber.path_mapper().list_virtual_projects()}));
        }
        let out = control(
            &tx,
            &s.key,
            &self.projects,
            &a.active_grants,
            m,
            p,
            time::now(),
        )?;
        if !a.live() || self.scope(&a.connection).map_err(|_| DENIED)?.key != s.key {
            return Err(DENIED);
        }
        tx.commit().map_err(|_| BUSY)?;
        Ok(out)
    }
}
pub fn tasks_cli(mut dir: PathBuf, args: &[String]) -> std::result::Result<(), String> {
    let args = match args {
        [rest @ .., flag, path] if flag == "--state-dir" => {
            dir = path.into();
            rest
        }
        _ => args,
    };
    let usage = "用法：atlink codex-tasks list | enable <id> | pause <id> [--state-dir <目录>]";
    if !matches!(args,[a] if a=="list") && !matches!(args,[a,_] if a=="enable"||a=="pause") {
        return Err(usage.into());
    }
    local(&dir, args, None).map(|_| ()).map_err(|_| {
        "请核对当前绑定、任务编号、状态、时间和项目目录，先运行 codex-tasks list".into()
    })
}
/// 本机连接页仅能操作当前映射的项目，启停必须匹配刚刚展示的版本。
pub fn panel_tasks(dir: &Path, root: &str, path: &str) -> Result<Value> {
    let parts = path.split('/').collect::<Vec<_>>();
    let root = canonical(root)?;
    match parts.as_slice() {
        ["list"] => local(dir, &["list".into()], Some((&root, 0))),
        [action @ ("enable" | "pause"), id, rev] => local(
            dir,
            &[action.to_string(), id.to_string()],
            Some((&root, rev.parse().map_err(|_| error())?)),
        ),
        _ => Err(error()),
    }
}
fn local(dir: &Path, args: &[String], panel: Option<(&str, u64)>) -> Result<Value> {
    let b = BoundIdentity::load_from_dir(dir)?;
    let mut db = open(dir)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let s = Scope::new(dir, &b)?;
    let tasks = load(&tx, &s.key)?;
    let visible = |t: &&Task| {
        t.phase != "deleted"
            && panel.is_none_or(|(root, _)| t.root == root && t.d.project_id == "default")
    };
    if args[0] == "list" && panel.is_some() {
        let rows=tasks.iter().filter(visible).map(|t|json!({"id":t.id,"revision":t.revision,"title":t.d.title,"instruction":t.d.instruction,"time":t.d.time,"previous":t.d.previous_day,"phase":t.phase,"remaining":t.limit()-t.used})).collect::<Vec<_>>();
        return Ok(json!({"recipient":s.target.owner_account_label,"tasks":rows}));
    }
    if args[0] == "list" {
        println!(
            "简报接收账号 {:?}，启用后发送正文并允许追问。只读，每次 300 秒，单次 1 轮，周期最多 30 轮。",
            s.target.owner_account_label
        );
        for t in tasks.iter().filter(|t| t.phase != "deleted") {
            println!("{}", serde_json::to_string(t)?)
        }
        return Ok(Value::Null);
    }
    let mut t = tasks
        .into_iter()
        .find(|t| t.id == args[1] && visible(&t) && panel.is_none_or(|(_, rev)| rev == t.revision))
        .ok_or_else(error)?;
    if args[0] == "enable" {
        if !matches!(t.phase.as_str(), "draft" | "paused")
            || t.used >= t.limit()
            || canonical(&t.root)? != t.root
        {
            return Err(error());
        }
        let (floor, version) = s.ledger.activity_fence(&s.target, &t.id)?;
        t.epoch = t.epoch.checked_add(1).ok_or_else(error)?.max(floor);
        t.version = version;
        t.next = Some(time::next(&t.d.time, time::now()).ok_or_else(error)?);
        t.phase = "enabled".into()
    } else if t.phase == "enabled" {
        t.pause()
    } else {
        return Err(error());
    }
    t.revision += 1;
    save(&tx, &s.key, &t)?;
    tx.commit()?;
    if panel.is_none() {
        println!("{} {}", t.id, t.phase);
    }
    Ok(json!({"ok":true}))
}
