#![cfg(unix)]
#![deny(unsafe_code)]

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rc_ui::net_iface::LocalInterface;
use rc_ui::service_ipc::{
    read_or_create_ipc_secret, AgentIpcSignalingProxy, IpcClient, IpcServer, ServiceRequest,
    ServiceResponse,
};
use rc_ui::session_bridge::SessionSignalingProxy;
use rc_ui::signal_client::{ConnectGrant, TcpPunchCoordIncoming};
use rc_ui::tcp_p2p::TcpProbeOutcome;

fn unique_test_dir(tag: &str) -> std::path::PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos();
    let dir = std::path::PathBuf::from(format!(
        "/tmp/rc-sp-{tag}-{}-{nanos:09}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

#[test]
fn service_ipc_preserves_outbound_interface_and_drives_signaling_proxy_end_to_end() {
    let dir = unique_test_dir("e2e");
    let sock = dir.join("agent.sock");
    let secret_path = dir.join("ipc.secret");
    let secret = read_or_create_ipc_secret(&secret_path).expect("create ipc secret");

    type CancelRecordList = Arc<Mutex<Vec<(String, Option<String>)>>>;
    let recorded_cancels: CancelRecordList = Arc::new(Mutex::new(Vec::new()));
    let recorded_modes: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let cancels_srv = Arc::clone(&recorded_cancels);
    let modes_srv = Arc::clone(&recorded_modes);

    let expected_iface = LocalInterface {
        name: "en0".to_string(),
        index: Some(4),
        ipv4: Some(Ipv4Addr::new(192, 168, 1, 88)),
        ipv6: None,
    };
    let iface_srv = expected_iface.clone();

    let server = IpcServer::bind(sock.clone(), secret, move |req| match req {
        ServiceRequest::GetSignalProxyActive => ServiceResponse::SignalProxyActive { active: true },
        ServiceRequest::ProbeTcpExternalAddr { outbound_iface, .. } => {
            assert_eq!(outbound_iface.as_ref(), Some(&iface_srv));
            ServiceResponse::TcpProbeResult {
                outcome: Some(TcpProbeOutcome {
                    local_tcp_port: 45123,
                    observed_tcp_addr: SocketAddr::new(
                        IpAddr::V4(Ipv4Addr::new(203, 0, 113, 25)),
                        45123,
                    ),
                    secondary_observed_tcp_addr: None,
                    rtt_ms: 9,
                }),
                error: None,
            }
        }
        ServiceRequest::ExchangeTcpPunchCoord {
            target_id,
            session_id,
            nonce,
            ..
        } => ServiceResponse::TcpPunchCoord(Box::new(TcpPunchCoordIncoming {
            session_id,
            role: "client".to_string(),
            peer_id: target_id,
            peer_public_tcp_addrs: vec!["198.51.100.7:41000".to_string()],
            peer_lan_tcp_addrs: vec!["192.168.1.99:41000".to_string()],
            punch_secret: "0123456789abcdef0123456789abcdef".to_string(),
            start_after_ms: Some(30),
            nonce,
            received_at: Instant::now(),
        })),
        ServiceRequest::RequestConnect {
            target_id,
            connection_mode,
            ..
        } => {
            modes_srv.lock().unwrap().push(connection_mode);
            ServiceResponse::from_connect_grant(ConnectGrant {
                session_id: "sess-proxy-renew".to_string(),
                target_id,
                relay_addr: "127.0.0.1:21117".to_string(),
                relay_token: "fresh-tok".to_string(),
                local_udp_outbound_interface: Some(iface_srv.clone()),
                ..ConnectGrant::default()
            })
        }
        ServiceRequest::CancelConnect {
            session_id,
            target_id,
        } => {
            cancels_srv.lock().unwrap().push((session_id, target_id));
            ServiceResponse::Ok
        }
        ServiceRequest::LookupLanAddrs { target_device_id } => ServiceResponse::LanAddrs {
            addrs: vec![format!("192.168.1.{}:9901", target_device_id.len())],
        },
        other => ServiceResponse::Error {
            message: format!("unexpected req: {other:?}"),
        },
    })
    .expect("bind ipc server");

    let proxy = AgentIpcSignalingProxy::with_paths(sock.clone(), secret_path.clone());

    // 0. LookupLanAddrs 跨进程序列化往返
    let lan_resp = IpcClient::call(
        &sock,
        &secret_path,
        ServiceRequest::LookupLanAddrs {
            target_device_id: "123456789".to_string(),
        },
        Duration::from_secs(1),
    )
    .expect("lookup_lan_addrs via IPC must succeed");
    assert_eq!(
        lan_resp,
        ServiceResponse::LanAddrs {
            addrs: vec!["192.168.1.9:9901".to_string()],
        }
    );

    // 1. is_proxy_active
    assert!(proxy.is_proxy_active());

    // 2. probe_tcp_external_addr 传递 outbound_iface 并还原 TcpProbeOutcome
    let cancel = AtomicBool::new(false);
    let probe = proxy
        .probe_tcp_external_addr(Some(&expected_iface), Duration::from_secs(1), &cancel)
        .expect("probe via IPC must succeed");
    assert_eq!(probe.local_tcp_port, 45123);
    assert_eq!(probe.rtt_ms, 9);

    // 3. exchange_tcp_punch_coord
    let coord = proxy
        .exchange_tcp_punch_coord(
            "123456789",
            "sid-1",
            vec!["203.0.113.25:45123".to_string()],
            vec!["192.168.1.88:45123".to_string()],
            Some("a-nonce"),
            Duration::from_secs(1),
            &cancel,
        )
        .expect("exchange coord via IPC must succeed");
    assert_eq!(coord.session_id, "sid-1");
    assert_eq!(coord.peer_id, "123456789");
    assert_eq!(coord.nonce.as_deref(), Some("a-nonce"));

    // 4. request_relay 还原 #[serde(skip)] 的 local_udp_outbound_interface 并透传 connection_mode
    let grant = proxy
        .request_relay("123456789", Duration::from_secs(2))
        .expect("request_relay via IPC must succeed");
    assert_eq!(grant.session_id, "sess-proxy-renew");
    assert_eq!(grant.local_udp_outbound_interface, Some(expected_iface));
    assert_eq!(
        recorded_modes.lock().unwrap().as_slice(),
        &[Some("tcp_relay".to_string())]
    );

    // 5. send_connect_cancel 非阻塞送达服务端
    proxy.send_connect_cancel("sid-cancel", Some("123456789".to_string()));
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if !recorded_cancels.lock().unwrap().is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        recorded_cancels.lock().unwrap().as_slice(),
        &[("sid-cancel".to_string(), Some("123456789".to_string()))]
    );

    // 6. cancel 置位立即短路
    cancel.store(true, Ordering::Release);
    assert!(proxy
        .probe_tcp_external_addr(None, Duration::from_secs(1), &cancel)
        .is_err());
    assert!(proxy
        .exchange_tcp_punch_coord(
            "123456789",
            "sid-2",
            vec![],
            vec![],
            None,
            Duration::from_secs(1),
            &cancel,
        )
        .is_err());

    drop(server);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn mid_flight_cancel_returns_promptly_without_head_of_line_blocking() {
    let dir = unique_test_dir("cancel");
    let sock = dir.join("agent.sock");
    let secret_path = dir.join("ipc.secret");
    let secret = read_or_create_ipc_secret(&secret_path).expect("create ipc secret");

    let server_entered = Arc::new(AtomicBool::new(false));
    let release_server = Arc::new(AtomicBool::new(false));
    let entered_srv = Arc::clone(&server_entered);
    let release_srv = Arc::clone(&release_server);

    let server = IpcServer::bind(sock.clone(), secret, move |req| match req {
        ServiceRequest::GetSignalProxyActive => ServiceResponse::SignalProxyActive { active: true },
        ServiceRequest::ExchangeTcpPunchCoord { .. } => {
            entered_srv.store(true, Ordering::Release);
            let deadline = Instant::now() + Duration::from_secs(3);
            while !release_srv.load(Ordering::Acquire) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            ServiceResponse::Error {
                message: "slow coord finished".to_string(),
            }
        }
        other => ServiceResponse::Error {
            message: format!("unexpected req: {other:?}"),
        },
    })
    .expect("bind ipc server");

    let proxy = AgentIpcSignalingProxy::with_paths(sock, secret_path);
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_bg = Arc::clone(&cancel);
    let proxy_bg = proxy.clone();

    let slow_handle = std::thread::spawn(move || {
        let started = Instant::now();
        let res = proxy_bg.exchange_tcp_punch_coord(
            "123456789",
            "sid-slow",
            vec![],
            vec![],
            None,
            Duration::from_secs(3),
            &cancel_bg,
        );
        (res, started.elapsed())
    });

    // 等服务端真正进入慢请求处理分支。
    let wait_deadline = Instant::now() + Duration::from_secs(2);
    while !server_entered.load(Ordering::Acquire) && Instant::now() < wait_deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        server_entered.load(Ordering::Acquire),
        "server must enter ExchangeTcpPunchCoord"
    );

    // 并发短请求绝不被慢请求队头阻塞。
    let fast_start = Instant::now();
    assert!(proxy.is_proxy_active());
    assert!(
        fast_start.elapsed() < Duration::from_millis(250),
        "concurrent GetSignalProxyActive must not suffer head-of-line blocking"
    );

    // 运行中取消：客户端应在 < 300ms 内退出（远小于服务端 3s 阻塞）。
    let cancel_start = Instant::now();
    cancel.store(true, Ordering::Release);
    let (res, _total_elapsed) = slow_handle.join().expect("join slow thread");
    let cancel_latency = cancel_start.elapsed();
    assert!(res.is_err(), "cancelled exchange_tcp_punch_coord must err");
    assert!(
        cancel_latency < Duration::from_millis(300),
        "mid-flight cancel took too long: {cancel_latency:?}"
    );

    release_server.store(true, Ordering::Release);
    drop(server);
    let _ = std::fs::remove_dir_all(&dir);
}
