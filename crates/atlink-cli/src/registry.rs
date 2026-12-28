//! 本机适配器注册表。稳定类型 ID 与展示顺序分开；协议层不引用本模块。

use atlink_client::AgentBackend;
use atlink_core::OutboundScrubber;
use std::path::{Path, PathBuf};

/// 探测入口。展示顺序由本表顺序决定，身份由 `id` 决定。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DetectSpec {
    pub id: &'static str,
    pub label: &'static str,
    pub command: &'static str,
    pub args: &'static [&'static str],
    /// 若该原生命令存在，则隐藏本兼容入口。
    pub hidden_when_present: Option<&'static str>,
}

/// 专属适配器身份。兼容桥没有对应项。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DedicatedId {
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

/// `run` 解析结果。未知命令与不匹配参数走通用 ACP。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunBackend {
    Dedicated(DedicatedId),
    GenericAcp,
}

/// 任务 CLI、面板与存储文件名。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskHooks {
    pub cli: &'static str,
    pub jobs_db: &'static str,
    pub history_file: &'static str,
    pub storage_prefix: &'static str,
}

/// 注册项：稳定 ID、探测、支持参数、任务钩子与存储清单。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdapterRecord {
    pub id: &'static str,
    pub label: &'static str,
    pub command: &'static str,
    pub detect_args: &'static [&'static str],
    pub dedicated: bool,
    pub hooks: Option<TaskHooks>,
}

struct AdapterDef {
    id: &'static str,
    label: &'static str,
    command: &'static str,
    detect_args: &'static [&'static str],
    hidden_when_present: Option<&'static str>,
    dedicated: Option<DedicatedId>,
    run_args: &'static [&'static [&'static str]],
    hooks: Option<TaskHooks>,
}

const fn hooks(
    cli: &'static str,
    jobs_db: &'static str,
    history_file: &'static str,
    storage_prefix: &'static str,
) -> TaskHooks {
    TaskHooks {
        cli,
        jobs_db,
        history_file,
        storage_prefix,
    }
}

/// 展示顺序与身份分离：本表顺序只服务连接页，查找一律用 `id`。
const ADAPTERS: &[AdapterDef] = &[
    AdapterDef {
        id: "codex",
        label: "Codex",
        command: "codex",
        detect_args: &["app-server"],
        hidden_when_present: None,
        dedicated: Some(DedicatedId::Codex),
        run_args: &[&["app-server"], &["app-server", "proxy"]],
        hooks: Some(hooks("codex-tasks", "codex-jobs.sqlite", "", "codex")),
    },
    AdapterDef {
        id: "codex-acp",
        label: "Codex",
        command: "codex-acp",
        detect_args: &[],
        hidden_when_present: Some("codex"),
        dedicated: None,
        run_args: &[],
        hooks: None,
    },
    AdapterDef {
        id: "claude",
        label: "Claude Code",
        command: "claude",
        detect_args: &[],
        hidden_when_present: None,
        dedicated: Some(DedicatedId::Claude),
        run_args: &[&[]],
        hooks: Some(hooks(
            "claude-tasks",
            "claude-jobs.sqlite",
            "claude-deliveries.sqlite",
            "claude",
        )),
    },
    AdapterDef {
        id: "claude-agent-acp",
        label: "Claude Code",
        command: "claude-agent-acp",
        detect_args: &[],
        hidden_when_present: Some("claude"),
        dedicated: None,
        run_args: &[],
        hooks: None,
    },
    AdapterDef {
        id: "grok",
        label: "Grok",
        command: "grok",
        detect_args: &["--no-auto-update", "agent", "stdio"],
        hidden_when_present: None,
        dedicated: Some(DedicatedId::Grok),
        run_args: &[&["--no-auto-update", "agent", "stdio"], &["agent", "stdio"]],
        hooks: Some(hooks(
            "grok-tasks",
            "grok-jobs.sqlite",
            "grok-history.sqlite",
            "grok",
        )),
    },
    AdapterDef {
        id: "opencode",
        label: "OpenCode",
        command: "opencode",
        detect_args: &["acp"],
        hidden_when_present: None,
        dedicated: Some(DedicatedId::OpenCode),
        run_args: &[&["acp"], &["--print-logs", "acp"]],
        hooks: Some(hooks(
            "opencode-tasks",
            "opencode-jobs.sqlite",
            "opencode-history.sqlite",
            "opencode",
        )),
    },
    AdapterDef {
        id: "pi",
        label: "Pi",
        command: "pi",
        detect_args: &["--mode", "rpc"],
        hidden_when_present: None,
        dedicated: Some(DedicatedId::Pi),
        run_args: &[&["--mode", "rpc"], &[]],
        hooks: Some(hooks(
            "pi-tasks",
            "pi-jobs.sqlite",
            "pi-history.sqlite",
            "pi",
        )),
    },
    AdapterDef {
        id: "pi-acp",
        label: "Pi",
        command: "pi-acp",
        detect_args: &[],
        hidden_when_present: Some("pi"),
        dedicated: None,
        run_args: &[],
        hooks: None,
    },
    AdapterDef {
        id: "gemini",
        label: "Gemini",
        command: "gemini",
        detect_args: &["--acp"],
        hidden_when_present: None,
        dedicated: Some(DedicatedId::Gemini),
        run_args: &[&["--acp"], &["--acp", "--sandbox"], &["--acp", "-s"]],
        hooks: Some(hooks(
            "gemini-tasks",
            "gemini-jobs.sqlite",
            "gemini-history.sqlite",
            "gemini",
        )),
    },
    AdapterDef {
        id: "agy",
        label: "Antigravity",
        command: "agy",
        detect_args: &["acp"],
        hidden_when_present: None,
        dedicated: Some(DedicatedId::Antigravity),
        run_args: &[
            &["acp"],
            &["acp", "--sandbox"],
            &["acp", "--process-per-session"],
        ],
        hooks: Some(hooks(
            "agy-tasks",
            "agy-jobs.sqlite",
            "agy-history.sqlite",
            "agy",
        )),
    },
    AdapterDef {
        id: "kimi",
        label: "Kimi",
        command: "kimi",
        detect_args: &["acp"],
        hidden_when_present: None,
        dedicated: Some(DedicatedId::Kimi),
        run_args: &[&["acp"]],
        hooks: Some(hooks(
            "kimi-tasks",
            "kimi-jobs.sqlite",
            "kimi-history.sqlite",
            "kimi",
        )),
    },
    AdapterDef {
        id: "minimax",
        label: "MiniMax",
        command: "mcode",
        detect_args: &["acp"],
        hidden_when_present: None,
        dedicated: Some(DedicatedId::MiniMax),
        run_args: &[&["acp"]],
        hooks: Some(hooks(
            "minimax-tasks",
            "minimax-jobs.sqlite",
            "minimax-history.sqlite",
            "minimax",
        )),
    },
    AdapterDef {
        id: "deepseek",
        label: "DeepSeek",
        command: "dsh",
        detect_args: &["acp"],
        hidden_when_present: None,
        dedicated: Some(DedicatedId::DeepSeek),
        run_args: &[&["acp"], &["--profile", "acp"]],
        hooks: Some(hooks(
            "deepseek-tasks",
            "deepseek-jobs.sqlite",
            "deepseek-history.sqlite",
            "deepseek",
        )),
    },
    AdapterDef {
        id: "copilot",
        label: "Copilot",
        command: "copilot",
        detect_args: &["--acp", "--stdio"],
        hidden_when_present: None,
        dedicated: None,
        run_args: &[],
        hooks: None,
    },
    AdapterDef {
        id: "qoder",
        label: "Qoder",
        command: "qodercli",
        detect_args: &["--acp"],
        hidden_when_present: None,
        dedicated: Some(DedicatedId::Qoder),
        run_args: &[&["--acp"], &["acp"]],
        hooks: Some(hooks(
            "qoder-tasks",
            "qoder-jobs.sqlite",
            "qoder-history.sqlite",
            "qoder",
        )),
    },
];

pub fn detect_specs() -> Vec<DetectSpec> {
    ADAPTERS
        .iter()
        .map(|item| DetectSpec {
            id: item.id,
            label: item.label,
            command: item.command,
            args: item.detect_args,
            hidden_when_present: item.hidden_when_present,
        })
        .collect()
}

pub fn display_order() -> Vec<&'static str> {
    ADAPTERS.iter().map(|item| item.id).collect()
}

pub fn record(id: &str) -> Option<AdapterRecord> {
    ADAPTERS.iter().find(|item| item.id == id).map(record_of)
}

fn record_of(item: &AdapterDef) -> AdapterRecord {
    AdapterRecord {
        id: item.id,
        label: item.label,
        command: item.command,
        detect_args: item.detect_args,
        dedicated: item.dedicated.is_some(),
        hooks: item.hooks,
    }
}

/// 把绝对路径或带目录的命令收成注册表里的命令名。只取文件名，不改探测顺序。
pub fn command_key(command: &str) -> &str {
    let name = std::path::Path::new(command)
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or(command);
    strip_exe_suffix(name)
}

fn strip_exe_suffix(name: &str) -> &str {
    if cfg!(windows) {
        name.strip_suffix(".exe")
            .or_else(|| name.strip_suffix(".EXE"))
            .unwrap_or(name)
    } else {
        name
    }
}

/// 启动前这个助手是否已经有自己的凭据。不会把另一位助手的唯一实例当成已绑定。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchPlan {
    /// `None` 表示根目录上的旧式单助手凭据；`Some(key)` 表示已归属本助手的实例。
    Ready(Option<String>),
    /// 已通过 `atlink bind` 登记首实例但尚未指派助手，首个启动的助手可认领它。
    ClaimFirst(String),
    NeedsBind,
}

/// 命令名对应的适配器。同一命令有多个入口时不猜测。
pub fn adapter_id_for_command(command: &str) -> Option<&'static str> {
    let name = command_key(command);
    let mut matched = detect_specs()
        .into_iter()
        .filter(|item| item.command == name);
    let first = matched.next()?;
    if matched.next().is_some() {
        None
    } else {
        Some(first.id)
    }
}

pub fn launch_plan(root: &Path, adapter_id: &str) -> Result<LaunchPlan, String> {
    if !device_registered(root) && root.join(atlink_client::IDENTITY_FILE_NAME).is_file() {
        return Ok(LaunchPlan::Ready(None));
    }
    if let Some(key) = crate::service::instance_key_for_adapter(root, adapter_id)
        && assistant_has_token(root, &key)
    {
        return Ok(LaunchPlan::Ready(Some(key)));
    }
    if let Some(first_key) = crate::service::unassigned_first_instance_key(root) {
        return Ok(LaunchPlan::ClaimFirst(first_key));
    }
    if crate::service::instance_key_for_adapter_including_revoked(root, adapter_id).is_some() {
        return Ok(LaunchPlan::NeedsBind);
    }
    if device_registered(root) || any_instance_identity(root) {
        return Err("这个助手还没有接入。不能使用另一位助手的连接。".into());
    }
    Ok(LaunchPlan::NeedsBind)
}

/// `cmd_run` 在构造专属适配器之前解析凭据目录。解析结果同时给传输层和后端。
pub fn run_state_dir(
    root: &Path,
    command: &str,
    instance_key: Option<&str>,
) -> Result<PathBuf, String> {
    if let Some(key) = instance_key.map(str::trim).filter(|key| !key.is_empty()) {
        return atlink_client::credential_dir(root, Some(key)).map_err(|err| err.to_string());
    }
    if let Some(adapter_id) = adapter_id_for_command(command) {
        return match launch_plan(root, adapter_id)? {
            LaunchPlan::Ready(Some(key)) => {
                atlink_client::credential_dir(root, Some(&key)).map_err(|err| err.to_string())
            }
            LaunchPlan::Ready(None) => {
                atlink_client::credential_dir(root, None).map_err(|err| err.to_string())
            }
            LaunchPlan::ClaimFirst(key) => {
                crate::service::remember_instance_adapter(root, &key, adapter_id)?;
                atlink_client::credential_dir(root, Some(&key)).map_err(|err| err.to_string())
            }
            LaunchPlan::NeedsBind => Err("这个助手还没有可用的连接。请先接入后再启动。".into()),
        };
    }
    atlink_client::credential_dir(root, None).map_err(|err| err.to_string())
}

pub fn prepend_instance_key(args: &mut Vec<String>, instance_key: Option<&str>) {
    let Some(key) = instance_key.filter(|key| !key.is_empty()) else {
        return;
    };
    args.insert(0, key.to_string());
    args.insert(0, "--instance-key".into());
}

fn device_registered(root: &Path) -> bool {
    atlink_client::DeviceRegistrationRecord::load_from_state_dir(root)
        .ok()
        .is_some_and(|row| !row.unbound)
}

fn any_instance_identity(root: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(root.join(atlink_client::INSTANCES_DIR_NAME)) else {
        return false;
    };
    entries.flatten().any(|entry| {
        entry
            .path()
            .join(atlink_client::IDENTITY_FILE_NAME)
            .is_file()
    })
}

fn assistant_has_token(root: &Path, instance_key: &str) -> bool {
    atlink_client::credential_dir(root, Some(instance_key))
        .ok()
        .and_then(|dir| atlink_client::BoundIdentity::load_from_dir(&dir).ok())
        .is_some_and(|identity| identity.require_agent_token().is_ok())
}

pub fn resolve_run(command: &str, args: &[String]) -> RunBackend {
    let key = command_key(command);
    ADAPTERS
        .iter()
        .find(|item| item.command == key && dedicated_args_match(item, args))
        .and_then(|item| item.dedicated)
        .map(RunBackend::Dedicated)
        .unwrap_or(RunBackend::GenericAcp)
}

fn dedicated_args_match(item: &AdapterDef, args: &[String]) -> bool {
    item.dedicated.is_some()
        && item
            .run_args
            .iter()
            .any(|allowed| args_equal(args, allowed))
}

fn args_equal(args: &[String], allowed: &[&str]) -> bool {
    args.len() == allowed.len() && args.iter().zip(allowed).all(|(got, want)| got == want)
}

pub fn dedicated_for_command(command: &str) -> Option<DedicatedId> {
    let key = command_key(command);
    ADAPTERS
        .iter()
        .find(|item| item.command == key)
        .and_then(|item| item.dedicated)
}

pub fn task_hooks(id: &str) -> Option<TaskHooks> {
    record(id).and_then(|item| item.hooks)
}

pub fn dedicated_capabilities(id: &str) -> bool {
    record(id).is_some_and(|item| item.dedicated)
}

pub fn hooks_for_dedicated(id: DedicatedId) -> TaskHooks {
    ADAPTERS
        .iter()
        .find(|item| item.dedicated == Some(id))
        .and_then(|item| item.hooks)
        .expect("dedicated adapter hooks")
}

impl DedicatedId {
    /// ACP 的 name 是实现标识，title 与本机助手列表展示名一致。
    pub(crate) fn agent_info(self) -> serde_json::Value {
        let id = self.adapter_id();
        let name = match self {
            Self::Antigravity => "antigravity",
            _ => id,
        };
        let title = record(id).expect("registered adapter").label;
        serde_json::json!({"name": name, "title": title, "version": env!("CARGO_PKG_VERSION")})
    }

    pub const fn adapter_id(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Claude => "claude",
            Self::Grok => "grok",
            Self::Antigravity => "agy",
            Self::Gemini => "gemini",
            Self::OpenCode => "opencode",
            Self::Pi => "pi",
            Self::DeepSeek => "deepseek",
            Self::Qoder => "qoder",
            Self::MiniMax => "minimax",
            Self::Kimi => "kimi",
        }
    }
}

/// 构造后端所需的启动参数。专属后端缺能力或项目时必须失败，不得改走通用桥。
pub struct ConstructRequest<'a> {
    pub command: &'a str,
    pub args: &'a [String],
    pub projects: &'a [(String, String)],
    pub state_dir: PathBuf,
    pub scrubber: OutboundScrubber,
    pub history: bool,
    pub allow_loopback: bool,
}

/// 仅由持有实例账本排他锁的工作进程在启动时调用。
pub fn cleanup_attachment_cache(dir: &std::path::Path) {
    crate::acp_runtime::files::cleanup(dir);
}

pub fn construct_backend(request: ConstructRequest<'_>) -> Result<Box<dyn AgentBackend>, String> {
    match resolve_run(request.command, request.args) {
        RunBackend::Dedicated(id) => construct_dedicated(id, request),
        RunBackend::GenericAcp => construct_generic(request),
    }
}

fn construct_generic(request: ConstructRequest<'_>) -> Result<Box<dyn AgentBackend>, String> {
    crate::stdio_acp::StdioAcpBackend::spawn(request.command, request.args, true)
        .map(|backend| Box::new(backend.with_projects(request.projects)) as Box<dyn AgentBackend>)
        .map_err(|e| e.to_string())
}

fn construct_dedicated(
    id: DedicatedId,
    request: ConstructRequest<'_>,
) -> Result<Box<dyn AgentBackend>, String> {
    match id {
        DedicatedId::Codex => finish(
            crate::codex::CodexBackend::new(
                request.command,
                request.args,
                request.projects,
                request.history,
            )
            .map(|backend| backend.with_loopback(request.allow_loopback)),
            request,
        ),
        DedicatedId::Claude => finish(
            crate::claude::ClaudeBackend::with_program(
                request.command,
                request.projects,
                request.history,
            ),
            request,
        ),
        DedicatedId::Grok => finish(
            crate::grok::GrokBackend::new(
                request.command,
                request.args,
                request.projects,
                request.history,
            )
            .map(|backend| backend.with_loopback(request.allow_loopback)),
            request,
        ),
        DedicatedId::Antigravity => finish(
            crate::antigravity::AntigravityBackend::new(
                request.command,
                request.args,
                request.projects,
                request.history,
            ),
            request,
        ),
        DedicatedId::Gemini => finish(
            crate::gemini::GeminiBackend::new(
                request.command,
                request.args,
                request.projects,
                request.history,
            ),
            request,
        ),
        id => construct_dedicated_rest(id, request),
    }
}

fn construct_dedicated_rest(
    id: DedicatedId,
    request: ConstructRequest<'_>,
) -> Result<Box<dyn AgentBackend>, String> {
    match id {
        DedicatedId::OpenCode => finish(
            crate::opencode::OpenCodeBackend::new(
                request.command,
                request.args,
                request.projects,
                request.history,
            ),
            request,
        ),
        DedicatedId::Pi => finish(
            crate::pi::PiBackend::new(
                request.command,
                request.args,
                request.projects,
                request.history,
            ),
            request,
        ),
        DedicatedId::DeepSeek => finish(
            crate::deepseek::DeepSeekBackend::new(
                request.command,
                request.args,
                request.projects,
                request.history,
            ),
            request,
        ),
        DedicatedId::Qoder => finish(
            crate::qoder::QoderBackend::new(
                request.command,
                request.args,
                request.projects,
                request.history,
            ),
            request,
        ),
        DedicatedId::MiniMax => finish(
            crate::minimax::MiniMaxBackend::new(
                request.command,
                request.args,
                request.projects,
                request.history,
            ),
            request,
        ),
        DedicatedId::Kimi => finish(
            crate::kimi::KimiBackend::new(
                request.command,
                request.args,
                request.projects,
                request.history,
            ),
            request,
        ),
        DedicatedId::Codex
        | DedicatedId::Claude
        | DedicatedId::Grok
        | DedicatedId::Antigravity
        | DedicatedId::Gemini => unreachable!("handled by construct_dedicated"),
    }
}

trait AttachState: AgentBackend + Sized + 'static {
    fn apply_loopback(self, allow_loopback: bool) -> Self;
    fn attach_state(
        self,
        dir: PathBuf,
        scrubber: OutboundScrubber,
    ) -> Result<Self, atlink_client::ClientError>;
}

fn finish<B: AttachState>(
    built: Result<B, atlink_client::ClientError>,
    request: ConstructRequest<'_>,
) -> Result<Box<dyn AgentBackend>, String> {
    built
        .map(|backend| backend.apply_loopback(request.allow_loopback))
        .and_then(|backend| backend.attach_state(request.state_dir, request.scrubber))
        .map(|backend| Box::new(backend) as Box<dyn AgentBackend>)
        .map_err(|e| e.to_string())
}

macro_rules! attach_state {
    ($($ty:ty),+ $(,)?) => {$(
        impl AttachState for $ty {
            fn apply_loopback(self, allow_loopback: bool) -> Self {
                <$ty>::with_loopback(self, allow_loopback)
            }
            fn attach_state(
                self,
                dir: PathBuf,
                scrubber: OutboundScrubber,
            ) -> Result<Self, atlink_client::ClientError> {
                self.with_state(dir, scrubber)
            }
        }
    )+};
}

attach_state!(
    crate::codex::CodexBackend,
    crate::claude::ClaudeBackend,
    crate::grok::GrokBackend,
    crate::antigravity::AntigravityBackend,
    crate::gemini::GeminiBackend,
    crate::opencode::OpenCodeBackend,
    crate::pi::PiBackend,
    crate::deepseek::DeepSeekBackend,
    crate::qoder::QoderBackend,
    crate::minimax::MiniMaxBackend,
    crate::kimi::KimiBackend,
);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connect::detect_agents;
    use std::fs;
    use std::path::PathBuf;

    struct DetectCase {
        id: &'static str,
        label: &'static str,
        command: &'static str,
        args: &'static [&'static str],
        dedicated: bool,
    }

    const DETECT_CASES: &[DetectCase] = &[
        DetectCase {
            id: "codex",
            label: "Codex",
            command: "codex",
            args: &["app-server"],
            dedicated: true,
        },
        DetectCase {
            id: "codex-acp",
            label: "Codex",
            command: "codex-acp",
            args: &[],
            dedicated: false,
        },
        DetectCase {
            id: "claude",
            label: "Claude Code",
            command: "claude",
            args: &[],
            dedicated: true,
        },
        DetectCase {
            id: "claude-agent-acp",
            label: "Claude Code",
            command: "claude-agent-acp",
            args: &[],
            dedicated: false,
        },
        DetectCase {
            id: "grok",
            label: "Grok",
            command: "grok",
            args: &["--no-auto-update", "agent", "stdio"],
            dedicated: true,
        },
        DetectCase {
            id: "opencode",
            label: "OpenCode",
            command: "opencode",
            args: &["acp"],
            dedicated: true,
        },
        DetectCase {
            id: "pi",
            label: "Pi",
            command: "pi",
            args: &["--mode", "rpc"],
            dedicated: true,
        },
        DetectCase {
            id: "pi-acp",
            label: "Pi",
            command: "pi-acp",
            args: &[],
            dedicated: false,
        },
        DetectCase {
            id: "gemini",
            label: "Gemini",
            command: "gemini",
            args: &["--acp"],
            dedicated: true,
        },
        DetectCase {
            id: "agy",
            label: "Antigravity",
            command: "agy",
            args: &["acp"],
            dedicated: true,
        },
        DetectCase {
            id: "kimi",
            label: "Kimi",
            command: "kimi",
            args: &["acp"],
            dedicated: true,
        },
        DetectCase {
            id: "minimax",
            label: "MiniMax",
            command: "mcode",
            args: &["acp"],
            dedicated: true,
        },
        DetectCase {
            id: "deepseek",
            label: "DeepSeek",
            command: "dsh",
            args: &["acp"],
            dedicated: true,
        },
        DetectCase {
            id: "copilot",
            label: "Copilot",
            command: "copilot",
            args: &["--acp", "--stdio"],
            dedicated: false,
        },
        DetectCase {
            id: "qoder",
            label: "Qoder",
            command: "qodercli",
            args: &["--acp"],
            dedicated: true,
        },
    ];

    struct RunCase {
        command: &'static str,
        args: &'static [&'static str],
        backend: RunBackend,
    }

    const RUN_CASES: &[RunCase] = &[
        RunCase {
            command: "codex",
            args: &["app-server"],
            backend: RunBackend::Dedicated(DedicatedId::Codex),
        },
        RunCase {
            command: "codex",
            args: &["app-server", "proxy"],
            backend: RunBackend::Dedicated(DedicatedId::Codex),
        },
        RunCase {
            command: "claude",
            args: &[],
            backend: RunBackend::Dedicated(DedicatedId::Claude),
        },
        RunCase {
            command: "grok",
            args: &["--no-auto-update", "agent", "stdio"],
            backend: RunBackend::Dedicated(DedicatedId::Grok),
        },
        RunCase {
            command: "grok",
            args: &["agent", "stdio"],
            backend: RunBackend::Dedicated(DedicatedId::Grok),
        },
        RunCase {
            command: "agy",
            args: &["acp"],
            backend: RunBackend::Dedicated(DedicatedId::Antigravity),
        },
        RunCase {
            command: "agy",
            args: &["acp", "--sandbox"],
            backend: RunBackend::Dedicated(DedicatedId::Antigravity),
        },
        RunCase {
            command: "agy",
            args: &["acp", "--process-per-session"],
            backend: RunBackend::Dedicated(DedicatedId::Antigravity),
        },
        RunCase {
            command: "gemini",
            args: &["--acp"],
            backend: RunBackend::Dedicated(DedicatedId::Gemini),
        },
        RunCase {
            command: "gemini",
            args: &["--acp", "--sandbox"],
            backend: RunBackend::Dedicated(DedicatedId::Gemini),
        },
        RunCase {
            command: "gemini",
            args: &["--acp", "-s"],
            backend: RunBackend::Dedicated(DedicatedId::Gemini),
        },
        RunCase {
            command: "opencode",
            args: &["acp"],
            backend: RunBackend::Dedicated(DedicatedId::OpenCode),
        },
        RunCase {
            command: "opencode",
            args: &["--print-logs", "acp"],
            backend: RunBackend::Dedicated(DedicatedId::OpenCode),
        },
        RunCase {
            command: "pi",
            args: &["--mode", "rpc"],
            backend: RunBackend::Dedicated(DedicatedId::Pi),
        },
        RunCase {
            command: "pi",
            args: &[],
            backend: RunBackend::Dedicated(DedicatedId::Pi),
        },
        RunCase {
            command: "dsh",
            args: &["acp"],
            backend: RunBackend::Dedicated(DedicatedId::DeepSeek),
        },
        RunCase {
            command: "dsh",
            args: &["--profile", "acp"],
            backend: RunBackend::Dedicated(DedicatedId::DeepSeek),
        },
        RunCase {
            command: "qodercli",
            args: &["--acp"],
            backend: RunBackend::Dedicated(DedicatedId::Qoder),
        },
        RunCase {
            command: "qodercli",
            args: &["acp"],
            backend: RunBackend::Dedicated(DedicatedId::Qoder),
        },
        RunCase {
            command: "mcode",
            args: &["acp"],
            backend: RunBackend::Dedicated(DedicatedId::MiniMax),
        },
        RunCase {
            command: "kimi",
            args: &["acp"],
            backend: RunBackend::Dedicated(DedicatedId::Kimi),
        },
        RunCase {
            command: "copilot",
            args: &["--acp", "--stdio"],
            backend: RunBackend::GenericAcp,
        },
        RunCase {
            command: "codex-acp",
            args: &[],
            backend: RunBackend::GenericAcp,
        },
        RunCase {
            command: "claude-agent-acp",
            args: &[],
            backend: RunBackend::GenericAcp,
        },
        RunCase {
            command: "pi-acp",
            args: &[],
            backend: RunBackend::GenericAcp,
        },
        RunCase {
            command: "unknown-agent",
            args: &["acp"],
            backend: RunBackend::GenericAcp,
        },
        RunCase {
            command: "codex",
            args: &["exec"],
            backend: RunBackend::GenericAcp,
        },
        RunCase {
            command: "claude",
            args: &["--print"],
            backend: RunBackend::GenericAcp,
        },
    ];

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "atlink-registry-{tag}-{}",
            atlink_client::generate_random_hex_id(8).unwrap()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_cmd(dir: &std::path::Path, name: &str, body: &[u8]) {
        fs::write(dir.join(name), body).unwrap();
    }

    fn args_of(raw: &[&str]) -> Vec<String> {
        raw.iter().map(|item| (*item).to_string()).collect()
    }

    fn dummy_scrubber() -> OutboundScrubber {
        let mapper = atlink_core::VirtualPathMapper::new(atlink_core::HostOs::Posix, None).unwrap();
        OutboundScrubber::new(atlink_core::DetailLevel::Summary, mapper)
    }

    #[test]
    fn detect_table_covers_dedicated_and_compat_bridges() {
        assert_eq!(DETECT_CASES.len(), 15);
        for case in DETECT_CASES {
            let dir = temp_dir(case.id);
            write_cmd(&dir, case.command, b"stub");
            let found = detect_agents(std::slice::from_ref(&dir));
            assert_eq!(found.len(), 1, "{}", case.id);
            assert_eq!(found[0].id, case.id);
            assert_eq!(found[0].label, case.label);
            assert_eq!(found[0].command, case.command);
            assert_eq!(found[0].args, args_of(case.args));
            assert_eq!(dedicated_capabilities(case.id), case.dedicated);
            assert_eq!(task_hooks(case.id).is_some(), case.dedicated);
            let rec = record(case.id).expect(case.id);
            assert_eq!(rec.id, case.id);
            assert_eq!(rec.command, case.command);
            assert_eq!(rec.dedicated, case.dedicated);
            fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn run_table_keeps_old_factory_semantics() {
        for case in RUN_CASES {
            assert_eq!(
                resolve_run(case.command, &args_of(case.args)),
                case.backend,
                "{} {:?}",
                case.command,
                case.args
            );
        }
    }

    #[test]
    fn native_preferred_over_compat_regardless_of_path_order() {
        let native = temp_dir("native");
        let compat = temp_dir("compat");
        write_cmd(&native, "claude", b"native-claude");
        write_cmd(&compat, "claude-agent-acp", b"compat-claude");
        write_cmd(&native, "codex", b"native-codex");
        write_cmd(&compat, "codex-acp", b"compat-codex");
        write_cmd(&native, "pi", b"native-pi");
        write_cmd(&compat, "pi-acp", b"compat-pi");

        for dirs in [
            vec![native.clone(), compat.clone()],
            vec![compat.clone(), native.clone()],
        ] {
            let found = detect_agents(&dirs);
            let ids: Vec<_> = found.iter().map(|item| item.id).collect();
            assert_eq!(ids, vec!["codex", "claude", "pi"]);
            assert!(found.iter().all(|item| dedicated_capabilities(item.id)));
        }
        fs::remove_dir_all(native).unwrap();
        fs::remove_dir_all(compat).unwrap();
    }

    #[test]
    fn same_name_replacement_does_not_drift_identity() {
        let dir = temp_dir("replace");
        write_cmd(&dir, "claude", b"original-claude");
        write_cmd(&dir, "claude-agent-acp", b"compat");
        let first = detect_agents(std::slice::from_ref(&dir));
        assert_eq!(first[0].id, "claude");
        write_cmd(&dir, "claude", b"replaced-bytes-not-claude-code");
        let second = detect_agents(std::slice::from_ref(&dir));
        assert_eq!(second[0].id, "claude");
        assert_eq!(second[0].command, "claude");
        assert_eq!(
            resolve_run("claude", &[]),
            RunBackend::Dedicated(DedicatedId::Claude)
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn display_order_is_independent_from_adapter_id() {
        let order = display_order();
        assert_eq!(
            order,
            [
                "codex",
                "codex-acp",
                "claude",
                "claude-agent-acp",
                "grok",
                "opencode",
                "pi",
                "pi-acp",
                "gemini",
                "agy",
                "kimi",
                "minimax",
                "deepseek",
                "copilot",
                "qoder",
            ]
        );
        for (index, id) in order.iter().enumerate() {
            let rec = record(id).unwrap();
            assert_eq!(rec.id, *id);
            assert_ne!(rec.id, index.to_string());
        }
        assert_eq!(record("agy").unwrap().id, "agy");
        assert_eq!(record("minimax").unwrap().command, "mcode");
    }

    #[test]
    fn compat_labels_do_not_grant_dedicated_hooks() {
        for id in ["codex-acp", "claude-agent-acp", "pi-acp", "copilot"] {
            assert!(!dedicated_capabilities(id), "{id}");
            assert!(task_hooks(id).is_none(), "{id}");
            assert_eq!(dedicated_for_command(record(id).unwrap().command), None);
        }
        assert_eq!(dedicated_for_command("claude"), Some(DedicatedId::Claude));
        assert_eq!(dedicated_for_command("codex"), Some(DedicatedId::Codex));
        assert_eq!(dedicated_for_command("pi"), Some(DedicatedId::Pi));
    }

    #[test]
    fn dedicated_storage_and_task_cli_are_stable() {
        let expected = [
            (DedicatedId::Codex, "codex-tasks", "codex-jobs.sqlite", ""),
            (
                DedicatedId::Claude,
                "claude-tasks",
                "claude-jobs.sqlite",
                "claude-deliveries.sqlite",
            ),
            (
                DedicatedId::Grok,
                "grok-tasks",
                "grok-jobs.sqlite",
                "grok-history.sqlite",
            ),
            (
                DedicatedId::Antigravity,
                "agy-tasks",
                "agy-jobs.sqlite",
                "agy-history.sqlite",
            ),
            (
                DedicatedId::Gemini,
                "gemini-tasks",
                "gemini-jobs.sqlite",
                "gemini-history.sqlite",
            ),
            (
                DedicatedId::OpenCode,
                "opencode-tasks",
                "opencode-jobs.sqlite",
                "opencode-history.sqlite",
            ),
            (
                DedicatedId::Pi,
                "pi-tasks",
                "pi-jobs.sqlite",
                "pi-history.sqlite",
            ),
            (
                DedicatedId::DeepSeek,
                "deepseek-tasks",
                "deepseek-jobs.sqlite",
                "deepseek-history.sqlite",
            ),
            (
                DedicatedId::Qoder,
                "qoder-tasks",
                "qoder-jobs.sqlite",
                "qoder-history.sqlite",
            ),
            (
                DedicatedId::MiniMax,
                "minimax-tasks",
                "minimax-jobs.sqlite",
                "minimax-history.sqlite",
            ),
            (
                DedicatedId::Kimi,
                "kimi-tasks",
                "kimi-jobs.sqlite",
                "kimi-history.sqlite",
            ),
        ];
        for (id, cli, jobs, history) in expected {
            let hooks = task_hooks(id.adapter_id()).unwrap();
            assert_eq!(hooks.cli, cli);
            assert_eq!(hooks.jobs_db, jobs);
            assert_eq!(hooks.history_file, history);
        }
        assert_eq!(
            task_hooks("codex").unwrap().history_file,
            "",
            "Codex 历史走官方会话，不另建 ATLink 历史库"
        );
    }

    #[test]
    fn dedicated_backends_construct_without_spawning_generic_bridge() {
        let project = temp_dir("project");
        let projects = vec![("default".into(), project.to_string_lossy().into_owned())];
        for case in DETECT_CASES.iter().filter(|case| case.dedicated) {
            let args = args_of(case.args);
            let state_dir = temp_dir(case.id);
            let backend = construct_backend(ConstructRequest {
                command: case.command,
                args: &args,
                projects: &projects,
                state_dir: state_dir.clone(),
                scrubber: dummy_scrubber(),
                history: false,
                allow_loopback: false,
            });
            assert!(backend.is_ok(), "{}", case.id);
            fs::remove_dir_all(state_dir).unwrap();
        }
        fs::remove_dir_all(project).unwrap();
    }

    #[test]
    fn dedicated_backend_missing_project_does_not_fall_back() {
        let state_dir = temp_dir("no-project");
        let err = crate::registry::construct_backend(ConstructRequest {
            command: "claude",
            args: &[],
            projects: &[],
            state_dir: state_dir.clone(),
            scrubber: dummy_scrubber(),
            history: false,
            allow_loopback: false,
        })
        .err()
        .expect("native backend must fail instead of falling back");
        assert!(!err.is_empty());
        fs::remove_dir_all(state_dir).unwrap();
        assert_eq!(
            resolve_run("claude", &[]),
            RunBackend::Dedicated(DedicatedId::Claude)
        );
    }

    #[test]
    fn absolute_program_path_keeps_dedicated_factory() {
        assert_eq!(command_key("/usr/local/bin/claude"), "claude");
        assert_eq!(
            resolve_run("/usr/local/bin/claude", &[]),
            RunBackend::Dedicated(DedicatedId::Claude)
        );
        assert_eq!(
            resolve_run("/opt/homebrew/bin/codex", &args_of(&["app-server"])),
            RunBackend::Dedicated(DedicatedId::Codex)
        );
        assert_eq!(
            dedicated_for_command("/usr/local/bin/claude"),
            Some(DedicatedId::Claude)
        );
        let project = temp_dir("abs-project");
        let state_dir = temp_dir("abs-state");
        let projects = vec![("default".into(), project.to_string_lossy().into_owned())];
        let backend = construct_backend(ConstructRequest {
            command: "/usr/local/bin/claude",
            args: &[],
            projects: &projects,
            state_dir: state_dir.clone(),
            scrubber: dummy_scrubber(),
            history: false,
            allow_loopback: false,
        });
        assert!(backend.is_ok());
        fs::remove_dir_all(project).unwrap();
        fs::remove_dir_all(state_dir).unwrap();
    }

    #[test]
    fn absolute_path_does_not_match_basename_incorrectly() {
        assert_eq!(
            resolve_run("/usr/local/bin/claude-agent-acp", &[]),
            RunBackend::GenericAcp
        );
        assert_eq!(
            resolve_run("/usr/local/bin/notclaude", &[]),
            RunBackend::GenericAcp
        );
        assert_eq!(
            resolve_run("/usr/local/bin/claude", &args_of(&["--print"])),
            RunBackend::GenericAcp
        );
        assert_eq!(
            dedicated_for_command("/usr/local/bin/claude-agent-acp"),
            None
        );
        let state_dir = temp_dir("abs-miss");
        let err = construct_backend(ConstructRequest {
            command: "/usr/local/bin/claude",
            args: &[],
            projects: &[],
            state_dir: state_dir.clone(),
            scrubber: dummy_scrubber(),
            history: false,
            allow_loopback: false,
        })
        .err()
        .expect("absolute native path must fail instead of falling back");
        assert!(!err.is_empty());
        fs::remove_dir_all(state_dir).unwrap();
    }
}

#[cfg(test)]
mod run_layout {
    use super::{ConstructRequest, construct_backend, run_state_dir};
    use crate::service::remember_instance_adapter;
    use atlink_client::{BoundIdentity, ensure_secure_dir_0700, instance_dir};
    use atlink_core::{
        AssuranceLevel, DetailLevel, Ed25519KeyPair, HostOs, OutboundScrubber, RedactedSecret,
        TrustedKeyRing, TrustedOwnerKey, VirtualPathMapper,
    };
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD as BASE64;
    use std::fs;
    use std::path::{Path, PathBuf};

    #[test]
    fn dedicated_run_uses_instance_dir_without_root_sqlite() {
        let root = temp_root();
        let project = root.join("project");
        fs::create_dir_all(&project).unwrap();
        let project = project.canonicalize().unwrap().display().to_string();
        let cases = [
            ("codex", "inst-key-0011", vec!["app-server".to_string()]),
            ("claude", "inst-key-0012", vec![]),
            (
                "grok",
                "inst-key-0013",
                vec![
                    "--no-auto-update".to_string(),
                    "agent".to_string(),
                    "stdio".to_string(),
                ],
            ),
            ("mcode", "inst-key-0014", vec!["acp".to_string()]),
        ];
        for (command, key, args) in cases {
            let adapter = super::adapter_id_for_command(command).unwrap();
            seed(&root, key, adapter);
            let cred = run_state_dir(&root, command, None).unwrap();
            assert_eq!(cred, instance_dir(&root, key).unwrap(), "{command}");
            let projects = [("default".to_string(), project.clone())];
            construct_backend(ConstructRequest {
                command,
                args: &args,
                projects: &projects,
                state_dir: cred,
                scrubber: scrubber(),
                history: true,
                allow_loopback: false,
            })
            .unwrap_or_else(|err| panic!("{command}: {err}"));
            assert!(!root_sqlite(&root), "{command} 在根目录留下了 sqlite");
        }
        let _ = fs::remove_dir_all(root);
    }

    fn temp_root() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "atlink-run-layout-{}-{}",
            std::process::id(),
            atlink_client::generate_random_hex_id(4).unwrap()
        ));
        let _ = fs::remove_dir_all(&dir);
        ensure_secure_dir_0700(&dir).unwrap();
        dir
    }

    fn seed(root: &Path, key: &str, adapter: &str) {
        let dir = instance_dir(root, key).unwrap();
        identity().save_to_dir(&dir).unwrap();
        remember_instance_adapter(root, key, adapter).unwrap();
    }

    fn identity() -> BoundIdentity {
        let (pkcs8, _) = Ed25519KeyPair::generate().unwrap();
        let owner = Ed25519KeyPair::from_seed(&[0x55; 32]).unwrap();
        BoundIdentity {
            hub_url: "https://link.example.test".into(),
            discovery_url: "https://link.example.test/link/v0/endpoint".into(),
            agent_id: "ag-layout".into(),
            agent_token: Some(RedactedSecret::new("tok-layout")),
            ledger_id: "ledger-layout".into(),
            instance_id: "instance-layout".into(),
            host_signing_pkcs8_base64: RedactedSecret::new(BASE64.encode(pkcs8.expose_bytes())),
            keyring: TrustedKeyRing::with_anchor(TrustedOwnerKey {
                key_id: owner.public_key().default_key_id(),
                public_key: owner.public_key(),
                assurance_level: AssuranceLevel::Aal1HubHosted,
            }),
        }
    }

    fn scrubber() -> OutboundScrubber {
        let mapper = VirtualPathMapper::new(HostOs::Posix, None).unwrap();
        OutboundScrubber::new(DetailLevel::Summary, mapper)
    }

    fn root_sqlite(root: &Path) -> bool {
        fs::read_dir(root).unwrap().flatten().any(|entry| {
            entry.path().is_file() && entry.file_name().to_string_lossy().contains("sqlite")
        })
    }
}
