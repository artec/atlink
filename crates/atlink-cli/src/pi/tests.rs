use super::*;
use crate::agent_jobs::JobRunner;
use std::fs;
use std::path::PathBuf;

fn fake_pi_script(dir: &Path) -> PathBuf {
    let script = dir.join("fake_pi.py");
    let body = r#"import json, os, sys

agent_dir = os.environ["PI_CODING_AGENT_DIR"]
log_path = os.environ["FAKE_PI_LOG"]
cwd = os.getcwd()

def encode_cwd(p):
    trimmed = p.lstrip("/\\")
    return "--" + trimmed.replace("/", "-").replace("\\", "-").replace(":", "-") + "--"

sess_dir = os.path.join(agent_dir, "sessions", encode_cwd(cwd))
os.makedirs(sess_dir, exist_ok=True)

with open(log_path, "a", encoding="utf-8") as f:
    f.write(json.dumps({"argv": sys.argv[1:], "offline": os.environ.get("PI_OFFLINE")}) + "\n")

state = {"sessionId": "init-sess", "sessionFile": os.path.join(sess_dir, "2026-12-21_init-sess.jsonl")}
counter = 0

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

def append_entry(path, obj):
    with open(path, "a", encoding="utf-8") as f:
        f.write(json.dumps(obj) + "\n")

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    req_id = msg.get("id")
    cmd = msg.get("type")
    if cmd == "get_state":
        send({"id": req_id, "type": "response", "command": "get_state", "success": True, "data": {
            "sessionId": state["sessionId"],
            "sessionFile": state["sessionFile"],
            "isStreaming": False
        }})
    elif cmd == "new_session":
        counter += 1
        sid = f"pi-sess-{counter}"
        sfile = os.path.join(sess_dir, f"2026-12-21_{sid}.jsonl")
        state = {"sessionId": sid, "sessionFile": sfile}
        with open(sfile, "w", encoding="utf-8") as f:
            f.write(json.dumps({"type": "session", "version": 3, "id": sid, "timestamp": "2026-12-21T10:00:00Z", "cwd": cwd}) + "\n")
        send({"id": req_id, "type": "response", "command": "new_session", "success": True, "data": {"cancelled": False}})
    elif cmd == "switch_session":
        path = msg["sessionPath"]
        with open(path, "r", encoding="utf-8") as f:
            header = json.loads(f.readline())
        state = {"sessionId": header["id"], "sessionFile": path}
        send({"id": req_id, "type": "response", "command": "switch_session", "success": True, "data": {"cancelled": False}})
    elif cmd == "prompt":
        text = msg["message"]
        send({"id": req_id, "type": "response", "command": "prompt", "success": True, "data": {"disposition": "started"}})
        if "UI_DIALOG" in text:
            send({"type": "extension_ui_request", "id": "ui-1", "method": "confirm", "title": "Confirm?"})
            ui_reply = json.loads(sys.stdin.readline())
            assert ui_reply["cancelled"] is True
        send({"type": "tool_execution_start", "toolCallId": "tc-1", "toolName": "read"})
        send({"type": "tool_execution_end", "toolCallId": "tc-1", "toolName": "read", "isError": False})
        answer = f"pi:{text}"
        send({"type": "message_update", "assistantMessageEvent": {"type": "text_delta", "delta": answer}})
        send({"type": "message_end", "message": {"role": "assistant", "stopReason": "stop", "content": [{"type": "text", "text": answer}]}})
        if "--no-session" not in sys.argv:
            append_entry(state["sessionFile"], {"type": "message", "id": "u1", "parentId": None, "timestamp": "2026-12-21T10:01:00Z", "message": {"role": "user", "content": text, "timestamp": 1700000001000}})
            append_entry(state["sessionFile"], {"type": "message", "id": "a1", "parentId": "u1", "timestamp": "2026-12-21T10:01:05Z", "message": {"role": "assistant", "content": [{"type": "text", "text": answer}], "timestamp": 1700000005000}})
        send({"type": "agent_end", "messages": []})
    elif cmd == "abort":
        send({"id": req_id, "type": "response", "command": "abort", "success": True})
"#;
    fs::write(&script, body).unwrap();
    script
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "atlink-pi-{tag}-{}",
        atlink_client::generate_random_hex_id(6).unwrap()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn encode_cwd_matches_pi_session_directory_format() {
    assert_eq!(
        history::encode_cwd("/Users/deng/project"),
        "--Users-deng-project--"
    );
    assert_eq!(
        history::encode_cwd(r"C:\Users\deng\project"),
        "--C--Users-deng-project--"
    );
}

#[test]
fn scans_disk_tree_history_and_streams_rpc_prompts() {
    let (dir, proj_s, agent_dir, log_path, wrapper) = setup_flow();
    let mut backend = PiBackend::new(
        "python3",
        &[wrapper.to_string_lossy().into_owned()],
        &[("p".into(), proj_s.clone())],
        true,
    )
    .unwrap()
    .with_agent_dir(agent_dir.clone());

    let init = backend.initialize(json!({})).unwrap();
    assert_eq!(init["agentInfo"]["name"], "pi");

    let list = backend.list_sessions(&proj_s).unwrap().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].session_id, "existing-1");
    assert_eq!(list[0].title.as_deref(), Some("Tree Session"));
    assert_eq!(list[0].turns, 2);

    // History follows active branch (skips dead sibling branch).
    assert!(backend.control_handle().is_some());
    let page = history::read_disk_history(
        &agent_dir,
        &proj_s,
        None,
        HistoryRequest {
            project_id: "p".into(),
            session_id: "existing-1".into(),
            before_seq: None,
            limit: 10,
        },
    )
    .unwrap();
    assert_eq!(page.turns.len(), 2);
    assert_eq!(page.turns[0].question, "first q");
    assert_eq!(page.turns[1].question, "second q");

    // Create a new session and run a prompt with an extension_ui_request dialog.
    let created = backend
        .create_session(json!({"cwd": proj_s, "_meta": {"cn.at/forceNewSession": true}}))
        .unwrap();
    let sid = created["sessionId"].as_str().unwrap().to_owned();
    assert_eq!(sid, "pi-sess-1");

    let mut text = String::new();
    let mut saw_tool = false;
    let reason = backend
        .run_prompt(
            json!({"sessionId": sid, "prompt": [{"type": "text", "text": "UI_DIALOG hello"}]}),
            &mut |e| match e {
                TurnStreamEvent::TextDelta(t) => text.push_str(&t),
                TurnStreamEvent::SessionUpdate(u)
                    if u["update"]["sessionUpdate"] == "tool_call" =>
                {
                    assert_eq!(u["sessionId"], sid);
                    saw_tool = true
                }
                _ => {}
            },
            &mut |_| Err(error()),
        )
        .unwrap();
    assert_eq!(reason, "end_turn");
    assert_eq!(text, "pi:UI_DIALOG hello");
    assert!(saw_tool);

    assert_readonly_job(&wrapper, &proj_s, &log_path);
    let _ = fs::remove_dir_all(&dir);
}

fn setup_flow() -> (PathBuf, String, PathBuf, PathBuf, PathBuf) {
    let dir = temp_dir("flow");
    let proj = dir.join("proj");
    let agent_dir = dir.join("pi-agent");
    fs::create_dir_all(&proj).unwrap();
    let proj_s = canonical(proj.to_str().unwrap()).unwrap();
    let sess_dir = agent_dir
        .join("sessions")
        .join(history::encode_cwd(&proj_s));
    fs::create_dir_all(&sess_dir).unwrap();

    // Pre-populate a v3 tree session with an abandoned branch and an active branch.
    let existing = sess_dir.join("2026-12-20_existing-1.jsonl");
    let lines = [
        json!({"type": "session", "version": 3, "id": "existing-1", "timestamp": "2026-12-20T08:00:00Z", "cwd": proj_s}),
        json!({"type": "session_info", "id": "i1", "parentId": null, "timestamp": "2026-12-20T08:00:01Z", "name": "Tree Session"}),
        json!({"type": "message", "id": "m1", "parentId": "i1", "timestamp": "2026-12-20T08:01:00Z", "message": {"role": "user", "content": "first q", "timestamp": 1000}}),
        json!({"type": "message", "id": "m2", "parentId": "m1", "timestamp": "2026-12-20T08:01:05Z", "message": {"role": "assistant", "content": [{"type": "text", "text": "first a"}], "timestamp": 2000}}),
        // Abandoned sibling branch off m2:
        json!({"type": "message", "id": "m_dead", "parentId": "m2", "timestamp": "2026-12-20T08:02:00Z", "message": {"role": "user", "content": "dead q", "timestamp": 2500}}),
        // Active branch continuing from m2:
        json!({"type": "message", "id": "m3", "parentId": "m2", "timestamp": "2026-12-20T08:03:00Z", "message": {"role": "user", "content": "second q", "timestamp": 3000}}),
        json!({"type": "message", "id": "m4", "parentId": "m3", "timestamp": "2026-12-20T08:03:05Z", "message": {"role": "assistant", "content": [{"type": "text", "text": "second a"}], "timestamp": 4000}}),
    ];
    fs::write(
        &existing,
        lines
            .iter()
            .map(|v| v.to_string())
            .collect::<Vec<_>>()
            .join("\n")
            + "\n",
    )
    .unwrap();

    let log_path = dir.join("log.jsonl");
    let script = fake_pi_script(&dir);
    let wrapper = dir.join("run_pi.py");
    fs::write(
        &wrapper,
        format!(
            "import os, runpy\nos.environ['PI_CODING_AGENT_DIR'] = {:?}\nos.environ['FAKE_PI_LOG'] = {:?}\nrunpy.run_path({:?})\n",
            agent_dir.to_str().unwrap(),
            log_path.to_str().unwrap(),
            script.to_str().unwrap()
        ),
    )
    .unwrap();

    (dir, proj_s, agent_dir, log_path, wrapper)
}

fn assert_readonly_job(wrapper: &std::path::Path, proj_s: &str, log_path: &std::path::Path) {
    // Scheduled readonly runner enforces --no-session, read-only tools allowlist, --no-extensions, PI_OFFLINE=1.
    let job_runner = runner::Runner::new("python3", &[wrapper.to_string_lossy().into_owned()]);
    let ro_args = job_runner.readonly_args();
    assert!(ro_args.contains(&"--no-session".to_string()));
    assert!(ro_args.contains(&"--no-extensions".to_string()));
    assert!(
        ro_args
            .windows(2)
            .any(|w| w == ["--tools", "read,grep,find,ls"])
    );
    let mut job_out = String::new();
    let job_res = job_runner
        .run(proj_s, "check repo", &|| false, &mut |e| {
            if let TurnStreamEvent::TextDelta(t) = e {
                job_out.push_str(&t);
            }
        })
        .unwrap();
    assert_eq!(job_res, "end_turn");
    assert_eq!(job_out, "pi:check repo");

    let log_text = fs::read_to_string(log_path).unwrap();
    let last_log: Value = serde_json::from_str(log_text.lines().last().unwrap()).unwrap();
    assert_eq!(last_log["offline"], "1");
}

#[test]
fn readonly_drops_session_and_extension_overrides() {
    let args = [
        "--tools=write",
        "--extension",
        "unsafe.js",
        "--session=prior",
        "--settings=x",
    ];
    let runner = runner::Runner::new("pi", &args.map(String::from));
    assert_eq!(
        runner.readonly_args(),
        [
            "--mode",
            "rpc",
            "--no-session",
            "--tools",
            "read,grep,find,ls",
            "--no-extensions"
        ]
    );
}
