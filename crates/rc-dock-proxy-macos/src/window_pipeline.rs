//! 单窗口独立硬件视频解码与 Metal 呈现管线（`rc-decode-vt` + `rc-render-macos`）。
//!
//! 关键生命周期与低延迟保证：
//! - 每个共享窗口独享一个 [`VtDecoder`] + [`MetalRenderer`]（绑定该窗 `NSView` 上的 `CAMetalLayer`），
//!   不与全屏流或其他窗口共享解码状态；
//! - 独立解码线程使用严格保序的有界 FIFO 队列（[`WindowDecodeQueue`]，上限 [`WINDOW_DECODE_QUEUE_CAP`] = 64）：
//!   绝不静默覆盖单帧 P 帧，初始及任何断链/溢出后严格置位 `awaiting_idr` 并丢弃残缺 P 帧直至新 IDR 到达，
//!   同时触发限频 IDR 请求，彻底杜绝无限 GOP H.264/HEVC 参考链断裂引起的竖纹/宏块花屏；
//! - 窗口关闭时立即 `Drop` [`WindowVideoPipeline`]：停解码线程并同步 `join()` → 释放 `VtDecoder` →
//!   释放 `MetalRenderer`（确定性回收 `CVMetalTextureCache` 与 `CAMetalLayer` 引用）。

#![cfg(target_os = "macos")]

use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rc_decode::{DecodeOutput, Decoder};
use rc_decode_vt::{VtDecoder, VtDecoderConfig};
use rc_encode::{BitstreamFormat, Codec};
use rc_render::Renderer;
use rc_render_macos::{MetalRenderer, MetalRendererConfig};
use rc_types::{FrameKind, Resolution, Timestamp};

use crate::ipc::{codec_from_wire, EncodedVideoPacket};

/// `VtDecoder` 内部 `clock_us`（`u32` 微秒）安全回绕防护阈值：距 `u32::MAX` 预留 10 秒余量，
/// 到达前主动重建 `VtDecoder` 归零 `clock_us`，杜绝 `deadline_ts` 回绕后 `saturating_sub` 归零死锁。
const DECODER_CLOCK_RESET_GUARD_US: u64 = (u32::MAX as u64) - 10_000_000;

/// 单帧解码截止时间相对当前真实耗时时钟的余量（100ms，足额覆盖 IDR 100ms 与 P 帧 25ms 上限）。
const DECODE_DEADLINE_SLACK_US: u64 = 100_000;

/// 单窗口独立解码线程 FIFO 队列上限（64 帧，与父端 `PENDING_VIDEO_FRAMES_PER_WINDOW` / `CHILD_VIDEO_QUEUE_PER_WINDOW_CAP` 严格对齐）；
/// 满载时绝不覆写单帧 P 帧，而是整链清空并等待新 IDR。
pub const WINDOW_DECODE_QUEUE_CAP: usize = 64;

/// 代理子进程建窗前早到视频帧缓冲每窗口上限（64 帧，与父端 `64` 及解码队列严格对齐）。
pub const EARLY_VIDEO_QUEUE_CAP: usize = WINDOW_DECODE_QUEUE_CAP;

/// 代理子进程建窗前（`upsert_window_on_main` 注册管线前）的单窗口早到压缩视频帧槽位。
#[derive(Debug, Default)]
pub struct EarlyVideoSlot {
    /// 保序暂存的压缩视频帧（始终以 IDR 开头）。
    pub queue: VecDeque<EncodedVideoPacket>,
    /// 建窗前是否发生过队列溢出或孤立 P 帧断链（仅在收到新 IDR 时复位）。
    pub overflowed: bool,
}

impl EarlyVideoSlot {
    /// 推入一帧在建窗前早到的压缩视频包：
    /// - IDR：清空旧帧、入队并复位 `overflowed = false`；
    /// - 孤立 P 帧（尚未收到 IDR 或此前已溢出清空）：丢弃并置 `overflowed = true`；
    /// - 队列已满（`>= EARLY_VIDEO_QUEUE_CAP`）：整链清空并置 `overflowed = true`；
    /// - 否则顺序入队。
    pub fn push(&mut self, pkt: EncodedVideoPacket) {
        if pkt.is_keyframe() {
            self.queue.clear();
            self.queue.push_back(pkt);
            self.overflowed = false;
        } else if self.queue.is_empty() {
            self.overflowed = true;
        } else if self.queue.len() >= EARLY_VIDEO_QUEUE_CAP {
            self.queue.clear();
            self.overflowed = true;
        } else {
            self.queue.push_back(pkt);
        }
    }

    /// 判断新建 [`WindowVideoPipeline`] 时是否应立即触发一次 `RequestIdr`（早到缓冲已溢出清空且无新 IDR）。
    #[must_use]
    pub fn needs_immediate_idr(&self) -> bool {
        self.overflowed && self.queue.is_empty()
    }
}

/// 首个视频帧解码并上屏后的回调类型：`(window_id, decoded_width, decoded_height)`。
pub(crate) type FirstFrameCallback = Arc<dyn Fn(u32, u32, u32) + Send + Sync>;

/// 单窗口严格保序 FIFO 视频解码队列状态机（杜绝 P 帧覆盖导致的参考链破坏）。
#[derive(Debug)]
pub struct WindowDecodeQueue {
    queue: VecDeque<EncodedVideoPacket>,
    awaiting_idr: bool,
    pending_idr_request: bool,
}

impl Default for WindowDecodeQueue {
    fn default() -> Self {
        Self::new()
    }
}

impl WindowDecodeQueue {
    /// 构造初始队列：`awaiting_idr = true`，在首个 IDR 到达前拒绝向解码器投喂孤立 P 帧。
    #[must_use]
    pub fn new() -> Self {
        Self {
            queue: VecDeque::with_capacity(WINDOW_DECODE_QUEUE_CAP),
            awaiting_idr: true,
            pending_idr_request: false,
        }
    }

    /// 推入一帧压缩视频包：
    /// - IDR：清空旧积压并入队，复位 `awaiting_idr = false` 与 `pending_idr_request = false`；
    /// - P 帧：若正处于 `awaiting_idr`，直接丢弃并置 `pending_idr_request = true`；
    /// - P 帧且队列已满（`>= WINDOW_DECODE_QUEUE_CAP`）：绝不覆盖单帧，整链清空并置
    ///   `awaiting_idr = true`、`pending_idr_request = true`；
    /// - 否则顺序 `push_back`。
    pub fn enqueue(&mut self, pkt: EncodedVideoPacket) {
        if pkt.is_keyframe() {
            self.queue.clear();
            self.queue.push_back(pkt);
            self.awaiting_idr = false;
            self.pending_idr_request = false;
        } else if self.awaiting_idr {
            self.pending_idr_request = true;
        } else if self.queue.len() >= WINDOW_DECODE_QUEUE_CAP {
            self.queue.clear();
            self.awaiting_idr = true;
            self.pending_idr_request = true;
        } else {
            self.queue.push_back(pkt);
        }
    }

    /// 取出队首待解码视频帧。
    pub fn pop_front(&mut self) -> Option<EncodedVideoPacket> {
        self.queue.pop_front()
    }

    /// 消费并清零挂起的补发 IDR 请求标志。
    pub fn take_pending_idr_request(&mut self) -> bool {
        std::mem::replace(&mut self.pending_idr_request, false)
    }

    /// 主动标记断链并立即挂起一次 IDR 补发请求（用于冷启动 `early_video` 溢出清空后新管线起步，
    /// 即使远端画面随后立即静止也能马上请求 IDR）。
    pub fn request_idr_now(&mut self) {
        self.awaiting_idr = true;
        self.pending_idr_request = true;
    }

    /// 解码器报告缺关键帧、解码失败或时钟重建断链时调用：
    /// 若队首尚未迎来更新的 IDR，则清空全部残缺后续 P 帧并置位 `awaiting_idr = true`。
    pub fn mark_broken(&mut self) {
        if self
            .queue
            .front()
            .is_some_and(EncodedVideoPacket::is_keyframe)
        {
            self.awaiting_idr = false;
            return;
        }
        self.queue.clear();
        self.awaiting_idr = true;
    }

    /// 清空队列并复位待处理请求（销毁管线时调用）。
    pub fn clear(&mut self) {
        self.queue.clear();
        self.pending_idr_request = false;
    }

    /// 当前是否有待解码帧或待发送的 IDR 请求。
    #[must_use]
    pub fn has_work(&self) -> bool {
        !self.queue.is_empty() || self.pending_idr_request
    }

    /// 当前队列中已排队的视频帧数量。
    #[must_use]
    pub fn len(&self) -> usize {
        self.queue.len()
    }

    /// 当前队列是否为空。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    /// 当前是否正处于等待新 IDR 的断链保护态。
    #[must_use]
    pub const fn is_awaiting_idr(&self) -> bool {
        self.awaiting_idr
    }

    /// 当前是否有待发送的补发 IDR 请求。
    #[must_use]
    pub const fn has_pending_idr_request(&self) -> bool {
        self.pending_idr_request
    }
}

struct MailboxState {
    stop: bool,
    decode_queue: WindowDecodeQueue,
}

/// 单窗口独立硬解 + Metal 呈现管线句柄。
pub(crate) struct WindowVideoPipeline {
    mailbox: Arc<(Mutex<MailboxState>, Condvar)>,
    worker: Option<JoinHandle<()>>,
}

impl WindowVideoPipeline {
    /// 绑定主线程创建的 `CAMetalLayer` 裸指针并启动单窗独立硬解呈现线程。
    ///
    /// # Safety 契约
    /// `layer_ptr` 必须指向合法且已挂载到窗口视图树上的 `CAMetalLayer`（`MetalRenderer::from_raw_layer`
    /// 会对其 retain 强引用）。
    pub(crate) fn spawn(
        window_id: u32,
        layer_ptr: *mut c_void,
        initial_phys_size: (u32, u32),
        on_first_frame: Option<FirstFrameCallback>,
        on_idr_decoded: Option<Arc<dyn Fn(u32, u64) + Send + Sync>>,
        on_request_idr: Option<Arc<dyn Fn(u32, u8) + Send + Sync>>,
    ) -> Result<Self, String> {
        let size = (initial_phys_size.0.max(2), initial_phys_size.1.max(2));
        let cfg = MetalRendererConfig {
            size,
            vsync: false,
            session_start: Some(Instant::now()),
            cursor_compositing: false,
            async_present: true,
        };
        let mut renderer = MetalRenderer::from_raw_layer(layer_ptr, cfg)
            .map_err(|e| format!("init window MetalRenderer({window_id}): {e}"))?;

        let mailbox = Arc::new((
            Mutex::new(MailboxState {
                stop: false,
                decode_queue: WindowDecodeQueue::new(),
            }),
            Condvar::new(),
        ));
        let mb_worker = Arc::clone(&mailbox);

        let worker = thread::Builder::new()
            .name(format!("rc-win-dec-{window_id}"))
            .spawn(move || {
                let mut active_codec: Option<Codec> = None;
                let mut decoder: Option<VtDecoder> = None;
                let mut decode_clock_origin = Instant::now();
                let mut current_render_size = size;
                let mut last_idr_req_at: Option<Instant> = None;
                let mut notified_first_frame = false;

                let mut maybe_request_idr = |reason: u8| {
                    let should_req =
                        last_idr_req_at.map_or(true, |t| t.elapsed() >= Duration::from_millis(250));
                    if should_req {
                        last_idr_req_at = Some(Instant::now());
                        if let Some(cb) = &on_request_idr {
                            cb(window_id, reason);
                        }
                    }
                };

                loop {
                    let (pkt_opt, req_idr) = {
                        let (lock, cv) = &*mb_worker;
                        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                        while !st.stop && !st.decode_queue.has_work() {
                            st = cv.wait(st).unwrap_or_else(|e| e.into_inner());
                        }
                        if st.stop {
                            break;
                        }
                        let req_idr = st.decode_queue.take_pending_idr_request();
                        let pkt_opt = st.decode_queue.pop_front();
                        (pkt_opt, req_idr)
                    };

                    if req_idr {
                        // `reason = 0` (`DecoderNeedKeyframe`)，不可用 `1` (`WatchdogStall`)，
                        // 避免被控端在 450ms 后抑制关键帧请求。
                        maybe_request_idr(0);
                    }
                    let Some(pkt) = pkt_opt else {
                        continue;
                    };

                    let codec = codec_from_wire(pkt.codec).unwrap_or(Codec::H264);
                    let elapsed_us = u64::try_from(decode_clock_origin.elapsed().as_micros())
                        .unwrap_or(u64::MAX);
                    let need_clock_reset = elapsed_us >= DECODER_CLOCK_RESET_GUARD_US;
                    if active_codec != Some(codec) || decoder.is_none() || need_clock_reset {
                        if !pkt.is_keyframe() {
                            if need_clock_reset {
                                decoder = None;
                            }
                            {
                                let (lock, _) = &*mb_worker;
                                let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                                st.decode_queue.mark_broken();
                            }
                            maybe_request_idr(0);
                            continue;
                        }
                        if need_clock_reset {
                            decoder = None;
                        }
                        let bitstream_format = match codec {
                            Codec::H264 | Codec::Hevc => BitstreamFormat::AnnexB,
                            Codec::Av1 => BitstreamFormat::Obu,
                        };
                        let dec_cfg = VtDecoderConfig {
                            codec,
                            bitstream_format,
                            max_resolution: Resolution::new(4096, 4096),
                        };
                        match VtDecoder::new(dec_cfg) {
                            Ok(dec) => {
                                decoder = Some(dec);
                                active_codec = Some(codec);
                                decode_clock_origin = Instant::now();
                            }
                            Err(_) => {
                                {
                                    let (lock, _) = &*mb_worker;
                                    let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                                    st.decode_queue.mark_broken();
                                }
                                maybe_request_idr(2);
                                continue;
                            }
                        }
                    }

                    let Some(dec) = decoder.as_mut() else {
                        continue;
                    };
                    let kind = if pkt.is_keyframe() {
                        FrameKind::Idr
                    } else {
                        FrameKind::P
                    };
                    // `VtDecoder::clock_us` 仅按实际解码墙钟递增，严格 <= `decode_clock_origin.elapsed()`，
                    // 因此 `elapsed + 100_000` 保证 `deadline_ts - clock_us >= 100_000us` 且永不回绕。
                    let fresh_elapsed_us = u64::try_from(decode_clock_origin.elapsed().as_micros())
                        .unwrap_or(DECODER_CLOCK_RESET_GUARD_US)
                        .min(DECODER_CLOCK_RESET_GUARD_US);
                    let deadline_ts =
                        Timestamp((fresh_elapsed_us + DECODE_DEADLINE_SLACK_US) as u32);

                    match dec.decode(&pkt.data, kind, deadline_ts) {
                        Ok(DecodeOutput::Frame(decoded)) => {
                            let target_sz = (decoded.width.max(2), decoded.height.max(2));
                            if target_sz != current_render_size
                                && renderer.resize(target_sz).is_ok()
                            {
                                current_render_size = target_sz;
                            }
                            let _ = renderer.present(decoded);
                            if !notified_first_frame {
                                notified_first_frame = true;
                                if let Some(cb) = &on_first_frame {
                                    cb(window_id, target_sz.0, target_sz.1);
                                }
                            }
                            if pkt.is_keyframe() {
                                if let Some(cb) = &on_idr_decoded {
                                    cb(window_id, pkt.timestamp_us);
                                }
                            }
                        }
                        Ok(DecodeOutput::NeedKeyframe) => {
                            {
                                let (lock, _) = &*mb_worker;
                                let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                                st.decode_queue.mark_broken();
                            }
                            maybe_request_idr(0);
                        }
                        Ok(DecodeOutput::Nothing) => {}
                        Err(_) => {
                            let _ = dec.flush();
                            {
                                let (lock, _) = &*mb_worker;
                                let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                                st.decode_queue.mark_broken();
                            }
                            maybe_request_idr(2);
                        }
                    }
                }
                // 明确在此线程退出前先销毁解码器再销毁渲染器（释放 GPU 资源）。
                drop(decoder);
                drop(renderer);
            })
            .map_err(|e| format!("spawn window decode thread({window_id}): {e}"))?;

        Ok(Self {
            mailbox,
            worker: Some(worker),
        })
    }

    /// 推入一帧压缩视频包（严格保序 FIFO，绝不静默覆盖单帧 P 帧，断链自动请求新 IDR）。
    pub(crate) fn enqueue(&self, pkt: EncodedVideoPacket) {
        let (lock, cv) = &*self.mailbox;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        if st.stop {
            return;
        }
        st.decode_queue.enqueue(pkt);
        cv.notify_one();
    }

    /// 立即置位补发 IDR 标志并唤醒解码线程发送 `RequestIdr(reason = 0)`（用于冷启动 `early_video` 溢出恢复）。
    pub(crate) fn request_idr_now(&self) {
        let (lock, cv) = &*self.mailbox;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        if st.stop {
            return;
        }
        st.decode_queue.request_idr_now();
        cv.notify_one();
    }
}

impl Drop for WindowVideoPipeline {
    fn drop(&mut self) {
        {
            let (lock, cv) = &*self.mailbox;
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            st.stop = true;
            st.decode_queue.clear();
            cv.notify_all();
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

/// 等待超时工具（保留给未来单窗帧节拍诊断用）。
#[allow(dead_code)]
pub(crate) const DECODE_POLL_SLICE: Duration = Duration::from_millis(8);
