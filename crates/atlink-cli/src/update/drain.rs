//! 等待空闲与维护排空。未协商 `cn.at/maintenance.drain` 时推迟自动切换。

use super::error::{Result, UpdateError};
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BusyAssistant {
    pub key: String,
    pub reason: String,
}

#[derive(Debug, Clone)]
pub struct DrainView {
    pub paused: bool,
    pub online: bool,
    pub actual_state: String,
    pub drain_negotiated: bool,
    pub in_flight: u64,
    pub assistants: Vec<BusyAssistant>,
}

pub fn drain_view_from_snapshot(snapshot: &Value) -> DrainView {
    let assistants = blocking_assistants(snapshot);
    DrainView {
        paused: snapshot["paused"].as_bool().unwrap_or(false),
        online: snapshot["online"].as_bool().unwrap_or(false),
        actual_state: snapshot["actualState"].as_str().unwrap_or("").to_string(),
        drain_negotiated: snapshot_drain_negotiated(snapshot),
        in_flight: snapshot["inFlight"].as_u64().unwrap_or(0),
        assistants,
    }
}

fn snapshot_drain_negotiated(snapshot: &Value) -> bool {
    if snapshot["drainNegotiated"] == true {
        return true;
    }
    snapshot["capabilities"]["cn.at/maintenance.drain"] == true
}

pub fn blocking_assistants(snapshot: &Value) -> Vec<BusyAssistant> {
    let mut out = Vec::new();
    if let Some(instances) = snapshot["instances"].as_array() {
        for item in instances {
            if instance_busy(item) {
                out.push(BusyAssistant {
                    key: item["instanceKey"]
                        .as_str()
                        .or_else(|| item["adapterId"].as_str())
                        .unwrap_or("instance")
                        .into(),
                    reason: item["actualState"].as_str().unwrap_or("busy").into(),
                });
            }
        }
    }
    if out.is_empty() && snapshot_busy(snapshot) {
        out.push(BusyAssistant {
            key: "default".into(),
            reason: snapshot["actualState"].as_str().unwrap_or("busy").into(),
        });
    }
    out
}

fn instance_busy(item: &Value) -> bool {
    let state = item["actualState"].as_str().unwrap_or("");
    matches!(state, "running" | "waiting_approval" | "busy")
        || item["inFlight"].as_u64().unwrap_or(0) > 0
}

fn snapshot_busy(snapshot: &Value) -> bool {
    let state = snapshot["actualState"].as_str().unwrap_or("");
    matches!(state, "running" | "waiting_approval" | "busy")
        || snapshot["inFlight"].as_u64().unwrap_or(0) > 0
}

pub fn require_drain_or_postpone(view: &DrainView, auto_switch: bool) -> Result<()> {
    if view.drain_negotiated {
        return Ok(());
    }
    if auto_switch {
        return Err(UpdateError::new(
            "drain-unsupported",
            "未协商排空，推迟自动切换",
        ));
    }
    Err(UpdateError::new(
        "drain-unsupported",
        "未协商排空，不能假定本机空闲就没有在途消息",
    ))
}

pub fn require_idle(view: &DrainView) -> Result<()> {
    let running = view.online && !view.paused && snapshot_busy_view(view);
    if view.assistants.is_empty() && view.in_flight == 0 && !running && !snapshot_busy_view(view) {
        return Ok(());
    }
    Err(UpdateError::new(
        "busy-turn",
        format!(
            "仍有助手忙碌：{}",
            view.assistants
                .iter()
                .map(|item| item.key.as_str())
                .collect::<Vec<_>>()
                .join(",")
        ),
    ))
}

fn snapshot_busy_view(view: &DrainView) -> bool {
    matches!(
        view.actual_state.as_str(),
        "running" | "waiting_approval" | "busy"
    )
}

pub fn timeout_restore_needed(elapsed_ms: u64, deadline_ms: u64) -> bool {
    elapsed_ms >= deadline_ms
}
