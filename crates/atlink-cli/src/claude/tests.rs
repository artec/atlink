use super::*;
use agent_jobs::JobRunner;

fn query(id: &str) -> HistoryRequest {
    HistoryRequest {
        project_id: "default".into(),
        session_id: id.into(),
        before_seq: None,
        limit: 1,
    }
}
#[test]
#[ignore = "由 tests/claude_local.py 在隔离 HOME 和模拟 Messages 服务下运行"]
fn local_claude() {
    let dir = std::env::var("ATLINK_TEST_CWD").unwrap();
    assert_eq!(dir, std::env::var("HOME").unwrap());
    let cwd = canonical(&dir).unwrap();
    let open = || {
        let mut c = ClaudeBackend::new(&[("default".into(), cwd.clone())], true).unwrap();
        Arc::get_mut(&mut c.cfg).unwrap().deliveries =
            Some(history::Deliveries::open(Path::new(&dir)).unwrap());
        c.initialize(json!({})).unwrap();
        c
    };
    let mut c = open();
    let new = c.create_session(json!({"cwd":cwd})).unwrap();
    let id = field(&new, "sessionId").unwrap();
    for i in 0..2 {
        if i == 1 {
            drop(c);
            c = open();
            let rows = c.list_sessions(&cwd).unwrap().unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].session_id, id);
            c.load_or_resume_session("session/load", json!({"cwd":cwd,"sessionId":id}))
                .unwrap();
        }
        let mut answer = vec![];
        let mut chunks = 0;
        let p = json!({"sessionId":id,"deliveryId":format!("d{i}"),"prompt":[{"type":"text","text":format!("question{i}")}]});
        let result = c
            .run_prompt(
                p,
                &mut |e| match e {
                    TurnStreamEvent::TextDelta(v) => answer.push(v),
                    TurnStreamEvent::SessionUpdate(_) => chunks += 1,
                    _ => {}
                },
                &mut |_| panic!(),
            )
            .unwrap();
        assert_eq!(result, "end_turn");
        assert_eq!(answer, ["mock answer"]);
        assert!(chunks > 0);
    }
    let mut q = query(id);
    for i in [1, 0] {
        let page = c
            .cfg
            .read(&cwd, id, Some(&q), || true)
            .unwrap()
            .page(q.clone())
            .unwrap();
        assert_eq!(page.turns.len(), 1);
        let t = &page.turns[0];
        assert_eq!(t.question, format!("question{i}"));
        assert_eq!(t.answer, "mock answer");
        assert_eq!(t.delivery_id, Some(format!("d{i}")));
        q.before_seq = page.next_before_seq;
    }
    let runner = turn::Runner("claude".into());
    assert_eq!(
        runner.run(&cwd, "report", &|| false, &mut |_| {}).unwrap(),
        "end_turn"
    );
    assert_eq!(c.list_sessions(&cwd).unwrap().unwrap().len(), 1);
}

#[test]
fn routes_reject_foreign_transcripts_and_preserve_queued_id() {
    let tmp = std::env::temp_dir().join(uuid().unwrap());
    std::fs::create_dir_all(tmp.join("one.two")).unwrap();
    std::fs::create_dir_all(tmp.join("one-two")).unwrap();
    let a = canonical(tmp.join("one.two").to_str().unwrap()).unwrap();
    let b = canonical(tmp.join("one-two").to_str().unwrap()).unwrap();
    let mut c =
        ClaudeBackend::new(&[("a".into(), a.clone()), ("b".into(), b.clone())], true).unwrap();
    Arc::get_mut(&mut c.cfg).unwrap().home = tmp.clone();
    let folder = c.cfg.folder(&a).unwrap();
    assert_eq!(folder, c.cfg.folder(&b).unwrap());
    std::fs::create_dir_all(&folder).unwrap();
    let sid = uuid().unwrap();
    let file = folder.join(format!("{sid}.jsonl"));
    let mut rows = String::new();
    for (kind, msg) in [
        ("user", json!({"content":"question"})),
        (
            "assistant",
            json!({"content":[{"type":"thinking","thinking":"private"}],"stop_reason":"tool_use"}),
        ),
        (
            "user",
            json!({"content":[{"type":"tool_result","content":"raw"}]}),
        ),
        (
            "assistant",
            json!({"content":[{"type":"text","text":"answer"}],"stop_reason":"end_turn"}),
        ),
    ] {
        rows += &format!(
            "{}\n",
            json!({"type":kind,"sessionId":sid,"cwd":a,"uuid":uuid().unwrap(),"message":msg})
        );
    }
    std::fs::write(&file, &rows).unwrap();
    assert!(c.list_sessions(&b).unwrap().unwrap().is_empty());
    assert_eq!(c.list_sessions(&a).unwrap().unwrap()[0].turns, 1);
    assert!(
        c.load_or_resume_session("session/load", json!({"cwd":b,"sessionId":sid}))
            .is_err()
    );
    assert!(c.cfg.read(&a, "../bad", None, || true).is_err());
    assert!(c.cfg.read(&a, &sid, None, || false).is_err());
    let mut q = query(&sid);
    q.project_id = "a".into();
    let t = c
        .cfg
        .read(&a, &sid, Some(&q), || true)
        .unwrap()
        .page(q)
        .unwrap()
        .turns
        .pop()
        .unwrap();
    assert_eq!(
        (t.question, t.answer, t.delivery_id),
        ("question".into(), "answer".into(), None)
    );
    c.load_or_resume_session("session/load", json!({"cwd":a,"sessionId":sid}))
        .unwrap();
    let new = c
        .create_session(json!({"cwd":a,"_meta":{"cn.at/forceNewSession":true}}))
        .unwrap();
    assert_ne!(new["sessionId"], sid);
    let fresh_id = field(&new, "sessionId").unwrap();
    assert!(c.cfg.fresh(fresh_id, &a));
    std::fs::write(
        folder.join(format!("{fresh_id}.jsonl")),
        rows.replace(&sid, fresh_id),
    )
    .unwrap();
    c.load_or_resume_session("session/load", json!({"cwd":a,"sessionId":fresh_id}))
        .unwrap();
    assert!(!c.cfg.fresh(fresh_id, &a));
    assert_eq!(c.routes.get(&sid), Some(&a));
    std::fs::write(&file, rows.replace(&a, &b)).unwrap();
    assert!(
        c.run_prompt(
            json!({"sessionId":sid,"prompt":[{"type":"text","text":"queued"}]}),
            &mut |_| panic!(),
            &mut |_| panic!()
        )
        .is_err()
    );
    std::fs::remove_dir_all(tmp).unwrap();
}

#[test]
fn cancel_is_scoped_and_strict_disables_controls() {
    let c = ClaudeBackend::new(
        &[(
            "p".into(),
            std::env::current_dir().unwrap().display().to_string(),
        )],
        false,
    )
    .unwrap();
    assert!(c.control_handle().is_none());
    c.cancel.begin("selected");
    c.cancel_handle().cancel_session("other");
    assert!(!c.cancel.stopped());
    c.cancel_handle().cancel_session("selected");
    assert!(c.cancel.stopped());
    c.cancel.end();
    assert!(!c.cancel.stopped());
}

#[test]
fn claude_loopback_attachment_follows_explicit_flag() {
    let cwd = std::env::temp_dir().display().to_string();
    let on = ClaudeBackend::new(&[("default".into(), cwd.clone())], false)
        .unwrap()
        .with_loopback(true);
    assert!(crate::bind::attachment_hub_allowed(
        "http://127.0.0.1:9",
        on.cfg.allow_loopback
    ));
    assert!(!crate::bind::attachment_hub_allowed(
        "http://files.example.test",
        on.cfg.allow_loopback
    ));
    let off = ClaudeBackend::new(&[("default".into(), cwd)], false).unwrap();
    assert!(!crate::bind::attachment_hub_allowed(
        "http://127.0.0.1:9",
        off.cfg.allow_loopback
    ));
}

#[test]
fn absolute_program_path_is_used_instead_of_path_lookup() {
    let cwd = std::env::current_dir().unwrap().display().to_string();
    let missing = "/tmp/atlink-w04-missing-claude-bin";
    let mut backend =
        ClaudeBackend::with_program(missing, &[("default".into(), cwd)], false).unwrap();
    assert!(backend.initialize(json!({})).is_err());
    assert!(!std::path::Path::new(missing).exists());
}
