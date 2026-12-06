//! 单应用窗口静默输入的几何映射、快捷键判定与后台光标归还调度器。
//!
//! 本模块保持 100% 安全 Rust（继承 crate 级 `#![deny(unsafe_code)]`）。
//! 参考自 MIT 协议开源项目 [onekb/OpenUU](https://github.com/onekb/OpenUU)
//! （`InputInjector.swift`, `Copyright (c) 2026 onekb`）。

use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rc_input::MouseButton;

use super::cg_bridge::{query_target_app_has_open_floating_popover, warp_cursor_and_associate};

/// `mouseUp` 后归还宿主机物理光标的延迟（等待目标应用完成点击派发与弹窗弹出）。
pub const MOUSE_UP_CURSOR_RESTORE_DELAY: Duration = Duration::from_millis(180);

/// 滚轮事件后归还宿主机物理光标的延迟。
pub const SCROLL_CURSOR_RESTORE_DELAY: Duration = Duration::from_millis(20);

/// 检测到目标应用存在打开的浮动弹窗/菜单时的延后重试间隔（防止 `mouseExited` 关闭弹窗）。
pub const POPOVER_RESTORE_RETRY_DELAY: Duration = Duration::from_millis(350);

/// 光标归还因浮动弹窗延后的最大重试次数（10 × 350ms = 3.5s），防常驻浮窗永久劫持宿主机光标。
pub const MAX_POPOVER_RESTORE_RETRIES: u32 = 10;

/// `Cmd+V` 按下前的剪贴板提交宽限时长（15ms，对齐 OpenUU `usleep(15_000)`）。
pub const PASTE_CLIPBOARD_GRACE: Duration = Duration::from_millis(15);

/// 点击被其他进程遮挡的窗口并激活/抬窗后的单次落位等待时长。
pub const WINDOW_RAISE_SETTLE_STEP: Duration = Duration::from_millis(15);

/// 点击遮挡窗口后重新校验顶层窗口的最大尝试次数（上限 8 × 15ms = 120ms，首轮露头即刻退出）。
pub const WINDOW_RAISE_VERIFY_ATTEMPTS: usize = 8;

/// `resolve_window(wid)` 热路径缓存 TTL（20ms，点击/缩放/移窗时立即失效）。
pub const RESOLVE_WINDOW_CACHE_TTL: Duration = Duration::from_millis(20);

/// `target_app_has_open_floating_popover(pid)` 热路径缓存 TTL（80ms，点击/Esc 时立即失效）。
pub const POPOVER_CACHE_TTL: Duration = Duration::from_millis(80);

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

/// 将 `rc_input::InputEvent::Key` 携带的 8-bit 修饰键快照（`modifier_bits`）转换为 macOS `CGEventFlags` 掩码
/// （同时写入设备无关位与左右设备位，确保 `Cmd+C/V/A/Z/T`、`Ctrl+C` 等快捷键精确生效）。
#[must_use]
pub const fn modifiers_to_cg_flags(mods: u8) -> u64 {
    use rc_input::batch::modifier_bits as b;

    const FLAG_SHIFT: u64 = 1 << 17;
    const FLAG_CONTROL: u64 = 1 << 18;
    const FLAG_ALT: u64 = 1 << 19;
    const FLAG_COMMAND: u64 = 1 << 20;

    const NX_DEVICELCTLKEYMASK: u64 = 0x0000_0001;
    const NX_DEVICELSHIFTKEYMASK: u64 = 0x0000_0002;
    const NX_DEVICERSHIFTKEYMASK: u64 = 0x0000_0004;
    const NX_DEVICELCMDKEYMASK: u64 = 0x0000_0008;
    const NX_DEVICERCMDKEYMASK: u64 = 0x0000_0010;
    const NX_DEVICELALTKEYMASK: u64 = 0x0000_0020;
    const NX_DEVICERALTKEYMASK: u64 = 0x0000_0040;
    const NX_DEVICERCTLKEYMASK: u64 = 0x0000_2000;

    let mut flags = 0u64;
    if (mods & b::LEFT_CTRL) != 0 {
        flags |= FLAG_CONTROL | NX_DEVICELCTLKEYMASK;
    }
    if (mods & b::RIGHT_CTRL) != 0 {
        flags |= FLAG_CONTROL | NX_DEVICERCTLKEYMASK;
    }
    if (mods & b::LEFT_SHIFT) != 0 {
        flags |= FLAG_SHIFT | NX_DEVICELSHIFTKEYMASK;
    }
    if (mods & b::RIGHT_SHIFT) != 0 {
        flags |= FLAG_SHIFT | NX_DEVICERSHIFTKEYMASK;
    }
    if (mods & b::LEFT_ALT) != 0 {
        flags |= FLAG_ALT | NX_DEVICELALTKEYMASK;
    }
    if (mods & b::RIGHT_ALT) != 0 {
        flags |= FLAG_ALT | NX_DEVICERALTKEYMASK;
    }
    if (mods & b::LEFT_GUI) != 0 {
        flags |= FLAG_COMMAND | NX_DEVICELCMDKEYMASK;
    }
    if (mods & b::RIGHT_GUI) != 0 {
        flags |= FLAG_COMMAND | NX_DEVICERCMDKEYMASK;
    }
    flags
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

/// 判断 `(keycode, cg_flags)` 是否为纯 `Cmd+V`（不含 Shift/Option/Control）。
#[must_use]
pub fn is_plain_cmd_v(keycode: u16, cg_flags: u64) -> bool {
    const FLAG_SHIFT: u64 = 1 << 17;
    const FLAG_CONTROL: u64 = 1 << 18;
    const FLAG_ALT: u64 = 1 << 19;
    const FLAG_COMMAND: u64 = 1 << 20;

    keycode == 9
        && (cg_flags & FLAG_COMMAND) != 0
        && (cg_flags & (FLAG_SHIFT | FLAG_CONTROL | FLAG_ALT)) == 0
}

/// 判断浮层窗口是否为需要保护的瞬时菜单/弹窗（排除超大常驻浮动面板与 `layer > 105` 系统护盾层）。
#[must_use]
pub fn is_transient_floating_popover(layer: i32, width: f64, height: f64) -> bool {
    if !(1..=105).contains(&layer) {
        return false;
    }
    if layer >= 100 {
        width >= 42.0 && height >= 22.0 && (width >= 50.0 || height >= 36.0)
    } else {
        // 仅放行中等尺寸瞬时 Popover，过滤大型常驻浮动面板/画中画窗口（防永久阻塞宿主光标归还）。
        width >= 84.0 && height >= 48.0 && width <= 600.0 && height <= 600.0
    }
}

/// 判定 `CGWindowListCopyWindowInfo` 中的在屏窗口是否应参与单应用点击顶层命中/遮挡判定。
///
/// macOS 系统外壳（如 `Dock/程序坞` layer=20、`NotificationCenter/通知中心` layer=23、
/// `Window Server` 菜单栏 layer=24、`ControlCenter` layer=25）均位于 `layer >= 20` 且常驻全屏
/// `alpha = 1.0` 穿透层。若把异进程 `layer >= 20` 窗口当成遮挡，所有 `layer == 0` 应用窗都永远
/// 无法抬到其上方，导致点击被 100% 误判遮挡并丢弃。
///
/// 因此仅纳入：
/// 1. 任意进程的常规/浮动/模态应用窗（`0..=19`，不含 `>= 20` 系统外壳），用于真实跨应用遮挡检测与抬窗验证；
/// 2. 目标同进程的常规窗与浮动弹窗/右键菜单（`owner_pid == target_pid && (0..=105).contains(&layer)`），
///    用于识别同进程浮层点击并禁止误抬主窗。
#[must_use]
pub fn is_topmost_hit_candidate(
    layer: i32,
    owner_pid: i32,
    target_pid: i32,
    alpha: f64,
    bounds: WindowRect,
) -> bool {
    if owner_pid <= 0
        || !alpha.is_finite()
        || alpha <= 0.01
        || !bounds.x.is_finite()
        || !bounds.y.is_finite()
        || !bounds.width.is_finite()
        || !bounds.height.is_finite()
        || bounds.width <= 1.0
        || bounds.height <= 1.0
    {
        return false;
    }
    if (0..=19).contains(&layer) {
        return true;
    }
    owner_pid == target_pid && (20..=105).contains(&layer)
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
    pub(crate) retries: u32,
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

            // 归还前检测目标 App 是否有打开的 Popover / Menu，有则延后 350ms 重试防 `mouseExited` 关弹窗；
            // 达到最大重试上限（默认 10 次 = 3.5s）时停止延后并强制归还光标，避免常驻浮窗永久劫持宿主机光标。
            if task.retries < MAX_POPOVER_RESTORE_RETRIES && has_popover(task.target_pid) {
                let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
                if !g.shutdown && !g.mouse_down && g.pending.is_none() {
                    let target_pos = g.saved_host_cursor.unwrap_or(task.target_pos);
                    g.pending = Some(PendingCursorRestore {
                        due_at: Instant::now() + POPOVER_RESTORE_RETRY_DELAY,
                        target_pos,
                        target_pid: task.target_pid,
                        retries: task.retries.saturating_add(1),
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
            retries: 0,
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

/// 窗口鼠标投递参数（供 `WindowSystemOps` 抽象消费）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct WindowMousePost {
    pub(crate) kind: WindowMouseEventKind,
    pub(crate) button: MouseButton,
    pub(crate) x: f64,
    pub(crate) y: f64,
    pub(crate) click_state: i64,
    pub(crate) event_number: Option<i64>,
    pub(crate) delta_x: i64,
    pub(crate) delta_y: i64,
    pub(crate) modifiers: u64,
}

/// 鼠标事件子类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WindowMouseEventKind {
    Moved,
    Down,
    Up,
    Dragged,
}

/// 滚轮投递参数。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct WindowScrollPost {
    pub(crate) x: f64,
    pub(crate) y: f64,
    pub(crate) dx: i32,
    pub(crate) dy: i32,
    pub(crate) is_pixel: bool,
    pub(crate) modifiers: u64,
}

/// 键盘投递目标。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KeyPostTarget {
    /// 静默投递到目标进程 PID（`CGEventPostToPid`）。
    Pid(i32),
    /// 投递到全局 HID 事件 tap（系统快捷键、弹窗 `Esc`、`Cmd+W` 或非静默模式）。
    HidTap,
}

/// `Cmd+W` 前置激活与精确聚焦校验结果（防止误关宿主机无关应用或同应用兄弟窗口）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TargetFocusStatus {
    /// 目标进程确为前台且精确目标窗口已获得焦点，可安全向 HID 投递 `Cmd+W`。
    TargetWindowFocused,
    /// 目标进程为前台，但目标为微信无边框预览窗或同应用兄弟窗仍持焦点，应回退至定向关窗。
    FallbackToSpecificClose,
    /// 目标进程未能成为前台进程，严禁向 HID 投递 `Cmd+W` 以免误关宿主机本地窗口。
    NotTargetProcess,
}

/// 将非左/右鼠标键映射为 macOS `kCGMouseEventButtonNumber`（`Middle=2`、`X1=3`、`X2=4`）。
#[must_use]
pub(crate) const fn other_mouse_button_number(button: MouseButton) -> Option<i64> {
    match button {
        MouseButton::Left | MouseButton::Right => None,
        MouseButton::Middle => Some(2),
        MouseButton::X1 => Some(3),
        MouseButton::X2 => Some(4),
    }
}

const CLICK_CHAIN_TIMEOUT_US: u64 = 500_000;
const CLICK_CHAIN_RADIUS_PT: f64 = 4.0;

fn window_button_slot_index(button: MouseButton) -> usize {
    match button {
        MouseButton::Left => 0,
        MouseButton::Right => 1,
        MouseButton::Middle => 2,
        MouseButton::X1 => 3,
        MouseButton::X2 => 4,
    }
}

fn window_button_bit(button: MouseButton) -> u8 {
    1u8 << window_button_slot_index(button)
}

/// 单应用窗口路由器 5 键（Left/Right/Middle/X1/X2）连击、拖拽与事件号追踪器（P1-3）。
#[derive(Debug, Default, Clone)]
pub(crate) struct WindowClickTracker {
    pressed_mask: u8,
    last_downs: [Option<(u64, f64, f64, i64)>; 5],
    next_event_number: i64,
    active_event_numbers: [i64; 5],
}

impl WindowClickTracker {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn on_down(&mut self, button: MouseButton, t_us: u64, x: f64, y: f64) -> i64 {
        let idx = window_button_slot_index(button);
        let next_count = match self.last_downs[idx] {
            Some((prev_t, prev_x, prev_y, prev_count))
                if t_us.saturating_sub(prev_t) <= CLICK_CHAIN_TIMEOUT_US
                    && (x - prev_x).hypot(y - prev_y) <= CLICK_CHAIN_RADIUS_PT =>
            {
                (prev_count + 1).min(3)
            }
            _ => 1,
        };
        self.next_event_number = self.next_event_number.wrapping_add(1).max(1);
        self.active_event_numbers[idx] = self.next_event_number;
        self.last_downs[idx] = Some((t_us, x, y, next_count));
        self.pressed_mask |= window_button_bit(button);
        next_count
    }

    pub(crate) fn on_up(&mut self, button: MouseButton) -> i64 {
        self.pressed_mask &= !window_button_bit(button);
        let idx = window_button_slot_index(button);
        self.last_downs[idx].map(|(_, _, _, c)| c).unwrap_or(1)
    }

    pub(crate) fn drag_click_state(&self, button: MouseButton) -> i64 {
        let idx = window_button_slot_index(button);
        self.last_downs[idx].map(|(_, _, _, c)| c).unwrap_or(1)
    }

    pub(crate) fn event_number(&self, button: MouseButton) -> i64 {
        self.active_event_numbers[window_button_slot_index(button)]
    }

    pub(crate) fn drag_button(&self) -> Option<MouseButton> {
        const ORDER: [MouseButton; 5] = [
            MouseButton::Left,
            MouseButton::Right,
            MouseButton::Middle,
            MouseButton::X1,
            MouseButton::X2,
        ];
        ORDER
            .into_iter()
            .find(|&btn| (self.pressed_mask & window_button_bit(btn)) != 0)
    }
}
