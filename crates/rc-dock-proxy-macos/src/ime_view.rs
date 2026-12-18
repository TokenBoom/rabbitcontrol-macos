//! 原生 IME 交互视图逻辑、键码归一化与防卡键追踪器（`NSTextInputClient` + `Cmd+W` 拦截）。
//!
//! 设计参考自 MIT 协议项目 OpenUU (`ProxyWindowController.swift`, `Copyright (c) 2026 onekb`)：
//! - 快捷键（`Cmd`/`Ctrl`）与非拼写控制键直发硬件 Set 1 扫描码，普通输入走系统 `NSTextInputClient` → `UnicodeText`；
//! - `firstRectForCharacterRange` 跟随上次点击坐标，`preferredTextAccessoryPlacement -> .invisible` 隐藏 macOS 14+ 悬浮胶囊；
//! - `performKeyEquivalent` 拦截 `Cmd+W` / `Shift+Cmd+W` 走远端安全关窗，防止误关本地代理窗；
//! - [`PressedInputTracker`] 独立追踪每窗按下的键鼠集合，在失焦 / `Cmd+Tab` / `watch_only` / 退出时补发配对抬起杜绝卡键。

use std::collections::{HashMap, HashSet};

use rc_input::batch::modifier_bits;

use crate::ipc::ProxyInputPayload;

/// 逻辑矩形（AppKit 左下角原点坐标系，单位：点）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect2D {
    /// 左边缘 X。
    pub x: f64,
    /// 底边缘 Y。
    pub y: f64,
    /// 宽度。
    pub width: f64,
    /// 高度。
    pub height: f64,
}

impl Rect2D {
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

    /// 右边缘 X (`x + width`)。
    #[must_use]
    pub fn max_x(&self) -> f64 {
        self.x + self.width
    }

    /// 顶边缘 Y (`y + height`)。
    #[must_use]
    pub fn max_y(&self) -> f64 {
        self.y + self.height
    }

    /// 中心 X。
    #[must_use]
    pub fn mid_x(&self) -> f64 {
        self.x + self.width * 0.5
    }

    /// 中心 Y。
    #[must_use]
    pub fn mid_y(&self) -> f64 {
        self.y + self.height * 0.5
    }

    /// 判断两个矩形是否相交（非空重叠区域）。
    #[must_use]
    pub fn intersects(&self, other: &Self) -> bool {
        self.x < other.max_x()
            && self.max_x() > other.x
            && self.y < other.max_y()
            && self.max_y() > other.y
    }
}

/// 将 macOS 修饰键布尔标志转换为核心 `rc_input::batch::modifier_bits` 掩码。
#[must_use]
pub const fn macos_modifiers_to_rc_bits(shift: bool, ctrl: bool, opt: bool, cmd: bool) -> u8 {
    let mut mask = 0u8;
    if ctrl {
        mask |= modifier_bits::LEFT_CTRL;
    }
    if shift {
        mask |= modifier_bits::LEFT_SHIFT;
    }
    if opt {
        mask |= modifier_bits::LEFT_ALT;
    }
    if cmd {
        mask |= modifier_bits::LEFT_GUI;
    }
    mask
}

/// 判断给定按键与修饰键组合是否为需要拦截转发给远端安全关窗的 `Cmd+W` / `Shift+Cmd+W`。
#[must_use]
pub const fn is_cmd_w_shortcut(vk: u16, modifiers: u8) -> bool {
    const KVK_ANSI_W: u16 = 13;
    if vk != KVK_ANSI_W {
        return false;
    }
    let has_cmd = (modifiers & (modifier_bits::LEFT_GUI | modifier_bits::RIGHT_GUI)) != 0;
    let has_ctrl_or_alt = (modifiers
        & (modifier_bits::LEFT_CTRL
            | modifier_bits::RIGHT_CTRL
            | modifier_bits::LEFT_ALT
            | modifier_bits::RIGHT_ALT))
        != 0;
    has_cmd && !has_ctrl_or_alt
}

/// 判断是否为不经 IME 拼写的非文本控制键（Enter/Tab/Backspace/Esc/方向键/导航键/F1..F19）。
#[must_use]
pub const fn is_non_text_control_vk(vk: u16) -> bool {
    matches!(
        vk,
        36  // Return
        | 76  // Keypad Enter
        | 71  // Keypad Clear / NumLock
        | 48  // Tab
        | 51  // Backspace
        | 117 // Forward Delete
        | 53  // Escape
        | 123 | 124 | 125 | 126 // Arrow Left/Right/Down/Up
        | 115 | 119 | 116 | 121 // Home/End/PageUp/PageDown
        | 122 | 120 | 99 | 118 | 96 | 97 | 98 | 100 | 101 | 109 | 103 | 111 // F1..F12
        | 105 | 107 | 113 | 106 | 64 | 79 | 80 // F13..F19
    )
}

/// 判断 `keyDown` 是否应绕过系统 IME 直接发送硬件扫描码。
#[must_use]
pub const fn should_bypass_ime(vk: u16, has_cmd_or_ctrl: bool, has_marked_text: bool) -> bool {
    has_cmd_or_ctrl || (is_non_text_control_vk(vk) && !has_marked_text)
}

/// 判断粘贴快捷键按下（`Cmd+V` 或 `Ctrl+V`，macOS `kVK_ANSI_V = 9`）是否应通知主进程立即同步剪贴板。
///
/// 仅在首次按下（`!is_repeat`）时返回 `true`，过滤长按 `Cmd/Ctrl+V` 的自动连发风暴。
#[must_use]
pub const fn should_trigger_before_paste_shortcut(
    vk: u16,
    has_cmd_or_ctrl: bool,
    is_repeat: bool,
) -> bool {
    has_cmd_or_ctrl && vk == 9 && !is_repeat
}

/// 将 macOS 硬件虚拟键码归一化并映射为核心协议使用的 Windows Set 1 扫描码。
///
/// - 小键盘 Enter (`76`) 归一化为 Return (`36` -> `0x1C`)；
/// - 当持有快捷键修饰符（`Cmd`/`Ctrl`）时，小键盘数字与 `+`/`-`/`/`/`.` 归一化为主键盘对应键，
///   确保 `Cmd+`/`Cmd-`/`Cmd0` 缩放与 `Cmd1..9` 切页签生效。
#[must_use]
pub fn macos_vk_to_set1_scancode(raw_vk: u16, is_shortcut: bool) -> Option<u16> {
    let normalized_vk = if raw_vk == 76 {
        36
    } else if is_shortcut {
        match raw_vk {
            69 | 81 => 24, // Keypad + / = -> = (+)
            78 => 27,      // Keypad - -> -
            75 => 44,      // Keypad / -> /
            65 => 47,      // Keypad . -> .
            82 => 29,      // Keypad 0 -> 0
            83 => 18,      // Keypad 1 -> 1
            84 => 19,      // Keypad 2 -> 2
            85 => 20,      // Keypad 3 -> 3
            86 => 21,      // Keypad 4 -> 4
            87 => 23,      // Keypad 5 -> 5
            88 => 22,      // Keypad 6 -> 6
            89 => 26,      // Keypad 7 -> 7
            91 => 28,      // Keypad 8 -> 8
            92 => 25,      // Keypad 9 -> 9
            other => other,
        }
    } else {
        raw_vk
    };
    macos_vk_table_to_set1(normalized_vk)
}

/// macOS `HIToolbox` 虚拟键码 (`kVK_*`) → Windows Set 1 扫描码对照表（与 `rc-input-macos` 一致）。
const fn macos_vk_table_to_set1(vk: u16) -> Option<u16> {
    match vk {
        // 字母 A–Z
        0x00 => Some(0x1E), // A
        0x01 => Some(0x1F), // S
        0x02 => Some(0x20), // D
        0x03 => Some(0x21), // F
        0x04 => Some(0x23), // H
        0x05 => Some(0x22), // G
        0x06 => Some(0x2C), // Z
        0x07 => Some(0x2D), // X
        0x08 => Some(0x2E), // C
        0x09 => Some(0x2F), // V
        0x0B => Some(0x30), // B
        0x0C => Some(0x10), // Q
        0x0D => Some(0x11), // W
        0x0E => Some(0x12), // E
        0x0F => Some(0x13), // R
        0x10 => Some(0x15), // Y
        0x11 => Some(0x14), // T
        0x1F => Some(0x18), // O
        0x20 => Some(0x16), // U
        0x22 => Some(0x17), // I
        0x23 => Some(0x19), // P
        0x25 => Some(0x26), // L
        0x26 => Some(0x24), // J
        0x28 => Some(0x25), // K
        0x2D => Some(0x31), // N
        0x2E => Some(0x32), // M
        // 主键盘数字 0–9
        0x12 => Some(0x02), // 1
        0x13 => Some(0x03), // 2
        0x14 => Some(0x04), // 3
        0x15 => Some(0x05), // 4
        0x17 => Some(0x06), // 5
        0x16 => Some(0x07), // 6
        0x1A => Some(0x08), // 7
        0x1C => Some(0x09), // 8
        0x19 => Some(0x0A), // 9
        0x1D => Some(0x0B), // 0
        // 标点
        0x1B => Some(0x0C), // -
        0x18 => Some(0x0D), // =
        0x1E => Some(0x1B), // ]
        0x21 => Some(0x1A), // [
        0x27 => Some(0x28), // '
        0x29 => Some(0x27), // ;
        0x2A => Some(0x2B), // \
        0x2B => Some(0x33), // ,
        0x2C => Some(0x35), // /
        0x2F => Some(0x34), // .
        0x32 => Some(0x29), // `
        // 控制键
        0x24 => Some(0x1C),   // Return
        0x30 => Some(0x0F),   // Tab
        0x31 => Some(0x39),   // Space
        0x33 => Some(0x0E),   // Backspace
        0x35 => Some(0x01),   // Escape
        0x39 => Some(0x3A),   // CapsLock
        0x75 => Some(0xE053), // ForwardDelete
        // 导航
        0x73 => Some(0xE047), // Home
        0x77 => Some(0xE04F), // End
        0x74 => Some(0xE049), // PageUp
        0x79 => Some(0xE051), // PageDown
        0x7E => Some(0xE048), // ArrowUp
        0x7D => Some(0xE050), // ArrowDown
        0x7B => Some(0xE04B), // ArrowLeft
        0x7C => Some(0xE04D), // ArrowRight
        // 修饰键
        0x37 => Some(0xE05B), // LeftCommand
        0x38 => Some(0x2A),   // LeftShift
        0x3A => Some(0x38),   // LeftOption
        0x3B => Some(0x1D),   // LeftControl
        0x36 => Some(0xE05C), // RightCommand
        0x3C => Some(0x36),   // RightShift
        0x3D => Some(0xE038), // RightOption
        0x3E => Some(0xE01D), // RightControl
        // F1–F12
        0x7A => Some(0x3B), // F1
        0x78 => Some(0x3C), // F2
        0x63 => Some(0x3D), // F3
        0x76 => Some(0x3E), // F4
        0x60 => Some(0x3F), // F5
        0x61 => Some(0x40), // F6
        0x62 => Some(0x41), // F7
        0x64 => Some(0x42), // F8
        0x65 => Some(0x43), // F9
        0x6D => Some(0x44), // F10
        0x67 => Some(0x57), // F11
        0x6F => Some(0x58), // F12
        // 小键盘
        0x41 => Some(0x53),   // KeypadDecimal
        0x43 => Some(0x37),   // KeypadMultiply
        0x45 => Some(0x4E),   // KeypadAdd
        0x47 => Some(0x45),   // KeypadClear
        0x4B => Some(0xE035), // KeypadDivide
        0x4C => Some(0xE01C), // KeypadEnter
        0x4E => Some(0x4A),   // KeypadSubtract
        0x52 => Some(0x52),   // Keypad0
        0x53 => Some(0x4F),   // Keypad1
        0x54 => Some(0x50),   // Keypad2
        0x55 => Some(0x51),   // Keypad3
        0x56 => Some(0x4B),   // Keypad4
        0x57 => Some(0x4C),   // Keypad5
        0x58 => Some(0x4D),   // Keypad6
        0x59 => Some(0x47),   // Keypad7
        0x5B => Some(0x48),   // Keypad8
        0x5C => Some(0x49),   // Keypad9
        _ => None,
    }
}

/// 将 AppKit 视图局部坐标（左下角原点）换算为 `rc-input` 归一化坐标（左上角原点，`0..=65535`）。
#[must_use]
pub fn normalize_view_point_to_u16(
    local_x: f64,
    local_y: f64,
    width: f64,
    height: f64,
) -> (u16, u16) {
    if width <= 0.0 || height <= 0.0 {
        return (0, 0);
    }
    let norm_x = (local_x / width).clamp(0.0, 1.0);
    let norm_y = (1.0 - (local_y / height)).clamp(0.0, 1.0);
    (
        (norm_x * 65535.0).round() as u16,
        (norm_y * 65535.0).round() as u16,
    )
}

/// 顶部迷你悬浮胶囊宽度（逻辑点）。
pub const HOVER_BAR_WIDTH_PT: f64 = 104.0;

/// 顶部迷你悬浮胶囊高度（逻辑点）。
pub const HOVER_BAR_HEIGHT_PT: f64 = 20.0;

/// 顶部迷你悬浮胶囊距窗口顶边内边距（逻辑点）。
pub const HOVER_BAR_TOP_INSET_PT: f64 = 2.0;

/// 隐藏态下触发悬浮胶囊显现的顶边极窄感应带高度（逻辑点）。
pub const HOVER_REVEAL_EDGE_STRIP_PT: f64 = 6.0;

/// 隐藏态下触发悬浮胶囊显现的顶边水平居中半宽（逻辑点）。
pub const HOVER_REVEAL_CENTER_HALF_WIDTH_PT: f64 = 60.0;

/// 显现态下围绕悬浮胶囊四周的迟滞防抖扩展边距（逻辑点）。
pub const HOVER_KEEP_PADDING_PT: f64 = 4.0;

/// 计算顶部迷你悬浮胶囊在父视图内的布局矩形（AppKit 左下原点坐标系）。
#[must_use]
pub fn compute_hover_bar_frame(view_w: f64, view_h: f64) -> Rect2D {
    let bar_w = HOVER_BAR_WIDTH_PT.min(view_w.max(0.0));
    let x = ((view_w - bar_w) * 0.5).max(0.0);
    let y = (view_h - HOVER_BAR_HEIGHT_PT - HOVER_BAR_TOP_INSET_PT).max(0.0);
    Rect2D::new(x, y, bar_w, HOVER_BAR_HEIGHT_PT)
}

/// 精确判定顶部迷你悬浮胶囊是否应当可见：
/// - 隐藏态仅当光标触及窗口顶边中段 `6pt × 120pt` 极窄感应带时显现，避免悬停远端页签/工具栏误触遮挡；
/// - 显现态仅在胶囊外扩 `4pt` 迟滞区内保持可见，移回远端内容区或水平移开后立即隐藏。
#[must_use]
pub fn should_hover_bar_be_visible(
    local_x: f64,
    local_y: f64,
    view_w: f64,
    view_h: f64,
    bar: Rect2D,
    currently_visible: bool,
) -> bool {
    if view_w <= 0.0
        || view_h <= 0.0
        || local_x < 0.0
        || local_x > view_w
        || local_y < 0.0
        || local_y > view_h
    {
        return false;
    }
    if currently_visible {
        let min_x = bar.x - HOVER_KEEP_PADDING_PT;
        let max_x = bar.max_x() + HOVER_KEEP_PADDING_PT;
        let min_y = bar.y - HOVER_KEEP_PADDING_PT;
        local_x >= min_x && local_x <= max_x && local_y >= min_y && local_y <= view_h
    } else {
        let in_top_edge = local_y >= view_h - HOVER_REVEAL_EDGE_STRIP_PT && local_y <= view_h;
        let in_center = (local_x - view_w * 0.5).abs() <= HOVER_REVEAL_CENTER_HALF_WIDTH_PT;
        in_top_edge && in_center
    }
}

/// 计算 `NSTextInputClient::firstRectForCharacterRange` 候选框锚点矩形（优先跟随上次点击坐标）。
#[must_use]
pub fn compute_ime_candidate_rect(
    window_frame: Rect2D,
    last_click_screen: Option<(f64, f64)>,
    mouse_screen: (f64, f64),
) -> Rect2D {
    if let Some((cx, cy)) = last_click_screen {
        let rect = Rect2D::new(cx, (window_frame.y + 8.0).max(cy - 18.0), 1.0, 18.0);
        if rect.intersects(&window_frame) {
            return rect;
        }
    }
    let mouse_rect = Rect2D::new(mouse_screen.0, mouse_screen.1, 1.0, 18.0);
    if mouse_rect.intersects(&window_frame) {
        mouse_rect
    } else {
        Rect2D::new(window_frame.mid_x(), window_frame.y + 40.0, 1.0, 18.0)
    }
}

/// 判断 Windows Set 1 扫描码是否属于 8 个左右独立修饰键。
const fn is_modifier_scancode(scancode: u16) -> bool {
    matches!(
        scancode,
        0x2A | 0x36 | 0x1D | 0xE01D | 0x38 | 0xE038 | 0xE05B | 0xE05C
    )
}

/// 判断修饰键掩码中是否包含左/右 `Command` (`GUI`) 键。
const fn has_cmd_modifier(modifiers: u8) -> bool {
    (modifiers & (modifier_bits::LEFT_GUI | modifier_bits::RIGHT_GUI)) != 0
}

/// 单窗独立按压键鼠追踪器：在失焦 / `Cmd+Tab` / `watch_only` / 退出时补发全部配对抬起事件，彻底杜绝卡键。
#[derive(Debug, Default)]
pub struct PressedInputTracker {
    pressed_keys: HashSet<u16>,
    /// 记录在按住 `Command` 期间按下的非修饰键扫描码：macOS AppKit 会吞掉 `Cmd` 组合键的 `keyUp:`，
    /// 须在最后一枚 `Command` 键抬起时立刻补发配对抬起，杜绝 `Cmd+C/V/A/Z/T` 永久卡键。
    cmd_chorded_keys: HashSet<u16>,
    /// 记录原始 macOS 硬件虚拟键码 (`raw_vk`) 在 `keyDown` 时实际下发的 Set 1 扫描码，
    /// 防止 `Cmd+Keypad` 先松 `Cmd` 后松小键盘键时因 `is_shortcut` 变化导致 `keyUp` 扫描码不匹配卡键。
    vk_to_scancode: HashMap<u16, u16>,
    pressed_buttons: HashSet<u8>,
    modifiers: u8,
    /// 当前窗口最近观测到的本机 CapsLock (`AlphaShift`) 电平基线；绝不进入 `pressed_keys`。
    caps_lock_state: Option<bool>,
}

impl PressedInputTracker {
    /// 新建空追踪器。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 记录键盘按键按下或抬起状态。
    pub fn record_key(&mut self, scancode: u16, pressed: bool, modifiers: u8) {
        self.modifiers = modifiers;
        if pressed {
            let cmd_held = has_cmd_modifier(modifiers)
                || self.pressed_keys.contains(&0xE05B)
                || self.pressed_keys.contains(&0xE05C);
            self.pressed_keys.insert(scancode);
            if cmd_held && !is_modifier_scancode(scancode) {
                self.cmd_chorded_keys.insert(scancode);
            }
        } else {
            self.pressed_keys.remove(&scancode);
            self.cmd_chorded_keys.remove(&scancode);
            self.vk_to_scancode.retain(|_, sc| *sc != scancode);
        }
    }

    /// 按原始硬件虚拟键码记录 `keyDown` 对应的实际扫描码。
    pub fn record_vk_down(&mut self, raw_vk: u16, scancode: u16, modifiers: u8) {
        self.modifiers = modifiers;
        let cmd_held = has_cmd_modifier(modifiers)
            || self.pressed_keys.contains(&0xE05B)
            || self.pressed_keys.contains(&0xE05C);
        self.vk_to_scancode.insert(raw_vk, scancode);
        self.pressed_keys.insert(scancode);
        if cmd_held && !is_modifier_scancode(scancode) {
            self.cmd_chorded_keys.insert(scancode);
        }
    }

    /// 按原始硬件虚拟键码取出并释放 `keyDown` 时记录的扫描码（匹配则立即清除并返回该扫描码）。
    pub fn release_vk_up(&mut self, raw_vk: u16, modifiers: u8) -> Option<u16> {
        self.modifiers = modifiers;
        let sc = self.vk_to_scancode.remove(&raw_vk)?;
        self.pressed_keys.remove(&sc);
        self.cmd_chorded_keys.remove(&sc);
        Some(sc)
    }

    /// 释放并返回所有在按住 `Command` 期间按下且尚未收到 `keyUp:` 的非修饰键扫描码（确定性排序）。
    #[must_use]
    pub fn release_cmd_chorded_keys(&mut self) -> Vec<u16> {
        let mut keys: Vec<u16> = self.cmd_chorded_keys.drain().collect();
        keys.sort_unstable();
        for &sc in &keys {
            self.pressed_keys.remove(&sc);
            self.vk_to_scancode.retain(|_, v| *v != sc);
        }
        keys
    }

    /// 仅更新当前记录的修饰键位掩码（用于未记录配对修饰键按下时清理修饰态）。
    pub fn set_modifiers(&mut self, modifiers: u8) {
        self.modifiers = modifiers;
    }

    /// 设置当前窗口观测到的本机 CapsLock 锁定态基线（用于 `flagsChanged:` 去重与边沿脉冲归一化）。
    pub fn set_caps_lock_state(&mut self, state: Option<bool>) {
        self.caps_lock_state = state;
    }

    /// 读取当前记录的本机 CapsLock 锁定态基线。
    #[must_use]
    pub fn caps_lock_state(&self) -> Option<bool> {
        self.caps_lock_state
    }

    /// 记录鼠标按键按下或抬起状态。
    pub fn record_mouse_button(&mut self, button: u8, pressed: bool) {
        if pressed {
            self.pressed_buttons.insert(button);
        } else {
            self.pressed_buttons.remove(&button);
        }
    }

    /// 判断某扫描码当前是否处于按下状态。
    #[must_use]
    pub fn is_key_pressed(&self, scancode: u16) -> bool {
        self.pressed_keys.contains(&scancode)
    }

    /// 当前是否有任意鼠标按键处于按住未释放状态。
    #[must_use]
    pub fn has_pressed_mouse_buttons(&self) -> bool {
        !self.pressed_buttons.is_empty()
    }

    /// 当前是否有任意键鼠处于按住未释放状态。
    #[must_use]
    pub fn has_any_pressed(&self) -> bool {
        !self.pressed_keys.is_empty() || !self.pressed_buttons.is_empty() || self.modifiers != 0
    }

    /// 生成全部已按键鼠的配对抬起事件并清空内部状态（按按钮序号与扫描码确定性排序）。
    #[must_use]
    pub fn release_all(&mut self) -> Vec<ProxyInputPayload> {
        let mut events = Vec::with_capacity(self.pressed_buttons.len() + self.pressed_keys.len());
        let mut buttons: Vec<u8> = self.pressed_buttons.drain().collect();
        buttons.sort_unstable();
        for button in buttons {
            events.push(ProxyInputPayload::MouseButton {
                button,
                pressed: false,
            });
        }
        let mut keys: Vec<u16> = self.pressed_keys.drain().collect();
        keys.sort_unstable();
        for scancode in keys {
            events.push(ProxyInputPayload::Key {
                scancode,
                pressed: false,
                modifiers: 0,
            });
        }
        self.cmd_chorded_keys.clear();
        self.vk_to_scancode.clear();
        self.modifiers = 0;
        self.caps_lock_state = None;
        events
    }
}

/// 解析 `keyUp` 对应的 Windows Set 1 扫描码并同步清理按压追踪态。
///
/// - 优先使用 `keyDown` 时按原始硬件虚拟键码 `vk` 记录的扫描码释放（防止 `Cmd+Keypad` 先松 `Cmd` 卡键）；
/// - 若未在 `vk_to_scancode` 中命中，则仅当本次为快捷键、非文本控制键或追踪器曾记录该扫描码按下时才补发抬起，
///   普通经由系统 IME (`NSTextInputClient`) 输入的字符键在 `keyUp` 时返回 `None`；
/// - 全部读取与修改均在单一 `&mut PressedInputTracker` 借用内完成，杜绝 `RefCell` 重入借用 panic。
#[must_use]
pub fn resolve_key_up_scancode(
    tracker: &mut PressedInputTracker,
    vk: u16,
    is_shortcut: bool,
    mods: u8,
) -> Option<u16> {
    // CapsLock (`kVK_CapsLock = 0x39`) 唯一收口于 `flagsChanged:`，绝不经由 `keyUp:` 发出孤立 `0x3A` 抬起。
    if vk == 0x39 {
        return None;
    }
    if let Some(recorded_sc) = tracker.release_vk_up(vk, mods) {
        return Some(recorded_sc);
    }
    let sc = macos_vk_to_set1_scancode(vk, is_shortcut)?;
    if is_shortcut || is_non_text_control_vk(vk) || tracker.is_key_pressed(sc) {
        tracker.record_key(sc, false, mods);
        Some(sc)
    } else {
        None
    }
}

/// 将 macOS `NSEvent::buttonNumber()`（`otherMouse*` 事件）精确映射为 `ProxyInputPayload::MouseButton` 编号：
/// `2 -> Middle (2)`, `3 -> X1/Back (3)`, `4 -> X2/Forward (4)`；其他未定义按键返回 `None`。
#[must_use]
pub const fn macos_other_mouse_button_to_rc(button_number: isize) -> Option<u8> {
    match button_number {
        2 => Some(2),
        3 => Some(3),
        4 => Some(4),
        _ => None,
    }
}

/// 将 macOS 原始 `NSEventModifierFlags` 掩码（含设备左右修饰位）转换为 `rc_input::batch::modifier_bits`。
#[must_use]
pub const fn macos_raw_flags_to_rc_bits(raw_flags: usize) -> u8 {
    const NX_DEVICELCTLKEYMASK: usize = 0x0000_0001;
    const NX_DEVICELSHIFTKEYMASK: usize = 0x0000_0002;
    const NX_DEVICERSHIFTKEYMASK: usize = 0x0000_0004;
    const NX_DEVICELCMDKEYMASK: usize = 0x0000_0008;
    const NX_DEVICERCMDKEYMASK: usize = 0x0000_0010;
    const NX_DEVICELALTKEYMASK: usize = 0x0000_0020;
    const NX_DEVICERALTKEYMASK: usize = 0x0000_0040;
    const NX_DEVICERCTLKEYMASK: usize = 0x0000_2000;
    const GENERIC_SHIFT: usize = 1 << 17;
    const GENERIC_CTRL: usize = 1 << 18;
    const GENERIC_OPT: usize = 1 << 19;
    const GENERIC_CMD: usize = 1 << 20;

    let mut mask = 0u8;
    if (raw_flags & NX_DEVICELSHIFTKEYMASK) != 0 {
        mask |= modifier_bits::LEFT_SHIFT;
    }
    if (raw_flags & NX_DEVICERSHIFTKEYMASK) != 0 {
        mask |= modifier_bits::RIGHT_SHIFT;
    }
    if (raw_flags & GENERIC_SHIFT) != 0
        && (mask & (modifier_bits::LEFT_SHIFT | modifier_bits::RIGHT_SHIFT)) == 0
    {
        mask |= modifier_bits::LEFT_SHIFT;
    }

    if (raw_flags & NX_DEVICELCTLKEYMASK) != 0 {
        mask |= modifier_bits::LEFT_CTRL;
    }
    if (raw_flags & NX_DEVICERCTLKEYMASK) != 0 {
        mask |= modifier_bits::RIGHT_CTRL;
    }
    if (raw_flags & GENERIC_CTRL) != 0
        && (mask & (modifier_bits::LEFT_CTRL | modifier_bits::RIGHT_CTRL)) == 0
    {
        mask |= modifier_bits::LEFT_CTRL;
    }

    if (raw_flags & NX_DEVICELALTKEYMASK) != 0 {
        mask |= modifier_bits::LEFT_ALT;
    }
    if (raw_flags & NX_DEVICERALTKEYMASK) != 0 {
        mask |= modifier_bits::RIGHT_ALT;
    }
    if (raw_flags & GENERIC_OPT) != 0
        && (mask & (modifier_bits::LEFT_ALT | modifier_bits::RIGHT_ALT)) == 0
    {
        mask |= modifier_bits::LEFT_ALT;
    }

    if (raw_flags & NX_DEVICELCMDKEYMASK) != 0 {
        mask |= modifier_bits::LEFT_GUI;
    }
    if (raw_flags & NX_DEVICERCMDKEYMASK) != 0 {
        mask |= modifier_bits::RIGHT_GUI;
    }
    if (raw_flags & GENERIC_CMD) != 0
        && (mask & (modifier_bits::LEFT_GUI | modifier_bits::RIGHT_GUI)) == 0
    {
        mask |= modifier_bits::LEFT_GUI;
    }
    mask
}

/// 解析 `flagsChanged:` 事件对应的左右独立修饰键 Set 1 扫描码、按下/抬起边沿与当前修饰位掩码，
/// 并同步登记至 [`PressedInputTracker`]（确保失焦 `windowDidResignKey:` 自动补发全部修饰键抬起）。
#[must_use]
pub fn resolve_modifier_flag_change(
    vk: u16,
    raw_flags: usize,
    tracker: &mut PressedInputTracker,
) -> Option<(u16, bool, u8)> {
    const NX_DEVICELCTLKEYMASK: usize = 0x0000_0001;
    const NX_DEVICELSHIFTKEYMASK: usize = 0x0000_0002;
    const NX_DEVICERSHIFTKEYMASK: usize = 0x0000_0004;
    const NX_DEVICELCMDKEYMASK: usize = 0x0000_0008;
    const NX_DEVICERCMDKEYMASK: usize = 0x0000_0010;
    const NX_DEVICELALTKEYMASK: usize = 0x0000_0020;
    const NX_DEVICERALTKEYMASK: usize = 0x0000_0040;
    const NX_DEVICERCTLKEYMASK: usize = 0x0000_2000;
    const GENERIC_SHIFT: usize = 1 << 17;
    const GENERIC_CTRL: usize = 1 << 18;
    const GENERIC_OPT: usize = 1 << 19;
    const GENERIC_CMD: usize = 1 << 20;

    let (scancode, device_bit, opposite_device_bit, generic_bit) = match vk {
        0x38 => (
            0x2A,
            NX_DEVICELSHIFTKEYMASK,
            NX_DEVICERSHIFTKEYMASK,
            GENERIC_SHIFT,
        ),
        0x3C => (
            0x36,
            NX_DEVICERSHIFTKEYMASK,
            NX_DEVICELSHIFTKEYMASK,
            GENERIC_SHIFT,
        ),
        0x3B => (
            0x1D,
            NX_DEVICELCTLKEYMASK,
            NX_DEVICERCTLKEYMASK,
            GENERIC_CTRL,
        ),
        0x3E => (
            0xE01D,
            NX_DEVICERCTLKEYMASK,
            NX_DEVICELCTLKEYMASK,
            GENERIC_CTRL,
        ),
        0x3A => (
            0x38,
            NX_DEVICELALTKEYMASK,
            NX_DEVICERALTKEYMASK,
            GENERIC_OPT,
        ),
        0x3D => (
            0xE038,
            NX_DEVICERALTKEYMASK,
            NX_DEVICELALTKEYMASK,
            GENERIC_OPT,
        ),
        0x37 => (
            0xE05B,
            NX_DEVICELCMDKEYMASK,
            NX_DEVICERCMDKEYMASK,
            GENERIC_CMD,
        ),
        0x36 => (
            0xE05C,
            NX_DEVICERCMDKEYMASK,
            NX_DEVICELCMDKEYMASK,
            GENERIC_CMD,
        ),
        _ => return None,
    };

    let was_pressed = tracker.is_key_pressed(scancode);
    let pressed = if (raw_flags & device_bit) != 0 {
        true
    } else if (raw_flags & generic_bit) == 0 || (raw_flags & opposite_device_bit) != 0 {
        false
    } else {
        // 合成事件仅置通用修饰位未置设备位时按状态翻转。
        !was_pressed
    };

    if pressed == was_pressed {
        return None;
    }

    let mods = macos_raw_flags_to_rc_bits(raw_flags);
    tracker.record_key(scancode, pressed, mods);
    Some((scancode, pressed, mods))
}

/// 解析 `flagsChanged:` 事件并按因果顺序产出需要发往远端的全部按键事件：
/// - 若本次释放 `LeftCommand` (`0xE05B`) 或 `RightCommand` (`0xE05C`) 且不再有任意 `Command` 处于按下态，
///   则立即先补发所有在按住 `Command` 期间按下但被 macOS 吞掉 `keyUp:` 的组合键抬起事件，再发 `Command` 抬起；
/// - 即使此前错过了 `Command` 按下边沿（例如按住 `Cmd` 切入窗口后触发 `Cmd+C` 再松 `Cmd`），仍能可靠释放组合键。
#[must_use]
pub fn resolve_modifier_flag_change_events(
    vk: u16,
    raw_flags: usize,
    tracker: &mut PressedInputTracker,
) -> Vec<ProxyInputPayload> {
    const KVK_CAPS_LOCK: u16 = 0x39;
    const GENERIC_CAPS_LOCK: usize = 1 << 16;

    if vk == KVK_CAPS_LOCK {
        // CapsLock (`kVK_CapsLock = 0x39`) 在 macOS 上为电平跳变事件：
        // - 中文输入法短按时 `AlphaShift` 维持 `false`，与基线相同则静默去重；
        // - 仅当状态真实翻转时展开为跨平台边沿脉冲 `[Key(0x3A, true), Key(0x3A, false)]`，绝不入 `pressed_keys`。
        let next = (raw_flags & GENERIC_CAPS_LOCK) != 0;
        if tracker.caps_lock_state() == Some(next) {
            return Vec::new();
        }
        tracker.set_caps_lock_state(Some(next));
        let modifiers = macos_raw_flags_to_rc_bits(raw_flags);
        return vec![
            ProxyInputPayload::Key {
                scancode: rc_input::KEY_SCANCODE_CAPS_LOCK,
                pressed: true,
                modifiers,
            },
            ProxyInputPayload::Key {
                scancode: rc_input::KEY_SCANCODE_CAPS_LOCK,
                pressed: false,
                modifiers,
            },
        ];
    }

    let transition = resolve_modifier_flag_change(vk, raw_flags, tracker);
    let mut events = Vec::new();

    match transition {
        Some((scancode, pressed, modifiers)) => {
            let is_cmd_release = !pressed && matches!(scancode, 0xE05B | 0xE05C);
            let no_cmd_remaining = !tracker.is_key_pressed(0xE05B)
                && !tracker.is_key_pressed(0xE05C)
                && !has_cmd_modifier(modifiers);
            if is_cmd_release && no_cmd_remaining {
                let chord_mods = modifiers
                    | if scancode == 0xE05B {
                        modifier_bits::LEFT_GUI
                    } else {
                        modifier_bits::RIGHT_GUI
                    };
                for chord_sc in tracker.release_cmd_chorded_keys() {
                    events.push(ProxyInputPayload::Key {
                        scancode: chord_sc,
                        pressed: false,
                        modifiers: chord_mods,
                    });
                }
            }
            events.push(ProxyInputPayload::Key {
                scancode,
                pressed,
                modifiers,
            });
        }
        None if matches!(vk, 0x37 | 0x36) => {
            let modifiers = macos_raw_flags_to_rc_bits(raw_flags);
            let no_cmd_remaining = !tracker.is_key_pressed(0xE05B)
                && !tracker.is_key_pressed(0xE05C)
                && !has_cmd_modifier(modifiers);
            if no_cmd_remaining {
                tracker.set_modifiers(modifiers);
                for chord_sc in tracker.release_cmd_chorded_keys() {
                    events.push(ProxyInputPayload::Key {
                        scancode: chord_sc,
                        pressed: false,
                        modifiers,
                    });
                }
            }
        }
        None => {}
    }

    events
}

/// 触控板双指捏合缩放累积阈值（跨过 `±0.12` 触发一次 `Cmd+` / `Cmd-`）。
pub const PINCH_ZOOM_THRESHOLD: f64 = 0.12;

/// 触控板双指捏合（`magnifyWithEvent:`）缩放累加器：跨过 `±0.12` 产出 Set 1 扫描码（`0x0D` 放大 / `0x0C` 缩小），手势结束复位。
#[derive(Debug, Default, Clone)]
pub struct PinchZoomAccumulator {
    accumulated: f64,
}

impl PinchZoomAccumulator {
    /// 新建清零累加器。
    #[must_use]
    pub const fn new() -> Self {
        Self { accumulated: 0.0 }
    }

    /// 复位累积量。
    pub fn reset(&mut self) {
        self.accumulated = 0.0;
    }

    /// 喂入一次捏合增量并输出需要下发的 Set 1 扫描码列表（`0x0D` = `=`/`+`，`0x0C` = `-`）。
    #[must_use]
    pub fn on_magnify(&mut self, delta: f64, gesture_ended: bool) -> Vec<u16> {
        if delta.is_finite() {
            self.accumulated += delta;
        }
        let mut scancodes = Vec::new();
        while self.accumulated >= PINCH_ZOOM_THRESHOLD {
            self.accumulated -= PINCH_ZOOM_THRESHOLD;
            scancodes.push(0x0D);
        }
        while self.accumulated <= -PINCH_ZOOM_THRESHOLD {
            self.accumulated += PINCH_ZOOM_THRESHOLD;
            scancodes.push(0x0C);
        }
        if gesture_ended {
            self.accumulated = 0.0;
        }
        scancodes
    }
}

/// 将 `NSTextInputClient::doCommandBySelector:` 的常见控制命令选择器映射为 Windows Set 1 扫描码。
#[must_use]
pub fn ime_command_selector_to_set1_scancode(selector_name: &str) -> Option<u16> {
    match selector_name {
        "insertNewline:" | "insertLineBreak:" | "insertNewlineIgnoringFieldEditor:" => Some(0x1C),
        "deleteBackward:" | "deleteBackwardByDecomposingPreviousCharacter:" => Some(0x0E),
        "deleteForward:" => Some(0xE053),
        "cancelOperation:" => Some(0x01),
        "moveLeft:" => Some(0xE04B),
        "moveRight:" => Some(0xE04D),
        "moveUp:" => Some(0xE048),
        "moveDown:" => Some(0xE050),
        "insertTab:" => Some(0x0F),
        _ => None,
    }
}

/// 远端同步光标类型枚举（完整覆盖全部 12 种常见系统光标）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteCursorKind {
    /// 默认箭头。
    Arrow,
    /// 文本 I-Beam。
    IBeam,
    /// 手指链接光标。
    PointingHand,
    /// 水平双向缩放。
    ResizeLeftRight,
    /// 垂直双向缩放。
    ResizeUpDown,
    /// 向左缩放。
    ResizeLeft,
    /// 向右缩放。
    ResizeRight,
    /// 向上缩放。
    ResizeUp,
    /// 向下缩放。
    ResizeDown,
    /// 张开手掌抓手。
    OpenHand,
    /// 握紧手掌抓手。
    ClosedHand,
    /// 十字准星。
    Crosshair,
}

impl RemoteCursorKind {
    /// 从线协议字符串解析光标类型（未知类型安全回退 `Arrow`）。
    #[must_use]
    pub fn from_wire(kind: &str) -> Self {
        match kind {
            "arrow" => Self::Arrow,
            "ibeam" => Self::IBeam,
            "pointing_hand" => Self::PointingHand,
            "resize_lr" => Self::ResizeLeftRight,
            "resize_ud" => Self::ResizeUpDown,
            "resize_left" => Self::ResizeLeft,
            "resize_right" => Self::ResizeRight,
            "resize_up" => Self::ResizeUp,
            "resize_down" => Self::ResizeDown,
            "open_hand" => Self::OpenHand,
            "closed_hand" => Self::ClosedHand,
            "crosshair" => Self::Crosshair,
            _ => Self::Arrow,
        }
    }
}

/// 计算本地 IME 预编辑（`marked_text`）半透明悬浮胶囊在视频视图内的布局矩形（锚定上次点击坐标，严格钳位在视图内）。
#[must_use]
pub fn compute_preedit_pill_frame(
    view_w: f64,
    view_h: f64,
    anchor_local: Option<(f64, f64)>,
    text_chars: usize,
) -> Rect2D {
    let margin = 8.0;
    let pill_h = 26.0;
    let upper_w = (view_w - margin * 2.0).clamp(24.0, 360.0);
    let min_w = 56.0_f64.min(upper_w);
    let est_w = (24.0 + (text_chars as f64) * 11.0).clamp(min_w, upper_w);
    let (raw_x, raw_y) = match anchor_local {
        Some((ax, ay)) => (ax, ay + 6.0),
        None => ((view_w - est_w) * 0.5, 16.0),
    };
    let min_x = margin;
    let max_x = (view_w - est_w - margin).max(min_x);
    let min_y = margin;
    let max_y = (view_h - pill_h - margin).max(min_y);
    Rect2D::new(
        raw_x.clamp(min_x, max_x),
        raw_y.clamp(min_y, max_y),
        est_w,
        pill_h,
    )
}

/// 格式化视频区域顶部非阻塞状态横幅文案（重连中优先于远端锁屏提示，均未激活时返回 `None`）。
#[must_use]
pub fn format_status_banner(
    reconnecting: Option<(u32, u32)>,
    host_screen_locked: bool,
) -> Option<String> {
    if let Some((attempt, max_attempts)) = reconnecting {
        if max_attempts > 0 {
            Some(format!(
                "网络中断，正在自动重连 ({attempt}/{max_attempts})…"
            ))
        } else {
            Some(format!("网络中断，正在自动重连 (第 {attempt} 次)…"))
        }
    } else if host_screen_locked {
        Some("远端主机已锁屏，请返回主面板进入完整桌面解锁".to_string())
    } else {
        None
    }
}
