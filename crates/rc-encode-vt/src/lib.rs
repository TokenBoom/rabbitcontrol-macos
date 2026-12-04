//! RabbitControl 的 VideoToolbox 硬件编码后端（任务卡 T12）。
//!
//! # 职责
//! 用 `VTCompressionSession` 实现 [`rc_encode::Encoder`]（H.264），
//! 吃 ScreenCaptureKit 交付的 [`FrameTexture::CVPixelBuffer`](rc_capture::FrameTexture::CVPixelBuffer)，
//! 产出 Annex-B 码流。
//!
//! # 零拷贝
//! 输入的 `CVPixelBuffer` **句柄直通** VideoToolbox：不 LockBaseAddress、
//! 不读 CPU 像素（坑 7：锁了才有 CPU 视图，零拷贝的前提就是不锁）。
//! 与 `rc-capture-macos` 同卡交付正是因为共享这条 GPU 路径。
//!
//! # 延迟红线（契约 E1–E6 的落点）
//! | 契约 | 落点 |
//! |---|---|
//! | E1（b_frames = 0） | 构造期 `EncoderConfig::validate` 拒绝 + `AllowFrameReordering = false` |
//! | E2（关 look-ahead / 2-pass） | `low_latency` 构造期强制 + `RealTime = true`（M6，未设时 VT 按文件转码优化，延迟 +20–40ms；VT 实时路径不存在 2-pass） |
//! | E3（输出零延迟） | `MaxFrameDelayCount = 0`；`flush` 恒返回空 |
//! | E4（输出序 == 输入序） | 会话内帧号单调，同步等待本帧输出，一进一出 |
//! | E5（超时不阻塞） | 预算 = `deadline_ts - 帧时间戳`（注入时间域），到点返回 `Error::Timeout`；迟到输出丢弃 + 下一帧强制 IDR 恢复（低延迟优先于完整） |
//! | E6（启动自检） | `new` 时编一帧假数据（内容未定义的 '420v' 缓冲）：结构校验（Annex-B / SPS+PPS / IDR）**并用 `VTDecompressionSession` 解码验证**，失败返回 `Err` |
//!
//! # 输出格式
//! VideoToolbox 的输出是 AVCC 风格（长度前缀 NAL、参数集在格式描述里，
//! SDK 无 Annex-B 开关），本 crate 在输出侧重排为 Annex-B（纯逻辑在
//! [`annexb`]，含 3/4 字节起始码直通防御），并在
//! `capabilities().bitstream_format` 里如实声明。
//!
//! 非 macOS 目标上本 crate 编译为空壳（仅保留纯逻辑模块），保证 workspace
//! 在任何平台都能构建与测试。

#![deny(missing_docs)]
#![deny(unsafe_code)]
#![deny(unsafe_op_in_unsafe_fn)]
// 每个 unsafe 块必须有 // SAFETY: 注释 —— 只对 ffi 模块有实际约束。
#![deny(clippy::undocumented_unsafe_blocks)]

/// AVCC → Annex-B 重排与 NAL 结构解析（纯函数，跨平台可测）。
///
/// 调用方只有 macOS 的 ffi 模块；非 macOS 空壳构建里它没有调用者但仍然
/// 编译 + 跑单测（保持纯逻辑在任何目标上可验证），因此容忍空壳的
/// dead_code 提示。
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) mod annexb;

#[cfg(target_os = "macos")]
pub(crate) mod ffi;

use rc_encode::{BitstreamFormat, EncoderCaps, EncoderConfig};
use rc_types::Resolution;

#[cfg(target_os = "macos")]
use std::fmt;
#[cfg(target_os = "macos")]
use std::sync::{Mutex, OnceLock};
#[cfg(target_os = "macos")]
use std::time::{Duration, Instant};

#[cfg(target_os = "macos")]
use rc_capture::{CapturedFrame, FrameTexture};
#[cfg(target_os = "macos")]
use rc_encode::{EncodedFrame, Encoder, Preset};
#[cfg(target_os = "macos")]
use rc_types::{Error, FrameKind, Result, Timestamp};

/// 查询指定编解码器在 VideoToolbox 硬件编码后端允许的最大单帧分辨率。
///
/// 与 [`VtEncoder`] 构造期校验及 `Encoder::capabilities().max_resolution` 共用唯一真源：
/// - `Codec::H264`：`4096×4096`
/// - `Codec::Hevc`：`8192×4320`
/// - `Codec::Av1`：`0×0`（Apple VideoToolbox 无 AV1 硬件编码器）
///
/// 纯只读跨平台查询，供调用方在构造采集与编码管线前统一夹紧目标分辨率，避免握手期触发
/// `Error::InvalidConfig` 硬失败。
pub fn max_resolution_for(codec: rc_encode::Codec) -> Resolution {
    match codec {
        // Apple Silicon HEVC 硬件编码支持 5K (5120x2880) / 8K；H.264 硬件编码上限为 4096x4096。
        rc_encode::Codec::Hevc => Resolution::new(8192, 4320),
        rc_encode::Codec::H264 => Resolution::new(4096, 4096),
        // Apple VideoToolbox 无 AV1 硬件编码器，绝不虚报硬件能力或分辨率上限。
        rc_encode::Codec::Av1 => Resolution::new(0, 0),
    }
}

/// 能力声明是配置的纯函数：任何平台（含无 GPU 的 CI）都可校验。
/// 调用方在 macOS 的 `VtEncoder` 里；空壳构建同样容忍无调用者。
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn caps_for(cfg: &EncoderConfig) -> EncoderCaps {
    let profiles: &'static [u8] = match cfg.codec {
        rc_encode::Codec::Hevc => &[1],   // HEVC Main
        rc_encode::Codec::H264 => &[100], // H.264 High Profile (CABAC + 8x8 DCT)
        rc_encode::Codec::Av1 => &[],
    };
    let max_resolution = max_resolution_for(cfg.codec);
    let hardware = matches!(cfg.codec, rc_encode::Codec::H264 | rc_encode::Codec::Hevc);
    let bitstream_format = match cfg.codec {
        // ffi 侧重排为 Annex-B（见模块文档「输出格式」）。
        rc_encode::Codec::H264 | rc_encode::Codec::Hevc => BitstreamFormat::AnnexB,
        rc_encode::Codec::Av1 => BitstreamFormat::Obu,
    };
    EncoderCaps {
        codec: cfg.codec,
        // 会话创建时显式要求硬件编码器（RequireHardwareAccelerated = true，
        // 见 ffi 模块），无硬件可用会在构造期失败而非静默落回软编。
        hardware,
        max_resolution,
        bitstream_format,
        profiles,
    }
}

/// 工厂：按配置创建 VideoToolbox 编码器（[`VtEncoder::new`] 的别名入口）。
///
/// ```no_run
/// # #[cfg(target_os = "macos")]
/// # fn main() -> rc_types::Result<()> {
/// use rc_encode::Encoder as _;
/// let cfg = rc_encode::EncoderConfig::default(); // 1080p60 低延迟 H.264
/// let mut enc = rc_encode_vt::new_encoder(cfg)?; // 含 E6 启动自检
/// assert!(enc.capabilities().hardware);
/// # Ok(())
/// # }
/// # #[cfg(not(target_os = "macos"))]
/// # fn main() {}
/// ```
#[cfg(target_os = "macos")]
pub fn new_encoder(config: EncoderConfig) -> Result<VtEncoder> {
    VtEncoder::new(config)
}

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

    /// 保证局部文本锐利度的最低码率底线（永不超过 `ceiling_bps`）。
    fn crisp_text_floor_bps(&self) -> u32 {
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
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MotionQpPlan {
    pub(crate) target_qp: Option<i32>,
    next_streak: u32,
    next_offset: i32,
}

/// Opt B1：高码率（`ceiling_bps > 14 Mbps`）持续大面积运动（`dirty_ratio >= 0.30` 连续 >= 4 帧）
/// 时把 `MinAllowedFrameQP` 上浮 `+3` 换取更稳定低复杂度帧间消耗；
/// 在 `force_idr`、冷静帧（`dirty_ratio < 0.15`）或码率降回 `<= 14 Mbps` 时 **1 帧立刻归零**。
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[derive(Debug, Clone)]
pub(crate) struct MotionAdaptiveQpController {
    frame_pixels: u64,
    ceiling_bps: u32,
    large_motion_streak: u32,
    active_offset: i32,
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
impl MotionAdaptiveQpController {
    const HIGH_BITRATE_THRESHOLD_BPS: u32 = 14_000_000;
    const LARGE_MOTION_DIRTY_RATIO: f64 = 0.30;
    const CALM_DIRTY_RATIO: f64 = 0.15;
    const LARGE_MOTION_STREAK_MIN: u32 = 4;
    const MOTION_QP_BOOST: i32 = 3;

    pub(crate) fn new(cfg: &EncoderConfig) -> Self {
        Self {
            frame_pixels: u64::from(cfg.resolution.width.max(1))
                .saturating_mul(u64::from(cfg.resolution.height.max(1))),
            ceiling_bps: cfg.bitrate_bps.max(1),
            large_motion_streak: 0,
            active_offset: 0,
        }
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
                ffi::min_allowed_frame_qp_for_ceiling(self.ceiling_bps).saturating_add(next_offset),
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
        ffi::min_allowed_frame_qp_for_ceiling(self.ceiling_bps).saturating_add(self.active_offset)
    }

    pub(crate) fn preview_target_qp_for_ceiling(&self, ceiling_bps: u32) -> i32 {
        let c = ceiling_bps.max(1);
        let offset = if c <= Self::HIGH_BITRATE_THRESHOLD_BPS {
            0
        } else {
            self.active_offset
        };
        ffi::min_allowed_frame_qp_for_ceiling(c).saturating_add(offset)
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
const MAX_DEFERRED_BITRATE_FRAMES: u8 = 12;
#[cfg(target_os = "macos")]
const MAX_DEFERRED_BITRATE_AGE: Duration = Duration::from_millis(100);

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

/// VideoToolbox 硬件视频编码器（H.264 High / HEVC Main，实现 [`Encoder`](rc_encode::Encoder)）。
///
/// - 只接受 [`FrameTexture::CVPixelBuffer`](rc_capture::FrameTexture::CVPixelBuffer)
///   输入（SCK 零拷贝路径）；CPU 帧请交给软件编码器（对称于
///   `FakeEncoder` 只接受 CPU 帧）；
/// - 会话属性在构造期逐条落死（M6/E1/E2/E3/无限 GOP/BT.709 VUI，见 crate 文档），
///   并通过 E6 启动自检；
/// - 关键帧按需产生：`force_idr` / `request_idr` / 首个正式帧；
///   无限 GOP 下不自动插关键帧。
#[cfg(target_os = "macos")]
pub struct VtEncoder {
    cfg: EncoderConfig,
    session: ffi::CompressionSession,
    rate_ctrl: ContentAdaptiveRateController,
    motion_qp: MotionAdaptiveQpController,
    /// `set_bitrate` 在 `in_flight > 0` 期间暂存的延迟写属性请求。
    pending_bitrate_update: Option<PendingBitrateUpdate>,
    /// 内容自适应上浮码率因 `in_flight > 0` 连续推迟的帧数（超过上限时强制落盘一次防饥饿）。
    deferred_attack_frames: u8,
    /// 本编码器已收到硬件回调完成的累计帧数（冷启首帧未完成前绝不在 `in_flight > 0` 强写 VT 属性）。
    completed_frames: u64,
    /// `request_idr` 置位，下一次成功编码消费。
    idr_requested: bool,
    /// 首个正式帧强制 IDR：E6 自检帧的输出不进管线（被丢弃），解码端
    /// 仍需要一个带 SPS/PPS 的 IDR 开场。
    first_frame_pending: bool,
}

#[cfg(target_os = "macos")]
impl fmt::Debug for VtEncoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // session 是不透明 FFI 句柄，不展开（打印指针地址无诊断价值）。
        f.debug_struct("VtEncoder")
            .field("cfg", &self.cfg)
            .field("idr_requested", &self.idr_requested)
            .field("first_frame_pending", &self.first_frame_pending)
            .finish_non_exhaustive()
    }
}

/// 真机基准实证（Apple M1 Pro）：
/// - `1080p@60` H.264 开启 `PrioritizeEncodingSpeedOverQuality = true` 把 P95/P99 从 `10.55/11.08ms` 降至 `6.33/6.84ms`（-40%）；
/// - `3024×1964@120` HEVC 显式传 `PrioritizeEncodingSpeedOverQuality = false` 会导致单帧编码翻倍
///   （直接 VT A/B 实测 `12.46ms → 20.20ms`；`rc-cli bench codec` `125.0fps → 67.6fps`）。
///
/// 因此对 H.264 与 HEVC 统一在 `Fastest | Fast | Balanced` 开启速度优先，仅 `HighQuality | Slowest` 传 `false`。
#[cfg(target_os = "macos")]
fn speed_over_quality_for(cfg: &EncoderConfig) -> bool {
    matches!(
        cfg.preset,
        Preset::Fastest | Preset::Fast | Preset::Balanced
    )
}

/// 进程级 E6 自检缓存键：按 `(codec, high_profile, llrc, speed_over_quality, width, height)`
/// 精确区分不同编码器规格与分辨率，消除同配置热重连时重复创建临时解码会话带来的 30–70ms 开销。
#[cfg(target_os = "macos")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct E6CacheKey {
    codec: rc_encode::Codec,
    high_profile: bool,
    llrc: bool,
    speed_over_quality: bool,
    width: u32,
    height: u32,
}

#[cfg(target_os = "macos")]
const MAX_E6_CACHE_ENTRIES: usize = 64;

#[cfg(target_os = "macos")]
static E6_VERIFIED_KEYS: OnceLock<Mutex<Vec<E6CacheKey>>> = OnceLock::new();

#[cfg(target_os = "macos")]
fn e6_cache_key(cfg: &EncoderConfig) -> E6CacheKey {
    let high_profile = cfg.codec == rc_encode::Codec::H264;
    E6CacheKey {
        codec: cfg.codec,
        high_profile,
        llrc: ffi::use_low_latency_rate_control(
            cfg.resolution.width,
            cfg.resolution.height,
            cfg.fps,
        ),
        speed_over_quality: speed_over_quality_for(cfg),
        width: cfg.resolution.width,
        height: cfg.resolution.height,
    }
}

#[cfg(target_os = "macos")]
fn e6_cache_contains(key: E6CacheKey) -> bool {
    let cache = E6_VERIFIED_KEYS.get_or_init(|| Mutex::new(Vec::new()));
    cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(&key)
}

#[cfg(target_os = "macos")]
fn e6_cache_insert(key: E6CacheKey) {
    let cache = E6_VERIFIED_KEYS.get_or_init(|| Mutex::new(Vec::new()));
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    if !guard.contains(&key) {
        if guard.len() >= MAX_E6_CACHE_ENTRIES {
            guard.remove(0);
        }
        guard.push(key);
    }
}

#[cfg(target_os = "macos")]
impl VtEncoder {
    /// 创建新 `CompressionSession`（用于构造期与全孤儿卡死后的有界会话重建）。
    fn create_session_from_cfg(cfg: &EncoderConfig) -> Result<ffi::CompressionSession> {
        let speed_over_quality = speed_over_quality_for(cfg);
        ffi::CompressionSession::new(&ffi::SessionParams {
            codec: cfg.codec,
            width: cfg.resolution.width,
            height: cfg.resolution.height,
            bitrate_bps: cfg.bitrate_bps,
            fps: cfg.fps,
            gop_len: cfg.gop_len,
            speed_over_quality,
        })
        .map_err(Error::Encoder)
    }

    /// 同步执行一次 `set_bitrate` 的 VT 属性写入与内部控制器状态提交。
    fn apply_bitrate_update_now(&mut self, bps: u32) -> Result<()> {
        let (next_active, need_vt_update) = self.rate_ctrl.plan_ceiling_change(bps);
        let target_qp = self.motion_qp.preview_target_qp_for_ceiling(bps);
        if need_vt_update || bps != self.cfg.bitrate_bps || target_qp != self.motion_qp.target_qp()
        {
            self.session
                .set_bitrate_with_ceiling_and_qp(next_active, bps, target_qp)
                .map_err(Error::Encoder)?;
        }
        self.cfg.bitrate_bps = bps;
        self.rate_ctrl.commit_ceiling_change(bps, next_active);
        self.motion_qp.sync_ceiling(bps);
        self.deferred_attack_frames = 0;
        Ok(())
    }

    /// 同步执行一次手动 `set_bitrate_manual` 的 VT 属性写入与控制器重置（仅在 `in_flight == 0` 调用）。
    fn apply_manual_bitrate_update_now(&mut self, bps: u32) -> Result<()> {
        let target_qp = ffi::min_allowed_frame_qp_for_ceiling(bps);
        let matches_live = bps == self.cfg.bitrate_bps
            && self.rate_ctrl.active_bps() == bps
            && target_qp == self.motion_qp.target_qp();
        if !matches_live {
            self.session
                .set_bitrate_with_ceiling(bps, bps)
                .map_err(Error::Encoder)?;
        }
        self.cfg.bitrate_bps = bps;
        self.rate_ctrl.reset_manual_ceiling(bps);
        self.motion_qp.reset_for_ceiling(bps);
        self.deferred_attack_frames = 0;
        Ok(())
    }

    /// 在 `in_flight == 0` 间隙或超过有界推迟上限（12 帧 / 100ms）时应用暂存的 `set_bitrate` 更新。
    fn maybe_apply_pending_bitrate(
        &mut self,
        count_deferred_frame: bool,
        allow_deadline_force: bool,
    ) {
        let Some(mut pending) = self.pending_bitrate_update else {
            return;
        };
        let in_flight = self.session.in_flight_count();
        let force_allowed = allow_deadline_force && self.completed_frames > 0;
        if should_flush_pending_bitrate(pending, in_flight, Instant::now(), force_allowed) {
            self.pending_bitrate_update = None;
            let res = if pending.manual {
                self.apply_manual_bitrate_update_now(pending.bps)
            } else {
                self.apply_bitrate_update_now(pending.bps)
            };
            if let Err(err) = res {
                eprintln!(
                    "[rc-encode-vt] deferred set_bitrate({}, manual={}) failed: {err}",
                    pending.bps, pending.manual
                );
                if !pending.retried_after_err {
                    pending.retried_after_err = true;
                    self.pending_bitrate_update = Some(pending);
                }
            }
        } else if count_deferred_frame {
            pending.deferred_frames = pending.deferred_frames.saturating_add(1);
            self.pending_bitrate_update = Some(pending);
        }
    }

    /// 全部异步在途槽位均被超时未归还的孤儿帧占满时，安全销毁旧会话（`Invalidate` + `CFRelease`
    /// 释放全部旧守卫）并原地重建新会话，同时置位 `idr_requested` 以新关键帧恢复。
    fn rebuild_session_for_wedged_orphans(&mut self) -> Result<()> {
        let pending = self.pending_bitrate_update;
        let mut next_cfg = self.cfg;
        if let Some(p) = pending {
            next_cfg.bitrate_bps = p.bps;
        }
        // 先成功创建新会话，再提交任何 pending/cfg/rate_ctrl/motion_qp 状态变更，防止失败时状态与旧硬件会话脱节。
        let mut fresh = Self::create_session_from_cfg(&next_cfg)?;
        let (ceiling_bps, avg_bps, target_qp) = if let Some(p) = pending {
            if p.manual {
                (p.bps, p.bps, ffi::min_allowed_frame_qp_for_ceiling(p.bps))
            } else {
                let (next_active, _) = self.rate_ctrl.plan_ceiling_change(p.bps);
                let qp = self.motion_qp.preview_target_qp_for_ceiling(p.bps);
                (p.bps, next_active, qp)
            }
        } else {
            let c = self.rate_ctrl.ceiling_bps();
            (
                c,
                self.rate_ctrl.active_bps(),
                self.motion_qp.preview_target_qp_for_ceiling(c),
            )
        };
        let default_qp = ffi::min_allowed_frame_qp_for_ceiling(ceiling_bps);
        if ceiling_bps != next_cfg.bitrate_bps || avg_bps != ceiling_bps || target_qp != default_qp
        {
            let _ = fresh.set_bitrate_with_ceiling_and_qp(avg_bps, ceiling_bps, target_qp);
        }
        if let Some(p) = pending {
            self.pending_bitrate_update = None;
            self.cfg.bitrate_bps = p.bps;
            if p.manual {
                self.rate_ctrl.reset_manual_ceiling(p.bps);
                self.motion_qp.reset_for_ceiling(p.bps);
            } else {
                self.rate_ctrl.commit_ceiling_change(p.bps, avg_bps);
                self.motion_qp.sync_ceiling(p.bps);
            }
        }
        self.session = fresh;
        self.idr_requested = true;
        Ok(())
    }

    /// 当长会话累计帧数逼近 `3 × ExpectedFrameRate` 高时钟窗口上限且当前完全空闲（零在途帧、零孤儿帧）时，
    /// 尽力原地重建会话以刷新 Apple AVE 高时钟窗口；重建失败则推迟 600 帧后重试，绝不中断编码或每帧重试风暴。
    fn maybe_refresh_session_for_ave_boost(&mut self) {
        if self.session.needs_boost_refresh()
            && self.session.in_flight_count() == 0
            && !self.session.has_orphaned()
        {
            if let Err(err) = self.rebuild_session_for_wedged_orphans() {
                eprintln!("[rc-encode-vt] AVE boost refresh rebuild skipped: {err}");
                self.session.defer_boost_refresh(600);
            }
        }
    }

    /// 创建编码器：配置校验 → 建会话（属性逐条落死）→ E6 启动自检（同进程按配置键缓存）。
    ///
    /// 任何一步失败都返回 `Err`（花屏问题在构造期暴露，而不是运行期）。
    pub fn new(cfg: EncoderConfig) -> Result<Self> {
        validate_supported(&cfg)?;
        let session = Self::create_session_from_cfg(&cfg)?;
        let rate_ctrl = ContentAdaptiveRateController::new(&cfg);
        let motion_qp = MotionAdaptiveQpController::new(&cfg);
        let mut encoder = Self {
            cfg,
            session,
            rate_ctrl,
            motion_qp,
            pending_bitrate_update: None,
            deferred_attack_frames: 0,
            completed_frames: 0,
            idr_requested: false,
            first_frame_pending: true,
        };
        let cache_key = e6_cache_key(&cfg);
        if !e6_cache_contains(cache_key) {
            encoder.self_check()?;
            e6_cache_insert(cache_key);
        }
        Ok(encoder)
    }

    /// E6 启动自检：编一帧假数据（内容未定义的 '420v' 缓冲，无需初始化
    /// 像素——会话可用性不依赖画面内容），先验证输出结构，再用
    /// `VTDecompressionSession` 把这帧**真解码回来**（契约 §7.2 E6 的
    /// 原文：「编一帧假数据并解码验证」）。
    ///
    /// 两层校验各挡一类故障：结构校验（Annex-B 可解析、含 SPS/PPS、是
    /// IDR）暴露「会话建立但产出不可解析码流」；解码验证暴露「码流形态
    /// 对但内容解不回来」（参数集与 slice 不匹配、码流损坏）——花屏类
    /// 问题因此在构造期报 `Err`，而不是上线后由远端用户看到。
    fn self_check(&mut self) -> Result<()> {
        let buffer = ffi::make_pixel_buffer(self.cfg.resolution.width, self.cfg.resolution.height)
            .map_err(Error::Encoder)?;
        let output = self
            .session
            .encode(0, buffer.as_opaque_ptr(), true, Duration::from_millis(500))
            .map_err(|e| Error::Encoder(format!("E6 启动自检（编码一帧假数据）失败: {e}")))?;
        let is_hevc = match self.cfg.codec {
            rc_encode::Codec::Hevc => true,
            rc_encode::Codec::H264 => false,
            rc_encode::Codec::Av1 => {
                return Err(Error::InvalidConfig(
                    "rc-encode-vt 不支持 AV1 硬件编码（Apple VideoToolbox 仅支持 H.264 与 HEVC/H.265）"
                        .to_string(),
                ));
            }
        };
        if !output.keyframe
            || !annexb::has_parameter_sets_for(is_hevc, &output.data)
            || annexb::nal_unit_types_for(is_hevc, &output.data).is_empty()
        {
            return Err(Error::Encoder(format!(
                "E6 启动自检失败（{:?}）：输出（{} 字节）不是带参数集的 Annex-B IDR",
                self.cfg.codec,
                output.data.len()
            )));
        }
        ffi::decode_verify_annexb_for(
            self.cfg.codec,
            &output.data,
            self.cfg.resolution.width,
            self.cfg.resolution.height,
            Duration::from_secs(2),
        )
        .map_err(|e| Error::Encoder(format!("E6 启动自检（解码验证）失败: {e}")))?;
        Ok(())
    }
}

/// 构造期配置校验：先跑抽象层校验（E1/E2 与基本项），再补本后端的
/// 支持范围。全部在触碰任何 FFI 之前完成。
#[cfg(target_os = "macos")]
fn validate_supported(cfg: &EncoderConfig) -> Result<()> {
    cfg.validate()?;
    match cfg.codec {
        rc_encode::Codec::H264 | rc_encode::Codec::Hevc => {}
        rc_encode::Codec::Av1 => {
            return Err(Error::InvalidConfig(format!(
                "rc-encode-vt 不支持 AV1 硬件编码（Apple VideoToolbox 仅支持 H.264 与 HEVC/H.265，配置的是 {}）",
                cfg.codec.as_str()
            )));
        }
    }
    if !cfg.resolution.is_even() {
        return Err(Error::InvalidConfig(format!(
            "rc-encode-vt: 分辨率必须为偶数（YUV 4:2:0），当前 {}x{}；请先 Resolution::to_even",
            cfg.resolution.width, cfg.resolution.height
        )));
    }
    let max = caps_for(cfg).max_resolution;
    if cfg.resolution.width > max.width || cfg.resolution.height > max.height {
        return Err(Error::InvalidConfig(format!(
            "rc-encode-vt: 分辨率 {}x{} 超过硬件编码上限 {}x{}",
            cfg.resolution.width, cfg.resolution.height, max.width, max.height
        )));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
impl VtEncoder {
    /// 校验输入帧携带有效的 `CVPixelBuffer` 且尺寸与配置匹配（M9 防线）。
    fn validate_cv_pixel_buffer(&self, frame: &CapturedFrame) -> Result<*mut std::ffi::c_void> {
        let buffer = match &frame.texture {
            FrameTexture::CVPixelBuffer(ptr) => *ptr,
            _ => {
                return Err(Error::InvalidFrame(
                    "rc-encode-vt 只接受 FrameTexture::CVPixelBuffer（SCK → VT 零拷贝路径）；CPU 帧请交给软件编码器"
                        .to_string(),
                ))
            }
        };
        if buffer.is_null() {
            return Err(Error::InvalidFrame("CVPixelBuffer 句柄为空".to_string()));
        }
        let (width, height) = ffi::pixel_buffer_dimensions(buffer);
        if width != self.cfg.resolution.width || height != self.cfg.resolution.height {
            return Err(Error::InvalidFrame(format!(
                "CVPixelBuffer {}x{} != 编码配置 {}x{}（M9：Retina 应先下采样到逻辑分辨率）",
                width, height, self.cfg.resolution.width, self.cfg.resolution.height
            )));
        }
        Ok(buffer)
    }

    /// 先规划内容自适应码率与 Opt B1 运动自适应 QP 变更，仅在 FFI 写入成功后提交控制器状态。
    ///
    /// 真机实测（Apple M1 Pro `1512×982@120 H.264` & `3024×1964@120 HEVC`）：
    /// 异步流水线在途（`in_flight > 0`）期间调用 `VTSessionSetProperty` 写入 `AverageBitRate`
    /// 或 `MinAllowedFrameQP` 会同步阻塞 **`3.0–5.5 ms`** 排空硬件编码管线，导致编码输出
    /// `1% Low` 从 `81–85 fps` 暴跌至 `50.5–60.0 fps`（且 3K HEVC P50 延迟抬升 `+8.4 ms`）。
    ///
    /// 因此：
    /// - 仅在 `in_flight == 0`（空闲/低频静载间隙）允许内容自适应码率向下衰减，运动满载期零写属性；
    /// - `fps >= 90` 高刷流禁用运行期动态 QP 抖动（`fps < 90` 亦仅在 `in_flight == 0` 切换），
    ///   同时保留「静载衰减后遇大变动/IDR 一次性即时回拉至 `ceiling_bps`」的零模糊恢复能力。
    fn apply_content_adaptive_bitrate(
        &mut self,
        dirty: Option<rc_types::Rect>,
        frame_ts_us: u32,
        force_idr: bool,
        in_flight: usize,
    ) {
        if self.pending_bitrate_update.is_some() {
            // 新码率上限仍在等待 `in_flight == 0` 间隙落盘：本帧禁止基于旧上限发起同步 VT 写属性，
            // 防止既触发在途管线排空卡顿又短暂越过待生效的 BWE 码率上限。
            return;
        }
        let allow_decay = in_flight == 0;
        let plan = self
            .rate_ctrl
            .plan_frame_change(dirty, frame_ts_us, force_idr, allow_decay);
        let applied = if let Some(next_bps) = plan.next_bps {
            if !should_apply_adaptive_attack(in_flight, self.deferred_attack_frames) {
                // 异步流水线在途（in_flight > 0）优先推迟同步 VTSessionSetProperty 避开 3–5.5ms AVE 阻塞；
                // 仅当连续高刷运动超过有界上限（12 帧 ≈ 100ms）才强制落盘一次，杜绝永久卡死在静载低码率下限。
                self.deferred_attack_frames = self.deferred_attack_frames.saturating_add(1);
                false
            } else {
                self.deferred_attack_frames = 0;
                match self.session.set_average_bitrate_only(next_bps) {
                    Ok(()) => true,
                    Err(err) => {
                        eprintln!(
                            "[rc-encode-vt] dynamic AverageBitRate({next_bps}) failed: {err}"
                        );
                        false
                    }
                }
            }
        } else {
            self.deferred_attack_frames = 0;
            true
        };
        self.rate_ctrl.commit_frame_change(plan, applied);

        if self.cfg.fps < 90 {
            let qp_plan = self.motion_qp.plan_frame(dirty, force_idr);
            // `in_flight > 0` 时禁止向上抬升 QP 触发同步写属性停顿，但始终允许平静帧清空连击计数，
            // 以及在 `force_idr` / 冷静帧需要 1 帧回落（`next_offset < active_offset`）时立即归零恢复清晰度。
            let is_downward_reset = qp_plan.next_offset < self.motion_qp.active_offset;
            let qp_applied = match qp_plan.target_qp {
                Some(target_qp)
                    if allow_dynamic_motion_qp(self.cfg.fps, in_flight) || is_downward_reset =>
                {
                    self.session.set_min_allowed_frame_qp_value(target_qp)
                }
                Some(_) => false,
                None => true,
            };
            self.motion_qp.commit_frame(qp_plan, qp_applied);
        }
    }
}

/// 判定当前帧是否允许触发运行期动态 `MinAllowedFrameQP` 切换：
/// 高刷流（`fps >= 90`）与存在在途硬件编码帧（`in_flight > 0`）时禁止写属性，避免 3–5.5ms 管线同步卡顿。
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) const fn allow_dynamic_motion_qp(fps: u32, in_flight: usize) -> bool {
    fps < 90 && in_flight == 0
}

#[cfg(target_os = "macos")]
impl Encoder for VtEncoder {
    fn encode(
        &mut self,
        frame: &CapturedFrame,
        force_idr: bool,
        deadline_ts: Timestamp,
    ) -> Result<EncodedFrame> {
        // 零拷贝路径：只接受 CVPixelBuffer 句柄（SCK 交付形态）。
        let buffer = self.validate_cv_pixel_buffer(frame)?;

        // E5：预算 = deadline_ts - 帧时间戳（同一注入时间域），从进入本函数
        // 起算。帧时间戳是内容变化时刻，早于调用时刻的部分计入预算，因此
        // 实际等待可能略长于调用方预期的剩余时间——完成时刻按注入时间域
        // 估算（encode_done_ts），这是契约允许的模型（见 rc-encode 文档）。
        let budget_us = deadline_ts.0.saturating_sub(frame.timestamp.0);
        if budget_us == 0 {
            // 已到截止：立即超时，不进 FFI。
            return Err(Error::Timeout(Duration::ZERO));
        }

        self.session.reap_orphaned_callbacks();
        self.maybe_refresh_session_for_ave_boost();
        let force = force_idr || self.idr_requested || self.first_frame_pending;
        self.maybe_apply_pending_bitrate(true, true);
        self.apply_content_adaptive_bitrate(frame.dirty, frame.timestamp.0, force, 0);
        let started = Instant::now();
        let output = match self.session.encode(
            frame.timestamp.0,
            buffer,
            force,
            Duration::from_micros(u64::from(budget_us)),
        ) {
            Ok(output) => output,
            Err(ffi::EncodeError::Timeout) => {
                // 丢帧恢复：迟到输出即弃（不缓冲，E3），请求下一帧强制 IDR
                // 重建参考链——低延迟优先于完整。
                self.idr_requested = true;
                return Err(Error::Timeout(started.elapsed()));
            }
            Err(ffi::EncodeError::Dropped) => {
                // 参考链语义（与 Timeout 分支的刻意对比）：
                // - Dropped：编码器**没有编这帧**——输入被丢，编码器内部
                //   与解码端的参考链均无损，下一帧照常 P 帧即可，因此
                //   **不**置 idr_requested（置了会让下一帧无谓地变 IDR）。
                // - Timeout：输出已产生但迟到被弃 → 解码端缺这一帧、
                //   参考链真断 → 必须置 idr_requested 重建参考（现状不动）。
                // RealTime 过载丢帧在高帧率逼近硬编吞吐上限时是预期瞬态
                // （1080p×120 实测 VT 吞吐 ≈105–108fps < 120fps），
                // 用非致命变体上报：管线丢帧继续（P7），不拆会话。
                return Err(Error::EncoderDroppedFrame {
                    msg: "VideoToolbox 丢弃了本帧（RealTime 过载）".to_string(),
                });
            }
            Err(ffi::EncodeError::ReferenceBroken) => {
                self.idr_requested = true;
                return Err(Error::EncoderDroppedFrame {
                    msg: "VideoToolbox 拦截了前驱已超时的带毒帧，等待 IDR 重建参考链".to_string(),
                });
            }
            Err(ffi::EncodeError::Failed(msg)) => return Err(Error::Encoder(msg)),
        };
        self.first_frame_pending = false;
        self.completed_frames = self.completed_frames.saturating_add(1);
        // force 已随本帧提交，IDR 请求已消费。
        self.idr_requested = false;
        let elapsed_us = u32::try_from(started.elapsed().as_micros()).unwrap_or(u32::MAX);
        Ok(EncodedFrame {
            data: output.data,
            kind: if output.keyframe {
                FrameKind::Idr
            } else {
                FrameKind::P
            },
            is_keyframe: output.keyframe,
            encode_done_ts: Timestamp(frame.timestamp.0.saturating_add(elapsed_us)),
        })
    }

    fn capabilities(&self) -> EncoderCaps {
        caps_for(&self.cfg)
    }

    fn set_bitrate(&mut self, bps: u32) -> Result<()> {
        if bps == 0 {
            return Err(Error::InvalidConfig(
                "rc-encode-vt: bitrate must be > 0".to_string(),
            ));
        }
        if self.session.in_flight_count() == 0 {
            self.pending_bitrate_update = None;
            return self.apply_bitrate_update_now(bps);
        }
        // 在途期间避免触发同步 `VTSessionSetProperty` 排空 AVE 管线（30M->24M 实测可达 17.8ms 卡顿）：
        // 若目标码率与当前生效态及待下发态完全一致则跳过；否则暂存并在 `in_flight == 0` 间隙或有界上限内落盘。
        let (next_active, need_vt_update) = self.rate_ctrl.plan_ceiling_change(bps);
        let target_qp = self.motion_qp.preview_target_qp_for_ceiling(bps);
        let matches_live = !need_vt_update
            && bps == self.cfg.bitrate_bps
            && target_qp == self.motion_qp.target_qp()
            && next_active == self.rate_ctrl.active_bps();
        if matches_live {
            self.pending_bitrate_update = None;
            return Ok(());
        }
        let queued_at = self
            .pending_bitrate_update
            .map_or_else(Instant::now, |p| p.queued_at);
        let deferred_frames = self.pending_bitrate_update.map_or(0, |p| p.deferred_frames);
        self.pending_bitrate_update = Some(PendingBitrateUpdate {
            bps,
            manual: false,
            queued_at,
            deferred_frames,
            retried_after_err: false,
        });
        Ok(())
    }

    fn set_bitrate_manual(&mut self, bps: u32) -> Result<()> {
        if bps == 0 {
            return Err(Error::InvalidConfig(
                "rc-encode-vt: bitrate must be > 0".to_string(),
            ));
        }
        let target_qp = ffi::min_allowed_frame_qp_for_ceiling(bps);
        let matches_live = bps == self.cfg.bitrate_bps
            && self.rate_ctrl.active_bps() == bps
            && target_qp == self.motion_qp.target_qp();
        if matches_live {
            self.pending_bitrate_update = None;
            self.rate_ctrl.reset_manual_ceiling(bps);
            self.motion_qp.reset_for_ceiling(bps);
            self.deferred_attack_frames = 0;
            return Ok(());
        }
        if self.session.in_flight_count() == 0 {
            self.pending_bitrate_update = None;
            return self.apply_manual_bitrate_update_now(bps);
        }
        // 在途期严禁直接同步调用 `VTSessionSetProperty`（3024×1964@60 冷启实测会引发 Apple
        // `VCPRateControlSession` 死锁或 150ms Invalidate 超时）；交由 `wants_idle_drain_for_pending_update()`
        // 排空在途帧至 `in_flight == 0` 后无感落盘。
        let queued_at = self
            .pending_bitrate_update
            .map_or_else(Instant::now, |p| p.queued_at);
        let deferred_frames = self.pending_bitrate_update.map_or(0, |p| p.deferred_frames);
        self.pending_bitrate_update = Some(PendingBitrateUpdate {
            bps,
            manual: true,
            queued_at,
            deferred_frames,
            retried_after_err: false,
        });
        Ok(())
    }

    fn request_idr(&mut self) {
        self.idr_requested = true;
    }

    fn flush(&mut self) -> Result<Vec<EncodedFrame>> {
        // E3：零输出延迟——会话内没有待取的帧；超时被丢弃的帧不在此复活
        //（丢弃帧的恢复手段是下一帧强制 IDR，不是补发）。
        Ok(Vec::new())
    }

    fn supports_pipelined_encode(&self) -> bool {
        true
    }

    fn submit_encode(
        &mut self,
        token: u64,
        frame: &CapturedFrame,
        force_idr: bool,
        deadline_ts: Timestamp,
    ) -> Result<()> {
        let buffer = self.validate_cv_pixel_buffer(frame)?;
        let budget_us = deadline_ts.0.saturating_sub(frame.timestamp.0);
        if budget_us == 0 {
            return Err(Error::Timeout(Duration::ZERO));
        }
        if !self.session.can_submit() {
            if self.session.all_slots_orphaned() {
                // 所有在途槽位已沦为永久未回调孤儿帧：安全 Invalidate 并重建会话释放资源守卫。
                self.rebuild_session_for_wedged_orphans()?;
            } else {
                return Err(Error::Encoder(
                    "pipelined in_flight limit reached".to_string(),
                ));
            }
        }
        self.maybe_refresh_session_for_ave_boost();
        let force = force_idr || self.idr_requested || self.first_frame_pending;
        self.maybe_apply_pending_bitrate(true, true);
        let in_flight = self.session.in_flight_count();
        self.apply_content_adaptive_bitrate(frame.dirty, frame.timestamp.0, force, in_flight);
        self.session
            .submit_encode(
                token,
                frame.timestamp.0,
                buffer,
                force,
                budget_us,
                frame.resource_guard.clone(),
            )
            .map_err(|e| match e {
                ffi::EncodeError::Timeout => Error::Timeout(Duration::ZERO),
                ffi::EncodeError::Dropped => Error::EncoderDroppedFrame {
                    msg: "VideoToolbox 丢弃了本帧（RealTime 过载）".to_string(),
                },
                ffi::EncodeError::ReferenceBroken => Error::EncoderDroppedFrame {
                    msg: "VideoToolbox 拦截了前驱已超时的带毒在途帧，等待 IDR 重建参考链"
                        .to_string(),
                },
                ffi::EncodeError::Failed(msg) => Error::Encoder(msg),
            })?;
        self.first_frame_pending = false;
        self.idr_requested = false;
        Ok(())
    }

    fn recv_encoded(&mut self, timeout: Duration) -> Result<Option<(u64, Result<EncodedFrame>)>> {
        let Some(out) = self.session.recv_encoded(timeout) else {
            self.maybe_apply_pending_bitrate(false, false);
            return Ok(None);
        };
        self.completed_frames = self.completed_frames.saturating_add(1);
        // 仅当刚收完一帧后在途彻底归零时落盘延迟的 `set_bitrate`（禁止在 `in_flight > 0` 时强刷拖慢已完成帧交付）。
        self.maybe_apply_pending_bitrate(false, false);
        let token = out.token;
        let frame_res = match out.result {
            Ok(encoded) => {
                // 若提交时要求强插 IDR 但编码器产出的不是关键帧，保留 IDR 请求由下一帧补足。
                if out.requested_idr && !encoded.keyframe {
                    self.idr_requested = true;
                }
                let elapsed_us =
                    u32::try_from(out.started.elapsed().as_micros()).unwrap_or(u32::MAX);
                Ok(EncodedFrame {
                    data: encoded.data,
                    kind: if encoded.keyframe {
                        FrameKind::Idr
                    } else {
                        FrameKind::P
                    },
                    is_keyframe: encoded.keyframe,
                    encode_done_ts: Timestamp(out.frame_ts.saturating_add(elapsed_us)),
                })
            }
            // RealTime 过载丢帧：普通 P 帧不置 idr_requested 避免无谓插关键帧；
            // 但若被丢弃的恰好是一张请求强制 IDR 的帧，必须补回 idr_requested 防止恢复/开场丢失 IDR。
            Err(ffi::EncodeError::Dropped) => {
                if out.requested_idr {
                    self.idr_requested = true;
                }
                Err(Error::EncoderDroppedFrame {
                    msg: "VideoToolbox 丢弃了本帧（RealTime 过载）".to_string(),
                })
            }
            // 上游看门狗超时丢弃前驱帧后，屏蔽已在途的带毒非关键帧，不发往对端解码器。
            Err(ffi::EncodeError::ReferenceBroken) => {
                if out.requested_idr {
                    self.idr_requested = true;
                }
                Err(Error::EncoderDroppedFrame {
                    msg: "VideoToolbox 拦截了前驱已超时的带毒在途帧，等待 IDR 重建参考链"
                        .to_string(),
                })
            }
            Err(ffi::EncodeError::Failed(msg)) => {
                if out.requested_idr {
                    self.idr_requested = true;
                }
                Err(Error::Encoder(msg))
            }
            Err(ffi::EncodeError::Timeout) => {
                self.idr_requested = true;
                Err(Error::Timeout(out.started.elapsed()))
            }
        };
        Ok(Some((token, frame_res)))
    }

    fn in_flight_count(&self) -> usize {
        self.session.in_flight_count()
    }

    fn wants_idle_drain_for_pending_update(&self) -> bool {
        self.pending_bitrate_update.is_some_and(|pending| {
            should_request_idle_drain_for_bitrate(
                pending,
                self.session.in_flight_count(),
                Instant::now(),
            )
        })
    }
}

#[cfg(test)]
mod tests;
