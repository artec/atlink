//! ATLink v0 P0 故障注入测试 Hub 夹具库。

pub mod fixtures;
pub mod registry;
pub mod server;
pub mod store;

pub use fixtures::{
    ACCOUNT_ALPHA, ACCOUNT_BETA, ASSISTANT_A, ASSISTANT_B, ASSISTANT_C, ControllableClock,
    DelayGate, IsolatedHome, NamedCrashPoint, PublicFixtureWorld,
};
pub use server::{AgentObservedEvents, EvilBindMode, HubSharedState, HubWsCommand, TestHub};
pub use store::{DispatchCrashPoint, HubDeliveryRow, HubRoomMessage, HubStore};
