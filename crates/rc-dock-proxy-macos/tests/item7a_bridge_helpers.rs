//! Item 7A `rc-dock-proxy-macos` 最小桥接助手集成测试：
//! - `SEC-P0-3`: `classify_os_lock_notification` 与 `OsLockObserver` RAII 生命周期；
//! - `UX-P0-6`: `DockProxyCoordinator::forward_cursor_shape` 转发、空串兜底与锁屏门禁拦截。

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rc_client_core::display_ctrl::{WindowKind, WindowTopologyItem, WindowTopologyState};
use rc_dock_proxy_macos::{
    classify_os_lock_notification, resolve_os_lock_notification, ChannelQueue, DockProxyConfig,
    DockProxyCoordinator, DockProxyIpcClient, IpcClientCallbacks, NoopActionSink,
    OsLockNotificationAction, OsLockObserver, ParentToProxyControl, ProxyToParentControl,
    CHILD_CONTROL_QUEUE_CAP,
};

fn unique_temp_dir(prefix: &str) -> std::path::PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("{prefix}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn make_window_item(window_id: u32, app_id: &str) -> WindowTopologyItem {
    WindowTopologyItem {
        window_id,
        stream_id: 1,
        app_id: app_id.to_string(),
        parent_window_id: None,
        kind: WindowKind::Main,
        state: WindowTopologyState::Normal,
        rel_x: 0,
        rel_y: 0,
        rel_w: 800,
        rel_h: 600,
        scale_factor: 200,
        title: "Test Window".to_string(),
        z_order: 1,
        resizable: true,
        is_overlay_preview: false,
        live_icon_hash: None,
        content_inset: None,
    }
}

#[test]
fn classify_os_lock_notification_maps_lock_sleep_wake_and_unlock_events() {
    assert_eq!(
        classify_os_lock_notification("com.apple.screenIsLocked"),
        Some(OsLockNotificationAction::Lock)
    );
    assert_eq!(
        classify_os_lock_notification("NSWorkspaceWillSleepNotification"),
        Some(OsLockNotificationAction::Lock)
    );
    assert_eq!(
        classify_os_lock_notification("NSWorkspaceSessionDidResignActiveNotification"),
        Some(OsLockNotificationAction::Lock)
    );
    assert_eq!(
        classify_os_lock_notification("com.apple.screenIsUnlocked"),
        Some(OsLockNotificationAction::Unlock)
    );
    assert_eq!(
        classify_os_lock_notification("NSWorkspaceSessionDidBecomeActiveNotification"),
        Some(OsLockNotificationAction::Unlock)
    );
    assert_eq!(
        classify_os_lock_notification("NSWorkspaceDidWakeNotification"),
        Some(OsLockNotificationAction::CheckLockOnWake)
    );
    assert_eq!(classify_os_lock_notification("com.example.unrelated"), None);

    // P0-1：唤醒通知须核验实时控制台解锁态；仅当未锁屏且在控制台时才解除锁定，否则维持锁定。
    assert_eq!(
        resolve_os_lock_notification(OsLockNotificationAction::Lock, || true),
        Some(true)
    );
    assert_eq!(
        resolve_os_lock_notification(OsLockNotificationAction::Unlock, || false),
        Some(false)
    );
    assert_eq!(
        resolve_os_lock_notification(OsLockNotificationAction::CheckLockOnWake, || true),
        Some(false)
    );
    assert_eq!(
        resolve_os_lock_notification(OsLockNotificationAction::CheckLockOnWake, || false),
        None
    );
}

#[test]
fn os_lock_observer_starts_and_stops_cleanly_in_non_bundled_process() {
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_cb = Arc::clone(&calls);
    let observer = OsLockObserver::start(Arc::new(move |_locked| {
        calls_cb.fetch_add(1, Ordering::Relaxed);
    }));
    observer.stop();
    // 二次 stop 必须幂等。
    observer.stop();
    drop(observer);
}

#[test]
fn coordinator_forward_cursor_shape_broadcasts_and_respects_client_lock() {
    let dir = unique_temp_dir("rc-dp-cursor-fwd");
    let sock = dir.join("proxy.sock");
    let coord = DockProxyCoordinator::with_config(
        DockProxyConfig {
            cache_root: dir.join("cache"),
            socket_path: Some(sock.clone()),
            brand_icon_png: None,
            spawn_processes: false,
            exe_sha_provider: None,
        },
        Arc::new(NoopActionSink),
    )
    .expect("create coordinator");

    // 无活跃代理时静默无操作。
    coord.forward_cursor_shape("ibeam");

    let app_id = "com.apple.TextEdit";
    coord
        .handle_topology_update(1, &[make_window_item(10, app_id)])
        .expect("register proxy");
    assert!(coord.has_active_proxies());

    let received: Arc<Mutex<Vec<ParentToProxyControl>>> = Arc::new(Mutex::new(Vec::new()));
    let recv_cb = Arc::clone(&received);
    let client = DockProxyIpcClient::connect(
        &sock,
        app_id.to_string(),
        1,
        coord.startup_exe_sha256().to_string(),
        IpcClientCallbacks {
            on_control_message: Some(Arc::new(move |msg| {
                recv_cb.lock().unwrap().push(msg);
            })),
            on_video_packet: None,
            on_disconnected: None,
        },
    )
    .expect("connect mock proxy client");

    // 等待 Hello 握手与冷启动队列排空。
    std::thread::sleep(Duration::from_millis(60));
    received.lock().unwrap().clear();

    coord.forward_cursor_shape("ibeam");
    coord.forward_cursor_shape("   ");

    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    loop {
        let count = received
            .lock()
            .unwrap()
            .iter()
            .filter(|m| matches!(m, ParentToProxyControl::CursorUpdate { .. }))
            .count();
        if count >= 2 || std::time::Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    let cursors: Vec<String> = received
        .lock()
        .unwrap()
        .iter()
        .filter_map(|m| match m {
            ParentToProxyControl::CursorUpdate { cursor_kind } => Some(cursor_kind.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(cursors, vec!["ibeam".to_string(), "arrow".to_string()]);

    // 锁屏后禁止转发光标更新。
    coord.set_client_locked(true);
    received.lock().unwrap().clear();
    coord.forward_cursor_shape("pointing_hand");
    std::thread::sleep(Duration::from_millis(40));
    assert!(
        !received
            .lock()
            .unwrap()
            .iter()
            .any(|m| matches!(m, ParentToProxyControl::CursorUpdate { .. })),
        "client_locked must suppress cursor forwarding"
    );

    client.stop();
    drop(coord);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn p0_1_set_write_gate_locked_freezes_without_destroying_proxies_or_metadata() {
    let dir = unique_temp_dir("rc-dp-write-gate");
    let sock = dir.join("proxy.sock");
    let coord = DockProxyCoordinator::with_config(
        DockProxyConfig {
            cache_root: dir.join("cache"),
            socket_path: Some(sock.clone()),
            brand_icon_png: None,
            spawn_processes: false,
            exe_sha_provider: None,
        },
        Arc::new(NoopActionSink),
    )
    .expect("create coordinator");

    let app_id = "com.apple.TextEdit";
    coord.register_app_metadata(app_id, "TextEdit", None);
    coord
        .handle_topology_update(1, &[make_window_item(20, app_id)])
        .expect("register proxy");
    assert!(coord.has_active_proxies());
    assert_eq!(coord.metadata_cache_len(), 1);

    let received: Arc<Mutex<Vec<ParentToProxyControl>>> = Arc::new(Mutex::new(Vec::new()));
    let recv_cb = Arc::clone(&received);
    let client = DockProxyIpcClient::connect(
        &sock,
        app_id.to_string(),
        1,
        coord.startup_exe_sha256().to_string(),
        IpcClientCallbacks {
            on_control_message: Some(Arc::new(move |msg| {
                recv_cb.lock().unwrap().push(msg);
            })),
            on_video_packet: None,
            on_disconnected: None,
        },
    )
    .expect("connect mock proxy client");
    std::thread::sleep(Duration::from_millis(60));
    received.lock().unwrap().clear();

    // 1. OS 锁屏非破坏性冻结：原子置位 client_locked + 广播 SetWatchOnly(true)，
    //    绝不杀代理进程、绝不清空 metadata_by_app，同时 UDS 写帧被安全门禁拦截。
    coord.set_write_gate_locked(true);
    assert!(coord.is_client_locked());
    assert!(coord.has_active_proxies());
    assert_eq!(coord.metadata_cache_len(), 1);

    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while std::time::Instant::now() < deadline {
        if received
            .lock()
            .unwrap()
            .iter()
            .any(|m| matches!(m, ParentToProxyControl::SetWatchOnly { watch_only: true }))
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(received
        .lock()
        .unwrap()
        .iter()
        .any(|m| matches!(m, ParentToProxyControl::SetWatchOnly { watch_only: true })));

    let before_drop = coord.ipc_server().dropped_by_security_gate();
    client.send_control(&ProxyToParentControl::FocusWindow { window_id: 20 });
    let drop_deadline = std::time::Instant::now() + Duration::from_secs(2);
    while std::time::Instant::now() < drop_deadline {
        if coord.ipc_server().dropped_by_security_gate() > before_drop {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(coord.ipc_server().dropped_by_security_gate() > before_drop);

    // 2. OS 解锁恢复：清除 client_locked，广播 SetWatchOnly(false)，代理与元数据保持无缝存活。
    received.lock().unwrap().clear();
    coord.set_write_gate_locked(false);
    assert!(!coord.is_client_locked());
    assert!(coord.has_active_proxies());
    assert_eq!(coord.metadata_cache_len(), 1);

    let unlock_deadline = std::time::Instant::now() + Duration::from_secs(2);
    while std::time::Instant::now() < unlock_deadline {
        if received
            .lock()
            .unwrap()
            .iter()
            .any(|m| matches!(m, ParentToProxyControl::SetWatchOnly { watch_only: false }))
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(received
        .lock()
        .unwrap()
        .iter()
        .any(|m| { matches!(m, ParentToProxyControl::SetWatchOnly { watch_only: false }) }));

    client.stop();
    drop(coord);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn p2_2_channel_queue_control_cap_closes_and_clears_on_overflow() {
    assert_eq!(CHILD_CONTROL_QUEUE_CAP, 512);
    let mut q = ChannelQueue::new();
    for i in 0..CHILD_CONTROL_QUEUE_CAP {
        assert!(
            q.push_control(vec![i as u8]),
            "frame {i} within cap 512 must succeed"
        );
    }
    assert_eq!(q.control_len(), CHILD_CONTROL_QUEUE_CAP);
    assert!(!q.is_closed());
    assert!(q.has_pending());

    // 第 513 条控制帧触发有界上限熔断：返回 false、置 closed 并清空全部待发队列防 OOM。
    assert!(!q.push_control(vec![0xFF]));
    assert!(q.is_closed());
    assert_eq!(q.control_len(), 0);
    assert!(!q.has_pending());
    assert!(!q.push_control(vec![0xAA]));
}
