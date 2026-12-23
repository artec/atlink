//! W04 单助手常驻：真实二进制、隔离目录、模拟 ACP 与本地测试 Hub。

use atlink_client::{BoundIdentity, LocalLedger};
use atlink_core::{
    Ed25519KeyPair, JsonRpcFrame, JsonRpcId, RedactedSecret,
    wire::{ClientConfig, EndpointDiscoveryResponse, METHOD_LIFECYCLE_READY},
};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use serde_json::json;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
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

const MOCK_ACP_INIT_FAIL: &str = r#"
import sys, json
for raw in sys.stdin:
    line = raw.strip()
    if not line:
        continue
    msg = json.loads(line)
    rid = msg.get("id")
    if msg.get("method") == "initialize":
        print(json.dumps({"jsonrpc":"2.0","id":rid,"error":{"code":-32000,"message":"init failed"}}), flush=True)
"#;

fn bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_atlink"))
}

fn short_root(tag: &str) -> PathBuf {
    let root = PathBuf::from(format!(
        "/tmp/atlw04i-{}-{}-{}",
        std::process::id(),
        tag,
        atlink_client::generate_random_hex_id(3).unwrap()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("home")).unwrap();
    std::fs::create_dir_all(root.join("project")).unwrap();
    root
}

fn seed_identity(state: &Path, hub_url: &str) {
    let (pkcs8, _) = Ed25519KeyPair::generate().unwrap();
    BoundIdentity {
        hub_url: hub_url.into(),
        discovery_url: format!("{hub_url}/link/v0/endpoint"),
        agent_id: "ag-w04".into(),
        agent_token: Some(RedactedSecret::new("tok-w04")),
        ledger_id: "led-w04".into(),
        instance_id: "inst-w04".into(),
        host_signing_pkcs8_base64: RedactedSecret::new(
            BASE64_STANDARD.encode(pkcs8.expose_bytes()),
        ),
        keyring: Default::default(),
    }
    .save_to_dir(state)
    .unwrap();
    let _ = LocalLedger::open(state, "led-w04").unwrap();
}

struct MockHub {
    url: String,
    stop: Arc<AtomicBool>,
}

impl MockHub {
    fn start() -> Self {
        Self::start_with_drain(false)
    }

    fn start_with_drain(drain: bool) -> Self {
        let http = TcpListener::bind("127.0.0.1:0").unwrap();
        let ws = TcpListener::bind("127.0.0.1:0").unwrap();
        http.set_nonblocking(true).unwrap();
        ws.set_nonblocking(true).unwrap();
        let http_addr = http.local_addr().unwrap();
        let ws_addr = ws.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        spawn_http(http, ws_addr, Arc::clone(&stop));
        spawn_ws(ws, Arc::clone(&stop), drain);
        Self {
            url: format!("http://{http_addr}"),
            stop,
        }
    }
}

impl Drop for MockHub {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

fn spawn_http(listener: TcpListener, ws_addr: std::net::SocketAddr, stop: Arc<AtomicBool>) {
    thread::spawn(move || {
        while !stop.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((stream, _)) => {
                    let _ = handle_discovery(stream, ws_addr);
                }
                Err(_) => thread::sleep(Duration::from_millis(10)),
            }
        }
    });
}

fn handle_discovery(mut stream: TcpStream, ws_addr: std::net::SocketAddr) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut first = String::new();
    reader.read_line(&mut first)?;
    let mut content_len = 0usize;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line)?;
        if line == "\r\n" || line.is_empty() {
            break;
        }
        if let Some(rest) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            content_len = rest.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0u8; content_len];
    if content_len > 0 {
        reader.read_exact(&mut body)?;
    }
    let resp = EndpointDiscoveryResponse {
        ws_url: format!("ws://{ws_addr}/link/v0/ws"),
        connect_ticket: RedactedSecret::new("ticket-w04"),
        candidate_lease_epoch: 1,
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

fn spawn_ws(listener: TcpListener, stop: Arc<AtomicBool>, drain: bool) {
    thread::spawn(move || {
        while !stop.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((stream, _)) => {
                    let stop = Arc::clone(&stop);
                    thread::spawn(move || {
                        let _ = serve_ws(stream, stop, drain);
                    });
                }
                Err(_) => thread::sleep(Duration::from_millis(10)),
            }
        }
    });
}

fn serve_ws(stream: TcpStream, stop: Arc<AtomicBool>, drain: bool) -> Result<(), String> {
    stream.set_nonblocking(false).ok();
    let mut ws = tungstenite::accept_hdr(stream, |_req: &WsReq, mut resp: WsResp| {
        resp.headers_mut()
            .insert("x-atlink-lease-epoch", "1".parse().unwrap());
        Ok(resp)
    })
    .map_err(|e| e.to_string())?;
    let mut meta = json!({
        "cn.at/delivery.finalized": true,
        "cn.at/frame.chunk": true
    });
    if drain {
        meta["cn.at/maintenance.drain"] = json!(true);
    }
    let init = JsonRpcFrame::request(
        JsonRpcId::Number(1),
        "initialize",
        json!({"clientCapabilities":{"_meta": meta}}),
    );
    ws.send(Message::Text(serde_json::to_string(&init).unwrap().into()))
        .map_err(|e| e.to_string())?;
    let _ = ws.read();
    while !stop.load(Ordering::Acquire) {
        match ws.read() {
            Ok(Message::Text(text)) => {
                if let Ok(frame) = serde_json::from_str::<JsonRpcFrame>(&text)
                    && frame.method.as_deref() == Some(METHOD_LIFECYCLE_READY)
                {
                    // 保持连接，直到测试结束。
                }
            }
            Ok(Message::Close(_)) | Err(_) => break,
            _ => {}
        }
    }
    Ok(())
}

fn start_service(root: &Path, mock_py: &str) -> Child {
    let script = root.join("mock_acp.py");
    std::fs::write(&script, mock_py).unwrap();
    let mut cmd = Command::new(bin());
    cmd.args([
        "service",
        "run",
        "--state-dir",
        root.to_str().unwrap(),
        "--no-panel",
        "--allow-loopback",
        "--project",
        &format!("default={}", root.join("project").display()),
        "--",
        "python3",
        "-u",
        script.to_str().unwrap(),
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
        if root.join("runtime").join("control.sock").exists()
            && std::os::unix::net::UnixStream::connect(root.join("runtime").join("control.sock"))
                .is_ok()
        {
            return;
        }
        thread::sleep(Duration::from_millis(30));
    }
    panic!("服务 IPC 未就绪");
}

fn ipc_snapshot(root: &Path) -> serde_json::Value {
    let req = serde_json::json!({
        "protocol": "atlink-control/0",
        "op": "snapshot",
        "configRoot": root.canonicalize().unwrap().to_string_lossy(),
    });
    let mut stream =
        std::os::unix::net::UnixStream::connect(root.join("runtime").join("control.sock")).unwrap();
    writeln!(stream, "{req}").unwrap();
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line).unwrap();
    serde_json::from_str(&line).unwrap()
}

fn wait_snapshot<F: Fn(&serde_json::Value) -> bool>(root: &Path, pred: F) -> serde_json::Value {
    let start = Instant::now();
    let mut last = json!({});
    while start.elapsed() < Duration::from_secs(8) {
        last = ipc_snapshot(root);
        if pred(&last) {
            return last;
        }
        thread::sleep(Duration::from_millis(50));
    }
    last
}

fn stop_service(root: &Path, child: &mut Child) {
    let snap = ipc_snapshot(root);
    let rev = snap["revision"].as_u64().unwrap_or(1);
    let req = serde_json::json!({
        "protocol": "atlink-control/0",
        "op": "quit",
        "configRoot": root.canonicalize().unwrap().to_string_lossy(),
        "expectedRevision": rev,
        "operationId": "stop-w04",
    });
    if let Ok(mut stream) =
        std::os::unix::net::UnixStream::connect(root.join("runtime").join("control.sock"))
    {
        let _ = writeln!(stream, "{req}");
        let mut line = String::new();
        let _ = BufReader::new(stream).read_line(&mut line);
    }
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(3) {
        if child.try_wait().ok().flatten().is_some() {
            return;
        }
        thread::sleep(Duration::from_millis(30));
    }
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(unix)]
#[test]
fn init_failure_never_reports_online() {
    let root = short_root("initfail");
    let hub = MockHub::start();
    seed_identity(&root, &hub.url);
    let mut child = start_service(&root, MOCK_ACP_INIT_FAIL);
    wait_ipc(&root);
    let snap = wait_snapshot(&root, |value| {
        value["result"]["actualState"] == "failed" || value["result"]["lastFailure"].is_string()
    });
    assert_eq!(snap["result"]["online"], false, "{snap}");
    assert_ne!(snap["result"]["actualState"], "online");
    stop_service(&root, &mut child);
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn missing_identity_never_reports_online() {
    let root = short_root("noid");
    let mut child = start_service(&root, MOCK_ACP_OK);
    wait_ipc(&root);
    thread::sleep(Duration::from_millis(400));
    let snap = ipc_snapshot(&root);
    assert_eq!(snap["result"]["online"], false, "{snap}");
    stop_service(&root, &mut child);
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn lifecycle_ready_is_required_before_online() {
    let root = short_root("ready");
    let hub = MockHub::start();
    seed_identity(&root, &hub.url);
    let mut child = start_service(&root, MOCK_ACP_OK);
    wait_ipc(&root);
    let snap = wait_snapshot(&root, |value| value["result"]["online"] == true);
    assert_eq!(snap["result"]["online"], true, "{snap}");
    assert_eq!(snap["result"]["actualState"], "online");
    stop_service(&root, &mut child);
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn writer_conflict_blocks_second_run() {
    let root = short_root("conflict");
    let mut child = start_service(&root, MOCK_ACP_OK);
    wait_ipc(&root);
    let output = Command::new(bin())
        .args([
            "run",
            "--state-dir",
            root.to_str().unwrap(),
            "--",
            "python3",
        ])
        .env("HOME", root.join("home"))
        .env("ATLINK_STATE_DIR", &root)
        .output()
        .unwrap();
    assert!(!output.status.success());
    let err = String::from_utf8_lossy(&output.stderr);
    assert!(
        err.contains("第二个账本写者") || err.contains("常驻服务"),
        "{err}"
    );
    stop_service(&root, &mut child);
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn online_without_hub_drain_does_not_claim_drain_negotiated() {
    let root = short_root("nodrain");
    let hub = MockHub::start();
    seed_identity(&root, &hub.url);
    let mut child = start_service(&root, MOCK_ACP_OK);
    wait_ipc(&root);
    let snap = wait_snapshot(&root, |value| value["result"]["online"] == true);
    assert_eq!(snap["result"]["online"], true, "{snap}");
    assert_eq!(
        snap["result"]["drainNegotiated"], false,
        "Hub 未声明排空时不得把在线当成已协商: {snap}"
    );
    stop_service(&root, &mut child);
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn online_with_hub_drain_reports_drain_negotiated() {
    let root = short_root("yesdrain");
    let hub = MockHub::start_with_drain(true);
    seed_identity(&root, &hub.url);
    let mut child = start_service(&root, MOCK_ACP_OK);
    wait_ipc(&root);
    let snap = wait_snapshot(&root, |value| {
        value["result"]["online"] == true && value["result"]["drainNegotiated"] == true
    });
    assert_eq!(snap["result"]["online"], true, "{snap}");
    assert_eq!(snap["result"]["drainNegotiated"], true, "{snap}");
    stop_service(&root, &mut child);
    let _ = std::fs::remove_dir_all(&root);
}
