use std::time::{Duration, Instant};

use super::{
    select_wallpaper_jpeg_with, wait_for_logical_resolution_with, MAX_WALLPAPER_JPEG_BYTES,
};

#[test]
fn select_wallpaper_jpeg_skips_second_encode_for_48_to_60_kib() {
    let mut calls = 0usize;
    let payload_55k = vec![0xAB; 55 * 1024];
    let got = select_wallpaper_jpeg_with(960, |px, q| {
        calls += 1;
        assert_eq!(px, 960);
        assert!((q - 0.72).abs() < 1e-6);
        Some(payload_55k.clone())
    })
    .expect("55 KiB thumbnail must succeed without re-encode");
    assert_eq!(calls, 1, "48–60 KiB range must not trigger second encode");
    assert_eq!(got.len(), 55 * 1024);

    // 刚好 60 KiB 边界同样免二次编码
    let mut boundary_calls = 0usize;
    let boundary = select_wallpaper_jpeg_with(960, |_, _| {
        boundary_calls += 1;
        Some(vec![0xCD; MAX_WALLPAPER_JPEG_BYTES])
    })
    .expect("exact 60 KiB boundary must pass");
    assert_eq!(boundary_calls, 1);
    assert_eq!(boundary.len(), MAX_WALLPAPER_JPEG_BYTES);

    // 超 60 KiB 时才触发 480px / 0.50 二次编码
    let mut retry_calls = 0usize;
    let retried = select_wallpaper_jpeg_with(960, |px, q| {
        retry_calls += 1;
        if retry_calls == 1 {
            Some(vec![0x11; MAX_WALLPAPER_JPEG_BYTES + 1])
        } else {
            assert_eq!(px, 480);
            assert!((q - 0.50).abs() < 1e-6);
            Some(vec![0x22; 30 * 1024])
        }
    })
    .expect("retry under 60 KiB should succeed");
    assert_eq!(retry_calls, 2);
    assert_eq!(retried.len(), 30 * 1024);

    // 二次编码仍超 60 KiB 或为空时返回 None
    assert!(select_wallpaper_jpeg_with(960, |_, _| Some(vec![0xFF; 70 * 1024])).is_none());
    assert!(select_wallpaper_jpeg_with(960, |_, _| Some(Vec::new())).is_none());
}

#[test]
fn wait_for_logical_resolution_returns_immediately_on_match_and_falls_back_on_timeout() {
    use rc_types::Resolution;

    let mut attempts = 0usize;
    let t0 = Instant::now();
    let matched = wait_for_logical_resolution_with(
        1920,
        1080,
        Duration::from_millis(200),
        Duration::from_millis(5),
        || {
            attempts += 1;
            if attempts >= 2 {
                Some(Resolution::new(1920, 1080))
            } else {
                Some(Resolution::new(1440, 900))
            }
        },
    );
    assert_eq!(matched, Some(Resolution::new(1920, 1080)));
    assert_eq!(attempts, 2);
    assert!(
        t0.elapsed() < Duration::from_millis(80),
        "must return early once WindowServer updates instead of fixed 120ms sleep: {:?}",
        t0.elapsed()
    );

    // 超时后返回最新观测分辨率而非丢弃结果
    let fallback = wait_for_logical_resolution_with(
        2560,
        1440,
        Duration::from_millis(25),
        Duration::from_millis(5),
        || Some(Resolution::new(1920, 1080)),
    );
    assert_eq!(fallback, Some(Resolution::new(1920, 1080)));

    // 奇数逻辑分辨率（如 16" MBP 1728x1117）必须与 main_display_logical_resolution().to_even() 立即匹配早退
    let mut odd_attempts = 0usize;
    let t_odd = Instant::now();
    let odd_matched = wait_for_logical_resolution_with(
        1728,
        1117,
        Duration::from_millis(200),
        Duration::from_millis(5),
        || {
            odd_attempts += 1;
            Some(Resolution::new(1728, 1116))
        },
    );
    assert_eq!(odd_matched, Some(Resolution::new(1728, 1116)));
    assert_eq!(odd_attempts, 1);
    assert!(t_odd.elapsed() < Duration::from_millis(50));

    // step == Duration::ZERO 时必须被钳制为 >= 1ms 避免 100% CPU 忙等风暴
    let mut zero_step_attempts = 0usize;
    let _ = wait_for_logical_resolution_with(
        3840,
        2160,
        Duration::from_millis(15),
        Duration::ZERO,
        || {
            zero_step_attempts += 1;
            Some(Resolution::new(1920, 1080))
        },
    );
    assert!(
        zero_step_attempts <= 25,
        "zero step must be clamped to >=1ms (got {zero_step_attempts} polls in 15ms)"
    );
}
