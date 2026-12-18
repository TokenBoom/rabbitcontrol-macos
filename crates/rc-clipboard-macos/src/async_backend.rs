//! macOS 系统剪贴板异步后台工作线程封装（纯安全 Rust，零 `unsafe`）。
//!
//! 防止双 Mac 通用剪贴板（Universal Clipboard / Handoff）引发的
//! `PasteboardSynchronize` / `PasteboardCopyItemFlavorData` 同步 XPC 阻塞
//! （典型 5–10 秒）拖死被控端 / 控制端 120Hz 媒体主循环。
//!
//! 设计要点：
//! - 生产路径使用进程级惰性单后台工作线程（[`OnceLock`]），全局至多 1 条
//!   `rc-clipboard-macos` 线程；无活跃会话时在 [`Condvar`] 上完全休眠（0 CPU、0 XPC）。
//! - 主线程调用 `shared_system()` / `change_count()` / `read_text()` / `write_text()` /
//!   `Drop` 均在微秒级返回，严禁持锁调用任何 Pasteboard FFI；其中 `change_count()`
//!   走 `AtomicU64` 零锁快读。
//! - 严守 `ClipboardChannel` CB5（写入回声抑制）与 CB6（`active_handles: 0 -> 1`
//!   静默基线对齐，绝不外发会话前本机旧剪贴板内容）。

#![deny(unsafe_code)]

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use rc_session::clipboard::ClipboardBackend;
use rc_types::Result;

use crate::NspasteboardBackend;

/// 后台工作线程轮询本机系统剪贴板周期（50ms，兼顾 B4 <200ms 预算与低 XPC 负载）。
const POLL_INTERVAL: Duration = Duration::from_millis(50);

/// 收到即时唤醒（获焦 / 粘贴前）时允许的最小轮询间隔（10ms，防止按键连发触发 XPC 空转）。
const MIN_NUDGE_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// 后台读取瞬态失败（如 XPC 短暂不可用或延迟 flavor 尚在物化）时的单代最大重试次数。
const MAX_READ_RETRY_ATTEMPTS: u8 = 6;

/// 可停止独立工作线程析构时的有界等待上限（避免卡死后端拖慢退出）。
const STOPPABLE_WORKER_DROP_TIMEOUT: Duration = Duration::from_millis(150);

pub(crate) type BackendFactory =
    Box<dyn FnMut() -> Result<Box<dyn ClipboardBackend>> + Send + 'static>;

pub(crate) struct WorkerState {
    pub(crate) local_change_count: u64,
    pub(crate) local_latest_text: Option<String>,
    pub(crate) write_gen: u64,
    pub(crate) last_writer_handle_id: u64,
    pub(crate) pending_write: Option<(u64, String)>,
    pub(crate) active_handles: usize,
    pub(crate) baseline_gen: u64,
    pub(crate) poll_nudge_gen: u64,
    pub(crate) stop: bool,
    pub(crate) exited: bool,
}

impl WorkerState {
    fn new() -> Self {
        Self {
            local_change_count: 0,
            local_latest_text: None,
            write_gen: 0,
            last_writer_handle_id: 0,
            pending_write: None,
            active_handles: 0,
            baseline_gen: 0,
            poll_nudge_gen: 0,
            stop: false,
            exited: false,
        }
    }
}

pub(crate) struct PasteboardWorker {
    pub(crate) state: Mutex<WorkerState>,
    pub(crate) cv: Condvar,
    local_change_count_atomic: AtomicU64,
    write_gen_atomic: AtomicU64,
    last_failed_write_gen_atomic: AtomicU64,
    write_error_count_atomic: AtomicU64,
    next_handle_id: AtomicU64,
    stoppable: bool,
}

static GLOBAL_WORKER: OnceLock<Arc<PasteboardWorker>> = OnceLock::new();

impl PasteboardWorker {
    fn new_inner(stoppable: bool) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(WorkerState::new()),
            cv: Condvar::new(),
            local_change_count_atomic: AtomicU64::new(0),
            write_gen_atomic: AtomicU64::new(0),
            last_failed_write_gen_atomic: AtomicU64::new(0),
            write_error_count_atomic: AtomicU64::new(0),
            next_handle_id: AtomicU64::new(1),
            stoppable,
        })
    }

    #[cfg(test)]
    pub(crate) fn new_unstarted() -> Arc<Self> {
        let worker = Self::new_inner(false);
        worker
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .exited = true;
        worker
    }

    pub(crate) fn spawn(stoppable: bool, factory: BackendFactory) -> Arc<Self> {
        let worker = Self::new_inner(stoppable);
        let w = Arc::clone(&worker);
        let builder = thread::Builder::new().name("rc-clipboard-macos".to_string());
        if builder.spawn(move || run_worker_loop(w, factory)).is_err() {
            // 线程创建失败（极端 OS 资源耗尽）时标记 exited，保证可停止句柄 Drop 绝不卡死。
            let mut st = worker.state.lock().unwrap_or_else(|e| e.into_inner());
            st.exited = true;
            worker.cv.notify_all();
        }
        worker
    }

    pub(crate) fn acquire_handle(self: &Arc<Self>) -> AsyncPasteboardBackend {
        let mut handle_id = self.next_handle_id.fetch_add(1, Ordering::Relaxed);
        if handle_id == 0 {
            handle_id = self.next_handle_id.fetch_add(1, Ordering::Relaxed);
        }
        let initial_write_gen = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.active_handles = st.active_handles.saturating_add(1);
            if st.active_handles == 1 {
                st.baseline_gen = st.baseline_gen.wrapping_add(1);
            }
            st.write_gen
        };
        self.cv.notify_one();
        AsyncPasteboardBackend {
            worker: Arc::clone(self),
            handle_id,
            own_write_count: 0,
            pending_own_echo: false,
            own_last_written: None,
            seen_write_gen: initial_write_gen,
            reported_failed_write_gen: 0,
        }
    }
}

fn wait_for_retry_interval(worker: &PasteboardWorker, interval: Duration) -> bool {
    let deadline = Instant::now() + interval;
    let mut st = worker.state.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        if st.stop {
            return true;
        }
        if st.active_handles == 0 {
            return false;
        }
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        let (next, _) = worker
            .cv
            .wait_timeout(st, deadline.saturating_duration_since(now))
            .unwrap_or_else(|e| e.into_inner());
        st = next;
    }
}

pub(crate) fn wait_for_poll_interval(
    worker: &PasteboardWorker,
    seen_baseline_gen: u64,
    seen_nudge_gen: u64,
    last_poll_at: Instant,
    interval: Duration,
) -> bool {
    let normal_deadline = last_poll_at + interval;
    let mut st = worker.state.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        if st.stop {
            return true;
        }
        if st.active_handles == 0
            || st.pending_write.is_some()
            || st.baseline_gen != seen_baseline_gen
        {
            return false;
        }
        let effective_deadline = if st.poll_nudge_gen != seen_nudge_gen {
            (last_poll_at + MIN_NUDGE_POLL_INTERVAL).min(normal_deadline)
        } else {
            normal_deadline
        };
        let now = Instant::now();
        if now >= effective_deadline {
            return false;
        }
        let (next, _) = worker
            .cv
            .wait_timeout(st, effective_deadline.saturating_duration_since(now))
            .unwrap_or_else(|e| e.into_inner());
        st = next;
    }
}

fn run_worker_loop(worker: Arc<PasteboardWorker>, mut factory: BackendFactory) {
    let mut raw: Option<Box<dyn ClipboardBackend>> = None;
    let mut raw_last_count: u64 = 0;
    let mut seen_baseline_gen: u64 = 0;
    let mut retry_state: Option<(u64, u8)> = None;

    loop {
        // 1) 无活跃句柄时彻底挂起在 Condvar 上（0 CPU、0 XPC）。
        let cur_baseline_gen = {
            let mut st = worker.state.lock().unwrap_or_else(|e| e.into_inner());
            while !st.stop && st.active_handles == 0 {
                retry_state = None;
                st = worker.cv.wait(st).unwrap_or_else(|e| e.into_inner());
            }
            if st.stop {
                break;
            }
            st.baseline_gen
        };

        // 2) 惰性初始化真实 Pasteboard 后端（全程在工作线程内创建与释放，严禁持锁调用 FFI）。
        if raw.is_none() {
            match factory() {
                Ok(mut backend) => {
                    if let Ok(c) = backend.change_count() {
                        raw_last_count = c;
                    }
                    retry_state = None;
                    seen_baseline_gen = cur_baseline_gen;
                    raw = Some(backend);
                }
                Err(_) => {
                    // 后端尚未就绪（如 LoginWindow 或粘贴板服务短暂不可用）时必须按完整周期退避，
                    // 仅在停机或活跃句柄归 0 时提前醒来，绝不因 baseline_gen / pending_write / nudge 触发忙等空转。
                    if wait_for_retry_interval(&worker, POLL_INTERVAL) {
                        break;
                    }
                    continue;
                }
            }
        } else if seen_baseline_gen != cur_baseline_gen {
            // CB6 隐私基线对齐：从 active_handles == 0 休眠唤醒进入新会话时，静默同步本机
            // Pasteboard 游标，绝不递增共享 change_count 或把会话前旧内容外发给对端。
            if let Some(backend) = raw.as_mut() {
                if let Ok(c) = backend.change_count() {
                    raw_last_count = c;
                }
            }
            retry_state = None;
            seen_baseline_gen = cur_baseline_gen;
        }

        // 3) 取出待落盘远端写入单槽，并在 XPC 调用前采样当前 write_gen 与 poll_nudge_gen（防漏唤醒）。
        let (pending_write, observed_write_gen, observed_nudge_gen) = {
            let mut st = worker.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.stop {
                break;
            }
            if st.active_handles == 0 {
                retry_state = None;
                continue;
            }
            if st.baseline_gen != seen_baseline_gen {
                retry_state = None;
                continue;
            }
            (st.pending_write.take(), st.write_gen, st.poll_nudge_gen)
        };

        let Some(backend) = raw.as_mut() else {
            continue;
        };

        // 4) Step 1：优先落盘对端写入，紧接着刷新 raw_last_count 并跳过本轮轮询，
        //    彻底杜绝 NspasteboardBackend::write_text 自增 change_count 或失败回滚触发冗余回读。
        if let Some((gen, text)) = pending_write {
            retry_state = None;
            if let Err(err) = backend.write_text(&text) {
                eprintln!("[rc-clipboard-macos] async clipboard write failed: {err}");
                worker
                    .write_error_count_atomic
                    .fetch_add(1, Ordering::AcqRel);
                worker
                    .last_failed_write_gen_atomic
                    .store(gen, Ordering::Release);
                let mut st = worker.state.lock().unwrap_or_else(|e| e.into_inner());
                if st.write_gen == gen {
                    st.last_writer_handle_id = 0;
                }
            }
            if let Ok(c) = backend.change_count() {
                raw_last_count = c;
            }
            let has_more_writes = {
                let st = worker.state.lock().unwrap_or_else(|e| e.into_inner());
                if st.stop {
                    break;
                }
                st.pending_write.is_some()
            };
            if has_more_writes {
                continue;
            }
            let last_poll_at = Instant::now();
            if wait_for_poll_interval(
                &worker,
                seen_baseline_gen,
                observed_nudge_gen,
                last_poll_at,
                POLL_INTERVAL,
            ) {
                break;
            }
            continue;
        }

        // 5) Step 2：无锁轮询本机剪贴板变更；仅在 read_text() 成功后推进 raw_last_count，
        //    瞬态失败按同代最多重试 MAX_READ_RETRY_ATTEMPTS 次，防止单次 XPC/承诺抖动永久丢复制；
        //    回写共享快照前双重校验 baseline_gen 与 write_gen（ABA / CB6 双防护）。
        if let Ok(c) = backend.change_count() {
            if c != raw_last_count {
                match backend.read_text() {
                    Ok(text_opt) => {
                        raw_last_count = c;
                        retry_state = None;
                        let mut st = worker.state.lock().unwrap_or_else(|e| e.into_inner());
                        if !st.stop
                            && st.active_handles > 0
                            && st.baseline_gen == seen_baseline_gen
                            && st.write_gen == observed_write_gen
                            && st.pending_write.is_none()
                        {
                            st.local_latest_text = text_opt;
                            st.local_change_count = st.local_change_count.wrapping_add(1);
                            worker
                                .local_change_count_atomic
                                .store(st.local_change_count, Ordering::Release);
                        }
                    }
                    Err(err) => {
                        let attempts = match retry_state {
                            Some((target, n)) if target == c => n.saturating_add(1),
                            _ => 1,
                        };
                        if attempts == 1 {
                            eprintln!(
                                "[rc-clipboard-macos] async clipboard read failed (count={c}, retrying up to {MAX_READ_RETRY_ATTEMPTS}x): {err}"
                            );
                        }
                        if attempts >= MAX_READ_RETRY_ATTEMPTS {
                            eprintln!(
                                "[rc-clipboard-macos] async clipboard read exhausted {attempts} retries (count={c}), advancing cursor: {err}"
                            );
                            raw_last_count = c;
                            retry_state = None;
                        } else {
                            retry_state = Some((c, attempts));
                        }
                    }
                }
            } else {
                retry_state = None;
            }
        }

        let last_poll_at = Instant::now();
        if wait_for_poll_interval(
            &worker,
            seen_baseline_gen,
            observed_nudge_gen,
            last_poll_at,
            POLL_INTERVAL,
        ) {
            break;
        }
    }

    drop(raw);
    let mut st = worker.state.lock().unwrap_or_else(|e| e.into_inner());
    st.exited = true;
    worker.cv.notify_all();
}

/// 非阻塞异步 macOS 系统剪贴板后端句柄（委托进程级单后台工作线程执行 Pasteboard XPC）。
///
/// 多会话隔离设计：
/// - `worker.local_change_count_atomic` 仅在本机外部复制触发 Step 2 时递增（经 `local_copy_generation()` 暴露），
///   任意句柄的 `write_text()` 绝不递增共享计数，杜绝远端 A 写入被远端 B 或本机被控端误读外发；
/// - 每个句柄维护独立的 `own_write_count` 与 `own_last_written`，完整保留单句柄 CB5 回声抑制契约。
pub struct AsyncPasteboardBackend {
    worker: Arc<PasteboardWorker>,
    handle_id: u64,
    own_write_count: u64,
    pending_own_echo: bool,
    own_last_written: Option<(u64, String)>,
    seen_write_gen: u64,
    reported_failed_write_gen: u64,
}

impl AsyncPasteboardBackend {
    /// 获取指向进程级共享异步系统剪贴板工作线程的轻量句柄（0ms 非阻塞返回）。
    pub fn shared_system() -> Self {
        let worker = GLOBAL_WORKER.get_or_init(|| {
            PasteboardWorker::spawn(
                false,
                Box::new(|| {
                    NspasteboardBackend::new().map(|b| Box::new(b) as Box<dyn ClipboardBackend>)
                }),
            )
        });
        worker.acquire_handle()
    }

    /// 返回底层后台工作线程累计发生的剪贴板写入失败次数（用于观测与回归验证）。
    pub fn write_error_count(&self) -> u64 {
        self.worker.write_error_count_atomic.load(Ordering::Acquire)
    }
}

impl Drop for AsyncPasteboardBackend {
    fn drop(&mut self) {
        let mut st = self.worker.state.lock().unwrap_or_else(|e| e.into_inner());
        st.active_handles = st.active_handles.saturating_sub(1);
        if st.active_handles == 0 {
            // 清除已结束会话末拍残余远端写入与内存明文快照，避免新会话激活时误覆盖本机剪贴板或滞留旧隐私。
            st.pending_write = None;
            st.local_latest_text = None;
            if self.worker.stoppable {
                st.stop = true;
                self.worker.cv.notify_all();
                let deadline = Instant::now() + STOPPABLE_WORKER_DROP_TIMEOUT;
                while !st.exited {
                    let now = Instant::now();
                    if now >= deadline {
                        break;
                    }
                    let (next, _) = self
                        .worker
                        .cv
                        .wait_timeout(st, deadline.saturating_duration_since(now))
                        .unwrap_or_else(|e| e.into_inner());
                    st = next;
                }
            }
        }
    }
}

impl ClipboardBackend for AsyncPasteboardBackend {
    fn change_count(&mut self) -> Result<u64> {
        if self.pending_own_echo {
            self.pending_own_echo = false;
            let failed_self = self.seen_write_gen != 0
                && self
                    .worker
                    .last_failed_write_gen_atomic
                    .load(Ordering::Acquire)
                    == self.seen_write_gen;
            if failed_self {
                // 后台写入已失败：不伪造自增 own_write_count，并交由随后的 take_external_invalidation 清理通道缓存。
                self.own_last_written = None;
            } else if self.worker.write_gen_atomic.load(Ordering::Acquire) == self.seen_write_gen {
                self.own_write_count = self.own_write_count.wrapping_add(1);
            } else {
                // 本句柄自写尚未被泵消费就已被他路句柄写入覆盖：放弃自增，防止触发虚假 `read_text()`（P0-1）。
                self.own_last_written = None;
            }
        }
        Ok(self
            .worker
            .local_change_count_atomic
            .load(Ordering::Acquire)
            .wrapping_add(self.own_write_count))
    }

    fn local_copy_generation(&self) -> Option<u64> {
        Some(
            self.worker
                .local_change_count_atomic
                .load(Ordering::Acquire),
        )
    }

    fn read_text(&mut self) -> Result<Option<String>> {
        let st = self.worker.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((written_at_local, ref text)) = self.own_last_written {
            if written_at_local == st.local_change_count
                && st.last_writer_handle_id == self.handle_id
            {
                return Ok(Some(text.clone()));
            }
            self.own_last_written = None;
        }
        Ok(st.local_latest_text.clone())
    }

    fn write_text(&mut self, text: &str) -> Result<()> {
        let owned = text.to_string();
        let (cur_local_count, new_write_gen) = {
            let mut st = self.worker.state.lock().unwrap_or_else(|e| e.into_inner());
            st.write_gen = st.write_gen.wrapping_add(1);
            let write_gen = st.write_gen;
            st.last_writer_handle_id = self.handle_id;
            // 系统剪贴板已被远端写入覆盖：立即作废旧的本机复制明文快照，杜绝隐私滞留或失焦会话获焦复活（P1-1）。
            st.local_latest_text = None;
            st.pending_write = Some((write_gen, owned.clone()));
            self.worker
                .write_gen_atomic
                .store(write_gen, Ordering::Release);
            (st.local_change_count, write_gen)
        };
        self.pending_own_echo = true;
        self.own_last_written = Some((cur_local_count, owned));
        self.seen_write_gen = new_write_gen;
        self.worker.cv.notify_one();
        Ok(())
    }

    fn on_epoch_reset(&mut self) {
        self.pending_own_echo = false;
        self.own_last_written = None;
        self.seen_write_gen = self.worker.write_gen_atomic.load(Ordering::Acquire);
        self.reported_failed_write_gen = self
            .worker
            .last_failed_write_gen_atomic
            .load(Ordering::Acquire);
    }

    fn take_external_invalidation(&mut self) -> bool {
        let cur_write_gen = self.worker.write_gen_atomic.load(Ordering::Acquire);
        if cur_write_gen == self.seen_write_gen {
            let failed_gen = self
                .worker
                .last_failed_write_gen_atomic
                .load(Ordering::Acquire);
            if self.seen_write_gen != 0
                && failed_gen == self.seen_write_gen
                && self.reported_failed_write_gen != self.seen_write_gen
            {
                self.reported_failed_write_gen = self.seen_write_gen;
                self.pending_own_echo = false;
                self.own_last_written = None;
                return true;
            }
            return false;
        }
        let invalidated = {
            let st = self.worker.state.lock().unwrap_or_else(|e| e.into_inner());
            self.seen_write_gen = st.write_gen;
            st.last_writer_handle_id != self.handle_id
        };
        if invalidated {
            self.pending_own_echo = false;
            self.own_last_written = None;
        }
        invalidated
    }

    fn request_immediate_poll(&mut self) {
        {
            let mut st = self.worker.state.lock().unwrap_or_else(|e| e.into_inner());
            st.poll_nudge_gen = st.poll_nudge_gen.wrapping_add(1);
        }
        self.worker.cv.notify_one();
    }
}
