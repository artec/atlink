//! ATLink v0 同步阻塞本机客户端库（零 Tokio，对齐 CLAT 依赖基线）。

pub mod backend;
pub mod bind;
pub mod error;
pub mod plaza;
pub mod registry;
pub mod storage;
pub mod transport;

pub use backend::{
    AgentBackend, BackendPermissionRequest, CancelHandle, NoopCancelHandle, PermissionRequester,
    TurnStreamEvent, take_rejection_reason,
};
pub use bind::{
    BindConfirmPrompt, BindDisplayInfo, BindInteraction, BindOptions, TerminalBindInteraction,
    bind_independent_owner_key, build_qr_convenience_url, ensure_rustls_ring_provider,
    perform_device_bind, render_qr_terminal,
};
pub use error::ClientError;
pub use registry::{
    BoundDeviceOutcome, RegistryClientOptions, add_assistant_for_registered_device,
    add_device_assistant, device_candidates, finish_bind_with_optional_registry,
    is_device_auth_revoked, mark_device_unbound_locally, perform_device_bind_with_registry,
    probe_hub_capabilities, recover_device_assistant, register_device_after_bind,
    rename_registered_device, resume_pending_registry, revoke_device_assistant,
    sync_revoked_assistants, unbind_registered_device, worker_assistant_materials,
};
pub use storage::{
    BoundIdentity, DEVICE_DIR_NAME, DEVICE_REGISTRATION_FILE_NAME, DeviceRegistrationRecord,
    IDENTITY_FILE_NAME, INSTANCE_ENABLEMENT_FILE_NAME, INSTANCES_DIR_NAME, InstanceEnablement,
    LEDGER_FILE_NAME, LocalLedger, REGISTRY_INTENT_FILE_NAME, RegistryIntent, RegistryIntentKind,
    atomic_write_0600, credential_dir, device_dir, ensure_secure_dir_0700, generate_random_hex_id,
    instance_dir, instance_may_accept_work, instances_dir, load_worker_identity,
};
pub use transport::worker::WorkerHeartbeat;
pub use transport::{
    LocalPermissionCommand, ReverseDialConfig, ReverseDialRunner, connect_websocket,
    discover_endpoint,
};
