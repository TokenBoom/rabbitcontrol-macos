use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(unix)]
use std::sync::Mutex;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use rand::rngs::OsRng;
use rand::RngCore;
use rc_session::proto::ByeReason;
use rc_ui::app_prefs::AppPrefs;
use rc_ui::auth_client::{AuthSessionManager, StoredAuthSession};
use rc_ui::cert_manager::CertManager;
use rc_ui::host_bridge::{HostHandle, UiHostConfig};
use rc_ui::permissions::PermissionSnapshot;
use rc_ui::server_config::ServerConfig;
#[cfg(unix)]
use rc_ui::service_ipc::{read_or_create_ipc_secret, IpcClient, IpcServer};
use rc_ui::service_ipc::{ServiceRequest, ServiceResponse, ServiceSessionType};
use rc_ui::signal_client::DeviceStatusEvent;

use crate::agent_state::{
    AgentInner, HostTransitionPlan, HOST_RETRY_INTERVAL, OFFLINE_DISK_CHECK_INTERVAL,
};
use crate::host_lifecycle::AgentCoordinator;
#[cfg(unix)]
use crate::host_lifecycle::SocketWatchdogHandle;
use crate::ipc_and_signal::{handle_ipc_request, ReloadedContext};

fn make_temp_dir(tag: &str) -> PathBuf {
    let mut b = [0u8; 4];
    OsRng.fill_bytes(&mut b);
    let dir = std::env::temp_dir().join(format!("rc-hl-{tag}-{:08x}", u32::from_le_bytes(b)));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn build_authenticated_inner(base: &std::path::Path) -> AgentInner {
    let certs_dir = base.join("certs");
    let auth_path = base.join("auth.json");
    std::fs::create_dir_all(&certs_dir).unwrap();

    let server_cfg = ServerConfig {
        enabled: true,
        server_host: "127.0.0.1".to_string(),
        signal_port: 21116,
        relay_port: 21117,
        use_https: true,
        ca_cert_pem: Some("-----BEGIN CERTIFICATE-----\nTEST\n-----END CERTIFICATE-----".into()),
        cached_device_id: Some("604928235".to_string()),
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
    auth.apply_external_session(StoredAuthSession {
        user_id: "00000000-0000-0000-0000-000000000001".to_string(),
        email: "hl@example.com".to_string(),
        display_name: "HL".to_string(),
        role: "user".to_string(),
        must_change_password: false,
        access_token: "tok-hl".to_string(),
        refresh_token: "ref-hl".to_string(),
        access_expires_at_unix_sec: future_exp,
        server_host: "127.0.0.1".to_string(),
        api_port: 21118,
    });

    AgentInner {
        session_type: ServiceSessionType::Aqua,
        ipc_secret: "deadbeef".repeat(8),
        server_cfg,
        prefs: AppPrefs::default(),
        auth: Arc::new(RwLock::new(auth)),
        signal: None,
        lan: None,
        host: None,
        allow_owner_control: true,
        pending_device_events: VecDeque::new(),
        pending_device_wol_events: VecDeque::new(),
        pending_control_state_events: VecDeque::new(),
        password: "INIT1234".to_string(),
        custom_password: false,
        listen_addr: None,
        display_addr: None,
        backend: String::new(),
        connected_peer: None,
        pending_approval: None,
        active_controllers: Vec::new(),
        device_id: Some("604928235".to_string()),
        signal_online: false,
        permissions: PermissionSnapshot::from_flags(true, true, true, true, None),
        degraded_permissions: false,
        last_offline_disk_check: Instant::now(),
        last_cert_sync_check: Instant::now(),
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
    }
}

fn spawn_test_ephemeral_host(
    mut cfg: UiHostConfig,
    cancel: Option<Arc<AtomicBool>>,
) -> Result<HostHandle, String> {
    cfg.listen_addr = SocketAddr::from(([127, 0, 0, 1], 0));
    cfg.prefer_hardware = false;
    cfg.mtls_config = None;
    HostHandle::spawn_cancelable(cfg, cancel)
}

#[test]
fn host_retry_recovers_after_bind_error_and_respects_5s_throttle_without_20hz_spin() {
    let base = make_temp_dir("retry-5s");
    let inner = build_authenticated_inner(&base);
    let stop_flag = Arc::new(AtomicBool::new(false));
    let coord = Arc::new(AgentCoordinator::new(inner, Arc::clone(&stop_flag)));
    let granted = PermissionSnapshot::from_flags(true, true, true, true, None);

    // 1) 首次启动绑定失败：置 backend = "error" 并记录 last_host_retry_at
    let err = coord
        .ensure_host_state_with_spawner(granted.clone(), |_cfg, _cancel| {
            Err("simulated 9901 bind failed".to_string())
        })
        .unwrap_err();
    assert!(err.contains("9901"));
    {
        let mut g = coord.agent.lock().unwrap();
        assert!(g.host.is_none());
        assert_eq!(g.backend, "error");
        assert!(g.last_host_retry_at.is_some());
        let t_err = g.last_host_retry_at.unwrap();

        // 1s 后仍处于 5s 冷却期内，不重复触发
        let out_early = g.pump_events(t_err + Duration::from_secs(1), false);
        assert!(!out_early.schedule_host_retry);
        assert!(out_early.tray_changed, "失败后 tray_dirty 应触发主线程刷新");

        // 满 5s 后触发一次重试并立刻刷新 last_host_retry_at，紧随 50ms tick 不重复触发
        let t_retry = t_err + HOST_RETRY_INTERVAL;
        let out_due = g.pump_events(t_retry, false);
        assert!(out_due.schedule_host_retry);
        let out_next_50ms = g.pump_events(t_retry + Duration::from_millis(50), false);
        assert!(!out_next_50ms.schedule_host_retry);
    }

    // 2) 重试成功恢复 HostHandle
    coord
        .ensure_host_state_with_spawner(granted, spawn_test_ephemeral_host)
        .expect("retry spawn must succeed");
    {
        let g = coord.agent.lock().unwrap();
        assert!(g.host.is_some());
        assert_eq!(g.backend, "sck+videotoolbox");
        assert!(g.tray_dirty);
    }

    let retired = coord.drain_and_take_all_handles();
    retired.stop_all(ByeReason::Normal);
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn degraded_permissions_throttles_to_5s_and_lazy_mtls_zero_builds_when_idle() {
    let base = make_temp_dir("degraded-mtls");
    let mut inner = build_authenticated_inner(&base);
    let missing_tcc = PermissionSnapshot::from_flags(true, false, false, false, None);

    let plan = inner.prepare_host_transition(missing_tcc, false);
    assert!(matches!(plan, HostTransitionPlan::Retired(None)));
    assert!(inner.degraded_permissions);
    assert_eq!(inner.backend, "degraded");
    let t0 = inner
        .last_host_retry_at
        .expect("degraded must stamp retry ts");

    // 20 次 50ms 空闲 tick：既不触发 20Hz 重试，也 0 次重建 mTLS bundle
    inner.mtls_build_count = 0;
    for i in 1..=20 {
        let out = inner.pump_events(t0 + Duration::from_millis(i * 50), false);
        assert!(!out.schedule_host_retry);
    }
    assert_eq!(
        inner.mtls_build_count, 0,
        "host 缺位且无 incoming 时绝不可重建 mTLS bundle"
    );

    // 满 5s 才调度一次权限复检，随后 50ms 再次节流
    let out_due = inner.pump_events(t0 + HOST_RETRY_INTERVAL, false);
    assert!(out_due.schedule_host_retry);
    let out_after = inner.pump_events(t0 + HOST_RETRY_INTERVAL + Duration::from_millis(50), false);
    assert!(!out_after.schedule_host_retry);

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn commit_guards_logout_and_degraded_on_err_and_reconciles_epoch_drift() {
    let base = make_temp_dir("commit-epoch");
    let mut inner = build_authenticated_inner(&base);
    let granted = PermissionSnapshot::from_flags(true, true, true, true, None);

    // 1) NeedSpawn 窗口内发生登出：Err 提交不得把 backend 覆写为 "error"，Ok 提交必须退回 retired
    let (cfg, epoch, cancel_flag, cert_serial) =
        match inner.prepare_host_transition(granted.clone(), false) {
            HostTransitionPlan::NeedSpawn {
                cfg,
                epoch,
                cancel_flag,
                cert_serial,
            } => (cfg, epoch, cancel_flag, cert_serial),
            _ => panic!("expected NeedSpawn"),
        };
    assert!(!cancel_flag.load(Ordering::Acquire));
    assert!(
        inner.loaded_cert_serial.is_none(),
        "HostHandle 尚未提交前不得提前写入 loaded_cert_serial"
    );

    inner.current_auth().wipe_local_credentials();
    let _ = inner.prepare_host_transition(granted.clone(), false);
    assert!(
        cancel_flag.load(Ordering::Acquire),
        "登出必须主动置位 active_spawn_cancel 打断在途绑定"
    );
    assert_eq!(inner.backend, "");

    let err_out = inner.commit_spawned_host(
        Err("late bind err".to_string()),
        epoch,
        Some("serial-aborted".to_string()),
        false,
    );
    assert!(err_out.result.is_err());
    assert!(inner.loaded_cert_serial.is_none());
    assert_eq!(
        inner.backend, "",
        "登出后迟到的 Err 不得把空 backend 覆写为 error"
    );

    let dummy_host = spawn_test_ephemeral_host(cfg, None).unwrap();
    let ok_out = inner.commit_spawned_host(
        Ok(dummy_host),
        epoch,
        Some("serial-aborted".to_string()),
        false,
    );
    assert!(ok_out.result.is_err());
    assert!(inner.host.is_none());
    assert!(inner.loaded_cert_serial.is_none());
    if let Some(mut h) = ok_out.retired {
        h.stop();
    } else {
        panic!("登出后迟到的 Ok(HostHandle) 必须返回 retired 以便锁外释放");
    }

    // 2) Epoch 漂移对账：NeedSpawn 期间修改 allow_assist_file_transfer 与 allow_owner_control，提交后自动同步至新 HostHandle
    let mut inner2 = build_authenticated_inner(&base);
    let (cfg2, epoch2, _, cert_serial2) = match inner2.prepare_host_transition(granted, false) {
        HostTransitionPlan::NeedSpawn {
            cfg,
            epoch,
            cancel_flag,
            cert_serial,
        } => (cfg, epoch, cancel_flag, cert_serial),
        _ => panic!("expected NeedSpawn"),
    };
    let mut next_prefs = inner2.prefs.clone();
    next_prefs.allow_assist_file_transfer = false;
    let _ = inner2.apply_prefs_after_assist_file_transfer(next_prefs);
    assert!(inner2.apply_device_status_event(&DeviceStatusEvent {
        device_id: "604928235".to_string(),
        online: true,
        hostname: "mac".to_string(),
        alias: String::new(),
        os: "macos".to_string(),
        app_version: String::new(),
        arch: String::new(),
        cpu_model: String::new(),
        mac_address: String::new(),
        total_memory_mb: 0,
        os_version: String::new(),
        gpu_model: String::new(),
        allow_remote_assist: false,
        allow_remote_control: false,
    }));
    assert_ne!(inner2.state_epoch, epoch2);

    let _ = cert_serial;
    let _ = cert_serial2;
    let host2 = spawn_test_ephemeral_host(cfg2, None).unwrap();
    let out2 = inner2.commit_spawned_host(
        Ok(host2),
        epoch2,
        Some("serial-before-drift".to_string()),
        false,
    );
    assert!(out2.result.is_ok());
    assert!(
        !inner2
            .host
            .as_ref()
            .unwrap()
            .allow_assist_file_transfer(),
        "Epoch 漂移后 commit_spawned_host 必须将最新 allow_assist_file_transfer 同步至新 HostHandle"
    );
    inner2.take_all_handles().stop_all(ByeReason::Normal);

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn assist_toggle_seq_and_auth_epoch_and_shutdown_ipc_gate_are_strict() {
    let base = make_temp_dir("seq-gate");
    let mut inner = build_authenticated_inner(&base);

    // 1) SetPassword 不改变 assist_toggle_seq；SetRemoteAssist 与 allow_remote_assist 变化的 ReloadPrefs 递增之
    let seq0 = inner.assist_toggle_seq;
    let _ = inner.apply_prefs_after_password(inner.prefs.clone(), "NewPass123".to_string());
    assert_eq!(inner.assist_toggle_seq, seq0);

    let mut p_on = inner.prefs.clone();
    p_on.allow_remote_assist = true;
    let seq1 = inner.apply_prefs_after_remote_assist(p_on.clone());
    assert_eq!(seq1, seq0 + 1);

    let (retired, _) = inner.reload_prefs_nonblocking(p_on, None);
    assert!(retired.is_none());
    assert_eq!(
        inner.assist_toggle_seq, seq1,
        "allow_remote_assist 未变化时 reload_prefs 不应误递增 assist_toggle_seq"
    );

    let mut p_off = inner.prefs.clone();
    p_off.allow_remote_assist = false;
    let (retired2, _) = inner.reload_prefs_nonblocking(p_off, None);
    assert!(retired2.is_none());
    assert_eq!(inner.assist_toggle_seq, seq1 + 1);

    // 2) 未登录离线磁盘检查产出 auth_epoch；ReloadedContext 递增 auth_epoch 阻断陈旧恢复
    inner.current_auth().wipe_local_credentials();
    let t_off = inner.last_offline_disk_check + OFFLINE_DISK_CHECK_INTERVAL;
    let out_off = inner.pump_events(t_off, false);
    let observed_epoch = out_off
        .schedule_offline_auth_check
        .expect("未登录且已配置服务器满 5s 必须调度离线磁盘检查");
    let (retired_ctx, _) = inner.apply_reloaded_context_nonblocking(ReloadedContext {
        server_cfg: inner.server_cfg.clone(),
        prefs: inner.prefs.clone(),
        auth: None,
        local_wol_mac: None,
        local_hostname: "test-host".to_string(),
        lan_addrs: Vec::new(),
    });
    retired_ctx.stop_all(ByeReason::Normal);
    assert_ne!(
        inner.auth_epoch, observed_epoch,
        "RefreshAuthAndCerts 必须递增 auth_epoch 以防陈旧后台离线检查复活已登出会话"
    );

    // 3) 停机门禁：stop_flag 置位后拒绝变更 IPC，仅放行 Ping / RestartForUpgrade
    let stop_flag = Arc::new(AtomicBool::new(true));
    let coord = Arc::new(AgentCoordinator::new(inner, stop_flag));
    assert!(matches!(
        handle_ipc_request(
            ServiceRequest::Ping,
            &coord,
            "sec",
            ServiceSessionType::Aqua,
            None,
            None
        ),
        ServiceResponse::Pong { .. }
    ));
    assert!(matches!(
        handle_ipc_request(
            ServiceRequest::RefreshAuthAndCerts,
            &coord,
            "sec",
            ServiceSessionType::Aqua,
            None,
            None
        ),
        ServiceResponse::Error { .. }
    ));
    assert!(matches!(
        handle_ipc_request(
            ServiceRequest::SetRemoteAssist { enabled: true },
            &coord,
            "sec",
            ServiceSessionType::Aqua,
            None,
            None
        ),
        ServiceResponse::Error { .. }
    ));

    // 4) revoked_wipe_pending > 0 时，trigger_offline_auth_check_async 必须立即早退（不抢占 offline_check_in_flight，绝不复活被踢会话）
    coord.stop_flag.store(false, Ordering::Release);
    coord.revoked_wipe_pending.store(1, Ordering::Release);
    coord.trigger_offline_auth_check_async(observed_epoch);
    assert!(
        !coord.offline_check_in_flight.load(Ordering::Acquire),
        "待擦除强制下线凭据期间必须拦截离线磁盘恢复调度"
    );
    coord.revoked_wipe_pending.store(0, Ordering::Release);

    let _ = std::fs::remove_dir_all(&base);
}

#[cfg(unix)]
#[test]
fn socket_watchdog_self_heals_deleted_socket_and_stops_promptly() {
    let base = make_temp_dir("wd");
    let run_dir = base.join("run");
    std::fs::create_dir_all(&run_dir).unwrap();
    let sock = run_dir.join("agent.sock");
    let secret_path = run_dir.join("ipc.secret");
    let secret = read_or_create_ipc_secret(&secret_path).unwrap();

    let sock_bind = sock.clone();
    let sec_bind = secret.clone();
    let rebind = move || {
        IpcServer::bind_exclusive(sock_bind.clone(), sec_bind.clone(), |_| {
            ServiceResponse::Pong {
                pid: 88,
                session_type: ServiceSessionType::Aqua,
                binary_sha256: None,
                app_version: None,
            }
        })
    };

    let ipc_server = Arc::new(Mutex::new(Some(rebind().unwrap())));
    let stop_flag = Arc::new(AtomicBool::new(false));
    let mut wd = SocketWatchdogHandle::spawn(
        Arc::clone(&ipc_server),
        sock.clone(),
        Arc::clone(&stop_flag),
        Duration::from_millis(25),
        None,
        rebind,
    );

    // 模拟外部误删 agent.sock：看门狗必须在后台自动重绑恢复 IPC 响应
    std::fs::remove_file(&sock).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if let Ok(ServiceResponse::Pong { pid: 88, .. }) = IpcClient::call(
            &sock,
            &secret_path,
            ServiceRequest::Ping,
            Duration::from_millis(150),
        ) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "看门狗未能在超时内自愈重绑 agent.sock"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    // 停机必须经 Condvar 立即唤醒退出（绝不卡满看门狗周期）
    let t_stop = Instant::now();
    wd.stop_and_join();
    assert!(t_stop.elapsed() < Duration::from_millis(500));

    if let Some(mut srv) = ipc_server.lock().unwrap().take() {
        srv.stop();
    }
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn handle_set_password_rejects_weak_and_resolve_mode_fails_closed() {
    use crate::ipc_and_signal::resolve_host_password_mode;

    let base = make_temp_dir("pw-validate");
    let inner = build_authenticated_inner(&base);
    let coord = Arc::new(AgentCoordinator::new(
        inner,
        Arc::new(AtomicBool::new(false)),
    ));

    for weak in [
        "1",
        "1234567",
        "   ",
        "abcd 1234",
        "abcd\n1234",
        "中文密码1234",
        &"A".repeat(65),
    ] {
        let resp = coord.handle_set_password(Some(weak.to_string()));
        match resp {
            ServiceResponse::Error { message } => {
                assert!(!message.is_empty());
                assert!(!message.contains(weak));
            }
            other => panic!("expected Error for weak password {weak:?}, got {other:?}"),
        }
    }

    // Aqua 会话：历史弱口令回退为 8 位随机临时码（若当前已是临时码则保留）
    let (pw_keep, custom_keep) = resolve_host_password_mode(
        ServiceSessionType::Aqua,
        Some("1234".to_string()),
        false,
        "TEMP9999",
    );
    assert!(!custom_keep);
    assert_eq!(pw_keep, "TEMP9999");

    let (pw_gen, custom_gen) = resolve_host_password_mode(
        ServiceSessionType::Aqua,
        Some("   ".to_string()),
        true,
        "OldPass1",
    );
    assert!(!custom_gen);
    assert_eq!(pw_gen.chars().count(), 8);
    assert_ne!(pw_gen, "OldPass1");

    // LoginWindow 会话：历史弱口令 fail-closed 为空非自定义（禁止外部弱口令协助）
    let (pw_lw, custom_lw) = resolve_host_password_mode(
        ServiceSessionType::LoginWindow,
        Some("1234".to_string()),
        false,
        "",
    );
    assert!(!custom_lw);
    assert!(pw_lw.is_empty());

    // 显式空串为无密码模式；合规 8 位密码放行
    assert_eq!(
        resolve_host_password_mode(
            ServiceSessionType::Aqua,
            Some(String::new()),
            false,
            "TEMP9999"
        ),
        (String::new(), true)
    );
    assert_eq!(
        resolve_host_password_mode(
            ServiceSessionType::LoginWindow,
            Some("Valid#99".to_string()),
            false,
            ""
        ),
        ("Valid#99".to_string(), true)
    );

    let _ = std::fs::remove_dir_all(&base);
}
