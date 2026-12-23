//! `atlink-cli` 库入口，导出通用 stdio ACP 桥接后端供测试与嵌入式调用。

mod agent_jobs;
pub mod connect;
pub mod stdio_acp;

pub use connect::{FoundAgent, command_on_path, detect_agents, detect_agents_on_path};
pub use stdio_acp::StdioAcpBackend;
mod acp_simple;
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
