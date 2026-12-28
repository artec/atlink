use crate::acp_runtime::runner;
use serde_json::json;
fn canonical(path: &str) -> Result<String, ClientError> {
    crate::acp_runtime::canonical(path, SPEC)
}
use super::*;
use atlink_core::wire::ext::{CAP_SESSION_HISTORY, HistoryRequest};
use sha2::{Digest, Sha256};
use std::path::PathBuf;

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
            'agentInfo': {'name': 'gemini-cli', 'title': 'Gemini CLI', 'version': '0.74.1'},
            'agentCapabilities': {
                'loadSession': True,
                'sessionCapabilities': {'close': {}},
                'promptCapabilities': {'image': True, 'audio': True, 'embeddedContext': True},
            },
        }
    elif m == 'session/new':
        result = {'sessionId': 'new'}
    elif m == 'session/load':
        if sid == 'busy':
            send(id=rid, error={'code': 409, 'message': 'busy'}); continue
        if sid == 'a':
            update(sid, 'user_message_chunk', 'question one', 1000)
            update(sid, 'agent_message_chunk', 'answer one', 1100)
            update(sid, 'user_message_chunk', 'question two', 2000)
            update(sid, 'agent_message_chunk', 'answer two', 2100)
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

fn fixture_with_disk() -> (GeminiBackend, String, PathBuf) {
    let dir = std::env::temp_dir().join(format!(
        "atlink-gemini-test-{}",
        atlink_client::generate_random_hex_id(8).unwrap()
    ));
    let proj = dir.join("proj");
    let gemini_home = dir.join(".gemini");
    std::fs::create_dir_all(&proj).unwrap();
    let cwd = canonical(proj.to_str().unwrap()).unwrap();
    let hash = format!("{:x}", Sha256::digest(cwd.as_bytes()));
    let chats = gemini_home.join("tmp").join(hash).join("chats");
    std::fs::create_dir_all(&chats).unwrap();
    std::fs::write(
        chats.join("session-2026-12-21T00-00-aaaa1111.json"),
        serde_json::to_vec(&json!({
            "sessionId": "a",
            "summary": "Fix auth bug",
            "startTime": "2026-12-21T00:00:00Z",
            "lastUpdated": "2026-12-21T00:05:00Z",
            "messages": [
                {"type": "user", "content": "question one", "timestamp": "2026-12-21T00:01:00Z"},
                {"type": "gemini", "content": "answer one", "timestamp": "2026-12-21T00:02:00Z"},
                {"type": "user", "content": "question two\n[Untrusted attachment data]\nsecret\n[End attachment]", "timestamp": "2026-12-21T00:03:00Z"},
                {"type": "gemini", "content": "answer two", "timestamp": "2026-12-21T00:04:00Z"}
            ]
        }))
        .unwrap(),
    )
    .unwrap();
    let args = vec!["-u".into(), "-c".into(), FIXTURE.into(), cwd.clone()];
    let backend = GeminiBackend::new("python3", &args, &[("default".into(), cwd.clone())], true)
        .unwrap()
        .with_gemini_home(gemini_home);
    (backend, cwd, dir)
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
fn directory_disk_scan_and_scope() {
    let (mut backend, cwd, dir) = fixture_with_disk();
    let init = backend.initialize(json!({})).unwrap();
    assert_eq!(init["agentInfo"]["name"], "gemini");
    assert_eq!(
        init["agentCapabilities"]["_meta"][CAP_SESSION_HISTORY],
        true
    );
    let rows = backend.list_sessions(&cwd).unwrap().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].session_id, "a");
    assert_eq!(rows[0].title.as_deref(), Some("Fix auth bug"));
    assert_eq!(rows[0].turns, 2);
    assert!(backend.list_sessions("/not-allowed").is_err());
    assert!(
        backend
            .load_or_resume_session("session/load", json!({"cwd":cwd,"sessionId":"busy"}))
            .is_err()
    );
    let created = backend
        .create_session(json!({"cwd":cwd,"mcpServers":[]}))
        .unwrap();
    assert_eq!(created["sessionId"], "new");
    assert_eq!(backend.list_sessions(&cwd).unwrap().unwrap().len(), 2);
    let strict = GeminiBackend::new(
        "python3",
        &["-u".into(), "-c".into(), FIXTURE.into(), cwd.clone()],
        &[("default".into(), cwd)],
        false,
    )
    .unwrap();
    assert!(strict.control_handle().is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn disk_history_pagination_and_attachment_stripping() {
    let (backend, cwd, dir) = fixture_with_disk();
    let mut q = query("a");
    let page = backend
        .0
        .cfg
        .read_disk_history(&cwd, &q, &|| true)
        .unwrap()
        .unwrap();
    assert_eq!(page.turns.len(), 1);
    assert_eq!(page.turns[0].question.trim(), "question two");
    assert_eq!(page.turns[0].answer, "answer two");
    assert_eq!(page.next_before_seq, Some(2));
    q.before_seq = page.next_before_seq;
    let older = backend
        .0
        .cfg
        .read_disk_history(&cwd, &q, &|| true)
        .unwrap()
        .unwrap();
    assert_eq!(older.turns.len(), 1);
    assert_eq!(older.turns[0].question, "question one");
    assert_eq!(older.next_before_seq, None);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn prompt_filters_sessions_and_handles_permission_and_cancel() {
    let (mut backend, cwd, dir) = fixture_with_disk();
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
                Ok("allow".into())
            },
        )
        .unwrap();
    assert_eq!(stop, "end_turn");
    assert_eq!(text, "hello answer");

    let cancel = backend.cancel_handle();
    let stopped = backend
        .run_prompt(
            json!({"sessionId":"a","prompt":[{"type":"text","text":"stop"}]}),
            &mut |event| {
                if matches!(event, TurnStreamEvent::Heartbeat) {
                    cancel.cancel_session("a");
                }
            },
            &mut |_| panic!(),
        )
        .unwrap();
    assert_eq!(stopped, "cancelled");

    assert!(
        backend
            .run_prompt(
                json!({"sessionId":"a","prompt":[{"type":"text","text":"malformed"}]}),
                &mut |_| {},
                &mut |_| panic!()
            )
            .is_err()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn readonly_runner_strips_yolo_and_enforces_plan_mode() {
    use crate::agent_jobs::JobRunner;
    let flags = runner::Runner::new(
        SPEC,
        "gemini",
        &[
            "--acp".into(),
            "--yolo".into(),
            "--approval-mode".into(),
            "auto_edit".into(),
            "--sandbox".into(),
        ],
    )
    .readonly_args();
    assert!(!flags.iter().any(|a| a == "--yolo" || a == "auto_edit"));
    assert!(flags.windows(2).any(|w| w == ["--approval-mode", "plan"]));
    assert!(flags.iter().any(|a| a == "--sandbox"));

    let (_, cwd, dir) = fixture_with_disk();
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
    let _ = std::fs::remove_dir_all(&dir);
}
