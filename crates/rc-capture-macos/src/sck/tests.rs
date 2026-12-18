use super::*;
use std::time::Instant;

#[test]
fn retina_downsample_computes_correct_target() {
    // M9：Retina 2x → 逻辑分辨率（不把 2x 喂给编码器）。
    assert_eq!(
        downsample_target(Resolution::new(3840, 2160), 2.0),
        Resolution::new(1920, 1080)
    );
    assert_eq!(
        downsample_target(Resolution::new(3024, 1964), 2.0),
        Resolution::new(1512, 982)
    );
    assert_eq!(
        downsample_target(Resolution::new(3360, 2100), 2.0),
        Resolution::new(1680, 1050)
    );
    assert_eq!(
        downsample_target(Resolution::new(2560, 1600), 2.0),
        Resolution::new(1280, 800)
    );
    // 非 Retina：原样保留。
    assert_eq!(
        downsample_target(Resolution::new(1920, 1080), 1.0),
        Resolution::new(1920, 1080)
    );
    assert_eq!(
        downsample_target(Resolution::new(1440, 900), 1.0),
        Resolution::new(1440, 900)
    );
    // 逻辑尺寸出现奇数时向下取偶（YUV 4:2:0 的前置条件）。
    assert_eq!(
        downsample_target(Resolution::new(3026, 1964), 2.0),
        Resolution::new(1512, 982)
    );
    assert_eq!(
        downsample_target(Resolution::new(1515, 983), 1.0),
        Resolution::new(1514, 982)
    );
    // 病态 scale：按 1.0 处理，绝不出 0 尺寸。
    for bad in [0.0, f32::NAN, f32::INFINITY] {
        assert_eq!(
            downsample_target(Resolution::new(1920, 1080), bad),
            Resolution::new(1920, 1080),
            "scale = {bad} 时应按 1.0 处理"
        );
    }
}

#[test]
fn frame_timestamp_monotonic() {
    // C2：时间戳 = 内容变化时刻（PTS 相对首帧），必须单调递增。
    // 60fps 的典型 PTS 序列（微秒，timescale=600 的等价换算）。
    let pts_series = [0u64, 16_667, 33_334, 50_001, 66_668, 83_335];
    let mut origin: Option<u64> = None;
    let mut stamps = Vec::new();
    for &pts in &pts_series {
        let o = *origin.get_or_insert(pts);
        stamps.push(pts_to_timestamp(pts, o));
    }
    // 首帧即原点：时间戳为 0。
    assert_eq!(stamps[0], Timestamp(0));
    // 严格递增。
    for pair in stamps.windows(2) {
        assert!(
            pair[1] > pair[0],
            "时间戳必须严格递增：{} -> {}",
            pair[0].0,
            pair[1].0
        );
    }
    // 换算正确性：16.667ms 的帧间隔 ≈ 16667us。
    assert_eq!(stamps[1], Timestamp(16_667));
    // 模 2^32 连续回绕：4e9us 仍在首圈内如实保留；超过 u32::MAX（约 71.58 分钟）按模 2^32 回绕而非饱和卡死。
    assert_eq!(
        pts_to_timestamp(5_000_000_000, 1_000_000_000),
        Timestamp(4_000_000_000)
    );
    assert_eq!(
        pts_to_timestamp(6_000_000_000, 1_000_000_000),
        Timestamp(5_000_000_000u64 as u32)
    );
    assert_eq!(
        pts_to_timestamp((1u64 << 32) + 12_345, 0),
        Timestamp(12_345)
    );
}

#[test]
fn configured_resolution_validation_and_even_rounding() {
    // 默认配置 resolution 为 None，回退到 M9 逻辑分辨率下采样。
    let default_cfg = SckConfig::default();
    assert_eq!(default_cfg.resolution, None);
    assert!(validate_config(&default_cfg).is_ok());
    assert_eq!(
        resolve_target_resolution(default_cfg.resolution, Resolution::new(3024, 1964), 2.0),
        Resolution::new(1512, 982)
    );

    // 显式指定 resolution：合法配置通过校验，并向下取偶以匹配 YUV 4:2:0。
    let cfg_1080p = SckConfig {
        resolution: Some(Resolution::new(1920, 1080)),
        ..SckConfig::default()
    };
    assert!(validate_config(&cfg_1080p).is_ok());
    assert_eq!(
        resolve_target_resolution(cfg_1080p.resolution, Resolution::new(3024, 1964), 2.0),
        Resolution::new(1920, 1080)
    );

    let cfg_odd = SckConfig {
        resolution: Some(Resolution::new(1921, 1081)),
        ..SckConfig::default()
    };
    assert!(validate_config(&cfg_odd).is_ok());
    assert_eq!(
        resolve_target_resolution(cfg_odd.resolution, Resolution::new(3024, 1964), 2.0),
        Resolution::new(1920, 1080)
    );

    // 宽或高为 0 时 SckBackend::new 必须返回 Error::InvalidConfig（不触发 SCK 建流）。
    for invalid in [
        Resolution::new(0, 1080),
        Resolution::new(1920, 0),
        Resolution::new(0, 0),
    ] {
        let err = SckBackend::new(SckConfig {
            resolution: Some(invalid),
            ..SckConfig::default()
        })
        .err()
        .expect("零宽高分辨率应拒绝");
        assert!(
            matches!(err, Error::InvalidConfig(_)),
            "期望 InvalidConfig，实际: {err:?}"
        );
    }
}

// ── 真机测试（需要 macOS + 三项授权，CI / 沙箱跑不了）──

/// 真机验收（T12）：1080p 采集 ≥58fps。
///
/// 注意：SCK 只在内容变化时出帧 —— 运行本测试时屏幕上必须有动态内容
/// （播放视频 / 拖动窗口），屏幕静止时拿不到帧不是实现 bug。
#[test]
#[ignore = "requires macOS + permissions granted"]
fn sck_captures_at_60fps() {
    let mut backend = SckBackend::new(SckConfig::default()).expect("构建 SCK 后端");
    let mut count = 0u64;
    let mut last: Option<Timestamp> = None;
    let mut dts_us: Vec<u32> = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if let Some(frame) = backend
            .next_frame(Duration::from_millis(100))
            .expect("采集循环不应出错")
        {
            if let Some(prev) = last {
                assert!(frame.timestamp > prev, "时间戳必须单调递增（C2）");
                dts_us.push(frame.timestamp.0 - prev.0);
            }
            last = Some(frame.timestamp);
            count += 1;
        }
    }
    let sample_dts: Vec<u32> = dts_us.iter().copied().take(15).collect();
    let mut sorted = dts_us.clone();
    sorted.sort_unstable();
    let p50 = sorted.get(sorted.len() / 2).copied().unwrap_or(0);
    let min_dt = sorted.first().copied().unwrap_or(0);
    let max_dt = sorted.last().copied().unwrap_or(0);
    eprintln!(
        "sck_captures_at_60fps: count={count}, dt_us(min={min_dt}, p50={p50}, max={max_dt}), first15={sample_dts:?}"
    );
    assert!(
        count >= 116,
        "2 秒内应采集 ≥116 帧（≥58fps），实际 {count} 帧 \
         （若屏幕静止请先制造动态内容再跑）"
    );
}

/// M8：SCStream 停止后不可复用 —— rebuild 必须创建全新实例并恢复采集。
#[test]
#[ignore = "requires macOS + permissions granted"]
fn sck_stream_rebuilds_after_stop() {
    let mut backend = SckBackend::new(SckConfig::default()).expect("构建 SCK 后端");
    // 先收 1 秒帧（屏幕静止时收不到帧是正常的，不作为失败）。
    let _ = backend
        .next_frame(Duration::from_secs(1))
        .expect("首帧阶段不应出错");
    let seq_before = backend.seq;

    // rebuild = 丢弃旧流 + 建新流（M8 的可观测行为：成功、无失效残留）。
    backend.rebuild().expect("rebuild 必须成功");
    assert_eq!(backend.poll_invalidation(), None, "重建后失效状态应清零");

    // 重建后必须还能出帧；采集序号跨 rebuild 连续。
    if let Some(frame) = backend
        .next_frame(Duration::from_secs(3))
        .expect("重建后不应出错")
    {
        assert!(
            frame.seq.0 > seq_before.0,
            "重建后的帧序号必须继续前进（会话内唯一）"
        );
        // M9 真机核对：SCK 实际交付的是逻辑分辨率（不是 2x 物理分辨率）。
        let (w, h, _stride, format) = backend
            .last_buffer_info
            .expect("出帧后必须记录最近缓冲信息");
        assert_eq!(
            format,
            ffi::PIXEL_FORMAT_420V,
            "交付格式必须是 '420v'（M5）"
        );
        let info = backend.display_info();
        assert_eq!(
            (w, h),
            (info.resolution.width, info.resolution.height),
            "交付分辨率 {w}x{h} 应等于请求的逻辑分辨率（M9）"
        );
    }
    // 连续 rebuild（C5 幂等）：第二次同样成功。
    backend.rebuild().expect("连续 rebuild 必须成功（C5 幂等）");
}

#[cfg(feature = "bench-metrics")]
#[test]
fn capture_frame_timing_saturates_underflow_and_computes_deltas() {
    let timing = CaptureFrameTiming {
        pts_us: 10_000,
        callback_us: 12_500,
        pop_us: 12_850,
        mailbox_overwrites: 3,
    };
    assert_eq!(timing.pts_to_callback_us(), 2_500);
    assert_eq!(timing.mailbox_wait_us(), 350);

    let skewed = CaptureFrameTiming {
        pts_us: 20_000,
        callback_us: 19_000,
        pop_us: 18_500,
        mailbox_overwrites: 0,
    };
    assert_eq!(skewed.pts_to_callback_us(), 0);
    assert_eq!(skewed.mailbox_wait_us(), 0);
}

#[test]
fn dirty_ratio_to_rect_preserves_area_and_bounds() {
    let res = Resolution::new(2560, 1662);
    let r = dirty_ratio_to_rect(0.04, res).expect("4% dirty rect");
    let area_ratio =
        (f64::from(r.width) * f64::from(r.height)) / (f64::from(res.width) * f64::from(res.height));
    assert!((area_ratio - 0.04).abs() < 0.002, "got {area_ratio}");
    assert!(r.width <= res.width && r.height <= res.height);
    // 零变动返回显式零面积 Rect，与 None（未知/全屏）区分，防止误触发满载码率尖峰
    assert_eq!(dirty_ratio_to_rect(0.0, res), Some(Rect::new(0, 0, 0, 0)));
    assert_eq!(dirty_ratio_to_rect(-0.01, res), Some(Rect::new(0, 0, 0, 0)));
    assert_eq!(dirty_ratio_to_rect(0.995, res), None);
    assert_eq!(dirty_ratio_to_rect(1.0, res), None);
    assert_eq!(dirty_ratio_to_rect(f32::NAN, res), None);
    assert_eq!(dirty_ratio_to_rect(0.0, Resolution::new(0, 1080)), None);
}

fn make_test_backend(cfg: SckConfig) -> SckBackend {
    let display = fallback_display_summary_with(&cfg, None, None);
    SckBackend {
        config: cfg,
        live: None,
        display,
        origin_pts_us: None,
        seq: CaptureSeq(0),
        last_buffer_info: None,
        last_dirty_rects: Vec::new(),
        invalidation: None,
        invalidation_msg: String::new(),
        post_lock_grace_retries: 0,
        first_frame_checked: false,
        #[cfg(feature = "bench-metrics")]
        exclude_current_process: false,
        #[cfg(feature = "bench-metrics")]
        last_frame_timing: None,
        still_source: Arc::new(ffi::SckStillSnapshotSource::new()),
        diag_counters: Arc::new(rc_capture::CaptureDiagCounters::default()),
        sparse_pacer: Sparse120Pacer::default(),
    }
}

#[test]
fn classify_stop_reason_for_sleep_and_lock() {
    // 熄屏或锁屏时停止回调归类为可恢复 SessionLocked；亮屏且解锁时归类为 AccessLost。
    assert_eq!(
        classify_stop_reason(true, false),
        InvalidationReason::SessionLocked
    );
    assert_eq!(
        classify_stop_reason(false, true),
        InvalidationReason::SessionLocked
    );
    assert_eq!(
        classify_stop_reason(true, true),
        InvalidationReason::SessionLocked
    );
    assert_eq!(
        classify_stop_reason(false, false),
        InvalidationReason::AccessLost
    );
}

#[test]
fn rebuild_failure_post_unlock_grace_budget_and_fatal_invariants() {
    // 1. 刚从 SessionLocked 解锁且具备 TCC 权限：允许最多 MAX_POST_LOCK_GRACE_RETRIES 次可恢复重试，
    //    超限后升级为致命 Unknown，且始终满足 live.is_none() => invalidation.is_some()。
    let mut backend = make_test_backend(SckConfig::default());
    backend.enter_suspended_state("locked");

    for expected_retry in 1..=MAX_POST_LOCK_GRACE_RETRIES {
        let was_locked = matches!(
            backend.poll_invalidation(),
            Some(InvalidationReason::SessionLocked)
        );
        assert!(was_locked);
        backend.invalidation = None;
        let err = backend.handle_rebuild_failure(
            unknown_capture_error("WindowServer warming up"),
            was_locked,
            false,
            false,
            true,
        );
        assert!(
            !err.is_fatal(),
            "第 {expected_retry} 次解锁过渡期宽限重试应可恢复"
        );
        assert_eq!(backend.post_lock_grace_retries, expected_retry);
        assert_eq!(
            backend.poll_invalidation(),
            Some(InvalidationReason::SessionLocked)
        );
    }

    // 宽限耗尽后的下一次失败必须转为致命 Unknown，并保留 invalidation == Some(Unknown)。
    let was_locked = matches!(
        backend.poll_invalidation(),
        Some(InvalidationReason::SessionLocked)
    );
    backend.invalidation = None;
    let fatal = backend.handle_rebuild_failure(
        unknown_capture_error("persistent SCK failure"),
        was_locked,
        false,
        false,
        true,
    );
    assert!(fatal.is_fatal(), "宽限重试耗尽后必须升级为致命错误");
    assert_eq!(
        backend.poll_invalidation(),
        Some(InvalidationReason::Unknown),
        "致命失败后必须保留 invalidation == Some(Unknown) 不变量"
    );
    assert_eq!(backend.post_lock_grace_retries, 0);

    // 2. 宽限中途若再次锁屏/熄屏，应清零宽限计数并保持可恢复 SessionLocked。
    backend.enter_suspended_state("locked again");
    let _ = backend.handle_rebuild_failure(
        unknown_capture_error("transient"),
        true,
        false,
        false,
        true,
    );
    assert_eq!(backend.post_lock_grace_retries, 1);
    let asleep_err = backend.handle_rebuild_failure(
        unknown_capture_error("display went back to sleep"),
        true,
        true,
        false,
        true,
    );
    assert!(!asleep_err.is_fatal());
    assert_eq!(backend.post_lock_grace_retries, 0);
    assert_eq!(
        backend.poll_invalidation(),
        Some(InvalidationReason::SessionLocked)
    );

    // 3. TCC 屏幕录制权限丢失时，即使刚从 SessionLocked 恢复也立即致命，不消耗宽限预算。
    let mut no_perm = make_test_backend(SckConfig::default());
    no_perm.enter_suspended_state("locked");
    no_perm.invalidation = None;
    let denied = no_perm.handle_rebuild_failure(
        unknown_capture_error("permission denied"),
        true,
        false,
        false,
        false,
    );
    assert!(denied.is_fatal(), "缺少屏幕录制权限时必须立即返回致命错误");
    assert_eq!(
        no_perm.poll_invalidation(),
        Some(InvalidationReason::Unknown)
    );
    assert_eq!(no_perm.post_lock_grace_retries, 0);

    // 4. 非 SessionLocked 路径（如 AccessLost 或正常建流）下失败：立即致命且写入 Unknown。
    let mut non_locked = make_test_backend(SckConfig::default());
    let err = non_locked.handle_rebuild_failure(
        unknown_capture_error("fatal error"),
        false,
        false,
        false,
        true,
    );
    assert!(err.is_fatal());
    assert_eq!(
        non_locked.poll_invalidation(),
        Some(InvalidationReason::Unknown)
    );
}

#[test]
fn fallback_display_summary_produces_valid_even_resolution() {
    // 1. 显式配置分辨率优先（奇数向下取偶）。
    let cfg = SckConfig {
        display: 2,
        resolution: Some(Resolution::new(1921, 1081)),
        ..SckConfig::default()
    };
    let summary = fallback_display_summary_with(
        &cfg,
        Some(Resolution::new(1512, 982)),
        Some(Resolution::new(3840, 2160)),
    );
    assert_eq!(summary.id, DisplayId(2));
    assert_eq!(summary.resolution, Resolution::new(1920, 1080));
    assert!((summary.scale - 2.0).abs() < 0.01);

    // 2. 未配置分辨率时回退到逻辑分辨率，并结合物理分辨率推算 scale。
    let summary = fallback_display_summary_with(
        &SckConfig::default(),
        Some(Resolution::new(1512, 982)),
        Some(Resolution::new(3024, 1964)),
    );
    assert_eq!(summary.resolution, Resolution::new(1512, 982));
    assert!((summary.scale - 2.0).abs() < 0.01);

    // 3. 退化配置（1x1）与空查询回退到 1920x1080 @ 1.0x，绝不返回 0 尺寸。
    let degenerate = SckConfig {
        resolution: Some(Resolution::new(1, 1)),
        ..SckConfig::default()
    };
    let summary = fallback_display_summary_with(&degenerate, None, None);
    assert_eq!(summary.resolution, Resolution::new(1920, 1080));
    assert!((summary.scale - 1.0).abs() < f32::EPSILON);
}

#[test]
fn suspended_sck_backend_exposes_valid_display_info_and_recoverable_invalidation() {
    let cfg = SckConfig {
        display: 0,
        resolution: Some(Resolution::new(1600, 900)),
        fps: 60,
        ..SckConfig::default()
    };
    let display = fallback_display_summary_with(&cfg, None, None);
    let mut backend = SckBackend {
        config: cfg,
        live: None,
        display,
        origin_pts_us: None,
        seq: CaptureSeq(0),
        last_buffer_info: None,
        last_dirty_rects: Vec::new(),
        invalidation: None,
        invalidation_msg: String::new(),
        post_lock_grace_retries: 0,
        first_frame_checked: false,
        #[cfg(feature = "bench-metrics")]
        exclude_current_process: false,
        #[cfg(feature = "bench-metrics")]
        last_frame_timing: None,
        still_source: Arc::new(ffi::SckStillSnapshotSource::new()),
        diag_counters: Arc::new(rc_capture::CaptureDiagCounters::default()),
        sparse_pacer: Sparse120Pacer::default(),
    };
    backend.enter_suspended_state("display asleep at cold start");

    // display_info() 返回有效非零偶分辨率，供 HostPipeline / VideoToolbox 初始化。
    let info = backend.display_info();
    assert_eq!(info.id, DisplayId(0));
    assert_eq!(info.resolution, Resolution::new(1600, 900));
    assert!(info.scale >= 1.0);

    // poll_invalidation() 持续上报 SessionLocked。
    assert_eq!(
        backend.poll_invalidation(),
        Some(InvalidationReason::SessionLocked)
    );
    assert_eq!(
        backend.poll_invalidation(),
        Some(InvalidationReason::SessionLocked)
    );

    // next_frame() 返回可恢复的 Error::Capture（非致命，避免触发退化或断开）。
    let err = backend
        .next_frame(Duration::from_millis(10))
        .expect_err("挂起态 next_frame 应返回可恢复错误以驱动上层重建");
    assert!(!err.is_fatal());
    assert!(matches!(
        err,
        Error::Capture {
            recoverable: true,
            ..
        }
    ));
}

#[test]
fn sck_backend_last_dirty_rects_exposes_real_coords_and_clears_on_invalidation() {
    let mut backend = make_test_backend(SckConfig {
        resolution: Some(Resolution::new(1512, 982)),
        ..SckConfig::default()
    });
    // 初始状态为空切片（保守按全帧失效处理）。
    let backend_ref: &dyn CaptureBackend = &backend;
    assert!(backend_ref.last_dirty_rects().is_empty());

    // 写入真实非 (0,0) 脏区坐标，通过 CaptureBackend trait 原样返回。
    let expected = vec![Rect::new(420, 310, 180, 96), Rect::new(1100, 700, 220, 140)];
    backend.last_dirty_rects = expected.clone();
    let backend_ref: &dyn CaptureBackend = &backend;
    assert_eq!(backend_ref.last_dirty_rects(), expected.as_slice());

    // 锁屏挂起与失效均应清空 last_dirty_rects，防止残留旧帧脏区污染重建后的首帧。
    backend.enter_suspended_state("locked");
    assert!(backend.last_dirty_rects().is_empty());

    backend.last_dirty_rects = expected;
    let _ = backend.invalidate(InvalidationReason::AccessLost, "revoked");
    assert!(backend.last_dirty_rects().is_empty());
}

#[test]
fn fallback_display_summary_prefers_explicit_display_id() {
    let cfg = SckConfig {
        display: 0,
        display_id: Some(777),
        resolution: Some(Resolution::new(1920, 1080)),
        ..SckConfig::default()
    };
    let summary = fallback_display_summary_with(&cfg, None, None);
    assert_eq!(summary.id, DisplayId(777));
}

#[test]
fn pick_display_errors_when_explicit_display_id_is_missing() {
    assert!(pick_display(&[], 0, None).is_none());
    assert!(pick_display(&[], 0, Some(42)).is_none());

    let ids = [100u32, 200u32, 300u32];
    // 未指定 display_id 且 index=0：选主屏 200
    assert_eq!(pick_display_index(&ids, 0, None, 200), Some(1));
    // 指定存在的 display_id=300（即使 index=0）：精确选中 300
    assert_eq!(pick_display_index(&ids, 0, Some(300), 200), Some(2));
    // 指定不存在的 display_id=999：必须返回 None，绝不静默回退主屏 200
    assert_eq!(pick_display_index(&ids, 0, Some(999), 200), None);
}

#[test]
fn sck_backend_still_snapshot_source_returns_none_before_first_frame() {
    let backend = make_test_backend(SckConfig::default());
    let src = backend
        .still_snapshot_source()
        .expect("SckBackend must expose StillSnapshotSource");
    assert!(
        src.snapshot_still_frame().is_none(),
        "首帧到来前 snapshot_still_frame 必须返回 None"
    );
}

#[test]
fn sparse_120_pacer_throttles_sustained_sparse_and_bypasses_instantly() {
    let mut pacer = Sparse120Pacer::default();
    let frame_dt = 8_333u64;

    // 1) target_fps < 90（60fps）绝不节流
    for i in 0..40u64 {
        assert!(pacer.should_emit(60, Some(0.005), i * 16_667, i * 16_667, 0));
    }

    // 2) target_fps = 120 且持续 <1.5% 极小脏区、无输入：进入稳定稀疏期（>=90 帧且 >=1.5s，即第 181 帧起）后
    //    节流至平滑 60fps（每 2 拍放行 1 帧，间隔 >= 14_500µs）
    let mut t = 1_000_000u64;
    let mut emitted_after_engage = 0u32;
    for i in 0..241u64 {
        t += frame_dt;
        let emit = pacer.should_emit(120, Some(0.005), t, t, 0);
        if i <= 180 {
            assert!(emit, "尚未满足 90 帧且 1.5s 持续窗口前不得提前节流 (i={i})");
        } else if emit {
            emitted_after_engage += 1;
        }
    }
    // 60 帧 @120Hz (500ms) 在 60fps 下应精确放行 30 帧
    assert_eq!(emitted_after_engage, 30);

    // 3) 出现 >=1.5% 脏区（例如小窗口滚动/终端日志输出）：0ms 瞬时旁路放行（即便距上次放行仅 8.33ms）
    t += frame_dt;
    assert!(pacer.should_emit(120, Some(0.02), t, t, 0));

    // 4) 重新进入稀疏节流态后，远端输入活动立刻 0ms 旁路（2.0s 窗口内保持满帧）
    for _ in 0..200 {
        t += frame_dt;
        let _ = pacer.should_emit(120, Some(0.005), t, t, 0);
    }
    t += frame_dt;
    assert!(
        pacer.should_emit(120, Some(0.005), t, t, t - 1_500_000),
        "2.0s 内有近期输入活动时必须立即旁路放行"
    );
    t += frame_dt;
    assert!(
        pacer.should_emit(120, None, t, t, 0),
        "dirty == None（未知/全屏）必须立即旁路放行"
    );

    // 5) 非单调 PTS 回退/重置时不误丢帧，恢复后继续正常节流
    assert!(
        pacer.should_emit(120, Some(0.005), 1_000, 1_000, 0),
        "PTS 回退时绝不因 saturating_sub==0 误丢帧"
    );
}
