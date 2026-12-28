//! 同一个模拟子进程验证各声明层从握手到控制和回合的真实接线。
use super::*;
use atlink_core::wire::ext::CAP_SESSION_CONTROLS;

const MOCK: &str = r#"
import os,sys,json
def send(**x):print(json.dumps(dict(jsonrpc='2.0',**x)),flush=True)
def detail():
 return {'sessionId':'s','_meta':{'x.ai/sessionDetail':{'sessionId':'s','cwd':os.getcwd()},'x.ai/session/turnCount':0}}
mode='ask'
for line in sys.stdin:
 v=json.loads(line)
 p=v.get('params',{})
 m=v['method']
 if m=='initialize':r=dict(agentInfo={'name':'grok'},agentCapabilities={'loadSession':True,'promptCapabilities':{'image':True},'_meta':{'cn.at/sessions.history':True}})
 elif m in ('session/new','session/resume','session/load'):
  r=detail()
  r['modes']={'currentModeId':mode,'availableModes':[{'id':'ask'},{'id':'plan'},{'id':'auto'}]}
  send(method='session/update',params={'sessionId':'s','update':{'sessionUpdate':'available_commands_update','availableCommands':[{'name':'compact'}]}})
 elif m=='session/set_mode':
  assert p['sessionId']=='s' and p['modeId']=='plan'
  mode=p['modeId']
  r={}
 elif m=='session/prompt':
  assert p['prompt'][1]==dict(type='image',mimeType='image/png',data='YWJj')
  assert mode=='plan'
  for kind,text in [('agent_thought_chunk','summary'),('agent_message_chunk','ok')]:
   send(method='session/update',params={'sessionId':'s','update':{'sessionUpdate':kind,'content':{'type':'text','text':text}}})
  r={'stopReason':'end_turn'}
 else: raise Exception(m)
 send(id=v['id'],result=r)
"#;

fn adapters() -> [AdapterSpec; 8] {
    [
        crate::antigravity::SPEC,
        crate::gemini::SPEC,
        crate::grok::SPEC,
        crate::qoder::SPEC,
        crate::opencode::SPEC,
        crate::deepseek::SPEC,
        crate::kimi::SPEC,
        crate::minimax::SPEC,
    ]
}

fn exercise(b: &mut dyn AgentBackend, cwd: &str, generic: bool) {
    let init = b.initialize(json!({})).unwrap();
    assert_eq!(
        init["agentCapabilities"]["_meta"][CAP_SESSION_CONTROLS],
        true
    );
    if generic {
        assert!(init["agentCapabilities"]["_meta"][CAP_SESSION_HISTORY].is_null());
        assert!(b.control_handle().is_none());
    }
    b.create_session(json!({"cwd":cwd})).unwrap();
    let v = b.session_controls("p", "s").unwrap();
    assert_eq!(v["commands"][0]["id"], "compact");
    assert_eq!(v["modes"].as_array().unwrap().len(), 2);
    let mut change = json!({"projectId":"else","sessionId":"s","key":"mode","value":"plan"});
    assert!(b.set_session_control(change.clone()).is_err());
    change["projectId"] = json!("p");
    let saved = b.set_session_control(change.clone()).unwrap();
    assert_eq!(saved["modes"][1]["selected"], true);
    change["value"] = json!("auto");
    assert!(b.set_session_control(change).is_err());
    let mut final_text = String::new();
    let mut thought = false;
    b.run_prompt(json!({"sessionId":"s","prompt":[{"type":"text","text":"x"},{"type":"image","mimeType":"image/png","data":"YWJj","ignored":"unsafe"}]}),
        &mut |e|match e{
            TurnStreamEvent::TextDelta(t)=>final_text.push_str(&t),
            TurnStreamEvent::SessionUpdate(u)=>thought|=u["update"]["sessionUpdate"]=="agent_thought_chunk",
            _=>{}
        },&mut |_|panic!("无审批")).unwrap();
    assert_eq!(final_text, "ok");
    assert!(thought);
}

#[test]
fn eight_profiles_and_generic_use_advertised_controls_without_name_privilege() {
    let args = ["-uc".to_string(), MOCK.into()];
    let cwd = std::env::current_dir()
        .unwrap()
        .canonicalize()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let projects = [("p".into(), cwd.clone())];
    for spec in adapters() {
        let mut b = SimpleAcpBackend::new(spec, "python3", &args, &projects, true).unwrap();
        exercise(&mut b, &cwd, false);
    }
    let mut generic = crate::StdioAcpBackend::spawn("python3", &args, false)
        .unwrap()
        .with_projects(&projects);
    exercise(&mut generic, &cwd, true);
}

#[test]
fn all_legacy_delivery_files_keep_their_native_index_and_hide_tombstones() {
    let root = std::env::temp_dir().join(atlink_client::generate_random_hex_id(12).unwrap());
    std::fs::create_dir(&root).unwrap();
    for spec in adapters() {
        let path = root.join(spec.history_db);
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch("CREATE TABLE deliveries(session TEXT,turn_index INTEGER,delivery TEXT,PRIMARY KEY(session,turn_index));INSERT INTO deliveries VALUES('s',2,'old');").unwrap();
        drop(db);
        let store = history::Deliveries::open(&root, spec).unwrap();
        assert_eq!(store.for_session("s").unwrap()[&2], "old");
        store.hide("s", 2, spec).unwrap();
        drop(store);
        let store = history::Deliveries::open(&root, spec).unwrap();
        assert!(store.for_session("s").unwrap().is_empty());
        assert!(store.hidden("s").unwrap().contains(&2));
    }
    std::fs::remove_dir_all(&root).unwrap();
}
