//! 单窗 SCK 后端内部单元测试（含无锁代际门控、邮箱隔离、CoreVideo `32BGRA` 真实缓冲裁剪与参数校验）。

#[cfg(target_os = "macos")]
use std::ptr::NonNull;
#[cfg(target_os = "macos")]
use std::time::Duration;

#[cfg(target_os = "macos")]
use objc2_core_foundation::CFRetained;
#[cfg(target_os = "macos")]
use objc2_core_video::{
    kCVPixelFormatType_32BGRA, kCVReturnSuccess, CVPixelBuffer, CVPixelBufferCreate,
    CVPixelBufferGetBaseAddress, CVPixelBufferGetBytesPerRow, CVPixelBufferLockBaseAddress,
    CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress,
};
#[cfg(target_os = "macos")]
use rc_pipeline::WindowCaptureConfig;
#[cfg(target_os = "macos")]
use rc_types::{Error, Resolution};

#[cfg(target_os = "macos")]
use super::*;

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
fn alloc_test_bgra_pixel_buffer(
    width: usize,
    height: usize,
    fill_pixel: impl Fn(usize, usize) -> [u8; 4],
) -> PixelBufferHandle {
    let mut raw_pb: *mut CVPixelBuffer = std::ptr::null_mut();
    // SAFETY: 测试用合法尺寸与 32BGRA 格式，raw_pb 为栈上可写出参。
    let rv = unsafe {
        CVPixelBufferCreate(
            None,
            width,
            height,
            kCVPixelFormatType_32BGRA,
            None,
            NonNull::from(&mut raw_pb),
        )
    };
    assert_eq!(rv, kCVReturnSuccess, "CVPixelBufferCreate 失败: {rv}");
    let nonnull = NonNull::new(raw_pb).expect("CVPixelBuffer 非空");
    // SAFETY: Create 规则返回 +1 引用，交给 CFRetained 托管释放。
    let pb: CFRetained<CVPixelBuffer> = unsafe { CFRetained::from_raw(nonnull) };
    // SAFETY: 独占新分配的 CVPixelBuffer，加锁填充后立即解锁。
    unsafe {
        assert_eq!(
            CVPixelBufferLockBaseAddress(&pb, CVPixelBufferLockFlags(0)),
            kCVReturnSuccess
        );
        let base = CVPixelBufferGetBaseAddress(&pb) as *mut u8;
        let bpr = CVPixelBufferGetBytesPerRow(&pb);
        let slice = std::slice::from_raw_parts_mut(base, bpr * height);
        for y in 0..height {
            for x in 0..width {
                let off = y * bpr + x * 4;
                slice[off..off + 4].copy_from_slice(&fill_pixel(x, y));
            }
        }
        CVPixelBufferUnlockBaseAddress(&pb, CVPixelBufferLockFlags(0));
    }
    PixelBufferHandle(pb)
}

#[cfg(target_os = "macos")]
#[test]
fn create_window_sck_backend_rejects_zero_window_id_and_zero_fps() {
    let err_wid = create_window_sck_backend(0, &WindowCaptureConfig::default())
        .err()
        .expect("window_id=0 必须被拒");
    assert!(matches!(err_wid, Error::InvalidConfig(_)));

    let err_fps = create_window_sck_backend(
        42,
        &WindowCaptureConfig {
            target_fps: 0,
            ..WindowCaptureConfig::default()
        },
    )
    .err()
    .expect("target_fps=0 必须被拒");
    assert!(matches!(err_fps, Error::InvalidConfig(_)));
}

#[cfg(target_os = "macos")]
#[test]
fn window_config_gate_blocks_during_reconfigure_and_advances_generation() {
    let gate = WindowConfigGate::new(Resolution::new(800, 600));
    assert_eq!(gate.snapshot(), (1, Resolution::new(800, 600), false));

    let gen2 = gate.begin_reconfigure(Resolution::new(1024, 768));
    assert_eq!(gen2, 2);
    assert_eq!(gate.snapshot(), (2, Resolution::new(1024, 768), true));

    gate.finish_reconfigure();
    assert_eq!(gate.snapshot(), (2, Resolution::new(1024, 768), false));
    assert_eq!(gate.current_generation(), 2);
}

#[cfg(target_os = "macos")]
#[test]
fn window_mailbox_prioritizes_control_and_clears_stale_frames() {
    let mb: WindowFrameMailbox<u32> = WindowFrameMailbox::new();
    assert!(!mb.push_frame(window_stream::WindowFramePayload {
        buffer: 1,
        pts_us: 100,
        generation: 1,
    }));
    // 最新帧覆写旧帧
    assert!(mb.push_frame(window_stream::WindowFramePayload {
        buffer: 2,
        pts_us: 200,
        generation: 1,
    }));
    // Resize 清空残帧
    mb.clear_pending_frame();
    assert!(mb.recv_timeout(Duration::ZERO).is_none());

    // 控制事件优先于视频帧，且 Stopped 不会被 Suspended 降级
    mb.push_frame(window_stream::WindowFramePayload {
        buffer: 3,
        pts_us: 300,
        generation: 2,
    });
    mb.push_control(WindowControlEvent::Stopped {
        message: "closed".into(),
    });
    mb.push_control(WindowControlEvent::Suspended);
    match mb.recv_timeout(Duration::ZERO) {
        Some(WindowFrameEvent::Control(WindowControlEvent::Stopped { message })) => {
            assert_eq!(message, "closed");
        }
        _ => panic!("控制事件必须优先返回且 Stopped 不得被 Suspended 降级"),
    }
    match mb.recv_timeout(Duration::ZERO) {
        Some(WindowFrameEvent::Frame(f)) => assert_eq!(f.buffer, 3),
        _ => panic!("控制事件消费后应继续返回残留视频帧"),
    }
}

#[cfg(target_os = "macos")]
#[test]
fn real_cv_pixel_buffer_ghost_shell_and_shadow_crop_roundtrip() {
    // 1) 全透明幽灵壳 CVPixelBuffer 必须被检出为 GhostShell
    let ghost = alloc_test_bgra_pixel_buffer(160, 120, |_, _| [0, 0, 0, 0]);
    assert_eq!(
        window_stream::inspect_bgra_pixel_buffer(&ghost, 80.0, 60.0, 2.0, true),
        BgraInspectResult::GhostShell
    );

    // 2) 带透明阴影外框的自定义弹窗：检测裁剪并生成新 IOSurface CVPixelBuffer
    let popup = alloc_test_bgra_pixel_buffer(200, 160, |x, y| {
        if (16..184).contains(&x) && (12..148).contains(&y) {
            [0x11, 0x22, 0x33, 0xFF]
        } else {
            [0, 0, 0, 20]
        }
    });
    let inspected = window_stream::inspect_bgra_pixel_buffer(&popup, 100.0, 80.0, 2.0, true);
    let crop = match inspected {
        BgraInspectResult::Visible(AlphaTrimDecision::Crop {
            pixel_crop,
            content_inset,
        }) => {
            assert_eq!(
                pixel_crop,
                PixelCropRect {
                    x: 16,
                    y: 12,
                    width: 168,
                    height: 136,
                }
            );
            assert!((content_inset.x - 8.0).abs() < 1e-3);
            assert!((content_inset.y - 6.0).abs() < 1e-3);
            assert!((content_inset.width - 84.0).abs() < 1e-3);
            assert!((content_inset.height - 68.0).abs() < 1e-3);
            pixel_crop
        }
        other => panic!("期望检测到透明阴影裁剪，实际 {other:?}"),
    };

    let dst_res = Resolution::new(crop.width as u32, crop.height as u32);
    let cropped = window_stream::crop_bgra_pixel_buffer(&popup, crop, dst_res)
        .expect("crop_bgra_pixel_buffer 必须成功生成裁剪后的 CVPixelBuffer");
    let (cw, ch, _, cfmt) = cropped.info();
    assert_eq!((cw, ch), (168, 136));
    assert_eq!(cfmt, kCVPixelFormatType_32BGRA);
}
