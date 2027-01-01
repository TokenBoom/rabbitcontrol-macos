use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use rc_session::proto::ByeReason;
use rc_ui::app_prefs::AppPrefs;
use rc_ui::auth_client::AuthSessionManager;
use rc_ui::cert_manager::CertManager;
use rc_ui::host_bridge::{ActiveControllerSession, HostHandle, UiHostConfig};
use rc_ui::permissions;
use rc_ui::server_config::{ServerConfig, ServerConnectionState};
use rc_ui::service_ipc::{ServiceResponse, ServiceSessionType};
use rc_ui::signal_client::SignalClientHandle;

use crate::agent_state::{normalize_device_id_digits, AgentInner, HostTransitionPlan};
use crate::ipc_and_signal::{
    resolve_request_connect_timeout, should_restart_signal, SignalIdentityKey,
    DEFAULT_REQUEST_CONNECT_TIMEOUT_MS, MAX_EXTERNAL_P2P_PORT_LEASES,
};

fn sample_identity() -> SignalIdentityKey {
    SignalIdentityKey {
        authenticated: true,
        enabled: true,
        server_host: "example.com".to_string(),
        signal_port: 21116,
        relay_port: 21117,
        use_https: true,
        ca_cert_pem: Some("-----BEGIN CERTIFICATE-----\nA\n-----END CERTIFICATE-----".to_string()),
        ca_fingerprint_sha256: None,
        device_key: "dev-key".to_string(),
        user_id: Some("user-1".to_string()),
        device_pubkey_hex: "pub-1".to_string(),
    }
}

#[test]
fn should_restart_signal_preserves_healthy_connection_and_revives_error_state() {
    let key = sample_identity();
    assert!(!should_restart_signal(
        true,
        &key,
        &key,
        Some(ServerConnectionState::Connected)
    ));
    assert!(!should_restart_signal(
        true,
        &key,
        &key,
        Some(ServerConnectionState::Connecting)
    ));
    // 终态退出或错误态时，即便 identity 未变也必须触发重建复活。
    assert!(should_restart_signal(
        true,
        &key,
        &key,
        Some(ServerConnectionState::Error)
    ));
    assert!(should_restart_signal(true, &key, &key, None));
    assert!(should_restart_signal(
        false,
        &key,
        &key,
        Some(ServerConnectionState::Connected)
    ));
}

#[test]
fn signal_identity_key_detects_ca_cert_pem_change_without_fingerprint() {
    let prev = sample_identity();
    let mut next = prev.clone();
    next.ca_cert_pem =
        Some("-----BEGIN CERTIFICATE-----\nB\n-----END CERTIFICATE-----".to_string());
    assert!(should_restart_signal(
        true,
        &prev,
        &next,
        Some(ServerConnectionState::Connected)
    ));
}

#[test]
fn normalize_device_id_digits_strips_spaces_and_hyphens() {
    assert_eq!(normalize_device_id_digits("604 928 235"), "604928235");
    assert_eq!(normalize_device_id_digits("604-928-235"), "604928235");
    assert_eq!(normalize_device_id_digits("604928235"), "604928235");
}

#[test]
fn resolve_request_connect_timeout_defaults_and_passes_through() {
    assert_eq!(
        resolve_request_connect_timeout(0),
        Duration::from_millis(DEFAULT_REQUEST_CONNECT_TIMEOUT_MS)
    );
    assert_eq!(
        resolve_request_connect_timeout(5_000),
        Duration::from_millis(5_000)
    );
    assert_eq!(
        resolve_request_connect_timeout(12_000),
        Duration::from_millis(12_000)
    );
    assert_eq!(
        resolve_request_connect_timeout(200),
        Duration::from_millis(1_000)
    );
    assert_eq!(
        resolve_request_connect_timeout(60_000),
        Duration::from_millis(30_000)
    );
}

fn test_loopback_tls() -> (String, Arc<rustls::ServerConfig>) {
    use std::sync::OnceLock;

    use base64::engine::general_purpose::STANDARD as B64;
    use base64::Engine as _;
    use ring::rand::SystemRandom;
    use ring::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_ASN1_SIGNING};
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

    static CACHE: OnceLock<(String, Arc<rustls::ServerConfig>)> = OnceLock::new();
    CACHE
        .get_or_init(|| {
            const OID_EC_PUB: &[u8] = &[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x02, 0x01];
            const OID_P256: &[u8] = &[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x03, 0x01, 0x07];
            const OID_ECDSA_SHA256: &[u8] = &[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x04, 0x03, 0x02];
            const OID_CN: &[u8] = &[0x55, 0x04, 0x03];

            fn tlv(tag: u8, body: &[u8]) -> Vec<u8> {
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
            let seq = |b: &[u8]| tlv(0x30, b);
            let oid = |o: &[u8]| tlv(0x06, o);
            let bit_str = |b: &[u8]| {
                let mut v = Vec::with_capacity(b.len() + 1);
                v.push(0x00);
                v.extend_from_slice(b);
                tlv(0x03, &v)
            };
            let spki = |pub_bytes: &[u8]| {
                let alg = [oid(OID_EC_PUB), oid(OID_P256)].concat();
                seq(&[seq(&alg), bit_str(pub_bytes)].concat())
            };
            let cn_dn = |cn: &str| {
                let atv = [oid(OID_CN), tlv(0x0C, cn.as_bytes())].concat();
                seq(&tlv(0x31, &seq(&atv)))
            };
            let sign_cert = |ca_kp: &EcdsaKeyPair,
                             serial: u8,
                             issuer: &[u8],
                             subject: &[u8],
                             key: &[u8],
                             exts: &[u8]|
             -> Vec<u8> {
                let sig_alg = seq(&oid(OID_ECDSA_SHA256));
                let validity =
                    seq(&[tlv(0x17, b"250101000000Z"), tlv(0x17, b"350101000000Z")].concat());
                let mut tbs_body = Vec::new();
                tbs_body.extend_from_slice(&tlv(0xA0, &tlv(0x02, &[0x02])));
                tbs_body.extend_from_slice(&tlv(0x02, &[serial]));
                tbs_body.extend_from_slice(&sig_alg);
                tbs_body.extend_from_slice(issuer);
                tbs_body.extend_from_slice(&validity);
                tbs_body.extend_from_slice(subject);
                tbs_body.extend_from_slice(key);
                tbs_body.extend_from_slice(exts);
                let tbs = seq(&tbs_body);
                let sig = ca_kp.sign(&SystemRandom::new(), &tbs).unwrap();
                seq(&[tbs, sig_alg, bit_str(sig.as_ref())].concat())
            };

            let rng = SystemRandom::new();
            let ca_pk8 =
                EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng).unwrap();
            let ca_kp =
                EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, ca_pk8.as_ref(), &rng)
                    .unwrap();
            let ca_dn = cn_dn("rc-agent-test-ca");
            let ca_bc = [
                oid(&[0x55, 0x1D, 0x13]),
                tlv(0x01, &[0xFF]),
                tlv(0x04, &seq(&tlv(0x01, &[0xFF]))),
            ]
            .concat();
            let ca_ku = [
                oid(&[0x55, 0x1D, 0x0F]),
                tlv(0x01, &[0xFF]),
                tlv(0x04, &tlv(0x03, &[0x01, 0x86])),
            ]
            .concat();
            let ca_exts = tlv(0xA3, &seq(&[seq(&ca_bc), seq(&ca_ku)].concat()));
            let ca_der = sign_cert(
                &ca_kp,
                1,
                &ca_dn,
                &ca_dn,
                &spki(ca_kp.public_key().as_ref()),
                &ca_exts,
            );

            let srv_pk8 =
                EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng).unwrap();
            let srv_kp =
                EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, srv_pk8.as_ref(), &rng)
                    .unwrap();
            let srv_dn = cn_dn("127.0.0.1");
            let srv_bc = [oid(&[0x55, 0x1D, 0x13]), tlv(0x04, &seq(&[]))].concat();
            let srv_ku = [
                oid(&[0x55, 0x1D, 0x0F]),
                tlv(0x01, &[0xFF]),
                tlv(0x04, &tlv(0x03, &[0x05, 0xA0])),
            ]
            .concat();
            let srv_eku = [
                oid(&[0x55, 0x1D, 0x25]),
                tlv(
                    0x04,
                    &seq(&oid(&[0x2B, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x01])),
                ),
            ]
            .concat();
            let srv_san = [
                oid(&[0x55, 0x1D, 0x11]),
                tlv(0x04, &seq(&tlv(0x87, &[127, 0, 0, 1]))),
            ]
            .concat();
            let srv_exts = tlv(
                0xA3,
                &seq(&[seq(&srv_bc), seq(&srv_ku), seq(&srv_eku), seq(&srv_san)].concat()),
            );
            let srv_der = sign_cert(
                &ca_kp,
                2,
                &ca_dn,
                &srv_dn,
                &spki(srv_kp.public_key().as_ref()),
                &srv_exts,
            );

            let b64 = B64.encode(&ca_der);
            let mut ca_pem = String::from("-----BEGIN CERTIFICATE-----\n");
            for chunk in b64.as_bytes().chunks(64) {
                ca_pem.push_str(std::str::from_utf8(chunk).unwrap());
                ca_pem.push('\n');
            }
            ca_pem.push_str("-----END CERTIFICATE-----\n");

            #[allow(deprecated)]
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            let tls_cfg = rustls::ServerConfig::builder_with_provider(provider)
                .with_protocol_versions(&[&rustls::version::TLS13])
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(
                    vec![CertificateDer::from(srv_der)],
                    PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(srv_pk8.as_ref().to_vec())),
                )
                .unwrap();
            (ca_pem, Arc::new(tls_cfg))
        })
        .clone()
}

#[test]
fn start_signal_syncs_live_host_signal_client_on_start_replace_and_clear() {
    let base = std::env::temp_dir().join(format!(
        "rc-agent-signal-sync-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let certs_dir = base.join("certs");
    let auth_path = base.join("auth.json");
    std::fs::create_dir_all(&certs_dir).unwrap();

    let (ca_pem, _) = test_loopback_tls();
    let server_cfg = ServerConfig {
        enabled: true,
        server_host: "127.0.0.1".to_string(),
        signal_port: 1,
        relay_port: 21117,
        use_https: true,
        ca_cert_pem: Some(ca_pem),
        ..ServerConfig::default()
    };
    let cert_mgr = Arc::new(CertManager::load_or_init(certs_dir).unwrap());
    let auth = Arc::new(AuthSessionManager::new(
        server_cfg.clone(),
        auth_path,
        cert_mgr,
    ));
    let future_exp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        + 3600;
    auth.apply_external_session(rc_ui::auth_client::StoredAuthSession {
        user_id: "00000000-0000-0000-0000-000000000001".to_string(),
        email: "agent@example.com".to_string(),
        display_name: "Agent".to_string(),
        role: "user".to_string(),
        must_change_password: false,
        access_token: "tok-agent".to_string(),
        refresh_token: "ref-agent".to_string(),
        access_expires_at_unix_sec: future_exp,
        server_host: "127.0.0.1".to_string(),
        api_port: 21118,
    });

    let host = HostHandle::spawn(UiHostConfig {
        listen_addr: SocketAddr::from(([127, 0, 0, 1], 0)),
        prefer_hardware: false,
        require_approval: false,
        signal_client: None,
        ..UiHostConfig::default()
    })
    .expect("spawn test host");

    let sync_log = Arc::new(Mutex::new(Vec::new()));
    let mut inner = AgentInner {
        session_type: ServiceSessionType::Aqua,
        ipc_secret: "secret".to_string(),
        server_cfg,
        prefs: AppPrefs::default(),
        auth: Arc::new(RwLock::new(auth)),
        signal: None,
        lan: None,
        host: Some(host),
        allow_owner_control: true,
        pending_device_events: VecDeque::new(),
        pending_device_wol_events: VecDeque::new(),
        pending_control_state_events: VecDeque::new(),
        password: String::new(),
        custom_password: false,
        listen_addr: None,
        display_addr: None,
        backend: String::new(),
        connected_peer: None,
        pending_approval: None,
        active_controllers: Vec::new(),
        device_id: None,
        signal_online: false,
        permissions: permissions::check_permissions(),
        degraded_permissions: false,
        last_offline_disk_check: std::time::Instant::now(),
        last_cert_sync_check: std::time::Instant::now(),
        loaded_cert_serial: None,
        last_host_retry_at: None,
        state_epoch: 0,
        auth_epoch: 0,
        assist_toggle_seq: 0,
        active_spawn_cancel: None,
        tray_dirty: false,
        event_waker: None,
        p2p_port_leases: HashMap::new(),
        next_p2p_lease_id: 1,
        signal_sync_log: Some(Arc::clone(&sync_log)),
        mtls_build_count: 0,
        power: crate::power_ctrl::AgentPowerState::default(),
    };

    // 1) 后启动信令：应向已存在的 HostHandle 同步 Some(ptr1)。
    let old1 = inner.start_signal(None, "test-host".to_string(), Vec::new());
    assert!(old1.is_none());
    let ptr1 = Arc::as_ptr(inner.signal.as_ref().expect("signal spawned")) as usize;

    // 2) 替换信令：应向 HostHandle 同步新的 Some(ptr2)。
    let old2 = inner.start_signal(None, "test-host".to_string(), Vec::new());
    assert!(old2.is_some());
    let ptr2 = Arc::as_ptr(inner.signal.as_ref().expect("signal replaced")) as usize;
    assert_ne!(ptr1, ptr2);

    // 3) 停用/未认证清空信令：应向 HostHandle 同步 None。
    inner.server_cfg.enabled = false;
    let old3 = inner.start_signal(None, "test-host".to_string(), Vec::new());
    assert!(old3.is_some());
    assert!(inner.signal.is_none());

    let recorded = sync_log.lock().unwrap().clone();
    assert_eq!(recorded, vec![Some(ptr1), Some(ptr2), None]);

    drop(old2);
    drop(old3);
    let retired = inner.take_all_handles();
    retired.stop_all(ByeReason::Normal);
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn p2p_port_lease_lifecycle_rejects_invalid_enforces_cap_renews_releases_and_expires() {
    use std::io::{Read, Write};
    use std::net::{TcpListener, UdpSocket};

    let base = std::env::temp_dir().join(format!(
        "rc-agent-p2p-lease-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let certs_dir = base.join("certs");
    let auth_path = base.join("auth.json");
    std::fs::create_dir_all(&certs_dir).unwrap();

    // 启动本地 TLS 1.3 TCP/UDP 模拟信令服，使 SignalClientHandle 注册真实 UdpProbeSlot 并秒完成初始探测。
    let (ca_pem, tls_cfg) = test_loopback_tls();
    let udp_sink = UdpSocket::bind("127.0.0.1:0").expect("bind mock udp probe");
    let udp_probe_port = udp_sink.local_addr().unwrap().port();
    let udp_stop = Arc::new(AtomicBool::new(false));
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
                    resp[6..10].copy_from_slice(&[203, 0, 113, 10]);
                    resp[10..12].copy_from_slice(&from.port().to_be_bytes());
                    resp[12..20].copy_from_slice(&buf[14..22]);
                    let _ = udp_sink.send_to(&resp, from);
                }
            }
        }
    });
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock tcp signal");
    let tcp_port = listener.local_addr().unwrap().port();
    let srv_stop = Arc::new(AtomicBool::new(false));
    let srv_stop_c = Arc::clone(&srv_stop);
    let srv_jh = std::thread::spawn(move || {
        let _ = listener.set_nonblocking(true);
        while !srv_stop_c.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((tcp, _)) => {
                    let _ = tcp.set_nonblocking(false);
                    let _ = tcp.set_read_timeout(Some(Duration::from_secs(5)));
                    let _ = tcp.set_write_timeout(Some(Duration::from_secs(5)));
                    let conn = rustls::ServerConnection::new(Arc::clone(&tls_cfg)).unwrap();
                    let mut stream = rustls::StreamOwned::new(conn, tcp);
                    let mut len_buf = [0u8; 4];
                    if stream.read_exact(&mut len_buf).is_ok() {
                        let len = u32::from_be_bytes(len_buf) as usize;
                        let mut body = vec![0u8; len];
                        if stream.read_exact(&mut body).is_ok() {
                            let ack = serde_json::to_vec(&serde_json::json!({
                                "type": "registered",
                                "device_id": "100000001",
                                "formatted_id": "100 000 001",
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

    let server_cfg = ServerConfig {
        enabled: true,
        server_host: "127.0.0.1".to_string(),
        signal_port: tcp_port,
        relay_port: 21117,
        use_https: true,
        ca_cert_pem: Some(ca_pem),
        ..ServerConfig::default()
    };
    let cert_mgr = Arc::new(CertManager::load_or_init(certs_dir).unwrap());
    let auth = Arc::new(AuthSessionManager::new(
        server_cfg.clone(),
        auth_path,
        cert_mgr,
    ));
    let mut inner = AgentInner {
        session_type: ServiceSessionType::Aqua,
        ipc_secret: "secret".to_string(),
        server_cfg: server_cfg.clone(),
        prefs: AppPrefs::default(),
        auth: Arc::new(RwLock::new(auth)),
        signal: None,
        lan: None,
        host: None,
        allow_owner_control: true,
        pending_device_events: VecDeque::new(),
        pending_device_wol_events: VecDeque::new(),
        pending_control_state_events: VecDeque::new(),
        password: String::new(),
        custom_password: false,
        listen_addr: None,
        display_addr: None,
        backend: String::new(),
        connected_peer: None,
        pending_approval: None,
        active_controllers: Vec::new(),
        device_id: None,
        signal_online: false,
        permissions: permissions::check_permissions(),
        degraded_permissions: false,
        last_offline_disk_check: std::time::Instant::now(),
        last_cert_sync_check: std::time::Instant::now(),
        loaded_cert_serial: None,
        last_host_retry_at: None,
        state_epoch: 0,
        auth_epoch: 0,
        assist_toggle_seq: 0,
        active_spawn_cancel: None,
        tray_dirty: false,
        event_waker: None,
        p2p_port_leases: HashMap::new(),
        next_p2p_lease_id: 1,
        signal_sync_log: None,
        mtls_build_count: 0,
        power: crate::power_ctrl::AgentPowerState::default(),
    };

    let mut sig = SignalClientHandle::spawn(server_cfg, "agent-lease-test".into(), Vec::new());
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

    // 0) port=0 与未持有端口应拒绝
    assert!(matches!(
        inner.acquire_p2p_port_lease(0, 30_000),
        ServiceResponse::Error { .. }
    ));
    let unheld_port = probe_port.checked_add(1).unwrap_or(probe_port - 1);
    assert!(matches!(
        inner.acquire_p2p_port_lease(unheld_port, 30_000),
        ServiceResponse::Error { .. }
    ));

    // 1) 持槽位期间外部绑定应失败，Acquire 后可绑定且可续期
    assert!(UdpSocket::bind(("0.0.0.0", probe_port)).is_err());
    let lease_id = match inner.acquire_p2p_port_lease(probe_port, 1_000) {
        ServiceResponse::P2pUdpPortLease { lease_id } => lease_id,
        other => panic!("unexpected acquire response: {other:?}"),
    };
    assert_eq!(inner.p2p_port_leases[&lease_id].port, probe_port);
    // TTL 下限应被夹紧至 5_000ms
    assert!(
        inner.p2p_port_leases[&lease_id].expires_at
            >= Instant::now() + Duration::from_millis(4_500)
    );
    {
        let rebound = UdpSocket::bind(("0.0.0.0", probe_port))
            .expect("port must be bindable while lease is active");
        drop(rebound);
    }

    // Renew 应延后 expires_at，无效 lease_id 应返回 Error
    let prev_exp = inner.p2p_port_leases[&lease_id].expires_at;
    std::thread::sleep(Duration::from_millis(15));
    assert_eq!(
        inner.renew_p2p_port_lease(lease_id, 60_000),
        ServiceResponse::Ok
    );
    assert!(inner.p2p_port_leases[&lease_id].expires_at > prev_exp);
    assert!(matches!(
        inner.renew_p2p_port_lease(999_999, 30_000),
        ServiceResponse::Error { .. }
    ));

    // Release 应立即恢复 UdpProbeSlot 占用
    assert_eq!(inner.release_p2p_port_lease(lease_id), ServiceResponse::Ok);
    assert!(UdpSocket::bind(("0.0.0.0", probe_port)).is_err());

    // 2) 容量上限 MAX_EXTERNAL_P2P_PORT_LEASES = 16 与过期自动清理恢复
    let mut cap_ids = Vec::new();
    for _ in 0..MAX_EXTERNAL_P2P_PORT_LEASES {
        match inner.acquire_p2p_port_lease(probe_port, 30_000) {
            ServiceResponse::P2pUdpPortLease { lease_id } => cap_ids.push(lease_id),
            other => panic!("expected lease up to cap, got {other:?}"),
        }
    }
    assert!(matches!(
        inner.acquire_p2p_port_lease(probe_port, 30_000),
        ServiceResponse::Error { .. }
    ));
    assert!(UdpSocket::bind(("0.0.0.0", probe_port)).is_ok());

    // 将全部租约设为已过期并调用 pump_events() 验证自动清理并恢复槽位
    let expired_at = Instant::now() - Duration::from_millis(10);
    for lease in inner.p2p_port_leases.values_mut() {
        lease.expires_at = expired_at;
    }
    let _ = inner.pump_events(Instant::now(), false);
    assert!(inner.p2p_port_leases.is_empty());
    assert!(UdpSocket::bind(("0.0.0.0", probe_port)).is_err());

    srv_stop.store(true, Ordering::Release);
    udp_stop.store(true, Ordering::Release);
    sig.stop();
    let _ = srv_jh.join();
    let _ = udp_jh.join();
    let retired = inner.take_all_handles();
    retired.stop_all(ByeReason::Normal);
    let _ = std::fs::remove_dir_all(&base);
}

fn try_ensure_host_state_with_permissions(
    inner: &mut AgentInner,
    perms: permissions::PermissionSnapshot,
) -> Result<Option<HostHandle>, String> {
    match inner.prepare_host_transition(perms, false) {
        HostTransitionPlan::Retired(old) => Ok(old),
        HostTransitionPlan::Updated => Ok(None),
        HostTransitionPlan::NeedSpawn {
            cfg,
            epoch,
            cancel_flag,
            cert_serial,
        } => {
            let res = HostHandle::spawn_cancelable(cfg, Some(cancel_flag));
            let outcome = inner.commit_spawned_host(res, epoch, cert_serial, false);
            if let Some(mut r) = outcome.retired {
                r.stop();
            }
            outcome.result.map(|()| None)
        }
    }
}

#[test]
fn try_ensure_host_state_clears_active_controllers_on_degraded_permissions_and_logout() {
    let base = std::env::temp_dir().join(format!(
        "rc-agent-clear-ctrl-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let certs_dir = base.join("certs");
    let auth_path = base.join("auth.json");
    std::fs::create_dir_all(&certs_dir).unwrap();

    let (ca_pem, _) = test_loopback_tls();
    let server_cfg = ServerConfig {
        enabled: true,
        server_host: "127.0.0.1".to_string(),
        signal_port: 21116,
        relay_port: 21117,
        use_https: true,
        ca_cert_pem: Some(ca_pem),
        ..ServerConfig::default()
    };
    let cert_mgr = Arc::new(CertManager::load_or_init(certs_dir).unwrap());
    let auth = Arc::new(AuthSessionManager::new(
        server_cfg.clone(),
        auth_path,
        cert_mgr,
    ));
    let future_exp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        + 3600;
    auth.apply_external_session(rc_ui::auth_client::StoredAuthSession {
        user_id: "00000000-0000-0000-0000-000000000002".to_string(),
        email: "agent-ctrl@example.com".to_string(),
        display_name: "Agent".to_string(),
        role: "user".to_string(),
        must_change_password: false,
        access_token: "tok-agent".to_string(),
        refresh_token: "ref-agent".to_string(),
        access_expires_at_unix_sec: future_exp,
        server_host: "127.0.0.1".to_string(),
        api_port: 21118,
    });

    let sample = ActiveControllerSession {
        session_id: "sess-tcc-1".to_string(),
        controller_device_id: "604928235".to_string(),
        controller_device_name: "MacBook Pro".to_string(),
        controller_os: "macos".to_string(),
        is_owner: true,
        mode: "remote_control".to_string(),
        connected_at_ms: 1_760_000_000_000,
    };

    let host1 = HostHandle::spawn(UiHostConfig {
        listen_addr: SocketAddr::from(([127, 0, 0, 1], 0)),
        prefer_hardware: false,
        require_approval: false,
        signal_client: None,
        ..UiHostConfig::default()
    })
    .expect("spawn test host 1");

    let mut inner = AgentInner {
        session_type: ServiceSessionType::Aqua,
        ipc_secret: "secret".to_string(),
        server_cfg,
        prefs: AppPrefs::default(),
        auth: Arc::new(RwLock::new(auth)),
        signal: None,
        lan: None,
        host: Some(host1),
        allow_owner_control: true,
        pending_device_events: VecDeque::new(),
        pending_device_wol_events: VecDeque::new(),
        pending_control_state_events: VecDeque::new(),
        password: String::new(),
        custom_password: false,
        listen_addr: None,
        display_addr: None,
        backend: String::new(),
        connected_peer: None,
        pending_approval: None,
        active_controllers: vec![sample.clone()],
        device_id: None,
        signal_online: false,
        permissions: permissions::PermissionSnapshot::from_flags(true, true, true, true, None),
        degraded_permissions: false,
        last_offline_disk_check: std::time::Instant::now(),
        last_cert_sync_check: std::time::Instant::now(),
        loaded_cert_serial: None,
        last_host_retry_at: None,
        state_epoch: 0,
        auth_epoch: 0,
        assist_toggle_seq: 0,
        active_spawn_cancel: None,
        tray_dirty: false,
        event_waker: None,
        p2p_port_leases: HashMap::new(),
        next_p2p_lease_id: 1,
        signal_sync_log: None,
        mtls_build_count: 0,
        power: crate::power_ctrl::AgentPowerState::default(),
    };

    assert!(inner.is_authenticated());

    // 1) Aqua 下 TCC 权限被撤销 -> 进入 degraded_permissions 分支停止 host，必须同步清空 active_controllers。
    let missing_tcc = permissions::PermissionSnapshot::from_flags(true, false, false, false, None);
    let retired1 = try_ensure_host_state_with_permissions(&mut inner, missing_tcc)
        .expect("degraded branch succeeds");
    assert!(retired1.is_some());
    if let Some(mut h) = retired1 {
        h.stop();
    }
    assert!(inner.host.is_none());
    assert!(inner.degraded_permissions);
    assert!(inner.active_controllers.is_empty());
    assert!(inner.snapshot().active_controllers.is_empty());

    // 2) 未登录 (!want_host) 分支停止 host 时，同样必须清空 active_controllers。
    let host2 = HostHandle::spawn(UiHostConfig {
        listen_addr: SocketAddr::from(([127, 0, 0, 1], 0)),
        prefer_hardware: false,
        require_approval: false,
        signal_client: None,
        ..UiHostConfig::default()
    })
    .expect("spawn test host 2");
    inner.host = Some(host2);
    inner.active_controllers = vec![sample];
    inner.current_auth().wipe_local_credentials();

    let granted_tcc = permissions::PermissionSnapshot::from_flags(true, true, true, true, None);
    let retired2 = try_ensure_host_state_with_permissions(&mut inner, granted_tcc)
        .expect("!want_host branch succeeds");
    assert!(retired2.is_some());
    if let Some(mut h) = retired2 {
        h.stop();
    }
    assert!(inner.host.is_none());
    assert!(!inner.degraded_permissions);
    assert!(inner.active_controllers.is_empty());
    assert!(inner.snapshot().active_controllers.is_empty());

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn c2_signal_identity_key_debug_redacts_device_key() {
    let key = SignalIdentityKey {
        authenticated: true,
        enabled: true,
        server_host: "example.com".to_string(),
        signal_port: 21116,
        relay_port: 21117,
        use_https: true,
        ca_cert_pem: Some(
            "-----BEGIN CERTIFICATE-----\nFAKE\n-----END CERTIFICATE-----".to_string(),
        ),
        ca_fingerprint_sha256: Some("aabb".to_string()),
        device_key: "SENTINEL_DEVICE_KEY_SECRET".to_string(),
        user_id: Some("uid-1".to_string()),
        device_pubkey_hex: "001122".to_string(),
    };
    let s = format!("{key:?}");
    assert!(s.contains("[REDACTED]"));
    assert!(!s.contains("SENTINEL_DEVICE_KEY_SECRET"));
}

#[test]
fn login_window_waker_wakes_immediately_and_preserves_pre_wait_signal() {
    let waker = Arc::new(crate::host_lifecycle::LoginWindowWaker::new());
    let stop = Arc::new(AtomicBool::new(false));

    // 1) 唤醒发生在 wait_timeout 之前：不丢通知，立即返回。
    waker.wake();
    let t0 = Instant::now();
    waker.wait_timeout(Duration::from_secs(2), &stop);
    assert!(
        t0.elapsed() < Duration::from_millis(200),
        "先唤醒后等待不应丢失通知"
    );

    // 2) 等待期间由后台线程唤醒：远小于 2s 超时即返回。
    let cb = waker.as_waker();
    let bg = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(20));
        cb();
    });
    let t1 = Instant::now();
    waker.wait_timeout(Duration::from_secs(2), &stop);
    let elapsed = t1.elapsed();
    bg.join().unwrap();
    assert!(
        elapsed < Duration::from_millis(800),
        "后台唤醒应在远小于 2s 超时内返回，实际耗时 {elapsed:?}"
    );
}
