//! 启动器与运行环境：配置根、程序绝对路径、服务工作目录和允许环境彼此分开。
//!
//! 不读取 shell 初始化脚本。无参数 / `open` 优先经 W03 IPC 唤起已安装服务。
//! 发现锁或 IPC 时拒绝第二个账本写者，禁止接管。

use crate::control::contract::{ControlOp, ControlRequest};
#[cfg(not(windows))]
use crate::control::ipc::SOCKET_FILE_NAME;
use crate::control::lock::LOCK_FILE_NAME;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::env;
use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::process::Command;

const INSTALL_FILE_NAME: &str = "install.json";
const DEFAULT_UNIX_PATH: &str = "/usr/bin:/bin:/usr/sbin:/sbin";
const ALLOWED_ENV_KEYS: &[&str] = &[
    "HOME",
    "USERPROFILE",
    "USER",
    "LOGNAME",
    "USERNAME",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "LC_MESSAGES",
    "TMPDIR",
    "TEMP",
    "TMP",
    "PATH",
    "ATLINK_STATE_DIR",
    "ATLINK_HUB_URL",
    "ATLINK_PROGRAM_DIR",
    "CLAUDE_CONFIG_DIR",
    "CODEX_HOME",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_RUNTIME_DIR",
];

/// 一次启动看到的四类路径，互不替代。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeLayout {
    pub config_root: PathBuf,
    pub program_path: PathBuf,
    pub service_cwd: PathBuf,
}

/// 已安装服务的定位结果。不创建目录，不读凭据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceLocate {
    pub installed: bool,
    pub running: bool,
    pub ipc_up: bool,
    pub lock_held: bool,
    pub program_missing: bool,
    pub layout: RuntimeLayout,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct InstallRecord {
    #[serde(default)]
    launcher_path: String,
    #[serde(default)]
    program_path: String,
    #[serde(default)]
    service_cwd: String,
}

/// 用户配置根：`ATLINK_STATE_DIR` 优先，否则家目录下 `.atlink`。
pub fn user_config_root() -> PathBuf {
    config_root_from(
        env::var("ATLINK_STATE_DIR").ok().as_deref(),
        env::var("HOME").ok().as_deref(),
        env::var("USERPROFILE").ok().as_deref(),
    )
}

pub fn config_root_from(
    state_dir: Option<&str>,
    home: Option<&str>,
    user_profile: Option<&str>,
) -> PathBuf {
    if let Some(dir) = state_dir.map(str::trim).filter(|value| !value.is_empty()) {
        return PathBuf::from(dir);
    }
    home.or(user_profile)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|root| PathBuf::from(root).join(".atlink"))
        .unwrap_or_else(|| PathBuf::from(".atlink"))
}

/// 当前进程可执行文件的绝对路径。失败时退回 `atlink`，由调用方再定位。
pub fn current_program_path() -> PathBuf {
    env::current_exe()
        .ok()
        .map(|path| path.canonicalize().unwrap_or(path))
        .unwrap_or_else(|| PathBuf::from("atlink"))
}

pub fn layout_for(config_root: &Path) -> RuntimeLayout {
    let record = read_install_record(config_root);
    let program_path = recorded_program_path(record.as_ref()).unwrap_or_else(current_program_path);
    let service_cwd = recorded_service_cwd(record.as_ref(), config_root);
    RuntimeLayout {
        config_root: config_root.to_path_buf(),
        program_path,
        service_cwd,
    }
}

/// 查询当前正在运行的常驻服务实际使用的可执行文件；旧服务未上报时为 None。
pub fn live_service_program(config_root: &Path) -> Option<PathBuf> {
    let req = ControlRequest::new(ControlOp::Snapshot, ipc_root_string(config_root));
    let resp = ipc_call(config_root, &req).ok()?;
    if !resp.ok {
        return None;
    }
    let raw = resp.result.as_ref()?.get("programPath")?.as_str()?.trim();
    if raw.is_empty() {
        return None;
    }
    let path = PathBuf::from(raw);
    Some(path.canonicalize().unwrap_or(path))
}

fn recorded_program_path(record: Option<&InstallRecord>) -> Option<PathBuf> {
    let record = record?;
    for raw in [&record.launcher_path, &record.program_path] {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    env_program_dir_binary()
}

fn recorded_service_cwd(record: Option<&InstallRecord>, config_root: &Path) -> PathBuf {
    record
        .map(|item| item.service_cwd.trim())
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| config_root.to_path_buf())
}

fn env_program_dir_binary() -> Option<PathBuf> {
    let dir = env::var_os("ATLINK_PROGRAM_DIR")?;
    let dir = PathBuf::from(dir);
    let app_exe = dir
        .join("ATLink.app")
        .join("Contents")
        .join("MacOS")
        .join("ATLink");
    if cfg!(target_os = "macos") && app_exe.is_file() {
        return Some(app_exe);
    }
    for name in ["ATLink", "ATLink.exe", "launcher", "atlink", "atlink.exe"] {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn read_install_record(config_root: &Path) -> Option<InstallRecord> {
    let path = config_root.join("runtime").join(INSTALL_FILE_NAME);
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// 过滤后的子进程环境。PATH 为空时补系统默认路径，不读 shell 初始化脚本。
pub fn allowed_child_env() -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for key in ALLOWED_ENV_KEYS {
        if let Ok(value) = env::var(key)
            && !value.is_empty()
        {
            out.insert((*key).to_string(), value);
        }
    }
    if out.get("PATH").map(String::as_str).unwrap_or("").is_empty() {
        out.insert("PATH".into(), default_system_path());
    }
    out
}

fn default_system_path() -> String {
    if cfg!(windows) {
        env::var("SystemRoot")
            .map(|root| format!("{root}\\System32;{root}"))
            .unwrap_or_else(|_| "C:\\Windows\\System32;C:\\Windows".into())
    } else {
        DEFAULT_UNIX_PATH.into()
    }
}

pub fn locate_service(config_root: &Path) -> ServiceLocate {
    let layout = layout_for(config_root);
    let lock_held = service_lock_held(config_root);
    let ipc_up = ipc_connectable(config_root);
    let installed = ipc_up
        || lock_held
        || config_root.join("service.json").is_file()
        || config_root
            .join("runtime")
            .join(INSTALL_FILE_NAME)
            .is_file()
        || env_program_dir_binary().is_some();
    let program_missing = installed && recorded_program_missing(config_root);
    ServiceLocate {
        installed,
        running: lock_held || ipc_up,
        ipc_up,
        lock_held,
        program_missing,
        layout,
    }
}

fn recorded_program_missing(config_root: &Path) -> bool {
    let Some(record) = read_install_record(config_root) else {
        return false;
    };
    let path = recorded_program_path(Some(&record));
    path.is_some_and(|item| item.is_absolute() && !item.is_file())
}

/// 已有服务锁或可连接 IPC 时拒绝再开账本写者。不接管、不换端口。
pub fn reject_if_writer_conflict(config_root: &Path) -> Result<(), String> {
    if service_lock_held(config_root) || ipc_live(config_root) {
        Err(writer_conflict_message())
    } else {
        Ok(())
    }
}

pub fn writer_conflict_message() -> String {
    "已有常驻服务持有该配置根，拒绝启动第二个账本写者。请使用已安装入口执行 `atlink open`，不要接管。".into()
}

/// 唤起结果。`url` 不含凭据；配对令牌只留给本机打开浏览器。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagementWake {
    pub url: String,
    pairing_token: String,
}

impl ManagementWake {
    pub fn browser_url(&self) -> String {
        // fragment 不进入 HTTP 请求行或 Referer；打开浏览器时会短暂出现在 argv。
        if self.pairing_token.is_empty() {
            self.url.clone()
        } else {
            format!("{}#{}", self.url, self.pairing_token)
        }
    }
}

/// 若已安装服务可唤起，返回不含凭据的管理页 URL。未安装返回 `Ok(None)`。
pub fn try_wake_installed(config_root: &Path) -> Result<Option<ManagementWake>, String> {
    let locate = locate_service(config_root);
    if locate.program_missing {
        return Err(moved_program_message(&locate.layout.program_path));
    }
    if locate.ipc_up {
        return match wake_via_ipc(config_root) {
            Ok(wake) => Ok(Some(wake)),
            Err(_) if locate.lock_held => Err(writer_conflict_message()),
            Err(err) => Err(err),
        };
    }
    if locate.lock_held {
        return Err(writer_conflict_message());
    }
    if locate.installed {
        return Err(
            "已安装常驻服务但当前未在运行。请用已安装入口启动服务，或显式使用仅本次运行。".into(),
        );
    }
    Ok(None)
}

fn moved_program_message(path: &Path) -> String {
    format!(
        "已安装程序不在记录路径 `{}`。请重新定位稳定入口后再打开。",
        path.display()
    )
}

fn wake_via_ipc(config_root: &Path) -> Result<ManagementWake, String> {
    let root = ipc_root_string(config_root);
    let req = ControlRequest::new(ControlOp::Wake, root);
    let resp = ipc_call(config_root, &req)?;
    if !resp.ok {
        return Err(format!(
            "唤起已安装服务失败：{}",
            resp.error.unwrap_or_else(|| "unknown".into())
        ));
    }
    management_wake_from_result(resp.result.as_ref())
}

fn ipc_root_string(config_root: &Path) -> String {
    config_root
        .canonicalize()
        .unwrap_or_else(|_| config_root.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

fn management_wake_from_result(
    result: Option<&serde_json::Value>,
) -> Result<ManagementWake, String> {
    let url = result
        .and_then(|value| value.get("managementUrl"))
        .and_then(|value| value.as_str())
        .unwrap_or("");
    if url.is_empty() || url.contains('?') || url.contains('#') {
        return Err("服务返回的管理页地址无效。".into());
    }
    let pairing_token = result
        .and_then(|value| value.get("pairingToken"))
        .and_then(|value| value.as_str())
        .unwrap_or("")
        .to_string();
    if pairing_token.is_empty() {
        return Err("服务未返回配对令牌。".into());
    }
    Ok(ManagementWake {
        url: url.to_string(),
        pairing_token,
    })
}

#[cfg(unix)]
fn ipc_call(
    config_root: &Path,
    req: &ControlRequest,
) -> Result<crate::control::ControlResponse, String> {
    crate::control::IpcClient::call(config_root, req).map_err(|err| err.to_string())
}

#[cfg(windows)]
fn ipc_call(
    config_root: &Path,
    req: &ControlRequest,
) -> Result<crate::control::ControlResponse, String> {
    crate::control::IpcClient::call(config_root, req).map_err(|err| err.to_string())
}

#[cfg(not(any(unix, windows)))]
fn ipc_call(
    _config_root: &Path,
    _req: &ControlRequest,
) -> Result<crate::control::ControlResponse, String> {
    Err("当前平台的本机 IPC 由后续平台工单实现。".into())
}

pub fn present_management_url(url: &str) {
    present_management_wake(&ManagementWake {
        url: url.to_string(),
        pairing_token: String::new(),
    });
}

pub fn present_management_wake(wake: &ManagementWake) {
    println!("已安装服务正在运行。请在打开的网页里管理。");
    println!("{}", wake.url);
    if env::var("ATLINK_NO_BROWSER").ok().as_deref() == Some("1") {
        return;
    }
    open_management_url(&wake.browser_url());
}

pub fn open_paired_management(config_root: &Path) -> Result<(), String> {
    match try_wake_installed(config_root)? {
        Some(wake) => {
            present_management_wake(&wake);
            Ok(())
        }
        None => Err("没有找到已安装的常驻服务。".into()),
    }
}

fn open_management_url(url: &str) {
    let _ = browser_command(url).spawn();
}

fn browser_command(url: &str) -> Command {
    if cfg!(target_os = "macos") {
        let mut cmd = Command::new("/usr/bin/open");
        cmd.arg(url);
        cmd
    } else if cfg!(windows) {
        let mut cmd = Command::new("cmd");
        cmd.args(["/C", "start", "", url]);
        cmd
    } else {
        let mut cmd = Command::new("/usr/bin/xdg-open");
        cmd.arg(url);
        cmd
    }
}

pub fn run_service_cli(args: &[String], default_root: PathBuf) -> Result<(), String> {
    let (root, rest) = split_state_dir(args, default_root)?;
    let Some(op) = rest.first().map(String::as_str) else {
        return Err(service_usage());
    };
    match op {
        "status" | "locate" => {
            print_service_status(&locate_service(&root));
            crate::platform::print_platform_status_if_isolated(&root);
            Ok(())
        }
        "wake" => wake_service_cli(&root),
        "run" | "worker" | "enable" | "disable" => crate::service::run_cli(args, root),
        "tray" => run_tray_cli(&root),
        "start" | "stop" => run_start_or_stop(args, &rest, root),
        "install" | "restart" | "uninstall" => run_install_family(op, args, &rest, root),
        other => Err(format!(
            "未知 service 子命令 `{other}`。{}",
            service_usage()
        )),
    }
}

fn run_tray_cli(root: &Path) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        crate::platform::run_macos_tray(
            root,
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
    }
    #[cfg(not(target_os = "macos"))]
    {
        crate::platform::windows::run_tray_entry_for(root).map_err(|e| e.to_string())
    }
}

fn run_start_or_stop(args: &[String], rest: &[String], root: PathBuf) -> Result<(), String> {
    if crate::platform::platform_install_present() {
        return crate::platform::run_platform_cli(rest, &root);
    }
    crate::service::run_cli(args, root)
}

fn run_install_family(
    op: &str,
    args: &[String],
    rest: &[String],
    root: PathBuf,
) -> Result<(), String> {
    if op == "restart" && !crate::platform::platform_install_present() {
        return restart_detached_service(args, root);
    }
    crate::platform::run_platform_cli(rest, &root)
}

fn restart_detached_service(args: &[String], root: PathBuf) -> Result<(), String> {
    let mut stop_args = args.to_vec();
    if let Some(first) = stop_args.iter().position(|item| item == "restart") {
        stop_args[first] = "stop".into();
    }
    crate::service::run_cli(&stop_args, root.clone())?;
    let mut start_args = args.to_vec();
    if let Some(first) = start_args.iter().position(|item| item == "restart") {
        start_args[first] = "start".into();
    }
    crate::service::run_cli(&start_args, root)
}

fn wake_service_cli(root: &Path) -> Result<(), String> {
    match try_wake_installed(root)? {
        Some(wake) => {
            present_management_wake(&wake);
            Ok(())
        }
        None => Err("没有找到已安装的常驻服务。可直接运行 `atlink open` 进入仅本次运行。".into()),
    }
}

fn print_service_status(locate: &ServiceLocate) {
    println!(
        "installed              : {}",
        if locate.installed { "yes" } else { "no" }
    );
    println!(
        "running                : {}",
        if locate.running { "yes" } else { "no" }
    );
    println!(
        "ipc                    : {}",
        if locate.ipc_up { "up" } else { "down" }
    );
    println!(
        "lockHeld               : {}",
        if locate.lock_held { "yes" } else { "no" }
    );
    println!(
        "programMissing         : {}",
        if locate.program_missing { "yes" } else { "no" }
    );
    println!(
        "configRoot             : {}",
        locate.layout.config_root.display()
    );
    println!(
        "programPath            : {}",
        locate.layout.program_path.display()
    );
    println!(
        "serviceCwd             : {}",
        locate.layout.service_cwd.display()
    );
}

fn split_state_dir(
    args: &[String],
    default_root: PathBuf,
) -> Result<(PathBuf, Vec<String>), String> {
    let mut root = default_root;
    let mut rest = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--state-dir" {
            i += 1;
            let value = args
                .get(i)
                .ok_or_else(|| "参数 --state-dir 缺少取值".to_string())?;
            root = PathBuf::from(value);
        } else {
            rest.push(args[i].clone());
        }
        i += 1;
    }
    Ok((root, rest))
}

fn service_usage() -> String {
    "用法：atlink service status|locate|wake|run|start|stop|restart|install|uninstall [--state-dir <dir>]"
        .into()
}

pub fn wants_once(args: &[String]) -> Result<bool, String> {
    let mut once = false;
    for arg in args {
        match arg.as_str() {
            "--once" | "--temporary" => once = true,
            other => return Err(format!("未知参数：{other}")),
        }
    }
    Ok(once)
}

#[cfg(not(windows))]
fn ipc_socket_path(config_root: &Path) -> PathBuf {
    config_root.join("runtime").join(SOCKET_FILE_NAME)
}

fn lock_path(config_root: &Path) -> PathBuf {
    config_root.join("runtime").join(LOCK_FILE_NAME)
}

fn ipc_connectable(config_root: &Path) -> bool {
    #[cfg(windows)]
    {
        crate::platform::windows::named_pipe_connectable(config_root)
    }
    #[cfg(not(windows))]
    {
        ipc_socket_path(config_root).exists()
    }
}

fn ipc_live(config_root: &Path) -> bool {
    #[cfg(windows)]
    {
        crate::platform::windows::named_pipe_connectable(config_root)
    }
    #[cfg(not(windows))]
    {
        let path = ipc_socket_path(config_root);
        path.exists() && ipc_accepts(&path)
    }
}

#[cfg(unix)]
fn ipc_accepts(path: &Path) -> bool {
    std::os::unix::net::UnixStream::connect(path).is_ok()
}

fn service_lock_held(config_root: &Path) -> bool {
    let path = lock_path(config_root);
    if !path.is_file() {
        return false;
    }
    probe_lock_held(&path)
}

fn probe_lock_held(path: &Path) -> bool {
    let file = match OpenOptions::new().read(true).write(true).open(path) {
        Ok(file) => file,
        Err(_) => return true,
    };
    match try_exclusive_lock(&file) {
        Ok(()) => {
            let _ = unlock_file(&file);
            false
        }
        Err(()) => true,
    }
}

#[cfg(unix)]
fn try_exclusive_lock(file: &std::fs::File) -> Result<(), ()> {
    use std::os::unix::io::AsRawFd;
    const LOCK_EX: i32 = 2;
    const LOCK_NB: i32 = 4;
    unsafe extern "C" {
        fn flock(fd: i32, operation: i32) -> i32;
    }
    let rc = unsafe { flock(file.as_raw_fd(), LOCK_EX | LOCK_NB) };
    if rc == 0 { Ok(()) } else { Err(()) }
}

#[cfg(unix)]
fn unlock_file(file: &std::fs::File) -> Result<(), ()> {
    use std::os::unix::io::AsRawFd;
    const LOCK_UN: i32 = 8;
    unsafe extern "C" {
        fn flock(fd: i32, operation: i32) -> i32;
    }
    let rc = unsafe { flock(file.as_raw_fd(), LOCK_UN) };
    if rc == 0 { Ok(()) } else { Err(()) }
}

#[cfg(windows)]
fn try_exclusive_lock(file: &std::fs::File) -> Result<(), ()> {
    crate::platform::windows::lock_file_exclusive(file).map_err(|_| ())
}

#[cfg(windows)]
fn unlock_file(file: &std::fs::File) -> Result<(), ()> {
    crate::platform::windows::unlock_file_exclusive(file).map_err(|_| ())
}

#[cfg(not(any(unix, windows)))]
fn try_exclusive_lock(_file: &std::fs::File) -> Result<(), ()> {
    Err(())
}

#[cfg(not(any(unix, windows)))]
fn unlock_file(_file: &std::fs::File) -> Result<(), ()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::contract::ControlOp;
    use crate::control::double::ControlDouble;
    use crate::control::ipc::bind_user_ipc;
    use crate::control::lock::InstanceLock;
    use crate::control::session::new_management_auth;
    use std::fs;
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::Duration;

    fn short_root(tag: &str) -> PathBuf {
        let root = PathBuf::from(format!(
            "/tmp/atw02-{}-{}-{}",
            std::process::id(),
            tag,
            atlink_client::generate_random_hex_id(4).unwrap()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        root
    }

    fn write_install(root: &Path, program: &Path, cwd: &Path) {
        let runtime = root.join("runtime");
        fs::create_dir_all(&runtime).unwrap();
        let body = serde_json::json!({
            "launcherPath": program,
            "programPath": program,
            "serviceCwd": cwd,
        });
        fs::write(runtime.join(INSTALL_FILE_NAME), body.to_string()).unwrap();
    }

    fn spawn_ipc(root: PathBuf) -> (Arc<Mutex<ControlDouble>>, thread::JoinHandle<()>) {
        let double = ControlDouble::start(&root, new_management_auth()).unwrap();
        let server = bind_user_ipc(&root, double.instance_lock()).unwrap();
        let shared = Arc::new(Mutex::new(double));
        let worker = Arc::clone(&shared);
        let handle = thread::spawn(move || {
            for _ in 0..8 {
                let shared = Arc::clone(&worker);
                let _ = server.serve_one(move |req| shared.lock().unwrap().handle(req));
            }
        });
        thread::sleep(Duration::from_millis(30));
        (shared, handle)
    }

    #[test]
    fn config_root_prefers_state_dir_over_home() {
        assert_eq!(
            config_root_from(Some("/tmp/state"), Some("/Users/demo"), None),
            PathBuf::from("/tmp/state")
        );
        assert_eq!(
            config_root_from(None, Some("/Users/demo"), None),
            PathBuf::from("/Users/demo/.atlink")
        );
    }

    #[test]
    fn layout_separates_cwd_program_and_config_root() {
        let root = short_root("layout");
        let cwd = root.join("svc cwd");
        fs::create_dir_all(&cwd).unwrap();
        let program = root.join("bin-atlink");
        fs::write(&program, b"bin").unwrap();
        write_install(&root, &program, &cwd);
        let layout = layout_for(&root);
        assert_eq!(layout.config_root, root);
        assert_eq!(layout.program_path, program);
        assert_eq!(layout.service_cwd, cwd);
        assert_ne!(layout.service_cwd, env::current_dir().unwrap());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn allowed_env_fills_path_without_shell_init() {
        let env_map = allowed_child_env();
        let path = env_map.get("PATH").cloned().unwrap_or_default();
        assert!(!path.is_empty());
        assert!(!env_map.contains_key("ATLINK_AGENT_TOKEN"));
        assert!(!path.contains(".zshrc"));
    }

    #[test]
    fn locate_uninstalled_empty_root_is_temporary() {
        let root = short_root("empty");
        let locate = locate_service(&root);
        assert!(!locate.installed);
        assert!(!locate.running);
        assert!(try_wake_installed(&root).unwrap().is_none());
        reject_if_writer_conflict(&root).unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn wake_installed_service_success_path() {
        let root = short_root("wake");
        let (_dbl, _handle) = spawn_ipc(root.clone());
        let wake = try_wake_installed(&root).unwrap().expect("wake url");
        assert_eq!(wake.url, "http://127.0.0.1:9527/");
        assert!(!wake.url.contains('?'));
        assert!(!wake.url.contains('#'));
        assert!(wake.browser_url().contains('#'));
        let locate = locate_service(&root);
        assert!(locate.installed && locate.running && locate.ipc_up);
        let req = ControlRequest::new(ControlOp::Hello, ipc_root_string(&root));
        assert!(ipc_call(&root, &req).unwrap().ok);
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn writer_conflict_when_lock_held() {
        let root = short_root("lock");
        let _lock = InstanceLock::acquire(&root).unwrap();
        let err = reject_if_writer_conflict(&root).unwrap_err();
        assert!(err.contains("第二个账本写者"));
        let wake_err = try_wake_installed(&root).unwrap_err();
        assert!(wake_err.contains("拒绝") || wake_err.contains("未在运行"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn chinese_space_config_root_locates() {
        let root = PathBuf::from(format!("/tmp/atw02-中 文-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("service.json"), b"{}").unwrap();
        let locate = locate_service(&root);
        assert!(locate.installed);
        assert_eq!(locate.layout.config_root, root);
        let err = try_wake_installed(&root).unwrap_err();
        assert!(err.contains("未在运行"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn moved_binary_reports_repair() {
        let root = short_root("moved");
        let missing = root.join("gone").join("atlink");
        write_install(&root, &missing, &root);
        let locate = locate_service(&root);
        assert!(locate.installed);
        assert!(locate.program_missing);
        let err = try_wake_installed(&root).unwrap_err();
        assert!(err.contains("重新定位"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn once_flag_is_parsed_and_unknown_open_arg_fails() {
        assert!(wants_once(&["--once".into()]).unwrap());
        assert!(wants_once(&["--temporary".into()]).unwrap());
        assert!(!wants_once(&[]).unwrap());
        assert!(wants_once(&["--now".into()]).is_err());
    }
}
