//! 迁移预检：旧进程、目录权限、可用空间。无法确认旧连接已退出则拒绝热搬迁。

use super::error::{MigrateError, Result};
use super::inventory::{dir_bytes, reject_symlink};
use super::sqlite::ledger_busy;
use crate::runtime::reject_if_writer_conflict;
use std::fs::{self, OpenOptions};
use std::path::Path;
#[cfg(not(windows))]
use std::process::Command;

pub const QUIT_OLD_CONNECTION: &str =
    "无法确认旧版连接已退出。请先退出旧版 ATLink 连接，再执行迁移。禁止热搬迁。";

pub fn preflight_apply_holding_locks(config_root: &Path) -> Result<()> {
    preflight_apply_with(config_root, true)
}

fn preflight_apply_with(config_root: &Path, holding_locks: bool) -> Result<()> {
    if !config_root.is_dir() {
        return Err(MigrateError::new("missing_root", "状态目录不存在"));
    }
    check_permissions(config_root)?;
    check_old_process(config_root, holding_locks)?;
    check_free_space(config_root)?;
    Ok(())
}

pub fn preview_blockers(config_root: &Path) -> Vec<String> {
    let mut blockers = Vec::new();
    if reject_if_writer_conflict(config_root).is_err() {
        blockers.push(QUIT_OLD_CONNECTION.into());
    }
    if ledger_busy(&config_root.join("ledger.sqlite")) {
        blockers.push(QUIT_OLD_CONNECTION.into());
    }
    if identity_held(&config_root.join("identity.json")) {
        blockers.push(QUIT_OLD_CONNECTION.into());
    }
    blockers.sort();
    blockers.dedup();
    blockers
}

fn check_permissions(config_root: &Path) -> Result<()> {
    reject_symlink(config_root)?;
    let identity = config_root.join("identity.json");
    if identity.exists() {
        reject_symlink(&identity)?;
        fs::File::open(&identity).map_err(|_| {
            MigrateError::new("permission", "无法读取 identity.json，请检查目录权限")
        })?;
    }
    let ledger = config_root.join("ledger.sqlite");
    if ledger.exists() {
        reject_symlink(&ledger)?;
        OpenOptions::new()
            .read(true)
            .write(true)
            .open(&ledger)
            .map_err(|_| {
                MigrateError::new("permission", "无法写入 ledger.sqlite，请检查文件权限")
            })?;
    }
    fs::read_dir(config_root)
        .map_err(|_| MigrateError::new("permission", "无法列出状态目录，请检查目录权限"))?;
    Ok(())
}

fn check_old_process(config_root: &Path, holding_locks: bool) -> Result<()> {
    if !holding_locks && reject_if_writer_conflict(config_root).is_err() {
        return Err(MigrateError::new("old_process", QUIT_OLD_CONNECTION));
    }
    if !holding_locks && lock_file_held(&config_root.join("ledger.lock")) {
        return Err(MigrateError::new("old_process", QUIT_OLD_CONNECTION));
    }
    if identity_held(&config_root.join("identity.json")) {
        return Err(MigrateError::new("old_process", QUIT_OLD_CONNECTION));
    }
    if ledger_busy(&config_root.join("ledger.sqlite")) {
        return Err(MigrateError::new("old_process", QUIT_OLD_CONNECTION));
    }
    Ok(())
}

fn identity_held(path: &Path) -> bool {
    lock_file_held(path)
}

fn lock_file_held(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    let Ok(file) = OpenOptions::new().read(true).write(true).open(path) else {
        return true;
    };
    !try_flock(&file)
}

fn check_free_space(config_root: &Path) -> Result<()> {
    let need = dir_bytes(config_root)
        .saturating_mul(2)
        .saturating_add(1_048_576);
    let free = free_space_bytes(config_root)?;
    if free < need {
        return Err(MigrateError::new(
            "no_space",
            "可用磁盘空间不足，无法安全备份并迁移",
        ));
    }
    Ok(())
}

fn free_space_bytes(path: &Path) -> Result<u64> {
    #[cfg(windows)]
    {
        windows_free_space(path)
    }
    #[cfg(not(windows))]
    {
        unix_free_space(path)
    }
}

#[cfg(not(windows))]
fn unix_free_space(path: &Path) -> Result<u64> {
    let output = Command::new("df")
        .args(["-Pk", &path.to_string_lossy()])
        .output()
        .map_err(|e| MigrateError::new("df", e.to_string()))?;
    if !output.status.success() {
        return Err(MigrateError::new("df", "无法查询可用磁盘空间"));
    }
    parse_df_available(&String::from_utf8_lossy(&output.stdout))
}

#[cfg(windows)]
fn windows_free_space(path: &Path) -> Result<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut free = 0_u64;
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut free,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(MigrateError::new("df", "无法查询可用磁盘空间"));
    }
    Ok(free)
}

#[cfg(not(windows))]
fn parse_df_available(text: &str) -> Result<u64> {
    let line = text
        .lines()
        .nth(1)
        .ok_or_else(|| MigrateError::new("df", "无法解析可用磁盘空间"))?;
    let cols: Vec<&str> = line.split_whitespace().collect();
    let kb: u64 = cols
        .get(3)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| MigrateError::new("df", "无法解析可用磁盘空间"))?;
    Ok(kb.saturating_mul(1024))
}

#[cfg(unix)]
fn try_flock(file: &fs::File) -> bool {
    use std::os::unix::io::AsRawFd;
    const LOCK_EX: i32 = 2;
    const LOCK_NB: i32 = 4;
    const LOCK_UN: i32 = 8;
    unsafe extern "C" {
        fn flock(fd: i32, operation: i32) -> i32;
    }
    let rc = unsafe { flock(file.as_raw_fd(), LOCK_EX | LOCK_NB) };
    if rc == 0 {
        let _ = unsafe { flock(file.as_raw_fd(), LOCK_UN) };
        true
    } else {
        false
    }
}

#[cfg(windows)]
fn try_flock(file: &fs::File) -> bool {
    if crate::platform::windows::lock_file_exclusive(file).is_err() {
        return false;
    }
    let _ = crate::platform::windows::unlock_file_exclusive(file);
    true
}

#[cfg(not(any(unix, windows)))]
fn try_flock(_file: &fs::File) -> bool {
    false
}
