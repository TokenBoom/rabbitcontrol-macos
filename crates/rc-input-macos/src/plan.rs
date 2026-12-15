//! 事件 → CGEvent 的中间表示与纯函数翻译层。
//!
//! [`plan`] 把 [`InputEvent`] 翻译成 [`PlannedEvent`]（“要构造哪种 CGEvent”
//! 的平台中立描述），并在此完成两件防脏数据的事：
//! 1. **坐标钳制**：指针坐标钳制进 [`ScreenBounds`]（全部在线显示器的
//!    联合边界），远控端发来的越界坐标不会被原样透传；
//! 2. **滚动取整**：行单位滚动量四舍五入为 `i32`（CG 的滚轮 API 只吃
//!    整数），`NaN` / 无穷归零。
//!
//! 投递动作抽象为 [`EventPoster`]：生产实现是 CGEvent
//! （[`CgPoster`](crate::ffi::CgPoster)，仅 macOS），单元测试注入假实现，
//! **无需辅助功能授权**即可验证到投递边界的全链路。

use crate::error::InputError;
use crate::event::{InputEvent, PointerButtonKind};
use crate::keymap::virtual_keycode;

/// 全局显示坐标的边界矩形。原点 = 主显示器左上角，y 向下，单位是**点**。
///
/// 多显示器时取所有在线显示器 `CGDisplayBounds` 的联合——左侧副屏在
/// 负象限（如 x ∈ [-1920, 0)），所以原点允许为负。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScreenBounds {
    /// 左边界 x。
    pub x: f64,
    /// 上边界 y。
    pub y: f64,
    /// 宽（点）。
    pub width: f64,
    /// 高（点）。
    pub height: f64,
}

impl ScreenBounds {
    /// 构造。
    pub const fn new(x: f64, y: f64, width: f64, height: f64) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    /// 把坐标 `(x, y)` 钳制进边界（闭区间 `[x, x+width]`）。
    ///
    /// `NaN` 归到左上角：`f64::max/min` 遇 `NaN` 取另一侧（边界值），
    /// 远控端发来 `NaN` 时指针停在确定位置而不是未定义行为。
    pub fn clamp(&self, x: f64, y: f64) -> (f64, f64) {
        let (min_x, max_x) = (self.x, self.x + self.width);
        let (min_y, max_y) = (self.y, self.y + self.height);
        (x.max(min_x).min(max_x), y.max(min_y).min(max_y))
    }
}

/// 鼠标事件的按下状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlannedMouseKind {
    /// 纯移动。
    Moved,
    /// 按下。
    Down,
    /// 抬起。
    Up,
}

/// 计划注入的 CGEvent（平台中立中间表示）。
///
/// 只描述“构造哪种事件 + 参数”，不触碰 CGEvent 本体——翻译逻辑因此可以
/// 在无授权、非 macOS 的环境单测。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PlannedEvent {
    /// 鼠标事件（移动 / 按下 / 抬起，坐标已钳制）。
    Mouse {
        /// 移动、按下还是抬起。
        kind: PlannedMouseKind,
        /// 按键。移动事件中此字段无意义（CG API 强制要求给一个），
        /// 固定填 `Left`。
        button: PointerButtonKind,
        /// 全局坐标 x（已钳制）。
        x: f64,
        /// 全局坐标 y（已钳制）。
        y: f64,
    },
    /// 滚轮（行单位，已取整）。
    Scroll {
        /// 水平滚动量（行，向左为正）。
        dx: i32,
        /// 垂直滚动量（行，向上为正）。
        dy: i32,
    },
    /// 像素级连续滚轮（`CGScrollEventUnit::PIXEL` + `IsContinuous = 1`）。
    PixelScroll {
        /// 水平滚动量（像素，向左为正）。
        dx: i16,
        /// 垂直滚动量（像素，向上为正）。
        dy: i16,
    },
    /// 键盘事件（虚拟键码，来自 [`virtual_keycode`]）。
    Key {
        /// macOS 虚拟键码。
        keycode: u16,
        /// `true` = 按下。
        pressed: bool,
    },
}

/// 单次 `CGEventKeyboardSetUnicodeString` 注入的最大 UTF-16 code units 数量（macOS 稳定上限）。
///
/// 参考 OpenUU (`InputInjector.swift`, MIT, Copyright (c) 2026 onekb)，并在实现中严格保证
/// 按完整 Unicode 标量边界切分，绝不将 4 字节 Emoji 的 UTF-16 surrogate pair 劈裂到两个事件。
pub const MAX_CG_UNICODE_UTF16_UNITS: usize = 16;

/// 将 UTF-8 字符串按最多 `max_units` 个 UTF-16 code units 切分为多段。
///
/// 严格在完整 Unicode 标量值（`char`）边界处切分：即使第 `max_units` 个槽位仅剩 1 个
/// code unit 而下一个字符是占 2 个 code units 的补充平面字符（如 4 字节 Emoji 的
/// high/low surrogate pair），也会把该完整代理对推入下一片，绝不产生孤立代理码元。
///
/// 若 `max_units < 2`，自动提升为 `2` 以保证任意合法 Unicode 标量都能完整容纳。
pub fn split_utf16_chunks(text: &str, max_units: usize) -> Vec<Vec<u16>> {
    if text.is_empty() {
        return Vec::new();
    }
    let limit = max_units.max(2);
    let mut chunks = Vec::new();
    let mut current = Vec::with_capacity(limit);
    let mut buf = [0u16; 2];

    for ch in text.chars() {
        let encoded = ch.encode_utf16(&mut buf);
        if !current.is_empty() && current.len() + encoded.len() > limit {
            chunks.push(current);
            current = Vec::with_capacity(limit);
        }
        current.extend_from_slice(encoded);
    }

    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

/// 把 [`PlannedEvent`] 真正投递进系统的注入缝。
///
/// 生产实现 [`CgPoster`](crate::ffi::CgPoster) 构造 `CGEvent` 并
/// `CGEventPost`（需要辅助功能授权）；测试用假实现记录事件即可，
/// 整个翻译与注入器逻辑都不碰系统。
pub trait EventPoster {
    /// 投递一条计划事件。
    fn post(&mut self, planned: &PlannedEvent) -> Result<(), InputError>;

    /// 投递一段已按有效 Unicode 码点边界切分好的 UTF-16 分片（长度 `<= 16`）。
    ///
    /// 生产实现构造 `virtualKey = 0` 的 keyDown + keyUp 并通过
    /// `CGEventKeyboardSetUnicodeString` 注入；默认空实现供离线键鼠测试假投递器沿用。
    fn post_unicode_utf16_chunk(&mut self, _utf16_chunk: &[u16]) -> Result<(), InputError> {
        Ok(())
    }

    /// 可选查询系统当前真实光标全局坐标（逻辑点）；无先导鼠标移动时供 [`InputBridge`](crate::bridge::InputBridge)
    /// 避免将点击错误落到屏幕中心。默认返回 `None`（供离线测试假投递器沿用确定性回退）。
    fn current_cursor_position(&self) -> Option<(f64, f64)> {
        None
    }

    /// 可选幂等对齐或查询 CapsLock 状态（`Some(desired)` 对齐，`None` 仅查询）。
    /// 默认返回 `Ok(None)`，保持既有离线假投递器零改动兼容。
    fn sync_caps_lock(&mut self, _enabled: Option<bool>) -> Result<Option<bool>, InputError> {
        Ok(None)
    }

    /// 可选释放本投递器当前保持按下的全部鼠标键、普通键与瞬时修饰键（绝不重置 `CapsLock`）。
    ///
    /// 默认空实现供离线假投递器沿用。
    fn release_all_held(&mut self) -> Result<(), InputError> {
        Ok(())
    }
}

/// 翻译一条输入事件（纯函数）。
///
/// 返回的 [`PlannedEvent`] 已完成坐标钳制与滚动取整；
/// 键映射失败（未来扩展位）返回 [`InputError::UnsupportedKey`]。
pub fn plan(event: &InputEvent, screen: ScreenBounds) -> Result<PlannedEvent, InputError> {
    match event {
        InputEvent::PointerMove { x, y } => {
            let (x, y) = screen.clamp(*x, *y);
            Ok(PlannedEvent::Mouse {
                kind: PlannedMouseKind::Moved,
                button: PointerButtonKind::Left,
                x,
                y,
            })
        }
        InputEvent::PointerButton {
            button,
            pressed,
            x,
            y,
        } => {
            let (x, y) = screen.clamp(*x, *y);
            Ok(PlannedEvent::Mouse {
                kind: if *pressed {
                    PlannedMouseKind::Down
                } else {
                    PlannedMouseKind::Up
                },
                button: *button,
                x,
                y,
            })
        }
        InputEvent::PointerScroll { dx, dy } => Ok(PlannedEvent::Scroll {
            dx: scroll_to_i32(*dx),
            dy: scroll_to_i32(*dy),
        }),
        InputEvent::PointerPixelScroll { dx, dy } => {
            Ok(PlannedEvent::PixelScroll { dx: *dx, dy: *dy })
        }
        InputEvent::Key { key, pressed } => match virtual_keycode(*key) {
            Some(keycode) => Ok(PlannedEvent::Key {
                keycode,
                pressed: *pressed,
            }),
            None => Err(InputError::UnsupportedKey(*key)),
        },
    }
}

/// 滚动量取整（行单位）：`NaN` / 无穷 → 0（远控端发脏数据时不如
/// 不动），其余四舍五入；超出 `i32` 的极端值钳到边界。
fn scroll_to_i32(v: f64) -> i32 {
    if !v.is_finite() {
        return 0;
    }
    v.round().clamp(i32::MIN as f64, i32::MAX as f64) as i32
}

#[cfg(test)]
#[path = "plan_tests.rs"]
mod tests;
