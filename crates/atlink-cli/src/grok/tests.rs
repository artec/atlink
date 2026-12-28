use crate::acp_runtime::history;
use crate::acp_runtime::runner;
use serde_json::json;
fn canonical(path: &str) -> Result<String, ClientError> {
    crate::acp_runtime::canonical(path, SPEC)
}
use super::*;
use atlink_core::wire::ext::{
    CAP_ATTACHMENTS, CAP_SCHEDULES_DRAFT, CAP_SESSION_HISTORY, HistoryRequest,
};

const FIXTURE: &str = r#"
import sys,json
cwd=sys.argv[1]
counts={'a':2,'b':0,'new':0,'gapped':2}
def send(**v): print(json.dumps(v),flush=True)
def detail(sid,path=None):
 return {'sessionId':sid,'models':{},'_meta':{'x.ai/sessionDetail':{'sessionId':sid,'cwd':path or cwd,'kind':'build'},'x.ai/session/turnCount':counts.get(sid,0)}}
def done(sid):
 send(method='_x.ai/session/update',params={'sessionId':sid,'update':{'sessionUpdate':'turn_completed','stop_reason':'end_turn'},'_meta':{'isReplay':True}})
def update(sid,kind,text,at,replay=True):
 send(method='session/update',params={'sessionId':sid,'update':{'sessionUpdate':kind,'content':{'type':'text','text':text}},'_meta':{'agentTimestampMs':at,'isReplay':replay}})
for line in sys.stdin:
 v=json.loads(line);m=v.get('method');p=v.get('params',{});rid=v.get('id');sid=p.get('sessionId','new')
 if m in ('session/new','session/resume','session/load'):
  assert p['mcpServers']==[] and '_meta' not in p
 if m=='initialize':
  result={'protocolVersion':1,'agentCapabilities':{'loadSession':True,'sessionCapabilities':{'list':{},'resume':{}},'_meta':{}}}
 elif m=='session/new': result=detail('new')
 elif m=='session/list':
  result={'sessions':[{'sessionId':x,'cwd':'/no-such-project' if x=='foreign' else cwd,'title':None if x in ('a','中文会话名') else x,'updatedAt':'1970-01-01T00:00:00Z'} for x in ['a','b','busy','foreign','中文会话名']]}
 elif m in ['session/load','session/resume']:
  if sid=='busy':
   send(id=rid,error={'code':409,'message':'busy'});continue
  if m=='session/load' and sid=='a':
   update(sid,'user_message_chunk','question one',1000)
   update(sid,'agent_message_chunk','answer one',1100);done(sid)
   update(sid,'user_message_chunk','question two',2000)
   update(sid,'agent_message_chunk','answer two',2100);done(sid)
  if m=='session/load' and sid=='gapped':
   update(sid,'user_message_chunk','cancelled turn',1000)
   update(sid,'user_message_chunk','completed turn',2000)
   update(sid,'agent_message_chunk','completed answer',2100);done(sid)
  if sid=='b': counts[sid]+=1 if globals().get('loaded_b') else 0;loaded_b=True
  if sid=='partial':
   counts[sid]=1
   update(sid,'user_message_chunk','question',1000)
   update(sid,'agent_message_chunk','unfinished',1100)
  if sid=='missing':
   result=detail(sid);del result['_meta']['x.ai/session/turnCount']
  else: result=detail(sid)
 elif m=='session/set_mode': result={}
 elif m=='session/prompt':
  text=p['prompt'][0]['text']
  if text=='malformed':
   update(sid,'agent_message_chunk','partial',3000,False)
   send(id=rid,result={});continue
  if text=='stop':
   update(sid,'agent_message_chunk','partial',3000,False)
   for raw in sys.stdin:
    cancel=json.loads(raw)
    if cancel.get('method')=='session/cancel':break
   send(id=rid,result={'stopReason':'cancelled'});continue
  send(id='permission',method='session/request_permission',params={'sessionId':sid,'toolCall':{'toolCallId':'tc','title':'Run read'},'options':[{'optionId':'allow','name':'Allow','kind':'allow_once'},{'optionId':'reject','name':'Reject','kind':'reject_once'}]})
  answer=json.loads(sys.stdin.readline())
  assert answer['result']['outcome']['outcome'] in ['selected','cancelled']
  if text in ('cancel-approval','bad-choice','summarize'):
   assert answer['result']['outcome']=={'outcome':'cancelled'}
  update(sid,'agent_message_chunk','stale',3000)
  update('foreign','agent_message_chunk','foreign',3000)
  update(sid,'agent_message_chunk','hello ',3100,False)
  update(sid,'agent_message_chunk','answer',3200,False)
  counts[sid]=counts.get(sid,0)+1
  result={'stopReason':'end_turn'}
 else: raise Exception(m)
 send(id=rid,result=result)
"#;

fn fixture() -> (GrokBackend, String) {
    let cwd = std::env::current_dir()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let args = vec!["-u".into(), "-c".into(), FIXTURE.into(), cwd.clone()];
    let backend =
        GrokBackend::new("python3", &args, &[("default".into(), cwd.clone())], true).unwrap();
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
    assert_eq!(
        init["agentCapabilities"]["_meta"][CAP_SESSION_HISTORY],
        true
    );
    let rows = backend.list_sessions(&cwd).unwrap().unwrap();
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[3].title.as_deref(), Some("Grok · 中文会话名"));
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
    let strict = GrokBackend::new(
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
    let mut drafts = String::new();
    let stop = backend
        .run_prompt(
            json!({"sessionId":"a","prompt":[{"type":"text","text":"test"}]}),
            &mut |event| match event {
                TurnStreamEvent::TextDelta(value) => text.push_str(&value),
                TurnStreamEvent::SessionUpdate(value)
                    if value["sessionId"] == "a"
                        && value["update"]["sessionUpdate"] == "agent_message_chunk" =>
                {
                    drafts.push_str(value["update"]["content"]["text"].as_str().unwrap());
                }
                _ => {}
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
    assert!(drafts.contains("hello "));
    assert!(!text.contains("foreign"));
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
fn history_scope_and_cursor() {
    let (mut backend, cwd) = fixture();
    assert!(history::page(backend.0.rpc().unwrap(), None, query("a"), "/", || true).is_err());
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
    let older = history::page(
        backend.0.rpc().unwrap(),
        None,
        request.clone(),
        &cwd,
        || false,
    )
    .err()
    .unwrap();
    assert_eq!(older.to_string(), backend_error());
    let older = history::page(backend.0.rpc().unwrap(), None, request, &cwd, || true).unwrap();
    assert_eq!(older.turns[0].question, "question one");
    assert_eq!(older.next_before_seq, None);
}
#[test]
fn history_delivery_tracks_native_turn_position() {
    let (mut backend, cwd) = fixture();
    let dir = std::env::temp_dir().join(format!(
        "atlink-grok-history-{}",
        atlink_client::generate_random_hex_id(8).unwrap()
    ));
    std::fs::create_dir(&dir).unwrap();
    let deliveries = history::Deliveries::open(&dir, SPEC).unwrap();
    deliveries
        .record("gapped", 1, "delivery-second", SPEC)
        .unwrap();
    let page = history::page(
        backend.0.rpc().unwrap(),
        Some(&deliveries),
        query("gapped"),
        &cwd,
        || true,
    );
    deliveries.hide("gapped", 1, SPEC).unwrap();
    let hidden = history::page(
        backend.0.rpc().unwrap(),
        Some(&deliveries),
        query("gapped"),
        &cwd,
        || true,
    );
    deliveries
        .record("gapped", 1, "delivery-second", SPEC)
        .unwrap();
    let restored = history::page(
        backend.0.rpc().unwrap(),
        Some(&deliveries),
        query("gapped"),
        &cwd,
        || true,
    );
    drop(deliveries);
    std::fs::remove_dir_all(&dir).unwrap();
    let page = page.unwrap();
    assert_eq!(page.turns.len(), 1);
    assert_eq!(page.turns[0].seq, 2);
    assert_eq!(
        page.turns[0].delivery_id.as_deref(),
        Some("delivery-second")
    );
    assert!(hidden.unwrap().turns.is_empty());
    assert_eq!(
        restored.unwrap().turns[0].delivery_id.as_deref(),
        Some("delivery-second")
    );
}

fn backend_error() -> String {
    crate::acp_runtime::err(SPEC).to_string()
}

#[test]
fn readonly_runner_uses_isolated_session() {
    use crate::agent_jobs::JobRunner;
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

fn with_test_state(backend: GrokBackend, cwd: &str) -> GrokBackend {
    use atlink_client::{BoundIdentity, generate_random_hex_id};
    use atlink_core::{DetailLevel, HostOs, OutboundScrubber, RedactedSecret, VirtualPathMapper};
    let dir = std::path::Path::new(cwd).join("state");
    BoundIdentity {
        hub_url: "https://link.example.test".into(),
        discovery_url: "https://link.example.test/link/v0/endpoint".into(),
        agent_id: "grok-test".into(),
        agent_token: Some(RedactedSecret::new("fixture")),
        ledger_id: generate_random_hex_id(8).unwrap(),
        instance_id: "test".into(),
        host_signing_pkcs8_base64: RedactedSecret::new("fixture"),
        keyring: Default::default(),
    }
    .save_to_dir(&dir)
    .unwrap();
    let mut mapper = VirtualPathMapper::new(HostOs::Posix, None).unwrap();
    mapper.register_project("default", cwd).unwrap();
    backend
        .with_state(dir, OutboundScrubber::new(DetailLevel::Summary, mapper))
        .unwrap()
}

#[test]
#[ignore = "真实 Grok CLI：由 grok_local.py 提供隔离 HOME 与本地模型替身"]
fn local_grok() {
    use crate::agent_jobs::JobRunner;
    let cwd = canonical(&std::env::var("ATLINK_TEST_CWD").unwrap()).unwrap();
    let args = vec!["--no-auto-update".into(), "agent".into(), "stdio".into()];
    let open = || {
        with_test_state(
            GrokBackend::new("grok", &args, &[("default".into(), cwd.clone())], true).unwrap(),
            &cwd,
        )
    };
    let mut backend = open();
    let init = backend.initialize(json!({})).unwrap();
    assert_eq!(init["agentCapabilities"]["_meta"][CAP_ATTACHMENTS], true);
    assert_eq!(
        init["agentCapabilities"]["_meta"][CAP_SCHEDULES_DRAFT],
        true
    );
    let id = backend
        .create_session(json!({"cwd":cwd,"mcpServers":[]}))
        .unwrap()["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    let mut answer = String::new();
    backend.run_prompt(json!({"sessionId":id,"deliveryId":"delivery-real","prompt":[{"type":"text","text":"Reply with exactly GROK_ADAPTER_OK and do not use tools."}]}), &mut |event| {
        if let TurnStreamEvent::TextDelta(text) = event { answer.push_str(&text) }
    }, &mut |_| Ok("reject".into())).unwrap();
    assert_eq!(answer.trim(), "GROK_ADAPTER_OK");
    drop(backend);
    let mut backend = open();
    assert!(
        backend
            .list_sessions(&cwd)
            .unwrap()
            .unwrap()
            .iter()
            .any(|s| s.session_id == id)
    );
    backend
        .load_or_resume_session("session/load", json!({"cwd":cwd,"sessionId":id}))
        .unwrap();
    let cfg = backend.0.cfg.clone();
    let page = history::page(
        backend.0.rpc().unwrap(),
        cfg.deliveries.as_ref(),
        query(&id),
        &cwd,
        || true,
    )
    .unwrap();
    assert_eq!(page.turns[0].answer.trim(), "GROK_ADAPTER_OK");
    assert_eq!(page.turns[0].delivery_id.as_deref(), Some("delivery-real"));
    let cancel = backend.cancel_handle();
    let mut partial = String::new();
    let stopped = backend.run_prompt(
        json!({"sessionId":id,"deliveryId":"delivery-cancelled","prompt":[{"type":"text","text":"Stream GROK_CANCEL until cancelled."}]}),
        &mut |event| {
            if let TurnStreamEvent::TextDelta(text) = event {
                partial.push_str(&text);
                cancel.cancel_session(&id);
            }
        },
        &mut |_| Ok("reject".into()),
    ).unwrap();
    assert_eq!(stopped, "cancelled");
    assert!(!partial.is_empty());
    drop(backend);
    let mut backend = open();
    let cfg = backend.0.cfg.clone();
    let mut request = query(&id);
    request.limit = 20;
    let page = history::page(
        backend.0.rpc().unwrap(),
        cfg.deliveries.as_ref(),
        request,
        &cwd,
        || true,
    )
    .unwrap();
    assert_eq!(page.turns.len(), 1);
    assert_eq!(page.turns[0].delivery_id.as_deref(), Some("delivery-real"));
    let runner = runner::Runner::new(SPEC, "grok", &args);
    let mut briefing = String::new();
    let stop = runner
        .run(
            &cwd,
            "Reply with exactly GROK_JOB_OK and do not use tools.",
            &|| false,
            &mut |event| {
                if let TurnStreamEvent::TextDelta(text) = event {
                    briefing = text
                }
            },
        )
        .unwrap();
    assert_eq!(stop, "end_turn");
    assert_eq!(briefing.trim(), "GROK_JOB_OK");
}

#[test]
fn incomplete_native_turn_is_not_history() {
    let (mut b, cwd) = fixture();
    let page = history::page(b.0.rpc().unwrap(), None, query("partial"), &cwd, || true).unwrap();
    assert!(page.turns.is_empty());
}

#[test]
fn approval_rechecks_cancel_and_option_membership() {
    for text in ["cancel-approval", "bad-choice"] {
        let (mut b, cwd) = fixture();
        b.list_sessions(&cwd).unwrap();
        let cancel = b.cancel_handle();
        let result = b
            .run_prompt(
                json!({"sessionId":"a","prompt":[{"type":"text","text":text}]}),
                &mut |_| {},
                &mut |_| {
                    if text == "cancel-approval" {
                        cancel.cancel_session("a");
                        Ok("allow".into())
                    } else {
                        Ok("not-offered".into())
                    }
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
fn session_parameters_are_local_and_count_is_required() {
    let (mut b, cwd) = fixture();
    b.create_session(json!({"cwd":cwd,"_meta":{"cn.at/forceNewSession":true},"mcpServers":[{"name":"unexpected"}]})).unwrap();
    b.load_or_resume_session(
        "session/load",
        json!({"cwd":cwd,"sessionId":"a","mcpServers":[{}]}),
    )
    .unwrap();
    assert!(
        b.load_or_resume_session("session/load", json!({"cwd":cwd,"sessionId":"missing"}))
            .is_err()
    );
    assert!(
        b.load_or_resume_session("session/load", json!({"cwd":cwd,"sessionId":"b"}))
            .is_ok()
    );
    assert_eq!(b.0.cfg.empty.lock().unwrap().get("b"), Some(&cwd));
    b.load_or_resume_session("session/load", json!({"cwd":cwd,"sessionId":"b"}))
        .unwrap();
    assert!(!b.0.cfg.empty.lock().unwrap().contains_key("b"));
}

#[test]
fn history_aborts_when_binding_expires_during_replay() {
    let (mut b, cwd) = fixture();
    let live = std::cell::Cell::new(true);
    assert!(
        history::page(b.0.rpc().unwrap(), None, query("a"), &cwd, || live
            .replace(false))
        .is_err()
    );
}
