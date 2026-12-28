//! 每个工作进程只有一份宿主授权表。控制线程和模型线程在敏感操作前重新读取授权。
mod away;
mod connectors;
mod memory;
mod prompt;
mod skills;
use crate::service::{ProjectGrant, current_spec};
use atlink_client::{
    AgentBackend, BoundIdentity, CancelHandle, ClientError, PermissionRequester, TurnStreamEvent,
    atomic_write_0600,
    backend::{ConnectionGuard, ControlHandle, ScheduleAuthority},
    generate_random_hex_id,
};
use atlink_core::{
    OutboundScrubber, SessionMetadata, VirtualProjectInfo, sha256_hex_lower, wire::ext::*,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

type Reply<T = Value> = Result<T, (i64, &'static str)>;
type Local<T> = Result<T, ClientError>;
const DENIED: (i64, &str) = (403, "project_denied");
const BUSY: (i64, &str) = (409, "control_busy");
const STALE: (i64, &str) = (409, "stale_revision");
fn denied() -> ClientError {
    ClientError::Backend("dir_unauthorized".into())
}
fn now() -> u64 {
    atlink_client::transport::worker::now_epoch_ms()
}

pub(crate) fn wrap(
    inner: Box<dyn AgentBackend>,
    grants: Vec<ProjectGrant>,
    dir: PathBuf,
    scrubber: OutboundScrubber,
    timeout: u64,
) -> Box<dyn AgentBackend> {
    let host = Arc::new(Host {
        inner: inner.control_handle(),
        grants,
        dir,
        scrubber,
        timeout,
        lock: Default::default(),
        pending: Default::default(),
        connection: Default::default(),
    });
    Box::new(Backend {
        inner,
        host,
        followup: false,
        sessions: Default::default(),
    })
}

struct Host {
    inner: Option<Arc<dyn ControlHandle>>,
    grants: Vec<ProjectGrant>,
    dir: PathBuf,
    scrubber: OutboundScrubber,
    timeout: u64,
    lock: Mutex<()>,
    pending: Mutex<Option<(String, ProjectGrant)>>,
    connection: Mutex<Option<(ScheduleConnection, ConnectionGuard)>>,
}
struct Backend {
    followup: bool,
    inner: Box<dyn AgentBackend>,
    host: Arc<Host>,
    sessions: HashMap<String, String>,
}

impl Host {
    fn grants(&self) -> Vec<ProjectGrant> {
        let Some(spec) = current_spec(&self.dir) else {
            return vec![];
        };
        spec.grants()
            .into_iter()
            .filter(|g| {
                self.grants
                    .iter()
                    .any(|old| old.project_id == g.project_id && old.host_dir == g.host_dir)
                    && Path::new(&g.host_dir).is_dir()
            })
            .collect()
    }
    fn project(&self, id: &str) -> Reply<ProjectGrant> {
        self.grants()
            .into_iter()
            .find(|g| g.project_id == id)
            .ok_or(DENIED)
    }
    fn cwd(&self, dir: &str) -> Local<ProjectGrant> {
        let root = fs::canonicalize(dir).map_err(|_| denied())?;
        self.grants()
            .into_iter()
            .find(|g| fs::canonicalize(&g.host_dir).as_ref().ok() == Some(&root))
            .ok_or_else(denied)
    }
    fn projects(&self, filter: impl Fn(&ProjectGrant) -> bool) -> Vec<VirtualProjectInfo> {
        self.grants()
            .into_iter()
            .filter(filter)
            .map(|g| VirtualProjectInfo {
                handoff_key: self.handoff_key(&g),
                project_id: g.project_id,
                name: g.alias,
                is_default: g.is_default,
                access_mode: Some(g.access_mode),
            })
            .collect()
    }
    fn handoff_key(&self, g: &ProjectGrant) -> Option<String> {
        let values: Value =
            serde_json::from_str(&std::env::var("ATLINK_WORKER_HANDOFF").ok()?).ok()?;
        let dir = fs::canonicalize(&g.host_dir).ok()?;
        let row = values.get(&g.project_id)?;
        if row["root"] != sha256_hex_lower(dir.to_str()?.as_bytes()) {
            return None;
        }
        row["key"].as_str().map(String::from)
    }
    fn scope(&self, g: Option<&ProjectGrant>) -> Reply<PathBuf> {
        let id = BoundIdentity::load_from_dir(&self.dir).map_err(|_| DENIED)?;
        let binding = sha256_hex_lower(
            json!([
                id.hub_url,
                id.agent_id,
                id.ledger_id,
                g.map(|g| (&g.project_id, &g.host_dir))
            ])
            .to_string()
            .as_bytes(),
        );
        Ok(self.dir.join(format!("features-{binding}")))
    }
    fn guard(&self, a: &ScheduleAuthority) -> Reply<std::sync::MutexGuard<'_, ()>> {
        let lock = self.lock.try_lock().map_err(|_| BUSY)?;
        let b = BoundIdentity::load_from_dir(&self.dir).map_err(|_| DENIED)?;
        if !a.live()
            || b.agent_id != a.connection.agent_id
            || b.hub_url != a.hub_url
            || b.require_agent_token().is_err()
        {
            return Err(DENIED);
        }
        Ok(lock)
    }
    fn delegate(&self) -> Reply<&dyn ControlHandle> {
        self.inner
            .as_deref()
            .ok_or((-32601, "unsupported_capability"))
    }
}

impl ControlHandle for Host {
    fn allow_detail_preview(&self, perm: &str) -> bool {
        self.pending
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|(id, g)| {
                id == perm && g.detail_preview == "safe_summary" && self.may_approve(g)
            })
    }
    fn attachments_connected(&self, c: ScheduleConnection, guard: ConnectionGuard) {
        *self.connection.lock().unwrap() = Some((c, guard));
    }
    fn schedule_connected(&self, c: ScheduleConnection, guard: ConnectionGuard) {
        if let Some(inner) = &self.inner {
            inner.schedule_connected(c, guard)
        }
    }
    fn request(&self, m: &str, p: Value) -> Reply {
        self.delegate()?.request(m, p)
    }
    fn history(&self, a: &ScheduleAuthority, q: HistoryRequest) -> Reply<HistoryPage> {
        self.project(&q.project_id)?;
        let id = q.project_id.clone();
        let result = self.delegate()?.history(a, q)?;
        self.project(&id)?;
        Ok(result)
    }
    fn schedule(&self, a: &ScheduleAuthority, m: &str, p: Value) -> Reply {
        if let Some(id) = p["projectId"].as_str() {
            self.project(id)?;
        }
        self.delegate()?.schedule(a, m, p)
    }
    fn away(&self, a: &ScheduleAuthority, m: &str, p: Value) -> Reply {
        let _lock = self.guard(a)?;
        self.handle_away(a, m, p)
    }
    fn memory(&self, a: &ScheduleAuthority, m: &str, p: Value) -> Reply {
        let _lock = self.guard(a)?;
        self.handle_memory(a, m, p)
    }
    fn skills(&self, a: &ScheduleAuthority, m: &str, p: Value) -> Reply {
        let _lock = self.guard(a)?;
        self.handle_skills(a, m, p)
    }
    fn connectors(&self, a: &ScheduleAuthority, m: &str, p: Value) -> Reply {
        let _lock = self.guard(a)?;
        let v = self.handle_connectors(m, p)?;
        if reject_outbound_secrets(&v).is_err() {
            return Ok(json!({"items":[],"unavailable":true}));
        }
        Ok(v)
    }
}

impl Backend {
    fn session(&self, project: &str, session: &str) -> Local<ProjectGrant> {
        if self.sessions.get(session).map(String::as_str) != Some(project) {
            return Err(denied());
        }
        self.host.project(project).map_err(|_| denied())
    }
    fn open(&mut self, method: Option<&str>, p: Value) -> Local<Value> {
        let g = self.host.cwd(p["cwd"].as_str().ok_or_else(denied)?)?;
        let target = p["sessionId"].as_str().map(String::from);
        if let Some(id) = &target
            && self
                .sessions
                .get(id)
                .is_some_and(|old| old != &g.project_id)
        {
            return Err(denied());
        }
        let mut result = match method {
            Some(m) => self.inner.load_or_resume_session(m, p)?,
            None => self.inner.create_session(p)?,
        };
        let id = result["sessionId"]
            .as_str()
            .or(target.as_deref())
            .ok_or_else(denied)?
            .to_string();
        if target.is_some_and(|s| s != id)
            || self
                .sessions
                .get(&id)
                .is_some_and(|old| old != &g.project_id)
        {
            return Err(denied());
        }
        self.sessions.insert(id.clone(), g.project_id.clone());
        if let Ok(snapshot) = self.session_controls(&g.project_id, &id)
            && result.is_object()
        {
            result["controls"] = snapshot;
        }
        Ok(result)
    }
}

impl AgentBackend for Backend {
    fn control_handle(&self) -> Option<Arc<dyn ControlHandle>> {
        Some(self.host.clone())
    }
    fn cancel_handle(&self) -> Arc<dyn CancelHandle> {
        self.inner.cancel_handle()
    }
    fn initialize(&mut self, p: Value) -> Local<Value> {
        self.followup = false;
        let mut r = self.inner.initialize(p)?;
        if let Some(spec) = current_spec(&self.host.dir)
            && !spec.assistant_alias.is_empty()
        {
            r["agentInfo"]["title"] = json!(spec.assistant_alias);
        }
        let meta = &mut r["agentCapabilities"]["_meta"];
        self.followup = meta[CAP_BRIEFINGS_FOLLOWUP] == true;
        let grants = self.host.grants();
        for (key, on) in [
            (CAP_AWAY, true),
            (CAP_CONNECTORS, true),
            (CAP_MEMORY, grants.iter().any(|g| g.allow_remote_memory)),
            (CAP_SKILLS, grants.iter().any(|g| g.allow_remote_skills)),
        ] {
            if on {
                meta[key] = json!(true)
            } else if let Some(obj) = meta.as_object_mut() {
                obj.remove(key);
            }
        }
        Ok(r)
    }
    fn create_session(&mut self, p: Value) -> Local<Value> {
        self.open(None, p)
    }
    fn load_or_resume_session(&mut self, m: &str, p: Value) -> Local<Value> {
        self.open(Some(m), p)
    }
    fn list_projects(&mut self) -> Local<Option<Vec<VirtualProjectInfo>>> {
        Ok(Some(self.host.projects(|_| true)))
    }
    fn list_sessions(&mut self, cwd: &str) -> Local<Option<Vec<SessionMetadata>>> {
        self.host.cwd(cwd)?;
        self.inner.list_sessions(cwd)
    }
    fn session_controls(&mut self, project: &str, id: &str) -> Local<Value> {
        let g = self.session(project, id)?;
        let mut v = self.inner.session_controls(project, id)?;
        if self.host.restricted(&g)
            && let Some(o) = v.as_object_mut()
        {
            o.remove("modes");
        }
        Ok(v)
    }
    fn set_session_control(&mut self, p: Value) -> Local<Value> {
        let r: SetSessionControl = serde_json::from_value(p.clone())?;
        let g = self.session(&r.project_id, &r.session_id)?;
        if !r.valid() || (r.key == "mode" && self.host.restricted(&g)) {
            return Err(denied());
        }
        let snapshot = self.session_controls(&r.project_id, &r.session_id)?;
        let key = match r.key.as_str() {
            "model" => "models",
            "mode" => "modes",
            _ => "reasoningEffort",
        };
        if !snapshot[key]
            .as_array()
            .is_some_and(|a| a.iter().any(|v| v["id"] == r.value))
        {
            return Err(denied());
        }
        self.inner.set_session_control(p)
    }
    fn run_prompt(
        &mut self,
        p: Value,
        emit: &mut dyn FnMut(TurnStreamEvent),
        permission: PermissionRequester<'_>,
    ) -> Local<String> {
        let result = self.run_guarded(p, emit, permission);
        let path = self.host.dir.join("diagnostic.json");
        if let Err(e) = &result {
            let code = atlink_core::wire::diagnostic_code(&e.to_string());
            let _ = atomic_write_0600(&path, json!({"code":code}).to_string().as_bytes());
        } else {
            let _ = fs::remove_file(path);
        }
        result
    }
}

fn load<T: serde::de::DeserializeOwned + Default>(path: &Path) -> Reply<T> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| BUSY),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(_) => Err(BUSY),
    }
}
fn save(path: &Path, data: &impl Serialize) -> Reply<()> {
    atomic_write_0600(path, &serde_json::to_vec(data).map_err(|_| BUSY)?).map_err(|_| BUSY)
}

#[cfg(test)]
mod tests;
