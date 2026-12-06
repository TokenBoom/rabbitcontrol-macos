//! Item 5B 全量回归与安全/稳定性/性能测试：
//! - SEC-P0-1（0700 私有 UDS 目录、getpeereid + LOCAL_PEERPID、256-bit 令牌、2s 握手超时、死 PID socket 清扫）
//! - STAB-P0-10 / STAB-P0-13 / Proxy P1-8（预握手僵死回收、SlotsExhausted 不阻断 Step 2、metadata 上限与清理、
//!   unbind_window_route 清理 broken_windows、延迟编码融合快路径、远端设备名展示）
//! - PERF-P1-4 / PERF-P1-6（图标合成 OnceLock + 128 LRU 缓存、stat 指纹、双层防丢键/合并指针写队列）
//! - LEAK-P0-1 / SEC-P1-3 / Notifications（悬空符号链接防御、InboundCompleted 断路删盘、死 PID 临时文件清扫、
//!   cleanup_wrapper_dir_safely 严格校验、通知 client_locked 守卫与未打开应用兜底回调）

use std::io::Write;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use rc_client_core::display_ctrl::{WindowKind, WindowTopologyItem, WindowTopologyState};
use rc_client_core::session_bridge::WindowDropUpdateEvent;
use rc_dock_proxy_macos::drag_drop::{
    atomic_swap_placeholder, deliver_promise_file_safely, execute_cancellable_placeholder_swap,
    format_hud_detail_line, format_speed_human, resolve_unique_destination,
    DragOutCoordinatorState,
};
use rc_dock_proxy_macos::icon_compositor::{
    clear_composited_icon_cache, composite_dock_icon_png, composited_icon_cache_len,
    COMPOSITED_ICON_CACHE_CAP,
};
use rc_dock_proxy_macos::ipc::{
    constant_time_eq, decode_control_payload, encode_control_frame, generate_auth_token,
    sweep_stale_socket_files, sweep_stale_temp_artifacts, ChannelQueue, ClientTxQueue,
    DockProxyIpcClient, DockProxyIpcServer, IpcClientCallbacks, IpcServerCallbacks,
    ParentToProxyControl, ProxyInputPayload, ProxyToParentControl, VideoEnqueueOutcome,
    HIGH_PRIORITY_QUEUE_CAP, IPC_FRAME_HEADER_LEN, IPC_PROTOCOL_VERSION,
};
use rc_dock_proxy_macos::manager::{
    build_proxy_app_wrapper, file_stat_fingerprint, DockProxyConfig, DockProxyCoordinator,
    DockProxyError, NoopActionSink, MAX_APP_METADATA_ENTRIES, MAX_DOCK_PROXY_SLOTS,
};
use rc_dock_proxy_macos::notifications::{
    clear_notification_reopen_suppression, configure_with_coordinator_and_fallback,
    handle_notification_click_event, set_unopened_app_click_callback,
};
use rc_dock_proxy_macos::proxy_main::cleanup_wrapper_dir_safely;
use rc_tools::WindowDropDirection;

fn private_sock(tag: &str) -> PathBuf {
    // SAFETY: `getuid()` 无前置条件且线程安全。
    let uid = unsafe { libc::getuid() };
    PathBuf::from(format!(
        "/tmp/rc-d-{uid}/rc-i5b-{tag}-{}.sock",
        &uuid::Uuid::new_v4().to_string()[..8]
    ))
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rc-i5b-{tag}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn make_window(
    window_id: u32,
    stream_id: u8,
    app_id: &str,
    title: &str,
    state: WindowTopologyState,
) -> WindowTopologyItem {
    WindowTopologyItem {
        window_id,
        stream_id,
        app_id: app_id.to_string(),
        parent_window_id: None,
        kind: WindowKind::Main,
        state,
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

fn make_solid_png(width: u32, height: u32, rgba: [u8; 4]) -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, width, height);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut w = enc.write_header().expect("png header");
        let mut pixels = Vec::with_capacity((width * height * 4) as usize);
        for _ in 0..(width * height) {
            pixels.extend_from_slice(&rgba);
        }
        w.write_image_data(&pixels).expect("png data");
    }
    out
}

#[test]
fn sec_p0_1_refuses_world_writable_tmp_and_symlink_dir_and_enforces_token_and_peer_pid() {
    let sha = "a".repeat(64);
    let locked = Arc::new(AtomicBool::new(false));
    let watch_only = Arc::new(AtomicBool::new(false));

    // 1. 绝不允许直接绑定在全局可写 /tmp 根目录。
    let direct_tmp_err = DockProxyIpcServer::bind(
        PathBuf::from(format!("/tmp/rc-evil-{}.sock", uuid::Uuid::new_v4())),
        sha.clone(),
        Arc::clone(&locked),
        Arc::clone(&watch_only),
        IpcServerCallbacks::default(),
    );
    assert!(
        direct_tmp_err.is_err(),
        "binding UDS directly in /tmp must be refused"
    );

    // 2. 绝不允许绑定在符号链接父目录内。
    let root = temp_dir("sym-uds");
    let real_dir = root.join("real");
    let link_dir = root.join("link");
    std::fs::create_dir_all(&real_dir).expect("mkdir real");
    symlink(&real_dir, &link_dir).expect("symlink dir");
    let sym_err = DockProxyIpcServer::bind(
        link_dir.join("rc-dock-1.sock"),
        sha.clone(),
        Arc::clone(&locked),
        Arc::clone(&watch_only),
        IpcServerCallbacks::default(),
    );
    assert!(
        sym_err.is_err(),
        "binding UDS inside symlink directory must be refused"
    );

    // 3. 合法私有 0700 目录：校验目录权限 0700、socket 0600、死 PID socket 清扫。
    let sock = private_sock("auth");
    let sock_dir = sock.parent().expect("sock parent");
    std::fs::create_dir_all(sock_dir).expect("create sock dir");
    let dead_sock = sock_dir.join("rc-dock-999999.sock");
    std::fs::write(&dead_sock, b"").expect("create dead sock placeholder");
    let live_sock = sock_dir.join(format!("rc-dock-{}.sock", std::process::id()));
    std::fs::write(&live_sock, b"").expect("create live sock placeholder");

    let (conn_tx, conn_rx) = mpsc::channel::<(String, u32)>();
    let server = DockProxyIpcServer::bind(
        sock.clone(),
        sha.clone(),
        Arc::clone(&locked),
        Arc::clone(&watch_only),
        IpcServerCallbacks {
            on_child_connected: Some(Arc::new(move |k, pid| {
                let _ = conn_tx.send((k.to_string(), pid));
            })),
            ..Default::default()
        },
    )
    .expect("bind hardened server");

    let dir_mode = std::fs::symlink_metadata(sock_dir)
        .expect("dir meta")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(dir_mode, 0o700);
    assert!(!dead_sock.exists(), "dead-PID socket must be swept on bind");
    assert!(live_sock.exists(), "live-PID socket must NOT be deleted");
    let _ = std::fs::remove_file(&live_sock);

    // 4. 未登记令牌 / 错误令牌 / 不匹配预期 PID 均被拒连。
    assert!(constant_time_eq(b"secret123", b"secret123"));
    assert!(!constant_time_eq(b"secret123", b"secret124"));
    assert!(!constant_time_eq(b"short", b"longer"));

    let (disc1_tx, disc1_rx) = mpsc::channel::<()>();
    let no_token_client = DockProxyIpcClient::connect_with_auth_token(
        &sock,
        "com.example.sec".to_string(),
        1,
        sha.clone(),
        String::new(),
        IpcClientCallbacks {
            on_disconnected: Some(Arc::new(move || {
                let _ = disc1_tx.send(());
            })),
            ..Default::default()
        },
    )
    .expect("connect missing token");
    disc1_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("missing token must be rejected");
    drop(no_token_client);

    let real_token = generate_auth_token();
    assert_eq!(real_token.len(), 64);
    server.register_expected_child("com.example.sec", 2, real_token.clone(), 1); // wrong expected PID
    let (disc2_tx, disc2_rx) = mpsc::channel::<()>();
    let wrong_pid_client = DockProxyIpcClient::connect_with_auth_token(
        &sock,
        "com.example.sec".to_string(),
        2,
        sha.clone(),
        real_token.clone(),
        IpcClientCallbacks {
            on_disconnected: Some(Arc::new(move || {
                let _ = disc2_tx.send(());
            })),
            ..Default::default()
        },
    )
    .expect("connect wrong pid");
    disc2_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("wrong expected PID must be rejected");
    drop(wrong_pid_client);

    // 5. 伪造 Hello.pid = 777777：服务端忽略自报值，校验并使用内核 LOCAL_PEERPID！
    let spoof_token = generate_auth_token();
    server.register_expected_child(
        "com.example.sec",
        3,
        spoof_token.clone(),
        std::process::id(),
    );
    let mut raw_peer = UnixStream::connect(&sock).expect("connect raw peer");
    let hello = encode_control_frame(&ProxyToParentControl::Hello {
        app_key: "com.example.sec".to_string(),
        generation: 3,
        pid: 777_777, // forged self-reported PID
        ipc_protocol_version: IPC_PROTOCOL_VERSION,
        parent_exe_sha256: sha,
        auth_token: spoof_token,
    })
    .expect("encode hello");
    raw_peer.write_all(&hello).expect("send hello");
    let (key, kernel_pid) = conn_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("valid auth accepted");
    assert_eq!(key, "com.example.sec");
    assert_eq!(
        kernel_pid,
        std::process::id(),
        "server must use kernel LOCAL_PEERPID and ignore self-reported Hello.pid"
    );

    // 6. 握手前僵死连接（连上不发 Hello）必须在 2s 超时内自动断连释放 rx 线程。
    let before_rej = server.rejected_handshakes();
    let mut stalled = UnixStream::connect(&sock).expect("connect stalled");
    let mut buf = [0u8; 1];
    let started = Instant::now();
    stalled
        .set_read_timeout(Some(Duration::from_secs(4)))
        .expect("set timeout");
    let read_res = std::io::Read::read(&mut stalled, &mut buf);
    assert!(
        matches!(read_res, Ok(0) | Err(_)),
        "stalled pre-hello peer must be disconnected by 2s read timeout"
    );
    assert!(started.elapsed() >= Duration::from_millis(1500));
    assert!(server.rejected_handshakes() > before_rej);

    drop(raw_peer);
    server.stop();
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn stab_and_proxy_p1_8_slots_exhausted_still_runs_step2_minimized_and_device_name_and_reap() {
    let cache_root = temp_dir("p18").join("DockProxies");
    let sock = private_sock("p18");
    let fixed_sha = Arc::new("7".repeat(64));
    let sha_clone = Arc::clone(&fixed_sha);

    let cfg = DockProxyConfig {
        cache_root: cache_root.clone(),
        socket_path: Some(sock.clone()),
        brand_icon_png: None,
        spawn_processes: false,
        exe_sha_provider: Some(Arc::new(move || Ok((*sha_clone).clone()))),
    };
    let coord =
        DockProxyCoordinator::with_config(cfg, Arc::new(NoopActionSink)).expect("create coord");

    // 1. 远端设备名展示（UX-P1-3）与 metadata 上限 128 校验。
    coord.set_remote_device_name(Some("MacStudio".to_string()));
    assert_eq!(coord.remote_device_name().as_deref(), Some("MacStudio"));
    for i in 0..(MAX_APP_METADATA_ENTRIES + 25) {
        coord.register_app_metadata(&format!("com.meta.app{i}"), &format!("Meta{i}"), None);
    }
    assert_eq!(coord.metadata_cache_len(), MAX_APP_METADATA_ENTRIES);

    // 2. 占满 8 个槽位。
    let mut eight_wins = Vec::new();
    for idx in 0..MAX_DOCK_PROXY_SLOTS {
        let app_id = format!("com.slot.app{idx}");
        coord.register_app_metadata(&app_id, &format!("App{idx}"), None);
        eight_wins.push(make_window(
            100 + idx as u32,
            (idx + 1) as u8,
            &app_id,
            "Main",
            WindowTopologyState::Normal,
        ));
    }
    coord
        .handle_topology_update(1, &eight_wins)
        .expect("8 slots ok");

    // 校验 Info.plist 包含 `"App0 · MacStudio"` 且 cache_root 为 0700。
    let (_, w0) = coord.proxy_wrapper_info("com.slot.app0").expect("app0");
    let plist = std::fs::read_to_string(&w0.info_plist).expect("read plist");
    assert!(
        plist.contains("<string>App0 · MacStudio</string>"),
        "Info.plist must include remote device name: {plist}"
    );
    let cache_mode = std::fs::symlink_metadata(&cache_root)
        .expect("cache meta")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(cache_mode, 0o700);

    // 连接 app0 客户端以便接收 Step 2 下发的更新消息。
    let (ctrl_tx, ctrl_rx) = mpsc::channel::<ParentToProxyControl>();
    let client0 = DockProxyIpcClient::connect(
        &sock,
        "com.slot.app0".to_string(),
        1,
        (*fixed_sha).clone(),
        IpcClientCallbacks {
            on_control_message: Some(Arc::new(move |m| {
                let _ = ctrl_tx.send(m);
            })),
            ..Default::default()
        },
    )
    .expect("connect app0");
    // 等待握手并排空首轮消息。
    let start = Instant::now();
    while coord.ipc_server().child_pid("com.slot.app0").is_none()
        && start.elapsed() < Duration::from_secs(2)
    {
        std::thread::sleep(Duration::from_millis(10));
    }
    std::thread::sleep(Duration::from_millis(50));
    while ctrl_rx.try_recv().is_ok() {}

    // 3. 第 9 个应用触发 SlotsExhausted，但同时把 app0 的窗口置为 Minimized 并新增第二个窗口：
    //    必须返回 Err(SlotsExhausted) 且 Step 2 仍完整执行并下发给 app0！
    let mut nine_wins = eight_wins.clone();
    nine_wins[0].state = WindowTopologyState::Minimized;
    nine_wins.push(make_window(
        500,
        10,
        "com.slot.app0",
        "SecondWin",
        WindowTopologyState::Normal,
    ));
    nine_wins.push(make_window(
        999,
        11,
        "com.slot.overflow",
        "Overflow",
        WindowTopologyState::Normal,
    ));
    let err = coord
        .handle_topology_update(2, &nine_wins)
        .expect_err("9th app hits SlotsExhausted");
    assert_eq!(err, DockProxyError::SlotsExhausted);

    let mut saw_minimized_100 = false;
    let mut saw_new_500 = false;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && !(saw_minimized_100 && saw_new_500) {
        if let Ok(ParentToProxyControl::WindowTopologyItem { spec }) =
            ctrl_rx.recv_timeout(Duration::from_millis(100))
        {
            if spec.window_id == 100 && spec.minimized {
                saw_minimized_100 = true;
            }
            if spec.window_id == 500 && !spec.minimized {
                saw_new_500 = true;
            }
        }
    }
    assert!(
        saw_minimized_100 && saw_new_500,
        "Step 2 must still update existing active proxies even when Step 1 hits SlotsExhausted"
    );

    // 4. 预握手超时回收（STAB-P0-13）：app1..app7 从未完成 Hello，调用超时 0ms 巡检必须全部回收，仅留已握手的 app0！
    std::thread::sleep(Duration::from_millis(15));
    let reaped = coord.reap_dead_or_hung_proxies_with_timeout(Duration::from_millis(5));
    assert_eq!(reaped, MAX_DOCK_PROXY_SLOTS - 1);
    assert_eq!(coord.active_app_ids(), vec!["com.slot.app0".to_string()]);

    // 5. shutdown_all_silent 必须同时清空 metadata_by_app。
    client0.stop();
    assert!(coord.shutdown_all_silent());
    assert_eq!(coord.metadata_cache_len(), 0);
    let _ = std::fs::remove_dir_all(&cache_root);
}

#[test]
fn perf_p1_4_and_p1_6_icon_cache_stat_fingerprint_and_client_tx_priority_coalescing() {
    // 1. 图标合成 128 条有界 LRU 缓存与自定义品牌 PNG 叠加。
    clear_composited_icon_cache();
    let brand = make_solid_png(64, 64, [80, 40, 220, 255]);
    let icon_a = make_solid_png(32, 32, [200, 30, 30, 255]);
    let first = composite_dock_icon_png(Some(&icon_a), Some(&brand)).expect("first");
    let second = composite_dock_icon_png(Some(&icon_a), Some(&brand)).expect("cached hit");
    assert_eq!(first, second);
    assert_eq!(composited_icon_cache_len(), 1);

    for i in 0..(COMPOSITED_ICON_CACHE_CAP + 16) {
        let png = make_solid_png(8, 8, [(i % 256) as u8, ((i / 4) % 256) as u8, 99, 255]);
        let _ = composite_dock_icon_png(Some(&png), None).expect("composite");
    }
    assert_eq!(composited_icon_cache_len(), COMPOSITED_ICON_CACHE_CAP);

    // 2. 可执行文件快速 stat 指纹校验。
    let dir = temp_dir("statfp");
    let bin = dir.join("fake-bin");
    std::fs::write(&bin, b"v1").expect("write v1");
    let fp1 = file_stat_fingerprint(&bin).expect("fp1");
    assert_eq!(file_stat_fingerprint(&bin).expect("fp1-again"), fp1);
    std::fs::write(&bin, b"v2-longer-binary").expect("write v2");
    let fp2 = file_stat_fingerprint(&bin).expect("fp2");
    assert_ne!(fp1, fp2);

    // 3. ClientTxQueue：海量鼠标移动/像素滚轮绝不挤丢按键/点击/IDR/关闭控制帧，且精确合并与保序！
    let mut q = ClientTxQueue::new();
    for i in 0..5_000u16 {
        assert!(q.push_control(&ProxyToParentControl::Input {
            window_id: 10,
            event: ProxyInputPayload::MouseMove { x: i, y: i + 1 },
        }));
        assert!(q.push_control(&ProxyToParentControl::Input {
            window_id: 10,
            event: ProxyInputPayload::MouseWheelPixel { dx: 1, dy: -2 },
        }));
    }
    assert_eq!(q.pending_mouse_move_len(), 1);
    assert_eq!(q.pending_wheel_pixel_len(), 1);

    // 按下鼠标左键时，必须先将最新 MouseMove(4999, 5000) 与累加 MouseWheelPixel(5000, -10000) 冲刷到高优先队列，再紧跟 MouseButton！
    assert!(q.push_control(&ProxyToParentControl::Input {
        window_id: 10,
        event: ProxyInputPayload::MouseButton {
            button: 0,
            pressed: true,
        },
    }));
    assert!(q.push_control(&ProxyToParentControl::Input {
        window_id: 10,
        event: ProxyInputPayload::Key {
            scancode: 0x1E,
            pressed: false,
            modifiers: 0,
        },
    }));
    assert!(q.push_control(&ProxyToParentControl::RequestIdr {
        stream_id: 2,
        reason: 1,
    }));
    assert!(q.push_control(&ProxyToParentControl::CloseRemoteWindow { window_id: 10 }));

    let mut decoded = Vec::new();
    while let Some(frame) = q.pop_next() {
        let msg: ProxyToParentControl =
            decode_control_payload(&frame[IPC_FRAME_HEADER_LEN..]).expect("decode");
        decoded.push(msg);
    }
    assert_eq!(
        decoded,
        vec![
            ProxyToParentControl::Input {
                window_id: 10,
                event: ProxyInputPayload::MouseMove { x: 4999, y: 5000 },
            },
            ProxyToParentControl::Input {
                window_id: 10,
                event: ProxyInputPayload::MouseWheelPixel {
                    dx: 5_000,
                    dy: -10_000,
                },
            },
            ProxyToParentControl::Input {
                window_id: 10,
                event: ProxyInputPayload::MouseButton {
                    button: 0,
                    pressed: true,
                },
            },
            ProxyToParentControl::Input {
                window_id: 10,
                event: ProxyInputPayload::Key {
                    scancode: 0x1E,
                    pressed: false,
                    modifiers: 0,
                },
            },
            ProxyToParentControl::RequestIdr {
                stream_id: 2,
                reason: 1,
            },
            ProxyToParentControl::CloseRemoteWindow { window_id: 10 },
        ]
    );

    // 4. ChannelQueue::push_video_lazy 断链后绝不调用编码闭包，且 remove_window 清除断链态。
    let mut cq = ChannelQueue::new();
    cq.mark_window_broken(42);
    let encode_calls = AtomicUsize::new(0);
    let out = cq.push_video_lazy(42, false, || {
        encode_calls.fetch_add(1, Ordering::AcqRel);
        vec![1, 2, 3]
    });
    assert_eq!(out, VideoEnqueueOutcome::DroppedWhileBroken);
    assert_eq!(encode_calls.load(Ordering::Acquire), 0);
    cq.remove_window(42);
    assert!(!cq.is_window_broken(42));

    // 5. 新增协议消息与门禁校验。
    assert!(ProxyToParentControl::CancelIncomingDrop { blob_id: 1 }.is_write_or_interaction());
    assert!(ProxyToParentControl::QuitRemoteApp.is_write_or_interaction());
    assert!(!ProxyToParentControl::DetachWindow { window_id: 1 }.is_write_or_interaction());
    let reconnecting = ParentToProxyControl::SetReconnecting {
        active: true,
        attempt: 2,
        max_attempts: 5,
    };
    let locked_msg = ParentToProxyControl::SetHostScreenLocked { locked: true };
    let r_bytes = encode_control_frame(&reconnecting).expect("encode reconnecting");
    let l_bytes = encode_control_frame(&locked_msg).expect("encode locked");
    assert_eq!(
        decode_control_payload::<ParentToProxyControl>(&r_bytes[IPC_FRAME_HEADER_LEN..]).unwrap(),
        reconnecting
    );
    assert_eq!(
        decode_control_payload::<ParentToProxyControl>(&l_bytes[IPC_FRAME_HEADER_LEN..]).unwrap(),
        locked_msg
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn leak_p0_1_sec_p1_3_drag_drop_symlinks_cleanup_sweep_wrapper_and_notifications() {
    let dir = temp_dir("sec-drop");

    // 1. 悬空符号链接防御（SEC-P1-3）：resolve_unique_destination 与 atomic_swap_placeholder 绝不跟随悬空符号链接！
    let outside_target = dir.join("should-never-be-created.txt");
    let dest_dir = dir.join("dest");
    std::fs::create_dir_all(&dest_dir).expect("mkdir dest");
    let dangling = dest_dir.join("report.pdf");
    symlink(&outside_target, &dangling).expect("create dangling symlink");
    assert_eq!(
        resolve_unique_destination(&dest_dir, "report.pdf"),
        dest_dir.join("report (2).pdf")
    );

    let inbox = dir.join("inbox.bin");
    std::fs::write(&inbox, b"real-pdf-bytes").expect("write inbox");
    let swapped =
        atomic_swap_placeholder(None, &inbox, "report.pdf", &dest_dir).expect("safe swap");
    assert_eq!(swapped, dest_dir.join("report (2).pdf"));
    assert!(
        !outside_target.exists(),
        "atomic_swap_placeholder must NEVER follow dangling symlink"
    );
    assert_eq!(
        std::fs::read(&swapped).expect("read swapped"),
        b"real-pdf-bytes"
    );

    // 符号链接 inbox 文件必须被拒绝。
    let sym_inbox = dir.join("sym-inbox.bin");
    symlink(&swapped, &sym_inbox).expect("symlink inbox");
    assert!(atomic_swap_placeholder(None, &sym_inbox, "evil.pdf", &dest_dir).is_err());

    // 2. 快路径完成清理、全量清理目标与 HUD 速率文案。
    let mut state = DragOutCoordinatorState::new();
    state.register_started(11, "fast.zip", 2 * 1024 * 1024, 1000);
    state.claim_for_drag_out(11);
    state.update_progress(11, 1024 * 1024, 2 * 1024 * 1024, 1500);
    let rec = state.record(11).expect("rec 11");
    let detail = format_hud_detail_line(rec);
    assert!(detail.contains("50%"));
    assert!(detail.contains("/s"));
    assert_eq!(format_speed_human(2048.0), "2 KB/s");

    let fast_inbox = dir.join("fast.part");
    std::fs::write(&fast_inbox, b"abc").expect("write fast");
    assert!(state
        .mark_completed(11, fast_inbox.clone(), 3, 1600)
        .is_none());
    let cleaned = state.take_fast_path_completed_cleanup(11);
    assert_eq!(cleaned, Some(fast_inbox));
    assert!(state.record(11).is_none());

    state.register_started(12, "leftover.bin", 100, 1000);
    assert_eq!(state.drain_all_cleanup_targets().len(), 1);
    assert!(state.record(12).is_none());

    // 3. 启动期死 PID `.part`、过期 `rc-notif-icons/*.png` 与死 PID `.sock` 清扫。
    let sweep_root = temp_dir("sweep");
    let dead_part = sweep_root.join("rc-wdrop-999999-abc.part");
    let live_part = sweep_root.join(format!("rc-wdrop-{}-abc.part", std::process::id()));
    std::fs::write(&dead_part, b"stale").expect("dead part");
    std::fs::write(&live_part, b"live").expect("live part");
    let notif_dir = sweep_root.join("rc-notif-icons");
    std::fs::create_dir_all(&notif_dir).expect("mkdir notif");
    let stale_png = notif_dir.join("old.png");
    std::fs::write(&stale_png, b"png").expect("stale png");
    let dead_sock = sweep_root.join("rc-dock-999999.sock");
    std::fs::write(&dead_sock, b"").expect("dead sock");

    assert_eq!(sweep_stale_socket_files(&sweep_root), 1);
    assert!(!dead_sock.exists());

    std::thread::sleep(Duration::from_millis(20));
    let swept = sweep_stale_temp_artifacts(&sweep_root, Duration::from_millis(10));
    assert_eq!(swept, 2);
    assert!(!dead_part.exists());
    assert!(live_part.exists());
    assert!(!stale_png.exists());

    // 4. cleanup_wrapper_dir_safely 必须严格使用 `&&` + 非符号链接 + 合法父目录。
    let desktop_slot = dir.join("Desktop").join("slot0");
    std::fs::create_dir_all(&desktop_slot).expect("mkdir desktop slot");
    assert!(!cleanup_wrapper_dir_safely(&desktop_slot));
    assert!(desktop_slot.exists());

    let dp_root = dir.join("DockProxies");
    let not_slot = dp_root.join("important");
    std::fs::create_dir_all(&not_slot).expect("mkdir important");
    assert!(!cleanup_wrapper_dir_safely(&not_slot));
    assert!(not_slot.exists());

    let victim = dir.join("victim");
    std::fs::create_dir_all(&victim).expect("mkdir victim");
    let sym_slot = dp_root.join("slot0");
    symlink(&victim, &sym_slot).expect("symlink slot0");
    assert!(!cleanup_wrapper_dir_safely(&sym_slot));
    assert!(victim.exists());

    let valid_slot = dp_root.join("slot4");
    std::fs::create_dir_all(&valid_slot).expect("mkdir valid slot4");
    assert!(cleanup_wrapper_dir_safely(&valid_slot));
    assert!(!valid_slot.exists());

    // 5. manager::handle_drop_event(InboundCompleted) 在无路由时立即删盘防泄漏 + 通知 client_locked 守卫与兜底回调。
    let cache_root = temp_dir("notif-drop").join("DockProxies");
    let cfg = DockProxyConfig {
        cache_root: cache_root.clone(),
        socket_path: Some(private_sock("notif")),
        brand_icon_png: None,
        spawn_processes: false,
        exe_sha_provider: Some(Arc::new(|| Ok("8".repeat(64)))),
    };
    let coord =
        Arc::new(DockProxyCoordinator::with_config(cfg, Arc::new(NoopActionSink)).expect("coord"));

    let orphan_temp = dir.join("orphan-completed.part");
    std::fs::write(&orphan_temp, b"orphan-payload").expect("write orphan");
    coord.handle_drop_event(&WindowDropUpdateEvent::InboundCompleted {
        blob_id: 88,
        direction: WindowDropDirection::DragOut,
        window_id: 9999, // unrouted window
        x: 0,
        y: 0,
        filename: "orphan.bin".to_string(),
        total_bytes: 14,
        temp_path: orphan_temp.to_string_lossy().to_string(),
    });
    assert!(
        !orphan_temp.exists(),
        "unrouted InboundCompleted must delete temp_path immediately"
    );

    // 通知点击守卫与未打开代理应用兜底回调。
    type FallbackHits = Arc<Mutex<Vec<(String, Option<u32>, String)>>>;
    let fallback_hits: FallbackHits = Arc::new(Mutex::new(Vec::new()));
    let hits_clone = Arc::clone(&fallback_hits);
    configure_with_coordinator_and_fallback(
        Arc::clone(&coord),
        Some(Arc::new(move |app_id, wid, name| {
            hits_clone.lock().unwrap().push((app_id, wid, name));
        })),
    );
    clear_notification_reopen_suppression();

    // 锁屏态：点击通知不得触发兜底回调。
    coord.set_client_locked(true);
    handle_notification_click_event("com.unopened.app".to_string(), Some(7), "Mail".to_string());
    assert!(
        fallback_hits.lock().unwrap().is_empty(),
        "locked client must ignore notification click fallback"
    );

    // 解锁态：代理尚未打开 -> activate_and_focus 返回 false -> 触发 on_unopened_app_clicked。
    coord.set_client_locked(false);
    handle_notification_click_event("com.unopened.app".to_string(), Some(7), "Mail".to_string());
    assert_eq!(
        *fallback_hits.lock().unwrap(),
        vec![("com.unopened.app".to_string(), Some(7), "Mail".to_string())]
    );
    set_unopened_app_click_callback(None);
    clear_notification_reopen_suppression();

    // build_proxy_app_wrapper 也直接验证 remote_device_name 渲染。
    let exe = std::env::current_exe().expect("current_exe");
    let png = composite_dock_icon_png(None, None).expect("png");
    let built = build_proxy_app_wrapper(&cache_root, 0, "WeChat", Some("OfficeMac"), &exe, &png)
        .expect("build wrapper");
    let plist_body = std::fs::read_to_string(&built.info_plist).expect("read plist");
    assert!(plist_body.contains("WeChat · OfficeMac"));

    let _ = std::fs::remove_dir_all(&cache_root);
    let _ = std::fs::remove_dir_all(&sweep_root);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn p0_2_terminate_for_generation_never_kills_newer_generation() {
    let sock = private_sock("p02-gen");
    let sha = "e".repeat(64);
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
    .expect("bind server");

    let app_key = "com.example.genrace";

    // 1. 预登记新代次 G+1 = 2 且写入冷启动缓冲与窗口路由，随后对旧代次 G = 1 执行拆除：
    //    不得移除 G+1 的 expected_children、pending_by_app 或路由！
    let token_g2 = generate_auth_token();
    server.register_expected_child(app_key, 2, token_g2.clone(), std::process::id());
    server.bind_window_route(701, 7, app_key, (1280, 720));
    server.send_control(
        app_key,
        &ParentToProxyControl::SetAudioMuted { muted: true },
    );
    assert!(server.has_pending_for(app_key));

    server.terminate_and_remove_app_channel_for_generation(app_key, 1);
    assert!(
        server.has_pending_for(app_key),
        "tearing down older gen 1 must not clear pending buffer owned by newer gen 2"
    );

    // 2. G+1 = 2 正常握手上线，应完整收到冷启动缓冲消息。
    let (ctrl_tx, ctrl_rx) = mpsc::channel::<ParentToProxyControl>();
    let (disc_tx, disc_rx) = mpsc::channel::<()>();
    let client_g2 = DockProxyIpcClient::connect_with_auth_token(
        &sock,
        app_key.to_string(),
        2,
        sha,
        token_g2,
        IpcClientCallbacks {
            on_control_message: Some(Arc::new(move |m| {
                let _ = ctrl_tx.send(m);
            })),
            on_disconnected: Some(Arc::new(move || {
                let _ = disc_tx.send(());
            })),
            ..Default::default()
        },
    )
    .expect("connect gen 2");

    assert_eq!(
        conn_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("gen 2 connected"),
        app_key
    );
    assert_eq!(
        ctrl_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("gen 2 receives preserved pending control"),
        ParentToProxyControl::SetAudioMuted { muted: true }
    );

    // 3. 在 G+1 = 2 已在线时再次迟到拆除旧代次 G = 1：不得向 G+1 发送 Terminate 或断开 G+1！
    server.terminate_and_remove_app_channel_for_generation(app_key, 1);
    assert!(
        disc_rx.recv_timeout(Duration::from_millis(120)).is_err(),
        "tearing down gen 1 must never disconnect active gen 2"
    );
    server.send_control(
        app_key,
        &ParentToProxyControl::SetDebugHud { enabled: true },
    );
    assert_eq!(
        ctrl_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("gen 2 remains alive and receives subsequent control"),
        ParentToProxyControl::SetDebugHud { enabled: true }
    );

    // 4. 对匹配代次 G+1 = 2 执行拆除：必须精准断开 G+1 且清理路由。
    server.terminate_and_remove_app_channel_for_generation(app_key, 2);
    disc_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("tearing down matching gen 2 must close channel");
    assert_eq!(server.child_pid(app_key), None);

    client_g2.stop();
    server.stop();
}

#[test]
fn p0_3_and_p1_2_safe_promise_delivery_and_cancellable_background_swap() {
    let dir = temp_dir("p03-p12");
    let dest_dir = dir.join("dest");
    let fallback_dir = dir.join("fallback");
    std::fs::create_dir_all(&dest_dir).expect("mkdir dest");
    std::fs::create_dir_all(&fallback_dir).expect("mkdir fallback");

    // 1. P0-3 正常交付：精确落盘到 dest_path 且成功后才删除 inbox。
    let inbox_ok = dir.join("inbox-ok.bin");
    std::fs::write(&inbox_ok, b"promise-payload").expect("write inbox_ok");
    let dest_ok = dest_dir.join("notes.txt");
    let delivered = deliver_promise_file_safely(&inbox_ok, &dest_ok, "notes.txt", &fallback_dir)
        .expect("deliver ok");
    assert_eq!(delivered, dest_ok);
    assert_eq!(std::fs::read(&dest_ok).expect("read"), b"promise-payload");
    assert!(
        !inbox_ok.exists(),
        "inbox must be removed after successful delivery"
    );

    // 2. P0-3 符号链接防御：dest_path 是悬空符号链接时绝不跟随，回退安全不重名路径。
    let outside = dir.join("outside-secret.txt");
    let sym_dest = dest_dir.join("report.pdf");
    symlink(&outside, &sym_dest).expect("symlink dest");
    let inbox_sym = dir.join("inbox-sym.bin");
    std::fs::write(&inbox_sym, b"pdf-data").expect("write inbox_sym");
    let safe_out = deliver_promise_file_safely(&inbox_sym, &sym_dest, "report.pdf", &fallback_dir)
        .expect("deliver safe fallback");
    assert_eq!(safe_out, dest_dir.join("report (2).pdf"));
    assert!(!outside.exists(), "must never follow symlink at dest_path");
    assert!(!inbox_sym.exists());

    // 3. P0-3 失败保护：目标与回退目录均不可用时返回 Err，且必须保留 inbox 不丢用户数据！
    let inbox_keep = dir.join("inbox-keep.bin");
    std::fs::write(&inbox_keep, b"must-not-lose").expect("write inbox_keep");
    let missing_fallback = dir.join("does-not-exist-fallback");
    let bad_dest = dir.join("does-not-exist-dest").join("important.zip");
    assert!(deliver_promise_file_safely(
        &inbox_keep,
        &bad_dest,
        "important.zip",
        &missing_fallback
    )
    .is_err());
    assert!(
        inbox_keep.exists(),
        "inbox file must be preserved when safe delivery fails"
    );
    assert_eq!(
        std::fs::read(&inbox_keep).expect("read kept"),
        b"must-not-lose"
    );

    // 4. P1-2：mark_completed 移交 inbox_completed_path 与共享 cancel_token；取消时替换前即中止并清盘。
    let mut state = DragOutCoordinatorState::new();
    let ph = dest_dir.join("big.iso.downloading");
    let inbox_bg = dir.join("big.iso.part");
    std::fs::write(&ph, b"").expect("write placeholder");
    std::fs::write(&inbox_bg, b"iso-bytes").expect("write inbox_bg");

    state.register_started(901, "big.iso", 9, 1000);
    state.claim_for_drag_out(901);
    assert!(state.attach_placeholder(901, ph.clone(), None).is_none());
    let swap = state
        .mark_completed(901, inbox_bg.clone(), 9, 1200)
        .expect("must return PendingPlaceholderSwap");
    assert_eq!(swap.inbox_path, inbox_bg);
    assert!(
        state
            .record(901)
            .expect("rec exists")
            .inbox_completed_path
            .is_none(),
        "mark_completed must take inbox_completed_path out of record to avoid cancel race"
    );
    assert!(!swap.cancel_token.load(Ordering::Acquire));

    // 用户在后台替换开始前取消：共享 cancel_token 置 true，且不会提前与后台线程竞争删盘。
    assert!(state.cancel_transfer(901));
    assert!(swap.cancel_token.load(Ordering::Acquire));
    assert!(inbox_bg.exists());

    // 后台线程检测到已取消：返回 Ok(None)，清理占位与 inbox_bg，绝不落盘 big.iso。
    let res = execute_cancellable_placeholder_swap(
        swap.placeholder_path.as_deref(),
        &swap.inbox_path,
        &swap.filename,
        &fallback_dir,
        &swap.cancel_token,
    )
    .expect("cancelled swap returns Ok(None)");
    assert!(res.is_none());
    assert!(!ph.exists());
    assert!(!inbox_bg.exists());
    assert!(!dest_dir.join("big.iso").exists());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn p1_1_cleanup_wrapper_dir_safely_refuses_trailing_slash_symlink() {
    let dir = temp_dir("p11-trailing-sym");
    let dp_root = dir.join("DockProxies");
    std::fs::create_dir_all(&dp_root).expect("mkdir DockProxies");

    let victim = dir.join("victim-data");
    std::fs::create_dir_all(&victim).expect("mkdir victim");
    let precious = victim.join("precious.txt");
    std::fs::write(&precious, b"do-not-delete").expect("write precious");

    let sym_slot = dp_root.join("slot0");
    symlink(&victim, &sym_slot).expect("create symlink slot0");

    // 末尾带 `/` 的符号链接路径：直接对原路径 lstat 在 macOS/POSIX 会跟随符号链接；
    // 必须基于 `canon_parent.join(dir_name)` 检测并严格拒绝！
    let trailing_slash_symlink = PathBuf::from(format!("{}/", sym_slot.display()));
    assert!(
        !cleanup_wrapper_dir_safely(&trailing_slash_symlink),
        "trailing-slash symlink must be rejected"
    );
    assert!(victim.exists(), "victim directory must remain intact");
    assert!(precious.exists(), "victim files must remain intact");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn p1_3_client_tx_queue_last_slot_button_mouse_move_esc_and_ctrl_wheel_ctrl_up() {
    // 1. 最后一槽按键保护：高优先队列只剩 1 槽时，合并中的 MouseMove/MouseWheelPixel 绝不能挤掉 MouseButton！
    let mut q = ClientTxQueue::new();
    for i in 0..(HIGH_PRIORITY_QUEUE_CAP - 1) {
        assert!(q.push_control(&ProxyToParentControl::RequestIdr {
            stream_id: ((i % 200) + 1) as u8,
            reason: 0,
        }));
    }
    assert_eq!(q.high_priority_len(), HIGH_PRIORITY_QUEUE_CAP - 1);

    assert!(q.push_control(&ProxyToParentControl::Input {
        window_id: 55,
        event: ProxyInputPayload::MouseMove { x: 123, y: 456 },
    }));
    assert!(q.push_control(&ProxyToParentControl::Input {
        window_id: 55,
        event: ProxyInputPayload::MouseWheelPixel { dx: 4, dy: -8 },
    }));
    let click = ProxyToParentControl::Input {
        window_id: 55,
        event: ProxyInputPayload::MouseButton {
            button: 0,
            pressed: true,
        },
    };
    assert!(
        q.push_control(&click),
        "MouseButton must be preserved in the final high-priority slot"
    );
    assert_eq!(q.high_priority_len(), HIGH_PRIORITY_QUEUE_CAP);
    assert_eq!(q.pending_mouse_move_len(), 1);
    assert_eq!(q.pending_wheel_pixel_len(), 1);

    let mut last_hp: Option<ProxyToParentControl> = None;
    for _ in 0..HIGH_PRIORITY_QUEUE_CAP {
        let frame = q.pop_next().expect("hp frame");
        last_hp = Some(decode_control_payload(&frame[IPC_FRAME_HEADER_LEN..]).expect("decode"));
    }
    assert_eq!(
        last_hp,
        Some(click),
        "the final high-priority slot must hold MouseButton rather than flushed MouseMove/Wheel"
    );
    // 剩余未冲刷的合并指针与像素滚轮仍完好保留并可后续取出。
    let tail_move: ProxyToParentControl =
        decode_control_payload(&q.pop_next().expect("tail move")[IPC_FRAME_HEADER_LEN..])
            .expect("decode move");
    let tail_wheel: ProxyToParentControl =
        decode_control_payload(&q.pop_next().expect("tail wheel")[IPC_FRAME_HEADER_LEN..])
            .expect("decode wheel");
    assert_eq!(
        tail_move,
        ProxyToParentControl::Input {
            window_id: 55,
            event: ProxyInputPayload::MouseMove { x: 123, y: 456 },
        }
    );
    assert_eq!(
        tail_wheel,
        ProxyToParentControl::Input {
            window_id: 55,
            event: ProxyInputPayload::MouseWheelPixel { dx: 4, dy: -8 },
        }
    );
    assert!(q.pop_next().is_none());

    // 2. MouseMove -> Esc：按键前必须先冲刷最新鼠标位置，确保悬停态/坐标精确。
    let mut q2 = ClientTxQueue::new();
    assert!(q2.push_control(&ProxyToParentControl::Input {
        window_id: 88,
        event: ProxyInputPayload::MouseMove { x: 10, y: 20 },
    }));
    assert!(q2.push_control(&ProxyToParentControl::Input {
        window_id: 88,
        event: ProxyInputPayload::MouseMove { x: 777, y: 888 },
    }));
    assert!(q2.push_control(&ProxyToParentControl::Input {
        window_id: 88,
        event: ProxyInputPayload::Key {
            scancode: 0x01, // Esc
            pressed: true,
            modifiers: 0,
        },
    }));
    let mut out2 = Vec::new();
    while let Some(frame) = q2.pop_next() {
        out2.push(
            decode_control_payload::<ProxyToParentControl>(&frame[IPC_FRAME_HEADER_LEN..])
                .expect("decode"),
        );
    }
    assert_eq!(
        out2,
        vec![
            ProxyToParentControl::Input {
                window_id: 88,
                event: ProxyInputPayload::MouseMove { x: 777, y: 888 },
            },
            ProxyToParentControl::Input {
                window_id: 88,
                event: ProxyInputPayload::Key {
                    scancode: 0x01,
                    pressed: true,
                    modifiers: 0,
                },
            },
        ]
    );

    // 3. Ctrl+Wheel -> CtrlUp：抬起 Ctrl 前必须先冲刷累加像素滚轮，防止缩放在修饰键释放后退化为普通滚动。
    let mut q3 = ClientTxQueue::new();
    assert!(q3.push_control(&ProxyToParentControl::Input {
        window_id: 99,
        event: ProxyInputPayload::MouseWheelPixel { dx: 0, dy: 40 },
    }));
    assert!(q3.push_control(&ProxyToParentControl::Input {
        window_id: 99,
        event: ProxyInputPayload::MouseWheelPixel { dx: 0, dy: 80 },
    }));
    assert!(q3.push_control(&ProxyToParentControl::Input {
        window_id: 99,
        event: ProxyInputPayload::Key {
            scancode: 0x1D, // Left Ctrl
            pressed: false,
            modifiers: 0,
        },
    }));
    let mut out3 = Vec::new();
    while let Some(frame) = q3.pop_next() {
        out3.push(
            decode_control_payload::<ProxyToParentControl>(&frame[IPC_FRAME_HEADER_LEN..])
                .expect("decode"),
        );
    }
    assert_eq!(
        out3,
        vec![
            ProxyToParentControl::Input {
                window_id: 99,
                event: ProxyInputPayload::MouseWheelPixel { dx: 0, dy: 120 },
            },
            ProxyToParentControl::Input {
                window_id: 99,
                event: ProxyInputPayload::Key {
                    scancode: 0x1D,
                    pressed: false,
                    modifiers: 0,
                },
            },
        ]
    );

    // 4. MouseMove -> MouseWheel（行级滚轮）：必须先冲刷最新坐标再滚轮。
    let mut q4 = ClientTxQueue::new();
    assert!(q4.push_control(&ProxyToParentControl::Input {
        window_id: 77,
        event: ProxyInputPayload::MouseMove { x: 300, y: 400 },
    }));
    assert!(q4.push_control(&ProxyToParentControl::Input {
        window_id: 77,
        event: ProxyInputPayload::MouseWheel {
            delta: -3,
            horizontal: false,
        },
    }));
    let mut out4 = Vec::new();
    while let Some(frame) = q4.pop_next() {
        out4.push(
            decode_control_payload::<ProxyToParentControl>(&frame[IPC_FRAME_HEADER_LEN..])
                .expect("decode"),
        );
    }
    assert_eq!(
        out4,
        vec![
            ProxyToParentControl::Input {
                window_id: 77,
                event: ProxyInputPayload::MouseMove { x: 300, y: 400 },
            },
            ProxyToParentControl::Input {
                window_id: 77,
                event: ProxyInputPayload::MouseWheel {
                    delta: -3,
                    horizontal: false,
                },
            },
        ]
    );
}
