//! 服务主进程：独占锁、IPC 循环、逐实例工作进程监督与快照。

mod notices;
mod settings;
use super::pause::{instance_is_paused, load_paused_keys, save_paused_keys};
use super::spec::{WorkerSpec, discover_instance_keys, load_instance_spec, load_worker_spec};
use super::status::{online_from_status, read_instance_status, read_worker_status};
use super::supervise::{
    InstanceSlot, actual_state, may_spawn, reap_slot, refresh_block_reason, spawn_slot, stop_slot,
};
use super::{LEGACY_SLOT_KEY, MAX_CONCURRENT_WORKERS, USER_QUIT_FILE};
use crate::control::contract::{ControlOp, ControlRequest, ControlResponse, is_write_op};
use crate::control::double::management_url;
use crate::control::ipc::{IpcServer, bind_user_ipc};
use crate::control::session::{ManagementAuth, new_management_auth};
use crate::control::{
    ConfigStore, ControlError, InstanceLock, Result, ServiceConfig, canonical_config_root,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct ServiceOptions {
    pub config_root: PathBuf,
    pub worker_program: Option<PathBuf>,
    pub service_program: Option<PathBuf>,
    pub skip_panel: bool,
}

impl ServiceOptions {
    pub fn new(config_root: PathBuf) -> Self {
        Self {
            config_root,
            worker_program: None,
            service_program: None,
            skip_panel: false,
        }
    }
}

struct StoredOp {
    response: ControlResponse,
}

pub struct ServiceHost {
    root: PathBuf,
    store: ConfigStore,
    config: ServiceConfig,
    generation: u64,
    lock: Option<InstanceLock>,
    auth: ManagementAuth,
    operations: HashMap<String, StoredOp>,
    slots: BTreeMap<String, InstanceSlot>,
    paused_keys: BTreeSet<String>,
    notices: notices::Notices,
    worker_program: Option<PathBuf>,
    service_program: Option<PathBuf>,
    panel_enabled: bool,
    last_exit: Option<String>,
    last_failure: Option<String>,
    quit: Arc<AtomicBool>,
}

impl ServiceHost {
    pub fn start(options: ServiceOptions) -> Result<Self> {
        let root = canonical_config_root(&options.config_root)?;
        let lock = InstanceLock::acquire(&root)?;
        let service_program = options
            .service_program
            .or_else(|| current_build_service_program(&root));
        let store = ConfigStore::open(&root)?;
        let mut config = store.load_or_default()?;
        clear_user_quit(&root);
        apply_start_desired(&root, &mut config);
        store.save_atomic(&config)?;
        maybe_resume_registry(&root);
        let paused_keys = load_paused_keys(&root);
        let mut host = Self {
            root,
            store,
            config,
            generation: 1,
            lock: Some(lock),
            auth: new_management_auth(),
            operations: HashMap::new(),
            slots: BTreeMap::new(),
            paused_keys,
            notices: notices::Notices::default(),
            worker_program: options.worker_program,
            service_program,
            panel_enabled: !options.skip_panel,
            last_exit: None,
            last_failure: None,
            quit: Arc::new(AtomicBool::new(false)),
        };
        host.reload_slots();
        Ok(host)
    }

    pub fn auth(&self) -> ManagementAuth {
        self.auth.clone()
    }

    pub fn skip_panel_requested() -> bool {
        std::env::var("ATLINK_SERVICE_NO_PANEL").ok().as_deref() == Some("1")
    }

    pub fn serve_until_quit(self) -> Result<()> {
        let shared = Arc::new(Mutex::new(self));
        let host = shared.lock().expect("host");
        let server = bind_user_ipc(&host.root, host.lock.as_ref().expect("instance lock"))?;
        let checker_root = host.root.clone();
        let checker_stop = Arc::clone(&host.quit);
        let registry_root = host.root.clone();
        let registry_stop = Arc::clone(&host.quit);
        drop(host);
        spawn_supervisor(Arc::clone(&shared));
        notices::spawn(Arc::clone(&shared));
        spawn_registry_revocation_sync(registry_root, registry_stop);
        crate::update::spawn_periodic_update_checker(checker_root, checker_stop);
        ipc_loop(&server, Arc::clone(&shared));
        let mut host = shared.lock().expect("host");
        host.stop_all("service_stop");
        host.lock.take();
        Ok(())
    }

    pub fn handle(&mut self, req: ControlRequest) -> ControlResponse {
        if let Some(resp) = self.prepare_request(&req) {
            return resp;
        }
        let mut resp = self.dispatch(&req);
        resp.operation_id = req.operation_id.clone();
        self.remember_write(&req, &resp);
        resp
    }

    /// 供 IPC 循环使用：`ControlOp::Update` 会在释放 `ServiceHost` 互斥锁后执行远端 HTTP，
    /// 避免检查更新期间阻塞快照、托盘刷新与 `127.0.0.1:9527` 管理页。
    pub fn handle_shared(shared: &Arc<Mutex<Self>>, req: ControlRequest) -> ControlResponse {
        Self::handle_shared_with(shared, req, crate::update::handle_control_update)
    }

    fn handle_shared_with(
        shared: &Arc<Mutex<Self>>,
        req: ControlRequest,
        update_fn: impl FnOnce(&Path, u64, u64, &Value) -> ControlResponse,
    ) -> ControlResponse {
        if req.op != ControlOp::Update {
            return shared.lock().expect("host").handle(req);
        }
        let (root, revision, generation) = {
            let mut host = shared.lock().expect("host");
            if let Some(resp) = host.prepare_request(&req) {
                return resp;
            }
            (host.root.clone(), host.config.revision, host.generation)
        };
        let mut resp = update_fn(&root, revision, generation, &req.payload);
        resp.operation_id = req.operation_id.clone();
        shared.lock().expect("host").remember_write(&req, &resp);
        resp
    }

    fn prepare_request(&mut self, req: &ControlRequest) -> Option<ControlResponse> {
        self.poll_workers();
        if let Err(err) = self.check_envelope(req) {
            return Some(ControlResponse::err(
                self.config.revision,
                self.generation,
                err.code,
            ));
        }
        if let Some(prev) = self.cached_write(req) {
            return Some(prev);
        }
        if is_write_op(req.op)
            && let Err(err) = self.check_revision(req.expected_revision)
        {
            return Some(ControlResponse::err(
                self.config.revision,
                self.generation,
                err.code,
            ));
        }
        None
    }

    fn dispatch(&mut self, req: &ControlRequest) -> ControlResponse {
        match req.op {
            ControlOp::Hello | ControlOp::Snapshot => self.snapshot(),
            ControlOp::Wake => self.wake(),
            ControlOp::Start => self.start_desired(req.instance_key.as_deref()),
            ControlOp::Pause => self.pause(req.instance_key.as_deref()),
            ControlOp::Quit => self.quit_now(),
            ControlOp::Update => crate::update::handle_control_update(
                &self.root,
                self.config.revision,
                self.generation,
                &req.payload,
            ),
            ControlOp::PlatformInstall => self.platform_install(req),
            ControlOp::Configure if req.payload.get("action").is_some() => self.settings(req),
            ControlOp::Configure => self.configure_assistant(req),
            ControlOp::OperationStatus => self.operation_status(req),
        }
    }
}

impl ServiceHost {
    fn snapshot(&self) -> ControlResponse {
        let instances = self.instance_snapshots();
        let online = !self.config.paused && instances.iter().any(|item| item.online);
        let alive = self.slots.values().any(InstanceSlot::alive);
        let actual = actual_state(
            self.config.paused,
            online,
            alive,
            self.last_failure.as_deref(),
            self.config.desired_state == "running",
        );
        ControlResponse::ok(
            self.config.revision,
            self.generation,
            json!({
                "desiredState": self.config.desired_state,
                "paused": self.config.paused,
                "online": if self.config.paused {
                    false
                } else {
                    online || self.legacy_online()
                },
                "actualState": if !self.config.paused && self.legacy_online() {
                    "online"
                } else {
                    actual
                },
                "pauseReason": pause_reason(&self.config),
                "lastExit": self.last_exit,
                "lastFailure": self.last_failure,
                "generation": self.generation,
                "workerPid": self.legacy_pid().or_else(|| self.first_pid()),
                "panelEnabled": self.panel_enabled,
                "programPath": crate::runtime::current_program_path().to_string_lossy(),
                "instances": self.instances_json(&instances),
                "pendingNotice":self.notices.summary(),
                "pendingDrafts":self.notices.drafts,
                "managementUrl": management_url(),
                "drainNegotiated": snapshot_drain_negotiated(&self.root, &instances),
                "inFlight": snapshot_in_flight(&self.root, &instances),
                "autoUpdate": crate::update::load_update_prefs(&self.root).auto_update,
                "updateCheck": crate::update::update_check_snapshot(&self.root, env!("CARGO_PKG_VERSION")),
            }),
        )
    }

    fn platform_install(&mut self, req: &ControlRequest) -> ControlResponse {
        match crate::platform::install_for_control(&self.root, &req.payload) {
            Ok(login_start) => ControlResponse::ok(
                self.config.revision,
                self.generation,
                json!({"installed": true, "loginStart": login_start}),
            ),
            Err(err) => ControlResponse::err(self.config.revision, self.generation, err.code),
        }
    }

    fn wake(&self) -> ControlResponse {
        match self.auth.begin_pairing() {
            Ok(pairing) => ControlResponse::ok(
                self.config.revision,
                self.generation,
                json!({
                    "managementUrl": management_url(),
                    "pairingToken": pairing,
                    "pairingTransport": "ipc",
                }),
            ),
            Err(err) => ControlResponse::err(self.config.revision, self.generation, err.code),
        }
    }

    fn configure_assistant(&mut self, req: &ControlRequest) -> ControlResponse {
        let adapter_id = req.payload["adapterId"].as_str().unwrap_or("");
        let enabled = req.payload["enabled"].as_bool().unwrap_or(true);
        let project_id = req.payload["projectId"].as_str().unwrap_or("default");
        let project_dir = req.payload["projectDir"].as_str().unwrap_or("");
        let allow_loopback = req.payload["allowLoopback"].as_bool().unwrap_or(false);
        let before_revision = self.config.revision;
        let previous = super::assistants::instance_key_for_adapter(&self.root, adapter_id)
            .and_then(|key| load_instance_spec(&self.root, &key));
        let result = if enabled {
            super::assistants::enable_assistant(
                &self.root,
                adapter_id,
                project_id,
                project_dir,
                allow_loopback,
            )
            .map(Some)
        } else {
            super::assistants::disable_assistant(&self.root, adapter_id).map(Some)
        };
        match result {
            Ok(Some(key)) => {
                let restart = !enabled
                    || previous.is_some_and(|old| {
                        load_instance_spec(&self.root, &key)
                            .is_some_and(|new| launch_changed(&old, &new))
                    });
                if restart && let Some(slot) = self.slots.get_mut(&key) {
                    stop_slot(slot, if enabled { "reconfigured" } else { "disabled" });
                }
                self.absorb_disk_instances();
                self.reload_slots();
                let mut persist_desired = false;
                if enabled && !self.config.paused && self.config.desired_state != "running" {
                    self.config.desired_state = "running".into();
                    persist_desired = true;
                }
                if enabled && let Some(slot) = self.slots.get_mut(&key) {
                    // 启用或更新目录后重置历史熔断与退避，避免修复配置后槽位继续卡死。
                    slot.start_failures = 0;
                    slot.next_spawn_at = std::time::Instant::now();
                }
                if self.config.desired_state == "running" && !self.config.paused {
                    self.ensure_workers();
                }
                if persist_desired || self.config.revision <= before_revision {
                    match self.persist() {
                        Ok(()) => self.snapshot(),
                        Err(err) => {
                            ControlResponse::err(self.config.revision, self.generation, err.code)
                        }
                    }
                } else {
                    self.snapshot()
                }
            }
            Ok(None) => {
                ControlResponse::err(self.config.revision, self.generation, "missing_instance")
            }
            Err(err) => ControlResponse::err(self.config.revision, self.generation, &err),
        }
    }

    fn start_desired(&mut self, instance_key: Option<&str>) -> ControlResponse {
        if let Some(key) = instance_key.filter(|item| !item.is_empty()) {
            return self.start_one(key);
        }
        self.config.desired_state = "running".into();
        self.config.paused = false;
        for slot in self.slots.values_mut() {
            slot.start_failures = 0;
        }
        match self.persist() {
            Ok(()) => {
                self.ensure_workers();
                self.snapshot()
            }
            Err(err) => ControlResponse::err(self.config.revision, self.generation, err.code),
        }
    }

    fn start_one(&mut self, key: &str) -> ControlResponse {
        self.paused_keys.remove(key);
        if let Err(err) = save_paused_keys(&self.root, &self.paused_keys) {
            return ControlResponse::err(self.config.revision, self.generation, err.code);
        }
        if let Some(slot) = self.slots.get_mut(key) {
            slot.paused = false;
            slot.start_failures = 0;
        }
        self.ensure_workers();
        self.snapshot()
    }

    fn pause(&mut self, instance_key: Option<&str>) -> ControlResponse {
        if let Some(key) = instance_key.filter(|item| !item.is_empty()) {
            return self.pause_one(key);
        }
        self.config.desired_state = "paused".into();
        self.config.paused = true;
        self.stop_all("paused");
        match self.persist() {
            Ok(()) => self.snapshot(),
            Err(err) => ControlResponse::err(self.config.revision, self.generation, err.code),
        }
    }

    fn pause_one(&mut self, key: &str) -> ControlResponse {
        self.paused_keys.insert(key.to_string());
        if let Err(err) = save_paused_keys(&self.root, &self.paused_keys) {
            return ControlResponse::err(self.config.revision, self.generation, err.code);
        }
        if let Some(slot) = self.slots.get_mut(key) {
            slot.paused = true;
            stop_slot(slot, "paused");
        }
        self.snapshot()
    }

    fn quit_now(&mut self) -> ControlResponse {
        self.config.desired_state = "stopped".into();
        self.stop_all("user_quit");
        let _ = write_user_quit(&self.root);
        self.quit.store(true, Ordering::Release);
        match self.persist() {
            Ok(()) => self.snapshot(),
            Err(err) => ControlResponse::err(self.config.revision, self.generation, err.code),
        }
    }
}

impl ServiceHost {
    fn persist(&mut self) -> Result<()> {
        let saved = self.store.save_next(self.config.clone())?;
        self.config = saved;
        Ok(())
    }

    /// 启用或停用先把实例写进磁盘。这里收回那份结果再单点递增修订，避免用旧内存盖掉实例。
    fn absorb_disk_instances(&mut self) {
        if let Ok(disk) = self.store.load_or_default() {
            self.config.instances = disk.instances;
            self.config.revision = disk.revision;
        }
    }

    /// 云端删除或连接 4001 吊销后，清掉本地配置/工作槽并隐藏旧助手；保留实例目录墓碑禁止复用。
    fn prune_revoked_instances(&mut self) {
        let mut candidates: BTreeSet<String> = self.slots.keys().cloned().collect();
        candidates.extend(self.paused_keys.iter().cloned());
        candidates.extend(
            self.config
                .instances
                .iter()
                .map(|item| item.instance_key.clone()),
        );
        let revoked: Vec<String> = candidates
            .into_iter()
            .filter(|key| super::assistants::instance_is_revoked(&self.root, key))
            .collect();
        if revoked.is_empty() {
            return;
        }
        let mut paused_changed = false;
        for key in &revoked {
            if let Some(mut slot) = self.slots.remove(key)
                && slot.alive()
            {
                stop_slot(&mut slot, "agent_revoked");
            }
            let _ = std::fs::remove_dir_all(self.root.join("runtime").join("workers").join(key));
            if self.paused_keys.remove(key) {
                paused_changed = true;
            }
        }
        if paused_changed {
            let _ = save_paused_keys(&self.root, &self.paused_keys);
        }
        self.absorb_disk_instances();
        let mut next = self.config.clone();
        next.instances
            .retain(|item| !revoked.contains(&item.instance_key));
        if next.instances.len() != self.config.instances.len()
            && let Ok(saved) = self.store.save_next(next)
        {
            self.config = saved;
        }
    }

    fn poll_workers(&mut self) {
        self.reload_slots();
        self.reap_all();
        if self.quit.load(Ordering::Acquire) || self.config.paused {
            return;
        }
        if self.config.desired_state == "running" {
            self.ensure_workers();
        }
    }

    fn reload_slots(&mut self) {
        let keys = discover_instance_keys(&self.root);
        if keys.is_empty() {
            self.ensure_legacy_slot();
        } else {
            self.slots.remove(LEGACY_SLOT_KEY);
            for key in keys {
                self.upsert_instance_slot(&key);
            }
        }
        // 全部入口先清理，再生成快照或拉起进程，避免共享配置重新带回已撤销实例。
        self.prune_revoked_instances();
    }

    fn ensure_legacy_slot(&mut self) {
        if self.slots.contains_key(LEGACY_SLOT_KEY) {
            return;
        }
        let Some(spec) = load_worker_spec(&self.root) else {
            return;
        };
        self.slots.insert(
            LEGACY_SLOT_KEY.into(),
            InstanceSlot::new(LEGACY_SLOT_KEY.into(), spec),
        );
    }

    fn upsert_instance_slot(&mut self, key: &str) {
        let spec = super::spec::resolved_spec(&self.root, key).ok().flatten();
        let Some(spec) = spec else {
            return;
        };
        let paused = self.paused_keys.contains(key) || instance_is_paused(&self.root, key);
        self.slots
            .entry(key.to_string())
            .and_modify(|slot| {
                slot.spec = spec.clone();
                slot.paused = paused;
                refresh_block_reason(slot, &self.root);
            })
            .or_insert_with(|| {
                let mut slot = InstanceSlot::new(key.to_string(), spec);
                slot.paused = paused;
                refresh_block_reason(&mut slot, &self.root);
                slot
            });
    }

    fn ensure_workers(&mut self) {
        let keys: Vec<String> = self.slots.keys().cloned().collect();
        for key in keys {
            if self.alive_count() >= MAX_CONCURRENT_WORKERS {
                break;
            }
            self.ensure_one(&key);
        }
    }

    fn ensure_one(&mut self, key: &str) {
        let quitting = self.quit.load(Ordering::Acquire);
        let paused = self.config.paused;
        let Some(slot) = self.slots.get_mut(key) else {
            return;
        };
        refresh_block_reason(slot, &self.root);
        if !may_spawn(slot, &self.root, paused, quitting) {
            return;
        }
        match spawn_slot(
            slot,
            &self.root,
            self.worker_program.as_deref(),
            self.service_program.as_deref(),
        ) {
            Ok(()) => {
                self.generation = self.generation.max(slot.generation);
            }
            Err(err) => {
                slot.start_failures = slot.start_failures.saturating_add(1);
                slot.last_failure = Some(err.message.clone());
                self.last_failure = Some(err.message);
            }
        }
    }

    fn reap_all(&mut self) {
        let quitting = self.quit.load(Ordering::Acquire);
        let paused = self.config.paused;
        let keys: Vec<String> = self.slots.keys().cloned().collect();
        for key in keys {
            let Some(slot) = self.slots.get_mut(&key) else {
                continue;
            };
            let count = !paused && !slot.paused && !quitting;
            reap_slot(slot, &self.root, count);
            if let Some(failure) = slot.last_failure.clone() {
                self.last_failure = Some(failure);
            }
            if let Some(exit) = slot.last_exit.clone() {
                self.last_exit = Some(exit);
            }
        }
    }

    fn stop_all(&mut self, reason: &str) {
        for slot in self.slots.values_mut() {
            stop_slot(slot, reason);
        }
        self.last_exit = Some(reason.into());
    }

    fn alive_count(&self) -> usize {
        self.slots.values().filter(|slot| slot.alive()).count()
    }

    fn first_pid(&self) -> Option<u32> {
        self.slots.values().find_map(InstanceSlot::pid)
    }

    fn legacy_pid(&self) -> Option<u32> {
        self.slots.get(LEGACY_SLOT_KEY).and_then(InstanceSlot::pid)
    }

    fn legacy_online(&self) -> bool {
        let Some(slot) = self.slots.get(LEGACY_SLOT_KEY) else {
            return false;
        };
        if !self.slots.keys().all(|key| key.is_empty()) {
            return false;
        }
        let status = read_worker_status(&self.root);
        online_from_status(status.as_ref(), slot.generation, slot.alive())
    }
}

impl ServiceHost {
    fn instance_snapshots(&self) -> Vec<InstanceView> {
        self.slots
            .values()
            .filter(|slot| !slot.key.is_empty())
            .map(|slot| InstanceView::from_slot(slot, &self.root, self.config.paused))
            .collect()
    }

    fn instances_json(&self, views: &[InstanceView]) -> Value {
        if views.is_empty() {
            let active: Vec<_> = self
                .config
                .instances
                .iter()
                .filter(|item| {
                    !super::assistants::instance_is_revoked(&self.root, &item.instance_key)
                })
                .collect();
            return json!(active);
        }
        json!(views.iter().map(InstanceView::to_json).collect::<Vec<_>>())
    }
}

struct InstanceView {
    instance_key: String,
    adapter_id: String,
    enabled: bool,
    paused: bool,
    online: bool,
    actual_state: &'static str,
    generation: u64,
    worker_pid: Option<u32>,
    last_failure: Option<String>,
    blocked: Option<String>,
    in_flight: u64,
}

impl InstanceView {
    fn from_slot(slot: &InstanceSlot, root: &Path, global_paused: bool) -> Self {
        let paused = global_paused || slot.paused;
        let online = !paused && slot.online(root);
        Self {
            instance_key: slot.key.clone(),
            adapter_id: slot.spec.adapter_id.clone(),
            enabled: slot.blocked.is_none(),
            paused,
            online,
            actual_state: actual_state(
                paused,
                online,
                slot.alive(),
                slot.last_failure.as_deref().or(slot.blocked.as_deref()),
                true,
            ),
            generation: slot.generation,
            worker_pid: slot.pid(),
            last_failure: slot.last_failure.clone(),
            blocked: slot.blocked.clone(),
            in_flight: read_instance_status_for(root, &slot.key)
                .map(|status| status.in_flight)
                .unwrap_or(0),
        }
    }

    fn to_json(&self) -> Value {
        json!({
            "instanceKey": self.instance_key,
            "adapterId": self.adapter_id,
            "enabled": self.enabled,
            "paused": self.paused,
            "online": self.online,
            "actualState": self.actual_state,
            "generation": self.generation,
            "workerPid": self.worker_pid,
            "lastFailure": self.last_failure,
            "blocked": self.blocked,
            "inFlight": self.in_flight,
        })
    }
}

impl ServiceHost {
    fn check_envelope(&self, req: &ControlRequest) -> Result<()> {
        crate::control::ipc::verify_hello(req, &self.root)
    }

    fn check_revision(&self, expected: Option<u64>) -> Result<()> {
        match expected {
            Some(rev) if rev == self.config.revision => Ok(()),
            Some(_) => Err(ControlError::new("revision_conflict", "修订冲突")),
            None => Err(ControlError::new("revision_required", "写操作缺少预期修订")),
        }
    }

    fn cached_write(&self, req: &ControlRequest) -> Option<ControlResponse> {
        if !is_write_op(req.op) {
            return None;
        }
        let id = req.operation_id.as_deref()?;
        self.operations.get(id).map(|prev| prev.response.clone())
    }

    fn remember_write(&mut self, req: &ControlRequest, resp: &ControlResponse) {
        if is_write_op(req.op)
            && resp.ok
            && let Some(id) = req.operation_id.clone()
        {
            self.operations.insert(
                id,
                StoredOp {
                    response: resp.clone(),
                },
            );
        }
    }

    fn operation_status(&self, req: &ControlRequest) -> ControlResponse {
        let Some(id) = req.operation_id.as_deref() else {
            return ControlResponse::err(
                self.config.revision,
                self.generation,
                "operation_required",
            );
        };
        match self.operations.get(id) {
            Some(stored) => stored.response.clone(),
            None => {
                ControlResponse::err(self.config.revision, self.generation, "unknown_operation")
            }
        }
    }
}

impl Drop for ServiceHost {
    fn drop(&mut self) {
        self.stop_all("host_drop");
        self.lock.take();
    }
}

fn launch_changed(old: &WorkerSpec, new: &WorkerSpec) -> bool {
    old.project_dir != new.project_dir
        || old.project_id != new.project_id
        || old.command != new.command
        || old.args != new.args
        || old.allow_loopback != new.allow_loopback
}

fn apply_start_desired(root: &Path, config: &mut ServiceConfig) {
    if config.paused {
        config.desired_state = "paused".into();
    } else if load_worker_spec(root).is_some() || !discover_instance_keys(root).is_empty() {
        config.desired_state = "running".into();
    }
}

fn current_build_service_program(root: &Path) -> Option<PathBuf> {
    let current = crate::runtime::current_program_path();
    match crate::update::installed_current_binary(root) {
        Some(installed) if installed != current => Some(current),
        None if crate::runtime::locate_service(root).program_missing => Some(current),
        _ => None,
    }
}

fn maybe_resume_registry(root: &Path) {
    let Ok(device) = atlink_client::DeviceRegistrationRecord::load_from_state_dir(root) else {
        return;
    };
    if device.unbound || device.registration_blocked {
        return;
    }
    let Some(first) = first_assistant_identity(root, &device.first_instance_key) else {
        return;
    };
    let allow_loopback = resume_allows_loopback(root, &device.hub_url);
    let opts = atlink_client::RegistryClientOptions {
        hub_url: device.hub_url,
        state_dir: root.to_path_buf(),
        allow_loopback,
    };
    let _ = atlink_client::resume_pending_registry(&opts, &first);
}

fn hub_allows_loopback(hub_url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(hub_url) else {
        return false;
    };
    if parsed.scheme() != "http" || !parsed.username().is_empty() || parsed.password().is_some() {
        return false;
    }
    match parsed.host() {
        Some(url::Host::Domain(host)) => host.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip == std::net::Ipv4Addr::LOCALHOST,
        Some(url::Host::Ipv6(ip)) => ip == std::net::Ipv6Addr::LOCALHOST,
        None => false,
    }
}

fn resume_allows_loopback(root: &Path, hub_url: &str) -> bool {
    hub_allows_loopback(hub_url) && saved_allow_loopback(root)
}

fn saved_allow_loopback(root: &Path) -> bool {
    if load_worker_spec(root).is_some_and(|spec| spec.allow_loopback) {
        return true;
    }
    discover_instance_keys(root)
        .iter()
        .any(|key| load_instance_spec(root, key).is_some_and(|spec| spec.allow_loopback))
}

fn first_assistant_identity(root: &Path, key: &str) -> Option<atlink_client::BoundIdentity> {
    atlink_client::worker_assistant_materials(root, key)
        .ok()
        .or_else(|| atlink_client::BoundIdentity::load_from_dir(root).ok())
}

fn spawn_supervisor(shared: Arc<Mutex<ServiceHost>>) {
    thread::spawn(move || {
        loop {
            {
                let mut host = shared.lock().expect("host");
                if host.quit.load(Ordering::Acquire) {
                    break;
                }
                host.poll_workers();
            }
            thread::sleep(Duration::from_millis(50));
        }
    });
}

fn spawn_registry_revocation_sync(root: PathBuf, quit: Arc<AtomicBool>) {
    thread::spawn(move || {
        while !quit.load(Ordering::Acquire) {
            sync_device_revocations(&root);
            for _ in 0..50 {
                if quit.load(Ordering::Acquire) {
                    return;
                }
                thread::sleep(Duration::from_millis(100));
            }
        }
    });
}

fn sync_device_revocations(root: &Path) {
    let Ok(device) = atlink_client::DeviceRegistrationRecord::load_from_state_dir(root) else {
        return;
    };
    if device.unbound || device.registration_blocked {
        return;
    }
    let allow_loopback = resume_allows_loopback(root, &device.hub_url);
    let opts = atlink_client::RegistryClientOptions {
        hub_url: device.hub_url,
        state_dir: root.to_path_buf(),
        allow_loopback,
    };
    let _ = atlink_client::sync_revoked_assistants(&opts);
}

const MAX_CONCURRENT_UPDATE_REQUESTS: usize = 4;

fn ipc_loop(server: &IpcServer, shared: Arc<Mutex<ServiceHost>>) {
    let active_updates = Arc::new(AtomicUsize::new(0));
    loop {
        if shared.lock().expect("host").quit.load(Ordering::Acquire) {
            break;
        }
        let Ok(Some(accepted)) = server.accept_request() else {
            continue;
        };
        if accepted.request().op == ControlOp::Update {
            let (stream, req) = accepted.into_request();
            if active_updates.fetch_add(1, Ordering::AcqRel) >= MAX_CONCURRENT_UPDATE_REQUESTS {
                active_updates.fetch_sub(1, Ordering::AcqRel);
                let _ = stream.reply(&ControlResponse::err(0, 0, "update_busy"));
                continue;
            }
            let shared_worker = Arc::clone(&shared);
            let counter = Arc::clone(&active_updates);
            thread::spawn(move || {
                let resp = ServiceHost::handle_shared(&shared_worker, req);
                let _ = stream.reply(&resp);
                counter.fetch_sub(1, Ordering::AcqRel);
            });
            continue;
        }
        let (stream, req) = accepted.into_request();
        let resp = ServiceHost::handle_shared(&shared, req);
        let _ = stream.reply(&resp);
    }
}

fn pause_reason(config: &ServiceConfig) -> Option<&'static str> {
    config.paused.then_some("user_pause")
}

fn snapshot_drain_negotiated(root: &Path, instances: &[InstanceView]) -> bool {
    let online: Vec<_> = instances.iter().filter(|item| item.online).collect();
    if !online.is_empty() {
        return online.iter().all(|item| {
            read_instance_status_for(root, &item.instance_key)
                .is_some_and(|status| status.drain_negotiated)
        });
    }
    match read_worker_status(root) {
        Some(status) if status.online => status.drain_negotiated,
        _ => true,
    }
}

fn snapshot_in_flight(root: &Path, instances: &[InstanceView]) -> u64 {
    let mut total = 0;
    if instances.is_empty() {
        if let Some(status) = read_worker_status(root) {
            total += status.in_flight;
        }
        return total;
    }
    for item in instances {
        if let Some(status) = read_instance_status_for(root, &item.instance_key) {
            total += status.in_flight;
        }
    }
    total
}

fn read_instance_status_for(root: &Path, key: &str) -> Option<super::status::WorkerStatus> {
    if key.is_empty() {
        read_worker_status(root)
    } else {
        read_instance_status(root, key)
    }
}

fn user_quit_path(root: &Path) -> PathBuf {
    root.join("runtime").join(USER_QUIT_FILE)
}

fn write_user_quit(root: &Path) -> Result<()> {
    let path = user_quit_path(root);
    atlink_client::atomic_write_0600(&path, b"user-quit\n")
        .map_err(|e| ControlError::new("quit_write", e.to_string()))
}

fn clear_user_quit(root: &Path) {
    let _ = std::fs::remove_file(user_quit_path(root));
}

pub fn save_spec_from_cli(root: &Path, spec: &WorkerSpec) -> Result<()> {
    super::spec::save_launch_spec(root, spec)
}

/// 供测试读取当前配置。
#[cfg(test)]
pub fn load_config(root: &Path) -> Result<ServiceConfig> {
    ConfigStore::open(root)?.load_or_default()
}

#[cfg(test)]
pub fn user_quit_marked(root: &Path) -> bool {
    user_quit_path(root).is_file()
}

#[cfg(test)]
mod loopback_tests {
    use super::{hub_allows_loopback, resume_allows_loopback};
    use crate::service::WorkerSpec;
    use crate::service::spec::save_worker_spec;
    use std::path::PathBuf;

    #[test]
    fn hub_allows_loopback_requires_exact_http_loopback_host() {
        assert!(hub_allows_loopback("http://127.0.0.1:8787/"));
        assert!(hub_allows_loopback("http://localhost:8787"));
        assert!(hub_allows_loopback("http://[::1]/link"));
        assert!(!hub_allows_loopback("http://127.0.0.1.evil.example/"));
        assert!(!hub_allows_loopback("http://localhost.evil.example/"));
        assert!(!hub_allows_loopback("http://127.0.0.1@evil.example/"));
        assert!(!hub_allows_loopback("http://localhost@evil.example/"));
        assert!(!hub_allows_loopback("https://127.0.0.1/"));
        assert!(!hub_allows_loopback("https://hub.example/"));
    }

    #[test]
    fn resume_loopback_requires_saved_allow_loopback_switch() {
        let root = PathBuf::from(format!(
            "/tmp/atl-loop-{}-{}",
            std::process::id(),
            atlink_client::generate_random_hex_id(3).unwrap()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("project")).unwrap();
        let spec = WorkerSpec {
            projects: vec![],
            approval_timeout_secs: 180,
            assistant_alias: String::new(),
            project_id: "default".into(),
            project_dir: root.join("project").to_string_lossy().into_owned(),
            command: "python3".into(),
            args: Vec::new(),
            allow_loopback: false,
            instance_key: String::new(),
            adapter_id: String::new(),
        };
        save_worker_spec(&root, &spec).unwrap();
        assert!(!resume_allows_loopback(&root, "http://127.0.0.1:9/"));
        let mut enabled = spec;
        enabled.allow_loopback = true;
        save_worker_spec(&root, &enabled).unwrap();
        assert!(resume_allows_loopback(&root, "http://127.0.0.1:9/"));
        assert!(!resume_allows_loopback(
            &root,
            "http://127.0.0.1.evil.example/"
        ));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn handle_shared_releases_mutex_while_update_runs() {
        use super::{ServiceHost, ServiceOptions};
        use crate::control::contract::{ControlOp, ControlRequest, ControlResponse};
        use serde_json::json;
        use std::sync::{Arc, Mutex, mpsc};
        use std::time::Duration;

        let root = std::env::temp_dir().join(format!(
            "atlink-shared-upd-{}",
            atlink_client::generate_random_hex_id(6).unwrap()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let mut opts = ServiceOptions::new(root.clone());
        opts.skip_panel = true;
        let host = ServiceHost::start(opts).unwrap();
        let ipc_root = host.root.to_string_lossy().into_owned();
        let rev = host.config.revision;
        let shared = Arc::new(Mutex::new(host));

        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let mut upd_req = ControlRequest::new(ControlOp::Update, &ipc_root);
        upd_req.expected_revision = Some(rev);
        upd_req.operation_id = Some("upd-lock-test".into());
        upd_req.payload = json!({ "action": "check" });

        let shared_upd = Arc::clone(&shared);
        let worker = std::thread::spawn(move || {
            ServiceHost::handle_shared_with(&shared_upd, upd_req, |_root, r, g, _p| {
                let _ = entered_tx.send(());
                let _ = release_rx.recv_timeout(Duration::from_secs(2));
                ControlResponse::ok(r, g, json!({ "available": false }))
            })
        });

        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("update entered");
        let (snap_tx, snap_rx) = mpsc::channel();
        let shared_snap = Arc::clone(&shared);
        let snap_req = ControlRequest::new(ControlOp::Snapshot, &ipc_root);
        std::thread::spawn(move || {
            let resp = ServiceHost::handle_shared(&shared_snap, snap_req);
            let _ = snap_tx.send(resp.ok);
        });
        assert!(
            snap_rx
                .recv_timeout(Duration::from_millis(500))
                .expect("snapshot must not block behind update"),
        );

        let _ = release_tx.send(());
        assert!(worker.join().unwrap().ok);
        let _ = std::fs::remove_dir_all(&root);
    }
}
