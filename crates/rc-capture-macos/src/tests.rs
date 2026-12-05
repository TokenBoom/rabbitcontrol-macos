use super::*;

#[cfg(target_os = "macos")]
#[test]
fn lock_screen_symbol_is_resolvable_without_invoking() {
    assert!(
        ffi::has_lock_screen_symbol(),
        "macOS login.framework 应导出 SACLockScreenImmediate 符号"
    );
}

#[test]
fn latency_activity_and_qos_do_not_panic() {
    promote_current_thread_qos();
    let activity = LatencyCriticalActivity::begin("RabbitControl Unit Test\0Check", true);
    drop(activity);
}

#[test]
fn display_wake_assertion_is_send() {
    fn assert_send<T: Send>() {}
    assert_send::<DisplayWakeAssertion>();
}

#[test]
fn display_sleep_and_lock_queries_are_safe_under_repeated_calls() {
    for _ in 0..100 {
        let _ = is_display_asleep(None);
        let _ = is_screen_locked();
    }
}

#[test]
fn wake_display_if_asleep_fast_path_when_awake() {
    if !is_display_asleep(None) {
        let start = std::time::Instant::now();
        let guard = wake_display_if_asleep(
            "RabbitControl Unit Test",
            std::time::Duration::from_millis(500),
        )
        .expect("唤醒快路径不应返回错误");
        assert!(guard.is_none(), "显示器已亮屏时应零延迟返回 Ok(None)");
        assert!(
            start.elapsed() < std::time::Duration::from_millis(100),
            "亮屏快路径不应等待轮询"
        );
    }
}
use std::collections::HashSet;

#[test]
fn display_mode_guard_is_send() {
    fn assert_send<T: Send>() {}
    assert_send::<DisplayModeGuard>();
}

#[test]
fn list_main_display_modes_returns_sorted_deduped_presets() {
    let modes = list_main_display_modes();
    let mut seen = HashSet::new();
    for pair in modes.windows(2) {
        let a = &pair[0];
        let b = &pair[1];
        assert!(
            (a.width, a.height) > (b.width, b.height),
            "显示模式必须按 (width, height) 严格降序：{a:?} vs {b:?}"
        );
    }
    for m in &modes {
        assert!((960..=3840).contains(&m.width), "width 越界: {m:?}");
        assert!((600..=2160).contains(&m.height), "height 越界: {m:?}");
        assert!(seen.insert((m.width, m.height)), "存在重复分辨率项: {m:?}");
        assert_eq!(m.is_hidpi, m.pixel_width > m.width);
    }
    #[cfg(target_os = "macos")]
    if let Some(guard) = DisplayModeGuard::capture_current() {
        let orig = guard.original_resolution();
        assert!(orig.width >= 2 && orig.height >= 2);
    }
}

#[test]
fn main_display_wallpaper_jpeg_respects_bounds_and_magic() {
    assert!(main_display_wallpaper_jpeg(0, 400).is_none());
    assert!(main_display_wallpaper_jpeg(640, 0).is_none());
    if let Some(jpeg) = main_display_wallpaper_jpeg(640, 400) {
        assert!(
            jpeg.len() <= 60 * 1024,
            "壁纸缩略图超出 60 KiB: {}",
            jpeg.len()
        );
        assert!(
            jpeg.starts_with(&[0xFF, 0xD8]),
            "输出必须是有效 JPEG（以 FF D8 开头）"
        );
    }
}
