//! ScreenCaptureKit 全屏与单窗采集配置色彩契约回归测试（Issue #23）。

use objc2_core_video::kCVPixelFormatType_32BGRA;
use objc2_screen_capture_kit::SCStreamConfiguration;
use rc_types::Resolution;

use crate::window_sck::shadow_crop::WindowCaptureKind;

use super::color_config::{
    clear_color_matrix, configure_bt709_ycbcr_matrix, inspect_sck_color_config_snapshots,
    read_config_color_matrix, read_config_color_space_name, read_raw_color_matrix,
    restore_raw_color_matrix,
};
use super::{make_configuration, window_stream::make_window_configuration, PIXEL_FORMAT_420V};

#[test]
fn bare_sck_configuration_color_getters_return_none_without_panicking() {
    // SAFETY: `SCStreamConfiguration::new` 为无参标准构造，不启动采集流、不触发 TCC 权限。
    let bare = unsafe { SCStreamConfiguration::new() };
    assert_eq!(
        read_config_color_space_name(&bare),
        None,
        "未显式设置 colorSpaceName 的裸 SCStreamConfiguration 应安全读回 None 而非 panic"
    );
    assert_eq!(
        read_config_color_matrix(&bare),
        None,
        "未显式设置 colorMatrix 的裸 SCStreamConfiguration 应安全读回 None 而非 panic"
    );
}

#[test]
fn color_matrix_clear_and_raw_rollback_restore_clean_state() {
    let res = Resolution::new(640, 480);
    let popup_cfg = make_window_configuration(res, 60, WindowCaptureKind::CustomPopover);

    // 初始 32BGRA 弹窗未设置 YCbCr 矩阵
    let prev_raw = read_raw_color_matrix(&popup_cfg);
    assert_eq!(read_config_color_matrix(&popup_cfg), None);

    // 模拟切 NV12 写入 BT.709，随后回滚恢复为 NULL
    configure_bt709_ycbcr_matrix(&popup_cfg);
    assert_eq!(
        read_config_color_matrix(&popup_cfg).as_deref(),
        Some("ITU_R_709_2")
    );
    restore_raw_color_matrix(&popup_cfg, prev_raw);
    assert_eq!(
        read_config_color_matrix(&popup_cfg),
        None,
        "回滚后 32BGRA 弹窗配置不得残留脏 ITU_R_709_2 矩阵"
    );
    assert_eq!(
        read_config_color_space_name(&popup_cfg).as_deref(),
        Some(crate::CAPTURE_COLOR_SPACE_NAME),
        "回滚 colorMatrix 后 sRGB 色彩空间必须保持完好"
    );

    // 模拟 reset_bgra_probe 显式清空已设置的 BT.709 矩阵
    configure_bt709_ycbcr_matrix(&popup_cfg);
    assert_eq!(
        read_config_color_matrix(&popup_cfg).as_deref(),
        Some("ITU_R_709_2")
    );
    clear_color_matrix(&popup_cfg);
    assert_eq!(
        read_config_color_matrix(&popup_cfg),
        None,
        "切回 32BGRA 后必须清除 colorMatrix 为 None"
    );
}

#[test]
fn fullscreen_and_window_configurations_enforce_srgb_and_bt709_contract() {
    let res = Resolution::new(1920, 1080);

    // 1. 全屏桌面采集配置必须同时绑定 '420v' + kCGColorSpaceSRGB + ITU_R_709_2
    let fullscreen = make_configuration(res, 60, false);
    // SAFETY: 只读 getter。
    let fs_fmt = unsafe { fullscreen.pixelFormat() };
    assert_eq!(fs_fmt, PIXEL_FORMAT_420V);
    assert_eq!(
        read_config_color_space_name(&fullscreen).as_deref(),
        Some(crate::CAPTURE_COLOR_SPACE_NAME),
        "全屏采集配置必须显式绑定 kCGColorSpaceSRGB，杜绝广色域物理屏（BT.2020/P3）掉色"
    );
    assert_eq!(
        read_config_color_matrix(&fullscreen).as_deref(),
        Some("ITU_R_709_2"),
        "全屏采集配置必须显式绑定 BT.709 YCbCr 矩阵"
    );

    // 2. 普通应用窗口：'420v' + kCGColorSpaceSRGB + ITU_R_709_2
    let normal_win = make_window_configuration(res, 60, WindowCaptureKind::Normal);
    // SAFETY: 只读 getter。
    let normal_fmt = unsafe { normal_win.pixelFormat() };
    assert_eq!(normal_fmt, PIXEL_FORMAT_420V);
    assert_eq!(
        read_config_color_space_name(&normal_win).as_deref(),
        Some(crate::CAPTURE_COLOR_SPACE_NAME),
        "普通单窗采集必须显式绑定 kCGColorSpaceSRGB"
    );
    assert_eq!(
        read_config_color_matrix(&normal_win).as_deref(),
        Some("ITU_R_709_2"),
        "普通单窗采集必须显式绑定 BT.709 矩阵"
    );

    // 3. 弹窗 / 原生菜单首帧 32BGRA 探测路径：kCGColorSpaceSRGB 且未设置多余 YCbCr 矩阵
    for popup_kind in [
        WindowCaptureKind::CustomPopover,
        WindowCaptureKind::NativeMenu,
    ] {
        let popup_cfg = make_window_configuration(res, 60, popup_kind);
        // SAFETY: 只读 getter。
        let popup_fmt = unsafe { popup_cfg.pixelFormat() };
        assert_eq!(popup_fmt, kCVPixelFormatType_32BGRA);
        assert_eq!(
            read_config_color_space_name(&popup_cfg).as_deref(),
            Some(crate::CAPTURE_COLOR_SPACE_NAME),
            "弹窗/菜单({popup_kind:?}) 32BGRA 首帧路径必须显式绑定 kCGColorSpaceSRGB"
        );
        assert_eq!(
            read_config_color_matrix(&popup_cfg),
            None,
            "32BGRA 初始配置不应设置 YCbCr 矩阵且读回绝不能 panic"
        );
    }

    // 4. 公开快照汇总与各路径逐项一致
    let snaps = inspect_sck_color_config_snapshots();
    assert_eq!(
        snaps.fullscreen.color_space_name.as_deref(),
        Some(crate::CAPTURE_COLOR_SPACE_NAME)
    );
    assert_eq!(
        snaps.fullscreen.color_matrix.as_deref(),
        Some("ITU_R_709_2")
    );
    assert_eq!(
        snaps.normal_window.color_space_name.as_deref(),
        Some(crate::CAPTURE_COLOR_SPACE_NAME)
    );
    assert_eq!(
        snaps.normal_window.color_matrix.as_deref(),
        Some("ITU_R_709_2")
    );
    assert_eq!(
        snaps.custom_popover.color_space_name.as_deref(),
        Some(crate::CAPTURE_COLOR_SPACE_NAME)
    );
    assert_eq!(snaps.custom_popover.color_matrix, None);
    assert_eq!(
        snaps.native_menu.color_space_name.as_deref(),
        Some(crate::CAPTURE_COLOR_SPACE_NAME)
    );
    assert_eq!(snaps.native_menu.color_matrix, None);
}
