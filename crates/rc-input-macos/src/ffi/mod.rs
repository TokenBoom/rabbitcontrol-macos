//! CGEvent 注入与捕获的 FFI 边界。
//!
//! 本 crate 的**全部 `unsafe` 都集中在这个模块**（含子模块 [`tap`]）：
//! - `AXIsProcessTrusted`（ApplicationServices）：注入/捕获前的辅助功能
//!   预检（T12 M2），core-graphics 0.24 不提供，这里自行声明；

//! - [`tap`]（捕获侧）：`CGEventTapEnable` / `CGEventSourceFlagsState`
//!   自行声明；CGEventTap 的创建、CFRunLoop 驱动走 core-graphics /
//!   core-foundation 的安全包装；
//! - `CGEvent` 的构造与投递走 core-graphics crate 的**安全**包装
//!   （`CGEvent::new_mouse_event` / `new_scroll_event` / `new_keyboard_event`
//!   / `post`），不产生裸指针操作。
//!
//! 对外只暴露安全类型 [`CgPoster`]（注入）与 [`TapCtl`] /
//! [`spawn_tap_thread`]（捕获），每个 `unsafe` 块都带 `// SAFETY:`。
//! 本模块的存在使 crate 其余部分可以 `deny(unsafe_code)`。

// 见模块文档：本模块是 crate 内唯一允许 unsafe 的地方。
#![allow(unsafe_code)]

pub(crate) mod caps_lock;
pub(crate) mod shortcut_tap;
pub(crate) mod tap;

pub use caps_lock::current_caps_lock_state;
pub use shortcut_tap::{normalize_shortcut_id, InterceptedShortcutEvent, SystemShortcutTap};
pub(crate) use tap::{spawn_tap_thread, TapCtl};

use std::time::{Duration, Instant};

pub(crate) use caps_lock::{CapsLockBackend, IokitCapsLockBackend};

use core_graphics::display::CGDisplay;
use core_graphics::event::{
    CGEvent, CGEventFlags, CGEventTapLocation, CGEventType, CGMouseButton, EventField,
    ScrollEventUnit,
};
use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
use core_graphics::geometry::{CGPoint, CGRect, CGSize};

use crate::error::InputError;
use crate::event::PointerButtonKind;
use crate::plan::{EventPoster, PlannedEvent, PlannedMouseKind, ScreenBounds};

mod raw {
    // AXUIElement.h：`Boolean AXIsProcessTrusted(void)`（10.4+）。
    // Boolean == unsigned char == u8。注意这个变体**没有 options 参数、
    // 绝不弹窗**，适合做只读预检。
    #[link(name = "ApplicationServices", kind = "framework")]
    extern "C" {
        pub(super) fn AXIsProcessTrusted() -> u8;
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        pub(super) fn CGEventSourceSetLocalEventsSuppressionInterval(
            source: *mut std::ffi::c_void,
            seconds: f64,
        );
        #[cfg(test)]
        pub(super) fn CGEventSourceGetLocalEventsSuppressionInterval(
            source: *const std::ffi::c_void,
        ) -> f64;
    }

    // CGEventSource.h 的 `CGEventSourceCounterForEventType` 曾在这里自行
    // 声明、供真机测试断言注入进入 HID 系统源。已删除：实测 CGEventPost
    // 合成事件只进 Session 态、不进 HID 态计数（偶尔通过纯属混入真实
    // 硬件移动）。现行断言面是 tap 见证 + Session 态光标位置快照
    //（见 injector.rs 的 `inject_moves_cursor` 文档），不再需要该 extern。
}

/// 权限预检：`AXIsProcessTrusted()`，无 options 变体、绝不弹窗。
pub(crate) fn ax_is_process_trusted() -> bool {
    // SAFETY: 无参纯查询；返回 Boolean(0/1)，只判断非零。
    unsafe { raw::AXIsProcessTrusted() != 0 }
}

/// 主显示器 `CGDisplayBounds`（全局坐标，点）。
///
/// 与 `rc-capture-macos` 默认采集 `display = 0`（`CGMainDisplayID`）的范围严格一致，
/// 避免多显示器环境下将单屏画面的归一化坐标误映射到全部显示器联合边界导致光标偏移。
pub(crate) fn main_display_bounds() -> ScreenBounds {
    display_rect_to_bounds(CGDisplay::main().bounds())
}

/// 所有在线显示器 `CGDisplayBounds` 的联合边界（全局坐标）。
///
/// 取不到在线列表（极端情况）时退回主显示器边界。
pub(crate) fn screen_bounds() -> ScreenBounds {
    let displays = CGDisplay::active_displays().unwrap_or_default();
    if displays.is_empty() {
        return display_rect_to_bounds(CGDisplay::main().bounds());
    }
    let mut union = CGDisplay::new(displays[0]).bounds();
    for &id in &displays[1..] {
        union = union_rect(union, CGDisplay::new(id).bounds());
    }
    display_rect_to_bounds(union)
}

fn display_rect_to_bounds(r: CGRect) -> ScreenBounds {
    ScreenBounds::new(r.origin.x, r.origin.y, r.size.width, r.size.height)
}

fn union_rect(a: CGRect, b: CGRect) -> CGRect {
    let x1 = a.origin.x.min(b.origin.x);
    let y1 = a.origin.y.min(b.origin.y);
    let x2 = (a.origin.x + a.size.width).max(b.origin.x + b.size.width);
    let y2 = (a.origin.y + a.size.height).max(b.origin.y + b.size.height);
    CGRect {
        origin: CGPoint { x: x1, y: y1 },
        size: CGSize {
            width: x2 - x1,
            height: y2 - y1,
        },
    }
}

/// 构造**行单位**滚轮 CGEvent：wheel1 = `dy`（垂直，向上为正），
/// wheel2 = `dx`（水平，向左为正），wheel_count=2（无第三轴）。
///
/// 单位必须是 [`ScrollEventUnit::LINE`]——与捕获侧 tap 读取的
/// `SCROLL_WHEEL_EVENT_DELTA_AXIS_1/2`（行单位）同量纲，macOS↔macOS
/// 回环数值对称；也是 `rc_input::InputEvent::MouseWheel` 的规范单位
/// （Windows 端 WHEEL_DELTA=120/格在 rc-input-win 除以 120 归一为行）。
/// 曾用 [`ScrollEventUnit::PIXEL`]：1..3 行的滚动被注成 1..3 **像素**
/// （系统按 ~10px/行换算后 tap 只能读到 0..1 行），回环严重不对称——
/// 离线测试 `line_scroll_event_roundtrips_tap_fields` 与
/// capture 侧的 `wheel_line_units_survive_capture_to_injection_chain`
/// 锁死不许回归。
pub(crate) fn new_line_scroll_event(
    source: CGEventSource,
    dx: i32,
    dy: i32,
) -> std::result::Result<CGEvent, ()> {
    CGEvent::new_scroll_event(source, ScrollEventUnit::LINE, 2, dy, dx, 0)
}

/// 构造**像素单位连续**滚轮 CGEvent：wheel1 = `dy`（垂直，向上为正），
/// wheel2 = `dx`（水平，向左为正），wheel_count=2，并置
/// `kCGScrollWheelEventIsContinuous = 1` 触发 macOS 原生平滑像素滚动。
pub(crate) fn new_pixel_scroll_event(
    source: CGEventSource,
    dy: i32,
    dx: i32,
) -> std::result::Result<CGEvent, ()> {
    let event = CGEvent::new_scroll_event(source, ScrollEventUnit::PIXEL, 2, dy, dx, 0)?;
    event.set_integer_value_field(EventField::SCROLL_WHEEL_EVENT_IS_CONTINUOUS, 1);
    Ok(event)
}

/// 双击/三击判定时间窗（微秒：500ms）与空间容差（逻辑点：4pt）。
const CLICK_CHAIN_TIMEOUT_US: u64 = 500_000;
const CLICK_CHAIN_RADIUS_PT: f64 = 4.0;

fn button_slot_index(button: PointerButtonKind) -> usize {
    match button {
        PointerButtonKind::Left => 0,
        PointerButtonKind::Right => 1,
        PointerButtonKind::Middle => 2,
        PointerButtonKind::X1 => 3,
        PointerButtonKind::X2 => 4,
    }
}

fn button_bit(button: PointerButtonKind) -> u8 {
    match button {
        PointerButtonKind::Left => 1,
        PointerButtonKind::Right => 2,
        PointerButtonKind::Middle => 4,
        PointerButtonKind::X1 => 8,
        PointerButtonKind::X2 => 16,
    }
}

const fn pointer_other_button_number(button: PointerButtonKind) -> Option<i64> {
    match button {
        PointerButtonKind::Left | PointerButtonKind::Right => None,
        PointerButtonKind::Middle => Some(2),
        PointerButtonKind::X1 => Some(3),
        PointerButtonKind::X2 => Some(4),
    }
}

/// 纯逻辑鼠标连击（单/双/三击）、拖拽事件号与按压追踪器。
#[derive(Debug, Default, Clone)]
pub(crate) struct ClickTracker {
    pressed_mask: u8,
    last_downs: [Option<(u64, f64, f64, i64)>; 5],
    next_event_number: i64,
    active_event_numbers: [i64; 5],
}

impl ClickTracker {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// 记录按键按下并返回 `CGEvent` 应写入的 `MOUSE_EVENT_CLICK_STATE`（1..=3）。
    pub(crate) fn on_down(&mut self, button: PointerButtonKind, t_us: u64, x: f64, y: f64) -> i64 {
        let idx = button_slot_index(button);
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
        self.pressed_mask |= button_bit(button);
        next_count
    }

    /// 记录按键抬起并清除对应按键的按下标志，返回对应按下的连击次数。
    pub(crate) fn on_up(&mut self, button: PointerButtonKind) -> i64 {
        self.pressed_mask &= !button_bit(button);
        let idx = button_slot_index(button);
        self.last_downs[idx].map(|(_, _, _, c)| c).unwrap_or(1)
    }

    /// 返回当前拖拽会话沿用的 `MOUSE_EVENT_CLICK_STATE`（支持双击后拖拽选词/缩放）。
    pub(crate) fn drag_click_state(&self, button: PointerButtonKind) -> i64 {
        let idx = button_slot_index(button);
        self.last_downs[idx].map(|(_, _, _, c)| c).unwrap_or(1)
    }

    /// 返回该按键当前/最近一次按压会话的 `MOUSE_EVENT_NUMBER`（贯通 Down → Dragged → Up）。
    pub(crate) fn event_number(&self, button: PointerButtonKind) -> i64 {
        self.active_event_numbers[button_slot_index(button)]
    }

    /// 若当前有任何鼠标键处于按下状态，按 Left > Right > Middle > X1 > X2 优先级返回用于选取 `MouseDragged` 的按键。
    pub(crate) fn drag_button(&self) -> Option<PointerButtonKind> {
        if (self.pressed_mask & 1) != 0 {
            Some(PointerButtonKind::Left)
        } else if (self.pressed_mask & 2) != 0 {
            Some(PointerButtonKind::Right)
        } else if (self.pressed_mask & 4) != 0 {
            Some(PointerButtonKind::Middle)
        } else if (self.pressed_mask & 8) != 0 {
            Some(PointerButtonKind::X1)
        } else if (self.pressed_mask & 16) != 0 {
            Some(PointerButtonKind::X2)
        } else {
            None
        }
    }

    /// 当前是否没有任何鼠标按键处于按住状态。
    pub(crate) fn is_empty(&self) -> bool {
        self.pressed_mask == 0
    }

    /// 按确定顺序返回当前所有仍处于按下状态的鼠标按键（用于断线/退出全量兜底抬起）。
    pub(crate) fn held_buttons(&self) -> Vec<PointerButtonKind> {
        let mut out = Vec::with_capacity(5);
        if (self.pressed_mask & 1) != 0 {
            out.push(PointerButtonKind::Left);
        }
        if (self.pressed_mask & 2) != 0 {
            out.push(PointerButtonKind::Right);
        }
        if (self.pressed_mask & 4) != 0 {
            out.push(PointerButtonKind::Middle);
        }
        if (self.pressed_mask & 8) != 0 {
            out.push(PointerButtonKind::X1);
        }
        if (self.pressed_mask & 16) != 0 {
            out.push(PointerButtonKind::X2);
        }
        out
    }
}

/// `IOKit/hidsystem/IOLLEvent.h` 中定义的左右修饰键设备相关掩码位。
///
/// `core-graphics` 0.24 的 [`CGEventFlags`] 仅声明了设备无关位（`Shift`/`Control`/
/// `Alternate`/`Command`）；合成 `FlagsChanged` 及组合键事件同时带上左右设备位，
/// 才能与真实键盘事件布局对齐（例如 LeftShift = `0x0002_0002`、LeftOption = `0x0008_0020`）。
const NX_DEVICELCTLKEYMASK: u64 = 0x0000_0001;
const NX_DEVICELSHIFTKEYMASK: u64 = 0x0000_0002;
const NX_DEVICERSHIFTKEYMASK: u64 = 0x0000_0004;
const NX_DEVICELCMDKEYMASK: u64 = 0x0000_0008;
const NX_DEVICERCMDKEYMASK: u64 = 0x0000_0010;
const NX_DEVICELALTKEYMASK: u64 = 0x0000_0020;
const NX_DEVICERALTKEYMASK: u64 = 0x0000_0040;
const NX_DEVICERCTLKEYMASK: u64 = 0x0000_2000;

/// 受 [`ModifierTracker`] 管理的全部瞬时修饰键标志位（4 个设备无关位 + 8 个左右设备位）。
///
/// 保持仅包含 8 个瞬时修饰键（不含 `AlphaShift`），便于校验瞬时修饰键归零语义。
const TRACKED_MODIFIER_MASK: u64 = CGEventFlags::CGEventFlagShift.bits()
    | CGEventFlags::CGEventFlagControl.bits()
    | CGEventFlags::CGEventFlagAlternate.bits()
    | CGEventFlags::CGEventFlagCommand.bits()
    | NX_DEVICELCTLKEYMASK
    | NX_DEVICELSHIFTKEYMASK
    | NX_DEVICERSHIFTKEYMASK
    | NX_DEVICELCMDKEYMASK
    | NX_DEVICERCMDKEYMASK
    | NX_DEVICELALTKEYMASK
    | NX_DEVICERALTKEYMASK
    | NX_DEVICERCTLKEYMASK;

/// `apply_modifier_flags` 统一接管的全部标志位（8 个瞬时修饰键 + `AlphaShift`），
/// 保留 `NumericPad` / `SecondaryFn` 等非追踪键位。
const MANAGED_FLAGS_MASK: u64 = TRACKED_MODIFIER_MASK | CGEventFlags::CGEventFlagAlphaShift.bits();

/// macOS `kVK_CapsLock` 虚拟键码。
const KVK_CAPS_LOCK: u16 = 0x39;

/// IOKit 写入 CapsLock 后避开内核→WindowServer 1–5ms 异步同步滞后的稳定窗口。
const CAPS_LOCK_SETTLE_WINDOW: Duration = Duration::from_millis(50);

#[derive(Debug, Clone, Copy)]
struct ModifierSpec {
    keycode: u16,
    slot_bit: u8,
    generic_flag: u64,
    device_flag: u64,
}

const MODIFIER_SPECS: [ModifierSpec; 8] = [
    ModifierSpec {
        keycode: 0x38, // 56: kVK_Shift (LeftShift)
        slot_bit: 1 << 0,
        generic_flag: CGEventFlags::CGEventFlagShift.bits(),
        device_flag: NX_DEVICELSHIFTKEYMASK,
    },
    ModifierSpec {
        keycode: 0x3C, // 60: kVK_RightShift
        slot_bit: 1 << 1,
        generic_flag: CGEventFlags::CGEventFlagShift.bits(),
        device_flag: NX_DEVICERSHIFTKEYMASK,
    },
    ModifierSpec {
        keycode: 0x3B, // 59: kVK_Control (LeftControl)
        slot_bit: 1 << 2,
        generic_flag: CGEventFlags::CGEventFlagControl.bits(),
        device_flag: NX_DEVICELCTLKEYMASK,
    },
    ModifierSpec {
        keycode: 0x3E, // 62: kVK_RightControl
        slot_bit: 1 << 3,
        generic_flag: CGEventFlags::CGEventFlagControl.bits(),
        device_flag: NX_DEVICERCTLKEYMASK,
    },
    ModifierSpec {
        keycode: 0x3A, // 58: kVK_Option (LeftOption)
        slot_bit: 1 << 4,
        generic_flag: CGEventFlags::CGEventFlagAlternate.bits(),
        device_flag: NX_DEVICELALTKEYMASK,
    },
    ModifierSpec {
        keycode: 0x3D, // 61: kVK_RightOption
        slot_bit: 1 << 5,
        generic_flag: CGEventFlags::CGEventFlagAlternate.bits(),
        device_flag: NX_DEVICERALTKEYMASK,
    },
    ModifierSpec {
        keycode: 0x37, // 55: kVK_Command (LeftCommand)
        slot_bit: 1 << 6,
        generic_flag: CGEventFlags::CGEventFlagCommand.bits(),
        device_flag: NX_DEVICELCMDKEYMASK,
    },
    ModifierSpec {
        keycode: 0x36, // 54: kVK_RightCommand
        slot_bit: 1 << 7,
        generic_flag: CGEventFlags::CGEventFlagCommand.bits(),
        device_flag: NX_DEVICERCMDKEYMASK,
    },
];

/// 合成修饰键状态追踪器（支持左右 Shift / Ctrl / Option / Command 独立跟踪）。
///
/// 按键槽位而非扁平掩码记录，避免「同时按住左右 Shift 时松开一侧误清通用 `Shift` 位」；
/// 每次查询 [`Self::cg_flags`] 均从当前按住槽位重新汇总设备无关位与左右设备位。
#[derive(Debug, Default, Clone)]
pub(crate) struct ModifierTracker {
    held_slots: u8,
}

impl ModifierTracker {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    fn spec_for_keycode(keycode: u16) -> Option<&'static ModifierSpec> {
        MODIFIER_SPECS.iter().find(|spec| spec.keycode == keycode)
    }

    /// 更新修饰键按下状态；若 `keycode` 为 8 个受管修饰键之一则返回更新后的 `CGEventFlags` 掩码。
    pub(crate) fn update(&mut self, keycode: u16, pressed: bool) -> Option<u64> {
        let spec = Self::spec_for_keycode(keycode)?;
        if pressed {
            self.held_slots |= spec.slot_bit;
        } else {
            self.held_slots &= !spec.slot_bit;
        }
        Some(self.cg_flags())
    }

    /// 当前按住的修饰键对应的 `CGEventFlags` 位掩码（含设备无关位与左右设备位）。
    pub(crate) fn cg_flags(&self) -> u64 {
        let mut flags = 0u64;
        for spec in &MODIFIER_SPECS {
            if (self.held_slots & spec.slot_bit) != 0 {
                flags |= spec.generic_flag | spec.device_flag;
            }
        }
        flags
    }

    /// 是否没有任何修饰键处于按住状态。
    pub(crate) fn is_empty(&self) -> bool {
        self.held_slots == 0
    }

    /// 逐个释放仍处于按住状态的修饰键，返回 `(要释放的 keycode, 释放后的残余 flags)`。
    pub(crate) fn pop_held(&mut self) -> Option<(u16, u64)> {
        let spec = MODIFIER_SPECS
            .iter()
            .find(|spec| (self.held_slots & spec.slot_bit) != 0)?;
        self.held_slots &= !spec.slot_bit;
        Some((spec.keycode, self.cg_flags()))
    }
}

/// 将 `tracked_flags` 与 `caps_lock_on` (`AlphaShift`) 写入 `CGEvent`，
/// 同时保留 `NumericPad` / `SecondaryFn` 等非追踪位。
fn apply_modifier_flags(event: &CGEvent, tracked_flags: u64, caps_lock_on: bool) {
    let preserved = event.get_flags().bits() & !MANAGED_FLAGS_MASK;
    let alpha = if caps_lock_on {
        CGEventFlags::CGEventFlagAlphaShift.bits()
    } else {
        0
    };
    event.set_flags(CGEventFlags::from_bits_retain(
        preserved | tracked_flags | alpha,
    ));
}

fn new_flags_changed_event(
    source: CGEventSource,
    keycode: u16,
    pressed: bool,
    tracked_flags: u64,
    caps_lock_on: bool,
) -> Result<CGEvent, InputError> {
    let event = CGEvent::new_keyboard_event(source, keycode, pressed)
        .map_err(|_| InputError::EventCreateFailed("keyboard"))?;
    event.set_type(CGEventType::FlagsChanged);
    apply_modifier_flags(&event, tracked_flags, caps_lock_on);
    Ok(event)
}

/// 被控端 `CgPoster` 最多同时追踪的普通按键数上限（防止异常注入无界增长）。
const MAX_HELD_KEYS: usize = 32;

/// [`EventPoster`] 的 CGEvent 生产实现：持有私有事件源，把 [`PlannedEvent`]
/// 构造成 `CGEvent` 并 `CGEventPost` 到 HID 层事件 tap。
///
/// **前置**：`CGEventPost` 需要辅助功能授权（`AXIsProcessTrusted`），
/// 由上层 [`Injector`](crate::injector::Injector) 预检；未授权时系统静默
/// 丢弃事件（不报错）。
pub struct CgPoster {
    source: CGEventSource,
    clicks: ClickTracker,
    modifiers: ModifierTracker,
    /// 当前由远端按下、尚未抬起的非修饰普通键（排除 `CapsLock`），用于断线/Detached/Drop 兜底释放。
    held_keys: Vec<u16>,
    caps_lock_backend: Box<dyn CapsLockBackend>,
    caps_lock_on: bool,
    caps_lock_last_set_at: Option<Instant>,
    force_alpha_shift_off: bool,
    origin: Instant,
    /// 最近一次鼠标事件的逻辑坐标（供断线释放按住鼠标键时定位抬起坐标）。
    last_mouse_pos: Option<(f64, f64)>,
    /// 最近一次鼠标事件的整点量化坐标（用于计算 `MOUSE_EVENT_DELTA_X/Y`，避免亚像素慢速拖拽连续四舍五入归零）。
    last_delta_pos: Option<(i64, i64)>,
}

// SAFETY: core-graphics 0.24 未给 CGEventSource 标 Send，但这里跨线程移动
// 是安全的：CGEventSource 是 Core Foundation 引用计数对象，CFRetain /
// CFRelease 线程安全；Quartz Event Services 的 CGEvent 构造与 CGEventPost
// 按苹果线程安全摘要可从任意线程调用。使用方（Injector / InputBridge）
// 只以 `&mut self` 串行访问，不共享引用（Send 足矣，不需要 Sync）。
// T10 的 `rc_input::InputInjector` trait 以 `Send` 为超特征，没有它生产
// 桥接（`InputBridge<CgPoster>`）无法满足契约。
unsafe impl Send for CgPoster {}

impl CgPoster {
    /// 创建事件源。使用 `Private` 状态表：
    ///
    /// - 遵循 Apple `CGEventSource.h` 对远控程序的建议，维护独立于物理硬件的状态表，
    ///   绝不污染或锁死 `HIDSystemState`（避免 `CGEventSourceFlagsState(HIDSystemState)`
    ///   残余左 Shift 粘连）；
    /// - 不继承宿主 `HIDSystemState` / `CombinedSessionState` 可能残留的修饰位；
    /// - 将 `local_events_suppression_interval` 置为 `0.0`，消除 macOS 默认 250ms 合成事件抑制卡顿；
    /// - 投递目标仍为 `CGEventTapLocation::HID`，HID / Session `CGEventTap` 与应用窗口均可见。
    pub fn new() -> Result<Self, InputError> {
        Self::with_caps_lock_backend_inner(Box::new(IokitCapsLockBackend::new()), false)
    }

    /// 供锁屏密码解锁使用：尽力关闭硬件 CapsLock 并强制所有 `Private` 事件 `AlphaShift = 0`，
    /// 防止宿主机锁屏前亮着大写灯导致 ASCII 密码大小写反转。
    pub(crate) fn new_with_forced_caps_lock_off() -> Result<Self, InputError> {
        let mut backend = IokitCapsLockBackend::new();
        let _ = backend.set_caps_lock(false);
        Self::with_caps_lock_backend_inner(Box::new(backend), true)
    }

    #[cfg(test)]
    pub(crate) fn with_caps_lock_backend(
        backend: Box<dyn CapsLockBackend>,
    ) -> Result<Self, InputError> {
        Self::with_caps_lock_backend_inner(backend, false)
    }

    fn with_caps_lock_backend_inner(
        caps_lock_backend: Box<dyn CapsLockBackend>,
        force_alpha_shift_off: bool,
    ) -> Result<Self, InputError> {
        use foreign_types::ForeignType;
        let source = CGEventSource::new(CGEventSourceStateID::Private)
            .map_err(|_| InputError::SourceCreateFailed)?;
        // SAFETY: `source` 为刚创建的合法 `CGEventSourceRef`，`0.0` 为合法的秒级抑制间隔。
        unsafe {
            raw::CGEventSourceSetLocalEventsSuppressionInterval(source.as_ptr().cast(), 0.0);
        }
        let caps_lock_on = if force_alpha_shift_off {
            false
        } else {
            caps_lock_backend.get_caps_lock().unwrap_or(false)
        };
        Ok(Self {
            source,
            clicks: ClickTracker::new(),
            modifiers: ModifierTracker::new(),
            held_keys: Vec::new(),
            caps_lock_backend,
            caps_lock_on,
            caps_lock_last_set_at: force_alpha_shift_off.then(Instant::now),
            force_alpha_shift_off,
            origin: Instant::now(),
            last_mouse_pos: None,
            last_delta_pos: None,
        })
    }

    fn refresh_caps_lock_if_settled(&mut self) -> bool {
        if self.force_alpha_shift_off {
            return false;
        }
        if self
            .caps_lock_last_set_at
            .is_none_or(|t| t.elapsed() >= CAPS_LOCK_SETTLE_WINDOW)
        {
            if let Some(live) = self.caps_lock_backend.get_caps_lock() {
                self.caps_lock_on = live;
            }
        }
        self.caps_lock_on
    }

    /// 幂等对齐或查询 CapsLock 状态（供 `EventPoster::sync_caps_lock` 与测试使用）。
    pub(crate) fn sync_caps_lock_state(
        &mut self,
        desired: Option<bool>,
    ) -> Result<bool, InputError> {
        if self.force_alpha_shift_off {
            return Ok(false);
        }
        let current = self.refresh_caps_lock_if_settled();
        match desired {
            None => Ok(current),
            Some(target) => {
                if target != current {
                    self.caps_lock_backend.set_caps_lock(target)?;
                }
                self.caps_lock_on = target;
                self.caps_lock_last_set_at = Some(Instant::now());
                Ok(target)
            }
        }
    }

    #[inline]
    fn elapsed_us(&self) -> u64 {
        u64::try_from(self.origin.elapsed().as_micros()).unwrap_or(u64::MAX)
    }

    /// 根据 [`PlannedEvent`] 构造待投递的 `CGEvent` 并同步合成修饰键与 `AlphaShift` 掩码（不执行 `post`）。
    ///
    /// - `CapsLock (0x39)` `pressed == false`：幂等忽略，返回 `Ok(None)`；
    /// - `CapsLock (0x39)` `pressed == true`：通过 IOKit 翻转硬件态并立即更新 `caps_lock_on`，
    ///   IOKit 成功时返回 `Ok(None)`（内核已系统级广播），受限失败时降级返回 `FlagsChanged(0x39)`。
    pub(crate) fn build_cg_event(
        &mut self,
        planned: &PlannedEvent,
    ) -> Result<Option<CGEvent>, InputError> {
        match planned {
            PlannedEvent::Mouse { kind, button, x, y } => {
                self.last_mouse_pos = Some((*x, *y));
                let qx = x.round() as i64;
                let qy = y.round() as i64;
                let (delta_x, delta_y) = match self.last_delta_pos {
                    Some((px, py)) => (qx.saturating_sub(px), qy.saturating_sub(py)),
                    None => (0, 0),
                };
                self.last_delta_pos = Some((qx, qy));
                let (
                    event_type,
                    cg_button,
                    other_btn_num,
                    click_state,
                    event_number,
                    is_move_or_drag,
                ) = match (kind, button) {
                    (PlannedMouseKind::Moved, _) => match self.clicks.drag_button() {
                        Some(PointerButtonKind::Left) => (
                            CGEventType::LeftMouseDragged,
                            CGMouseButton::Left,
                            None,
                            self.clicks.drag_click_state(PointerButtonKind::Left),
                            Some(self.clicks.event_number(PointerButtonKind::Left)),
                            true,
                        ),
                        Some(PointerButtonKind::Right) => (
                            CGEventType::RightMouseDragged,
                            CGMouseButton::Right,
                            None,
                            self.clicks.drag_click_state(PointerButtonKind::Right),
                            Some(self.clicks.event_number(PointerButtonKind::Right)),
                            true,
                        ),
                        Some(
                            other @ (PointerButtonKind::Middle
                            | PointerButtonKind::X1
                            | PointerButtonKind::X2),
                        ) => (
                            CGEventType::OtherMouseDragged,
                            CGMouseButton::Center,
                            pointer_other_button_number(other),
                            self.clicks.drag_click_state(other),
                            Some(self.clicks.event_number(other)),
                            true,
                        ),
                        None => (
                            CGEventType::MouseMoved,
                            CGMouseButton::Left,
                            None,
                            1,
                            None,
                            true,
                        ),
                    },
                    (PlannedMouseKind::Down, PointerButtonKind::Left) => {
                        let t_us = self.elapsed_us();
                        let c = self.clicks.on_down(PointerButtonKind::Left, t_us, *x, *y);
                        (
                            CGEventType::LeftMouseDown,
                            CGMouseButton::Left,
                            None,
                            c,
                            Some(self.clicks.event_number(PointerButtonKind::Left)),
                            false,
                        )
                    }
                    (PlannedMouseKind::Up, PointerButtonKind::Left) => {
                        let c = self.clicks.on_up(PointerButtonKind::Left);
                        (
                            CGEventType::LeftMouseUp,
                            CGMouseButton::Left,
                            None,
                            c,
                            Some(self.clicks.event_number(PointerButtonKind::Left)),
                            false,
                        )
                    }
                    (PlannedMouseKind::Down, PointerButtonKind::Right) => {
                        let t_us = self.elapsed_us();
                        let c = self.clicks.on_down(PointerButtonKind::Right, t_us, *x, *y);
                        (
                            CGEventType::RightMouseDown,
                            CGMouseButton::Right,
                            None,
                            c,
                            Some(self.clicks.event_number(PointerButtonKind::Right)),
                            false,
                        )
                    }
                    (PlannedMouseKind::Up, PointerButtonKind::Right) => {
                        let c = self.clicks.on_up(PointerButtonKind::Right);
                        (
                            CGEventType::RightMouseUp,
                            CGMouseButton::Right,
                            None,
                            c,
                            Some(self.clicks.event_number(PointerButtonKind::Right)),
                            false,
                        )
                    }
                    (
                        PlannedMouseKind::Down,
                        other @ (PointerButtonKind::Middle
                        | PointerButtonKind::X1
                        | PointerButtonKind::X2),
                    ) => {
                        let t_us = self.elapsed_us();
                        let c = self.clicks.on_down(*other, t_us, *x, *y);
                        (
                            CGEventType::OtherMouseDown,
                            CGMouseButton::Center,
                            pointer_other_button_number(*other),
                            c,
                            Some(self.clicks.event_number(*other)),
                            false,
                        )
                    }
                    (
                        PlannedMouseKind::Up,
                        other @ (PointerButtonKind::Middle
                        | PointerButtonKind::X1
                        | PointerButtonKind::X2),
                    ) => {
                        let c = self.clicks.on_up(*other);
                        (
                            CGEventType::OtherMouseUp,
                            CGMouseButton::Center,
                            pointer_other_button_number(*other),
                            c,
                            Some(self.clicks.event_number(*other)),
                            false,
                        )
                    }
                };
                let event = CGEvent::new_mouse_event(
                    self.source.clone(),
                    event_type,
                    CGPoint { x: *x, y: *y },
                    cg_button,
                )
                .map_err(|_| InputError::EventCreateFailed("mouse"))?;
                if let Some(btn_num) = other_btn_num {
                    event.set_integer_value_field(EventField::MOUSE_EVENT_BUTTON_NUMBER, btn_num);
                }
                event.set_integer_value_field(EventField::MOUSE_EVENT_CLICK_STATE, click_state);
                if let Some(ev_num) = event_number {
                    event.set_integer_value_field(EventField::MOUSE_EVENT_NUMBER, ev_num);
                }
                if is_move_or_drag {
                    event.set_integer_value_field(EventField::MOUSE_EVENT_DELTA_X, delta_x);
                    event.set_integer_value_field(EventField::MOUSE_EVENT_DELTA_Y, delta_y);
                }
                let caps_on = self.refresh_caps_lock_if_settled();
                apply_modifier_flags(&event, self.modifiers.cg_flags(), caps_on);
                Ok(Some(event))
            }
            PlannedEvent::Scroll { dx, dy } => {
                let event = new_line_scroll_event(self.source.clone(), *dx, *dy)
                    .map_err(|_| InputError::EventCreateFailed("scroll"))?;
                let caps_on = self.refresh_caps_lock_if_settled();
                apply_modifier_flags(&event, self.modifiers.cg_flags(), caps_on);
                Ok(Some(event))
            }
            PlannedEvent::PixelScroll { dx, dy } => {
                let event =
                    new_pixel_scroll_event(self.source.clone(), i32::from(*dy), i32::from(*dx))
                        .map_err(|_| InputError::EventCreateFailed("pixel_scroll"))?;
                let caps_on = self.refresh_caps_lock_if_settled();
                apply_modifier_flags(&event, self.modifiers.cg_flags(), caps_on);
                Ok(Some(event))
            }
            PlannedEvent::Key { keycode, pressed } => {
                if *keycode == KVK_CAPS_LOCK {
                    if !*pressed || self.force_alpha_shift_off {
                        return Ok(None);
                    }
                    let current = self.refresh_caps_lock_if_settled();
                    let next = !current;
                    self.caps_lock_on = next;
                    self.caps_lock_last_set_at = Some(Instant::now());
                    return match self.caps_lock_backend.set_caps_lock(next) {
                        Ok(()) => Ok(None),
                        Err(_) => {
                            let ev = new_flags_changed_event(
                                self.source.clone(),
                                KVK_CAPS_LOCK,
                                next,
                                self.modifiers.cg_flags(),
                                next,
                            )?;
                            Ok(Some(ev))
                        }
                    };
                }
                let caps_on = self.refresh_caps_lock_if_settled();
                if let Some(tracked_flags) = self.modifiers.update(*keycode, *pressed) {
                    new_flags_changed_event(
                        self.source.clone(),
                        *keycode,
                        *pressed,
                        tracked_flags,
                        caps_on,
                    )
                    .map(Some)
                } else {
                    if *pressed {
                        if !self.held_keys.contains(keycode) && self.held_keys.len() < MAX_HELD_KEYS
                        {
                            self.held_keys.push(*keycode);
                        }
                    } else {
                        self.held_keys.retain(|&k| k != *keycode);
                    }
                    let event =
                        CGEvent::new_keyboard_event(self.source.clone(), *keycode, *pressed)
                            .map_err(|_| InputError::EventCreateFailed("keyboard"))?;
                    apply_modifier_flags(&event, self.modifiers.cg_flags(), caps_on);
                    Ok(Some(event))
                }
            }
        }
    }

    /// 排空仍处于按住状态的鼠标按键、普通按键与瞬时修饰键（顺序：鼠标键 → 普通键逆序 → 修饰键），
    /// 绝不重置 `CapsLock`；重复调用幂等返回空列表。
    pub(crate) fn drain_drop_release_events(&mut self) -> Result<Vec<CGEvent>, InputError> {
        let caps_on = self.caps_lock_on;
        let mut events = Vec::new();
        let held_buttons = self.clicks.held_buttons();
        if !held_buttons.is_empty() {
            let (x, y) = self
                .last_mouse_pos
                .or_else(|| self.current_cursor_position())
                .unwrap_or((0.0, 0.0));
            for button in held_buttons {
                if let Some(ev) = self.build_cg_event(&PlannedEvent::Mouse {
                    kind: PlannedMouseKind::Up,
                    button,
                    x,
                    y,
                })? {
                    events.push(ev);
                }
            }
        }
        let held_keys = std::mem::take(&mut self.held_keys);
        let mod_flags = self.modifiers.cg_flags();
        for keycode in held_keys.into_iter().rev() {
            let event = CGEvent::new_keyboard_event(self.source.clone(), keycode, false)
                .map_err(|_| InputError::EventCreateFailed("keyboard_release"))?;
            apply_modifier_flags(&event, mod_flags, caps_on);
            events.push(event);
        }
        while let Some((keycode, remaining_flags)) = self.modifiers.pop_held() {
            events.push(new_flags_changed_event(
                self.source.clone(),
                keycode,
                false,
                remaining_flags,
                caps_on,
            )?);
        }
        Ok(events)
    }

    fn has_any_held_inputs(&self) -> bool {
        !self.clicks.is_empty() || !self.held_keys.is_empty() || !self.modifiers.is_empty()
    }
}

impl Drop for CgPoster {
    fn drop(&mut self) {
        if !self.has_any_held_inputs() {
            return;
        }
        if let Ok(events) = self.drain_drop_release_events() {
            for event in events {
                event.post(CGEventTapLocation::HID);
            }
        }
    }
}

impl EventPoster for CgPoster {
    fn post(&mut self, planned: &PlannedEvent) -> Result<(), InputError> {
        if let Some(event) = self.build_cg_event(planned)? {
            event.post(CGEventTapLocation::HID);
        }
        Ok(())
    }

    fn sync_caps_lock(&mut self, enabled: Option<bool>) -> Result<Option<bool>, InputError> {
        self.sync_caps_lock_state(enabled).map(Some)
    }

    fn release_all_held(&mut self) -> Result<(), InputError> {
        if !self.has_any_held_inputs() {
            return Ok(());
        }
        let events = self.drain_drop_release_events()?;
        for event in events {
            event.post(CGEventTapLocation::HID);
        }
        Ok(())
    }

    fn post_unicode_utf16_chunk(&mut self, utf16_chunk: &[u16]) -> Result<(), InputError> {
        if utf16_chunk.is_empty() {
            return Ok(());
        }
        let down = CGEvent::new_keyboard_event(self.source.clone(), 0, true)
            .map_err(|_| InputError::EventCreateFailed("unicode_key_down"))?;
        let up = CGEvent::new_keyboard_event(self.source.clone(), 0, false)
            .map_err(|_| InputError::EventCreateFailed("unicode_key_up"))?;
        down.set_flags(CGEventFlags::empty());
        up.set_flags(CGEventFlags::empty());
        down.set_string_from_utf16_unchecked(utf16_chunk);
        up.set_string_from_utf16_unchecked(utf16_chunk);
        down.post(CGEventTapLocation::HID);
        up.post(CGEventTapLocation::HID);
        Ok(())
    }

    fn current_cursor_position(&self) -> Option<(f64, f64)> {
        // 必须使用 CombinedSessionState（而非本机的 Private 事件源）读取真实系统光标位置。
        let src = CGEventSource::new(CGEventSourceStateID::CombinedSessionState).ok()?;
        let ev = CGEvent::new(src).ok()?;
        let p = ev.location();
        (p.x.is_finite() && p.y.is_finite()).then_some((p.x, p.y))
    }
}

#[cfg(test)]
mod tests;
