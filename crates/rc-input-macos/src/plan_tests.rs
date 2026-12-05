use super::*;
use crate::keymap::Key;

/// 坐标钳制：负向 / 正向越界、NaN、界内不动，以及 `plan` 层确实生效。
/// 用带左侧副屏的联合边界（负原点）覆盖多显示器场景。
#[test]
fn plan_clamps_pointer_into_screen_bounds() {
    let screen = ScreenBounds::new(-1920.0, 0.0, 1920.0 + 2560.0, 1080.0);

    // 负向越界 → 左边界
    assert_eq!(screen.clamp(-5000.0, 100.0), (-1920.0, 100.0));
    // 正向越界 → 右/下边界
    assert_eq!(screen.clamp(4000.0, 5000.0), (2560.0, 1080.0));
    // NaN → 左上角
    assert_eq!(screen.clamp(f64::NAN, f64::NAN), (-1920.0, 0.0));
    // 界内不动
    assert_eq!(screen.clamp(100.0, 100.0), (100.0, 100.0));

    // plan 真的用到了钳制
    let ev = plan(
        &InputEvent::PointerMove {
            x: -5000.0,
            y: 5432.0,
        },
        screen,
    )
    .unwrap();
    match ev {
        PlannedEvent::Mouse { kind, x, y, .. } => {
            assert_eq!(kind, PlannedMouseKind::Moved);
            assert_eq!((x, y), (-1920.0, 1080.0));
        }
        other => panic!("expected Mouse, got {other:?}"),
    }
}

/// 四类事件的翻译正确性：按钮/状态映射、滚动取整与脏数据、键码。
#[test]
fn plan_translates_each_event_kind() {
    let screen = ScreenBounds::new(0.0, 0.0, 1920.0, 1080.0);

    // 移动
    assert_eq!(
        plan(&InputEvent::PointerMove { x: 10.0, y: 20.0 }, screen).unwrap(),
        PlannedEvent::Mouse {
            kind: PlannedMouseKind::Moved,
            button: PointerButtonKind::Left,
            x: 10.0,
            y: 20.0,
        }
    );

    // 右键按下
    assert_eq!(
        plan(
            &InputEvent::PointerButton {
                button: PointerButtonKind::Right,
                pressed: true,
                x: 300.0,
                y: 400.0,
            },
            screen
        )
        .unwrap(),
        PlannedEvent::Mouse {
            kind: PlannedMouseKind::Down,
            button: PointerButtonKind::Right,
            x: 300.0,
            y: 400.0,
        }
    );

    // 中键抬起
    assert_eq!(
        plan(
            &InputEvent::PointerButton {
                button: PointerButtonKind::Middle,
                pressed: false,
                x: 0.0,
                y: 0.0,
            },
            screen
        )
        .unwrap(),
        PlannedEvent::Mouse {
            kind: PlannedMouseKind::Up,
            button: PointerButtonKind::Middle,
            x: 0.0,
            y: 0.0,
        }
    );

    // 滚轮：四舍五入（0.5 远离零）；NaN/无穷归 0
    assert_eq!(
        plan(&InputEvent::PointerScroll { dx: 3.6, dy: -2.6 }, screen).unwrap(),
        PlannedEvent::Scroll { dx: 4, dy: -3 }
    );
    assert_eq!(
        plan(
            &InputEvent::PointerScroll {
                dx: f64::NAN,
                dy: f64::INFINITY,
            },
            screen
        )
        .unwrap(),
        PlannedEvent::Scroll { dx: 0, dy: 0 }
    );

    // 像素级滚轮：原样保留 i16 增量
    assert_eq!(
        plan(&InputEvent::PointerPixelScroll { dx: -7, dy: 14 }, screen).unwrap(),
        PlannedEvent::PixelScroll { dx: -7, dy: 14 }
    );

    // 键盘：Key::Return = kVK_Return = 0x24
    assert_eq!(
        plan(
            &InputEvent::Key {
                key: Key::Return,
                pressed: true,
            },
            screen
        )
        .unwrap(),
        PlannedEvent::Key {
            keycode: 0x24,
            pressed: true,
        }
    );
}
