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
const NEXT: &str = "0.3.0";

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
fn production_trust_root_stays_empty_and_sample_manifest_verifies_with_test_key() {
    let root = production_trust_root();
    assert_eq!(root.purpose, "production");
    assert!(root.keys.is_empty());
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
    let denied = check_update(&UpdateRequest::production(short_root("empty")));
    assert!(!denied.available);
    assert!(!denied.installed);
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
fn cli_update_check_uses_isolated_state_and_empty_production_root() {
    let root = short_root("cli");
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_atlink"));
    let out = Command::new(bin)
        .args(["update", "--check", "--state-dir"])
        .arg(&root)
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
