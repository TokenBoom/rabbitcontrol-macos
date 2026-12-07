//! Item 3 回归测试：
//! 1. `DockProxyIpcServer` 早期视频暂存与绑定先排空再暴露路由（不丢首帧 IDR，保持 `NoRoute` 契约）；
//! 2. 断链 `pre_route`（孤立 P 帧）通过 `bind_window_route_for_session` 触发锁外断链回调；
//! 3. `DockProxyCoordinator::handle_topology_update_for_session` 重入检查 `is_watch_only_for_session` 零同线程自死锁；
//! 4. `unbind_window_route_for_session` 清理残留预路由缓冲；
//! 5. `effective_macos_window_level` 原生菜单层级提升至 `NSPopUpMenuWindowLevel (101)`。

use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::Duration;

use rc_client_core::display_ctrl::{
    DisplayControlMsg, WindowKind, WindowTopologyItem, WindowTopologyState,
};
use rc_dock_proxy_macos::ipc::{
    generate_auth_token, DockProxyIpcClient, DockProxyIpcServer, EncodedVideoPacket,
    IpcClientCallbacks, IpcServerCallbacks,
};
use rc_dock_proxy_macos::manager::{
    DockProxyActionSink, DockProxyConfig, DockProxyCoordinator, DEFAULT_SESSION_ID,
};
use rc_dock_proxy_macos::proxy_window::{effective_macos_window_level, WindowLevelKind};
use rc_encode::Codec;
use rc_session::WindowEncodedFrame;
use rc_types::{FrameSeq, Timestamp};

fn private_test_sock(tag: &str) -> PathBuf {
    let dir = PathBuf::from(format!(
        "/tmp/rc-mvis-{tag}-{}",
        &uuid::Uuid::new_v4().to_string()[..8]
    ));
    std::fs::create_dir_all(&dir).expect("create sock dir");
    dir.join("d.sock")
}

fn temp_test_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rc-mvis-{tag}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn make_encoded_frame(stream_id: u8, seq: u64, is_idr: bool) -> WindowEncodedFrame {
    WindowEncodedFrame {
        stream_id,
        frame_seq: FrameSeq(seq),
        codec: Codec::Hevc,
        is_idr,
        capture_ts: Timestamp(1000 + seq as u32),
        encode_done_ts: Timestamp(1010 + seq as u32),
        data: vec![
            0,
            0,
            0,
            1,
            if is_idr { 0x26 } else { 0x02 },
            stream_id,
            seq as u8,
        ],
    }
}

fn make_menu_window(
    window_id: u32,
    stream_id: u8,
    app_id: &str,
    parent_window_id: Option<u32>,
) -> WindowTopologyItem {
    WindowTopologyItem {
        window_id,
        stream_id,
        app_id: app_id.to_string(),
        parent_window_id,
        kind: WindowKind::Menu,
        state: WindowTopologyState::Normal,
        rel_x: 120,
        rel_y: 80,
        rel_w: 220,
        rel_h: 180,
        scale_factor: 200,
        title: String::new(),
        z_order: 2,
        resizable: false,
        is_overlay_preview: false,
        live_icon_hash: None,
        content_inset: None,
    }
}

#[test]
fn effective_macos_window_level_promotes_native_menu_to_popup_menu_level() {
    assert_eq!(
        effective_macos_window_level(WindowLevelKind::Normal, false),
        0
    );
    assert_eq!(
        effective_macos_window_level(WindowLevelKind::Normal, true),
        0
    );
    assert_eq!(
        effective_macos_window_level(WindowLevelKind::FloatingPopover, false),
        3
    );
    assert_eq!(
        effective_macos_window_level(WindowLevelKind::FloatingPopover, true),
        101
    );
    assert_eq!(
        effective_macos_window_level(WindowLevelKind::OverlayPreview, false),
        101
    );
    assert_eq!(
        effective_macos_window_level(WindowLevelKind::OverlayPreview, true),
        101
    );
}

#[test]
fn ipc_server_pre_route_flushes_idr_and_p_fifo_on_bind_and_keeps_no_route_contract() {
    let sock = private_test_sock("pre-fifo");
    let sha = "d".repeat(64);
    let locked = Arc::new(AtomicBool::new(false));
    let watch_only = Arc::new(AtomicBool::new(false));

    let (conn_tx, conn_rx) = mpsc::channel::<String>();
    let (broken_tx, broken_rx) = mpsc::channel::<(u64, u32, u8)>();
    let server = DockProxyIpcServer::bind(
        sock.clone(),
        sha.clone(),
        locked,
        watch_only,
        IpcServerCallbacks {
            on_child_connected: Some(Arc::new(move |app_id, _pid| {
                let _ = conn_tx.send(app_id.to_string());
            })),
            on_session_video_chain_broken: Some(Arc::new(move |sid, wid, stream_id| {
                let _ = broken_tx.send((sid, wid, stream_id));
            })),
            ..Default::default()
        },
    )
    .expect("bind ipc server");

    let app_key = "com.example.menuapp";
    let token = generate_auth_token();
    server.register_expected_child(app_key, 1, token.clone(), std::process::id());

    let (vid_tx, vid_rx) = mpsc::channel::<EncodedVideoPacket>();
    let client = DockProxyIpcClient::connect_with_auth_token(
        &sock,
        app_key.to_string(),
        1,
        sha,
        token,
        IpcClientCallbacks {
            on_video_packet: Some(Arc::new(move |pkt| {
                let _ = vid_tx.send(pkt);
            })),
            ..Default::default()
        },
    )
    .expect("connect ipc client");
    assert_eq!(
        conn_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("connected"),
        app_key
    );

    // 1. 绑定路由前到达的 IDR + P 帧：返回 `false` (`NoRoute`) 兼容旧契约，但内部已安全暂存。
    assert!(!server.forward_window_frame_fast_for_session(
        DEFAULT_SESSION_ID,
        make_encoded_frame(5, 101, true),
    ));
    assert!(!server.forward_window_frame_fast_for_session(
        DEFAULT_SESSION_ID,
        make_encoded_frame(5, 102, false),
    ));

    server.bind_window_route_for_session(DEFAULT_SESSION_ID, 9001, 5, app_key, (320, 240));

    // 绑定后再发一帧 P2，确认顺序严格 `[101 (IDR), 102 (P1), 103 (P2)]` 且携带真实 `window_id = 9001`。
    assert!(server.forward_window_frame_fast_for_session(
        DEFAULT_SESSION_ID,
        make_encoded_frame(5, 103, false),
    ));

    let r1 = vid_rx.recv_timeout(Duration::from_secs(2)).expect("r1");
    let r2 = vid_rx.recv_timeout(Duration::from_secs(2)).expect("r2");
    let r3 = vid_rx.recv_timeout(Duration::from_secs(2)).expect("r3");
    assert_eq!(
        (r1.window_id, r1.timestamp_us, r1.is_keyframe()),
        (9001, 101, true)
    );
    assert_eq!(
        (r2.window_id, r2.timestamp_us, r2.is_keyframe()),
        (9001, 102, false)
    );
    assert_eq!(
        (r3.window_id, r3.timestamp_us, r3.is_keyframe()),
        (9001, 103, false)
    );
    assert!(
        broken_rx.try_recv().is_err(),
        "clean IDR+P pre-route must not fire broken callback"
    );

    // 2. 孤立 P 帧触发 broken，在 `bind_window_route_for_session` 时回调断链补发 IDR。
    assert!(!server.forward_window_frame_fast_for_session(
        DEFAULT_SESSION_ID,
        make_encoded_frame(6, 201, false),
    ));
    server.bind_window_route_for_session(DEFAULT_SESSION_ID, 9002, 6, app_key, (320, 240));
    assert_eq!(
        broken_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("broken callback"),
        (DEFAULT_SESSION_ID, 9002, 6)
    );

    // 3. `unbind_window_route_for_session` 应同步清理已绑定流对应的预路由状态，后续重绑不会冲刷旧帧。
    server.unbind_window_route_for_session(DEFAULT_SESSION_ID, 9001);
    assert!(
        vid_rx.recv_timeout(Duration::from_millis(80)).is_err(),
        "no stray video expected after unbind"
    );

    client.stop();
    server.stop();
}

struct ReentrantIdrSink {
    coord: OnceLock<Arc<DockProxyCoordinator>>,
    idr_reqs: Mutex<Vec<(u64, u8, u8)>>,
}

impl DockProxyActionSink for ReentrantIdrSink {
    fn send_window_ctrl_for_session(&self, session_id: u64, msg: DisplayControlMsg) {
        // 故意在回调里重入访问 `Coordinator::inner`（模拟 `rc-ui` sink），验证绝不同线程自死锁！
        if let Some(coord) = self.coord.get() {
            let _ = coord.is_watch_only_for_session(session_id);
        }
        if let DisplayControlMsg::WindowRequestIdr { stream_id, reason } = msg {
            self.idr_reqs
                .lock()
                .expect("lock idr_reqs")
                .push((session_id, stream_id, reason));
        }
    }
}

#[test]
fn coordinator_broken_pre_route_requests_idr_outside_inner_lock_without_deadlock() {
    let cache_root = temp_test_dir("coord-idr").join("DockProxies");
    let sock = private_test_sock("coord-idr");
    let sink = Arc::new(ReentrantIdrSink {
        coord: OnceLock::new(),
        idr_reqs: Mutex::new(Vec::new()),
    });
    let fixed_sha = Arc::new("a".repeat(64));
    let cfg = DockProxyConfig {
        cache_root: cache_root.clone(),
        socket_path: Some(sock),
        brand_icon_png: None,
        spawn_processes: false,
        exe_sha_provider: Some(Arc::new(move || Ok((*fixed_sha).clone()))),
    };
    let coord = Arc::new(
        DockProxyCoordinator::with_config(cfg, Arc::clone(&sink) as Arc<dyn DockProxyActionSink>)
            .expect("create coordinator"),
    );
    let _ = sink.coord.set(Arc::clone(&coord));

    let sid = 42u64;
    let app_id = "com.example.finder";
    coord.register_app_metadata_for_session(sid, app_id, "Finder", None);

    // 在菜单窗口拓扑到达前，先注入一帧孤立 P 帧（stream_id = 12），触发 `pre_route.broken = true`。
    let frame_sink = DockProxyCoordinator::make_window_frame_sink_for_session(coord.clone(), sid);
    frame_sink(WindowEncodedFrame {
        stream_id: 12,
        frame_seq: FrameSeq(999),
        codec: Codec::Hevc,
        is_idr: false,
        capture_ts: Timestamp(1000),
        encode_done_ts: Timestamp(1010),
        data: vec![0, 0, 0, 1, 0x02, 0x01],
    });

    // 拓扑更新到达并绑定 stream_id = 12：必须在释放 `Coordinator::inner` 锁后再发 `WindowRequestIdr { 12, 0 }`，
    // `ReentrantIdrSink` 重入调用 `is_watch_only_for_session(sid)` 必须立刻返回、绝不死锁。
    let menu = make_menu_window(5001, 12, app_id, None);
    coord
        .handle_topology_update_for_session(sid, 1, &[menu])
        .expect("topology update must succeed without deadlock");

    let reqs = sink.idr_reqs.lock().expect("lock idr_reqs").clone();
    assert_eq!(reqs, vec![(sid, 12, 0)]);

    coord.shutdown_all();
    let _ = std::fs::remove_dir_all(cache_root.parent().unwrap_or(&cache_root));
}
