use super::*;
use crate::plan::{PlannedEvent, PlannedMouseKind};
use std::sync::{Arc, Mutex};

/// 假投递器（复刻 injector.rs 测试的做法：只记录，不碰系统）。
///
/// 与 injector.rs 不同，这里用 `Arc<Mutex>` 而不是 `Rc<RefCell>`：
/// `rc_input::InputInjector` 的超特征要求 `Send`，桥接的假投递器
/// 必须同样可跨线程。
#[derive(Clone, Default)]
struct FakePoster {
    posted: Arc<Mutex<Vec<PlannedEvent>>>,
}

impl EventPoster for FakePoster {
    fn post(&mut self, planned: &PlannedEvent) -> std::result::Result<(), InputError> {
        self.posted.lock().expect("posted").push(*planned);
        Ok(())
    }
}

fn bridge_with(screen: ScreenBounds) -> (InputBridge<FakePoster>, Arc<Mutex<Vec<PlannedEvent>>>) {
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let poster = FakePoster {
        posted: Arc::clone(&recorded),
    };
    let injector = Injector::from_parts(poster, screen, true).expect("trusted parts");
    (InputBridge::from_injector(injector), recorded)
}

/// 生产形态满足 trait 契约的 `Send` 超特征（CgPoster 的 Send 见 ffi）。
#[test]
fn production_bridge_is_send() {
    fn assert_send<T: Send>() {}
    assert_send::<InputBridge>();
}

/// I4 反归一化：0/65535 与联合边界端点精确对齐（含负原点副屏）。
#[test]
fn bridge_maps_normalized_move_into_bounds() {
    let (mut bridge, recorded) = bridge_with(ScreenBounds::new(-1920.0, 0.0, 4480.0, 1080.0));
    bridge
        .inject(&[
            InputEvent::MouseMove { x: 0, y: 0 },
            InputEvent::MouseMove {
                x: u16::MAX,
                y: u16::MAX,
            },
            InputEvent::MouseMove { x: 32768, y: 32768 },
        ])
        .expect("inject moves");

    let posted = recorded.lock().expect("posted");
    assert_eq!(posted.len(), 3);
    // 端点对齐：0 ↦ 左上（负原点），65535 ↦ 右下角
    assert_eq!(
        posted[0],
        PlannedEvent::Mouse {
            kind: PlannedMouseKind::Moved,
            button: PointerButtonKind::Left,
            x: -1920.0,
            y: 0.0,
        }
    );
    let PlannedEvent::Mouse { x, y, .. } = posted[1] else {
        panic!("must be Mouse");
    };
    assert!((x - 2559.0).abs() < 0.1, "x={x}");
    assert!((y - 1079.0).abs() < 0.1, "y={y}");
    // 中心落在联合边界中部
    let PlannedEvent::Mouse { x, y, .. } = posted[2] else {
        panic!("must be Mouse");
    };
    assert!(
        x > -1920.0 && x < 2560.0 && y > 0.0 && y < 1080.0,
        "({x},{y})"
    );
}

/// set_screen_size 覆盖宽高、保留原点：映射随新尺寸重算。
#[test]
fn bridge_set_screen_size_remaps() {
    let (mut bridge, recorded) = bridge_with(ScreenBounds::new(0.0, 0.0, 1920.0, 1080.0));
    bridge.set_screen_size(100, 200);
    assert_eq!(
        bridge.screen_bounds(),
        ScreenBounds::new(0.0, 0.0, 100.0, 200.0)
    );
    bridge
        .inject(&[InputEvent::MouseMove {
            x: u16::MAX,
            y: u16::MAX,
        }])
        .unwrap();
    let posted = recorded.lock().expect("posted");
    let PlannedEvent::Mouse { x, y, .. } = posted[0] else {
        panic!("must be Mouse");
    };
    assert!(
        (x - 99.0).abs() < 0.01 && (y - 199.0).abs() < 0.01,
        "({x},{y})"
    );
}

/// 放大分辨率（1512x982 -> 1800x1169）后，set_screen_size 必须同步更新
/// Injector::screen_bounds，点击右下角附近 (1799, 1168) 不得被旧边界钳制。
#[test]
fn bridge_set_screen_size_updates_injector_bounds_without_clamping() {
    let (mut bridge, recorded) = bridge_with(ScreenBounds::new(0.0, 0.0, 1512.0, 982.0));
    bridge.set_screen_size(1800, 1169);
    assert_eq!(
        bridge.screen_bounds(),
        ScreenBounds::new(0.0, 0.0, 1800.0, 1169.0)
    );
    assert_eq!(
        bridge.injector.screen_bounds(),
        ScreenBounds::new(0.0, 0.0, 1800.0, 1169.0)
    );
    bridge
        .inject(&[
            InputEvent::MouseMove {
                x: u16::MAX,
                y: u16::MAX,
            },
            InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: true,
            },
        ])
        .expect("inject near expanded bottom-right");
    let posted = recorded.lock().expect("posted");
    assert_eq!(posted.len(), 2);
    let PlannedEvent::Mouse { x: mx, y: my, .. } = posted[0] else {
        panic!("must be MouseMove");
    };
    assert!(
        (mx - 1799.0).abs() < 0.01 && (my - 1168.0).abs() < 0.01,
        "放大分辨率后移动坐标不得被旧 1512x982 边界钳制，实际 ({mx},{my})"
    );
    let PlannedEvent::Mouse {
        kind,
        button,
        x: bx,
        y: by,
    } = posted[1]
    else {
        panic!("must be MouseButton");
    };
    assert_eq!(kind, PlannedMouseKind::Down);
    assert_eq!(button, PointerButtonKind::Left);
    assert!(
        (bx - 1799.0).abs() < 0.01 && (by - 1168.0).abs() < 0.01,
        "放大分辨率后点击坐标不得被旧 1512x982 边界钳制，实际 ({bx},{by})"
    );
}

/// 按钮：批内移动后的按钮用该坐标；中键与侧键 X1/X2 均正确映射投递。
#[test]
fn bridge_buttons_use_latest_position_and_support_side_buttons() {
    let (mut bridge, recorded) = bridge_with(ScreenBounds::new(0.0, 0.0, 1000.0, 1000.0));
    bridge
        .inject(&[
            InputEvent::MouseMove { x: 32768, y: 32768 },
            InputEvent::MouseButton {
                button: MouseButton::Right,
                pressed: true,
            },
        ])
        .unwrap();
    let (mx, my) = {
        let posted = recorded.lock().expect("posted");
        let PlannedEvent::Mouse { kind, button, x, y } = posted[1] else {
            panic!("must be Mouse");
        };
        assert_eq!(kind, PlannedMouseKind::Down);
        assert_eq!(button, PointerButtonKind::Right);
        let PlannedEvent::Mouse { x: mx, y: my, .. } = posted[0] else {
            panic!("must be Mouse");
        };
        assert_eq!((x, y), (mx, my));
        (mx, my)
    };

    // X1 / X2：正确映射为 PointerButtonKind::X1 / X2 且沿用最近移动坐标
    for (button, expected) in [
        (MouseButton::X1, PointerButtonKind::X1),
        (MouseButton::X2, PointerButtonKind::X2),
    ] {
        recorded.lock().expect("posted").clear();
        bridge
            .inject(&[
                InputEvent::MouseButton {
                    button,
                    pressed: true,
                },
                InputEvent::MouseButton {
                    button,
                    pressed: false,
                },
            ])
            .unwrap();
        let posted = recorded.lock().expect("posted");
        assert_eq!(
            *posted,
            vec![
                PlannedEvent::Mouse {
                    kind: PlannedMouseKind::Down,
                    button: expected,
                    x: mx,
                    y: my,
                },
                PlannedEvent::Mouse {
                    kind: PlannedMouseKind::Up,
                    button: expected,
                    x: mx,
                    y: my,
                },
            ]
        );
    }
}

/// 没有任何移动时，按钮退到屏幕中心（确定性兜底路径）。
#[test]
fn bridge_button_without_prior_move_falls_back_to_center() {
    let (mut bridge, recorded) = bridge_with(ScreenBounds::new(100.0, 50.0, 1000.0, 500.0));
    bridge
        .inject(&[InputEvent::MouseButton {
            button: MouseButton::Left,
            pressed: false,
        }])
        .unwrap();
    let posted = recorded.lock().expect("posted");
    let PlannedEvent::Mouse { x, y, .. } = posted[0] else {
        panic!("must be Mouse");
    };
    assert_eq!((x, y), (600.0, 300.0));
}

/// 滚轮符号映射：垂直正=向上，水平正(向右) → macOS dx 取负（向左正）。
#[test]
fn bridge_converts_wheel_signs() {
    let (mut bridge, recorded) = bridge_with(ScreenBounds::new(0.0, 0.0, 100.0, 100.0));
    bridge
        .inject(&[
            InputEvent::MouseWheel {
                delta: 3,
                horizontal: false,
            },
            InputEvent::MouseWheel {
                delta: 3,
                horizontal: true,
            },
        ])
        .unwrap();
    let posted = recorded.lock().expect("posted");
    assert_eq!(posted[0], PlannedEvent::Scroll { dx: 0, dy: 3 });
    assert_eq!(posted[1], PlannedEvent::Scroll { dx: -3, dy: 0 });
}

/// 像素滚轮直传：`MouseWheelPixel { dx, dy }` 原样映射为 `PlannedEvent::PixelScroll { dx, dy }`。
#[test]
fn bridge_forwards_pixel_wheel_without_sign_flip() {
    let (mut bridge, recorded) = bridge_with(ScreenBounds::new(0.0, 0.0, 100.0, 100.0));
    bridge
        .inject(&[
            InputEvent::MouseWheelPixel { dx: -4, dy: -12 },
            InputEvent::MouseWheelPixel { dx: 6, dy: 9 },
        ])
        .unwrap();
    let posted = recorded.lock().expect("posted");
    assert_eq!(posted[0], PlannedEvent::PixelScroll { dx: -4, dy: -12 });
    assert_eq!(posted[1], PlannedEvent::PixelScroll { dx: 6, dy: 9 });
}

/// 扫描码 → 逻辑键 → macOS 虚拟键码全链；未知扫描码显式报错。
#[test]
fn bridge_maps_scancode_to_virtual_key() {
    let (mut bridge, recorded) = bridge_with(ScreenBounds::new(0.0, 0.0, 100.0, 100.0));
    bridge
        .inject(&[
            InputEvent::Key {
                scancode: 0x1E, // Set 1 A
                pressed: true,
                modifiers: 0x02, // 修饰键快照由独立事件注入，这里验证透传忽略
            },
            InputEvent::Key {
                scancode: 0xE01D, // 右 Ctrl
                pressed: false,
                modifiers: 0,
            },
        ])
        .unwrap();
    let posted = recorded.lock().expect("posted");
    assert_eq!(
        posted[0],
        PlannedEvent::Key {
            keycode: 0x00, // kVK_ANSI_A
            pressed: true,
        }
    );
    assert_eq!(
        posted[1],
        PlannedEvent::Key {
            keycode: 0x3E, // kVK_RightControl
            pressed: false,
        }
    );

    let err = bridge
        .inject(&[InputEvent::Key {
            scancode: 0x7F,
            pressed: true,
            modifiers: 0,
        }])
        .unwrap_err();
    assert!(err.to_string().contains("scancode"), "{err}");
}

/// Sync 是心跳：无注入动作、不报错。
#[test]
fn bridge_sync_is_noop() {
    let (mut bridge, recorded) = bridge_with(ScreenBounds::new(0.0, 0.0, 100.0, 100.0));
    bridge
        .inject(&[InputEvent::Sync])
        .expect("sync must be a no-op");
    assert!(
        recorded.lock().expect("posted").is_empty(),
        "Sync 不得投递任何事件"
    );
}

/// 批内隔离（翻译失败）：批 [未知扫描码, A 按下, A 松开] 中未知扫描码的
/// convert 错误不得吞掉后面的松键——批尾返回首错，
/// 假投递器仍记录到两条 Key 事件且顺序保留。修复前 `?` 提前返回，
/// 坏事件之后的同批事件全部蒸发（松键丢失 = 用户端永久卡键）。
#[test]
fn convert_error_does_not_drop_sibling_key_events_in_batch() {
    let (mut bridge, recorded) = bridge_with(ScreenBounds::new(0.0, 0.0, 100.0, 100.0));
    let err = bridge
        .inject(&[
            InputEvent::Key {
                scancode: 0xFFFF,
                pressed: true,
                modifiers: 0,
            },
            InputEvent::Key {
                scancode: 0x1E, // Set 1 A
                pressed: true,
                modifiers: 0,
            },
            InputEvent::Key {
                scancode: 0x1E,
                pressed: false,
                modifiers: 0,
            },
        ])
        .expect_err("批内含未知扫描码仍必须返回错误");
    assert!(err.to_string().contains("scancode"), "{err}");

    let posted = recorded.lock().expect("posted");
    assert_eq!(
        *posted,
        vec![
            PlannedEvent::Key {
                keycode: 0x00, // kVK_ANSI_A
                pressed: true,
            },
            PlannedEvent::Key {
                keycode: 0x00, // kVK_ANSI_A
                pressed: false,
            },
        ],
        "坏事件后面的按下/松开必须照常投递且顺序不变"
    );
}

/// 可编程失败的假投递器：前 `fail_first` 次投递返回错误，之后
/// 成功；每次尝试（无论成败）都计数——验证单条投递失败不吞
/// 同批兄弟事件。
#[derive(Clone)]
struct FlakyPoster {
    posted: Arc<Mutex<Vec<PlannedEvent>>>,
    calls: Arc<Mutex<usize>>,
    /// 前 fail_first 次投递必失败。
    fail_first: usize,
}

impl EventPoster for FlakyPoster {
    fn post(&mut self, planned: &PlannedEvent) -> std::result::Result<(), InputError> {
        let mut calls = self.calls.lock().expect("calls");
        *calls += 1;
        if *calls <= self.fail_first {
            return Err(InputError::EventCreateFailed("flaky poster"));
        }
        self.posted.lock().expect("posted").push(*planned);
        Ok(())
    }
}

/// 批内隔离（投递失败）：首条投递失败后，同批后续事件仍被尝试
/// 投递，批尾返回首个错误（保留既有「macOS inject failed」包装）。
#[test]
fn inject_failure_does_not_drop_sibling_events_in_batch() {
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let calls = Arc::new(Mutex::new(0usize));
    let poster = FlakyPoster {
        posted: Arc::clone(&recorded),
        calls: Arc::clone(&calls),
        fail_first: 1,
    };
    let injector = Injector::from_parts(poster, ScreenBounds::new(0.0, 0.0, 100.0, 100.0), true)
        .expect("trusted parts");
    let mut bridge = InputBridge::from_injector(injector);

    let err = bridge
        .inject(&[
            InputEvent::MouseMove { x: 0, y: 0 },
            InputEvent::MouseMove { x: 100, y: 100 },
            InputEvent::MouseMove { x: 200, y: 200 },
        ])
        .expect_err("首条投递失败必须让本批返回错误");
    assert!(
        err.to_string().contains("macOS inject failed"),
        "应保留既有包装错误: {err}"
    );
    assert_eq!(*calls.lock().expect("calls"), 3, "三条事件都必须尝试投递");
    assert_eq!(
        recorded.lock().expect("posted").len(),
        2,
        "失败后的兄弟事件必须照常投递"
    );
}

#[derive(Clone)]
struct CursorAwarePoster {
    posted: Arc<Mutex<Vec<PlannedEvent>>>,
    cursor: Option<(f64, f64)>,
}

impl EventPoster for CursorAwarePoster {
    fn post(&mut self, planned: &PlannedEvent) -> std::result::Result<(), InputError> {
        self.posted.lock().expect("posted").push(*planned);
        Ok(())
    }

    fn current_cursor_position(&self) -> Option<(f64, f64)> {
        self.cursor
    }
}

/// 无先导鼠标移动时：优先使用投递器返回的真实系统光标坐标，避免误点屏幕中心；
/// 收到后续 MouseMove 后以最新移动位置为准。
#[test]
fn button_without_prior_move_uses_current_cursor_position_when_available() {
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let poster = CursorAwarePoster {
        posted: Arc::clone(&recorded),
        cursor: Some((320.0, 240.0)),
    };
    let injector = Injector::from_parts(poster, ScreenBounds::new(0.0, 0.0, 1920.0, 1080.0), true)
        .expect("trusted parts");
    let mut bridge = InputBridge::from_injector(injector);

    bridge
        .inject(&[InputEvent::MouseButton {
            button: MouseButton::Left,
            pressed: true,
        }])
        .expect("inject click without prior move");
    let posted = recorded.lock().expect("posted");
    assert_eq!(
        posted[0],
        PlannedEvent::Mouse {
            kind: PlannedMouseKind::Down,
            button: PointerButtonKind::Left,
            x: 320.0,
            y: 240.0,
        }
    );
}
