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
pub(crate) mod runtime;
mod time;
use db::*;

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
    pub const fn database(self) -> &'static str {
        match self {
            Self::Codex => "codex-jobs.sqlite",
            Self::Claude => "claude-jobs.sqlite",
            Self::Grok => "grok-jobs.sqlite",
            Self::Antigravity => "agy-jobs.sqlite",
            Self::Gemini => "gemini-jobs.sqlite",
            Self::OpenCode => "opencode-jobs.sqlite",
            Self::Pi => "pi-jobs.sqlite",
            Self::DeepSeek => "deepseek-jobs.sqlite",
            Self::Qoder => "qoder-jobs.sqlite",
            Self::MiniMax => "minimax-jobs.sqlite",
            Self::Kimi => "kimi-jobs.sqlite",
        }
    }
    pub const fn cli(self) -> &'static str {
        match self {
            Self::Codex => "codex-tasks",
            Self::Claude => "claude-tasks",
            Self::Grok => "grok-tasks",
            Self::Antigravity => "agy-tasks",
            Self::Gemini => "gemini-tasks",
            Self::OpenCode => "opencode-tasks",
            Self::Pi => "pi-tasks",
            Self::DeepSeek => "deepseek-tasks",
            Self::Qoder => "qoder-tasks",
            Self::MiniMax => "minimax-tasks",
            Self::Kimi => "kimi-tasks",
        }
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
        })
    }
    pub(crate) fn identity(&self) -> Result<BoundIdentity> {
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
    mut dir: PathBuf,
    args: &[String],
) -> std::result::Result<(), String> {
    let args = match args {
        [rest @ .., flag, path] if flag == "--state-dir" => {
            dir = path.into();
            rest
        }
        _ => args,
    };
    if !matches!(args,[a] if a=="list") && !matches!(args,[a,_] if a=="enable"||a=="pause") {
        return Err(format!(
            "用法：atlink {} list | enable <id> | pause <id> [--state-dir <目录>]",
            kind.cli()
        ));
    }
    local(kind, &dir, args, None).map(|_| ()).map_err(|_| {
        format!(
            "请核对当前绑定、任务编号、状态、时间和项目目录，先运行 {} list",
            kind.cli()
        )
    })
}

/// 本机连接页仅能操作当前映射的项目，启停必须匹配刚刚展示的版本。
pub(crate) fn panel_tasks(kind: JobKind, dir: &Path, root: &str, path: &str) -> Result<Value> {
    let parts = path.split('/').collect::<Vec<_>>();
    let root = canonical(root)?;
    match parts.as_slice() {
        ["list"] => local(kind, dir, &["list".into()], Some((&root, 0))),
        [action @ ("enable" | "pause"), id, rev] => local(
            kind,
            dir,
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
