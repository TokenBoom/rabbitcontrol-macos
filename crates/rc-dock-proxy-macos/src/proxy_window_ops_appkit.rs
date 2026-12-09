//! 代理窗口主线程状态机操作：窗口创建/更新、弹窗联动定位、反应式/兜底比例吸附与父进程控制消息分发。
//!
//! 所有操作严格在释放 `ManagerState` 的 `RefCell` 借用之后执行 AppKit 调用与视频管线启动。

#![cfg(target_os = "macos")]

use std::ffi::c_void;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use block2::RcBlock;
use objc2::rc::{autoreleasepool, Retained};
use objc2::runtime::ProtocolObject;
use objc2::{AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSApplication, NSBackingStoreType, NSColor, NSImage, NSWindow, NSWindowCollectionBehavior,
    NSWindowStyleMask,
};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_foundation::{NSData, NSOperationQueue, NSString};
use objc2_quartz_core::CAMetalLayer;

use crate::chrome_bar_appkit::{ProxyContainerView, RemoteTopBarView};
use crate::drag_drop_appkit::drag_out_runtime;
use crate::ime_view_appkit::ProxyInteractiveView;
use crate::ipc::{ParentToProxyControl, ParentToProxyWindowSpec, ProxyToParentControl};
use crate::proxy_window::{
    apply_popover_content_inset, clamp_normal_window_frame_top_left_anchored,
    compute_initial_normal_window_frame, compute_popover_frame_with_inset,
    compute_standalone_popover_inset_frame, effective_macos_window_level,
    request_proxy_app_terminate, should_skip_redundant_normal_set_frame, Rect2D, ResizeGuardState,
    WindowLevelKind, ASPECT_SNAP_FALLBACK_DELAY_MS, ASPECT_SNAP_TOLERANCE_PT, POPOVER_MIN_SIZE_PT,
    REMOTE_TOP_BAR_HEIGHT_PT,
};
use crate::proxy_window_appkit::{
    activate_self_app, cleanup_proxy_session, configure_normal_window_chrome, drop_window_pipeline,
    hide_all_traffic_lights, normal_window_bg_color, normal_window_style, now_ms,
    visible_screen_rect_for, ManagedWindow, PopoverPlacement, RcProxyWindowDelegate, SharedManager,
    WindowPipelineMap, ACTIVE_MANAGER,
};
use crate::window_pipeline::{WindowPipelineOptions, WindowVideoPipeline};

pub(crate) fn sync_child_popovers_for_parent(manager: &SharedManager, parent_wid: u32) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let parent_info = {
        let mgr = manager.borrow();
        mgr.windows
            .get(&parent_wid)
            .map(|p| (p.window.clone(), p.level_kind.top_bar_height()))
    };
    let Some((parent_win, parent_top_bar_h)) = parent_info else {
        return;
    };
    let pf = parent_win.frame();
    // 子弹窗相对父窗视频内容区（不含 28pt 顶栏）左上角定位。
    let parent_video_rect = Rect2D::new(
        pf.origin.x,
        pf.origin.y,
        pf.size.width,
        (pf.size.height - parent_top_bar_h).max(1.0),
    );
    let screen_rect = visible_screen_rect_for(Some(&parent_win), mtm);

    let updates: Vec<(Retained<NSWindow>, CGRect)> = {
        let mgr = manager.borrow();
        let mut out = Vec::new();
        for child in mgr.windows.values() {
            let Some(pop) = &child.popover else {
                continue;
            };
            if pop.parent_window_id != parent_wid {
                continue;
            }
            let sz = if child.has_auto_sized && pop.content_inset.is_none() {
                child.resize_guard.remote_logical_size()
            } else {
                pop.fallback_size
            };
            let target = compute_popover_frame_with_inset(
                parent_video_rect,
                pop.rel_x,
                pop.rel_y,
                sz,
                pop.content_inset,
                screen_rect,
            );
            let rect = CGRect::new(
                CGPoint::new(target.x, target.y),
                CGSize::new(target.width, target.height),
            );
            out.push((child.window.clone(), rect));
        }
        out
    };
    for (win, rect) in updates {
        win.setFrame_display(rect, true);
        win.invalidateShadow();
    }
}

pub(crate) fn schedule_aspect_snap(wid: u32, epoch: u64) {
    let _ = std::thread::Builder::new()
        .name("rc-aspect-snap".to_string())
        .spawn(move || {
            std::thread::sleep(Duration::from_millis(ASPECT_SNAP_FALLBACK_DELAY_MS));
            autoreleasepool(|_| {
                let block = RcBlock::new(move || {
                    let Some(mtm) = MainThreadMarker::new() else {
                        return;
                    };
                    let mgr_rc_opt = ACTIVE_MANAGER.with(|cell| cell.borrow().clone());
                    let Some(mgr_rc) = mgr_rc_opt else {
                        return;
                    };
                    let win_opt = {
                        let mgr = mgr_rc.borrow();
                        mgr.windows
                            .get(&wid)
                            .filter(|w| w.level_kind == WindowLevelKind::Normal)
                            .map(|w| w.window.clone())
                    };
                    let Some(win) = win_opt else {
                        return;
                    };
                    let f = win.frame();
                    let cur = Rect2D::new(f.origin.x, f.origin.y, f.size.width, f.size.height);
                    let screen_rect = visible_screen_rect_for(Some(&win), mtm);
                    let snapped = {
                        let mut mgr = mgr_rc.borrow_mut();
                        mgr.windows.get_mut(&wid).and_then(|w| {
                            if w.resize_guard.take_pending_snap_if_epoch(Some(epoch)) {
                                w.resize_guard.compute_aspect_snap_frame_with_chrome(
                                    cur,
                                    w.level_kind.top_bar_height(),
                                    screen_rect,
                                )
                            } else {
                                None
                            }
                        })
                    };
                    if let Some(snapped) = snapped {
                        let rect = CGRect::new(
                            CGPoint::new(snapped.x, snapped.y),
                            CGSize::new(snapped.width, snapped.height),
                        );
                        win.setFrame_display_animate(rect, true, true);
                    }
                });
                let main_q = NSOperationQueue::mainQueue();
                // SAFETY: 主线程执行窗口 frame 兜底比例吸附更新。
                unsafe {
                    main_q.addOperationWithBlock(&block);
                }
            });
        });
}

pub(crate) fn handle_first_frame_on_main(window_id: u32) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let mgr_rc_opt = ACTIVE_MANAGER.with(|cell| cell.borrow().clone());
    let Some(mgr_rc) = mgr_rc_opt else {
        return;
    };
    let handles = {
        let mgr = mgr_rc.borrow();
        mgr.windows.get(&window_id).map(|w| {
            (
                w.window.clone(),
                w.view.clone(),
                w.level_kind,
                w.popover.as_ref().map(|p| p.parent_window_id),
            )
        })
    };
    let Some((win, view, level_kind, popover_parent)) = handles else {
        return;
    };
    view.mark_first_frame_presented();

    let cur_frame = win.frame();
    let cur_video_sz = view.bounds().size;
    let screen_rect = visible_screen_rect_for(Some(&win), mtm);

    let (resize_rect, animate) = {
        let mut mgr = mgr_rc.borrow_mut();
        if let Some(w) = mgr.windows.get_mut(&window_id) {
            if !w.has_auto_sized {
                w.has_auto_sized = true;
                if level_kind == WindowLevelKind::Normal
                    && !w.resize_guard.is_protected_from_remote_rebound(now_ms())
                {
                    let (target_w, target_h) = w.resize_guard.remote_logical_size();
                    let top_bar_h = level_kind.top_bar_height();
                    if (cur_video_sz.width - target_w).abs() > ASPECT_SNAP_TOLERANCE_PT
                        || (cur_video_sz.height - target_h).abs() > ASPECT_SNAP_TOLERANCE_PT
                    {
                        let top_y = cur_frame.origin.y + cur_frame.size.height;
                        let clamped = clamp_normal_window_frame_top_left_anchored(
                            cur_frame.origin.x,
                            top_y,
                            target_w,
                            target_h,
                            screen_rect,
                            top_bar_h,
                        );
                        let cur_rect = Rect2D::new(
                            cur_frame.origin.x,
                            cur_frame.origin.y,
                            cur_frame.size.width,
                            cur_frame.size.height,
                        );
                        if should_skip_redundant_normal_set_frame(cur_rect, clamped, screen_rect) {
                            (None, false)
                        } else {
                            (
                                Some(CGRect::new(
                                    CGPoint::new(clamped.x, clamped.y),
                                    CGSize::new(clamped.width, clamped.height),
                                )),
                                false,
                            )
                        }
                    } else {
                        (None, false)
                    }
                } else {
                    (None, false)
                }
            } else {
                (None, false)
            }
        } else {
            (None, false)
        }
    };

    if let Some(rect) = resize_rect {
        win.setFrame_display_animate(rect, true, animate);
    }
    if let Some(parent_wid) = popover_parent {
        sync_child_popovers_for_parent(&mgr_rc, parent_wid);
    }
}

pub(crate) fn upsert_window_on_main(
    mtm: MainThreadMarker,
    manager: &SharedManager,
    spec: ParentToProxyWindowSpec,
    pipelines_map: &WindowPipelineMap,
) {
    let level_kind = WindowLevelKind::from_spec(spec.kind, spec.is_overlay_preview);
    let is_normal = level_kind == WindowLevelKind::Normal;
    let is_native_menu =
        spec.kind == rc_client_core::display_ctrl::WindowKind::Menu && !spec.is_overlay_preview;
    let top_bar_h = level_kind.top_bar_height();
    let (min_w, min_h) = level_kind.min_video_size();

    let existing_handles = {
        let mgr = manager.borrow();
        mgr.windows.get(&spec.window_id).map(|w| {
            (
                w.window.clone(),
                w.container.clone(),
                w.view.clone(),
                w.level_kind,
                w.is_native_menu,
                w.resizable,
            )
        })
    };

    if let Some((win, container, view, prev_kind, prev_is_native_menu, prev_resizable)) =
        existing_handles
    {
        let cur_frame = win.frame();
        let cur_video_sz = view.bounds().size;
        let screen_rect = visible_screen_rect_for(Some(&win), mtm);
        let is_currently_min = win.isMiniaturized();

        let (eff_w, eff_h) = if !is_normal {
            let (_, _, sz) = apply_popover_content_inset(
                f64::from(spec.rel_x),
                f64::from(spec.rel_y),
                (f64::from(spec.width), f64::from(spec.height)),
                spec.content_inset,
            );
            (sz.0.max(POPOVER_MIN_SIZE_PT), sz.1.max(POPOVER_MIN_SIZE_PT))
        } else {
            (
                f64::from(spec.width).max(min_w),
                f64::from(spec.height).max(min_h),
            )
        };

        let (resize_rect, animate_resize, prev_remote_minimized, invalidate_shadow) = {
            let mut mgr = manager.borrow_mut();
            let has_live_parent = spec
                .parent_window_id
                .is_some_and(|pid| mgr.windows.contains_key(&pid));
            let Some(existing) = mgr.windows.get_mut(&spec.window_id) else {
                return;
            };
            let prev_remote_minimized = existing.last_remote_minimized;
            let prev_applied_inset = existing.last_applied_inset;
            existing.last_remote_minimized = spec.minimized;
            existing.stream_id.store(spec.stream_id, Ordering::Release);
            existing.level_kind = level_kind;
            existing.is_native_menu = is_native_menu;
            existing.last_applied_inset = spec.content_inset;
            existing.resizable = spec.resizable;
            existing.z_order = spec.z_order;
            existing
                .resize_guard
                .set_remote_logical_size_clamped(eff_w, eff_h, min_w, min_h);

            existing.popover = spec.parent_window_id.map(|parent_id| PopoverPlacement {
                parent_window_id: parent_id,
                rel_x: f64::from(spec.rel_x),
                rel_y: f64::from(spec.rel_y),
                fallback_size: (f64::from(spec.width), f64::from(spec.height)),
                content_inset: spec.content_inset,
            });

            let (resize_rect, animate_resize, inv_shadow) = if is_normal {
                let cur_rect = Rect2D::new(
                    cur_frame.origin.x,
                    cur_frame.origin.y,
                    cur_frame.size.width,
                    cur_frame.size.height,
                );
                if existing.resize_guard.take_pending_snap_if_epoch(None) {
                    if let Some(snapped) = existing
                        .resize_guard
                        .compute_aspect_snap_frame_with_chrome(cur_rect, top_bar_h, screen_rect)
                    {
                        (
                            Some(CGRect::new(
                                CGPoint::new(snapped.x, snapped.y),
                                CGSize::new(snapped.width, snapped.height),
                            )),
                            true,
                            false,
                        )
                    } else {
                        (None, false, false)
                    }
                } else if !existing
                    .resize_guard
                    .is_protected_from_remote_rebound(now_ms())
                    && ((cur_video_sz.width - eff_w).abs() > ASPECT_SNAP_TOLERANCE_PT
                        || (cur_video_sz.height - eff_h).abs() > ASPECT_SNAP_TOLERANCE_PT)
                {
                    let top_y = cur_frame.origin.y + cur_frame.size.height;
                    let clamped = clamp_normal_window_frame_top_left_anchored(
                        cur_frame.origin.x,
                        top_y,
                        eff_w,
                        eff_h,
                        screen_rect,
                        top_bar_h,
                    );
                    if should_skip_redundant_normal_set_frame(cur_rect, clamped, screen_rect) {
                        (None, false, false)
                    } else {
                        (
                            Some(CGRect::new(
                                CGPoint::new(clamped.x, clamped.y),
                                CGSize::new(clamped.width, clamped.height),
                            )),
                            false,
                            false,
                        )
                    }
                } else {
                    (None, false, false)
                }
            } else if !has_live_parent
                && (prev_applied_inset != spec.content_inset
                    || (cur_frame.size.width - eff_w).abs() > ASPECT_SNAP_TOLERANCE_PT
                    || (cur_frame.size.height - eff_h).abs() > ASPECT_SNAP_TOLERANCE_PT)
            {
                let cur_rect = Rect2D::new(
                    cur_frame.origin.x,
                    cur_frame.origin.y,
                    cur_frame.size.width,
                    cur_frame.size.height,
                );
                let next = compute_standalone_popover_inset_frame(
                    cur_rect,
                    prev_applied_inset,
                    spec.content_inset,
                    (eff_w, eff_h),
                    screen_rect,
                );
                let frame_changed = (next.x - cur_rect.x).abs() > 0.5
                    || (next.y - cur_rect.y).abs() > 0.5
                    || (next.width - cur_rect.width).abs() > 0.5
                    || (next.height - cur_rect.height).abs() > 0.5;
                if frame_changed {
                    (
                        Some(CGRect::new(
                            CGPoint::new(next.x, next.y),
                            CGSize::new(next.width, next.height),
                        )),
                        false,
                        true,
                    )
                } else {
                    (None, false, prev_applied_inset != spec.content_inset)
                }
            } else {
                (None, false, false)
            };
            (
                resize_rect,
                animate_resize,
                prev_remote_minimized,
                inv_shadow,
            )
        };

        container.set_title(&spec.title);
        view.update_title(&spec.title);
        view.ivars().remote_logical_size.set((eff_w, eff_h));
        let chrome_changed = prev_kind != level_kind || prev_is_native_menu != is_native_menu;
        if chrome_changed {
            container.set_window_chrome(is_normal, is_native_menu);
            view.set_is_floating_popover(!is_normal);
        }
        win.setTitle(&NSString::from_str(&spec.title));
        if is_normal && (prev_kind != WindowLevelKind::Normal || prev_resizable != spec.resizable) {
            win.setStyleMask(normal_window_style(spec.resizable));
            configure_normal_window_chrome(&win, spec.resizable);
        } else if !is_normal && prev_kind == WindowLevelKind::Normal {
            win.setStyleMask(NSWindowStyleMask::Borderless);
            hide_all_traffic_lights(&win);
            win.setContentMinSize(CGSize::new(POPOVER_MIN_SIZE_PT, POPOVER_MIN_SIZE_PT));
            win.setCollectionBehavior(
                NSWindowCollectionBehavior::FullScreenAuxiliary
                    | NSWindowCollectionBehavior::MoveToActiveSpace,
            );
        }
        if prev_kind != level_kind {
            let bg = if is_normal {
                normal_window_bg_color()
            } else {
                NSColor::clearColor()
            };
            win.setBackgroundColor(Some(&bg));
        }
        win.setLevel(effective_macos_window_level(level_kind, is_native_menu));
        win.setIgnoresMouseEvents(level_kind.ignores_mouse_events());
        win.setHidesOnDeactivate(level_kind.hides_on_deactivate());
        if let Some(rect) = resize_rect {
            win.setFrame_display_animate(rect, true, animate_resize);
        }
        if invalidate_shadow || chrome_changed {
            win.invalidateShadow();
        }
        if !is_normal
            && NSApplication::sharedApplication(mtm).isActive()
            && (!win.isVisible() || chrome_changed)
        {
            win.orderFrontRegardless();
        }
        if is_normal {
            if !prev_remote_minimized && spec.minimized && !is_currently_min {
                win.miniaturize(None);
            } else if prev_remote_minimized && !spec.minimized && is_currently_min {
                win.deminiaturize(None);
            }
        }
        if let Some(pid) = spec.parent_window_id {
            sync_child_popovers_for_parent(manager, pid);
        }
        return;
    }

    // 新建窗口：先在极短借用中读取配置并释放 RefCell，绝不跨 AppKit/管线初始化持有借用。
    let (
        ipc,
        watch_only,
        audio_muted,
        app_display_name,
        reconnecting,
        host_screen_locked,
        security_state,
        normal_count,
    ) = {
        let mgr = manager.borrow();
        if mgr.cleaned_up {
            return;
        }
        let normal_count = mgr
            .windows
            .values()
            .filter(|w| w.level_kind == WindowLevelKind::Normal)
            .count();
        (
            Arc::clone(&mgr.ipc),
            mgr.watch_only,
            mgr.audio_muted,
            mgr.app_display_name.clone(),
            mgr.reconnecting,
            mgr.host_screen_locked,
            mgr.security_state.clone(),
            normal_count,
        )
    };

    let main_screen = visible_screen_rect_for(None, mtm);
    let (init_rect, video_w, video_h, initial_clamp_resize) = if is_normal {
        let rw = f64::from(spec.width).max(min_w);
        let rh = f64::from(spec.height).max(min_h);
        let placed = compute_initial_normal_window_frame(rw, rh, normal_count, main_screen);
        let vw = placed.width;
        let vh = (placed.height - REMOTE_TOP_BAR_HEIGHT_PT).max(min_h);
        let clamp_resize = crate::proxy_window::compute_clamped_initial_resize_target(
            spec.width,
            spec.height,
            vw,
            vh,
            spec.resizable,
            watch_only,
            spec.minimized,
        );
        (
            CGRect::new(
                CGPoint::new(placed.x, placed.y),
                CGSize::new(placed.width, placed.height),
            ),
            vw,
            vh,
            clamp_resize,
        )
    } else {
        let (_, _, eff_sz) = apply_popover_content_inset(
            f64::from(spec.rel_x),
            f64::from(spec.rel_y),
            (f64::from(spec.width), f64::from(spec.height)),
            spec.content_inset,
        );
        let pw = eff_sz.0.max(POPOVER_MIN_SIZE_PT);
        let ph = eff_sz.1.max(POPOVER_MIN_SIZE_PT);
        (
            CGRect::new(
                CGPoint::new(
                    f64::from(spec.suggested_origin_x),
                    f64::from(spec.suggested_origin_y),
                ),
                CGSize::new(pw, ph),
            ),
            pw,
            ph,
            None,
        )
    };

    let style = if is_normal {
        normal_window_style(spec.resizable)
    } else {
        NSWindowStyleMask::Borderless
    };

    // SAFETY: 位于主线程（由 `mtm` 证明），初始化标准 `NSWindow` 并关闭 `releasedWhenClosed` 杜绝 Double-Free。
    let window = unsafe {
        let w = NSWindow::initWithContentRect_styleMask_backing_defer(
            NSWindow::alloc(mtm),
            init_rect,
            style,
            NSBackingStoreType::Buffered,
            false,
        );
        w.setReleasedWhenClosed(false);
        w
    };
    window.setTitle(&NSString::from_str(&spec.title));
    window.setOpaque(false);
    if is_normal {
        configure_normal_window_chrome(&window, spec.resizable);
        window.setBackgroundColor(Some(&normal_window_bg_color()));
    } else {
        hide_all_traffic_lights(&window);
        window.setBackgroundColor(Some(&NSColor::clearColor()));
        window.setCollectionBehavior(
            NSWindowCollectionBehavior::FullScreenAuxiliary
                | NSWindowCollectionBehavior::MoveToActiveSpace,
        );
    }
    window.setHasShadow(true);
    window.setAcceptsMouseMovedEvents(true);
    window.setLevel(effective_macos_window_level(level_kind, is_native_menu));
    window.setIgnoresMouseEvents(level_kind.ignores_mouse_events());
    window.setHidesOnDeactivate(level_kind.hides_on_deactivate());

    let metal_layer = CAMetalLayer::layer();
    let top_bar = RemoteTopBarView::new(
        mtm,
        Arc::clone(&ipc),
        spec.window_id,
        &spec.title,
        &app_display_name,
        audio_muted,
        watch_only,
        &security_state,
    );
    let view = ProxyInteractiveView::new(
        mtm,
        CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(video_w, video_h)),
        Arc::clone(&ipc),
        metal_layer.clone(),
        spec.window_id,
        &spec.title,
        !is_normal,
    );
    view.ivars().watch_only.set(watch_only);
    view.ivars().remote_logical_size.set((video_w, video_h));
    view.update_status_banner(
        reconnecting,
        host_screen_locked,
        security_state.can_desktop_unlock,
    );

    let container = ProxyContainerView::new(
        mtm,
        CGRect::new(CGPoint::new(0.0, 0.0), init_rect.size),
        top_bar,
        view.clone(),
        is_normal,
        is_native_menu,
    );
    window.setContentView(Some(&container));
    if is_normal {
        window.setInitialFirstResponder(Some(&view));
    }

    let delegate = RcProxyWindowDelegate::new(mtm, spec.window_id, Rc::clone(manager));
    window.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));

    let scale = f64::from(spec.scale_factor.max(100)) / 100.0;
    let phys_w = (video_w * scale).round().max(2.0) as u32;
    let phys_h = (video_h * scale).round().max(2.0) as u32;
    let stream_id_shared = Arc::new(AtomicU8::new(spec.stream_id));

    let popover = spec
        .parent_window_id
        .map(|parent_window_id| PopoverPlacement {
            parent_window_id,
            rel_x: f64::from(spec.rel_x),
            rel_y: f64::from(spec.rel_y),
            fallback_size: (f64::from(spec.width), f64::from(spec.height)),
            content_inset: spec.content_inset,
        });

    // 1. 先注册 `ManagedWindow`（未启动管线前如遇重入/重复 ID 可零泄漏清理返回）。
    let win_to_show = window.clone();
    let view_to_focus = view.clone();
    let (inserted, should_send_first_shown) = {
        let mut mgr = manager.borrow_mut();
        if mgr.cleaned_up || mgr.windows.contains_key(&spec.window_id) {
            (false, false)
        } else {
            let send_first = is_normal && !mgr.sent_first_window_shown;
            if send_first {
                mgr.sent_first_window_shown = true;
            }
            let mut resize_guard = ResizeGuardState::new(video_w, video_h);
            if initial_clamp_resize.is_some() {
                resize_guard.arm_initial_rebound_guard(now_ms());
            }
            mgr.windows.insert(
                spec.window_id,
                ManagedWindow {
                    window_id: spec.window_id,
                    stream_id: Arc::clone(&stream_id_shared),
                    window,
                    container,
                    view,
                    _delegate: delegate,
                    level_kind,
                    is_native_menu,
                    last_applied_inset: spec.content_inset,
                    resizable: spec.resizable,
                    z_order: spec.z_order,
                    popover,
                    resize_guard,
                    closing_programmatically: false,
                    has_auto_sized: false,
                    last_remote_minimized: spec.minimized,
                },
            );
            (true, send_first)
        }
    };

    if !inserted {
        win_to_show.setDelegate(None);
        win_to_show.close();
        return;
    }

    // 2. 先定位并显窗，确保 `CAMetalLayer` backing store 已在屏就绪，消除菜单 `(180, 180)` 闪现与冷启动 `nextDrawable == None`。
    if is_normal {
        if spec.minimized {
            win_to_show.orderFront(None);
            win_to_show.miniaturize(None);
        } else {
            let app = NSApplication::sharedApplication(mtm);
            if app.isActive() {
                win_to_show.makeKeyAndOrderFront(None);
                let _ = win_to_show.makeFirstResponder(Some(&view_to_focus));
            } else {
                win_to_show.orderFront(None);
                let _ = win_to_show.makeFirstResponder(Some(&view_to_focus));
            }
        }
        if let Some((target_w, target_h)) = initial_clamp_resize {
            ipc.send_control(&ProxyToParentControl::ResizeWindow {
                window_id: spec.window_id,
                width: target_w,
                height: target_h,
            });
        }
        if should_send_first_shown {
            ipc.send_control(&ProxyToParentControl::FirstWindowShown {
                window_id: spec.window_id,
            });
        }
        if let Some(pid) = spec.parent_window_id {
            sync_child_popovers_for_parent(manager, pid);
        }
    } else {
        if let Some(pid) = spec.parent_window_id {
            sync_child_popovers_for_parent(manager, pid);
        }
        let app = NSApplication::sharedApplication(mtm);
        if app.isActive() {
            win_to_show.orderFrontRegardless();
        } else {
            win_to_show.orderFront(None);
        }
    }

    // 3. 复核窗口未在 `orderFront` 期间被重入关闭后再启动视频管线并按序排空 `early_video`。
    let still_alive = {
        let mgr = manager.borrow();
        !mgr.cleaned_up && mgr.windows.contains_key(&spec.window_id)
    };
    if !still_alive {
        return;
    }

    let layer_ptr = Retained::as_ptr(&metal_layer).cast_mut().cast::<c_void>();
    let ipc_idr = Arc::clone(&ipc);
    let sid_idr = Arc::clone(&stream_id_shared);
    let ipc_req_idr = Arc::clone(&ipc);
    let sid_req_idr = Arc::clone(&stream_id_shared);
    let pipeline_opts = if is_normal {
        WindowPipelineOptions::normal_window()
    } else {
        WindowPipelineOptions::popover()
    };
    let pipeline = match WindowVideoPipeline::spawn_with_options(
        spec.window_id,
        layer_ptr,
        (phys_w, phys_h),
        pipeline_opts,
        Some(Arc::new(move |wid, _w, _h| {
            autoreleasepool(|_| {
                let block = RcBlock::new(move || {
                    handle_first_frame_on_main(wid);
                });
                let main_q = NSOperationQueue::mainQueue();
                // SAFETY: 主队列执行首帧呈现后的加载指示器隐藏与尺寸同步。
                unsafe {
                    main_q.addOperationWithBlock(&block);
                }
            });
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
            .take(spec.window_id);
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
}

pub(crate) fn handle_parent_control_on_main(
    mtm: MainThreadMarker,
    manager: &SharedManager,
    msg: ParentToProxyControl,
    pipelines_map: &WindowPipelineMap,
) {
    match msg {
        ParentToProxyControl::SyncInitialState {
            watch_only,
            audio_muted,
            security,
            ..
        } => {
            let (reconnecting, locked, targets) = {
                let mut mgr = manager.borrow_mut();
                mgr.watch_only = watch_only;
                mgr.watch_only_atomic.store(watch_only, Ordering::Release);
                mgr.audio_muted = audio_muted;
                mgr.security_state = security.clone();
                (
                    mgr.reconnecting,
                    mgr.host_screen_locked,
                    mgr.windows
                        .values()
                        .map(|w| (w.container.clone(), w.view.clone()))
                        .collect::<Vec<_>>(),
                )
            };
            for (container, view) in targets {
                view.ivars().watch_only.set(watch_only);
                container.set_watch_only(watch_only);
                container.set_audio_muted(audio_muted);
                container.set_security_state(&security);
                view.update_status_banner(reconnecting, locked, security.can_desktop_unlock);
                if watch_only {
                    view.release_all_pressed_inputs();
                } else {
                    view.sync_caps_lock_baseline_from_os();
                }
            }
        }
        ParentToProxyControl::SetSecurityState { security } => {
            let (reconnecting, locked, targets) = {
                let mut mgr = manager.borrow_mut();
                mgr.security_state = security.clone();
                (
                    mgr.reconnecting,
                    mgr.host_screen_locked,
                    mgr.windows
                        .values()
                        .map(|w| (w.container.clone(), w.view.clone()))
                        .collect::<Vec<_>>(),
                )
            };
            for (container, view) in targets {
                container.set_security_state(&security);
                view.update_status_banner(reconnecting, locked, security.can_desktop_unlock);
            }
        }
        ParentToProxyControl::SetWatchOnly { watch_only } => {
            let (reconnecting, locked, can_unlock, targets) = {
                let mut mgr = manager.borrow_mut();
                mgr.watch_only = watch_only;
                mgr.watch_only_atomic.store(watch_only, Ordering::Release);
                (
                    mgr.reconnecting,
                    mgr.host_screen_locked,
                    mgr.security_state.can_desktop_unlock,
                    mgr.windows
                        .values()
                        .map(|w| (w.container.clone(), w.view.clone()))
                        .collect::<Vec<_>>(),
                )
            };
            for (container, view) in targets {
                view.ivars().watch_only.set(watch_only);
                container.set_watch_only(watch_only);
                view.update_status_banner(reconnecting, locked, can_unlock);
                if watch_only {
                    view.release_all_pressed_inputs();
                } else {
                    view.sync_caps_lock_baseline_from_os();
                }
            }
        }
        ParentToProxyControl::SetAudioMuted { muted } => {
            let containers: Vec<Retained<ProxyContainerView>> = {
                let mut mgr = manager.borrow_mut();
                mgr.audio_muted = muted;
                mgr.windows.values().map(|w| w.container.clone()).collect()
            };
            for container in containers {
                container.set_audio_muted(muted);
            }
        }
        ParentToProxyControl::SetReconnecting {
            active,
            attempt,
            max_attempts,
        } => {
            let (reconnecting, locked, can_unlock, views) = {
                let mut mgr = manager.borrow_mut();
                mgr.reconnecting = if active {
                    Some((attempt, max_attempts))
                } else {
                    None
                };
                (
                    mgr.reconnecting,
                    mgr.host_screen_locked,
                    mgr.security_state.can_desktop_unlock,
                    mgr.windows
                        .values()
                        .map(|w| w.view.clone())
                        .collect::<Vec<_>>(),
                )
            };
            for view in views {
                view.update_status_banner(reconnecting, locked, can_unlock);
            }
        }
        ParentToProxyControl::SetHostScreenLocked { locked } => {
            let (reconnecting, can_unlock, views) = {
                let mut mgr = manager.borrow_mut();
                mgr.host_screen_locked = locked;
                (
                    mgr.reconnecting,
                    mgr.security_state.can_desktop_unlock,
                    mgr.windows
                        .values()
                        .map(|w| w.view.clone())
                        .collect::<Vec<_>>(),
                )
            };
            for view in views {
                view.update_status_banner(reconnecting, locked, can_unlock);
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
                    out.push(parent);
                }
                for cid in child_ids {
                    if let Some(mut cw) = mgr.windows.remove(&cid) {
                        cw.closing_programmatically = true;
                        out.push(cw);
                    }
                }
                out
            };
            drop_window_pipeline(pipelines_map, window_id);
            for entry in to_close {
                entry.view.release_all_pressed_inputs();
                entry.window.setDelegate(None);
                drop_window_pipeline(pipelines_map, entry.window_id);
                entry.window.close();
            }
        }
        ParentToProxyControl::FocusWindows { window_id } => {
            let app = NSApplication::sharedApplication(mtm);
            activate_self_app(&app);
            let mut wins_to_focus: Vec<crate::proxy_window_appkit::FocusWindowEntry> = {
                let mgr = manager.borrow();
                if let Some(wid) = window_id {
                    mgr.windows
                        .get(&wid)
                        .map(|w| crate::proxy_window_appkit::FocusWindowEntry {
                            window: w.window.clone(),
                            view: w.view.clone(),
                            kind: w.level_kind,
                            z_order: w.z_order,
                            window_id: w.window_id,
                        })
                        .into_iter()
                        .collect()
                } else {
                    mgr.windows
                        .values()
                        .filter(|w| w.level_kind != WindowLevelKind::OverlayPreview)
                        .map(|w| crate::proxy_window_appkit::FocusWindowEntry {
                            window: w.window.clone(),
                            view: w.view.clone(),
                            kind: w.level_kind,
                            z_order: w.z_order,
                            window_id: w.window_id,
                        })
                        .collect()
                }
            };
            wins_to_focus.sort_by_key(|e| (e.z_order, e.window_id));
            for entry in wins_to_focus {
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
        }
        ParentToProxyControl::CursorUpdate { cursor_kind } => {
            let views: Vec<Retained<ProxyInteractiveView>> = {
                let mgr = manager.borrow();
                mgr.windows.values().map(|w| w.view.clone()).collect()
            };
            for view in views {
                view.apply_remote_cursor(&cursor_kind);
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
        ParentToProxyControl::SetDebugHud { .. } | ParentToProxyControl::YieldActivation { .. } => {
        }
    }
}
