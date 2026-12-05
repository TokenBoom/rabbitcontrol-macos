//! 单应用窗口静默输入的几何映射、快捷键判定与后台光标归还调度器。
//!
//! 本模块保持 100% 安全 Rust（继承 crate 级 `#![deny(unsafe_code)]`）。
//! 参考自 MIT 协议开源项目 [onekb/OpenUU](https://github.com/onekb/OpenUU)
//! （`InputInjector.swift`, `Copyright (c) 2026 onekb`）。

use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::cg_bridge::{query_target_app_has_open_floating_popover, warp_cursor_and_associate};

/// `mouseUp` 后归还宿主机物理光标的延迟（等待目标应用完成点击派发与弹窗弹出）。
pub const MOUSE_UP_CURSOR_RESTORE_DELAY: Duration = Duration::from_millis(180);

/// 滚轮事件后归还宿主机物理光标的延迟。
pub const SCROLL_CURSOR_RESTORE_DELAY: Duration = Duration::from_millis(20);

/// 检测到目标应用存在打开的浮动弹窗/菜单时的延后重试间隔（防止 `mouseExited` 关闭弹窗）。
pub const POPOVER_RESTORE_RETRY_DELAY: Duration = Duration::from_millis(350);

/// `mouseDown` 到 `mouseUp` 的最小时间间隔（保证至少一个 60Hz runloop 回合完成点击命中）。
pub const MIN_MOUSE_DOWN_TO_UP: Duration = Duration::from_millis(16);

/// 虚拟显示器边界安全内缩量（逻辑点），防止点击越界泄漏到相邻主物理屏。
pub const VIRTUAL_DISPLAY_CLAMP_INSET: f64 = 2.0;

/// 全局坐标系中的矩形（逻辑点，原点位于主显示器左上角，y 轴向下）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WindowRect {
    /// 左边界 X。
    pub x: f64,
    /// 上边界 Y。
    pub y: f64,
    /// 宽度（逻辑点）。
    pub width: f64,
    /// 高度（逻辑点）。
    pub height: f64,
}

impl WindowRect {
    /// 构造矩形。
    #[must_use]
    pub const fn new(x: f64, y: f64, width: f64, height: f64) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    /// 矩形中心点坐标。
    #[must_use]
    pub fn center(self) -> (f64, f64) {
        (self.x + self.width * 0.5, self.y + self.height * 0.5)
    }

    /// 判断点 `(px, py)` 是否落在本矩形范围内。
    #[must_use]
    pub fn contains(self, px: f64, py: f64) -> bool {
        px >= self.x && px <= self.x + self.width && py >= self.y && py <= self.y + self.height
    }

    /// 向内收缩 `(dx, dy)` 逻辑点（宽度或高度不足时收缩至中心点不反转）。
    #[must_use]
    pub fn inset_by(self, dx: f64, dy: f64) -> Self {
        let new_w = (self.width - dx * 2.0).max(0.0);
        let new_h = (self.height - dy * 2.0).max(0.0);
        let new_x = if new_w > 0.0 {
            self.x + dx
        } else {
            self.x + self.width * 0.5
        };
        let new_y = if new_h > 0.0 {
            self.y + dy
        } else {
            self.y + self.height * 0.5
        };
        Self::new(new_x, new_y, new_w, new_h)
    }

    /// 将坐标 `(px, py)` 钳制在本矩形闭区间内（`NaN` 退化到边界值）。
    #[must_use]
    pub fn clamp_point(self, px: f64, py: f64) -> (f64, f64) {
        let clamped_x = px.max(self.x).min(self.x + self.width);
        let clamped_y = py.max(self.y).min(self.y + self.height);
        (clamped_x, clamped_y)
    }
}

/// 窗口内容区相对 `CGWindow` 原始外框的透明阴影裁剪内边距（逻辑点）。
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct WindowContentInset {
    /// 左侧透明阴影宽度。
    pub left: f64,
    /// 顶部透明阴影高度。
    pub top: f64,
    /// 右侧透明阴影宽度。
    pub right: f64,
    /// 底部透明阴影高度。
    pub bottom: f64,
}

impl WindowContentInset {
    /// 仅指定左上角内边距偏移（右侧与底部为 `0.0`）。
    #[must_use]
    pub const fn from_origin(left: f64, top: f64) -> Self {
        Self {
            left,
            top,
            right: 0.0,
            bottom: 0.0,
        }
    }

    /// 指定四边内边距。
    #[must_use]
    pub const fn new(left: f64, top: f64, right: f64, bottom: f64) -> Self {
        Self {
            left,
            top,
            right,
            bottom,
        }
    }
}

/// 经 `CGWindowListCopyWindowInfo` 实时解析出的目标窗口信息。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WindowTargetInfo {
    /// `CGWindowID`。
    pub window_id: u32,
    /// 所属进程 PID。
    pub pid: i32,
    /// 全局坐标原始外框（含可能的透明阴影）。
    pub raw_frame: WindowRect,
    /// WindowServer 层级（`0` 为常规窗口，`> 0` 为弹窗/菜单/浮层）。
    pub layer: i32,
}

/// 将单窗归一化坐标 `0..=65535` 映射到全局桌面坐标（逻辑点）。
///
/// 计算公式：`raw_frame.origin + content_inset.(left, top) + (norm_x * logical_w, norm_y * logical_h)`，
/// 其中 `logical_w = max(0, raw_frame.width - left - right)`、`logical_h = max(0, raw_frame.height - top - bottom)`；
/// 当提供 `virtual_display_bounds` 时，强制钳制至 `virtual_display_bounds.inset_by(2.0, 2.0)`，
/// 防止虚拟屏隔离模式下的点击越界泄漏到主物理屏。
#[must_use]
pub fn map_window_normalized_point(
    raw_frame: WindowRect,
    inset: WindowContentInset,
    norm_x: u16,
    norm_y: u16,
    virtual_display_bounds: Option<WindowRect>,
) -> (f64, f64) {
    let logical_w = (raw_frame.width - inset.left - inset.right).max(0.0);
    let logical_h = (raw_frame.height - inset.top - inset.bottom).max(0.0);
    let nx = f64::from(norm_x) / 65535.0;
    let ny = f64::from(norm_y) / 65535.0;
    let px = raw_frame.x + inset.left + nx * logical_w;
    let py = raw_frame.y + inset.top + ny * logical_h;
    match virtual_display_bounds {
        Some(vbounds) => vbounds
            .inset_by(VIRTUAL_DISPLAY_CLAMP_INSET, VIRTUAL_DISPLAY_CLAMP_INSET)
            .clamp_point(px, py),
        None => (px, py),
    }
}

/// 判断 `(keycode, cg_flags)` 是否为必须走全局 HID tap 的 macOS 系统快捷键。
#[must_use]
pub fn is_system_global_shortcut(keycode: u16, cg_flags: u64) -> bool {
    const FLAG_SHIFT: u64 = 1 << 17;
    const FLAG_CONTROL: u64 = 1 << 18;
    const FLAG_COMMAND: u64 = 1 << 20;

    let cmd = (cg_flags & FLAG_COMMAND) != 0;
    let ctrl = (cg_flags & FLAG_CONTROL) != 0;
    let shift = (cg_flags & FLAG_SHIFT) != 0;

    let cmd_switcher = cmd && matches!(keycode, 48 | 49);
    let ctrl_spaces = ctrl && matches!(keycode, 123..=126);
    let cmd_shift_shot = cmd && shift && matches!(keycode, 20 | 21 | 23);

    cmd_switcher || ctrl_spaces || cmd_shift_shot
}

/// 判断 `(keycode, cg_flags)` 是否为纯 `Cmd+W`（不含 Shift/Option/Control）。
#[must_use]
pub fn is_plain_cmd_w(keycode: u16, cg_flags: u64) -> bool {
    const FLAG_SHIFT: u64 = 1 << 17;
    const FLAG_CONTROL: u64 = 1 << 18;
    const FLAG_ALT: u64 = 1 << 19;
    const FLAG_COMMAND: u64 = 1 << 20;

    keycode == 13
        && (cg_flags & FLAG_COMMAND) != 0
        && (cg_flags & (FLAG_SHIFT | FLAG_CONTROL | FLAG_ALT)) == 0
}

/// 判断键盘事件是否必须走全局 HID tap（而非静默 `CGEventPostToPid`）。
#[must_use]
pub fn key_requires_hid_tap(
    keycode: u16,
    cg_flags: u64,
    is_mouse_button_down: bool,
    has_open_popover: bool,
) -> bool {
    is_system_global_shortcut(keycode, cg_flags)
        || is_plain_cmd_w(keycode, cg_flags)
        || (keycode == 53 && (is_mouse_button_down || has_open_popover))
}

/// 待执行的宿主机光标归还任务。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct PendingCursorRestore {
    pub(crate) due_at: Instant,
    pub(crate) target_pos: (f64, f64),
    pub(crate) target_pid: i32,
}

#[derive(Default)]
struct RestoreWorkerState {
    saved_host_cursor: Option<(f64, f64)>,
    pending: Option<PendingCursorRestore>,
    mouse_down: bool,
    shutdown: bool,
}

type PopoverCheckFn = Box<dyn Fn(i32) -> bool + Send + 'static>;
type WarpCursorFn = Box<dyn Fn(f64, f64) + Send + 'static>;

/// 延迟光标归还后台线程（`Drop` 同步回收，避免阻塞输入热路径）。
///
/// 唯一拥有 `saved_host_cursor` 与 `pending` 归还状态（P1-7）：归还完成后原子清空
/// `saved_host_cursor`，防止后续点击仍被旧坐标拉回或由上层重复瞬移。
pub(crate) struct CursorRestoreWorker {
    shared: Arc<(Mutex<RestoreWorkerState>, Condvar)>,
    thread: Option<JoinHandle<()>>,
}

impl CursorRestoreWorker {
    pub(crate) fn spawn() -> Self {
        Self::spawn_with_hooks(
            Box::new(query_target_app_has_open_floating_popover),
            Box::new(warp_cursor_and_associate),
        )
    }

    pub(crate) fn spawn_with_hooks(has_popover: PopoverCheckFn, warp: WarpCursorFn) -> Self {
        let shared = Arc::new((Mutex::new(RestoreWorkerState::default()), Condvar::new()));
        let bg = Arc::clone(&shared);
        let thread = thread::Builder::new()
            .name("rc-win-cursor-restore".to_string())
            .spawn(move || Self::run_loop(bg, has_popover, warp))
            .ok();
        Self { shared, thread }
    }

    fn run_loop(
        shared: Arc<(Mutex<RestoreWorkerState>, Condvar)>,
        has_popover: PopoverCheckFn,
        warp: WarpCursorFn,
    ) {
        let (lock, cvar) = &*shared;
        loop {
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            if guard.shutdown {
                return;
            }
            let Some(task) = guard.pending else {
                let _g = cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
                continue;
            };
            let now = Instant::now();
            if now < task.due_at {
                let wait = task.due_at.saturating_duration_since(now);
                let _ = cvar
                    .wait_timeout(guard, wait)
                    .unwrap_or_else(|e| e.into_inner());
                continue;
            }
            if guard.mouse_down {
                guard.pending = None;
                continue;
            }
            guard.pending = None;
            drop(guard);

            // 归还前检测目标 App 是否有打开的 Popover / Menu，有则延后 350ms 重试防 `mouseExited` 关弹窗。
            if has_popover(task.target_pid) {
                let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
                if !g.shutdown && !g.mouse_down && g.pending.is_none() {
                    let target_pos = g.saved_host_cursor.unwrap_or(task.target_pos);
                    g.pending = Some(PendingCursorRestore {
                        due_at: Instant::now() + POPOVER_RESTORE_RETRY_DELAY,
                        target_pos,
                        target_pid: task.target_pid,
                    });
                }
            } else {
                warp(task.target_pos.0, task.target_pos.1);
                let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
                if !g.mouse_down && g.pending.is_none() {
                    g.saved_host_cursor = None;
                }
            }
        }
    }

    /// 取消未到期的归还任务，并仅在当前未保存宿主机光标时记录新坐标。
    pub(crate) fn cancel_and_capture_saved_cursor(&self, pos: (f64, f64)) {
        let (lock, cvar) = &*self.shared;
        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        g.pending = None;
        if g.saved_host_cursor.is_none() {
            g.saved_host_cursor = Some(pos);
        }
        cvar.notify_one();
    }

    /// 清空已保存的宿主机光标与挂起任务（非静默且无虚拟屏时调用）。
    pub(crate) fn clear_saved_cursor(&self) {
        let (lock, cvar) = &*self.shared;
        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        g.saved_host_cursor = None;
        g.pending = None;
        cvar.notify_one();
    }

    pub(crate) fn cancel(&self) {
        let (lock, cvar) = &*self.shared;
        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        g.pending = None;
        cvar.notify_one();
    }

    pub(crate) fn set_mouse_down(&self, down: bool) {
        let (lock, cvar) = &*self.shared;
        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        g.mouse_down = down;
        if down {
            g.pending = None;
        }
        cvar.notify_one();
    }

    pub(crate) fn schedule_from_saved(&self, due_at: Instant, target_pid: i32) {
        let (lock, cvar) = &*self.shared;
        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        if g.shutdown || g.mouse_down {
            return;
        }
        let Some(target_pos) = g.saved_host_cursor else {
            return;
        };
        g.pending = Some(PendingCursorRestore {
            due_at,
            target_pos,
            target_pid,
        });
        cvar.notify_one();
    }
}

impl Drop for CursorRestoreWorker {
    fn drop(&mut self) {
        {
            let (lock, cvar) = &*self.shared;
            let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
            g.shutdown = true;
            g.pending = None;
            g.saved_host_cursor = None;
            cvar.notify_all();
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}
