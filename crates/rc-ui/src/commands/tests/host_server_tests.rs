//! `host_server_tests` 单元测试。

use std::sync::Arc;

use rc_ui::app_prefs::{self, AppPrefs, StreamPrefsPatch};
use rc_ui::host_bridge::{self, HostUpdate};
use rc_ui::server_config::{self, ServerConfig, ServerConnectionState};
use rc_ui::ui_error::codes;

use crate::state::{AppGateState, AppState, HostRuntime};

use super::{persist_allow_remote_assist_to_path, start_host_service_on};
use crate::commands::host::{
    disconnect_active_controllers_inner, disconnect_host_client_inner,
    force_disconnect_remote_device_inner, get_active_controllers_inner, open_permission_settings,
    persist_custom_host_password_to_path, respond_approval_inner, set_host_password_inner,
    stop_host_service, stop_host_service_with_cancelled,
};
use crate::commands::server_prefs::{
    collect_local_lan_addrs, filter_usable_display_lan_addr, get_server_config_inner,
    refresh_device_id_to_path, save_server_config_to_path, save_stream_prefs_to_path,
    shutdown_signal_client, start_signal_client_if_enabled, stop_signal_client_for_logout,
    SaveServerConfigRequest, TEST_HOST_SIGNAL_SYNC_LOG,
};
use crate::commands::session_routing::{build_signal_client_options, local_device_id_snapshot};

#[test]
fn host_service_lifecycle_and_password_updates_use_ephemeral_port() {
    let state = AppState::new_for_test();
    assert!(!state.host.lock().unwrap().snapshot().enabled);
    assert!(disconnect_host_client_inner(&state).is_err());
    assert!(respond_approval_inner(&state, 1, true).is_err());

    let started = start_host_service_on(&state, "127.0.0.1:0".parse().unwrap(), false).unwrap();
    assert!(started.enabled);
    assert!(started.listen_addr.is_some());
    assert!(started.display_addr.is_some());
    assert!(!started.custom_password);
    assert_eq!(started.password.len(), host_bridge::TEMP_CODE_LEN);

    // 设置自定义密码
    let custom = set_host_password_inner(&state, Some("Secret#2026".to_string()), false).unwrap();
    assert!(custom.custom_password);
    assert_eq!(custom.password, "Secret#2026");

    // 清空密码（无密码模式）
    let cleared = set_host_password_inner(&state, Some(String::new()), false).unwrap();
    assert!(cleared.custom_password);
    assert!(cleared.password.is_empty());

    // 重新生成临时验证码
    let regen = set_host_password_inner(&state, None, true).unwrap();
    assert!(!regen.custom_password);
    assert_eq!(regen.password.len(), host_bridge::TEMP_CODE_LEN);

    // 运行期间 disconnect_host_client 返回 Ok；无待审批时 respond_approval 返回 Err。
    assert!(disconnect_host_client_inner(&state).is_ok());
    assert!(respond_approval_inner(&state, 42, true).is_err());

    // 停止服务并回收线程
    let stopped = stop_host_service(&state, true);
    assert!(!stopped.enabled);
    assert!(stopped.listen_addr.is_none());
    assert!(stopped.display_addr.is_none());
    assert!(disconnect_host_client_inner(&state).is_err());
}

/// 回归测试（U-M5）：关闭被控端服务时若有在途审批请求，`stop_host_service_with_cancelled`
/// 必须取出并返回该审批代次供 `set_host_enabled(false)` 发射 `ApprovalCancelled`，且清空快照中的 `pending_approval`。
#[test]
fn stop_host_service_captures_pending_approval_generation_for_cancellation() {
    let state = AppState::new_for_test();
    let _ = start_host_service_on(&state, "127.0.0.1:0".parse().unwrap(), false).unwrap();

    {
        let mut host = state.host.lock().unwrap();
        host.pending_approval = Some(rc_ui::host_bridge::HostApprovalPrompt {
            generation: 17,
            session_id: 42,
            remote_addr: "192.168.1.99:55555".to_string(),
            requested_res: "1920x1080".to_string(),
            requested_fps: 60,
            password_verified: true,
        });
    }

    let (stopped, cancelled_gen) = stop_host_service_with_cancelled(&state, true);
    assert!(!stopped.enabled);
    assert!(stopped.pending_approval.is_none());
    assert_eq!(cancelled_gen, Some(17));

    // 再次停止（无在途审批）应返回 None。
    let (_, second_cancelled) = stop_host_service_with_cancelled(&state, true);
    assert_eq!(second_cancelled, None);
}

#[test]
fn save_server_config_validates_preserves_device_key_and_persists() {
    let state = AppState::new_for_test();
    let original_key = state.server.lock().unwrap().config.device_key.clone();
    let dir =
        std::env::temp_dir().join(format!("rc-ui-cmd-server-cfg-test-{}", std::process::id()));
    let path = dir.join("server.json");

    // 启用但地址非法：必须拒绝，不落盘。
    let bad = save_server_config_to_path(
        &state,
        SaveServerConfigRequest {
            enabled: true,
            server_host: "   ".to_string(),
            signal_port: 21116,
            relay_port: 21117,
        },
        &path,
    );
    assert!(bad.is_err());

    // 保存禁用态合法配置：保留 device_key 并写入磁盘，递增 config_epoch。
    let disabled = save_server_config_to_path(
        &state,
        SaveServerConfigRequest {
            enabled: false,
            server_host: "http://172.16.1.2:21116/".to_string(),
            signal_port: 21116,
            relay_port: 21117,
        },
        &path,
    )
    .expect("save disabled config");
    assert!(!disabled.enabled);
    assert_eq!(disabled.server_host, "172.16.1.2");
    assert_eq!(disabled.signal_port, 21116);
    assert_eq!(disabled.relay_port, 21117);
    assert_eq!(disabled.state, ServerConnectionState::Disabled);
    assert_eq!(state.server.lock().unwrap().config_epoch, 1);

    let loaded = server_config::load_from_path(&path);
    assert_eq!(loaded.device_key, original_key);
    assert_eq!(loaded.server_host, "172.16.1.2");

    // 读取快照与当前状态一致。
    assert_eq!(get_server_config_inner(&state), disabled);

    // H8：停机后调用 save_server_config 不得派生孤儿 SignalClientHandle。
    shutdown_signal_client(&state);
    let after_shutdown = save_server_config_to_path(
        &state,
        SaveServerConfigRequest {
            enabled: true,
            server_host: "172.16.1.2".to_string(),
            signal_port: 21116,
            relay_port: 21117,
        },
        &path,
    )
    .expect("save during shutdown succeeds without spawning client");
    assert_eq!(after_shutdown.state, ServerConnectionState::Disabled);
    assert!(state.server.lock().unwrap().signal_client.is_none());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn app_state_and_host_runtime_default_disabled_on_init() {
    let rt = HostRuntime::new();
    assert!(rt.handle.is_none());
    let rt_snap = rt.snapshot();
    assert!(!rt_snap.enabled);
    assert!(rt_snap.listen_addr.is_none());
    assert!(rt_snap.display_addr.is_none());
    assert!(rt_snap.connected_peer.is_none());
    assert!(rt_snap.pending_approval.is_none());
    assert!(!rt_snap.custom_password);
    assert_eq!(rt_snap.password.len(), host_bridge::TEMP_CODE_LEN);

    let state = AppState::new_for_test();
    let snap = state.host.lock().unwrap().snapshot();
    assert!(!snap.enabled, "应用初始化时默认不得启用被控端监听");
    assert!(snap.listen_addr.is_none());
    assert!(snap.display_addr.is_none());
}

#[test]
fn open_permission_settings_command_rejects_invalid_kind() {
    let err = open_permission_settings("unknown_perm".to_string()).unwrap_err();
    assert!(err.message.contains("unknown_perm"));
    assert_eq!(err.ui_error.code, codes::VALIDATION_INVALID_INPUT);
}

#[test]
fn persist_allow_remote_assist_and_stream_prefs_roundtrip_in_temp_dir() {
    let dir = std::env::temp_dir().join(format!(
        "rc-ui-prefs-cmd-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let prefs_path = dir.join("prefs.json");

    let state = AppState::new_for_test();
    persist_allow_remote_assist_to_path(&state, true, &prefs_path)
        .expect("持久化 allow_remote_assist=true 应成功");
    let loaded = app_prefs::load_from_path(&prefs_path);
    assert!(loaded.allow_remote_assist);

    let updated = save_stream_prefs_to_path(
        &state,
        StreamPrefsPatch {
            bitrate_preset: Some("30m".to_string()),
            bitrate_bps: Some(30_000_000),
            fps: Some(120),
            resolution_width: Some(1280),
            resolution_height: Some(800),
            clear_resolution: None,
            show_hud: Some(false),
            lock_on_exit: Some(true),
            still_refinement_enabled: Some(false),
            codec_selection_pref: Some("office_clear".to_string()),
            connection_mode: Some("p2p_only".to_string()),
        },
        &prefs_path,
    )
    .expect("增量保存流偏好应成功");
    assert_eq!(updated.bitrate_preset, "30m");
    assert_eq!(updated.bitrate_bps, 30_000_000);
    assert_eq!(updated.fps, 120);
    assert_eq!(updated.resolution_width, Some(1280));
    assert_eq!(updated.resolution_height, Some(800));
    assert!(!updated.show_hud);
    assert!(updated.lock_on_exit);
    assert!(!updated.still_refinement_enabled);
    assert_eq!(
        updated.codec_selection_pref,
        app_prefs::CodecSelectionPref::OfficeClear
    );
    assert_eq!(updated.connection_mode, app_prefs::ConnectionMode::P2pOnly);

    let reloaded = app_prefs::load_from_path(&prefs_path);
    assert_eq!(reloaded, updated);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn refresh_device_id_to_path_rotates_device_key_and_clears_cached_id() {
    let dir = std::env::temp_dir().join(format!(
        "rc-ui-refresh-id-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let cfg_path = dir.join("server.json");

    let state = AppState::new_for_test();
    let old_key = {
        let mut rt = state.server.lock().unwrap();
        rt.config.enabled = false;
        rt.config.cached_device_id = Some("604928235".to_string());
        rt.config.device_key.clone()
    };

    let snap = refresh_device_id_to_path(&state, &cfg_path)
        .expect("refresh_device_id_to_path 应成功持久化");
    assert!(snap.device_id.is_none());

    let persisted = server_config::load_from_path(&cfg_path);
    assert_ne!(persisted.device_key, old_key);
    assert!(persisted.cached_device_id.is_none());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn persist_custom_host_password_roundtrips_and_clears_in_temp_dir() {
    let dir = std::env::temp_dir().join(format!(
        "rc-ui-custom-pw-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let prefs_path = dir.join("prefs.json");

    let state = AppState::new_for_test();
    persist_custom_host_password_to_path(&state, Some("ABC12345".to_string()), &prefs_path)
        .expect("持久化自定义密码应成功");
    let loaded = app_prefs::load_from_path(&prefs_path);
    assert_eq!(loaded.custom_host_password.as_deref(), Some("ABC12345"));

    // 弱口令/非法字符在持久化入口也必须被拦截，且不得覆盖磁盘已有合法配置
    let err = persist_custom_host_password_to_path(&state, Some("1234".to_string()), &prefs_path)
        .unwrap_err();
    assert!(err.contains("至少为 8"));
    let still_valid = app_prefs::load_from_path(&prefs_path);
    assert_eq!(
        still_valid.custom_host_password.as_deref(),
        Some("ABC12345")
    );

    persist_custom_host_password_to_path(&state, Some(String::new()), &prefs_path)
        .expect("持久化无密码自定义模式应成功");
    let loaded_empty = app_prefs::load_from_path(&prefs_path);
    assert_eq!(loaded_empty.custom_host_password.as_deref(), Some(""));

    persist_custom_host_password_to_path(&state, None, &prefs_path)
        .expect("清空自定义密码回退临时码应成功");
    let cleared = app_prefs::load_from_path(&prefs_path);
    assert_eq!(cleared.custom_host_password, None);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn set_host_password_inner_and_security_patch_enforce_strength_policy() {
    let state = AppState::new_for_test();
    let initial = state.host.lock().unwrap().snapshot();

    for weak in [
        "1",
        "1234567",
        "   ",
        "abcd 1234",
        "abcd\n1234",
        "中文密码1234",
        &"A".repeat(65),
    ] {
        let err = set_host_password_inner(&state, Some(weak.to_string()), false).unwrap_err();
        assert!(!err.is_empty());
        assert!(!err.contains(weak), "error must not leak password: {err}");
        let unchanged = state.host.lock().unwrap().snapshot();
        assert_eq!(unchanged.password, initial.password);
        assert_eq!(unchanged.custom_password, initial.custom_password);
    }

    // regenerate=true 即使携带历史弱参数也应直接轮换为 8 位随机临时码
    let rotated = set_host_password_inner(&state, Some("1".to_string()), true)
        .expect("regenerate should bypass custom password validation");
    assert!(!rotated.custom_password);
    assert_eq!(rotated.password.chars().count(), 8);

    // UiSecurityPrefsPatch 写路径校验
    let mut prefs = rc_ui::app_prefs::AppPrefs::default();
    let weak_patch = super::super::devices_security::UiSecurityPrefsPatch {
        custom_host_password: Some("short77".to_string()),
        ..Default::default()
    };
    assert!(weak_patch.apply_to(&mut prefs).is_err());
    assert_eq!(prefs.custom_host_password, None);

    let valid_patch = super::super::devices_security::UiSecurityPrefsPatch {
        custom_host_password: Some("Strong#8".to_string()),
        ..Default::default()
    };
    valid_patch.apply_to(&mut prefs).unwrap();
    assert_eq!(prefs.custom_host_password.as_deref(), Some("Strong#8"));

    let empty_patch = super::super::devices_security::UiSecurityPrefsPatch {
        custom_host_password: Some(String::new()),
        ..Default::default()
    };
    empty_patch.apply_to(&mut prefs).unwrap();
    assert_eq!(prefs.custom_host_password.as_deref(), Some(""));

    let clear_patch = super::super::devices_security::UiSecurityPrefsPatch {
        custom_host_password: Some("1".to_string()),
        clear_custom_host_password: Some(true),
        ..Default::default()
    };
    clear_patch.apply_to(&mut prefs).unwrap();
    assert_eq!(prefs.custom_host_password, None);
}

#[test]
fn collect_local_lan_addrs_filters_loopback_and_unusable_display_addrs() {
    assert_eq!(filter_usable_display_lan_addr(""), None);
    assert_eq!(filter_usable_display_lan_addr("not-an-addr"), None);
    assert_eq!(filter_usable_display_lan_addr("127.0.0.1:9901"), None);
    assert_eq!(filter_usable_display_lan_addr("[::1]:9901"), None);
    assert_eq!(
        filter_usable_display_lan_addr("[::ffff:127.0.0.1]:9901"),
        None
    );
    assert_eq!(filter_usable_display_lan_addr("0.0.0.0:9901"), None);
    assert_eq!(filter_usable_display_lan_addr("[::]:9901"), None);
    assert_eq!(filter_usable_display_lan_addr("224.0.0.1:9901"), None);
    assert_eq!(filter_usable_display_lan_addr("[ff02::1]:9901"), None);
    assert_eq!(filter_usable_display_lan_addr("169.254.1.2:9901"), None);
    assert_eq!(filter_usable_display_lan_addr("[fe80::1]:9901"), None);
    assert_eq!(
        filter_usable_display_lan_addr("192.168.1.50:9901").as_deref(),
        Some("192.168.1.50:9901")
    );
    assert_eq!(
        filter_usable_display_lan_addr("[::ffff:192.168.1.50]:9901").as_deref(),
        Some("192.168.1.50:9901")
    );
    assert_eq!(
        filter_usable_display_lan_addr("[fd00::10]:9901").as_deref(),
        Some("[fd00::10]:9901")
    );

    let state = AppState::new_for_test();
    assert!(build_signal_client_options(&state).dynamic_lan_discovery);

    {
        let mut host = state.host.lock().unwrap_or_else(|e| e.into_inner());
        host.display_addr = Some("192.168.1.50:9901".to_string());
    }
    let collected = collect_local_lan_addrs(&state);
    assert_eq!(
        collected.first().map(String::as_str),
        Some("192.168.1.50:9901")
    );
    assert!(
        collected
            .iter()
            .all(|a| filter_usable_display_lan_addr(a).is_some()),
        "all collected static lan_addrs must pass usability filter: {collected:?}"
    );
    assert_eq!(
        HostRuntime::format_display_addr("[::ffff:192.168.1.42]:9901".parse().unwrap()),
        "192.168.1.42:9901"
    );
    assert_eq!(
        HostRuntime::format_display_addr("[2001:db8::9]:9901".parse().unwrap()),
        "[2001:db8::9]:9901"
    );

    for rejected in ["127.0.0.1:9901", "[::1]:9901"] {
        {
            let mut host = state.host.lock().unwrap_or_else(|e| e.into_inner());
            host.display_addr = Some(rejected.to_string());
        }
        let addrs = collect_local_lan_addrs(&state);
        assert!(
            !addrs.iter().any(|a| a == rejected),
            "must not keep rejected display_addr {rejected}, got {addrs:?}"
        );
        assert!(
            addrs
                .iter()
                .all(|a| filter_usable_display_lan_addr(a).is_some()),
            "all fallback addresses must be usable LAN addresses: {addrs:?}"
        );
    }
}

#[test]
fn local_device_id_snapshot_falls_back_to_cached_device_id() {
    let state = AppState::new_for_test();
    assert_eq!(local_device_id_snapshot(&state), None);

    {
        let mut rt = state.server.lock().unwrap_or_else(|e| e.into_inner());
        rt.config.cached_device_id = Some("604928235".to_string());
    }
    assert_eq!(
        local_device_id_snapshot(&state).as_deref(),
        Some("604928235")
    );
}

#[test]
fn standalone_signal_client_lifecycle_syncs_running_host_handle() {
    let base = std::env::temp_dir().join(format!(
        "rc-ui-standalone-signal-sync-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let certs_dir = base.join("certs");
    let auth_path = base.join("auth.json");
    let server_path = base.join("server.json");
    std::fs::create_dir_all(&certs_dir).expect("create temp dirs");

    let (ca_pem, _, _) = super::test_loopback_tls();
    let configured = ServerConfig {
        enabled: true,
        server_host: "127.0.0.1".to_string(),
        signal_port: 1,
        relay_port: 21117,
        use_https: true,
        ca_cert_pem: Some(ca_pem),
        ..ServerConfig::default()
    };
    let future_exp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        + 3600;
    rc_ui::auth_client::save_auth_session(
        &auth_path,
        &rc_ui::auth_client::StoredAuthSession {
            user_id: "00000000-0000-0000-0000-000000000002".to_string(),
            email: "standalone@example.com".to_string(),
            display_name: "Standalone".to_string(),
            role: "user".to_string(),
            must_change_password: false,
            access_token: "tok-standalone".to_string(),
            refresh_token: "ref-standalone".to_string(),
            access_expires_at_unix_sec: future_exp,
            server_host: "127.0.0.1".to_string(),
            api_port: 21118,
        },
    )
    .expect("save auth session");

    let state = AppState::with_initial_configs_and_paths(
        configured,
        AppPrefs::default(),
        auth_path,
        certs_dir,
        None,
    );
    let _ = state.auth.restore_on_startup();
    assert_eq!(state.gate_state(), AppGateState::Authenticated);

    TEST_HOST_SIGNAL_SYNC_LOG.with(|slot| {
        *slot.borrow_mut() = Some(Vec::new());
    });

    // 1) 先启动 HostHandle（此时 signal_client 为 None），再后启动信令并同步进 HostHandle。
    let host_snap = start_host_service_on(&state, "127.0.0.1:0".parse().unwrap(), false).unwrap();
    assert!(host_snap.enabled);
    assert!(state.server.lock().unwrap().signal_client.is_none());

    let started_snap = start_signal_client_if_enabled(&state);
    assert!(started_snap.enabled);
    let ptr1 = Arc::as_ptr(
        state
            .server
            .lock()
            .unwrap()
            .signal_client
            .as_ref()
            .expect("signal_client spawned"),
    ) as usize;

    // 2) 再次调用 start_host_service_on 命中已有 HostHandle 刷新分支，不应死锁且同步同一句柄。
    let refreshed_snap =
        start_host_service_on(&state, "127.0.0.1:0".parse().unwrap(), false).unwrap();
    assert!(refreshed_snap.enabled);

    // 3) 登出清空 signal_client 并同步 None 至 HostHandle。
    let logout_snap = stop_signal_client_for_logout(&state);
    assert_eq!(logout_snap.state, ServerConnectionState::Disabled);
    assert!(state.server.lock().unwrap().signal_client.is_none());

    // 4) 重新拉起后调用 save_server_config_to_path 禁用与 shutdown_signal_client，均正常同步 None。
    let _ = start_signal_client_if_enabled(&state);
    let ptr2 = Arc::as_ptr(
        state
            .server
            .lock()
            .unwrap()
            .signal_client
            .as_ref()
            .expect("signal_client respawned"),
    ) as usize;
    let disabled_snap = save_server_config_to_path(
        &state,
        SaveServerConfigRequest {
            enabled: false,
            server_host: "127.0.0.1".to_string(),
            signal_port: 1,
            relay_port: 21117,
        },
        &server_path,
    )
    .expect("disable server config");
    assert!(!disabled_snap.enabled);
    assert_eq!(disabled_snap.state, ServerConnectionState::Disabled);
    assert!(state.server.lock().unwrap().signal_client.is_none());

    shutdown_signal_client(&state);
    assert!(state.server.lock().unwrap().shutting_down);
    assert!(state.server.lock().unwrap().signal_client.is_none());

    let recorded = TEST_HOST_SIGNAL_SYNC_LOG
        .with(|slot| slot.borrow_mut().take())
        .expect("sync log present");
    assert_eq!(
        recorded,
        vec![Some(ptr1), Some(ptr1), None, Some(ptr2), None, None]
    );

    let stopped = stop_host_service(&state, true);
    assert!(!stopped.enabled);
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn get_and_disconnect_active_controllers_standalone_reads_host_runtime() {
    let state = AppState::with_initial_configs(
        crate::server_config::ServerConfig::default(),
        crate::app_prefs::AppPrefs::default(),
    );
    assert!(get_active_controllers_inner(&state).unwrap().is_empty());

    let sample = rc_client_core::host_bridge::ActiveControllerSession {
        session_id: "s-1".to_string(),
        controller_device_id: "987654321".to_string(),
        controller_device_name: "Test Mac".to_string(),
        controller_os: "macos".to_string(),
        is_owner: true,
        mode: "remote_control".to_string(),
        connected_at_ms: 1_760_000_000_000,
    };
    {
        let mut host = state.host.lock().unwrap();
        assert!(!host.apply_update(&HostUpdate::ActiveControllersChanged {
            controllers: vec![sample.clone()],
        }));
    }
    assert_eq!(get_active_controllers_inner(&state).unwrap(), vec![sample]);
    assert!(disconnect_active_controllers_inner(&state, None).is_err());

    {
        let mut host = state.host.lock().unwrap();
        assert!(host.apply_update(&HostUpdate::Stopped));
    }
    assert!(get_active_controllers_inner(&state).unwrap().is_empty());
}

#[test]
fn stop_host_service_clears_active_controllers_even_without_stopped_event() {
    let state = AppState::new_for_test();
    let _ = start_host_service_on(&state, "127.0.0.1:0".parse().unwrap(), false).unwrap();

    let sample = rc_client_core::host_bridge::ActiveControllerSession {
        session_id: "sess-logout-1".to_string(),
        controller_device_id: "112233445".to_string(),
        controller_device_name: "Remote Mac".to_string(),
        controller_os: "macos".to_string(),
        is_owner: true,
        mode: "remote_control".to_string(),
        connected_at_ms: 1_760_000_000_123,
    };
    {
        let mut host = state.host.lock().unwrap();
        assert!(!host.apply_update(&HostUpdate::ActiveControllersChanged {
            controllers: vec![sample.clone()],
        }));
        assert_eq!(host.active_controllers, vec![sample]);
    }

    // 模拟登出/踢线/切服直接调用 stop_host_service_with_cancelled 回收 handle（后续 poller 不会再收到 Stopped）。
    let (stopped, _) = stop_host_service_with_cancelled(&state, true);
    assert!(!stopped.enabled);
    assert!(state.host.lock().unwrap().handle.is_none());
    assert!(state.host.lock().unwrap().active_controllers.is_empty());
    assert!(
        get_active_controllers_inner(&state).unwrap().is_empty(),
        "stop_host_service_with_cancelled must clear active_controllers so standalone callers do not read stale sessions"
    );
}

#[test]
fn force_disconnect_remote_device_validates_auth_and_device_id() {
    let state = AppState::new_for_test();

    let unauth = tauri::async_runtime::block_on(force_disconnect_remote_device_inner(
        &state,
        "604928235".to_string(),
        None,
        None,
    ));
    assert!(unauth.is_err());

    // 设为已认证未锁定，但传入空设备 ID 应触发参数校验错误。
    let (ca_pem, _, _) = super::test_loopback_tls();
    {
        let mut srv = state.server.lock().unwrap();
        srv.config = ServerConfig {
            enabled: true,
            server_host: "127.0.0.1".to_string(),
            signal_port: 21116,
            relay_port: 21117,
            api_port: 21118,
            use_https: true,
            ca_cert_pem: Some(ca_pem),
            ..ServerConfig::default()
        };
        state.auth.update_server_config(srv.config.clone());
    }
    state
        .auth
        .apply_external_session(rc_ui::auth_client::StoredAuthSession {
            user_id: "u1".to_string(),
            email: "u@example.com".to_string(),
            display_name: "U".to_string(),
            role: "user".to_string(),
            must_change_password: false,
            access_token: "tok".to_string(),
            refresh_token: "ref".to_string(),
            access_expires_at_unix_sec: u64::MAX / 2,
            server_host: "127.0.0.1".to_string(),
            api_port: 21118,
        });

    let empty_err = tauri::async_runtime::block_on(force_disconnect_remote_device_inner(
        &state,
        "   ".to_string(),
        None,
        None,
    ))
    .expect_err("empty device_id must fail validation");
    assert_eq!(empty_err.ui_error.code, codes::VALIDATION_INVALID_INPUT);
}

#[test]
fn save_and_apply_codec_pref_validates_and_persists_without_active_session() {
    let dir = std::env::temp_dir().join(format!(
        "rc-ui-codec-pref-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let prefs_path = dir.join("prefs.json");
    let state = AppState::new_for_test();

    // 合法模式：office_clear / ultra_low_latency / auto 均应成功落盘且无需活跃会话
    let out = super::super::session_modes::save_and_apply_codec_pref_to_path(
        &state,
        "office_clear",
        &prefs_path,
    )
    .expect("office_clear 应保存成功");
    assert_eq!(out, "office_clear");
    assert_eq!(
        app_prefs::load_from_path(&prefs_path).codec_selection_pref,
        app_prefs::CodecSelectionPref::OfficeClear
    );

    let out2 = super::super::session_modes::save_and_apply_codec_pref_to_path(
        &state,
        "ultra_low_latency",
        &prefs_path,
    )
    .expect("ultra_low_latency 应保存成功");
    assert_eq!(out2, "ultra_low_latency");
    assert_eq!(
        app_prefs::load_from_path(&prefs_path).codec_selection_pref,
        app_prefs::CodecSelectionPref::UltraLowLatency
    );

    // 非法模式（含 manual）必须拒绝且不破坏已落盘偏好
    assert!(
        super::super::session_modes::save_and_apply_codec_pref_to_path(
            &state,
            "manual",
            &prefs_path
        )
        .is_err()
    );
    assert!(
        super::super::session_modes::save_and_apply_codec_pref_to_path(
            &state,
            "unknown_mode",
            &prefs_path
        )
        .is_err()
    );
    assert_eq!(
        app_prefs::load_from_path(&prefs_path).codec_selection_pref,
        app_prefs::CodecSelectionPref::UltraLowLatency
    );

    let _ = std::fs::remove_dir_all(&dir);
}
