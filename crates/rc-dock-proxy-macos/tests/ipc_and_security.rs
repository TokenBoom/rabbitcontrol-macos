//! UDS 5B 帧协议、`PendingBuffer`、`FD_CLOEXEC`、版本/SHA 握手拒连与 M-P0-3 安全门禁测试。

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use rc_dock_proxy_macos::ipc::{
    decode_video_payload, encode_control_frame, encode_video_frame, fd_has_cloexec,
    generate_auth_token, resolve_socket_path_in, DockProxyIpcClient, DockProxyIpcServer,
    EncodedVideoPacket, IpcClientCallbacks, IpcServerCallbacks, ParentToProxyControl,
    PendingBuffer, ProxyInputPayload, ProxyToParentControl, CHILD_VIDEO_QUEUE_PER_WINDOW_CAP,
    IPC_PROTOCOL_VERSION, PENDING_CONTROL_CAP, PENDING_VIDEO_FRAMES_PER_WINDOW,
    VIDEO_FLAG_KEYFRAME, WIRE_CODEC_AV1, WIRE_CODEC_H264, WIRE_CODEC_HEVC,
};
use rc_encode::Codec;
use rc_session::WindowEncodedFrame;
use rc_types::{FrameSeq, Timestamp};

fn unique_sock_path(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rc-ipc-test-{}", uuid::Uuid::new_v4()));
    let candidate = dir.join(format!("{tag}.sock"));
    if candidate.to_string_lossy().len() < 100 {
        candidate
    } else {
        // SAFETY: `getuid()` 无前置条件且线程安全。
        let uid = unsafe { libc::getuid() };
        PathBuf::from(format!(
            "/tmp/rc-d-{uid}/rc-t-{}-{}.sock",
            tag,
            &uuid::Uuid::new_v4().to_string()[..8]
        ))
    }
}

#[test]
fn socket_path_falls_back_when_utf8_len_reaches_100() {
    let short_base = PathBuf::from("/tmp");
    let p_short = resolve_socket_path_in(&short_base, 501, 12345);
    assert_eq!(
        p_short,
        PathBuf::from("/tmp/rc-dock-ipc-501/rc-dock-12345.sock")
    );

    let long_base = PathBuf::from(format!("/var/folders/{}/T", "a".repeat(90)));
    let p_long = resolve_socket_path_in(&long_base, 501, 12345);
    assert_eq!(p_long, PathBuf::from("/tmp/rc-d-501/rc-dock-12345.sock"));
    assert!(p_long.to_string_lossy().len() < 100);
}

#[test]
fn video_fast_path_codec_roundtrip_preserves_header_and_payload() {
    for (codec_enum, wire_byte) in [
        (Codec::H264, WIRE_CODEC_H264),
        (Codec::Hevc, WIRE_CODEC_HEVC),
        (Codec::Av1, WIRE_CODEC_AV1),
    ] {
        let pkt = EncodedVideoPacket {
            codec: wire_byte,
            flags: VIDEO_FLAG_KEYFRAME,
            width: 1920,
            height: 1080,
            window_id: 4242,
            timestamp_us: 9_876_543_210,
            data: vec![0, 0, 0, 1, 0x67, 0x42, 0x80, 0x1F],
        };
        let framed = encode_video_frame(&pkt);
        assert_eq!(framed[0], 1);
        let len = u32::from_le_bytes([framed[1], framed[2], framed[3], framed[4]]) as usize;
        assert_eq!(len, 18 + pkt.data.len());
        let decoded = decode_video_payload(&framed[5..]).expect("decode video payload");
        assert_eq!(decoded, pkt);
        assert!(decoded.is_keyframe());
        assert_eq!(decoded.codec_enum(), Some(codec_enum));
    }
}

#[test]
fn pending_buffer_enforces_caps_and_resets_window_queue_on_idr() {
    let mut buf = PendingBuffer::new();
    for i in 0..(PENDING_CONTROL_CAP + 10) {
        let ok = buf.push_control(vec![i as u8]);
        assert_eq!(ok, i < PENDING_CONTROL_CAP);
    }
    assert_eq!(buf.control_len(), PENDING_CONTROL_CAP);

    // 窗口 10 在首 IDR 到达前收到孤立 P 帧必须被拒绝并标记断链（P1-2）。
    assert!(!buf.push_video(10, false, vec![10, 0x00]));
    assert!(buf.is_window_broken(10));
    assert_eq!(buf.video_len(10), 0);

    // 窗口 10 收到 IDR 后解除断链并堆积 4 帧 P 帧（共 5 帧）；窗口 20 收到 IDR + 2 帧 P 帧（共 3 帧）。
    assert!(buf.push_video(10, true, vec![10, 0x01]));
    assert!(!buf.is_window_broken(10));
    for i in 1..5 {
        assert!(buf.push_video(10, false, vec![10, i + 1]));
    }
    assert!(buf.push_video(20, true, vec![20, 0x01]));
    for i in 1..3 {
        assert!(buf.push_video(20, false, vec![20, i + 1]));
    }
    assert_eq!(buf.video_len(10), 5);
    assert_eq!(buf.video_len(20), 3);

    // 窗口 10 到达新 IDR：只清空窗口 10 旧帧，窗口 20 丝毫不受影响！
    assert!(buf.push_video(10, true, vec![10, 0xFF]));
    assert_eq!(buf.video_len(10), 1);
    assert_eq!(buf.video_len(20), 3);

    // 窗口 10 填满 64 帧上限后，下一帧非关键帧触发断链保护：清空残缺 GOP 并置位 broken_windows！
    for i in 1..PENDING_VIDEO_FRAMES_PER_WINDOW {
        assert!(buf.push_video(10, false, vec![10, i as u8]));
    }
    assert_eq!(buf.video_len(10), PENDING_VIDEO_FRAMES_PER_WINDOW);
    assert!(!buf.is_window_broken(10));
    assert!(!buf.push_video(10, false, vec![10, 0xEE]));
    assert!(buf.is_window_broken(10));
    assert_eq!(buf.video_len(10), 0);
    // 断链态下后续 P 帧全部丢弃。
    assert!(!buf.push_video(10, false, vec![10, 0xEF]));
    assert_eq!(buf.video_len(10), 0);
    // 新 IDR 到来立即解除断链并重新蓄帧。
    assert!(buf.push_video(10, true, vec![10, 0xFE]));
    assert!(!buf.is_window_broken(10));
    assert_eq!(buf.video_len(10), 1);

    let drained = buf.drain_all();
    assert_eq!(drained.len(), PENDING_CONTROL_CAP + 1 + 3);
    // 紧跟控制帧之后的第 1 帧视频必须是窗口 10 的恢复 IDR。
    assert_eq!(drained[PENDING_CONTROL_CAP], vec![10, 0xFE]);
}

#[test]
fn uds_cloexec_0600_handshake_rejection_and_cold_start_flush() {
    let sock = unique_sock_path("hs");
    let expected_sha = "a".repeat(64);
    let locked = Arc::new(AtomicBool::new(false));
    let watch_only = Arc::new(AtomicBool::new(false));

    let (conn_tx, conn_rx) = mpsc::channel::<(String, u32)>();
    let server = DockProxyIpcServer::bind(
        sock.clone(),
        expected_sha.clone(),
        Arc::clone(&locked),
        Arc::clone(&watch_only),
        IpcServerCallbacks {
            on_child_connected: Some(Arc::new(move |k, pid| {
                let _ = conn_tx.send((k.to_string(), pid));
            })),
            ..Default::default()
        },
    )
    .expect("bind ipc server");

    // 1. 强校验监听 fd 具备 FD_CLOEXEC 且 socket 文件权限为 0600。
    assert!(fd_has_cloexec(server.listen_raw_fd()).expect("query cloexec"));
    let mode = std::fs::metadata(&sock)
        .expect("sock metadata")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600);

    // 2. 冷启动阶段先向 PendingBuffer 压入控制帧与视频帧：首 IDR 前的孤立 P 帧被拒绝并标断链，后到 IDR 立即恢复。
    server.bind_window_route(77, 3, "com.example.chat", (1280, 720));
    server.send_control(
        "com.example.chat",
        &ParentToProxyControl::SetAudioMuted { muted: true },
    );
    assert!(!server.forward_window_frame_fast(WindowEncodedFrame {
        stream_id: 3,
        frame_seq: FrameSeq(10),
        is_idr: false,
        codec: Codec::H264,
        capture_ts: Timestamp(100),
        encode_done_ts: Timestamp(110),
        data: vec![1, 2, 3],
    }));
    assert!(server.forward_window_frame_fast(WindowEncodedFrame {
        stream_id: 3,
        frame_seq: FrameSeq(11),
        is_idr: true,
        codec: Codec::H264,
        capture_ts: Timestamp(200),
        encode_done_ts: Timestamp(210),
        data: vec![0, 0, 0, 1, 0x65],
    }));

    // 3. 协议版本不匹配 -> 立刻拒连。
    let (bad_ver_disc_tx, bad_ver_disc_rx) = mpsc::channel::<()>();
    let bad_ver_client = DockProxyIpcClient::connect_with_protocol_version(
        &sock,
        "com.example.chat".to_string(),
        1,
        IPC_PROTOCOL_VERSION + 99,
        expected_sha.clone(),
        IpcClientCallbacks {
            on_disconnected: Some(Arc::new(move || {
                let _ = bad_ver_disc_tx.send(());
            })),
            ..Default::default()
        },
    )
    .expect("connect bad ver");
    assert!(fd_has_cloexec(bad_ver_client.raw_fd()).expect("client cloexec"));
    bad_ver_disc_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("bad protocol version must be disconnected");
    assert_eq!(server.rejected_handshakes(), 1);
    drop(bad_ver_client);

    // 4. 父进程 SHA-256 不匹配（防自更新版本撕裂）-> 立刻拒连。
    let (bad_sha_disc_tx, bad_sha_disc_rx) = mpsc::channel::<()>();
    let bad_sha_client = DockProxyIpcClient::connect(
        &sock,
        "com.example.chat".to_string(),
        2,
        "b".repeat(64),
        IpcClientCallbacks {
            on_disconnected: Some(Arc::new(move || {
                let _ = bad_sha_disc_tx.send(());
            })),
            ..Default::default()
        },
    )
    .expect("connect bad sha");
    bad_sha_disc_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("bad parent sha256 must be disconnected");
    assert_eq!(server.rejected_handshakes(), 2);
    drop(bad_sha_client);

    // 5. 合法握手（携带登记的 256-bit 令牌与内核校验 PID）-> 成功连接并完整冲刷 PendingBuffer。
    let good_token = generate_auth_token();
    server.register_expected_child(
        "com.example.chat",
        3,
        good_token.clone(),
        std::process::id(),
    );
    let (ctrl_tx, ctrl_rx) = mpsc::channel::<ParentToProxyControl>();
    let (vid_tx, vid_rx) = mpsc::channel::<EncodedVideoPacket>();
    let good_client = DockProxyIpcClient::connect_with_auth_token(
        &sock,
        "com.example.chat".to_string(),
        3,
        expected_sha,
        good_token,
        IpcClientCallbacks {
            on_control_message: Some(Arc::new(move |m| {
                let _ = ctrl_tx.send(m);
            })),
            on_video_packet: Some(Arc::new(move |p| {
                let _ = vid_tx.send(p);
            })),
            ..Default::default()
        },
    )
    .expect("connect good client");

    let (connected_key, connected_pid) = conn_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("connected callback");
    assert_eq!(connected_key, "com.example.chat");
    assert_eq!(connected_pid, std::process::id());

    let flushed_ctrl = ctrl_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("flushed control");
    assert_eq!(
        flushed_ctrl,
        ParentToProxyControl::SetAudioMuted { muted: true }
    );

    let flushed_vid = vid_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("flushed idr video");
    assert_eq!(flushed_vid.window_id, 77);
    assert!(flushed_vid.is_keyframe());
    assert_eq!(flushed_vid.timestamp_us, 11);
    assert_eq!(flushed_vid.data, vec![0, 0, 0, 1, 0x65]);

    good_client.stop();
    server.stop();
}

#[test]
fn security_gate_drops_writes_under_watch_only_and_client_locked() {
    let sock = unique_sock_path("sec");
    let sha = "c".repeat(64);
    let locked = Arc::new(AtomicBool::new(false));
    let watch_only = Arc::new(AtomicBool::new(true));

    let (conn_tx, conn_rx) = mpsc::channel::<()>();
    let (msg_tx, msg_rx) = mpsc::channel::<ProxyToParentControl>();
    let server = DockProxyIpcServer::bind(
        sock.clone(),
        sha.clone(),
        Arc::clone(&locked),
        Arc::clone(&watch_only),
        IpcServerCallbacks {
            on_child_connected: Some(Arc::new(move |_, _| {
                let _ = conn_tx.send(());
            })),
            on_control_message: Some(Arc::new(move |_, msg| {
                let _ = msg_tx.send(msg);
            })),
            ..Default::default()
        },
    )
    .expect("bind security server");

    let sec_token = generate_auth_token();
    server.register_expected_child("com.example.sec", 1, sec_token.clone(), std::process::id());
    let client = DockProxyIpcClient::connect_with_auth_token(
        &sock,
        "com.example.sec".to_string(),
        1,
        sha,
        sec_token,
        IpcClientCallbacks::default(),
    )
    .expect("connect");
    conn_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("connected");

    // 1. watch_only = true：全部交互/写操作必须被服务端入口静默丢弃！
    let blocked_msgs = [
        ProxyToParentControl::Input {
            window_id: 1,
            event: ProxyInputPayload::MouseButton {
                button: 0,
                pressed: true,
            },
        },
        ProxyToParentControl::UnicodeText {
            window_id: 1,
            text: "你好".to_string(),
        },
        ProxyToParentControl::ResizeWindow {
            window_id: 1,
            width: 800,
            height: 600,
        },
        ProxyToParentControl::FocusWindow { window_id: 1 },
        ProxyToParentControl::CloseRemoteWindow { window_id: 1 },
        ProxyToParentControl::WindowClosedByUser { window_id: 1 },
        ProxyToParentControl::FileDrop {
            window_id: 1,
            x: 10,
            y: 20,
            file_paths: vec!["/tmp/a.txt".to_string()],
        },
        ProxyToParentControl::BeforePasteShortcut,
    ];
    for msg in &blocked_msgs {
        assert!(msg.is_write_or_interaction());
        assert!(client.send_control(msg));
    }
    // 紧随其后发一条非写控制消息作为屏障，确保前 8 条已被服务端读线程处理完。
    assert!(client.send_control(&ProxyToParentControl::OpenMainPanel));
    let got = msg_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("barrier message should pass");
    assert_eq!(got, ProxyToParentControl::OpenMainPanel);
    assert_eq!(server.dropped_by_security_gate(), 8);

    // 2. watch_only = false 但 client_locked = true：同样全部静默拦截。
    watch_only.store(false, Ordering::Release);
    locked.store(true, Ordering::Release);
    assert!(client.send_control(&blocked_msgs[0]));
    assert!(client.send_control(&ProxyToParentControl::WindowClosedByUser { window_id: 1 }));
    assert!(client.send_control(&ProxyToParentControl::BeforePasteShortcut));
    assert!(client.send_control(&ProxyToParentControl::IdrDecoded {
        stream_id: 2,
        frame_seq: 99,
    }));
    let got2 = msg_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("non-write idr ack should pass");
    assert_eq!(
        got2,
        ProxyToParentControl::IdrDecoded {
            stream_id: 2,
            frame_seq: 99,
        }
    );
    assert_eq!(server.dropped_by_security_gate(), 11);

    // 3. 双标志均为 false 时，输入消息正常放行。
    locked.store(false, Ordering::Release);
    assert!(client.send_control(&blocked_msgs[1]));
    let got3 = msg_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("unlocked non-watch-only message must pass");
    assert_eq!(got3, blocked_msgs[1]);

    // 顺带验证 JSON 控制帧编解码无误。
    let raw = encode_control_frame(&blocked_msgs[1]).expect("encode json");
    assert_eq!(raw[0], 2);

    client.stop();
    server.stop();
}

#[test]
fn video_fast_path_streams_burst_in_order() {
    let sock = unique_sock_path("burst");
    let sha = "d".repeat(64);
    let locked = Arc::new(AtomicBool::new(false));
    let watch_only = Arc::new(AtomicBool::new(false));
    let (conn_tx, conn_rx) = mpsc::channel::<()>();

    let server = DockProxyIpcServer::bind(
        sock.clone(),
        sha.clone(),
        locked,
        watch_only,
        IpcServerCallbacks {
            on_child_connected: Some(Arc::new(move |_, _| {
                let _ = conn_tx.send(());
            })),
            ..Default::default()
        },
    )
    .expect("bind");
    server.bind_window_route(55, 5, "com.example.video", (1920, 1080));

    let received_count = Arc::new(AtomicUsize::new(0));
    let rc_clone = Arc::clone(&received_count);
    let (done_tx, done_rx) = mpsc::channel::<u64>();
    let total = 64usize;

    let (batch_tx, batch_rx) = mpsc::channel::<u64>();
    let batch_size = CHILD_VIDEO_QUEUE_PER_WINDOW_CAP.min(8);
    let burst_token = generate_auth_token();
    server.register_expected_child(
        "com.example.video",
        1,
        burst_token.clone(),
        std::process::id(),
    );
    let client = DockProxyIpcClient::connect_with_auth_token(
        &sock,
        "com.example.video".to_string(),
        1,
        sha,
        burst_token,
        IpcClientCallbacks {
            on_video_packet: Some(Arc::new(move |pkt| {
                let idx = rc_clone.fetch_add(1, Ordering::AcqRel);
                assert_eq!(pkt.window_id, 55);
                assert_eq!(pkt.timestamp_us, (idx as u64) + 1);
                if (idx + 1).is_multiple_of(batch_size) {
                    let _ = batch_tx.send(pkt.timestamp_us);
                }
                if idx + 1 == total {
                    let _ = done_tx.send(pkt.timestamp_us);
                }
            })),
            ..Default::default()
        },
    )
    .expect("connect");
    conn_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("connected");

    for seq in 1..=(total as u64) {
        let ok = server.forward_window_frame_fast(WindowEncodedFrame {
            stream_id: 5,
            frame_seq: FrameSeq(seq),
            is_idr: seq == 1,
            codec: Codec::H264,
            capture_ts: Timestamp(seq as u32 * 16_000),
            encode_done_ts: Timestamp(seq as u32 * 16_000 + 500),
            data: vec![0xAA; 2048],
        });
        assert!(ok);
        if (seq as usize).is_multiple_of(batch_size) {
            let ack = batch_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("batch drained");
            assert_eq!(ack, seq);
        }
    }

    let last_seq = done_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("receive all 64 fast-path frames");
    assert_eq!(last_seq, total as u64);
    assert_eq!(received_count.load(Ordering::Acquire), total);

    client.stop();
    server.stop();
}

#[test]
fn stalled_child_video_never_blocks_caller_flushes_idr_and_prioritizes_control() {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    use std::time::Instant;

    let sock = unique_sock_path("stall");
    let sha = "e".repeat(64);
    let locked = Arc::new(AtomicBool::new(false));
    let watch_only = Arc::new(AtomicBool::new(false));
    let (conn_tx, conn_rx) = mpsc::channel::<()>();

    let server = DockProxyIpcServer::bind(
        sock.clone(),
        sha.clone(),
        locked,
        watch_only,
        IpcServerCallbacks {
            on_child_connected: Some(Arc::new(move |_, _| {
                let _ = conn_tx.send(());
            })),
            ..Default::default()
        },
    )
    .expect("bind");
    server.bind_window_route(88, 7, "com.example.stalled", (1920, 1080));

    // 建立原始 UDS 连接完成 Hello 握手后故意停止读取，模拟卡死的子进程填满内核 2MiB 缓冲。
    let stall_token = generate_auth_token();
    server.register_expected_child(
        "com.example.stalled",
        1,
        stall_token.clone(),
        std::process::id(),
    );
    let mut raw_peer = UnixStream::connect(&sock).expect("connect raw peer");
    let hello = encode_control_frame(&ProxyToParentControl::Hello {
        app_key: "com.example.stalled".to_string(),
        generation: 1,
        pid: std::process::id(),
        ipc_protocol_version: IPC_PROTOCOL_VERSION,
        parent_exe_sha256: sha,
        auth_token: stall_token,
    })
    .expect("encode hello");
    raw_peer.write_all(&hello).expect("send hello");
    conn_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("handshake ok");

    // 连续灌入大量 256KiB 帧（足以填满 2MiB UDS 内核缓冲 + 64 帧应用层队列）并穿插关键帧与控制帧。
    // 整个循环必须绝不阻塞调用线程（< 500ms 完成）。
    let total_frames = (CHILD_VIDEO_QUEUE_PER_WINDOW_CAP as u64) + 32;
    let recovery_idr_seq = total_frames - 4;
    let started = Instant::now();
    let mut dropped_non_idr = 0usize;
    for seq in 1..=total_frames {
        let ok = server.forward_window_frame_fast(WindowEncodedFrame {
            stream_id: 7,
            frame_seq: FrameSeq(seq),
            is_idr: seq == 1 || seq == recovery_idr_seq,
            codec: Codec::H264,
            capture_ts: Timestamp(seq as u32 * 1000),
            encode_done_ts: Timestamp(seq as u32 * 1000 + 100),
            data: vec![0x55; 256 * 1024],
        });
        if !ok && seq != 1 && seq != recovery_idr_seq {
            dropped_non_idr += 1;
        }
    }
    // 紧接着在视频队列满载时发送关键控制帧（必须绝不因视频积压被丢弃！）。
    server.send_control(
        "com.example.stalled",
        &ParentToProxyControl::SetWatchOnly { watch_only: true },
    );
    server.send_control(
        "com.example.stalled",
        &ParentToProxyControl::CloseWindow { window_id: 88 },
    );
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(500),
        "video fast path must never block caller thread, took {elapsed:?}"
    );
    assert!(
        dropped_non_idr > 0,
        "non-IDR frames should be dropped once per-window bounded queue ({CHILD_VIDEO_QUEUE_PER_WINDOW_CAP}) fills"
    );

    // 恢复读取：验证两条控制帧全部完好送达，且最新 IDR (seq=recovery_idr_seq) 未丢失。
    raw_peer
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("set read timeout");
    let mut saw_watch_only = false;
    let mut saw_close_window = false;
    let mut saw_idr_recovery = false;
    let mut hdr = [0u8; 5];
    while raw_peer.read_exact(&mut hdr).is_ok() {
        let kind = hdr[0];
        let len = u32::from_le_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
        let mut body = vec![0u8; len];
        if raw_peer.read_exact(&mut body).is_err() {
            break;
        }
        if kind == 2 {
            if let Ok(ctrl) = serde_json::from_slice::<ParentToProxyControl>(&body) {
                if ctrl == (ParentToProxyControl::SetWatchOnly { watch_only: true }) {
                    saw_watch_only = true;
                }
                if ctrl == (ParentToProxyControl::CloseWindow { window_id: 88 }) {
                    saw_close_window = true;
                }
            }
        } else if kind == 1 {
            if let Some(pkt) = decode_video_payload(&body) {
                if pkt.is_keyframe() && pkt.timestamp_us == recovery_idr_seq {
                    saw_idr_recovery = true;
                }
            }
        }
        if saw_watch_only && saw_close_window && saw_idr_recovery {
            break;
        }
    }
    assert!(
        saw_watch_only,
        "control frame SetWatchOnly must never be dropped"
    );
    assert!(
        saw_close_window,
        "control frame CloseWindow must never be dropped"
    );
    assert!(
        saw_idr_recovery,
        "latest IDR must flush stale backlog and be delivered"
    );

    drop(raw_peer);
    server.stop();
}

#[test]
fn hello_rejects_stale_generation_and_handles_multibyte_utf8_app_key() {
    let sock = unique_sock_path("genutf8");
    let sha = "f".repeat(64);
    let locked = Arc::new(AtomicBool::new(false));
    let watch_only = Arc::new(AtomicBool::new(false));
    let (conn_tx, conn_rx) = mpsc::channel::<String>();

    let server = DockProxyIpcServer::bind(
        sock.clone(),
        sha.clone(),
        locked,
        watch_only,
        IpcServerCallbacks {
            on_child_connected: Some(Arc::new(move |k, _| {
                let _ = conn_tx.send(k.to_string());
            })),
            ..Default::default()
        },
    )
    .expect("bind");

    // 1. 多字节 UTF-8 app_key（字节 12 落于中文字符内部）握手不得 Panic。
    let utf8_key = "微信聊天应用多字节标识符".to_string();
    let gen5_token = generate_auth_token();
    server.register_expected_child(&utf8_key, 5, gen5_token.clone(), std::process::id());
    let (ctrl_tx, ctrl_rx) = mpsc::channel::<ParentToProxyControl>();
    let newer_client = DockProxyIpcClient::connect_with_auth_token(
        &sock,
        utf8_key.clone(),
        5,
        sha.clone(),
        gen5_token,
        IpcClientCallbacks {
            on_control_message: Some(Arc::new(move |m| {
                let _ = ctrl_tx.send(m);
            })),
            ..Default::default()
        },
    )
    .expect("connect utf8 gen 5");
    assert_eq!(
        conn_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("utf8 connected"),
        utf8_key
    );

    // 2. 旧代次 (generation=3 < 5) 迟到握手必须被拒连，且不得覆写或关闭 generation=5 通道。
    let gen3_token = generate_auth_token();
    server.register_expected_child(&utf8_key, 3, gen3_token.clone(), std::process::id());
    let (stale_disc_tx, stale_disc_rx) = mpsc::channel::<()>();
    let stale_client = DockProxyIpcClient::connect_with_auth_token(
        &sock,
        utf8_key.clone(),
        3,
        sha,
        gen3_token,
        IpcClientCallbacks {
            on_disconnected: Some(Arc::new(move || {
                let _ = stale_disc_tx.send(());
            })),
            ..Default::default()
        },
    )
    .expect("connect stale gen 3");
    stale_disc_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("stale generation must be rejected");
    assert_eq!(server.rejected_handshakes(), 1);

    // 新代次通道仍然健在且正常收发控制帧。
    server.send_control(
        &utf8_key,
        &ParentToProxyControl::SetDebugHud { enabled: true },
    );
    assert_eq!(
        ctrl_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("newer channel stays alive"),
        ParentToProxyControl::SetDebugHud { enabled: true }
    );

    stale_client.stop();
    newer_client.stop();
    server.stop();
}
