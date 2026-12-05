use super::*;

#[test]
fn normalize_and_classify_system_shortcuts() {
    assert_eq!(normalize_shortcut_id("⌘Tab"), "cmd+tab");
    assert_eq!(normalize_shortcut_id("Cmd + Shift + 4"), "shift+cmd+4");
    assert_eq!(normalize_shortcut_id("⌥⌘Esc"), "alt+cmd+esc");
    assert_eq!(normalize_shortcut_id("⌃Up"), "ctrl+up");

    let cmd_flags = CGEventFlags::CGEventFlagCommand.bits();
    let (key, id) = classify_system_shortcut(0x30, cmd_flags).expect("Cmd+Tab");
    assert_eq!(key, Key::Tab);
    assert_eq!(id, "cmd+tab");

    let (_, sp) = classify_system_shortcut(0x31, cmd_flags).expect("Cmd+Space");
    assert_eq!(sp, "cmd+space");

    // 普通按键不应被识别为系统快捷键。
    assert!(classify_system_shortcut(0x31, 0).is_none());
}
