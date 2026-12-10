use std::time::{Duration, Instant};

use super::acquire_file_lock_or_err;

#[test]
fn acquire_file_lock_or_err_succeeds_when_free_and_fails_closed_on_timeout() {
    let dir = std::env::temp_dir().join(format!(
        "rc-file-lock-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let target = dir.join("prefs.json");
    std::fs::write(&target, "{\"keep\":true}\n").expect("seed target");

    // 1) 无竞争时成功获取锁
    let guard = acquire_file_lock_or_err(&target, Duration::from_millis(200))
        .expect("free lock should succeed");

    // 2) 另一句柄在持有期间抢锁必须在超时后 fail-closed 返回 Err（不无锁放行）
    let t0 = Instant::now();
    let err = acquire_file_lock_or_err(&target, Duration::from_millis(80))
        .err()
        .expect("contended lock must fail closed on timeout");
    assert!(err.contains("占用"), "unexpected error: {err}");
    assert!(
        t0.elapsed() >= Duration::from_millis(50),
        "must wait near timeout before failing: {:?}",
        t0.elapsed()
    );

    // 3) 释放锁后可立即再次获取，且原文件未被破坏
    drop(guard);
    let guard2 = acquire_file_lock_or_err(&target, Duration::from_millis(200))
        .expect("released lock should be acquirable again");
    drop(guard2);
    assert_eq!(
        std::fs::read_to_string(&target).unwrap(),
        "{\"keep\":true}\n"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
