use super::*;

/// 表完整性：每个键都有码、码不重复、码落在 HID 键码范围（≤ 0x7E）。
/// `ALL` 与映射表同源（宏生成），遍历 `ALL` 即遍历全表。
#[test]
fn keymap_every_key_maps_to_unique_valid_code() {
    let keys = Key::ALL;
    assert!(keys.len() >= 100, "常用键表意外地小：{}", keys.len());
    let mut seen = std::collections::HashSet::new();
    for &k in keys {
        let code = virtual_keycode(k).expect("当前表必须穷尽所有 Key 变体");
        assert!(code <= 0x7E, "{k:?} code {code:#x} 超出虚拟键码范围");
        assert!(seen.insert(code), "{k:?} 与已有键撞码：{code:#x}");
    }
    assert_eq!(seen.len(), keys.len(), "存在重复键码");
}

/// 反查双射：每个键的键码经 [`Key::key_from_virtual_keycode`] 必须
/// 回到自身；表外键码（0x0A ISO Section、0x48 音量+、0x69 F13、
/// 0xFF 垃圾值）一律 `None`。捕获侧靠它把 CGEvent 键码还原成逻辑键。
#[test]
fn keymap_inverse_roundtrip_and_unknown_codes() {
    for &k in Key::ALL {
        let code = virtual_keycode(k).expect("当前表必须穷尽所有 Key 变体");
        assert_eq!(
            key_from_virtual_keycode(code),
            Some(k),
            "{code:#04x} 反查不闭合"
        );
    }
    // 表外键码：逐个抽查（含 Events.h 里存在但本表不覆盖的常用值）
    for code in [0x0Au16, 0x48, 0x49, 0x4A, 0x69, 0x6A, 0x72, 0x7F, 0xFFFF] {
        assert_eq!(
            key_from_virtual_keycode(code),
            None,
            "键码 {code:#04x} 不在表内，必须返回 None 而不是猜测"
        );
    }
}

/// 逐值对照本机 SDK `HIToolbox/Events.h` 的 `kVK_*` 常量。
/// 键码是纯数据，抄错不会有编译期提示，只能靠对照测试锁死。
#[test]
fn keymap_matches_hitooolbox_header_values() {
    let expect: &[(Key, u16)] = &[
        // 字母（抽查首尾与中间）
        (Key::A, 0x00),
        (Key::S, 0x01),
        (Key::D, 0x02),
        (Key::Z, 0x06),
        (Key::Q, 0x0C),
        (Key::T, 0x11),
        (Key::O, 0x1F),
        (Key::M, 0x2E),
        // 数字
        (Key::Digit1, 0x12),
        (Key::Digit6, 0x16),
        (Key::Digit0, 0x1D),
        // 标点
        (Key::Minus, 0x1B),
        (Key::Equal, 0x18),
        (Key::RightBracket, 0x1E),
        (Key::LeftBracket, 0x21),
        (Key::Quote, 0x27),
        (Key::Semicolon, 0x29),
        (Key::Backslash, 0x2A),
        (Key::Comma, 0x2B),
        (Key::Slash, 0x2C),
        (Key::Period, 0x2F),
        (Key::Grave, 0x32),
        // 控制键
        (Key::Return, 0x24),
        (Key::Tab, 0x30),
        (Key::Space, 0x31),
        (Key::Backspace, 0x33), // kVK_Delete 是退格
        (Key::Escape, 0x35),
        (Key::CapsLock, 0x39),
        (Key::ForwardDelete, 0x75),
        // 导航
        (Key::Home, 0x73),
        (Key::End, 0x77),
        (Key::PageUp, 0x74),
        (Key::PageDown, 0x79),
        (Key::ArrowUp, 0x7E),
        (Key::ArrowDown, 0x7D),
        (Key::ArrowLeft, 0x7B),
        (Key::ArrowRight, 0x7C),
        // 修饰键
        (Key::LeftCommand, 0x37),
        (Key::LeftShift, 0x38),
        (Key::LeftOption, 0x3A),
        (Key::LeftControl, 0x3B),
        (Key::RightCommand, 0x36),
        (Key::RightShift, 0x3C),
        (Key::RightOption, 0x3D),
        (Key::RightControl, 0x3E),
        (Key::Fn, 0x3F),
        // 功能键
        (Key::F1, 0x7A),
        (Key::F2, 0x78),
        (Key::F3, 0x63),
        (Key::F4, 0x76),
        (Key::F5, 0x60),
        (Key::F6, 0x61),
        (Key::F7, 0x62),
        (Key::F8, 0x64),
        (Key::F9, 0x65),
        (Key::F10, 0x6D),
        (Key::F11, 0x67),
        (Key::F12, 0x6F),
        // 小键盘（抽查）
        (Key::KeypadDecimal, 0x41),
        (Key::KeypadMultiply, 0x43),
        (Key::KeypadAdd, 0x45),
        (Key::KeypadClear, 0x47),
        (Key::KeypadDivide, 0x4B),
        (Key::KeypadEnter, 0x4C),
        (Key::KeypadSubtract, 0x4E),
        (Key::KeypadEqual, 0x51),
        (Key::Keypad0, 0x52),
        (Key::Keypad1, 0x53),
        (Key::Keypad8, 0x5B),
        (Key::Keypad9, 0x5C),
    ];
    for &(k, code) in expect {
        assert_eq!(virtual_keycode(k), Some(code), "{k:?} 键码与 Events.h 不符");
    }
}
