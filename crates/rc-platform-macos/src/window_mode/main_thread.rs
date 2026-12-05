//! macOS 主线程有界可取消派发器（红队 M-P0-5 死锁防线）。
//!
//! 严禁在后台线程裸调 `NSWorkspace` / `NSImage` / `NSRunningApplication`，
//! 亦严禁调用 `dispatch_sync(_dispatch_main_q)`（在 `rc-host-agent` 停机主线程等待后台
//! 工作线程退出时必然形成 ABBA 死锁）。
//!
//! 本模块仿 `rc-capture-macos` 隐私幕布安全模式：
//! - 若当前已在主线程（`pthread_main_np() != 0`），直接在 `autoreleasepool` 中同步执行；
//! - 若在后台线程，使用 `dispatch_async_f(&_dispatch_main_q, ...)` + `Condvar::wait_timeout`
//!   实施严格有界等待（硬上限 `<= 500ms`），并实时感知取消令牌与全局停机标志。

#![allow(unsafe_code)]
#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::undocumented_unsafe_blocks)]
#![deny(missing_docs)]

use std::fmt;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// 主线程单次派发允许的硬超时上限（红队 M-P0-5 约束 `<= 500ms`）。
pub const MAX_MAIN_THREAD_TIMEOUT: Duration = Duration::from_millis(500);

/// 默认主线程有界等待时长（`500ms`）。
pub const DEFAULT_MAIN_THREAD_TIMEOUT: Duration = MAX_MAIN_THREAD_TIMEOUT;

/// 等待取消检查切片时长（避免已触发停机仍白等完整 500ms）。
const CANCEL_POLL_SLICE: Duration = Duration::from_millis(20);

static GLOBAL_SHUTDOWN: AtomicBool = AtomicBool::new(false);

/// 主线程有界派发失败原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MainThreadDispatchError {
    /// 超过有界等待时限（主线程事件循环未泵送或处于停机/无头状态）。
    Timeout,
    /// 调用方取消令牌或全局停机标志已置位。
    Cancelled,
    /// 闭包在主线程执行期间发生 panic（已被隔离，未跨 FFI 栈展开）。
    Panicked,
}

impl fmt::Display for MainThreadDispatchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Timeout => f.write_str("主线程 AppKit 派发超时（事件循环未响应或已停机）"),
            Self::Cancelled => f.write_str("主线程 AppKit 派发已取消"),
            Self::Panicked => f.write_str("主线程 AppKit 闭包执行发生 panic"),
        }
    }
}

impl std::error::Error for MainThreadDispatchError {}

/// 可共享的取消令牌（用于会话退出或停机时立即中止待完成的主线程等待）。
#[derive(Debug, Clone, Default)]
pub struct MainThreadCancelToken {
    flag: Arc<AtomicBool>,
}

impl MainThreadCancelToken {
    /// 创建未取消的新令牌。
    #[must_use]
    pub fn new() -> Self {
        Self {
            flag: Arc::new(AtomicBool::new(false)),
        }
    }

    /// 触发取消。
    pub fn cancel(&self) {
        self.flag.store(true, Ordering::Release);
    }

    /// 检查是否已取消。
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::Acquire)
    }

    /// 借用底层原子标志供 [`run_on_main_thread_bounded`] 使用。
    #[must_use]
    pub fn as_atomic(&self) -> &AtomicBool {
        &self.flag
    }
}

/// 置位全局停机标志，令所有在途/新增主线程派发立即取消返回。
pub fn signal_global_main_thread_shutdown() {
    GLOBAL_SHUTDOWN.store(true, Ordering::Release);
}

/// 重置全局停机标志（供重启或测试使用）。
pub fn reset_global_main_thread_shutdown() {
    GLOBAL_SHUTDOWN.store(false, Ordering::Release);
}

/// 查询当前全局停机标志状态。
#[must_use]
pub fn is_global_main_thread_shutdown() -> bool {
    GLOBAL_SHUTDOWN.load(Ordering::Acquire)
}

/// 将任意超时参数钳制到红队硬上限 [`MAX_MAIN_THREAD_TIMEOUT`]（`<= 500ms`）。
#[must_use]
pub fn clamp_main_thread_timeout(timeout: Duration) -> Duration {
    if timeout > MAX_MAIN_THREAD_TIMEOUT {
        MAX_MAIN_THREAD_TIMEOUT
    } else {
        timeout
    }
}

/// 查询当前线程是否为进程主线程（macOS 上调用 `pthread_main_np()`）。
#[must_use]
pub fn is_main_thread() -> bool {
    #[cfg(target_os = "macos")]
    {
        extern "C" {
            fn pthread_main_np() -> i32;
        }
        // SAFETY: `pthread_main_np` 是 macOS 线程安全的无参查询函数。
        unsafe { pthread_main_np() != 0 }
    }
    #[cfg(not(target_os = "macos"))]
    {
        true
    }
}

fn is_cancelled(cancel: Option<&AtomicBool>) -> bool {
    GLOBAL_SHUTDOWN.load(Ordering::Acquire) || cancel.is_some_and(|c| c.load(Ordering::Acquire))
}

/// 在主线程有界且可取消地执行闭包 `f`（超时自动钳制在 `<= 500ms`）。
///
/// - 已取消时立即返回 `Err(MainThreadDispatchError::Cancelled)`；
/// - 已在主线程时直接在 `autoreleasepool` 中同步执行；
/// - 非主线程时通过 `dispatch_async_f(&_dispatch_main_q, ...)` + `Condvar::wait_timeout` 等待，
///   绝不使用 `dispatch_sync(_dispatch_main_q)`。
pub fn run_on_main_thread_bounded<R, F>(
    timeout: Duration,
    cancel: Option<&AtomicBool>,
    f: F,
) -> Result<R, MainThreadDispatchError>
where
    R: Send + 'static,
    F: FnOnce() -> R + Send + 'static,
{
    if is_cancelled(cancel) {
        return Err(MainThreadDispatchError::Cancelled);
    }

    let bounded_timeout = clamp_main_thread_timeout(timeout);

    if is_main_thread() {
        return run_inline_isolated(f);
    }

    #[cfg(target_os = "macos")]
    {
        dispatch_async_bounded_macos(bounded_timeout, cancel, f)
    }

    #[cfg(not(target_os = "macos"))]
    {
        let _ = bounded_timeout;
        run_inline_isolated(f)
    }
}

/// 使用默认 500ms 上限与全局停机标志在主线程执行闭包。
pub fn run_on_main_thread_default<R, F>(f: F) -> Result<R, MainThreadDispatchError>
where
    R: Send + 'static,
    F: FnOnce() -> R + Send + 'static,
{
    run_on_main_thread_bounded(DEFAULT_MAIN_THREAD_TIMEOUT, None, f)
}

fn run_inline_isolated<R, F>(f: F) -> Result<R, MainThreadDispatchError>
where
    F: FnOnce() -> R,
{
    #[cfg(target_os = "macos")]
    {
        objc2::rc::autoreleasepool(|_| {
            catch_unwind(AssertUnwindSafe(f)).map_err(|_| MainThreadDispatchError::Panicked)
        })
    }
    #[cfg(not(target_os = "macos"))]
    {
        catch_unwind(AssertUnwindSafe(f)).map_err(|_| MainThreadDispatchError::Panicked)
    }
}

#[cfg(target_os = "macos")]
fn dispatch_async_bounded_macos<R, F>(
    timeout: Duration,
    cancel: Option<&AtomicBool>,
    f: F,
) -> Result<R, MainThreadDispatchError>
where
    R: Send + 'static,
    F: FnOnce() -> R + Send + 'static,
{
    use std::ffi::c_void;

    extern "C" {
        static _dispatch_main_q: c_void;
        fn dispatch_async_f(
            queue: *const c_void,
            context: *mut c_void,
            work: extern "C" fn(*mut c_void),
        );
    }

    enum Slot<R> {
        Pending,
        Done(Result<R, MainThreadDispatchError>),
    }

    struct AsyncWork<R, F> {
        func: Option<F>,
        aborted: Arc<AtomicBool>,
        done: Arc<(Mutex<Slot<R>>, Condvar)>,
    }

    extern "C" fn trampoline<R: Send + 'static, F: FnOnce() -> R + Send + 'static>(
        ctx: *mut c_void,
    ) {
        // SAFETY: `ctx` 是下方 `Box::into_raw` 移交唯一所有权的堆对象，本回调接管并自动释放。
        let mut work = unsafe { Box::from_raw(ctx.cast::<AsyncWork<R, F>>()) };
        let outcome =
            if work.aborted.load(Ordering::Acquire) || GLOBAL_SHUTDOWN.load(Ordering::Acquire) {
                Err(MainThreadDispatchError::Cancelled)
            } else {
                match work.func.take() {
                    Some(func) => run_inline_isolated(func),
                    None => Err(MainThreadDispatchError::Cancelled),
                }
            };
        let (lock, cvar) = &*work.done;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Slot::Done(outcome);
        cvar.notify_all();
    }

    let aborted = Arc::new(AtomicBool::new(false));
    let done = Arc::new((Mutex::new(Slot::Pending), Condvar::new()));
    let work = Box::new(AsyncWork {
        func: Some(f),
        aborted: Arc::clone(&aborted),
        done: Arc::clone(&done),
    });
    let ctx = Box::into_raw(work).cast::<c_void>();

    // SAFETY: `_dispatch_main_q` 为 libdispatch 全局主队列符号；`ctx` 所有权已完整移交 `trampoline`。
    unsafe {
        dispatch_async_f(
            std::ptr::addr_of!(_dispatch_main_q),
            ctx,
            trampoline::<R, F>,
        );
    }

    let deadline = Instant::now() + timeout;
    let (lock, cvar) = &*done;
    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());

    loop {
        if matches!(*guard, Slot::Done(_)) {
            let Slot::Done(result) = std::mem::replace(&mut *guard, Slot::Pending) else {
                unreachable!("verified Slot::Done above");
            };
            return result;
        }
        if is_cancelled(cancel) {
            aborted.store(true, Ordering::Release);
            return Err(MainThreadDispatchError::Cancelled);
        }
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            aborted.store(true, Ordering::Release);
            return Err(MainThreadDispatchError::Timeout);
        };
        let slice = remaining.min(CANCEL_POLL_SLICE);
        let (next_guard, wait_res) = cvar
            .wait_timeout(guard, slice)
            .unwrap_or_else(|e| e.into_inner());
        guard = next_guard;
        if wait_res.timed_out() && Instant::now() >= deadline && matches!(*guard, Slot::Pending) {
            aborted.store(true, Ordering::Release);
            return Err(MainThreadDispatchError::Timeout);
        }
    }
}
