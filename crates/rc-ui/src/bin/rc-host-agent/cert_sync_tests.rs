use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, RwLock};
use std::time::Instant;

use rand::rngs::OsRng;
use rand::RngCore;
use rc_ui::app_prefs::AppPrefs;
use rc_ui::auth_client::{AuthSessionManager, StoredAuthSession};
use rc_ui::cert_manager::{CertManager, DeviceCertMetadata};
use rc_ui::host_bridge::{HostHandle, UiHostConfig};
use rc_ui::permissions::PermissionSnapshot;
use rc_ui::server_config::ServerConfig;
use rc_ui::service_ipc::ServiceSessionType;

use crate::agent_state::{AgentInner, CERT_SYNC_CHECK_INTERVAL};
use crate::host_lifecycle::AgentCoordinator;

fn make_temp_dir(tag: &str) -> PathBuf {
    let mut b = [0u8; 4];
    OsRng.fill_bytes(&mut b);
    let dir =
        std::env::temp_dir().join(format!("rc-cert-sync-{tag}-{:08x}", u32::from_le_bytes(b)));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn make_device_cert_pem(user_id: &str, device_id: &str, serial_byte: u8) -> String {
    use base64::engine::general_purpose::STANDARD as B64;
    use base64::Engine as _;
    use ring::rand::SystemRandom;
    use ring::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_ASN1_SIGNING};

    let tlv = |tag: u8, body: &[u8]| -> Vec<u8> {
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
    };
    let seq = |b: &[u8]| tlv(0x30, b);
    let oid = |b: &[u8]| tlv(0x06, b);
    let bit_str = |b: &[u8]| {
        let mut v = Vec::with_capacity(b.len() + 1);
        v.push(0x00);
        v.extend_from_slice(b);
        tlv(0x03, &v)
    };
    let rng = SystemRandom::new();
    let pk8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng).unwrap();
    let kp = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pk8.as_ref(), &rng).unwrap();
    let spki = {
        let alg = [
            oid(&[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x02, 0x01]),
            oid(&[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x03, 0x01, 0x07]),
        ]
        .concat();
        seq(&[seq(&alg), bit_str(kp.public_key().as_ref())].concat())
    };
    let dn = {
        let cn = format!("rc-device-{device_id}");
        let atv = [oid(&[0x55, 0x04, 0x03]), tlv(0x0C, cn.as_bytes())].concat();
        seq(&tlv(0x31, &seq(&atv)))
    };
    let san_uri = format!("urn:rabbitcontrol:user:{user_id}:device:{device_id}");
    let san_ext = [
        oid(&[0x55, 0x1D, 0x11]),
        tlv(0x04, &seq(&tlv(0x86, san_uri.as_bytes()))),
    ]
    .concat();
    let exts = tlv(0xA3, &seq(&seq(&san_ext)));
    let sig_alg = seq(&oid(&[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x04, 0x03, 0x02]));
    let validity = seq(&[tlv(0x17, b"250101000000Z"), tlv(0x17, b"350101000000Z")].concat());
    let mut tbs_body = Vec::new();
    tbs_body.extend_from_slice(&tlv(0xA0, &tlv(0x02, &[0x02])));
    tbs_body.extend_from_slice(&tlv(0x02, &[serial_byte.max(1)]));
    tbs_body.extend_from_slice(&sig_alg);
    tbs_body.extend_from_slice(&dn);
    tbs_body.extend_from_slice(&validity);
    tbs_body.extend_from_slice(&dn);
    tbs_body.extend_from_slice(&spki);
    tbs_body.extend_from_slice(&exts);
    let tbs = seq(&tbs_body);
    let sig = kp.sign(&rng, &tbs).unwrap();
    let der = seq(&[tbs, sig_alg, bit_str(sig.as_ref())].concat());
    format!(
        "-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n",
        B64.encode(der)
    )
}

fn save_sample_cert(cert_mgr: &CertManager, user_id: &str, device_id: &str, serial: &str) {
    let pem = make_device_cert_pem(user_id, device_id, serial.len() as u8);
    let meta = DeviceCertMetadata {
        serial_hex: serial.to_string(),
        user_id: user_id.to_string(),
        device_id: device_id.to_string(),
        expires_at_unix_sec: 1_900_000_000,
        fingerprint_sha256: format!("fp-{serial}"),
        issued_at_unix_sec: 1_899_000_000,
    };
    cert_mgr.save_device_cert(&pem, &meta).unwrap();
}

fn build_coord_with_host(
    base: &std::path::Path,
    initial_serial: Option<&str>,
) -> Arc<AgentCoordinator> {
    let certs_dir = base.join("certs");
    let auth_path = base.join("auth.json");
    std::fs::create_dir_all(&certs_dir).unwrap();
    let user_id = "00000000-0000-0000-0000-000000000001";
    let device_id = "604928235";

    let server_cfg = ServerConfig {
        enabled: true,
        server_host: "127.0.0.1".to_string(),
        signal_port: 21116,
        relay_port: 21117,
        use_https: true,
        ca_cert_pem: Some("-----BEGIN CERTIFICATE-----\nCA\n-----END CERTIFICATE-----".into()),
        cached_device_id: Some(device_id.to_string()),
        ..ServerConfig::default()
    };
    let cert_mgr = Arc::new(CertManager::load_or_init(certs_dir).unwrap());
    if let Some(serial) = initial_serial {
        save_sample_cert(&cert_mgr, user_id, device_id, serial);
    }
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
    auth.apply_external_session(StoredAuthSession {
        user_id: user_id.to_string(),
        email: "cs@example.com".to_string(),
        display_name: "CS".to_string(),
        role: "user".to_string(),
        must_change_password: false,
        access_token: "tok-cs".to_string(),
        refresh_token: "ref-cs".to_string(),
        access_expires_at_unix_sec: future_exp,
        server_host: "127.0.0.1".to_string(),
        api_port: 21118,
    });

    let host_cfg = UiHostConfig {
        listen_addr: "127.0.0.1:0".parse::<SocketAddr>().unwrap(),
        prefer_hardware: false,
        mtls_config: None,
        ..UiHostConfig::default()
    };
    let host = HostHandle::spawn(host_cfg).expect("spawn fake host");

    let inner = AgentInner {
        session_type: ServiceSessionType::Aqua,
        ipc_secret: "deadbeef".repeat(8),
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
        password: "INIT1234".to_string(),
        custom_password: false,
        listen_addr: None,
        display_addr: None,
        backend: "fake".to_string(),
        connected_peer: None,
        pending_approval: None,
        active_controllers: Vec::new(),
        device_id: Some(device_id.to_string()),
        signal_online: true,
        permissions: PermissionSnapshot {
            platform_supported: true,
            screen_recording: true,
            accessibility: true,
            input_monitoring: true,
            host_ready: true,
            all_granted: true,
            missing_required: Vec::new(),
            restart_hint: None,
            ui_error: None,
        },
        degraded_permissions: false,
        last_offline_disk_check: Instant::now(),
        last_cert_sync_check: Instant::now(),
        loaded_cert_serial: initial_serial.map(str::to_string),
        last_host_retry_at: None,
        state_epoch: 1,
        auth_epoch: 1,
        assist_toggle_seq: 0,
        active_spawn_cancel: None,
        tray_dirty: false,
        event_waker: None,
        p2p_port_leases: HashMap::new(),
        next_p2p_lease_id: 1,
        power: crate::power_ctrl::AgentPowerState::default(),
        signal_sync_log: None,
        mtls_build_count: 0,
    };

    Arc::new(AgentCoordinator::new(
        inner,
        Arc::new(AtomicBool::new(false)),
    ))
}

#[test]
fn cert_sync_detects_disk_serial_drift_and_skips_when_unchanged() {
    let dir = make_temp_dir("drift");
    let coord = build_coord_with_host(&dir, Some("serial-v1"));

    // 1) 序列号未变化：不触发热刷，mtls_build_count 不增
    assert!(!coord.run_cert_sync_check_once(1));
    {
        let guard = coord.agent.lock().unwrap();
        assert_eq!(guard.mtls_build_count, 0);
        assert_eq!(guard.loaded_cert_serial.as_deref(), Some("serial-v1"));
    }

    // 2) 磁盘证书续签为 serial-v2：触发热刷并更新 loaded_cert_serial
    let cert_mgr = coord.agent.lock().unwrap().current_auth().cert_manager();
    save_sample_cert(
        &cert_mgr,
        "00000000-0000-0000-0000-000000000001",
        "604928235",
        "serial-v2",
    );
    assert!(coord.run_cert_sync_check_once(1));
    {
        let guard = coord.agent.lock().unwrap();
        assert_eq!(guard.mtls_build_count, 1);
        assert_eq!(guard.loaded_cert_serial.as_deref(), Some("serial-v2"));
    }

    // 3) 再次核对：与已热刷序列号一致，跳过
    assert!(!coord.run_cert_sync_check_once(1));
    assert_eq!(coord.agent.lock().unwrap().mtls_build_count, 1);

    // 4) 若运行态 loaded_cert_serial 在 auth_epoch 不变的情况下被清空（如瞬态重建缺证），
    //    Phase 1 必须以锁内实时值 None 为准并立刻补装，不得被旧快照遮蔽
    coord.agent.lock().unwrap().loaded_cert_serial = None;
    assert!(coord.run_cert_sync_check_once(1));
    {
        let guard = coord.agent.lock().unwrap();
        assert_eq!(guard.mtls_build_count, 2);
        assert_eq!(guard.loaded_cert_serial.as_deref(), Some("serial-v2"));
    }

    let retired = coord.agent.lock().unwrap().take_all_handles();
    assert!(coord.agent.lock().unwrap().loaded_cert_serial.is_none());
    retired.stop_all(rc_session::proto::ByeReason::Normal);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cert_sync_installs_initial_cert_when_loaded_serial_was_none() {
    let dir = make_temp_dir("initial");
    let coord = build_coord_with_host(&dir, None);

    // 初始无证书时返回 false
    assert!(!coord.run_cert_sync_check_once(1));

    // 首证落盘后即使 loaded_cert_serial == None 也能补装
    let cert_mgr = coord.agent.lock().unwrap().current_auth().cert_manager();
    save_sample_cert(
        &cert_mgr,
        "00000000-0000-0000-0000-000000000001",
        "604928235",
        "serial-first",
    );
    assert!(coord.run_cert_sync_check_once(1));
    assert_eq!(
        coord.agent.lock().unwrap().loaded_cert_serial.as_deref(),
        Some("serial-first")
    );

    let retired = coord.agent.lock().unwrap().take_all_handles();
    retired.stop_all(rc_session::proto::ByeReason::Normal);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cert_sync_skips_on_auth_epoch_drift_mismatched_user_and_pump_schedule() {
    let dir = make_temp_dir("guards");
    let coord = build_coord_with_host(&dir, Some("serial-v1"));
    let cert_mgr = coord.agent.lock().unwrap().current_auth().cert_manager();

    // 1) 其他账号证书不得误装
    save_sample_cert(
        &cert_mgr,
        "00000000-0000-0000-0000-000000009999",
        "604928235",
        "serial-other-user",
    );
    assert!(!coord.run_cert_sync_check_once(1));

    // 2) 合法新证书但 auth_epoch 已漂移：安全跳过
    save_sample_cert(
        &cert_mgr,
        "00000000-0000-0000-0000-000000000001",
        "604928235",
        "serial-v2",
    );
    assert!(!coord.run_cert_sync_check_once(999));

    // 3) pump_events 按 30s 周期非阻塞派发 schedule_cert_sync_check
    {
        let mut guard = coord.agent.lock().unwrap();
        let before = guard.last_cert_sync_check + CERT_SYNC_CHECK_INTERVAL
            - std::time::Duration::from_secs(1);
        assert!(guard
            .pump_events(before, false)
            .schedule_cert_sync_check
            .is_none());
        let due = guard.last_cert_sync_check + CERT_SYNC_CHECK_INTERVAL;
        let scheduled = guard.pump_events(due, false).schedule_cert_sync_check;
        assert_eq!(scheduled, Some(1));
        guard.clear_host_runtime_fields("", false);
        assert!(guard.loaded_cert_serial.is_none());
    }

    // 4) 单飞互斥保护：cert_sync_in_flight == true 时 trigger_cert_sync_check_async 立即返回不派发重复线程
    coord
        .cert_sync_in_flight
        .store(true, std::sync::atomic::Ordering::Release);
    coord.trigger_cert_sync_check_async(1);
    assert!(coord
        .cert_sync_in_flight
        .load(std::sync::atomic::Ordering::Acquire));
    coord
        .cert_sync_in_flight
        .store(false, std::sync::atomic::Ordering::Release);

    let retired = coord.agent.lock().unwrap().take_all_handles();
    retired.stop_all(rc_session::proto::ByeReason::Normal);
    let _ = std::fs::remove_dir_all(&dir);
}
