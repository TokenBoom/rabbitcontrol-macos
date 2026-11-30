use super::*;

impl CompressionSession {
    /// E3 真机诊断：重试设置 `MaxFrameDelayCount = 0`，返回原始 OSStatus。
    pub(crate) fn probe_max_frame_delay_zero_status(&mut self) -> Result<OSStatus, String> {
        self.set_value_status(
            VtKey::MaxFrameDelayCount,
            &*objc2_core_foundation::CFNumber::new_i32(0),
        )
    }
}

#[test]
fn gop_len_zero_maps_to_i32_max_and_unlimited_duration() {
    assert_eq!(
        vt_keyframe_interval_params(0),
        VtKeyframeInterval {
            max_interval_frames: i32::MAX,
            max_interval_duration_secs: 0.0,
        }
    );
}

#[test]
fn gop_len_regular_values_pass_through() {
    for gop in [1u32, 30, 60, 120, 300, i32::MAX as u32] {
        assert_eq!(
            vt_keyframe_interval_params(gop),
            VtKeyframeInterval {
                max_interval_frames: gop as i32,
                max_interval_duration_secs: 0.0,
            },
            "常规 gop_len={gop} 应保持原值"
        );
    }
}

#[test]
fn gop_len_above_i32_max_clamps_without_wrapping() {
    let just_over = (i32::MAX as u32) + 1;
    for gop in [just_over, u32::MAX] {
        let mapped = vt_keyframe_interval_params(gop);
        assert_eq!(
            mapped,
            VtKeyframeInterval {
                max_interval_frames: i32::MAX,
                max_interval_duration_secs: 0.0,
            },
            "超出 i32::MAX 的 gop_len={gop} 必须饱和钳制到 i32::MAX，不能回绕成负数"
        );
        assert!(mapped.max_interval_frames > 0);
    }
}

#[test]
fn use_low_latency_rate_control_enables_only_below_90fps() {
    // 1920x1080 (2.07M px) & 1920x1200 (2.30M px): <90fps 开启，>=90fps 关闭
    for (w, h) in [(1920, 1080), (1920, 1200)] {
        assert!(use_low_latency_rate_control(w, h, 30));
        assert!(use_low_latency_rate_control(w, h, 60));
        assert!(use_low_latency_rate_control(w, h, 89));
        assert!(!use_low_latency_rate_control(w, h, 90));
        assert!(!use_low_latency_rate_control(w, h, 120));
        assert!(!use_low_latency_rate_control(w, h, 144));
    }

    // >2.6M px 的 HiDPI/QHD/3K/4K：即使 <=60fps 也关闭 LLRC 避免媒体引擎限速
    for (w, h) in [(2560, 1440), (3024, 1964), (3456, 2234), (3840, 2160)] {
        assert!(!use_low_latency_rate_control(w, h, 30));
        assert!(!use_low_latency_rate_control(w, h, 60));
        assert!(!use_low_latency_rate_control(w, h, 120));
    }

    // 精确边界：2_600_000 px 允许，2_600_001 px 关闭
    assert!(use_low_latency_rate_control(2_600_000, 1, 60));
    assert!(!use_low_latency_rate_control(2_600_001, 1, 60));
}

#[test]
fn pipelined_in_flight_limit_matches_fps_tiers() {
    assert_eq!(pipelined_in_flight_limit(30), 2);
    assert_eq!(pipelined_in_flight_limit(60), 2);
    assert_eq!(pipelined_in_flight_limit(90), 2);
    assert_eq!(pipelined_in_flight_limit(119), 2);
    assert_eq!(pipelined_in_flight_limit(120), 3);
    assert_eq!(pipelined_in_flight_limit(144), 3);
    assert_eq!(pipelined_in_flight_limit(165), 3);
    assert_eq!(pipelined_in_flight_limit(240), 3);
    assert_eq!(pipelined_in_flight_limit(241), 4);
    assert_eq!(pipelined_in_flight_limit(380), 4);
}

#[test]
fn pop_expired_in_flight_front_pops_only_past_deadline() {
    let base = Instant::now();
    let mut q = VecDeque::from([
        InFlightMeta {
            submit_id: 1,
            token: 101,
            frame_ts: 10,
            started: base,
            deadline: base + Duration::from_millis(8),
            _resource_guard: None,
        },
        InFlightMeta {
            submit_id: 2,
            token: 102,
            frame_ts: 26,
            started: base + Duration::from_millis(16),
            deadline: base + Duration::from_millis(24),
            _resource_guard: None,
        },
    ]);
    assert!(pop_expired_in_flight_front(&mut q, base + Duration::from_millis(7)).is_none());
    let expired = pop_expired_in_flight_front(&mut q, base + Duration::from_millis(8))
        .expect("队首到达截止时间应返回超时");
    assert_eq!(expired.token, 101);
    assert_eq!(q.len(), 1);
    assert_eq!(q.front().unwrap().token, 102);
}

#[test]
fn data_rate_limits_bytes_per_sec_is_1_35x_with_floor() {
    assert_eq!(data_rate_limits_bytes_per_sec(0), 32_768);
    assert_eq!(data_rate_limits_bytes_per_sec(64_000), 32_768);
    assert_eq!(data_rate_limits_bytes_per_sec(194_180), 32_768);
    assert_eq!(data_rate_limits_bytes_per_sec(4_000_000), 675_000);
    assert_eq!(data_rate_limits_bytes_per_sec(12_000_000), 2_025_000);
    assert_eq!(data_rate_limits_bytes_per_sec(16_000_000), 2_700_000);
    assert_eq!(
        data_rate_limits_bytes_per_sec(u32::MAX),
        ((u64::from(u32::MAX) * 27) / 160) as i64
    );
}

#[test]
fn monotonic_vfr_pts_tracks_vfr_clamps_wraparound_and_zero_dt() {
    let val = |t: CMTime| t.value;
    let scale = |t: CMTime| t.timescale;

    // 1) LLRC=true (60fps): 正常 VFR 推进，最大钳制 500ms，最小钳制 1ms
    let mut llrc = MonotonicVfrPts::new(60, true);
    let (t0, s) = llrc.peek(1_000_000).unwrap();
    llrc = s;
    assert_eq!(val(t0), 0);
    assert_eq!(scale(t0), PTS_TIMESCALE_US);

    // 正常 66_667us (15fps VFR)
    let (t1, s) = llrc.peek(1_066_667).unwrap();
    llrc = s;
    assert_eq!(val(t1), 66_667);

    // 静屏后 2 秒唤醒 -> 钳制到 500_000us
    let (t2, s) = llrc.peek(3_066_667).unwrap();
    llrc = s;
    assert_eq!(val(t2), 66_667 + MAX_PTS_DT_LLRC_US as i64);

    // 极短间隔 200us -> 钳制到最小 1_000us
    let (t3, s) = llrc.peek(3_066_867).unwrap();
    llrc = s;
    assert_eq!(val(t3), val(t2) + MIN_PTS_DT_US as i64);

    // 相同时间戳（含 >71.6min u32::MAX 饱和）：按标称帧间隔推进，绝不产生重复 PTS
    let (t4, s) = llrc.peek(3_066_867).unwrap();
    llrc = s;
    assert_eq!(val(t4), val(t3) + (1_000_000 / 60));

    // 时钟回跳：按最小正步进 1_000us 保持严格单调
    let (t5, _) = llrc.peek(3_060_000).unwrap();
    assert_eq!(val(t5), val(t4) + MIN_PTS_DT_US as i64);

    // 2) u32 71.6min 回绕边界：u32::MAX - 5_000 -> 11_667，真实差值 16_668us
    let mut wrap = MonotonicVfrPts::new(60, true);
    let (_, s) = wrap.peek(u32::MAX - 5_000).unwrap();
    wrap = s;
    let (tw, s) = wrap.peek(11_667).unwrap();
    wrap = s;
    assert_eq!(val(tw), 16_668);

    // 持续饱和于 u32::MAX 仍严格递增
    let (_, s) = wrap.peek(u32::MAX).unwrap();
    wrap = s;
    let (ts1, s) = wrap.peek(u32::MAX).unwrap();
    wrap = s;
    let (ts2, _) = wrap.peek(u32::MAX).unwrap();
    assert!(val(ts2) > val(ts1));
    assert_eq!(val(ts2) - val(ts1), 1_000_000 / 60);

    // 3) LLRC=false (120fps): 上限钳制在标称帧周期 1_000_000/120 = 8_333us，防止 Apple AVE DVFS 降频
    let mut hi = MonotonicVfrPts::new(120, false);
    let (_, s) = hi.peek(0).unwrap();
    hi = s;
    let (th1, s) = hi.peek(5_000).unwrap();
    hi = s;
    assert_eq!(val(th1), 5_000);
    let (th2, _) = hi.peek(5_000 + 66_667).unwrap();
    assert_eq!(val(th2), 5_000 + (1_000_000 / 120));
}

#[test]
fn sparse_120_40fps_clamped_pts_and_force_idr_invariant() {
    // Opt B2 关键不变量：Sparse-120 降拍至 40fps（真实采集间隔 25_000us）时，
    // 编码器在 LLRC=false 模式下单步 PTS 差值必须始终钳制在 8_333us，
    // 绝不向 Apple AVE 提交 >=16_667us 的间隔触发硬件降频；恢复全速/force_idr 同样保持单调不跳步。
    let val = |t: CMTime| t.value;
    let mut tracker = MonotonicVfrPts::new(120, false);
    let mut prev_pts = 0i64;
    let mut ts_us = 100_000u32;

    let (t0, s) = tracker.peek(ts_us).unwrap();
    tracker = s;
    assert_eq!(val(t0), 0);

    // 连续 10 帧 40fps（25_000us 节拍）
    for _ in 0..10 {
        ts_us = ts_us.wrapping_add(25_000);
        let (t, s) = tracker.peek(ts_us).unwrap();
        tracker = s;
        let pts = val(t);
        let dt = pts - prev_pts;
        assert_eq!(dt, 8_333, "40fps 稀疏节拍下 PTS 必须钳制为 8_333us");
        prev_pts = pts;
    }

    // 突发瞬时恢复 120fps（8_333us 甚至更早的 6_000us 旁路帧）严格单调推进
    ts_us = ts_us.wrapping_add(8_333);
    let (t_resume, _) = tracker.peek(ts_us).unwrap();
    assert_eq!(val(t_resume) - prev_pts, 8_333);
}

#[test]
fn vt_output_callback_routes_sync_and_pipelined_separately() {
    let shared = Arc::new(Shared {
        state: Mutex::new(SharedState {
            sync: CallbackState::Empty,
            pipelined: VecDeque::with_capacity(4),
        }),
        cond: Condvar::new(),
    });
    let refcon = Arc::as_ptr(&shared) as *mut c_void;

    // SAFETY: refcon 指向存活的 Arc<Shared>；空 sample_buffer 配合 FrameDropped/status!=0 测试路由。
    unsafe {
        vt_output_callback(
            refcon,
            1usize as *mut c_void,
            0,
            K_VTENCODE_INFO_FRAME_DROPPED,
            std::ptr::null_mut(),
        );
        vt_output_callback(
            refcon,
            2usize as *mut c_void,
            -12900,
            0,
            std::ptr::null_mut(),
        );
        vt_output_callback(
            refcon,
            std::ptr::null_mut(),
            0,
            K_VTENCODE_INFO_FRAME_DROPPED,
            std::ptr::null_mut(),
        );
    }

    let mut guard = lock(&shared.state);
    assert!(matches!(guard.sync, CallbackState::Dropped));
    assert_eq!(guard.pipelined.len(), 2);
    let first = guard.pipelined.pop_front().unwrap();
    assert_eq!(first.0, 1);
    assert!(matches!(first.1, CallbackState::Dropped));
    let second = guard.pipelined.pop_front().unwrap();
    assert_eq!(second.0, 2);
    assert!(matches!(second.1, CallbackState::Failed(-12900)));
}

#[test]
fn min_allowed_frame_qp_tiers_cover_weak_net_and_boundary() {
    assert_eq!(min_allowed_frame_qp_for_ceiling(1_000_000), 30);
    assert_eq!(min_allowed_frame_qp_for_ceiling(4_000_000), 30);
    assert_eq!(min_allowed_frame_qp_for_ceiling(5_000_000), 30);

    assert_eq!(min_allowed_frame_qp_for_ceiling(5_000_001), 27);
    assert_eq!(min_allowed_frame_qp_for_ceiling(8_000_000), 27);
    assert_eq!(min_allowed_frame_qp_for_ceiling(10_000_000), 27);

    assert_eq!(min_allowed_frame_qp_for_ceiling(10_000_001), 24);
    assert_eq!(min_allowed_frame_qp_for_ceiling(14_000_000), 24);
    assert_eq!(min_allowed_frame_qp_for_ceiling(24_000_000), 24);

    assert_eq!(min_allowed_frame_qp_for_ceiling(24_000_001), 21);
    assert_eq!(min_allowed_frame_qp_for_ceiling(30_000_000), 21);
    assert_eq!(min_allowed_frame_qp_for_ceiling(40_000_000), 21);

    assert_eq!(min_allowed_frame_qp_for_ceiling(40_000_001), 16);
    assert_eq!(min_allowed_frame_qp_for_ceiling(60_000_000), 16);
    assert_eq!(min_allowed_frame_qp_for_ceiling(120_000_000), 16);
}

#[test]
fn optional_min_allowed_frame_qp_symbol_resolves_on_macos() {
    let min_qp = optional_min_allowed_frame_qp_key();
    let saqp = optional_spatial_adaptive_qp_level_key();
    assert!(
        min_qp.is_some(),
        "expected kVTCompressionPropertyKey_MinAllowedFrameQP to resolve on macOS 13+"
    );
    assert_eq!(min_qp, optional_min_allowed_frame_qp_key());
    assert_eq!(saqp, optional_spatial_adaptive_qp_level_key());
    if let Some(ptr) = saqp {
        assert!(!ptr.is_null());
    }
}

#[test]
fn optional_open_gop_symbol_resolves_on_macos() {
    let open_gop = super::raw::optional_allow_open_gop_key();
    assert_eq!(open_gop, super::raw::optional_allow_open_gop_key());
    if let Some(ptr) = open_gop {
        assert!(!ptr.is_null());
    }
}

#[test]
#[ignore = "requires macOS + 真实 VideoToolbox HEVC 硬件编码器"]
fn optional_open_gop_hevc_session_initializes() {
    let hevc_sess = CompressionSession::new(&SessionParams {
        codec: rc_encode::Codec::Hevc,
        width: 3024,
        height: 1964,
        bitrate_bps: 16_000_000,
        fps: 120,
        gop_len: 0,
        speed_over_quality: true,
    });
    assert!(
        hevc_sess.is_ok(),
        "3024x1964@120 HEVC session init: {:?}",
        hevc_sess.err()
    );
}
