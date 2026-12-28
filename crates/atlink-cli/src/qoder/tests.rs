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

fn fake_qoder_script(dir: &Path) -> PathBuf {
    let script = dir.join("fake_qoder.py");
    let body = r#"import json, os, sys

store_path = os.environ["FAKE_QODER_STORE"]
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
            "agentInfo": {"name": "qoder-cli", "title": "Qoder CLI", "version": "1.2.2"},
            "agentCapabilities": {
                "loadSession": True,
                "sessionCapabilities": {"additionalDirectories": {}, "close": {}, "delete": {}, "fork": {}, "list": {}, "resume": {}},
                "promptCapabilities": {"image": True, "embeddedContext": True},
                "mcpCapabilities": {"http": True, "sse": True},
                "_meta": {"qoder": {"promptQueueing": True}}
            }
        }})
    elif method == "session/new":
        st = load_store()
        sid = f"qd_{len(st['sessions']) + 1}"
        st["sessions"][sid] = {"cwd": params["cwd"], "title": "", "turns": [], "updatedAt": "2026-12-22T00:00:00Z"}
        save_store(st)
        send({"jsonrpc": "2.0", "id": req_id, "result": {"sessionId": sid}})
    elif method == "session/set_mode":
        st = load_store()
        st["modes"].append({"sessionId": params["sessionId"], "modeId": params["modeId"]})
        save_store(st)
        send({"jsonrpc": "2.0", "id": req_id, "result": {}})
    elif method == "session/list":
        st = load_store()
        rows = [
            {"sessionId": sid, "cwd": info["cwd"], "title": info.get("title") or "", "updatedAt": info.get("updatedAt") or "2026-12-22T00:00:00Z"}
            for sid, info in st["sessions"].items()
        ]
        send({"jsonrpc": "2.0", "id": req_id, "result": {"sessions": rows, "nextCursor": None}})
    elif method == "session/load":
        st = load_store()
        sid = params["sessionId"]
        info = st["sessions"].get(sid)
        if not info:
            send({"jsonrpc": "2.0", "id": req_id, "error": {"code": -32000, "message": "not found"}})
            continue
        for t in info["turns"]:
            send({"jsonrpc": "2.0", "method": "session/update", "params": {
                "sessionId": sid,
                "update": {"sessionUpdate": "user_message_chunk", "content": {"type": "text", "text": t["q"]}},
                "_meta": {"agentTimestampMs": t.get("asked", 1000)}
            }})
            send({"jsonrpc": "2.0", "method": "session/update", "params": {
                "sessionId": sid,
                "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": t["a"]}},
                "_meta": {"agentTimestampMs": t.get("answered", 2000)}
            }})
        send({"jsonrpc": "2.0", "id": req_id, "result": {}})
    elif method == "session/prompt":
        st = load_store()
        sid = params["sessionId"]
        text = "\n".join(b.get("text", "") for b in params.get("prompt", []) if b.get("type") == "text")
        if "NEED_PERM" in text:
            send({"jsonrpc": "2.0", "id": 77, "method": "session/request_permission", "params": {
                "sessionId": sid,
                "toolCall": {"toolCallId": "tc-1", "title": "write file"},
                "options": [
                    {"optionId": "once", "kind": "allow_once", "name": "Allow once"},
                    {"optionId": "always", "kind": "allow_always", "name": "Always allow"}
                ]
            }})
            reply = json.loads(sys.stdin.readline())
            if reply["result"]["outcome"].get("outcome") != "selected":
                send({"jsonrpc": "2.0", "id": req_id, "result": {"stopReason": "cancelled"}})
                continue
        answer = f"qd:{text}"
        send({"jsonrpc": "2.0", "method": "session/update", "params": {
            "sessionId": sid,
            "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": answer}}
        }})
        st["sessions"][sid]["turns"].append({"q": text, "a": answer, "asked": 1100, "answered": 1200})
        save_store(st)
        send({"jsonrpc": "2.0", "id": req_id, "result": {"stopReason": "end_turn"}})
"#;
    fs::write(&script, body).unwrap();
    script
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "atlink-qoder-{tag}-{}",
        atlink_client::generate_random_hex_id(6).unwrap()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn lists_sessions_replays_history_and_enforces_permission_and_plan_mode() {
    let (dir, proj_a_s, proj_b_s, store, wrapper) = setup_flow();
    let mut backend = QoderBackend::new(
        "python3",
        &[wrapper.to_string_lossy().into_owned()],
        &[("a".into(), proj_a_s.clone())],
        true,
    )
    .unwrap();
    let init = backend.initialize(json!({})).unwrap();
    assert_eq!(init["agentInfo"]["name"], "qoder");

    let list = backend.list_sessions(&proj_a_s).unwrap().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].session_id, "qd_1");
    assert!(backend.list_sessions(&proj_b_s).is_err());

    let mut out = String::new();
    let stop = backend
        .run_prompt(
            json!({"sessionId": "qd_1", "prompt": [{"type": "text", "text": "ping"}]}),
            &mut |e| {
                if let TurnStreamEvent::TextDelta(t) = e {
                    out.push_str(&t);
                }
            },
            &mut |_| Err(crate::acp_runtime::err(SPEC)),
        )
        .unwrap();
    assert_eq!(stop, "end_turn");
    assert_eq!(out, "qd:ping");

    assert!(backend.control_handle().is_some());
    let page = history::page(
        backend.0.rpc().unwrap(),
        None,
        HistoryRequest {
            project_id: "a".into(),
            session_id: "qd_1".into(),
            before_seq: None,
            limit: 10,
        },
        &proj_a_s,
        || true,
    )
    .unwrap();
    assert_eq!(page.turns.len(), 2);
    assert_eq!(page.turns[1].answer, "qd:ping");

    // AllowAlways must be rejected.
    let denied = backend
        .run_prompt(
            json!({"sessionId": "qd_1", "prompt": [{"type": "text", "text": "NEED_PERM"}]}),
            &mut |_| {},
            &mut |_| Ok("always".into()),
        )
        .unwrap();
    assert_eq!(denied, "cancelled");

    assert_readonly_job(&wrapper, &proj_a_s, &store);
    let _ = fs::remove_dir_all(&dir);
}

fn setup_flow() -> (PathBuf, String, String, PathBuf, PathBuf) {
    let dir = temp_dir("flow");
    let proj_a = dir.join("proj-a");
    let proj_b = dir.join("proj-b");
    fs::create_dir_all(&proj_a).unwrap();
    fs::create_dir_all(&proj_b).unwrap();
    let proj_a_s = canonical(proj_a.to_str().unwrap()).unwrap();
    let proj_b_s = canonical(proj_b.to_str().unwrap()).unwrap();
    let store = dir.join("store.json");
    fs::write(
        &store,
        serde_json::to_string(&json!({
            "sessions": {
                "qd_1": {"cwd": proj_a_s, "title": "Qoder Task", "turns": [{"q": "q1", "a": "a1", "asked": 100, "answered": 200}], "updatedAt": "2026-12-22T00:00:00Z"},
                "qd_other": {"cwd": proj_b_s, "title": "Other", "turns": [], "updatedAt": "2026-12-22T00:01:00Z"}
            },
            "modes": []
        }))
        .unwrap(),
    )
    .unwrap();
    let script = fake_qoder_script(&dir);
    let wrapper = dir.join("run_qoder.py");
    fs::write(
        &wrapper,
        format!(
            "import os, runpy\nos.environ['FAKE_QODER_STORE'] = {:?}\nrunpy.run_path({:?})\n",
            store.to_str().unwrap(),
            script.to_str().unwrap()
        ),
    )
    .unwrap();

    (dir, proj_a_s, proj_b_s, store, wrapper)
}

fn assert_readonly_job(wrapper: &std::path::Path, proj_a_s: &str, store: &std::path::Path) {
    // Runner strips unsafe flags and calls session/set_mode("plan").
    let flag_check = runner::Runner::new(
        SPEC,
        "qodercli",
        &[
            "--acp".into(),
            "--permission-mode".into(),
            "yolo".into(),
            "--dangerously-skip-permissions".into(),
        ],
    );
    assert_eq!(flag_check.readonly_args(), vec!["--acp".to_string()]);

    let job_runner =
        runner::Runner::new(SPEC, "python3", &[wrapper.to_string_lossy().into_owned()]);
    let mut job_out = String::new();
    let job_res = job_runner
        .run(proj_a_s, "daily check", &|| false, &mut |e| {
            if let TurnStreamEvent::TextDelta(t) = e {
                job_out.push_str(&t);
            }
        })
        .unwrap();
    assert_eq!(job_res, "end_turn");
    assert_eq!(job_out, "qd:daily check");

    let saved: Value = serde_json::from_str(&fs::read_to_string(store).unwrap()).unwrap();
    assert_eq!(saved["modes"][0]["modeId"], "plan");
}
