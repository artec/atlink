//! Claude Code 原生 CLI。每次调用显式指定项目与 UUID，禁止隐式续接最近一次会话。
mod controls;
mod history;
use crate::acp_runtime::native::Selection;
#[cfg(test)]
mod tests;
mod turn;
use crate::acp_runtime::files;
use crate::agent_jobs::{self, FollowupCancel, JobKind};
use atlink_client::{
    AgentBackend, CancelHandle, ClientError, PermissionRequester, TurnStreamEvent,
    backend::{ControlHandle, ScheduleAuthority},
};
use atlink_core::{
    SessionMetadata,
    wire::{
        CAP_DELIVERY_FINALIZED, CAP_FRAME_CHUNK, CAP_PROJECTS_LIST, CAP_SESSION_RESUME,
        CAP_SESSIONS_LIST,
        ext::{
            CAP_ACTIVITY_PUBLISH, CAP_ATTACHMENTS, CAP_BRIEFINGS_FOLLOWUP, CAP_SCHEDULES_DRAFT,
            CAP_SESSION_HISTORY, HistoryPage, HistoryRequest, HistoryTurn,
        },
    },
};
use std::path::PathBuf;

use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::Path,
    sync::{Arc, Mutex},
};

type Result<T> = std::result::Result<T, ClientError>;
fn error() -> ClientError {
    ClientError::Backend("Claude 会话不可用、忙碌或项目不匹配，请刷新后重试".into())
}
fn field<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
    v[key].as_str().filter(|s| !s.is_empty()).ok_or_else(error)
}
// 实时结果和磁盘历史必须使用同一套正常结束条件。
fn completed(message: &Value) -> bool {
    matches!(
        message["stop_reason"].as_str(),
        Some("end_turn" | "stop_sequence")
    )
}
fn claude_home() -> Result<PathBuf> {
    std::env::var_os("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .or_else(|| std::env::var_os("USERPROFILE"))
                .map(|d| PathBuf::from(d).join(".claude"))
        })
        .filter(|p| p.is_absolute())
        .ok_or_else(error)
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
pub fn tasks_cli(dir: std::path::PathBuf, args: &[String]) -> std::result::Result<(), String> {
    agent_jobs::tasks_cli(JobKind::Claude, dir, args)
}
pub fn panel_tasks(dir: &Path, root: &str, path: &str) -> Result<Value> {
    agent_jobs::panel_tasks(JobKind::Claude, dir, root, path)
}

struct Config {
    jobs: Option<Arc<agent_jobs::Jobs>>,
    deliveries: Option<history::Deliveries>,
    program: String,
    home: PathBuf,
    projects: HashMap<String, String>,
    history: bool,
    allow_loopback: bool,
    empty: Mutex<HashMap<String, String>>,
}
impl Config {
    fn allowed(&self, cwd: &str) -> Result<String> {
        let path = canonical(cwd)?;
        self.projects
            .values()
            .find(|v| **v == path)
            .cloned()
            .ok_or_else(error)
    }
}
#[derive(Default)]
struct Cancel(Mutex<Option<(String, bool)>>);
impl Cancel {
    fn stopped(&self) -> bool {
        self.0
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|(_, flag)| *flag)
    }
}
impl CancelHandle for Cancel {
    fn cancel_session(&self, id: &str) {
        if let Some((session, flag)) = &mut *self.0.lock().unwrap()
            && session == id
        {
            *flag = true;
        }
    }
}
impl FollowupCancel for Cancel {
    fn begin(&self, session_id: &str) {
        *self.0.lock().unwrap() = Some((session_id.into(), false));
    }
    fn end(&self) {
        *self.0.lock().unwrap() = None;
    }
    fn stopped(&self) -> bool {
        Cancel::stopped(self)
    }
}

pub struct ClaudeBackend {
    cfg: Arc<Config>,
    routes: HashMap<String, String>,
    selected: HashMap<String, String>,
    settings: HashMap<String, Selection>,
    catalog: HashMap<String, crate::acp_runtime::native::Catalog>,

    cancel: Arc<Cancel>,
}
impl ClaudeBackend {
    pub fn new(projects: &[(String, String)], history: bool) -> Result<Self> {
        Self::with_program("claude", projects, history)
    }

    /// 使用已保存的程序路径启动。绝对路径不依赖 GUI 进程的 PATH。
    pub fn with_program(
        program: &str,
        projects: &[(String, String)],
        history: bool,
    ) -> Result<Self> {
        let mut paths = HashMap::new();
        for (id, path) in projects {
            if paths.insert(id.clone(), canonical(path)?).is_some() {
                return Err(error());
            }
        }
        if paths.is_empty() {
            return Err(error());
        }
        let program = if program.trim().is_empty() {
            "claude".into()
        } else {
            program.to_string()
        };
        Ok(Self {
            cfg: Arc::new(Config {
                jobs: None,
                deliveries: None,
                program,
                home: claude_home()?,
                projects: paths,
                history,
                allow_loopback: false,
                empty: Mutex::default(),
            }),
            routes: HashMap::new(),
            selected: HashMap::new(),
            settings: HashMap::new(),
            catalog: Default::default(),
            cancel: Arc::default(),
        })
    }
    pub fn with_loopback(mut self, allow_loopback: bool) -> Self {
        if let Some(cfg) = Arc::get_mut(&mut self.cfg) {
            cfg.allow_loopback = allow_loopback;
        }
        self
    }
    pub fn with_state(
        mut self,
        dir: std::path::PathBuf,
        scrubber: atlink_core::OutboundScrubber,
    ) -> Result<Self> {
        if self.cfg.history {
            let job_runner = turn::Runner(self.cfg.program.clone());
            let deliveries = history::Deliveries::open(&dir)?;
            let cfg = Arc::get_mut(&mut self.cfg).ok_or_else(error)?;
            cfg.jobs = Some(Arc::new(agent_jobs::Jobs::new(
                JobKind::Claude,
                Arc::new(job_runner),
                dir,
                scrubber,
                cfg.projects.clone(),
            )?));
            cfg.deliveries = Some(deliveries);
        }
        Ok(self)
    }
    fn bind(&mut self, cwd: String, id: String) -> Result<Value> {
        if self.routes.get(&id).is_some_and(|old| old != &cwd) {
            return Err(error());
        }
        self.routes.insert(id.clone(), cwd.clone());
        self.selected.insert(cwd, id.clone());
        Ok(json!({"sessionId":id}))
    }
}
impl AgentBackend for ClaudeBackend {
    fn initialize(&mut self, _: Value) -> Result<Value> {
        let status = std::process::Command::new(&self.cfg.program)
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()?;
        if !status.success() {
            return Err(error());
        }
        Ok(
            json!({"protocolVersion":1,"agentInfo":crate::registry::DedicatedId::Claude.agent_info(),
 "agentCapabilities":{"loadSession":true,"_meta":{(atlink_core::wire::ext::CAP_SESSION_CONTROLS):true,CAP_DELIVERY_FINALIZED:true,CAP_FRAME_CHUNK:true,CAP_SESSION_RESUME:true,CAP_PROJECTS_LIST:true,CAP_SESSIONS_LIST:true,CAP_SESSION_HISTORY:self.cfg.history,
 CAP_ATTACHMENTS:self.cfg.jobs.is_some(),CAP_ACTIVITY_PUBLISH:self.cfg.jobs.is_some(),
 CAP_SCHEDULES_DRAFT:self.cfg.jobs.is_some(),CAP_BRIEFINGS_FOLLOWUP:self.cfg.jobs.is_some()}}}),
        )
    }
    fn session_controls(&mut self, project_id: &str, session_id: &str) -> Result<Value> {
        self.controls(project_id, session_id)
    }
    fn set_session_control(&mut self, params: Value) -> Result<Value> {
        let p: atlink_core::wire::ext::SetSessionControl = serde_json::from_value(params)?;
        let snapshot = self.controls(&p.project_id, &p.session_id)?;
        self.settings
            .get_mut(&p.session_id)
            .ok_or_else(error)?
            .set(&p, &snapshot)?;
        self.controls(&p.project_id, &p.session_id)
    }
    fn control_handle(&self) -> Option<Arc<dyn ControlHandle>> {
        self.cfg
            .history
            .then(|| self.cfg.clone() as Arc<dyn ControlHandle>)
    }
    fn cancel_handle(&self) -> Arc<dyn CancelHandle> {
        self.cancel.clone()
    }
    fn create_session(&mut self, p: Value) -> Result<Value> {
        let cwd = self.cfg.allowed(field(&p, "cwd")?)?;
        if p["_meta"]["cn.at/forceNewSession"] != true
            && let Some(id) = self.selected.get(&cwd).cloned()
        {
            return self.load_or_resume_session("session/load", json!({"cwd":cwd,"sessionId":id}));
        }
        let id = uuid()?;
        self.cfg
            .empty
            .lock()
            .unwrap()
            .insert(id.clone(), cwd.clone());
        self.bind(cwd, id)
    }
    fn load_or_resume_session(&mut self, _: &str, p: Value) -> Result<Value> {
        let cwd = self.cfg.allowed(field(&p, "cwd")?)?;
        let id = field(&p, "sessionId")?;
        if !self.cfg.fresh(id, &cwd) {
            self.cfg.read(&cwd, id, None, || true)?;
        }
        self.bind(cwd, id.into())
    }
    fn list_sessions(&mut self, cwd: &str) -> Result<Option<Vec<SessionMetadata>>> {
        let cwd = self.cfg.allowed(cwd)?;
        let mut sessions = self.cfg.list(&cwd)?;
        for (id, path) in self.cfg.empty.lock().unwrap().iter() {
            if path == &cwd && !sessions.iter().any(|s| s.session_id == *id) {
                sessions.push(SessionMetadata {
                    session_id: id.clone(),
                    title: None,
                    last_activity_ms: 0,
                    turns: 0,
                    is_active: false,
                });
            }
        }
        for s in &mut sessions {
            s.is_active = self.selected.get(&cwd) == Some(&s.session_id);
            if self
                .routes
                .get(&s.session_id)
                .is_some_and(|path| path != &cwd)
            {
                return Err(error());
            }
            self.routes.insert(s.session_id.clone(), cwd.clone());
        }
        Ok(Some(sessions))
    }
    fn run_readonly(
        &mut self,
        project: &str,
        session: &str,
        text: &str,
        emit: &mut dyn FnMut(TurnStreamEvent),
    ) -> std::result::Result<String, ClientError> {
        let jobs = self
            .cfg
            .jobs
            .as_ref()
            .ok_or_else(|| ClientError::Backend("readonly_unavailable".into()))?;
        jobs.run_readonly(project, session, text, self.cancel.as_ref(), emit)
    }
    fn run_prompt(
        &mut self,
        mut p: Value,
        emit: &mut dyn FnMut(TurnStreamEvent),
        permission: PermissionRequester<'_>,
    ) -> Result<String> {
        let id = field(&p, "sessionId")?.to_owned();
        if let Some(target) = p["_meta"].get(CAP_BRIEFINGS_FOLLOWUP) {
            return self.cfg.jobs.as_ref().ok_or_else(error)?.follow(
                target,
                &p,
                self.cancel.as_ref(),
                emit,
            );
        }
        let cwd = self.routes.get(&id).ok_or_else(error)?;
        self.cancel.begin(&id);
        let options = self.settings.get(&id).cloned().unwrap_or_default();
        let result = self
            .cfg
            .prompt((&id, cwd), &mut p, &self.cancel, options, emit, permission);
        self.cancel.end();
        result
    }
}

fn uuid() -> Result<String> {
    let mut s = atlink_client::generate_random_hex_id(16)?;
    let variant = usize::from_str_radix(&s[16..17], 16).map_err(|_| error())? & 3;
    s.replace_range(12..13, "4");
    s.replace_range(16..17, &"89ab"[variant..variant + 1]);
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &s[..8],
        &s[8..12],
        &s[12..16],
        &s[16..20],
        &s[20..]
    ))
}
impl Config {
    fn fresh(&self, id: &str, cwd: &str) -> bool {
        if !self.empty.lock().unwrap().get(id).is_some_and(|v| v == cwd) {
            return false;
        }
        // 首次写盘可能晚于进程退出。发现文件后，即使日志损坏也必须走归属校验。
        if let Ok(dir) = self.folder(cwd)
            && !matches!(dir.join(format!("{id}.jsonl")).symlink_metadata(), Err(e) if e.kind()==std::io::ErrorKind::NotFound)
        {
            self.empty.lock().unwrap().remove(id);
            return false;
        }
        true
    }
    fn prompt(
        &self,
        target: (&str, &str),
        p: &mut Value,
        cancel: &Cancel,
        options: Selection,
        emit: &mut dyn FnMut(TurnStreamEvent),
        permission: PermissionRequester<'_>,
    ) -> Result<String> {
        let (id, cwd) = target;
        let first = self.fresh(id, cwd);
        if cancel.stopped() || self.allowed(cwd)? != cwd {
            return Err(error());
        }
        p["prompt"] = Value::Array(files::prompt_blocks(p)?);
        let delivery = field(&p["_meta"], "cn.at/deliveryId")
            .or_else(|_| field(p, "deliveryId"))
            .ok()
            .map(str::to_owned);
        if !first && p["_meta"].get(CAP_ATTACHMENTS).is_some() {
            self.read(cwd, id, None, || !cancel.stopped())?;
        }
        let _copy = if let Some(offer) = p["_meta"].get(CAP_ATTACHMENTS).cloned() {
            files::receive(
                self.jobs.as_ref().ok_or_else(error)?,
                &offer,
                delivery.as_deref().ok_or_else(error)?,
                cwd,
                self.allow_loopback,
                p,
            )?
        } else {
            None
        };
        if !first {
            self.read(cwd, id, None, || !cancel.stopped())?;
        }
        let uid = uuid()?;
        if let (Some(db), Some(d)) = (&self.deliveries, delivery) {
            db.save(cwd, id, &uid, &d)?
        }
        let request = turn::Request {
            cwd,
            id,
            first,
            readonly: false,
            options,
            uid,
            content: turn::input(p)?,
        };
        let out = request.run(&self.program, &|| cancel.stopped(), emit, permission);
        if matches!(out.as_deref(), Ok("end_turn")) || self.read(cwd, id, None, || true).is_ok() {
            self.empty.lock().unwrap().remove(id);
        }
        out
    }
}
