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
    #[cfg(unix)]
    {
        // 仅保留安全的 0755/0644 位，严禁保留 setuid/setgid/sticky 位。
        use std::os::unix::fs::PermissionsExt;
        let mode = entry.header().mode().unwrap_or(0o644);
        let safe_mode = if mode & 0o111 != 0 { 0o755 } else { 0o644 };
        fs::set_permissions(&target, fs::Permissions::from_mode(safe_mode))
            .map_err(|e| UpdateError::new("extract", e.to_string()))?;
    }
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

/// 在解压目录或二进制同级目录中定位随包分发的 `ATLink.app`。
pub fn find_macos_app(root: &Path) -> Option<PathBuf> {
    let candidates = [
        root.join(super::layout::MACOS_APP_NAME),
        root.join("bin").join(super::layout::MACOS_APP_NAME),
        root.join("package")
            .join("bin")
            .join(super::layout::MACOS_APP_NAME),
        root.join("package").join(super::layout::MACOS_APP_NAME),
    ];
    candidates
        .into_iter()
        .find(|path| is_valid_app_layout(path))
}

fn is_valid_app_layout(app: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(app) else {
        return false;
    };
    if !meta.is_dir() {
        return false;
    }
    let info = app.join("Contents").join("Info.plist");
    let exe = app.join("Contents").join("MacOS").join("ATLink");
    let icns = app.join("Contents").join("Resources").join("ATLink.icns");
    fs::symlink_metadata(&info).is_ok_and(|m| m.is_file())
        && fs::symlink_metadata(&exe).is_ok_and(|m| m.is_file())
        && fs::symlink_metadata(&icns).is_ok_and(|m| m.is_file())
        && fs::read_to_string(&info)
            .is_ok_and(|text| text.contains("<string>cn.at.atlink</string>"))
}

pub fn app_is_signed(app: &Path) -> bool {
    app.join("Contents")
        .join("_CodeSignature")
        .join("CodeResources")
        .is_file()
}

/// 校验 macOS `.app` 代码签名完整性（要求 `--deep --strict` 全通过）。
#[cfg(target_os = "macos")]
pub fn verify_macos_app_signature(app: &Path) -> Result<()> {
    let status = std::process::Command::new("/usr/bin/codesign")
        .args(["--verify", "--deep", "--strict"])
        .arg(app)
        .output()
        .map_err(|e| UpdateError::new("codesign-verify", e.to_string()))?;
    if !status.status.success() {
        let stderr = String::from_utf8_lossy(&status.stderr);
        return Err(UpdateError::new(
            "invalid-signature",
            format!("ATLink.app 代码签名校验失败：{}", stderr.trim()),
        ));
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
pub fn verify_macos_app_signature(_app: &Path) -> Result<()> {
    Ok(())
}

/// 判断是否需要原子更新目标 `ATLink.app`（比较关键文件字节避免无谓重写触发系统弹窗）。
fn macos_app_needs_update(src: &Path, dest: &Path) -> bool {
    if !is_valid_app_layout(dest) {
        return true;
    }
    for rel in [
        "Contents/Info.plist",
        "Contents/MacOS/ATLink",
        "Contents/Resources/ATLink.icns",
        "Contents/_CodeSignature/CodeResources",
    ] {
        let left = fs::read(src.join(rel)).ok();
        let right = fs::read(dest.join(rel)).ok();
        if left != right {
            return true;
        }
    }
    false
}

/// 原子安装或升级 `ATLink.app`：拒绝符号链接、禁止未签名包覆盖已签名包、先写临时目录再切换并支持回滚。
pub fn install_macos_app_atomic(src: &Path, dest: &Path, require_signature: bool) -> Result<bool> {
    if !is_valid_app_layout(src) {
        return Err(UpdateError::new("missing-app", "源 ATLink.app 结构不完整"));
    }
    if src == dest {
        return Ok(false);
    }
    if let (Ok(a), Ok(b)) = (src.canonicalize(), dest.canonicalize())
        && a == b
    {
        return Ok(false);
    }
    let src_signed = app_is_signed(src);
    let dest_signed = is_valid_app_layout(dest) && app_is_signed(dest);
    if (require_signature && !src_signed) || (dest_signed && !src_signed) {
        return Err(UpdateError::new(
            "invalid-signature",
            "拒绝安装未签名的 ATLink.app 或覆盖已签名版本",
        ));
    }
    if src_signed {
        verify_macos_app_signature(src)?;
    }
    if !macos_app_needs_update(src, dest) {
        return Ok(false);
    }
    replace_app_bundle_atomic(src, dest)?;
    Ok(true)
}

fn replace_app_bundle_atomic(src: &Path, dest: &Path) -> Result<()> {
    let parent = dest
        .parent()
        .ok_or_else(|| UpdateError::new("extract", "ATLink.app 缺少父目录"))?;
    atlink_client::ensure_secure_dir_0700(parent)
        .map_err(|e| UpdateError::new("extract", e.to_string()))?;
    let suffix = atlink_client::generate_random_hex_id(6).unwrap_or_else(|_| "tmp".into());
    let tmp = parent.join(format!(".ATLink.app.{suffix}.tmp"));
    let bak = parent.join(format!(".ATLink.app.{suffix}.bak"));
    if let Err(err) = copy_dir_no_symlink(src, &tmp) {
        let _ = fs::remove_dir_all(&tmp);
        return Err(err);
    }
    if app_is_signed(&tmp)
        && let Err(err) = verify_macos_app_signature(&tmp)
    {
        let _ = fs::remove_dir_all(&tmp);
        return Err(err);
    }
    if dest.exists() {
        fs::rename(dest, &bak).map_err(|e| {
            let _ = fs::remove_dir_all(&tmp);
            UpdateError::new("extract", e.to_string())
        })?;
        if let Err(err) = fs::rename(&tmp, dest) {
            let _ = fs::rename(&bak, dest);
            let _ = fs::remove_dir_all(&tmp);
            return Err(UpdateError::new("extract", err.to_string()));
        }
        let _ = fs::remove_dir_all(&bak);
    } else {
        fs::rename(&tmp, dest).map_err(|e| {
            let _ = fs::remove_dir_all(&tmp);
            UpdateError::new("extract", e.to_string())
        })?;
    }
    Ok(())
}

fn copy_dir_no_symlink(src: &Path, dst: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(src).map_err(|e| UpdateError::new("extract", e.to_string()))?;
    if !meta.is_dir() {
        return Err(UpdateError::new("unsafe-app", "拒绝符号链接或非目录"));
    }
    fs::create_dir_all(dst).map_err(|e| UpdateError::new("extract", e.to_string()))?;
    for entry in fs::read_dir(src).map_err(|e| UpdateError::new("extract", e.to_string()))? {
        let entry = entry.map_err(|e| UpdateError::new("extract", e.to_string()))?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        let entry_meta =
            fs::symlink_metadata(&from).map_err(|e| UpdateError::new("extract", e.to_string()))?;
        if entry_meta.file_type().is_symlink() {
            return Err(UpdateError::new("unsafe-app", "拒绝 ATLink.app 内符号链接"));
        }
        if entry_meta.is_dir() {
            copy_dir_no_symlink(&from, &to)?;
        } else if entry_meta.is_file() {
            fs::copy(&from, &to).map_err(|e| UpdateError::new("extract", e.to_string()))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let safe_mode = if entry_meta.permissions().mode() & 0o111 != 0 {
                    0o755
                } else {
                    0o644
                };
                fs::set_permissions(&to, fs::Permissions::from_mode(safe_mode))
                    .map_err(|e| UpdateError::new("extract", e.to_string()))?;
            }
        } else {
            return Err(UpdateError::new("unsafe-app", "拒绝特殊文件"));
        }
    }
    Ok(())
}
