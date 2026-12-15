use super::*;

impl PipelinedTracker {
    fn orphaned_len(&self) -> usize {
        self.orphaned.len()
    }

    fn is_discarding_until_keyframe(&self) -> bool {
        self.discard_until_keyframe
    }

    fn take_for_callback(&mut self, submit_id: usize) -> Option<InFlightMeta> {
        if self
            .in_flight
            .front()
            .is_some_and(|m| m.submit_id == submit_id)
        {
            return self.in_flight.pop_front();
        }
        if let Some(idx) = self.in_flight.iter().position(|m| m.submit_id == submit_id) {
            return self.in_flight.remove(idx);
        }
        self.reap_orphan(submit_id);
        None
    }

    fn clear(&mut self) {
        self.in_flight.clear();
        self.orphaned.clear();
        self.discard_until_keyframe = false;
    }
}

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
            requested_idr: false,
            _resource_guard: None,
        },
        InFlightMeta {
            submit_id: 2,
            token: 102,
            frame_ts: 26,
            started: base + Duration::from_millis(16),
            deadline: base + Duration::from_millis(24),
            requested_idr: false,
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
fn pipelined_in_flight_deadline_enforces_watchdog_floor() {
    let start = Instant::now();
    // 22ms (1080p) 与 45ms (3K/4K) 调度预算均不得作为已进入硬件编码器帧的短促强杀线，
    // 必须至少保底 PIPELINED_IN_FLIGHT_WATCHDOG (500ms) 防止正常慢帧被误杀导致参考链断链。
    assert_eq!(
        pipelined_in_flight_deadline(start, 22_000),
        start + PIPELINED_IN_FLIGHT_WATCHDOG
    );
    assert_eq!(
        pipelined_in_flight_deadline(start, 45_000),
        start + PIPELINED_IN_FLIGHT_WATCHDOG
    );
    // 调用方显式给出大于看门狗的预算时保留更大值。
    assert_eq!(
        pipelined_in_flight_deadline(start, 1_200_000),
        start + Duration::from_millis(1_200)
    );
}

#[test]
fn pipelined_tracker_watchdog_timeout_gates_poisoned_p_frames_preserves_guard_and_backpressure() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct DropCounter(Arc<AtomicUsize>);
    impl Drop for DropCounter {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    let base = Instant::now();
    let mut tracker = PipelinedTracker::new(3);
    let f0_drops = Arc::new(AtomicUsize::new(0));
    let f1_drops = Arc::new(AtomicUsize::new(0));
    let f2_drops = Arc::new(AtomicUsize::new(0));

    // 3 帧满载提交进硬件编码器：F0(id=1), F1(id=2), F2(id=3)
    for (idx, (id, tok, guard_ctr)) in [
        (0u64, (1usize, 10u64, Arc::clone(&f0_drops))),
        (1, (2, 11, Arc::clone(&f1_drops))),
        (2, (3, 12, Arc::clone(&f2_drops))),
    ] {
        assert!(tracker.can_submit());
        tracker.push(InFlightMeta {
            submit_id: id,
            token: tok,
            frame_ts: (idx as u32) * 8_333,
            started: base + Duration::from_millis(idx * 8),
            deadline: base + Duration::from_millis(idx * 8) + PIPELINED_IN_FLIGHT_WATCHDOG,
            requested_idr: false,
            _resource_guard: Some(Arc::new(DropCounter(guard_ctr))),
        });
    }
    assert!(!tracker.can_submit(), "3 帧满载后不得继续提交");

    // 1) F0 在 45ms / 100ms 正常慢帧窗口内绝不超时。
    assert!(tracker
        .pop_expired_front(base + Duration::from_millis(45))
        .is_none());
    assert!(tracker
        .pop_expired_front(base + Duration::from_millis(100))
        .is_none());

    // 2) 模拟极端硬件卡顿触发 500ms 看门狗：F0 弹出。
    let expired = tracker
        .pop_expired_front(base + PIPELINED_IN_FLIGHT_WATCHDOG)
        .expect("到达看门狗上限应弹出队首 F0");
    assert_eq!(expired.token, 10);
    drop(expired);

    // 关键不变量 1：F0 的像素缓冲守卫已移入 orphaned，在迟到回调到达前绝不提前释放。
    assert_eq!(
        f0_drops.load(Ordering::SeqCst),
        0,
        "F0 守卫必须在迟到回调到达前保持存活"
    );
    assert_eq!(tracker.active_len(), 2);
    assert_eq!(tracker.orphaned_len(), 1);
    // 关键不变量 2：硬件实际仍占 3 帧（2 活跃 + 1 孤儿），绝不突破 max_in_flight 背压。
    assert!(
        !tracker.can_submit(),
        "未归还孤儿帧必须计入硬件在途占位，禁止超额灌帧"
    );
    assert!(tracker.is_discarding_until_keyframe());

    // 3) 随后已在途的 F1（P 帧，依赖已丢弃的 F0）回调完成：必须被屏障拦截为 ReferenceBroken！
    let f1 = tracker.take_for_callback(2).expect("应匹配活跃在途 F1");
    assert_eq!(f1.token, 11);
    let gated = tracker.gate_output(EncodedOutput {
        data: vec![0, 0, 0, 1, 0x02],
        keyframe: false,
    });
    assert!(
        matches!(gated, Err(EncodeError::ReferenceBroken)),
        "前驱已超时，旧在途带毒 P 帧必须在编码侧拦截，禁止发往对端解码器"
    );
    drop(f1);
    assert_eq!(f1_drops.load(Ordering::SeqCst), 1);
    assert!(tracker.is_discarding_until_keyframe());

    // F1 归还后硬件实际占位降为 2（F2 + 孤儿 F0）< 3，此时允许提交恢复 IDR 帧 F3。
    assert!(tracker.can_submit());
    tracker.push(InFlightMeta {
        submit_id: 4,
        token: 13,
        frame_ts: 30_000,
        started: base + Duration::from_millis(505),
        deadline: base + Duration::from_millis(505) + PIPELINED_IN_FLIGHT_WATCHDOG,
        requested_idr: true,
        _resource_guard: None,
    });

    // 4) F0 的迟到回调终于回来：take_for_callback 回收孤儿守卫、返回 None、不解除 IDR 屏障。
    assert!(tracker.take_for_callback(1).is_none());
    assert_eq!(
        f0_drops.load(Ordering::SeqCst),
        1,
        "迟到回调到达后应立即回收 F0 守卫"
    );
    assert_eq!(tracker.orphaned_len(), 0);
    assert!(tracker.is_discarding_until_keyframe());

    // 5) F2（旧在途 P 帧）回调完成：依然被拦截。
    let f2 = tracker.take_for_callback(3).expect("应匹配活跃在途 F2");
    assert!(matches!(
        tracker.gate_output(EncodedOutput {
            data: vec![0, 0, 0, 1, 0x02],
            keyframe: false,
        }),
        Err(EncodeError::ReferenceBroken)
    ));
    drop(f2);
    assert_eq!(f2_drops.load(Ordering::SeqCst), 1);

    // 6) 新提交的 F3（IDR）回调完成：放行并解除屏障，后续 P 帧恢复正常输出。
    let f3 = tracker.take_for_callback(4).expect("应匹配活跃在途 F3");
    assert!(f3.requested_idr);
    let idr_out = tracker
        .gate_output(EncodedOutput {
            data: vec![0, 0, 0, 1, 0x26],
            keyframe: true,
        })
        .expect("IDR 必须放行并解除参考链恢复屏障");
    assert!(idr_out.keyframe);
    assert!(!tracker.is_discarding_until_keyframe());

    // 屏障解除后正常 P 帧顺利放行。
    assert!(tracker
        .gate_output(EncodedOutput {
            data: vec![0, 0, 0, 1, 0x02],
            keyframe: false,
        })
        .is_ok());
}

#[test]
fn pipelined_tracker_all_slots_orphaned_triggers_rebuild_and_releases_guards() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct DropCounter(Arc<AtomicUsize>);
    impl Drop for DropCounter {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    let now = Instant::now();
    let expired = now - Duration::from_millis(5);
    let mut tracker = PipelinedTracker::new(2);
    let drops = Arc::new(AtomicUsize::new(0));

    for id in 1..=2 {
        tracker.push(InFlightMeta {
            submit_id: id,
            token: id as u64,
            frame_ts: (id as u32) * 8_333,
            started: now - Duration::from_millis(505),
            deadline: expired,
            requested_idr: id == 1,
            _resource_guard: Some(Arc::new(DropCounter(Arc::clone(&drops)))),
        });
    }

    assert!(!tracker.all_slots_orphaned());
    assert_eq!(tracker.pop_expired_front(now).expect("slot 1").submit_id, 1);
    assert!(
        !tracker.all_slots_orphaned(),
        "还有 1 个活跃在途帧时不应提前重建"
    );
    assert_eq!(tracker.pop_expired_front(now).expect("slot 2").submit_id, 2);
    assert!(
        tracker.all_slots_orphaned(),
        "全部 2 个在途槽位均为未归还孤儿帧时必须触发会话重建"
    );
    assert!(!tracker.can_submit());
    assert_eq!(drops.load(Ordering::SeqCst), 0, "销毁旧会话前守卫仍须保活");

    // 模拟销毁旧 CompressionSession：释放全部孤儿守卫。
    tracker.clear();
    assert_eq!(
        drops.load(Ordering::SeqCst),
        2,
        "旧会话清理必须释放全部守卫"
    );
    assert!(!tracker.all_slots_orphaned());
    assert!(tracker.can_submit());
}

#[test]
fn pipelined_tracker_strict_fifo_front_submit_id_ordering() {
    let now = Instant::now();
    let dl = now + Duration::from_millis(500);
    let mut tracker = PipelinedTracker::new(3);
    for id in 1..=3 {
        tracker.push(InFlightMeta {
            submit_id: id,
            token: id as u64 * 10,
            frame_ts: (id as u32) * 8_333,
            started: now,
            deadline: dl,
            requested_idr: id == 1,
            _resource_guard: None,
        });
    }
    let mut ready_callbacks: HashMap<usize, u64> = HashMap::new();
    // 模拟后提交的第 2、3 帧先回调到达。
    ready_callbacks.insert(2, 20);
    ready_callbacks.insert(3, 30);
    assert_eq!(tracker.front_submit_id(), Some(1));
    assert!(
        !ready_callbacks.contains_key(&tracker.front_submit_id().unwrap()),
        "队首 submit_id=1 未到时不得提前放出 submit_id=2/3"
    );

    // 队首 submit_id=1 到达后，严格按 1 -> 2 -> 3 顺序吐出。
    ready_callbacks.insert(1, 10);
    let mut emitted = Vec::new();
    while let Some(front_id) = tracker.front_submit_id() {
        let Some(v) = ready_callbacks.remove(&front_id) else {
            break;
        };
        let meta = tracker.take_front().unwrap();
        assert_eq!(meta.submit_id, front_id);
        emitted.push(v);
    }
    assert_eq!(emitted, vec![10, 20, 30]);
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
            closed: false,
        }),
        cond: Condvar::new(),
    });
    let refcon = Arc::as_ptr(&shared) as *mut c_void;

    // SAFETY: refcon 指向存活的 Arc<Shared>；空 sample_buffer 配合 FrameDropped/status!=0 测试路由。
    unsafe {
        vt_output_callback(
            refcon,
            std::ptr::dangling_mut::<c_void>(),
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

    // 置 closed = true 后，迟到回调不得再写入 sync 或 pipelined。
    guard.sync = CallbackState::Empty;
    guard.closed = true;
    drop(guard);
    // SAFETY: refcon 仍指向存活的 Arc<Shared>。
    unsafe {
        vt_output_callback(
            refcon,
            3usize as *mut c_void,
            0,
            K_VTENCODE_INFO_FRAME_DROPPED,
            std::ptr::null_mut(),
        );
        vt_output_callback(
            refcon,
            std::ptr::null_mut(),
            -12900,
            0,
            std::ptr::null_mut(),
        );
    }
    let guard = lock(&shared.state);
    assert!(matches!(guard.sync, CallbackState::Empty));
    assert!(guard.pipelined.is_empty());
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
fn min_allowed_frame_qp_for_stream_rational_scaling_and_fullscreen_unchanged() {
    // 1. 全屏路径（is_window_stream == false）在任何分辨率下与原档位完全一致
    for &(bps, w, h) in &[
        (1_500_000, 1024, 768),
        (14_000_000, 1024, 768),
        (14_000_000, 2048, 1536),
        (30_000_000, 2048, 1536),
        (30_000_000, 3024, 1964),
    ] {
        assert_eq!(
            min_allowed_frame_qp_for_stream(bps, w, h, false),
            min_allowed_frame_qp_for_ceiling(bps),
            "fullscreen path must remain identical for {w}x{h} @ {bps}"
        );
    }

    // 2. 单窗路径（is_window_stream == true）：先乘后除纯整数有理数缩放，避免 REF/pixels 截断悬崖
    // 2048×1536 (3.15M px) @ 30M -> eq = 52.45M > 40M -> QP 16（原 21）
    assert_eq!(
        min_allowed_frame_qp_for_stream(30_000_000, 2048, 1536, true),
        16
    );
    // 2048×1536 (3.15M px) @ 14M -> eq = 24.48M > 24M -> QP 21（原 24）
    assert_eq!(
        min_allowed_frame_qp_for_stream(14_000_000, 2048, 1536, true),
        21
    );
    // 1024×768 (0.79M px) @ 14M -> clamped 4× = 56M > 40M -> QP 16（原 24）
    assert_eq!(
        min_allowed_frame_qp_for_stream(14_000_000, 1024, 768, true),
        16
    );
    // 弱网 1024×768 @ 1.5M -> clamped 4× = 6M (<= 10M) -> QP 27（绝不越界下探 16）
    assert_eq!(
        min_allowed_frame_qp_for_stream(1_500_000, 1024, 768, true),
        27
    );
    // 超大窗口 3840×2160 (8.29M > 5.5M) @ 30M -> 下界 clamp = 30M -> QP 21（不劣于全屏）
    assert_eq!(
        min_allowed_frame_qp_for_stream(30_000_000, 3840, 2160, true),
        21
    );
    // 极端边界：0 宽高不除零、u32::MAX 不溢出
    assert_eq!(min_allowed_frame_qp_for_stream(1_500_000, 0, 0, true), 27);
    assert_eq!(
        min_allowed_frame_qp_for_stream(u32::MAX, 1024, 768, true),
        16
    );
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
        is_window_stream: false,
        require_hardware: true,
    });
    assert!(
        hevc_sess.is_ok(),
        "3024x1964@120 HEVC session init: {:?}",
        hevc_sess.err()
    );
}

#[test]
fn vt_teardown_pool_completes_synchronously_on_fast_teardown() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let pool = VtTeardownPool::new(2, 16);
    let executed = Arc::new(AtomicBool::new(false));
    let executed_clone = Arc::clone(&executed);

    let outcome = pool.submit(Duration::from_millis(150), executed_clone, |flag| {
        flag.store(true, Ordering::SeqCst);
    });

    assert_eq!(outcome, TeardownOutcome::Completed);
    assert!(executed.load(Ordering::SeqCst));
    assert_eq!(pool.in_flight(), 0);
}

#[test]
fn vt_teardown_pool_drains_more_than_8_concurrent_drops_without_leaking() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct DropCounter(Arc<AtomicUsize>);
    impl Drop for DropCounter {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    const _: () = assert!(MAX_IN_FLIGHT_VT_TEARDOWNS >= 64);
    const _: () = assert!(VT_TEARDOWN_WORKER_COUNT >= 2 && VT_TEARDOWN_WORKER_COUNT <= 4);

    let pool = Arc::new(VtTeardownPool::new(
        VT_TEARDOWN_WORKER_COUNT,
        MAX_IN_FLIGHT_VT_TEARDOWNS,
    ));
    let executed = Arc::new(AtomicUsize::new(0));
    let dropped = Arc::new(AtomicUsize::new(0));

    let total_drops = 24usize;
    let mut handles = Vec::with_capacity(total_drops);
    for _ in 0..total_drops {
        let pool_c = Arc::clone(&pool);
        let exec_c = Arc::clone(&executed);
        let drop_c = Arc::clone(&dropped);
        handles.push(std::thread::spawn(move || {
            pool_c.submit(
                Duration::from_millis(150),
                DropCounter(drop_c),
                move |payload| {
                    std::thread::sleep(Duration::from_millis(10));
                    exec_c.fetch_add(1, Ordering::SeqCst);
                    drop(payload);
                },
            )
        }));
    }
    for h in handles {
        let outcome = h.join().expect("submit thread");
        assert!(
            matches!(
                outcome,
                TeardownOutcome::Completed | TeardownOutcome::DetachedTimeout
            ),
            "24 concurrent drops must never hit SkippedAtCap or SpawnFailed, got {outcome:?}"
        );
    }

    let deadline = Instant::now() + Duration::from_secs(2);
    while pool.in_flight() != 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(pool.in_flight(), 0);
    assert_eq!(executed.load(Ordering::SeqCst), total_drops);
    assert_eq!(
        dropped.load(Ordering::SeqCst),
        total_drops,
        "all 24 teardown payloads must be cleanly released without leaking VRAM"
    );
}

#[test]
fn vt_teardown_pool_detaches_on_timeout_and_releases_when_unblocked() {
    struct UnblockOnDrop(Arc<(Mutex<bool>, Condvar)>);
    impl Drop for UnblockOnDrop {
        fn drop(&mut self) {
            let mut released = lock(&self.0 .0);
            *released = true;
            drop(released);
            self.0 .1.notify_all();
        }
    }

    let pool = VtTeardownPool::new(2, 8);
    let barrier = Arc::new((Mutex::new(false), Condvar::new()));
    let unblock_guard = UnblockOnDrop(Arc::clone(&barrier));
    let barrier_thread = Arc::clone(&barrier);

    let started = Instant::now();
    let outcome = pool.submit(Duration::from_millis(50), (), move |()| {
        let mut released = lock(&barrier_thread.0);
        while !*released {
            released = barrier_thread
                .1
                .wait(released)
                .unwrap_or_else(|e| e.into_inner());
        }
    });
    let elapsed = started.elapsed();

    assert_eq!(outcome, TeardownOutcome::DetachedTimeout);
    assert!(
        elapsed < Duration::from_millis(300),
        "expected bounded timeout < 300ms, got {elapsed:?}"
    );
    assert_eq!(pool.in_flight(), 1);

    drop(unblock_guard);

    let wait_deadline = Instant::now() + Duration::from_millis(500);
    while pool.in_flight() != 0 && Instant::now() < wait_deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        pool.in_flight(),
        0,
        "detached teardown job must finish and decrement in_flight after unblocking"
    );
}

#[test]
fn vt_teardown_pool_enforces_emergency_cap_and_recovers_after_drain() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct UnblockOnDrop(Arc<(Mutex<bool>, Condvar)>);
    impl Drop for UnblockOnDrop {
        fn drop(&mut self) {
            let mut released = lock(&self.0 .0);
            *released = true;
            drop(released);
            self.0 .1.notify_all();
        }
    }

    struct DropCounter(Arc<AtomicUsize>);
    impl Drop for DropCounter {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    let pool = VtTeardownPool::new(2, 3);
    let barrier = Arc::new((Mutex::new(false), Condvar::new()));
    let unblock_guard = UnblockOnDrop(Arc::clone(&barrier));

    // Fill 2 active workers + 1 queued slot = cap 3.
    for _ in 0..3 {
        let barrier_thread = Arc::clone(&barrier);
        let outcome = pool.submit(Duration::from_millis(20), None::<DropCounter>, move |_| {
            let mut released = lock(&barrier_thread.0);
            while !*released {
                released = barrier_thread
                    .1
                    .wait(released)
                    .unwrap_or_else(|e| e.into_inner());
            }
        });
        assert_eq!(outcome, TeardownOutcome::DetachedTimeout);
    }
    assert_eq!(pool.in_flight(), 3);

    // 4th submission hits emergency cap -> immediate SkippedAtCap + mem::forget (zero UAF).
    let ran = Arc::new(AtomicBool::new(false));
    let ran_clone = Arc::clone(&ran);
    let dropped = Arc::new(AtomicUsize::new(0));
    let started = Instant::now();
    let outcome = pool.submit(
        Duration::from_millis(150),
        Some(DropCounter(Arc::clone(&dropped))),
        move |_payload| {
            ran_clone.store(true, Ordering::SeqCst);
        },
    );
    assert_eq!(outcome, TeardownOutcome::SkippedAtCap);
    assert!(started.elapsed() < Duration::from_millis(50));
    assert!(!ran.load(Ordering::SeqCst));
    assert_eq!(
        dropped.load(Ordering::SeqCst),
        0,
        "payload at emergency cap must be leaked via mem::forget to prevent UAF"
    );
    assert_eq!(pool.in_flight(), 3);

    // Unblock workers -> pool drains to 0 and accepts new teardown jobs synchronously.
    drop(unblock_guard);
    let wait_deadline = Instant::now() + Duration::from_millis(500);
    while pool.in_flight() != 0 && Instant::now() < wait_deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(pool.in_flight(), 0);

    let recovered = Arc::new(AtomicBool::new(false));
    let recovered_clone = Arc::clone(&recovered);
    let outcome = pool.submit(Duration::from_millis(150), None::<DropCounter>, move |_| {
        recovered_clone.store(true, Ordering::SeqCst);
    });
    assert_eq!(outcome, TeardownOutcome::Completed);
    assert!(recovered.load(Ordering::SeqCst));
    assert_eq!(pool.in_flight(), 0);
}
