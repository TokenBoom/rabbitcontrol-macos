use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use rc_session::auth::{ApprovalRequest, ApprovalVerdict, ConnectionApprover};
use rc_session::proto::{AuthMethod, SessionParams};

use super::*;

fn sample_request() -> ApprovalRequest {
    ApprovalRequest {
        session_id: 42,
        remote_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 51234),
        requested: SessionParams {
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate_bps: 8_000_000,
        },
        auth_method: AuthMethod::None,
        password_verified: false,
    }
}

#[test]
fn bridge_request_before_submit_is_none() {
    let bridge = ApprovalBridge::new();
    let mut ui = bridge.ui_side();
    let mut session = bridge.session_side();

    assert!(ui.take_request().is_none());
    assert!(!ui.take_cancel());
    assert!(session.poll_verdict().is_none());
}

#[test]
fn approval_bridge_roundtrip() {
    let bridge = ApprovalBridge::new();
    let mut ui = bridge.ui_side();
    let mut session = bridge.session_side();

    let req = sample_request();
    session.submit(&req);

    // 未决时 poll_verdict 必须返回 None。
    assert!(session.poll_verdict().is_none());

    // UI 侧取走同值请求，且再次取走为空。
    let got = ui.take_request().expect("submit 后应能取到请求");
    assert_eq!(got, req);
    assert!(ui.take_request().is_none());

    // 裁决写入前仍为 None。
    assert!(session.poll_verdict().is_none());

    // UI 侧提交裁决后，会话侧取回终局，且再次轮询为 None。
    ui.resolve(ApprovalVerdict::Accepted);
    assert_eq!(session.poll_verdict(), Some(ApprovalVerdict::Accepted));
    assert!(session.poll_verdict().is_none());
}

#[test]
fn approval_bridge_cancel_idempotent() {
    let bridge = ApprovalBridge::new();
    let mut ui = bridge.ui_side();
    let mut session = bridge.session_side();

    // 无在途请求时 cancel 为幂等 no-op。
    session.cancel();
    assert!(!ui.take_cancel());

    // 提交在途请求后连调两次 cancel：不 panic、UI 侧只感知一次。
    let req = sample_request();
    session.submit(&req);
    session.cancel();
    session.cancel();

    assert!(ui.take_request().is_none());
    assert!(ui.take_cancel(), "首次 take_cancel 应为 true");
    assert!(!ui.take_cancel(), "复位后再次 take_cancel 应为 false");
}

#[test]
fn stale_resolve_does_not_apply_to_subsequent_request() {
    let bridge = ApprovalBridge::new();
    let mut ui = bridge.ui_side();
    let mut session = bridge.session_side();

    // Client 1 提交并被 UI 取走（模拟模态弹窗正在展示）。
    let mut req1 = sample_request();
    req1.session_id = 1;
    session.submit(&req1);
    assert_eq!(ui.take_request(), Some(req1));

    // 弹窗阻塞期间 Client 1 超时/断开触发 cancel，紧接着 Client 2 发起连接。
    session.cancel();
    let mut req2 = sample_request();
    req2.session_id = 2;
    session.submit(&req2);

    // 用户在 Client 1 的过期弹窗上点了「接受」：代次不匹配，必须被忽略，不能误判给 Client 2。
    ui.resolve(ApprovalVerdict::Accepted);
    assert!(
        session.poll_verdict().is_none(),
        "过期弹窗的 resolve 不得应用到新连接的审批上"
    );

    // 下一轮 UI 循环取走 Client 2 的请求并回写「拒绝」，应准确生效。
    assert_eq!(ui.take_request(), Some(req2));
    ui.resolve(ApprovalVerdict::Rejected);
    assert_eq!(session.poll_verdict(), Some(ApprovalVerdict::Rejected));
}

#[test]
fn resolve_without_take_request_is_ignored() {
    let bridge = ApprovalBridge::new();
    let mut ui = bridge.ui_side();
    let mut session = bridge.session_side();

    let req = sample_request();
    session.submit(&req);

    // 未调用 take_request 时直接 resolve 必须被忽略。
    ui.resolve(ApprovalVerdict::Accepted);
    assert!(session.poll_verdict().is_none());
    assert_eq!(ui.take_request(), Some(req));
}
