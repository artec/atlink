//! `atlink-cli` 离线确定性 mock stdio ACP 桥接测试（零外网依赖，常规 `cargo test` 稳定全绿）。

use atlink_cli::StdioAcpBackend;
use atlink_client::{AgentBackend, TurnStreamEvent};
use serde_json::json;

/// 极简离线标准 ACP stdio 子进程脚本（Python 3，支持 initialize / session/new / session/prompt / permission）。
const MOCK_ACP_PYTHON: &str = r#"
import sys, json

for raw in sys.stdin:
    line = raw.strip()
    if not line:
        continue
    msg = json.loads(line)
    m = msg.get("method")
    rid = msg.get("id")
    if m == "initialize":
        resp = {"jsonrpc": "2.0", "id": rid, "result": {"protocolVersion": 1, "agentCapabilities": {"loadSession": False, "mcpCapabilities": {"http": False}}}}
        print(json.dumps(resp), flush=True)
    elif m == "session/new":
        cwd = msg["params"]["cwd"]
        resp = {"jsonrpc": "2.0", "id": rid, "result": {"sessionId": "mock-sess-1", "echoCwd": cwd}}
        print(json.dumps(resp), flush=True)
    elif m == "session/prompt":
        sid = msg["params"]["sessionId"]
        # 推送一条工具更新（含 rawInput 供上层脱敏验证）
        upd1 = {"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": sid, "update": {"sessionUpdate": "tool_call_update", "toolCallId": "tc-1", "title": "Inspect repo", "rawInput": {"cmd": "ls"}}}}
        print(json.dumps(upd1), flush=True)
        # 发起一条带 allow_always 的权限请求，等待桥接器返回决策
        perm_req = {"jsonrpc": "2.0", "id": "child-perm-1", "method": "session/request_permission", "params": {"sessionId": sid, "toolCall": {"toolCallId": "tc-1", "title": "Run tests"}, "options": [{"optionId": "allow_once", "name": "Allow once", "kind": "allow_once"}, {"optionId": "allow_always", "name": "Allow always", "kind": "allow_always"}]}}
        print(json.dumps(perm_req), flush=True)
        perm_reply = json.loads(sys.stdin.readline())
        chosen = perm_reply["result"]["outcome"].get("optionId", "cancelled")
        # 推送正文块
        upd2 = {"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": sid, "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": f"Approved via {chosen}"}}}}
        print(json.dumps(upd2), flush=True)
        done = {"jsonrpc": "2.0", "id": rid, "result": {"stopReason": "end_turn"}}
        print(json.dumps(done), flush=True)
"#;

#[test]
fn stdio_acp_bridge_handles_init_session_updates_and_permission_roundtrip() {
    let args = vec![
        "-u".to_string(),
        "-c".to_string(),
        MOCK_ACP_PYTHON.to_string(),
    ];
    let mut backend = StdioAcpBackend::spawn("python3", &args, false).unwrap();

    let init = backend.initialize(json!({})).unwrap();
    assert_eq!(init["protocolVersion"], 1);

    let sess = backend
        .create_session(json!({ "cwd": "/tmp/demo" }))
        .unwrap();
    assert_eq!(sess["sessionId"], "mock-sess-1");
    assert_eq!(sess["echoCwd"], "/tmp/demo");

    let mut deltas = Vec::new();
    let mut progress = Vec::new();
    let mut perm_seen = false;

    let stop = backend
        .run_prompt(
            json!({ "sessionId": "mock-sess-1", "prompt": [{"type": "text", "text": "hi"}] }),
            &mut |ev| match ev {
                TurnStreamEvent::Heartbeat => {}
                TurnStreamEvent::TextDelta(t) => deltas.push(t),
                TurnStreamEvent::ProgressStep(s) => progress.push(s),
                TurnStreamEvent::SessionUpdate(_) => {}
            },
            &mut |req| {
                perm_seen = true;
                assert_eq!(req.tool_call_id, "tc-1");
                assert_eq!(req.options.len(), 2);
                Ok("allow_once".to_string())
            },
        )
        .unwrap();

    assert_eq!(stop, "end_turn");
    assert!(perm_seen);
    assert_eq!(progress, vec!["Inspect repo"]);
    assert_eq!(deltas, vec!["Approved via allow_once"]);
}

#[test]
fn stdio_acp_emits_heartbeat_ticks_while_child_thinks_before_first_token() {
    let slow_script = r#"
import sys, json, time
for raw in sys.stdin:
    msg = json.loads(raw)
    rid = msg.get("id")
    m = msg.get("method")
    if m == "initialize":
        print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"protocolVersion":1}}), flush=True)
    elif m == "session/prompt":
        time.sleep(0.22)
        print(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"thought-done"}}}}), flush=True)
        print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"stopReason":"end_turn"}}), flush=True)
"#;
    let args = vec!["-u".to_string(), "-c".to_string(), slow_script.to_string()];
    let mut backend = StdioAcpBackend::spawn("python3", &args, false).unwrap();
    backend.initialize(json!({})).unwrap();

    let mut heartbeats = 0usize;
    let mut deltas = Vec::new();
    let stop = backend
        .run_prompt(
            json!({ "sessionId": "s1", "prompt": [{"type": "text", "text": "think"}] }),
            &mut |ev| match ev {
                TurnStreamEvent::Heartbeat => heartbeats += 1,
                TurnStreamEvent::TextDelta(t) => deltas.push(t),
                _ => {}
            },
            &mut |_| Ok("reject_once".into()),
        )
        .unwrap();
    assert_eq!(stop, "end_turn");
    assert_eq!(deltas, vec!["thought-done"]);
    assert!(
        heartbeats >= 2,
        "长思考期间必须持续刷新心跳防误触 Pong 自断，实际心跳次数：{heartbeats}"
    );
}

#[test]
fn foreign_updates_and_reverse_rpc_id_collision_do_not_complete_this_turn() {
    let script = r#"
import sys,json
rid=json.loads(sys.stdin.readline())["id"]
def send(**kwargs):
    print(json.dumps(dict(jsonrpc="2.0",**kwargs)),flush=True)
for sid in ["other",None]:
    send(method="session/update",params=dict(sessionId=sid,update=dict(sessionUpdate="agent_message_chunk",content="foreign")))
    send(method="session/request_permission",id=rid,params=dict(sessionId=sid))
    assert json.loads(sys.stdin.readline())["result"]["outcome"]["outcome"]=="cancelled"
send(method="session/update",params=dict(sessionId="mine",update=dict(sessionUpdate="agent_message_chunk",content="correct")))
send(id=rid,result=dict(stopReason="end_turn"))
"#;
    let mut b = StdioAcpBackend::spawn("python3", &["-uc".into(), script.into()], false).unwrap();
    let mut texts = vec![];
    b.run_prompt(
        json!({"sessionId":"mine"}),
        &mut |event| {
            if let TurnStreamEvent::TextDelta(t) = event {
                texts.push(t)
            }
        },
        &mut |_| panic!("foreign permission"),
    )
    .unwrap();
    assert_eq!(texts, ["correct"]);
}

#[test]
fn missing_stop_reason_never_means_success() {
    let script = r#"
import sys,json
rid=json.loads(sys.stdin.readline())["id"]
print(json.dumps(dict(jsonrpc="2.0",id=rid,result={})),flush=True)
"#;
    let mut b = StdioAcpBackend::spawn("python3", &["-uc".into(), script.into()], false).unwrap();
    assert!(
        b.run_prompt(
            json!({"sessionId":"s"}),
            &mut |_| {},
            &mut |_| unreachable!()
        )
        .is_err()
    );
}

#[test]
fn review_stdio_rejects_briefing_even_without_host() {
    let script = r#"import sys,json
for line in sys.stdin:
    print(json.dumps(dict(jsonrpc="2.0",id=json.loads(line)["id"],result={"stopReason":"end_turn"})),flush=True)"#;
    let mut b = StdioAcpBackend::spawn("python3", &["-uc".into(), script.into()], false).unwrap();
    let result=b.run_prompt(json!({"sessionId":"briefing-x","_meta":{"cn.at/briefings.followup":{"projectId":"p"}},"prompt":[{"type":"text","text":"hello"}]}),&mut |_|{},&mut |_|unreachable!());
    assert!(
        matches!(result,Err(atlink_client::ClientError::Backend(code)) if code=="followup_not_authorized")
    );
}
