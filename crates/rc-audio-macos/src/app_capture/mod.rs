//! macOS 单应用双后端音频采集器（CoreAudio Process Tap 优先 + SCK 无缝回退）。
//!
//! # 架构与红队 M-P0-4 单点静音仲裁红线
//!
//! - **严禁在本模块调用 `macos_host_mute`**！本模块仅通过
//!   [`AudioCapture::is_hardware_tap_muting`] 向 `host_bridge` 诚实报告当前是否由
//!   CoreAudio Process Tap (`CATapMutedWhenTapped`) 硬件静音目标应用；
//! - **后端 1（macOS 14.2+ 且 `filter.mute_host == true`）**：动态加载并启用
//!   [`process_tap::ProcessTapEngine`]，利用 `CATapDescription` 进程级硬件静音仅静音被共享应用；
//! - **全零静音帧自动回退哨兵（M-P0-4）**：若 Process Tap 创建失败、权限被拒，或在目标应用
//!   活跃输出期间持续产出全零 PCM 帧达 `1.5s`（macOS 15 `kTCCServiceAudioCapture` 未授权特征），
//!   安全按序销毁 AggregateDevice → ProcessTap 并无缝回退至后端 2（SCK），同步将
//!   `is_hardware_tap_muting()` 置为 `false` 交由 `host_bridge` 仲裁；
//! - **后端 2（兜底：不静音 / macOS < 14.2 / Tap 不可用或回退）**：
//!   [`sck_app::SckAppAudioEngine`] 基于 `SCContentFilter::initWithDisplay_includingApplications_exceptingWindows`
//!   采集指定应用音频（2×2 @ 1fps，48kHz 立体声，复用屏幕录制 TCC 权限）；
//! - **统一 DSP 管线**：线性重采样至 48 kHz 立体声 `i16` + 20 ms 切块 + 纯数字静音门限
//!   （连续 > 8 帧峰值 `< 1.5e-5` 跳过编码发送）。
//!
//! 双后端单应用音频设计参考自 MIT 协议开源项目
//! [onekb/OpenUU](https://github.com/onekb/OpenUU)（`HostAudioStreamer.swift`,
//! `Copyright (c) 2026 onekb`）。

#![deny(missing_docs)]
#![deny(unsafe_code)]

pub(crate) mod hal_helpers;
mod process_tap;
mod sck_app;

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rc_audio::codec::{DEFAULT_CHANNELS, DEFAULT_SAMPLE_RATE, FRAME_DURATION_MS};
use rc_audio::{AppAudioFilter, AudioCapture, PcmFrame};

/// 采集帧有界队列上限（8 × 20ms = 160ms，超限丢弃最旧帧）。
const MAX_QUEUED_FRAMES: usize = 8;

/// 每 20ms 帧在 48 kHz 下的单声道采样数（`48000 / 50 = 960`）。
pub(crate) const FRAMES_PER_20MS_48K: usize = (DEFAULT_SAMPLE_RATE as usize) / 50;

/// 纯数字静音峰值阈值（`1.5e-5`，与 OpenUU 门限对齐）。
pub const SILENCE_PEAK_THRESHOLD: f32 = 1.5e-5;

/// 连续静音帧数超过该值（`> 8` 帧，即第 9 帧起）时跳过编码发送。
pub const SILENCE_STREAK_SKIP_AFTER: u32 = 8;

/// Process Tap 活跃期持续全零 PCM 触发自动回退 SCK 的时长阈值（1.5 秒，红队 M-P0-4）。
pub const ALL_ZERO_FALLBACK_THRESHOLD: Duration = Duration::from_millis(1_500);

/// 内部双后端PCM数据格式规范（与 CoreAudio `AudioStreamBasicDescription` 对应）。
#[derive(Debug, Clone, Copy)]
pub(crate) struct RawPcmSpec {
    pub(crate) sample_rate: f64,
    pub(crate) is_float: bool,
    pub(crate) is_signed_int: bool,
    pub(crate) is_non_interleaved: bool,
    pub(crate) is_big_endian: bool,
    pub(crate) channels: u32,
    pub(crate) bits_per_channel: u32,
}

/// 将浮点采样钳制并量化为有符号 16-bit PCM。
#[inline]
pub(crate) fn f32_to_i16(sample: f32) -> i16 {
    if !sample.is_finite() {
        return 0;
    }
    let clamped = sample.clamp(-1.0, 1.0);
    if clamped >= 1.0 {
        i16::MAX
    } else if clamped <= -1.0 {
        i16::MIN
    } else {
        (clamped * 32_767.0).round() as i16
    }
}

#[inline]
fn read_f32_bytes(bytes: [u8; 4], big_endian: bool) -> f32 {
    if big_endian {
        f32::from_be_bytes(bytes)
    } else {
        f32::from_ne_bytes(bytes)
    }
}

#[inline]
fn read_i16_bytes(bytes: [u8; 2], big_endian: bool) -> i16 {
    if big_endian {
        i16::from_be_bytes(bytes)
    } else {
        i16::from_ne_bytes(bytes)
    }
}

/// 将任意合法 CoreAudio PCM 缓冲区切片提取为归一化 `[-1.0, 1.0]` 的立体声浮点左右声道。
pub(crate) fn extract_stereo_f32_from_buffers(
    buffers: &[&[u8]],
    spec: RawPcmSpec,
    left_out: &mut Vec<f32>,
    right_out: &mut Vec<f32>,
) {
    extract_stereo_f32_impl(buffers, spec, left_out, right_out, true);
}

/// 实时音频回调专用零堆分配版本：仅写入预分配容量上限，绝不触发扩容分配。
pub(crate) fn extract_stereo_f32_from_buffers_no_alloc(
    buffers: &[&[u8]],
    spec: RawPcmSpec,
    left_out: &mut Vec<f32>,
    right_out: &mut Vec<f32>,
) {
    extract_stereo_f32_impl(buffers, spec, left_out, right_out, false);
}

fn extract_stereo_f32_impl(
    buffers: &[&[u8]],
    spec: RawPcmSpec,
    left_out: &mut Vec<f32>,
    right_out: &mut Vec<f32>,
    allow_grow: bool,
) {
    left_out.clear();
    right_out.clear();
    if buffers.is_empty() || spec.channels == 0 {
        return;
    }
    let cap_limit = if allow_grow {
        usize::MAX
    } else {
        left_out.capacity().min(right_out.capacity())
    };
    if cap_limit == 0 {
        return;
    }
    let non_interleaved = spec.is_non_interleaved || buffers.len() >= 2;

    if spec.is_float && spec.bits_per_channel == 32 {
        if non_interleaved {
            let b0 = buffers[0];
            let frames = (b0.len() / 4).min(cap_limit);
            if frames == 0 {
                return;
            }
            if allow_grow {
                left_out.reserve(frames);
                right_out.reserve(frames);
            }
            if buffers.len() >= 2 && buffers[1].len() / 4 >= frames {
                let b1 = buffers[1];
                for (l_b, r_b) in b0
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(b1.as_chunks::<4>().0)
                    .take(frames)
                {
                    left_out.push(read_f32_bytes(
                        [l_b[0], l_b[1], l_b[2], l_b[3]],
                        spec.is_big_endian,
                    ));
                    right_out.push(read_f32_bytes(
                        [r_b[0], r_b[1], r_b[2], r_b[3]],
                        spec.is_big_endian,
                    ));
                }
            } else {
                for l_b in b0.as_chunks::<4>().0.iter().take(frames) {
                    let s = read_f32_bytes([l_b[0], l_b[1], l_b[2], l_b[3]], spec.is_big_endian);
                    left_out.push(s);
                    right_out.push(s);
                }
            }
        } else {
            let data = buffers[0];
            let ch = spec.channels as usize;
            let frame_bytes = ch * 4;
            if frame_bytes == 0 {
                return;
            }
            let frames = (data.len() / frame_bytes).min(cap_limit);
            if frames == 0 {
                return;
            }
            if allow_grow {
                left_out.reserve(frames);
                right_out.reserve(frames);
            }
            for frame in data.chunks_exact(frame_bytes).take(frames) {
                let l =
                    read_f32_bytes([frame[0], frame[1], frame[2], frame[3]], spec.is_big_endian);
                let r = if ch >= 2 {
                    read_f32_bytes([frame[4], frame[5], frame[6], frame[7]], spec.is_big_endian)
                } else {
                    l
                };
                left_out.push(l);
                right_out.push(r);
            }
        }
    } else if !spec.is_float && spec.is_signed_int && spec.bits_per_channel == 16 {
        const SCALE: f32 = 1.0 / 32_768.0;
        if non_interleaved {
            let b0 = buffers[0];
            let frames = (b0.len() / 2).min(cap_limit);
            if frames == 0 {
                return;
            }
            if allow_grow {
                left_out.reserve(frames);
                right_out.reserve(frames);
            }
            if buffers.len() >= 2 && buffers[1].len() / 2 >= frames {
                let b1 = buffers[1];
                for (l_b, r_b) in b0
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .zip(b1.as_chunks::<2>().0)
                    .take(frames)
                {
                    left_out.push(
                        f32::from(read_i16_bytes([l_b[0], l_b[1]], spec.is_big_endian)) * SCALE,
                    );
                    right_out.push(
                        f32::from(read_i16_bytes([r_b[0], r_b[1]], spec.is_big_endian)) * SCALE,
                    );
                }
            } else {
                for l_b in b0.as_chunks::<2>().0.iter().take(frames) {
                    let s = f32::from(read_i16_bytes([l_b[0], l_b[1]], spec.is_big_endian)) * SCALE;
                    left_out.push(s);
                    right_out.push(s);
                }
            }
        } else {
            let data = buffers[0];
            let ch = spec.channels as usize;
            let frame_bytes = ch * 2;
            if frame_bytes == 0 {
                return;
            }
            let frames = (data.len() / frame_bytes).min(cap_limit);
            if frames == 0 {
                return;
            }
            if allow_grow {
                left_out.reserve(frames);
                right_out.reserve(frames);
            }
            for frame in data.chunks_exact(frame_bytes).take(frames) {
                let l = f32::from(read_i16_bytes([frame[0], frame[1]], spec.is_big_endian)) * SCALE;
                let r = if ch >= 2 {
                    f32::from(read_i16_bytes([frame[2], frame[3]], spec.is_big_endian)) * SCALE
                } else {
                    l
                };
                left_out.push(l);
                right_out.push(r);
            }
        }
    }
}

/// 匹配应用 Bundle ID（支持精确匹配、子 Helper 前缀 `app_id.` 与微信小程序/播放器别名）。
pub(crate) fn bundle_id_matches(candidate: &str, target_app_ids: &[String]) -> bool {
    if candidate.is_empty() || target_app_ids.is_empty() {
        return false;
    }
    let has_wechat = target_app_ids
        .iter()
        .any(|id| id.eq_ignore_ascii_case("com.tencent.xinWeChat"));
    if has_wechat {
        let lower = candidate.to_ascii_lowercase();
        if lower.contains("wechatappex")
            || lower.contains("weixinappex")
            || lower.contains("wechatplayer")
            || lower.contains("radiumwmpf")
            || lower.starts_with("com.tencent.weixin")
        {
            return true;
        }
    }
    target_app_ids.iter().any(|target| {
        !target.is_empty()
            && (candidate == target
                || (candidate.len() > target.len()
                    && candidate.starts_with(target.as_str())
                    && candidate.as_bytes()[target.len()] == b'.'))
    })
}

/// 解析 macOS `kern.osproductversion`（例如 `"14.2.1"`）判断是否 `>= (min_major, min_minor)`。
pub(crate) fn parse_macos_version_at_least(version: &str, min_major: u32, min_minor: u32) -> bool {
    let mut parts = version.trim().split('.');
    let Some(major) = parts.next().and_then(|s| s.parse::<u32>().ok()) else {
        return false;
    };
    let minor = parts
        .next()
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(0);
    (major, minor) >= (min_major, min_minor)
}

/// 全零静音帧自动回退哨兵（红队 M-P0-4）。
///
/// 当 macOS 15+ 未授予 `kTCCServiceAudioCapture` 权限时，CoreAudio Process Tap 不一定会返回
/// 错误码，而是持续产出全零 PCM；本状态机在目标应用活跃输出期间累计连续全零时长，一旦达到
/// [`ALL_ZERO_FALLBACK_THRESHOLD`]（1.5s）立即置位回退标志，交由外层销毁 Tap 并切换至 SCK。
#[derive(Debug, Default)]
pub(crate) struct AllZeroFallbackSentinel {
    seen_nonzero: bool,
    consecutive_zero_active: Duration,
    tripped: bool,
}

impl AllZeroFallbackSentinel {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// 观察一段来自 Process Tap 的音频块；返回 `true` 表示首次触发回退阈值。
    ///
    /// 一旦收到过非零采样（`seen_nonzero == true`），说明 Process Tap 已具备音频采集授权，
    /// 后续应用暂停播放产生的静音绝不再误触发 SCK 回退。
    pub(crate) fn observe(
        &mut self,
        peak: f32,
        chunk_duration: Duration,
        target_output_active: bool,
    ) -> bool {
        if self.tripped || self.seen_nonzero {
            return false;
        }
        if peak > 0.0 {
            self.seen_nonzero = true;
            self.consecutive_zero_active = Duration::ZERO;
            return false;
        }
        if !target_output_active {
            self.consecutive_zero_active = Duration::ZERO;
            return false;
        }
        self.consecutive_zero_active = self.consecutive_zero_active.saturating_add(chunk_duration);
        if self.consecutive_zero_active >= ALL_ZERO_FALLBACK_THRESHOLD {
            self.tripped = true;
            return true;
        }
        false
    }

    #[cfg(test)]
    pub(crate) fn is_tripped(&self) -> bool {
        self.tripped
    }

    pub(crate) fn seen_nonzero(&self) -> bool {
        self.seen_nonzero
    }
}

/// 48 kHz 立体声重采样 + 20ms 切块 + 纯数字静音门限（连续 > 8 帧 `< 1.5e-5` 跳过编码）。
pub(crate) struct AppAudioPipeline {
    pending_left: Vec<f32>,
    pending_right: Vec<f32>,
    resample_phase: f64,
    last_left: f32,
    last_right: f32,
    has_last_sample: bool,
    silent_frame_streak: u32,
    emitted_frames: u64,
    skipped_silent_frames: u64,
    frames: VecDeque<PcmFrame>,
    stopped: bool,
}

impl AppAudioPipeline {
    pub(crate) fn new() -> Self {
        Self {
            pending_left: Vec::with_capacity(FRAMES_PER_20MS_48K * 4),
            pending_right: Vec::with_capacity(FRAMES_PER_20MS_48K * 4),
            resample_phase: 0.0,
            last_left: 0.0,
            last_right: 0.0,
            has_last_sample: false,
            silent_frame_streak: 0,
            emitted_frames: 0,
            skipped_silent_frames: 0,
            frames: VecDeque::with_capacity(MAX_QUEUED_FRAMES),
            stopped: false,
        }
    }

    /// 切换底层采集后端（例如 Tap → SCK）时复位重采样相位与残留半帧。
    pub(crate) fn reset_resampler(&mut self) {
        self.pending_left.clear();
        self.pending_right.clear();
        self.resample_phase = 0.0;
        self.last_left = 0.0;
        self.last_right = 0.0;
        self.has_last_sample = false;
        self.silent_frame_streak = 0;
    }

    /// 推入一段任意采样率的立体声浮点音频，自动线性重采样至 48 kHz 并按 20ms 切块与静音门控。
    pub(crate) fn push_stereo_f32(
        &mut self,
        left: &[f32],
        right: &[f32],
        source_sample_rate: f64,
    ) -> usize {
        if self.stopped || left.is_empty() || left.len() != right.len() {
            return 0;
        }
        let target_sr = f64::from(DEFAULT_SAMPLE_RATE);
        if !source_sample_rate.is_finite()
            || (source_sample_rate - target_sr).abs() <= 1.0
            || source_sample_rate <= 1_000.0
        {
            self.pending_left.extend_from_slice(left);
            self.pending_right.extend_from_slice(right);
        } else {
            let step = source_sample_rate / target_sr;
            let count = left.len();
            if !self.has_last_sample {
                self.last_left = left[0];
                self.last_right = right[0];
                self.has_last_sample = true;
            }
            let mut pos = self.resample_phase;
            let count_f = count as f64;
            while pos < count_f {
                let floored = pos.floor();
                let idx = floored as usize;
                let frac = (pos - floored) as f32;
                let l0 = if idx == 0 {
                    self.last_left
                } else {
                    left[(idx - 1).min(count - 1)]
                };
                let r0 = if idx == 0 {
                    self.last_right
                } else {
                    right[(idx - 1).min(count - 1)]
                };
                let l1 = left[idx.min(count - 1)];
                let r1 = right[idx.min(count - 1)];
                self.pending_left.push(l0 + (l1 - l0) * frac);
                self.pending_right.push(r0 + (r1 - r0) * frac);
                pos += step;
            }
            self.resample_phase = pos - count_f;
            self.last_left = left[count - 1];
            self.last_right = right[count - 1];
        }

        // 防止消费停滞导致待处理缓冲无限膨胀。
        let max_pending = FRAMES_PER_20MS_48K * 16;
        if self.pending_left.len() > max_pending {
            let drop_count = self.pending_left.len() - FRAMES_PER_20MS_48K * 4;
            self.pending_left.drain(..drop_count);
            self.pending_right.drain(..drop_count);
        }

        let mut produced = 0usize;
        while self.pending_left.len() >= FRAMES_PER_20MS_48K {
            let mut peak = 0.0f32;
            for i in 0..FRAMES_PER_20MS_48K {
                let p = self.pending_left[i].abs().max(self.pending_right[i].abs());
                if p > peak {
                    peak = p;
                }
            }

            let timestamp_us =
                self.emitted_frames
                    .wrapping_mul(u64::from(FRAME_DURATION_MS) * 1_000) as u32;
            self.emitted_frames = self.emitted_frames.wrapping_add(1);

            if peak < SILENCE_PEAK_THRESHOLD {
                self.silent_frame_streak = self.silent_frame_streak.saturating_add(1);
                if self.silent_frame_streak > SILENCE_STREAK_SKIP_AFTER {
                    // 纯数字静音门限：连续 > 8 帧低于 1.5e-5 直接跳过编码与队列写入。
                    self.pending_left.drain(..FRAMES_PER_20MS_48K);
                    self.pending_right.drain(..FRAMES_PER_20MS_48K);
                    self.skipped_silent_frames = self.skipped_silent_frames.saturating_add(1);
                    continue;
                }
            } else {
                self.silent_frame_streak = 0;
            }

            let mut samples = Vec::with_capacity(FRAMES_PER_20MS_48K * 2);
            for i in 0..FRAMES_PER_20MS_48K {
                samples.push(f32_to_i16(self.pending_left[i]));
                samples.push(f32_to_i16(self.pending_right[i]));
            }
            self.pending_left.drain(..FRAMES_PER_20MS_48K);
            self.pending_right.drain(..FRAMES_PER_20MS_48K);

            if self.frames.len() >= MAX_QUEUED_FRAMES {
                self.frames.pop_front();
            }
            self.frames.push_back(PcmFrame {
                sample_rate: DEFAULT_SAMPLE_RATE,
                channels: DEFAULT_CHANNELS,
                timestamp_us,
                samples,
            });
            produced += 1;
        }

        produced
    }

    pub(crate) fn pop_frame(&mut self) -> Option<PcmFrame> {
        self.frames.pop_front()
    }

    pub(crate) fn mark_stopped(&mut self) {
        self.stopped = true;
        self.pending_left.clear();
        self.pending_right.clear();
        self.frames.clear();
    }

    #[cfg(test)]
    pub(crate) fn skipped_silent_frames(&self) -> u64 {
        self.skipped_silent_frames
    }
}

/// RT IOProc 零堆分配环形缓冲容量（32768 立体声帧 ≈ 682ms @ 48kHz）。
const RT_RING_CAPACITY_FRAMES: usize = 32_768;

/// 预分配固定容量的 RT 音频环形缓冲：写入路径零堆分配，溢满时丢弃最旧采样保留最新低延迟音频。
struct RtAudioRing {
    left: Vec<f32>,
    right: Vec<f32>,
    head: usize,
    len: usize,
    sample_rate: f64,
}

impl RtAudioRing {
    fn new() -> Self {
        Self {
            left: vec![0.0; RT_RING_CAPACITY_FRAMES],
            right: vec![0.0; RT_RING_CAPACITY_FRAMES],
            head: 0,
            len: 0,
            sample_rate: f64::from(DEFAULT_SAMPLE_RATE),
        }
    }

    fn clear(&mut self) {
        self.head = 0;
        self.len = 0;
    }

    fn push_no_alloc(&mut self, left: &[f32], right: &[f32], sample_rate: f64) {
        let cap = self.left.len();
        if cap == 0 || left.is_empty() || left.len() != right.len() {
            return;
        }
        let sr = if sample_rate.is_finite() && sample_rate > 1_000.0 {
            sample_rate
        } else {
            f64::from(DEFAULT_SAMPLE_RATE)
        };
        if (self.sample_rate - sr).abs() > 1.0 {
            self.clear();
            self.sample_rate = sr;
        }

        // 若单次块大于容量，仅保留最新 `cap` 帧。
        let (l_src, r_src) = if left.len() > cap {
            let skip = left.len() - cap;
            (&left[skip..], &right[skip..])
        } else {
            (left, right)
        };
        let n = l_src.len();
        if self.len + n > cap {
            let drop_n = self.len + n - cap;
            self.head = (self.head + drop_n) % cap;
            self.len -= drop_n;
        }
        let write_pos = (self.head + self.len) % cap;
        let first = n.min(cap - write_pos);
        self.left[write_pos..write_pos + first].copy_from_slice(&l_src[..first]);
        self.right[write_pos..write_pos + first].copy_from_slice(&r_src[..first]);
        if first < n {
            let rem = n - first;
            self.left[..rem].copy_from_slice(&l_src[first..]);
            self.right[..rem].copy_from_slice(&r_src[first..]);
        }
        self.len += n;
    }

    fn drain_into(&mut self, out_left: &mut Vec<f32>, out_right: &mut Vec<f32>) -> f64 {
        out_left.clear();
        out_right.clear();
        if self.len == 0 {
            return self.sample_rate;
        }
        let cap = self.left.len();
        let first = self.len.min(cap - self.head);
        out_left.extend_from_slice(&self.left[self.head..self.head + first]);
        out_right.extend_from_slice(&self.right[self.head..self.head + first]);
        if first < self.len {
            let rem = self.len - first;
            out_left.extend_from_slice(&self.left[..rem]);
            out_right.extend_from_slice(&self.right[..rem]);
        }
        self.clear();
        self.sample_rate
    }
}

/// 采集回调与消费端共享状态。
pub(crate) struct AppAudioShared {
    pipeline: Mutex<AppAudioPipeline>,
    sentinel: Mutex<AllZeroFallbackSentinel>,
    rt_ring: Mutex<RtAudioRing>,
    drain_scratch: Mutex<(Vec<f32>, Vec<f32>)>,
    /// RT 环形缓冲内当前已缓冲的立体声采样帧数（空帧跳过 `rt_ring` 加锁，零 RT 锁竞争）。
    rt_ring_buffered_frames: AtomicUsize,
    /// 重采样管线输出队列当前待取 PCM 帧数（空帧跳过 `pipeline` 加锁）。
    pipeline_queued_frames: AtomicUsize,
    /// `AllZeroFallbackSentinel` 是否已观测到首个非零音频采样（置位后停止 100ms HAL 输出活跃轮询）。
    sentinel_seen_nonzero: AtomicBool,
    hardware_tap_muting: AtomicBool,
    fallback_requested: AtomicBool,
    stopped: AtomicBool,
}

impl AppAudioShared {
    pub(crate) fn new() -> Self {
        Self {
            pipeline: Mutex::new(AppAudioPipeline::new()),
            sentinel: Mutex::new(AllZeroFallbackSentinel::new()),
            rt_ring: Mutex::new(RtAudioRing::new()),
            drain_scratch: Mutex::new((
                Vec::with_capacity(FRAMES_PER_20MS_48K * 4),
                Vec::with_capacity(FRAMES_PER_20MS_48K * 4),
            )),
            rt_ring_buffered_frames: AtomicUsize::new(0),
            pipeline_queued_frames: AtomicUsize::new(0),
            sentinel_seen_nonzero: AtomicBool::new(false),
            hardware_tap_muting: AtomicBool::new(false),
            fallback_requested: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
        }
    }

    /// 是否已从 Process Tap 收到非零音频（确认权限有效后无需再以 100ms 轮询 HAL 输出活跃态）。
    pub(crate) fn sentinel_seen_nonzero(&self) -> bool {
        self.sentinel_seen_nonzero.load(Ordering::Acquire)
    }

    /// 供 CoreAudio RT IOProc 调用的非阻塞零堆分配入口：
    /// 绝不阻塞锁（仅 `try_lock`，锁冲突即丢块），绝不触发堆分配。
    pub(crate) fn try_ingest_stereo_f32_rt(
        &self,
        left: &[f32],
        right: &[f32],
        source_sample_rate: f64,
        target_output_active: bool,
    ) -> bool {
        if self.stopped.load(Ordering::Acquire) || left.is_empty() || left.len() != right.len() {
            return false;
        }
        if !self.sentinel_seen_nonzero.load(Ordering::Acquire) {
            let mut peak = 0.0f32;
            for (&l, &r) in left.iter().zip(right.iter()) {
                let p = l.abs().max(r.abs());
                if p > peak {
                    peak = p;
                }
            }
            let effective_sr = if source_sample_rate > 1_000.0 && source_sample_rate.is_finite() {
                source_sample_rate
            } else {
                f64::from(DEFAULT_SAMPLE_RATE)
            };
            let chunk_us = ((left.len() as f64) * 1_000_000.0 / effective_sr).round() as u64;
            if let Ok(mut sentinel) = self.sentinel.try_lock() {
                if sentinel.observe(peak, Duration::from_micros(chunk_us), target_output_active) {
                    self.fallback_requested.store(true, Ordering::Release);
                }
                if sentinel.seen_nonzero() {
                    self.sentinel_seen_nonzero.store(true, Ordering::Release);
                }
            }
        }
        if let Ok(mut ring) = self.rt_ring.try_lock() {
            ring.push_no_alloc(left, right, source_sample_rate);
            self.rt_ring_buffered_frames
                .store(ring.len, Ordering::Release);
            true
        } else {
            false
        }
    }

    /// 在消费线程排空 RT 环形缓冲并喂入重采样管线（将所有重采样与 `PcmFrame` 分配隔离在非 RT 线程）。
    ///
    /// 无缓冲帧时通过 `AtomicUsize` 快路径直接返回，绝不锁定 `rt_ring` 与 CoreAudio RT IOProc 争抢锁。
    pub(crate) fn drain_rt_ring_to_pipeline(&self) {
        if self.stopped.load(Ordering::Acquire)
            || self.rt_ring_buffered_frames.load(Ordering::Acquire) == 0
        {
            return;
        }
        let mut scratch = self.drain_scratch.lock().unwrap_or_else(|e| e.into_inner());
        let (ref mut l_buf, ref mut r_buf) = *scratch;
        let sr = {
            let mut ring = self.rt_ring.lock().unwrap_or_else(|e| e.into_inner());
            let sr = ring.drain_into(l_buf, r_buf);
            self.rt_ring_buffered_frames
                .store(ring.len, Ordering::Release);
            sr
        };
        if !l_buf.is_empty() {
            let mut pipe = self.pipeline.lock().unwrap_or_else(|e| e.into_inner());
            let _ = pipe.push_stereo_f32(l_buf, r_buf, sr);
            self.pipeline_queued_frames
                .store(pipe.frames.len(), Ordering::Release);
        }
    }

    /// 供非 RT 后端（SCK）回调喂入立体声浮点音频块。
    pub(crate) fn ingest_stereo_f32(
        &self,
        left: &[f32],
        right: &[f32],
        source_sample_rate: f64,
        from_process_tap: bool,
        target_output_active: bool,
    ) {
        if self.stopped.load(Ordering::Acquire) || left.is_empty() || left.len() != right.len() {
            return;
        }
        if from_process_tap && !self.sentinel_seen_nonzero.load(Ordering::Acquire) {
            let mut peak = 0.0f32;
            for (&l, &r) in left.iter().zip(right.iter()) {
                let p = l.abs().max(r.abs());
                if p > peak {
                    peak = p;
                }
            }
            let effective_sr = if source_sample_rate > 1_000.0 && source_sample_rate.is_finite() {
                source_sample_rate
            } else {
                f64::from(DEFAULT_SAMPLE_RATE)
            };
            let chunk_us = ((left.len() as f64) * 1_000_000.0 / effective_sr).round() as u64;
            let mut sentinel = self.sentinel.lock().unwrap_or_else(|e| e.into_inner());
            if sentinel.observe(peak, Duration::from_micros(chunk_us), target_output_active) {
                self.fallback_requested.store(true, Ordering::Release);
            }
            if sentinel.seen_nonzero() {
                self.sentinel_seen_nonzero.store(true, Ordering::Release);
            }
        }
        let mut pipe = self.pipeline.lock().unwrap_or_else(|e| e.into_inner());
        let _ = pipe.push_stereo_f32(left, right, source_sample_rate);
        self.pipeline_queued_frames
            .store(pipe.frames.len(), Ordering::Release);
    }

    pub(crate) fn reset_audio_buffers(&self) {
        {
            let mut ring = self.rt_ring.lock().unwrap_or_else(|e| e.into_inner());
            ring.clear();
            self.rt_ring_buffered_frames.store(0, Ordering::Release);
        }
        let mut pipe = self.pipeline.lock().unwrap_or_else(|e| e.into_inner());
        pipe.reset_resampler();
    }

    pub(crate) fn mark_backend_stopped(&self) {
        self.stopped.store(true, Ordering::Release);
        self.hardware_tap_muting.store(false, Ordering::Release);
        {
            let mut ring = self.rt_ring.lock().unwrap_or_else(|e| e.into_inner());
            ring.clear();
            self.rt_ring_buffered_frames.store(0, Ordering::Release);
        }
        let mut pipe = self.pipeline.lock().unwrap_or_else(|e| e.into_inner());
        pipe.mark_stopped();
        self.pipeline_queued_frames.store(0, Ordering::Release);
    }
}

/// 后台异步回退状态槽（将 Tap 停机 `join()` 与 SCK 启动彻底移出 `try_recv_frame()` 媒体主循环）。
pub(crate) struct AsyncFallbackSlot<T> {
    rx: Receiver<Result<T, String>>,
    worker: Option<JoinHandle<()>>,
}

pub(crate) enum FallbackPoll<T> {
    Pending,
    Ready(T),
    Failed(String),
}

impl<T: Send + 'static> AsyncFallbackSlot<T> {
    pub(crate) fn spawn<F>(name: &str, work: F) -> Result<Self, String>
    where
        F: FnOnce() -> Result<T, String> + Send + 'static,
    {
        let (tx, rx) = mpsc::channel();
        let handle = thread::Builder::new()
            .name(name.to_string())
            .spawn(move || {
                let res = work();
                let _ = tx.send(res);
            })
            .map_err(|e| format!("failed to spawn async fallback worker: {e}"))?;
        Ok(Self {
            rx,
            worker: Some(handle),
        })
    }

    /// 非阻塞轮询回退结果（绝不调用 `join()` 或阻塞）。
    pub(crate) fn try_poll(&mut self) -> FallbackPoll<T> {
        match self.rx.try_recv() {
            Ok(Ok(val)) => FallbackPoll::Ready(val),
            Ok(Err(err)) => FallbackPoll::Failed(err),
            Err(TryRecvError::Empty) => FallbackPoll::Pending,
            Err(TryRecvError::Disconnected) => {
                FallbackPoll::Failed("async fallback worker exited unexpectedly".to_string())
            }
        }
    }

    /// 停机时等待后台回退线程退出，防止孤儿音频后端泄漏。
    pub(crate) fn join_on_stop(mut self) {
        drop(self.rx);
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

enum ActiveBackend {
    ProcessTap(process_tap::ProcessTapEngine),
    FallingBack(AsyncFallbackSlot<sck_app::SckAppAudioEngine>),
    Sck(sck_app::SckAppAudioEngine),
    Stopped,
}

/// macOS 单应用双后端音频采集器（实现 [`rc_audio::AudioCapture`]）。
///
/// - `filter.mute_host == true` 且 macOS >= 14.2 时优先启动 CoreAudio Process Tap
///   （`CATapMutedWhenTapped`），此时 [`AudioCapture::is_hardware_tap_muting`] 返回 `true`；
/// - Tap 启动失败、未授权、或活跃期连续 1.5s 输出全零帧时自动销毁 Tap 并无缝回退至 SCK，
///   `is_hardware_tap_muting()` 同步变为 `false`；
/// - 绝不调用 `macos_host_mute`，确保静音所有权唯一收口 `host_bridge`。
pub struct MacOsAppAudioCapture {
    filter: AppAudioFilter,
    shared: Arc<AppAudioShared>,
    backend: ActiveBackend,
    fell_back_to_sck: bool,
}

impl MacOsAppAudioCapture {
    /// 按给定 [`AppAudioFilter`] 启动单应用双后端音频采集。
    pub fn new(filter: &AppAudioFilter) -> Result<Self, String> {
        if filter.pids.is_empty() && filter.app_ids.is_empty() {
            return Err("AppAudioFilter must specify at least one pid or app_id".to_string());
        }

        let shared = Arc::new(AppAudioShared::new());
        if filter.mute_host && hal_helpers::is_process_tap_supported() {
            match process_tap::ProcessTapEngine::start(filter.clone(), Arc::clone(&shared)) {
                Ok(engine) => {
                    shared.hardware_tap_muting.store(true, Ordering::Release);
                    return Ok(Self {
                        filter: filter.clone(),
                        shared,
                        backend: ActiveBackend::ProcessTap(engine),
                        fell_back_to_sck: false,
                    });
                }
                Err(err) => {
                    eprintln!(
                        "[rc-audio-macos] Process Tap unavailable ({err}), falling back to SCK app audio"
                    );
                }
            }
        }

        shared.hardware_tap_muting.store(false, Ordering::Release);
        let sck = sck_app::SckAppAudioEngine::start(filter, Arc::clone(&shared))?;
        Ok(Self {
            filter: filter.clone(),
            shared,
            backend: ActiveBackend::Sck(sck),
            fell_back_to_sck: filter.mute_host,
        })
    }

    /// 当前是否正运行在 CoreAudio Process Tap 后端。
    #[must_use]
    pub fn is_using_process_tap(&self) -> bool {
        matches!(self.backend, ActiveBackend::ProcessTap(_))
    }

    /// 是否已从 CoreAudio Process Tap 自动回退至 SCK 后端。
    #[must_use]
    pub fn did_fallback_to_sck(&self) -> bool {
        self.fell_back_to_sck
    }

    fn start_async_fallback_to_sck(&mut self) {
        let prev = std::mem::replace(&mut self.backend, ActiveBackend::Stopped);
        let ActiveBackend::ProcessTap(mut tap) = prev else {
            self.backend = prev;
            return;
        };
        eprintln!(
            "[rc-audio-macos] Process Tap produced all-zero audio for >= 1.5s; scheduling async fallback to SCK"
        );
        // 立即释放硬件静音所有权标志并触发 Tap 后台线程非阻塞退出，绝不在媒体主循环同步 `join()`。
        self.shared
            .hardware_tap_muting
            .store(false, Ordering::Release);
        self.fell_back_to_sck = true;
        tap.request_stop_nonblocking();
        self.shared.reset_audio_buffers();

        let filter = self.filter.clone();
        let shared = Arc::clone(&self.shared);
        match AsyncFallbackSlot::spawn("rc-audio-sck-fallback", move || {
            // 严格先按序销毁 AggregateDevice → ProcessTap，再启动 SCK。
            tap.stop();
            if shared.stopped.load(Ordering::Acquire) {
                return Err("capture stopped during fallback".to_string());
            }
            shared.reset_audio_buffers();
            let mut sck = sck_app::SckAppAudioEngine::start(&filter, Arc::clone(&shared))?;
            if shared.stopped.load(Ordering::Acquire) {
                sck.stop();
                return Err("capture stopped during SCK fallback start".to_string());
            }
            Ok(sck)
        }) {
            Ok(slot) => {
                self.backend = ActiveBackend::FallingBack(slot);
            }
            Err(err) => {
                eprintln!("[rc-audio-macos] failed to spawn SCK fallback thread: {err}");
                self.shared.mark_backend_stopped();
                self.backend = ActiveBackend::Stopped;
            }
        }
    }

    fn poll_async_fallback(&mut self) {
        if let ActiveBackend::FallingBack(ref mut slot) = self.backend {
            match slot.try_poll() {
                FallbackPoll::Pending => {}
                FallbackPoll::Ready(sck) => {
                    self.backend = ActiveBackend::Sck(sck);
                }
                FallbackPoll::Failed(err) => {
                    if !self.shared.stopped.load(Ordering::Acquire) {
                        eprintln!("[rc-audio-macos] SCK fallback start failed: {err}");
                        self.shared.mark_backend_stopped();
                    }
                    self.backend = ActiveBackend::Stopped;
                }
            }
        }
    }
}

impl AudioCapture for MacOsAppAudioCapture {
    fn try_recv_frame(&mut self) -> Option<PcmFrame> {
        if self.shared.fallback_requested.swap(false, Ordering::AcqRel) {
            self.start_async_fallback_to_sck();
        }
        self.poll_async_fallback();
        self.shared.drain_rt_ring_to_pipeline();
        if self.shared.pipeline_queued_frames.load(Ordering::Acquire) == 0 {
            return None;
        }
        let mut pipe = self
            .shared
            .pipeline
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let frame = pipe.pop_frame();
        self.shared
            .pipeline_queued_frames
            .store(pipe.frames.len(), Ordering::Release);
        frame
    }

    fn sample_rate(&self) -> u32 {
        DEFAULT_SAMPLE_RATE
    }

    fn channels(&self) -> u8 {
        DEFAULT_CHANNELS
    }

    fn stop(&mut self) {
        self.shared.mark_backend_stopped();
        let prev = std::mem::replace(&mut self.backend, ActiveBackend::Stopped);
        match prev {
            ActiveBackend::ProcessTap(mut tap) => tap.stop(),
            ActiveBackend::FallingBack(slot) => slot.join_on_stop(),
            ActiveBackend::Sck(mut sck) => sck.stop(),
            ActiveBackend::Stopped => {}
        }
    }

    fn is_stopped(&self) -> bool {
        matches!(self.backend, ActiveBackend::Stopped)
            || self.shared.stopped.load(Ordering::Acquire)
    }

    fn is_hardware_tap_muting(&self) -> bool {
        !self.is_stopped()
            && matches!(self.backend, ActiveBackend::ProcessTap(_))
            && self.shared.hardware_tap_muting.load(Ordering::Acquire)
    }
}

impl Drop for MacOsAppAudioCapture {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests;
