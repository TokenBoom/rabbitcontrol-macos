use super::*;

use std::sync::atomic::AtomicUsize;

#[test]
fn retry_stops_immediately_after_second_attempt_succeeds() {
    let cancel = AtomicBool::new(false);
    let attempts = AtomicUsize::new(0);
    let res = notify_agent_refresh_with_retry_using(
        3,
        &[Duration::from_millis(1), Duration::from_millis(1)],
        &[&cancel],
        || {
            if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                Err("transient socket busy".to_string())
            } else {
                Ok(())
            }
        },
    );
    assert!(res.is_ok());
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
}

#[test]
fn retry_exhausts_attempts_and_returns_last_error() {
    let cancel = AtomicBool::new(false);
    let attempts = AtomicUsize::new(0);
    let res = notify_agent_refresh_with_retry_using(
        3,
        &[Duration::from_millis(1), Duration::from_millis(1)],
        &[&cancel],
        || {
            let n = attempts.fetch_add(1, Ordering::SeqCst) + 1;
            Err(format!("err-{n}"))
        },
    );
    assert_eq!(res.unwrap_err(), "err-3");
    assert_eq!(attempts.load(Ordering::SeqCst), 3);
}

#[test]
fn retry_aborts_immediately_when_pre_cancelled() {
    let cancel = AtomicBool::new(true);
    let attempts = AtomicUsize::new(0);
    let res =
        notify_agent_refresh_with_retry_using(3, &[Duration::from_secs(60)], &[&cancel], || {
            attempts.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });
    assert_eq!(res.unwrap_err(), "cancelled");
    assert_eq!(attempts.load(Ordering::SeqCst), 0);
}

#[test]
fn retry_aborts_promptly_during_backoff_when_cancelled() {
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_bg = Arc::clone(&cancel);
    let (first_tx, first_rx) = std::sync::mpsc::channel();
    let handle = std::thread::spawn(move || {
        notify_agent_refresh_with_retry_using(
            3,
            &[Duration::from_secs(30), Duration::from_secs(30)],
            &[cancel_bg.as_ref()],
            || {
                let _ = first_tx.send(());
                Err("transient".to_string())
            },
        )
    });
    first_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("first attempt should execute");
    let t0 = Instant::now();
    cancel.store(true, Ordering::Release);
    let res = handle.join().expect("thread join");
    assert_eq!(res.unwrap_err(), "cancelled");
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "cancellation during backoff must abort promptly, took {:?}",
        t0.elapsed()
    );
}

#[test]
fn spawn_notify_agent_refresh_returns_immediately_without_blocking_caller() {
    let stop_flag = Arc::new(AtomicBool::new(false));
    let gen_cancel = Arc::new(AtomicBool::new(false));
    let missing_sock =
        std::env::temp_dir().join(format!("rc-daemon-nonexistent-{}.sock", std::process::id()));

    let t0 = Instant::now();
    spawn_notify_agent_refresh_with_retry(
        "rc-daemon-test-notify",
        missing_sock,
        "test-secret".to_string(),
        Arc::clone(&stop_flag),
        Some(Arc::clone(&gen_cancel)),
    );
    let elapsed = t0.elapsed();
    // 即使重试退避总计 800ms，异步派发也必须立即返回不阻塞调用方
    assert!(
        elapsed < Duration::from_millis(100),
        "spawn_notify_agent_refresh_with_retry must return immediately, took {elapsed:?}"
    );
    gen_cancel.store(true, Ordering::Release);
}
