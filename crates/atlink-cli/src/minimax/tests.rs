use super::*;
use crate::acp_runtime::{canonical, runner::Runner};
use crate::agent_jobs::JobRunner;
use atlink_core::wire::ext::HistoryRequest;
use serde_json::json;
use std::fs;
use std::path::PathBuf;

const FAKE_SCRIPT_HEAD: &str = r#"import json, os, sys
store_path = os.environ["FAKE_MINIMAX_STORE"]
def load_store():
    if os.path.exists(store_path):
        with open(store_path, "r", encoding="utf-8") as f:
            return json.load(f)
    return {"sessions": {}, "modes": []}
def save_store(data):
    with open(store_path, "w", encoding="utf-8") as f:
        json.dump(data, f)
def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()
"#;

const FAKE_SCRIPT_LOOP: &str = r#"for line in sys.stdin:
    line = line.strip()
    if not line: continue
    msg = json.loads(line)
    method, req_id, params = msg.get("method"), msg.get("id"), msg.get("params") or {}
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": req_id, "result": {
            "protocolVersion": 1,
            "agentInfo": {"name": "minimax-code", "title": "MiniMax", "version": "0.9.2"},
            "agentCapabilities": {"loadSession": True, "sessionCapabilities": {"list": {}, "resume": {}}, "promptCapabilities": {"image": True}}
        }})
    elif method == "session/new":
        st = load_store(); sid = f"mc_{len(st['sessions']) + 1}"
        st["sessions"][sid] = {"cwd": params["cwd"], "title": "", "turns": [], "updatedAt": "2026-12-22T00:00:00Z"}
        save_store(st); send({"jsonrpc": "2.0", "id": req_id, "result": {"sessionId": sid}})
    elif method == "session/set_mode":
        if os.environ.get("FAKE_FAIL_SET_MODE") == "1":
            send({"jsonrpc": "2.0", "id": req_id, "error": {"code": -32000, "message": "plan denied"}})
            continue
        st = load_store(); st["modes"].append({"sessionId": params["sessionId"], "modeId": params["modeId"]})
        save_store(st); send({"jsonrpc": "2.0", "id": req_id, "result": {}})
    elif method == "session/list":
        if params.get("cwd"):
            send({"jsonrpc": "2.0", "id": req_id, "result": {"sessions": []}}); continue
        st = load_store()
        rows = [{"sessionId": sid, "cwd": info["cwd"], "title": info.get("title") or "", "updatedAt": info.get("updatedAt") or "2026-12-22T00:00:00Z"} for sid, info in st["sessions"].items()]
        send({"jsonrpc": "2.0", "id": req_id, "result": {"sessions": rows, "nextCursor": None}})
    elif method == "session/load":
        st = load_store(); sid = params["sessionId"]; info = st["sessions"].get(sid)
        if not info:
            send({"jsonrpc": "2.0", "id": req_id, "error": {"code": -32000, "message": "not found"}}); continue
        for t in info["turns"]:
            send({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": sid, "update": {"sessionUpdate": "user_message_chunk", "content": {"type": "text", "text": t["q"]}}, "_meta": {"agentTimestampMs": t.get("asked", 1000)}}})
            send({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": sid, "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": t["a"]}}, "_meta": {"agentTimestampMs": t.get("answered", 2000)}}})
        send({"jsonrpc": "2.0", "id": req_id, "result": {}})
    elif method == "session/prompt":
        st = load_store(); sid = params["sessionId"]
        text = "\n".join(b.get("text", "") for b in params.get("prompt", []) if b.get("type") == "text")
        if "NEED_PERM" in text:
            send({"jsonrpc": "2.0", "id": 77, "method": "session/request_permission", "params": {"sessionId": sid, "toolCall": {"toolCallId": "tc-1", "title": "write file"}, "options": [{"optionId": "once", "kind": "allow_once", "name": "Allow once"}, {"optionId": "always", "kind": "allow_always", "name": "Always allow"}]}})
            reply = json.loads(sys.stdin.readline())
            if reply["result"]["outcome"].get("outcome") != "selected":
                send({"jsonrpc": "2.0", "id": req_id, "result": {"stopReason": "cancelled"}}); continue
        answer = f"mc:{text}"
        send({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": sid, "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": answer}}}})
        st["sessions"][sid]["turns"].append({"q": text, "a": answer, "asked": 1100, "answered": 1200})
        save_store(st); send({"jsonrpc": "2.0", "id": req_id, "result": {"stopReason": "end_turn"}})
"#;

struct Fixture {
    dir: PathBuf,
    proj_a: String,
    proj_b: String,
    store: PathBuf,
    wrapper: PathBuf,
    script: PathBuf,
}

fn setup_fixture(tag: &str) -> Fixture {
    let dir = std::env::temp_dir().join(format!(
        "atlink-minimax-{tag}-{}",
        atlink_client::generate_random_hex_id(6).unwrap()
    ));
    let proj_a = dir.join("proj-a");
    let proj_b = dir.join("proj-b");
    fs::create_dir_all(&proj_a).unwrap();
    fs::create_dir_all(&proj_b).unwrap();
    let proj_a_s = canonical(proj_a.to_str().unwrap(), SPEC).unwrap();
    let proj_b_s = canonical(proj_b.to_str().unwrap(), SPEC).unwrap();
    let store = dir.join("store.json");
    let data = json!({
        "sessions": {
            "mc_1": {"cwd": proj_a_s, "title": "MiniMax Task", "turns": [{"q": "q1", "a": "a1", "asked": 100, "answered": 200}], "updatedAt": "2026-12-22T00:00:00Z"},
            "mc_other": {"cwd": proj_b_s, "title": "Other", "turns": [], "updatedAt": "2026-12-22T00:01:00Z"}
        },
        "modes": []
    });
    fs::write(&store, serde_json::to_string(&data).unwrap()).unwrap();
    let script = dir.join("fake_minimax.py");
    fs::write(&script, format!("{FAKE_SCRIPT_HEAD}{FAKE_SCRIPT_LOOP}")).unwrap();
    let wrapper = dir.join("run_minimax.py");
    fs::write(
        &wrapper,
        format!(
            "import os, runpy\nos.environ['FAKE_MINIMAX_STORE'] = {:?}\nrunpy.run_path({:?})\n",
            store.to_str().unwrap(),
            script.to_str().unwrap()
        ),
    )
    .unwrap();
    Fixture {
        dir,
        proj_a: proj_a_s,
        proj_b: proj_b_s,
        store,
        wrapper,
        script,
    }
}

fn collect_prompt(backend: &mut MiniMaxBackend, sid: &str, text: &str) -> (String, String) {
    let mut out = String::new();
    let stop = backend
        .run_prompt(
            json!({"sessionId": sid, "prompt": [{"type": "text", "text": text}]}),
            &mut |e| {
                if let TurnStreamEvent::TextDelta(t) = e {
                    out.push_str(&t);
                }
            },
            &mut |_| Err(ClientError::Backend("denied".into())),
        )
        .unwrap();
    (stop, out)
}

#[test]
fn lists_sessions_replays_history_and_denies_allow_always() {
    let fx = setup_fixture("flow");
    let mut backend = MiniMaxBackend::new(
        "python3",
        &[fx.wrapper.to_string_lossy().into_owned()],
        &[("a".into(), fx.proj_a.clone())],
        true,
    )
    .unwrap();
    let init = backend.initialize(json!({})).unwrap();
    assert_eq!(init["agentInfo"]["name"], "minimax");

    let list = backend.list_sessions(&fx.proj_a).unwrap().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].session_id, "mc_1");
    assert!(backend.list_sessions(&fx.proj_b).is_err());

    let (stop, out) = collect_prompt(&mut backend, "mc_1", "ping");
    assert_eq!((stop.as_str(), out.as_str()), ("end_turn", "mc:ping"));

    assert!(backend.control_handle().is_some());
    let req = HistoryRequest {
        project_id: "a".into(),
        session_id: "mc_1".into(),
        before_seq: None,
        limit: 10,
    };
    let page = backend.0.history_page(req, &fx.proj_a).unwrap();
    assert_eq!(page.turns.len(), 2);
    assert_eq!(page.turns[1].answer, "mc:ping");

    let denied = backend
        .run_prompt(
            json!({"sessionId": "mc_1", "prompt": [{"type": "text", "text": "NEED_PERM"}]}),
            &mut |_| {},
            &mut |_| Ok("always".into()),
        )
        .unwrap();
    assert_eq!(denied, "cancelled");
    let _ = fs::remove_dir_all(&fx.dir);
}

#[test]
fn runner_strips_unsafe_flags_and_requires_plan_mode() {
    let fx = setup_fixture("runner");
    let flag_check = Runner::new(
        SPEC,
        "mcode",
        &[
            "acp".into(),
            "--permission-mode".into(),
            "yolo".into(),
            "--permission-mode=bypass".into(),
            "--allowed-tools=bash".into(),
            "--dangerously-skip-permissions".into(),
            "--auto".into(),
        ],
    );
    assert_eq!(flag_check.readonly_args(), vec!["acp".to_string()]);

    let job_runner = Runner::new(
        SPEC,
        "python3",
        &[fx.wrapper.to_string_lossy().into_owned()],
    );
    let mut job_out = String::new();
    let res = job_runner
        .run(&fx.proj_a, "daily check", &|| false, &mut |e| {
            if let TurnStreamEvent::TextDelta(t) = e {
                job_out.push_str(&t);
            }
        })
        .unwrap();
    assert_eq!(
        (res.as_str(), job_out.as_str()),
        ("end_turn", "mc:daily check")
    );
    let saved: Value = serde_json::from_str(&fs::read_to_string(&fx.store).unwrap()).unwrap();
    assert_eq!(saved["modes"][0]["modeId"], "plan");

    let fail_wrapper = fx.dir.join("run_fail_mode.py");
    fs::write(
        &fail_wrapper,
        format!(
            "import os, runpy\nos.environ['FAKE_MINIMAX_STORE'] = {:?}\nos.environ['FAKE_FAIL_SET_MODE'] = '1'\nrunpy.run_path({:?})\n",
            fx.store.to_str().unwrap(),
            fx.script.to_str().unwrap()
        ),
    )
    .unwrap();
    let failing = Runner::new(
        SPEC,
        "python3",
        &[fail_wrapper.to_string_lossy().into_owned()],
    );
    assert!(
        failing
            .run(&fx.proj_a, "should fail", &|| false, &mut |_| {})
            .is_err()
    );
    let _ = fs::remove_dir_all(&fx.dir);
}

#[test]
#[ignore = "真实 MiniMax：验证会话创建、列表与 load，不发送模型请求"]
fn local_minimax_lists_new_session_and_loads_history() {
    assert!(crate::command_on_path("mcode"), "本机 PATH 中需要有 mcode");
    let fx = setup_fixture("local");
    let mut backend = MiniMaxBackend::new(
        "mcode",
        &["acp".into()],
        &[("a".into(), fx.proj_a.clone())],
        true,
    )
    .unwrap();
    let init = backend.initialize(json!({})).unwrap();
    assert_eq!(init["agentInfo"]["name"], "minimax");
    assert_eq!(init["protocolVersion"], 1);
    let created = backend
        .create_session(json!({"cwd": fx.proj_a, "mcpServers": []}))
        .unwrap();
    let id = created["sessionId"].as_str().unwrap().to_owned();
    let list = backend.list_sessions(&fx.proj_a).unwrap().unwrap();
    assert!(list.iter().any(|s| s.session_id == id));
    backend
        .load_or_resume_session(
            "session/load",
            json!({"cwd": fx.proj_a, "sessionId": id, "mcpServers": []}),
        )
        .unwrap();
    let _ = fs::remove_dir_all(&fx.dir);
}
