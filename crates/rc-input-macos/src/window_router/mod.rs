//! macOS 单应用窗口静默输入路由器与拖拽文件拖出检测。
//!
//! 职责：
//! - 平行于全屏 [`crate::InputBridge`]（完全不触碰全屏热路径），为单应用无缝窗口模式提供
//!   按 `window_id` 实时解析坐标、静默光标保存与弹窗保护归还、拖拽防 warp、浮层防误抬主窗、
//!   遮挡点击先激活校验、`mouseDown → mouseUp >= 16ms` 最小间隔、修饰键快照融合、安全 `Cmd+W` /
//!   `Cmd+V` 宽限、本地 IME UTF-16 码点安全分片注入与按投递目标精确防卡键释放；
//! - 窗口已关闭或不存在时**静默返回 `Ok(())`**，绝不向 `HostSession` 抛错导致整条会话断连；
//! - 集成纯线程安全 CarbonCore 拖拽粘贴板检测（[`MacosDragOutMonitor`]），严禁后台线程碰 AppKit。
//!
//! 窗口静默输入防坑策略参考自 MIT 协议开源项目
//! [onekb/OpenUU](https://github.com/onekb/OpenUU)（`InputInjector.swift`,
//! `Copyright (c) 2026 onekb`）。

mod ax_ops;
mod cg_bridge;
pub mod drag_pasteboard;
mod geometry;
mod hover;
mod threaded;

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

use rc_input::{InputEvent, MouseButton};

use crate::ffi::ModifierTracker;
use crate::keymap::virtual_keycode;
use crate::plan::{split_utf16_chunks, MAX_CG_UNICODE_UTF16_UNITS};
use crate::scancode::key_from_set1;

use cg_bridge::{
    KeyPostTarget, TargetFocusStatus, WindowMouseEventKind, WindowMousePost, WindowScrollPost,
    WindowSystemOps,
};
#[cfg(test)]
use geometry::is_physical_mouse_takeover;
use geometry::{
    CursorRestoreWorker, HoverOcclusionSnapshot, PendingCursorRestore, WindowClickTracker,
    WINDOW_RAISE_SETTLE_STEP, WINDOW_RAISE_VERIFY_ATTEMPTS,
};

pub use drag_pasteboard::{
    parse_file_url_to_path, sweep_stale_dragout_temp_dirs, validate_drag_out_file_path,
    MacosDragOutMonitor, WindowDragOutFile, MAX_DRAG_OUT_FILE_BYTES,
};
pub use geometry::{
    is_plain_cmd_v, is_plain_cmd_w, is_system_global_shortcut, is_topmost_hit_candidate,
    is_transient_floating_popover, key_requires_hid_tap, map_window_normalized_point,
    modifiers_to_cg_flags, WindowContentInset, WindowRect, WindowTargetInfo,
    HOVER_CURSOR_RESTORE_DELAY, HOVER_OCCLUSION_CACHE_TTL, LEAVE_CURSOR_RESTORE_DELAY,
    MAX_POPOVER_RESTORE_RETRIES, MIN_MOUSE_DOWN_TO_UP, MOUSE_UP_CURSOR_RESTORE_DELAY,
    PASTE_CLIPBOARD_GRACE, PHYSICAL_MOUSE_SETTLE_WINDOW, PHYSICAL_MOUSE_TAKEOVER_TOLERANCE_PT,
    POPOVER_CACHE_TTL, POPOVER_RESTORE_RETRY_DELAY, RESOLVE_WINDOW_CACHE_TTL,
    SCROLL_CURSOR_RESTORE_DELAY, VIRTUAL_DISPLAY_CLAMP_INSET,
};
pub use threaded::MacosWindowInputRouter;

const MAX_CACHE_ENTRIES: usize = 128;
/// IOKit CapsLock 写入后避免读回陈旧 OS 状态的稳定窗口（50ms）。
const CAPS_LOCK_SETTLE_WINDOW: Duration = Duration::from_millis(50);
/// `CGEventFlags::CGEventFlagAlphaShift`（`0x0001_0000`）。
const CG_FLAG_ALPHA_SHIFT: u64 = 0x0001_0000;

/// 未满 `MIN_MOUSE_DOWN_TO_UP`（16ms）的非阻塞延后抬起事件。
struct DeferredMouseUp {
    due_at: Instant,
    target: WindowTargetInfo,
    button: MouseButton,
    px: f64,
    py: f64,
}

/// 在延后 `mouseUp` 等待窗口期间到达的后续事件，严格按 FIFO 顺序在 `mouseUp` 之后执行。
enum QueuedFollowup {
    Input {
        window_id: u32,
        event: InputEvent,
    },
    Unicode {
        window_id: u32,
        text: String,
    },
    SyncLockState {
        caps_lock: Option<bool>,
        apply_hardware: bool,
    },
}

impl QueuedFollowup {
    fn window_id(&self) -> Option<u32> {
        match self {
            Self::Input { window_id, .. } | Self::Unicode { window_id, .. } => Some(*window_id),
            Self::SyncLockState { .. } => None,
        }
    }
}

/// 单应用窗口静默输入路由核心状态机（100% 安全 Rust，可同步离线单测或由后台有序线程驱动）。
pub(crate) struct RouterCore {
    ops: Box<dyn WindowSystemOps>,
    pub(crate) silent_mode: bool,
    virtual_display_id: Option<u32>,
    virtual_display_bounds_override: Option<WindowRect>,
    content_insets: HashMap<u32, WindowContentInset>,
    clicks: WindowClickTracker,
    modifiers: ModifierTracker,
    caps_lock_on: bool,
    caps_lock_last_set_at: Option<Instant>,
    origin: Instant,
    /// 按归一化坐标 `(0..=65535)` 记忆各窗口最近指针锚点，窗口移动/缩放后自动按最新 frame 重算（Host P1-8）。
    last_window_norm_pos: HashMap<u32, (u16, u16)>,
    last_delta_pos: Option<(i64, i64)>,
    /// 仅在无 `restore_worker`（离线单测）时使用；生产模式下唯一收口于 [`CursorRestoreWorker`]。
    saved_host_cursor: Option<(f64, f64)>,
    last_known_host_cursor: Option<(f64, f64)>,
    /// 仅在无 `restore_worker`（离线单测）时用于本地物理鼠接管判定。
    inline_last_injected_cursor_pos: Option<(f64, f64)>,
    inline_last_injected_at: Option<Instant>,
    /// 最近一次投递悬停/点击/滚轮的目标 `(window_id, pid)`，用于防乱序 `Sync` 离窗与关窗收紧归还。
    last_hover_window: Option<(u32, i32)>,
    /// 仅在无 `restore_worker`（离线单测）时使用；生产模式下唯一收口于 [`CursorRestoreWorker`]。
    pub(crate) pending_restore: Option<PendingCursorRestore>,
    pub(crate) restore_worker: Option<CursorRestoreWorker>,
    held_mouse_buttons: HashMap<u32, HashSet<MouseButton>>,
    /// 因目标窗口被宿主机其他应用遮挡而被中止的 `MouseDown`，用于抑制紧随其后的孤立 `MouseUp`。
    suppressed_mouse_downs: HashMap<u32, HashSet<MouseButton>>,
    /// 按窗口与键码记录真实按下时的 `(pid, KeyPostTarget)`，保证松键/退场精准投递至原目标（Host P1-3）。
    held_keys: HashMap<u32, HashMap<u16, (i32, KeyPostTarget)>>,
    held_modifier_targets: HashMap<u16, KeyPostTarget>,
    last_mouse_down_at: Option<Instant>,
    deferred_mouse_up: Option<DeferredMouseUp>,
    deferred_followups: VecDeque<QueuedFollowup>,
    resolve_cache: HashMap<u32, (Instant, Option<WindowTargetInfo>)>,
    popover_cache: HashMap<i32, (Instant, bool)>,
    hover_occlusion_snapshot: Option<HoverOcclusionSnapshot>,
    pub(crate) drag_monitor: Option<MacosDragOutMonitor>,
}

impl RouterCore {
    pub(crate) fn from_ops(
        ops: Box<dyn WindowSystemOps>,
        drag_monitor: Option<MacosDragOutMonitor>,
    ) -> Self {
        let origin = ops.now();
        let caps_lock_on = ops.get_caps_lock_state();
        Self {
            ops,
            silent_mode: true,
            virtual_display_id: None,
            virtual_display_bounds_override: None,
            content_insets: HashMap::new(),
            clicks: WindowClickTracker::new(),
            modifiers: ModifierTracker::new(),
            caps_lock_on,
            caps_lock_last_set_at: None,
            origin,
            last_window_norm_pos: HashMap::new(),
            last_delta_pos: None,
            saved_host_cursor: None,
            last_known_host_cursor: None,
            inline_last_injected_cursor_pos: None,
            inline_last_injected_at: None,
            last_hover_window: None,
            pending_restore: None,
            restore_worker: None,
            held_mouse_buttons: HashMap::new(),
            suppressed_mouse_downs: HashMap::new(),
            held_keys: HashMap::new(),
            held_modifier_targets: HashMap::new(),
            last_mouse_down_at: None,
            deferred_mouse_up: None,
            deferred_followups: VecDeque::new(),
            resolve_cache: HashMap::new(),
            popover_cache: HashMap::new(),
            hover_occlusion_snapshot: None,
            drag_monitor,
        }
    }

    pub(crate) fn set_silent_mode(&mut self, enabled: bool) {
        self.silent_mode = enabled;
    }

    pub(crate) fn set_content_inset(&mut self, window_id: u32, inset: WindowContentInset) {
        self.content_insets.insert(window_id, inset);
        self.resolve_cache.remove(&window_id);
    }

    pub(crate) fn remove_window_state(&mut self, window_id: u32) {
        self.content_insets.remove(&window_id);
        self.last_window_norm_pos.remove(&window_id);
        self.resolve_cache.remove(&window_id);
        self.suppressed_mouse_downs.remove(&window_id);
        self.hover_occlusion_snapshot = None;
        self.deferred_followups
            .retain(|item| item.window_id() != Some(window_id));
        if self
            .deferred_mouse_up
            .as_ref()
            .is_some_and(|up| up.target.window_id == window_id)
        {
            if let Some(up) = self.deferred_mouse_up.take() {
                let _ = self.finish_mouse_up(up.target, up.button, up.px, up.py);
            }
            let _ = self.drain_deferred_followups_if_ready();
        }
        if let Some((hover_wid, hover_pid)) = self.last_hover_window {
            if hover_wid == window_id {
                self.last_hover_window = None;
                self.last_delta_pos = None;
                if !self.is_any_mouse_button_down() && self.deferred_mouse_up.is_none() {
                    self.schedule_host_cursor_restore(LEAVE_CURSOR_RESTORE_DELAY, hover_pid);
                }
            }
        }
    }

    pub(crate) fn set_virtual_display_id(&mut self, display_id: Option<u32>) {
        self.virtual_display_id = display_id;
        self.resolve_cache.clear();
        self.hover_occlusion_snapshot = None;
        self.sync_restore_worker_vd_bounds();
    }

    pub(crate) fn set_virtual_display_bounds_override(&mut self, bounds: Option<WindowRect>) {
        self.virtual_display_bounds_override = bounds;
        self.resolve_cache.clear();
        self.hover_occlusion_snapshot = None;
        self.sync_restore_worker_vd_bounds();
    }

    pub(crate) fn set_watched_windows(&mut self, window_ids: &[u32]) {
        if let Some(mon) = &mut self.drag_monitor {
            mon.set_watched_windows(window_ids);
        }
    }

    pub(crate) fn has_active_drag(&self) -> bool {
        self.drag_monitor
            .as_ref()
            .is_some_and(MacosDragOutMonitor::has_active_drag)
    }

    pub(crate) fn next_delayed_due_at(&self) -> Option<Instant> {
        self.deferred_mouse_up.as_ref().map(|d| d.due_at)
    }

    fn resolve_window_cached(
        &mut self,
        window_id: u32,
        bypass_cache: bool,
    ) -> Option<WindowTargetInfo> {
        let now = self.ops.now();
        if !bypass_cache {
            if let Some(&(cached_at, info)) = self.resolve_cache.get(&window_id) {
                if now.saturating_duration_since(cached_at) < RESOLVE_WINDOW_CACHE_TTL {
                    return info;
                }
            }
        }
        let info = self.ops.resolve_window(window_id);
        if self.resolve_cache.len() >= MAX_CACHE_ENTRIES {
            self.resolve_cache.clear();
        }
        self.resolve_cache.insert(window_id, (now, info));
        info
    }

    fn has_open_floating_popover_cached(&mut self, pid: i32) -> bool {
        let now = self.ops.now();
        if let Some(&(cached_at, has_pop)) = self.popover_cache.get(&pid) {
            if now.saturating_duration_since(cached_at) < POPOVER_CACHE_TTL {
                return has_pop;
            }
        }
        let has_pop = self.ops.target_app_has_open_floating_popover(pid);
        if self.popover_cache.len() >= MAX_CACHE_ENTRIES {
            self.popover_cache.clear();
        }
        self.popover_cache.insert(pid, (now, has_pop));
        has_pop
    }

    fn drain_deferred_followups_if_ready(&mut self) -> Result<(), String> {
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
                QueuedFollowup::SyncLockState {
                    caps_lock,
                    apply_hardware,
                } => {
                    self.apply_lock_state_now(caps_lock, apply_hardware);
                }
            }
        }
        Ok(())
    }

    fn refresh_caps_lock_from_os(&mut self) {
        let now = self.ops.now();
        let within_settle = self
            .caps_lock_last_set_at
            .is_some_and(|t| now.saturating_duration_since(t) < CAPS_LOCK_SETTLE_WINDOW);
        if !within_settle {
            self.caps_lock_on = self.ops.get_caps_lock_state();
        }
    }

    fn caps_lock_cg_flag(&self) -> u64 {
        if self.caps_lock_on {
            CG_FLAG_ALPHA_SHIFT
        } else {
            0
        }
    }

    pub(crate) fn sync_lock_state(&mut self, caps_lock: Option<bool>, apply_hardware: bool) {
        let now = self.ops.now();
        let _ = self.flush_due_delayed_at(now);
        if self.deferred_mouse_up.is_some() {
            if let Some(QueuedFollowup::SyncLockState {
                caps_lock: prev_caps,
                apply_hardware: prev_hw,
            }) = self.deferred_followups.back_mut()
            {
                if let Some(v) = caps_lock {
                    *prev_caps = Some(v);
                }
                *prev_hw |= apply_hardware;
            } else {
                self.deferred_followups
                    .push_back(QueuedFollowup::SyncLockState {
                        caps_lock,
                        apply_hardware,
                    });
            }
            return;
        }
        self.apply_lock_state_now(caps_lock, apply_hardware);
    }

    fn apply_lock_state_now(&mut self, caps_lock: Option<bool>, apply_hardware: bool) {
        let Some(target) = caps_lock else {
            return;
        };
        if apply_hardware {
            self.refresh_caps_lock_from_os();
            if self.caps_lock_on != target {
                if self.ops.set_caps_lock_state(target).is_err() {
                    self.caps_lock_on = self.ops.get_caps_lock_state();
                    self.caps_lock_last_set_at = None;
                    return;
                }
                self.caps_lock_on = target;
                self.caps_lock_last_set_at = Some(self.ops.now());
            }
        } else {
            // 硬件写由全屏主注入器异步承担：立即对齐本地软件影子并开启 50ms 稳定窗口，
            // 避免在后台 IOKit 落位前被 `get_caps_lock_state()` 读回旧值覆盖。
            self.caps_lock_on = target;
            self.caps_lock_last_set_at = Some(self.ops.now());
        }
    }

    pub(crate) fn flush_due_delayed_at(&mut self, now: Instant) -> Result<(), String> {
        let Some(due_at) = self.deferred_mouse_up.as_ref().map(|d| d.due_at) else {
            return self.drain_deferred_followups_if_ready();
        };
        if now < due_at {
            return Ok(());
        }
        if let Some(up) = self.deferred_mouse_up.take() {
            self.finish_mouse_up(up.target, up.button, up.px, up.py)?;
        }
        self.drain_deferred_followups_if_ready()
    }

    pub(crate) fn inject_window_input(
        &mut self,
        window_id: u32,
        event: InputEvent,
    ) -> Result<(), String> {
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
        // 指针离窗信号（`InputEvent::Sync`）先于 `resolve_window_cached` 拦截，零 CGWindow IPC 且兼容已关闭弹窗。
        if matches!(event, InputEvent::Sync) {
            self.handle_pointer_leave(window_id);
            return Ok(());
        }
        // 点击时绕过 resolve_window / popover / occlusion 缓存以捕获最新窗口几何与菜单变化。
        let is_click = matches!(event, InputEvent::MouseButton { .. });
        let Some(target) = self.resolve_window_cached(window_id, is_click) else {
            return Ok(());
        };
        if is_click {
            self.popover_cache.remove(&target.pid);
            self.hover_occlusion_snapshot = None;
        }
        let inset = self
            .content_insets
            .get(&window_id)
            .copied()
            .unwrap_or_default();
        let vbounds = self.active_virtual_display_bounds();
        if let Some(worker) = &self.restore_worker {
            worker.set_virtual_display_bounds(vbounds);
        }

        match event {
            InputEvent::MouseMove { x, y } => {
                self.last_window_norm_pos.insert(window_id, (x, y));
                let (px, py) = map_window_normalized_point(target.raw_frame, inset, x, y, vbounds);
                self.handle_mouse_move_or_drag(target, px, py, vbounds)
            }
            InputEvent::MouseButton { button, pressed } => {
                let (px, py) = self.resolve_anchor_point(target, inset, vbounds);
                self.handle_mouse_button(target, button, pressed, px, py)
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
                scancode,
                pressed,
                modifiers,
            } => self.handle_key(target, scancode, pressed, modifiers),
            InputEvent::Sync => Ok(()),
        }
    }

    pub(crate) fn inject_window_unicode_text(
        &mut self,
        window_id: u32,
        text: &str,
    ) -> Result<(), String> {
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
        let Some(target) = self.resolve_window_cached(window_id, false) else {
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

    pub(crate) fn release_all_held_inputs(&mut self, window_id: Option<u32>) {
        let mut released_cursor_pid: Option<i32> = None;
        // 切窗或会话结束时立即落盘挂起的延后 mouseUp，避免按键滞留或后续事件永久滞留在队列中。
        if let Some(up) = self.deferred_mouse_up.take() {
            if window_id.is_none() || window_id == Some(up.target.window_id) {
                if window_id == Some(up.target.window_id) {
                    released_cursor_pid = Some(up.target.pid);
                }
                let _ = self.finish_mouse_up(up.target, up.button, up.px, up.py);
            } else {
                self.deferred_mouse_up = Some(up);
            }
        }
        match window_id {
            None => {
                self.deferred_followups.clear();
                self.resolve_cache.clear();
                self.popover_cache.clear();
                self.suppressed_mouse_downs.clear();
                self.hover_occlusion_snapshot = None;
                self.last_hover_window = None;
            }
            Some(wid) => {
                self.deferred_followups
                    .retain(|item| item.window_id() != Some(wid));
                self.resolve_cache.remove(&wid);
                self.suppressed_mouse_downs.remove(&wid);
                self.hover_occlusion_snapshot = None;
                if let Some((w, pid)) = self.last_hover_window {
                    if w == wid {
                        self.last_hover_window = None;
                        released_cursor_pid = Some(pid);
                    }
                }
            }
        }

        let target_windows: Vec<u32> = match window_id {
            Some(wid) => vec![wid],
            None => {
                let mut set: HashSet<u32> = self.held_mouse_buttons.keys().copied().collect();
                set.extend(self.held_keys.keys().copied());
                set.into_iter().collect()
            }
        };

        let vbounds = self.active_virtual_display_bounds();
        for wid in target_windows {
            if let Some(buttons) = self.held_mouse_buttons.remove(&wid) {
                let resolved = self.ops.resolve_window(wid);
                if window_id == Some(wid) && !buttons.is_empty() && released_cursor_pid.is_none() {
                    released_cursor_pid = Some(resolved.map(|t| t.pid).unwrap_or(0));
                }
                let (px, py) = if let Some(target) = resolved {
                    let inset = self.content_insets.get(&wid).copied().unwrap_or_default();
                    self.resolve_anchor_point(target, inset, vbounds)
                } else {
                    self.ops.main_display_bounds().center()
                };
                let mut posted_up = false;
                for btn in buttons {
                    let click_state = self.clicks.on_up(btn);
                    if self
                        .ops
                        .post_mouse(WindowMousePost {
                            kind: WindowMouseEventKind::Up,
                            button: btn,
                            x: px,
                            y: py,
                            click_state,
                            event_number: Some(self.clicks.event_number(btn)),
                            delta_x: 0,
                            delta_y: 0,
                            modifiers: self.modifiers.cg_flags(),
                        })
                        .is_ok()
                    {
                        posted_up = true;
                    }
                }
                if posted_up {
                    self.record_injected_cursor_pos((px, py));
                }
            }
            if let Some(keys) = self.held_keys.remove(&wid) {
                for (keycode, (_pid, post_target)) in keys {
                    if let Some(flags) = self.modifiers.update(keycode, false) {
                        self.held_modifier_targets.remove(&keycode);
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
                let post_target = self
                    .held_modifier_targets
                    .remove(&keycode)
                    .unwrap_or(KeyPostTarget::HidTap);
                let _ = self
                    .ops
                    .post_key(keycode, false, true, remaining_flags, post_target);
            }
            self.held_modifier_targets.clear();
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
        if window_id.is_none() {
            self.restore_host_cursor_now_if_saved();
        } else if let Some(target_pid) = released_cursor_pid {
            // 生产关窗路径先调 `release_all_held_inputs(Some(wid))` 再调 `remove_window_state(wid)`：
            // 若此处清理了悬停或按压态且当前无剩余按键/延后松键，必须立刻按 120ms 离窗节奏排程归还，
            // 杜绝 3000ms 悬浮延迟滞留或按压中关窗导致光标永久滞留虚拟屏。
            if !self.is_any_mouse_button_down() && self.deferred_mouse_up.is_none() {
                self.schedule_host_cursor_restore(LEAVE_CURSOR_RESTORE_DELAY, target_pid);
            }
        }

        // 若延后 mouseUp 已清空，立即刷出属于其他窗口的后续事件，杜绝滞留（Host P1-3）。
        if self.deferred_mouse_up.is_none() && !self.deferred_followups.is_empty() {
            let _ = self.drain_deferred_followups_if_ready();
        }
    }

    pub(crate) fn poll_drag_out_events(&mut self) -> Vec<WindowDragOutFile> {
        self.drag_monitor
            .as_mut()
            .map(MacosDragOutMonitor::poll_drag_out_events)
            .unwrap_or_default()
    }

    #[cfg(test)]
    pub(crate) fn poll_cursor_restore(&mut self) -> bool {
        if self.restore_worker.is_some() {
            return false;
        }
        let now = self.ops.now();
        self.poll_cursor_restore_at(now)
    }

    #[cfg(test)]
    pub(crate) fn poll_cursor_restore_at(&mut self, now: Instant) -> bool {
        if self.restore_worker.is_some() {
            return false;
        }
        let Some(task) = self.pending_restore else {
            return false;
        };
        if now < task.due_at || self.is_any_mouse_button_down() {
            return false;
        }
        if task.retries < MAX_POPOVER_RESTORE_RETRIES
            && self
                .ops
                .target_app_has_open_floating_popover(task.target_pid)
        {
            self.pending_restore = Some(PendingCursorRestore {
                due_at: now + POPOVER_RESTORE_RETRY_DELAY,
                target_pos: task.target_pos,
                target_pid: task.target_pid,
                retries: task.retries.saturating_add(1),
            });
            return false;
        }
        self.pending_restore = None;
        let saved = self.saved_host_cursor.take();
        let last_inj = self.inline_last_injected_cursor_pos.take();
        let last_at = self.inline_last_injected_at.take();
        let vd_bounds = self.active_virtual_display_bounds();
        let taken_over = is_physical_mouse_takeover(
            self.ops.current_cursor_position(),
            last_inj,
            last_at.map(|t| now.saturating_duration_since(t)),
            vd_bounds,
        );
        if taken_over {
            return false;
        }
        let target_pos = saved.unwrap_or(task.target_pos);
        self.ops.warp_cursor(target_pos.0, target_pos.1);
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
        let (nx, ny) = self
            .last_window_norm_pos
            .get(&target.window_id)
            .copied()
            .unwrap_or((32768, 32768));
        map_window_normalized_point(target.raw_frame, inset, nx, ny, vbounds)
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
            worker.cancel_and_capture_saved_cursor(pos_to_save, sampled.is_some());
            self.pending_restore = None;
            self.saved_host_cursor = None;
        } else {
            self.pending_restore = None;
            let now = self.ops.now();
            let physical_takeover = sampled.is_some()
                && geometry::is_physical_mouse_takeover(
                    sampled,
                    self.inline_last_injected_cursor_pos,
                    self.inline_last_injected_at
                        .map(|t| now.saturating_duration_since(t)),
                    self.active_virtual_display_bounds(),
                );
            if self.saved_host_cursor.is_none() || physical_takeover {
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
            retries: 0,
        });
    }

    fn handle_mouse_button(
        &mut self,
        target: WindowTargetInfo,
        button: MouseButton,
        pressed: bool,
        px: f64,
        py: f64,
    ) -> Result<(), String> {
        if pressed {
            // 若点击命中的最顶层窗口是同 PID 的浮动弹窗/菜单（layer > 0），严禁 raise `layer == 0` 主窗；
            // 若被宿主机其他进程窗口遮挡，先激活并抬窗，随后短暂落位并二次校验顶层窗口，防止点击误击宿主机本地应用（STAB-P0-7）。
            let top = self.ops.topmost_window_at_point(px, py, target.pid);
            let hits_same_pid_floating = top.is_some_and(|t| t.pid == target.pid && t.layer > 0);
            let already_top_same_window = top.is_some_and(|t| t.window_id == target.window_id);
            let occluded_by_other_process = top.is_some_and(|t| t.pid != target.pid);
            if !hits_same_pid_floating && !already_top_same_window && target.layer == 0 {
                let _ = self.ops.raise_window_for_pid(
                    target.pid,
                    target.window_id,
                    target.raw_frame,
                    target.layer,
                );
                if occluded_by_other_process {
                    let mut uncovered = false;
                    for _ in 0..WINDOW_RAISE_VERIFY_ATTEMPTS {
                        self.ops.settle_sleep(WINDOW_RAISE_SETTLE_STEP);
                        let after = self.ops.topmost_window_at_point(px, py, target.pid);
                        if after
                            .is_none_or(|t| t.pid == target.pid || t.window_id == target.window_id)
                        {
                            uncovered = true;
                            break;
                        }
                    }
                    if !uncovered {
                        // 目标窗口仍被宿主机其他无关应用遮挡，拒绝盲发 HID 点击并抑制配对 `MouseUp`。
                        self.suppressed_mouse_downs
                            .entry(target.window_id)
                            .or_default()
                            .insert(button);
                        return Ok(());
                    }
                }
            }
            if let Some(set) = self.suppressed_mouse_downs.get_mut(&target.window_id) {
                set.remove(&button);
                if set.is_empty() {
                    self.suppressed_mouse_downs.remove(&target.window_id);
                }
            }

            self.capture_host_cursor_before_warp();
            if let Some(worker) = &self.restore_worker {
                worker.set_mouse_down(true);
            }
            self.held_mouse_buttons
                .entry(target.window_id)
                .or_default()
                .insert(button);

            let already_at_point = self
                .ops
                .current_cursor_position()
                .is_some_and(|(cx, cy)| (cx - px).hypot(cy - py) <= 1.0);
            if !already_at_point {
                self.ops.warp_cursor(px, py);
            }
            let qx = px.round() as i64;
            let qy = py.round() as i64;
            self.last_delta_pos = Some((qx, qy));
            let t_us = self.elapsed_us();
            let click_state = self.clicks.on_down(button, t_us, px, py);

            if button == MouseButton::Left {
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
            self.record_injected_cursor_pos((px, py));
            self.last_hover_window = Some((target.window_id, target.pid));

            self.last_mouse_down_at = Some(self.ops.now());
            Ok(())
        } else {
            if let Some(set) = self.suppressed_mouse_downs.get_mut(&target.window_id) {
                if set.remove(&button) {
                    if set.is_empty() {
                        self.suppressed_mouse_downs.remove(&target.window_id);
                    }
                    return Ok(());
                }
            }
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
        button: MouseButton,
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
        self.record_injected_cursor_pos((px, py));
        self.last_hover_window = Some((target.window_id, target.pid));

        self.last_delta_pos = None;
        if let Some(mon) = &mut self.drag_monitor {
            mon.end_drag();
        }
        let restore_delay = if self.active_virtual_display_bounds().is_some() {
            HOVER_CURSOR_RESTORE_DELAY
        } else {
            MOUSE_UP_CURSOR_RESTORE_DELAY
        };
        self.schedule_host_cursor_restore(restore_delay, target.pid);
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
        self.record_injected_cursor_pos((px, py));
        self.last_hover_window = Some((target.window_id, target.pid));
        let restore_delay = if self.active_virtual_display_bounds().is_some() {
            HOVER_CURSOR_RESTORE_DELAY
        } else {
            SCROLL_CURSOR_RESTORE_DELAY
        };
        self.schedule_host_cursor_restore(restore_delay, target.pid);
        Ok(())
    }

    fn handle_key(
        &mut self,
        target: WindowTargetInfo,
        scancode: u16,
        pressed: bool,
        event_modifiers: u8,
    ) -> Result<(), String> {
        let Some(key) = key_from_set1(scancode) else {
            return Ok(());
        };
        let Some(keycode) = virtual_keycode(key) else {
            return Ok(());
        };
        if keycode == 0x39 {
            // CapsLock（0x3A → kVK_CapsLock 0x39）统一为边沿翻转语义：松键为 no-op，绝不进入 `held_keys`；
            // 按下通过 IOKit 翻转硬件态并在失败时优雅回退 FlagsChanged，确保后续 `CGEventPostToPid` 携带正确 AlphaShift。
            if !pressed {
                return Ok(());
            }
            self.refresh_caps_lock_from_os();
            let next = !self.caps_lock_on;
            if self.ops.set_caps_lock_state(next).is_ok() {
                self.caps_lock_on = next;
                self.caps_lock_last_set_at = Some(self.ops.now());
            } else {
                let fallback_flags =
                    self.modifiers.cg_flags() | if next { CG_FLAG_ALPHA_SHIFT } else { 0 };
                if self
                    .ops
                    .post_key(0x39, true, true, fallback_flags, KeyPostTarget::HidTap)
                    .is_ok()
                {
                    self.caps_lock_on = next;
                    self.caps_lock_last_set_at = Some(self.ops.now());
                } else {
                    self.caps_lock_on = self.ops.get_caps_lock_state();
                    self.caps_lock_last_set_at = None;
                }
            }
            return Ok(());
        }
        if keycode == 53 {
            self.popover_cache.remove(&target.pid);
        }

        self.refresh_caps_lock_from_os();
        let alpha_shift_flag = self.caps_lock_cg_flag();
        let is_modifier_opt = self.modifiers.update(keycode, pressed);
        let is_modifier = is_modifier_opt.is_some();
        let tracked_flags = is_modifier_opt.unwrap_or_else(|| self.modifiers.cg_flags());
        // 修饰键松键时仅采信更新后的 `tracked_flags`，防止客户端仍携带旧修饰位导致修饰键卡死；
        // 其余情形融合事件修饰位快照，并叠加 CapsLock `AlphaShift` 确保 `CGEventPostToPid` 正确输出大小写（UX-P0-1 / #54）。
        let cg_flags = if is_modifier && !pressed {
            tracked_flags | alpha_shift_flag
        } else {
            tracked_flags | modifiers_to_cg_flags(event_modifiers) | alpha_shift_flag
        };

        // 安全 `Cmd+W`：先激活并聚焦精确目标窗口，仅当目标进程确为前台且目标窗获焦才发 HID `Cmd+W`；
        // 对微信无边框预览窗或同应用兄弟窗仍持焦点时回退定向关窗，绝不误关宿主机本地应用（UX-P0-2 / P1-3）。
        if is_plain_cmd_w(keycode, cg_flags) {
            if pressed {
                match self.ops.activate_and_focus_specific_window(
                    target.pid,
                    target.window_id,
                    target.raw_frame,
                    target.layer,
                ) {
                    TargetFocusStatus::TargetWindowFocused => {
                        self.held_keys
                            .entry(target.window_id)
                            .or_default()
                            .insert(keycode, (target.pid, KeyPostTarget::HidTap));
                        return self
                            .ops
                            .post_key(keycode, true, false, cg_flags, KeyPostTarget::HidTap)
                            .map_err(|e| format!("window cmd+w inject failed: {e}"));
                    }
                    TargetFocusStatus::FallbackToSpecificClose => {
                        let _ = self.ops.close_specific_remote_window(
                            target.pid,
                            target.window_id,
                            target.raw_frame,
                            target.layer,
                        );
                        return Ok(());
                    }
                    TargetFocusStatus::NotTargetProcess => {
                        return Ok(());
                    }
                }
            } else {
                let recorded = self
                    .held_keys
                    .get_mut(&target.window_id)
                    .and_then(|m| m.remove(&keycode));
                if let Some((_pid, post_target)) = recorded {
                    return self
                        .ops
                        .post_key(keycode, false, false, cg_flags, post_target)
                        .map_err(|e| format!("window cmd+w up inject failed: {e}"));
                }
                return Ok(());
            }
        }

        // `Cmd+V` 按下前给刚同步到达的剪贴板留 15ms 提交宽限（对齐 OpenUU `usleep(15_000)`）。
        if pressed && is_plain_cmd_v(keycode, cg_flags) {
            self.ops.settle_sleep(PASTE_CLIPBOARD_GRACE);
        }

        let has_popover = target.layer > 0 || self.has_open_floating_popover_cached(target.pid);
        let requires_hid = key_requires_hid_tap(
            keycode,
            cg_flags,
            self.is_any_mouse_button_down(),
            has_popover,
        );
        let default_target = if self.silent_mode && !requires_hid {
            KeyPostTarget::Pid(target.pid)
        } else {
            KeyPostTarget::HidTap
        };

        let post_target = if pressed {
            self.held_keys
                .entry(target.window_id)
                .or_default()
                .insert(keycode, (target.pid, default_target));
            if is_modifier {
                self.held_modifier_targets.insert(keycode, default_target);
            }
            default_target
        } else {
            let from_win = self
                .held_keys
                .get_mut(&target.window_id)
                .and_then(|m| m.remove(&keycode))
                .map(|(_, t)| t);
            let from_mod = if is_modifier {
                self.held_modifier_targets.remove(&keycode)
            } else {
                None
            };
            from_win.or(from_mod).unwrap_or(default_target)
        };

        self.ops
            .post_key(keycode, pressed, is_modifier, cg_flags, post_target)
            .map_err(|e| format!("window key inject failed: {e}"))
    }
}

#[cfg(test)]
mod hover_tests;
#[cfg(test)]
mod item4b_tests;
#[cfg(test)]
mod tests;
