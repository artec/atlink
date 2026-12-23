use super::*;
use atlink_core::RedactedSecret;

fn temp() -> PathBuf {
    let dir = std::env::temp_dir().join(atlink_client::generate_random_hex_id(12).unwrap());
    atlink_client::ensure_secure_dir_0700(&dir).unwrap();
    dir
}

fn identity(agent: &str) -> BoundIdentity {
    BoundIdentity {
        hub_url: "https://link.example.test".into(),
        discovery_url: "https://link.example.test/link/v0/endpoint".into(),
        agent_id: agent.into(),
        agent_token: Some(RedactedSecret::new("fixture")),
        ledger_id: format!("ledger-{agent}"),
        instance_id: format!("inst-{agent}"),
        host_signing_pkcs8_base64: RedactedSecret::new("fixture"),
        keyring: Default::default(),
    }
}

fn seed(dir: &Path, agent: &str) -> (BoundIdentity, String) {
    let b = identity(agent);
    b.save_to_dir(dir).unwrap();
    let ledger = LocalLedger::open(dir, &b.ledger_id).unwrap();
    let conn = Connection::open(ledger.db_path()).unwrap();
    conn.execute(
        "INSERT INTO activity_targets(agent,hub,user,label) VALUES(?,?,?,?)",
        params![b.agent_id, b.hub_url, "owner", "Owner"],
    )
    .unwrap();
    let key = Scope::new(dir, &b).unwrap().key;
    (b, key)
}

fn hourly_task(id: &str, title: &str, root: &str) -> Task {
    Task {
        id: id.into(),
        root: root.into(),
        d: serde_json::from_value(json!({
            "projectId":"default",
            "title": title,
            "instruction":"private",
            "requestedAtMs":1000,
            "clientRequestId": id,
            "time":{"kind":"fixed_interval","anchorMs":2000,"everyMs":3600000}
        }))
        .unwrap(),
        revision: 1,
        phase: "enabled".into(),
        used: 0,
        next: Some(2000),
        epoch: 1,
        version: 0,
        run: String::new(),
    }
}

#[test]
fn missed_periods_skip_without_consuming_runs() {
    let dir = temp();
    let mut db = open(&dir, JobKind::Codex).unwrap();
    let t = hourly_task("job-1", "alpha", "/p");
    save(&db, "owner", &t).unwrap();
    assert!(!skip_if_missed(&mut db, "owner", &t, 2000 + 2_000).unwrap());
    assert!(skip_if_missed(&mut db, "owner", &t, 2000 + 3 * 3_600_000).unwrap());
    let saved = load(&db, "owner").unwrap().pop().unwrap();
    assert_eq!(saved.used, 0);
    assert!(saved.next.unwrap() > 2000 + 3 * 3_600_000);
    drop(db);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn reserved_unknown_result_is_review_and_does_not_rerun() {
    let dir = temp();
    let mut db = open(&dir, JobKind::Codex).unwrap();
    let t = hourly_task("job-1", "alpha", "/p");
    save(&db, "owner", &t).unwrap();
    let reserved = reserve(&mut db, "owner", &t, 2000, true).unwrap().unwrap();
    assert_eq!(reserved.run, "reserved");
    recover_unknown(&mut db, "owner").unwrap();
    let saved = load(&db, "owner").unwrap().pop().unwrap();
    assert_eq!(saved.phase, "review");
    assert_eq!(saved.run, "review");
    assert!(!runnable(&saved));
    assert!(
        reserve(&mut db, "owner", &saved, 9_000_000, true)
            .unwrap()
            .is_none()
    );
    drop(db);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn one_scheduler_lock_per_instance_dir() {
    let dir = temp();
    let first = acquire_scheduler_lock(&dir).unwrap();
    assert!(acquire_scheduler_lock(&dir).is_err());
    drop(first);
    acquire_scheduler_lock(&dir).unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn pending_reports_keep_original_event_id() {
    let dir = temp();
    let (_b, key) = seed(&dir, "agent-a");
    let db = open(&dir, JobKind::Codex).unwrap();
    let t = hourly_task("job-1", "alpha", dir.to_str().unwrap());
    let report = payload(&t, "简报".into(), None, time::now()).unwrap();
    db.execute(
        "INSERT INTO reports VALUES(?,?,?,1)",
        params![
            key,
            report.source_event_id,
            serde_json::to_string(&report).unwrap()
        ],
    )
    .unwrap();
    let mut scope = Scope::new(&dir, &identity("agent-a")).unwrap();
    let grant = RegisterGrant {
        schedule_id: t.id.clone(),
        publish_auth_epoch: t.epoch,
        expected_revoke_version: t.version,
        publish_mode: PublishMode::WithBody,
        allow_followup: true,
    };
    scope
        .ledger
        .enqueue_activity(&scope.target, ActivityOperation::Register(&grant))
        .unwrap();
    flush(&db, &mut scope).unwrap();
    flush(&db, &mut scope).unwrap();
    let pending: i64 = db
        .query_row(
            "SELECT pending FROM reports WHERE owner=? AND event=?",
            params![key, report.source_event_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(pending, 1);
    let queued = scope
        .ledger
        .publication_outcome(&scope.target, &t.id, t.epoch, &report.source_event_id)
        .unwrap();
    assert!(queued.is_some());
    drop(db);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn same_named_tasks_stay_in_their_instance_store() {
    let root = temp();
    let a = root.join("instances").join("inst-a");
    let b = root.join("instances").join("inst-b");
    atlink_client::ensure_secure_dir_0700(&a).unwrap();
    atlink_client::ensure_secure_dir_0700(&b).unwrap();
    let (_ia, ka) = seed(&a, "agent-a");
    let (_ib, kb) = seed(&b, "agent-b");
    let project = root.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let root_s = canonical(project.to_str().unwrap()).unwrap();
    let db_a = open(&a, JobKind::Codex).unwrap();
    let db_b = open(&b, JobKind::Codex).unwrap();
    save(&db_a, &ka, &hourly_task("job-1", "from-a", &root_s)).unwrap();
    save(&db_b, &kb, &hourly_task("job-1", "from-b", &root_s)).unwrap();
    assert!(resolve_job_dir(&root, None).is_err());
    let listed_a = panel_tasks_for(JobKind::Codex, &root, Some("inst-a"), &root_s, "list").unwrap();
    let listed_b = panel_tasks_for(JobKind::Codex, &root, Some("inst-b"), &root_s, "list").unwrap();
    assert_eq!(listed_a["tasks"][0]["title"], "from-a");
    assert_eq!(listed_b["tasks"][0]["title"], "from-b");
    drop((db_a, db_b));
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn revoked_directory_grant_pauses_task() {
    let dir = temp();
    let (b, key) = seed(&dir, "agent-a");
    let gone = dir.join("missing-project");
    let mut db = open(&dir, JobKind::Codex).unwrap();
    save(
        &db,
        &key,
        &hourly_task("job-1", "alpha", gone.to_str().unwrap()),
    )
    .unwrap();
    let jobs = Jobs {
        kind: JobKind::Codex,
        runner: Arc::new(Noop),
        dir: dir.clone(),
        b,
        projects: HashMap::new(),
        scrubber: scrubber(),
        replies: Mutex::default(),
        live: Mutex::default(),
        scheduler_lock: Mutex::default(),
        clock: Mutex::default(),
    };
    let scope = Scope::new(&dir, &jobs.b).unwrap();
    jobs.set_now(5_000);
    assert_eq!(jobs.now_ms(), 5_000);
    jobs.invalidate_grants(&mut db, &scope).unwrap();
    assert_eq!(load(&db, &key).unwrap()[0].phase, "paused");
    assert!(!jobs.allow_attachment(gone.to_str().unwrap()));
    drop(db);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn paused_or_revoked_instance_is_blocked() {
    let root = temp();
    let dir = root.join("instances").join("inst-a");
    atlink_client::ensure_secure_dir_0700(&dir).unwrap();
    seed(&dir, "agent-a");
    atlink_client::InstanceEnablement {
        instance_key: "inst-a".into(),
        agent_id: "agent-a".into(),
        enabled: true,
        revoked: true,
    }
    .save(&root)
    .unwrap();
    assert!(instance_blocked(&dir));
    std::fs::create_dir_all(root.join("runtime")).unwrap();
    std::fs::write(
        root.join("runtime").join("instance-pause.json"),
        br#"{"pausedKeys":["inst-a"]}"#,
    )
    .unwrap();
    assert!(instance_blocked(&dir));
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn briefing_followup_stays_on_original_store() {
    let a = temp();
    let b = temp();
    let (_ia, ka) = seed(&a, "agent-a");
    let (_ib, kb) = seed(&b, "agent-b");
    let db_a = open(&a, JobKind::Codex).unwrap();
    let db_b = open(&b, JobKind::Codex).unwrap();
    let t = hourly_task("job-1", "alpha", "/p");
    let report = payload(&t, "only-a".into(), None, 2000).unwrap();
    db_a.execute(
        "INSERT INTO reports VALUES(?,?,?,0)",
        params![
            ka,
            report.source_event_id,
            serde_json::to_string(&report).unwrap()
        ],
    )
    .unwrap();
    let found_b: rusqlite::Result<String> = db_b.query_row(
        "SELECT data FROM reports WHERE owner=? AND event=?",
        params![kb, report.source_event_id],
        |r| r.get(0),
    );
    assert!(found_b.is_err());
    drop((db_a, db_b));
    std::fs::remove_dir_all(a).unwrap();
    std::fs::remove_dir_all(b).unwrap();
}

struct Noop;
impl JobRunner for Noop {
    fn run(
        &self,
        _cwd: &str,
        _text: &str,
        _stop: &dyn Fn() -> bool,
        _emit: &mut dyn FnMut(TurnStreamEvent),
    ) -> Result<String> {
        Ok("end_turn".into())
    }
}

fn scrubber() -> OutboundScrubber {
    let mapper = atlink_core::VirtualPathMapper::new(atlink_core::HostOs::Posix, None).unwrap();
    OutboundScrubber::new(atlink_core::DetailLevel::Summary, mapper)
}
