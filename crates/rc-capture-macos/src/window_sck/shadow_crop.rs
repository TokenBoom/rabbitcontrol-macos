//! 单应用窗口采集的纯 Rust 算法模块：透明阴影裁剪、幽灵壳过滤、偶对齐与最小尺寸缩放、
//! 动态 Resize 代际过滤、QoS/队列深度策略与首帧/停动锐化计时状态机。
//!
//! 部分算法设计借鉴自 OpenUU（MIT License, Copyright (c) 2026 onekb）。
//! 本模块保持 100% 跨平台纯安全 Rust（零 `unsafe`、零平台框架依赖），便于在任意平台上进行确定性单元测试。

use std::time::Duration;

use rc_pipeline::RectF;
use rc_types::Resolution;

/// 普通窗口 SCK `queueDepth`（红队 M-P1-2：收紧显存池容量，杜绝多窗 IOSurface 暴涨）。
pub const NORMAL_WINDOW_QUEUE_DEPTH: isize = 4;

/// 浮动弹窗 / 菜单 SCK `queueDepth`（红队 M-P1-2）。
pub const POPOVER_WINDOW_QUEUE_DEPTH: isize = 3;

/// 浮动弹窗 / 菜单硬件 H.264/HEVC 编解码最低宽高（像素，偶数）。
pub const POPOVER_MIN_ENCODE_DIM: u32 = 128;

/// 单窗/浮动弹窗硬件编码允许的最大长边上限（偶对齐，覆盖 H.264 4096 硬上限，防止宽扁弹窗放大溢出）。
pub const MAX_WINDOW_ENCODE_LONG_EDGE: u32 = 4096;

/// 原生系统弹窗菜单层级阈值（`NSMenu` / `kCGPopUpMenuWindowLevel == 101`）。
pub const NATIVE_MENU_WINDOW_LAYER: i32 = 100;

/// 幽灵壳 16×12 网格可见性判定 Alpha 阈值（全部采样 `< 16` 视为全透明幽灵壳丢弃）。
pub const ALPHA_VISIBLE_THRESHOLD: u8 = 16;

/// 浮动弹窗与原生菜单透明阴影外框扫描的 Alpha 阈值（`>= 96` ≈ 37.5% 不透明度视为真实内容边界，
/// 稳定过滤新版 macOS 原生 `NSMenu` 最深 ~32% 的底部投影，同时保留 160–245 半透明毛玻璃材质）。
pub const ALPHA_SHADOW_TRIM_THRESHOLD: u8 = 96;

/// 无阴影外框（`< 4px`）时判定中心半透明毛玻璃材质的 Alpha 阈值（`< 245` 触发热切 `shouldBeOpaque = true`）。
pub const ALPHA_VIBRANCY_CENTER_THRESHOLD: u8 = 245;

/// 触发透明阴影裁剪所需的最小四边透明外框厚度（像素）。
pub const SHADOW_TRIM_MIN_MARGIN_PX: usize = 4;

/// 透明阴影裁剪后允许保留的最小内容像素宽度。
pub const SHADOW_TRIM_MIN_CROP_W: usize = 40;

/// 透明阴影裁剪后允许保留的最小内容像素高度。
pub const SHADOW_TRIM_MIN_CROP_H: usize = 24;

/// 触发 `SCStream::updateConfiguration` 动态缩放的逻辑尺寸变化阈值（点）。
pub const RESIZE_DELTA_THRESHOLD_PT: f64 = 2.0;

/// 触发跨显示器动态缩放重建的 `pointPixelScale` 变化阈值（如 1x ↔ 2x 屏拖动）。
pub const POINT_PIXEL_SCALE_CHANGE_THRESHOLD: f32 = 0.05;

/// 活跃窗口定期轮询 CoreGraphics 逻辑尺寸变化的最小间隔（毫秒，与控制端拖拽节流对齐）。
pub const ACTIVE_GEOMETRY_POLL_INTERVAL_MS: u64 = 75;

/// 静态窗口（近期无新帧）退避后的几何轮询间隔（毫秒）。
pub const IDLE_GEOMETRY_POLL_INTERVAL_MS: u64 = 300;

/// 最小化被动静默挂起状态下轮询窗口是否关闭或在屏恢复的间隔（毫秒）。
pub const MINIMIZED_CLOSE_POLL_INTERVAL_MS: u64 = 500;

/// 连续无新帧达到该时长后，将几何轮询从 75ms 退避至 300ms（毫秒）。
pub const IDLE_GEOMETRY_BACKOFF_AFTER_MS: u64 = 500;

/// 建流零帧时触发 `SCScreenshotManager` 首帧兜底的两档延迟（毫秒）。
pub const INITIAL_SCREENSHOT_FALLBACK_DELAYS_MS: [u64; 2] = [140, 450];

/// 非弹窗停动后重发最新帧触发单次锐化编码的延迟（毫秒）。
pub const IDLE_REFINE_DELAY_MS: u64 = 180;

/// 单窗采集分类，决定像素格式（`'420v'` vs `32BGRA`）、`shouldBeOpaque` 与阴影裁剪行为。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowCaptureKind {
    /// 普通应用窗口（`layer <= 0` 且非弹窗）：直接 `'420v'` + `shouldBeOpaque = true`，`queueDepth = 4`。
    Normal,
    /// 自定义浮动弹窗（`0 < layer < 100`）：首帧 `32BGRA` + `shouldBeOpaque = false`，启用幽灵壳过滤与透明阴影裁剪，`queueDepth = 3`。
    CustomPopover,
    /// 原生 `NSMenu` / 系统菜单弹窗（`layer >= 100`）或未带自定义层级的普通弹窗：首帧同样走 `32BGRA` + `shouldBeOpaque = false`
    /// 执行幽灵壳过滤与透明阴影裁剪（macOS 15+ 菜单含大块透明阴影留白），首帧后立即热切 GPU `'420v'` + `shouldBeOpaque = true`，`queueDepth = 3`。
    NativeMenu,
}

impl WindowCaptureKind {
    /// 是否属于浮动弹窗 / 菜单类别（用于 `queueDepth`、最小 `128×128` 放大、停动锐化与 QoS 判定）。
    #[must_use]
    pub const fn is_floating_popover(self) -> bool {
        !matches!(self, Self::Normal)
    }

    /// 是否需要首帧 `32BGRA` + `shouldBeOpaque = false` 执行幽灵壳过滤与透明阴影裁剪（覆盖自定义弹窗与原生菜单，常规窗不受影响）。
    #[must_use]
    pub const fn uses_bgra_alpha_probe(self) -> bool {
        self.is_floating_popover()
    }

    /// 初始 `SCStreamConfiguration::shouldBeOpaque` 取值。
    #[must_use]
    pub const fn initial_should_be_opaque(self) -> bool {
        !self.uses_bgra_alpha_probe()
    }

    /// 对应的 SCK `queueDepth`（正常窗 `4`，弹窗/菜单 `3`）。
    #[must_use]
    pub const fn queue_depth(self) -> isize {
        if self.is_floating_popover() {
            POPOVER_WINDOW_QUEUE_DEPTH
        } else {
            NORMAL_WINDOW_QUEUE_DEPTH
        }
    }
}

/// 合成有效窗口层级：优先采用 ScreenCaptureKit 实测的 `SCWindow::windowLayer()`（当 `> 0`），
/// 其次仅在配置传入正层级时回退至 `cfg_window_layer`，防止拓扑层负 `z_order`（如 `-2`）
/// 覆盖真实浮动弹窗层级（如微信 `layer = 3`）导致 `32BGRA` 幽灵壳过滤与阴影裁剪失效（P0-3）。
#[must_use]
pub const fn resolve_effective_window_layer(sc_layer: i32, cfg_window_layer: i32) -> i32 {
    if sc_layer > 0 {
        sc_layer
    } else if cfg_window_layer > 0 {
        cfg_window_layer
    } else {
        0
    }
}

/// 根据调用方弹窗标志与窗口层级对单窗采集模式分类。
///
/// - `0 < window_layer < 100`：[`WindowCaptureKind::CustomPopover`]（走首帧 `32BGRA` 透明阴影裁剪与幽灵壳过滤）；
/// - `window_layer >= 100` 或 `is_floating_popover == true`：[`WindowCaptureKind::NativeMenu`]（同走首帧 `32BGRA` 阴影裁剪后热切 `'420v'` + `shouldBeOpaque = true`，保持 `queueDepth = 3` 与弹窗最小尺寸保护）；
/// - 否则为 [`WindowCaptureKind::Normal`]（直接 `'420v'` + `shouldBeOpaque = true`）。
#[must_use]
pub const fn classify_window_capture_kind(
    is_floating_popover: bool,
    window_layer: i32,
) -> WindowCaptureKind {
    if window_layer > 0 && window_layer < NATIVE_MENU_WINDOW_LAYER {
        WindowCaptureKind::CustomPopover
    } else if window_layer >= NATIVE_MENU_WINDOW_LAYER || is_floating_popover {
        WindowCaptureKind::NativeMenu
    } else {
        WindowCaptureKind::Normal
    }
}

/// 单窗 SCK 回调调度队列 QoS 等级（红队 M-P1-2）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowDispatchQos {
    /// 焦点普通窗口：允许使用与全屏同级的 `UserInteractive`。
    UserInteractive,
    /// 非焦点窗口及所有浮动弹窗/菜单：降档至 `UserInitiated`，避免抢占全屏与焦点窗帧节拍。
    UserInitiated,
}

/// 根据弹窗状态与焦点状态选择 SCK 回调队列与采集线程 QoS（红队 M-P1-2）。
#[must_use]
pub const fn select_window_dispatch_qos(
    is_floating_popover: bool,
    is_focused: bool,
) -> WindowDispatchQos {
    if !is_floating_popover && is_focused {
        WindowDispatchQos::UserInteractive
    } else {
        WindowDispatchQos::UserInitiated
    }
}

/// 保证编码分辨率严格为偶整数（`>= 2`），且小浮动弹窗等比放大至 `>= 128×128` 并将长边夹紧在 `<= 4096`。
///
/// 避免 Apple Silicon / 移动端硬件 H.264/HEVC 编解码器遇到极小弹窗或超宽扁条（如 `1000×24pt`）时报错或花屏。
#[must_use]
pub fn ensure_minimum_encode_dimensions(
    width: u32,
    height: u32,
    is_floating_popover: bool,
) -> Resolution {
    ensure_minimum_encode_dimensions_capped(
        width,
        height,
        is_floating_popover,
        MAX_WINDOW_ENCODE_LONG_EDGE,
    )
}

/// 同 [`ensure_minimum_encode_dimensions`]，并在弹窗短边放大至 `>= 128` 后强制将长边偶对齐夹紧至
/// `max_long_edge.min(4096)`（当 `max_long_edge == 0` 时夹紧至 `4096`），确保宽扁弹窗绝不溢出
/// H.264/HEVC `4096` 硬上限（MEDIA-P0-2）。
#[must_use]
pub fn ensure_minimum_encode_dimensions_capped(
    width: u32,
    height: u32,
    is_floating_popover: bool,
    max_long_edge: u32,
) -> Resolution {
    let mut w = (width & !1).max(2);
    let mut h = (height & !1).max(2);
    if is_floating_popover && (w < POPOVER_MIN_ENCODE_DIM || h < POPOVER_MIN_ENCODE_DIM) {
        let min_dim = f64::from(POPOVER_MIN_ENCODE_DIM);
        let scale = (min_dim / f64::from(w)).max(min_dim / f64::from(h));
        let scaled_w = (f64::from(w) * scale).ceil().max(min_dim) as u32;
        let scaled_h = (f64::from(h) * scale).ceil().max(min_dim) as u32;
        // 向上对齐至偶数并保底 >= 128，确保短边绝不因向下取偶跌回 126。
        w = (scaled_w.saturating_add(1) & !1).max(POPOVER_MIN_ENCODE_DIM);
        h = (scaled_h.saturating_add(1) & !1).max(POPOVER_MIN_ENCODE_DIM);
    }
    if is_floating_popover {
        let effective_cap = if max_long_edge > 0 {
            (max_long_edge.min(MAX_WINDOW_ENCODE_LONG_EDGE) & !1).max(2)
        } else {
            MAX_WINDOW_ENCODE_LONG_EDGE
        };
        w = w.min(effective_cap);
        h = h.min(effective_cap);
    }
    Resolution::new(w, h)
}

/// 根据窗口逻辑点尺寸、`SCContentFilter::pointPixelScale`、`max_long_edge` 与弹窗标志计算目标采集/编码像素分辨率。
///
/// 输出保证：
/// - 严格偶数（`res.is_even()`）；
/// - 正常窗按 `max_long_edge`（`> 0` 时）等比限高/限宽；
/// - 浮动弹窗经 [`ensure_minimum_encode_dimensions_capped`] 保障短边 `>= 128` 且长边 `<= max_long_edge.min(4096)`。
#[must_use]
pub fn compute_window_encode_resolution(
    logical_width: f64,
    logical_height: f64,
    point_pixel_scale: f32,
    max_long_edge: u32,
    is_floating_popover: bool,
) -> Resolution {
    let safe_w = if logical_width.is_finite() {
        logical_width.max(2.0)
    } else {
        2.0
    };
    let safe_h = if logical_height.is_finite() {
        logical_height.max(2.0)
    } else {
        2.0
    };
    let scale = if point_pixel_scale.is_finite() {
        f64::from(point_pixel_scale.max(1.0))
    } else {
        1.0
    };
    let native_w = (safe_w * scale).max(2.0);
    let native_h = (safe_h * scale).max(2.0);

    let (raw_w, raw_h) = if max_long_edge > 0 {
        let cap = f64::from(max_long_edge.max(2));
        let max_edge = native_w.max(native_h);
        if max_edge > cap {
            let ratio = cap / max_edge;
            (
                (native_w * ratio).round().max(2.0) as u32,
                (native_h * ratio).round().max(2.0) as u32,
            )
        } else {
            (
                native_w.round().max(2.0) as u32,
                native_h.round().max(2.0) as u32,
            )
        }
    } else {
        (
            native_w.round().max(2.0) as u32,
            native_h.round().max(2.0) as u32,
        )
    };

    ensure_minimum_encode_dimensions_capped(raw_w, raw_h, is_floating_popover, max_long_edge)
}

/// 判定 `pointPixelScale` 变化是否超过阈值（`> 0.05`），需要触发分辨率重建以保持 1x/2x 跨屏清晰度。
#[must_use]
pub fn should_trigger_scale_change(prev_scale: f32, next_scale: f32) -> bool {
    prev_scale.is_finite()
        && next_scale.is_finite()
        && next_scale >= 1.0
        && (next_scale - prev_scale).abs() > POINT_PIXEL_SCALE_CHANGE_THRESHOLD
}

/// 窗口跨屏缩放检测的周期性兜底检查间隔（1500ms；窗口移动或尺寸变化 `> 2pt` 时立即触发）。
pub const DISPLAY_SCALE_POLL_FALLBACK_INTERVAL: Duration = Duration::from_millis(1500);

/// 判断本拍几何轮询是否需要查询窗口所在在线显示器的真实 backing scale：
/// - 窗口原点坐标相对锚点移动 `> 2pt`（含跨屏拖拽/虚拟屏迁移，且未达阈值前不前移锚点以捕获慢速拖拽）；
/// - 窗口逻辑尺寸变化 `> 2pt`；
/// - 或距上次检查已满 `1500ms` 兜底周期（捕获系统「显示器设置」原地切换 1×↔2×）。
#[must_use]
pub fn should_query_display_scale(
    prev_origin: (f64, f64),
    next_origin: (f64, f64),
    size_changed: bool,
    elapsed_since_last_check: Duration,
) -> bool {
    let dx = (next_origin.0 - prev_origin.0).abs();
    let dy = (next_origin.1 - prev_origin.1).abs();
    let origin_moved = dx.is_finite()
        && dy.is_finite()
        && (dx > RESIZE_DELTA_THRESHOLD_PT || dy > RESIZE_DELTA_THRESHOLD_PT);
    origin_moved || size_changed || elapsed_since_last_check >= DISPLAY_SCALE_POLL_FALLBACK_INTERVAL
}

/// 单窗几何与跨屏缩放轮询的边沿动作决策。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum WindowGeometryAction {
    /// 无变化，不触发任何重配置或流重建。
    None,
    /// 仅逻辑尺寸变化，走原地 `SCStream::updateConfiguration` 零拆流热更新。
    InPlaceResize,
    /// 检测到跨 1×↔2× 屏或 `pointPixelScale` 边沿跳变：严格优先拆除旧流并全量重建 `SCContentFilter`。
    RebuildForScaleChange {
        /// 触发重建的新缩放倍率（供日志记录）。
        next_scale: f32,
    },
}

/// 跨屏/迁入 2× 虚拟屏后 `SCContentFilter::pointPixelScale` 滞后于所在显示器真实 backing scale 时的有界延迟对齐节拍（ms）。
///
/// 最多触发 2 次（+220ms、+650ms）：
/// - 正常应用迁入 2× 虚拟屏但 AppKit/WindowServer 异步切换慢于 30ms 时，在 220ms/650ms 窗口内自动重建并切上 2×；
/// - 真正的 1× 低分辨率兼容应用在 2× 屏上最多尝试 2 次后即永久静默，杜绝同屏重建风暴。
pub const SCALE_SETTLE_RETRY_DELAYS_MS: [u64; 2] = [220, 650];

/// `SCContentFilter::pointPixelScale < display_backing_scale` 时的有界延迟对齐状态机（跨 `rebuild()` 持久化防风暴）。
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ScaleSettleState {
    target_display_scale: Option<f32>,
    attempts_used: u8,
    pending_delay_ms: Option<u64>,
}

impl ScaleSettleState {
    /// 构造默认未武装状态。
    #[must_use]
    pub const fn new() -> Self {
        Self {
            target_display_scale: None,
            attempts_used: 0,
            pending_delay_ms: None,
        }
    }

    /// 在每次 `establish()` 建流完成后更新状态：
    /// - 若流缩放已追平显示器真实缩放，立即清零全部尝试次数并撤防；
    /// - 若流缩放落后于显示器真实缩放（如刚迁入 2× 虚拟屏但 `SCContentFilter` 仍停在 `1.0`）：
    ///   对同一目标缩放沿用已消耗次数，超过 `SCALE_SETTLE_RETRY_DELAYS_MS.len()` 后永久静默（零风暴）。
    pub fn on_established(&mut self, stream_scale: f32, display_scale: f32) {
        if !stream_scale.is_finite()
            || !display_scale.is_finite()
            || display_scale <= stream_scale + POINT_PIXEL_SCALE_CHANGE_THRESHOLD
        {
            self.target_display_scale = None;
            self.attempts_used = 0;
            self.pending_delay_ms = None;
            return;
        }
        let same_target = self
            .target_display_scale
            .is_some_and(|prev| (prev - display_scale).abs() <= POINT_PIXEL_SCALE_CHANGE_THRESHOLD);
        if !same_target {
            self.target_display_scale = Some(display_scale);
            self.attempts_used = 0;
        }
        self.pending_delay_ms = SCALE_SETTLE_RETRY_DELAYS_MS
            .get(usize::from(self.attempts_used))
            .copied();
    }

    /// 是否存在已到期且待核验的延迟对齐任务（用于在到期拍主动补查一次最新显示器 backing scale）。
    #[must_use]
    pub fn is_due(&self, elapsed_since_stream_start: Duration) -> bool {
        self.pending_delay_ms
            .is_some_and(|delay_ms| elapsed_since_stream_start.as_millis() >= u128::from(delay_ms))
    }

    /// 评估当前拍是否应触发一次有界延迟对齐重建；返回 `Some(target_scale)` 时消耗一次尝试配额并撤防等待下次 `on_established`。
    #[must_use]
    pub fn poll_due(
        &mut self,
        elapsed_since_stream_start: Duration,
        stream_scale: f32,
        current_display_scale: Option<f32>,
    ) -> Option<f32> {
        let delay_ms = self.pending_delay_ms?;
        if let Some(cur) = current_display_scale {
            if !cur.is_finite() {
                self.pending_delay_ms = None;
                return None;
            }
            if cur <= stream_scale + POINT_PIXEL_SCALE_CHANGE_THRESHOLD
                || self
                    .target_display_scale
                    .is_some_and(|t| (t - cur).abs() > POINT_PIXEL_SCALE_CHANGE_THRESHOLD)
            {
                self.target_display_scale = None;
                self.attempts_used = 0;
                self.pending_delay_ms = None;
                return None;
            }
        }
        if elapsed_since_stream_start.as_millis() < u128::from(delay_ms) {
            return None;
        }
        self.pending_delay_ms = None;
        self.attempts_used = self.attempts_used.saturating_add(1);
        self.target_display_scale
    }
}

/// 综合评估 `SCContentFilter::pointPixelScale` 与在线显示器 backing scale 的边沿变化：
/// - `scale_changed` 严格优先于 `size_changed`（同拍两者同时命中时必须走 `RebuildForScaleChange`，
///   禁止原地 `updateConfiguration` 吞掉旧 1× `SCContentFilter`）；
/// - 仅在边沿跳变时触发并同步刷新 `observed_display_scale`，杜绝同屏或 1× 兼容应用上的持续重建风暴。
#[must_use]
pub fn evaluate_window_geometry_action(
    stream_scale: f32,
    filter_scale: Option<f32>,
    observed_display_scale: &mut Option<f32>,
    queried_display_scale: Option<f32>,
    size_changed: bool,
) -> WindowGeometryAction {
    let filter_scale_changed =
        filter_scale.is_some_and(|next| should_trigger_scale_change(stream_scale, next));
    let cg_scale_changed = match queried_display_scale {
        Some(cg_scale) => {
            let prev = *observed_display_scale;
            *observed_display_scale = Some(cg_scale);
            prev.is_some_and(|p| should_trigger_scale_change(p, cg_scale))
        }
        None => false,
    };
    if cg_scale_changed || filter_scale_changed {
        let next_scale = queried_display_scale
            .filter(|_| cg_scale_changed)
            .or(filter_scale)
            .unwrap_or(stream_scale);
        WindowGeometryAction::RebuildForScaleChange { next_scale }
    } else if size_changed {
        WindowGeometryAction::InPlaceResize
    } else {
        WindowGeometryAction::None
    }
}

/// 按窗口最小化状态与距上次收到帧的静默时长选择 CoreGraphics 几何轮询间隔：
/// - 最小化挂起态：`500ms`；
/// - 静态窗口（`>= 500ms` 无新帧）：退避至 `300ms`；
/// - 活跃窗口：`75ms`。
#[must_use]
pub const fn select_geometry_poll_interval(
    minimized: bool,
    time_since_last_frame: Duration,
) -> Duration {
    if minimized {
        Duration::from_millis(MINIMIZED_CLOSE_POLL_INTERVAL_MS)
    } else if time_since_last_frame.as_millis() >= IDLE_GEOMETRY_BACKOFF_AFTER_MS as u128 {
        Duration::from_millis(IDLE_GEOMETRY_POLL_INTERVAL_MS)
    } else {
        Duration::from_millis(ACTIVE_GEOMETRY_POLL_INTERVAL_MS)
    }
}

/// 判定逻辑尺寸变化是否达到触发动态 `SCStream::updateConfiguration` 的门槛（变化 `> 2pt` 且新尺寸合法）。
#[must_use]
pub fn should_trigger_window_resize(
    prev_logical: (f64, f64),
    next_logical: (f64, f64),
    is_floating_popover: bool,
) -> bool {
    let (next_w, next_h) = next_logical;
    if !next_w.is_finite() || !next_h.is_finite() {
        return false;
    }
    let (min_w, min_h) = if is_floating_popover {
        (40.0, 22.0)
    } else {
        (60.0, 60.0)
    };
    if next_w < min_w || next_h < min_h {
        return false;
    }
    let (prev_w, prev_h) = prev_logical;
    (next_w - prev_w).abs() > RESIZE_DELTA_THRESHOLD_PT
        || (next_h - prev_h).abs() > RESIZE_DELTA_THRESHOLD_PT
}

/// 校验回调队列到达的帧是否与当前配置代际号及期望分辨率严格一致（红队 M-P1-1）。
///
/// 在 `SCStream::updateConfiguration` 过渡窗口内，任何旧代际或尺寸不匹配的残余帧都必须静默丢弃，
/// 绝不可送入下游 `VtEncoder::validate_cv_pixel_buffer` 引发 `Error::InvalidFrame`。
#[must_use]
pub const fn should_accept_window_frame(
    frame_generation: u64,
    active_generation: u64,
    frame_width: u32,
    frame_height: u32,
    expected_resolution: Resolution,
) -> bool {
    frame_generation == active_generation
        && frame_width == expected_resolution.width
        && frame_height == expected_resolution.height
}

/// 16×12 均匀网格采样检测 `32BGRA` 缓冲是否包含可见像素（存在任一样本 `alpha >= 16`）。
///
/// 全部采样 `alpha < 16` 时返回 `false`，用于丢弃如微信 `layer = 3` 空透明占位幽灵壳。
#[must_use]
pub fn has_visible_bgra_pixels(
    bgra: &[u8],
    width: usize,
    height: usize,
    bytes_per_row: usize,
) -> bool {
    if width == 0 || height == 0 {
        return false;
    }
    let Some(min_bpr) = width.checked_mul(4) else {
        return false;
    };
    if bytes_per_row < min_bpr {
        return false;
    }
    let Some(required_len) = bytes_per_row.checked_mul(height) else {
        return false;
    };
    if bgra.len() < required_len {
        return false;
    }

    let step_x = (width / 16).max(1);
    let step_y = (height / 12).max(1);
    let mut y = step_y / 2;
    while y < height {
        let row = y * bytes_per_row;
        let mut x = step_x / 2;
        while x < width {
            if bgra[row + x * 4 + 3] >= ALPHA_VISIBLE_THRESHOLD {
                return true;
            }
            x += step_x;
        }
        y += step_y;
    }
    false
}

/// 像素空间裁剪矩形（位于 `32BGRA` 采集缓冲坐标系内，宽高保证偶数）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PixelCropRect {
    /// 裁剪起点 X（像素）。
    pub x: usize,
    /// 裁剪起点 Y（像素）。
    pub y: usize,
    /// 裁剪宽度（像素，偶数）。
    pub width: usize,
    /// 裁剪高度（像素，偶数）。
    pub height: usize,
}

/// 自定义浮动弹窗首帧 `32BGRA` 透明阴影分析决策。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AlphaTrimDecision {
    /// 无需裁剪且无需切换不透明标志（实心自定义弹窗）。
    NoTrim,
    /// 四边透明外框均 `< 4px` 且中心像素半透明（`alpha < 245`）：属系统毛玻璃材质，应热切 `shouldBeOpaque = true`。
    SwitchToOpaque,
    /// 检测到透明阴影外框，应按 `pixel_crop` 裁剪并触发 `on_content_inset` 回调。
    Crop {
        /// 源缓冲像素空间裁剪矩形。
        pixel_crop: PixelCropRect,
        /// 逻辑点空间内容区域（`x/y` 为左上角逻辑 inset，`width/height` 为裁剪后逻辑宽高）。
        content_inset: RectF,
    },
}

/// 两遍精确非透明包围盒扫描 `32BGRA` 像素 Alpha 通道，判定浮动弹窗/原生菜单透明阴影裁剪或毛玻璃热切不透明策略。
///
/// 算法规则（解除原 `1/3` 扫描上限，兼容 macOS 15+ 原生右键菜单 >40% 深留白与下偏非对称投影）：
/// 1. 仅对 `width > 40 && height > 28` 的有效 `32BGRA` 帧生效；
/// 2. Pass 1 按 `stride = 4`（并覆盖中心线与末行/末列）粗扫整帧寻找 `alpha >= ALPHA_SHADOW_TRIM_THRESHOLD` 像素；
/// 3. Pass 2 向外扩张 `stride - 1 = 3` 像素（含角部 Y 边缘）做 1px 精确四边收敛；
/// 4. 若无像素达阈值或四边边距最大值 `< 4px`：中心点 `alpha < 245` 返回 [`AlphaTrimDecision::SwitchToOpaque`]，否则返回 [`AlphaTrimDecision::NoTrim`]；
/// 5. 否则将裁剪宽高向下对齐偶数，满足 `crop_w >= 40 && crop_h >= 24` 时按真实 `buffer / logical` 比例计算逻辑点 `content_inset`。
#[must_use]
pub fn analyze_bgra_shadow_margin(
    bgra: &[u8],
    width: usize,
    height: usize,
    bytes_per_row: usize,
    logical_width: f32,
    logical_height: f32,
    fallback_scale: f32,
) -> AlphaTrimDecision {
    const COARSE_STRIDE: usize = 4;

    if width <= SHADOW_TRIM_MIN_CROP_W || height <= SHADOW_TRIM_MIN_CROP_H + 4 {
        return AlphaTrimDecision::NoTrim;
    }
    let Some(min_bpr) = width.checked_mul(4) else {
        return AlphaTrimDecision::NoTrim;
    };
    if bytes_per_row < min_bpr {
        return AlphaTrimDecision::NoTrim;
    }
    let Some(required_len) = bytes_per_row.checked_mul(height) else {
        return AlphaTrimDecision::NoTrim;
    };
    if bgra.len() < required_len {
        return AlphaTrimDecision::NoTrim;
    }

    let alpha_at = |x: usize, y: usize| -> u8 { bgra[y * bytes_per_row + x * 4 + 3] };
    let mid_x = width / 2;
    let mid_y = height / 2;

    let mut min_x = width;
    let mut max_x = 0usize;
    let mut min_y = height;
    let mut max_y = 0usize;
    let mut found = false;

    let mut record = |x: usize, y: usize| {
        if alpha_at(x, y) >= ALPHA_SHADOW_TRIM_THRESHOLD {
            if x < min_x {
                min_x = x;
            }
            if x > max_x {
                max_x = x;
            }
            if y < min_y {
                min_y = y;
            }
            if y > max_y {
                max_y = y;
            }
            found = true;
        }
    };

    // Pass 1：按 4px 步长粗扫整帧（同时强制覆盖末行/末列与中心十字线）。
    let mut y = 0usize;
    loop {
        let mut x = 0usize;
        loop {
            record(x, y);
            if x == width - 1 {
                break;
            }
            x = (x + COARSE_STRIDE).min(width - 1);
        }
        if y == height - 1 {
            break;
        }
        y = (y + COARSE_STRIDE).min(height - 1);
    }
    for x in 0..width {
        record(x, mid_y);
    }
    for yy in 0..height {
        record(mid_x, yy);
    }

    if !found {
        if alpha_at(mid_x, mid_y) < ALPHA_VIBRANCY_CENTER_THRESHOLD {
            return AlphaTrimDecision::SwitchToOpaque;
        }
        return AlphaTrimDecision::NoTrim;
    }

    // Pass 2：向外扩张 3px（含角部边缘）执行 1px 精确四边收敛。
    let fringe = COARSE_STRIDE - 1;
    let y_lo = min_y.saturating_sub(fringe);
    let y_hi = (max_y + fringe).min(height - 1);

    let left_lo = min_x.saturating_sub(fringe);
    'refine_left: for x in left_lo..min_x {
        for yy in y_lo..=y_hi {
            if alpha_at(x, yy) >= ALPHA_SHADOW_TRIM_THRESHOLD {
                min_x = x;
                break 'refine_left;
            }
        }
    }
    let right_hi = (max_x + fringe).min(width - 1);
    'refine_right: for x in ((max_x + 1)..=right_hi).rev() {
        for yy in y_lo..=y_hi {
            if alpha_at(x, yy) >= ALPHA_SHADOW_TRIM_THRESHOLD {
                max_x = x;
                break 'refine_right;
            }
        }
    }

    let top_lo = min_y.saturating_sub(fringe);
    'refine_top: for yy in top_lo..min_y {
        for x in min_x..=max_x {
            if alpha_at(x, yy) >= ALPHA_SHADOW_TRIM_THRESHOLD {
                min_y = yy;
                break 'refine_top;
            }
        }
    }
    let bottom_hi = (max_y + fringe).min(height - 1);
    'refine_bottom: for yy in ((max_y + 1)..=bottom_hi).rev() {
        for x in min_x..=max_x {
            if alpha_at(x, yy) >= ALPHA_SHADOW_TRIM_THRESHOLD {
                max_y = yy;
                break 'refine_bottom;
            }
        }
    }

    let left_px = min_x;
    let right_px = width - 1 - max_x;
    let top_px = min_y;
    let bottom_px = height - 1 - max_y;

    let max_margin = left_px.max(right_px).max(top_px).max(bottom_px);
    if max_margin < SHADOW_TRIM_MIN_MARGIN_PX {
        if alpha_at(mid_x, mid_y) < ALPHA_VIBRANCY_CENTER_THRESHOLD {
            return AlphaTrimDecision::SwitchToOpaque;
        }
        return AlphaTrimDecision::NoTrim;
    }

    let crop_w = (max_x - min_x + 1) & !1;
    let crop_h = (max_y - min_y + 1) & !1;
    if crop_w < SHADOW_TRIM_MIN_CROP_W
        || crop_h < SHADOW_TRIM_MIN_CROP_H
        || left_px + crop_w > width
        || top_px + crop_h > height
    {
        return AlphaTrimDecision::NoTrim;
    }

    let base_scale = if fallback_scale.is_finite() {
        fallback_scale.max(1.0)
    } else {
        1.0
    };
    let scale_x = if logical_width.is_finite() && logical_width > 1.0 {
        (width as f32 / logical_width).max(0.01)
    } else {
        base_scale
    };
    let scale_y = if logical_height.is_finite() && logical_height > 1.0 {
        (height as f32 / logical_height).max(0.01)
    } else {
        base_scale
    };

    AlphaTrimDecision::Crop {
        pixel_crop: PixelCropRect {
            x: left_px,
            y: top_px,
            width: crop_w,
            height: crop_h,
        },
        content_inset: RectF {
            x: left_px as f32 / scale_x,
            y: top_px as f32 / scale_y,
            width: crop_w as f32 / scale_x,
            height: crop_h as f32 / scale_y,
        },
    }
}

/// 将 `32BGRA` 源缓冲按 `crop` 区域裁剪并写入目标缓冲（目标尺寸与裁剪尺寸相同时直接按行拷贝，
/// 若因小弹窗 `>= 128×128` 规则放大则执行确定性最近邻等比缩放）。
///
/// 全部索引均做严格边界校验，输入不合法时返回 `false` 且不 panic。
#[allow(clippy::too_many_arguments)]
#[must_use]
pub fn crop_and_scale_bgra_into(
    src: &[u8],
    src_w: usize,
    src_h: usize,
    src_bpr: usize,
    crop: PixelCropRect,
    dst: &mut [u8],
    dst_w: usize,
    dst_h: usize,
    dst_bpr: usize,
) -> bool {
    if crop.width == 0 || crop.height == 0 || dst_w == 0 || dst_h == 0 {
        return false;
    }
    let Some(crop_right) = crop.x.checked_add(crop.width) else {
        return false;
    };
    let Some(crop_bottom) = crop.y.checked_add(crop.height) else {
        return false;
    };
    if crop_right > src_w || crop_bottom > src_h {
        return false;
    }
    let (Some(min_src_bpr), Some(min_dst_bpr)) = (src_w.checked_mul(4), dst_w.checked_mul(4))
    else {
        return false;
    };
    if src_bpr < min_src_bpr || dst_bpr < min_dst_bpr {
        return false;
    }
    let (Some(src_req), Some(dst_req)) = (src_bpr.checked_mul(src_h), dst_bpr.checked_mul(dst_h))
    else {
        return false;
    };
    if src.len() < src_req || dst.len() < dst_req {
        return false;
    }

    if dst_w == crop.width && dst_h == crop.height {
        let row_bytes = crop.width * 4;
        for row in 0..crop.height {
            let s_off = (crop.y + row) * src_bpr + crop.x * 4;
            let d_off = row * dst_bpr;
            dst[d_off..d_off + row_bytes].copy_from_slice(&src[s_off..s_off + row_bytes]);
        }
        return true;
    }

    for dy in 0..dst_h {
        let sy = crop.y + (dy * crop.height) / dst_h;
        let s_row = sy * src_bpr;
        let d_row = dy * dst_bpr;
        for dx in 0..dst_w {
            let sx = crop.x + (dx * crop.width) / dst_w;
            let s_off = s_row + sx * 4;
            let d_off = d_row + dx * 4;
            dst[d_off..d_off + 4].copy_from_slice(&src[s_off..s_off + 4]);
        }
    }
    true
}

/// 建流首帧 `140ms` / `450ms` 及恢复可见单次 `SCScreenshotManager` 兜底状态机（纯时间推进，无墙钟耦合）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScreenshotFallbackState {
    next_stage: usize,
    got_first_frame: bool,
    one_shot_due: Option<Duration>,
}

impl ScreenshotFallbackState {
    /// 创建新流的初始兜底状态（等待 `140ms` 与 `450ms` 两档检查）。
    #[must_use]
    pub const fn new() -> Self {
        Self {
            next_stage: 0,
            got_first_frame: false,
            one_shot_due: None,
        }
    }

    /// 重置状态（建流或重建时调用）。
    pub fn reset(&mut self) {
        self.next_stage = 0;
        self.got_first_frame = false;
        self.one_shot_due = None;
    }

    /// 挂起一次单次截图补帧（如静态窗口从最小化恢复可见时，若 `delay` 内无新帧则补拍一次）。
    pub fn arm_one_shot(&mut self, elapsed_since_start: Duration, delay: Duration) {
        self.one_shot_due = Some(elapsed_since_start.saturating_add(delay));
    }

    /// 标记本流已成功产出有效帧，取消后续所有首帧及恢复截图兜底。
    pub fn mark_frame_delivered(&mut self) {
        self.got_first_frame = true;
        self.one_shot_due = None;
    }

    /// 返回距离下一次截图兜底触发还需等待的时长；若无待触发兜底则返回 `None`。
    #[must_use]
    pub fn time_until_next(&self, elapsed_since_start: Duration) -> Option<Duration> {
        let initial_wait = if !self.got_first_frame
            && self.next_stage < INITIAL_SCREENSHOT_FALLBACK_DELAYS_MS.len()
        {
            let target =
                Duration::from_millis(INITIAL_SCREENSHOT_FALLBACK_DELAYS_MS[self.next_stage]);
            Some(target.saturating_sub(elapsed_since_start))
        } else {
            None
        };
        let one_shot_wait = self
            .one_shot_due
            .map(|due| due.saturating_sub(elapsed_since_start));
        match (initial_wait, one_shot_wait) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }

    /// 若当前已到达下一档兜底触发时刻，消费该档并返回 `true`（调用方立即执行一次 `SCScreenshotManager` 补帧）。
    pub fn poll_due(&mut self, elapsed_since_start: Duration) -> bool {
        if !self.got_first_frame && self.next_stage < INITIAL_SCREENSHOT_FALLBACK_DELAYS_MS.len() {
            let target =
                Duration::from_millis(INITIAL_SCREENSHOT_FALLBACK_DELAYS_MS[self.next_stage]);
            if elapsed_since_start >= target {
                self.next_stage += 1;
                return true;
            }
        }
        if let Some(due) = self.one_shot_due {
            if elapsed_since_start >= due {
                self.one_shot_due = None;
                return true;
            }
        }
        false
    }
}

/// 非弹窗停动 `180ms` 单次锐化帧调度状态机（纯时间推进，无墙钟耦合）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IdleRefineState {
    enabled: bool,
    due_at_ms: Option<u64>,
}

impl IdleRefineState {
    /// 构造状态机（仅非弹窗启用）。
    #[must_use]
    pub const fn new(is_floating_popover: bool) -> Self {
        Self {
            enabled: !is_floating_popover,
            due_at_ms: None,
        }
    }

    /// 记录在 `now_ms` 收到一帧真实内容，重排 `180ms` 后的单次锐化触发时刻。
    pub fn on_real_frame(&mut self, now_ms: u64) {
        if self.enabled {
            self.due_at_ms = Some(now_ms.saturating_add(IDLE_REFINE_DELAY_MS));
        }
    }

    /// 取消待触发锐化（最小化、Resize、失效或重建时调用）。
    pub fn cancel(&mut self) {
        self.due_at_ms = None;
    }

    /// 查询距离锐化帧触发的剩余等待时长。
    #[must_use]
    pub fn time_until_due(&self, now_ms: u64) -> Option<Duration> {
        let due = self.due_at_ms?;
        Some(Duration::from_millis(due.saturating_sub(now_ms)))
    }

    /// 若已到达 `180ms` 静默门槛则一次性消费并返回 `true`（随后清零，绝不重复触发）。
    pub fn poll_due(&mut self, now_ms: u64) -> bool {
        let Some(due) = self.due_at_ms else {
            return false;
        };
        if now_ms >= due {
            self.due_at_ms = None;
            true
        } else {
            false
        }
    }
}

/// 计算非弹窗停动 `180ms` 锐化帧的相对时间戳（微秒，模 `2^32` 回绕安全）。
///
/// 优先对齐当前会话单调时钟相对值 `now_rel_us`（避免仅 `+16ms` 导致相对当前时钟落后 `~164ms`
/// 而被 `rc-sched` 判为 `DropReason::Stale`），同时在模 `2^32` 语义下保证不落后于
/// `last_emitted_ts_us.wrapping_add(1)` 以维持严格单调递增。
#[must_use]
pub const fn compute_idle_refine_timestamp_us(last_emitted_ts_us: u32, now_rel_us: u32) -> u32 {
    let min_next = last_emitted_ts_us.wrapping_add(1);
    if (now_rel_us.wrapping_sub(min_next) as i32) > 0 {
        now_rel_us
    } else {
        min_next
    }
}
