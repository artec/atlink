//! 升级锁覆盖主进程与启动器。禁止只凭 PID 判断，禁止并行第二调度器。

use super::error::{Result, UpdateError};
use crate::control::ensure_runtime_dir;
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};

pub const UPDATE_LOCK_FILE: &str = "update.lock";

#[derive(Debug)]
pub struct UpdateLock {
    path: PathBuf,
    file: File,
}

impl UpdateLock {
    pub fn acquire(config_root: &Path) -> Result<Self> {
        let runtime = ensure_runtime_dir(config_root)
            .map_err(|e| UpdateError::new("update-lock", e.to_string()))?;
        let path = runtime.join(UPDATE_LOCK_FILE);
        let file = open_lock_file(&path)?;
        try_exclusive_lock(&file)?;
        Ok(Self { path, file })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for UpdateLock {
    fn drop(&mut self) {
        let _ = unlock_file(&self.file);
    }
}

fn open_lock_file(path: &Path) -> Result<File> {
    let mut opts = OpenOptions::new();
    opts.create(true).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
        .map_err(|e| UpdateError::new("update-lock", e.to_string()))
}

#[cfg(unix)]
fn try_exclusive_lock(file: &File) -> Result<()> {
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
        Err(UpdateError::new(
            "update-lock-held",
            "已有升级或启动器持有升级锁",
        ))
    }
}

#[cfg(unix)]
fn unlock_file(file: &File) -> Result<()> {
    use std::os::unix::io::AsRawFd;
    const LOCK_UN: i32 = 8;
    unsafe extern "C" {
        fn flock(fd: i32, operation: i32) -> i32;
    }
    let rc = unsafe { flock(file.as_raw_fd(), LOCK_UN) };
    if rc == 0 {
        Ok(())
    } else {
        Err(UpdateError::new("update-lock", "释放升级锁失败"))
    }
}

#[cfg(windows)]
fn try_exclusive_lock(file: &File) -> Result<()> {
    crate::platform::windows::lock_file_exclusive(file)
        .map_err(|_| UpdateError::new("update-lock-held", "已有升级或启动器持有升级锁"))
}

#[cfg(windows)]
fn unlock_file(file: &File) -> Result<()> {
    crate::platform::windows::unlock_file_exclusive(file)
        .map_err(|_| UpdateError::new("update-lock", "释放升级锁失败"))
}

#[allow(dead_code)]
pub fn update_lock_held(config_root: &Path) -> bool {
    let path = config_root.join("runtime").join(UPDATE_LOCK_FILE);
    if !path.exists() {
        return false;
    }
    let Ok(file) = OpenOptions::new().read(true).write(true).open(&path) else {
        return true;
    };
    match try_exclusive_lock(&file) {
        Ok(()) => {
            let _ = unlock_file(&file);
            false
        }
        Err(_) => true,
    }
}
