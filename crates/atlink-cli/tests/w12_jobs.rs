//! W12：面板与 CLI 按实例读取任务库；同名任务互不串台。

use atlink_client::{BoundIdentity, LocalLedger};
use atlink_core::RedactedSecret;
use rusqlite::{Connection, params};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::process::Command;

fn temp() -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "atlw12-{}",
        atlink_client::generate_random_hex_id(8).unwrap()
    ));
    atlink_client::ensure_secure_dir_0700(&dir).unwrap();
    dir
}

fn seed_instance(dir: &Path, agent: &str, title: &str, project: &Path) {
    atlink_client::ensure_secure_dir_0700(dir).unwrap();
    let identity = BoundIdentity {
        hub_url: "https://link.example.test".into(),
        discovery_url: "https://link.example.test/link/v0/endpoint".into(),
        agent_id: agent.into(),
        agent_token: Some(RedactedSecret::new("fixture-token")),
        ledger_id: format!("ledger-{agent}"),
        instance_id: format!("inst-{agent}"),
        host_signing_pkcs8_base64: RedactedSecret::new("fixture"),
        keyring: Default::default(),
    };
    identity.save_to_dir(dir).unwrap();
    let ledger = LocalLedger::open(dir, &identity.ledger_id).unwrap();
    let conn = Connection::open(ledger.db_path()).unwrap();
    conn.execute(
        "INSERT INTO activity_targets(agent,hub,user,label) VALUES(?,?,?,?)",
        params![identity.agent_id, identity.hub_url, "owner", "Owner"],
    )
    .unwrap();
    let jobs = Connection::open(dir.join("codex-jobs.sqlite")).unwrap();
    jobs.execute_batch(
        "CREATE TABLE IF NOT EXISTS jobs(owner TEXT,id TEXT,data TEXT,PRIMARY KEY(owner,id));
         CREATE TABLE IF NOT EXISTS reports(owner TEXT,event TEXT,data TEXT,pending INTEGER,PRIMARY KEY(owner,event));",
    )
    .unwrap();
    let root = project.canonicalize().unwrap();
    let task = json!({
        "id":"job-1",
        "root": root,
        "d":{
            "projectId":"default",
            "title": title,
            "instruction":"private",
            "requestedAtMs":1000,
            "clientRequestId":"job-1",
            "time":{"kind":"fixed_interval","anchorMs":2000,"everyMs":3600000},
            "previousDay": false
        },
        "revision":1,
        "phase":"draft",
        "used":0,
        "next":null,
        "epoch":0,
        "version":0
    });
    // owner key must match Scope: hub, agent, ledger, hub_user_id
    let owner = owner_key(dir, &identity);
    jobs.execute(
        "INSERT INTO jobs VALUES(?,?,?)",
        params![owner, "job-1", task.to_string()],
    )
    .unwrap();
}

fn owner_key(dir: &Path, identity: &BoundIdentity) -> String {
    let ledger = LocalLedger::open_existing(dir, &identity.ledger_id).unwrap();
    let target = ledger.activity_target(identity).unwrap();
    serde_json::to_string(&(
        &identity.hub_url,
        &identity.agent_id,
        &identity.ledger_id,
        &target.hub_user_id,
    ))
    .unwrap()
}

fn bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_atlink"))
}

fn list(root: &Path, key: Option<&str>) -> std::process::Output {
    let mut cmd = Command::new(bin());
    cmd.env("ATLINK_STATE_DIR", root)
        .env("HOME", root)
        .arg("codex-tasks")
        .arg("list")
        .arg("--state-dir")
        .arg(root);
    if let Some(key) = key {
        cmd.arg("--instance-key").arg(key);
    }
    cmd.output().unwrap()
}

#[test]
fn two_instances_same_named_tasks_stay_isolated() {
    let root = temp();
    let project = root.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let a = root.join("instances").join("inst-a");
    let b = root.join("instances").join("inst-b");
    seed_instance(&a, "agent-a", "title-a", &project);
    seed_instance(&b, "agent-b", "title-b", &project);

    let missing = list(&root, None);
    assert!(!missing.status.success(), "{missing:?}");

    let out_a = list(&root, Some("inst-a"));
    let out_b = list(&root, Some("inst-b"));
    assert!(
        out_a.status.success(),
        "{}",
        String::from_utf8_lossy(&out_a.stderr)
    );
    assert!(
        out_b.status.success(),
        "{}",
        String::from_utf8_lossy(&out_b.stderr)
    );
    let text_a = String::from_utf8_lossy(&out_a.stdout);
    let text_b = String::from_utf8_lossy(&out_b.stdout);
    assert!(text_a.contains("title-a"), "{text_a}");
    assert!(!text_a.contains("title-b"), "{text_a}");
    assert!(text_b.contains("title-b"), "{text_b}");
    assert!(!text_b.contains("title-a"), "{text_b}");

    let panel_a = atlink_cli::codex::panel_tasks(&a, project.to_str().unwrap(), "list").unwrap();
    let panel_b = atlink_cli::codex::panel_tasks(&b, project.to_str().unwrap(), "list").unwrap();
    assert_eq!(panel_a["tasks"][0]["title"], "title-a");
    assert_eq!(panel_b["tasks"][0]["title"], "title-b");
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn migrated_legacy_jobs_remain_listable_without_instance_key() {
    let root = temp();
    let project = root.join("project");
    std::fs::create_dir_all(&project).unwrap();
    seed_instance(&root, "agent-legacy", "legacy-title", &project);
    atlink_cli::migrate::apply_migrate(&root, &atlink_cli::migrate::MigrateOptions::default())
        .unwrap();
    assert!(!root.join("identity.json").exists());
    let out = list(&root, None);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("legacy-title"), "{text}");
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn legacy_single_assistant_still_reads_config_root() {
    let root = temp();
    let project = root.join("project");
    std::fs::create_dir_all(&project).unwrap();
    seed_instance(&root, "agent-legacy", "legacy-title", &project);
    let out = list(&root, None);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("legacy-title"), "{text}");
    std::fs::remove_dir_all(root).unwrap();
}
