use super::*;
use objc2_core_foundation::CFMutableDictionary;

fn make_empty_sample_buffer() -> CFRetained<CMSampleBuffer> {
    let mut raw_sb: *mut CMSampleBuffer = std::ptr::null_mut();
    // SAFETY: sample_buffer_out 指向有效的栈变量；创建 1 个无负载的
    // sample buffer 仅用于测试 sample attachments array 的读写。
    let status = unsafe {
        CMSampleBuffer::create(
            None,
            None,
            true,
            None,
            std::ptr::null_mut(),
            None,
            1,
            0,
            std::ptr::null(),
            0,
            std::ptr::null(),
            NonNull::from(&mut raw_sb),
        )
    };
    assert_eq!(status, 0, "CMSampleBufferCreate 失败: OSStatus={status}");
    let ptr = NonNull::new(raw_sb).expect("CMSampleBufferCreate 返回空指针");
    // SAFETY: CMSampleBufferCreate 遵循 Create Rule，返回 +1 所有权。
    unsafe { CFRetained::from_raw(ptr) }
}

#[test]
fn frame_status_reads_sample_attachments_array() {
    let sb = make_empty_sample_buffer();
    // 1. 尚未创建 sample attachments 时返回 None。
    assert_eq!(frame_status(&sb), None);

    // 2. 创建空的 sample attachments 字典后仍应返回 None。
    // SAFETY: sb 有效，create_if_necessary = true 创建并保留附件数组。
    let attachments = unsafe { sb.sample_attachments_array(true) }
        .expect("create_if_necessary=true 必须返回 CFArray");
    assert_eq!(attachments.count(), 1);
    assert_eq!(frame_status(&sb), None);

    // SAFETY: count == 1，索引 0 为 CMSampleBuffer 提供的可变 CFDictionary。
    let raw_dict = unsafe { attachments.value_at_index(0) };
    let dict_ptr = NonNull::new(raw_dict.cast_mut()).expect("附件字典非空");
    // SAFETY: CMSampleBufferGetSampleAttachmentsArray 的元素保证是 CFMutableDictionary，
    // 存活期受 attachments 保护。
    let dict: &CFMutableDictionary = unsafe { dict_ptr.cast::<CFMutableDictionary>().as_ref() };
    // SAFETY: SCStreamFrameInfoStatus 是系统框架导出的 &'static NSString，
    // 与 CFString toll-free bridged。
    let key: *const c_void = unsafe { std::ptr::addr_of!(*SCStreamFrameInfoStatus) }.cast();

    // 3. 写入各类 SCFrameStatus 枚举值，frame_status 必须准确还原。
    for expected in [
        SCFrameStatus::Complete,
        SCFrameStatus::Idle,
        SCFrameStatus::Blank,
        SCFrameStatus::Suspended,
        SCFrameStatus::Started,
        SCFrameStatus::Stopped,
    ] {
        let num = CFNumber::new_isize(expected.0);
        let val_ptr: *const c_void = CFRetained::as_ptr(&num).as_ptr().cast();
        // SAFETY: dict 是可变附件字典，key/val_ptr 均为有效 CFType 指针，
        // CFDictionarySetValue 会 retain 它们。
        unsafe { CFMutableDictionary::set_value(Some(dict), key, val_ptr) };
        assert_eq!(
            frame_status(&sb),
            Some(expected),
            "应解析出 SCFrameStatus({})",
            expected.0
        );
    }

    // 4. 值为非 CFNumber（例如 CFString）时，运行时 CFGetTypeID 校验应返回 None。
    // SAFETY: key 本身是有效的 CFString 指针，写入后验证类型不匹配会安全返回 None。
    unsafe { CFMutableDictionary::set_value(Some(dict), key, key) };
    assert_eq!(frame_status(&sb), None);
}

#[test]
fn dirty_rects_filter_handles_empty_zero_area_positive_and_missing() {
    use objc2_core_foundation::{CGPoint, CGSize};

    let sb = make_empty_sample_buffer();
    // 1. 无样本附件字典 -> 保守放行。
    assert!(dirty_rects_indicate_change(&sb));

    // SAFETY: sb 有效，create_if_necessary = true 创建附件数组与字典。
    let attachments = unsafe { sb.sample_attachments_array(true) }
        .expect("create_if_necessary=true 必须返回 CFArray");
    // SAFETY: count == 1，索引 0 为可变字典。
    let raw_dict = unsafe { attachments.value_at_index(0) };
    let dict_ptr = NonNull::new(raw_dict.cast_mut()).expect("附件字典非空");
    // SAFETY: 附件数组元素为 CFMutableDictionary，存活期受 attachments 保护。
    let dict: &CFMutableDictionary = unsafe { dict_ptr.cast::<CFMutableDictionary>().as_ref() };
    // SAFETY: SCStreamFrameInfoDirtyRects 为系统导出的 &'static NSString。
    let dirty_key: *const c_void =
        unsafe { std::ptr::addr_of!(*SCStreamFrameInfoDirtyRects) }.cast();

    // 2. 字典内无 dirtyRects 键 -> None（保守放行）。
    assert_eq!(dirty_rects_from_dict(dict.as_ref()), None);
    assert!(dirty_rects_indicate_change(&sb));

    // 3. 空 NSArray -> Some(false)（静屏跳过）。
    let empty_arr: Retained<NSArray<NSValue>> = NSArray::new();
    let empty_ptr: *const c_void = Retained::as_ptr(&empty_arr).cast();
    // SAFETY: dict 与 empty_ptr 均为有效 CF/ObjC 对象，set_value 会 retain。
    unsafe { CFMutableDictionary::set_value(Some(dict), dirty_key, empty_ptr) };
    assert_eq!(dirty_rects_from_dict(dict.as_ref()), Some(false));
    assert!(!dirty_rects_indicate_change(&sb));

    // 4. 全部为零面积的 NSValue(CGRect)（0x0 / 宽 0 / 高 0 / 负边）-> Some(false)（静屏跳过）。
    let zero_rects = [
        NSValue::new(CGRect::ZERO),
        NSValue::new(CGRect::new(
            CGPoint::new(10.0, 20.0),
            CGSize::new(0.0, 40.0),
        )),
        NSValue::new(CGRect::new(
            CGPoint::new(10.0, 20.0),
            CGSize::new(40.0, 0.0),
        )),
        NSValue::new(CGRect::new(
            CGPoint::new(10.0, 20.0),
            CGSize::new(-5.0, 10.0),
        )),
    ];
    let zero_arr = NSArray::from_retained_slice(&zero_rects);
    let zero_ptr: *const c_void = Retained::as_ptr(&zero_arr).cast();
    // SAFETY: dict 与 zero_ptr 均有效。
    unsafe { CFMutableDictionary::set_value(Some(dict), dirty_key, zero_ptr) };
    assert_eq!(dirty_rects_from_dict(dict.as_ref()), Some(false));
    assert!(!dirty_rects_indicate_change(&sb));

    // 5. 包含正面积矩形的 NSValue(CGRect)（即便前面有零面积矩形）-> Some(true)（放行）。
    let mixed_rects = [
        NSValue::new(CGRect::ZERO),
        NSValue::new(CGRect::new(CGPoint::new(4.0, 8.0), CGSize::new(12.0, 6.0))),
    ];
    let mixed_arr = NSArray::from_retained_slice(&mixed_rects);
    let mixed_ptr: *const c_void = Retained::as_ptr(&mixed_arr).cast();
    // SAFETY: dict 与 mixed_ptr 均有效。
    unsafe { CFMutableDictionary::set_value(Some(dict), dirty_key, mixed_ptr) };
    assert_eq!(dirty_rects_from_dict(dict.as_ref()), Some(true));
    assert!(dirty_rects_indicate_change(&sb));

    // 6. CFDictionary 表示的 CGRect：零面积跳过、正面积放行。
    // SAFETY: CGRectCreateDictionaryRepresentation 返回 +1 CFDictionary。
    let cf_zero_ptr = unsafe { raw::CGRectCreateDictionaryRepresentation(CGRect::ZERO) };
    // SAFETY: `cf_zero_ptr` 非空且遵循 Create Rule，拥有 +1 引用。
    let cf_zero_dict =
        unsafe { CFRetained::from_raw(NonNull::new(cf_zero_ptr.cast_mut()).unwrap()) };
    let cf_zero_elems = [CFRetained::as_ptr(&cf_zero_dict).as_ptr().cast::<c_void>()];
    // SAFETY: 1 个有效 CFDictionary 指针的数组。
    let cf_zero_arr = unsafe {
        CFArray::new(
            None,
            cf_zero_elems.as_ptr() as *mut *const c_void,
            1,
            &objc2_core_foundation::kCFTypeArrayCallBacks,
        )
    }
    .unwrap();
    let cf_zero_arr_ptr: *const c_void = CFRetained::as_ptr(&cf_zero_arr).as_ptr().cast();
    // SAFETY: dict 与 cf_zero_arr_ptr 均有效。
    unsafe { CFMutableDictionary::set_value(Some(dict), dirty_key, cf_zero_arr_ptr) };
    assert_eq!(dirty_rects_from_dict(dict.as_ref()), Some(false));

    let pos_rect = CGRect::new(CGPoint::new(1.0, 2.0), CGSize::new(64.0, 32.0));
    // SAFETY: CGRectCreateDictionaryRepresentation 返回 +1 CFDictionary。
    let cf_pos_ptr = unsafe { raw::CGRectCreateDictionaryRepresentation(pos_rect) };
    // SAFETY: `cf_pos_ptr` 非空且遵循 Create Rule，拥有 +1 引用。
    let cf_pos_dict = unsafe { CFRetained::from_raw(NonNull::new(cf_pos_ptr.cast_mut()).unwrap()) };
    let cf_pos_elems = [CFRetained::as_ptr(&cf_pos_dict).as_ptr().cast::<c_void>()];
    // SAFETY: 1 个有效 CFDictionary 指针的数组。
    let cf_pos_arr = unsafe {
        CFArray::new(
            None,
            cf_pos_elems.as_ptr() as *mut *const c_void,
            1,
            &objc2_core_foundation::kCFTypeArrayCallBacks,
        )
    }
    .unwrap();
    let cf_pos_arr_ptr: *const c_void = CFRetained::as_ptr(&cf_pos_arr).as_ptr().cast();
    // SAFETY: dict 与 cf_pos_arr_ptr 均有效。
    unsafe { CFMutableDictionary::set_value(Some(dict), dirty_key, cf_pos_arr_ptr) };
    assert_eq!(dirty_rects_from_dict(dict.as_ref()), Some(true));

    // 7. 未知数组元素（如 CFNumber）-> 保守放行 Some(true)。
    let num = CFNumber::new_isize(42);
    let unknown_elems = [CFRetained::as_ptr(&num).as_ptr().cast::<c_void>()];
    // SAFETY: 1 个有效 CFNumber 指针的数组。
    let unknown_arr = unsafe {
        CFArray::new(
            None,
            unknown_elems.as_ptr() as *mut *const c_void,
            1,
            &objc2_core_foundation::kCFTypeArrayCallBacks,
        )
    }
    .unwrap();
    let unknown_arr_ptr: *const c_void = CFRetained::as_ptr(&unknown_arr).as_ptr().cast();
    // SAFETY: dict 与 unknown_arr_ptr 均有效。
    unsafe { CFMutableDictionary::set_value(Some(dict), dirty_key, unknown_arr_ptr) };
    assert_eq!(dirty_rects_from_dict(dict.as_ref()), Some(true));

    // 8. 非数组值（如 CFNumber）-> None（保守放行）。
    let num_ptr: *const c_void = CFRetained::as_ptr(&num).as_ptr().cast();
    // SAFETY: dict 与 num_ptr 均有效。
    unsafe { CFMutableDictionary::set_value(Some(dict), dirty_key, num_ptr) };
    assert_eq!(dirty_rects_from_dict(dict.as_ref()), None);
    assert!(dirty_rects_indicate_change(&sb));
}

#[test]
fn sck_callback_queue_uses_user_interactive_qos() {
    let queue = create_sck_callback_queue();
    // SAFETY: `queue` 为有效 DispatchQueue，查询其 QoS class 为只读操作。
    let qos = unsafe { queue.qos_class(std::ptr::null_mut()) };
    assert_eq!(qos, dispatch2::DispatchQoS::UserInteractive);
}

#[test]
fn minimum_frame_interval_leaves_vsync_jitter_margin() {
    // 60fps: 15.0ms 严格大于 120Hz (8.33ms) 与 80Hz (12.5ms)，同时相对 16.67ms 留 1.67ms 容差。
    assert_eq!(minimum_frame_interval_us(60), 15_000);
    // 30fps: 30.0ms 相对 33.33ms 留 3.33ms 容差。
    assert_eq!(minimum_frame_interval_us(30), 30_000);
    // 120fps+: 返回 0（kCMTimeZero），由显示 VSync 原生驱动，绝不因零抖动容差被 SCK 误丢帧。
    assert_eq!(minimum_frame_interval_us(120), 0);
    assert_eq!(minimum_frame_interval_us(144), 0);
    assert_eq!(minimum_frame_interval_us(240), 0);
    // 0fps 防御性钳位到 1fps。
    assert_eq!(minimum_frame_interval_us(0), 900_000);
    // host_time_us 返回单调非零微秒。
    let t1 = host_time_us();
    let t2 = host_time_us();
    assert!(t1 > 0 && t2 >= t1);
}

#[test]
fn main_display_backing_resolution_is_even_and_at_least_logical() {
    if let (Some(logical), Some(backing)) = (
        main_display_logical_resolution(),
        main_display_backing_resolution(),
    ) {
        assert_eq!(backing.width % 2, 0);
        assert_eq!(backing.height % 2, 0);
        assert!(
            backing.width >= logical.width && backing.height >= logical.height,
            "backing {backing:?} 应不小于逻辑分辨率 {logical:?}"
        );
    }
}

#[test]
fn frame_mailbox_overwrites_old_frames_and_times_out_when_empty() {
    struct TrackedBuffer {
        id: u64,
        dropped: Arc<Mutex<Vec<u64>>>,
    }
    impl Drop for TrackedBuffer {
        fn drop(&mut self) {
            self.dropped.lock().unwrap().push(self.id);
        }
    }

    let dropped = Arc::new(Mutex::new(Vec::new()));
    let mailbox = FrameMailbox::<TrackedBuffer>::new();

    // 1. 连续写入 3 帧不消费：旧帧 1、2 必须被立即覆写并 Drop，仅保留最新帧 3。
    for (id, pts_us) in [(1, 100), (2, 200), (3, 300)] {
        mailbox.push_frame(FramePayload {
            buffer: TrackedBuffer {
                id,
                dropped: Arc::clone(&dropped),
            },
            pts_us,
            dirty_ratio: Some(0.25),
            dirty_rects: None,
            #[cfg(feature = "bench-metrics")]
            callback_us: pts_us + 50,
        });
    }
    #[cfg(feature = "bench-metrics")]
    assert_eq!(mailbox.overwrites(), 2);
    assert_eq!(
        *dropped.lock().unwrap(),
        vec![1, 2],
        "被新帧覆写的旧帧必须立刻 Drop 以归还缓冲池"
    );

    let received = mailbox
        .recv_timeout(Duration::from_millis(50))
        .expect("应立即取到最新帧");
    match received {
        FrameEvent::Frame(payload) => {
            assert_eq!(payload.buffer.id, 3, "必须丢旧保新，返回最新帧");
            assert_eq!(payload.pts_us, 300);
            // 消费端持有期间帧 3 仍存活，Drop 后归还。
            assert_eq!(*dropped.lock().unwrap(), vec![1, 2]);
        }
        _ => panic!("期望收到 FrameEvent::Frame"),
    }
    assert_eq!(*dropped.lock().unwrap(), vec![1, 2, 3]);

    // 2. 邮箱为空时，零超时与有限超时均返回 None。
    assert!(mailbox.recv_timeout(Duration::ZERO).is_none());
    let start = Instant::now();
    assert!(mailbox.recv_timeout(Duration::from_millis(15)).is_none());
    assert!(
        start.elapsed() >= Duration::from_millis(10),
        "空邮箱应通过 Condvar 等待至超时而非忙等立即返回"
    );

    // 3. 跨线程唤醒：生产者推入新帧后应立刻唤醒阻塞等待中的消费端。
    let producer = mailbox.clone();
    let dropped_clone = Arc::clone(&dropped);
    let handle = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(10));
        producer.push_frame(FramePayload {
            buffer: TrackedBuffer {
                id: 4,
                dropped: dropped_clone,
            },
            pts_us: 400,
            dirty_ratio: None,
            dirty_rects: None,
            #[cfg(feature = "bench-metrics")]
            callback_us: 450,
        });
    });
    let wake_start = Instant::now();
    let woke = mailbox
        .recv_timeout(Duration::from_secs(1))
        .expect("生产者唤醒后应收到帧 4");
    assert!(
        wake_start.elapsed() < Duration::from_millis(500),
        "应被 notify_one 及时唤醒而非等到超时"
    );
    match woke {
        FrameEvent::Frame(payload) => {
            assert_eq!(payload.buffer.id, 4);
            assert_eq!(payload.pts_us, 400);
        }
        _ => panic!("期望收到 FrameEvent::Frame(4)"),
    }
    handle.join().unwrap();
}

#[test]
fn frame_mailbox_preserves_control_events_over_new_frames() {
    let mailbox = FrameMailbox::<u64>::new();

    // 1. 先来视频帧、再进控制事件、再覆盖多帧视频：控制事件绝不被覆写且优先返回。
    mailbox.push_frame(FramePayload {
        buffer: 1,
        pts_us: 100,
        dirty_ratio: None,
        dirty_rects: None,
        #[cfg(feature = "bench-metrics")]
        callback_us: 110,
    });
    mailbox.push_control(ControlEvent::Suspended);
    mailbox.push_frame(FramePayload {
        buffer: 2,
        pts_us: 200,
        dirty_ratio: None,
        dirty_rects: None,
        #[cfg(feature = "bench-metrics")]
        callback_us: 210,
    });
    mailbox.push_frame(FramePayload {
        buffer: 3,
        pts_us: 300,
        dirty_ratio: Some(0.1),
        dirty_rects: None,
        #[cfg(feature = "bench-metrics")]
        callback_us: 310,
    });

    assert!(
        matches!(
            mailbox.recv_timeout(Duration::from_millis(50)),
            Some(FrameEvent::Suspended)
        ),
        "控制事件 Suspended 必须优先于视频帧且不被后续帧覆写"
    );

    // 取出控制事件后，帧槽中保留的仍是最新帧 3。
    match mailbox.recv_timeout(Duration::from_millis(50)) {
        Some(FrameEvent::Frame(payload)) => {
            assert_eq!(payload.buffer, 3);
            assert_eq!(payload.pts_us, 300);
        }
        _ => panic!("控制事件取出后，帧槽应保留最新视频帧 3"),
    }

    // 2. 致命 Stopped 优先级高于 Suspended，不会被后续 Suspended 降级，也不被新帧覆写。
    mailbox.push_control(ControlEvent::Suspended);
    mailbox.push_control(ControlEvent::Stopped {
        message: "permission revoked".to_string(),
    });
    mailbox.push_control(ControlEvent::Suspended);
    mailbox.push_frame(FramePayload {
        buffer: 4,
        pts_us: 400,
        dirty_ratio: None,
        dirty_rects: None,
        #[cfg(feature = "bench-metrics")]
        callback_us: 410,
    });

    match mailbox.recv_timeout(Duration::from_millis(50)) {
        Some(FrameEvent::Stopped { message }) => assert_eq!(message, "permission revoked"),
        _ => panic!("致命 Stopped 不应被后续 Suspended 或视频帧覆写"),
    }
    match mailbox.recv_timeout(Duration::from_millis(50)) {
        Some(FrameEvent::Frame(payload)) => {
            assert_eq!(payload.buffer, 4);
            assert_eq!(payload.pts_us, 400);
        }
        _ => panic!("应取出剩余最新视频帧 4"),
    }
    assert!(mailbox.recv_timeout(Duration::from_millis(10)).is_none());
}

fn make_dirty_stats(
    has_change: bool,
    total_area: Option<f64>,
    max_extent: (f64, f64),
) -> DirtyRectStats {
    DirtyRectStats {
        has_change,
        total_area,
        max_extent,
        union_bbox: None,
        raw_rects: [(0.0, 0.0, 0.0, 0.0); MAX_DIRTY_RECTS],
        raw_rect_count: 0,
        overflowed: false,
    }
}

#[test]
fn compute_dirty_ratio_handles_output_and_backing_coordinates() {
    let out = Resolution::new(1512, 982);
    let backing = Resolution::new(3024, 1964);
    // 1) 真机 SCK 下采样流上报输出像素坐标（max_extent <= out）：直接按 output_res 计算精确面积占比（无 4× 低估）
    let frame0_output_space = compute_dirty_ratio(
        Some(make_dirty_stats(
            true,
            Some(1512.0 * 307.0),
            (1512.0, 755.0),
        )),
        out,
        backing,
    )
    .expect("output-space dirty ratio");
    assert!(
        (frame0_output_space - (307.0 / 982.0)).abs() < 0.002,
        "expected ~31.3% in output space, got {frame0_output_space}"
    );

    // 2) 非 Retina 1:1 流（backing == output）按输出/原生尺寸计算
    let non_retina = compute_dirty_ratio(
        Some(make_dirty_stats(true, Some(151.0 * 98.0), (200.0, 200.0))),
        out,
        out,
    )
    .expect("non-retina ratio");
    assert!(
        (non_retina - 0.01).abs() < 0.002,
        "expected ~1%, got {non_retina}"
    );

    // 3) 若原始脏区坐标超出 output_res（> 1.05×，如旧版系统上报 backing 像素坐标）：回退按 backing 像素空间计算（50%）
    let back_half = compute_dirty_ratio(
        Some(make_dirty_stats(
            true,
            Some(1512.0 * 1964.0),
            (3024.0, 1964.0),
        )),
        out,
        backing,
    )
    .expect("backing half ratio");
    assert!(
        (back_half - 0.5).abs() < 0.01,
        "expected ~50%, got {back_half}"
    );

    // 4) 缺失或无法解析元素返回 None（保守按全帧处理）
    assert_eq!(compute_dirty_ratio(None, out, backing), None);
    assert_eq!(
        compute_dirty_ratio(Some(make_dirty_stats(true, None, (0.0, 0.0))), out, backing),
        None
    );

    // 5) 边界校验：无效 backing（0×0 / 1×1）、放大流（backing < output）与 1.05× 阈值边界绝不反向放大脏区
    let upscaled_out = Resolution::new(1920, 1080);
    let smaller_backing = Resolution::new(1280, 720);
    let (up_ratio, up_rects) = compute_dirty_info(
        Some(make_dirty_stats(
            true,
            Some(400.0 * 200.0),
            (2100.0, 1150.0),
        )),
        upscaled_out,
        smaller_backing,
    );
    assert!(
        up_ratio.is_some_and(|r| (r - (400.0 * 200.0 / (1920.0 * 1080.0))).abs() < 0.002),
        "upscaled stream (backing < output) must never divide by smaller backing, got {up_ratio:?}"
    );
    let _ = up_rects;
    let zero_backing_ratio = compute_dirty_ratio(
        Some(make_dirty_stats(
            true,
            Some(1512.0 * 491.0),
            (1600.0, 500.0),
        )),
        out,
        Resolution::new(0, 0),
    )
    .expect("zero backing fallback");
    assert!((zero_backing_ratio - 0.5).abs() < 0.01);
    let boundary_inside = compute_dirty_ratio(
        Some(make_dirty_stats(
            true,
            Some(1512.0 * 491.0),
            (1512.0 * 1.04, 982.0),
        )),
        out,
        backing,
    )
    .expect("within 1.05x stays output space");
    assert!((boundary_inside - 0.5).abs() < 0.01);
    let boundary_outside = compute_dirty_ratio(
        Some(make_dirty_stats(
            true,
            Some(1512.0 * 1964.0),
            (1512.0 * 1.06, 982.0),
        )),
        out,
        backing,
    )
    .expect("exceeding 1.05x uses larger backing");
    assert!((boundary_outside - 0.5).abs() < 0.01);

    // 5) FrameMailbox 覆写旧帧时合并脏区占比（防止大场景切换帧被后续小闪烁帧覆盖）
    let mb = FrameMailbox::<u64>::new();
    mb.push_frame(FramePayload {
        buffer: 1,
        pts_us: 100,
        dirty_ratio: Some(0.90),
        dirty_rects: None,
        #[cfg(feature = "bench-metrics")]
        callback_us: 100,
    });
    mb.push_frame(FramePayload {
        buffer: 2,
        pts_us: 200,
        dirty_ratio: Some(0.02),
        dirty_rects: None,
        #[cfg(feature = "bench-metrics")]
        callback_us: 200,
    });
    match mb.recv_timeout(Duration::from_millis(20)) {
        Some(FrameEvent::Frame(p)) => {
            assert_eq!(p.buffer, 2);
            assert!(
                p.dirty_ratio.is_some_and(|r| r >= 0.91),
                "expected accumulated dirty_ratio >= 0.91, got {:?}",
                p.dirty_ratio
            );
        }
        _ => panic!("expected frame 2"),
    }
}

#[test]
fn dirty_rect_coordinate_mapping_and_boundary_clipping() {
    let logical = Resolution::new(1512, 982);
    let physical = Resolution::new(3024, 1964);

    // 1) 逻辑坐标 → 物理输出坐标（2× 放大映射）
    assert_eq!(
        map_raw_rect_to_output(120.0, 80.0, 320.0, 180.0, logical, physical),
        Some(Rect::new(240, 160, 400, 200))
    );

    // 2) 物理 backing 坐标 → 逻辑输出坐标（0.5× 下采样，奇数坐标采用保守 floor/ceil 外扩）
    assert_eq!(
        map_raw_rect_to_output(200.0, 400.0, 300.0, 460.0, physical, logical),
        Some(Rect::new(100, 200, 50, 30))
    );
    assert_eq!(
        map_raw_rect_to_output(101.0, 201.0, 111.0, 211.0, physical, logical),
        Some(Rect::new(50, 100, 6, 6))
    );

    // 3) 边界裁剪：负起点、右侧/底部越界截断、完全越界返回 None
    assert_eq!(
        map_raw_rect_to_output(-20.0, -10.0, 80.0, 50.0, logical, logical),
        Some(Rect::new(0, 0, 80, 50))
    );
    assert_eq!(
        map_raw_rect_to_output(1480.0, 960.0, 1600.0, 1050.0, logical, logical),
        Some(Rect::new(1480, 960, 32, 22))
    );
    assert_eq!(
        map_raw_rect_to_output(2000.0, 1200.0, 2100.0, 1300.0, logical, logical),
        None
    );
    assert_eq!(
        map_raw_rect_to_output(-100.0, -100.0, -10.0, -10.0, logical, logical),
        None
    );
    assert_eq!(
        map_raw_rect_to_output(10.0, 10.0, 10.0, 50.0, logical, logical),
        None
    );
    assert_eq!(
        map_raw_rect_to_output(f64::NAN, 0.0, 50.0, 50.0, logical, logical),
        None
    );
}

#[test]
fn dirty_rects_from_dict_maps_backing_coords_and_collapses_over_limit_to_exact_bbox() {
    use objc2_core_foundation::{CGPoint, CGSize};

    let out = Resolution::new(1512, 982);
    let backing = Resolution::new(3024, 1964);

    let sb = make_empty_sample_buffer();
    // SAFETY: sb 有效，create_if_necessary = true 创建样本附件数组与字典。
    let attachments = unsafe { sb.sample_attachments_array(true) }
        .expect("create_if_necessary=true 必须返回 CFArray");
    // SAFETY: count == 1，索引 0 为可变字典。
    let raw_dict = unsafe { attachments.value_at_index(0) };
    let dict_ptr = NonNull::new(raw_dict.cast_mut()).expect("附件字典非空");
    // SAFETY: 附件数组元素为 CFMutableDictionary，存活期受 attachments 保护。
    let dict: &CFMutableDictionary = unsafe { dict_ptr.cast::<CFMutableDictionary>().as_ref() };
    // SAFETY: SCStreamFrameInfoDirtyRects 为系统导出的 &'static NSString。
    let dirty_key: *const c_void =
        unsafe { std::ptr::addr_of!(*SCStreamFrameInfoDirtyRects) }.cast();

    // 1) 输出像素空间脏区（真机 SCK 在 1512×982 / 2816×1824 下直接上报输出像素坐标）：1:1 无损映射，绝不误缩
    let out_strip = [NSValue::new(CGRect::new(
        CGPoint::new(0.0, 448.0),
        CGSize::new(1512.0, 307.0),
    ))];
    let arr_tl = NSArray::from_retained_slice(&out_strip);
    let arr_tl_ptr: *const c_void = Retained::as_ptr(&arr_tl).cast();
    // SAFETY: dict 与 arr_tl_ptr 均为有效 CF/ObjC 对象。
    unsafe { CFMutableDictionary::set_value(Some(dict), dirty_key, arr_tl_ptr) };
    let (ratio_tl, rects_tl) =
        compute_dirty_info(dirty_rect_stats_from_dict(dict.as_ref()), out, backing);
    assert!(
        ratio_tl.is_some_and(|r| (r - (307.0 / 982.0)).abs() < 1e-3),
        "output-space strip ratio must use output denominator, got {ratio_tl:?}"
    );
    assert_eq!(
        rects_tl.as_ref().map(DirtyRectBuf::as_slice),
        Some([Rect::new(0, 448, 1512, 307)].as_slice())
    );

    // 2) 多区域 Retina backing 坐标脏区（max_extent > output_res * 1.05）回退按 backing -> output 比例映射
    let backing_rects = [
        NSValue::new(CGRect::new(
            CGPoint::new(1600.0, 1000.0),
            CGSize::new(400.0, 200.0),
        )),
        NSValue::new(CGRect::new(
            CGPoint::new(200.0, 300.0),
            CGSize::new(100.0, 80.0),
        )),
    ];
    let arr = NSArray::from_retained_slice(&backing_rects);
    let arr_ptr: *const c_void = Retained::as_ptr(&arr).cast();
    // SAFETY: dict 与 arr_ptr 均为有效 CF/ObjC 对象。
    unsafe { CFMutableDictionary::set_value(Some(dict), dirty_key, arr_ptr) };

    let stats = dirty_rect_stats_from_dict(dict.as_ref());
    let (ratio, rects) = compute_dirty_info(stats, out, backing);
    assert!(ratio.is_some_and(|r| r > 0.0 && r < 0.05));
    assert_eq!(
        rects.as_ref().map(DirtyRectBuf::as_slice),
        Some([Rect::new(800, 500, 200, 100), Rect::new(100, 150, 50, 40),].as_slice())
    );

    // 3) 超过 MAX_DIRTY_RECTS (16) 个不重合脏区且远离 (0,0)：必须收敛为精确包围盒，绝不回落 (0,0) 假矩形
    let many_rects: Vec<Retained<NSValue>> = (0..20)
        .map(|i| {
            let x = 800.0 + f64::from(i) * 20.0;
            let y = 600.0 + f64::from(i) * 10.0;
            NSValue::new(CGRect::new(CGPoint::new(x, y), CGSize::new(20.0, 20.0)))
        })
        .collect();
    let many_arr = NSArray::from_retained_slice(&many_rects);
    let many_ptr: *const c_void = Retained::as_ptr(&many_arr).cast();
    // SAFETY: dict 与 many_ptr 均为有效 CF/ObjC 对象。
    unsafe { CFMutableDictionary::set_value(Some(dict), dirty_key, many_ptr) };
    let many_stats = dirty_rect_stats_from_dict(dict.as_ref()).expect("20 rects stats");
    assert!(many_stats.overflowed);
    let (_, collapsed) = compute_dirty_info(Some(many_stats), out, backing);
    // 全部位于 output_res (1512×982) 内：精确包围盒 x in [800, 1200] (w=400), y in [600, 810] (h=210)
    let collapsed = collapsed.expect("over-limit dirty rects must collapse to exact bbox");
    assert_eq!(collapsed.as_slice(), &[Rect::new(800, 600, 400, 210)]);
    assert!(collapsed.as_slice()[0].x > 0 && collapsed.as_slice()[0].y > 0);
}

#[test]
fn frame_mailbox_merges_real_dirty_rects_and_collapses_over_limit_without_losing_first_frame() {
    let mb = FrameMailbox::<u64>::new();

    // 1) 两帧局部不重合脏区覆写合并：首帧与次帧真实脏区均完整保留
    let r1 = Rect::new(120, 140, 80, 60);
    let r2 = Rect::new(900, 520, 160, 100);
    mb.push_frame(FramePayload {
        buffer: 1,
        pts_us: 100,
        dirty_ratio: Some(0.05),
        dirty_rects: Some(DirtyRectBuf::from_single(r1)),
        #[cfg(feature = "bench-metrics")]
        callback_us: 100,
    });
    mb.push_frame(FramePayload {
        buffer: 2,
        pts_us: 200,
        dirty_ratio: Some(0.08),
        dirty_rects: Some(DirtyRectBuf::from_single(r2)),
        #[cfg(feature = "bench-metrics")]
        callback_us: 200,
    });
    match mb.recv_timeout(Duration::from_millis(20)) {
        Some(FrameEvent::Frame(p)) => {
            assert_eq!(p.buffer, 2);
            assert_eq!(
                p.dirty_rects.as_ref().map(DirtyRectBuf::as_slice),
                Some([r1, r2].as_slice())
            );
        }
        _ => panic!("expected merged frame 2"),
    }

    // 2) 两帧合计超过 MAX_DIRTY_RECTS (16) 个远离 (0,0) 的脏区：合并为覆盖两帧全部脏区的精确包围盒
    let mut frame1_buf = DirtyRectBuf::empty();
    for i in 0..10 {
        assert!(frame1_buf.push_unique(Rect::new(300 + i * 20, 200 + i * 10, 15, 15)));
    }
    let mut frame2_buf = DirtyRectBuf::empty();
    for i in 0..10 {
        assert!(frame2_buf.push_unique(Rect::new(600 + i * 20, 400 + i * 10, 25, 20)));
    }
    mb.push_frame(FramePayload {
        buffer: 3,
        pts_us: 300,
        dirty_ratio: Some(0.05),
        dirty_rects: Some(frame1_buf),
        #[cfg(feature = "bench-metrics")]
        callback_us: 300,
    });
    mb.push_frame(FramePayload {
        buffer: 4,
        pts_us: 400,
        dirty_ratio: Some(0.05),
        dirty_rects: Some(frame2_buf),
        #[cfg(feature = "bench-metrics")]
        callback_us: 400,
    });
    match mb.recv_timeout(Duration::from_millis(20)) {
        Some(FrameEvent::Frame(p)) => {
            assert_eq!(p.buffer, 4);
            // min=(300,200), max=(600+9*20+25=805, 400+9*10+20=510) => w=505, h=310
            assert_eq!(
                p.dirty_rects.as_ref().map(DirtyRectBuf::as_slice),
                Some([Rect::new(300, 200, 505, 310)].as_slice())
            );
        }
        _ => panic!("expected collapsed frame 4"),
    }

    // 3) 首帧未知/全屏（None）被次帧局部脏区覆写：保守保留 None（全帧失效，绝不丢失首帧变化）
    mb.push_frame(FramePayload {
        buffer: 5,
        pts_us: 500,
        dirty_ratio: None,
        dirty_rects: None,
        #[cfg(feature = "bench-metrics")]
        callback_us: 500,
    });
    mb.push_frame(FramePayload {
        buffer: 6,
        pts_us: 600,
        dirty_ratio: Some(0.02),
        dirty_rects: Some(DirtyRectBuf::from_single(Rect::new(10, 10, 20, 20))),
        #[cfg(feature = "bench-metrics")]
        callback_us: 600,
    });
    match mb.recv_timeout(Duration::from_millis(20)) {
        Some(FrameEvent::Frame(p)) => {
            assert_eq!(p.buffer, 6);
            assert_eq!(p.dirty_rects, None);
        }
        _ => panic!("expected conservative full-frame fallback on frame 6"),
    }
}

#[test]
fn display_asleep_evaluation_covers_single_multi_clamshell_and_fallback() {
    // 空列表时回退主屏状态。
    assert!(evaluate_displays_asleep(&[], 1, true));
    assert!(!evaluate_displays_asleep(&[], 1, false));

    // 单屏场景。
    assert!(evaluate_displays_asleep(&[(1, true)], 1, true));
    assert!(!evaluate_displays_asleep(&[(1, false)], 1, false));

    // 多屏全休眠。
    assert!(evaluate_displays_asleep(&[(1, true), (2, true)], 1, true));
    // 多屏全亮屏。
    assert!(!evaluate_displays_asleep(
        &[(1, false), (2, false)],
        1,
        false
    ));
    // 合盖/外接屏场景：主屏（外接屏 id=2）亮屏，内建屏休眠 → 未休眠。
    assert!(!evaluate_displays_asleep(
        &[(1, true), (2, false)],
        2,
        false
    ));
    // 主屏休眠、副屏亮屏 → 判定为休眠以触发唤醒主屏。
    assert!(evaluate_displays_asleep(&[(1, true), (2, false)], 1, true));
    // 主屏 ID 不在在线列表中：全部在线屏休眠 → true；至少一屏亮屏 → false。
    assert!(evaluate_displays_asleep(&[(1, true), (2, true)], 99, false));
    assert!(!evaluate_displays_asleep(
        &[(1, false), (2, true)],
        99,
        true
    ));
}

#[test]
fn dict_bool_flag_handles_cfboolean_cfnumber_missing_and_wrong_type() {
    // SAFETY: 创建空 CFMutableDictionary（使用标准 CFType 回调），返回 +1 所有权。
    let dict = unsafe {
        CFMutableDictionary::new(
            None,
            0,
            &kCFTypeDictionaryKeyCallBacks,
            &kCFTypeDictionaryValueCallBacks,
        )
    }
    .expect("CFMutableDictionary::new 应成功");

    let key_name = "CGSSessionScreenIsLocked";
    // 1. 键缺失 → false。
    assert!(!dict_bool_flag(dict.as_ref(), key_name));

    let key = CFString::from_str(key_name);
    let key_ptr: *const c_void = CFRetained::as_ptr(&key).as_ptr().cast();

    // 2. CFBoolean(true / false)。
    let b_true = CFBoolean::new(true);
    // SAFETY: dict、key_ptr、b_true 均为有效 CF 对象。
    unsafe {
        CFMutableDictionary::set_value(
            Some(&dict),
            key_ptr,
            (b_true as *const CFBoolean).cast::<c_void>(),
        );
    }
    assert!(dict_bool_flag(dict.as_ref(), key_name));

    let b_false = CFBoolean::new(false);
    // SAFETY: dict、key_ptr、b_false 均为有效 CF 对象。
    unsafe {
        CFMutableDictionary::set_value(
            Some(&dict),
            key_ptr,
            (b_false as *const CFBoolean).cast::<c_void>(),
        );
    }
    assert!(!dict_bool_flag(dict.as_ref(), key_name));

    // 3. CFNumber(0 / 1 / 42)。
    for (val, expected) in [(0i32, false), (1i32, true), (42i32, true)] {
        let num = CFNumber::new_i32(val);
        // SAFETY: dict、key_ptr、num 均为有效 CF 对象。
        unsafe {
            CFMutableDictionary::set_value(
                Some(&dict),
                key_ptr,
                CFRetained::as_ptr(&num).as_ptr().cast::<c_void>(),
            );
        }
        assert_eq!(dict_bool_flag(dict.as_ref(), key_name), expected);
    }

    // 4. 非布尔/数值类型（CFString）→ false。
    // SAFETY: key_ptr 本身为有效 CFString，验证类型不匹配安全返回 false。
    unsafe {
        CFMutableDictionary::set_value(Some(&dict), key_ptr, key_ptr);
    }
    assert!(!dict_bool_flag(dict.as_ref(), key_name));
}

#[test]
fn sanitize_wake_reason_truncates_and_defaults_safely() {
    assert_eq!(sanitize_wake_reason(""), DEFAULT_WAKE_REASON);
    assert_eq!(sanitize_wake_reason("   \t\n\0  "), DEFAULT_WAKE_REASON);
    assert_eq!(
        sanitize_wake_reason("  RabbitControl\0Wake\nNow  "),
        "RabbitControl Wake Now"
    );

    let long_ascii = "A".repeat(250);
    let truncated_ascii = sanitize_wake_reason(&long_ascii);
    assert_eq!(truncated_ascii.len(), MAX_WAKE_REASON_UTF16_LEN);
    assert!(truncated_ascii.encode_utf16().count() <= MAX_WAKE_REASON_UTF16_LEN);

    // 多字节中文 + 4 字节 emoji 混合，截断必须在合法 UTF-8 字符边界且 UTF-16 长度 ≤ 128。
    let mixed = "唤醒屏幕😀".repeat(40);
    let truncated_mixed = sanitize_wake_reason(&mixed);
    assert!(!truncated_mixed.is_empty());
    assert!(truncated_mixed.encode_utf16().count() <= MAX_WAKE_REASON_UTF16_LEN);
}

#[test]
fn display_wake_assertion_zero_id_drop_is_noop_and_send() {
    fn assert_send<T: Send>() {}
    assert_send::<DisplayWakeAssertion>();

    let mut guard = DisplayWakeAssertion::new(0);
    assert_eq!(guard.assertion_id, 0);
    // 显式置零与 Drop 均应为空操作，不调用 IOPMAssertionRelease。
    guard.assertion_id = 0;
    drop(guard);
}

#[test]
fn repeated_display_sleep_and_screen_lock_queries_do_not_crash_or_leak() {
    for _ in 0..100 {
        let _ = is_display_asleep(None);
        let _ = is_display_asleep(Some(main_display_id()));
        let _ = is_screen_locked();
    }
}

// PTS 节拍过滤（should_emit_pts）已被整段删除：真机实测 SCK 60fps 内容的
// 到达节拍是 8.33/16.67ms 交替，按「距上一放行帧」累计间隔判定会把节拍
// 拉长到 25ms 周期（采集 48fps）。多余供给交给调度器预算门处理，见
// 上方 `HandlerIvars` 的文档注释。

#[test]
fn compute_display_scale_derives_retina_and_non_retina_scales() {
    assert!((compute_display_scale(3024, 1512) - 2.0).abs() < f32::EPSILON);
    assert!((compute_display_scale(3840, 1920) - 2.0).abs() < f32::EPSILON);
    assert!((compute_display_scale(1920, 1920) - 1.0).abs() < f32::EPSILON);
    assert!((compute_display_scale(1920, 0) - 1.0).abs() < f32::EPSILON);
    assert!((compute_display_scale(1280, 1920) - 1.0).abs() < f32::EPSILON);
}

#[test]
fn virtual_display_refresh_modes_advertise_60_and_120_and_validate_requested() {
    assert_eq!(
        privacy_and_virtual::virtual_display_refresh_modes(None),
        vec![60.0, 120.0]
    );
    assert_eq!(
        privacy_and_virtual::virtual_display_refresh_modes(Some(60.0)),
        vec![60.0, 120.0]
    );
    assert_eq!(
        privacy_and_virtual::virtual_display_refresh_modes(Some(120.0)),
        vec![120.0, 60.0]
    );
    assert_eq!(
        privacy_and_virtual::virtual_display_refresh_modes(Some(144.0)),
        vec![144.0, 60.0]
    );
    assert_eq!(
        privacy_and_virtual::virtual_display_refresh_modes(Some(0.0)),
        vec![60.0, 120.0]
    );
    assert_eq!(
        privacy_and_virtual::virtual_display_refresh_modes(Some(f64::NAN)),
        vec![60.0, 120.0]
    );
    assert_eq!(
        privacy_and_virtual::virtual_display_refresh_modes(Some(500.0)),
        vec![60.0, 120.0]
    );
}

#[test]
fn cursor_probe_helpers_unpremultiply_scale_hotspot_and_hash() {
    let mut pixels = [0u8, 0, 0, 0, 64, 128, 32, 128, 10, 20, 30, 255];
    unpremultiply_bgra_in_place(&mut pixels);
    assert_eq!(&pixels[0..4], &[0, 0, 0, 0]);
    assert_eq!(&pixels[4..8], &[128, 255, 64, 128]);
    assert_eq!(&pixels[8..12], &[10, 20, 30, 255]);

    assert_eq!(scale_hotspot_to_pixels(4.0, 24.0, 48), 8);
    assert_eq!(scale_hotspot_to_pixels(-5.0, 24.0, 48), 0);
    assert_eq!(scale_hotspot_to_pixels(99.0, 24.0, 48), 47);

    let id1 = fnv1a_cursor_shape_id(2, 1, 0, 0, 200, &[1, 2, 3, 255, 4, 5, 6, 255]);
    let id2 = fnv1a_cursor_shape_id(2, 1, 1, 0, 200, &[1, 2, 3, 255, 4, 5, 6, 255]);
    let id3 = fnv1a_cursor_shape_id(2, 1, 0, 0, 100, &[1, 2, 3, 255, 4, 5, 6, 255]);
    assert_ne!(id1, 0);
    assert_ne!(id1, id2);
    assert_ne!(
        id1, id3,
        "different scale_pct must produce distinct cursor shape_id"
    );
    assert_eq!(
        id1,
        fnv1a_cursor_shape_id(2, 1, 0, 0, 200, &[1, 2, 3, 255, 4, 5, 6, 255])
    );

    // Terminal.app Retina I-Beam (9x18 pt, 18x36 px) -> exact 18x36 @ scale_pct=200.
    assert_eq!(
        compute_cursor_target_dims_and_scale(9.0, 18.0, 18, 36),
        Some((18, 36, 200))
    );
    // System Arrow with 5x rep (28x40 pt, 140x200 px) -> normalized 2x (56x80 @ scale_pct=200).
    assert_eq!(
        compute_cursor_target_dims_and_scale(28.0, 40.0, 140, 200),
        Some((56, 80, 200))
    );
    // Standard 1x cursor (24x24 pt, 24x24 px) -> 24x24 @ scale_pct=100.
    assert_eq!(
        compute_cursor_target_dims_and_scale(24.0, 24.0, 24, 24),
        Some((24, 24, 100))
    );
    // Oversized cursor exceeding MAX_CURSOR_DIM clamps proportionally and recalculates scale_pct.
    assert_eq!(
        compute_cursor_target_dims_and_scale(300.0, 300.0, 600, 600),
        Some((512, 512, 171))
    );
    assert_eq!(
        compute_cursor_target_dims_and_scale(0.0, 18.0, 18, 36),
        None
    );
    assert_eq!(compute_cursor_target_dims_and_scale(9.0, 18.0, 0, 36), None);
    assert_eq!(compute_cursor_target_dims_and_scale(1e308, 1.0, 2, 2), None);
    assert_eq!(
        compute_cursor_target_dims_and_scale(5000.0, 18.0, 18, 36),
        None
    );

    assert!(!has_visible_alpha(&[0, 0, 0, 0, 255, 255, 255, 0]));
    assert!(has_visible_alpha(&[0, 0, 0, 0, 10, 20, 30, 1]));
    let transparent = finalize_cursor_info(2, 1, 0, 0, 200, vec![0; 8]);
    assert!(!transparent.visible);
    assert_eq!(transparent.shape_id, 0);
    assert_eq!(transparent.scale_pct, 0);
    assert!(transparent.bgra.is_empty());

    let opaque = finalize_cursor_info(1, 1, 0, 0, 200, vec![10, 20, 30, 255]);
    assert!(opaque.visible);
    assert_ne!(opaque.shape_id, 0);
    assert_eq!(opaque.scale_pct, 200);
    assert_eq!(opaque.bgra.len(), 4);

    // 1) Even if deprecated CGCursorIsVisible() reports false (0), a non-transparent NSCursor
    //    bitmap must stay visible=true instead of hiding the remote cursor.
    let kept_visible = resolve_cursor_visibility(false, Some(opaque.clone()))
        .expect("non-transparent NSCursor must override cg_visible=false");
    assert!(kept_visible.visible);
    assert_eq!(kept_visible.shape_id, opaque.shape_id);

    // 2) Transparent NSCursor bitmap converges to visible=false regardless of cg_visible.
    let kept_transparent = resolve_cursor_visibility(true, Some(transparent))
        .expect("transparent bitmap resolves to hidden");
    assert!(!kept_transparent.visible);
    assert_eq!(kept_transparent.shape_id, 0);

    // 3) Both NSCursor empty (None) and cg_visible=false -> hidden; cg_visible=true -> None.
    let null_and_hidden = resolve_cursor_visibility(false, None)
        .expect("cg_visible=false with empty NSCursor resolves to hidden");
    assert!(!null_and_hidden.visible);
    assert_eq!(null_and_hidden.shape_id, 0);
    assert!(resolve_cursor_visibility(true, None).is_none());

    if let Some(info) = poll_host_cursor_shape() {
        if info.visible {
            assert_ne!(info.shape_id, 0);
            assert!(has_visible_alpha(&info.bgra));
            assert!(info.width > 0 && info.height > 0);
            assert_eq!(
                info.bgra.len(),
                (info.width as usize) * (info.height as usize) * 4
            );
        } else {
            assert_eq!(info.shape_id, 0);
            assert!(info.bgra.is_empty());
        }
    }
    const _: () = assert!(SCK_SURFACE_POOL_DEPTH >= 8);
}

#[test]
fn cursor_probe_gate_prevents_queue_pileup_enforces_backoff_and_releases_on_drop_or_panic() {
    // 1) 超时预算与退避冷却常量满足安全约束（短超时防停机卡死、至少 1s 无主循环退避）。
    const _: () = {
        assert!(CURSOR_PROBE_WAIT_TIMEOUT.as_millis() >= 100);
        assert!(CURSOR_PROBE_WAIT_TIMEOUT.as_millis() <= 150);
        assert!(CURSOR_PROBE_TIMEOUT_BACKOFF_MS >= 1_000);
    };

    let gate = CursorProbeGate::new(1_000);
    assert!(!gate.is_in_flight());

    // 2) 正常获取与 RAII Drop 释放；持有期间严禁二次派发。
    {
        let _permit = gate.try_acquire(10).expect("首次获取许可应成功");
        assert!(gate.is_in_flight());
        assert_eq!(
            gate.try_acquire(20).unwrap_err(),
            CursorProbeSkipReason::InFlight
        );
    }
    assert!(!gate.is_in_flight());
    let permit_after_drop = gate.try_acquire(30).expect("Drop 后应立刻恢复可获取");
    drop(permit_after_drop);

    // 3) 即使持锁/回调路径发生 panic，Drop 守卫也必须释放 in_flight，避免永久卡死。
    let panic_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _permit = gate.try_acquire(40).expect("panic 前获取许可应成功");
        assert!(gate.is_in_flight());
        panic!("simulated cursor probe panic");
    }));
    assert!(panic_res.is_err());
    assert!(
        !gate.is_in_flight(),
        "panic unwind 后 CursorProbePermit::drop 必须释放 in_flight"
    );

    // 4) 模拟无主循环/主线程卡顿：派发后等待超时 -> 冷却期拒绝 -> 冷却到期但旧任务仍在途仍拒绝 -> 主线程消费后恢复。
    let stuck_permit = gate.try_acquire(100).expect("T=100 派发首任务");
    // T=220 等待超时，记录退避至 T=1220；此时 stuck_permit 仍在主队列未执行。
    gate.record_timeout(220);
    assert!(gate.is_in_flight());

    // 冷却期内每 40ms 轮询均返回 Backoff，绝不堆积主队列。
    assert_eq!(
        gate.try_acquire(260).unwrap_err(),
        CursorProbeSkipReason::Backoff
    );
    assert_eq!(
        gate.try_acquire(1_219).unwrap_err(),
        CursorProbeSkipReason::Backoff
    );

    // T=1220 冷却到期，但主队列仍未执行完 stuck_permit -> 仍被 InFlight 拦住，零重复派发。
    assert_eq!(
        gate.try_acquire(1_220).unwrap_err(),
        CursorProbeSkipReason::InFlight
    );

    // 主线程终于恢复并执行完旧任务：record_success() + Drop(stuck_permit)。
    gate.record_success();
    drop(stuck_permit);
    assert!(!gate.is_in_flight());

    // 恢复后立即允许新一轮探测。
    let recovered = gate.try_acquire(1_221).expect("主线程恢复后应立刻放行");
    drop(recovered);

    // 5) 冷却期内（且无在途任务）不会抢占 in_flight，record_timeout 单调推进不倒退。
    gate.record_timeout(2_000); // backoff_until = 3000
    gate.record_timeout(1_500); // 更早时间戳不得拉回 backoff_until
    assert_eq!(
        gate.try_acquire(2_999).unwrap_err(),
        CursorProbeSkipReason::Backoff
    );
    assert!(!gate.is_in_flight(), "Backoff 跳过不得误置 in_flight");
    let after_backoff = gate.try_acquire(3_000).expect("到达退避截止时间后应放行");
    drop(after_backoff);

    // 6) record_success 在冷却期内可提前解除退避。
    gate.record_timeout(4_000);
    assert_eq!(
        gate.try_acquire(4_100).unwrap_err(),
        CursorProbeSkipReason::Backoff
    );
    gate.record_success();
    let early_ok = gate
        .try_acquire(4_100)
        .expect("record_success 后应立即清除退避");
    drop(early_ok);
}

#[test]
fn cursor_probe_gate_enforces_single_in_flight_under_concurrent_threads() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let gate = Arc::new(CursorProbeGate::new(1_000));
    let active = Arc::new(AtomicUsize::new(0));
    let max_active = Arc::new(AtomicUsize::new(0));
    let acquired = Arc::new(AtomicUsize::new(0));

    let mut handles = Vec::new();
    for _ in 0..8 {
        let gate = Arc::clone(&gate);
        let active = Arc::clone(&active);
        let max_active = Arc::clone(&max_active);
        let acquired = Arc::clone(&acquired);
        handles.push(std::thread::spawn(move || {
            for i in 0..500u64 {
                if let Ok(_permit) = gate.try_acquire(i) {
                    let cur = active.fetch_add(1, Ordering::AcqRel) + 1;
                    max_active.fetch_max(cur, Ordering::AcqRel);
                    acquired.fetch_add(1, Ordering::Relaxed);
                    std::thread::yield_now();
                    active.fetch_sub(1, Ordering::AcqRel);
                }
            }
        }));
    }
    for h in handles {
        h.join().expect("worker thread must not panic");
    }
    assert!(acquired.load(Ordering::Relaxed) > 0);
    assert_eq!(
        max_active.load(Ordering::Acquire),
        1,
        "任意时刻最多只允许 1 个在途探测许可"
    );
    assert!(!gate.is_in_flight());
}

#[test]
fn still_snapshot_source_converts_bgra_and_nv12_bt709_to_rgba8() {
    use objc2_core_video::{
        kCVPixelFormatType_32BGRA, kCVReturnSuccess, CVPixelBuffer, CVPixelBufferCreate,
        CVPixelBufferGetBaseAddress, CVPixelBufferGetBaseAddressOfPlane,
        CVPixelBufferGetBytesPerRow, CVPixelBufferGetBytesPerRowOfPlane,
        CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress,
    };
    use rc_capture::StillSnapshotSource;

    // 1) 纯逻辑：BGRA8 -> RGBA8 通道交换与步幅裁剪
    let bgra_src = [10u8, 20, 30, 255, 40, 50, 60, 255, 99, 99, 99, 99];
    let rgba = still_snapshot::bgra_to_rgba8(&bgra_src, 2, 1, 12).expect("bgra_to_rgba8");
    assert_eq!(rgba, vec![30, 20, 10, 255, 60, 50, 40, 255]);

    // 2) 纯逻辑：NV12 BT.709 video-range 黑/白像素精确还原
    let y_plane = [16u8, 235, 16, 235];
    let uv_plane = [128u8, 128];
    let rgba_nv12 =
        still_snapshot::nv12_bt709_to_rgba8(&y_plane, 2, &uv_plane, 2, 1, 1, 2, 2, false)
            .expect("nv12 video range");
    assert_eq!(&rgba_nv12[0..4], &[0, 0, 0, 255]);
    assert_eq!(&rgba_nv12[4..8], &[255, 255, 255, 255]);

    // 3) 真实 CVPixelBuffer ('420v') 经 SckStillSnapshotSource 转换
    let source = SckStillSnapshotSource::new();
    assert!(source.snapshot_still_frame().is_none());

    let mut pb_nv12: *mut CVPixelBuffer = std::ptr::null_mut();
    // SAFETY: 出参指针合法，创建 4x4 '420v' 缓冲用于测试转码。
    let rv = unsafe {
        CVPixelBufferCreate(
            None,
            4,
            4,
            PIXEL_FORMAT_420V,
            None,
            NonNull::from(&mut pb_nv12),
        )
    };
    assert_eq!(rv, kCVReturnSuccess);
    // SAFETY: 创建成功返回 +1 所有权。
    let pb_nv12 = unsafe { CFRetained::from_raw(NonNull::new(pb_nv12).unwrap()) };
    // SAFETY: 锁定并写入测试 Y/UV 平面，随后配对解锁。
    unsafe {
        assert_eq!(
            CVPixelBufferLockBaseAddress(&pb_nv12, CVPixelBufferLockFlags::empty()),
            kCVReturnSuccess
        );
        let y_ptr = CVPixelBufferGetBaseAddressOfPlane(&pb_nv12, 0) as *mut u8;
        let y_stride = CVPixelBufferGetBytesPerRowOfPlane(&pb_nv12, 0);
        for row in 0..4 {
            std::ptr::write_bytes(y_ptr.add(row * y_stride), 235, 4);
        }
        let uv_ptr = CVPixelBufferGetBaseAddressOfPlane(&pb_nv12, 1) as *mut u8;
        let uv_stride = CVPixelBufferGetBytesPerRowOfPlane(&pb_nv12, 1);
        for row in 0..2 {
            std::ptr::write_bytes(uv_ptr.add(row * uv_stride), 128, 4);
        }
        assert_eq!(
            CVPixelBufferUnlockBaseAddress(&pb_nv12, CVPixelBufferLockFlags::empty()),
            kCVReturnSuccess
        );
    }

    source.update(Arc::new(PixelBufferHandle(pb_nv12)));
    let frame = source
        .snapshot_still_frame()
        .expect("NV12 静帧快照必须成功");
    assert_eq!(frame.format, rc_types::PixelFormat::Rgba8);
    assert_eq!((frame.width, frame.height, frame.stride), (4, 4, 16));
    assert_eq!(&frame.data[0..4], &[255, 255, 255, 255]);

    // 4) 真实 CVPixelBuffer ('BGRA') 转换并清空
    let mut pb_bgra: *mut CVPixelBuffer = std::ptr::null_mut();
    // SAFETY: 出参指针合法，创建 2x2 'BGRA' 缓冲用于测试转码。
    let rv2 = unsafe {
        CVPixelBufferCreate(
            None,
            2,
            2,
            kCVPixelFormatType_32BGRA,
            None,
            NonNull::from(&mut pb_bgra),
        )
    };
    assert_eq!(rv2, kCVReturnSuccess);
    // SAFETY: 创建成功返回 +1 所有权。
    let pb_bgra = unsafe { CFRetained::from_raw(NonNull::new(pb_bgra).unwrap()) };
    // SAFETY: 锁定写入 BGRA=[12, 34, 56, 255]，随后配对解锁。
    unsafe {
        assert_eq!(
            CVPixelBufferLockBaseAddress(&pb_bgra, CVPixelBufferLockFlags::empty()),
            kCVReturnSuccess
        );
        let ptr = CVPixelBufferGetBaseAddress(&pb_bgra) as *mut u8;
        let stride = CVPixelBufferGetBytesPerRow(&pb_bgra);
        for row in 0..2 {
            for col in 0..2 {
                let px = ptr.add(row * stride + col * 4);
                *px.add(0) = 12;
                *px.add(1) = 34;
                *px.add(2) = 56;
                *px.add(3) = 255;
            }
        }
        assert_eq!(
            CVPixelBufferUnlockBaseAddress(&pb_bgra, CVPixelBufferLockFlags::empty()),
            kCVReturnSuccess
        );
    }
    source.update(Arc::new(PixelBufferHandle(pb_bgra)));
    let frame_bgra = source
        .snapshot_still_frame()
        .expect("BGRA 静帧快照必须成功");
    assert_eq!(frame_bgra.format, rc_types::PixelFormat::Rgba8);
    assert_eq!(&frame_bgra.data[0..4], &[56, 34, 12, 255]);

    source.clear();
    assert!(source.snapshot_still_frame().is_none());
}

#[test]
fn neon_nv12_and_bgra_match_bt709_float_reference_across_aligned_and_tail_widths() {
    fn ref_nv12_pixel(y: u8, u: u8, v: u8, full_range: bool) -> [u8; 4] {
        const Y_VIDEO_SCALE: f32 = 255.0 / 219.0;
        const UV_VIDEO_SCALE: f32 = 255.0 / 224.0;
        let y_val = f32::from(y);
        let u_val = f32::from(u);
        let v_val = f32::from(v);
        let (yy, cb, cr) = if full_range {
            (y_val, u_val - 128.0, v_val - 128.0)
        } else {
            (
                (y_val - 16.0) * Y_VIDEO_SCALE,
                (u_val - 128.0) * UV_VIDEO_SCALE,
                (v_val - 128.0) * UV_VIDEO_SCALE,
            )
        };
        [
            (yy + 1.5748 * cr).round().clamp(0.0, 255.0) as u8,
            (yy - 0.1873 * cb - 0.4681 * cr).round().clamp(0.0, 255.0) as u8,
            (yy + 1.8556 * cb).round().clamp(0.0, 255.0) as u8,
            255,
        ]
    }

    // 覆盖 16 像素对齐宽度与各种奇偶/非对齐尾部宽度（含 stride 填充与极值 Y/U/V）
    for &(w, h) in &[
        (1usize, 1usize),
        (15, 3),
        (16, 2),
        (17, 3),
        (31, 4),
        (32, 4),
        (67, 5),
    ] {
        let uv_w = w.div_ceil(2);
        let uv_h = h.div_ceil(2);
        let y_stride = w + 7;
        let uv_stride = uv_w * 2 + 6;
        let mut y_plane = vec![0u8; y_stride * h];
        let mut uv_plane = vec![0u8; uv_stride * uv_h];
        for r in 0..h {
            for c in 0..w {
                y_plane[r * y_stride + c] = ((r * 53 + c * 17) & 0xFF) as u8;
            }
        }
        for r in 0..uv_h {
            for c in 0..uv_w {
                uv_plane[r * uv_stride + c * 2] = ((r * 37 + c * 29 + 11) & 0xFF) as u8;
                uv_plane[r * uv_stride + c * 2 + 1] = ((r * 71 + c * 43 + 97) & 0xFF) as u8;
            }
        }
        for full_range in [false, true] {
            let got = still_snapshot::nv12_bt709_to_rgba8(
                &y_plane, y_stride, &uv_plane, uv_stride, uv_w, uv_h, w, h, full_range,
            )
            .expect("nv12 conversion must succeed");
            assert_eq!(got.len(), w * h * 4);
            for r in 0..h {
                for c in 0..w {
                    let y = y_plane[r * y_stride + c];
                    let uv_y = (r / 2).min(uv_h - 1);
                    let uv_x = (c / 2).min(uv_w - 1) * 2;
                    let u = uv_plane[uv_y * uv_stride + uv_x];
                    let v = uv_plane[uv_y * uv_stride + uv_x + 1];
                    let expected = ref_nv12_pixel(y, u, v, full_range);
                    let off = (r * w + c) * 4;
                    for ch in 0..4 {
                        let diff = got[off + ch].abs_diff(expected[ch]);
                        assert!(
                            diff <= 1,
                            "w={w} h={h} full={full_range} ({c},{r}) ch={ch}: got={} expected={} (y={y},u={u},v={v})",
                            got[off + ch],
                            expected[ch]
                        );
                    }
                }
            }
        }

        // 同步校验 BGRA -> RGBA NEON + 标量尾部完全字节一致
        let bgra_stride = w * 4 + 12;
        let mut bgra = vec![0u8; bgra_stride * h];
        for r in 0..h {
            for c in 0..w {
                let off = r * bgra_stride + c * 4;
                bgra[off] = ((c * 13 + r) & 0xFF) as u8;
                bgra[off + 1] = ((c * 29 + r * 3) & 0xFF) as u8;
                bgra[off + 2] = ((c * 47 + r * 7) & 0xFF) as u8;
                bgra[off + 3] = 200;
            }
        }
        let rgba = still_snapshot::bgra_to_rgba8(&bgra, w, h, bgra_stride)
            .expect("bgra_to_rgba8 must succeed");
        assert_eq!(rgba.len(), w * h * 4);
        for r in 0..h {
            for c in 0..w {
                let soff = r * bgra_stride + c * 4;
                let doff = (r * w + c) * 4;
                assert_eq!(
                    &rgba[doff..doff + 4],
                    &[bgra[soff + 2], bgra[soff + 1], bgra[soff], bgra[soff + 3]]
                );
            }
        }
    }

    // 补充边界 1：紧密步幅（y_stride == w, uv_stride == uv_w*2, bgra_stride == w*4）+ uv_width < width/2 截断尾部
    for &(w, h, uv_w) in &[(32usize, 2usize, 16usize), (33, 3, 8), (40, 2, 7)] {
        let uv_h = h.div_ceil(2);
        let y_plane: Vec<u8> = (0..w * h).map(|i| ((i * 23 + 7) & 0xFF) as u8).collect();
        let uv_plane: Vec<u8> = (0..uv_w * 2 * uv_h)
            .map(|i| ((i * 41 + 19) & 0xFF) as u8)
            .collect();
        for full_range in [false, true] {
            let got = still_snapshot::nv12_bt709_to_rgba8(
                &y_plane,
                w,
                &uv_plane,
                uv_w * 2,
                uv_w,
                uv_h,
                w,
                h,
                full_range,
            )
            .expect("tight-stride / narrow-uv nv12 conversion");
            for r in 0..h {
                for c in 0..w {
                    let y = y_plane[r * w + c];
                    let uv_y = (r / 2).min(uv_h - 1);
                    let uv_x = (c / 2).min(uv_w - 1) * 2;
                    let expected = ref_nv12_pixel(
                        y,
                        uv_plane[uv_y * uv_w * 2 + uv_x],
                        uv_plane[uv_y * uv_w * 2 + uv_x + 1],
                        full_range,
                    );
                    let off = (r * w + c) * 4;
                    for ch in 0..4 {
                        assert!(got[off + ch].abs_diff(expected[ch]) <= 1);
                    }
                }
            }
        }
        let tight_bgra: Vec<u8> = (0..w * h * 4).map(|i| (i & 0xFF) as u8).collect();
        let tight_rgba =
            still_snapshot::bgra_to_rgba8(&tight_bgra, w, h, w * 4).expect("tight bgra");
        for i in 0..w * h {
            let o = i * 4;
            assert_eq!(
                &tight_rgba[o..o + 4],
                &[
                    tight_bgra[o + 2],
                    tight_bgra[o + 1],
                    tight_bgra[o],
                    tight_bgra[o + 3]
                ]
            );
        }
    }

    // 补充边界 2：极值饱和角点网格（0/16/128/235/255 × 0/16/128/240/255 × 0/16/128/240/255）
    // 同步校验 NEON 16 像素快路径与 Q10 标量公式逐字节一致（diff == 0）且距 BT.709 浮点 <= 1 LSB。
    let ys = [0u8, 16, 128, 235, 255];
    let uvs = [0u8, 16, 128, 240, 255];
    let mut corner_y = Vec::new();
    let mut corner_uv = Vec::new();
    for &y in &ys {
        for &u in &uvs {
            for &v in &uvs {
                // 每组写入 2 个相同亮度像素共享 1 对 UV，组成 250 像素（覆盖 15×16 NEON 块 + 10 像素标量尾部）
                corner_y.push(y);
                corner_y.push(y);
                corner_uv.push(u);
                corner_uv.push(v);
            }
        }
    }
    let cw = corner_y.len();
    let cuv_w = corner_uv.len() / 2;
    for full_range in [false, true] {
        let got = still_snapshot::nv12_bt709_to_rgba8(
            &corner_y,
            cw,
            &corner_uv,
            cuv_w * 2,
            cuv_w,
            1,
            cw,
            1,
            full_range,
        )
        .expect("corner grid");
        let (y_bias, cy, cr_r, cb_g, cr_g, cb_b) = if full_range {
            (0i32, 1024, 1613, -192, -479, 1900)
        } else {
            (16i32, 1192, 1836, -218, -546, 2163)
        };
        for c in 0..cw {
            let y = corner_y[c];
            let u = corner_uv[(c / 2) * 2];
            let v = corner_uv[(c / 2) * 2 + 1];
            let yy = (i32::from(y) - y_bias) * cy;
            let cb = i32::from(u) - 128;
            let cr = i32::from(v) - 128;
            let q10_exact = [
                ((yy + cr * cr_r + 512) >> 10).clamp(0, 255) as u8,
                ((yy + cb * cb_g + cr * cr_g + 512) >> 10).clamp(0, 255) as u8,
                ((yy + cb * cb_b + 512) >> 10).clamp(0, 255) as u8,
                255,
            ];
            let off = c * 4;
            assert_eq!(
                &got[off..off + 4],
                &q10_exact,
                "NEON and Q10 scalar must be bit-exact at full={full_range} y={y} u={u} v={v}"
            );
            let fref = ref_nv12_pixel(y, u, v, full_range);
            for ch in 0..4 {
                assert!(got[off + ch].abs_diff(fref[ch]) <= 1);
            }
        }
    }
}

#[test]
fn lock_screen_with_symbol_fails_closed_when_framework_or_symbol_missing() {
    let missing_fw = c"/System/Library/PrivateFrameworks/__RC_NONEXISTENT_FW__.framework/x";
    let missing_sym = c"__RC_NONEXISTENT_LOCK_SYMBOL__";
    let login_fw = c"/System/Library/PrivateFrameworks/login.framework/Versions/Current/login";

    // SAFETY: 目标框架与符号均不存在，仅验证 `dlopen`/`dlsym` 失败路径返回 false 且配对 `dlclose`。
    unsafe {
        assert!(!super::display_power::lock_screen_with_symbol(
            missing_fw,
            missing_sym
        ));
        assert!(!super::display_power::lock_screen_with_symbol(
            login_fw,
            missing_sym
        ));
    }
}

#[test]
fn sanitize_online_display_bounds_filters_null_and_sub_2x2_displays() {
    assert_eq!(
        privacy_and_virtual::sanitize_online_display_bounds(0, 1920.0, 1080.0),
        None
    );
    assert_eq!(
        privacy_and_virtual::sanitize_online_display_bounds(1, 0.0, 0.0),
        None
    );
    assert_eq!(
        privacy_and_virtual::sanitize_online_display_bounds(1, 1.9, 1080.0),
        None
    );
    assert_eq!(
        privacy_and_virtual::sanitize_online_display_bounds(1, f64::NAN, 1080.0),
        None
    );
    assert_eq!(
        privacy_and_virtual::sanitize_online_display_bounds(1, 1920.0, f64::INFINITY),
        None
    );
    assert_eq!(
        privacy_and_virtual::sanitize_online_display_bounds(42, 1921.0, 1081.0),
        Some((1920, 1080))
    );
    assert_eq!(
        privacy_and_virtual::sanitize_online_display_bounds(42, 2560.0, 1440.0),
        Some((2560, 1440))
    );
}

#[test]
fn headless_zero_display_state_distinguishes_no_display_from_sleep_or_error() {
    // kCGErrorSuccess (0) + 0 online displays + kCGNullDirectDisplay (0) => headless
    assert!(is_headless_zero_display_state(0, 0, 0));
    // CoreGraphics error status must not be mistaken for confirmed headless state
    assert!(!is_headless_zero_display_state(1000, 0, 0));
    // Non-zero main display or non-zero online count => not headless
    assert!(!is_headless_zero_display_state(0, 0, 1));
    assert!(!is_headless_zero_display_state(0, 1, 0));
    assert!(!is_headless_zero_display_state(0, 1, 1));
}

#[test]
fn is_virtual_display_supported_is_pure_read_only_query() {
    // Does not panic or prompt; on modern macOS CoreGraphics exports CGVirtualDisplay*.
    let _ = privacy_and_virtual::is_virtual_display_supported();
}

#[test]
fn select_online_display_ids_distinguishes_sleeping_physical_from_headless() {
    // 1. Awake active list is preserved verbatim (never leaks pending awake-only online entries).
    assert_eq!(
        privacy_and_virtual::select_online_display_ids(Ok(vec![10, 20]), &[(30, true, false)], 10),
        vec![10, 20]
    );

    // 2. Empty active list + sleeping online physical display => returns sleeping non-mirror display
    //    so caller wakes the physical monitor instead of misclassifying as headless.
    assert_eq!(
        privacy_and_virtual::select_online_display_ids(
            Ok(vec![]),
            &[
                (0, true, false),
                (11, true, false),  // sleeping primary physical display -> keep
                (12, true, true),   // sleeping mirror slave -> filter out
                (13, false, false), // non-sleeping not-yet-active display -> filter out
            ],
            11,
        ),
        vec![11]
    );

    // 3. Empty active list + 0 online displays => truly headless Mac returns empty.
    assert_eq!(
        privacy_and_virtual::select_online_display_ids(Ok(vec![]), &[], 0),
        Vec::<u32>::new()
    );

    // 4. Active query error falls back to non-mirror online displays, then main_id != 0, else empty.
    assert_eq!(
        privacy_and_virtual::select_online_display_ids(
            Err(()),
            &[(21, false, false), (22, false, true)],
            21,
        ),
        vec![21]
    );
    assert_eq!(
        privacy_and_virtual::select_online_display_ids(Err(()), &[], 99),
        vec![99]
    );
    assert_eq!(
        privacy_and_virtual::select_online_display_ids(Err(()), &[], 0),
        Vec::<u32>::new()
    );
}
