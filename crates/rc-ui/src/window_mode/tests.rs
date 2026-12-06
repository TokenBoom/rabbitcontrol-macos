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
        parse_display_scheme(Some("virtual-display")),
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
    let (rt, coord) = WindowModeRuntime::new_with_coordinator(
        false,
        WindowDisplaySchemeMode::PhysicalScreen,
        Some(&dir),
    );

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

    // window_mode_set_audio 在 watch_only 下严格禁止 mute_host: true 与 SystemMix（P2-3）。
    assert!(
        validate_audio_control_for_watch_only(true, true, WindowAudioMode::SharedAppsOnly).is_err()
    );
    assert!(
        validate_audio_control_for_watch_only(true, false, WindowAudioMode::SystemMix).is_err()
    );
    assert!(
        validate_audio_control_for_watch_only(true, false, WindowAudioMode::SharedAppsOnly).is_ok()
    );
    assert!(validate_audio_control_for_watch_only(true, false, WindowAudioMode::Muted).is_ok());
    assert!(validate_audio_control_for_watch_only(false, true, WindowAudioMode::SystemMix).is_ok());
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
    let (rt, _coord) = WindowModeRuntime::new_with_coordinator(
        false,
        WindowDisplaySchemeMode::PhysicalScreen,
        Some(&dir),
    );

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

#[test]
fn os_screen_lock_combines_independently_with_app_lock_and_drives_dock_proxies() {
    use rc_ui::input_bridge::UiInputEvent;

    let state = AppState::new_for_test();
    state.set_app_client_locked(false);
    state.input_gate_ok.store(true, Ordering::Release);
    assert!(!state.is_client_locked());
    assert!(!state.dock_proxies.is_client_locked());

    // 仅 OS 锁屏/休眠生效 -> 有效锁定态为 true，代理门禁与输入快路径均立即拦截，
    // 但非破坏性冻结绝不销毁活跃代理与元数据（P0-1），解锁后无缝恢复。
    state
        .dock_proxies
        .register_app_metadata("com.apple.TextEdit", "TextEdit", None);
    state
        .dock_proxies
        .handle_topology_update(
            1,
            &[make_topology_item(
                301,
                "com.apple.TextEdit",
                WindowTopologyState::Normal,
            )],
        )
        .expect("spawn simulated proxy before os lock");
    assert!(state.dock_proxies.has_active_proxies());
    assert_eq!(state.dock_proxies.metadata_cache_len(), 1);

    state.set_os_screen_locked(true);
    assert!(state.is_client_locked());
    assert!(state.dock_proxies.is_client_locked());
    assert!(
        state.dock_proxies.has_active_proxies(),
        "P0-1: OS screen lock must freeze write gate without killing active proxies"
    );
    assert_eq!(
        state.dock_proxies.metadata_cache_len(),
        1,
        "P0-1: OS screen lock must preserve metadata_by_app"
    );
    assert!(state
        .send_input_fast(&UiInputEvent::MouseMove {
            x: 10.0,
            y: 10.0,
            stage_w: 800.0,
            stage_h: 600.0,
        })
        .is_err());

    // OS 解锁且 app_lock == false -> 恢复解锁态，代理仍存活。
    state.set_os_screen_locked(false);
    assert!(!state.is_client_locked());
    assert!(!state.dock_proxies.is_client_locked());
    assert!(state.dock_proxies.has_active_proxies());

    // 显式 App PIN 锁定仍走破坏性 shutdown_all() 清理活跃代理。
    state.set_app_client_locked(true);
    assert!(!state.dock_proxies.has_active_proxies());
    state.set_os_screen_locked(true);
    state.set_os_screen_locked(false);
    assert!(state.is_client_locked());
    assert!(state.dock_proxies.is_client_locked());

    // 反之 app_lock 解锁而 os_lock 仍置位 -> 仍保持锁定，直到 OS 解锁。
    state.set_os_screen_locked(true);
    state.set_app_client_locked(false);
    assert!(state.is_client_locked());
    assert!(state.dock_proxies.is_client_locked());
    state.set_os_screen_locked(false);
    assert!(!state.is_client_locked());
    assert!(!state.dock_proxies.is_client_locked());
}

#[test]
fn detach_window_keeps_app_when_other_windows_remain_and_stops_when_last() {
    use super::events::{filter_and_prune_detached_topology, reconcile_topology_and_desired_apps};
    use super::sink::{
        effective_mute_host_for_toggle, resolve_detach_window_action, DetachWindowOutcome,
    };

    let mut popover = make_topology_item(12, "com.apple.TextEdit", WindowTopologyState::Normal);
    popover.kind = WindowKind::Popover;
    popover.parent_window_id = Some(10);
    let mut cache = super::WindowModeCache {
        desired_open_apps: vec![
            "com.apple.TextEdit".to_string(),
            "com.apple.Safari".to_string(),
        ],
        topology: vec![
            make_topology_item(10, "com.apple.TextEdit", WindowTopologyState::Normal),
            make_topology_item(11, "com.apple.TextEdit", WindowTopologyState::Normal),
            popover.clone(),
            make_topology_item(20, "com.apple.Safari", WindowTopologyState::Normal),
        ],
        ..Default::default()
    };

    // 1) 分离窗口 10（连带其子弹窗 12）后仍剩余窗口 11 -> 不停止共享，保留 desired_open_apps，
    //    且窗口 10 与子弹窗 12 记入 detached_window_ids 供后续宿主拓扑过滤防复活（P0-2）。
    let out1 = resolve_detach_window_action(&mut cache, 10);
    assert_eq!(
        out1,
        DetachWindowOutcome {
            detached_window_ids: vec![10, 12],
            stop_app_id: None,
        }
    );
    assert_eq!(cache.topology.len(), 2);
    assert_eq!(
        cache.detached_window_ids.get(&10).map(String::as_str),
        Some("com.apple.TextEdit")
    );
    assert_eq!(
        cache.detached_window_ids.get(&12).map(String::as_str),
        Some("com.apple.TextEdit")
    );
    assert!(cache
        .desired_open_apps
        .contains(&"com.apple.TextEdit".to_string()));

    // 1b) 宿主下一次全量拓扑 tick 仍含窗口 10、原弹窗 12 与新派生弹窗 13 -> 必须全部过滤，绝不复活！
    let mut new_popover = make_topology_item(13, "com.apple.TextEdit", WindowTopologyState::Normal);
    new_popover.kind = WindowKind::Popover;
    new_popover.parent_window_id = Some(10);
    let raw_tick = vec![
        make_topology_item(10, "com.apple.TextEdit", WindowTopologyState::Normal),
        make_topology_item(11, "com.apple.TextEdit", WindowTopologyState::Normal),
        popover,
        new_popover,
        make_topology_item(20, "com.apple.Safari", WindowTopologyState::Normal),
    ];
    let filtered = filter_and_prune_detached_topology(&mut cache, &raw_tick);
    let filtered_ids: Vec<u32> = filtered.iter().map(|w| w.window_id).collect();
    assert_eq!(filtered_ids, vec![11, 20]);
    reconcile_topology_and_desired_apps(&mut cache, &filtered);
    assert_eq!(cache.topology.len(), 2);
    assert!(cache
        .desired_open_apps
        .contains(&"com.apple.TextEdit".to_string()));

    // 1c) 若宿主拓扑中窗口 10 与 12 自然关闭消失 -> detached_window_ids 自动修剪清空。
    let raw_after_host_close = vec![
        make_topology_item(11, "com.apple.TextEdit", WindowTopologyState::Normal),
        make_topology_item(20, "com.apple.Safari", WindowTopologyState::Normal),
    ];
    let filtered_after = filter_and_prune_detached_topology(&mut cache, &raw_after_host_close);
    assert_eq!(filtered_after.len(), 2);
    assert!(cache.detached_window_ids.is_empty());

    // 2) 分离最后一个窗口 11 -> 移出 desired_open_apps 并返回 Some("com.apple.TextEdit") 通知停止共享；
    //    随后代理退出触发 resolve_proxy_closed_by_user 绝不可清空 detached_window_ids，
    //    确保 watch_only（不发 WindowCloseAppReq）或交互模式在途拓扑包均不会无限复活僵尸代理。
    let out2 = resolve_detach_window_action(&mut cache, 11);
    assert_eq!(
        out2,
        DetachWindowOutcome {
            detached_window_ids: vec![11],
            stop_app_id: Some("com.apple.TextEdit".to_string()),
        }
    );
    let extra_detached =
        super::sink::resolve_proxy_closed_by_user(&mut cache, "com.apple.TextEdit");
    assert!(extra_detached.is_empty());
    assert!(cache.detached_window_ids.contains_key(&11));
    assert!(!cache
        .desired_open_apps
        .contains(&"com.apple.TextEdit".to_string()));
    assert!(cache
        .desired_open_apps
        .contains(&"com.apple.Safari".to_string()));
    let watch_only_tick = vec![
        make_topology_item(11, "com.apple.TextEdit", WindowTopologyState::Normal),
        make_topology_item(20, "com.apple.Safari", WindowTopologyState::Normal),
    ];
    let filtered_watch_only = filter_and_prune_detached_topology(&mut cache, &watch_only_tick);
    assert_eq!(
        filtered_watch_only
            .iter()
            .map(|w| w.window_id)
            .collect::<Vec<_>>(),
        vec![20]
    );

    // 2b) watch_only 下直接 Cmd+Q / Dock 退出多窗应用 Safari（不经过 DetachWindow）->
    //     resolve_proxy_closed_by_user 记入其全部窗口，下一次宿主拓扑过滤为空且不复活。
    cache.topology.push(make_topology_item(
        21,
        "com.apple.Safari",
        WindowTopologyState::Normal,
    ));
    let safari_detached = super::sink::resolve_proxy_closed_by_user(&mut cache, "com.apple.Safari");
    assert_eq!(safari_detached, vec![20, 21]);
    let safari_tick = vec![
        make_topology_item(20, "com.apple.Safari", WindowTopologyState::Normal),
        make_topology_item(21, "com.apple.Safari", WindowTopologyState::Normal),
    ];
    let filtered_safari = filter_and_prune_detached_topology(&mut cache, &safari_tick);
    assert!(filtered_safari.is_empty());

    // 2c) 交互模式下宿主确认关闭并停止上报后，detached_window_ids 自动修剪清空。
    let filtered_empty = filter_and_prune_detached_topology(&mut cache, &[]);
    assert!(filtered_empty.is_empty());
    assert!(cache.detached_window_ids.is_empty());

    // 3) 未知窗口 ID 返回空结果。
    assert_eq!(
        resolve_detach_window_action(&mut cache, 999),
        DetachWindowOutcome {
            detached_window_ids: Vec::new(),
            stop_app_id: None,
        }
    );

    // 4) AUDIO-P0-1：watch_only 模式下静音切换绝不携带 mute_host = true。
    assert!(!effective_mute_host_for_toggle(true, true));
    assert!(!effective_mute_host_for_toggle(true, false));
    assert!(effective_mute_host_for_toggle(false, true));
    assert!(!effective_mute_host_for_toggle(false, false));
}

#[test]
fn snapshot_incremental_omits_icons_and_carries_session_and_device_scope() {
    use super::events::{active_session_device_key_if_sid, on_session_ended_terminal_state};
    use crate::state::ActiveSession;
    use rc_ui::session_bridge::{SessionHandle, UiSessionConfig};
    use std::net::SocketAddr;
    use std::sync::Arc;

    let state = AppState::new_for_test();
    {
        let mut cache = state.window_mode.cache.lock().unwrap();
        cache.session_id = Some(42);
        cache.device_key = Some("dev-mac-a".to_string());
        cache
            .icons_base64
            .insert("com.apple.Notes".to_string(), "iVBORw0KGgo=".to_string());
    }

    let full = state.window_mode.snapshot(&state.dock_proxies);
    assert_eq!(full.session_id, Some(42));
    assert_eq!(full.device_key.as_deref(), Some("dev-mac-a"));
    assert_eq!(full.icons.len(), 1);

    let inc = state.window_mode.snapshot_incremental(&state.dock_proxies);
    assert_eq!(inc.session_id, Some(42));
    assert_eq!(inc.device_key.as_deref(), Some("dev-mac-a"));
    assert!(
        inc.icons.is_empty(),
        "PERF-P1-3: incremental state broadcast must omit full icons map"
    );
    let json = serde_json::to_value(&inc).expect("serialize incremental snapshot");
    assert_eq!(json.get("sessionId"), Some(&serde_json::json!(42)));
    assert_eq!(json.get("deviceKey"), Some(&serde_json::json!("dev-mac-a")));

    // LIFE-P0-3：poller TOCTOU 会话代际复核。
    let handle = Arc::new(SessionHandle::spawn(UiSessionConfig {
        connect_addr: SocketAddr::from(([127, 0, 0, 1], 1)),
        tools_only: true,
        ..Default::default()
    }));
    let mut active = ActiveSession::new(42, handle, false);
    active.meta.device_key = "dev-mac-a".to_string();
    *state.session.lock().unwrap() = Some(active);
    assert_eq!(
        active_session_device_key_if_sid(&state, 42),
        Some(Some("dev-mac-a".to_string()))
    );
    assert_eq!(active_session_device_key_if_sid(&state, 41), None);

    // LIFE-P0-3：on_session_ended_terminal 在途新设备连接期保留 picker_open，非连接期则清空。
    state
        .dock_proxies
        .set_remote_device_name(Some("Mac Mini".to_string()));
    state.window_mode.set_picker_open(true);
    let ep = state.session_open_epoch.fetch_add(1, Ordering::AcqRel) + 1;
    state.connecting_epoch.store(ep, Ordering::Release);
    let (_had, ended_snap) = on_session_ended_terminal_state(&state);
    assert!(
        state.window_mode.is_picker_open(),
        "Device A end must not clear picker_open while Device B is connecting"
    );
    assert_eq!(ended_snap.session_id, None);
    assert_eq!(ended_snap.device_key, None);
    assert_eq!(state.dock_proxies.remote_device_name(), None);

    state.clear_connecting_epoch(ep);
    let _ = on_session_ended_terminal_state(&state);
    assert!(!state.window_mode.is_picker_open());
}

#[test]
fn cursor_shape_classifier_maps_standard_cursor_geometries() {
    use super::events::classify_cursor_shape_kind;
    use base64::Engine as _;

    // 1) 不可见或无自定义形状 -> arrow。
    assert_eq!(
        classify_cursor_shape_kind(false, true, 32, 32, 16, 16, None),
        "arrow"
    );
    assert_eq!(
        classify_cursor_shape_kind(true, false, 32, 32, 16, 16, None),
        "arrow"
    );
    // 2) 左上热点 -> arrow；顶部偏中热点 -> pointing_hand。
    assert_eq!(
        classify_cursor_shape_kind(true, true, 32, 32, 4, 4, None),
        "arrow"
    );
    assert_eq!(
        classify_cursor_shape_kind(true, true, 32, 32, 12, 3, None),
        "pointing_hand"
    );
    // 3) 居中热点 + 细竖条 RGBA -> ibeam。
    let mut ibeam = vec![0u8; 32 * 32 * 4];
    for y in 4..28 {
        for x in 14..18 {
            ibeam[(y * 32 + x) * 4 + 3] = 255;
        }
    }
    let ibeam_b64 = base64::engine::general_purpose::STANDARD.encode(&ibeam);
    assert_eq!(
        classify_cursor_shape_kind(true, true, 32, 32, 16, 16, Some(&ibeam_b64)),
        "ibeam"
    );
    // 4) 居中热点 + 横宽 RGBA -> resize_lr。
    let mut resize_lr = vec![0u8; 32 * 32 * 4];
    for y in 12..20 {
        for x in 4..28 {
            resize_lr[(y * 32 + x) * 4 + 3] = 255;
        }
    }
    let lr_b64 = base64::engine::general_purpose::STANDARD.encode(&resize_lr);
    assert_eq!(
        classify_cursor_shape_kind(true, true, 32, 32, 16, 16, Some(&lr_b64)),
        "resize_lr"
    );
    // 5) 居中热点 + 十字像素（四角透明）-> crosshair。
    let mut cross = vec![0u8; 32 * 32 * 4];
    for i in 6..26 {
        cross[(16 * 32 + i) * 4 + 3] = 255;
        cross[(i * 32 + 16) * 4 + 3] = 255;
    }
    let cross_b64 = base64::engine::general_purpose::STANDARD.encode(&cross);
    assert_eq!(
        classify_cursor_shape_kind(true, true, 32, 32, 16, 16, Some(&cross_b64)),
        "crosshair"
    );
}

#[test]
fn mode_p1_decisions_and_fast_window_input_path_work_without_session_lock() {
    use crate::commands::session::should_preserve_existing_session_before_connect;
    use crate::state::ActiveSession;
    use crate::window::should_downgrade_session_window_on_close;
    use rc_input::InputEvent;
    use rc_ui::session_bridge::{SessionHandle, UiSessionConfig};
    use std::net::SocketAddr;
    use std::sync::Arc;

    // MODE-P1-1：有其他工具窗或单应用代理且非显式锁屏断连时降级回 tools_only。
    assert!(should_downgrade_session_window_on_close(None, true));
    assert!(should_downgrade_session_window_on_close(Some(false), true));
    assert!(!should_downgrade_session_window_on_close(Some(true), true));
    assert!(!should_downgrade_session_window_on_close(None, false));

    // MODE-P1-2：切不同目标设备且当前有活跃会话/代理时，先保活旧设备直至新连接信令与安全就绪。
    assert!(should_preserve_existing_session_before_connect(true, false));
    assert!(!should_preserve_existing_session_before_connect(true, true));
    assert!(!should_preserve_existing_session_before_connect(
        false, false
    ));

    // PERF-P2-3：持有 st.session 粗锁期间，单应用窗口输入快路径仍可零阻塞执行。
    let state = AppState::new_for_test();
    let handle = Arc::new(SessionHandle::spawn(UiSessionConfig {
        connect_addr: SocketAddr::from(([127, 0, 0, 1], 1)),
        tools_only: true,
        ..Default::default()
    }));
    let active = ActiveSession::new(88, handle, false);
    state.set_active_input(active.input_target());
    *state.session.lock().unwrap() = Some(active);

    let _hold_session_lock = state.session.lock().unwrap();
    state.send_window_input_fast(101, InputEvent::MouseMove { x: 32000, y: 18000 });
    state.send_window_unicode_text_fast(101, "你好".to_string());
}

#[test]
fn user_audio_unmute_survives_downgrade_and_reupgrade_without_idle_mute_clobber() {
    use super::commands::{apply_audio_settings_to_cache, send_session_audio_muted};
    use super::events::mute_audio_if_idle_tools_only;
    use crate::state::ActiveSession;
    use rc_ui::session_bridge::{SessionHandle, UiSessionConfig};
    use std::net::SocketAddr;
    use std::sync::Arc;

    let state = AppState::new_for_test();
    let handle = Arc::new(SessionHandle::spawn(UiSessionConfig {
        connect_addr: SocketAddr::from(([127, 0, 0, 1], 1)),
        tools_only: true,
        ..Default::default()
    }));
    let mut active = ActiveSession::new(99, handle, false);
    active.meta.tools_only = true;
    active.meta.media_active = false;
    active.meta.audio_enabled = false;
    let saved_meta = active.meta.clone();
    *state.session.lock().unwrap() = Some(active);
    *state.last_session_params.lock().unwrap() = Some((false, saved_meta));

    // P1-1：watch_only 下切换本地音频开关时绝不覆盖用户保存的 mute_host 偏好。
    {
        let mut cache = state.window_mode.cache.lock().unwrap();
        cache.mute_host = true;
        apply_audio_settings_to_cache(&mut cache, true, false, false, WindowAudioMode::Muted);
        assert!(!cache.audio_enabled);
        assert!(
            cache.mute_host,
            "watch_only local mute toggle must preserve saved mute_host preference"
        );
        apply_audio_settings_to_cache(
            &mut cache,
            false,
            true,
            false,
            WindowAudioMode::SharedAppsOnly,
        );
        assert!(cache.audio_enabled);
        assert!(!cache.mute_host);
    }

    // P1-3：桌面静音 -> 降级单应用 -> 单应用侧取消静音 -> 再热升级回桌面，必须保留未静音态。
    send_session_audio_muted(&state, false);
    {
        let slot = state.session.lock().unwrap();
        let active_ref = slot.as_ref().expect("active session");
        assert!(active_ref.meta.audio_enabled);
        let reupgrade_effective =
            active_ref.meta.audio_enabled && state.window_mode.is_audio_enabled();
        assert!(
            reupgrade_effective,
            "re-upgrading to desktop after proxy unmute must keep audio enabled"
        );
    }
    assert!(
        state
            .last_session_params
            .lock()
            .unwrap()
            .as_ref()
            .expect("last_session_params")
            .1
            .audio_enabled
    );

    // 自动空闲静音（mute_audio_if_idle_tools_only）绝不可覆盖用户音频偏好。
    assert!(!state.dock_proxies.has_active_proxies());
    mute_audio_if_idle_tools_only(&state);
    assert!(
        state
            .session
            .lock()
            .unwrap()
            .as_ref()
            .expect("active session")
            .meta
            .audio_enabled
    );
    assert!(
        state
            .last_session_params
            .lock()
            .unwrap()
            .as_ref()
            .expect("last_session_params")
            .1
            .audio_enabled
    );
}

#[test]
fn p1_4_capabilities_false_resets_replayed_for_sid_for_same_sid_replay() {
    use super::events::apply_window_mode_capabilities_state;

    let state = AppState::new_for_test();
    state.window_mode.track_desired_app("com.apple.Notes");

    let supported = WindowModeCapabilities {
        supports_window_mode: true,
        supports_app_audio: true,
        ..WindowModeCapabilities::default()
    };
    let unsupported = WindowModeCapabilities::default();

    // 1. 首次收到 supports_window_mode=true -> 记录 replayed_for_sid = Some(77)。
    assert!(apply_window_mode_capabilities_state(
        &state,
        77,
        Some("dev-1".to_string()),
        supported
    ));
    assert_eq!(
        state.window_mode.cache.lock().unwrap().replayed_for_sid,
        Some(77)
    );

    // 2. Host 锁屏或纯 IP ReconnectOutcome::Rebuilt 收到 supports_window_mode=false -> 清零 replayed_for_sid。
    assert!(!apply_window_mode_capabilities_state(
        &state,
        77,
        Some("dev-1".to_string()),
        unsupported
    ));
    assert_eq!(
        state.window_mode.cache.lock().unwrap().replayed_for_sid,
        None
    );

    // 3. Host 解锁或重连恢复后同 sid 再次收到 supports_window_mode=true -> 必须重新触发重放并写回 Some(77)。
    assert!(apply_window_mode_capabilities_state(
        &state,
        77,
        Some("dev-1".to_string()),
        supported
    ));
    assert_eq!(
        state.window_mode.cache.lock().unwrap().replayed_for_sid,
        Some(77)
    );
}

#[test]
fn p1_2_desktop_set_audio_muted_syncs_window_mode_cache_and_promotes_muted_mode() {
    use super::commands::sync_window_mode_audio_from_desktop_mute;
    use rc_ui::session_bridge::{SessionHandle, UiSessionConfig};
    use std::net::SocketAddr;
    use std::sync::Arc;

    let state = AppState::new_for_test();
    let handle = Arc::new(SessionHandle::spawn(UiSessionConfig {
        connect_addr: SocketAddr::from(([127, 0, 0, 1], 1)),
        tools_only: false,
        ..Default::default()
    }));

    // 1. 桌面端静音 -> 同步 window_mode.cache.audio_enabled = false。
    {
        let mut cache = state.window_mode.cache.lock().unwrap();
        cache.audio_enabled = true;
        cache.audio_mode = WindowAudioMode::Muted;
    }
    sync_window_mode_audio_from_desktop_mute(&state, &handle, false, true);
    assert!(!state.window_mode.cache.lock().unwrap().audio_enabled);

    // 2. 桌面端取消静音 -> audio_enabled = true，且将 Muted 提升为 SharedAppsOnly。
    sync_window_mode_audio_from_desktop_mute(&state, &handle, false, false);
    {
        let cache = state.window_mode.cache.lock().unwrap();
        assert!(cache.audio_enabled);
        assert_eq!(cache.audio_mode, WindowAudioMode::SharedAppsOnly);
    }
}

#[test]
fn b4_display_scheme_persistence_atomic_intent_prevents_clobber_and_preserves_service_prefs() {
    use super::persist_window_display_scheme_blocking;
    use rc_ui::app_prefs::{self, AppPrefs};

    let state = AppState::new_for_test();
    let dir = std::env::temp_dir().join(format!(
        "rc-ui-b4-prefs-test-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let prefs_path = dir.join("prefs.json");

    // 模拟 service-managed 磁盘上已有其他字段变更（lock_on_exit = true）
    let disk_seed = AppPrefs {
        lock_on_exit: true,
        window_display_scheme: "physical_screen".to_string(),
        ..AppPrefs::default()
    };
    app_prefs::save_to_path(&prefs_path, &disk_seed).expect("seed disk prefs");
    state.set_service_proxy(true);

    // 1. 并发双击：先记录 seq1 (VirtualDisplay)，紧接着记录 seq2 (PhysicalScreen)
    let seq1 = state
        .window_mode
        .record_display_scheme_pref_intent(WindowDisplaySchemeMode::VirtualDisplay);
    let seq2 = state
        .window_mode
        .record_display_scheme_pref_intent(WindowDisplaySchemeMode::PhysicalScreen);
    assert!(seq2 > seq1);

    // 2. 新任务 seq2 先落盘 -> 成功写入 "physical_screen" 且保留磁盘 lock_on_exit = true
    assert!(persist_window_display_scheme_blocking(
        &state,
        &prefs_path,
        seq2
    ));
    // 3. 迟到旧任务 seq1 后到达 -> 因 latest_seq != seq1 必须被跳过，绝不反写 "virtual_display"
    assert!(!persist_window_display_scheme_blocking(
        &state,
        &prefs_path,
        seq1
    ));

    let loaded = app_prefs::load_from_path(&prefs_path);
    assert_eq!(loaded.window_display_scheme, "physical_screen");
    assert!(
        loaded.lock_on_exit,
        "service-managed 重载合并必须保留磁盘上其他并发字段"
    );

    // 4. 显式切至 VirtualDisplay 正常持久化并同步内存 state.prefs
    let seq3 = state
        .window_mode
        .record_display_scheme_pref_intent(WindowDisplaySchemeMode::VirtualDisplay);
    assert!(persist_window_display_scheme_blocking(
        &state,
        &prefs_path,
        seq3
    ));
    assert_eq!(
        app_prefs::load_from_path(&prefs_path).window_display_scheme,
        "virtual_display"
    );
    assert_eq!(
        state.prefs.lock().unwrap().window_display_scheme,
        "virtual_display"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn b3_4_virtual_display_error_reverts_window_mode_and_rolls_back_pref_without_blocking_fullscreen()
{
    use super::events::apply_virtual_display_error_state;
    use super::persist_window_display_scheme_blocking;
    use crate::state::ActiveSession;
    use rc_ui::app_prefs;
    use rc_ui::session_bridge::{SessionHandle, UiSessionConfig};
    use std::net::SocketAddr;
    use std::sync::Arc;

    // 1. VirtualDisplayError 严禁进入 is_window_mode_update，确保全屏 session://update 透传不变
    assert!(!is_window_mode_update(
        &SessionUpdate::VirtualDisplayError {
            message: "quota exceeded".to_string()
        }
    ));

    let state = AppState::new_for_test();
    let handle = Arc::new(SessionHandle::spawn(UiSessionConfig {
        connect_addr: SocketAddr::from(([127, 0, 0, 1], 1)),
        tools_only: true,
        ..Default::default()
    }));
    let mut active = ActiveSession::new(88, handle, false);
    active.set_meta(ActiveSessionMeta {
        device_key: "mac-mini-1".to_string(),
        ..Default::default()
    });
    *state.session.lock().unwrap() = Some(active);

    // 2. 当窗口模式处于 PhysicalScreen（全屏自建虚拟屏失败场景）-> 返回 None，绝不误触发窗口回退
    {
        let mut cache = state.window_mode.cache.lock().unwrap();
        cache.session_id = Some(88);
        cache.display_scheme = WindowDisplaySchemeMode::PhysicalScreen;
    }
    assert!(apply_virtual_display_error_state(&state, 88).is_none());

    // 3. 当窗口模式处于 VirtualDisplay 且确已显式发起窗口模式虚拟屏请求 -> 收到错误后立即回退 PhysicalScreen 并作废 seq_virt
    let seq_virt = state
        .window_mode
        .record_display_scheme_pref_intent(WindowDisplaySchemeMode::VirtualDisplay);
    {
        let mut cache = state.window_mode.cache.lock().unwrap();
        cache.display_scheme = WindowDisplaySchemeMode::VirtualDisplay;
        cache.window_mode_vd_requested = true;
    }
    // 过期 sid 必须被忽略
    assert!(apply_virtual_display_error_state(&state, 87).is_none());
    assert_eq!(
        state.window_mode.cache.lock().unwrap().display_scheme,
        WindowDisplaySchemeMode::VirtualDisplay
    );

    let dir = std::env::temp_dir().join(format!(
        "rc-ui-b3-4-rollback-test-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let prefs_path = dir.join("prefs.json");
    // 种子化磁盘与内存均为 "virtual_display"，确保回滚路径真实执行覆盖写盘而非命中无改动短路。
    let mut seed_prefs = rc_ui::app_prefs::AppPrefs {
        window_display_scheme: "virtual_display".to_string(),
        ..Default::default()
    };
    app_prefs::save_to_path(&prefs_path, &seed_prefs).expect("seed virtual_display on disk");
    *state.prefs.lock().unwrap() = seed_prefs.clone();

    let (dev_key, rollback_seq, snap) =
        apply_virtual_display_error_state(&state, 88).expect("should revert virtual display");
    assert_eq!(dev_key.as_deref(), Some("mac-mini-1"));
    assert_eq!(snap.display_scheme, WindowDisplaySchemeMode::PhysicalScreen);
    assert!(
        !state
            .window_mode
            .cache
            .lock()
            .unwrap()
            .window_mode_vd_requested
    );
    assert!(rollback_seq > seq_virt);
    // 在异步落盘尚未完成前，resolve_persisted_display_scheme 仍应立即返回最新的 PhysicalScreen 回滚意图（P1-4）。
    assert_eq!(
        state
            .window_mode
            .resolve_persisted_display_scheme(WindowDisplaySchemeMode::VirtualDisplay),
        WindowDisplaySchemeMode::PhysicalScreen
    );

    assert!(persist_window_display_scheme_blocking(
        &state,
        &prefs_path,
        rollback_seq
    ));
    assert!(!persist_window_display_scheme_blocking(
        &state,
        &prefs_path,
        seq_virt
    ));
    assert_eq!(
        app_prefs::load_from_path(&prefs_path).window_display_scheme,
        "physical_screen"
    );
    assert_eq!(
        state.prefs.lock().unwrap().window_display_scheme,
        "physical_screen"
    );

    // 验证 service_proxy 早返回路径也会同步磁盘上其他并发字段至 state.prefs（P2-2）
    seed_prefs.window_display_scheme = "physical_screen".to_string();
    seed_prefs.lock_on_exit = true;
    app_prefs::save_to_path(&prefs_path, &seed_prefs).expect("update disk lock_on_exit");
    state.set_service_proxy(true);
    let seq_noop = state
        .window_mode
        .record_display_scheme_pref_intent(WindowDisplaySchemeMode::PhysicalScreen);
    assert!(persist_window_display_scheme_blocking(
        &state,
        &prefs_path,
        seq_noop
    ));
    assert!(state.prefs.lock().unwrap().lock_on_exit);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn b4_on_session_attached_applies_saved_display_scheme_and_preserves_same_device_rescue_on_reconnect(
) {
    use super::events::on_session_attached;
    use rc_ui::session_bridge::{SessionHandle, UiSessionConfig};
    use std::net::SocketAddr;
    use std::sync::Arc;

    let state = AppState::new_for_test();
    let handle = Arc::new(SessionHandle::spawn(UiSessionConfig {
        connect_addr: SocketAddr::from(([127, 0, 0, 1], 1)),
        tools_only: true,
        ..Default::default()
    }));

    // 1. 新会话连接：注入持久化偏好 VirtualDisplay
    on_session_attached(
        &state,
        &handle,
        false,
        10,
        "dev-a",
        "Mac mini",
        false,
        true,
        "preset-1".to_string(),
        WindowDisplaySchemeMode::VirtualDisplay,
    );
    assert_eq!(
        state.window_mode.cache.lock().unwrap().display_scheme,
        WindowDisplaySchemeMode::VirtualDisplay
    );

    // 2. 用户在本会话打开应用后点击紧急救窗（rescue_to_main = true：仅改本次 cache 为 PhysicalScreen，不改 prefs）
    state.window_mode.track_desired_app("com.apple.Safari");
    state.window_mode.cache.lock().unwrap().display_scheme =
        WindowDisplaySchemeMode::PhysicalScreen;

    // 3. 同设备自动重连：保留本次救窗后的 PhysicalScreen，避免重连把救回的窗口再次拉进虚拟屏
    on_session_attached(
        &state,
        &handle,
        false,
        11,
        "dev-a",
        "Mac mini",
        false,
        true,
        "preset-1".to_string(),
        WindowDisplaySchemeMode::VirtualDisplay,
    );
    assert_eq!(
        state.window_mode.cache.lock().unwrap().display_scheme,
        WindowDisplaySchemeMode::PhysicalScreen
    );

    // 4. 切换至新设备（清空旧运行时后）：重新读取持久化的 VirtualDisplay 偏好
    let _ = reset_window_mode_for_new_connect_state(&state);
    on_session_attached(
        &state,
        &handle,
        false,
        12,
        "dev-b",
        "Mac Studio",
        false,
        true,
        "preset-1".to_string(),
        WindowDisplaySchemeMode::VirtualDisplay,
    );
    assert_eq!(
        state.window_mode.cache.lock().unwrap().display_scheme,
        WindowDisplaySchemeMode::VirtualDisplay
    );
}

#[test]
fn fullscreen_virtual_display_error_does_not_clobber_persisted_window_display_scheme() {
    use super::events::{apply_virtual_display_error_state, on_session_attached};
    use crate::state::ActiveSession;
    use rc_ui::app_prefs;
    use rc_ui::session_bridge::{SessionHandle, UiSessionConfig};
    use std::net::SocketAddr;
    use std::sync::Arc;

    let state = AppState::new_for_test();
    let dir = std::env::temp_dir().join(format!(
        "rc-ui-fs-vd-err-guard-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let prefs_path = dir.join("prefs.json");
    let seed_prefs = rc_ui::app_prefs::AppPrefs {
        window_display_scheme: "virtual_display".to_string(),
        ..Default::default()
    };
    app_prefs::save_to_path(&prefs_path, &seed_prefs).expect("seed virtual_display");
    *state.prefs.lock().unwrap() = seed_prefs;
    let seq_before = state
        .window_mode
        .record_display_scheme_pref_intent(WindowDisplaySchemeMode::VirtualDisplay);

    // 模拟全屏桌面会话（tools_only = false），on_session_attached 注入持久化偏好 VirtualDisplay，
    // 但全程未通过窗口模式发起过 VirtualDisplay 请求。
    let handle = Arc::new(SessionHandle::spawn(UiSessionConfig {
        connect_addr: SocketAddr::from(([127, 0, 0, 1], 1)),
        tools_only: false,
        ..Default::default()
    }));
    on_session_attached(
        &state,
        &handle,
        false,
        55,
        "dev-fs",
        "Mac mini",
        false,
        true,
        "preset-1".to_string(),
        WindowDisplaySchemeMode::VirtualDisplay,
    );
    let mut active = ActiveSession::new(55, handle, false);
    active.set_meta(ActiveSessionMeta {
        device_key: "dev-fs".to_string(),
        tools_only: false,
        ..Default::default()
    });
    *state.session.lock().unwrap() = Some(active);

    // 全屏会话收到 CreateVirtualDisplay 失败错误时，必须返回 None，绝不回滚窗口模式偏好或发误报 toast。
    assert!(
        apply_virtual_display_error_state(&state, 55).is_none(),
        "fullscreen VirtualDisplayError must not trigger window-mode fallback"
    );
    assert_eq!(
        state.window_mode.cache.lock().unwrap().display_scheme,
        WindowDisplaySchemeMode::VirtualDisplay
    );
    assert_eq!(
        state.window_mode.latest_display_scheme_pref_intent(),
        (seq_before, WindowDisplaySchemeMode::VirtualDisplay)
    );
    assert_eq!(
        app_prefs::load_from_path(&prefs_path).window_display_scheme,
        "virtual_display"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
