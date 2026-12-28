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

fn fake_acp_script(dir: &Path) -> PathBuf {
    let script = dir.join("fake_opencode.py");
    let body = r#"import json, os, sys

store_path = os.environ["FAKE_OPENCODE_STORE"]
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
            "agentCapabilities": {
                "loadSession": True,
                "promptCapabilities": {"embeddedContext": True, "image": True},
                "sessionCapabilities": {"list": {}, "resume": {}, "close": {}, "delete": {}, "fork": {}}
            }
        }})
    elif method == "session/new":
        st = load_store()
        sid = f"ses_{len(st['sessions']) + 1}"
        st["sessions"][sid] = {"cwd": params["cwd"], "title": "", "turns": [], "updatedAt": "2026-12-21T10:00:00Z"}
        save_store(st)
        send({"jsonrpc": "2.0", "id": req_id, "result": {"sessionId": sid}})
    elif method == "session/set_mode":
        st = load_store()
        st["modes"].append({"sessionId": params["sessionId"], "modeId": params["modeId"]})
        save_store(st)
        send({"jsonrpc": "2.0", "id": req_id, "result": {}})
    elif method == "session/list":
        st = load_store()
        rows = []
        for sid, info in st["sessions"].items():
            entry = {
                "sessionId": sid,
                "cwd": info["cwd"],
                "title": info.get("title") or "",
                "updatedAt": info.get("updatedAt") or "2026-12-21T10:00:00Z",
            }
            if info.get("child"):
                entry["_meta"] = {"opencode/child-session": {"id": sid, "parentID": "ses_1", "title": "Subagent"}}
            rows.append(entry)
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
            send({"jsonrpc": "2.0", "id": 999, "method": "session/request_permission", "params": {
                "sessionId": sid,
                "toolCall": {"toolCallId": "tc-1", "title": "edit file"},
                "options": [
                    {"optionId": "once", "kind": "allow_once", "name": "Allow once"},
                    {"optionId": "always", "kind": "allow_always", "name": "Always allow"},
                    {"optionId": "reject", "kind": "reject_once", "name": "Reject"}
                ]
            }})
            reply = json.loads(sys.stdin.readline())
            outcome = reply["result"]["outcome"]
            if outcome.get("outcome") != "selected":
                send({"jsonrpc": "2.0", "id": req_id, "result": {"stopReason": "cancelled"}})
                continue
        if "CHILD_UPDATE" in text:
            send({"jsonrpc": "2.0", "method": "session/update", "params": {
                "sessionId": sid,
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": "CHILD_NOISE"},
                    "_meta": {"opencode/child-session": {"id": "ses_sub", "parentID": sid, "title": "Explore"}}
                }
            }})
        answer = f"ok:{text}"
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
        "atlink-opencode-{tag}-{}",
        atlink_client::generate_random_hex_id(6).unwrap()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn filters_child_sessions_and_other_cwd_and_replays_history() {
    let dir = temp_dir("hist");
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
                "ses_1": {"cwd": proj_a_s, "title": "Main task", "turns": [{"q": "hi", "a": "hello", "asked": 100, "answered": 200}], "updatedAt": "2026-12-21T08:00:00Z"},
                "ses_child": {"cwd": proj_a_s, "title": "Subagent", "child": true, "turns": [], "updatedAt": "2026-12-21T08:01:00Z"},
                "ses_other": {"cwd": proj_b_s, "title": "Other project", "turns": [], "updatedAt": "2026-12-21T08:02:00Z"}
            },
            "modes": []
        }))
        .unwrap(),
    )
    .unwrap();
    let script = fake_acp_script(&dir);
    // Use per-test env via wrapper shell? Avoid global env races by passing path in script.
    let wrapper = dir.join("run_fake.py");
    fs::write(
        &wrapper,
        format!(
            "import os, runpy\nos.environ['FAKE_OPENCODE_STORE'] = {:?}\nrunpy.run_path({:?})\n",
            store.to_str().unwrap(),
            script.to_str().unwrap()
        ),
    )
    .unwrap();

    let mut backend = OpenCodeBackend::new(
        "python3",
        &[wrapper.to_string_lossy().into_owned()],
        &[("a".into(), proj_a_s.clone())],
        true,
    )
    .unwrap();
    let init = backend.initialize(json!({})).unwrap();
    assert_eq!(init["agentInfo"]["name"], "opencode");

    let list = backend.list_sessions(&proj_a_s).unwrap().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].session_id, "ses_1");
    assert_eq!(list[0].title.as_deref(), Some("Main task"));
    assert!(backend.list_sessions(&proj_b_s).is_err());

    let mut events = vec![];
    let reason = backend
        .run_prompt(
            json!({"sessionId": "ses_1", "prompt": [{"type": "text", "text": "CHILD_UPDATE ping"}]}),
            &mut |e| events.push(e),
            &mut |_| Err(crate::acp_runtime::err(SPEC)),
        )
        .unwrap();
    assert_eq!(reason, "end_turn");
    let deltas: String = events
        .into_iter()
        .filter_map(|e| match e {
            TurnStreamEvent::TextDelta(t) => Some(t),
            _ => None,
        })
        .collect();
    assert_eq!(deltas, "ok:CHILD_UPDATE ping");

    assert!(backend.control_handle().is_some());
    let page = history::page(
        backend.0.rpc().unwrap(),
        None,
        HistoryRequest {
            project_id: "a".into(),
            session_id: "ses_1".into(),
            before_seq: None,
            limit: 10,
        },
        &proj_a_s,
        || true,
    )
    .unwrap();
    assert_eq!(page.turns.len(), 2);
    assert_eq!(page.turns[0].question, "hi");
    assert_eq!(page.turns[1].answer, "ok:CHILD_UPDATE ping");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn permission_strips_allow_always_and_runner_enforces_plan_mode() {
    let dir = temp_dir("perm");
    let proj = dir.join("proj");
    fs::create_dir_all(&proj).unwrap();
    let proj_s = canonical(proj.to_str().unwrap()).unwrap();
    let store = dir.join("store.json");
    let script = fake_acp_script(&dir);
    let wrapper = dir.join("run_fake.py");
    fs::write(
        &wrapper,
        format!(
            "import os, runpy\nos.environ['FAKE_OPENCODE_STORE'] = {:?}\nrunpy.run_path({:?})\n",
            store.to_str().unwrap(),
            script.to_str().unwrap()
        ),
    )
    .unwrap();

    let mut backend = OpenCodeBackend::new(
        "python3",
        &[wrapper.to_string_lossy().into_owned()],
        &[("p".into(), proj_s.clone())],
        true,
    )
    .unwrap();
    let created = backend.create_session(json!({"cwd": proj_s})).unwrap();
    let sid = created["sessionId"].as_str().unwrap().to_owned();

    // Returning "always" must be rejected and converted to cancelled.
    let reason = backend
        .run_prompt(
            json!({"sessionId": sid, "prompt": [{"type": "text", "text": "NEED_PERM"}]}),
            &mut |_| {},
            &mut |_| Ok("always".into()),
        )
        .unwrap();
    assert_eq!(reason, "cancelled");

    // Scheduled readonly runner must call session/set_mode("plan") and reject permissions.
    let runner = runner::Runner::new(SPEC, "python3", &[wrapper.to_string_lossy().into_owned()]);
    assert_eq!(
        runner.readonly_args(),
        vec![wrapper.to_string_lossy().into_owned(), "acp".into()]
    );
    let mut out = String::new();
    let runner_direct =
        runner::Runner::new(SPEC, "python3", &[wrapper.to_string_lossy().into_owned()]);
    let res = runner_direct
        .run(&proj_s, "daily summary", &|| false, &mut |e| {
            if let TurnStreamEvent::TextDelta(t) = e {
                out.push_str(&t);
            }
        })
        .unwrap();
    assert_eq!(res, "end_turn");
    assert_eq!(out, "ok:daily summary");

    let saved: Value = serde_json::from_str(&fs::read_to_string(&store).unwrap()).unwrap();
    assert_eq!(saved["modes"][0]["modeId"], "plan");

    let _ = fs::remove_dir_all(&dir);
}
