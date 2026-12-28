use crate::acp_runtime::history;
use crate::acp_runtime::runner;
use serde_json::json;
fn canonical(path: &str) -> Result<String, ClientError> {
    crate::acp_runtime::canonical(path, SPEC)
}
use super::*;
use crate::agent_jobs::JobRunner;
use atlink_core::wire::ext::HistoryRequest;
use std::fs;
use std::path::PathBuf;

fn fake_dsh_script(dir: &Path) -> PathBuf {
    let script = dir.join("fake_dsh.py");
    let body = r#"import json, os, sys

store_path = os.environ["FAKE_DSH_STORE"]
def load_store():
    if os.path.exists(store_path):
        with open(store_path, "r", encoding="utf-8") as f:
            return json.load(f)
    return {"sessions": {}, "resumed": []}

def save_store(data):
    with open(store_path, "w", encoding="utf-8") as f:
        json.dump(data, f)

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    req_id = msg.get("id")
    params = msg.get("params") or {}
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": req_id, "result": {
            "protocolVersion": 1,
            "agentInfo": {"name": "deepseek-harness-acp", "version": "0.0.1"},
            "agentCapabilities": {
                "mcpCapabilities": {"http": True},
                "promptCapabilities": {"image": False, "audio": False, "embeddedContext": False},
                "sessionCapabilities": {"close": {}, "list": {}, "resume": {}}
            },
            "authMethods": []
        }})
    elif method == "session/new":
        st = load_store()
        sid = f"dsh_{len(st['sessions']) + 1}"
        st["sessions"][sid] = {"cwd": params["cwd"], "title": "", "updatedAt": "2026-12-22T00:00:00Z"}
        save_store(st)
        send({"jsonrpc": "2.0", "id": req_id, "result": {"sessionId": sid}})
    elif method == "session/list":
        st = load_store()
        rows = [
            {"sessionId": sid, "cwd": info["cwd"], "title": info.get("title") or "", "updatedAt": info.get("updatedAt") or "2026-12-22T00:00:00Z"}
            for sid, info in st["sessions"].items()
        ]
        send({"jsonrpc": "2.0", "id": req_id, "result": {"sessions": rows, "nextCursor": None}})
    elif method == "session/resume":
        st = load_store()
        sid = params["sessionId"]
        if sid not in st["sessions"]:
            send({"jsonrpc": "2.0", "id": req_id, "error": {"code": -32000, "message": "not found"}})
            continue
        st["resumed"].append(sid)
        save_store(st)
        send({"jsonrpc": "2.0", "id": req_id, "result": {}})
    elif method == "session/load":
        send({"jsonrpc": "2.0", "id": req_id, "error": {"code": -32601, "message": "method not found"}})
    elif method == "session/set_mode":
        send({"jsonrpc": "2.0", "id": req_id, "error": {"code": -32601, "message": "unsupported"}})
    elif method == "session/prompt":
        sid = params["sessionId"]
        text = "\n".join(b.get("text", "") for b in params.get("prompt", []) if b.get("type") == "text")
        if "NEED_PERM" in text:
            send({"jsonrpc": "2.0", "id": 88, "method": "session/request_permission", "params": {
                "sessionId": sid,
                "toolCall": {"toolCallId": "tc-1", "title": "run bash"},
                "options": [
                    {"optionId": "once", "kind": "allow_once", "name": "Allow once"},
                    {"optionId": "always", "kind": "allow_always", "name": "Always allow"}
                ]
            }})
            reply = json.loads(sys.stdin.readline())
            if reply["result"]["outcome"].get("outcome") != "selected":
                send({"jsonrpc": "2.0", "id": req_id, "result": {"stopReason": "cancelled"}})
                continue
        answer = f"dsh:{text}"
        send({"jsonrpc": "2.0", "method": "session/update", "params": {
            "sessionId": sid,
            "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": answer}}
        }})
        send({"jsonrpc": "2.0", "id": req_id, "result": {"stopReason": "end_turn"}})
"#;
    fs::write(&script, body).unwrap();
    script
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "atlink-deepseek-{tag}-{}",
        atlink_client::generate_random_hex_id(6).unwrap()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn uses_session_resume_without_load_session_and_serves_local_history() {
    let dir = temp_dir("resume");
    let proj = dir.join("proj");
    let state = dir.join("state");
    fs::create_dir_all(&proj).unwrap();
    fs::create_dir_all(&state).unwrap();
    let proj_s = canonical(proj.to_str().unwrap()).unwrap();
    let store = dir.join("store.json");
    fs::write(
        &store,
        serde_json::to_string(&json!({
            "sessions": {
                "dsh_1": {"cwd": proj_s, "title": "Existing DSH", "updatedAt": "2026-12-22T00:00:00Z"}
            },
            "resumed": []
        }))
        .unwrap(),
    )
    .unwrap();
    let script = fake_dsh_script(&dir);
    let wrapper = dir.join("run_dsh.py");
    fs::write(
        &wrapper,
        format!(
            "import os, runpy\nos.environ['FAKE_DSH_STORE'] = {:?}\nrunpy.run_path({:?})\n",
            store.to_str().unwrap(),
            script.to_str().unwrap()
        ),
    )
    .unwrap();

    let mut backend = DeepSeekBackend::new(
        "python3",
        &[wrapper.to_string_lossy().into_owned()],
        &[("p".into(), proj_s.clone())],
        true,
    )
    .unwrap();
    let deliveries = history::Deliveries::open(&state, SPEC).unwrap();
    Arc::get_mut(&mut backend.0.cfg).unwrap().deliveries = Some(deliveries);

    let init = backend.initialize(json!({})).unwrap();
    assert_eq!(init["agentInfo"]["name"], "deepseek");

    let list = backend.list_sessions(&proj_s).unwrap().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].session_id, "dsh_1");

    // Must resume via session/resume since dsh does not advertise loadSession.
    backend
        .load_or_resume_session("session/load", json!({"cwd": proj_s, "sessionId": "dsh_1"}))
        .unwrap();
    let saved: Value = serde_json::from_str(&fs::read_to_string(&store).unwrap()).unwrap();
    assert_eq!(saved["resumed"], json!(["dsh_1"]));

    assert_turn_history(&mut backend, &proj_s);
    // Runner tolerates unsupported session/set_mode and rejects permissions.
    let job_runner =
        runner::Runner::new(SPEC, "python3", &[wrapper.to_string_lossy().into_owned()]);
    assert!(
        job_runner
            .run_restricted(&proj_s, "restricted", &|| false, &mut |_| {})
            .is_err()
    );
    let mut job_out = String::new();
    let job_res = job_runner
        .run(&proj_s, "briefing", &|| false, &mut |e| {
            if let TurnStreamEvent::TextDelta(t) = e {
                job_out.push_str(&t);
            }
        })
        .unwrap();
    assert_eq!(job_res, "end_turn");
    assert_eq!(job_out, "dsh:briefing");

    let blocked = job_runner
        .run(&proj_s, "NEED_PERM", &|| false, &mut |_| {})
        .unwrap();
    assert_eq!(blocked, "cancelled");

    let _ = fs::remove_dir_all(&dir);
}

fn assert_turn_history(backend: &mut DeepSeekBackend, proj_s: &str) {
    let mut out = String::new();
    let stop = backend
        .run_prompt(
            json!({
                "sessionId": "dsh_1",
                "prompt": [{"type": "text", "text": "hello dsh"}],
                "_meta": {"cn.at/deliveryId": "del-1"}
            }),
            &mut |e| {
                if let TurnStreamEvent::TextDelta(t) = e {
                    out.push_str(&t);
                }
            },
            &mut |_| Err(crate::acp_runtime::err(SPEC)),
        )
        .unwrap();
    assert_eq!(stop, "end_turn");
    assert_eq!(out, "dsh:hello dsh");

    let cfg = Arc::clone(&backend.0.cfg);
    let page = history::page(
        backend.0.rpc().unwrap(),
        cfg.deliveries.as_ref(),
        HistoryRequest {
            project_id: "p".into(),
            session_id: "dsh_1".into(),
            before_seq: None,
            limit: 10,
        },
        proj_s,
        || true,
    )
    .unwrap();
    assert_eq!(page.turns.len(), 1);
    assert_eq!(page.turns[0].question, "hello dsh");
    assert_eq!(page.turns[0].answer, "dsh:hello dsh");
    assert_eq!(page.turns[0].delivery_id.as_deref(), Some("del-1"));
}
