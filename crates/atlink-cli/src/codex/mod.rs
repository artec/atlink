//! Codex 官方 app-server stdio 适配。只接受本机显式映射的项目。
mod files;
use crate::agent_jobs::{self, FollowupCancel, JobKind};
use atlink_core::wire::ext::{
    CAP_ACTIVITY_PUBLISH, CAP_ATTACHMENTS, CAP_BRIEFINGS_FOLLOWUP, CAP_SCHEDULES_DRAFT,
};
mod controls;
mod history;
use crate::acp_runtime::native::Selection;
mod rpc;
mod runner;
mod turn;

pub fn tasks_cli(dir: std::path::PathBuf, args: &[String]) -> std::result::Result<(), String> {
    agent_jobs::tasks_cli(JobKind::Codex, dir, args)
}
pub fn panel_tasks(dir: &Path, root: &str, path: &str) -> agent_jobs::Result<Value> {
    agent_jobs::panel_tasks(JobKind::Codex, dir, root, path)
}
use atlink_client::{
    AgentBackend, CancelHandle, ClientError, PermissionRequester, TurnStreamEvent,
    backend::{ControlHandle, ScheduleAuthority},
};
use atlink_core::{
    SessionMetadata,
    wire::{
        CAP_DELIVERY_FINALIZED, CAP_FRAME_CHUNK, CAP_PROJECTS_LIST, CAP_SESSION_RESUME,
        CAP_SESSIONS_LIST,
        ext::{CAP_SESSION_HISTORY, HistoryPage, HistoryRequest, HistoryTurn},
    },
};
use rpc::Rpc;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::Path,
    sync::{Arc, Mutex},
};
/// 只检测本机控制套接字，不启动或改写用户的守护进程。
pub(crate) fn shared_available() -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        rpc::socket_path().is_ok_and(|p| {
            p.symlink_metadata()
                .is_ok_and(|m| m.file_type().is_socket())
        })
    }
    #[cfg(not(unix))]
    {
        false
    }
}

type Result<T> = std::result::Result<T, ClientError>;
fn error() -> ClientError {
    ClientError::Backend("Codex 会话不可用、忙碌或项目不匹配，请刷新后重试".into())
}
fn field<'a>(v: &'a Value, k: &str) -> Result<&'a str> {
    v[k].as_str().filter(|s| !s.is_empty()).ok_or_else(error)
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
struct Config {
    jobs: Option<Arc<agent_jobs::Jobs>>,
    program: String,
    args: Vec<String>,
    projects: HashMap<String, String>,
    history: bool,
    allow_loopback: bool,
    // 首轮前没有磁盘记录。仅当前进程创建且尚未发送的会话可返回空历史。
    empty: Mutex<HashMap<String, String>>,
}
impl Config {
    fn open(&self) -> Result<Rpc> {
        Rpc::spawn(&self.program, &self.args)
    }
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
        if let Some((sid, flag)) = &mut *self.0.lock().unwrap()
            && sid == id
        {
            *flag = true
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
pub struct CodexBackend {
    cfg: Arc<Config>,
    rpc: Option<Rpc>,
    routes: HashMap<String, String>,
    selected: HashMap<String, String>,
    settings: HashMap<String, Selection>,
    catalog: Option<crate::acp_runtime::native::Catalog>,
    cancel: Arc<Cancel>,
}
impl CodexBackend {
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
        let cfg = Arc::new(Config {
            jobs: None,
            program: program.into(),
            args: args.to_vec(),
            projects: paths,
            empty: Mutex::default(),
            history,
            allow_loopback: false,
        });
        Ok(Self {
            cfg,
            rpc: None,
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
            let cfg = Arc::get_mut(&mut self.cfg).ok_or_else(error)?;
            cfg.jobs = Some(Arc::new(agent_jobs::Jobs::new(
                JobKind::Codex,
                Arc::new(runner::Runner),
                dir,
                scrubber,
                cfg.projects.clone(),
            )?));
        }
        Ok(self)
    }
    fn rpc(&mut self) -> Result<&mut Rpc> {
        if let Some(rpc) = &mut self.rpc
            && rpc.exited()
        {
            self.rpc = None;
            self.cfg.empty.lock().unwrap().clear();
        }
        if self.rpc.is_none() {
            self.rpc = Some(self.cfg.open()?)
        }
        self.rpc.as_mut().ok_or_else(error)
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
fn check(thread: &Value, id: &str, cwd: &str) -> Result<()> {
    if field(thread, "id")? != id || canonical(field(thread, "cwd")?)? != cwd {
        return Err(error());
    }
    Ok(())
}
fn read(rpc: &mut Rpc, id: &str, cwd: &str) -> Result<Value> {
    let thread =
        rpc.call("thread/read", json!({"threadId":id,"includeTurns":false}))?["thread"].take();
    check(&thread, id, cwd)?;
    if thread["ephemeral"] == true {
        return Err(error());
    }
    Ok(thread)
}
fn resume(rpc: &mut Rpc, id: &str, cwd: &str) -> Result<()> {
    let current = read(rpc, id, cwd)?;
    // 新会话的首条消息尚未落盘，已在当前服务中加载时不能再次 resume。
    if current["status"]["type"] == "idle" && rpc.subscribed.contains(id) {
        return Ok(());
    }
    if !matches!(
        current["status"]["type"].as_str(),
        Some("idle" | "notLoaded")
    ) {
        return Err(error());
    }
    let r = rpc.call("thread/resume", json!({"threadId":id,"excludeTurns":true}))?;
    check(&r["thread"], id, cwd)?;
    if r["thread"]["ephemeral"] == true || r["thread"]["status"]["type"] != "idle" {
        return Err(error());
    }
    rpc.subscribed.insert(id.to_owned());
    Ok(())
}
impl AgentBackend for CodexBackend {
    fn initialize(&mut self, _: Value) -> Result<Value> {
        self.rpc()?;
        Ok(
            json!({"protocolVersion":1,"agentInfo":crate::registry::DedicatedId::Codex.agent_info(),
 "agentCapabilities":{"loadSession":true,"_meta":{(atlink_core::wire::ext::CAP_TURN_STEER):true,(atlink_core::wire::ext::CAP_SESSION_CONTROLS):true,CAP_DELIVERY_FINALIZED:true,CAP_FRAME_CHUNK:true,CAP_SESSION_RESUME:true,CAP_PROJECTS_LIST:true,CAP_SESSIONS_LIST:true,CAP_SESSION_HISTORY:self.cfg.history,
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
        let r = self
            .rpc()?
            .call("thread/start", json!({"cwd":cwd,"ephemeral":false}))?;
        let thread = &r["thread"];
        let id = field(thread, "id")?;
        check(thread, id, &cwd)?;
        if thread["ephemeral"] == true {
            return Err(error());
        }
        self.rpc
            .as_mut()
            .ok_or_else(error)?
            .subscribed
            .insert(id.into());
        self.cfg
            .empty
            .lock()
            .unwrap()
            .insert(id.into(), cwd.clone());
        self.bind(cwd, id.into())
    }
    fn load_or_resume_session(&mut self, _: &str, p: Value) -> Result<Value> {
        let cwd = self.cfg.allowed(field(&p, "cwd")?)?;
        let id = field(&p, "sessionId")?;
        resume(self.rpc()?, id, &cwd)?;
        self.bind(cwd, id.into())
    }
    fn list_sessions(&mut self, cwd: &str) -> Result<Option<Vec<SessionMetadata>>> {
        let cwd = self.cfg.allowed(cwd)?;
        let mut sessions = history::list(self.rpc()?, &cwd)?;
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
        p: Value,
        emit: &mut dyn FnMut(TurnStreamEvent),
        permission: PermissionRequester<'_>,
    ) -> Result<String> {
        let id = field(&p, "sessionId")?;
        if let Some(target) = p["_meta"].get(CAP_BRIEFINGS_FOLLOWUP) {
            let jobs = self.cfg.jobs.as_ref().ok_or_else(error)?;
            return jobs.follow(target, &p, self.cancel.as_ref(), emit);
        }
        let cwd = self.routes.get(id).cloned().ok_or_else(error)?;
        let cancel = self.cancel.clone();
        *cancel.0.lock().unwrap() = Some((id.into(), false));
        let jobs = self.cfg.jobs.clone();
        let allow_loopback = self.cfg.allow_loopback;
        let settings = self.settings.get(id).cloned().unwrap_or_default();
        let result = self.rpc().and_then(|rpc| {
            let mut params = turn::input(&p)?;
            settings.codex(&mut params);
            resume(rpc, id, &cwd)?;
            let _file = if let Some(offer) = p["_meta"].get(CAP_ATTACHMENTS) {
                Some(files::receive(
                    jobs.as_ref().ok_or_else(error)?,
                    offer,
                    field(&p["_meta"], "cn.at/deliveryId").or_else(|_| field(&p, "deliveryId"))?,
                    &cwd,
                    allow_loopback,
                    &mut params,
                )?)
            } else {
                None
            };
            turn::run(
                rpc,
                params,
                &cancel.1,
                || cancel.stopped(),
                emit,
                permission,
            )
        });
        *cancel.0.lock().unwrap() = None;
        // 首轮即使被中断，也可能已经落盘，后续历史应由 app-server 判断。
        if result.is_ok() {
            self.cfg.empty.lock().unwrap().remove(id);
        }
        if result.is_err() {
            self.cfg.empty.lock().unwrap().clear();
            self.rpc = None
        }
        result
    }
}

#[cfg(test)]
mod tests;
