//! 下载到同卷临时目录。先校验本地字节，未验证内容不得进入可运行目录。

use super::error::{Result, UpdateError};
use super::inject::FaultInject;
use super::manifest::SignedPackage;
use super::offer::verify_local_bytes;
use super::platform::MAX_PACKAGE_BYTES;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

pub trait PackageSource {
    fn fetch(&self, package: &SignedPackage) -> Result<Vec<u8>>;
}

pub struct MemorySource {
    pub files: BTreeMap<String, Vec<u8>>,
    pub fault: FaultInject,
}

impl PackageSource for MemorySource {
    fn fetch(&self, package: &SignedPackage) -> Result<Vec<u8>> {
        if self.fault == FaultInject::NetworkInterrupt {
            return Err(UpdateError::new("network-interrupt", "下载中断，可重试"));
        }
        self.files
            .get(&package.name)
            .cloned()
            .ok_or_else(|| UpdateError::new("missing-platform-package", "本地源缺少包"))
    }
}

pub struct DirSource {
    pub dir: PathBuf,
    pub fault: FaultInject,
}

impl PackageSource for DirSource {
    fn fetch(&self, package: &SignedPackage) -> Result<Vec<u8>> {
        if matches!(
            self.fault,
            FaultInject::NetworkInterrupt | FaultInject::OfflineHealthy
        ) {
            return Err(UpdateError::new("network-interrupt", "下载中断，可重试"));
        }
        let path = self.dir.join(&package.file);
        fs::read(&path).map_err(|e| UpdateError::new("download-failed", e.to_string()))
    }
}

pub fn staging_dir(config_root: &Path) -> Result<PathBuf> {
    let dir = config_root.join("recovery").join("staging");
    atlink_client::ensure_secure_dir_0700(&dir)
        .map_err(|e| UpdateError::new("staging-dir", e.to_string()))?;
    Ok(dir)
}

pub fn download_verified(
    source: &dyn PackageSource,
    package: &SignedPackage,
    staging: &Path,
    fault: FaultInject,
) -> Result<PathBuf> {
    if fault == FaultInject::DiskFull {
        return Err(UpdateError::new("disk-full", "磁盘不足，可重试"));
    }
    let bytes = source.fetch(package)?;
    if bytes.len() as u64 > MAX_PACKAGE_BYTES {
        return Err(UpdateError::new("bad-size", "下载内容超过大小上限"));
    }
    let unverified = staging.join(format!("{}.unverified", package.file));
    write_staging(&unverified, &bytes, fault)?;
    if let Err(err) = verify_local_bytes(&bytes, package.size, &package.digest_hex) {
        let _ = fs::remove_file(&unverified);
        return Err(err);
    }
    let verified = staging.join(&package.file);
    fs::rename(&unverified, &verified)
        .map_err(|e| UpdateError::new("staging-dir", e.to_string()))?;
    Ok(verified)
}

fn write_staging(path: &Path, bytes: &[u8], fault: FaultInject) -> Result<()> {
    if fault == FaultInject::DiskFull {
        return Err(UpdateError::new("disk-full", "磁盘不足，可重试"));
    }
    fs::write(path, bytes).map_err(|e| {
        if e.raw_os_error() == Some(28) {
            UpdateError::new("disk-full", "磁盘不足，可重试")
        } else {
            UpdateError::new("staging-write", e.to_string())
        }
    })
}

pub fn refuse_unverified_run(path: &Path) -> Result<()> {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if name.ends_with(".unverified")
        || path.extension().and_then(|e| e.to_str()) == Some("unverified")
    {
        return Err(UpdateError::new("unverified-content", "未验证内容不得运行"));
    }
    Ok(())
}
