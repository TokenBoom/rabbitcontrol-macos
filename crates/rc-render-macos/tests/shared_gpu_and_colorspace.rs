//! MEDIA-P1-1（`CAMetalLayer.colorspace = kCGColorSpaceSRGB`）与 PERF-P1-5（进程级共享 Metal 资源束、
//! `retain_last_frame = false`、`maximum_drawable_count` 钳位及跨窗共享生命周期）集成测试。

#![cfg(target_os = "macos")]

use std::ffi::c_void;
use std::ptr::NonNull;

use objc2_core_foundation::{
    kCFTypeDictionaryKeyCallBacks, kCFTypeDictionaryValueCallBacks, CFBoolean, CFDictionary,
    CFRetained,
};
use objc2_core_video::{
    kCVPixelFormatType_32BGRA, kCVReturnSuccess, CVPixelBuffer, CVPixelBufferCreate,
};
use rc_capture::FrameTexture;
use rc_decode::DecodedFrame;
use rc_render::Renderer;
use rc_render_macos::{MetalRenderer, MetalRendererConfig};
use rc_types::Timestamp;

fn make_bgra_pixel_buffer(width: usize, height: usize) -> CFRetained<CVPixelBuffer> {
    // SAFETY: SDK 静态常量 CFString 在进程生命周期内恒有效。
    let io_key = unsafe { objc2_core_video::kCVPixelBufferIOSurfacePropertiesKey };
    // SAFETY: 同上。
    let metal_key = unsafe { objc2_core_video::kCVPixelBufferMetalCompatibilityKey };

    let empty_keys: [*const c_void; 0] = [];
    let empty_values: [*const c_void; 0] = [];
    // SAFETY: 空字典参数合法，回调为 CoreFoundation SDK 常量。
    let io_props = unsafe {
        CFDictionary::new(
            None,
            empty_keys.as_ptr() as *mut *const c_void,
            empty_values.as_ptr() as *mut *const c_void,
            0,
            &kCFTypeDictionaryKeyCallBacks,
            &kCFTypeDictionaryValueCallBacks,
        )
    }
    .expect("create IOSurface props dictionary");

    let metal_true = CFBoolean::new(true);
    let keys: [*const c_void; 2] = [
        io_key as *const _ as *const c_void,
        metal_key as *const _ as *const c_void,
    ];
    let values: [*const c_void; 2] = [
        CFRetained::as_ptr(&io_props)
            .as_ptr()
            .cast_const()
            .cast::<c_void>(),
        metal_true as *const CFBoolean as *const c_void,
    ];
    // SAFETY: 栈上 2 项键值数组在调用期间存活，全部为有效 CF 对象。
    let attrs = unsafe {
        CFDictionary::new(
            None,
            keys.as_ptr() as *mut *const c_void,
            values.as_ptr() as *mut *const c_void,
            2,
            &kCFTypeDictionaryKeyCallBacks,
            &kCFTypeDictionaryValueCallBacks,
        )
    }
    .expect("create Metal-compatible pixel buffer attrs");

    let mut out: *mut CVPixelBuffer = std::ptr::null_mut();
    // SAFETY: `out` 为合法栈出参指针，`attrs` 存活。
    let rv = unsafe {
        CVPixelBufferCreate(
            None,
            width,
            height,
            kCVPixelFormatType_32BGRA,
            Some(&attrs),
            NonNull::from(&mut out),
        )
    };
    assert_eq!(rv, kCVReturnSuccess, "CVPixelBufferCreate failed: {rv}");
    // SAFETY: `rv == kCVReturnSuccess` 时 `out` 为 +1 所有权的新 `CVPixelBuffer`。
    unsafe { CFRetained::from_raw(NonNull::new(out).expect("non-null CVPixelBuffer")) }
}

fn make_decoded_frame(buf: &CFRetained<CVPixelBuffer>, w: u32, h: u32) -> DecodedFrame {
    DecodedFrame {
        texture: FrameTexture::CVPixelBuffer(CFRetained::as_ptr(buf).as_ptr().cast::<c_void>()),
        width: w,
        height: h,
        decode_done_ts: Timestamp(120),
    }
}

#[test]
fn cametal_layer_colorspace_is_srgb_for_isolated_and_shared_renderers() {
    let isolated = MetalRenderer::new(MetalRendererConfig {
        size: (128, 128),
        share_process_gpu: false,
        ..MetalRendererConfig::default()
    })
    .expect("init isolated MetalRenderer");
    assert_eq!(
        isolated.colorspace_name().as_deref(),
        Some("kCGColorSpaceSRGB"),
        "isolated renderer CAMetalLayer must explicitly bind kCGColorSpaceSRGB"
    );

    let shared = MetalRenderer::new(MetalRendererConfig {
        size: (128, 128),
        share_process_gpu: true,
        ..MetalRendererConfig::default()
    })
    .expect("init shared MetalRenderer");
    assert_eq!(
        shared.colorspace_name().as_deref(),
        Some("kCGColorSpaceSRGB"),
        "shared renderer CAMetalLayer must explicitly bind kCGColorSpaceSRGB"
    );
}

#[test]
fn maximum_drawable_count_clamps_between_two_and_three_with_default_three() {
    let default_cfg = MetalRendererConfig::default();
    assert!(default_cfg.retain_last_frame);
    assert_eq!(default_cfg.maximum_drawable_count, 3);
    assert!(!default_cfg.share_process_gpu);

    let r_default = MetalRenderer::new(MetalRendererConfig {
        size: (64, 64),
        ..default_cfg
    })
    .expect("default renderer");
    assert_eq!(r_default.maximum_drawable_count(), 3);

    let r_popover = MetalRenderer::new(MetalRendererConfig {
        size: (64, 64),
        maximum_drawable_count: 2,
        ..MetalRendererConfig::default()
    })
    .expect("popover renderer");
    assert_eq!(r_popover.maximum_drawable_count(), 2);

    let r_low = MetalRenderer::new(MetalRendererConfig {
        size: (64, 64),
        maximum_drawable_count: 1,
        ..MetalRendererConfig::default()
    })
    .expect("clamped low renderer");
    assert_eq!(r_low.maximum_drawable_count(), 2);

    let r_high = MetalRenderer::new(MetalRendererConfig {
        size: (64, 64),
        maximum_drawable_count: 8,
        ..MetalRendererConfig::default()
    })
    .expect("clamped high renderer");
    assert_eq!(r_high.maximum_drawable_count(), 3);
}

#[test]
fn retain_last_frame_false_avoids_holding_pixel_buffer_in_sync_and_async_modes() {
    let buf = make_bgra_pixel_buffer(64, 64);

    // 1. 默认 retain_last_frame = true：呈现后保留末帧引用（全屏静帧补帧行为不变）。
    let mut r_retain = MetalRenderer::new(MetalRendererConfig {
        size: (64, 64),
        retain_last_frame: true,
        async_present: false,
        ..MetalRendererConfig::default()
    })
    .expect("sync retain renderer");
    assert!(!r_retain.has_retained_last_frame());
    r_retain
        .present(make_decoded_frame(&buf, 64, 64))
        .expect("present with retain_last_frame=true");
    assert!(r_retain.has_retained_last_frame());

    // 2. 同步模式 retain_last_frame = false：呈现后绝不持有末帧引用。
    let mut r_no_retain_sync = MetalRenderer::new(MetalRendererConfig {
        size: (64, 64),
        retain_last_frame: false,
        async_present: false,
        share_process_gpu: true,
        ..MetalRendererConfig::default()
    })
    .expect("sync no-retain renderer");
    r_no_retain_sync
        .present(make_decoded_frame(&buf, 64, 64))
        .expect("present sync with retain_last_frame=false");
    assert!(!r_no_retain_sync.has_retained_last_frame());

    // 3. 异步模式 retain_last_frame = false：投递后同样不持有末帧引用。
    let mut r_no_retain_async = MetalRenderer::new(MetalRendererConfig {
        size: (64, 64),
        retain_last_frame: false,
        async_present: true,
        share_process_gpu: true,
        maximum_drawable_count: 2,
        ..MetalRendererConfig::default()
    })
    .expect("async no-retain renderer");
    r_no_retain_async
        .present(make_decoded_frame(&buf, 64, 64))
        .expect("present async with retain_last_frame=false");
    assert!(!r_no_retain_async.has_retained_last_frame());
}

#[test]
fn share_process_gpu_reuses_bundle_and_survives_sibling_resize_and_drop() {
    let mut r1 = MetalRenderer::new(MetalRendererConfig {
        size: (64, 64),
        retain_last_frame: false,
        maximum_drawable_count: 2,
        share_process_gpu: true,
        ..MetalRendererConfig::default()
    })
    .expect("shared renderer 1");

    let mut r2 = MetalRenderer::new(MetalRendererConfig {
        size: (64, 64),
        retain_last_frame: false,
        maximum_drawable_count: 3,
        share_process_gpu: true,
        ..MetalRendererConfig::default()
    })
    .expect("shared renderer 2");

    let r_isolated = MetalRenderer::new(MetalRendererConfig {
        size: (64, 64),
        share_process_gpu: false,
        ..MetalRendererConfig::default()
    })
    .expect("isolated renderer");

    assert!(r1.is_using_shared_gpu());
    assert!(r2.is_using_shared_gpu());
    assert!(!r_isolated.is_using_shared_gpu());
    assert!(
        r1.shares_gpu_resources_with(&r2),
        "shared renderers must reuse identical MTLDevice/MTLCommandQueue/CVMetalTextureCache/Pipelines"
    );
    assert!(
        !r1.shares_gpu_resources_with(&r_isolated),
        "isolated renderer must NOT alias shared queue/cache/pipelines"
    );

    let buf = make_bgra_pixel_buffer(64, 64);
    r1.present(make_decoded_frame(&buf, 64, 64))
        .expect("r1 present");
    r1.resize((96, 96)).expect("r1 resize triggers cache flush");
    drop(r1);

    // 销毁 r1 仅 flush 共享纹理缓存而不破坏共享资源束，r2 必须能继续正常呈现。
    r2.present(make_decoded_frame(&buf, 64, 64))
        .expect("r2 must remain healthy after sibling r1 drops");
    assert_eq!(r2.present_count(), 1);
    assert!(!r2.has_retained_last_frame());
}

#[test]
fn pacing_fps_accessor_tracks_enabled_and_disabled_states() {
    let mut r = MetalRenderer::new(MetalRendererConfig {
        size: (64, 64),
        share_process_gpu: true,
        ..MetalRendererConfig::default()
    })
    .expect("renderer");
    assert_eq!(r.pacing_fps(), None);
    r.set_pacing_fps(Some(120));
    assert_eq!(r.pacing_fps(), Some(120));
    r.set_pacing_fps(Some(60));
    assert_eq!(r.pacing_fps(), Some(60));
    r.set_pacing_fps(Some(0));
    assert_eq!(r.pacing_fps(), None);
    r.set_pacing_fps(None);
    assert_eq!(r.pacing_fps(), None);
}
