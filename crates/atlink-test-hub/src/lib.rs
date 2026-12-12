//! ATLink v0 P0 故障注入测试 Hub 夹具库。

pub mod server;
pub mod store;

pub use server::{
    AgentObservedEvents, EvilBindMode, HubSharedState, HubWsCommand, TestHub,
};
pub use store::{DispatchCrashPoint, HubDeliveryRow, HubRoomMessage, HubStore};
