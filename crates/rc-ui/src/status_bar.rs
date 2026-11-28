//! macOS 顶部状态栏菜单（`NSStatusBar` / `NSStatusItem`）、Accessory 后台应用循环与 POSIX `SIGTERM` 处理。
//!
//! 本模块由 [`crate::metal_attach`] 拆分而来，与 `metal_attach` 共用同一份 `cstr!` / `NSString` / `NSMenuItem`
//! FFI 辅助函数；每个 `unsafe` 块均须附带 `// SAFETY:` 注释。

#![allow(unsafe_code)]
#![deny(clippy::undocumented_unsafe_blocks)]

use std::ffi::c_void;
use std::sync::{Arc, Mutex, OnceLock};

#[cfg(target_os = "macos")]
use crate::metal_attach::{cstr, make_ns_menu_item, make_ns_string};

/// 顶部系统菜单栏图标（Tray）点击动作。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatusBarAction {
    /// 打开或聚焦前台控制端主界面。
    OpenMainGui,
    /// 断开当前所有正在控制本机的远端会话（不断开被控端监听）。
    DisconnectAllControllers,
    /// 执行「整体退出」：写 `manual-stop` 并关闭所有后台/前台组件。
    QuitAll,
}

/// 顶部状态栏菜单展示快照。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct StatusBarDisplay {
    /// 当前 9 位设备码（未分配时为 `None`）。
    pub device_id: Option<String>,
    /// 信令服务是否在线。
    pub signal_online: bool,
    /// 当前已连接远端控制端描述。
    pub connected_peer: Option<String>,
    /// 当前活跃控制端简要标签列表（用于菜单栏显示当前谁在控本机）。
    pub active_controllers: Vec<String>,
    /// 是否缺失必需 macOS 权限。
    pub missing_permissions: bool,
    /// 当前托管模式说明文案（例如 `"后台服务运行中"` / `"独立托管模式"`）。
    pub session_label: String,
}

/// 将活跃控制端会话格式化为菜单栏展示文案。
pub fn format_controller_menu_label(
    session: &rc_client_core::host_bridge::ActiveControllerSession,
) -> String {
    let base = if !session.controller_device_name.trim().is_empty() {
        session.controller_device_name.trim().to_string()
    } else if !session.controller_device_id.trim().is_empty() {
        format!("设备 {}", session.controller_device_id.trim())
    } else {
        "未知控制端".to_string()
    };
    let role = if session.is_owner { "本人" } else { "协助" };
    let mode_label = match session.mode.as_str() {
        "watch_only" => "仅观看",
        "tools" => "工具箱",
        _ => "远控",
    };
    format!("{base} · {role} · {mode_label}")
}

type StatusActionHandler = Arc<dyn Fn(StatusBarAction) + Send + Sync>;

static STATUS_DISPLAY: OnceLock<Mutex<StatusBarDisplay>> = OnceLock::new();
static STATUS_ACTION_HANDLER: OnceLock<Mutex<Option<StatusActionHandler>>> = OnceLock::new();
#[cfg(unix)]
static SIGTERM_SLOTS: OnceLock<Mutex<Vec<Arc<std::sync::atomic::AtomicBool>>>> = OnceLock::new();
#[cfg(unix)]
static SIGTERM_PTR: std::sync::atomic::AtomicPtr<std::sync::atomic::AtomicBool> =
    std::sync::atomic::AtomicPtr::new(std::ptr::null_mut());

fn status_display_slot() -> &'static Mutex<StatusBarDisplay> {
    STATUS_DISPLAY.get_or_init(|| Mutex::new(StatusBarDisplay::default()))
}

fn status_handler_slot() -> &'static Mutex<Option<StatusActionHandler>> {
    STATUS_ACTION_HANDLER.get_or_init(|| Mutex::new(None))
}

#[cfg(unix)]
extern "C" fn sigterm_signal_handler(_sig: std::ffi::c_int) {
    let ptr = SIGTERM_PTR.load(std::sync::atomic::Ordering::Acquire);
    if !ptr.is_null() {
        // SAFETY: `SIGTERM_PTR` 指向存入 `SIGTERM_SLOTS`（只增不删 `Vec<Arc<AtomicBool>>`）的堆对象，
        // 进程生命周期内永不释放；`AtomicBool::store` 为无锁 async-signal-safe 操作。
        unsafe {
            (*ptr).store(true, std::sync::atomic::Ordering::Release);
        }
    }
}

/// 注册 Unix `SIGTERM` 信号监听器，收到信号后将 `flag` 设为 `true`（async-signal-safe）。
#[cfg(unix)]
pub fn register_sigterm_flag(flag: Arc<std::sync::atomic::AtomicBool>) -> Result<(), String> {
    extern "C" {
        fn signal(
            sig: std::ffi::c_int,
            handler: extern "C" fn(std::ffi::c_int),
        ) -> Option<extern "C" fn(std::ffi::c_int)>;
    }
    const POSIX_SIGTERM: std::ffi::c_int = 15;

    let raw_ptr = Arc::as_ptr(&flag).cast_mut();
    SIGTERM_SLOTS
        .get_or_init(|| Mutex::new(Vec::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(flag);
    SIGTERM_PTR.store(raw_ptr, std::sync::atomic::Ordering::Release);

    // SAFETY: 注册 async-signal-safe 的 C 回调函数接收 POSIX `SIGTERM (15)`，
    // 函数内部仅做原子指针加载与 `AtomicBool::store`。
    unsafe {
        let _ = signal(POSIX_SIGTERM, sigterm_signal_handler);
    }
    Ok(())
}

/// 非 Unix 平台占位实现：不注册 POSIX 信号。
#[cfg(not(unix))]
pub fn register_sigterm_flag(_flag: Arc<std::sync::atomic::AtomicBool>) -> Result<(), String> {
    Ok(())
}

#[cfg(target_os = "macos")]
mod status_bar_macos {
    use super::*;
    use objc2::rc::Retained;
    use objc2::runtime::{AnyClass, AnyObject, NSObject};
    use objc2::{define_class, msg_send, sel, DefinedClass, MainThreadMarker, MainThreadOnly};
    use std::cell::{Cell, RefCell};

    const TRAY_ICON_PNG: &[u8] = include_bytes!("../../rc-host-macos/assets/tray-template.png");

    struct AgentAppDelegateIvars {
        on_reopen: Arc<dyn Fn() + Send + Sync>,
    }

    define_class!(
        // SAFETY:
        // - 父类 `NSObject` 无额外子类化约束；
        // - `#[thread_kind = MainThreadOnly]` 将对象生命周期与回调严格限定在 macOS 主线程；
        // - `AgentAppDelegateIvars` 仅含 `Arc` 回调，析构安全。
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        #[ivars = AgentAppDelegateIvars]
        struct AgentAppDelegate;

        impl AgentAppDelegate {
            #[unsafe(method(applicationShouldHandleReopen:hasVisibleWindows:))]
            fn application_should_handle_reopen(
                &self,
                _sender: Option<&AnyObject>,
                _has_visible_windows: bool,
            ) -> bool {
                (self.ivars().on_reopen)();
                false
            }
        }
    );

    impl AgentAppDelegate {
        fn new(mtm: MainThreadMarker, on_reopen: Arc<dyn Fn() + Send + Sync>) -> Retained<Self> {
            let this = Self::alloc(mtm).set_ivars(AgentAppDelegateIvars { on_reopen });
            // SAFETY: 已写入 `AgentAppDelegateIvars` 并将初始化委托给父类 `NSObject::init`。
            unsafe { msg_send![super(this), init] }
        }
    }

    #[derive(Clone)]
    enum TargetTag {
        Action(StatusBarAction),
        WillOpen,
    }

    struct StatusBarTargetIvars {
        tag: TargetTag,
    }

    define_class!(
        // SAFETY:
        // - 父类 `NSObject` 无额外子类化约束；
        // - `#[thread_kind = MainThreadOnly]` 将对象生命周期与回调严格限定在 macOS 主线程；
        // - `StatusBarTargetIvars` 仅含纯值语义的 `TargetTag`。
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        #[ivars = StatusBarTargetIvars]
        struct StatusBarTarget;

        impl StatusBarTarget {
            #[unsafe(method(onStatusItem:))]
            fn on_status_item(&self, _sender: Option<&AnyObject>) {
                if let TargetTag::Action(ref action) = self.ivars().tag {
                    let handler = status_handler_slot()
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone();
                    if let Some(cb) = handler {
                        cb(action.clone());
                    }
                }
            }

            #[unsafe(method(menuWillOpen:))]
            fn menu_will_open(&self, _menu: Option<&AnyObject>) {
                if matches!(self.ivars().tag, TargetTag::WillOpen) {
                    refresh_installed_status_menu_on_main_thread();
                }
            }
        }
    );

    impl StatusBarTarget {
        fn new(mtm: MainThreadMarker, tag: TargetTag) -> Retained<Self> {
            let this = Self::alloc(mtm).set_ivars(StatusBarTargetIvars { tag });
            // SAFETY: 已写入 `StatusBarTargetIvars` 并将初始化委托给父类 `NSObject::init`。
            unsafe { msg_send![super(this), init] }
        }
    }

    struct InstalledStatusBar {
        status_item: Retained<AnyObject>,
        menu: Retained<AnyObject>,
        delegate_target: Retained<StatusBarTarget>,
        item_targets: Vec<Retained<StatusBarTarget>>,
    }

    thread_local! {
        // MSRV 1.75 尚不支持 `const { ... }` 内联常量语法。
        #[allow(clippy::missing_const_for_thread_local)]
        static INSTALLED_STATUS_BAR: RefCell<Option<InstalledStatusBar>> = RefCell::new(None);
        #[allow(clippy::missing_const_for_thread_local)]
        static INSTALLED_AGENT_DELEGATE: RefCell<Option<Retained<AgentAppDelegate>>> = RefCell::new(None);
        static ACCESSORY_APP_LAUNCHED: Cell<bool> = const { Cell::new(false) };
    }

    fn format_device_id_spaced(raw: &str) -> String {
        let digits: String = raw.chars().filter(|c| c.is_ascii_digit()).collect();
        if digits.len() == 9 {
            format!("{} {} {}", &digits[0..3], &digits[3..6], &digits[6..9])
        } else {
            raw.to_string()
        }
    }

    unsafe fn add_action_item(
        menu: &AnyObject,
        item_cls: &AnyClass,
        mtm: MainThreadMarker,
        title: &str,
        action: Option<StatusBarAction>,
        checked: bool,
        targets: &mut Vec<Retained<StatusBarTarget>>,
    ) {
        // SAFETY: 必须在 macOS 主线程调用，构造 NSMenuItem 并写入强引用 targets 列表保活。
        unsafe {
            let Some(item) = make_ns_menu_item(item_cls, title) else {
                return;
            };
            if let Some(act) = action {
                let target = StatusBarTarget::new(mtm, TargetTag::Action(act));
                let _: () = msg_send![&*item, setTarget: &*target];
                let _: () = msg_send![&*item, setAction: sel!(onStatusItem:)];
                let _: () = msg_send![&*item, setEnabled: true];
                let state: isize = if checked { 1 } else { 0 };
                let _: () = msg_send![&*item, setState: state];
                targets.push(target);
            } else {
                let _: () = msg_send![&*item, setEnabled: false];
            }
            let _: () = msg_send![menu, addItem: &*item];
        }
    }

    fn rebuild_menu_contents(
        menu: &AnyObject,
        mtm: MainThreadMarker,
        targets: &mut Vec<Retained<StatusBarTarget>>,
    ) {
        let display = status_display_slot()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let Some(item_cls) = AnyClass::get(cstr!("NSMenuItem")) else {
            return;
        };

        // SAFETY: 主线程重建当前 `NSMenu` 的条目与关联 target。
        unsafe {
            let _: () = msg_send![menu, removeAllItems];
            targets.clear();

            let dev_title = match display.device_id.as_deref() {
                Some(id) if !id.trim().is_empty() => {
                    format!("本机设备码: {}", format_device_id_spaced(id))
                }
                _ => "本机设备码: 未分配".to_string(),
            };
            add_action_item(menu, item_cls, mtm, &dev_title, None, false, targets);

            let has_active_controllers =
                !display.active_controllers.is_empty() || display.connected_peer.is_some();
            let status_text = if !display.active_controllers.is_empty() {
                format!(
                    "状态: 正在被控 ({} 个连接)",
                    display.active_controllers.len()
                )
            } else if let Some(ref peer) = display.connected_peer {
                format!("状态: 正在被控 ({peer})")
            } else if display.missing_permissions {
                "状态: 缺少系统权限（仅控制端可用）".to_string()
            } else if display.signal_online {
                format!(
                    "状态: {} · 在线",
                    if display.session_label.is_empty() {
                        "后台服务已就绪"
                    } else {
                        &display.session_label
                    }
                )
            } else {
                format!(
                    "状态: {}",
                    if display.session_label.is_empty() {
                        "待连接服务器"
                    } else {
                        &display.session_label
                    }
                )
            };
            add_action_item(menu, item_cls, mtm, &status_text, None, false, targets);

            if has_active_controllers {
                for label in display.active_controllers.iter().take(5) {
                    add_action_item(
                        menu,
                        item_cls,
                        mtm,
                        &format!("  • {label}"),
                        None,
                        false,
                        targets,
                    );
                }
                if display.active_controllers.len() > 5 {
                    add_action_item(
                        menu,
                        item_cls,
                        mtm,
                        &format!("  … 共 {} 个活跃控制端", display.active_controllers.len()),
                        None,
                        false,
                        targets,
                    );
                }
                add_action_item(
                    menu,
                    item_cls,
                    mtm,
                    "断开所有远控",
                    Some(StatusBarAction::DisconnectAllControllers),
                    false,
                    targets,
                );
            }

            let sep1: *mut AnyObject = msg_send![item_cls, separatorItem];
            if !sep1.is_null() {
                let _: () = msg_send![menu, addItem: sep1];
            }

            add_action_item(
                menu,
                item_cls,
                mtm,
                "打开 RabbitControl 主界面",
                Some(StatusBarAction::OpenMainGui),
                false,
                targets,
            );

            let sep2: *mut AnyObject = msg_send![item_cls, separatorItem];
            if !sep2.is_null() {
                let _: () = msg_send![menu, addItem: sep2];
            }

            add_action_item(
                menu,
                item_cls,
                mtm,
                "整体退出 RabbitControl",
                Some(StatusBarAction::QuitAll),
                false,
                targets,
            );
        }
    }

    pub(super) fn refresh_installed_status_menu_on_main_thread() {
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        INSTALLED_STATUS_BAR.with(|cell| {
            let mut borrow = cell.borrow_mut();
            if let Some(ref mut sb) = *borrow {
                rebuild_menu_contents(&sb.menu, mtm, &mut sb.item_targets);
            }
        });
    }

    pub(super) fn install(
        initial: StatusBarDisplay,
        on_action: StatusActionHandler,
    ) -> Result<(), String> {
        let Some(mtm) = MainThreadMarker::new() else {
            return Err("install_status_bar 必须在 macOS 主线程调用".to_string());
        };
        *status_display_slot()
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = initial;
        *status_handler_slot()
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(on_action);

        let already = INSTALLED_STATUS_BAR.with(|c| c.borrow().is_some());
        if already {
            refresh_installed_status_menu_on_main_thread();
            return Ok(());
        }

        // SAFETY: 在 macOS 主线程通过 `NSStatusBar.systemStatusBar` 创建并持有 `NSStatusItem` 与 `NSMenu`。
        unsafe {
            let sb_cls = AnyClass::get(cstr!("NSStatusBar"))
                .ok_or_else(|| "找不到 NSStatusBar 类".to_string())?;
            let menu_cls =
                AnyClass::get(cstr!("NSMenu")).ok_or_else(|| "找不到 NSMenu 类".to_string())?;
            let sys_bar: *mut AnyObject = msg_send![sb_cls, systemStatusBar];
            if sys_bar.is_null() {
                return Err("NSStatusBar.systemStatusBar 返回空".to_string());
            }
            // NSVariableStatusItemLength = -1.0
            let raw_item: *mut AnyObject = msg_send![sys_bar, statusItemWithLength: -1.0_f64];
            let Some(status_item) = Retained::retain(raw_item) else {
                return Err("创建 NSStatusItem 失败".to_string());
            };

            let button: *mut AnyObject = msg_send![&*status_item, button];
            if !button.is_null() {
                let mut icon_applied = false;
                if let (Some(data_cls), Some(img_cls)) = (
                    AnyClass::get(cstr!("NSData")),
                    AnyClass::get(cstr!("NSImage")),
                ) {
                    let data_ptr: *mut AnyObject = msg_send![
                        data_cls,
                        dataWithBytes: TRAY_ICON_PNG.as_ptr().cast::<c_void>(),
                        length: TRAY_ICON_PNG.len()
                    ];
                    if !data_ptr.is_null() {
                        let alloc_img: *mut AnyObject = msg_send![img_cls, alloc];
                        let raw_img: *mut AnyObject = msg_send![alloc_img, initWithData: data_ptr];
                        if let Some(img) = Retained::from_raw(raw_img) {
                            let _: () = msg_send![&*img, setTemplate: true];
                            let size = objc2_core_foundation::CGSize::new(18.0, 18.0);
                            let _: () = msg_send![&*img, setSize: size];
                            let _: () = msg_send![button, setImage: &*img];
                            icon_applied = true;
                        }
                    }
                }
                if !icon_applied {
                    if let Some(fallback_title) = make_ns_string("RC") {
                        let _: () = msg_send![button, setTitle: &*fallback_title];
                    }
                }
                if let Some(tooltip) = make_ns_string("RabbitControl") {
                    let _: () = msg_send![button, setToolTip: &*tooltip];
                }
            }

            let empty_title = make_ns_string("").ok_or_else(|| "构造菜单标题失败".to_string())?;
            let raw_menu: *mut AnyObject = msg_send![menu_cls, alloc];
            let raw_menu: *mut AnyObject = msg_send![raw_menu, initWithTitle: &*empty_title];
            let Some(menu) = Retained::from_raw(raw_menu) else {
                return Err("创建状态栏 NSMenu 失败".to_string());
            };
            let _: () = msg_send![&*menu, setAutoenablesItems: false];

            let delegate_target = StatusBarTarget::new(mtm, TargetTag::WillOpen);
            let _: () = msg_send![&*menu, setDelegate: &*delegate_target];

            let mut item_targets = Vec::new();
            rebuild_menu_contents(&menu, mtm, &mut item_targets);
            let _: () = msg_send![&*status_item, setMenu: &*menu];

            INSTALLED_STATUS_BAR.with(|c| {
                *c.borrow_mut() = Some(InstalledStatusBar {
                    status_item,
                    menu,
                    delegate_target,
                    item_targets,
                });
            });
        }

        let _ =
            INSTALLED_STATUS_BAR.with(|c| c.borrow().as_ref().map(|s| s.delegate_target.clone()));
        Ok(())
    }

    pub(super) fn remove() {
        if MainThreadMarker::new().is_none() {
            return;
        }
        INSTALLED_STATUS_BAR.with(|cell| {
            let prev = cell.borrow_mut().take();
            if let Some(sb) = prev {
                // SAFETY: 主线程从 `systemStatusBar` 移除已持有的 `NSStatusItem`。
                unsafe {
                    if let Some(sb_cls) = AnyClass::get(cstr!("NSStatusBar")) {
                        let sys_bar: *mut AnyObject = msg_send![sb_cls, systemStatusBar];
                        if !sys_bar.is_null() {
                            let _: () = msg_send![sys_bar, removeStatusItem: &*sb.status_item];
                        }
                    }
                }
            }
        });
    }

    pub(super) fn init_accessory_app(on_reopen: Arc<dyn Fn() + Send + Sync>) -> Result<(), String> {
        let Some(mtm) = MainThreadMarker::new() else {
            return Err(
                "init_accessory_app_with_reopen_handler 必须在 macOS 主线程调用".to_string(),
            );
        };
        // SAFETY: 必须在访问 NSStatusBar 之前把 NSApplication 设为 Accessory（不占 Dock 图标），
        // 并安装 Reopen Delegate 拦截系统发往同 Bundle 的激活事件转交真正的前台 GUI。
        unsafe {
            let app_cls = AnyClass::get(cstr!("NSApplication"))
                .ok_or_else(|| "找不到 NSApplication 类".to_string())?;
            let app: *mut AnyObject = msg_send![app_cls, sharedApplication];
            if app.is_null() {
                return Err("NSApplication.sharedApplication 为空".to_string());
            }
            // NSApplicationActivationPolicyAccessory = 1（仅展示顶部菜单栏，不占 Dock 栏）
            let _: bool = msg_send![app, setActivationPolicy: 1_isize];
            let delegate = AgentAppDelegate::new(mtm, on_reopen);
            let _: () = msg_send![app, setDelegate: &*delegate];
            INSTALLED_AGENT_DELEGATE.with(|slot| {
                *slot.borrow_mut() = Some(delegate);
            });
            if !ACCESSORY_APP_LAUNCHED.with(Cell::get) {
                let _: () = msg_send![app, finishLaunching];
                ACCESSORY_APP_LAUNCHED.with(|flag| flag.set(true));
            }
        }
        Ok(())
    }

    pub(super) fn run_accessory_event_loop(
        stop_flag: &std::sync::atomic::AtomicBool,
        mut on_tick: impl FnMut(),
    ) -> Result<(), String> {
        if MainThreadMarker::new().is_none() {
            return Err("run_agent_app_loop 必须在 macOS 主线程调用".to_string());
        }
        // SAFETY: 主线程初始化无 Dock 图标的 Accessory `NSApplication` 并短周期泵送事件。
        unsafe {
            let app_cls = AnyClass::get(cstr!("NSApplication"))
                .ok_or_else(|| "找不到 NSApplication 类".to_string())?;
            let date_cls =
                AnyClass::get(cstr!("NSDate")).ok_or_else(|| "找不到 NSDate 类".to_string())?;
            let app: *mut AnyObject = msg_send![app_cls, sharedApplication];
            if app.is_null() {
                return Err("NSApplication.sharedApplication 为空".to_string());
            }
            // NSApplicationActivationPolicyAccessory = 1（仅展示顶部菜单栏，不占 Dock 栏）
            let _: bool = msg_send![app, setActivationPolicy: 1_isize];
            if !ACCESSORY_APP_LAUNCHED.with(Cell::get) {
                let _: () = msg_send![app, finishLaunching];
                ACCESSORY_APP_LAUNCHED.with(|flag| flag.set(true));
            }

            let mode = make_ns_string("kCFRunLoopDefaultMode")
                .ok_or_else(|| "构造 NSDefaultRunLoopMode 失败".to_string())?;
            while !stop_flag.load(std::sync::atomic::Ordering::Acquire) {
                objc2::rc::autoreleasepool(|_| {
                    let until: *mut AnyObject =
                        msg_send![date_cls, dateWithTimeIntervalSinceNow: 0.2_f64];
                    loop {
                        let event: *mut AnyObject = msg_send![
                            app,
                            nextEventMatchingMask: u64::MAX,
                            untilDate: until,
                            inMode: &*mode,
                            dequeue: true
                        ];
                        if event.is_null() {
                            break;
                        }
                        let _: () = msg_send![app, sendEvent: event];
                        let _: () = msg_send![app, updateWindows];
                        if stop_flag.load(std::sync::atomic::Ordering::Acquire) {
                            break;
                        }
                    }
                    on_tick();
                });
            }
        }
        Ok(())
    }

    pub(super) fn activate_app_and_unhide() {
        if MainThreadMarker::new().is_none() {
            return;
        }
        // SAFETY: 主线程取消隐藏并前置当前 macOS 应用，确保隐藏或后台态主窗口立即可见。
        unsafe {
            let Some(app_cls) = AnyClass::get(cstr!("NSApplication")) else {
                return;
            };
            let app: *mut AnyObject = msg_send![app_cls, sharedApplication];
            if app.is_null() {
                return;
            }
            let nil: *const AnyObject = std::ptr::null();
            let _: () = msg_send![app, unhide: nil];
            let _: () = msg_send![app, activateIgnoringOtherApps: true];
        }
    }
}

/// 在后台 Agent 主线程先将 `NSApplication` 置为无 Dock 图标的 Accessory 模式并安装 Reopen 转发委托。
///
/// 必须在调用 [`install_status_bar`] 之前执行，避免 `NSStatusBar` 隐式以 `Foreground` 签到在 Dock 留下空图标。
#[cfg(target_os = "macos")]
pub fn init_accessory_app_with_reopen_handler(
    on_reopen: Arc<dyn Fn() + Send + Sync>,
) -> Result<(), String> {
    status_bar_macos::init_accessory_app(on_reopen)
}

/// 非 macOS 平台占位实现。
#[cfg(not(target_os = "macos"))]
pub fn init_accessory_app_with_reopen_handler(
    _on_reopen: Arc<dyn Fn() + Send + Sync>,
) -> Result<(), String> {
    Ok(())
}

/// 在 macOS 主线程取消隐藏并激活当前应用至最前（供显示主窗口时调用）。
#[cfg(target_os = "macos")]
pub fn activate_app_and_unhide() {
    status_bar_macos::activate_app_and_unhide();
}

/// 非 macOS 平台占位实现。
#[cfg(not(target_os = "macos"))]
pub fn activate_app_and_unhide() {}

/// 在 macOS 主线程安装顶部菜单栏 `NSStatusItem` 图标。
#[cfg(target_os = "macos")]
pub fn install_status_bar(
    initial: StatusBarDisplay,
    on_action: Arc<dyn Fn(StatusBarAction) + Send + Sync>,
) -> Result<(), String> {
    status_bar_macos::install(initial, on_action)
}

/// 非 macOS 平台占位实现：保存展示状态并直接返回 `Ok(())`。
#[cfg(not(target_os = "macos"))]
pub fn install_status_bar(
    initial: StatusBarDisplay,
    on_action: Arc<dyn Fn(StatusBarAction) + Send + Sync>,
) -> Result<(), String> {
    *status_display_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = initial;
    *status_handler_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = Some(on_action);
    Ok(())
}

/// 更新顶部菜单栏菜单展示内容（线程安全；主线程调用时会立即刷新菜单）。
pub fn update_status_bar(display: StatusBarDisplay) {
    *status_display_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = display;
    #[cfg(target_os = "macos")]
    status_bar_macos::refresh_installed_status_menu_on_main_thread();
}

/// 卸载顶部菜单栏 `NSStatusItem` 图标。
pub fn remove_status_bar() {
    #[cfg(target_os = "macos")]
    status_bar_macos::remove();
}

/// 在后台 Aqua Agent 进程中运行无 Dock 图标的 `NSApplication` 主事件循环直至 `stop_flag` 置位。
#[cfg(target_os = "macos")]
pub fn run_agent_app_loop(
    stop_flag: &std::sync::atomic::AtomicBool,
    on_tick: impl FnMut(),
) -> Result<(), String> {
    status_bar_macos::run_accessory_event_loop(stop_flag, on_tick)
}

/// 在非 macOS 平台上轮询等待 `stop_flag` 置位（供辅助二进制编译兼容）。
#[cfg(not(target_os = "macos"))]
pub fn run_agent_app_loop(
    stop_flag: &std::sync::atomic::AtomicBool,
    mut on_tick: impl FnMut(),
) -> Result<(), String> {
    while !stop_flag.load(std::sync::atomic::Ordering::Acquire) {
        on_tick();
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_controller_menu_label_renders_owner_assist_modes_and_fallbacks() {
        let base = rc_client_core::host_bridge::ActiveControllerSession {
            session_id: "s1".to_string(),
            controller_device_id: "604928235".to_string(),
            controller_device_name: "Alice MacBook".to_string(),
            controller_os: "macos".to_string(),
            is_owner: true,
            mode: "remote_control".to_string(),
            connected_at_ms: 1_760_000_000_000,
        };
        assert_eq!(
            format_controller_menu_label(&base),
            "Alice MacBook · 本人 · 远控"
        );

        let watch = rc_client_core::host_bridge::ActiveControllerSession {
            controller_device_name: "  ".to_string(),
            is_owner: false,
            mode: "watch_only".to_string(),
            ..base.clone()
        };
        assert_eq!(
            format_controller_menu_label(&watch),
            "设备 604928235 · 协助 · 仅观看"
        );

        let tools = rc_client_core::host_bridge::ActiveControllerSession {
            controller_device_name: String::new(),
            controller_device_id: String::new(),
            is_owner: false,
            mode: "tools".to_string(),
            ..base
        };
        assert_eq!(
            format_controller_menu_label(&tools),
            "未知控制端 · 协助 · 工具箱"
        );
    }
}
