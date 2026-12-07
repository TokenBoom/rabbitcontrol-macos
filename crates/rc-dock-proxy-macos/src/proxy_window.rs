//! 原生代理窗口几何状态机、零遮挡顶栏尺寸换算、拖拽吸附、弹窗定位及 macOS `NSWindow` 生命周期编排。
//!
//! 设计参考自 MIT 协议项目 OpenUU (`ProxyWindowController.swift`, `Copyright (c) 2026 onekb`)，
//! 并按 RabbitControl Plan-A 零遮挡顶部原生窗饰栏与 UX 规范强化：
//! - `Normal` 窗口顶部固定 `28pt` 原生风格远端顶栏（保留原生红黄绿三灯与 Sequoia Window Tiling），
//!   视频内容区严格位于顶栏下方，0px 遮挡远端应用内容；
//! - 所有 `Normal` 窗口在首次弹出、首帧调整、远端尺寸更新与比例吸附时均严格钳位在屏幕 `visibleFrame` 内，
//!   超屏时按等比缩小，绝不溢出菜单栏或 Dock；
//! - 拖拽 Resize `75ms` 节流 + 松手 `700ms` 防回弹保护 + `resize_snap_epoch` 防过期定时器二次吸附
//!   （远端新尺寸到达即反应式吸附，`450ms` 兜底定时器兜底，`1.0pt` 容差）；
//! - 子弹窗/菜单支持 `content_inset` 透明阴影裁剪偏移与 `20×20pt` 最小尺寸钳位。

use rc_client_core::display_ctrl::{WindowContentInset, WindowKind};

pub use crate::ime_view::Rect2D;

/// `Normal` 代理窗口顶部零遮挡原生风格顶栏高度（逻辑点）。
pub const REMOTE_TOP_BAR_HEIGHT_PT: f64 = 28.0;

/// `Normal` 代理窗口最小逻辑宽度（逻辑点）。
pub const NORMAL_WINDOW_MIN_CONTENT_WIDTH_PT: f64 = 240.0;

/// `Normal` 代理窗口视频区域最小逻辑高度（逻辑点，不含 `28pt` 顶栏）。
pub const NORMAL_WINDOW_MIN_VIDEO_HEIGHT_PT: f64 = 160.0;

/// 浮动弹窗/右键菜单最小逻辑宽/高（逻辑点，避免细长菜单被垂直拉高）。
pub const POPOVER_MIN_SIZE_PT: f64 = 20.0;

/// 拖拽 Live Resize 向远端发送 `WindowResizeReq` 的节流间隔（毫秒）。
pub const LIVE_RESIZE_THROTTLE_MS: u64 = 75;

/// 拖拽松手后忽略远端旧帧尺寸回弹的保护窗口（毫秒）。
pub const POST_RESIZE_PROTECT_MS: u64 = 700;

/// 拖拽松手后传统比例吸附延迟常量（毫秒，保留导出兼容）。
pub const ASPECT_SNAP_DELAY_MS: u64 = 280;

/// 拖拽松手后反应式吸附未触发时的兜底定时器延迟（毫秒，受 `resize_snap_epoch` 保护）。
pub const ASPECT_SNAP_FALLBACK_DELAY_MS: u64 = 450;

/// 本地窗口视频区与远端逻辑尺寸在宽/高均不超过此容差（`1.0pt`）时视为 1:1 匹配，无需比例吸附。
pub const ASPECT_SNAP_TOLERANCE_PT: f64 = 1.0;

/// 宽高比差异超过此阈值（`0.015`）才触发左上角锚定比例吸附。
pub const ASPECT_SNAP_RATIO_THRESHOLD: f64 = 0.015;

/// 子弹窗/菜单相对屏幕 `visibleFrame` 四周保留的最小安全边距（点）。
pub const POPOVER_SCREEN_MARGIN_PT: f64 = 6.0;

/// 窗口视觉层级语义分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowLevelKind {
    /// 普通应用主窗/次级窗（`NSNormalWindowLevel = 0`，`ignoresMouseEvents = false`）。
    Normal,
    /// 浮动弹窗/右键菜单/模态 Sheet（`NSFloatingWindowLevel = 3`，`hidesOnDeactivate = true`）。
    FloatingPopover,
    /// 二级悬停覆盖预览窗（`NSPopUpMenuWindowLevel = 101`，`ignoresMouseEvents = true`）。
    OverlayPreview,
}

impl WindowLevelKind {
    /// 从窗口类型与二级悬停标记推导层级分类。
    #[must_use]
    pub const fn from_spec(kind: WindowKind, is_overlay_preview: bool) -> Self {
        let is_floating = matches!(
            kind,
            WindowKind::Popover | WindowKind::Menu | WindowKind::Sheet
        ) || is_overlay_preview;
        if !is_floating {
            Self::Normal
        } else if is_overlay_preview {
            Self::OverlayPreview
        } else {
            Self::FloatingPopover
        }
    }

    /// 对应的 macOS AppKit `NSWindowLevel` 整数值。
    #[must_use]
    pub const fn macos_window_level(self) -> isize {
        match self {
            Self::Normal => 0,
            Self::FloatingPopover => 3,
            Self::OverlayPreview => 101,
        }
    }

    /// 是否应设置 `ignoresMouseEvents = true`。
    #[must_use]
    pub const fn ignores_mouse_events(self) -> bool {
        matches!(self, Self::OverlayPreview)
    }

    /// 是否应设置 `hidesOnDeactivate = true`。
    #[must_use]
    pub const fn hides_on_deactivate(self) -> bool {
        !matches!(self, Self::Normal)
    }

    /// 顶部原生风格远端顶栏高度（`Normal` 为 `28.0pt`，弹窗/覆盖预览为 `0.0pt`）。
    #[must_use]
    pub const fn top_bar_height(self) -> f64 {
        match self {
            Self::Normal => REMOTE_TOP_BAR_HEIGHT_PT,
            Self::FloatingPopover | Self::OverlayPreview => 0.0,
        }
    }

    /// 根容器圆角半径（仅 `Normal` 窗口启用 `10.0pt`，弹窗/菜单/覆盖层强制 `0.0pt` 不破坏原生阴影/边角）。
    #[must_use]
    pub const fn corner_radius(self) -> f64 {
        match self {
            Self::Normal => 10.0,
            Self::FloatingPopover | Self::OverlayPreview => 0.0,
        }
    }

    /// 该类型窗口视频内容区的最小逻辑尺寸 `(min_w, min_h)`。
    #[must_use]
    pub const fn min_video_size(self) -> (f64, f64) {
        match self {
            Self::Normal => (
                NORMAL_WINDOW_MIN_CONTENT_WIDTH_PT,
                NORMAL_WINDOW_MIN_VIDEO_HEIGHT_PT,
            ),
            Self::FloatingPopover | Self::OverlayPreview => {
                (POPOVER_MIN_SIZE_PT, POPOVER_MIN_SIZE_PT)
            }
        }
    }
}

/// 推导实际生效的 macOS AppKit `NSWindowLevel`：
/// 原生右键/下拉菜单（`is_native_menu = true` 且为 `FloatingPopover`）提升至
/// `NSPopUpMenuWindowLevel (101)`，避免被浮动面板或全屏辅助层遮挡；其余复用 `WindowLevelKind::macos_window_level`。
#[must_use]
pub const fn effective_macos_window_level(
    level_kind: WindowLevelKind,
    is_native_menu: bool,
) -> isize {
    if is_native_menu && matches!(level_kind, WindowLevelKind::FloatingPopover) {
        101
    } else {
        level_kind.macos_window_level()
    }
}

/// 判定 `Normal` 代理窗首次弹出时是否因本机屏幕 `visibleFrame` 空间受限而被缩小钳位，
/// 若确被缩小（任一轴差值超过 `ASPECT_SNAP_TOLERANCE_PT`）且远端可缩放、非只读、未最小化，
/// 返回应当向被控端单次同步的目标逻辑宽高 `(width, height)` 以恢复 1:1 像素对齐（杜绝非整数缩小糊字）。
#[must_use]
pub fn compute_clamped_initial_resize_target(
    spec_w: u32,
    spec_h: u32,
    placed_video_w: f64,
    placed_video_h: f64,
    resizable: bool,
    watch_only: bool,
    minimized: bool,
) -> Option<(u32, u32)> {
    if !resizable
        || watch_only
        || minimized
        || !placed_video_w.is_finite()
        || !placed_video_h.is_finite()
    {
        return None;
    }
    let rw = f64::from(spec_w).max(NORMAL_WINDOW_MIN_CONTENT_WIDTH_PT);
    let rh = f64::from(spec_h).max(NORMAL_WINDOW_MIN_VIDEO_HEIGHT_PT);
    if (rw - placed_video_w) > ASPECT_SNAP_TOLERANCE_PT
        || (rh - placed_video_h) > ASPECT_SNAP_TOLERANCE_PT
    {
        let target_w = placed_video_w
            .round()
            .max(NORMAL_WINDOW_MIN_CONTENT_WIDTH_PT) as u32;
        let target_h = placed_video_h
            .round()
            .max(NORMAL_WINDOW_MIN_VIDEO_HEIGHT_PT) as u32;
        if target_w < spec_w || target_h < spec_h {
            return Some((target_w, target_h));
        }
    }
    None
}

/// 将 `Normal` 窗口整体内容尺寸换算为发往 Host `ResizeWindow` 的视频区域逻辑尺寸（扣除 `28pt` 顶栏）。
#[must_use]
pub fn compute_normal_video_size_from_content(content_w: f64, content_h: f64) -> (u32, u32) {
    let w = content_w.round().max(NORMAL_WINDOW_MIN_CONTENT_WIDTH_PT) as u32;
    let h = (content_h - REMOTE_TOP_BAR_HEIGHT_PT)
        .round()
        .max(NORMAL_WINDOW_MIN_VIDEO_HEIGHT_PT) as u32;
    (w, h)
}

/// 组装 `RemoteTopBarView` 居中标题：优先展示 `"<WindowTitle> · <DeviceName>"`，无窗口标题时回退 `"<AppName>"`。
#[must_use]
pub fn format_remote_top_bar_title(window_title: &str, app_display_name: &str) -> String {
    let win = window_title.trim();
    let app = app_display_name.trim();
    let device_suffix = app
        .rsplit_once(" · ")
        .map(|(_, dev)| dev.trim())
        .filter(|d| !d.is_empty());
    if !win.is_empty() {
        if let Some(dev) = device_suffix {
            if win.ends_with(dev) && win.contains(" · ") {
                win.to_string()
            } else {
                format!("{win} · {dev}")
            }
        } else {
            win.to_string()
        }
    } else if !app.is_empty() {
        app.to_string()
    } else {
        "Remote Window".to_string()
    }
}

/// 将任意 `Normal` 窗口框架严格钳位在屏幕 `visibleFrame` 内：
/// - 若宽或高超过 `visibleFrame`，在保留顶栏 `chrome_top_height` 的前提下对视频区域做等比缩小；
/// - 随后将 `(x, y)` 钳位至 `[vf.x, vf.max_x() - w]` 与 `[vf.y, vf.max_y() - h]`，绝不溢出顶部菜单栏或底部 Dock。
#[must_use]
pub fn clamp_normal_window_frame(
    desired_frame: Rect2D,
    visible_screen: Option<Rect2D>,
    chrome_top_height: f64,
) -> Rect2D {
    let chrome = chrome_top_height.max(0.0);
    let mut w = desired_frame.width.max(NORMAL_WINDOW_MIN_CONTENT_WIDTH_PT);
    let mut video_h = (desired_frame.height - chrome).max(NORMAL_WINDOW_MIN_VIDEO_HEIGHT_PT);
    let Some(vf) = visible_screen else {
        return Rect2D::new(desired_frame.x, desired_frame.y, w, video_h + chrome);
    };
    if vf.width <= 1.0 || vf.height <= 1.0 {
        return Rect2D::new(desired_frame.x, desired_frame.y, w, video_h + chrome);
    }

    let max_w = vf.width.max(1.0);
    let max_video_h = (vf.height - chrome).max(1.0);
    if w > max_w || video_h > max_video_h {
        let scale = (max_w / w).min(max_video_h / video_h).min(1.0);
        w = (w * scale).floor();
        video_h = (video_h * scale).floor();
    }
    w = w
        .max(NORMAL_WINDOW_MIN_CONTENT_WIDTH_PT.min(max_w))
        .min(max_w);
    video_h = video_h
        .max(NORMAL_WINDOW_MIN_VIDEO_HEIGHT_PT.min(max_video_h))
        .min(max_video_h);
    let full_h = (video_h + chrome).min(vf.height);
    let clamped_w = w.min(vf.width);

    let min_x = vf.x;
    let max_x = (vf.max_x() - clamped_w).max(min_x);
    let min_y = vf.y;
    let max_y = (vf.max_y() - full_h).max(min_y);

    let x = desired_frame.x.clamp(min_x, max_x);
    let y = desired_frame.y.clamp(min_y, max_y);
    Rect2D::new(x, y, clamped_w, full_h)
}

/// 按左上角 `(origin_x, top_y)` 锚定将目标视频尺寸等比缩放并钳位在 `visible_screen` 内：
/// 先求出缩放后的 `(clamped_w, clamped_full_h)`，再用缩放后的高度计算 `raw_y = top_y - clamped_full_h`
/// 并钳位至 `visible_screen`，杜绝超屏大窗更新时被错误瞬移至屏幕底部。
#[must_use]
pub fn clamp_normal_window_frame_top_left_anchored(
    origin_x: f64,
    top_y: f64,
    desired_video_w: f64,
    desired_video_h: f64,
    visible_screen: Option<Rect2D>,
    top_bar_h: f64,
) -> Rect2D {
    let chrome = top_bar_h.max(0.0);
    let desired_full_h = desired_video_h.max(NORMAL_WINDOW_MIN_VIDEO_HEIGHT_PT) + chrome;
    let scaled = clamp_normal_window_frame(
        Rect2D::new(origin_x, 0.0, desired_video_w, desired_full_h),
        visible_screen,
        chrome,
    );
    let raw_y = top_y - scaled.height;
    let Some(vf) = visible_screen.filter(|vf| vf.width > 1.0 && vf.height > 1.0) else {
        return Rect2D::new(origin_x, raw_y, scaled.width, scaled.height);
    };
    let min_x = vf.x;
    let max_x = (vf.max_x() - scaled.width).max(min_x);
    let min_y = vf.y;
    let max_y = (vf.max_y() - scaled.height).max(min_y);
    Rect2D::new(
        origin_x.clamp(min_x, max_x),
        raw_y.clamp(min_y, max_y),
        scaled.width,
        scaled.height,
    )
}

/// 判断当前 `Normal` 窗口是否已在容差内匹配钳位目标尺寸且完整位于 `visible_screen` 内，
/// 满足时跳过 `setFrame` 以杜绝超屏大窗在拓扑/首帧同步时反复抖动。
#[must_use]
pub fn should_skip_redundant_normal_set_frame(
    cur_frame: Rect2D,
    clamped_target: Rect2D,
    visible_screen: Option<Rect2D>,
) -> bool {
    let size_matches = (clamped_target.width - cur_frame.width).abs() <= ASPECT_SNAP_TOLERANCE_PT
        && (clamped_target.height - cur_frame.height).abs() <= ASPECT_SNAP_TOLERANCE_PT;
    if !size_matches {
        return false;
    }
    match visible_screen.filter(|vf| vf.width > 1.0 && vf.height > 1.0) {
        Some(vf) => {
            cur_frame.x >= vf.x
                && cur_frame.y >= vf.y
                && cur_frame.max_x() <= vf.max_x()
                && cur_frame.max_y() <= vf.max_y()
        }
        None => true,
    }
}

/// 计算新建 `Normal` 窗口的初始框架：默认包含 `28pt` 顶栏高度、在 `visibleFrame` 中居中并按序号轻微级联偏移，
/// 超屏自动等比缩小并严格钳位在 `visibleFrame` 内。
#[must_use]
pub fn compute_initial_normal_window_frame(
    remote_w: f64,
    remote_h: f64,
    cascade_index: usize,
    visible_screen: Option<Rect2D>,
) -> Rect2D {
    let desired_w = remote_w.max(NORMAL_WINDOW_MIN_CONTENT_WIDTH_PT);
    let desired_h = remote_h.max(NORMAL_WINDOW_MIN_VIDEO_HEIGHT_PT) + REMOTE_TOP_BAR_HEIGHT_PT;
    let Some(vf) = visible_screen else {
        let step = (cascade_index % 6) as f64;
        return Rect2D::new(
            160.0 + step * 28.0,
            140.0 + step * 24.0,
            desired_w,
            desired_h,
        );
    };
    let fitted = clamp_normal_window_frame(
        Rect2D::new(vf.x, vf.y, desired_w, desired_h),
        Some(vf),
        REMOTE_TOP_BAR_HEIGHT_PT,
    );
    let step = (cascade_index % 6) as f64;
    let centered_x = vf.x + (vf.width - fitted.width) * 0.5 + step * 28.0;
    let centered_y = vf.y + (vf.height - fitted.height) * 0.5 - step * 24.0;
    clamp_normal_window_frame(
        Rect2D::new(centered_x, centered_y, fitted.width, fitted.height),
        Some(vf),
        REMOTE_TOP_BAR_HEIGHT_PT,
    )
}

/// 单窗拖拽 Resize 节流、防回弹保护与比例吸附状态机（纯 Rust，可离线确定性单测）。
#[derive(Debug, Clone, Default)]
pub struct ResizeGuardState {
    is_live_resizing: bool,
    last_resize_sent_ms: Option<u64>,
    last_resize_ended_ms: Option<u64>,
    remote_logical_size: (f64, f64),
    resize_snap_epoch: u64,
    pending_snap_epoch: Option<u64>,
}

impl ResizeGuardState {
    /// 新建状态机（给定初始远端逻辑尺寸）。
    #[must_use]
    pub const fn new(remote_w: f64, remote_h: f64) -> Self {
        Self {
            is_live_resizing: false,
            last_resize_sent_ms: None,
            last_resize_ended_ms: None,
            remote_logical_size: (remote_w, remote_h),
            resize_snap_epoch: 0,
            pending_snap_epoch: None,
        }
    }

    /// 开始拖拽调整尺寸：递增 `resize_snap_epoch` 并取消一切在途旧吸附定时器。
    pub fn on_start_live_resize(&mut self) {
        self.is_live_resizing = true;
        self.resize_snap_epoch = self.resize_snap_epoch.wrapping_add(1);
        self.pending_snap_epoch = None;
    }

    /// 拖拽过程中判定当前时刻是否允许发送 `WindowResizeReq`（`75ms` 节流）。
    pub fn should_send_live_resize(&mut self, now_ms: u64) -> bool {
        if !self.is_live_resizing {
            return false;
        }
        if let Some(prev) = self.last_resize_sent_ms {
            if now_ms.saturating_sub(prev) < LIVE_RESIZE_THROTTLE_MS {
                return false;
            }
        }
        self.last_resize_sent_ms = Some(now_ms);
        true
    }

    /// 结束拖拽调整尺寸、开启 `700ms` 防回弹保护期并分配新的 `resize_snap_epoch`。
    pub fn on_end_live_resize(&mut self, now_ms: u64) -> u64 {
        self.is_live_resizing = false;
        self.last_resize_ended_ms = Some(now_ms);
        self.resize_snap_epoch = self.resize_snap_epoch.wrapping_add(1);
        self.pending_snap_epoch = Some(self.resize_snap_epoch);
        self.resize_snap_epoch
    }

    /// 首次弹出因屏幕钳位主动向远端发送单次 `ResizeWindow` 时开启 `700ms` 防回弹保护（不挂比例吸附定时器，杜绝振荡）。
    pub fn arm_initial_rebound_guard(&mut self, now_ms: u64) {
        self.last_resize_ended_ms = Some(now_ms);
    }

    /// 获取当前每窗 `resize_snap_epoch` 代际号。
    #[must_use]
    pub const fn resize_snap_epoch(&self) -> u64 {
        self.resize_snap_epoch
    }

    /// 当前是否仍有未消费的拖拽后比例吸附请求。
    #[must_use]
    pub const fn has_pending_snap(&self) -> bool {
        self.pending_snap_epoch.is_some()
    }

    /// 原子消费一次拖拽后比例吸附令牌：
    /// - `expected_epoch = None`：供远端拓扑/帧新尺寸到达时反应式触发，立即消费并使在途 `450ms` 兜底定时器失效；
    /// - `expected_epoch = Some(ep)`：供 `450ms` 兜底定时器校验，仅当 `ep` 仍等于当前待吸附代际时放行，彻底杜绝过期定时器二次吸附。
    pub fn take_pending_snap_if_epoch(&mut self, expected_epoch: Option<u64>) -> bool {
        if self.is_live_resizing {
            return false;
        }
        let Some(pending) = self.pending_snap_epoch else {
            return false;
        };
        if let Some(expected) = expected_epoch {
            if pending != expected || self.resize_snap_epoch != expected {
                return false;
            }
        }
        self.pending_snap_epoch = None;
        true
    }

    /// 更新远端最新逻辑尺寸（默认按弹窗最小 `20pt` 下限钳位）。
    pub fn set_remote_logical_size(&mut self, width: f64, height: f64) {
        self.set_remote_logical_size_clamped(
            width,
            height,
            POPOVER_MIN_SIZE_PT,
            POPOVER_MIN_SIZE_PT,
        );
    }

    /// 按显式最小宽高下限更新远端最新逻辑尺寸。
    pub fn set_remote_logical_size_clamped(
        &mut self,
        width: f64,
        height: f64,
        min_w: f64,
        min_h: f64,
    ) {
        self.remote_logical_size = (width.max(min_w), height.max(min_h));
    }

    /// 获取当前记录的远端逻辑尺寸。
    #[must_use]
    pub const fn remote_logical_size(&self) -> (f64, f64) {
        self.remote_logical_size
    }

    /// 判断当前是否处于拖拽中或松手后 `700ms` 防回弹保护期内。
    #[must_use]
    pub fn is_protected_from_remote_rebound(&self, now_ms: u64) -> bool {
        if self.is_live_resizing {
            return true;
        }
        self.last_resize_ended_ms
            .is_some_and(|ended| now_ms.saturating_sub(ended) < POST_RESIZE_PROTECT_MS)
    }

    /// 计算拖拽松手后无顶栏窗体的左上角锚定比例吸附框架（`chrome_top_height = 0.0`）。
    #[must_use]
    pub fn compute_aspect_snap_frame(
        &self,
        current_frame: Rect2D,
        visible_screen: Option<Rect2D>,
    ) -> Option<Rect2D> {
        self.compute_aspect_snap_frame_with_chrome(current_frame, 0.0, visible_screen)
    }

    /// 计算拖拽松手后含顶部原生顶栏（`chrome_top_height`）的左上角锚定比例吸附框架：
    /// - 若正在拖拽或远端尺寸无效：返回 `None`；
    /// - 若视频区域宽高均已在 `1.0pt` 内匹配远端尺寸：返回 `None`（1:1 清晰显示）；
    /// - 若 `|local_aspect - remote_aspect| <= 0.015`：返回 `None`；
    /// - 否则保持宽度（超屏时等比回缩）、锚定窗口左上角 `(minX, maxY)`，并在提供 `visible_screen` 时严格钳位。
    #[must_use]
    pub fn compute_aspect_snap_frame_with_chrome(
        &self,
        current_window_frame: Rect2D,
        chrome_top_height: f64,
        visible_screen: Option<Rect2D>,
    ) -> Option<Rect2D> {
        if self.is_live_resizing {
            return None;
        }
        let chrome = chrome_top_height.max(0.0);
        let cur_video_w = current_window_frame.width;
        let cur_video_h = current_window_frame.height - chrome;
        let (rw, rh) = self.remote_logical_size;
        if rw <= 10.0 || rh <= 10.0 || cur_video_w <= 1.0 || cur_video_h <= 1.0 {
            return None;
        }
        if (cur_video_w - rw).abs() <= ASPECT_SNAP_TOLERANCE_PT
            && (cur_video_h - rh).abs() <= ASPECT_SNAP_TOLERANCE_PT
        {
            return None;
        }
        let remote_aspect = rw / rh;
        let local_aspect = cur_video_w / cur_video_h.max(1.0);
        if (local_aspect - remote_aspect).abs() <= ASPECT_SNAP_RATIO_THRESHOLD {
            return None;
        }
        let mut fitted_w = cur_video_w;
        let mut fitted_video_h = (fitted_w / remote_aspect).round();
        if let Some(vf) = visible_screen {
            let max_video_h = (vf.height - chrome - 20.0).max(NORMAL_WINDOW_MIN_VIDEO_HEIGHT_PT);
            if fitted_video_h > max_video_h {
                fitted_video_h = max_video_h;
                fitted_w = (fitted_video_h * remote_aspect).round();
            }
            if fitted_w > vf.width {
                fitted_w = vf.width.floor();
                fitted_video_h = (fitted_w / remote_aspect).round();
            }
        }
        let fitted_full_h = fitted_video_h + chrome;
        let top_y = current_window_frame.max_y();
        let raw = Rect2D::new(
            current_window_frame.x,
            top_y - fitted_full_h,
            fitted_w,
            fitted_full_h,
        );
        if let Some(vf) = visible_screen {
            if chrome > 0.0 {
                Some(clamp_normal_window_frame(raw, Some(vf), chrome))
            } else {
                let min_x = vf.x;
                let max_x = (vf.max_x() - raw.width).max(min_x);
                let min_y = vf.y;
                let max_y = (vf.max_y() - raw.height).max(min_y);
                Some(Rect2D::new(
                    raw.x.clamp(min_x, max_x),
                    raw.y.clamp(min_y, max_y),
                    raw.width.min(vf.width),
                    raw.height.min(vf.height),
                ))
            }
        } else {
            Some(raw)
        }
    }
}

/// 将 `MEDIA-P0-1` 的有效内容区裁剪矩形 `content_inset` 应用到子弹窗的 `(rel_x, rel_y, size)`。
///
/// 仅当 `inset.width > 0 && inset.height > 0` 时，偏移 `(rel_x, rel_y)` 加上 `(inset.x, inset.y)`，
/// 并将弹窗目标尺寸替换为 `(inset.width, inset.height)`。
#[must_use]
pub fn apply_popover_content_inset(
    rel_x: f64,
    rel_y: f64,
    size: (f64, f64),
    content_inset: Option<WindowContentInset>,
) -> (f64, f64, (f64, f64)) {
    if let Some(inset) = content_inset {
        if inset.width > 0 && inset.height > 0 {
            return (
                rel_x + f64::from(inset.x),
                rel_y + f64::from(inset.y),
                (f64::from(inset.width), f64::from(inset.height)),
            );
        }
    }
    (rel_x, rel_y, size)
}

/// 无父窗或父窗尚未建好时的孤儿弹窗/菜单 `content_inset` 变更重定位（严格遵循 AppKit 左下角 +Y 向上坐标系）。
///
/// 与 [`apply_popover_content_inset`] 对齐：任何 `width == 0 || height == 0` 的零值/畸形 inset 均规范化为 `(0.0, 0.0)`
/// 原点偏移，防止清除或畸形裁剪框误漂移窗口位置。
#[must_use]
pub fn compute_standalone_popover_inset_frame(
    cur_frame: Rect2D,
    old_inset: Option<WindowContentInset>,
    new_inset: Option<WindowContentInset>,
    eff_size: (f64, f64),
    visible_screen: Option<Rect2D>,
) -> Rect2D {
    let norm_origin = |ins: Option<WindowContentInset>| -> (f64, f64) {
        match ins {
            Some(i) if i.width > 0 && i.height > 0 => (f64::from(i.x), f64::from(i.y)),
            _ => (0.0, 0.0),
        }
    };
    let (old_ox, old_oy) = norm_origin(old_inset);
    let (new_ox, new_oy) = norm_origin(new_inset);
    let target_w = eff_size.0.max(POPOVER_MIN_SIZE_PT);
    let target_h = eff_size.1.max(POPOVER_MIN_SIZE_PT);
    let old_top_y = cur_frame.y + cur_frame.height;
    let raw_x = cur_frame.x + (new_ox - old_ox);
    let new_top_y = old_top_y - (new_oy - old_oy);
    let raw_y = new_top_y - target_h;
    let Some(vf) = visible_screen else {
        return Rect2D::new(raw_x, raw_y, target_w, target_h);
    };
    let margin = POPOVER_SCREEN_MARGIN_PT;
    let w = target_w.min((vf.width - margin * 2.0).max(POPOVER_MIN_SIZE_PT));
    let h = target_h.min((vf.height - margin * 2.0).max(POPOVER_MIN_SIZE_PT));
    let min_x = vf.x + margin;
    let max_x = (vf.max_x() - w - margin).max(min_x);
    let min_y = vf.y + margin;
    let max_y = (vf.max_y() - h - margin).max(min_y);
    Rect2D::new(raw_x.clamp(min_x, max_x), raw_y.clamp(min_y, max_y), w, h)
}

/// 将相对父窗视频区左上角的 CG 逻辑偏移 `(rel_x, rel_y)` 换算为 AppKit 左下角坐标系矩形，
/// 使用 `20×20pt` 弹窗最小下限并在 `visible_screen` 内保留 `6pt` 安全边距进行钳位。
#[must_use]
pub fn compute_popover_frame(
    parent_frame: Rect2D,
    rel_x: f64,
    rel_y: f64,
    size: (f64, f64),
    visible_screen: Option<Rect2D>,
) -> Rect2D {
    compute_popover_frame_with_inset(parent_frame, rel_x, rel_y, size, None, visible_screen)
}

/// 带可选 `content_inset` 裁剪偏移的子弹窗/菜单坐标换算与 `visibleFrame` 屏内钳位。
#[must_use]
pub fn compute_popover_frame_with_inset(
    parent_frame: Rect2D,
    rel_x: f64,
    rel_y: f64,
    size: (f64, f64),
    content_inset: Option<WindowContentInset>,
    visible_screen: Option<Rect2D>,
) -> Rect2D {
    let (eff_rel_x, eff_rel_y, eff_size) =
        apply_popover_content_inset(rel_x, rel_y, size, content_inset);
    let target_w = eff_size.0.max(POPOVER_MIN_SIZE_PT);
    let target_h = eff_size.1.max(POPOVER_MIN_SIZE_PT);
    let raw_x = parent_frame.x + eff_rel_x;
    let raw_y = parent_frame.max_y() - eff_rel_y - target_h;
    let Some(vf) = visible_screen else {
        return Rect2D::new(raw_x, raw_y, target_w, target_h);
    };
    let margin = POPOVER_SCREEN_MARGIN_PT;
    let w = target_w.min((vf.width - margin * 2.0).max(POPOVER_MIN_SIZE_PT));
    let h = target_h.min((vf.height - margin * 2.0).max(POPOVER_MIN_SIZE_PT));
    let min_x = vf.x + margin;
    let max_x = (vf.max_x() - w - margin).max(min_x);
    let min_y = vf.y + margin;
    let max_y = (vf.max_y() - h - margin).max(min_y);
    let cx = raw_x.clamp(min_x, max_x);
    let cy = raw_y.clamp(min_y, max_y);
    Rect2D::new(cx, cy, w, h)
}

// ─────────────────────────────────────────────────────────────────────────────
// macOS 原生 `NSApplication(.regular)` + `NSWindow` + `WindowVideoPipeline` 运行时
// ─────────────────────────────────────────────────────────────────────────────

/// 从后台线程（如 `kqueue` 父进程退出看门狗或 UDS EOF）安全请求停止代理 `NSApplication` 主循环。
///
/// 使用 `stop(None)` + 投递空 `ApplicationDefined` 事件正常退出 `app.run()`（而非 `terminate(None)` 直接 `exit(0)`），
/// 确保 `app.run()` 之后的释键、停 GPU 管线与槽位目录清理完整执行。
pub fn request_proxy_app_terminate() {
    #[cfg(target_os = "macos")]
    {
        use block2::RcBlock;
        use objc2::rc::{autoreleasepool, Retained};
        use objc2::runtime::AnyObject;
        use objc2::{class, msg_send, MainThreadMarker};
        use objc2_app_kit::{NSApplication, NSEvent, NSEventModifierFlags, NSEventType};
        use objc2_core_foundation::CGPoint;
        use objc2_foundation::NSOperationQueue;

        autoreleasepool(|_| {
            let block = RcBlock::new(|| {
                if let Some(mtm) = MainThreadMarker::new() {
                    let app = NSApplication::sharedApplication(mtm);
                    app.stop(None);
                    // 投递一条空系统事件立即唤醒正在阻塞的 RunLoop，使 `app.run()` 立刻返回。
                    // SAFETY: 位于主线程，向 AppKit 标准工厂方法传入空 `ApplicationDefined` 事件参数。
                    let wake: Option<Retained<NSEvent>> = unsafe {
                        msg_send![
                            class!(NSEvent),
                            otherEventWithType: NSEventType::ApplicationDefined,
                            location: CGPoint::new(0.0, 0.0),
                            modifierFlags: NSEventModifierFlags::empty(),
                            timestamp: 0.0f64,
                            windowNumber: 0isize,
                            context: std::ptr::null::<AnyObject>(),
                            subtype: 0i16,
                            data1: 0isize,
                            data2: 0isize,
                        ]
                    };
                    if let Some(ev) = wake {
                        app.postEvent_atStart(&ev, true);
                    }
                }
            });
            let main_q = NSOperationQueue::mainQueue();
            // SAFETY: 向主队列派发无捕获停止闭包，在主线程调用 `NSApp.stop:` 与唤醒事件。
            unsafe {
                main_q.addOperationWithBlock(&block);
            }
        });
    }
}

/// 运行 `--dock-proxy` 原生 macOS AppKit 会话直至父进程终止或 UDS 断开。
#[cfg(target_os = "macos")]
pub(crate) fn run_proxy_appkit_session(args: &crate::proxy_main::ProxyLaunchArgs) -> i32 {
    crate::proxy_window_appkit::run_proxy_appkit_session(args)
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn run_proxy_appkit_session(_args: &crate::proxy_main::ProxyLaunchArgs) -> i32 {
    0
}
