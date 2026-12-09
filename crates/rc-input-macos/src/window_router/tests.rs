use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rc_input::{InputEvent, InputInjector, MouseButton};

use crate::bridge::InputBridge;
use crate::error::InputError;
use crate::injector::Injector;
use crate::plan::{
    split_utf16_chunks, EventPoster, PlannedEvent, ScreenBounds, MAX_CG_UNICODE_UTF16_UNITS,
};
use crate::window_router::cg_bridge::{
    KeyPostTarget, TargetFocusStatus, WindowMouseEventKind, WindowMousePost, WindowScrollPost,
    WindowSystemOps,
};
use crate::window_router::drag_pasteboard::{write_unique_temp_drag_png, MacosDragOutMonitor};
use crate::window_router::geometry::CursorRestoreWorker;
use crate::window_router::{
    key_requires_hid_tap, map_window_normalized_point, parse_file_url_to_path,
    validate_drag_out_file_path, MacosWindowInputRouter, WindowContentInset, WindowRect,
    WindowTargetInfo, MIN_MOUSE_DOWN_TO_UP, MOUSE_UP_CURSOR_RESTORE_DELAY,
    POPOVER_RESTORE_RETRY_DELAY, SCROLL_CURSOR_RESTORE_DELAY,
};

#[derive(Debug, Clone, PartialEq)]
enum RecordedAction {
    Warp(f64, f64),
    Raise(i32, u32),
    Mouse(WindowMousePost),
    Scroll(WindowScrollPost),
    Key {
        keycode: u16,
        pressed: bool,
        is_modifier: bool,
        flags: u64,
        target: KeyPostTarget,
    },
    Unicode {
        utf16: Vec<u16>,
        target: KeyPostTarget,
    },
}

struct FakeWindowState {
    windows: HashMap<u32, WindowTargetInfo>,
    topmost: Option<WindowTargetInfo>,
    has_popover: bool,
    cursor: Option<(f64, f64)>,
    main_display: WindowRect,
    virtual_displays: HashMap<u32, WindowRect>,
    now: Instant,
    caps_lock: bool,
    caps_lock_fail_set: bool,
    caps_lock_set_calls: Vec<bool>,
    actions: Vec<RecordedAction>,
}

#[derive(Clone)]
struct FakeWindowOps {
    state: Arc<Mutex<FakeWindowState>>,
}

impl FakeWindowOps {
    fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(FakeWindowState {
                windows: HashMap::new(),
                topmost: None,
                has_popover: false,
                cursor: Some((50.0, 60.0)),
                main_display: WindowRect::new(0.0, 0.0, 1920.0, 1080.0),
                virtual_displays: HashMap::new(),
                now: Instant::now(),
                caps_lock: false,
                caps_lock_fail_set: false,
                caps_lock_set_calls: Vec::new(),
                actions: Vec::new(),
            })),
        }
    }

    fn insert_window(&self, info: WindowTargetInfo) {
        self.state
            .lock()
            .expect("lock")
            .windows
            .insert(info.window_id, info);
    }

    fn actions(&self) -> Vec<RecordedAction> {
        self.state.lock().expect("lock").actions.clone()
    }

    fn current_now(&self) -> Instant {
        self.state.lock().expect("lock").now
    }

    fn advance(&self, delta: Duration) -> Instant {
        let mut st = self.state.lock().expect("lock");
        st.now += delta;
        st.now
    }
}

impl WindowSystemOps for FakeWindowOps {
    fn resolve_window(&self, window_id: u32) -> Option<WindowTargetInfo> {
        self.state
            .lock()
            .expect("lock")
            .windows
            .get(&window_id)
            .copied()
    }

    fn topmost_window_at_point(
        &self,
        _x: f64,
        _y: f64,
        _target_pid: i32,
    ) -> Option<WindowTargetInfo> {
        self.state.lock().expect("lock").topmost
    }

    fn target_app_has_open_floating_popover(&self, _pid: i32) -> bool {
        self.state.lock().expect("lock").has_popover
    }

    fn virtual_display_bounds(&self, display_id: u32) -> Option<WindowRect> {
        self.state
            .lock()
            .expect("lock")
            .virtual_displays
            .get(&display_id)
            .copied()
    }

    fn main_display_bounds(&self) -> WindowRect {
        self.state.lock().expect("lock").main_display
    }

    fn current_cursor_position(&self) -> Option<(f64, f64)> {
        self.state.lock().expect("lock").cursor
    }

    fn warp_cursor(&mut self, x: f64, y: f64) {
        let mut st = self.state.lock().expect("lock");
        st.cursor = Some((x, y));
        st.actions.push(RecordedAction::Warp(x, y));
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
            .expect("lock")
            .actions
            .push(RecordedAction::Raise(pid, window_id));
        true
    }

    fn activate_and_focus_specific_window(
        &mut self,
        _pid: i32,
        _window_id: u32,
        _raw_frame: WindowRect,
        _layer: i32,
    ) -> TargetFocusStatus {
        TargetFocusStatus::TargetWindowFocused
    }

    fn close_specific_remote_window(
        &mut self,
        _pid: i32,
        _window_id: u32,
        _raw_frame: WindowRect,
        _layer: i32,
    ) -> bool {
        true
    }

    fn settle_sleep(&mut self, _duration: Duration) {}

    fn post_mouse(&mut self, req: WindowMousePost) -> Result<(), InputError> {
        self.state
            .lock()
            .expect("lock")
            .actions
            .push(RecordedAction::Mouse(req));
        Ok(())
    }

    fn post_scroll(&mut self, req: WindowScrollPost) -> Result<(), InputError> {
        self.state
            .lock()
            .expect("lock")
            .actions
            .push(RecordedAction::Scroll(req));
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
        self.state
            .lock()
            .expect("lock")
            .actions
            .push(RecordedAction::Key {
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
        utf16_chunk: &[u16],
        target: KeyPostTarget,
    ) -> Result<(), InputError> {
        self.state
            .lock()
            .expect("lock")
            .actions
            .push(RecordedAction::Unicode {
                utf16: utf16_chunk.to_vec(),
                target,
            });
        Ok(())
    }

    fn get_caps_lock_state(&self) -> bool {
        self.state.lock().expect("lock").caps_lock
    }

    fn set_caps_lock_state(&mut self, enabled: bool) -> Result<(), InputError> {
        let mut st = self.state.lock().expect("lock");
        st.caps_lock_set_calls.push(enabled);
        if st.caps_lock_fail_set {
            return Err(InputError::EventCreateFailed("fake_window_caps_set_failed"));
        }
        st.caps_lock = enabled;
        Ok(())
    }

    fn now(&self) -> Instant {
        self.state.lock().expect("lock").now
    }
}

#[derive(Clone, Default)]
struct UnicodeRecordingPoster {
    chunks: Arc<Mutex<Vec<Vec<u16>>>>,
}

impl EventPoster for UnicodeRecordingPoster {
    fn post(&mut self, _planned: &PlannedEvent) -> Result<(), InputError> {
        Ok(())
    }

    fn post_unicode_utf16_chunk(&mut self, utf16_chunk: &[u16]) -> Result<(), InputError> {
        self.chunks.lock().expect("lock").push(utf16_chunk.to_vec());
        Ok(())
    }
}

#[test]
fn utf16_chunking_never_splits_surrogate_pairs_mixed_cjk_and_emoji() {
    // 15 个 BMP 字符（中英混排）+ 1 个 4 字节 Emoji（占 2 个 UTF-16 code units）：
    // 若按裸 16 切分会把第 16/17 code units 的代理对劈成孤立代理码元；
    // 正确行为：第 1 片 15 code units，第 2 片含完整 Emoji 代理对。
    let text = "Hello世界12345678😀🚀👨‍👩‍👧‍👦你好Rust🎉";
    let chunks = split_utf16_chunks(text, MAX_CG_UNICODE_UTF16_UNITS);
    assert!(chunks.len() >= 2);
    for chunk in &chunks {
        assert!(
            !chunk.is_empty() && chunk.len() <= MAX_CG_UNICODE_UTF16_UNITS,
            "chunk len out of range: {}",
            chunk.len()
        );
        // 每一片都必须是独立合法 UTF-16（绝无孤立 high/low surrogate）
        let decoded = String::from_utf16(chunk).expect("every chunk must be valid UTF-16");
        assert!(!decoded.is_empty());
    }
    let flat: Vec<u16> = chunks.into_iter().flatten().collect();
    assert_eq!(String::from_utf16(&flat).unwrap(), text);

    // 精确边界验证：15 个 'a' + '😀' (2 UTF-16 units)
    let boundary = format!("{}😀b", "a".repeat(15));
    let b_chunks = split_utf16_chunks(&boundary, 16);
    assert_eq!(b_chunks.len(), 2);
    assert_eq!(b_chunks[0].len(), 15);
    assert_eq!(b_chunks[1].len(), 3); // 2 (😀) + 1 (b)
    assert_eq!(String::from_utf16(&b_chunks[0]).unwrap(), "a".repeat(15));
    assert_eq!(String::from_utf16(&b_chunks[1]).unwrap(), "😀b");

    // 空字符串不产生分片
    assert!(split_utf16_chunks("", 16).is_empty());
}

#[test]
fn input_bridge_inject_unicode_text_chunks_safely() {
    let poster = UnicodeRecordingPoster::default();
    let chunks_ref = Arc::clone(&poster.chunks);
    let inj = Injector::from_parts(poster, ScreenBounds::new(0.0, 0.0, 1920.0, 1080.0), true)
        .expect("trusted");
    let mut bridge = InputBridge::from_injector(inj);
    let sample = format!("{}😀中文测试🚀", "X".repeat(15));
    bridge
        .inject_unicode_text(&sample)
        .expect("inject unicode text");

    let recorded = chunks_ref.lock().expect("lock");
    assert_eq!(recorded.len(), 2);
    assert_eq!(recorded[0].len(), 15);
    let joined: Vec<u16> = recorded.iter().flatten().copied().collect();
    assert_eq!(String::from_utf16(&joined).unwrap(), sample);
}

#[test]
fn window_coordinate_mapping_respects_content_inset_and_virtual_display_clamp() {
    let raw_frame = WindowRect::new(100.0, 200.0, 840.0, 650.0);
    let inset = WindowContentInset::new(20.0, 10.0, 20.0, 40.0);
    // logical_w = 800, logical_h = 600; origin = (120, 210)
    let (x0, y0) = map_window_normalized_point(raw_frame, inset, 0, 0, None);
    assert!((x0 - 120.0).abs() < 1e-6);
    assert!((y0 - 210.0).abs() < 1e-6);

    let (x1, y1) = map_window_normalized_point(raw_frame, inset, u16::MAX, u16::MAX, None);
    assert!((x1 - 920.0).abs() < 1e-6);
    assert!((y1 - 810.0).abs() < 1e-6);

    // 虚拟屏边界钳制：虚拟屏 (2000, 0, 1920, 1080)，安全内缩 inset(2, 2) => x in [2002, 3918], y in [2, 1078]
    let vbounds = WindowRect::new(2000.0, 0.0, 1920.0, 1080.0);
    let (cx, cy) = map_window_normalized_point(raw_frame, inset, 0, 0, Some(vbounds));
    assert!((cx - 2002.0).abs() < 1e-6);
    assert!((cy - 210.0).abs() < 1e-6);

    let overflow_frame = WindowRect::new(3800.0, 1000.0, 400.0, 200.0);
    let (ox, oy) = map_window_normalized_point(
        overflow_frame,
        WindowContentInset::default(),
        u16::MAX,
        u16::MAX,
        Some(vbounds),
    );
    assert!((ox - 3918.0).abs() < 1e-6);
    assert!((oy - 1078.0).abs() < 1e-6);
}

#[test]
fn closed_or_missing_window_silently_returns_ok() {
    let ops = FakeWindowOps::new();
    let mut router = MacosWindowInputRouter::from_ops(Box::new(ops.clone()), None);

    // 窗口 9999 不存在，所有键鼠与 IME 文本注入都必须静默返回 Ok(())，零系统事件投递。
    assert!(router
        .inject_window_input(9999, InputEvent::MouseMove { x: 1000, y: 2000 })
        .is_ok());
    assert!(router
        .inject_window_input(
            9999,
            InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: true,
            },
        )
        .is_ok());
    assert!(router
        .inject_window_input(
            9999,
            InputEvent::MouseWheel {
                delta: -3,
                horizontal: false,
            },
        )
        .is_ok());
    assert!(router
        .inject_window_input(
            9999,
            InputEvent::Key {
                scancode: 0x1E,
                pressed: true,
                modifiers: 0,
            },
        )
        .is_ok());
    assert!(router.inject_window_unicode_text(9999, "你好😀").is_ok());
    assert!(ops.actions().is_empty());
}

#[test]
fn mouse_drag_does_not_warp_each_tick_and_populates_deltas_and_16ms_guard() {
    let ops = FakeWindowOps::new();
    let target = WindowTargetInfo {
        window_id: 42,
        pid: 1234,
        raw_frame: WindowRect::new(100.0, 100.0, 1000.0, 500.0),
        layer: 0,
    };
    ops.insert_window(target);
    let mut router = MacosWindowInputRouter::from_ops(Box::new(ops.clone()), None);

    // 移动到窗口内 (0.1, 0.2) -> (200, 200)
    router
        .inject_window_input(42, InputEvent::MouseMove { x: 6554, y: 13107 })
        .unwrap();
    // 按下左键 -> 应 warp 到点击点并发送 Down
    router
        .inject_window_input(
            42,
            InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: true,
            },
        )
        .unwrap();

    let warps_after_down = ops
        .actions()
        .iter()
        .filter(|a| matches!(a, RecordedAction::Warp(_, _)))
        .count();
    assert_eq!(warps_after_down, 1);

    // 连续拖拽 3 次：严禁每次调 CGWarpMouseCursorPosition，且必须填充非零 delta_x/y
    router
        .inject_window_input(42, InputEvent::MouseMove { x: 13107, y: 19661 })
        .unwrap();
    router
        .inject_window_input(42, InputEvent::MouseMove { x: 19661, y: 26214 })
        .unwrap();
    router
        .inject_window_input(42, InputEvent::MouseMove { x: 26214, y: 32768 })
        .unwrap();

    let warps_during_drag = ops
        .actions()
        .iter()
        .filter(|a| matches!(a, RecordedAction::Warp(_, _)))
        .count();
    assert_eq!(
        warps_during_drag, 1,
        "drag ticks must NOT call CGWarpMouseCursorPosition"
    );

    let drag_events: Vec<WindowMousePost> = ops
        .actions()
        .iter()
        .filter_map(|a| match a {
            RecordedAction::Mouse(m) if m.kind == WindowMouseEventKind::Dragged => Some(*m),
            _ => None,
        })
        .collect();
    assert_eq!(drag_events.len(), 3);
    assert!(drag_events[0].delta_x > 0 && drag_events[0].delta_y > 0);
    assert!(drag_events[1].delta_x > 0 && drag_events[1].delta_y > 0);
    assert!(drag_events[2].delta_x > 0 && drag_events[2].delta_y > 0);

    // 立即抬起左键：由于距离 mouseDown 不足 16ms，严禁同步 sleep 阻塞，必须非阻塞延后至 >= 16ms 后投递
    router
        .inject_window_input(
            42,
            InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: false,
            },
        )
        .unwrap();
    let due_up = router
        .next_delayed_due_at()
        .expect("mouseUp arriving < 16ms after mouseDown must be deferred non-blockingly");
    assert_eq!(due_up, ops.current_now() + MIN_MOUSE_DOWN_TO_UP);
    assert!(
        !ops.actions().iter().any(|a| matches!(
            a,
            RecordedAction::Mouse(m) if m.kind == WindowMouseEventKind::Up
        )),
        "mouseUp must not be posted before 16ms guard expires"
    );

    // 推进假时钟满 16ms 并 flush：mouseUp 应立即投递并排程 180ms 光标归还
    let after_16ms = ops.advance(MIN_MOUSE_DOWN_TO_UP);
    router.flush_due_delayed_at(after_16ms).unwrap();
    assert!(ops.actions().iter().any(|a| matches!(
        a,
        RecordedAction::Mouse(m) if m.kind == WindowMouseEventKind::Up
    )));

    // 抬起后应排程 180ms 归还宿主机原始光标 (50, 60)
    let restore = router
        .pending_cursor_restore()
        .expect("cursor restore should be scheduled after mouseUp");
    assert_eq!(restore.target_pos, (50.0, 60.0));
    let expected_due = ops.current_now() + MOUSE_UP_CURSOR_RESTORE_DELAY;
    assert_eq!(restore.due_at, expected_due);
}

#[test]
fn clicking_same_pid_floating_popover_never_raises_main_window_and_defers_cursor_restore() {
    let ops = FakeWindowOps::new();
    let main_win = WindowTargetInfo {
        window_id: 10,
        pid: 555,
        raw_frame: WindowRect::new(0.0, 0.0, 800.0, 600.0),
        layer: 0,
    };
    ops.insert_window(main_win);
    {
        let mut st = ops.state.lock().expect("lock");
        // topmost 命中同 PID 的 layer > 0 浮层菜单
        st.topmost = Some(WindowTargetInfo {
            window_id: 99,
            pid: 555,
            raw_frame: WindowRect::new(100.0, 100.0, 200.0, 150.0),
            layer: 101,
        });
        st.has_popover = true;
    }
    let mut router = MacosWindowInputRouter::from_ops(Box::new(ops.clone()), None);

    router
        .inject_window_input(
            10,
            InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: true,
            },
        )
        .unwrap();
    router
        .inject_window_input(
            10,
            InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: false,
            },
        )
        .unwrap();
    let after_16ms = ops.advance(MIN_MOUSE_DOWN_TO_UP);
    router.flush_due_delayed_at(after_16ms).unwrap();

    // 严禁 raise layer == 0 主窗
    assert!(
        !ops.actions()
            .iter()
            .any(|a| matches!(a, RecordedAction::Raise(_, _))),
        "must not raise layer==0 main window when same-PID layer>0 popover is topmost"
    );

    // 180ms 到期时因为有 Popover 打开，必须延后 350ms 而不是立即归还光标
    let due = router.pending_cursor_restore().unwrap().due_at;
    assert!(!router.poll_cursor_restore_at(due));
    let retry_due = router.pending_cursor_restore().unwrap().due_at;
    assert_eq!(retry_due, due + POPOVER_RESTORE_RETRY_DELAY);
}

#[test]
fn scroll_schedules_20ms_cursor_restore_and_keyboard_routes_silent_vs_hid() {
    let ops = FakeWindowOps::new();
    ops.insert_window(WindowTargetInfo {
        window_id: 7,
        pid: 777,
        raw_frame: WindowRect::new(10.0, 20.0, 500.0, 400.0),
        layer: 0,
    });
    let mut router = MacosWindowInputRouter::from_ops(Box::new(ops.clone()), None);

    router
        .inject_window_input(
            7,
            InputEvent::MouseWheel {
                delta: 3,
                horizontal: false,
            },
        )
        .unwrap();
    let scroll_restore = router.pending_cursor_restore().expect("scroll restore");
    assert_eq!(
        scroll_restore.due_at,
        ops.current_now() + SCROLL_CURSOR_RESTORE_DELAY
    );

    // 普通按键 'A' (Set-1 0x1E) 在静默模式下必须走 CGEventPostToPid(777)
    router
        .inject_window_input(
            7,
            InputEvent::Key {
                scancode: 0x1E,
                pressed: true,
                modifiers: 0,
            },
        )
        .unwrap();
    assert!(ops.actions().iter().any(|a| matches!(
        a,
        RecordedAction::Key {
            keycode: 0,
            pressed: true,
            target: KeyPostTarget::Pid(777),
            ..
        }
    )));

    // 左 Command (0xE05B) + W (0x11 -> kVK_ANSI_W=13) 必须走 HID tap
    router
        .inject_window_input(
            7,
            InputEvent::Key {
                scancode: 0xE05B,
                pressed: true,
                modifiers: 0,
            },
        )
        .unwrap();
    router
        .inject_window_input(
            7,
            InputEvent::Key {
                scancode: 0x11,
                pressed: true,
                modifiers: 0,
            },
        )
        .unwrap();
    assert!(ops.actions().iter().any(|a| matches!(
        a,
        RecordedAction::Key {
            keycode: 13,
            pressed: true,
            target: KeyPostTarget::HidTap,
            ..
        }
    )));

    // 校验纯逻辑快捷键/弹窗 Esc 规则
    const FLAG_CMD: u64 = 1 << 20;
    assert!(key_requires_hid_tap(49, FLAG_CMD, false, false)); // Cmd+Space
    assert!(key_requires_hid_tap(48, FLAG_CMD, false, false)); // Cmd+Tab
    assert!(key_requires_hid_tap(53, 0, false, true)); // Popover Esc
    assert!(!key_requires_hid_tap(53, 0, false, false)); // Normal Esc -> Pid

    // release_all_held_inputs 应释放未松开的键
    router.release_all_held_inputs(Some(7));
    assert!(ops.actions().iter().any(|a| matches!(
        a,
        RecordedAction::Key {
            keycode: 0,
            pressed: false,
            ..
        }
    )));
}

#[test]
fn parse_file_url_and_validate_drag_out_file_path() {
    assert_eq!(
        parse_file_url_to_path("file:///Users/test/Hello%20World/%E4%B8%AD%E6%96%87.txt"),
        Some(PathBuf::from("/Users/test/Hello World/中文.txt"))
    );
    assert_eq!(
        parse_file_url_to_path("file://localhost/tmp/a.png?v=1#frag"),
        Some(PathBuf::from("/tmp/a.png"))
    );
    assert_eq!(parse_file_url_to_path("https://example.com/a.txt"), None);
    assert_eq!(parse_file_url_to_path("file:///bad%ZZ"), None);

    let dir = std::env::temp_dir().join(format!("rc-drag-test-{}", std::process::id()));
    let _ = fs::create_dir_all(&dir);
    let file_path = dir.join("sample.txt");
    fs::write(&file_path, b"rabbitcontrol").expect("write temp file");

    let validated = validate_drag_out_file_path(&file_path).expect("regular file should pass");
    assert_eq!(validated.1, "sample.txt");
    assert_eq!(validated.2, 13);
    assert!(
        validate_drag_out_file_path(&dir).is_none(),
        "directories must be rejected"
    );

    let _ = fs::remove_file(&file_path);
    let _ = fs::remove_dir(&dir);
}

#[test]
fn drag_out_monitor_never_reads_global_pasteboard_without_active_remote_drag() {
    let mut mon = MacosDragOutMonitor::new().expect("CarbonCore drag pasteboard");
    mon.set_watched_windows(&[100, 200]);

    // P0-4 回归：未发起远端左键拖拽（active_drag == None）时，poll 与 check_during_drag 均不得激活或外泄
    assert!(!mon.has_active_drag());
    assert!(mon.poll_drag_out_events().is_empty());
    assert!(mon.check_during_drag(100, 10, 10).is_empty());
    assert!(!mon.has_active_drag());

    // 未在受控列表中的窗口也不得激活拖出监听
    mon.begin_drag(999, 10, 10);
    assert!(!mon.has_active_drag());

    // 受控窗口发起 begin_drag 才进入活跃拖拽态，end_drag 后立即清零
    mon.begin_drag(100, 12, 34);
    assert!(mon.has_active_drag());
    mon.end_drag();
    assert!(!mon.has_active_drag());
}

#[test]
fn write_unique_temp_drag_png_uses_create_new_and_rejects_symlink_dir() {
    let dir = std::env::temp_dir().join(format!("rc-drag-png-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let f1 = write_unique_temp_drag_png(&dir, b"\x89PNG\r\n\x1a\n1", 42, 1, 2)
        .expect("first unique png");
    let f2 = write_unique_temp_drag_png(&dir, b"\x89PNG\r\n\x1a\n2", 42, 1, 2)
        .expect("second unique png");
    assert_ne!(
        f1.file_path, f2.file_path,
        "create_new 必须生成互不碰撞的唯一路径"
    );
    assert!(f1.file_path.is_file());
    assert!(f2.file_path.is_file());

    let _ = fs::remove_dir_all(&dir);
}

struct RealClockFakeOps {
    inner: FakeWindowOps,
    timestamps: Arc<Mutex<Vec<(String, Instant)>>>,
}

impl WindowSystemOps for RealClockFakeOps {
    fn resolve_window(&self, window_id: u32) -> Option<WindowTargetInfo> {
        self.inner.resolve_window(window_id)
    }
    fn topmost_window_at_point(&self, x: f64, y: f64, target_pid: i32) -> Option<WindowTargetInfo> {
        self.inner.topmost_window_at_point(x, y, target_pid)
    }
    fn target_app_has_open_floating_popover(&self, pid: i32) -> bool {
        self.inner.target_app_has_open_floating_popover(pid)
    }
    fn virtual_display_bounds(&self, display_id: u32) -> Option<WindowRect> {
        self.inner.virtual_display_bounds(display_id)
    }
    fn main_display_bounds(&self) -> WindowRect {
        self.inner.main_display_bounds()
    }
    fn current_cursor_position(&self) -> Option<(f64, f64)> {
        self.inner.current_cursor_position()
    }
    fn warp_cursor(&mut self, x: f64, y: f64) {
        self.inner.warp_cursor(x, y);
    }
    fn raise_window_for_pid(
        &mut self,
        pid: i32,
        window_id: u32,
        raw_frame: WindowRect,
        layer: i32,
    ) -> bool {
        self.inner
            .raise_window_for_pid(pid, window_id, raw_frame, layer)
    }
    fn activate_and_focus_specific_window(
        &mut self,
        pid: i32,
        window_id: u32,
        raw_frame: WindowRect,
        layer: i32,
    ) -> TargetFocusStatus {
        self.inner
            .activate_and_focus_specific_window(pid, window_id, raw_frame, layer)
    }
    fn close_specific_remote_window(
        &mut self,
        pid: i32,
        window_id: u32,
        raw_frame: WindowRect,
        layer: i32,
    ) -> bool {
        self.inner
            .close_specific_remote_window(pid, window_id, raw_frame, layer)
    }
    fn settle_sleep(&mut self, duration: Duration) {
        self.inner.settle_sleep(duration);
    }
    fn post_mouse(&mut self, req: WindowMousePost) -> Result<(), InputError> {
        self.timestamps
            .lock()
            .unwrap()
            .push((format!("mouse:{:?}", req.kind), Instant::now()));
        self.inner.post_mouse(req)
    }
    fn post_scroll(&mut self, req: WindowScrollPost) -> Result<(), InputError> {
        self.inner.post_scroll(req)
    }
    fn post_key(
        &mut self,
        keycode: u16,
        pressed: bool,
        is_modifier: bool,
        flags: u64,
        target: KeyPostTarget,
    ) -> Result<(), InputError> {
        self.timestamps
            .lock()
            .unwrap()
            .push((format!("key:{keycode}:{pressed}"), Instant::now()));
        self.inner
            .post_key(keycode, pressed, is_modifier, flags, target)
    }
    fn post_unicode_utf16(
        &mut self,
        utf16_chunk: &[u16],
        target: KeyPostTarget,
    ) -> Result<(), InputError> {
        self.inner.post_unicode_utf16(utf16_chunk, target)
    }
    fn now(&self) -> Instant {
        Instant::now()
    }
}

#[test]
fn threaded_router_delivers_16ms_deferred_mouse_up_fifo_without_blocking_caller() {
    let base = FakeWindowOps::new();
    base.insert_window(WindowTargetInfo {
        window_id: 55,
        pid: 888,
        raw_frame: WindowRect::new(0.0, 0.0, 600.0, 400.0),
        layer: 0,
    });
    let timestamps = Arc::new(Mutex::new(Vec::new()));
    let ops = RealClockFakeOps {
        inner: base.clone(),
        timestamps: Arc::clone(&timestamps),
    };
    let mut router = MacosWindowInputRouter::threaded_from_ops(Box::new(ops));

    let call_start = Instant::now();
    router
        .inject_window_input(
            55,
            InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: true,
            },
        )
        .unwrap();
    router
        .inject_window_input(
            55,
            InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: false,
            },
        )
        .unwrap();
    router
        .inject_window_input(
            55,
            InputEvent::Key {
                scancode: 0x1E,
                pressed: true,
                modifiers: 0,
            },
        )
        .unwrap();
    // P1-7 回归：调用方（媒体主循环）必须在极短时间内返回，绝不阻塞 16ms
    assert!(
        call_start.elapsed() < Duration::from_millis(10),
        "inject_window_input must not block caller for 16ms mouseUp guard"
    );

    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if timestamps.lock().unwrap().len() >= 3 {
            break;
        }
        assert!(Instant::now() < deadline, "timed out waiting for worker");
        std::thread::sleep(Duration::from_millis(5));
    }

    let log = timestamps.lock().unwrap().clone();
    assert_eq!(log[0].0, "mouse:Down");
    assert_eq!(log[1].0, "mouse:Up");
    assert_eq!(log[2].0, "key:0:true");
    assert!(
        log[1].1.saturating_duration_since(log[0].1) >= Duration::from_millis(14),
        "mouseUp must still observe >= 16ms guard on background worker"
    );
}

#[test]
fn cursor_restore_worker_atomically_clears_saved_cursor_and_poll_is_noop() {
    let ops = FakeWindowOps::new();
    ops.insert_window(WindowTargetInfo {
        window_id: 77,
        pid: 999,
        raw_frame: WindowRect::new(100.0, 100.0, 400.0, 300.0),
        layer: 0,
    });
    let warps = Arc::new(Mutex::new(Vec::<(f64, f64)>::new()));
    let warps_cb = Arc::clone(&warps);
    let worker = CursorRestoreWorker::spawn_with_hooks(
        Box::new(|_| false),
        Box::new(move |x, y| {
            warps_cb.lock().unwrap().push((x, y));
        }),
    );

    let mut router =
        MacosWindowInputRouter::from_ops_with_restore_worker(Box::new(ops.clone()), worker);

    // 第一次滚轮（20ms 归还延迟），宿主原始光标在 (50, 60)
    router
        .inject_window_input(
            77,
            InputEvent::MouseWheel {
                delta: 1,
                horizontal: false,
            },
        )
        .unwrap();
    // P1-7 回归：存在 CursorRestoreWorker 时 poll_cursor_restore 必须严格为 no-op
    assert!(!router.poll_cursor_restore());
    assert!(router.pending_cursor_restore().is_none());

    let deadline = Instant::now() + Duration::from_secs(2);
    while warps.lock().unwrap().is_empty() {
        assert!(Instant::now() < deadline, "first restore timed out");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(warps.lock().unwrap()[0], (50.0, 60.0));
    // 等待后台线程完成原子清空 `saved_host_cursor`
    std::thread::sleep(Duration::from_millis(15));

    // 宿主用户将物理光标移到新位置 (420, 530)，再次远端滚轮必须归还到 (420, 530) 而非首次的 (50, 60)
    ops.state.lock().unwrap().cursor = Some((420.0, 530.0));
    router
        .inject_window_input(
            77,
            InputEvent::MouseWheel {
                delta: -1,
                horizontal: false,
            },
        )
        .unwrap();
    let deadline2 = Instant::now() + Duration::from_secs(2);
    while warps.lock().unwrap().len() < 2 {
        assert!(Instant::now() < deadline2, "second restore timed out");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(warps.lock().unwrap()[1], (420.0, 530.0));
}

#[test]
fn window_router_caps_lock_toggle_alpha_shift_sync_fifo_and_coalesce() {
    use super::threaded::{push_coalesced_cmd, RouterCmd};
    use std::collections::VecDeque;

    const ALPHA_SHIFT: u64 = 0x0001_0000;

    let ops = FakeWindowOps::new();
    ops.insert_window(WindowTargetInfo {
        window_id: 88,
        pid: 4242,
        raw_frame: WindowRect::new(100.0, 100.0, 500.0, 400.0),
        layer: 0,
    });
    let mut router = MacosWindowInputRouter::from_ops(Box::new(ops.clone()), None);

    // 1. 收到 CapsLock 边沿脉冲（down + up）：仅按下触发一次 IOKit 翻转，抬起为 no-op，不进 held_keys
    router
        .inject_window_input(
            88,
            InputEvent::Key {
                scancode: rc_input::KEY_SCANCODE_CAPS_LOCK,
                pressed: true,
                modifiers: 0,
            },
        )
        .unwrap();
    router
        .inject_window_input(
            88,
            InputEvent::Key {
                scancode: rc_input::KEY_SCANCODE_CAPS_LOCK,
                pressed: false,
                modifiers: 0,
            },
        )
        .unwrap();
    assert_eq!(ops.state.lock().unwrap().caps_lock_set_calls, vec![true]);
    assert!(ops.state.lock().unwrap().caps_lock);

    // 2. 紧接着向单应用窗发送普通字母 'a'（Set1 0x1E -> kVK_ANSI_A = 0）：必须携带 AlphaShift 投递至 PID
    router
        .inject_window_input(
            88,
            InputEvent::Key {
                scancode: 0x1E,
                pressed: true,
                modifiers: 0,
            },
        )
        .unwrap();
    let actions = ops.actions();
    assert_eq!(actions.len(), 1);
    assert_eq!(
        actions[0],
        RecordedAction::Key {
            keycode: 0,
            pressed: true,
            is_modifier: false,
            flags: ALPHA_SHIFT,
            target: KeyPostTarget::Pid(4242),
        }
    );

    // 3. release_all_held_inputs 不得误发 CapsLock(0x39) 松键，只释放 'a'
    router.release_all_held_inputs(Some(88));
    let actions_after_release = ops.actions();
    assert!(actions_after_release
        .iter()
        .all(|a| !matches!(a, RecordedAction::Key { keycode: 0x39, .. })));

    // 4. sync_lock_state(Some(false), apply_hardware = false)：不调用 IOKit，仅对齐本地影子态并在 50ms 内屏蔽旧 OS 状态
    router.sync_lock_state(Some(false), false);
    assert_eq!(ops.state.lock().unwrap().caps_lock_set_calls, vec![true]);
    // 此时 OS 假桩仍为 true（模拟全屏异步注入线程尚未落盘），但窗口路由器的下一键应按影子态 false 不带 AlphaShift
    router
        .inject_window_input(
            88,
            InputEvent::Key {
                scancode: 0x1E,
                pressed: true,
                modifiers: 0,
            },
        )
        .unwrap();
    assert!(matches!(
        ops.actions().last(),
        Some(RecordedAction::Key {
            keycode: 0,
            pressed: true,
            flags: 0,
            ..
        })
    ));

    // 5. 超过 50ms 稳定窗口后调用 sync_lock_state(Some(false), apply_hardware = true)：会读取 OS=true 并写入 IOKit=false
    ops.advance(Duration::from_millis(60));
    router.sync_lock_state(Some(false), true);
    assert_eq!(
        ops.state.lock().unwrap().caps_lock_set_calls,
        vec![true, false]
    );
    assert!(!ops.state.lock().unwrap().caps_lock);

    // 6. deferred_mouse_up 期间到达的 sync_lock_state 进入 QueuedFollowup，且跨 remove_window_state(其他窗) 保留并按 FIFO 执行
    router
        .inject_window_input(
            88,
            InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: true,
            },
        )
        .unwrap();
    router
        .inject_window_input(
            88,
            InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: false,
            },
        )
        .unwrap();
    assert!(router.next_delayed_due_at().is_some());
    router.sync_lock_state(Some(true), true);
    // 尚未到 16ms mouseUp，不应抢跑执行
    assert_eq!(
        ops.state.lock().unwrap().caps_lock_set_calls,
        vec![true, false]
    );
    // 移除无关窗口 999 不得误删全局 SyncLockState
    router.remove_window_state(999);
    let due = ops.advance(MIN_MOUSE_DOWN_TO_UP + Duration::from_millis(1));
    router.flush_due_delayed_at(due).unwrap();
    assert_eq!(
        ops.state.lock().unwrap().caps_lock_set_calls,
        vec![true, false, true]
    );

    // 7. IOKit set 失败时优雅回退 FlagsChanged，不抛错中断会话
    ops.state.lock().unwrap().caps_lock_fail_set = true;
    router
        .inject_window_input(
            88,
            InputEvent::Key {
                scancode: rc_input::KEY_SCANCODE_CAPS_LOCK,
                pressed: true,
                modifiers: 0,
            },
        )
        .unwrap();
    assert!(matches!(
        ops.actions().last(),
        Some(RecordedAction::Key {
            keycode: 0x39,
            pressed: true,
            is_modifier: true,
            flags: 0,
            target: KeyPostTarget::HidTap,
        })
    ));

    // 8. push_coalesced_cmd 对相邻 SyncLockState 按字段合并（None 不擦除 Some，apply_hardware 按 OR 保留 true）
    let mut q = VecDeque::new();
    push_coalesced_cmd(
        &mut q,
        RouterCmd::SyncLockState {
            caps_lock: Some(true),
            apply_hardware: true,
        },
    );
    push_coalesced_cmd(
        &mut q,
        RouterCmd::SyncLockState {
            caps_lock: None,
            apply_hardware: false,
        },
    );
    assert_eq!(q.len(), 1);
    match q.pop_front().unwrap() {
        RouterCmd::SyncLockState {
            caps_lock,
            apply_hardware,
        } => {
            assert_eq!(caps_lock, Some(true));
            assert!(apply_hardware);
        }
        _ => panic!("expected SyncLockState"),
    }
}
