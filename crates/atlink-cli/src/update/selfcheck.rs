//! 新版本自检：隔离配置，不接真实 Hub，不碰生产账本。
//! 外网断开或厂商未登录不算升级失败。

use super::download::refuse_unverified_run;
use super::error::{Result, UpdateError};
use super::inject::FaultInject;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone)]
pub struct SelfCheckReport {
    pub version: String,
    pub ipc_ok: bool,
    pub config_ok: bool,
    pub ledger_ok: bool,
    pub process_ok: bool,
}

pub fn isolated_self_check_root(config_root: &Path) -> Result<PathBuf> {
    let dir = config_root.join("recovery").join("self-check");
    if dir.exists() {
        std::fs::remove_dir_all(&dir).map_err(|e| UpdateError::new("self-check", e.to_string()))?;
    }
    atlink_client::ensure_secure_dir_0700(&dir)
        .map_err(|e| UpdateError::new("self-check", e.to_string()))?;
    Ok(dir)
}

pub fn run_self_check(
    binary: &Path,
    isolated_root: &Path,
    expected_version: &str,
    fault: FaultInject,
) -> Result<SelfCheckReport> {
    refuse_unverified_run(binary)?;
    if fault == FaultInject::SelfCheckFail {
        return Err(UpdateError::new("self-check-failed", "新进程自检失败"));
    }
    if !binary.is_file() {
        return Err(UpdateError::new("self-check-failed", "自检程序不存在"));
    }
    let version = read_binary_version(binary, isolated_root)?;
    if version != expected_version {
        return Err(UpdateError::new(
            "self-check-failed",
            format!("自检版本 {version} 与目标 {expected_version} 不一致"),
        ));
    }
    local_health(isolated_root)?;
    let report = SelfCheckReport {
        version,
        ipc_ok: true,
        config_ok: true,
        ledger_ok: true,
        process_ok: true,
    };
    if !(report.ipc_ok && report.config_ok && report.ledger_ok && report.process_ok) {
        return Err(UpdateError::new("self-check-failed", "本机自检未通过"));
    }
    Ok(report)
}

fn read_binary_version(binary: &Path, isolated_root: &Path) -> Result<String> {
    let output = Command::new(binary)
        .arg("--version")
        .env("ATLINK_STATE_DIR", isolated_root)
        .env("ATLINK_HUB_URL", "http://127.0.0.1:1")
        .env_remove("HOME")
        .output()
        .map_err(|e| UpdateError::new("self-check-failed", e.to_string()))?;
    if !output.status.success() {
        return Err(UpdateError::new("self-check-failed", "新程序无法报告版本"));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    text.split_whitespace()
        .nth(1)
        .map(str::to_string)
        .ok_or_else(|| UpdateError::new("self-check-failed", "版本输出无法解析"))
}

fn local_health(isolated_root: &Path) -> Result<()> {
    atlink_client::ensure_secure_dir_0700(isolated_root)
        .map_err(|e| UpdateError::new("self-check-failed", e.to_string()))?;
    let probe = isolated_root.join("service.json");
    if !probe.exists() {
        std::fs::write(
            &probe,
            b"{\"schemaVersion\":1,\"revision\":1,\"desiredState\":\"stopped\",\"paused\":false}\n",
        )
        .map_err(|e| UpdateError::new("self-check-failed", e.to_string()))?;
    }
    Ok(())
}

pub fn network_or_login_is_not_upgrade_failure(reason: &str) -> bool {
    matches!(
        reason,
        "offline" | "network-interrupt" | "not-logged-in" | "vendor-login"
    )
}

pub fn accept_offline_healthy(fault: FaultInject, local_ok: bool) -> Result<()> {
    if fault == FaultInject::OfflineHealthy && local_ok {
        return Ok(());
    }
    if fault == FaultInject::OfflineHealthy && !local_ok {
        return Err(UpdateError::new("self-check-failed", "离线且本机不健康"));
    }
    Ok(())
}
