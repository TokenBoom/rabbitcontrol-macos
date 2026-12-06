//! VideoToolbox 内容自适应码率、动态运动 QP 与延迟码率更新纯计算控制模块。

#[cfg(target_os = "macos")]
use std::time::{Duration, Instant};

use rc_encode::EncoderConfig;

#[cfg(target_os = "macos")]
use crate::ffi;

/// 判断给定分辨率与帧率是否启用 VideoToolbox `EnableLowLatencyRateControl`（LLRC）。
///
/// 作为 LLRC 门控规则的唯一公开真源（供 `rc-cli` 基准等调用方复用）：
/// - 仅当 `fps < 90` 且像素总数 `width * height <= 2_600_000`（覆盖 `1920×1080` 与
///   `1920×1200`）时返回 `true`；
/// - 当 `fps >= 90` 或像素数超过 `2.6M px` 的高分流（如 `2560×1440`、`3024×1964`、
///   `3456×2234`、`3840×2160`）时返回 `false`，避免媒体引擎限速；
/// - `RealTime = true`、`AllowFrameReordering = false`、`MaxFrameDelayCount = 0` 等其余
///   低延迟红线属性在所有分支中均保持不变。
#[cfg(target_os = "macos")]
pub fn uses_low_latency_rate_control(width: u32, height: u32, fps: u32) -> bool {
    ffi::use_low_latency_rate_control(width, height, fps)
}

/// 内容自适应码率控制器（纯 Rust，零堆分配）。
///
/// 以 VideoToolbox 原生感知 VBR（`AverageBitRate + DataRateLimits(1.35×) + MinAllowedFrameQP + 真实 VFR PTS`）为主、
/// 温和上限调制为辅，在用户/网络设定的 `ceiling_bps` 内平滑调整目标码率上限，杜绝剧烈 QP 抽搐：
/// - 剧烈运动、较大面积更新（脏区 ≥ 20%）或关键帧 IDR：**单帧即时恢复**至 `ceiling_bps`，零延迟、零模糊；
/// - 持续轻度办公/零变动/光标微更新（脏区 < 5%，含 SCK 显式零变动 `Rect(0,0,0,0)`）：
///   经 600ms 持续保持与 500ms 冷却后温和回落（`0.55×` / `0.25×` / 稀疏 `0.20×`，不低于文本清晰度底线），
///   既避免 `2.5M↔30M` 暴力抽搐，又防止静载长时 VBV 漂移；
/// - 当调用方未提供脏区（`dirty == None`，如全帧压测/未知脏区平台）时保持 100% `ceiling_bps`，不做误限流。
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[derive(Debug, Clone)]
pub(crate) struct ContentAdaptiveRateController {
    codec: rc_encode::Codec,
    frame_pixels: u64,
    ceiling_bps: u32,
    active_bps: u32,
    last_frame_ts_us: Option<u32>,
    low_demand_streak: u32,
    low_demand_since_ts_us: Option<u32>,
    last_decay_ts_us: Option<u32>,
    frames_since_decay: u32,
}

/// 帧级内容自适应码率规划结果（先规划再写 FFI，仅在 FFI 成功后由 [`ContentAdaptiveRateController::commit_frame_change`] 落盘）。
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FrameRatePlan {
    pub(crate) next_bps: Option<u32>,
    next_active_bps: u32,
    next_last_frame_ts_us: Option<u32>,
    next_low_demand_streak: u32,
    next_low_demand_since_ts_us: Option<u32>,
    next_last_decay_ts_us: Option<u32>,
    next_frames_since_decay: u32,
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
impl ContentAdaptiveRateController {
    /// 连续低变动帧最小帧数防抖阈值。
    const DECAY_STREAK_MIN: u32 = 12;
    /// 连续低变动最小持续时间（600ms，避免滚屏/拖动间隙短暂停顿触发误降与 QP 抽搐）。
    const DECAY_HOLD_US: u32 = 600_000;
    /// 向下衰减最小冷却间隔（500ms，减少动态属性写入频率并平滑过渡）。
    const DECAY_COOLDOWN_US: u32 = 500_000;
    /// 当 `Timestamp` 饱和于 `u32::MAX`（>71.6 分钟长会话）时的帧数冷却兜底。
    const SATURATED_DECAY_COOLDOWN_FRAMES: u32 = 30;

    pub(crate) fn new(cfg: &EncoderConfig) -> Self {
        let ceiling = cfg.bitrate_bps.max(1);
        Self {
            codec: cfg.codec,
            frame_pixels: u64::from(cfg.resolution.width.max(1))
                .saturating_mul(u64::from(cfg.resolution.height.max(1))),
            ceiling_bps: ceiling,
            active_bps: ceiling,
            last_frame_ts_us: None,
            low_demand_streak: 0,
            low_demand_since_ts_us: None,
            last_decay_ts_us: None,
            frames_since_decay: 0,
        }
    }

    /// 规划外部更新码率上限后的目标 `active_bps` 与是否需要调用 VideoToolbox `set_bitrate`：
    /// - 新上限低于当前 `active_bps`：立即钳制到新上限并下发；
    /// - 当前处于满额态（未衰减）：直接跟随新上限并下发；
    /// - 当前处于低变动衰减态且新上限 ≥ 当前 `active_bps`（如中继拥塞把 14M 降至 10.5M 时当前已在 2.5M）：
    ///   绝不向上暴冲码率，仅更新上限待下次大变动时再抬升。
    pub(crate) fn plan_ceiling_change(&self, ceiling_bps: u32) -> (u32, bool) {
        let c = ceiling_bps.max(1);
        let next_active = if c < self.active_bps || self.active_bps == self.ceiling_bps {
            c
        } else {
            self.active_bps
        };
        (next_active, next_active != self.active_bps)
    }

    /// 在 FFI 下发成功（或无需下发）后原子提交新上限与活动码率。
    pub(crate) fn commit_ceiling_change(&mut self, ceiling_bps: u32, next_active_bps: u32) {
        let c = ceiling_bps.max(1);
        let clamped_active = next_active_bps.min(c).max(1);
        let changed_active = clamped_active != self.active_bps;
        self.ceiling_bps = c;
        self.active_bps = clamped_active;
        if changed_active {
            self.low_demand_streak = 0;
            self.low_demand_since_ts_us = None;
            self.last_decay_ts_us = None;
            self.frames_since_decay = 0;
        }
    }

    /// 手动切档时立即重置低变动衰减状态并将 `ceiling_bps` / `active_bps` 同步拉至 `ceiling_bps`。
    pub(crate) fn reset_manual_ceiling(&mut self, ceiling_bps: u32) {
        let c = ceiling_bps.max(1);
        self.ceiling_bps = c;
        self.active_bps = c;
        self.low_demand_streak = 0;
        self.low_demand_since_ts_us = None;
        self.last_decay_ts_us = None;
        self.frames_since_decay = 0;
    }

    /// 动态窗口分辨率变更时同步更新帧像素总数，使 `crisp_text_floor_bps()` 与脏区占比跟踪新尺寸。
    pub(crate) fn update_resolution(&mut self, resolution: rc_types::Resolution) {
        self.frame_pixels =
            u64::from(resolution.width.max(1)).saturating_mul(u64::from(resolution.height.max(1)));
    }

    /// 保证局部文本锐利度的最低码率底线（永不超过 `ceiling_bps`）。
    pub(crate) fn crisp_text_floor_bps(&self) -> u32 {
        let (per_pixel_num, per_pixel_den, min_bps, max_bps) = match self.codec {
            // HEVC 同画质效率更高：1080p ≈ 1.35 Mbps，2560×1662 ≈ 2.5 Mbps（在 <5% 脏区上等效 >50 Mbps 密度）
            rc_encode::Codec::Hevc => (65u64, 100u64, 800_000u64, 2_500_000u64),
            // AV1 压缩效率更高（防御性详尽分支；VideoToolbox 实际不支持 AV1 硬件编码）
            rc_encode::Codec::Av1 => (55u64, 100u64, 650_000u64, 2_200_000u64),
            // H.264 High Profile 文本锐利底线：1080p ≈ 2.0 Mbps，2560×1662 ≈ 3.8 Mbps
            rc_encode::Codec::H264 => (100u64, 100u64, 1_200_000u64, 3_800_000u64),
        };
        let scaled = self
            .frame_pixels
            .saturating_mul(per_pixel_num)
            .saturating_div(per_pixel_den)
            .clamp(min_bps, max_bps);
        (scaled as u32).min(self.ceiling_bps).max(1)
    }

    /// 编码前评估本帧目标码率：仅当需要调整 VideoToolbox `AverageBitRate` 时返回 `Some(next_bps)`。
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn on_frame(
        &mut self,
        dirty: Option<rc_types::Rect>,
        frame_ts_us: u32,
        force_idr: bool,
    ) -> Option<u32> {
        self.on_frame_with_decay(dirty, frame_ts_us, force_idr, true)
    }

    /// 异步流水线版：允许在仍有在途帧时推迟向下衰减、仅放行上升/IDR 即时攻击，确保状态与 VT 实际码率严格同步。
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn on_frame_with_decay(
        &mut self,
        dirty: Option<rc_types::Rect>,
        frame_ts_us: u32,
        force_idr: bool,
        allow_decay: bool,
    ) -> Option<u32> {
        let plan = self.plan_frame_change(dirty, frame_ts_us, force_idr, allow_decay);
        self.commit_frame_change(plan, true);
        plan.next_bps
    }

    /// 无副作用规划单帧内容自适应码率变更；需在 FFI 写入成功后再调用 [`Self::commit_frame_change`]。
    pub(crate) fn plan_frame_change(
        &self,
        dirty: Option<rc_types::Rect>,
        frame_ts_us: u32,
        force_idr: bool,
        allow_decay: bool,
    ) -> FrameRatePlan {
        let prev_ts = self.last_frame_ts_us;
        let dt_us = prev_ts
            .map(|prev| frame_ts_us.wrapping_sub(prev))
            .unwrap_or(0);
        let ts_saturated = prev_ts == Some(u32::MAX) && frame_ts_us == u32::MAX;

        let mut next_active_bps = self.active_bps;
        let mut next_low_demand_streak = self.low_demand_streak;
        let mut next_low_demand_since_ts_us = self.low_demand_since_ts_us;
        let mut next_last_decay_ts_us = self.last_decay_ts_us;
        let mut next_frames_since_decay = self.frames_since_decay;
        let mut next_bps = None;

        // 无脏区信息时保守保持 100% ceiling（不误伤全帧压测/未知脏区场景）；
        // 显式零面积 Rect(0,0,0,0) 表示 SCK 上报零变动，映射为 0.0（绝不误判为 100% 满载）。
        let dirty_ratio = dirty_area_ratio(dirty, self.frame_pixels);

        // 温和平滑缩放：以 VT 原生 VBR + 真实 VFR PTS 为基础，在持续小脏区/静载时进一步收敛上限
        //（0.55× / 0.25× / 稀疏 0.20×），并由 crisp_text_floor_bps 兜底清晰度、大变动 1 帧即时回拉，
        // 既避免剧烈 QP 抽搐，又消除轻载持续高码率占用。
        let mut desired_scale: f64 = if force_idr || dirty_ratio >= 0.20 {
            1.0
        } else if dirty_ratio >= 0.05 {
            0.55
        } else {
            0.25
        };

        // 低频稀疏更新（<= 12.5 fps，例如文档阅读/慢速打字）：温和再降一档至 0.20×。
        if !force_idr && dirty_ratio < 0.05 && (80_000..10_000_000).contains(&dt_us) {
            desired_scale = 0.20;
        }

        let floor = self.crisp_text_floor_bps();
        let desired_bps = (((f64::from(self.ceiling_bps) * desired_scale).round()) as u32)
            .clamp(floor, self.ceiling_bps);

        // 1) 即时抬升（1 帧攻击）：大变动/IDR 立即恢复目标码率，避免任何模糊拖影。
        if force_idr || desired_bps > self.active_bps {
            next_low_demand_streak = 0;
            next_low_demand_since_ts_us = None;
            next_frames_since_decay = 0;
            if u64::from(desired_bps).saturating_mul(100)
                >= u64::from(self.active_bps).saturating_mul(112)
                || (desired_bps == self.ceiling_bps && self.active_bps < self.ceiling_bps)
            {
                next_active_bps = desired_bps;
                next_last_decay_ts_us = Some(frame_ts_us);
                next_bps = Some(next_active_bps);
            }
        } else if desired_bps >= self.active_bps {
            // 满载运动或需求回升至当前码率时，无论是否在途（allow_decay=false），都必须清空低变动累积计数，
            // 防止多秒全屏运动后首帧空闲立刻穿透 600ms/12 帧保持窗误衰减。
            next_low_demand_streak = 0;
            next_low_demand_since_ts_us = None;
            next_frames_since_decay = 0;
        } else if allow_decay {
            // 2) 平滑衰减：连续低变动帧达标、持续时间 >= 600ms 且经过冷却窗口后温和回落。
            if next_low_demand_streak == 0 {
                next_low_demand_since_ts_us = Some(frame_ts_us);
            }
            next_low_demand_streak = next_low_demand_streak.saturating_add(1);
            next_frames_since_decay = next_frames_since_decay.saturating_add(1);
            let hold_ok = if ts_saturated {
                next_low_demand_streak >= Self::SATURATED_DECAY_COOLDOWN_FRAMES
            } else {
                next_low_demand_since_ts_us.map_or(true, |since| {
                    frame_ts_us.wrapping_sub(since) >= Self::DECAY_HOLD_US
                })
            };
            let cooldown_ok = if ts_saturated {
                next_frames_since_decay >= Self::SATURATED_DECAY_COOLDOWN_FRAMES
            } else {
                next_last_decay_ts_us.map_or(true, |last| {
                    frame_ts_us.wrapping_sub(last) >= Self::DECAY_COOLDOWN_US
                })
            };
            if next_low_demand_streak >= Self::DECAY_STREAK_MIN && hold_ok && cooldown_ok {
                // 每拍温和向 desired_bps 靠拢 max(25% 差值, 10% 当前码率)，差值不足 10% 时不再重复写属性，
                // 减少动态改码率触发频率与画质波动。
                let gap = self.active_bps.saturating_sub(desired_bps);
                let min_gap = ((u64::from(self.active_bps) * 10) / 100).max(1) as u32;
                if gap >= min_gap {
                    let min_step = ((u64::from(self.active_bps) * 10) / 100).max(1);
                    let step = ((u64::from(gap) * 25) / 100).max(min_step) as u32;
                    let candidate = self.active_bps.saturating_sub(step).max(desired_bps);
                    next_active_bps = candidate;
                    next_last_decay_ts_us = Some(frame_ts_us);
                    next_frames_since_decay = 0;
                    next_bps = Some(next_active_bps);
                }
            }
        }

        FrameRatePlan {
            next_bps,
            next_active_bps,
            next_last_frame_ts_us: Some(frame_ts_us),
            next_low_demand_streak,
            next_low_demand_since_ts_us,
            next_last_decay_ts_us,
            next_frames_since_decay,
        }
    }

    /// 按 FFI 结果提交规划：若 `next_bps` 存在但 FFI 写入失败（`applied == false`），
    /// 保留原有 `active_bps` 与衰减计时器不变，仅推进 `last_frame_ts_us`，杜绝状态脱节。
    pub(crate) fn commit_frame_change(&mut self, plan: FrameRatePlan, applied: bool) {
        self.last_frame_ts_us = plan.next_last_frame_ts_us;
        if applied || plan.next_bps.is_none() {
            self.active_bps = plan.next_active_bps;
            self.low_demand_streak = plan.next_low_demand_streak;
            self.low_demand_since_ts_us = plan.next_low_demand_since_ts_us;
            self.last_decay_ts_us = plan.next_last_decay_ts_us;
            self.frames_since_decay = plan.next_frames_since_decay;
        }
    }

    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub(crate) fn active_bps(&self) -> u32 {
        self.active_bps
    }

    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub(crate) fn ceiling_bps(&self) -> u32 {
        self.ceiling_bps
    }
}

/// 把 `dirty` 矩形归一化为全屏面积比例 `[0.0, 1.0]`；`None` 视为全屏（`1.0`）。
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn dirty_area_ratio(dirty: Option<rc_types::Rect>, frame_pixels: u64) -> f64 {
    match dirty {
        Some(rect) => {
            let area = u64::from(rect.width).saturating_mul(u64::from(rect.height));
            (area as f64 / frame_pixels.max(1) as f64).clamp(0.0, 1.0)
        }
        None => 1.0,
    }
}

/// Opt B1 运动自适应 `MinAllowedFrameQP` 规划结果（先规划、FFI 成功后再提交，防止状态脱节）。
#[cfg(target_os = "macos")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MotionQpPlan {
    pub(crate) target_qp: Option<i32>,
    next_streak: u32,
    pub(crate) next_offset: i32,
}

/// Opt B1：高码率（`ceiling_bps > 14 Mbps`）持续大面积运动（`dirty_ratio >= 0.30` 连续 >= 4 帧）
/// 时把 `MinAllowedFrameQP` 上浮 `+3` 换取更稳定低复杂度帧间消耗；
/// 在 `force_idr`、冷静帧（`dirty_ratio < 0.15`）或码率降回 `<= 14 Mbps` 时 **1 帧立刻归零**。
#[cfg(target_os = "macos")]
#[derive(Debug, Clone)]
pub(crate) struct MotionAdaptiveQpController {
    resolution: rc_types::Resolution,
    is_window_stream: bool,
    frame_pixels: u64,
    ceiling_bps: u32,
    large_motion_streak: u32,
    pub(crate) active_offset: i32,
}

#[cfg(target_os = "macos")]
impl MotionAdaptiveQpController {
    const HIGH_BITRATE_THRESHOLD_BPS: u32 = 14_000_000;
    const LARGE_MOTION_DIRTY_RATIO: f64 = 0.30;
    const CALM_DIRTY_RATIO: f64 = 0.15;
    const LARGE_MOTION_STREAK_MIN: u32 = 4;
    const MOTION_QP_BOOST: i32 = 3;

    pub(crate) fn new(cfg: &EncoderConfig) -> Self {
        Self::new_for_stream(cfg, false)
    }

    pub(crate) fn new_for_window(cfg: &EncoderConfig) -> Self {
        Self::new_for_stream(cfg, true)
    }

    fn new_for_stream(cfg: &EncoderConfig, is_window_stream: bool) -> Self {
        Self {
            resolution: cfg.resolution,
            is_window_stream,
            frame_pixels: u64::from(cfg.resolution.width.max(1))
                .saturating_mul(u64::from(cfg.resolution.height.max(1))),
            ceiling_bps: cfg.bitrate_bps.max(1),
            large_motion_streak: 0,
            active_offset: 0,
        }
    }

    fn base_qp_for(&self, ceiling_bps: u32, resolution: rc_types::Resolution) -> i32 {
        ffi::min_allowed_frame_qp_for_stream(
            ceiling_bps,
            resolution.width,
            resolution.height,
            self.is_window_stream,
        )
    }

    pub(crate) fn plan_frame(
        &self,
        dirty: Option<rc_types::Rect>,
        force_idr: bool,
    ) -> MotionQpPlan {
        let dirty_ratio = dirty_area_ratio(dirty, self.frame_pixels);
        let (next_streak, next_offset) = if force_idr
            || self.ceiling_bps <= Self::HIGH_BITRATE_THRESHOLD_BPS
            || dirty_ratio < Self::CALM_DIRTY_RATIO
        {
            (0, 0)
        } else if dirty_ratio >= Self::LARGE_MOTION_DIRTY_RATIO {
            let streak = self
                .large_motion_streak
                .saturating_add(1)
                .min(Self::LARGE_MOTION_STREAK_MIN);
            let offset = if streak >= Self::LARGE_MOTION_STREAK_MIN {
                Self::MOTION_QP_BOOST
            } else {
                self.active_offset
            };
            (streak, offset)
        } else {
            // [0.15, 0.30) 滞回带：清空连击计数，但保持已有 +0/+3 状态避免边界抽搐。
            (0, self.active_offset)
        };
        let target_qp = if next_offset != self.active_offset {
            Some(
                self.base_qp_for(self.ceiling_bps, self.resolution)
                    .saturating_add(next_offset),
            )
        } else {
            None
        };
        MotionQpPlan {
            target_qp,
            next_streak,
            next_offset,
        }
    }

    pub(crate) fn commit_frame(&mut self, plan: MotionQpPlan, applied: bool) {
        self.large_motion_streak = plan.next_streak;
        if applied || plan.target_qp.is_none() {
            self.active_offset = plan.next_offset;
        }
    }

    pub(crate) fn update_resolution(&mut self, resolution: rc_types::Resolution) {
        self.resolution = resolution;
        self.frame_pixels =
            u64::from(resolution.width.max(1)).saturating_mul(u64::from(resolution.height.max(1)));
    }

    pub(crate) fn sync_ceiling(&mut self, ceiling_bps: u32) {
        self.ceiling_bps = ceiling_bps.max(1);
        if self.ceiling_bps <= Self::HIGH_BITRATE_THRESHOLD_BPS {
            self.large_motion_streak = 0;
            self.active_offset = 0;
        }
    }

    pub(crate) fn reset_for_ceiling(&mut self, ceiling_bps: u32) {
        self.ceiling_bps = ceiling_bps.max(1);
        self.large_motion_streak = 0;
        self.active_offset = 0;
    }

    pub(crate) fn target_qp(&self) -> i32 {
        self.base_qp_for(self.ceiling_bps, self.resolution)
            .saturating_add(self.active_offset)
    }

    pub(crate) fn preview_target_qp_for_ceiling(&self, ceiling_bps: u32) -> i32 {
        self.preview_target_qp_for(ceiling_bps, self.resolution)
    }

    pub(crate) fn preview_target_qp_for(
        &self,
        ceiling_bps: u32,
        resolution: rc_types::Resolution,
    ) -> i32 {
        let c = ceiling_bps.max(1);
        let offset = if c <= Self::HIGH_BITRATE_THRESHOLD_BPS {
            0
        } else {
            self.active_offset
        };
        self.base_qp_for(c, resolution).saturating_add(offset)
    }

    #[cfg(test)]
    pub(crate) fn active_offset(&self) -> i32 {
        self.active_offset
    }
}

/// `set_bitrate` 在途延迟写属性上限：当硬件编码器正在流水线在途（`in_flight > 0`）时，
/// 推迟 `VTSessionSetProperty` 直到 `in_flight == 0` 间隙再下发，消除高达 17.8ms 的 AVE 管线同步排空卡顿；
/// 连续满载流下最多推迟 12 帧或 100ms 即强制落盘，避免码率下调饥饿。
#[cfg(target_os = "macos")]
pub(crate) const MAX_DEFERRED_BITRATE_FRAMES: u8 = 12;
#[cfg(target_os = "macos")]
pub(crate) const MAX_DEFERRED_BITRATE_AGE: Duration = Duration::from_millis(100);

#[cfg(target_os = "macos")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PendingBitrateUpdate {
    pub(crate) bps: u32,
    pub(crate) manual: bool,
    pub(crate) queued_at: Instant,
    pub(crate) deferred_frames: u8,
    pub(crate) retried_after_err: bool,
}

#[cfg(target_os = "macos")]
pub(crate) fn should_flush_pending_bitrate(
    pending: PendingBitrateUpdate,
    in_flight: usize,
    now: Instant,
    allow_deadline_force: bool,
) -> bool {
    if in_flight == 0 {
        return true;
    }
    if pending.retried_after_err || pending.manual {
        // 失败后的单次兜底重试与手动切码率均严禁在 `in_flight > 0` 期强写 VT 属性：
        // 手动切码率通过 `wants_idle_drain_for_pending_update()` 主动短排空至 `in_flight == 0` 再落盘，
        // 彻底避免冷启/高分在途期触发 Apple `VCPRateControlSession` 死锁或 AVE 停顿。
        return false;
    }
    allow_deadline_force
        && (pending.deferred_frames >= MAX_DEFERRED_BITRATE_FRAMES
            || now.saturating_duration_since(pending.queued_at) >= MAX_DEFERRED_BITRATE_AGE)
}

/// 判定异步编码循环是否应短暂暂停提交新帧，将当前 `in_flight > 0` 帧排空至 `0` 后再落盘挂起的码率更新。
#[cfg(target_os = "macos")]
pub(crate) fn should_request_idle_drain_for_bitrate(
    pending: PendingBitrateUpdate,
    in_flight: usize,
    now: Instant,
) -> bool {
    if in_flight == 0 || pending.retried_after_err {
        return false;
    }
    pending.manual
        || pending.deferred_frames >= MAX_DEFERRED_BITRATE_FRAMES
        || now.saturating_duration_since(pending.queued_at) >= MAX_DEFERRED_BITRATE_AGE
}

/// 判定内容自适应上浮码率（从静载衰减态回拉至高码率）在 `in_flight > 0` 期间是否应立即落盘：
/// 优先等待 `in_flight == 0` 间隙；若连续高刷运动导致在途帧持续非空超过 `MAX_DEFERRED_BITRATE_FRAMES`
/// （12 帧 ≈ 100ms @120fps），则允许单次强制落盘，防止整段拖拽/播放永久卡死在静载低码率下限。
#[cfg(target_os = "macos")]
pub(crate) fn should_apply_adaptive_attack(in_flight: usize, deferred_attack_frames: u8) -> bool {
    in_flight == 0 || deferred_attack_frames >= MAX_DEFERRED_BITRATE_FRAMES
}
