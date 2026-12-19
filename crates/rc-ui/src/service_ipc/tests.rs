use super::*;
use std::sync::Arc;

#[test]
fn secret_verification_is_strict() {
    assert!(!verify_secret("", ""));
    assert!(!verify_secret("abc", ""));
    assert!(!verify_secret("abc", "abd"));
    assert!(verify_secret("deadbeef01234567", "deadbeef01234567"));
}

#[cfg(unix)]
#[test]
fn unix_ipc_roundtrip_and_auth_rejection() {
    use rand::rngs::OsRng;
    use rand::RngCore;
    use std::time::Duration;

    let mut b = [0u8; 8];
    OsRng.fill_bytes(&mut b);
    let root = std::env::temp_dir().join(format!("rc-ui-ipc-test-{}", encode_hex_lower(&b)));
    std::fs::create_dir_all(&root).unwrap();
    let sock = root.join("run/agent.sock");
    let secret_path = root.join("run/ipc.secret");
    let secret = read_or_create_ipc_secret(&secret_path).unwrap();

    let mut server = IpcServer::bind(sock.clone(), secret.clone(), |req| match req {
        ServiceRequest::Ping => ServiceResponse::Pong {
            pid: 42,
            session_type: ServiceSessionType::Aqua,
            binary_sha256: Some("abcd".repeat(16)),
            app_version: Some("0.2.6".to_string()),
        },
        ServiceRequest::SetRemoteAssist { enabled } => {
            ServiceResponse::Snapshot(Box::new(AgentSnapshot {
                enabled,
                allow_assist_file_transfer: true,
                host_running: true,
                listen_addr: Some("0.0.0.0:9901".to_string()),
                display_addr: Some("192.168.1.10:9901".to_string()),
                password: "ABCD2345".to_string(),
                custom_password: false,
                backend: "sck+videotoolbox".to_string(),
                connected_peer: None,
                pending_approval: None,
                device_id: Some("604928235".to_string()),
                signal_online: true,
                session_type: ServiceSessionType::Aqua,
                degraded_permissions: false,
                permissions: PermissionSnapshot::from_flags(true, true, true, true, None),
                upnp_status: Some(rc_client_core::upnp::UpnpStatus::Disabled),
                active_controllers: Vec::new(),
            }))
        }
        ServiceRequest::SetAssistFileTransfer { enabled } => {
            ServiceResponse::Snapshot(Box::new(AgentSnapshot {
                enabled: true,
                allow_assist_file_transfer: enabled,
                host_running: true,
                listen_addr: Some("0.0.0.0:9901".to_string()),
                display_addr: Some("192.168.1.10:9901".to_string()),
                password: "ABCD2345".to_string(),
                custom_password: false,
                backend: "sck+videotoolbox".to_string(),
                connected_peer: None,
                pending_approval: None,
                device_id: Some("604928235".to_string()),
                signal_online: true,
                session_type: ServiceSessionType::Aqua,
                degraded_permissions: false,
                permissions: PermissionSnapshot::from_flags(true, true, true, true, None),
                upnp_status: Some(rc_client_core::upnp::UpnpStatus::Disabled),
                active_controllers: Vec::new(),
            }))
        }
        _ => ServiceResponse::Ok,
    })
    .unwrap();

    let resp = IpcClient::call(
        &sock,
        &secret_path,
        ServiceRequest::Ping,
        Duration::from_secs(2),
    )
    .unwrap();
    assert_eq!(
        resp,
        ServiceResponse::Pong {
            pid: 42,
            session_type: ServiceSessionType::Aqua,
            binary_sha256: Some("abcd".repeat(16)),
            app_version: Some("0.2.6".to_string()),
        }
    );

    let snap_resp = IpcClient::call(
        &sock,
        &secret_path,
        ServiceRequest::SetRemoteAssist { enabled: true },
        Duration::from_secs(2),
    )
    .unwrap();
    match snap_resp {
        ServiceResponse::Snapshot(snap) => {
            assert!(snap.enabled);
            assert!(snap.allow_assist_file_transfer);
            assert_eq!(snap.device_id.as_deref(), Some("604928235"));
        }
        other => panic!("unexpected response: {other:?}"),
    }

    let ft_resp = IpcClient::call(
        &sock,
        &secret_path,
        ServiceRequest::SetAssistFileTransfer { enabled: false },
        Duration::from_secs(2),
    )
    .unwrap();
    match ft_resp {
        ServiceResponse::Snapshot(snap) => {
            assert!(!snap.allow_assist_file_transfer);
        }
        other => panic!("unexpected response: {other:?}"),
    }

    let bad_resp = IpcClient::call_with_secret(
        &sock,
        "wrong-secret",
        ServiceRequest::Ping,
        Duration::from_secs(2),
    )
    .unwrap();
    assert!(matches!(bad_resp, ServiceResponse::Error { .. }));

    server.stop();
    assert!(!sock.exists());
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn concurrent_ipc_secret_creation_converges_and_inode_guard_preserves_new_socket() {
    use rand::rngs::OsRng;
    use rand::RngCore;
    use std::sync::Barrier;
    use std::time::Duration;

    let mut b = [0u8; 8];
    OsRng.fill_bytes(&mut b);
    let root = std::env::temp_dir().join(format!("rc-ui-ipc-race-{}", encode_hex_lower(&b)));
    std::fs::create_dir_all(&root).unwrap();
    let secret_path = root.join("run/ipc.secret");
    let barrier = Arc::new(Barrier::new(4));
    let mut handles = Vec::new();
    for _ in 0..4 {
        let p = secret_path.clone();
        let bar = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            bar.wait();
            read_or_create_ipc_secret(&p).unwrap()
        }));
    }
    let secrets: Vec<String> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    for s in &secrets {
        assert_eq!(
            s, &secrets[0],
            "并发生成/读取 ipc.secret 必须收敛至同一密钥"
        );
    }

    let sock = root.join("run/agent.sock");
    let mut old_srv =
        IpcServer::bind(sock.clone(), secrets[0].clone(), |_| ServiceResponse::Ok).unwrap();
    let mut new_srv = IpcServer::bind(sock.clone(), secrets[0].clone(), |_| {
        ServiceResponse::Pong {
            pid: 99,
            session_type: ServiceSessionType::Aqua,
            binary_sha256: None,
            app_version: None,
        }
    })
    .unwrap();

    // 旧进程退出调用 stop() 时，绝不可删除新进程已重绑的 agent.sock。
    old_srv.stop();
    assert!(
        sock.exists(),
        "旧 IpcServer::stop() 不应删除新实例的 socket"
    );
    let pong = IpcClient::call(
        &sock,
        &secret_path,
        ServiceRequest::Ping,
        Duration::from_secs(2),
    )
    .unwrap();
    assert_eq!(
        pong,
        ServiceResponse::Pong {
            pid: 99,
            session_type: ServiceSessionType::Aqua,
            binary_sha256: None,
            app_version: None,
        }
    );

    new_srv.stop();
    assert!(!sock.exists());

    // 若原有 ipc.secret 为空或损坏短串，read_or_create_ipc_secret 必须自愈覆盖为合法密钥。
    let corrupt_path = root.join("run/corrupt.secret");
    std::fs::write(&corrupt_path, b"bad\n").unwrap();
    let repaired = read_or_create_ipc_secret(&corrupt_path).unwrap();
    assert!(repaired.len() >= 32 && repaired.bytes().all(|b| b.is_ascii_hexdigit()));
    assert_eq!(read_ipc_secret(&corrupt_path).unwrap(), repaired);

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn compute_file_sha256_matches_known_vector_and_handles_missing_file() {
    use rand::rngs::OsRng;
    use rand::RngCore;

    let mut b = [0u8; 8];
    OsRng.fill_bytes(&mut b);
    let root = std::env::temp_dir().join(format!("rc-ui-sha256-test-{}", encode_hex_lower(&b)));
    std::fs::create_dir_all(&root).unwrap();

    let missing = root.join("nonexistent.bin");
    assert!(compute_file_sha256(&missing).is_none());

    let sample = root.join("abc.bin");
    std::fs::write(&sample, b"abc").unwrap();
    assert_eq!(
        compute_file_sha256(&sample).as_deref(),
        Some("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
    );

    // OnceLock 缓存测试：首次采样后磁盘二进制被热替换为新版内容，仍须返回启动期 SHA-256 快照。
    let slot = OnceLock::new();
    let snap1 = resolve_cached_exe_sha256_in(&slot, || Some(sample.clone()));
    assert_eq!(
        snap1.as_deref(),
        Some("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
    );
    std::fs::write(&sample, b"upgraded-binary-payload").unwrap();
    let snap2 = resolve_cached_exe_sha256_in(&slot, || Some(sample.clone()));
    assert_eq!(snap2, snap1);

    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn pong_legacy_json_compat_and_restart_for_upgrade_roundtrip() {
    use rand::rngs::OsRng;
    use rand::RngCore;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    // 1) 无 binary_sha256 / app_version 字段的旧版本 Pong JSON 必须能兼容反序列化为 None。
    let legacy_json = r#"{"kind":"pong","pid":123,"session_type":"aqua"}"#;
    let parsed: ServiceResponse = serde_json::from_str(legacy_json).unwrap();
    assert_eq!(
        parsed,
        ServiceResponse::Pong {
            pid: 123,
            session_type: ServiceSessionType::Aqua,
            binary_sha256: None,
            app_version: None,
        }
    );

    // 1b) 带 binary_sha256 但缺省 app_version 的 Pong JSON 亦必须兼容反序列化为 app_version: None，
    // 且带 app_version 的新版本 Pong 正常往返序列化。
    let mid_json =
        r#"{"kind":"pong","pid":124,"session_type":"standalone","binary_sha256":"deadbeef"}"#;
    let parsed_mid: ServiceResponse = serde_json::from_str(mid_json).unwrap();
    assert_eq!(
        parsed_mid,
        ServiceResponse::Pong {
            pid: 124,
            session_type: ServiceSessionType::Standalone,
            binary_sha256: Some("deadbeef".to_string()),
            app_version: None,
        }
    );
    let v_new = ServiceResponse::Pong {
        pid: 125,
        session_type: ServiceSessionType::Standalone,
        binary_sha256: Some("cafebabe".to_string()),
        app_version: Some("0.2.7".to_string()),
    };
    let encoded_new = serde_json::to_string(&v_new).unwrap();
    let decoded_new: ServiceResponse = serde_json::from_str(&encoded_new).unwrap();
    assert_eq!(decoded_new, v_new);

    // 2) RestartForUpgrade 经 IpcServer/IpcClient 正常往返，且由服务端标记升级退出。
    let mut b = [0u8; 8];
    OsRng.fill_bytes(&mut b);
    let root = std::env::temp_dir().join(format!("rc-ui-ipc-upgrade-{}", encode_hex_lower(&b)));
    std::fs::create_dir_all(&root).unwrap();
    let sock = root.join("run/agent.sock");
    let secret_path = root.join("run/ipc.secret");
    let secret = read_or_create_ipc_secret(&secret_path).unwrap();

    let restart_called = Arc::new(AtomicBool::new(false));
    let restart_flag = Arc::clone(&restart_called);
    let mut server = IpcServer::bind(sock.clone(), secret, move |req| match req {
        ServiceRequest::RestartForUpgrade => {
            restart_flag.store(true, Ordering::Release);
            ServiceResponse::Ok
        }
        _ => ServiceResponse::Error {
            message: "unexpected".to_string(),
        },
    })
    .unwrap();

    let resp = IpcClient::call(
        &sock,
        &secret_path,
        ServiceRequest::RestartForUpgrade,
        Duration::from_secs(2),
    )
    .unwrap();
    assert_eq!(resp, ServiceResponse::Ok);
    assert!(restart_called.load(Ordering::Acquire));

    server.stop();
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn ipc_server_stop_drains_inflight_response_before_returning() {
    use rand::rngs::OsRng;
    use rand::RngCore;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;

    let mut b = [0u8; 8];
    OsRng.fill_bytes(&mut b);
    let root = std::env::temp_dir().join(format!("rc-ui-ipc-drain-{}", encode_hex_lower(&b)));
    std::fs::create_dir_all(&root).unwrap();
    let sock = root.join("run/agent.sock");
    let secret_path = root.join("run/ipc.secret");
    let secret = read_or_create_ipc_secret(&secret_path).unwrap();

    let (entered_tx, entered_rx) = mpsc::channel();
    let handler_finished = Arc::new(AtomicBool::new(false));
    let finished_flag = Arc::clone(&handler_finished);
    let mut server = IpcServer::bind(sock.clone(), secret, move |req| match req {
        ServiceRequest::RestartForUpgrade => {
            let _ = entered_tx.send(());
            std::thread::sleep(Duration::from_millis(40));
            finished_flag.store(true, Ordering::Release);
            ServiceResponse::Ok
        }
        _ => ServiceResponse::Error {
            message: "unexpected".to_string(),
        },
    })
    .unwrap();

    let sock_c = sock.clone();
    let sec_c = secret_path.clone();
    let client_jh = std::thread::spawn(move || {
        IpcClient::call(
            &sock_c,
            &sec_c,
            ServiceRequest::RestartForUpgrade,
            Duration::from_secs(2),
        )
    });

    entered_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("worker must enter handler");
    server.stop();
    assert!(
        handler_finished.load(Ordering::Acquire),
        "stop() 必须在等待在途 worker 完成处理并释放 InflightGuard 后才返回"
    );
    let resp = client_jh
        .join()
        .unwrap()
        .expect("client must receive complete response before stop returns");
    assert_eq!(resp, ServiceResponse::Ok);

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn request_connect_force_relay_and_takeover_default_false_and_roundtrip_true() {
    let legacy: ServiceRequest = serde_json::from_str(
        r#"{"op":"request_connect","target_id":"604928235","timeout_ms":10000}"#,
    )
    .expect("deserialize legacy RequestConnect without force_relay/takeover");
    assert!(matches!(
        legacy,
        ServiceRequest::RequestConnect {
            ref target_id,
            timeout_ms: 10000,
            force_relay: false,
            takeover: false,
            connection_mode: None,
        } if target_id == "604928235"
    ));

    let relay_req = ServiceRequest::RequestConnect {
        target_id: "604928235".to_string(),
        timeout_ms: 10_000,
        force_relay: true,
        takeover: true,
        connection_mode: Some("tcp_relay".to_string()),
    };
    let encoded = serde_json::to_string(&relay_req).expect("serialize force_relay request");
    let decoded: ServiceRequest =
        serde_json::from_str(&encoded).expect("deserialize force_relay request");
    assert!(matches!(
        decoded,
        ServiceRequest::RequestConnect {
            ref target_id,
            timeout_ms: 10000,
            force_relay: true,
            takeover: true,
            ref connection_mode,
        } if target_id == "604928235" && connection_mode.as_deref() == Some("tcp_relay")
    ));
}

#[test]
fn control_state_and_force_disconnect_ipc_roundtrip() {
    let req = ServiceRequest::ForceDisconnectRemoteDevice {
        device_id: "604928235".to_string(),
        controller_device_id: Some("111222333".to_string()),
        session_id: Some("sess-9".to_string()),
    };
    let json = serde_json::to_string(&req).unwrap();
    let decoded: ServiceRequest = serde_json::from_str(&json).unwrap();
    assert_eq!(decoded, req);

    let drain_json = serde_json::to_string(&ServiceRequest::DrainControlStateEvents).unwrap();
    assert_eq!(
        serde_json::from_str::<ServiceRequest>(&drain_json).unwrap(),
        ServiceRequest::DrainControlStateEvents
    );

    let entry = ActiveControllerEntry::from(ActiveControllerSummary {
        session_id: "sess-9".to_string(),
        controller_device_id: "111222333".to_string(),
        controller_device_name: "Alice MacBook".to_string(),
        controller_os: "macos".to_string(),
        is_owner: true,
        mode: "remote_control".to_string(),
        connected_at_ms: 1_700_000_000_000,
    });
    let resp = ServiceResponse::ControlStateEvents {
        events: vec![DeviceControlStateEvent {
            device_id: "604928235".to_string(),
            active_controllers: vec![entry],
        }],
    };
    let resp_val = serde_json::to_value(&resp).unwrap();
    assert_eq!(resp_val["kind"], "control_state_events");
    assert_eq!(resp_val["events"][0]["deviceId"], "604928235");
    assert_eq!(
        resp_val["events"][0]["activeControllers"][0]["controllerDeviceName"],
        "Alice MacBook"
    );
    let decoded_resp: ServiceResponse = serde_json::from_value(resp_val).unwrap();
    assert_eq!(decoded_resp, resp);
}

#[test]
fn agent_snapshot_upnp_status_defaults_none_and_roundtrips() {
    let base = AgentSnapshot {
        enabled: true,
        allow_assist_file_transfer: false,
        host_running: true,
        listen_addr: Some("0.0.0.0:9901".to_string()),
        display_addr: Some("192.168.1.10:9901".to_string()),
        password: "ABCD2345".to_string(),
        custom_password: false,
        backend: "sck+videotoolbox".to_string(),
        connected_peer: None,
        pending_approval: None,
        device_id: Some("604928235".to_string()),
        signal_online: true,
        session_type: ServiceSessionType::Aqua,
        degraded_permissions: false,
        permissions: PermissionSnapshot::from_flags(true, true, true, true, None),
        upnp_status: Some(rc_client_core::upnp::UpnpStatus::Mapped {
            external_addr: "203.0.113.5:54321".to_string(),
            protocol: "upnp_igd_v2".to_string(),
        }),
        active_controllers: Vec::new(),
    };

    // 1) 移除 upnpStatus 与 allowAssistFileTransfer 模拟旧版本快照 JSON，反序列化必须兼容默认 None / true。
    let mut legacy_val = serde_json::to_value(&base).expect("serialize AgentSnapshot to value");
    let obj = legacy_val
        .as_object_mut()
        .expect("AgentSnapshot must serialize as JSON object");
    assert!(obj.remove("upnpStatus").is_some());
    assert_eq!(
        obj.remove("allowAssistFileTransfer"),
        Some(serde_json::json!(false))
    );
    let legacy: AgentSnapshot =
        serde_json::from_value(legacy_val).expect("legacy AgentSnapshot without upnpStatus");
    assert!(
        legacy.allow_assist_file_transfer,
        "旧快照缺少 allowAssistFileTransfer 时必须默认 true"
    );
    assert_eq!(legacy.upnp_status, None);

    // 2) 携带 upnpStatus 完整序列化与反序列化往返一致。
    let encoded = serde_json::to_string(&base).expect("serialize AgentSnapshot with upnp");
    let decoded: AgentSnapshot =
        serde_json::from_str(&encoded).expect("deserialize AgentSnapshot with upnp");
    assert_eq!(decoded.upnp_status, base.upnp_status);
}

#[test]
fn wol_service_ipc_messages_roundtrip() {
    let req = ServiceRequest::RequestWol {
        target_device_id: "604928235".to_string(),
        timeout_ms: 8_000,
    };
    let dec_req: ServiceRequest =
        serde_json::from_str(&serde_json::to_string(&req).unwrap()).unwrap();
    assert_eq!(dec_req, req);

    let ack = ServiceResponse::WolAck(Box::new(WolAckResult {
        target_device_id: "604928235".to_string(),
        ok: true,
        method: "lan_peer".to_string(),
        code: None,
        message: "dispatched".to_string(),
        ui_error: None,
    }));
    let dec_ack: ServiceResponse =
        serde_json::from_str(&serde_json::to_string(&ack).unwrap()).unwrap();
    assert_eq!(dec_ack, ack);

    let wol_err = ServiceResponse::WolError(Box::new(crate::ui_error::resolve_ui_error(
        crate::ui_error::codes::WOL_DISABLED,
        crate::ui_error::ErrorPlatform::Macos,
        &[],
        None,
        Some("target wol disabled".to_string()),
    )));
    let dec_wol_err: ServiceResponse =
        serde_json::from_str(&serde_json::to_string(&wol_err).unwrap()).unwrap();
    assert_eq!(dec_wol_err, wol_err);

    let mut map = HashMap::new();
    map.insert("604928235".to_string(), true);
    let snap = ServiceResponse::WolCapableSnapshot { devices: map };
    let dec_snap: ServiceResponse =
        serde_json::from_str(&serde_json::to_string(&snap).unwrap()).unwrap();
    assert_eq!(dec_snap, snap);

    let events = ServiceResponse::DeviceWolEvents {
        events: vec![DeviceWolCapabilityEvent {
            device_id: "604928235".to_string(),
            online: false,
            wol_capable: true,
        }],
    };
    let dec_events: ServiceResponse =
        serde_json::from_str(&serde_json::to_string(&events).unwrap()).unwrap();
    assert_eq!(dec_events, events);
}

#[test]
fn p2p_udp_port_lease_ipc_messages_roundtrip() {
    let reqs = [
        ServiceRequest::AcquireP2pUdpPort {
            port: 54321,
            lease_ttl_ms: 30_000,
        },
        ServiceRequest::RenewP2pUdpPort {
            lease_id: 7,
            lease_ttl_ms: 30_000,
        },
        ServiceRequest::ReleaseP2pUdpPort { lease_id: 7 },
    ];
    for req in reqs {
        let encoded = serde_json::to_string(&req).unwrap();
        let decoded: ServiceRequest = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, req);
    }

    let resp = ServiceResponse::P2pUdpPortLease { lease_id: 7 };
    let dec_resp: ServiceResponse =
        serde_json::from_str(&serde_json::to_string(&resp).unwrap()).unwrap();
    assert_eq!(dec_resp, resp);
}

#[test]
fn exit_for_upgrade_takeover_roundtrips_distinct_from_restart_for_upgrade() {
    let takeover_json = serde_json::to_string(&ServiceRequest::ExitForUpgradeTakeover).unwrap();
    let restart_json = serde_json::to_string(&ServiceRequest::RestartForUpgrade).unwrap();
    assert_ne!(takeover_json, restart_json);
    assert_eq!(
        serde_json::from_str::<ServiceRequest>(&takeover_json).unwrap(),
        ServiceRequest::ExitForUpgradeTakeover
    );
    assert_eq!(
        serde_json::from_str::<ServiceRequest>(&restart_json).unwrap(),
        ServiceRequest::RestartForUpgrade
    );
}

#[test]
fn disconnect_controllers_and_show_controlled_panel_roundtrip() {
    let reqs = [
        ServiceRequest::DisconnectControllers { session_id: None },
        ServiceRequest::DisconnectControllers {
            session_id: Some("sess-42".to_string()),
        },
        ServiceRequest::ShowControlledPanel,
    ];
    for req in reqs {
        let encoded = serde_json::to_string(&req).unwrap();
        let decoded: ServiceRequest = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, req);
    }

    // 缺少 session_id 字段的 JSON 也应默认反序列化为 None。
    let legacy_disc: ServiceRequest =
        serde_json::from_str(r#"{"op":"disconnect_controllers"}"#).unwrap();
    assert_eq!(
        legacy_disc,
        ServiceRequest::DisconnectControllers { session_id: None }
    );

    for resp in [
        ServiceResponse::ControllersDisconnected { disconnected: true },
        ServiceResponse::ControllersDisconnected {
            disconnected: false,
        },
    ] {
        let encoded = serde_json::to_string(&resp).unwrap();
        let decoded: ServiceResponse = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, resp);
    }
}

#[test]
fn agent_snapshot_active_controllers_defaults_empty_and_roundtrips() {
    let ctrl = rc_client_core::host_bridge::ActiveControllerSession {
        session_id: "sess-1".to_string(),
        controller_device_id: "123456789".to_string(),
        controller_device_name: "Alice MacBook Pro".to_string(),
        controller_os: "macos".to_string(),
        is_owner: true,
        mode: "remote_control".to_string(),
        connected_at_ms: 1_760_000_000_000,
    };
    let snap = AgentSnapshot {
        enabled: true,
        allow_assist_file_transfer: true,
        host_running: true,
        listen_addr: Some("0.0.0.0:9901".to_string()),
        display_addr: Some("192.168.1.10:9901".to_string()),
        password: "ABCD2345".to_string(),
        custom_password: false,
        backend: "sck+videotoolbox".to_string(),
        connected_peer: Some("Alice MacBook Pro".to_string()),
        pending_approval: None,
        device_id: Some("604928235".to_string()),
        signal_online: true,
        session_type: ServiceSessionType::Aqua,
        degraded_permissions: false,
        permissions: PermissionSnapshot::from_flags(true, true, true, true, None),
        upnp_status: None,
        active_controllers: vec![ctrl.clone()],
    };

    let mut legacy_val = serde_json::to_value(&snap).unwrap();
    let obj = legacy_val.as_object_mut().unwrap();
    assert!(obj.remove("activeControllers").is_some());
    let legacy: AgentSnapshot = serde_json::from_value(legacy_val).unwrap();
    assert!(
        legacy.active_controllers.is_empty(),
        "旧快照缺少 activeControllers 时必须默认为空向量"
    );

    let encoded = serde_json::to_string(&snap).unwrap();
    let decoded: AgentSnapshot = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded.active_controllers, vec![ctrl]);
}

#[test]
fn peer_uid_authorization_enforces_strict_isolation() {
    // 独立/用户态模式：仅放行相同 UID。
    assert!(is_peer_uid_authorized(501, 501, false, None));
    assert!(!is_peer_uid_authorized(502, 501, false, None));
    assert!(!is_peer_uid_authorized(0, 501, false, None));

    // 系统托管模式：仅放行 root (0) 与绑定的唯一桌面用户 U，拒绝其他同机用户 V。
    assert!(is_peer_uid_authorized(0, 0, true, Some(501)));
    assert!(is_peer_uid_authorized(501, 0, true, Some(501)));
    assert!(is_peer_uid_authorized(0, 501, true, Some(501)));
    assert!(is_peer_uid_authorized(501, 501, true, Some(501)));
    assert!(!is_peer_uid_authorized(502, 0, true, Some(501)));
    assert!(!is_peer_uid_authorized(502, 501, true, Some(501)));

    // 绑定用户未知或非法（0）时 fail-closed，仅放行 root。
    assert!(is_peer_uid_authorized(0, 0, true, None));
    assert!(!is_peer_uid_authorized(501, 0, true, None));
    assert!(!is_peer_uid_authorized(501, 0, true, Some(0)));
}

#[cfg(unix)]
#[test]
fn ipc_secret_and_socket_enforce_0600_0700_and_refuse_symlink_secret() {
    use rand::rngs::OsRng;
    use rand::RngCore;
    use std::os::unix::fs::PermissionsExt;

    let mut b = [0u8; 8];
    OsRng.fill_bytes(&mut b);
    let root = std::env::temp_dir().join(format!("rc-ui-ipc-sec-{}", encode_hex_lower(&b)));
    let run_dir = root.join("run");
    let secret_path = run_dir.join("ipc.secret");
    let sock_path = run_dir.join("agent.sock");

    let secret = read_or_create_ipc_secret(&secret_path).unwrap();
    let dir_mode = std::fs::symlink_metadata(&run_dir)
        .unwrap()
        .permissions()
        .mode()
        & 0o7777;
    let secret_mode = std::fs::symlink_metadata(&secret_path)
        .unwrap()
        .permissions()
        .mode()
        & 0o7777;
    assert_eq!(dir_mode, 0o700);
    assert_eq!(secret_mode, 0o600);

    let mut srv = IpcServer::bind(sock_path.clone(), secret.clone(), |_| ServiceResponse::Ok)
        .expect("atomic bind must succeed");
    let sock_mode = std::fs::symlink_metadata(&sock_path)
        .unwrap()
        .permissions()
        .mode()
        & 0o7777;
    assert_eq!(sock_mode, 0o600);
    let resp = IpcClient::call(
        &sock_path,
        &secret_path,
        ServiceRequest::Ping,
        std::time::Duration::from_secs(2),
    )
    .unwrap();
    assert_eq!(resp, ServiceResponse::Ok);
    srv.stop();

    // 将 ipc.secret 替换为指向外部文件的符号链接：read_ipc_secret 必须拒绝读取。
    let fake_target = root.join("external-secret.txt");
    std::fs::write(&fake_target, format!("{secret}\n")).unwrap();
    std::fs::remove_file(&secret_path).unwrap();
    std::os::unix::fs::symlink(&fake_target, &secret_path).unwrap();
    assert!(
        read_ipc_secret(&secret_path).is_err(),
        "read_ipc_secret 必须拒绝符号链接"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn bind_exclusive_rejects_live_listener_takes_over_stale_socket_and_tracks_inode() {
    use rand::rngs::OsRng;
    use rand::RngCore;
    use std::os::unix::net::UnixListener;
    use std::time::Duration;

    let mut b = [0u8; 8];
    OsRng.fill_bytes(&mut b);
    let root = std::env::temp_dir().join(format!("rc-ui-ipc-excl-{}", encode_hex_lower(&b)));
    let run_dir = root.join("run");
    std::fs::create_dir_all(&run_dir).unwrap();
    let secret_path = run_dir.join("ipc.secret");
    let sock_path = run_dir.join("daemon.sock");
    let secret = read_or_create_ipc_secret(&secret_path).unwrap();

    // 1) 无人监听的残留死 socket（模拟异常强杀遗留）：is_unix_socket_listening 为 false，bind_exclusive 须成功接管。
    {
        let dead_listener = UnixListener::bind(&sock_path).unwrap();
        drop(dead_listener);
    }
    assert!(sock_path.exists());
    assert!(!is_unix_socket_listening(&sock_path));

    let mut primary = IpcServer::bind_exclusive(sock_path.clone(), secret.clone(), |_| {
        ServiceResponse::Pong {
            pid: 101,
            session_type: ServiceSessionType::Standalone,
            binary_sha256: None,
            app_version: None,
        }
    })
    .expect("bind_exclusive must take over stale socket");
    assert!(is_unix_socket_listening(&sock_path));
    assert!(primary.is_socket_inode_intact());

    // 2) 符号链接指向存活 socket：is_unix_socket_listening 绝不跟随符号链接。
    let link_sock = run_dir.join("link.sock");
    std::os::unix::fs::symlink(&sock_path, &link_sock).unwrap();
    assert!(!is_unix_socket_listening(&link_sock));

    // 3) 已有存活监听者时，二次 bind_exclusive 必须拒绝覆盖，且原监听者保持完好响应。
    let err = IpcServer::bind_exclusive(sock_path.clone(), secret.clone(), |_| ServiceResponse::Ok)
        .err()
        .expect("bind_exclusive must reject overwriting a live listener");
    assert!(
        err.contains("已有活跃的本地服务正在监听"),
        "unexpected error: {err}"
    );
    assert!(primary.is_socket_inode_intact());
    let pong = IpcClient::call(
        &sock_path,
        &secret_path,
        ServiceRequest::Ping,
        Duration::from_secs(2),
    )
    .unwrap();
    assert_eq!(
        pong,
        ServiceResponse::Pong {
            pid: 101,
            session_type: ServiceSessionType::Standalone,
            binary_sha256: None,
            app_version: None,
        }
    );

    // 4) 当磁盘 socket 被外部覆盖为其他文件或删除时，is_socket_inode_intact 必须感知为 false。
    std::fs::remove_file(&sock_path).unwrap();
    assert!(!primary.is_socket_inode_intact());
    assert!(!is_unix_socket_listening(&sock_path));

    primary.stop();
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn ipc_server_poll_handles_burst_connections_and_idempotent_fast_stop() {
    use rand::rngs::OsRng;
    use rand::RngCore;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    let mut b = [0u8; 8];
    OsRng.fill_bytes(&mut b);
    let root = std::env::temp_dir().join(format!("rc-ui-ipc-poll-{}", encode_hex_lower(&b)));
    std::fs::create_dir_all(&root).unwrap();
    let sock = root.join("run/agent.sock");
    let secret_path = root.join("run/ipc.secret");
    let secret = read_or_create_ipc_secret(&secret_path).unwrap();

    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);
    let mut server = IpcServer::bind_exclusive(sock.clone(), secret, move |req| match req {
        ServiceRequest::Ping => {
            hits_srv.fetch_add(1, Ordering::AcqRel);
            ServiceResponse::Pong {
                pid: 77,
                session_type: ServiceSessionType::Aqua,
                binary_sha256: None,
                app_version: None,
            }
        }
        _ => ServiceResponse::Ok,
    })
    .unwrap();

    // 突发 8 路并发连接：poll(2) + 内层排空循环必须全部零丢失响应。
    let mut clients = Vec::new();
    for _ in 0..8 {
        let s = sock.clone();
        let sp = secret_path.clone();
        clients.push(std::thread::spawn(move || {
            IpcClient::call(&s, &sp, ServiceRequest::Ping, Duration::from_secs(2)).unwrap()
        }));
    }
    for jh in clients {
        assert!(matches!(
            jh.join().unwrap(),
            ServiceResponse::Pong { pid: 77, .. }
        ));
    }
    assert_eq!(hits.load(Ordering::Acquire), 8);

    // 唤醒管道触发停机必须远快于 5s poll 超时，且二次 stop() + Drop 幂等安全。
    let stop_begin = Instant::now();
    server.stop();
    assert!(
        stop_begin.elapsed() < Duration::from_secs(1),
        "wake pipe 必须立刻唤醒 poll 线程退出，实际耗时 {:?}",
        stop_begin.elapsed()
    );
    server.stop();
    drop(server);

    assert!(!sock.exists());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn c2_debug_redacts_secrets_in_service_ipc_types() {
    let snap = AgentSnapshot {
        enabled: true,
        allow_assist_file_transfer: true,
        host_running: true,
        listen_addr: None,
        display_addr: None,
        password: "SENTINEL_AGENT_SNAP_PW".to_string(),
        custom_password: true,
        backend: "sck+videotoolbox".to_string(),
        connected_peer: None,
        pending_approval: None,
        device_id: Some("604928235".to_string()),
        signal_online: true,
        session_type: ServiceSessionType::Aqua,
        degraded_permissions: false,
        permissions: PermissionSnapshot::from_flags(true, true, true, true, None),
        upnp_status: None,
        active_controllers: Vec::new(),
    };
    let s_snap = format!("{snap:?}");
    assert!(s_snap.contains("[REDACTED]"));
    assert!(!s_snap.contains("SENTINEL_AGENT_SNAP_PW"));

    let req_pw = ServiceRequest::SetPassword {
        password: Some("SENTINEL_IPC_SET_PW".to_string()),
    };
    let s_req_pw = format!("{req_pw:?}");
    assert!(s_req_pw.contains("[REDACTED]"));
    assert!(!s_req_pw.contains("SENTINEL_IPC_SET_PW"));

    let req_tok = ServiceRequest::EnsureAccessToken {
        failed_token: Some("SENTINEL_FAILED_JWT".to_string()),
    };
    let s_req_tok = format!("{req_tok:?}");
    assert!(s_req_tok.contains("[REDACTED]"));
    assert!(!s_req_tok.contains("SENTINEL_FAILED_JWT"));

    let resp_pw = ServiceResponse::PasswordChanged {
        password: "SENTINEL_RESP_PW".to_string(),
        custom_password: true,
    };
    let s_resp_pw = format!("{resp_pw:?}");
    assert!(s_resp_pw.contains("[REDACTED]"));
    assert!(!s_resp_pw.contains("SENTINEL_RESP_PW"));

    let resp_auth = ServiceResponse::AuthSession(Box::new(crate::auth_client::StoredAuthSession {
        access_token: "SENTINEL_ACCESS_TOKEN".to_string(),
        refresh_token: "SENTINEL_REFRESH_TOKEN".to_string(),
        access_expires_at_unix_sec: 1_900_000_000,
        user_id: "uid-1".to_string(),
        email: "u@example.com".to_string(),
        display_name: "U".to_string(),
        role: "user".to_string(),
        must_change_password: false,
        server_host: "example.com".to_string(),
        api_port: 21118,
    }));
    let s_resp_auth = format!("{resp_auth:?}");
    assert!(s_resp_auth.contains("[REDACTED]"));
    assert!(!s_resp_auth.contains("SENTINEL_ACCESS_TOKEN"));
    assert!(!s_resp_auth.contains("SENTINEL_REFRESH_TOKEN"));

    let env = IpcEnvelope {
        secret: "SENTINEL_IPC_SECRET".to_string(),
        req: req_pw,
    };
    let s_env = format!("{env:?}");
    assert!(s_env.contains("[REDACTED]"));
    assert!(!s_env.contains("SENTINEL_IPC_SECRET"));
    assert!(!s_env.contains("SENTINEL_IPC_SET_PW"));
}
