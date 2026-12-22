//! 本机连接页：用浏览器里的按钮完成绑定和启动，不要求用户输入命令。

use atlink_cli::detect_agents_on_path;
use atlink_client::{BindConfirmPrompt, BindDisplayInfo, BindInteraction, ClientError};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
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

/// 本机连接页默认监听端口。
const DEFAULT_PANEL_PORT: u16 = 9527;

fn bind_panel_listener(port: u16) -> Result<TcpListener, String> {
    TcpListener::bind(("127.0.0.1", port))
        .map_err(|e| format!("无法打开连接页（127.0.0.1:{port}）：{e}"))
}

/// 启动只监听本机的连接页，并打开浏览器。
pub fn serve_panel(panel: Arc<Panel>) -> Result<(), String> {
    let listener = bind_panel_listener(DEFAULT_PANEL_PORT)?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    let url = format!("http://127.0.0.1:{port}/");
    open_browser(&url);
    println!("请在打开的网页里点击连接。这个窗口不要关。");
    println!("{url}");
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let panel = Arc::clone(&panel);
        std::thread::spawn(move || {
            let _ = handle(stream, panel);
        });
    }
    Ok(())
}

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

fn handle(mut stream: TcpStream, panel: Arc<Panel>) -> std::io::Result<()> {
    let mut buf = [0_u8; 4096];
    stream.set_read_timeout(Some(std::time::Duration::from_secs(3)))?;
    let mut n = 0;
    while n < buf.len() && !buf[..n].windows(4).any(|w| w == b"\r\n\r\n") {
        let got = stream.read(&mut buf[n..])?;
        if got == 0 {
            return Ok(());
        }
        n += got;
    }
    let req = String::from_utf8_lossy(&buf[..n]);
    let mut lines = req.lines();
    let first = lines.next().unwrap_or("");
    let (method, path) = split_request(first);
    if !local_request(&req, method, &stream.local_addr()?.to_string()) {
        return Ok(());
    }
    if method == "POST"
        && let Some(action) = path.strip_prefix("/jobs/")
    {
        let state = panel.state.lock().expect("panel state").clone();
        let result = if state.phase == "running" {
            match state.task_agent {
                Some(TaskAgent::Codex) => atlink_cli::codex::panel_tasks(
                    &crate::default_state_dir(),
                    &state.project_dir,
                    action,
                )
                .ok(),
                Some(TaskAgent::Claude) => atlink_cli::claude::panel_tasks(
                    &crate::default_state_dir(),
                    &state.project_dir,
                    action,
                )
                .ok(),
                Some(TaskAgent::Grok) => atlink_cli::grok::panel_tasks(
                    &crate::default_state_dir(),
                    &state.project_dir,
                    action,
                )
                .ok(),
                Some(TaskAgent::Antigravity) => atlink_cli::antigravity::panel_tasks(
                    &crate::default_state_dir(),
                    &state.project_dir,
                    action,
                )
                .ok(),
                Some(TaskAgent::Gemini) => atlink_cli::gemini::panel_tasks(
                    &crate::default_state_dir(),
                    &state.project_dir,
                    action,
                )
                .ok(),
                Some(TaskAgent::OpenCode) => atlink_cli::opencode::panel_tasks(
                    &crate::default_state_dir(),
                    &state.project_dir,
                    action,
                )
                .ok(),
                Some(TaskAgent::Pi) => atlink_cli::pi::panel_tasks(
                    &crate::default_state_dir(),
                    &state.project_dir,
                    action,
                )
                .ok(),
                Some(TaskAgent::DeepSeek) => atlink_cli::deepseek::panel_tasks(
                    &crate::default_state_dir(),
                    &state.project_dir,
                    action,
                )
                .ok(),
                Some(TaskAgent::Qoder) => atlink_cli::qoder::panel_tasks(
                    &crate::default_state_dir(),
                    &state.project_dir,
                    action,
                )
                .ok(),
                None => None,
            }
        } else {
            None
        };
        return write_response(
            &mut stream,
            "application/json; charset=utf-8",
            &result.unwrap_or_default().to_string(),
        );
    }
    if method == "GET" && path == "/" {
        return write_response(&mut stream, "text/html; charset=utf-8", PAGE);
    }
    if method == "GET" && path == "/status" {
        let body = status_json(&panel);
        return write_response(&mut stream, "application/json; charset=utf-8", &body);
    }
    if method == "POST" && path == "/folder" {
        return write_response(
            &mut stream,
            "application/json; charset=utf-8",
            &pick_folder(&panel),
        );
    }
    if method == "POST" && path.starts_with("/agent/") {
        choose_agent(&panel, path.trim_start_matches("/agent/"));
        return write_response(
            &mut stream,
            "application/json; charset=utf-8",
            "{\"ok\":true}",
        );
    }
    if method == "POST" && path == "/start" {
        start_connect(Arc::clone(&panel));
        return write_response(
            &mut stream,
            "application/json; charset=utf-8",
            "{\"ok\":true}",
        );
    }
    if method == "POST" && path == "/yes" {
        answer(&panel, true);
        return write_response(
            &mut stream,
            "application/json; charset=utf-8",
            "{\"ok\":true}",
        );
    }
    if method == "POST" && path == "/no" {
        answer(&panel, false);
        return write_response(
            &mut stream,
            "application/json; charset=utf-8",
            "{\"ok\":true}",
        );
    }
    write_response(&mut stream, "text/plain; charset=utf-8", "not found")
}

fn split_request(line: &str) -> (&str, &str) {
    let mut parts = line.split_whitespace();
    (parts.next().unwrap_or(""), parts.next().unwrap_or(""))
}

fn write_response(stream: &mut TcpStream, content_type: &str, body: &str) -> std::io::Result<()> {
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Frame-Options: DENY\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes())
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
        "agentLabel": state.agent_label,
        "agents": detect_agents_on_path().iter().map(|agent| agent.label).collect::<Vec<_>>(),
    })
    .to_string()
}

fn pick_folder(panel: &Panel) -> String {
    let output = Command::new("osascript")
        .args([
            "-e",
            "POSIX path of (choose folder with prompt \"选择助手要工作的文件夹\")",
        ])
        .output();
    match output {
        Ok(out) if out.status.success() => {
            let path = String::from_utf8_lossy(&out.stdout).trim().to_string();
            panel.state.lock().expect("panel state").project_dir = path.clone();
            serde_json::json!({"ok": true, "projectDir": path}).to_string()
        }
        _ => "{\"ok\":false}".into(),
    }
}

fn choose_agent(panel: &Panel, index: &str) {
    let Ok(index) = index.parse::<usize>() else {
        return;
    };
    let Some(agent) = detect_agents_on_path().into_iter().nth(index) else {
        return;
    };
    let mut state = panel.state.lock().expect("panel state");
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

const PAGE: &str = r##"<!doctype html>
<html lang="zh-CN">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>连接电脑助手</title>
  <style>
    :root {
      --paper: #f6f1e7;
      --card: #fffdf8;
      --ink: #1d241f;
      --muted: #5e675f;
      --line: #e4d8c4;
      --green: #17654f;
      --green-soft: #e5f3ec;
    }
    * { box-sizing: border-box; }
    body {
      margin: 0;
      min-height: 100vh;
      color: var(--ink);
      background:
        radial-gradient(circle at top, #fffaf1 0, transparent 42%),
        var(--paper);
      font-family: "Songti SC", "STSong", "Noto Serif SC", serif;
    }
    main {
      width: min(34rem, calc(100% - 2rem));
      margin: 8vh auto;
      padding: 2rem 1.6rem 1.6rem;
      background: var(--card);
      border: 1px solid var(--line);
      border-radius: 1.4rem;
      box-shadow: 0 18px 50px rgba(70, 52, 28, 0.08);
    }
    .brand { margin: 0; color: var(--green); letter-spacing: 0.18em; font-size: 0.82rem; }
    h1 { margin: 0.35rem 0 0.4rem; font-size: 2rem; font-weight: 600; }
    .lead, .hint { margin: 0; color: var(--muted); font-family: "PingFang SC", sans-serif; }
    ol { display: flex; gap: 0.4rem; padding: 0; margin: 1.3rem 0 1.4rem; list-style: none; }
    li { flex: 1; height: 0.28rem; border-radius: 99px; background: #efe6d6; }
    li.on { background: var(--green); }
    .panel { display: none; }
    .panel.on { display: block; }
    .folder {
      margin: 0 0 1rem;
      padding: 0.85rem 1rem;
      border-radius: 0.9rem;
      background: var(--green-soft);
      font-family: "PingFang SC", sans-serif;
      word-break: break-all;
    }
    .code {
      margin: 0.8rem 0 1.1rem;
      font-family: ui-monospace, monospace;
      font-size: 2.1rem;
      letter-spacing: 0.16em;
      text-align: center;
    }
    .actions { display: flex; flex-wrap: wrap; gap: 0.6rem; }
    #jobs { margin-top: 1rem; }
    #rules:not(:empty) { margin-top: 1.2rem; color: var(--muted); line-height: 1.65; font: 0.94rem/1.65 system-ui, sans-serif; }
    #rules details { border-top: 1px solid var(--line); padding: 0.9rem 0; margin-top: 0.65rem; }
    #rules summary { color: var(--green); cursor: pointer; font-weight: 600; }
    #rules p { padding: .75rem; border-radius: .6rem; background: var(--paper); color: var(--ink); }
    #agents { margin-bottom: 1.1rem; }
    button, a.button {
      appearance: none;
      border: 0;
      border-radius: 999px;
      padding: 0.8rem 1.15rem;
      font: 600 1rem/1 "PingFang SC", sans-serif;
      text-decoration: none;
      cursor: pointer;
    }
    .primary { background: var(--green); color: white; }
    .ghost { background: #f3ece1; color: var(--ink); }
    .pick { background: #fff; color: var(--green); border: 1px solid var(--green); }
    button:disabled { opacity: 0.45; cursor: not-allowed; }
    .note { margin: 1rem 0 0; color: var(--muted); font-family: "PingFang SC", sans-serif; font-size: 0.92rem; }
  </style>
</head>
<body>
  <main>
    <p class="brand">艾特</p>
    <h1>连接电脑助手</h1>
    <p class="lead" id="message">先选择文件夹。</p>
    <ol aria-hidden="true">
      <li id="s1"></li><li id="s2"></li><li id="s3"></li><li id="s4"></li>
    </ol>

    <section class="panel on" id="step-folder">
      <p class="folder" id="folder">还没有选择文件夹</p>
      <p class="hint" id="agents-empty" hidden>这台电脑上没有找到可连接的助手。</p>
      <div class="actions" id="agents"></div>
      <div class="actions">
        <button class="pick" id="pick">选择文件夹</button>
        <button class="primary" id="start" disabled>连接</button>
      </div>
    </section>

    <section class="panel" id="step-bind">
      <p class="hint">连接码</p>
      <p class="code" id="code"></p>
      <div class="actions">
        <a class="button primary" id="confirm" href="#" target="_blank" rel="noreferrer">打开确认页</a>
      </div>
      <p class="note">在打开的页面登录并确认。确认后回到这里。</p>
    </section>

    <section class="panel" id="step-sas">
      <p class="hint">安全核对码</p>
      <p class="code" id="sas"></p>
      <div class="actions">
        <button class="primary" id="yes">一样，继续</button>
        <button class="ghost" id="no">不一样</button>
      </div>
    </section>

    <section class="panel" id="step-done">
      <div class="actions">
        <a class="button primary" href="https://my.at.cn" target="_blank" rel="noreferrer">打开 my.at.cn</a>
      </div>
      <button id="jobs" class="ghost" hidden>查看定时任务</button>
      <div id="rules" aria-live="polite" style="overflow-wrap:anywhere;text-align:left"></div>
    </section>
  </main>
  <script>
    const $ = (id) => document.getElementById(id);
    const show = (id) => {
      for (const panel of document.querySelectorAll(".panel")) panel.classList.remove("on");
      $(id).classList.add("on");
    };
    const mark = (n) => {
      for (let i = 1; i <= 4; i++) $("s" + i).classList.toggle("on", i <= n);
    };
    function when(t) {
      if(t.kind==="once_at") return new Date(t.atMs).toLocaleString();
      if(t.kind==="fixed_interval") return "每 "+(t.everyMs/1000)+" 秒，从 "+new Date(t.anchorMs).toLocaleString()+" 起";
      return (t.kind==="weekly"?"每周"+"一二三四五六日"[t.weekday-1]:"每天")+" "+t.hour+":"+String(t.minute).padStart(2,"0")+" · "+t.timezone;
    }
    async function review(action="list"){
      const root=$("rules");
      root.replaceChildren();
      try {
        const data=await fetch("/jobs/"+action,{method:"POST"}).then(r=>r.json());
        if(!data) throw Error();
        if(action!=="list") return review();
        if(!data.tasks.length){root.textContent="当前文件夹暂无任务。可以在手机任务页创建草稿。";return}
        root.textContent="当前文件夹 · "+$("folder").textContent+"。启用后将简报正文发送到 "+data.recipient+"，并允许追问。只读，每轮限时 300 秒，模型用量按实际计费。";
        for(const t of data.tasks){
          const el=document.createElement("details");
          const head=document.createElement("summary");
          head.textContent=({draft:"草稿",paused:"已暂停",enabled:"已启用",exhausted:"已结束"})[t.phase]+" · "+t.title;
          const info=document.createElement("p");
          info.style.whiteSpace="pre-wrap";
          info.textContent=when(t.time)+(t.previous?" · 统计前一天":"")+" · 剩余 "+t.remaining+" 次\n"+t.instruction;
          el.append(head,info);
          if(t.phase!=="exhausted"){
            const b=document.createElement("button");
            const pause=t.phase==="enabled";
            b.textContent=pause?"暂停任务":"确认启用并发送简报";
            b.className=pause?"ghost":"primary";
            b.onclick=()=>review((pause?"pause/":"enable/")+t.id+"/"+t.revision);
            el.append(b);
          }
          root.append(el);
        }
      }catch{root.textContent="请确认电脑已连接，重新查看任务并核对状态。"}
    }
    $("jobs").onclick=()=>review();
    async function refresh() {
      const state = await fetch("/status").then((r) => r.json());
      $("jobs").hidden=!state.codexTasks;
      $("message").textContent = state.message;
      $("folder").textContent = state.projectDir || "还没有选择文件夹";
      const agents = state.agents || [];
      $("agents").replaceChildren(...agents.map((label, index) => {
        const button = document.createElement("button");
        button.className = label === state.agentLabel ? "primary" : "ghost";
        button.textContent = label;
        button.onclick = async () => { await fetch("/agent/" + index, { method: "POST" }); refresh(); };
        return button;
      }));
      $("agents-empty").hidden = agents.length > 0;
      $("start").disabled = !state.projectDir || !state.agentLabel;
      $("start").textContent = state.agentLabel ? "连接 " + state.agentLabel : "连接";
      $("code").textContent = state.userCode || "";
      $("sas").textContent = state.shortSas || "";
      if (state.confirmUrl) $("confirm").href = state.confirmUrl;
      if (state.phase === "binding") { show("step-bind"); mark(2); }
      else if (state.phase === "confirm") { show("step-sas"); mark(3); }
      else if (state.phase === "running") { show("step-done"); mark(4); }
      else { show("step-folder"); mark(1); }
    }
    $("pick").onclick = async () => { await fetch("/folder", { method: "POST" }); refresh(); };
    $("start").onclick = async () => { await fetch("/start", { method: "POST" }); refresh(); };
    $("yes").onclick = async () => { await fetch("/yes", { method: "POST" }); refresh(); };
    $("no").onclick = async () => { await fetch("/no", { method: "POST" }); refresh(); };
    refresh();
    setInterval(refresh, 800);
  </script>
</body>
</html>
"##;
