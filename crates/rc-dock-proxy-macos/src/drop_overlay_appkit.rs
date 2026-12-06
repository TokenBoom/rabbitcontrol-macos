//! 代理窗口非阻塞视觉浮层组件：文件拖入指示层（`FileDropOverlayView`）、
//! 断线重连/远端锁屏状态横幅（`StatusBannerView`）与本地 IME 预编辑拼音胶囊（`ImePreEditPillView`）。
//!
//! 全部浮层均覆写 `hitTest:` 返回 `None`，绝不拦截鼠标/拖放事件流。

#![cfg(target_os = "macos")]

use std::cell::Cell;
use std::sync::Arc;

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObjectProtocol};
use objc2::{
    define_class, msg_send, sel, AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly,
};
use objc2_app_kit::{
    NSButton, NSColor, NSFont, NSLineBreakMode, NSTextAlignment, NSTextField, NSUnderlineStyle,
    NSUnderlineStyleAttributeName, NSView,
};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_foundation::{NSAttributedString, NSDictionary, NSNumber, NSPoint, NSString};

use crate::ime_view::{compute_preedit_pill_frame, format_status_banner};
use crate::ipc::{DockProxyIpcClient, ProxyToParentControl};

/// 文件拖入高亮浮层内部状态。
pub(crate) struct FileDropOverlayIvars {
    pill_container: Retained<NSView>,
    pill_label: Retained<NSTextField>,
}

define_class!(
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[name = "RcDockProxyFileDropOverlayView"]
    #[ivars = FileDropOverlayIvars]
    pub(crate) struct FileDropOverlayView;

    unsafe impl NSObjectProtocol for FileDropOverlayView {}

    impl FileDropOverlayView {
        #[unsafe(method_id(hitTest:))]
        fn hit_test(&self, _point: NSPoint) -> Option<Retained<NSView>> {
            None
        }
    }
);

impl FileDropOverlayView {
    /// 构造默认隐藏的文件拖入指示浮层（`2pt` 强调色边框 + 居中 `"松开以发送到远端窗口"` 胶囊）。
    pub(crate) fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let init_frame = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(240.0, 160.0));
        let pill_container = NSView::initWithFrame(
            NSView::alloc(mtm),
            CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(220.0, 34.0)),
        );
        pill_container.setWantsLayer(true);
        if let Some(layer) = pill_container.layer() {
            let bg = NSColor::colorWithSRGBRed_green_blue_alpha(0.09, 0.11, 0.16, 0.92);
            let border = NSColor::colorWithSRGBRed_green_blue_alpha(0.38, 0.68, 1.0, 0.72);
            layer.setBackgroundColor(Some(&bg.CGColor()));
            layer.setBorderColor(Some(&border.CGColor()));
            layer.setBorderWidth(1.0);
            layer.setCornerRadius(17.0);
            layer.setMasksToBounds(true);
        }

        let pill_label =
            NSTextField::labelWithString(&NSString::from_str("松开以发送到远端窗口"), mtm);
        pill_label.setFont(Some(&NSFont::systemFontOfSize(13.0)));
        pill_label.setTextColor(Some(&NSColor::colorWithSRGBRed_green_blue_alpha(
            1.0, 1.0, 1.0, 0.95,
        )));
        pill_label.setAlignment(NSTextAlignment::Center);
        pill_container.addSubview(&pill_label);

        let ivars = FileDropOverlayIvars {
            pill_container: pill_container.clone(),
            pill_label,
        };
        let this = Self::alloc(mtm).set_ivars(ivars);
        // SAFETY: 主线程调用 `NSView::initWithFrame:` 完成初始化。
        let view: Retained<Self> = unsafe { msg_send![super(this), initWithFrame: init_frame] };
        view.setWantsLayer(true);
        if let Some(layer) = view.layer() {
            let tint = NSColor::colorWithSRGBRed_green_blue_alpha(0.22, 0.50, 0.96, 0.14);
            let border = NSColor::colorWithSRGBRed_green_blue_alpha(0.38, 0.68, 1.0, 0.92);
            layer.setBackgroundColor(Some(&tint.CGColor()));
            layer.setBorderColor(Some(&border.CGColor()));
            layer.setBorderWidth(2.0);
            layer.setZPosition(5.0);
        }
        view.addSubview(&pill_container);
        view.setHidden(true);
        view
    }

    /// 铺满视频视图并居中排版提示胶囊。
    pub(crate) fn layout_in_parent(&self, parent_size: CGSize) {
        let w = parent_size.width.max(0.0);
        let h = parent_size.height.max(0.0);
        self.setFrame(CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(w, h)));
        let pill_w = 220.0f64.min((w - 24.0).max(120.0));
        let pill_h = 34.0;
        let px = ((w - pill_w) * 0.5).max(0.0);
        let py = ((h - pill_h) * 0.5).max(0.0);
        self.ivars().pill_container.setFrame(CGRect::new(
            CGPoint::new(px, py),
            CGSize::new(pill_w, pill_h),
        ));
        self.ivars().pill_label.setFrame(CGRect::new(
            CGPoint::new(10.0, (pill_h - 18.0) * 0.5),
            CGSize::new((pill_w - 20.0).max(0.0), 18.0),
        ));
    }

    /// 显示或隐藏拖入高亮层。
    pub(crate) fn set_active(&self, active: bool) {
        self.setHidden(!active);
    }
}

/// 视频区顶部状态横幅（断线自动重连 / 远端主机已锁屏；锁屏且允许本人解锁时仅「输入密码解锁」按钮响应点击）。
pub(crate) struct StatusBannerIvars {
    ipc: Arc<DockProxyIpcClient>,
    label: Retained<NSTextField>,
    unlock_btn: Retained<NSButton>,
    show_unlock_btn: Cell<bool>,
}

define_class!(
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[name = "RcDockProxyStatusBannerView"]
    #[ivars = StatusBannerIvars]
    pub(crate) struct StatusBannerView;

    unsafe impl NSObjectProtocol for StatusBannerView {}

    impl StatusBannerView {
        #[unsafe(method_id(hitTest:))]
        fn hit_test(&self, point: NSPoint) -> Option<Retained<NSView>> {
            if self.isHidden() || !self.ivars().show_unlock_btn.get() {
                None
            } else {
                // SAFETY: 仅当锁屏解锁按钮可见时委托父类判定，且仅放行命中解锁按钮的事件，绝不拦截普通点击。
                let hit: Option<Retained<NSView>> =
                    unsafe { msg_send![super(self), hitTest: point] };
                hit.filter(|v| v.isDescendantOf(&self.ivars().unlock_btn))
            }
        }

        #[unsafe(method(onUnlockClicked:))]
        fn on_unlock_clicked(&self, _sender: Option<&AnyObject>) {
            self.ivars()
                .ipc
                .send_control(&ProxyToParentControl::OpenDesktopUnlock);
        }
    }
);

impl StatusBannerView {
    /// 构造默认隐藏的状态提示横幅（带可选「输入密码解锁」交互按钮）。
    pub(crate) fn new(mtm: MainThreadMarker, ipc: Arc<DockProxyIpcClient>) -> Retained<Self> {
        let init_frame = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(360.0, 30.0));
        let label = NSTextField::labelWithString(&NSString::from_str(""), mtm);
        label.setFont(Some(&NSFont::systemFontOfSize(12.0)));
        label.setTextColor(Some(&NSColor::colorWithSRGBRed_green_blue_alpha(
            1.0, 0.94, 0.78, 0.96,
        )));
        label.setAlignment(NSTextAlignment::Center);
        label.setUsesSingleLineMode(true);
        label.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
        label.setMaximumNumberOfLines(1);

        let unlock_btn = NSButton::initWithFrame(
            NSButton::alloc(mtm),
            CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(92.0, 22.0)),
        );
        unlock_btn.setBordered(false);
        unlock_btn.setTitle(&NSString::from_str("输入密码解锁"));
        unlock_btn.setFont(Some(&NSFont::systemFontOfSize(11.5)));
        unlock_btn.setContentTintColor(Some(&NSColor::colorWithSRGBRed_green_blue_alpha(
            1.0, 1.0, 1.0, 0.98,
        )));
        unlock_btn.setRefusesFirstResponder(true);
        unlock_btn.setWantsLayer(true);
        if let Some(layer) = unlock_btn.layer() {
            let bg = NSColor::colorWithSRGBRed_green_blue_alpha(0.20, 0.49, 0.96, 0.92);
            layer.setBackgroundColor(Some(&bg.CGColor()));
            layer.setCornerRadius(6.0);
            layer.setMasksToBounds(true);
        }
        unlock_btn.setHidden(true);

        let ivars = StatusBannerIvars {
            ipc,
            label: label.clone(),
            unlock_btn: unlock_btn.clone(),
            show_unlock_btn: Cell::new(false),
        };
        let this = Self::alloc(mtm).set_ivars(ivars);
        // SAFETY: 主线程调用 `NSView::initWithFrame:` 初始化状态横幅。
        let view: Retained<Self> = unsafe { msg_send![super(this), initWithFrame: init_frame] };
        view.setWantsLayer(true);
        if let Some(layer) = view.layer() {
            let bg = NSColor::colorWithSRGBRed_green_blue_alpha(0.16, 0.13, 0.08, 0.92);
            let border = NSColor::colorWithSRGBRed_green_blue_alpha(0.95, 0.72, 0.25, 0.48);
            layer.setBackgroundColor(Some(&bg.CGColor()));
            layer.setBorderColor(Some(&border.CGColor()));
            layer.setBorderWidth(1.0);
            layer.setCornerRadius(8.0);
            layer.setMasksToBounds(true);
            layer.setZPosition(4.5);
        }
        // SAFETY: `view` 强持有 `unlock_btn` 并实现 `onUnlockClicked:`。
        unsafe {
            unlock_btn.setTarget(Some(&view));
            unlock_btn.setAction(Some(sel!(onUnlockClicked:)));
        }
        view.addSubview(&label);
        view.addSubview(&unlock_btn);
        view.setHidden(true);
        view
    }

    /// 按重连、锁屏与本人解锁能力刷新文案、按钮显隐与排版。
    pub(crate) fn update_state(
        &self,
        reconnecting: Option<(u32, u32)>,
        host_screen_locked: bool,
        can_desktop_unlock: bool,
    ) {
        if let Some(text) = format_status_banner(reconnecting, host_screen_locked) {
            let show_unlock = reconnecting.is_none() && host_screen_locked && can_desktop_unlock;
            self.ivars().show_unlock_btn.set(show_unlock);
            self.ivars().unlock_btn.setHidden(!show_unlock);
            let display_text = if show_unlock {
                "远端主机已锁屏".to_string()
            } else {
                text
            };
            self.ivars()
                .label
                .setStringValue(&NSString::from_str(&display_text));
            self.setHidden(false);
        } else {
            self.ivars().show_unlock_btn.set(false);
            self.ivars().unlock_btn.setHidden(true);
            self.setHidden(true);
        }
    }

    /// 排版至视频区域顶部居中。
    pub(crate) fn layout_in_parent(&self, parent_size: CGSize) {
        let w = parent_size.width.max(0.0);
        let h = parent_size.height.max(0.0);
        let show_unlock = self.ivars().show_unlock_btn.get();
        let banner_h = 30.0;
        let max_w = if show_unlock { 320.0 } else { 440.0 };
        let banner_w = (w - 24.0).clamp(180.0, max_w).min(w.max(0.0));
        let x = ((w - banner_w) * 0.5).max(0.0);
        let y = (h - banner_h - 8.0).max(0.0);
        self.setFrame(CGRect::new(
            CGPoint::new(x, y),
            CGSize::new(banner_w, banner_h),
        ));
        if show_unlock {
            let btn_w = 92.0f64.min((banner_w - 24.0).max(60.0));
            let btn_h = 22.0;
            let btn_x = (banner_w - btn_w - 6.0).max(6.0);
            let btn_y = (banner_h - btn_h) * 0.5;
            self.ivars().unlock_btn.setFrame(CGRect::new(
                CGPoint::new(btn_x, btn_y),
                CGSize::new(btn_w, btn_h),
            ));
            let label_w = (btn_x - 14.0).max(0.0);
            self.ivars().label.setAlignment(NSTextAlignment::Left);
            self.ivars().label.setFrame(CGRect::new(
                CGPoint::new(10.0, (banner_h - 16.0) * 0.5),
                CGSize::new(label_w, 16.0),
            ));
        } else {
            self.ivars().label.setAlignment(NSTextAlignment::Center);
            self.ivars().label.setFrame(CGRect::new(
                CGPoint::new(10.0, (banner_h - 16.0) * 0.5),
                CGSize::new((banner_w - 20.0).max(0.0), 16.0),
            ));
        }
    }
}

/// 本地 CJK 输入法预编辑（`marked_text`）半透明下划线拼音胶囊。
pub(crate) struct ImePreEditPillIvars {
    label: Retained<NSTextField>,
}

define_class!(
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[name = "RcDockProxyImePreEditPillView"]
    #[ivars = ImePreEditPillIvars]
    pub(crate) struct ImePreEditPillView;

    unsafe impl NSObjectProtocol for ImePreEditPillView {}

    impl ImePreEditPillView {
        #[unsafe(method_id(hitTest:))]
        fn hit_test(&self, _point: NSPoint) -> Option<Retained<NSView>> {
            None
        }
    }
);

impl ImePreEditPillView {
    /// 构造默认隐藏的预编辑拼音胶囊。
    pub(crate) fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let init_frame = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(80.0, 26.0));
        let label = NSTextField::labelWithString(&NSString::from_str(""), mtm);
        label.setFont(Some(&NSFont::systemFontOfSize(13.0)));
        label.setTextColor(Some(&NSColor::colorWithSRGBRed_green_blue_alpha(
            1.0, 1.0, 1.0, 0.96,
        )));
        label.setAlignment(NSTextAlignment::Left);
        label.setUsesSingleLineMode(true);
        label.setLineBreakMode(NSLineBreakMode::ByTruncatingHead);
        label.setMaximumNumberOfLines(1);

        let ivars = ImePreEditPillIvars {
            label: label.clone(),
        };
        let this = Self::alloc(mtm).set_ivars(ivars);
        // SAFETY: 主线程调用 `NSView::initWithFrame:` 初始化预编辑胶囊。
        let view: Retained<Self> = unsafe { msg_send![super(this), initWithFrame: init_frame] };
        view.setWantsLayer(true);
        if let Some(layer) = view.layer() {
            let bg = NSColor::colorWithSRGBRed_green_blue_alpha(0.11, 0.12, 0.16, 0.94);
            let border = NSColor::colorWithSRGBRed_green_blue_alpha(0.45, 0.72, 1.0, 0.52);
            layer.setBackgroundColor(Some(&bg.CGColor()));
            layer.setBorderColor(Some(&border.CGColor()));
            layer.setBorderWidth(1.0);
            layer.setCornerRadius(6.0);
            layer.setMasksToBounds(true);
            layer.setZPosition(4.0);
        }
        view.addSubview(&label);
        view.setHidden(true);
        view
    }

    /// 刷新预编辑拼音文案（带单线下划线）并在父视频视图内按锚点排版；为空时立即隐藏。
    pub(crate) fn update_marked_text(
        &self,
        marked_text: &str,
        parent_size: CGSize,
        anchor_local: Option<(f64, f64)>,
    ) {
        if marked_text.is_empty() {
            self.setHidden(true);
            return;
        }
        let ns_text = NSString::from_str(marked_text);
        let underline_val = NSNumber::new_isize(NSUnderlineStyle::Single.0);
        // SAFETY: `NSUnderlineStyleAttributeName` 为 AppKit 静态常量键，构造单属性字典安全有效。
        let attrs = unsafe {
            let key = NSUnderlineStyleAttributeName;
            NSDictionary::from_slices(&[key], &[underline_val.as_ref()])
        };
        // SAFETY: 主线程调用 `NSAttributedString::initWithString_attributes:`，键值类型符合 AppKit 契约。
        let attr_str = unsafe {
            NSAttributedString::initWithString_attributes(
                NSAttributedString::alloc(),
                &ns_text,
                Some(&attrs),
            )
        };
        self.ivars().label.setAttributedStringValue(&attr_str);

        let rect = compute_preedit_pill_frame(
            parent_size.width,
            parent_size.height,
            anchor_local,
            marked_text.chars().count(),
        );
        self.setFrame(CGRect::new(
            CGPoint::new(rect.x, rect.y),
            CGSize::new(rect.width, rect.height),
        ));
        self.ivars().label.setFrame(CGRect::new(
            CGPoint::new(8.0, (rect.height - 18.0) * 0.5),
            CGSize::new((rect.width - 16.0).max(0.0), 18.0),
        ));
        self.setHidden(false);
    }
}
