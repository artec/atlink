//! 常驻服务：主进程持锁、循环 IPC，并按实例监督工作进程。
//!
//! 在线只来自该实例工作进程写出的 lifecycle/ready 事件，不把“已启动”当成在线。
//! 无设备登记时保持 W04 单助手路径。本模块不安装真实 LaunchAgent。

mod approvals;
mod assistants;
mod cli;
mod health;
mod host;
mod ledger;
mod pause;
mod projects;
pub use health::{diagnose, last_diagnostic};
pub use spec::{load_instance_spec, load_worker_spec};
pub fn pending_approval(dir: &std::path::Path) -> serde_json::Value {
    approvals::snapshot(dir)
}
mod spec;
mod status;
mod supervise;
mod worker;

pub use assistants::{
    disable_assistant, enable_assistant, enabled_instance_keys, first_instance_unassigned,
    instance_key_for_adapter, instance_key_for_adapter_including_revoked,
    remember_instance_adapter, unassigned_first_instance_key,
};
pub use cli::{
    PreparedRun, prepare_run, run_cli, run_main, run_worker_cli, start_detached_service,
    start_detached_service_with_program, stop_service_for_exclusive_write,
    wait_for_service_stopped,
};
pub use host::{ServiceHost, ServiceOptions};
pub use ledger::LedgerLock;
pub use projects::{ProjectGrant, current_spec};
pub use spec::WorkerSpec;
pub use status::{WorkerStatus, read_worker_status};

/// 连接页只有在实际 ready 之后才能显示在线。
pub fn panel_online_phase(lifecycle_ready: bool) -> &'static str {
    if lifecycle_ready {
        "running"
    } else {
        "connecting"
    }
}

pub const USER_QUIT_FILE: &str = "user-quit";
pub const WORKER_STATUS_FILE: &str = "worker-status.json";
pub const WORKER_SPEC_FILE: &str = "worker-spec.json";
pub const INSTANCE_PAUSE_FILE: &str = "instance-pause.json";
pub const LEDGER_LOCK_FILE: &str = "ledger.lock";
pub const LEGACY_SLOT_KEY: &str = "";
pub const MAX_CONCURRENT_WORKERS: usize = 8;
pub const MAX_START_FAILURES: u32 = 5;

#[cfg(test)]
mod tests;
