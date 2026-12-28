use super::*;
use crate::acp_runtime::history;
use crate::acp_runtime::runner;
use atlink_core::wire::ext::{CAP_SESSION_HISTORY, HistoryRequest};
use serde_json::json;

const FIXTURE: &str = r#"
import sys, json
cwd = sys.argv[1]
def send(**v): print(json.dumps(v), flush=True)
def update(sid, kind, text, at, replay=True):
    send(method='session/update', params={
        'sessionId': sid,
        'update': {'sessionUpdate': kind, 'content': {'type': 'text', 'text': text}},
        '_meta': {'agentTimestampMs': at, 'isReplay': replay},
    })
for line in sys.stdin:
    v = json.loads(line)
    m = v.get('method')
    p = v.get('params', {})
    rid = v.get('id')
    sid = p.get('sessionId', 'new')
    if m in ('session/new', 'session/load', 'session/resume'):
        assert p['mcpServers'] == [] and '_meta' not in p
    if m == 'initialize':
        result = {
            'protocolVersion': 1,
            'agentInfo': {'name': 'Antigravity ACP Server', 'version': '1.6.1'},
            'agentCapabilities': {
                'loadSession': True,
                'sessionCapabilities': {'list': {}, 'load': {}, 'resume': {}, 'close': {}},
                '_meta': {'antigravity': {'tier': True}},
            },
        }
    elif m == 'session/new':
        result = {'sessionId': 'new'}
    elif m == 'session/list':
        result = {'sessions': [
            {'sessionId': x, 'cwd': '/no-such-project' if x == 'foreign' else cwd,
             'title': None if x in ('a', '中文会话名') else x,
             'updatedAt': '2026-12-21T00:00:00Z'}
            for x in ['a', 'b', 'busy', 'foreign', '中文会话名']
        ]}
    elif m in ('session/load', 'session/resume'):
        if sid == 'busy':
            send(id=rid, error={'code': 409, 'message': 'busy'}); continue
        if m == 'session/load' and sid == 'a':
            update(sid, 'user_message_chunk', 'question one', 1000)
            update(sid, 'agent_message_chunk', 'answer one', 1100)
            update(sid, 'user_message_chunk', 'question two', 2000)
            update(sid, 'agent_message_chunk', 'answer two', 2100)
        if m == 'session/load' and sid == 'gapped':
            update(sid, 'user_message_chunk', 'cancelled turn', 1000)
            update(sid, 'agent_message_chunk', 'partial cancelled', 1050)
            update(sid, 'user_message_chunk', 'completed turn', 2000)
            update(sid, 'agent_message_chunk', 'completed answer', 2100)
        if m == 'session/load' and sid == 'partial':
            update(sid, 'user_message_chunk', 'only question', 1000)
        result = {}
    elif m == 'session/set_mode':
        assert p.get('modeId') == 'plan'
        result = {}
    elif m == 'session/prompt':
        text = p['prompt'][0]['text']
        if text == 'malformed':
            update(sid, 'agent_message_chunk', 'partial', 3000, False)
            send(id=rid, result={}); continue
        if text == 'stop':
            update(sid, 'agent_message_chunk', 'partial', 3000, False)
            for raw in sys.stdin:
                cancel = json.loads(raw)
                if cancel.get('method') == 'session/cancel':
                    break
            send(id=rid, result={'stopReason': 'cancelled'}); continue
        send(id='permission', method='session/request_permission', params={
            'sessionId': sid,
            'toolCall': {'toolCallId': 'tc', 'title': 'Run read'},
            'options': [
                {'optionId': 'allow', 'name': 'Allow', 'kind': 'allow_once'},
                {'optionId': 'always', 'name': 'Always', 'kind': 'allow_always'},
                {'optionId': 'reject', 'name': 'Reject', 'kind': 'reject_once'},
            ],
        })
        answer = json.loads(sys.stdin.readline())
        assert answer['result']['outcome']['outcome'] in ['selected', 'cancelled']
        if text in ('cancel-approval', 'bad-choice', 'always-choice', 'summarize'):
            assert answer['result']['outcome'] == {'outcome': 'cancelled'}
        update(sid, 'agent_message_chunk', 'stale', 3000, True)
        update('foreign', 'agent_message_chunk', 'foreign', 3000, False)
        update(sid, 'agent_message_chunk', 'hello ', 3100, False)
        update(sid, 'agent_message_chunk', 'answer', 3200, False)
        result = {'stopReason': 'end_turn'}
    else:
        raise Exception(m)
    send(id=rid, result=result)
"#;

fn fixture() -> (AntigravityBackend, String) {
    let cwd = std::env::current_dir()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let args = vec!["-u".into(), "-c".into(), FIXTURE.into(), cwd.clone()];
    let backend =
        AntigravityBackend::new("python3", &args, &[("default".into(), cwd.clone())], true)
            .unwrap();
    (backend, cwd)
}

fn query(id: &str) -> HistoryRequest {
    HistoryRequest {
        project_id: "default".into(),
        session_id: id.into(),
        before_seq: None,
        limit: 1,
    }
}

#[test]
fn directory_and_scope() {
    let (mut backend, cwd) = fixture();
    let init = backend.initialize(json!({})).unwrap();
    assert_eq!(init["agentInfo"]["name"], "antigravity");
    assert_eq!(init["agentInfo"]["title"], "Antigravity");
    assert_eq!(
        init["agentCapabilities"]["_meta"][CAP_SESSION_HISTORY],
        true
    );
    let rows = backend.list_sessions(&cwd).unwrap().unwrap();
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[3].title.as_deref(), Some("Antigravity · 中文会话名"));
    assert!(!rows.iter().any(|s| s.session_id == "foreign"));
    assert!(backend.list_sessions("/not-allowed").is_err());
    assert!(
        backend
            .load_or_resume_session("session/load", json!({"cwd":cwd,"sessionId":"busy"}))
            .is_err()
    );
    assert!(
        backend
            .load_or_resume_session("session/load", json!({"cwd":"/","sessionId":"a"}))
            .is_err()
    );
    let created = backend
        .create_session(json!({"cwd":cwd,"mcpServers":[]}))
        .unwrap();
    assert_eq!(created["sessionId"], "new");
    assert_eq!(backend.list_sessions(&cwd).unwrap().unwrap().len(), 5);
    let strict = AntigravityBackend::new(
        "python3",
        &["-u".into(), "-c".into(), FIXTURE.into(), cwd.clone()],
        &[("default".into(), cwd)],
        false,
    )
    .unwrap();
    assert!(strict.control_handle().is_none());
}

#[test]
fn prompt_filters_sessions_and_handles_permission() {
    let (mut backend, cwd) = fixture();
    backend.list_sessions(&cwd).unwrap();
    backend
        .load_or_resume_session("session/load", json!({"cwd":cwd,"sessionId":"a"}))
        .unwrap();
    let mut text = String::new();
    let stop = backend
        .run_prompt(
            json!({"sessionId":"a","prompt":[{"type":"text","text":"test"}]}),
            &mut |event| {
                if let TurnStreamEvent::TextDelta(value) = event {
                    text.push_str(&value);
                }
            },
            &mut |request| {
                assert_eq!(request.session_id, "a");
                assert_eq!(request.tool_call_id, "tc");
                Ok("allow".into())
            },
        )
        .unwrap();
    assert_eq!(stop, "end_turn");
    assert_eq!(text, "hello answer");
}

#[test]
fn interrupt_only_current_turn() {
    let (mut backend, cwd) = fixture();
    backend.list_sessions(&cwd).unwrap();
    backend
        .load_or_resume_session("session/load", json!({"cwd":cwd,"sessionId":"a"}))
        .unwrap();
    let cancel = backend.cancel_handle();
    let stop = backend
        .run_prompt(
            json!({"sessionId":"a","prompt":[{"type":"text","text":"stop"}]}),
            &mut |event| {
                if matches!(event, TurnStreamEvent::Heartbeat) {
                    cancel.cancel_session("a")
                }
            },
            &mut |_| panic!(),
        )
        .unwrap();
    assert_eq!(stop, "cancelled");
}

#[test]
fn history_scope_cursor_and_delivery_tracking() {
    let (mut backend, cwd) = fixture();
    let mut request = query("a");
    let page = history::page(
        backend.0.rpc().unwrap(),
        None,
        request.clone(),
        &cwd,
        || true,
    )
    .unwrap();
    assert_eq!(page.turns.len(), 1);
    assert_eq!(page.turns[0].question, "question two");
    assert_eq!(page.next_before_seq, Some(2));
    request.before_seq = page.next_before_seq;
    assert!(
        history::page(
            backend.0.rpc().unwrap(),
            None,
            request.clone(),
            &cwd,
            || { false }
        )
        .is_err()
    );
    let older = history::page(backend.0.rpc().unwrap(), None, request, &cwd, || true).unwrap();
    assert_eq!(older.turns[0].question, "question one");
    assert_eq!(older.next_before_seq, None);

    let partial = history::page(
        backend.0.rpc().unwrap(),
        None,
        query("partial"),
        &cwd,
        || true,
    )
    .unwrap();
    assert!(partial.turns.is_empty());

    let dir = std::env::temp_dir().join(format!(
        "atlink-agy-history-{}",
        atlink_client::generate_random_hex_id(8).unwrap()
    ));
    std::fs::create_dir(&dir).unwrap();
    let deliveries = history::Deliveries::open(&dir, SPEC).unwrap();
    deliveries.hide("gapped", 0, SPEC).unwrap();
    deliveries
        .record("gapped", 1, "delivery-second", SPEC)
        .unwrap();
    let page = history::page(
        backend.0.rpc().unwrap(),
        Some(&deliveries),
        HistoryRequest {
            project_id: "default".into(),
            session_id: "gapped".into(),
            before_seq: None,
            limit: 10,
        },
        &cwd,
        || true,
    )
    .unwrap();
    drop(deliveries);
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(page.turns.len(), 1);
    assert_eq!(page.turns[0].seq, 2);
    assert_eq!(
        page.turns[0].delivery_id.as_deref(),
        Some("delivery-second")
    );
}

#[test]
fn approval_rechecks_cancel_option_membership_and_forbids_allow_always() {
    for text in ["cancel-approval", "bad-choice", "always-choice"] {
        let (mut b, cwd) = fixture();
        b.list_sessions(&cwd).unwrap();
        let cancel = b.cancel_handle();
        let result = b
            .run_prompt(
                json!({"sessionId":"a","prompt":[{"type":"text","text":text}]}),
                &mut |_| {},
                &mut |_| match text {
                    "cancel-approval" => {
                        cancel.cancel_session("a");
                        Ok("allow".into())
                    }
                    "always-choice" => Ok("always".into()),
                    _ => Ok("not-offered".into()),
                },
            )
            .unwrap();
        assert_eq!(
            result,
            if text == "cancel-approval" {
                "cancelled"
            } else {
                "end_turn"
            }
        );
    }
}

#[test]
fn missing_stop_reason_cannot_finalize_partial_output() {
    let (mut b, cwd) = fixture();
    b.list_sessions(&cwd).unwrap();
    assert!(
        b.run_prompt(
            json!({"sessionId":"a","prompt":[{"type":"text","text":"malformed"}]}),
            &mut |_| {},
            &mut |_| panic!()
        )
        .is_err()
    );
}

#[test]
fn readonly_runner_enforces_sandbox_and_plan_mode() {
    use crate::agent_jobs::JobRunner;
    let runner_flags = runner::Runner::new(
        SPEC,
        "agy",
        &["acp".into(), "--dangerously-skip-permissions".into()],
    )
    .readonly_args();
    assert!(
        !runner_flags
            .iter()
            .any(|a| a == "--dangerously-skip-permissions")
    );
    assert!(runner_flags.iter().any(|a| a == "--sandbox"));
    assert!(runner_flags.iter().any(|a| a == "--disable-telemetry"));

    let cwd = std::env::current_dir()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let args = vec!["-u".into(), "-c".into(), FIXTURE.into(), cwd.clone()];
    let runner = runner::Runner::new(SPEC, "python3", &args);
    let mut body = String::new();
    let result = runner
        .run(&cwd, "summarize", &|| false, &mut |event| {
            if let TurnStreamEvent::TextDelta(text) = event {
                body = text
            }
        })
        .unwrap();
    assert_eq!(result, "end_turn");
    assert_eq!(body, "hello answer");
}
