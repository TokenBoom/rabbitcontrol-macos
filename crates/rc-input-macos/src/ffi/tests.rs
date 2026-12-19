use super::*;

/// 行单位滚轮事件的**tap 侧读回对称性**（离线，无需授权——构造
/// CGEvent 不需要辅助功能，只有 post 需要）：
///
/// 注入侧 `new_line_scroll_event` 构造的事件，用捕获侧 tap 实际读取
/// 的同一对字段（`SCROLL_WHEEL_EVENT_DELTA_AXIS_1/2`，见 `ffi::tap`
/// 的 `extract_raw`）读回，数值必须**逐值相等**——这是 macOS↔macOS
/// 滚轮回环对称的机制级锁定。
///
/// 选 delta=3（垂直）/-2 与 2（水平）不是随意值：本机实测 PIXEL 单位
/// 构造同值事件时系统按 ~10px/行换算，AXIS_1 只能读回 1（10× 缩水），
/// 因此若有人把单位改回 PIXEL，本测试当场爆。3/±2 的典型值域正来自
/// 审计问题原文（「典型 ±1..±3」）。
#[test]
fn line_scroll_event_roundtrips_tap_fields() {
    let source =
        CGEventSource::new(CGEventSourceStateID::HIDSystemState).expect("构造事件源无需授权");

    // 垂直：wheel1 = dy（向上为正，与 tap 读回的 AXIS_1 同符号同值）
    let v = new_line_scroll_event(source.clone(), 0, 3).expect("line scroll event");
    assert_eq!(
        v.get_integer_value_field(EventField::SCROLL_WHEEL_EVENT_DELTA_AXIS_1),
        3,
        "垂直 3 行注入，tap 侧 AXIS_1 必须读回 3"
    );
    assert_eq!(
        v.get_integer_value_field(EventField::SCROLL_WHEEL_EVENT_DELTA_AXIS_2),
        0
    );

    // 垂直向下 -2 行
    let vd = new_line_scroll_event(source.clone(), 0, -2).expect("line scroll event");
    assert_eq!(
        vd.get_integer_value_field(EventField::SCROLL_WHEEL_EVENT_DELTA_AXIS_1),
        -2
    );

    // 水平：wheel2 = dx（向左为正；桥接层已把 rc 的向右为正翻成 dx 负）
    let h = new_line_scroll_event(source, -2, 0).expect("line scroll event");
    assert_eq!(
        h.get_integer_value_field(EventField::SCROLL_WHEEL_EVENT_DELTA_AXIS_2),
        -2,
        "水平 dx=-2（rc 向右 2 行）注入，tap 侧 AXIS_2 必须读回 -2"
    );
    assert_eq!(
        h.get_integer_value_field(EventField::SCROLL_WHEEL_EVENT_DELTA_AXIS_1),
        0
    );
}

/// 像素单位连续滚轮事件构造级验证：`kCGScrollWheelEventIsContinuous == 1` 且
/// `POINT_DELTA_AXIS_1/2` 准确记录 `dy`/`dx` 符号与数值。
#[test]
fn pixel_scroll_event_sets_continuous_and_point_deltas() {
    let source =
        CGEventSource::new(CGEventSourceStateID::HIDSystemState).expect("构造事件源无需授权");
    let ev = new_pixel_scroll_event(source, -12, 5).expect("pixel scroll event");
    assert_eq!(
        ev.get_integer_value_field(EventField::SCROLL_WHEEL_EVENT_IS_CONTINUOUS),
        1,
        "像素滚轮必须置 kCGScrollWheelEventIsContinuous = 1"
    );
    assert_eq!(
        ev.get_integer_value_field(EventField::SCROLL_WHEEL_EVENT_POINT_DELTA_AXIS_1),
        -12
    );
    assert_eq!(
        ev.get_integer_value_field(EventField::SCROLL_WHEEL_EVENT_POINT_DELTA_AXIS_2),
        5
    );

    let mut poster =
        CgPoster::with_caps_lock_backend(Box::new(caps_lock::FakeCapsLockBackend::new(false)))
            .expect("Private CGEventSource 无需辅助功能权限");
    poster
        .build_cg_event(&PlannedEvent::Key {
            keycode: 55, // LeftCommand down
            pressed: true,
        })
        .unwrap()
        .expect("modifier event");
    let built = poster
        .build_cg_event(&PlannedEvent::PixelScroll { dx: -4, dy: 9 })
        .unwrap()
        .expect("pixel scroll event");
    assert_eq!(
        built.get_integer_value_field(EventField::SCROLL_WHEEL_EVENT_IS_CONTINUOUS),
        1
    );
    assert_eq!(
        built.get_integer_value_field(EventField::SCROLL_WHEEL_EVENT_POINT_DELTA_AXIS_1),
        9
    );
    assert_eq!(
        built.get_integer_value_field(EventField::SCROLL_WHEEL_EVENT_POINT_DELTA_AXIS_2),
        -4
    );
    let lcmd = CGEventFlags::CGEventFlagCommand.bits() | NX_DEVICELCMDKEYMASK;
    assert_eq!(built.get_flags().bits() & TRACKED_MODIFIER_MASK, lcmd);
}

#[test]
fn click_tracker_handles_multi_click_drag_and_independent_right_button() {
    let mut tracker = ClickTracker::new();
    assert_eq!(tracker.drag_button(), None);

    // 单击 -> 双击 -> 三击 -> 封顶 3
    assert_eq!(
        tracker.on_down(PointerButtonKind::Left, 100_000, 50.0, 60.0),
        1
    );
    assert_eq!(tracker.drag_button(), Some(PointerButtonKind::Left));
    assert_eq!(tracker.on_up(PointerButtonKind::Left), 1);
    assert_eq!(tracker.drag_button(), None);

    assert_eq!(
        tracker.on_down(PointerButtonKind::Left, 300_000, 51.0, 61.0),
        2
    );
    assert_eq!(tracker.on_up(PointerButtonKind::Left), 2);

    assert_eq!(
        tracker.on_down(PointerButtonKind::Left, 450_000, 51.5, 61.5),
        3
    );
    assert_eq!(tracker.on_up(PointerButtonKind::Left), 3);

    // 超过 500ms 重置为 1
    assert_eq!(
        tracker.on_down(PointerButtonKind::Left, 1_100_000, 51.5, 61.5),
        1
    );
    assert_eq!(tracker.on_up(PointerButtonKind::Left), 1);

    // 移动超过 4pt (10pt) 重置为 1
    assert_eq!(
        tracker.on_down(PointerButtonKind::Left, 1_200_000, 61.5, 61.5),
        1
    );
    assert_eq!(tracker.on_up(PointerButtonKind::Left), 1);

    // 右键独立连击计数 + 优先级 Left > Right > Middle
    assert_eq!(
        tracker.on_down(PointerButtonKind::Right, 1_250_000, 10.0, 10.0),
        1
    );
    assert_eq!(tracker.drag_button(), Some(PointerButtonKind::Right));
    assert_eq!(
        tracker.on_down(PointerButtonKind::Left, 2_000_000, 10.0, 10.0),
        1
    );
    assert_eq!(tracker.drag_button(), Some(PointerButtonKind::Left));
    assert_eq!(tracker.on_up(PointerButtonKind::Left), 1);
    assert_eq!(tracker.drag_button(), Some(PointerButtonKind::Right));
    assert_eq!(tracker.on_up(PointerButtonKind::Right), 1);
    assert_eq!(tracker.drag_button(), None);
    assert_eq!(
        tracker.on_down(PointerButtonKind::Right, 1_400_000, 11.0, 11.0),
        2
    );
    assert_eq!(tracker.on_up(PointerButtonKind::Right), 2);

    // 侧键 X1 / X2 的按下、拖拽、按住追踪与抬起（支持 release_all_held）
    assert_eq!(
        tracker.on_down(PointerButtonKind::X2, 2_100_000, 20.0, 20.0),
        1
    );
    assert_eq!(tracker.drag_button(), Some(PointerButtonKind::X2));
    assert_eq!(
        tracker.on_down(PointerButtonKind::X1, 2_150_000, 20.0, 20.0),
        1
    );
    assert_eq!(tracker.drag_button(), Some(PointerButtonKind::X1));
    assert_eq!(
        tracker.held_buttons(),
        vec![PointerButtonKind::X1, PointerButtonKind::X2]
    );
    assert_eq!(tracker.on_up(PointerButtonKind::X1), 1);
    assert_eq!(tracker.on_up(PointerButtonKind::X2), 1);
    assert!(tracker.is_empty());
    assert_eq!(
        pointer_other_button_number(PointerButtonKind::Middle),
        Some(2)
    );
    assert_eq!(pointer_other_button_number(PointerButtonKind::X1), Some(3));
    assert_eq!(pointer_other_button_number(PointerButtonKind::X2), Some(4));
}

#[test]
fn modifier_tracker_maps_all_eight_modifier_keycodes() {
    let cases: &[(u16, u64)] = &[
        (
            56, // LeftShift (0x38)
            CGEventFlags::CGEventFlagShift.bits() | NX_DEVICELSHIFTKEYMASK,
        ),
        (
            60, // RightShift (0x3C)
            CGEventFlags::CGEventFlagShift.bits() | NX_DEVICERSHIFTKEYMASK,
        ),
        (
            59, // LeftControl (0x3B)
            CGEventFlags::CGEventFlagControl.bits() | NX_DEVICELCTLKEYMASK,
        ),
        (
            62, // RightControl (0x3E)
            CGEventFlags::CGEventFlagControl.bits() | NX_DEVICERCTLKEYMASK,
        ),
        (
            58, // LeftOption (0x3A)
            CGEventFlags::CGEventFlagAlternate.bits() | NX_DEVICELALTKEYMASK,
        ),
        (
            61, // RightOption (0x3D)
            CGEventFlags::CGEventFlagAlternate.bits() | NX_DEVICERALTKEYMASK,
        ),
        (
            55, // LeftCommand (0x37)
            CGEventFlags::CGEventFlagCommand.bits() | NX_DEVICELCMDKEYMASK,
        ),
        (
            54, // RightCommand (0x36)
            CGEventFlags::CGEventFlagCommand.bits() | NX_DEVICERCMDKEYMASK,
        ),
    ];

    for &(keycode, expected_flags) in cases {
        let mut tracker = ModifierTracker::new();
        assert!(tracker.is_empty());
        assert_eq!(tracker.update(keycode, true), Some(expected_flags));
        assert_eq!(tracker.cg_flags(), expected_flags);
        assert!(!tracker.is_empty());
        assert_eq!(tracker.update(keycode, false), Some(0));
        assert_eq!(tracker.cg_flags(), 0);
        assert!(tracker.is_empty());
    }

    // 非修饰键（A / Escape / CapsLock / Fn）不得被 ModifierTracker 吞为 FlagsChanged
    let mut tracker = ModifierTracker::new();
    for non_mod in [0x00u16, 0x35, 0x39, 0x3F] {
        assert_eq!(tracker.update(non_mod, true), None);
        assert_eq!(tracker.update(non_mod, false), None);
    }
    assert!(tracker.is_empty());
}

#[test]
fn modifier_tracker_handles_left_right_same_family_and_option_shift_chords() {
    let mut tracker = ModifierTracker::new();
    let lshift = CGEventFlags::CGEventFlagShift.bits() | NX_DEVICELSHIFTKEYMASK;
    let rshift = CGEventFlags::CGEventFlagShift.bits() | NX_DEVICERSHIFTKEYMASK;
    let lopt = CGEventFlags::CGEventFlagAlternate.bits() | NX_DEVICELALTKEYMASK;

    // 同时按住左右 Shift：松开左侧时通用 Shift 位必须仍由右侧维持
    assert_eq!(tracker.update(56, true), Some(lshift));
    assert_eq!(tracker.update(60, true), Some(lshift | rshift));
    assert_eq!(tracker.update(56, false), Some(rshift));
    assert!(!tracker.is_empty());
    assert_eq!(tracker.update(60, false), Some(0));
    assert!(tracker.is_empty());

    // Option + Shift 组合（S13 场景）+ 幂等重复按下/释放 + 干净归零
    assert_eq!(tracker.update(58, true), Some(lopt));
    assert_eq!(tracker.update(58, true), Some(lopt));
    assert_eq!(tracker.update(56, true), Some(lopt | lshift));
    assert_eq!(tracker.update(56, false), Some(lopt));
    assert_eq!(tracker.update(56, false), Some(lopt));
    assert_eq!(tracker.update(58, false), Some(0));
    assert!(tracker.is_empty());
}

#[test]
fn cg_poster_builds_flags_changed_chords_and_resets_to_zero() {
    let mut poster =
        CgPoster::with_caps_lock_backend(Box::new(caps_lock::FakeCapsLockBackend::new(false)))
            .expect("Private CGEventSource 无需辅助功能权限");
    let lopt = CGEventFlags::CGEventFlagAlternate.bits() | NX_DEVICELALTKEYMASK;
    let lshift = CGEventFlags::CGEventFlagShift.bits() | NX_DEVICELSHIFTKEYMASK;
    let chord = lopt | lshift;

    // 1. 初始非修饰键无残留修饰位（即使宿主 HIDSystemState 存在历史粘连）
    let plain_a = poster
        .build_cg_event(&PlannedEvent::Key {
            keycode: 0x00,
            pressed: true,
        })
        .unwrap()
        .expect("KeyA event");
    assert_eq!(plain_a.get_type() as u32, CGEventType::KeyDown as u32);
    assert_eq!(plain_a.get_flags().bits() & MANAGED_FLAGS_MASK, 0);

    // 2. Option + Shift 按下：产生 FlagsChanged 且累积掩码准确
    let opt_down = poster
        .build_cg_event(&PlannedEvent::Key {
            keycode: 58,
            pressed: true,
        })
        .unwrap()
        .expect("opt down");
    assert_eq!(opt_down.get_type() as u32, CGEventType::FlagsChanged as u32);
    assert_eq!(
        opt_down.get_integer_value_field(EventField::KEYBOARD_EVENT_KEYCODE),
        58
    );
    assert_eq!(opt_down.get_flags().bits() & TRACKED_MODIFIER_MASK, lopt);

    let shift_down = poster
        .build_cg_event(&PlannedEvent::Key {
            keycode: 56,
            pressed: true,
        })
        .unwrap()
        .expect("shift down");
    assert_eq!(
        shift_down.get_type() as u32,
        CGEventType::FlagsChanged as u32
    );
    assert_eq!(shift_down.get_flags().bits() & TRACKED_MODIFIER_MASK, chord);

    // 3. 组合键期间普通键（A）和方向键（ArrowUp）均携带完整 Option+Shift 掩码，
    //    且 ArrowUp 保留 NumericPad / SecondaryFn 标志。
    let chord_a = poster
        .build_cg_event(&PlannedEvent::Key {
            keycode: 0x00,
            pressed: true,
        })
        .unwrap()
        .expect("chord A");
    assert_eq!(chord_a.get_type() as u32, CGEventType::KeyDown as u32);
    assert_eq!(chord_a.get_flags().bits() & TRACKED_MODIFIER_MASK, chord);

    let chord_up = poster
        .build_cg_event(&PlannedEvent::Key {
            keycode: 0x7E,
            pressed: true,
        })
        .unwrap()
        .expect("chord Up");
    assert_eq!(chord_up.get_flags().bits() & TRACKED_MODIFIER_MASK, chord);
    assert!(chord_up
        .get_flags()
        .contains(CGEventFlags::CGEventFlagNumericPad | CGEventFlags::CGEventFlagSecondaryFn));

    // 4. 逐一松开后修饰位必须干净归零
    let shift_up = poster
        .build_cg_event(&PlannedEvent::Key {
            keycode: 56,
            pressed: false,
        })
        .unwrap()
        .expect("shift up");
    assert_eq!(shift_up.get_type() as u32, CGEventType::FlagsChanged as u32);
    assert_eq!(shift_up.get_flags().bits() & TRACKED_MODIFIER_MASK, lopt);

    let opt_up = poster
        .build_cg_event(&PlannedEvent::Key {
            keycode: 58,
            pressed: false,
        })
        .unwrap()
        .expect("opt up");
    assert_eq!(opt_up.get_type() as u32, CGEventType::FlagsChanged as u32);
    assert_eq!(opt_up.get_flags().bits() & TRACKED_MODIFIER_MASK, 0);

    let after_a = poster
        .build_cg_event(&PlannedEvent::Key {
            keycode: 0x00,
            pressed: true,
        })
        .unwrap()
        .expect("after A");
    assert_eq!(after_a.get_flags().bits() & TRACKED_MODIFIER_MASK, 0);
    assert!(poster.modifiers.is_empty());
}

#[test]
fn cg_poster_carries_modifiers_on_mouse_and_scroll_events() {
    let mut poster =
        CgPoster::with_caps_lock_backend(Box::new(caps_lock::FakeCapsLockBackend::new(false)))
            .expect("Private CGEventSource 无需辅助功能权限");
    let lcmd = CGEventFlags::CGEventFlagCommand.bits() | NX_DEVICELCMDKEYMASK;

    poster
        .build_cg_event(&PlannedEvent::Key {
            keycode: 55, // LeftCommand down
            pressed: true,
        })
        .unwrap()
        .expect("cmd down");

    let mv = poster
        .build_cg_event(&PlannedEvent::Mouse {
            kind: PlannedMouseKind::Moved,
            button: PointerButtonKind::Left,
            x: 100.0,
            y: 200.0,
        })
        .unwrap()
        .expect("move");
    assert_eq!(mv.get_flags().bits() & TRACKED_MODIFIER_MASK, lcmd);

    let down = poster
        .build_cg_event(&PlannedEvent::Mouse {
            kind: PlannedMouseKind::Down,
            button: PointerButtonKind::Left,
            x: 100.0,
            y: 200.0,
        })
        .unwrap()
        .expect("down");
    assert_eq!(down.get_flags().bits() & TRACKED_MODIFIER_MASK, lcmd);

    let drag = poster
        .build_cg_event(&PlannedEvent::Mouse {
            kind: PlannedMouseKind::Moved,
            button: PointerButtonKind::Left,
            x: 120.0,
            y: 220.0,
        })
        .unwrap()
        .expect("drag");
    assert_eq!(drag.get_type() as u32, CGEventType::LeftMouseDragged as u32);
    assert_eq!(drag.get_flags().bits() & TRACKED_MODIFIER_MASK, lcmd);

    let up = poster
        .build_cg_event(&PlannedEvent::Mouse {
            kind: PlannedMouseKind::Up,
            button: PointerButtonKind::Left,
            x: 120.0,
            y: 220.0,
        })
        .unwrap()
        .expect("up");
    assert_eq!(up.get_flags().bits() & TRACKED_MODIFIER_MASK, lcmd);

    let scroll = poster
        .build_cg_event(&PlannedEvent::Scroll { dx: 0, dy: 2 })
        .unwrap()
        .expect("scroll");
    assert_eq!(scroll.get_flags().bits() & TRACKED_MODIFIER_MASK, lcmd);

    // 释放 Command 后鼠标事件不再携带修饰位
    poster
        .build_cg_event(&PlannedEvent::Key {
            keycode: 55,
            pressed: false,
        })
        .unwrap()
        .expect("cmd up");
    let plain_move = poster
        .build_cg_event(&PlannedEvent::Mouse {
            kind: PlannedMouseKind::Moved,
            button: PointerButtonKind::Left,
            x: 130.0,
            y: 230.0,
        })
        .unwrap()
        .expect("plain move");
    assert_eq!(plain_move.get_flags().bits() & TRACKED_MODIFIER_MASK, 0);
    assert!(poster.modifiers.is_empty());
}

#[test]
fn cg_poster_drop_release_events_clears_held_modifiers() {
    let mut poster =
        CgPoster::with_caps_lock_backend(Box::new(caps_lock::FakeCapsLockBackend::new(false)))
            .expect("Private CGEventSource 无需辅助功能权限");
    // 模拟未配对释放即断开连接：LeftShift + LeftOption + RightCommand 仍按住
    for kc in [56u16, 58, 54] {
        poster
            .build_cg_event(&PlannedEvent::Key {
                keycode: kc,
                pressed: true,
            })
            .unwrap()
            .expect("mod down");
    }
    assert!(!poster.modifiers.is_empty());

    let releases = poster.drain_drop_release_events().unwrap();
    assert_eq!(releases.len(), 3);
    for ev in &releases {
        assert_eq!(ev.get_type() as u32, CGEventType::FlagsChanged as u32);
    }
    // 按 MODIFIER_SPECS 顺序依次释放 LeftShift(56) -> LeftOption(58) -> RightCommand(54)
    assert_eq!(
        releases[0].get_integer_value_field(EventField::KEYBOARD_EVENT_KEYCODE),
        56
    );
    assert_eq!(
        releases[1].get_integer_value_field(EventField::KEYBOARD_EVENT_KEYCODE),
        58
    );
    assert_eq!(
        releases[2].get_integer_value_field(EventField::KEYBOARD_EVENT_KEYCODE),
        54
    );
    assert_eq!(
        releases[2].get_flags().bits() & TRACKED_MODIFIER_MASK,
        0,
        "最后一条释放事件必须将所有修饰位清零"
    );
    assert!(poster.modifiers.is_empty());
    assert!(poster.drain_drop_release_events().unwrap().is_empty());
}

#[test]
fn cg_poster_drag_sets_delta_event_number_and_click_state() {
    use foreign_types::ForeignType;
    let mut poster =
        CgPoster::with_caps_lock_backend(Box::new(caps_lock::FakeCapsLockBackend::new(false)))
            .expect("Private CGEventSource 无需辅助功能权限");
    // SAFETY: `poster.source` 存活且有效，只读查询抑制间隔。
    let suppression = unsafe {
        raw::CGEventSourceGetLocalEventsSuppressionInterval(poster.source.as_ptr().cast())
    };
    assert_eq!(
        suppression, 0.0,
        "local events suppression interval must be 0.0s"
    );
    // 先移动至起点，再执行双击后拖拽（验证 event_number 贯通、delta_x/y 准确、click_state 保留为 2）
    let mv0 = poster
        .build_cg_event(&PlannedEvent::Mouse {
            kind: PlannedMouseKind::Moved,
            button: PointerButtonKind::Left,
            x: 100.0,
            y: 200.0,
        })
        .unwrap()
        .expect("mv0");
    assert_eq!(
        mv0.get_integer_value_field(EventField::MOUSE_EVENT_DELTA_X),
        0
    );
    assert_eq!(
        mv0.get_integer_value_field(EventField::MOUSE_EVENT_DELTA_Y),
        0
    );

    let down1 = poster
        .build_cg_event(&PlannedEvent::Mouse {
            kind: PlannedMouseKind::Down,
            button: PointerButtonKind::Left,
            x: 100.0,
            y: 200.0,
        })
        .unwrap()
        .expect("down1");
    let num1 = down1.get_integer_value_field(EventField::MOUSE_EVENT_NUMBER);
    assert!(num1 > 0);
    let up1 = poster
        .build_cg_event(&PlannedEvent::Mouse {
            kind: PlannedMouseKind::Up,
            button: PointerButtonKind::Left,
            x: 100.0,
            y: 200.0,
        })
        .unwrap()
        .expect("up1");
    assert_eq!(
        up1.get_integer_value_field(EventField::MOUSE_EVENT_NUMBER),
        num1
    );

    let down2 = poster
        .build_cg_event(&PlannedEvent::Mouse {
            kind: PlannedMouseKind::Down,
            button: PointerButtonKind::Left,
            x: 101.0,
            y: 201.0,
        })
        .unwrap()
        .expect("down2");
    let num2 = down2.get_integer_value_field(EventField::MOUSE_EVENT_NUMBER);
    assert_eq!(num2, num1 + 1);
    assert_eq!(
        down2.get_integer_value_field(EventField::MOUSE_EVENT_CLICK_STATE),
        2
    );

    let drag = poster
        .build_cg_event(&PlannedEvent::Mouse {
            kind: PlannedMouseKind::Moved,
            button: PointerButtonKind::Left,
            x: 126.0,
            y: 215.0,
        })
        .unwrap()
        .expect("drag");
    assert_eq!(drag.get_type() as u32, CGEventType::LeftMouseDragged as u32);
    assert_eq!(
        drag.get_integer_value_field(EventField::MOUSE_EVENT_NUMBER),
        num2
    );
    assert_eq!(
        drag.get_integer_value_field(EventField::MOUSE_EVENT_CLICK_STATE),
        2
    );
    assert_eq!(
        drag.get_integer_value_field(EventField::MOUSE_EVENT_DELTA_X),
        25
    );
    assert_eq!(
        drag.get_integer_value_field(EventField::MOUSE_EVENT_DELTA_Y),
        14
    );

    let up2 = poster
        .build_cg_event(&PlannedEvent::Mouse {
            kind: PlannedMouseKind::Up,
            button: PointerButtonKind::Left,
            x: 126.0,
            y: 215.0,
        })
        .unwrap()
        .expect("up2");
    assert_eq!(
        up2.get_integer_value_field(EventField::MOUSE_EVENT_NUMBER),
        num2
    );
    assert_eq!(
        up2.get_integer_value_field(EventField::MOUSE_EVENT_CLICK_STATE),
        2
    );

    // 亚像素慢速移动（每步 0.35pt，累计 10 步 = +3.5pt）：量化累计 delta 之和必须等于总位移（4pt），不得每步四舍五入归零。
    let mut sum_dx = 0i64;
    for step in 1..=10 {
        let ev = poster
            .build_cg_event(&PlannedEvent::Mouse {
                kind: PlannedMouseKind::Moved,
                button: PointerButtonKind::Left,
                x: 126.0 + (step as f64) * 0.35,
                y: 215.0,
            })
            .unwrap()
            .expect("step move");
        sum_dx += ev.get_integer_value_field(EventField::MOUSE_EVENT_DELTA_X);
    }
    assert_eq!(
        sum_dx, 4,
        "sub-pixel slow drag deltas must accumulate without drift"
    );
}

#[test]
fn cg_poster_caps_lock_edge_toggle_alpha_shift_sync_fallback_and_forced_off() {
    let alpha = CGEventFlags::CGEventFlagAlphaShift.bits();
    let backend = caps_lock::FakeCapsLockBackend::new(false);
    let mut poster = CgPoster::with_caps_lock_backend(Box::new(backend.clone())).expect("poster");

    // 1) 初始关闭：KeyA 不带 AlphaShift
    let a0 = poster
        .build_cg_event(&PlannedEvent::Key {
            keycode: 0x00,
            pressed: true,
        })
        .unwrap()
        .expect("a0");
    assert_eq!(a0.get_flags().bits() & alpha, 0);

    // 2) CapsLock(0x39) pressed=false 必须幂等 no-op，绝不写硬件
    assert!(poster
        .build_cg_event(&PlannedEvent::Key {
            keycode: KVK_CAPS_LOCK,
            pressed: false,
        })
        .unwrap()
        .is_none());
    assert!(backend.set_calls().is_empty());

    // 3) CapsLock(0x39) pressed=true 翻转 false -> true，IOKit 成功返回 Ok(None)，后续 KeyA 立即带 AlphaShift
    assert!(poster
        .build_cg_event(&PlannedEvent::Key {
            keycode: KVK_CAPS_LOCK,
            pressed: true,
        })
        .unwrap()
        .is_none());
    assert_eq!(backend.set_calls(), vec![true]);
    let a1 = poster
        .build_cg_event(&PlannedEvent::Key {
            keycode: 0x00,
            pressed: true,
        })
        .unwrap()
        .expect("a1");
    assert_eq!(a1.get_flags().bits() & alpha, alpha);

    // 4) 50ms 稳定窗内即使外部 HID 仍滞后报告 false，KeyA 仍保持 authoritatively ON（抗 1-5ms 内核滞后）
    backend.set_external(false);
    let a_settled = poster
        .build_cg_event(&PlannedEvent::Key {
            keycode: 0x00,
            pressed: true,
        })
        .unwrap()
        .expect("a_settled");
    assert_eq!(a_settled.get_flags().bits() & alpha, alpha);

    // 5) 幂等 sync_caps_lock_state：目标等于当前态时不重复写硬件；目标不同时精确写一次
    assert!(poster.sync_caps_lock_state(Some(true)).unwrap());
    assert_eq!(backend.set_calls(), vec![true]);
    assert!(!poster.sync_caps_lock_state(Some(false)).unwrap());
    assert_eq!(backend.set_calls(), vec![true, false]);

    // 6) Drop 释放按住的普通键与瞬时修饰键时绝不重置 CapsLock（KeyA 此前按下未松，先放 KeyA 再放 LeftShift）
    assert!(poster.sync_caps_lock_state(Some(true)).unwrap());
    poster
        .build_cg_event(&PlannedEvent::Key {
            keycode: 56, // LeftShift
            pressed: true,
        })
        .unwrap()
        .expect("shift");
    let releases = poster.drain_drop_release_events().unwrap();
    assert_eq!(releases.len(), 2);
    assert_eq!(releases[0].get_type() as u32, CGEventType::KeyUp as u32);
    assert_eq!(
        releases[0].get_integer_value_field(EventField::KEYBOARD_EVENT_KEYCODE),
        0x00
    );
    assert_eq!(releases[0].get_flags().bits() & alpha, alpha);
    assert_eq!(
        releases[1].get_type() as u32,
        CGEventType::FlagsChanged as u32
    );
    assert_eq!(releases[1].get_flags().bits() & TRACKED_MODIFIER_MASK, 0);
    assert_eq!(releases[1].get_flags().bits() & alpha, alpha);
    assert!(backend.state());

    // 7) IOKit 写失败时降级发出 FlagsChanged(0x39) 并更新软件 AlphaShift，不崩溃
    let fail_backend = caps_lock::FakeCapsLockBackend::failing(false);
    let mut fail_poster =
        CgPoster::with_caps_lock_backend(Box::new(fail_backend.clone())).expect("fail poster");
    let fb_ev = fail_poster
        .build_cg_event(&PlannedEvent::Key {
            keycode: KVK_CAPS_LOCK,
            pressed: true,
        })
        .unwrap()
        .expect("fallback FlagsChanged(0x39)");
    assert_eq!(fb_ev.get_type() as u32, CGEventType::FlagsChanged as u32);
    assert_eq!(
        fb_ev.get_integer_value_field(EventField::KEYBOARD_EVENT_KEYCODE),
        i64::from(KVK_CAPS_LOCK)
    );
    assert_eq!(fb_ev.get_flags().bits() & alpha, alpha);

    // 8) 锁屏解锁模式 force_alpha_shift_off=true：即使外部硬件为 true，KeyA 恒为 AlphaShift = 0
    let locked_backend = caps_lock::FakeCapsLockBackend::new(true);
    let mut unlock_poster = CgPoster::with_caps_lock_backend_inner(Box::new(locked_backend), true)
        .expect("unlock poster");
    let pw_a = unlock_poster
        .build_cg_event(&PlannedEvent::Key {
            keycode: 0x00,
            pressed: true,
        })
        .unwrap()
        .expect("pw_a");
    assert_eq!(pw_a.get_flags().bits() & alpha, 0);
}

#[test]
fn cg_poster_drain_releases_mouse_normal_keys_and_modifiers_in_order() {
    let mut poster =
        CgPoster::with_caps_lock_backend(Box::new(caps_lock::FakeCapsLockBackend::new(false)))
            .expect("poster");

    // 按住 LeftCommand + RightShift + Tab + KeyA + 鼠标左键
    poster
        .build_cg_event(&PlannedEvent::Key {
            keycode: 55, // LeftCommand
            pressed: true,
        })
        .unwrap();
    poster
        .build_cg_event(&PlannedEvent::Key {
            keycode: 60, // RightShift
            pressed: true,
        })
        .unwrap();
    poster
        .build_cg_event(&PlannedEvent::Key {
            keycode: 0x30, // Tab
            pressed: true,
        })
        .unwrap();
    poster
        .build_cg_event(&PlannedEvent::Key {
            keycode: 0x00, // KeyA
            pressed: true,
        })
        .unwrap();
    poster
        .build_cg_event(&PlannedEvent::Mouse {
            kind: PlannedMouseKind::Down,
            button: PointerButtonKind::Left,
            x: 120.0,
            y: 240.0,
        })
        .unwrap();

    let evs = poster.drain_drop_release_events().unwrap();
    assert_eq!(evs.len(), 5, "应按序释放 1 鼠标键 + 2 普通键 + 2 修饰键");

    // 1. 鼠标左键抬起在最近坐标 (120, 240)
    assert_eq!(evs[0].get_type() as u32, CGEventType::LeftMouseUp as u32);
    assert_eq!(evs[0].location().x, 120.0);
    assert_eq!(evs[0].location().y, 240.0);

    // 2. 普通键逆序抬起：KeyA(0x00) 然后 Tab(0x30)
    assert_eq!(evs[1].get_type() as u32, CGEventType::KeyUp as u32);
    assert_eq!(
        evs[1].get_integer_value_field(EventField::KEYBOARD_EVENT_KEYCODE),
        0x00
    );
    assert_eq!(evs[2].get_type() as u32, CGEventType::KeyUp as u32);
    assert_eq!(
        evs[2].get_integer_value_field(EventField::KEYBOARD_EVENT_KEYCODE),
        0x30
    );

    // 3. 修饰键 FlagsChanged 释放至归零
    assert_eq!(evs[3].get_type() as u32, CGEventType::FlagsChanged as u32);
    assert_eq!(evs[4].get_type() as u32, CGEventType::FlagsChanged as u32);
    assert_eq!(evs[4].get_flags().bits() & TRACKED_MODIFIER_MASK, 0);

    // 4. 再次排空幂等为空
    assert!(poster.drain_drop_release_events().unwrap().is_empty());
}
