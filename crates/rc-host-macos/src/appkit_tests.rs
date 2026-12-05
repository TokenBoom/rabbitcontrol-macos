use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::mpsc;

use objc2_app_kit::{
    NSAlertFirstButtonReturn, NSAlertSecondButtonReturn, NSModalResponseAbort,
    NSModalResponseContinue, NSModalResponseStop,
};
use rc_session::auth::{ApprovalRequest, ApprovalVerdict, ConnectionApprover};
use rc_session::proto::{AuthMethod, SessionParams};

use crate::bridge::ApprovalBridge;
use crate::TrayEvent;

use super::{
    classify_modal_response, drain_tray_events, poll_modal_interrupt, ModalInterrupt, ModalStep,
};

fn sample_request() -> ApprovalRequest {
    ApprovalRequest {
        session_id: 7,
        remote_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 50000),
        requested: SessionParams {
            width: 1280,
            height: 720,
            fps: 60,
            bitrate_bps: 4_000_000,
        },
        auth_method: AuthMethod::None,
        password_verified: false,
    }
}

/// M3 回归：当 `QuitRequested` 与待审批请求同拍到达时，先排空 `event_rx`
/// 必须立即返回 quit，不消费 `ui_side.take_request()`。
#[test]
fn drain_tray_events_preempts_pending_approval_on_quit() {
    let bridge = ApprovalBridge::new();
    let mut ui = bridge.ui_side();
    let mut session = bridge.session_side();
    session.submit(&sample_request());

    let (tx, rx) = mpsc::channel();
    tx.send(TrayEvent::DisconnectRequested).unwrap();
    tx.send(TrayEvent::QuitRequested).unwrap();

    let mut seen = Vec::new();
    let (worked, quit) = drain_tray_events(&rx, &mut |ev| seen.push(ev));
    assert!(worked);
    assert!(quit);
    assert_eq!(
        seen,
        vec![TrayEvent::DisconnectRequested, TrayEvent::QuitRequested]
    );
    // 因已退出，审批请求未被 take_request 消费。
    assert!(ui.take_request().is_some());
}

/// M3 回归：非阻塞模态轮询在会话侧 cancel 或菜单 Quit 到达时必须立刻中断，
/// 不会继续等待用户点击。
#[test]
fn poll_modal_interrupt_detects_cancel_and_quit() {
    let bridge = ApprovalBridge::new();
    let mut ui = bridge.ui_side();
    let mut session = bridge.session_side();
    let (tx, rx) = mpsc::channel();

    session.submit(&sample_request());
    let _req = ui.take_request().expect("取走审批请求");

    // 无中断时继续模态。
    let mut seen = Vec::new();
    assert_eq!(
        poll_modal_interrupt(&mut ui, &rx, &mut |ev| seen.push(ev)),
        ModalInterrupt::Continue
    );

    // 会话侧因对端断开/超时取消审批 → 立即返回 Cancelled。
    session.cancel();
    assert_eq!(
        poll_modal_interrupt(&mut ui, &rx, &mut |ev| seen.push(ev)),
        ModalInterrupt::Cancelled
    );
    // 复位后恢复 Continue。
    assert_eq!(
        poll_modal_interrupt(&mut ui, &rx, &mut |ev| seen.push(ev)),
        ModalInterrupt::Continue
    );

    // 模态期间点击「退出」→ 立即返回 QuitRequested 并派发回调。
    tx.send(TrayEvent::QuitRequested).unwrap();
    assert_eq!(
        poll_modal_interrupt(&mut ui, &rx, &mut |ev| seen.push(ev)),
        ModalInterrupt::QuitRequested
    );
    assert_eq!(seen, vec![TrayEvent::QuitRequested]);
}

/// M3 回归：`runModalSession` 返回值分类必须精确区分 Continue / Stop / Abort / 接受 / 拒绝。
#[test]
fn classify_modal_response_maps_all_outcomes() {
    assert_eq!(
        classify_modal_response(NSModalResponseContinue),
        ModalStep::Continue
    );
    assert_eq!(
        classify_modal_response(NSModalResponseStop),
        ModalStep::Aborted
    );
    assert_eq!(
        classify_modal_response(NSModalResponseAbort),
        ModalStep::Aborted
    );
    assert_eq!(
        classify_modal_response(NSAlertFirstButtonReturn),
        ModalStep::Verdict(ApprovalVerdict::Accepted)
    );
    assert_eq!(
        classify_modal_response(NSAlertSecondButtonReturn),
        ModalStep::Verdict(ApprovalVerdict::Rejected)
    );
}
