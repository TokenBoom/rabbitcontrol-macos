//! 单应用窗口静默输入路由器的有序后台线程与连续 `MouseMove` 合并队列。

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rc_input::InputEvent;

use crate::error::InputError;

use super::cg_bridge::CgWindowSystemOps;
#[cfg(test)]
use super::cg_bridge::WindowSystemOps;
use super::drag_pasteboard::{MacosDragOutMonitor, WindowDragOutFile};
#[cfg(test)]
use super::geometry::PendingCursorRestore;
use super::geometry::{CursorRestoreWorker, WindowContentInset, WindowRect};
use super::RouterCore;

pub(crate) enum RouterCmd {
    SetSilentMode(bool),
    SetContentInset(u32, WindowContentInset),
    RemoveWindowState(u32),
    SetVirtualDisplayId(Option<u32>),
    SetVirtualDisplayBoundsOverride(Option<WindowRect>),
    SetWatchedWindows(Vec<u32>),
    InjectInput(u32, InputEvent),
    InjectUnicode(u32, String),
    ReleaseHeld(Option<u32>),
    SyncLockState {
        caps_lock: Option<bool>,
        apply_hardware: bool,
    },
}

/// 后台有序输入队列最大有界容量（P2-2：防止被控端阻塞时无界积压内存）。
pub(crate) const MAX_THREADED_ROUTER_CMDS: usize = 2048;

fn is_droppable_cmd(cmd: &RouterCmd) -> bool {
    matches!(
        cmd,
        RouterCmd::InjectInput(
            _,
            InputEvent::MouseMove { .. }
                | InputEvent::MouseWheel { .. }
                | InputEvent::MouseWheelPixel { .. }
                | InputEvent::Sync
        )
    )
}

fn is_release_cmd(cmd: &RouterCmd) -> bool {
    matches!(
        cmd,
        RouterCmd::ReleaseHeld(_)
            | RouterCmd::InjectInput(
                _,
                InputEvent::Key { pressed: false, .. }
                    | InputEvent::MouseButton { pressed: false, .. }
            )
    )
}

/// 向后台输入队列压入指令：同窗口连续 `MouseMove` 就地合并；满载（[`MAX_THREADED_ROUTER_CMDS`]）时
/// 优先淘汰最旧可丢弃移动/滚轮事件，始终保活 `ReleaseHeld` 与按键/鼠标抬起防卡键（P2-2）。
pub(crate) fn push_coalesced_cmd(cmds: &mut VecDeque<RouterCmd>, cmd: RouterCmd) {
    if let RouterCmd::InjectInput(wid, InputEvent::MouseMove { .. }) = cmd {
        if let Some(last) = cmds.back_mut() {
            if matches!(last, RouterCmd::InjectInput(prev_wid, InputEvent::MouseMove { .. }) if *prev_wid == wid)
            {
                *last = cmd;
                return;
            }
        }
    }
    if let RouterCmd::SyncLockState {
        caps_lock: next_caps,
        apply_hardware: next_hw,
    } = cmd
    {
        if let Some(RouterCmd::SyncLockState {
            caps_lock: prev_caps,
            apply_hardware: prev_hw,
        }) = cmds.back_mut()
        {
            if let Some(v) = next_caps {
                *prev_caps = Some(v);
            }
            *prev_hw |= next_hw;
            return;
        }
    }
    if cmds.len() >= MAX_THREADED_ROUTER_CMDS {
        if let Some(idx) = cmds.iter().position(is_droppable_cmd) {
            cmds.remove(idx);
        } else if is_droppable_cmd(&cmd) {
            return;
        } else if let Some(idx) = cmds.iter().position(|c| !is_release_cmd(c)) {
            cmds.remove(idx);
        } else if matches!(cmd, RouterCmd::ReleaseHeld(_)) {
            if let Some(idx) = cmds
                .iter()
                .position(|c| !matches!(c, RouterCmd::ReleaseHeld(_)))
            {
                cmds.remove(idx);
            } else {
                cmds.pop_front();
            }
        } else {
            return;
        }
    }
    cmds.push_back(cmd);
}

#[derive(Default)]
struct ThreadedQueue {
    cmds: VecDeque<RouterCmd>,
    shutdown: bool,
}

/// 独立有序后台输入投递线程：彻底将 `mouseUp` 16ms 最小间隔、CGWindow 查询与 AX 抬窗移出媒体主循环（P1-7）。
pub(crate) struct ThreadedRouter {
    queue: Arc<(Mutex<ThreadedQueue>, Condvar)>,
    drag_events: Arc<Mutex<VecDeque<WindowDragOutFile>>>,
    pub(crate) silent_mode: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl ThreadedRouter {
    pub(crate) fn spawn(mut core: RouterCore) -> Self {
        let queue = Arc::new((Mutex::new(ThreadedQueue::default()), Condvar::new()));
        let drag_events = Arc::new(Mutex::new(VecDeque::new()));
        let silent_mode = Arc::new(AtomicBool::new(core.silent_mode));
        let bg_queue = Arc::clone(&queue);
        let bg_drag = Arc::clone(&drag_events);
        let worker = thread::Builder::new()
            .name("rc-win-input-dispatch".to_string())
            .spawn(move || {
                let (lock, cvar) = &*bg_queue;
                loop {
                    let (batch, shutdown) = {
                        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                        if guard.cmds.is_empty() && !guard.shutdown {
                            let wait = if let Some(due) = core.next_delayed_due_at() {
                                Some(due.saturating_duration_since(Instant::now()))
                            } else if core.has_active_drag() {
                                Some(Duration::from_millis(16))
                            } else {
                                None
                            };
                            match wait {
                                Some(d) if d.is_zero() => {}
                                Some(d) => {
                                    let (g, _) = cvar
                                        .wait_timeout(guard, d)
                                        .unwrap_or_else(|e| e.into_inner());
                                    guard = g;
                                }
                                None => {
                                    guard = cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
                                }
                            }
                        }
                        let cmds: Vec<RouterCmd> = guard.cmds.drain(..).collect();
                        (cmds, guard.shutdown)
                    };

                    for cmd in batch {
                        match cmd {
                            RouterCmd::SetSilentMode(v) => core.set_silent_mode(v),
                            RouterCmd::SetContentInset(w, inset) => {
                                core.set_content_inset(w, inset)
                            }
                            RouterCmd::RemoveWindowState(w) => core.remove_window_state(w),
                            RouterCmd::SetVirtualDisplayId(id) => core.set_virtual_display_id(id),
                            RouterCmd::SetVirtualDisplayBoundsOverride(b) => {
                                core.set_virtual_display_bounds_override(b);
                            }
                            RouterCmd::SetWatchedWindows(wids) => core.set_watched_windows(&wids),
                            RouterCmd::InjectInput(w, ev) => {
                                let _ = core.inject_window_input(w, ev);
                            }
                            RouterCmd::InjectUnicode(w, text) => {
                                let _ = core.inject_window_unicode_text(w, &text);
                            }
                            RouterCmd::ReleaseHeld(w) => core.release_all_held_inputs(w),
                            RouterCmd::SyncLockState {
                                caps_lock,
                                apply_hardware,
                            } => core.sync_lock_state(caps_lock, apply_hardware),
                        }
                    }

                    let _ = core.flush_due_delayed_at(Instant::now());

                    let found = core.poll_drag_out_events();
                    if !found.is_empty() {
                        let mut dst = bg_drag.lock().unwrap_or_else(|e| e.into_inner());
                        dst.extend(found);
                    }

                    if shutdown {
                        if let Some(mon) = &mut core.drag_monitor {
                            mon.stop();
                        }
                        break;
                    }
                }
            })
            .ok();
        Self {
            queue,
            drag_events,
            silent_mode,
            worker,
        }
    }

    pub(crate) fn send(&self, cmd: RouterCmd) {
        let (lock, cvar) = &*self.queue;
        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        if !g.shutdown {
            push_coalesced_cmd(&mut g.cmds, cmd);
            cvar.notify_one();
        }
    }

    pub(crate) fn poll_drag_out_events(&self) -> Vec<WindowDragOutFile> {
        let mut g = self.drag_events.lock().unwrap_or_else(|e| e.into_inner());
        g.drain(..).collect()
    }
}

impl Drop for ThreadedRouter {
    fn drop(&mut self) {
        {
            let (lock, cvar) = &*self.queue;
            let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
            g.shutdown = true;
            cvar.notify_all();
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

enum RouterMode {
    Threaded(ThreadedRouter),
    #[cfg(test)]
    Inline(Box<RouterCore>),
}

/// macOS 单应用窗口静默输入路由器（供 `rc-platform-macos` 包装为 `WindowSilentInputRouter`）。
///
/// 生产构造 [`Self::new`] 将全部输入事件与 `mouseDown → mouseUp >= 16ms` 延时队列交给独立有序
/// 后台线程 `"rc-win-input-dispatch"`，绝不阻塞 `HostSession::tick` 媒体主循环（P1-7）。
pub struct MacosWindowInputRouter {
    mode: RouterMode,
}

impl MacosWindowInputRouter {
    /// 生产构造：预检辅助功能权限、初始化私有 `CGEventSource`、CarbonCore 拖拽粘贴板与后台有序线程。
    pub fn new() -> Result<Self, InputError> {
        if !crate::ffi::ax_is_process_trusted() {
            return Err(InputError::NotTrusted);
        }
        let ops = CgWindowSystemOps::new()?;
        let drag_monitor = MacosDragOutMonitor::new().ok();
        let mut core = RouterCore::from_ops(Box::new(ops), drag_monitor);
        core.restore_worker = Some(CursorRestoreWorker::spawn());
        Ok(Self {
            mode: RouterMode::Threaded(ThreadedRouter::spawn(core)),
        })
    }

    #[cfg(test)]
    pub(crate) fn from_ops(
        ops: Box<dyn WindowSystemOps>,
        drag_monitor: Option<MacosDragOutMonitor>,
    ) -> Self {
        Self {
            mode: RouterMode::Inline(Box::new(RouterCore::from_ops(ops, drag_monitor))),
        }
    }

    #[cfg(test)]
    pub(crate) fn from_ops_with_restore_worker(
        ops: Box<dyn WindowSystemOps>,
        worker: CursorRestoreWorker,
    ) -> Self {
        let mut core = RouterCore::from_ops(ops, None);
        core.restore_worker = Some(worker);
        Self {
            mode: RouterMode::Inline(Box::new(core)),
        }
    }

    #[cfg(test)]
    pub(crate) fn threaded_from_ops(ops: Box<dyn WindowSystemOps>) -> Self {
        let core = RouterCore::from_ops(ops, None);
        Self {
            mode: RouterMode::Threaded(ThreadedRouter::spawn(core)),
        }
    }

    /// 设置静默模式（默认 `true`：点击/滚轮后自动归还宿主光标、普通按键走 `CGEventPostToPid`）。
    pub fn set_silent_mode(&mut self, enabled: bool) {
        match &mut self.mode {
            RouterMode::Threaded(t) => {
                t.silent_mode.store(enabled, Ordering::Release);
                t.send(RouterCmd::SetSilentMode(enabled));
            }
            #[cfg(test)]
            RouterMode::Inline(c) => c.set_silent_mode(enabled),
        }
    }

    /// 当前是否处于静默输入模式。
    #[must_use]
    pub fn silent_mode(&self) -> bool {
        match &self.mode {
            RouterMode::Threaded(t) => t.silent_mode.load(Ordering::Acquire),
            #[cfg(test)]
            RouterMode::Inline(c) => c.silent_mode,
        }
    }

    /// 更新指定窗口的透明阴影内容区裁剪内边距。
    pub fn set_content_inset(&mut self, window_id: u32, inset: WindowContentInset) {
        match &mut self.mode {
            RouterMode::Threaded(t) => t.send(RouterCmd::SetContentInset(window_id, inset)),
            #[cfg(test)]
            RouterMode::Inline(c) => c.set_content_inset(window_id, inset),
        }
    }

    /// 清除指定窗口的裁剪内边距与最近指针坐标缓存（关窗后调用）。
    pub fn remove_window_state(&mut self, window_id: u32) {
        match &mut self.mode {
            RouterMode::Threaded(t) => t.send(RouterCmd::RemoveWindowState(window_id)),
            #[cfg(test)]
            RouterMode::Inline(c) => c.remove_window_state(window_id),
        }
    }

    /// 设置虚拟显示器 ID（`Some(id)` 时自动查询该虚拟屏边界并启用 `inset(2, 2)` 钳制）。
    pub fn set_virtual_display_id(&mut self, display_id: Option<u32>) {
        match &mut self.mode {
            RouterMode::Threaded(t) => t.send(RouterCmd::SetVirtualDisplayId(display_id)),
            #[cfg(test)]
            RouterMode::Inline(c) => c.set_virtual_display_id(display_id),
        }
    }

    /// 显式设置或清除虚拟显示器边界覆盖（供平台层或离线测试使用）。
    pub fn set_virtual_display_bounds_override(&mut self, bounds: Option<WindowRect>) {
        match &mut self.mode {
            RouterMode::Threaded(t) => t.send(RouterCmd::SetVirtualDisplayBoundsOverride(bounds)),
            #[cfg(test)]
            RouterMode::Inline(c) => c.set_virtual_display_bounds_override(bounds),
        }
    }

    /// 同步允许触发拖出检测的共享窗口集合（唯一收口至路由器独占的拖拽监视器）。
    pub fn set_watched_windows(&mut self, window_ids: &[u32]) {
        match &mut self.mode {
            RouterMode::Threaded(t) => {
                t.send(RouterCmd::SetWatchedWindows(window_ids.to_vec()));
            }
            #[cfg(test)]
            RouterMode::Inline(c) => c.set_watched_windows(window_ids),
        }
    }

    /// 向指定远端窗口注入单个输入事件（生产模式下非阻塞入队至有序后台线程，零睡眠零阻塞）。
    pub fn inject_window_input(&mut self, window_id: u32, event: InputEvent) -> Result<(), String> {
        match &mut self.mode {
            RouterMode::Threaded(t) => {
                t.send(RouterCmd::InjectInput(window_id, event));
                Ok(())
            }
            #[cfg(test)]
            RouterMode::Inline(c) => c.inject_window_input(window_id, event),
        }
    }

    /// 向指定远端窗口注入 UTF-8 Unicode 文本（供控制端本地 IME 直打）。
    pub fn inject_window_unicode_text(&mut self, window_id: u32, text: &str) -> Result<(), String> {
        if text.is_empty() {
            return Ok(());
        }
        match &mut self.mode {
            RouterMode::Threaded(t) => {
                t.send(RouterCmd::InjectUnicode(window_id, text.to_string()));
                Ok(())
            }
            #[cfg(test)]
            RouterMode::Inline(c) => c.inject_window_unicode_text(window_id, text),
        }
    }

    /// 释放指定窗口（或全部窗口，`None`）仍处于按住状态的键鼠与修饰键，防止切窗/断连卡键。
    pub fn release_all_held_inputs(&mut self, window_id: Option<u32>) {
        match &mut self.mode {
            RouterMode::Threaded(t) => t.send(RouterCmd::ReleaseHeld(window_id)),
            #[cfg(test)]
            RouterMode::Inline(c) => c.release_all_held_inputs(window_id),
        }
    }

    /// 将锁定键状态（当前为 CapsLock）同步至单应用静默输入路由器。
    ///
    /// 当 `apply_hardware == true` 时同时经 IOKit 同步宿主机硬件态；当 `apply_hardware == false`
    /// 时（硬件写已由全屏主注入器承担）仅对齐路由器本地影子态，确保 `CGEventPostToPid` 携带正确 `AlphaShift`。
    pub fn sync_lock_state(&mut self, caps_lock: Option<bool>, apply_hardware: bool) {
        match &mut self.mode {
            RouterMode::Threaded(t) => t.send(RouterCmd::SyncLockState {
                caps_lock,
                apply_hardware,
            }),
            #[cfg(test)]
            RouterMode::Inline(c) => c.sync_lock_state(caps_lock, apply_hardware),
        }
    }

    /// 非阻塞轮询本路由器在拖拽期间检测到的远端文件拖出事件。
    pub fn poll_drag_out_events(&mut self) -> Vec<WindowDragOutFile> {
        match &mut self.mode {
            RouterMode::Threaded(t) => t.poll_drag_out_events(),
            #[cfg(test)]
            RouterMode::Inline(c) => c.poll_drag_out_events(),
        }
    }

    /// 驱动一次延迟宿主机光标归还检查。
    ///
    /// 当后台 [`CursorRestoreWorker`] 生效（所有生产实例）时本方法严格为 no-op 返回 `false`，
    /// 杜绝与后台线程重复瞬移宿主机光标（P1-7）。
    pub fn poll_cursor_restore(&mut self) -> bool {
        match &mut self.mode {
            RouterMode::Threaded(_) => false,
            #[cfg(test)]
            RouterMode::Inline(c) => c.poll_cursor_restore(),
        }
    }

    #[cfg(test)]
    pub(crate) fn poll_cursor_restore_at(&mut self, now: Instant) -> bool {
        match &mut self.mode {
            RouterMode::Threaded(_) => false,
            RouterMode::Inline(c) => c.poll_cursor_restore_at(now),
        }
    }

    #[cfg(test)]
    pub(crate) fn pending_cursor_restore(&self) -> Option<PendingCursorRestore> {
        match &self.mode {
            RouterMode::Threaded(_) => None,
            RouterMode::Inline(c) => c.pending_restore,
        }
    }

    #[cfg(test)]
    pub(crate) fn next_delayed_due_at(&self) -> Option<Instant> {
        match &self.mode {
            RouterMode::Threaded(_) => None,
            RouterMode::Inline(c) => c.next_delayed_due_at(),
        }
    }

    #[cfg(test)]
    pub(crate) fn flush_due_delayed_at(&mut self, now: Instant) -> Result<(), String> {
        match &mut self.mode {
            RouterMode::Threaded(_) => Ok(()),
            RouterMode::Inline(c) => c.flush_due_delayed_at(now),
        }
    }
}
