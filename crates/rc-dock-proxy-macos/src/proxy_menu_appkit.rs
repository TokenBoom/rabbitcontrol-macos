//! 代理进程原生顶部系统菜单栏（`NSApp.mainMenu`）构建与动作分发。
//!
//! 菜单结构（UX-P0-4）：
//! - 应用菜单（`<AppName>`）：
//!   - `"打开 RabbitControl 主面板"` -> `ProxyToParentControl::OpenMainPanel`
//!   - `"静音/取消静音远端音频"` -> `ProxyToParentControl::ToggleAudioMute`
//!   - 分隔线
//!   - `"隐藏"`（`Cmd+H`）-> 本地 `hide:`
//!   - `"断开此应用镜像"`（`Cmd+Q`）-> 本地优雅退出代理，绝不退出远端应用
//!   - `"退出远端应用"`（`Opt+Cmd+Q`）-> `ProxyToParentControl::QuitRemoteApp`（受只读门禁保护）
//! - 窗口菜单（`"窗口"`）：
//!   - `"最小化"`（`Cmd+M`）-> `performMiniaturize:`
//!   - `"缩放"` -> `performZoom:`
//!   - `"显示全部窗口"` -> 取消最小化并置前全部本地代理窗口

#![cfg(target_os = "macos")]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol};
use objc2::{define_class, msg_send, sel, DefinedClass, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{NSApplication, NSEventModifierFlags, NSMenu, NSMenuItem};
use objc2_foundation::NSString;

use crate::ipc::{DockProxyIpcClient, ProxyToParentControl};
use crate::proxy_window::request_proxy_app_terminate;

/// 代理菜单动作目标持有状态（无 `RefCell`，完全防重入）。
pub(crate) struct ProxyMenuTargetIvars {
    ipc: Arc<DockProxyIpcClient>,
    watch_only: Arc<AtomicBool>,
    show_all_cb: Box<dyn Fn()>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "RcDockProxyMenuTarget"]
    #[ivars = ProxyMenuTargetIvars]
    pub(crate) struct ProxyMenuTarget;

    unsafe impl NSObjectProtocol for ProxyMenuTarget {}

    impl ProxyMenuTarget {
        #[unsafe(method(onOpenMainPanel:))]
        fn on_open_main_panel(&self, _sender: Option<&AnyObject>) {
            self.ivars()
                .ipc
                .send_control(&ProxyToParentControl::OpenMainPanel);
        }

        #[unsafe(method(onToggleAudioMute:))]
        fn on_toggle_audio_mute(&self, _sender: Option<&AnyObject>) {
            self.ivars()
                .ipc
                .send_control(&ProxyToParentControl::ToggleAudioMute);
        }

        #[unsafe(method(onEnablePrivacyScreen:))]
        fn on_enable_privacy_screen(&self, _sender: Option<&AnyObject>) {
            if !self.ivars().watch_only.load(Ordering::Acquire) {
                self.ivars()
                    .ipc
                    .send_control(&ProxyToParentControl::SetPrivacyMode {
                        mode: "privacy".to_string(),
                    });
            }
        }

        #[unsafe(method(onEnableBlackPrivacy:))]
        fn on_enable_black_privacy(&self, _sender: Option<&AnyObject>) {
            if !self.ivars().watch_only.load(Ordering::Acquire) {
                self.ivars()
                    .ipc
                    .send_control(&ProxyToParentControl::SetPrivacyMode {
                        mode: "black".to_string(),
                    });
            }
        }

        #[unsafe(method(onDisablePrivacy:))]
        fn on_disable_privacy(&self, _sender: Option<&AnyObject>) {
            if !self.ivars().watch_only.load(Ordering::Acquire) {
                self.ivars()
                    .ipc
                    .send_control(&ProxyToParentControl::SetPrivacyMode {
                        mode: "off".to_string(),
                    });
            }
        }

        #[unsafe(method(onToggleLockOnExit:))]
        fn on_toggle_lock_on_exit(&self, _sender: Option<&AnyObject>) {
            if !self.ivars().watch_only.load(Ordering::Acquire) {
                self.ivars()
                    .ipc
                    .send_control(&ProxyToParentControl::ToggleLockOnExit);
            }
        }

        #[unsafe(method(onLockRemoteScreenNow:))]
        fn on_lock_remote_screen_now(&self, _sender: Option<&AnyObject>) {
            if !self.ivars().watch_only.load(Ordering::Acquire) {
                self.ivars()
                    .ipc
                    .send_control(&ProxyToParentControl::LockRemoteScreenNow);
            }
        }

        #[unsafe(method(onDetachProxyApp:))]
        fn on_detach_proxy_app(&self, _sender: Option<&AnyObject>) {
            // Cmd+Q 仅断开本地镜像代理进程，绝不向远端下发退出应用指令。
            request_proxy_app_terminate();
        }

        #[unsafe(method(onQuitRemoteApp:))]
        fn on_quit_remote_app(&self, _sender: Option<&AnyObject>) {
            if !self.ivars().watch_only.load(Ordering::Acquire) {
                self.ivars()
                    .ipc
                    .send_control(&ProxyToParentControl::QuitRemoteApp);
            }
        }

        #[unsafe(method(onShowAllWindows:))]
        fn on_show_all_windows(&self, _sender: Option<&AnyObject>) {
            (self.ivars().show_all_cb)();
        }
    }
);

impl ProxyMenuTarget {
    fn new(
        mtm: MainThreadMarker,
        ipc: Arc<DockProxyIpcClient>,
        watch_only: Arc<AtomicBool>,
        show_all_cb: Box<dyn Fn()>,
    ) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(ProxyMenuTargetIvars {
            ipc,
            watch_only,
            show_all_cb,
        });
        // SAFETY: 继承自 `NSObject`，主线程调用标准 `init`。
        unsafe { msg_send![super(this), init] }
    }
}

fn make_menu_item(
    mtm: MainThreadMarker,
    title: &str,
    action: Option<objc2::runtime::Sel>,
    key_equiv: &str,
    modifiers: Option<NSEventModifierFlags>,
    target: Option<&AnyObject>,
) -> Retained<NSMenuItem> {
    let ns_title = NSString::from_str(title);
    let ns_key = NSString::from_str(key_equiv);
    // SAFETY: 位于主线程，`initWithTitle:action:keyEquivalent:` 参数合法。
    let item = unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(
            NSMenuItem::alloc(mtm),
            &ns_title,
            action,
            &ns_key,
        )
    };
    if let Some(mods) = modifiers {
        item.setKeyEquivalentModifierMask(mods);
    }
    if let Some(t) = target {
        // SAFETY: 调用方保证返回的 `ProxyMenuTarget` 在整个 `NSApplication::run` 周期内保持强引用存活。
        unsafe {
            item.setTarget(Some(t));
        }
    }
    item
}

/// 在代理进程启动期安装原生 macOS `NSApp.mainMenu`（应用菜单 + 窗口菜单），
/// 返回必须由调用方持续强持有的动作目标句柄。
pub(crate) fn install_proxy_main_menu(
    mtm: MainThreadMarker,
    app: &NSApplication,
    ipc: Arc<DockProxyIpcClient>,
    watch_only: Arc<AtomicBool>,
    app_display_name: &str,
    show_all_cb: Box<dyn Fn()>,
) -> Retained<ProxyMenuTarget> {
    let target = ProxyMenuTarget::new(mtm, ipc, watch_only, show_all_cb);
    let target_obj: &AnyObject = target.as_ref();

    let main_menu = NSMenu::new(mtm);

    // 1. 应用菜单（<AppName>）
    let display = if app_display_name.trim().is_empty() {
        "RabbitControl"
    } else {
        app_display_name.trim()
    };
    let app_menu_item = NSMenuItem::new(mtm);
    let app_menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str(display));

    app_menu.addItem(&make_menu_item(
        mtm,
        "打开 RabbitControl 主面板",
        Some(sel!(onOpenMainPanel:)),
        "",
        None,
        Some(target_obj),
    ));
    app_menu.addItem(&make_menu_item(
        mtm,
        "静音/取消静音远端音频",
        Some(sel!(onToggleAudioMute:)),
        "",
        None,
        Some(target_obj),
    ));
    let sec_menu_item = NSMenuItem::new(mtm);
    sec_menu_item.setTitle(&NSString::from_str("被控端安全设置"));
    let sec_menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str("被控端安全设置"));
    sec_menu.addItem(&make_menu_item(
        mtm,
        "开启隐私屏保",
        Some(sel!(onEnablePrivacyScreen:)),
        "",
        None,
        Some(target_obj),
    ));
    sec_menu.addItem(&make_menu_item(
        mtm,
        "开启黑屏防窥",
        Some(sel!(onEnableBlackPrivacy:)),
        "",
        None,
        Some(target_obj),
    ));
    sec_menu.addItem(&make_menu_item(
        mtm,
        "关闭防窥模式",
        Some(sel!(onDisablePrivacy:)),
        "",
        None,
        Some(target_obj),
    ));
    sec_menu.addItem(&NSMenuItem::separatorItem(mtm));
    sec_menu.addItem(&make_menu_item(
        mtm,
        "切换断开后自动锁屏",
        Some(sel!(onToggleLockOnExit:)),
        "",
        None,
        Some(target_obj),
    ));
    sec_menu.addItem(&make_menu_item(
        mtm,
        "立即锁定被控端屏幕",
        Some(sel!(onLockRemoteScreenNow:)),
        "",
        None,
        Some(target_obj),
    ));
    sec_menu_item.setSubmenu(Some(&sec_menu));
    app_menu.addItem(&sec_menu_item);
    app_menu.addItem(&NSMenuItem::separatorItem(mtm));
    app_menu.addItem(&make_menu_item(
        mtm,
        "隐藏",
        Some(sel!(hide:)),
        "h",
        Some(NSEventModifierFlags::Command),
        None,
    ));
    app_menu.addItem(&make_menu_item(
        mtm,
        "断开此应用镜像",
        Some(sel!(onDetachProxyApp:)),
        "q",
        Some(NSEventModifierFlags::Command),
        Some(target_obj),
    ));
    app_menu.addItem(&make_menu_item(
        mtm,
        "退出远端应用",
        Some(sel!(onQuitRemoteApp:)),
        "q",
        Some(NSEventModifierFlags::Option | NSEventModifierFlags::Command),
        Some(target_obj),
    ));
    app_menu_item.setSubmenu(Some(&app_menu));
    main_menu.addItem(&app_menu_item);

    // 2. 窗口菜单（"窗口"）
    let win_menu_item = NSMenuItem::new(mtm);
    let win_menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str("窗口"));
    win_menu.addItem(&make_menu_item(
        mtm,
        "最小化",
        Some(sel!(performMiniaturize:)),
        "m",
        Some(NSEventModifierFlags::Command),
        None,
    ));
    win_menu.addItem(&make_menu_item(
        mtm,
        "缩放",
        Some(sel!(performZoom:)),
        "",
        None,
        None,
    ));
    win_menu.addItem(&make_menu_item(
        mtm,
        "显示全部窗口",
        Some(sel!(onShowAllWindows:)),
        "",
        None,
        Some(target_obj),
    ));
    win_menu_item.setSubmenu(Some(&win_menu));
    main_menu.addItem(&win_menu_item);

    app.setMainMenu(Some(&main_menu));
    app.setWindowsMenu(Some(&win_menu));
    target
}
