//! macOS 单应用窗口静默输入路由器与拖拽文件拖出检测。
//!
//! 职责：
//! - 平行于全屏 [`crate::InputBridge`]（完全不触碰全屏热路径），为单应用无缝窗口模式提供
//!   按 `window_id` 实时解析坐标、静默光标保存与弹窗保护归还、拖拽防 warp、浮层防误抬主窗、
//!   `mouseDown → mouseUp >= 16ms` 最小间隔、本地 IME UTF-16 码点安全分片注入与全路径防卡键释放；
//! - 窗口已关闭或不存在时**静默返回 `Ok(())`**，绝不向 `HostSession` 抛错导致整条会话断连；
//! - 集成纯线程安全 CarbonCore 拖拽粘贴板检测（[`MacosDragOutMonitor`]），严禁后台线程碰 AppKit。
//!
//! 窗口静默输入防坑策略参考自 MIT 协议开源项目
//! [onekb/OpenUU](https://github.com/onekb/OpenUU)（`InputInjector.swift`,
//! `Copyright (c) 2026 onekb`）。

mod cg_bridge;
pub mod drag_pasteboard;
mod geometry;

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rc_input::{InputEvent, MouseButton};

use crate::error::InputError;
use crate::event::PointerButtonKind;
use crate::ffi::{ClickTracker, ModifierTracker};
use crate::keymap::virtual_keycode;
use crate::plan::{split_utf16_chunks, MAX_CG_UNICODE_UTF16_UNITS};
use crate::scancode::key_from_set1;

use cg_bridge::{
    CgWindowSystemOps, KeyPostTarget, WindowMouseEventKind, WindowMousePost, WindowScrollPost,
    WindowSystemOps,
};
use geometry::{CursorRestoreWorker, PendingCursorRestore};

pub use drag_pasteboard::{
    parse_file_url_to_path, validate_drag_out_file_path, MacosDragOutMonitor, WindowDragOutFile,
    MAX_DRAG_OUT_FILE_BYTES,
};
pub use geometry::{
    is_plain_cmd_w, is_system_global_shortcut, key_requires_hid_tap, map_window_normalized_point,
    WindowContentInset, WindowRect, WindowTargetInfo, MIN_MOUSE_DOWN_TO_UP,
    MOUSE_UP_CURSOR_RESTORE_DELAY, POPOVER_RESTORE_RETRY_DELAY, SCROLL_CURSOR_RESTORE_DELAY,
    VIRTUAL_DISPLAY_CLAMP_INSET,
};

/// 未满 `MIN_MOUSE_DOWN_TO_UP`（16ms）的非阻塞延后抬起事件。
struct DeferredMouseUp {
    due_at: Instant,
    target: WindowTargetInfo,
    button: PointerButtonKind,
    px: f64,
    py: f64,
}

/// 在延后 `mouseUp` 等待窗口期间到达的后续事件，严格按 FIFO 顺序在 `mouseUp` 之后执行。
enum QueuedFollowup {
    Input { window_id: u32, event: InputEvent },
    Unicode { window_id: u32, text: String },
}

/// 单应用窗口静默输入路由核心状态机（100% 零 `std::thread::sleep`，可同步离线单测或由后台有序线程驱动）。
pub(crate) struct RouterCore {
    ops: Box<dyn WindowSystemOps>,
    silent_mode: bool,
    virtual_display_id: Option<u32>,
    virtual_display_bounds_override: Option<WindowRect>,
    content_insets: HashMap<u32, WindowContentInset>,
    clicks: ClickTracker,
    modifiers: ModifierTracker,
    origin: Instant,
    last_window_pos: HashMap<u32, (f64, f64)>,
    last_delta_pos: Option<(i64, i64)>,
    /// 仅在无 `restore_worker`（离线单测）时使用；生产模式下唯一收口于 [`CursorRestoreWorker`]。
    saved_host_cursor: Option<(f64, f64)>,
    last_known_host_cursor: Option<(f64, f64)>,
    /// 仅在无 `restore_worker`（离线单测）时使用；生产模式下唯一收口于 [`CursorRestoreWorker`]。
    pending_restore: Option<PendingCursorRestore>,
    restore_worker: Option<CursorRestoreWorker>,
    held_mouse_buttons: HashMap<u32, HashSet<PointerButtonKind>>,
    held_keys: HashMap<u32, HashSet<u16>>,
    last_mouse_down_at: Option<Instant>,
    deferred_mouse_up: Option<DeferredMouseUp>,
    deferred_followups: VecDeque<QueuedFollowup>,
    drag_monitor: Option<MacosDragOutMonitor>,
}

enum RouterCmd {
    SetSilentMode(bool),
    SetContentInset(u32, WindowContentInset),
    RemoveWindowState(u32),
    SetVirtualDisplayId(Option<u32>),
    SetVirtualDisplayBoundsOverride(Option<WindowRect>),
    SetWatchedWindows(Vec<u32>),
    InjectInput(u32, InputEvent),
    InjectUnicode(u32, String),
    ReleaseHeld(Option<u32>),
}

#[derive(Default)]
struct ThreadedQueue {
    cmds: VecDeque<RouterCmd>,
    shutdown: bool,
}

/// 独立有序后台输入投递线程：彻底将 `mouseUp` 16ms 最小间隔、CGWindow 查询与 AX 抬窗移出媒体主循环（P1-7）。
struct ThreadedRouter {
    queue: Arc<(Mutex<ThreadedQueue>, Condvar)>,
    drag_events: Arc<Mutex<VecDeque<WindowDragOutFile>>>,
    silent_mode: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl ThreadedRouter {
    fn spawn(mut core: RouterCore) -> Self {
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

    fn send(&self, cmd: RouterCmd) {
        let (lock, cvar) = &*self.queue;
        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        if !g.shutdown {
            g.cmds.push_back(cmd);
            cvar.notify_one();
        }
    }

    fn poll_drag_out_events(&self) -> Vec<WindowDragOutFile> {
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

impl RouterCore {
    pub(crate) fn from_ops(
        ops: Box<dyn WindowSystemOps>,
        drag_monitor: Option<MacosDragOutMonitor>,
    ) -> Self {
        let origin = ops.now();
        Self {
            ops,
            silent_mode: true,
            virtual_display_id: None,
            virtual_display_bounds_override: None,
            content_insets: HashMap::new(),
            clicks: ClickTracker::new(),
            modifiers: ModifierTracker::new(),
            origin,
            last_window_pos: HashMap::new(),
            last_delta_pos: None,
            saved_host_cursor: None,
            last_known_host_cursor: None,
            pending_restore: None,
            restore_worker: None,
            held_mouse_buttons: HashMap::new(),
            held_keys: HashMap::new(),
            last_mouse_down_at: None,
            deferred_mouse_up: None,
            deferred_followups: VecDeque::new(),
            drag_monitor,
        }
    }

    fn set_silent_mode(&mut self, enabled: bool) {
        self.silent_mode = enabled;
    }

    fn set_content_inset(&mut self, window_id: u32, inset: WindowContentInset) {
        self.content_insets.insert(window_id, inset);
    }

    fn remove_window_state(&mut self, window_id: u32) {
        self.content_insets.remove(&window_id);
        self.last_window_pos.remove(&window_id);
    }

    fn set_virtual_display_id(&mut self, display_id: Option<u32>) {
        self.virtual_display_id = display_id;
    }

    fn set_virtual_display_bounds_override(&mut self, bounds: Option<WindowRect>) {
        self.virtual_display_bounds_override = bounds;
    }

    fn set_watched_windows(&mut self, window_ids: &[u32]) {
        if let Some(mon) = &mut self.drag_monitor {
            mon.set_watched_windows(window_ids);
        }
    }

    fn has_active_drag(&self) -> bool {
        self.drag_monitor
            .as_ref()
            .is_some_and(MacosDragOutMonitor::has_active_drag)
    }

    fn next_delayed_due_at(&self) -> Option<Instant> {
        self.deferred_mouse_up.as_ref().map(|d| d.due_at)
    }

    fn flush_due_delayed_at(&mut self, now: Instant) -> Result<(), String> {
        let Some(due_at) = self.deferred_mouse_up.as_ref().map(|d| d.due_at) else {
            return Ok(());
        };
        if now < due_at {
            return Ok(());
        }
        if let Some(up) = self.deferred_mouse_up.take() {
            self.finish_mouse_up(up.target, up.button, up.px, up.py)?;
        }
        while self.deferred_mouse_up.is_none() {
            let Some(next) = self.deferred_followups.pop_front() else {
                break;
            };
            match next {
                QueuedFollowup::Input { window_id, event } => {
                    self.dispatch_window_input_now(window_id, event)?;
                }
                QueuedFollowup::Unicode { window_id, text } => {
                    self.dispatch_window_unicode_now(window_id, &text)?;
                }
            }
        }
        Ok(())
    }

    fn inject_window_input(&mut self, window_id: u32, event: InputEvent) -> Result<(), String> {
        let now = self.ops.now();
        self.flush_due_delayed_at(now)?;
        if self.deferred_mouse_up.is_some() {
            self.deferred_followups
                .push_back(QueuedFollowup::Input { window_id, event });
            return Ok(());
        }
        self.dispatch_window_input_now(window_id, event)
    }

    fn dispatch_window_input_now(
        &mut self,
        window_id: u32,
        event: InputEvent,
    ) -> Result<(), String> {
        let Some(target) = self.ops.resolve_window(window_id) else {
            return Ok(());
        };
        let inset = self
            .content_insets
            .get(&window_id)
            .copied()
            .unwrap_or_default();
        let vbounds = self.active_virtual_display_bounds();

        match event {
            InputEvent::MouseMove { x, y } => {
                let (px, py) = map_window_normalized_point(target.raw_frame, inset, x, y, vbounds);
                self.last_window_pos.insert(window_id, (px, py));
                self.handle_mouse_move_or_drag(target, px, py, vbounds)
            }
            InputEvent::MouseButton { button, pressed } => {
                let Some(kind) = map_mouse_button(button) else {
                    return Ok(());
                };
                let (px, py) = self.resolve_anchor_point(target, inset, vbounds);
                self.handle_mouse_button(target, kind, pressed, px, py)
            }
            InputEvent::MouseWheel { delta, horizontal } => {
                let (dx, dy) = if horizontal {
                    (-i32::from(delta), 0)
                } else {
                    (0, i32::from(delta))
                };
                let (px, py) = self.resolve_anchor_point(target, inset, vbounds);
                self.handle_scroll(target, px, py, dx, dy, false)
            }
            InputEvent::MouseWheelPixel { dx, dy } => {
                let (px, py) = self.resolve_anchor_point(target, inset, vbounds);
                self.handle_scroll(target, px, py, i32::from(dx), i32::from(dy), true)
            }
            InputEvent::Key {
                scancode, pressed, ..
            } => self.handle_key(target, scancode, pressed),
            InputEvent::Sync => Ok(()),
        }
    }

    fn inject_window_unicode_text(&mut self, window_id: u32, text: &str) -> Result<(), String> {
        if text.is_empty() {
            return Ok(());
        }
        let now = self.ops.now();
        self.flush_due_delayed_at(now)?;
        if self.deferred_mouse_up.is_some() {
            self.deferred_followups.push_back(QueuedFollowup::Unicode {
                window_id,
                text: text.to_string(),
            });
            return Ok(());
        }
        self.dispatch_window_unicode_now(window_id, text)
    }

    fn dispatch_window_unicode_now(&mut self, window_id: u32, text: &str) -> Result<(), String> {
        let Some(target) = self.ops.resolve_window(window_id) else {
            return Ok(());
        };
        let post_target = if self.silent_mode {
            KeyPostTarget::Pid(target.pid)
        } else {
            KeyPostTarget::HidTap
        };
        for chunk in split_utf16_chunks(text, MAX_CG_UNICODE_UTF16_UNITS) {
            self.ops
                .post_unicode_utf16(&chunk, post_target)
                .map_err(|e| format!("window unicode inject failed: {e}"))?;
        }
        Ok(())
    }

    fn release_all_held_inputs(&mut self, window_id: Option<u32>) {
        // 切窗或会话结束时立即落盘挂起的延后 mouseUp，避免按键滞留或后续事件乱序。
        if let Some(up) = self.deferred_mouse_up.take() {
            if window_id.is_none() || window_id == Some(up.target.window_id) {
                let _ = self.finish_mouse_up(up.target, up.button, up.px, up.py);
            } else {
                self.deferred_mouse_up = Some(up);
            }
        }
        if window_id.is_none() {
            self.deferred_followups.clear();
        }

        let target_windows: Vec<u32> = match window_id {
            Some(wid) => vec![wid],
            None => {
                let mut set: HashSet<u32> = self.held_mouse_buttons.keys().copied().collect();
                set.extend(self.held_keys.keys().copied());
                set.into_iter().collect()
            }
        };

        for wid in target_windows {
            if let Some(buttons) = self.held_mouse_buttons.remove(&wid) {
                let (px, py) = self
                    .last_window_pos
                    .get(&wid)
                    .copied()
                    .unwrap_or_else(|| self.ops.main_display_bounds().center());
                for btn in buttons {
                    let click_state = self.clicks.on_up(btn);
                    let _ = self.ops.post_mouse(WindowMousePost {
                        kind: WindowMouseEventKind::Up,
                        button: btn,
                        x: px,
                        y: py,
                        click_state,
                        event_number: Some(self.clicks.event_number(btn)),
                        delta_x: 0,
                        delta_y: 0,
                        modifiers: self.modifiers.cg_flags(),
                    });
                }
            }
            if let Some(keys) = self.held_keys.remove(&wid) {
                let post_target = self
                    .ops
                    .resolve_window(wid)
                    .filter(|_| self.silent_mode)
                    .map_or(KeyPostTarget::HidTap, |t| KeyPostTarget::Pid(t.pid));
                for keycode in keys {
                    if let Some(flags) = self.modifiers.update(keycode, false) {
                        let _ = self.ops.post_key(keycode, false, true, flags, post_target);
                    } else {
                        let _ = self.ops.post_key(
                            keycode,
                            false,
                            false,
                            self.modifiers.cg_flags(),
                            post_target,
                        );
                    }
                }
            }
        }

        if window_id.is_none() {
            while let Some((keycode, remaining_flags)) = self.modifiers.pop_held() {
                let _ =
                    self.ops
                        .post_key(keycode, false, true, remaining_flags, KeyPostTarget::HidTap);
            }
        }

        if !self.is_any_mouse_button_down() {
            self.last_delta_pos = None;
            if let Some(worker) = &self.restore_worker {
                worker.set_mouse_down(false);
            }
            if let Some(mon) = &mut self.drag_monitor {
                mon.end_drag();
            }
        }
    }

    fn poll_drag_out_events(&mut self) -> Vec<WindowDragOutFile> {
        self.drag_monitor
            .as_mut()
            .map(MacosDragOutMonitor::poll_drag_out_events)
            .unwrap_or_default()
    }

    #[cfg(test)]
    fn poll_cursor_restore(&mut self) -> bool {
        if self.restore_worker.is_some() {
            return false;
        }
        let now = self.ops.now();
        self.poll_cursor_restore_at(now)
    }

    #[cfg(test)]
    fn poll_cursor_restore_at(&mut self, now: Instant) -> bool {
        if self.restore_worker.is_some() {
            return false;
        }
        let Some(task) = self.pending_restore else {
            return false;
        };
        if now < task.due_at || self.is_any_mouse_button_down() {
            return false;
        }
        if self
            .ops
            .target_app_has_open_floating_popover(task.target_pid)
        {
            self.pending_restore = Some(PendingCursorRestore {
                due_at: now + POPOVER_RESTORE_RETRY_DELAY,
                target_pos: task.target_pos,
                target_pid: task.target_pid,
            });
            return false;
        }
        self.pending_restore = None;
        self.saved_host_cursor = None;
        self.ops.warp_cursor(task.target_pos.0, task.target_pos.1);
        true
    }

    fn active_virtual_display_bounds(&self) -> Option<WindowRect> {
        self.virtual_display_bounds_override.or_else(|| {
            self.virtual_display_id
                .and_then(|id| self.ops.virtual_display_bounds(id))
        })
    }

    fn is_point_on_virtual_display(&self, x: f64, y: f64) -> bool {
        self.active_virtual_display_bounds()
            .is_some_and(|b| b.contains(x, y))
    }

    fn is_any_mouse_button_down(&self) -> bool {
        self.held_mouse_buttons.values().any(|s| !s.is_empty())
    }

    fn elapsed_us(&self) -> u64 {
        u64::try_from(
            self.ops
                .now()
                .saturating_duration_since(self.origin)
                .as_micros(),
        )
        .unwrap_or(u64::MAX)
    }

    fn resolve_anchor_point(
        &self,
        target: WindowTargetInfo,
        inset: WindowContentInset,
        vbounds: Option<WindowRect>,
    ) -> (f64, f64) {
        self.last_window_pos
            .get(&target.window_id)
            .copied()
            .unwrap_or_else(|| {
                map_window_normalized_point(target.raw_frame, inset, 32768, 32768, vbounds)
            })
    }

    fn cancel_pending_cursor_restore(&mut self) {
        self.pending_restore = None;
        if let Some(worker) = &self.restore_worker {
            worker.cancel();
        }
    }

    fn capture_host_cursor_before_warp(&mut self) {
        let sampled = self
            .ops
            .current_cursor_position()
            .filter(|&(cx, cy)| !self.is_point_on_virtual_display(cx, cy));
        if let Some(pos) = sampled {
            self.last_known_host_cursor = Some(pos);
        }
        let pos_to_save = sampled
            .or(self.last_known_host_cursor)
            .unwrap_or_else(|| self.ops.main_display_bounds().center());

        if let Some(worker) = &self.restore_worker {
            // 有后台 CursorRestoreWorker 时由其唯一持有 `saved_host_cursor` 与 `pending`，
            // 归还完成后由 worker 原子清空，杜绝本地残留首次点击坐标。
            worker.cancel_and_capture_saved_cursor(pos_to_save);
            self.pending_restore = None;
            self.saved_host_cursor = None;
        } else {
            self.pending_restore = None;
            if self.saved_host_cursor.is_none() {
                self.saved_host_cursor = Some(pos_to_save);
            }
        }
    }

    fn schedule_host_cursor_restore(&mut self, delay: Duration, target_pid: i32) {
        if !self.silent_mode && self.active_virtual_display_bounds().is_none() {
            self.saved_host_cursor = None;
            self.pending_restore = None;
            if let Some(worker) = &self.restore_worker {
                worker.clear_saved_cursor();
            }
            return;
        }
        let due_at = self.ops.now() + delay;
        if let Some(worker) = &self.restore_worker {
            self.pending_restore = None;
            worker.schedule_from_saved(due_at, target_pid);
            return;
        }
        let Some(target_pos) = self.saved_host_cursor else {
            return;
        };
        self.pending_restore = Some(PendingCursorRestore {
            due_at,
            target_pos,
            target_pid,
        });
    }

    fn handle_mouse_move_or_drag(
        &mut self,
        target: WindowTargetInfo,
        px: f64,
        py: f64,
        vbounds: Option<WindowRect>,
    ) -> Result<(), String> {
        if let Some(drag_btn) = self.clicks.drag_button() {
            self.cancel_pending_cursor_restore();
            let qx = px.round() as i64;
            let qy = py.round() as i64;
            let (dx, dy) = match self.last_delta_pos {
                Some((prev_x, prev_y)) => (qx.saturating_sub(prev_x), qy.saturating_sub(prev_y)),
                None => (0, 0),
            };
            self.last_delta_pos = Some((qx, qy));

            // 拖拽期间严禁每 tick 调 CGWarpMouseCursorPosition；仅当物理光标意外漂出虚拟屏时纠偏。
            if let Some(vb) = vbounds {
                if vb.contains(px, py) {
                    if let Some((cur_x, cur_y)) = self.ops.current_cursor_position() {
                        if !vb.contains(cur_x, cur_y) {
                            self.ops.warp_cursor(px, py);
                        }
                    }
                }
            }

            self.ops
                .post_mouse(WindowMousePost {
                    kind: WindowMouseEventKind::Dragged,
                    button: drag_btn,
                    x: px,
                    y: py,
                    click_state: self.clicks.drag_click_state(drag_btn),
                    event_number: Some(self.clicks.event_number(drag_btn)),
                    delta_x: dx,
                    delta_y: dy,
                    modifiers: self.modifiers.cg_flags(),
                })
                .map_err(|e| format!("window mouse drag failed: {e}"))?;

            if drag_btn == PointerButtonKind::Left {
                if let Some(mon) = &mut self.drag_monitor {
                    let rel_x = (px - target.raw_frame.x).round() as i32;
                    let rel_y = (py - target.raw_frame.y).round() as i32;
                    let _ = mon.check_during_drag(target.window_id, rel_x, rel_y);
                }
            }
            return Ok(());
        }

        let has_popover =
            target.layer > 0 || self.ops.target_app_has_open_floating_popover(target.pid);
        if self.silent_mode && !has_popover {
            return Ok(());
        }
        if has_popover {
            self.capture_host_cursor_before_warp();
            self.ops.warp_cursor(px, py);
        }
        let qx = px.round() as i64;
        let qy = py.round() as i64;
        let (dx, dy) = match self.last_delta_pos {
            Some((prev_x, prev_y)) => (qx.saturating_sub(prev_x), qy.saturating_sub(prev_y)),
            None => (0, 0),
        };
        self.last_delta_pos = Some((qx, qy));

        self.ops
            .post_mouse(WindowMousePost {
                kind: WindowMouseEventKind::Moved,
                button: PointerButtonKind::Left,
                x: px,
                y: py,
                click_state: 1,
                event_number: None,
                delta_x: dx,
                delta_y: dy,
                modifiers: self.modifiers.cg_flags(),
            })
            .map_err(|e| format!("window mouse move failed: {e}"))?;

        if has_popover {
            self.schedule_host_cursor_restore(POPOVER_RESTORE_RETRY_DELAY, target.pid);
        }
        Ok(())
    }

    fn handle_mouse_button(
        &mut self,
        target: WindowTargetInfo,
        button: PointerButtonKind,
        pressed: bool,
        px: f64,
        py: f64,
    ) -> Result<(), String> {
        if pressed {
            self.capture_host_cursor_before_warp();
            if let Some(worker) = &self.restore_worker {
                worker.set_mouse_down(true);
            }
            self.held_mouse_buttons
                .entry(target.window_id)
                .or_default()
                .insert(button);

            // 若点击命中的最顶层窗口是同 PID 的浮动弹窗/菜单（layer > 0），严禁 raise `layer == 0` 主窗！
            let top = self.ops.topmost_window_at_point(px, py);
            let hits_same_pid_floating = top.is_some_and(|t| t.pid == target.pid && t.layer > 0);
            let already_top_same_window = top.is_some_and(|t| t.window_id == target.window_id);
            if !hits_same_pid_floating && !already_top_same_window && target.layer == 0 {
                let _ = self.ops.raise_window_for_pid(
                    target.pid,
                    target.window_id,
                    target.raw_frame,
                    target.layer,
                );
            }

            self.ops.warp_cursor(px, py);
            let qx = px.round() as i64;
            let qy = py.round() as i64;
            self.last_delta_pos = Some((qx, qy));
            let t_us = self.elapsed_us();
            let click_state = self.clicks.on_down(button, t_us, px, py);

            if button == PointerButtonKind::Left {
                if let Some(mon) = &mut self.drag_monitor {
                    let rel_x = (px - target.raw_frame.x).round() as i32;
                    let rel_y = (py - target.raw_frame.y).round() as i32;
                    mon.begin_drag(target.window_id, rel_x, rel_y);
                }
            }

            self.ops
                .post_mouse(WindowMousePost {
                    kind: WindowMouseEventKind::Down,
                    button,
                    x: px,
                    y: py,
                    click_state,
                    event_number: Some(self.clicks.event_number(button)),
                    delta_x: 0,
                    delta_y: 0,
                    modifiers: self.modifiers.cg_flags(),
                })
                .map_err(|e| format!("window mouse down failed: {e}"))?;

            self.last_mouse_down_at = Some(self.ops.now());
            Ok(())
        } else {
            // `mouseDown -> mouseUp` 强制 `>= 16ms`：非阻塞延后投递，绝不在调用线程 `thread::sleep`（P1-7）。
            if let Some(down_at) = self.last_mouse_down_at {
                let now = self.ops.now();
                let elapsed = now.saturating_duration_since(down_at);
                if elapsed < MIN_MOUSE_DOWN_TO_UP {
                    self.deferred_mouse_up = Some(DeferredMouseUp {
                        due_at: down_at + MIN_MOUSE_DOWN_TO_UP,
                        target,
                        button,
                        px,
                        py,
                    });
                    return Ok(());
                }
            }
            self.finish_mouse_up(target, button, px, py)
        }
    }

    fn finish_mouse_up(
        &mut self,
        target: WindowTargetInfo,
        button: PointerButtonKind,
        px: f64,
        py: f64,
    ) -> Result<(), String> {
        if let Some(set) = self.held_mouse_buttons.get_mut(&target.window_id) {
            set.remove(&button);
        }
        if !self.is_any_mouse_button_down() {
            if let Some(worker) = &self.restore_worker {
                worker.set_mouse_down(false);
            }
        }

        if let Some((cx, cy)) = self.ops.current_cursor_position() {
            if (cx - px).hypot(cy - py) > 2.0 {
                self.ops.warp_cursor(px, py);
            }
        }

        let click_state = self.clicks.on_up(button);
        self.ops
            .post_mouse(WindowMousePost {
                kind: WindowMouseEventKind::Up,
                button,
                x: px,
                y: py,
                click_state,
                event_number: Some(self.clicks.event_number(button)),
                delta_x: 0,
                delta_y: 0,
                modifiers: self.modifiers.cg_flags(),
            })
            .map_err(|e| format!("window mouse up failed: {e}"))?;

        self.last_delta_pos = None;
        if let Some(mon) = &mut self.drag_monitor {
            mon.end_drag();
        }
        self.schedule_host_cursor_restore(MOUSE_UP_CURSOR_RESTORE_DELAY, target.pid);
        Ok(())
    }

    fn handle_scroll(
        &mut self,
        target: WindowTargetInfo,
        px: f64,
        py: f64,
        dx: i32,
        dy: i32,
        is_pixel: bool,
    ) -> Result<(), String> {
        self.capture_host_cursor_before_warp();
        self.ops.warp_cursor(px, py);
        self.ops
            .post_scroll(WindowScrollPost {
                x: px,
                y: py,
                dx,
                dy,
                is_pixel,
                modifiers: self.modifiers.cg_flags(),
            })
            .map_err(|e| format!("window scroll failed: {e}"))?;
        self.schedule_host_cursor_restore(SCROLL_CURSOR_RESTORE_DELAY, target.pid);
        Ok(())
    }

    fn handle_key(
        &mut self,
        target: WindowTargetInfo,
        scancode: u16,
        pressed: bool,
    ) -> Result<(), String> {
        let Some(key) = key_from_set1(scancode) else {
            return Ok(());
        };
        let Some(keycode) = virtual_keycode(key) else {
            return Ok(());
        };

        let is_modifier_opt = self.modifiers.update(keycode, pressed);
        let is_modifier = is_modifier_opt.is_some();
        let cg_flags = is_modifier_opt.unwrap_or_else(|| self.modifiers.cg_flags());

        if pressed {
            self.held_keys
                .entry(target.window_id)
                .or_default()
                .insert(keycode);
        } else if let Some(set) = self.held_keys.get_mut(&target.window_id) {
            set.remove(&keycode);
        }

        let has_popover =
            target.layer > 0 || self.ops.target_app_has_open_floating_popover(target.pid);
        let requires_hid = key_requires_hid_tap(
            keycode,
            cg_flags,
            self.is_any_mouse_button_down(),
            has_popover,
        );
        let post_target = if self.silent_mode && !requires_hid {
            KeyPostTarget::Pid(target.pid)
        } else {
            KeyPostTarget::HidTap
        };

        self.ops
            .post_key(keycode, pressed, is_modifier, cg_flags, post_target)
            .map_err(|e| format!("window key inject failed: {e}"))
    }
}

fn map_mouse_button(button: MouseButton) -> Option<PointerButtonKind> {
    match button {
        MouseButton::Left => Some(PointerButtonKind::Left),
        MouseButton::Right => Some(PointerButtonKind::Right),
        MouseButton::Middle => Some(PointerButtonKind::Middle),
        MouseButton::X1 | MouseButton::X2 => None,
    }
}

#[cfg(test)]
mod tests;
