//! Linux 用户级常驻骨架：systemd 用户单元、桌面入口、托盘探测与无桌面回退。
//!
//! 不变量：
//! - 只写当前用户的 XDG 目录，默认不改 `/etc`、`/usr` 或系统级 systemd。
//! - 单元文件只指向稳定启动器，不指向 npx 缓存、仓库或临时目录。
//! - 管理页始终 `127.0.0.1:9527`，无 DISPLAY 时也不改绑到外网地址。
//! - 用户 systemd 缺失时不假装已安装，改为返回前台运行说明。
//! - 卸载只删除本模块写入的用户文件，默认保留状态目录。
//!
//! `PlatformService` 实现仅在 `cfg(target_os = "linux")` 下启用。
//! 单元/桌面文件生成与隔离目录测试可在其他宿主上编译，便于本机核对内容。

use crate::control::platform::{InstallSpec, PlatformStatus};
use crate::control::{ControlError, PANEL_BIND, PANEL_PORT, Result};
use std::fs;
use std::path::{Path, PathBuf};

/// 支持符号图标的桌面直接复用该 SVG，不另做紫底方块。
pub const TRAY_SVG: &str = include_str!("../../assets/tray.svg");

pub const UNIT_FILE_NAME: &str = "atlink.service";
pub const DESKTOP_FILE_NAME: &str = "atlink.desktop";
pub const TRAY_ICON_FILE_NAME: &str = "atlink-symbolic.svg";
pub const SYSTEM_UNIT_DIR: &str = "/etc/systemd/system";
pub const SYSTEM_APPLICATIONS_DIR: &str = "/usr/share/applications";

const UNSTABLE_MARKERS: &[&str] = &[
    "/_npx/",
    "/.npm/",
    "/npm-cache/",
    "/node_modules/",
    "\\npm-cache\\",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserSystemd {
    Available,
    Missing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayPlan {
    SymbolicTray,
    DesktopFallback,
    CliOnly,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinuxEnv {
    pub home: PathBuf,
    pub config_home: PathBuf,
    pub data_home: PathBuf,
    pub systemd: UserSystemd,
    pub has_display: bool,
    pub tray_host: bool,
    pub live_systemctl: bool,
    pub live_desktop: bool,
}

#[derive(Debug, Clone)]
pub struct LinuxPlatform {
    env: LinuxEnv,
    spec: Option<InstallSpec>,
    running: bool,
    opened_ui: bool,
}

impl LinuxPlatform {
    pub fn new(env: LinuxEnv) -> Self {
        Self {
            env,
            spec: None,
            running: false,
            opened_ui: false,
        }
    }

    /// 隔离测试环境：写入调用方给出的临时目录，且绝不调用 `systemctl`。
    pub fn isolated(root: &Path, systemd: UserSystemd, has_display: bool) -> Result<Self> {
        let home = root.join("home");
        let config_home = home.join(".config");
        let data_home = home.join(".local").join("share");
        fs::create_dir_all(&config_home).map_err(io_err("config_home"))?;
        fs::create_dir_all(&data_home).map_err(io_err("data_home"))?;
        Ok(Self::new(LinuxEnv {
            home,
            config_home,
            data_home,
            systemd,
            has_display,
            tray_host: has_display,
            live_systemctl: false,
            live_desktop: false,
        }))
    }

    /// 把给定目录当作 HOME，写入其下 XDG 路径，且不调用 `systemctl`。
    pub fn isolated_home(home: &Path, systemd: UserSystemd, has_display: bool) -> Result<Self> {
        let config_home = home.join(".config");
        let data_home = home.join(".local").join("share");
        fs::create_dir_all(&config_home).map_err(io_err("config_home"))?;
        fs::create_dir_all(&data_home).map_err(io_err("data_home"))?;
        Ok(Self::new(LinuxEnv {
            home: home.to_path_buf(),
            config_home,
            data_home,
            systemd,
            has_display,
            tray_host: has_display,
            live_systemctl: false,
            live_desktop: false,
        }))
    }

    pub fn set_tray_host(&mut self, tray_host: bool) {
        self.env.tray_host = tray_host;
    }

    pub fn env(&self) -> &LinuxEnv {
        &self.env
    }

    pub fn opened_ui(&self) -> bool {
        self.opened_ui
    }

    pub fn unit_path(&self) -> PathBuf {
        self.env
            .config_home
            .join("systemd")
            .join("user")
            .join(UNIT_FILE_NAME)
    }

    pub fn desktop_path(&self) -> PathBuf {
        self.env
            .data_home
            .join("applications")
            .join(DESKTOP_FILE_NAME)
    }

    pub fn tray_icon_path(&self) -> PathBuf {
        self.env
            .data_home
            .join("icons")
            .join("hicolor")
            .join("scalable")
            .join("apps")
            .join(TRAY_ICON_FILE_NAME)
    }

    pub fn tray_plan(&self) -> TrayPlan {
        tray_plan_for(self.env.has_display, self.env.tray_host)
    }

    pub fn management_url(&self) -> String {
        management_url()
    }

    pub fn cli_hints(&self, launcher_path: &str) -> String {
        cli_control_hints(launcher_path)
    }

    pub fn install_files(&mut self, spec: &InstallSpec) -> Result<()> {
        validate_install_spec(spec)?;
        if self.env.systemd == UserSystemd::Missing {
            return Err(missing_systemd_error(spec));
        }
        self.write_user_files(spec)?;
        self.reload_user_units()?;
        self.spec = Some(spec.clone());
        self.set_login_start(spec.login_start)?;
        Ok(())
    }

    pub fn uninstall_files(&mut self) -> Result<()> {
        if self.env.systemd == UserSystemd::Available {
            let _ = self.set_login_start(false);
            let _ = self.stop_service();
        }
        remove_if_exists(&self.unit_path())?;
        remove_if_exists(&self.desktop_path())?;
        remove_if_exists(&self.tray_icon_path())?;
        let _ = self.reload_user_units();
        self.spec = None;
        self.running = false;
        self.opened_ui = false;
        Ok(())
    }

    pub fn restart_service(&mut self) -> Result<()> {
        if self.env.systemd == UserSystemd::Missing {
            let spec = self.spec.clone().unwrap_or(InstallSpec {
                launcher_path: String::new(),
                config_root: String::new(),
                login_start: false,
            });
            return Err(missing_systemd_error(&spec));
        }
        if self.spec.is_none() && !self.unit_path().is_file() {
            return Err(ControlError::new("not_installed", "尚未安装常驻服务"));
        }
        self.reload_user_units()?;
        self.invoke_user_systemctl(&["restart", UNIT_FILE_NAME])?;
        self.running = true;
        Ok(())
    }

    pub fn start_service(&mut self) -> Result<()> {
        if self.env.systemd == UserSystemd::Missing {
            let spec = self.spec.clone().unwrap_or(InstallSpec {
                launcher_path: String::new(),
                config_root: String::new(),
                login_start: false,
            });
            return Err(missing_systemd_error(&spec));
        }
        if self.spec.is_none() && !self.unit_path().is_file() {
            return Err(ControlError::new("not_installed", "尚未安装常驻服务"));
        }
        self.reload_user_units()?;
        self.invoke_user_systemctl(&["start", UNIT_FILE_NAME])?;
        self.running = true;
        Ok(())
    }

    pub fn stop_service(&mut self) -> Result<()> {
        if self.env.systemd == UserSystemd::Available {
            self.invoke_user_systemctl(&["stop", UNIT_FILE_NAME])?;
        }
        self.running = false;
        Ok(())
    }

    pub fn current_status(&self) -> Result<PlatformStatus> {
        let installed = self.unit_path().is_file();
        let running = if self.env.live_systemctl && installed {
            self.query_unit_active()?
        } else {
            self.running
        };
        Ok(PlatformStatus {
            installed,
            running,
            login_start: installed && self.login_start_enabled(),
        })
    }

    pub fn open_ui(&mut self) -> Result<()> {
        let launcher = self
            .spec
            .as_ref()
            .map(|s| s.launcher_path.as_str())
            .unwrap_or("atlink");
        if !self.env.has_display {
            return Err(no_display_error(launcher));
        }
        if self.env.live_desktop {
            open_loopback_browser(launcher)?;
        }
        self.opened_ui = true;
        Ok(())
    }

    fn write_user_files(&self, spec: &InstallSpec) -> Result<()> {
        write_file(&self.unit_path(), render_user_unit(spec)?.as_bytes())?;
        write_file(&self.desktop_path(), render_desktop_entry(spec)?.as_bytes())?;
        if self.tray_plan() == TrayPlan::SymbolicTray {
            write_file(&self.tray_icon_path(), TRAY_SVG.as_bytes())?;
        } else {
            remove_if_exists(&self.tray_icon_path())?;
        }
        Ok(())
    }

    fn reload_user_units(&self) -> Result<()> {
        if self.env.systemd != UserSystemd::Available {
            return Ok(());
        }
        self.invoke_user_systemctl(&["daemon-reload"])
    }

    fn set_login_start(&mut self, enabled: bool) -> Result<()> {
        if self.env.systemd != UserSystemd::Available {
            return Ok(());
        }
        let action = if enabled { "enable" } else { "disable" };
        self.invoke_user_systemctl(&[action, UNIT_FILE_NAME])
    }

    fn login_start_enabled(&self) -> bool {
        if self.env.live_systemctl {
            return user_unit_enabled();
        }
        self.spec.as_ref().map(|s| s.login_start).unwrap_or(false)
    }

    fn invoke_user_systemctl(&self, args: &[&str]) -> Result<()> {
        if !self.env.live_systemctl {
            return Ok(());
        }
        run_user_systemctl(args).map(|_| ())
    }

    fn query_unit_active(&self) -> Result<bool> {
        if !self.env.live_systemctl {
            return Ok(self.running);
        }
        match run_user_systemctl(&["is-active", UNIT_FILE_NAME]) {
            Ok(output) => Ok(output.trim() == "active"),
            Err(_) => Ok(false),
        }
    }
}

pub fn management_bind() -> &'static str {
    PANEL_BIND
}

pub fn management_url() -> String {
    format!("http://{PANEL_BIND}:{PANEL_PORT}/")
}

pub fn tray_plan(has_display: bool) -> TrayPlan {
    tray_plan_for(has_display, has_display)
}

pub fn tray_plan_for(has_display: bool, tray_host: bool) -> TrayPlan {
    if !has_display {
        TrayPlan::CliOnly
    } else if tray_host {
        TrayPlan::SymbolicTray
    } else {
        TrayPlan::DesktopFallback
    }
}

pub fn detect_display(display: Option<&str>, wayland: Option<&str>) -> bool {
    nonempty(display) || nonempty(wayland)
}

pub fn detect_tray_host(has_display: bool) -> bool {
    if !has_display {
        return false;
    }
    probe_status_notifier_watcher()
}

pub fn foreground_instructions(spec: &InstallSpec) -> String {
    let launcher = if spec.launcher_path.is_empty() {
        "atlink"
    } else {
        spec.launcher_path.as_str()
    };
    format!(
        "未检测到用户级 systemd，未改写系统配置。请以前台模式运行：\n  {launcher} service run\n\
         查看状态：\n  {launcher} service status\n\
         退出：\n  {launcher} service stop\n\
         或在前台进程按 Ctrl+C。\n\
         管理页只监听 {PANEL_BIND}:{PANEL_PORT}，无桌面时也不开放网络端口。\n\
         无托盘时用上述命令查看状态和退出。"
    )
}

pub fn cli_control_hints(launcher_path: &str) -> String {
    format!(
        "无托盘时请用命令管理：`{launcher_path} service status` 查看状态，\
         `{launcher_path} service stop` 退出。管理页：{url}",
        url = management_url()
    )
}

/// 从进程环境构造。测试请用 [`LinuxPlatform::isolated`]，避免碰到真实用户目录。
pub fn from_process_env() -> Result<LinuxPlatform> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| ControlError::new("linux_home", "缺少 HOME，无法定位用户目录"))?;
    let config_home = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".config"));
    let data_home = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".local").join("share"));
    let display = std::env::var("DISPLAY").ok();
    let wayland = std::env::var("WAYLAND_DISPLAY").ok();
    let has_display = detect_display(display.as_deref(), wayland.as_deref());
    Ok(LinuxPlatform::new(LinuxEnv {
        home,
        config_home,
        data_home,
        systemd: detect_user_systemd(),
        has_display,
        tray_host: detect_tray_host(has_display),
        live_systemctl: cfg!(target_os = "linux"),
        live_desktop: cfg!(target_os = "linux"),
    }))
}

/// CLI 构造：隔离 HOME 只写临时目录；真实 Linux 用户才调用 `systemctl --user`。
pub fn platform_for_cli() -> Result<LinuxPlatform> {
    if let Some(home) = isolated_cli_home() {
        let display = std::env::var("DISPLAY").ok();
        let wayland = std::env::var("WAYLAND_DISPLAY").ok();
        let has_display = detect_display(display.as_deref(), wayland.as_deref());
        let mut platform =
            LinuxPlatform::isolated_home(&home, UserSystemd::Available, has_display)?;
        platform.env.tray_host = has_display;
        return Ok(platform);
    }
    from_process_env()
}

fn isolated_cli_home() -> Option<PathBuf> {
    if let Some(home) = std::env::var_os("ATLINK_PLATFORM_HOME") {
        let home = PathBuf::from(home);
        if !home.as_os_str().is_empty() {
            return Some(home);
        }
    }
    None
}

pub fn detect_user_systemd() -> UserSystemd {
    #[cfg(not(target_os = "linux"))]
    {
        UserSystemd::Missing
    }
    #[cfg(target_os = "linux")]
    {
        if std::env::var_os("XDG_RUNTIME_DIR").is_none() {
            return UserSystemd::Missing;
        }
        match run_user_systemctl(&["show-environment"]) {
            Ok(_) => UserSystemd::Available,
            Err(_) => UserSystemd::Missing,
        }
    }
}

pub fn render_user_unit(spec: &InstallSpec) -> Result<String> {
    validate_install_spec(spec)?;
    let exec = systemd_quote(&spec.launcher_path);
    let state = systemd_quote(&spec.config_root);
    Ok(format!(
        "[Unit]\n\
         Description=ATLink resident service\n\
         After=default.target\n\
         \n\
         [Service]\n\
         Type=simple\n\
         ExecStart={exec} service run\n\
         Restart=on-failure\n\
         RestartSec=3\n\
         WorkingDirectory={state}\n\
         Environment=ATLINK_STATE_DIR={state}\n\
         # Management UI binds {PANEL_BIND}:{PANEL_PORT} only.\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n"
    ))
}

pub fn render_desktop_entry(spec: &InstallSpec) -> Result<String> {
    validate_install_spec(spec)?;
    let exec = desktop_quote(&spec.launcher_path);
    Ok(format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=ATLink\n\
         Comment=打开 ATLink 管理界面\n\
         Exec={exec} open\n\
         Icon=atlink-symbolic\n\
         Terminal=false\n\
         Categories=Network;\n\
         StartupNotify=false\n"
    ))
}

pub fn unit_has_network_bind(unit: &str) -> bool {
    const FORBIDDEN: &[&str] = &[
        "0.0.0.0",
        "[::]",
        "ListenStream",
        "ListenDatagram",
        "--bind",
        "INADDR_ANY",
    ];
    unit.lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .any(|line| FORBIDDEN.iter().any(|needle| line.contains(needle)))
}

pub fn validate_install_spec(spec: &InstallSpec) -> Result<()> {
    if spec.launcher_path.is_empty() || spec.config_root.is_empty() {
        return Err(ControlError::new("invalid_install", "安装参数不完整"));
    }
    if !Path::new(&spec.launcher_path).is_absolute() {
        return Err(ControlError::new(
            "unstable_launcher",
            "常驻服务必须指向绝对路径的稳定启动器",
        ));
    }
    if !Path::new(&spec.config_root).is_absolute() {
        return Err(ControlError::new("invalid_install", "配置根必须是绝对路径"));
    }
    if is_unstable_launcher(&spec.launcher_path) {
        return Err(ControlError::new(
            "unstable_launcher",
            "启动器不能指向 npx 缓存、npm 缓存或 node_modules",
        ));
    }
    if spec.launcher_path.contains('\n') || spec.config_root.contains('\n') {
        return Err(ControlError::new("invalid_install", "安装路径含有换行"));
    }
    Ok(())
}

pub fn is_unstable_launcher(path: &str) -> bool {
    UNSTABLE_MARKERS.iter().any(|marker| path.contains(marker))
}

pub fn user_owned_paths(env: &LinuxEnv) -> [PathBuf; 3] {
    let platform = LinuxPlatform::new(env.clone());
    [
        platform.unit_path(),
        platform.desktop_path(),
        platform.tray_icon_path(),
    ]
}

fn missing_systemd_error(spec: &InstallSpec) -> ControlError {
    ControlError::new("systemd_user_missing", foreground_instructions(spec))
}

fn no_display_error(launcher: &str) -> ControlError {
    ControlError::new(
        "no_display",
        format!(
            "当前没有图形桌面。管理页仍只在本机回环提供：{}。{}",
            management_url(),
            cli_control_hints(launcher)
        ),
    )
}

fn no_browser_error(launcher: &str) -> ControlError {
    ControlError::new(
        "no_browser",
        format!(
            "无法打开浏览器。管理页仍只在本机回环提供：{}。{}",
            management_url(),
            cli_control_hints(launcher)
        ),
    )
}

fn open_loopback_browser(launcher: &str) -> Result<()> {
    if std::env::var("ATLINK_NO_BROWSER").ok().as_deref() == Some("1") {
        return Err(no_browser_error(launcher));
    }
    let url = management_url();
    if url.contains('?') {
        return Err(ControlError::new(
            "credential_in_url",
            "管理页地址不得携带凭据",
        ));
    }
    let open_url = crate::runtime::try_wake_installed(&crate::runtime::user_config_root())
        .ok()
        .flatten()
        .map(|wake| wake.browser_url())
        .unwrap_or(url);
    spawn_xdg_open(&open_url).map_err(|_| no_browser_error(launcher))
}

fn spawn_xdg_open(url: &str) -> std::io::Result<()> {
    std::process::Command::new("xdg-open")
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
}

fn reject_system_location(path: &Path) -> Result<()> {
    let text = path.to_string_lossy();
    if text == "/etc"
        || text.starts_with("/etc/")
        || text == "/usr"
        || text.starts_with("/usr/")
        || path.starts_with(SYSTEM_UNIT_DIR)
        || path.starts_with(SYSTEM_APPLICATIONS_DIR)
    {
        return Err(ControlError::new(
            "system_path_forbidden",
            "默认只写当前用户目录，不改系统级配置",
        ));
    }
    Ok(())
}

fn user_unit_enabled() -> bool {
    matches!(
        run_user_systemctl(&["is-enabled", UNIT_FILE_NAME])
            .ok()
            .as_deref()
            .map(str::trim),
        Some("enabled" | "enabled-runtime" | "alias")
    )
}

fn probe_status_notifier_watcher() -> bool {
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
    #[cfg(target_os = "linux")]
    {
        std::process::Command::new("busctl")
            .args([
                "--user",
                "--quiet",
                "status",
                "org.kde.StatusNotifierWatcher",
            ])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    }
}

/// 把平台 CLI 操作落到给定 `LinuxPlatform`。测试传入隔离实例，避免真实用户目录。
pub fn dispatch_op(
    platform: &mut LinuxPlatform,
    op: &str,
    spec: Option<&InstallSpec>,
) -> Result<()> {
    match op {
        "install" => {
            let spec =
                spec.ok_or_else(|| ControlError::new("invalid_install", "安装参数不完整"))?;
            platform.install_files(spec)
        }
        "start" => platform.start_service(),
        "stop" => platform.stop_service(),
        "restart" => platform.restart_service(),
        "status" => platform.current_status().map(|_| ()),
        "uninstall" => platform.uninstall_files(),
        other => Err(ControlError::new(
            "linux_cli",
            format!("未知平台操作 `{other}`"),
        )),
    }
}

fn nonempty(value: Option<&str>) -> bool {
    value.is_some_and(|s| !s.is_empty())
}

fn systemd_quote(value: &str) -> String {
    if value
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"/._-:@".contains(&b))
    {
        return value.to_string();
    }
    let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{escaped}\"")
}

fn desktop_quote(value: &str) -> String {
    if value
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(&b))
    {
        return value.to_string();
    }
    let escaped = value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('`', "\\`")
        .replace('$', "\\$");
    format!("\"{escaped}\"")
}

fn write_file(path: &Path, bytes: &[u8]) -> Result<()> {
    reject_system_location(path)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(io_err("linux_user_dir"))?;
    }
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, bytes).map_err(io_err("linux_user_write"))?;
    fs::rename(&tmp, path).map_err(io_err("linux_user_rename"))?;
    Ok(())
}

fn remove_if_exists(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(ControlError::new("linux_user_remove", err.to_string())),
    }
}

fn io_err(code: &'static str) -> impl Fn(std::io::Error) -> ControlError {
    move |err| ControlError::new(code, err.to_string())
}

fn run_user_systemctl(args: &[&str]) -> Result<String> {
    #[cfg(not(target_os = "linux"))]
    {
        let _ = args;
        Err(ControlError::new(
            "systemd_user_missing",
            "当前宿主不是 Linux，拒绝调用 systemctl --user",
        ))
    }
    #[cfg(target_os = "linux")]
    {
        use std::process::Command;
        let output = Command::new("systemctl")
            .arg("--user")
            .args(args)
            .output()
            .map_err(|e| ControlError::new("systemctl_user", e.to_string()))?;
        if output.status.success() {
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        } else {
            Err(ControlError::new(
                "systemctl_user",
                String::from_utf8_lossy(&output.stderr).into_owned(),
            ))
        }
    }
}

#[cfg(target_os = "linux")]
mod service_impl {
    use super::*;
    use crate::control::platform::PlatformService;

    impl PlatformService for LinuxPlatform {
        fn install(&mut self, spec: &InstallSpec) -> Result<()> {
            self.install_files(spec)
        }

        fn uninstall(&mut self) -> Result<()> {
            self.uninstall_files()
        }

        fn start(&mut self) -> Result<()> {
            self.start_service()
        }

        fn stop(&mut self) -> Result<()> {
            self.stop_service()
        }

        fn status(&self) -> Result<PlatformStatus> {
            self.current_status()
        }

        fn open_management_ui(&mut self) -> Result<()> {
            self.open_ui()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::test_support::short_temp_root;
    use std::fs;

    fn stable_spec(root: &Path, login_start: bool) -> InstallSpec {
        let launcher = root.join("opt").join("atlink").join("launcher");
        fs::create_dir_all(launcher.parent().unwrap()).unwrap();
        fs::write(&launcher, b"#!/bin/sh\n").unwrap();
        InstallSpec {
            launcher_path: launcher.to_string_lossy().into_owned(),
            config_root: root.join("state").to_string_lossy().into_owned(),
            login_start,
        }
    }

    fn isolated_available(tag: &str) -> (PathBuf, LinuxPlatform) {
        let root = short_temp_root(tag);
        let platform = LinuxPlatform::isolated(&root, UserSystemd::Available, true).unwrap();
        (root, platform)
    }

    #[test]
    fn unit_file_points_at_stable_launcher() {
        let (root, mut platform) = isolated_available("w17-unit");
        let spec = stable_spec(&root, true);
        platform.install_files(&spec).unwrap();
        let unit = fs::read_to_string(platform.unit_path()).unwrap();
        assert!(
            unit.contains(&spec.launcher_path),
            "unit should point at stable launcher: {unit}"
        );
        assert!(unit.contains("service run"));
        assert!(!unit.contains("npx"));
        assert!(!unit.contains("/_npx/"));
        assert!(!platform.unit_path().starts_with(SYSTEM_UNIT_DIR));
        let desktop = fs::read_to_string(platform.desktop_path()).unwrap();
        assert!(desktop.contains(&spec.launcher_path));
        assert!(desktop.contains("Icon=atlink-symbolic"));
        let icon = fs::read_to_string(platform.tray_icon_path()).unwrap();
        assert_eq!(icon, TRAY_SVG);
        assert!(icon.contains("currentColor"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn unit_file_has_no_network_bind() {
        let (root, mut platform) = isolated_available("w17-bind");
        let spec = stable_spec(&root, false);
        platform.install_files(&spec).unwrap();
        let unit = fs::read_to_string(platform.unit_path()).unwrap();
        assert!(!unit_has_network_bind(&unit), "{unit}");
        assert!(unit.contains(PANEL_BIND));
        assert_eq!(management_bind(), "127.0.0.1");
        assert_eq!(platform.management_url(), "http://127.0.0.1:9527/");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn no_display_keeps_loopback_and_cli_fallback() {
        let root = short_temp_root("w17-nodisp");
        let mut platform = LinuxPlatform::isolated(&root, UserSystemd::Available, false).unwrap();
        let spec = stable_spec(&root, false);
        platform.install_files(&spec).unwrap();
        assert_eq!(platform.tray_plan(), TrayPlan::CliOnly);
        assert!(!platform.tray_icon_path().is_file());
        let unit = fs::read_to_string(platform.unit_path()).unwrap();
        assert!(!unit_has_network_bind(&unit));
        assert_eq!(management_bind(), "127.0.0.1");
        let err = platform.open_ui().unwrap_err();
        assert_eq!(err.code, "no_display");
        assert!(err.message.contains("127.0.0.1:9527"));
        assert!(err.message.contains("service status"));
        assert!(err.message.contains("service stop"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn missing_systemd_falls_back_to_foreground_instructions() {
        let root = short_temp_root("w17-nosystemd");
        let mut platform = LinuxPlatform::isolated(&root, UserSystemd::Missing, false).unwrap();
        let spec = stable_spec(&root, true);
        let err = platform.install_files(&spec).unwrap_err();
        assert_eq!(err.code, "systemd_user_missing");
        assert!(err.message.contains("前台模式"));
        assert!(err.message.contains("service run"));
        assert!(err.message.contains("127.0.0.1:9527"));
        assert!(err.message.contains(&spec.launcher_path));
        assert!(!platform.unit_path().exists());
        assert!(!platform.desktop_path().exists());
        let start_err = platform.start_service().unwrap_err();
        assert_eq!(start_err.code, "systemd_user_missing");
        assert!(start_err.message.contains("前台模式"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn uninstall_removes_only_user_files() {
        let (root, mut platform) = isolated_available("w17-uninst");
        let spec = stable_spec(&root, true);
        let keep = platform.env.home.join("keep-me.txt");
        fs::write(&keep, b"keep").unwrap();
        let state = PathBuf::from(&spec.config_root);
        fs::create_dir_all(&state).unwrap();
        fs::write(state.join("identity.json"), b"{}").unwrap();
        platform.install_files(&spec).unwrap();
        assert!(platform.unit_path().is_file());
        platform.uninstall_files().unwrap();
        assert!(!platform.unit_path().exists());
        assert!(!platform.desktop_path().exists());
        assert!(!platform.tray_icon_path().exists());
        assert!(keep.is_file());
        assert!(state.join("identity.json").is_file());
        assert!(Path::new(&spec.launcher_path).is_file());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn desktop_fallback_when_tray_host_missing() {
        assert_eq!(tray_plan_for(true, false), TrayPlan::DesktopFallback);
        assert_eq!(tray_plan_for(true, true), TrayPlan::SymbolicTray);
        assert_eq!(tray_plan_for(false, true), TrayPlan::CliOnly);
        assert!(detect_display(Some(":0"), None));
        assert!(detect_display(None, Some("wayland-0")));
        assert!(!detect_display(None, None));
        assert!(!detect_display(Some(""), Some("")));
    }

    #[test]
    fn rejects_npx_cache_launcher() {
        let spec = InstallSpec {
            launcher_path: "/tmp/npm/_npx/123/bin/atlink".into(),
            config_root: "/tmp/atlink-state".into(),
            login_start: false,
        };
        let err = validate_install_spec(&spec).unwrap_err();
        assert_eq!(err.code, "unstable_launcher");
    }

    #[test]
    fn generated_unit_and_desktop_stay_in_temp_dir() {
        let (root, mut platform) = isolated_available("w17-isolated");
        let spec = stable_spec(&root, false);
        platform.install_files(&spec).unwrap();
        for path in user_owned_paths(platform.env()) {
            assert!(
                path.starts_with(&platform.env.home),
                "{} escaped isolated home",
                path.display()
            );
        }
        assert!(!platform.unit_path().starts_with("/etc"));
        assert!(!platform.desktop_path().starts_with("/usr"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn tray_host_missing_writes_desktop_without_icon() {
        let (root, mut platform) = isolated_available("w17-trayfb");
        platform.set_tray_host(false);
        let spec = stable_spec(&root, false);
        platform.install_files(&spec).unwrap();
        assert_eq!(platform.tray_plan(), TrayPlan::DesktopFallback);
        assert!(platform.desktop_path().is_file());
        assert!(!platform.tray_icon_path().is_file());
        platform.open_ui().unwrap();
        assert!(platform.opened_ui());
        assert_eq!(platform.management_url(), "http://127.0.0.1:9527/");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn no_browser_keeps_loopback_cli_hints() {
        let err = no_browser_error("/opt/atlink/launcher");
        assert_eq!(err.code, "no_browser");
        assert!(err.message.contains("127.0.0.1:9527"));
        assert!(err.message.contains("service status"));
        assert!(err.message.contains("service stop"));
        assert!(!err.message.contains("0.0.0.0"));
    }

    #[test]
    fn quoted_space_paths_stay_in_user_unit() {
        let root = short_temp_root("w17-space");
        let mut platform = LinuxPlatform::isolated(&root, UserSystemd::Available, true).unwrap();
        let launcher = root.join("opt dir").join("atlink launcher");
        fs::create_dir_all(launcher.parent().unwrap()).unwrap();
        fs::write(&launcher, b"#!/bin/sh\n").unwrap();
        let spec = InstallSpec {
            launcher_path: launcher.to_string_lossy().into_owned(),
            config_root: root.join("state dir").to_string_lossy().into_owned(),
            login_start: false,
        };
        platform.install_files(&spec).unwrap();
        let unit = fs::read_to_string(platform.unit_path()).unwrap();
        assert!(unit.contains(&format!("\"{}\"", spec.launcher_path)));
        assert!(unit.contains("service run"));
        assert!(!unit_has_network_bind(&unit));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn isolated_dispatch_install_status_uninstall() {
        let (root, mut platform) = isolated_available("w17-cli");
        let spec = stable_spec(&root, true);
        dispatch_op(&mut platform, "install", Some(&spec)).unwrap();
        let status = platform.current_status().unwrap();
        assert!(status.installed && status.login_start);
        dispatch_op(&mut platform, "start", None).unwrap();
        assert!(platform.current_status().unwrap().running);
        dispatch_op(&mut platform, "restart", None).unwrap();
        dispatch_op(&mut platform, "uninstall", None).unwrap();
        assert!(!platform.unit_path().exists());
        assert!(Path::new(&spec.launcher_path).is_file());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rejects_relative_config_root() {
        let spec = InstallSpec {
            launcher_path: "/opt/atlink/launcher".into(),
            config_root: "relative-state".into(),
            login_start: false,
        };
        let err = validate_install_spec(&spec).unwrap_err();
        assert_eq!(err.code, "invalid_install");
    }
}
