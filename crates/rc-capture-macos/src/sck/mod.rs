//! [`CaptureBackend`] 的 ScreenCaptureKit 实现。
//!
//! 流程（对应 T12 的 M 条目）：
//! 1. 枚举 `SCShareableContent` → 选显示器（坑 5：先枚举才能建 filter）；
//! 2. `SCContentFilter`（整屏，坑 10：每显示器一个 stream）；
//! 3. `SCStreamConfiguration`：`'420v'`（M5）、`showsCursor=false`（M7）、
//!    输出逻辑分辨率（M9：Retina 下采样）；
//! 4. `SCStream` + 独立串行 dispatch queue 上的帧回调（坑 6），
//!    回调只做提取，帧经最新帧优先单槽邮箱交给 [`next_frame`](SckBackend::next_frame)；
//! 5. `stream:didStopWithError:`（M10，权限撤销）→ `AccessLost`，可重建。
//!
//! 关键语义：
//! - **C1（静止）**：SCK 只在内容变化时回调，静止时 `next_frame` 阻塞到超时
//!   返回 `Ok(None)`，绝不编造重复帧；
//! - **C2（时间戳）**：取 CMSampleBuffer 的 PTS（内容变化时刻），以首帧为
//!   原点换算微秒（见 [`pts_to_timestamp`]）；
//! - **C5（rebuild 幂等）**：`rebuild` 丢弃旧流、重建新流（M8：SCStream
//!   停止后不可复用），连续调用无叠加副作用；
//! - **M10**：失效通过 [`InvalidationReason`] 上报而不是 panic。
//!
//! 本文件不含 unsafe —— 所有 ObjC/FFI 交互都在 [`crate::ffi`]。

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use rc_capture::{
    CaptureBackend, CapturedFrame, DisplayInfo, FrameTexture, InvalidationReason,
    StillSnapshotSource,
};
use rc_types::{CaptureSeq, DisplayId, Error, Rect, Resolution, Result, Timestamp};

use crate::ffi::{
    self, FrameEvent, FrameMailbox, FramePayload, SckStillSnapshotSource, StreamHandles,
};

/// SCK 后端配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SckConfig {
    /// 采集的显示器索引：`0` 表示主显示器（`CGMainDisplayID` 匹配，
    /// 找不到时退回列表第一个），`n > 0` 取枚举列表的第 n 个。
    pub display: u32,
    /// 可选精确目标显示器 ID（`CGDirectDisplayID`；设置后优先于 `display` 索引，支持虚拟屏与多屏切换）。
    pub display_id: Option<u32>,
    /// 是否在采集画面中包含系统鼠标光标（默认 `false`，选择「使用被控端鼠标」时为 `true`）。
    pub shows_cursor: bool,
    /// 帧率上限。SCK 只在内容变化时出帧，这是上限不是承诺（C1）。
    pub fps: u32,
    /// 可选的输出分辨率覆写。
    ///
    /// - `None`（默认）：沿用 M9 逻辑分辨率下采样（`backing / scale`，向下取偶）；
    /// - `Some(res)`：按指定分辨率向下取偶作为 SCK 输出尺寸（用于与编码器目标
    ///   分辨率对齐，如 1080p60）。宽高必须均大于 0。
    pub resolution: Option<Resolution>,
    /// 可选的会话时钟原点（微秒，需来自 [`crate::host_time_us`]，与 SCK PTS 同域）。
    ///
    /// - `None`（默认）：以本流首帧 PTS 为原点（独立采集 / 单测语义）；
    /// - `Some(origin)`：所有帧的 `timestamp = pts_us.saturating_sub(origin)`，
    ///   使 `Mark::Captured` 与管线会话时钟严格同轴、零启动偏移。
    pub origin_us: Option<u64>,
}

impl Default for SckConfig {
    fn default() -> Self {
        Self {
            display: 0,
            display_id: None,
            shows_cursor: false,
            fps: 60,
            resolution: None,
            origin_us: None,
        }
    }
}

/// 单帧采集内部时序埋点（仅 `bench-metrics` 启用，生产构建完全屏蔽）。
#[cfg(feature = "bench-metrics")]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CaptureFrameTiming {
    /// SCK `CMSampleBuffer` presentation timestamp（微秒，`CMClockGetHostTimeClock` 域）。
    pub pts_us: u64,
    /// `SCStreamOutput` 回调入口采样时刻（微秒，同域）。
    pub callback_us: u64,
    /// `SckBackend::next_frame` 从邮箱取出该帧的时刻（微秒，同域）。
    pub pop_us: u64,
    /// 截至取出本帧时邮箱累计发生的「旧帧被新帧覆写丢弃」次数。
    pub mailbox_overwrites: u64,
}

#[cfg(feature = "bench-metrics")]
impl CaptureFrameTiming {
    /// SCK PTS → 回调到达交付延迟（微秒，饱和防下溢）。
    pub fn pts_to_callback_us(&self) -> u64 {
        self.callback_us.saturating_sub(self.pts_us)
    }

    /// 回调入箱 → `next_frame` 出箱滞留耗时（微秒，饱和防下溢）。
    pub fn mailbox_wait_us(&self) -> u64 {
        self.pop_us.saturating_sub(self.callback_us)
    }
}

/// 刚从 `SessionLocked`（熄屏/锁屏）退出时，WindowServer / SCShareableContent 就绪前的宽限重建重试上限
/// （配合上层 500ms 退避约 4 秒），避免解锁/唤醒瞬态失败误杀整个会话。
const MAX_POST_LOCK_GRACE_RETRIES: u8 = 8;

/// 最近一次远程用户输入事件时间戳（`CMClockGetHostTimeClock()` 微秒域），供 Sparse-120 节流零延迟旁路。
static LAST_INPUT_ACTIVITY_US: AtomicU64 = AtomicU64::new(0);

/// 记录一次远端用户输入活动（输入线程 / `InputInjector` 热路径调用，单次原子写入零锁零阻塞）。
pub(crate) fn notify_input_activity() {
    let now_us = ffi::host_time_us().max(1);
    LAST_INPUT_ACTIVITY_US.store(now_us, Ordering::Release);
}

#[inline]
fn last_input_activity_us() -> u64 {
    LAST_INPUT_ACTIVITY_US.load(Ordering::Acquire)
}

/// Sparse-120 (`60fps_clamped`) 采集节流状态机（Opt B2）：
/// - 仅当 `target_fps >= 90`、连续 `>= 90` 帧且持续 `>= 1.5s` 为 `<1.5%` 极小面积变化（如光标闪烁/状态指示灯）、
///   且 `>= 2.0s` 无远端输入活动时，将极稀疏背景指示器采集节流至平滑 `60fps`（`14_500µs` 步长，对应 120Hz 每 2 拍 1 帧，
///   保留 2.17ms 负抖动余量，避免 40fps 阶跃掉帧感，也不误伤终端滚动、代码输出或小窗口视频）；
/// - 任意输入活动、脏区 `>= 1.5%`（含 `None` 全屏/未知）均 **0ms 瞬时旁路** 并立即清空稀疏计数。
#[derive(Debug, Clone, Default)]
pub(crate) struct Sparse120Pacer {
    sparse_streak: u32,
    sparse_since_pts_us: Option<u64>,
    last_emitted_pts_us: Option<u64>,
}

impl Sparse120Pacer {
    const MIN_FPS: u32 = 90;
    const MAX_SPARSE_DIRTY_RATIO: f32 = 0.015;
    const ENGAGE_MIN_STREAK: u32 = 90;
    const ENGAGE_HOLD_US: u64 = 1_500_000;
    const INPUT_BYPASS_WINDOW_US: u64 = 2_000_000;
    /// 14.5ms 阈值严格落在 120Hz 1 拍（8.33ms）与 2 拍（16.67ms）之间并留足 2.17ms 负抖动余量，稳定锁定平滑 `60fps`。
    const THROTTLED_INTERVAL_US: u64 = 14_500;

    pub(crate) fn reset(&mut self) {
        self.sparse_streak = 0;
        self.sparse_since_pts_us = None;
        self.last_emitted_pts_us = None;
    }

    pub(crate) fn should_emit(
        &mut self,
        target_fps: u32,
        dirty_ratio: Option<f32>,
        pts_us: u64,
        now_host_us: u64,
        last_input_us: u64,
    ) -> bool {
        if target_fps < Self::MIN_FPS {
            self.reset();
            self.last_emitted_pts_us = Some(pts_us);
            return true;
        }
        let recent_input = last_input_us > 0
            && now_host_us.saturating_sub(last_input_us) < Self::INPUT_BYPASS_WINDOW_US;
        let large_or_unknown_dirty = match dirty_ratio {
            Some(r) if r.is_finite() => r >= Self::MAX_SPARSE_DIRTY_RATIO,
            _ => true,
        };
        if recent_input || large_or_unknown_dirty {
            self.sparse_streak = 0;
            self.sparse_since_pts_us = None;
            self.last_emitted_pts_us = Some(pts_us);
            return true;
        }

        if self.sparse_streak == 0 {
            self.sparse_since_pts_us = Some(pts_us);
        }
        self.sparse_streak = self.sparse_streak.saturating_add(1);
        let hold_ok = self
            .sparse_since_pts_us
            .is_some_and(|since| pts_us.saturating_sub(since) >= Self::ENGAGE_HOLD_US);
        let engaged = self.sparse_streak >= Self::ENGAGE_MIN_STREAK && hold_ok;
        if !engaged {
            self.last_emitted_pts_us = Some(pts_us);
            return true;
        }
        match self.last_emitted_pts_us {
            Some(prev) if pts_us >= prev && pts_us - prev < Self::THROTTLED_INTERVAL_US => false,
            _ => {
                self.last_emitted_pts_us = Some(pts_us);
                true
            }
        }
    }
}

/// ScreenCaptureKit 采集后端（实现 [`CaptureBackend`]）。
///
/// 用 [`SckBackend::new`] 创建；失败（无显示器、无权限等）返回
/// `Error::Capture`。
pub struct SckBackend {
    config: SckConfig,
    /// 当前流的句柄 + 最新帧优先单槽邮箱。`None` = 已失效待重建。
    live: Option<(StreamHandles, FrameMailbox)>,
    /// 缓存的显示器信息（display_info 用，避免每次枚举）。
    display: DisplaySummary,
    /// 本流首帧的 PTS（微秒），作为时间戳原点（C2）。
    origin_pts_us: Option<u64>,
    /// 采集序号（跨 rebuild 连续，会话内唯一）。
    seq: CaptureSeq,
    /// 最近一帧缓冲的元信息 `(width, height, stride, pixel_format)`，供测试核对。
    /// 真实 `PixelBufferHandle` 的所有权已随 [`CapturedFrame::resource_guard`] 交给
    /// 消费方，消费/丢弃后即刻 `CFRelease` 归还 SCK IOSurface 池，零悬垂、零占池。
    #[cfg_attr(not(test), allow(dead_code))]
    last_buffer_info: Option<(u32, u32, u32, u32)>,
    /// 最近一帧采集到的真实脏区坐标列表（已映射并裁剪至输出分辨率；
    /// 无法解析或缺失时为空，供 [`CaptureBackend::last_dirty_rects`] 上报）。
    last_dirty_rects: Vec<Rect>,
    /// 待上报的失效原因（重建前持续上报，C4/C5）。
    invalidation: Option<InvalidationReason>,
    /// 失效原因的可读描述。
    invalidation_msg: String,
    /// 从 `SessionLocked` 退出后的瞬态宽限重建已用次数（建流成功或再次熄屏/锁屏时清零）。
    post_lock_grace_retries: u8,
    /// 首帧校验是否已完成（格式 / 分辨率核对）。
    first_frame_checked: bool,
    /// 是否在 `SCContentFilter` 中排除当前进程窗口（仅 `bench-metrics` 启用）。
    #[cfg(feature = "bench-metrics")]
    exclude_current_process: bool,
    /// 最近一帧采集时序快照（仅 `bench-metrics` 启用）。
    #[cfg(feature = "bench-metrics")]
    last_frame_timing: Option<CaptureFrameTiming>,
    /// 按需静帧快照源（仅持有最新 `Arc<PixelBufferHandle>`，热路径零拷贝/零转色）。
    still_source: Arc<SckStillSnapshotSource>,
    /// Sparse-120 (`60fps_clamped`) 采集节流状态机。
    sparse_pacer: Sparse120Pacer,
    /// 跨线程无锁采集诊断计数器（供 1Hz 帧级对账日志只读采样）。
    diag_counters: Arc<rc_capture::CaptureDiagCounters>,
}

/// `display_info` 需要的显示器摘要（plain data，可跨线程）。
struct DisplaySummary {
    id: DisplayId,
    /// 实际请求 SCK 输出的分辨率（配置覆写或逻辑分辨率，M9）。
    resolution: Resolution,
    /// 物理分辨率 / 逻辑分辨率。
    scale: f32,
}

impl SckBackend {
    /// 创建并启动采集。
    ///
    /// 前置条件：屏幕录制权限已授予（用 [`crate::permission::PermissionStatus::check`]
    /// 先检查）；未授予时启动失败并返回可读错误，不会 panic。
    pub fn new(config: SckConfig) -> Result<Self> {
        Self::new_inner(config, false)
    }

    /// 基准测试专用构造：可选排除当前进程自渲染窗口，并启用采集黑盒时序埋点（仅 `bench-metrics`）。
    #[cfg(feature = "bench-metrics")]
    pub fn new_for_bench(config: SckConfig, exclude_current_process: bool) -> Result<Self> {
        Self::new_inner(config, exclude_current_process)
    }

    /// 最近一帧的采集时序埋点快照（仅 `bench-metrics`）。
    #[cfg(feature = "bench-metrics")]
    pub fn last_frame_timing(&self) -> Option<CaptureFrameTiming> {
        self.last_frame_timing
    }

    /// 截至目前邮箱累计发生的「旧帧被新帧覆写丢弃」次数（仅 `bench-metrics`）。
    #[cfg(feature = "bench-metrics")]
    pub fn mailbox_overwrites(&self) -> u64 {
        self.live
            .as_ref()
            .map_or(0, |(_, mailbox)| mailbox.overwrites())
    }

    fn new_inner(config: SckConfig, exclude_current_process: bool) -> Result<Self> {
        validate_config(&config)?;
        #[cfg(not(feature = "bench-metrics"))]
        let _ = exclude_current_process;
        let fallback_display = fallback_display_summary(&config);
        let mut backend = Self {
            config,
            live: None,
            display: fallback_display,
            origin_pts_us: None,
            seq: CaptureSeq(0),
            last_buffer_info: None,
            last_dirty_rects: Vec::new(),
            invalidation: None,
            invalidation_msg: String::new(),
            post_lock_grace_retries: 0,
            first_frame_checked: false,
            #[cfg(feature = "bench-metrics")]
            exclude_current_process,
            #[cfg(feature = "bench-metrics")]
            last_frame_timing: None,
            still_source: Arc::new(SckStillSnapshotSource::new()),
            sparse_pacer: Sparse120Pacer::default(),
            diag_counters: Arc::new(rc_capture::CaptureDiagCounters::default()),
        };
        if let Err(err) = backend.establish() {
            let asleep = ffi::is_display_asleep(backend.config.display_id);
            let locked = ffi::is_screen_locked();
            if asleep || locked {
                tracing::warn!(
                    display_asleep = asleep,
                    screen_locked = locked,
                    error = %err,
                    "SCK 冷启动建流失败且屏幕处于熄屏/锁屏状态，进入挂起待重建模式"
                );
                backend.enter_suspended_state(format!("屏幕熄屏或锁屏，采集挂起待重建: {err}"));
                return Ok(backend);
            }
            return Err(err);
        }
        Ok(backend)
    }

    /// 将后端置入「挂起待重建」态（`live: None`, `invalidation: Some(SessionLocked)`），
    /// 避免冷启动遇熄屏/锁屏时降级至假后端。
    fn enter_suspended_state(&mut self, msg: impl Into<String>) {
        self.live = None;
        self.last_buffer_info = None;
        self.last_dirty_rects.clear();
        self.still_source.clear();
        self.sparse_pacer.reset();
        self.invalidation = Some(InvalidationReason::SessionLocked);
        self.invalidation_msg = msg.into();
        self.post_lock_grace_retries = 0;
    }

    /// 枚举显示器并构建一条全新的 SCStream（`new` 与 `rebuild` 共用，M8）。
    fn establish(&mut self) -> Result<()> {
        let displays = ffi::enumerate_displays().map_err(unknown_capture_error)?;
        let snapshot = pick_display(&displays, self.config.display, self.config.display_id)
            .ok_or_else(|| {
                unknown_capture_error(format!(
                    "找不到可采集的显示器（index={}, id={:?}, 共 {} 个）",
                    self.config.display,
                    self.config.display_id,
                    displays.len()
                ))
            })?;

        // 若配置指定了输出分辨率，取偶后直接请求 SCK 按该尺寸缩放输出；
        // 否则沿用 M9：Retina 下采样到逻辑分辨率（GPU 侧完成，CPU 不过手），
        // 再保证偶数（YUV 4:2:0 / 编码器要求，参考 rc-types 的 to_even）。
        //
        // 注意：这里刻意**不**断言 target == SCDisplay 上报逻辑分辨率取偶
        //——下采样数学的正确性由单测 retina_downsample_computes_correct_target
        // 覆盖，而系统上报数据是否自洽不由我们保证，依赖它的断言放在运行
        // 路径上会在系统数据不一致时把 debug 构建打 panic。真正的防线在
        // 首帧校验：SCK 实际交付的分辨率必须等于我们请求的 target，否则报错。
        let target =
            resolve_target_resolution(self.config.resolution, snapshot.backing, snapshot.scale);

        #[cfg(feature = "bench-metrics")]
        let exclude_self = self.exclude_current_process;
        #[cfg(not(feature = "bench-metrics"))]
        let exclude_self = false;

        let (handles, mailbox) = ffi::build_stream_with_options(
            snapshot,
            target,
            self.config.fps,
            exclude_self,
            self.config.shows_cursor,
            Arc::clone(&self.diag_counters),
        )
        .map_err(unknown_capture_error)?;

        self.display = DisplaySummary {
            id: DisplayId(snapshot.display_id),
            resolution: target,
            scale: snapshot.scale,
        };
        self.live = Some((handles, mailbox));
        self.origin_pts_us = None;
        self.last_buffer_info = None;
        self.last_dirty_rects.clear();
        self.post_lock_grace_retries = 0;
        self.first_frame_checked = false;
        self.still_source.clear();
        self.sparse_pacer.reset();
        Ok(())
    }

    /// 记录失效并拆除当前流（保留原因供 `poll_invalidation` 持续上报）。
    fn invalidate(&mut self, reason: InvalidationReason, msg: impl Into<String>) -> Error {
        self.live = None;
        self.last_buffer_info = None;
        self.last_dirty_rects.clear();
        self.still_source.clear();
        self.sparse_pacer.reset();
        self.invalidation = Some(reason);
        self.invalidation_msg = msg.into();
        reason.to_capture_error(self.invalidation_msg.clone())
    }
}

impl CaptureBackend for SckBackend {
    fn next_frame(&mut self, timeout: Duration) -> Result<Option<CapturedFrame>> {
        std::thread_local! {
            // MSRV 1.75 尚不支持 `const { ... }` 内联常量语法；`Cell::new(false)` 本身已是 const 构造。
            #[allow(clippy::missing_const_for_thread_local)]
            static QOS_PROMOTED: std::cell::Cell<bool> = std::cell::Cell::new(false);
        }
        QOS_PROMOTED.with(|promoted| {
            if !promoted.get() {
                crate::promote_current_thread_qos();
                promoted.set(true);
            }
        });

        // 已失效：持续返回错误，直到上层 rebuild（C4）。
        if let Some(reason) = self.invalidation {
            return Err(reason.to_capture_error(self.invalidation_msg.clone()));
        }
        let Some((_, mailbox)) = &self.live else {
            // 不应出现（无流必有失效记录），防御性兜底。
            return Err(self.invalidation_wrap(InvalidationReason::Unknown, "流不存在且无失效记录"));
        };

        let event = mailbox.recv_timeout(timeout);
        #[cfg(feature = "bench-metrics")]
        let mailbox_overwrites = mailbox.overwrites();
        match event {
            Some(FrameEvent::Frame(payload)) => {
                #[cfg(feature = "bench-metrics")]
                let FramePayload {
                    buffer,
                    pts_us,
                    dirty_ratio,
                    dirty_rects,
                    callback_us,
                } = payload;
                #[cfg(not(feature = "bench-metrics"))]
                let FramePayload {
                    buffer,
                    pts_us,
                    dirty_ratio,
                    dirty_rects,
                } = payload;

                // C2：优先使用调用方注入的会话时钟原点（与管线同域同零点）；
                // 未注入时以本流首帧 PTS 为原点。SCK 的 PTS 单调递增。
                let origin = match self.config.origin_us {
                    Some(o) => o,
                    None => *self.origin_pts_us.get_or_insert(pts_us),
                };
                let timestamp = pts_to_timestamp(pts_us, origin);

                // 首帧校验：SCK 必须按我们的配置交付 '420v' + 请求的分辨率，
                // 否则零拷贝链路（M5/M9）建立在错误的前提上。
                if !self.first_frame_checked {
                    self.first_frame_checked = true;
                    let (w, h, _stride, format) = buffer.info();
                    if format != ffi::PIXEL_FORMAT_420V {
                        return Err(Error::InvalidFrame(format!(
                            "SCK 交付的像素格式 0x{format:08x} 不是 '420v'（0x{:08x}）",
                            ffi::PIXEL_FORMAT_420V
                        )));
                    }
                    if Resolution::new(w, h) != self.display.resolution {
                        return Err(Error::InvalidFrame(format!(
                            "SCK 交付分辨率 {w}x{h} 与请求的逻辑分辨率 {}x{} 不符",
                            self.display.resolution.width, self.display.resolution.height
                        )));
                    }
                    let _ = self.sparse_pacer.should_emit(
                        self.config.fps,
                        dirty_ratio,
                        pts_us,
                        ffi::host_time_us(),
                        last_input_activity_us(),
                    );
                }
                // 保持 120Hz 原生采集节拍，不再在小脏区时主动 60fps 节流丢帧（静止画面仍由 SCK 零回调保障零编码）。

                // 将 PixelBufferHandle 装入 CapturedFrame::resource_guard：
                // 帧在跨线程编码期间始终保活，Drop 时立即 CFRelease 归还 SCK 池。
                let next_seq = self.seq.0.checked_add(1).ok_or_else(|| {
                    InvalidationReason::Unknown
                        .to_capture_error("采集序号耗尽 u64，无法继续保证单调".to_string())
                })?;
                self.last_buffer_info = Some(buffer.info());
                let texture = FrameTexture::CVPixelBuffer(buffer.as_opaque_ptr());
                let buffer_arc = Arc::new(buffer);
                self.still_source.update(Arc::clone(&buffer_arc));
                self.seq = CaptureSeq(next_seq);
                self.diag_counters
                    .delivered_frames
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                #[cfg(feature = "bench-metrics")]
                {
                    let pop_us = ffi::host_time_us();
                    self.last_frame_timing = Some(CaptureFrameTiming {
                        pts_us,
                        callback_us,
                        pop_us,
                        mailbox_overwrites,
                    });
                }
                // 将 SCStreamFrameInfoDirtyRects 面积占比映射为等面积 Rect 供编码器内容自适应码控消费；
                // 明确零变动（ratio <= 0.0）映射为 Some(Rect::new(0, 0, 0, 0)) 与「未知/全屏」（None）严格区分。
                // SCK 不会重复交同一帧：is_repeat 恒 false。
                let dirty =
                    dirty_ratio.and_then(|r| dirty_ratio_to_rect(r, self.display.resolution));
                // 同步缓存映射并裁剪后的真实脏区坐标列表供 CaptureBackend::last_dirty_rects 上报（复用 Vec 容量避免每帧堆分配）。
                self.last_dirty_rects.clear();
                if let Some(buf) = dirty_rects {
                    self.last_dirty_rects.extend_from_slice(buf.as_slice());
                }
                Ok(Some(CapturedFrame {
                    texture,
                    timestamp,
                    dirty,
                    seq: self.seq,
                    is_repeat: false,
                    resource_guard: Some(buffer_arc),
                }))
            }
            Some(FrameEvent::Suspended) => Err(self.invalidation_wrap(
                InvalidationReason::SessionLocked,
                "SCStream 挂起（锁屏 / 会话切换），解锁后请 rebuild",
            )),
            Some(FrameEvent::Stopped { message }) => {
                let reason = classify_stop_reason(
                    ffi::is_display_asleep(self.config.display_id),
                    ffi::is_screen_locked(),
                );
                Err(self.invalidation_wrap(reason, format!("SCStream 已停止: {message}")))
            }
            None => {
                // C1：超时即无变化，返回 None 而不是错误 / 重复帧。
                Ok(None)
            }
        }
    }

    fn poll_invalidation(&mut self) -> Option<InvalidationReason> {
        self.invalidation
    }

    fn rebuild(&mut self) -> Result<()> {
        // C5 幂等 + M8：SCStream 停止后不可复用 —— 直接丢弃旧流
        // （StreamHandles::drop 会显式 stop），然后构建全新实例。
        // 连续调用只是多建几条新流，无叠加副作用。
        // 注意：不在采集线程同步调用 `wake_display_if_asleep`（亮屏唤醒与冷却退避由上层
        // `host_bridge` 统一编排），避免锁屏期间反复唤醒或在停机 `join` 时卡顿。
        let was_session_locked =
            matches!(self.invalidation, Some(InvalidationReason::SessionLocked));
        self.live = None;
        self.invalidation = None;
        self.invalidation_msg.clear();
        self.last_buffer_info = None;
        self.last_dirty_rects.clear();
        self.still_source.clear();
        self.sparse_pacer.reset();

        if let Err(err) = self.establish() {
            let asleep = ffi::is_display_asleep(self.config.display_id);
            let locked = ffi::is_screen_locked();
            let has_access = if was_session_locked && !asleep && !locked {
                ffi::preflight_screen_capture_access()
            } else {
                false
            };
            return Err(self.handle_rebuild_failure(
                err,
                was_session_locked,
                asleep,
                locked,
                has_access,
            ));
        }
        self.post_lock_grace_retries = 0;
        Ok(())
    }

    fn display_info(&self) -> DisplayInfo {
        DisplayInfo {
            id: self.display.id,
            resolution: self.display.resolution,
            scale: self.display.scale,
            // SDR 路径：SCK 的 SCCaptureDynamicRange 默认 SDR。HDR 切换
            // （HdrToggled）在启用 HDR 采集的后续卡里处理。
            hdr: false,
        }
    }

    fn last_dirty_rects(&self) -> &[Rect] {
        &self.last_dirty_rects
    }

    fn still_snapshot_source(&self) -> Option<Arc<dyn StillSnapshotSource>> {
        Some(Arc::clone(&self.still_source) as Arc<dyn StillSnapshotSource>)
    }

    fn is_realtime_source(&self) -> bool {
        true
    }

    fn diag_counters(&self) -> Option<Arc<rc_capture::CaptureDiagCounters>> {
        Some(Arc::clone(&self.diag_counters))
    }

    fn backend_name(&self) -> &'static str {
        "SCK"
    }
}

impl SckBackend {
    /// [`invalidate`](SckBackend::invalidate) 的内部变体：返回错误而不是只记录。
    fn invalidation_wrap(&mut self, reason: InvalidationReason, msg: impl Into<String>) -> Error {
        self.invalidate(reason, msg)
    }

    /// 处理 `rebuild()` 中的 `establish()` 失败（维持 `live.is_none() => invalidation.is_some()` 不变量）。
    ///
    /// - 仍处于熄屏/锁屏：清零宽限计数并返回可恢复 `SessionLocked`；
    /// - 刚从 `SessionLocked` 恢复且仍有 TCC 屏幕录制权限、宽限未超 `MAX_POST_LOCK_GRACE_RETRIES`：
    ///   递增宽限计数并返回可恢复 `SessionLocked`，等待 WindowServer 完成唤醒/解锁过渡；
    /// - 其余情况（权限撤销、宽限耗尽或非锁屏路径失败）：写入 `InvalidationReason::Unknown` 并返回致命错误。
    fn handle_rebuild_failure(
        &mut self,
        err: Error,
        was_session_locked: bool,
        display_asleep: bool,
        screen_locked: bool,
        has_screen_capture_access: bool,
    ) -> Error {
        if display_asleep || screen_locked {
            self.post_lock_grace_retries = 0;
            let msg = format!("屏幕熄屏或锁屏，重建推迟: {err}");
            return self.invalidate(InvalidationReason::SessionLocked, msg);
        }
        if was_session_locked
            && self.post_lock_grace_retries < MAX_POST_LOCK_GRACE_RETRIES
            && has_screen_capture_access
        {
            self.post_lock_grace_retries = self.post_lock_grace_retries.saturating_add(1);
            let retry_no = self.post_lock_grace_retries;
            tracing::warn!(
                retry = retry_no,
                max_retries = MAX_POST_LOCK_GRACE_RETRIES,
                error = %err,
                "SCK 解锁/唤醒过渡期重建暂未就绪，按可恢复 SessionLocked 宽限重试"
            );
            let msg = format!(
                "屏幕刚唤醒/解锁，SCK 过渡期宽限重试 ({retry_no}/{MAX_POST_LOCK_GRACE_RETRIES}): {err}"
            );
            return self.invalidate(InvalidationReason::SessionLocked, msg);
        }
        self.post_lock_grace_retries = 0;
        self.invalidate(InvalidationReason::Unknown, err.to_string())
    }
}

/// 校验 [`SckConfig`] 参数合法性（在建流之前执行）。
fn validate_config(config: &SckConfig) -> Result<()> {
    if config.fps == 0 {
        return Err(Error::InvalidConfig("fps 必须大于 0".to_string()));
    }
    if let Some(res) = config.resolution {
        if res.width == 0 || res.height == 0 {
            return Err(Error::InvalidConfig(format!(
                "resolution 宽高必须均大于 0，实际 {}x{}",
                res.width, res.height
            )));
        }
    }
    Ok(())
}

/// 将脏区面积占比（`0.0..=1.0`）换算为等面积 `Rect`（裁剪在输出分辨率内）。
///
/// - 占比非有限值、分辨率无效或接近全屏（`>= 0.995`）时返回 `None`（按未知/全帧变化处理）；
/// - 占比 `<= 0.0`（SCK 显式上报零变动脏区）返回 `Some(Rect::new(0, 0, 0, 0))`，
///   与「未知/全屏」（`None`）严格区分，杜绝零变动帧触发 100% 满载码率尖峰；
/// - 极小正占比至少返回 `1×1`。
pub(crate) fn dirty_ratio_to_rect(ratio: f32, res: Resolution) -> Option<Rect> {
    if !ratio.is_finite() || ratio >= 0.995 || res.width == 0 || res.height == 0 {
        return None;
    }
    if ratio <= 0.0 {
        return Some(Rect::new(0, 0, 0, 0));
    }
    let scale = f64::from(ratio.clamp(0.0, 1.0)).sqrt();
    let w = ((f64::from(res.width) * scale).round() as u32).clamp(1, res.width);
    let target_area = f64::from(res.width) * f64::from(res.height) * f64::from(ratio);
    let h = ((target_area / f64::from(w)).round() as u32).clamp(1, res.height);
    Some(Rect::new(0, 0, w, h))
}

/// 决定 SCK 实际请求的输出分辨率：显式配置优先（向下取偶），否则按 M9 逻辑分辨率下采样。
pub(crate) fn resolve_target_resolution(
    configured: Option<Resolution>,
    backing: Resolution,
    scale: f32,
) -> Resolution {
    match configured {
        Some(res) => res.to_even(),
        None => downsample_target(backing, scale),
    }
}

/// 把建流期的未知失败映射为致命采集错误（原因不明时不盲目重试）。
fn unknown_capture_error(msg: impl Into<String>) -> Error {
    InvalidationReason::Unknown.to_capture_error(msg)
}

/// 根据屏幕熄屏/锁屏状态将 `SCStream` 停止回调分类为 `SessionLocked`（可恢复）或 `AccessLost`。
pub(crate) fn classify_stop_reason(
    display_asleep: bool,
    screen_locked: bool,
) -> InvalidationReason {
    if screen_locked || display_asleep {
        InvalidationReason::SessionLocked
    } else {
        InvalidationReason::AccessLost
    }
}

/// 构造冷启动挂起态下的兜底显示器摘要（纯逻辑可单测），保证 `display_info()` 始终返回有效非零偶分辨率。
fn fallback_display_summary_with(
    config: &SckConfig,
    logical_res: Option<Resolution>,
    backing_res: Option<Resolution>,
) -> DisplaySummary {
    let resolution = config
        .resolution
        .map(|r| r.to_even())
        .filter(|r| r.width >= 2 && r.height >= 2)
        .or_else(|| logical_res.filter(|r| r.width >= 2 && r.height >= 2))
        .unwrap_or_else(|| Resolution::new(1920, 1080));
    let scale = backing_res
        .and_then(|backing| {
            if resolution.width > 0 && backing.width >= resolution.width {
                Some(backing.width as f32 / resolution.width as f32)
            } else {
                None
            }
        })
        .filter(|s| s.is_finite() && *s >= 1.0)
        .unwrap_or(1.0);
    DisplaySummary {
        id: DisplayId(config.display_id.unwrap_or(config.display)),
        resolution,
        scale,
    }
}

/// 结合系统主屏边界查询构造冷启动挂起态兜底显示器摘要。
fn fallback_display_summary(config: &SckConfig) -> DisplaySummary {
    fallback_display_summary_with(
        config,
        ffi::main_display_logical_resolution(),
        ffi::main_display_backing_resolution(),
    )
}

/// 按配置在显示器 ID 列表中挑选目标索引：
/// - 指定 `display_id` 时严格精确匹配（未找到返回 `None`，绝不静默回退主屏）；
/// - 否则 `index == 0` 优先匹配 `main_id`（不存在时取 `0`），其余取 `index`。
fn pick_display_index(
    display_ids: &[u32],
    index: u32,
    display_id: Option<u32>,
    main_id: u32,
) -> Option<usize> {
    if display_ids.is_empty() {
        return None;
    }
    if let Some(target_id) = display_id {
        return display_ids.iter().position(|&id| id == target_id);
    }
    if index == 0 {
        display_ids.iter().position(|&id| id == main_id).or(Some(0))
    } else {
        (index as usize)
            .lt(&display_ids.len())
            .then_some(index as usize)
    }
}

/// 按配置挑选显示器：若指定 `display_id` 则严格精确匹配（未找到返回 `None`，绝不静默回退主屏）；
/// 否则 `index == 0` 匹配主显示器，其余取第 `index` 个。
fn pick_display(
    displays: &[ffi::DisplaySnapshot],
    index: u32,
    display_id: Option<u32>,
) -> Option<&ffi::DisplaySnapshot> {
    let ids: Vec<u32> = displays.iter().map(|d| d.display_id).collect();
    let idx = pick_display_index(&ids, index, display_id, ffi::main_display_id())?;
    displays.get(idx)
}

/// M9：计算 SCK 输出分辨率 —— 物理分辨率按 scale 下采样到逻辑分辨率，
/// 再向下取整到偶数。
///
/// - Retina 2x：`3840x2160 @2.0 → 1920x1080`；
/// - 非 Retina（scale = 1）：原样；
/// - 病态 scale（0 / NaN / Inf）：按 1.0 处理，绝不出 0 尺寸。
pub(crate) fn downsample_target(backing: Resolution, scale: f32) -> Resolution {
    let scale = if scale.is_finite() && scale >= 1.0 {
        scale
    } else {
        1.0
    };
    let width = ((backing.width as f32) / scale).round();
    let height = ((backing.height as f32) / scale).round();
    Resolution::new(width as u32, height as u32).to_even()
}

/// C2：PTS（微秒）→ 相对会话原点的模 `2^32` 连续回绕时间戳。
///
/// - 原点取本流首帧 PTS（或由会话层注入的同源时钟原点），首帧时间戳为 0；
/// - 超过 `u32::MAX` 微秒（约 71.58 分钟）后按模 `2^32` 连续回绕，配合双端 `supports_clock_wrap`
///   能力协商避免 71.58 分钟后饱和卡死在 `u32::MAX`。
pub(crate) fn pts_to_timestamp(pts_us: u64, origin_us: u64) -> Timestamp {
    Timestamp(pts_us.saturating_sub(origin_us) as u32)
}

#[cfg(test)]
mod tests;
