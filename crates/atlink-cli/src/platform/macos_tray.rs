//! macOS 原生顶部菜单栏（`NSStatusBar`）托盘实现。
//!
//! 约束：
//! - 零新增第三方 crate，直接调用系统自带 `AppKit` / `Foundation` / `libobjc`。
//! - 挂出 `trayTemplate.png` / `trayTemplate@2x.png` 图标与实时菜单；「登录时启动」仅在用户点击时写入或移除当前用户 LaunchAgents（测试环境受 `ATLINK_PLATFORM_HOME` 隔离）。
//! - 必须运行在主线程；菜单展开与后台轮询均通过本机 IPC 与 `ServiceHost` 实时双向同步。

#[path = "macos_tray/alerts.rs"]
mod alerts;
use alerts::show_alert;

use super::{MenuAction, TRAY_TEMPLATE_18, TRAY_TEMPLATE_36, management_url, menu_bar_items};
use crate::control::canonical_config_root;
use crate::control::contract::{ControlOp, ControlRequest};
use crate::control::ipc::IpcClient;
use serde_json::{Value, json};
use std::ffi::{CString, c_char, c_void};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, Once, OnceLock};
use std::thread;
use std::time::Duration;

type Id = *mut c_void;
type Sel = *mut c_void;
type Class = *mut c_void;
type Bool = i8;

const NIL: Id = std::ptr::null_mut();
const YES: Bool = 1;
const NO: Bool = 0;
const NS_APPLICATION_ACTIVATION_POLICY_ACCESSORY: isize = 1;
const NS_VARIABLE_STATUS_ITEM_LENGTH: f64 = -1.0;
const NS_EVENT_TYPE_APPLICATION_DEFINED: usize = 15;
const NS_UTF8_STRING_ENCODING: usize = 4;
/// 16pt 逻辑尺寸使高占空比的 `@` 图标与 macOS 相邻菜单栏图标视觉齐平。
const TRAY_ICON_PT_SIZE: f64 = 16.0;
const STATUS_HEADER_TAG: isize = -100;
const CHECK_UPDATE_ITEM_TAG: isize = 3;
const LOGIN_ITEM_TAG: isize = 4;
const PAUSE_ITEM_TAG: isize = 1;
const RESUME_ITEM_TAG: isize = 2;
const NS_CONTROL_STATE_VALUE_OFF: isize = 0;
const NS_CONTROL_STATE_VALUE_ON: isize = 1;
const NS_ALERT_FIRST_BUTTON_RETURN: isize = 1000;
const BUTTON_SYNC_TICKS: u32 = 12;

#[repr(C)]
#[derive(Clone, Copy)]
struct NSSize {
    width: f64,
    height: f64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct NSPoint {
    x: f64,
    y: f64,
}

#[link(name = "AppKit", kind = "framework")]
unsafe extern "C" {}

#[link(name = "Foundation", kind = "framework")]
unsafe extern "C" {}

#[link(name = "objc", kind = "dylib")]
unsafe extern "C" {
    fn objc_getClass(name: *const c_char) -> Class;
    fn sel_registerName(name: *const c_char) -> Sel;
    fn objc_msgSend();
    fn objc_allocateClassPair(superclass: Class, name: *const c_char, extra_bytes: usize) -> Class;
    fn objc_registerClassPair(cls: Class);
    fn class_addMethod(cls: Class, name: Sel, imp: *const c_void, types: *const c_char) -> Bool;
    fn objc_autoreleasePoolPush() -> *mut c_void;
    fn objc_autoreleasePoolPop(pool: *mut c_void);
    static _dispatch_main_q: c_void;
    fn dispatch_async_f(
        queue: *const c_void,
        context: *mut c_void,
        work: extern "C" fn(*mut c_void),
    );
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TraySnapshot {
    pending_notice: String,
    paused: bool,
    online_count: usize,
    enabled_count: usize,
    update_available_version: Option<String>,
}

const PHASE_CHECKING_SUFFIX: &str = " · 正在检查更新…";
const PHASE_APPLYING_SUFFIX: &str = " · 正在准备更新…";

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UpdateUiPhase {
    Idle = 0,
    Checking = 1,
    Applying = 2,
}

impl UpdateUiPhase {
    fn from_u8(raw: u8) -> Self {
        match raw {
            1 => Self::Checking,
            2 => Self::Applying,
            _ => Self::Idle,
        }
    }
}

enum PendingUpdateUi {
    CheckDone {
        reply: UpdateCheckReply,
        snapshot: Option<TraySnapshot>,
        login_start: bool,
    },
    ApplyDone {
        result: Result<Option<Value>, String>,
        snapshot: Option<TraySnapshot>,
        login_start: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TrayMenuView {
    status_line: String,
    tooltip: String,
    can_pause: bool,
    can_resume: bool,
    dim_icon: bool,
    login_start: bool,
    update_menu_title: String,
    update_menu_enabled: bool,
}

type PendingUpdateSlot = Arc<Mutex<Option<PendingUpdateUi>>>;

struct TrayContext {
    config_root: PathBuf,
    stop_flag: Arc<AtomicBool>,
    update_phase: Arc<AtomicU8>,
    pending_update_ui: PendingUpdateSlot,
    app: usize,
    status_item: usize,
    menu: usize,
    target: usize,
    dim_icon: bool,
    tooltip: String,
}

static TRAY_CTX: OnceLock<Mutex<Option<TrayContext>>> = OnceLock::new();
static REGISTER_TARGET: Once = Once::new();
static mut TARGET_CLASS: Class = std::ptr::null_mut();

/// 在主线程启动 macOS 原生菜单栏托盘图标，直到用户退出或 `stop_flag` 被置位。
pub fn run_menu_bar_tray(config_root: &Path, stop_flag: Arc<AtomicBool>) -> Result<(), String> {
    let root = config_root.to_path_buf();
    unsafe {
        if !is_main_thread() {
            return Err("macOS 菜单栏托盘必须在主线程运行".into());
        }
        let pool = objc_autoreleasePoolPush();
        let result = run_tray_on_main_thread(root, stop_flag);
        objc_autoreleasePoolPop(pool);
        result
    }
}

unsafe fn run_tray_on_main_thread(
    config_root: PathBuf,
    stop_flag: Arc<AtomicBool>,
) -> Result<(), String> {
    unsafe {
        let app = msg0_id(cls("NSApplication")?, sel("sharedApplication"));
        if app.is_null() {
            return Err("无法初始化 macOS NSApplication（可能无图形会话）".into());
        }
        msg1_isize_bool(
            app,
            sel("setActivationPolicy:"),
            NS_APPLICATION_ACTIVATION_POLICY_ACCESSORY,
        );

        let bar = msg0_id(cls("NSStatusBar")?, sel("systemStatusBar"));
        if bar.is_null() {
            return Err("无法访问 macOS 系统菜单栏".into());
        }
        let item = msg1_f64_id(
            bar,
            sel("statusItemWithLength:"),
            NS_VARIABLE_STATUS_ITEM_LENGTH,
        );
        if item.is_null() {
            return Err("创建 macOS 菜单栏图标失败".into());
        }
        let _ = msg0_id(item, sel("retain"));

        let initial_view = build_tray_menu_view(
            fetch_tray_snapshot(&config_root).as_ref(),
            super::is_login_start_enabled(),
        );
        configure_status_button(item, &initial_view)?;
        let target = new_action_target()?;
        let menu = build_menu(target, &initial_view)?;
        msg1_id(item, sel("setMenu:"), menu);

        let slot = TRAY_CTX.get_or_init(|| Mutex::new(None));
        let update_phase = Arc::new(AtomicU8::new(UpdateUiPhase::Idle as u8));
        let pending_update_ui = Arc::new(Mutex::new(None));
        *slot.lock().expect("tray ctx") = Some(TrayContext {
            config_root: config_root.clone(),
            stop_flag: Arc::clone(&stop_flag),
            update_phase,
            pending_update_ui,
            app: app as usize,
            status_item: item as usize,
            menu: menu as usize,
            target: target as usize,
            dim_icon: initial_view.dim_icon,
            tooltip: initial_view.tooltip,
        });

        spawn_tray_watcher(stop_flag, config_root);
        msg0_void(app, sel("run"));
        cleanup_tray();
        Ok(())
    }
}

unsafe fn configure_status_button(item: Id, view: &TrayMenuView) -> Result<(), String> {
    unsafe {
        let button = msg0_id(item, sel("button"));
        if button.is_null() {
            return Err("菜单栏图标按钮不可用".into());
        }
        let image = build_template_image()?;
        msg1_id(button, sel("setImage:"), image);
        let _ = msg0_id(image, sel("autorelease"));
        apply_button_view(item, view.dim_icon, &view.tooltip);
        Ok(())
    }
}

unsafe fn build_template_image() -> Result<Id, String> {
    unsafe {
        let size = NSSize {
            width: TRAY_ICON_PT_SIZE,
            height: TRAY_ICON_PT_SIZE,
        };
        let image = msg1_size_id(
            msg0_id(cls("NSImage")?, sel("alloc")),
            sel("initWithSize:"),
            size,
        );
        if image.is_null() {
            return Err("创建菜单栏 NSImage 失败".into());
        }
        add_png_rep(image, TRAY_TEMPLATE_18, size)?;
        add_png_rep(image, TRAY_TEMPLATE_36, size)?;
        msg1_bool(image, sel("setTemplate:"), YES);
        Ok(image)
    }
}

unsafe fn add_png_rep(image: Id, bytes: &[u8], pt_size: NSSize) -> Result<(), String> {
    unsafe {
        let data = msg2_ptr_len_id(
            cls("NSData")?,
            sel("dataWithBytes:length:"),
            bytes.as_ptr().cast::<c_void>(),
            bytes.len(),
        );
        if data.is_null() {
            return Err("构造菜单栏图标 NSData 失败".into());
        }
        let rep = msg1_id_id(cls("NSBitmapImageRep")?, sel("imageRepWithData:"), data);
        if rep.is_null() {
            return Err("解析菜单栏 PNG 图标失败".into());
        }
        msg1_size_void(rep, sel("setSize:"), pt_size);
        msg1_id(image, sel("addRepresentation:"), rep);
        Ok(())
    }
}

unsafe fn build_menu(target: Id, view: &TrayMenuView) -> Result<Id, String> {
    unsafe {
        let menu = msg0_id(msg0_id(cls("NSMenu")?, sel("alloc")), sel("init"));
        if menu.is_null() {
            return Err("创建 NSMenu 失败".into());
        }
        // 关闭自动启用，确保菜单按实时快照精确置灰「暂停全部」或「恢复」。
        msg1_bool(menu, sel("setAutoenablesItems:"), NO);
        msg1_id(menu, sel("setDelegate:"), target);

        let empty = ns_string("");
        let header = msg3_id_sel_id_id(
            msg0_id(cls("NSMenuItem")?, sel("alloc")),
            sel("initWithTitle:action:keyEquivalent:"),
            ns_string(&view.status_line),
            sel("onMenuAction:"),
            empty,
        );
        msg1_id(header, sel("setTarget:"), target);
        msg1_bool(
            header,
            sel("setEnabled:"),
            if view.status_line.contains("待批") || view.status_line.contains("待审批") {
                YES
            } else {
                NO
            },
        );
        msg1_isize(header, sel("setTag:"), STATUS_HEADER_TAG);
        msg1_id(menu, sel("addItem:"), header);
        let _ = msg0_id(header, sel("autorelease"));
        add_separator(menu)?;

        let action = sel("onMenuAction:");
        for (idx, (label, menu_action)) in menu_bar_items().iter().enumerate() {
            if matches!(
                menu_action,
                MenuAction::PauseAll | MenuAction::CheckUpdate | MenuAction::Quit
            ) {
                add_separator(menu)?;
            }
            let item = msg3_id_sel_id_id(
                msg0_id(cls("NSMenuItem")?, sel("alloc")),
                sel("initWithTitle:action:keyEquivalent:"),
                ns_string(label),
                action,
                empty,
            );
            msg1_id(item, sel("setTarget:"), target);
            msg1_isize(item, sel("setTag:"), idx as isize);
            if matches!(menu_action, MenuAction::ToggleLoginStart) {
                msg1_id(
                    item,
                    sel("setToolTip:"),
                    ns_string(
                        "登录 macOS 后自动在后台启动 ATLink（仅挂载菜单栏，不自动打开浏览器）",
                    ),
                );
            }
            msg1_id(menu, sel("addItem:"), item);
            let _ = msg0_id(item, sel("autorelease"));
        }
        refresh_menu_from_view(menu, view);
        Ok(menu)
    }
}

unsafe fn add_separator(menu: Id) -> Result<(), String> {
    unsafe {
        let sep = msg0_id(cls("NSMenuItem")?, sel("separatorItem"));
        msg1_id(menu, sel("addItem:"), sep);
        Ok(())
    }
}

unsafe fn new_action_target() -> Result<Id, String> {
    unsafe {
        let mut init_err = None;
        REGISTER_TARGET.call_once(|| match cls("NSObject") {
            Ok(super_cls) => {
                let name = CString::new("ATLinkTrayTarget").expect("class name");
                let pair = objc_allocateClassPair(super_cls, name.as_ptr(), 0);
                if !pair.is_null() {
                    let types = CString::new("v@:@").expect("sig");
                    class_addMethod(
                        pair,
                        sel("onMenuAction:"),
                        on_menu_action as *const c_void,
                        types.as_ptr(),
                    );
                    class_addMethod(
                        pair,
                        sel("menuNeedsUpdate:"),
                        on_menu_needs_update as *const c_void,
                        types.as_ptr(),
                    );
                    objc_registerClassPair(pair);
                    TARGET_CLASS = pair;
                }
            }
            Err(err) => init_err = Some(err),
        });
        if let Some(err) = init_err {
            return Err(err);
        }
        if TARGET_CLASS.is_null() {
            return Err("注册菜单栏回调类失败".into());
        }
        Ok(msg0_id(msg0_id(TARGET_CLASS, sel("alloc")), sel("init")))
    }
}

extern "C" fn on_menu_needs_update(_this: Id, _cmd: Sel, menu: Id) {
    let Some(root) = current_config_root() else {
        return;
    };
    let mut view = build_tray_menu_view(
        fetch_tray_snapshot(&root).as_ref(),
        super::is_login_start_enabled(),
    );
    apply_update_phase_view(&mut view, current_update_phase());
    unsafe {
        refresh_menu_from_view(menu, &view);
    }
    update_cached_button_view(view.dim_icon, view.tooltip, true);
}

extern "C" fn on_menu_action(_this: Id, _cmd: Sel, sender: Id) {
    let tag = unsafe { msg0_isize(sender, sel("tag")) };
    let Some(action) = action_for_tag(if tag == STATUS_HEADER_TAG { 0 } else { tag }) else {
        return;
    };
    let (root, stop_flag) = {
        let Some(slot) = TRAY_CTX.get() else {
            return;
        };
        let guard = slot.lock().expect("tray ctx");
        let Some(ctx) = guard.as_ref() else {
            return;
        };
        (ctx.config_root.clone(), Arc::clone(&ctx.stop_flag))
    };
    handle_tray_action(action, &root, &stop_flag);
}

fn handle_tray_action(action: MenuAction, root: &Path, stop_flag: &AtomicBool) {
    match action {
        MenuAction::OpenManagement => {
            if crate::runtime::open_paired_management(root).is_err() {
                let _ = Command::new("/usr/bin/open").arg(management_url()).spawn();
            }
        }
        MenuAction::PauseAll => {
            if let Err(err) = send_control_write(root, ControlOp::Pause, "tray-pause", Value::Null)
            {
                show_alert("暂停失败", &err);
                return;
            }
            let view = build_tray_menu_view(
                fetch_tray_snapshot(root).as_ref(),
                super::is_login_start_enabled(),
            );
            update_cached_button_view(view.dim_icon, view.tooltip, true);
        }
        MenuAction::ResumeAll => {
            if let Err(err) = send_control_write(root, ControlOp::Start, "tray-resume", Value::Null)
            {
                show_alert("恢复失败", &err);
                return;
            }
            let view = build_tray_menu_view(
                fetch_tray_snapshot(root).as_ref(),
                super::is_login_start_enabled(),
            );
            update_cached_button_view(view.dim_icon, view.tooltip, true);
        }
        MenuAction::CheckUpdate => {
            handle_check_update_action(root);
        }
        MenuAction::ToggleLoginStart => {
            let target = !super::is_login_start_enabled();
            if let Err(err) = super::set_login_start(root, target) {
                show_alert("登录时启动设置失败", &err.message);
            }
        }
        MenuAction::Quit => {
            let _ = send_control_write(root, ControlOp::Quit, "tray-quit", Value::Null);
            stop_flag.store(true, Ordering::Release);
            schedule_stop_on_main();
        }
    }
}

struct UpdateCheckReply {
    available: bool,
    version: Option<String>,
    message: String,
}

fn handle_check_update_action(root: &Path) {
    let Some(phase) = current_update_phase_arc() else {
        return;
    };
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
    // 立即更新菜单与状态栏 tooltip，避免点击后无反馈地等待网络请求。
    apply_phase_immediate_on_main(UpdateUiPhase::Checking);
    let root_bg = root.to_path_buf();
    thread::spawn(move || {
        let reply = check_update_reply(&root_bg);
        let snapshot = fetch_tray_snapshot(&root_bg);
        let login_start = super::is_login_start_enabled();
        enqueue_pending_update_ui(PendingUpdateUi::CheckDone {
            reply,
            snapshot,
            login_start,
        });
    });
}

fn spawn_apply_update_thread(root: PathBuf) {
    thread::spawn(move || {
        let result = send_control_write(
            &root,
            ControlOp::Update,
            "tray-update-apply",
            json!({ "action": "apply", "skipPrecheck": true }),
        );
        let snapshot = fetch_tray_snapshot(&root);
        let login_start = super::is_login_start_enabled();
        enqueue_pending_update_ui(PendingUpdateUi::ApplyDone {
            result,
            snapshot,
            login_start,
        });
    });
}

fn enqueue_pending_update_ui(item: PendingUpdateUi) {
    let Some(slot) = TRAY_CTX.get() else {
        return;
    };
    let pending = {
        let Ok(guard) = slot.lock() else {
            return;
        };
        guard.as_ref().map(|ctx| Arc::clone(&ctx.pending_update_ui))
    };
    let Some(pending) = pending else {
        return;
    };
    *pending.lock().expect("pending update ui") = Some(item);
    unsafe {
        dispatch_async_f(
            &_dispatch_main_q as *const c_void,
            std::ptr::null_mut(),
            handle_pending_update_ui_on_main,
        );
    }
}

extern "C" fn handle_pending_update_ui_on_main(_ctx: *mut c_void) {
    let Some((root, phase, pending_arc)) = current_update_handles() else {
        return;
    };
    let Some(item) = pending_arc.lock().expect("pending update ui").take() else {
        return;
    };
    unsafe {
        let pool = objc_autoreleasePoolPush();
        process_pending_update_ui(item, &root, &phase);
        objc_autoreleasePoolPop(pool);
    }
}

fn process_pending_update_ui(item: PendingUpdateUi, root: &Path, phase: &AtomicU8) {
    match item {
        PendingUpdateUi::CheckDone {
            reply,
            snapshot,
            login_start,
        } => {
            if !reply.available {
                phase.store(UpdateUiPhase::Idle as u8, Ordering::Release);
                refresh_view_on_main(snapshot.as_ref(), login_start, UpdateUiPhase::Idle);
                show_alert("检查更新", &reply.message);
                return;
            }
            if alerts::confirm_update(reply.version.as_deref(), &reply.message) {
                phase.store(UpdateUiPhase::Applying as u8, Ordering::Release);
                apply_phase_immediate_on_main(UpdateUiPhase::Applying);
                spawn_apply_update_thread(root.to_path_buf());
            } else {
                phase.store(UpdateUiPhase::Idle as u8, Ordering::Release);
                refresh_view_on_main(snapshot.as_ref(), login_start, UpdateUiPhase::Idle);
            }
        }
        PendingUpdateUi::ApplyDone {
            result,
            snapshot,
            login_start,
        } => {
            phase.store(UpdateUiPhase::Idle as u8, Ordering::Release);
            refresh_view_on_main(snapshot.as_ref(), login_start, UpdateUiPhase::Idle);
            match result {
                Ok(_) => show_alert(
                    "正在更新 ATLink",
                    "正在后台下载并校验更新。助手空闲后，ATLink 会自动切换到新版本。",
                ),
                Err(err) => show_alert("启动更新失败", &err),
            }
        }
    }
}

fn apply_phase_immediate_on_main(phase: UpdateUiPhase) {
    let ui = {
        let Some(slot) = TRAY_CTX.get() else {
            return;
        };
        let Ok(mut guard) = slot.lock() else {
            return;
        };
        let Some(ctx) = guard.as_mut() else {
            return;
        };
        let base = strip_update_phase_suffix(&ctx.tooltip).to_owned();
        let tooltip = match phase {
            UpdateUiPhase::Idle => base,
            UpdateUiPhase::Checking => format!("{base}{PHASE_CHECKING_SUFFIX}"),
            UpdateUiPhase::Applying => format!("{base}{PHASE_APPLYING_SUFFIX}"),
        };
        ctx.tooltip = tooltip.clone();
        (ctx.menu as Id, ctx.status_item as Id, ctx.dim_icon, tooltip)
    };
    let (title, enabled) = match phase {
        UpdateUiPhase::Idle => ("检查更新", YES),
        UpdateUiPhase::Checking => ("正在检查更新…", NO),
        UpdateUiPhase::Applying => ("正在准备更新…", NO),
    };
    unsafe {
        if !ui.0.is_null() {
            let item = msg1_isize_id(ui.0, sel("itemWithTag:"), CHECK_UPDATE_ITEM_TAG);
            if !item.is_null() {
                msg1_id(item, sel("setTitle:"), ns_string(title));
                msg1_bool(item, sel("setEnabled:"), enabled);
            }
        }
        apply_button_view(ui.1, ui.2, &ui.3);
    }
}

fn refresh_view_on_main(snapshot: Option<&TraySnapshot>, login_start: bool, phase: UpdateUiPhase) {
    let mut view = build_tray_menu_view(snapshot, login_start);
    apply_update_phase_view(&mut view, phase);
    let menu = {
        let Some(slot) = TRAY_CTX.get() else {
            return;
        };
        let Ok(guard) = slot.lock() else {
            return;
        };
        guard.as_ref().map(|ctx| ctx.menu as Id)
    };
    if let Some(menu) = menu {
        unsafe { refresh_menu_from_view(menu, &view) };
    }
    update_cached_button_view(view.dim_icon, view.tooltip, true);
}

fn strip_update_phase_suffix(tooltip: &str) -> &str {
    tooltip
        .strip_suffix(PHASE_CHECKING_SUFFIX)
        .or_else(|| tooltip.strip_suffix(PHASE_APPLYING_SUFFIX))
        .unwrap_or(tooltip)
}

fn apply_update_phase_view(view: &mut TrayMenuView, phase: UpdateUiPhase) {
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

fn current_update_phase_arc() -> Option<Arc<AtomicU8>> {
    let slot = TRAY_CTX.get()?;
    let guard = slot.lock().ok()?;
    guard.as_ref().map(|ctx| Arc::clone(&ctx.update_phase))
}

fn current_update_handles() -> Option<(PathBuf, Arc<AtomicU8>, PendingUpdateSlot)> {
    let slot = TRAY_CTX.get()?;
    let guard = slot.lock().ok()?;
    let ctx = guard.as_ref()?;
    Some((
        ctx.config_root.clone(),
        Arc::clone(&ctx.update_phase),
        Arc::clone(&ctx.pending_update_ui),
    ))
}

fn current_update_phase() -> UpdateUiPhase {
    current_update_phase_arc()
        .map(|flag| UpdateUiPhase::from_u8(flag.load(Ordering::Acquire)))
        .unwrap_or(UpdateUiPhase::Idle)
}

fn check_update_reply(root: &Path) -> UpdateCheckReply {
    if let Ok(Some(result)) = send_control_write(
        root,
        ControlOp::Update,
        "tray-update",
        json!({ "action": "check" }),
    ) {
        let available = result
            .get("available")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let version = result
            .get("version")
            .and_then(Value::as_str)
            .map(str::to_string);
        let reason = result
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let notes = result.get("notes").and_then(Value::as_str).unwrap_or("");
        let message = format_update_alert(available, version.as_deref(), reason, notes);
        return UpdateCheckReply {
            available,
            version,
            message,
        };
    }
    let outcome = crate::update::check_update(&crate::update::UpdateRequest::production(
        root.to_path_buf(),
    ));
    let message = format_update_alert(
        outcome.available,
        outcome.version.as_deref(),
        &outcome.reason,
        &outcome.notes,
    );
    UpdateCheckReply {
        available: outcome.available,
        version: outcome.version,
        message,
    }
}

fn format_update_alert(
    available: bool,
    version: Option<&str>,
    reason: &str,
    notes: &str,
) -> String {
    let current = env!("CARGO_PKG_VERSION");
    if available {
        // 版本已在对比卡中展示，跳过发布清单自动生成的同名标题。
        let notes = notes.trim();
        if let Some((first, version)) = notes.lines().next().zip(version) {
            let heading = first.trim().to_ascii_lowercase();
            let number = heading.strip_prefix("atlink ").unwrap_or(&heading).trim();
            if number
                .trim_start_matches('v')
                .eq_ignore_ascii_case(version.trim_start_matches('v'))
            {
                return notes[first.len()..].trim().to_owned();
            }
        }
        return notes.to_owned();
    }
    match reason {
        "up-to-date" | "not-newer" => format!("当前已是最新版本（{current}）。"),
        "no-manifest" => {
            format!("当前版本为 {current}。更新源尚未发布清单，如需升级请稍后重试或通过 npm 获取。")
        }
        "empty-trust-root" => {
            format!("当前版本为 {current}。正式签名公钥尚未嵌入内置信任根，在线更新通道暂未开启。")
        }
        "network-interrupt" | "download-failed" => {
            format!("当前版本为 {current}，连接更新源失败，请检查网络后重试。")
        }
        "test-trust-root-rejected" | "unknown-key" | "bad-signature" => {
            "更新清单签名校验未通过，已拒绝安装并保留当前版本。".into()
        }
        _ => {
            if notes.trim().is_empty() {
                format!("当前版本为 {current}，暂时没有可安装的更新。")
            } else {
                format!(
                    "当前版本为 {current}，暂时没有可安装的更新（{}）。",
                    notes.trim()
                )
            }
        }
    }
}

fn fetch_tray_snapshot(root: &Path) -> Option<TraySnapshot> {
    let ipc_root = canonical_config_root(root)
        .ok()?
        .to_string_lossy()
        .into_owned();
    let resp = IpcClient::call(root, &ControlRequest::new(ControlOp::Snapshot, &ipc_root)).ok()?;
    if !resp.ok {
        return None;
    }
    parse_tray_snapshot(resp.result.as_ref())
}

fn parse_tray_snapshot(result: Option<&Value>) -> Option<TraySnapshot> {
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

fn build_tray_menu_view(snapshot: Option<&TraySnapshot>, login_start: bool) -> TrayMenuView {
    let brand = concat!("ATLink v", env!("CARGO_PKG_VERSION"));
    let Some(snap) = snapshot else {
        let offline = format!("{brand} · 服务未连接");
        return TrayMenuView {
            status_line: offline.clone(),
            tooltip: offline,
            can_pause: false,
            can_resume: false,
            dim_icon: true,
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
    if snap.paused {
        return TrayMenuView {
            status_line: format!("{brand} · 已暂停（不接新任务）"),
            tooltip: format!("{brand} · 已暂停{update_suffix}"),
            can_pause: false,
            can_resume: true,
            dim_icon: true,
            login_start,
            update_menu_title,
            update_menu_enabled: true,
        };
    }
    if snap.online_count > 0 {
        let text = format!("{brand} · 运行中（{} 个助手在线）", snap.online_count);
        return TrayMenuView {
            status_line: text.clone(),
            tooltip: format!("{text}{update_suffix}"),
            can_pause: true,
            can_resume: false,
            dim_icon: false,
            login_start,
            update_menu_title,
            update_menu_enabled: true,
        };
    }
    if snap.enabled_count > 0 {
        let text = format!("{brand} · 运行中（{} 个助手已启用）", snap.enabled_count);
        return TrayMenuView {
            status_line: text.clone(),
            tooltip: format!("{text}{update_suffix}"),
            can_pause: true,
            can_resume: false,
            dim_icon: false,
            login_start,
            update_menu_title,
            update_menu_enabled: true,
        };
    }
    TrayMenuView {
        status_line: format!("{brand} · 运行中（尚未启用助手）"),
        tooltip: format!("{brand} · 运行中{update_suffix}"),
        can_pause: true,
        can_resume: false,
        dim_icon: false,
        login_start,
        update_menu_title,
        update_menu_enabled: true,
    }
}

unsafe fn refresh_menu_from_view(menu: Id, view: &TrayMenuView) {
    unsafe {
        if menu.is_null() {
            return;
        }
        let header = msg1_isize_id(menu, sel("itemWithTag:"), STATUS_HEADER_TAG);
        if !header.is_null() {
            msg1_id(header, sel("setTitle:"), ns_string(&view.status_line));
            msg1_bool(
                header,
                sel("setEnabled:"),
                if view.status_line.contains("待批") || view.status_line.contains("待审批") {
                    YES
                } else {
                    NO
                },
            );
        }
        let pause_item = msg1_isize_id(menu, sel("itemWithTag:"), PAUSE_ITEM_TAG);
        if !pause_item.is_null() {
            msg1_bool(
                pause_item,
                sel("setEnabled:"),
                if view.can_pause { YES } else { NO },
            );
        }
        let resume_item = msg1_isize_id(menu, sel("itemWithTag:"), RESUME_ITEM_TAG);
        if !resume_item.is_null() {
            msg1_bool(
                resume_item,
                sel("setEnabled:"),
                if view.can_resume { YES } else { NO },
            );
        }
        let update_item = msg1_isize_id(menu, sel("itemWithTag:"), CHECK_UPDATE_ITEM_TAG);
        if !update_item.is_null() {
            msg1_id(
                update_item,
                sel("setTitle:"),
                ns_string(&view.update_menu_title),
            );
            msg1_bool(
                update_item,
                sel("setEnabled:"),
                if view.update_menu_enabled { YES } else { NO },
            );
        }
        let login_item = msg1_isize_id(menu, sel("itemWithTag:"), LOGIN_ITEM_TAG);
        if !login_item.is_null() {
            msg1_bool(login_item, sel("setEnabled:"), YES);
            msg1_isize(
                login_item,
                sel("setState:"),
                if view.login_start {
                    NS_CONTROL_STATE_VALUE_ON
                } else {
                    NS_CONTROL_STATE_VALUE_OFF
                },
            );
        }
    }
}

unsafe fn apply_button_view(status_item: Id, dim_icon: bool, tooltip: &str) {
    unsafe {
        if status_item.is_null() {
            return;
        }
        let button = msg0_id(status_item, sel("button"));
        if button.is_null() {
            return;
        }
        msg1_id(button, sel("setToolTip:"), ns_string(tooltip));
        let badge = if tooltip.contains("待批") || tooltip.contains("待审批") {
            "•"
        } else {
            ""
        };
        msg1_id(button, sel("setTitle:"), ns_string(badge));
        let appear_sel = sel("setAppearsDisabled:");
        if msg1_sel_bool(button, sel("respondsToSelector:"), appear_sel) != NO {
            msg1_bool(button, appear_sel, if dim_icon { YES } else { NO });
        }
    }
}

fn current_config_root() -> Option<PathBuf> {
    let slot = TRAY_CTX.get()?;
    let guard = slot.lock().ok()?;
    guard.as_ref().map(|ctx| ctx.config_root.clone())
}

fn update_cached_button_view(dim_icon: bool, tooltip: String, immediate_on_main: bool) {
    let changed_item = {
        let Some(slot) = TRAY_CTX.get() else {
            return;
        };
        let Ok(mut guard) = slot.lock() else {
            return;
        };
        let Some(ctx) = guard.as_mut() else {
            return;
        };
        if ctx.dim_icon == dim_icon && ctx.tooltip == tooltip {
            None
        } else {
            ctx.dim_icon = dim_icon;
            ctx.tooltip = tooltip.clone();
            Some(ctx.status_item as Id)
        }
    };
    let Some(item) = changed_item else {
        return;
    };
    if immediate_on_main {
        unsafe { apply_button_view(item, dim_icon, &tooltip) };
    } else {
        unsafe {
            dispatch_async_f(
                &_dispatch_main_q as *const c_void,
                std::ptr::null_mut(),
                apply_button_state_on_main,
            );
        }
    }
}

extern "C" fn apply_button_state_on_main(_ctx: *mut c_void) {
    let state = {
        let Some(slot) = TRAY_CTX.get() else {
            return;
        };
        let Ok(guard) = slot.lock() else {
            return;
        };
        guard
            .as_ref()
            .map(|ctx| (ctx.status_item as Id, ctx.dim_icon, ctx.tooltip.clone()))
    };
    let Some((item, dim_icon, tooltip)) = state else {
        return;
    };
    unsafe {
        let pool = objc_autoreleasePoolPush();
        apply_button_view(item, dim_icon, &tooltip);
        objc_autoreleasePoolPop(pool);
    }
}

fn send_control_write(
    root: &Path,
    op: ControlOp,
    prefix: &str,
    payload: Value,
) -> Result<Option<Value>, String> {
    let ipc_root = canonical_config_root(root)
        .map_err(|e| e.to_string())?
        .to_string_lossy()
        .into_owned();
    let snap = IpcClient::call(root, &ControlRequest::new(ControlOp::Snapshot, &ipc_root))
        .map_err(|e| e.to_string())?;
    if !snap.ok {
        return Err(snap.error.unwrap_or_else(|| "snapshot_failed".into()));
    }
    let mut req = build_control_write_request(op, &ipc_root, snap.revision, prefix)?;
    req.payload = payload;
    let resp = IpcClient::call(root, &req).map_err(|e| e.to_string())?;
    if resp.ok {
        Ok(resp.result)
    } else {
        Err(resp.error.unwrap_or_else(|| "control_failed".into()))
    }
}

fn build_control_write_request(
    op: ControlOp,
    ipc_root: &str,
    expected_revision: u64,
    prefix: &str,
) -> Result<ControlRequest, String> {
    let suffix = atlink_client::generate_random_hex_id(6).map_err(|e| e.to_string())?;
    let mut req = ControlRequest::new(op, ipc_root);
    req.expected_revision = Some(expected_revision);
    req.operation_id = Some(format!("{prefix}-{suffix}"));
    Ok(req)
}

fn action_for_tag(tag: isize) -> Option<MenuAction> {
    if tag < 0 {
        return None;
    }
    menu_bar_items().get(tag as usize).map(|(_, act)| *act)
}

fn spawn_tray_watcher(stop_flag: Arc<AtomicBool>, config_root: PathBuf) {
    thread::spawn(move || {
        let mut ticks: u32 = 0;
        while !stop_flag.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(120));
            ticks = ticks.wrapping_add(1);
            if ticks.is_multiple_of(BUTTON_SYNC_TICKS) && !stop_flag.load(Ordering::Acquire) {
                let mut view = build_tray_menu_view(
                    fetch_tray_snapshot(&config_root).as_ref(),
                    super::is_login_start_enabled(),
                );
                apply_update_phase_view(&mut view, current_update_phase());
                update_cached_button_view(view.dim_icon, view.tooltip, false);
            }
        }
        schedule_stop_on_main();
    });
}

fn schedule_stop_on_main() {
    unsafe {
        dispatch_async_f(
            &_dispatch_main_q as *const c_void,
            std::ptr::null_mut(),
            stop_app_on_main,
        );
    }
}

extern "C" fn stop_app_on_main(_ctx: *mut c_void) {
    let app = {
        let Some(slot) = TRAY_CTX.get() else {
            return;
        };
        let guard = slot.lock().expect("tray ctx");
        guard.as_ref().map(|ctx| ctx.app as Id)
    };
    let Some(app) = app else {
        return;
    };
    unsafe {
        msg1_id(app, sel("stop:"), NIL);
        let event = msg_other_event(
            cls("NSEvent").expect("NSEvent"),
            sel(
                "otherEventWithType:location:modifierFlags:timestamp:windowNumber:context:subtype:data1:data2:",
            ),
            NS_EVENT_TYPE_APPLICATION_DEFINED,
            NSPoint { x: 0.0, y: 0.0 },
            0,
            0.0,
            0,
            NIL,
            0,
            0,
            0,
        );
        if !event.is_null() {
            msg2_id_bool(app, sel("postEvent:atStart:"), event, YES);
        }
    }
}

fn cleanup_tray() {
    let taken = TRAY_CTX.get().and_then(|slot| slot.lock().ok()?.take());
    let Some(ctx) = taken else {
        return;
    };
    unsafe {
        let menu = ctx.menu as Id;
        if !menu.is_null() {
            msg1_id(menu, sel("setDelegate:"), NIL);
        }
        if let Ok(bar_cls) = cls("NSStatusBar") {
            let bar = msg0_id(bar_cls, sel("systemStatusBar"));
            let item = ctx.status_item as Id;
            if !bar.is_null() && !item.is_null() {
                msg1_id(bar, sel("removeStatusItem:"), item);
                msg0_void(item, sel("release"));
            }
        }
        if !menu.is_null() {
            msg0_void(menu, sel("release"));
        }
        let target = ctx.target as Id;
        if !target.is_null() {
            msg0_void(target, sel("release"));
        }
    }
}

unsafe fn activate_app_for_alert() {
    unsafe {
        if let Ok(app_cls) = cls("NSApplication") {
            let app = msg0_id(app_cls, sel("sharedApplication"));
            if !app.is_null() {
                msg1_bool(app, sel("activateIgnoringOtherApps:"), YES);
            }
        }
    }
}

unsafe fn is_main_thread() -> bool {
    unsafe {
        let Ok(thread_cls) = cls("NSThread") else {
            return false;
        };
        msg0_bool(thread_cls, sel("isMainThread")) != NO
    }
}

fn cls(name: &str) -> Result<Class, String> {
    let cstr = CString::new(name).map_err(|_| "类名非法".to_string())?;
    let class = unsafe { objc_getClass(cstr.as_ptr()) };
    if class.is_null() {
        Err(format!("找不到系统类 {name}"))
    } else {
        Ok(class)
    }
}

fn sel(name: &str) -> Sel {
    let cstr = CString::new(name).expect("selector name");
    unsafe { sel_registerName(cstr.as_ptr()) }
}

unsafe fn ns_string(text: &str) -> Id {
    unsafe {
        let cstr = CString::new(text).unwrap_or_else(|_| CString::new("").expect("empty"));
        let Ok(str_cls) = cls("NSString") else {
            return NIL;
        };
        msg2_ptr_usize_id(
            str_cls,
            sel("stringWithCString:encoding:"),
            cstr.as_ptr(),
            NS_UTF8_STRING_ENCODING,
        )
    }
}

unsafe fn msg0_id(obj: Id, s: Sel) -> Id {
    let f: unsafe extern "C" fn(Id, Sel) -> Id =
        unsafe { std::mem::transmute(objc_msgSend as *const ()) };
    unsafe { f(obj, s) }
}

unsafe fn msg0_void(obj: Id, s: Sel) {
    let f: unsafe extern "C" fn(Id, Sel) =
        unsafe { std::mem::transmute(objc_msgSend as *const ()) };
    unsafe { f(obj, s) }
}

unsafe fn msg0_bool(obj: Id, s: Sel) -> Bool {
    let f: unsafe extern "C" fn(Id, Sel) -> Bool =
        unsafe { std::mem::transmute(objc_msgSend as *const ()) };
    unsafe { f(obj, s) }
}

unsafe fn msg0_isize(obj: Id, s: Sel) -> isize {
    let f: unsafe extern "C" fn(Id, Sel) -> isize =
        unsafe { std::mem::transmute(objc_msgSend as *const ()) };
    unsafe { f(obj, s) }
}

unsafe fn msg1_id(obj: Id, s: Sel, a1: Id) {
    let f: unsafe extern "C" fn(Id, Sel, Id) =
        unsafe { std::mem::transmute(objc_msgSend as *const ()) };
    unsafe { f(obj, s, a1) }
}

unsafe fn msg1_id_id(obj: Id, s: Sel, a1: Id) -> Id {
    let f: unsafe extern "C" fn(Id, Sel, Id) -> Id =
        unsafe { std::mem::transmute(objc_msgSend as *const ()) };
    unsafe { f(obj, s, a1) }
}

unsafe fn msg1_bool(obj: Id, s: Sel, a1: Bool) {
    let f: unsafe extern "C" fn(Id, Sel, Bool) =
        unsafe { std::mem::transmute(objc_msgSend as *const ()) };
    unsafe { f(obj, s, a1) }
}

unsafe fn msg1_sel_bool(obj: Id, s: Sel, a1: Sel) -> Bool {
    let f: unsafe extern "C" fn(Id, Sel, Sel) -> Bool =
        unsafe { std::mem::transmute(objc_msgSend as *const ()) };
    unsafe { f(obj, s, a1) }
}

unsafe fn msg1_isize(obj: Id, s: Sel, a1: isize) {
    let f: unsafe extern "C" fn(Id, Sel, isize) =
        unsafe { std::mem::transmute(objc_msgSend as *const ()) };
    unsafe { f(obj, s, a1) }
}

unsafe fn msg1_isize_id(obj: Id, s: Sel, a1: isize) -> Id {
    let f: unsafe extern "C" fn(Id, Sel, isize) -> Id =
        unsafe { std::mem::transmute(objc_msgSend as *const ()) };
    unsafe { f(obj, s, a1) }
}

unsafe fn msg1_isize_bool(obj: Id, s: Sel, a1: isize) {
    let f: unsafe extern "C" fn(Id, Sel, isize) -> Bool =
        unsafe { std::mem::transmute(objc_msgSend as *const ()) };
    let _ = unsafe { f(obj, s, a1) };
}

unsafe fn msg1_f64_id(obj: Id, s: Sel, a1: f64) -> Id {
    let f: unsafe extern "C" fn(Id, Sel, f64) -> Id =
        unsafe { std::mem::transmute(objc_msgSend as *const ()) };
    unsafe { f(obj, s, a1) }
}

unsafe fn msg1_size_id(obj: Id, s: Sel, a1: NSSize) -> Id {
    let f: unsafe extern "C" fn(Id, Sel, NSSize) -> Id =
        unsafe { std::mem::transmute(objc_msgSend as *const ()) };
    unsafe { f(obj, s, a1) }
}

unsafe fn msg1_size_void(obj: Id, s: Sel, a1: NSSize) {
    let f: unsafe extern "C" fn(Id, Sel, NSSize) =
        unsafe { std::mem::transmute(objc_msgSend as *const ()) };
    unsafe { f(obj, s, a1) }
}

unsafe fn msg2_id_bool(obj: Id, s: Sel, a1: Id, a2: Bool) {
    let f: unsafe extern "C" fn(Id, Sel, Id, Bool) =
        unsafe { std::mem::transmute(objc_msgSend as *const ()) };
    unsafe { f(obj, s, a1, a2) }
}

unsafe fn msg2_ptr_len_id(obj: Id, s: Sel, a1: *const c_void, a2: usize) -> Id {
    let f: unsafe extern "C" fn(Id, Sel, *const c_void, usize) -> Id =
        unsafe { std::mem::transmute(objc_msgSend as *const ()) };
    unsafe { f(obj, s, a1, a2) }
}

unsafe fn msg2_ptr_usize_id(obj: Id, s: Sel, a1: *const c_char, a2: usize) -> Id {
    let f: unsafe extern "C" fn(Id, Sel, *const c_char, usize) -> Id =
        unsafe { std::mem::transmute(objc_msgSend as *const ()) };
    unsafe { f(obj, s, a1, a2) }
}

unsafe fn msg3_id_sel_id_id(obj: Id, s: Sel, a1: Id, a2: Sel, a3: Id) -> Id {
    let f: unsafe extern "C" fn(Id, Sel, Id, Sel, Id) -> Id =
        unsafe { std::mem::transmute(objc_msgSend as *const ()) };
    unsafe { f(obj, s, a1, a2, a3) }
}

#[allow(clippy::too_many_arguments)]
unsafe fn msg_other_event(
    obj: Id,
    s: Sel,
    event_type: usize,
    location: NSPoint,
    modifiers: usize,
    timestamp: f64,
    window_num: isize,
    context: Id,
    subtype: i16,
    data1: isize,
    data2: isize,
) -> Id {
    let f: unsafe extern "C" fn(
        Id,
        Sel,
        usize,
        NSPoint,
        usize,
        f64,
        isize,
        Id,
        i16,
        isize,
        isize,
    ) -> Id = unsafe { std::mem::transmute(objc_msgSend as *const ()) };
    unsafe {
        f(
            obj, s, event_type, location, modifiers, timestamp, window_num, context, subtype,
            data1, data2,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{
        TRAY_ICON_PT_SIZE, TraySnapshot, UpdateUiPhase, action_for_tag, apply_update_phase_view,
        build_control_write_request, build_tray_menu_view, format_update_alert,
        parse_tray_snapshot, strip_update_phase_suffix,
    };
    use crate::control::contract::ControlOp;
    use crate::platform::macos::MenuAction;
    use serde_json::json;

    #[test]
    fn tray_icon_logical_size_is_visually_balanced() {
        assert!((TRAY_ICON_PT_SIZE - 16.0).abs() < f64::EPSILON);
    }

    #[test]
    fn action_tags_match_menu_bar_order() {
        assert_eq!(action_for_tag(-100), None);
        assert_eq!(action_for_tag(-1), None);
        assert_eq!(action_for_tag(0), Some(MenuAction::OpenManagement));
        assert_eq!(action_for_tag(1), Some(MenuAction::PauseAll));
        assert_eq!(action_for_tag(2), Some(MenuAction::ResumeAll));
        assert_eq!(action_for_tag(3), Some(MenuAction::CheckUpdate));
        assert_eq!(action_for_tag(4), Some(MenuAction::ToggleLoginStart));
        assert_eq!(action_for_tag(5), Some(MenuAction::Quit));
        assert_eq!(action_for_tag(6), None);
    }

    #[test]
    fn control_write_request_carries_unique_op_id_and_revision() {
        let a =
            build_control_write_request(ControlOp::Pause, "/tmp/root", 7, "tray-pause").unwrap();
        let b =
            build_control_write_request(ControlOp::Pause, "/tmp/root", 7, "tray-pause").unwrap();
        assert_eq!(a.expected_revision, Some(7));
        assert_ne!(a.operation_id, b.operation_id);
        assert!(
            a.operation_id
                .as_deref()
                .is_some_and(|id| id.starts_with("tray-pause-"))
        );
    }

    #[test]
    fn tray_menu_view_tracks_paused_online_and_offline_states() {
        let expected_brand = concat!("ATLink v", env!("CARGO_PKG_VERSION"));
        let offline = build_tray_menu_view(None, false);
        assert!(
            !offline.can_pause && !offline.can_resume && offline.dim_icon && !offline.login_start
        );
        assert!(offline.status_line.starts_with(expected_brand));
        assert!(offline.tooltip.starts_with(expected_brand));

        let paused = build_tray_menu_view(
            Some(&TraySnapshot {
                pending_notice: String::new(),
                paused: true,
                online_count: 0,
                enabled_count: 2,
                update_available_version: None,
            }),
            true,
        );
        assert!(!paused.can_pause && paused.can_resume && paused.dim_icon && paused.login_start);
        assert!(paused.status_line.starts_with(expected_brand));
        assert!(paused.status_line.contains("已暂停"));
        assert_eq!(paused.update_menu_title, "检查更新");

        let online = build_tray_menu_view(
            Some(&TraySnapshot {
                pending_notice: String::new(),
                paused: false,
                online_count: 2,
                enabled_count: 3,
                update_available_version: Some("0.3.4".into()),
            }),
            true,
        );
        assert!(online.can_pause && !online.can_resume && !online.dim_icon && online.login_start);
        assert!(online.status_line.starts_with(expected_brand));
        assert!(online.status_line.contains("2 个助手在线"));
        assert_eq!(online.update_menu_title, "发现新版本 v0.3.4…");
        assert!(online.tooltip.starts_with(expected_brand));
        assert!(online.tooltip.contains("0.3.4"));

        let idle = build_tray_menu_view(
            Some(&TraySnapshot {
                pending_notice: String::new(),
                paused: false,
                online_count: 0,
                enabled_count: 0,
                update_available_version: None,
            }),
            false,
        );
        assert!(idle.can_pause && !idle.can_resume && !idle.dim_icon && !idle.login_start);
        assert!(idle.status_line.contains("尚未启用助手"));
    }

    #[test]
    fn snapshot_parser_counts_enabled_and_online_instances() {
        let raw = json!({
            "paused": false,
            "online": true,
            "instances": [
                {"enabled": true, "online": true},
                {"enabled": true, "online": false},
                {"enabled": false, "online": false}
            ],
            "updateCheck": {
                "available": true,
                "version": "0.3.9"
            }
        });
        let snap = parse_tray_snapshot(Some(&raw)).unwrap();
        assert!(!snap.paused);
        assert_eq!(snap.enabled_count, 2);
        assert_eq!(snap.online_count, 1);
        assert_eq!(snap.update_available_version.as_deref(), Some("0.3.9"));
    }

    #[test]
    fn update_alert_translates_internal_reason_codes_to_chinese() {
        let no_manifest = format_update_alert(false, None, "no-manifest", "");
        assert!(!no_manifest.contains("no-manifest"));
        assert!(no_manifest.contains("清单"));

        let empty_root = format_update_alert(false, None, "empty-trust-root", "");
        assert!(!empty_root.contains("empty-trust-root"));
        assert!(empty_root.contains("信任根"));

        let net_err = format_update_alert(false, None, "network-interrupt", "");
        assert!(!net_err.contains("network-interrupt"));
        assert!(net_err.contains("网络"));

        let available = format_update_alert(true, Some("0.4.0"), "complete", "新增多助手支持");
        assert_eq!(available, "新增多助手支持");
    }

    #[test]
    fn update_alert_omits_placeholder_notes_but_keeps_real_changes() {
        let body = |notes| format_update_alert(true, Some("0.4.0"), "complete", notes);
        for heading in ["", "ATLink 0.4.0", " atlink v0.4.0 ", "v0.4.0"] {
            assert_eq!(body(heading), "");
        }
        assert_eq!(body("ATLink 0.4.0\n修复连接问题"), "修复连接问题");
        assert_eq!(
            body("ATLink 0.4.0 支持离线更新"),
            "ATLink 0.4.0 支持离线更新"
        );
    }

    #[test]
    fn update_phase_view_disables_item_and_avoids_duplicate_tooltip_suffix() {
        let mut view = build_tray_menu_view(None, false);
        assert!(view.update_menu_enabled);
        let base_tip = view.tooltip.clone();

        apply_update_phase_view(&mut view, UpdateUiPhase::Checking);
        assert!(!view.update_menu_enabled);
        assert_eq!(view.update_menu_title, "正在检查更新…");
        assert!(view.tooltip.starts_with(&base_tip));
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
