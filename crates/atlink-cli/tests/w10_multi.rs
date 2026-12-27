//! W10 多实例监督：三个模拟实例隔离、独立重连、禁止全局误停与接管。

use atlink_client::{
    BoundIdentity, InstanceEnablement, LocalLedger, instance_dir, instance_may_accept_work,
};
use atlink_core::{
    Ed25519KeyPair, JsonRpcFrame, JsonRpcId, RedactedSecret,
    wire::{ClientConfig, EndpointDiscoveryResponse, METHOD_LIFECYCLE_READY},
};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use serde_json::json;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use tungstenite::Message;
use tungstenite::handshake::server::{Request as WsReq, Response as WsResp};

const MOCK_ACP_OK: &str = r#"
import sys, json
for raw in sys.stdin:
    line = raw.strip()
    if not line:
        continue
    msg = json.loads(line)
    m = msg.get("method")
    rid = msg.get("id")
    if m == "initialize":
        print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"protocolVersion":1,"agentCapabilities":{"loadSession":False}}}), flush=True)
    elif m == "session/new":
        print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"sessionId":"mock-sess-1"}}), flush=True)
"#;

const MOCK_ACP_HUNG: &str = r#"
import time
time.sleep(3600)
"#;

#[derive(Default)]
struct TokenStats {
    discoveries: u64,
    readies: u64,
    lease: u64,
}

struct HubState {
    tokens: Mutex<HashMap<String, TokenStats>>,
    drop_ws: AtomicBool,
    next_lease: AtomicU64,
}

struct MockHub {
    url: String,
    stop: Arc<AtomicBool>,
    state: Arc<HubState>,
}

impl MockHub {
    fn start() -> Self {
        let http = TcpListener::bind("127.0.0.1:0").unwrap();
        let ws = TcpListener::bind("127.0.0.1:0").unwrap();
        http.set_nonblocking(true).unwrap();
        ws.set_nonblocking(true).unwrap();
        let http_addr = http.local_addr().unwrap();
        let ws_addr = ws.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let state = Arc::new(HubState {
            tokens: Mutex::new(HashMap::new()),
            drop_ws: AtomicBool::new(false),
            next_lease: AtomicU64::new(1),
        });
        spawn_http(http, ws_addr, Arc::clone(&stop), Arc::clone(&state));
        spawn_ws(ws, Arc::clone(&stop), Arc::clone(&state));
        Self {
            url: format!("http://{http_addr}"),
            stop,
            state,
        }
    }

    fn stats(&self, token: &str) -> TokenStats {
        let guard = self.state.tokens.lock().unwrap();
        let item = guard.get(token);
        TokenStats {
            discoveries: item.map(|s| s.discoveries).unwrap_or(0),
            readies: item.map(|s| s.readies).unwrap_or(0),
            lease: item.map(|s| s.lease).unwrap_or(0),
        }
    }

    fn drop_connections(&self) {
        self.state.drop_ws.store(true, Ordering::Release);
        thread::sleep(Duration::from_millis(400));
        self.state.drop_ws.store(false, Ordering::Release);
    }
}

impl Drop for MockHub {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

fn spawn_http(
    listener: TcpListener,
    ws_addr: std::net::SocketAddr,
    stop: Arc<AtomicBool>,
    state: Arc<HubState>,
) {
    thread::spawn(move || {
        while !stop.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((stream, _)) => {
                    let _ = handle_discovery(stream, ws_addr, &state);
                }
                Err(_) => thread::sleep(Duration::from_millis(10)),
            }
        }
    });
}

fn handle_discovery(
    mut stream: TcpStream,
    ws_addr: std::net::SocketAddr,
    state: &HubState,
) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut first = String::new();
    reader.read_line(&mut first)?;
    let mut content_len = 0usize;
    let mut token = String::new();
    loop {
        let mut line = String::new();
        reader.read_line(&mut line)?;
        if line == "\r\n" || line.is_empty() {
            break;
        }
        let lower = line.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("content-length:") {
            content_len = rest.trim().parse().unwrap_or(0);
        }
        if let Some(rest) = lower.strip_prefix("authorization: bearer ") {
            token = rest.trim().to_string();
        }
    }
    let mut body = vec![0u8; content_len];
    if content_len > 0 {
        reader.read_exact(&mut body)?;
    }
    let lease = state.next_lease.fetch_add(1, Ordering::AcqRel);
    {
        let mut guard = state.tokens.lock().unwrap();
        let entry = guard.entry(token).or_default();
        entry.discoveries = entry.discoveries.saturating_add(1);
        entry.lease = lease;
    }
    let resp = EndpointDiscoveryResponse {
        ws_url: format!("ws://{ws_addr}/link/v0/ws"),
        connect_ticket: RedactedSecret::new("ticket-w10"),
        candidate_lease_epoch: lease,
        client_config: ClientConfig::default(),
    };
    let payload = serde_json::to_vec(&resp).unwrap();
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        payload.len()
    )?;
    stream.write_all(&payload)?;
    Ok(())
}

fn spawn_ws(listener: TcpListener, stop: Arc<AtomicBool>, state: Arc<HubState>) {
    thread::spawn(move || {
        while !stop.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((stream, _)) => {
                    let stop = Arc::clone(&stop);
                    let state = Arc::clone(&state);
                    thread::spawn(move || {
                        let _ = serve_ws(stream, stop, state);
                    });
                }
                Err(_) => thread::sleep(Duration::from_millis(10)),
            }
        }
    });
}

fn serve_ws(stream: TcpStream, stop: Arc<AtomicBool>, state: Arc<HubState>) -> Result<(), String> {
    stream.set_nonblocking(false).ok();
    let lease = state.next_lease.fetch_add(1, Ordering::AcqRel);
    let mut ws = tungstenite::accept_hdr(stream, |_req: &WsReq, mut resp: WsResp| {
        resp.headers_mut()
            .insert("x-atlink-lease-epoch", lease.to_string().parse().unwrap());
        Ok(resp)
    })
    .map_err(|e| e.to_string())?;
    ws.get_mut()
        .set_read_timeout(Some(Duration::from_millis(200)))
        .ok();
    let init = JsonRpcFrame::request(
        JsonRpcId::Number(1),
        "initialize",
        json!({"clientCapabilities":{"_meta":{"cn.at/delivery.finalized":true,"cn.at/frame.chunk":true}}}),
    );
    ws.send(Message::Text(serde_json::to_string(&init).unwrap().into()))
        .map_err(|e| e.to_string())?;
    let _ = ws.read();
    while !stop.load(Ordering::Acquire) && !state.drop_ws.load(Ordering::Acquire) {
        match ws.read() {
            Ok(Message::Text(text)) => {
                if let Ok(frame) = serde_json::from_str::<JsonRpcFrame>(&text)
                    && frame.method.as_deref() == Some(METHOD_LIFECYCLE_READY)
                {
                    let mut guard = state.tokens.lock().unwrap();
                    let entry = guard.entry("tok-ok".into()).or_default();
                    entry.readies = entry.readies.saturating_add(1);
                }
            }
            Ok(Message::Close(_)) => break,
            Err(err) if is_timeout(&err) => {}
            Err(_) => break,
            _ => {}
        }
    }
    let _ = ws.close(None);
    Ok(())
}

fn is_timeout(err: &tungstenite::Error) -> bool {
    match err {
        tungstenite::Error::Io(io) => {
            io.kind() == std::io::ErrorKind::WouldBlock || io.kind() == std::io::ErrorKind::TimedOut
        }
        _ => false,
    }
}

fn bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_atlink"))
}

fn short_root(tag: &str) -> PathBuf {
    let root = PathBuf::from(format!(
        "/tmp/atlw10-{}-{}-{}",
        std::process::id(),
        tag,
        atlink_client::generate_random_hex_id(3).unwrap()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("home")).unwrap();
    root
}

fn write_script(root: &Path, name: &str, body: &str) -> PathBuf {
    let path = root.join(name);
    std::fs::write(&path, body).unwrap();
    path
}

fn seed_instance(
    root: &Path,
    key: &str,
    token: &str,
    hub_url: &str,
    enabled: bool,
    revoked: bool,
    script: &Path,
) {
    let project = root.join(format!("project-{key}"));
    std::fs::create_dir_all(&project).unwrap();
    let (pkcs8, _) = Ed25519KeyPair::generate().unwrap();
    let dir = instance_dir(root, key).unwrap();
    std::fs::create_dir_all(&dir).unwrap();
    BoundIdentity {
        hub_url: hub_url.into(),
        discovery_url: format!("{hub_url}/link/v0/endpoint"),
        agent_id: format!("ag-{key}"),
        agent_token: Some(RedactedSecret::new(token)),
        ledger_id: format!("led-{key}"),
        instance_id: format!("iid-{key}"),
        host_signing_pkcs8_base64: RedactedSecret::new(
            BASE64_STANDARD.encode(pkcs8.expose_bytes()),
        ),
        keyring: Default::default(),
    }
    .save_to_dir(&dir)
    .unwrap();
    let _ = LocalLedger::open(&dir, &format!("led-{key}")).unwrap();
    InstanceEnablement {
        instance_key: key.into(),
        agent_id: format!("ag-{key}"),
        enabled,
        revoked,
    }
    .save(root)
    .unwrap();
    let spec = json!({
        "projectId": "default",
        "projectDir": project.to_string_lossy(),
        "command": "python3",
        "args": ["-u", script.to_string_lossy()],
        "allowLoopback": true,
        "instanceKey": key,
        "adapterId": "mock",
    });
    let worker_dir = root.join("runtime").join("workers").join(key);
    std::fs::create_dir_all(&worker_dir).unwrap();
    std::fs::write(
        worker_dir.join("worker-spec.json"),
        serde_json::to_vec_pretty(&spec).unwrap(),
    )
    .unwrap();
}

fn start_service(root: &Path) -> Child {
    let mut cmd = Command::new(bin());
    cmd.args([
        "service",
        "run",
        "--state-dir",
        root.to_str().unwrap(),
        "--no-panel",
    ])
    .env("HOME", root.join("home"))
    .env("ATLINK_STATE_DIR", root)
    .env("ATLINK_SERVICE_NO_PANEL", "1")
    .env("ATLINK_NO_BROWSER", "1")
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::piped());
    cmd.spawn().unwrap()
}

fn wait_ipc(root: &Path) {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(5) {
        if std::os::unix::net::UnixStream::connect(root.join("runtime").join("control.sock"))
            .is_ok()
        {
            return;
        }
        thread::sleep(Duration::from_millis(30));
    }
    panic!("服务 IPC 未就绪");
}

fn ipc_call(root: &Path, body: serde_json::Value) -> serde_json::Value {
    let mut stream =
        std::os::unix::net::UnixStream::connect(root.join("runtime").join("control.sock")).unwrap();
    writeln!(stream, "{body}").unwrap();
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line).unwrap();
    serde_json::from_str(&line).unwrap()
}

fn ipc_snapshot(root: &Path) -> serde_json::Value {
    ipc_call(
        root,
        json!({
            "protocol": "atlink-control/0",
            "op": "snapshot",
            "configRoot": root.canonicalize().unwrap().to_string_lossy(),
        }),
    )
}

fn wait_snapshot<F: Fn(&serde_json::Value) -> bool>(root: &Path, pred: F) -> serde_json::Value {
    let start = Instant::now();
    let mut last = json!({});
    while start.elapsed() < Duration::from_secs(20) {
        last = ipc_snapshot(root);
        if pred(&last) {
            return last;
        }
        thread::sleep(Duration::from_millis(50));
    }
    panic!("等待快照超时: {last}");
}

fn instance<'a>(snap: &'a serde_json::Value, key: &str) -> &'a serde_json::Value {
    snap["result"]["instances"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["instanceKey"] == key)
        .unwrap_or_else(|| panic!("missing {key} in {snap}"))
}

fn stop_service(root: &Path, child: &mut Child) {
    let snap = ipc_snapshot(root);
    let rev = snap["revision"].as_u64().unwrap_or(1);
    let req = json!({
        "protocol": "atlink-control/0",
        "op": "quit",
        "configRoot": root.canonicalize().unwrap().to_string_lossy(),
        "expectedRevision": rev,
        "operationId": "stop-w10",
    });
    if let Ok(mut stream) =
        std::os::unix::net::UnixStream::connect(root.join("runtime").join("control.sock"))
    {
        let _ = writeln!(stream, "{req}");
        let mut line = String::new();
        let _ = BufReader::new(stream).read_line(&mut line);
    }
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(4) {
        if child.try_wait().ok().flatten().is_some() {
            return;
        }
        thread::sleep(Duration::from_millis(30));
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn pid_alive(pid: u32) -> bool {
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn kill_pid(pid: u32) {
    let _ = Command::new("kill")
        .args(["-9", &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

fn ledger_epoch(root: &Path, key: &str) -> u64 {
    let dir = instance_dir(root, key).unwrap();
    LocalLedger::open(&dir, &format!("led-{key}"))
        .unwrap()
        .last_committed_lease_epoch()
        .unwrap()
}

#[cfg(unix)]
#[test]
fn three_instances_isolate_hung_revoked_and_answering() {
    let root = short_root("three");
    let hub = MockHub::start();
    let ok_py = write_script(&root, "ok.py", MOCK_ACP_OK);
    let hung_py = write_script(&root, "hung.py", MOCK_ACP_HUNG);
    seed_instance(
        &root,
        "inst-hung",
        "tok-hung",
        &hub.url,
        true,
        false,
        &hung_py,
    );
    seed_instance(
        &root,
        "inst-revoked",
        "tok-revoked",
        &hub.url,
        false,
        true,
        &ok_py,
    );
    seed_instance(&root, "inst-ok", "tok-ok", &hub.url, true, false, &ok_py);
    assert!(!instance_may_accept_work(&root, "inst-revoked"));
    assert!(instance_may_accept_work(&root, "inst-ok"));
    assert!(!root.join("identity.json").exists());

    let mut child = start_service(&root);
    wait_ipc(&root);
    let snap = wait_snapshot(&root, |value| {
        value["result"]["instances"]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .any(|item| item["instanceKey"] == "inst-ok" && item["online"] == true)
            })
            .unwrap_or(false)
    });
    assert_eq!(instance(&snap, "inst-ok")["online"], true, "{snap}");
    assert_eq!(instance(&snap, "inst-hung")["online"], false, "{snap}");
    assert_eq!(snap["result"]["online"], true, "{snap}");
    assert_eq!(
        snap["result"]["instances"].as_array().unwrap().len(),
        2,
        "{snap}"
    );
    assert!(
        InstanceEnablement::load(&root, "inst-revoked")
            .unwrap()
            .revoked
    );
    assert!(!root.join("runtime/workers/inst-revoked").exists());
    let hello = ipc_call(
        &root,
        json!({
            "protocol": "atlink-control/0",
            "op": "hello",
            "configRoot": root.canonicalize().unwrap().to_string_lossy(),
        }),
    );
    assert_eq!(hello["ok"], true, "{hello}");

    let gen_before = instance(&snap, "inst-ok")["generation"].as_u64().unwrap();
    let discoveries_before = hub.stats("tok-ok").discoveries;
    let lease_before = ledger_epoch(&root, "inst-ok");
    assert!(lease_before >= 1, "lease {lease_before}");
    hub.drop_connections();
    let snap = wait_snapshot(&root, |value| {
        value["result"]["instances"]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .any(|item| item["instanceKey"] == "inst-ok" && item["online"] == true)
            })
            .unwrap_or(false)
            && hub.stats("tok-ok").discoveries > discoveries_before
    });
    assert_eq!(instance(&snap, "inst-ok")["online"], true, "{snap}");
    assert_eq!(instance(&snap, "inst-hung")["online"], false, "{snap}");
    assert_eq!(
        instance(&snap, "inst-ok")["generation"].as_u64().unwrap(),
        gen_before,
        "进程内重连不得无故抬升代次: {snap}"
    );
    let lease_after = ledger_epoch(&root, "inst-ok");
    assert!(
        lease_after > lease_before,
        "lease {lease_before} -> {lease_after}"
    );
    assert!(hub.stats("tok-ok").discoveries > discoveries_before);
    assert!(hub.stats("tok-ok").readies >= 1);
    assert_eq!(hub.stats("tok-revoked").discoveries, 0);

    let conflict = Command::new(bin())
        .args([
            "service",
            "run",
            "--state-dir",
            root.to_str().unwrap(),
            "--no-panel",
        ])
        .env("HOME", root.join("home"))
        .env("ATLINK_STATE_DIR", &root)
        .env("ATLINK_SERVICE_NO_PANEL", "1")
        .output()
        .unwrap();
    assert!(!conflict.status.success());

    let pids: Vec<u32> = snap["result"]["instances"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["workerPid"].as_u64().map(|pid| pid as u32))
        .collect();
    stop_service(&root, &mut child);
    assert!(root.join("runtime").join("user-quit").is_file());
    thread::sleep(Duration::from_millis(200));
    for pid in pids {
        assert!(!pid_alive(pid), "leftover worker pid {pid}");
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn one_instance_restart_cap_does_not_freeze_sibling() {
    let root = short_root("cap");
    let hub = MockHub::start();
    let ok_py = write_script(&root, "ok.py", MOCK_ACP_OK);
    seed_instance(&root, "inst-bad", "tok-bad", &hub.url, true, false, &ok_py);
    seed_instance(&root, "inst-ok", "tok-ok", &hub.url, true, false, &ok_py);
    let mut child = start_service(&root);
    wait_ipc(&root);
    let snap = wait_snapshot(&root, |value| {
        value["result"]["instances"]
            .as_array()
            .map(|items| items.iter().filter(|item| item["online"] == true).count() >= 2)
            .unwrap_or(false)
    });
    let ok_gen = instance(&snap, "inst-ok")["generation"].as_u64().unwrap();
    for i in 0..5 {
        let current = wait_snapshot(&root, |value| {
            instance(value, "inst-ok")["online"] == true
                && instance(value, "inst-bad")["workerPid"].as_u64().is_some()
        });
        let pid = instance(&current, "inst-bad")["workerPid"]
            .as_u64()
            .unwrap() as u32;
        kill_pid(pid);
        let _ = wait_snapshot(&root, |value| {
            instance(value, "inst-ok")["online"] == true
                && instance(value, "inst-bad")["workerPid"].as_u64() != Some(u64::from(pid))
        });
        let _ = i;
    }
    let snap = wait_snapshot(&root, |value| {
        instance(value, "inst-ok")["online"] == true
            && instance(value, "inst-bad")["workerPid"].is_null()
    });
    assert_eq!(instance(&snap, "inst-ok")["online"], true, "{snap}");
    assert_eq!(
        instance(&snap, "inst-ok")["generation"].as_u64().unwrap(),
        ok_gen,
        "{snap}"
    );
    thread::sleep(Duration::from_millis(400));
    let later = ipc_snapshot(&root);
    assert!(
        instance(&later, "inst-bad")["workerPid"].is_null(),
        "达到失败上限后不得再拉起: {later}"
    );
    stop_service(&root, &mut child);
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn pause_all_is_not_user_quit() {
    let root = short_root("pauseall");
    let hub = MockHub::start();
    let ok_py = write_script(&root, "ok.py", MOCK_ACP_OK);
    seed_instance(&root, "inst-ok", "tok-ok", &hub.url, true, false, &ok_py);
    let mut child = start_service(&root);
    wait_ipc(&root);
    let _ = wait_snapshot(&root, |value| {
        value["result"]["instances"]
            .as_array()
            .map(|items| items.iter().any(|item| item["online"] == true))
            .unwrap_or(false)
    });
    let snap = ipc_snapshot(&root);
    let rev = snap["revision"].as_u64().unwrap();
    let paused = ipc_call(
        &root,
        json!({
            "protocol": "atlink-control/0",
            "op": "pause",
            "configRoot": root.canonicalize().unwrap().to_string_lossy(),
            "expectedRevision": rev,
            "operationId": "pause-all",
        }),
    );
    assert_eq!(paused["ok"], true, "{paused}");
    assert_eq!(paused["result"]["paused"], true, "{paused}");
    assert!(!root.join("runtime").join("user-quit").is_file());
    stop_service(&root, &mut child);
    assert!(root.join("runtime").join("user-quit").is_file());
    let _ = std::fs::remove_dir_all(&root);
}
