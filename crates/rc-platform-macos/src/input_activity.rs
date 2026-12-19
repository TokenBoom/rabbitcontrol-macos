//! macOS 非阻塞异步输入注入包装（卸载 CGEventPost WindowServer Mach IPC 避免阻塞视频热循环）。

#[cfg(target_os = "macos")]
use std::sync::Arc;

#[cfg(target_os = "macos")]
use rc_input::InputInjector;
#[cfg(target_os = "macos")]
use rc_types::Result;

#[cfg(target_os = "macos")]
enum AsyncInjectOp {
    Event(rc_input::InputEvent),
    SetScreenSize(u32, u32),
    SetScreenBounds(f64, f64, u32, u32),
    SyncLockState(Option<bool>, Option<bool>, Option<bool>),
    UnicodeText(String),
    ReleaseAllHeld,
}

#[cfg(target_os = "macos")]
pub(crate) struct AsyncInjectState {
    queue: std::collections::VecDeque<AsyncInjectOp>,
    closed: bool,
    last_caps_shadow: Option<(bool, std::time::Instant)>,
}

#[cfg(target_os = "macos")]
const MAX_ASYNC_INPUT_QUEUE: usize = 4096;
#[cfg(target_os = "macos")]
const ASYNC_CAPS_SHADOW_WINDOW: std::time::Duration = std::time::Duration::from_millis(50);

/// 非阻塞输入注入包装：将真机 `CGEventPost` WindowServer Mach IPC 卸载到专用
/// `QOS_CLASS_USER_INTERACTIVE` 后台线程，防止窗口拖拽期间 `CGEventPost` 同步阻塞
/// `HostSession::tick()` 120Hz 视频采集/编码/发包循环；队尾连续 `MouseMove` 原地合并，
/// 按钮/按键/滚轮与屏幕尺寸更新严格保序，Drop 时优雅排空收尾事件（不丢松键/松鼠）。
#[cfg(target_os = "macos")]
pub(crate) enum InputActivityInjector<
    I: InputInjector + Send + 'static = rc_input_macos::InputBridge,
> {
    Async {
        state: Arc<(std::sync::Mutex<AsyncInjectState>, std::sync::Condvar)>,
        worker: Option<std::thread::JoinHandle<()>>,
    },
    Sync(I),
}

#[cfg(target_os = "macos")]
impl<I: InputInjector + Send + 'static> InputActivityInjector<I> {
    pub(crate) fn new(bridge: I) -> Self {
        let state = Arc::new((
            std::sync::Mutex::new(AsyncInjectState {
                queue: std::collections::VecDeque::with_capacity(64),
                closed: false,
                last_caps_shadow: None,
            }),
            std::sync::Condvar::new(),
        ));
        let bridge_handoff = Arc::new(std::sync::Mutex::new(Some(bridge)));
        let worker_state = Arc::clone(&state);
        let worker_handoff = Arc::clone(&bridge_handoff);
        match std::thread::Builder::new()
            .name("rc-input-inject".to_string())
            .spawn(move || {
                rc_capture_macos::promote_current_thread_qos();
                let Some(mut bridge) = worker_handoff
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take()
                else {
                    return;
                };
                let mut local_ops = Vec::with_capacity(64);
                let mut event_batch = Vec::with_capacity(32);
                loop {
                    {
                        let (lock, cv) = &*worker_state;
                        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                        while guard.queue.is_empty() && !guard.closed {
                            guard = cv.wait(guard).unwrap_or_else(|e| e.into_inner());
                        }
                        if guard.queue.is_empty() && guard.closed {
                            break;
                        }
                        local_ops.extend(guard.queue.drain(..));
                    }
                    for op in local_ops.drain(..) {
                        match op {
                            AsyncInjectOp::Event(ev) => {
                                if matches!(ev, rc_input::InputEvent::MouseMove { .. })
                                    && matches!(
                                        event_batch.last(),
                                        Some(rc_input::InputEvent::MouseMove { .. })
                                    )
                                {
                                    *event_batch.last_mut().expect("non-empty") = ev;
                                } else {
                                    event_batch.push(ev);
                                }
                            }
                            AsyncInjectOp::SetScreenSize(w, h) => {
                                if !event_batch.is_empty() {
                                    let _ = bridge.inject(&event_batch);
                                    event_batch.clear();
                                }
                                bridge.set_screen_size(w, h);
                            }
                            AsyncInjectOp::SetScreenBounds(ox, oy, w, h) => {
                                if !event_batch.is_empty() {
                                    let _ = bridge.inject(&event_batch);
                                    event_batch.clear();
                                }
                                bridge.set_screen_bounds(ox, oy, w, h);
                            }
                            AsyncInjectOp::SyncLockState(caps, num, scroll) => {
                                if !event_batch.is_empty() {
                                    let _ = bridge.inject(&event_batch);
                                    event_batch.clear();
                                }
                                let _ = bridge.sync_lock_state(caps, num, scroll);
                            }
                            AsyncInjectOp::UnicodeText(text) => {
                                if !event_batch.is_empty() {
                                    let _ = bridge.inject(&event_batch);
                                    event_batch.clear();
                                }
                                let _ = bridge.inject_unicode_text(&text);
                            }
                            AsyncInjectOp::ReleaseAllHeld => {
                                if !event_batch.is_empty() {
                                    let _ = bridge.inject(&event_batch);
                                    event_batch.clear();
                                }
                                let _ = bridge.release_all_held();
                            }
                        }
                    }
                    if !event_batch.is_empty() {
                        let _ = bridge.inject(&event_batch);
                        event_batch.clear();
                    }
                }
            }) {
            Ok(worker) => Self::Async {
                state,
                worker: Some(worker),
            },
            Err(_) => {
                let bridge = bridge_handoff
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take()
                    .expect("spawn failed before worker could take bridge");
                Self::Sync(bridge)
            }
        }
    }
}

#[cfg(target_os = "macos")]
impl<I: InputInjector + Send + 'static> Drop for InputActivityInjector<I> {
    fn drop(&mut self) {
        if let Self::Async { state, worker } = self {
            let (lock, cv) = &**state;
            {
                let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                guard.closed = true;
            }
            cv.notify_one();
            if let Some(handle) = worker.take() {
                let _ = handle.join();
            }
        }
    }
}

#[cfg(target_os = "macos")]
impl<I: InputInjector + Send + 'static> InputInjector for InputActivityInjector<I> {
    fn inject(&mut self, events: &[rc_input::InputEvent]) -> Result<()> {
        if events.is_empty() {
            return Ok(());
        }
        rc_capture_macos::notify_input_activity();
        match self {
            Self::Async { state, .. } => {
                let (lock, cv) = &**state;
                let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                for ev in events {
                    if matches!(
                        ev,
                        rc_input::InputEvent::Key {
                            scancode: rc_input::KEY_SCANCODE_CAPS_LOCK,
                            pressed: true,
                            ..
                        }
                    ) {
                        guard.last_caps_shadow = None;
                    }
                    let is_move = matches!(ev, rc_input::InputEvent::MouseMove { .. });
                    let is_release = matches!(
                        ev,
                        rc_input::InputEvent::Key { pressed: false, .. }
                            | rc_input::InputEvent::MouseButton { pressed: false, .. }
                    );
                    if is_move
                        && matches!(
                            guard.queue.back(),
                            Some(AsyncInjectOp::Event(rc_input::InputEvent::MouseMove { .. }))
                        )
                    {
                        *guard.queue.back_mut().expect("non-empty") = AsyncInjectOp::Event(*ev);
                        continue;
                    }
                    if guard.queue.len() >= MAX_ASYNC_INPUT_QUEUE {
                        if is_move {
                            continue;
                        }
                        // 仅允许淘汰滚轮或「紧邻下一项仍为 MouseMove」的冗余移动，绝不删按钮前定位移动，
                        // 且松键/松鼠释放事件永不丢弃（防止卡键/卡拖拽）。
                        let evict_idx =
                            guard.queue.iter().enumerate().find_map(|(i, op)| match op {
                                AsyncInjectOp::Event(
                                    rc_input::InputEvent::MouseWheel { .. }
                                    | rc_input::InputEvent::MouseWheelPixel { .. },
                                ) => Some(i),
                                AsyncInjectOp::Event(rc_input::InputEvent::MouseMove {
                                    ..
                                }) if matches!(
                                    guard.queue.get(i + 1),
                                    Some(AsyncInjectOp::Event(
                                        rc_input::InputEvent::MouseMove { .. }
                                    ))
                                ) =>
                                {
                                    Some(i)
                                }
                                _ => None,
                            });
                        if let Some(pos) = evict_idx {
                            guard.queue.remove(pos);
                        } else if !is_release {
                            continue;
                        }
                    }
                    guard.queue.push_back(AsyncInjectOp::Event(*ev));
                }
                drop(guard);
                cv.notify_one();
                Ok(())
            }
            Self::Sync(bridge) => bridge.inject(events),
        }
    }

    fn set_screen_size(&mut self, w: u32, h: u32) {
        match self {
            Self::Async { state, .. } => {
                let (lock, cv) = &**state;
                {
                    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                    if matches!(guard.queue.back(), Some(AsyncInjectOp::SetScreenSize(..))) {
                        *guard.queue.back_mut().expect("non-empty") =
                            AsyncInjectOp::SetScreenSize(w, h);
                    } else {
                        guard.queue.push_back(AsyncInjectOp::SetScreenSize(w, h));
                    }
                }
                cv.notify_one();
            }
            Self::Sync(bridge) => bridge.set_screen_size(w, h),
        }
    }

    fn set_screen_bounds(&mut self, origin_x: f64, origin_y: f64, w: u32, h: u32) {
        match self {
            Self::Async { state, .. } => {
                let (lock, cv) = &**state;
                {
                    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                    if matches!(guard.queue.back(), Some(AsyncInjectOp::SetScreenBounds(..))) {
                        *guard.queue.back_mut().expect("non-empty") =
                            AsyncInjectOp::SetScreenBounds(origin_x, origin_y, w, h);
                    } else {
                        guard
                            .queue
                            .push_back(AsyncInjectOp::SetScreenBounds(origin_x, origin_y, w, h));
                    }
                }
                cv.notify_one();
            }
            Self::Sync(bridge) => bridge.set_screen_bounds(origin_x, origin_y, w, h),
        }
    }

    fn sync_lock_state(
        &mut self,
        caps_lock: Option<bool>,
        num_lock: Option<bool>,
        scroll_lock: Option<bool>,
    ) -> Result<Option<rc_input::KeyboardLockState>> {
        match self {
            Self::Async { state, .. } => {
                let (lock, cv) = &**state;
                let shadow_caps = {
                    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                    let merged_caps = if let Some(AsyncInjectOp::SyncLockState(
                        prev_caps,
                        prev_num,
                        prev_scroll,
                    )) = guard.queue.back_mut()
                    {
                        if let Some(v) = caps_lock {
                            *prev_caps = Some(v);
                        }
                        if let Some(v) = num_lock {
                            *prev_num = Some(v);
                        }
                        if let Some(v) = scroll_lock {
                            *prev_scroll = Some(v);
                        }
                        *prev_caps
                    } else {
                        guard.queue.push_back(AsyncInjectOp::SyncLockState(
                            caps_lock,
                            num_lock,
                            scroll_lock,
                        ));
                        caps_lock
                    };
                    if let Some(v) = merged_caps {
                        guard.last_caps_shadow = Some((v, std::time::Instant::now()));
                    }
                    merged_caps.or_else(|| {
                        guard.last_caps_shadow.and_then(|(v, at)| {
                            (at.elapsed() < ASYNC_CAPS_SHADOW_WINDOW).then_some(v)
                        })
                    })
                };
                cv.notify_one();
                let effective_caps =
                    shadow_caps.unwrap_or_else(rc_input_macos::current_caps_lock_state);
                Ok(Some(rc_input::KeyboardLockState {
                    caps_lock: effective_caps,
                    num_lock: false,
                    scroll_lock: false,
                }))
            }
            Self::Sync(bridge) => bridge.sync_lock_state(caps_lock, num_lock, scroll_lock),
        }
    }

    fn inject_unicode_text(&mut self, text: &str) -> Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        rc_capture_macos::notify_input_activity();
        match self {
            Self::Async { state, .. } => {
                let (lock, cv) = &**state;
                {
                    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                    if guard.queue.len() >= MAX_ASYNC_INPUT_QUEUE {
                        let evict_idx =
                            guard.queue.iter().enumerate().find_map(|(i, op)| match op {
                                AsyncInjectOp::Event(
                                    rc_input::InputEvent::MouseWheel { .. }
                                    | rc_input::InputEvent::MouseWheelPixel { .. },
                                ) => Some(i),
                                AsyncInjectOp::Event(rc_input::InputEvent::MouseMove {
                                    ..
                                }) if matches!(
                                    guard.queue.get(i + 1),
                                    Some(AsyncInjectOp::Event(
                                        rc_input::InputEvent::MouseMove { .. }
                                    ))
                                ) =>
                                {
                                    Some(i)
                                }
                                _ => None,
                            });
                        if let Some(pos) = evict_idx {
                            guard.queue.remove(pos);
                        } else {
                            return Ok(());
                        }
                    }
                    guard
                        .queue
                        .push_back(AsyncInjectOp::UnicodeText(text.to_string()));
                }
                cv.notify_one();
                Ok(())
            }
            Self::Sync(bridge) => bridge.inject_unicode_text(text),
        }
    }

    fn release_all_held(&mut self) -> Result<()> {
        match self {
            Self::Async { state, .. } => {
                let (lock, cv) = &**state;
                {
                    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                    guard.last_caps_shadow = None;
                    if !matches!(guard.queue.back(), Some(AsyncInjectOp::ReleaseAllHeld)) {
                        // 释放全部按住键鼠永不因满队列被丢弃（防卡键/卡拖拽），且合并队尾重复项防风暴。
                        guard.queue.push_back(AsyncInjectOp::ReleaseAllHeld);
                    }
                }
                cv.notify_one();
                Ok(())
            }
            Self::Sync(bridge) => bridge.release_all_held(),
        }
    }
}

#[cfg(all(test, target_os = "macos"))]
#[path = "input_activity_tests.rs"]
mod tests;
