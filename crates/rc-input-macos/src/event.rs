//! 输入事件的最小类型集合。
//!
//! rc-types 目前没有输入事件类型（只有帧/像素相关，见其 `lib.rs`），按
//! 任务卡 T12 在本 crate 定义**最小集合**：指针移动、指针按键、滚轮、
//! 键盘四类，风格照 rc-types（纯数据结构 + 内嵌单元测试）。协议层
//! （rc-proto）将来需要跨平台输入类型时，应把这里上移到 rc-types。

use crate::keymap::Key;

/// 指针（鼠标）按键（左/右/中/侧键 X1/X2；中与侧键经 CoreGraphics `OtherMouse*` + `MOUSE_EVENT_BUTTON_NUMBER` 区分）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PointerButtonKind {
    /// 左键（主键）。
    Left,
    /// 右键（次键 / 菜单键）。
    Right,
    /// 中键（滚轮按下，`MOUSE_EVENT_BUTTON_NUMBER = 2`）。
    Middle,
    /// 侧键 X1（后退，`MOUSE_EVENT_BUTTON_NUMBER = 3`）。
    X1,
    /// 侧键 X2（前进，`MOUSE_EVENT_BUTTON_NUMBER = 4`）。
    X2,
}

/// 一条输入事件——受控端要「重放」的最小单位。
///
/// 坐标一律是**全局显示坐标**：原点在主显示器左上角，x 向右、y 向下，
/// 与 CGEvent 的坐标系一致（左侧副屏可在负象限，单位是点而非物理像素）。
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub enum InputEvent {
    /// 把指针移动到绝对坐标 `(x, y)`。
    PointerMove {
        /// 全局坐标 x（点）
        x: f64,
        /// 全局坐标 y（点）
        y: f64,
    },
    /// 在坐标 `(x, y)` 按下 / 抬起指针按键。
    PointerButton {
        /// 哪个按键
        button: PointerButtonKind,
        /// `true` = 按下，`false` = 抬起
        pressed: bool,
        /// 事件发生坐标 x（全局）
        x: f64,
        /// 事件发生坐标 y（全局）
        y: f64,
    },
    /// 滚轮。`dx` / `dy` 是**行**级滚动量（rc-input 线格式的规范单位，
    /// 与 CG 行单位一致），符号约定：`dy > 0` 向上滚动，`dx > 0` 向左滚动。
    PointerScroll {
        /// 水平滚动量（行，向左为正）
        dx: f64,
        /// 垂直滚动量（行，向上为正）
        dy: f64,
    },
    /// 像素级连续滚轮（`CGScrollEventUnit::PIXEL` + `IsContinuous = 1`）。
    /// 符号约定：`dy > 0` 向上滚动，`dx > 0` 向左滚动。
    PointerPixelScroll {
        /// 水平滚动量（像素，向左为正）
        dx: i16,
        /// 垂直滚动量（像素，向上为正）
        dy: i16,
    },
    /// 按下 / 抬起键盘键。修饰键也是普通按键事件（按下 Shift 表现为
    /// `Key::LeftShift` + `pressed`，本 crate 不合成修饰状态机）。
    Key {
        /// 逻辑键（见 [`keymap`](crate::keymap)）
        key: Key,
        /// `true` = 按下，`false` = 抬起
        pressed: bool,
    },
}

#[cfg(test)]
#[path = "event_tests.rs"]
mod tests;
