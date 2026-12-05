use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use rc_session::auth::ApprovalRequest;
use rc_session::proto::{AuthMethod, SessionParams};

use super::*;

#[test]
fn menu_labels_render_state() {
    let listen = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9901);
    let waiting = menu_labels(&TrayState::WaitingForConnection(listen));
    assert_eq!(
        waiting.status_line,
        "RabbitControl · 等待连接 (127.0.0.1:9901)"
    );
    assert_eq!(waiting.disconnect_title, "断开当前会话");
    assert!(!waiting.disconnect_enabled);
    assert_eq!(waiting.quit_title, "退出");

    let remote = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 42)), 54321);
    let active = menu_labels(&TrayState::InSession(remote));
    assert_eq!(
        active.status_line,
        "RabbitControl · 会话中 (192.168.1.42:54321)"
    );
    assert_eq!(active.disconnect_title, "断开当前会话");
    assert!(active.disconnect_enabled);
    assert_eq!(active.quit_title, "退出");
}

#[test]
fn alert_texts_contain_three_elements() {
    let remote = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 7)), 60000);
    let params = SessionParams {
        width: 1920,
        height: 1080,
        fps: 60,
        bitrate_bps: 8_000_000,
    };

    let req_no_pwd = ApprovalRequest {
        session_id: 1,
        remote_addr: remote,
        requested: params,
        auth_method: AuthMethod::None,
        password_verified: false,
    };
    let (msg1, info1) = alert_texts(&req_no_pwd);
    assert!(
        msg1.contains("10.0.0.7:60000"),
        "messageText 必须含对端地址：{msg1}"
    );
    assert!(
        info1.contains("1920x1080@60"),
        "informativeText 必须含请求参数：{info1}"
    );
    assert!(
        info1.contains("未启用密码"),
        "informativeText 必须含未启用密码状态：{info1}"
    );

    let req_pwd = ApprovalRequest {
        session_id: 2,
        remote_addr: remote,
        requested: params,
        auth_method: AuthMethod::Password,
        password_verified: true,
    };
    let (msg2, info2) = alert_texts(&req_pwd);
    assert!(
        msg2.contains("10.0.0.7:60000"),
        "messageText 必须含对端地址：{msg2}"
    );
    assert!(
        info2.contains("1920x1080@60"),
        "informativeText 必须含请求参数：{info2}"
    );
    assert!(
        info2.contains("密码已验证"),
        "informativeText 必须含密码已验证状态：{info2}"
    );
}
