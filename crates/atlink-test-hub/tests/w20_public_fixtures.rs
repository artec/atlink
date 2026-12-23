//! W20 公共夹具：隔离目录、双账号、同名电脑、同名项目、重复本地 ID、延迟、时钟、崩溃点与证据脱敏。

use atlink_test_hub::fixtures::{
    ACCOUNT_ALPHA, ACCOUNT_BETA, ASSISTANT_A, ASSISTANT_B, ASSISTANT_C, DUPLICATE_LOCAL_TASK_ID,
    NamedCrashPoint, PublicFixtureWorld, SAME_COMPUTER_NAME, SAME_PROJECT_SHORT_NAME,
    SHARED_SESSION_ID, redact_evidence_text,
};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

fn real_atlink_dir() -> Option<std::path::PathBuf> {
    std::env::var_os("HOME").map(|home| Path::new(&home).join(".atlink"))
}

#[test]
fn public_world_uses_isolated_temp_dirs_never_real_atlink() {
    let world = PublicFixtureWorld::start();
    let root = world.isolated_root();
    assert!(root.exists(), "隔离根目录必须存在");
    assert!(
        root.starts_with(std::env::temp_dir()),
        "夹具必须落在系统临时目录"
    );
    if let Some(real) = real_atlink_dir() {
        assert_ne!(world.isolated_home(), real.as_path());
        assert!(!world.state_dir().starts_with(&real));
        assert!(!root.starts_with(&real));
    }
    assert!(world.isolated_home().join(".atlink").exists());
    assert_ne!(
        world.isolated_home(),
        Path::new(&std::env::var("HOME").unwrap_or_default())
    );
}

#[test]
fn public_world_builds_two_accounts_same_named_computers_and_colliding_ids() {
    let world = PublicFixtureWorld::start();
    let accounts = world.account_ids();
    assert_eq!(accounts, [ACCOUNT_ALPHA, ACCOUNT_BETA]);

    let computers = world.computers();
    assert_eq!(computers.len(), 2);
    assert_eq!(computers[0].display_name, SAME_COMPUTER_NAME);
    assert_eq!(computers[1].display_name, SAME_COMPUTER_NAME);
    assert_ne!(computers[0].computer_key, computers[1].computer_key);
    assert_eq!(computers[0].account_id, ACCOUNT_ALPHA);
    assert_eq!(computers[1].account_id, ACCOUNT_BETA);

    let assistants = world.assistants_on(&computers[0].computer_key);
    assert_eq!(
        assistants
            .iter()
            .map(|a| a.assistant_id.as_str())
            .collect::<Vec<_>>(),
        [ASSISTANT_A, ASSISTANT_B, ASSISTANT_C]
    );

    for assistant in world.all_assistants() {
        assert_eq!(assistant.project_short_name, SAME_PROJECT_SHORT_NAME);
        assert_eq!(assistant.local_task_id, DUPLICATE_LOCAL_TASK_ID);
        assert_eq!(assistant.session_id, SHARED_SESSION_ID);
        assert!(!assistant.marker_text.is_empty());
    }
    let markers: Vec<_> = world
        .all_assistants()
        .iter()
        .map(|a| a.marker_text.clone())
        .collect();
    let unique: std::collections::BTreeSet<_> = markers.iter().cloned().collect();
    assert_eq!(unique.len(), markers.len(), "每个目标必须写入可区分标记");
}

#[test]
fn controllable_clock_and_delay_gate_are_deterministic() {
    let world = PublicFixtureWorld::start();
    let t0 = world.clock().now_ms();
    world.clock().advance_ms(1_500);
    assert_eq!(world.clock().now_ms(), t0 + 1_500);
    world.clock().set_ms(42);
    assert_eq!(world.clock().now_ms(), 42);

    world.hold_responses();
    let started = Instant::now();
    let released = world.wait_for_response_slot(Duration::from_millis(80));
    assert!(!released, "未放行时延迟门必须挡住响应");
    assert!(started.elapsed() >= Duration::from_millis(70));
    world.release_responses();
    assert!(world.wait_for_response_slot(Duration::from_millis(200)));
}

#[test]
fn named_crash_points_cover_hub_dispatch_and_local_persist_windows() {
    let names: Vec<_> = NamedCrashPoint::all().iter().map(|p| p.as_str()).collect();
    for required in [
        "hub_before_tx_commit",
        "hub_after_tx_commit_before_ws_first_byte",
        "hub_after_ws_write_before_ack",
        "local_reserve_before",
        "local_reserve_after",
        "terminal_persisted_before_receipt",
    ] {
        assert!(names.contains(&required), "缺少指定崩溃点 {required}");
    }
    let world = PublicFixtureWorld::start();
    world.arm_crash(NamedCrashPoint::HubAfterWsWriteBeforeAck);
    assert_eq!(
        world.armed_crash(),
        Some(NamedCrashPoint::HubAfterWsWriteBeforeAck)
    );
    world.clear_crash();
    assert_eq!(world.armed_crash(), None);
}

#[test]
fn evidence_records_counts_target_generation_auth_and_persistence_diff() {
    let mut world = PublicFixtureWorld::start();
    let before = world.snapshot_persistence();
    world
        .send_to(ASSISTANT_B, "delivery-b-1", 3)
        .expect("正向投递");
    let after = world.snapshot_persistence();
    let diff = world.diff_persistence(&before, &after);
    let evidence = world.collect_evidence();

    assert_eq!(evidence.call_count_for(ASSISTANT_B), 1);
    assert_eq!(evidence.call_count_for(ASSISTANT_A), 0);
    assert_eq!(evidence.last_target(), Some(ASSISTANT_B));
    assert_eq!(evidence.last_generation(), Some(3));
    assert!(evidence.last_auth_allowed());
    assert!(
        diff.changed_rel_paths
            .iter()
            .any(|p| p.contains("hub.sqlite") || p.contains("executions.json")),
        "持久化差异必须能看到账本或执行记录变化: {:?}",
        diff.changed_rel_paths
    );

    let rendered = evidence.render_redacted();
    assert!(rendered.contains("callCount"));
    assert!(rendered.contains(ASSISTANT_B));
    assert!(rendered.contains("generation"));
    assert!(rendered.contains("auth"));
}

#[test]
fn hub_http_waits_for_delayed_request_bytes() {
    let world = PublicFixtureWorld::start();
    let url = world.hub().hub_url();
    let addr = url.trim_start_matches("http://");
    let mut stream = TcpStream::connect(addr).expect("连接测试 Hub");
    thread::sleep(Duration::from_millis(80));
    let req = format!(
        "GET /rooms/{}/sync?afterSeq=0 HTTP/1.1\r\nHost: {addr}\r\nX-User-Id: {ACCOUNT_ALPHA}\r\nConnection: close\r\n\r\n",
        world.room_id_for(ACCOUNT_ALPHA)
    );
    stream.write_all(req.as_bytes()).expect("延迟后写出请求");
    let mut buf = String::new();
    stream.read_to_string(&mut buf).expect("读取响应");
    assert!(
        buf.starts_with("HTTP/1.1 200"),
        "请求字节晚到时 Hub 必须等齐，不得直接断开: {buf}"
    );
}

#[test]
fn evidence_redacts_secrets_tokens_personal_paths_and_conversation_text() {
    let mut world = PublicFixtureWorld::start();
    let token = world.assistant_token(ASSISTANT_A).to_string();
    let marker = world.assistant(ASSISTANT_A).marker_text.clone();
    let home = world.isolated_home().to_string_lossy().into_owned();
    world
        .send_to(ASSISTANT_A, "delivery-a-1", 1)
        .expect("正向投递");

    let rendered = world.collect_evidence().render_redacted();
    assert!(!rendered.contains(&token), "证据不得含令牌");
    assert!(
        !rendered.contains("Bearer "),
        "证据不得含 Authorization 原文"
    );
    assert!(!rendered.contains(&marker), "证据不得含对话正文");
    assert!(!rendered.contains(&home), "证据不得含隔离 HOME 绝对路径");
    if let Ok(real_home) = std::env::var("HOME") {
        assert!(
            !rendered.contains(&real_home),
            "证据不得含真实个人 HOME 路径"
        );
    }
    assert!(!rendered.contains("/Users/"));

    let dirty =
        format!("Authorization: Bearer {token} path={home} chat={marker} unix=/Users/alice/secret");
    let cleaned = redact_evidence_text(
        &dirty,
        std::slice::from_ref(&token),
        std::slice::from_ref(&marker),
        std::slice::from_ref(&home),
    );
    assert!(!cleaned.contains(&token));
    assert!(!cleaned.contains("Bearer "));
    assert!(!cleaned.contains(&marker));
    assert!(!cleaned.contains(&home));
    assert!(!cleaned.contains("/Users/alice"));
    assert!(cleaned.contains("[redacted-token]") || cleaned.contains("[redacted]"));
    assert!(cleaned.contains("[redacted-conversation]"));
    assert!(cleaned.contains("[redacted-path]"));
}

#[test]
fn redact_strips_bearer_values_and_registry_token_prefixes() {
    let dirty = "Authorization: Bearer live-secret-value atok-42 dtok-7 atok-rec-3 dtok-rec-9";
    let cleaned = redact_evidence_text(dirty, &[], &[], &[]);
    assert!(!cleaned.contains("live-secret-value"), "{cleaned}");
    assert!(!cleaned.contains("atok-42"), "{cleaned}");
    assert!(!cleaned.contains("dtok-7"), "{cleaned}");
    assert!(!cleaned.contains("atok-rec-3"), "{cleaned}");
    assert!(!cleaned.contains("dtok-rec-9"), "{cleaned}");
}
