//! 单应用窗口级 ScreenCaptureKit 采集后端（[`WindowSckBackend`]）。
//!
//! 部分窗口级配置、透明阴影裁剪、幽灵壳过滤、首帧 `SCScreenshotManager` 兜底与
//! 停动 `180ms` 锐化策略借鉴自 OpenUU（MIT License, Copyright (c) 2026 onekb）。
//!
//! # 架构隔离与红队闭环
//! - 与既有全屏 [`crate::SckBackend`] 完全平行隔离，零触碰全屏热路径；
//! - **红队 M-P1-1（动态 Resize 零炸管线）**：维护配置代际号与 `capture_resolution` /
//!   `output_resolution`，`SCStream::updateConfiguration` 过渡期所有残余失配帧静默丢弃，
//!   完成后上报 [`InvalidationReason::ResolutionChanged`]；
//! - **红队 M-P1-2（显存与 QoS 隔离）**：正常窗 `queueDepth = 4`、弹窗/菜单 `queueDepth = 3`、
//!   **不挂 `SckStillSnapshotSource`**、非焦点窗与弹窗降档 `DispatchQoS::UserInitiated`。
//!
//! 本文件保持零 `unsafe`（所有 ObjC / CoreGraphics / CoreVideo 交互收敛在
//! `crate::ffi::window_stream`）。

pub mod shadow_crop;

#[cfg(target_os = "macos")]
use std::sync::Arc;
#[cfg(target_os = "macos")]
use std::time::{Duration, Instant};

#[cfg(target_os = "macos")]
use rc_capture::{CaptureBackend, CapturedFrame, DisplayInfo, FrameTexture, InvalidationReason};
#[cfg(target_os = "macos")]
use rc_pipeline::WindowCaptureConfig;
#[cfg(target_os = "macos")]
use rc_types::{CaptureSeq, DisplayId, Error, Resolution, Result, Timestamp};

#[cfg(target_os = "macos")]
use crate::ffi::{
    self,
    window_stream::{
        self, BgraInspectResult, WindowConfigGate, WindowControlEvent, WindowFrameEvent,
        WindowFrameMailbox, WindowOpenError, WindowStreamHandles,
    },
    PixelBufferHandle,
};

#[cfg(target_os = "macos")]
use self::shadow_crop::{
    compute_window_encode_resolution, ensure_minimum_encode_dimensions_capped,
    evaluate_window_geometry_action, select_geometry_poll_interval, select_window_dispatch_qos,
    should_accept_window_frame, should_query_display_scale, should_trigger_scale_change,
    should_trigger_window_resize, AlphaTrimDecision, IdleRefineState, PixelCropRect,
    ScaleSettleState, ScreenshotFallbackState, WindowCaptureKind, WindowDispatchQos,
    WindowGeometryAction, INITIAL_SCREENSHOT_FALLBACK_DELAYS_MS,
};

/// 创建单应用窗口级 ScreenCaptureKit 采集后端的工厂入口。
#[cfg(target_os = "macos")]
pub fn create_window_sck_backend(
    window_id: u32,
    cfg: &WindowCaptureConfig,
) -> Result<WindowSckBackend> {
    WindowSckBackend::new(window_id, cfg)
}

/// 单应用窗口级 ScreenCaptureKit 采集后端（实现 [`CaptureBackend`]）。
///
/// 针对单个 `CGWindowID` 建立 `SCContentFilter(desktopIndependentWindow:)` 采集流：
/// - 正常窗（`layer == 0`）：直接 `shouldBeOpaque = true` + `'420v'` 零拷贝；
/// - 浮动弹窗与原生 `NSMenu`（`layer > 0`）：首帧 `32BGRA` + `shouldBeOpaque = false` 执行
///   16×12 网格幽灵壳过滤、透明阴影外框双趟精确裁剪（触发 `cfg.on_content_inset`）与毛玻璃热切不透明；
/// - 窗口最小化进入被动静默挂起（`next_frame` 返回 `Ok(None)`，绝不反复触发 `Rebuild`）；
/// - 窗口关闭上报不可恢复 [`InvalidationReason::WindowClosed`]；
/// - 建流 `140ms`/`450ms` 零帧时经 `SCScreenshotManager` 补拍首帧；非弹窗停动 `180ms` 重发一次锐化帧。
#[cfg(target_os = "macos")]
pub struct WindowSckBackend {
    window_id: u32,
    cfg: WindowCaptureConfig,
    /// 当前存活的单窗 SCStream 句柄、邮箱与无锁配置代际门控（`None` 表示已失效待重建）。
    live: Option<(
        WindowStreamHandles,
        WindowFrameMailbox,
        Arc<WindowConfigGate>,
    )>,
    /// 单窗采集分类（正常窗 / 自定义弹窗 / 原生菜单）。
    kind: WindowCaptureKind,
    /// 从 `SCContentFilter::pointPixelScale` 读得的真实 backing 缩放倍率（`>= 1.0`）。
    point_pixel_scale: f32,
    /// 最近追踪的窗口逻辑原点坐标（点，锚点式推进以防慢速拖拽漏检跨屏）。
    last_window_origin: (f64, f64),
    /// 最近观测到的窗口所在在线显示器 backing scale（建流即种子化，防 1.5s 内首迁被 `None` 吞掉）。
    last_observed_display_scale: Option<f32>,
    /// 迁入 2× 屏瞬间 `SCContentFilter::pointPixelScale` 滞后于真实显示器缩放时的有界延迟对齐状态机（跨 `rebuild()` 保活防风暴）。
    scale_settle: ScaleSettleState,
    /// 上一次执行在线显示器 backing scale 查询的时刻。
    last_display_scale_check: Instant,
    /// 最近追踪的窗口逻辑尺寸（点）。
    logical_size: (f64, f64),
    /// 生效窗口层级。
    window_layer: i32,
    /// 当前配置给 `SCStream` 的采集输出分辨率（偶对齐 + 小弹窗 `>= 128×128`）。
    capture_resolution: Resolution,
    /// 当前对外交付给编码器的输出分辨率（未裁剪时等于 `capture_resolution`；裁剪后为裁剪目标尺寸）。
    output_resolution: Resolution,
    /// 自定义弹窗透明阴影裁剪矩形（像素空间，仅在 GPU `sourceRect` 不可用回退 CPU 裁剪时为 `Some`）。
    pixel_crop: Option<PixelCropRect>,
    /// 自定义弹窗是否已启用 GPU 零拷贝 `sourceRect` + `'420v'` 裁剪模式。
    gpu_crop_active: bool,
    /// 自定义弹窗 CPU 裁剪回退路径的可复用 `CVPixelBufferPool`（以及首帧裁剪用）。
    bgra_crop_pool: Option<window_stream::BgraCropPool>,
    /// 首帧触发 `AlphaTrimDecision::Crop` 且输出尺寸变化时暂存的已裁剪首帧：
    /// 在 `ResolutionChanged` 重配置后的下一次 `next_frame()` 立即交付，避免静态自定义弹窗永远空白。
    pending_cropped_first_frame: Option<(PixelBufferHandle, u64)>,
    /// 是否已完成首帧透明阴影 / 毛玻璃判定（常规窗恒为 `true`）。
    alpha_trim_done: bool,
    /// 是否曾向上游上报过非零 `content_inset`（跨 `rebuild()` 持久化，用于 Resize/重建变回无边距时显式发零清除）。
    reported_content_inset: bool,
    /// 是否处于焦点态（决定非弹窗的 QoS 等级；默认 `false` 即 `UserInitiated`）。
    is_focused: bool,
    /// 最近一次应用到采集线程的 QoS（避免每帧重复 pthread 系统调用）。
    applied_thread_qos: Option<WindowDispatchQos>,
    /// 是否处于窗口最小化被动静默挂起态（期间 `next_frame` 返回 `Ok(None)`，不触发 `Rebuild`）。
    minimized: bool,
    /// 会话内首帧 PTS 原点（当 `cfg.clock_origin_us == None` 时使用）。
    origin_pts_us: Option<u64>,
    /// 最近已交付帧的相对时间戳（微秒，确保 180ms 锐化帧时间戳严格单调递增）。
    last_emitted_ts_us: u32,
    /// 跨 rebuild 连续的采集帧序号。
    seq: CaptureSeq,
    /// 当前流建流时刻（用于 `140ms`/`450ms` 截图兜底与相对毫秒计时）。
    stream_started_at: Instant,
    /// 最近一次收到 SCK 帧或触发尺寸/恢复切换的时刻（用于静态窗几何轮询 75ms → 300ms 退避）。
    last_frame_received_at: Instant,
    /// 建流首帧 `SCScreenshotManager` 兜底状态机。
    screenshot_fallback: ScreenshotFallbackState,
    /// 非弹窗停动 `180ms` 单次锐化状态机。
    idle_refine: IdleRefineState,
    /// 非弹窗停动锐化用最近一帧句柄（触发一次或最小化/Resize/失效后立即释放归还池）。
    last_delivered_buffer: Option<Arc<PixelBufferHandle>>,
    /// 上一次轮询 CoreGraphics 窗口尺寸/存在性的时刻。
    last_geometry_poll: Instant,
    /// 待上报失效原因（重建前持续上报）。
    invalidation: Option<InvalidationReason>,
    /// 失效可读描述。
    invalidation_msg: String,
    /// 无锁采集诊断计数器（供管线 1Hz 采样）。
    diag_counters: Arc<rc_capture::CaptureDiagCounters>,
}

#[cfg(target_os = "macos")]
impl WindowSckBackend {
    /// 按目标窗口 ID 与配置创建并启动单窗 ScreenCaptureKit 采集流。
    pub fn new(window_id: u32, cfg: &WindowCaptureConfig) -> Result<Self> {
        if window_id == 0 {
            return Err(Error::InvalidConfig(
                "window_id 必须大于 0（0 保留给全屏桌面流）".to_string(),
            ));
        }
        if cfg.target_fps == 0 {
            return Err(Error::InvalidConfig(
                "WindowCaptureConfig::target_fps 必须大于 0".to_string(),
            ));
        }
        let now = Instant::now();
        let initial_kind =
            shadow_crop::classify_window_capture_kind(cfg.is_floating_popover, cfg.window_layer);
        let mut backend = Self {
            window_id,
            cfg: cfg.clone(),
            live: None,
            kind: initial_kind,
            point_pixel_scale: 1.0,
            last_window_origin: (0.0, 0.0),
            last_observed_display_scale: None,
            scale_settle: ScaleSettleState::new(),
            last_display_scale_check: now,
            logical_size: (128.0, 128.0),
            window_layer: cfg.window_layer,
            capture_resolution: Resolution::new(128, 128),
            output_resolution: Resolution::new(128, 128),
            pixel_crop: None,
            gpu_crop_active: false,
            bgra_crop_pool: None,
            pending_cropped_first_frame: None,
            alpha_trim_done: !initial_kind.uses_bgra_alpha_probe(),
            reported_content_inset: false,
            is_focused: false,
            applied_thread_qos: None,
            minimized: false,
            origin_pts_us: None,
            last_emitted_ts_us: 0,
            seq: CaptureSeq(0),
            stream_started_at: now,
            last_frame_received_at: now,
            screenshot_fallback: ScreenshotFallbackState::new(),
            idle_refine: IdleRefineState::new(initial_kind.is_floating_popover()),
            last_delivered_buffer: None,
            last_geometry_poll: now,
            invalidation: None,
            invalidation_msg: String::new(),
            diag_counters: Arc::new(rc_capture::CaptureDiagCounters::default()),
        };
        backend.establish(false)?;
        Ok(backend)
    }

    /// 目标原生窗口 ID（`CGWindowID`）。
    #[must_use]
    pub fn window_id(&self) -> u32 {
        self.window_id
    }

    /// 当前单窗采集分类（正常窗 / 自定义弹窗 / 原生菜单）。
    #[must_use]
    pub fn capture_kind(&self) -> WindowCaptureKind {
        self.kind
    }

    /// 当前无锁配置代际号（每次动态 Resize 递增；流未就绪时为 `0`）。
    #[must_use]
    pub fn config_generation(&self) -> u64 {
        self.live
            .as_ref()
            .map_or(0, |(_, _, gate)| gate.current_generation())
    }

    /// 当前是否处于窗口最小化被动静默挂起态。
    #[must_use]
    pub fn is_minimized(&self) -> bool {
        self.minimized
    }

    /// 显式切换窗口最小化被动静默挂起状态（供外部拓扑状态机联动）。
    ///
    /// 进入最小化时释放暂存帧并取消 `180ms` 锐化计时，绝不触发 `Rebuild`；
    /// 恢复可见时解除静默挂起等待新帧到达。
    pub fn set_minimized(&mut self, minimized: bool) {
        if self.minimized == minimized {
            return;
        }
        self.minimized = minimized;
        if minimized {
            self.idle_refine.cancel();
            self.last_delivered_buffer = None;
            self.pending_cropped_first_frame = None;
        } else {
            self.last_frame_received_at = Instant::now();
        }
    }

    /// 更新本窗口是否处于焦点态（影响非弹窗采集线程 QoS；弹窗始终保持 `UserInitiated`）。
    pub fn set_focused(&mut self, focused: bool) {
        self.is_focused = focused;
    }

    /// 主动通知窗口逻辑尺寸变化（单位：点）；若变化 `> 2pt` 且导致采集分辨率变化，
    /// 则在原地执行 `SCStream::updateConfiguration` 并在完成后标记 [`InvalidationReason::ResolutionChanged`]。
    ///
    /// 返回 `Ok(true)` 表示已触发配置切换并标记 `ResolutionChanged`，`Ok(false)` 表示未达阈值或编码分辨率未变。
    pub fn notify_logical_size(&mut self, logical_width: f64, logical_height: f64) -> Result<bool> {
        if !should_trigger_window_resize(
            self.logical_size,
            (logical_width, logical_height),
            self.kind.is_floating_popover(),
        ) {
            return Ok(false);
        }
        self.apply_resize(logical_width, logical_height)
    }

    /// 打开全新单窗 `SCStream`（`new` 与流死亡/跨屏后的 `rebuild` 共用；`force_refresh = true` 绕过 400ms 缓存获取新鲜 2× `SCContentFilter`）。
    fn establish(&mut self, force_refresh: bool) -> Result<()> {
        let opened = window_stream::open_window_stream(
            self.window_id,
            self.cfg.target_fps,
            self.cfg.max_long_edge,
            self.cfg.is_floating_popover,
            self.cfg.window_layer,
            self.is_focused,
            force_refresh,
            Arc::clone(&self.diag_counters),
        );
        match opened {
            Ok((handles, mailbox, gate, meta)) => {
                let now = Instant::now();
                // 优先读取同源 CoreGraphics 坐标与当前所在在线显示器 backing scale 并立即种子化，
                // 杜绝建流后 1.5s 内首次跨屏迁移因 `last_observed_display_scale == None` 被吞掉。
                let cg_info = window_stream::query_cg_window_info(self.window_id);
                let seeded_origin = cg_info
                    .map(|info| (info.origin_x, info.origin_y))
                    .unwrap_or(meta.origin);
                let seeded_w = cg_info
                    .map(|info| info.logical_width)
                    .filter(|w| w.is_finite() && *w >= 2.0)
                    .unwrap_or(meta.logical_size.0);
                let seeded_h = cg_info
                    .map(|info| info.logical_height)
                    .filter(|h| h.is_finite() && *h >= 2.0)
                    .unwrap_or(meta.logical_size.1);
                let initial_cg_scale = ffi::display_backing_scale_for_rect(
                    seeded_origin.0,
                    seeded_origin.1,
                    seeded_w,
                    seeded_h,
                )
                .unwrap_or(meta.point_pixel_scale);

                self.live = Some((handles, mailbox, gate));
                self.point_pixel_scale = meta.point_pixel_scale;
                self.last_window_origin = seeded_origin;
                self.last_observed_display_scale = Some(initial_cg_scale);
                self.scale_settle
                    .on_established(meta.point_pixel_scale, initial_cg_scale);
                self.last_display_scale_check = now;
                self.logical_size = meta.logical_size;
                self.window_layer = meta.window_layer;
                self.kind = meta.kind;
                self.capture_resolution = meta.capture_resolution;
                self.output_resolution = meta.capture_resolution;
                self.pixel_crop = None;
                self.gpu_crop_active = false;
                self.bgra_crop_pool = None;
                self.pending_cropped_first_frame = None;
                self.alpha_trim_done = !meta.kind.uses_bgra_alpha_probe();
                if !meta.kind.uses_bgra_alpha_probe() {
                    self.clear_reported_content_inset_if_needed();
                }
                self.minimized = false;
                self.origin_pts_us = None;
                self.stream_started_at = now;
                self.last_frame_received_at = now;
                self.last_geometry_poll = now;
                self.screenshot_fallback.reset();
                self.idle_refine = IdleRefineState::new(meta.kind.is_floating_popover());
                self.last_delivered_buffer = None;
                self.invalidation = None;
                self.invalidation_msg.clear();
                Ok(())
            }
            Err(WindowOpenError::Closed(msg)) => {
                Err(self.invalidate(InvalidationReason::WindowClosed, msg))
            }
            Err(WindowOpenError::Other(msg)) => {
                let reason = if ffi::is_screen_locked() || ffi::is_display_asleep(None) {
                    InvalidationReason::SessionLocked
                } else {
                    InvalidationReason::Unknown
                };
                Err(self.invalidate(reason, msg))
            }
        }
    }

    /// 原地执行 `SCStream::updateConfiguration` 切换分辨率：
    /// 过渡期通过 `WindowConfigGate` 静默丢弃全部旧尺寸残帧，完成后保持流存活并标记 `ResolutionChanged`。
    fn apply_resize(&mut self, logical_width: f64, logical_height: f64) -> Result<bool> {
        let next_capture = compute_window_encode_resolution(
            logical_width,
            logical_height,
            self.point_pixel_scale,
            self.cfg.max_long_edge,
            self.kind.is_floating_popover(),
        );
        self.logical_size = (logical_width, logical_height);
        if next_capture == self.capture_resolution
            && self.pixel_crop.is_none()
            && !self.gpu_crop_active
        {
            return Ok(false);
        }
        let Some((handles, mailbox, gate)) = &self.live else {
            return Ok(false);
        };

        gate.begin_reconfigure(next_capture);
        mailbox.clear_pending_frame();
        self.idle_refine.cancel();
        self.last_delivered_buffer = None;
        self.pending_cropped_first_frame = None;
        self.bgra_crop_pool = None;

        let reset_bgra_probe = self.kind.uses_bgra_alpha_probe();
        let update_res = handles.update_dimensions_and_reset_probe(next_capture, reset_bgra_probe);
        gate.finish_reconfigure();

        if let Err(err_msg) = update_res {
            if window_stream::query_cg_window_info(self.window_id).is_none() {
                return Err(self.invalidate(
                    InvalidationReason::WindowClosed,
                    format!("窗口 {} 在 Resize 期间已关闭: {err_msg}", self.window_id),
                ));
            }
            return Err(self.invalidate(
                InvalidationReason::ResolutionChanged,
                format!("单窗 updateConfiguration 失败，转入全量重建: {err_msg}"),
            ));
        }

        // Resize 后重置弹窗阴影裁剪状态，重新分析新尺寸下的透明外框。
        if reset_bgra_probe {
            self.pixel_crop = None;
            self.gpu_crop_active = false;
            self.alpha_trim_done = false;
        }
        self.capture_resolution = next_capture;
        self.output_resolution = next_capture;
        self.last_frame_received_at = Instant::now();
        self.invalidation = Some(InvalidationReason::ResolutionChanged);
        self.invalidation_msg = format!(
            "单窗 {} 尺寸更新为 {}x{}",
            self.window_id, next_capture.width, next_capture.height
        );
        Ok(true)
    }

    /// 标记失效并拆除底层流（`ResolutionChanged` 原地热更新路径除外）。
    fn invalidate(&mut self, reason: InvalidationReason, msg: impl Into<String>) -> Error {
        self.live = None;
        self.idle_refine.cancel();
        self.last_delivered_buffer = None;
        self.pending_cropped_first_frame = None;
        self.bgra_crop_pool = None;
        self.gpu_crop_active = false;
        self.invalidation = Some(reason);
        self.invalidation_msg = msg.into();
        reason.to_capture_error(self.invalidation_msg.clone())
    }

    fn ensure_thread_qos(&mut self) {
        let desired = select_window_dispatch_qos(self.kind.is_floating_popover(), self.is_focused);
        if self.applied_thread_qos != Some(desired) {
            window_stream::set_current_thread_window_qos(desired);
            self.applied_thread_qos = Some(desired);
        }
    }

    fn elapsed_ms_since_start(&self) -> u64 {
        u64::try_from(self.stream_started_at.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    fn pts_to_relative_ts(&mut self, pts_us: u64) -> Timestamp {
        let origin = match self.cfg.clock_origin_us {
            Some(o) => o,
            None => *self.origin_pts_us.get_or_insert(pts_us),
        };
        let delta = pts_us.saturating_sub(origin);
        let ts = u32::try_from(delta).unwrap_or(u32::MAX);
        self.last_emitted_ts_us = self.last_emitted_ts_us.max(ts);
        Timestamp(ts)
    }

    /// 定期轮询窗口是否存在、静态取消最小化恢复、跨屏 `pointPixelScale` 变化及逻辑尺寸变化 `> 2pt`。
    fn maybe_poll_window_geometry(&mut self) -> Result<()> {
        let interval =
            select_geometry_poll_interval(self.minimized, self.last_frame_received_at.elapsed());
        if self.last_geometry_poll.elapsed() < interval {
            return Ok(());
        }
        self.last_geometry_poll = Instant::now();
        let Some(info) = window_stream::query_cg_window_info(self.window_id) else {
            return Err(self.invalidate(
                InvalidationReason::WindowClosed,
                format!("目标窗口 {} 已关闭", self.window_id),
            ));
        };
        if self.minimized && info.is_onscreen {
            self.minimized = false;
            self.last_frame_received_at = Instant::now();
            self.screenshot_fallback.arm_one_shot(
                self.stream_started_at.elapsed(),
                Duration::from_millis(INITIAL_SCREENSHOT_FALLBACK_DELAYS_MS[0]),
            );
        }
        if !self.minimized {
            let latest_filter_scale = self
                .live
                .as_ref()
                .map(|(handles, _, _)| handles.current_point_pixel_scale());
            let size_changed = should_trigger_window_resize(
                self.logical_size,
                (info.logical_width, info.logical_height),
                self.kind.is_floating_popover(),
            );
            let next_origin = (info.origin_x, info.origin_y);
            let stream_elapsed = self.stream_started_at.elapsed();
            let settle_due = self.scale_settle.is_due(stream_elapsed);
            let queried_cg_scale = if settle_due
                || should_query_display_scale(
                    self.last_window_origin,
                    next_origin,
                    size_changed,
                    self.last_display_scale_check.elapsed(),
                ) {
                self.last_display_scale_check = Instant::now();
                if next_origin.0.is_finite() && next_origin.1.is_finite() {
                    self.last_window_origin = next_origin;
                }
                ffi::display_backing_scale_for_rect(
                    info.origin_x,
                    info.origin_y,
                    info.logical_width,
                    info.logical_height,
                )
            } else {
                None
            };

            let mut action = evaluate_window_geometry_action(
                self.point_pixel_scale,
                latest_filter_scale,
                &mut self.last_observed_display_scale,
                queried_cg_scale,
                size_changed,
            );
            if !matches!(action, WindowGeometryAction::RebuildForScaleChange { .. }) {
                if let Some(target_scale) = self.scale_settle.poll_due(
                    stream_elapsed,
                    self.point_pixel_scale,
                    queried_cg_scale.or(self.last_observed_display_scale),
                ) {
                    if should_trigger_scale_change(self.point_pixel_scale, target_scale) {
                        action = WindowGeometryAction::RebuildForScaleChange {
                            next_scale: target_scale,
                        };
                    }
                }
            }

            match action {
                WindowGeometryAction::RebuildForScaleChange { next_scale } => {
                    // 跨 1×↔2× 显示器时 `scale_changed` 严格优先于 `size_changed`：
                    // 必须拆除 `self.live` 以在 `rebuild()` 经 `force_refresh = true` 重建新鲜 `SCContentFilter`。
                    return Err(self.invalidate(
                        InvalidationReason::ResolutionChanged,
                        format!(
                            "单窗 {} 跨屏或缩放倍率变化 ({:.2}x -> {:.2}x)，重建 SCContentFilter",
                            self.window_id, self.point_pixel_scale, next_scale
                        ),
                    ));
                }
                WindowGeometryAction::InPlaceResize => {
                    let target_w = if info.logical_width.is_finite() && info.logical_width >= 2.0 {
                        info.logical_width
                    } else {
                        self.logical_size.0
                    };
                    let target_h = if info.logical_height.is_finite() && info.logical_height >= 2.0
                    {
                        info.logical_height
                    } else {
                        self.logical_size.1
                    };
                    if self.apply_resize(target_w, target_h)? {
                        return Err(InvalidationReason::ResolutionChanged
                            .to_capture_error(self.invalidation_msg.clone()));
                    }
                }
                WindowGeometryAction::None => {}
            }
        }
        Ok(())
    }

    /// 封装已就绪且尺寸匹配 `self.output_resolution` 的 `PixelBufferHandle` 为对外 `CapturedFrame`。
    fn finalize_delivered_frame(
        &mut self,
        final_buffer: PixelBufferHandle,
        pts_us: u64,
    ) -> Result<Option<CapturedFrame>> {
        let (out_w, out_h, _, _) = final_buffer.info();
        if out_w != self.output_resolution.width || out_h != self.output_resolution.height {
            return Ok(None);
        }

        self.screenshot_fallback.mark_frame_delivered();
        // 先保存上帧时间戳再计算相对时刻，保证正常递增帧绝不误加 +1us，回退/相等时严格单调递增。
        let prev_ts = self.last_emitted_ts_us;
        let mut timestamp = self.pts_to_relative_ts(pts_us);
        if self.seq.0 > 0 && timestamp.0 <= prev_ts {
            timestamp = Timestamp(prev_ts.saturating_add(1));
            self.last_emitted_ts_us = timestamp.0;
        }
        let next_seq = self.seq.0.checked_add(1).ok_or_else(|| {
            InvalidationReason::Unknown.to_capture_error("单窗采集序号耗尽 u64".to_string())
        })?;
        self.seq = CaptureSeq(next_seq);
        let texture = FrameTexture::CVPixelBuffer(final_buffer.as_opaque_ptr());
        let buf_arc = Arc::new(final_buffer);
        if !self.kind.is_floating_popover() {
            self.last_delivered_buffer = Some(Arc::clone(&buf_arc));
            let now_ms = self.elapsed_ms_since_start();
            self.idle_refine.on_real_frame(now_ms);
        }
        self.diag_counters
            .delivered_frames
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(Some(CapturedFrame {
            texture,
            timestamp,
            dirty: None,
            seq: self.seq,
            is_repeat: false,
            resource_guard: Some(buf_arc),
        }))
    }

    /// 若曾上报过非零 `content_inset`，向上游补发零尺寸 `RectF` 清除过期裁剪框。
    fn clear_reported_content_inset_if_needed(&mut self) {
        if self.reported_content_inset {
            self.reported_content_inset = false;
            if let Some(cb) = &self.cfg.on_content_inset {
                cb(
                    self.window_id,
                    rc_pipeline::RectF {
                        x: 0.0,
                        y: 0.0,
                        width: 0.0,
                        height: 0.0,
                    },
                );
            }
        }
    }

    /// 处理单帧候选 `PixelBufferHandle`（幽灵壳过滤 → 首帧阴影裁剪/毛玻璃热切 → GPU 零拷贝 NV12 切换 → 封装 `CapturedFrame`）。
    ///
    /// 返回 `Ok(None)` 表示该帧被静默丢弃（幽灵壳 / 尺寸失配），`Err(ResolutionChanged)` 表示首帧阴影裁剪改变了输出分辨率
    ///（首帧已裁剪并暂存于 `pending_cropped_first_frame`，将在重建后的下一次 `next_frame` 立即交付）。
    fn process_candidate_buffer(
        &mut self,
        buffer: PixelBufferHandle,
        mut pts_us: u64,
    ) -> Result<Option<CapturedFrame>> {
        let (buf_w, buf_h, _, _) = buffer.info();
        if buf_w != self.capture_resolution.width || buf_h != self.capture_resolution.height {
            return Ok(None);
        }

        let mut precropped_first_frame: Option<PixelBufferHandle> = None;

        if self.kind.uses_bgra_alpha_probe() && !self.alpha_trim_done {
            match window_stream::inspect_bgra_pixel_buffer(
                &buffer,
                self.logical_size.0 as f32,
                self.logical_size.1 as f32,
                self.point_pixel_scale,
                true,
            ) {
                BgraInspectResult::GhostShell => {
                    // 全透明幽灵壳（16×12 采样全 alpha < 16），静默丢弃并保持 alpha_trim_done=false。
                    return Ok(None);
                }
                BgraInspectResult::Visible(decision) => {
                    self.alpha_trim_done = true;
                    match decision {
                        AlphaTrimDecision::NoTrim | AlphaTrimDecision::SwitchToOpaque => {
                            self.clear_reported_content_inset_if_needed();
                            if let Some((handles, _, _)) = &self.live {
                                let _ = handles.switch_to_nv12_opaque(None);
                                // 同步 `SCStream::updateConfiguration` XPC 可能耗时 10–50ms，
                                // 刷新至新鲜主机时钟防止唯一首帧在 `rc-sched` 被 22ms `Stale` 丢弃。
                                pts_us = pts_us.max(ffi::host_time_us());
                            }
                        }
                        AlphaTrimDecision::Crop {
                            pixel_crop,
                            content_inset,
                        } => {
                            if let Some(cb) = &self.cfg.on_content_inset {
                                cb(self.window_id, content_inset);
                                self.reported_content_inset = true;
                            }
                            let cropped_res = ensure_minimum_encode_dimensions_capped(
                                pixel_crop.width as u32,
                                pixel_crop.height as u32,
                                true,
                                self.cfg.max_long_edge,
                            );
                            let cropped_first = window_stream::crop_bgra_pixel_buffer_with_pool(
                                &mut self.bgra_crop_pool,
                                &buffer,
                                pixel_crop,
                                cropped_res,
                            );
                            // 优先切换 GPU 零拷贝 `sourceRect` + `'420v'` + `shouldBeOpaque = true`；
                            // 若不支持或失败则保留 `pixel_crop` 并走可复用 `CVPixelBufferPool` CPU 裁剪回退。
                            let switched_gpu = if let Some((handles, mailbox, gate)) = &self.live {
                                gate.begin_reconfigure(cropped_res);
                                mailbox.clear_pending_frame();
                                let ok = matches!(
                                    handles
                                        .switch_to_nv12_opaque(Some((content_inset, cropped_res))),
                                    Ok(true)
                                );
                                if !ok {
                                    gate.begin_reconfigure(self.capture_resolution);
                                }
                                gate.finish_reconfigure();
                                // 同步 `SCStream::updateConfiguration` XPC 后立刻刷新时间戳（覆盖小菜单
                                // `cropped_res == output_resolution` 直落 `finalize_delivered_frame` 的路径）。
                                pts_us = pts_us.max(ffi::host_time_us());
                                ok
                            } else {
                                false
                            };
                            if switched_gpu {
                                self.capture_resolution = cropped_res;
                                self.pixel_crop = None;
                                self.gpu_crop_active = true;
                                self.bgra_crop_pool = None;
                            } else {
                                self.pixel_crop = Some(pixel_crop);
                                self.gpu_crop_active = false;
                            }
                            if cropped_res != self.output_resolution {
                                self.output_resolution = cropped_res;
                                self.last_delivered_buffer = None;
                                self.idle_refine.cancel();
                                if let Some(first_buf) = cropped_first {
                                    // 不在此处过早解除 `screenshot_fallback`：待 `finalize_delivered_frame`
                                    // 真正交付首帧时自动解除，若中途重建失败仍保留补拍兜底。
                                    self.pending_cropped_first_frame = Some((first_buf, pts_us));
                                }
                                self.invalidation = Some(InvalidationReason::ResolutionChanged);
                                self.invalidation_msg = format!(
                                    "自定义弹窗 {} 阴影裁剪输出更新为 {}x{}",
                                    self.window_id, cropped_res.width, cropped_res.height
                                );
                                return Err(InvalidationReason::ResolutionChanged
                                    .to_capture_error(self.invalidation_msg.clone()));
                            }
                            precropped_first_frame = cropped_first;
                        }
                    }
                }
                BgraInspectResult::NotBgra => {
                    self.alpha_trim_done = true;
                    self.clear_reported_content_inset_if_needed();
                }
            }
        }

        let final_buffer = if let Some(first_buf) = precropped_first_frame {
            first_buf
        } else if let Some(crop) = self.pixel_crop {
            let Some(cropped) = window_stream::crop_bgra_pixel_buffer_with_pool(
                &mut self.bgra_crop_pool,
                &buffer,
                crop,
                self.output_resolution,
            ) else {
                return Ok(None);
            };
            cropped
        } else {
            buffer
        };

        self.finalize_delivered_frame(final_buffer, pts_us)
    }

    /// 停动 `180ms` 后重发最近一帧 `PixelBufferHandle` 触发单次锐化编码（仅非弹窗）。
    fn try_emit_idle_refine_frame(&mut self) -> Result<Option<CapturedFrame>> {
        let Some(buf_arc) = self.last_delivered_buffer.take() else {
            return Ok(None);
        };
        let (w, h, _, _) = buf_arc.info();
        if w != self.output_resolution.width || h != self.output_resolution.height {
            return Ok(None);
        }
        let next_seq = self.seq.0.checked_add(1).ok_or_else(|| {
            InvalidationReason::Unknown.to_capture_error("单窗采集序号耗尽 u64".to_string())
        })?;
        self.seq = CaptureSeq(next_seq);
        let prev_ts_us = self.last_emitted_ts_us;
        let now_rel = self.pts_to_relative_ts(ffi::host_time_us()).0;
        let ts_us = shadow_crop::compute_idle_refine_timestamp_us(prev_ts_us, now_rel);
        self.last_emitted_ts_us = ts_us;
        let texture = FrameTexture::CVPixelBuffer(buf_arc.as_opaque_ptr());
        self.diag_counters
            .delivered_frames
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(Some(CapturedFrame {
            texture,
            timestamp: Timestamp(ts_us),
            dirty: None,
            seq: self.seq,
            is_repeat: false,
            resource_guard: Some(buf_arc),
        }))
    }
}

#[cfg(target_os = "macos")]
impl CaptureBackend for WindowSckBackend {
    fn next_frame(&mut self, timeout: Duration) -> Result<Option<CapturedFrame>> {
        self.ensure_thread_qos();

        if let Some(reason) = self.invalidation {
            return Err(reason.to_capture_error(self.invalidation_msg.clone()));
        }
        if self.live.is_none() {
            return Err(self.invalidate(InvalidationReason::Unknown, "单窗流不存在且无失效记录"));
        }

        if let Some((stashed_buf, stashed_pts)) = self.pending_cropped_first_frame.take() {
            self.last_frame_received_at = Instant::now();
            // 经历 `ResolutionChanged -> rebuild()` 往返后刷新至当前主机时钟，
            // 避免静态菜单的唯一首帧被 `rc-sched` 22ms `DropReason::Stale` 丢弃。
            let delivery_pts = if self.live.is_some() {
                stashed_pts.max(ffi::host_time_us())
            } else {
                stashed_pts
            };
            if let Some(frame) = self.finalize_delivered_frame(stashed_buf, delivery_pts)? {
                return Ok(Some(frame));
            }
        }

        self.maybe_poll_window_geometry()?;

        let overall_deadline = Instant::now()
            .checked_add(timeout)
            .unwrap_or_else(|| Instant::now() + Duration::from_secs(1));

        loop {
            let now = Instant::now();
            let remaining = overall_deadline.saturating_duration_since(now);
            let mut wait_slice = remaining;

            let poll_interval = select_geometry_poll_interval(
                self.minimized,
                self.last_frame_received_at.elapsed(),
            );
            let until_poll = poll_interval.saturating_sub(self.last_geometry_poll.elapsed());
            wait_slice = wait_slice.min(until_poll);

            if !self.minimized {
                if let Some(until_shot) = self
                    .screenshot_fallback
                    .time_until_next(self.stream_started_at.elapsed())
                {
                    wait_slice = wait_slice.min(until_shot);
                }
                let now_ms = self.elapsed_ms_since_start();
                if let Some(until_refine) = self.idle_refine.time_until_due(now_ms) {
                    wait_slice = wait_slice.min(until_refine);
                }
            }

            let (event, current_gen) = {
                let Some((_, mailbox, gate)) = &self.live else {
                    return Err(
                        self.invalidate(InvalidationReason::Unknown, "单窗流在等待期间丢失")
                    );
                };
                let ev = mailbox.recv_timeout(wait_slice);
                (ev, gate.current_generation())
            };

            match event {
                Some(WindowFrameEvent::Frame(payload)) => {
                    self.minimized = false;
                    self.last_frame_received_at = Instant::now();
                    let (bw, bh, _, _) = payload.buffer.info();
                    if !should_accept_window_frame(
                        payload.generation,
                        current_gen,
                        bw,
                        bh,
                        self.capture_resolution,
                    ) {
                        // 丢弃旧代际/尺寸不匹配残帧，绝不送入编码器。
                        if Instant::now() >= overall_deadline {
                            return Ok(None);
                        }
                        continue;
                    }
                    if let Some(frame) =
                        self.process_candidate_buffer(payload.buffer, payload.pts_us)?
                    {
                        return Ok(Some(frame));
                    }
                }
                Some(WindowFrameEvent::Control(WindowControlEvent::Suspended)) => {
                    if window_stream::query_cg_window_info(self.window_id).is_none() {
                        return Err(self.invalidate(
                            InvalidationReason::WindowClosed,
                            format!("目标窗口 {} 在挂起回调时已关闭", self.window_id),
                        ));
                    }
                    if ffi::is_screen_locked() || ffi::is_display_asleep(None) {
                        return Err(self.invalidate(
                            InvalidationReason::SessionLocked,
                            "系统锁屏或熄屏，单窗采集挂起待重建",
                        ));
                    }
                    // 窗口最小化：进入被动静默挂起，直接返回 Ok(None)，绝不反复触发 Rebuild。
                    self.set_minimized(true);
                    return Ok(None);
                }
                Some(WindowFrameEvent::Control(WindowControlEvent::StreamInactive)) => {
                    if window_stream::query_cg_window_info(self.window_id).is_none() {
                        return Err(self.invalidate(
                            InvalidationReason::WindowClosed,
                            format!(
                                "目标窗口 {} 已关闭（streamDidBecomeInactive）",
                                self.window_id
                            ),
                        ));
                    }
                    self.set_minimized(true);
                    return Ok(None);
                }
                Some(WindowFrameEvent::Control(WindowControlEvent::StreamActive)) => {
                    if self.minimized {
                        self.set_minimized(false);
                        self.screenshot_fallback.arm_one_shot(
                            self.stream_started_at.elapsed(),
                            Duration::from_millis(INITIAL_SCREENSHOT_FALLBACK_DELAYS_MS[0]),
                        );
                    }
                }
                Some(WindowFrameEvent::Control(WindowControlEvent::Stopped { message })) => {
                    if window_stream::query_cg_window_info(self.window_id).is_none() {
                        return Err(self.invalidate(
                            InvalidationReason::WindowClosed,
                            format!("目标窗口 {} 已关闭: {message}", self.window_id),
                        ));
                    }
                    let reason = if ffi::is_screen_locked() || ffi::is_display_asleep(None) {
                        InvalidationReason::SessionLocked
                    } else {
                        InvalidationReason::AccessLost
                    };
                    return Err(self.invalidate(reason, format!("单窗 SCStream 已停止: {message}")));
                }
                None => {
                    self.maybe_poll_window_geometry()?;
                    if !self.minimized {
                        // 140ms / 450ms 建流零帧兜底：通过 SCScreenshotManager 补拍首帧。
                        if self
                            .screenshot_fallback
                            .poll_due(self.stream_started_at.elapsed())
                        {
                            let shot = self.live.as_ref().and_then(|(handles, _, _)| {
                                handles.capture_screenshot_fallback(Duration::from_millis(250))
                            });
                            if let Some((buf, pts_us)) = shot {
                                if let Some(frame) = self.process_candidate_buffer(buf, pts_us)? {
                                    return Ok(Some(frame));
                                }
                            }
                        }
                        // 非弹窗停动 180ms 单次锐化帧。
                        let now_ms = self.elapsed_ms_since_start();
                        if self.idle_refine.poll_due(now_ms) {
                            if let Some(frame) = self.try_emit_idle_refine_frame()? {
                                return Ok(Some(frame));
                            }
                        }
                    }
                }
            }

            if Instant::now() >= overall_deadline {
                return Ok(None);
            }
        }
    }

    fn poll_invalidation(&mut self) -> Option<InvalidationReason> {
        self.invalidation
    }

    fn rebuild(&mut self) -> Result<()> {
        if matches!(self.invalidation, Some(InvalidationReason::WindowClosed)) {
            return Err(InvalidationReason::WindowClosed
                .to_capture_error(format!("目标窗口 {} 已关闭，不可重建", self.window_id)));
        }
        // 若为原地 `updateConfiguration` 或阴影裁剪触发的 `ResolutionChanged` 且流仍存活，
        // 无需销毁重建 `SCStream`，仅清零失效标志并刷新邮箱残帧即可无感续采。
        if matches!(
            self.invalidation,
            Some(InvalidationReason::ResolutionChanged)
        ) {
            if let Some((_, mailbox, _)) = &self.live {
                // 若存在裁剪暂存首帧，`process_candidate_buffer` 已在 `begin_reconfigure` 内清过旧残帧，
                // 不再抹掉重配后 SCK 可能已新产出的清晰帧。
                if self.pending_cropped_first_frame.is_none() {
                    mailbox.clear_pending_frame();
                }
                self.invalidation = None;
                self.invalidation_msg.clear();
                self.last_delivered_buffer = None;
                self.idle_refine.cancel();
                return Ok(());
            }
        }

        self.live = None;
        self.invalidation = None;
        self.invalidation_msg.clear();
        self.last_delivered_buffer = None;
        self.pending_cropped_first_frame = None;
        self.bgra_crop_pool = None;
        self.gpu_crop_active = false;
        self.idle_refine.cancel();
        self.establish(true)
    }

    fn display_info(&self) -> DisplayInfo {
        DisplayInfo {
            id: DisplayId(self.window_id),
            resolution: self.output_resolution,
            scale: self.point_pixel_scale,
            hdr: false,
        }
    }

    fn still_snapshot_source(&self) -> Option<Arc<dyn rc_capture::StillSnapshotSource>> {
        // 红队 M-P1-2：单窗流严格不挂 SckStillSnapshotSource，避免多窗常驻额外 IOSurface 占用。
        None
    }

    fn is_realtime_source(&self) -> bool {
        true
    }

    fn diag_counters(&self) -> Option<Arc<rc_capture::CaptureDiagCounters>> {
        Some(Arc::clone(&self.diag_counters))
    }

    fn backend_name(&self) -> &'static str {
        "SCK-Window"
    }
}

#[cfg(test)]
mod tests;
