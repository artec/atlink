//! W20 共用测试夹具。后续工单复用本模块，不改 `bind.rs` 与生产 Hub 设备库。
//!
//! 与 W06 的文件边界：本目录只提供隔离世界、证据、报警与故障注入钩子。
//! 设备登记、`bind.rs`、Hub 设备表由 W06 实现；W06 应调用这里的入口，不要把登记逻辑写进本目录。

mod alarms;
mod clock;
mod crash;
mod delay;
mod evidence;
mod isolate;
mod persist;
mod redact;
mod world;

pub use alarms::{
    alarm_duplicate_execution, alarm_unauthorized_access, alarm_wrong_assistant_routing,
};
pub use clock::ControllableClock;
pub use crash::NamedCrashPoint;
pub use delay::DelayGate;
pub use evidence::{AuthResult, EvidenceLog, PersistenceDiff, PersistenceSnapshot};
pub use isolate::IsolatedHome;
pub use persist::{diff_persistence, snapshot_persistence};
pub use redact::redact_evidence_text;
pub use world::{
    ACCOUNT_ALPHA, ACCOUNT_BETA, ASSISTANT_A, ASSISTANT_B, ASSISTANT_C, ASSISTANT_D,
    AssistantFixture, ComputerFixture, DUPLICATE_LOCAL_TASK_ID, PublicFixtureWorld,
    SAME_COMPUTER_NAME, SAME_PROJECT_SHORT_NAME, SHARED_SESSION_ID,
};
