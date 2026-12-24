//! 冻结的本机控制契约（`atlink-control/0`）。
//!
//! 启动 `start`、唤起 `wake`、快照 `snapshot`、操作状态 `operationStatus`、
//! 暂停 `pause`、退出 `quit`、更新 `update`、平台安装 `platformInstall`。
//! 写操作必须带 `operationId` 与 `expectedRevision`。
//! 过期修订返回 `revision_conflict` 和当前修订；同一 `operationId` 重试返回原结果。
//! `wake` 的 `managementUrl` 不得携带配对凭据或会话令牌。
//! 配对令牌只通过本机 IPC 返回，HTTP 配对走 `Authorization` 或同站 `POST /session`。

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const CONTROL_PROTOCOL: &str = "atlink-control/0";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ControlOp {
    Hello,
    Start,
    Wake,
    Snapshot,
    OperationStatus,
    Pause,
    Quit,
    Update,
    PlatformInstall,
    Configure,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ControlRequest {
    pub protocol: String,
    pub op: ControlOp,
    pub config_root: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_revision: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_key: Option<String>,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub payload: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ControlResponse {
    pub ok: bool,
    pub protocol: String,
    pub revision: u64,
    pub generation: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
}

impl ControlRequest {
    pub fn new(op: ControlOp, config_root: impl Into<String>) -> Self {
        Self {
            protocol: CONTROL_PROTOCOL.into(),
            op,
            config_root: config_root.into(),
            operation_id: None,
            expected_revision: None,
            instance_key: None,
            payload: Value::Null,
        }
    }
}

impl ControlResponse {
    pub fn ok(revision: u64, generation: u64, result: Value) -> Self {
        Self {
            ok: true,
            protocol: CONTROL_PROTOCOL.into(),
            revision,
            generation,
            operation_id: None,
            status: Some("completed".into()),
            error: None,
            result: Some(result),
        }
    }

    pub fn err(revision: u64, generation: u64, error: &str) -> Self {
        Self {
            ok: false,
            protocol: CONTROL_PROTOCOL.into(),
            revision,
            generation,
            operation_id: None,
            status: Some("failed".into()),
            error: Some(error.into()),
            result: None,
        }
    }
}

pub fn is_write_op(op: ControlOp) -> bool {
    matches!(
        op,
        ControlOp::Start
            | ControlOp::Pause
            | ControlOp::Quit
            | ControlOp::Update
            | ControlOp::PlatformInstall
            | ControlOp::Configure
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frozen_ops_roundtrip_json_names() {
        let req = ControlRequest::new(ControlOp::Wake, "/tmp/example");
        let raw = serde_json::to_value(&req).unwrap();
        assert_eq!(raw["op"], "wake");
        assert_eq!(raw["protocol"], CONTROL_PROTOCOL);
        assert_eq!(raw["configRoot"], "/tmp/example");
        let parsed: ControlRequest = serde_json::from_value(raw).unwrap();
        assert_eq!(parsed.op, ControlOp::Wake);
    }
}
