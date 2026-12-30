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

#[test]
fn mdns_provider_retries_after_transient_spawn_failure_and_rebuilds_after_exit() {
    use std::sync::atomic::Ordering;
    use std::sync::Arc;

    use super::imp::MacosMdnsProvider;

    let provider = MacosMdnsProvider::new();

    // 第 1 次启动失败不得被永久缓存为 None
    assert!(provider.ensure_worker_with(|| None).is_none());

    // 第 2 次重试应能正常拉起并缓存复用
    let mut spawn_count = 0usize;
    let first = provider
        .ensure_worker_with(|| {
            spawn_count += 1;
            let (r, w) = super::ffi::create_wake_pipe()?;
            drop(r);
            let (tx, _rx) = std::sync::mpsc::channel();
            Some(Arc::new(super::imp::WorkerHandle {
                cmd_tx: std::sync::Mutex::new(tx),
                wake_write: w,
                alive: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            }))
        })
        .expect("second attempt should succeed");
    assert_eq!(spawn_count, 1);

    let reused = provider
        .ensure_worker_with(|| {
            spawn_count += 1;
            None
        })
        .expect("cached live worker should be reused");
    assert!(Arc::ptr_eq(&first, &reused));
    assert_eq!(spawn_count, 1);

    // 模拟工作线程意外退出后，下次 ensure_worker_with 自动淘汰死句柄并重建
    first.alive.store(false, Ordering::Release);
    let rebuilt = provider
        .ensure_worker_with(|| {
            spawn_count += 1;
            let (r, w) = super::ffi::create_wake_pipe()?;
            drop(r);
            let (tx, _rx) = std::sync::mpsc::channel();
            Some(Arc::new(super::imp::WorkerHandle {
                cmd_tx: std::sync::Mutex::new(tx),
                wake_write: w,
                alive: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            }))
        })
        .expect("dead worker must be replaced");
    assert!(!Arc::ptr_eq(&first, &rebuilt));
    assert_eq!(spawn_count, 2);
}

#[test]
fn mdns_compute_poll_timeout_ms_sleeps_indefinitely_when_idle_and_tracks_earliest_deadline() {
    use std::time::{Duration, Instant};

    use super::imp::compute_poll_timeout_ms;

    let now = Instant::now();

    // 1) 无 resolves、无 addr_queries、无 next_retry_at -> 返回 -1（0.00 Hz 纯事件驱动等待）。
    assert_eq!(
        compute_poll_timeout_ms(now, std::iter::empty(), std::iter::empty(), None),
        -1
    );

    // 2) 仅存在 grace_deadline = now + 150ms -> 返回 150（>= 10 && <= 150）。
    let t_grace = compute_poll_timeout_ms(
        now,
        std::iter::empty(),
        std::iter::once(now + Duration::from_millis(150)),
        None,
    );
    assert!((10..=150).contains(&t_grace), "got {t_grace}");

    // 3) 仅存在 next_retry_at = now + 2000ms -> 保留完整退避，不被误截断至旧 250ms。
    let t_retry = compute_poll_timeout_ms(
        now,
        std::iter::empty(),
        std::iter::empty(),
        Some(now + Duration::from_millis(2_000)),
    );
    assert!(
        (1_500..=2_000).contains(&t_retry),
        "next_retry_at must not be clamped to 250ms, got {t_retry}"
    );

    // 4) 混合多定时器（resolve 5s / grace 150ms / next_retry 40ms）-> 取三者最小值 ~40ms。
    let t_min = compute_poll_timeout_ms(
        now,
        std::iter::once(now + Duration::from_secs(5)),
        std::iter::once(now + Duration::from_millis(150)),
        Some(now + Duration::from_millis(40)),
    );
    assert!((35..=40).contains(&t_min), "got {t_min}");

    // 5) 截止时刻已略微过期 -> 钳位返回 10ms（非 0 防忙等、非负）。
    let t_expired = compute_poll_timeout_ms(
        now + Duration::from_millis(50),
        std::iter::once(now),
        std::iter::empty(),
        None,
    );
    assert_eq!(t_expired, 10);
}
