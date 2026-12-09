//! macOS 原生 `NSApplication(.regular)` + `NSWindow` + `WindowVideoPipeline` 代理运行时入口与委托。
//!
//! 严格遵守 RefCell 安全红线（Rust 2021）：绝不在任何 AppKit 调用或 `WindowVideoPipeline::spawn_with_options`
//! 期间持有 `RefCell::borrow()` / `borrow_mut()`。

#![cfg(target_os = "macos")]

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU8};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use block2::RcBlock;
use objc2::rc::{autoreleasepool, Retained};
use objc2::runtime::{NSObjectProtocol, ProtocolObject};
use objc2::{define_class, msg_send, AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSApplicationDelegate, NSColor, NSImage,
    NSScreen, NSWindow, NSWindowButton, NSWindowCollectionBehavior, NSWindowDelegate,
    NSWindowStyleMask, NSWindowTitleVisibility,
};
use objc2_core_foundation::CGSize;
use objc2_foundation::{NSData, NSNotification, NSOperationQueue};
use rc_client_core::display_ctrl::WindowContentInset;

use crate::chrome_bar_appkit::ProxyContainerView;
use crate::drag_drop_appkit::drag_out_runtime;
use crate::ime_view_appkit::ProxyInteractiveView;
use crate::ipc::{
    DockProxyIpcClient, EncodedVideoPacket, IpcClientCallbacks, ParentToProxyControl,
    ProxySecurityState, ProxyToParentControl,
};
use crate::proxy_main::cleanup_wrapper_dir_safely;
use crate::proxy_menu_appkit::install_proxy_main_menu;
use crate::proxy_window::{
    compute_normal_video_size_from_content, request_proxy_app_terminate, Rect2D, ResizeGuardState,
    WindowLevelKind, NORMAL_WINDOW_MIN_CONTENT_WIDTH_PT, NORMAL_WINDOW_MIN_VIDEO_HEIGHT_PT,
    REMOTE_TOP_BAR_HEIGHT_PT,
};
use crate::proxy_window_ops_appkit::{
    handle_parent_control_on_main, schedule_aspect_snap, sync_child_popovers_for_parent,
};
use crate::window_pipeline::{EarlyVideoCache, WindowVideoPipeline};

pub(crate) type SharedManager = Rc<RefCell<ManagerState>>;
pub(crate) type WindowPipelineSlot = Arc<Mutex<Option<WindowVideoPipeline>>>;
pub(crate) type EarlyVideoMap = Arc<Mutex<EarlyVideoCache>>;
pub(crate) type WindowPipelineMap = Arc<Mutex<VideoRoutingState>>;

pub(crate) struct VideoRoutingState {
    pub(crate) pipelines: HashMap<u32, WindowPipelineSlot>,
    pub(crate) early_video: EarlyVideoMap,
}

pub(crate) struct PopoverPlacement {
    pub(crate) parent_window_id: u32,
    pub(crate) rel_x: f64,
    pub(crate) rel_y: f64,
    pub(crate) fallback_size: (f64, f64),
    pub(crate) content_inset: Option<WindowContentInset>,
}

pub(crate) struct ManagedWindow {
    pub(crate) window_id: u32,
    pub(crate) stream_id: Arc<AtomicU8>,
    pub(crate) window: Retained<NSWindow>,
    pub(crate) container: Retained<ProxyContainerView>,
    pub(crate) view: Retained<ProxyInteractiveView>,
    pub(crate) _delegate: Retained<RcProxyWindowDelegate>,
    pub(crate) level_kind: WindowLevelKind,
    pub(crate) is_native_menu: bool,
    pub(crate) last_applied_inset: Option<WindowContentInset>,
    pub(crate) resizable: bool,
    pub(crate) z_order: i32,
    pub(crate) popover: Option<PopoverPlacement>,
    pub(crate) resize_guard: ResizeGuardState,
    pub(crate) closing_programmatically: bool,
    pub(crate) has_auto_sized: bool,
    pub(crate) last_remote_minimized: bool,
}

pub(crate) struct ManagerState {
    pub(crate) ipc: Arc<DockProxyIpcClient>,
    pub(crate) app_display_name: String,
    pub(crate) windows: HashMap<u32, ManagedWindow>,
    pub(crate) pipelines: WindowPipelineMap,
    pub(crate) wrapper_dir: Option<PathBuf>,
    pub(crate) watch_only: bool,
    pub(crate) watch_only_atomic: Arc<AtomicBool>,
    pub(crate) audio_muted: bool,
    pub(crate) reconnecting: Option<(u32, u32)>,
    pub(crate) host_screen_locked: bool,
    pub(crate) security_state: ProxySecurityState,
    pub(crate) sent_first_window_shown: bool,
    pub(crate) cleaned_up: bool,
}

thread_local! {
    pub(crate) static ACTIVE_MANAGER: RefCell<Option<SharedManager>> = const { RefCell::new(None) };
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

pub(crate) fn normal_window_style(resizable: bool) -> NSWindowStyleMask {
    let mut style = NSWindowStyleMask::Titled
        | NSWindowStyleMask::Closable
        | NSWindowStyleMask::Miniaturizable
        | NSWindowStyleMask::FullSizeContentView;
    if resizable {
        style |= NSWindowStyleMask::Resizable;
    }
    style
}

pub(crate) fn normal_window_bg_color() -> Retained<NSColor> {
    NSColor::colorWithSRGBRed_green_blue_alpha(0.11, 0.12, 0.14, 0.96)
}

/// 配置 Plan-A 原生标题栏：透明背景、隐藏系统文字，但**保留并显示**原生红黄绿三灯与 Sequoia Window Tiling。
pub(crate) fn configure_normal_window_chrome(win: &NSWindow, resizable: bool) {
    win.setTitleVisibility(NSWindowTitleVisibility::Hidden);
    win.setTitlebarAppearsTransparent(true);
    for btn_kind in [
        NSWindowButton::CloseButton,
        NSWindowButton::MiniaturizeButton,
        NSWindowButton::ZoomButton,
    ] {
        if let Some(btn) = win.standardWindowButton(btn_kind) {
            btn.setHidden(false);
        }
    }
    if resizable {
        win.setContentMinSize(CGSize::new(
            NORMAL_WINDOW_MIN_CONTENT_WIDTH_PT,
            NORMAL_WINDOW_MIN_VIDEO_HEIGHT_PT + REMOTE_TOP_BAR_HEIGHT_PT,
        ));
    }
    win.setCollectionBehavior(
        NSWindowCollectionBehavior::FullScreenPrimary
            | NSWindowCollectionBehavior::FullScreenAllowsTiling,
    );
}

pub(crate) fn hide_all_traffic_lights(win: &NSWindow) {
    win.setTitleVisibility(NSWindowTitleVisibility::Hidden);
    win.setTitlebarAppearsTransparent(true);
    for btn_kind in [
        NSWindowButton::CloseButton,
        NSWindowButton::MiniaturizeButton,
        NSWindowButton::ZoomButton,
    ] {
        if let Some(btn) = win.standardWindowButton(btn_kind) {
            btn.setHidden(true);
        }
    }
}

pub(crate) fn activate_self_app(app: &NSApplication) {
    // SAFETY: 运行期通过 `respondsToSelector:` 探测 macOS 14+ `activate`，避免旧系统抛异常。
    unsafe {
        let sel = objc2::sel!(activate);
        let supported: objc2::runtime::Bool = msg_send![app, respondsToSelector: sel];
        if supported.as_bool() {
            let _: () = msg_send![app, activate];
        }
    }
    #[allow(deprecated)]
    app.activateIgnoringOtherApps(true);
}

pub(crate) fn visible_screen_rect_for(
    win: Option<&NSWindow>,
    mtm: MainThreadMarker,
) -> Option<Rect2D> {
    let screen = win
        .and_then(|w| w.screen())
        .or_else(|| NSScreen::mainScreen(mtm))?;
    let vf = screen.visibleFrame();
    Some(Rect2D::new(
        vf.origin.x,
        vf.origin.y,
        vf.size.width,
        vf.size.height,
    ))
}

pub(crate) fn drop_window_pipeline(pipelines: &WindowPipelineMap, wid: u32) {
    let slot_opt = {
        let mut routes = pipelines.lock().unwrap_or_else(|e| e.into_inner());
        routes
            .early_video
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(wid);
        routes.pipelines.remove(&wid)
    };
    if let Some(slot) = slot_opt {
        let pipe_opt = slot.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(pipe) = pipe_opt {
            pipe.drop_in_background();
        }
    }
}

pub(crate) struct FocusWindowEntry {
    pub(crate) window: Retained<NSWindow>,
    pub(crate) view: Retained<ProxyInteractiveView>,
    pub(crate) kind: WindowLevelKind,
    pub(crate) z_order: i32,
    pub(crate) window_id: u32,
}

pub(crate) fn show_and_deminiaturize_all_windows(
    mtm: MainThreadMarker,
    manager: &SharedManager,
) -> bool {
    let mut entries: Vec<FocusWindowEntry> = {
        let mgr = manager.borrow();
        mgr.windows
            .values()
            .map(|w| FocusWindowEntry {
                window: w.window.clone(),
                view: w.view.clone(),
                kind: w.level_kind,
                z_order: w.z_order,
                window_id: w.window_id,
            })
            .collect()
    };
    if entries.is_empty() {
        return false;
    }
    entries.sort_by_key(|e| (e.z_order, e.window_id));
    let app = NSApplication::sharedApplication(mtm);
    activate_self_app(&app);
    for entry in entries {
        if entry.window.isMiniaturized() {
            entry.window.deminiaturize(None);
        }
        if entry.kind == WindowLevelKind::Normal {
            entry.window.makeKeyAndOrderFront(None);
            let _ = entry.window.makeFirstResponder(Some(&entry.view));
        } else {
            entry.window.orderFront(None);
        }
    }
    true
}

pub(crate) fn cleanup_proxy_session(manager: &SharedManager) {
    let (ipc, wrapper_dir, removed_windows, pipelines) = {
        let mut mgr = manager.borrow_mut();
        if mgr.cleaned_up {
            return;
        }
        mgr.cleaned_up = true;
        let removed: Vec<ManagedWindow> = mgr.windows.drain().map(|(_, w)| w).collect();
        (
            Arc::clone(&mgr.ipc),
            mgr.wrapper_dir.clone(),
            removed,
            Arc::clone(&mgr.pipelines),
        )
    };

    for w in &removed_windows {
        w.view.release_all_pressed_inputs();
        w.window.setDelegate(None);
    }

    let all_slots: Vec<WindowPipelineSlot> = {
        let mut routes = pipelines.lock().unwrap_or_else(|e| e.into_inner());
        routes
            .early_video
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        routes.pipelines.drain().map(|(_, s)| s).collect()
    };
    let mut pipes_to_reap = Vec::with_capacity(all_slots.len());
    for slot in all_slots {
        let pipe_opt = slot.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(pipe) = pipe_opt {
            pipe.request_stop_nonblocking();
            pipes_to_reap.push(pipe);
        }
    }
    for pipe in pipes_to_reap {
        pipe.drop_in_background();
    }
    for w in removed_windows {
        w.window.close();
    }
    ipc.send_control(&ProxyToParentControl::WillTerminate);
    ipc.flush_and_stop(Duration::from_millis(50));
    if let Some(dir) = &wrapper_dir {
        let _ = cleanup_wrapper_dir_safely(dir);
    }
    ACTIVE_MANAGER.with(|cell| {
        *cell.borrow_mut() = None;
    });
}

struct AppDelegateIvars {
    manager: SharedManager,
}

define_class!(
    #[unsafe(super(objc2::runtime::NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "RcDockProxyAppDelegate"]
    #[ivars = AppDelegateIvars]
    struct RcProxyAppDelegate;

    unsafe impl NSObjectProtocol for RcProxyAppDelegate {}

    unsafe impl NSApplicationDelegate for RcProxyAppDelegate {
        #[unsafe(method(applicationWillTerminate:))]
        fn application_will_terminate(&self, _notification: &NSNotification) {
            cleanup_proxy_session(&self.ivars().manager);
        }

        #[unsafe(method(applicationShouldHandleReopen:hasVisibleWindows:))]
        fn application_should_handle_reopen(
            &self,
            _sender: &NSApplication,
            _has_visible_windows: bool,
        ) -> bool {
            if let Some(mtm) = MainThreadMarker::new() {
                if !show_and_deminiaturize_all_windows(mtm, &self.ivars().manager) {
                    let ipc = Arc::clone(&self.ivars().manager.borrow().ipc);
                    ipc.send_control(&ProxyToParentControl::ReopenRequested);
                }
            }
            false
        }
    }
);

impl RcProxyAppDelegate {
    fn new(mtm: MainThreadMarker, manager: SharedManager) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(AppDelegateIvars { manager });
        // SAFETY: 继承自 `NSObject`，在主线程调用标准 `init`。
        unsafe { msg_send![super(this), init] }
    }
}

pub(crate) struct WindowDelegateIvars {
    window_id: u32,
    manager: SharedManager,
}

define_class!(
    #[unsafe(super(objc2::runtime::NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "RcDockProxyWindowDelegate"]
    #[ivars = WindowDelegateIvars]
    pub(crate) struct RcProxyWindowDelegate;

    unsafe impl NSObjectProtocol for RcProxyWindowDelegate {}

    unsafe impl NSWindowDelegate for RcProxyWindowDelegate {
        #[unsafe(method(windowWillClose:))]
        fn window_will_close(&self, _notification: &NSNotification) {
            let wid = self.ivars().window_id;
            let (ipc, was_prog, has_remaining_normal, removed_parent, child_entries, pipelines) = {
                let mut mgr = self.ivars().manager.borrow_mut();
                let child_ids: Vec<u32> = mgr
                    .windows
                    .values()
                    .filter(|w| {
                        w.popover
                            .as_ref()
                            .is_some_and(|p| p.parent_window_id == wid)
                    })
                    .map(|w| w.window_id)
                    .collect();
                let removed = mgr.windows.remove(&wid);
                let was_prog = removed.as_ref().is_some_and(|w| w.closing_programmatically);
                let mut child_entries = Vec::with_capacity(child_ids.len());
                for cid in child_ids {
                    if let Some(mut cw) = mgr.windows.remove(&cid) {
                        cw.closing_programmatically = true;
                        child_entries.push(cw);
                    }
                }
                let has_remaining_normal = mgr
                    .windows
                    .values()
                    .any(|w| w.level_kind == WindowLevelKind::Normal);
                (
                    Arc::clone(&mgr.ipc),
                    was_prog,
                    has_remaining_normal,
                    removed,
                    child_entries,
                    Arc::clone(&mgr.pipelines),
                )
            };

            if let Some(parent) = &removed_parent {
                parent.view.release_all_pressed_inputs();
                parent.window.setDelegate(None);
            }
            drop_window_pipeline(&pipelines, wid);
            for cw in child_entries {
                cw.view.release_all_pressed_inputs();
                cw.window.setDelegate(None);
                drop_window_pipeline(&pipelines, cw.window_id);
                cw.window.close();
            }
            drop(removed_parent);

            if !was_prog {
                // Plan-A 红灯：仅分离本地镜像窗（`DetachWindow`），不直接关闭远端窗口；
                // 若关闭的是最后一个正常窗则优雅退出代理进程避免空壳残留 Dock。
                ipc.send_control(&ProxyToParentControl::DetachWindow { window_id: wid });
                if !has_remaining_normal {
                    request_proxy_app_terminate();
                }
            }
        }

        #[unsafe(method(windowDidBecomeKey:))]
        fn window_did_become_key(&self, _notification: &NSNotification) {
            let wid = self.ivars().window_id;
            let info = {
                let mgr = self.ivars().manager.borrow();
                mgr.windows.get(&wid).map(|w| {
                    (
                        Arc::clone(&mgr.ipc),
                        mgr.watch_only,
                        w.window.clone(),
                        w.view.clone(),
                        w.container.clone(),
                        w.level_kind,
                    )
                })
            };
            if let Some((ipc, watch_only, window, view, container, level_kind)) = info {
                view.sync_caps_lock_baseline_from_os();
                if level_kind == WindowLevelKind::Normal {
                    let _ = window.makeFirstResponder(Some(&view));
                }
                container.set_window_active(true);
                if !watch_only {
                    ipc.send_control(&ProxyToParentControl::FocusWindow { window_id: wid });
                }
            }
        }

        #[unsafe(method(windowDidResignKey:))]
        fn window_did_resign_key(&self, _notification: &NSNotification) {
            let wid = self.ivars().window_id;
            let info = {
                let mgr = self.ivars().manager.borrow();
                mgr.windows
                    .get(&wid)
                    .map(|w| (Arc::clone(&mgr.ipc), w.view.clone(), w.container.clone()))
            };
            if let Some((ipc, view, container)) = info {
                view.release_all_pressed_inputs();
                container.set_window_active(false);
                ipc.send_control(&ProxyToParentControl::BlurWindow { window_id: wid });
            }
        }

        #[unsafe(method(windowDidMove:))]
        fn window_did_move(&self, _notification: &NSNotification) {
            let wid = self.ivars().window_id;
            sync_child_popovers_for_parent(&self.ivars().manager, wid);
        }

        #[unsafe(method(windowWillStartLiveResize:))]
        fn window_will_start_live_resize(&self, _notification: &NSNotification) {
            let wid = self.ivars().window_id;
            let view_opt = {
                let mut mgr = self.ivars().manager.borrow_mut();
                if let Some(w) = mgr.windows.get_mut(&wid) {
                    if w.level_kind == WindowLevelKind::Normal {
                        w.resize_guard.on_start_live_resize();
                        Some(w.view.clone())
                    } else {
                        None
                    }
                } else {
                    None
                }
            };
            if let Some(view) = view_opt {
                view.set_live_resizing_gravity(true);
            }
        }

        #[unsafe(method(windowDidResize:))]
        fn window_did_resize(&self, _notification: &NSNotification) {
            let wid = self.ivars().window_id;
            sync_child_popovers_for_parent(&self.ivars().manager, wid);
            let container_opt = {
                let mgr = self.ivars().manager.borrow();
                if mgr.watch_only {
                    None
                } else {
                    mgr.windows
                        .get(&wid)
                        .filter(|w| w.level_kind == WindowLevelKind::Normal)
                        .map(|w| w.container.clone())
                }
            };
            let Some(container) = container_opt else {
                return;
            };
            let content_sz = container.bounds().size;
            let ipc_opt = {
                let mut mgr = self.ivars().manager.borrow_mut();
                if mgr.watch_only {
                    None
                } else if let Some(w) = mgr.windows.get_mut(&wid) {
                    if w.level_kind == WindowLevelKind::Normal
                        && w.resize_guard.should_send_live_resize(now_ms())
                    {
                        Some(Arc::clone(&mgr.ipc))
                    } else {
                        None
                    }
                } else {
                    None
                }
            };
            if let Some(ipc) = ipc_opt {
                let (width, height) =
                    compute_normal_video_size_from_content(content_sz.width, content_sz.height);
                ipc.send_control(&ProxyToParentControl::ResizeWindow {
                    window_id: wid,
                    width,
                    height,
                });
            }
        }

        #[unsafe(method(windowDidEndLiveResize:))]
        fn window_did_end_live_resize(&self, _notification: &NSNotification) {
            let wid = self.ivars().window_id;
            sync_child_popovers_for_parent(&self.ivars().manager, wid);
            let handles = {
                let mgr = self.ivars().manager.borrow();
                mgr.windows
                    .get(&wid)
                    .filter(|w| w.level_kind == WindowLevelKind::Normal)
                    .map(|w| (w.container.clone(), w.view.clone()))
            };
            let Some((container, view)) = handles else {
                return;
            };
            view.set_live_resizing_gravity(false);
            let content_sz = container.bounds().size;

            let ended = {
                let mut mgr = self.ivars().manager.borrow_mut();
                let watch_only = mgr.watch_only;
                let ipc = Arc::clone(&mgr.ipc);
                mgr.windows.get_mut(&wid).and_then(|w| {
                    if w.level_kind == WindowLevelKind::Normal {
                        let epoch = w.resize_guard.on_end_live_resize(now_ms());
                        Some((ipc, watch_only, epoch))
                    } else {
                        None
                    }
                })
            };
            if let Some((ipc, watch_only, epoch)) = ended {
                if !watch_only {
                    let (width, height) =
                        compute_normal_video_size_from_content(content_sz.width, content_sz.height);
                    ipc.send_control(&ProxyToParentControl::ResizeWindow {
                        window_id: wid,
                        width,
                        height,
                    });
                }
                schedule_aspect_snap(wid, epoch);
            }
        }
    }
);

impl RcProxyWindowDelegate {
    pub(crate) fn new(
        mtm: MainThreadMarker,
        window_id: u32,
        manager: SharedManager,
    ) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(WindowDelegateIvars { window_id, manager });
        // SAFETY: 继承自 `NSObject`，在主线程调用标准 `init`。
        unsafe { msg_send![super(this), init] }
    }
}

/// 运行 `--dock-proxy` 原生 macOS AppKit 会话直至父进程终止或 UDS 断开。
pub(crate) fn run_proxy_appkit_session(args: &crate::proxy_main::ProxyLaunchArgs) -> i32 {
    let Some(mtm) = MainThreadMarker::new() else {
        tracing::error!("rc-dock-proxy must run on main thread");
        return 1;
    };
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Regular);

    if let Some(icon_path) = &args.icon_path {
        if let Ok(bytes) = std::fs::read(icon_path) {
            let data = NSData::with_bytes(&bytes);
            if let Some(img) = NSImage::initWithData(NSImage::alloc(), &data) {
                // SAFETY: 位于主线程，`img` 为有效 `NSImage`。
                unsafe {
                    app.setApplicationIconImage(Some(&img));
                }
            }
        }
    }

    // 共享每窗视频管线路由表与早到视频帧有界缓存（5s TTL + 最多 16 窗，UDS 读线程直接喂帧，零主线程跳转）。
    let early_video_by_window: EarlyVideoMap = Arc::new(Mutex::new(EarlyVideoCache::new()));
    let pipelines_by_window: WindowPipelineMap = Arc::new(Mutex::new(VideoRoutingState {
        pipelines: HashMap::new(),
        early_video: Arc::clone(&early_video_by_window),
    }));
    let pipes_for_video = Arc::clone(&pipelines_by_window);
    let pipes_for_ctrl = Arc::clone(&pipelines_by_window);

    let callbacks = IpcClientCallbacks {
        on_video_packet: Some(Arc::new(move |pkt: EncodedVideoPacket| {
            let slot_opt = {
                let routes = pipes_for_video.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(slot) = routes.pipelines.get(&pkt.window_id).cloned() {
                    Some(slot)
                } else {
                    routes
                        .early_video
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(pkt);
                    return;
                }
            };
            if let Some(slot) = slot_opt {
                if let Some(pipe) = slot.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                    pipe.enqueue(pkt);
                }
            }
        })),
        on_control_message: Some(Arc::new(move |msg: ParentToProxyControl| {
            autoreleasepool(|_| {
                let pipes = Arc::clone(&pipes_for_ctrl);
                let block = RcBlock::new(move || {
                    let Some(mtm) = MainThreadMarker::new() else {
                        return;
                    };
                    let mgr_rc_opt = ACTIVE_MANAGER.with(|cell| cell.borrow().clone());
                    if let Some(mgr_rc) = mgr_rc_opt {
                        handle_parent_control_on_main(mtm, &mgr_rc, msg.clone(), &pipes);
                    }
                });
                let main_q = NSOperationQueue::mainQueue();
                // SAFETY: 控制消息派发到主线程执行 AppKit 状态更新。
                unsafe {
                    main_q.addOperationWithBlock(&block);
                }
            });
        })),
        on_disconnected: Some(Arc::new(|| {
            request_proxy_app_terminate();
        })),
    };

    let Ok(ipc_client) = DockProxyIpcClient::connect(
        &args.socket_path,
        args.app_key.clone(),
        args.generation,
        args.parent_exe_sha256.clone(),
        callbacks,
    ) else {
        return 1;
    };
    let ipc = Arc::new(ipc_client);

    let ipc_for_cancel = Arc::clone(&ipc);
    drag_out_runtime().set_cancel_callback(Arc::new(move |blob_id| {
        ipc_for_cancel.send_control(&ProxyToParentControl::CancelIncomingDrop { blob_id });
    }));

    let watch_only_atomic = Arc::new(AtomicBool::new(false));
    let manager = Rc::new(RefCell::new(ManagerState {
        ipc: Arc::clone(&ipc),
        app_display_name: args.app_name.clone(),
        windows: HashMap::new(),
        pipelines: Arc::clone(&pipelines_by_window),
        wrapper_dir: args.wrapper_dir.clone(),
        watch_only: false,
        watch_only_atomic: Arc::clone(&watch_only_atomic),
        audio_muted: false,
        reconnecting: None,
        host_screen_locked: false,
        security_state: ProxySecurityState::default(),
        sent_first_window_shown: false,
        cleaned_up: false,
    }));

    let mgr_for_menu = Rc::clone(&manager);
    let menu_target = install_proxy_main_menu(
        mtm,
        &app,
        Arc::clone(&ipc),
        watch_only_atomic,
        &args.app_name,
        Box::new(move || {
            if let Some(mtm) = MainThreadMarker::new() {
                let _ = show_and_deminiaturize_all_windows(mtm, &mgr_for_menu);
            }
        }),
    );

    let app_delegate = RcProxyAppDelegate::new(mtm, Rc::clone(&manager));
    app.setDelegate(Some(ProtocolObject::from_ref(&*app_delegate)));
    ACTIVE_MANAGER.with(|cell| {
        *cell.borrow_mut() = Some(Rc::clone(&manager));
    });

    app.run();

    // 幂等收尾：无论通过 `app.stop(None)` 正常退出还是 `applicationWillTerminate:` 均保证释键、停管线与清目录。
    cleanup_proxy_session(&manager);
    app.setDelegate(None);
    app.setMainMenu(None);
    drop(app_delegate);
    drop(menu_target);
    0
}
