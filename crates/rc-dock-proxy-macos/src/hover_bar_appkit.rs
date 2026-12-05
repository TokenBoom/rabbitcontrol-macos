//! 单应用代理窗口原生 AppKit 顶部悬浮标题栏（`HoverTitlebarView`）。
//!
//! 设计要点（纯原生 `NSView` + `CALayer` + `NSButton` + `NSTextField`，零 WebView）：
//! - 默认位于 `Normal` 窗口顶部居中（`28pt` 高深色半透明胶囊）；
//! - 窗口首帧渲染前保持常显，首帧呈现后自动隐藏，仅当鼠标移入顶部 `40pt` 区域时平滑显示，离开窗口即隐藏；
//! - 在胶囊或标题区域按下拖动直接调用 `NSWindow::performWindowDragWithEvent:`，支持流畅拖拽移动本地窗口；
//! - 提供静音/取消静音（`ToggleAudioMute`）、唤起主控面板（`OpenMainPanel`）与关闭窗口（`window.close()`）三个原生控件。

#![cfg(target_os = "macos")]

use std::cell::Cell;
use std::sync::Arc;

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObjectProtocol};
use objc2::{define_class, msg_send, sel, DefinedClass, MainThreadMarker, MainThreadOnly, Message};
use objc2_app_kit::{
    NSButton, NSColor, NSEvent, NSFont, NSImage, NSTextAlignment, NSTextField, NSView,
};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_foundation::{NSPoint, NSString};

use crate::ipc::{DockProxyIpcClient, ProxyToParentControl};

/// 悬浮胶囊标题栏高度（逻辑点）。
pub(crate) const HOVER_BAR_HEIGHT_PT: f64 = 28.0;

/// 触发悬浮标题栏显示的窗口顶部悬停感应区高度（逻辑点）。
pub(crate) const HOVER_REVEAL_TOP_ZONE_PT: f64 = 40.0;

/// 悬浮标题栏距窗口顶边的内边距（逻辑点）。
const HOVER_BAR_TOP_INSET_PT: f64 = 8.0;

/// 按钮尺寸（宽/高，逻辑点）。
const BUTTON_SIZE_PT: f64 = 22.0;

/// 按钮间距（逻辑点）。
const BUTTON_GAP_PT: f64 = 4.0;

/// `HoverTitlebarView` 内部状态。
pub(crate) struct HoverTitlebarIvars {
    ipc: Arc<DockProxyIpcClient>,
    title_label: Retained<NSTextField>,
    mute_button: Retained<NSButton>,
    panel_button: Retained<NSButton>,
    close_button: Retained<NSButton>,
    audio_muted: Cell<bool>,
    is_loading: Cell<bool>,
    is_hovered: Cell<bool>,
    is_popover: Cell<bool>,
}

define_class!(
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[name = "RcDockProxyHoverTitlebarView"]
    #[ivars = HoverTitlebarIvars]
    pub(crate) struct HoverTitlebarView;

    unsafe impl NSObjectProtocol for HoverTitlebarView {}

    impl HoverTitlebarView {
        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool {
            true
        }

        #[unsafe(method(mouseDownCanMoveWindow))]
        fn mouse_down_can_move_window(&self) -> bool {
            true
        }

        #[unsafe(method_id(hitTest:))]
        fn hit_test(&self, point: NSPoint) -> Option<Retained<NSView>> {
            // SAFETY: 覆写 `NSView::hitTest:` 时先交由父类判定命中子视图，再将非按钮命中统一归属自身以支持首次点击标题文字拖动。
            let hit: Option<Retained<NSView>> = unsafe { msg_send![super(self), hitTest: point] };
            hit.map(|hit_view| {
                let iv = self.ivars();
                if hit_view.isDescendantOf(&iv.mute_button)
                    || hit_view.isDescendantOf(&iv.panel_button)
                    || hit_view.isDescendantOf(&iv.close_button)
                {
                    hit_view
                } else {
                    Retained::into_super(self.retain())
                }
            })
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            if let Some(win) = self.window() {
                win.performWindowDragWithEvent(event);
            }
        }

        #[unsafe(method(onMuteClicked:))]
        fn on_mute_clicked(&self, _sender: Option<&AnyObject>) {
            self.ivars()
                .ipc
                .send_control(&ProxyToParentControl::ToggleAudioMute);
        }

        #[unsafe(method(onMainPanelClicked:))]
        fn on_main_panel_clicked(&self, _sender: Option<&AnyObject>) {
            self.ivars()
                .ipc
                .send_control(&ProxyToParentControl::OpenMainPanel);
        }

        #[unsafe(method(onCloseClicked:))]
        fn on_close_clicked(&self, _sender: Option<&AnyObject>) {
            if let Some(win) = self.window() {
                win.close();
            }
        }
    }
);

fn configure_pill_button(
    mtm: MainThreadMarker,
    symbol_name: &str,
    fallback_title: &str,
    tooltip: &str,
) -> Retained<NSButton> {
    let btn = NSButton::initWithFrame(
        NSButton::alloc(mtm),
        CGRect::new(
            CGPoint::new(0.0, 0.0),
            CGSize::new(BUTTON_SIZE_PT, BUTTON_SIZE_PT),
        ),
    );
    btn.setBordered(false);
    btn.setToolTip(Some(&NSString::from_str(tooltip)));
    apply_button_symbol(&btn, symbol_name, fallback_title);
    btn
}

fn apply_button_symbol(btn: &NSButton, symbol_name: &str, fallback_title: &str) {
    let sym = NSString::from_str(symbol_name);
    if let Some(img) = NSImage::imageWithSystemSymbolName_accessibilityDescription(&sym, None) {
        btn.setImage(Some(&img));
        btn.setTitle(&NSString::from_str(""));
        btn.setContentTintColor(Some(&NSColor::colorWithSRGBRed_green_blue_alpha(
            1.0, 1.0, 1.0, 0.88,
        )));
    } else {
        btn.setImage(None);
        btn.setTitle(&NSString::from_str(fallback_title));
        btn.setFont(Some(&NSFont::systemFontOfSize(11.0)));
    }
}

impl HoverTitlebarView {
    /// 构造并初始化顶部原生悬浮标题栏。
    pub(crate) fn new(
        mtm: MainThreadMarker,
        ipc: Arc<DockProxyIpcClient>,
        initial_title: &str,
        initial_muted: bool,
    ) -> Retained<Self> {
        let init_frame = CGRect::new(
            CGPoint::new(0.0, 0.0),
            CGSize::new(260.0, HOVER_BAR_HEIGHT_PT),
        );

        let title_label = NSTextField::labelWithString(
            &NSString::from_str(&format_drag_title(initial_title)),
            mtm,
        );
        title_label.setFont(Some(&NSFont::systemFontOfSize(12.0)));
        title_label.setTextColor(Some(&NSColor::colorWithSRGBRed_green_blue_alpha(
            1.0, 1.0, 1.0, 0.92,
        )));
        title_label.setAlignment(NSTextAlignment::Left);
        title_label.setUsesSingleLineMode(true);

        let mute_button = configure_pill_button(
            mtm,
            if initial_muted {
                "speaker.slash.fill"
            } else {
                "speaker.wave.2.fill"
            },
            if initial_muted { "静" } else { "音" },
            if initial_muted {
                "取消静音远端音频"
            } else {
                "静音远端音频"
            },
        );
        let panel_button =
            configure_pill_button(mtm, "macwindow", "主", "打开 RabbitControl 主控面板");
        let close_button = configure_pill_button(mtm, "xmark", "×", "关闭此独立窗口");

        let ivars = HoverTitlebarIvars {
            ipc,
            title_label: title_label.clone(),
            mute_button: mute_button.clone(),
            panel_button: panel_button.clone(),
            close_button: close_button.clone(),
            audio_muted: Cell::new(initial_muted),
            is_loading: Cell::new(true),
            is_hovered: Cell::new(false),
            is_popover: Cell::new(false),
        };
        let this = Self::alloc(mtm).set_ivars(ivars);
        // SAFETY: 位于主线程，调用父类 `NSView::initWithFrame:` 完成初始化。
        let view: Retained<Self> = unsafe { msg_send![super(this), initWithFrame: init_frame] };
        view.setWantsLayer(true);

        if let Some(layer) = view.layer() {
            let bg = NSColor::colorWithSRGBRed_green_blue_alpha(0.11, 0.12, 0.15, 0.88);
            let border = NSColor::colorWithSRGBRed_green_blue_alpha(1.0, 1.0, 1.0, 0.15);
            layer.setBackgroundColor(Some(&bg.CGColor()));
            layer.setBorderColor(Some(&border.CGColor()));
            layer.setBorderWidth(1.0);
            layer.setCornerRadius(HOVER_BAR_HEIGHT_PT * 0.5);
            layer.setMasksToBounds(true);
            layer.setZPosition(2.0);
        }

        // SAFETY: `view` 实现了对应 ObjC action 方法，且强持有三个按钮，生命周期严格覆盖按钮回调。
        unsafe {
            mute_button.setTarget(Some(&view));
            mute_button.setAction(Some(sel!(onMuteClicked:)));
            panel_button.setTarget(Some(&view));
            panel_button.setAction(Some(sel!(onMainPanelClicked:)));
            close_button.setTarget(Some(&view));
            close_button.setAction(Some(sel!(onCloseClicked:)));
        }

        view.addSubview(&title_label);
        view.addSubview(&mute_button);
        view.addSubview(&panel_button);
        view.addSubview(&close_button);
        view.layout_subcontrols(260.0);
        view.refresh_visibility();
        view
    }

    /// 根据父视图尺寸重新居中排版胶囊及其内部标题和按钮。
    pub(crate) fn layout_in_parent(&self, parent_size: CGSize) {
        let max_w = (parent_size.width - 24.0).max(160.0);
        let bar_w = max_w.min(420.0);
        let x = ((parent_size.width - bar_w) * 0.5).max(8.0);
        let y = (parent_size.height - HOVER_BAR_HEIGHT_PT - HOVER_BAR_TOP_INSET_PT).max(0.0);
        self.setFrame(CGRect::new(
            CGPoint::new(x, y),
            CGSize::new(bar_w, HOVER_BAR_HEIGHT_PT),
        ));
        self.layout_subcontrols(bar_w);
    }

    fn layout_subcontrols(&self, bar_w: f64) {
        let right_pad = 8.0;
        let btn_y = (HOVER_BAR_HEIGHT_PT - BUTTON_SIZE_PT) * 0.5;
        let close_x = (bar_w - right_pad - BUTTON_SIZE_PT).max(0.0);
        let panel_x = (close_x - BUTTON_GAP_PT - BUTTON_SIZE_PT).max(0.0);
        let mute_x = (panel_x - BUTTON_GAP_PT - BUTTON_SIZE_PT).max(0.0);

        self.ivars().close_button.setFrame(CGRect::new(
            CGPoint::new(close_x, btn_y),
            CGSize::new(BUTTON_SIZE_PT, BUTTON_SIZE_PT),
        ));
        self.ivars().panel_button.setFrame(CGRect::new(
            CGPoint::new(panel_x, btn_y),
            CGSize::new(BUTTON_SIZE_PT, BUTTON_SIZE_PT),
        ));
        self.ivars().mute_button.setFrame(CGRect::new(
            CGPoint::new(mute_x, btn_y),
            CGSize::new(BUTTON_SIZE_PT, BUTTON_SIZE_PT),
        ));

        let left_pad = 12.0;
        let label_h = 16.0;
        let label_y = (HOVER_BAR_HEIGHT_PT - label_h) * 0.5;
        let label_w = (mute_x - left_pad - 6.0).max(40.0);
        self.ivars().title_label.setFrame(CGRect::new(
            CGPoint::new(left_pad, label_y),
            CGSize::new(label_w, label_h),
        ));
    }

    /// 更新胶囊标题文字。
    pub(crate) fn set_title(&self, title: &str) {
        self.ivars()
            .title_label
            .setStringValue(&NSString::from_str(&format_drag_title(title)));
    }

    /// 同步音频静音状态并切换静音按钮图标与提示文案。
    pub(crate) fn set_audio_muted(&self, muted: bool) {
        self.ivars().audio_muted.set(muted);
        let btn = &self.ivars().mute_button;
        if muted {
            apply_button_symbol(btn, "speaker.slash.fill", "静");
            btn.setToolTip(Some(&NSString::from_str("取消静音远端音频")));
        } else {
            apply_button_symbol(btn, "speaker.wave.2.fill", "音");
            btn.setToolTip(Some(&NSString::from_str("静音远端音频")));
        }
    }

    /// 标记是否为浮动弹窗/悬停预览窗（为 `true` 时始终隐藏悬浮标题栏）。
    pub(crate) fn set_is_popover(&self, is_popover: bool) {
        self.ivars().is_popover.set(is_popover);
        self.refresh_visibility();
    }

    /// 标记是否处于首帧加载态（加载期间常显，首帧呈现后恢复按悬停显示）。
    pub(crate) fn set_loading(&self, loading: bool) {
        self.ivars().is_loading.set(loading);
        self.refresh_visibility();
    }

    /// 更新鼠标是否位于窗口顶部悬停感应区。
    pub(crate) fn set_hovered(&self, hovered: bool) {
        if self.ivars().is_hovered.replace(hovered) != hovered {
            self.refresh_visibility();
        }
    }

    fn refresh_visibility(&self) {
        let iv = self.ivars();
        let should_show = !iv.is_popover.get() && (iv.is_loading.get() || iv.is_hovered.get());
        self.setHidden(!should_show);
    }
}

fn format_drag_title(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        "⋮⋮ 远端窗口".to_string()
    } else {
        format!("⋮⋮ {trimmed}")
    }
}
