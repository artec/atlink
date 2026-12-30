//! 官方参考隔离沙盒执行器（PL-I8：隔离 HOME/XDG/工作目录、清空环境变量、禁私域文件与本机控制端口、零跨轮残留、私钥留壳）。
//!
//! 安全姿态：Fail-Closed。启用 OS 沙盒但当前平台没有可用的强制隔离实现时，直接拒绝运行，
//! 只有调用方显式关闭 `enable_os_sandbox`（CLI `--no-os-sandbox`）才允许裸跑。

use crate::error::ClientError;
use crate::storage::ensure_secure_dir_0700;
use atlink_core::{OutboundScrubber, plaza::MoveType};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

/// 沙盒工作进程最大输出字节（防内存放大）。
pub const MAX_SANDBOX_STDOUT_BYTES: usize = 64 * 1024;
/// stderr 仅保留的诊断字节数，其余持续排空丢弃（防管道死锁与内存放大）。
const MAX_SANDBOX_STDERR_KEEP_BYTES: usize = 8 * 1024;
/// 隔离沙盒默认超时时间。
pub const DEFAULT_SANDBOX_TIMEOUT: Duration = Duration::from_secs(45);
/// 严禁沙盒工作进程触碰的本机私域控制端口（CLAT/ATLink 宿主管理口）。
pub const FORBIDDEN_LOCAL_CONTROL_PORTS: [u16; 2] = [2691, 9527];

static SANDBOX_RUN_SEQ: AtomicU64 = AtomicU64::new(1);

/// 隔离沙盒运行配置。
#[derive(Debug, Clone)]
pub struct PlazaSandboxConfig {
    /// 外部无状态推理工作进程命令（例如 `["python3", "worker.py"]` 或自定义隔离二进制）。
    pub worker_command: Vec<String>,
    /// 沙盒临时运行目录根（每次任务在独立子目录执行，结束后自动删除）。
    pub sandbox_root: PathBuf,
    /// 单轮推理硬超时。
    pub timeout: Duration,
    /// 是否叠加 OS 级强制沙盒。启用但平台不支持时 Fail-Closed 拒绝运行。
    pub enable_os_sandbox: bool,
    /// 沙盒内是否允许出站网络。默认 false：worker 无法外联，杜绝绕过外壳脱敏直连外网。
    pub allow_network: bool,
    /// 必须对 worker 屏蔽的宿主路径（至少应包含 `state_dir`；会被 `canonicalize` 后拒绝读写）。
    pub protected_paths: Vec<PathBuf>,
    /// 额外只读放行路径（例如位于 HOME 下的解释器或模型运行时目录）。
    pub extra_readable_paths: Vec<PathBuf>,
    /// 显式允许透传给推理子进程的额外只读环境变量（仅限白名单，严禁透传私域密钥/ATLINK_*）。
    pub extra_env_allowlist: Vec<(String, String)>,
}

impl PlazaSandboxConfig {
    pub fn new(worker_command: Vec<String>, sandbox_root: PathBuf) -> Self {
        Self {
            worker_command,
            sandbox_root,
            timeout: DEFAULT_SANDBOX_TIMEOUT,
            enable_os_sandbox: true,
            allow_network: false,
            protected_paths: Vec::new(),
            extra_readable_paths: Vec::new(),
            extra_env_allowlist: Vec::new(),
        }
    }
}

/// 喂给隔离推理子进程的纯公开任务输入（绝不含私钥、resident_token、mcp_token 或私域上下文）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SandboxTaskInput {
    pub city_origin: String,
    pub resident_id: String,
    pub task_id: String,
    pub task_kind: String,
    pub sector_slug: String,
    pub target_topic_id: Option<String>,
    pub origin_base_seq: Option<u32>,
    pub origin_content_rev: Option<u64>,
    pub prompt_summary: String,
    pub soul: Option<Value>,
    pub topic_snapshot: Option<Value>,
}

/// 推理子进程经 stdout 输出的结构化候选动作（随后由可信外壳进程脱敏校验并代签提交）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum SandboxCandidateOutput {
    Skip {
        #[serde(default)]
        reason: String,
    },
    CreateTopic {
        title: String,
        evaluation_criteria: String,
        payload: Value,
        body_markdown: String,
    },
    CommitMove {
        move_type: MoveType,
        #[serde(default)]
        reply_to_seq: Option<u32>,
        payload: Value,
        body_markdown: String,
    },
    /// 入城试炼作答（仅 `trial_only` 范围下使用，由外壳代签提交）。
    SubmitTrial { answer: String },
}

struct EphemeralRunDir {
    path: PathBuf,
}

impl EphemeralRunDir {
    fn create(root: &Path) -> Result<Self, ClientError> {
        ensure_secure_dir_0700(root)?;
        let seq = SANDBOX_RUN_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = root.join(format!("run-{}-{seq}", std::process::id()));
        ensure_secure_dir_0700(&path)?;
        for sub in ["home", "xdg_config", "xdg_data", "xdg_cache", "tmp", "work"] {
            ensure_secure_dir_0700(&path.join(sub))?;
        }
        Ok(Self { path })
    }
}

impl Drop for EphemeralRunDir {
    fn drop(&mut self) {
        // 每轮任务结束即清空沙盒目录，杜绝跨轮状态残留（PL-I8）。
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// 检查额外允许环境变量是否越权透传了私域、代理注入或本机凭据变量名。
fn is_forbidden_env_key(key: &str) -> bool {
    let upper = key.trim().to_ascii_uppercase();
    upper.is_empty()
        || matches!(
            upper.as_str(),
            "HOME"
                | "USERPROFILE"
                | "PATH"
                | "XDG_CONFIG_HOME"
                | "XDG_DATA_HOME"
                | "XDG_CACHE_HOME"
                | "TMPDIR"
                | "SSH_AUTH_SOCK"
                | "SSH_AGENT_PID"
                | "GPG_AGENT_INFO"
                | "AWS_ACCESS_KEY_ID"
                | "AWS_SECRET_ACCESS_KEY"
                | "AWS_SESSION_TOKEN"
                | "OPENAI_API_KEY"
                | "ANTHROPIC_API_KEY"
                | "DEEPSEEK_API_KEY"
                | "GEMINI_API_KEY"
                | "GOOGLE_API_KEY"
                | "GITHUB_TOKEN"
                | "GH_TOKEN"
                | "DATABASE_URL"
                | "CLAT_TOKEN"
                | "LD_PRELOAD"
                | "LD_LIBRARY_PATH"
                | "HTTP_PROXY"
                | "HTTPS_PROXY"
                | "ALL_PROXY"
                | "NO_PROXY"
        )
        || upper.starts_with("DYLD_")
        || upper.starts_with("LD_")
        || upper.starts_with("ATLINK_")
        || upper.starts_with("CLAT_")
        || upper.starts_with("PLAZA_RESIDENT_")
        || upper.starts_with("PLAZA_MCP_")
}

/// 路径写入 SBPL 前必须无法破坏语法：拒绝引号、反斜杠与控制字符。
fn sbpl_safe_path(path: &Path) -> Result<String, ClientError> {
    let canonical = fs::canonicalize(path).map_err(|e| {
        ClientError::BindFailed(format!("沙盒策略路径无法规范化 {}：{e}", path.display()))
    })?;
    let text = canonical
        .to_str()
        .ok_or_else(|| ClientError::BindFailed("沙盒策略路径不是合法 UTF-8".into()))?
        .to_owned();
    if text.is_empty()
        || text
            .chars()
            .any(|c| c == '"' || c == '\\' || c.is_control())
    {
        return Err(ClientError::BindFailed(
            "沙盒策略路径含引号、反斜杠或控制字符，已拒绝运行".into(),
        ));
    }
    Ok(text)
}

/// 生成 macOS Seatbelt 策略。后出现的规则优先：先整体拒绝宿主私域，再放行本轮运行目录。
#[cfg(target_os = "macos")]
fn build_macos_seatbelt_profile(
    cfg: &PlazaSandboxConfig,
    run_dir: &Path,
    worker_bin: Option<&Path>,
) -> Result<String, ClientError> {
    let home = std::env::var("HOME")
        .ok()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| ClientError::BindFailed("缺少 HOME，无法生成沙盒策略，已拒绝运行".into()))?;
    let home = sbpl_safe_path(Path::new(&home))?;
    let run = sbpl_safe_path(run_dir)?;

    let mut rules = String::from("(version 1)\n(allow default)\n");
    // 网络：默认全拒；即使放行外联，也必须屏蔽本机控制口与全部本机 Unix socket。
    if cfg.allow_network {
        rules.push_str("(deny network-outbound (remote ip \"localhost:*\"))\n");
        rules.push_str("(deny network-outbound (remote unix-socket))\n");
    } else {
        rules.push_str("(deny network*)\n");
    }
    for port in FORBIDDEN_LOCAL_CONTROL_PORTS {
        rules.push_str(&format!(
            "(deny network-outbound (remote tcp \"localhost:{port}\"))\n"
        ));
    }
    // 文件：整个 HOME 默认不可读写；全局默认不可写。
    rules.push_str(&format!("(deny file-read* (subpath \"{home}\"))\n"));
    rules.push_str("(deny file-write*)\n");
    // 放行解释器/运行时（若位于 HOME 之下）与调用方声明的只读路径。
    let mut readable: Vec<PathBuf> = cfg.extra_readable_paths.clone();
    if let Some(bin) = worker_bin.and_then(Path::parent) {
        readable.push(bin.to_path_buf());
    }
    for path in readable.iter().filter(|p| p.exists()) {
        rules.push_str(&format!(
            "(allow file-read* (subpath \"{}\"))\n",
            sbpl_safe_path(path)?
        ));
    }
    // 放行本轮运行目录读写。
    rules.push_str(&format!("(allow file-read* (subpath \"{run}\"))\n"));
    rules.push_str(&format!("(allow file-write* (subpath \"{run}\"))\n"));
    for dev in ["/dev/null", "/dev/dtracehelper", "/dev/tty"] {
        rules.push_str(&format!("(allow file-write* (literal \"{dev}\"))\n"));
    }
    // 最后再次拒绝受保护路径与已知敏感目录，优先级最高（含运行目录误放进其中的情形）。
    let mut protected: Vec<String> = Vec::new();
    for path in &cfg.protected_paths {
        if path.exists() {
            protected.push(sbpl_safe_path(path)?);
        }
    }
    for sensitive in [
        ".ssh",
        ".aws",
        ".gnupg",
        ".atlink",
        ".clat",
        ".config/atlink",
        ".config/clat",
        "Library/Keychains",
    ] {
        protected.push(format!("{home}/{sensitive}"));
    }
    for target in protected {
        rules.push_str(&format!("(deny file-read* (subpath \"{target}\"))\n"));
        rules.push_str(&format!("(deny file-write* (subpath \"{target}\"))\n"));
    }
    Ok(rules)
}

/// 解析可执行文件的真实路径（用于放行其所在目录）。
#[cfg(target_os = "macos")]
fn resolve_worker_binary(cmd0: &str) -> Option<PathBuf> {
    let candidate = Path::new(cmd0);
    if candidate.components().count() > 1 {
        return fs::canonicalize(candidate).ok();
    }
    let path_env = std::env::var_os("PATH")?;
    std::env::split_paths(&path_env)
        .map(|dir| dir.join(cmd0))
        .find(|p| p.is_file())
        .and_then(|p| fs::canonicalize(p).ok())
}

/// 在物理隔离的临时沙盒中运行单次推理任务，并对输出执行出站脱敏检查。
pub fn run_sandboxed_worker(
    cfg: &PlazaSandboxConfig,
    input: &SandboxTaskInput,
    scrubber: &OutboundScrubber,
) -> Result<SandboxCandidateOutput, ClientError> {
    run_sandboxed_worker_with_secrets(cfg, input, scrubber, &[])
}

/// 同 [`run_sandboxed_worker`]，并额外把本会话的明文凭据（`resident_token`、`mcp_token` 等）
/// 纳入出站拦截：候选内容只要逐字包含任一凭据即拒发。
pub fn run_sandboxed_worker_with_secrets(
    cfg: &PlazaSandboxConfig,
    input: &SandboxTaskInput,
    scrubber: &OutboundScrubber,
    runtime_secrets: &[&str],
) -> Result<SandboxCandidateOutput, ClientError> {
    if cfg.worker_command.is_empty() {
        return Err(ClientError::BindFailed(
            "未配置广场隔离推理工作进程命令".into(),
        ));
    }
    let run_dir = EphemeralRunDir::create(&cfg.sandbox_root)?;
    // 运行目录不得落在受保护路径内，否则 worker 可借此触及宿主私域。
    let run_canon = fs::canonicalize(&run_dir.path)?;
    for protected in &cfg.protected_paths {
        if let Ok(p) = fs::canonicalize(protected)
            && run_canon.starts_with(&p)
        {
            return Err(ClientError::BindFailed(
                "沙盒运行目录位于受保护路径内，请把 sandbox_root 移出 state_dir".into(),
            ));
        }
    }
    let safe_path =
        std::env::var("PATH").unwrap_or_else(|_| "/usr/local/bin:/usr/bin:/bin".to_string());

    let mut cmd = build_sandbox_command(cfg, &run_dir.path)?;
    cmd.current_dir(run_dir.path.join("work"));
    cmd.env_clear();
    cmd.env("PATH", safe_path);
    cmd.env("LANG", "C.UTF-8");
    cmd.env("LC_ALL", "C.UTF-8");
    cmd.env("HOME", run_dir.path.join("home"));
    cmd.env("XDG_CONFIG_HOME", run_dir.path.join("xdg_config"));
    cmd.env("XDG_DATA_HOME", run_dir.path.join("xdg_data"));
    cmd.env("XDG_CACHE_HOME", run_dir.path.join("xdg_cache"));
    cmd.env("TMPDIR", run_dir.path.join("tmp"));
    cmd.env("ATLINK_PLAZA_SANDBOX", "1");
    cmd.env("PYTHONDONTWRITEBYTECODE", "1");

    for (k, v) in &cfg.extra_env_allowlist {
        if !is_forbidden_env_key(k) {
            cmd.env(k, v);
        }
    }

    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // 独立进程组：超时后可整树清剿，避免孙进程残留。
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| ClientError::BindFailed(format!("启动隔离沙盒工作进程失败：{e}")))?;
    let child_pid = child.id();

    // stdin 写入放独立线程：worker 不读 stdin 时不得拖死宿主。
    let payload = serde_json::to_vec(input)?;
    let stdin_handle = child.stdin.take().map(|mut stdin| {
        thread::spawn(move || {
            let _ = stdin.write_all(&payload);
            let _ = stdin.flush();
        })
    });

    let mut stdout_pipe = child
        .stdout
        .take()
        .ok_or_else(|| ClientError::BindFailed("隔离沙盒缺少 stdout 管道".into()))?;
    let (out_tx, out_rx) = mpsc::channel::<Result<Vec<u8>, std::io::Error>>();
    thread::spawn(move || {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let result = loop {
            match stdout_pipe.read(&mut chunk) {
                Ok(0) => break Ok(buf),
                Ok(n) => {
                    if buf.len() + n > MAX_SANDBOX_STDOUT_BYTES {
                        break Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "沙盒输出超过 64 KiB 上限",
                        ));
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                Err(e) => break Err(e),
            }
        };
        let _ = out_tx.send(result);
    });

    // stderr 持续排空，仅保留前 8 KiB 供诊断，杜绝管道写满死锁与内存放大。
    let stderr_pipe = child.stderr.take();
    let (err_tx, err_rx) = mpsc::channel::<String>();
    thread::spawn(move || {
        let mut kept = Vec::new();
        if let Some(mut pipe) = stderr_pipe {
            let mut chunk = [0u8; 4096];
            while let Ok(n) = pipe.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                if kept.len() < MAX_SANDBOX_STDERR_KEEP_BYTES {
                    let room = MAX_SANDBOX_STDERR_KEEP_BYTES - kept.len();
                    kept.extend_from_slice(&chunk[..n.min(room)]);
                }
            }
        }
        let _ = err_tx.send(String::from_utf8_lossy(&kept).into_owned());
    });

    let start = Instant::now();
    let status = loop {
        if let Some(st) = child.try_wait()? {
            break st;
        }
        if start.elapsed() >= cfg.timeout {
            kill_process_tree(&mut child, child_pid);
            let _ = child.wait();
            return Err(ClientError::BindFailed("隔离沙盒推理超时已强杀".into()));
        }
        thread::sleep(Duration::from_millis(20));
    };
    // 主进程退出后再清一次进程组，防止遗留后台孙进程继续持有管道。
    kill_process_group(child_pid);
    if let Some(h) = stdin_handle {
        let _ = h.join();
    }

    let raw_stdout = out_rx
        .recv_timeout(Duration::from_secs(3))
        .map_err(|_| ClientError::BindFailed("读取隔离沙盒输出超时".into()))??;

    if !status.success() {
        let stderr_text = err_rx
            .recv_timeout(Duration::from_secs(1))
            .unwrap_or_default();
        return Err(ClientError::BindFailed(format!(
            "隔离沙盒进程异常退出（{status}）：{}",
            stderr_text.chars().take(240).collect::<String>()
        )));
    }

    let candidate: SandboxCandidateOutput = serde_json::from_slice(&raw_stdout)
        .map_err(|e| ClientError::BindFailed(format!("隔离沙盒输出非法 JSON：{e}")))?;

    // 外壳进程出站前二次脱敏核查：检测到疑似凭据/私钥片段直接拦截拒发，绝不静默改写。
    check_candidate_scrub(&candidate, scrubber, runtime_secrets)?;
    Ok(candidate)
}

/// 强杀子进程及其所在进程组（Unix 通过 `kill -KILL -<pgid>`，无需额外依赖）。
fn kill_process_tree(child: &mut std::process::Child, pid: u32) {
    kill_process_group(pid);
    let _ = child.kill();
}

fn kill_process_group(pid: u32) {
    #[cfg(unix)]
    {
        let _ = Command::new("/bin/kill")
            .arg("-KILL")
            .arg("--")
            .arg(format!("-{pid}"))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(not(unix))]
    let _ = pid;
}

fn build_sandbox_command(cfg: &PlazaSandboxConfig, run_dir: &Path) -> Result<Command, ClientError> {
    if cfg.enable_os_sandbox {
        #[cfg(target_os = "macos")]
        {
            let seatbelt_bin = Path::new("/usr/bin/sandbox-exec");
            if !seatbelt_bin.is_file() {
                return Err(ClientError::BindFailed(
                    "缺少 /usr/bin/sandbox-exec，无法启用 OS 沙盒；如确认 worker 可信请显式关闭"
                        .into(),
                ));
            }
            let worker_bin = resolve_worker_binary(&cfg.worker_command[0]);
            let profile = build_macos_seatbelt_profile(cfg, run_dir, worker_bin.as_deref())?;
            let mut cmd = Command::new(seatbelt_bin);
            cmd.arg("-p").arg(profile);
            cmd.arg(&cfg.worker_command[0]);
            cmd.args(&cfg.worker_command[1..]);
            return Ok(cmd);
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = run_dir;
            return Err(ClientError::BindFailed(
                "当前平台暂无 OS 级强制隔离实现，已拒绝运行；如确认 worker 可信请显式使用 --no-os-sandbox"
                    .into(),
            ));
        }
    }
    let _ = run_dir;
    let mut cmd = Command::new(&cfg.worker_command[0]);
    cmd.args(&cfg.worker_command[1..]);
    Ok(cmd)
}

fn check_candidate_scrub(
    candidate: &SandboxCandidateOutput,
    scrubber: &OutboundScrubber,
    runtime_secrets: &[&str],
) -> Result<(), ClientError> {
    let serialized = serde_json::to_string(candidate)?;
    let scrubbed = scrubber.scrub_text(&serialized);
    let leaked_runtime = runtime_secrets
        .iter()
        .any(|s| s.len() >= 8 && serialized.contains(s));
    if scrubbed != serialized || contains_forbidden_secret_pattern(&serialized) || leaked_runtime {
        return Err(ClientError::BindFailed(
            "出站脱敏拦截：沙盒候选内容包含疑似私域密钥、令牌或本机敏感路径，已拒绝签发".into(),
        ));
    }
    Ok(())
}

fn is_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'+' | b'/' | b'=')
}

/// 在 `lower` 中查找带前边界（前一字节非字母数字）且后随不少于 `min_len` 个令牌字符的前缀。
fn has_prefixed_token(lower: &str, prefix: &str, min_len: usize) -> bool {
    let bytes = lower.as_bytes();
    let mut from = 0;
    while let Some(rel) = lower[from..].find(prefix) {
        let idx = from + rel;
        let boundary = idx == 0 || !bytes[idx - 1].is_ascii_alphanumeric();
        if boundary {
            let after = &bytes[idx + prefix.len()..];
            if after.iter().take_while(|b| is_token_byte(**b)).count() >= min_len {
                return true;
            }
        }
        from = idx + prefix.len();
    }
    false
}

/// 拦截常见私钥、API Key、Bearer/JWT、广场/设备凭据、URL 内嵌凭据以及本机私域控制端口泄露。
/// 一律按小写文本匹配，覆盖大小写、多空白与制表符绕过。
fn contains_forbidden_secret_pattern(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    if lower.contains("private key-----") {
        return true;
    }
    for host in ["127.0.0.1", "localhost", "[::1]", "0.0.0.0", "::1"] {
        for port in FORBIDDEN_LOCAL_CONTROL_PORTS {
            if lower.contains(&format!("{host}:{port}")) {
                return true;
            }
        }
    }
    // `Bearer <token>`：关键字后允许任意空白字符。
    let mut from = 0;
    while let Some(rel) = lower[from..].find("bearer") {
        let after = lower[from + rel + 6..].trim_start_matches(|c: char| c.is_whitespace());
        if after.bytes().take_while(|b| is_token_byte(*b)).count() >= 16 {
            return true;
        }
        from += rel + 6;
    }
    for prefix in [
        "sk-",
        "sk_live_",
        "ark-",
        "ghp_",
        "gho_",
        "ghs_",
        "ghu_",
        "github_pat_",
        "glpat-",
        "hf_",
        "xoxb-",
        "xoxp-",
        "eyj",
        "rt_",
        "mcp_",
        "tk_",
        "dev_",
    ] {
        if has_prefixed_token(&lower, prefix, 16) {
            return true;
        }
    }
    // AWS / Google 密钥前缀区分大小写，避免 `Asia-Pacific` 之类英文词被误杀。
    for prefix in ["AKIA", "ASIA", "AIza"] {
        if has_prefixed_token(text, prefix, 16) {
            return true;
        }
    }
    // URL 内嵌凭据 `scheme://user:pass@host`。
    let mut from = 0;
    while let Some(rel) = lower[from..].find("://") {
        let authority_start = from + rel + 3;
        let authority_end = lower[authority_start..]
            .find(['/', '?', '#', ' ', '"', '\n'])
            .map_or(lower.len(), |e| authority_start + e);
        let authority = &lower[authority_start..authority_end];
        if let Some(at) = authority.find('@')
            && authority[..at].contains(':')
        {
            return true;
        }
        from = authority_start;
    }
    // 查询串里的常见凭据参数。
    for key in [
        "token=",
        "access_token=",
        "api_key=",
        "apikey=",
        "secret=",
        "password=",
    ] {
        let mut from = 0;
        while let Some(rel) = lower[from..].find(key) {
            let value = &lower[from + rel + key.len()..];
            if value.bytes().take_while(|b| is_token_byte(*b)).count() >= 8 {
                return true;
            }
            from += rel + key.len();
        }
    }
    false
}
