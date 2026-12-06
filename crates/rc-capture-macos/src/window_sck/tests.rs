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

    // 3) 复用 CVPixelBufferPool 多次裁剪：同尺寸复用池、尺寸变化自动重建池
    let mut pool = None;
    let first = window_stream::crop_bgra_pixel_buffer_with_pool(&mut pool, &popup, crop, dst_res)
        .expect("pool crop 1");
    assert_eq!(pool.as_ref().map(|p| p.resolution()), Some(dst_res));
    let second = window_stream::crop_bgra_pixel_buffer_with_pool(&mut pool, &popup, crop, dst_res)
        .expect("pool crop 2");
    assert_eq!(first.info().0, 168);
    assert_eq!(second.info().1, 136);
    let upscaled = Resolution::new(336, 272);
    let third = window_stream::crop_bgra_pixel_buffer_with_pool(&mut pool, &popup, crop, upscaled)
        .expect("pool crop resized");
    assert_eq!(pool.as_ref().map(|p| p.resolution()), Some(upscaled));
    assert_eq!((third.info().0, third.info().1), (336, 272));
}

#[cfg(target_os = "macos")]
#[test]
fn shareable_content_cache_reuses_within_ttl_and_refreshes_on_expiry_or_force() {
    let mut cache =
        window_stream::ShareableContentCache::new(window_stream::SHAREABLE_CONTENT_CACHE_TTL);
    let t0 = Instant::now();
    let mut fetches = 0u32;

    let (v1, hit1) = cache
        .get_or_fetch_at::<&str>(t0, false, || {
            fetches += 1;
            Ok(fetches)
        })
        .expect("first fetch");
    assert_eq!((v1, hit1), (1, false));

    // 200ms (< 400ms TTL) 命中缓存
    let (v2, hit2) = cache
        .get_or_fetch_at::<&str>(t0 + Duration::from_millis(200), false, || {
            fetches += 1;
            Ok(fetches)
        })
        .expect("cached hit");
    assert_eq!((v2, hit2), (1, true));
    assert_eq!(fetches, 1);

    // 强制刷新（如新弹窗不在缓存快照中）绕过未过期缓存
    let (v3, hit3) = cache
        .get_or_fetch_at::<&str>(t0 + Duration::from_millis(250), true, || {
            fetches += 1;
            Ok(fetches)
        })
        .expect("forced refresh");
    assert_eq!((v3, hit3), (2, false));
    assert_eq!(fetches, 2);

    // 超过 400ms TTL 自动过期重新拉取
    let (v4, hit4) = cache
        .get_or_fetch_at::<&str>(t0 + Duration::from_millis(700), false, || {
            fetches += 1;
            Ok(fetches)
        })
        .expect("expired refresh");
    assert_eq!((v4, hit4), (3, false));
    assert_eq!(fetches, 3);
}

#[cfg(target_os = "macos")]
#[test]
fn custom_popover_first_frame_crop_is_stashed_not_dropped_and_marks_delivered() {
    let now = Instant::now();
    let inset_seen = Arc::new(std::sync::Mutex::new(None));
    let inset_cb = Arc::clone(&inset_seen);
    let cfg = WindowCaptureConfig {
        is_floating_popover: true,
        window_layer: 3,
        on_content_inset: Some(Arc::new(move |_wid, rect| {
            *inset_cb.lock().unwrap() = Some(rect);
        })),
        ..WindowCaptureConfig::default()
    };
    let mut backend = WindowSckBackend {
        window_id: 99,
        cfg,
        live: None,
        kind: WindowCaptureKind::CustomPopover,
        point_pixel_scale: 2.0,
        logical_size: (100.0, 80.0),
        window_layer: 3,
        capture_resolution: Resolution::new(200, 160),
        output_resolution: Resolution::new(200, 160),
        pixel_crop: None,
        gpu_crop_active: false,
        bgra_crop_pool: None,
        pending_cropped_first_frame: None,
        alpha_trim_done: false,
        is_focused: false,
        applied_thread_qos: None,
        minimized: false,
        origin_pts_us: None,
        last_emitted_ts_us: 0,
        seq: CaptureSeq(0),
        stream_started_at: now,
        last_frame_received_at: now,
        screenshot_fallback: ScreenshotFallbackState::new(),
        idle_refine: IdleRefineState::new(true),
        last_delivered_buffer: None,
        last_geometry_poll: now,
        invalidation: None,
        invalidation_msg: String::new(),
        diag_counters: Arc::new(rc_capture::CaptureDiagCounters::default()),
    };

    let popup = alloc_test_bgra_pixel_buffer(200, 160, |x, y| {
        if (16..184).contains(&x) && (12..148).contains(&y) {
            [0x11, 0x22, 0x33, 0xFF]
        } else {
            [0, 0, 0, 20]
        }
    });

    // 首帧触发 Crop 且输出尺寸改变 (200x160 -> 168x136)：返回 ResolutionChanged，
    // 但必须将已裁剪首帧暂存至 pending_cropped_first_frame 并标记 screenshot_fallback 已交付。
    let err = backend
        .process_candidate_buffer(popup, 10_000)
        .expect_err("首帧阴影裁剪改变输出尺寸应返回 ResolutionChanged");
    assert!(matches!(err, Error::Capture { .. }));
    assert_eq!(
        backend.invalidation,
        Some(InvalidationReason::ResolutionChanged)
    );
    assert_eq!(backend.output_resolution, Resolution::new(168, 136));
    assert!(backend.alpha_trim_done);
    assert!(inset_seen.lock().unwrap().is_some());
    assert_eq!(
        backend
            .screenshot_fallback
            .time_until_next(Duration::from_millis(50)),
        None,
        "暂存裁剪首帧后必须调用 screenshot_fallback.mark_frame_delivered()"
    );
    let (stashed_buf, stashed_pts) = backend
        .pending_cropped_first_frame
        .take()
        .expect("首帧绝不可丢弃，必须暂存待重建后立即交付");
    assert_eq!(stashed_pts, 10_000);
    assert_eq!((stashed_buf.info().0, stashed_buf.info().1), (168, 136));

    // 通过 finalize_delivered_frame 立即交付暂存首帧
    let delivered = backend
        .finalize_delivered_frame(stashed_buf, stashed_pts)
        .expect("finalize ok")
        .expect("stashed first frame emitted");
    assert_eq!(delivered.seq, CaptureSeq(1));
}
