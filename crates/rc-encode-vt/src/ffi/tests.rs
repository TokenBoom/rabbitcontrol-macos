use super::*;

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
fn data_rate_limits_bytes_per_sec_is_2x_with_floor() {
    assert_eq!(data_rate_limits_bytes_per_sec(0), 32_768);
    assert_eq!(data_rate_limits_bytes_per_sec(64_000), 32_768);
    assert_eq!(data_rate_limits_bytes_per_sec(131_072), 32_768);
    assert_eq!(data_rate_limits_bytes_per_sec(4_000_000), 1_000_000);
    assert_eq!(data_rate_limits_bytes_per_sec(12_000_000), 3_000_000);
    assert_eq!(
        data_rate_limits_bytes_per_sec(u32::MAX),
        i64::from(u32::MAX / 4)
    );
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
