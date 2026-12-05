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

#[test]
fn tap_disabled_callback_releases_swallowed_vks_and_synthetic_modifiers_in_order() {
    let emitted = Arc::new(Mutex::new(Vec::<InterceptedShortcutEvent>::new()));
    let emitted_cb = Arc::clone(&emitted);
    let shared = Arc::new(TapShared {
        enabled: AtomicBool::new(true),
        window_focused: AtomicBool::new(true),
        stop: AtomicBool::new(false),
        tap_port: AtomicUsize::new(0),
        synthetic_mods_held: AtomicU8::new(MOD_BIT_ALT | MOD_BIT_META),
        exceptions: Mutex::new(HashSet::new()),
        active_swallowed_vks: Mutex::new(HashSet::from([0x35u16])), // Escape
        on_event: Arc::new(move |ev| {
            emitted_cb.lock().expect("emitted").push(ev);
        }),
    });

    let user_info = (Arc::as_ptr(&shared) as *mut TapShared).cast::<c_void>();
    // SAFETY: `user_info` 指向本栈上存活的 `Arc<TapShared>`，`tap_port == 0` 不会调用 `CGEventTapEnable`。
    let ret = unsafe {
        shortcut_tap_callback(
            std::ptr::null_mut(),
            K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT,
            std::ptr::null_mut(),
            user_info,
        )
    };
    assert!(ret.is_null());
    assert!(
        shared
            .active_swallowed_vks
            .lock()
            .expect("swallowed")
            .is_empty(),
        "超时禁用恢复后必须清空残留吞键集合"
    );
    assert_eq!(
        shared.synthetic_mods_held.load(Ordering::Acquire),
        0,
        "超时禁用恢复后必须清空合成修饰键状态"
    );

    let evs = emitted.lock().expect("emitted");
    assert_eq!(evs.len(), 3, "应依次释放 1 个主键 + 2 个合成修饰键");
    // 1. 先释放被吞主键 Escape (Set-1 0x0001)
    assert_eq!(evs[0].scancode, 0x0001);
    assert!(!evs[0].pressed);
    assert_eq!(evs[0].modifiers, MOD_BIT_ALT | MOD_BIT_META);
    // 2. 逆序释放 Meta (0xE05B)，剩余 Alt
    assert_eq!(evs[1].scancode, 0xE05B);
    assert!(!evs[1].pressed);
    assert_eq!(evs[1].modifiers, MOD_BIT_ALT);
    // 3. 释放 Alt (0x0038)，剩余 0
    assert_eq!(evs[2].scancode, 0x0038);
    assert!(!evs[2].pressed);
    assert_eq!(evs[2].modifiers, 0);

    // 再次调用应幂等（零重复释放事件）
    release_all_synthetic_state(&shared);
    assert_eq!(evs.len(), 3);
}
