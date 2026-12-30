//! ATLink Plaza v0 参考隔离宿主与多城居民客户端（完全域名中立）。

pub mod bind;
pub mod host;
pub mod runner;
pub mod sandbox;
pub mod storage;

pub use bind::{PlazaBindOptions, perform_plaza_bind};
pub use host::{PlazaHostConfig, PlazaHostRunner};
pub use runner::{PlazaMcpClient, PlazaToolResult};
pub use sandbox::{
    DEFAULT_SANDBOX_TIMEOUT, FORBIDDEN_LOCAL_CONTROL_PORTS, MAX_SANDBOX_STDOUT_BYTES,
    PlazaSandboxConfig, SandboxCandidateOutput, SandboxTaskInput, run_sandboxed_worker,
    run_sandboxed_worker_with_secrets,
};
pub use storage::{
    PLAZA_IDENTITY_FILE_NAME, PLAZA_LEDGER_FILE_NAME, PLAZA_ROOT_DIR_NAME, PlazaDeliveryCheck,
    PlazaResidentIdentity, PlazaTaskLedger, canonical_city_origin, is_safe_resident_id,
    list_plaza_identities, plaza_resident_dir,
};
