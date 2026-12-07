//! Item 6 回归测试：Plan-A 零遮挡原生顶栏尺寸、弹窗 content_inset 与 20pt 钳位、
//! visibleFrame 屏内钳位、resize_snap_epoch 防双吸附、flagsChanged 左右修饰键、
//! 侧键/捏合手势、全 12 种光标、IME 预编辑胶囊与命令映射、重连/锁屏横幅及 EarlyVideoCache TTL/上限。

use std::path::PathBuf;
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use rc_client_core::display_ctrl::{
    WindowContentInset, WindowKind, WindowTopologyItem, WindowTopologyState,
};
use rc_dock_proxy_macos::ime_view::{
    compute_preedit_pill_frame, format_status_banner, ime_command_selector_to_set1_scancode,
    macos_other_mouse_button_to_rc, resolve_modifier_flag_change,
    resolve_modifier_flag_change_events, PinchZoomAccumulator, PressedInputTracker, Rect2D,
    RemoteCursorKind, PINCH_ZOOM_THRESHOLD,
};
use rc_dock_proxy_macos::ipc::{
    DockProxyIpcClient, DockProxyIpcServer, EncodedVideoPacket, IpcClientCallbacks,
    IpcServerCallbacks, ParentToProxyControl, ProxyInputPayload, ProxyToParentControl,
    VIDEO_FLAG_KEYFRAME,
};
use rc_dock_proxy_macos::manager::{
    DockProxyActionSink, DockProxyConfig, DockProxyCoordinator, NoopActionSink,
};
use rc_dock_proxy_macos::proxy_window::{
    apply_popover_content_inset, clamp_normal_window_frame,
    clamp_normal_window_frame_top_left_anchored, compute_initial_normal_window_frame,
    compute_normal_video_size_from_content, compute_popover_frame,
    compute_popover_frame_with_inset, format_remote_top_bar_title,
    should_skip_redundant_normal_set_frame, ResizeGuardState, WindowLevelKind,
    ASPECT_SNAP_FALLBACK_DELAY_MS, ASPECT_SNAP_TOLERANCE_PT, NORMAL_WINDOW_MIN_CONTENT_WIDTH_PT,
    NORMAL_WINDOW_MIN_VIDEO_HEIGHT_PT, POPOVER_MIN_SIZE_PT, REMOTE_TOP_BAR_HEIGHT_PT,
};
#[cfg(target_os = "macos")]
use rc_dock_proxy_macos::window_pipeline::{
    EarlyVideoCache, EARLY_VIDEO_MAX_WINDOWS, EARLY_VIDEO_TTL,
};
use rc_input::batch::modifier_bits;

#[test]
fn plan_a_top_bar_metrics_title_formatting_and_window_level_defaults() {
    assert_eq!(REMOTE_TOP_BAR_HEIGHT_PT, 28.0);
    assert_eq!(NORMAL_WINDOW_MIN_CONTENT_WIDTH_PT, 240.0);
    assert_eq!(NORMAL_WINDOW_MIN_VIDEO_HEIGHT_PT, 160.0);
    assert_eq!(POPOVER_MIN_SIZE_PT, 20.0);
    assert_eq!(ASPECT_SNAP_TOLERANCE_PT, 1.0);
    assert_eq!(ASPECT_SNAP_FALLBACK_DELAY_MS, 450);

    // Normal 窗口有 28pt 顶栏与 10pt 圆角；弹窗与悬停预览无顶栏且强制 0pt 圆角、20x20pt 最小下限。
    assert_eq!(WindowLevelKind::Normal.top_bar_height(), 28.0);
    assert_eq!(WindowLevelKind::Normal.corner_radius(), 10.0);
    assert_eq!(WindowLevelKind::Normal.min_video_size(), (240.0, 160.0));

    assert_eq!(WindowLevelKind::FloatingPopover.top_bar_height(), 0.0);
    assert_eq!(WindowLevelKind::FloatingPopover.corner_radius(), 0.0);
    assert_eq!(
        WindowLevelKind::FloatingPopover.min_video_size(),
        (20.0, 20.0)
    );
    assert_eq!(WindowLevelKind::OverlayPreview.top_bar_height(), 0.0);
    assert_eq!(WindowLevelKind::OverlayPreview.corner_radius(), 0.0);

    // ResizeWindow 尺寸扣除 28pt 顶栏并守住 240x160 下限。
    assert_eq!(
        compute_normal_video_size_from_content(1280.0, 748.0),
        (1280, 720)
    );
    assert_eq!(
        compute_normal_video_size_from_content(180.0, 100.0),
        (240, 160)
    );

    // 顶栏居中标题格式化。
    assert_eq!(
        format_remote_top_bar_title("产品讨论群", "微信 · MacStudio"),
        "产品讨论群 · MacStudio"
    );
    assert_eq!(
        format_remote_top_bar_title("", "微信 · MacStudio"),
        "微信 · MacStudio"
    );
    assert_eq!(
        format_remote_top_bar_title("产品讨论群 · MacStudio", "微信 · MacStudio"),
        "产品讨论群 · MacStudio"
    );
    assert_eq!(format_remote_top_bar_title("Notes", "Notes"), "Notes");
}

#[test]
fn popover_content_inset_and_slim_menu_20pt_clamp() {
    let parent = Rect2D::new(100.0, 100.0, 800.0, 600.0); // video top_y = 700
    let screen = Some(Rect2D::new(0.0, 0.0, 1440.0, 900.0));

    // 细长右键菜单（180x24）不再被拉伸到 50pt！
    let slim = compute_popover_frame(parent, 20.0, 30.0, (180.0, 24.0), screen);
    assert_eq!(slim.width, 180.0);
    assert_eq!(slim.height, 24.0);

    // 极小尺寸（10x12）钳位到 20x20pt。
    let tiny = compute_popover_frame(parent, 20.0, 30.0, (10.0, 12.0), screen);
    assert_eq!(tiny.width, 20.0);
    assert_eq!(tiny.height, 20.0);

    // MEDIA-P0-1：有效 content_inset 偏移 (rel_x, rel_y) 并以 inset 宽高作为弹窗尺寸。
    let inset = WindowContentInset {
        x: 16,
        y: 12,
        width: 240,
        height: 36,
    };
    assert_eq!(
        apply_popover_content_inset(40.0, 50.0, (280.0, 80.0), Some(inset)),
        (56.0, 62.0, (240.0, 36.0))
    );
    let placed =
        compute_popover_frame_with_inset(parent, 40.0, 50.0, (280.0, 80.0), Some(inset), screen);
    assert_eq!(placed.x, 100.0 + 56.0);
    assert_eq!(placed.y, 700.0 - 62.0 - 36.0);
    assert_eq!(placed.width, 240.0);
    assert_eq!(placed.height, 36.0);

    // 无效零宽/零高 content_inset 必须忽略。
    let zero_inset = WindowContentInset {
        x: 10,
        y: 10,
        width: 0,
        height: 40,
    };
    assert_eq!(
        apply_popover_content_inset(40.0, 50.0, (200.0, 40.0), Some(zero_inset)),
        (40.0, 50.0, (200.0, 40.0))
    );
}

#[test]
fn normal_window_visible_frame_clamp_proportional_downscale_and_epoch_snap() {
    // 模拟 1440x900 屏幕（底部 Dock 48pt，顶部菜单栏 25pt -> visibleFrame y=48, h=827）。
    let vf = Rect2D::new(0.0, 48.0, 1440.0, 827.0);

    // 1. 远端窗口超过 visibleFrame（2560x1600）必须等比缩小且顶边绝不超过 vf.max_y()（875）。
    let init = compute_initial_normal_window_frame(2560.0, 1600.0, 0, Some(vf));
    assert!(init.width <= vf.width);
    assert!(init.height <= vf.height);
    assert!(init.x >= vf.x && init.max_x() <= vf.max_x());
    assert!(init.y >= vf.y && init.max_y() <= vf.max_y());
    // 验证视频区域保持近似 16:10 比例。
    let video_h = init.height - REMOTE_TOP_BAR_HEIGHT_PT;
    let ratio = init.width / video_h;
    assert!((ratio - 1.6).abs() < 0.02, "unexpected ratio {ratio}");

    // 2. 尝试放置到菜单栏上方（y=900）必须被钳回 visibleFrame 内。
    let clipped = clamp_normal_window_frame(
        Rect2D::new(-100.0, 900.0, 800.0, 628.0),
        Some(vf),
        REMOTE_TOP_BAR_HEIGHT_PT,
    );
    assert_eq!(clipped.x, vf.x);
    assert_eq!(clipped.max_y(), vf.max_y());

    // 3. 含 28pt 顶栏的比例吸附 + resize_snap_epoch 防过期定时器双吸附。
    let mut guard = ResizeGuardState::new(1000.0, 500.0); // 2:1 视频比例
    guard.on_start_live_resize();
    let e1 = guard.on_end_live_resize(1_000);
    assert!(guard.has_pending_snap());
    assert_eq!(guard.resize_snap_epoch(), e1);

    // 若用户迅速再次开始拖拽，旧定时器 epoch e1 立即作废！
    guard.on_start_live_resize();
    assert!(!guard.take_pending_snap_if_epoch(Some(e1)));
    let e2 = guard.on_end_live_resize(1_200);
    assert_ne!(e2, e1);
    assert!(!guard.take_pending_snap_if_epoch(Some(e1)));

    // 远端拓扑新尺寸到达触发反应式吸附（expected_epoch = None），立即消费令牌，450ms 兜底定时器成为空操作。
    assert!(guard.take_pending_snap_if_epoch(None));
    assert!(!guard.has_pending_snap());
    assert!(!guard.take_pending_snap_if_epoch(Some(e2)));

    // 验证含 28pt 顶栏吸附保持左上角锚定且扣除 28pt 计算视频比例（800x628 -> 800x428）。
    let current = Rect2D::new(100.0, 100.0, 800.0, 628.0);
    let snapped = guard
        .compute_aspect_snap_frame_with_chrome(current, REMOTE_TOP_BAR_HEIGHT_PT, Some(vf))
        .expect("must snap distorted video aspect");
    assert_eq!(snapped.width, 800.0);
    assert_eq!(snapped.height, 400.0 + REMOTE_TOP_BAR_HEIGHT_PT);
    assert_eq!(snapped.x, 100.0);
    assert!((snapped.max_y() - current.max_y()).abs() < 0.01);
}

#[test]
fn flags_changed_side_buttons_pinch_zoom_ime_commands_cursors_and_banners() {
    const NX_DEVICELCTL: usize = 0x0001;
    const NX_DEVICELSHIFT: usize = 0x0002;
    const NX_DEVICERSHIFT: usize = 0x0004;
    const NX_DEVICELCMD: usize = 0x0008;
    const NX_DEVICERCMD: usize = 0x0010;
    const NX_DEVICELALT: usize = 0x0020;
    const NX_DEVICERALT: usize = 0x0040;
    const NX_DEVICERCTL: usize = 0x2000;
    const GEN_SHIFT: usize = 1 << 17;
    const GEN_CTRL: usize = 1 << 18;
    const GEN_OPT: usize = 1 << 19;
    const GEN_CMD: usize = 1 << 20;

    // 1. 全部 8 个左右修饰键精确区分 + 失焦一键释放。
    let mut tracker = PressedInputTracker::new();
    let cases = [
        (
            0x38u16,
            0x2Au16,
            NX_DEVICELSHIFT | GEN_SHIFT,
            modifier_bits::LEFT_SHIFT,
        ),
        (
            0x3C,
            0x36,
            NX_DEVICERSHIFT | GEN_SHIFT,
            modifier_bits::RIGHT_SHIFT,
        ),
        (
            0x3B,
            0x1D,
            NX_DEVICELCTL | GEN_CTRL,
            modifier_bits::LEFT_CTRL,
        ),
        (
            0x3E,
            0xE01D,
            NX_DEVICERCTL | GEN_CTRL,
            modifier_bits::RIGHT_CTRL,
        ),
        (0x3A, 0x38, NX_DEVICELALT | GEN_OPT, modifier_bits::LEFT_ALT),
        (
            0x3D,
            0xE038,
            NX_DEVICERALT | GEN_OPT,
            modifier_bits::RIGHT_ALT,
        ),
        (
            0x37,
            0xE05B,
            NX_DEVICELCMD | GEN_CMD,
            modifier_bits::LEFT_GUI,
        ),
        (
            0x36,
            0xE05C,
            NX_DEVICERCMD | GEN_CMD,
            modifier_bits::RIGHT_GUI,
        ),
    ];
    for (vk, expected_sc, flags, expected_mod) in cases {
        let down = resolve_modifier_flag_change(vk, flags, &mut tracker).expect("modifier down");
        assert_eq!(down.0, expected_sc);
        assert!(down.1);
        assert_ne!(down.2 & expected_mod, 0);
        // 重复相同 flags 不重复发送。
        assert!(resolve_modifier_flag_change(vk, flags, &mut tracker).is_none());
        let up = resolve_modifier_flag_change(vk, 0, &mut tracker).expect("modifier up");
        assert_eq!(up, (expected_sc, false, 0));
    }

    // 同时按住左/右 Shift，仅抬起左 Shift 时保留右 Shift，随后 release_all 补发右 Shift 抬起。
    let both_shifts = NX_DEVICELSHIFT | NX_DEVICERSHIFT | GEN_SHIFT;
    assert_eq!(
        resolve_modifier_flag_change(0x38, NX_DEVICELSHIFT | GEN_SHIFT, &mut tracker)
            .map(|v| (v.0, v.1)),
        Some((0x2A, true))
    );
    assert_eq!(
        resolve_modifier_flag_change(0x3C, both_shifts, &mut tracker).map(|v| (v.0, v.1)),
        Some((0x36, true))
    );
    assert_eq!(
        resolve_modifier_flag_change(0x38, NX_DEVICERSHIFT | GEN_SHIFT, &mut tracker)
            .map(|v| (v.0, v.1)),
        Some((0x2A, false))
    );
    assert!(tracker.is_key_pressed(0x36));
    let releases = tracker.release_all();
    assert_eq!(
        releases,
        vec![ProxyInputPayload::Key {
            scancode: 0x36,
            pressed: false,
            modifiers: 0,
        }]
    );

    // 2. 鼠标中键与前进/后退侧键映射。
    assert_eq!(macos_other_mouse_button_to_rc(2), Some(2));
    assert_eq!(macos_other_mouse_button_to_rc(3), Some(3));
    assert_eq!(macos_other_mouse_button_to_rc(4), Some(4));
    assert_eq!(macos_other_mouse_button_to_rc(5), None);

    // 3. 触控板捏合缩放累加器（±0.12 -> Cmd+ 0x0D / Cmd- 0x0C，结束复位）。
    assert_eq!(PINCH_ZOOM_THRESHOLD, 0.12);
    let mut pinch = PinchZoomAccumulator::new();
    assert!(pinch.on_magnify(0.05, false).is_empty());
    assert_eq!(pinch.on_magnify(0.08, false), vec![0x0D]);
    assert!(pinch.on_magnify(0.05, true).is_empty()); // 手势结束归零
    assert_eq!(pinch.on_magnify(-0.25, false), vec![0x0C, 0x0C]);

    // 4. IME doCommandBySelector 映射。
    assert_eq!(
        ime_command_selector_to_set1_scancode("insertNewline:"),
        Some(0x1C)
    );
    assert_eq!(
        ime_command_selector_to_set1_scancode("deleteBackward:"),
        Some(0x0E)
    );
    assert_eq!(
        ime_command_selector_to_set1_scancode("cancelOperation:"),
        Some(0x01)
    );
    assert_eq!(
        ime_command_selector_to_set1_scancode("moveLeft:"),
        Some(0xE04B)
    );
    assert_eq!(
        ime_command_selector_to_set1_scancode("moveRight:"),
        Some(0xE04D)
    );
    assert_eq!(
        ime_command_selector_to_set1_scancode("moveUp:"),
        Some(0xE048)
    );
    assert_eq!(
        ime_command_selector_to_set1_scancode("moveDown:"),
        Some(0xE050)
    );
    assert_eq!(
        ime_command_selector_to_set1_scancode("unknownSelector:"),
        None
    );

    // 5. 全部 12 种光标映射。
    let all_cursors = [
        ("arrow", RemoteCursorKind::Arrow),
        ("ibeam", RemoteCursorKind::IBeam),
        ("pointing_hand", RemoteCursorKind::PointingHand),
        ("resize_lr", RemoteCursorKind::ResizeLeftRight),
        ("resize_ud", RemoteCursorKind::ResizeUpDown),
        ("resize_left", RemoteCursorKind::ResizeLeft),
        ("resize_right", RemoteCursorKind::ResizeRight),
        ("resize_up", RemoteCursorKind::ResizeUp),
        ("resize_down", RemoteCursorKind::ResizeDown),
        ("open_hand", RemoteCursorKind::OpenHand),
        ("closed_hand", RemoteCursorKind::ClosedHand),
        ("crosshair", RemoteCursorKind::Crosshair),
        ("unexpected", RemoteCursorKind::Arrow),
    ];
    for (wire, expected) in all_cursors {
        assert_eq!(RemoteCursorKind::from_wire(wire), expected);
    }

    // 6. 预编辑拼音胶囊与重连/锁屏横幅文案。
    let pill = compute_preedit_pill_frame(600.0, 400.0, Some((580.0, 395.0)), 6);
    assert!(pill.x >= 8.0 && pill.max_x() <= 592.0);
    assert!(pill.y >= 8.0 && pill.max_y() <= 392.0);

    assert_eq!(
        format_status_banner(Some((2, 8)), true).as_deref(),
        Some("网络中断，正在自动重连 (2/8)…")
    );
    assert_eq!(
        format_status_banner(None, true).as_deref(),
        Some("远端主机已锁屏，请返回主面板进入完整桌面解锁")
    );
    assert_eq!(format_status_banner(None, false), None);
}

#[cfg(target_os = "macos")]
#[test]
fn early_video_cache_enforces_5s_ttl_and_16_window_cap() {
    let mut cache = EarlyVideoCache::new();
    let t0 = Instant::now();
    let make_pkt = |wid: u32| EncodedVideoPacket {
        codec: 0,
        flags: VIDEO_FLAG_KEYFRAME,
        width: 640,
        height: 480,
        window_id: wid,
        timestamp_us: 1,
        data: vec![0, 0, 0, 1, 0x65],
    };

    // 连续推入 17 个窗口：上限 16，最早的 wid=1 必须被淘汰。
    for idx in 1..=(EARLY_VIDEO_MAX_WINDOWS as u32 + 1) {
        cache.push_at(make_pkt(idx), t0 + Duration::from_millis(u64::from(idx)));
    }
    assert_eq!(cache.len(), EARLY_VIDEO_MAX_WINDOWS);
    assert!(cache.take_at(1, t0 + Duration::from_secs(1)).is_none());
    assert!(cache.take_at(2, t0 + Duration::from_secs(1)).is_some());

    // 超过 5s TTL 的槽位必须自动过期丢弃。
    let expired_at = t0 + EARLY_VIDEO_TTL + Duration::from_secs(1);
    assert!(cache.take_at(3, expired_at).is_none());
    cache.evict_expired_at(expired_at);
    assert!(cache.is_empty());
}

#[test]
fn manager_forwards_z_order_popover_min_20_banners_and_skips_unsolicited_focus() {
    // SAFETY: `getuid()` 无前置条件且线程安全。
    let uid = unsafe { libc::getuid() };
    let sock = PathBuf::from(format!(
        "/tmp/rc-d-{uid}/rc-i6-{}.sock",
        &uuid::Uuid::new_v4().to_string()[..8]
    ));
    let cache_root = std::env::temp_dir()
        .join(format!("rc-i6-mgr-{}", uuid::Uuid::new_v4()))
        .join("DockProxies");
    let fixed_sha = Arc::new("9".repeat(64));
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

    let main_win = WindowTopologyItem {
        window_id: 10,
        stream_id: 1,
        app_id: "com.example.chat".to_string(),
        parent_window_id: None,
        kind: WindowKind::Main,
        state: WindowTopologyState::Normal,
        rel_x: 0,
        rel_y: 0,
        rel_w: 900,
        rel_h: 600,
        scale_factor: 200,
        title: "Chat".to_string(),
        z_order: 42,
        resizable: true,
        is_overlay_preview: false,
        live_icon_hash: None,
        content_inset: None,
    };
    let slim_menu = WindowTopologyItem {
        window_id: 11,
        stream_id: 2,
        app_id: "com.example.chat".to_string(),
        parent_window_id: Some(10),
        kind: WindowKind::Menu,
        state: WindowTopologyState::Normal,
        rel_x: 40,
        rel_y: 50,
        rel_w: 160,
        rel_h: 26,
        scale_factor: 200,
        title: String::new(),
        z_order: 99,
        resizable: false,
        is_overlay_preview: false,
        live_icon_hash: None,
        content_inset: Some(WindowContentInset {
            x: 4,
            y: 4,
            width: 152,
            height: 22,
        }),
    };

    // 未调用 mark_user_initiated_open 时，拓扑同步不得发送 FocusWindows！
    coord
        .handle_topology_update(1, &[main_win, slim_menu])
        .expect("topology ok");

    let (tx, rx) = mpsc::channel::<ParentToProxyControl>();
    let client = DockProxyIpcClient::connect(
        &sock,
        "com.example.chat".to_string(),
        1,
        (*fixed_sha).clone(),
        IpcClientCallbacks {
            on_control_message: Some(Arc::new(move |m| {
                let _ = tx.send(m);
            })),
            ..Default::default()
        },
    )
    .expect("connect");

    // 额外广播重连与锁屏横幅状态。
    let wait_start = Instant::now();
    while coord.ipc_server().child_pid("com.example.chat").is_none()
        && wait_start.elapsed() < Duration::from_secs(2)
    {
        std::thread::sleep(Duration::from_millis(10));
    }
    coord.set_reconnecting(true, 2, 8);
    coord.set_host_screen_locked(true);

    let mut saw_focus = false;
    let mut saw_main_z = false;
    let mut saw_slim_menu = false;
    let mut saw_reconnecting = false;
    let mut saw_locked = false;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline
        && !(saw_main_z && saw_slim_menu && saw_reconnecting && saw_locked)
    {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(ParentToProxyControl::FocusWindows { .. }) => saw_focus = true,
            Ok(ParentToProxyControl::WindowTopologyItem { spec }) if spec.window_id == 10 => {
                assert_eq!(spec.z_order, 42);
                saw_main_z = true;
            }
            Ok(ParentToProxyControl::WindowTopologyItem { spec }) if spec.window_id == 11 => {
                assert_eq!(spec.height, 26); // 未被拉高到 50！
                assert_eq!(spec.z_order, 99);
                assert!(spec.content_inset.is_some());
                saw_slim_menu = true;
            }
            Ok(ParentToProxyControl::SetReconnecting {
                active: true,
                attempt: 2,
                max_attempts: 8,
            }) => saw_reconnecting = true,
            Ok(ParentToProxyControl::SetHostScreenLocked { locked: true }) => saw_locked = true,
            Ok(_) => {}
            Err(_) => break,
        }
    }

    assert!(
        !saw_focus,
        "unsolicited topology update must NOT emit FocusWindows"
    );
    assert!(saw_main_z);
    assert!(saw_slim_menu);
    assert!(saw_reconnecting);
    assert!(saw_locked);

    client.stop();
    coord.shutdown_all();
    let _ = std::fs::remove_dir_all(&cache_root);
}

#[test]
fn preedit_pill_frame_never_panics_on_narrow_or_zero_width_views() {
    for &view_w in &[0.0_f64, 20.0, 50.0, 70.0] {
        for &text_chars in &[1usize, 6, 32] {
            let pill = compute_preedit_pill_frame(view_w, 120.0, Some((10.0, 20.0)), text_chars);
            assert!(
                pill.width.is_finite() && pill.width >= 24.0 && pill.width <= 360.0,
                "invalid width for view_w={view_w}, text_chars={text_chars}: {pill:?}"
            );
            assert!(
                pill.height == 26.0 && pill.x.is_finite() && pill.y.is_finite(),
                "invalid rect for view_w={view_w}, text_chars={text_chars}: {pill:?}"
            );
        }
    }
}

#[test]
fn oversized_and_ultrawide_windows_anchor_top_left_respect_min_size_and_skip_redundant_set_frame() {
    let vf = Rect2D::new(0.0, 48.0, 1440.0, 827.0); // max_y = 875.0

    // 1. 超屏大窗 2560x1000 锚定顶边 y=850：必须先缩放再算 raw_y，顶边保持 850.0，绝不瞬移到屏幕底部 48.0！
    let anchored = clamp_normal_window_frame_top_left_anchored(
        100.0,
        850.0,
        2560.0,
        1000.0,
        Some(vf),
        REMOTE_TOP_BAR_HEIGHT_PT,
    );
    assert!(anchored.width <= vf.width);
    assert!(anchored.height <= vf.height);
    assert!(anchored.x >= vf.x && anchored.max_x() <= vf.max_x());
    assert!(anchored.y >= vf.y && anchored.max_y() <= vf.max_y());
    assert!(
        (anchored.max_y() - 850.0).abs() < 0.01,
        "oversized window must stay top-anchored at 850.0, got {anchored:?}"
    );
    assert!(
        anchored.y > vf.y + 100.0,
        "oversized window must NOT teleport to screen bottom: {anchored:?}"
    );

    // 当当前窗口已经等于钳位尺寸且位于 visibleFrame 内时，必须跳过冗余 setFrame。
    assert!(should_skip_redundant_normal_set_frame(
        anchored,
        anchored,
        Some(vf)
    ));
    // 若当前窗口越出 visibleFrame（例如顶部越过菜单栏），则不得跳过 setFrame。
    let offscreen = Rect2D::new(
        anchored.x,
        vf.max_y() - 100.0,
        anchored.width,
        anchored.height,
    );
    assert!(!should_skip_redundant_normal_set_frame(
        offscreen,
        anchored,
        Some(vf)
    ));

    // 2. 超宽窗 3840x300 缩放到 1440 宽后视频高度不得低于 NORMAL_WINDOW_MIN_VIDEO_HEIGHT_PT (160pt)，
    //    确保不违反 NSWindow contentMinSize (240 x 188)。
    let ultrawide = clamp_normal_window_frame_top_left_anchored(
        0.0,
        700.0,
        3840.0,
        300.0,
        Some(vf),
        REMOTE_TOP_BAR_HEIGHT_PT,
    );
    assert!(ultrawide.width <= vf.width);
    assert!(ultrawide.width >= NORMAL_WINDOW_MIN_CONTENT_WIDTH_PT);
    let ultrawide_video_h = ultrawide.height - REMOTE_TOP_BAR_HEIGHT_PT;
    assert!(
        ultrawide_video_h >= NORMAL_WINDOW_MIN_VIDEO_HEIGHT_PT,
        "ultrawide video_h {ultrawide_video_h} violated contentMinSize ({NORMAL_WINDOW_MIN_VIDEO_HEIGHT_PT})"
    );
    assert!(ultrawide.y >= vf.y && ultrawide.max_y() <= vf.max_y());
    assert!((ultrawide.max_y() - 700.0).abs() < 0.01);

    // 直接调用 clamp_normal_window_frame 同样守住最小内容尺寸下限。
    let direct = clamp_normal_window_frame(
        Rect2D::new(0.0, 200.0, 3840.0, 300.0 + REMOTE_TOP_BAR_HEIGHT_PT),
        Some(vf),
        REMOTE_TOP_BAR_HEIGHT_PT,
    );
    assert!(direct.height - REMOTE_TOP_BAR_HEIGHT_PT >= NORMAL_WINDOW_MIN_VIDEO_HEIGHT_PT);
}

#[test]
fn cmd_chorded_keys_release_on_command_keyup_preventing_stuck_keys() {
    const NX_DEVICELCMD: usize = 0x0008;
    const NX_DEVICERCMD: usize = 0x0010;
    const GEN_CMD: usize = 1 << 20;

    let mut tracker = PressedInputTracker::new();

    // 1. 按下 LeftCommand，再触发 Cmd+C / Cmd+V（macOS 吞掉 C/V 的 keyUp:），松开 LeftCommand 时立即补发 C/V 抬起。
    let cmd_down = resolve_modifier_flag_change_events(0x37, NX_DEVICELCMD | GEN_CMD, &mut tracker);
    assert_eq!(
        cmd_down,
        vec![ProxyInputPayload::Key {
            scancode: 0xE05B,
            pressed: true,
            modifiers: modifier_bits::LEFT_GUI,
        }]
    );
    tracker.record_vk_down(0x08, 0x2E, modifier_bits::LEFT_GUI); // C
    tracker.record_vk_down(0x09, 0x2F, modifier_bits::LEFT_GUI); // V
    assert!(tracker.is_key_pressed(0x2E));
    assert!(tracker.is_key_pressed(0x2F));

    let released = resolve_modifier_flag_change_events(0x37, 0, &mut tracker);
    assert_eq!(
        released,
        vec![
            ProxyInputPayload::Key {
                scancode: 0x2E,
                pressed: false,
                modifiers: modifier_bits::LEFT_GUI,
            },
            ProxyInputPayload::Key {
                scancode: 0x2F,
                pressed: false,
                modifiers: modifier_bits::LEFT_GUI,
            },
            ProxyInputPayload::Key {
                scancode: 0xE05B,
                pressed: false,
                modifiers: 0,
            },
        ]
    );
    assert!(
        !tracker.has_any_pressed(),
        "no keys or modifiers may remain stuck after Command release"
    );

    // 2. 同时按住左/右 Command，仅松开左 Command 时不提前释放组合键，待右 Command 抬起后统一释放。
    let _ = resolve_modifier_flag_change_events(0x37, NX_DEVICELCMD | GEN_CMD, &mut tracker);
    let _ = resolve_modifier_flag_change_events(
        0x36,
        NX_DEVICELCMD | NX_DEVICERCMD | GEN_CMD,
        &mut tracker,
    );
    tracker.record_vk_down(
        0x00,
        0x1E,
        modifier_bits::LEFT_GUI | modifier_bits::RIGHT_GUI,
    ); // A
    let left_up = resolve_modifier_flag_change_events(0x37, NX_DEVICERCMD | GEN_CMD, &mut tracker);
    assert_eq!(
        left_up,
        vec![ProxyInputPayload::Key {
            scancode: 0xE05B,
            pressed: false,
            modifiers: modifier_bits::RIGHT_GUI,
        }]
    );
    assert!(tracker.is_key_pressed(0x1E));

    let right_up = resolve_modifier_flag_change_events(0x36, 0, &mut tracker);
    assert_eq!(
        right_up,
        vec![
            ProxyInputPayload::Key {
                scancode: 0x1E,
                pressed: false,
                modifiers: modifier_bits::RIGHT_GUI,
            },
            ProxyInputPayload::Key {
                scancode: 0xE05C,
                pressed: false,
                modifiers: 0,
            },
        ]
    );
    assert!(!tracker.has_any_pressed());

    // 3. 即使未曾收到 Command 按下边沿（例如按住 Cmd 切入窗口），松开 Command 时仍释放挂起组合键。
    tracker.record_vk_down(0x06, 0x2C, modifier_bits::LEFT_GUI); // Z
    let fallback_up = resolve_modifier_flag_change_events(0x37, 0, &mut tracker);
    assert_eq!(
        fallback_up,
        vec![ProxyInputPayload::Key {
            scancode: 0x2C,
            pressed: false,
            modifiers: 0,
        }]
    );
    assert!(!tracker.has_any_pressed());
}

#[test]
fn quit_remote_app_passes_app_id_and_flush_and_stop_drains_exit_messages() {
    use std::sync::atomic::AtomicBool;

    // 1. 验证 QuitRemoteApp 将 app_key 精确路由给 DockProxyActionSink::on_quit_remote_app(app_id)。
    struct QuitCaptureSink {
        quit_apps: Mutex<Vec<String>>,
    }
    impl DockProxyActionSink for QuitCaptureSink {
        fn on_quit_remote_app(&self, app_id: &str) {
            self.quit_apps
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(app_id.to_string());
        }
    }

    // SAFETY: `getuid()` 无前置条件且线程安全。
    let uid = unsafe { libc::getuid() };
    let sock = PathBuf::from(format!(
        "/tmp/rc-d-{uid}/rc-i6-quit-{}.sock",
        &uuid::Uuid::new_v4().to_string()[..8]
    ));
    let cache_root = std::env::temp_dir()
        .join(format!("rc-i6-quit-{}", uuid::Uuid::new_v4()))
        .join("DockProxies");
    let fixed_sha = Arc::new("a".repeat(64));
    let sha_clone = Arc::clone(&fixed_sha);
    let sink = Arc::new(QuitCaptureSink {
        quit_apps: Mutex::new(Vec::new()),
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
            .expect("coordinator");
    coord
        .handle_topology_update(
            1,
            &[WindowTopologyItem {
                window_id: 21,
                stream_id: 1,
                app_id: "com.example.mail".to_string(),
                parent_window_id: None,
                kind: WindowKind::Main,
                state: WindowTopologyState::Normal,
                rel_x: 0,
                rel_y: 0,
                rel_w: 800,
                rel_h: 600,
                scale_factor: 200,
                title: "Mail".to_string(),
                z_order: 1,
                resizable: true,
                is_overlay_preview: false,
                live_icon_hash: None,
                content_inset: None,
            }],
        )
        .expect("topology");

    let client = DockProxyIpcClient::connect(
        &sock,
        "com.example.mail".to_string(),
        1,
        (*fixed_sha).clone(),
        IpcClientCallbacks::default(),
    )
    .expect("connect");
    let hs_deadline = Instant::now() + Duration::from_secs(2);
    while coord.ipc_server().child_pid("com.example.mail").is_none() && Instant::now() < hs_deadline
    {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        coord.ipc_server().child_pid("com.example.mail").is_some(),
        "mail proxy client must complete Hello handshake before QuitRemoteApp"
    );
    assert!(client.send_control(&ProxyToParentControl::QuitRemoteApp));
    client.flush_and_stop(Duration::from_millis(50));

    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if !sink
            .quit_apps
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        *sink.quit_apps.lock().unwrap_or_else(|e| e.into_inner()),
        vec!["com.example.mail".to_string()]
    );
    coord.shutdown_all();
    let _ = std::fs::remove_dir_all(&cache_root);

    // 2. 验证 flush_and_stop(50ms) 确保 DetachWindow + WillTerminate 在断连前完整送达服务端。
    for round in 0..5u32 {
        let drain_sock = PathBuf::from(format!(
            "/tmp/rc-d-{uid}/rc-i6-drain-{round}-{}.sock",
            &uuid::Uuid::new_v4().to_string()[..8]
        ));
        let received = Arc::new(Mutex::new(Vec::<ProxyToParentControl>::new()));
        let rec_clone = Arc::clone(&received);
        let (disc_tx, disc_rx) = mpsc::channel::<()>();
        let disc_tx = Arc::new(Mutex::new(Some(disc_tx)));
        let server = DockProxyIpcServer::bind(
            drain_sock.clone(),
            "b".repeat(64),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            IpcServerCallbacks {
                on_control_message: Some(Arc::new(move |_app, msg| {
                    rec_clone
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(msg);
                })),
                on_child_disconnected: Some(Arc::new(move |_app, _gen| {
                    if let Some(tx) = disc_tx.lock().unwrap_or_else(|e| e.into_inner()).take() {
                        let _ = tx.send(());
                    }
                })),
                ..Default::default()
            },
        )
        .expect("bind drain server");
        server.set_require_child_auth(false);

        let drain_client = DockProxyIpcClient::connect(
            &drain_sock,
            "com.example.drain".to_string(),
            u64::from(round) + 1,
            "b".repeat(64),
            IpcClientCallbacks::default(),
        )
        .expect("connect drain client");
        let hs_deadline = Instant::now() + Duration::from_secs(2);
        while server.child_pid("com.example.drain").is_none() && Instant::now() < hs_deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            server.child_pid("com.example.drain").is_some(),
            "round {round}: drain client must complete Hello handshake"
        );

        assert!(
            drain_client.send_control(&ProxyToParentControl::DetachWindow {
                window_id: 77 + round,
            })
        );
        assert!(drain_client.send_control(&ProxyToParentControl::WillTerminate));
        drain_client.flush_and_stop(Duration::from_millis(50));
        // 进入 draining/stopped 后拒绝新消息。
        assert!(!drain_client.send_control(&ProxyToParentControl::OpenMainPanel));

        disc_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("server must observe disconnect");
        let msgs = received.lock().unwrap_or_else(|e| e.into_inner()).clone();
        assert!(
            msgs.iter().any(|m| matches!(
                m,
                ProxyToParentControl::DetachWindow { window_id } if *window_id == 77 + round
            )),
            "round {round}: DetachWindow dropped before disconnect: {msgs:?}"
        );
        assert!(
            msgs.iter()
                .any(|m| matches!(m, ProxyToParentControl::WillTerminate)),
            "round {round}: WillTerminate dropped before disconnect: {msgs:?}"
        );
        server.stop();
    }
}

#[test]
fn initial_clamp_resize_target_syncs_oversized_normal_window_once_with_rebound_guard() {
    use rc_dock_proxy_macos::{compute_clamped_initial_resize_target, ResizeGuardState};

    // 远端 1800×1000 在笔记本屏上被钳位到 1300×722：触发单次同步。
    assert_eq!(
        compute_clamped_initial_resize_target(1800, 1000, 1300.0, 722.0, true, false, false),
        Some((1300, 722))
    );
    // 未被缩小（1:1 容纳或仅差 <= 1pt）不触发同步。
    assert_eq!(
        compute_clamped_initial_resize_target(1000, 700, 1000.0, 700.0, true, false, false),
        None
    );
    assert_eq!(
        compute_clamped_initial_resize_target(1000, 700, 999.5, 699.5, true, false, false),
        None
    );
    // 不可缩放 / 只读观看 / 初始最小化均严禁发送 ResizeWindow。
    assert_eq!(
        compute_clamped_initial_resize_target(1800, 1000, 1300.0, 722.0, false, false, false),
        None
    );
    assert_eq!(
        compute_clamped_initial_resize_target(1800, 1000, 1300.0, 722.0, true, true, false),
        None
    );
    assert_eq!(
        compute_clamped_initial_resize_target(1800, 1000, 1300.0, 722.0, true, false, true),
        None
    );

    // 验证 arm_initial_rebound_guard 提供 700ms 防回弹保护但不挂比例吸附令牌（零振荡）。
    let mut guard = ResizeGuardState::new(1300.0, 722.0);
    guard.arm_initial_rebound_guard(1_000);
    assert!(guard.is_protected_from_remote_rebound(1_500));
    assert!(!guard.is_protected_from_remote_rebound(1_700));
    assert!(!guard.has_pending_snap());
}
