//! 单应用代理窗口原生 AppKit 顶部极简迷你悬浮胶囊（`HoverTitlebarView`）。
//!
//! 设计要点（纯原生 `NSView` + `CALayer` + `NSImageView` + `NSButton`，零 WebView、零遮挡）：
//! - 默认位于 `Normal` 窗口顶边正中（`104pt × 20pt`，贴顶 `2pt` 深色半透明迷你胶囊，不显示冗长窗口标题）；
//! - 窗口首帧渲染前保持常显便于立即拖拽或关闭，首帧呈现后彻底隐藏；
//! - 仅当光标触及窗口顶边中段 `6pt` 极窄感应带时显现，离开胶囊 `+4pt` 迟滞区后立即隐藏，绝不遮挡远端页签或工具栏；
//! - 在拖拽手柄或胶囊空白处按下拖动直接调用 `NSWindow::performWindowDragWithEvent:`，支持流畅移动本地窗口；
//! - 提供静音/取消静音（`ToggleAudioMute`）、唤起主控面板（`OpenMainPanel`）与关闭窗口（`window.close()`）三个 `18pt` 原生图标按钮。

#![cfg(target_os = "macos")]

use std::cell::Cell;
use std::sync::Arc;

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObjectProtocol};
use objc2::{define_class, msg_send, sel, DefinedClass, MainThreadMarker, MainThreadOnly, Message};
use objc2_app_kit::{
    NSButton, NSColor, NSEvent, NSFont, NSImage, NSImageSymbolConfiguration, NSImageSymbolScale,
    NSImageView, NSView,
};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_foundation::{NSPoint, NSString};

use crate::ime_view::{compute_hover_bar_frame, HOVER_BAR_HEIGHT_PT, HOVER_BAR_WIDTH_PT};
use crate::ipc::{DockProxyIpcClient, ProxyToParentControl};

/// 拖拽手柄宽度（逻辑点）。
const GRIP_WIDTH_PT: f64 = 24.0;

/// 拖拽手柄高度（逻辑点）。
const GRIP_HEIGHT_PT: f64 = 14.0;

/// 紧凑图标按钮尺寸（宽/高，逻辑点）。
const BUTTON_SIZE_PT: f64 = 18.0;

/// 控件水平间距（逻辑点）。
const BUTTON_GAP_PT: f64 = 4.0;

/// 胶囊左右内边距（逻辑点：`7 + 24 + 4 + 18 + 4 + 18 + 4 + 18 + 7 = 104`）。
const HORIZONTAL_PAD_PT: f64 = 7.0;

/// `HoverTitlebarView` 内部状态。
pub(crate) struct HoverTitlebarIvars {
    ipc: Arc<DockProxyIpcClient>,
    grip_view: Retained<NSImageView>,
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
            // SAFETY: 覆写 `NSView::hitTest:` 时先交由父类判定命中子视图，再将非按钮命中统一归属自身以支持点击拖拽手柄直接拖窗。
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

fn load_compact_symbol(symbol_name: &str) -> Option<Retained<NSImage>> {
    let sym = NSString::from_str(symbol_name);
    let base = NSImage::imageWithSystemSymbolName_accessibilityDescription(&sym, None)?;
    let cfg = NSImageSymbolConfiguration::configurationWithScale(NSImageSymbolScale::Small);
    base.imageWithSymbolConfiguration(&cfg).or(Some(base))
}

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
    if let Some(img) = load_compact_symbol(symbol_name) {
        btn.setImage(Some(&img));
        btn.setTitle(&NSString::from_str(""));
        btn.setContentTintColor(Some(&NSColor::colorWithSRGBRed_green_blue_alpha(
            1.0, 1.0, 1.0, 0.88,
        )));
    } else {
        btn.setImage(None);
        btn.setTitle(&NSString::from_str(fallback_title));
        btn.setFont(Some(&NSFont::systemFontOfSize(10.0)));
    }
}

impl HoverTitlebarView {
    /// 构造并初始化顶部原生迷你悬浮胶囊。
    pub(crate) fn new(
        mtm: MainThreadMarker,
        ipc: Arc<DockProxyIpcClient>,
        initial_title: &str,
        initial_muted: bool,
    ) -> Retained<Self> {
        let init_frame = CGRect::new(
            CGPoint::new(0.0, 0.0),
            CGSize::new(HOVER_BAR_WIDTH_PT, HOVER_BAR_HEIGHT_PT),
        );

        let grip_view = NSImageView::initWithFrame(
            NSImageView::alloc(mtm),
            CGRect::new(
                CGPoint::new(0.0, 0.0),
                CGSize::new(GRIP_WIDTH_PT, GRIP_HEIGHT_PT),
            ),
        );
        if let Some(img) = load_compact_symbol("line.3.horizontal") {
            grip_view.setImage(Some(&img));
        }
        grip_view.setContentTintColor(Some(&NSColor::colorWithSRGBRed_green_blue_alpha(
            1.0, 1.0, 1.0, 0.72,
        )));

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
            grip_view: grip_view.clone(),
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
            let border = NSColor::colorWithSRGBRed_green_blue_alpha(1.0, 1.0, 1.0, 0.16);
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

        view.addSubview(&grip_view);
        view.addSubview(&mute_button);
        view.addSubview(&panel_button);
        view.addSubview(&close_button);
        view.set_title(initial_title);
        view.layout_subcontrols(HOVER_BAR_WIDTH_PT);
        view.refresh_visibility();
        view
    }

    /// 根据父视图尺寸重新贴顶居中排版迷你胶囊及其内部拖拽手柄和按钮。
    pub(crate) fn layout_in_parent(&self, parent_size: CGSize) {
        let rect = compute_hover_bar_frame(parent_size.width, parent_size.height);
        self.setFrame(CGRect::new(
            CGPoint::new(rect.x, rect.y),
            CGSize::new(rect.width, rect.height),
        ));
        self.layout_subcontrols(rect.width);
    }

    fn layout_subcontrols(&self, bar_w: f64) {
        let btn_y = (HOVER_BAR_HEIGHT_PT - BUTTON_SIZE_PT) * 0.5;
        let close_x = (bar_w - HORIZONTAL_PAD_PT - BUTTON_SIZE_PT).max(0.0);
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

        let grip_y = (HOVER_BAR_HEIGHT_PT - GRIP_HEIGHT_PT) * 0.5;
        let grip_w = (mute_x - HORIZONTAL_PAD_PT - BUTTON_GAP_PT).clamp(0.0, GRIP_WIDTH_PT);
        self.ivars().grip_view.setFrame(CGRect::new(
            CGPoint::new(HORIZONTAL_PAD_PT, grip_y),
            CGSize::new(grip_w, GRIP_HEIGHT_PT),
        ));
    }

    /// 同步窗口标题至拖拽区悬停提示（迷你胶囊本身不渲染冗余标题文字）。
    pub(crate) fn set_title(&self, title: &str) {
        let tip = NSString::from_str(&format_drag_tooltip(title));
        self.setToolTip(Some(&tip));
        self.ivars().grip_view.setToolTip(Some(&tip));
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

    /// 标记是否为浮动弹窗/悬停预览窗（为 `true` 时始终隐藏悬浮胶囊）。
    pub(crate) fn set_is_popover(&self, is_popover: bool) {
        self.ivars().is_popover.set(is_popover);
        self.refresh_visibility();
    }

    /// 标记是否处于首帧加载态（加载期间常显，首帧呈现后恢复按顶边悬停显示）。
    pub(crate) fn set_loading(&self, loading: bool) {
        self.ivars().is_loading.set(loading);
        self.refresh_visibility();
    }

    /// 更新鼠标是否位于顶边悬停感应区或已显现胶囊的迟滞区内。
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

fn format_drag_tooltip(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        "拖拽移动窗口".to_string()
    } else {
        format!("拖拽移动窗口 · {trimmed}")
    }
}
