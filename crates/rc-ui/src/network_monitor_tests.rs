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
