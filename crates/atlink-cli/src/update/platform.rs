//! 本机平台与架构。只选择对应平台包，不下载其他平台内容来执行。

use super::error::{Result, UpdateError};

pub const MAIN_PACKAGE: &str = "@artec/atlink";
pub const MAX_PACKAGE_BYTES: u64 = 32 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostTarget {
    pub platform: &'static str,
    pub arch: &'static str,
    pub package: &'static str,
    pub binary: &'static str,
}

pub fn host_target() -> Result<HostTarget> {
    host_target_for(std::env::consts::OS, std::env::consts::ARCH)
}

pub fn host_target_for(os: &str, arch: &str) -> Result<HostTarget> {
    match (os, arch) {
        ("macos", "aarch64") => Ok(target(
            "darwin",
            "arm64",
            "@artec/atlink-darwin-arm64",
            "atlink",
        )),
        ("macos", "x86_64") => Ok(target(
            "darwin",
            "x64",
            "@artec/atlink-darwin-x64",
            "atlink",
        )),
        ("linux", "x86_64") => Ok(target("linux", "x64", "@artec/atlink-linux-x64", "atlink")),
        ("windows", "x86_64") => Ok(target(
            "win32",
            "x64",
            "@artec/atlink-win32-x64",
            "atlink.exe",
        )),
        _ => Err(UpdateError::new(
            "unsupported-platform",
            format!("暂不支持的平台组合：{os}-{arch}"),
        )),
    }
}

fn target(
    platform: &'static str,
    arch: &'static str,
    package: &'static str,
    binary: &'static str,
) -> HostTarget {
    HostTarget {
        platform,
        arch,
        package,
        binary,
    }
}

pub fn platform_dir_name(target: HostTarget) -> String {
    format!("{}-{}", target.platform, target.arch)
}

pub const RELEASE_PACKAGES: [&str; 5] = [
    "@artec/atlink-darwin-arm64",
    "@artec/atlink-darwin-x64",
    "@artec/atlink-linux-x64",
    "@artec/atlink-win32-x64",
    MAIN_PACKAGE,
];
