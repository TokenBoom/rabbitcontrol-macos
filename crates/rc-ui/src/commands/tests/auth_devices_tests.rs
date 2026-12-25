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
    let stop_srv = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_srv_bg = std::sync::Arc::clone(&stop_srv);
    let server_thread = std::thread::spawn(move || {
        while !stop_srv_bg.load(std::sync::atomic::Ordering::Acquire) {
            let Ok((tcp, _)) = listener.accept() else {
                break;
            };
            if stop_srv_bg.load(std::sync::atomic::Ordering::Acquire) {
                break;
            }
            let _ = tcp.set_read_timeout(Some(Duration::from_secs(5)));
            let _ = tcp.set_write_timeout(Some(Duration::from_secs(5)));
            let conn = rustls::ServerConnection::new(std::sync::Arc::clone(&tls_cfg)).unwrap();
            let mut stream = rustls::StreamOwned::new(conn, tcp);
            let mut buf = [0u8; 2048];
            let n = stream.read(&mut buf).unwrap_or(0);
            if n == 0 {
                continue;
            }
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

    // C4: save=true 未携带已核对的 CA 指纹必须 fail-closed 拒绝落盘
    let unconfirmed_err = probe_and_save_server_to_path(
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
    .expect_err("save=true without expected_ca_fingerprint_sha256 must fail closed");
    assert!(
        unconfirmed_err.contains("检测连接") || unconfirmed_err.contains("指纹"),
        "unexpected error: {unconfirmed_err}"
    );
    assert_eq!(state.gate_state(), AppGateState::Unconfigured);
    assert!(!cfg_path.exists());

    // C4 Step 1: save=false 探测成功返回 CA 指纹但不落盘
    let probed = probe_and_save_server_to_path(
        &state,
        ProbeAndSaveServerRequest {
            server_host: "127.0.0.1".to_string(),
            api_port: Some(port),
            signal_port: Some(21116),
            relay_port: Some(21117),
            use_https: true,
            expected_ca_fingerprint_sha256: None,
            save: false,
        },
        &cfg_path,
    )
    .expect("probe with save=false must succeed");
    assert!(!probed.saved);
    assert_eq!(
        probed.ca_fingerprint_sha256.as_deref(),
        Some(ca_fp.as_str())
    );
    assert_eq!(state.gate_state(), AppGateState::Unconfigured);
    assert!(!cfg_path.exists());

    // C4: 指纹不匹配必须拒绝保存
    let mismatch = probe_and_save_server_to_path(
        &state,
        ProbeAndSaveServerRequest {
            server_host: "127.0.0.1".to_string(),
            api_port: Some(port),
            signal_port: Some(21116),
            relay_port: Some(21117),
            use_https: true,
            expected_ca_fingerprint_sha256: Some("00".repeat(32)),
            save: true,
        },
        &cfg_path,
    );
    assert!(
        mismatch.is_err(),
        "mismatched CA fingerprint must fail closed"
    );
    assert_eq!(state.gate_state(), AppGateState::Unconfigured);

    // C4 Step 2: 传入带冒号与大写的已确认 CA 指纹 -> 规范化匹配后保存并推进门禁
    let colon_upper_fp = ca_fp
        .as_bytes()
        .chunks(2)
        .map(|c| std::str::from_utf8(c).unwrap().to_ascii_uppercase())
        .collect::<Vec<_>>()
        .join(":");
    let res = probe_and_save_server_to_path(
        &state,
        ProbeAndSaveServerRequest {
            server_host: "127.0.0.1".to_string(),
            api_port: Some(port),
            signal_port: Some(21116),
            relay_port: Some(21117),
            use_https: true,
            expected_ca_fingerprint_sha256: Some(format!("  {colon_upper_fp}  ")),
            save: true,
        },
        &cfg_path,
    )
    .expect("probe_and_save_server_to_path with confirmed CA fingerprint must succeed");

    assert!(res.saved);
    assert!(res.use_https);
    assert!(!res.allow_registration);
    assert_eq!(res.gate_status.gate, AppGateState::Unauthenticated);
    assert_eq!(state.gate_state(), AppGateState::Unauthenticated);
    assert!(server_config::load_from_path(&cfg_path).is_configured());

    stop_srv.store(true, std::sync::atomic::Ordering::Release);
    let _ = std::net::TcpStream::connect(("127.0.0.1", port));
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
        wol_reachable: None,
        wol_reachability_reason: String::new(),
        power_control_capable: false,
        last_lan_addrs: Vec::new(),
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
        ..MyDeviceInfo::default()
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

#[test]
fn renew_device_cert_atomic_preserves_existing_cert_on_network_failure() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    let dir = std::env::temp_dir().join(format!(
        "rc-ui-cert-renew-a4-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let certs_dir = dir.join("certs");
    let auth_path = dir.join("auth.json");
    let cfg_path = dir.join("server.json");
    std::fs::create_dir_all(&certs_dir).unwrap();

    let (ca_pem, ca_fp, tls_cfg) = super::test_loopback_tls();
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock https");
    let port = listener.local_addr().unwrap().port();
    let server_thread = std::thread::spawn(move || {
        if let Ok((tcp, _)) = listener.accept() {
            let _ = tcp.set_read_timeout(Some(Duration::from_secs(5)));
            let _ = tcp.set_write_timeout(Some(Duration::from_secs(5)));
            let conn = rustls::ServerConnection::new(std::sync::Arc::clone(&tls_cfg)).unwrap();
            let mut stream = rustls::StreamOwned::new(conn, tcp);
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let body = r#"{"code":"internal_error","message":"pki backend down"}"#;
            let resp = format!(
                "HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });

    let server_cfg = ServerConfig {
        enabled: true,
        server_host: "127.0.0.1".to_string(),
        api_port: port,
        signal_port: 21116,
        relay_port: 21117,
        use_https: true,
        ca_cert_pem: Some(ca_pem),
        ca_fingerprint_sha256: Some(ca_fp),
        cached_device_id: Some("604928235".to_string()),
        ..ServerConfig::default()
    };
    let state = AppState::with_initial_configs_and_paths(
        server_cfg,
        AppPrefs::default(),
        auth_path,
        certs_dir.clone(),
        Some(dir.clone()),
    );
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    state
        .auth
        .apply_external_session(rc_ui::auth_client::StoredAuthSession {
            access_token: "valid-access-token".to_string(),
            access_expires_at_unix_sec: now + 3600,
            refresh_token: "valid-refresh-token".to_string(),
            user_id: "11111111-1111-1111-1111-111111111111".to_string(),
            email: "alice@example.com".to_string(),
            display_name: "Alice".to_string(),
            role: "user".to_string(),
            must_change_password: false,
            server_host: "127.0.0.1".to_string(),
            api_port: port,
        });

    // 预写入既有设备证书与元数据文件（续签失败绝不能删除或破坏）
    let cert_file = certs_dir.join("device_cert.pem");
    let meta_file = certs_dir.join("device_cert_meta.json");
    let sentinel_cert =
        "-----BEGIN CERTIFICATE-----\nEXISTING_VALID_CERT\n-----END CERTIFICATE-----\n";
    let sentinel_meta = serde_json::json!({
        "serial_hex": "deadbeef01",
        "user_id": "11111111-1111-1111-1111-111111111111",
        "device_id": "604928235",
        "expires_at_unix_sec": now + 86400 * 5,
        "fingerprint_sha256": "aa".repeat(32),
        "issued_at_unix_sec": now
    })
    .to_string();
    std::fs::write(&cert_file, sentinel_cert).unwrap();
    std::fs::write(&meta_file, &sentinel_meta).unwrap();

    let err = super::super::devices_security::renew_device_cert_atomic(&state, &cfg_path, None)
        .expect_err("mock 500 must fail renewal");
    assert!(!err.is_empty());

    // 断言既有证书与元数据 100% 完好（零先删后签证书空窗）
    assert_eq!(std::fs::read_to_string(&cert_file).unwrap(), sentinel_cert);
    assert_eq!(std::fs::read_to_string(&meta_file).unwrap(), sentinel_meta);

    let _ = server_thread.join();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn renew_device_cert_atomic_overwrites_with_fresh_cert_on_success() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use base64::engine::general_purpose::STANDARD as B64;
    use base64::Engine as _;
    use ring::rand::SystemRandom;
    use ring::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_ASN1_SIGNING};
    use sha2::{Digest, Sha256};

    fn der_tlv(tag: u8, body: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(body.len() + 4);
        out.push(tag);
        if body.len() < 128 {
            out.push(body.len() as u8);
        } else if body.len() <= 0xFF {
            out.push(0x81);
            out.push(body.len() as u8);
        } else {
            out.push(0x82);
            out.push((body.len() >> 8) as u8);
            out.push((body.len() & 0xFF) as u8);
        }
        out.extend_from_slice(body);
        out
    }

    fn build_signed_leaf_pem(
        tls_key_pem: &str,
        user_id: &str,
        device_id: &str,
    ) -> (String, String) {
        const OID_EC_PUB: &[u8] = &[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x02, 0x01];
        const OID_P256: &[u8] = &[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x03, 0x01, 0x07];
        const OID_ECDSA_SHA256: &[u8] = &[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x04, 0x03, 0x02];
        const OID_CN: &[u8] = &[0x55, 0x04, 0x03];
        const OID_SAN: &[u8] = &[0x55, 0x1D, 0x11];

        let b64: String = tls_key_pem
            .lines()
            .filter(|l| !l.starts_with("-----"))
            .collect();
        let pkcs8 = B64.decode(b64).expect("decode tls key pem");
        let rng = SystemRandom::new();
        let kp = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &pkcs8, &rng)
            .expect("load p256 key");
        let seq = |b: &[u8]| der_tlv(0x30, b);
        let oid = |o: &[u8]| der_tlv(0x06, o);
        let bit_str = |b: &[u8]| {
            let mut v = Vec::with_capacity(b.len() + 1);
            v.push(0x00);
            v.extend_from_slice(b);
            der_tlv(0x03, &v)
        };
        let spki = seq(&[
            seq(&[oid(OID_EC_PUB), oid(OID_P256)].concat()),
            bit_str(kp.public_key().as_ref()),
        ]
        .concat());
        let dn = seq(&der_tlv(
            0x31,
            &seq(&[oid(OID_CN), der_tlv(0x0C, b"rc-test-device")].concat()),
        ));
        let san_uri = format!("urn:rabbitcontrol:user:{user_id}:device:{device_id}");
        let san_ext = seq(&[
            oid(OID_SAN),
            der_tlv(0x04, &seq(&der_tlv(0x86, san_uri.as_bytes()))),
        ]
        .concat());
        let sig_alg = seq(&oid(OID_ECDSA_SHA256));
        let validity = seq(&[
            der_tlv(0x17, b"250101000000Z"),
            der_tlv(0x17, b"350101000000Z"),
        ]
        .concat());
        let mut tbs_body = Vec::new();
        tbs_body.extend_from_slice(&der_tlv(0xA0, &der_tlv(0x02, &[0x02])));
        tbs_body.extend_from_slice(&der_tlv(0x02, &[0x42]));
        tbs_body.extend_from_slice(&sig_alg);
        tbs_body.extend_from_slice(&dn);
        tbs_body.extend_from_slice(&validity);
        tbs_body.extend_from_slice(&dn);
        tbs_body.extend_from_slice(&spki);
        tbs_body.extend_from_slice(&der_tlv(0xA3, &seq(&san_ext)));
        let tbs = seq(&tbs_body);
        let sig = kp.sign(&rng, &tbs).expect("sign leaf");
        let cert_der = seq(&[tbs, sig_alg, bit_str(sig.as_ref())].concat());
        let fp: String = Sha256::digest(&cert_der)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let pem = format!(
            "-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n",
            B64.encode(&cert_der)
        );
        (pem, fp)
    }

    let dir = std::env::temp_dir().join(format!(
        "rc-ui-cert-renew-a4-ok-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let certs_dir = dir.join("certs");
    let auth_path = dir.join("auth.json");
    let cfg_path = dir.join("server.json");
    std::fs::create_dir_all(&certs_dir).unwrap();

    let (ca_pem, ca_fp, tls_cfg) = super::test_loopback_tls();
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock https");
    let port = listener.local_addr().unwrap().port();
    let user_id = "11111111-1111-1111-1111-111111111111";
    let device_id = "604928235";

    let server_cfg = ServerConfig {
        enabled: true,
        server_host: "127.0.0.1".to_string(),
        api_port: port,
        signal_port: 21116,
        relay_port: 21117,
        use_https: true,
        ca_cert_pem: Some(ca_pem),
        ca_fingerprint_sha256: Some(ca_fp),
        cached_device_id: Some(device_id.to_string()),
        ..ServerConfig::default()
    };
    let state = AppState::with_initial_configs_and_paths(
        server_cfg,
        AppPrefs::default(),
        auth_path,
        certs_dir.clone(),
        Some(dir.clone()),
    );
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    state
        .auth
        .apply_external_session(rc_ui::auth_client::StoredAuthSession {
            access_token: "valid-access-token".to_string(),
            access_expires_at_unix_sec: now + 3600,
            refresh_token: "valid-refresh-token".to_string(),
            user_id: user_id.to_string(),
            email: "alice@example.com".to_string(),
            display_name: "Alice".to_string(),
            role: "user".to_string(),
            must_change_password: false,
            server_host: "127.0.0.1".to_string(),
            api_port: port,
        });

    let tls_key_pem = state.auth.cert_manager().tls_key_pem().unwrap();
    let (new_cert_pem, new_fp) = build_signed_leaf_pem(&tls_key_pem, user_id, device_id);
    let new_cert_srv = new_cert_pem.clone();
    let new_fp_srv = new_fp.clone();

    let server_thread = std::thread::spawn(move || {
        if let Ok((tcp, _)) = listener.accept() {
            let _ = tcp.set_read_timeout(Some(Duration::from_secs(5)));
            let _ = tcp.set_write_timeout(Some(Duration::from_secs(5)));
            let conn = rustls::ServerConnection::new(std::sync::Arc::clone(&tls_cfg)).unwrap();
            let mut stream = rustls::StreamOwned::new(conn, tcp);
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let body = serde_json::json!({
                "cert_pem": new_cert_srv,
                "serial_hex": "cafebabe42",
                "user_id": user_id,
                "device_id": device_id,
                "expires_at": "2035-01-01T00:00:00Z",
                "expires_at_unix_sec": now + 86400 * 7,
                "issued_at": "2026-12-10T00:00:00Z",
                "fingerprint_sha256": new_fp_srv
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });

    // 预置旧证书，验证成功续签后原子替换为新 serial_hex 与新 PEM
    std::fs::write(certs_dir.join("device_cert.pem"), "OLD_CERT").unwrap();
    std::fs::write(
        certs_dir.join("device_cert_meta.json"),
        r#"{"serial_hex":"old00001","user_id":"11111111-1111-1111-1111-111111111111","device_id":"604928235","expires_at_unix_sec":1999999999,"fingerprint_sha256":"00","issued_at_unix_sec":1700000000}"#,
    )
    .unwrap();

    let status = super::super::devices_security::renew_device_cert_atomic(&state, &cfg_path, None)
        .expect("atomic renewal must succeed");
    assert!(status.issued);
    assert_eq!(status.serial_hex.as_deref(), Some("cafebabe42"));
    let (loaded_pem, loaded_meta) = state
        .auth
        .cert_manager()
        .load_device_cert()
        .expect("new cert persisted");
    assert_eq!(loaded_pem, new_cert_pem);
    assert_eq!(loaded_meta.serial_hex, "cafebabe42");
    assert_eq!(loaded_meta.fingerprint_sha256, new_fp);

    let _ = server_thread.join();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn normalize_ca_fingerprint_strips_colons_whitespace_and_lowercases() {
    use super::super::auth::normalize_ca_fingerprint;

    assert_eq!(normalize_ca_fingerprint(None), None);
    assert_eq!(normalize_ca_fingerprint(Some("")), None);
    assert_eq!(normalize_ca_fingerprint(Some("  ::: \t\n ")), None);
    assert_eq!(
        normalize_ca_fingerprint(Some("  AA:BB:cc DD\n")),
        Some("aabbccdd".to_string())
    );
}

#[test]
fn c4_probe_and_save_fails_closed_when_server_omits_ca_fingerprint() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::time::Duration;

    let (ca_pem, _ca_fp, tls_cfg) = super::test_loopback_tls();
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock https");
    let port = listener.local_addr().unwrap().port();
    let ca_pem_srv = ca_pem.clone();
    let stop_srv = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_srv_bg = std::sync::Arc::clone(&stop_srv);
    let server_thread = std::thread::spawn(move || {
        while !stop_srv_bg.load(std::sync::atomic::Ordering::Acquire) {
            let Ok((tcp, _)) = listener.accept() else {
                break;
            };
            if stop_srv_bg.load(std::sync::atomic::Ordering::Acquire) {
                break;
            }
            let _ = tcp.set_read_timeout(Some(Duration::from_secs(5)));
            let _ = tcp.set_write_timeout(Some(Duration::from_secs(5)));
            let conn = rustls::ServerConnection::new(std::sync::Arc::clone(&tls_cfg)).unwrap();
            let mut stream = rustls::StreamOwned::new(conn, tcp);
            let mut buf = [0u8; 2048];
            let n = stream.read(&mut buf).unwrap_or(0);
            if n == 0 {
                continue;
            }
            let req = String::from_utf8_lossy(&buf[..n]);
            let (status, body) = if req.starts_with("GET /api/v1/pki/ca") {
                (
                    "200 OK",
                    serde_json::json!({
                        "ca_cert_pem": ca_pem_srv,
                        "ca_fingerprint_sha256": "  :::  ",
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
        "rc-ui-probe-no-ca-fp-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let cfg_path = dir.join("server.json");

    let state = AppState::new_for_test();
    let err = probe_and_save_server_to_path(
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
    .expect_err("save=true must fail closed when server provides no Root CA fingerprint");
    assert!(
        err.contains("Root CA") || err.contains("指纹"),
        "unexpected error: {err}"
    );
    assert_eq!(state.gate_state(), AppGateState::Unconfigured);
    assert!(!cfg_path.exists());

    stop_srv.store(true, std::sync::atomic::Ordering::Release);
    let _ = std::net::TcpStream::connect(("127.0.0.1", port));
    let _ = server_thread.join();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn c2_debug_redacts_secrets_in_ui_command_and_state_types() {
    use super::super::auth::{AuthChangePasswordRequest, AuthLoginRequest, AuthRegisterRequest};
    use super::super::devices_security::UiSecurityPrefsPatch;
    use super::super::session::OpenSessionRequest;
    use crate::state::{ActiveSessionMeta, HostStatusSnapshot};

    let login = AuthLoginRequest {
        email: "user@example.com".to_string(),
        password: "SENTINEL_LOGIN_PW".to_string(),
    };
    let s_login = format!("{login:?}");
    assert!(s_login.contains("[REDACTED]"));
    assert!(!s_login.contains("SENTINEL_LOGIN_PW"));
    assert!(s_login.contains("user@example.com"));

    let reg = AuthRegisterRequest {
        email: "reg@example.com".to_string(),
        password: "SENTINEL_REG_PW".to_string(),
        display_name: Some("Alice".to_string()),
    };
    let s_reg = format!("{reg:?}");
    assert!(s_reg.contains("[REDACTED]"));
    assert!(!s_reg.contains("SENTINEL_REG_PW"));

    let cp = AuthChangePasswordRequest {
        current_password: "SENTINEL_OLD_PW".to_string(),
        new_password: "SENTINEL_NEW_PW".to_string(),
    };
    let s_cp = format!("{cp:?}");
    assert!(s_cp.contains("[REDACTED]"));
    assert!(!s_cp.contains("SENTINEL_OLD_PW"));
    assert!(!s_cp.contains("SENTINEL_NEW_PW"));

    let sec = UiSecurityPrefsPatch {
        custom_host_password: Some("SENTINEL_HOST_CUSTOM_PW".to_string()),
        ..Default::default()
    };
    let s_sec = format!("{sec:?}");
    assert!(s_sec.contains("[REDACTED]"));
    assert!(!s_sec.contains("SENTINEL_HOST_CUSTOM_PW"));

    let open_req = OpenSessionRequest {
        target: "604928235".to_string(),
        password: Some("SENTINEL_OPEN_PW".to_string()),
        watch_only: false,
        width: None,
        height: None,
        fps: None,
        bitrate_bps: None,
        prefer_hardware: true,
        clipboard_enabled: true,
        audio_enabled: true,
        device_name: None,
        force_relay: false,
        connection_mode: None,
        headless: false,
        encrypt_connection: None,
        takeover: false,
        for_window_picker: false,
    };
    let s_open = format!("{open_req:?}");
    assert!(s_open.contains("[REDACTED]"));
    assert!(!s_open.contains("SENTINEL_OPEN_PW"));

    let meta = ActiveSessionMeta {
        target: "604928235".to_string(),
        password: Some("SENTINEL_META_PW".to_string()),
        ..Default::default()
    };
    let s_meta = format!("{meta:?}");
    assert!(s_meta.contains("[REDACTED]"));
    assert!(!s_meta.contains("SENTINEL_META_PW"));

    let host_snap = HostStatusSnapshot {
        enabled: true,
        listen_addr: None,
        display_addr: None,
        password: "SENTINEL_HOST_SNAP_PW".to_string(),
        custom_password: true,
        backend: "sck+videotoolbox".to_string(),
        connected_peer: None,
        pending_approval: None,
    };
    let s_host = format!("{host_snap:?}");
    assert!(s_host.contains("[REDACTED]"));
    assert!(!s_host.contains("SENTINEL_HOST_SNAP_PW"));
}
