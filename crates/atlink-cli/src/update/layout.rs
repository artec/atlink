//! 稳定启动器与版本目录。`current` 原子切换；至少保留上一个可运行版本。

use super::error::{Result, UpdateError};
use super::platform::{HostTarget, platform_dir_name};
use std::fs;
use std::path::{Path, PathBuf};

pub const CURRENT_FILE: &str = "current";
pub const PREVIOUS_FILE: &str = "previous";
pub const LAUNCHER_NAME: &str = "ATLink";
pub const MACOS_APP_NAME: &str = "ATLink.app";

#[derive(Debug, Clone)]
pub struct ProgramLayout {
    pub program_dir: PathBuf,
    pub versions_dir: PathBuf,
}

impl ProgramLayout {
    pub fn open(program_dir: &Path) -> Result<Self> {
        atlink_client::ensure_secure_dir_0700(program_dir)
            .map_err(|e| UpdateError::new("program-dir", e.to_string()))?;
        let versions_dir = program_dir.join("versions");
        atlink_client::ensure_secure_dir_0700(&versions_dir)
            .map_err(|e| UpdateError::new("program-dir", e.to_string()))?;
        Ok(Self {
            program_dir: program_dir.to_path_buf(),
            versions_dir,
        })
    }

    pub fn version_dir(&self, version: &str, host: HostTarget) -> PathBuf {
        self.versions_dir
            .join(version)
            .join(platform_dir_name(host))
    }

    pub fn binary_path(&self, version: &str, host: HostTarget) -> PathBuf {
        self.version_dir(version, host).join(host.binary)
    }

    pub fn read_pointer(&self, name: &str) -> Option<String> {
        fs::read_to_string(self.program_dir.join(name))
            .ok()
            .map(|text| text.trim().to_string())
            .filter(|text| !text.is_empty())
    }

    pub fn current_version(&self) -> Option<String> {
        self.read_pointer(CURRENT_FILE)
    }

    pub fn previous_version(&self) -> Option<String> {
        self.read_pointer(PREVIOUS_FILE)
    }
}

pub fn program_dir_from_env(config_root: &Path) -> PathBuf {
    std::env::var_os("ATLINK_PROGRAM_DIR")
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| config_root.join("program"))
}

pub fn write_pointer(layout: &ProgramLayout, name: &str, version: &str) -> Result<()> {
    let path = layout.program_dir.join(name);
    atlink_client::atomic_write_0600(&path, version.as_bytes())
        .map_err(|e| UpdateError::new("pointer-write", e.to_string()))
}

pub fn switch_current(layout: &ProgramLayout, next: &str) -> Result<Option<String>> {
    let previous = layout.current_version();
    if let Some(old) = previous.as_deref()
        && old != next
    {
        write_pointer(layout, PREVIOUS_FILE, old)?;
    }
    write_pointer(layout, CURRENT_FILE, next)?;
    Ok(previous)
}

pub fn restore_previous(layout: &ProgramLayout) -> Result<String> {
    let previous = layout
        .previous_version()
        .ok_or_else(|| UpdateError::new("no-previous", "没有可恢复的上一版本"))?;
    write_pointer(layout, CURRENT_FILE, &previous)?;
    Ok(previous)
}

pub fn resolve_current_binary(layout: &ProgramLayout, host: HostTarget) -> Result<PathBuf> {
    let version = layout
        .current_version()
        .ok_or_else(|| UpdateError::new("no-current", "尚未写入当前版本指针"))?;
    let path = layout.binary_path(&version, host);
    if !path.is_file() {
        return Err(UpdateError::new(
            "missing-binary",
            "当前版本程序不存在，拒绝运行未验证内容",
        ));
    }
    Ok(path)
}

pub fn is_versioned_binary(path: &Path) -> bool {
    path.components().any(|part| part.as_os_str() == "versions")
}

pub fn launcher_path(layout: &ProgramLayout) -> PathBuf {
    let unix = layout.program_dir.join(LAUNCHER_NAME);
    if cfg!(windows) {
        layout.program_dir.join("ATLink.exe")
    } else {
        unix
    }
}

#[cfg(target_os = "macos")]
pub fn macos_app_path(layout: &ProgramLayout) -> PathBuf {
    layout.program_dir.join(MACOS_APP_NAME)
}

#[cfg(target_os = "macos")]
pub fn macos_app_executable_path(layout: &ProgramLayout) -> PathBuf {
    macos_app_path(layout)
        .join("Contents")
        .join("MacOS")
        .join("ATLink")
}

/// 解析首选启动入口：macOS 上优先使用已安装签名 `ATLink.app/Contents/MacOS/ATLink`，否则回退真名 `ATLink`。
pub fn preferred_launcher_path(layout: &ProgramLayout) -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        let app_exe = macos_app_executable_path(layout);
        if is_runnable_file(&app_exe) {
            return app_exe;
        }
    }
    launcher_path(layout)
}

#[cfg(target_os = "macos")]
fn is_runnable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::symlink_metadata(path)
        .is_ok_and(|meta| meta.is_file() && (meta.permissions().mode() & 0o111 != 0))
}

pub fn current_is_runnable(layout: &ProgramLayout, host: super::platform::HostTarget) -> bool {
    resolve_current_binary(layout, host).is_ok()
}

/// 返回已安装且当前指针指向的真实版本二进制；未安装或指针失效时返回 None。
pub fn installed_current_binary(config_root: &Path) -> Option<PathBuf> {
    let program_dir = program_dir_from_env(config_root);
    let version = fs::read_to_string(program_dir.join(CURRENT_FILE)).ok()?;
    let version = version.trim();
    if version.is_empty() {
        return None;
    }
    let host = super::platform::host_target().ok()?;
    let layout = ProgramLayout {
        versions_dir: program_dir.join("versions"),
        program_dir,
    };
    let path = layout.binary_path(version, host);
    path.is_file().then(|| path.canonicalize().unwrap_or(path))
}
