use super::host::{ServiceHost, ServiceOptions, load_config, user_quit_marked};
use super::spec::save_worker_spec;
use super::status::online_from_status;
use super::{WorkerSpec, WorkerStatus, panel_online_phase};
use crate::control::contract::{ControlOp, ControlRequest};
use crate::control::ipc::IpcClient;
use crate::runtime::reject_if_writer_conflict;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

fn short_root(tag: &str) -> PathBuf {
    let root = PathBuf::from(format!(
        "/tmp/atlw04-{}-{}-{}",
        std::process::id(),
        tag,
        atlink_client::generate_random_hex_id(4).unwrap()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn isolated_home(root: &Path) -> PathBuf {
    let home = root.join("home");
    std::fs::create_dir_all(&home).unwrap();
    home
}

fn sample_spec(root: &Path) -> WorkerSpec {
    let project = root.join("project");
    std::fs::create_dir_all(&project).unwrap();
    WorkerSpec {
        project_id: "default".into(),
        project_dir: project.to_string_lossy().into_owned(),
        command: "python3".into(),
        args: vec!["30".into()],
        allow_loopback: true,
        instance_key: String::new(),
        adapter_id: String::new(),
    }
}

fn spawn_host(root: PathBuf, worker: Option<PathBuf>) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let mut options = ServiceOptions::new(root);
        options.worker_program = worker;
        options.skip_panel = true;
        let host = ServiceHost::start(options).expect("start host");
        host.serve_until_quit().expect("serve host");
    })
}

fn wait_ipc(root: &Path) {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(3) {
        if ipc_connects(root) {
            return;
        }
        thread::sleep(Duration::from_millis(20));
    }
    panic!("IPC 未就绪");
}

fn ipc_connects(root: &Path) -> bool {
    #[cfg(unix)]
    {
        std::os::unix::net::UnixStream::connect(root.join("runtime").join("control.sock")).is_ok()
    }
    #[cfg(not(unix))]
    {
        crate::runtime::locate_service(root).ipc_up
    }
}

fn ipc_root(root: &Path) -> String {
    root.canonicalize()
        .unwrap_or_else(|_| root.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

#[cfg(unix)]
#[test]
fn snapshot_reports_drain_negotiation_and_in_flight() {
    let root = short_root("drain");
    let handle = spawn_host(root.clone(), None);
    wait_ipc(&root);
    let snap = snapshot(&root);
    assert_eq!(snap["drainNegotiated"], true, "{snap}");
    assert_eq!(snap["inFlight"], 0, "{snap}");
    stop_host(&root);
    let _ = handle.join();
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn platform_install_refuses_real_home_and_accepts_isolated_home() {
    let root = short_root("pinst");
    let home = isolated_home(&root);
    let handle = spawn_host(root.clone(), None);
    wait_ipc(&root);
    let rev = snap_revision(&root);
    let mut req = ControlRequest::new(ControlOp::PlatformInstall, ipc_root(&root));
    req.expected_revision = Some(rev);
    req.operation_id = Some("pinst-real".into());
    req.payload = json!({
        "launcherPath": root.join("launcher").to_string_lossy(),
        "loginStart": false
    });
    std::fs::write(root.join("launcher"), b"#!/bin/sh\n").unwrap();
    let denied = IpcClient::call(&root, &req).unwrap();
    assert!(!denied.ok, "{denied:?}");
    assert_ne!(denied.error.as_deref(), Some("not_implemented"));

    unsafe { std::env::set_var("ATLINK_PLATFORM_HOME", &home) };
    req.operation_id = Some("pinst-iso".into());
    req.expected_revision = Some(snap_revision(&root));
    let installed = IpcClient::call(&root, &req).unwrap();
    unsafe { std::env::remove_var("ATLINK_PLATFORM_HOME") };
    assert!(installed.ok, "{installed:?}");
    assert_eq!(installed.result.unwrap()["installed"], true);
    stop_host(&root);
    let _ = handle.join();
    let _ = std::fs::remove_dir_all(&root);
}

fn snapshot(root: &Path) -> serde_json::Value {
    let req = ControlRequest::new(ControlOp::Snapshot, ipc_root(root));
    let resp = IpcClient::call(root, &req).unwrap();
    assert!(resp.ok, "{resp:?}");
    resp.result.unwrap()
}

fn write_op(root: &Path, op: ControlOp, rev: u64, id: &str) -> crate::control::ControlResponse {
    let mut req = ControlRequest::new(op, ipc_root(root));
    req.expected_revision = Some(rev);
    req.operation_id = Some(id.into());
    IpcClient::call(root, &req).unwrap()
}

fn stop_host(root: &Path) {
    let snap = snapshot(root);
    let rev = snap_revision(root);
    let _ = write_op(root, ControlOp::Quit, rev, "test-quit");
    let _ = snap;
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(3) {
        if !crate::runtime::locate_service(root).lock_held {
            return;
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn snap_revision(root: &Path) -> u64 {
    let req = ControlRequest::new(ControlOp::Snapshot, ipc_root(root));
    IpcClient::call(root, &req).unwrap().revision
}

#[test]
fn connecting_phase_is_not_online() {
    assert_eq!(panel_online_phase(false), "connecting");
    assert_eq!(panel_online_phase(true), "running");
    assert!(!online_from_status(
        Some(&WorkerStatus {
            generation: 1,
            online: false,
            phase: "failed".into(),
            reason: Some("initialize".into()),
            pid: 1,
            drain_negotiated: false,
            in_flight: 0,
        }),
        1,
        true
    ));
}

#[cfg(unix)]
#[test]
fn empty_probe_does_not_break_snapshot() {
    let root = short_root("probe");
    let _home = isolated_home(&root);
    let handle = spawn_host(root.clone(), None);
    wait_ipc(&root);
    let sock = root.join("runtime").join("control.sock");
    let _ = std::os::unix::net::UnixStream::connect(&sock).unwrap();
    let snap = snapshot(&root);
    assert_eq!(snap["online"], false);
    stop_host(&root);
    let _ = handle.join();
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn hung_worker_still_answers_ipc() {
    let root = short_root("hung");
    let _home = isolated_home(&root);
    save_worker_spec(&root, &sample_spec(&root)).unwrap();
    let handle = spawn_host(root.clone(), Some(PathBuf::from("/bin/sleep")));
    wait_ipc(&root);
    thread::sleep(Duration::from_millis(120));
    let snap = snapshot(&root);
    assert_eq!(snap["online"], false);
    assert_ne!(snap["actualState"], "online");
    let hello = ControlRequest::new(ControlOp::Hello, ipc_root(&root));
    assert!(IpcClient::call(&root, &hello).unwrap().ok);
    stop_host(&root);
    let _ = handle.join();
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn pause_persists_across_restart() {
    let root = short_root("pause");
    let _home = isolated_home(&root);
    save_worker_spec(&root, &sample_spec(&root)).unwrap();
    let handle = spawn_host(root.clone(), Some(PathBuf::from("/bin/sleep")));
    wait_ipc(&root);
    let rev = snap_revision(&root);
    let paused = write_op(&root, ControlOp::Pause, rev, "pause-1");
    assert!(paused.ok, "{paused:?}");
    assert_eq!(paused.result.unwrap()["paused"], true);
    stop_host(&root);
    let _ = handle.join();
    assert!(load_config(&root).unwrap().paused);
    let handle = spawn_host(root.clone(), Some(PathBuf::from("/bin/sleep")));
    wait_ipc(&root);
    let snap = snapshot(&root);
    assert_eq!(snap["paused"], true);
    assert_eq!(snap["actualState"], "paused");
    assert_eq!(snap["online"], false);
    stop_host(&root);
    let _ = handle.join();
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn user_quit_marks_success_and_is_not_crash() {
    let root = short_root("quit");
    let handle = spawn_host(root.clone(), None);
    wait_ipc(&root);
    stop_host(&root);
    let status = handle.join();
    assert!(status.is_ok());
    assert!(user_quit_marked(&root));
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn writer_conflict_still_holds_while_service_runs() {
    let root = short_root("writer");
    let handle = spawn_host(root.clone(), None);
    wait_ipc(&root);
    let err = reject_if_writer_conflict(&root).unwrap_err();
    assert!(err.contains("第二个账本写者"));
    let second = ServiceHost::start(ServiceOptions::new(root.clone()));
    assert!(second.is_err());
    stop_host(&root);
    let _ = handle.join();
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn pause_one_does_not_pause_all_or_look_like_quit() {
    let root = short_root("pauseone");
    let _home = isolated_home(&root);
    seed_two_sleep_instances(&root);
    let handle = spawn_host(root.clone(), Some(PathBuf::from("/bin/sleep")));
    wait_ipc(&root);
    thread::sleep(Duration::from_millis(150));
    let before = snapshot(&root);
    let rev = snap_revision(&root);
    let mut req = ControlRequest::new(ControlOp::Pause, ipc_root(&root));
    req.expected_revision = Some(rev);
    req.operation_id = Some("pause-one".into());
    req.instance_key = Some("inst-a".into());
    let paused = IpcClient::call(&root, &req).unwrap();
    assert!(paused.ok, "{paused:?}");
    let snap = paused.result.unwrap();
    assert_eq!(snap["paused"], false, "{snap}");
    assert_ne!(snap["desiredState"], "paused");
    let instances = snap["instances"].as_array().cloned().unwrap_or_default();
    let a = instances
        .iter()
        .find(|item| item["instanceKey"] == "inst-a");
    let b = instances
        .iter()
        .find(|item| item["instanceKey"] == "inst-b");
    assert_eq!(a.unwrap()["paused"], true, "{snap}");
    assert_eq!(b.unwrap()["paused"], false, "{snap}");
    assert!(!user_quit_marked(&root));
    let _ = before;
    stop_host(&root);
    let _ = handle.join();
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
fn seed_two_sleep_instances(root: &Path) {
    for key in ["inst-a", "inst-b"] {
        let dir = root.join("instances").join(key);
        std::fs::create_dir_all(&dir).unwrap();
        let project = root.join(format!("project-{key}"));
        std::fs::create_dir_all(&project).unwrap();
        let spec = WorkerSpec {
            project_id: "default".into(),
            project_dir: project.to_string_lossy().into_owned(),
            command: "python3".into(),
            args: vec!["30".into()],
            allow_loopback: true,
            instance_key: key.into(),
            adapter_id: "mock".into(),
        };
        super::spec::save_instance_spec(root, &spec).unwrap();
        atlink_client::InstanceEnablement {
            instance_key: key.into(),
            agent_id: format!("ag-{key}"),
            enabled: true,
            revoked: false,
        }
        .save(root)
        .unwrap();
        seed_instance_identity(root, key, "http://127.0.0.1:9");
    }
}

#[cfg(unix)]
fn seed_instance_identity(root: &Path, key: &str, hub_url: &str) {
    use atlink_client::{BoundIdentity, LocalLedger};
    use atlink_core::{Ed25519KeyPair, RedactedSecret};
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
    let (pkcs8, _) = Ed25519KeyPair::generate().unwrap();
    let dir = atlink_client::instance_dir(root, key).unwrap();
    BoundIdentity {
        hub_url: hub_url.into(),
        discovery_url: format!("{hub_url}/link/v0/endpoint"),
        agent_id: format!("ag-{key}"),
        agent_token: Some(RedactedSecret::new(format!("tok-{key}"))),
        ledger_id: format!("led-{key}"),
        instance_id: format!("id-{key}"),
        host_signing_pkcs8_base64: RedactedSecret::new(
            BASE64_STANDARD.encode(pkcs8.expose_bytes()),
        ),
        keyring: Default::default(),
    }
    .save_to_dir(&dir)
    .unwrap();
    let _ = LocalLedger::open(&dir, &format!("led-{key}")).unwrap();
}

#[cfg(unix)]
#[test]
fn resident_update_check_uses_real_verifier_not_stub() {
    let root = short_root("upd");
    let handle = spawn_host(root.clone(), None);
    wait_ipc(&root);
    let mut req = ControlRequest::new(ControlOp::Update, ipc_root(&root));
    req.expected_revision = Some(snap_revision(&root));
    req.operation_id = Some("upd-host".into());
    req.payload = json!({ "action": "check" });
    let resp = IpcClient::call(&root, &req).unwrap();
    assert!(resp.ok, "{resp:?}");
    let result = resp.result.unwrap();
    assert_eq!(result["available"], false, "{result}");
    assert_eq!(result["installed"], false, "{result}");
    assert!(
        result["reason"].as_str().is_some_and(|s| !s.is_empty()),
        "{result}"
    );
    stop_host(&root);
    let _ = handle.join();
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn project_id_must_not_contain_equals() {
    let root = short_root("eq");
    let mut spec = sample_spec(&root);
    spec.project_id = "a=b".into();
    let err = spec.validate().unwrap_err();
    assert_eq!(err.code, "invalid_spec");
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn stale_generation_cannot_light_online() {
    let status = WorkerStatus {
        generation: 1,
        online: true,
        phase: "online".into(),
        reason: None,
        pid: 9,
        drain_negotiated: true,
        in_flight: 0,
    };
    assert!(!online_from_status(Some(&status), 2, true));
    assert!(online_from_status(Some(&status), 1, true));
    assert!(!online_from_status(Some(&status), 1, false));
}
