//! 跨 crate 色彩契约门禁测试（Issue #23）：
//! 断言采集侧 `SCStreamConfiguration.colorSpaceName` 与渲染侧 `CAMetalLayer.colorspace`
//! 严格同源（均为 `kCGColorSpaceSRGB`），任何一侧单边漂移都会在 CI 中立即失败。

#![cfg(target_os = "macos")]

use rc_render_macos::{MetalRenderer, MetalRendererConfig};

#[test]
fn capture_sck_colorspace_matches_metal_renderer_cametal_layer_colorspace() {
    let expected_cs = rc_capture_macos::CAPTURE_COLOR_SPACE_NAME;
    let snaps = rc_capture_macos::inspect_sck_color_config_snapshots();

    assert_eq!(
        snaps.fullscreen.color_space_name.as_deref(),
        Some(expected_cs),
        "全屏 SCStreamConfiguration.colorSpaceName 必须为 {expected_cs}"
    );
    assert_eq!(
        snaps.fullscreen.color_matrix.as_deref(),
        Some("ITU_R_709_2"),
        "全屏 SCStreamConfiguration.colorMatrix 必须为 ITU_R_709_2"
    );
    assert_eq!(
        snaps.normal_window.color_space_name.as_deref(),
        Some(expected_cs),
        "普通单窗 SCStreamConfiguration.colorSpaceName 必须为 {expected_cs}"
    );
    assert_eq!(
        snaps.normal_window.color_matrix.as_deref(),
        Some("ITU_R_709_2"),
        "普通单窗 SCStreamConfiguration.colorMatrix 必须为 ITU_R_709_2"
    );
    assert_eq!(
        snaps.custom_popover.color_space_name.as_deref(),
        Some(expected_cs),
        "自定义弹窗 SCStreamConfiguration.colorSpaceName 必须为 {expected_cs}"
    );
    assert_eq!(
        snaps.native_menu.color_space_name.as_deref(),
        Some(expected_cs),
        "原生菜单 SCStreamConfiguration.colorSpaceName 必须为 {expected_cs}"
    );

    let isolated = MetalRenderer::new(MetalRendererConfig {
        size: (320, 180),
        vsync: false,
        session_start: None,
        cursor_compositing: false,
        async_present: false,
        retain_last_frame: false,
        share_process_gpu: false,
        maximum_drawable_count: 2,
    })
    .expect("创建独立 MetalRenderer 失败");

    let shared = MetalRenderer::new(MetalRendererConfig {
        size: (320, 180),
        vsync: false,
        session_start: None,
        cursor_compositing: false,
        async_present: false,
        retain_last_frame: false,
        share_process_gpu: true,
        maximum_drawable_count: 2,
    })
    .expect("创建共享 GPU MetalRenderer 失败");

    assert_eq!(
        isolated.colorspace_name().as_deref(),
        Some(expected_cs),
        "独立 MetalRenderer 的 CAMetalLayer.colorspace 必须与采集侧 colorSpaceName 完全一致"
    );
    assert_eq!(
        shared.colorspace_name().as_deref(),
        Some(expected_cs),
        "共享 GPU MetalRenderer（含单窗代理路径）的 CAMetalLayer.colorspace 必须与采集侧 colorSpaceName 完全一致"
    );
}
