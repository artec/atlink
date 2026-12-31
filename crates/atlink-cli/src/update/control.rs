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
    let action = payload
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("check");
    if action == "setAutoUpdate" {
        return handle_set_auto_update(config_root, revision, generation, payload);
    }
    let req = request_from_payload(config_root, payload);
    if action == "apply"
        && can_skip_apply_precheck(payload)
        && let Some((version, notes)) = cached_available_update(config_root)
    {
        return start_apply_response(
            config_root,
            revision,
            generation,
            &req,
            Some(version),
            notes,
        );
    }
    let outcome = check_update(&req);
    super::schedule::record_manual_check_outcome(config_root, &outcome);
    if action == "apply" {
        if !outcome.available {
            return ControlResponse::err(revision, generation, &outcome.reason);
        }
        return start_apply_response(
            config_root,
            revision,
            generation,
            &req,
            outcome.version,
            outcome.notes,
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
            "autoUpdate": super::schedule::load_update_prefs(config_root).auto_update,
        }),
    )
}

fn can_skip_apply_precheck(payload: &Value) -> bool {
    payload.get("skipPrecheck").and_then(Value::as_bool) == Some(true)
        && payload.get("manifest").is_none()
        && payload.get("registry").is_none()
}

fn cached_available_update(config_root: &Path) -> Option<(String, String)> {
    let state = super::schedule::load_update_check_state(config_root)?;
    if !state.available {
        return None;
    }
    let version = state.version?;
    super::manifest::compare_stable_version(&version, env!("CARGO_PKG_VERSION"))
        .is_ok_and(|ord| ord > 0)
        .then_some((version, state.notes))
}

fn start_apply_response(
    config_root: &Path,
    revision: u64,
    generation: u64,
    req: &UpdateRequest,
    version: Option<String>,
    notes: String,
) -> ControlResponse {
    if let Err(err) = spawn_apply_worker(config_root, req) {
        return ControlResponse::err(revision, generation, &err);
    }
    ControlResponse::ok(
        revision,
        generation,
        json!({
            "available": true,
            "installed": false,
            "started": true,
            "stage": "checking",
            "channel": "stable",
            "version": version,
            "currentVersion": env!("CARGO_PKG_VERSION"),
            "reason": "started",
            "notes": notes,
            "autoUpdate": super::schedule::load_update_prefs(config_root).auto_update,
        }),
    )
}

fn handle_set_auto_update(
    config_root: &Path,
    revision: u64,
    generation: u64,
    payload: &Value,
) -> ControlResponse {
    let Some(enabled) = payload.get("autoUpdate").and_then(Value::as_bool) else {
        return ControlResponse::err(revision, generation, "invalid_payload");
    };
    let prefs = super::schedule::UpdatePrefs {
        auto_update: enabled,
    };
    if let Err(err) = super::schedule::save_update_prefs(config_root, &prefs) {
        return ControlResponse::err(revision, generation, &err.message);
    }
    ControlResponse::ok(
        revision,
        generation,
        json!({
            "autoUpdate": enabled,
            "updated": true,
        }),
    )
}

/// 启动独立更新子进程执行下载、排空、原子切换与新版本拉起，避免与当前 `ServiceHost` 发生 IPC 自锁。
pub(super) fn spawn_apply_worker(config_root: &Path, req: &UpdateRequest) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("无法定位当前程序：{e}"))?;
    let log_dir = config_root.join("recovery");
    let _ = atlink_client::ensure_secure_dir_0700(&log_dir);
    let log_path = log_dir.join("update-worker.log");
    let stderr_stdio = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&log_path)
        .map(std::process::Stdio::from)
        .unwrap_or_else(|_| std::process::Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&log_path, std::fs::Permissions::from_mode(0o600));
    }
    let mut cmd = std::process::Command::new(exe);
    cmd.args(["update", "--yes", "--state-dir"])
        .arg(config_root)
        .env("ATLINK_STATE_DIR", config_root)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(stderr_stdio);
    if let Some(remote) = &req.remote {
        cmd.env(super::remote::MANIFEST_URL_ENV, &remote.manifest_url)
            .env(super::remote::NPM_REGISTRY_URL_ENV, &remote.registry_url);
    }
    super::host::detach_process(&mut cmd);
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

#[cfg(test)]
mod tests {
    use super::{cached_available_update, can_skip_apply_precheck};
    use crate::update::schedule::{UpdateCheckState, save_update_check_state};
    use serde_json::json;

    #[test]
    fn skip_precheck_requires_explicit_flag_and_no_inline_sources() {
        assert!(can_skip_apply_precheck(&json!({
            "action": "apply",
            "skipPrecheck": true
        })));
        assert!(!can_skip_apply_precheck(&json!({
            "action": "apply"
        })));
        assert!(!can_skip_apply_precheck(&json!({
            "action": "apply",
            "skipPrecheck": true,
            "manifest": { "schema": "nope" }
        })));
        assert!(!can_skip_apply_precheck(&json!({
            "action": "apply",
            "skipPrecheck": true,
            "registry": {}
        })));
    }

    #[test]
    fn cached_available_update_only_accepts_strictly_newer_available_version() {
        let root = std::env::temp_dir().join(format!(
            "atlink-skip-precheck-{}",
            atlink_client::generate_random_hex_id(6).unwrap()
        ));
        std::fs::create_dir_all(&root).unwrap();
        assert_eq!(cached_available_update(&root), None);

        save_update_check_state(
            &root,
            &UpdateCheckState {
                checked_at_ms: 1,
                available: true,
                version: Some(env!("CARGO_PKG_VERSION").into()),
                reason: "complete".into(),
                notes: "same".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(cached_available_update(&root), None);

        save_update_check_state(
            &root,
            &UpdateCheckState {
                checked_at_ms: 2,
                available: true,
                version: Some("99.0.0".into()),
                reason: "complete".into(),
                notes: "newer".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            cached_available_update(&root),
            Some(("99.0.0".into(), "newer".into()))
        );

        save_update_check_state(
            &root,
            &UpdateCheckState {
                checked_at_ms: 3,
                available: false,
                version: Some("99.0.0".into()),
                reason: "yanked".into(),
                notes: String::new(),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(cached_available_update(&root), None);
        let _ = std::fs::remove_dir_all(&root);
    }
}
