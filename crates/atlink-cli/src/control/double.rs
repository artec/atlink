//! 控制面替身：实现冻结操作，不拉起真实助手或系统启动项。

use super::config::{ConfigStore, ServiceConfig};
use super::contract::{CONTROL_PROTOCOL, ControlOp, ControlRequest, ControlResponse, is_write_op};
use super::lock::InstanceLock;
use super::platform::{InstallSpec, PlatformService, TestPlatform};
use super::session::ManagementAuth;
use super::{ControlError, Result, canonical_config_root};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
struct StoredOp {
    response: ControlResponse,
}

pub struct ControlDouble {
    root: PathBuf,
    store: ConfigStore,
    config: ServiceConfig,
    generation: u64,
    lock: Option<InstanceLock>,
    auth: ManagementAuth,
    platform: TestPlatform,
    operations: HashMap<String, StoredOp>,
}

impl ControlDouble {
    pub fn start(config_root: &Path, auth: ManagementAuth) -> Result<Self> {
        let root = canonical_config_root(config_root)?;
        let lock = InstanceLock::acquire(&root)?;
        let store = ConfigStore::open(&root)?;
        let config = store.load_or_default()?;
        store.save_atomic(&config)?;
        Ok(Self {
            root,
            store,
            config,
            generation: 1,
            lock: Some(lock),
            auth,
            platform: TestPlatform::default(),
            operations: HashMap::new(),
        })
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn revision(&self) -> u64 {
        self.config.revision
    }

    pub fn auth(&self) -> &ManagementAuth {
        &self.auth
    }

    pub fn instance_lock(&self) -> &InstanceLock {
        self.lock.as_ref().expect("instance lock")
    }

    pub fn restart(config_root: &Path, auth: ManagementAuth) -> Result<Self> {
        auth.restart_clear();
        let mut next = Self::start(config_root, auth)?;
        next.generation = next.generation.saturating_add(1);
        Ok(next)
    }

    pub fn handle(&mut self, req: ControlRequest) -> ControlResponse {
        if let Err(err) = self.check_envelope(&req) {
            return ControlResponse::err(self.config.revision, self.generation, err.code);
        }
        if is_write_op(req.op)
            && let Some(id) = req.operation_id.as_deref()
            && let Some(prev) = self.operations.get(id)
        {
            return prev.response.clone();
        }
        if is_write_op(req.op)
            && let Err(err) = self.check_revision(req.expected_revision)
        {
            return ControlResponse::err(self.config.revision, self.generation, err.code);
        }
        let mut resp = self.dispatch(&req);
        resp.operation_id = req.operation_id.clone();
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
        resp
    }

    fn check_envelope(&self, req: &ControlRequest) -> Result<()> {
        if req.protocol != CONTROL_PROTOCOL {
            return Err(ControlError::new("unsupported_protocol", "协议不匹配"));
        }
        let got = PathBuf::from(&req.config_root);
        let got = got.canonicalize().unwrap_or(got);
        if got != self.root {
            return Err(ControlError::new("config_root_mismatch", "配置根不一致"));
        }
        Ok(())
    }

    fn check_revision(&self, expected: Option<u64>) -> Result<()> {
        match expected {
            Some(rev) if rev == self.config.revision => Ok(()),
            Some(_) => Err(ControlError::new("revision_conflict", "修订冲突")),
            None => Err(ControlError::new("revision_required", "写操作缺少预期修订")),
        }
    }

    fn dispatch(&mut self, req: &ControlRequest) -> ControlResponse {
        match req.op {
            ControlOp::Hello | ControlOp::Snapshot => self.snapshot(),
            ControlOp::Wake => self.wake(),
            ControlOp::Start => self.start_desired(),
            ControlOp::Pause => self.pause(),
            ControlOp::Quit => self.quit(),
            ControlOp::Update => self.update_check(req),
            ControlOp::PlatformInstall => self.platform_install(req),
            ControlOp::Configure => {
                ControlResponse::err(self.config.revision, self.generation, "unsupported_op")
            }
            ControlOp::OperationStatus => self.operation_status(req),
        }
    }

    fn snapshot(&self) -> ControlResponse {
        ControlResponse::ok(
            self.config.revision,
            self.generation,
            json!({
                "desiredState": self.config.desired_state,
                "paused": self.config.paused,
                "instances": self.config.instances,
                "managementUrl": management_url(),
            }),
        )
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

    fn start_desired(&mut self) -> ControlResponse {
        self.config.desired_state = "running".into();
        self.config.paused = false;
        self.persist()
    }

    fn pause(&mut self) -> ControlResponse {
        self.config.desired_state = "paused".into();
        self.config.paused = true;
        self.persist()
    }

    fn quit(&mut self) -> ControlResponse {
        self.config.desired_state = "stopped".into();
        self.persist()
    }

    fn persist(&mut self) -> ControlResponse {
        match self.store.save_next(self.config.clone()) {
            Ok(saved) => {
                self.config = saved;
                self.snapshot()
            }
            Err(err) => ControlResponse::err(self.config.revision, self.generation, err.code),
        }
    }

    fn update_check(&self, req: &ControlRequest) -> ControlResponse {
        crate::update::handle_control_update(
            &self.root,
            self.config.revision,
            self.generation,
            &req.payload,
        )
    }

    fn platform_install(&mut self, req: &ControlRequest) -> ControlResponse {
        let spec = InstallSpec {
            launcher_path: req
                .payload
                .get("launcherPath")
                .and_then(Value::as_str)
                .unwrap_or("")
                .into(),
            config_root: self.root.to_string_lossy().into(),
            login_start: req
                .payload
                .get("loginStart")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        };
        match self.platform.install(&spec) {
            Ok(()) => ControlResponse::ok(
                self.config.revision,
                self.generation,
                json!({"installed": true, "loginStart": spec.login_start}),
            ),
            Err(err) => ControlResponse::err(self.config.revision, self.generation, err.code),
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

impl Drop for ControlDouble {
    fn drop(&mut self) {
        self.lock.take();
    }
}

pub fn management_url() -> String {
    format!("http://{}:{}/", super::PANEL_BIND, super::PANEL_PORT)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::session::new_management_auth;
    use crate::control::test_support::short_temp_root;

    fn write_req(root: &Path, op: ControlOp, rev: u64, id: &str) -> ControlRequest {
        let mut req = ControlRequest::new(op, root.to_string_lossy().as_ref());
        req.expected_revision = Some(rev);
        req.operation_id = Some(id.into());
        req
    }

    #[test]
    fn start_then_snapshot_success_path() {
        let root = short_temp_root("dbl");
        let mut dbl = ControlDouble::start(&root, new_management_auth()).unwrap();
        let resp = dbl.handle(write_req(&root, ControlOp::Start, 1, "op-start"));
        assert!(resp.ok);
        assert_eq!(resp.revision, 2);
        let snap = dbl.handle(ControlRequest::new(
            ControlOp::Snapshot,
            root.to_string_lossy().as_ref(),
        ));
        assert_eq!(snap.result.unwrap()["desiredState"], "running");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn stale_revision_conflicts_and_duplicate_op_is_idempotent() {
        let root = short_temp_root("dblrev");
        let mut dbl = ControlDouble::start(&root, new_management_auth()).unwrap();
        let first = dbl.handle(write_req(&root, ControlOp::Pause, 1, "op-pause"));
        assert!(first.ok);
        let stale = dbl.handle(write_req(&root, ControlOp::Start, 1, "op-start"));
        assert_eq!(stale.error.as_deref(), Some("revision_conflict"));
        assert_eq!(stale.revision, 2);
        let dup = dbl.handle(write_req(&root, ControlOp::Pause, 1, "op-pause"));
        assert_eq!(dup.revision, first.revision);
        assert_eq!(dbl.revision(), 2);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn wake_url_has_no_credentials_and_restart_clears_session() {
        let root = short_temp_root("dblwake");
        let auth = new_management_auth();
        let mut dbl = ControlDouble::start(&root, auth.clone()).unwrap();
        let wake = dbl.handle(ControlRequest::new(
            ControlOp::Wake,
            root.to_string_lossy().as_ref(),
        ));
        let result = wake.result.unwrap();
        let url = result["managementUrl"].as_str().unwrap();
        assert_eq!(url, "http://127.0.0.1:9527/");
        assert!(!url.contains('?'));
        let pairing = result["pairingToken"].as_str().unwrap();
        let session = auth.claim_pairing_token(pairing).unwrap();
        drop(dbl);
        let restarted = ControlDouble::restart(&root, auth.clone()).unwrap();
        assert!(auth.lookup(&session.token).is_err());
        assert!(restarted.generation() >= 1);
        let _ = std::fs::remove_dir_all(&root);
    }
}
