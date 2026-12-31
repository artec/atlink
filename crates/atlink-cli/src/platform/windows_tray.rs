//! Windows 系统通知区托盘、右键菜单、原生弹窗与「登录时启动」开关实现。
//!
//! 关键工程细节（借鉴 CLAT Windows 实机经验）：
//! - 使用隐藏顶层窗口（`hWndParent = 0`，而非 `HWND_MESSAGE`）才能收到 `TaskbarCreated` 与 `WM_SETTINGCHANGE`。
//! - 托盘图标直接从官方多分辨率 `favicon.ico` 按系统 `SM_CXSMICON` DPI 加载（深紫底 + 浅紫 `@`，深浅任务栏均满足 WCAG >= 3.0 对比度），失败时按真实注册表 `SystemUsesLightTheme` 回退绘制高对比度图标。
//! - 同时处理 `WM_RBUTTONUP` 与 `WM_CONTEXTMENU`（300ms 防重触发），弹菜单前 `SetForegroundWindow`、结束后 `PostMessageW(WM_NULL)` 防菜单卡死。
//! - IPC / 检查更新 / `MessageBoxW` 全部放在后台线程执行，不卡死 Win32 消息循环。
//! - 单实例托盘：启动前关闭旧 `ATLinkTray` 窗口；后台检测服务退出后自动移除图标并退出，不留幽灵图标。
//! - 登录时启动（借鉴 cc-switch / auto-launch 实践）：优先写入当前用户注册表 `HKCU\...\Run\ATLink`（`RegCreateKeyExW` 兼容新用户，启动命令走 `service start --background` 立即脱离控制台并在无窗常驻后退出），同步读取并清理 Windows 10/11 任务管理器 `Explorer\StartupApproved\Run\ATLink`；若注册表受限再回退 `schtasks`。

use super::{InstallSpec, Result, TrayTheme, validate_install_spec};
use serde_json::Value;

pub const FAVICON_ICO: &[u8] = include_bytes!("../../assets/favicon.ico");
pub const RUN_REGISTRY_SUBKEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
pub const STARTUP_APPROVED_RUN_SUBKEY: &str =
    "Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\StartupApproved\\Run";
pub const PERSONALIZE_SUBKEY: &str =
    "Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize";

pub const MENU_ID_OPEN: u16 = 1001;
pub const MENU_ID_PAUSE: u16 = 1002;
pub const MENU_ID_RESUME: u16 = 1003;
pub const MENU_ID_UPDATE: u16 = 1004;
pub const MENU_ID_LOGIN_START: u16 = 1005;
pub const MENU_ID_QUIT: u16 = 1006;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TraySnapshot {
    pub pending_notice: String,
    pub paused: bool,
    pub online_count: usize,
    pub enabled_count: usize,
    pub update_available_version: Option<String>,
}

const PHASE_CHECKING_SUFFIX: &str = " · 正在检查更新…";
const PHASE_APPLYING_SUFFIX: &str = " · 正在准备更新…";

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateUiPhase {
    Idle = 0,
    Checking = 1,
    Applying = 2,
}

impl UpdateUiPhase {
    pub fn from_u8(raw: u8) -> Self {
        match raw {
            1 => Self::Checking,
            2 => Self::Applying,
            _ => Self::Idle,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayMenuView {
    pub status_line: String,
    pub tooltip: String,
    pub can_pause: bool,
    pub can_resume: bool,
    pub login_start: bool,
    pub update_menu_title: String,
    pub update_menu_enabled: bool,
}

pub fn strip_update_phase_suffix(tooltip: &str) -> &str {
    tooltip
        .strip_suffix(PHASE_CHECKING_SUFFIX)
        .or_else(|| tooltip.strip_suffix(PHASE_APPLYING_SUFFIX))
        .unwrap_or(tooltip)
}

pub fn apply_update_phase_view(view: &mut TrayMenuView, phase: UpdateUiPhase) {
    let base = strip_update_phase_suffix(&view.tooltip).to_owned();
    match phase {
        UpdateUiPhase::Idle => view.tooltip = base,
        UpdateUiPhase::Checking => {
            view.update_menu_title = "正在检查更新…".into();
            view.update_menu_enabled = false;
            view.tooltip = format!("{base}{PHASE_CHECKING_SUFFIX}");
        }
        UpdateUiPhase::Applying => {
            view.update_menu_title = "正在准备更新…".into();
            view.update_menu_enabled = false;
            view.tooltip = format!("{base}{PHASE_APPLYING_SUFFIX}");
        }
    }
}

/// 从标准 `.ico` 字节流挑选最贴近 `desired_px`（如 `SM_CXSMICON`）的图标帧，返回 `(w, h, frame_bytes)`。
pub fn parse_ico_frame(ico: &[u8], desired_px: u32) -> Option<(u32, u32, &[u8])> {
    if ico.len() < 6 {
        return None;
    }
    let reserved = u16::from_le_bytes([ico[0], ico[1]]);
    let ico_type = u16::from_le_bytes([ico[2], ico[3]]);
    let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
    if reserved != 0 || ico_type != 1 || count == 0 || ico.len() < 6 + count * 16 {
        return None;
    }
    let mut best: Option<(u32, u32, &[u8])> = None;
    let mut best_score = (u8::MAX, u32::MAX);
    for idx in 0..count {
        let base = 6 + idx * 16;
        let w = match ico[base] {
            0 => 256,
            v => u32::from(v),
        };
        let h = match ico[base + 1] {
            0 => 256,
            v => u32::from(v),
        };
        let size =
            u32::from_le_bytes([ico[base + 8], ico[base + 9], ico[base + 10], ico[base + 11]])
                as usize;
        let offset = u32::from_le_bytes([
            ico[base + 12],
            ico[base + 13],
            ico[base + 14],
            ico[base + 15],
        ]) as usize;
        let Some(end) = offset.checked_add(size) else {
            continue;
        };
        if size == 0 || end > ico.len() {
            continue;
        }
        // 优先精确匹配，其次选不小于目标尺寸的最小帧，最后退回最大可用帧。
        let score = if w == desired_px {
            (0, 0)
        } else if w > desired_px {
            (1, w - desired_px)
        } else {
            (2, desired_px - w)
        };
        if score < best_score {
            best_score = score;
            best = Some((w, h, &ico[offset..end]));
        }
    }
    best
}

/// 将 UTF-8 计划任务 XML 转为 `schtasks /Create /XML` 要求的 UTF-16LE（带 BOM 且修正声明为 `encoding="UTF-16"`）。
pub fn task_xml_utf16_bytes(utf8_xml: &str) -> Vec<u8> {
    let normalized = utf8_xml.replacen("encoding=\"UTF-8\"", "encoding=\"UTF-16\"", 1);
    let mut bytes = Vec::with_capacity(2 + normalized.len() * 2);
    bytes.extend_from_slice(&[0xFF, 0xFE]);
    for unit in normalized.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes
}

/// 剥离 Windows `canonicalize()` 产出的 `\\?\` / `\\?\UNC\` 逐字路径前缀，
/// 避免写入注册表 `Run`、计划任务 XML 或 `install.json` 后与 Windows 外壳不兼容。
pub fn strip_windows_verbatim_prefix(path: &str) -> String {
    if let Some(rest) = path.strip_prefix(r"\\?\") {
        if rest.len() >= 4 && rest[..4].eq_ignore_ascii_case(r"UNC\") {
            return format!(r"\\{}", &rest[4..]);
        }
        return rest.to_string();
    }
    path.to_string()
}

/// 解析 Windows 10/11 任务管理器 `Explorer\StartupApproved\Run` 二进制标记：
/// 缺失或首字节为偶数（如 `0x02`）表示允许自启，首字节为奇数（如 `0x03`/`0x01`）表示已被用户禁用。
pub fn startup_approved_is_enabled(bytes: Option<&[u8]>) -> bool {
    match bytes {
        None | Some([]) => true,
        Some([first, ..]) => first % 2 == 0,
    }
}

/// 按 Windows `CommandLineToArgvW` 规则始终用双引号包裹路径，兼容空格与尾部反斜杠。
fn quote_windows_always(value: &str) -> String {
    let trimmed = if value.len() > 3 && value.ends_with('\\') {
        value.trim_end_matches('\\')
    } else {
        value
    };
    let mut out = String::with_capacity(trimmed.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in trimmed.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                for _ in 0..backslashes * 2 + 1 {
                    out.push('\\');
                }
                out.push('"');
                backslashes = 0;
            }
            _ => {
                for _ in 0..backslashes {
                    out.push('\\');
                }
                backslashes = 0;
                out.push(ch);
            }
        }
    }
    for _ in 0..backslashes * 2 {
        out.push('\\');
    }
    out.push('"');
    out
}

/// 生成 `HKCU\...\Run\ATLink` 自启命令行：走 `service start --background` 快速拉起无窗常驻服务并退出。
pub fn run_registry_command(spec: &InstallSpec) -> Result<String> {
    let normalized = InstallSpec {
        launcher_path: strip_windows_verbatim_prefix(&spec.launcher_path),
        config_root: strip_windows_verbatim_prefix(&spec.config_root),
        login_start: spec.login_start,
    };
    validate_install_spec(&normalized)?;
    Ok(format!(
        "{} service start --background --state-dir {}",
        quote_windows_always(&normalized.launcher_path),
        quote_windows_always(&normalized.config_root)
    ))
}

pub fn parse_tray_snapshot(result: Option<&Value>) -> Option<TraySnapshot> {
    let value = result?;
    let paused = value
        .get("paused")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut enabled_count = 0usize;
    let mut online_count = 0usize;
    if let Some(items) = value.get("instances").and_then(Value::as_array) {
        for item in items {
            if item.get("enabled").and_then(Value::as_bool) != Some(false) {
                enabled_count += 1;
            }
            if item.get("online").and_then(Value::as_bool) == Some(true) {
                online_count += 1;
            }
        }
    }
    if online_count == 0 && !paused && value.get("online").and_then(Value::as_bool) == Some(true) {
        online_count = 1;
        enabled_count = enabled_count.max(1);
    }
    let update_available_version = value
        .get("updateCheck")
        .filter(|item| item.get("available").and_then(Value::as_bool) == Some(true))
        .and_then(|item| item.get("version").and_then(Value::as_str))
        .map(str::trim)
        .filter(|ver| !ver.is_empty())
        .map(str::to_string);
    Some(TraySnapshot {
        pending_notice: value["pendingNotice"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
        paused,
        online_count,
        enabled_count,
        update_available_version,
    })
}

pub fn build_tray_menu_view(snapshot: Option<&TraySnapshot>, login_start: bool) -> TrayMenuView {
    let brand = concat!("ATLink v", env!("CARGO_PKG_VERSION"));
    let Some(snap) = snapshot else {
        let offline = format!("{brand} · 服务未连接");
        return TrayMenuView {
            status_line: offline.clone(),
            tooltip: offline,
            can_pause: false,
            can_resume: false,
            login_start,
            update_menu_title: "检查更新".into(),
            update_menu_enabled: true,
        };
    };
    let brand = if snap.pending_notice.is_empty() {
        brand.to_owned()
    } else {
        format!("{brand} · {}", snap.pending_notice)
    };
    let (update_menu_title, update_suffix) = match snap.update_available_version.as_deref() {
        Some(ver) => (format!("发现新版本 v{ver}…"), format!(" · 有新版本 v{ver}")),
        None => ("检查更新".into(), String::new()),
    };
    let (status_line, tip_base, can_pause, can_resume) = if snap.paused {
        (
            format!("{brand} · 已暂停（不接新任务）"),
            format!("{brand} · 已暂停"),
            false,
            true,
        )
    } else if snap.online_count > 0 {
        let text = format!("{brand} · 运行中（{} 个助手在线）", snap.online_count);
        (text.clone(), text, true, false)
    } else if snap.enabled_count > 0 {
        let text = format!("{brand} · 运行中（{} 个助手已启用）", snap.enabled_count);
        (text.clone(), text, true, false)
    } else {
        (
            format!("{brand} · 运行中（尚未启用助手）"),
            format!("{brand} · 运行中"),
            true,
            false,
        )
    };
    TrayMenuView {
        status_line,
        tooltip: format!("{tip_base}{update_suffix}"),
        can_pause,
        can_resume,
        login_start,
        update_menu_title,
        update_menu_enabled: true,
    }
}

pub fn format_update_alert(
    available: bool,
    version: Option<&str>,
    reason: &str,
    notes: &str,
) -> String {
    let current = env!("CARGO_PKG_VERSION");
    if available {
        let target = version.unwrap_or("新版本");
        let detail = if notes.trim().is_empty() {
            String::new()
        } else {
            format!("\r\n\r\n更新内容：{}", notes.trim())
        };
        return format!(
            "发现可用版本 {target}（当前 {current}）。点击「是」后将在后台完成签名与哈希校验、等待助手空闲并自动切换到新版本。{detail}"
        );
    }
    match reason {
        "up-to-date" | "not-newer" => format!("当前已是最新版本（{current}）。"),
        "no-manifest" => format!("当前版本为 {current}。更新源尚未发布清单，请稍后重试。"),
        "empty-trust-root" => {
            format!("当前版本为 {current}。正式更新公钥尚未就绪，暂不可在线升级。")
        }
        "network-interrupt" | "download-failed" => {
            format!("当前版本为 {current}。连接更新源失败，请检查网络后重试。")
        }
        "test-trust-root-rejected" | "unknown-key" | "bad-signature" => {
            format!("当前版本为 {current}。更新清单签名校验未通过，已拒绝安装。")
        }
        _ if !notes.trim().is_empty() => format!("当前版本为 {current}。{}", notes.trim()),
        _ => format!("当前版本为 {current}，暂无可安装的更新。"),
    }
}

pub fn encode_tooltip_128(text: &str) -> [u16; 128] {
    let mut buf = [0u16; 128];
    for (idx, unit) in text.encode_utf16().take(127).enumerate() {
        buf[idx] = unit;
    }
    buf
}

pub fn theme_from_registry_dword(value: Option<u32>) -> TrayTheme {
    match value {
        Some(1) => TrayTheme::LightTaskbar,
        _ => TrayTheme::DarkTaskbar,
    }
}

#[cfg(windows)]
pub mod win32 {
    use super::super::{ControlError, TASK_NAME, scheduled_task_xml};
    use super::*;
    use crate::control::canonical_config_root;
    use crate::control::contract::{ControlOp, ControlRequest};
    use crate::control::ipc::IpcClient;
    use crate::platform::windows::{TrayIconSlot, raster_tray_icon, runtime};
    use serde_json::json;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::{Duration, Instant};
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows_sys::Win32::Graphics::Gdi::{CreateBitmap, DeleteObject};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_BINARY, REG_DWORD,
        REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey, RegCreateKeyExW, RegDeleteValueW,
        RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
    };
    use windows_sys::Win32::UI::Shell::{
        NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
        Shell_NotifyIconW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CS_HREDRAW, CS_VREDRAW, CreateIconFromResourceEx, CreateIconIndirect,
        CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyMenu, DestroyWindow,
        DispatchMessageW, FindWindowW, GWLP_USERDATA, GetCursorPos, GetMessageW, GetSystemMetrics,
        GetWindowLongPtrW, HICON, ICONINFO, IDYES, LR_DEFAULTCOLOR, MB_ICONINFORMATION,
        MB_ICONWARNING, MB_OK, MB_SETFOREGROUND, MB_YESNO, MF_CHECKED, MF_DISABLED, MF_GRAYED,
        MF_SEPARATOR, MF_STRING, MF_UNCHECKED, MSG, MessageBoxW, PostMessageW, PostQuitMessage,
        RegisterClassW, RegisterWindowMessageW, SM_CXSMICON, SetForegroundWindow,
        SetWindowLongPtrW, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenu,
        TranslateMessage, WM_APP, WM_CLOSE, WM_CONTEXTMENU, WM_DESTROY, WM_LBUTTONDBLCLK,
        WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP, WM_SETTINGCHANGE, WNDCLASSW, WS_OVERLAPPED,
    };

    const TRAY_CLASS: &str = "ATLinkTray";
    const TRAY_UID: u32 = 1;
    const TRAY_CALLBACK: u32 = WM_APP + 16;
    const WM_SYNC_TRAY: u32 = WM_APP + 17;
    const RIGHT_CLICK_DEDUPE: Duration = Duration::from_millis(300);

    struct TrayContext {
        config_root: PathBuf,
        stop_flag: Arc<AtomicBool>,
        update_phase: Arc<AtomicU8>,
        view: Arc<Mutex<TrayMenuView>>,
        hwnd: HWND,
        icon: HICON,
        slot: TrayIconSlot,
        taskbar_created: u32,
        last_right_click: Option<Instant>,
        last_notice: String,
    }

    pub fn detect_taskbar_theme() -> TrayTheme {
        theme_from_registry_dword(read_hkcu_dword(PERSONALIZE_SUBKEY, "SystemUsesLightTheme"))
    }

    pub fn is_login_start_enabled(config_root: &Path) -> bool {
        if has_run_registry_entry() {
            return startup_approved_is_enabled(read_startup_approved_bytes().as_deref());
        }
        let xml_path = config_root
            .join("runtime")
            .join(super::super::TASK_XML_FILE_NAME);
        std::fs::read_to_string(xml_path)
            .map(|text| text.contains("<Enabled>true</Enabled>"))
            .unwrap_or(false)
    }

    pub fn set_login_start(config_root: &Path, enable: bool) -> Result<bool> {
        let xml_path = config_root
            .join("runtime")
            .join(super::super::TASK_XML_FILE_NAME);
        if !enable {
            let _ = delete_run_registry_entry();
            let _ = delete_startup_approved_entry();
            let _ = run_schtasks_hidden(&["/Delete", "/TN", TASK_NAME, "/F"]);
            let _ = std::fs::remove_file(&xml_path);
            return Ok(false);
        }
        let launcher = crate::runtime::layout_for(config_root).program_path;
        let abs_root = config_root
            .canonicalize()
            .unwrap_or_else(|_| config_root.to_path_buf());
        let abs_launcher = launcher.canonicalize().unwrap_or(launcher);
        let spec = InstallSpec {
            launcher_path: strip_windows_verbatim_prefix(&abs_launcher.to_string_lossy()),
            config_root: strip_windows_verbatim_prefix(&abs_root.to_string_lossy()),
            login_start: true,
        };
        validate_install_spec(&spec)?;
        let cmd = run_registry_command(&spec)?;
        if write_run_registry_entry(&cmd).is_ok() {
            let _ = delete_startup_approved_entry();
            let _ = run_schtasks_hidden(&["/Delete", "/TN", TASK_NAME, "/F"]);
            let _ = std::fs::remove_file(&xml_path);
            return Ok(true);
        }
        // 注册表 Run 项受限时自动回退到当前用户计划任务。
        register_schtasks_fallback(config_root, &spec, &xml_path)?;
        Ok(true)
    }

    fn register_schtasks_fallback(
        config_root: &Path,
        spec: &InstallSpec,
        xml_path: &Path,
    ) -> Result<()> {
        let xml = scheduled_task_xml(spec)?;
        if let Some(parent) = xml_path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| ControlError::new("login_start", e.to_string()))?;
        }
        let tmp_xml = config_root.join("runtime").join("atlink-task-utf16.xml");
        std::fs::write(&tmp_xml, task_xml_utf16_bytes(&xml))
            .map_err(|e| ControlError::new("login_start", e.to_string()))?;
        let task_res = run_schtasks_hidden(&[
            "/Create",
            "/TN",
            TASK_NAME,
            "/XML",
            &tmp_xml.to_string_lossy(),
            "/F",
        ]);
        let _ = std::fs::remove_file(&tmp_xml);
        task_res?;
        let _ = std::fs::write(xml_path, xml.as_bytes());
        Ok(())
    }

    pub fn run_tray_loop_for(config_root: &Path) -> Result<()> {
        close_existing_tray_window();
        let initial_snap = fetch_tray_snapshot(config_root);
        let initial_login = is_login_start_enabled(config_root);
        let initial_view = build_tray_menu_view(initial_snap.as_ref(), initial_login);
        let stop_flag = Arc::new(AtomicBool::new(false));
        let update_phase = Arc::new(AtomicU8::new(UpdateUiPhase::Idle as u8));
        let view = Arc::new(Mutex::new(initial_view));
        let mut ctx = Box::new(TrayContext {
            config_root: config_root.to_path_buf(),
            stop_flag: Arc::clone(&stop_flag),
            update_phase: Arc::clone(&update_phase),
            view: Arc::clone(&view),
            hwnd: 0,
            icon: 0,
            slot: TrayIconSlot::new(),
            taskbar_created: 0,
            last_right_click: None,
            last_notice: String::new(),
        });
        create_tray_window(&mut ctx)?;
        add_tray_icon(&mut ctx)?;
        spawn_watcher(
            ctx.hwnd,
            config_root.to_path_buf(),
            Arc::clone(&stop_flag),
            Arc::clone(&update_phase),
            Arc::clone(&view),
        );
        message_loop();
        stop_flag.store(true, Ordering::Release);
        remove_tray_icon(&mut ctx);
        unsafe {
            if ctx.icon != 0 {
                DestroyIcon(ctx.icon);
            }
            if ctx.hwnd != 0 {
                DestroyWindow(ctx.hwnd);
            }
        }
        Ok(())
    }

    fn close_existing_tray_window() {
        let class = runtime::wide(TRAY_CLASS);
        let existing = unsafe { FindWindowW(class.as_ptr(), std::ptr::null()) };
        if existing != 0 {
            unsafe {
                PostMessageW(existing, WM_CLOSE, 0, 0);
            }
            thread::sleep(Duration::from_millis(80));
        }
    }

    fn create_tray_window(ctx: &mut TrayContext) -> Result<()> {
        let class = runtime::wide(TRAY_CLASS);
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
        // 使用隐藏顶层窗口（hWndParent = 0）而非 HWND_MESSAGE，确保接收 TaskbarCreated 与 WM_SETTINGCHANGE。
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                class.as_ptr(),
                title.as_ptr(),
                WS_OVERLAPPED,
                0,
                0,
                0,
                0,
                0,
                0,
                hinstance,
                std::ptr::null(),
            )
        };
        if hwnd == 0 {
            return Err(ControlError::new("tray_window", "无法创建通知区消息窗口"));
        }
        ctx.hwnd = hwnd;
        ctx.taskbar_created =
            unsafe { RegisterWindowMessageW(runtime::wide("TaskbarCreated").as_ptr()) };
        unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, ctx as *mut TrayContext as isize) };
        Ok(())
    }

    fn load_tray_icon() -> Result<HICON> {
        let desired = unsafe { GetSystemMetrics(SM_CXSMICON) }.max(16) as u32;
        if let Some((_, _, frame)) = parse_ico_frame(FAVICON_ICO, desired) {
            let icon = unsafe {
                CreateIconFromResourceEx(
                    frame.as_ptr(),
                    frame.len() as u32,
                    1,
                    0x0003_0000,
                    desired as i32,
                    desired as i32,
                    LR_DEFAULTCOLOR,
                )
            };
            if icon != 0 {
                return Ok(icon);
            }
        }
        create_fallback_icon(detect_taskbar_theme(), desired)
    }

    fn create_fallback_icon(theme: TrayTheme, desired: u32) -> Result<HICON> {
        let size = desired.clamp(16, 64) as i32;
        let mut pixels = raster_tray_icon(size as u32, theme);
        for chunk in pixels.as_chunks_mut::<4>().0 {
            chunk.swap(0, 2);
        }
        let color = unsafe { CreateBitmap(size, size, 1, 32, pixels.as_ptr().cast()) };
        let mask = unsafe { CreateBitmap(size, size, 1, 1, std::ptr::null()) };
        if color == 0 || mask == 0 {
            return Err(ControlError::new("tray_icon", "无法创建通知区图标位图"));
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
            Err(ControlError::new("tray_icon", "无法创建通知区图标"))
        } else {
            Ok(icon)
        }
    }

    fn add_tray_icon(ctx: &mut TrayContext) -> Result<()> {
        if ctx.slot.visible_count() == 1 {
            return Ok(());
        }
        if ctx.icon == 0 {
            ctx.icon = load_tray_icon()?;
        }
        let tip = ctx.view.lock().expect("view").tooltip.clone();
        let data = notify_data(ctx.hwnd, ctx.icon, &tip);
        if unsafe { Shell_NotifyIconW(NIM_ADD, &data) } == 0 {
            return Err(ControlError::new("tray_icon", "无法添加通知区图标"));
        }
        ctx.slot.add();
        Ok(())
    }

    fn modify_tray_icon(ctx: &mut TrayContext) {
        if ctx.slot.visible_count() == 0 || ctx.icon == 0 {
            return;
        }
        let tip = ctx.view.lock().expect("view").tooltip.clone();
        let mut data = notify_data(ctx.hwnd, ctx.icon, &tip);
        let notice = tip
            .split(" · ")
            .find(|part| part.contains("待批") || part.contains("待审批"))
            .unwrap_or_default();
        if !notice.is_empty() && ctx.last_notice != notice {
            data.uFlags |= NIF_INFO;
            let mut info = [0u16; 256];
            for (slot, ch) in info.iter_mut().take(255).zip(notice.encode_utf16()) {
                *slot = ch
            }
            data.szInfo = info;
            let mut title = [0u16; 64];
            for (slot, ch) in title.iter_mut().zip("ATLink".encode_utf16()) {
                *slot = ch
            }
            data.szInfoTitle = title;
        }
        ctx.last_notice = notice.into();
        unsafe {
            Shell_NotifyIconW(NIM_MODIFY, &data);
        }
    }

    fn remove_tray_icon(ctx: &mut TrayContext) {
        if ctx.slot.visible_count() == 0 {
            return;
        }
        let data = notify_data(ctx.hwnd, ctx.icon, "ATLink");
        unsafe {
            Shell_NotifyIconW(NIM_DELETE, &data);
        }
        ctx.slot.remove();
    }

    fn notify_data(hwnd: HWND, icon: HICON, tip: &str) -> NOTIFYICONDATAW {
        let mut data: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
        data.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        data.hWnd = hwnd;
        data.uID = TRAY_UID;
        data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        data.uCallbackMessage = TRAY_CALLBACK;
        data.hIcon = icon;
        data.szTip = encode_tooltip_128(tip);
        data
    }

    fn append_status(menu: isize, status: &str) {
        if status.contains("待批") || status.contains("待审批") {
            append_text(menu, MF_STRING, MENU_ID_OPEN, status);
        } else {
            append_text(menu, MF_STRING | MF_GRAYED | MF_DISABLED, 0, status);
        }
    }

    fn show_context_menu(ctx: &mut TrayContext) {
        if ctx
            .last_right_click
            .is_some_and(|at| at.elapsed() < RIGHT_CLICK_DEDUPE)
        {
            return;
        }
        ctx.last_right_click = Some(Instant::now());
        let view = ctx.view.lock().expect("view").clone();
        let menu = unsafe { CreatePopupMenu() };
        if menu == 0 {
            return;
        }
        append_status(menu, &view.status_line);
        append_sep(menu);
        append_text(menu, MF_STRING, MENU_ID_OPEN, "打开管理界面");
        append_sep(menu);
        append_text(
            menu,
            MF_STRING
                | if view.can_pause {
                    0
                } else {
                    MF_GRAYED | MF_DISABLED
                },
            MENU_ID_PAUSE,
            "暂停全部",
        );
        append_text(
            menu,
            MF_STRING
                | if view.can_resume {
                    0
                } else {
                    MF_GRAYED | MF_DISABLED
                },
            MENU_ID_RESUME,
            "恢复",
        );
        append_sep(menu);
        append_text(
            menu,
            MF_STRING
                | if view.update_menu_enabled {
                    0
                } else {
                    MF_GRAYED | MF_DISABLED
                },
            MENU_ID_UPDATE,
            &view.update_menu_title,
        );
        append_text(
            menu,
            MF_STRING
                | if view.login_start {
                    MF_CHECKED
                } else {
                    MF_UNCHECKED
                },
            MENU_ID_LOGIN_START,
            "登录时启动",
        );
        append_sep(menu);
        append_text(menu, MF_STRING, MENU_ID_QUIT, "退出 ATLink");

        let mut pt = POINT { x: 0, y: 0 };
        unsafe {
            GetCursorPos(&mut pt);
            // 标准 Win32 托盘菜单写法：弹前抢焦、弹后投递 WM_NULL，防止点外部菜单不消失。
            SetForegroundWindow(ctx.hwnd);
            let cmd = TrackPopupMenu(
                menu,
                TPM_RIGHTBUTTON | TPM_NONOTIFY | TPM_RETURNCMD,
                pt.x,
                pt.y,
                0,
                ctx.hwnd,
                std::ptr::null(),
            );
            PostMessageW(ctx.hwnd, WM_NULL, 0, 0);
            DestroyMenu(menu);
            if cmd > 0 {
                dispatch_menu_command(ctx, cmd as u16);
            }
        }
    }

    fn append_text(menu: isize, flags: u32, id: u16, label: &str) {
        let wide = runtime::wide(label);
        unsafe {
            AppendMenuW(menu, flags, id as usize, wide.as_ptr());
        }
    }

    fn append_sep(menu: isize) {
        unsafe {
            AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
        }
    }

    fn dispatch_menu_command(ctx: &TrayContext, cmd: u16) {
        let root = ctx.config_root.clone();
        let view = Arc::clone(&ctx.view);
        let phase = Arc::clone(&ctx.update_phase);
        let hwnd = ctx.hwnd;
        match cmd {
            MENU_ID_OPEN => {
                thread::spawn(move || {
                    let _ = open_management_ui(&root);
                });
            }
            MENU_ID_PAUSE => {
                thread::spawn(move || {
                    if let Err(err) =
                        send_control_write(&root, ControlOp::Pause, "tray-pause", Value::Null)
                    {
                        show_message("暂停失败", &err, MB_OK | MB_ICONWARNING);
                    }
                    refresh_shared_view(hwnd, &root, &view, &phase);
                });
            }
            MENU_ID_RESUME => {
                thread::spawn(move || {
                    if let Err(err) =
                        send_control_write(&root, ControlOp::Start, "tray-resume", Value::Null)
                    {
                        show_message("恢复失败", &err, MB_OK | MB_ICONWARNING);
                    }
                    refresh_shared_view(hwnd, &root, &view, &phase);
                });
            }
            MENU_ID_UPDATE => {
                if phase
                    .compare_exchange(
                        UpdateUiPhase::Idle as u8,
                        UpdateUiPhase::Checking as u8,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    )
                    .is_err()
                {
                    return;
                }
                // 立即刷新菜单项与通知区 tooltip，让用户第一时间看到正在检查。
                set_phase_view(hwnd, &view, UpdateUiPhase::Checking);
                thread::spawn(move || {
                    handle_update_click(hwnd, &root, &view, &phase);
                });
            }
            MENU_ID_LOGIN_START => {
                thread::spawn(move || {
                    let next = !is_login_start_enabled(&root);
                    if let Err(err) = set_login_start(&root, next) {
                        show_message("登录时启动设置失败", &err.message, MB_OK | MB_ICONWARNING);
                    }
                    refresh_shared_view(hwnd, &root, &view, &phase);
                });
            }
            MENU_ID_QUIT => {
                let stop = Arc::clone(&ctx.stop_flag);
                stop.store(true, Ordering::Release);
                thread::spawn(move || {
                    let _ = send_control_write(&root, ControlOp::Quit, "tray-quit", Value::Null);
                    unsafe {
                        PostMessageW(hwnd, WM_CLOSE, 0, 0);
                    }
                });
            }
            _ => {}
        }
    }

    fn set_phase_view(hwnd: HWND, view: &Arc<Mutex<TrayMenuView>>, phase: UpdateUiPhase) {
        {
            let mut guard = view.lock().expect("view");
            apply_update_phase_view(&mut guard, phase);
        }
        unsafe {
            PostMessageW(hwnd, WM_SYNC_TRAY, 0, 0);
        }
    }

    fn handle_update_click(
        hwnd: HWND,
        root: &Path,
        view: &Arc<Mutex<TrayMenuView>>,
        phase: &Arc<AtomicU8>,
    ) {
        let (available, version, reason, notes) = match send_control_write(
            root,
            ControlOp::Update,
            "tray-update",
            json!({ "action": "check" }),
        ) {
            Ok(Some(res)) => (
                res.get("available")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                res.get("version")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                res.get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_string(),
                res.get("notes")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            ),
            _ => {
                let out = crate::update::check_update(&crate::update::UpdateRequest::production(
                    root.to_path_buf(),
                ));
                (out.available, out.version, out.reason, out.notes)
            }
        };
        let message = format_update_alert(available, version.as_deref(), &reason, &notes);
        if !available {
            phase.store(UpdateUiPhase::Idle as u8, Ordering::Release);
            refresh_shared_view(hwnd, root, view, phase);
            show_message("检查更新", &message, MB_OK | MB_ICONINFORMATION);
            return;
        }
        let title = format!("发现新版本 {}", version.as_deref().unwrap_or("新版本"));
        if show_message(&title, &message, MB_YESNO | MB_ICONINFORMATION) == IDYES {
            phase.store(UpdateUiPhase::Applying as u8, Ordering::Release);
            set_phase_view(hwnd, view, UpdateUiPhase::Applying);
            let apply_res = send_control_write(
                root,
                ControlOp::Update,
                "tray-update-apply",
                json!({ "action": "apply", "skipPrecheck": true }),
            );
            phase.store(UpdateUiPhase::Idle as u8, Ordering::Release);
            refresh_shared_view(hwnd, root, view, phase);
            match apply_res {
                Ok(_) => {
                    show_message(
                        "正在更新 ATLink",
                        "已开始在后台下载并校验签名，待助手空闲后将自动切换到新版本。",
                        MB_OK | MB_ICONINFORMATION,
                    );
                }
                Err(err) => {
                    show_message("启动更新失败", &err, MB_OK | MB_ICONWARNING);
                }
            }
        } else {
            phase.store(UpdateUiPhase::Idle as u8, Ordering::Release);
            refresh_shared_view(hwnd, root, view, phase);
        }
    }

    fn show_message(title: &str, body: &str, flags: u32) -> i32 {
        let w_title = runtime::wide(title);
        let w_body = runtime::wide(body);
        unsafe {
            MessageBoxW(
                0,
                w_body.as_ptr(),
                w_title.as_ptr(),
                flags | MB_SETFOREGROUND,
            )
        }
    }

    fn open_management_ui(root: &Path) -> Result<()> {
        let clean = format!(
            "http://{}:{}/",
            crate::control::PANEL_BIND,
            crate::control::PANEL_PORT
        );
        let url = crate::runtime::try_wake_installed(root)
            .ok()
            .flatten()
            .map(|wake| wake.browser_url())
            .unwrap_or(clean);
        runtime::shell_open_url(&url)
    }

    fn spawn_watcher(
        hwnd: HWND,
        root: PathBuf,
        stop_flag: Arc<AtomicBool>,
        phase: Arc<AtomicU8>,
        view: Arc<Mutex<TrayMenuView>>,
    ) {
        thread::spawn(move || {
            let mut down_streak = 0u32;
            while !stop_flag.load(Ordering::Acquire) {
                for _ in 0..10 {
                    if stop_flag.load(Ordering::Acquire) {
                        return;
                    }
                    thread::sleep(Duration::from_millis(200));
                }
                let snap = fetch_tray_snapshot(&root);
                if snap.is_none() {
                    let user_quit = root.join("runtime").join("user-quit").is_file();
                    let loc = crate::runtime::locate_service(&root);
                    if user_quit || !loc.lock_held {
                        down_streak += 1;
                    }
                    if user_quit || down_streak >= 3 {
                        unsafe {
                            PostMessageW(hwnd, WM_CLOSE, 0, 0);
                        }
                        return;
                    }
                } else {
                    down_streak = 0;
                }
                let mut next = build_tray_menu_view(snap.as_ref(), is_login_start_enabled(&root));
                apply_update_phase_view(
                    &mut next,
                    UpdateUiPhase::from_u8(phase.load(Ordering::Acquire)),
                );
                let mut guard = view.lock().expect("view");
                if *guard != next {
                    *guard = next;
                    drop(guard);
                    unsafe {
                        PostMessageW(hwnd, WM_SYNC_TRAY, 0, 0);
                    }
                }
            }
        });
    }

    fn refresh_shared_view(
        hwnd: HWND,
        root: &Path,
        view: &Arc<Mutex<TrayMenuView>>,
        phase: &Arc<AtomicU8>,
    ) {
        let snap = fetch_tray_snapshot(root);
        let mut next = build_tray_menu_view(snap.as_ref(), is_login_start_enabled(root));
        apply_update_phase_view(
            &mut next,
            UpdateUiPhase::from_u8(phase.load(Ordering::Acquire)),
        );
        *view.lock().expect("view") = next;
        unsafe {
            PostMessageW(hwnd, WM_SYNC_TRAY, 0, 0);
        }
    }

    fn fetch_tray_snapshot(root: &Path) -> Option<TraySnapshot> {
        let ipc_root = canonical_config_root(root)
            .ok()?
            .to_string_lossy()
            .into_owned();
        let resp =
            IpcClient::call(root, &ControlRequest::new(ControlOp::Snapshot, &ipc_root)).ok()?;
        if !resp.ok {
            return None;
        }
        parse_tray_snapshot(resp.result.as_ref())
    }

    fn send_control_write(
        root: &Path,
        op: ControlOp,
        prefix: &str,
        payload: Value,
    ) -> std::result::Result<Option<Value>, String> {
        let ipc_root = canonical_config_root(root)
            .map_err(|e| e.to_string())?
            .to_string_lossy()
            .into_owned();
        let snap = IpcClient::call(root, &ControlRequest::new(ControlOp::Snapshot, &ipc_root))
            .map_err(|e| e.to_string())?;
        if !snap.ok {
            return Err(snap.error.unwrap_or_else(|| "snapshot_failed".into()));
        }
        let suffix = atlink_client::generate_random_hex_id(6).map_err(|e| e.to_string())?;
        let mut req = ControlRequest::new(op, &ipc_root);
        req.expected_revision = Some(snap.revision);
        req.operation_id = Some(format!("{prefix}-{suffix}"));
        req.payload = payload;
        let resp = IpcClient::call(root, &req).map_err(|e| e.to_string())?;
        if resp.ok {
            Ok(resp.result)
        } else {
            Err(resp.error.unwrap_or_else(|| "control_failed".into()))
        }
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
        let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut TrayContext;
        if !ptr.is_null() {
            let ctx = unsafe { &mut *ptr };
            if msg == ctx.taskbar_created && ctx.taskbar_created != 0 {
                ctx.slot.on_explorer_restart();
                ctx.slot.remove();
                let _ = add_tray_icon(ctx);
                return 0;
            }
            if msg == WM_SYNC_TRAY {
                modify_tray_icon(ctx);
                return 0;
            }
            if msg == WM_SETTINGCHANGE {
                if let Ok(new_icon) = load_tray_icon() {
                    let old = ctx.icon;
                    ctx.icon = new_icon;
                    modify_tray_icon(ctx);
                    if old != 0 {
                        unsafe { DestroyIcon(old) };
                    }
                }
                return 0;
            }
            if msg == TRAY_CALLBACK {
                match lparam as u32 {
                    WM_LBUTTONUP | WM_LBUTTONDBLCLK => {
                        let root = ctx.config_root.clone();
                        thread::spawn(move || {
                            let _ = open_management_ui(&root);
                        });
                        return 0;
                    }
                    WM_RBUTTONUP | WM_CONTEXTMENU => {
                        show_context_menu(ctx);
                        return 0;
                    }
                    _ => {}
                }
            }
        }
        if msg == WM_CLOSE {
            unsafe { DestroyWindow(hwnd) };
            return 0;
        }
        if msg == WM_DESTROY {
            unsafe { PostQuitMessage(0) };
            return 0;
        }
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    fn run_schtasks_hidden(args: &[&str]) -> Result<()> {
        use std::os::windows::process::CommandExt;
        let out = std::process::Command::new("schtasks")
            .args(args)
            .creation_flags(super::super::CREATE_NO_WINDOW)
            .output()
            .map_err(|e| ControlError::new("schtasks", e.to_string()))?;
        if out.status.success() {
            Ok(())
        } else {
            Err(ControlError::new(
                "schtasks",
                String::from_utf8_lossy(&out.stderr).into_owned(),
            ))
        }
    }

    fn read_hkcu_dword(subkey: &str, name: &str) -> Option<u32> {
        let mut hkey: HKEY = 0;
        let w_sub = runtime::wide(subkey);
        let rc = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                w_sub.as_ptr(),
                0,
                KEY_QUERY_VALUE,
                &mut hkey,
            )
        };
        if rc != 0 {
            return None;
        }
        let w_name = runtime::wide(name);
        let mut kind = 0u32;
        let mut val = 0u32;
        let mut size = std::mem::size_of::<u32>() as u32;
        let q = unsafe {
            RegQueryValueExW(
                hkey,
                w_name.as_ptr(),
                std::ptr::null_mut(),
                &mut kind,
                (&mut val as *mut u32).cast(),
                &mut size,
            )
        };
        unsafe { RegCloseKey(hkey) };
        if q == 0 && kind == REG_DWORD {
            Some(val)
        } else {
            None
        }
    }

    fn has_run_registry_entry() -> bool {
        let mut hkey: HKEY = 0;
        let w_sub = runtime::wide(RUN_REGISTRY_SUBKEY);
        if unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                w_sub.as_ptr(),
                0,
                KEY_QUERY_VALUE,
                &mut hkey,
            )
        } != 0
        {
            return false;
        }
        let w_name = runtime::wide(TASK_NAME);
        let mut size = 0u32;
        let q = unsafe {
            RegQueryValueExW(
                hkey,
                w_name.as_ptr(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut size,
            )
        };
        unsafe { RegCloseKey(hkey) };
        q == 0 && size > 2
    }

    fn read_startup_approved_bytes() -> Option<Vec<u8>> {
        let mut hkey: HKEY = 0;
        let w_sub = runtime::wide(STARTUP_APPROVED_RUN_SUBKEY);
        if unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                w_sub.as_ptr(),
                0,
                KEY_QUERY_VALUE,
                &mut hkey,
            )
        } != 0
        {
            return None;
        }
        let w_name = runtime::wide(TASK_NAME);
        let mut kind = 0u32;
        let mut size = 0u32;
        let probe = unsafe {
            RegQueryValueExW(
                hkey,
                w_name.as_ptr(),
                std::ptr::null_mut(),
                &mut kind,
                std::ptr::null_mut(),
                &mut size,
            )
        };
        if probe != 0 || kind != REG_BINARY || size == 0 || size > 1024 {
            unsafe { RegCloseKey(hkey) };
            return None;
        }
        let mut buf = vec![0u8; size as usize];
        let read = unsafe {
            RegQueryValueExW(
                hkey,
                w_name.as_ptr(),
                std::ptr::null_mut(),
                &mut kind,
                buf.as_mut_ptr(),
                &mut size,
            )
        };
        unsafe { RegCloseKey(hkey) };
        if read == 0 && kind == REG_BINARY {
            buf.truncate(size as usize);
            Some(buf)
        } else {
            None
        }
    }

    fn write_run_registry_entry(command: &str) -> Result<()> {
        let mut hkey: HKEY = 0;
        let w_sub = runtime::wide(RUN_REGISTRY_SUBKEY);
        // 用 RegCreateKeyExW 确保全新 Windows 用户配置尚无 Run 项时也能自动创建。
        if unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                w_sub.as_ptr(),
                0,
                std::ptr::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE,
                std::ptr::null(),
                &mut hkey,
                std::ptr::null_mut(),
            )
        } != 0
        {
            return Err(ControlError::new(
                "registry_open",
                "无法打开或创建当前用户自启注册表项",
            ));
        }
        let w_name = runtime::wide(TASK_NAME);
        let w_val = runtime::wide(command);
        let rc = unsafe {
            RegSetValueExW(
                hkey,
                w_name.as_ptr(),
                0,
                REG_SZ,
                w_val.as_ptr().cast(),
                (w_val.len() * std::mem::size_of::<u16>()) as u32,
            )
        };
        unsafe { RegCloseKey(hkey) };
        if rc == 0 {
            Ok(())
        } else {
            Err(ControlError::new(
                "registry_write",
                "无法写入当前用户开机自启项",
            ))
        }
    }

    fn delete_run_registry_entry() -> Result<()> {
        delete_hkcu_value(RUN_REGISTRY_SUBKEY, TASK_NAME)
    }

    fn delete_startup_approved_entry() -> Result<()> {
        delete_hkcu_value(STARTUP_APPROVED_RUN_SUBKEY, TASK_NAME)
    }

    fn delete_hkcu_value(subkey: &str, name: &str) -> Result<()> {
        let mut hkey: HKEY = 0;
        let w_sub = runtime::wide(subkey);
        if unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                w_sub.as_ptr(),
                0,
                KEY_SET_VALUE,
                &mut hkey,
            )
        } != 0
        {
            return Ok(());
        }
        let w_name = runtime::wide(name);
        let _ = unsafe { RegDeleteValueW(hkey, w_name.as_ptr()) };
        unsafe { RegCloseKey(hkey) };
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn favicon_ico_selects_dpi_frame_and_passes_wcag_contrast_on_light_and_dark_taskbars() {
        let (w16, h16, f16) = parse_ico_frame(FAVICON_ICO, 16).expect("16px frame");
        assert_eq!((w16, h16), (16, 16));
        assert!(f16.len() >= 40 + 16 * 16 * 4);

        // 150% DPI 请求 24px 时应上取 32px 高清帧而非下取 16px 模糊放大
        let (w24, h24, f32) = parse_ico_frame(FAVICON_ICO, 24).expect("24px->32px frame");
        assert_eq!((w24, h24), (32, 32));
        assert!(f32.len() >= 40 + 32 * 32 * 4);

        // 借鉴 CLAT Windows 托盘测试：验证 32bpp DIB 图标在浅色 (#f7f7f7) 与暗色 (#242424) 任务栏上对比度 >= 3.0
        let header_size = u32::from_le_bytes([f32[0], f32[1], f32[2], f32[3]]) as usize;
        let pixel_bytes = &f32[header_size..header_size + 32 * 32 * 4];
        fn luminance(rgb: [f64; 3]) -> f64 {
            let [r, g, b] = rgb.map(|c| {
                if c <= 0.04045 {
                    c / 12.92
                } else {
                    ((c + 0.055) / 1.055).powf(2.4)
                }
            });
            0.2126 * r + 0.7152 * g + 0.0722 * b
        }
        let total = 32 * 32;
        for bg in [247.0 / 255.0, 36.0 / 255.0] {
            let backdrop = luminance([bg; 3]);
            let visible = pixel_bytes
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|bgra| {
                    let alpha = f64::from(bgra[3]) / 255.0;
                    let rgb = [bgra[2], bgra[1], bgra[0]]
                        .map(|c| f64::from(c) / 255.0 * alpha + bg * (1.0 - alpha));
                    let fg = luminance(rgb);
                    (backdrop.max(fg) + 0.05) / (backdrop.min(fg) + 0.05) >= 3.0
                })
                .count();
            assert!(
                visible * 8 >= total,
                "Windows 托盘图标在背景 {bg:.2} 下可见像素过少 ({visible}/{total})"
            );
        }
    }

    #[test]
    fn task_xml_utf16_bytes_rewrites_encoding_declaration_and_adds_bom() {
        let xml = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<Task/>";
        let bytes = task_xml_utf16_bytes(xml);
        assert_eq!(&bytes[..2], &[0xFF, 0xFE]);
        let units: Vec<u16> = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes(*pair))
            .collect();
        let decoded = String::from_utf16(&units).unwrap();
        assert!(decoded.contains("encoding=\"UTF-16\""));
        assert!(!decoded.contains("encoding=\"UTF-8\""));
    }

    #[test]
    fn run_registry_command_strips_verbatim_quotes_safely_and_rejects_npx() {
        let ok = run_registry_command(&InstallSpec {
            launcher_path: r"\\?\C:\Users\张 三\.atlink\program\ATLink.exe".into(),
            config_root: r"\\?\C:\Users\张 三\.atlink\".into(),
            login_start: true,
        })
        .unwrap();
        assert_eq!(
            ok,
            r#""C:\Users\张 三\.atlink\program\ATLink.exe" service start --background --state-dir "C:\Users\张 三\.atlink""#
        );

        let plain = run_registry_command(&InstallSpec {
            launcher_path: r"C:\Users\alice\.atlink\program\ATLink.exe".into(),
            config_root: r"C:\Users\alice\.atlink".into(),
            login_start: true,
        })
        .unwrap();
        assert_eq!(
            plain,
            r#""C:\Users\alice\.atlink\program\ATLink.exe" service start --background --state-dir "C:\Users\alice\.atlink""#
        );

        let err = run_registry_command(&InstallSpec {
            launcher_path: r"\\?\C:\Users\demo\AppData\Local\npm-cache\_npx\1\atlink.exe".into(),
            config_root: r"C:\Users\demo\.atlink".into(),
            login_start: true,
        })
        .unwrap_err();
        assert_eq!(err.code, "unstable_launcher");
    }

    #[test]
    fn strip_windows_verbatim_prefix_and_startup_approved_rules() {
        assert_eq!(
            strip_windows_verbatim_prefix(r"\\?\C:\Users\demo\.atlink"),
            r"C:\Users\demo\.atlink"
        );
        assert_eq!(
            strip_windows_verbatim_prefix(r"\\?\UNC\filesrv\share\ATLink.exe"),
            r"\\filesrv\share\ATLink.exe"
        );
        assert_eq!(
            strip_windows_verbatim_prefix(r"\\?\unc\filesrv\share\ATLink.exe"),
            r"\\filesrv\share\ATLink.exe"
        );
        assert_eq!(
            strip_windows_verbatim_prefix(r"C:\Users\demo\.atlink"),
            r"C:\Users\demo\.atlink"
        );

        assert!(startup_approved_is_enabled(None));
        assert!(startup_approved_is_enabled(Some(&[])));
        assert!(startup_approved_is_enabled(Some(&[
            0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00
        ])));
        assert!(!startup_approved_is_enabled(Some(&[
            0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00
        ])));
        assert!(!startup_approved_is_enabled(Some(&[0x01])));
    }

    #[test]
    fn tray_view_reflects_update_notification_and_tooltip_truncation() {
        let raw = json!({
            "paused": false,
            "online": true,
            "instances": [{"enabled": true, "online": true}],
            "updateCheck": {"available": true, "version": "0.3.4"}
        });
        let expected_brand = concat!("ATLink v", env!("CARGO_PKG_VERSION"));
        let snap = parse_tray_snapshot(Some(&raw)).unwrap();
        let view = build_tray_menu_view(Some(&snap), true);
        assert!(view.status_line.starts_with(expected_brand));
        assert_eq!(view.update_menu_title, "发现新版本 v0.3.4…");
        assert!(view.tooltip.starts_with(expected_brand));
        assert!(view.tooltip.contains("0.3.4"));
        assert!(view.can_pause && !view.can_resume && view.login_start);

        let long_tip = "A".repeat(200);
        let encoded = encode_tooltip_128(&long_tip);
        assert_eq!(encoded[127], 0);
        assert_eq!(encoded[126], b'A' as u16);
        assert_eq!(theme_from_registry_dword(Some(1)), TrayTheme::LightTaskbar);
        assert_eq!(theme_from_registry_dword(Some(0)), TrayTheme::DarkTaskbar);
        assert_eq!(theme_from_registry_dword(None), TrayTheme::DarkTaskbar);
    }

    #[test]
    fn update_phase_view_disables_item_and_avoids_duplicate_tooltip_suffix() {
        let mut view = build_tray_menu_view(None, false);
        assert!(view.update_menu_enabled);
        let base_tip = view.tooltip.clone();

        apply_update_phase_view(&mut view, UpdateUiPhase::Checking);
        assert!(!view.update_menu_enabled);
        assert_eq!(view.update_menu_title, "正在检查更新…");
        assert!(view.tooltip.ends_with(" · 正在检查更新…"));

        apply_update_phase_view(&mut view, UpdateUiPhase::Applying);
        assert!(!view.update_menu_enabled);
        assert_eq!(view.update_menu_title, "正在准备更新…");
        assert_eq!(strip_update_phase_suffix(&view.tooltip), base_tip);
        assert!(!view.tooltip.contains("正在检查更新"));

        apply_update_phase_view(&mut view, UpdateUiPhase::Idle);
        assert_eq!(view.tooltip, base_tip);
    }
}
