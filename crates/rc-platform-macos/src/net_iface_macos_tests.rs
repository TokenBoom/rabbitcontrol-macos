use super::*;
use std::net::Ipv4Addr;

#[test]
fn macos_getifaddrs_discoverer_returns_valid_non_loopback_interfaces() {
    let ifaces = discover_macos_interfaces();
    for iface in &ifaces {
        assert!(!iface.name.is_empty());
        assert!(
            iface.index.is_some_and(|n| n > 0),
            "macOS interface {} must carry non-zero ifIndex",
            iface.name
        );
        assert!(!iface.ipv4s.contains(&Ipv4Addr::LOCALHOST));
        for &v6 in &iface.global_ipv6s {
            assert!(
                rc_client_core::nat::is_global_unicast_ipv6(v6),
                "macOS interface {} returned non-global IPv6 {}",
                iface.name,
                v6
            );
        }
    }
    let normalized = rc_client_core::net_iface::normalize_raw_interfaces(ifaces);
    for iface in &normalized {
        assert!(!iface.ipv4s.is_empty() || !iface.global_ipv6s.is_empty());
    }
}
