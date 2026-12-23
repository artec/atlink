//! 每实例账本单写锁。禁止两个工作进程共用同一 `ledger.sqlite`。

use super::LEDGER_LOCK_FILE;
use std::fs::{File, OpenOptions};
use std::path::Path;

pub struct LedgerLock {
    _file: File,
}

impl LedgerLock {
    pub fn acquire(state_dir: &Path) -> Result<Self, String> {
        atlink_client::ensure_secure_dir_0700(state_dir)
            .map_err(|e| format!("无法创建账本目录：{e}"))?;
        let path = state_dir.join(LEDGER_LOCK_FILE);
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .map_err(|e| format!("无法打开账本锁：{e}"))?;
        try_lock(&file)?;
        let _ = path;
        Ok(Self { _file: file })
    }
}

#[cfg(unix)]
fn try_lock(file: &File) -> Result<(), String> {
    use std::os::unix::io::AsRawFd;
    const LOCK_EX: i32 = 2;
    const LOCK_NB: i32 = 4;
    unsafe extern "C" {
        fn flock(fd: i32, operation: i32) -> i32;
    }
    let rc = unsafe { flock(file.as_raw_fd(), LOCK_EX | LOCK_NB) };
    if rc == 0 {
        Ok(())
    } else {
        Err("该实例账本已被另一个工作进程持有，拒绝第二写者。".into())
    }
}

#[cfg(windows)]
fn try_lock(file: &File) -> Result<(), String> {
    crate::platform::windows::lock_file_exclusive(file)
        .map_err(|_| "该实例账本已被另一个工作进程持有，拒绝第二写者。".into())
}

#[cfg(not(any(unix, windows)))]
fn try_lock(_file: &File) -> Result<(), String> {
    Err("当前平台不支持账本独占锁".into())
}

pub fn ledger_lock_held(state_dir: &Path) -> bool {
    let path = state_dir.join(LEDGER_LOCK_FILE);
    if !path.is_file() {
        return false;
    }
    let file = match OpenOptions::new().read(true).write(true).open(&path) {
        Ok(file) => file,
        Err(_) => return true,
    };
    match try_lock(&file) {
        Ok(()) => {
            unlock(&file);
            false
        }
        Err(_) => true,
    }
}

#[cfg(unix)]
fn unlock(file: &File) {
    use std::os::unix::io::AsRawFd;
    const LOCK_UN: i32 = 8;
    unsafe extern "C" {
        fn flock(fd: i32, operation: i32) -> i32;
    }
    let _ = unsafe { flock(file.as_raw_fd(), LOCK_UN) };
}

#[cfg(windows)]
fn unlock(file: &File) {
    let _ = crate::platform::windows::unlock_file_exclusive(file);
}

#[cfg(not(any(unix, windows)))]
fn unlock(_file: &File) {}
