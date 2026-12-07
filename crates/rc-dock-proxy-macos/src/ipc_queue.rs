//! 子进程异步写通道与按窗口隔离的有界保链队列（控制帧绝对优先 + 多窗视频公平轮询 + 延迟编码）。

use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

use crate::ipc::{configure_ipc_socket_fd, write_all_framed, CHILD_VIDEO_QUEUE_PER_WINDOW_CAP};
use crate::ipc_proto::{PendingBuffer, IPC_FRAME_HEADER_LEN, VIDEO_FLAG_KEYFRAME};

/// 单条子进程写通道控制帧队列最大有界容量（P2-2：溢出即关闭并淘汰卡死子进程通道，防止父进程 OOM）。
pub const CHILD_CONTROL_QUEUE_CAP: usize = 512;

/// 单窗口视频帧推入 [`ChannelQueue`] 后的结果（区分正常入队、关闭与参考链断裂）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoEnqueueOutcome {
    /// 已顺序入队。
    Enqueued,
    /// 写通道已关闭。
    Closed,
    /// 本次非关键帧触发队列满载断链（已整链清空并标记 `broken_windows`，调用方应立即请求新 IDR）。
    ChainBrokenNow,
    /// 该窗口已处于断链等待 IDR 态，非关键帧已静默丢弃。
    DroppedWhileBroken,
}

/// 视频快路径转发结果（供服务端区分「无路由」与「参考链断裂」）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoForwardOutcome {
    /// 已命中路由并成功投递或进入冷启动缓冲。
    Forwarded,
    /// 尚无对应窗口或流路由。
    NoRoute,
    /// 命中路由但触发队列满载断链（已清空残缺 P 帧并触发断链回调）。
    ChainBrokenNow,
    /// 命中路由但该窗口已处于断链等待 IDR 态或通道已关闭，帧已静默丢弃。
    Dropped,
}

/// 子进程写线程内部队列：控制帧无阻塞高优先队列 + 按 `window_id` 隔离的有界保链视频帧队列。
#[derive(Debug, Default)]
pub struct ChannelQueue {
    /// 控制帧优先队列（永不因视频积压被丢弃，且始终优先于视频帧写出）。
    control: VecDeque<Vec<u8>>,
    /// 按 `window_id` 隔离的有界视频队列（单窗 ≤ [`CHILD_VIDEO_QUEUE_PER_WINDOW_CAP`] 帧）。
    video_by_window: HashMap<u32, VecDeque<Vec<u8>>>,
    /// 多窗公平轮询出队序列（仅包含当前非空的 `window_id`）。
    video_window_order: VecDeque<u32>,
    /// 已因溢出或冷启动断链需要等待新 IDR 恢复的窗口集合。
    broken_windows: HashSet<u32>,
    closed: bool,
}

impl ChannelQueue {
    /// 新建空通道队列。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 推入一条控制帧（通道已关闭或达到 [`CHILD_CONTROL_QUEUE_CAP`] 上限时关闭队列清空缓冲并返回 `false`，P2-2）。
    pub fn push_control(&mut self, bytes: Vec<u8>) -> bool {
        if self.closed {
            return false;
        }
        if self.control.len() >= CHILD_CONTROL_QUEUE_CAP {
            self.closed = true;
            self.control.clear();
            self.video_by_window.clear();
            self.video_window_order.clear();
            self.broken_windows.clear();
            return false;
        }
        self.control.push_back(bytes);
        true
    }

    /// 返回当前排队中的控制帧条数。
    #[must_use]
    pub fn control_len(&self) -> usize {
        self.control.len()
    }

    /// 返回当前通道队列是否已关闭（含因控制帧溢出强制熔断）。
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.closed
    }

    /// 显式将指定窗口标记为参考链断裂，并清空该窗所有待发残缺 P 帧。
    pub fn mark_window_broken(&mut self, window_id: u32) {
        self.video_by_window.remove(&window_id);
        self.video_window_order.retain(|&wid| wid != window_id);
        self.broken_windows.insert(window_id);
    }

    /// 彻底移除指定窗口的待发视频帧、轮询项与断链标记（窗口关闭或解绑路由时调用）。
    pub fn remove_window(&mut self, window_id: u32) {
        self.video_by_window.remove(&window_id);
        self.video_window_order.retain(|&wid| wid != window_id);
        self.broken_windows.remove(&window_id);
    }

    /// 查询指定窗口当前是否处于断链等待 IDR 态。
    #[must_use]
    pub fn is_window_broken(&self, window_id: u32) -> bool {
        self.broken_windows.contains(&window_id)
    }

    /// 延迟编码推入视频帧：先检查关闭、断链与满载状态，仅确认会入队时才执行 `encode` 闭包。
    pub fn push_video_lazy<F>(
        &mut self,
        window_id: u32,
        is_keyframe: bool,
        encode: F,
    ) -> VideoEnqueueOutcome
    where
        F: FnOnce() -> Vec<u8>,
    {
        if self.closed {
            return VideoEnqueueOutcome::Closed;
        }
        if is_keyframe {
            self.broken_windows.remove(&window_id);
            let was_empty = !self.video_by_window.contains_key(&window_id);
            let q = self.video_by_window.entry(window_id).or_default();
            q.clear();
            q.push_back(encode());
            if was_empty {
                self.video_window_order.push_back(window_id);
            }
            return VideoEnqueueOutcome::Enqueued;
        }
        if self.broken_windows.contains(&window_id) {
            return VideoEnqueueOutcome::DroppedWhileBroken;
        }
        let is_full = self
            .video_by_window
            .get(&window_id)
            .is_some_and(|q| q.len() >= CHILD_VIDEO_QUEUE_PER_WINDOW_CAP);
        if is_full {
            self.mark_window_broken(window_id);
            return VideoEnqueueOutcome::ChainBrokenNow;
        }
        let was_empty = !self.video_by_window.contains_key(&window_id);
        let q = self.video_by_window.entry(window_id).or_default();
        q.push_back(encode());
        if was_empty {
            self.video_window_order.push_back(window_id);
        }
        VideoEnqueueOutcome::Enqueued
    }

    /// 推入一条视频帧：
    /// - IDR：清除断链标记并清空该窗旧积压后入队；
    /// - 非关键帧：若已断链则立即丢弃；若满载则整链清空、标记断链并返回 [`VideoEnqueueOutcome::ChainBrokenNow`]。
    pub fn push_video(
        &mut self,
        window_id: u32,
        is_keyframe: bool,
        bytes: Vec<u8>,
    ) -> VideoEnqueueOutcome {
        self.push_video_lazy(window_id, is_keyframe, || bytes)
    }

    /// 将冷启动 [`PendingBuffer`] 原子排入本通道队列（在通道挂入路由表前执行，杜绝实况帧插队）。
    ///
    /// 若 `PendingBuffer` 中某窗口已断链或入队时溢出，则在 [`ChannelQueue`] 中同步标记该窗断链，
    /// 返回所有需要立即补发 IDR 的 `window_id` 列表。
    pub fn drain_pending(&mut self, pending: PendingBuffer) -> Vec<u32> {
        if self.closed {
            return Vec::new();
        }
        let (controls, windows, broken) = pending.drain_parts_with_broken();
        for frame_bytes in controls {
            if !self.push_control(frame_bytes) {
                return Vec::new();
            }
        }
        let mut newly_broken: Vec<u32> = broken.iter().copied().collect();
        for wid in &broken {
            self.mark_window_broken(*wid);
        }
        for (wid, frames) in windows {
            if broken.contains(&wid) {
                continue;
            }
            if frames.len() > CHILD_VIDEO_QUEUE_PER_WINDOW_CAP {
                self.mark_window_broken(wid);
                newly_broken.push(wid);
                continue;
            }
            for frame_bytes in frames {
                let is_key = frame_bytes
                    .get(IPC_FRAME_HEADER_LEN + 1)
                    .is_some_and(|flags| (*flags & VIDEO_FLAG_KEYFRAME) != 0);
                if matches!(
                    self.push_video(wid, is_key, frame_bytes),
                    VideoEnqueueOutcome::ChainBrokenNow
                ) {
                    newly_broken.push(wid);
                    break;
                }
            }
        }
        newly_broken.sort_unstable();
        newly_broken.dedup();
        newly_broken
    }

    /// 按「控制帧绝对优先、多窗视频公平轮询」取出下一条待写出的完整帧字节。
    pub fn pop_next(&mut self) -> Option<Vec<u8>> {
        if let Some(ctrl) = self.control.pop_front() {
            return Some(ctrl);
        }
        while let Some(wid) = self.video_window_order.pop_front() {
            if let Some(q) = self.video_by_window.get_mut(&wid) {
                if let Some(frame) = q.pop_front() {
                    if q.is_empty() {
                        self.video_by_window.remove(&wid);
                    } else {
                        self.video_window_order.push_back(wid);
                    }
                    return Some(frame);
                }
                self.video_by_window.remove(&wid);
            }
        }
        None
    }

    /// 当前是否有待写出的控制帧或视频帧。
    #[must_use]
    pub fn has_pending(&self) -> bool {
        !self.control.is_empty() || !self.video_window_order.is_empty()
    }
}

/// 发往单个子进程的异步写通道（独立写线程，零阻塞视频接收回调，控制帧绝对优先）。
pub(crate) struct ChildChannel {
    pub(crate) generation: u64,
    pub(crate) pid: u32,
    queue: Arc<(Mutex<ChannelQueue>, Condvar)>,
    shutdown_stream: Mutex<Option<UnixStream>>,
    closed: AtomicBool,
}

impl ChildChannel {
    pub(crate) fn spawn(
        app_key: &str,
        generation: u64,
        pid: u32,
        mut write_stream: UnixStream,
    ) -> io::Result<Arc<Self>> {
        let shutdown_clone = write_stream.try_clone()?;
        configure_ipc_socket_fd(shutdown_clone.as_raw_fd())?;
        let queue = Arc::new((Mutex::new(ChannelQueue::default()), Condvar::new()));
        let ch = Arc::new(Self {
            generation,
            pid,
            queue: Arc::clone(&queue),
            shutdown_stream: Mutex::new(Some(shutdown_clone)),
            closed: AtomicBool::new(false),
        });
        let ch_weak = Arc::downgrade(&ch);
        let safe_prefix: String = app_key.chars().filter(|&c| c != '\0').take(12).collect();
        let thread_name = format!("rc-dock-tx-{safe_prefix}");
        let _ = thread::Builder::new().name(thread_name).spawn(move || {
            let (lock, cvar) = &*queue;
            loop {
                let bytes = {
                    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                    while !guard.has_pending() && !guard.closed {
                        guard = cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
                    }
                    if guard.closed {
                        break;
                    }
                    let Some(frame) = guard.pop_next() else {
                        continue;
                    };
                    frame
                };
                if write_all_framed(&mut write_stream, &bytes).is_err() {
                    if let Some(strong) = ch_weak.upgrade() {
                        strong.close();
                    }
                    break;
                }
            }
            let _ = write_stream.shutdown(std::net::Shutdown::Both);
        });
        Ok(ch)
    }

    pub(crate) fn send_control_bytes(&self, bytes: Vec<u8>) -> bool {
        if self.closed.load(Ordering::Acquire) {
            return false;
        }
        let (lock, cvar) = &*self.queue;
        let ok = {
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            guard.push_control(bytes)
        };
        if ok {
            cvar.notify_one();
            true
        } else {
            self.close();
            false
        }
    }

    pub(crate) fn send_video_lazy<F>(
        &self,
        window_id: u32,
        is_keyframe: bool,
        encode: F,
    ) -> VideoEnqueueOutcome
    where
        F: FnOnce() -> Vec<u8>,
    {
        if self.closed.load(Ordering::Acquire) {
            return VideoEnqueueOutcome::Closed;
        }
        let (lock, cvar) = &*self.queue;
        let outcome = {
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            guard.push_video_lazy(window_id, is_keyframe, encode)
        };
        if outcome == VideoEnqueueOutcome::Enqueued {
            cvar.notify_one();
        }
        outcome
    }

    pub(crate) fn mark_window_broken(&self, window_id: u32) {
        let (lock, _) = &*self.queue;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        guard.mark_window_broken(window_id);
    }

    pub(crate) fn remove_window(&self, window_id: u32) {
        let (lock, _) = &*self.queue;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        guard.remove_window(window_id);
    }

    pub(crate) fn seed_pending_before_publish(&self, pending: PendingBuffer) -> Vec<u32> {
        let (lock, cvar) = &*self.queue;
        let (broken, has_pending, overflowed) = {
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            let broken = guard.drain_pending(pending);
            let has_pending = guard.has_pending();
            let overflowed = guard.closed;
            (broken, has_pending, overflowed)
        };
        if overflowed {
            self.close();
        } else if has_pending {
            cvar.notify_one();
        }
        broken
    }

    pub(crate) fn close(&self) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        let (lock, cvar) = &*self.queue;
        {
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            guard.closed = true;
            guard.control.clear();
            guard.video_by_window.clear();
            guard.video_window_order.clear();
            guard.broken_windows.clear();
        }
        cvar.notify_all();
        if let Some(stream) = self
            .shutdown_stream
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
    }
}
