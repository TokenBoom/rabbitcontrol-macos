use super::*;
use std::net::{Ipv4Addr, Ipv6Addr};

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
                rc_client_core::nat::is_global_unicast_ipv6(v6)
                    || rc_client_core::nat::is_ula_ipv6(v6),
                "macOS interface {} returned non-global/non-ULA IPv6 {}",
                iface.name,
                v6
            );
        }
    }
    let normalized = rc_client_core::net_iface::normalize_raw_interfaces(ifaces);
    for iface in &normalized {
        assert!(
            !iface.ipv4s.is_empty()
                || !iface.global_ipv6s.is_empty()
                || !iface.ula_ipv6s.is_empty()
        );
    }
}

#[test]
fn darwin_ipv6_flag_classification_skips_unusable_and_prioritizes_stable() {
    use imp::{
        classify_darwin_ipv6_flags, sort_and_dedup_ranked_v6s, IN6_IFF_CLAT46, IN6_IFF_DEPRECATED,
        IN6_IFF_DETACHED, IN6_IFF_DUPLICATED, IN6_IFF_OPTIMISTIC, IN6_IFF_TEMPORARY,
        IN6_IFF_TENTATIVE,
    };

    for bad in [
        IN6_IFF_TENTATIVE,
        IN6_IFF_DUPLICATED,
        IN6_IFF_DETACHED,
        IN6_IFF_DEPRECATED,
        IN6_IFF_CLAT46,
        IN6_IFF_TEMPORARY | IN6_IFF_DEPRECATED,
    ] {
        assert_eq!(classify_darwin_ipv6_flags(Some(bad)), None);
    }
    assert_eq!(classify_darwin_ipv6_flags(Some(0)), Some(0));
    assert_eq!(classify_darwin_ipv6_flags(Some(IN6_IFF_TEMPORARY)), Some(1));
    assert_eq!(
        classify_darwin_ipv6_flags(Some(IN6_IFF_OPTIMISTIC)),
        Some(2)
    );
    assert_eq!(classify_darwin_ipv6_flags(None), Some(2));

    let temp: Ipv6Addr = "240e:3b0:1234::aaaa".parse().unwrap();
    let stable: Ipv6Addr = "240e:3b0:1234::1".parse().unwrap();
    let opt: Ipv6Addr = "fd12:3456:789a::9".parse().unwrap();
    let ordered = sort_and_dedup_ranked_v6s(&[(1, temp), (2, opt), (0, stable), (2, temp)]);
    assert_eq!(ordered, vec![stable, temp, opt]);
}
