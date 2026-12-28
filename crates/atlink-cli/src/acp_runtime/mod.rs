//! 原生 stdio ACP 适配器共享运行时。会话与子进程都绑定实际项目。
pub(crate) mod controls;
pub(crate) mod files;
mod gemini_disk;
mod grok_replay;
pub(crate) mod history;
mod local_history;
pub(crate) mod native;
mod session;
pub(crate) mod steer;
use session::is_child;
pub(crate) mod events;
pub(crate) mod process;
mod rpc;
pub(crate) mod runner;
#[cfg(test)]
mod tests;
mod turn;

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
    path::Path,
    sync::{Arc, Mutex},
};

pub(crate) type Result<T> = std::result::Result<T, ClientError>;

/// 适配器差异参数，仅包含元数据与 ACP 列表查询策略。
#[derive(Clone, Copy)]
pub(crate) struct AdapterSpec {
    pub kind: JobKind,
    pub agent_info_name: &'static str,
    pub label: &'static str,
    pub history_db: &'static str,
    pub error_message: &'static str,
    pub list_with_cwd: bool,
}

pub(crate) fn err(spec: AdapterSpec) -> ClientError {
    ClientError::Backend(spec.error_message.into())
}

fn field<'a>(v: &'a Value, key: &str, spec: AdapterSpec) -> Result<&'a str> {
    v[key]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| err(spec))
}

pub(crate) fn canonical(dir: &str, spec: AdapterSpec) -> Result<String> {
    let path = Path::new(dir);
    if !path.is_absolute() || !path.is_dir() {
        return Err(err(spec));
    }
    let real = path.canonicalize().map_err(|_| err(spec))?;
    #[cfg(windows)]
    if let Some(drive) = real
        .to_str()
        .and_then(|s| s.strip_prefix(r"\\?\"))
        .filter(|s| s.as_bytes().get(1) == Some(&b':'))
    {
        return Ok(drive.into());
    }
    Ok(real.to_str().ok_or_else(|| err(spec))?.into())
}

pub(crate) struct Config {
    spec: AdapterSpec,
    jobs: Option<Arc<agent_jobs::Jobs>>,
    pub(crate) deliveries: Option<history::Deliveries>,
    gemini_home: Option<std::path::PathBuf>,
    program: String,
    args: Vec<String>,
    projects: HashMap<String, String>,
    history: bool,
    allow_loopback: bool,
    pub(crate) empty: Mutex<HashMap<String, String>>,
}

impl Config {
    fn open(&self, cwd: Option<&str>) -> Result<Rpc> {
        Rpc::spawn(&self.program, &self.args, cwd, self.spec)
    }

    fn allowed(&self, cwd: &str) -> Result<String> {
        let path = canonical(cwd, self.spec)?;
        self.projects
            .values()
            .find(|v| ***v == path)
            .cloned()
            .ok_or_else(|| err(self.spec))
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

pub(crate) struct SimpleAcpBackend {
    pub(crate) cfg: Arc<Config>,
    active_cwd: Option<String>,
    rpc: Option<Rpc>,
    routes: HashMap<String, String>,
    selected: HashMap<String, String>,
    turn_counts: HashMap<String, u64>,
    cancel: Arc<Cancel>,
}

impl SimpleAcpBackend {
    pub(crate) fn new(
        spec: AdapterSpec,
        program: &str,
        args: &[String],
        projects: &[(String, String)],
        history: bool,
    ) -> Result<Self> {
        let mut paths = HashMap::new();
        for (id, path) in projects {
            if paths.insert(id.clone(), canonical(path, spec)?).is_some() {
                return Err(err(spec));
            }
        }
        if paths.is_empty() {
            return Err(err(spec));
        }
        Ok(Self {
            cfg: Arc::new(Config {
                spec,
                jobs: None,
                deliveries: None,
                gemini_home: if spec.kind == JobKind::Gemini {
                    gemini_disk::default_gemini_home()
                } else {
                    None
                },
                program: program.into(),
                args: args.to_vec(),
                projects: paths,
                history,
                allow_loopback: false,
                empty: Mutex::default(),
            }),
            rpc: None,
            active_cwd: None,
            routes: HashMap::new(),
            selected: HashMap::new(),
            turn_counts: HashMap::new(),
            cancel: Arc::default(),
        })
    }

    pub(crate) fn with_loopback(mut self, allow_loopback: bool) -> Self {
        if let Some(cfg) = Arc::get_mut(&mut self.cfg) {
            cfg.allow_loopback = allow_loopback;
        }
        self
    }

    pub(crate) fn with_state(
        mut self,
        dir: std::path::PathBuf,
        scrubber: atlink_core::OutboundScrubber,
    ) -> Result<Self> {
        if self.cfg.history {
            let spec = self.cfg.spec;
            let job_runner = runner::Runner::new(spec, &self.cfg.program, &self.cfg.args);
            let deliveries = history::Deliveries::open(&dir, spec)?;
            let cfg = Arc::get_mut(&mut self.cfg).ok_or_else(|| err(spec))?;
            cfg.jobs = Some(Arc::new(agent_jobs::Jobs::new(
                spec.kind,
                Arc::new(job_runner),
                dir,
                scrubber,
                cfg.projects.clone(),
            )?));
            cfg.deliveries = Some(deliveries);
        }
        Ok(self)
    }

    fn run_normal(
        &mut self,
        p: &Value,
        id: &str,
        cwd: &str,
        emit: &mut dyn FnMut(TurnStreamEvent),
        permission: PermissionRequester<'_>,
    ) -> Result<String> {
        let spec = self.cfg.spec;
        let turn_index = self.ensure_loaded(id, cwd)?;
        let mut params = turn::input(p, spec)?;
        let delivery = p["_meta"]["cn.at/deliveryId"]
            .as_str()
            .or_else(|| p["deliveryId"].as_str());
        let jobs = self.cfg.jobs.clone();
        let _file = if let Some(offer) = p["_meta"].get(CAP_ATTACHMENTS) {
            let jobs = jobs.as_ref().ok_or_else(|| err(spec))?;
            Some(files::receive(
                jobs,
                offer,
                delivery.ok_or_else(|| err(spec))?,
                cwd,
                self.cfg.allow_loopback,
                &mut params,
            )?)
        } else {
            None
        };
        let cancel = self.cancel.clone();
        let rpc = self.rpc.as_mut().ok_or_else(|| err(spec))?;
        let _fallback = if rpc.init["agentCapabilities"]["promptCapabilities"]["image"] == true {
            vec![]
        } else {
            files::fallback_images(&mut params)?
        };
        let mut answer = String::new();
        let started = jiff::Timestamp::now().as_millisecond();
        let outcome = turn::run(
            rpc,
            params,
            spec,
            &cancel.1,
            || cancel.stopped(),
            &mut |e| {
                if spec.kind == JobKind::DeepSeek
                    && let TurnStreamEvent::TextDelta(text) = &e
                {
                    answer.push_str(text);
                }
                emit(e);
            },
            permission,
        )?;
        if spec.kind == JobKind::DeepSeek
            && outcome.reason == "end_turn"
            && let Some(store) = &self.cfg.deliveries
        {
            let question = p["prompt"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|b| b["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n");
            store.record_turn(
                id,
                turn_index,
                &question,
                &answer,
                started,
                jiff::Timestamp::now().as_millisecond(),
                delivery,
            )?;
        }
        self.finish_turn(id, turn_index, delivery, outcome)
    }

    fn finish_turn(
        &mut self,
        id: &str,
        turn_index: u64,
        delivery: Option<&str>,
        outcome: turn::Outcome,
    ) -> Result<String> {
        if outcome.started {
            self.turn_counts.insert(id.into(), turn_index + 1);
        }
        if outcome.reason == "end_turn" {
            if self.cfg.spec.kind != JobKind::DeepSeek
                && let (Some(delivery), Some(store)) = (delivery, self.cfg.deliveries.as_ref())
            {
                store.record(id, turn_index, delivery, self.cfg.spec)?;
            }
            self.cfg.empty.lock().unwrap().remove(id);
        } else if outcome.reason == "cancelled"
            && outcome.started
            && let Some(store) = self.cfg.deliveries.as_ref()
        {
            store.hide(id, turn_index, self.cfg.spec)?;
        }
        Ok(outcome.reason)
    }

    #[cfg(test)]
    pub(crate) fn set_home(&mut self, home: std::path::PathBuf) {
        Arc::get_mut(&mut self.cfg).unwrap().gemini_home = Some(home);
    }
    #[cfg(test)]
    pub(crate) fn history_page(&mut self, q: HistoryRequest, cwd: &str) -> Result<HistoryPage> {
        let cfg = self.cfg.clone();
        history::page(self.rpc()?, cfg.deliveries.as_ref(), q, cwd, || true)
    }
}

impl AgentBackend for SimpleAcpBackend {
    fn session_controls(&mut self, project_id: &str, session_id: &str) -> Result<Value> {
        Ok(self
            .scoped(project_id, session_id)?
            .controls
            .snapshot(session_id))
    }
    fn set_session_control(&mut self, params: Value) -> Result<Value> {
        let p: atlink_core::wire::ext::SetSessionControl = serde_json::from_value(params)?;
        let rpc = self.scoped(&p.project_id, &p.session_id)?;
        let (method, request) = rpc.controls.request(&p)?;
        let result = rpc.call(method, request)?;
        Ok(rpc.controls.saved(&p, &result))
    }

    fn initialize(&mut self, _: Value) -> Result<Value> {
        let spec = self.cfg.spec;
        let mut result = self.rpc()?.init.clone();
        result["agentInfo"] = json!({
            "name": spec.agent_info_name,
            "title": spec.label,
            "version": env!("CARGO_PKG_VERSION")
        });
        let enabled = self.cfg.jobs.is_some();
        let history = self.cfg.history;
        if !result["agentCapabilities"].is_object() {
            result["agentCapabilities"] = json!({});
        }
        if !result["agentCapabilities"]["_meta"].is_object() {
            result["agentCapabilities"]["_meta"] = json!({});
        }
        let meta = result["agentCapabilities"]["_meta"]
            .as_object_mut()
            .ok_or_else(|| err(spec))?;
        meta.insert(
            atlink_core::wire::ext::CAP_SESSION_CONTROLS.into(),
            Value::Bool(true),
        );
        meta.insert(CAP_DELIVERY_FINALIZED.into(), Value::Bool(true));
        meta.insert(CAP_FRAME_CHUNK.into(), Value::Bool(true));
        meta.insert(CAP_SESSION_RESUME.into(), Value::Bool(true));
        meta.insert(CAP_SESSIONS_LIST.into(), Value::Bool(true));
        meta.insert(CAP_PROJECTS_LIST.into(), Value::Bool(true));
        meta.insert(CAP_SESSION_HISTORY.into(), Value::Bool(history));
        meta.insert(CAP_ATTACHMENTS.into(), Value::Bool(enabled));
        meta.insert(CAP_ACTIVITY_PUBLISH.into(), Value::Bool(enabled));
        meta.insert(CAP_SCHEDULES_DRAFT.into(), Value::Bool(enabled));
        meta.insert(CAP_BRIEFINGS_FOLLOWUP.into(), Value::Bool(enabled));
        Ok(result)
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
        let spec = self.cfg.spec;
        let cwd = self.cfg.allowed(field(&p, "cwd", spec)?)?;
        if p["_meta"]["cn.at/forceNewSession"] != true
            && let Some(id) = self.selected.get(&cwd).cloned()
        {
            return self.load_or_resume_session(
                "session/load",
                json!({"cwd": cwd, "sessionId": id, "mcpServers": []}),
            );
        }
        let result = self
            .rpc_for(&cwd)?
            .call("session/new", json!({"cwd": cwd, "mcpServers": []}))?;
        let id = field(&result, "sessionId", spec)?.to_owned();
        if spec.kind == JobKind::Grok {
            grok_replay::check_session(&result, &id, &cwd)?;
        }
        self.rpc_for(&cwd)?.loaded.insert(id.clone());
        self.turn_counts.insert(id.clone(), 0);
        self.cfg
            .empty
            .lock()
            .unwrap()
            .insert(id.clone(), cwd.clone());
        self.bind(cwd, id)
    }

    fn load_or_resume_session(&mut self, method: &str, p: Value) -> Result<Value> {
        let spec = self.cfg.spec;
        let cwd = self.cfg.allowed(field(&p, "cwd", spec)?)?;
        let id = field(&p, "sessionId", spec)?.to_owned();
        if !matches!(method, "session/load" | "session/resume") {
            return Err(err(spec));
        }
        if self.routes.get(&id).is_some_and(|old| old != &cwd) {
            return Err(err(spec));
        }
        if spec.kind != JobKind::Grok
            && self.cfg.empty.lock().unwrap().get(&id) == Some(&cwd)
            && self.rpc_for(&cwd)?.loaded.contains(&id)
        {
            return self.bind(cwd, id);
        }
        self.verify_route(&id, &cwd)?;
        let count = self.attach(method, &id, &cwd)?;
        self.turn_counts.insert(id.clone(), count);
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
        let spec = self.cfg.spec;
        let cwd = self.cfg.allowed(cwd)?;
        let cfg = self.cfg.clone();
        let mut sessions = cfg.sessions_for(self.rpc_for(&cwd)?, &cwd)?;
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
                return Err(err(spec));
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
        permission: PermissionRequester<'_>,
    ) -> Result<String> {
        let spec = self.cfg.spec;
        let id = field(&p, "sessionId", spec)?.to_owned();
        if let Some(target) = p["_meta"].get(CAP_BRIEFINGS_FOLLOWUP) {
            let jobs = self.cfg.jobs.as_ref().ok_or_else(|| err(spec))?;
            return jobs.follow(target, &p, self.cancel.as_ref(), emit);
        }
        let cwd = self.routes.get(&id).cloned().ok_or_else(|| err(spec))?;
        self.cancel.begin(&id);
        let result = self.run_normal(&p, &id, &cwd, emit, permission);
        self.cancel.end();
        if result.is_err() {
            self.cfg.empty.lock().unwrap().clear();
            self.rpc = None;
        }
        result
    }
}

#[cfg(test)]
mod loopback_tests {
    use super::*;

    fn spec() -> AdapterSpec {
        AdapterSpec {
            kind: JobKind::MiniMax,
            agent_info_name: "minimax",
            label: "MiniMax",
            history_db: "minimax-history.sqlite",
            error_message: "MiniMax 会话不可用",
            list_with_cwd: false,
        }
    }

    #[test]
    fn acp_runtime_loopback_attachment_follows_explicit_flag() {
        let cwd = std::env::temp_dir().display().to_string();
        let projects = [("default".into(), cwd)];
        let args = ["acp".to_string()];
        let on = SimpleAcpBackend::new(spec(), "mcode", &args, &projects, false)
            .unwrap()
            .with_loopback(true);
        assert!(crate::bind::attachment_hub_allowed(
            "http://127.0.0.1:9",
            on.cfg.allow_loopback
        ));
        assert!(!crate::bind::attachment_hub_allowed(
            "http://files.example.test",
            on.cfg.allow_loopback
        ));
        let off = SimpleAcpBackend::new(spec(), "mcode", &args, &projects, false).unwrap();
        assert!(!crate::bind::attachment_hub_allowed(
            "http://127.0.0.1:9",
            off.cfg.allow_loopback
        ));
    }
}
