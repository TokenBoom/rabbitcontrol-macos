//! `DockProxyCoordinator` 固定槽位 `.app` wrapper、自更新 SHA 防撕裂与 `kqueue(NOTE_EXIT)` 防孤儿测试。

use std::path::PathBuf;
use std::process::Command;
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use rc_client_core::display_ctrl::{WindowKind, WindowTopologyItem, WindowTopologyState};
use rc_dock_proxy_macos::manager::{
    sanitize_app_title, slot_bundle_id, DockProxyConfig, DockProxyCoordinator, DockProxyError,
    NoopActionSink, MAX_DOCK_PROXY_SLOTS, PROXY_EXEC_NAME,
};
use rc_dock_proxy_macos::proxy_main::{
    cleanup_wrapper_dir_safely, parse_proxy_args, spawn_parent_exit_watchdog,
};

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

fn temp_test_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rc-dock-mgr-{tag}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn private_test_sock(tag: &str) -> PathBuf {
    // SAFETY: `getuid()` 无前置条件且线程安全。
    let uid = unsafe { libc::getuid() };
    PathBuf::from(format!(
        "/tmp/rc-d-{uid}/rc-{tag}-{}.sock",
        &uuid::Uuid::new_v4().to_string()[..8]
    ))
}

#[test]
fn coordinator_allocates_bounded_slots_builds_app_wrapper_and_sweeps_stale() {
    let cache_root = temp_test_dir("slots").join("DockProxies");
    std::fs::create_dir_all(cache_root.join("stale-slot99")).expect("create stale dir");
    let sock = private_test_sock("mgr");

    let fixed_sha = Arc::new("1".repeat(64));
    let sha_clone = Arc::clone(&fixed_sha);
    let cfg = DockProxyConfig {
        cache_root: cache_root.clone(),
        socket_path: Some(sock),
        brand_icon_png: None,
        spawn_processes: false,
        exe_sha_provider: Some(Arc::new(move || Ok((*sha_clone).clone()))),
    };
    let coord = DockProxyCoordinator::with_config(cfg, Arc::new(NoopActionSink))
        .expect("create coordinator");

    // 启动清扫必须清掉旧残留目录。
    assert!(!cache_root.join("stale-slot99").exists());
    assert!(!coord.has_active_proxies());

    // 占满全部 8 个固定槽位 `slot0..slot7`。
    let mut all_windows = Vec::new();
    for idx in 0..MAX_DOCK_PROXY_SLOTS {
        let app_id = format!("com.example.app{idx}");
        coord.register_app_metadata(&app_id, &format!("App:{idx}/Bad"), None);
        all_windows.push(make_window(
            100 + idx as u32,
            (idx + 1) as u8,
            &app_id,
            "Win",
        ));
    }
    coord
        .handle_topology_update(1, &all_windows)
        .expect("8 apps should occupy slot0..7");
    assert!(coord.has_active_proxies());
    assert_eq!(coord.active_app_ids().len(), MAX_DOCK_PROXY_SLOTS);

    // 校验槽位 0 的 `.app` wrapper 结构、符号链接、固定 Bundle ID 与合法 PNG。
    let (slot, wrapper) = coord
        .proxy_wrapper_info("com.example.app0")
        .expect("slot info");
    assert!(slot < MAX_DOCK_PROXY_SLOTS);
    assert_eq!(wrapper.bundle_id, slot_bundle_id(slot));
    assert!(wrapper.exec_symlink.is_symlink());
    assert_eq!(
        wrapper.exec_symlink.file_name().and_then(|n| n.to_str()),
        Some(PROXY_EXEC_NAME)
    );
    let plist_text = std::fs::read_to_string(&wrapper.info_plist).expect("read Info.plist");
    assert!(plist_text.contains(&format!("<string>{}</string>", slot_bundle_id(slot))));
    assert!(plist_text.contains("<key>LSUIElement</key>\n    <false/>"));
    assert!(
        !plist_text.contains("g1"),
        "bundle id must never include unbounded generation"
    );
    let icon_bytes = std::fs::read(&wrapper.icon_png_path).expect("read AppIcon.png");
    assert!(icon_bytes.starts_with(&[0x89, b'P', b'N', b'G']));

    // 第 9 个应用必须报 SlotsExhausted。
    let mut nine = all_windows.clone();
    nine.push(make_window(999, 9, "com.example.overflow", "Overflow"));
    let err = coord
        .handle_topology_update(2, &nine)
        .expect_err("9th app must hit slot cap");
    assert_eq!(err, DockProxyError::SlotsExhausted);

    // 移除 1 个应用后槽位立即释放并可被新应用复用。
    let mut swapped = all_windows[1..].to_vec();
    swapped.push(make_window(999, 9, "com.example.reused", "Reused"));
    coord
        .handle_topology_update(3, &swapped)
        .expect("freed slot must be reused");
    assert!(coord.proxy_wrapper_info("com.example.reused").is_some());
    assert!(coord.proxy_wrapper_info("com.example.app0").is_none());

    // 锁屏秒杀全部代理并拒绝后续拓扑更新。
    coord.set_client_locked(true);
    assert!(!coord.has_active_proxies());
    assert_eq!(
        coord.handle_topology_update(4, &swapped),
        Err(DockProxyError::ClientLocked)
    );
}

#[test]
fn self_update_sha_mismatch_refuses_to_spawn_new_proxy() {
    let cache_root = temp_test_dir("sha").join("DockProxies");
    let sock = private_test_sock("sha");
    let current_sha = Arc::new(Mutex::new("a".repeat(64)));
    let sha_reader = Arc::clone(&current_sha);

    let cfg = DockProxyConfig {
        cache_root,
        socket_path: Some(sock),
        brand_icon_png: None,
        spawn_processes: false,
        exe_sha_provider: Some(Arc::new(move || Ok(sha_reader.lock().unwrap().clone()))),
    };
    let coord = DockProxyCoordinator::with_config(cfg, Arc::new(NoopActionSink))
        .expect("create coordinator");

    // 模拟自更新替换了磁盘上的应用二进制。
    *current_sha.lock().unwrap() = "f".repeat(64);

    let err = coord
        .handle_topology_update(1, &[make_window(10, 1, "com.tencent.xinWeChat", "微信")])
        .expect_err("must refuse spawning after binary update");
    match err {
        DockProxyError::BinaryUpdatedRestartRequired { expected, actual } => {
            assert_eq!(expected, "a".repeat(64));
            assert_eq!(actual, "f".repeat(64));
        }
        other => panic!("unexpected error: {other:?}"),
    }
    assert!(!coord.has_active_proxies());
}

#[test]
fn sanitize_title_and_proxy_arg_parsing_and_safe_cleanup() {
    assert_eq!(sanitize_app_title("  微信/WeChat:Pro\n "), "微信WeChatPro");
    assert_eq!(sanitize_app_title("...///"), "RemoteApp");

    // 无 --dock-proxy 时返回 None。
    assert!(parse_proxy_args(["rc-ui", "--normal"]).is_none());

    // 完整合法参数解析成功。
    let parsed = parse_proxy_args([
        "rc-ui",
        "--dock-proxy",
        "--socket",
        "/tmp/rc-dock-1.sock",
        "--app-key",
        "com.example.chat",
        "--app-name",
        "Chat",
        "--generation",
        "7",
        "--parent-pid",
        "4242",
        "--parent-sha256",
        "abc123",
        "--wrapper-dir",
        "/tmp/DockProxies/slot0",
        "--icon-path",
        "/tmp/DockProxies/slot0/AppIcon.png",
    ])
    .expect("some")
    .expect("valid args");
    assert_eq!(parsed.app_key, "com.example.chat");
    assert_eq!(parsed.app_name, "Chat");
    assert_eq!(parsed.generation, 7);
    assert_eq!(parsed.parent_pid, 4242);

    // 缺必填项返回 Err。
    assert!(
        parse_proxy_args(["rc-ui", "--dock-proxy", "--app-key", "x"])
            .expect("some")
            .is_err()
    );

    // 安全目录清理：拒绝非 slot / 非 DockProxies 路径，放行合法槽位目录。
    let root = temp_test_dir("cleanup");
    let unsafe_dir = root.join("important-user-data");
    std::fs::create_dir_all(&unsafe_dir).expect("create unsafe dir");
    assert!(!cleanup_wrapper_dir_safely(&unsafe_dir));
    assert!(unsafe_dir.exists());

    let safe_slot = root.join("DockProxies").join("slot3");
    std::fs::create_dir_all(&safe_slot).expect("create safe slot");
    assert!(cleanup_wrapper_dir_safely(&safe_slot));
    assert!(!safe_slot.exists());
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(target_os = "macos")]
#[test]
fn kqueue_parent_exit_watchdog_triggers_immediately_on_sigkill() {
    let mut victim = Command::new("/bin/sleep")
        .arg("10")
        .spawn()
        .expect("spawn sleep process");
    let pid = victim.id() as i32;

    let (tx, rx) = mpsc::channel::<Instant>();
    let mut watchdog = spawn_parent_exit_watchdog(pid, move || {
        let _ = tx.send(Instant::now());
    })
    .expect("start kqueue watchdog");

    let killed_at = Instant::now();
    victim.kill().expect("SIGKILL victim");
    let _ = victim.wait();

    let fired_at = rx
        .recv_timeout(Duration::from_secs(2))
        .expect("kqueue NOTE_EXIT must wake on SIGKILL");
    let latency = fired_at.saturating_duration_since(killed_at);
    assert!(
        latency < Duration::from_millis(500),
        "kqueue wakeup latency too high: {latency:?}"
    );
    watchdog.stop();
}

#[test]
fn concurrent_topology_updates_child_disconnect_reclaim_and_no_pending_leak() {
    use rc_dock_proxy_macos::ipc::{DockProxyIpcClient, IpcClientCallbacks};
    use rc_dock_proxy_macos::manager::{DockProxyActionSink, ACTIVATE_RETRY_DELAYS_MS};

    struct RecordingSink {
        lists: Mutex<Vec<Vec<String>>>,
        notify_tx: mpsc::Sender<Vec<String>>,
    }

    impl DockProxyActionSink for RecordingSink {
        fn on_proxy_list_changed(&self, active_apps: Vec<String>) {
            self.lists.lock().unwrap().push(active_apps.clone());
            let _ = self.notify_tx.send(active_apps);
        }
    }

    let cache_root = temp_test_dir("reclaim").join("DockProxies");
    let sock = private_test_sock("reclaim");
    let fixed_sha = Arc::new("2".repeat(64));
    let sha_clone = Arc::clone(&fixed_sha);

    let (list_tx, list_rx) = mpsc::channel::<Vec<String>>();
    let sink = Arc::new(RecordingSink {
        lists: Mutex::new(Vec::new()),
        notify_tx: list_tx,
    });
    let cfg = DockProxyConfig {
        cache_root: cache_root.clone(),
        socket_path: Some(sock.clone()),
        brand_icon_png: None,
        spawn_processes: false,
        exe_sha_provider: Some(Arc::new(move || Ok((*sha_clone).clone()))),
    };
    let coord = Arc::new(DockProxyCoordinator::with_config(cfg, sink).expect("create coordinator"));

    // 1. 并发多次触发同一组应用的拓扑更新：严禁重复分配槽位或泄漏旧条目。
    let mut handles = Vec::new();
    for rev in 1..=6u64 {
        let c = Arc::clone(&coord);
        handles.push(std::thread::spawn(move || {
            let wins = vec![
                make_window(101, 1, "com.example.alpha", "Alpha"),
                make_window(102, 2, "com.example.beta", "Beta"),
            ];
            c.handle_topology_update(rev, &wins)
        }));
    }
    for h in handles {
        h.join().expect("thread ok").expect("topology ok");
    }
    assert_eq!(
        coord.active_app_ids(),
        vec![
            "com.example.alpha".to_string(),
            "com.example.beta".to_string()
        ]
    );
    let (alpha_slot, alpha_wrapper) = coord
        .proxy_wrapper_info("com.example.alpha")
        .expect("alpha wrapper");
    let (beta_slot, _) = coord
        .proxy_wrapper_info("com.example.beta")
        .expect("beta wrapper");
    assert_ne!(alpha_slot, beta_slot);
    assert!(alpha_wrapper.slot_dir.exists());

    // 清空此前列表变化通知。
    while list_rx.try_recv().is_ok() {}

    // 2. 模拟 alpha 子进程连接后主动退出/崩溃断开：必须自动摘除代理、清目录、释槽并回调 on_proxy_list_changed！
    // generation 为 1 或 2（由并发首个抢占顺序决定），检查两个合法代次中哪一个是 alpha：
    // 先把 beta 移除只剩 alpha 不如直接重连一个已知代次的新应用 gamma（generation=3）。
    coord
        .handle_topology_update(
            10,
            &[
                make_window(101, 1, "com.example.alpha", "Alpha"),
                make_window(102, 2, "com.example.beta", "Beta"),
                make_window(103, 3, "com.example.gamma", "Gamma"),
            ],
        )
        .expect("add gamma");
    let (_, gamma_wrapper) = coord
        .proxy_wrapper_info("com.example.gamma")
        .expect("gamma wrapper");
    assert!(gamma_wrapper.slot_dir.exists());
    while list_rx.try_recv().is_ok() {}

    // gamma 是第 3 个创建的代理，代次固定为 3。
    let gamma_client = DockProxyIpcClient::connect(
        &sock,
        "com.example.gamma".to_string(),
        3,
        (*fixed_sha).clone(),
        IpcClientCallbacks::default(),
    )
    .expect("connect gamma");
    // 等待握手完成（child_pid 就绪）。
    let wait_start = Instant::now();
    while coord.ipc_server().child_pid("com.example.gamma").is_none()
        && wait_start.elapsed() < Duration::from_secs(2)
    {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        coord.ipc_server().child_pid("com.example.gamma"),
        Some(std::process::id())
    );

    // 3. 触发 activate_and_focus 后立刻让 gamma 断开：后台 4 档重试不得向 pending_by_app 写入泄漏条目！
    assert!(coord.activate_and_focus("com.example.gamma", Some(103)));
    gamma_client.stop();

    let updated_list = list_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("on_proxy_list_changed must fire on child disconnect");
    assert_eq!(
        updated_list,
        vec![
            "com.example.alpha".to_string(),
            "com.example.beta".to_string()
        ]
    );
    assert!(coord.proxy_wrapper_info("com.example.gamma").is_none());
    assert!(!gamma_wrapper.slot_dir.exists());

    // 等待全部 4 档重试窗口结束（480ms + 余量），确认 pending_by_app 零残留！
    let max_retry_ms = ACTIVATE_RETRY_DELAYS_MS
        .iter()
        .copied()
        .max()
        .unwrap_or(480);
    std::thread::sleep(Duration::from_millis(max_retry_ms + 120));
    assert!(
        !coord.ipc_server().has_pending_for("com.example.gamma"),
        "activate_and_focus retries must not leak pending_by_app after child teardown"
    );

    coord.shutdown_all();
    assert!(!coord.has_active_proxies());
    let _ = std::fs::remove_dir_all(&cache_root);
}

#[test]
fn topology_new_proxy_and_new_normal_window_queue_focus_and_handle_first_window_shown() {
    use rc_dock_proxy_macos::ipc::{
        DockProxyIpcClient, IpcClientCallbacks, ParentToProxyControl, ProxyToParentControl,
    };

    let cache_root = temp_test_dir("focus-handover").join("DockProxies");
    let sock = private_test_sock("focus");
    let fixed_sha = Arc::new("3".repeat(64));
    let sha_clone = Arc::clone(&fixed_sha);

    let cfg = DockProxyConfig {
        cache_root: cache_root.clone(),
        socket_path: Some(sock.clone()),
        brand_icon_png: None,
        spawn_processes: false,
        exe_sha_provider: Some(Arc::new(move || Ok((*sha_clone).clone()))),
    };
    let coord =
        DockProxyCoordinator::with_config(cfg, Arc::new(NoopActionSink)).expect("coordinator");

    // 1. 用户主动发起打开后首次拓扑新增代理应用：仅对显式 mark_user_initiated_open 排入一次 FocusWindows。
    coord.mark_user_initiated_open("com.example.focus");
    coord
        .handle_topology_update(1, &[make_window(501, 1, "com.example.focus", "FocusApp")])
        .expect("topology 1");

    let (ctrl_tx, ctrl_rx) = mpsc::channel::<ParentToProxyControl>();
    let client = DockProxyIpcClient::connect(
        &sock,
        "com.example.focus".to_string(),
        1,
        (*fixed_sha).clone(),
        IpcClientCallbacks {
            on_control_message: Some(Arc::new(move |msg| {
                let _ = ctrl_tx.send(msg);
            })),
            ..Default::default()
        },
    )
    .expect("connect child");

    let mut saw_initial_focus = false;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        match ctrl_rx.recv_timeout(Duration::from_millis(100)) {
            Ok(ParentToProxyControl::FocusWindows { window_id: None }) => {
                saw_initial_focus = true;
                break;
            }
            Ok(_) => continue,
            Err(_) => break,
        }
    }
    assert!(
        saw_initial_focus,
        "explicit user-initiated proxy spawn must emit FocusWindows"
    );

    // 2. 子进程上报 FirstWindowShown：父进程回调安全触发协同激活且连接保持存活。
    client.send_control(&ProxyToParentControl::FirstWindowShown { window_id: 501 });

    // 3. 向已存活代理追加第二个正常窗口（非用户主动点击通知/聚焦）：严禁无条件再次抢焦！
    std::thread::sleep(Duration::from_millis(60));
    while ctrl_rx.try_recv().is_ok() {}
    coord
        .handle_topology_update(
            2,
            &[
                make_window(501, 1, "com.example.focus", "FocusApp"),
                make_window(502, 2, "com.example.focus", "FocusApp 2"),
            ],
        )
        .expect("topology 2");

    let mut saw_unsolicited_focus = false;
    let mut saw_second_window_spec = false;
    let deadline2 = Instant::now() + Duration::from_millis(250);
    while Instant::now() < deadline2 {
        match ctrl_rx.recv_timeout(Duration::from_millis(50)) {
            Ok(ParentToProxyControl::FocusWindows { .. }) => {
                saw_unsolicited_focus = true;
            }
            Ok(ParentToProxyControl::WindowTopologyItem { spec }) if spec.window_id == 502 => {
                saw_second_window_spec = true;
            }
            Ok(_) => continue,
            Err(_) => break,
        }
    }
    assert!(
        saw_second_window_spec,
        "second normal window spec must still be delivered"
    );
    assert!(
        !saw_unsolicited_focus,
        "background topology window addition must NOT unconditionally emit FocusWindows"
    );

    client.stop();
    coord.shutdown_all();
    let _ = std::fs::remove_dir_all(&cache_root);
}
