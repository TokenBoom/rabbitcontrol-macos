use std::net::SocketAddr;

use super::imp::{
    decide_addr_query_finish, AddrQueryFinishAction, IPV4_GRACE_AFTER_IPV6, IPV6_GRACE_AFTER_IPV4,
};

#[test]
fn mdns_addr_query_finish_gives_aaaa_grace_after_v4_and_finishes_when_dual_stack() {
    let v4: SocketAddr = "192.168.1.20:9901".parse().unwrap();
    let v6: SocketAddr = "[240e:3b0:1234::20]:9901".parse().unwrap();

    // 空列表或 more_coming == true 时持续等待。
    assert_eq!(
        decide_addr_query_finish(&[], false, false),
        AddrQueryFinishAction::KeepWaiting
    );
    assert_eq!(
        decide_addr_query_finish(&[v4], true, false),
        AddrQueryFinishAction::KeepWaiting
    );

    // 仅收到 IPv4 时开启 150ms AAAA 宽限窗（不立即截断 IPv6 发现）。
    assert_eq!(
        decide_addr_query_finish(&[v4], false, false),
        AddrQueryFinishAction::StartGrace(IPV6_GRACE_AFTER_IPV4)
    );
    assert_eq!(
        decide_addr_query_finish(&[v4], false, true),
        AddrQueryFinishAction::KeepWaiting
    );

    // 仅收到 IPv6 时开启 350ms A 宽限窗。
    assert_eq!(
        decide_addr_query_finish(&[v6], false, false),
        AddrQueryFinishAction::StartGrace(IPV4_GRACE_AFTER_IPV6)
    );

    // IPv4 与 IPv6 均已就绪时立即结束查询（无需继续等宽限窗超时）。
    assert_eq!(
        decide_addr_query_finish(&[v4, v6], false, true),
        AddrQueryFinishAction::FinishNow
    );
    assert_eq!(
        decide_addr_query_finish(&[v6, v4], false, false),
        AddrQueryFinishAction::FinishNow
    );
}
