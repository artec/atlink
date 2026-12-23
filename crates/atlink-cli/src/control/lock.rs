//! 单实例锁：以规范化配置根为作用域的系统级独占锁。
//! 禁止只凭 PID 文件或端口判断，禁止自动接管。

use super::{ControlError, Result, ensure_runtime_dir};
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};

pub const LOCK_FILE_NAME: &str = "service.lock";

#[derive(Debug)]
pub struct InstanceLock {
    path: PathBuf,
    file: File,
}

impl InstanceLock {
    pub fn acquire(config_root: &Path) -> Result<Self> {
        let runtime = ensure_runtime_dir(config_root)?;
        let path = runtime.join(LOCK_FILE_NAME);
        let file = open_lock_file(&path)?;
        try_exclusive_lock(&file)?;
        Ok(Self { path, file })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for InstanceLock {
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
        .map_err(|e| ControlError::new("lock_open", e.to_string()))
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
        Err(ControlError::new(
            "instance_conflict",
            "已有服务持有该配置根的独占锁",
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
        Err(ControlError::new("lock_unlock", "释放独占锁失败"))
    }
}

#[cfg(windows)]
fn try_exclusive_lock(file: &File) -> Result<()> {
    crate::platform::windows::lock_file_exclusive(file)
}

#[cfg(windows)]
fn unlock_file(file: &File) -> Result<()> {
    crate::platform::windows::unlock_file_exclusive(file)
}

#[cfg(not(any(unix, windows)))]
fn try_exclusive_lock(_file: &File) -> Result<()> {
    Err(ControlError::new(
        "lock_unsupported",
        "当前平台的独占锁由后续平台工单实现",
    ))
}

#[cfg(not(any(unix, windows)))]
fn unlock_file(_file: &File) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::test_support::short_temp_root;

    #[test]
    fn second_acquire_conflicts_until_first_drops() {
        let root = short_temp_root("lock");
        let first = InstanceLock::acquire(&root).unwrap();
        let err = InstanceLock::acquire(&root).unwrap_err();
        assert_eq!(err.code, "instance_conflict");
        drop(first);
        let again = InstanceLock::acquire(&root).unwrap();
        drop(again);
        let _ = std::fs::remove_dir_all(&root);
    }
}
