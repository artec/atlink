use super::*;

fn query(id: &str) -> HistoryRequest {
    HistoryRequest {
        project_id: "default".into(),
        session_id: id.into(),
        before_seq: None,
        limit: 1,
    }
}

#[test]
#[ignore = "使用隔离的 CODEX_HOME、本地模拟 Responses 服务和真实 Codex CLI"]
fn local_codex() {
    let dir = std::env::var("ATLINK_TEST_CWD").unwrap();
    assert_eq!(std::env::var("CODEX_HOME").unwrap(), dir);
    let mut args = vec!["app-server".into()];
    if std::env::var_os("ATLINK_PROXY_TEST").is_some() {
        args.push("proxy".into());
    }
    let open =
        || CodexBackend::new("codex", &args, &[("default".into(), dir.clone())], true).unwrap();
    let mut c = open();
    c.initialize(json!({})).unwrap();
    let s = c.create_session(json!({"cwd":dir})).unwrap();
    let id = s["sessionId"].as_str().unwrap();
    for i in 0..2 {
        if i == 1 {
            drop(c);
            c = open();
            let sessions = c.list_sessions(&dir).unwrap().unwrap();
            assert!(sessions.iter().any(|t| t.session_id == id));
            c.load_or_resume_session("session/load", json!({"cwd":dir,"sessionId":id}))
                .unwrap();
        }
        let mut text = String::new();
        let prompt = json!({
            "sessionId":id,
            "prompt":[{"type":"text","text":format!("test{i}")}],
            "deliveryId":format!("delivery{i}")
        });
        let r = c
            .run_prompt(
                prompt,
                &mut |e| {
                    if let TurnStreamEvent::TextDelta(s) = e {
                        text += &s
                    }
                },
                &mut |_| panic!(),
            )
            .unwrap();
        assert_eq!(r, "end_turn");
        assert_eq!(text, "fixture answer");
    }
    // 独立进程模拟本机 Codex 用户续聊，读取时不能遗漏本地新增的问答。
    drop(c);
    let mut c = open();
    let mut local = c.cfg.open().unwrap();
    let path = c.cfg.allowed(&dir).unwrap();
    resume(&mut local, id, &path).unwrap();
    local
        .call(
            "turn/start",
            json!({"threadId":id,"input":[{"type":"text","text":"local","text_elements":[]}]}),
        )
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        assert!(std::time::Instant::now() < deadline);
        if let Some(v) = local.next().unwrap()
            && v["method"] == "turn/completed"
        {
            assert_eq!(v["params"]["turn"]["status"], "completed");
            break;
        }
    }
    drop(local);
    let mut rpc = c.cfg.open().unwrap();
    let cwd = c.cfg.allowed(&dir).unwrap();
    let mut q = query(id);
    let latest = history::page(&mut rpc, q.clone(), &cwd, || true).unwrap();
    assert_eq!(latest.turns[0].question, "local");
    assert_eq!(latest.turns[0].delivery_id, None);
    q.before_seq = latest.next_before_seq;
    for i in [1, 0] {
        let result = history::page(&mut rpc, q.clone(), &cwd, || true).unwrap();
        assert_eq!(result.turns.len(), 1);
        assert_eq!(result.turns[0].question, format!("test{i}"));
        assert_eq!(result.turns[0].answer, "fixture answer");
        assert_eq!(result.turns[0].delivery_id, Some(format!("delivery{i}")));
        q.before_seq = result.next_before_seq;
    }
    assert!(q.before_seq.is_none());
    let mut body = String::new();
    let result = runner::readonly(&cwd, "summarize", || false, &mut |e| {
        if let TurnStreamEvent::TextDelta(a) = e {
            body = a
        }
    })
    .unwrap();
    assert_eq!(result, "end_turn");
    assert_eq!(body, "fixture answer");
    assert_eq!(c.list_sessions(&dir).unwrap().unwrap().len(), 1);
}

const FIXTURE: &str = r#"
import sys,json
def send(**v):print(json.dumps(v),flush=True)
cwd=sys.argv[1]
for line in sys.stdin:
 v=json.loads(line)
 m=v.get('method')
 p=v.get('params',{})
 sid=p.get('threadId','new')
 thread=dict(id=sid,cwd=cwd,status=dict(type='active' if sid=='busy' else 'idle'))
 if sid=='temporary':thread['ephemeral']=True
 if m=='initialized':continue
 if m=='initialize':result={}
 elif m in ['thread/start','thread/read','thread/resume']:result=dict(thread=thread)
 elif m=='thread/list':
  result=dict(data=[dict(thread,id='a'),dict(thread,id='b'),dict(thread,id='busy'),dict(thread,id='foreign',cwd='/no-such-project')])
 elif m=='thread/turns/list':
  items=[dict(type='userMessage',content=[dict(type='text',text='question')]),dict(type='agentMessage',phase='commentary',text='private'),dict(type='commandExecution',text='never'),dict(type='agentMessage',phase='final_answer',text='answer')]
  result=dict(data=[dict(items=items,status='completed'),dict(items=items,status='failed'),dict(items=items,status='completed')])
  if sid=='cycle':
   seen=globals().get('seen',0)+1
   if seen<=3:result['nextCursor']='A' if seen%2 else 'B'
 elif m=='turn/start':
  send(id=v['id'],result=dict(turn=dict(id='t')))
  if p['input'][0]['text']=='stop':continue
  meta=dict(threadId=sid,turnId='t',itemId='i')
  text=p['input'][0]['text']
  if text=='restricted':meta['availableDecisions']=['decline','cancel']
  send(id=81,method='item/commandExecution/requestApproval',params=dict(meta,command='pwd'))
  assert json.loads(sys.stdin.readline())['result']['decision']=='decline'
  if text=='late':
   assert json.loads(sys.stdin.readline())['method']=='turn/interrupt'
  send(method='item/started',params=dict(meta,item=dict(type='agentMessage',id='i',phase='final_answer')))
  send(method='item/agentMessage/delta',params=dict(meta,delta='hello '))
  for target,turn in [(sid,'t'),('foreign','t'),(sid,'stale')]:
   send(method='item/completed',params=dict(threadId=target,turnId=turn,item=dict(type='agentMessage',text=target+turn)))
  if text=='phase':
   send(method='item/completed',params=dict(meta,item=dict(type='agentMessage',phase='draft',text='unfinished')))
  send(method='turn/completed',params=dict(threadId=sid,turn=dict(id='t',status='completed')))
  continue
 elif m=='turn/interrupt':
  assert p in [dict(threadId='a',turnId='t'),dict(threadId='new',turnId='t')]
  send(method='turn/completed',params=dict(threadId=sid,turn=dict(id='t',status='interrupted')))
  continue
 else:raise Exception(m)
 send(id=v['id'],result=result)
"#;
fn fixture() -> (CodexBackend, String) {
    let cwd = std::env::current_dir()
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let b = CodexBackend::new(
        "python3",
        &["-c".into(), FIXTURE.into(), cwd.clone()],
        &[("default".into(), cwd.clone())],
        true,
    )
    .unwrap();
    (b, cwd)
}
#[test]
fn directory_and_scope() {
    let (mut b, cwd) = fixture();
    assert_eq!(
        b.initialize(json!({})).unwrap()["agentCapabilities"]["_meta"][CAP_SESSION_HISTORY],
        true
    );
    assert!(b.list_sessions("/not-allowed").is_err());
    let rows = b.list_sessions(&cwd).unwrap().unwrap();
    assert_eq!(rows.len(), 3);
    assert!(!rows.iter().any(|s| s.session_id == "foreign"));
    assert!(
        b.load_or_resume_session("session/load", json!({"cwd":cwd,"sessionId":"busy"}))
            .is_err()
    );
    assert!(
        b.load_or_resume_session("session/load", json!({"cwd":"/","sessionId":"a"}))
            .is_err()
    );
    assert!(
        b.run_prompt(
            json!({"sessionId":"unknown"}),
            &mut |_| panic!(),
            &mut |_| panic!()
        )
        .is_err()
    );
    assert!(
        CodexBackend::new("codex", &[], &[("default".into(), cwd)], false)
            .unwrap()
            .control_handle()
            .is_none()
    );
}
#[test]
fn selected_session_does_not_redirect_queued_prompt() {
    let (mut b, cwd) = fixture();
    b.list_sessions(&cwd).unwrap();
    b.load_or_resume_session("session/load", json!({"cwd":cwd,"sessionId":"b"}))
        .unwrap();
    let mut out = String::new();
    let mut draft = String::new();
    let r = b
        .run_prompt(
            json!({"sessionId":"a","prompt":[{"type":"text","text":"test"}]}),
            &mut |e| match e {
                TurnStreamEvent::TextDelta(s) => out += &s,
                TurnStreamEvent::SessionUpdate(v) => {
                    draft += v["update"]["content"]["text"].as_str().unwrap()
                }
                _ => {}
            },
            &mut |r| {
                assert_eq!(r.session_id, "a");
                assert_eq!(r.options.len(), 2);
                Ok("decline".into())
            },
        )
        .unwrap();
    assert_eq!(r, "end_turn");
    assert_eq!(out, "at");
    assert_eq!(draft, "hello ");
}
#[test]
fn interrupt_only_current_turn() {
    let (mut b, cwd) = fixture();
    b.list_sessions(&cwd).unwrap();
    let cancel = b.cancel_handle();
    let r = b
        .run_prompt(
            json!({"sessionId":"a","prompt":[{"type":"text","text":"stop"}]}),
            &mut |e| {
                if matches!(e, TurnStreamEvent::Heartbeat) {
                    cancel.cancel_session("a")
                }
            },
            &mut |_| panic!(),
        )
        .unwrap();
    assert_eq!(r, "cancelled");
}
#[test]
fn history_scope_and_cursor() {
    let (mut b, cwd) = fixture();
    let rpc = b.rpc().unwrap();
    assert!(history::page(rpc, query("a"), "/", || true).is_err());
    assert!(history::page(rpc, query("a"), &cwd, || false).is_err());
    let mut q = query("a");
    let p = history::page(rpc, q.clone(), &cwd, || true).unwrap();
    assert_eq!(p.turns[0].answer, "answer");
    assert_eq!(p.next_before_seq, Some(3));
    q.before_seq = p.next_before_seq;
    let p = history::page(rpc, q, &cwd, || true).unwrap();
    assert_eq!(p.turns[0].seq, 1);
    assert_eq!(p.next_before_seq, None);
}

#[test]
fn cancellation_during_approval_suppresses_late_drafts() {
    let (mut b, cwd) = fixture();
    b.list_sessions(&cwd).unwrap();
    let cancel = b.cancel_handle();
    let result = b
        .run_prompt(
            json!({"sessionId":"a","prompt":[{"type":"text","text":"late"}]}),
            &mut |e| assert!(matches!(e, TurnStreamEvent::Heartbeat)),
            &mut |_| {
                cancel.cancel_session("a");
                Ok("accept".into())
            },
        )
        .unwrap();
    assert_eq!(result, "cancelled");
}
#[test]
fn approval_respects_available_decisions() {
    let (mut b, cwd) = fixture();
    b.list_sessions(&cwd).unwrap();
    b.run_prompt(
        json!({"sessionId":"a","prompt":[{"type":"text","text":"restricted"}]}),
        &mut |_| {},
        &mut |_| panic!("没有提供单次允许"),
    )
    .unwrap();
}
#[test]
fn unknown_phase_cannot_replace_answer() {
    let (mut b, cwd) = fixture();
    b.list_sessions(&cwd).unwrap();
    let mut answer = String::new();
    b.run_prompt(
        json!({"sessionId":"a","prompt":[{"type":"text","text":"phase"}]}),
        &mut |e| {
            if let TurnStreamEvent::TextDelta(s) = e {
                answer += &s
            }
        },
        &mut |_| Ok("decline".into()),
    )
    .unwrap();
    assert_eq!(answer, "at");
}
#[test]
fn cyclic_history_cursor_and_expired_authority_are_rejected() {
    let (mut b, cwd) = fixture();
    let rpc = b.rpc().unwrap();
    assert!(history::page(rpc, query("cycle"), &cwd, || true).is_err());
    let checks = std::cell::Cell::new(0);
    assert!(
        history::page(rpc, query("a"), &cwd, || {
            checks.set(checks.get() + 1);
            checks.get() <= 2
        })
        .is_err()
    );
}
#[test]
fn ephemeral_thread_is_not_a_user_session() {
    let (mut b, cwd) = fixture();
    assert!(
        b.load_or_resume_session("session/load", json!({"cwd":cwd,"sessionId":"temporary"}))
            .is_err()
    );
}

#[test]
fn first_interruption_does_not_permanently_mask_history() {
    let (mut b, cwd) = fixture();
    b.create_session(json!({"cwd":cwd})).unwrap();
    assert!(b.cfg.empty.lock().unwrap().contains_key("new"));
    let cancel = b.cancel_handle();
    let r = b
        .run_prompt(
            json!({"sessionId":"new","prompt":[{"type":"text","text":"stop"}]}),
            &mut |e| {
                if matches!(e, TurnStreamEvent::Heartbeat) {
                    cancel.cancel_session("new")
                }
            },
            &mut |_| panic!(),
        )
        .unwrap();
    assert_eq!(r, "cancelled");
    assert!(!b.cfg.empty.lock().unwrap().contains_key("new"));
}
