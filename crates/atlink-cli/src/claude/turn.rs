//! 一轮一个进程。只允许本轮匹配的最终结果进入持久消息。
use super::*;
use atlink_client::BackendPermissionRequest;
use atlink_core::{PermissionOption, PermissionOptionKind};
use std::{
    io::{BufRead, BufReader, Read, Write},
    process::{Child, Command, Stdio},
    sync::mpsc,
    time::{Duration, Instant},
};

pub(super) fn input(p: &Value) -> Result<Value> {
    let blocks = p["prompt"].as_array().ok_or_else(error)?;
    let mut out = vec![];
    for b in blocks {
        out.push(match b["type"].as_str(){
 Some("text")=>json!({"type":"text","text":field(b,"text")?}),
 Some("image")=>json!({"type":"image","source":{"type":"base64","media_type":field(b,"mimeType")?,"data":field(b,"data")?}}),
 _=>return Err(error())
 })
    }
    Ok(Value::Array(out))
}
pub(super) struct Runner(pub String);
impl agent_jobs::JobRunner for Runner {
    fn run(
        &self,
        cwd: &str,
        text: &str,
        stop: &dyn Fn() -> bool,
        emit: &mut dyn FnMut(TurnStreamEvent),
    ) -> Result<String> {
        let sid = uuid()?;
        Request {
            cwd,
            id: &sid,
            first: true,
            readonly: true,
            options: Selection::default(),
            uid: uuid()?,
            content: json!([{"type":"text","text":text}]),
        }
        .run(&self.0, stop, emit, &mut |_| Ok("decline".into()))
    }
}
struct Process(Child);
impl Drop for Process {
    fn drop(&mut self) {
        self.0.stdin.take();
        for _ in 0..10 {
            if matches!(self.0.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20))
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
impl Process {
    fn send(&mut self, v: Value) -> Result<()> {
        let w = self.0.stdin.as_mut().ok_or_else(error)?;
        serde_json::to_writer(&mut *w, &v)?;
        w.write_all(b"\n")?;
        w.flush()?;
        Ok(())
    }
    fn listen(&mut self) -> Result<mpsc::Receiver<Value>> {
        let mut r = BufReader::new(self.0.stdout.take().ok_or_else(error)?);
        let (tx, rx) = mpsc::sync_channel(16);
        std::thread::spawn(move || {
            let mut buf = vec![];
            loop {
                buf.clear();
                if r.by_ref()
                    .take(16 * 1024 * 1024)
                    .read_until(b'\n', &mut buf)
                    .is_err()
                    || !buf.ends_with(b"\n")
                {
                    break;
                }
                let Ok(v) = serde_json::from_slice(&buf) else {
                    break;
                };
                if tx.send(v).is_err() {
                    break;
                }
            }
        });
        Ok(rx)
    }
}
pub(super) struct Request<'a> {
    pub cwd: &'a str,
    pub id: &'a str,
    pub first: bool,
    pub readonly: bool,
    pub options: Selection,
    pub uid: String,
    pub content: Value,
}
impl Request<'_> {
    fn command(&self, program: &str) -> Command {
        let mut cmd = Command::new(program);
        cmd.current_dir(self.cwd)
            .env_remove("CLAUDECODE")
            .env_remove("CLAUDE_CODE_SESSION_ID")
            .args([
                "-p",
                "--verbose",
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
                "--include-partial-messages",
                "--permission-prompt-tool",
                "stdio",
                if self.first {
                    "--session-id"
                } else {
                    "--resume"
                },
                self.id,
            ]);
        if self.readonly {
            cmd.args([
                "--disable-slash-commands",
                "--no-session-persistence",
                "--permission-mode",
                "dontAsk",
                "--strict-mcp-config",
                "--tools",
                "Read,Glob,Grep",
                "--setting-sources",
                "user",
                "--settings",
                r#"{"disableAllHooks":true}"#,
            ]);
        } else {
            self.options.claude(&mut cmd);
        }
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd
    }
    fn decision(
        &self,
        r: &Value,
        stop: &dyn Fn() -> bool,
        permission: PermissionRequester<'_>,
    ) -> Value {
        if !self.readonly && !stop() && approve(r, self.id, permission).unwrap_or(false) && !stop()
        {
            json!({"behavior":"allow","updatedInput":r["input"]})
        } else {
            json!({"behavior":"deny","message":atlink_client::take_rejection_reason().unwrap_or_else(||"Not approved".into())})
        }
    }
    fn answer<'a>(&self, v: &'a Value) -> Result<&'a str> {
        let text = field(v, "result")?;
        if v["session_id"] != self.id
            || v["subtype"] != "success"
            || v["is_error"] != false
            || !v["parent_tool_use_id"].is_null()
            || !completed(v)
            || text.trim().is_empty()
        {
            return Err(error());
        }
        Ok(text)
    }
    pub fn run(
        &self,
        program: &str,
        stop: &dyn Fn() -> bool,
        emit: &mut dyn FnMut(TurnStreamEvent),
        mut permission: PermissionRequester<'_>,
    ) -> Result<String> {
        if stop() {
            return Ok("cancelled".into());
        }
        let mut child = Process(self.command(program).spawn()?);
        let mut diagnostic = crate::acp_runtime::process::Diagnostic::watch(&mut child.0);
        let rx = child.listen()?;
        child.send(json!({"type":"user","uuid":self.uid,"session_id":self.id,"message":{"role":"user","content":self.content}}))?;
        let start = Instant::now();
        let mut heartbeat = start;
        let mut last = start;
        let mut seen = std::collections::HashSet::new();
        loop {
            if stop() {
                return Ok("cancelled".into());
            }
            if (self.readonly && start.elapsed() >= Duration::from_secs(300))
                || last.elapsed() > Duration::from_secs(900)
            {
                return Err(ClientError::Backend("turn_timeout".into()));
            }
            if heartbeat.elapsed() >= Duration::from_secs(1) {
                emit(TurnStreamEvent::Heartbeat);
                heartbeat = Instant::now()
            }
            let v = match rx.recv_timeout(Duration::from_millis(120)) {
                Ok(v) => v,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                _ => return Err(diagnostic.failed()),
            };
            if stop() {
                return Ok("cancelled".into());
            }
            last = Instant::now();
            if v["session_id"]
                .as_str()
                .is_some_and(|s| !s.is_empty() && s != self.id)
            {
                if foreign_hook_preamble(&v) {
                    continue;
                }
                return Err(error());
            }
            match v["type"].as_str() {
                Some("control_request") => {
                    let rid = field(&v, "request_id")?;
                    if !seen.insert(rid.to_owned()) || seen.len() > 256 {
                        return Err(error());
                    }
                    let decision = self.decision(&v["request"], stop, &mut permission);
                    child.send(json!({"type":"control_response","response":{"subtype":"success","request_id":rid,"response":decision}}))?;
                }
                Some("stream_event" | "user") if !self.readonly => stream_event(self.id, &v, emit),
                Some("result") => {
                    if v["is_error"] == true {
                        return Err(crate::acp_runtime::process::message_error(&v["result"]));
                    }
                    let answer = self.answer(&v)?;
                    if stop() {
                        return Ok("cancelled".into());
                    }
                    emit(TurnStreamEvent::TextDelta(answer.to_owned()));
                    return Ok("end_turn".into());
                }
                _ => {}
            }
        }
    }
}
fn stream_event(session: &str, v: &Value, emit: &mut dyn FnMut(TurnStreamEvent)) {
    if !v["parent_tool_use_id"].is_null() || v["session_id"] != session {
        return;
    }
    let event = &v["event"];
    let delta = &event["delta"];
    let block = &event["content_block"];
    let mut send = |data: Value| {
        emit(TurnStreamEvent::SessionUpdate(
            json!({"sessionId":session,"update":data}),
        ))
    };
    match delta["type"].as_str() {
        Some("text_delta") => send(
            json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":delta["text"]}}),
        ),
        Some("thinking_delta") if delta["thinking"].is_string() => send(
            json!({"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":delta["thinking"]}}),
        ),
        _ => {}
    }
    if block["type"] == "tool_use" {
        send(
            json!({"sessionUpdate":"tool_call","toolCallId":block["id"],"title":block["name"],"status":"in_progress"}),
        )
    }
    if v["type"] == "user" {
        for result in v["message"]["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|r| r["type"] == "tool_result")
        {
            send(
                json!({"sessionUpdate":"tool_call_update","toolCallId":result["tool_use_id"],"status":if result["is_error"]==true{"failed"}else{"completed"}}),
            )
        }
    }
}

fn approve(r: &Value, id: &str, permission: PermissionRequester<'_>) -> Result<bool> {
    if r["subtype"] != "can_use_tool" {
        return Ok(false);
    }
    let tool = field(r, "tool_name")?;
    let key = match tool {
        "Bash" => "command",
        "Edit" | "Write" | "Read" => "file_path",
        _ => return Ok(false),
    };
    let summary = field(&r["input"], key)?;
    if summary.len() > 1000 || summary.chars().any(char::is_control) {
        return Ok(false);
    }
    let choice = permission(BackendPermissionRequest {
        perm_request_id: None,
        session_id: id.into(),
        tool_call_id: field(r, "tool_use_id")?.into(),
        summary_text: format!("{tool} · {summary}"),
        ttl_ms: 180000,
        raw_input: Some(crate::acp_runtime::events::preview_input(&r["input"])),
        options: vec![
            PermissionOption {
                option_id: "accept".into(),
                name: "仅允许一次".into(),
                kind: PermissionOptionKind::AllowOnce,
            },
            PermissionOption {
                option_id: "decline".into(),
                name: "拒绝".into(),
                kind: PermissionOptionKind::RejectOnce,
            },
        ],
    })?;
    Ok(choice == "accept")
}

fn foreign_hook_preamble(v: &Value) -> bool {
    v["type"] == "system"
        && matches!(
            v["subtype"].as_str(),
            Some("hook_started") | Some("hook_response")
        )
}

#[test]
fn foreign_system_events_only_allow_hook_preamble() {
    assert!(foreign_hook_preamble(
        &json!({"type":"system","subtype":"hook_started"})
    ));
    assert!(foreign_hook_preamble(
        &json!({"type":"system","subtype":"hook_response"})
    ));
    assert!(!foreign_hook_preamble(
        &json!({"type":"system","subtype":"status"})
    ));
    assert!(!foreign_hook_preamble(&json!({"type":"assistant"})));
}

#[test]
fn permission_is_once_and_unknown_tools_fail_closed() {
    let mut req = json!({"subtype":"can_use_tool","tool_name":"Bash","tool_use_id":"x","input":{"command":"git status"}});
    assert!(
        approve(&req, "session", &mut |r| {
            assert_eq!(r.session_id, "session");
            assert!(r.options.iter().all(|v| matches!(
                v.kind,
                PermissionOptionKind::AllowOnce | PermissionOptionKind::RejectOnce
            )));
            Ok("accept".into())
        })
        .unwrap()
    );
    assert!(!approve(&req, "session", &mut |_| Ok("decline".into())).unwrap());
    req["tool_name"] = json!("unknown");
    assert!(!approve(&req, "session", &mut |_| panic!()).unwrap());
    let p =
        input(&json!({"prompt":[{"type":"image","mimeType":"image/png","data":"YWJj"}]})).unwrap();
    assert_eq!(
        p[0]["source"],
        json!({"type":"base64","media_type":"image/png","data":"YWJj"})
    );
}
#[cfg(unix)]
#[test]
fn fake_cli_approval_stream_and_final_are_isolated() {
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(uuid().unwrap());
    std::fs::create_dir(&dir).unwrap();
    let program = dir.join("cli");
    std::fs::write(&program,r#"#!/usr/bin/env python3
import sys,json
p=json.loads(sys.stdin.readline())
sid=p["session_id"]
assert sys.argv[sys.argv.index("--resume")+1]==sid
def send(**x): print(json.dumps(x),flush=True)
send(type="system",subtype="hook_started",session_id="hook-other")
send(type="system",subtype="hook_response",session_id="hook-other")
send(type="control_request",request_id="a",request={"subtype":"can_use_tool","tool_name":"Write","input":{"file_path":"note.md"},"tool_use_id":"t"})
r=json.loads(sys.stdin.readline())["response"]
assert r["request_id"]=="a" and r["response"]=={"behavior":"allow","updatedInput":{"file_path":"note.md"}}
send(type="stream_event",session_id=sid,parent_tool_use_id="child",event={"delta":{"type":"text_delta","text":"private"}})
send(type="stream_event",session_id=sid,event={"delta":{"type":"thinking_delta","text":"private"}})
send(type="stream_event",session_id=sid,event={"delta":{"type":"text_delta","text":"answer"}})
target=p["message"]["content"][0]["text"]
send(type="result",session_id="other" if target=="other" else sid,subtype="success",is_error=False,stop_reason={"limit":"max_tokens","missing":None}.get(target,"end_turn"),result="answer")
"#).unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
    for target in ["id", "other", "limit", "missing"] {
        let mut finals = vec![];
        let mut chunks = 0;
        let result = Request {
            cwd: dir.to_str().unwrap(),
            id: "id",
            first: false,
            readonly: false,
            options: Selection::default(),
            uid: uuid().unwrap(),
            content: json!([{"type":"text","text":target}]),
        }
        .run(
            program.to_str().unwrap(),
            &|| false,
            &mut |e| match e {
                TurnStreamEvent::TextDelta(t) => finals.push(t),
                TurnStreamEvent::SessionUpdate(v) => {
                    assert!(!v.to_string().contains("private"));
                    chunks += 1
                }
                _ => {}
            },
            &mut |_| Ok("accept".into()),
        );
        assert_eq!(result.is_ok(), target == "id");
        assert_eq!(finals.len(), usize::from(target == "id"));
        assert_eq!(chunks, 1)
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn approval_is_revoked_on_cancel_and_disabled_for_jobs() {
    let mut req = Request {
        cwd: "p",
        id: "s",
        first: false,
        readonly: false,
        options: Selection::default(),
        uid: "u".into(),
        content: json!([]),
    };
    let tool = json!({"subtype":"can_use_tool","tool_name":"Bash","tool_use_id":"x","input":{"command":"git status"}});
    let stop = std::cell::Cell::new(false);
    let result = req.decision(&tool, &|| stop.get(), &mut |_| {
        stop.set(true);
        Ok("accept".into())
    });
    assert_eq!(result["behavior"], "deny");
    req.readonly = true;
    assert_eq!(
        req.decision(&tool, &|| false, &mut |_| panic!())["behavior"],
        "deny"
    );
}
