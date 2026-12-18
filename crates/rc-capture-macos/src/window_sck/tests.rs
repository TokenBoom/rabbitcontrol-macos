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
        last_window_origin: (0.0, 0.0),
        last_observed_display_scale: Some(2.0),
        scale_settle: super::shadow_crop::ScaleSettleState::new(),
        last_display_scale_check: now,
        logical_size: (100.0, 80.0),
        window_layer: 3,
        capture_resolution: Resolution::new(200, 160),
        output_resolution: Resolution::new(200, 160),
        pixel_crop: None,
        gpu_crop_active: false,
        bgra_crop_pool: None,
        pending_cropped_first_frame: None,
        alpha_trim_done: false,
        reported_content_inset: false,
        is_focused: false,
        applied_thread_qos: None,
        minimized: false,
        origin_pts_us: None,
        last_emitted_rel_us: 0,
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
    assert!(
        backend
            .screenshot_fallback
            .time_until_next(Duration::from_millis(50))
            .is_some(),
        "暂存裁剪首帧尚未真正交付前应保持 screenshot_fallback 武装，防重建失败丢失补拍兜底"
    );
    let (stashed_buf, stashed_pts) = backend
        .pending_cropped_first_frame
        .take()
        .expect("首帧绝不可丢弃，必须暂存待重建后立即交付");
    assert_eq!(stashed_pts, 10_000);
    assert_eq!((stashed_buf.info().0, stashed_buf.info().1), (168, 136));

    // 通过 finalize_delivered_frame 立即交付暂存首帧，并在真实交付时解除 screenshot_fallback
    let delivered = backend
        .finalize_delivered_frame(stashed_buf, stashed_pts)
        .expect("finalize ok")
        .expect("stashed first frame emitted");
    assert_eq!(
        backend
            .screenshot_fallback
            .time_until_next(Duration::from_millis(50)),
        None,
        "首帧经 finalize_delivered_frame 真正交付后必须解除 screenshot_fallback"
    );
    assert_eq!(delivered.timestamp.0, 0);

    // 验证后续正常递增时间戳不误加 +1us，回退/相等时间戳严格单调递增
    let next_buf_ok = alloc_test_bgra_pixel_buffer(168, 136, |_, _| [0x44, 0x55, 0x66, 0xFF]);
    let delivered2 = backend
        .finalize_delivered_frame(next_buf_ok, 26_000)
        .expect("finalize2 ok")
        .expect("second frame emitted");
    assert_eq!(delivered2.timestamp.0, 16_000, "正常递增帧不得误加 +1us");
    let next_buf_eq = alloc_test_bgra_pixel_buffer(168, 136, |_, _| [0x44, 0x55, 0x66, 0xFF]);
    let delivered3 = backend
        .finalize_delivered_frame(next_buf_eq, 26_000)
        .expect("finalize3 ok")
        .expect("third frame emitted");
    assert_eq!(
        delivered3.timestamp.0, 16_001,
        "相等/回退时间戳必须严格单调 +1us"
    );

    // 验证 SCScreenshotManager 补拍 PTS 清洗：过滤 kCMTimeZero(Some(0))、过期与未来 PTS
    assert_eq!(
        window_stream::WindowStreamHandles::sanitize_screenshot_pts_us(Some(0), 500_000),
        500_000
    );
    assert_eq!(
        window_stream::WindowStreamHandles::sanitize_screenshot_pts_us(Some(450_000), 500_000),
        500_000
    );
    assert_eq!(
        window_stream::WindowStreamHandles::sanitize_screenshot_pts_us(Some(550_000), 500_000),
        500_000
    );
    assert_eq!(
        window_stream::WindowStreamHandles::sanitize_screenshot_pts_us(Some(498_000), 500_000),
        498_000
    );
    assert_eq!(delivered.seq, CaptureSeq(1));
}

#[cfg(target_os = "macos")]
#[test]
fn virtual_display_target_mode_prefers_2x_hidpi_and_falls_back_to_logical_1x() {
    use crate::ffi::privacy_and_virtual::{
        select_virtual_display_target_mode, VirtualDisplayModeChoice,
    };

    // 1. 典型 HiDPI 虚拟屏模式列表（含 3840x2160@1x、960x540@2x、1920x1080@1x 与 1920x1080@2x 60/120Hz）
    let modes = vec![
        (3840, 2160, 3840, 2160, 60),
        (960, 540, 1920, 1080, 60),
        (1920, 1080, 1920, 1080, 60),
        (1920, 1080, 3840, 2160, 60),
        (1920, 1080, 3840, 2160, 120),
    ];
    assert_eq!(
        select_virtual_display_target_mode(&modes, 1920, 1080, 120.0),
        Some(VirtualDisplayModeChoice::HiDpi2x {
            index: 4,
            refresh_hz: 120
        })
    );
    assert_eq!(
        select_virtual_display_target_mode(&modes, 1920, 1080, 60.0),
        Some(VirtualDisplayModeChoice::HiDpi2x {
            index: 3,
            refresh_hz: 60
        })
    );

    // 2. 极端系统未生成 2× 模式，只剩 3840x2160@1x 与 1920x1080@1x -> 回退 1920x1080@1x，绝不停在 3840x2160@1x
    let no_hidpi_modes = vec![(3840, 2160, 3840, 2160, 60), (1920, 1080, 1920, 1080, 60)];
    assert_eq!(
        select_virtual_display_target_mode(&no_hidpi_modes, 1920, 1080, 60.0),
        Some(VirtualDisplayModeChoice::Logical1xFallback {
            index: 1,
            refresh_hz: 60
        })
    );

    // 3. 无匹配目标逻辑尺寸时返回 None
    let unrelated = vec![(3840, 2160, 3840, 2160, 60)];
    assert_eq!(
        select_virtual_display_target_mode(&unrelated, 1920, 1080, 60.0),
        None
    );
}

#[cfg(target_os = "macos")]
#[test]
fn select_display_scale_for_window_tracks_1x_primary_to_2x_virtual_migration() {
    // 主物理屏 LC34G55T (3440x1440 @ 1x) + 虚拟屏 (1920x1080 @ 2x) 位于右侧 (3440, 0)
    let displays = [
        (0.0, 0.0, 3440.0, 1440.0, 1.0f32),
        (3440.0, 0.0, 1920.0, 1080.0, 2.0f32),
    ];
    // 窗口位于主屏
    assert_eq!(
        ffi::select_display_scale_for_window(&displays, 1523.0, 310.0, 1024.0, 768.0),
        Some(1.0)
    );
    // 窗口迁入虚拟屏
    assert_eq!(
        ffi::select_display_scale_for_window(&displays, 3500.0, 80.0, 1024.0, 768.0),
        Some(2.0)
    );
    // 跨屏骑缝但中心位于虚拟屏右侧 -> 优先中心点所在 2× 屏
    assert_eq!(
        ffi::select_display_scale_for_window(&displays, 3100.0, 100.0, 1000.0, 600.0),
        Some(2.0)
    );
    // 中心越过右侧边界但仍与虚拟屏有交集 -> 按最大交集命中 2× 屏
    assert_eq!(
        ffi::select_display_scale_for_window(&displays, 5100.0, 100.0, 1000.0, 600.0),
        Some(2.0)
    );
}

#[cfg(target_os = "macos")]
#[test]
fn shareable_content_cache_invalidate_clears_fresh_entry_and_blocks_stale_writeback() {
    let mut cache = window_stream::ShareableContentCache::new(Duration::from_millis(400));
    let t0 = Instant::now();
    let epoch0 = cache.epoch();
    assert!(cache.insert_if_epoch(epoch0, 42u32, t0));
    assert_eq!(
        cache.get_if_fresh(t0 + Duration::from_millis(100)),
        Some(42)
    );

    // 模拟锁外 XPC 发起前记录 epoch_before，期间并发发生迁窗 invalidate()
    let inflight_epoch = cache.epoch();
    cache.invalidate();
    assert_ne!(cache.epoch(), inflight_epoch);
    assert_eq!(cache.get_if_fresh(t0 + Duration::from_millis(100)), None);

    // 旧在途 XPC 完成并尝试回写：因 epoch 失配必须被拒绝，绝不污染 400ms 缓存
    assert!(!cache.insert_if_epoch(inflight_epoch, 100u32, t0 + Duration::from_millis(120)));
    assert_eq!(cache.get_if_fresh(t0 + Duration::from_millis(130)), None);

    // 新一轮在 invalidate 之后发起的 XPC 携带新 epoch 正常写入
    let fresh_epoch = cache.epoch();
    assert!(cache.insert_if_epoch(fresh_epoch, 200u32, t0 + Duration::from_millis(140)));
    assert_eq!(
        cache.get_if_fresh(t0 + Duration::from_millis(200)),
        Some(200)
    );
}

#[cfg(target_os = "macos")]
#[test]
fn cross_display_scale_edge_detection_avoids_storms_and_prioritizes_rebuild_over_resize() {
    use shadow_crop::{
        evaluate_window_geometry_action, should_query_display_scale, WindowGeometryAction,
        DISPLAY_SCALE_POLL_FALLBACK_INTERVAL,
    };

    // 1. 建流种子化 observed = Some(1.0) 后，在 <1.5s 内首次移动 >2pt 到 2× 虚拟屏必须立即触发查询与 Rebuild
    assert!(!should_query_display_scale(
        (100.0, 100.0),
        (101.0, 100.5),
        false,
        Duration::from_millis(100)
    ));
    assert!(should_query_display_scale(
        (100.0, 100.0),
        (3500.0, 80.0),
        false,
        Duration::from_millis(75)
    ));
    // 静止满 1500ms 兜底触发（捕获原地显示器设置切 1×↔2×）
    assert!(should_query_display_scale(
        (100.0, 100.0),
        (100.0, 100.0),
        false,
        DISPLAY_SCALE_POLL_FALLBACK_INTERVAL
    ));

    // 2. 同拍同时命中 scale_changed (1.0 -> 2.0) 与 size_changed：scale_changed 严格优先走 RebuildForScaleChange
    let mut observed = Some(1.0f32);
    let action = evaluate_window_geometry_action(1.0, Some(1.0), &mut observed, Some(2.0), true);
    assert_eq!(
        action,
        WindowGeometryAction::RebuildForScaleChange { next_scale: 2.0 }
    );
    assert_eq!(observed, Some(2.0));

    // 3. 边沿防风暴：若某旧应用在 2× 屏上仍报 filter_scale = 1.0，下一拍 observed 已为 Some(2.0)，绝不重复 Rebuild
    let steady = evaluate_window_geometry_action(1.0, Some(1.0), &mut observed, Some(2.0), false);
    assert_eq!(steady, WindowGeometryAction::None);

    // 4. 仅尺寸变化（无缩放边沿跳变）走原地 InPlaceResize 零拆流
    let resize_only =
        evaluate_window_geometry_action(2.0, Some(2.0), &mut observed, Some(2.0), true);
    assert_eq!(resize_only, WindowGeometryAction::InPlaceResize);

    // 5. 同屏系统原地切换 filter.pointPixelScale（2.0 -> 1.0）即使未查询 CG 也立即触发 Rebuild
    let filter_edge = evaluate_window_geometry_action(2.0, Some(1.0), &mut observed, None, false);
    assert_eq!(
        filter_edge,
        WindowGeometryAction::RebuildForScaleChange { next_scale: 1.0 }
    );
}

#[test]
fn scale_settle_state_recovers_1x_migration_race_and_caps_compat_apps_without_storm() {
    use super::shadow_crop::{ScaleSettleState, SCALE_SETTLE_RETRY_DELAYS_MS};

    let mut settle = ScaleSettleState::new();

    // 1) 刚迁入 2× 虚拟屏时 SCContentFilter 仍报 1.0，但 CG 显示器已报 2.0：武装第 1 次 220ms 延迟对齐。
    settle.on_established(1.0, 2.0);
    assert!(!settle.is_due(Duration::from_millis(SCALE_SETTLE_RETRY_DELAYS_MS[0] - 1)));
    assert_eq!(
        settle.poll_due(Duration::from_millis(100), 1.0, Some(2.0)),
        None
    );
    assert!(settle.is_due(Duration::from_millis(SCALE_SETTLE_RETRY_DELAYS_MS[0])));
    assert_eq!(
        settle.poll_due(
            Duration::from_millis(SCALE_SETTLE_RETRY_DELAYS_MS[0]),
            1.0,
            Some(2.0)
        ),
        Some(2.0),
        "第 1 次到期必须触发重建"
    );
    // 消耗后立刻撤防，等待 rebuild 后的下一次 on_established。
    assert_eq!(
        settle.poll_due(Duration::from_millis(999), 1.0, Some(2.0)),
        None
    );

    // 2) 若第 1 次重建仍未追上（1× 兼容应用），武装第 2 次 650ms；第 2 次重建仍为 1.0 后永久静默（零风暴）。
    settle.on_established(1.0, 2.0);
    assert!(!settle.is_due(Duration::from_millis(SCALE_SETTLE_RETRY_DELAYS_MS[1] - 1)));
    assert_eq!(
        settle.poll_due(
            Duration::from_millis(SCALE_SETTLE_RETRY_DELAYS_MS[1]),
            1.0,
            Some(2.0)
        ),
        Some(2.0),
        "第 2 次到期允许最后一次对齐尝试"
    );
    settle.on_established(1.0, 2.0);
    assert!(
        !settle.is_due(Duration::from_secs(60)),
        "超过 2 次上限后对 1× 兼容应用必须永久静默，绝不产生重建风暴"
    );
    assert_eq!(
        settle.poll_due(Duration::from_secs(60), 1.0, Some(2.0)),
        None
    );

    // 3) 窗口回到 1× 屏并稳定后复位配额；再次迁回 2× 屏时重新获得完整对齐配额。
    settle.on_established(1.0, 1.0);
    settle.on_established(1.0, 2.0);
    assert!(settle.is_due(Duration::from_millis(SCALE_SETTLE_RETRY_DELAYS_MS[0])));

    // 4) 若在等待到期前窗口已搬回 1× 屏（current_display_scale=1.0），到期时主动清零状态且不触发无谓重建；
    //    随后再次迁回 2× 屏应获得完整的 2 次对齐配额（不携带旧配额）。
    assert_eq!(
        settle.poll_due(
            Duration::from_millis(SCALE_SETTLE_RETRY_DELAYS_MS[0]),
            1.0,
            Some(2.0),
        ),
        Some(2.0)
    );
    settle.on_established(1.0, 2.0);
    assert_eq!(
        settle.poll_due(
            Duration::from_millis(SCALE_SETTLE_RETRY_DELAYS_MS[1]),
            1.0,
            Some(1.0),
        ),
        None
    );
    assert!(!settle.is_due(Duration::from_secs(10)));
    settle.on_established(1.0, 2.0);
    assert!(
        settle.is_due(Duration::from_millis(SCALE_SETTLE_RETRY_DELAYS_MS[0])),
        "收敛撤防后再次进入 2× 屏应从第 1 档 220ms 重新计时"
    );

    // 5) 重建后成功追平 2.0×，立即清零状态。
    settle.on_established(2.0, 2.0);
    assert!(!settle.is_due(Duration::from_secs(10)));
}

#[cfg(target_os = "macos")]
#[test]
#[ignore = "requires macOS WindowServer（真机验证 CGVirtualDisplay 2x HiDPI 3840x2160 backing）"]
fn real_virtual_display_hidpi_activates_2x_backing_resolution() {
    let info = crate::create_virtual_display(1920, 1080, true)
        .expect("create_virtual_display(1920, 1080, true) 应成功");
    let backing = crate::display_backing_resolution(info.id);
    let scale = ffi::display_backing_scale_for_rect(
        info.origin_x,
        info.origin_y,
        f64::from(info.width),
        f64::from(info.height),
    );
    let destroyed = crate::destroy_virtual_display(info.id);
    assert!(destroyed, "虚拟屏销毁必须成功");
    assert_eq!(
        (info.width, info.height),
        (1920, 1080),
        "逻辑边界必须为 1920x1080"
    );
    assert_eq!(
        backing,
        Some(Resolution::new(3840, 2160)),
        "HiDPI 虚拟屏物理像素必须为 3840x2160（2x Retina）"
    );
    assert!(
        scale.is_some_and(|s| (s - 2.0).abs() < 0.05),
        "HiDPI 虚拟屏实测 backing scale 必须为 2.0，实际 {scale:?}"
    );
}

#[cfg(target_os = "macos")]
#[test]
fn window_sck_timestamps_survive_36min_static_wake_and_u32_wrap() {
    let now = Instant::now();
    let cfg = WindowCaptureConfig {
        target_fps: 60,
        is_floating_popover: false,
        window_layer: 0,
        clock_origin_us: Some(1_000_000),
        ..WindowCaptureConfig::default()
    };
    let mut backend = WindowSckBackend {
        window_id: 99,
        cfg,
        live: None,
        kind: shadow_crop::classify_window_capture_kind(false, 0),
        point_pixel_scale: 1.0,
        last_window_origin: (0.0, 0.0),
        last_observed_display_scale: None,
        scale_settle: ScaleSettleState::new(),
        last_display_scale_check: now,
        logical_size: (128.0, 128.0),
        window_layer: 0,
        capture_resolution: Resolution::new(128, 128),
        output_resolution: Resolution::new(128, 128),
        pixel_crop: None,
        gpu_crop_active: false,
        bgra_crop_pool: None,
        pending_cropped_first_frame: None,
        alpha_trim_done: true,
        reported_content_inset: false,
        is_focused: false,
        applied_thread_qos: None,
        minimized: false,
        origin_pts_us: None,
        last_emitted_rel_us: 0,
        seq: CaptureSeq(0),
        stream_started_at: now,
        last_frame_received_at: now,
        screenshot_fallback: ScreenshotFallbackState::new(),
        idle_refine: IdleRefineState::new(false),
        last_delivered_buffer: None,
        last_geometry_poll: now,
        invalidation: None,
        invalidation_msg: String::new(),
        diag_counters: Arc::new(rc_capture::CaptureDiagCounters::default()),
    };

    let mk_buf = || alloc_test_bgra_pixel_buffer(128, 128, |_, _| [0x22, 0x33, 0x44, 0xFF]);

    // 1) 会话已运行 >71.58 分钟（rel = 2^32 + 5_000）后首次出帧（seq == 0）：按模 2^32 输出 5_000
    let f0 = backend
        .finalize_delivered_frame(mk_buf(), 1_000_000 + (1u64 << 32) + 5_000)
        .expect("first frame ok")
        .expect("first frame emitted");
    assert_eq!(f0.timestamp, Timestamp(5_000));

    // 2) 单窗静止/最小化 36 分钟（> 35.79m 半圆）后唤醒出帧：64 位单调判定绝不触发自锁
    let wake_rel = (1u64 << 32) + 5_000 + 2_160_000_000;
    let f1 = backend
        .finalize_delivered_frame(mk_buf(), 1_000_000 + wake_rel)
        .expect("wake frame ok")
        .expect("wake frame emitted");
    assert_eq!(f1.timestamp, Timestamp(wake_rel as u32));

    // 3) 跨第二次 u32::MAX → 0 回绕连续推进
    let pre_wrap_rel = (2u64 << 32) - 10_000;
    let f2 = backend
        .finalize_delivered_frame(mk_buf(), 1_000_000 + pre_wrap_rel)
        .expect("pre-wrap ok")
        .expect("pre-wrap emitted");
    assert_eq!(f2.timestamp, Timestamp(u32::MAX - 9_999));

    let post_wrap_rel = (2u64 << 32) + 6_667;
    let f3 = backend
        .finalize_delivered_frame(mk_buf(), 1_000_000 + post_wrap_rel)
        .expect("post-wrap ok")
        .expect("post-wrap emitted");
    assert_eq!(f3.timestamp, Timestamp(6_667));

    // 4) 乱序/重复 PTS 严格 +1µs 单调推进
    let f4 = backend
        .finalize_delivered_frame(mk_buf(), 1_000_000 + post_wrap_rel)
        .expect("dup pts ok")
        .expect("dup pts emitted");
    assert_eq!(f4.timestamp, Timestamp(6_668));
}
