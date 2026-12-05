use super::*;
use std::collections::HashSet;

/// 双射完整性：每个有扫描码的键正反映射闭合，且无两键撞码。
/// `Fn` / `KeypadEqual` 显式无码。
#[test]
fn scancode_table_is_bijective() {
    let mut seen = HashSet::new();
    let mut mapped = 0usize;
    for &k in Key::ALL {
        match set1_scancode(k) {
            Some(code) => {
                mapped += 1;
                assert!(seen.insert(code), "{k:?} 与已有键撞扫描码：{code:#06X}");
                assert_eq!(key_from_set1(code), Some(k), "{code:#06X} 反查不闭合");
            }
            None => assert!(
                matches!(k, Key::Fn | Key::KeypadEqual),
                "{k:?} 意外无扫描码（新键忘了进表？）"
            ),
        }
    }
    assert_eq!(seen.len(), mapped);
    assert_eq!(key_from_set1(0xFFFF), None, "未知扫描码必须返回 None");
}

/// 逐值对照公开的 Windows Set 1 扫描码表（抽查易错点：E0 前缀键、
/// 左右修饰键、字母表乱序区、F11/F12 跳位）。
#[test]
fn scancode_matches_windows_set1_reference() {
    let expect: &[(Key, u16)] = &[
        (Key::Escape, 0x01),
        (Key::Digit1, 0x02),
        (Key::Digit0, 0x0B),
        (Key::Backspace, 0x0E),
        (Key::Tab, 0x0F),
        (Key::Q, 0x10),
        (Key::A, 0x1E),
        (Key::Return, 0x1C),
        (Key::LeftBracket, 0x1A),
        (Key::Backslash, 0x2B),
        (Key::Grave, 0x29),
        (Key::Z, 0x2C),
        (Key::M, 0x32),
        (Key::Space, 0x39),
        (Key::CapsLock, 0x3A),
        (Key::F1, 0x3B),
        (Key::F10, 0x44),
        (Key::F11, 0x57),
        (Key::F12, 0x58),
        // 修饰键（左右区分 + E0 前缀）
        (Key::LeftControl, 0x1D),
        (Key::LeftShift, 0x2A),
        (Key::LeftOption, 0x38),
        (Key::LeftCommand, 0xE05B),
        (Key::RightControl, 0xE01D),
        (Key::RightShift, 0x36),
        (Key::RightOption, 0xE038),
        (Key::RightCommand, 0xE05C),
        // E0 前缀导航 / 删除
        (Key::ForwardDelete, 0xE053),
        (Key::Home, 0xE047),
        (Key::End, 0xE04F),
        (Key::PageUp, 0xE049),
        (Key::PageDown, 0xE051),
        (Key::ArrowUp, 0xE048),
        (Key::ArrowDown, 0xE050),
        (Key::ArrowLeft, 0xE04B),
        (Key::ArrowRight, 0xE04D),
        // 小键盘
        (Key::KeypadDivide, 0xE035),
        (Key::KeypadEnter, 0xE01C),
        (Key::KeypadAdd, 0x4E),
        (Key::KeypadSubtract, 0x4A),
        (Key::Keypad0, 0x52),
        (Key::Keypad7, 0x47),
        (Key::KeypadClear, 0x45),
    ];
    for &(k, code) in expect {
        assert_eq!(set1_scancode(k), Some(code), "{k:?} 扫描码与 Set 1 不符");
    }
}

/// 与 rc-input 的修饰键扫描码常量互锁：两端约定一旦漂移立即失败。
#[test]
fn modifier_scancodes_match_rc_input_contract() {
    use rc_input::batch::modifier_scancodes as rc;
    assert_eq!(set1_scancode(Key::LeftControl), Some(rc::LEFT_CTRL));
    assert_eq!(set1_scancode(Key::LeftShift), Some(rc::LEFT_SHIFT));
    assert_eq!(set1_scancode(Key::LeftOption), Some(rc::LEFT_ALT));
    assert_eq!(set1_scancode(Key::LeftCommand), Some(rc::LEFT_GUI));
    assert_eq!(set1_scancode(Key::RightControl), Some(rc::RIGHT_CTRL));
    assert_eq!(set1_scancode(Key::RightShift), Some(rc::RIGHT_SHIFT));
    assert_eq!(set1_scancode(Key::RightOption), Some(rc::RIGHT_ALT));
    assert_eq!(set1_scancode(Key::RightCommand), Some(rc::RIGHT_GUI));
}
