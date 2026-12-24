//! W11 旧目录迁移判别测试。全部使用隔离临时目录，不碰真实 ~/.atlink。

use atlink_cli::migrate::{
    FaultInject, MigrateOptions, MigrateStage, apply_migrate, load_journal, preview_migrate,
    resume_migrate, snapshot_ledger,
};
use atlink_client::{BoundIdentity, LocalLedger};
use atlink_core::{Ed25519KeyPair, RedactedSecret, wire::TurnFinalizedParams};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use rusqlite::Connection;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn short_root(tag: &str) -> PathBuf {
    let root = PathBuf::from(format!(
        "/tmp/atlw11-{}-{}-{}",
        std::process::id(),
        tag,
        atlink_client::generate_random_hex_id(3).unwrap()
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    root
}

fn seed_identity(state: &Path, agent: &str, ledger: &str, token: Option<&str>) {
    let (pkcs8, _) = Ed25519KeyPair::generate().unwrap();
    BoundIdentity {
        hub_url: "http://127.0.0.1:9".into(),
        discovery_url: "http://127.0.0.1:9/link/v0/endpoint".into(),
        agent_id: agent.into(),
        agent_token: token.map(RedactedSecret::new),
        ledger_id: ledger.into(),
        instance_id: "inst-w11".into(),
        host_signing_pkcs8_base64: RedactedSecret::new(
            BASE64_STANDARD.encode(pkcs8.expose_bytes()),
        ),
        keyring: Default::default(),
    }
    .save_to_dir(state)
    .unwrap();
}

fn seed_ledger(state: &Path, ledger_id: &str) {
    let mut ledger = LocalLedger::open(state, ledger_id).unwrap();
    ledger.commit_lease_epoch(7).unwrap();
    ledger
        .record_delivery_and_reserve_slot("d1", "room-a", "turn-1", 8, false, 1)
        .unwrap();
    ledger
        .mark_completed_and_queue_finalized(
            &TurnFinalizedParams {
                delivery_id: "d1".into(),
                session_id: "room-a".into(),
                turn_token: "turn-1".into(),
                stop_reason: "end_turn".into(),
                final_text: "done".into(),
                truncated: false,
                steps_summary: vec![],
            },
            2,
        )
        .unwrap();
    let conn = Connection::open(state.join("ledger.sqlite")).unwrap();
    conn.execute(
        "INSERT INTO activity_targets(agent,hub,user,label) VALUES(?1,?2,?3,?4)",
        rusqlite::params!["ag-w11", "http://127.0.0.1:9", "user-a", "me"],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO activity_fences(owner,task,cutoff,version) VALUES('own','task-1',0,3)",
        [],
    )
    .unwrap();
}

fn seed_jobs(state: &Path, db: &str, phase: &str) {
    let path = state.join(db);
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS jobs(owner TEXT,id TEXT,data TEXT,PRIMARY KEY(owner,id));
         CREATE TABLE IF NOT EXISTS reports(owner TEXT,event TEXT,data TEXT,pending INTEGER,PRIMARY KEY(owner,event));",
    )
    .unwrap();
    let data = serde_json::json!({
        "id": "job-1",
        "root": "/tmp/project",
        "d": {"title": "t"},
        "revision": 1,
        "phase": phase,
        "used": 0,
        "next": 1,
        "epoch": 2,
        "version": 1
    });
    conn.execute(
        "INSERT INTO jobs VALUES('own','job-1',?1)",
        [data.to_string()],
    )
    .unwrap();
}

fn seed_history(state: &Path, db: &str, marker: &str) {
    let conn = Connection::open(state.join(db)).unwrap();
    conn.execute_batch("CREATE TABLE IF NOT EXISTS hist(note TEXT);")
        .unwrap();
    conn.execute("INSERT INTO hist VALUES(?1)", [marker])
        .unwrap();
}

fn seed_legacy(state: &Path) {
    seed_identity(state, "ag-w11", "led-w11", Some("tok-w11"));
    seed_ledger(state, "led-w11");
    seed_jobs(state, "grok-jobs.sqlite", "enabled");
    seed_history(state, "grok-history.sqlite", "grok-hist");
    fs::write(state.join("notes-from-user.txt"), b"keep-me").unwrap();
    fs::create_dir_all(state.join("attachments")).unwrap();
    fs::write(state.join("attachments").join("a.bin"), b"blob").unwrap();
}

fn instance_dir_of(state: &Path) -> PathBuf {
    let journal = load_journal(state).unwrap();
    state.join("instances").join(journal.instance_key)
}

fn fingerprint_tree(root: &Path) -> Vec<(String, u64, u64)> {
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out.sort();
    out
}

fn walk(root: &Path, dir: &Path, out: &mut Vec<(String, u64, u64)>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let rel = path
            .strip_prefix(root)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let meta = fs::symlink_metadata(&path).unwrap();
        if meta.is_dir() {
            walk(root, &path, out);
        } else {
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            out.push((rel, meta.len(), mtime));
        }
    }
}

fn job_phase(db: &Path) -> String {
    let conn = Connection::open(db).unwrap();
    let data: String = conn
        .query_row("SELECT data FROM jobs WHERE id='job-1'", [], |r| r.get(0))
        .unwrap();
    let v: serde_json::Value = serde_json::from_str(&data).unwrap();
    v["phase"].as_str().unwrap().to_string()
}

fn history_note(db: &Path) -> String {
    let conn = Connection::open(db).unwrap();
    conn.query_row("SELECT note FROM hist", [], |r| r.get(0))
        .unwrap()
}

#[test]
fn preview_is_read_only_and_lists_unknown_files() {
    let root = short_root("preview");
    seed_legacy(&root);
    let before = fingerprint_tree(&root);
    let report = preview_migrate(&root, None).unwrap();
    assert!(report.read_only);
    assert_eq!(report.agent_id, "ag-w11");
    assert_eq!(report.ledger_id, "led-w11");
    assert_eq!(report.last_acked_seq, 0);
    assert_eq!(report.lease_epoch, 7);
    assert_eq!(report.pending_finalized, 1);
    assert!(
        report
            .unknown_files
            .iter()
            .any(|n| n == "notes-from-user.txt")
    );
    assert!(!root.join("recovery").exists());
    assert_eq!(fingerprint_tree(&root), before);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn apply_preserves_identity_ledger_pending_and_rooms() {
    let root = short_root("apply");
    seed_legacy(&root);
    let before = snapshot_ledger(&root.join("ledger.sqlite")).unwrap();
    let out = apply_migrate(&root, &MigrateOptions::default()).unwrap();
    assert_eq!(out.stage, MigrateStage::Completed);
    assert_eq!(out.agent_id, "ag-w11");
    assert_eq!(out.ledger_id, "led-w11");
    assert!(!root.join("identity.json").exists());
    let inst = instance_dir_of(&root);
    let id = BoundIdentity::load_from_dir(&inst).unwrap();
    assert_eq!(id.agent_id, "ag-w11");
    assert_eq!(id.ledger_id, "led-w11");
    assert!(id.require_agent_token().is_ok());
    let after = snapshot_ledger(&inst.join("ledger.sqlite")).unwrap();
    assert_eq!(after.ledger_id, before.ledger_id);
    assert_eq!(after.last_acked_seq, before.last_acked_seq);
    assert_eq!(after.lease_epoch, before.lease_epoch);
    assert_eq!(after.pending_finalized, before.pending_finalized);
    assert_eq!(after.activity_targets, before.activity_targets);
    assert!(inst.join("grok-jobs.sqlite").is_file());
    assert!(inst.join("attachments").join("a.bin").is_file());
    assert!(root.join("notes-from-user.txt").is_file());
    assert!(!root.join("device").exists());
    let keys: Vec<_> = fs::read_dir(root.join("instances"))
        .unwrap()
        .flatten()
        .collect();
    assert_eq!(keys.len(), 1);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn refuses_hot_migrate_when_ledger_held() {
    let root = short_root("held");
    seed_legacy(&root);
    let conn = Connection::open(root.join("ledger.sqlite")).unwrap();
    conn.execute_batch("BEGIN EXCLUSIVE;").unwrap();
    let err = apply_migrate(&root, &MigrateOptions::default()).unwrap_err();
    assert!(err.message.contains("退出旧版"));
    assert!(root.join("identity.json").is_file());
    drop(conn);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn rotated_assistants_need_confirm_and_pause_ambiguous_tasks() {
    let root = short_root("rotate");
    seed_identity(&root, "ag-w11", "led-w11", Some("tok-w11"));
    seed_ledger(&root, "led-w11");
    seed_jobs(&root, "grok-jobs.sqlite", "enabled");
    seed_jobs(&root, "claude-jobs.sqlite", "enabled");
    seed_history(&root, "grok-history.sqlite", "mixed-grok");
    seed_history(&root, "claude-deliveries.sqlite", "mixed-claude");
    fs::write(root.join("last-display-name.txt"), b"Grok").unwrap();
    let preview = preview_migrate(&root, None).unwrap();
    assert!(preview.needs_confirm);
    let err = apply_migrate(&root, &MigrateOptions::default()).unwrap_err();
    assert_eq!(err.code, "needs_confirm");
    let opts = MigrateOptions {
        confirm_adapter: Some("grok".into()),
        fault: FaultInject::None,
    };
    apply_migrate(&root, &opts).unwrap();
    let inst = instance_dir_of(&root);
    assert_eq!(job_phase(&inst.join("grok-jobs.sqlite")), "enabled");
    assert_eq!(job_phase(&inst.join("claude-jobs.sqlite")), "paused");
    assert_eq!(
        history_note(&inst.join("grok-history.sqlite")),
        "mixed-grok"
    );
    assert_eq!(
        history_note(&inst.join("claude-deliveries.sqlite")),
        "mixed-claude"
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn missing_ledger_and_permission_denied_fail_closed() {
    let missing = short_root("missing");
    seed_identity(&missing, "ag-w11", "led-w11", Some("tok-w11"));
    let err = apply_migrate(&missing, &MigrateOptions::default()).unwrap_err();
    assert_eq!(err.code, "missing_ledger");
    let denied = short_root("perm");
    seed_legacy(&denied);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(
            denied.join("identity.json"),
            fs::Permissions::from_mode(0o000),
        )
        .unwrap();
        let err = apply_migrate(&denied, &MigrateOptions::default()).unwrap_err();
        assert!(err.code == "permission" || err.code == "old_process" || err.code == "io");
        fs::set_permissions(
            denied.join("identity.json"),
            fs::Permissions::from_mode(0o600),
        )
        .unwrap();
    }
    let _ = fs::remove_dir_all(&missing);
    let _ = fs::remove_dir_all(&denied);
}

#[test]
fn interrupt_each_step_then_resume_twice_keeps_ledger() {
    let stages = [
        MigrateStage::Preflight,
        MigrateStage::Locked,
        MigrateStage::Checkpointed,
        MigrateStage::BackedUp,
        MigrateStage::Copied,
        MigrateStage::Verified,
        MigrateStage::Switching,
        MigrateStage::Switched,
    ];
    for stage in stages {
        let root = short_root(stage.as_str());
        seed_legacy(&root);
        let before = snapshot_ledger(&root.join("ledger.sqlite")).unwrap();
        let opts = MigrateOptions {
            confirm_adapter: None,
            fault: FaultInject::After(stage),
        };
        let err = apply_migrate(&root, &opts).unwrap_err();
        assert_eq!(err.code, "interrupted", "{}", stage.as_str());
        let clean = MigrateOptions::default();
        resume_migrate(&root, &clean).unwrap();
        resume_migrate(&root, &clean).unwrap();
        let inst = instance_dir_of(&root);
        let after = snapshot_ledger(&inst.join("ledger.sqlite")).unwrap();
        assert_eq!(after.ledger_id, before.ledger_id, "{}", stage.as_str());
        assert_eq!(after.last_acked_seq, before.last_acked_seq);
        assert_eq!(after.lease_epoch, before.lease_epoch);
        assert_eq!(after.pending_finalized, before.pending_finalized);
        assert_eq!(after.activity_targets, before.activity_targets);
        let id = BoundIdentity::load_from_dir(&inst).unwrap();
        assert_eq!(id.agent_id, "ag-w11");
        let _ = fs::remove_dir_all(&root);
    }
}

#[test]
fn resume_after_move_and_after_root_retire_finishes_without_replaying_ledger() {
    for fault in [
        FaultInject::AfterContentsMoved,
        FaultInject::AfterRootRetired,
    ] {
        let root = short_root(match fault {
            FaultInject::AfterContentsMoved => "moved",
            _ => "retired",
        });
        seed_legacy(&root);
        let before = snapshot_ledger(&root.join("ledger.sqlite")).unwrap();
        let err = apply_migrate(
            &root,
            &MigrateOptions {
                confirm_adapter: None,
                fault,
            },
        )
        .unwrap_err();
        assert_eq!(err.code, "interrupted");
        assert_eq!(load_journal(&root).unwrap().stage, MigrateStage::Switching);
        let clean = MigrateOptions::default();
        resume_migrate(&root, &clean).unwrap();
        resume_migrate(&root, &clean).unwrap();
        let inst = instance_dir_of(&root);
        let after = snapshot_ledger(&inst.join("ledger.sqlite")).unwrap();
        assert_eq!(after.digest, before.digest);
        assert_eq!(after.last_acked_seq, before.last_acked_seq);
        assert!(!root.join("identity.json").exists());
        assert_eq!(load_journal(&root).unwrap().stage, MigrateStage::Completed);
        let _ = fs::remove_dir_all(&root);
    }
}

#[test]
fn new_writes_after_migrate_are_not_overwritten_and_token_stays_revoked() {
    let root = short_root("writes");
    seed_legacy(&root);
    apply_migrate(&root, &MigrateOptions::default()).unwrap();
    let inst = instance_dir_of(&root);
    let mut ledger = LocalLedger::open(&inst, "led-w11").unwrap();
    ledger
        .record_delivery_and_reserve_slot("d2", "room-a", "turn-2", 8, false, 3)
        .unwrap();
    let after_write = snapshot_ledger(&inst.join("ledger.sqlite")).unwrap();
    let mut id = BoundIdentity::load_from_dir(&inst).unwrap();
    id.clear_agent_token_and_save(&inst).unwrap();
    resume_migrate(&root, &MigrateOptions::default()).unwrap();
    resume_migrate(&root, &MigrateOptions::default()).unwrap();
    let kept = snapshot_ledger(&inst.join("ledger.sqlite")).unwrap();
    assert_eq!(kept.delivery_rows, after_write.delivery_rows);
    assert_eq!(kept.digest, after_write.digest);
    let live = BoundIdentity::load_from_dir(&inst).unwrap();
    assert!(live.require_agent_token().is_err());
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn wal_pending_survives_checkpoint_copy() {
    let root = short_root("wal");
    seed_identity(&root, "ag-w11", "led-w11", Some("tok-w11"));
    let mut ledger = LocalLedger::open(&root, "led-w11").unwrap();
    ledger.commit_lease_epoch(4).unwrap();
    ledger
        .record_delivery_and_reserve_slot("dw", "room-w", "tw", 8, false, 1)
        .unwrap();
    ledger
        .mark_completed_and_queue_finalized(
            &TurnFinalizedParams {
                delivery_id: "dw".into(),
                session_id: "room-w".into(),
                turn_token: "tw".into(),
                stop_reason: "end_turn".into(),
                final_text: "wal".into(),
                truncated: false,
                steps_summary: vec![],
            },
            2,
        )
        .unwrap();
    let db = root.join("ledger.sqlite");
    let wal = root.join("ledger.sqlite-wal");
    let shm = root.join("ledger.sqlite-shm");
    let db_bytes = fs::read(&db).unwrap();
    let wal_bytes = fs::read(&wal).unwrap_or_default();
    let shm_bytes = fs::read(&shm).unwrap_or_default();
    drop(ledger);
    fs::write(&db, db_bytes).unwrap();
    if !wal_bytes.is_empty() {
        fs::write(&wal, wal_bytes).unwrap();
    }
    if !shm_bytes.is_empty() {
        fs::write(&shm, shm_bytes).unwrap();
    }
    apply_migrate(
        &root,
        &MigrateOptions {
            confirm_adapter: Some("grok".into()),
            ..MigrateOptions::default()
        },
    )
    .unwrap();
    let inst = instance_dir_of(&root);
    let snap = snapshot_ledger(&inst.join("ledger.sqlite")).unwrap();
    assert_eq!(snap.pending_finalized, 1);
    assert_eq!(snap.lease_epoch, 4);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn cli_preview_default_does_not_write() {
    let root = short_root("cli");
    seed_legacy(&root);
    let before = fingerprint_tree(&root);
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_atlink"));
    let out = Command::new(bin)
        .args(["migrate", "--state-dir", root.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("\"readOnly\": true") || stdout.contains("\"readOnly\":true"));
    assert_eq!(fingerprint_tree(&root), before);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn cli_apply_ignores_migrate_fault_env() {
    let root = short_root("faultenv");
    seed_legacy(&root);
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_atlink"));
    let out = Command::new(bin)
        .args(["migrate", "apply", "--state-dir", root.to_str().unwrap()])
        .env("ATLINK_MIGRATE_FAULT", "preflight")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!root.join("identity.json").exists());
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn resume_after_root_retire_completes_even_if_new_ledger_advanced() {
    let root = short_root("retired-advanced");
    seed_legacy(&root);
    let err = apply_migrate(
        &root,
        &MigrateOptions {
            confirm_adapter: None,
            fault: FaultInject::AfterRootRetired,
        },
    )
    .unwrap_err();
    assert_eq!(err.code, "interrupted");
    let inst = instance_dir_of(&root);
    let mut ledger = LocalLedger::open(&inst, "led-w11").unwrap();
    ledger
        .record_delivery_and_reserve_slot("d-advanced", "room-a", "turn-adv", 8, false, 9)
        .unwrap();
    drop(ledger);
    let advanced = snapshot_ledger(&inst.join("ledger.sqlite")).unwrap();
    let out = resume_migrate(&root, &MigrateOptions::default()).unwrap();
    assert_eq!(out.stage, MigrateStage::Completed);
    let kept = snapshot_ledger(&inst.join("ledger.sqlite")).unwrap();
    assert_eq!(kept.delivery_rows, advanced.delivery_rows);
    assert_eq!(kept.digest, advanced.digest);
    assert!(root.join("service.json").is_file());
    let _ = fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn nested_attachment_symlink_is_rejected() {
    let root = short_root("symlink");
    seed_legacy(&root);
    let outside = root.join("outside-secret.bin");
    fs::write(&outside, b"secret").unwrap();
    std::os::unix::fs::symlink(&outside, root.join("attachments").join("leak.bin")).unwrap();
    let err = apply_migrate(&root, &MigrateOptions::default()).unwrap_err();
    assert_eq!(err.code, "symlink", "{}", err.message);
    assert!(root.join("identity.json").is_file());
    let _ = fs::remove_dir_all(&root);
}
