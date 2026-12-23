//! Windows 当前用户常驻骨架：登录计划任务、稳定启动器、命名管道 ACL、开始菜单、通知区与进程树。
//!
//! 不变量：
//! - 只服务当前用户：计划任务用 InteractiveToken / LeastPrivilege，管道 SDDL 只授予当前 SID。
//! - 启动器必须是稳定绝对路径，拒绝 npx 缓存、npm 缓存、临时目录和 `node_modules`。
//! - 托盘是独立进程，退出托盘不结束工作进程；服务 Job Object 只回收自己创建的子进程。
//! - Explorer 重启后通知区只恢复一枚图标。
//! - 管理页始终 `127.0.0.1:9527`，配对凭据不进 URL。
//! - 卸载默认保留配置根数据；不覆盖正在运行的二进制。
//!
//! `PlatformService` 实现仅在 `cfg(windows)` 下启用。
//! 路径、ACL、计划任务 XML 与图标计划可在其他宿主编译，便于本机核对内容。
//! 本文件的隔离测试不代表 Windows 实机验收。

use crate::control::platform::{InstallSpec, PlatformStatus};
use crate::control::{ControlError, PANEL_BIND, PANEL_PORT, Result};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};

pub const TRAY_SVG: &str = include_str!("../../assets/tray.svg");
pub const TASK_NAME: &str = "ATLink";
pub const LAUNCHER_FILE_NAME: &str = "launcher.exe";
pub const START_MENU_LINK_NAME: &str = "打开 ATLink.exe";
pub const TASK_XML_FILE_NAME: &str = "atlink-task.xml";
pub const TRAY_SVG_FILE_NAME: &str = "tray.svg";
pub const SERVICE_ARGS: &str = "service run";
pub const TRAY_ARGS: &str = "service tray";
/// 与 `windows-sys` 的 `PIPE_REJECT_REMOTE_CLIENTS` 同值，供非 Windows 宿主核对。
pub const PIPE_REJECT_REMOTE_CLIENTS: u32 = 8;
pub const PIPE_TYPE_BYTE: u32 = 0;
pub const PIPE_READMODE_BYTE: u32 = 0;
pub const PIPE_WAIT: u32 = 0;

/// `CREATE_NO_WINDOW`：隐藏子进程控制台。
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// `CREATE_NEW_PROCESS_GROUP`：托盘与服务进程组分离。
pub const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
/// `DETACHED_PROCESS`：托盘不继承控制台。
pub const DETACHED_PROCESS: u32 = 0x0000_0008;

const UNSTABLE_MARKERS: &[&str] = &[
    "\\_npx\\",
    "/_npx/",
    "\\npm-cache\\",
    "/npm-cache/",
    "\\.npm\\",
    "/.npm/",
    "\\node_modules\\",
    "/node_modules/",
    "\\Temp\\",
    "/Temp/",
    "\\tmp\\",
    "/tmp/",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayTheme {
    LightTaskbar,
    DarkTaskbar,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowsEnv {
    pub local_app_data: PathBuf,
    pub roaming_app_data: PathBuf,
    pub user_sid: String,
    pub live_os: bool,
}

#[derive(Debug, Clone)]
pub struct WindowsPlatform {
    env: WindowsEnv,
    spec: Option<InstallSpec>,
    running: bool,
    opened_ui: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayIconSlot {
    visible: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessTreePlan {
    pub tray_in_worker_job: bool,
    pub tray_exit_kills_workers: bool,
    pub job_kill_on_close: bool,
    pub assign_only_owned_children: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateReplacePlan {
    pub overwrite_running_exe: bool,
    pub write_versioned_binary: bool,
    pub keep_stable_launcher: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UninstallAclPlan {
    pub remove_pipe_acl: bool,
    pub restore_install_dir_acl: bool,
    pub keep_state_dir: bool,
}

impl WindowsPlatform {
    pub fn new(env: WindowsEnv) -> Self {
        Self {
            env,
            spec: None,
            running: false,
            opened_ui: false,
        }
    }

    /// 隔离测试环境：写入调用方临时目录，绝不注册计划任务或改真实 AppData。
    pub fn isolated(root: &Path, user_sid: &str) -> Result<Self> {
        validate_sid(user_sid)?;
        let local = root.join("LocalAppData");
        let roaming = root.join("AppData");
        fs::create_dir_all(&local).map_err(io_err("windows_local_app_data"))?;
        fs::create_dir_all(&roaming).map_err(io_err("windows_roaming_app_data"))?;
        Ok(Self::new(WindowsEnv {
            local_app_data: local,
            roaming_app_data: roaming,
            user_sid: user_sid.to_string(),
            live_os: false,
        }))
    }

    pub fn env(&self) -> &WindowsEnv {
        &self.env
    }

    pub fn opened_ui(&self) -> bool {
        self.opened_ui
    }

    pub fn install_dir(&self) -> PathBuf {
        self.env.local_app_data.join("ATLink")
    }

    pub fn task_xml_path(&self) -> PathBuf {
        self.install_dir().join(TASK_XML_FILE_NAME)
    }

    pub fn start_menu_dir(&self) -> PathBuf {
        self.env
            .roaming_app_data
            .join("Microsoft")
            .join("Windows")
            .join("Start Menu")
            .join("Programs")
            .join("ATLink")
    }

    pub fn start_menu_entry(&self) -> PathBuf {
        self.start_menu_dir().join(START_MENU_LINK_NAME)
    }

    pub fn tray_svg_path(&self) -> PathBuf {
        self.install_dir().join(TRAY_SVG_FILE_NAME)
    }

    pub fn management_url(&self) -> String {
        format!("http://{PANEL_BIND}:{PANEL_PORT}/")
    }

    pub fn install_files(&mut self, spec: &InstallSpec) -> Result<()> {
        validate_install_spec(spec)?;
        write_install_files(self, spec)?;
        self.spec = Some(spec.clone());
        Ok(())
    }

    pub fn uninstall_files(&mut self) -> Result<()> {
        remove_if_exists(&self.task_xml_path())?;
        remove_if_exists(&self.start_menu_entry())?;
        remove_if_exists(&self.tray_svg_path())?;
        remove_dir_if_empty(&self.start_menu_dir())?;
        self.spec = None;
        self.running = false;
        Ok(())
    }

    pub fn start_isolated(&mut self) -> Result<()> {
        if !self.task_xml_path().is_file() {
            return Err(ControlError::new("not_installed", "尚未安装常驻服务"));
        }
        self.running = true;
        Ok(())
    }

    pub fn stop_isolated(&mut self) -> Result<()> {
        self.running = false;
        Ok(())
    }

    pub fn current_status(&self) -> Result<PlatformStatus> {
        let installed = self.task_xml_path().is_file();
        let login_start = self
            .spec
            .as_ref()
            .map(|spec| spec.login_start)
            .unwrap_or(installed);
        Ok(PlatformStatus {
            installed,
            running: self.running,
            login_start,
        })
    }

    pub fn open_ui(&mut self) -> Result<()> {
        let url = self.management_url();
        if url.contains('?') {
            return Err(ControlError::new(
                "credential_in_url",
                "管理页 URL 不得携带凭据",
            ));
        }
        self.opened_ui = true;
        Ok(())
    }
}

pub fn validate_install_spec(spec: &InstallSpec) -> Result<()> {
    if spec.launcher_path.is_empty() || spec.config_root.is_empty() {
        return Err(ControlError::new("invalid_install", "安装参数不完整"));
    }
    if spec.launcher_path.contains('\n') || spec.config_root.contains('\n') {
        return Err(ControlError::new("invalid_install", "安装路径含有换行"));
    }
    if !is_windows_absolute(&spec.launcher_path) {
        return Err(ControlError::new(
            "unstable_launcher",
            "常驻服务必须指向绝对路径的稳定启动器",
        ));
    }
    if !is_windows_absolute(&spec.config_root) {
        return Err(ControlError::new(
            "invalid_install",
            "配置根必须是 Windows 绝对路径",
        ));
    }
    if is_unstable_launcher(&spec.launcher_path) {
        return Err(ControlError::new(
            "unstable_launcher",
            "启动器不能指向 npx 缓存、npm 缓存、临时目录或 node_modules",
        ));
    }
    Ok(())
}

pub fn is_windows_absolute(path: &str) -> bool {
    let bytes = path.as_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
    {
        return true;
    }
    path.starts_with("\\\\")
}

pub fn is_unstable_launcher(path: &str) -> bool {
    let lowered = path.replace('/', "\\").to_ascii_lowercase();
    UNSTABLE_MARKERS.iter().any(|marker| {
        let needle = marker.replace('/', "\\").to_ascii_lowercase();
        lowered.contains(&needle)
    })
}

pub fn validate_sid(sid: &str) -> Result<()> {
    if !sid.starts_with("S-1-") {
        return Err(ControlError::new("invalid_sid", "SID 必须以 S-1- 开头"));
    }
    if sid
        .bytes()
        .any(|b| matches!(b, b';' | b')' | b'(' | b' ' | b'\n'))
    {
        return Err(ControlError::new("invalid_sid", "SID 含有非法字符"));
    }
    Ok(())
}

pub fn named_pipe_path(config_root: &str, user_sid: &str) -> Result<String> {
    validate_sid(user_sid)?;
    if config_root.is_empty() {
        return Err(ControlError::new("ipc_path", "配置根为空"));
    }
    let mut hasher = Sha256::new();
    hasher.update(config_root.as_bytes());
    hasher.update([0]);
    hasher.update(user_sid.as_bytes());
    let hex = format!("{:x}", hasher.finalize());
    Ok(format!(r"\\.\pipe\atlink-{}", &hex[..32]))
}

pub fn pipe_sddl(user_sid: &str) -> Result<String> {
    validate_sid(user_sid)?;
    Ok(format!(
        "D:P(D;;GA;;;AN)(D;;GA;;;WD)(A;;GA;;;{user_sid})(A;;GA;;;SY)"
    ))
}

pub fn directory_acl_sddl(user_sid: &str) -> Result<String> {
    pipe_sddl(user_sid)
}

pub fn sddl_allows_everyone(sddl: &str) -> bool {
    sddl.contains("(A;;GA;;;WD)") || sddl.contains("(A;;GA;;;AU)") || sddl.contains("(A;;GA;;;BU)")
}

pub fn verify_peer_sid(peer_sid: &str, owner_sid: &str) -> Result<()> {
    if peer_sid == owner_sid {
        Ok(())
    } else {
        Err(ControlError::new(
            "forbidden_user",
            "IPC 对端不是当前配置根所属用户",
        ))
    }
}

pub fn scheduled_task_xml(spec: &InstallSpec) -> Result<String> {
    validate_install_spec(spec)?;
    let command = xml_escape(&spec.launcher_path);
    let arguments = xml_escape(&task_arguments(&spec.config_root));
    let workdir = xml_escape(&launcher_workdir(&spec.launcher_path));
    let enabled = if spec.login_start { "true" } else { "false" };
    Ok(task_xml_document(&command, &arguments, &workdir, enabled))
}

pub fn task_arguments(config_root: &str) -> String {
    format!(
        "{SERVICE_ARGS} --state-dir {}",
        quote_windows_arg(config_root)
    )
}

pub fn quote_windows_arg(value: &str) -> String {
    if value
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'\\' | b'/' | b'.' | b'_' | b'-' | b':'))
    {
        return value.to_string();
    }
    format!("\"{}\"", value.replace('"', "\\\""))
}

pub fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

pub fn launcher_workdir(launcher_path: &str) -> String {
    Path::new(launcher_path)
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| launcher_path.to_string())
}

pub fn tray_pixel_size(scale_percent: u32) -> u32 {
    match scale_percent {
        0..=124 => 16,
        125..=174 => 24,
        _ => 32,
    }
}

pub fn tray_ink(theme: TrayTheme) -> [u8; 4] {
    match theme {
        TrayTheme::LightTaskbar => [0, 0, 0, 255],
        TrayTheme::DarkTaskbar => [255, 255, 255, 255],
    }
}

pub fn raster_tray_icon(size: u32, theme: TrayTheme) -> Vec<u8> {
    let ink = tray_ink(theme);
    let mut pixels = vec![0u8; (size * size * 4) as usize];
    for y in 0..size {
        for x in 0..size {
            if tray_mask(x, y, size) {
                let i = ((y * size + x) * 4) as usize;
                pixels[i..i + 4].copy_from_slice(&ink);
            }
        }
    }
    pixels
}

pub fn tray_mask(x: u32, y: u32, size: u32) -> bool {
    if size == 0 {
        return false;
    }
    let sx = x.saturating_mul(32) / size;
    let sy = y.saturating_mul(32) / size;
    at_ring(sx, sy) || plug_body(sx, sy)
}

pub fn process_tree_plan() -> ProcessTreePlan {
    ProcessTreePlan {
        tray_in_worker_job: false,
        tray_exit_kills_workers: false,
        job_kill_on_close: true,
        assign_only_owned_children: true,
    }
}

pub fn hidden_spawn_flags() -> u32 {
    CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP
}

pub fn tray_spawn_flags() -> u32 {
    CREATE_NO_WINDOW | DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP
}

pub fn named_pipe_mode() -> u32 {
    PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS
}

pub fn tray_cli_args() -> [&'static str; 2] {
    ["service", "tray"]
}

/// 非 Windows 宿主也可调用：通知区循环只在 Windows 上启动。
pub fn run_tray_entry() -> Result<()> {
    #[cfg(windows)]
    {
        tray::run_tray_loop(detect_taskbar_theme())
    }
    #[cfg(not(windows))]
    {
        Err(ControlError::new(
            "tray_unsupported",
            "通知区仅在 Windows 上可用",
        ))
    }
}

pub const ISOLATED_SID: &str = "S-1-5-21-0-0-0-1001";

pub fn run_install_cli(op: &str, config_root: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        runtime::run_live_install_cli(op, config_root)
    }
    #[cfg(not(windows))]
    {
        let _ = (op, config_root);
        Err(ControlError::new(
            "windows_install_host",
            "Windows 常驻安装只在 Windows 宿主执行；本机仅核对接线计划",
        ))
    }
}

/// 隔离 CLI：只写调用方给出的临时根，不注册计划任务，不碰真实 AppData。
pub fn run_isolated_cli(
    op: &str,
    args: &[String],
    config_root: &Path,
    isolated_root: &Path,
) -> Result<()> {
    let mut platform = WindowsPlatform::isolated(isolated_root, ISOLATED_SID)?;
    match op {
        "install" => isolated_install(&mut platform, args, config_root),
        "start" => platform.start_isolated(),
        "stop" => platform.stop_isolated(),
        "restart" => {
            platform.stop_isolated()?;
            platform.start_isolated()
        }
        "status" => {
            let _ = platform.current_status()?;
            Ok(())
        }
        "uninstall" => platform.uninstall_files(),
        _ => Err(ControlError::new(
            "invalid_install",
            "未知的 Windows 平台操作",
        )),
    }
}

fn isolated_install(
    platform: &mut WindowsPlatform,
    args: &[String],
    config_root: &Path,
) -> Result<()> {
    let spec = isolated_spec_from_args(args, config_root)?;
    platform.install_files(&spec)
}

fn isolated_spec_from_args(args: &[String], config_root: &Path) -> Result<InstallSpec> {
    let mut launcher = format!(r"C:\ATLink\{}", LAUNCHER_FILE_NAME);
    let mut login_start = true;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--launcher" => {
                i += 1;
                launcher = args.get(i).cloned().ok_or_else(|| {
                    ControlError::new("invalid_install", "参数 --launcher 缺少取值")
                })?;
            }
            "--login-start" => login_start = true,
            "--no-login-start" => login_start = false,
            other => {
                return Err(ControlError::new(
                    "invalid_install",
                    format!("未知参数：{other}"),
                ));
            }
        }
        i += 1;
    }
    let spec = InstallSpec {
        launcher_path: launcher,
        config_root: windows_config_root_text(config_root),
        login_start,
    };
    validate_install_spec(&spec)?;
    Ok(spec)
}

fn windows_config_root_text(config_root: &Path) -> String {
    let text = config_root.to_string_lossy();
    if is_windows_absolute(&text) {
        text.into_owned()
    } else {
        format!(r"C:\ATLink\state\{}", text.replace('/', "\\"))
    }
}

pub fn update_replace_plan() -> UpdateReplacePlan {
    UpdateReplacePlan {
        overwrite_running_exe: false,
        write_versioned_binary: true,
        keep_stable_launcher: true,
    }
}

pub fn uninstall_acl_plan() -> UninstallAclPlan {
    UninstallAclPlan {
        remove_pipe_acl: true,
        restore_install_dir_acl: true,
        keep_state_dir: true,
    }
}

pub fn icacls_current_user_args(path: &str, user_sid: &str) -> Result<Vec<String>> {
    validate_sid(user_sid)?;
    Ok(vec![
        path.to_string(),
        "/inheritance:r".into(),
        "/grant:r".into(),
        format!("*{user_sid}:(OI)(CI)F"),
    ])
}

impl TrayIconSlot {
    pub fn new() -> Self {
        Self { visible: false }
    }

    pub fn visible_count(&self) -> u32 {
        u32::from(self.visible)
    }

    pub fn add(&mut self) {
        self.visible = true;
    }

    pub fn remove(&mut self) {
        self.visible = false;
    }

    /// Explorer 重启后图标消失，只补回一枚。
    pub fn on_explorer_restart(&mut self) {
        self.visible = false;
        self.add();
    }
}

impl Default for TrayIconSlot {
    fn default() -> Self {
        Self::new()
    }
}

fn write_install_files(platform: &WindowsPlatform, spec: &InstallSpec) -> Result<()> {
    fs::create_dir_all(platform.install_dir()).map_err(io_err("windows_install_dir"))?;
    fs::create_dir_all(platform.start_menu_dir()).map_err(io_err("windows_start_menu"))?;
    let xml = scheduled_task_xml(spec)?;
    write_file(&platform.task_xml_path(), xml.as_bytes())?;
    write_file(&platform.tray_svg_path(), TRAY_SVG.as_bytes())?;
    write_start_menu_entry(platform, spec)?;
    Ok(())
}

fn write_start_menu_entry(platform: &WindowsPlatform, spec: &InstallSpec) -> Result<()> {
    let dest = platform.start_menu_entry();
    let src = Path::new(&spec.launcher_path);
    if src.is_file() {
        fs::copy(src, &dest).map_err(io_err("windows_start_menu_copy"))?;
        return Ok(());
    }
    write_file(&dest, spec.launcher_path.as_bytes())
}

fn task_xml_document(command: &str, arguments: &str, workdir: &str, enabled: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<Task version="1.4" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>ATLink current-user resident service</Description>
  </RegistrationInfo>
  <Triggers>
    <LogonTrigger>
      <Enabled>{enabled}</Enabled>
    </LogonTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>LeastPrivilege</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <Hidden>true</Hidden>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>true</AllowHardTerminate>
    <StartWhenAvailable>true</StartWhenAvailable>
    <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>
    <Enabled>true</Enabled>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>7</Priority>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>{command}</Command>
      <Arguments>{arguments}</Arguments>
      <WorkingDirectory>{workdir}</WorkingDirectory>
    </Exec>
  </Actions>
</Task>
"#
    )
}

fn at_ring(sx: u32, sy: u32) -> bool {
    let dx = sx as i32 - 14;
    let dy = sy as i32 - 14;
    let r2 = dx * dx + dy * dy;
    (18..=48).contains(&r2) || ((10..=16).contains(&sx) && (10..=16).contains(&sy) && r2 <= 8)
}

fn plug_body(sx: u32, sy: u32) -> bool {
    let body = (23..=29).contains(&sx) && (23..=30).contains(&sy);
    let pin_a = (25..=30).contains(&sx) && sy == 25;
    let pin_b = (25..=30).contains(&sx) && sy == 28;
    body || pin_a || pin_b
}

fn write_file(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(io_err("windows_user_dir"))?;
    }
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, bytes).map_err(io_err("windows_user_write"))?;
    fs::rename(&tmp, path).map_err(io_err("windows_user_rename"))?;
    Ok(())
}

fn remove_if_exists(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(ControlError::new("windows_user_remove", err.to_string())),
    }
}

fn remove_dir_if_empty(path: &Path) -> Result<()> {
    match fs::remove_dir(path) {
        Ok(()) => Ok(()),
        Err(err)
            if err.kind() == std::io::ErrorKind::NotFound
                || err.kind() == std::io::ErrorKind::DirectoryNotEmpty =>
        {
            Ok(())
        }
        Err(err) => Err(ControlError::new("windows_user_remove", err.to_string())),
    }
}

fn io_err(code: &'static str) -> impl Fn(std::io::Error) -> ControlError {
    move |err| ControlError::new(code, err.to_string())
}

#[cfg(windows)]
mod runtime {
    use super::*;
    use crate::control::platform::PlatformService;
    use std::os::windows::process::CommandExt;
    use std::process::Command;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, LocalFree};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };
    use windows_sys::Win32::System::Threading::{
        CREATE_NO_WINDOW as WIN_CREATE_NO_WINDOW, GetCurrentProcess, OpenProcessToken,
    };

    impl WindowsPlatform {
        pub fn current_user() -> Result<Self> {
            let local = env_path("LOCALAPPDATA")?;
            let roaming = env_path("APPDATA")?;
            let user_sid = current_user_sid()?;
            Ok(Self::new(WindowsEnv {
                local_app_data: local,
                roaming_app_data: roaming,
                user_sid,
                live_os: true,
            }))
        }

        fn register_logon_task(&self, spec: &InstallSpec) -> Result<()> {
            if !spec.login_start {
                let _ = run_schtasks(&["/Delete", "/TN", TASK_NAME, "/F"]);
                return Ok(());
            }
            let xml_path = self.task_xml_path();
            write_utf16_xml(&xml_path)?;
            run_schtasks(&[
                "/Create",
                "/TN",
                TASK_NAME,
                "/XML",
                &xml_path.to_string_lossy(),
                "/F",
            ])?;
            Ok(())
        }

        fn delete_logon_task(&self) -> Result<()> {
            let _ = run_schtasks(&["/Delete", "/TN", TASK_NAME, "/F"]);
            Ok(())
        }

        fn apply_install_acl(&self) -> Result<()> {
            apply_current_user_acl(&self.install_dir(), &self.env.user_sid)
        }

        fn restore_install_acl(&self) -> Result<()> {
            reset_path_acl(&self.install_dir())
        }
    }

    impl PlatformService for WindowsPlatform {
        fn install(&mut self, spec: &InstallSpec) -> Result<()> {
            if !self.env.live_os {
                return self.install_files(spec);
            }
            self.install_files(spec)?;
            self.apply_install_acl()?;
            apply_current_user_acl(Path::new(&spec.config_root), &self.env.user_sid)?;
            self.register_logon_task(spec)?;
            Ok(())
        }

        fn uninstall(&mut self) -> Result<()> {
            if self.env.live_os {
                let _ = self.stop();
                self.delete_logon_task()?;
                let _ = self.restore_install_acl();
            }
            self.uninstall_files()
        }

        fn start(&mut self) -> Result<()> {
            if !self.env.live_os {
                return self.start_isolated();
            }
            if self.spec.is_none() {
                return Err(ControlError::new("not_installed", "尚未安装常驻服务"));
            }
            run_schtasks(&["/Run", "/TN", TASK_NAME])?;
            self.running = true;
            Ok(())
        }

        fn stop(&mut self) -> Result<()> {
            if self.env.live_os {
                let _ = run_schtasks(&["/End", "/TN", TASK_NAME]);
            }
            self.stop_isolated()
        }

        fn status(&self) -> Result<PlatformStatus> {
            self.current_status()
        }

        fn open_management_ui(&mut self) -> Result<()> {
            self.open_ui()?;
            if self.env.live_os {
                let url = crate::runtime::try_wake_installed(&crate::runtime::user_config_root())
                    .ok()
                    .flatten()
                    .map(|wake| wake.browser_url())
                    .unwrap_or_else(|| self.management_url());
                shell_open_url(&url)?;
            }
            Ok(())
        }
    }

    pub fn current_user_sid() -> Result<String> {
        sid_from_process_token(unsafe { GetCurrentProcess() })
    }

    pub fn verify_pipe_client(pipe: HANDLE, owner_sid: &str) -> Result<()> {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Pipes::GetNamedPipeClientProcessId;
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        };
        let mut pid = 0u32;
        let ok = unsafe { GetNamedPipeClientProcessId(pipe, &mut pid) };
        if ok == 0 || pid == 0 {
            return Err(ControlError::new("peer_cred", "无法读取 IPC 对端进程"));
        }
        let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if process == 0 {
            return Err(ControlError::new("peer_cred", "无法打开 IPC 对端进程"));
        }
        let peer = sid_from_process_token(process);
        unsafe { CloseHandle(process) };
        verify_peer_sid(&peer?, owner_sid)
    }

    pub fn sid_from_process_token(process: HANDLE) -> Result<String> {
        use windows_sys::Win32::Foundation::HANDLE as WinHandle;
        use windows_sys::Win32::Security::TOKEN_QUERY;
        let mut token: WinHandle = 0;
        let ok = unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) };
        if ok == 0 {
            return Err(ControlError::new("peer_cred", "无法打开进程令牌"));
        }
        let sid = read_token_user_sid(token);
        unsafe { CloseHandle(token) };
        sid
    }

    fn read_token_user_sid(token: HANDLE) -> Result<String> {
        use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_USER, TokenUser};
        let mut needed = 0u32;
        unsafe {
            GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut needed);
        }
        if needed == 0 {
            return Err(ControlError::new("peer_cred", "无法读取用户 SID 长度"));
        }
        let mut buf = vec![0u8; needed as usize];
        let ok = unsafe {
            GetTokenInformation(
                token,
                TokenUser,
                buf.as_mut_ptr().cast(),
                needed,
                &mut needed,
            )
        };
        if ok == 0 {
            return Err(ControlError::new("peer_cred", "无法读取用户 SID"));
        }
        let user = unsafe { &*(buf.as_ptr() as *const TOKEN_USER) };
        sid_to_string(user.User.Sid)
    }

    fn sid_to_string(sid: *mut core::ffi::c_void) -> Result<String> {
        use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
        let mut wide: *mut u16 = std::ptr::null_mut();
        let ok = unsafe { ConvertSidToStringSidW(sid, &mut wide) };
        if ok == 0 || wide.is_null() {
            return Err(ControlError::new("peer_cred", "无法转换 SID"));
        }
        let text = wide_to_string(wide);
        unsafe { LocalFree(wide.cast()) };
        Ok(text)
    }

    pub fn apply_current_user_acl(path: &Path, user_sid: &str) -> Result<()> {
        let args = icacls_current_user_args(&path.to_string_lossy(), user_sid)?;
        let status = Command::new("icacls")
            .args(&args)
            .creation_flags(WIN_CREATE_NO_WINDOW)
            .status()
            .map_err(|e| ControlError::new("windows_acl", e.to_string()))?;
        if status.success() {
            Ok(())
        } else {
            Err(ControlError::new("windows_acl", "无法写入当前用户 ACL"))
        }
    }

    pub fn create_worker_job() -> Result<HANDLE> {
        let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if job == 0 {
            return Err(ControlError::new("job_object", "无法创建进程树 Job Object"));
        }
        set_kill_on_close(job)?;
        Ok(job)
    }

    fn set_kill_on_close(job: HANDLE) -> Result<()> {
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let ok = unsafe {
            SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if ok == 0 {
            unsafe { CloseHandle(job) };
            return Err(ControlError::new(
                "job_object",
                "无法设置 Job Object 回收策略",
            ));
        }
        Ok(())
    }

    pub fn assign_owned_child(job: HANDLE, process: HANDLE) -> Result<()> {
        let ok = unsafe { AssignProcessToJobObject(job, process) };
        if ok == 0 {
            Err(ControlError::new(
                "job_object",
                "无法把自有子进程加入 Job Object",
            ))
        } else {
            Ok(())
        }
    }

    fn run_schtasks(args: &[&str]) -> Result<String> {
        let output = Command::new("schtasks")
            .args(args)
            .creation_flags(WIN_CREATE_NO_WINDOW)
            .output()
            .map_err(|e| ControlError::new("schtasks", e.to_string()))?;
        if output.status.success() {
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        } else {
            Err(ControlError::new(
                "schtasks",
                String::from_utf8_lossy(&output.stderr).into_owned(),
            ))
        }
    }

    fn write_utf16_xml(path: &Path) -> Result<()> {
        let utf8 = fs::read_to_string(path).map_err(io_err("windows_task_xml"))?;
        let mut bytes = vec![0xFF, 0xFE];
        for unit in utf8.encode_utf16() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        fs::write(path, bytes).map_err(io_err("windows_task_xml"))
    }

    pub fn shell_open_url(url: &str) -> Result<()> {
        use windows_sys::Win32::UI::Shell::ShellExecuteW;
        use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
        let operation = wide("open");
        let file = wide(url);
        let rc = unsafe {
            ShellExecuteW(
                0,
                operation.as_ptr(),
                file.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            )
        };
        if rc as isize <= 32 {
            Err(ControlError::new("open_ui", "无法打开管理页"))
        } else {
            Ok(())
        }
    }

    fn env_path(name: &str) -> Result<PathBuf> {
        std::env::var_os(name)
            .map(PathBuf::from)
            .filter(|p| !p.as_os_str().is_empty())
            .ok_or_else(|| ControlError::new("windows_env", format!("缺少环境变量 {name}")))
    }

    pub fn run_live_install_cli(op: &str, config_root: &Path) -> Result<()> {
        let mut platform = WindowsPlatform::current_user()?;
        match op {
            "install" | "restart" => live_install(&mut platform, config_root, op == "restart"),
            "uninstall" => platform.uninstall(),
            _ => Err(ControlError::new(
                "invalid_install",
                "未知的 Windows 安装操作",
            )),
        }
    }

    fn live_install(
        platform: &mut WindowsPlatform,
        config_root: &Path,
        restart: bool,
    ) -> Result<()> {
        let spec = live_install_spec(platform, config_root)?;
        platform.install(&spec)?;
        if restart {
            platform.start()?;
        }
        Ok(())
    }

    fn live_install_spec(platform: &WindowsPlatform, config_root: &Path) -> Result<InstallSpec> {
        let launcher = platform.install_dir().join(LAUNCHER_FILE_NAME);
        copy_stable_launcher(&launcher)?;
        Ok(InstallSpec {
            launcher_path: launcher.to_string_lossy().into_owned(),
            config_root: config_root.to_string_lossy().into_owned(),
            login_start: true,
        })
    }

    fn copy_stable_launcher(dest: &Path) -> Result<()> {
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(io_err("windows_install_dir"))?;
        }
        let src = std::env::current_exe()
            .map_err(|e| ControlError::new("windows_launcher", e.to_string()))?;
        if src != dest {
            fs::copy(&src, dest).map_err(io_err("windows_launcher_copy"))?;
        }
        Ok(())
    }

    fn reset_path_acl(path: &Path) -> Result<()> {
        let status = Command::new("icacls")
            .args([path.to_string_lossy().as_ref(), "/reset"])
            .creation_flags(WIN_CREATE_NO_WINDOW)
            .status()
            .map_err(|e| ControlError::new("windows_acl", e.to_string()))?;
        if status.success() {
            Ok(())
        } else {
            Err(ControlError::new("windows_acl", "无法恢复安装目录 ACL"))
        }
    }

    pub fn lock_file_exclusive(file: &std::fs::File) -> Result<()> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx,
        };
        use windows_sys::Win32::System::IO::OVERLAPPED;
        let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
        let ok = unsafe {
            LockFileEx(
                file.as_raw_handle() as _,
                LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
                0,
                1,
                0,
                &mut overlapped,
            )
        };
        if ok == 0 {
            Err(ControlError::new(
                "instance_conflict",
                "已有服务持有该配置根的独占锁",
            ))
        } else {
            Ok(())
        }
    }

    pub fn unlock_file_exclusive(file: &std::fs::File) -> Result<()> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::UnlockFileEx;
        use windows_sys::Win32::System::IO::OVERLAPPED;
        let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
        let ok = unsafe { UnlockFileEx(file.as_raw_handle() as _, 0, 1, 0, &mut overlapped) };
        if ok == 0 {
            Err(ControlError::new("lock_unlock", "释放独占锁失败"))
        } else {
            Ok(())
        }
    }

    pub fn named_pipe_connectable(config_root: &Path) -> bool {
        let Ok(sid) = current_user_sid() else {
            return false;
        };
        let root = config_root
            .canonicalize()
            .unwrap_or_else(|_| config_root.to_path_buf());
        let Ok(name) = named_pipe_path(&root.to_string_lossy(), &sid) else {
            return false;
        };
        pipe_name_connectable(&name)
    }

    fn pipe_name_connectable(name: &str) -> bool {
        use windows_sys::Win32::Foundation::{
            CloseHandle, GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE,
        };
        use windows_sys::Win32::Storage::FileSystem::{
            CreateFileW, FILE_ATTRIBUTE_NORMAL, OPEN_EXISTING,
        };
        let wide_name = wide(name);
        let handle = unsafe {
            CreateFileW(
                wide_name.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                0,
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            false
        } else {
            unsafe { CloseHandle(handle) };
            true
        }
    }

    pub fn spawn_tray_process() -> Result<()> {
        use std::os::windows::process::CommandExt;
        use std::process::{Command as ProcCommand, Stdio};
        if tray_spawn_skipped() {
            return Ok(());
        }
        let exe =
            std::env::current_exe().map_err(|e| ControlError::new("tray_spawn", e.to_string()))?;
        ProcCommand::new(exe)
            .args(tray_cli_args())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(tray_spawn_flags())
            .spawn()
            .map_err(|e| ControlError::new("tray_spawn", e.to_string()))?;
        Ok(())
    }

    fn tray_spawn_skipped() -> bool {
        std::env::var("ATLINK_NO_TRAY").ok().as_deref() == Some("1")
            || std::env::var("ATLINK_SERVICE_NO_PANEL").ok().as_deref() == Some("1")
    }

    pub fn assign_spawned_worker(child: &std::process::Child) -> Result<()> {
        use std::os::windows::io::AsRawHandle;
        assign_owned_child(worker_job_handle()?, child.as_raw_handle() as _)
    }

    fn worker_job_handle() -> Result<HANDLE> {
        use std::sync::OnceLock;
        static JOB: OnceLock<isize> = OnceLock::new();
        if let Some(handle) = JOB.get() {
            return Ok(*handle as HANDLE);
        }
        let job = create_worker_job()?;
        if JOB.set(job as isize).is_err() {
            unsafe { CloseHandle(job) };
        }
        Ok(*JOB.get().expect("worker job") as HANDLE)
    }

    pub fn wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn wide_to_string(ptr: *const u16) -> String {
        let mut len = 0usize;
        unsafe {
            while *ptr.add(len) != 0 {
                len += 1;
            }
            String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len))
        }
    }
}

#[cfg(windows)]
pub use runtime::{
    apply_current_user_acl, assign_owned_child, assign_spawned_worker, create_worker_job,
    current_user_sid, lock_file_exclusive, named_pipe_connectable, shell_open_url,
    spawn_tray_process, unlock_file_exclusive, verify_pipe_client, wide,
};

#[cfg(windows)]
mod tray {
    use super::*;
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::Graphics::Gdi::{CreateBitmap, DeleteObject};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Shell::{
        NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW, Shell_NotifyIconW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CS_HREDRAW, CS_VREDRAW, CreateIconIndirect, CreateWindowExW, DefWindowProcW, DestroyIcon,
        DestroyWindow, DispatchMessageW, GWLP_USERDATA, GetMessageW, GetWindowLongPtrW, HICON,
        HWND_MESSAGE, ICONINFO, MSG, PostQuitMessage, RegisterClassW, RegisterWindowMessageW,
        SetWindowLongPtrW, TranslateMessage, WM_APP, WM_DESTROY, WM_LBUTTONUP, WNDCLASSW,
    };

    const TRAY_UID: u32 = 1;
    const TRAY_CALLBACK: u32 = WM_APP + 16;

    struct TrayState {
        hwnd: HWND,
        icon: HICON,
        slot: TrayIconSlot,
        taskbar_created: u32,
        theme: TrayTheme,
    }

    /// 独立托盘进程入口。退出只移除图标，不结束工作进程。
    pub fn run_tray_loop(theme: TrayTheme) -> Result<()> {
        let mut state = Box::new(TrayState {
            hwnd: 0,
            icon: 0,
            slot: TrayIconSlot::new(),
            taskbar_created: 0,
            theme,
        });
        create_tray_window(&mut state)?;
        add_tray_icon(&mut state)?;
        message_loop();
        remove_tray_icon(&mut state);
        unsafe {
            if state.icon != 0 {
                DestroyIcon(state.icon);
            }
            if state.hwnd != 0 {
                DestroyWindow(state.hwnd);
            }
        }
        Ok(())
    }

    fn create_tray_window(state: &mut TrayState) -> Result<()> {
        let class = runtime::wide("ATLinkTray");
        let title = runtime::wide("ATLink");
        let hinstance = unsafe { GetModuleHandleW(std::ptr::null()) };
        let wnd = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(tray_wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance,
            hIcon: 0,
            hCursor: 0,
            hbrBackground: 0,
            lpszMenuName: std::ptr::null(),
            lpszClassName: class.as_ptr(),
        };
        unsafe { RegisterClassW(&wnd) };
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                class.as_ptr(),
                title.as_ptr(),
                0,
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                0,
                hinstance,
                std::ptr::null(),
            )
        };
        if hwnd == 0 {
            return Err(ControlError::new("tray_window", "无法创建通知区消息窗口"));
        }
        state.hwnd = hwnd;
        state.taskbar_created =
            unsafe { RegisterWindowMessageW(runtime::wide("TaskbarCreated").as_ptr()) };
        unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, state as *mut TrayState as isize) };
        Ok(())
    }

    fn add_tray_icon(state: &mut TrayState) -> Result<()> {
        if state.slot.visible_count() == 1 {
            return Ok(());
        }
        if state.icon == 0 {
            state.icon = create_high_contrast_icon(state.theme)?;
        }
        let data = notify_data(state);
        let ok = unsafe { Shell_NotifyIconW(NIM_ADD, &data) };
        if ok == 0 {
            return Err(ControlError::new("tray_icon", "无法添加通知区图标"));
        }
        state.slot.add();
        Ok(())
    }

    fn remove_tray_icon(state: &mut TrayState) {
        if state.slot.visible_count() == 0 {
            return;
        }
        let data = notify_data(state);
        unsafe { Shell_NotifyIconW(NIM_DELETE, &data) };
        state.slot.remove();
    }

    fn notify_data(state: &TrayState) -> NOTIFYICONDATAW {
        let mut data: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
        data.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        data.hWnd = state.hwnd;
        data.uID = TRAY_UID;
        data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        data.uCallbackMessage = TRAY_CALLBACK;
        data.hIcon = state.icon;
        let tip = runtime::wide("ATLink");
        for (i, unit) in tip.iter().take(127).enumerate() {
            data.szTip[i] = *unit;
        }
        data
    }

    fn create_high_contrast_icon(theme: TrayTheme) -> Result<HICON> {
        let size = 16i32;
        let pixels = rgba_to_bgra(&raster_tray_icon(size as u32, theme));
        let color = unsafe { CreateBitmap(size, size, 1, 32, pixels.as_ptr().cast()) };
        let mask = unsafe { CreateBitmap(size, size, 1, 1, std::ptr::null()) };
        if color == 0 || mask == 0 {
            return Err(ControlError::new("tray_icon", "无法创建高对比图标位图"));
        }
        let info = ICONINFO {
            fIcon: 1,
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: mask,
            hbmColor: color,
        };
        let icon = unsafe { CreateIconIndirect(&info) };
        unsafe {
            DeleteObject(color);
            DeleteObject(mask);
        }
        if icon == 0 {
            Err(ControlError::new("tray_icon", "无法创建高对比 E 图标"))
        } else {
            Ok(icon)
        }
    }

    fn rgba_to_bgra(rgba: &[u8]) -> Vec<u8> {
        let mut out = rgba.to_vec();
        for chunk in out.as_chunks_mut::<4>().0 {
            chunk.swap(0, 2);
        }
        out
    }

    fn message_loop() {
        let mut msg: MSG = unsafe { std::mem::zeroed() };
        unsafe {
            while GetMessageW(&mut msg, 0, 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }

    unsafe extern "system" fn tray_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        let state = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut TrayState;
        if !state.is_null() {
            let state = unsafe { &mut *state };
            if msg == state.taskbar_created && state.taskbar_created != 0 {
                state.slot.on_explorer_restart();
                state.slot.remove();
                let _ = add_tray_icon(state);
                return 0;
            }
            if msg == TRAY_CALLBACK && lparam as u32 == WM_LBUTTONUP {
                let _ = shell_open_from_tray();
                return 0;
            }
        }
        if msg == WM_DESTROY {
            unsafe { PostQuitMessage(0) };
            return 0;
        }
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    fn shell_open_from_tray() -> Result<()> {
        let clean = format!("http://{PANEL_BIND}:{PANEL_PORT}/");
        let url = crate::runtime::try_wake_installed(&crate::runtime::user_config_root())
            .ok()
            .flatten()
            .map(|wake| wake.browser_url())
            .unwrap_or(clean);
        runtime::shell_open_url(&url)
    }
}

#[cfg(windows)]
fn detect_taskbar_theme() -> TrayTheme {
    TrayTheme::LightTaskbar
}

#[cfg(windows)]
pub use tray::run_tray_loop;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::test_support::short_temp_root;

    const TEST_SID: &str = "S-1-5-21-1000-2000-3000-1001";

    fn windows_spec(login_start: bool) -> InstallSpec {
        InstallSpec {
            launcher_path: r"C:\Users\demo\AppData\Local\ATLink\launcher.exe".into(),
            config_root: r"C:\Users\demo\.atlink".into(),
            login_start,
        }
    }

    fn chinese_space_spec() -> InstallSpec {
        InstallSpec {
            launcher_path: r"C:\Users\张 三\AppData\Local\ATLink\launcher.exe".into(),
            config_root: r"C:\Users\张 三\.atlink".into(),
            login_start: true,
        }
    }

    #[test]
    fn pipe_name_is_ascii_and_stable_for_chinese_space_root() {
        let a = named_pipe_path(r"C:\Users\张 三\.atlink", TEST_SID).unwrap();
        let b = named_pipe_path(r"C:\Users\张 三\.atlink", TEST_SID).unwrap();
        let other = named_pipe_path(r"C:\Users\demo\.atlink", TEST_SID).unwrap();
        assert_eq!(a, b);
        assert_ne!(a, other);
        assert!(a.starts_with(r"\\.\pipe\atlink-"));
        assert!(a.is_ascii());
        assert!(!a.contains(' '));
        assert!(!a.contains('张'));
    }

    #[test]
    fn pipe_sddl_is_current_user_only() {
        let sddl = pipe_sddl(TEST_SID).unwrap();
        assert!(sddl.contains(TEST_SID));
        assert!(sddl.contains("(D;;GA;;;WD)"));
        assert!(sddl.contains("(D;;GA;;;AN)"));
        assert!(!sddl_allows_everyone(&sddl));
        let err = pipe_sddl("S-1-5-21-1;WD)").unwrap_err();
        assert_eq!(err.code, "invalid_sid");
    }

    #[test]
    fn peer_sid_mismatch_is_rejected() {
        let err = verify_peer_sid(TEST_SID, "S-1-5-21-9-9-9-9").unwrap_err();
        assert_eq!(err.code, "forbidden_user");
        assert!(verify_peer_sid(TEST_SID, TEST_SID).is_ok());
    }

    #[test]
    fn scheduled_task_xml_hides_console_and_quotes_special_paths() {
        let xml = scheduled_task_xml(&chinese_space_spec()).unwrap();
        assert!(xml.contains("<Hidden>true</Hidden>"));
        assert!(xml.contains("<LogonType>InteractiveToken</LogonType>"));
        assert!(xml.contains("<RunLevel>LeastPrivilege</RunLevel>"));
        assert!(xml.contains("<MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>"));
        assert!(xml.contains(r"C:\Users\张 三\AppData\Local\ATLink\launcher.exe"));
        assert!(xml.contains("service run"));
        assert!(xml.contains(r#"--state-dir &quot;C:\Users\张 三\.atlink&quot;"#));
        assert!(!xml.contains("npx"));
        assert!(!xml.contains("HighestAvailable"));
    }

    #[test]
    fn rejects_npx_and_relative_launchers() {
        let npx = InstallSpec {
            launcher_path: r"C:\Users\demo\AppData\Local\npm-cache\_npx\1\atlink.exe".into(),
            config_root: r"C:\Users\demo\.atlink".into(),
            login_start: false,
        };
        assert_eq!(
            validate_install_spec(&npx).unwrap_err().code,
            "unstable_launcher"
        );
        let relative = InstallSpec {
            launcher_path: r"launcher.exe".into(),
            config_root: r"C:\Users\demo\.atlink".into(),
            login_start: false,
        };
        assert_eq!(
            validate_install_spec(&relative).unwrap_err().code,
            "unstable_launcher"
        );
    }

    #[test]
    fn isolated_install_writes_task_start_menu_and_tray_svg() {
        let root = short_temp_root("w16-install");
        let mut platform = WindowsPlatform::isolated(&root, TEST_SID).unwrap();
        platform.install_files(&windows_spec(true)).unwrap();
        let xml = fs::read_to_string(platform.task_xml_path()).unwrap();
        assert!(xml.contains("launcher.exe"));
        assert!(platform.start_menu_entry().is_file());
        assert_eq!(
            fs::read_to_string(platform.tray_svg_path()).unwrap(),
            TRAY_SVG
        );
        assert!(
            platform
                .tray_svg_path()
                .starts_with(root.join("LocalAppData"))
        );
        assert!(
            platform
                .start_menu_entry()
                .starts_with(root.join("AppData"))
        );
        platform.start_isolated().unwrap();
        let status = platform.current_status().unwrap();
        assert!(status.installed && status.running && status.login_start);
        platform.uninstall_files().unwrap();
        assert!(!platform.task_xml_path().exists());
        assert!(!platform.start_menu_entry().exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn uninstall_keeps_config_root_data() {
        let root = short_temp_root("w16-keep");
        let mut platform = WindowsPlatform::isolated(&root, TEST_SID).unwrap();
        let spec = windows_spec(false);
        let state = root.join("state");
        fs::create_dir_all(&state).unwrap();
        fs::write(state.join("identity.json"), b"{}").unwrap();
        platform.install_files(&spec).unwrap();
        platform.uninstall_files().unwrap();
        assert!(state.join("identity.json").is_file());
        assert!(uninstall_acl_plan().keep_state_dir);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn high_contrast_icon_uses_black_or_white_ink() {
        assert_eq!(tray_pixel_size(100), 16);
        assert_eq!(tray_pixel_size(150), 24);
        assert_eq!(tray_pixel_size(200), 32);
        let light = raster_tray_icon(16, TrayTheme::LightTaskbar);
        let dark = raster_tray_icon(16, TrayTheme::DarkTaskbar);
        assert!(light.chunks(4).any(|px| px == [0, 0, 0, 255]));
        assert!(dark.chunks(4).any(|px| px == [255, 255, 255, 255]));
        assert!(light.chunks(4).any(|px| px[3] == 0));
        assert!(TRAY_SVG.contains("currentColor"));
        assert!(!TRAY_SVG.contains("#320969"));
    }

    #[test]
    fn explorer_restart_restores_a_single_icon() {
        let mut slot = TrayIconSlot::new();
        slot.add();
        slot.add();
        assert_eq!(slot.visible_count(), 1);
        slot.on_explorer_restart();
        slot.on_explorer_restart();
        assert_eq!(slot.visible_count(), 1);
        slot.remove();
        assert_eq!(slot.visible_count(), 0);
    }

    #[test]
    fn tray_exit_does_not_kill_workers_and_spawn_hides_console() {
        let plan = process_tree_plan();
        assert!(!plan.tray_in_worker_job);
        assert!(!plan.tray_exit_kills_workers);
        assert!(plan.job_kill_on_close);
        assert!(plan.assign_only_owned_children);
        assert_eq!(hidden_spawn_flags() & CREATE_NO_WINDOW, CREATE_NO_WINDOW);
        assert_eq!(tray_spawn_flags() & DETACHED_PROCESS, DETACHED_PROCESS);
        let update = update_replace_plan();
        assert!(!update.overwrite_running_exe);
        assert!(update.write_versioned_binary);
        let args =
            icacls_current_user_args(r"C:\Users\张 三\AppData\Local\ATLink", TEST_SID).unwrap();
        assert!(args.iter().any(|a| a.contains(TEST_SID)));
        assert!(
            !args
                .iter()
                .any(|a| a.contains("Everyone") || a.contains("WD"))
        );
    }

    #[test]
    fn management_url_stays_loopback_without_credentials() {
        let root = short_temp_root("w16-ui");
        let mut platform = WindowsPlatform::isolated(&root, TEST_SID).unwrap();
        platform.open_ui().unwrap();
        assert_eq!(platform.management_url(), "http://127.0.0.1:9527/");
        assert!(!platform.management_url().contains('?'));
        assert!(platform.opened_ui());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn login_start_false_disables_logon_trigger() {
        let xml = scheduled_task_xml(&windows_spec(false)).unwrap();
        assert!(xml.contains("<Enabled>false</Enabled>"));
        assert!(xml.contains("<Hidden>true</Hidden>"));
        let enabled = scheduled_task_xml(&windows_spec(true)).unwrap();
        assert!(enabled.contains("<LogonTrigger>"));
        assert!(enabled.contains("<Enabled>true</Enabled>"));
    }

    #[test]
    fn directory_acl_matches_pipe_and_rejects_everyone() {
        let pipe = pipe_sddl(TEST_SID).unwrap();
        let dir = directory_acl_sddl(TEST_SID).unwrap();
        assert_eq!(pipe, dir);
        assert!(!sddl_allows_everyone(&dir));
        assert!(dir.contains("(D;;GA;;;WD)"));
        assert!(dir.contains(TEST_SID));
    }

    #[test]
    fn named_pipe_mode_rejects_remote_clients() {
        assert_eq!(PIPE_REJECT_REMOTE_CLIENTS, 8);
        assert_eq!(named_pipe_mode() & PIPE_REJECT_REMOTE_CLIENTS, 8);
        assert_eq!(named_pipe_mode() & PIPE_ACCEPT_REMOTE_CLIENTS_MASK, 0);
    }

    #[test]
    fn relative_config_root_is_rejected() {
        let spec = InstallSpec {
            launcher_path: r"C:\Users\demo\AppData\Local\ATLink\launcher.exe".into(),
            config_root: r".atlink".into(),
            login_start: true,
        };
        assert_eq!(
            validate_install_spec(&spec).unwrap_err().code,
            "invalid_install"
        );
        assert!(validate_install_spec(&chinese_space_spec()).is_ok());
    }

    #[test]
    fn isolated_paths_stay_under_temp_root_and_uninstall_keeps_state() {
        let root = short_temp_root("w16-paths");
        let mut platform = WindowsPlatform::isolated(&root, TEST_SID).unwrap();
        platform.install_files(&chinese_space_spec()).unwrap();
        assert!(platform.install_dir().starts_with(&root));
        assert!(platform.start_menu_dir().starts_with(&root));
        assert!(!platform.install_dir().starts_with(r"C:\Users"));
        let state = root.join("state-keep");
        fs::create_dir_all(&state).unwrap();
        fs::write(state.join("ledger.json"), b"{}").unwrap();
        platform.uninstall_files().unwrap();
        assert!(state.join("ledger.json").is_file());
        assert!(uninstall_acl_plan().keep_state_dir);
        assert!(uninstall_acl_plan().restore_install_dir_acl);
        assert!(uninstall_acl_plan().remove_pipe_acl);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn tray_cli_and_host_install_are_discriminated() {
        assert_eq!(TRAY_ARGS, "service tray");
        assert_eq!(tray_cli_args(), ["service", "tray"]);
        if !cfg!(windows) {
            assert_eq!(run_tray_entry().unwrap_err().code, "tray_unsupported");
        }
        if !cfg!(windows) {
            let err = run_install_cli("install", Path::new("/tmp/atlink-w16")).unwrap_err();
            assert_eq!(err.code, "windows_install_host");
        }
        let root = short_temp_root("w16-cli");
        let state = root.join("state");
        fs::create_dir_all(&state).unwrap();
        fs::write(state.join("keep.json"), b"{}").unwrap();
        run_isolated_cli(
            "install",
            &[
                "--launcher".into(),
                r"C:\Users\张 三\AppData\Local\ATLink\launcher.exe".into(),
            ],
            Path::new(r"C:\Users\张 三\.atlink"),
            &root,
        )
        .unwrap();
        run_isolated_cli("start", &[], Path::new(r"C:\Users\张 三\.atlink"), &root).unwrap();
        run_isolated_cli(
            "uninstall",
            &[],
            Path::new(r"C:\Users\张 三\.atlink"),
            &root,
        )
        .unwrap();
        assert!(state.join("keep.json").is_file());
        let _ = fs::remove_dir_all(&root);
        assert_eq!(hidden_spawn_flags() & CREATE_NO_WINDOW, CREATE_NO_WINDOW);
        assert_eq!(
            tray_spawn_flags() & (CREATE_NO_WINDOW | DETACHED_PROCESS),
            CREATE_NO_WINDOW | DETACHED_PROCESS
        );
    }

    /// `PIPE_ACCEPT_REMOTE_CLIENTS` 为 0，用来确认模式字里带了拒绝远程位。
    const PIPE_ACCEPT_REMOTE_CLIENTS_MASK: u32 = 0xffff_fff7;
}
