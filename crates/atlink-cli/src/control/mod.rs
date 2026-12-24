//! 本机控制面：配置、用户级 IPC、单实例锁、管理会话与平台骨架。
//!
//! W03 冻结契约并实现认证层，不启动完整常驻多助手服务。
//! 读写入口：
//! - 配置：[`config::ConfigStore`] 原子读写 `service.json`
//! - 锁：[`lock::InstanceLock`] 独占 `runtime/service.lock`
//! - IPC：[`ipc`] 校验对端用户、协议版本与配置根
//! - 会话：[`session::SessionStore`] 短时配对，凭据不进 URL
//! - HTTP：[`http_auth::authorize_resident`] 保护管理路由

pub mod config;
pub mod contract;
pub mod double;
pub mod http_auth;
pub mod ipc;
pub mod lock;
pub mod platform;
pub mod session;
#[cfg(test)]
pub mod test_support;

pub use config::{ConfigStore, InstanceConfig, ServiceConfig};
pub use contract::{CONTROL_PROTOCOL, ControlOp, ControlRequest, ControlResponse};
pub use double::ControlDouble;
pub use http_auth::{AuthDecision, authorize_resident, is_public_route};
pub use ipc::{IpcClient, IpcServer, bind_user_ipc, verify_peer_owner};
pub use lock::InstanceLock;
pub use platform::{PlatformService, TestPlatform};
pub use session::{ManagementAuth, SESSION_COOKIE, new_management_auth};

/// 管理页固定回环端口，禁止改绑到非本机地址。
pub const PANEL_PORT: u16 = 9527;

/// 管理页只允许绑定的地址。
pub const PANEL_BIND: &str = "127.0.0.1";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlError {
    pub code: &'static str,
    pub message: String,
}

impl ControlError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for ControlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for ControlError {}

pub type Result<T> = std::result::Result<T, ControlError>;

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn random_token() -> Result<String> {
    atlink_client::generate_random_hex_id(16)
        .map_err(|e| ControlError::new("rng_failed", e.to_string()))
}

pub fn ensure_runtime_dir(config_root: &std::path::Path) -> Result<std::path::PathBuf> {
    atlink_client::ensure_secure_dir_0700(config_root)
        .map_err(|e| ControlError::new("config_root", e.to_string()))?;
    let runtime = config_root.join("runtime");
    atlink_client::ensure_secure_dir_0700(&runtime)
        .map_err(|e| ControlError::new("runtime_dir", e.to_string()))?;
    Ok(runtime)
}

pub fn canonical_config_root(config_root: &std::path::Path) -> Result<std::path::PathBuf> {
    atlink_client::ensure_secure_dir_0700(config_root)
        .map_err(|e| ControlError::new("config_root", e.to_string()))?;
    config_root
        .canonicalize()
        .map_err(|e| ControlError::new("config_root", e.to_string()))
}
