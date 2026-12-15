use super::*;

fn make_test_shared(
    enabled: bool,
    focused_sid: u64,
    exceptions: &[&str],
) -> (Arc<TapShared>, Arc<Mutex<Vec<InterceptedShortcutEvent>>>) {
    let emitted = Arc::new(Mutex::new(Vec::<InterceptedShortcutEvent>::new()));
    let emitted_cb = Arc::clone(&emitted);
    let exc_set = exceptions
        .iter()
        .map(|s| normalize_shortcut_id(s))
        .collect();
    let shared = Arc::new(TapShared {
        stop: AtomicBool::new(false),
        tap_port: AtomicUsize::new(0),
        state: Mutex::new(TapState {
            enabled,
            focused_sid,
            suspended_sid: 0,
            owner_sid: 0,
            synthetic_mods_held: 0,
            active_swallowed_vks: Vec::new(),
            exceptions: exc_set,
        }),
        on_event: Arc::new(move |ev| {
            emitted_cb.lock().expect("emitted").push(ev);
        }),
    });
    (shared, emitted)
}

#[test]
fn normalize_and_classify_system_shortcuts_and_exception_inheritance() {
    assert_eq!(normalize_shortcut_id("⌘Tab"), "cmd+tab");
    assert_eq!(normalize_shortcut_id("Cmd + Shift + 4"), "shift+cmd+4");
    assert_eq!(normalize_shortcut_id("⌥⌘Esc"), "alt+cmd+esc");
    assert_eq!(normalize_shortcut_id("⌃Up"), "ctrl+up");
    assert_eq!(normalize_shortcut_id("⌘W"), "cmd+w");

    let cmd_flags = CGEventFlags::CGEventFlagCommand.bits();
    let (key, id) = classify_system_shortcut(0x30, cmd_flags).expect("Cmd+Tab");
    assert_eq!(key, Key::Tab);
    assert_eq!(id, "cmd+tab");

    let (_, sp) = classify_system_shortcut(0x31, cmd_flags).expect("Cmd+Space");
    assert_eq!(sp, "cmd+space");

    let (w_key, w_id) = classify_system_shortcut(0x0D, cmd_flags).expect("Cmd+W");
    assert_eq!(w_key, Key::W);
    assert_eq!(w_id, "cmd+w");

    // 反向/变体例外继承：勾选 cmd+tab 同时放行 shift+cmd+tab；cmd+h 放行 alt+cmd+h；cmd+` 放行 shift+cmd+`
    let exc: HashSet<String> = ["cmd+tab", "cmd+h", "cmd+`"]
        .into_iter()
        .map(String::from)
        .collect();
    assert!(is_shortcut_excepted(&exc, "cmd+tab"));
    assert!(is_shortcut_excepted(&exc, "shift+cmd+tab"));
    assert!(is_shortcut_excepted(&exc, "alt+cmd+h"));
    assert!(is_shortcut_excepted(&exc, "shift+cmd+`"));
    assert!(!is_shortcut_excepted(&exc, "cmd+q"));

    // 普通按键不应被识别为系统快捷键。
    assert!(classify_system_shortcut(0x31, 0).is_none());
}

#[test]
fn modifier_bits_match_rc_input_left_right_layout() {
    let lctrl = CGEventFlags::CGEventFlagControl.bits() | NX_DEVICELCTLKEYMASK;
    let lshift = CGEventFlags::CGEventFlagShift.bits() | NX_DEVICELSHIFTKEYMASK;
    let rcmd = CGEventFlags::CGEventFlagCommand.bits() | NX_DEVICERCMDKEYMASK;
    let ralt = CGEventFlags::CGEventFlagAlternate.bits() | NX_DEVICERALTKEYMASK;

    assert_eq!(modifier_bits_from_flags(lctrl), modifier_bits::LEFT_CTRL);
    assert_eq!(modifier_bits_from_flags(lshift), modifier_bits::LEFT_SHIFT);
    assert_eq!(modifier_bits_from_flags(rcmd), modifier_bits::RIGHT_GUI);
    assert_eq!(modifier_bits_from_flags(ralt), modifier_bits::RIGHT_ALT);
    assert_eq!(
        modifier_bits_from_flags(lctrl | rcmd),
        modifier_bits::LEFT_CTRL | modifier_bits::RIGHT_GUI
    );
    // 仅有通用位时回退左侧
    assert_eq!(
        modifier_bits_from_flags(CGEventFlags::CGEventFlagCommand.bits()),
        modifier_bits::LEFT_GUI
    );
}

#[test]
fn tap_disabled_callback_releases_swallowed_vks_and_synthetic_modifiers_in_order() {
    let (shared, emitted) = make_test_shared(true, 7, &[]);
    {
        let mut st = shared.state.lock().expect("state");
        st.owner_sid = 7;
        st.synthetic_mods_held = modifier_bits::LEFT_ALT | modifier_bits::LEFT_GUI;
        st.active_swallowed_vks.push(0x35); // Escape
    }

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
    {
        let st = shared.state.lock().expect("state");
        assert!(st.active_swallowed_vks.is_empty());
        assert_eq!(st.synthetic_mods_held, 0);
        assert_eq!(st.owner_sid, 0);
    }

    let evs = emitted.lock().expect("emitted");
    assert_eq!(evs.len(), 3, "应依次释放 1 个主键 + 2 个合成修饰键");
    // 1. 先释放被吞主键 Escape (Set-1 0x0001) 且精确归属 sid=7
    assert_eq!(evs[0].target_sid, 7);
    assert_eq!(evs[0].scancode, 0x0001);
    assert!(!evs[0].pressed);
    assert_eq!(
        evs[0].modifiers,
        modifier_bits::LEFT_ALT | modifier_bits::LEFT_GUI
    );
    // 2. 逆序释放 LeftMeta (0xE05B)，剩余 LeftAlt
    assert_eq!(evs[1].target_sid, 7);
    assert_eq!(evs[1].scancode, 0xE05B);
    assert!(!evs[1].pressed);
    assert_eq!(evs[1].modifiers, modifier_bits::LEFT_ALT);
    // 3. 释放 LeftAlt (0x0038)，剩余 0
    assert_eq!(evs[2].target_sid, 7);
    assert_eq!(evs[2].scancode, 0x0038);
    assert!(!evs[2].pressed);
    assert_eq!(evs[2].modifiers, 0);
    drop(evs);

    // 再次调用应幂等（零重复释放事件）
    {
        let mut st = shared.state.lock().expect("state");
        release_all_synthetic_locked(&mut st, shared.on_event.as_ref());
    }
    assert_eq!(emitted.lock().expect("emitted").len(), 3);
}

#[test]
fn right_command_shortcut_synthesizes_and_releases_right_gui_not_left_gui() {
    let (shared, emitted) = make_test_shared(true, 11, &[]);
    let rcmd_flags = CGEventFlags::CGEventFlagCommand.bits() | NX_DEVICERCMDKEYMASK;

    assert!(
        handle_tap_input_event(&shared, K_CG_EVENT_KEY_DOWN, 0x30, rcmd_flags),
        "右 Cmd+Tab 必须被拦截"
    );
    // 模拟未松开按键直接失焦
    let tap = SystemShortcutTap {
        shared: Arc::clone(&shared),
        thread: None,
    };
    tap.clear_focused_session_if_sid(11);

    let evs = emitted.lock().expect("emitted");
    assert_eq!(evs.len(), 4);
    assert_eq!(
        (evs[0].target_sid, evs[0].scancode, evs[0].pressed),
        (11, 0xE05C, true),
        "必须合成 RightCommand(0xE05C) 而非 LeftCommand(0xE05B)"
    );
    assert_eq!(
        (evs[1].target_sid, evs[1].scancode, evs[1].pressed),
        (11, 0x000F, true)
    );
    assert_eq!(
        (evs[2].target_sid, evs[2].scancode, evs[2].pressed),
        (11, 0x000F, false)
    );
    assert_eq!(
        (evs[3].target_sid, evs[3].scancode, evs[3].pressed),
        (11, 0xE05C, false)
    );
}

#[test]
fn multi_session_focus_switch_releases_old_owner_without_cross_talk() {
    let (shared, emitted) = make_test_shared(true, 1, &[]);
    let tap = SystemShortcutTap {
        shared: Arc::clone(&shared),
        thread: None,
    };
    let lcmd_flags = CGEventFlags::CGEventFlagCommand.bits() | NX_DEVICELCMDKEYMASK;

    // 1. 会话 1 按下 Cmd+Tab
    assert!(handle_tap_input_event(
        &shared,
        K_CG_EVENT_KEY_DOWN,
        0x30,
        lcmd_flags
    ));

    // 2. 会话 2 抢先获焦（早于会话 1 的 Focused(false)）
    tap.set_focused_session(2);

    // 3. 会话 1 迟到的失焦回调不得清掉会话 2 的焦点
    tap.clear_focused_session_if_sid(1);
    assert_eq!(shared.state.lock().expect("state").focused_sid, 2);

    // 4. 用户物理松开 Tab 与 Cmd：不再有残留吞键，绝不串台发给会话 2
    assert!(
        !handle_tap_input_event(&shared, K_CG_EVENT_KEY_UP, 0x30, lcmd_flags),
        "原吞键已释放，物理松键不再误吞"
    );
    assert!(!handle_tap_input_event(
        &shared,
        K_CG_EVENT_FLAGS_CHANGED,
        0,
        0
    ));

    let evs = emitted.lock().expect("emitted");
    assert_eq!(evs.len(), 4, "会话 2 绝不能收到任何属于会话 1 的串台松键");
    assert!(
        evs.iter().all(|e| e.target_sid == 1),
        "全部按下与释放事件都必须严格发给原归属会话 1"
    );
    assert_eq!(
        (
            evs[2].scancode,
            evs[2].pressed,
            evs[3].scancode,
            evs[3].pressed
        ),
        (0x000F, false, 0xE05B, false)
    );
}

#[test]
fn overlay_suspend_releases_owner_and_pauses_interception_until_resumed() {
    let (shared, emitted) = make_test_shared(true, 5, &[]);
    let tap = SystemShortcutTap {
        shared: Arc::clone(&shared),
        thread: None,
    };
    let lcmd_flags = CGEventFlags::CGEventFlagCommand.bits() | NX_DEVICELCMDKEYMASK;

    assert!(handle_tap_input_event(
        &shared,
        K_CG_EVENT_KEY_DOWN,
        0x31, // Cmd+Space
        lcmd_flags
    ));
    // 打开弹窗/输入框：立即释放会话 5 的残留合成键并暂停拦截
    tap.set_overlay_suspended(5, true);
    assert_eq!(emitted.lock().expect("emitted").len(), 4);
    assert!(
        !handle_tap_input_event(&shared, K_CG_EVENT_KEY_DOWN, 0x30, lcmd_flags),
        "弹窗打开期间系统快捷键必须原样放行本机"
    );

    // 关闭弹窗后恢复拦截
    tap.set_overlay_suspended(5, false);
    assert!(handle_tap_input_event(
        &shared,
        K_CG_EVENT_KEY_DOWN,
        0x30,
        lcmd_flags
    ));
    tap.release_for_session(5);

    let evs = emitted.lock().expect("emitted");
    assert_eq!(evs.len(), 8);
    assert!(evs.iter().all(|e| e.target_sid == 5));
}

#[test]
fn concurrent_keydown_and_focus_loss_never_leaves_orphan_or_out_of_order_events() {
    let (shared, emitted) = make_test_shared(true, 9, &[]);
    let lcmd_flags = CGEventFlags::CGEventFlagCommand.bits() | NX_DEVICELCMDKEYMASK;

    let shared_worker = Arc::clone(&shared);
    let worker = thread::spawn(move || {
        for _ in 0..200 {
            let _ = handle_tap_input_event(&shared_worker, K_CG_EVENT_KEY_DOWN, 0x30, lcmd_flags);
            let _ = handle_tap_input_event(&shared_worker, K_CG_EVENT_KEY_UP, 0x30, lcmd_flags);
            let _ = handle_tap_input_event(&shared_worker, K_CG_EVENT_FLAGS_CHANGED, 0, 0);
        }
    });

    let tap = SystemShortcutTap {
        shared: Arc::clone(&shared),
        thread: None,
    };
    for i in 0..200 {
        tap.set_focused_session(if i % 2 == 0 { 0 } else { 9 });
    }
    worker.join().expect("worker join");
    tap.set_focused_session(0);

    // 验证全序列严格成对、无先松后按、无孤儿残留
    let evs = emitted.lock().expect("emitted");
    let mut held: HashSet<u16> = HashSet::new();
    for ev in evs.iter() {
        assert_eq!(ev.target_sid, 9);
        if ev.pressed {
            held.insert(ev.scancode);
        } else {
            assert!(
                held.remove(&ev.scancode),
                "发现未先按下就收到的乱序松键: scancode=0x{:04X}",
                ev.scancode
            );
        }
    }
    assert!(held.is_empty(), "结束后存在未配对释放的孤儿按键: {held:?}");
}
