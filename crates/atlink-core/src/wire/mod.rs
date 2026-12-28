//! 协议线缆层：ACP v1 / `_cn.at/*` 帧、能力协商、`clientConfig` clamp、域名围栏、
//! 分片双上限重组、全封闭两阶段 MCP 状态机、接力硬配额，以及可选设备登记与维护排空。

pub mod chunk;
pub mod config;
pub mod device_registry;
pub mod ext;
pub mod frames;
pub mod mcp;
pub mod relay;

pub use chunk::{
    CHUNK_REASSEMBLY_TTL_MS, ChunkReassembler, FrameChunk, MAX_CHUNKS_PER_FRAME,
    MAX_CONCURRENT_REASSEMBLY_SLOTS, chunk_payload_limit_for_frame,
    max_reassembled_bytes_for_frame_limit, split_into_chunks,
};
pub use config::{ClientConfig, DEFAULT_MAX_FRAME_BYTES, DomainFence};
pub use device_registry::*;
pub use frames::*;
pub use mcp::{
    MAX_STRUCTURED_MENTIONS, McpAuthError, McpCallRequest, McpTokenRecord, McpTokenRegistry,
    McpTokenState,
};
pub use relay::{
    RELAY_QUOTA_EXCEEDED_CODE, RelayDecision, RelayDispatchContext, RelayQuotaPolicy,
    RelayQuotaReason, evaluate_relay_dispatch,
};
mod preview;
pub use preview::*;
