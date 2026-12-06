//! macOS 原生 `ProxyInteractiveView`（`NSView` + `NSTextInputClient` + `NSDraggingDestination` + `NSDraggingSource`）。

#![cfg(target_os = "macos")]

use crate::ime_view_helpers::{extract_file_urls_from_dragging, extract_objc_text};
use std::cell::{Cell, RefCell};
use std::sync::Arc;
use std::time::{Duration, Instant};

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Bool, NSObjectProtocol, ProtocolObject, Sel};
use objc2::{define_class, msg_send, sel, AnyThread, DefinedClass, MainThreadOnly};
use objc2_app_kit::{
    NSCursor, NSDragOperation, NSDraggingContext, NSDraggingDestination, NSDraggingInfo,
    NSDraggingSession, NSDraggingSource, NSEvent, NSEventModifierFlags, NSEventType,
    NSTextCursorAccessoryPlacement, NSTextField, NSTextInputClient, NSTrackingArea,
    NSTrackingAreaOptions, NSView,
};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_foundation::{
    NSArray, NSAttributedString, NSAttributedStringKey, NSNotFound, NSPoint, NSRange,
    NSRangePointer, NSRect, NSUInteger,
};
use objc2_quartz_core::{CAMetalLayer, CATransaction};

use crate::drag_drop::{
    filter_valid_drag_in_paths, should_trigger_drag_out, DragOutItemDescriptor,
};
use crate::drag_drop_appkit::drag_out_runtime;
use crate::hover_bar_appkit::HoverTitlebarView;
use crate::ime_view::{
    compute_ime_candidate_rect, is_cmd_w_shortcut, macos_vk_to_set1_scancode, should_bypass_ime,
    PressedInputTracker, Rect2D,
};
use crate::ipc::{DockProxyIpcClient, ProxyInputPayload, ProxyToParentControl};

/// 供 `ProxyInteractiveView` 持有的内部可变状态。
pub(crate) struct InteractiveViewIvars {
    pub(crate) ipc: Arc<DockProxyIpcClient>,
    pub(crate) metal_layer: Retained<CAMetalLayer>,
    pub(crate) hover_bar: Retained<HoverTitlebarView>,
    pub(crate) loading_label: Retained<NSTextField>,
    pub(crate) has_first_frame: Cell<bool>,
    pub(crate) window_id: Cell<u32>,
    pub(crate) is_floating_popover: Cell<bool>,
    pub(crate) watch_only: Cell<bool>,
    pub(crate) remote_logical_size: Cell<(f64, f64)>,
    pub(crate) marked_text: RefCell<String>,
    pub(crate) last_click_window_pt: Cell<Option<(f64, f64)>>,
    pub(crate) last_hover_sent: Cell<Option<Instant>>,
    pub(crate) tracker: RefCell<PressedInputTracker>,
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
            self.ivars().hover_bar.layout_in_parent(bounds.size);
            self.layout_loading_label(bounds.size);
        }

        #[unsafe(method(updateTrackingAreas))]
        fn update_tracking_areas(&self) {
            // SAFETY: 覆写 `NSView::updateTrackingAreas` 时调用父类实现。
            unsafe {
                let _: () = msg_send![super(self), updateTrackingAreas];
            }
            if let Some(old) = self.ivars().tracking_area.borrow_mut().take() {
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
            self.update_hover_bar_for_event(event);
            if let Some(cur) = self.ivars().current_cursor.borrow().as_ref() {
                cur.set();
            }
        }

        #[unsafe(method(mouseExited:))]
        fn mouse_exited(&self, _event: &NSEvent) {
            self.ivars().is_mouse_inside.set(false);
            self.ivars().hover_bar.set_hovered(false);
            NSCursor::arrowCursor().set();
        }

        #[unsafe(method(cursorUpdate:))]
        fn cursor_update(&self, _event: &NSEvent) {
            if self.ivars().is_mouse_inside.get() {
                if let Some(cur) = self.ivars().current_cursor.borrow().as_ref() {
                    cur.set();
                }
            }
        }

        #[unsafe(method(mouseMoved:))]
        fn mouse_moved(&self, event: &NSEvent) {
            self.update_hover_bar_for_event(event);
            if self.ivars().watch_only.get() {
                return;
            }
            if !self.ivars().hover_bar.isHidden() {
                let local = self.convertPoint_fromView(event.locationInWindow(), None);
                let bar_frame = self.ivars().hover_bar.frame();
                if local.x >= bar_frame.origin.x
                    && local.x <= bar_frame.origin.x + bar_frame.size.width
                    && local.y >= bar_frame.origin.y
                    && local.y <= bar_frame.origin.y + bar_frame.size.height
                {
                    return;
                }
            }
            let now = Instant::now();
            if self
                .ivars()
                .last_hover_sent
                .get()
                .is_some_and(|prev| now.duration_since(prev) < Duration::from_millis(16))
            {
                return;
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
            if let Some(win) = self.window() {
                let _ = win.makeFirstResponder(Some(self));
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
            self.send_mouse_button(event, 2, true);
        }

        #[unsafe(method(otherMouseUp:))]
        fn other_mouse_up(&self, event: &NSEvent) {
            self.send_mouse_button(event, 2, false);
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
            let dx = event.scrollingDeltaX().round().clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16;
            let dy = event.scrollingDeltaY().round().clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16;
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
                .send_control(&ProxyToParentControl::Input { window_id: wid, event: payload });
        }

        #[unsafe(method(performKeyEquivalent:))]
        fn perform_key_equivalent(&self, event: &NSEvent) -> bool {
            let wid = self.ivars().window_id.get();
            let mods = Self::event_mods(event);
            if event.r#type() == NSEventType::KeyDown
                && wid != 0
                && is_cmd_w_shortcut(event.keyCode(), mods)
            {
                if !self.ivars().watch_only.get() {
                    self.ivars()
                        .ipc
                        .send_control(&ProxyToParentControl::CloseRemoteWindow {
                            window_id: wid,
                        });
                }
                true
            } else {
                // SAFETY: 未命中拦截时回退父类 `NSView::performKeyEquivalent:`。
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
            let has_marked = !self.ivars().marked_text.borrow().is_empty();

            if should_bypass_ime(vk, is_shortcut, has_marked) {
                if flags.contains(NSEventModifierFlags::Command) && vk == 9 {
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
            // 普通文本输入走系统 IME (`NSTextInputClient`)。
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
            let mods = Self::event_mods(event);
            // 优先使用 `keyDown` 按原始 `vk` 记录的扫描码释放，杜绝 `Cmd+Keypad` 先松 `Cmd` 卡键。
            let resolved = if let Some(recorded_sc) =
                self.ivars().tracker.borrow_mut().release_vk_up(vk, mods)
            {
                Some(recorded_sc)
            } else if let Some(sc) = macos_vk_to_set1_scancode(vk, is_shortcut) {
                let was_tracked = self.ivars().tracker.borrow().is_key_pressed(sc);
                if is_shortcut || crate::ime_view::is_non_text_control_vk(vk) || was_tracked {
                    self.ivars().tracker.borrow_mut().record_key(sc, false, mods);
                    Some(sc)
                } else {
                    None
                }
            } else {
                None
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
            if self.ivars().watch_only.get()
                || !self.ivars().marked_text.borrow().is_empty()
            {
                return;
            }
            let wid = self.ivars().window_id.get();
            if wid == 0 {
                return;
            }
            if selector == sel!(insertNewline:)
                || selector == sel!(insertLineBreak:)
                || selector == sel!(insertNewlineIgnoringFieldEditor:)
            {
                // Set 1 Return = 0x1C。
                self.ivars().ipc.send_control(&ProxyToParentControl::Input {
                    window_id: wid,
                    event: ProxyInputPayload::Key {
                        scancode: 0x1C,
                        pressed: true,
                        modifiers: 0,
                    },
                });
                self.ivars().ipc.send_control(&ProxyToParentControl::Input {
                    window_id: wid,
                    event: ProxyInputPayload::Key {
                        scancode: 0x1C,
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
            *self.ivars().marked_text.borrow_mut() = extract_objc_text(string);
        }

        #[unsafe(method(unmarkText))]
        fn unmark_text(&self) {
            self.ivars().marked_text.borrow_mut().clear();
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
                return NSDragOperation::None;
            }
            let is_self = sender.draggingSource().is_some_and(|src| {
                std::ptr::eq(
                    Retained::as_ptr(&src).cast::<()>(),
                    (self as *const Self).cast::<()>(),
                )
            });
            let paths = extract_file_urls_from_dragging(sender);
            let valid = filter_valid_drag_in_paths(&paths, self.ivars().is_floating_popover.get(), is_self);
            if valid.is_empty() {
                NSDragOperation::None
            } else {
                NSDragOperation::Copy
            }
        }

        #[unsafe(method(performDragOperation:))]
        fn perform_drag_operation(&self, sender: &ProtocolObject<dyn NSDraggingInfo>) -> bool {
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
