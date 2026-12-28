//! 本机连接页：用浏览器里的按钮完成绑定和启动，不要求用户输入命令。

use atlink_cli::control::contract::{CONTROL_PROTOCOL, ControlOp, ControlRequest};
use atlink_cli::control::http_auth::{
    authorize_resident, check_revision, header_value, pairing_secret,
};
use atlink_cli::control::session::{
    ManagementAuth, OPERATION_HEADER, REVISION_HEADER, SESSION_COOKIE, cookie_header,
    new_management_auth, parse_cookie,
};
use atlink_cli::control::{AuthDecision, IpcClient, PANEL_PORT};
use atlink_cli::detect_agents_on_path;
use atlink_client::{
    BindConfirmPrompt, BindDisplayInfo, BindInteraction, BindOptions, BoundDeviceOutcome,
    ClientError, DeviceRegistrationRecord,
};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Condvar, Mutex};

#[derive(Debug, Clone, Copy)]
pub enum TaskAgent {
    Codex,
    Claude,
    Grok,
    Antigravity,
    Gemini,
    OpenCode,
    Pi,
    DeepSeek,
    Qoder,
    MiniMax,
    Kimi,
}

/// 连接页当前状态，供浏览器轮询。
#[derive(Debug, Clone, Default)]
pub struct PanelState {
    pub phase: String,
    pub message: String,
    pub user_code: String,
    pub confirm_url: String,
    pub short_sas: String,
    pub project_dir: String,
    pub agent_id: String,
    pub agent_label: String,
    pub task_agent: Option<TaskAgent>,
}

/// 绑定线程和网页之间共享的状态。
pub struct Panel {
    pub state: Mutex<PanelState>,
    pub decision: Mutex<Option<bool>>,
    pub ready: Condvar,
}

impl Panel {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(PanelState {
                phase: "idle".into(),
                message: "选择文件夹，再选择要连接的助手。".into(),
                ..PanelState::default()
            }),
            decision: Mutex::new(None),
            ready: Condvar::new(),
        }
    }

    pub fn set_phase(&self, phase: &str, message: &str) {
        let mut state = self.state.lock().expect("panel state");
        state.phase = phase.to_string();
        state.message = message.to_string();
    }
}

/// 把绑定过程中的确认改到网页按钮上。
pub struct PanelBindInteraction {
    panel: Arc<Panel>,
}

impl PanelBindInteraction {
    pub fn new(panel: Arc<Panel>) -> Self {
        Self { panel }
    }
}

impl BindInteraction for PanelBindInteraction {
    fn show_device_code(&mut self, info: &BindDisplayInfo) {
        let mut state = self.panel.state.lock().expect("panel state");
        state.phase = "binding".into();
        state.message = "请打开确认页，登录后确认这台电脑。".into();
        state.user_code = info.user_code.clone();
        state.confirm_url = info.qr_convenience_url.clone();
    }

    fn confirm_sas(&mut self, prompt: &BindConfirmPrompt) -> Result<bool, ClientError> {
        if prompt.wire_claimed_level_mismatch {
            self.panel.set_phase(
                "error",
                "确认页返回的安全等级不对，这台电脑没有保存这次连接。",
            );
            return Ok(false);
        }
        let mut state = self.panel.state.lock().expect("panel state");
        state.short_sas = prompt.short_sas.clone();
        Ok(true)
    }
}

fn resident_bind_options(root: &Path, hub_url: &str) -> BindOptions {
    BindOptions {
        hub_url: hub_url.to_string(),
        state_dir: root.to_path_buf(),
        machine_label: computer_label(),
        software: atlink_core::wire::ClientSoftwareInfo {
            name: "atlink-cli".into(),
            version: env!("CARGO_PKG_VERSION").into(),
        },
        allow_loopback: atlink_cli::bind::bind_allow_loopback(hub_url, false),
        max_poll_attempts: 120,
        poll_interval_override_ms: None,
    }
}

fn enable_resident_assistant(
    root: &Path,
    adapter_id: &str,
    project_id: &str,
    project_dir: &str,
) -> Result<(), String> {
    for _ in 0..5 {
        let snap = ipc_call(
            root,
            ControlOp::Snapshot,
            None,
            None,
            None,
            serde_json::Value::Null,
        )
        .map_err(|(_, body)| body)?;
        if !snap.ok {
            return Err(snap
                .error
                .unwrap_or_else(|| "无法读取运行中的服务状态".into()));
        }
        let op_id = format!(
            "resident-bind-enable-{}",
            atlink_client::generate_random_hex_id(8).map_err(|e| e.to_string())?
        );
        let payload = serde_json::json!({
            "adapterId": adapter_id,
            "enabled": true,
            "projectId": project_id,
            "projectDir": project_dir,
            "allowLoopback": false
        });
        let resp = ipc_call(
            root,
            ControlOp::Configure,
            Some(op_id),
            Some(snap.revision),
            None,
            payload,
        )
        .map_err(|(_, body)| body)?;
        if resp.ok {
            return Ok(());
        }
        let err = resp.error.unwrap_or_else(|| "enable_failed".into());
        if err == "revision_conflict" {
            std::thread::sleep(std::time::Duration::from_millis(40));
            continue;
        }
        return Err(err);
    }
    Err("配置修订持续冲突，未能启用助手。".into())
}

fn run_resident_bind_and_enable(
    root: &Path,
    panel: &Arc<Panel>,
    adapter_id: &str,
    project_id: &str,
    project_dir: &str,
    hub_url: &str,
) -> Result<(), String> {
    let already_bound = DeviceRegistrationRecord::load_from_state_dir(root)
        .ok()
        .is_some_and(|device| !device.unbound);
    if !already_bound {
        let opts = resident_bind_options(root, hub_url);
        let mut ui = PanelBindInteraction::new(Arc::clone(panel));
        match atlink_cli::bind::bind_and_register(&opts, &mut ui, Some(adapter_id)) {
            Ok(BoundDeviceOutcome::DeviceRegistry { .. }) => {}
            Ok(BoundDeviceOutcome::SingleAssistant { .. }) => {
                return Err("当前账号服务尚未启用新版设备登记，无法继续。".into());
            }
            Err(err) => return Err(err),
        }
    }
    enable_resident_assistant(root, adapter_id, project_id, project_dir)?;
    let label = atlink_cli::registry::record(adapter_id)
        .map(|item| item.label)
        .unwrap_or(adapter_id);
    let mut state = panel.state.lock().expect("panel state");
    state.phase = "done".into();
    state.message = format!("{label} 已启用。");
    Ok(())
}

fn begin_resident_bind(
    root: &Path,
    panel: &Arc<Panel>,
    adapter_id: &str,
    project_id: &str,
    project_dir: &str,
    hub_url: &str,
) -> Result<(), (u16, String)> {
    let record =
        atlink_cli::registry::record(adapter_id).ok_or((400, "适配器不受支持".to_string()))?;
    let dir = resolve_dir(project_dir).ok_or((400, "项目文件夹不可用".to_string()))?;
    let project_dir = normalized_dir_string(&dir);
    {
        let mut state = panel.state.lock().expect("panel state");
        if state.phase == "binding" {
            return Err((409, "设备授权正在进行中，请稍候。".into()));
        }
        state.phase = "binding".into();
        state.message = "正在准备设备授权…".into();
        state.user_code.clear();
        state.confirm_url.clear();
        state.short_sas.clear();
        state.project_dir = project_dir.clone();
        state.agent_id = adapter_id.to_string();
        state.agent_label = record.label.to_string();
    }
    let root = root.to_path_buf();
    let panel = Arc::clone(panel);
    let adapter_id = adapter_id.to_string();
    let project_id = project_id.to_string();
    let hub_url = hub_url.to_string();
    std::thread::spawn(move || {
        if let Err(err) = run_resident_bind_and_enable(
            &root,
            &panel,
            &adapter_id,
            &project_id,
            &project_dir,
            &hub_url,
        ) {
            let mut state = panel.state.lock().expect("panel state");
            state.phase = "error".into();
            state.message = format!("设备授权或启用助手失败：{err}");
        }
    });
    Ok(())
}

fn live_bind_start(
    gate: &ResidentGate,
    panel: &Arc<Panel>,
    query: &str,
) -> Result<String, (u16, String)> {
    let root = live_root(gate)?;
    let adapter_id = query_value(query, "adapterId").unwrap_or_default();
    let project_id = query_value(query, "projectId")
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "default".into());
    let project_dir = query_value(query, "projectDir").unwrap_or_default();
    let hub_url = std::env::var("ATLINK_HUB_URL").unwrap_or_else(|_| crate::DEFAULT_HUB_URL.into());
    begin_resident_bind(
        root,
        panel,
        &adapter_id,
        &project_id,
        &project_dir,
        &hub_url,
    )?;
    Ok(serde_json::json!({"ok": true, "phase": "binding"}).to_string())
}

/// 本机连接页默认监听端口。
const DEFAULT_PANEL_PORT: u16 = PANEL_PORT;

fn bind_panel_listener(port: u16) -> Result<TcpListener, String> {
    TcpListener::bind(("127.0.0.1", port))
        .map_err(|e| format!("无法打开连接页（127.0.0.1:{port}）：{e}"))
}

/// 常驻模式管理门：只持有会话与配置根，修订号和操作去重一律转给服务 IPC。
pub struct ResidentGate {
    pub auth: ManagementAuth,
    config_root: Option<PathBuf>,
    job_ops: Mutex<HashMap<String, (u16, String)>>,
}

impl ResidentGate {
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn new() -> Self {
        Self::with_auth(new_management_auth())
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn with_auth(auth: ManagementAuth) -> Self {
        Self {
            auth,
            config_root: None,
            job_ops: Mutex::new(HashMap::new()),
        }
    }

    pub fn with_auth_and_root(auth: ManagementAuth, config_root: PathBuf) -> Self {
        let mut gate = Self::with_auth(auth);
        gate.config_root = Some(config_root);
        gate
    }
}

/// 启动只监听本机的连接页，并打开浏览器。
pub fn serve_panel(panel: Arc<Panel>) -> Result<(), String> {
    let listener = bind_panel_listener(DEFAULT_PANEL_PORT)?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    let url = format!("http://127.0.0.1:{port}/");
    let auth = atlink_cli::control::new_management_auth();
    let pairing = auth
        .begin_pairing()
        .map_err(|err| format!("无法开始本机配对：{}", err.code))?;
    // 配对令牌只放 fragment，不进 HTTP 请求行；拉起浏览器时会短暂出现在 argv。
    open_browser(&format!("{url}#{pairing}"));
    println!("请在打开的网页里点击连接。这个窗口不要关。");
    println!("{url}");
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let panel = Arc::clone(&panel);
        let auth = auth.clone();
        std::thread::spawn(move || {
            let _ = handle_temporary(stream, panel, auth);
        });
    }
    Ok(())
}

/// 常驻模式管理页：只绑回环地址，未认证只给静态入口。
pub fn bind_resident_listener() -> Result<TcpListener, String> {
    bind_panel_listener(DEFAULT_PANEL_PORT)
}

/// 常驻模式管理页：只绑回环地址，未认证只给静态入口。
#[allow(dead_code)]
pub fn serve_resident_panel(panel: Arc<Panel>, gate: Arc<ResidentGate>) -> Result<(), String> {
    serve_resident_panel_on(bind_resident_listener()?, panel, gate)
}

pub fn serve_resident_panel_on(
    listener: TcpListener,
    panel: Arc<Panel>,
    gate: Arc<ResidentGate>,
) -> Result<(), String> {
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let panel = Arc::clone(&panel);
        let gate = Arc::clone(&gate);
        std::thread::spawn(move || {
            let _ = handle_resident(stream, panel, gate);
        });
    }
    Ok(())
}

#[cfg(test)]
fn local_request(req: &str, method: &str, addr: &str) -> bool {
    let header = |key: &str| {
        req.lines()
            .skip(1)
            .take_while(|s| !s.is_empty())
            .filter_map(|v| v.split_once(':'))
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v.trim())
    };
    header("Host") == Some(addr)
        && (method == "GET"
            || method == "POST" && header("Origin") == Some(format!("http://{addr}").as_str()))
}
#[test]
fn local_only() {
    let addr = "127.0.0.1:9527";
    let r =
        "POST /jobs/list HTTP/1.1\r\nHost: 127.0.0.1:9527\r\nOrigin: http://127.0.0.1:9527\r\n\r\n";
    assert!(local_request(r, "POST", addr));
    assert!(!local_request(
        &r.replace("http://127.0.0.1", "https://other.example"),
        "POST",
        addr
    ));
    assert!(!local_request(
        &r.replace("127.0.0.1", "other.example"),
        "GET",
        addr
    ));
}

#[test]
fn default_panel_port_is_9527_and_reports_conflict() {
    assert_eq!(DEFAULT_PANEL_PORT, 9527);
    let occupied = bind_panel_listener(0).expect("bind ephemeral port");
    let port = occupied.local_addr().expect("local addr").port();
    let err = bind_panel_listener(port).expect_err("occupied port should fail");
    assert!(
        err.contains(&format!("127.0.0.1:{port}")),
        "unexpected err: {err}"
    );
}

#[test]
fn connect_page_serves_embedded_icons() {
    fn get(path: &str) -> (String, Vec<u8>) {
        let listener = bind_panel_listener(0).unwrap();
        let addr = listener.local_addr().unwrap();
        let mut client = TcpStream::connect(addr).unwrap();
        let (server, _) = listener.accept().unwrap();
        write!(client, "GET {path} HTTP/1.1\r\nHost: {addr}\r\n\r\n").unwrap();
        handle_temporary(
            server,
            Arc::new(Panel::new()),
            atlink_cli::control::new_management_auth(),
        )
        .unwrap();
        let mut bytes = Vec::new();
        client.read_to_end(&mut bytes).unwrap();
        let end = bytes.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let head = String::from_utf8(bytes[..end].to_vec()).unwrap();
        let body = bytes.split_off(end + 4);
        assert!(head.contains(&format!("Content-Length: {}\r\n", body.len())));
        (head, body)
    }
    let (_, html) = get("/");
    let page = String::from_utf8(html).unwrap();
    for (path, mime, magic) in [
        ("/favicon.svg", "image/svg+xml", b"<svg".as_slice()),
        (
            "/favicon.ico",
            "image/x-icon",
            b"\x00\x00\x01\x00".as_slice(),
        ),
    ] {
        assert!(page.contains(&format!(r#"rel="icon" type="{mime}" href="{path}""#)));
        let (head, data) = get(path);
        assert!(head.contains(&format!("Content-Type: {mime}")));
        assert!(data.starts_with(magic));
    }
    assert!(page.contains(r#"src="/favicon.svg""#));
}

#[test]
fn folder_and_agent_stay_on_the_connect_page() {
    assert!(
        PAGE.contains("id=\"picker\""),
        "folder picking must stay on the connect page"
    );
    assert!(
        PAGE.contains("/dirs"),
        "folder picking must list folders in page"
    );
    assert!(
        PAGE.contains("fetch(\"/agent/\""),
        "agent picking must stay on the connect page"
    );
    assert!(
        !PAGE.contains("choose folder"),
        "folder picking must not leave the page for a system dialog"
    );
    assert_eq!(
        PAGE.matches("target=\"_blank\"").count(),
        2,
        "confirmation page and final my.at.cn open should keep the connect page open"
    );
    assert!(PAGE.contains("id=\"confirm\" href=\"#\" target=\"_blank\" rel=\"noreferrer\""));
    assert!(PAGE.contains("href=\"https://my.at.cn\" target=\"_blank\" rel=\"noreferrer\""));
}

#[test]
fn percent_decode_handles_utf8_and_malformed_sequences() {
    assert_eq!(percent_decode("%E4%B8%AD%E6%96%87"), "中文");
    assert_eq!(percent_decode("a+b%2Fc"), "a b/c");
    // 不能在多字节 UTF-8 字符中间按字节切片触发 panic。
    assert_eq!(percent_decode("%中"), "%中");
    assert_eq!(percent_decode("tail%2"), "tail%2");
    assert_eq!(percent_decode("bad%ZZok"), "bad%ZZok");
}

#[test]
fn strip_windows_verbatim_removes_drive_prefix() {
    assert_eq!(
        strip_windows_verbatim_prefix(r"\\?\C:\work\app"),
        r"C:\work\app"
    );
    assert_eq!(
        strip_windows_verbatim_prefix("/Users/demo/app"),
        "/Users/demo/app"
    );
    assert_eq!(
        strip_windows_verbatim_prefix(r"\\?\UNC\server\share"),
        r"\\?\UNC\server\share"
    );
}

#[test]
fn read_http_request_supports_long_encoded_path() {
    let long_path = format!("/folder?path={}", "%E4%B8%AD".repeat(600));
    let raw = format!("POST {long_path} HTTP/1.1\r\nHost: 127.0.0.1:9527\r\n\r\n");
    let parsed = read_http_request(&mut std::io::Cursor::new(raw.as_bytes()))
        .expect("long request should succeed")
        .expect("non-empty request");
    assert!(parsed.starts_with(&format!("POST {long_path} ")));
}

#[test]
fn lists_child_folders_for_in_page_picker() {
    let root = std::env::temp_dir().join(format!("atlink-panel-dirs-{}", std::process::id()));
    let child = root.join("workspace");
    std::fs::create_dir_all(&child).expect("temp workspace");
    for hidden in [".hidden", "$RECYCLE.BIN", "System Volume Information"] {
        std::fs::create_dir_all(root.join(hidden)).expect("system dir");
    }
    std::fs::write(root.join("note.txt"), b"x").expect("temp file");
    let listed = list_child_dirs(root.to_str().expect("utf8 path")).expect("list dirs");
    assert!(listed.iter().any(|name| name == "workspace"));
    assert!(!listed.iter().any(|name| name == "note.txt"));
    assert!(!listed.iter().any(|name| name == ".hidden"));
    assert!(!listed.iter().any(|name| name == "$RECYCLE.BIN"));
    assert!(
        !listed
            .iter()
            .any(|name| name == "System Volume Information")
    );
    let _ = std::fs::remove_dir_all(&root);
}

const PAGE: &str = include_str!("../assets/connect.html");
const RESIDENT_ENTRY: &str = include_str!("../assets/resident.html");
const MANAGE_PAGE: &str = include_str!("../assets/manage.html");

#[cfg(test)]
fn resident_exchange(gate: Arc<ResidentGate>, request: &str) -> (u16, String, String) {
    let listener = bind_panel_listener(0).unwrap();
    let addr = listener.local_addr().unwrap();
    let mut client = TcpStream::connect(addr).unwrap();
    let (server, _) = listener.accept().unwrap();
    let raw = request.replace("{addr}", &addr.to_string());
    write!(client, "{raw}").unwrap();
    handle_resident(server, Arc::new(Panel::new()), gate).unwrap();
    let mut bytes = Vec::new();
    client.read_to_end(&mut bytes).unwrap();
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let status = text
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    (status, head.to_string(), body.to_string())
}

#[cfg(test)]
fn pair_resident(gate: &ResidentGate) -> (String, String) {
    let pairing = gate.auth.begin_pairing().unwrap();
    let req = format!(
        "POST /session HTTP/1.1\r\nHost: {{addr}}\r\nOrigin: http://{{addr}}\r\nAuthorization: Bearer {pairing}\r\n\r\n"
    );
    let (status, head, body) =
        resident_exchange(Arc::new(ResidentGate::with_auth(gate.auth.clone())), &req);
    assert_eq!(status, 200, "{body}");
    let cookie = head
        .lines()
        .find_map(|line| line.strip_prefix("Set-Cookie: "))
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    let csrf = serde_json::from_str::<serde_json::Value>(&body).unwrap()["csrfToken"]
        .as_str()
        .unwrap()
        .to_string();
    (cookie, csrf)
}

#[test]
fn temporary_unauthenticated_status_and_dirs_are_denied() {
    let listener = bind_panel_listener(0).unwrap();
    let addr = listener.local_addr().unwrap();
    let mut client = TcpStream::connect(addr).unwrap();
    let (server, _) = listener.accept().unwrap();
    write!(client, "GET /status HTTP/1.1\r\nHost: {addr}\r\n\r\n").unwrap();
    handle_temporary(
        server,
        Arc::new(Panel::new()),
        atlink_cli::control::new_management_auth(),
    )
    .unwrap();
    let mut bytes = Vec::new();
    client.read_to_end(&mut bytes).unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(
        text.starts_with("HTTP/1.1 401"),
        "临时模式未配对不得读状态: {text}"
    );

    let listener = bind_panel_listener(0).unwrap();
    let addr = listener.local_addr().unwrap();
    let mut client = TcpStream::connect(addr).unwrap();
    let (server, _) = listener.accept().unwrap();
    write!(client, "GET /dirs HTTP/1.1\r\nHost: {addr}\r\n\r\n").unwrap();
    handle_temporary(
        server,
        Arc::new(Panel::new()),
        atlink_cli::control::new_management_auth(),
    )
    .unwrap();
    let mut bytes = Vec::new();
    client.read_to_end(&mut bytes).unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(
        text.starts_with("HTTP/1.1 401"),
        "临时模式未配对不得列目录: {text}"
    );
}

#[test]
fn temporary_pairing_unlocks_status_and_keeps_token_out_of_url() {
    assert!(RESIDENT_ENTRY.contains("Authorization"));
    assert!(PAGE.contains("X-ATLink-CSRF"));
    let auth = atlink_cli::control::new_management_auth();
    let pairing = auth.begin_pairing().unwrap();
    let listener = bind_panel_listener(0).unwrap();
    let addr = listener.local_addr().unwrap();
    let mut client = TcpStream::connect(addr).unwrap();
    let (server, _) = listener.accept().unwrap();
    write!(
        client,
        "POST /session HTTP/1.1\r\nHost: {addr}\r\nOrigin: http://{addr}\r\nAuthorization: Bearer {pairing}\r\n\r\n"
    )
    .unwrap();
    handle_temporary(server, Arc::new(Panel::new()), auth.clone()).unwrap();
    let mut bytes = Vec::new();
    client.read_to_end(&mut bytes).unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.starts_with("HTTP/1.1 200"), "{text}");
    assert!(!text.contains("pairingToken"));
    let cookie = text
        .lines()
        .find_map(|line| line.strip_prefix("Set-Cookie: "))
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    let listener = bind_panel_listener(0).unwrap();
    let addr = listener.local_addr().unwrap();
    let mut client = TcpStream::connect(addr).unwrap();
    let (server, _) = listener.accept().unwrap();
    write!(
        client,
        "GET /status HTTP/1.1\r\nHost: {addr}\r\nCookie: {cookie}\r\n\r\n"
    )
    .unwrap();
    handle_temporary(server, Arc::new(Panel::new()), auth.clone()).unwrap();
    let mut bytes = Vec::new();
    client.read_to_end(&mut bytes).unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.starts_with("HTTP/1.1 200"), "{text}");
    assert!(text.contains("phase"), "{text}");

    let listener = bind_panel_listener(0).unwrap();
    let addr = listener.local_addr().unwrap();
    let mut client = TcpStream::connect(addr).unwrap();
    let (server, _) = listener.accept().unwrap();
    write!(
        client,
        "GET / HTTP/1.1\r\nHost: {addr}\r\nCookie: {cookie}\r\n\r\n"
    )
    .unwrap();
    handle_temporary(server, Arc::new(Panel::new()), auth).unwrap();
    let mut bytes = Vec::new();
    client.read_to_end(&mut bytes).unwrap();
    let home = String::from_utf8_lossy(&bytes);
    assert!(home.starts_with("HTTP/1.1 200"), "{home}");
    assert!(
        home.contains("ATLINK_BOOT") && home.contains("X-ATLink-CSRF"),
        "配对后的连接页必须带上 CSRF: {home}"
    );
    assert!(!home.contains("pairingToken"), "{home}");
}

#[test]
fn temporary_bad_host_returns_403() {
    let listener = bind_panel_listener(0).unwrap();
    let addr = listener.local_addr().unwrap();
    let mut client = TcpStream::connect(addr).unwrap();
    let (server, _) = listener.accept().unwrap();
    write!(client, "GET /status HTTP/1.1\r\nHost: evil.example\r\n\r\n").unwrap();
    handle_temporary(
        server,
        Arc::new(Panel::new()),
        atlink_cli::control::new_management_auth(),
    )
    .unwrap();
    let mut bytes = Vec::new();
    client.read_to_end(&mut bytes).unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.starts_with("HTTP/1.1 403"), "{text}");
}

#[test]
fn resident_unauthenticated_only_gets_entry_and_icons() {
    let gate = Arc::new(ResidentGate::new());
    let (status, _, body) =
        resident_exchange(Arc::clone(&gate), "GET / HTTP/1.1\r\nHost: {addr}\r\n\r\n");
    assert_eq!(status, 200);
    assert!(body.contains("请从本机 ATLink 打开管理页。"));
    assert!(!body.contains("/dirs"));
    let (status, _, body) = resident_exchange(
        Arc::clone(&gate),
        "GET /status HTTP/1.1\r\nHost: {addr}\r\n\r\n",
    );
    assert_eq!(status, 401);
    assert!(!body.contains("projectDir"));
    let (status, _, body) = resident_exchange(gate, "GET /dirs HTTP/1.1\r\nHost: {addr}\r\n\r\n");
    assert_eq!(status, 401);
    assert!(!body.contains("\"dirs\""));
}

#[test]
fn resident_session_can_read_status_and_rejects_cross_site_write() {
    let gate = ResidentGate::new();
    let (cookie, csrf) = pair_resident(&gate);
    let gate = Arc::new(gate);
    let (status, _, body) = resident_exchange(
        Arc::clone(&gate),
        &format!("GET /status HTTP/1.1\r\nHost: {{addr}}\r\nCookie: {cookie}\r\n\r\n"),
    );
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("phase"));
    let (status, _, _) = resident_exchange(
        Arc::clone(&gate),
        &format!(
            "POST /start HTTP/1.1\r\nHost: {{addr}}\r\nOrigin: http://evil.example\r\nCookie: {cookie}\r\nX-ATLink-CSRF: {csrf}\r\n\r\n"
        ),
    );
    assert_eq!(status, 403);
    let (status, _, body) = resident_exchange(
        gate,
        "GET /dirs HTTP/1.1\r\nHost: {addr}\r\nSec-Fetch-Site: cross-site\r\n\r\n",
    );
    assert_eq!(status, 403);
    assert!(!body.contains("\"dirs\""));
}

#[test]
fn resident_expired_session_and_revision_conflict() {
    use std::sync::atomic::{AtomicU64, Ordering};
    let now = Arc::new(AtomicU64::new(10_000));
    let clock = {
        let now = Arc::clone(&now);
        Arc::new(move || now.load(Ordering::SeqCst)) as Arc<dyn Fn() -> u64 + Send + Sync>
    };
    let auth = ManagementAuth::with_clock(clock);
    let gate = ResidentGate::with_auth(auth);
    let (cookie, _csrf) = pair_resident(&gate);
    now.store(
        10_000 + atlink_cli::control::session::SESSION_TTL_MS + 5,
        Ordering::SeqCst,
    );
    let gate = Arc::new(gate);
    let (status, _, _) = resident_exchange(
        Arc::clone(&gate),
        &format!("GET /status HTTP/1.1\r\nHost: {{addr}}\r\nCookie: {cookie}\r\n\r\n"),
    );
    assert_eq!(status, 401);

    let root = short_live_root("stale");
    let (auth, handle) = spawn_live_host(root.clone());
    wait_live_ipc(&root);
    let gate = Arc::new(ResidentGate::with_auth_and_root(auth, root.clone()));
    let (cookie, csrf) = pair_resident(&gate);
    let (status, _, body) = resident_exchange(
        Arc::clone(&gate),
        &format!(
            "POST /yes HTTP/1.1\r\nHost: {{addr}}\r\nOrigin: http://{{addr}}\r\nCookie: {cookie}\r\nX-ATLink-CSRF: {csrf}\r\nX-ATLink-Revision: 9\r\n\r\n"
        ),
    );
    assert_eq!(status, 409, "{body}");
    assert!(body.contains("revision_conflict"));
    stop_live_host(&root, handle);
}

#[test]
fn resident_duplicate_operation_id_does_not_bump_twice() {
    let root = short_live_root("dup");
    let (auth, handle) = spawn_live_host(root.clone());
    wait_live_ipc(&root);
    let gate = ResidentGate::with_auth_and_root(auth, root.clone());
    let (cookie, csrf) = pair_resident(&gate);
    let gate = Arc::new(gate);
    let (_status, _, body) = resident_exchange(
        Arc::clone(&gate),
        &format!("GET /snapshot HTTP/1.1\r\nHost: {{addr}}\r\nCookie: {cookie}\r\n\r\n"),
    );
    let rev = serde_json::from_str::<serde_json::Value>(&body).unwrap()["revision"]
        .as_u64()
        .unwrap();
    let req = format!(
        "POST /control?op=pause HTTP/1.1\r\nHost: {{addr}}\r\nOrigin: http://{{addr}}\r\nCookie: {cookie}\r\nX-ATLink-CSRF: {csrf}\r\nX-ATLink-Revision: {rev}\r\nX-ATLink-Operation-Id: op-pause-dup\r\n\r\n"
    );
    let (status, _, _) = resident_exchange(Arc::clone(&gate), &req);
    assert_eq!(status, 200);
    let (_status, _, body) = resident_exchange(
        Arc::clone(&gate),
        &format!("GET /snapshot HTTP/1.1\r\nHost: {{addr}}\r\nCookie: {cookie}\r\n\r\n"),
    );
    let after = serde_json::from_str::<serde_json::Value>(&body).unwrap()["revision"]
        .as_u64()
        .unwrap();
    let (status, _, _) = resident_exchange(Arc::clone(&gate), &req);
    assert_eq!(status, 200);
    let (_status, _, body) = resident_exchange(
        gate,
        &format!("GET /snapshot HTTP/1.1\r\nHost: {{addr}}\r\nCookie: {cookie}\r\n\r\n"),
    );
    let again = serde_json::from_str::<serde_json::Value>(&body).unwrap()["revision"]
        .as_u64()
        .unwrap();
    assert_eq!(again, after);
    stop_live_host(&root, handle);
}

#[test]
fn resident_write_uses_service_revision_after_pause() {
    let root = short_live_root("rev");
    let (auth, handle) = spawn_live_host(root.clone());
    wait_live_ipc(&root);
    let gate = ResidentGate::with_auth_and_root(auth, root.clone());
    let (cookie, csrf) = pair_resident(&gate);
    let gate = Arc::new(gate);
    let (_status, _, body) = resident_exchange(
        Arc::clone(&gate),
        &format!("GET /snapshot HTTP/1.1\r\nHost: {{addr}}\r\nCookie: {cookie}\r\n\r\n"),
    );
    let rev = serde_json::from_str::<serde_json::Value>(&body).unwrap()["revision"]
        .as_u64()
        .unwrap();
    let (status, _, body) = resident_exchange(
        Arc::clone(&gate),
        &format!(
            "POST /control?op=pause HTTP/1.1\r\nHost: {{addr}}\r\nOrigin: http://{{addr}}\r\nCookie: {cookie}\r\nX-ATLink-CSRF: {csrf}\r\nX-ATLink-Revision: {rev}\r\nX-ATLink-Operation-Id: pause-rev\r\n\r\n"
        ),
    );
    assert_eq!(status, 200, "{body}");
    let next = rev + 1;
    let (status, _, body) = resident_exchange(
        gate,
        &format!(
            "POST /yes HTTP/1.1\r\nHost: {{addr}}\r\nOrigin: http://{{addr}}\r\nCookie: {cookie}\r\nX-ATLink-CSRF: {csrf}\r\nX-ATLink-Revision: {next}\r\nX-ATLink-Operation-Id: yes-after-pause\r\n\r\n"
        ),
    );
    assert_eq!(
        status, 200,
        "页面写操作必须跟服务修订，不得停在面板本地修订: {body}"
    );
    stop_live_host(&root, handle);
}

#[test]
fn resident_restart_rejects_old_session_and_port_stays_loopback() {
    let gate = ResidentGate::new();
    let (cookie, _) = pair_resident(&gate);
    let restarted = Arc::new(ResidentGate::new());
    let (status, _, _) = resident_exchange(
        restarted,
        &format!("GET /status HTTP/1.1\r\nHost: {{addr}}\r\nCookie: {cookie}\r\n\r\n"),
    );
    assert_eq!(status, 401);
    let listener = bind_panel_listener(0).unwrap();
    let addr = listener.local_addr().unwrap();
    assert!(addr.ip().is_loopback());
    assert_eq!(DEFAULT_PANEL_PORT, 9527);
}

#[test]
fn pairing_response_does_not_put_credentials_in_url() {
    let gate = ResidentGate::new();
    let pairing = gate.auth.begin_pairing().unwrap();
    let req = format!(
        "POST /session HTTP/1.1\r\nHost: {{addr}}\r\nOrigin: http://{{addr}}\r\nAuthorization: Bearer {pairing}\r\n\r\n"
    );
    let (status, head, body) = resident_exchange(Arc::new(gate), &req);
    assert_eq!(status, 200);
    assert!(head.contains("Set-Cookie: atlink_mgmt="));
    assert!(head.contains("HttpOnly"));
    assert!(!head.to_ascii_lowercase().contains("location:"));
    assert!(!body.contains("http://"));
    assert!(!RESIDENT_ENTRY.contains(&pairing));
    assert!(!MANAGE_PAGE.contains(&pairing));
    assert!(!MANAGE_PAGE.contains("pairingToken"));
    assert!(!MANAGE_PAGE.contains("?token="));
    assert!(!PAGE.contains("agentToken"));
    assert!(!PAGE.contains("connectTicket"));
}

#[test]
fn connect_page_selects_agents_by_adapter_id() {
    assert!(PAGE.contains("fetch(\"/agent/\""));
    assert!(PAGE.contains("encodeURIComponent(id)"));
    assert!(PAGE.contains("dataset.adapterId"));
    assert!(!PAGE.contains("\"/agent/\" + index"));
    assert!(!PAGE.contains("/agent/\" + index"));
}

#[test]
fn choose_agent_ignores_list_index_and_matches_adapter_id() {
    let panel = Panel::new();
    choose_agent(&panel, "0");
    {
        let state = panel.state.lock().expect("panel state");
        assert!(state.agent_id.is_empty());
        assert!(state.agent_label.is_empty());
    }
    if let Some(agent) = detect_agents_on_path().into_iter().next() {
        choose_agent(&panel, agent.id);
        let state = panel.state.lock().expect("panel state");
        assert_eq!(state.agent_id, agent.id);
        assert_eq!(state.agent_label, agent.label);
    }
}

#[test]
fn status_json_lists_adapter_ids() {
    let body = status_json(&Panel::new());
    let value: serde_json::Value = serde_json::from_str(&body).unwrap();
    let agents = value["agents"].as_array().expect("agents");
    for agent in agents {
        assert!(agent.get("id").and_then(|v| v.as_str()).is_some());
        assert!(agent.get("label").and_then(|v| v.as_str()).is_some());
    }
}

#[test]
fn manage_page_has_two_mode_choice_and_adapter_ids() {
    assert!(MANAGE_PAGE.contains("后台持续运行（推荐）"));
    assert!(MANAGE_PAGE.contains("仅本次运行"));
    for id in [
        "codex", "claude", "grok", "agy", "gemini", "opencode", "pi", "deepseek", "qoder",
        "minimax", "kimi",
    ] {
        assert!(
            MANAGE_PAGE.contains(&format!("id: \"{id}\"")),
            "missing adapter id {id}"
        );
    }
    assert!(MANAGE_PAGE.contains("adapterId"));
    assert!(MANAGE_PAGE.contains("设置已在其他页面改过，请刷新后再继续。"));
    assert!(MANAGE_PAGE.contains("@media (max-width: 375px)"));
    assert!(MANAGE_PAGE.contains("@media (min-width: 900px)"));
    assert!(!MANAGE_PAGE.contains("agentToken"));
    assert!(!MANAGE_PAGE.contains("?token="));
}

#[test]
fn unpaired_resident_page_does_not_fetch_dirs_or_agents() {
    assert!(!RESIDENT_ENTRY.contains("/dirs"));
    assert!(!RESIDENT_ENTRY.contains("fetch(\"/dirs"));
    assert!(!RESIDENT_ENTRY.contains("/status"));
    assert!(!RESIDENT_ENTRY.contains("/agent/"));
    let gate = Arc::new(ResidentGate::new());
    let (status, _, body) =
        resident_exchange(Arc::clone(&gate), "GET / HTTP/1.1\r\nHost: {addr}\r\n\r\n");
    assert_eq!(status, 200);
    assert!(body.contains("请从本机 ATLink 打开管理页。"));
    assert!(!body.contains("/dirs"));
    assert!(!body.contains("/status"));
    assert!(!body.contains("后台持续运行"));
}

#[test]
fn paired_resident_home_serves_management_demo_without_credentials_in_url() {
    let gate = ResidentGate::new();
    let (cookie, csrf) = pair_resident(&gate);
    let (status, _, body) = resident_exchange(
        Arc::new(gate),
        &format!("GET / HTTP/1.1\r\nHost: {{addr}}\r\nCookie: {cookie}\r\n\r\n"),
    );
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("后台持续运行（推荐）"));
    assert!(body.contains("仅本次运行"));
    assert!(body.contains("adapterId"));
    assert!(body.contains(&csrf));
    assert!(!body.contains("pairingToken"));
    assert!(!body.contains("?token="));
    assert!(body.contains("\"demo\":false"));
    assert!(!body.contains("当前是页面演示"));
}

#[test]
fn unpaired_snapshot_and_control_stay_unauthorized() {
    let gate = Arc::new(ResidentGate::new());
    let (status, _, body) = resident_exchange(
        Arc::clone(&gate),
        "GET /snapshot HTTP/1.1\r\nHost: {addr}\r\n\r\n",
    );
    assert_eq!(status, 401);
    assert!(!body.contains("instances"));
    let (status, _, _) = resident_exchange(
        gate,
        "POST /control?op=pause HTTP/1.1\r\nHost: {addr}\r\nOrigin: http://{addr}\r\n\r\n",
    );
    assert_eq!(status, 401);
}

#[cfg(test)]
fn short_live_root(tag: &str) -> PathBuf {
    let root = PathBuf::from(format!(
        "/tmp/atlw13-{}-{}-{}",
        std::process::id(),
        tag,
        atlink_client::generate_random_hex_id(3).unwrap()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

#[cfg(test)]
fn spawn_live_host(
    root: PathBuf,
) -> (
    atlink_cli::control::ManagementAuth,
    std::thread::JoinHandle<()>,
) {
    let mut options = atlink_cli::service::ServiceOptions::new(root);
    options.skip_panel = true;
    let host = atlink_cli::service::ServiceHost::start(options).expect("start host");
    let auth = host.auth();
    let handle = std::thread::spawn(move || {
        host.serve_until_quit().expect("serve host");
    });
    (auth, handle)
}

#[cfg(test)]
fn wait_live_ipc(root: &Path) {
    let start = std::time::Instant::now();
    let config_root = root
        .canonicalize()
        .unwrap_or_else(|_| root.to_path_buf())
        .to_string_lossy()
        .into_owned();
    while start.elapsed() < std::time::Duration::from_secs(3) {
        if IpcClient::call(
            root,
            &ControlRequest::new(ControlOp::Snapshot, &config_root),
        )
        .is_ok()
        {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    panic!("IPC 未就绪");
}

#[cfg(test)]
fn stop_live_host(root: &Path, handle: std::thread::JoinHandle<()>) {
    let config_root = root.canonicalize().unwrap().to_string_lossy().into_owned();
    let snap = IpcClient::call(
        root,
        &ControlRequest::new(ControlOp::Snapshot, &config_root),
    )
    .unwrap();
    let mut quit = ControlRequest::new(ControlOp::Quit, &config_root);
    quit.expected_revision = Some(snap.revision);
    quit.operation_id = Some("stop-live".into());
    let _ = atlink_cli::control::IpcClient::call(root, &quit);
    let _ = handle.join();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn paired_snapshot_reads_real_service_not_demo() {
    let root = short_live_root("snap");
    let (auth, handle) = spawn_live_host(root.clone());
    wait_live_ipc(&root);
    let gate = ResidentGate::with_auth_and_root(auth, root.clone());
    let (cookie, _) = pair_resident(&gate);
    let gate = Arc::new(gate);
    let (status, _, body) = resident_exchange(
        Arc::clone(&gate),
        &format!("GET /snapshot HTTP/1.1\r\nHost: {{addr}}\r\nCookie: {cookie}\r\n\r\n"),
    );
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("\"actualState\""), "{body}");
    assert!(body.contains("\"paused\""), "{body}");
    assert!(body.contains("\"generation\""), "{body}");
    assert!(!body.contains("书房的电脑"), "{body}");
    assert!(!body.contains("a***@example.com"), "{body}");
    stop_live_host(&root, handle);
}

#[test]
fn paired_pause_uses_revision_and_stale_revision_asks_refresh() {
    let root = short_live_root("pause");
    let (auth, handle) = spawn_live_host(root.clone());
    wait_live_ipc(&root);
    let gate = ResidentGate::with_auth_and_root(auth, root.clone());
    let (cookie, csrf) = pair_resident(&gate);
    let gate = Arc::new(gate);
    let (status, _, body) = resident_exchange(
        Arc::clone(&gate),
        &format!("GET /snapshot HTTP/1.1\r\nHost: {{addr}}\r\nCookie: {cookie}\r\n\r\n"),
    );
    assert_eq!(status, 200, "{body}");
    let snap: serde_json::Value = serde_json::from_str(&body).unwrap();
    let rev = snap["revision"].as_u64().unwrap();
    let (status, _, body) = resident_exchange(
        Arc::clone(&gate),
        &format!(
            "POST /control?op=pause HTTP/1.1\r\nHost: {{addr}}\r\nOrigin: http://{{addr}}\r\nCookie: {cookie}\r\nX-ATLink-CSRF: {csrf}\r\nX-ATLink-Revision: {rev}\r\nX-ATLink-Operation-Id: pause-live\r\n\r\n"
        ),
    );
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("\"paused\":true"), "{body}");
    let (status, _, body) = resident_exchange(
        Arc::clone(&gate),
        &format!(
            "POST /control?op=start HTTP/1.1\r\nHost: {{addr}}\r\nOrigin: http://{{addr}}\r\nCookie: {cookie}\r\nX-ATLink-CSRF: {csrf}\r\nX-ATLink-Revision: {rev}\r\nX-ATLink-Operation-Id: stale-start\r\n\r\n"
        ),
    );
    assert_eq!(status, 409, "{body}");
    assert!(body.contains("revision_conflict"), "{body}");
    stop_live_host(&root, handle);
}

#[test]
fn paired_jobs_without_instance_key_do_not_guess() {
    let root = short_live_root("jobs");
    std::fs::create_dir_all(root.join("instances").join("inst-a")).unwrap();
    std::fs::create_dir_all(root.join("instances").join("inst-b")).unwrap();
    let (auth, handle) = spawn_live_host(root.clone());
    wait_live_ipc(&root);
    let gate = ResidentGate::with_auth_and_root(auth, root.clone());
    let (cookie, csrf) = pair_resident(&gate);
    let gate = Arc::new(gate);
    let (_status, _, snap) = resident_exchange(
        Arc::clone(&gate),
        &format!("GET /snapshot HTTP/1.1\r\nHost: {{addr}}\r\nCookie: {cookie}\r\n\r\n"),
    );
    let rev = serde_json::from_str::<serde_json::Value>(&snap).unwrap()["revision"]
        .as_u64()
        .unwrap();
    let (status, _, body) = resident_exchange(
        gate,
        &format!(
            "POST /jobs/list HTTP/1.1\r\nHost: {{addr}}\r\nOrigin: http://{{addr}}\r\nCookie: {cookie}\r\nX-ATLink-CSRF: {csrf}\r\nX-ATLink-Revision: {rev}\r\nX-ATLink-Operation-Id: jobs-need-key\r\n\r\n"
        ),
    );
    assert_eq!(status, 400, "{body}");
    assert!(body.contains("instance_key_required"), "{body}");
    stop_live_host(&root, handle);
}

#[test]
fn paired_jobs_write_requires_revision_and_operation_id() {
    let root = short_live_root("jobrev");
    let (auth, handle) = spawn_live_host(root.clone());
    wait_live_ipc(&root);
    let gate = ResidentGate::with_auth_and_root(auth, root.clone());
    let (cookie, csrf) = pair_resident(&gate);
    let gate = Arc::new(gate);
    let (status, _, body) = resident_exchange(
        Arc::clone(&gate),
        &format!(
            "POST /jobs/list HTTP/1.1\r\nHost: {{addr}}\r\nOrigin: http://{{addr}}\r\nCookie: {cookie}\r\nX-ATLink-CSRF: {csrf}\r\n\r\n"
        ),
    );
    assert_eq!(status, 400, "{body}");
    assert!(
        body.contains("revision_required") || body.contains("operation_required"),
        "{body}"
    );
    let (_status, _, snap) = resident_exchange(
        Arc::clone(&gate),
        &format!("GET /snapshot HTTP/1.1\r\nHost: {{addr}}\r\nCookie: {cookie}\r\n\r\n"),
    );
    let rev = serde_json::from_str::<serde_json::Value>(&snap).unwrap()["revision"]
        .as_u64()
        .unwrap();
    let (status, _, body) = resident_exchange(
        Arc::clone(&gate),
        &format!(
            "POST /jobs/pause/task-1/1 HTTP/1.1\r\nHost: {{addr}}\r\nOrigin: http://{{addr}}\r\nCookie: {cookie}\r\nX-ATLink-CSRF: {csrf}\r\nX-ATLink-Revision: {rev}\r\n\r\n"
        ),
    );
    assert_eq!(status, 400, "{body}");
    assert!(body.contains("operation_required"), "{body}");
    let req = format!(
        "POST /jobs/pause/task-1/1 HTTP/1.1\r\nHost: {{addr}}\r\nOrigin: http://{{addr}}\r\nCookie: {cookie}\r\nX-ATLink-CSRF: {csrf}\r\nX-ATLink-Revision: {rev}\r\nX-ATLink-Operation-Id: job-pause-dup\r\n\r\n"
    );
    let (first_status, _, first_body) = resident_exchange(Arc::clone(&gate), &req);
    // 推进服务修订：没有去重缓存时，原样重发会变成 409。
    let (bumped, _, body) = resident_exchange(
        Arc::clone(&gate),
        &format!(
            "POST /control?op=pause HTTP/1.1\r\nHost: {{addr}}\r\nOrigin: http://{{addr}}\r\nCookie: {cookie}\r\nX-ATLink-CSRF: {csrf}\r\nX-ATLink-Revision: {rev}\r\nX-ATLink-Operation-Id: job-bump\r\n\r\n"
        ),
    );
    assert_eq!(bumped, 200, "{body}");
    let (second_status, _, second_body) = resident_exchange(gate, &req);
    assert_eq!(second_status, first_status, "{second_body}");
    assert_eq!(second_body, first_body);
    stop_live_host(&root, handle);
}

#[test]
fn paired_update_check_does_not_claim_installed() {
    let root = short_live_root("upd");
    let (auth, handle) = spawn_live_host(root.clone());
    wait_live_ipc(&root);
    let gate = ResidentGate::with_auth_and_root(auth, root.clone());
    let (cookie, csrf) = pair_resident(&gate);
    let gate = Arc::new(gate);
    let (_status, _, body) = resident_exchange(
        Arc::clone(&gate),
        &format!("GET /snapshot HTTP/1.1\r\nHost: {{addr}}\r\nCookie: {cookie}\r\n\r\n"),
    );
    let snap: serde_json::Value = serde_json::from_str(&body).unwrap();
    let rev = snap["revision"].as_u64().unwrap();
    let (status, _, body) = resident_exchange(
        gate,
        &format!(
            "POST /control?op=update&action=check HTTP/1.1\r\nHost: {{addr}}\r\nOrigin: http://{{addr}}\r\nCookie: {cookie}\r\nX-ATLink-CSRF: {csrf}\r\nX-ATLink-Revision: {rev}\r\nX-ATLink-Operation-Id: upd-check\r\n\r\n"
        ),
    );
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("\"installed\":false"), "{body}");
    assert!(!body.contains("\"installed\":true"), "{body}");
    stop_live_host(&root, handle);
}

#[test]
#[ignore]
fn w13_hold_paired_page_for_browser() {
    let root = short_live_root("browser");
    seed_browser_instances(&root);
    let (auth, handle) = spawn_live_host(root.clone());
    wait_live_ipc(&root);
    let listener = bind_panel_listener(0).unwrap();
    let addr = listener.local_addr().unwrap();
    let panel = Arc::new(Panel::new());
    let gate = Arc::new(ResidentGate::with_auth_and_root(auth, root.clone()));
    std::thread::spawn(move || {
        let _ = serve_resident_panel_on(listener, panel, gate);
    });
    let wake = ControlRequest::new(
        ControlOp::Wake,
        root.canonicalize().unwrap().to_string_lossy().as_ref(),
    );
    let _ = IpcClient::call(&root, &wake);
    let url = format!("http://{addr}/");
    std::fs::write("/tmp/atlw13-browser.url", &url).unwrap();
    println!("W13_BROWSER_URL={url}");
    std::thread::sleep(std::time::Duration::from_secs(180));
    stop_live_host(&root, handle);
}

#[cfg(test)]
fn seed_browser_instances(root: &Path) {
    for (key, adapter) in [("inst-a", "codex"), ("inst-b", "claude")] {
        let dir = root.join("instances").join(key);
        std::fs::create_dir_all(&dir).unwrap();
        let spec_dir = root.join("runtime").join("workers").join(key);
        std::fs::create_dir_all(&spec_dir).unwrap();
        let project = root
            .join("项目")
            .join("很长的中文文件夹名称用于检查换行是否正常");
        std::fs::create_dir_all(&project).unwrap();
        let spec = serde_json::json!({
            "projectId": "default",
            "projectDir": project.to_string_lossy(),
            "command": "python3",
            "args": [],
            "instanceKey": key,
            "adapterId": adapter
        });
        std::fs::write(spec_dir.join("worker-spec.json"), spec.to_string()).unwrap();
    }
}

#[test]
fn manage_page_live_script_reads_snapshot_and_instance_key() {
    assert!(MANAGE_PAGE.contains("/snapshot"));
    assert!(MANAGE_PAGE.contains("/control?op="));
    assert!(MANAGE_PAGE.contains("instanceKey"));
    assert!(MANAGE_PAGE.contains("installed === true"));
    assert!(MANAGE_PAGE.contains("默认保留本机数据"));
    assert!(MANAGE_PAGE.contains("退出 ATLink"));
}

const MAX_REQUEST_BYTES: usize = 64 * 1024;

fn read_http_request<R: Read>(reader: &mut R) -> std::io::Result<Option<String>> {
    let mut buf = Vec::with_capacity(2048);
    let mut chunk = [0_u8; 1024];
    while buf.len() < MAX_REQUEST_BYTES {
        let max_read = chunk.len().min(MAX_REQUEST_BYTES - buf.len());
        let got = reader.read(&mut chunk[..max_read])?;
        if got == 0 {
            return Ok(None);
        }
        buf.extend_from_slice(&chunk[..got]);
        if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let headers = String::from_utf8_lossy(&buf[..end]);
            if header_value(&headers, "transfer-encoding").is_some() {
                return Ok(None);
            }
            let Ok(size) = header_value(&headers, "content-length")
                .unwrap_or("0")
                .parse::<usize>()
            else {
                return Ok(None);
            };
            if size > MAX_REQUEST_BYTES - end - 4 {
                return Ok(None);
            }
            let total = end + 4 + size;
            if buf.len() >= total {
                return Ok(String::from_utf8(buf[..total].to_vec()).ok());
            }
        }
    }
    Ok(None)
}

fn panel_job_dir(query: &str) -> Option<std::path::PathBuf> {
    let root = crate::default_state_dir();
    let Some(key) =
        query_value(query, "instanceKey").or_else(|| query_value(query, "instance_key"))
    else {
        return Some(root);
    };
    atlink_client::instance_dir(&root, &key).ok()
}

fn dispatch_panel_task(state: &PanelState, action: &str, query: &str) -> Option<serde_json::Value> {
    if state.phase != "running" {
        return None;
    }
    let dir = panel_job_dir(query)?;
    match state.task_agent? {
        TaskAgent::Codex => atlink_cli::codex::panel_tasks(&dir, &state.project_dir, action),
        TaskAgent::Claude => atlink_cli::claude::panel_tasks(&dir, &state.project_dir, action),
        TaskAgent::Grok => atlink_cli::grok::panel_tasks(&dir, &state.project_dir, action),
        TaskAgent::Antigravity => {
            atlink_cli::antigravity::panel_tasks(&dir, &state.project_dir, action)
        }
        TaskAgent::Gemini => atlink_cli::gemini::panel_tasks(&dir, &state.project_dir, action),
        TaskAgent::OpenCode => atlink_cli::opencode::panel_tasks(&dir, &state.project_dir, action),
        TaskAgent::Pi => atlink_cli::pi::panel_tasks(&dir, &state.project_dir, action),
        TaskAgent::DeepSeek => atlink_cli::deepseek::panel_tasks(&dir, &state.project_dir, action),
        TaskAgent::Qoder => atlink_cli::qoder::panel_tasks(&dir, &state.project_dir, action),
        TaskAgent::MiniMax => atlink_cli::minimax::panel_tasks(&dir, &state.project_dir, action),
        TaskAgent::Kimi => atlink_cli::kimi::panel_tasks(&dir, &state.project_dir, action),
    }
    .ok()
}

fn handle_temporary(
    mut stream: TcpStream,
    panel: Arc<Panel>,
    auth: atlink_cli::control::ManagementAuth,
) -> std::io::Result<()> {
    stream.set_read_timeout(Some(std::time::Duration::from_secs(3)))?;
    let Some(req) = read_http_request(&mut stream)? else {
        return Ok(());
    };
    let first = req.lines().next().unwrap_or("");
    let (method, raw_path) = split_request(first);
    let (path, query) = split_path_query(raw_path);
    let addr = stream.local_addr()?.to_string();
    match authorize_resident(&req, method, path, &addr, &auth) {
        AuthDecision::Deny { status, error } => write_json_status(
            &mut stream,
            status,
            reason_phrase(status),
            &format!("{{\"ok\":false,\"error\":\"{error}\"}}"),
        ),
        AuthDecision::AllowPublic => route_temporary_public(&mut stream, method, path, &req, &auth),
        AuthDecision::AllowPairing => finish_pairing_auth(&mut stream, &auth, &req),
        AuthDecision::AllowSession { .. } => route_request(&mut stream, panel, method, path, query),
    }
}

fn route_temporary_public(
    stream: &mut TcpStream,
    method: &str,
    path: &str,
    req: &str,
    auth: &atlink_cli::control::ManagementAuth,
) -> std::io::Result<()> {
    match (method, path) {
        ("GET", "/") => {
            if let Some(session) = lookup_session(req, auth) {
                let page = connect_page_html(&session.csrf);
                return write_response(stream, "text/html; charset=utf-8", &page);
            }
            write_response(stream, "text/html; charset=utf-8", RESIDENT_ENTRY)
        }
        ("GET", "/favicon.svg") => write_response(
            stream,
            "image/svg+xml",
            include_str!("../assets/favicon.svg"),
        ),
        ("GET", "/favicon.ico") => write_bytes(
            stream,
            "image/x-icon",
            include_bytes!("../assets/favicon.ico"),
        ),
        _ => write_json_status(
            stream,
            403,
            "Forbidden",
            "{\"ok\":false,\"error\":\"forbidden\"}",
        ),
    }
}

fn lookup_session(
    req: &str,
    auth: &atlink_cli::control::ManagementAuth,
) -> Option<atlink_cli::control::session::SessionRecord> {
    let token = request_session_token(req)?;
    auth.lookup(token).ok()
}

fn connect_page_html(csrf: &str) -> String {
    let boot = format!(
        "window.ATLINK_BOOT = {{\"csrf\":{}}};",
        serde_json::to_string(csrf).unwrap_or_else(|_| "\"\"".into())
    );
    PAGE.replace("/*ATLINK_BOOT*/", &boot)
}

fn handle_resident(
    mut stream: TcpStream,
    panel: Arc<Panel>,
    gate: Arc<ResidentGate>,
) -> std::io::Result<()> {
    stream.set_read_timeout(Some(std::time::Duration::from_secs(3)))?;
    let Some(req) = read_http_request(&mut stream)? else {
        return Ok(());
    };
    let first = req.lines().next().unwrap_or("");
    let (method, raw_path) = split_request(first);
    let (path, query) = split_path_query(raw_path);
    let addr = stream.local_addr()?.to_string();
    match authorize_resident(&req, method, path, &addr, &gate.auth) {
        AuthDecision::Deny { status, error } => write_json_status(
            &mut stream,
            status,
            reason_phrase(status),
            &format!("{{\"ok\":false,\"error\":\"{error}\"}}"),
        ),
        AuthDecision::AllowPublic => route_resident_public(&mut stream, method, path, &req, &gate),
        AuthDecision::AllowPairing => finish_pairing(&mut stream, &gate, &req),
        AuthDecision::AllowSession { .. } => {
            route_resident_session(&mut stream, panel, gate, &req, method, path, query)
        }
    }
}

fn route_request(
    stream: &mut TcpStream,
    panel: Arc<Panel>,
    method: &str,
    path: &str,
    query: &str,
) -> std::io::Result<()> {
    const JSON: &str = "application/json; charset=utf-8";
    if method == "POST"
        && let Some(action) = path.strip_prefix("/jobs/")
    {
        let state = panel.state.lock().expect("panel state").clone();
        let body = dispatch_panel_task(&state, action, query)
            .unwrap_or_default()
            .to_string();
        return write_response(stream, JSON, &body);
    }
    match (method, path) {
        ("GET", "/") => write_response(stream, "text/html; charset=utf-8", PAGE),
        ("GET", "/favicon.svg") => write_response(
            stream,
            "image/svg+xml",
            include_str!("../assets/favicon.svg"),
        ),
        ("GET", "/favicon.ico") => write_bytes(
            stream,
            "image/x-icon",
            include_bytes!("../assets/favicon.ico"),
        ),
        ("GET", "/status") => write_response(stream, JSON, &status_json(&panel)),
        ("GET", "/dirs") => write_response(stream, JSON, &dirs_json(&panel, query)),
        ("POST", "/folder") => write_response(stream, JSON, &choose_folder(&panel, query)),
        ("POST", p) if p.starts_with("/agent/") => {
            choose_agent(&panel, &percent_decode(p.trim_start_matches("/agent/")));
            write_response(stream, JSON, "{\"ok\":true}")
        }
        ("POST", "/start") => {
            start_connect(panel);
            write_response(stream, JSON, "{\"ok\":true}")
        }
        ("POST", "/yes") => {
            answer(&panel, true);
            write_response(stream, JSON, "{\"ok\":true}")
        }
        ("POST", "/no") => {
            answer(&panel, false);
            write_response(stream, JSON, "{\"ok\":true}")
        }
        _ => write_response(stream, "text/plain; charset=utf-8", "not found"),
    }
}

fn route_resident_public(
    stream: &mut TcpStream,
    method: &str,
    path: &str,
    req: &str,
    gate: &ResidentGate,
) -> std::io::Result<()> {
    match (method, path) {
        ("GET", "/") => {
            if let Some(session) = resident_session(req, gate) {
                let page = management_page_html(&session.csrf, live_page_revision(gate));
                return write_response(stream, "text/html; charset=utf-8", &page);
            }
            write_response(stream, "text/html; charset=utf-8", RESIDENT_ENTRY)
        }
        ("GET", "/favicon.svg") => write_response(
            stream,
            "image/svg+xml",
            include_str!("../assets/favicon.svg"),
        ),
        ("GET", "/favicon.ico") => write_bytes(
            stream,
            "image/x-icon",
            include_bytes!("../assets/favicon.ico"),
        ),
        _ => write_json_status(
            stream,
            403,
            "Forbidden",
            "{\"ok\":false,\"error\":\"forbidden\"}",
        ),
    }
}

fn finish_pairing(stream: &mut TcpStream, gate: &ResidentGate, req: &str) -> std::io::Result<()> {
    finish_pairing_auth(stream, &gate.auth, req)
}

fn finish_pairing_auth(
    stream: &mut TcpStream,
    auth: &atlink_cli::control::ManagementAuth,
    req: &str,
) -> std::io::Result<()> {
    let Some(token) = pairing_secret(req) else {
        return write_json_status(
            stream,
            401,
            "Unauthorized",
            "{\"ok\":false,\"error\":\"pairing_required\"}",
        );
    };
    let claimed = auth.claim_pairing_token(token);
    let Ok(session) = claimed else {
        return write_json_status(
            stream,
            401,
            "Unauthorized",
            "{\"ok\":false,\"error\":\"pairing_required\"}",
        );
    };
    let body = serde_json::json!({
        "ok": true,
        "csrfToken": session.csrf,
        "expiresAtMs": session.expires_at_ms,
    })
    .to_string();
    let extra = format!("Set-Cookie: {}\r\n", cookie_header(&session));
    write_http(
        stream,
        200,
        "OK",
        "application/json; charset=utf-8",
        &extra,
        body.as_bytes(),
    )
}

fn route_resident_session(
    stream: &mut TcpStream,
    panel: Arc<Panel>,
    gate: Arc<ResidentGate>,
    req: &str,
    method: &str,
    path: &str,
    query: &str,
) -> std::io::Result<()> {
    if is_live_manage_route(method, path) {
        return route_resident_live(stream, &gate, &panel, req, method, path, query);
    }
    if method == "POST"
        && let Err((status, body)) = reject_stale_service_revision(&gate, req)
    {
        return write_json_status(stream, status, reason_phrase(status), &body);
    }
    route_request(stream, panel, method, path, query)
}

fn reject_stale_service_revision(gate: &ResidentGate, req: &str) -> Result<(), (u16, String)> {
    let current = live_service_revision(gate)?;
    if let Err(err) = check_revision(req, current) {
        let status = if err.code == "revision_conflict" {
            409
        } else {
            400
        };
        return Err((
            status,
            format!(
                "{{\"ok\":false,\"error\":\"{}\",\"revision\":{current}}}",
                err.code
            ),
        ));
    }
    Ok(())
}

fn split_request(line: &str) -> (&str, &str) {
    let mut parts = line.split_whitespace();
    (parts.next().unwrap_or(""), parts.next().unwrap_or(""))
}

fn write_response(stream: &mut TcpStream, content_type: &str, body: &str) -> std::io::Result<()> {
    write_bytes(stream, content_type, body.as_bytes())
}

fn write_bytes(stream: &mut TcpStream, content_type: &str, body: &[u8]) -> std::io::Result<()> {
    write_http(stream, 200, "OK", content_type, "", body)
}

fn write_json_status(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    body: &str,
) -> std::io::Result<()> {
    write_http(
        stream,
        status,
        reason,
        "application/json; charset=utf-8",
        "",
        body.as_bytes(),
    )
}

fn write_http(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    content_type: &str,
    extra_headers: &str,
    body: &[u8],
) -> std::io::Result<()> {
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Frame-Options: DENY\r\nConnection: close\r\n{extra_headers}\r\n",
        body.len()
    );
    stream.write_all(response.as_bytes())?;
    stream.write_all(body)
}

fn reason_phrase(status: u16) -> &'static str {
    match status {
        401 => "Unauthorized",
        403 => "Forbidden",
        405 => "Method Not Allowed",
        409 => "Conflict",
        _ => "Error",
    }
}

fn status_json(panel: &Panel) -> String {
    let state = panel.state.lock().expect("panel state");
    serde_json::json!({
        "phase": state.phase,
        "codexTasks":state.task_agent.is_some(),
        "message": state.message,
        "userCode": state.user_code,
        "confirmUrl": state.confirm_url,
        "shortSas": state.short_sas,
        "projectDir": state.project_dir,
        "agentId": state.agent_id,
        "agentLabel": state.agent_label,
        "agents": agent_choices(),
    })
    .to_string()
}

fn agent_choices() -> Vec<serde_json::Value> {
    detect_agents_on_path()
        .into_iter()
        .map(|agent| serde_json::json!({ "id": agent.id, "label": agent.label }))
        .collect()
}

fn resident_session(
    req: &str,
    gate: &ResidentGate,
) -> Option<atlink_cli::control::session::SessionRecord> {
    let token = request_session_token(req)?;
    gate.auth.lookup(token).ok()
}

fn request_session_token(req: &str) -> Option<&str> {
    if let Some(cookie) = atlink_cli::control::http_auth::header_value(req, "Cookie")
        && let Some(token) = parse_cookie(cookie, SESSION_COOKIE)
    {
        return Some(token);
    }
    pairing_secret(req)
}

fn management_page_html(csrf: &str, revision: u64) -> String {
    let boot = format!(
        "window.ATLINK_BOOT = {{\"demo\":false,\"csrf\":{},\"revision\":{revision}}};",
        serde_json::to_string(csrf).unwrap_or_else(|_| "\"\"".into())
    );
    MANAGE_PAGE.replace("/*ATLINK_BOOT*/", &boot)
}

fn live_page_revision(gate: &ResidentGate) -> u64 {
    live_service_revision(gate).unwrap_or(1)
}

fn live_service_revision(gate: &ResidentGate) -> Result<u64, (u16, String)> {
    live_snapshot_value(gate)?
        .get("revision")
        .and_then(|v| v.as_u64())
        .ok_or((
            503,
            "{\"ok\":false,\"error\":\"service_unavailable\"}".into(),
        ))
}

fn is_live_manage_route(method: &str, path: &str) -> bool {
    matches!(
        (method, path),
        ("GET", "/snapshot")
            | ("POST", "/diagnose")
            | ("POST", "/control")
            | ("POST", "/bind/start")
    ) || path.starts_with("/jobs/")
}

fn route_resident_live(
    stream: &mut TcpStream,
    gate: &ResidentGate,
    panel: &Arc<Panel>,
    req: &str,
    method: &str,
    path: &str,
    query: &str,
) -> std::io::Result<()> {
    match (method, path) {
        ("GET", "/snapshot") => write_live_snapshot(stream, gate),
        ("POST", "/diagnose") => {
            let id = query_value(query, "adapterId").unwrap_or_default();
            let value = match atlink_cli::service::diagnose(&id) {
                Ok(version) => serde_json::json!({"version":version}),
                Err(code) => serde_json::json!({"code":code}),
            };
            write_response(
                stream,
                "application/json; charset=utf-8",
                &value.to_string(),
            )
        }
        ("POST", "/control") => write_live_control(stream, gate, req, query),
        ("POST", "/bind/start") => write_live_bind_start(stream, gate, panel, query),
        ("POST", _) if path.starts_with("/jobs/") => {
            write_live_jobs(stream, gate, req, path, query)
        }
        _ => write_json_status(
            stream,
            405,
            "Method Not Allowed",
            "{\"ok\":false,\"error\":\"method_not_allowed\"}",
        ),
    }
}

fn write_live_bind_start(
    stream: &mut TcpStream,
    gate: &ResidentGate,
    panel: &Arc<Panel>,
    query: &str,
) -> std::io::Result<()> {
    match live_bind_start(gate, panel, query) {
        Ok(body) => write_response(stream, "application/json; charset=utf-8", &body),
        Err((status, message)) => write_json_status(
            stream,
            status,
            reason_phrase(status),
            &serde_json::json!({"ok": false, "error": message}).to_string(),
        ),
    }
}

fn write_live_snapshot(stream: &mut TcpStream, gate: &ResidentGate) -> std::io::Result<()> {
    match live_snapshot_value(gate) {
        Ok(value) => write_response(
            stream,
            "application/json; charset=utf-8",
            &value.to_string(),
        ),
        Err((status, body)) => write_json_status(stream, status, reason_phrase(status), &body),
    }
}

fn live_snapshot_value(gate: &ResidentGate) -> Result<serde_json::Value, (u16, String)> {
    let root = live_root(gate)?;
    let resp = ipc_call(
        root,
        ControlOp::Snapshot,
        None,
        None,
        None,
        serde_json::Value::Null,
    )?;
    if !resp.ok {
        return Err((
            503,
            format!(
                "{{\"ok\":false,\"error\":\"{}\"}}",
                resp.error.unwrap_or_else(|| "snapshot_failed".into())
            ),
        ));
    }
    Ok(enrich_snapshot(
        root,
        resp.revision,
        resp.generation,
        resp.result,
    ))
}

fn live_root(gate: &ResidentGate) -> Result<&Path, (u16, String)> {
    gate.config_root.as_deref().ok_or((
        503,
        "{\"ok\":false,\"error\":\"service_unavailable\"}".into(),
    ))
}

fn ipc_call(
    root: &Path,
    op: ControlOp,
    operation_id: Option<String>,
    expected_revision: Option<u64>,
    instance_key: Option<String>,
    payload: serde_json::Value,
) -> Result<atlink_cli::control::ControlResponse, (u16, String)> {
    let config_root = root
        .canonicalize()
        .unwrap_or_else(|_| root.to_path_buf())
        .to_string_lossy()
        .into_owned();
    let mut req = ControlRequest::new(op, config_root);
    req.protocol = CONTROL_PROTOCOL.into();
    req.operation_id = operation_id;
    req.expected_revision = expected_revision;
    req.instance_key = instance_key.filter(|key| !key.is_empty());
    req.payload = payload;
    IpcClient::call(root, &req)
        .map_err(|err| (503, format!("{{\"ok\":false,\"error\":\"{}\"}}", err.code)))
}

fn enrich_snapshot(
    root: &Path,
    revision: u64,
    generation: u64,
    result: Option<serde_json::Value>,
) -> serde_json::Value {
    let mut value = result.unwrap_or_else(|| serde_json::json!({}));
    value["ok"] = serde_json::json!(true);
    value["revision"] = serde_json::json!(revision);
    value["generation"] = serde_json::json!(generation);
    value["version"] = serde_json::json!(env!("CARGO_PKG_VERSION"));
    value["update"] = read_update_journal_snapshot(root);
    value["autoUpdate"] =
        serde_json::json!(atlink_cli::update::load_update_prefs(root).auto_update);
    value["updateCheck"] =
        atlink_cli::update::update_check_snapshot(root, env!("CARGO_PKG_VERSION"));
    value["agents"] = serde_json::json!(agent_choices());
    value["projects"] = project_map(root, &value);
    enrich_instance_settings(root, &mut value);
    value["computer"] = serde_json::json!(
        std::fs::read_to_string(root.join("computer-label")).unwrap_or_else(|_| computer_label())
    );
    value["account"] = serde_json::json!(account_label(root));
    value["bound"] = serde_json::json!(device_bound(root));
    value
}

fn enrich_instance_settings(root: &Path, value: &mut serde_json::Value) {
    let Some(instances) = value["instances"].as_array_mut() else {
        return;
    };
    for item in instances {
        let Some(key) = item["instanceKey"].as_str() else {
            continue;
        };
        let Ok(dir) = atlink_client::instance_dir(root, key) else {
            continue;
        };
        let Some(spec) = atlink_cli::service::load_instance_spec(root, key) else {
            continue;
        };
        item["grants"] = serde_json::json!(spec.grants());
        item["approvalTimeoutSecs"] = serde_json::json!(spec.approval_timeout_secs);
        item["assistantAlias"] = serde_json::json!(spec.assistant_alias);
        item["diagnostic"] = serde_json::json!(atlink_cli::service::last_diagnostic(&dir, &spec));
        if item["workerPid"].is_number() {
            item["pendingApproval"] = atlink_cli::service::pending_approval(&dir);
        }
    }
}

fn read_update_journal_snapshot(root: &Path) -> serde_json::Value {
    let path = root.join("recovery").join("update-journal.json");
    if !path.is_file() {
        return serde_json::Value::Null;
    }
    read_json_file(&path).unwrap_or(serde_json::Value::Null)
}

fn project_map(root: &Path, snapshot: &serde_json::Value) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    if let Some(spec) = read_json_file(&root.join("runtime").join("worker-spec.json"))
        && let Some(dir) = spec.get("projectDir").and_then(|v| v.as_str())
    {
        map.insert(String::new(), serde_json::json!(dir));
    }
    if let Some(items) = snapshot.get("instances").and_then(|v| v.as_array()) {
        for item in items {
            let Some(key) = item.get("instanceKey").and_then(|v| v.as_str()) else {
                continue;
            };
            if let Some(dir) = instance_project_dir(root, key) {
                map.insert(key.to_string(), serde_json::json!(dir));
            }
        }
    }
    serde_json::Value::Object(map)
}

fn instance_project_dir(root: &Path, key: &str) -> Option<String> {
    let path = root
        .join("runtime")
        .join("workers")
        .join(key)
        .join("worker-spec.json");
    read_json_file(&path)?
        .get("projectDir")
        .and_then(|v| v.as_str())
        .map(str::to_string)
}

fn read_json_file(path: &Path) -> Option<serde_json::Value> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

pub(crate) fn computer_label() -> String {
    std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "这台电脑".into())
}

fn device_bound(root: &Path) -> bool {
    atlink_client::DeviceRegistrationRecord::load_from_state_dir(root)
        .is_ok_and(|device| !device.unbound)
}

fn account_label(root: &Path) -> String {
    if device_bound(root) {
        "已绑定这台电脑".into()
    } else {
        "尚未绑定".into()
    }
}

fn write_live_control(
    stream: &mut TcpStream,
    gate: &ResidentGate,
    req: &str,
    query: &str,
) -> std::io::Result<()> {
    match live_control_response(gate, req, query) {
        Ok((status, body)) => {
            if status == 200 {
                write_response(stream, "application/json; charset=utf-8", &body)
            } else {
                write_json_status(stream, status, reason_phrase(status), &body)
            }
        }
        Err((status, body)) => write_json_status(stream, status, reason_phrase(status), &body),
    }
}

fn live_control_response(
    gate: &ResidentGate,
    req: &str,
    query: &str,
) -> Result<(u16, String), (u16, String)> {
    let root = live_root(gate)?;
    let op = parse_control_op(query_value(query, "op").as_deref())?;
    let operation_id = required_header(req, OPERATION_HEADER, "operation_required")?;
    let revision = required_revision(req)?;
    let instance_key = query_value(query, "instanceKey");
    let body = req
        .split_once("\r\n\r\n")
        .map(|(_, body)| body)
        .unwrap_or("");
    let payload = if op == ControlOp::Configure && !body.is_empty() {
        serde_json::from_str::<serde_json::Value>(body)
            .ok()
            .filter(|v| v["action"].is_string())
            .ok_or((
                400,
                serde_json::json!({"error":"invalid_settings"}).to_string(),
            ))?
    } else {
        control_payload(op, query)
    };
    let resp = ipc_call(
        root,
        op,
        Some(operation_id),
        Some(revision),
        instance_key,
        payload,
    )?;
    Ok(control_http_body(resp))
}

fn parse_control_op(raw: Option<&str>) -> Result<ControlOp, (u16, String)> {
    match raw {
        Some("pause") => Ok(ControlOp::Pause),
        Some("start") => Ok(ControlOp::Start),
        Some("quit") => Ok(ControlOp::Quit),
        Some("update") => Ok(ControlOp::Update),
        Some("snapshot") => Ok(ControlOp::Snapshot),
        Some("configure") => Ok(ControlOp::Configure),
        _ => Err((400, "{\"ok\":false,\"error\":\"unknown_op\"}".into())),
    }
}

fn required_header(req: &str, name: &str, error: &str) -> Result<String, (u16, String)> {
    header_value(req, name)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .ok_or((400, format!("{{\"ok\":false,\"error\":\"{error}\"}}")))
}

fn required_revision(req: &str) -> Result<u64, (u16, String)> {
    let raw = required_header(req, REVISION_HEADER, "revision_required")?;
    raw.parse()
        .map_err(|_| (400, "{\"ok\":false,\"error\":\"invalid_revision\"}".into()))
}

fn control_payload(op: ControlOp, query: &str) -> serde_json::Value {
    if op == ControlOp::Configure {
        return serde_json::json!({
            "adapterId": query_value(query, "adapterId").unwrap_or_default(),
            "enabled": query_value(query, "enabled").as_deref() != Some("false"),
            "projectId": query_value(query, "projectId").unwrap_or_else(|| "default".into()),
            "projectDir": query_value(query, "projectDir").unwrap_or_default(),
            "allowLoopback": false,
        });
    }
    if op != ControlOp::Update {
        return serde_json::Value::Null;
    }
    let action = query_value(query, "action").unwrap_or_else(|| "check".into());
    if action == "setAutoUpdate" {
        let enabled = match query_value(query, "autoUpdate").as_deref() {
            Some("true") => Some(true),
            Some("false") => Some(false),
            _ => None,
        };
        return match enabled {
            Some(flag) => serde_json::json!({ "action": action, "autoUpdate": flag }),
            None => serde_json::json!({ "action": action }),
        };
    }
    serde_json::json!({ "action": action })
}

fn control_http_body(resp: atlink_cli::control::ControlResponse) -> (u16, String) {
    let status = if resp.ok {
        200
    } else if resp.error.as_deref() == Some("revision_conflict") {
        409
    } else {
        400
    };
    let body = serde_json::json!({
        "ok": resp.ok,
        "revision": resp.revision,
        "generation": resp.generation,
        "operationId": resp.operation_id,
        "error": resp.error,
        "result": resp.result,
    })
    .to_string();
    (status, body)
}

fn write_live_jobs(
    stream: &mut TcpStream,
    gate: &ResidentGate,
    req: &str,
    path: &str,
    query: &str,
) -> std::io::Result<()> {
    match live_jobs_write(gate, req, path, query) {
        Ok((200, body)) => write_response(stream, "application/json; charset=utf-8", &body),
        Ok((status, body)) | Err((status, body)) => {
            write_json_status(stream, status, reason_phrase(status), &body)
        }
    }
}

fn live_jobs_write(
    gate: &ResidentGate,
    req: &str,
    path: &str,
    query: &str,
) -> Result<(u16, String), (u16, String)> {
    let _revision = required_revision(req)?;
    let operation_id = required_header(req, OPERATION_HEADER, "operation_required")?;
    if path == "/jobs/list" {
        reject_stale_service_revision(gate, req)?;
        return live_jobs_body(gate, path, query).map(|body| (200, body));
    }
    // 持锁到结果写入缓存，并发重发同一操作号也只执行一次。
    let mut done = gate.job_ops.lock().expect("job ops");
    if let Some(cached) = done.get(&operation_id) {
        return Ok(cached.clone());
    }
    reject_stale_service_revision(gate, req)?;
    let outcome = match live_jobs_body(gate, path, query) {
        Ok(body) => (200, body),
        Err(err) => err,
    };
    done.insert(operation_id, outcome.clone());
    Ok(outcome)
}

fn live_jobs_body(gate: &ResidentGate, path: &str, query: &str) -> Result<String, (u16, String)> {
    let root = live_root(gate)?;
    let action = path.trim_start_matches("/jobs/");
    let key = query_value(query, "instanceKey").or_else(|| query_value(query, "instance_key"));
    let (dir, adapter, project) = resolve_live_job_target(root, key.as_deref(), query)?;
    if let Some(spec) = atlink_cli::service::current_spec(&dir) {
        let mut rows = Vec::new();
        for g in spec.grants() {
            if action != "list" && query_value(query, "projectId").as_deref() != Some(&g.project_id)
            {
                continue;
            }
            let Some(data) = dispatch_adapter_tasks(&adapter, &dir, &g.host_dir, action) else {
                return Err((
                    400,
                    serde_json::json!({"error":"jobs_unavailable"}).to_string(),
                ));
            };
            if action != "list" {
                return Ok(data.to_string());
            }
            if let Some(tasks) = data["tasks"].as_array() {
                for mut task in tasks.iter().cloned() {
                    task["alias"] = serde_json::json!(g.alias);
                    rows.push(task);
                }
            }
        }
        if action == "list" {
            return Ok(serde_json::json!({"tasks":rows}).to_string());
        }
        return Err((
            403,
            serde_json::json!({"error":"project_denied"}).to_string(),
        ));
    }
    dispatch_adapter_tasks(&adapter, &dir, &project, action)
        .map(|value| value.to_string())
        .ok_or((400, "{\"ok\":false,\"error\":\"jobs_unavailable\"}".into()))
}

fn resolve_live_job_target(
    root: &Path,
    key: Option<&str>,
    query: &str,
) -> Result<(PathBuf, String, String), (u16, String)> {
    let keys = list_instance_keys(root);
    if keys.len() > 1 && key.filter(|item| !item.is_empty()).is_none() {
        return Err((
            400,
            "{\"ok\":false,\"error\":\"instance_key_required\"}".into(),
        ));
    }
    let chosen = key
        .filter(|item| !item.is_empty())
        .map(str::to_string)
        .or_else(|| keys.first().cloned());
    let dir = match chosen.as_deref() {
        Some(item) => atlink_client::instance_dir(root, item)
            .map_err(|_| (400, "{\"ok\":false,\"error\":\"invalid_instance\"}".into()))?,
        None => root.to_path_buf(),
    };
    if query_value(query, "adapterId").is_some() {
        return Err((
            400,
            "{\"ok\":false,\"error\":\"adapter_override_forbidden\"}".into(),
        ));
    }
    if let Some(k) = chosen.as_deref()
        && (!keys.iter().any(|key| key == k) || !atlink_client::instance_may_accept_work(root, k))
    {
        return Err((
            403,
            serde_json::json!({"error":"instance_unavailable"}).to_string(),
        ));
    }
    let adapter = chosen
        .as_deref()
        .and_then(|item| instance_adapter_id(root, item))
        .or_else(|| legacy_adapter_id(root))
        .ok_or((400, "{\"ok\":false,\"error\":\"adapter_required\"}".into()))?;
    let project = chosen
        .as_deref()
        .and_then(|item| instance_project_dir(root, item))
        .or_else(|| {
            read_json_file(&root.join("runtime").join("worker-spec.json")).and_then(|spec| {
                spec.get("projectDir")
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
            })
        })
        .ok_or((400, "{\"ok\":false,\"error\":\"project_required\"}".into()))?;
    Ok((dir, adapter, project))
}

fn list_instance_keys(root: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(atlink_client::instances_dir(root)) else {
        return Vec::new();
    };
    let mut keys = entries
        .flatten()
        .filter_map(|entry| entry.file_name().to_str().map(str::to_owned))
        .filter(|key| atlink_client::instance_dir(root, key).is_ok_and(|dir| dir.is_dir()))
        .collect::<Vec<_>>();
    keys.sort();
    keys
}

fn instance_adapter_id(root: &Path, key: &str) -> Option<String> {
    let path = root
        .join("runtime")
        .join("workers")
        .join(key)
        .join("worker-spec.json");
    read_json_file(&path)?
        .get("adapterId")
        .and_then(|v| v.as_str())
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn legacy_adapter_id(root: &Path) -> Option<String> {
    read_json_file(&root.join("runtime").join("worker-spec.json"))?
        .get("adapterId")
        .and_then(|v| v.as_str())
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn dispatch_adapter_tasks(
    adapter: &str,
    dir: &Path,
    project: &str,
    action: &str,
) -> Option<serde_json::Value> {
    match adapter {
        "codex" => atlink_cli::codex::panel_tasks(dir, project, action).ok(),
        "claude" => atlink_cli::claude::panel_tasks(dir, project, action).ok(),
        "grok" => atlink_cli::grok::panel_tasks(dir, project, action).ok(),
        "agy" => atlink_cli::antigravity::panel_tasks(dir, project, action).ok(),
        "gemini" => atlink_cli::gemini::panel_tasks(dir, project, action).ok(),
        "opencode" => atlink_cli::opencode::panel_tasks(dir, project, action).ok(),
        "pi" => atlink_cli::pi::panel_tasks(dir, project, action).ok(),
        "deepseek" => atlink_cli::deepseek::panel_tasks(dir, project, action).ok(),
        "qoder" => atlink_cli::qoder::panel_tasks(dir, project, action).ok(),
        "minimax" => atlink_cli::minimax::panel_tasks(dir, project, action).ok(),
        "kimi" => atlink_cli::kimi::panel_tasks(dir, project, action).ok(),
        _ => None,
    }
}

fn split_path_query(path: &str) -> (&str, &str) {
    path.split_once('?').unwrap_or((path, ""))
}

fn query_value(query: &str, key: &str) -> Option<String> {
    query.split('&').find_map(|pair| {
        let (name, value) = pair.split_once('=')?;
        (name == key).then(|| percent_decode(value))
    })
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(if bytes[i] == b'+' { b' ' } else { bytes[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn strip_windows_verbatim_prefix(path: &str) -> &str {
    if let Some(rest) = path.strip_prefix(r"\\?\")
        && rest.as_bytes().get(1) == Some(&b':')
    {
        return rest;
    }
    path
}

fn normalized_dir_string(dir: &std::path::Path) -> String {
    let raw = dir.to_string_lossy();
    strip_windows_verbatim_prefix(&raw).to_owned()
}

fn home_dir() -> String {
    std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_else(|_| std::path::MAIN_SEPARATOR.to_string())
}

fn resolve_dir(path: &str) -> Option<std::path::PathBuf> {
    let candidate = std::path::PathBuf::from(path);
    if !candidate.is_absolute() {
        return None;
    }
    let canon = candidate.canonicalize().ok()?;
    canon.is_dir().then_some(canon)
}

fn list_child_dirs(path: &str) -> Result<Vec<String>, String> {
    let dir = resolve_dir(path).ok_or_else(|| "文件夹不可用".to_string())?;
    let mut names = Vec::new();
    for entry in std::fs::read_dir(&dir)
        .map_err(|e| e.to_string())?
        .flatten()
    {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if is_hidden_system_directory(name) {
            continue;
        }
        if entry.path().is_dir() {
            names.push(name.to_string());
        }
    }
    names.sort();
    Ok(names)
}

fn is_hidden_system_directory(name: &str) -> bool {
    name.starts_with('.')
        || [
            "$recycle.bin",
            "system volume information",
            "recycler",
            "$windows.~bt",
            "$windows.~ws",
            "$winreagent",
        ]
        .iter()
        .any(|blocked| name.eq_ignore_ascii_case(blocked))
}

fn browse_start(panel: &Panel, query: &str) -> String {
    if let Some(path) = query_value(query, "path") {
        return path;
    }
    let current = panel.state.lock().expect("panel state").project_dir.clone();
    if current.is_empty() {
        home_dir()
    } else {
        current
    }
}

fn dirs_json(panel: &Panel, query: &str) -> String {
    let requested = browse_start(panel, query);
    let Some(dir) = resolve_dir(&requested) else {
        return "{\"ok\":false}".into();
    };
    let path = normalized_dir_string(&dir);
    let parent = dir.parent().map(normalized_dir_string);
    match list_child_dirs(&path) {
        Ok(dirs) => serde_json::json!({
            "ok": true,
            "path": path,
            "parent": parent,
            "dirs": dirs,
        })
        .to_string(),
        Err(_) => "{\"ok\":false}".into(),
    }
}

fn choose_folder(panel: &Panel, query: &str) -> String {
    let Some(path) = query_value(query, "path") else {
        return "{\"ok\":false}".into();
    };
    let Some(dir) = resolve_dir(&path) else {
        return "{\"ok\":false}".into();
    };
    let path = normalized_dir_string(&dir);
    panel.state.lock().expect("panel state").project_dir = path.clone();
    serde_json::json!({"ok": true, "projectDir": path}).to_string()
}

fn choose_agent(panel: &Panel, adapter_id: &str) {
    if adapter_id.is_empty() {
        return;
    }
    let Some(agent) = detect_agents_on_path()
        .into_iter()
        .find(|item| item.id == adapter_id)
    else {
        return;
    };
    let mut state = panel.state.lock().expect("panel state");
    state.agent_id = agent.id.to_string();
    state.agent_label = agent.label.to_string();
    state.message = format!("已选择 {}。点连接即可。", agent.label);
}

fn answer(panel: &Panel, yes: bool) {
    *panel.decision.lock().expect("panel decision") = Some(yes);
    panel.ready.notify_all();
}

fn start_connect(panel: Arc<Panel>) {
    std::thread::spawn(move || {
        if let Err(message) = crate::panel_connect(Arc::clone(&panel)) {
            panel.set_phase("error", &message);
        }
    });
}

fn open_browser(url: &str) {
    let _ = Command::new("open").arg(url).spawn();
}

#[cfg(test)]
mod configure_fence {
    use super::control_payload;
    use atlink_cli::control::ControlOp;

    #[test]
    fn manage_page_cannot_turn_on_loopback() {
        let html = include_str!("../assets/manage.html");
        assert!(
            !html.contains("allowLoopback"),
            "管理页不得再携带 allowLoopback"
        );
        let body = control_payload(
            ControlOp::Configure,
            "adapterId=codex&enabled=true&allowLoopback=true&projectDir=/tmp/project",
        );
        assert_eq!(body["allowLoopback"], false);
    }

    #[test]
    fn manage_page_offers_one_click_binding_and_enable() {
        let html = include_str!("../assets/manage.html");
        assert!(html.contains("async function startBindAndEnable(item)"));
        assert!(html.contains("/bind/start?adapterId="));
        assert!(html.contains("id=\"bind-dialog\""));
        assert!(html.contains("if (LIVE && enabled && !state.bound)"));
        assert!(!html.contains("function requireDeviceBinding()"));
    }

    #[test]
    fn selecting_folder_without_toggling_starts_enable_flow() {
        let html = include_str!("../assets/manage.html");
        assert!(html.contains(
            "pick.onclick = () => openPicker(item.instanceKey || item.adapterId, true);"
        ));
        assert!(
            html.contains(
                "if (!state.bound) void startBindAndEnable(item);\n        else void setAssistantEnabled(item, true);"
            )
        );
    }

    #[test]
    fn folder_picker_resets_scroll_when_changing_directories() {
        for page in [
            include_str!("../assets/manage.html"),
            include_str!("../assets/connect.html"),
        ] {
            let start = page.find("async function loadDirs").unwrap();
            let block = &page[start..];
            let end = block.find("\n    }").unwrap_or(block.len());
            assert!(
                block[..end].contains("$(\"browse-dirs\").scrollTop = 0;"),
                "切换目录后必须回到列表顶部"
            );
        }
    }

    #[test]
    fn bound_state_requires_new_device_registration() {
        let root = std::env::temp_dir().join(format!(
            "atlink-bound-test-{}",
            atlink_client::generate_random_hex_id(4).unwrap()
        ));
        std::fs::create_dir_all(&root).unwrap();
        assert!(!super::device_bound(&root));
        std::fs::write(root.join("identity.json"), b"{}").unwrap();
        assert!(!super::device_bound(&root));
        atlink_client::DeviceRegistrationRecord {
            hub_url: "https://link.example.test".into(),
            discovery_url: "https://link.example.test/link/v0/endpoint".into(),
            device_id: "dev-test".into(),
            device_token: None,
            device_signing_pkcs8_base64: atlink_core::RedactedSecret::new("fixture"),
            add_assistants: false,
            first_agent_id: String::new(),
            first_instance_key: String::new(),
            unbound: false,
            registration_blocked: false,
        }
        .save_to_state_dir(&root)
        .unwrap();
        assert!(super::device_bound(&root));
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(all(test, unix))]
mod bind_flow_tests {
    use super::*;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    #[test]
    fn resident_binding_names_the_computer_independently_of_the_first_adapter() {
        let root = Path::new(".");
        let opts = resident_bind_options(root, "https://example.test");
        assert_eq!(opts.machine_label, computer_label());
    }

    #[test]
    fn resident_binding_automatically_enables_selected_assistant() {
        use std::os::unix::fs::PermissionsExt;
        let world = atlink_test_hub::PublicFixtureWorld::start();
        world.hub().set_device_registry_enabled(true);
        let root = short_live_root("bindflow");
        let project = root.join("project");
        std::fs::create_dir_all(&project).unwrap();
        let sleeper = root.join("sleeper.sh");
        std::fs::write(&sleeper, "#!/bin/sh\nsleep 30\n").unwrap();
        std::fs::set_permissions(&sleeper, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut options = atlink_cli::service::ServiceOptions::new(root.clone());
        options.skip_panel = true;
        options.worker_program = Some(sleeper);
        let host = atlink_cli::service::ServiceHost::start(options).unwrap();
        let handle = std::thread::spawn(move || host.serve_until_quit().unwrap());
        wait_live_ipc(&root);
        let panel = Arc::new(Panel::new());
        let project_text = project.to_string_lossy().into_owned();
        begin_resident_bind(
            &root,
            &panel,
            "grok",
            "default",
            &project_text,
            &world.hub().hub_url(),
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let state = panel.state.lock().expect("panel state").clone();
            if state.phase == "done" || state.phase == "error" {
                assert_eq!(state.phase, "done", "{}", state.message);
                break;
            }
            assert!(Instant::now() < deadline, "等待一键绑定超时");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(DeviceRegistrationRecord::load_from_state_dir(&root).is_ok());
        let key = std::fs::read_dir(root.join("instances"))
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .next()
            .expect("绑定后应有首个实例目录");
        assert!(
            atlink_client::InstanceEnablement::load(&root, &key)
                .unwrap()
                .enabled
        );
        let spec = std::fs::read_to_string(
            root.join("runtime")
                .join("workers")
                .join(&key)
                .join("worker-spec.json"),
        )
        .unwrap();
        assert!(spec.contains("\"adapterId\": \"grok\""), "{spec}");
        assert!(spec.contains(&project_text), "{spec}");
        let cfg = atlink_cli::control::ConfigStore::open(&root)
            .unwrap()
            .load_or_default()
            .unwrap();
        assert_eq!(cfg.desired_state, "running");
        assert!(
            cfg.instances
                .iter()
                .any(|item| item.adapter_id == "grok" && item.instance_key == key)
        );
        stop_live_host(&root, handle);
    }
}
