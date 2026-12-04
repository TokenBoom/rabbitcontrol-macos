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

/// 可停止独立工作线程析构时的有界等待上限（避免卡死后端拖慢退出）。
const STOPPABLE_WORKER_DROP_TIMEOUT: Duration = Duration::from_millis(150);

pub(crate) type BackendFactory =
    Box<dyn FnMut() -> Result<Box<dyn ClipboardBackend>> + Send + 'static>;

pub(crate) struct WorkerState {
    pub(crate) change_count: u64,
    pub(crate) latest_text: Option<String>,
    pub(crate) write_gen: u64,
    pub(crate) pending_write: Option<(u64, String)>,
    pub(crate) active_handles: usize,
    pub(crate) baseline_gen: u64,
    pub(crate) stop: bool,
    pub(crate) exited: bool,
}

impl WorkerState {
    fn new() -> Self {
        Self {
            change_count: 0,
            latest_text: None,
            write_gen: 0,
            pending_write: None,
            active_handles: 0,
            baseline_gen: 0,
            stop: false,
            exited: false,
        }
    }
}

pub(crate) struct PasteboardWorker {
    pub(crate) state: Mutex<WorkerState>,
    pub(crate) cv: Condvar,
    change_count_atomic: AtomicU64,
    stoppable: bool,
}

static GLOBAL_WORKER: OnceLock<Arc<PasteboardWorker>> = OnceLock::new();

impl PasteboardWorker {
    pub(crate) fn spawn(stoppable: bool, factory: BackendFactory) -> Arc<Self> {
        let worker = Arc::new(Self {
            state: Mutex::new(WorkerState::new()),
            cv: Condvar::new(),
            change_count_atomic: AtomicU64::new(0),
            stoppable,
        });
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
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.active_handles = st.active_handles.saturating_add(1);
            if st.active_handles == 1 {
                st.baseline_gen = st.baseline_gen.wrapping_add(1);
            }
        }
        self.cv.notify_one();
        AsyncPasteboardBackend {
            worker: Arc::clone(self),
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

fn wait_for_poll_interval(
    worker: &PasteboardWorker,
    seen_baseline_gen: u64,
    interval: Duration,
) -> bool {
    let deadline = Instant::now() + interval;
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

fn run_worker_loop(worker: Arc<PasteboardWorker>, mut factory: BackendFactory) {
    let mut raw: Option<Box<dyn ClipboardBackend>> = None;
    let mut raw_last_count: u64 = 0;
    let mut seen_baseline_gen: u64 = 0;

    loop {
        // 1) 无活跃句柄时彻底挂起在 Condvar 上（0 CPU、0 XPC）。
        let cur_baseline_gen = {
            let mut st = worker.state.lock().unwrap_or_else(|e| e.into_inner());
            while !st.stop && st.active_handles == 0 {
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
                    seen_baseline_gen = cur_baseline_gen;
                    raw = Some(backend);
                }
                Err(_) => {
                    // 后端尚未就绪（如 LoginWindow 或粘贴板服务短暂不可用）时必须按完整周期退避，
                    // 仅在停机或活跃句柄归 0 时提前醒来，绝不因 baseline_gen / pending_write 触发忙等空转。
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
            seen_baseline_gen = cur_baseline_gen;
        }

        // 3) 取出待落盘远端写入单槽并记录当前 write_gen。
        let (pending_write, observed_write_gen) = {
            let mut st = worker.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.stop {
                break;
            }
            if st.active_handles == 0 {
                continue;
            }
            if st.baseline_gen != seen_baseline_gen {
                continue;
            }
            (st.pending_write.take(), st.write_gen)
        };

        let Some(backend) = raw.as_mut() else {
            continue;
        };

        // 4) Step 1：优先落盘对端写入，紧接着刷新 raw_last_count 并跳过本轮轮询，
        //    彻底杜绝 NspasteboardBackend::write_text 自增 change_count 触发冗余回读。
        if let Some((_gen, text)) = pending_write {
            let _ = backend.write_text(&text);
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
            if wait_for_poll_interval(&worker, seen_baseline_gen, POLL_INTERVAL) {
                break;
            }
            continue;
        }

        // 5) Step 2：无锁轮询本机剪贴板变更；回写共享快照前双重校验 baseline_gen 与 write_gen，
        //    防止跨会话陈旧读或滞后 XPC 覆盖更新的对端写入（ABA / CB6 双防护）。
        if let Ok(c) = backend.change_count() {
            if c != raw_last_count {
                raw_last_count = c;
                if let Ok(text_opt) = backend.read_text() {
                    let mut st = worker.state.lock().unwrap_or_else(|e| e.into_inner());
                    if !st.stop
                        && st.active_handles > 0
                        && st.baseline_gen == seen_baseline_gen
                        && st.write_gen == observed_write_gen
                        && st.pending_write.is_none()
                    {
                        st.latest_text = text_opt;
                        st.change_count = st.change_count.wrapping_add(1);
                        worker
                            .change_count_atomic
                            .store(st.change_count, Ordering::Release);
                    }
                }
            }
        }

        if wait_for_poll_interval(&worker, seen_baseline_gen, POLL_INTERVAL) {
            break;
        }
    }

    drop(raw);
    let mut st = worker.state.lock().unwrap_or_else(|e| e.into_inner());
    st.exited = true;
    worker.cv.notify_all();
}

/// 非阻塞异步 macOS 系统剪贴板后端句柄（委托进程级单后台工作线程执行 Pasteboard XPC）。
pub struct AsyncPasteboardBackend {
    worker: Arc<PasteboardWorker>,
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
}

impl Drop for AsyncPasteboardBackend {
    fn drop(&mut self) {
        let mut st = self.worker.state.lock().unwrap_or_else(|e| e.into_inner());
        st.active_handles = st.active_handles.saturating_sub(1);
        if st.active_handles == 0 {
            // 清除已结束会话末拍残余远端写入与内存明文快照，避免新会话激活时误覆盖本机剪贴板或滞留旧隐私。
            st.pending_write = None;
            st.latest_text = None;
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
        Ok(self.worker.change_count_atomic.load(Ordering::Acquire))
    }

    fn read_text(&mut self) -> Result<Option<String>> {
        let st = self.worker.state.lock().unwrap_or_else(|e| e.into_inner());
        Ok(st.latest_text.clone())
    }

    fn write_text(&mut self, text: &str) -> Result<()> {
        {
            let mut st = self.worker.state.lock().unwrap_or_else(|e| e.into_inner());
            st.write_gen = st.write_gen.wrapping_add(1);
            let write_gen = st.write_gen;
            st.change_count = st.change_count.wrapping_add(1);
            self.worker
                .change_count_atomic
                .store(st.change_count, Ordering::Release);
            let owned = text.to_string();
            st.latest_text = Some(owned.clone());
            st.pending_write = Some((write_gen, owned));
        }
        self.worker.cv.notify_one();
        Ok(())
    }
}
