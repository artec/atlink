//! 原生 Agent 适配器共用的任务调度。控制、执行和发布均核对当前绑定、项目与连接。
use atlink_client::TurnStreamEvent;
use atlink_client::{
    BoundIdentity, ClientError, LocalLedger,
    backend::{ConnectionGuard, ScheduleAuthority},
    storage::activity::{ActivityOperation, ActivityOutcome, ActivityTarget},
};
use atlink_core::{OutboundScrubber, wire::ext::*};
use rusqlite::{Connection, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

mod db;
mod inspection;
pub(crate) use inspection::{drafts, revoke_unmapped_tasks};
pub(crate) mod runtime;
mod store;
mod time;
use db::*;
use store::*;

pub(crate) type Result<T> = std::result::Result<T, ClientError>;
pub(crate) type Reply = std::result::Result<Value, (i64, &'static str)>;
const DENIED: (i64, &str) = (403, "draft_denied");
const INVALID: (i64, &str) = (400, "invalid_schedule");
const BUSY: (i64, &str) = (409, "control_busy");

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum JobKind {
    Codex,
    Claude,
    Grok,
    Antigravity,
    Gemini,
    OpenCode,
    Pi,
    DeepSeek,
    Qoder,
    MiniMax,
    Kimi,
}
impl JobKind {
    fn dedicated(self) -> crate::registry::DedicatedId {
        match self {
            Self::Codex => crate::registry::DedicatedId::Codex,
            Self::Claude => crate::registry::DedicatedId::Claude,
            Self::Grok => crate::registry::DedicatedId::Grok,
            Self::Antigravity => crate::registry::DedicatedId::Antigravity,
            Self::Gemini => crate::registry::DedicatedId::Gemini,
            Self::OpenCode => crate::registry::DedicatedId::OpenCode,
            Self::Pi => crate::registry::DedicatedId::Pi,
            Self::DeepSeek => crate::registry::DedicatedId::DeepSeek,
            Self::Qoder => crate::registry::DedicatedId::Qoder,
            Self::MiniMax => crate::registry::DedicatedId::MiniMax,
            Self::Kimi => crate::registry::DedicatedId::Kimi,
        }
    }
    pub fn database(self) -> &'static str {
        crate::registry::hooks_for_dedicated(self.dedicated()).jobs_db
    }
    pub fn cli(self) -> &'static str {
        crate::registry::hooks_for_dedicated(self.dedicated()).cli
    }
    pub const fn label(self) -> &'static str {
        match self {
            Self::Codex => "Codex",
            Self::Claude => "Claude",
            Self::Grok => "Grok",
            Self::Antigravity => "Antigravity",
            Self::Gemini => "Gemini",
            Self::OpenCode => "OpenCode",
            Self::Pi => "Pi",
            Self::DeepSeek => "DeepSeek",
            Self::Qoder => "Qoder",
            Self::MiniMax => "MiniMax",
            Self::Kimi => "Kimi",
        }
    }
}

pub(crate) trait JobRunner: Send + Sync {
    fn run(
        &self,
        cwd: &str,
        text: &str,
        stop: &dyn Fn() -> bool,
        emit: &mut dyn FnMut(TurnStreamEvent),
    ) -> Result<String>;
    fn run_restricted(
        &self,
        cwd: &str,
        text: &str,
        stop: &dyn Fn() -> bool,
        emit: &mut dyn FnMut(TurnStreamEvent),
    ) -> Result<String> {
        self.run(cwd, text, stop, emit)
    }
}

pub(crate) trait FollowupCancel {
    fn begin(&self, session_id: &str);
    fn end(&self);
    fn stopped(&self) -> bool;
}

pub(crate) struct Jobs {
    kind: JobKind,
    runner: Arc<dyn JobRunner>,
    dir: PathBuf,
    b: BoundIdentity,
    projects: HashMap<String, String>,
    scrubber: OutboundScrubber,
    replies: Mutex<std::collections::VecDeque<(String, String, String)>>,
    live: Mutex<Option<(ScheduleConnection, ConnectionGuard)>>,
    scheduler_lock: Mutex<Option<std::fs::File>>,
    clock: Mutex<Option<i64>>,
}
impl Jobs {
    pub(crate) fn new(
        kind: JobKind,
        runner: Arc<dyn JobRunner>,
        dir: PathBuf,
        scrubber: OutboundScrubber,
        projects: HashMap<String, String>,
    ) -> Result<Self> {
        let b = BoundIdentity::load_from_dir(&dir)?;
        Ok(Self {
            kind,
            runner,
            dir,
            b,
            projects,
            scrubber,
            replies: Mutex::default(),
            live: Mutex::default(),
            scheduler_lock: Mutex::default(),
            clock: Mutex::default(),
        })
    }
    pub(crate) fn now_ms(&self) -> i64 {
        self.clock.lock().unwrap().unwrap_or_else(time::now)
    }
    #[cfg(test)]
    pub(crate) fn set_now(&self, now: i64) {
        *self.clock.lock().unwrap() = Some(now);
    }
    pub(crate) fn allow_attachment(&self, cwd: &str) -> bool {
        if instance_blocked(&self.dir) {
            return false;
        }
        let Ok(root) = canonical(cwd) else {
            return false;
        };
        self.identity().is_ok()
            && self
                .live
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|(_, g)| g.connected())
            && self.projects.values().any(|p| p == &root)
            && inspection::current_attachment(&self.dir, &root)
    }
    pub(crate) fn run_readonly(
        &self,
        project: &str,
        session: &str,
        text: &str,
        cancel: &dyn FollowupCancel,
        emit: &mut dyn FnMut(TurnStreamEvent),
    ) -> Result<String> {
        let root = self.projects.get(project).ok_or_else(error)?;
        let valid = || {
            self.identity().is_ok()
                && crate::service::current_spec(&self.dir).is_some_and(|spec| {
                    spec.grants().iter().any(|g| {
                        g.project_id == project
                            && canonical(&g.host_dir).as_ref().ok() == Some(root)
                    })
                })
        };
        if !valid() {
            return Err(error());
        }
        cancel.begin(session);
        let result = self
            .runner
            .run_restricted(root, text, &|| cancel.stopped() || !valid(), emit);
        cancel.end();
        result
    }
    pub(crate) fn identity(&self) -> Result<BoundIdentity> {
        if instance_blocked(&self.dir) {
            return Err(error());
        }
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
    fn open(&self) -> Result<Connection> {
        open(&self.dir, self.kind)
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
            && inspection::current_task(&self.dir, t)
    }
    pub(crate) fn schedule(&self, a: &ScheduleAuthority, m: &str, p: Value) -> Reply {
        let s = self.scope(&a.connection).map_err(|_| DENIED)?;
        if !a.live() || a.hub_url != self.b.hub_url {
            return Err(DENIED);
        }
        let mut db = self.open().map_err(|_| BUSY)?;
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

pub(crate) fn tasks_cli(
    kind: JobKind,
    dir: PathBuf,
    args: &[String],
) -> std::result::Result<(), String> {
    let (root, instance, args) = take_cli_flags(dir, args)?;
    if !matches!(args.as_slice(), [a] if a == "list")
        && !matches!(args.as_slice(), [a, _] if a == "enable" || a == "pause")
    {
        return Err(format!(
            "用法：atlink {} list | enable <id> | pause <id> [--state-dir <目录>] [--instance-key <key>]",
            kind.cli()
        ));
    }
    let dir = resolve_job_dir(&root, instance.as_deref()).map_err(|_| {
        "存在多个实例时必须指定 --instance-key，且面板与命令行读取同一实例任务库".to_string()
    })?;
    local(kind, &dir, &args, None).map(|_| ()).map_err(|_| {
        format!(
            "请核对当前绑定、任务编号、状态、时间和项目目录，先运行 {} list",
            kind.cli()
        )
    })
}

/// 本机连接页仅能操作当前映射的项目，启停必须匹配刚刚展示的版本。
pub(crate) fn panel_tasks(kind: JobKind, dir: &Path, root: &str, path: &str) -> Result<Value> {
    panel_tasks_for(kind, dir, None, root, path)
}

pub(crate) fn panel_tasks_for(
    kind: JobKind,
    dir: &Path,
    instance_key: Option<&str>,
    root: &str,
    path: &str,
) -> Result<Value> {
    let dir = resolve_job_dir(dir, instance_key)?;
    let parts = path.split('/').collect::<Vec<_>>();
    let root = canonical(root)?;
    match parts.as_slice() {
        ["list"] => local(kind, &dir, &["list".into()], Some((&root, 0))),
        [action @ ("enable" | "pause" | "reject"), id, rev] => local(
            kind,
            &dir,
            &[action.to_string(), id.to_string()],
            Some((&root, rev.parse().map_err(|_| error())?)),
        ),
        _ => Err(error()),
    }
}

fn local(kind: JobKind, dir: &Path, args: &[String], panel: Option<(&str, u64)>) -> Result<Value> {
    let b = BoundIdentity::load_from_dir(dir)?;
    let mut db = open(dir, kind)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let s = Scope::new(dir, &b)?;
    let tasks = load(&tx, &s.key)?;
    let visible = |t: &&Task| {
        t.phase != "deleted"
            && panel.is_none_or(|(root, _)| t.root == root && inspection::current_task(dir, t))
    };
    if args[0] == "list" && panel.is_some() {
        let rows = tasks
            .iter()
            .filter(visible)
            .map(|t| inspection::task_row(&tx, &s.key, t))
            .collect::<Result<Vec<_>>>()?;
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
            || !inspection::current_task(dir, &t)
            || t.used >= t.limit()
            || canonical(&t.root)? != t.root
        {
            return Err(error());
        }
        let (floor, version) = s.ledger.activity_fence(&s.target, &t.id)?;
        t.epoch = t.epoch.checked_add(1).ok_or_else(error)?.max(floor);
        t.version = version;
        t.next = Some(time::next(&t.d.time, time::now()).ok_or_else(error)?);
        t.phase = "enabled".into();
        t.run.clear();
    } else if args[0] == "reject" && t.phase == "draft" && panel.is_some() {
        t.phase = "deleted".into();
        t.d.instruction.clear();
    } else if args[0] == "pause" && t.phase == "enabled" {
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

pub(crate) fn error() -> ClientError {
    ClientError::Backend("本地 Agent 会话不可用、忙碌或项目不匹配，请刷新后重试".into())
}
fn canonical(dir: &str) -> Result<String> {
    let path = Path::new(dir);
    if !path.is_absolute() || !path.is_dir() {
        return Err(error());
    }
    let real = path.canonicalize().map_err(|_| error())?;
    #[cfg(windows)]
    if let Some(drive) = real
        .to_str()
        .and_then(|s| s.strip_prefix(r"\\?\"))
        .filter(|s| s.as_bytes().get(1) == Some(&b':'))
    {
        return Ok(drive.into());
    }
    Ok(real.to_str().ok_or_else(error)?.into())
}
