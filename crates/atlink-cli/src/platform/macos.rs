//! macOS 用户 LaunchAgent 与菜单栏实现。
//!
//! 不变量：
//! - `MacosPlatform::isolated` 只写入调用方给出的隔离 HOME，拒绝真实用户 `~/Library/LaunchAgents`。
//! - 菜单栏「登录时启动」开关受 `ATLINK_PLATFORM_HOME` 隔离优先约束，真实模式下写入当前用户 `~/Library/LaunchAgents/cn.at.atlink.plist` 且不重复拉起第二进程。
//! - LaunchAgent 只启动 `service run`，登录路径不打开浏览器。
//! - 用户退出写标记并以成功退出，崩溃才允许系统按 KeepAlive 重拉。
//! - 卸载只删本模块写入的启动项与快捷入口，默认保留配置根数据。
//! - 真实用户目录以 passwd 家目录为准，不因测试改写 `HOME` 而误判。

use crate::control::platform::{InstallSpec, PlatformService, PlatformStatus};
use crate::control::{ControlError, PANEL_BIND, PANEL_PORT, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

#[cfg(target_os = "macos")]
#[path = "macos_tray.rs"]
mod macos_tray;

#[cfg(target_os = "macos")]
pub use macos_tray::run_menu_bar_tray;

pub const LAUNCH_AGENT_LABEL: &str = "cn.at.atlink";
pub const LAUNCH_AGENT_FILE: &str = "cn.at.atlink.plist";
pub const SHORTCUT_APP_NAME: &str = "ATLink.app";
pub const TRAY_TEMPLATE_18: &[u8] = include_bytes!("../../assets/tray-18.png");
pub const TRAY_TEMPLATE_36: &[u8] = include_bytes!("../../assets/tray-36.png");

const UNSTABLE_MARKERS: &[&str] = &["/_npx/", "/.npm/", "/npm-cache/", "/node_modules/"];
const RECORD_FILE: &str = "macos-install.json";
const RUNNING_FILE: &str = "macos-running";
const USER_QUIT_FILE: &str = "user-quit";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceExit {
    UserQuit,
    Crash,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartReason {
    Login,
    Manual,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuAction {
    OpenManagement,
    PauseAll,
    ResumeAll,
    CheckUpdate,
    ToggleLoginStart,
    Quit,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct InstallRecord {
    launcher_path: String,
    config_root: String,
    login_start: bool,
}

#[derive(Debug, Clone)]
pub struct MacosPlatform {
    home: PathBuf,
    spec: Option<InstallSpec>,
    running: bool,
    opened_ui: bool,
    last_opened_url: Option<String>,
    last_browser_url: Option<String>,
    menu_attached: bool,
    last_start_reason: Option<StartReason>,
}

pub fn management_url() -> String {
    format!("http://{PANEL_BIND}:{PANEL_PORT}/")
}

pub fn tray_template_png(retina: bool) -> &'static [u8] {
    if retina {
        TRAY_TEMPLATE_36
    } else {
        TRAY_TEMPLATE_18
    }
}

pub fn menu_bar_items() -> &'static [(&'static str, MenuAction)] {
    &[
        ("打开管理界面", MenuAction::OpenManagement),
        ("暂停全部", MenuAction::PauseAll),
        ("恢复", MenuAction::ResumeAll),
        ("检查更新", MenuAction::CheckUpdate),
        ("登录时启动", MenuAction::ToggleLoginStart),
        ("退出 ATLink", MenuAction::Quit),
    ]
}

pub fn classify_service_exit(user_quit_marker: bool, exit_success: bool) -> ServiceExit {
    if user_quit_marker || exit_success {
        ServiceExit::UserQuit
    } else {
        ServiceExit::Crash
    }
}

pub fn should_relaunch_after_exit(exit: ServiceExit) -> bool {
    matches!(exit, ServiceExit::Crash)
}

pub fn login_program_arguments(launcher: &str) -> Vec<String> {
    vec![
        launcher.to_string(),
        "service".to_string(),
        "run".to_string(),
    ]
}

/// 解析菜单栏「登录时启动」目标 HOME：若显式设置了 `ATLINK_PLATFORM_HOME` 则优先隔离目录，否则使用真实用户目录。
pub fn login_start_home() -> Option<PathBuf> {
    if let Some(override_home) = std::env::var_os(super::PLATFORM_HOME_ENV) {
        let trimmed = override_home.to_string_lossy().trim().to_string();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    real_user_home()
}

pub fn launch_agent_path_in(home: &Path) -> PathBuf {
    home.join("Library")
        .join("LaunchAgents")
        .join(LAUNCH_AGENT_FILE)
}

/// 查询指定 HOME 下是否已启用登录时启动（plist 存在且 `RunAtLoad = true`）。
pub fn is_login_start_enabled_in(home: &Path) -> bool {
    let path = launch_agent_path_in(home);
    fs::read_to_string(path)
        .map(|text| plist_run_at_load(&text))
        .unwrap_or(false)
}

/// 查询当前用户的 macOS 登录时启动状态。
pub fn is_login_start_enabled() -> bool {
    login_start_home().is_some_and(|home| is_login_start_enabled_in(&home))
}

/// 为当前用户切换 macOS 登录时启动。不会重复拉起当前已运行的服务进程。
pub fn set_login_start(config_root: &Path, enable: bool) -> Result<bool> {
    let home = login_start_home()
        .ok_or_else(|| ControlError::new("home_unavailable", "无法定位当前用户目录"))?;
    let sync_launchctl = std::env::var_os(super::PLATFORM_HOME_ENV)
        .map(|v| v.to_string_lossy().trim().is_empty())
        .unwrap_or(true);
    let launcher = crate::runtime::layout_for(config_root).program_path;
    set_login_start_in(&home, config_root, &launcher, enable, sync_launchctl)
}

/// 在指定 HOME 下写入或移除 LaunchAgent plist；`sync_launchctl` 为真时同步清除 launchd 禁用标记。
pub fn set_login_start_in(
    home: &Path,
    config_root: &Path,
    launcher_path: &Path,
    enable: bool,
    sync_launchctl: bool,
) -> Result<bool> {
    let plist_path = launch_agent_path_in(home);
    if !enable {
        remove_if_exists(&plist_path)?;
        return Ok(false);
    }
    let abs_root = config_root
        .canonicalize()
        .unwrap_or_else(|_| config_root.to_path_buf());
    let abs_launcher = launcher_path
        .canonicalize()
        .unwrap_or_else(|_| launcher_path.to_path_buf());
    let spec = InstallSpec {
        launcher_path: abs_launcher.to_string_lossy().into_owned(),
        config_root: abs_root.to_string_lossy().into_owned(),
        login_start: true,
    };
    validate_spec(&spec)?;
    ensure_dir(&abs_root)?;
    write_launch_agent(&plist_path, &spec)?;
    save_record(&abs_root, &spec)?;
    if sync_launchctl {
        sync_launchd_enable_override();
    }
    Ok(true)
}

fn sync_launchd_enable_override() {
    let uid = current_uid();
    let target = format!("gui/{uid}/{LAUNCH_AGENT_LABEL}");
    // 仅清除禁用覆盖标记以便下次登录生效，绝不调用 bootstrap 避免与当前进程争锁。
    let _ = std::process::Command::new("/bin/launchctl")
        .args(["enable", &target])
        .status();
}

fn current_uid() -> u32 {
    unsafe extern "C" {
        fn getuid() -> u32;
    }
    unsafe { getuid() }
}

impl MacosPlatform {
    /// 隔离构造：HOME 必须不是当前真实用户目录。
    pub fn isolated(home: impl AsRef<Path>) -> Result<Self> {
        let home = home.as_ref().to_path_buf();
        reject_real_home(&home)?;
        let mut platform = Self {
            home,
            spec: None,
            running: false,
            opened_ui: false,
            last_opened_url: None,
            last_browser_url: None,
            menu_attached: false,
            last_start_reason: None,
        };
        platform.reload_installed()?;
        Ok(platform)
    }

    fn reload_installed(&mut self) -> Result<()> {
        let plist = self.launch_agent_path();
        if !plist.exists() {
            return Ok(());
        }
        let spec = load_spec_from_plist(&plist)?;
        let root = PathBuf::from(&spec.config_root);
        self.running = running_path(&root).exists();
        self.menu_attached = self.running;
        self.spec = Some(spec);
        Ok(())
    }

    pub fn launch_agent_path(&self) -> PathBuf {
        self.home
            .join("Library")
            .join("LaunchAgents")
            .join(LAUNCH_AGENT_FILE)
    }

    pub fn shortcut_path(&self) -> PathBuf {
        self.home.join("Applications").join(SHORTCUT_APP_NAME)
    }

    pub fn opened_management_ui(&self) -> bool {
        self.opened_ui
    }

    pub fn last_opened_url(&self) -> Option<&str> {
        self.last_opened_url.as_deref()
    }

    pub fn last_browser_url(&self) -> Option<&str> {
        self.last_browser_url.as_deref()
    }

    pub fn menu_attached(&self) -> bool {
        self.menu_attached
    }

    pub fn last_start_reason(&self) -> Option<StartReason> {
        self.last_start_reason
    }

    pub fn start_with_reason(&mut self, reason: StartReason) -> Result<()> {
        self.last_start_reason = Some(reason);
        self.start()?;
        Ok(())
    }

    pub fn handle_menu_action(&mut self, action: MenuAction) -> Result<()> {
        match action {
            MenuAction::OpenManagement => self.open_management_ui(),
            MenuAction::Quit => self.stop(),
            MenuAction::PauseAll
            | MenuAction::ResumeAll
            | MenuAction::CheckUpdate
            | MenuAction::ToggleLoginStart => Ok(()),
        }
    }
}

impl PlatformService for MacosPlatform {
    fn install(&mut self, spec: &InstallSpec) -> Result<()> {
        validate_spec(spec)?;
        reject_real_home(&self.home)?;
        let config_root = PathBuf::from(&spec.config_root);
        ensure_dir(&config_root)?;
        write_launch_agent(&self.launch_agent_path(), spec)?;
        write_shortcut_app(&self.shortcut_path(), spec)?;
        save_record(&config_root, spec)?;
        self.spec = Some(spec.clone());
        Ok(())
    }

    fn uninstall(&mut self) -> Result<()> {
        reject_real_home(&self.home)?;
        if self.spec.is_none() {
            let _ = self.reload_installed();
        }
        let _ = self.stop();
        remove_if_exists(&self.launch_agent_path())?;
        remove_dir_if_exists(&self.shortcut_path())?;
        if let Some(spec) = &self.spec {
            let root = PathBuf::from(&spec.config_root);
            remove_if_exists(&record_path(&root))?;
            remove_if_exists(&running_path(&root))?;
            remove_if_exists(&user_quit_path(&root))?;
        }
        self.spec = None;
        self.running = false;
        self.menu_attached = false;
        Ok(())
    }

    fn start(&mut self) -> Result<()> {
        if self.spec.is_none() {
            self.reload_installed()?;
        }
        let spec = self
            .spec
            .clone()
            .ok_or_else(|| ControlError::new("not_installed", "尚未安装常驻服务"))?;
        if !self.launch_agent_path().exists() {
            return Err(ControlError::new("not_installed", "尚未安装常驻服务"));
        }
        let root = PathBuf::from(&spec.config_root);
        ensure_runtime_dir(&root)?;
        remove_if_exists(&user_quit_path(&root))?;
        write_marker(&running_path(&root))?;
        self.running = true;
        self.menu_attached = true;
        Ok(())
    }

    fn stop(&mut self) -> Result<()> {
        if self.spec.is_none() {
            let _ = self.reload_installed();
        }
        if let Some(spec) = &self.spec {
            let root = PathBuf::from(&spec.config_root);
            ensure_runtime_dir(&root)?;
            write_marker(&user_quit_path(&root))?;
            remove_if_exists(&running_path(&root))?;
        }
        self.running = false;
        Ok(())
    }

    fn status(&self) -> Result<PlatformStatus> {
        let installed = self.launch_agent_path().exists();
        let spec = self
            .spec
            .clone()
            .or_else(|| load_spec_from_plist(&self.launch_agent_path()).ok());
        let login_start = spec
            .as_ref()
            .map(|item| item.login_start)
            .or_else(|| load_record_login_start(spec.as_ref()))
            .unwrap_or(false);
        let running = self.running
            || spec
                .as_ref()
                .is_some_and(|item| running_path(Path::new(&item.config_root)).exists());
        Ok(PlatformStatus {
            installed,
            running,
            login_start,
        })
    }

    fn open_management_ui(&mut self) -> Result<()> {
        let url = management_url();
        if url.contains('?') || url.contains("token") {
            return Err(ControlError::new(
                "credential_in_url",
                "管理页地址不得携带凭据",
            ));
        }
        let browser = self
            .spec
            .as_ref()
            .and_then(|spec| {
                crate::runtime::try_wake_installed(Path::new(&spec.config_root))
                    .ok()
                    .flatten()
            })
            .map(|wake| wake.browser_url())
            .unwrap_or_else(|| url.clone());
        self.opened_ui = true;
        self.last_opened_url = Some(url);
        self.last_browser_url = Some(browser);
        Ok(())
    }
}

fn validate_spec(spec: &InstallSpec) -> Result<()> {
    if spec.launcher_path.is_empty() || spec.config_root.is_empty() {
        return Err(ControlError::new("invalid_install", "安装参数不完整"));
    }
    require_absolute(&spec.launcher_path, "launcher_path")?;
    require_absolute(&spec.config_root, "config_root")?;
    if UNSTABLE_MARKERS
        .iter()
        .any(|marker| spec.launcher_path.contains(marker))
    {
        return Err(ControlError::new(
            "unstable_launcher",
            "启动器不能指向 npx 缓存或依赖目录",
        ));
    }
    Ok(())
}

fn require_absolute(path: &str, field: &'static str) -> Result<()> {
    if Path::new(path).is_absolute() {
        Ok(())
    } else {
        Err(ControlError::new(field, "路径必须是绝对路径"))
    }
}

pub fn real_user_home() -> Option<PathBuf> {
    passwd_home().or_else(|| std::env::var_os("HOME").map(PathBuf::from))
}

fn reject_real_home(home: &Path) -> Result<()> {
    if let Some(real_home) = real_user_home()
        && paths_equal(home, &real_home)
    {
        return Err(ControlError::new(
            "isolated_home_required",
            "拒绝写入真实用户 HOME",
        ));
    }
    if let Some(env_home) = std::env::var_os("HOME") {
        let env_home = PathBuf::from(env_home);
        if real_user_home().is_some_and(|real| paths_equal(&env_home, &real))
            && paths_equal(home, &env_home)
        {
            return Err(ControlError::new(
                "isolated_home_required",
                "拒绝写入真实用户 HOME",
            ));
        }
    }
    reject_real_launch_agents(home)
}

fn reject_real_launch_agents(home: &Path) -> Result<()> {
    let Some(real_home) = real_user_home() else {
        return Ok(());
    };
    let real_agents = real_home.join("Library").join("LaunchAgents");
    let target = home.join("Library").join("LaunchAgents");
    if paths_equal(&target, &real_agents) || target.starts_with(&real_agents) {
        return Err(ControlError::new(
            "real_launch_agents_forbidden",
            "拒绝写入真实 LaunchAgents 目录",
        ));
    }
    Ok(())
}

fn passwd_home() -> Option<PathBuf> {
    #[repr(C)]
    struct Passwd {
        pw_name: *const std::os::raw::c_char,
        pw_passwd: *const std::os::raw::c_char,
        pw_uid: u32,
        pw_gid: u32,
        pw_change: i64,
        pw_class: *const std::os::raw::c_char,
        pw_gecos: *const std::os::raw::c_char,
        pw_dir: *const std::os::raw::c_char,
        pw_shell: *const std::os::raw::c_char,
        pw_expire: i64,
    }
    unsafe extern "C" {
        fn getuid() -> u32;
        fn getpwuid(uid: u32) -> *const Passwd;
    }
    unsafe {
        let ptr = getpwuid(getuid());
        if ptr.is_null() {
            return None;
        }
        let dir = (*ptr).pw_dir;
        if dir.is_null() {
            return None;
        }
        std::ffi::CStr::from_ptr(dir)
            .to_str()
            .ok()
            .map(PathBuf::from)
    }
}

fn paths_equal(left: &Path, right: &Path) -> bool {
    if left == right {
        return true;
    }
    match (left.canonicalize(), right.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

fn write_launch_agent(path: &Path, spec: &InstallSpec) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| ControlError::new("launch_agent", "LaunchAgent 路径缺少父目录"))?;
    fs::create_dir_all(parent).map_err(io_err("launch_agent_dir"))?;
    let tmp = parent.join(format!(".{LAUNCH_AGENT_FILE}.tmp.{}", std::process::id()));
    let content = render_launch_agent_plist(spec);
    fs::write(&tmp, content.as_bytes()).map_err(io_err("launch_agent_write"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o644))
            .map_err(io_err("launch_agent_mode"))?;
    }
    fs::rename(&tmp, path).map_err(io_err("launch_agent_rename"))
}

fn render_launch_agent_plist(spec: &InstallSpec) -> String {
    let launcher = xml_escape(&spec.launcher_path);
    let config_root = xml_escape(&spec.config_root);
    let run_at_load = if spec.login_start { "true" } else { "false" };
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
         \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n\
         <dict>\n\
         \x20 <key>Label</key>\n\
         \x20 <string>{LAUNCH_AGENT_LABEL}</string>\n\
         \x20 <key>ProgramArguments</key>\n\
         \x20 <array>\n\
         \x20   <string>{launcher}</string>\n\
         \x20   <string>service</string>\n\
         \x20   <string>run</string>\n\
         \x20 </array>\n\
         \x20 <key>WorkingDirectory</key>\n\
         \x20 <string>{config_root}</string>\n\
         \x20 <key>RunAtLoad</key>\n\
         \x20 <{run_at_load}/>\n\
         \x20 <key>KeepAlive</key>\n\
         \x20 <dict>\n\
         \x20   <key>SuccessfulExit</key>\n\
         \x20   <false/>\n\
         \x20 </dict>\n\
         \x20 <key>ProcessType</key>\n\
         \x20 <string>Background</string>\n\
         \x20 <key>EnvironmentVariables</key>\n\
         \x20 <dict>\n\
         \x20   <key>ATLINK_STATE_DIR</key>\n\
         \x20   <string>{config_root}</string>\n\
         \x20 </dict>\n\
         </dict>\n\
         </plist>\n"
    )
}

fn write_shortcut_app(app: &Path, spec: &InstallSpec) -> Result<()> {
    let macos_dir = app.join("Contents").join("MacOS");
    let resources = app.join("Contents").join("Resources");
    fs::create_dir_all(&macos_dir).map_err(io_err("shortcut_dir"))?;
    fs::create_dir_all(&resources).map_err(io_err("shortcut_dir"))?;
    fs::write(
        app.join("Contents").join("Info.plist"),
        shortcut_info_plist(),
    )
    .map_err(io_err("shortcut_plist"))?;
    let exe = macos_dir.join("ATLink");
    fs::write(&exe, shortcut_executable(&spec.launcher_path)).map_err(io_err("shortcut_exe"))?;
    set_executable(&exe)?;
    fs::write(resources.join("trayTemplate.png"), TRAY_TEMPLATE_18)
        .map_err(io_err("shortcut_icon"))?;
    fs::write(resources.join("trayTemplate@2x.png"), TRAY_TEMPLATE_36)
        .map_err(io_err("shortcut_icon"))?;
    Ok(())
}

fn shortcut_info_plist() -> &'static str {
    "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
     <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
     \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
     <plist version=\"1.0\">\n\
     <dict>\n\
       <key>CFBundleName</key>\n\
       <string>ATLink</string>\n\
       <key>CFBundleDisplayName</key>\n\
       <string>打开 ATLink</string>\n\
       <key>CFBundleIdentifier</key>\n\
       <string>cn.at.atlink.open</string>\n\
       <key>CFBundleExecutable</key>\n\
       <string>ATLink</string>\n\
       <key>CFBundlePackageType</key>\n\
       <string>APPL</string>\n\
       <key>LSUIElement</key>\n\
       <false/>\n\
     </dict>\n\
     </plist>\n"
}

fn shortcut_executable(launcher: &str) -> String {
    format!("#!/bin/sh\nexec {} open\n", shell_single_quote(launcher))
}

fn save_record(config_root: &Path, spec: &InstallSpec) -> Result<()> {
    let dir = platform_dir(config_root);
    ensure_dir(&dir)?;
    let record = InstallRecord {
        launcher_path: spec.launcher_path.clone(),
        config_root: spec.config_root.clone(),
        login_start: spec.login_start,
    };
    let bytes = serde_json::to_vec_pretty(&record)
        .map_err(|e| ControlError::new("install_record", e.to_string()))?;
    fs::write(record_path(config_root), bytes).map_err(io_err("install_record"))
}

fn load_record_login_start(spec: Option<&InstallSpec>) -> Option<bool> {
    let spec = spec?;
    let bytes = fs::read(record_path(Path::new(&spec.config_root))).ok()?;
    let record: InstallRecord = serde_json::from_slice(&bytes).ok()?;
    Some(record.login_start)
}

fn platform_dir(config_root: &Path) -> PathBuf {
    config_root.join("platform")
}

fn record_path(config_root: &Path) -> PathBuf {
    platform_dir(config_root).join(RECORD_FILE)
}

fn runtime_dir(config_root: &Path) -> PathBuf {
    config_root.join("runtime")
}

fn running_path(config_root: &Path) -> PathBuf {
    runtime_dir(config_root).join(RUNNING_FILE)
}

fn user_quit_path(config_root: &Path) -> PathBuf {
    runtime_dir(config_root).join(USER_QUIT_FILE)
}

fn ensure_runtime_dir(config_root: &Path) -> Result<()> {
    ensure_dir(&runtime_dir(config_root))
}

fn ensure_dir(path: &Path) -> Result<()> {
    atlink_client::ensure_secure_dir_0700(path)
        .map_err(|e| ControlError::new("platform_dir", e.to_string()))
}

fn write_marker(path: &Path) -> Result<()> {
    fs::write(path, b"1\n").map_err(io_err("platform_marker"))
}

fn remove_if_exists(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(ControlError::new("platform_remove", err.to_string())),
    }
}

fn remove_dir_if_exists(path: &Path) -> Result<()> {
    match fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(ControlError::new("platform_remove", err.to_string())),
    }
}

fn load_spec_from_plist(path: &Path) -> Result<InstallSpec> {
    let text = fs::read_to_string(path).map_err(io_err("launch_agent_read"))?;
    let launcher_path = first_program_argument(&text)
        .ok_or_else(|| ControlError::new("launch_agent", "LaunchAgent 缺少启动器"))?;
    let config_root = plist_string_after_key(&text, "WorkingDirectory")
        .or_else(|| plist_string_after_key(&text, "ATLINK_STATE_DIR"))
        .ok_or_else(|| ControlError::new("launch_agent", "LaunchAgent 缺少配置根"))?;
    Ok(InstallSpec {
        launcher_path,
        config_root,
        login_start: plist_run_at_load(&text),
    })
}

fn first_program_argument(plist: &str) -> Option<String> {
    let rest = plist.split("<key>ProgramArguments</key>").nth(1)?;
    plist_next_string(rest)
}

fn plist_string_after_key(plist: &str, key: &str) -> Option<String> {
    let marker = format!("<key>{key}</key>");
    let rest = plist.split(&marker).nth(1)?;
    plist_next_string(rest)
}

fn plist_next_string(rest: &str) -> Option<String> {
    let start = rest.find("<string>")? + "<string>".len();
    let end = rest[start..].find("</string>")?;
    Some(xml_unescape(&rest[start..start + end]))
}

fn plist_run_at_load(plist: &str) -> bool {
    plist
        .split("<key>RunAtLoad</key>")
        .nth(1)
        .is_some_and(|rest| rest.trim_start().starts_with("<true/>"))
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn xml_unescape(value: &str) -> String {
    value
        .replace("&quot;", "\"")
        .replace("&gt;", ">")
        .replace("&lt;", "<")
        .replace("&amp;", "&")
}

fn shell_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn set_executable(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))
            .map_err(io_err("shortcut_mode"))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn io_err(code: &'static str) -> impl Fn(std::io::Error) -> ControlError {
    move |err| ControlError::new(code, err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn isolated_root(tag: &str) -> PathBuf {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let root = PathBuf::from(format!("/tmp/atlw15-{}-{}-{}", std::process::id(), tag, n));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("isolated root");
        root
    }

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

    fn isolated_platform(tag: &str) -> (PathBuf, MacosPlatform) {
        let root = isolated_root(tag);
        let home = root.join("home");
        fs::create_dir_all(&home).unwrap();
        let platform = MacosPlatform::isolated(&home).unwrap();
        (root, platform)
    }

    fn real_launch_agent_names() -> Vec<String> {
        let Some(home) = real_user_home() else {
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

    fn png_size(bytes: &[u8]) -> (u32, u32) {
        assert!(bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
        let width = u32::from_be_bytes(bytes[16..20].try_into().unwrap());
        let height = u32::from_be_bytes(bytes[20..24].try_into().unwrap());
        (width, height)
    }

    #[test]
    fn install_writes_plist_under_fake_home_and_uninstall_removes_it() {
        let before = real_launch_agent_names();
        let (root, mut platform) = isolated_platform("install");
        let spec = stable_spec(&root, true);
        platform.install(&spec).unwrap();
        let plist_path = platform.launch_agent_path();
        assert!(plist_path.starts_with(root.join("home")));
        assert!(plist_path.exists());
        let plist = fs::read_to_string(&plist_path).unwrap();
        assert!(plist.contains(&spec.launcher_path));
        assert!(plist.contains("<string>service</string>"));
        assert!(plist.contains("<string>run</string>"));
        assert!(!plist.contains("<string>open</string>"));
        assert!(plist.contains("<key>SuccessfulExit</key>"));
        assert!(
            platform
                .shortcut_path()
                .join("Contents/MacOS/ATLink")
                .exists()
        );
        platform.uninstall().unwrap();
        assert!(!plist_path.exists());
        assert!(!platform.shortcut_path().exists());
        assert!(Path::new(&spec.config_root).exists());
        assert_eq!(real_launch_agent_names(), before);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn login_start_flag_sets_run_at_load() {
        let (root, mut platform) = isolated_platform("loginflag");
        platform.install(&stable_spec(&root, true)).unwrap();
        let on = fs::read_to_string(platform.launch_agent_path()).unwrap();
        assert!(on.contains("<key>RunAtLoad</key>\n  <true/>"));
        assert!(platform.status().unwrap().login_start);
        platform.install(&stable_spec(&root, false)).unwrap();
        let off = fs::read_to_string(platform.launch_agent_path()).unwrap();
        assert!(off.contains("<key>RunAtLoad</key>\n  <false/>"));
        assert!(!platform.status().unwrap().login_start);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn login_start_does_not_open_browser() {
        let (root, mut platform) = isolated_platform("nobrowser");
        platform.install(&stable_spec(&root, true)).unwrap();
        platform.start_with_reason(StartReason::Login).unwrap();
        assert_eq!(platform.last_start_reason(), Some(StartReason::Login));
        assert!(platform.status().unwrap().running);
        assert!(platform.menu_attached());
        assert!(!platform.opened_management_ui());
        assert!(platform.last_opened_url().is_none());
        let plist = fs::read_to_string(platform.launch_agent_path()).unwrap();
        assert!(!plist.to_ascii_lowercase().contains("open"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn shortcut_and_menu_open_management_without_credentials_in_url() {
        let (root, mut platform) = isolated_platform("openui");
        let spec = stable_spec(&root, false);
        platform.install(&spec).unwrap();
        let exe =
            fs::read_to_string(platform.shortcut_path().join("Contents/MacOS/ATLink")).unwrap();
        assert!(exe.contains(" open"));
        platform
            .handle_menu_action(MenuAction::OpenManagement)
            .unwrap();
        assert!(platform.opened_management_ui());
        assert_eq!(platform.last_opened_url(), Some("http://127.0.0.1:9527/"));
        assert!(!platform.last_opened_url().unwrap().contains('#'));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn menu_open_wakes_running_service_without_putting_token_in_recorded_url() {
        let (root, mut platform) = isolated_platform("wakeui");
        let spec = stable_spec(&root, false);
        platform.install(&spec).unwrap();
        let state = PathBuf::from(&spec.config_root);
        std::fs::create_dir_all(state.join("runtime")).unwrap();
        let host = std::thread::spawn({
            let state = state.clone();
            move || {
                let mut options = crate::service::ServiceOptions::new(state);
                options.skip_panel = true;
                let host = crate::service::ServiceHost::start(options).expect("start host");
                host.serve_until_quit().expect("serve host");
            }
        });
        let start = std::time::Instant::now();
        while start.elapsed() < std::time::Duration::from_secs(3) {
            if crate::control::IpcClient::call(
                &state,
                &crate::control::ControlRequest::new(
                    crate::control::ControlOp::Snapshot,
                    state.to_string_lossy().as_ref(),
                ),
            )
            .is_ok()
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        platform
            .handle_menu_action(MenuAction::OpenManagement)
            .unwrap();
        assert_eq!(platform.last_opened_url(), Some("http://127.0.0.1:9527/"));
        let browser = platform.last_browser_url().expect("browser url");
        assert!(browser.starts_with("http://127.0.0.1:9527/#"), "{browser}");
        assert!(!platform.last_opened_url().unwrap().contains('#'));
        let snap = crate::control::IpcClient::call(
            &state,
            &crate::control::ControlRequest::new(
                crate::control::ControlOp::Snapshot,
                state.to_string_lossy().as_ref(),
            ),
        )
        .unwrap();
        let mut quit = crate::control::ControlRequest::new(
            crate::control::ControlOp::Quit,
            state.to_string_lossy().as_ref(),
        );
        quit.expected_revision = Some(snap.revision);
        quit.operation_id = Some("wake-quit".into());
        let _ = crate::control::IpcClient::call(&state, &quit);
        let _ = host.join();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn user_quit_does_not_relaunch_but_crash_does() {
        assert_eq!(classify_service_exit(true, true), ServiceExit::UserQuit);
        assert!(!should_relaunch_after_exit(ServiceExit::UserQuit));
        assert_eq!(classify_service_exit(false, false), ServiceExit::Crash);
        assert!(should_relaunch_after_exit(ServiceExit::Crash));
        let (root, mut platform) = isolated_platform("quit");
        platform.install(&stable_spec(&root, true)).unwrap();
        platform.start().unwrap();
        platform.handle_menu_action(MenuAction::Quit).unwrap();
        let quit = user_quit_path(Path::new(&platform.spec.as_ref().unwrap().config_root));
        assert!(quit.exists());
        assert!(!platform.status().unwrap().running);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn isolated_constructor_refuses_real_home() {
        let real = real_user_home().expect("real home");
        let plist = launch_agent_path_in(&real);
        let before = fs::read(&plist).ok();
        let err = MacosPlatform::isolated(&real).unwrap_err();
        assert_eq!(err.code, "isolated_home_required");
        assert_eq!(fs::read(&plist).ok(), before);
    }

    #[test]
    fn rejects_npx_cache_launcher_and_relative_paths() {
        let (root, mut platform) = isolated_platform("badspec");
        let mut spec = stable_spec(&root, false);
        spec.launcher_path = "/tmp/npm-cache/_npx/atlink".into();
        let err = platform.install(&spec).unwrap_err();
        assert_eq!(err.code, "unstable_launcher");
        spec.launcher_path = "relative-launcher".into();
        let err = platform.install(&spec).unwrap_err();
        assert_eq!(err.code, "launcher_path");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn start_without_install_fails() {
        let (root, mut platform) = isolated_platform("nostart");
        let err = platform.start().unwrap_err();
        assert_eq!(err.code, "not_installed");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn reload_after_install_allows_start_in_new_instance() {
        let (root, mut platform) = isolated_platform("reload");
        platform.install(&stable_spec(&root, true)).unwrap();
        let home = root.join("home");
        let mut again = MacosPlatform::isolated(&home).unwrap();
        again.start().unwrap();
        assert!(again.status().unwrap().installed);
        assert!(again.status().unwrap().running);
        again.stop().unwrap();
        let quit = user_quit_path(Path::new(&again.spec.as_ref().unwrap().config_root));
        assert!(quit.exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn passwd_home_is_rejected_even_if_used_as_platform_home() {
        let real = real_user_home().expect("passwd home");
        let plist = launch_agent_path_in(&real);
        let before = fs::read(&plist).ok();
        let err = MacosPlatform::isolated(&real).unwrap_err();
        assert_eq!(err.code, "isolated_home_required");
        assert_eq!(fs::read(&plist).ok(), before);
    }

    #[test]
    fn login_start_toggle_writes_and_removes_plist_and_preserves_state() {
        let root = isolated_root("logintoggle");
        let home = root.join("home");
        let state = root.join("state");
        let launcher = root.join("opt").join("atlink");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(launcher.parent().unwrap()).unwrap();
        fs::write(&launcher, b"#!/bin/sh\n").unwrap();
        fs::write(state.join("keep.txt"), b"keep").unwrap();

        assert!(!is_login_start_enabled_in(&home));
        let enabled = set_login_start_in(&home, &state, &launcher, true, false).unwrap();
        assert!(enabled);
        assert!(is_login_start_enabled_in(&home));
        let plist = fs::read_to_string(launch_agent_path_in(&home)).unwrap();
        assert!(plist.contains("<key>RunAtLoad</key>\n  <true/>"));
        assert!(plist.contains("<string>service</string>"));
        assert!(plist.contains("<string>run</string>"));
        assert!(plist.contains(&state.canonicalize().unwrap().to_string_lossy().to_string()));

        let disabled = set_login_start_in(&home, &state, &launcher, false, false).unwrap();
        assert!(!disabled);
        assert!(!is_login_start_enabled_in(&home));
        assert!(!launch_agent_path_in(&home).exists());
        assert!(state.join("keep.txt").exists());

        let bad_launcher = PathBuf::from("/tmp/npm-cache/_npx/atlink");
        let err = set_login_start_in(&home, &state, &bad_launcher, true, false).unwrap_err();
        assert_eq!(err.code, "unstable_launcher");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn tray_template_pngs_are_18_and_36() {
        assert_eq!(png_size(TRAY_TEMPLATE_18), (18, 18));
        assert_eq!(png_size(TRAY_TEMPLATE_36), (36, 36));
        assert_eq!(png_size(tray_template_png(false)), (18, 18));
        assert_eq!(png_size(tray_template_png(true)), (36, 36));
        assert_eq!(TRAY_TEMPLATE_18[25], 6);
        assert_eq!(TRAY_TEMPLATE_36[25], 6);
        assert_eq!(menu_bar_items().len(), 6);
        assert_eq!(
            login_program_arguments("/opt/atlink/launcher"),
            vec!["/opt/atlink/launcher", "service", "run"]
        );
    }
}
