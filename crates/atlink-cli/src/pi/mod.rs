//! Pi (`pi --mode rpc`) 官方 JSONL RPC 适配。只接受本机显式映射的项目。
mod controls;
mod history;
use crate::acp_runtime::native::Selection;
mod rpc;
mod runner;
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
use rpc::Rpc;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

type Result<T> = std::result::Result<T, ClientError>;
fn error() -> ClientError {
    ClientError::Backend("Pi 会话不可用、忙碌或项目不匹配，请刷新后重试".into())
}
fn field<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
    v[key].as_str().filter(|s| !s.is_empty()).ok_or_else(error)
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
fn default_pi_agent_dir() -> Option<PathBuf> {
    std::env::var_os("PI_CODING_AGENT_DIR")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .or_else(|| std::env::var_os("USERPROFILE"))
                .map(|d| PathBuf::from(d).join(".pi").join("agent"))
        })
        .filter(|p| p.is_absolute())
}

pub fn tasks_cli(dir: PathBuf, args: &[String]) -> std::result::Result<(), String> {
    agent_jobs::tasks_cli(JobKind::Pi, dir, args)
}
pub fn panel_tasks(dir: &Path, root: &str, path: &str) -> Result<Value> {
    agent_jobs::panel_tasks(JobKind::Pi, dir, root, path)
}

struct Config {
    jobs: Option<Arc<agent_jobs::Jobs>>,
    deliveries: Option<history::Deliveries>,
    program: String,
    args: Vec<String>,
    agent_dir: Option<PathBuf>,
    projects: HashMap<String, String>,
    history: bool,
    allow_loopback: bool,
    empty: Mutex<HashMap<String, String>>,
}
impl Config {
    fn open(&self, cwd: &str) -> Result<Rpc> {
        let mut args = self.args.clone();
        if !args.windows(2).any(|w| w == ["--mode", "rpc"]) {
            args.push("--mode".into());
            args.push("rpc".into());
        }
        Rpc::spawn(&self.program, &args, cwd, &[])
    }
    fn allowed(&self, cwd: &str) -> Result<String> {
        let path = canonical(cwd)?;
        self.projects
            .values()
            .find(|v| ***v == path)
            .cloned()
            .ok_or_else(error)
    }
}
#[derive(Default)]
struct Cancel(
    Mutex<Option<(String, bool)>>,
    crate::acp_runtime::steer::Steering,
);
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
    fn steer_turn(&self, params: Value) -> Result<Value> {
        if self.stopped() {
            return Err(ClientError::Backend("cancelled".into()));
        }
        self.1.submit(params)
    }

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

pub struct PiBackend {
    cfg: Arc<Config>,
    rpc: Option<(String, Rpc)>,
    routes: HashMap<String, String>,
    session_files: HashMap<String, PathBuf>,
    selected: HashMap<String, String>,
    turn_counts: HashMap<String, u64>,
    cancel: Arc<Cancel>,
}
impl PiBackend {
    pub fn new(
        program: &str,
        args: &[String],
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
        Ok(Self {
            cfg: Arc::new(Config {
                jobs: None,
                deliveries: None,
                program: program.into(),
                args: args.to_vec(),
                agent_dir: default_pi_agent_dir(),
                projects: paths,
                history,
                allow_loopback: false,
                empty: Mutex::default(),
            }),
            rpc: None,
            routes: HashMap::new(),
            session_files: HashMap::new(),
            selected: HashMap::new(),
            turn_counts: HashMap::new(),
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
        dir: PathBuf,
        scrubber: atlink_core::OutboundScrubber,
    ) -> Result<Self> {
        if self.cfg.history {
            let job_runner = runner::Runner::new(&self.cfg.program, &self.cfg.args);
            let deliveries = history::Deliveries::open(&dir)?;
            let cfg = Arc::get_mut(&mut self.cfg).ok_or_else(error)?;
            cfg.jobs = Some(Arc::new(agent_jobs::Jobs::new(
                JobKind::Pi,
                Arc::new(job_runner),
                dir,
                scrubber,
                cfg.projects.clone(),
            )?));
            cfg.deliveries = Some(deliveries);
        }
        Ok(self)
    }
    #[cfg(test)]
    fn with_agent_dir(mut self, dir: PathBuf) -> Self {
        Arc::get_mut(&mut self.cfg).unwrap().agent_dir = Some(dir);
        self
    }
    fn default_cwd(&self) -> Result<String> {
        self.cfg.projects.values().next().cloned().ok_or_else(error)
    }
    fn rpc_for(&mut self, cwd: &str) -> Result<&mut Rpc> {
        let needs_restart = match &mut self.rpc {
            Some((cur_cwd, rpc)) => cur_cwd != cwd || rpc.exited(),
            None => true,
        };
        if needs_restart {
            if self.rpc.is_some() {
                self.rpc = None;
                self.cfg.empty.lock().unwrap().clear();
            }
            self.rpc = Some((cwd.to_owned(), self.cfg.open(cwd)?));
        }
        self.rpc.as_mut().map(|(_, r)| r).ok_or_else(error)
    }
    fn bind(&mut self, cwd: String, id: String) -> Result<Value> {
        if self.routes.get(&id).is_some_and(|old| old != &cwd) {
            return Err(error());
        }
        self.routes.insert(id.clone(), cwd.clone());
        self.selected.insert(cwd, id.clone());
        Ok(json!({"sessionId":id}))
    }
    fn locate_session_file(&mut self, id: &str, cwd: &str) -> Result<Option<(PathBuf, u64)>> {
        if let Some(agent_dir) = self.cfg.agent_dir.as_deref() {
            for item in history::scan_sessions(agent_dir, cwd)? {
                self.session_files
                    .insert(item.meta.session_id.clone(), item.path.clone());
                if item.meta.session_id == id {
                    return Ok(Some((item.path, item.meta.turns)));
                }
            }
        }
        Ok(self
            .session_files
            .get(id)
            .cloned()
            .map(|path| (path, self.turn_counts.get(id).copied().unwrap_or(0))))
    }
    fn ensure_active(&mut self, id: &str, cwd: &str) -> Result<u64> {
        let already = self
            .rpc_for(cwd)?
            .session_id
            .as_deref()
            .is_some_and(|cur| cur == id);
        if !already {
            let Some((path, turns)) = self.locate_session_file(id, cwd)? else {
                return Err(error());
            };
            let path_str = path.to_str().ok_or_else(error)?;
            let resp = self
                .rpc_for(cwd)?
                .call("switch_session", json!({"sessionPath": path_str}))?;
            if resp["cancelled"] == true {
                return Err(error());
            }
            let state = self.rpc_for(cwd)?.refresh_state()?;
            if state.0.as_deref() != Some(id) {
                return Err(error());
            }
            self.turn_counts.insert(id.into(), turns);
        }
        Ok(self.turn_counts.get(id).copied().unwrap_or(0))
    }
    fn run_normal(
        &mut self,
        p: &Value,
        id: &str,
        cwd: &str,
        emit: &mut dyn FnMut(TurnStreamEvent),
    ) -> Result<String> {
        let turn_index = self.ensure_active(id, cwd)?;
        let mut params = turn::input(p)?;
        let delivery = p["_meta"]["cn.at/deliveryId"]
            .as_str()
            .or_else(|| p["deliveryId"].as_str());
        let jobs = self.cfg.jobs.clone();
        let _file = if let Some(offer) = p["_meta"].get(CAP_ATTACHMENTS) {
            let jobs = jobs.as_ref().ok_or_else(error)?;
            Some(files::receive(
                jobs,
                offer,
                delivery.ok_or_else(error)?,
                cwd,
                self.cfg.allow_loopback,
                &mut params,
            )?)
        } else {
            None
        };
        let cancel = self.cancel.clone();
        let rpc = self
            .rpc
            .as_mut()
            .filter(|(c, _)| c == cwd)
            .map(|(_, r)| r)
            .ok_or_else(error)?;
        let outcome = turn::run(rpc, params, &cancel.1, || cancel.stopped(), emit)?;
        let result = outcome.reason;
        if outcome.started {
            self.turn_counts.insert(id.into(), turn_index + 1);
        }
        if result == "end_turn" {
            if let (Some(delivery), Some(store)) = (delivery, self.cfg.deliveries.as_ref()) {
                store.record(id, turn_index, delivery)?;
            }
            self.cfg.empty.lock().unwrap().remove(id);
        } else if result == "cancelled"
            && outcome.started
            && let Some(store) = self.cfg.deliveries.as_ref()
        {
            store.hide(id, turn_index)?;
        }
        Ok(result)
    }
}

impl AgentBackend for PiBackend {
    fn initialize(&mut self, _: Value) -> Result<Value> {
        let cwd = self.default_cwd()?;
        let _ = self.rpc_for(&cwd)?;
        let enabled = self.cfg.jobs.is_some();
        let history = self.cfg.history;
        Ok(json!({
            "protocolVersion": 1,
            "agentInfo": crate::registry::DedicatedId::Pi.agent_info(),
            "agentCapabilities": {
                "loadSession": true,
                "promptCapabilities": {"image": true, "embeddedContext": false},
                "_meta": {
                    (atlink_core::wire::ext::CAP_TURN_STEER):true,(atlink_core::wire::ext::CAP_SESSION_CONTROLS):true,CAP_DELIVERY_FINALIZED: true,
                    CAP_FRAME_CHUNK: true,
                    CAP_SESSION_RESUME: true,
                    CAP_SESSIONS_LIST: true,
                    CAP_PROJECTS_LIST: true,
                    CAP_SESSION_HISTORY: history,
                    CAP_ATTACHMENTS: enabled,
                    CAP_ACTIVITY_PUBLISH: enabled,
                    CAP_SCHEDULES_DRAFT: enabled,
                    CAP_BRIEFINGS_FOLLOWUP: enabled,
                }
            }
        }))
    }
    fn session_controls(&mut self, project_id: &str, session_id: &str) -> Result<Value> {
        self.controls(project_id, session_id)
    }
    fn set_session_control(&mut self, params: Value) -> Result<Value> {
        let p: atlink_core::wire::ext::SetSessionControl = serde_json::from_value(params)?;
        let snapshot = self.controls(&p.project_id, &p.session_id)?;
        let mut sel = Selection::default();
        sel.set(&p, &snapshot)?;
        let cwd = self.routes.get(&p.session_id).cloned().ok_or_else(error)?;
        let rpc = self.rpc_for(&cwd)?;
        if let Some(model) = sel.model {
            let (provider, id) = model.split_once('/').ok_or_else(error)?;
            rpc.call("set_model", json!({"provider":provider,"modelId":id}))?;
        } else if let Some(level) = sel.effort {
            rpc.call("set_thinking_level", json!({"level":level}))?;
        } else {
            return Err(error());
        }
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
            return self.load_or_resume_session(
                "session/load",
                json!({"cwd":cwd,"sessionId":id,"mcpServers":[]}),
            );
        }
        let resp = self.rpc_for(&cwd)?.call("new_session", json!({}))?;
        if resp["cancelled"] == true {
            return Err(error());
        }
        let (session_id, session_file) = self.rpc_for(&cwd)?.refresh_state()?;
        let id = session_id.ok_or_else(error)?;
        if let Some(file) = session_file {
            self.session_files.insert(id.clone(), PathBuf::from(file));
        }
        self.turn_counts.insert(id.clone(), 0);
        self.cfg
            .empty
            .lock()
            .unwrap()
            .insert(id.clone(), cwd.clone());
        self.bind(cwd, id)
    }
    fn load_or_resume_session(&mut self, method: &str, p: Value) -> Result<Value> {
        let cwd = self.cfg.allowed(field(&p, "cwd")?)?;
        let id = field(&p, "sessionId")?.to_owned();
        if !matches!(method, "session/load" | "session/resume") {
            return Err(error());
        }
        if self.routes.get(&id).is_some_and(|old| old != &cwd) {
            return Err(error());
        }
        if self.cfg.empty.lock().unwrap().get(&id) == Some(&cwd)
            && self.rpc_for(&cwd)?.session_id.as_deref() == Some(id.as_str())
        {
            return self.bind(cwd, id);
        }
        let count = self.ensure_active(&id, &cwd)?;
        let mut empty = self.cfg.empty.lock().unwrap();
        if count == 0 {
            empty.insert(id.clone(), cwd.clone());
        } else {
            empty.remove(&id);
        }
        drop(empty);
        self.bind(cwd, id)
    }
    fn list_sessions(&mut self, cwd: &str) -> Result<Option<Vec<SessionMetadata>>> {
        let cwd = self.cfg.allowed(cwd)?;
        let mut sessions = vec![];
        if let Some(agent_dir) = self.cfg.agent_dir.as_deref() {
            for item in history::scan_sessions(agent_dir, &cwd)? {
                self.session_files
                    .insert(item.meta.session_id.clone(), item.path);
                sessions.push(item.meta);
            }
        }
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
        for session in &mut sessions {
            session.is_active = self.selected.get(&cwd) == Some(&session.session_id);
            if self
                .routes
                .get(&session.session_id)
                .is_some_and(|path| path != &cwd)
            {
                return Err(error());
            }
            self.routes.insert(session.session_id.clone(), cwd.clone());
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
        p: Value,
        emit: &mut dyn FnMut(TurnStreamEvent),
        _permission: PermissionRequester<'_>,
    ) -> Result<String> {
        let id = field(&p, "sessionId")?.to_owned();
        if let Some(target) = p["_meta"].get(CAP_BRIEFINGS_FOLLOWUP) {
            let jobs = self.cfg.jobs.as_ref().ok_or_else(error)?;
            return jobs.follow(target, &p, self.cancel.as_ref(), emit);
        }
        let cwd = self.routes.get(&id).cloned().ok_or_else(error)?;
        self.cancel.begin(&id);
        let result = self.run_normal(&p, &id, &cwd, emit);
        self.cancel.end();
        if result.is_err() {
            self.cfg.empty.lock().unwrap().clear();
            self.rpc = None;
        }
        result
    }
}
