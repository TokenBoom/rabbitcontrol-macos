use super::commands::{
    parse_audio_mode, parse_display_scheme, validate_audio_control_for_watch_only,
};
use super::events::is_window_mode_update;
use super::sink::{is_window_ctrl_write_op, should_allow_window_ctrl};
use super::WindowModeRuntime;
use rc_ui::display_ctrl::{
    DisplayControlMsg, WindowAudioMode, WindowDisplaySchemeMode, WindowModeCapabilities,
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
