use super::*;

/// 四类事件都能构造并完整读回载荷（结构体即契约的冒烟测试）。
#[test]
fn event_variants_carry_full_payload() {
    let ev = InputEvent::PointerMove {
        x: -1919.5,
        y: 42.0,
    };
    assert_eq!(
        ev,
        InputEvent::PointerMove {
            x: -1919.5,
            y: 42.0
        }
    );

    let ev = InputEvent::PointerButton {
        button: PointerButtonKind::Middle,
        pressed: true,
        x: 1.0,
        y: 2.0,
    };
    let InputEvent::PointerButton {
        button,
        pressed,
        x,
        y,
    } = ev
    else {
        panic!("must destructure PointerButton")
    };
    assert_eq!(button, PointerButtonKind::Middle);
    assert!(pressed);
    assert_eq!((x, y), (1.0, 2.0));

    let InputEvent::PointerScroll { dx, dy } = (InputEvent::PointerScroll {
        dx: -12.5,
        dy: 30.0,
    }) else {
        panic!("must destructure PointerScroll")
    };
    assert_eq!((dx, dy), (-12.5, 30.0));

    let InputEvent::Key { key, pressed } = (InputEvent::Key {
        key: Key::Space,
        pressed: false,
    }) else {
        panic!("must destructure Key")
    };
    assert_eq!(key, Key::Space);
    assert!(!pressed);
}
