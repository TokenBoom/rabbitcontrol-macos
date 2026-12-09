//! macOS 输入捕获器（仅 macOS）：CGEventTap → `rc_input::InputCapture`。
//!
//! 消除「macOS 侧有注入无捕获」的空档——本模块与 [`Injector`]（注入）
//! 成对：控制端用 [`CgCapture`] 把本机键鼠事件转成 rc-input 的归一化
//! 事件流，受控端用 [`InputBridge`](crate::bridge::InputBridge) 还原。
//!
//! # 结构（与注入侧同构：纯函数 + FFI 边界）
//!
//! | 层 | 文件 | 职责 |
//! |---|---|---|
//! | 纯映射 | 本模块 [`raw_to_input`] 等 | RawCgEvent → `rc_input::InputEvent`（归一化 / 键码 / 修饰键 / 滚轮符号），无授权也能单测 |
//! | FFI | [`ffi::tap`](crate::ffi) | CGEventTap 线程 / CFRunLoop / 回调抽取 / 重启用，**全部 unsafe 收口** |
//! | 组装 | 本模块 [`CgCapture`] | 权限预检 + 通道泵（`next_events`） |
//!
//! # 权限（沿用注入器的模式，绝不静默空转）
//!
//! 监听 tap 同样需要授权（辅助功能，或较弱的输入监控）。未授权有两种
//! 暗坑：`CGEventTapCreate` 返回 NULL（可见，映射 [`InputError::TapCreateFailed`]），
//! 或创建成功但收不到任何事件。[`CgCapture::new`] 先 `AXIsProcessTrusted()`
//! 预检（未授权直接 [`InputError::NotTrusted`]，附系统设置路径），再等
//! tap 线程「创建 + 挂源 + enable」握手成功才返回——两条坑都堵死。
//!
//! # 映射约定（与注入侧严格互逆，保证回环闭合）
//!
//! - **坐标**：`CGEventGetLocation` 的全局点坐标，先平移进
//!   [`ScreenBounds`]（全部在线显示器的联合边界——与注入桥
//!   [`InputBridge::map_point`](crate::bridge::InputBridge) 的定义域一致，
//!   单显示器时即主屏），再用 [`rc_input::normalize_coord`] 归一化到
//!   `0..=65535`；
//! - **键**：虚拟键码经 [`key_from_virtual_keycode`](crate::keymap) 还原
//!   逻辑键，再经 [`set1_scancode`](crate::scancode) 转扫描码。表缺的键
//!   （`Fn` / `KeypadEqual` 有键无码；F13–F20、音量/亮度/媒体、JIS 专属、
//!   ISO Section 无 `Key` 变体）**显式丢弃并计数**
//!   （[`CgCapture::dropped_unmapped`]），绝不编造映射；
//! - **修饰键**：快照取 `kCGEventSourceFlagsState(HIDSystemState)`（它不
//!   分左右侧，一律先落在左位；事件本身是左/右修饰键时再精确修正到
//!   对应侧，见 [`refine_modifier_side`]）。macOS 修饰键不产生 keyDown/
//!   keyUp 而是产生 `flagsChanged`，按下与否由事件 flags 里对应位的新
//!   状态判定（[`flags_changed_pressed`]）；
//! - **滚轮**：`Axis1`（垂直，向上为正）直传 `delta`；`Axis2`（水平，
//!   向左为正）取负——rc-input 约定水平 `delta > 0` 为向右。单位是
//!   CG 行单位，即 rc-input 线格式 `MouseWheel.delta` 的规范单位
//!   （见 `rc_input::InputEvent::MouseWheel`；注入侧按同单位
//!   `ScrollEventUnit::LINE` 投递，回环对称）。
//!
//! # 生命周期
//!
//! 构造时采样屏幕边界；显示器热插拔后应**重建**捕获器（同注入器约定）。
//! [`Drop`] 置位 stop 标志，tap 线程在 ≤100ms 内自退（不走 `CFRunLoopStop`，
//! 见 `ffi::tap` 模块文档的竞态说明）。

use crate::error::InputError;
use crate::ffi;
use crate::keymap::{key_from_virtual_keycode, Key};
use crate::plan::ScreenBounds;
use crate::scancode::set1_scancode;
use rc_input::batch::modifier_bits;
use rc_input::{normalize_coord, InputCapture, InputEvent, MouseButton};
use rc_types::{Error, Result};
use std::sync::{Arc, Mutex};
use std::time::Duration;

// ─────────────────────────────────────────────────────────────────
// 回调线程送来的纯数据（ffi::tap 抽取）
// ─────────────────────────────────────────────────────────────────

/// 事件的粗分类（从 `CGEventType` 归并而来）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RawKind {
    /// 指针移动（含三种 Dragged：按住按键拖动也是移动）。
    MouseMove,
    /// 按下（左 / 右 / 中 / 侧键，具体看 `button`）。
    MouseDown,
    /// 抬起。
    MouseUp,
    /// 滚轮（`wheel1` 垂直 / `wheel2` 水平）。
    Scroll,
    /// 普通键按下。
    KeyDown,
    /// 普通键抬起。
    KeyUp,
    /// 修饰键状态变化（macOS 修饰键不产生 keyDown/keyUp）。
    FlagsChanged,
}

/// 回调线程抽取的 CGEvent 纯数据快照（FFI 边界与映射层的交接类型）。
///
/// 只含原始数值，不做任何翻译——翻译全部在 [`raw_to_input`]（纯函数），
/// 因此映射逻辑无需授权、无需 CGEvent 即可单测。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct RawCgEvent {
    /// 事件分类。
    pub kind: RawKind,
    /// 全局坐标 x（点，原点 = 主屏左上角，副屏可为负）。仅鼠标类事件有效。
    pub x: f64,
    /// 全局坐标 y。
    pub y: f64,
    /// 按钮号（CG 编号：0=左 1=右 2=中 3=X1 4=X2，与 `MouseButton` 一致）。
    pub button: i64,
    /// 虚拟键码（`kVK_*`）。仅 KeyDown/KeyUp/FlagsChanged 有效。
    pub keycode: u16,
    /// 滚轮 Axis1：垂直滚动量（行单位，向上为正）。
    pub wheel1: i64,
    /// 滚轮 Axis2：水平滚动量（行单位，向左为正）。
    pub wheel2: i64,
    /// 事件自带 flags 位集（`CGEventFlags`，FlagsChanged 判按下用）。
    pub event_flags: u64,
    /// `kCGEventSourceFlagsState(HIDSystemState)` 快照（Key 事件修饰键字段用）。
    pub state_flags: u64,
}

// ─────────────────────────────────────────────────────────────────
// 纯映射函数（全部可离线单测）
// ─────────────────────────────────────────────────────────────────

/// `CGEventFlags` 的设备无关修饰键位（CGEventTypes.h，ABI 稳定值；
/// 离线测试与 core-graphics 的 `CGEventFlags` 常量互锁）。
///
/// NUMERIC_PAD / HELP / NON_COALESCED 生产路径不消费（rc 修饰键位没有
/// 对应），只在与 CGEventFlags 的互锁测试里出现——完整位表保留作对照。
#[cfg_attr(not(test), allow(dead_code))]
mod cg_flags {
    /// CapsLock（AlphaShift）。
    pub const ALPHA_SHIFT: u64 = 0x0001_0000;
    /// Shift（不分左右）。
    pub const SHIFT: u64 = 0x0002_0000;
    /// Control（不分左右）。
    pub const CONTROL: u64 = 0x0004_0000;
    /// Option/Alt（不分左右）。
    pub const ALTERNATE: u64 = 0x0008_0000;
    /// Command（不分左右）。
    pub const COMMAND: u64 = 0x0010_0000;
    /// 小键盘区标志。
    pub const NUMERIC_PAD: u64 = 0x0020_0000;
    /// Help 键。
    pub const HELP: u64 = 0x0040_0000;
    /// Fn 键。
    pub const SECONDARY_FN: u64 = 0x0080_0000;
    /// 事件未被合并标志。
    pub const NON_COALESCED: u64 = 0x0000_0100;
}

/// `kCGEventSourceFlagsState` 快照 → rc-input 修饰键位集。
///
/// CG 的 flags **不分左右侧**，generic 位一律落在左位（约定）；
/// 事件本身是哪侧修饰键由 [`refine_modifier_side`] 修正。
/// AlphaShift / NumericPad / Help / SecondaryFn / NonCoalesced 在
/// rc-input 的 8 个修饰键位里没有对应，丢弃。
pub(crate) fn modifiers_from_state_flags(flags: u64) -> u8 {
    let mut m = 0u8;
    if flags & cg_flags::SHIFT != 0 {
        m |= modifier_bits::LEFT_SHIFT;
    }
    if flags & cg_flags::CONTROL != 0 {
        m |= modifier_bits::LEFT_CTRL;
    }
    if flags & cg_flags::ALTERNATE != 0 {
        m |= modifier_bits::LEFT_ALT;
    }
    if flags & cg_flags::COMMAND != 0 {
        m |= modifier_bits::LEFT_GUI;
    }
    m
}

/// 修饰键事件对快照的左右侧修正。
///
/// generic 位落在左位只是占位；本事件就是某个左/右修饰键时，按实际
/// 侧别重摆该对位（清左/右两位后按 `pressed` 置实际侧）。非修饰键
/// 原样返回。
pub(crate) fn refine_modifier_side(bits: u8, key: Key, pressed: bool) -> u8 {
    use Key::*;
    let pair = match key {
        LeftControl | RightControl => (modifier_bits::LEFT_CTRL, modifier_bits::RIGHT_CTRL),
        LeftShift | RightShift => (modifier_bits::LEFT_SHIFT, modifier_bits::RIGHT_SHIFT),
        LeftOption | RightOption => (modifier_bits::LEFT_ALT, modifier_bits::RIGHT_ALT),
        LeftCommand | RightCommand => (modifier_bits::LEFT_GUI, modifier_bits::RIGHT_GUI),
        _ => return bits,
    };
    let side = matches!(key, RightControl | RightShift | RightOption | RightCommand);
    let mut m = bits & !(pair.0 | pair.1);
    if pressed {
        m |= if side { pair.1 } else { pair.0 };
    }
    m
}

/// 该逻辑键对应的 `CGEventFlags` 位（FlagsChanged 的按下判定依据）。
///
/// 只有会改变 flags 位的键（八个修饰键 + CapsLock + Fn）返回 `Some`；
/// 其余键不会以 FlagsChanged 形式出现，返回 `None`（调用方丢弃）。
pub(crate) fn flags_bit_for_modifier_key(key: Key) -> Option<u64> {
    use Key::*;
    match key {
        LeftShift | RightShift => Some(cg_flags::SHIFT),
        LeftControl | RightControl => Some(cg_flags::CONTROL),
        LeftOption | RightOption => Some(cg_flags::ALTERNATE),
        LeftCommand | RightCommand => Some(cg_flags::COMMAND),
        CapsLock => Some(cg_flags::ALPHA_SHIFT),
        Fn => Some(cg_flags::SECONDARY_FN),
        _ => None,
    }
}

/// flagsChanged 事件的按下状态：事件 flags 是**变化后的新位集**，
/// 对应位亮着 = 该修饰键现在是按下。
pub(crate) fn flags_changed_pressed(key: Key, event_flags: u64) -> Option<bool> {
    let bit = flags_bit_for_modifier_key(key)?;
    Some(event_flags & bit != 0)
}

/// 全局点坐标 → 归一化 `0..=65535`（相对 `bounds` 联合边界）。
///
/// 与注入桥 `InputBridge::map_point` 严格互逆：`0 ↦ bounds 左上`、
/// `extent-1 ↦ 65535`。越界坐标（显示器热插拔间的瞬时窗口）钳进边界。
pub(crate) fn normalize_point(x: f64, y: f64, b: ScreenBounds) -> (u16, u16) {
    let w = b.width.max(1.0).round();
    let h = b.height.max(1.0).round();
    let lx = (x - b.x).round().clamp(0.0, (w - 1.0).max(0.0));
    let ly = (y - b.y).round().clamp(0.0, (h - 1.0).max(0.0));
    (
        normalize_coord(lx as u32, w as u32),
        normalize_coord(ly as u32, h as u32),
    )
}

/// CG 按钮号 → `MouseButton`。未知按钮号（≥5，某些多键鼠标）返回 `None`。
fn cg_button_to_mouse(button: i64) -> Option<MouseButton> {
    match button {
        0 => Some(MouseButton::Left),
        1 => Some(MouseButton::Right),
        2 => Some(MouseButton::Middle),
        3 => Some(MouseButton::X1),
        4 => Some(MouseButton::X2),
        _ => None,
    }
}

/// `i64` → `i16` 钳制（滚轮量；异常巨大值钳边界而不是截断错乱）。
fn clamp_i16(v: i64) -> i16 {
    v.clamp(i16::MIN as i64, i16::MAX as i64) as i16
}

/// RawCgEvent → `rc_input::InputEvent`（纯函数，本模块的核心）。
///
/// 返回 `None` = 无法忠实翻译（表外键码 / 未知按钮号 / 双轴零滚动 /
/// 非修饰键的 flagsChanged），调用方丢弃并计数——绝不编造映射。
///
/// 已知取舍：滚轮事件两轴同亮（触控板对角线滚动）时只取绝对值更大的
/// 主轴——rc-input 的 `MouseWheel` 单事件只装一个轴。
pub(crate) fn raw_to_input(raw: &RawCgEvent, bounds: ScreenBounds) -> Option<InputEvent> {
    match raw.kind {
        RawKind::MouseMove => {
            let (x, y) = normalize_point(raw.x, raw.y, bounds);
            Some(InputEvent::MouseMove { x, y })
        }
        RawKind::MouseDown | RawKind::MouseUp => {
            let button = cg_button_to_mouse(raw.button)?;
            Some(InputEvent::MouseButton {
                button,
                pressed: raw.kind == RawKind::MouseDown,
            })
        }
        RawKind::Scroll => {
            if raw.wheel1 == 0 && raw.wheel2 == 0 {
                return None; // 零滚动是噪声
            }
            if raw.wheel1.abs() >= raw.wheel2.abs() {
                Some(InputEvent::MouseWheel {
                    delta: clamp_i16(raw.wheel1),
                    horizontal: false,
                })
            } else {
                // CG Axis2 向左为正；rc-input 约定向右为正 → 取负。
                Some(InputEvent::MouseWheel {
                    delta: clamp_i16(-raw.wheel2),
                    horizontal: true,
                })
            }
        }
        RawKind::KeyDown | RawKind::KeyUp => {
            let key = key_from_virtual_keycode(raw.keycode)?;
            let pressed = raw.kind == RawKind::KeyDown;
            let mut modifiers = modifiers_from_state_flags(raw.state_flags);
            modifiers = refine_modifier_side(modifiers, key, pressed);
            let scancode = set1_scancode(key)?;
            Some(InputEvent::Key {
                scancode,
                pressed,
                modifiers,
            })
        }
        RawKind::FlagsChanged => {
            let key = key_from_virtual_keycode(raw.keycode)?;
            let pressed = flags_changed_pressed(key, raw.event_flags)?;
            let mut modifiers = modifiers_from_state_flags(raw.state_flags);
            modifiers = refine_modifier_side(modifiers, key, pressed);
            let scancode = set1_scancode(key)?;
            Some(InputEvent::Key {
                scancode,
                pressed,
                modifiers,
            })
        }
    }
}

/// RawCgEvent → `0..=2` 条 `rc_input::InputEvent`（纯函数；返回 `true` 表示事件已映射或已知去重，
/// 返回 `false` 表示表外键码 / 未知按钮 / 零滚动，由调用方计入 `dropped_unmapped`）。
///
/// 特别处理 `Key::CapsLock` 的 `FlagsChanged`：macOS 原生为电平跳变事件，按 `last_caps_lock`
/// 去重（中文输入法短按 `AlphaShift == 0` 态未变时输出 0 条且返回 `true` 不误计丢弃）；
/// 仅在 `AlphaShift` 真实翻转时展开为跨平台统一的边沿脉冲 `[Key(0x3A, true), Key(0x3A, false)]`。
pub(crate) fn raw_to_inputs(
    raw: &RawCgEvent,
    bounds: ScreenBounds,
    last_caps_lock: &mut Option<bool>,
    out: &mut Vec<InputEvent>,
) -> bool {
    if raw.kind == RawKind::FlagsChanged {
        let Some(key) = key_from_virtual_keycode(raw.keycode) else {
            return false;
        };
        if key == Key::CapsLock {
            let Some(next) = flags_changed_pressed(key, raw.event_flags) else {
                return false;
            };
            if *last_caps_lock == Some(next) {
                return true;
            }
            *last_caps_lock = Some(next);
            let modifiers = modifiers_from_state_flags(raw.state_flags);
            let Some(scancode) = set1_scancode(key) else {
                return false;
            };
            out.push(InputEvent::Key {
                scancode,
                pressed: true,
                modifiers,
            });
            out.push(InputEvent::Key {
                scancode,
                pressed: false,
                modifiers,
            });
            return true;
        }
    }
    if let Some(ev) = raw_to_input(raw, bounds) {
        out.push(ev);
        true
    } else {
        false
    }
}

// ─────────────────────────────────────────────────────────────────
// 捕获器本体
// ─────────────────────────────────────────────────────────────────

/// macOS 输入捕获器：`CGEventTap`（Session + HeadInsert + ListenOnly，
/// 专用线程跑 CFRunLoop）→ `rc_input::InputCapture`。
///
/// ListenOnly 只听不改，绝不拦截 / 吞掉本机事件。构造见 [`CgCapture::new`]
/// 的权限说明；用法：
/// ```no_run
/// # fn demo() -> rc_types::Result<()> {
/// use rc_input::InputCapture;
/// let mut cap = rc_input_macos::CgCapture::new()
///     .map_err(|e| rc_types::Error::InvalidConfig(e.to_string()))?;
/// let events = cap.next_events(std::time::Duration::from_millis(4))?;
/// # let _ = events;
/// # Ok(())
/// # }
/// ```
pub struct CgCapture {
    /// tap 线程的事件接收端（有界通道的共享句柄：tap 回调满载时经它
    /// 丢最旧腾位，见 `ffi::tap` 的背压说明）。
    rx: Arc<Mutex<std::sync::mpsc::Receiver<RawCgEvent>>>,
    /// 线程控制块（Drop 置 stop；含通道满丢弃计数）。
    ctl: Arc<ffi::TapCtl>,
    /// 构造时采样的联合边界（归一化定义域）。
    bounds: ScreenBounds,
    /// 上一次观测到的 CapsLock `AlphaShift` 电平基线（用于去重与边沿脉冲归一化）。
    last_caps_lock: Option<bool>,
    /// 无法翻译被丢弃的事件数（表外键码等，诊断用）。
    dropped_unmapped: u64,
}

impl CgCapture {
    /// 生产构造：`AXIsProcessTrusted` 预检 → 屏幕联合边界 → 启动 tap 线程
    /// 并等待「创建 + 挂源 + enable」握手成功。
    ///
    /// 未授权立即返回 [`InputError::NotTrusted`]（附系统设置路径）；
    /// tap 创建失败（`CGEventTapCreate` NULL）返回
    /// [`InputError::TapCreateFailed`]——两种失败都不会带着假捕获器静默
    /// 空转。注意授权后必须**重启进程**才生效（macOS 限制）。
    pub fn new() -> Result<Self, InputError> {
        if !ffi::ax_is_process_trusted() {
            return Err(InputError::NotTrusted);
        }
        let bounds = ffi::screen_bounds();
        let last_caps_lock = Some(ffi::current_caps_lock_state());
        let (rx, ctl) = ffi::spawn_tap_thread()?;
        Ok(Self {
            rx,
            ctl,
            bounds,
            last_caps_lock,
            dropped_unmapped: 0,
        })
    }

    /// 测试组装（不碰系统）：直接注入接收端与控制块。
    #[cfg(test)]
    fn from_parts(
        rx: Arc<Mutex<std::sync::mpsc::Receiver<RawCgEvent>>>,
        ctl: Arc<ffi::TapCtl>,
        bounds: ScreenBounds,
    ) -> Self {
        Self {
            rx,
            ctl,
            bounds,
            last_caps_lock: Some(false),
            dropped_unmapped: 0,
        }
    }

    /// 当前归一化定义域（构造时采样的联合边界）。
    pub fn screen_bounds(&self) -> ScreenBounds {
        self.bounds
    }

    /// 因「表缺映射」被丢弃的事件累计数（诊断：键表覆盖缺口一目了然）。
    pub fn dropped_unmapped(&self) -> u64 {
        self.dropped_unmapped
    }

    /// 因**事件通道满**被丢弃的事件累计数（诊断：消费侧跟不上输入风暴
    /// 时的丢失量）。与 [`CgCapture::dropped_unmapped`] 是两个独立的
    /// 诊断面——前者是背压丢弃（tap 回调绝不能阻塞，只能丢），后者是
    /// 映射层丢弃（表外键码等）。
    pub fn dropped_channel_full(&self) -> u64 {
        self.ctl.dropped_channel_full()
    }

    /// 泵一批事件：阻塞最多 `timeout` 等第一条，其后无阻塞收干。
    ///
    /// 持接收端锁期间回调侧满载时只能降级丢当前事件（见 `send_drop_oldest`），
    /// 但锁只在无事件时被 `recv_timeout` 长持——那时通道是空的，不存在
    /// 满载丢弃；有事件时 `recv_timeout` 立即返回、收干后尽快放锁。
    fn drain(&mut self, timeout: Duration) -> std::result::Result<Vec<InputEvent>, InputError> {
        let mut out = Vec::new();
        // 持锁线程 panic 只会留下 poison：通道本身无不可恢复状态，
        // 取回内部 Receiver 继续用即可（丢锁即自愈，比 panic 传播更适合
        // 捕获这种长生命周期组件）。
        let rx = self
            .rx
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match rx.recv_timeout(timeout) {
            Ok(first) => {
                if !raw_to_inputs(&first, self.bounds, &mut self.last_caps_lock, &mut out) {
                    self.dropped_unmapped += 1;
                }
                while let Ok(raw) = rx.try_recv() {
                    if !raw_to_inputs(&raw, self.bounds, &mut self.last_caps_lock, &mut out) {
                        self.dropped_unmapped += 1;
                    }
                }
                Ok(out)
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Ok(out),
            // 通道断开 = tap 线程已退出。显式报错而不是返回空表——
            // 空表会被上层当成「无输入」，掩盖捕获器死亡。
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Err(InputError::TapStopped),
        }
    }
}

impl InputCapture for CgCapture {
    fn next_events(&mut self, timeout: Duration) -> Result<Vec<InputEvent>> {
        self.drain(timeout)
            .map_err(|e| Error::InvalidConfig(format!("macOS capture failed: {e}")))
    }
}

impl Drop for CgCapture {
    fn drop(&mut self) {
        // 置位后 tap 线程在一个 ≤100ms 分片内自退（见 ffi::tap 文档）。
        self.ctl
            .stop
            .store(true, std::sync::atomic::Ordering::Release);
    }
}

#[cfg(test)]
mod tests;
