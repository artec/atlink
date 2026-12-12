//! `atlink-cli` 库入口，导出通用 stdio ACP 桥接后端供测试与嵌入式调用。

pub mod stdio_acp;

pub use stdio_acp::StdioAcpBackend;
