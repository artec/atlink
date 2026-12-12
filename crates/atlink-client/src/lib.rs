//! ATLink v0 同步阻塞本机客户端库（零 Tokio，对齐 CLAT 依赖基线）。

pub mod backend;
pub mod bind;
pub mod error;
pub mod storage;
pub mod transport;

pub use backend::{
    AgentBackend, BackendPermissionRequest, CancelHandle, NoopCancelHandle, PermissionRequester,
    TurnStreamEvent,
};
pub use bind::{
    BindConfirmPrompt, BindDisplayInfo, BindInteraction, BindOptions, TerminalBindInteraction,
    bind_independent_owner_key, build_qr_convenience_url, ensure_rustls_ring_provider,
    perform_device_bind, render_qr_terminal,
};
pub use error::ClientError;
pub use storage::{
    BoundIdentity, IDENTITY_FILE_NAME, LEDGER_FILE_NAME, LocalLedger, atomic_write_0600,
    ensure_secure_dir_0700, generate_random_hex_id,
};
pub use transport::worker::WorkerHeartbeat;
pub use transport::{
    LocalPermissionCommand, ReverseDialConfig, ReverseDialRunner, connect_websocket,
    discover_endpoint,
};
