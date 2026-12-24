//! 控制面 `update`：真实检查路径。校验失败不得声称已安装。

use super::engine::{UpdateRequest, check_update};
use super::offer::PackageBytes;
use super::trust::production_trust_root;
use crate::control::contract::ControlResponse;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::Path;

pub fn handle_control_update(
    config_root: &Path,
    revision: u64,
    generation: u64,
    payload: &Value,
) -> ControlResponse {
    let req = request_from_payload(config_root, payload);
    let action = payload
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("check");
    let outcome = check_update(&req);
    if action == "apply" {
        if !outcome.available {
            return ControlResponse::err(revision, generation, &outcome.reason);
        }
        if let Err(err) = spawn_apply_worker(config_root, &req) {
            return ControlResponse::err(revision, generation, &err);
        }
        return ControlResponse::ok(
            revision,
            generation,
            json!({
                "available": true,
                "installed": false,
                "started": true,
                "stage": "checking",
                "channel": "stable",
                "version": outcome.version,
                "currentVersion": env!("CARGO_PKG_VERSION"),
                "reason": "started",
                "notes": outcome.notes,
            }),
        );
    }
    ControlResponse::ok(
        revision,
        generation,
        json!({
            "available": outcome.available,
            "installed": false,
            "started": false,
            "channel": if outcome.available { "stable" } else { "none" },
            "version": outcome.version,
            "currentVersion": env!("CARGO_PKG_VERSION"),
            "reason": outcome.reason,
            "notes": outcome.notes,
        }),
    )
}

/// 启动独立更新子进程执行下载、排空、原子切换与新版本拉起，避免与当前 `ServiceHost` 发生 IPC 自锁。
fn spawn_apply_worker(config_root: &Path, req: &UpdateRequest) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("无法定位当前程序：{e}"))?;
    let mut cmd = std::process::Command::new(exe);
    cmd.args(["update", "--yes", "--state-dir"])
        .arg(config_root)
        .env("ATLINK_STATE_DIR", config_root)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    if let Some(remote) = &req.remote {
        cmd.env(super::remote::MANIFEST_URL_ENV, &remote.manifest_url)
            .env(super::remote::NPM_REGISTRY_URL_ENV, &remote.registry_url);
    }
    cmd.spawn()
        .map(|_| ())
        .map_err(|e| format!("无法启动更新进程：{e}"))
}

fn request_from_payload(config_root: &Path, payload: &Value) -> UpdateRequest {
    let mut req = UpdateRequest::production(config_root.to_path_buf());
    if let Some(manifest) = payload.get("manifest") {
        req.manifest = Some(manifest.clone());
    }
    req.trust = production_trust_root();
    req.allow_test_trust_root = false;
    req.registry = registry_from_payload(payload);
    req
}

fn registry_from_payload(payload: &Value) -> BTreeMap<String, PackageBytes> {
    let mut out = BTreeMap::new();
    let Some(map) = payload.get("registry").and_then(Value::as_object) else {
        return out;
    };
    for (name, entry) in map {
        let status = entry["status"].as_str().unwrap_or("missing").to_string();
        let bytes = entry["bytesBase64"]
            .as_str()
            .and_then(|raw| {
                base64::Engine::decode(&base64::engine::general_purpose::STANDARD, raw).ok()
            })
            .unwrap_or_default();
        out.insert(
            name.clone(),
            PackageBytes {
                status,
                bytes,
                reported_digest: entry["reportedDigest"].as_str().map(str::to_string),
            },
        );
    }
    out
}
