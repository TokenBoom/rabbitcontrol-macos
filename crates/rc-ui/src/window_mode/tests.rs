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
use crate::state::tests::{insert_active_session_for_test, insert_empty_session_entry_for_test};
use crate::state::{ActiveSessionMeta, AppState, SessionTargetIdentity};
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

    rt.track_desired_app_for_session(1, "com.apple.TextEdit");
    rt.track_desired_app_for_session(1, "com.apple.TextEdit");
    rt.track_desired_app_for_session(1, "com.tencent.xinWeChat");
    let snap = rt.snapshot_for_session(&coord, 1);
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
        let mut caches = rt.caches.lock().unwrap();
        caches.entry_mut(1).capabilities_received = true;
    }
    let snap_with_caps = rt.snapshot_for_session(&coord, 1);
    assert!(snap_with_caps.capabilities_received);
    let json = serde_json::to_value(&snap_with_caps).expect("serialize snapshot");
    assert_eq!(
        json.get("capabilitiesReceived"),
        Some(&serde_json::json!(true))
    );

    rt.prepare_for_new_session_replay(1);
    let after_replay = rt.snapshot_for_session(&coord, 1);
    assert_eq!(after_replay.desired_apps.len(), 2);
    assert!(!after_replay.capabilities_received);

    rt.untrack_desired_app_for_session(1, "com.apple.TextEdit");
    assert_eq!(
        rt.snapshot_for_session(&coord, 1).desired_apps,
        vec!["com.tencent.xinWeChat".to_string()]
    );

    {
        let mut caches = rt.caches.lock().unwrap();
        caches.entry_mut(1).capabilities_received = true;
    }
    rt.clear_session_runtime(1);
    let cleared = rt.snapshot_for_session(&coord, 1);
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
    assert!(!rt.has_desired_apps_for_session(1));

    assert_eq!(rt.set_picker_open(true, Some(1)), None);
    assert!(rt.is_picker_open());
    assert!(rt.is_picker_open_for_session(1));
    assert!(!rt.is_picker_open_for_session(2));
    assert_eq!(rt.set_picker_open(false, Some(1)), Some(1));
    assert!(!rt.is_picker_open());

    // 启动中应用（此前 topology 尚无窗口）收到空拓扑时不应被误清。
    rt.track_desired_app_for_session(1, "com.apple.Notes");
    rt.track_desired_app_for_session(1, "com.apple.TextEdit");
    assert!(rt.has_desired_apps_for_session(1));
    {
        let mut caches = rt.caches.lock().unwrap();
        let cache = caches.entry_mut(1);
        reconcile_topology_and_desired_apps(cache, &[]);
        assert_eq!(
            cache.desired_open_apps,
            vec![
                "com.apple.Notes".to_string(),
                "com.apple.TextEdit".to_string()
            ]
        );

        // 两个应用先后出现窗口。
        reconcile_topology_and_desired_apps(
            cache,
            &[
                make_topology_item(1, "com.apple.Notes", WindowTopologyState::Normal),
                make_topology_item(2, "com.apple.TextEdit", WindowTopologyState::Normal),
            ],
        );
        assert_eq!(cache.desired_open_apps.len(), 2);

        // 用户关闭 Notes 的最后一个窗口（× / Cmd+W）-> 仅清除 Notes，保留 TextEdit。
        reconcile_topology_and_desired_apps(
            cache,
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
        reconcile_topology_and_desired_apps(cache, &[]);
        assert!(cache.desired_open_apps.is_empty());
    }
    assert!(!rt.has_desired_apps_for_session(1));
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

    // 1. 模拟设备 A（sid=1）已打开单应用 Dock 代理，随后用户在设备 B（sid=2）打开应用选择器触发无头建连。
    state
        .window_mode
        .track_desired_app_for_session(1, "com.apple.Notes");
    state
        .dock_proxies
        .handle_topology_update_for_session(
            1,
            1,
            &[make_topology_item(
                101,
                "com.apple.Notes",
                WindowTopologyState::Normal,
            )],
        )
        .expect("spawn simulated proxy for device A");
    assert!(state.dock_proxies.has_active_proxies_for_session(1));

    // 2. 前端在调用 open_session(headless=true) 之前先同步 picker_open = true；
    //    设备 A（sid=1）与设备 B（sid=2）在独立槽位并发互不干扰。
    state.window_mode.set_picker_open(true, Some(2));
    let meta_b = ActiveSessionMeta {
        target: "device-b".to_string(),
        device_key: "device-b".to_string(),
        device_name: "Device B".to_string(),
        tools_only: true,
        ..Default::default()
    };
    let entry_b =
        insert_empty_session_entry_for_test(&state, 2, SessionTargetIdentity::from_meta(&meta_b));
    let my_epoch = entry_b.open_epoch.fetch_add(1, Ordering::AcqRel) + 1;
    entry_b.connecting_epoch.store(my_epoch, Ordering::Release);
    entry_b.save_last_params(false, meta_b);

    // 3. 清理设备 A（sid=1）的单应用运行时：
    //    (a) 保留 picker_open == true，同时清理设备 A 的 desired_open_apps 与代理；
    //    (b) 绝不影响设备 B（sid=2）的 open_epoch 与 connecting_epoch！
    let (had_proxies, snap) = reset_window_mode_for_new_connect_state(&state, 1);
    assert!(had_proxies, "device A proxy must be torn down");
    assert!(
        state.window_mode.is_picker_open_for_session(2),
        "open_session replacement on sid=1 must preserve picker_open for sid=2"
    );
    assert!(snap.desired_apps.is_empty());
    assert!(snap.active_apps.is_empty());
    assert!(!state.dock_proxies.has_active_proxies_for_session(1));
    assert_eq!(
        entry_b.open_epoch.load(Ordering::Acquire),
        my_epoch,
        "tearing down device A proxy must NOT bump device B open_epoch"
    );
    assert_eq!(
        entry_b.connecting_epoch.load(Ordering::Acquire),
        my_epoch,
        "connecting_epoch must stay armed for in-flight device B connect"
    );
    assert!(entry_b.is_connecting_current_epoch());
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
        .send_input_fast(
            1,
            &UiInputEvent::MouseMove {
                x: 10.0,
                y: 10.0,
                stage_w: 800.0,
                stage_h: 600.0,
            }
        )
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
        let mut caches = state.window_mode.caches.lock().unwrap();
        let cache = caches.entry_mut(42);
        cache.session_id = Some(42);
        cache.device_key = Some("dev-mac-a".to_string());
        cache
            .icons_base64
            .insert("com.apple.Notes".to_string(), "iVBORw0KGgo=".to_string());
    }

    let full = state
        .window_mode
        .snapshot_for_session(&state.dock_proxies, 42);
    assert_eq!(full.session_id, Some(42));
    assert_eq!(full.device_key.as_deref(), Some("dev-mac-a"));
    assert_eq!(full.icons.len(), 1);

    let inc = state
        .window_mode
        .snapshot_incremental_for_session(&state.dock_proxies, 42);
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
    let expected_gen = active.handle_gen;
    active.meta.device_key = "dev-mac-a".to_string();
    let entry = insert_active_session_for_test(&state, active);
    assert_eq!(
        active_session_device_key_if_sid(&state, 42),
        Some((expected_gen, Some("dev-mac-a".to_string())))
    );
    assert_eq!(active_session_device_key_if_sid(&state, 41), None);

    // LIFE-P0-3：on_session_ended_terminal 在途新设备连接期保留 picker_open，非连接期仅关闭匹配 sid 的选择器。
    state
        .dock_proxies
        .set_remote_device_name_for_session(42, Some("Mac Mini".to_string()));
    state.window_mode.set_picker_open(true, Some(42));
    let ep = entry.open_epoch.fetch_add(1, Ordering::AcqRel) + 1;
    entry.connecting_epoch.store(ep, Ordering::Release);
    let (_had, ended_snap) = on_session_ended_terminal_state(&state, 42);
    assert!(
        state.window_mode.is_picker_open_for_session(42),
        "Device A end must not clear picker_open while connecting"
    );
    assert_eq!(ended_snap.session_id, Some(42));
    assert_eq!(ended_snap.device_key, None);
    assert_eq!(state.dock_proxies.remote_device_name_for_session(42), None);

    entry.clear_connecting_epoch(ep);
    let _ = on_session_ended_terminal_state(&state, 42);
    assert!(!state.window_mode.is_picker_open());
}
