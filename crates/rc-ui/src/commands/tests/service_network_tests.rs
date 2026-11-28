//! `service_network_tests` 单元测试。

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rc_ui::app_prefs::{self, ConnectionMode};
use rc_ui::auth_client::MyDeviceInfo;
use rc_ui::proxy::{ProxyMode, ProxyProtocol};
use rc_ui::server_config::ServerConfig;
use rc_ui::service_ipc::{IpcClient, ServiceRequest, ServiceResponse};
use rc_ui::signal_client::SignalClientHandle;
use rc_ui::ui_error::codes;

use crate::state::{ActiveSessionMeta, AppState};

use crate::commands::auth::{clear_controlled_panel_ui_with, HOST_CONTROLLERS_CHANGED_EVENT};
use crate::commands::devices_security::{map_my_device_entry, resolve_device_wol_capable};
use crate::commands::network_reconnect::{
    request_device_wol_inner, save_proxy_prefs_to_path, save_upnp_enabled_to_path,
    SaveProxyPrefsRequest,
};
use crate::commands::server_prefs::sanitize_app_prefs_for_ui;
use crate::commands::service_lifecycle::{
    acquire_cross_process_udp_port_lease_at, complete_uninstall_to_standalone_with,
    dispatch_gui_ipc_request, CrossProcessUdpPortLeaseGuard, GuiIpcActions, GuiIpcContext,
    UninstallToStandaloneActions, AUXILIARY_WINDOW_LABELS, SESSION_AND_TOOL_LABELS,
};
use crate::commands::session::save_last_session_params;

#[test]
fn failed_session_preserves_last_session_params_and_persists_upnp_pref() {
    let state = AppState::new_for_test();
    let meta = ActiveSessionMeta {
        target: "604928235".to_string(),
        device_key: "604928235".to_string(),
        device_name: "Studio Mac".to_string(),
        relay_target_id: Some("604928235".to_string()),
        connection_mode: ConnectionMode::P2pOnly,
        media_active: true,
        tools_only: false,
        phase: "connecting".to_string(),
        ..Default::default()
    };
    save_last_session_params(&state, false, meta.clone());

    // 即使活动会话槽为空（模拟连接失败态），last_session_params 仍完整保留本次目标参数。
    assert!(state.session.lock().unwrap().is_none());
    let saved = state
        .last_session_params
        .lock()
        .unwrap()
        .clone()
        .expect("last_session_params must be preserved on failure");
    assert!(!saved.0);
    assert_eq!(saved.1.target, "604928235");
    assert_eq!(saved.1.connection_mode, ConnectionMode::P2pOnly);

    // UPnP 开关持久化验证。
    let base = std::env::temp_dir().join(format!(
        "rc-ui-upnp-pref-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let prefs_path = base.join("prefs.json");
    save_upnp_enabled_to_path(&state, false, &prefs_path).expect("save upnp_enabled=false");
    assert!(!state.prefs.lock().unwrap().upnp_enabled);
    assert!(!app_prefs::load_from_path(&prefs_path).upnp_enabled);

    save_upnp_enabled_to_path(&state, true, &prefs_path).expect("save upnp_enabled=true");
    assert!(state.prefs.lock().unwrap().upnp_enabled);
    assert!(app_prefs::load_from_path(&prefs_path).upnp_enabled);

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn proxy_prefs_roundtrip_validation_and_password_redaction() {
    let base = std::env::temp_dir().join(format!(
        "rc-ui-proxy-prefs-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::create_dir_all(&base).expect("create temp dir");
    let prefs_path = base.join("prefs.json");
    let state = AppState::new_for_test();

    let secret_pw = "SuperSecretProxyPass!987";
    let req_manual = SaveProxyPrefsRequest {
        mode: ProxyMode::Manual,
        protocol: Some(ProxyProtocol::Socks5),
        host: "  proxy.corp.local  ".to_string(),
        port: 1080,
        username: Some("alice".to_string()),
        password: Some(secret_pw.to_string()),
        clear_password: false,
    };
    let dbg_req = format!("{req_manual:?}");
    assert!(
        !dbg_req.contains(secret_pw) && dbg_req.contains("<redacted>"),
        "SaveProxyPrefsRequest Debug must redact password: {dbg_req}"
    );

    let (view, cfg, changed) =
        save_proxy_prefs_to_path(&state, req_manual, &prefs_path).expect("save manual proxy");
    assert!(changed);
    assert_eq!(view.mode, ProxyMode::Manual);
    assert_eq!(view.protocol, Some(ProxyProtocol::Socks5));
    assert_eq!(view.host, "proxy.corp.local");
    assert_eq!(view.port, 1080);
    assert_eq!(view.username.as_deref(), Some("alice"));
    assert!(view.has_password);
    assert_eq!(cfg.password.as_deref(), Some(secret_pw));

    // 响应序列化与 sanitize_app_prefs_for_ui 绝不泄露密码明文。
    let view_json = serde_json::to_string(&view).expect("serialize ProxyPrefsView");
    assert!(!view_json.contains(secret_pw));
    assert!(view_json.contains("\"hasPassword\":true"));

    let sanitized_prefs = sanitize_app_prefs_for_ui(state.prefs.lock().unwrap().clone());
    assert_eq!(sanitized_prefs.proxy.password, None);
    let prefs_json = serde_json::to_string(&sanitized_prefs).expect("serialize sanitized");
    assert!(!prefs_json.contains(secret_pw));

    // 再次保存端口变更且密码留空时，应保留已保存密码。
    let (view2, cfg2, changed2) = save_proxy_prefs_to_path(
        &state,
        SaveProxyPrefsRequest {
            mode: ProxyMode::Manual,
            protocol: Some(ProxyProtocol::Socks5),
            host: "proxy.corp.local".to_string(),
            port: 1081,
            username: Some("alice".to_string()),
            password: None,
            clear_password: false,
        },
        &prefs_path,
    )
    .expect("update port preserving password");
    assert!(changed2);
    assert!(view2.has_password);
    assert_eq!(cfg2.password.as_deref(), Some(secret_pw));

    // 显式 clear_password 清空密码。
    let (view3, cfg3, changed3) = save_proxy_prefs_to_path(
        &state,
        SaveProxyPrefsRequest {
            mode: ProxyMode::Manual,
            protocol: Some(ProxyProtocol::Http),
            host: "proxy.corp.local".to_string(),
            port: 8080,
            username: Some("alice".to_string()),
            password: None,
            clear_password: true,
        },
        &prefs_path,
    )
    .expect("clear proxy password");
    assert!(changed3);
    assert!(!view3.has_password);
    assert_eq!(cfg3.password, None);

    // 非法配置（端口 0）必须被拒绝且不破坏已有持久化配置。
    let err = save_proxy_prefs_to_path(
        &state,
        SaveProxyPrefsRequest {
            mode: ProxyMode::Manual,
            protocol: Some(ProxyProtocol::Http),
            host: "proxy.corp.local".to_string(),
            port: 0,
            username: None,
            password: Some("ShouldNotLeakInError!".to_string()),
            clear_password: false,
        },
        &prefs_path,
    )
    .unwrap_err();
    assert_eq!(err.ui_error.code, codes::PROXY_CONFIG_CONFLICT);
    assert!(!err.message.contains("ShouldNotLeakInError!"));
    assert_eq!(app_prefs::load_from_path(&prefs_path).proxy.port, 8080);

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn wol_entry_mapping_and_request_device_wol_validation() {
    // 1) REST /api/v1/me/devices 返回 wol_capable=true 时，即使信令快照缓存为空也必须透传 wolCapable=true。
    let rest_offline: MyDeviceInfo = serde_json::from_str(
        r#"{
            "device_id": "604928235",
            "formatted_id": "604 928 235",
            "hostname": "studio-mac",
            "os": "macos",
            "app_version": "0.1.12",
            "arch": "arm64",
            "alias": "工作室 Mac",
            "allow_remote_assist": false,
            "allow_remote_control": true,
            "disabled": false,
            "online": false,
            "in_session": false,
            "wol_capable": true
        }"#,
    )
    .expect("deserialize REST MyDeviceInfo with wol_capable=true");
    assert!(rest_offline.wol_capable);

    let empty_signal_cache: HashMap<String, bool> = HashMap::new();
    assert!(
        resolve_device_wol_capable(&rest_offline, false, &empty_signal_cache, false),
        "无信令缓存时必须回退 REST wol_capable=true"
    );
    let entry_from_rest = map_my_device_entry(rest_offline.clone(), Some("111222333"));
    assert!(entry_from_rest.wol_capable);
    let json = serde_json::to_value(&entry_from_rest).expect("serialize MyDeviceEntry");
    assert_eq!(json["wolCapable"], serde_json::Value::Bool(true));

    // 2) 信令实时缓存更新（例如目标关闭 WoL）优先覆盖旧 REST 值。
    let mut live_signal_cache: HashMap<String, bool> = HashMap::new();
    live_signal_cache.insert("604928235".to_string(), false);
    assert!(
        !resolve_device_wol_capable(&rest_offline, false, &live_signal_cache, false),
        "信令实时快照应优先覆盖 REST 旧值"
    );

    // 3) 未登录态调用 request_device_wol_inner 应返回结构化认证门禁错误。
    let state = AppState::new_for_test();
    let err_unauth = request_device_wol_inner(&state, "604928235").unwrap_err();
    assert!(
        matches!(
            err_unauth.ui_error.code.as_str(),
            codes::AUTH_UNAUTHORIZED | codes::VALIDATION_INVALID_CONFIG
        ),
        "unexpected code: {}",
        err_unauth.ui_error.code
    );
}

#[cfg(unix)]
#[test]
fn cross_process_udp_port_lease_guard_acquires_renews_releases_and_cleans_up_on_expiry() {
    use rc_ui::service_ipc::{read_or_create_ipc_secret, IpcServer};
    use rc_ui::signal_client::{acquire_local_udp_port_for_p2p, LocalUdpPortHoldGuard};
    use std::io::{Read, Write};
    use std::net::{TcpListener, UdpSocket};
    use std::sync::atomic::AtomicUsize;

    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<CrossProcessUdpPortLeaseGuard>();

    let base = std::env::temp_dir().join(format!(
        "rc-udp-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
            % 1_000_000
    ));
    std::fs::create_dir_all(&base).expect("create temp dir");
    let sock_path = base.join("a.sock");
    let secret_path = base.join("s");
    let secret = read_or_create_ipc_secret(&secret_path).expect("create ipc secret");

    // 1) 未建立 agent.sock 或 port == 0 时立即返回 None。
    assert!(acquire_cross_process_udp_port_lease_at(
        &sock_path,
        &secret_path,
        54321,
        30_000,
        Duration::from_secs(10),
    )
    .is_none());

    // 2) 启动本地模拟信令服触发真实 UdpProbeSlot 绑定并秒完成初始探测。
    let udp_sink = UdpSocket::bind("127.0.0.1:0").expect("bind mock udp sink");
    let udp_probe_port = udp_sink.local_addr().unwrap().port();
    let udp_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let udp_stop_c = Arc::clone(&udp_stop);
    let udp_jh = std::thread::spawn(move || {
        let _ = udp_sink.set_read_timeout(Some(Duration::from_millis(20)));
        let mut buf = [0u8; 64];
        while !udp_stop_c.load(Ordering::Acquire) {
            if let Ok((n, from)) = udp_sink.recv_from(&mut buf) {
                if n >= 22 && &buf[0..4] == b"RCSP" {
                    let mut resp = [0u8; 20];
                    resp[0..4].copy_from_slice(b"RCSA");
                    resp[4] = 1;
                    resp[5] = 4;
                    resp[6..10].copy_from_slice(&[203, 0, 113, 11]);
                    resp[10..12].copy_from_slice(&from.port().to_be_bytes());
                    resp[12..20].copy_from_slice(&buf[14..22]);
                    let _ = udp_sink.send_to(&resp, from);
                }
            }
        }
    });
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock signal tcp");
    let tcp_port = listener.local_addr().unwrap().port();
    let srv_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let srv_stop_c = Arc::clone(&srv_stop);
    let srv_jh = std::thread::spawn(move || {
        let _ = listener.set_nonblocking(true);
        while !srv_stop_c.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut len_buf = [0u8; 4];
                    if stream.read_exact(&mut len_buf).is_ok() {
                        let len = u32::from_be_bytes(len_buf) as usize;
                        let mut body = vec![0u8; len];
                        if stream.read_exact(&mut body).is_ok() {
                            let ack = serde_json::to_vec(&serde_json::json!({
                                "type": "registered",
                                "device_id": "100000002",
                                "formatted_id": "100 000 002",
                                "relay_addr": format!("127.0.0.1:{tcp_port}"),
                                "udp_probe_addr": format!("127.0.0.1:{udp_probe_port}"),
                            }))
                            .unwrap();
                            let _ = stream.write_all(&(ack.len() as u32).to_be_bytes());
                            let _ = stream.write_all(&ack);
                            let _ = stream.flush();
                            while !srv_stop_c.load(Ordering::Acquire) {
                                std::thread::sleep(Duration::from_millis(20));
                            }
                        }
                    }
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    let mut sig = SignalClientHandle::spawn(
        ServerConfig {
            enabled: true,
            server_host: "127.0.0.1".to_string(),
            signal_port: tcp_port,
            relay_port: 21117,
            use_https: false,
            ..ServerConfig::default()
        },
        "commands-lease-test".into(),
        Vec::new(),
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    let probe_port = loop {
        let (p_opt, addrs, _, _, _) = sig.snapshot_p2p_reprobe_info();
        if let Some(p) = p_opt {
            if !addrs.is_empty() {
                break p;
            }
        }
        assert!(
            Instant::now() < deadline,
            "SignalClientHandle must bind local_udp_port and complete initial probe"
        );
        std::thread::sleep(Duration::from_millis(15));
    };
    assert!(UdpSocket::bind(("0.0.0.0", probe_port)).is_err());

    // 3) 启动模拟 agent.sock IpcServer 管理真实 LocalUdpPortHoldGuard 租约与过期清理。
    struct LeaseEntry {
        _hold: LocalUdpPortHoldGuard,
        expires_at: Instant,
    }
    let leases = Arc::new(Mutex::new((1u64, HashMap::<u64, LeaseEntry>::new())));
    let renew_calls = Arc::new(AtomicUsize::new(0));
    let release_calls = Arc::new(AtomicUsize::new(0));
    let leases_srv = Arc::clone(&leases);
    let renew_srv = Arc::clone(&renew_calls);
    let release_srv = Arc::clone(&release_calls);

    let mut ipc_srv = IpcServer::bind(sock_path.clone(), secret, move |req| {
        let now = Instant::now();
        let mut state = leases_srv.lock().unwrap_or_else(|e| e.into_inner());
        state.1.retain(|_, v| v.expires_at > now);
        match req {
            ServiceRequest::AcquireP2pUdpPort { port, lease_ttl_ms } => {
                let hold = acquire_local_udp_port_for_p2p(Some(port));
                if !hold.is_holding_local_slot() {
                    return ServiceResponse::Error {
                        message: "no local slot".to_string(),
                    };
                }
                let id = state.0;
                state.0 += 1;
                state.1.insert(
                    id,
                    LeaseEntry {
                        _hold: hold,
                        expires_at: now + Duration::from_millis(lease_ttl_ms.max(50)),
                    },
                );
                ServiceResponse::P2pUdpPortLease { lease_id: id }
            }
            ServiceRequest::RenewP2pUdpPort {
                lease_id,
                lease_ttl_ms,
            } => {
                renew_srv.fetch_add(1, Ordering::AcqRel);
                if let Some(entry) = state.1.get_mut(&lease_id) {
                    entry.expires_at = now + Duration::from_millis(lease_ttl_ms.max(50));
                    ServiceResponse::Ok
                } else {
                    ServiceResponse::Error {
                        message: "missing lease".to_string(),
                    }
                }
            }
            ServiceRequest::ReleaseP2pUdpPort { lease_id } => {
                release_srv.fetch_add(1, Ordering::AcqRel);
                state.1.remove(&lease_id);
                ServiceResponse::Ok
            }
            _ => ServiceResponse::Error {
                message: "unexpected".to_string(),
            },
        }
    })
    .expect("bind mock agent ipc");

    // 4) 获取跨进程租约：应立即暂停 UdpProbeSlot，使同一端口可被新 UDP socket 绑定。
    let guard = acquire_cross_process_udp_port_lease_at(
        &sock_path,
        &secret_path,
        probe_port,
        5_000,
        Duration::from_millis(35),
    )
    .expect("cross-process lease must succeed");
    {
        let bound = UdpSocket::bind(("0.0.0.0", probe_port))
            .expect("UDP port must be bindable while cross-process lease is held");
        drop(bound);
    }

    // 等待后台保活线程通过 Condvar::wait_timeout 发送至少一次 RenewP2pUdpPort。
    let renew_deadline = Instant::now() + Duration::from_secs(2);
    while renew_calls.load(Ordering::Acquire) == 0 && Instant::now() < renew_deadline {
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(
        renew_calls.load(Ordering::Acquire) >= 1,
        "background renew thread must send RenewP2pUdpPort"
    );

    // 5) Drop 守卫：应停止并 join 保活线程，发送 ReleaseP2pUdpPort，立即恢复 UdpProbeSlot 占用。
    drop(guard);
    assert_eq!(release_calls.load(Ordering::Acquire), 1);
    assert!(UdpSocket::bind(("0.0.0.0", probe_port)).is_err());

    // 6) 异常失联（不续期/不释放）时，服务端按 TTL 清理过期租约并自动恢复 UdpProbeSlot。
    let resp = IpcClient::call(
        &sock_path,
        &secret_path,
        ServiceRequest::AcquireP2pUdpPort {
            port: probe_port,
            lease_ttl_ms: 80,
        },
        Duration::from_millis(500),
    )
    .expect("acquire short-lived lease");
    assert!(matches!(resp, ServiceResponse::P2pUdpPortLease { .. }));
    assert!(UdpSocket::bind(("0.0.0.0", probe_port)).is_ok());

    std::thread::sleep(Duration::from_millis(120));
    // 任意后续服务端清理（或 Ping/周期清理）后应自动恢复 UdpProbeSlot。
    {
        let now = Instant::now();
        let mut state = leases.lock().unwrap();
        state.1.retain(|_, v| v.expires_at > now);
    }
    assert!(UdpSocket::bind(("0.0.0.0", probe_port)).is_err());

    ipc_srv.stop();
    srv_stop.store(true, Ordering::Release);
    udp_stop.store(true, Ordering::Release);
    sig.stop();
    let _ = srv_jh.join();
    let _ = udp_jh.join();
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn gui_ipc_request_lazy_queries_and_takeover_semantics() {
    #[derive(Default)]
    struct FakeActions {
        busy: bool,
        main_visible: bool,
        busy_queries: usize,
        visible_queries: usize,
        open_calls: usize,
        show_controlled_calls: usize,
        busy_calls: usize,
        idle_calls: Vec<bool>,
    }
    impl GuiIpcActions for FakeActions {
        fn is_busy(&mut self) -> bool {
            self.busy_queries += 1;
            self.busy
        }
        fn is_main_visible(&mut self) -> bool {
            self.visible_queries += 1;
            self.main_visible
        }
        fn on_open_main(&mut self) {
            self.open_calls += 1;
        }
        fn on_show_controlled_panel(&mut self) {
            self.show_controlled_calls += 1;
        }
        fn on_restart_busy(&mut self) {
            self.busy_calls += 1;
        }
        fn on_restart_idle(&mut self, relaunch: bool) {
            self.idle_calls.push(relaunch);
        }
    }

    let base_ctx = GuiIpcContext {
        pid: 9001,
        binary_sha256: Some("sha_old".to_string()),
        app_version: Some("0.2.6".to_string()),
        is_quitting: false,
    };

    // 1) Ping 与 OpenMainGui 绝不能触碰 is_busy / is_main_visible（避免阻塞主线程事件循环）。
    let mut act = FakeActions {
        busy: false,
        main_visible: true,
        ..Default::default()
    };
    let resp_ping_active = dispatch_gui_ipc_request(ServiceRequest::Ping, &base_ctx, &mut act);
    assert_eq!(
        resp_ping_active,
        ServiceResponse::Pong {
            pid: 9001,
            session_type: rc_ui::service_ipc::ServiceSessionType::Standalone,
            binary_sha256: Some("sha_old".to_string()),
            app_version: Some("0.2.6".to_string()),
        }
    );
    assert_eq!(act.busy_queries, 0);
    assert_eq!(act.visible_queries, 0);

    let resp_ok = dispatch_gui_ipc_request(ServiceRequest::OpenMainGui, &base_ctx, &mut act);
    assert_eq!(resp_ok, ServiceResponse::Ok);
    assert_eq!(act.open_calls, 1);
    assert_eq!(act.busy_queries, 0);
    assert_eq!(act.visible_queries, 0);

    let quitting_ctx = GuiIpcContext {
        is_quitting: true,
        ..base_ctx.clone()
    };
    let resp_quitting =
        dispatch_gui_ipc_request(ServiceRequest::OpenMainGui, &quitting_ctx, &mut act);
    assert!(
        matches!(resp_quitting, ServiceResponse::Error { .. }),
        "退出时间窗内必须拒绝 OpenMainGui，防止调用方误判已唤起现存实例"
    );
    assert_eq!(act.open_calls, 1);
    assert_eq!(act.busy_queries, 0);
    assert_eq!(act.visible_queries, 0);

    let resp_ping = dispatch_gui_ipc_request(ServiceRequest::Ping, &quitting_ctx, &mut act);
    assert_eq!(
        resp_ping,
        ServiceResponse::Pong {
            pid: 9001,
            session_type: rc_ui::service_ipc::ServiceSessionType::Standalone,
            binary_sha256: Some("sha_old".to_string()),
            app_version: Some("0.2.6".to_string()),
        }
    );
    assert_eq!(act.busy_queries, 0);
    assert_eq!(act.visible_queries, 0);

    // quitting 状态下收到 RestartForUpgrade / ExitForUpgradeTakeover 直接返回 Ok 且不做延迟查询。
    assert_eq!(
        dispatch_gui_ipc_request(ServiceRequest::RestartForUpgrade, &quitting_ctx, &mut act),
        ServiceResponse::Ok
    );
    assert_eq!(
        dispatch_gui_ipc_request(
            ServiceRequest::ExitForUpgradeTakeover,
            &quitting_ctx,
            &mut act
        ),
        ServiceResponse::Ok
    );
    assert_eq!(act.busy_queries, 0);
    assert_eq!(act.visible_queries, 0);
    assert!(act.idle_calls.is_empty());

    let resp_other = dispatch_gui_ipc_request(ServiceRequest::QuitAll, &base_ctx, &mut act);
    assert!(matches!(resp_other, ServiceResponse::Error { .. }));
    assert_eq!(act.busy_queries, 0);
    assert_eq!(act.visible_queries, 0);

    // 2) RestartForUpgrade：空闲 + 主窗口可见 -> 按需查询后允许重启退出且 relaunch = true
    let resp_idle_vis =
        dispatch_gui_ipc_request(ServiceRequest::RestartForUpgrade, &base_ctx, &mut act);
    assert_eq!(resp_idle_vis, ServiceResponse::Ok);
    assert_eq!(act.busy_queries, 1);
    assert_eq!(act.visible_queries, 1);
    assert_eq!(act.idle_calls, vec![true]);
    assert_eq!(act.busy_calls, 0);

    // 3) RestartForUpgrade：空闲 + 主窗口隐藏到托盘 -> 静默退出且 relaunch = false（不凭空弹窗）
    act.main_visible = false;
    let resp_idle_hidden =
        dispatch_gui_ipc_request(ServiceRequest::RestartForUpgrade, &base_ctx, &mut act);
    assert_eq!(resp_idle_hidden, ServiceResponse::Ok);
    assert_eq!(act.busy_queries, 2);
    assert_eq!(act.visible_queries, 2);
    assert_eq!(act.idle_calls, vec![true, false]);
    assert_eq!(act.busy_calls, 0);

    // 4) ExitForUpgradeTakeover：即使主窗口可见，也不查 is_main_visible 且恒定 relaunch = false（新实例已在接管）
    act.main_visible = true;
    let resp_takeover_idle =
        dispatch_gui_ipc_request(ServiceRequest::ExitForUpgradeTakeover, &base_ctx, &mut act);
    assert_eq!(resp_takeover_idle, ServiceResponse::Ok);
    assert_eq!(act.busy_queries, 3);
    assert_eq!(act.visible_queries, 2);
    assert_eq!(act.idle_calls, vec![true, false, false]);
    assert_eq!(act.busy_calls, 0);

    // 5) 忙碌（存在活跃会话或工具窗口）：RestartForUpgrade 与 ExitForUpgradeTakeover 均通知横幅、不查 visible、绝不强杀
    act.busy = true;
    let resp_busy_restart =
        dispatch_gui_ipc_request(ServiceRequest::RestartForUpgrade, &base_ctx, &mut act);
    assert_eq!(
        resp_busy_restart,
        ServiceResponse::Error {
            message: "active_session_busy".to_string(),
        }
    );
    let resp_busy_takeover =
        dispatch_gui_ipc_request(ServiceRequest::ExitForUpgradeTakeover, &base_ctx, &mut act);
    assert_eq!(
        resp_busy_takeover,
        ServiceResponse::Error {
            message: "active_session_busy".to_string(),
        }
    );
    assert_eq!(act.busy_queries, 5);
    assert_eq!(act.visible_queries, 2);
    assert_eq!(act.busy_calls, 2);
    assert_eq!(act.idle_calls.len(), 3);
}

#[test]
fn auxiliary_window_labels_include_settings_while_session_tool_labels_exclude_it() {
    assert!(!SESSION_AND_TOOL_LABELS.contains(&"settings"));
    assert!(AUXILIARY_WINDOW_LABELS.contains(&"settings"));
    for label in SESSION_AND_TOOL_LABELS {
        assert!(AUXILIARY_WINDOW_LABELS.contains(&label));
    }
    assert!(AUXILIARY_WINDOW_LABELS.contains(&"controlled"));
}

#[test]
fn gui_ipc_show_controlled_panel_respects_quitting_flag() {
    #[derive(Default)]
    struct CtrlActions {
        shown: usize,
    }
    impl GuiIpcActions for CtrlActions {
        fn is_busy(&mut self) -> bool {
            false
        }
        fn is_main_visible(&mut self) -> bool {
            false
        }
        fn on_open_main(&mut self) {}
        fn on_show_controlled_panel(&mut self) {
            self.shown += 1;
        }
        fn on_restart_busy(&mut self) {}
        fn on_restart_idle(&mut self, _relaunch: bool) {}
    }
    let ctx = GuiIpcContext {
        pid: 1001,
        binary_sha256: Some("abc".to_string()),
        app_version: Some("0.2.6".to_string()),
        is_quitting: false,
    };
    let mut act = CtrlActions::default();
    assert_eq!(
        dispatch_gui_ipc_request(ServiceRequest::ShowControlledPanel, &ctx, &mut act),
        ServiceResponse::Ok
    );
    assert_eq!(act.shown, 1);

    let quitting_ctx = GuiIpcContext {
        is_quitting: true,
        ..ctx
    };
    assert!(matches!(
        dispatch_gui_ipc_request(ServiceRequest::ShowControlledPanel, &quitting_ctx, &mut act),
        ServiceResponse::Error { .. }
    ));
    assert_eq!(act.shown, 1);
}

#[test]
fn complete_uninstall_to_standalone_clears_proxy_and_controlled_panel_ui() {
    struct MockUninstallActions<'a> {
        state: &'a AppState,
        steps: Vec<&'static str>,
        proxy_at_clear: Option<bool>,
        emitted_empty_on_clear: bool,
        closed_window_on_clear: bool,
    }

    impl UninstallToStandaloneActions for MockUninstallActions<'_> {
        fn clear_controlled_panel_ui(&mut self) {
            self.proxy_at_clear = Some(self.state.is_service_proxy());
            clear_controlled_panel_ui_with(
                |event, controllers| {
                    assert_eq!(event, HOST_CONTROLLERS_CHANGED_EVENT);
                    assert!(controllers.is_empty());
                    self.emitted_empty_on_clear = true;
                },
                || {
                    self.closed_window_on_clear = true;
                },
            );
            self.steps.push("clear_controlled_panel_ui");
        }

        fn rebind_storage_to_active_paths(&mut self) {
            self.steps.push("rebind_storage_to_active_paths");
        }

        fn rebind_gui_ipc(&mut self) {
            self.steps.push("rebind_gui_ipc");
        }

        fn install_standalone_status_bar(&mut self) {
            self.steps.push("install_standalone_status_bar");
        }

        fn post_auth_ready(&mut self) {
            self.steps.push("post_auth_ready");
        }
    }

    let state = AppState::new_for_test();
    state.set_service_proxy(true);
    state.server.lock().unwrap().shutting_down = true;
    assert!(state.is_service_proxy());

    let mut mock = MockUninstallActions {
        state: &state,
        steps: Vec::new(),
        proxy_at_clear: None,
        emitted_empty_on_clear: false,
        closed_window_on_clear: false,
    };
    complete_uninstall_to_standalone_with(&state, &mut mock);

    assert!(!state.is_service_proxy());
    assert_eq!(mock.proxy_at_clear, Some(false));
    assert!(mock.emitted_empty_on_clear);
    assert!(mock.closed_window_on_clear);
    assert!(!state.server.lock().unwrap().shutting_down);
    assert_eq!(
        mock.steps,
        vec![
            "clear_controlled_panel_ui",
            "rebind_storage_to_active_paths",
            "rebind_gui_ipc",
            "install_standalone_status_bar",
            "post_auth_ready",
        ]
    );
}
