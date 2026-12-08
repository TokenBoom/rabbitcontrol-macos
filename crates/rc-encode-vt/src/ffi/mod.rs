//! VideoToolbox 的 FFI 边界。
//!
//! 本 crate 的**全部 `unsafe` 都集中在这个模块**：
//! - `VTCompressionSession` 的 C API（Create / SetProperty / EncodeFrame /
//!   PrepareToEncodeFrames / Invalidate）在这里声明与包装；
//! - 压缩输出回调（`VTCompressionOutputCallback`）在这里定义：只做
//!   retain + 投递邮箱，不做重活；
//! - `CMSampleBuffer` 的提取（CMBlockBuffer 拷出字节、格式描述里的
//!   SPS/PPS）与 AVCC → Annex-B 的重排在等待线程上完成；
//! - `VTDecompressionSession` 的 C API（E6 启动自检的解码验证，
//!   [`decode_verify_annexb_for`]）：把自检帧真解码回来，而不是只看结构。
//!
//! 对外（`lib.rs`）只暴露安全的包装类型与函数。
//!
//! # 关键落死项（构造期逐条设置，失败即 Err）
//! | 契约 | 属性 |
//! |---|---|
//! | 硬件路径 | 编码器规格 `kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder = true`（显式要求硬件编码器；null 规格下 VT 只是「优先硬件」，落回软编会在构造期变成失败而不是静默上线） |
//! | 低延迟码控 | 编码器规格 `kVTVideoEncoderSpecification_EnableLowLatencyRateControl`：当 `fps < 90 && width * height <= LLRC_MAX_PIXELS`（`2_600_000` 像素）时为 `true`（与 `RealTime`、`ExpectedFrameRate`、`PrioritizeEncodingSpeedOverQuality` 构成 Apple 官方低延迟 4 件套，维持 1080p/1200p@60fps 及以下路径不变）；当 `fps >= 90` 或像素数超过 `2.6M px`（HiDPI/QHD/3K/4K）时设为 `false`（M1 Pro `1512x982@120` 30s loopback 实测 LLRC=`true` 约 3s 后跌至 ~84fps、LLRC=`false` 且保持 `RealTime=true` 时稳态 **118.0fps**；`3024×1964@60` HEVC 实测 LLRC=`true` 仅 `Sync P50=20.58ms (49.1fps)` / `Pipe2=36.09ms (54.7fps)`，LLRC=`false` 且保持 `RealTime=true` 时可达 `Sync P50=12.55ms` / `Pipe2=17.07ms (113.9fps)`） |
//! | M6 / E2 | `kVTCompressionPropertyKey_RealTime = true`（未设时 VT 按文件转码优化，缓冲 20–40ms；同时关掉 look-ahead 类优化。VT 无独立 2-pass 开关，实时路径不存在 2-pass） |
//! | E1 | `kVTCompressionPropertyKey_AllowFrameReordering = false`（禁 B 帧/重排） |
//! | E3 | `kVTCompressionPropertyKey_MaxFrameDelayCount = 0`（输出零延迟） |
//! | 无限 GOP | `gop_len == 0` 经 [`vt_keyframe_interval_params`] 映射为 `kVTCompressionPropertyKey_MaxKeyFrameInterval = i32::MAX`（VT 中 `0` 语义是「由编码器自决」，而非禁用自动关键帧）+ `MaxKeyFrameIntervalDuration = 0.0`（无时长上限），按需 IDR 走 `kVTEncodeFrameOptionKey_ForceKeyFrame` |
//! | 编码挡位 | `kVTCompressionPropertyKey_ProfileLevel` = `HEVC_Main_AutoLevel` / `H264_High_AutoLevel`（CABAC + 8×8 DCT） |
//! | 感知 QP 与空间 AQ | 运行期 `dlsym` 注入 `MinAllowedFrameQP`（`<=40M` 设 `24` 控带宽，`>40M` 设 `18`）并在 `!low_latency_rc` 下关闭 macOS 15+ `SpatialAdaptiveQPLevel`（消除 3K@120 ~11ms 空间预分析延迟） |
//!
//! # 输出格式说明
//! SDK 头文件（VTCompressionProperties.h 等）**没有** Annex-B 输出开关：
//! VT 的压缩输出是 AVCC 风格（长度前缀 NAL + 参数集在格式描述里），
//! 因此输出侧由本模块重排为 Annex-B（转换逻辑在 [`crate::annexb`]，
//! 纯函数、有单测），并在 `EncoderCaps::bitstream_format` 里声明 Annex-B。
//! 解码验证方向相反：Annex-B 重排回 AVCC + 从参数集建
//! `CMVideoFormatDescription`，交给 `VTDecompressionSession` 真解码。

// 见模块文档：本模块是 crate 内唯一允许 unsafe 的地方。
#![allow(unsafe_code)]

mod decode_verify;
mod raw;
mod session_config;

use std::any::Any;
use std::collections::{HashMap, VecDeque};
use std::ffi::{c_int, c_void};
use std::fmt;
use std::ptr::NonNull;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use objc2_core_foundation::{CFDictionary, CFRetained};
#[cfg(test)]
use objc2_core_media::CMTime;
use objc2_core_media::{
    CMFormatDescription, CMSampleBuffer, CMVideoFormatDescriptionGetH264ParameterSetAtIndex,
    CMVideoFormatDescriptionGetHEVCParameterSetAtIndex,
};

use crate::annexb;

pub(crate) use decode_verify::decode_verify_annexb_for;
#[allow(unused_imports)]
pub(crate) use raw::{
    make_pixel_buffer, pixel_buffer_dimensions, OSStatus, TestPixelBuffer, PIXEL_FORMAT_420V,
};
#[cfg(test)]
pub(crate) use raw::{optional_min_allowed_frame_qp_key, optional_spatial_adaptive_qp_level_key};
#[allow(unused_imports)]
pub(crate) use session_config::{
    boost_refresh_frame_limit, data_rate_limits_bytes_per_sec, min_allowed_frame_qp_for_ceiling,
    min_allowed_frame_qp_for_stream, pipelined_in_flight_limit, probe_hardware_hevc_encode_raw,
    use_low_latency_rate_control, vt_keyframe_interval_params, MonotonicVfrPts, SessionParams,
    VtKeyframeInterval, LLRC_MAX_PIXELS, MAX_PTS_DT_LLRC_US, MIN_PTS_DT_US, PTS_TIMESCALE_US,
    VT_AVE_BOOST_EXPECTED_FPS_LADDER,
};

use raw::{lock, promote_thread_qos_once, CallbackState, Shared, CMTIME_INVALID};
#[cfg(test)]
use raw::{vt_output_callback, SharedState, VtKey, K_VTENCODE_INFO_FRAME_DROPPED};
use session_config::{pipelined_in_flight_deadline, PipelinedTracker};
#[cfg(test)]
use session_config::{pop_expired_in_flight_front, PIPELINED_IN_FLIGHT_WATCHDOG};

// ─────────────────────────────────────────────────────────────────────────────
// 对 lib.rs 暴露的类型
// ─────────────────────────────────────────────────────────────────────────────

/// 一次编码的输出（Annex-B 码流）。
pub(crate) struct EncodedOutput {
    /// Annex-B 字节流（IDR 帧内联 SPS/PPS）。
    pub data: Vec<u8>,
    /// 是否关键帧（码流里存在 IDR slice，type 5）。
    pub keyframe: bool,
}

/// 编码失败原因（lib.rs 映射到 rc_types::Error）。
#[derive(Debug)]
pub(crate) enum EncodeError {
    /// 等到截止时间仍无输出（E5）。
    Timeout,
    /// 编码器丢弃了本帧（RealTime 过载）。
    Dropped,
    /// 前驱在途帧已超时丢弃，本旧在途非关键帧已带毒，编码侧拦截不发送。
    ReferenceBroken,
    /// VideoToolbox 报错（会话/提取失败）。
    Failed(String),
}

impl fmt::Display for EncodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EncodeError::Timeout => write!(f, "等待压缩输出超时"),
            EncodeError::Dropped => write!(f, "编码器丢弃了本帧（RealTime 过载）"),
            EncodeError::ReferenceBroken => {
                write!(f, "前驱帧已超时，拦截带毒在途帧等待 IDR 重建参考链")
            }
            EncodeError::Failed(msg) => write!(f, "{msg}"),
        }
    }
}

/// 异步流水线单帧提交元数据：保活 SCK `resource_guard` 直到回调输出提取/丢弃或孤儿回收。
struct InFlightMeta {
    submit_id: usize,
    token: u64,
    frame_ts: u32,
    started: Instant,
    deadline: Instant,
    requested_idr: bool,
    _resource_guard: Option<Arc<dyn Any + Send + Sync>>,
}

/// 异步流水线单帧输出。
pub(crate) struct PipelinedOutput {
    pub token: u64,
    pub frame_ts: u32,
    pub started: Instant,
    pub requested_idr: bool,
    pub result: Result<EncodedOutput, EncodeError>,
}

/// 一个配置好的 `VTCompressionSession`。
///
/// `Send`：随 `VtEncoder`（`Encoder: Send`）跨线程**移交所有权**；所有
/// 访问都发生在持有 `&mut self` 的单一线程上，CF 对象的 retain/release
/// 本身线程安全。
pub(crate) struct CompressionSession {
    /// +1 的会话引用（VTCompressionSessionCreate 返回）。Drop 前必须先
    /// Invalidate（Apple 文档要求），见 [`CompressionSession::drop`]。
    session: NonNull<c_void>,
    /// 异步流水线在途追踪器（活跃在途帧、超时孤儿守卫、参考链恢复屏障）。
    tracker: PipelinedTracker,
    /// 已到达但因前序提交尚未回调而暂存的乱序回调（按 `submit_id` 索引），
    /// 保证 `recv_encoded` 严格按提交顺序（HEVC 解码依赖序）交付输出。
    ready_callbacks: HashMap<usize, CallbackState>,
    /// 单调非零提交 ID（通过 `source_frame_refcon` 区分同步/异步回调）。
    next_submit_id: usize,
    /// 回调邮箱。必须排在 session 之后：字段按声明逆序释放，Arc 在
    /// CFRelease(session) 之后才 drop。
    shared: Arc<Shared>,
    /// 预构造并复用的 `ForceKeyFrame = true` 帧选项字典（消除每次 IDR 堆分配）。
    force_keyframe_dict: CFRetained<CFDictionary>,
    /// 缓存的 AVCC/HVCC 长度前缀字节数（默认 4，仅在 IDR 或回退路径刷新，P 帧免查格式描述）。
    cached_length_size: usize,
    /// 单调真实帧时间戳 PTS 跟踪器（微秒 timescale `1_000_000`，支持 VFR 节拍与 71.6min 回绕/饱和防线）。
    pts_tracker: MonotonicVfrPts,
    /// 当前会话是否为 HEVC 编码。
    is_hevc: bool,
    /// 最近一次生效的 `AverageBitRate`。
    last_bitrate_bps: u32,
    /// 最近一次生效的硬峰值上限基准 `ceiling_bps`（`DataRateLimits` 始终锚定峰值天花板，不被内容自适应短时衰减收紧）。
    last_ceiling_bps: u32,
    /// 最近一次生效的 `MinAllowedFrameQP` 档位（与 `last_ceiling_bps` 各自独立跟踪，避免某一项被拒绝导致状态错位）。
    last_min_qp: i32,
    /// 本会话已成功提交给 VT 的累计帧数（用于逼近 `3 × ExpectedFrameRate` 悬崖前在空闲边界无感刷新会话）。
    encoded_frames: u64,
    /// 触发长会话高时钟刷新的帧数阈值（`LLRC=true` 或未启用高时钟提示时为 `None`）。
    boost_refresh_frame_limit: Option<u64>,
    /// 非连续 `CMBlockBuffer` 时的可复用提取暂存区（常规连续缓冲走零拷贝切片）。
    extract_scratch: Vec<u8>,
}

// SAFETY: 见类型文档：所有权随 VtEncoder 移动，无并发访问；回调线程只经
// Shared（已声明 Send + Sync）触碰数据。
unsafe impl Send for CompressionSession {}

impl CompressionSession {
    /// 若存在已触发看门狗超时、等待 VT 迟到回调归还的孤儿帧，则顺手回收其已完成回调与守卫。
    pub(crate) fn reap_orphaned_callbacks(&mut self) {
        if !self.tracker.has_orphaned() {
            return;
        }
        let mut guard = lock(&self.shared.state);
        guard
            .pipelined
            .retain(|(submit_id, _)| !self.tracker.reap_orphan(*submit_id));
        drop(guard);
        self.ready_callbacks
            .retain(|&submit_id, _| !self.tracker.reap_orphan(submit_id));
    }

    /// 异步流水线当前是否仍有空余硬件在途槽位可提交（计入尚未回调归还的超时孤儿帧）。
    pub(crate) fn can_submit(&mut self) -> bool {
        self.reap_orphaned_callbacks();
        self.tracker.can_submit()
    }

    /// 全部在途槽位均被未归还的超时孤儿帧占满（需要销毁并重建硬件编码会话释放资源）。
    pub(crate) fn all_slots_orphaned(&mut self) -> bool {
        self.reap_orphaned_callbacks();
        self.tracker.all_slots_orphaned()
    }

    /// 是否存在尚未回调归还的超时孤儿帧。
    pub(crate) fn has_orphaned(&self) -> bool {
        self.tracker.has_orphaned()
    }

    /// 弹出本会话全部尚未收割的在途 token（资源守卫保留至旧会话 `Invalidate` 完毕）。
    pub(crate) fn drain_remaining_tokens(&mut self) -> Vec<u64> {
        self.tracker.drain_remaining_tokens()
    }

    /// 本会话累计帧数是否已逼近 `3 × ExpectedFrameRate` 高时钟窗口上限，应在空闲边界重建会话刷新窗口。
    pub(crate) fn needs_boost_refresh(&self) -> bool {
        self.boost_refresh_frame_limit
            .is_some_and(|limit| self.encoded_frames >= limit)
    }

    /// 当长会话刷新重建失败时推迟重试阈值，避免后续每帧重复触发重量级会话创建风暴。
    pub(crate) fn defer_boost_refresh(&mut self, delta_frames: u64) {
        if self.boost_refresh_frame_limit.is_some() {
            self.boost_refresh_frame_limit =
                Some(self.encoded_frames.saturating_add(delta_frames.max(1)));
        }
    }

    /// 编码一帧：CVPixelBuffer **零拷贝**直通 VT，等待输出最多 `wait`。
    ///
    /// - 不 LockBaseAddress、不读 CPU 像素：GPU 缓冲直接交给编码器；
    /// - `force_idr`：本帧强制关键帧（`kVTEncodeFrameOptionKey_ForceKeyFrame`）；
    /// - E5：等到 `wait` 截止仍无输出返回 [`EncodeError::Timeout`]，绝不无限阻塞。
    pub(crate) fn encode(
        &mut self,
        frame_ts_us: u32,
        buffer: *mut c_void,
        force_idr: bool,
        wait: Duration,
    ) -> Result<EncodedOutput, EncodeError> {
        promote_thread_qos_once();
        // 清空上一帧的迟到输出（超时丢弃策略：迟到帧弃用，调用方已请求 IDR 恢复）。
        {
            let mut guard = lock(&self.shared.state);
            if !matches!(guard.sync, CallbackState::Empty) {
                guard.sync = CallbackState::Empty;
            }
        }

        // 复用会话级 ForceKeyFrame 不可变帧选项字典（零每帧 CFDictionary 分配）。
        let props_ptr = if force_idr {
            &*self.force_keyframe_dict as *const CFDictionary as *const c_void
        } else {
            std::ptr::null()
        };

        let (pts, next_pts_state) = self
            .pts_tracker
            .peek(frame_ts_us)
            .map_err(EncodeError::Failed)?;
        let mut info_flags: u32 = 0;
        // SAFETY: 会话由本包装拥有；buffer 句柄经 lib.rs 校验非空且在
        // FrameTexture 存活窗口内（同步等待输出，不会越窗口使用）；
        // props_ptr 为 null 或指向栈上存活的 CFDictionary；info_flags_out
        // 是合法可写出参。零拷贝：不 LockBaseAddress，直接交 GPU 缓冲。
        let status = unsafe {
            raw::VTCompressionSessionEncodeFrame(
                self.session.as_ptr(),
                buffer,
                pts,
                CMTIME_INVALID,
                props_ptr,
                std::ptr::null_mut(),
                std::ptr::addr_of_mut!(info_flags),
            )
        };
        if status != 0 {
            return Err(EncodeError::Failed(format!(
                "VTCompressionSessionEncodeFrame 失败: OSStatus {status}"
            )));
        }
        #[cfg(test)]
        latency_diag::mark_submitted();
        self.pts_tracker = next_pts_state;
        self.encoded_frames = self.encoded_frames.saturating_add(1);

        // 有界等待输出（E5）。
        let deadline = Instant::now()
            .checked_add(wait)
            .unwrap_or_else(|| Instant::now() + Duration::from_secs(1));
        let mut guard = lock(&self.shared.state);
        loop {
            match std::mem::replace(&mut guard.sync, CallbackState::Empty) {
                CallbackState::Empty => {}
                CallbackState::Ready(sample) => {
                    drop(guard);
                    #[cfg(test)]
                    latency_diag::mark_woken();
                    let out = self.extract(sample);
                    #[cfg(test)]
                    latency_diag::mark_returned();
                    return out;
                }
                CallbackState::Failed(status) => {
                    drop(guard);
                    return Err(EncodeError::Failed(format!(
                        "VideoToolbox 输出携带错误状态: OSStatus {status}"
                    )));
                }
                CallbackState::Dropped => {
                    drop(guard);
                    return Err(EncodeError::Dropped);
                }
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(EncodeError::Timeout);
            }
            let (next_guard, _) = self
                .shared
                .cond
                .wait_timeout(guard, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            guard = next_guard;
        }
    }

    /// 当前异步流水线活跃在途帧数。
    pub(crate) fn in_flight_count(&self) -> usize {
        self.tracker.active_len()
    }

    /// 异步流水线提交一帧到 VTCompressionSession（非阻塞，立刻返回）。
    ///
    /// 调用方传入 `resource_guard` 保活底层 SCK `CVPixelBuffer` 直到对应回调真正完成
    /// 或会话销毁；硬件在途总数（活跃 + 未归还孤儿帧）严格受限于 `max_in_flight`。
    pub(crate) fn submit_encode(
        &mut self,
        token: u64,
        frame_ts: u32,
        buffer: *mut c_void,
        force_idr: bool,
        budget_us: u32,
        resource_guard: Option<Arc<dyn Any + Send + Sync>>,
    ) -> Result<(), EncodeError> {
        self.reap_orphaned_callbacks();
        if !self.tracker.can_submit() {
            return Err(EncodeError::Failed(format!(
                "pipelined in_flight limit ({}) reached",
                self.tracker.max_in_flight()
            )));
        }
        promote_thread_qos_once();
        let props_ptr = if force_idr {
            &*self.force_keyframe_dict as *const CFDictionary as *const c_void
        } else {
            std::ptr::null()
        };

        let submit_id = self.next_submit_id;
        self.next_submit_id = submit_id.wrapping_add(1);
        if self.next_submit_id == 0 {
            self.next_submit_id = 1;
        }

        let (pts, next_pts_state) = self
            .pts_tracker
            .peek(frame_ts)
            .map_err(EncodeError::Failed)?;
        let mut info_flags: u32 = 0;
        let started = Instant::now();
        // SAFETY: 会话由本包装拥有；buffer 句柄经 lib.rs 校验非空且由
        // resource_guard 保活直到回调完成（含超时孤儿迟到回调）或会话销毁；
        // props_ptr 为 null 或指向栈上存活的 CFDictionary；source_frame_refcon
        // 为非零 submit_id（整数标签，回调不解引用）；info_flags_out 是合法出参。
        let status = unsafe {
            raw::VTCompressionSessionEncodeFrame(
                self.session.as_ptr(),
                buffer,
                pts,
                CMTIME_INVALID,
                props_ptr,
                submit_id as *mut c_void,
                std::ptr::addr_of_mut!(info_flags),
            )
        };
        if status != 0 {
            let mut guard = lock(&self.shared.state);
            guard.pipelined.retain(|(id, _)| *id != submit_id);
            return Err(EncodeError::Failed(format!(
                "VTCompressionSessionEncodeFrame 失败: OSStatus {status}"
            )));
        }
        #[cfg(test)]
        latency_diag::mark_submitted();
        self.pts_tracker = next_pts_state;
        self.encoded_frames = self.encoded_frames.saturating_add(1);
        // 已进入硬件编码器的帧不可取消，使用不低于看门狗下限的截止时间，
        // 避免拿短促的编码前调度预算误杀正常慢帧而斩断参考帧链。
        let frame_deadline = pipelined_in_flight_deadline(started, budget_us);
        self.tracker.push(InFlightMeta {
            submit_id,
            token,
            frame_ts,
            started,
            deadline: frame_deadline,
            requested_idr: force_idr,
            _resource_guard: resource_guard,
        });
        Ok(())
    }

    /// 接收下一帧已完成的异步编码输出（严格按提交 FIFO 顺序交付，防止乱序回调产出倒序 P 帧），超时返回 `None`。
    pub(crate) fn recv_encoded(&mut self, timeout: Duration) -> Option<PipelinedOutput> {
        if self.tracker.is_active_empty() {
            self.reap_orphaned_callbacks();
            return None;
        }
        promote_thread_qos_once();
        let deadline = if timeout.is_zero() {
            None
        } else {
            Some(
                Instant::now()
                    .checked_add(timeout)
                    .unwrap_or_else(|| Instant::now() + Duration::from_secs(1)),
            )
        };

        let mut guard = lock(&self.shared.state);
        loop {
            while let Some((submit_id, cb_state)) = guard.pipelined.pop_front() {
                if self.tracker.reap_orphan(submit_id) {
                    continue;
                }
                self.ready_callbacks.insert(submit_id, cb_state);
            }

            let front_id = self.tracker.front_submit_id()?;
            if let Some(cb_state) = self.ready_callbacks.remove(&front_id) {
                let meta = self.tracker.take_front()?;
                drop(guard);
                let result = match cb_state {
                    CallbackState::Ready(sample) => {
                        #[cfg(test)]
                        latency_diag::mark_woken();
                        let out = self
                            .extract(sample)
                            .and_then(|o| self.tracker.gate_output(o));
                        #[cfg(test)]
                        latency_diag::mark_returned();
                        out
                    }
                    CallbackState::Dropped => Err(EncodeError::Dropped),
                    CallbackState::Failed(status) => Err(EncodeError::Failed(format!(
                        "VideoToolbox 输出携带错误状态: OSStatus {status}"
                    ))),
                    CallbackState::Empty => Err(EncodeError::Failed(
                        "VideoToolbox 回调投递空状态".to_string(),
                    )),
                };
                // meta（及其 _resource_guard）在此处释放前保持存活，
                // 确保 extract 期间输入像素缓冲仍受保活保护。
                let token = meta.token;
                let frame_ts = meta.frame_ts;
                let started = meta.started;
                let requested_idr = meta.requested_idr;
                drop(meta);
                return Some(PipelinedOutput {
                    token,
                    frame_ts,
                    started,
                    requested_idr,
                    result,
                });
            }

            if let Some(meta) = self.tracker.pop_expired_front(Instant::now()) {
                drop(guard);
                return Some(PipelinedOutput {
                    token: meta.token,
                    frame_ts: meta.frame_ts,
                    started: meta.started,
                    requested_idr: meta.requested_idr,
                    result: Err(EncodeError::Timeout),
                });
            }

            let dl = deadline?;
            let effective_dl = self
                .tracker
                .front_deadline()
                .map_or(dl, |front| dl.min(front));
            let now = Instant::now();
            if now >= effective_dl {
                if let Some(meta) = self.tracker.pop_expired_front(now) {
                    drop(guard);
                    return Some(PipelinedOutput {
                        token: meta.token,
                        frame_ts: meta.frame_ts,
                        started: meta.started,
                        requested_idr: meta.requested_idr,
                        result: Err(EncodeError::Timeout),
                    });
                }
                return None;
            }
            let (next_guard, _) = self
                .shared
                .cond
                .wait_timeout(guard, effective_dl - now)
                .unwrap_or_else(|e| e.into_inner());
            guard = next_guard;
        }
    }

    /// 从 `CMFormatDescription` 提取全部参数集切片（H.264 为 SPS/PPS，HEVC 为 VPS/SPS/PPS），
    /// 并返回有效的 `NALUnitHeaderLength`（范围 `1..=8`）。
    ///
    /// # Safety
    /// `desc` 必须在返回切片被使用期间保持存活。
    unsafe fn extract_parameter_sets<'a>(
        is_hevc: bool,
        desc: &'a CMFormatDescription,
        out: &mut [&'a [u8]; 16],
    ) -> (usize, Option<usize>) {
        let mut ps_count = 0usize;
        let mut nal_len_out = None;
        let mut total = 0usize;
        for index in 0..out.len() {
            let mut ptr: *const u8 = std::ptr::null();
            let mut size = 0usize;
            let mut count_out = 0usize;
            let mut nal_header_len: c_int = 0;
            // SAFETY: 全部出参指针指向本栈帧合法内存；`desc` 在调用与返回切片存活期内有效。
            let status = unsafe {
                if is_hevc {
                    CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
                        desc,
                        index,
                        std::ptr::addr_of_mut!(ptr),
                        std::ptr::addr_of_mut!(size),
                        std::ptr::addr_of_mut!(count_out),
                        std::ptr::addr_of_mut!(nal_header_len),
                    )
                } else {
                    CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                        desc,
                        index,
                        std::ptr::addr_of_mut!(ptr),
                        std::ptr::addr_of_mut!(size),
                        std::ptr::addr_of_mut!(count_out),
                        std::ptr::addr_of_mut!(nal_header_len),
                    )
                }
            };
            if status != 0 {
                break;
            }
            if index == 0 {
                total = count_out;
                if (1..=8).contains(&nal_header_len) {
                    nal_len_out = Some(nal_header_len as usize);
                }
            }
            if !ptr.is_null() && size > 0 {
                // SAFETY: `Get*ParameterSetAtIndex` 成功且非空时 `[ptr, ptr+size)`
                // 指向 `desc` 内部只读内存，存活期绑定于 `&'a CMFormatDescription`。
                out[ps_count] = unsafe { std::slice::from_raw_parts(ptr, size) };
                ps_count += 1;
            }
            if total != 0 && index + 1 >= total {
                break;
            }
        }
        (ps_count, nal_len_out)
    }

    /// 从 sample buffer 提取 Annex-B 码流：优先直接借用连续 `CMBlockBuffer` 内存
    /// （零额外拷贝），再单遍校验并重排为 Annex-B；仅在 IDR 帧从格式描述借用 SPS/PPS
    /// 一次性拼入输出缓冲（P 帧零参数集分配、零全帧字节扫描）。
    fn extract(
        &mut self,
        sample: CFRetained<CMSampleBuffer>,
    ) -> Result<EncodedOutput, EncodeError> {
        // SAFETY: sample 是 +1 自有引用；三个 getter 均为同步只读调用。
        let block = unsafe { sample.data_buffer() }.ok_or_else(|| {
            EncodeError::Failed("输出 sample buffer 无 CMBlockBuffer".to_string())
        })?;
        // SAFETY: block 是刚 retain 的自有引用。
        let len = unsafe { block.data_length() };
        if len == 0 {
            return Err(EncodeError::Failed("输出 CMBlockBuffer 为空".to_string()));
        }

        let mut length_at_offset = 0usize;
        let mut total_length = 0usize;
        let mut data_ptr: *mut std::ffi::c_char = std::ptr::null_mut();
        // SAFETY: `block` 为有效的自有 `CMBlockBuffer`；三个出参指针指向本栈帧合法内存。
        let ptr_status = unsafe {
            block.data_pointer(
                0,
                std::ptr::addr_of_mut!(length_at_offset),
                std::ptr::addr_of_mut!(total_length),
                std::ptr::addr_of_mut!(data_ptr),
            )
        };
        let raw_bytes: &[u8] = if ptr_status == 0
            && length_at_offset == len
            && total_length == len
            && !data_ptr.is_null()
        {
            // SAFETY: `CMBlockBufferGetDataPointer` 返回 0 且 `length_at_offset == len`，
            // `[data_ptr, data_ptr + len)` 在 `block` 存活期内只读有效。
            unsafe { std::slice::from_raw_parts(data_ptr.cast::<u8>(), len) }
        } else {
            self.extract_scratch.resize(len, 0);
            // SAFETY: destination 指向 `extract_scratch` 的合法可写内存，长度与 `len` 匹配；
            // `len > 0` 已在上方确认，`NonNull::from` 对非空切片恒成功。
            let status = unsafe {
                block.copy_data_bytes(
                    0,
                    len,
                    NonNull::from(self.extract_scratch.as_mut_slice()).cast(),
                )
            };
            if status != 0 {
                return Err(EncodeError::Failed(format!(
                    "CMBlockBufferCopyDataBytes 失败: OSStatus {status}"
                )));
            }
            &self.extract_scratch[..len]
        };

        // 热路径：P 帧直接使用缓存的 `cached_length_size`（默认 4），完全跳过
        // `sample.format_description()`（CFRetain/CFRelease）与参数集索引查询；
        // 仅在 IDR 帧或结构预检未命中时才查询一次格式描述并刷新 `cached_length_size`。
        let inspected_len_size = self.cached_length_size;
        let fast_idr_body_len =
            match annexb::inspect_avcc_for(self.is_hevc, raw_bytes, inspected_len_size) {
                Some((false, body_len)) => {
                    let data =
                        annexb::write_avcc_as_annexb(raw_bytes, inspected_len_size, &[], body_len);
                    return Ok(EncodedOutput {
                        data,
                        keyframe: false,
                    });
                }
                Some((true, body_len)) => Some(body_len),
                None => None,
            };

        // IDR 帧或回退路径：统一查询一次格式描述，提取参数集与权威 `NALUnitHeaderLength`。
        // SAFETY: format_description 对 +0 返回值做 retain，得到自有引用。
        let desc_opt = unsafe { sample.format_description() };
        let mut ps_slices: [&[u8]; 16] = [&[]; 16];
        let mut ps_count = 0usize;
        let mut actual_len_size = inspected_len_size;
        if let Some(ref desc) = desc_opt {
            // SAFETY: `desc` 存活至本函数末尾，返回的参数集切片只读有效。
            let (cnt, nal_len) =
                unsafe { Self::extract_parameter_sets(self.is_hevc, desc, &mut ps_slices) };
            ps_count = cnt;
            if let Some(l) = nal_len {
                actual_len_size = l;
                self.cached_length_size = l;
            }
        }

        if let Some(body_len) = fast_idr_body_len {
            if actual_len_size == inspected_len_size {
                let data = annexb::write_avcc_as_annexb(
                    raw_bytes,
                    actual_len_size,
                    &ps_slices[..ps_count],
                    body_len,
                );
                return Ok(EncodedOutput {
                    data,
                    keyframe: true,
                });
            }
        }

        // 回退路径：按实际 `length_size` 重新解析 AVCC/HVCC 或兼容原始 Annex-B，IDR 保证携带参数集。
        let length_size = actual_len_size;
        if let Some((keyframe, body_len)) =
            annexb::inspect_avcc_for(self.is_hevc, raw_bytes, length_size)
        {
            let ps = if keyframe {
                &ps_slices[..ps_count]
            } else {
                &[]
            };
            let data = annexb::write_avcc_as_annexb(raw_bytes, length_size, ps, body_len);
            return Ok(EncodedOutput { data, keyframe });
        }
        let (mut data, _source) = annexb::normalize_to_annexb(raw_bytes, length_size)
            .ok_or_else(|| EncodeError::Failed("输出码流既非合法 AVCC 也非 Annex-B".to_string()))?;
        let keyframe = annexb::is_idr_for(self.is_hevc, &data);
        if keyframe && ps_count > 0 && !annexb::has_parameter_sets_for(self.is_hevc, &data) {
            let ps_bytes: usize = ps_slices[..ps_count].iter().map(|s| 4 + s.len()).sum();
            let mut with_ps = Vec::with_capacity(ps_bytes + data.len());
            for ps in &ps_slices[..ps_count] {
                with_ps.extend_from_slice(&[0, 0, 0, 1]);
                with_ps.extend_from_slice(ps);
            }
            with_ps.extend_from_slice(&data);
            data = with_ps;
        }
        Ok(EncodedOutput { data, keyframe })
    }
}

/// `CompressionSession::drop` 同步等待销毁线程池完成的最大时长。
///
/// 正常情况下 `VTCompressionSessionInvalidate` + `CFRelease` 在 2–20ms 内完成，
/// 同步等待可保持旧会话完全释放后再建新会话的零双显存语义；
/// 仅在触发 Apple VideoToolbox 内部 `VCPRateControlSessionCompleteFrames` 死锁或
/// 并发销毁排队超过预算时提前返回，交由常驻销毁线程池继续完成，立即释放 `rc-host-encode` 线程。
const VT_TEARDOWN_SYNC_WAIT: Duration = Duration::from_millis(150);

/// 常驻 `VTCompressionSession` 销毁工作线程数（2–4 条有界常驻线程，避免每帧/每窗 Drop 派生新线程）。
const VT_TEARDOWN_WORKER_COUNT: usize = 4;

/// 全局紧急防泄漏队列上限（远高于 `MAX_WINDOW_STREAMS * 2 = 32`，避免 >8 并发关窗触发 VRAM 泄漏）。
const MAX_IN_FLIGHT_VT_TEARDOWNS: usize = 64;

/// `VTCompressionSessionRef`（+1 拥有权句柄）的跨线程移交包装。
struct SendSessionPtr(NonNull<c_void>);

// SAFETY: `CompressionSession` 本身已是 `Send`；在 `Drop` 时调用方持有唯一 `&mut self`，
// 此后不再有任何其他线程访问该 `VTCompressionSessionRef`。将其整体移交常驻销毁线程池
// `"rc-vt-teardown-N"` 执行 `VTCompressionSessionInvalidate` + `CFRelease` 不存在并发访问，
// 且 CoreFoundation / VideoToolbox 会话句柄支持跨线程销毁与释放。
unsafe impl Send for SendSessionPtr {}

/// 整体移交给常驻销毁线程池（或在紧急队列上限 / 线程池启动失败时刻意 `mem::forget` 保活）的资源载荷。
struct VtTeardownPayload {
    session: SendSessionPtr,
    shared: Arc<Shared>,
    tracker: PipelinedTracker,
    ready_callbacks: HashMap<usize, CallbackState>,
}

// SAFETY: `session`（`SendSessionPtr`）、`shared`（`Arc<Shared>`）与 `tracker`（`PipelinedTracker`）
// 均为 `Send`；`ready_callbacks` 中仅包含已由回调 retain(+1) 的 `CFRetained<CMSampleBuffer>`，
// CoreFoundation 对象的 `CFRelease` 本身线程安全，且移交后仅在单条常驻销毁线程上
// 独占释放（无并发读写）。
unsafe impl Send for VtTeardownPayload {}

/// 有界销毁线程池的返回状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TeardownOutcome {
    /// 销毁任务已在同步等待窗口内由工作线程执行完成。
    Completed,
    /// 销毁任务超过同步等待上限，已留在常驻线程池中继续后台完成（零泄漏）。
    DetachedTimeout,
    /// 在途与排队总数已达到紧急上限，载荷已 `mem::forget` 保活（零 UAF）。
    SkippedAtCap,
    /// 销毁线程池无可用工作线程（载荷已 `mem::forget` 保活，零 UAF）。
    SpawnFailed,
}

struct TeardownJob<T> {
    payload: T,
    run: Box<dyn FnOnce(T) + Send + 'static>,
    done: Arc<(Mutex<bool>, Condvar)>,
}

struct VtTeardownPoolState<T> {
    queue: VecDeque<TeardownJob<T>>,
    active: usize,
    shutdown: bool,
}

/// 销毁工作线程单任务完成守卫：无论正常返回或 unwind，先递减在途计数再唤醒调用方。
struct WorkerJobGuard<T> {
    inner: Arc<(Mutex<VtTeardownPoolState<T>>, Condvar)>,
    done: Arc<(Mutex<bool>, Condvar)>,
}

impl<T> Drop for WorkerJobGuard<T> {
    fn drop(&mut self) {
        {
            let mut state = lock(&self.inner.0);
            state.active = state.active.saturating_sub(1);
        }
        {
            let mut finished = lock(&self.done.0);
            *finished = true;
        }
        self.done.1.notify_all();
    }
}

/// 有界常驻 VideoToolbox 会话销毁线程池（固定 2–4 条常驻工作线程排空共享 `VecDeque`）。
pub(super) struct VtTeardownPool<T: Send + 'static> {
    inner: Arc<(Mutex<VtTeardownPoolState<T>>, Condvar)>,
    max_in_flight: usize,
    workers_started: usize,
}

impl<T: Send + 'static> VtTeardownPool<T> {
    pub(super) fn new(worker_count: usize, max_in_flight: usize) -> Self {
        let inner = Arc::new((
            Mutex::new(VtTeardownPoolState {
                queue: VecDeque::new(),
                active: 0,
                shutdown: false,
            }),
            Condvar::new(),
        ));
        let mut workers_started = 0usize;
        for idx in 0..worker_count {
            let worker_inner = Arc::clone(&inner);
            match std::thread::Builder::new()
                .name(format!("rc-vt-teardown-{idx}"))
                .spawn(move || Self::worker_loop(worker_inner))
            {
                Ok(_) => workers_started += 1,
                Err(err) => {
                    eprintln!("[rc-encode-vt] failed to spawn rc-vt-teardown-{idx} worker ({err})");
                }
            }
        }
        Self {
            inner,
            max_in_flight,
            workers_started,
        }
    }

    fn worker_loop(inner: Arc<(Mutex<VtTeardownPoolState<T>>, Condvar)>) {
        loop {
            let job = {
                let mut state = lock(&inner.0);
                loop {
                    if let Some(job) = state.queue.pop_front() {
                        state.active = state.active.saturating_add(1);
                        break Some(job);
                    }
                    if state.shutdown {
                        break None;
                    }
                    state = inner.1.wait(state).unwrap_or_else(|e| e.into_inner());
                }
            };
            let Some(job) = job else {
                break;
            };
            let _guard = WorkerJobGuard {
                inner: Arc::clone(&inner),
                done: Arc::clone(&job.done),
            };
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                (job.run)(job.payload);
            }));
        }
    }

    /// 当前总在途数（执行中 + 队列中）。
    pub(super) fn in_flight(&self) -> usize {
        let state = lock(&self.inner.0);
        state.active.saturating_add(state.queue.len())
    }

    /// 将销毁任务压入共享队列并最多同步等待 `sync_wait`：
    /// - 窗口内完成：返回 [`TeardownOutcome::Completed`]；
    /// - 超时未完成：任务保留在常驻线程池中继续排空，返回 [`TeardownOutcome::DetachedTimeout`]；
    /// - 超过紧急上限或无可用工作线程：刻意 `std::mem::forget(payload)` 守住零 UAF 底线。
    pub(super) fn submit<F>(
        &self,
        sync_wait: Duration,
        payload: T,
        teardown_fn: F,
    ) -> TeardownOutcome
    where
        F: FnOnce(T) + Send + 'static,
    {
        if self.workers_started == 0 {
            std::mem::forget(payload);
            return TeardownOutcome::SpawnFailed;
        }
        let done = Arc::new((Mutex::new(false), Condvar::new()));
        {
            let mut state = lock(&self.inner.0);
            if state.active.saturating_add(state.queue.len()) >= self.max_in_flight {
                std::mem::forget(payload);
                return TeardownOutcome::SkippedAtCap;
            }
            state.queue.push_back(TeardownJob {
                payload,
                run: Box::new(teardown_fn),
                done: Arc::clone(&done),
            });
        }
        self.inner.1.notify_one();

        let deadline = Instant::now()
            .checked_add(sync_wait)
            .unwrap_or_else(|| Instant::now() + Duration::from_secs(1));
        let mut finished = lock(&done.0);
        while !*finished {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let (next_guard, _) = done
                .1
                .wait_timeout_while(finished, deadline - now, |done_flag| !*done_flag)
                .unwrap_or_else(|e| e.into_inner());
            finished = next_guard;
        }
        if *finished {
            TeardownOutcome::Completed
        } else {
            TeardownOutcome::DetachedTimeout
        }
    }
}

impl<T: Send + 'static> Drop for VtTeardownPool<T> {
    fn drop(&mut self) {
        {
            let mut state = lock(&self.inner.0);
            state.shutdown = true;
        }
        self.inner.1.notify_all();
    }
}

/// 全局常驻 VideoToolbox 会话销毁线程池（4 条常驻工作线程 + 64 槽紧急队列上限）。
fn global_vt_teardown_pool() -> &'static VtTeardownPool<VtTeardownPayload> {
    static POOL: OnceLock<VtTeardownPool<VtTeardownPayload>> = OnceLock::new();
    POOL.get_or_init(|| VtTeardownPool::new(VT_TEARDOWN_WORKER_COUNT, MAX_IN_FLIGHT_VT_TEARDOWNS))
}

impl Drop for CompressionSession {
    fn drop(&mut self) {
        // 1. 入口先加锁置 `closed = true` 并清空邮箱（拦截迟到回调，锁外释放旧 CMSampleBuffer）。
        let (old_sync, old_pipelined) = {
            let mut guard = lock(&self.shared.state);
            guard.closed = true;
            (
                std::mem::replace(&mut guard.sync, CallbackState::Empty),
                std::mem::take(&mut guard.pipelined),
            )
        };
        drop(old_sync);
        drop(old_pipelined);

        // 2. 将会话句柄、回调邮箱、在途 CVPixelBuffer 守卫与乱序回调缓存整体移交常驻销毁线程池，
        //    规避 macOS `VTCompressionSessionInvalidate` 内部 `VCPRateControlSessionCompleteFrames`
        //    死锁拖死 `rc-host-encode` 线程，且 >8 并发窗口销毁绝不泄漏显存。
        let payload = VtTeardownPayload {
            session: SendSessionPtr(self.session),
            shared: Arc::clone(&self.shared),
            tracker: std::mem::replace(&mut self.tracker, PipelinedTracker::new(0)),
            ready_callbacks: std::mem::take(&mut self.ready_callbacks),
        };

        let pool = global_vt_teardown_pool();
        let outcome = pool.submit(VT_TEARDOWN_SYNC_WAIT, payload, |payload| {
            // SAFETY: `payload.session` 是 `VTCompressionSessionCreate` 返回的 +1 拥有权句柄，
            // 此时已由 `CompressionSession::drop` 唯一移交本工作线程。这里刻意不调用
            // `VTCompressionSessionCompleteFrames`，避免强行冲刷异常 XPC 会话导致阻塞或撞上
            // `VCPRateControlSessionBeforeEmitEncodedFrame` `SIGABRT`。
            // 严格按序执行：
            // 1. `VTCompressionSessionInvalidate`（Apple 文档保证返回后不再触发新输出回调）；
            // 2. 短锁清空 `shared.state` 作为在途回调退出屏障（锁外释放旧 sample buffer）；
            // 3. `CFRelease(session)`；
            // 4. 随后依次释放 `ready_callbacks`、`tracker`（释放 `CVPixelBuffer` 守卫）与 `shared`
            //    （保证 `CVPixelBuffer` 与 `Shared` 严格活过 Invalidate 与 CFRelease，
            //    彻底杜绝 `VTMetalTransferSessionFinalize` 等 UAF / `SIGSEGV`）。
            unsafe {
                raw::VTCompressionSessionInvalidate(payload.session.0.as_ptr());
            }
            let (late_sync, late_pipelined) = {
                let mut guard = lock(&payload.shared.state);
                guard.closed = true;
                (
                    std::mem::replace(&mut guard.sync, CallbackState::Empty),
                    std::mem::take(&mut guard.pipelined),
                )
            };
            drop(late_sync);
            drop(late_pipelined);
            // SAFETY: Invalidate 已返回且锁屏障已完成，释放 +1 会话引用。
            unsafe {
                raw::CFRelease(payload.session.0.as_ptr().cast_const());
            }
            drop(payload.ready_callbacks);
            drop(payload.tracker);
            drop(payload.shared);
        });

        match outcome {
            TeardownOutcome::Completed => {}
            TeardownOutcome::SpawnFailed => {
                eprintln!(
                    "[rc-encode-vt] VTCompressionSession teardown pool has no workers; \
                     leaking stuck session payload to prevent UAF"
                );
            }
            TeardownOutcome::DetachedTimeout => {
                eprintln!(
                    "[rc-encode-vt] VTCompressionSession teardown timed out after {}ms; \
                     queued in rc-vt-teardown pool (in_flight={}/{})",
                    VT_TEARDOWN_SYNC_WAIT.as_millis(),
                    pool.in_flight(),
                    MAX_IN_FLIGHT_VT_TEARDOWNS,
                );
            }
            TeardownOutcome::SkippedAtCap => {
                eprintln!(
                    "[rc-encode-vt] VTCompressionSession teardown skipped at emergency cap \
                     ({}/{}); leaking stuck session payload to prevent UAF",
                    pool.in_flight(),
                    MAX_IN_FLIGHT_VT_TEARDOWNS,
                );
            }
        }
    }
}

/// 真机延迟诊断（**仅测试构建**，不进生产）。
#[cfg(test)]
pub(crate) mod latency_diag;

#[cfg(test)]
mod tests;
