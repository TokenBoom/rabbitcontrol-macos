//! Plan-A 零遮挡顶部原生风格远端窗饰栏（`RemoteTopBarView`）与容器视图（`ProxyContainerView`）。
//!
//! 布局规范（`Normal` 窗口顶部固定 `28pt`，与下方视频 `ProxyInteractiveView` 0px 重叠）：
//! - 左侧预留 `74pt` 给 macOS 原生红/黄/绿三灯按钮（保留 Sequoia Window Tiling 与原生缩放）；
//! - 居中展示截断后的 `"<WindowTitle> · <DeviceName>"`（或 `"<AppName>"`），拖拽任意非按钮区域调用
//!   `NSWindow::performWindowDragWithEvent:` 平滑拖窗；
//! - 右侧 `22×22pt` 图标按钮带圆形悬停高亮与中文 Tooltip：
//!   - `"只读"` 胶囊徽标（仅 `watch_only == true` 显示）；
//!   - 音频静音按钮（`speaker.wave.2.fill` 绿色 / `speaker.slash.fill` 次要灰）；
//!   - 唤起主面板按钮（`macwindow` / `rectangle.grid.2x2`）；
//!   - 显式关闭远端窗口按钮（`rectangle.badge.xmark`，发送 `CloseRemoteWindow` 且绝不提前关本地窗）；
//! - `ProxyContainerView` 在 `Normal` 窗口绘制 `1pt` 极细半透明高亮边框（焦点亮、失焦淡）与 `10pt` 圆角，
//!   在 `FloatingPopover` / `OverlayPreview` 窗口强制 `top_bar_height = 0`、`cornerRadius = 0`、`borderWidth = 0`。

#![cfg(target_os = "macos")]

use std::cell::{Cell, RefCell};
use std::sync::Arc;

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObjectProtocol};
use objc2::{
    define_class, msg_send, sel, AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, Message,
};
use objc2_app_kit::{
    NSButton, NSColor, NSEvent, NSFont, NSImage, NSImageSymbolConfiguration, NSImageSymbolScale,
    NSLineBreakMode, NSTextAlignment, NSTextField, NSTrackingArea, NSTrackingAreaOptions, NSView,
};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_foundation::{NSPoint, NSString};

use crate::ime_view_appkit::ProxyInteractiveView;
use crate::ipc::{DockProxyIpcClient, ProxyToParentControl};
use crate::proxy_window::{format_remote_top_bar_title, REMOTE_TOP_BAR_HEIGHT_PT};

/// 左侧为 macOS 原生红黄绿三灯预留的安全宽度（逻辑点）。
const TRAFFIC_LIGHTS_RESERVED_PT: f64 = 74.0;

/// 顶栏右侧紧凑图标按钮命中尺寸（宽/高，逻辑点，>= 22pt）。
const TOP_BAR_BUTTON_SIZE_PT: f64 = 22.0;

/// 顶栏右侧按钮水平间距（逻辑点）。
const TOP_BAR_BUTTON_GAP_PT: f64 = 4.0;

/// 顶栏右侧内边距（逻辑点）。
const TOP_BAR_RIGHT_PAD_PT: f64 = 8.0;

/// `"只读"` 徽标胶囊尺寸（宽 × 高，逻辑点）。
const WATCH_ONLY_BADGE_W_PT: f64 = 38.0;
const WATCH_ONLY_BADGE_H_PT: f64 = 18.0;

/// 带圆形悬停高亮反馈的顶栏图标按钮。
pub(crate) struct TopBarIconButtonIvars {
    is_destructive: Cell<bool>,
    is_hovered: Cell<bool>,
    tracking_area: RefCell<Option<Retained<NSTrackingArea>>>,
}

define_class!(
    #[unsafe(super(NSButton))]
    #[thread_kind = MainThreadOnly]
    #[name = "RcDockProxyTopBarIconButton"]
    #[ivars = TopBarIconButtonIvars]
    pub(crate) struct TopBarIconButton;

    unsafe impl NSObjectProtocol for TopBarIconButton {}

    impl TopBarIconButton {
        #[unsafe(method(updateTrackingAreas))]
        fn update_tracking_areas(&self) {
            // SAFETY: 覆写 `NSView::updateTrackingAreas` 时遵循约定调用父类实现。
            unsafe {
                let _: () = msg_send![super(self), updateTrackingAreas];
            }
            let old = self.ivars().tracking_area.borrow_mut().take();
            if let Some(old) = old {
                self.removeTrackingArea(&old);
            }
            let opts = NSTrackingAreaOptions::MouseEnteredAndExited
                | NSTrackingAreaOptions::ActiveAlways
                | NSTrackingAreaOptions::InVisibleRect;
            // SAFETY: `self` 在追踪区域有效期内存活，`userInfo` 为 `None`。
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
        fn mouse_entered(&self, _event: &NSEvent) {
            self.ivars().is_hovered.set(true);
            self.refresh_hover_bg();
        }

        #[unsafe(method(mouseExited:))]
        fn mouse_exited(&self, _event: &NSEvent) {
            self.ivars().is_hovered.set(false);
            self.refresh_hover_bg();
        }
    }
);

impl TopBarIconButton {
    fn new(
        mtm: MainThreadMarker,
        symbol_name: &str,
        fallback_symbol: Option<&str>,
        fallback_title: &str,
        tooltip: &str,
        is_destructive: bool,
    ) -> Retained<Self> {
        let frame = CGRect::new(
            CGPoint::new(0.0, 0.0),
            CGSize::new(TOP_BAR_BUTTON_SIZE_PT, TOP_BAR_BUTTON_SIZE_PT),
        );
        let ivars = TopBarIconButtonIvars {
            is_destructive: Cell::new(is_destructive),
            is_hovered: Cell::new(false),
            tracking_area: RefCell::new(None),
        };
        let this = Self::alloc(mtm).set_ivars(ivars);
        // SAFETY: 主线程调用父类 `NSButton::initWithFrame:` 完成控件初始化。
        let btn: Retained<Self> = unsafe { msg_send![super(this), initWithFrame: frame] };
        btn.setBordered(false);
        btn.setRefusesFirstResponder(true);
        btn.setWantsLayer(true);
        if let Some(layer) = btn.layer() {
            layer.setCornerRadius(TOP_BAR_BUTTON_SIZE_PT * 0.5);
            layer.setMasksToBounds(true);
        }
        btn.setToolTip(Some(&NSString::from_str(tooltip)));
        let default_tint = NSColor::colorWithSRGBRed_green_blue_alpha(1.0, 1.0, 1.0, 0.82);
        btn.apply_symbol(symbol_name, fallback_symbol, fallback_title, &default_tint);
        btn
    }

    fn apply_symbol(
        &self,
        symbol_name: &str,
        fallback_symbol: Option<&str>,
        fallback_title: &str,
        tint: &NSColor,
    ) {
        let img =
            load_bar_symbol(symbol_name).or_else(|| fallback_symbol.and_then(load_bar_symbol));
        if let Some(img) = img {
            self.setImage(Some(&img));
            self.setTitle(&NSString::from_str(""));
            self.setContentTintColor(Some(tint));
        } else {
            self.setImage(None);
            self.setTitle(&NSString::from_str(fallback_title));
            self.setFont(Some(&NSFont::systemFontOfSize(11.0)));
        }
    }

    fn refresh_hover_bg(&self) {
        let hovered = self.ivars().is_hovered.get();
        let destructive = self.ivars().is_destructive.get();
        if let Some(layer) = self.layer() {
            if hovered {
                let bg = if destructive {
                    NSColor::colorWithSRGBRed_green_blue_alpha(0.95, 0.28, 0.28, 0.28)
                } else {
                    NSColor::colorWithSRGBRed_green_blue_alpha(1.0, 1.0, 1.0, 0.14)
                };
                layer.setBackgroundColor(Some(&bg.CGColor()));
            } else {
                layer.setBackgroundColor(None);
            }
        }
    }
}

fn load_bar_symbol(symbol_name: &str) -> Option<Retained<NSImage>> {
    let sym = NSString::from_str(symbol_name);
    let base = NSImage::imageWithSystemSymbolName_accessibilityDescription(&sym, None)?;
    let cfg = NSImageSymbolConfiguration::configurationWithScale(NSImageSymbolScale::Small);
    base.imageWithSymbolConfiguration(&cfg).or(Some(base))
}

/// `RemoteTopBarView` 内部状态。
pub(crate) struct RemoteTopBarIvars {
    ipc: Arc<DockProxyIpcClient>,
    window_id: Cell<u32>,
    app_display_name: RefCell<String>,
    title_label: Retained<NSTextField>,
    watch_only_badge: Retained<NSTextField>,
    mute_button: Retained<TopBarIconButton>,
    panel_button: Retained<TopBarIconButton>,
    close_remote_button: Retained<TopBarIconButton>,
    divider_view: Retained<NSView>,
    audio_muted: Cell<bool>,
    watch_only: Cell<bool>,
}

define_class!(
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[name = "RcDockProxyRemoteTopBarView"]
    #[ivars = RemoteTopBarIvars]
    pub(crate) struct RemoteTopBarView;

    unsafe impl NSObjectProtocol for RemoteTopBarView {}

    impl RemoteTopBarView {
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
            // SAFETY: 覆写 `NSView::hitTest:` 时先交由父类判定命中子视图，非按钮区域统一归属顶栏支持拖窗。
            let hit: Option<Retained<NSView>> = unsafe { msg_send![super(self), hitTest: point] };
            hit.map(|hit_view| {
                let iv = self.ivars();
                if hit_view.isDescendantOf(&iv.mute_button)
                    || hit_view.isDescendantOf(&iv.panel_button)
                    || hit_view.isDescendantOf(&iv.close_remote_button)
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
                if event.clickCount() == 2 {
                    win.performZoom(None);
                    return;
                }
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

        #[unsafe(method(onCloseRemoteClicked:))]
        fn on_close_remote_clicked(&self, _sender: Option<&AnyObject>) {
            if self.ivars().watch_only.get() {
                return;
            }
            let wid = self.ivars().window_id.get();
            if wid != 0 {
                // 仅请求远端安全关窗，绝不提前关闭本地 NSWindow，以确保远端“是否保存更改？”弹窗完整可见！
                self.ivars()
                    .ipc
                    .send_control(&ProxyToParentControl::CloseRemoteWindow { window_id: wid });
            }
        }
    }
);

impl RemoteTopBarView {
    /// 构造 `28pt` 零遮挡原生风格远端顶栏。
    pub(crate) fn new(
        mtm: MainThreadMarker,
        ipc: Arc<DockProxyIpcClient>,
        window_id: u32,
        initial_title: &str,
        app_display_name: &str,
        initial_muted: bool,
        initial_watch_only: bool,
    ) -> Retained<Self> {
        let init_frame = CGRect::new(
            CGPoint::new(0.0, 0.0),
            CGSize::new(600.0, REMOTE_TOP_BAR_HEIGHT_PT),
        );

        let formatted_title = format_remote_top_bar_title(initial_title, app_display_name);
        let initial_title_ns = NSString::from_str(&formatted_title);
        let title_label = NSTextField::labelWithString(&initial_title_ns, mtm);
        title_label.setToolTip(Some(&initial_title_ns));
        title_label.setFont(Some(&NSFont::systemFontOfSize(12.0)));
        title_label.setTextColor(Some(&NSColor::colorWithSRGBRed_green_blue_alpha(
            1.0, 1.0, 1.0, 0.86,
        )));
        title_label.setAlignment(NSTextAlignment::Center);
        title_label.setUsesSingleLineMode(true);
        title_label.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
        title_label.setMaximumNumberOfLines(1);

        let watch_only_badge = NSTextField::labelWithString(&NSString::from_str("只读"), mtm);
        watch_only_badge.setFont(Some(&NSFont::systemFontOfSize(10.5)));
        watch_only_badge.setTextColor(Some(&NSColor::colorWithSRGBRed_green_blue_alpha(
            1.0, 0.84, 0.42, 0.96,
        )));
        watch_only_badge.setAlignment(NSTextAlignment::Center);
        watch_only_badge.setWantsLayer(true);
        if let Some(layer) = watch_only_badge.layer() {
            let bg = NSColor::colorWithSRGBRed_green_blue_alpha(0.95, 0.65, 0.15, 0.20);
            let border = NSColor::colorWithSRGBRed_green_blue_alpha(1.0, 0.78, 0.30, 0.45);
            layer.setBackgroundColor(Some(&bg.CGColor()));
            layer.setBorderColor(Some(&border.CGColor()));
            layer.setBorderWidth(1.0);
            layer.setCornerRadius(WATCH_ONLY_BADGE_H_PT * 0.5);
            layer.setMasksToBounds(true);
        }
        watch_only_badge.setHidden(!initial_watch_only);

        let mute_button = TopBarIconButton::new(
            mtm,
            if initial_muted {
                "speaker.slash.fill"
            } else {
                "speaker.wave.2.fill"
            },
            None,
            if initial_muted { "静" } else { "音" },
            if initial_muted {
                "取消静音远端音频"
            } else {
                "静音远端音频"
            },
            false,
        );
        let panel_button = TopBarIconButton::new(
            mtm,
            "macwindow",
            Some("rectangle.grid.2x2"),
            "主",
            "打开 RabbitControl 主面板",
            false,
        );
        let close_remote_button = TopBarIconButton::new(
            mtm,
            "rectangle.badge.xmark",
            Some("xmark.circle"),
            "关",
            "关闭此远端窗口",
            true,
        );

        let divider_view = NSView::initWithFrame(
            NSView::alloc(mtm),
            CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(600.0, 1.0)),
        );
        divider_view.setWantsLayer(true);
        if let Some(layer) = divider_view.layer() {
            let line = NSColor::colorWithSRGBRed_green_blue_alpha(1.0, 1.0, 1.0, 0.09);
            layer.setBackgroundColor(Some(&line.CGColor()));
        }

        let ivars = RemoteTopBarIvars {
            ipc,
            window_id: Cell::new(window_id),
            app_display_name: RefCell::new(app_display_name.to_string()),
            title_label: title_label.clone(),
            watch_only_badge: watch_only_badge.clone(),
            mute_button: mute_button.clone(),
            panel_button: panel_button.clone(),
            close_remote_button: close_remote_button.clone(),
            divider_view: divider_view.clone(),
            audio_muted: Cell::new(initial_muted),
            watch_only: Cell::new(initial_watch_only),
        };
        let this = Self::alloc(mtm).set_ivars(ivars);
        // SAFETY: 位于主线程，调用父类 `NSView::initWithFrame:` 完成初始化。
        let view: Retained<Self> = unsafe { msg_send![super(this), initWithFrame: init_frame] };
        view.setWantsLayer(true);
        if let Some(layer) = view.layer() {
            let bg = NSColor::colorWithSRGBRed_green_blue_alpha(0.12, 0.13, 0.16, 0.96);
            layer.setBackgroundColor(Some(&bg.CGColor()));
        }

        // SAFETY: `view` 实现了三个 ObjC action 且强持有三个按钮，生命周期严格覆盖回调。
        unsafe {
            mute_button.setTarget(Some(&view));
            mute_button.setAction(Some(sel!(onMuteClicked:)));
            panel_button.setTarget(Some(&view));
            panel_button.setAction(Some(sel!(onMainPanelClicked:)));
            close_remote_button.setTarget(Some(&view));
            close_remote_button.setAction(Some(sel!(onCloseRemoteClicked:)));
        }

        view.addSubview(&title_label);
        view.addSubview(&watch_only_badge);
        view.addSubview(&mute_button);
        view.addSubview(&panel_button);
        view.addSubview(&close_remote_button);
        view.addSubview(&divider_view);
        view.set_audio_muted(initial_muted);
        view.set_watch_only(initial_watch_only);
        view.layout_controls(init_frame.size.width);
        view
    }

    /// 按顶栏当前宽度重新排版居中标题与右侧控制按钮。
    pub(crate) fn layout_controls(&self, bar_w: f64) {
        let iv = self.ivars();
        let btn_y = (REMOTE_TOP_BAR_HEIGHT_PT - TOP_BAR_BUTTON_SIZE_PT) * 0.5;
        let close_x = (bar_w - TOP_BAR_RIGHT_PAD_PT - TOP_BAR_BUTTON_SIZE_PT).max(0.0);
        let panel_x = (close_x - TOP_BAR_BUTTON_GAP_PT - TOP_BAR_BUTTON_SIZE_PT).max(0.0);
        let mute_x = (panel_x - TOP_BAR_BUTTON_GAP_PT - TOP_BAR_BUTTON_SIZE_PT).max(0.0);

        iv.close_remote_button.setFrame(CGRect::new(
            CGPoint::new(close_x, btn_y),
            CGSize::new(TOP_BAR_BUTTON_SIZE_PT, TOP_BAR_BUTTON_SIZE_PT),
        ));
        iv.panel_button.setFrame(CGRect::new(
            CGPoint::new(panel_x, btn_y),
            CGSize::new(TOP_BAR_BUTTON_SIZE_PT, TOP_BAR_BUTTON_SIZE_PT),
        ));
        iv.mute_button.setFrame(CGRect::new(
            CGPoint::new(mute_x, btn_y),
            CGSize::new(TOP_BAR_BUTTON_SIZE_PT, TOP_BAR_BUTTON_SIZE_PT),
        ));

        let badge_y = (REMOTE_TOP_BAR_HEIGHT_PT - WATCH_ONLY_BADGE_H_PT) * 0.5;
        let badge_x = (mute_x - TOP_BAR_BUTTON_GAP_PT - WATCH_ONLY_BADGE_W_PT).max(0.0);
        iv.watch_only_badge.setFrame(CGRect::new(
            CGPoint::new(badge_x, badge_y),
            CGSize::new(WATCH_ONLY_BADGE_W_PT, WATCH_ONLY_BADGE_H_PT),
        ));

        let right_edge = if iv.watch_only.get() {
            badge_x - 6.0
        } else {
            mute_x - 6.0
        };
        let title_x = TRAFFIC_LIGHTS_RESERVED_PT;
        let title_w = (right_edge - title_x).max(0.0);
        let title_h = 16.0;
        let title_y = (REMOTE_TOP_BAR_HEIGHT_PT - title_h) * 0.5;
        iv.title_label.setFrame(CGRect::new(
            CGPoint::new(title_x, title_y),
            CGSize::new(title_w, title_h),
        ));
        iv.divider_view.setFrame(CGRect::new(
            CGPoint::new(0.0, 0.0),
            CGSize::new(bar_w.max(0.0), 1.0),
        ));
    }

    /// 更新居中标题文案（自动保留 `· <DeviceName>` 后缀并支持尾部省略号截断）。
    pub(crate) fn set_title(&self, window_title: &str) {
        let app_name = self.ivars().app_display_name.borrow().clone();
        let formatted = format_remote_top_bar_title(window_title, &app_name);
        let ns = NSString::from_str(&formatted);
        self.ivars().title_label.setStringValue(&ns);
        self.ivars().title_label.setToolTip(Some(&ns));
    }

    /// 更新静音按钮图标与着色（开启声音绿色强调，静音中性灰）。
    pub(crate) fn set_audio_muted(&self, muted: bool) {
        self.ivars().audio_muted.set(muted);
        let btn = &self.ivars().mute_button;
        if muted {
            let tint = NSColor::colorWithSRGBRed_green_blue_alpha(1.0, 1.0, 1.0, 0.52);
            btn.apply_symbol("speaker.slash.fill", None, "静", &tint);
            btn.setToolTip(Some(&NSString::from_str("取消静音远端音频")));
        } else {
            let tint = NSColor::colorWithSRGBRed_green_blue_alpha(0.32, 0.85, 0.55, 0.95);
            btn.apply_symbol("speaker.wave.2.fill", None, "音", &tint);
            btn.setToolTip(Some(&NSString::from_str("静音远端音频")));
        }
    }

    /// 切换只读徽标显示与远端关窗按钮可用态。
    pub(crate) fn set_watch_only(&self, watch_only: bool) {
        self.ivars().watch_only.set(watch_only);
        self.ivars().watch_only_badge.setHidden(!watch_only);
        let close_btn = &self.ivars().close_remote_button;
        close_btn.setEnabled(!watch_only);
        let close_tint = if watch_only {
            NSColor::colorWithSRGBRed_green_blue_alpha(1.0, 1.0, 1.0, 0.30)
        } else {
            NSColor::colorWithSRGBRed_green_blue_alpha(1.0, 1.0, 1.0, 0.82)
        };
        close_btn.apply_symbol(
            "rectangle.badge.xmark",
            Some("xmark.circle"),
            "关",
            &close_tint,
        );
        self.layout_controls(self.bounds().size.width);
    }

    /// 根据窗口是否处于焦点态微调顶栏文字亮度。
    pub(crate) fn set_window_active(&self, active: bool) {
        let alpha = if active { 0.92 } else { 0.56 };
        self.ivars()
            .title_label
            .setTextColor(Some(&NSColor::colorWithSRGBRed_green_blue_alpha(
                1.0, 1.0, 1.0, alpha,
            )));
    }
}

/// 代理窗口内容根容器：负责将 `28pt` 顶栏与下方 `ProxyInteractiveView` 零重叠上下分栏布局，
/// 并在 `Normal` 窗口上绘制 `1pt` 极细半透明高亮边框。
pub(crate) struct ProxyContainerIvars {
    top_bar: Retained<RemoteTopBarView>,
    video_view: Retained<ProxyInteractiveView>,
    is_normal: Cell<bool>,
    is_active: Cell<bool>,
}

define_class!(
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[name = "RcDockProxyContainerView"]
    #[ivars = ProxyContainerIvars]
    pub(crate) struct ProxyContainerView;

    unsafe impl NSObjectProtocol for ProxyContainerView {}

    impl ProxyContainerView {
        #[unsafe(method(layout))]
        fn layout_container(&self) {
            // SAFETY: 遵循 AppKit `NSView::layout` 覆写约定调用父类实现。
            unsafe {
                let _: () = msg_send![super(self), layout];
            }
            self.apply_subview_frames(self.bounds().size);
        }
    }
);

impl ProxyContainerView {
    /// 构造代理窗口根容器，挂载 `RemoteTopBarView`（上方）与 `ProxyInteractiveView`（下方）。
    pub(crate) fn new(
        mtm: MainThreadMarker,
        frame: CGRect,
        top_bar: Retained<RemoteTopBarView>,
        video_view: Retained<ProxyInteractiveView>,
        is_normal: bool,
    ) -> Retained<Self> {
        let ivars = ProxyContainerIvars {
            top_bar: top_bar.clone(),
            video_view: video_view.clone(),
            is_normal: Cell::new(is_normal),
            is_active: Cell::new(is_normal),
        };
        let this = Self::alloc(mtm).set_ivars(ivars);
        // SAFETY: 位于主线程，调用父类 `NSView::initWithFrame:` 初始化根容器。
        let view: Retained<Self> = unsafe { msg_send![super(this), initWithFrame: frame] };
        view.setWantsLayer(true);
        view.addSubview(&video_view);
        view.addSubview(&top_bar);
        view.set_is_normal(is_normal);
        view.apply_subview_frames(frame.size);
        view
    }

    /// 切换 `Normal` 与弹窗/覆盖预览模式（动态更新圆角、`1pt` 边框与顶栏显隐）。
    pub(crate) fn set_is_normal(&self, is_normal: bool) {
        self.ivars().is_normal.set(is_normal);
        self.ivars().top_bar.setHidden(!is_normal);
        self.refresh_border_appearance();
        self.apply_subview_frames(self.bounds().size);
    }

    /// 同步窗口焦点态：焦点态显示更明亮的 `1pt` 半透明强调边框，失焦态淡化为微弱中性边。
    pub(crate) fn set_window_active(&self, active: bool) {
        self.ivars().is_active.set(active);
        self.ivars().top_bar.set_window_active(active);
        self.refresh_border_appearance();
    }

    /// 更新顶栏标题。
    pub(crate) fn set_title(&self, title: &str) {
        self.ivars().top_bar.set_title(title);
    }

    /// 更新顶栏静音图标状态。
    pub(crate) fn set_audio_muted(&self, muted: bool) {
        self.ivars().top_bar.set_audio_muted(muted);
    }

    /// 更新顶栏只读徽标与关窗按钮状态。
    pub(crate) fn set_watch_only(&self, watch_only: bool) {
        self.ivars().top_bar.set_watch_only(watch_only);
    }

    fn refresh_border_appearance(&self) {
        let is_normal = self.ivars().is_normal.get();
        let is_active = self.ivars().is_active.get();
        if let Some(layer) = self.layer() {
            if is_normal {
                let border = if is_active {
                    NSColor::colorWithSRGBRed_green_blue_alpha(0.40, 0.68, 1.0, 0.44)
                } else {
                    NSColor::colorWithSRGBRed_green_blue_alpha(1.0, 1.0, 1.0, 0.14)
                };
                layer.setCornerRadius(10.0);
                layer.setMasksToBounds(true);
                layer.setBorderWidth(1.0);
                layer.setBorderColor(Some(&border.CGColor()));
            } else {
                layer.setCornerRadius(0.0);
                layer.setMasksToBounds(false);
                layer.setBorderWidth(0.0);
                layer.setBorderColor(None);
            }
        }
    }

    fn apply_subview_frames(&self, size: CGSize) {
        let w = size.width.max(0.0);
        let h = size.height.max(0.0);
        let iv = self.ivars();
        if iv.is_normal.get() {
            let bar_h = REMOTE_TOP_BAR_HEIGHT_PT.min(h);
            let video_h = (h - bar_h).max(0.0);
            iv.top_bar.setFrame(CGRect::new(
                CGPoint::new(0.0, video_h),
                CGSize::new(w, bar_h),
            ));
            iv.top_bar.layout_controls(w);
            iv.video_view
                .setFrame(CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(w, video_h)));
        } else {
            iv.top_bar
                .setFrame(CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(0.0, 0.0)));
            iv.video_view
                .setFrame(CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(w, h)));
        }
    }
}
