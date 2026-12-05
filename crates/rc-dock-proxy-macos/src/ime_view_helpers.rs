//! `ProxyInteractiveView` 辅助方法：构造、防卡键释放、光标切换、原生拖出发起与粘贴板文件解析。

#![cfg(target_os = "macos")]

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{msg_send, DefinedClass, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSCursor, NSDraggingInfo, NSEvent, NSEventModifierFlags, NSPasteboardTypeFileURL,
};
use objc2_core_foundation::CGRect;
use objc2_foundation::{NSArray, NSAttributedString, NSString};
use objc2_quartz_core::CAMetalLayer;

use crate::drag_drop::DragOutItemDescriptor;
use crate::drag_drop_appkit::drag_out_runtime;
use crate::ime_view::{
    macos_modifiers_to_rc_bits, normalize_view_point_to_u16, PressedInputTracker,
};
use crate::ime_view_appkit::{InteractiveViewIvars, ProxyInteractiveView};
use crate::ipc::{DockProxyIpcClient, ProxyInputPayload, ProxyToParentControl};

impl ProxyInteractiveView {
    pub(crate) fn new(
        mtm: MainThreadMarker,
        frame: CGRect,
        ipc: Arc<DockProxyIpcClient>,
        metal_layer: Retained<CAMetalLayer>,
        window_id: u32,
    ) -> Retained<Self> {
        let ivars = InteractiveViewIvars {
            ipc,
            metal_layer: metal_layer.clone(),
            window_id: Cell::new(window_id),
            is_floating_popover: Cell::new(false),
            watch_only: Cell::new(false),
            remote_logical_size: Cell::new((960.0, 680.0)),
            marked_text: RefCell::new(String::new()),
            last_click_window_pt: Cell::new(None),
            last_hover_sent: Cell::new(None),
            tracker: RefCell::new(PressedInputTracker::new()),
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
            root_layer.setCornerRadius(10.0);
            root_layer.setMasksToBounds(true);
            root_layer.addSublayer(&metal_layer);
        }
        // SAFETY: `NSPasteboardTypeFileURL` 为系统常量静态字符串。
        let file_url_type = unsafe { NSPasteboardTypeFileURL };
        let types = NSArray::from_slice(&[file_url_type]);
        view.registerForDraggedTypes(&types);
        view
    }

    pub(crate) fn release_all_pressed_inputs(&self) {
        let wid = self.ivars().window_id.get();
        let releases = self.ivars().tracker.borrow_mut().release_all();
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
        let cursor = match kind {
            "ibeam" => NSCursor::IBeamCursor(),
            "pointing_hand" => NSCursor::pointingHandCursor(),
            #[allow(deprecated)]
            "resize_lr" => NSCursor::resizeLeftRightCursor(),
            #[allow(deprecated)]
            "resize_ud" => NSCursor::resizeUpDownCursor(),
            "open_hand" => NSCursor::openHandCursor(),
            "closed_hand" => NSCursor::closedHandCursor(),
            "crosshair" => NSCursor::crosshairCursor(),
            _ => NSCursor::arrowCursor(),
        };
        if self.ivars().is_mouse_inside.get() {
            cursor.set();
        }
        *self.ivars().current_cursor.borrow_mut() = Some(cursor);
    }

    pub(crate) fn event_mods(event: &NSEvent) -> u8 {
        let f = event.modifierFlags();
        macos_modifiers_to_rc_bits(
            f.contains(NSEventModifierFlags::Shift),
            f.contains(NSEventModifierFlags::Control),
            f.contains(NSEventModifierFlags::Option),
            f.contains(NSEventModifierFlags::Command),
        )
    }

    pub(crate) fn send_mouse_move(&self, event: &NSEvent) {
        if self.ivars().watch_only.get() {
            return;
        }
        let wid = self.ivars().window_id.get();
        if wid == 0 {
            return;
        }
        let local = self.convertPoint_fromView(event.locationInWindow(), None);
        let b = self.bounds();
        let (nx, ny) = normalize_view_point_to_u16(local.x, local.y, b.size.width, b.size.height);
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
