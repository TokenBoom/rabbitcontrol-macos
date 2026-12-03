//! T9：macOS 显示器刷新率 5 级同步降级链离线全覆盖单元测试。
//!
//! 零 `std::thread::sleep`、零 AppKit 主线程依赖、零 TCC 权限触发。

use rc_capture_macos::{
    resolve_refresh_hz_fallback, CvTime, K_CV_TIME_IS_INDEFINITE, MAX_REFRESH_HZ, MIN_REFRESH_HZ,
    SAFE_FALLBACK_REFRESH_HZ,
};

#[test]
fn tier1_uses_current_mode_refresh_rate_with_rounding_and_clamping() {
    assert_eq!(
        resolve_refresh_hz_fallback(
            Some(119.88),
            Some(60),
            Some(CvTime {
                time_value: 1000,
                time_scale: 60_000,
                flags: 0,
            }),
            &[144.0, 240.0],
        ),
        120
    );
    assert_eq!(
        resolve_refresh_hz_fallback(Some(59.94), None, None, &[]),
        60
    );
    assert_eq!(
        resolve_refresh_hz_fallback(Some(24.0), None, None, &[]),
        MIN_REFRESH_HZ
    );
    assert_eq!(
        resolve_refresh_hz_fallback(Some(500.0), None, None, &[]),
        MAX_REFRESH_HZ
    );
    assert_eq!(
        resolve_refresh_hz_fallback(Some(1e30), None, None, &[]),
        MAX_REFRESH_HZ
    );
}

#[test]
fn tier1_invalid_values_fall_through_to_tier2_virtual_display() {
    for bad in [
        Some(0.0),
        Some(-60.0),
        Some(23.9),
        Some(f64::NAN),
        Some(f64::INFINITY),
        Some(f64::NEG_INFINITY),
        None,
    ] {
        assert_eq!(
            resolve_refresh_hz_fallback(
                bad,
                Some(120),
                Some(CvTime {
                    time_value: 1000,
                    time_scale: 60_000,
                    flags: 0,
                }),
                &[144.0],
            ),
            120,
            "bad tier1={bad:?} 应降级到 Tier 2 虚拟显示器刷新率"
        );
    }

    // Tier 2 钳位上界 380Hz；低于 24Hz 的异常记录降级到 Tier 3。
    assert_eq!(
        resolve_refresh_hz_fallback(Some(0.0), Some(480), None, &[]),
        MAX_REFRESH_HZ
    );
    assert_eq!(
        resolve_refresh_hz_fallback(
            Some(0.0),
            Some(15),
            Some(CvTime {
                time_value: 1000,
                time_scale: 120_000,
                flags: 0,
            }),
            &[],
        ),
        120
    );
}

#[test]
fn tier3_cv_display_link_nominal_period_handles_promotion_and_rejects_invalid_cvtime() {
    // 典型 ProMotion 120Hz（Tier 1 返回 0.0）
    assert_eq!(
        resolve_refresh_hz_fallback(
            Some(0.0),
            None,
            Some(CvTime {
                time_value: 1000,
                time_scale: 120_000,
                flags: 0,
            }),
            &[60.0],
        ),
        120
    );
    // NTSC 59.94Hz (1001 / 60000)
    assert_eq!(
        resolve_refresh_hz_fallback(
            Some(0.0),
            None,
            Some(CvTime {
                time_value: 1001,
                time_scale: 60_000,
                flags: 0,
            }),
            &[],
        ),
        60
    );
    // 超出上界时钳位至 380Hz
    assert_eq!(
        resolve_refresh_hz_fallback(
            Some(0.0),
            None,
            Some(CvTime {
                time_value: 1,
                time_scale: 500,
                flags: 0,
            }),
            &[],
        ),
        MAX_REFRESH_HZ
    );

    // 各类无效 CVTime：indefinite / time_value <= 0 / time_scale <= 0 / < 24Hz 必须跳过并落入 Tier 4
    let invalid_periods = [
        CvTime {
            time_value: 1000,
            time_scale: 120_000,
            flags: K_CV_TIME_IS_INDEFINITE,
        },
        CvTime {
            time_value: 0,
            time_scale: 120_000,
            flags: 0,
        },
        CvTime {
            time_value: -1000,
            time_scale: 120_000,
            flags: 0,
        },
        CvTime {
            time_value: 1000,
            time_scale: 0,
            flags: 0,
        },
        CvTime {
            time_value: 1000,
            time_scale: -60_000,
            flags: 0,
        },
        CvTime {
            time_value: 1,
            time_scale: 10,
            flags: 0,
        },
    ];
    for period in invalid_periods {
        assert_eq!(
            resolve_refresh_hz_fallback(Some(0.0), None, Some(period), &[60.0, 144.0]),
            144,
            "无效 CVTime={period:?} 应降级至 Tier 4 AllDisplayModes 最大值"
        );
    }
}

#[test]
fn tier4_scans_all_modes_max_and_ignores_invalid_entries() {
    assert_eq!(
        resolve_refresh_hz_fallback(
            Some(0.0),
            None,
            None,
            &[
                0.0,
                f64::NAN,
                -120.0,
                23.5,
                60.0,
                119.9,
                144.0,
                f64::INFINITY
            ],
        ),
        144
    );
    assert_eq!(
        resolve_refresh_hz_fallback(Some(0.0), None, None, &[60.0, 480.0]),
        MAX_REFRESH_HZ
    );
}

#[test]
fn tier5_safe_fallback_returns_60hz_never_380() {
    assert_eq!(
        resolve_refresh_hz_fallback(
            Some(0.0),
            None,
            Some(CvTime {
                time_value: 0,
                time_scale: 0,
                flags: K_CV_TIME_IS_INDEFINITE,
            }),
            &[0.0, f64::NAN, 12.0],
        ),
        SAFE_FALLBACK_REFRESH_HZ
    );
    assert_eq!(SAFE_FALLBACK_REFRESH_HZ, 60);
    assert_eq!(resolve_refresh_hz_fallback(None, None, None, &[]), 60);
}

#[cfg(target_os = "macos")]
#[test]
fn live_display_max_refresh_hz_is_synchronous_on_background_thread_and_in_bounds() {
    // 验证在非主线程上同步调用绝不依赖 AppKit、绝不返回 None，且落在 24..=380 区间内。
    let hz = std::thread::spawn(|| rc_capture_macos::display_max_refresh_hz(None))
        .join()
        .expect("后台线程不应 panic");
    let val = hz.expect("macOS 上 display_max_refresh_hz 不得返回 None");
    assert!(
        (MIN_REFRESH_HZ..=MAX_REFRESH_HZ).contains(&val),
        "刷新率越界: {val}"
    );
}

#[cfg(target_os = "macos")]
#[test]
fn live_invalid_display_ids_fail_over_to_tier5_60hz_without_panic() {
    // 传入无效 CGDirectDisplayID（0 与 u32::MAX）：Tiers 1–4 均安全失败并落入 Tier 5 兜底 Some(60)。
    assert_eq!(
        rc_capture_macos::display_max_refresh_hz(Some(0)),
        Some(SAFE_FALLBACK_REFRESH_HZ)
    );
    assert_eq!(
        rc_capture_macos::display_max_refresh_hz(Some(u32::MAX)),
        Some(SAFE_FALLBACK_REFRESH_HZ)
    );
}
