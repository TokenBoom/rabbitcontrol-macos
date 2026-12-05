use super::*;

/// 修复卡 C-1：重锚信号后钟读数归零附近（新纪元从 ≈0 重新起算），
/// 且小于重锚前的旧纪元读数——证明重锚真的发生（旧实现锚死进程启动
/// t0 从不重锚，读数只增不减，约 71.6 分钟后冻结 u32::MAX，看门狗/
/// 探测/退避全部停摆）。
#[test]
fn clock_reanchor_resets_epoch_near_zero() {
    let (clock, anchor) = reanchorable_clock(Instant::now());
    std::thread::sleep(Duration::from_millis(50));
    let before = clock();
    assert!(
        before >= 40_000,
        "重锚前旧纪元读数应 ≈50ms，实际 {before}µs"
    );
    *anchor.lock().expect("会话钟锚点锁") = Instant::now();
    let after = clock();
    assert!(
        after < before,
        "重锚后读数必须回到旧纪元读数之前（{after} ≥ {before}）"
    );
    assert!(
        after < 50_000,
        "重锚后读数应归零附近（<50ms），实际 {after}µs"
    );
}

/// 修复卡 C-3：fps 分母 = 首帧时刻 → 收口时刻的窗长（不含建连死区）；
/// 无首帧退回请求时长（零上屏时报告字段不退化，含饱和语义）。
#[test]
fn measurement_duration_starts_at_first_frame() {
    // 首帧在 2s 前、刚刚收口 → 窗长 ≈2s（容忍 ±100ms 调度抖动）。
    let first = Instant::now() - Duration::from_secs(2);
    let close = Instant::now();
    let d = measurement_duration_us(Some(first), close, Duration::from_secs(8));
    assert!(
        (1_900_000..=2_100_000).contains(&d),
        "首帧起算的窗长应 ≈2s，实际 {d}µs"
    );
    // 无首帧 → 请求时长原样透传；超 u32 范围时 u64 精确保留不饱和。
    let close = Instant::now();
    assert_eq!(
        measurement_duration_us(None, close, Duration::from_secs(8)),
        8_000_000
    );
    assert_eq!(
        measurement_duration_us(None, close, Duration::from_secs(6_000)),
        6_000_000_000u64,
        "超 71.6min 的请求时长 u64 精确保留不饱和"
    );
}

/// 修复卡 C-3：分子侧剔除排空期上屏帧——presented 晚于窗口收口读数
/// 的帧被剔除；窗口内的帧与无 presented 打点的帧（未结/网络丢失，
/// 本就不进 fps 分子）保留。
#[test]
fn drain_frames_are_dropped_from_observations() {
    let frame = |presented: Option<u32>| FrameObservation {
        seq: rc_types::FrameSeq(0),
        outcome: None,
        captured_us: 0,
        encode_done_us: 0,
        received_us: None,
        decoded_us: None,
        presented_us: presented,
    };
    let mut frames = vec![
        frame(Some(100)),   // 窗口内上屏帧
        frame(Some(5_000)), // 恰在收口读数上（边界含）
        frame(Some(5_001)), // 排空期上屏帧：剔除
        frame(None),        // 未结/丢失帧：保留
    ];
    drop_drain_frames(&mut frames, 5_000);
    assert_eq!(frames.len(), 3, "只剔除排空期上屏帧");
    assert_eq!(frames[0].presented_us, Some(100));
    assert_eq!(frames[1].presented_us, Some(5_000));
    assert_eq!(frames[2].presented_us, None);
}

/// L1 回归：
/// 1) `ClientSession::tick` 内部已泵剪贴板（驱动循环不再冗余调用 `pump_clipboard`）；
/// 2) `on_reconnect_clipboard` 在 `Resumed`/`Rebuilt` 时调用 `reset_clipboard_epoch()`，
///    保留累计 `ClipboardStats` 且时钟归零后可继续发送新剪贴板内容。
#[test]
fn reconnect_clipboard_resets_epoch_and_preserves_stats() {
    use rc_session::proto::{AuthStatus, ControlMessage, HostFlags, Welcome};
    use rc_session::testkit::{MockTransport, SharedFakeClipboard};
    use std::sync::atomic::{AtomicU32, Ordering};

    let pcfg = PipelineConfig {
        resolution: rc_types::Resolution::new(64, 64),
        fps: 60,
        bitrate_bps: 8_000_000,
        prefer_hardware: false,
        target_latency_us: 22_000,
        trace_capacity: 64,
        diff: DiffMode::TrustPlatform,
        clock_origin_us: None,
        max_packet_payload: rc_pipeline::MAX_PAYLOAD,
        ..PipelineConfig::default()
    };
    let params = SessionParams {
        width: 64,
        height: 64,
        fps: 60,
        bitrate_bps: 8_000_000,
    };

    let mut transport = MockTransport::new();
    transport.deliver_reliable(&ControlMessage::Welcome(Welcome {
        session_id: 77,
        granted: params,
        auth_status: AuthStatus::Ok,
        host_flags: HostFlags(0),
    }));

    let client_dec = rc_decode::FakeDecoder::new(rc_decode::FakeDecoderConfig {
        resolution: pcfg.resolution,
        ..rc_decode::FakeDecoderConfig::default()
    })
    .expect("fake decoder");
    let client_ren = rc_render::FakeRenderer::new(rc_render::FakeRendererConfig {
        size: (pcfg.resolution.width, pcfg.resolution.height),
        ..rc_render::FakeRendererConfig::default()
    })
    .expect("fake renderer");
    let now_us = Arc::new(AtomicU32::new(4_000_000_000));
    let client_clock: SessionClock = {
        let now_us = Arc::clone(&now_us);
        Arc::new(move || now_us.load(Ordering::Relaxed))
    };
    let mut client = ClientSession::with_parts(
        ClientSessionConfig {
            peer_addr: "127.0.0.1:0".parse().unwrap(),
            mtu: rc_session::DEFAULT_SESSION_MTU,
            requested: params,
            session_id: 77,
            pipeline: pcfg,
            connect_timeout: Duration::from_secs(5),
            handshake_timeout: Duration::from_secs(5),
            capture: Box::new(IdleCapture),
            input_window: rc_input::DEFAULT_WINDOW,
            auth: rc_session::ClientAuthConfig::default(),
        },
        Box::new(transport),
        Box::new(client_dec),
        Box::new(client_ren),
        client_clock,
    )
    .expect("client with_parts");
    client.handshake().expect("client 握手");

    let cb = SharedFakeClipboard::new();
    client.enable_clipboard(Box::new(cb.clone()));

    // 首拍建立基线，随后模拟本机复制，由 tick() 内部泵出（无外部冗余 pump_clipboard）。
    let t = Instant::now();
    client
        .tick(Duration::from_millis(1), t)
        .expect("baseline tick");
    cb.simulate_local_copy(Some("before-reconnect"));
    now_us.store(4_000_100_000, Ordering::Relaxed);
    client
        .tick(Duration::from_millis(1), t)
        .expect("send tick 1");
    assert_eq!(client.clipboard_stats().sent, 1);

    // 模拟重连 Resumed + 时钟纪元归零：统计必须保留且新纪元能继续发送。
    on_reconnect_clipboard(&mut client, &ReconnectOutcome::Resumed);
    assert_eq!(
        client.clipboard_stats().sent,
        1,
        "Resumed 重置纪元不得清零累计 ClipboardStats"
    );
    now_us.store(0, Ordering::Relaxed);
    client
        .tick(Duration::from_millis(1), t)
        .expect("new epoch baseline");
    cb.simulate_local_copy(Some("after-resumed"));
    now_us.store(100_000, Ordering::Relaxed);
    client
        .tick(Duration::from_millis(1), t)
        .expect("send tick 2");
    assert_eq!(client.clipboard_stats().sent, 2);

    // 模拟 Rebuilt：同样保留累计统计。
    on_reconnect_clipboard(&mut client, &ReconnectOutcome::Rebuilt);
    assert_eq!(
        client.clipboard_stats().sent,
        2,
        "Rebuilt 重置纪元不得清零累计 ClipboardStats"
    );
}
