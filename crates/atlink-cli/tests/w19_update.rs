//! W19 更新器判别测试：故障注入、未验证内容、回退与控制面检查。
//! 使用隔离临时目录与 W18 测试信任根，不碰真实 ~/.atlink，不读取生产私钥。

use atlink_cli::control::contract::{ControlOp, ControlRequest};
use atlink_cli::control::double::ControlDouble;
use atlink_cli::control::session::new_management_auth;
use atlink_cli::update::{
    FaultInject, IpcGate, MemoryGate, PackageBytes, ProgramLayout, ServiceGate, UpdateRequest,
    apply_update, capture_ledger_mark, check_update, handle_control_update, host_target,
    load_journal, production_trust_root, recover_update, refuse_unverified_run,
    restore_ledger_snapshot, save_ledger_mark, test_trust_root,
};
use atlink_core::crypto::verify_ed25519;
use atlink_core::{Ed25519KeyPair, Ed25519PublicKey, canonical_json, sha256_hex_lower};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const TEST_SEED_HEX: &str = "b6161bde84d56669281079e2cc63fabca132a6d169659c1058c9da7d2e8369c6";
const TEST_PUB_HEX: &str = "6152b51c64578b4409d91b4b44686aa7c5c47920e74d18de0dc3658ed2978011";
const TEST_KEY_ID: &str = "ed25519:9e259de5563bad9c69c6d29995a11b01";
const NEXT: &str = env!("CARGO_PKG_VERSION");

fn short_root(tag: &str) -> PathBuf {
    let root = PathBuf::from(format!(
        "/tmp/atlw19-{}-{}-{}",
        std::process::id(),
        tag,
        atlink_client::generate_random_hex_id(3).unwrap()
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    root
}

fn decode_hex32(hex: &str) -> [u8; 32] {
    let mut out = [0_u8; 32];
    for i in 0..32 {
        out[i] = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap();
    }
    out
}

fn test_keypair() -> Ed25519KeyPair {
    Ed25519KeyPair::from_seed(&decode_hex32(TEST_SEED_HEX)).unwrap()
}

fn write_script(path: &Path, version: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, format!("#!/bin/sh\necho atlink {version}\n")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perm = fs::metadata(path).unwrap().permissions();
        perm.set_mode(0o755);
        fs::set_permissions(path, perm).unwrap();
    }
}

fn pack_platform_tgz(work: &Path, version: &str) -> Vec<u8> {
    let host = host_target().unwrap();
    let tree = work.join("pkg-tree");
    let _ = fs::remove_dir_all(&tree);
    write_script(&tree.join(host.binary), version);
    let tgz = work.join("platform.tgz");
    let status = Command::new("tar")
        .arg("-czf")
        .arg(&tgz)
        .arg("-C")
        .arg(&tree)
        .arg(host.binary)
        .status()
        .unwrap();
    assert!(status.success());
    fs::read(tgz).unwrap()
}

fn tarball_name(name: &str, version: &str) -> String {
    format!(
        "{}-{version}.tgz",
        name.trim_start_matches('@').replace('/', "-")
    )
}

fn package_entry(name: &str, version: &str, bytes: &[u8]) -> Value {
    let (role, platform, arch) = match name {
        "@artec/atlink" => ("launcher", Value::Null, Value::Null),
        "@artec/atlink-darwin-arm64" => ("platform", json!("darwin"), json!("arm64")),
        "@artec/atlink-darwin-x64" => ("platform", json!("darwin"), json!("x64")),
        "@artec/atlink-linux-x64" => ("platform", json!("linux"), json!("x64")),
        "@artec/atlink-win32-x64" => ("platform", json!("win32"), json!("x64")),
        _ => unreachable!(),
    };
    json!({
        "name": name,
        "role": role,
        "platform": platform,
        "arch": arch,
        "locator": {
            "type": "npm-tarball",
            "package": name,
            "version": version,
            "file": tarball_name(name, version)
        },
        "size": bytes.len(),
        "digest": { "alg": "sha256", "hex": sha256_hex_lower(bytes) }
    })
}

fn sign_manifest(unsigned: Value) -> Value {
    let mut manifest = unsigned;
    manifest["keyId"] = json!(TEST_KEY_ID);
    let payload = format!("ATLINK-UPDATE-MANIFEST-V1\n{}", canonical_json(&manifest));
    let sig = test_keypair().sign(payload.as_bytes());
    manifest["signature"] = json!({ "alg": "ed25519", "value": sig.to_base64() });
    manifest
}

fn candidate(work: &Path, version: &str) -> (Value, BTreeMap<String, PackageBytes>) {
    let host = host_target().unwrap();
    let platform = pack_platform_tgz(work, version);
    let mut registry = BTreeMap::new();
    let mut packages = Vec::new();
    for name in atlink_cli::update::RELEASE_PACKAGES {
        let bytes = if name == host.package {
            platform.clone()
        } else {
            format!("tarball-{name}").into_bytes()
        };
        packages.push(package_entry(name, version, &bytes));
        registry.insert(
            name.into(),
            PackageBytes {
                status: "published".into(),
                bytes,
                reported_digest: Some("00".repeat(32)),
            },
        );
    }
    let unsigned = json!({
        "schema": "atlink.update.v1",
        "version": version,
        "channel": "stable",
        "sequence": 2,
        "minLauncherVersion": "0.2.1",
        "storage": { "min": 1, "max": 1 },
        "releaseNotes": "W19 test candidate",
        "packages": packages,
        "yank": { "yankedVersions": [], "revokedVersions": [], "revokedKeyIds": [] },
        "signedAt": "2026-12-23T00:00:00.000Z"
    });
    (sign_manifest(unsigned), registry)
}

fn seed_current(program: &Path, version: &str) {
    let host = host_target().unwrap();
    let layout = ProgramLayout::open(program).unwrap();
    write_script(&layout.binary_path(version, host), version);
    atlink_client::atomic_write_0600(&program.join("current"), version.as_bytes()).unwrap();
}

fn idle_gate(drain: bool) -> MemoryGate {
    MemoryGate {
        snapshot: json!({
            "paused": true,
            "online": false,
            "actualState": "stopped",
            "drainNegotiated": drain,
            "inFlight": 0,
            "instances": []
        }),
        paused: true,
        schedulers: 0,
        started: 0,
    }
}

fn busy_gate() -> MemoryGate {
    MemoryGate {
        snapshot: json!({
            "paused": false,
            "online": true,
            "actualState": "running",
            "drainNegotiated": true,
            "inFlight": 1,
            "instances": [{ "instanceKey": "asst-a", "actualState": "running" }]
        }),
        paused: false,
        schedulers: 0,
        started: 0,
    }
}

fn request_for(root: &Path, work: &Path) -> UpdateRequest {
    let (manifest, registry) = candidate(work, NEXT);
    let mut req = UpdateRequest::production(root.to_path_buf());
    req.program_dir = root.join("program");
    req.current_version = "0.2.1".into();
    req.launcher_version = "0.2.1".into();
    req.manifest = Some(manifest);
    req.trust = test_trust_root(TEST_KEY_ID, TEST_PUB_HEX);
    req.allow_test_trust_root = true;
    req.registry = registry;
    req.consent = true;
    req.drain_deadline_ms = 0;
    seed_current(&req.program_dir, "0.2.1");
    req
}

#[test]
fn production_trust_root_embeds_valid_key_and_rejects_test_signed_manifest() {
    let root = production_trust_root();
    assert_eq!(root.purpose, "production");
    assert_eq!(root.keys.len(), 1);
    let prod_key = &root.keys[0];
    assert_eq!(prod_key.alg, "ed25519");
    assert_eq!(prod_key.key_id, "ed25519:ac6c2d76d3f34edf0768c839243d4fc8");
    assert_ne!(prod_key.public_key_hex, TEST_PUB_HEX);
    let prod_pub = Ed25519PublicKey::from_hex(&prod_key.public_key_hex).unwrap();
    assert_eq!(prod_pub.default_key_id(), prod_key.key_id);

    let sample: Value = serde_json::from_str(include_str!(
        "../../../docs/todo/atlink-0.3.0-w18-sample-manifest.json"
    ))
    .unwrap();
    let unsigned = {
        let mut value = sample.clone();
        value.as_object_mut().unwrap().remove("signature");
        value
    };
    let payload = format!("ATLINK-UPDATE-MANIFEST-V1\n{}", canonical_json(&unsigned));
    let pub_key = Ed25519PublicKey::from_hex(TEST_PUB_HEX).unwrap();
    let sig =
        atlink_core::Ed25519Signature::from_base64(sample["signature"]["value"].as_str().unwrap())
            .unwrap();
    verify_ed25519(&pub_key, payload.as_bytes(), &sig).unwrap();

    // 生产信任根必须拒绝测试密钥签名的样本清单。
    let mut prod_req = UpdateRequest::production(short_root("prod-reject-test"));
    prod_req.manifest = Some(sample);
    prod_req.remote = None;
    let denied = check_update(&prod_req);
    assert!(!denied.available);
    assert!(!denied.installed);
    assert_eq!(denied.reason, "unknown-key");
}

#[test]
fn check_rejects_bad_signature_wrong_arch_replay_and_incomplete_packages() {
    let root = short_root("reject");
    let work = root.join("work");
    fs::create_dir_all(&work).unwrap();
    let mut req = request_for(&root, &work);
    req.manifest.as_mut().unwrap()["signature"]["value"] = json!("A".repeat(88));
    let bad_sig = check_update(&req);
    assert!(!bad_sig.available);
    assert!(!bad_sig.installed);

    let mut req = request_for(&root, &work);
    req.current_version = "0.2.1".into();
    let host = host_target().unwrap();
    req.registry.remove(host.package);
    let missing = check_update(&req);
    assert!(!missing.available);
    assert_eq!(missing.reason, "missing-platform-package");

    let mut req = request_for(&root, &work);
    req.manifest.as_mut().unwrap()["packages"][0]["arch"] = json!("x64");
    let resigned = sign_manifest({
        let mut unsigned = req.manifest.clone().unwrap();
        unsigned.as_object_mut().unwrap().remove("signature");
        unsigned.as_object_mut().unwrap().remove("keyId");
        unsigned
    });
    req.manifest = Some(resigned);
    let arch = check_update(&req);
    assert!(!arch.available);

    let req = request_for(&root, &work);
    fs::create_dir_all(root.join("recovery")).unwrap();
    fs::write(root.join("recovery").join("update-sequence"), "9").unwrap();
    let replay = check_update(&req);
    assert_eq!(replay.reason, "sequence-replay");
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn unverified_bytes_cannot_run_and_same_origin_digest_is_not_trust() {
    let path = PathBuf::from("/tmp/atlink-unverified-bytes.unverified");
    fs::write(&path, b"#!/bin/sh\necho pwned\n").unwrap();
    let err = refuse_unverified_run(&path).unwrap_err();
    assert_eq!(err.code, "unverified-content");
    let root = short_root("digest");
    let work = root.join("work");
    fs::create_dir_all(&work).unwrap();
    let mut req = request_for(&root, &work);
    let host = host_target().unwrap();
    req.registry.get_mut(host.package).unwrap().bytes = b"tampered".to_vec();
    req.registry.get_mut(host.package).unwrap().reported_digest =
        Some(sha256_hex_lower(b"tampered"));
    let outcome = check_update(&req);
    assert!(!outcome.available);
    assert_eq!(outcome.reason, "content-mismatch");
    let _ = fs::remove_file(&path);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn failed_digest_deletes_unverified_staging_file() {
    let root = short_root("unverified");
    let work = root.join("work");
    fs::create_dir_all(&work).unwrap();
    let mut req = request_for(&root, &work);
    let host = host_target().unwrap();
    let pkg = req
        .manifest
        .as_ref()
        .unwrap()
        .get("packages")
        .and_then(|v| v.as_array())
        .unwrap()
        .iter()
        .find(|item| item["name"] == host.package)
        .unwrap();
    let file = pkg["locator"]["file"].as_str().unwrap().to_string();
    let package_dir = work.join("packages");
    fs::create_dir_all(&package_dir).unwrap();
    fs::write(package_dir.join(&file), b"tampered-bytes").unwrap();
    req.package_dir = Some(package_dir);
    let err = apply_update(&req, &idle_gate(true)).unwrap_err();
    assert_eq!(err.code, "content-mismatch");
    let leftover = root
        .join("recovery")
        .join("staging")
        .join(format!("{file}.unverified"));
    assert!(!leftover.exists(), "校验失败后不得留下 .unverified");
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn inject_network_interrupt_and_disk_full_keep_previous_version() {
    for fault in [FaultInject::NetworkInterrupt, FaultInject::DiskFull] {
        let root = short_root("netdisk");
        let work = root.join("work");
        fs::create_dir_all(&work).unwrap();
        let mut req = request_for(&root, &work);
        req.fault = fault;
        let err = apply_update(&req, &idle_gate(true)).unwrap_err();
        assert!(
            err.code == "network-interrupt" || err.code == "disk-full",
            "{}",
            err.code
        );
        let layout = ProgramLayout::open(&req.program_dir).unwrap();
        assert_eq!(layout.current_version().as_deref(), Some("0.2.1"));
        let _ = fs::remove_dir_all(&root);
    }
}

#[test]
fn busy_turn_and_unsupported_drain_postpone_without_force_kill() {
    let root = short_root("busy");
    let work = root.join("work");
    fs::create_dir_all(&work).unwrap();
    let req = request_for(&root, &work);
    let err = apply_update(&req, &busy_gate()).unwrap_err();
    assert_eq!(err.code, "busy-turn");
    assert!(err.message.contains("asst-a"));
    let layout = ProgramLayout::open(&req.program_dir).unwrap();
    assert_eq!(layout.current_version().as_deref(), Some("0.2.1"));

    let err = apply_update(&req, &idle_gate(false)).unwrap_err();
    assert_eq!(err.code, "drain-unsupported");
    assert_eq!(layout.current_version().as_deref(), Some("0.2.1"));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn successful_switch_keeps_previous_and_self_check_failure_rolls_back() {
    let root = short_root("switch");
    let work = root.join("work");
    fs::create_dir_all(&work).unwrap();
    let req = request_for(&root, &work);
    let outcome = apply_update(&req, &idle_gate(true)).unwrap();
    assert!(outcome.installed);
    let layout = ProgramLayout::open(&req.program_dir).unwrap();
    assert_eq!(layout.current_version().as_deref(), Some(NEXT));
    assert_eq!(layout.previous_version().as_deref(), Some("0.2.1"));
    assert!(
        layout
            .binary_path("0.2.1", host_target().unwrap())
            .is_file()
    );

    let root = short_root("rollback");
    let work = root.join("work");
    fs::create_dir_all(&work).unwrap();
    let mut req = request_for(&root, &work);
    req.fault = FaultInject::SelfCheckFail;
    let err = apply_update(&req, &idle_gate(true)).unwrap_err();
    assert_eq!(err.code, "self-check-failed");
    let layout = ProgramLayout::open(&req.program_dir).unwrap();
    assert_eq!(layout.current_version().as_deref(), Some("0.2.1"));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn crash_after_switch_is_resumable_and_offline_healthy_is_not_failure() {
    let root = short_root("crash");
    let work = root.join("work");
    fs::create_dir_all(&work).unwrap();
    let mut req = request_for(&root, &work);
    req.fault = FaultInject::CrashAfterSwitch;
    let err = apply_update(&req, &idle_gate(true)).unwrap_err();
    assert_eq!(err.code, "crash-after-switch");
    let journal = load_journal(&root).unwrap();
    assert_eq!(journal.stage, atlink_cli::update::UpdateStage::Switched);
    req.fault = FaultInject::None;
    let resumed = recover_update(&req).unwrap();
    assert_eq!(resumed.version.as_deref(), Some(NEXT));
    let layout = ProgramLayout::open(&req.program_dir).unwrap();
    assert_eq!(layout.current_version().as_deref(), Some(NEXT));

    let root = short_root("offline");
    let work = root.join("work");
    fs::create_dir_all(&work).unwrap();
    let mut req = request_for(&root, &work);
    req.fault = FaultInject::OfflineHealthy;
    let outcome = apply_update(&req, &idle_gate(true)).unwrap();
    assert!(outcome.installed);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn rollback_never_overwrites_newer_ledger_or_starts_two_schedulers() {
    let root = short_root("ledger");
    fs::write(root.join("ledger.sqlite"), b"v1").unwrap();
    let mark = capture_ledger_mark(&root).unwrap();
    save_ledger_mark(&root, &mark).unwrap();
    fs::write(root.join("ledger.sqlite"), b"v1-and-new-delivery").unwrap();
    let err = restore_ledger_snapshot(&root, &root.join("old.sqlite")).unwrap_err();
    assert_eq!(err.code, "ledger-advanced");

    let work = root.join("work");
    fs::create_dir_all(&work).unwrap();
    let req = request_for(&root, &work);
    let mut gate = idle_gate(true);
    gate.schedulers = 1;
    let err = apply_update(&req, &gate).unwrap_err();
    assert_eq!(err.code, "scheduler-conflict");
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn control_update_check_does_not_claim_install_when_verification_fails() {
    let root = short_root("ctrl");
    let mut dbl = ControlDouble::start(&root, new_management_auth()).unwrap();
    let mut req = ControlRequest::new(ControlOp::Update, root.to_string_lossy().as_ref());
    req.expected_revision = Some(1);
    req.operation_id = Some("upd-1".into());
    req.payload = json!({
        "action": "apply",
        "manifest": { "schema": "nope" }
    });
    let resp = dbl.handle(req);
    assert!(!resp.ok);
    assert_ne!(
        resp.result.as_ref().and_then(|v| v.get("installed")),
        Some(&json!(true))
    );

    let checked = handle_control_update(
        &root,
        1,
        1,
        &json!({ "action": "check", "manifest": { "schema": "atlink.update.v1" } }),
    );
    assert!(checked.ok);
    let result = checked.result.unwrap();
    assert_eq!(result["available"], false);
    assert_eq!(result["installed"], false);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn cli_update_check_uses_isolated_state_and_production_root() {
    let root = short_root("cli");
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_atlink"));
    let out = Command::new(bin)
        .args([
            "update",
            "--check",
            "--state-dir",
            root.to_str().unwrap(),
            "--manifest-url",
            "http://127.0.0.1:1/non-https-rejected.json",
        ])
        .env("ATLINK_STATE_DIR", &root)
        .env("HOME", root.join("home"))
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(stdout.contains("available : no"));
    assert!(stdout.contains("installed : no"));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn cli_update_refuses_when_service_lock_held_without_ipc() {
    let root = short_root("lockheld");
    let _lock = atlink_cli::control::InstanceLock::acquire(&root).unwrap();
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_atlink"));
    let out = Command::new(bin)
        .args(["update", "--yes", "--state-dir"])
        .arg(&root)
        .env("ATLINK_STATE_DIR", &root)
        .env("HOME", root.join("home"))
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{stderr}");
    assert!(
        stderr.contains("服务") || stderr.contains("锁") || stderr.contains("停止"),
        "{stderr}"
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn same_sequence_without_digest_is_rejected() {
    let root = short_root("nodigest");
    let work = root.join("work");
    fs::create_dir_all(&work).unwrap();
    let req = request_for(&root, &work);
    fs::create_dir_all(root.join("recovery")).unwrap();
    fs::write(root.join("recovery").join("update-sequence"), "2").unwrap();
    let replay = check_update(&req);
    assert!(!replay.available);
    assert_eq!(replay.reason, "sequence-replay");
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn check_update_persists_revoked_key_ids_from_verified_manifest() {
    let root = short_root("revkeys");
    let work = root.join("work");
    fs::create_dir_all(&work).unwrap();
    let mut req = request_for(&root, &work);
    let mut unsigned = req.manifest.clone().unwrap();
    unsigned.as_object_mut().unwrap().remove("signature");
    unsigned.as_object_mut().unwrap().remove("keyId");
    unsigned["yank"]["revokedKeyIds"] = json!(["ed25519:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"]);
    req.manifest = Some(sign_manifest(unsigned));
    let checked = check_update(&req);
    assert!(checked.available, "{checked:?}");
    let saved = fs::read_to_string(root.join("recovery").join("revoked-key-ids.json")).unwrap();
    assert!(
        saved.contains("ed25519:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
        "{saved}"
    );
    let _ = fs::remove_dir_all(&root);
}

struct FirstStartFailsGate {
    inner: MemoryGate,
    starts: std::cell::Cell<u32>,
}

impl ServiceGate for FirstStartFailsGate {
    fn snapshot(&self) -> atlink_cli::update::Result<Value> {
        self.inner.snapshot()
    }
    fn pause(&self) -> atlink_cli::update::Result<()> {
        Ok(())
    }
    fn resume(&self) -> atlink_cli::update::Result<()> {
        Ok(())
    }
    fn quit(&self) -> atlink_cli::update::Result<()> {
        Ok(())
    }
    fn start(&self) -> atlink_cli::update::Result<()> {
        self.starts.set(self.starts.get() + 1);
        if self.starts.get() == 1 {
            return Err(atlink_cli::update::UpdateError {
                code: "start-exited",
                message: "新服务在 IPC 就绪前退出".into(),
            });
        }
        Ok(())
    }
    fn scheduler_count(&self) -> u32 {
        0
    }
}

#[test]
fn failed_new_service_start_restores_previous_version_and_restarts_it() {
    let root = short_root("startfail");
    let work = root.join("work");
    fs::create_dir_all(&work).unwrap();
    let req = request_for(&root, &work);
    let gate = FirstStartFailsGate {
        inner: idle_gate(true),
        starts: std::cell::Cell::new(0),
    };
    let err = apply_update(&req, &gate).unwrap_err();
    assert_eq!(err.code, "start-exited");
    let layout = ProgramLayout::open(&req.program_dir).unwrap();
    assert_eq!(layout.current_version().as_deref(), Some("0.2.1"));
    assert_eq!(gate.starts.get(), 2, "回退后应重新拉起旧版本");
    let _ = fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn ipc_gate_start_fails_when_child_exits_before_ipc_ready() {
    let root = short_root("startwait");
    let fake = root.join("exit-now");
    fs::create_dir_all(root.join("runtime")).unwrap();
    fs::write(&fake, "#!/bin/sh\nexit 1\n").unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perm = fs::metadata(&fake).unwrap().permissions();
        perm.set_mode(0o755);
        fs::set_permissions(&fake, perm).unwrap();
    }
    fs::write(
        root.join("runtime").join("install.json"),
        json!({
            "launcherPath": fake.to_string_lossy(),
            "programPath": fake.to_string_lossy(),
            "serviceCwd": root.to_string_lossy(),
        })
        .to_string(),
    )
    .unwrap();
    let gate = IpcGate { root: &root };
    let err = gate.start().unwrap_err();
    assert!(
        err.code == "start" || err.code == "start-timeout" || err.code == "start-exited",
        "{err:?}"
    );
    let _ = fs::remove_dir_all(&root);
}

fn spawn_mock_update_http(routes: BTreeMap<String, (u16, Vec<u8>)>) -> String {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://{addr}");
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut stream = stream;
            let mut buf = [0_u8; 4096];
            let Ok(n) = stream.read(&mut buf) else {
                continue;
            };
            let req = String::from_utf8_lossy(&buf[..n]);
            let path = req
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .unwrap_or("/");
            let (status, body) = routes
                .get(path)
                .cloned()
                .unwrap_or_else(|| (404, b"{\"error\":\"not found\"}".to_vec()));
            let reason = if status == 200 { "OK" } else { "Not Found" };
            let head = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(&body);
        }
    });
    base
}

fn build_mock_remote_routes(
    manifest: &Value,
    registry: &BTreeMap<String, PackageBytes>,
    version: &str,
    omit_main: bool,
    tamper_host_tarball: bool,
) -> BTreeMap<String, (u16, Vec<u8>)> {
    let host = host_target().unwrap();
    let mut routes = BTreeMap::new();
    routes.insert(
        "/atlink/latest.json".into(),
        (200, serde_json::to_vec(manifest).unwrap()),
    );
    for name in atlink_cli::update::RELEASE_PACKAGES {
        if omit_main && name == "@artec/atlink" {
            continue;
        }
        let unscoped = name.split('/').next_back().unwrap_or(name);
        let tarball_path = format!("/{name}/-/{unscoped}-{version}.tgz");
        let meta = json!({
            "name": name,
            "version": version,
            "dist": {
                "tarball": format!("https://registry.npmjs.org{tarball_path}"),
                "integrity": "sha512-FORGED_SAME_ORIGIN_DIGEST_MUST_BE_IGNORED"
            }
        });
        routes.insert(
            format!("/{name}/{version}"),
            (200, serde_json::to_vec(&meta).unwrap()),
        );
        let mut tgz = registry
            .get(name)
            .map(|p| p.bytes.clone())
            .unwrap_or_default();
        if tamper_host_tarball && name == host.package && !tgz.is_empty() {
            tgz[0] ^= 0xFF;
        }
        routes.insert(tarball_path, (200, tgz));
    }
    routes
}

#[test]
fn online_http_manifest_and_npm_tarball_upgrade_and_tamper_rejection() {
    let root = short_root("online");
    let work = root.join("work");
    fs::create_dir_all(&work).unwrap();
    let (manifest, registry) = candidate(&work, NEXT);

    // 1. 正常在线检查与升级：远端拉取签名清单 → 查 npmjs 五包 → 下载本机 tgz → 验签验哈希 → 原子切换。
    let base = spawn_mock_update_http(build_mock_remote_routes(
        &manifest, &registry, NEXT, false, false,
    ));
    let mut req = UpdateRequest::production(root.clone());
    req.program_dir = root.join("program");
    req.current_version = "0.2.1".into();
    req.launcher_version = "0.2.1".into();
    req.trust = test_trust_root(TEST_KEY_ID, TEST_PUB_HEX);
    req.allow_test_trust_root = true;
    req.consent = true;
    req.drain_deadline_ms = 0;
    req.remote = Some(atlink_cli::update::RemoteUpdateConfig {
        manifest_url: format!("{base}/atlink/latest.json"),
        registry_url: base.clone(),
        allow_loopback: true,
    });
    seed_current(&req.program_dir, "0.2.1");

    let checked = check_update(&req);
    assert!(checked.available, "{checked:?}");
    assert!(!checked.installed);
    assert_eq!(checked.version.as_deref(), Some(NEXT));

    let applied = apply_update(&req, &idle_gate(true)).unwrap();
    assert!(applied.installed, "{applied:?}");
    assert_eq!(applied.version.as_deref(), Some(NEXT));
    let layout = ProgramLayout::open(&req.program_dir).unwrap();
    assert_eq!(layout.current_version().as_deref(), Some(NEXT));
    assert_eq!(layout.previous_version().as_deref(), Some("0.2.1"));

    // 2. npmjs tarball 遭篡改：即使 HTTP 200 且同源 integrity 伪造，也必须被签名清单哈希拦截且不覆盖旧版。
    let tamper_root = short_root("online-tamper");
    let tamper_base = spawn_mock_update_http(build_mock_remote_routes(
        &manifest, &registry, NEXT, false, true,
    ));
    let mut tamper_req = req.clone();
    tamper_req.config_root = tamper_root.clone();
    tamper_req.program_dir = tamper_root.join("program");
    tamper_req.remote = Some(atlink_cli::update::RemoteUpdateConfig {
        manifest_url: format!("{tamper_base}/atlink/latest.json"),
        registry_url: tamper_base,
        allow_loopback: true,
    });
    seed_current(&tamper_req.program_dir, "0.2.1");
    let err = apply_update(&tamper_req, &idle_gate(true)).unwrap_err();
    assert_eq!(err.code, "content-mismatch");
    let tamper_layout = ProgramLayout::open(&tamper_req.program_dir).unwrap();
    assert_eq!(tamper_layout.current_version().as_deref(), Some("0.2.1"));

    // 3. 主包尚未在 npmjs 公开：拒绝推送升级。
    let incomplete_base = spawn_mock_update_http(build_mock_remote_routes(
        &manifest, &registry, NEXT, true, false,
    ));
    let mut incomplete_req = req.clone();
    incomplete_req.config_root = short_root("online-incomplete");
    incomplete_req.remote = Some(atlink_cli::update::RemoteUpdateConfig {
        manifest_url: format!("{incomplete_base}/atlink/latest.json"),
        registry_url: incomplete_base,
        allow_loopback: true,
    });
    let denied = check_update(&incomplete_req);
    assert!(!denied.available, "{denied:?}");
    assert_eq!(denied.reason, "main-unconfirmed");

    // 4. 空生产信任根：零网络请求直接返回 empty-trust-root；已嵌入生产公钥时拒绝测试签名清单。
    let mut empty_prod = UpdateRequest::production(short_root("online-empty-prod"));
    empty_prod.trust = atlink_cli::update::TrustRoot {
        purpose: "production".into(),
        label: String::new(),
        keys: Vec::new(),
    };
    empty_prod.remote = Some(atlink_cli::update::RemoteUpdateConfig {
        manifest_url: "http://127.0.0.1:1/unreachable.json".into(),
        registry_url: "http://127.0.0.1:1".into(),
        allow_loopback: true,
    });
    let empty_outcome = check_update(&empty_prod);
    assert!(!empty_outcome.available);
    assert_eq!(empty_outcome.reason, "empty-trust-root");

    let mut prod_reject_online = UpdateRequest::production(short_root("online-prod-reject"));
    prod_reject_online.remote = Some(atlink_cli::update::RemoteUpdateConfig {
        manifest_url: format!("{base}/atlink/latest.json"),
        registry_url: base,
        allow_loopback: true,
    });
    let prod_rejected = check_update(&prod_reject_online);
    assert!(!prod_rejected.available);
    assert_eq!(prod_rejected.reason, "unknown-key");

    let _ = fs::remove_dir_all(&root);
    let _ = fs::remove_dir_all(&tamper_root);
    let _ = fs::remove_dir_all(&incomplete_req.config_root);
    let _ = fs::remove_dir_all(&empty_prod.config_root);
    let _ = fs::remove_dir_all(&prod_reject_online.config_root);
}

#[test]
fn ensure_stable_program_installed_bootstraps_and_respects_records() {
    let root = short_root("bootstrap-stable").join("中文 配置");
    let launcher = atlink_cli::update::ensure_stable_program_installed(&root).unwrap();
    assert!(launcher.is_file(), "ATLink 入口应已原子落盘");
    assert_eq!(
        launcher.file_name().and_then(|n| n.to_str()),
        Some(if cfg!(windows) {
            "ATLink.exe"
        } else {
            "ATLink"
        })
    );
    let layout = ProgramLayout::open(&root.join("program")).unwrap();
    assert_eq!(
        layout.current_version().as_deref(),
        Some(env!("CARGO_PKG_VERSION"))
    );
    let host = atlink_cli::update::host_target().unwrap();
    assert!(
        layout
            .binary_path(env!("CARGO_PKG_VERSION"), host)
            .is_file()
    );
    let install_json = root.join("runtime").join("install.json");
    assert!(install_json.is_file());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&install_json).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    // 二次调用幂等
    let again = atlink_cli::update::ensure_stable_program_installed(&root).unwrap();
    assert_eq!(again, launcher);

    // 保留已有有效自定义入口
    let custom_root = short_root("bootstrap-custom");
    let custom_bin = custom_root.join("custom-atlink");
    fs::write(&custom_bin, b"custom").unwrap();
    fs::create_dir_all(custom_root.join("runtime")).unwrap();
    fs::write(
        custom_root.join("runtime").join("install.json"),
        serde_json::json!({
            "launcherPath": custom_bin,
            "programPath": custom_bin,
            "serviceCwd": custom_root,
        })
        .to_string(),
    )
    .unwrap();
    let kept = atlink_cli::update::ensure_stable_program_installed(&custom_root).unwrap();
    assert_eq!(kept, custom_bin);

    // 已记录入口缺失时必须拒绝静默覆盖
    let missing_root = short_root("bootstrap-missing");
    fs::create_dir_all(missing_root.join("runtime")).unwrap();
    fs::write(
        missing_root.join("runtime").join("install.json"),
        serde_json::json!({
            "launcherPath": missing_root.join("gone-atlink"),
            "programPath": missing_root.join("gone-atlink"),
            "serviceCwd": missing_root,
        })
        .to_string(),
    )
    .unwrap();
    let err = atlink_cli::update::ensure_stable_program_installed(&missing_root).unwrap_err();
    assert_eq!(err.code, "missing-binary");
    assert!(err.message.contains("重新定位"));

    let _ = fs::remove_dir_all(root.parent().unwrap());
    let _ = fs::remove_dir_all(&custom_root);
    let _ = fs::remove_dir_all(&missing_root);
}

#[cfg(target_os = "macos")]
#[test]
fn macos_app_bundle_install_signature_exec_and_symlink_guards() {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    let root = short_root("macos-app-guard");
    let prog = root.join("program");
    let src_app = root.join("src").join("ATLink.app");
    let macos_dir = src_app.join("Contents/MacOS");
    let res_dir = src_app.join("Contents/Resources");
    fs::create_dir_all(&macos_dir).unwrap();
    fs::create_dir_all(&res_dir).unwrap();

    // 编译真实 C 启动器
    let stub_src = Path::new(env!("CARGO_MANIFEST_DIR")).join("macos/atlink_launcher.c");
    let stub_bin = macos_dir.join("ATLink");
    let cc = Command::new("clang")
        .args([
            "-O2",
            "-mmacosx-version-min=12.0",
            "-Wall",
            "-Wextra",
            "-Werror",
        ])
        .arg(&stub_src)
        .arg("-o")
        .arg(&stub_bin)
        .status()
        .unwrap();
    assert!(cc.success(), "编译 atlink_launcher.c 失败");

    fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/ATLink.icns"),
        res_dir.join("ATLink.icns"),
    )
    .unwrap();
    fs::write(
        src_app.join("Contents/Info.plist"),
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
         <plist version=\"1.0\"><dict>\
         <key>CFBundleIdentifier</key><string>cn.at.atlink</string>\
         <key>CFBundleExecutable</key><string>ATLink</string>\
         <key>CFBundleIconFile</key><string>ATLink</string>\
         </dict></plist>",
    )
    .unwrap();

    // 未签名前要求签名必须拒绝
    let dest_app = prog.join("ATLink.app");
    let err = atlink_cli::update::install_macos_app_atomic(&src_app, &dest_app, true).unwrap_err();
    assert_eq!(err.code, "invalid-signature");

    // ad-hoc 签名并通过真实安装
    let sign = Command::new("codesign")
        .args([
            "--force",
            "--options",
            "runtime",
            "--identifier",
            "cn.at.atlink",
            "--sign",
            "-",
        ])
        .arg(&src_app)
        .status()
        .unwrap();
    assert!(sign.success());

    let changed = atlink_cli::update::install_macos_app_atomic(&src_app, &dest_app, true).unwrap();
    assert!(changed);
    let installed_exe = dest_app.join("Contents/MacOS/ATLink");
    let mode = fs::metadata(&installed_exe).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o755, "安装后启动器必须保持 0755");
    atlink_cli::update::verify_macos_app_signature(&dest_app).unwrap();

    // 幂等二次安装不重写
    let unchanged =
        atlink_cli::update::install_macos_app_atomic(&src_app, &dest_app, true).unwrap();
    assert!(!unchanged);

    // 构造真实版本目录验证 execv 透传，以及路径穿越 / symlink current 被 C 启动器拒绝
    let host = atlink_cli::update::host_target().unwrap();
    let ver = env!("CARGO_PKG_VERSION");
    let ver_dir = prog
        .join("versions")
        .join(ver)
        .join(format!("{}-{}", host.platform, host.arch));
    fs::create_dir_all(&ver_dir).unwrap();
    let exe_src = std::env::current_exe().unwrap();
    let cli_bin = exe_src
        .parent()
        .and_then(|p| p.parent())
        .unwrap()
        .join("atlink");
    if cli_bin.is_file() {
        fs::copy(&cli_bin, ver_dir.join("atlink")).unwrap();
        fs::set_permissions(ver_dir.join("atlink"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(prog.join("current"), ver).unwrap();
        let out = Command::new(&installed_exe)
            .arg("--version")
            .env("ATLINK_STATE_DIR", &root)
            .env("ATLINK_PROGRAM_DIR", &prog)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            format!("atlink {ver}")
        );

        // 路径穿越 current 必须拒绝
        fs::write(prog.join("current"), "../evil").unwrap();
        let bad = Command::new(&installed_exe)
            .arg("--version")
            .output()
            .unwrap();
        assert!(!bad.status.success());

        // 符号链接 current 必须拒绝
        let real_cur = root.join("real-current");
        fs::write(&real_cur, ver).unwrap();
        fs::remove_file(prog.join("current")).unwrap();
        std::os::unix::fs::symlink(&real_cur, prog.join("current")).unwrap();
        let sym = Command::new(&installed_exe)
            .arg("--version")
            .output()
            .unwrap();
        assert!(!sym.status.success());
    }

    // 篡改源包 Info.plist 必须被签名校验拦住，不能覆盖已签名目标
    fs::write(src_app.join("Contents/Info.plist"), "tampered").unwrap();
    let tamper_err =
        atlink_cli::update::install_macos_app_atomic(&src_app, &dest_app, true).unwrap_err();
    assert!(
        matches!(tamper_err.code, "missing-app" | "invalid-signature"),
        "{tamper_err:?}"
    );
    atlink_cli::update::verify_macos_app_signature(&dest_app).unwrap();

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn periodic_update_check_defaults_to_notify_only_and_honors_auto_update_switch() {
    let root = short_root("periodic-update");
    assert_eq!(
        atlink_cli::update::STARTUP_CHECK_DELAY,
        std::time::Duration::from_secs(20)
    );
    assert_eq!(
        atlink_cli::update::DAILY_CHECK_INTERVAL,
        std::time::Duration::from_secs(24 * 60 * 60)
    );
    // 默认关闭自动更新
    assert!(!atlink_cli::update::load_update_prefs(&root).auto_update);

    let work = short_root("periodic-update-work");
    let req = request_for(&root, &work);

    // 1. 默认关闭时：只记录发现新版本用于提醒，绝不触发自动安装
    let mut triggered = 0usize;
    let state1 = atlink_cli::update::run_scheduled_check_once(&root, &req, |_r, _q| {
        triggered += 1;
        Ok(())
    });
    assert!(state1.available);
    assert_eq!(state1.version.as_deref(), Some(NEXT));
    assert_eq!(triggered, 0);

    // 快照层在当前版本仍旧时展示新版，升级到同版本后自动压制
    let old_snap = atlink_cli::update::update_check_snapshot(&root, "0.2.1");
    assert_eq!(old_snap["available"], true);
    assert_eq!(old_snap["version"], NEXT);
    let new_snap = atlink_cli::update::update_check_snapshot(&root, NEXT);
    assert_eq!(new_snap["available"], false);
    assert_eq!(new_snap["reason"], "up-to-date");

    // 2. 通过控制面开启自动更新（无需网络、即时写盘 0600）
    let resp = atlink_cli::update::handle_control_update(
        &root,
        3,
        1,
        &json!({ "action": "setAutoUpdate", "autoUpdate": true }),
    );
    assert!(resp.ok);
    assert_eq!(resp.result.unwrap()["autoUpdate"], true);
    assert!(atlink_cli::update::load_update_prefs(&root).auto_update);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(
            root.join("recovery")
                .join(atlink_cli::update::UPDATE_PREFS_FILE),
        )
        .unwrap()
        .permissions()
        .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    // 3. 开启后首次触发自动安装，同一版本二次检查不重复触发（防死循环）
    let _ = atlink_cli::update::run_scheduled_check_once(&root, &req, |_r, _q| {
        triggered += 1;
        Ok(())
    });
    assert_eq!(triggered, 1);
    let _ = atlink_cli::update::run_scheduled_check_once(&root, &req, |_r, _q| {
        triggered += 1;
        Ok(())
    });
    assert_eq!(triggered, 1);

    // 4. 临时网络错误保留上次已检出的提醒；非网络失败（如已是最新/撤版）立即覆盖
    atlink_cli::update::record_manual_check_outcome(
        &root,
        &atlink_cli::update::UpdateOutcome {
            available: false,
            installed: false,
            version: None,
            reason: "network-interrupt".into(),
            notes: String::new(),
            previous_kept: true,
            blocking: Vec::new(),
        },
    );
    assert!(
        atlink_cli::update::load_update_check_state(&root)
            .unwrap()
            .available
    );
    atlink_cli::update::record_manual_check_outcome(
        &root,
        &atlink_cli::update::UpdateOutcome {
            available: false,
            installed: false,
            version: None,
            reason: "revoked".into(),
            notes: String::new(),
            previous_kept: true,
            blocking: Vec::new(),
        },
    );
    assert!(
        !atlink_cli::update::load_update_check_state(&root)
            .unwrap()
            .available
    );

    // 5. 缺少布尔值时拒绝 setAutoUpdate
    let bad = atlink_cli::update::handle_control_update(
        &root,
        3,
        1,
        &json!({ "action": "setAutoUpdate" }),
    );
    assert!(!bad.ok);
    assert_eq!(bad.error.as_deref(), Some("invalid_payload"));

    let _ = fs::remove_dir_all(&root);
    let _ = fs::remove_dir_all(&work);
}
