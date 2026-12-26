//! 更新器与事务恢复。未验证内容不得运行；预检不接真实账号。
//!
//! 校验顺序：信任根 → 签名 → 本机兼容 → 五包公开 → 本地 size/SHA-256。
//! 同源 digest 不是独立信任。生产信任根目前为空。

mod cli;
mod control;
mod dispatch;
mod download;
mod drain;
mod engine;
mod error;
mod extract;
mod host;
mod inject;
mod journal;
mod layout;
mod ledger;
mod lock;
mod manifest;
mod offer;
mod platform;
mod recover;
mod remote;
mod schedule;
mod selfcheck;
mod trust;

pub use cli::run_cli;
pub use control::handle_control_update;
pub use dispatch::dispatch_current_if_launcher;
pub use download::refuse_unverified_run;
pub use engine::{
    UpdateOutcome, UpdateRequest, apply_update, check_update, ensure_stable_program_installed,
    recover_update,
};
pub use error::{Result, UpdateError};
pub use extract::{
    app_is_signed, find_macos_app, install_macos_app_atomic, verify_macos_app_signature,
};
pub use host::{IpcGate, MemoryGate, ServiceGate};
pub use inject::FaultInject;
pub use journal::{UpdateJournal, UpdateStage, load_journal};
pub use layout::{ProgramLayout, installed_current_binary};
pub use ledger::{capture_ledger_mark, restore_ledger_snapshot, save_ledger_mark};
pub use lock::UpdateLock;
pub use manifest::{MANIFEST_SCHEMA, SIGNING_PREFIX, verify_manifest};
pub use offer::{OfferInput, PackageBytes, evaluate_offer};
pub use platform::{RELEASE_PACKAGES, host_target};
pub use recover::resume_after_crash;
pub use remote::{
    DEFAULT_MANIFEST_URL, DEFAULT_NPM_REGISTRY_URL, HttpPackageSource, MANIFEST_URL_ENV,
    NPM_REGISTRY_URL_ENV, RemoteUpdateConfig, cdn_tarball_url, fetch_remote_manifest,
    npm_package_version_url, npm_tarball_url, probe_npm_release_packages, probe_release_packages,
};
pub use schedule::{
    DAILY_CHECK_INTERVAL, STARTUP_CHECK_DELAY, UPDATE_CHECK_STATE_FILE, UPDATE_PREFS_FILE,
    UpdateCheckState, UpdatePrefs, load_update_check_state, load_update_prefs,
    record_manual_check_outcome, run_scheduled_check_once, save_update_check_state,
    save_update_prefs, spawn_periodic_update_checker, update_check_snapshot,
};
pub use trust::{TrustRoot, production_trust_root, test_trust_root};
