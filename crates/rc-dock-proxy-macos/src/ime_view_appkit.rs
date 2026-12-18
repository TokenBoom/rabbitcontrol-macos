//! macOS 原生 `ProxyInteractiveView`（`NSView` + `NSTextInputClient` + `NSDraggingDestination` + `NSDraggingSource`）。
//!
//! 视图严格位于 `ProxyContainerView` 顶栏下方（0px 遮挡），负责：
//! - `CAMetalLayer` 呈现、`viewDidChangeBackingProperties` 自动刷新缩放与 live resize `kCAGravityTopLeft`；
//! - `flagsChanged:` 左右独立修饰键边沿上报、`Cmd+W` 作为普通按键转发、侧键 `buttonNumber` 映射与触控板捏合缩放；
//! - 本地中文 IME（隐藏 macOS 14+ 悬浮胶囊 + 渲染半透明下划线预编辑拼音胶囊 + 完整 `doCommandBySelector:`）；
//! - 全 12 种远端光标同步、`FileDropOverlayView` 拖入高亮层、`StatusBannerView` 重连/锁屏提示横幅与加载 Spinner。

#![cfg(target_os = "macos")]

use std::cell::{Cell, RefCell};
use std::sync::Arc;
use std::time::{Duration, Instant};

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Bool, NSObjectProtocol, ProtocolObject, Sel};
use objc2::{define_class, msg_send, AnyThread, DefinedClass, MainThreadOnly};
use objc2_app_kit::{
    NSApplication, NSCursor, NSDragOperation, NSDraggingContext, NSDraggingDestination,
    NSDraggingInfo, NSDraggingSession, NSDraggingSource, NSEvent, NSEventModifierFlags,
    NSEventPhase, NSEventType, NSProgressIndicator, NSTextCursorAccessoryPlacement, NSTextField,
    NSTextInputClient, NSTrackingArea, NSTrackingAreaOptions, NSView,
};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_foundation::{
    NSArray, NSAttributedString, NSAttributedStringKey, NSNotFound, NSPoint, NSRange,
    NSRangePointer, NSRect, NSUInteger,
};
use objc2_quartz_core::{CAMetalLayer, CATransaction};
use rc_input::batch::modifier_bits;

use crate::drag_drop::{
    filter_valid_drag_in_paths, should_trigger_drag_out, DragOutItemDescriptor,
};
use crate::drag_drop_appkit::drag_out_runtime;
use crate::drop_overlay_appkit::{FileDropOverlayView, ImePreEditPillView, StatusBannerView};
use crate::ime_view::{
    compute_ime_candidate_rect, ime_command_selector_to_set1_scancode, is_cmd_w_shortcut,
    macos_other_mouse_button_to_rc, macos_vk_to_set1_scancode, resolve_key_up_scancode,
    resolve_modifier_flag_change_events, should_bypass_ime, should_trigger_before_paste_shortcut,
    PinchZoomAccumulator, PressedInputTracker, Rect2D,
};
use crate::ime_view_helpers::{extract_file_urls_from_dragging, extract_objc_text};
use crate::ipc::{DockProxyIpcClient, ProxyInputPayload, ProxyToParentControl};
use crate::proxy_window_appkit::{activate_self_app, ACTIVE_MANAGER};
use dispatch2::{DispatchQueue, DispatchTime};

/// 供 `ProxyInteractiveView` 持有的内部可变状态。
pub(crate) struct InteractiveViewIvars {
    pub(crate) ipc: Arc<DockProxyIpcClient>,
    pub(crate) metal_layer: Retained<CAMetalLayer>,
    pub(crate) loading_spinner: Retained<NSProgressIndicator>,
    pub(crate) loading_label: Retained<NSTextField>,
    pub(crate) drop_overlay: Retained<FileDropOverlayView>,
    pub(crate) status_banner: Retained<StatusBannerView>,
    pub(crate) preedit_pill: Retained<ImePreEditPillView>,
    pub(crate) has_first_frame: Cell<bool>,
    pub(crate) window_id: Cell<u32>,
    pub(crate) is_floating_popover: Cell<bool>,
    pub(crate) watch_only: Cell<bool>,
    pub(crate) remote_logical_size: Cell<(f64, f64)>,
    pub(crate) marked_text: RefCell<String>,
    pub(crate) last_click_window_pt: Cell<Option<(f64, f64)>>,
    pub(crate) last_hover_sent: Cell<Option<Instant>>,
    pub(crate) pending_hover_norm: Cell<Option<(u16, u16)>>,
    pub(crate) hover_flush_gen: Cell<u64>,
    pub(crate) scheduled_flush_gen: Cell<Option<u64>>,
    pub(crate) tracker: RefCell<PressedInputTracker>,
    pub(crate) pinch_zoom: RefCell<PinchZoomAccumulator>,
    pub(crate) is_local_left_down: Cell<bool>,
    pub(crate) did_start_local_drag_out: Cell<bool>,
    pub(crate) pending_drag_out: RefCell<Vec<DragOutItemDescriptor>>,
    pub(crate) active_drag_out_ids: RefCell<Vec<u64>>,
    pub(crate) tracking_area: RefCell<Option<Retained<NSTrackingArea>>>,
    pub(crate) current_cursor: RefCell<Option<Retained<NSCursor>>>,
    pub(crate) is_mouse_inside: Cell<bool>,
}

define_class!(
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[name = "RcDockProxyInteractiveView"]
    #[ivars = InteractiveViewIvars]
    pub(crate) struct ProxyInteractiveView;

    unsafe impl NSObjectProtocol for ProxyInteractiveView {}

    impl ProxyInteractiveView {
        #[unsafe(method(acceptsFirstResponder))]
        fn accepts_first_responder(&self) -> bool {
            true
        }

        #[unsafe(method(mouseDownCanMoveWindow))]
        fn mouse_down_can_move_window(&self) -> bool {
            false
        }

        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool {
            true
        }

        #[unsafe(method(viewDidChangeBackingProperties))]
        fn view_did_change_backing_properties(&self) {
            // SAFETY: 覆写 `NSView::viewDidChangeBackingProperties` 时先调用父类实现。
            unsafe {
                let _: () = msg_send![super(self), viewDidChangeBackingProperties];
            }
            self.refresh_metal_backing_scale();
        }

        #[unsafe(method(layout))]
        fn layout_view(&self) {
            // SAFETY: 遵循 AppKit `NSView::layout` 覆写约定调用父类 `super.layout()`。
            unsafe {
                let _: () = msg_send![super(self), layout];
            }
            let bounds = self.bounds();
            let scale = self
                .window()
                .map(|w| w.backingScaleFactor())
                .filter(|&s| s > 0.0)
                .unwrap_or(2.0);
            CATransaction::begin();
            CATransaction::setDisableActions(true);
            self.ivars().metal_layer.setContentsScale(scale);
            self.ivars().metal_layer.setFrame(bounds);
            CATransaction::commit();
            self.layout_loading_placeholder(bounds.size);
            self.ivars().drop_overlay.layout_in_parent(bounds.size);
            self.ivars().status_banner.layout_in_parent(bounds.size);
            self.refresh_preedit_pill();
        }

        #[unsafe(method(updateTrackingAreas))]
        fn update_tracking_areas(&self) {
            // SAFETY: 覆写 `NSView::updateTrackingAreas` 时调用父类实现。
            unsafe {
                let _: () = msg_send![super(self), updateTrackingAreas];
            }
            let old = self.ivars().tracking_area.borrow_mut().take();
            if let Some(old) = old {
                self.removeTrackingArea(&old);
            }
            let opts = NSTrackingAreaOptions::MouseEnteredAndExited
                | NSTrackingAreaOptions::MouseMoved
                | NSTrackingAreaOptions::CursorUpdate
                | NSTrackingAreaOptions::ActiveAlways
                | NSTrackingAreaOptions::InVisibleRect;
            // SAFETY: `self` 在追踪区域存活期间有效，`userInfo` 为 `None`。
            let area = unsafe {
                NSTrackingArea::initWithRect_options_owner_userInfo(
                    NSTrackingArea::alloc(),
                    self.bounds(),
                    opts,
                    Some(self),
                    None,
                )
            };
            self.addTrackingArea(&area);
            *self.ivars().tracking_area.borrow_mut() = Some(area);
        }

        #[unsafe(method(mouseEntered:))]
        fn mouse_entered(&self, event: &NSEvent) {
            self.ivars().is_mouse_inside.set(true);
            let cur = self.ivars().current_cursor.borrow().clone();
            if let Some(cur) = cur {
                cur.set();
            }
            if !self.ivars().watch_only.get() {
                self.ivars().last_hover_sent.set(Some(Instant::now()));
                self.send_mouse_move(event);
            }
        }

        #[unsafe(method(mouseExited:))]
        fn mouse_exited(&self, _event: &NSEvent) {
            self.ivars().is_mouse_inside.set(false);
            NSCursor::arrowCursor().set();
            self.cancel_pending_hover_flush();
            let wid = self.ivars().window_id.get();
            if wid != 0
                && !self.ivars().watch_only.get()
                && !self.ivars().tracker.borrow().has_pressed_mouse_buttons()
            {
                self.ivars().ipc.send_control(&ProxyToParentControl::Input {
                    window_id: wid,
                    event: ProxyInputPayload::Sync,
                });
            }
        }

        #[unsafe(method(cursorUpdate:))]
        fn cursor_update(&self, _event: &NSEvent) {
            if self.ivars().is_mouse_inside.get() {
                let cur = self.ivars().current_cursor.borrow().clone();
                if let Some(cur) = cur {
                    cur.set();
                }
            }
        }

        #[unsafe(method(mouseMoved:))]
        fn mouse_moved(&self, event: &NSEvent) {
            if self.ivars().watch_only.get() {
                return;
            }
            let wid = self.ivars().window_id.get();
            if wid == 0 {
                return;
            }
            self.ivars().is_mouse_inside.set(true);
            let now = Instant::now();
            if let Some(prev) = self.ivars().last_hover_sent.get() {
                let elapsed = now.duration_since(prev);
                let interval = Duration::from_millis(16);
                if elapsed < interval {
                    let (nx, ny) = self.event_to_normalized_point(event);
                    self.ivars().pending_hover_norm.set(Some((nx, ny)));
                    let gen = self.ivars().hover_flush_gen.get();
                    if self.ivars().scheduled_flush_gen.get() != Some(gen) {
                        self.ivars().scheduled_flush_gen.set(Some(gen));
                        let rem_ns = interval
                            .saturating_sub(elapsed)
                            .as_nanos()
                            .clamp(1_000_000, 16_000_000) as i64;
                        let when = DispatchTime::NOW.time(rem_ns);
                        let _ = DispatchQueue::main().after(when, move || {
                            let view_opt = ACTIVE_MANAGER.with(|cell| {
                                let mgr_rc = cell.borrow().clone()?;
                                let mgr = mgr_rc.try_borrow().ok()?;
                                mgr.windows.get(&wid).map(|w| w.view.clone())
                            });
                            if let Some(view) = view_opt {
                                if view.ivars().scheduled_flush_gen.get() == Some(gen)
                                    && view.ivars().hover_flush_gen.get() == gen
                                {
                                    view.ivars().scheduled_flush_gen.set(None);
                                    if let Some((px, py)) = view.ivars().pending_hover_norm.take() {
                                        if view.ivars().is_mouse_inside.get()
                                            && !view.ivars().watch_only.get()
                                        {
                                            view.ivars().last_hover_sent.set(Some(Instant::now()));
                                            view.ivars().ipc.send_control(
                                                &ProxyToParentControl::Input {
                                                    window_id: wid,
                                                    event: ProxyInputPayload::MouseMove {
                                                        x: px,
                                                        y: py,
                                                    },
                                                },
                                            );
                                        }
                                    }
                                }
                            }
                        });
                    }
                    return;
                }
            }
            self.ivars().last_hover_sent.set(Some(now));
            self.send_mouse_move(event);
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            if let Some(win) = self.window() {
                let _ = win.makeFirstResponder(Some(self));
            }
            let pt = event.locationInWindow();
            self.ivars().last_click_window_pt.set(Some((pt.x, pt.y)));
            self.ivars().is_local_left_down.set(true);
            self.ivars().did_start_local_drag_out.set(false);
            self.ivars().pending_drag_out.borrow_mut().clear();
            self.ivars().active_drag_out_ids.borrow_mut().clear();
            self.send_mouse_button(event, 0, true);
        }

        #[unsafe(method(mouseUp:))]
        fn mouse_up(&self, event: &NSEvent) {
            self.ivars().is_local_left_down.set(false);
            if self.ivars().did_start_local_drag_out.replace(false) {
                self.ivars().pending_drag_out.borrow_mut().clear();
                return;
            }
            let unclaimed: Vec<DragOutItemDescriptor> =
                self.ivars().pending_drag_out.borrow_mut().drain(..).collect();
            for item in unclaimed {
                drag_out_runtime().abandon_unclaimed(item.blob_id);
            }
            self.send_mouse_button(event, 0, false);
        }

        #[unsafe(method(mouseDragged:))]
        fn mouse_dragged(&self, event: &NSEvent) {
            if self.ivars().did_start_local_drag_out.get() {
                return;
            }
            let local = self.convertPoint_fromView(event.locationInWindow(), None);
            let bounds = self.bounds();
            let has_pending = !self.ivars().pending_drag_out.borrow().is_empty();
            if has_pending
                && should_trigger_drag_out(local.x, local.y, bounds.size.width, bounds.size.height)
            {
                let items: Vec<DragOutItemDescriptor> =
                    self.ivars().pending_drag_out.borrow_mut().drain(..).collect();
                self.begin_native_local_drag_out(&items, event);
                return;
            }
            self.send_mouse_move(event);
        }

        #[unsafe(method(rightMouseDown:))]
        fn right_mouse_down(&self, event: &NSEvent) {
            if !self.ivars().watch_only.get() {
                let app = NSApplication::sharedApplication(self.mtm());
                if !app.isActive() {
                    activate_self_app(&app);
                }
                if let Some(win) = self.window() {
                    if win.canBecomeKeyWindow() {
                        win.makeKeyAndOrderFront(None);
                    }
                    let _ = win.makeFirstResponder(Some(self));
                }
            }
            self.send_mouse_button(event, 1, true);
        }

        #[unsafe(method(rightMouseUp:))]
        fn right_mouse_up(&self, event: &NSEvent) {
            self.send_mouse_button(event, 1, false);
        }

        #[unsafe(method(rightMouseDragged:))]
        fn right_mouse_dragged(&self, event: &NSEvent) {
            self.send_mouse_move(event);
        }

        #[unsafe(method(otherMouseDown:))]
        fn other_mouse_down(&self, event: &NSEvent) {
            if let Some(win) = self.window() {
                let _ = win.makeFirstResponder(Some(self));
            }
            if let Some(btn) = macos_other_mouse_button_to_rc(event.buttonNumber()) {
                self.send_mouse_button(event, btn, true);
            }
        }

        #[unsafe(method(otherMouseUp:))]
        fn other_mouse_up(&self, event: &NSEvent) {
            if let Some(btn) = macos_other_mouse_button_to_rc(event.buttonNumber()) {
                self.send_mouse_button(event, btn, false);
            }
        }

        #[unsafe(method(otherMouseDragged:))]
        fn other_mouse_dragged(&self, event: &NSEvent) {
            self.send_mouse_move(event);
        }

        #[unsafe(method(scrollWheel:))]
        fn scroll_wheel(&self, event: &NSEvent) {
            if self.ivars().watch_only.get() {
                return;
            }
            let wid = self.ivars().window_id.get();
            if wid == 0 {
                return;
            }
            self.send_mouse_move(event);
            let dx = event
                .scrollingDeltaX()
                .round()
                .clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16;
            let dy = event
                .scrollingDeltaY()
                .round()
                .clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16;
            let payload = if event.hasPreciseScrollingDeltas() {
                ProxyInputPayload::MouseWheelPixel { dx, dy }
            } else if dy != 0 {
                ProxyInputPayload::MouseWheel {
                    delta: dy,
                    horizontal: false,
                }
            } else {
                ProxyInputPayload::MouseWheel {
                    delta: dx,
                    horizontal: true,
                }
            };
            self.ivars()
                .ipc
                .send_control(&ProxyToParentControl::Input {
                    window_id: wid,
                    event: payload,
                });
        }

        #[unsafe(method(magnifyWithEvent:))]
        fn magnify_with_event(&self, event: &NSEvent) {
            let phase = event.phase();
            let ended =
                phase.contains(NSEventPhase::Ended) || phase.contains(NSEventPhase::Cancelled);
            if self.ivars().watch_only.get() {
                self.ivars().pinch_zoom.borrow_mut().reset();
                return;
            }
            let wid = self.ivars().window_id.get();
            if wid == 0 {
                if ended {
                    self.ivars().pinch_zoom.borrow_mut().reset();
                }
                return;
            }
            let delta = event.magnification();
            let scancodes = self.ivars().pinch_zoom.borrow_mut().on_magnify(delta, ended);
            for scancode in scancodes {
                self.ivars().ipc.send_control(&ProxyToParentControl::Input {
                    window_id: wid,
                    event: ProxyInputPayload::Key {
                        scancode,
                        pressed: true,
                        modifiers: modifier_bits::LEFT_GUI,
                    },
                });
                self.ivars().ipc.send_control(&ProxyToParentControl::Input {
                    window_id: wid,
                    event: ProxyInputPayload::Key {
                        scancode,
                        pressed: false,
                        modifiers: modifier_bits::LEFT_GUI,
                    },
                });
            }
        }

        #[unsafe(method(flagsChanged:))]
        fn flags_changed(&self, event: &NSEvent) {
            if self.ivars().watch_only.get() {
                return;
            }
            let wid = self.ivars().window_id.get();
            if wid == 0 {
                return;
            }
            let vk = event.keyCode();
            let raw_flags = event.modifierFlags().0;
            let events = {
                let mut tracker = self.ivars().tracker.borrow_mut();
                resolve_modifier_flag_change_events(vk, raw_flags, &mut tracker)
            };
            for payload in events {
                self.ivars().ipc.send_control(&ProxyToParentControl::Input {
                    window_id: wid,
                    event: payload,
                });
            }
        }

        #[unsafe(method(performKeyEquivalent:))]
        fn perform_key_equivalent(&self, event: &NSEvent) -> bool {
            let wid = self.ivars().window_id.get();
            let mods = Self::event_mods(event);
            if event.r#type() == NSEventType::KeyDown
                && wid != 0
                && is_cmd_w_shortcut(event.keyCode(), mods)
            {
                // UX-P0-2：拦截 Cmd+W / Shift+Cmd+W 防止误关本地代理窗，并作为标准键盘按键（0x11）发往远端！
                if !self.ivars().watch_only.get() {
                    self.ivars().ipc.send_control(&ProxyToParentControl::Input {
                        window_id: wid,
                        event: ProxyInputPayload::Key {
                            scancode: 0x11,
                            pressed: true,
                            modifiers: mods,
                        },
                    });
                    self.ivars().ipc.send_control(&ProxyToParentControl::Input {
                        window_id: wid,
                        event: ProxyInputPayload::Key {
                            scancode: 0x11,
                            pressed: false,
                            modifiers: mods,
                        },
                    });
                }
                true
            } else {
                // SAFETY: 未命中 Cmd+W 时回退父类 `NSView::performKeyEquivalent:`，使 Cmd+H/Q/M 走系统菜单。
                let res: Bool = unsafe { msg_send![super(self), performKeyEquivalent: event] };
                res.as_bool()
            }
        }

        #[unsafe(method(keyDown:))]
        fn key_down(&self, event: &NSEvent) {
            if self.ivars().watch_only.get() {
                return;
            }
            let flags = event.modifierFlags();
            let is_shortcut = flags.contains(NSEventModifierFlags::Command)
                || flags.contains(NSEventModifierFlags::Control);
            let vk = event.keyCode();
            // CapsLock (`kVK_CapsLock = 0x39`) 唯一收口于 `flagsChanged:` 边沿脉冲归一化，
            // 严禁合成/重映射的 `Cmd+CapsLock` `keyDown:` 绕行注入未配对 `0x3A` 或污染 `pressed_keys`。
            if vk == 0x39 {
                return;
            }
            let has_marked = !self.ivars().marked_text.borrow().is_empty();

            if should_bypass_ime(vk, is_shortcut, has_marked) {
                if should_trigger_before_paste_shortcut(vk, is_shortcut, event.isARepeat()) {
                    self.ivars()
                        .ipc
                        .send_control(&ProxyToParentControl::BeforePasteShortcut);
                }
                if let Some(sc) = macos_vk_to_set1_scancode(vk, is_shortcut) {
                    let mods = Self::event_mods(event);
                    self.ivars()
                        .tracker
                        .borrow_mut()
                        .record_vk_down(vk, sc, mods);
                    let wid = self.ivars().window_id.get();
                    if wid != 0 {
                        self.ivars().ipc.send_control(&ProxyToParentControl::Input {
                            window_id: wid,
                            event: ProxyInputPayload::Key {
                                scancode: sc,
                                pressed: true,
                                modifiers: mods,
                            },
                        });
                    }
                }
                return;
            }
            // 普通文本输入走系统 IME (`NSTextInputClient`)，确保调用前零 RefCell 借用。
            let arr = NSArray::from_slice(&[event]);
            self.interpretKeyEvents(&arr);
        }

        #[unsafe(method(keyUp:))]
        fn key_up(&self, event: &NSEvent) {
            if self.ivars().watch_only.get() {
                return;
            }
            let flags = event.modifierFlags();
            let is_shortcut = flags.contains(NSEventModifierFlags::Command)
                || flags.contains(NSEventModifierFlags::Control);
            let vk = event.keyCode();
            if vk == 0x39 {
                return;
            }
            let mods = Self::event_mods(event);
            let resolved = {
                let mut tracker = self.ivars().tracker.borrow_mut();
                resolve_key_up_scancode(&mut tracker, vk, is_shortcut, mods)
            };
            if let Some(sc) = resolved {
                let wid = self.ivars().window_id.get();
                if wid != 0 {
                    self.ivars().ipc.send_control(&ProxyToParentControl::Input {
                        window_id: wid,
                        event: ProxyInputPayload::Key {
                            scancode: sc,
                            pressed: false,
                            modifiers: mods,
                        },
                    });
                }
            }
        }
    }

    unsafe impl NSTextInputClient for ProxyInteractiveView {
        #[unsafe(method(insertText:replacementRange:))]
        fn insert_text(&self, string: &AnyObject, _replacement_range: NSRange) {
            self.ivars().marked_text.borrow_mut().clear();
            self.refresh_preedit_pill();
            if self.ivars().watch_only.get() {
                return;
            }
            let text = extract_objc_text(string);
            let wid = self.ivars().window_id.get();
            if !text.is_empty() && wid != 0 {
                self.ivars()
                    .ipc
                    .send_control(&ProxyToParentControl::UnicodeText {
                        window_id: wid,
                        text,
                    });
            }
        }

        #[unsafe(method(doCommandBySelector:))]
        fn do_command_by_selector(&self, selector: Sel) {
            let has_marked = !self.ivars().marked_text.borrow().is_empty();
            if self.ivars().watch_only.get() || has_marked {
                return;
            }
            let wid = self.ivars().window_id.get();
            if wid == 0 {
                return;
            }
            let sel_name = selector.name().to_str().unwrap_or_default();
            if let Some(scancode) = ime_command_selector_to_set1_scancode(sel_name) {
                self.ivars().ipc.send_control(&ProxyToParentControl::Input {
                    window_id: wid,
                    event: ProxyInputPayload::Key {
                        scancode,
                        pressed: true,
                        modifiers: 0,
                    },
                });
                self.ivars().ipc.send_control(&ProxyToParentControl::Input {
                    window_id: wid,
                    event: ProxyInputPayload::Key {
                        scancode,
                        pressed: false,
                        modifiers: 0,
                    },
                });
            }
        }

        #[unsafe(method(setMarkedText:selectedRange:replacementRange:))]
        fn set_marked_text(
            &self,
            string: &AnyObject,
            _selected_range: NSRange,
            _replacement_range: NSRange,
        ) {
            let text = extract_objc_text(string);
            *self.ivars().marked_text.borrow_mut() = text;
            self.refresh_preedit_pill();
        }

        #[unsafe(method(unmarkText))]
        fn unmark_text(&self) {
            self.ivars().marked_text.borrow_mut().clear();
            self.refresh_preedit_pill();
        }

        #[unsafe(method(selectedRange))]
        fn selected_range(&self) -> NSRange {
            NSRange::new(0, 0)
        }

        #[unsafe(method(markedRange))]
        fn marked_range(&self) -> NSRange {
            let len = self.ivars().marked_text.borrow().encode_utf16().count();
            if len > 0 {
                NSRange::new(0, len)
            } else {
                NSRange::new(NSNotFound as usize, 0)
            }
        }

        #[unsafe(method(hasMarkedText))]
        fn has_marked_text(&self) -> bool {
            !self.ivars().marked_text.borrow().is_empty()
        }

        #[unsafe(method_id(attributedSubstringForProposedRange:actualRange:))]
        fn attributed_substring(
            &self,
            _range: NSRange,
            _actual_range: NSRangePointer,
        ) -> Option<Retained<NSAttributedString>> {
            None
        }

        #[unsafe(method_id(validAttributesForMarkedText))]
        fn valid_attributes_for_marked_text(&self) -> Retained<NSArray<NSAttributedStringKey>> {
            NSArray::new()
        }

        #[unsafe(method(firstRectForCharacterRange:actualRange:))]
        fn first_rect_for_character_range(
            &self,
            _range: NSRange,
            _actual_range: NSRangePointer,
        ) -> NSRect {
            let Some(win) = self.window() else {
                return CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(0.0, 0.0));
            };
            let wf = win.frame();
            let win_rect = Rect2D::new(wf.origin.x, wf.origin.y, wf.size.width, wf.size.height);
            let click_screen = self.ivars().last_click_window_pt.get().map(|(x, y)| {
                let sp = win.convertPointToScreen(CGPoint::new(x, y));
                (sp.x, sp.y)
            });
            let mp = NSEvent::mouseLocation();
            let r = compute_ime_candidate_rect(win_rect, click_screen, (mp.x, mp.y));
            CGRect::new(CGPoint::new(r.x, r.y), CGSize::new(r.width, r.height))
        }

        #[unsafe(method(characterIndexForPoint:))]
        fn character_index_for_point(&self, _point: NSPoint) -> NSUInteger {
            0
        }

        #[unsafe(method(preferredTextAccessoryPlacement))]
        fn preferred_text_accessory_placement(&self) -> NSTextCursorAccessoryPlacement {
            NSTextCursorAccessoryPlacement::Invisible
        }
    }

    unsafe impl NSDraggingDestination for ProxyInteractiveView {
        #[unsafe(method(draggingEntered:))]
        fn dragging_entered(&self, sender: &ProtocolObject<dyn NSDraggingInfo>) -> NSDragOperation {
            if self.ivars().watch_only.get()
                || self.ivars().is_floating_popover.get()
                || self.ivars().window_id.get() == 0
            {
                self.ivars().drop_overlay.set_active(false);
                return NSDragOperation::None;
            }
            let is_self = sender.draggingSource().is_some_and(|src| {
                std::ptr::eq(
                    Retained::as_ptr(&src).cast::<()>(),
                    (self as *const Self).cast::<()>(),
                )
            });
            let paths = extract_file_urls_from_dragging(sender);
            let valid =
                filter_valid_drag_in_paths(&paths, self.ivars().is_floating_popover.get(), is_self);
            if valid.is_empty() {
                self.ivars().drop_overlay.set_active(false);
                NSDragOperation::None
            } else {
                self.ivars().drop_overlay.set_active(true);
                NSDragOperation::Copy
            }
        }

        #[unsafe(method(draggingExited:))]
        fn dragging_exited(&self, _sender: Option<&ProtocolObject<dyn NSDraggingInfo>>) {
            self.ivars().drop_overlay.set_active(false);
        }

        #[unsafe(method(draggingEnded:))]
        fn dragging_ended(&self, _sender: &ProtocolObject<dyn NSDraggingInfo>) {
            self.ivars().drop_overlay.set_active(false);
        }

        #[unsafe(method(performDragOperation:))]
        fn perform_drag_operation(&self, sender: &ProtocolObject<dyn NSDraggingInfo>) -> bool {
            self.ivars().drop_overlay.set_active(false);
            let wid = self.ivars().window_id.get();
            if self.ivars().watch_only.get()
                || self.ivars().is_floating_popover.get()
                || wid == 0
            {
                false
            } else {
                let is_self = sender.draggingSource().is_some_and(|src| {
                    std::ptr::eq(
                        Retained::as_ptr(&src).cast::<()>(),
                        (self as *const Self).cast::<()>(),
                    )
                });
                let paths = extract_file_urls_from_dragging(sender);
                let valid = filter_valid_drag_in_paths(
                    &paths,
                    self.ivars().is_floating_popover.get(),
                    is_self,
                );
                if valid.is_empty() {
                    false
                } else {
                    let loc = self.convertPoint_fromView(sender.draggingLocation(), None);
                    let bounds = self.bounds();
                    let (rw, rh) = self.ivars().remote_logical_size.get();
                    let rx = if bounds.size.width > 0.0 {
                        ((loc.x / bounds.size.width).clamp(0.0, 1.0) * rw).round() as i32
                    } else {
                        0
                    };
                    let ry = if bounds.size.height > 0.0 {
                        ((1.0 - (loc.y / bounds.size.height)).clamp(0.0, 1.0) * rh).round()
                            as i32
                    } else {
                        0
                    };
                    let file_paths: Vec<String> = valid
                        .into_iter()
                        .map(|p| p.to_string_lossy().into_owned())
                        .collect();
                    self.ivars()
                        .ipc
                        .send_control(&ProxyToParentControl::FileDrop {
                            window_id: wid,
                            x: rx,
                            y: ry,
                            file_paths,
                        });
                    true
                }
            }
        }
    }

    unsafe impl NSDraggingSource for ProxyInteractiveView {
        #[unsafe(method(draggingSession:sourceOperationMaskForDraggingContext:))]
        fn source_operation_mask(
            &self,
            _session: &NSDraggingSession,
            _context: NSDraggingContext,
        ) -> NSDragOperation {
            NSDragOperation::Copy
        }

        #[unsafe(method(draggingSession:endedAtPoint:operation:))]
        fn dragging_session_ended(
            &self,
            _session: &NSDraggingSession,
            _screen_point: NSPoint,
            operation: NSDragOperation,
        ) {
            let ids: Vec<u64> = self
                .ivars()
                .active_drag_out_ids
                .borrow_mut()
                .drain(..)
                .collect();
            self.ivars().is_local_left_down.set(false);
            self.ivars().did_start_local_drag_out.set(false);
            self.ivars().pending_drag_out.borrow_mut().clear();
            drag_out_runtime().note_dragging_session_ended(ids, operation == NSDragOperation::None);
        }
    }
);
