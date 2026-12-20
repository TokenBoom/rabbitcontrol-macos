use super::*;
use std::collections::VecDeque;
use std::sync::mpsc;

#[test]
fn fingerprint_normalizes_and_detects_all_transitions() {
    let a = NetworkFingerprint::from_addrs(["192.168.1.10", "10.0.0.2", "192.168.1.10", " "]);
    assert_eq!(a.addrs, vec!["10.0.0.2", "192.168.1.10"]);
    assert!(a.has_connectivity());

    // 相同指纹（输入顺序不同）不触发变更事件。
    let same = NetworkFingerprint::from_addrs(["192.168.1.10", "10.0.0.2"]);
    assert!(diff_fingerprint(&a, &same).is_none());

    // 有网 -> 无网。
    let offline = NetworkFingerprint::default();
    assert!(!offline.has_connectivity());
    let lost = diff_fingerprint(&a, &offline).expect("online -> offline must trigger");
    assert_eq!(
        lost,
        NetworkChangeEvent {
            had_connectivity: true,
            has_connectivity: false,
            fingerprint: Vec::new(),
        }
    );

    // 无网 -> 有网。
    let restored_fp = NetworkFingerprint::from_addrs(["172.20.10.3"]);
    let restored =
        diff_fingerprint(&offline, &restored_fp).expect("offline -> online must trigger");
    assert_eq!(
        restored,
        NetworkChangeEvent {
            had_connectivity: false,
            has_connectivity: true,
            fingerprint: vec!["172.20.10.3".to_string()],
        }
    );

    // IP / 网卡 / VPN 切换。
    let vpn_fp = NetworkFingerprint::from_addrs(["172.20.10.3", "10.8.0.5"]);
    let switched = diff_fingerprint(&restored_fp, &vpn_fp).expect("route switch must trigger");
    assert_eq!(
        switched,
        NetworkChangeEvent {
            had_connectivity: true,
            has_connectivity: true,
            fingerprint: vec!["10.8.0.5".to_string(), "172.20.10.3".to_string()],
        }
    );
}

#[test]
fn monitor_emits_change_events_and_drop_exits_immediately() {
    let samples = Arc::new(Mutex::new(VecDeque::from([
        NetworkFingerprint::from_addrs(["192.168.1.20"]),
        NetworkFingerprint::from_addrs(["192.168.1.20"]),
        NetworkFingerprint::default(),
        NetworkFingerprint::from_addrs(["10.8.0.4", "172.20.10.2"]),
    ])));
    let samples_bg = Arc::clone(&samples);
    let (tx, rx) = mpsc::channel();

    let mut handle = NetworkMonitorHandle::spawn_with_sampler(
        Duration::from_millis(5),
        move || {
            let mut q = samples_bg.lock().unwrap_or_else(|e| e.into_inner());
            if q.len() > 1 {
                q.pop_front().unwrap_or_default()
            } else {
                q.front().cloned().unwrap_or_default()
            }
        },
        move |ev| {
            let _ = tx.send(ev);
        },
    );

    let ev1 = rx
        .recv_timeout(Duration::from_secs(2))
        .expect("must receive online->offline event");
    assert!(ev1.had_connectivity);
    assert!(!ev1.has_connectivity);
    assert!(ev1.fingerprint.is_empty());

    let ev2 = rx
        .recv_timeout(Duration::from_secs(2))
        .expect("must receive offline->vpn event");
    assert!(!ev2.had_connectivity);
    assert!(ev2.has_connectivity);
    assert_eq!(
        ev2.fingerprint,
        vec!["10.8.0.4".to_string(), "172.20.10.2".to_string()]
    );

    handle.stop();
    // 幂等二次 stop 不阻塞。
    handle.stop();

    // 长轮询间隔（60s）下 Drop 必须经 Condvar 立即唤醒并在远小于轮询周期内退出。
    let long_monitor = NetworkMonitorHandle::spawn_with_sampler(
        Duration::from_secs(60),
        || NetworkFingerprint::from_addrs(["192.168.1.99"]),
        |_| {},
    );
    let started = Instant::now();
    drop(long_monitor);
    assert!(
        started.elapsed() < Duration::from_millis(300),
        "Drop 必须经 Condvar 零延迟唤醒退出，实际耗时 {:?}",
        started.elapsed()
    );
}

#[test]
fn ipv6_outbound_filter_rejects_link_local_and_slash64_suppresses_rfc4941_rotation() {
    assert!(!is_usable_outbound_ip("fe80::1".parse().unwrap()));
    assert!(!is_usable_outbound_ip("febf::abcd".parse().unwrap()));
    assert!(!is_usable_outbound_ip("::1".parse().unwrap()));
    assert!(!is_usable_outbound_ip("::".parse().unwrap()));
    assert!(!is_usable_outbound_ip("ff02::1".parse().unwrap()));
    assert!(!is_usable_outbound_ip("fec0::1".parse().unwrap()));
    assert!(!is_usable_outbound_ip("64:ff9b::1.2.3.4".parse().unwrap()));
    assert!(!is_usable_outbound_ip("::ffff:127.0.0.1".parse().unwrap()));
    assert!(!is_usable_outbound_ip("::ffff:198.18.0.1".parse().unwrap()));

    let v4_mapped_lan: IpAddr = "::ffff:192.168.1.10".parse().unwrap();
    assert!(is_usable_outbound_ip(v4_mapped_lan));
    assert_eq!(format_fingerprint_ip(v4_mapped_lan), "192.168.1.10");

    let gua_a: IpAddr = "240e:3b0:2a1:100::a1b2:c3d4".parse().unwrap();
    let gua_b: IpAddr = "240e:3b0:2a1:100::9988:7766".parse().unwrap();
    let gua_other_net: IpAddr = "240e:3b0:2a1:200::1".parse().unwrap();
    let ula: IpAddr = "fd12:3456:789a:1::42".parse().unwrap();
    assert!(is_usable_outbound_ip(gua_a));
    assert!(is_usable_outbound_ip(ula));

    // 同 /64 内 RFC 4941 隐私接口标识轮换产生完全一致的指纹（零重连风暴）。
    let fp1 = NetworkFingerprint::from_addrs([
        format_fingerprint_ip("192.168.1.10".parse().unwrap()),
        format_fingerprint_ip(gua_a),
    ]);
    let fp2 = NetworkFingerprint::from_addrs([
        format_fingerprint_ip("192.168.1.10".parse().unwrap()),
        format_fingerprint_ip(gua_b),
    ]);
    assert_eq!(fp1, fp2);
    assert!(diff_fingerprint(&fp1, &fp2).is_none());
    assert_eq!(format_fingerprint_ip(gua_a), "240e:3b0:2a1:100::/64");
    assert_eq!(format_fingerprint_ip(ula), "fd12:3456:789a:1::/64");

    // 真实切换至不同 /64 前缀或 IPv6 下线时必须触发变更事件。
    let fp_other = NetworkFingerprint::from_addrs([
        format_fingerprint_ip("192.168.1.10".parse().unwrap()),
        format_fingerprint_ip(gua_other_net),
    ]);
    assert!(diff_fingerprint(&fp1, &fp_other).is_some());

    let fp_v4_only =
        NetworkFingerprint::from_addrs([format_fingerprint_ip("192.168.1.10".parse().unwrap())]);
    assert!(diff_fingerprint(&fp1, &fp_v4_only).is_some());
}

#[test]
fn isolated_v6_fallback_ignores_overlay_vpn_when_physical_offline() {
    use rc_client_core::net_iface::{InterfaceKind, InterfaceSnapshot, NetworkInterface};

    // 仅剩 Tailscale/WireGuard OverlayVpn utun（带 ULA 与 GUA）而无活跃物理网卡时，
    // 兜底指纹必须为空以准确回报 online -> offline，绝不误触发离线重连。
    let vpn_only_snap = InterfaceSnapshot {
        interfaces: vec![
            NetworkInterface {
                name: "utun5".to_string(),
                index: Some(12),
                kind: InterfaceKind::OverlayVpn,
                ipv4s: vec![Ipv4Addr::new(100, 64, 0, 2)],
                global_ipv6s: vec!["240e:3b0:999::2".parse().unwrap()],
                ula_ipv6s: vec!["fd7a:115c:a1e0:ab12::5".parse().unwrap()],
            },
            NetworkInterface {
                name: "bridge0".to_string(),
                index: Some(13),
                kind: InterfaceKind::ContainerBridge,
                ipv4s: Vec::new(),
                global_ipv6s: Vec::new(),
                ula_ipv6s: vec!["fd00:dead:beef::1".parse().unwrap()],
            },
        ],
        ..InterfaceSnapshot::default()
    };
    assert!(extract_isolated_physical_v6_fingerprints(&vpn_only_snap).is_empty());

    // 物理网卡携带 ULA 时（隔离纯 IPv6 局域网），准确提取 /64 物理指纹。
    let mut with_phys = vpn_only_snap;
    with_phys.interfaces.push(NetworkInterface {
        name: "en0".to_string(),
        index: Some(4),
        kind: InterfaceKind::Physical,
        ipv4s: Vec::new(),
        global_ipv6s: Vec::new(),
        ula_ipv6s: vec!["fd12:3456:789a:1::42".parse().unwrap()],
    });
    assert_eq!(
        extract_isolated_physical_v6_fingerprints(&with_phys),
        vec!["fd12:3456:789a:1::/64".to_string()]
    );
}

#[test]
fn ipv4_fingerprint_targets_are_deduplicated_and_cover_external_plus_rfc5737() {
    assert_eq!(DEFAULT_POLL_INTERVAL, Duration::from_secs(4));
    assert_eq!(DEFAULT_IPV4_FINGERPRINT_TARGETS.len(), 4);
    let mut uniq = DEFAULT_IPV4_FINGERPRINT_TARGETS.to_vec();
    uniq.sort();
    uniq.dedup();
    assert_eq!(
        uniq.len(),
        DEFAULT_IPV4_FINGERPRINT_TARGETS.len(),
        "IPv4 探测目标不得重复"
    );
    assert!(DEFAULT_IPV4_FINGERPRINT_TARGETS.contains(&"1.1.1.1:53".parse().unwrap()));
    assert!(DEFAULT_IPV4_FINGERPRINT_TARGETS.contains(&"8.8.8.8:53".parse().unwrap()));
    assert!(DEFAULT_IPV4_FINGERPRINT_TARGETS.contains(&"223.5.5.5:53".parse().unwrap()));
    assert!(DEFAULT_IPV4_FINGERPRINT_TARGETS.contains(&"192.0.2.1:9".parse().unwrap()));
    // 真实调用 capture_network_fingerprint 应保持规范化排序且无重复项
    let fp = capture_network_fingerprint();
    let mut sorted = fp.addrs.clone();
    sorted.sort();
    sorted.dedup();
    assert_eq!(fp.addrs, sorted);
}
