//! 仅解包已通过本地摘要校验的归档。解包前逐条审查归档头，拒绝越界与特殊文件。

use super::download::refuse_unverified_run;
use super::error::{Result, UpdateError};
use super::platform::HostTarget;
use flate2::read::GzDecoder;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use tar::{Archive, EntryType};

pub fn install_verified_package(tarball: &Path, dest: &Path, host: HostTarget) -> Result<PathBuf> {
    refuse_unverified_run(tarball)?;
    if dest.exists() {
        fs::remove_dir_all(dest).map_err(|e| UpdateError::new("extract", e.to_string()))?;
    }
    atlink_client::ensure_secure_dir_0700(dest)
        .map_err(|e| UpdateError::new("extract", e.to_string()))?;
    extract_tarball(tarball, dest)?;
    let binary = find_binary(dest, host)?;
    refuse_unverified_run(&binary)?;
    mark_executable(&binary)?;
    Ok(binary)
}

fn extract_tarball(tarball: &Path, dest: &Path) -> Result<()> {
    let file = File::open(tarball).map_err(|e| UpdateError::new("extract", e.to_string()))?;
    let decoder = GzDecoder::new(file);
    let mut archive = Archive::new(decoder);
    for entry in archive
        .entries()
        .map_err(|e| UpdateError::new("extract", e.to_string()))?
    {
        let mut entry = entry.map_err(|e| UpdateError::new("extract", e.to_string()))?;
        write_safe_entry(&mut entry, dest)?;
    }
    Ok(())
}

fn write_safe_entry<R: Read>(entry: &mut tar::Entry<'_, R>, dest: &Path) -> Result<()> {
    let kind = entry.header().entry_type();
    if !matches!(kind, EntryType::Regular | EntryType::Directory) {
        return Err(UpdateError::new(
            "unsafe-archive",
            "拒绝符号链接、硬链接或特殊文件",
        ));
    }
    let rel = safe_relative_path(
        &entry
            .path()
            .map_err(|e| UpdateError::new("extract", e.to_string()))?,
    )?;
    let target = dest.join(&rel);
    if kind == EntryType::Directory {
        fs::create_dir_all(&target).map_err(|e| UpdateError::new("extract", e.to_string()))?;
        return Ok(());
    }
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(|e| UpdateError::new("extract", e.to_string()))?;
    }
    let mut out = File::create(&target).map_err(|e| UpdateError::new("extract", e.to_string()))?;
    std::io::copy(entry, &mut out).map_err(|e| UpdateError::new("extract", e.to_string()))?;
    Ok(())
}

fn safe_relative_path(path: &Path) -> Result<PathBuf> {
    if path.is_absolute() {
        return Err(UpdateError::new("unsafe-archive", "拒绝绝对路径"));
    }
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            _ => {
                return Err(UpdateError::new("unsafe-archive", "拒绝路径越界"));
            }
        }
    }
    if out.as_os_str().is_empty() {
        return Err(UpdateError::new("unsafe-archive", "归档路径为空"));
    }
    Ok(out)
}

fn find_binary(dest: &Path, host: HostTarget) -> Result<PathBuf> {
    let candidates = [
        dest.join(host.binary),
        dest.join("bin").join(host.binary),
        dest.join("package").join("bin").join(host.binary),
        dest.join("package").join(host.binary),
    ];
    candidates
        .into_iter()
        .find(|path| path.is_file())
        .ok_or_else(|| UpdateError::new("missing-binary", "归档中没有可运行程序"))
}

fn mark_executable(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perm = fs::metadata(path)
            .map_err(|e| UpdateError::new("extract", e.to_string()))?
            .permissions();
        perm.set_mode(0o755);
        fs::set_permissions(path, perm).map_err(|e| UpdateError::new("extract", e.to_string()))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// 原子复制可执行文件（同目录临时文件 -> 赋予 0755 -> rename），避免半写与 macOS Apple Silicon 签名缓存失效。
pub fn copy_executable_atomic(src: &Path, dest: &Path) -> Result<()> {
    refuse_unverified_run(src)?;
    if let Some(parent) = dest.parent() {
        atlink_client::ensure_secure_dir_0700(parent)
            .map_err(|e| UpdateError::new("extract", e.to_string()))?;
    }
    let suffix = atlink_client::generate_random_hex_id(6).unwrap_or_else(|_| "tmp".into());
    let name = dest
        .file_name()
        .and_then(|item| item.to_str())
        .unwrap_or("atlink");
    let tmp = dest.with_file_name(format!(".{name}.{suffix}.tmp"));
    if let Err(err) = fs::copy(src, &tmp) {
        let _ = fs::remove_file(&tmp);
        return Err(UpdateError::new("extract", err.to_string()));
    }
    if let Err(err) = mark_executable(&tmp) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp, dest) {
        let _ = fs::remove_file(&tmp);
        return Err(UpdateError::new("extract", err.to_string()));
    }
    Ok(())
}

pub fn copy_into_version_dir(src: &Path, dest_dir: &Path, host: HostTarget) -> Result<PathBuf> {
    let dest = dest_dir.join(host.binary);
    copy_executable_atomic(src, &dest)?;
    Ok(dest)
}
