//! `VTCompressionSession` 构造、属性配置、码率调节与 VFR PTS 调度辅助。

use std::any::Any;
use std::collections::{HashMap, VecDeque};
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use objc2_core_foundation::{
    kCFTypeArrayCallBacks, CFArray, CFBoolean, CFDictionary, CFNumber, CFRetained, CFString,
};
use objc2_core_media::{CMTime, CMTimeFlags};
use objc2_core_video::{
    kCVImageBufferColorPrimaries_ITU_R_709_2, kCVImageBufferTransferFunction_ITU_R_709_2,
    kCVImageBufferYCbCrMatrix_ITU_R_709_2,
};

use super::raw::{
    self, check_status, force_keyframe_dictionary, vt_output_callback, CallbackState, OSStatus,
    Shared, SharedState, VtKey, K_CM_VIDEO_CODEC_TYPE_H264, K_CM_VIDEO_CODEC_TYPE_HEVC,
    K_VT_PROPERTY_NOT_SUPPORTED_ERR,
};
use super::{CompressionSession, EncodeError, EncodedOutput, InFlightMeta};

/// 异步流水线已提交给 VideoToolbox 的在途帧看门狗超时下限（500 ms）。
///
/// 帧一旦通过 `VTCompressionSessionEncodeFrame` 进入硬件编码器，硬件便无法中途取消，
/// 且会立即把该帧写入内部参考帧池（DPB）：
/// - 端到端低延迟与排队上限由上游 `Scheduler` 在**编码前**通过 `max_in_flight`（R1）与
///   `target_latency_us`（R2）控制（编码前丢帧零参考链损伤）；
/// - 编码后若拿短促的延迟预算（如 22ms / 45ms）提前淘汰迟到回调，不仅省不下硬件工作，
///   还会直接斩断参考帧链（已在途的后续 P 帧仍引用该帧 → 对端反复 `Missing Reference`），
///   并因提前释放槽位向硬件超额灌帧造成正反馈雪崩；
/// - 因此对已进入硬件的在途帧只保留防硬件/XPC 挂死的看门狗上限（`max(budget_us, 500ms)`），
///   同时满足 E5（绝不无限阻塞）。
pub(crate) const PIPELINED_IN_FLIGHT_WATCHDOG: Duration = Duration::from_millis(500);

/// 计算异步流水线已提交帧的看门狗截止时刻（绝不低于 [`PIPELINED_IN_FLIGHT_WATCHDOG`]）。
pub(crate) fn pipelined_in_flight_deadline(started: Instant, budget_us: u32) -> Instant {
    let wait = Duration::from_micros(u64::from(budget_us)).max(PIPELINED_IN_FLIGHT_WATCHDOG);
    started
        .checked_add(wait)
        .unwrap_or_else(|| started + Duration::from_secs(1))
}

/// 按帧率计算异步流水线编码在途帧上限（与 `HostPipeline` 对齐）：
/// - `< 120fps`（含 60/90fps）：严格 2 帧（铁律 1，避免低中帧率在途排队拉高端到端延迟）；
/// - `120..=240fps`：3 帧（避免 120/144fps 高分流被双槽利特尔法则限速，并与 `HostPipeline` 保持一致）；
/// - `> 240fps`：4 帧（240/380fps 高刷极限吞吐）。
pub(crate) const fn pipelined_in_flight_limit(fps: u32) -> usize {
    if fps > 240 {
        4
    } else if fps >= 120 {
        3
    } else {
        2
    }
}

/// 异步流水线在途追踪器：统一管理活跃在途帧、超时孤儿守卫与参考链恢复屏障。
pub(super) struct PipelinedTracker {
    max_in_flight: usize,
    pub(super) in_flight: VecDeque<InFlightMeta>,
    /// 已触发看门狗超时、但 VT 硬件回调尚未归还的孤儿帧守卫：
    /// 1. 在迟到回调真正到达（或会话销毁）前持续保活底层像素缓冲守卫；
    /// 2. 计入硬件真实在途占位，防止超时后继续向阻塞的硬件队列超额灌帧。
    pub(super) orphaned: VecDeque<(usize, Option<Arc<dyn Any + Send + Sync>>)>,
    /// 参考链恢复屏障：发生看门狗超时丢弃在途帧输出时置 `true`，直到下一张真正产出的
    /// 关键帧（IDR）放行前，所有已带毒的旧在途 P 帧均在编码侧直接拦截，绝不发往对端解码器。
    pub(super) discard_until_keyframe: bool,
}

impl PipelinedTracker {
    pub(super) fn new(max_in_flight: usize) -> Self {
        Self {
            max_in_flight,
            in_flight: VecDeque::with_capacity(max_in_flight),
            orphaned: VecDeque::new(),
            discard_until_keyframe: false,
        }
    }

    pub(super) fn max_in_flight(&self) -> usize {
        self.max_in_flight
    }

    /// 对外可见的活跃在途帧数（尚未被 `recv_encoded` 收割的帧数）。
    pub(super) fn active_len(&self) -> usize {
        self.in_flight.len()
    }

    pub(super) fn is_active_empty(&self) -> bool {
        self.in_flight.is_empty()
    }

    pub(super) fn has_orphaned(&self) -> bool {
        !self.orphaned.is_empty()
    }

    /// 硬件真实在途占位（活跃 + 尚未回调归还的孤儿帧）未达上限时才允许继续提交。
    pub(super) fn can_submit(&self) -> bool {
        self.in_flight.len() + self.orphaned.len() < self.max_in_flight
    }

    /// 全部在途槽位均已沦为未归还孤儿帧（无活跃帧、且孤儿占满 `max_in_flight`），
    /// 表明底层 VideoToolbox 会话可能永久停滞，需安全 Invalidate 并重建会话释放资源。
    pub(super) fn all_slots_orphaned(&self) -> bool {
        self.in_flight.is_empty() && self.orphaned.len() >= self.max_in_flight
    }

    pub(super) fn push(&mut self, meta: InFlightMeta) {
        self.in_flight.push_back(meta);
    }

    pub(super) fn front_submit_id(&self) -> Option<usize> {
        self.in_flight.front().map(|m| m.submit_id)
    }

    pub(super) fn take_front(&mut self) -> Option<InFlightMeta> {
        self.in_flight.pop_front()
    }

    pub(super) fn front_deadline(&self) -> Option<Instant> {
        self.in_flight.front().map(|m| m.deadline)
    }

    /// 回收已到达迟到回调的孤儿帧守卫；返回 `true` 表示命中并移除。
    pub(super) fn reap_orphan(&mut self, submit_id: usize) -> bool {
        if let Some(idx) = self.orphaned.iter().position(|(id, _)| *id == submit_id) {
            self.orphaned.remove(idx);
            true
        } else {
            false
        }
    }

    /// 队首帧超过看门狗截止时刻时弹出：转移像素缓冲守卫至 `orphaned` 保活并拉起参考链恢复屏障。
    pub(super) fn pop_expired_front(&mut self, now: Instant) -> Option<InFlightMeta> {
        let mut meta = pop_expired_in_flight_front(&mut self.in_flight, now)?;
        let guard = meta._resource_guard.take();
        self.orphaned.push_back((meta.submit_id, guard));
        self.discard_until_keyframe = true;
        Some(meta)
    }

    /// 弹出全部尚未收割的在途 token（用于动态窗口分辨率切换重建会话时向管线归还旧在途槽位）。
    ///
    /// 对应 `CVPixelBuffer` 守卫移入 `orphaned` 保活，直至旧 `CompressionSession::drop` 完成 `Invalidate`。
    pub(super) fn drain_remaining_tokens(&mut self) -> Vec<u64> {
        let mut tokens = Vec::with_capacity(self.in_flight.len());
        while let Some(mut meta) = self.in_flight.pop_front() {
            let guard = meta._resource_guard.take();
            self.orphaned.push_back((meta.submit_id, guard));
            tokens.push(meta.token);
        }
        tokens
    }

    /// 输出参考链闸门：屏障开启时仅放行关键帧（并解除屏障），拦截一切带毒 P 帧。
    pub(super) fn gate_output(
        &mut self,
        output: EncodedOutput,
    ) -> Result<EncodedOutput, EncodeError> {
        if output.keyframe {
            self.discard_until_keyframe = false;
            Ok(output)
        } else if self.discard_until_keyframe {
            Err(EncodeError::ReferenceBroken)
        } else {
            Ok(output)
        }
    }
}

/// 若在途队首帧已超过看门狗截止时间，则将其原子弹出交由上层记超时并补发 IDR。
pub(super) fn pop_expired_in_flight_front(
    in_flight: &mut VecDeque<InFlightMeta>,
    now: Instant,
) -> Option<InFlightMeta> {
    if in_flight.front().is_some_and(|m| now >= m.deadline) {
        in_flight.pop_front()
    } else {
        None
    }
}

/// VideoToolbox 关键帧间隔属性对。
///
/// 由 [`vt_keyframe_interval_params`] 从配置层的 `gop_len` 纯函数映射得到。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct VtKeyframeInterval {
    /// `kVTCompressionPropertyKey_MaxKeyFrameInterval`（帧数上限，恒 > 0）。
    pub max_interval_frames: i32,
    /// `kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration`（秒；`0.0` = 无时长上限）。
    pub max_interval_duration_secs: f64,
}

/// 将配置层的 `gop_len` 映射为 VideoToolbox 关键帧间隔属性。
///
/// - `gop_len == 0` 表示调用方要求无限 GOP / 仅按需 IDR。在 `VTCompressionProperties.h`
///   中，`MaxKeyFrameInterval = 0` 的语义是「由编码器自决关键帧位置」（Apple Silicon
///   真机实测每 30 帧自动插 1 个 IDR），因此必须映射为 `i32::MAX`（60fps 下约 414 天）；
/// - `gop_len > 0` 按帧数直接映射，超过 `i32::MAX` 时饱和钳制到 `i32::MAX`（避免 `as i32`
///   溢出回绕为负数）；
/// - `MaxKeyFrameIntervalDuration` 统一为 `0.0`（Apple 文档定义 `0` 为无时长上限，避免
///   时间间隔抢先触发自动 IDR）。
pub(crate) fn vt_keyframe_interval_params(gop_len: u32) -> VtKeyframeInterval {
    let max_interval_frames = if gop_len == 0 {
        i32::MAX
    } else {
        gop_len.min(i32::MAX as u32) as i32
    };
    VtKeyframeInterval {
        max_interval_frames,
        max_interval_duration_secs: 0.0,
    }
}

/// 构造参数（lib.rs 从 EncoderConfig 映射而来）。
pub(crate) struct SessionParams {
    pub codec: rc_encode::Codec,
    pub width: u32,
    pub height: u32,
    pub bitrate_bps: u32,
    pub fps: u32,
    /// 0 = 无限 GOP（不自动插关键帧，按需 IDR）。
    pub gop_len: u32,
    /// 预设微调：由 `speed_over_quality_for` 按编解码器与 [`rc_encode::Preset`] 映射得到。
    pub speed_over_quality: bool,
    /// 是否为单应用窗口流（仅影响像素密度感知 `MinAllowedFrameQP`，不动 `ExpectedFrameRate` / LLRC）。
    pub is_window_stream: bool,
    /// 是否强制要求硬件编码器（默认 `true`；仅 H.264 末位软件兼容兜底传 `false`）。
    pub require_hardware: bool,
}

/// 启用 VideoToolbox `EnableLowLatencyRateControl` 的像素上限（2.6M 像素）。
///
/// 覆盖 `1920×1080`（`2.07M px`）与 `1920×1200`（`2.30M px`）；超过 `2.6M px` 的
/// HiDPI / QHD / 3K / 4K 流（如 `2560×1440`、`3024×1964`、`3456×2234`、`3840×2160`）
/// 自动关闭 LLRC 限速（仍保持 `RealTime = true` / `AllowFrameReordering = false` / `MaxFrameDelayCount = 0`）。
pub(crate) const LLRC_MAX_PIXELS: u64 = 2_600_000;

/// 判断是否启用 VT 低延迟码控（LLRC）：仅当 `fps < 90` 且像素数 `<= LLRC_MAX_PIXELS` 时开启。
///
/// 真机实测：
/// - M1 Pro `1512x982@120` 30s loopback：LLRC 开启时 ~3s 后降速至 ~84fps（encode 19.3ms），
///   关闭后稳态 118fps（encode 12.8ms）；
/// - `3024×1964@60` HEVC：LLRC 开启时 `Sync P50=20.58ms (49.1fps)` / `Pipe2 P50=36.09ms (54.7fps)`
///   跑不满 60fps，关闭后 `Sync P50=12.55ms` / `Pipe2 P50=17.07ms (113.9fps)`；
/// - 1080p@60（`2.07M px`）维持开启不变（`9.41ms / 111.5fps`）。
///
/// `RealTime`(M6) 等低延迟红线属性在所有分支均保持开启。
pub(crate) fn use_low_latency_rate_control(width: u32, height: u32, fps: u32) -> bool {
    fps < 90 && u64::from(width).saturating_mul(u64::from(height)) <= LLRC_MAX_PIXELS
}

/// VideoToolbox 感知质量提示默认值（Optional / best-effort，范围 `0.0..=1.0`）。
const DEFAULT_VT_QUALITY: f64 = 0.70;

/// 5 档 `MinAllowedFrameQP` 感知底线阈值（对应 4M / 8M / 14M / 30M / 60M+ 档位），
/// 防止 VideoToolbox ABR 在不同带宽档位下将码率挥霍在人眼不可分辨的极低 QP 噪声上，同时保留超高档近无损余量。
pub(crate) const QP_TIER_4M_MAX_BPS: u32 = 5_000_000;
pub(crate) const QP_TIER_8M_MAX_BPS: u32 = 10_000_000;
pub(crate) const QP_TIER_14M_MAX_BPS: u32 = 24_000_000;
pub(crate) const QP_TIER_30M_MAX_BPS: u32 = 40_000_000;
pub(crate) const QP_TIER_4M: i32 = 30;
pub(crate) const QP_TIER_8M: i32 = 27;
pub(crate) const QP_TIER_14M: i32 = 24;
pub(crate) const QP_TIER_30M: i32 = 21;
pub(crate) const QP_TIER_ULTRA: i32 = 16;
/// `kVTQPModulationLevel_Disable`（VideoToolbox `VTCompressionProperties.h`，macOS 15.0+）。
pub(crate) const VT_QP_MODULATION_LEVEL_DISABLE: i32 = 0;

/// 全屏参考像素数（约 3K 级别 `~5.5M px`），用于窗口流单位像素等效码率归一化。
pub(crate) const REF_FULLSCREEN_PIXELS: u64 = 5_500_000;

/// 按码率上限选择 5 档 VideoToolbox `MinAllowedFrameQP` 感知底线：
/// - `<= 5M` (4M): `30`
/// - `<= 10M` (8M): `27`
/// - `<= 24M` (14M / auto): `24`
/// - `<= 40M` (30M): `21`
/// - `> 40M` (60M / 100M / 150M): `16`
pub(crate) const fn min_allowed_frame_qp_for_ceiling(ceiling_bps: u32) -> i32 {
    if ceiling_bps <= QP_TIER_4M_MAX_BPS {
        QP_TIER_4M
    } else if ceiling_bps <= QP_TIER_8M_MAX_BPS {
        QP_TIER_8M
    } else if ceiling_bps <= QP_TIER_14M_MAX_BPS {
        QP_TIER_14M
    } else if ceiling_bps <= QP_TIER_30M_MAX_BPS {
        QP_TIER_30M
    } else {
        QP_TIER_ULTRA
    }
}

/// 按流形态与分辨率计算 `MinAllowedFrameQP` 感知底线：
/// - `is_window_stream == false`（全屏路径）：100% 沿用 [`min_allowed_frame_qp_for_ceiling`]，零行为变化；
/// - `is_window_stream == true`（单窗路径）：采用先乘后除纯整数有理数归一化至 [`REF_FULLSCREEN_PIXELS`]
///   （上限 `4× ceiling_bps`，下限 `1× ceiling_bps`），使小/中单应用窗口在单位像素高码率密度下自然解锁
///   更低 QP（最低 16）提升文本锐利度，同时在弱网低码率下仍保持码率受控（且始终受 `AverageBitRate` / `DataRateLimits` 封顶）。
pub(crate) const fn min_allowed_frame_qp_for_stream(
    ceiling_bps: u32,
    width: u32,
    height: u32,
    is_window_stream: bool,
) -> i32 {
    if !is_window_stream {
        return min_allowed_frame_qp_for_ceiling(ceiling_bps);
    }
    let w = if width == 0 { 1u64 } else { width as u64 };
    let h = if height == 0 { 1u64 } else { height as u64 };
    let frame_pixels = w.saturating_mul(h);
    let base = ceiling_bps as u64;
    let max_eq = base.saturating_mul(4);
    let scaled = match base
        .saturating_mul(REF_FULLSCREEN_PIXELS)
        .checked_div(frame_pixels)
    {
        Some(v) => v,
        None => base,
    };
    let clamped = if scaled < base {
        base
    } else if scaled > max_eq {
        max_eq
    } else {
        scaled
    };
    let eq_bps = if clamped > u32::MAX as u64 {
        u32::MAX
    } else {
        clamped as u32
    };
    min_allowed_frame_qp_for_ceiling(eq_bps)
}

/// 真实 VFR PTS 微秒时间基准（`1_000_000` ticks/sec）。
pub(crate) const PTS_TIMESCALE_US: i32 = 1_000_000;
/// 相邻帧最小 PTS 步进（1ms），确保严格单调递增、绝不向 VT 提交重复 PTS。
pub(crate) const MIN_PTS_DT_US: u64 = 1_000;
/// LLRC 开启时的最大单步 PTS 间隔（500ms），完整反映稀疏 VFR 节拍且经 M1 Pro 实测无降频开销。
pub(crate) const MAX_PTS_DT_LLRC_US: u64 = 500_000;
/// LLRC 关闭（>=90fps 或 >2.6M px）时的单步 PTS 间隔策略说明：
/// Apple M1 Pro 真机实测表明，`LLRC=off` 下 Apple AVE 硬件编码器直接以 `PTS(n)-PTS(n-1)` 作为 DVFS 降频信号：
/// - `dt = 8_333us` (120fps 标称周期): `Enc P50 = 5.16–7.10ms`，`2774×1802@120` 0 丢帧；
/// - `dt = 16_667–33_333us`: 触发一级降频（`Enc +3ms`），导致 `2774×1802@120` `P95` 从 `14.3ms` 跌至 `21.9ms` 触发超时丢帧；
/// - `dt >= 66_667us`: 触发深度降频（`Enc = 24.3ms`）并伴随 `80KB` 帧体积尖峰。
///
/// 因此 `LLRC=off` 分支将单步 PTS 上限钳制在标称帧周期 `1_000_000 / fps`（不低于 `MIN_PTS_DT_US`），
/// 保持微秒域严格单调且绝不触发 Apple AVE DVFS 降频，同时依靠 VT 原生 VBR + 温和内容自适应码控将轻载维持在 `0.7–1.0 Mbps`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MonotonicVfrPts {
    last_frame_ts_us: Option<u32>,
    last_pts_us: i64,
    nominal_dt_us: u64,
    max_dt_us: u64,
}

impl MonotonicVfrPts {
    /// 按目标帧率与 LLRC 开关初始化 PTS 跟踪器。
    pub(crate) fn new(fps: u32, low_latency_rc: bool) -> Self {
        let nominal_dt_us =
            (1_000_000u64 / u64::from(fps.max(1))).clamp(MIN_PTS_DT_US, MAX_PTS_DT_LLRC_US);
        let max_dt_us = if low_latency_rc {
            MAX_PTS_DT_LLRC_US
        } else {
            nominal_dt_us
        };
        Self {
            last_frame_ts_us: None,
            last_pts_us: 0,
            nominal_dt_us,
            max_dt_us,
        }
    }

    /// 预计算下一帧 `CMTime` 与提交后状态（调用方仅在 `VTCompressionSessionEncodeFrame` 返回 0 后落盘）。
    pub(crate) fn peek(&self, frame_ts_us: u32) -> Result<(CMTime, Self), String> {
        let next_pts_us = match self.last_frame_ts_us {
            None => 0i64,
            Some(prev) => {
                let raw_dt = frame_ts_us.wrapping_sub(prev);
                let dt_us = if raw_dt == 0 {
                    self.nominal_dt_us
                } else if raw_dt > 0x8000_0000 {
                    MIN_PTS_DT_US
                } else {
                    u64::from(raw_dt).clamp(MIN_PTS_DT_US, self.max_dt_us)
                };
                self.last_pts_us
                    .checked_add(dt_us as i64)
                    .ok_or_else(|| "会话 PTS 微秒溢出 i64，无法继续保证 PTS 单调".to_string())?
            }
        };
        let cm_time = CMTime {
            epoch: 0,
            flags: CMTimeFlags::Valid,
            value: next_pts_us,
            timescale: PTS_TIMESCALE_US,
        };
        let next_state = Self {
            last_frame_ts_us: Some(frame_ts_us),
            last_pts_us: next_pts_us,
            nominal_dt_us: self.nominal_dt_us,
            max_dt_us: self.max_dt_us,
        };
        Ok((cm_time, next_state))
    }
}

/// Apple Silicon VideoToolbox (`LLRC=false`) 高时钟启动窗帧率提示阶梯。
///
/// 真机实测（M1 Pro / macOS 27.2，3K `2816×1824` HEVC & H.264）：
/// Apple AVE 硬件编码器会在前 `3 × ExpectedFrameRate` 帧保持高时钟档位（单帧 `7.5–7.8 ms`），
/// 跨过 `3 × ExpectedFrameRate` 后强制降频（60fps 跳变至 `21–36 ms`、120fps 跳变至 `13–14 ms`），
/// 且码率控制由每帧真实 `PTS` 差值驱动，抬高 `ExpectedFrameRate` 不失真稳态码率（`13.2/14.0M`、
/// `5.7/6.0M` 完全精准）且能避免首帧 488K 瞬时突发。
///
/// 仅在 `!low_latency_rc` 分支按阶梯择优写入（`99_999` 覆盖约 299,997 帧 = 120fps 连续 41.6 分钟），
/// 若旧系统/芯片拒绝则逐级回退至真实 `params.fps`；`LLRC=true`（1080p60 及以下）维持 `params.fps` 不变。
pub(crate) const VT_AVE_BOOST_EXPECTED_FPS_LADDER: &[i32] = &[99_999, 50_000, 10_000, 1_000];

/// 提前触发高时钟会话无感刷新的安全帧余量（在 `3 × applied_expected_fps` 降频悬崖前预留 2,000 帧）。
const VT_AVE_BOOST_REFRESH_MARGIN_FRAMES: u64 = 2_000;

/// 根据实际生效的 `ExpectedFrameRate` 推导长会话刷新阈值帧数（`None` 表示无需刷新）。
pub(crate) fn boost_refresh_frame_limit(
    applied_expected_fps: i32,
    nominal_fps: u32,
) -> Option<u64> {
    let nominal_i32 = nominal_fps.clamp(1, i32::MAX as u32) as i32;
    if applied_expected_fps > nominal_i32 {
        let cliff_frames = u64::try_from(applied_expected_fps).ok()?.saturating_mul(3);
        Some(
            cliff_frames
                .saturating_sub(VT_AVE_BOOST_REFRESH_MARGIN_FRAMES)
                .max(1),
        )
    } else {
        None
    }
}

/// 计算 1 秒硬峰值码率上限（`1.35× AverageBitRate`，即 `1.35 * bps / 8 = 27 * bps / 160` 字节/秒，最低 `32_768` B/s）。
///
/// 严格低于核心层 Pacer `3.0×` 排空速率，防止编码器瞬时突刺超过 Pacer 发送能力导致队尾积压与重传风暴。
pub(crate) fn data_rate_limits_bytes_per_sec(bps: u32) -> i64 {
    ((u64::from(bps).saturating_mul(27)) / 160).max(32_768) as i64
}

impl CompressionSession {
    /// 创建会话并把延迟红线属性逐条落死（M6/E1/E2/E3/无限 GOP）。
    ///
    /// 任何红线属性设置失败都返回 Err（构造期暴露，而不是运行期花屏）。
    pub(crate) fn new(params: &SessionParams) -> Result<Self, String> {
        let max_in_flight = pipelined_in_flight_limit(params.fps);
        let shared = Arc::new(Shared {
            state: Mutex::new(SharedState {
                sync: CallbackState::Empty,
                pipelined: VecDeque::with_capacity(max_in_flight),
                closed: false,
            }),
            cond: Condvar::new(),
        });
        let force_keyframe_dict = force_keyframe_dictionary().map_err(|e| e.to_string())?;

        let mut session_out: *mut c_void = std::ptr::null_mut();
        // 显式要求硬件编码器 + 按帧率与像素上限门控低延迟码控（VTVideoEncoder.h / VTCompressionProperties.h：
        // kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder = true、
        // kVTVideoEncoderSpecification_EnableLowLatencyRateControl = (fps < 90 && px <= LLRC_MAX_PIXELS)）。
        // null 规格下 VT「优先硬件」仍可能在个别系统状态下落回软件编码器，
        // 显式 true 把落回变成构造失败（E6 前就能暴露）；1080p/1200p@60fps 及以下维持 Apple
        // 低延迟 4 件套，90fps+ 或 >2.6M px 高分流关闭 LLRC 避免媒体引擎限速（见 use_low_latency_rate_control）。
        // dict 在 Create 同步返回前存活。
        let mut low_latency_rc =
            use_low_latency_rate_control(params.width, params.height, params.fps);
        if !params.require_hardware {
            // 软件兼容兜底模式不强制 LLRC，避免部分系统软件 H.264 编码器拒绝 LLRC 规格。
            low_latency_rc = false;
        }
        let (is_hevc, codec_type) = match params.codec {
            rc_encode::Codec::Hevc => (true, K_CM_VIDEO_CODEC_TYPE_HEVC),
            rc_encode::Codec::H264 => (false, K_CM_VIDEO_CODEC_TYPE_H264),
            rc_encode::Codec::Av1 => {
                return Err("VideoToolbox 不支持 AV1 硬件编码".to_string());
            }
        };
        let create_raw = |llrc: bool, out: &mut *mut c_void| -> Result<OSStatus, String> {
            let encoder_spec =
                raw::encoder_specification_dictionary_with_hw(params.require_hardware, llrc)?;
            // SAFETY: `encoder_spec` 指向本栈上存活的 CFDictionary，`shared` 堆地址由 Arc 保活，
            // `out` 为本栈帧合法出参。
            Ok(unsafe {
                raw::VTCompressionSessionCreate(
                    std::ptr::null(),
                    params.width as i32,
                    params.height as i32,
                    codec_type,
                    &*encoder_spec as *const CFDictionary as *const c_void,
                    std::ptr::null(),
                    std::ptr::null(),
                    Some(vt_output_callback),
                    Arc::as_ptr(&shared) as *mut c_void,
                    out as *mut *mut c_void,
                )
            })
        };
        let mut status = create_raw(low_latency_rc, &mut session_out)?;
        // 与零帧硬编探针对齐：若旧款 Intel Mac 支持硬编但不支持 LLRC，自动回退一次 (RequireHardware=true, LLRC=false)。
        if status != 0 && params.require_hardware && low_latency_rc {
            session_out = std::ptr::null_mut();
            low_latency_rc = false;
            status = create_raw(false, &mut session_out)?;
        }
        if status != 0 {
            return Err(format!(
                "VTCompressionSessionCreate({:?} {}x{}) 失败: OSStatus {status}",
                params.codec, params.width, params.height
            ));
        }
        let session = NonNull::new(session_out)
            .ok_or_else(|| "VTCompressionSessionCreate 返回 OSStatus 0 但会话为空".to_string())?;

        let mut s = CompressionSession {
            session,
            tracker: PipelinedTracker::new(max_in_flight),
            ready_callbacks: HashMap::with_capacity(max_in_flight),
            next_submit_id: 1,
            shared,
            force_keyframe_dict,
            cached_length_size: 4,
            pts_tracker: MonotonicVfrPts::new(params.fps, low_latency_rc),
            is_hevc,
            last_bitrate_bps: params.bitrate_bps,
            last_ceiling_bps: params.bitrate_bps,
            last_min_qp: -1,
            encoded_frames: 0,
            boost_refresh_frame_limit: None,
            extract_scratch: Vec::new(),
        };

        // —— 延迟红线逐条落死（失败即构造失败）——
        // M6/E2：RealTime = true。未设时 VT 按文件转码优化（缓冲 20–40ms），
        // 且会启用 look-ahead 类分析；VT 实时路径不存在 2-pass。
        s.set_boolean(VtKey::RealTime, true, " (M6/E2)")?;
        // E1：禁帧重排（B 帧）。
        s.set_boolean(VtKey::AllowFrameReordering, false, " (E1)")?;
        // E3：输出零延迟。尽力设置 MaxFrameDelayCount = 0（编码器不得压帧
        // 等待重排/优化时机）——注意：实测（Apple Silicon 真机，见
        // real_machine 测试 max_frame_delay_property_status_on_this_device）
        // 硬件 H.264 编码器对该属性一律返回 kVTPropertyNotSupportedErr
        //（0/1/2 值同拒）。这种平台上 E3 由本包装的结构保证兜底：RealTime +
        // 禁重排 + 严格单帧在途（encode 在消费完上一帧输出前绝不提交下一帧，
        // 见 [`CompressionSession::encode`] 开头的邮箱清空），会话内不存在
        // 任何输出缓冲。仅 kVTPropertyNotSupportedErr 被容忍，其它状态码
        // 仍然是构造失败。
        let status = s.set_value_status(VtKey::MaxFrameDelayCount, &*CFNumber::new_i32(0))?;
        if status != 0 && status != K_VT_PROPERTY_NOT_SUPPORTED_ERR {
            return Err(format!(
                "设置 {} (E3) 失败: OSStatus {status}",
                VtKey::MaxFrameDelayCount.name()
            ));
        }
        // 无限 GOP + 按需 IDR：VideoToolbox 中 MaxKeyFrameInterval = 0 表示
        // 「由编码器自决」（Apple Silicon 实测会每 30 帧自动插 IDR），并非
        // 禁用自动关键帧；经 vt_keyframe_interval_params 把 gop_len == 0 映射为
        // i32::MAX，并设 MaxKeyFrameIntervalDuration = 0.0（无时间间隔上限），
        // 使关键帧只由首帧与 kVTEncodeFrameOptionKey_ForceKeyFrame 触发。
        let keyframe_interval = vt_keyframe_interval_params(params.gop_len);
        s.set_number(
            VtKey::MaxKeyFrameInterval,
            CFNumber::new_i32(keyframe_interval.max_interval_frames),
            " (GOP)",
        )?;
        s.set_number(
            VtKey::MaxKeyFrameIntervalDuration,
            CFNumber::new_f64(keyframe_interval.max_interval_duration_secs),
            "",
        )?;
        // 感知质量提示 + 码率上限配置（Apple M1 Pro / macOS 27.2 真机实证结论）：
        // 1. `LLRC=true`（<=2.6M px 且 <90fps，HEVC & H.264）：`kVTCompressionPropertyKey_Quality`
        //    一律返回 `kVTPropertyNotSupportedErr(-12900)`，必须始终显式设置 `AverageBitRate`
        //    （省略 `AverageBitRate` 会回退低默认码率导致 16–56 帧丢帧与 29–34dB 糊画）；
        // 2. `LLRC=false`（>=90fps 或 >2.6M px，HEVC & H.264）：`Quality` 返回 0，仅在未设
        //    `AverageBitRate` / `DataRateLimits` 时进入无上限 CQ VBR；一旦设置 `DataRateLimits`
        //    （为保证峰值严格受限于 `1.35× ceiling` < 核心 Pacer `2.0×` 必须设置），VT 切入
        //    码率封顶 VBR 模式——此时静态/轻载 VFR 仍自然降至 0.04–1.03 Mbps，文本 PSNR 保持 47–59dB。
        // 3. 在 `AverageBitRate` 与 `DataRateLimits(1.35×)` 之前 best-effort 写入 `Quality=0.70`
        //    （忽略 `-12900`），既零延迟/零丢帧副作用，又兼容未来同时尊重质量提示与码率封顶的 VT 编码器。
        let _ = s.set_value_status(VtKey::Quality, &*CFNumber::new_f64(DEFAULT_VT_QUALITY));
        s.set_number(
            VtKey::AverageBitRate,
            CFNumber::new_i64(params.bitrate_bps as i64),
            "",
        )?;
        if let Err(status) = s.try_set_data_rate_limits(params.bitrate_bps) {
            eprintln!(
                "[rc-encode-vt] DataRateLimits({}) init rejected: OSStatus {status}",
                params.bitrate_bps
            );
        }
        let init_qp = min_allowed_frame_qp_for_stream(
            params.bitrate_bps,
            params.width,
            params.height,
            params.is_window_stream,
        );
        let _ = s.set_min_allowed_frame_qp_value(init_qp);
        if !low_latency_rc {
            // macOS 15+ 默认启用 SpatialAdaptiveQPLevel=Default 帧级空间 QP 预分析，
            // 在 3024×1964@120 HEVC 下会把单帧编码 P50 拖到 ~25ms；关闭后降至 ~13ms (-47%) 且画质基本持平。
            match s.try_disable_spatial_adaptive_qp() {
                Some(0) | Some(K_VT_PROPERTY_NOT_SUPPORTED_ERR) => {}
                Some(status) => {
                    eprintln!(
                        "[rc-encode-vt] SpatialAdaptiveQPLevel=Disable rejected: OSStatus {status}"
                    );
                }
                None => {
                    eprintln!(
                        "[rc-encode-vt] SpatialAdaptiveQPLevel symbol unavailable on this macOS runtime"
                    );
                }
            }
        }
        if is_hevc {
            // 全帧率/全分辨率 HEVC 一律关闭开放式 GOP（CRA/RASL 重排边界），避免切帧与丢包恢复期出现解码参考跨越。
            let _ = s.try_set_optional_bool(raw::optional_allow_open_gop_key(), false);
        }
        let nominal_fps_i32 = params.fps.clamp(1, i32::MAX as u32) as i32;
        // 仅硬件编码器非 LLRC 档才启用 Apple AVE 高时钟阶梯；软件兼容兜底严格使用真实 nominal_fps。
        let use_ave_boost = params.require_hardware && !low_latency_rc;
        let applied_expected_fps = if use_ave_boost {
            let mut chosen = None;
            for &cand in VT_AVE_BOOST_EXPECTED_FPS_LADDER {
                if cand <= nominal_fps_i32 {
                    break;
                }
                if let Ok(0) =
                    s.set_value_status(VtKey::ExpectedFrameRate, &*CFNumber::new_i32(cand))
                {
                    chosen = Some(cand);
                    break;
                }
            }
            if let Some(cand) = chosen {
                cand
            } else {
                s.set_number(
                    VtKey::ExpectedFrameRate,
                    CFNumber::new_i32(nominal_fps_i32),
                    "",
                )?;
                nominal_fps_i32
            }
        } else {
            s.set_number(
                VtKey::ExpectedFrameRate,
                CFNumber::new_i32(nominal_fps_i32),
                "",
            )?;
            nominal_fps_i32
        };
        s.boost_refresh_frame_limit = if use_ave_boost {
            boost_refresh_frame_limit(applied_expected_fps, params.fps)
        } else {
            None
        };
        // H.264 统一启用 High Profile（CABAC + 8×8 DCT），相比 Baseline 在同码率下显著提升桌面文本清晰度并降低码率；
        // HEVC 启用 Main AutoLevel。
        let profile_key = if is_hevc {
            VtKey::ProfileLevelHevcMainAutoLevel
        } else {
            VtKey::ProfileLevelH264HighAutoLevel
        };
        let profile = profile_key.get()?;
        s.set_value(VtKey::ProfileLevel, profile, " (ProfileLevel)")?;

        // 显式写入 BT.709 VUI 色彩元数据，与 SCK sRGB + BT.709 采集及 Metal shader 严格对齐（Optional，失败容忍但记录异常状态）。
        // SAFETY: 读取 CoreVideo 只读静态 CFString 常量。
        let (cp709, tf709, ym709) = unsafe {
            (
                kCVImageBufferColorPrimaries_ITU_R_709_2,
                kCVImageBufferTransferFunction_ITU_R_709_2,
                kCVImageBufferYCbCrMatrix_ITU_R_709_2,
            )
        };
        for (key, val) in [
            (VtKey::ColorPrimaries, cp709),
            (VtKey::TransferFunction, tf709),
            (VtKey::YCbCrMatrix, ym709),
        ] {
            match s.set_value_status(key, val) {
                Ok(0) | Ok(K_VT_PROPERTY_NOT_SUPPORTED_ERR) => {}
                Ok(status) => {
                    eprintln!(
                        "[rc-encode-vt] {} BT.709 VUI failed: OSStatus {status}",
                        key.name()
                    );
                }
                Err(err) => {
                    eprintln!("[rc-encode-vt] {} BT.709 VUI key error: {err}", key.name());
                }
            }
        }

        // 预设微调（速度 vs 画质倾向）：不是延迟红线（RealTime 已经保证延迟），
        // 显式写入 true 或 false，避免 `!speed_over_quality` 时依赖 VT 默认值。
        match s.set_value_status(
            VtKey::PrioritizeEncodingSpeedOverQuality,
            CFBoolean::new(params.speed_over_quality),
        ) {
            Ok(0) | Ok(K_VT_PROPERTY_NOT_SUPPORTED_ERR) => {}
            Ok(status) => {
                eprintln!(
                    "[rc-encode-vt] PrioritizeEncodingSpeedOverQuality={} failed: OSStatus {status}",
                    params.speed_over_quality
                );
            }
            Err(err) => {
                eprintln!(
                    "[rc-encode-vt] PrioritizeEncodingSpeedOverQuality={} key error: {err}",
                    params.speed_over_quality
                );
            }
        }
        // 显式关闭编码器省电优化，避免长时间 120fps 运行触发 Apple 媒体引擎节能降频（Optional，失败容忍）。
        let _ = s.set_boolean(VtKey::MaximizePowerEfficiency, false, "");

        // 预热硬件编码管线：提前分配内部资源，消除首个正式帧 / 静屏长间隔唤醒冷启动延迟。
        // SAFETY: `s.session` 是刚配置完所有属性的合法会话句柄。
        let prepare_status =
            unsafe { raw::VTCompressionSessionPrepareToEncodeFrames(s.session.as_ptr()) };
        check_status(prepare_status, "VTCompressionSessionPrepareToEncodeFrames")?;
        Ok(s)
    }

    /// 设置布尔属性；红线属性失败返回 Err。
    fn set_boolean(&mut self, key: VtKey, value: bool, label: &str) -> Result<(), String> {
        self.set_value(key, CFBoolean::new(value), label)
    }

    /// 设置数值属性（调用方构造好 CFNumber）。
    fn set_number(
        &mut self,
        key: VtKey,
        value: CFRetained<CFNumber>,
        label: &str,
    ) -> Result<(), String> {
        self.set_value(key, &*value, label)
    }

    /// 设置任意 CF 值属性（布尔/数值共用），返回原始 OSStatus。
    /// 属性键常量缺失返回 `Err`（不 panic）。
    pub(super) fn set_value_status<T>(&mut self, key: VtKey, value: &T) -> Result<OSStatus, String>
    where
        T: ?Sized,
    {
        // SAFETY: self.session 是本包装拥有的合法会话；键是 SDK 常量 CFString；
        // value 指向调用栈上存活的 CF 对象（VTSessionSetProperty 同步读取）。
        unsafe {
            Ok(raw::VTSessionSetProperty(
                self.session.as_ptr(),
                key.get()?,
                value as *const T as *const c_void,
            ))
        }
    }

    /// 设置任意 CF 值属性（布尔/数值共用）；失败返回 Err。
    fn set_value<T>(&mut self, key: VtKey, value: &T, label: &str) -> Result<(), String>
    where
        T: ?Sized,
    {
        check_status(
            self.set_value_status(key, value)?,
            &format!("{}{}", key.name(), label),
        )
    }

    /// 尽力设置 1 秒硬峰值码率上限（`1.35× ceiling_bps`），严格低于核心层 Pacer `2.0×` 排空速率，
    /// 抑制瞬时码率暴冲导致队列积压：
    /// - `Ok(true)`: 设置成功 (`OSStatus == 0`)；
    /// - `Ok(false)`: 当前编码器不支持该属性 (`kVTPropertyNotSupportedErr = -12900`)；
    /// - `Err(status)`: 构造失败或编码器拒绝该值（非 `-12900`）。
    fn try_set_data_rate_limits(&mut self, bps: u32) -> Result<bool, OSStatus> {
        let peak_bytes_per_sec = data_rate_limits_bytes_per_sec(bps);
        let bytes_num = CFNumber::new_i64(peak_bytes_per_sec);
        let duration_num = CFNumber::new_f64(1.0);
        let vals = [
            &*bytes_num as *const CFNumber as *const c_void,
            &*duration_num as *const CFNumber as *const c_void,
        ];
        // SAFETY: vals 为 2 个有效 CFNumber 指针，kCFTypeArrayCallBacks 为标准 CF 回调表。
        let Some(arr) = (unsafe {
            CFArray::new(
                None,
                vals.as_ptr() as *mut *const c_void,
                2,
                &kCFTypeArrayCallBacks,
            )
        }) else {
            return Err(-1);
        };
        match self.set_value_status(VtKey::DataRateLimits, &*arr) {
            Ok(0) => Ok(true),
            Ok(K_VT_PROPERTY_NOT_SUPPORTED_ERR) => Ok(false),
            Ok(status) => Err(status),
            Err(_) => Err(-1),
        }
    }

    fn apply_data_rate_limits(&mut self, ceiling_bps: u32) -> bool {
        match self.try_set_data_rate_limits(ceiling_bps) {
            Ok(_) => true,
            Err(status) => {
                eprintln!(
                    "[rc-encode-vt] DataRateLimits({ceiling_bps}) rejected: OSStatus {status}"
                );
                false
            }
        }
    }

    /// 按需更新 `MinAllowedFrameQP`（精确值），仅在 FFI 实际接受（或编码器不支持 `-12900`）时落盘 `last_min_qp`。
    pub(crate) fn set_min_allowed_frame_qp_value(&mut self, target_qp: i32) -> bool {
        if target_qp == self.last_min_qp {
            return true;
        }
        match self.try_set_min_allowed_frame_qp_value(target_qp) {
            None | Some(0) | Some(K_VT_PROPERTY_NOT_SUPPORTED_ERR) => {
                self.last_min_qp = target_qp;
                true
            }
            Some(status) => {
                eprintln!(
                    "[rc-encode-vt] MinAllowedFrameQP({target_qp}) rejected: OSStatus {status}"
                );
                false
            }
        }
    }

    /// 尽力设置 `MinAllowedFrameQP`（Optional，不支持或旧系统缺失符号时返回 `None`/非 0 状态码）。
    fn try_set_min_allowed_frame_qp_value(&mut self, target_qp: i32) -> Option<OSStatus> {
        let key = raw::optional_min_allowed_frame_qp_key()?;
        let qp = CFNumber::new_i32(target_qp);
        // SAFETY: `self.session` 为本包装拥有的合法会话；`key` 由 `dlsym` 解析为只读 SDK `CFString` 常量；
        // `qp` 为栈上存活的有效 `CFNumber`。
        Some(unsafe {
            raw::VTSessionSetProperty(
                self.session.as_ptr(),
                key,
                &*qp as *const CFNumber as *const c_void,
            )
        })
    }

    /// 尽力写入可选 `CFBoolean` 属性（Optional）。
    fn try_set_optional_bool(
        &mut self,
        key: Option<*const CFString>,
        val: bool,
    ) -> Option<OSStatus> {
        let key = key?;
        let flag = CFBoolean::new(val);
        // SAFETY: `self.session` 为本包装拥有的合法会话；`key` 由 `dlsym` 解析为只读 SDK `CFString` 常量；
        // `flag` 为 `'static` CoreFoundation 单例。
        Some(unsafe {
            raw::VTSessionSetProperty(
                self.session.as_ptr(),
                key,
                flag as *const CFBoolean as *const c_void,
            )
        })
    }

    /// 尽力关闭 macOS 15+ `SpatialAdaptiveQPLevel`（消除高分高刷帧级空间预分析 ~12ms 延迟翻倍，Optional）。
    fn try_disable_spatial_adaptive_qp(&mut self) -> Option<OSStatus> {
        let key = raw::optional_spatial_adaptive_qp_level_key()?;
        let disable = CFNumber::new_i32(VT_QP_MODULATION_LEVEL_DISABLE);
        // SAFETY: `self.session` 为本包装拥有的合法会话；`key` 由 `dlsym` 解析为只读 SDK `CFString` 常量；
        // `disable` 为栈上存活的有效 `CFNumber`。
        Some(unsafe {
            raw::VTSessionSetProperty(
                self.session.as_ptr(),
                key,
                &*disable as *const CFNumber as *const c_void,
            )
        })
    }

    #[cfg(test)]
    pub(crate) fn debug_last_min_qp(&self) -> i32 {
        self.last_min_qp
    }

    #[cfg(test)]
    pub(crate) fn debug_set_min_allowed_frame_qp_status(
        &mut self,
        ceiling_bps: u32,
    ) -> Option<OSStatus> {
        self.try_set_min_allowed_frame_qp_value(min_allowed_frame_qp_for_ceiling(ceiling_bps))
    }

    #[cfg(test)]
    pub(crate) fn debug_disable_spatial_adaptive_qp_status(&mut self) -> Option<OSStatus> {
        self.try_disable_spatial_adaptive_qp()
    }

    /// 仅更新平均目标码率 `AverageBitRate`，保持 `DataRateLimits` 峰值天花板不变（供内容自适应局部降码率使用，
    /// 避免滚动/IDR 突刺被收紧的 `DataRateLimits` 压出阻塞等待）。
    pub(crate) fn set_average_bitrate_only(&mut self, bps: u32) -> Result<(), String> {
        self.set_number(
            VtKey::AverageBitRate,
            CFNumber::new_i64(bps as i64),
            " (set_average_bitrate_only)",
        )?;
        self.last_bitrate_bps = bps;
        Ok(())
    }

    /// 动态调整目标码率、硬峰值上限与显式 `target_qp`（自适应码率、外部 BWE 与手动切档统一入口）。
    ///
    /// 升天花板时先放宽 `DataRateLimits` 再抬高 `AverageBitRate`，降天花板时先降 `AverageBitRate` 再收紧
    /// `DataRateLimits`，避免出现瞬态 `AverageBitRate > DataRateLimits` 倒挂；
    /// 当仅 `avg_bps` 低于 `ceiling_bps`（内容自适应降载）时，`DataRateLimits` 仍锚定 `ceiling_bps`。
    /// `last_ceiling_bps` / `last_min_qp` 仅在 FFI 实际接受（或编码器明确不支持 `-12900`）时更新，
    /// 拒绝时保留旧值并记录日志，杜绝状态脱节。
    pub(crate) fn set_bitrate_with_ceiling_and_qp(
        &mut self,
        avg_bps: u32,
        ceiling_bps: u32,
        target_qp: i32,
    ) -> Result<(), String> {
        if ceiling_bps > self.last_ceiling_bps {
            if self.apply_data_rate_limits(ceiling_bps) {
                self.last_ceiling_bps = ceiling_bps;
            }
            self.set_number(
                VtKey::AverageBitRate,
                CFNumber::new_i64(avg_bps as i64),
                " (set_bitrate)",
            )?;
            self.last_bitrate_bps = avg_bps;
        } else {
            self.set_number(
                VtKey::AverageBitRate,
                CFNumber::new_i64(avg_bps as i64),
                " (set_bitrate)",
            )?;
            self.last_bitrate_bps = avg_bps;
            if ceiling_bps != self.last_ceiling_bps && self.apply_data_rate_limits(ceiling_bps) {
                self.last_ceiling_bps = ceiling_bps;
            }
        }
        let _ = self.set_min_allowed_frame_qp_value(target_qp);
        Ok(())
    }
}

/// 轻量只读真机探针：检测当前 macOS 设备是否支持与真实全屏管线一致的 VideoToolbox
/// HEVC / H.264 硬件编码。
///
/// 使用 `1920×1080@60` + `RequireHardwareAcceleratedVideoEncoder = true` +
/// 可选 `EnableLowLatencyRateControl`（`low_latency_rc`）+ `RealTime = true` +
/// `AllowFrameReordering = false` + 对应档位（`HEVC_Main_AutoLevel` / `H264_High_AutoLevel`）+
/// `VTCompressionSessionPrepareToEncodeFrames` 一次性验证：
/// - 从未调用 `VTCompressionSessionEncodeFrame`，零帧在途，绝无回调/死锁风险；
/// - 经 RAII 守卫直接同步 `VTCompressionSessionInvalidate` + `CFRelease`，**不触碰**
///   `global_vt_teardown_pool()`（零常驻销毁线程副作用）；
/// - 零 ScreenCaptureKit 依赖、零 TCC 权限弹窗，可安全在 `LoginWindow` / CLI / CI 运行。
fn probe_hardware_encode_once(codec: rc_encode::Codec, low_latency_rc: bool) -> bool {
    struct ProbeSessionGuard(NonNull<c_void>);

    impl Drop for ProbeSessionGuard {
        fn drop(&mut self) {
            // SAFETY: `self.0` 为 `VTCompressionSessionCreate` 成功返回的 +1 拥有型会话句柄，
            // 从未提交任何编码帧且未注册回调，同步 Invalidate + CFRelease 安全无重入风险。
            unsafe {
                raw::VTCompressionSessionInvalidate(self.0.as_ptr());
                raw::CFRelease(self.0.as_ptr() as *const c_void);
            }
        }
    }

    let (codec_type, profile_key) = match codec {
        rc_encode::Codec::Hevc => (
            K_CM_VIDEO_CODEC_TYPE_HEVC,
            VtKey::ProfileLevelHevcMainAutoLevel,
        ),
        rc_encode::Codec::H264 => (
            K_CM_VIDEO_CODEC_TYPE_H264,
            VtKey::ProfileLevelH264HighAutoLevel,
        ),
        rc_encode::Codec::Av1 => return false,
    };

    let Ok(encoder_spec) = raw::encoder_specification_dictionary_with_hw(true, low_latency_rc)
    else {
        return false;
    };
    let mut session_out: *mut c_void = std::ptr::null_mut();
    // SAFETY: `encoder_spec` 指向本栈帧存活的 CFDictionary，其余可空参数传 null/None，
    // `session_out` 为合法栈帧出参。
    let status = unsafe {
        raw::VTCompressionSessionCreate(
            std::ptr::null(),
            1920,
            1080,
            codec_type,
            &*encoder_spec as *const CFDictionary as *const c_void,
            std::ptr::null(),
            std::ptr::null(),
            None,
            std::ptr::null_mut(),
            std::ptr::addr_of_mut!(session_out),
        )
    };
    if status != 0 {
        return false;
    }
    let Some(session_ptr) = NonNull::new(session_out) else {
        return false;
    };
    let guard = ProbeSessionGuard(session_ptr);

    let set_prop = |key: VtKey, val: *const c_void| -> bool {
        let Ok(cf_key) = key.get() else {
            return false;
        };
        // SAFETY: `guard.0` 在函数返回前持续存活，`cf_key` 为静态 SDK CFString，`val` 指向存活 CF 对象。
        unsafe { raw::VTSessionSetProperty(guard.0.as_ptr(), cf_key, val) == 0 }
    };

    if !set_prop(
        VtKey::RealTime,
        CFBoolean::new(true) as *const CFBoolean as *const c_void,
    ) {
        return false;
    }
    if !set_prop(
        VtKey::AllowFrameReordering,
        CFBoolean::new(false) as *const CFBoolean as *const c_void,
    ) {
        return false;
    }
    let Ok(profile) = profile_key.get() else {
        return false;
    };
    if !set_prop(
        VtKey::ProfileLevel,
        profile as *const CFString as *const c_void,
    ) {
        return false;
    }

    // SAFETY: `guard.0` 为刚完成关键属性配置的合法会话句柄，同步预热检验硬件编码器真正可用。
    let prepare_status =
        unsafe { raw::VTCompressionSessionPrepareToEncodeFrames(guard.0.as_ptr()) };
    prepare_status == 0
}

/// 零帧硬件编码能力探针（支持 HEVC 与 H.264；AV1 恒返回 `false`）。
///
/// 先尝试 `(RequireHardware=true, LLRC=true)`，失败后复核 `(RequireHardware=true, LLRC=false)`，
/// 避免支持硬编但不支持 LLRC 的旧款 Intel Mac 产生假阴性；同时杜绝虚拟机等无硬件环境的假阳性。
pub(crate) fn probe_hardware_encode_raw(codec: rc_encode::Codec) -> bool {
    probe_hardware_encode_once(codec, true) || probe_hardware_encode_once(codec, false)
}
