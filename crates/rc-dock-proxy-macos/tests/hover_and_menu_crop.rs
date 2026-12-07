//! 悬浮离窗队列防乱序（`Sync` 清理旧 `MouseMove`）、全鼠标键按下追踪与无父窗弹窗 AppKit 坐标系
//! `content_inset` 缩窗重定位回归测试。

use rc_client_core::display_ctrl::WindowContentInset;
use rc_dock_proxy_macos::{
    compute_standalone_popover_inset_frame, decode_control_payload, ClientTxQueue,
    PressedInputTracker, ProxyInputPayload, ProxyToParentControl, Rect2D,
};

#[test]
fn tx_queue_sync_drops_stale_mouse_move_for_same_window_only() {
    let mut q = ClientTxQueue::new();
    assert!(q.push_control(&ProxyToParentControl::Input {
        window_id: 10,
        event: ProxyInputPayload::MouseMove { x: 1111, y: 2222 },
    }));
    assert!(q.push_control(&ProxyToParentControl::Input {
        window_id: 20,
        event: ProxyInputPayload::MouseMove { x: 3333, y: 4444 },
    }));
    assert_eq!(q.pending_mouse_move_len(), 2);

    // 窗口 10 触发离窗 Sync -> 仅清除窗口 10 尚未写出的旧 MouseMove，保留窗口 20 移动且 Sync 优先发出。
    assert!(q.push_control(&ProxyToParentControl::Input {
        window_id: 10,
        event: ProxyInputPayload::Sync,
    }));
    assert_eq!(q.pending_mouse_move_len(), 1);

    let first = q.pop_next().expect("Sync frame");
    let first_msg: ProxyToParentControl = decode_control_payload(&first[5..]).unwrap();
    assert_eq!(
        first_msg,
        ProxyToParentControl::Input {
            window_id: 10,
            event: ProxyInputPayload::Sync,
        }
    );

    let second = q.pop_next().expect("window 20 move");
    let second_msg: ProxyToParentControl = decode_control_payload(&second[5..]).unwrap();
    assert_eq!(
        second_msg,
        ProxyToParentControl::Input {
            window_id: 20,
            event: ProxyInputPayload::MouseMove { x: 3333, y: 4444 },
        }
    );
    assert!(q.pop_next().is_none());
}

#[test]
fn pressed_input_tracker_distinguishes_mouse_buttons_from_keys() {
    let mut tracker = PressedInputTracker::new();
    assert!(!tracker.has_pressed_mouse_buttons());

    tracker.record_key(0x1E, true, 0);
    assert!(!tracker.has_pressed_mouse_buttons());

    tracker.record_mouse_button(1, true); // 右键拖拽中
    assert!(tracker.has_pressed_mouse_buttons());

    tracker.record_mouse_button(1, false);
    assert!(!tracker.has_pressed_mouse_buttons());
}

#[test]
fn standalone_popover_inset_frame_uses_appkit_bottom_left_coords_and_normalizes_zero_inset() {
    // 初始未裁剪弹窗位于 AppKit 坐标系 x=400, y=300, w=320, h=260（顶边 top_y = 560）。
    let cur = Rect2D::new(400.0, 300.0, 320.0, 260.0);
    let screen = Some(Rect2D::new(0.0, 0.0, 1920.0, 1080.0));

    // 收到 content_inset = (left=90, top=70, w=140, h=120)：
    // AppKit +Y 向上，因此新顶边 = 560 - 70 = 490，新底边 y = 490 - 120 = 370，新 x = 400 + 90 = 490。
    let inset = WindowContentInset {
        x: 90,
        y: 70,
        width: 140,
        height: 120,
    };
    let next =
        compute_standalone_popover_inset_frame(cur, None, Some(inset), (140.0, 120.0), screen);
    assert_eq!(next, Rect2D::new(490.0, 370.0, 140.0, 120.0));

    // 畸形/零尺寸清除 inset（x=50, y=50, w=0, h=0）规范化为 (0, 0) 原点，复原回顶边 560。
    let zero_clear = WindowContentInset {
        x: 50,
        y: 50,
        width: 0,
        height: 0,
    };
    let restored = compute_standalone_popover_inset_frame(
        next,
        Some(inset),
        Some(zero_clear),
        (320.0, 260.0),
        screen,
    );
    assert_eq!(restored, Rect2D::new(400.0, 300.0, 320.0, 260.0));
}
