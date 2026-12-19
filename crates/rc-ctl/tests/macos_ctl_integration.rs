//! macOS `rc-ctl` 外部集成测试：Unix Domain Socket IPC、单实例排他锁、帧保留读回、错误分类与监看 URL 护栏。

use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rc_capture::FrameTexture;
use rc_ctl::browser::validate_viewer_url;
use rc_ctl::desktop_ipc::classify_connect_error;
use rc_ctl::keychain;
use rc_ctl::readback::retain_macos_decoded_frame;
use rc_ctl::uds_ipc::MacosUdsIpc;
use rc_ctl_core::daemon::DaemonRuntime;
use rc_ctl_core::error::CtlErrorCode;
use rc_ctl_core::hooks::{CredentialSlot, StubPlatformHooks};
use rc_ctl_core::ipc::{DaemonRequest, IpcEnvelope, IpcResponse, LocalIpcTransport};
use rc_decode::DecodedFrame;
use rc_types::{CpuFrame, PixelFormat, Timestamp};

fn unique_temp_dir(tag: &str) -> std::path::PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("rcctl-mac-{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

#[test]
fn viewer_url_validator_accepts_only_strict_loopback_hex_launch_urls() {
    assert!(validate_viewer_url("http://127.0.0.1:54321/launch/0123456789abcdef").is_ok());
    assert!(validate_viewer_url("http://localhost:54321/launch/abc").is_err());
    assert!(validate_viewer_url("https://127.0.0.1:54321/launch/abc").is_err());
    assert!(validate_viewer_url("http://127.0.0.1:0/launch/abc").is_err());
    assert!(validate_viewer_url("http://127.0.0.1:+8080/launch/abc").is_err());
    assert!(validate_viewer_url("http://127.0.0.1:54321/launch/").is_err());
    assert!(validate_viewer_url("http://127.0.0.1:54321/launch/../view/s1").is_err());
    assert!(validate_viewer_url("http://127.0.0.1:54321/launch/abc?x=1").is_err());
    assert!(validate_viewer_url("http://127.0.0.1:54321/launch/abc\0def").is_err());
    assert!(validate_viewer_url("http://127.0.0.1:54321/view/s1").is_err());
    assert!(validate_viewer_url("file:///etc/passwd").is_err());
    assert!(validate_viewer_url("http://127.0.0.1:54321/launch/a b").is_err());
}

#[test]
fn connect_error_classifier_maps_target_in_session_to_target_busy_and_control_denied() {
    let busy = classify_connect_error(
        "服务器拒绝请求 (target_in_session)：目标设备正在被控制中，需要确认接管".to_string(),
    );
    assert_eq!(busy.code, CtlErrorCode::TargetBusy);
    assert_eq!(busy.exit_code(), 14);

    let denied = classify_connect_error("服务器拒绝请求 (remote_control_disabled)".to_string());
    assert_eq!(denied.code, CtlErrorCode::ControlDenied);
    assert!(!denied.retryable);

    let auth = classify_connect_error("未登录，请先登录后重试".to_string());
    assert_eq!(auth.code, CtlErrorCode::AuthRequired);
    assert_eq!(auth.exit_code(), 13);
    assert!(!auth.retryable);

    let auth_en = classify_connect_error("Unauthorized: token expired".to_string());
    assert_eq!(auth_en.code, CtlErrorCode::AuthRequired);
    assert_eq!(auth_en.exit_code(), 13);
}

#[test]
fn keychain_account_validation_rejects_control_characters() {
    let err = keychain::set_secret("dev\n1", CredentialSlot::AccessPassword, "pw").unwrap_err();
    assert_eq!(err.code, CtlErrorCode::InvalidArgs);
    let err2 = keychain::get_secret("dev\r1", CredentialSlot::AccessPassword).unwrap_err();
    assert_eq!(err2.code, CtlErrorCode::InvalidArgs);
}

#[test]
fn retained_macos_frame_converts_rgba8_cpu_frame_to_bgra() {
    let rgba = DecodedFrame {
        texture: FrameTexture::Cpu(CpuFrame {
            width: 2,
            height: 1,
            format: PixelFormat::Rgba8,
            stride: 8,
            data: vec![10, 20, 30, 255, 40, 50, 60, 200],
        }),
        decode_done_ts: Timestamp(1),
        width: 2,
        height: 1,
    };
    let retained = retain_macos_decoded_frame(&rgba).expect("retain cpu frame");
    let bgra = retained.readback_bgra().expect("rgba8 -> bgra8");
    assert_eq!(bgra.width, 2);
    assert_eq!(bgra.height, 1);
    assert_eq!(bgra.data, vec![30, 20, 10, 255, 60, 50, 40, 200]);
}

#[cfg(unix)]
#[test]
fn macos_uds_ipc_enforces_single_instance_lock_path_peer_uid_and_clean_stop() {
    let dir = unique_temp_dir("uds");

    // Pre-start MUST report DaemonNotRunning with side_effect_possible == false.
    let pre = MacosUdsIpc
        .round_trip(&dir, "{}", Duration::from_millis(200))
        .unwrap_err();
    assert_eq!(pre.code, CtlErrorCode::DaemonNotRunning);
    assert!(!pre.side_effect_possible);

    let rt = DaemonRuntime::start(
        dir.clone(),
        Arc::new(StubPlatformHooks),
        Duration::from_secs(60),
    )
    .expect("start daemon runtime");
    let secret = rt.secret().to_string();

    let rt_bg = Arc::clone(&rt);
    let srv_thread = std::thread::spawn(move || {
        rt_bg
            .serve_until_stopped(&MacosUdsIpc)
            .expect("uds serve loop");
    });

    // Wait for daemon.sock to become ready.
    let mut ready = false;
    for _ in 0..40 {
        let ping = serde_json::to_string(&IpcEnvelope {
            secret: secret.clone(),
            request: DaemonRequest::Ping,
        })
        .unwrap();
        if let Ok(reply) = MacosUdsIpc.round_trip(&dir, &ping, Duration::from_millis(200)) {
            let parsed: IpcResponse = serde_json::from_str(&reply).unwrap();
            if parsed.ok {
                ready = true;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(ready, "daemon.sock should accept authenticated Ping");

    // Lock file must be exactly `daemon.lock` (NOT `daemon.lock.lock`).
    assert!(MacosUdsIpc::lock_path(&dir).exists());
    assert!(!dir.join("daemon.lock.lock").exists());

    // Second daemon on the same config_dir MUST fail with DeviceAlreadyConnected!
    let dup_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let dup_err = MacosUdsIpc
        .serve_loop(&dir, dup_stop, Arc::new(|_| String::new()))
        .unwrap_err();
    assert_eq!(dup_err.code, CtlErrorCode::DeviceAlreadyConnected);

    // Wrong ipc.secret rejected with AuthRequired.
    let bad = serde_json::to_string(&IpcEnvelope {
        secret: "f".repeat(64),
        request: DaemonRequest::Sessions,
    })
    .unwrap();
    let bad_reply = MacosUdsIpc
        .round_trip(&dir, &bad, Duration::from_secs(2))
        .unwrap();
    let bad_parsed: IpcResponse = serde_json::from_str(&bad_reply).unwrap();
    assert!(!bad_parsed.ok);
    assert_eq!(bad_parsed.error.unwrap().code, CtlErrorCode::AuthRequired);

    // Stop exits promptly and unlinks daemon.sock.
    let started = Instant::now();
    let stop_req = serde_json::to_string(&IpcEnvelope {
        secret,
        request: DaemonRequest::Stop,
    })
    .unwrap();
    let stop_reply = MacosUdsIpc
        .round_trip(&dir, &stop_req, Duration::from_secs(2))
        .unwrap();
    assert!(serde_json::from_str::<IpcResponse>(&stop_reply).unwrap().ok);

    srv_thread.join().expect("uds server stopped");
    assert!(started.elapsed() < Duration::from_millis(1_500));
    assert!(!MacosUdsIpc::socket_path(&dir).exists());

    let _ = std::fs::remove_dir_all(&dir);
}
