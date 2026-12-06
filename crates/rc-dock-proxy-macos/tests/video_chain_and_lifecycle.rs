//! v0.2.50 回归测试：单窗 FIFO 保链解码队列、IPC `broken_windows` 与冷启动零交错、用户关闭代理回调顺序。

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use rc_client_core::display_ctrl::{WindowKind, WindowTopologyItem, WindowTopologyState};
use rc_dock_proxy_macos::ipc::{
    decode_video_payload, encode_video_frame, generate_auth_token, ChannelQueue,
    DockProxyIpcClient, DockProxyIpcServer, EncodedVideoPacket, IpcClientCallbacks,
    IpcServerCallbacks, PendingBuffer, VideoEnqueueOutcome, CHILD_VIDEO_QUEUE_PER_WINDOW_CAP,
    IPC_FRAME_HEADER_LEN, PENDING_VIDEO_FRAMES_PER_WINDOW, VIDEO_FLAG_KEYFRAME, WIRE_CODEC_HEVC,
};
use rc_dock_proxy_macos::manager::{DockProxyActionSink, DockProxyConfig, DockProxyCoordinator};
use rc_encode::Codec;
use rc_session::WindowEncodedFrame;
use rc_types::{FrameSeq, Timestamp};

fn private_test_sock(tag: &str) -> PathBuf {
    // SAFETY: `getuid()` 无前置条件且线程安全。
    let uid = unsafe { libc::getuid() };
    PathBuf::from(format!(
        "/tmp/rc-d-{uid}/rc-{tag}-{}.sock",
        &uuid::Uuid::new_v4().to_string()[..8]
    ))
}

fn make_pkt(window_id: u32, seq: u64, is_idr: bool) -> EncodedVideoPacket {
    EncodedVideoPacket {
        codec: WIRE_CODEC_HEVC,
        flags: if is_idr { VIDEO_FLAG_KEYFRAME } else { 0 },
        width: 1280,
        height: 720,
        window_id,
        timestamp_us: seq,
        data: vec![0, 0, 0, 1, if is_idr { 0x26 } else { 0x02 }, seq as u8],
    }
}

fn make_window(window_id: u32, stream_id: u8, app_id: &str, title: &str) -> WindowTopologyItem {
    WindowTopologyItem {
        window_id,
        stream_id,
        app_id: app_id.to_string(),
        parent_window_id: None,
        kind: WindowKind::Main,
        state: WindowTopologyState::Normal,
        rel_x: 100,
        rel_y: 100,
        rel_w: 960,
        rel_h: 640,
        scale_factor: 200,
        title: title.to_string(),
        z_order: 1,
        resizable: true,
        is_overlay_preview: false,
        live_icon_hash: None,
        content_inset: None,
    }
}

#[cfg(target_os = "macos")]
#[test]
fn window_decode_queue_preserves_fifo_p_frames_gates_initial_idr_and_recovers_on_overflow() {
    use rc_dock_proxy_macos::{
        EarlyVideoSlot, WindowDecodeQueue, EARLY_VIDEO_QUEUE_CAP, WINDOW_DECODE_QUEUE_CAP,
    };

    assert_eq!(WINDOW_DECODE_QUEUE_CAP, 64);
    assert_eq!(EARLY_VIDEO_QUEUE_CAP, 64);
    let mut q = WindowDecodeQueue::new();

    // 1. 初始 awaiting_idr = true：未收到 IDR 前的 P 帧一律丢弃并触发补发 IDR 请求。
    assert!(q.is_awaiting_idr());
    assert!(!q.has_pending_idr_request());
    q.enqueue(make_pkt(7, 1, false));
    assert!(q.is_empty());
    assert!(q.is_awaiting_idr());
    assert!(q.take_pending_idr_request());
    assert!(!q.has_pending_idr_request());

    // 2. 首个 IDR + 连续 30 个 P 帧严格保序入队，绝不覆盖任何一帧！
    q.enqueue(make_pkt(7, 100, true));
    assert!(!q.is_awaiting_idr());
    assert!(!q.has_pending_idr_request());
    for seq in 101..=130u64 {
        q.enqueue(make_pkt(7, seq, false));
    }
    assert_eq!(q.len(), 31);
    let mut popped = Vec::new();
    while let Some(p) = q.pop_front() {
        popped.push((p.timestamp_us, p.is_keyframe()));
    }
    assert_eq!(popped.len(), 31);
    assert_eq!(popped[0], (100, true));
    for (idx, seq) in (101..=130u64).enumerate() {
        assert_eq!(popped[idx + 1], (seq, false));
    }

    // 3. 溢出测试：填满 64 帧后第 65 帧（P 帧）绝不覆盖单帧，而是整链清空、置位 awaiting_idr 并请求 IDR。
    q.enqueue(make_pkt(7, 200, true));
    for seq in 201..(200 + WINDOW_DECODE_QUEUE_CAP as u64) {
        q.enqueue(make_pkt(7, seq, false));
    }
    assert_eq!(q.len(), WINDOW_DECODE_QUEUE_CAP);
    assert!(!q.is_awaiting_idr());

    q.enqueue(make_pkt(7, 299, false));
    assert!(q.is_empty(), "overflow must clear broken chain completely");
    assert!(q.is_awaiting_idr());
    assert!(q.take_pending_idr_request());

    // 断链态下后续 P 帧持续丢弃并再次请求 IDR。
    q.enqueue(make_pkt(7, 300, false));
    assert!(q.is_empty());
    assert!(q.is_awaiting_idr());
    assert!(q.take_pending_idr_request());

    // 4. 新 IDR 到达立即恢复健康态，并继续保序接收后续 P 帧。
    q.enqueue(make_pkt(7, 400, true));
    q.enqueue(make_pkt(7, 401, false));
    assert!(!q.is_awaiting_idr());
    assert!(!q.has_pending_idr_request());
    assert_eq!(q.len(), 2);
    assert_eq!(q.pop_front().unwrap().timestamp_us, 400);
    assert_eq!(q.pop_front().unwrap().timestamp_us, 401);

    // 5. mark_broken 清空残缺 P 帧，但若队首已是新 IDR 则予以保留。
    q.enqueue(make_pkt(7, 500, true));
    q.enqueue(make_pkt(7, 501, false));
    let _ = q.pop_front(); // 模拟已弹出 IDR，队列里仅剩 P 帧 501。
    q.mark_broken();
    assert!(q.is_empty());
    assert!(q.is_awaiting_idr());

    q.enqueue(make_pkt(7, 600, true));
    q.enqueue(make_pkt(7, 601, false));
    q.mark_broken();
    assert!(!q.is_awaiting_idr());
    assert_eq!(q.len(), 2);
    assert_eq!(q.pop_front().unwrap().timestamp_us, 600);
    assert_eq!(q.pop_front().unwrap().timestamp_us, 601);

    // 6. request_idr_now 主动置位 awaiting_idr + pending_idr_request（覆盖 early_video 溢出后静屏场景）。
    q.request_idr_now();
    assert!(q.is_awaiting_idr());
    assert!(q.has_pending_idr_request());
    assert!(q.has_work());
    assert!(q.take_pending_idr_request());
    assert!(!q.has_pending_idr_request());

    // 7. EarlyVideoSlot：对齐 64 帧、溢出置位 overflowed、后续新 IDR 清除 overflowed、孤立 P 帧亦置位 overflowed。
    let mut early = EarlyVideoSlot::default();
    early.push(make_pkt(8, 1, false));
    assert!(early.queue.is_empty());
    assert!(early.needs_immediate_idr());

    early.push(make_pkt(8, 10, true));
    assert!(!early.overflowed);
    assert!(!early.needs_immediate_idr());
    for seq in 11..(10 + EARLY_VIDEO_QUEUE_CAP as u64) {
        early.push(make_pkt(8, seq, false));
    }
    assert_eq!(early.queue.len(), EARLY_VIDEO_QUEUE_CAP);
    assert!(!early.overflowed);

    early.push(make_pkt(8, 999, false));
    assert!(early.queue.is_empty());
    assert!(early.overflowed);
    assert!(early.needs_immediate_idr());

    // 若建窗前又收到新 IDR，则恢复健康队列且不再需要额外 RequestIdr。
    early.push(make_pkt(8, 1000, true));
    assert_eq!(early.queue.len(), 1);
    assert!(!early.overflowed);
    assert!(!early.needs_immediate_idr());
}

#[test]
fn channel_queue_and_pending_buffer_track_broken_windows_and_prevent_cold_start_interleaving() {
    assert_eq!(CHILD_VIDEO_QUEUE_PER_WINDOW_CAP, 64);
    assert_eq!(PENDING_VIDEO_FRAMES_PER_WINDOW, 64);

    // 1. ChannelQueue 溢出触发 ChainBrokenNow，后续 P 帧全部丢弃，直到新 IDR 恢复。
    let mut cq = ChannelQueue::new();
    assert_eq!(
        cq.push_video(10, true, encode_video_frame(&make_pkt(10, 1, true))),
        VideoEnqueueOutcome::Enqueued
    );
    for seq in 2..=(CHILD_VIDEO_QUEUE_PER_WINDOW_CAP as u64) {
        assert_eq!(
            cq.push_video(10, false, encode_video_frame(&make_pkt(10, seq, false))),
            VideoEnqueueOutcome::Enqueued
        );
    }
    assert_eq!(
        cq.push_video(10, false, encode_video_frame(&make_pkt(10, 999, false))),
        VideoEnqueueOutcome::ChainBrokenNow
    );
    assert!(cq.is_window_broken(10));
    assert!(
        !cq.has_pending(),
        "broken window must clear queued P-frames"
    );
    assert_eq!(
        cq.push_video(10, false, encode_video_frame(&make_pkt(10, 1000, false))),
        VideoEnqueueOutcome::DroppedWhileBroken
    );
    assert_eq!(
        cq.push_video(10, true, encode_video_frame(&make_pkt(10, 1001, true))),
        VideoEnqueueOutcome::Enqueued
    );
    assert!(!cq.is_window_broken(10));
    let recovered = cq.pop_next().expect("recovered IDR");
    let decoded = decode_video_payload(&recovered[IPC_FRAME_HEADER_LEN..]).expect("decode");
    assert!(decoded.is_keyframe());
    assert_eq!(decoded.timestamp_us, 1001);

    // 2. PendingBuffer 断链窗口排入 ChannelQueue 时同步传播 broken_windows，绝不投递残缺 P 帧。
    let mut pending = PendingBuffer::new();
    assert!(pending.push_video(20, true, encode_video_frame(&make_pkt(20, 1, true))));
    for seq in 2..=(PENDING_VIDEO_FRAMES_PER_WINDOW as u64) {
        assert!(pending.push_video(20, false, encode_video_frame(&make_pkt(20, seq, false))));
    }
    assert!(!pending.push_video(20, false, encode_video_frame(&make_pkt(20, 99, false))));
    assert!(pending.is_window_broken(20));

    let mut cq2 = ChannelQueue::new();
    let broken_list = cq2.drain_pending(pending);
    assert_eq!(broken_list, vec![20]);
    assert!(cq2.is_window_broken(20));
    assert!(!cq2.has_pending());
    assert_eq!(
        cq2.push_video(20, false, encode_video_frame(&make_pkt(20, 100, false))),
        VideoEnqueueOutcome::DroppedWhileBroken
    );

    // 3. 端到端冷启动零交错：冷启动 PendingBuffer 压入 IDR(1) + P(2..=15)，
    //    同时实时线程并发发送 P(16..=40) 与子进程握手竞跑，收到的帧序必须严格单调递增无插队！
    let sock = private_test_sock("no-interleave");
    let sha = "c".repeat(64);
    let broken_events = Arc::new(Mutex::new(Vec::<(u32, u8)>::new()));
    let broken_cb_vec = Arc::clone(&broken_events);
    let server = Arc::new(
        DockProxyIpcServer::bind(
            sock.clone(),
            sha.clone(),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            IpcServerCallbacks {
                on_video_chain_broken: Some(Arc::new(move |wid, sid| {
                    broken_cb_vec.lock().unwrap().push((wid, sid));
                })),
                ..Default::default()
            },
        )
        .expect("bind server"),
    );
    server.bind_window_route(55, 4, "com.example.order", (1280, 720));

    for seq in 1..=15u64 {
        assert!(server.forward_window_frame_fast(WindowEncodedFrame {
            stream_id: 4,
            frame_seq: FrameSeq(seq),
            is_idr: seq == 1,
            codec: Codec::Hevc,
            capture_ts: Timestamp(seq as u32 * 1000),
            encode_done_ts: Timestamp(seq as u32 * 1000 + 50),
            data: vec![0, 0, 0, 1, seq as u8],
        }));
    }

    let (vid_tx, vid_rx) = mpsc::channel::<EncodedVideoPacket>();
    let srv_sender = Arc::clone(&server);
    let start_live = Arc::new(AtomicBool::new(false));
    let start_live_bg = Arc::clone(&start_live);
    let producer = std::thread::spawn(move || {
        while !start_live_bg.load(Ordering::Acquire) {
            std::thread::yield_now();
        }
        for seq in 16..=40u64 {
            assert!(srv_sender.forward_window_frame_fast(WindowEncodedFrame {
                stream_id: 4,
                frame_seq: FrameSeq(seq),
                is_idr: false,
                codec: Codec::Hevc,
                capture_ts: Timestamp(seq as u32 * 1000),
                encode_done_ts: Timestamp(seq as u32 * 1000 + 50),
                data: vec![0, 0, 0, 1, seq as u8],
            }));
        }
    });

    let order_token = generate_auth_token();
    server.register_expected_child(
        "com.example.order",
        1,
        order_token.clone(),
        std::process::id(),
    );
    start_live.store(true, Ordering::Release);
    let client = DockProxyIpcClient::connect_with_auth_token(
        &sock,
        "com.example.order".to_string(),
        1,
        sha,
        order_token,
        IpcClientCallbacks {
            on_video_packet: Some(Arc::new(move |pkt| {
                let _ = vid_tx.send(pkt);
            })),
            ..Default::default()
        },
    )
    .expect("connect client");

    producer.join().expect("producer join");

    let mut received_seqs = Vec::with_capacity(40);
    for _ in 0..40 {
        let pkt = vid_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("receive ordered frame");
        received_seqs.push((pkt.timestamp_us, pkt.is_keyframe()));
    }
    assert_eq!(received_seqs[0], (1, true));
    for (idx, seq) in (1..=40u64).enumerate() {
        assert_eq!(
            received_seqs[idx].0, seq,
            "cold-start frame order violated at idx {idx}: {received_seqs:?}"
        );
    }
    assert!(broken_events.lock().unwrap().is_empty());

    client.stop();
    server.stop();
}

#[test]
fn child_disconnect_invokes_on_proxy_closed_by_user_before_on_proxy_list_changed() {
    struct OrderSink {
        events: Mutex<Vec<String>>,
        done_tx: mpsc::Sender<()>,
    }

    impl DockProxyActionSink for OrderSink {
        fn on_proxy_closed_by_user(&self, app_id: &str) {
            self.events
                .lock()
                .unwrap()
                .push(format!("closed_by_user:{app_id}"));
        }

        fn on_proxy_list_changed(&self, active_apps: Vec<String>) {
            self.events
                .lock()
                .unwrap()
                .push(format!("list_changed:{}", active_apps.join(",")));
            if active_apps.is_empty() {
                let _ = self.done_tx.send(());
            }
        }
    }

    let cache_root = std::env::temp_dir()
        .join(format!("rc-dock-order-{}", uuid::Uuid::new_v4()))
        .join("DockProxies");
    let sock = private_test_sock("order");
    let fixed_sha = Arc::new("9".repeat(64));
    let sha_clone = Arc::clone(&fixed_sha);
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let sink = Arc::new(OrderSink {
        events: Mutex::new(Vec::new()),
        done_tx,
    });
    let cfg = DockProxyConfig {
        cache_root: cache_root.clone(),
        socket_path: Some(sock.clone()),
        brand_icon_png: None,
        spawn_processes: false,
        exe_sha_provider: Some(Arc::new(move || Ok((*sha_clone).clone()))),
    };
    let coord =
        DockProxyCoordinator::with_config(cfg, Arc::clone(&sink) as Arc<dyn DockProxyActionSink>)
            .expect("create coordinator");

    coord
        .handle_topology_update(1, &[make_window(701, 1, "com.apple.Notes", "Notes")])
        .expect("topology");
    sink.events.lock().unwrap().clear();

    let client = DockProxyIpcClient::connect(
        &sock,
        "com.apple.Notes".to_string(),
        1,
        (*fixed_sha).clone(),
        IpcClientCallbacks::default(),
    )
    .expect("connect");

    let start = Instant::now();
    while coord.ipc_server().child_pid("com.apple.Notes").is_none()
        && start.elapsed() < Duration::from_secs(2)
    {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(coord.ipc_server().child_pid("com.apple.Notes").is_some());

    // 模拟用户按 Cmd+Q / Dock Quit 主动关闭代理。
    client.stop();
    done_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("list_changed empty must fire");

    let events = sink.events.lock().unwrap().clone();
    assert_eq!(
        events,
        vec![
            "closed_by_user:com.apple.Notes".to_string(),
            "list_changed:".to_string(),
        ]
    );

    coord.shutdown_all();
    let _ = std::fs::remove_dir_all(&cache_root);
}

#[test]
fn pending_buffer_rejects_leading_non_idr_and_triggers_chain_broken_on_handshake() {
    let mut pending = PendingBuffer::new();
    assert!(!pending.push_video(30, false, encode_video_frame(&make_pkt(30, 1, false))));
    assert!(pending.is_window_broken(30));
    assert_eq!(pending.video_len(30), 0);

    let mut cq = ChannelQueue::new();
    let broken = cq.drain_pending(pending);
    assert_eq!(broken, vec![30]);
    assert!(cq.is_window_broken(30));
    assert!(!cq.has_pending());

    let sock = private_test_sock("leading-p");
    let sha = "d".repeat(64);
    let broken_events = Arc::new(Mutex::new(Vec::<(u32, u8)>::new()));
    let broken_cb_vec = Arc::clone(&broken_events);
    let server = DockProxyIpcServer::bind(
        sock.clone(),
        sha.clone(),
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
        IpcServerCallbacks {
            on_video_chain_broken: Some(Arc::new(move |wid, sid| {
                broken_cb_vec.lock().unwrap().push((wid, sid));
            })),
            ..Default::default()
        },
    )
    .expect("bind server");
    server.bind_window_route(88, 6, "com.example.leadingp", (1280, 720));

    // 冷启动阶段先收到非关键帧：立即触发一次 ChainBrokenNow，且在握手 drain 时再次触发断链回调以确保补发 IDR。
    assert!(!server.forward_window_frame_fast(WindowEncodedFrame {
        stream_id: 6,
        frame_seq: FrameSeq(1),
        is_idr: false,
        codec: Codec::Hevc,
        capture_ts: Timestamp(1000),
        encode_done_ts: Timestamp(1050),
        data: vec![0, 0, 0, 1, 0x02],
    }));
    assert_eq!(*broken_events.lock().unwrap(), vec![(88, 6)]);

    let lp_token = generate_auth_token();
    server.register_expected_child(
        "com.example.leadingp",
        1,
        lp_token.clone(),
        std::process::id(),
    );
    let client = DockProxyIpcClient::connect_with_auth_token(
        &sock,
        "com.example.leadingp".to_string(),
        1,
        sha,
        lp_token,
        IpcClientCallbacks::default(),
    )
    .expect("connect client");
    let start = Instant::now();
    while broken_events.lock().unwrap().len() < 2 && start.elapsed() < Duration::from_secs(2) {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(*broken_events.lock().unwrap(), vec![(88, 6), (88, 6)]);

    client.stop();
    server.stop();
}

#[test]
fn shutdown_all_silent_tears_down_proxies_without_invoking_on_proxy_list_changed() {
    struct CountingSink {
        list_changed_calls: Mutex<Vec<Vec<String>>>,
    }

    impl DockProxyActionSink for CountingSink {
        fn on_proxy_list_changed(&self, active_apps: Vec<String>) {
            self.list_changed_calls.lock().unwrap().push(active_apps);
        }
    }

    let cache_root = std::env::temp_dir()
        .join(format!("rc-dock-silent-{}", uuid::Uuid::new_v4()))
        .join("DockProxies");
    let sock = private_test_sock("silent");
    let fixed_sha = Arc::new("e".repeat(64));
    let sha_clone = Arc::clone(&fixed_sha);
    let sink = Arc::new(CountingSink {
        list_changed_calls: Mutex::new(Vec::new()),
    });
    let cfg = DockProxyConfig {
        cache_root: cache_root.clone(),
        socket_path: Some(sock),
        brand_icon_png: None,
        spawn_processes: false,
        exe_sha_provider: Some(Arc::new(move || Ok((*sha_clone).clone()))),
    };
    let coord =
        DockProxyCoordinator::with_config(cfg, Arc::clone(&sink) as Arc<dyn DockProxyActionSink>)
            .expect("create coordinator");

    coord
        .handle_topology_update(1, &[make_window(901, 1, "com.apple.TextEdit", "TextEdit")])
        .expect("topology");
    assert!(coord.has_active_proxies());
    sink.list_changed_calls.lock().unwrap().clear();

    assert!(coord.shutdown_all_silent());
    assert!(!coord.has_active_proxies());
    assert!(
        sink.list_changed_calls.lock().unwrap().is_empty(),
        "shutdown_all_silent must NOT trigger on_proxy_list_changed"
    );
    assert!(!coord.shutdown_all_silent());

    let _ = std::fs::remove_dir_all(&cache_root);
}

#[test]
fn hover_bar_mini_pill_layout_and_precision_non_occluding_reveal() {
    use rc_dock_proxy_macos::{
        compute_hover_bar_frame, should_hover_bar_be_visible, HOVER_BAR_HEIGHT_PT,
        HOVER_BAR_TOP_INSET_PT, HOVER_BAR_WIDTH_PT, HOVER_KEEP_PADDING_PT,
        HOVER_REVEAL_CENTER_HALF_WIDTH_PT, HOVER_REVEAL_EDGE_STRIP_PT,
    };

    assert_eq!(HOVER_BAR_WIDTH_PT, 104.0);
    assert_eq!(HOVER_BAR_HEIGHT_PT, 20.0);
    assert_eq!(HOVER_BAR_TOP_INSET_PT, 2.0);
    assert_eq!(HOVER_REVEAL_EDGE_STRIP_PT, 6.0);
    assert_eq!(HOVER_REVEAL_CENTER_HALF_WIDTH_PT, 60.0);
    assert_eq!(HOVER_KEEP_PADDING_PT, 4.0);

    let view_w = 1000.0;
    let view_h = 600.0;
    let bar = compute_hover_bar_frame(view_w, view_h);
    assert_eq!(bar.width, 104.0);
    assert_eq!(bar.height, 20.0);
    assert_eq!(bar.x, 448.0);
    assert_eq!(bar.y, 578.0);

    // 1. 隐藏态下悬停远端页签栏（y = height - 18）：绝不误触发悬浮胶囊。
    assert!(!should_hover_bar_be_visible(
        view_w * 0.5,
        view_h - 18.0,
        view_w,
        view_h,
        bar,
        false
    ));
    assert!(!should_hover_bar_be_visible(
        200.0,
        view_h - 18.0,
        view_w,
        view_h,
        bar,
        false
    ));

    // 2. 隐藏态下悬停左上角/右上角极顶边及中心 ±60pt 外：绝不触发。
    assert!(!should_hover_bar_be_visible(
        16.0,
        view_h - 2.0,
        view_w,
        view_h,
        bar,
        false
    ));
    assert!(!should_hover_bar_be_visible(
        view_w - 16.0,
        view_h - 2.0,
        view_w,
        view_h,
        bar,
        false
    ));
    assert!(!should_hover_bar_be_visible(
        view_w * 0.5 - 61.0,
        view_h - 3.0,
        view_w,
        view_h,
        bar,
        false
    ));
    assert!(!should_hover_bar_be_visible(
        view_w * 0.5 + 61.0,
        view_h - 3.0,
        view_w,
        view_h,
        bar,
        false
    ));

    // 3. 隐藏态下触及顶边中段 6pt 极窄感应带（y = height - 3, x = width / 2 及边界）：准确显现。
    assert!(should_hover_bar_be_visible(
        view_w * 0.5,
        view_h - 3.0,
        view_w,
        view_h,
        bar,
        false
    ));
    assert!(should_hover_bar_be_visible(
        view_w * 0.5 - 60.0,
        view_h - 6.0,
        view_w,
        view_h,
        bar,
        false
    ));
    assert!(should_hover_bar_be_visible(
        view_w * 0.5 + 60.0,
        view_h,
        view_w,
        view_h,
        bar,
        false
    ));
    assert!(!should_hover_bar_be_visible(
        view_w * 0.5,
        view_h - 6.1,
        view_w,
        view_h,
        bar,
        false
    ));

    // 4. 显现态下停留在胶囊内（y = height - 12）及其 4pt 迟滞区内：保持可见。
    assert!(should_hover_bar_be_visible(
        view_w * 0.5,
        view_h - 12.0,
        view_w,
        view_h,
        bar,
        true
    ));
    assert!(should_hover_bar_be_visible(
        bar.x - 4.0,
        bar.y - 4.0,
        view_w,
        view_h,
        bar,
        true
    ));
    assert!(should_hover_bar_be_visible(
        bar.max_x() + 4.0,
        view_h,
        view_w,
        view_h,
        bar,
        true
    ));

    // 5. 显现态下向下移回远端页签区（y = height - 28）或水平移出胶囊+4pt：立即隐藏。
    assert!(!should_hover_bar_be_visible(
        view_w * 0.5,
        view_h - 28.0,
        view_w,
        view_h,
        bar,
        true
    ));
    assert!(!should_hover_bar_be_visible(
        bar.x - 5.0,
        view_h - 12.0,
        view_w,
        view_h,
        bar,
        true
    ));
    assert!(!should_hover_bar_be_visible(
        bar.max_x() + 5.0,
        view_h - 12.0,
        view_w,
        view_h,
        bar,
        true
    ));

    // 6. 视口外或零尺寸边界防护。
    assert!(!should_hover_bar_be_visible(
        view_w * 0.5,
        view_h + 1.0,
        view_w,
        view_h,
        bar,
        true
    ));
    assert!(!should_hover_bar_be_visible(0.0, 0.0, 0.0, 0.0, bar, false));
}

#[test]
fn resolve_key_up_scancode_handles_ime_shortcut_control_and_keypad_without_refcell_panic() {
    use std::cell::RefCell;

    use rc_dock_proxy_macos::{
        macos_modifiers_to_rc_bits, macos_vk_to_set1_scancode, resolve_key_up_scancode,
        PressedInputTracker,
    };

    let tracker_cell = RefCell::new(PressedInputTracker::new());

    // (a) 普通字符键经由系统 IME (`NSTextInputClient`) 输入，keyDown 未写入 tracker：
    //     keyUp 时在 RefCell 单次可变借用中解析必须返回 None 且绝不发生 RefCell 重入借用 panic。
    for vk in [
        0x00u16, /* A */
        0x01,    /* S */
        0x08,    /* C */
        0x31,    /* Space */
    ] {
        let resolved = {
            let mut tracker = tracker_cell.borrow_mut();
            resolve_key_up_scancode(&mut tracker, vk, false, 0)
        };
        assert_eq!(
            resolved, None,
            "untracked IME character keyUp (vk={vk:#x}) must return None without panicking"
        );
    }
    assert!(!tracker_cell.borrow().has_any_pressed());

    // (b) 快捷键抬起（Cmd+C，vk=0x08 -> Set 1 0x2E）：无论是否预先记录均正常返回并清理按压状态。
    let cmd_mods = macos_modifiers_to_rc_bits(false, false, false, true);
    {
        let mut tracker = tracker_cell.borrow_mut();
        tracker.record_vk_down(0x08, 0x2E, cmd_mods);
    }
    let resolved_cmd_c = {
        let mut tracker = tracker_cell.borrow_mut();
        resolve_key_up_scancode(&mut tracker, 0x08, true, cmd_mods)
    };
    assert_eq!(resolved_cmd_c, Some(0x2E));
    assert!(!tracker_cell.borrow().is_key_pressed(0x2E));

    // 未经 record_vk_down 的快捷键抬起（例如焦点切入前已按下）同样应释放对应扫描码且不 panic。
    let resolved_untracked_shortcut = {
        let mut tracker = tracker_cell.borrow_mut();
        resolve_key_up_scancode(&mut tracker, 0x08, true, cmd_mods)
    };
    assert_eq!(resolved_untracked_shortcut, Some(0x2E));

    // (c) 非文本控制键抬起（Escape=53 -> 0x01，Return=36 -> 0x1C，Keypad Enter=76 -> 0x1C）。
    for (vk, expected_sc) in [(53u16, 0x01u16), (36, 0x1C), (76, 0x1C)] {
        let resolved = {
            let mut tracker = tracker_cell.borrow_mut();
            resolve_key_up_scancode(&mut tracker, vk, false, 0)
        };
        assert_eq!(resolved, Some(expected_sc));
        assert!(!tracker_cell.borrow().is_key_pressed(expected_sc));
    }

    // (d) Cmd+Keypad 场景：按下 Cmd+Keypad1（vk=83, is_shortcut=true -> 主键盘 '1' 0x02），
    //     随后先松开 Cmd 再松开 Keypad1（is_shortcut=false, mods=0），必须命中原记录扫描码 0x02 防卡键。
    let keypad1_shortcut_sc = macos_vk_to_set1_scancode(83, true).expect("Cmd+Keypad1 scancode");
    assert_eq!(keypad1_shortcut_sc, 0x02);
    {
        let mut tracker = tracker_cell.borrow_mut();
        tracker.record_vk_down(83, keypad1_shortcut_sc, cmd_mods);
        assert!(tracker.is_key_pressed(keypad1_shortcut_sc));
    }
    let resolved_keypad1 = {
        let mut tracker = tracker_cell.borrow_mut();
        resolve_key_up_scancode(&mut tracker, 83, false, 0)
    };
    assert_eq!(resolved_keypad1, Some(0x02));
    assert!(!tracker_cell.borrow().is_key_pressed(0x02));
    assert!(!tracker_cell.borrow().has_any_pressed());

    // 额外校验：仅通过 record_key 记录按下的普通键（非 vk_to_scancode）同样可在 keyUp 时正确清理。
    {
        let mut tracker = tracker_cell.borrow_mut();
        tracker.record_key(0x1E, true, 0);
    }
    let resolved_tracked_a = {
        let mut tracker = tracker_cell.borrow_mut();
        resolve_key_up_scancode(&mut tracker, 0x00, false, 0)
    };
    assert_eq!(resolved_tracked_a, Some(0x1E));
    assert!(!tracker_cell.borrow().has_any_pressed());
}
