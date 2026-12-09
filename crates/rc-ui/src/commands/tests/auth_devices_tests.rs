//! `auth_devices_tests` 单元测试。

use std::net::SocketAddr;

use rc_ui::app_prefs::{self, AppPrefs, SecurityPrefsPatch};
use rc_ui::auth_client::MyDeviceInfo;
use rc_ui::server_config::{self, ServerConfig};

use crate::state::{AppGateState, AppState};

use super::{save_security_prefs_to_path, start_host_service_on};
use crate::commands::auth::{
    clear_controlled_panel_ui_with, probe_and_save_server_to_path, ProbeAndSaveServerRequest,
    HOST_CONTROLLERS_CHANGED_EVENT,
};
use crate::commands::devices_security::{
    map_my_device_entry, map_my_device_entry_with_hw, security_prefs_snapshot,
    sort_my_device_entries, MyDeviceEntry, UiSecurityPrefsPatch,
};
use crate::commands::host::stop_host_service_with_cancelled;
use crate::commands::session_routing::{
    apply_local_device_status_policy, build_signal_client_options,
};

#[test]
fn gate_state_transitions_and_require_authenticated_enforces_stages() {
    let dir = std::env::temp_dir().join(format!(
        "rc-ui-gate-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let auth_path = dir.join("auth.json");
    let certs_dir = dir.join("certs");

    // 1) Unconfigured
    let state = AppState::with_initial_configs_and_paths(
        ServerConfig::default(),
        AppPrefs::default(),
        auth_path.clone(),
        certs_dir.clone(),
        None,
    );
    assert_eq!(state.gate_state(), AppGateState::Unconfigured);
    assert!(state
        .require_authenticated()
        .unwrap_err()
        .contains("请先配置"));

    // 2) Configured -> Unauthenticated
    let (ca_pem, _, _) = super::test_loopback_tls();
    let configured = ServerConfig {
        enabled: true,
        server_host: "127.0.0.1".to_string(),
        signal_port: 21116,
        relay_port: 21117,
        api_port: 21118,
        use_https: true,
        ca_cert_pem: Some(ca_pem),
        ..ServerConfig::default()
    };
    {
        let mut rt = state.server.lock().unwrap();
        rt.config = configured.clone();
    }
    state.auth.update_server_config(configured.clone());
    assert_eq!(state.gate_state(), AppGateState::Unauthenticated);
    assert!(state
        .require_authenticated()
        .unwrap_err()
        .contains("请先登录"));

    // 3) PasswordChangeRequired
    let future_exp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 3600;
    let must_change_sess = rc_ui::auth_client::StoredAuthSession {
        user_id: "00000000-0000-0000-0000-000000000001".to_string(),
        email: "admin@example.com".to_string(),
        display_name: "Admin".to_string(),
        role: "admin".to_string(),
        must_change_password: true,
        access_token: "tok-1".to_string(),
        refresh_token: "ref-1".to_string(),
        access_expires_at_unix_sec: future_exp,
        server_host: "127.0.0.1".to_string(),
        api_port: 21118,
    };
    rc_ui::auth_client::save_auth_session(&auth_path, &must_change_sess).unwrap();
    let state2 = AppState::with_initial_configs_and_paths(
        configured.clone(),
        AppPrefs::default(),
        auth_path.clone(),
        certs_dir.clone(),
        None,
    );
    let _ = state2.auth.restore_on_startup();
    assert_eq!(state2.gate_state(), AppGateState::PasswordChangeRequired);
    assert!(state2
        .require_authenticated()
        .unwrap_err()
        .contains("修改密码"));

    // 4) Authenticated
    let ready_sess = rc_ui::auth_client::StoredAuthSession {
        must_change_password: false,
        ..must_change_sess
    };
    rc_ui::auth_client::save_auth_session(&auth_path, &ready_sess).unwrap();
    let state3 = AppState::with_initial_configs_and_paths(
        configured,
        AppPrefs::default(),
        auth_path,
        certs_dir,
        None,
    );
    let _ = state3.auth.restore_on_startup();
    assert_eq!(state3.gate_state(), AppGateState::Authenticated);
    assert!(state3.require_authenticated().is_ok());

    let snap = state3.gate_status_snapshot();
    assert_eq!(snap.gate, AppGateState::Authenticated);
    assert!(snap.server_configured);
    assert_eq!(
        snap.user.as_ref().map(|u| u.email.as_str()),
        Some("admin@example.com")
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn probe_and_save_server_to_path_probes_mock_https_and_advances_gate() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::time::Duration;

    let (ca_pem, ca_fp, tls_cfg) = super::test_loopback_tls();
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock https");
    let port = listener.local_addr().unwrap().port();
    let ca_pem_srv = ca_pem.clone();
    let ca_fp_srv = ca_fp.clone();
    let server_thread = std::thread::spawn(move || {
        for _ in 0..3 {
            let (tcp, _) = listener.accept().unwrap();
            let _ = tcp.set_read_timeout(Some(Duration::from_secs(5)));
            let _ = tcp.set_write_timeout(Some(Duration::from_secs(5)));
            let conn = rustls::ServerConnection::new(std::sync::Arc::clone(&tls_cfg)).unwrap();
            let mut stream = rustls::StreamOwned::new(conn, tcp);
            let mut buf = [0u8; 2048];
            let n = stream.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let (status, body) = if req.starts_with("GET /api/v1/pki/ca") {
                (
                    "200 OK",
                    serde_json::json!({
                        "ca_cert_pem": ca_pem_srv,
                        "ca_fingerprint_sha256": ca_fp_srv,
                        "auth_pubkey_hex": "00".repeat(32),
                    })
                    .to_string(),
                )
            } else if req.starts_with("GET /api/v1/health") {
                (
                    "200 OK",
                    serde_json::json!({
                        "status": "ok",
                        "version": "0.1.0",
                        "tls_enabled": true,
                        "allow_registration": false,
                        "ca_fingerprint_sha256": ca_fp_srv,
                    })
                    .to_string(),
                )
            } else {
                ("200 OK", r#"{"allow_registration":false}"#.to_string())
            };
            let resp = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
        }
    });

    let dir = std::env::temp_dir().join(format!(
        "rc-ui-probe-gate-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let cfg_path = dir.join("server.json");

    let state = AppState::new_for_test();
    assert_eq!(state.gate_state(), AppGateState::Unconfigured);

    let rejected = probe_and_save_server_to_path(
        &state,
        ProbeAndSaveServerRequest {
            server_host: "127.0.0.1".to_string(),
            api_port: Some(port),
            signal_port: Some(21116),
            relay_port: Some(21117),
            use_https: false,
            expected_ca_fingerprint_sha256: None,
            save: false,
        },
        &cfg_path,
    );
    assert!(
        rejected.is_err(),
        "use_https=false must fail closed before TCP dial"
    );

    let res = probe_and_save_server_to_path(
        &state,
        ProbeAndSaveServerRequest {
            server_host: "127.0.0.1".to_string(),
            api_port: Some(port),
            signal_port: Some(21116),
            relay_port: Some(21117),
            use_https: true,
            expected_ca_fingerprint_sha256: None,
            save: true,
        },
        &cfg_path,
    )
    .expect("probe_and_save_server_to_path must succeed");

    assert!(res.saved);
    assert!(res.use_https);
    assert!(!res.allow_registration);
    assert_eq!(res.gate_status.gate, AppGateState::Unauthenticated);
    assert_eq!(state.gate_state(), AppGateState::Unauthenticated);
    assert!(server_config::load_from_path(&cfg_path).is_configured());

    let _ = server_thread.join();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn save_security_prefs_and_my_device_entry_mapping_work() {
    let dir = std::env::temp_dir().join(format!(
        "rc-ui-sec-prefs-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let prefs_path = dir.join("prefs.json");

    let state = AppState::new_for_test();
    let initial = security_prefs_snapshot(&state);
    assert!(initial.default_encrypt_connection);
    assert!(!initial.show_lan_devices);

    let updated = save_security_prefs_to_path(
        &state,
        SecurityPrefsPatch {
            default_encrypt_connection: Some(false),
            allow_remote_assist: Some(true),
            ..Default::default()
        },
        &prefs_path,
    )
    .expect("save_security_prefs_to_path must succeed");
    assert!(
        updated.default_encrypt_connection,
        "default_encrypt_connection must stay forced true even when patch passes Some(false)"
    );
    assert!(updated.allow_remote_assist);
    let snap_json = serde_json::to_value(&updated).expect("serialize SecurityPrefsSnapshot");
    assert!(
        snap_json.get("allowOwnerSelfControl").is_none(),
        "SecurityPrefsSnapshot must not emit removed allowOwnerSelfControl field"
    );

    let legacy_path = dir.join("legacy-prefs.json");
    std::fs::write(
        &legacy_path,
        r#"{"defaultEncryptConnection":false,"allowOwnerSelfControl":false}"#,
    )
    .expect("write legacy prefs json");
    let legacy_loaded = app_prefs::load_from_path(&legacy_path);
    assert!(
        legacy_loaded.default_encrypt_connection,
        "legacy prefs.json with defaultEncryptConnection=false must upgrade to true"
    );

    let entry = map_my_device_entry(
        MyDeviceInfo {
            device_id: "604928235".to_string(),
            formatted_id: String::new(),
            hostname: "Studio-Mac".to_string(),
            os: "macos".to_string(),
            app_version: "0.1.10".to_string(),
            arch: "arm64".to_string(),
            alias: "办公室 Mac".to_string(),
            device_pubkey: String::new(),
            allow_remote_assist: true,
            allow_remote_control: true,
            disabled: false,
            online: true,
            in_session: false,
            wol_capable: false,
            bound_at: None,
            last_seen_at: None,
            ..MyDeviceInfo::default()
        },
        Some("604928235"),
    );
    assert_eq!(entry.formatted_id, "604 928 235");
    assert_eq!(entry.display_name, "办公室 Mac");
    assert!(entry.is_local);
    assert!(entry.allow_remote_control);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn my_device_entry_allow_remote_control_serialization_and_android_filtering() {
    let state = AppState::new_for_test();
    let sig_opts = build_signal_client_options(&state);
    assert_eq!(
        sig_opts.allow_remote_control,
        Some(true),
        "macOS 桌面端信令注册选项应显式声明 allow_remote_control = Some(true)"
    );

    let mac_entry = map_my_device_entry(
        MyDeviceInfo {
            device_id: "604928235".to_string(),
            formatted_id: "604 928 235".to_string(),
            hostname: "Studio-Mac".to_string(),
            os: "macos".to_string(),
            app_version: "0.1.11".to_string(),
            arch: "arm64".to_string(),
            alias: String::new(),
            device_pubkey: String::new(),
            allow_remote_assist: false,
            allow_remote_control: true,
            disabled: false,
            online: true,
            in_session: false,
            wol_capable: false,
            bound_at: None,
            last_seen_at: None,
            ..MyDeviceInfo::default()
        },
        Some("999000111"),
    );
    let mac_json = serde_json::to_value(&mac_entry).expect("serialize mac MyDeviceEntry");
    assert_eq!(
        mac_json.get("allowRemoteControl"),
        Some(&serde_json::Value::Bool(true))
    );

    // 老服务端省略 allow_remote_control 字段时，Android 设备应默认反序列化为 false。
    let legacy_android: MyDeviceInfo = serde_json::from_str(
        r#"{
            "device_id": "512345678",
            "formatted_id": "512 345 678",
            "hostname": "Pixel-9",
            "os": "android",
            "alias": "我的手机",
            "allow_remote_assist": false,
            "disabled": false,
            "online": true,
            "in_session": false
        }"#,
    )
    .expect("deserialize legacy android MyDeviceInfo");
    assert!(!legacy_android.allow_remote_control);
    let android_off_entry = map_my_device_entry(legacy_android, Some("999000111"));
    assert!(!android_off_entry.allow_remote_control);
    let android_off_json =
        serde_json::to_value(&android_off_entry).expect("serialize android MyDeviceEntry");
    assert_eq!(
        android_off_json.get("allowRemoteControl"),
        Some(&serde_json::Value::Bool(false))
    );

    let android_on_entry = map_my_device_entry(
        MyDeviceInfo {
            device_id: "512345679".to_string(),
            formatted_id: "512 345 679".to_string(),
            hostname: "OnePlus".to_string(),
            os: "android".to_string(),
            app_version: "0.1.11".to_string(),
            arch: "arm64".to_string(),
            alias: "开启远控的手机".to_string(),
            device_pubkey: String::new(),
            allow_remote_assist: false,
            allow_remote_control: true,
            disabled: false,
            online: true,
            in_session: false,
            wol_capable: false,
            bound_at: None,
            last_seen_at: None,
            ..MyDeviceInfo::default()
        },
        Some("999000111"),
    );
    let local_entry = map_my_device_entry(
        MyDeviceInfo {
            device_id: "999000111".to_string(),
            formatted_id: "999 000 111".to_string(),
            hostname: "Local-Mac".to_string(),
            os: "macos".to_string(),
            app_version: "0.1.11".to_string(),
            arch: "arm64".to_string(),
            alias: String::new(),
            device_pubkey: String::new(),
            allow_remote_assist: false,
            allow_remote_control: true,
            disabled: false,
            online: true,
            in_session: false,
            wol_capable: false,
            bound_at: None,
            last_seen_at: None,
            ..MyDeviceInfo::default()
        },
        Some("999000111"),
    );

    let entries = [mac_entry, android_off_entry, android_on_entry, local_entry];
    let controllable_ids: Vec<&str> = entries
        .iter()
        .filter(|d| !d.is_local && d.allow_remote_control)
        .map(|d| d.device_id.as_str())
        .collect();
    assert_eq!(controllable_ids, vec!["604928235", "512345679"]);
}

#[test]
fn apply_local_device_status_policy_hot_syncs_host_allow_owner_control() {
    let state = AppState::new_for_test();
    {
        let mut rt = state.server.lock().unwrap_or_else(|e| e.into_inner());
        rt.config.cached_device_id = Some("604928235".to_string());
    }
    let _ = start_host_service_on(&state, SocketAddr::from(([127, 0, 0, 1], 0)), false)
        .expect("spawn fake host");
    assert!(state.host.lock().unwrap().allow_owner_control);
    assert_eq!(
        build_signal_client_options(&state).allow_remote_control,
        Some(true)
    );

    let other_ev = rc_ui::signal_client::DeviceStatusEvent {
        device_id: "111222333".to_string(),
        online: true,
        hostname: "Other-Android".to_string(),
        alias: String::new(),
        os: "android".to_string(),
        app_version: String::new(),
        arch: String::new(),
        cpu_model: String::new(),
        mac_address: String::new(),
        total_memory_mb: 0,
        os_version: String::new(),
        gpu_model: String::new(),
        allow_remote_assist: false,
        allow_remote_control: false,
    };
    assert!(!apply_local_device_status_policy(&state, &other_ev));
    assert!(state.host.lock().unwrap().allow_owner_control);

    // 带空格的格式化设备码也应匹配本机并热同步为 false。
    let self_disable_ev = rc_ui::signal_client::DeviceStatusEvent {
        device_id: "604 928 235".to_string(),
        online: true,
        hostname: "Local-Mac".to_string(),
        alias: String::new(),
        os: "macos".to_string(),
        app_version: "0.1.11".to_string(),
        arch: "arm64".to_string(),
        cpu_model: String::new(),
        mac_address: String::new(),
        total_memory_mb: 0,
        os_version: String::new(),
        gpu_model: String::new(),
        allow_remote_assist: false,
        allow_remote_control: false,
    };
    assert!(apply_local_device_status_policy(&state, &self_disable_ev));
    assert!(!state.host.lock().unwrap().allow_owner_control);
    assert_eq!(
        build_signal_client_options(&state).allow_remote_control,
        Some(false)
    );

    // 停机后重建 HostHandle 时应保留远端同步下来的 allow_owner_control = false。
    let _ = stop_host_service_with_cancelled(&state, true);
    let _ = start_host_service_on(&state, SocketAddr::from(([127, 0, 0, 1], 0)), false)
        .expect("respawn fake host");
    assert!(!state.host.lock().unwrap().allow_owner_control);

    let self_enable_ev = rc_ui::signal_client::DeviceStatusEvent {
        device_id: "604928235".to_string(),
        allow_remote_control: true,
        ..self_disable_ev
    };
    assert!(apply_local_device_status_policy(&state, &self_enable_ev));
    assert!(state.host.lock().unwrap().allow_owner_control);
    assert_eq!(
        build_signal_client_options(&state).allow_remote_control,
        Some(true)
    );

    let _ = stop_host_service_with_cancelled(&state, true);
}

#[test]
fn sort_my_device_entries_places_online_above_offline() {
    let make = |id: &str, online: bool, is_local: bool| MyDeviceEntry {
        device_id: id.to_string(),
        formatted_id: id.to_string(),
        hostname: id.to_string(),
        os: "macos".to_string(),
        app_version: "0.1.11".to_string(),
        arch: "arm64".to_string(),
        cpu_model: String::new(),
        mac_address: String::new(),
        total_memory_mb: 0,
        os_version: String::new(),
        gpu_model: String::new(),
        alias: String::new(),
        display_name: id.to_string(),
        allow_remote_assist: false,
        allow_remote_control: true,
        disabled: false,
        online,
        in_session: false,
        active_controllers: Vec::new(),
        is_local,
        wol_capable: false,
        bound_at: None,
        last_seen_at: None,
    };

    let mut entries = vec![
        make("offline-recent", false, false),
        make("online-remote-1", true, false),
        make("offline-local", false, true),
        make("online-local", true, true),
        make("offline-older", false, false),
        make("online-remote-2", true, false),
    ];

    sort_my_device_entries(&mut entries);

    let ids: Vec<&str> = entries.iter().map(|d| d.device_id.as_str()).collect();
    assert_eq!(
        ids,
        vec![
            "online-local",
            "online-remote-1",
            "online-remote-2",
            "offline-local",
            "offline-recent",
            "offline-older",
        ]
    );
}

#[test]
fn my_device_entry_serializes_hardware_fields_and_falls_back_for_local_device() {
    let local_hw = rc_client_core::platform::DeviceHardwareInfo {
        cpu_model: "Apple M4 Pro".to_string(),
        mac_address: "aa:bb:cc:dd:ee:ff".to_string(),
        total_memory_mb: 24576,
        os_version: "27.2".to_string(),
        gpu_model: "Apple M4 Pro".to_string(),
    };

    // 1) 本机缺少服务端回填字段时由本地硬件信息兜底补齐，已有字段保留服务端值。
    let local_partial = MyDeviceInfo {
        device_id: "111222333".to_string(),
        hostname: "Local-Mac".to_string(),
        os: "macos".to_string(),
        cpu_model: String::new(),
        mac_address: "11:22:33:44:55:66".to_string(),
        total_memory_mb: 0,
        os_version: String::new(),
        gpu_model: String::new(),
        ..MyDeviceInfo::default()
    };
    let local_entry =
        map_my_device_entry_with_hw(local_partial, Some("111 222 333"), false, Some(&local_hw));
    assert!(local_entry.is_local);
    let local_json = serde_json::to_value(&local_entry).expect("serialize local entry");
    assert_eq!(local_json["cpuModel"], "Apple M4 Pro");
    assert_eq!(local_json["macAddress"], "11:22:33:44:55:66");
    assert_eq!(local_json["totalMemoryMb"], 24576);
    assert_eq!(local_json["osVersion"], "27.2");
    assert_eq!(local_json["gpuModel"], "Apple M4 Pro");

    // 2) 非本机设备即使缺少服务端硬件字段也绝不能错误回填本机硬件信息。
    let remote_empty = MyDeviceInfo {
        device_id: "444555666".to_string(),
        hostname: "Office-Win".to_string(),
        os: "windows".to_string(),
        ..MyDeviceInfo::default()
    };
    let remote_entry =
        map_my_device_entry_with_hw(remote_empty, Some("111222333"), false, Some(&local_hw));
    assert!(!remote_entry.is_local);
    let remote_json = serde_json::to_value(&remote_entry).expect("serialize remote entry");
    assert_eq!(remote_json["cpuModel"], "");
    assert_eq!(remote_json["macAddress"], "");
    assert_eq!(remote_json["totalMemoryMb"], 0);
    assert_eq!(remote_json["osVersion"], "");
    assert_eq!(remote_json["gpuModel"], "");

    // 3) 服务端历史库里存有 macOS 隐私打码占位假 MAC（02:00:00:00:00:00）时：
    //    本机自动清洗后回落真实硬件 MAC，远端清洗为空串（前端显示 —），合法单播 MAC 正常保留。
    let local_placeholder_mac = MyDeviceInfo {
        device_id: "111222333".to_string(),
        hostname: "Local-Mac".to_string(),
        os: "macos".to_string(),
        mac_address: "02:00:00:00:00:00".to_string(),
        ..MyDeviceInfo::default()
    };
    let local_cleaned = map_my_device_entry_with_hw(
        local_placeholder_mac,
        Some("111222333"),
        false,
        Some(&local_hw),
    );
    assert_eq!(local_cleaned.mac_address, "aa:bb:cc:dd:ee:ff");

    let remote_placeholder_mac = MyDeviceInfo {
        device_id: "444555666".to_string(),
        hostname: "Remote-Mac".to_string(),
        os: "macos".to_string(),
        mac_address: "02-00-00-00-00-00".to_string(),
        ..MyDeviceInfo::default()
    };
    let remote_cleaned = map_my_device_entry_with_hw(
        remote_placeholder_mac,
        Some("111222333"),
        false,
        Some(&local_hw),
    );
    assert_eq!(remote_cleaned.mac_address, "");

    let remote_valid_local_admin_mac = MyDeviceInfo {
        device_id: "777888999".to_string(),
        hostname: "Remote-Valid".to_string(),
        os: "macos".to_string(),
        mac_address: "02:11:22:33:44:55".to_string(),
        ..MyDeviceInfo::default()
    };
    let remote_kept = map_my_device_entry_with_hw(
        remote_valid_local_admin_mac,
        Some("111222333"),
        false,
        Some(&local_hw),
    );
    assert_eq!(remote_kept.mac_address, "02:11:22:33:44:55");
}

#[test]
fn allow_assist_file_transfer_prefs_persist_and_json_roundtrip() {
    let dir = std::env::temp_dir().join(format!(
        "rc-ui-assist-ft-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let prefs_path = dir.join("prefs.json");

    let state = AppState::new_for_test();
    let initial = security_prefs_snapshot(&state);
    assert!(
        initial.allow_assist_file_transfer,
        "默认应允许远程协助文件互传以兼容存量配置"
    );

    let updated = save_security_prefs_to_path(
        &state,
        UiSecurityPrefsPatch {
            allow_assist_file_transfer: Some(false),
            ..Default::default()
        },
        &prefs_path,
    )
    .expect("save allow_assist_file_transfer=false must succeed");
    assert!(!updated.allow_assist_file_transfer);
    let snap_json = serde_json::to_value(&updated).expect("serialize SecurityPrefsSnapshot");
    assert_eq!(snap_json["allowAssistFileTransfer"], false);

    let reloaded = app_prefs::load_from_path(&prefs_path);
    assert!(!reloaded.allow_assist_file_transfer);

    let reenabled = save_security_prefs_to_path(
        &state,
        UiSecurityPrefsPatch {
            allow_assist_file_transfer: Some(true),
            ..Default::default()
        },
        &prefs_path,
    )
    .expect("save allow_assist_file_transfer=true must succeed");
    assert!(reenabled.allow_assist_file_transfer);
    assert!(app_prefs::load_from_path(&prefs_path).allow_assist_file_transfer);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn clear_controlled_panel_ui_with_emits_empty_controllers() {
    let mut emitted_event: Option<String> = None;
    let mut emitted_count: Option<usize> = None;
    clear_controlled_panel_ui_with(|event, controllers| {
        emitted_event = Some(event.to_string());
        emitted_count = Some(controllers.len());
    });
    assert_eq!(
        emitted_event.as_deref(),
        Some(HOST_CONTROLLERS_CHANGED_EVENT)
    );
    assert_eq!(emitted_count, Some(0));
}

#[test]
fn my_device_entry_maps_active_controllers_and_clears_when_offline() {
    let ctrl = rc_ui::signal_client::ActiveControllerSummary {
        session_id: "sess-1".to_string(),
        controller_device_id: "111222333".to_string(),
        controller_device_name: "Alice MacBook Pro".to_string(),
        controller_os: "macos".to_string(),
        is_owner: true,
        mode: "remote_control".to_string(),
        connected_at_ms: 1_700_000_000_123,
    };
    let online_info = MyDeviceInfo {
        device_id: "604928235".to_string(),
        formatted_id: "604 928 235".to_string(),
        hostname: "Host-Mac".to_string(),
        os: "macos".to_string(),
        app_version: "0.2.6".to_string(),
        arch: "arm64".to_string(),
        cpu_model: String::new(),
        mac_address: String::new(),
        total_memory_mb: 0,
        os_version: String::new(),
        gpu_model: String::new(),
        alias: String::new(),
        device_pubkey: String::new(),
        allow_remote_assist: true,
        allow_remote_control: true,
        disabled: false,
        online: true,
        in_session: true,
        active_controllers: vec![ctrl.clone()],
        wol_capable: false,
        bound_at: None,
        last_seen_at: None,
    };
    let online_entry = map_my_device_entry(online_info.clone(), Some("999888777"));
    assert_eq!(online_entry.active_controllers.len(), 1);
    let online_json = serde_json::to_value(&online_entry).expect("serialize MyDeviceEntry");
    assert_eq!(online_json["activeControllers"][0]["sessionId"], "sess-1");
    assert_eq!(
        online_json["activeControllers"][0]["controllerDeviceName"],
        "Alice MacBook Pro"
    );
    assert_eq!(online_json["activeControllers"][0]["isOwner"], true);

    let mut offline_info = online_info;
    offline_info.online = false;
    let offline_entry = map_my_device_entry(offline_info, Some("999888777"));
    assert!(
        offline_entry.active_controllers.is_empty(),
        "离线设备不应展示活跃控制端列表"
    );
}
