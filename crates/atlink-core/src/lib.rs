//! ATLink v0 严格无 I/O（Sans-I/O）协议核心库。
//!
//! 架构边界（不可违背）：
//! - 零网络、零数据库、零本地文件系统读写、零异步运行时（无 Tokio/Axum/SQLx）；
//! - 协议层永不识别具体 Agent 名称（AL-I11），永不含任何渠道专有字段（AL-I13）；
//! - 严禁硬编码特定平台域名；所有端点校验由调用方注入 `hub_url` 构建 `DomainFence`。

pub mod crypto;
pub mod delivery;
pub mod error;
pub mod plaza;
pub mod sas;
pub mod scrub;
pub mod trust;
pub mod wire;

pub use crypto::{
    Ed25519KeyPair, Ed25519PublicKey, Ed25519Signature, PermApprovalSignInput,
    PermRequestSignInput, canonical_json, sha256_hex_lower,
};
pub use delivery::{
    ConflictPolicy, DEFAULT_FINAL_TEXT_MAX_BYTES, DeliveryAckStatus, DeliveryRecord, DeliveryState,
    DispatchWritePermit, FinalTextAccumulator, HubLeaseTracker, LocalAckDecision, LocalAckInput,
    MAX_DRAFT_PROGRESS_STEPS, ProgressStepRing, ReconcileDecision, RollbackReason,
    RoomTurnFinalizer, SerialCancelDecision, SerialTurnCancelGuard, UnknownOutcomeReason,
    evaluate_local_delivery_ack,
};
pub use error::{
    CoreError, ErrorDisposition, HttpEndpointKind, RedactedBytes, RedactedSecret,
    classify_http_error, classify_ws_close,
};
pub use sas::{
    CROCKFORD_ALPHABET, compute_short_sas, encode_40bit_crockford, format_user_code,
    normalize_user_code, short_sas_digest,
};
pub use scrub::{
    DetailLevel, HOME_PLACEHOLDER, HostOs, OutboundScrubber, VIRTUAL_PROJECT_PREFIX,
    VirtualPathMapper, validate_project_id,
};
pub use trust::{
    ApprovedRemotePermission, AssuranceLevel, BindingChannel, LocalDecisionSource,
    LocalResolutionResult, PendingBindCeremony, PendingPermissionSlot, PermissionOption,
    PermissionOptionKind, PermissionPolicy, PermissionRejection, PermissionSingleFlight,
    RemotePermissionApproval, TrustedKeyRing, TrustedOwnerKey, VerifiedBindPreview,
    filter_outbound_permission_options, is_forbidden_allow_always,
};
pub use wire::{
    AcpPermissionOutcome, AcpPermissionResponse, AgentCapabilities, AssistantCardinality,
    CAP_DEVICE_REGISTRY, CAP_MAINTENANCE_DRAIN, ChunkReassembler, ClientCapabilities, ClientConfig,
    DEFAULT_MAX_FRAME_BYTES, DomainFence, FrameChunk, JsonRpcError, JsonRpcFrame, JsonRpcId,
    MAX_CHUNKS_PER_FRAME, MAX_CONCURRENT_REASSEMBLY_SLOTS, McpAuthError, McpCallRequest,
    McpTokenRegistry, McpTokenState, NegotiatedCapabilities, PROTOCOL_VERSION, RelayDecision,
    RelayDispatchContext, RelayQuotaPolicy, RelayQuotaReason, SessionMetadata, VirtualProjectInfo,
    assistant_cardinality, evaluate_relay_dispatch, negotiate_capabilities, split_into_chunks,
};
