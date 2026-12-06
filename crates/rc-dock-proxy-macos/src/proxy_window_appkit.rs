//! macOS 原生 `NSApplication(.regular)` + `NSWindow` + `WindowVideoPipeline` 代理运行时。

#![cfg(target_os = "macos")]

use crate::proxy_main::cleanup_wrapper_dir_safely;
use crate::proxy_window::{
    compute_popover_frame, request_proxy_app_terminate, Rect2D, ResizeGuardState, WindowLevelKind,
    ASPECT_SNAP_DELAY_MS, ASPECT_SNAP_TOLERANCE_PT,
};

/// 运行 `--dock-proxy` 原生 macOS AppKit 会话直至父进程终止或 UDS 断开。
#[cfg(target_os = "macos")]
pub(crate) fn run_proxy_appkit_session(args: &crate::proxy_main::ProxyLaunchArgs) -> i32 {
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::ffi::c_void;
    use std::path::PathBuf;
    use std::rc::Rc;
    use std::sync::atomic::{AtomicU8, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use base64::Engine as _;
    use block2::RcBlock;
    use objc2::rc::Retained;
    use objc2::runtime::{NSObjectProtocol, ProtocolObject};
    use objc2::{
        define_class, msg_send, AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly,
    };
    use objc2_app_kit::{
        NSApplication, NSApplicationActivationPolicy, NSApplicationDelegate, NSBackingStoreType,
        NSColor, NSImage, NSScreen, NSWindow, NSWindowButton, NSWindowDelegate, NSWindowStyleMask,
        NSWindowTitleVisibility,
    };
    use objc2_core_foundation::{CGPoint, CGRect, CGSize};
    use objc2_foundation::{NSData, NSNotification, NSOperationQueue, NSString};
    use objc2_quartz_core::CAMetalLayer;

    use crate::drag_drop_appkit::drag_out_runtime;
    use crate::ime_view_appkit::ProxyInteractiveView;
    use crate::ipc::{
        DockProxyIpcClient, EncodedVideoPacket, IpcClientCallbacks, ParentToProxyControl,
        ParentToProxyWindowSpec, ProxyToParentControl,
    };
    use crate::window_pipeline::{EarlyVideoSlot, WindowVideoPipeline};

    fn now_ms() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64)
    }

    fn normal_window_style(resizable: bool) -> NSWindowStyleMask {
        let mut style = NSWindowStyleMask::Titled
            | NSWindowStyleMask::Closable
            | NSWindowStyleMask::Miniaturizable
            | NSWindowStyleMask::FullSizeContentView;
        if resizable {
            style |= NSWindowStyleMask::Resizable;
        }
        style
    }

    fn normal_window_bg_color() -> Retained<NSColor> {
        NSColor::colorWithSRGBRed_green_blue_alpha(0.11, 0.12, 0.14, 0.96)
    }

    fn hide_native_titlebar_chrome(win: &NSWindow) {
        win.setTitleVisibility(NSWindowTitleVisibility::Hidden);
        win.setTitlebarAppearsTransparent(true);
        if let Some(btn) = win.standardWindowButton(NSWindowButton::CloseButton) {
            btn.setHidden(true);
        }
        if let Some(btn) = win.standardWindowButton(NSWindowButton::MiniaturizeButton) {
            btn.setHidden(true);
        }
        if let Some(btn) = win.standardWindowButton(NSWindowButton::ZoomButton) {
            btn.setHidden(true);
        }
    }

    fn activate_self_app(app: &NSApplication) {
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

    struct PopoverPlacement {
        parent_window_id: u32,
        rel_x: f64,
        rel_y: f64,
        fallback_size: (f64, f64),
    }

    struct ManagedWindow {
        window_id: u32,
        stream_id: Arc<AtomicU8>,
        window: Retained<NSWindow>,
        view: Retained<ProxyInteractiveView>,
        _delegate: Retained<RcProxyWindowDelegate>,
        level_kind: WindowLevelKind,
        resizable: bool,
        popover: Option<PopoverPlacement>,
        resize_guard: ResizeGuardState,
        closing_programmatically: bool,
        has_auto_sized: bool,
    }

    type SharedManager = Rc<RefCell<ManagerState>>;
    type WindowPipelineSlot = Arc<Mutex<Option<WindowVideoPipeline>>>;
    type EarlyVideoMap = Arc<Mutex<HashMap<u32, EarlyVideoSlot>>>;

    struct VideoRoutingState {
        pipelines: HashMap<u32, WindowPipelineSlot>,
        early_video: EarlyVideoMap,
    }

    type WindowPipelineMap = Arc<Mutex<VideoRoutingState>>;

    struct ManagerState {
        ipc: Arc<DockProxyIpcClient>,
        windows: HashMap<u32, ManagedWindow>,
        pipelines: WindowPipelineMap,
        wrapper_dir: Option<PathBuf>,
        watch_only: bool,
        audio_muted: bool,
        cleaned_up: bool,
    }

    fn buffer_early_video_packet(early: &EarlyVideoMap, pkt: EncodedVideoPacket) {
        let mut map = early.lock().unwrap_or_else(|e| e.into_inner());
        map.entry(pkt.window_id).or_default().push(pkt);
    }

    fn drop_window_pipeline(pipelines: &WindowPipelineMap, wid: u32) {
        let slot_opt = {
            let mut routes = pipelines.lock().unwrap_or_else(|e| e.into_inner());
            routes
                .early_video
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&wid);
            routes.pipelines.remove(&wid)
        };
        if let Some(slot) = slot_opt {
            // 同步 Drop `WindowVideoPipeline`，停解码线程并确定性释放 `VtDecoder` / `MetalRenderer` / `CAMetalLayer`。
            let _ = slot.lock().unwrap_or_else(|e| e.into_inner()).take();
        }
    }

    fn cleanup_proxy_session(manager: &SharedManager) {
        let (ipc, wrapper_dir, removed_windows, pipelines) = {
            let mut mgr = manager.borrow_mut();
            if mgr.cleaned_up {
                return;
            }
            mgr.cleaned_up = true;
            let removed: Vec<ManagedWindow> = mgr.windows.drain().map(|(_, w)| w).collect();
            for w in &removed {
                w.view.release_all_pressed_inputs();
                w.window.setDelegate(None);
            }
            (
                Arc::clone(&mgr.ipc),
                mgr.wrapper_dir.clone(),
                removed,
                Arc::clone(&mgr.pipelines),
            )
        };

        let all_slots: Vec<WindowPipelineSlot> = {
            let mut routes = pipelines.lock().unwrap_or_else(|e| e.into_inner());
            routes
                .early_video
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
            routes.pipelines.drain().map(|(_, s)| s).collect()
        };
        for slot in all_slots {
            let _ = slot.lock().unwrap_or_else(|e| e.into_inner()).take();
        }
        for w in removed_windows {
            w.window.close();
        }
        ipc.send_control(&ProxyToParentControl::WillTerminate);
        ipc.stop();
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
        }
    );

    impl RcProxyAppDelegate {
        fn new(mtm: MainThreadMarker, manager: SharedManager) -> Retained<Self> {
            let this = Self::alloc(mtm).set_ivars(AppDelegateIvars { manager });
            // SAFETY: 继承自 `NSObject`，在主线程调用标准 `init`。
            unsafe { msg_send![super(this), init] }
        }
    }

    struct WindowDelegateIvars {
        window_id: u32,
        manager: SharedManager,
    }

    define_class!(
        #[unsafe(super(objc2::runtime::NSObject))]
        #[thread_kind = MainThreadOnly]
        #[name = "RcDockProxyWindowDelegate"]
        #[ivars = WindowDelegateIvars]
        struct RcProxyWindowDelegate;

        unsafe impl NSObjectProtocol for RcProxyWindowDelegate {}

        unsafe impl NSWindowDelegate for RcProxyWindowDelegate {
            #[unsafe(method(windowWillClose:))]
            fn window_will_close(&self, _notification: &NSNotification) {
                let wid = self.ivars().window_id;
                let (
                    ipc,
                    was_prog,
                    watch_only,
                    has_remaining_normal,
                    removed_parent,
                    child_entries,
                    pipelines,
                ) = {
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
                    if let Some(w) = &removed {
                        w.view.release_all_pressed_inputs();
                        w.window.setDelegate(None);
                    }
                    let mut child_entries = Vec::with_capacity(child_ids.len());
                    for cid in child_ids {
                        if let Some(mut cw) = mgr.windows.remove(&cid) {
                            cw.closing_programmatically = true;
                            cw.view.release_all_pressed_inputs();
                            cw.window.setDelegate(None);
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
                        mgr.watch_only,
                        has_remaining_normal,
                        removed,
                        child_entries,
                        Arc::clone(&mgr.pipelines),
                    )
                };

                // 释放 RefCell 借用后再同步销毁 GPU 管线与级联子弹窗，防止重入 Panic 与 GPU 泄漏。
                drop_window_pipeline(&pipelines, wid);
                for cw in child_entries {
                    drop_window_pipeline(&pipelines, cw.window_id);
                    cw.window.close();
                }
                drop(removed_parent);

                if !was_prog {
                    if !watch_only {
                        ipc.send_control(&ProxyToParentControl::WindowClosedByUser {
                            window_id: wid,
                        });
                    } else if !has_remaining_normal {
                        // 观看只读模式下关闭最后一个正常窗口时主动退出代理进程，避免孤儿进程滞留 Dock。
                        request_proxy_app_terminate();
                    }
                }
            }

            #[unsafe(method(windowDidResignKey:))]
            fn window_did_resign_key(&self, _notification: &NSNotification) {
                let wid = self.ivars().window_id;
                let mgr = self.ivars().manager.borrow();
                if let Some(w) = mgr.windows.get(&wid) {
                    w.view.release_all_pressed_inputs();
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
                let mut mgr = self.ivars().manager.borrow_mut();
                if let Some(w) = mgr.windows.get_mut(&wid) {
                    if w.level_kind == WindowLevelKind::Normal {
                        w.resize_guard.on_start_live_resize();
                    }
                }
            }

            #[unsafe(method(windowDidResize:))]
            fn window_did_resize(&self, _notification: &NSNotification) {
                let wid = self.ivars().window_id;
                let to_send = {
                    let mut mgr = self.ivars().manager.borrow_mut();
                    if mgr.watch_only {
                        None
                    } else if let Some(w) = mgr.windows.get_mut(&wid) {
                        if w.level_kind == WindowLevelKind::Normal
                            && w.resize_guard.should_send_live_resize(now_ms())
                        {
                            let sz = w.view.bounds().size;
                            Some((
                                Arc::clone(&mgr.ipc),
                                sz.width.round().max(160.0) as u32,
                                sz.height.round().max(120.0) as u32,
                            ))
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                };
                if let Some((ipc, width, height)) = to_send {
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
                let to_send = {
                    let mut mgr = self.ivars().manager.borrow_mut();
                    let watch_only = mgr.watch_only;
                    let ipc = Arc::clone(&mgr.ipc);
                    if let Some(w) = mgr.windows.get_mut(&wid) {
                        if w.level_kind == WindowLevelKind::Normal {
                            w.resize_guard.on_end_live_resize(now_ms());
                            if !watch_only {
                                let sz = w.view.bounds().size;
                                Some((
                                    ipc,
                                    sz.width.round().max(160.0) as u32,
                                    sz.height.round().max(120.0) as u32,
                                ))
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                };
                if let Some((ipc, width, height)) = to_send {
                    ipc.send_control(&ProxyToParentControl::ResizeWindow {
                        window_id: wid,
                        width,
                        height,
                    });
                }
                // 280ms 后执行左上角锚定比例吸附（避免非等比缩放/最大最小尺寸导致画面变形）。
                schedule_aspect_snap(wid);
            }
        }
    );

    impl RcProxyWindowDelegate {
        fn new(mtm: MainThreadMarker, window_id: u32, manager: SharedManager) -> Retained<Self> {
            let this = Self::alloc(mtm).set_ivars(WindowDelegateIvars { window_id, manager });
            // SAFETY: 继承自 `NSObject`，在主线程调用标准 `init`。
            unsafe { msg_send![super(this), init] }
        }
    }

    thread_local! {
        static ACTIVE_MANAGER: RefCell<Option<SharedManager>> = const { RefCell::new(None) };
    }

    fn visible_screen_rect_for(win: &NSWindow, mtm: MainThreadMarker) -> Option<Rect2D> {
        let screen = win.screen().or_else(|| NSScreen::mainScreen(mtm))?;
        let vf = screen.visibleFrame();
        Some(Rect2D::new(
            vf.origin.x,
            vf.origin.y,
            vf.size.width,
            vf.size.height,
        ))
    }

    fn sync_child_popovers_for_parent(manager: &SharedManager, parent_wid: u32) {
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        let updates: Vec<(Retained<NSWindow>, CGRect)> = {
            let mgr = manager.borrow();
            let Some(parent) = mgr.windows.get(&parent_wid) else {
                return;
            };
            let pf = parent.window.frame();
            let parent_rect = Rect2D::new(pf.origin.x, pf.origin.y, pf.size.width, pf.size.height);
            let screen_rect = visible_screen_rect_for(&parent.window, mtm);
            let mut out = Vec::new();
            for child in mgr.windows.values() {
                let Some(pop) = &child.popover else {
                    continue;
                };
                if pop.parent_window_id != parent_wid {
                    continue;
                }
                let sz = if child.has_auto_sized {
                    child.resize_guard.remote_logical_size()
                } else {
                    pop.fallback_size
                };
                let target =
                    compute_popover_frame(parent_rect, pop.rel_x, pop.rel_y, sz, screen_rect);
                let rect = CGRect::new(
                    CGPoint::new(target.x, target.y),
                    CGSize::new(target.width, target.height),
                );
                out.push((child.window.clone(), rect));
            }
            out
        };
        // 必须先释放 `RefCell` 借用再调用 `setFrame_display`，避免同步触发 `windowDidResize:` 重入 Panic。
        for (win, rect) in updates {
            win.setFrame_display(rect, true);
        }
    }

    fn schedule_aspect_snap(wid: u32) {
        let _ = std::thread::Builder::new()
            .name("rc-aspect-snap".to_string())
            .spawn(move || {
                std::thread::sleep(Duration::from_millis(ASPECT_SNAP_DELAY_MS));
                let block = RcBlock::new(move || {
                    let Some(mtm) = MainThreadMarker::new() else {
                        return;
                    };
                    let snap_target: Option<(Retained<NSWindow>, CGRect)> =
                        ACTIVE_MANAGER.with(|cell| {
                            let mgr_rc = cell.borrow().clone()?;
                            let mgr = mgr_rc.borrow();
                            let w = mgr.windows.get(&wid)?;
                            let f = w.window.frame();
                            let cur =
                                Rect2D::new(f.origin.x, f.origin.y, f.size.width, f.size.height);
                            let screen_rect = visible_screen_rect_for(&w.window, mtm);
                            let snapped =
                                w.resize_guard.compute_aspect_snap_frame(cur, screen_rect)?;
                            let rect = CGRect::new(
                                CGPoint::new(snapped.x, snapped.y),
                                CGSize::new(snapped.width, snapped.height),
                            );
                            Some((w.window.clone(), rect))
                        });
                    // 已完全释放 `ACTIVE_MANAGER` 与 `ManagerState` 借用后再执行动画改框。
                    if let Some((win, rect)) = snap_target {
                        win.setFrame_display_animate(rect, true, true);
                    }
                });
                let main_q = NSOperationQueue::mainQueue();
                // SAFETY: 主线程执行窗口 frame 吸附更新。
                unsafe {
                    main_q.addOperationWithBlock(&block);
                }
            });
    }

    fn handle_first_frame_on_main(window_id: u32) {
        let (resize_target, popover_parent, mgr_rc_opt) = ACTIVE_MANAGER.with(|cell| {
            let Some(mgr_rc) = cell.borrow().clone() else {
                return (None, None, None);
            };
            let (resize_target, popover_parent) = {
                let mut mgr = mgr_rc.borrow_mut();
                let Some(w) = mgr.windows.get_mut(&window_id) else {
                    return (None, None, None);
                };
                w.view.mark_first_frame_presented();
                let mut resize_target = None;
                let mut popover_parent = None;
                if !w.has_auto_sized {
                    w.has_auto_sized = true;
                    if w.level_kind == WindowLevelKind::Normal
                        && !w.resize_guard.is_protected_from_remote_rebound(now_ms())
                    {
                        let (target_w, target_h) = w.resize_guard.remote_logical_size();
                        if target_w >= 50.0 && target_h >= 50.0 {
                            let cur_frame = w.window.frame();
                            let cur_content = w.view.bounds().size;
                            if (cur_content.width - target_w).abs() > ASPECT_SNAP_TOLERANCE_PT
                                || (cur_content.height - target_h).abs() > ASPECT_SNAP_TOLERANCE_PT
                            {
                                let top_y = cur_frame.origin.y + cur_frame.size.height;
                                let rect = CGRect::new(
                                    CGPoint::new(cur_frame.origin.x, top_y - target_h),
                                    CGSize::new(target_w, target_h),
                                );
                                resize_target = Some((w.window.clone(), rect));
                            }
                        }
                    } else if let Some(pop) = &w.popover {
                        popover_parent = Some(pop.parent_window_id);
                    }
                }
                (resize_target, popover_parent)
            };
            (resize_target, popover_parent, Some(mgr_rc))
        });

        // 释放 `ACTIVE_MANAGER` 与 `RefCell` 借用后再调整窗口尺寸或联动子弹窗，避免重入 Panic。
        if let Some((win, rect)) = resize_target {
            win.setFrame_display(rect, true);
        }
        if let (Some(parent_wid), Some(mgr_rc)) = (popover_parent, mgr_rc_opt) {
            sync_child_popovers_for_parent(&mgr_rc, parent_wid);
        }
    }

    fn upsert_window_on_main(
        mtm: MainThreadMarker,
        manager: &SharedManager,
        spec: ParentToProxyWindowSpec,
        pipelines_map: &WindowPipelineMap,
    ) {
        let level_kind = WindowLevelKind::from_spec(spec.kind, spec.is_overlay_preview);
        let mut mgr = manager.borrow_mut();
        if let Some(existing) = mgr.windows.get_mut(&spec.window_id) {
            existing.stream_id.store(spec.stream_id, Ordering::Release);
            existing.view.update_title(&spec.title);
            let prev_kind = existing.level_kind;
            let prev_resizable = existing.resizable;
            existing.level_kind = level_kind;
            existing.resizable = spec.resizable;
            let next_style = if level_kind == WindowLevelKind::Normal
                && (prev_kind != WindowLevelKind::Normal || prev_resizable != spec.resizable)
            {
                Some(normal_window_style(spec.resizable))
            } else {
                None
            };
            let next_bg = if prev_kind != level_kind {
                Some(if level_kind == WindowLevelKind::Normal {
                    normal_window_bg_color()
                } else {
                    NSColor::clearColor()
                })
            } else {
                None
            };
            existing
                .view
                .set_is_floating_popover(level_kind != WindowLevelKind::Normal);
            let target_w = f64::from(spec.width.max(50));
            let target_h = f64::from(spec.height.max(50));
            existing
                .resize_guard
                .set_remote_logical_size(target_w, target_h);
            existing
                .view
                .ivars()
                .remote_logical_size
                .set((target_w, target_h));
            let mut resize_target: Option<CGRect> = None;
            if level_kind == WindowLevelKind::Normal
                && !existing
                    .resize_guard
                    .is_protected_from_remote_rebound(now_ms())
            {
                let cur_frame = existing.window.frame();
                let cur_content = existing.view.bounds().size;
                if (cur_content.width - target_w).abs() > ASPECT_SNAP_TOLERANCE_PT
                    || (cur_content.height - target_h).abs() > ASPECT_SNAP_TOLERANCE_PT
                {
                    let top_y = cur_frame.origin.y + cur_frame.size.height;
                    let rect = CGRect::new(
                        CGPoint::new(cur_frame.origin.x, top_y - target_h),
                        CGSize::new(target_w, target_h),
                    );
                    resize_target = Some(rect);
                }
            }
            if let Some(parent_id) = spec.parent_window_id {
                existing.popover = Some(PopoverPlacement {
                    parent_window_id: parent_id,
                    rel_x: f64::from(spec.rel_x),
                    rel_y: f64::from(spec.rel_y),
                    fallback_size: (target_w, target_h),
                });
            }
            let win = existing.window.clone();
            let title = spec.title;
            let parent_id_opt = spec.parent_window_id;
            drop(mgr);
            // 释放 `RefCell` 借用后再变更 `NSWindow` 属性，防止 `setStyleMask:` 等同步触发 `windowDidResize:` 导致重入 Panic。
            win.setTitle(&NSString::from_str(&title));
            if let Some(style) = next_style {
                win.setStyleMask(style);
                hide_native_titlebar_chrome(&win);
            }
            if let Some(bg) = next_bg {
                win.setBackgroundColor(Some(&bg));
            }
            win.setLevel(level_kind.macos_window_level());
            win.setIgnoresMouseEvents(level_kind.ignores_mouse_events());
            win.setHidesOnDeactivate(level_kind.hides_on_deactivate());
            if let Some(rect) = resize_target {
                win.setFrame_display(rect, true);
            }
            if let Some(pid) = parent_id_opt {
                sync_child_popovers_for_parent(manager, pid);
            }
            return;
        }

        let ipc = Arc::clone(&mgr.ipc);
        let watch_only = mgr.watch_only;
        let audio_muted = mgr.audio_muted;
        let width = f64::from(spec.width.max(50));
        let height = f64::from(spec.height.max(50));
        let rect = CGRect::new(
            CGPoint::new(
                f64::from(spec.suggested_origin_x),
                f64::from(spec.suggested_origin_y),
            ),
            CGSize::new(width, height),
        );
        let is_normal = level_kind == WindowLevelKind::Normal;
        let style = if is_normal {
            normal_window_style(spec.resizable)
        } else {
            NSWindowStyleMask::Borderless
        };

        // SAFETY: 位于主线程（由 `mtm` 证明），初始化标准 `NSWindow` 并关闭 `releasedWhenClosed` 杜绝 Double-Free。
        let window = unsafe {
            let w = NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(mtm),
                rect,
                style,
                NSBackingStoreType::Buffered,
                false,
            );
            w.setReleasedWhenClosed(false);
            w
        };
        window.setTitle(&NSString::from_str(&spec.title));
        hide_native_titlebar_chrome(&window);
        window.setOpaque(false);
        if is_normal {
            window.setBackgroundColor(Some(&normal_window_bg_color()));
        } else {
            window.setBackgroundColor(Some(&NSColor::clearColor()));
        }
        window.setHasShadow(true);
        window.setAcceptsMouseMovedEvents(true);
        window.setLevel(level_kind.macos_window_level());
        window.setIgnoresMouseEvents(level_kind.ignores_mouse_events());
        window.setHidesOnDeactivate(level_kind.hides_on_deactivate());

        let metal_layer = CAMetalLayer::layer();
        let view = ProxyInteractiveView::new(
            mtm,
            CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(width, height)),
            Arc::clone(&ipc),
            metal_layer.clone(),
            spec.window_id,
            &spec.title,
            audio_muted,
            !is_normal,
        );
        view.ivars().watch_only.set(watch_only);
        view.ivars().remote_logical_size.set((width, height));
        window.setContentView(Some(&view));

        let delegate = RcProxyWindowDelegate::new(mtm, spec.window_id, Rc::clone(manager));
        window.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));

        let scale = f64::from(spec.scale_factor.max(100)) / 100.0;
        let phys_w = (width * scale).round().max(2.0) as u32;
        let phys_h = (height * scale).round().max(2.0) as u32;
        let layer_ptr = Retained::as_ptr(&metal_layer).cast_mut().cast::<c_void>();
        let stream_id_shared = Arc::new(AtomicU8::new(spec.stream_id));
        let ipc_idr = Arc::clone(&ipc);
        let sid_idr = Arc::clone(&stream_id_shared);
        let ipc_req_idr = Arc::clone(&ipc);
        let sid_req_idr = Arc::clone(&stream_id_shared);
        let pipeline = match WindowVideoPipeline::spawn(
            spec.window_id,
            layer_ptr,
            (phys_w, phys_h),
            Some(Arc::new(move |wid, _w, _h| {
                let block = RcBlock::new(move || {
                    handle_first_frame_on_main(wid);
                });
                let main_q = NSOperationQueue::mainQueue();
                // SAFETY: 主队列执行首帧呈现后的 UI 隐藏与尺寸同步。
                unsafe {
                    main_q.addOperationWithBlock(&block);
                }
            })),
            Some(Arc::new(move |_wid, ts_us| {
                let sid = sid_idr.load(Ordering::Acquire);
                if sid != 0 {
                    ipc_idr.send_control(&ProxyToParentControl::IdrDecoded {
                        stream_id: sid,
                        frame_seq: ts_us,
                    });
                }
            })),
            Some(Arc::new(move |_wid, reason| {
                let sid = sid_req_idr.load(Ordering::Acquire);
                if sid != 0 {
                    ipc_req_idr.send_control(&ProxyToParentControl::RequestIdr {
                        stream_id: sid,
                        reason,
                    });
                }
            })),
        ) {
            Ok(pipe) => Some(pipe),
            Err(err) => {
                eprintln!("[rc-dock-proxy] init video pipeline failed: {err}");
                None
            }
        };

        let pipe_slot = Arc::new(Mutex::new(pipeline));
        {
            let mut routes = pipelines_map.lock().unwrap_or_else(|e| e.into_inner());
            let early_slot = routes
                .early_video
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&spec.window_id);
            if let Some(slot) = early_slot {
                if let Some(pipe) = pipe_slot.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                    if slot.needs_immediate_idr() {
                        pipe.request_idr_now();
                    } else {
                        for pkt in slot.queue {
                            pipe.enqueue(pkt);
                        }
                    }
                }
            }
            routes
                .pipelines
                .insert(spec.window_id, Arc::clone(&pipe_slot));
        }

        let popover = spec
            .parent_window_id
            .map(|parent_window_id| PopoverPlacement {
                parent_window_id,
                rel_x: f64::from(spec.rel_x),
                rel_y: f64::from(spec.rel_y),
                fallback_size: (width, height),
            });

        let win_to_show = window.clone();
        let view_to_focus = view.clone();
        mgr.windows.insert(
            spec.window_id,
            ManagedWindow {
                window_id: spec.window_id,
                stream_id: stream_id_shared,
                window,
                view,
                _delegate: delegate,
                level_kind,
                resizable: spec.resizable,
                popover,
                resize_guard: ResizeGuardState::new(width, height),
                closing_programmatically: false,
                has_auto_sized: false,
            },
        );
        let parent_id_opt = spec.parent_window_id;
        // 必须先释放 `RefCell` 借用再显示/抢焦窗口，否则 AppKit 同步回调旧窗 `windowDidResignKey:` 会触发重入 Panic。
        drop(mgr);

        if level_kind == WindowLevelKind::OverlayPreview {
            win_to_show.orderFront(None);
        } else {
            if is_normal {
                let app = NSApplication::sharedApplication(mtm);
                activate_self_app(&app);
            }
            win_to_show.makeKeyAndOrderFront(None);
            let _ = win_to_show.makeFirstResponder(Some(&view_to_focus));
            if is_normal {
                ipc.send_control(&ProxyToParentControl::FirstWindowShown {
                    window_id: spec.window_id,
                });
            }
        }
        if let Some(pid) = parent_id_opt {
            sync_child_popovers_for_parent(manager, pid);
        }
    }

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

    // 共享每窗视频管线路由表与早到视频帧冷启动缓冲（UDS 读线程直接喂帧，零主线程跳转！）。
    let early_video_by_window: EarlyVideoMap = Arc::new(Mutex::new(HashMap::new()));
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
                    // 在 `upsert_window_on_main` 建窗前到达的视频帧（含冷启动首 IDR）先行保序暂存，
                    // 杜绝首帧 IDR 丢失导致后续 P 帧断链。
                    buffer_early_video_packet(&routes.early_video, pkt);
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
            let pipes = Arc::clone(&pipes_for_ctrl);
            let block = RcBlock::new(move || {
                let Some(mtm) = MainThreadMarker::new() else {
                    return;
                };
                ACTIVE_MANAGER.with(|cell| {
                    let Some(mgr_rc) = cell.borrow().clone() else {
                        return;
                    };
                    handle_parent_control_on_main(mtm, &mgr_rc, msg.clone(), &pipes);
                });
            });
            let main_q = NSOperationQueue::mainQueue();
            // SAFETY: 控制消息在主线程执行 AppKit 状态更新。
            unsafe {
                main_q.addOperationWithBlock(&block);
            }
        })),
        on_disconnected: Some(Arc::new(|| {
            request_proxy_app_terminate();
        })),
    };

    fn handle_parent_control_on_main(
        mtm: MainThreadMarker,
        manager: &SharedManager,
        msg: ParentToProxyControl,
        pipelines_map: &WindowPipelineMap,
    ) {
        match msg {
            ParentToProxyControl::SyncInitialState {
                watch_only,
                audio_muted,
                ..
            } => {
                let mut mgr = manager.borrow_mut();
                mgr.watch_only = watch_only;
                mgr.audio_muted = audio_muted;
                for w in mgr.windows.values() {
                    w.view.ivars().watch_only.set(watch_only);
                    w.view.set_audio_muted(audio_muted);
                    if watch_only {
                        w.view.release_all_pressed_inputs();
                    }
                }
            }
            ParentToProxyControl::SetWatchOnly { watch_only } => {
                let mut mgr = manager.borrow_mut();
                mgr.watch_only = watch_only;
                for w in mgr.windows.values() {
                    w.view.ivars().watch_only.set(watch_only);
                    if watch_only {
                        w.view.release_all_pressed_inputs();
                    }
                }
            }
            ParentToProxyControl::SetAudioMuted { muted } => {
                let mut mgr = manager.borrow_mut();
                mgr.audio_muted = muted;
                for w in mgr.windows.values() {
                    w.view.set_audio_muted(muted);
                }
            }
            ParentToProxyControl::WindowTopologyItem { spec } => {
                upsert_window_on_main(mtm, manager, spec, pipelines_map);
            }
            ParentToProxyControl::CloseWindow { window_id } => {
                let to_close: Vec<ManagedWindow> = {
                    let mut mgr = manager.borrow_mut();
                    let child_ids: Vec<u32> = mgr
                        .windows
                        .values()
                        .filter(|w| {
                            w.popover
                                .as_ref()
                                .is_some_and(|p| p.parent_window_id == window_id)
                        })
                        .map(|w| w.window_id)
                        .collect();
                    let mut out = Vec::with_capacity(1 + child_ids.len());
                    if let Some(mut parent) = mgr.windows.remove(&window_id) {
                        parent.closing_programmatically = true;
                        parent.view.release_all_pressed_inputs();
                        parent.window.setDelegate(None);
                        out.push(parent);
                    }
                    for cid in child_ids {
                        if let Some(mut cw) = mgr.windows.remove(&cid) {
                            cw.closing_programmatically = true;
                            cw.view.release_all_pressed_inputs();
                            cw.window.setDelegate(None);
                            out.push(cw);
                        }
                    }
                    out
                };
                // 统一同步移除并 Drop 目标窗与所有级联子弹窗的 GPU 管线，再关窗。
                drop_window_pipeline(pipelines_map, window_id);
                for entry in to_close {
                    drop_window_pipeline(pipelines_map, entry.window_id);
                    entry.window.close();
                }
            }
            ParentToProxyControl::FocusWindows { window_id } => {
                let app = NSApplication::sharedApplication(mtm);
                activate_self_app(&app);
                let wins_to_focus: Vec<Retained<NSWindow>> = {
                    let mgr = manager.borrow();
                    if let Some(wid) = window_id {
                        mgr.windows
                            .get(&wid)
                            .map(|w| w.window.clone())
                            .into_iter()
                            .collect()
                    } else {
                        mgr.windows
                            .values()
                            .filter(|w| w.level_kind == WindowLevelKind::Normal)
                            .map(|w| w.window.clone())
                            .collect()
                    }
                };
                // 释放 RefCell 借用后再调用 `makeKeyAndOrderFront`，防止旧窗 `windowDidResignKey:` 重入 Panic。
                for win in wins_to_focus {
                    win.makeKeyAndOrderFront(None);
                }
            }
            ParentToProxyControl::CursorUpdate { cursor_kind } => {
                let mgr = manager.borrow();
                for w in mgr.windows.values() {
                    w.view.apply_remote_cursor(&cursor_kind);
                }
            }
            ParentToProxyControl::UpdateBadge { badge_label } => {
                let app = NSApplication::sharedApplication(mtm);
                let tile = app.dockTile();
                if let Some(label) = badge_label {
                    tile.setBadgeLabel(Some(&NSString::from_str(&label)));
                } else {
                    tile.setBadgeLabel(None);
                }
            }
            ParentToProxyControl::UpdateIcon { png_base64 } => {
                if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(&png_base64) {
                    let data = NSData::with_bytes(&bytes);
                    if let Some(img) = NSImage::initWithData(NSImage::alloc(), &data) {
                        let app = NSApplication::sharedApplication(mtm);
                        // SAFETY: 位于主线程，`img` 为有效 `NSImage`。
                        unsafe {
                            app.setApplicationIconImage(Some(&img));
                        }
                    }
                }
            }
            ParentToProxyControl::DragOutStarted {
                blob_id,
                window_id,
                filename,
                total_bytes,
            } => {
                let desc = drag_out_runtime().register_started(blob_id, &filename, total_bytes);
                let views: Vec<Retained<ProxyInteractiveView>> = {
                    let mgr = manager.borrow();
                    if let Some(w) = mgr.windows.get(&window_id) {
                        vec![w.view.clone()]
                    } else {
                        mgr.windows.values().map(|w| w.view.clone()).collect()
                    }
                };
                for view in views {
                    if view.deliver_drag_out_item(desc.clone()) {
                        break;
                    }
                }
            }
            ParentToProxyControl::DragOutProgress {
                blob_id,
                received_bytes,
                total_bytes,
            } => {
                drag_out_runtime().update_progress(blob_id, received_bytes, total_bytes);
            }
            ParentToProxyControl::DragOutCompleted {
                blob_id,
                file_path,
                total_bytes,
                ..
            } => {
                drag_out_runtime().mark_completed(blob_id, PathBuf::from(file_path), total_bytes);
            }
            ParentToProxyControl::DragOutFailed { blob_id, .. } => {
                drag_out_runtime().mark_failed(blob_id);
            }
            ParentToProxyControl::Terminate => {
                cleanup_proxy_session(manager);
                request_proxy_app_terminate();
            }
            ParentToProxyControl::SetDebugHud { .. }
            | ParentToProxyControl::YieldActivation { .. } => {}
        }
    }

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

    let manager = Rc::new(RefCell::new(ManagerState {
        ipc: Arc::clone(&ipc),
        windows: HashMap::new(),
        pipelines: Arc::clone(&pipelines_by_window),
        wrapper_dir: args.wrapper_dir.clone(),
        watch_only: false,
        audio_muted: false,
        cleaned_up: false,
    }));
    let app_delegate = RcProxyAppDelegate::new(mtm, Rc::clone(&manager));
    app.setDelegate(Some(ProtocolObject::from_ref(&*app_delegate)));
    ACTIVE_MANAGER.with(|cell| {
        *cell.borrow_mut() = Some(Rc::clone(&manager));
    });

    app.run();

    // 幂等收尾：无论通过 `app.stop(None)` 正常退出还是 `applicationWillTerminate:` 均保证释键、停管线与清目录。
    cleanup_proxy_session(&manager);
    app.setDelegate(None);
    drop(app_delegate);
    0
}
