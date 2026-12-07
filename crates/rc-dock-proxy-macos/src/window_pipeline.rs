//! 单窗口独立硬件视频解码与 Metal 呈现管线（`rc-decode-vt` + `rc-render-macos`）。
//!
//! 关键生命周期与低延迟保证：
//! - 每个共享窗口独享一个 [`VtDecoder`] + [`MetalRenderer`]（绑定该窗 `NSView` 上的 `CAMetalLayer`，
//!   并复用进程级共享 Metal 资源束 `share_process_gpu = true` 且关闭末帧常驻 `retain_last_frame = false`），
//!   不与全屏流或其他窗口共享解码状态；
//! - 独立解码线程使用严格保序的有界 FIFO 队列（[`WindowDecodeQueue`]，上限 [`WINDOW_DECODE_QUEUE_CAP`] = 64）：
//!   绝不静默覆盖单帧 P 帧，初始及任何断链/溢出/低延迟滞后丢弃（>16 非 IDR 帧且队首年龄 >120ms）后
//!   严格置位 `awaiting_idr` 并丢弃残缺 P 帧直至新 IDR 到达，同时触发限频 IDR 请求；
//! - 解码失败时彻底销毁并重置 `VtDecoder` 与 `active_codec`（STAB-P0-12），防止睡眠唤醒后
//!   坏 `VTDecompressionSession` 触发 4Hz IDR 风暴与永久黑屏；
//! - 窗口关闭时支持 [`WindowVideoPipeline::request_stop_nonblocking`] + [`WindowVideoPipeline::drop_in_background`]
//!   经有界共享后台回收线程 `rc-win-proxy-reaper` 异步回收，绝不阻塞 AppKit 主线程（STAB-P0-11）。

#![cfg(target_os = "macos")]

use std::collections::{HashMap, VecDeque};
use std::ffi::c_void;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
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

/// 常规窗口默认呈现节拍平滑目标帧率（120fps，贴合 ProMotion 并平滑网络突发）。
pub const DEFAULT_WINDOW_PACING_FPS: u32 = 120;

/// 瞬态弹出层/菜单默认呈现节拍平滑目标帧率（60fps，降低瞬态弹窗 GPU 负载）。
pub const POPOVER_PACING_FPS: u32 = 60;

/// 后台管线回收器（`rc-win-proxy-reaper`）有界队列上限。
pub const REAPER_QUEUE_CAP: usize = 64;

/// 单窗口独立解码线程 FIFO 队列上限（64 帧，与父端 `PENDING_VIDEO_FRAMES_PER_WINDOW` / `CHILD_VIDEO_QUEUE_PER_WINDOW_CAP` 严格对齐）；
/// 满载时绝不覆写单帧 P 帧，而是整链清空并等待新 IDR。
pub const WINDOW_DECODE_QUEUE_CAP: usize = 64;

/// 代理子进程建窗前早到视频帧缓冲每窗口上限（64 帧，与父端 `64` 及解码队列严格对齐）。
pub const EARLY_VIDEO_QUEUE_CAP: usize = WINDOW_DECODE_QUEUE_CAP;

/// 代理子进程早到视频帧槽位过期时间（5 秒 TTL，防止永未建窗的陈旧包滞留内存）。
pub const EARLY_VIDEO_TTL: Duration = Duration::from_secs(5);

/// 代理子进程早到视频帧全局窗口数上限（最多 16 个窗口，满时淘汰最旧槽位）。
pub const EARLY_VIDEO_MAX_WINDOWS: usize = 16;

/// 低延迟追赶丢弃的队列长度门槛（稳态下排队非 IDR 帧数严格大于 16 且队首年龄超过 120ms 时主动断链求新 IDR）。
pub const LOW_LATENCY_SHED_MIN_FRAMES: usize = 16;

/// 低延迟追赶丢弃的队首年龄门槛（120ms，避免积压演变为 2.1s 滞后）。
pub const LOW_LATENCY_SHED_MAX_AGE: Duration = Duration::from_millis(120);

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

/// 代理子进程建窗前早到视频帧有界缓存（5 秒 TTL + 最多 16 个窗口），防止未建窗流无限占内存。
#[derive(Debug, Default)]
pub struct EarlyVideoCache {
    slots: HashMap<u32, (EarlyVideoSlot, Instant)>,
}

impl EarlyVideoCache {
    /// 新建空早到视频缓存。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 按当前单调时钟推入一帧早到视频包（自动淘汰过期项并限制最多 [`EARLY_VIDEO_MAX_WINDOWS`] 窗）。
    pub fn push(&mut self, pkt: EncodedVideoPacket) {
        self.push_at(pkt, Instant::now());
    }

    /// 按显式时间戳推入一帧早到视频包（供确定性单测验证 5s TTL 与 16 窗上限）。
    pub fn push_at(&mut self, pkt: EncodedVideoPacket, now: Instant) {
        self.evict_expired_at(now);
        let wid = pkt.window_id;
        if !self.slots.contains_key(&wid) && self.slots.len() >= EARLY_VIDEO_MAX_WINDOWS {
            if let Some(oldest_wid) = self
                .slots
                .iter()
                .min_by_key(|(id, (_, ts))| (*ts, **id))
                .map(|(id, _)| *id)
            {
                self.slots.remove(&oldest_wid);
            }
        }
        let entry = self
            .slots
            .entry(wid)
            .or_insert_with(|| (EarlyVideoSlot::default(), now));
        entry.1 = now;
        entry.0.push(pkt);
    }

    /// 取出指定窗口未过期的早到槽位（若已超 5s TTL 则丢弃并返回 `None`）。
    pub fn take(&mut self, window_id: u32) -> Option<EarlyVideoSlot> {
        self.take_at(window_id, Instant::now())
    }

    /// 按显式时间戳取出指定窗口未过期的早到槽位。
    pub fn take_at(&mut self, window_id: u32, now: Instant) -> Option<EarlyVideoSlot> {
        let (slot, updated_at) = self.slots.remove(&window_id)?;
        if now.saturating_duration_since(updated_at) > EARLY_VIDEO_TTL {
            return None;
        }
        Some(slot)
    }

    /// 移除指定窗口的早到槽位。
    pub fn remove(&mut self, window_id: u32) {
        self.slots.remove(&window_id);
    }

    /// 清空全部早到槽位。
    pub fn clear(&mut self) {
        self.slots.clear();
    }

    /// 当前缓存的窗口数量。
    #[must_use]
    pub fn len(&self) -> usize {
        self.slots.len()
    }

    /// 当前是否为空。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    /// 清理所有超过 [`EARLY_VIDEO_TTL`] 的过期槽位。
    pub fn evict_expired_at(&mut self, now: Instant) {
        self.slots.retain(|_, (_, updated_at)| {
            now.saturating_duration_since(*updated_at) <= EARLY_VIDEO_TTL
        });
    }
}

/// 首个视频帧解码并成功呈现后的回调类型：`(window_id, decoded_width, decoded_height)`。
pub type FirstFrameCallback = Arc<dyn Fn(u32, u32, u32) + Send + Sync>;

/// 单窗口视频管线启动选项（区分主窗与瞬态弹出层的 drawable 缓冲数与节拍平滑频率）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WindowPipelineOptions {
    /// 是否为瞬态弹出层/菜单（`true` 使用 2 个 drawable + 60fps 节拍；`false` 使用 3 个 drawable + 120fps 节拍）。
    pub is_popover: bool,
    /// 可选显式节拍平滑目标帧率：`None` 按 `is_popover` 自动选择（120 / 60）；`Some(0)` 关闭节拍器。
    pub pacing_fps: Option<u32>,
}

impl WindowPipelineOptions {
    /// 构造常规窗口默认选项（3 drawable、120fps 节拍平滑）。
    #[must_use]
    pub const fn normal_window() -> Self {
        Self {
            is_popover: false,
            pacing_fps: None,
        }
    }

    /// 构造瞬态弹出层/菜单选项（2 drawable、60fps 节拍平滑）。
    #[must_use]
    pub const fn popover() -> Self {
        Self {
            is_popover: true,
            pacing_fps: None,
        }
    }

    /// 计算生效的 `CAMetalLayer.maximumDrawableCount`（弹出层 `2`，常规窗 `3`）。
    #[must_use]
    pub const fn effective_maximum_drawable_count(&self) -> usize {
        if self.is_popover {
            2
        } else {
            3
        }
    }

    /// 计算生效的节拍平滑帧率（`None` 表示关闭）。
    #[must_use]
    pub const fn effective_pacing_fps(&self) -> Option<u32> {
        match self.pacing_fps {
            Some(0) => None,
            Some(fps) => Some(fps),
            None => Some(if self.is_popover {
                POPOVER_PACING_FPS
            } else {
                DEFAULT_WINDOW_PACING_FPS
            }),
        }
    }

    /// 生成对应的 [`MetalRendererConfig`]（强制 `retain_last_frame = false`、`share_process_gpu = true`）。
    #[must_use]
    pub fn build_metal_renderer_config(
        &self,
        initial_phys_size: (u32, u32),
    ) -> MetalRendererConfig {
        let size = (initial_phys_size.0.max(2), initial_phys_size.1.max(2));
        MetalRendererConfig {
            size,
            vsync: false,
            session_start: Some(Instant::now()),
            cursor_compositing: false,
            async_present: !self.is_popover,
            retain_last_frame: false,
            maximum_drawable_count: self.effective_maximum_drawable_count(),
            share_process_gpu: true,
        }
    }
}

/// 呈现调用结果的后续控制动作（供解码线程与确定性单测共用，保证 P2-5 首帧语义严格准确）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresentOutcomeAction {
    /// 本帧呈现成功，且这是首次成功呈现：应触发 `on_first_frame` 隐藏占位图。
    PresentedFirstFrame,
    /// 本帧呈现成功（此前已完成首帧通知）。
    PresentedSubsequent,
    /// 本帧呈现失败（可恢复瞬态错误，如窗口遮挡 `nextDrawable == None`）：保留占位图直至真正呈现成功。
    TransientErrorKeepPlaceholder,
    /// 底层异步呈现线程已退出（`async worker exited`）：需要尝试重建渲染器或在失败时干净退出。
    WorkerExitedRecover,
}

/// 根据 `renderer.present(...)` 的结果推进 `notified_first_frame` 状态并返回后续动作。
pub fn evaluate_present_outcome(
    present_res: Result<(), &str>,
    notified_first_frame: &mut bool,
) -> PresentOutcomeAction {
    match present_res {
        Ok(()) => {
            if !*notified_first_frame {
                *notified_first_frame = true;
                PresentOutcomeAction::PresentedFirstFrame
            } else {
                PresentOutcomeAction::PresentedSubsequent
            }
        }
        Err(err_msg) => {
            if err_msg.contains("async worker exited") {
                PresentOutcomeAction::WorkerExitedRecover
            } else {
                PresentOutcomeAction::TransientErrorKeepPlaceholder
            }
        }
    }
}

#[derive(Debug)]
struct QueuedVideoFrame {
    pkt: EncodedVideoPacket,
    enqueued_at: Instant,
}

/// 单窗口严格保序 FIFO 视频解码队列状态机（杜绝 P 帧覆盖导致的参考链破坏，并支持低延迟滞后追赶丢弃）。
#[derive(Debug)]
pub struct WindowDecodeQueue {
    queue: VecDeque<QueuedVideoFrame>,
    awaiting_idr: bool,
    pending_idr_request: bool,
    has_decoded_idr: bool,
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
            has_decoded_idr: false,
        }
    }

    /// 推入一帧压缩视频包（使用当前单调时钟 [`Instant::now`]）。
    pub fn enqueue(&mut self, pkt: EncodedVideoPacket) {
        self.enqueue_at(pkt, Instant::now());
    }

    /// 按显式入队时间戳推入一帧压缩视频包：
    /// - IDR：清空旧积压并入队，复位 `awaiting_idr = false` 与 `pending_idr_request = false`；
    /// - P 帧：若正处于 `awaiting_idr`，直接丢弃并置 `pending_idr_request = true`；
    /// - P 帧且队列已满（`>= WINDOW_DECODE_QUEUE_CAP`）：绝不覆盖单帧，整链清空并置
    ///   `awaiting_idr = true`、`pending_idr_request = true`；
    /// - 稳态 P 帧积压超过低延迟阈值（`> 16` 帧且队首年龄 `> 120ms`）：整链断链并请求新 IDR；
    /// - 否则顺序 `push_back`。
    pub fn enqueue_at(&mut self, pkt: EncodedVideoPacket, now: Instant) {
        if pkt.is_keyframe() {
            self.queue.clear();
            self.queue.push_back(QueuedVideoFrame {
                pkt,
                enqueued_at: now,
            });
            self.awaiting_idr = false;
            self.pending_idr_request = false;
        } else if self.awaiting_idr {
            self.pending_idr_request = true;
        } else if self.queue.len() >= WINDOW_DECODE_QUEUE_CAP {
            self.queue.clear();
            self.awaiting_idr = true;
            self.has_decoded_idr = false;
            self.pending_idr_request = true;
        } else {
            self.queue.push_back(QueuedVideoFrame {
                pkt,
                enqueued_at: now,
            });
            let _ = self.shed_stale_backlog_at(now);
        }
    }

    /// 检查并执行稳态低延迟滞后追赶丢弃（Proxy P2-2）：
    /// 若已完成首个 IDR 解码、队列中存在超过 [`LOW_LATENCY_SHED_MIN_FRAMES`]（16）帧的非 IDR 积压、
    /// 且队首年龄超过 [`LOW_LATENCY_SHED_MAX_AGE`]（120ms），则调用 [`Self::mark_broken`] 清空滞后链
    /// 并置位 `pending_idr_request = true`，返回 `true`。
    pub fn shed_stale_backlog_at(&mut self, now: Instant) -> bool {
        if !self.has_decoded_idr || self.awaiting_idr {
            return false;
        }
        if self.queue.len() <= LOW_LATENCY_SHED_MIN_FRAMES {
            return false;
        }
        let Some(front) = self.queue.front() else {
            return false;
        };
        if front.pkt.is_keyframe() {
            return false;
        }
        if now.saturating_duration_since(front.enqueued_at) <= LOW_LATENCY_SHED_MAX_AGE {
            return false;
        }
        self.mark_broken();
        self.pending_idr_request = true;
        true
    }

    /// 标记已成功解码至少一帧 IDR（进入稳态，后续仅在满足低延迟阈值时启用滞后追赶丢弃）。
    pub fn mark_idr_decoded(&mut self) {
        self.has_decoded_idr = true;
    }

    /// 当前是否已解码过 IDR 处于稳态。
    #[must_use]
    pub const fn is_steady_state(&self) -> bool {
        self.has_decoded_idr
    }

    /// 取出队首待解码视频帧。
    pub fn pop_front(&mut self) -> Option<EncodedVideoPacket> {
        self.queue.pop_front().map(|item| item.pkt)
    }

    /// 消费并清零挂起的补发 IDR 请求标志。
    pub fn take_pending_idr_request(&mut self) -> bool {
        std::mem::replace(&mut self.pending_idr_request, false)
    }

    /// 主动标记断链并立即挂起一次 IDR 补发请求（用于冷启动 `early_video` 溢出清空后新管线起步，
    /// 即使远端画面随后立即静止也能马上请求 IDR）。
    pub fn request_idr_now(&mut self) {
        self.awaiting_idr = true;
        self.has_decoded_idr = false;
        self.pending_idr_request = true;
    }

    /// 解码器报告缺关键帧、解码失败、时钟重建断链或滞后追赶丢弃时调用：
    /// 若队首尚未迎来更新的 IDR，则清空全部残缺后续 P 帧并置位 `awaiting_idr = true`。
    pub fn mark_broken(&mut self) {
        if self
            .queue
            .front()
            .is_some_and(|item| item.pkt.is_keyframe())
        {
            self.awaiting_idr = false;
            return;
        }
        self.queue.clear();
        self.awaiting_idr = true;
        self.has_decoded_idr = false;
    }

    /// 清空队列并复位待处理请求（销毁管线时调用）。
    pub fn clear(&mut self) {
        self.queue.clear();
        self.pending_idr_request = false;
        self.has_decoded_idr = false;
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

type ReaperJob = Box<dyn FnOnce() + Send + 'static>;

fn shared_reaper_sender() -> Option<&'static SyncSender<ReaperJob>> {
    static REAPER: OnceLock<Option<SyncSender<ReaperJob>>> = OnceLock::new();
    REAPER
        .get_or_init(|| {
            let (tx, rx) = mpsc::sync_channel::<ReaperJob>(REAPER_QUEUE_CAP);
            match thread::Builder::new()
                .name("rc-win-proxy-reaper".to_string())
                .spawn(move || {
                    while let Ok(job) = rx.recv() {
                        let _ = catch_unwind(AssertUnwindSafe(job));
                    }
                }) {
                Ok(_) => Some(tx),
                Err(err) => {
                    eprintln!("[rc-dock-proxy] spawn rc-win-proxy-reaper failed: {err}");
                    None
                }
            }
        })
        .as_ref()
}

/// 将清理任务投递到共享有界后台回收线程 `rc-win-proxy-reaper`（队列满时降级至临时后台线程，绝不阻塞主线程）。
fn enqueue_reaper_job(job: ReaperJob) {
    if let Some(tx) = shared_reaper_sender() {
        match tx.try_send(job) {
            Ok(()) => return,
            Err(TrySendError::Full(fallback_job))
            | Err(TrySendError::Disconnected(fallback_job)) => {
                if thread::Builder::new()
                    .name("rc-win-proxy-reap-fb".to_string())
                    .spawn(move || {
                        let _ = catch_unwind(AssertUnwindSafe(fallback_job));
                    })
                    .is_err()
                {
                    eprintln!("[rc-dock-proxy] reaper overflow fallback thread spawn failed");
                }
                return;
            }
        }
    }
    if thread::Builder::new()
        .name("rc-win-proxy-reap-fb".to_string())
        .spawn(move || {
            let _ = catch_unwind(AssertUnwindSafe(job));
        })
        .is_err()
    {
        eprintln!("[rc-dock-proxy] reaper fallback thread spawn failed");
    }
}

struct MailboxState {
    stop: bool,
    decode_queue: WindowDecodeQueue,
}

/// 单窗口独立硬解 + Metal 呈现管线句柄。
pub struct WindowVideoPipeline {
    mailbox: Arc<(Mutex<MailboxState>, Condvar)>,
    worker: Option<JoinHandle<()>>,
}

impl WindowVideoPipeline {
    /// 绑定主线程创建的 `CAMetalLayer` 裸指针并启动单窗独立硬解呈现线程（默认常规窗口选项：3 缓冲、120fps 节拍）。
    ///
    /// # Safety 契约
    /// `layer_ptr` 必须指向合法且已挂载到窗口视图树上的 `CAMetalLayer`（`MetalRenderer::from_raw_layer`
    /// 会对其 retain 强引用）。
    pub fn spawn(
        window_id: u32,
        layer_ptr: *mut c_void,
        initial_phys_size: (u32, u32),
        on_first_frame: Option<FirstFrameCallback>,
        on_idr_decoded: Option<Arc<dyn Fn(u32, u64) + Send + Sync>>,
        on_request_idr: Option<Arc<dyn Fn(u32, u8) + Send + Sync>>,
    ) -> Result<Self, String> {
        Self::spawn_with_options(
            window_id,
            layer_ptr,
            initial_phys_size,
            WindowPipelineOptions::default(),
            on_first_frame,
            on_idr_decoded,
            on_request_idr,
        )
    }

    /// 按显式 [`WindowPipelineOptions`] 绑定 `CAMetalLayer` 并启动单窗独立硬解呈现线程。
    ///
    /// - 共享进程级 Metal 资源束（`share_process_gpu = true`），关闭末帧常驻（`retain_last_frame = false`）；
    /// - 瞬态弹出层使用 `maximum_drawable_count = 2` 与 60fps 节拍平滑，常规窗使用 `3` 与 120fps 节拍平滑。
    pub fn spawn_with_options(
        window_id: u32,
        layer_ptr: *mut c_void,
        initial_phys_size: (u32, u32),
        options: WindowPipelineOptions,
        on_first_frame: Option<FirstFrameCallback>,
        on_idr_decoded: Option<Arc<dyn Fn(u32, u64) + Send + Sync>>,
        on_request_idr: Option<Arc<dyn Fn(u32, u8) + Send + Sync>>,
    ) -> Result<Self, String> {
        let size = (initial_phys_size.0.max(2), initial_phys_size.1.max(2));
        let cfg = options.build_metal_renderer_config(size);
        let pacing_fps = options.effective_pacing_fps();
        let mut renderer = MetalRenderer::from_raw_layer(layer_ptr, cfg)
            .map_err(|e| format!("init window MetalRenderer({window_id}): {e}"))?;
        renderer.set_pacing_fps(pacing_fps);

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
                let mut consecutive_rebuilds: u32 = 0;
                let mut popover_first_present_retries: usize = 0;

                let mut maybe_request_idr = |reason: u8, force: bool| {
                    let should_req = force
                        || last_idr_req_at
                            .is_none_or(|t| t.elapsed() >= Duration::from_millis(250));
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
                        // P2-2：出队前亦复查滞后积压，避免唤醒后继续解码已超过 120ms 的过时 P 帧队列。
                        let _ = st.decode_queue.shed_stale_backlog_at(Instant::now());
                        let req_idr = st.decode_queue.take_pending_idr_request();
                        let pkt_opt = st.decode_queue.pop_front();
                        (pkt_opt, req_idr)
                    };

                    if req_idr {
                        // `reason = 0` (`DecoderNeedKeyframe`)，不可用 `1` (`WatchdogStall`)，
                        // 避免被控端在 450ms 后抑制关键帧请求。
                        maybe_request_idr(0, false);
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
                                active_codec = None;
                            }
                            {
                                let (lock, _) = &*mb_worker;
                                let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                                st.decode_queue.mark_broken();
                            }
                            maybe_request_idr(0, false);
                            continue;
                        }
                        if need_clock_reset {
                            drop(decoder.take());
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
                                decoder = None;
                                active_codec = None;
                                {
                                    let (lock, _) = &*mb_worker;
                                    let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                                    st.decode_queue.mark_broken();
                                }
                                maybe_request_idr(2, false);
                                continue;
                            }
                        }
                    }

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

                    let decode_res = {
                        let Some(dec) = decoder.as_mut() else {
                            continue;
                        };
                        dec.decode(&pkt.data, kind, deadline_ts)
                    };

                    match decode_res {
                        Ok(DecodeOutput::Frame(decoded)) => {
                            let target_sz = (decoded.width.max(2), decoded.height.max(2));
                            if target_sz != current_render_size
                                && renderer.resize(target_sz).is_ok()
                            {
                                current_render_size = target_sz;
                            }
                            if pkt.is_keyframe() {
                                let (lock, _) = &*mb_worker;
                                let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                                st.decode_queue.mark_idr_decoded();
                            }
                            let present_res = renderer.present(decoded);
                            let action = match &present_res {
                                Ok(_) => evaluate_present_outcome(Ok(()), &mut notified_first_frame),
                                Err(err) => {
                                    let err_text = err.to_string();
                                    eprintln!(
                                        "[rc-dock-proxy] window({window_id}) present failed \
                                         (first_frame={notified_first_frame}): {err_text}"
                                    );
                                    evaluate_present_outcome(
                                        Err(err_text.as_str()),
                                        &mut notified_first_frame,
                                    )
                                }
                            };
                            match action {
                                PresentOutcomeAction::PresentedFirstFrame => {
                                    consecutive_rebuilds = 0;
                                    if let Some(cb) = &on_first_frame {
                                        cb(window_id, target_sz.0, target_sz.1);
                                    }
                                    if pkt.is_keyframe() {
                                        if let Some(cb) = &on_idr_decoded {
                                            cb(window_id, pkt.timestamp_us);
                                        }
                                    }
                                }
                                PresentOutcomeAction::PresentedSubsequent => {
                                    consecutive_rebuilds = 0;
                                    if pkt.is_keyframe() {
                                        if let Some(cb) = &on_idr_decoded {
                                            cb(window_id, pkt.timestamp_us);
                                        }
                                    }
                                }
                                PresentOutcomeAction::TransientErrorKeepPlaceholder => {
                                    // 浮动弹窗/菜单首帧同步呈现失败（如瞬态 `nextDrawable == None`）时，
                                    // 独立解码线程按 `[80, 160, 320]ms` 在条件变量上有限等待，超时仍无新帧则
                                    // 断链并直接请求 `DecoderNeedKeyframe (0)`，避免静止菜单永久黑屏或占位。
                                    const POPOVER_FIRST_PRESENT_RETRY_DELAYS_MS: [u64; 3] =
                                        [80, 160, 320];
                                    if options.is_popover
                                        && !notified_first_frame
                                        && popover_first_present_retries
                                            < POPOVER_FIRST_PRESENT_RETRY_DELAYS_MS.len()
                                    {
                                        let delay = Duration::from_millis(
                                            POPOVER_FIRST_PRESENT_RETRY_DELAYS_MS
                                                [popover_first_present_retries],
                                        );
                                        let deadline = Instant::now() + delay;
                                        let (should_break, should_req_idr) = {
                                            let (lock, cv) = &*mb_worker;
                                            let mut st =
                                                lock.lock().unwrap_or_else(|e| e.into_inner());
                                            loop {
                                                if st.stop {
                                                    break (true, false);
                                                }
                                                if st.decode_queue.has_work() {
                                                    break (false, false);
                                                }
                                                let now = Instant::now();
                                                if now >= deadline {
                                                    st.decode_queue.mark_broken();
                                                    break (false, true);
                                                }
                                                let (guard, _) = cv
                                                    .wait_timeout(
                                                        st,
                                                        deadline.saturating_duration_since(now),
                                                    )
                                                    .unwrap_or_else(|e| e.into_inner());
                                                st = guard;
                                            }
                                        };
                                        if should_break {
                                            break;
                                        }
                                        if should_req_idr {
                                            popover_first_present_retries += 1;
                                            maybe_request_idr(0, true);
                                        }
                                    }
                                }
                                PresentOutcomeAction::WorkerExitedRecover => {
                                    const MAX_CONSECUTIVE_RENDERER_REBUILDS: u32 = 3;
                                    let stopped = {
                                        let (lock, _) = &*mb_worker;
                                        lock.lock().unwrap_or_else(|e| e.into_inner()).stop
                                    };
                                    if stopped {
                                        break;
                                    }
                                    if consecutive_rebuilds >= MAX_CONSECUTIVE_RENDERER_REBUILDS {
                                        eprintln!(
                                            "[rc-dock-proxy] window({window_id}) reached max consecutive MetalRenderer rebuilds ({MAX_CONSECUTIVE_RENDERER_REBUILDS}); stopping worker"
                                        );
                                        {
                                            let (lock, _) = &*mb_worker;
                                            let mut st =
                                                lock.lock().unwrap_or_else(|e| e.into_inner());
                                            st.decode_queue.mark_broken();
                                        }
                                        break;
                                    }
                                    consecutive_rebuilds += 1;
                                    let rebuild_cfg =
                                        options.build_metal_renderer_config(current_render_size);
                                    // 在旧 renderer 释放前借用其强持有的 `CAMetalLayer` 重建新的呈现线程。
                                    match MetalRenderer::from_raw_layer(
                                        renderer.layer_ptr(),
                                        rebuild_cfg,
                                    ) {
                                        Ok(mut rebuilt) => {
                                            rebuilt.set_pacing_fps(pacing_fps);
                                            renderer = rebuilt;
                                            {
                                                let (lock, _) = &*mb_worker;
                                                let mut st =
                                                    lock.lock().unwrap_or_else(|e| e.into_inner());
                                                st.decode_queue.mark_broken();
                                            }
                                            maybe_request_idr(0, false);
                                        }
                                        Err(rebuild_err) => {
                                            eprintln!(
                                                "[rc-dock-proxy] window({window_id}) rebuild MetalRenderer failed: {rebuild_err}"
                                            );
                                            {
                                                let (lock, _) = &*mb_worker;
                                                let mut st =
                                                    lock.lock().unwrap_or_else(|e| e.into_inner());
                                                st.decode_queue.mark_broken();
                                            }
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                        Ok(DecodeOutput::NeedKeyframe) => {
                            {
                                let (lock, _) = &*mb_worker;
                                let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                                st.decode_queue.mark_broken();
                            }
                            maybe_request_idr(0, false);
                        }
                        Ok(DecodeOutput::Nothing) => {}
                        Err(err) => {
                            // STAB-P0-12：睡眠唤醒或连续解码失败后 `VTDecompressionSession` 可能进入永久失效态；
                            // 必须彻底销毁重建 `VtDecoder` 与 `active_codec`，绝不能仅 `flush()`，
                            // 确保下一帧 IDR 构造全新 `VTDecompressionSession` 并杜绝 4Hz IDR 风暴。
                            eprintln!(
                                "[rc-dock-proxy] window({window_id}) decode error, resetting VtDecoder: {err}"
                            );
                            decoder = None;
                            active_codec = None;
                            {
                                let (lock, _) = &*mb_worker;
                                let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                                st.decode_queue.mark_broken();
                            }
                            maybe_request_idr(2, false);
                        }
                    }
                }
                // 明确在此线程退出前先销毁解码器再销毁渲染器（释放 GPU 资源并 flush 纹理缓存）。
                drop(decoder);
                drop(renderer);
            })
            .map_err(|e| format!("spawn window decode thread({window_id}): {e}"))?;

        Ok(Self {
            mailbox,
            worker: Some(worker),
        })
    }

    /// 推入一帧压缩视频包（严格保序 FIFO，绝不静默覆盖单帧 P 帧，断链或滞后超阈自动请求新 IDR）。
    pub fn enqueue(&self, pkt: EncodedVideoPacket) {
        let (lock, cv) = &*self.mailbox;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        if st.stop {
            return;
        }
        st.decode_queue.enqueue(pkt);
        cv.notify_one();
    }

    /// 立即置位补发 IDR 标志并唤醒解码线程发送 `RequestIdr(reason = 0)`（用于冷启动 `early_video` 溢出恢复）。
    pub fn request_idr_now(&self) {
        let (lock, cv) = &*self.mailbox;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        if st.stop {
            return;
        }
        st.decode_queue.request_idr_now();
        cv.notify_one();
    }

    /// 非阻塞请求停止解码线程并立即清空待解码队列（置 `stop = true` 并 `cv.notify_all()`，不等待 `join`）。
    pub fn request_stop_nonblocking(&self) {
        let (lock, cv) = &*self.mailbox;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        st.stop = true;
        st.decode_queue.clear();
        cv.notify_all();
    }

    /// 查询当前管线是否已收到停止请求（用于状态诊断与非阻塞停机单测）。
    #[must_use]
    pub fn is_stop_requested(&self) -> bool {
        let (lock, _) = &*self.mailbox;
        lock.lock().unwrap_or_else(|e| e.into_inner()).stop
    }

    /// STAB-P0-11：立即发非阻塞停机信号，并将 `self` 移交共享有界后台回收线程 `rc-win-proxy-reaper`
    /// 异步完成 `join()`、`VtDecoder` 与 `MetalRenderer` 释放，绝不阻塞 AppKit 主线程。
    pub fn drop_in_background(self) {
        self.request_stop_nonblocking();
        enqueue_reaper_job(Box::new(move || {
            drop(self);
        }));
    }
}

impl Drop for WindowVideoPipeline {
    fn drop(&mut self) {
        self.request_stop_nonblocking();
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

/// 等待超时工具（保留给未来单窗帧节拍诊断用）。
#[allow(dead_code)]
pub(crate) const DECODE_POLL_SLICE: Duration = Duration::from_millis(8);
