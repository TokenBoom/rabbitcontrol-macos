use std::sync::atomic::Ordering;

use super::commands::{
    parse_audio_mode, parse_display_scheme, validate_audio_control_for_watch_only,
};
use super::events::{
    is_window_mode_update, reconcile_topology_and_desired_apps,
    reset_window_mode_for_new_connect_state, should_disconnect_idle_window_mode_session,
};
use super::sink::{is_window_ctrl_write_op, should_allow_window_ctrl};
use super::WindowModeRuntime;
use crate::state::{ActiveSessionMeta, AppState};
use rc_ui::display_ctrl::{
    DisplayControlMsg, WindowAudioMode, WindowDisplaySchemeMode, WindowKind,
    WindowModeCapabilities, WindowTopologyItem, WindowTopologyState,
};
use rc_ui::session_bridge::SessionUpdate;

#[test]
fn parse_display_scheme_and_audio_mode_cover_aliases() {
    assert_eq!(
        parse_display_scheme(Some("virtual_display")),
        WindowDisplaySchemeMode::VirtualDisplay
    );
    assert_eq!(
        parse_display_scheme(Some("virtual")),
        WindowDisplaySchemeMode::VirtualDisplay
    );
    assert_eq!(
        parse_display_scheme(Some("physical_screen")),
        WindowDisplaySchemeMode::PhysicalScreen
    );
    assert_eq!(
        parse_display_scheme(None),
        WindowDisplaySchemeMode::PhysicalScreen
    );

    assert_eq!(
        parse_audio_mode(Some("system_mix"), false),
        WindowAudioMode::Muted
    );
    assert_eq!(
        parse_audio_mode(Some("system_mix"), true),
        WindowAudioMode::SystemMix
    );
    assert_eq!(
        parse_audio_mode(None, true),
        WindowAudioMode::SharedAppsOnly
    );
}

#[test]
fn window_mode_runtime_tracks_desired_apps_and_clears_on_terminal_end() {
    let dir = std::env::temp_dir().join(format!(
        "rc-ui-wm-test-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let _ = std::fs::create_dir_all(&dir);
    let (rt, coord) = WindowModeRuntime::new_with_coordinator(false, Some(&dir));

    rt.track_desired_app("com.apple.TextEdit");
    rt.track_desired_app("com.apple.TextEdit");
    rt.track_desired_app("com.tencent.xinWeChat");
    let snap = rt.snapshot(&coord);
    assert_eq!(
        snap.desired_apps,
        vec![
            "com.apple.TextEdit".to_string(),
            "com.tencent.xinWeChat".to_string()
        ]
    );
    assert!(snap.audio_enabled);
    assert!(snap.mute_host);
    assert!(!snap.capabilities_received);
    assert_eq!(snap.display_scheme, WindowDisplaySchemeMode::PhysicalScreen);

    {
        let mut cache = rt.cache.lock().unwrap();
        cache.capabilities_received = true;
    }
    let snap_with_caps = rt.snapshot(&coord);
    assert!(snap_with_caps.capabilities_received);
    let json = serde_json::to_value(&snap_with_caps).expect("serialize snapshot");
    assert_eq!(
        json.get("capabilitiesReceived"),
        Some(&serde_json::json!(true))
    );

    rt.prepare_for_new_session_replay();
    let after_replay = rt.snapshot(&coord);
    assert_eq!(after_replay.desired_apps.len(), 2);
    assert!(!after_replay.capabilities_received);

    rt.untrack_desired_app("com.apple.TextEdit");
    assert_eq!(
        rt.snapshot(&coord).desired_apps,
        vec!["com.tencent.xinWeChat".to_string()]
    );

    {
        let mut cache = rt.cache.lock().unwrap();
        cache.capabilities_received = true;
    }
    rt.clear_session_runtime();
    let cleared = rt.snapshot(&coord);
    assert!(cleared.desired_apps.is_empty());
    assert!(!cleared.capabilities_received);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn is_window_mode_update_classifies_all_window_variants() {
    assert!(is_window_mode_update(
        &SessionUpdate::WindowModeCapabilities(WindowModeCapabilities::default())
    ));
    assert!(is_window_mode_update(&SessionUpdate::WindowAppsList {
        apps: Vec::new()
    }));
    assert!(is_window_mode_update(&SessionUpdate::WindowTopology {
        revision: 1,
        windows: Vec::new()
    }));
    assert!(!is_window_mode_update(&SessionUpdate::MediaState {
        paused: true
    }));
}

#[test]
fn watch_only_gate_blocks_write_window_controls_and_mute_host() {
    let write_msgs = [
        DisplayControlMsg::WindowCloseReq { window_id: 10 },
        DisplayControlMsg::WindowCloseAppReq {
            app_id: "com.apple.TextEdit".to_string(),
            quit_app: false,
        },
        DisplayControlMsg::WindowOpenAppReq {
            app_id: "com.apple.TextEdit".to_string(),
            display_scheme: WindowDisplaySchemeMode::PhysicalScreen,
        },
        DisplayControlMsg::WindowResizeReq {
            window_id: 10,
            width: 800,
            height: 600,
            x: None,
            y: None,
        },
        DisplayControlMsg::WindowFocusReq { window_id: 10 },
        DisplayControlMsg::WindowDisplayScheme {
            scheme: WindowDisplaySchemeMode::VirtualDisplay,
            rescue_to_main: false,
        },
        DisplayControlMsg::WindowAudioControl {
            enabled: true,
            mute_host: true,
            mode: WindowAudioMode::SharedAppsOnly,
        },
    ];
    for msg in &write_msgs {
        assert!(is_window_ctrl_write_op(msg), "{msg:?} must be write op");
        assert!(
            !should_allow_window_ctrl(true, msg),
            "watch_only must block {msg:?}"
        );
        assert!(
            should_allow_window_ctrl(false, msg),
            "interactive mode must allow {msg:?}"
        );
    }

    let readonly_msgs = [
        DisplayControlMsg::WindowRequestIdr {
            stream_id: 2,
            reason: 1,
        },
        DisplayControlMsg::WindowListAppsReq,
        DisplayControlMsg::WindowGetAppIconsReq {
            app_ids: vec!["com.apple.Safari".to_string()],
        },
    ];
    for msg in &readonly_msgs {
        assert!(!is_window_ctrl_write_op(msg));
        assert!(should_allow_window_ctrl(true, msg));
    }

    // window_mode_set_audio 在 watch_only 下严格禁止 mute_host: true。
    assert!(validate_audio_control_for_watch_only(true, true).is_err());
    assert!(validate_audio_control_for_watch_only(true, false).is_ok());
    assert!(validate_audio_control_for_watch_only(false, true).is_ok());
}

fn make_topology_item(
    window_id: u32,
    app_id: &str,
    state: WindowTopologyState,
) -> WindowTopologyItem {
    WindowTopologyItem {
        window_id,
        stream_id: 1,
        app_id: app_id.to_string(),
        parent_window_id: None,
        kind: WindowKind::Main,
        state,
        rel_x: 0,
        rel_y: 0,
        rel_w: 800,
        rel_h: 600,
        scale_factor: 200,
        title: app_id.to_string(),
        z_order: 1,
        resizable: true,
        is_overlay_preview: false,
        live_icon_hash: None,
        content_inset: None,
    }
}

#[test]
fn picker_open_state_and_topology_reconcile_clear_closed_desired_apps() {
    let dir = std::env::temp_dir().join(format!(
        "rc-ui-wm-picker-test-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let _ = std::fs::create_dir_all(&dir);
    let (rt, _coord) = WindowModeRuntime::new_with_coordinator(false, Some(&dir));

    assert!(!rt.is_picker_open());
    assert!(!rt.has_desired_apps());

    rt.set_picker_open(true);
    assert!(rt.is_picker_open());
    rt.set_picker_open(false);
    assert!(!rt.is_picker_open());

    // 启动中应用（此前 topology 尚无窗口）收到空拓扑时不应被误清。
    rt.track_desired_app("com.apple.Notes");
    rt.track_desired_app("com.apple.TextEdit");
    assert!(rt.has_desired_apps());
    {
        let mut cache = rt.cache.lock().unwrap();
        reconcile_topology_and_desired_apps(&mut cache, &[]);
        assert_eq!(
            cache.desired_open_apps,
            vec![
                "com.apple.Notes".to_string(),
                "com.apple.TextEdit".to_string()
            ]
        );

        // 两个应用先后出现窗口。
        reconcile_topology_and_desired_apps(
            &mut cache,
            &[
                make_topology_item(1, "com.apple.Notes", WindowTopologyState::Normal),
                make_topology_item(2, "com.apple.TextEdit", WindowTopologyState::Normal),
            ],
        );
        assert_eq!(cache.desired_open_apps.len(), 2);

        // 用户关闭 Notes 的最后一个窗口（× / Cmd+W）-> 仅清除 Notes，保留 TextEdit。
        reconcile_topology_and_desired_apps(
            &mut cache,
            &[make_topology_item(
                2,
                "com.apple.TextEdit",
                WindowTopologyState::Normal,
            )],
        );
        assert_eq!(
            cache.desired_open_apps,
            vec!["com.apple.TextEdit".to_string()]
        );

        // 用户关闭 TextEdit 的最后一个窗口 -> desired_open_apps 归零。
        reconcile_topology_and_desired_apps(&mut cache, &[]);
        assert!(cache.desired_open_apps.is_empty());
    }
    assert!(!rt.has_desired_apps());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn idle_window_mode_disconnect_predicate_protects_desktop_tools_and_picker() {
    // 1. 纯工具无头会话、无选择器、无期望应用、无桌面/工具窗/代理 -> 必须断开。
    assert!(should_disconnect_idle_window_mode_session(
        false, false, false, true, false
    ));
    // 2. 正在重连/协商中的纯工具无头会话、已彻底空闲 -> 也应断开。
    assert!(should_disconnect_idle_window_mode_session(
        false, false, false, false, true
    ));
    // 3. 选择器仍打开 -> 绝不断开。
    assert!(!should_disconnect_idle_window_mode_session(
        true, false, false, true, false
    ));
    // 4. 仍有期望打开的单应用（打开中）-> 绝不断开。
    assert!(!should_disconnect_idle_window_mode_session(
        false, true, false, true, false
    ));
    // 5. 仍有桌面 session 窗或 terminal/transfer/portmap 或活跃代理 -> 绝不断开。
    assert!(!should_disconnect_idle_window_mode_session(
        false, false, true, true, false
    ));
    // 6. 非纯工具会话（完整桌面会话 !tools_only）或已断开 -> 绝不断开。
    assert!(!should_disconnect_idle_window_mode_session(
        false, false, false, false, false
    ));
}

#[test]
fn session_replaced_for_new_connect_preserves_picker_open_and_does_not_abort_inflight_connect() {
    let state = AppState::new_for_test();

    // 1. 模拟设备 A 已打开单应用 Dock 代理，随后用户在设备 B 打开应用选择器触发无头建连。
    state.window_mode.track_desired_app("com.apple.Notes");
    state
        .dock_proxies
        .handle_topology_update(
            1,
            &[make_topology_item(
                101,
                "com.apple.Notes",
                WindowTopologyState::Normal,
            )],
        )
        .expect("spawn simulated proxy for device A");
    assert!(state.dock_proxies.has_active_proxies());

    // 2. 前端在调用 open_session(headless=true) 之前先同步 picker_open = true；
    //    open_session 递增 session_open_epoch、记录 tools_only=true 参数并置位 connecting_epoch。
    state.window_mode.set_picker_open(true);
    let my_epoch = state.session_open_epoch.fetch_add(1, Ordering::AcqRel) + 1;
    state.connecting_epoch.store(my_epoch, Ordering::Release);
    *state
        .last_session_params
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = Some((
        false,
        ActiveSessionMeta {
            target: "device-b".to_string(),
            device_key: "device-b".to_string(),
            device_name: "Device B".to_string(),
            tools_only: true,
            ..Default::default()
        },
    ));

    // 3. open_session 替换旧会话时调用 reset_window_mode_for_new_connect_state（对应 on_session_replaced_for_new_connect）：
    //    (a) 必须保留 picker_open == true，同时清理旧设备的 desired_open_apps 与代理；
    //    (b) 绝不触发 disconnect_active_session，session_open_epoch 与 connecting_epoch 均保持不变！
    let (had_proxies, snap) = reset_window_mode_for_new_connect_state(&state);
    assert!(had_proxies, "device A proxy must be torn down");
    assert!(
        state.window_mode.is_picker_open(),
        "open_session replacement must preserve picker_open == true"
    );
    assert!(snap.desired_apps.is_empty());
    assert!(snap.active_apps.is_empty());
    assert!(!state.dock_proxies.has_active_proxies());
    assert_eq!(
        state.session_open_epoch.load(Ordering::Acquire),
        my_epoch,
        "tearing down device A proxy must NOT bump session_open_epoch or abort device B connect"
    );
    assert_eq!(
        state.connecting_epoch.load(Ordering::Acquire),
        my_epoch,
        "connecting_epoch must stay armed for in-flight device B connect"
    );
    assert!(state.is_connecting_current_epoch());
}
