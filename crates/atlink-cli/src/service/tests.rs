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
        projects: vec![],
        approval_timeout_secs: 180,
        assistant_alias: String::new(),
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
    // 使用子进程避免并发用例互相修改 HOME。显式检查真实目录匹配规则，
    // IPC 拒绝用例不向真实 HOME 指定任何安装路径。
    const CASE: &str = "ATLINK_TEST_INSTALL_CASE";
    if let Ok(case) = std::env::var(CASE) {
        check_install_ipc(case == "isolated");
        return;
    }
    let root = short_root("pinst");
    let home = isolated_home(&root);
    let name = "service::tests::platform_install_refuses_real_home_and_accepts_isolated_home";
    let same = crate::platform::resolve_isolated_platform_home(home.to_str(), None, Some(&home));
    assert!(same.is_err());
    for case in ["unconfigured", "isolated"] {
        let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", name])
            .env(CASE, case)
            .env_remove("ATLINK_PLATFORM_HOME")
            .env_remove("HOME");
        if case == "isolated" {
            cmd.env("ATLINK_PLATFORM_HOME", &home);
        }
        let out = cmd.output().unwrap();
        let log = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && log.contains("1 passed"),
            "{log} {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[cfg(unix)]
fn check_install_ipc(isolated: bool) {
    let root = short_root("install-check");
    let handle = spawn_host(root.clone(), None);
    wait_ipc(&root);
    let mut req = ControlRequest::new(ControlOp::PlatformInstall, ipc_root(&root));
    req.expected_revision = Some(snap_revision(&root));
    req.operation_id = Some("install".into());
    req.payload = json!({"launcherPath":root.join("launcher"),"loginStart":false});
    std::fs::write(root.join("launcher"), b"#!/bin/sh\n").unwrap();
    let result = IpcClient::call(&root, &req).unwrap();
    stop_host(&root);
    handle.join().unwrap();
    std::fs::remove_dir_all(root).unwrap();
    if isolated {
        assert!(result.ok, "{result:?}");
        assert_eq!(result.result.unwrap()["installed"], true);
    } else {
        assert!(!result.ok, "{result:?}");
        assert_eq!(result.error.as_deref(), Some("isolated_home_required"));
    }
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
            projects: vec![],
            approval_timeout_secs: 180,
            assistant_alias: String::new(),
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
    use atlink_client::{BoundIdentity, DeviceRegistrationRecord, LocalLedger};
    use atlink_core::{Ed25519KeyPair, RedactedSecret};
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
    let (pkcs8, _) = Ed25519KeyPair::generate().unwrap();
    if DeviceRegistrationRecord::load_from_state_dir(root).is_err() {
        DeviceRegistrationRecord {
            hub_url: hub_url.into(),
            discovery_url: format!("{hub_url}/link/v0/endpoint"),
            device_id: "dev-test".into(),
            device_token: None,
            device_signing_pkcs8_base64: RedactedSecret::new(
                BASE64_STANDARD.encode(pkcs8.expose_bytes()),
            ),
            add_assistants: true,
            first_agent_id: format!("ag-{key}"),
            first_instance_key: key.into(),
            unbound: false,
            registration_blocked: false,
        }
        .save_to_state_dir(root)
        .unwrap();
    }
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

#[cfg(unix)]
#[test]
fn running_configure_restarts_worker_on_new_project_dir() {
    use std::os::unix::fs::PermissionsExt;
    let root = short_root("reconf");
    let old_dir = root.join("project-old");
    let new_dir = root.join("project-new");
    std::fs::create_dir_all(&old_dir).unwrap();
    std::fs::create_dir_all(&new_dir).unwrap();
    let spec = WorkerSpec {
        projects: vec![],
        approval_timeout_secs: 180,
        assistant_alias: String::new(),
        project_id: "default".into(),
        project_dir: old_dir.to_string_lossy().into_owned(),
        command: "python3".into(),
        args: vec!["30".into()],
        allow_loopback: false,
        instance_key: "inst-key-0002".into(),
        adapter_id: "codex".into(),
    };
    super::spec::save_instance_spec(&root, &spec).unwrap();
    seed_instance_identity(&root, "inst-key-0002", "https://link.example.test");
    atlink_client::InstanceEnablement {
        instance_key: "inst-key-0002".into(),
        agent_id: "ag-inst-key-0002".into(),
        enabled: true,
        revoked: false,
    }
    .save(&root)
    .unwrap();
    let store = crate::control::ConfigStore::open(&root).unwrap();
    let mut cfg = store.load_or_default().unwrap();
    cfg.instances.push(crate::control::InstanceConfig {
        instance_key: "inst-key-0002".into(),
        adapter_id: "codex".into(),
        enabled: true,
    });
    cfg.desired_state = "running".into();
    store.save_atomic(&cfg).unwrap();
    let sleeper = root.join("sleeper.sh");
    std::fs::write(&sleeper, "#!/bin/sh\nsleep 30\n").unwrap();
    std::fs::set_permissions(&sleeper, std::fs::Permissions::from_mode(0o755)).unwrap();
    let handle = spawn_host(root.clone(), Some(sleeper.clone()));
    wait_ipc(&root);
    let marker = sleeper.to_string_lossy().into_owned();
    let first = wait_marked_pid(&marker);
    let rev = snap_revision(&root);
    let mut req = ControlRequest::new(ControlOp::Configure, ipc_root(&root));
    req.operation_id = Some("reconf-dir".into());
    req.expected_revision = Some(rev);
    req.payload = json!({
        "adapterId": "codex",
        "enabled": true,
        "projectId": "default",
        "projectDir": new_dir.to_string_lossy(),
        "allowLoopback": false
    });
    let changed = IpcClient::call(&root, &req).unwrap();
    assert!(changed.ok, "{changed:?}");
    let second = wait_replacement_pid(&marker, first);
    assert_ne!(second, first);
    assert!(!pid_alive(first));
    let spec = std::fs::read_to_string(
        root.join("runtime")
            .join("workers")
            .join("inst-key-0002")
            .join("worker-spec.json"),
    )
    .unwrap();
    assert!(
        spec.contains(&new_dir.to_string_lossy().to_string()),
        "{spec}"
    );
    assert!(changed.generation > 1, "{changed:?}");
    stop_host(&root);
    let _ = handle.join();
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
fn wait_marked_pid(marker: &str) -> u32 {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(4) {
        if let Some(pid) = child_pid_matching(|cmd| cmd.contains(marker)) {
            return pid;
        }
        thread::sleep(Duration::from_millis(40));
    }
    panic!("没有等到带标记的工作进程");
}

#[cfg(unix)]
fn wait_replacement_pid(marker: &str, old: u32) -> u32 {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(4) {
        if !pid_alive(old)
            && let Some(pid) =
                child_pid_matching(|cmd| cmd.contains(marker) && !cmd.contains(&old.to_string()))
        {
            return pid;
        }
        thread::sleep(Duration::from_millis(40));
    }
    panic!("更换目录后没有拉起新的工作进程");
}

#[cfg(unix)]
fn child_pid_matching(pred: impl Fn(&str) -> bool) -> Option<u32> {
    let parent = std::process::id();
    let out = std::process::Command::new("ps")
        .args(["-ax", "-o", "pid=,ppid=,command="])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .find_map(|line| {
            let mut parts = line.split_whitespace();
            let pid = parts.next()?.parse::<u32>().ok()?;
            let ppid = parts.next()?.parse::<u32>().ok()?;
            let cmd = parts.collect::<Vec<_>>().join(" ");
            if ppid == parent && pred(&cmd) {
                Some(pid)
            } else {
                None
            }
        })
}

#[cfg(unix)]
fn pid_alive(pid: u32) -> bool {
    std::process::Command::new("ps")
        .args(["-p", &pid.to_string()])
        .output()
        .is_ok_and(|out| out.status.success())
}

#[cfg(unix)]
#[test]
fn online_configure_keeps_instance_and_replays_do_not_stick() {
    let root = short_root("cfg-live");
    let first = root.join("project-a");
    let second = root.join("project-b");
    std::fs::create_dir_all(&first).unwrap();
    std::fs::create_dir_all(&second).unwrap();
    let store = crate::control::ConfigStore::open(&root).unwrap();
    let mut cfg = store.load_or_default().unwrap();
    cfg.instances.push(crate::control::InstanceConfig {
        instance_key: "inst-key-0002".into(),
        adapter_id: "codex".into(),
        enabled: false,
    });
    store.save_atomic(&cfg).unwrap();
    let (pkcs8, _) = atlink_core::Ed25519KeyPair::generate().unwrap();
    atlink_client::DeviceRegistrationRecord {
        hub_url: "https://link.example.test".into(),
        discovery_url: "https://link.example.test/link/v0/endpoint".into(),
        device_id: "dev-cfg".into(),
        device_token: None,
        device_signing_pkcs8_base64: atlink_core::RedactedSecret::new(base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            pkcs8.expose_bytes(),
        )),
        add_assistants: false,
        first_agent_id: String::new(),
        first_instance_key: "inst-unassigned".into(),
        unbound: false,
        registration_blocked: false,
    }
    .save_to_state_dir(&root)
    .unwrap();
    atlink_client::InstanceEnablement {
        instance_key: "inst-key-0002".into(),
        agent_id: "ag-codex".into(),
        enabled: false,
        revoked: false,
    }
    .save(&root)
    .unwrap();
    let handle = spawn_host(root.clone(), None);
    wait_ipc(&root);
    let configure = |id: &str, enabled: bool, dir: &Path, rev: u64| {
        let mut req = ControlRequest::new(ControlOp::Configure, ipc_root(&root));
        req.operation_id = Some(id.into());
        req.expected_revision = Some(rev);
        req.payload = json!({
            "adapterId": "codex",
            "enabled": enabled,
            "projectId": "default",
            "projectDir": dir.to_string_lossy(),
            "allowLoopback": false
        });
        IpcClient::call(&root, &req).unwrap()
    };
    let rev0 = snap_revision(&root);
    let enabled = configure("cfg-enable-1", true, &first, rev0);
    assert!(enabled.ok, "{enabled:?}");
    assert_eq!(enabled.revision, rev0 + 1, "单次配置应仅递增一次修订");
    let disk = std::fs::read_to_string(root.join("service.json")).unwrap();
    assert!(disk.contains("inst-key-0002"), "{disk}");
    assert!(disk.contains("\"enabled\": true"), "{disk}");
    let spec_path = root
        .join("runtime")
        .join("workers")
        .join("inst-key-0002")
        .join("worker-spec.json");
    let spec = std::fs::read_to_string(&spec_path).unwrap();
    assert!(spec.contains("\"allowLoopback\": false"), "{spec}");
    assert!(
        spec.contains(&first.to_string_lossy().to_string()),
        "{spec}"
    );
    let disabled = configure("cfg-disable-2", false, &first, enabled.revision);
    assert!(disabled.ok, "{disabled:?}");
    assert_eq!(disabled.revision, enabled.revision + 1);
    let disk = std::fs::read_to_string(root.join("service.json")).unwrap();
    assert!(disk.contains("inst-key-0002"), "{disk}");
    assert!(disk.contains("\"enabled\": false"), "{disk}");
    let again = configure("cfg-enable-3", true, &second, disabled.revision);
    assert!(again.ok, "{again:?}");
    assert_eq!(again.revision, disabled.revision + 1);
    let spec = std::fs::read_to_string(&spec_path).unwrap();
    assert!(
        spec.contains(&second.to_string_lossy().to_string()),
        "{spec}"
    );
    stop_host(&root);
    let _ = handle.join();
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn reconfigure_resets_backoff_and_revives_worker() {
    use std::os::unix::fs::PermissionsExt;
    let root = short_root("cfg-revive");
    let bad_dir = root.join("project-bad");
    let good_dir = root.join("project-good");
    std::fs::create_dir_all(&bad_dir).unwrap();
    std::fs::create_dir_all(&good_dir).unwrap();
    seed_revival(&root, &bad_dir);
    // 首次用坏目录退出触发失败退避；改回好目录后应立即清空退避并拉起活进程。
    let gate_file = root.join("allow-run");
    let worker = root.join("conditional-worker.sh");
    std::fs::write(
        &worker,
        format!(
            "#!/bin/sh\nif [ ! -f \"{}\" ]; then exit 1; fi\nsleep 30\n",
            gate_file.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&worker, std::fs::Permissions::from_mode(0o755)).unwrap();
    let handle = spawn_host(root.clone(), Some(worker.clone()));
    wait_ipc(&root);
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(3) {
        let snap = snapshot(&root);
        if snap["lastFailure"].is_string() {
            break;
        }
        thread::sleep(Duration::from_millis(30));
    }
    std::fs::write(&gate_file, b"ok").unwrap();
    let mut req = ControlRequest::new(ControlOp::Configure, ipc_root(&root));
    req.operation_id = Some("revive-dir".into());
    req.expected_revision = Some(snap_revision(&root));
    req.payload = json!({
        "adapterId": "codex",
        "enabled": true,
        "projectId": "default",
        "projectDir": good_dir.to_string_lossy(),
        "allowLoopback": false
    });
    let resp = IpcClient::call(&root, &req).unwrap();
    assert!(resp.ok, "{resp:?}");
    let marker = worker.to_string_lossy().into_owned();
    let pid = wait_marked_pid(&marker);
    assert!(pid_alive(pid));
    stop_host(&root);
    let _ = handle.join();
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn configure_rejects_unbound_assistant_with_bind_hint() {
    let root = short_root("unbound");
    let _home = isolated_home(&root);
    let project = root.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let handle = spawn_host(root.clone(), None);
    wait_ipc(&root);
    let mut req = ControlRequest::new(ControlOp::Configure, ipc_root(&root));
    req.operation_id = Some("cfg-unbound".into());
    req.expected_revision = Some(snap_revision(&root));
    req.payload = json!({
        "adapterId": "grok",
        "enabled": true,
        "projectId": "default",
        "projectDir": project.to_string_lossy(),
        "allowLoopback": false
    });
    let resp = IpcClient::call(&root, &req).unwrap();
    assert!(!resp.ok, "{resp:?}");
    let err = resp.error.unwrap_or_default();
    assert!(err.contains("尚未绑定账号"), "{err}");
    assert!(err.contains("npx @artec/atlink bind"), "{err}");
    assert!(!err.contains("未找到设备登记材料"), "{err}");
    assert!(!root.join("runtime").join("worker-spec.json").exists());
    assert!(root.join("instances").read_dir().is_err());
    stop_host(&root);
    let _ = handle.join();
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn exclusive_write_helper_stops_running_service_and_releases_lock() {
    let root = short_root("exclusive");
    let _home = isolated_home(&root);
    let handle = spawn_host(root.clone(), None);
    wait_ipc(&root);
    assert!(reject_if_writer_conflict(&root).is_err());
    assert_eq!(snapshot(&root)["panelEnabled"], false);
    assert!(super::stop_service_for_exclusive_write(&root).unwrap());
    let _ = handle.join();
    assert!(reject_if_writer_conflict(&root).is_ok());
    assert!(!super::stop_service_for_exclusive_write(&root).unwrap());
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn revoked_instances_leave_snapshot_and_config_but_keep_tombstone() {
    let root = short_root("prune-revoked");
    let _home = isolated_home(&root);
    seed_two_sleep_instances(&root);
    let mut revoked = atlink_client::InstanceEnablement::load(&root, "inst-b").unwrap();
    revoked.enabled = false;
    revoked.revoked = true;
    revoked.save(&root).unwrap();
    let store = crate::control::ConfigStore::open(&root).unwrap();
    let mut cfg = store.load_or_default().unwrap();
    cfg.instances = vec![
        crate::control::InstanceConfig {
            instance_key: "inst-a".into(),
            adapter_id: "codex".into(),
            enabled: true,
        },
        crate::control::InstanceConfig {
            instance_key: "inst-b".into(),
            adapter_id: "claude".into(),
            enabled: true,
        },
    ];
    cfg.desired_state = "running".into();
    store.save_atomic(&cfg).unwrap();

    let handle = spawn_host(root.clone(), Some(PathBuf::from("/bin/sleep")));
    wait_ipc(&root);
    let snap = snapshot(&root);
    let instances = snap["instances"].as_array().cloned().unwrap_or_default();
    assert_eq!(instances.len(), 1, "{snap}");
    assert_eq!(instances[0]["instanceKey"], "inst-a");
    let disk = crate::control::ConfigStore::open(&root)
        .unwrap()
        .load_or_default()
        .unwrap();
    assert_eq!(disk.instances.len(), 1);
    assert_eq!(disk.instances[0].instance_key, "inst-a");
    assert!(!root.join("runtime").join("workers").join("inst-b").exists());
    assert!(root.join("instances").join("inst-b").exists());
    assert!(
        atlink_client::InstanceEnablement::load(&root, "inst-b")
            .unwrap()
            .revoked
    );
    stop_host(&root);
    let _ = handle.join();
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn revoked_instances_cannot_return_through_a_shared_worker_spec() {
    let root = short_root("revoked-fallback");
    seed_two_sleep_instances(&root);
    save_worker_spec(&root, &sample_spec(&root)).unwrap();
    let mut options = ServiceOptions::new(root.clone());
    options.skip_panel = true;
    options.worker_program = Some(PathBuf::from("/bin/sleep"));
    let mut host = ServiceHost::start(options).unwrap();
    let mut row = atlink_client::InstanceEnablement::load(&root, "inst-b").unwrap();
    row.enabled = false;
    row.save(&root).unwrap();
    let disabled = host.handle(ControlRequest::new(ControlOp::Snapshot, ipc_root(&root)));
    let disabled = disabled.result.unwrap();
    assert_eq!(disabled["instances"][1]["instanceKey"], "inst-b");
    assert_eq!(disabled["instances"][1]["enabled"], false);
    assert!(disabled["instances"][1]["workerPid"].is_null());
    row.revoked = true;
    row.save(&root).unwrap();
    for _ in 0..2 {
        let resp = host.handle(ControlRequest::new(ControlOp::Snapshot, ipc_root(&root)));
        let snap = resp.result.unwrap();
        let rows = snap["instances"].as_array().unwrap();
        assert_eq!(rows.len(), 1, "{snap}");
        assert_eq!(rows[0]["instanceKey"], "inst-a");
    }
    drop(host);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn legacy_spec_migrates_to_restricted_single_grant_without_implicit_expansion() {
    let root = short_root("legacy");
    let spec = sample_spec(&root);
    let mut old = json!({"projectId":"default","projectDir":spec.project_dir,"command":"fake"});
    let parsed: WorkerSpec = serde_json::from_value(old.clone()).unwrap();
    assert_eq!(parsed.approval_timeout_secs, 180);
    assert_eq!(parsed.projects.len(), 1);
    let grant = &parsed.projects[0];
    assert!(grant.is_default && grant.allow_attachments);
    assert!(!grant.allow_artifacts && !grant.allow_remote_memory && !grant.allow_remote_skills);
    assert_eq!(grant.detail_preview, "strict_summary");
    old["projects"] = json!([]);
    assert!(serde_json::from_value::<WorkerSpec>(old).is_err());
    let disk = json!({"projects":parsed.projects,"command":"fake"});
    assert_eq!(serde_json::from_value::<WorkerSpec>(disk).unwrap(), parsed);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn project_grants_reject_duplicate_alias_paths_and_unsafe_timeout() {
    let root = short_root("access");
    let mut spec = sample_spec(&root);
    let mut grants = spec.grants();
    let mut item = grants[0].clone();
    item.host_dir = root.join("第二项目").to_string_lossy().into_owned();
    std::fs::create_dir_all(&item.host_dir).unwrap();
    item.is_default = false;
    grants.push(item);
    assert!(spec.replace_projects(grants.clone(), 180).is_err());
    grants[1].project_id = "other".into();
    for name in [
        "C:\\private",
        "/Users/me",
        "Bearer abc",
        "sk-private",
        "a\nB",
    ] {
        grants[1].alias = name.into();
        assert!(spec.replace_projects(grants.clone(), 180).is_err());
    }
    grants[1].alias = "报告".into();
    grants[1].access_mode = "readonly".into();
    assert!(spec.replace_projects(grants.clone(), 59).is_err());
    assert!(spec.replace_projects(grants.clone(), 601).is_err());
    spec.replace_projects(grants.clone(), 600).unwrap();
    assert_eq!(spec.grants()[1].access_mode, "readonly");
    let mut unsafe_spec = spec.clone();
    unsafe_spec.projects[1].allow_artifacts = true;
    assert!(unsafe_spec.validate().is_err());
    #[cfg(unix)]
    {
        let alias = root.join("alias");
        std::os::unix::fs::symlink(&grants[0].host_dir, &alias).unwrap();
        unsafe_spec.projects[1].allow_artifacts = false;
        unsafe_spec.projects[1].host_dir = alias.to_str().unwrap().to_owned();
        assert!(unsafe_spec.validate().is_err());
    }
    grants[1].host_dir = grants[0].host_dir.clone();
    assert!(spec.replace_projects(grants, 180).is_err());
    std::fs::remove_dir_all(root).unwrap();
}

#[cfg(unix)]
#[test]
fn matrix_writes_are_scoped_atomic_and_require_current_revision() {
    let root = short_root("matrix");
    seed_two_sleep_instances(&root);
    let store = crate::control::ConfigStore::open(&root).unwrap();
    let mut cfg = store.load_or_default().unwrap();
    cfg.paused = true;
    store.save_atomic(&cfg).unwrap();
    let mut options = ServiceOptions::new(root.clone());
    options.skip_panel = true;
    let mut host = ServiceHost::start(options).unwrap();
    let before = super::load_instance_spec(&root, "inst-a").unwrap();
    let old_b = super::load_instance_spec(&root, "inst-b").unwrap();
    let mut projects = before.grants();
    for (id, name) in [("docs", "文档"), ("source", "源码")] {
        let path = root.join(name);
        std::fs::create_dir_all(&path).unwrap();
        let mut g = projects[0].clone();
        g.is_default = false;
        g.project_id = id.into();
        g.alias = name.into();
        g.host_dir = path.to_string_lossy().into_owned();
        g.access_mode = "readonly".into();
        projects.push(g);
    }
    let mut req = ControlRequest::new(ControlOp::Configure, ipc_root(&root));
    req.expected_revision = Some(cfg.revision);
    req.operation_id = Some("add".into());
    req.instance_key = Some("inst-a".into());
    req.payload = json!({"action":"projects","projects":projects,"approvalTimeoutSecs":250});
    let result = host.handle(req.clone());
    assert!(result.ok, "{result:?}");
    assert_eq!(result.revision, cfg.revision + 1);
    assert_eq!(host.handle(req.clone()), result);
    req.operation_id = Some("stale".into());
    req.payload["projects"] = json!(before.grants());
    assert_eq!(host.handle(req).error.as_deref(), Some("revision_conflict"));
    assert_eq!(super::load_instance_spec(&root, "inst-b").unwrap(), old_b);
    let after = super::load_instance_spec(&root, "inst-a").unwrap();
    assert_eq!(after.grants().len(), 3);
    assert_eq!(after.approval_timeout_secs, 250);
    let runner = atlink_client::instance_dir(&root, "inst-a").unwrap();
    assert_eq!(super::current_spec(&runner).unwrap(), after);
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let reload = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let _rx = super::approvals::watch(runner, before, reload.clone(), stop.clone());
    let limit = Instant::now() + Duration::from_secs(2);
    while !reload.load(std::sync::atomic::Ordering::Acquire) && Instant::now() < limit {
        thread::sleep(Duration::from_millis(10));
    }
    stop.store(true, std::sync::atomic::Ordering::Release);
    assert!(reload.load(std::sync::atomic::Ordering::Acquire));
    drop(host);
    std::fs::remove_dir_all(root).unwrap();
}

#[cfg(unix)]
fn seed_revival(root: &std::path::Path, bad_dir: &std::path::Path) {
    let spec = WorkerSpec {
        projects: vec![],
        approval_timeout_secs: 180,
        assistant_alias: String::new(),
        project_id: "default".into(),
        project_dir: bad_dir.to_string_lossy().into_owned(),
        command: "python3".into(),
        args: vec!["30".into()],
        allow_loopback: false,
        instance_key: "inst-key-0003".into(),
        adapter_id: "codex".into(),
    };
    super::spec::save_instance_spec(root, &spec).unwrap();
    seed_instance_identity(root, "inst-key-0003", "https://link.example.test");
    atlink_client::InstanceEnablement {
        instance_key: "inst-key-0003".into(),
        agent_id: "ag-inst-key-0003".into(),
        enabled: true,
        revoked: false,
    }
    .save(root)
    .unwrap();
    let store = crate::control::ConfigStore::open(root).unwrap();
    let mut cfg = store.load_or_default().unwrap();
    cfg.instances.push(crate::control::InstanceConfig {
        instance_key: "inst-key-0003".into(),
        adapter_id: "codex".into(),
        enabled: true,
    });
    cfg.desired_state = "running".into();
    store.save_atomic(&cfg).unwrap();
}
