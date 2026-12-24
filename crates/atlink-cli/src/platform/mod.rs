//! 操作系统常驻集成。W15 实现 macOS；W16/W17 各自补 Windows/Linux。
//!
//! 已出现的平台文件只在此按 cfg 纳入，不改写其内容。
//! CLI 安装入口经本模块分发：macOS 走 `MacosPlatform`，Windows 走 `WindowsPlatform`，Linux 走 `LinuxPlatform`。

use crate::control::platform::{InstallSpec, PlatformService, PlatformStatus};
use std::path::{Path, PathBuf};

#[cfg(target_os = "macos")]
pub mod macos;

/// Linux 单元生成与隔离测试可在非 Linux 宿主编译，便于本机核对内容。
pub mod linux;

/// Windows 计划任务、管道 ACL 与托盘计划可在非 Windows 宿主编译，便于本机核对内容。
pub mod windows;

#[cfg(target_os = "macos")]
pub use macos::MacosPlatform;

#[cfg(target_os = "macos")]
pub fn run_macos_tray(
    config_root: &Path,
    stop_flag: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> Result<(), String> {
    macos::run_menu_bar_tray(config_root, stop_flag)
}

#[cfg(target_os = "linux")]
pub use linux::LinuxPlatform;

pub const PLATFORM_HOME_ENV: &str = "ATLINK_PLATFORM_HOME";

/// 解析隔离平台 HOME。未显式给出隔离目录时拒绝真实安装。
pub fn resolve_isolated_platform_home(
    platform_home: Option<&str>,
    env_home: Option<&str>,
    real_home: Option<&Path>,
) -> Result<PathBuf, String> {
    if let Some(home) = platform_home
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return isolated_home_or_refuse(Path::new(home), real_home);
    }
    if let Some(home) = env_home.map(str::trim).filter(|value| !value.is_empty())
        && real_home.is_none_or(|real| Path::new(home) != real)
    {
        return isolated_home_or_refuse(Path::new(home), real_home);
    }
    Err(isolated_home_required_message())
}

fn isolated_home_or_refuse(home: &Path, real_home: Option<&Path>) -> Result<PathBuf, String> {
    if real_home.is_some_and(|real| paths_equal_lossy(home, real)) {
        return Err(isolated_home_required_message());
    }
    if let Some(real) = real_home {
        let real_agents = real.join("Library").join("LaunchAgents");
        let target = home.join("Library").join("LaunchAgents");
        if paths_equal_lossy(&target, &real_agents) {
            return Err("拒绝写入真实 LaunchAgents 目录。".into());
        }
    }
    Ok(home.to_path_buf())
}

fn isolated_home_required_message() -> String {
    "默认拒绝向真实用户安装常驻服务。请设置隔离的 ATLINK_PLATFORM_HOME 或测试 HOME。".into()
}

fn paths_equal_lossy(left: &Path, right: &Path) -> bool {
    left == right
        || left
            .canonicalize()
            .ok()
            .zip(right.canonicalize().ok())
            .is_some_and(|(a, b)| a == b)
}

pub fn current_real_home() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        macos::real_user_home()
    }
    #[cfg(not(target_os = "macos"))]
    {
        std::env::var_os("HOME").map(PathBuf::from)
    }
}

pub fn isolated_platform_home_from_env() -> Result<PathBuf, String> {
    resolve_isolated_platform_home(
        std::env::var(PLATFORM_HOME_ENV).ok().as_deref(),
        std::env::var("HOME").ok().as_deref(),
        current_real_home().as_deref(),
    )
}

/// 控制面安装：只允许隔离 HOME，拒绝真实用户启动项。
pub fn install_for_control(
    config_root: &Path,
    payload: &serde_json::Value,
) -> std::result::Result<bool, crate::control::ControlError> {
    let home = isolated_platform_home_from_env()
        .map_err(|message| crate::control::ControlError::new("isolated_home_required", message))?;
    let spec = InstallSpec {
        launcher_path: payload
            .get("launcherPath")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .into(),
        config_root: config_root.to_string_lossy().into(),
        login_start: payload
            .get("loginStart")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
    };
    install_on_isolated_home(&home, &spec)?;
    Ok(spec.login_start)
}

fn install_on_isolated_home(
    home: &Path,
    spec: &InstallSpec,
) -> std::result::Result<(), crate::control::ControlError> {
    #[cfg(target_os = "macos")]
    {
        let mut platform = macos::MacosPlatform::isolated(home)?;
        platform.install(spec)
    }
    #[cfg(target_os = "linux")]
    {
        let mut platform =
            linux::LinuxPlatform::isolated_home(home, linux::UserSystemd::Available, false)?;
        platform.install(spec)
    }
    #[cfg(windows)]
    {
        let mut platform = windows::WindowsPlatform::isolated(home, "S-1-5-21-isolated")?;
        platform.install(spec)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        let _ = (home, spec);
        Err(crate::control::ControlError::new(
            "unsupported_platform",
            "当前操作系统不能安装常驻服务",
        ))
    }
}

/// 平台 CLI：install/start/stop/restart/status/uninstall。
pub fn run_platform_cli(args: &[String], config_root: &Path) -> Result<(), String> {
    let Some(op) = args.first().map(String::as_str) else {
        return Err(platform_usage());
    };
    match op {
        "install" | "start" | "stop" | "restart" | "status" | "uninstall" => {
            dispatch_platform_op(op, &args[1..], config_root)
        }
        other => Err(format!("未知平台子命令 `{other}`。{}", platform_usage())),
    }
}

pub fn platform_cli_requested(op: &str) -> bool {
    matches!(
        op,
        "install" | "start" | "stop" | "restart" | "status" | "uninstall"
    )
}

pub fn platform_install_present() -> bool {
    if isolated_platform_home_from_env()
        .ok()
        .is_some_and(|home| launch_agent_installed(&home))
    {
        return true;
    }
    linux_user_unit_present()
}

fn linux_user_unit_present() -> bool {
    #[cfg(target_os = "linux")]
    {
        linux::from_process_env()
            .ok()
            .is_some_and(|platform| platform.unit_path().is_file())
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

fn launch_agent_installed(home: &Path) -> bool {
    #[cfg(target_os = "macos")]
    {
        home.join("Library")
            .join("LaunchAgents")
            .join(macos::LAUNCH_AGENT_FILE)
            .is_file()
    }
    #[cfg(windows)]
    {
        windows_task_installed(home)
    }
    #[cfg(target_os = "linux")]
    {
        linux_unit_installed(home)
    }
    #[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
    {
        let _ = home;
        false
    }
}

#[cfg(target_os = "linux")]
fn linux_unit_installed(home: &Path) -> bool {
    home.join(".config")
        .join("systemd")
        .join("user")
        .join(linux::UNIT_FILE_NAME)
        .is_file()
}

#[cfg(windows)]
fn windows_task_installed(home: &Path) -> bool {
    home.join("LocalAppData")
        .join("ATLink")
        .join(windows::TASK_XML_FILE_NAME)
        .is_file()
}

pub fn print_platform_status_if_isolated(config_root: &Path) {
    if isolated_platform_home_from_env().is_err() {
        return;
    }
    if let Ok(status) = platform_status(config_root) {
        print_platform_status(&status);
    }
}

fn dispatch_platform_op(op: &str, args: &[String], config_root: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        dispatch_windows(op, args, config_root)
    }
    #[cfg(target_os = "macos")]
    {
        dispatch_macos(op, args, config_root)
    }
    #[cfg(target_os = "linux")]
    {
        dispatch_linux(op, args, config_root)
    }
    #[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
    {
        let _ = (op, args, config_root);
        Err("当前操作系统的常驻安装入口由对应平台工单接入。".into())
    }
}

#[cfg(target_os = "linux")]
fn dispatch_linux(op: &str, args: &[String], config_root: &Path) -> Result<(), String> {
    let mut platform = linux_platform_for_cli()?;
    let spec = if op == "install" {
        Some(install_spec_from_args(args, config_root)?)
    } else {
        None
    };
    apply_linux_op(&mut platform, op, spec.as_ref())?;
    finish_linux_cli(op, config_root, spec.as_ref(), &platform)
}

#[cfg(target_os = "linux")]
fn apply_linux_op(
    platform: &mut linux::LinuxPlatform,
    op: &str,
    spec: Option<&InstallSpec>,
) -> Result<(), String> {
    match op {
        "install" => {
            let spec = spec.ok_or_else(|| "安装参数不完整".to_string())?;
            platform.install(spec).map_err(|e| e.to_string())
        }
        "start" => platform.start().map_err(|e| e.to_string()),
        "stop" => platform.stop().map_err(|e| e.to_string()),
        "restart" => platform.restart_service().map_err(|e| e.to_string()),
        "status" => platform.status().map(|_| ()).map_err(|e| e.to_string()),
        "uninstall" => platform.uninstall().map_err(|e| e.to_string()),
        other => Err(format!("未知平台操作 `{other}`")),
    }
}

#[cfg(target_os = "linux")]
fn finish_linux_cli(
    op: &str,
    config_root: &Path,
    spec: Option<&InstallSpec>,
    platform: &linux::LinuxPlatform,
) -> Result<(), String> {
    if op == "install" {
        if let Some(spec) = spec {
            write_runtime_install_record(config_root, spec)?;
        }
        println!("已写入用户 systemd 单元与桌面入口，登录启动只运行 service run。");
        println!("管理页：{}", platform.management_url());
    }
    if op == "uninstall" {
        let _ = std::fs::remove_file(config_root.join("runtime").join("install.json"));
        println!("已移除用户单元、桌面入口和托盘图标，配置根数据保留。");
    }
    if op == "status" {
        print_platform_status(&platform.current_status().map_err(|e| e.to_string())?);
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn linux_platform_for_cli() -> Result<linux::LinuxPlatform, String> {
    let display = std::env::var("DISPLAY").ok();
    let wayland = std::env::var("WAYLAND_DISPLAY").ok();
    let has_display = linux::detect_display(display.as_deref(), wayland.as_deref());
    if let Ok(home) = isolated_platform_home_from_env() {
        return linux::LinuxPlatform::isolated_home(
            &home,
            linux::UserSystemd::Available,
            has_display,
        )
        .map_err(|e| e.to_string());
    }
    linux::from_process_env().map_err(|e| e.to_string())
}

#[cfg(windows)]
fn dispatch_windows(op: &str, args: &[String], config_root: &Path) -> Result<(), String> {
    let home = isolated_platform_home_from_env()?;
    let mut platform = windows::WindowsPlatform::isolated(&home, windows::ISOLATED_SID)
        .map_err(|e| e.to_string())?;
    match op {
        "install" => windows_install(&mut platform, args, config_root),
        "start" => platform.start_isolated().map_err(|e| e.to_string()),
        "stop" => platform.stop_isolated().map_err(|e| e.to_string()),
        "restart" => {
            platform.stop_isolated().map_err(|e| e.to_string())?;
            platform.start_isolated().map_err(|e| e.to_string())
        }
        "status" => {
            print_platform_status(&platform.current_status().map_err(|e| e.to_string())?);
            Ok(())
        }
        "uninstall" => windows_uninstall(&mut platform, config_root),
        _ => windows::run_isolated_cli(op, args, config_root, &home).map_err(|e| e.to_string()),
    }
}

#[cfg(windows)]
fn windows_install(
    platform: &mut windows::WindowsPlatform,
    args: &[String],
    config_root: &Path,
) -> Result<(), String> {
    let spec = install_spec_from_args(args, config_root)?;
    platform.install(&spec).map_err(|e| e.to_string())?;
    write_runtime_install_record(config_root, &spec)?;
    println!("已写入隔离计划任务文件，登录启动只运行 service run。");
    Ok(())
}

#[cfg(windows)]
fn windows_uninstall(
    platform: &mut windows::WindowsPlatform,
    config_root: &Path,
) -> Result<(), String> {
    platform.uninstall().map_err(|e| e.to_string())?;
    let _ = std::fs::remove_file(config_root.join("runtime").join("install.json"));
    println!("已移除隔离计划任务与开始菜单入口，配置根数据保留。");
    Ok(())
}

#[cfg(target_os = "macos")]
fn dispatch_macos(op: &str, args: &[String], config_root: &Path) -> Result<(), String> {
    let home = isolated_platform_home_from_env()?;
    let mut platform = MacosPlatform::isolated(&home).map_err(|e| e.to_string())?;
    match op {
        "install" => macos_install(&mut platform, args, config_root),
        "start" => macos_start(&mut platform),
        "stop" => macos_stop(&mut platform),
        "restart" => macos_restart(&mut platform),
        "status" => {
            print_platform_status(&platform.status().map_err(|e| e.to_string())?);
            Ok(())
        }
        "uninstall" => macos_uninstall(&mut platform, config_root),
        _ => Err(platform_usage()),
    }
}

#[cfg(target_os = "macos")]
fn macos_install(
    platform: &mut MacosPlatform,
    args: &[String],
    config_root: &Path,
) -> Result<(), String> {
    let spec = install_spec_from_args(args, config_root)?;
    platform.install(&spec).map_err(|e| e.to_string())?;
    write_runtime_install_record(config_root, &spec)?;
    println!("已写入隔离 LaunchAgent，登录启动只运行 service run。");
    Ok(())
}

#[cfg(target_os = "macos")]
fn macos_start(platform: &mut MacosPlatform) -> Result<(), String> {
    platform
        .start_with_reason(macos::StartReason::Manual)
        .map_err(|e| e.to_string())?;
    if platform.opened_management_ui() {
        return Err("启动路径不得打开管理页。".into());
    }
    println!("常驻服务已按隔离模式标记为运行，未打开浏览器。");
    Ok(())
}

#[cfg(target_os = "macos")]
fn macos_stop(platform: &mut MacosPlatform) -> Result<(), String> {
    platform.stop().map_err(|e| e.to_string())?;
    println!("已记录用户退出，不会按崩溃重拉。");
    Ok(())
}

#[cfg(target_os = "macos")]
fn macos_restart(platform: &mut MacosPlatform) -> Result<(), String> {
    platform.stop().map_err(|e| e.to_string())?;
    macos_start(platform)
}

#[cfg(target_os = "macos")]
fn macos_uninstall(platform: &mut MacosPlatform, config_root: &Path) -> Result<(), String> {
    platform.uninstall().map_err(|e| e.to_string())?;
    let _ = std::fs::remove_file(config_root.join("runtime").join("install.json"));
    println!("已移除隔离启动项与快捷入口，配置根数据保留。");
    Ok(())
}

fn platform_status(config_root: &Path) -> Result<PlatformStatus, String> {
    let _ = config_root;
    #[cfg(target_os = "macos")]
    {
        let home = isolated_platform_home_from_env()?;
        MacosPlatform::isolated(&home)
            .and_then(|platform| platform.status())
            .map_err(|e| e.to_string())
    }
    #[cfg(windows)]
    {
        let home = isolated_platform_home_from_env()?;
        windows::WindowsPlatform::isolated(&home, windows::ISOLATED_SID)
            .and_then(|platform| platform.current_status())
            .map_err(|e| e.to_string())
    }
    #[cfg(target_os = "linux")]
    {
        linux_platform_for_cli()?
            .current_status()
            .map_err(|e| e.to_string())
    }
    #[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
    {
        Err("当前操作系统的常驻安装入口由对应平台工单接入。".into())
    }
}

fn print_platform_status(status: &PlatformStatus) {
    println!(
        "platformInstalled      : {}",
        if status.installed { "yes" } else { "no" }
    );
    println!(
        "platformRunning        : {}",
        if status.running { "yes" } else { "no" }
    );
    println!(
        "loginStart             : {}",
        if status.login_start { "yes" } else { "no" }
    );
    #[cfg(target_os = "macos")]
    println!("loginStartNote         : macOS 可通过顶部菜单栏「登录时启动」随时开关");
    println!("managementUrl          : http://127.0.0.1:9527/");
}

fn install_spec_from_args(args: &[String], config_root: &Path) -> Result<InstallSpec, String> {
    let mut launcher = crate::runtime::current_program_path();
    let mut login_start = true;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--launcher" => {
                i += 1;
                launcher = PathBuf::from(
                    args.get(i)
                        .ok_or_else(|| "参数 --launcher 缺少取值".to_string())?,
                );
            }
            "--login-start" => login_start = true,
            "--no-login-start" => login_start = false,
            other => return Err(format!("未知参数：{other}")),
        }
        i += 1;
    }
    let launcher_path = absolutize(&launcher)?;
    let config_root = absolutize(config_root)?;
    Ok(InstallSpec {
        launcher_path,
        config_root,
        login_start,
    })
}

fn absolutize(path: &Path) -> Result<String, String> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| e.to_string())?
            .join(path)
    };
    Ok(absolute.to_string_lossy().into_owned())
}

fn write_runtime_install_record(config_root: &Path, spec: &InstallSpec) -> Result<(), String> {
    let runtime = config_root.join("runtime");
    atlink_client::ensure_secure_dir_0700(config_root).map_err(|e| e.to_string())?;
    atlink_client::ensure_secure_dir_0700(&runtime).map_err(|e| e.to_string())?;
    let body = serde_json::json!({
        "launcherPath": spec.launcher_path,
        "programPath": spec.launcher_path,
        "serviceCwd": spec.config_root,
    });
    std::fs::write(runtime.join("install.json"), body.to_string()).map_err(|e| e.to_string())
}

fn platform_usage() -> String {
    "用法：atlink service install|start|stop|restart|status|uninstall [--state-dir <dir>]".into()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_os = "macos")]
    use std::fs;

    #[test]
    fn resolve_refuses_real_home_without_isolated_override() {
        let real = PathBuf::from("/Users/demo");
        let err =
            resolve_isolated_platform_home(None, Some("/Users/demo"), Some(&real)).unwrap_err();
        assert!(err.contains("拒绝"));
    }

    #[test]
    fn resolve_accepts_explicit_platform_home() {
        let real = PathBuf::from("/Users/demo");
        let home = resolve_isolated_platform_home(
            Some("/tmp/atlw15-home"),
            Some("/Users/demo"),
            Some(&real),
        )
        .unwrap();
        assert_eq!(home, PathBuf::from("/tmp/atlw15-home"));
    }

    #[test]
    fn resolve_accepts_remapped_test_home() {
        let real = PathBuf::from("/Users/demo");
        let home =
            resolve_isolated_platform_home(None, Some("/tmp/atlw15-home"), Some(&real)).unwrap();
        assert_eq!(home, PathBuf::from("/tmp/atlw15-home"));
    }

    #[test]
    fn resolve_refuses_platform_home_pointing_at_real_user() {
        let real = PathBuf::from("/Users/demo");
        let err =
            resolve_isolated_platform_home(Some("/Users/demo"), None, Some(&real)).unwrap_err();
        assert!(err.contains("拒绝"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn dispatcher_install_and_uninstall_stay_in_isolated_home() {
        let before = real_launch_agent_names();
        let root = PathBuf::from(format!(
            "/tmp/atlw15-cli-{}-{}",
            std::process::id(),
            "dispatch"
        ));
        let _ = fs::remove_dir_all(&root);
        let home = root.join("home");
        let state = root.join("state");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&state).unwrap();
        let launcher = root.join("opt").join("launcher");
        fs::create_dir_all(launcher.parent().unwrap()).unwrap();
        fs::write(&launcher, b"#!/bin/sh\n").unwrap();

        let mut platform = MacosPlatform::isolated(&home).unwrap();
        let spec = InstallSpec {
            launcher_path: launcher.to_string_lossy().into_owned(),
            config_root: state.to_string_lossy().into_owned(),
            login_start: true,
        };
        platform.install(&spec).unwrap();
        platform
            .start_with_reason(macos::StartReason::Login)
            .unwrap();
        assert!(!platform.opened_management_ui());
        let plist = fs::read_to_string(platform.launch_agent_path()).unwrap();
        assert!(plist.contains("<string>service</string>"));
        assert!(plist.contains("<string>run</string>"));
        assert!(!plist.to_ascii_lowercase().contains("open"));
        platform.stop().unwrap();
        assert!(state.join("runtime").join("user-quit").exists());
        platform.uninstall().unwrap();
        assert!(!platform.launch_agent_path().exists());
        assert!(state.exists());
        assert_eq!(real_launch_agent_names(), before);
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "macos")]
    fn real_launch_agent_names() -> Vec<String> {
        let Some(home) = current_real_home() else {
            return Vec::new();
        };
        let dir = home.join("Library").join("LaunchAgents");
        let mut names = fs::read_dir(dir)
            .map(|entries| {
                entries
                    .filter_map(|entry| entry.ok())
                    .map(|entry| entry.file_name().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        names.sort();
        names
    }
}
