use std::collections::{HashMap, VecDeque};
use std::fs;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rc_input::batch::modifier_bits;
use rc_input::{InputEvent, MouseButton};

use crate::error::InputError;
use crate::window_router::cg_bridge::{
    window_mouse_cg_mapping, KeyPostTarget, TargetFocusStatus, WindowMouseEventKind,
    WindowMousePost, WindowScrollPost, WindowSystemOps,
};
use crate::window_router::threaded::{push_coalesced_cmd, RouterCmd, MAX_THREADED_ROUTER_CMDS};
use crate::window_router::{
    is_topmost_hit_candidate, is_transient_floating_popover, modifiers_to_cg_flags,
    sweep_stale_dragout_temp_dirs, MacosWindowInputRouter, WindowRect, WindowTargetInfo,
    MAX_POPOVER_RESTORE_RETRIES, PASTE_CLIPBOARD_GRACE, POPOVER_CACHE_TTL,
    POPOVER_RESTORE_RETRY_DELAY, RESOLVE_WINDOW_CACHE_TTL,
};

#[derive(Debug, Clone, PartialEq)]
enum EventLog {
    Warp(f64, f64),
    Raise(i32, u32),
    ActivateFocus(i32, u32),
    CloseSpecific(i32, u32),
    Settle(Duration),
    Mouse(WindowMousePost),
    Scroll(WindowScrollPost),
    Key {
        keycode: u16,
        pressed: bool,
        is_modifier: bool,
        flags: u64,
        target: KeyPostTarget,
    },
}

struct MockState {
    windows: HashMap<u32, WindowTargetInfo>,
    topmost_seq: VecDeque<Option<WindowTargetInfo>>,
    topmost_default: Option<WindowTargetInfo>,
    focus_status: TargetFocusStatus,
    has_popover: bool,
    cursor: Option<(f64, f64)>,
    main_display: WindowRect,
    now: Instant,
    resolve_calls: usize,
    popover_calls: usize,
    log: Vec<EventLog>,
}

#[derive(Clone)]
struct MockOps {
    state: Arc<Mutex<MockState>>,
}

impl MockOps {
    fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(MockState {
                windows: HashMap::new(),
                topmost_seq: VecDeque::new(),
                topmost_default: None,
                focus_status: TargetFocusStatus::TargetWindowFocused,
                has_popover: false,
                cursor: Some((40.0, 50.0)),
                main_display: WindowRect::new(0.0, 0.0, 1920.0, 1080.0),
                now: Instant::now(),
                resolve_calls: 0,
                popover_calls: 0,
                log: Vec::new(),
            })),
        }
    }

    fn insert_window(&self, info: WindowTargetInfo) {
        self.state
            .lock()
            .unwrap()
            .windows
            .insert(info.window_id, info);
    }

    fn advance(&self, delta: Duration) -> Instant {
        let mut st = self.state.lock().unwrap();
        st.now += delta;
        st.now
    }

    fn log(&self) -> Vec<EventLog> {
        self.state.lock().unwrap().log.clone()
    }
}

impl WindowSystemOps for MockOps {
    fn resolve_window(&self, window_id: u32) -> Option<WindowTargetInfo> {
        let mut st = self.state.lock().unwrap();
        st.resolve_calls += 1;
        st.windows.get(&window_id).copied()
    }

    fn topmost_window_at_point(
        &self,
        _x: f64,
        _y: f64,
        _target_pid: i32,
    ) -> Option<WindowTargetInfo> {
        let mut st = self.state.lock().unwrap();
        if let Some(next) = st.topmost_seq.pop_front() {
            next
        } else {
            st.topmost_default
        }
    }

    fn target_app_has_open_floating_popover(&self, _pid: i32) -> bool {
        let mut st = self.state.lock().unwrap();
        st.popover_calls += 1;
        st.has_popover
    }

    fn virtual_display_bounds(&self, _display_id: u32) -> Option<WindowRect> {
        None
    }

    fn main_display_bounds(&self) -> WindowRect {
        self.state.lock().unwrap().main_display
    }

    fn current_cursor_position(&self) -> Option<(f64, f64)> {
        self.state.lock().unwrap().cursor
    }

    fn warp_cursor(&mut self, x: f64, y: f64) {
        let mut st = self.state.lock().unwrap();
        st.cursor = Some((x, y));
        st.log.push(EventLog::Warp(x, y));
    }

    fn raise_window_for_pid(
        &mut self,
        pid: i32,
        window_id: u32,
        _raw_frame: WindowRect,
        _layer: i32,
    ) -> bool {
        self.state
            .lock()
            .unwrap()
            .log
            .push(EventLog::Raise(pid, window_id));
        true
    }

    fn activate_and_focus_specific_window(
        &mut self,
        pid: i32,
        window_id: u32,
        _raw_frame: WindowRect,
        _layer: i32,
    ) -> TargetFocusStatus {
        let mut st = self.state.lock().unwrap();
        st.log.push(EventLog::ActivateFocus(pid, window_id));
        st.focus_status
    }

    fn close_specific_remote_window(
        &mut self,
        pid: i32,
        window_id: u32,
        _raw_frame: WindowRect,
        _layer: i32,
    ) -> bool {
        self.state
            .lock()
            .unwrap()
            .log
            .push(EventLog::CloseSpecific(pid, window_id));
        true
    }

    fn settle_sleep(&mut self, duration: Duration) {
        self.state
            .lock()
            .unwrap()
            .log
            .push(EventLog::Settle(duration));
    }

    fn post_mouse(&mut self, req: WindowMousePost) -> Result<(), InputError> {
        self.state.lock().unwrap().log.push(EventLog::Mouse(req));
        Ok(())
    }

    fn post_scroll(&mut self, req: WindowScrollPost) -> Result<(), InputError> {
        self.state.lock().unwrap().log.push(EventLog::Scroll(req));
        Ok(())
    }

    fn post_key(
        &mut self,
        keycode: u16,
        pressed: bool,
        is_modifier: bool,
        flags: u64,
        target: KeyPostTarget,
    ) -> Result<(), InputError> {
        self.state.lock().unwrap().log.push(EventLog::Key {
            keycode,
            pressed,
            is_modifier,
            flags,
            target,
        });
        Ok(())
    }

    fn post_unicode_utf16(
        &mut self,
        _utf16_chunk: &[u16],
        _target: KeyPostTarget,
    ) -> Result<(), InputError> {
        Ok(())
    }

    fn now(&self) -> Instant {
        self.state.lock().unwrap().now
    }
}

#[test]
fn ux_p0_1_event_modifiers_are_ored_into_shortcut_cg_flags() {
    let ops = MockOps::new();
    ops.insert_window(WindowTargetInfo {
        window_id: 1,
        pid: 100,
        raw_frame: WindowRect::new(0.0, 0.0, 800.0, 600.0),
        layer: 0,
    });
    let mut router = MacosWindowInputRouter::from_ops(Box::new(ops.clone()), None);

    // 即使未先收到单独 Cmd 按下事件，Key 事件携带的 LEFT_GUI 快照仍须写入 CGEventFlags（Cmd+C）。
    router
        .inject_window_input(
            1,
            InputEvent::Key {
                scancode: 0x2E, // C -> kVK_ANSI_C (8)
                pressed: true,
                modifiers: modifier_bits::LEFT_GUI,
            },
        )
        .unwrap();

    let expected_cmd = modifiers_to_cg_flags(modifier_bits::LEFT_GUI);
    assert_ne!(expected_cmd & (1 << 20), 0);
    assert!(ops.log().iter().any(|e| matches!(
        e,
        EventLog::Key { keycode: 8, pressed: true, is_modifier: false, flags, target: KeyPostTarget::Pid(100) }
            if (*flags & expected_cmd) == expected_cmd
    )));
}

#[test]
fn ux_p0_2_cmd_w_focus_verification_and_cmd_v_paste_grace() {
    let ops = MockOps::new();
    ops.insert_window(WindowTargetInfo {
        window_id: 10,
        pid: 200,
        raw_frame: WindowRect::new(0.0, 0.0, 800.0, 600.0),
        layer: 0,
    });
    let mut router = MacosWindowInputRouter::from_ops(Box::new(ops.clone()), None);

    // 1. 目标进程非前台 -> 严禁发 HID Cmd+W 或误关本地应用。
    ops.state.lock().unwrap().focus_status = TargetFocusStatus::NotTargetProcess;
    router
        .inject_window_input(
            10,
            InputEvent::Key {
                scancode: 0x11, // W
                pressed: true,
                modifiers: modifier_bits::LEFT_GUI,
            },
        )
        .unwrap();
    assert!(!ops.log().iter().any(|e| matches!(
        e,
        EventLog::Key { keycode: 13, .. } | EventLog::CloseSpecific(_, _)
    )));

    // 2. 微信无边框预览窗 / 兄弟窗仍持焦点 -> 回退定向关窗，不发 HID Cmd+W。
    ops.state.lock().unwrap().log.clear();
    ops.state.lock().unwrap().focus_status = TargetFocusStatus::FallbackToSpecificClose;
    router
        .inject_window_input(
            10,
            InputEvent::Key {
                scancode: 0x11,
                pressed: true,
                modifiers: modifier_bits::LEFT_GUI,
            },
        )
        .unwrap();
    assert!(ops
        .log()
        .iter()
        .any(|e| matches!(e, EventLog::CloseSpecific(200, 10))));
    assert!(!ops
        .log()
        .iter()
        .any(|e| matches!(e, EventLog::Key { keycode: 13, .. })));

    // 3. 精确目标窗口已获焦 -> 先激活聚焦再向 HID 发送 Cmd+W。
    ops.state.lock().unwrap().log.clear();
    ops.state.lock().unwrap().focus_status = TargetFocusStatus::TargetWindowFocused;
    router
        .inject_window_input(
            10,
            InputEvent::Key {
                scancode: 0x11,
                pressed: true,
                modifiers: modifier_bits::LEFT_GUI,
            },
        )
        .unwrap();
    let log = ops.log();
    assert!(matches!(log[0], EventLog::ActivateFocus(200, 10)));
    assert!(matches!(
        log[1],
        EventLog::Key {
            keycode: 13,
            pressed: true,
            target: KeyPostTarget::HidTap,
            ..
        }
    ));

    // 4. Cmd+V keyDown 前必须等待 15ms 剪贴板提交宽限。
    ops.state.lock().unwrap().log.clear();
    router
        .inject_window_input(
            10,
            InputEvent::Key {
                scancode: 0x2F, // V -> kVK_ANSI_V (9)
                pressed: true,
                modifiers: modifier_bits::LEFT_GUI,
            },
        )
        .unwrap();
    let v_log = ops.log();
    assert_eq!(v_log[0], EventLog::Settle(PASTE_CLIPBOARD_GRACE));
    assert!(matches!(
        v_log[1],
        EventLog::Key {
            keycode: 9,
            pressed: true,
            ..
        }
    ));
}

#[test]
fn stab_p0_7_occluded_click_aborts_if_other_host_app_remains_topmost() {
    let ops = MockOps::new();
    let target = WindowTargetInfo {
        window_id: 20,
        pid: 300,
        raw_frame: WindowRect::new(0.0, 0.0, 800.0, 600.0),
        layer: 0,
    };
    let host_other = WindowTargetInfo {
        window_id: 999,
        pid: 9999,
        raw_frame: WindowRect::new(0.0, 0.0, 1000.0, 800.0),
        layer: 0,
    };
    ops.insert_window(target);
    ops.state.lock().unwrap().topmost_default = Some(host_other);

    let mut router = MacosWindowInputRouter::from_ops(Box::new(ops.clone()), None);
    router
        .inject_window_input(
            20,
            InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: true,
            },
        )
        .unwrap();
    // 抬窗尝试后目标点仍被其他进程遮挡，严禁投递 HID MouseDown 误击宿主机本地应用。
    assert!(ops
        .log()
        .iter()
        .any(|e| matches!(e, EventLog::Raise(300, 20))));
    assert!(!ops.log().iter().any(|e| matches!(e, EventLog::Mouse(_))));

    // 若抬窗落位后二次校验确认目标窗已置顶，则正常投递点击。
    ops.state.lock().unwrap().log.clear();
    ops.state.lock().unwrap().topmost_seq = VecDeque::from([Some(host_other), Some(target)]);
    router
        .inject_window_input(
            20,
            InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: true,
            },
        )
        .unwrap();
    assert!(ops.log().iter().any(|e| matches!(
        e,
        EventLog::Mouse(m) if m.kind == WindowMouseEventKind::Down
    )));
}

#[test]
fn ux_p1_1_virtual_display_delivers_hover_mouse_moved_even_in_silent_mode() {
    let ops = MockOps::new();
    ops.insert_window(WindowTargetInfo {
        window_id: 30,
        pid: 400,
        raw_frame: WindowRect::new(2000.0, 0.0, 800.0, 600.0),
        layer: 0,
    });
    let mut router = MacosWindowInputRouter::from_ops(Box::new(ops.clone()), None);
    assert!(router.silent_mode());

    // 物理屏静默模式无遮挡时投递 MouseMoved 且挂起 3.0s 悬停兜底归还（不抢焦、被异进程遮挡时静默拦截）。
    router
        .inject_window_input(30, InputEvent::MouseMove { x: 10000, y: 10000 })
        .unwrap();
    assert!(ops.log().iter().any(|e| matches!(
        e,
        EventLog::Mouse(m) if m.kind == WindowMouseEventKind::Moved
    )));
    assert!(router.pending_cursor_restore().is_some());

    // 启用隔离虚拟屏后，即使静默模式也必须投递 MouseMoved 保证 :hover/tooltip/关闭按钮可用。
    router.set_virtual_display_bounds_override(Some(WindowRect::new(2000.0, 0.0, 1920.0, 1080.0)));
    router
        .inject_window_input(30, InputEvent::MouseMove { x: 32768, y: 32768 })
        .unwrap();
    let moved_count = ops
        .log()
        .iter()
        .filter(|e| matches!(e, EventLog::Mouse(m) if m.kind == WindowMouseEventKind::Moved))
        .count();
    assert!(moved_count >= 2);
    assert!(router.pending_cursor_restore().is_some());
}

#[test]
fn host_p1_8_normalized_anchor_remaps_after_window_moves_or_resizes() {
    let ops = MockOps::new();
    ops.insert_window(WindowTargetInfo {
        window_id: 40,
        pid: 500,
        raw_frame: WindowRect::new(100.0, 100.0, 400.0, 200.0),
        layer: 0,
    });
    let mut router = MacosWindowInputRouter::from_ops(Box::new(ops.clone()), None);

    // 指针位于归一化中心 (32768, 32768)
    router
        .inject_window_input(40, InputEvent::MouseMove { x: 32768, y: 32768 })
        .unwrap();

    // 窗口移动并缩放至 (500, 300, 800, 600)，新中心应为 (900, 600)
    ops.insert_window(WindowTargetInfo {
        window_id: 40,
        pid: 500,
        raw_frame: WindowRect::new(500.0, 300.0, 800.0, 600.0),
        layer: 0,
    });
    router
        .inject_window_input(
            40,
            InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: true,
            },
        )
        .unwrap();
    let down = ops
        .log()
        .into_iter()
        .find_map(|e| match e {
            EventLog::Mouse(m) if m.kind == WindowMouseEventKind::Down => Some(m),
            _ => None,
        })
        .expect("mouse down");
    assert!(
        (down.x - 900.0).abs() < 1.0,
        "expected ~900, got {}",
        down.x
    );
    assert!(
        (down.y - 600.0).abs() < 1.0,
        "expected ~600, got {}",
        down.y
    );
}

#[test]
fn host_p1_3_per_target_held_key_release_and_deferred_followups_drain() {
    let ops = MockOps::new();
    ops.insert_window(WindowTargetInfo {
        window_id: 50,
        pid: 601,
        raw_frame: WindowRect::new(0.0, 0.0, 600.0, 400.0),
        layer: 0,
    });
    ops.insert_window(WindowTargetInfo {
        window_id: 51,
        pid: 602,
        raw_frame: WindowRect::new(100.0, 100.0, 600.0, 400.0),
        layer: 0,
    });
    let mut router = MacosWindowInputRouter::from_ops(Box::new(ops.clone()), None);

    // 1. 窗口 50 按下普通键 A (Pid(601)) 与 Cmd+Tab (HidTap)，随后窗口关闭再 release_all_held_inputs(Some(50))。
    router
        .inject_window_input(
            50,
            InputEvent::Key {
                scancode: 0x1E, // A -> 0
                pressed: true,
                modifiers: 0,
            },
        )
        .unwrap();
    router
        .inject_window_input(
            50,
            InputEvent::Key {
                scancode: 0x0F, // Tab -> 48
                pressed: true,
                modifiers: modifier_bits::LEFT_GUI,
            },
        )
        .unwrap();
    // 窗口 50 立即关闭（resolve_window 返回 None），但释放时仍须精确投递到按下时的原目标！
    ops.state.lock().unwrap().windows.remove(&50);
    ops.state.lock().unwrap().log.clear();
    router.release_all_held_inputs(Some(50));
    let rel_log = ops.log();
    assert!(rel_log.iter().any(|e| matches!(
        e,
        EventLog::Key {
            keycode: 0,
            pressed: false,
            target: KeyPostTarget::Pid(601),
            ..
        }
    )));
    assert!(rel_log.iter().any(|e| matches!(
        e,
        EventLog::Key {
            keycode: 48,
            pressed: false,
            target: KeyPostTarget::HidTap,
            ..
        }
    )));

    // 2. deferred_mouse_up 挂起期间排入其他窗口 51 的 followup，release(Some(50)) 刷出 50 的 mouseUp 后必须立即派发 51 的 followup。
    ops.insert_window(WindowTargetInfo {
        window_id: 50,
        pid: 601,
        raw_frame: WindowRect::new(0.0, 0.0, 600.0, 400.0),
        layer: 0,
    });
    router
        .inject_window_input(
            50,
            InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: true,
            },
        )
        .unwrap();
    router
        .inject_window_input(
            50,
            InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: false,
            },
        )
        .unwrap();
    assert!(router.next_delayed_due_at().is_some());
    router
        .inject_window_input(
            51,
            InputEvent::Key {
                scancode: 0x1E,
                pressed: true,
                modifiers: 0,
            },
        )
        .unwrap();
    ops.state.lock().unwrap().log.clear();
    router.release_all_held_inputs(Some(50));
    assert!(ops.log().iter().any(|e| matches!(
        e,
        EventLog::Key {
            keycode: 0,
            pressed: true,
            target: KeyPostTarget::Pid(602),
            ..
        }
    )));
}

#[test]
fn perf_p1_1_caches_resolve_and_popover_and_coalesces_consecutive_mouse_moves() {
    let ops = MockOps::new();
    ops.insert_window(WindowTargetInfo {
        window_id: 60,
        pid: 700,
        raw_frame: WindowRect::new(0.0, 0.0, 600.0, 400.0),
        layer: 0,
    });
    let mut router = MacosWindowInputRouter::from_ops(Box::new(ops.clone()), None);

    for i in 0..5u16 {
        router
            .inject_window_input(
                60,
                InputEvent::MouseMove {
                    x: i * 100,
                    y: i * 100,
                },
            )
            .unwrap();
    }
    assert_eq!(ops.state.lock().unwrap().resolve_calls, 1);
    assert_eq!(ops.state.lock().unwrap().popover_calls, 1);

    // 推进 25ms -> resolve_window 缓存过期但 popover 缓存仍命中
    ops.advance(RESOLVE_WINDOW_CACHE_TTL + Duration::from_millis(5));
    router
        .inject_window_input(60, InputEvent::MouseMove { x: 999, y: 999 })
        .unwrap();
    assert_eq!(ops.state.lock().unwrap().resolve_calls, 2);
    assert_eq!(ops.state.lock().unwrap().popover_calls, 1);

    // 再推进 85ms -> popover 缓存过期
    ops.advance(POPOVER_CACHE_TTL + Duration::from_millis(5));
    router
        .inject_window_input(60, InputEvent::MouseMove { x: 1000, y: 1000 })
        .unwrap();
    assert_eq!(ops.state.lock().unwrap().popover_calls, 2);

    // ThreadedRouter 队列连续同窗 MouseMove 就地合并，跨窗与按键永不合并
    let mut q = VecDeque::new();
    push_coalesced_cmd(
        &mut q,
        RouterCmd::InjectInput(60, InputEvent::MouseMove { x: 1, y: 2 }),
    );
    push_coalesced_cmd(
        &mut q,
        RouterCmd::InjectInput(60, InputEvent::MouseMove { x: 3, y: 4 }),
    );
    push_coalesced_cmd(
        &mut q,
        RouterCmd::InjectInput(61, InputEvent::MouseMove { x: 5, y: 6 }),
    );
    push_coalesced_cmd(
        &mut q,
        RouterCmd::InjectInput(
            61,
            InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: true,
            },
        ),
    );
    assert_eq!(q.len(), 3);
    assert!(matches!(
        q[0],
        RouterCmd::InjectInput(60, InputEvent::MouseMove { x: 3, y: 4 })
    ));
}

#[test]
fn host_p1_4_popover_detection_and_cursor_restore_retry_cap() {
    assert!(is_transient_floating_popover(101, 120.0, 30.0));
    assert!(is_transient_floating_popover(3, 240.0, 180.0));
    // 大型常驻浮动面板与超高系统层不阻断光标归还
    assert!(!is_transient_floating_popover(3, 900.0, 700.0));
    assert!(!is_transient_floating_popover(500, 100.0, 100.0));

    let ops = MockOps::new();
    ops.insert_window(WindowTargetInfo {
        window_id: 70,
        pid: 800,
        raw_frame: WindowRect::new(0.0, 0.0, 600.0, 400.0),
        layer: 0,
    });
    ops.state.lock().unwrap().has_popover = true;
    let mut router = MacosWindowInputRouter::from_ops(Box::new(ops.clone()), None);
    router
        .inject_window_input(
            70,
            InputEvent::MouseWheel {
                delta: 1,
                horizontal: false,
            },
        )
        .unwrap();

    // 连续延后达到 MAX_POPOVER_RESTORE_RETRIES（10 次）后，下一次必须强制归还光标停止无限循环。
    for _ in 0..MAX_POPOVER_RESTORE_RETRIES {
        let due = router.pending_cursor_restore().unwrap().due_at;
        assert!(!router.poll_cursor_restore_at(due));
        let next = router.pending_cursor_restore().unwrap();
        assert_eq!(next.due_at, due + POPOVER_RESTORE_RETRY_DELAY);
    }
    let final_due = router.pending_cursor_restore().unwrap().due_at;
    assert!(router.poll_cursor_restore_at(final_due));
    assert!(router.pending_cursor_restore().is_none());
    assert!(ops
        .log()
        .iter()
        .any(|e| matches!(e, EventLog::Warp(40.0, 50.0))));
}

#[test]
fn track_c_p2_4_sweeps_only_dead_pid_dragout_temp_dirs() {
    let root = std::env::temp_dir().join(format!("rc-sweep-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let dead_dir = root.join("rc-dragout-99999999");
    let live_dir = root.join(format!("rc-dragout-{}", std::process::id()));
    let other_dir = root.join("keep-me");
    fs::create_dir_all(&dead_dir).unwrap();
    fs::create_dir_all(&live_dir).unwrap();
    fs::create_dir_all(&other_dir).unwrap();
    fs::write(dead_dir.join("stale.png"), b"old").unwrap();

    let swept = sweep_stale_dragout_temp_dirs(&root);
    assert_eq!(swept, 1);
    assert!(!dead_dir.exists());
    assert!(live_dir.exists());
    assert!(other_dir.exists());

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn high4_modifier_key_up_clears_flags_even_when_event_carries_stale_modifier_bit() {
    let ops = MockOps::new();
    ops.insert_window(WindowTargetInfo {
        window_id: 80,
        pid: 900,
        raw_frame: WindowRect::new(0.0, 0.0, 800.0, 600.0),
        layer: 0,
    });
    let mut router = MacosWindowInputRouter::from_ops(Box::new(ops.clone()), None);

    // 1. 按下 LeftCmd（Set 1: 0xE05B -> kVK_Command 55）
    router
        .inject_window_input(
            80,
            InputEvent::Key {
                scancode: 0xE05B,
                pressed: true,
                modifiers: modifier_bits::LEFT_GUI,
            },
        )
        .unwrap();
    // 2. 释放 LeftCmd，同时事件仍携带滞后的 LEFT_GUI 修饰位快照 -> FlagsChanged 的 flags 必须为 0
    ops.state.lock().unwrap().log.clear();
    router
        .inject_window_input(
            80,
            InputEvent::Key {
                scancode: 0xE05B,
                pressed: false,
                modifiers: modifier_bits::LEFT_GUI,
            },
        )
        .unwrap();

    assert!(ops.log().iter().any(|e| matches!(
        e,
        EventLog::Key {
            keycode: 55,
            pressed: false,
            is_modifier: true,
            flags: 0,
            ..
        }
    )));
}

#[test]
fn medium1_suppresses_stray_mouse_up_after_aborted_occluded_mouse_down() {
    let ops = MockOps::new();
    let target = WindowTargetInfo {
        window_id: 81,
        pid: 901,
        raw_frame: WindowRect::new(0.0, 0.0, 800.0, 600.0),
        layer: 0,
    };
    let host_other = WindowTargetInfo {
        window_id: 998,
        pid: 9998,
        raw_frame: WindowRect::new(0.0, 0.0, 1000.0, 800.0),
        layer: 0,
    };
    ops.insert_window(target);
    ops.state.lock().unwrap().topmost_default = Some(host_other);

    let mut router = MacosWindowInputRouter::from_ops(Box::new(ops.clone()), None);
    // 1. 遮挡导致 MouseDown 被中止
    router
        .inject_window_input(
            81,
            InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: true,
            },
        )
        .unwrap();
    assert!(!ops.log().iter().any(|e| matches!(e, EventLog::Mouse(_))));

    // 2. 紧随其后的配对 MouseUp 必须被静默抑制，严禁向宿主机其他应用投递孤立 MouseUp 或漂移光标
    ops.state.lock().unwrap().log.clear();
    router
        .inject_window_input(
            81,
            InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: false,
            },
        )
        .unwrap();
    assert!(ops.log().is_empty());

    // 3. 解除遮挡后的下一次正常点击与松开应完整投递 Down + Up
    ops.state.lock().unwrap().topmost_default = Some(target);
    router
        .inject_window_input(
            81,
            InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: true,
            },
        )
        .unwrap();
    ops.advance(Duration::from_millis(20));
    router
        .inject_window_input(
            81,
            InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: false,
            },
        )
        .unwrap();
    assert!(ops.log().iter().any(|e| matches!(
        e,
        EventLog::Mouse(m) if m.kind == WindowMouseEventKind::Down
    )));
    assert!(ops.log().iter().any(|e| matches!(
        e,
        EventLog::Mouse(m) if m.kind == WindowMouseEventKind::Up
    )));
}

#[test]
fn p1_3_window_router_supports_x1_x2_side_buttons_drag_release_and_suppression() {
    use core_graphics::event::{CGEventType, CGMouseButton};

    // 1. 校验 CGEvent 映射：Middle=2、X1=3、X2=4 均走 OtherMouse* + 正确 button number。
    assert!(matches!(
        window_mouse_cg_mapping(WindowMouseEventKind::Down, MouseButton::Middle),
        (CGEventType::OtherMouseDown, CGMouseButton::Center, Some(2))
    ));
    assert!(matches!(
        window_mouse_cg_mapping(WindowMouseEventKind::Down, MouseButton::X1),
        (CGEventType::OtherMouseDown, CGMouseButton::Center, Some(3))
    ));
    assert!(matches!(
        window_mouse_cg_mapping(WindowMouseEventKind::Dragged, MouseButton::X1),
        (
            CGEventType::OtherMouseDragged,
            CGMouseButton::Center,
            Some(3)
        )
    ));
    assert!(matches!(
        window_mouse_cg_mapping(WindowMouseEventKind::Up, MouseButton::X2),
        (CGEventType::OtherMouseUp, CGMouseButton::Center, Some(4))
    ));

    let ops = MockOps::new();
    let target = WindowTargetInfo {
        window_id: 90,
        pid: 950,
        raw_frame: WindowRect::new(0.0, 0.0, 800.0, 600.0),
        layer: 0,
    };
    ops.insert_window(target);
    ops.state.lock().unwrap().topmost_default = Some(target);
    let mut router = MacosWindowInputRouter::from_ops(Box::new(ops.clone()), None);

    // 2. X1 Down -> Move(Dragged) -> Up 全链路。
    router
        .inject_window_input(
            90,
            InputEvent::MouseButton {
                button: MouseButton::X1,
                pressed: true,
            },
        )
        .unwrap();
    router
        .inject_window_input(90, InputEvent::MouseMove { x: 40000, y: 30000 })
        .unwrap();
    ops.advance(Duration::from_millis(20));
    router
        .inject_window_input(
            90,
            InputEvent::MouseButton {
                button: MouseButton::X1,
                pressed: false,
            },
        )
        .unwrap();
    let log = ops.log();
    assert!(log.iter().any(|e| matches!(
        e,
        EventLog::Mouse(m) if m.kind == WindowMouseEventKind::Down && m.button == MouseButton::X1
    )));
    assert!(log.iter().any(|e| matches!(
        e,
        EventLog::Mouse(m) if m.kind == WindowMouseEventKind::Dragged && m.button == MouseButton::X1
    )));
    assert!(log.iter().any(|e| matches!(
        e,
        EventLog::Mouse(m) if m.kind == WindowMouseEventKind::Up && m.button == MouseButton::X1
    )));

    // 3. X2 按下未抬起时 release_all_held_inputs 必须补发 X2 Up 防卡键。
    ops.state.lock().unwrap().log.clear();
    router
        .inject_window_input(
            90,
            InputEvent::MouseButton {
                button: MouseButton::X2,
                pressed: true,
            },
        )
        .unwrap();
    router.release_all_held_inputs(Some(90));
    assert!(ops.log().iter().any(|e| matches!(
        e,
        EventLog::Mouse(m) if m.kind == WindowMouseEventKind::Up && m.button == MouseButton::X2
    )));

    // 4. 目标窗口被宿主机其他应用遮挡时，X2 Down 中止且紧随其后的 X2 Up 同样被抑制。
    ops.state.lock().unwrap().topmost_default = Some(WindowTargetInfo {
        window_id: 999,
        pid: 9999,
        raw_frame: WindowRect::new(0.0, 0.0, 1000.0, 800.0),
        layer: 0,
    });
    ops.state.lock().unwrap().log.clear();
    router
        .inject_window_input(
            90,
            InputEvent::MouseButton {
                button: MouseButton::X2,
                pressed: true,
            },
        )
        .unwrap();
    assert!(!ops.log().iter().any(|e| matches!(e, EventLog::Mouse(_))));
    ops.state.lock().unwrap().log.clear();
    router
        .inject_window_input(
            90,
            InputEvent::MouseButton {
                button: MouseButton::X2,
                pressed: false,
            },
        )
        .unwrap();
    assert!(ops.log().is_empty());
}

#[test]
fn p2_2_threaded_queue_caps_at_2048_dropping_oldest_droppable_and_preserving_releases() {
    assert_eq!(MAX_THREADED_ROUTER_CMDS, 2048);
    let mut q = VecDeque::new();

    // 放入关键释放事件 + 超过 2048 条跨窗不可合并的 MouseMove / MouseWheel。
    push_coalesced_cmd(
        &mut q,
        RouterCmd::InjectInput(
            1,
            InputEvent::Key {
                scancode: 0x1E,
                pressed: false,
                modifiers: 0,
            },
        ),
    );
    push_coalesced_cmd(
        &mut q,
        RouterCmd::InjectInput(
            1,
            InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: false,
            },
        ),
    );
    for i in 0..2100u32 {
        let wid = (i % 2) + 1;
        if i % 3 == 0 {
            push_coalesced_cmd(
                &mut q,
                RouterCmd::InjectInput(
                    wid,
                    InputEvent::MouseWheel {
                        delta: 1,
                        horizontal: false,
                    },
                ),
            );
        } else {
            push_coalesced_cmd(
                &mut q,
                RouterCmd::InjectInput(
                    wid,
                    InputEvent::MouseMove {
                        x: (i & 0xFFFF) as u16,
                        y: (i & 0xFFFF) as u16,
                    },
                ),
            );
        }
    }
    push_coalesced_cmd(&mut q, RouterCmd::ReleaseHeld(None));

    assert_eq!(q.len(), MAX_THREADED_ROUTER_CMDS);
    assert!(q.iter().any(|c| matches!(
        c,
        RouterCmd::InjectInput(
            1,
            InputEvent::Key {
                scancode: 0x1E,
                pressed: false,
                ..
            }
        )
    )));
    assert!(q.iter().any(|c| matches!(
        c,
        RouterCmd::InjectInput(
            1,
            InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: false
            }
        )
    )));
    assert!(q.iter().any(|c| matches!(c, RouterCmd::ReleaseHeld(None))));
}

#[test]
fn real_macos_shell_overlays_do_not_occlude_layer0_target_clicks() {
    let full_screen = WindowRect::new(0.0, 0.0, 1512.0, 982.0);
    let menu_bar = WindowRect::new(0.0, 0.0, 1512.0, 33.0);
    let app_win = WindowRect::new(200.0, 200.0, 600.0, 400.0);
    let popover = WindowRect::new(240.0, 240.0, 220.0, 180.0);
    let target_pid = 4200;

    // 1. 异进程 macOS 系统外壳（通知中心 layer=23、程序坞 layer=20、Window Server 菜单栏 layer=24、
    //    ControlCenter layer=25、全屏覆盖 layer=105）绝不能参与遮挡判定，否则 100% 误杀点击！
    assert!(!is_topmost_hit_candidate(
        23,
        720,
        target_pid,
        1.0,
        full_screen
    ));
    assert!(!is_topmost_hit_candidate(
        20,
        668,
        target_pid,
        1.0,
        full_screen
    ));
    assert!(!is_topmost_hit_candidate(
        24, 416, target_pid, 1.0, menu_bar
    ));
    assert!(!is_topmost_hit_candidate(
        25,
        810,
        target_pid,
        1.0,
        full_screen
    ));
    assert!(!is_topmost_hit_candidate(
        105,
        999,
        target_pid,
        1.0,
        full_screen
    ));
    assert!(!is_topmost_hit_candidate(
        -1,
        999,
        target_pid,
        1.0,
        full_screen
    ));

    // 2. 透明窗、退化 1x1 像素窗、非法 PID 与 NaN/+inf 均过滤。
    assert!(!is_topmost_hit_candidate(0, 999, target_pid, 0.0, app_win));
    assert!(!is_topmost_hit_candidate(0, 999, target_pid, 0.01, app_win));
    assert!(!is_topmost_hit_candidate(
        0,
        999,
        target_pid,
        f64::NAN,
        app_win,
    ));
    assert!(!is_topmost_hit_candidate(
        0,
        999,
        target_pid,
        f64::INFINITY,
        app_win,
    ));
    assert!(!is_topmost_hit_candidate(
        0,
        999,
        target_pid,
        1.0,
        WindowRect::new(f64::NAN, 0.0, 200.0, 200.0),
    ));
    assert!(!is_topmost_hit_candidate(
        0,
        999,
        target_pid,
        1.0,
        WindowRect::new(0.0, 0.0, f64::INFINITY, 200.0),
    ));
    assert!(!is_topmost_hit_candidate(
        0,
        999,
        target_pid,
        1.0,
        WindowRect::new(0.0, 0.0, 1.0, 1.0),
    ));
    assert!(!is_topmost_hit_candidate(0, 0, target_pid, 1.0, app_win));

    // 3. 异进程常规/浮动/模态应用窗（0..=19）必须保留，用于真实跨应用遮挡检测与抬窗验证（STAB-P0-7）。
    assert!(is_topmost_hit_candidate(0, 999, target_pid, 1.0, app_win));
    assert!(is_topmost_hit_candidate(3, 999, target_pid, 1.0, app_win));
    assert!(is_topmost_hit_candidate(8, 999, target_pid, 1.0, app_win));
    assert!(is_topmost_hit_candidate(19, 999, target_pid, 1.0, app_win));
    // 4. 目标同进程常规窗（layer == 0）与同进程浮动菜单/弹窗（1..=105）必须保留，保护菜单点击不误抬主窗。
    assert!(is_topmost_hit_candidate(
        0, target_pid, target_pid, 1.0, app_win,
    ));
    assert!(is_topmost_hit_candidate(
        101, target_pid, target_pid, 1.0, popover,
    ));
    assert!(is_topmost_hit_candidate(
        3, target_pid, target_pid, 1.0, popover,
    ));
    assert!(!is_topmost_hit_candidate(
        106, target_pid, target_pid, 1.0, popover,
    ));
}
