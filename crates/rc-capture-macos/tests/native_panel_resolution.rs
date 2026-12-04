use rc_capture_macos::{
    display_native_resolution, main_display_native_resolution, select_native_panel_resolution,
    DisplayModeNativeCandidate, K_DISPLAY_MODE_DEFAULT_FLAG, K_DISPLAY_MODE_INTERLACED_FLAG,
    K_DISPLAY_MODE_NATIVE_FLAG, K_DISPLAY_MODE_VALID_FLAG,
};
use rc_types::Resolution;

#[test]
fn select_native_panel_resolution_distinguishes_betterdisplay_supersampling_from_true_5k() {
    // 复现 Issue #6（DELL U2515H 2K 原生 + BetterDisplay 5K HiDPI 超采样）
    let dell_modes = [
        // 1280x720@2x native=true default=false (pixel = 2560x1440)
        DisplayModeNativeCandidate {
            pixel_width: 2560,
            pixel_height: 1440,
            io_flags: 0x0200_0003,
            usable_for_desktop: true,
        },
        // 2560x1440@1x native=true default=true (pixel = 2560x1440)
        DisplayModeNativeCandidate {
            pixel_width: 2560,
            pixel_height: 1440,
            io_flags: 0x0200_0007,
            usable_for_desktop: true,
        },
        // 2560x1440@2x BetterDisplay 超采样 native=false (pixel = 5120x2880)
        DisplayModeNativeCandidate {
            pixel_width: 5120,
            pixel_height: 2880,
            io_flags: 0x0020_0003,
            usable_for_desktop: true,
        },
    ];
    assert_eq!(
        select_native_panel_resolution(&dell_modes),
        Some(Resolution::new(2560, 1440))
    );

    // 真 5K Studio Display：native 标志直接位于 5120x2880
    let studio_modes = [DisplayModeNativeCandidate {
        pixel_width: 5120,
        pixel_height: 2880,
        io_flags: K_DISPLAY_MODE_VALID_FLAG
            | K_DISPLAY_MODE_DEFAULT_FLAG
            | K_DISPLAY_MODE_NATIVE_FLAG,
        usable_for_desktop: true,
    }];
    assert_eq!(
        select_native_panel_resolution(&studio_modes),
        Some(Resolution::new(5120, 2880))
    );
}

#[test]
fn select_native_panel_resolution_handles_mbp_dual_mode_interlaced_and_invalid_modes() {
    // 14" MBP：原生 3024x1964 与「更多空间」超采样 3600x2338 并存
    let mbp_modes = [
        DisplayModeNativeCandidate {
            pixel_width: 3600,
            pixel_height: 2338,
            io_flags: 0x3,
            usable_for_desktop: true,
        },
        DisplayModeNativeCandidate {
            pixel_width: 3024,
            pixel_height: 1964,
            io_flags: 0x0200_0007,
            usable_for_desktop: true,
        },
    ];
    assert_eq!(
        select_native_panel_resolution(&mbp_modes),
        Some(Resolution::new(3024, 1964))
    );

    // 双模屏（1080p 与 4K 均带 native 标志）：优先最大物理像素面积 3840x2160
    let dual_modes = [
        DisplayModeNativeCandidate {
            pixel_width: 1920,
            pixel_height: 1080,
            io_flags: K_DISPLAY_MODE_VALID_FLAG
                | K_DISPLAY_MODE_DEFAULT_FLAG
                | K_DISPLAY_MODE_NATIVE_FLAG,
            usable_for_desktop: true,
        },
        DisplayModeNativeCandidate {
            pixel_width: 3840,
            pixel_height: 2160,
            io_flags: K_DISPLAY_MODE_VALID_FLAG | K_DISPLAY_MODE_NATIVE_FLAG,
            usable_for_desktop: true,
        },
    ];
    assert_eq!(
        select_native_panel_resolution(&dual_modes),
        Some(Resolution::new(3840, 2160))
    );

    // 过滤隔行扫描、无效（缺 VALID 位）与退化尺寸；优先桌面可用模式
    let filtered = [
        DisplayModeNativeCandidate {
            pixel_width: 7680,
            pixel_height: 4320,
            io_flags: K_DISPLAY_MODE_NATIVE_FLAG, // 缺 VALID
            usable_for_desktop: true,
        },
        DisplayModeNativeCandidate {
            pixel_width: 5120,
            pixel_height: 2880,
            io_flags: K_DISPLAY_MODE_VALID_FLAG
                | K_DISPLAY_MODE_NATIVE_FLAG
                | K_DISPLAY_MODE_INTERLACED_FLAG,
            usable_for_desktop: true,
        },
        DisplayModeNativeCandidate {
            pixel_width: 4096,
            pixel_height: 2160,
            io_flags: K_DISPLAY_MODE_VALID_FLAG | K_DISPLAY_MODE_NATIVE_FLAG,
            usable_for_desktop: false,
        },
        DisplayModeNativeCandidate {
            pixel_width: 2561,
            pixel_height: 1441,
            io_flags: K_DISPLAY_MODE_VALID_FLAG | K_DISPLAY_MODE_NATIVE_FLAG,
            usable_for_desktop: true,
        },
    ];
    assert_eq!(
        select_native_panel_resolution(&filtered),
        Some(Resolution::new(2560, 1440))
    );

    // 无 native 标志或空列表返回 None
    assert_eq!(select_native_panel_resolution(&[]), None);
    assert_eq!(
        select_native_panel_resolution(&[DisplayModeNativeCandidate {
            pixel_width: 2560,
            pixel_height: 1440,
            io_flags: K_DISPLAY_MODE_VALID_FLAG,
            usable_for_desktop: true,
        }]),
        None
    );
}

#[test]
fn display_native_resolution_rejects_null_display_id_and_is_even_when_present() {
    // kCGNullDirectDisplay == 0 必须被显式拦截返回 None
    assert_eq!(display_native_resolution(Some(0)), None);

    if let Some(res) = main_display_native_resolution() {
        assert!(res.width >= 2 && res.height >= 2);
        assert!(res.is_even(), "面板原生分辨率应为偶数: {res:?}");
        assert_eq!(display_native_resolution(None), Some(res));
    }
}
