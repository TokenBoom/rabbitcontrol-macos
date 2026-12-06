//! 多设备并发单应用 Dock 代理（1-to-N）隔离与路由集成测试。

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rc_client_core::display_ctrl::{
    DisplayControlMsg, WindowKind, WindowTopologyItem, WindowTopologyState,
};
use rc_dock_proxy_macos::{
    configure_with_coordinator_for_sessions, decode_proxy_key, encode_proxy_key,
    handle_notification_click_event_for_session, DockProxyActionSink, DockProxyConfig,
    DockProxyCoordinator, DockProxyIpcClient, IpcClientCallbacks, ProxyInputPayload,
    ProxyToParentControl, MAX_DOCK_PROXY_SLOTS,
};
use rc_encode::Codec;
use rc_input::InputEvent;
use rc_session::WindowEncodedFrame;
use rc_types::{FrameSeq, Timestamp};

fn temp_test_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::path::PathBuf::from(format!(
        "/tmp/rc-dpm-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
            % 1_000_000
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn make_topology_item(
    app_id: &str,
    title: &str,
    window_id: u32,
    stream_id: u8,
) -> WindowTopologyItem {
    WindowTopologyItem {
        window_id,
        stream_id,
        app_id: app_id.to_string(),
        title: title.to_string(),
        kind: WindowKind::Main,
        parent_window_id: None,
        rel_x: 0,
        rel_y: 0,
        rel_w: 800,
        rel_h: 600,
        scale_factor: 200,
        z_order: 1,
        state: WindowTopologyState::Normal,
        resizable: true,
        is_overlay_preview: false,
        content_inset: None,
        live_icon_hash: None,
    }
}

#[derive(Default)]
struct RecordingMultiSink {
    inputs: Mutex<Vec<(u64, u32)>>,
    list_changes: Mutex<Vec<(u64, Vec<String>)>>,
    ctrls: Mutex<Vec<(u64, DisplayControlMsg)>>,
}

impl DockProxyActionSink for RecordingMultiSink {
    fn send_window_input_for_session(&self, session_id: u64, window_id: u32, _event: InputEvent) {
        self.inputs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((session_id, window_id));
    }

    fn send_window_ctrl_for_session(&self, session_id: u64, msg: DisplayControlMsg) {
        self.ctrls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((session_id, msg));
    }

    fn on_proxy_list_changed_for_session(&self, session_id: u64, active_apps: Vec<String>) {
        self.list_changes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((session_id, active_apps));
    }
}

#[test]
fn proxy_key_roundtrip_and_legacy_compat() {
    assert_eq!(encode_proxy_key(0, "com.apple.Safari"), "com.apple.Safari");
    assert_eq!(
        decode_proxy_key("com.apple.Safari"),
        (0, "com.apple.Safari")
    );

    let k1 = encode_proxy_key(1, "com.apple.Safari");
    let k2 = encode_proxy_key(2, "com.apple.Safari");
    assert_eq!(k1, "s1:com.apple.Safari");
    assert_eq!(k2, "s2:com.apple.Safari");
    assert_ne!(k1, k2);
    assert_eq!(decode_proxy_key(&k1), (1, "com.apple.Safari"));
    assert_eq!(decode_proxy_key(&k2), (2, "com.apple.Safari"));
    assert_eq!(
        decode_proxy_key("s0:com.apple.Safari"),
        (0, "s0:com.apple.Safari")
    );
    assert_eq!(
        decode_proxy_key("s01:com.apple.Safari"),
        (0, "s01:com.apple.Safari")
    );
    assert_eq!(decode_proxy_key("s1:"), (0, "s1:"));
    assert_eq!(
        decode_proxy_key("sabc:com.apple.Safari"),
        (0, "sabc:com.apple.Safari")
    );
}

#[test]
fn concurrent_sessions_isolate_same_app_same_wid_same_stream_and_watch_only() {
    assert_eq!(MAX_DOCK_PROXY_SLOTS, 16);
    let dir = temp_test_dir("iso");
    let sock = dir.join("dock.sock");
    let sink = Arc::new(RecordingMultiSink::default());
    let coord = Arc::new(
        DockProxyCoordinator::with_config(
            DockProxyConfig {
                cache_root: dir.join("cache"),
                socket_path: Some(sock.clone()),
                brand_icon_png: None,
                spawn_processes: false,
                exe_sha_provider: Some(Arc::new(|| Ok("sha-test-multi".to_string()))),
            },
            sink.clone(),
        )
        .expect("init coordinator"),
    );

    coord.set_remote_device_name_for_session(1, Some("MacA".to_string()));
    coord.set_remote_device_name_for_session(2, Some("MacB".to_string()));
    coord.register_app_metadata_for_session(1, "com.apple.Safari", "Safari", None);
    coord.register_app_metadata_for_session(2, "com.apple.Safari", "Safari", None);

    // 两个远端设备均打开 Safari，且远端 window_id=100、stream_id=1 完全冲突。
    let item_a = make_topology_item("com.apple.Safari", "Safari", 100, 1);
    let item_b = make_topology_item("com.apple.Safari", "Safari", 100, 1);
    coord
        .handle_topology_update_for_session(1, 1, &[item_a])
        .expect("topo sid 1");
    coord
        .handle_topology_update_for_session(2, 1, &[item_b])
        .expect("topo sid 2");

    let (slot1, w1) = coord
        .proxy_wrapper_info_for_session(1, "com.apple.Safari")
        .expect("sid 1 wrapper");
    let (slot2, w2) = coord
        .proxy_wrapper_info_for_session(2, "com.apple.Safari")
        .expect("sid 2 wrapper");
    assert_ne!(
        slot1, slot2,
        "concurrent sessions must occupy distinct slots"
    );
    let plist1 =
        std::fs::read_to_string(w1.app_bundle_dir.join("Contents/Info.plist")).expect("plist1");
    let plist2 =
        std::fs::read_to_string(w2.app_bundle_dir.join("Contents/Info.plist")).expect("plist2");
    assert!(plist1.contains("MacA"), "plist1={plist1}");
    assert!(plist2.contains("MacB"), "plist2={plist2}");

    // 模拟两个子进程分别连接 UDS，验证视频帧严格按 `(sid, stream_id)` 隔离投递。
    let rx_frames_s1 = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let rx_frames_s2 = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let r1 = rx_frames_s1.clone();
    let r2 = rx_frames_s2.clone();

    let client1 = DockProxyIpcClient::connect(
        &sock,
        encode_proxy_key(1, "com.apple.Safari"),
        1,
        "sha-test-multi".to_string(),
        IpcClientCallbacks {
            on_video_packet: Some(Arc::new(move |pkt| {
                r1.lock().unwrap_or_else(|e| e.into_inner()).push(pkt.data);
            })),
            ..IpcClientCallbacks::default()
        },
    )
    .expect("connect client 1");
    let client2 = DockProxyIpcClient::connect(
        &sock,
        encode_proxy_key(2, "com.apple.Safari"),
        2,
        "sha-test-multi".to_string(),
        IpcClientCallbacks {
            on_video_packet: Some(Arc::new(move |pkt| {
                r2.lock().unwrap_or_else(|e| e.into_inner()).push(pkt.data);
            })),
            ..IpcClientCallbacks::default()
        },
    )
    .expect("connect client 2");

    // 等待双边握手完成。
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if coord
            .ipc_server()
            .child_pid(&encode_proxy_key(1, "com.apple.Safari"))
            .is_some()
            && coord
                .ipc_server()
                .child_pid(&encode_proxy_key(2, "com.apple.Safari"))
                .is_some()
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    let sink1 = DockProxyCoordinator::make_window_frame_sink_for_session(coord.clone(), 1);
    let sink2 = DockProxyCoordinator::make_window_frame_sink_for_session(coord.clone(), 2);
    sink1(WindowEncodedFrame {
        stream_id: 1,
        frame_seq: FrameSeq(10),
        codec: Codec::H264,
        is_idr: true,
        capture_ts: Timestamp(1000),
        encode_done_ts: Timestamp(1050),
        data: b"FRAME_FROM_DEVICE_A".to_vec(),
    });
    sink2(WindowEncodedFrame {
        stream_id: 1,
        frame_seq: FrameSeq(20),
        codec: Codec::H264,
        is_idr: true,
        capture_ts: Timestamp(2000),
        encode_done_ts: Timestamp(2050),
        data: b"FRAME_FROM_DEVICE_B".to_vec(),
    });

    let wait_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < wait_deadline {
        let len1 = rx_frames_s1.lock().unwrap_or_else(|e| e.into_inner()).len();
        let len2 = rx_frames_s2.lock().unwrap_or_else(|e| e.into_inner()).len();
        if len1 >= 1 && len2 >= 1 {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        *rx_frames_s1.lock().unwrap_or_else(|e| e.into_inner()),
        vec![b"FRAME_FROM_DEVICE_A".to_vec()]
    );
    assert_eq!(
        *rx_frames_s2.lock().unwrap_or_else(|e| e.into_inner()),
        vec![b"FRAME_FROM_DEVICE_B".to_vec()]
    );

    // 仅将 sid=1 设为只读观看态：sid=1 输入被安全门禁拦截，sid=2 输入正常路由至 sid=2。
    coord.set_watch_only_for_session(1, true);
    let before_dropped = coord.ipc_server().dropped_by_security_gate();
    let click_msg = ProxyToParentControl::Input {
        window_id: 100,
        event: ProxyInputPayload::MouseButton {
            button: 1,
            pressed: true,
        },
    };
    assert!(client1.send_control(&click_msg));
    assert!(client2.send_control(&click_msg));

    let gate_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < gate_deadline {
        let got_inputs = sink.inputs.lock().unwrap_or_else(|e| e.into_inner()).len();
        let dropped = coord.ipc_server().dropped_by_security_gate();
        if got_inputs >= 1 && dropped > before_dropped {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(coord.ipc_server().dropped_by_security_gate() > before_dropped);
    assert_eq!(
        *sink.inputs.lock().unwrap_or_else(|e| e.into_inner()),
        vec![(2, 100)]
    );

    // 关闭 sid=1 的全部代理，绝不影响 sid=2。
    assert!(coord.shutdown_session_silent(1));
    assert!(!coord.has_active_proxies_for_session(1));
    assert!(coord.has_active_proxies_for_session(2));
    assert_eq!(
        coord.active_app_ids_for_session(2),
        vec!["com.apple.Safari"]
    );

    // 通知点击按 session_id 路由：未打开代理时兜底回调携带精确 session_id。
    let clicked = Arc::new(Mutex::new(Vec::<(u64, String)>::new()));
    let clicked_cb = clicked.clone();
    configure_with_coordinator_for_sessions(
        coord.clone(),
        Some(Arc::new(move |sid, app_id, _wid, _name| {
            clicked_cb
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((sid, app_id));
        })),
    );
    handle_notification_click_event_for_session(
        1,
        "com.apple.Safari".to_string(),
        Some(100),
        "Safari".to_string(),
    );
    assert_eq!(
        *clicked.lock().unwrap_or_else(|e| e.into_inner()),
        vec![(1, "com.apple.Safari".to_string())]
    );

    client1.stop();
    client2.stop();
    coord.shutdown_all();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn multi_session_slot_pool_supports_16_proxies_across_sessions() {
    let dir = temp_test_dir("slots16");
    let coord = DockProxyCoordinator::with_config(
        DockProxyConfig {
            cache_root: dir.join("cache"),
            socket_path: Some(dir.join("dock.sock")),
            brand_icon_png: None,
            spawn_processes: false,
            exe_sha_provider: Some(Arc::new(|| Ok("sha-test-16".to_string()))),
        },
        Arc::new(RecordingMultiSink::default()),
    )
    .expect("init coordinator");

    // 2 台设备各开 8 个应用 = 16 个并发单应用代理（超出原 8 槽上限）。
    let items_s1: Vec<WindowTopologyItem> = (0..8)
        .map(|i| {
            make_topology_item(
                &format!("com.test.app{i}"),
                &format!("App{i}"),
                10 + i,
                (i + 1) as u8,
            )
        })
        .collect();
    let items_s2: Vec<WindowTopologyItem> = (0..8)
        .map(|i| {
            make_topology_item(
                &format!("com.test.app{i}"),
                &format!("App{i}"),
                10 + i,
                (i + 1) as u8,
            )
        })
        .collect();
    coord
        .handle_topology_update_for_session(1, 1, &items_s1)
        .expect("8 proxies on sid 1");
    coord
        .handle_topology_update_for_session(2, 1, &items_s2)
        .expect("8 more proxies on sid 2");
    assert_eq!(coord.active_app_ids_for_session(1).len(), 8);
    assert_eq!(coord.active_app_ids_for_session(2).len(), 8);

    coord.shutdown_all();
    let _ = std::fs::remove_dir_all(&dir);
}
