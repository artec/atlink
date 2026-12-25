//! 自动更新偏好持久化与后台定时检查调度器。
//!
//! 行为约束：
//! - 「自动更新」开关默认关闭（`auto_update = false`）。
//! - 常驻服务启动后延迟检查一次，之后每 24 小时后台检查一次，不阻塞 IPC 且不弹系统模态框打扰用户。
//! - 关闭时仅写入检查结果供管理页与菜单栏提醒；开启时在发现新版后拉起独立更新子进程（自带 `--yes`）。
//! - 记录 `auto_triggered_version` 防止同一版本在失败或等待期间反复触发自动更新死循环。

use super::engine::{UpdateRequest, check_update};
use super::error::{Result, UpdateError};
use super::manifest::compare_stable_version;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const UPDATE_PREFS_FILE: &str = "update-prefs.json";
pub const UPDATE_CHECK_STATE_FILE: &str = "update-check-state.json";
pub const STARTUP_CHECK_DELAY: Duration = Duration::from_secs(20);
pub const DAILY_CHECK_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
const STOP_POLL_STEP: Duration = Duration::from_millis(200);

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdatePrefs {
    /// 默认关闭：发现更新只提醒，不自动安装。
    #[serde(default)]
    pub auto_update: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateCheckState {
    #[serde(default)]
    pub checked_at_ms: u64,
    #[serde(default)]
    pub available: bool,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub auto_triggered_version: Option<String>,
    #[serde(default)]
    pub auto_triggered_at_ms: Option<u64>,
}

pub fn load_update_prefs(config_root: &Path) -> UpdatePrefs {
    let path = config_root.join("recovery").join(UPDATE_PREFS_FILE);
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

pub fn save_update_prefs(config_root: &Path, prefs: &UpdatePrefs) -> Result<()> {
    let dir = super::journal::recovery_dir(config_root)?;
    let path = dir.join(UPDATE_PREFS_FILE);
    let bytes = serde_json::to_vec_pretty(prefs)
        .map_err(|e| UpdateError::new("update-prefs", e.to_string()))?;
    atlink_client::atomic_write_0600(&path, &bytes)
        .map_err(|e| UpdateError::new("update-prefs", e.to_string()))
}

pub fn load_update_check_state(config_root: &Path) -> Option<UpdateCheckState> {
    let path = config_root.join("recovery").join(UPDATE_CHECK_STATE_FILE);
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

pub fn save_update_check_state(config_root: &Path, state: &UpdateCheckState) -> Result<()> {
    let dir = super::journal::recovery_dir(config_root)?;
    let path = dir.join(UPDATE_CHECK_STATE_FILE);
    let bytes = serde_json::to_vec_pretty(state)
        .map_err(|e| UpdateError::new("update-check-state", e.to_string()))?;
    atlink_client::atomic_write_0600(&path, &bytes)
        .map_err(|e| UpdateError::new("update-check-state", e.to_string()))
}

/// 生成供控制面快照与管理页使用的更新检查视图；若缓存版本已不新于当前运行版本，自动压制 `available`。
pub fn update_check_snapshot(config_root: &Path, current_version: &str) -> Value {
    let Some(state) = load_update_check_state(config_root) else {
        return Value::Null;
    };
    let still_newer = state.available
        && state
            .version
            .as_deref()
            .is_some_and(|ver| compare_stable_version(ver, current_version).is_ok_and(|o| o > 0));
    json!({
        "checkedAtMs": state.checked_at_ms,
        "available": still_newer,
        "version": if still_newer { state.version } else { None },
        "reason": if still_newer { state.reason } else if state.available { "up-to-date".into() } else { state.reason },
        "notes": if still_newer { state.notes } else { String::new() },
    })
}

fn next_check_state(
    prev: UpdateCheckState,
    outcome: &super::engine::UpdateOutcome,
) -> UpdateCheckState {
    // 仅在网络临时中断时保留上次已检出的新版提醒；撤销/撤版/已是最新等结论必须立即覆盖。
    let keep_prev = !outcome.available
        && prev.available
        && matches!(
            outcome.reason.as_str(),
            "network-interrupt" | "download-failed"
        );
    if keep_prev {
        return UpdateCheckState {
            checked_at_ms: now_unix_ms(),
            reason: outcome.reason.clone(),
            ..prev
        };
    }
    UpdateCheckState {
        checked_at_ms: now_unix_ms(),
        available: outcome.available,
        version: outcome.version.clone(),
        reason: outcome.reason.clone(),
        notes: outcome.notes.clone(),
        auto_triggered_version: prev.auto_triggered_version,
        auto_triggered_at_ms: prev.auto_triggered_at_ms,
    }
}

/// 将手动检查结果写回本机缓存，确保管理页与菜单栏徽标即时同步。
pub fn record_manual_check_outcome(config_root: &Path, outcome: &super::engine::UpdateOutcome) {
    let prev = load_update_check_state(config_root).unwrap_or_default();
    let state = next_check_state(prev, outcome);
    let _ = save_update_check_state(config_root, &state);
}

/// 启动后台每日检查线程；退出标志置位时会在 200ms 内结束。
pub fn spawn_periodic_update_checker(config_root: std::path::PathBuf, stop_flag: Arc<AtomicBool>) {
    let initial_delay = env_duration_secs("ATLINK_UPDATE_STARTUP_DELAY_SECS", STARTUP_CHECK_DELAY);
    let interval = env_duration_secs("ATLINK_UPDATE_CHECK_INTERVAL_SECS", DAILY_CHECK_INTERVAL);
    thread::spawn(move || {
        if !sleep_unless_stopped(&stop_flag, initial_delay) {
            return;
        }
        loop {
            let req = UpdateRequest::production(config_root.clone());
            let _ = run_scheduled_check_once(&config_root, &req, |root, r| {
                super::control::spawn_apply_worker(root, r)
            });
            if !sleep_unless_stopped(&stop_flag, interval) {
                break;
            }
        }
    });
}

/// 执行单次后台检查并视「自动更新」开关决定仅记录提醒或自动拉起更新子进程。
pub fn run_scheduled_check_once(
    config_root: &Path,
    req: &UpdateRequest,
    mut auto_trigger: impl FnMut(&Path, &UpdateRequest) -> std::result::Result<(), String>,
) -> UpdateCheckState {
    let prev = load_update_check_state(config_root).unwrap_or_default();
    let outcome = check_update(req);
    let mut state = next_check_state(prev, &outcome);
    let _ = save_update_check_state(config_root, &state);

    let prefs = load_update_prefs(config_root);
    let Some(target) = outcome.version.as_deref() else {
        return state;
    };
    if !outcome.available || !prefs.auto_update {
        return state;
    }
    if state.auto_triggered_version.as_deref() == Some(target) {
        return state;
    }
    // 先落盘标记再拉起子进程，防止异常重入导致同一版本反复更新。
    state.auto_triggered_version = Some(target.to_string());
    state.auto_triggered_at_ms = Some(state.checked_at_ms);
    let _ = save_update_check_state(config_root, &state);
    if auto_trigger(config_root, req).is_err() {
        state.auto_triggered_version = None;
        state.auto_triggered_at_ms = None;
        let _ = save_update_check_state(config_root, &state);
    }
    state
}

fn sleep_unless_stopped(stop_flag: &AtomicBool, total: Duration) -> bool {
    let mut remaining = total;
    while !remaining.is_zero() {
        if stop_flag.load(Ordering::Acquire) {
            return false;
        }
        let step = remaining.min(STOP_POLL_STEP);
        thread::sleep(step);
        remaining = remaining.saturating_sub(step);
    }
    !stop_flag.load(Ordering::Acquire)
}

fn env_duration_secs(key: &str, default: Duration) -> Duration {
    std::env::var(key)
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .filter(|secs| *secs > 0)
        .map(Duration::from_secs)
        .unwrap_or(default)
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|dur| dur.as_millis() as u64)
        .unwrap_or(0)
}
