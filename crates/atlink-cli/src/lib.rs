//! `atlink-cli` 库入口，导出通用 stdio ACP 桥接后端供测试与嵌入式调用。

mod agent_jobs;
pub mod bind;
pub mod connect;
pub mod control;
pub mod migrate;
pub mod platform;
pub mod plaza;
pub mod registry;
pub mod runtime;
pub mod service;
pub mod stdio_acp;
pub mod update;

pub use connect::{FoundAgent, command_on_path, detect_agents, detect_agents_on_path};
pub use registry::{ConstructRequest, DedicatedId, RunBackend, construct_backend};
pub use stdio_acp::StdioAcpBackend;
mod acp_runtime;
pub mod antigravity;
pub mod claude;
pub mod codex;
pub mod deepseek;
pub mod gemini;
pub mod grok;
pub mod kimi;
pub mod minimax;
pub mod opencode;
pub mod pi;
pub mod qoder;

mod artifacts;
mod host_features;
