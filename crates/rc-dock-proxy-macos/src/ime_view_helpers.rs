//! `ProxyInteractiveView` 辅助方法：构造、占位加载指示器、状态横幅、预编辑拼音胶囊、防卡键释放、
//! 全 12 种光标切换、Live Resize 重力切换、原生拖出发起与粘贴板文件解析。

#![cfg(target_os = "macos")]

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{msg_send, DefinedClass, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSColor, NSControlSize, NSCursor, NSDraggingInfo, NSEvent, NSEventModifierFlags, NSFont,
    NSPasteboardTypeFileURL, NSProgressIndicator, NSProgressIndicatorStyle, NSScreen,
    NSTextAlignment, NSTextField,
};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_foundation::{NSArray, NSAttributedString, NSString};
use objc2_quartz_core::{kCAGravityResize, kCAGravityTopLeft, CAMetalLayer, CATransaction};

use crate::drag_drop::DragOutItemDescriptor;
use crate::drag_drop_appkit::drag_out_runtime;
use crate::drop_overlay_appkit::{FileDropOverlayView, ImePreEditPillView, StatusBannerView};
use crate::ime_view::{
    macos_raw_flags_to_rc_bits, normalize_view_point_to_u16, PinchZoomAccumulator,
    PressedInputTracker, RemoteCursorKind,
};
use crate::ime_view_appkit::{InteractiveViewIvars, ProxyInteractiveView};
use crate::ipc::{DockProxyIpcClient, ProxyInputPayload, ProxyToParentControl};

fn format_loading_caption(title: &str) -> String {
    let trimmed = title.trim();
    if trimmed.is_empty() {
        "正在连接远端窗口画面…".to_string()
    } else {
        format!("正在连接「{trimmed}」画面…")
    }
}

fn normal_backing_color() -> Retained<NSColor> {
    NSColor::colorWithSRGBRed_green_blue_alpha(0.11, 0.12, 0.14, 0.96)
}

impl ProxyInteractiveView {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        mtm: MainThreadMarker,
        frame: CGRect,
        ipc: Arc<DockProxyIpcClient>,
        metal_layer: Retained<CAMetalLayer>,
        window_id: u32,
        initial_title: &str,
        is_floating_popover: bool,
    ) -> Retained<Self> {
        // 在 `MetalRenderer::from_raw_layer` 接管前立即同步初始 frame、缩放因子与重力，杜绝首帧 0x0 渲染目标。
        let initial_scale = NSScreen::mainScreen(mtm)
            .map(|s| s.backingScaleFactor())
            .filter(|&s| s > 0.0)
            .unwrap_or(2.0);
        CATransaction::begin();
        CATransaction::setDisableActions(true);
        metal_layer.setFrame(CGRect::new(CGPoint::new(0.0, 0.0), frame.size));
        metal_layer.setContentsScale(initial_scale);
        // SAFETY: `kCAGravityResize` 为 QuartzCore 静态常量引用。
        metal_layer.setContentsGravity(unsafe { kCAGravityResize });
        metal_layer.setZPosition(-1.0);
        CATransaction::commit();

        let loading_spinner = NSProgressIndicator::initWithFrame(
            NSProgressIndicator::alloc(mtm),
            CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(32.0, 32.0)),
        );
        loading_spinner.setStyle(NSProgressIndicatorStyle::Spinning);
        loading_spinner.setIndeterminate(true);
        loading_spinner.setControlSize(NSControlSize::Regular);
        loading_spinner.setDisplayedWhenStopped(false);
        loading_spinner.sizeToFit();
        loading_spinner.setWantsLayer(true);
        loading_spinner.setHidden(is_floating_popover);
        if !is_floating_popover {
            // SAFETY: 主线程启动不确定旋转加载指示器。
            unsafe {
                loading_spinner.startAnimation(None);
            }
        }

        let loading_label = NSTextField::labelWithString(
            &NSString::from_str(&format_loading_caption(initial_title)),
            mtm,
        );
        loading_label.setFont(Some(&NSFont::systemFontOfSize(13.5)));
        loading_label.setTextColor(Some(&NSColor::colorWithSRGBRed_green_blue_alpha(
            1.0, 1.0, 1.0, 0.85,
        )));
        loading_label.setAlignment(NSTextAlignment::Center);
        loading_label.setWantsLayer(true);
        loading_label.setHidden(is_floating_popover);

        let drop_overlay = FileDropOverlayView::new(mtm);
        let status_banner = StatusBannerView::new(mtm, Arc::clone(&ipc));
        let preedit_pill = ImePreEditPillView::new(mtm);

        let mut tracker = PressedInputTracker::new();
        tracker.set_caps_lock_state(Some(
            NSEvent::modifierFlags_class().contains(NSEventModifierFlags::CapsLock),
        ));
        let ivars = InteractiveViewIvars {
            ipc,
            metal_layer: metal_layer.clone(),
            loading_spinner: loading_spinner.clone(),
            loading_label: loading_label.clone(),
            drop_overlay: drop_overlay.clone(),
            status_banner: status_banner.clone(),
            preedit_pill: preedit_pill.clone(),
            has_first_frame: Cell::new(false),
            window_id: Cell::new(window_id),
            is_floating_popover: Cell::new(is_floating_popover),
            watch_only: Cell::new(false),
            remote_logical_size: Cell::new((960.0, 680.0)),
            marked_text: RefCell::new(String::new()),
            last_click_window_pt: Cell::new(None),
            last_hover_sent: Cell::new(None),
            pending_hover_norm: Cell::new(None),
            hover_flush_gen: Cell::new(0),
            scheduled_flush_gen: Cell::new(None),
            tracker: RefCell::new(tracker),
            pinch_zoom: RefCell::new(PinchZoomAccumulator::new()),
            is_local_left_down: Cell::new(false),
            did_start_local_drag_out: Cell::new(false),
            pending_drag_out: RefCell::new(Vec::new()),
            active_drag_out_ids: RefCell::new(Vec::new()),
            tracking_area: RefCell::new(None),
            current_cursor: RefCell::new(None),
            is_mouse_inside: Cell::new(false),
        };
        let this = Self::alloc(mtm).set_ivars(ivars);
        // SAFETY: 位于主线程，调用父类 `NSView::initWithFrame:` 初始化视图。
        let view: Retained<Self> = unsafe { msg_send![super(this), initWithFrame: frame] };
        view.setWantsLayer(true);
        if let Some(root_layer) = view.layer() {
            // 圆角仅由 `ProxyContainerView` 对 Normal 窗口统一裁剪，弹窗强制 cornerRadius = 0.0。
            root_layer.setCornerRadius(0.0);
            root_layer.setMasksToBounds(false);
            if !is_floating_popover {
                let bg = normal_backing_color();
                root_layer.setBackgroundColor(Some(&bg.CGColor()));
            }
            root_layer.addSublayer(&metal_layer);
        }
        view.addSubview(&loading_spinner);
        if let Some(layer) = loading_spinner.layer() {
            layer.setZPosition(1.0);
        }
        view.addSubview(&loading_label);
        if let Some(layer) = loading_label.layer() {
            layer.setZPosition(1.0);
        }
        view.addSubview(&preedit_pill);
        view.addSubview(&status_banner);
        view.addSubview(&drop_overlay);
        view.layout_loading_placeholder(frame.size);
        drop_overlay.layout_in_parent(frame.size);
        status_banner.layout_in_parent(frame.size);

        // SAFETY: `NSPasteboardTypeFileURL` 为系统常量静态字符串。
        let file_url_type = unsafe { NSPasteboardTypeFileURL };
        let types = NSArray::from_slice(&[file_url_type]);
        view.registerForDraggedTypes(&types);
        view
    }

    pub(crate) fn refresh_metal_backing_scale(&self) {
        let scale = self
            .window()
            .map(|w| w.backingScaleFactor())
            .filter(|&s| s > 0.0)
            .unwrap_or(2.0);
        CATransaction::begin();
        CATransaction::setDisableActions(true);
        self.ivars().metal_layer.setContentsScale(scale);
        CATransaction::commit();
    }

    /// 拖拽 Live Resize 期间将 `metal_layer` 设为 `kCAGravityTopLeft` 防止画面拉伸形变，结束拖拽恢复 `kCAGravityResize`。
    pub(crate) fn set_live_resizing_gravity(&self, live: bool) {
        CATransaction::begin();
        CATransaction::setDisableActions(true);
        // SAFETY: `kCAGravityTopLeft` 与 `kCAGravityResize` 为 QuartzCore 静态常量引用。
        let gravity = unsafe {
            if live {
                kCAGravityTopLeft
            } else {
                kCAGravityResize
            }
        };
        self.ivars().metal_layer.setContentsGravity(gravity);
        CATransaction::commit();
    }

    pub(crate) fn layout_loading_placeholder(&self, parent_size: CGSize) {
        let spin_size = self.ivars().loading_spinner.frame().size;
        let sw = spin_size.width.max(24.0);
        let sh = spin_size.height.max(24.0);
        let label_w = (parent_size.width - 40.0).max(120.0);
        let label_h = 24.0;
        let gap = 10.0;
        let total_h = sh + gap + label_h;
        let base_y = ((parent_size.height - total_h) * 0.5).max(8.0);
        let label_x = ((parent_size.width - label_w) * 0.5).max(8.0);
        let spin_x = ((parent_size.width - sw) * 0.5).max(8.0);
        self.ivars().loading_label.setFrame(CGRect::new(
            CGPoint::new(label_x, base_y),
            CGSize::new(label_w, label_h),
        ));
        self.ivars().loading_spinner.setFrame(CGRect::new(
            CGPoint::new(spin_x, base_y + label_h + gap),
            CGSize::new(sw, sh),
        ));
    }

    pub(crate) fn refresh_preedit_pill(&self) {
        let marked = self.ivars().marked_text.borrow().clone();
        let bounds = self.bounds();
        let anchor_local = self.ivars().last_click_window_pt.get().map(|(wx, wy)| {
            let local = self.convertPoint_fromView(CGPoint::new(wx, wy), None);
            (local.x, local.y)
        });
        self.ivars()
            .preedit_pill
            .update_marked_text(&marked, bounds.size, anchor_local);
    }

    pub(crate) fn update_title(&self, title: &str) {
        if !self.ivars().has_first_frame.get() {
            self.ivars()
                .loading_label
                .setStringValue(&NSString::from_str(&format_loading_caption(title)));
        }
    }

    pub(crate) fn update_status_banner(
        &self,
        reconnecting: Option<(u32, u32)>,
        host_screen_locked: bool,
        can_desktop_unlock: bool,
    ) {
        if self.ivars().is_floating_popover.get() {
            self.ivars().status_banner.setHidden(true);
            return;
        }
        let allow_unlock = can_desktop_unlock && !self.ivars().watch_only.get();
        self.ivars()
            .status_banner
            .update_state(reconnecting, host_screen_locked, allow_unlock);
        self.ivars()
            .status_banner
            .layout_in_parent(self.bounds().size);
    }

    pub(crate) fn set_is_floating_popover(&self, is_popover: bool) {
        self.ivars().is_floating_popover.set(is_popover);
        let hide_loading = is_popover || self.ivars().has_first_frame.get();
        self.ivars().loading_label.setHidden(hide_loading);
        self.ivars().loading_spinner.setHidden(hide_loading);
        if hide_loading {
            // SAFETY: 主线程停止加载动画。
            unsafe {
                self.ivars().loading_spinner.stopAnimation(None);
            }
        }
        if is_popover {
            self.ivars().drop_overlay.set_active(false);
            self.ivars().status_banner.setHidden(true);
        }
        if let Some(root_layer) = self.layer() {
            if is_popover {
                root_layer.setBackgroundColor(None);
            } else {
                let bg = normal_backing_color();
                root_layer.setBackgroundColor(Some(&bg.CGColor()));
            }
        }
    }

    pub(crate) fn mark_first_frame_presented(&self) {
        self.ivars().has_first_frame.set(true);
        self.ivars().loading_label.setHidden(true);
        self.ivars().loading_spinner.setHidden(true);
        // SAFETY: 主线程停止首帧加载旋转指示器。
        unsafe {
            self.ivars().loading_spinner.stopAnimation(None);
        }
    }

    pub(crate) fn sync_caps_lock_baseline_from_os(&self) {
        let caps_on = NSEvent::modifierFlags_class().contains(NSEventModifierFlags::CapsLock);
        self.ivars()
            .tracker
            .borrow_mut()
            .set_caps_lock_state(Some(caps_on));
    }

    pub(crate) fn release_all_pressed_inputs(&self) {
        self.cancel_pending_hover_flush();
        let wid = self.ivars().window_id.get();
        let releases = self.ivars().tracker.borrow_mut().release_all();
        self.ivars().pinch_zoom.borrow_mut().reset();
        if wid == 0 {
            return;
        }
        for ev in releases {
            self.ivars().ipc.send_control(&ProxyToParentControl::Input {
                window_id: wid,
                event: ev,
            });
        }
    }

    pub(crate) fn deliver_drag_out_item(&self, desc: DragOutItemDescriptor) -> bool {
        if !self.ivars().is_local_left_down.get() || self.ivars().did_start_local_drag_out.get() {
            return false;
        }
        let mut pending = self.ivars().pending_drag_out.borrow_mut();
        if !pending.iter().any(|d| d.blob_id == desc.blob_id) {
            pending.push(desc);
        }
        true
    }

    pub(crate) fn apply_remote_cursor(&self, kind: &str) {
        let cursor = match RemoteCursorKind::from_wire(kind) {
            RemoteCursorKind::Arrow => NSCursor::arrowCursor(),
            RemoteCursorKind::IBeam => NSCursor::IBeamCursor(),
            RemoteCursorKind::PointingHand => NSCursor::pointingHandCursor(),
            #[allow(deprecated)]
            RemoteCursorKind::ResizeLeftRight => NSCursor::resizeLeftRightCursor(),
            #[allow(deprecated)]
            RemoteCursorKind::ResizeUpDown => NSCursor::resizeUpDownCursor(),
            #[allow(deprecated)]
            RemoteCursorKind::ResizeLeft => NSCursor::resizeLeftCursor(),
            #[allow(deprecated)]
            RemoteCursorKind::ResizeRight => NSCursor::resizeRightCursor(),
            #[allow(deprecated)]
            RemoteCursorKind::ResizeUp => NSCursor::resizeUpCursor(),
            #[allow(deprecated)]
            RemoteCursorKind::ResizeDown => NSCursor::resizeDownCursor(),
            RemoteCursorKind::OpenHand => NSCursor::openHandCursor(),
            RemoteCursorKind::ClosedHand => NSCursor::closedHandCursor(),
            RemoteCursorKind::Crosshair => NSCursor::crosshairCursor(),
        };
        // 先写入并立即释放 `RefCell` 借用，再调用 `NSCursor::set()`。
        *self.ivars().current_cursor.borrow_mut() = Some(cursor.clone());
        if self.ivars().is_mouse_inside.get() {
            cursor.set();
        }
    }

    pub(crate) fn event_mods(event: &NSEvent) -> u8 {
        macos_raw_flags_to_rc_bits(event.modifierFlags().0)
    }

    pub(crate) fn cancel_pending_hover_flush(&self) {
        self.ivars().pending_hover_norm.set(None);
        self.ivars()
            .hover_flush_gen
            .set(self.ivars().hover_flush_gen.get().wrapping_add(1));
        self.ivars().scheduled_flush_gen.set(None);
    }

    pub(crate) fn event_to_normalized_point(&self, event: &NSEvent) -> (u16, u16) {
        let local = self.convertPoint_fromView(event.locationInWindow(), None);
        let b = self.bounds();
        normalize_view_point_to_u16(local.x, local.y, b.size.width, b.size.height)
    }

    pub(crate) fn send_mouse_move(&self, event: &NSEvent) {
        self.cancel_pending_hover_flush();
        if self.ivars().watch_only.get() {
            return;
        }
        let wid = self.ivars().window_id.get();
        if wid == 0 {
            return;
        }
        let (nx, ny) = self.event_to_normalized_point(event);
        self.ivars().ipc.send_control(&ProxyToParentControl::Input {
            window_id: wid,
            event: ProxyInputPayload::MouseMove { x: nx, y: ny },
        });
    }

    pub(crate) fn send_mouse_button(&self, event: &NSEvent, button: u8, pressed: bool) {
        if self.ivars().watch_only.get() {
            return;
        }
        let wid = self.ivars().window_id.get();
        if wid == 0 {
            return;
        }
        self.send_mouse_move(event);
        self.ivars()
            .tracker
            .borrow_mut()
            .record_mouse_button(button, pressed);
        self.ivars().ipc.send_control(&ProxyToParentControl::Input {
            window_id: wid,
            event: ProxyInputPayload::MouseButton { button, pressed },
        });
    }

    pub(crate) fn begin_native_local_drag_out(
        &self,
        items: &[DragOutItemDescriptor],
        event: &NSEvent,
    ) {
        if self.ivars().did_start_local_drag_out.get() || items.is_empty() {
            return;
        }
        let mtm = self.mtm();
        let local_pt = self.convertPoint_fromView(event.locationInWindow(), None);
        let mut drag_items = Vec::new();
        let mut claimed_ids = Vec::new();
        for (idx, desc) in items.iter().enumerate() {
            if let Some(item) = drag_out_runtime().make_dragging_item(mtm, desc, local_pt, idx) {
                drag_items.push(item);
                claimed_ids.push(desc.blob_id);
            }
        }
        if drag_items.is_empty() {
            return;
        }
        self.ivars().did_start_local_drag_out.set(true);
        *self.ivars().active_drag_out_ids.borrow_mut() = claimed_ids;

        // 安全取消远端正在进行的拖拽：先将光标移到非投递区左上角再发 Esc，45ms 后补发 Esc + 左键抬起。
        let wid = self.ivars().window_id.get();
        if wid != 0 {
            let ipc = Arc::clone(&self.ivars().ipc);
            ipc.send_control(&ProxyToParentControl::Input {
                window_id: wid,
                event: ProxyInputPayload::MouseMove { x: 100, y: 100 },
            });
            ipc.send_control(&ProxyToParentControl::Input {
                window_id: wid,
                event: ProxyInputPayload::Key {
                    scancode: 0x01,
                    pressed: true,
                    modifiers: 0,
                },
            });
            ipc.send_control(&ProxyToParentControl::Input {
                window_id: wid,
                event: ProxyInputPayload::Key {
                    scancode: 0x01,
                    pressed: false,
                    modifiers: 0,
                },
            });
            let _ = std::thread::Builder::new()
                .name("rc-drag-cancel-remote".to_string())
                .spawn(move || {
                    std::thread::sleep(Duration::from_millis(45));
                    ipc.send_control(&ProxyToParentControl::Input {
                        window_id: wid,
                        event: ProxyInputPayload::Key {
                            scancode: 0x01,
                            pressed: true,
                            modifiers: 0,
                        },
                    });
                    ipc.send_control(&ProxyToParentControl::Input {
                        window_id: wid,
                        event: ProxyInputPayload::Key {
                            scancode: 0x01,
                            pressed: false,
                            modifiers: 0,
                        },
                    });
                    ipc.send_control(&ProxyToParentControl::Input {
                        window_id: wid,
                        event: ProxyInputPayload::MouseButton {
                            button: 0,
                            pressed: false,
                        },
                    });
                });
        }

        let refs: Vec<&objc2_app_kit::NSDraggingItem> =
            drag_items.iter().map(Retained::as_ref).collect();
        let ns_items = NSArray::from_slice(&refs);
        let session = self.beginDraggingSessionWithItems_event_source(
            &ns_items,
            event,
            ProtocolObject::from_ref(self),
        );
        session.setAnimatesToStartingPositionsOnCancelOrFail(false);
    }
}

pub(crate) fn extract_objc_text(obj: &AnyObject) -> String {
    if let Some(ns_str) = obj.downcast_ref::<NSString>() {
        return ns_str.to_string();
    }
    if let Some(attr) = obj.downcast_ref::<NSAttributedString>() {
        return attr.string().to_string();
    }
    String::new()
}

pub(crate) fn extract_file_urls_from_dragging(
    sender: &ProtocolObject<dyn NSDraggingInfo>,
) -> Vec<PathBuf> {
    let pb = sender.draggingPasteboard();
    let Some(items) = pb.pasteboardItems() else {
        return Vec::new();
    };
    // SAFETY: `NSPasteboardTypeFileURL` 为 AppKit 静态常量。
    let url_type = unsafe { NSPasteboardTypeFileURL };
    let mut out = Vec::new();
    for item in items {
        if let Some(url_str) = item.stringForType(url_type) {
            if let Some(url) = objc2_foundation::NSURL::URLWithString(&url_str) {
                if let Some(path_ns) = url.path() {
                    out.push(PathBuf::from(path_ns.to_string()));
                }
            }
        }
    }
    out
}
