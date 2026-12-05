use super::*;
#[cfg(unix)]
use crate::service_ipc::{ServiceRequest, ServiceResponse};
use crate::service_manager::APP_BUNDLE_ID;

#[test]
fn codesign_requirement_and_monotonicity_enforced() {
    let req = build_codesign_requirement(APP_BUNDLE_ID, RELEASE_CERT_LEAF_SHA1);
    assert_eq!(
        req,
        format!(
            "=identifier \"{APP_BUNDLE_ID}\" and certificate leaf = H\"{RELEASE_CERT_LEAF_SHA1}\""
        )
    );

    assert!(check_version_monotonicity("0.1.10", Some("0.1.9")).is_ok());
    assert!(check_version_monotonicity("0.1.9", Some("0.1.9")).is_err());
    assert!(check_version_monotonicity("0.1.8", Some("0.1.9")).is_err());
    assert!(check_version_monotonicity("bad-ver", Some("0.1.9")).is_err());
    assert!(check_version_monotonicity("0.1.10", Some("corrupt-installed")).is_err());
    assert!(check_version_monotonicity("0.1.10", None).is_ok());
}

#[test]
fn validate_paths_reject_traversal_control_chars_and_arbitrary_daemon_inputs() {
    assert!(validate_target_app_path(Path::new("/Applications/RabbitControl.app")).is_ok());
    assert!(validate_target_app_path(Path::new("relative/RabbitControl.app")).is_err());
    assert!(validate_target_app_path(Path::new("/Applications/../tmp/Foo.app")).is_err());
    assert!(validate_target_app_path(Path::new("/Applications/Evil\n.app")).is_err());
    assert!(validate_target_app_path(Path::new("/Applications/RabbitControl")).is_err());
    assert!(validate_target_app_path(Path::new("/Applications")).is_err());
    assert!(validate_daemon_target_app_path(Path::new("/tmp/Evil.app")).is_err());
    assert!(validate_daemon_target_app_path(Path::new("/Applications/RabbitControl.app")).is_ok());

    // Daemon DMG path whitelist blocks root-only system files (eliminating SHA-256 oracle).
    assert!(validate_daemon_dmg_path(Path::new("/etc/master.passwd")).is_err());
    assert!(validate_daemon_dmg_path(Path::new("/tmp/not-rc.dmg")).is_err());
    assert!(validate_daemon_dmg_path(Path::new("/tmp/rc-upd-test.dmg")).is_ok());
}

#[test]
fn parse_headers_resets_across_redirects_and_parses_sidecar() {
    let headers =
        "HTTP/2 302\r\ncontent-length: 128\r\n\r\nHTTP/2 200\r\nContent-Length: 42190848\r\n";
    assert_eq!(parse_last_content_length(headers), 42_190_848);

    // Chunked final response must NOT inherit redirect's Content-Length.
    let chunked_final =
        "HTTP/1.1 302 Found\r\nContent-Length: 215\r\n\r\nHTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n";
    assert_eq!(parse_last_content_length(chunked_final), 0);

    // Multi-byte UTF-8 header straddling byte index 5 must never panic.
    let utf8_headers = "HTTP/2 200\r\nX-A中: 1\r\nContent-Length: 1024\r\n";
    assert_eq!(parse_last_content_length(utf8_headers), 1024);

    let sidecar = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef  RabbitControl-v0.1.10-macos-arm64.dmg\n";
    assert_eq!(
        parse_single_sha256_sidecar(sidecar).as_deref(),
        Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
    );
}

#[cfg(unix)]
#[test]
fn verify_regular_file_sha256_rejects_symlink_and_mismatch() {
    use std::os::unix::fs::symlink;
    let dir = std::env::temp_dir().join(format!("rc-upd-test-{}", random_hex8()));
    create_private_dir_0700(&dir).unwrap();
    let real = dir.join("rc-pkg.dmg");
    fs::write(&real, b"hello-update-dmg").unwrap();
    let mut h = Sha256::new();
    h.update(b"hello-update-dmg");
    let good_sha = crate::service_ipc::encode_hex_lower(&h.finalize());

    assert_eq!(
        verify_regular_file_sha256(&real, &good_sha, MAX_UPDATE_PACKAGE_BYTES).unwrap(),
        16
    );
    let err =
        verify_regular_file_sha256(&real, &"0".repeat(64), MAX_UPDATE_PACKAGE_BYTES).unwrap_err();
    assert!(
        !err.contains(&good_sha),
        "SHA-256 error must never echo actual file digest"
    );

    let link = dir.join("rc-link.dmg");
    symlink(&real, &link).unwrap();
    assert!(verify_regular_file_sha256(&link, &good_sha, MAX_UPDATE_PACKAGE_BYTES).is_err());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn build_curl_proxy_config_formats_noproxy_socks5h_http_and_escapes_credentials() {
    use rc_client_core::proxy::{ProxyProtocol, ResolvedProxy};

    assert_eq!(build_curl_proxy_config(None).unwrap(), "noproxy = \"*\"\n");

    let socks = ResolvedProxy {
        protocol: ProxyProtocol::Socks5,
        host: "proxy.corp.local".to_string(),
        port: 1080,
        username: Some("alice".to_string()),
        password: Some("p\"a\\ss".to_string()),
    };
    let cfg = build_curl_proxy_config(Some(&socks)).unwrap();
    assert_eq!(
        cfg,
        "proxy = \"socks5h://proxy.corp.local:1080\"\nproxy-user = \"alice:p\\\"a\\\\ss\"\n"
    );

    let ipv6_http = ResolvedProxy {
        protocol: ProxyProtocol::Http,
        host: "::1".to_string(),
        port: 8080,
        username: None,
        password: None,
    };
    assert_eq!(
        build_curl_proxy_config(Some(&ipv6_http)).unwrap(),
        "proxy = \"http://[::1]:8080\"\n"
    );

    // SOCKS5 用户名含冒号与 curl proxy-user 分隔符冲突时必须 fail-closed 且不泄露密码。
    let colon_user = ResolvedProxy {
        protocol: ProxyProtocol::Socks5,
        host: "proxy.corp.local".to_string(),
        port: 1080,
        username: Some("corp:alice".to_string()),
        password: Some("TopSecret999".to_string()),
    };
    let err = build_curl_proxy_config(Some(&colon_user)).unwrap_err();
    assert!(!err.contains("TopSecret999"));
    assert!(!err.contains("corp:alice"));
}

#[test]
fn resolve_current_app_version_snapshot_stays_immutable_after_plist_replacement() {
    let root = std::env::temp_dir().join(format!("rc-upd-ver-snap-{}", random_hex8()));
    let contents = root.join("RabbitControl.app/Contents");
    let macos = contents.join("MacOS");
    fs::create_dir_all(&macos).unwrap();
    let exe = macos.join("RabbitControl");
    fs::write(&exe, b"old-bin").unwrap();
    let plist = contents.join("Info.plist");
    fs::write(
        &plist,
        "<dict><key>CFBundleShortVersionString</key><string>0.2.6</string></dict>",
    )
    .unwrap();

    let slot = OnceLock::new();
    let v1 = resolve_cached_app_version_in(&slot, || Some(exe.clone()));
    assert_eq!(v1, "0.2.6");

    // 模拟后台热替换 .app 后磁盘 Info.plist 变为新版 0.2.7
    fs::write(
        &plist,
        "<dict><key>CFBundleShortVersionString</key><string>0.2.7</string></dict>",
    )
    .unwrap();
    let v2 = resolve_cached_app_version_in(&slot, || Some(exe.clone()));
    assert_eq!(v2, "0.2.6");
    assert_eq!(resolve_app_version_for_exe(Some(&exe)), "0.2.7");

    let _ = fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn notify_gui_restart_if_outdated_checks_fingerprint_and_skips_when_absent_or_up_to_date() {
    use crate::service_ipc::{read_or_create_ipc_secret, IpcServer, ServiceSessionType};
    use std::sync::atomic::AtomicUsize;

    let root = std::env::temp_dir().join(format!("rc-upd-gui-probe-{}", random_hex8()));
    let run_dir = root.join("run");
    fs::create_dir_all(&run_dir).unwrap();
    let sock = run_dir.join("gui.sock");
    let secret_path = run_dir.join("ipc.secret");
    let secret = read_or_create_ipc_secret(&secret_path).unwrap();

    // 1) gui.sock 不存在时静默跳过。
    assert!(!notify_gui_restart_if_outdated(
        &sock,
        &secret_path,
        Some("sha_new")
    ));

    // 2) 指纹一致时不发 RestartForUpgrade。
    let restart_hits = Arc::new(AtomicUsize::new(0));
    let hits_same = Arc::clone(&restart_hits);
    let mut srv_same = IpcServer::bind(sock.clone(), secret.clone(), move |req| match req {
        ServiceRequest::Ping => ServiceResponse::Pong {
            pid: 10,
            session_type: ServiceSessionType::Standalone,
            binary_sha256: Some("sha_new".to_string()),
            app_version: Some("0.2.7".to_string()),
        },
        ServiceRequest::RestartForUpgrade => {
            hits_same.fetch_add(1, Ordering::AcqRel);
            ServiceResponse::Ok
        }
        _ => ServiceResponse::Ok,
    })
    .unwrap();
    assert!(!notify_gui_restart_if_outdated(
        &sock,
        &secret_path,
        Some("sha_new")
    ));
    assert_eq!(restart_hits.load(Ordering::Acquire), 0);
    srv_same.stop();

    // 3) 指纹不一致时发送 RestartForUpgrade。
    let hits_diff = Arc::clone(&restart_hits);
    let mut srv_diff = IpcServer::bind(sock.clone(), secret.clone(), move |req| match req {
        ServiceRequest::Ping => ServiceResponse::Pong {
            pid: 11,
            session_type: ServiceSessionType::Standalone,
            binary_sha256: Some("sha_old".to_string()),
            app_version: Some("0.2.6".to_string()),
        },
        ServiceRequest::RestartForUpgrade => {
            hits_diff.fetch_add(1, Ordering::AcqRel);
            ServiceResponse::Ok
        }
        _ => ServiceResponse::Ok,
    })
    .unwrap();
    assert!(notify_gui_restart_if_outdated(
        &sock,
        &secret_path,
        Some("sha_new")
    ));
    assert_eq!(restart_hits.load(Ordering::Acquire), 1);
    srv_diff.stop();

    // 4) 旧前台返回 busy 时仍安全返回 true 且不 panic。
    let hits_busy = Arc::clone(&restart_hits);
    let mut srv_busy = IpcServer::bind(sock.clone(), secret, move |req| match req {
        ServiceRequest::Ping => ServiceResponse::Pong {
            pid: 12,
            session_type: ServiceSessionType::Standalone,
            binary_sha256: Some("sha_old".to_string()),
            app_version: Some("0.2.6".to_string()),
        },
        ServiceRequest::RestartForUpgrade => {
            hits_busy.fetch_add(1, Ordering::AcqRel);
            ServiceResponse::Error {
                message: "active_session_busy".to_string(),
            }
        }
        _ => ServiceResponse::Ok,
    })
    .unwrap();
    assert!(notify_gui_restart_if_outdated(
        &sock,
        &secret_path,
        Some("sha_new")
    ));
    assert_eq!(restart_hits.load(Ordering::Acquire), 2);
    srv_busy.stop();

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn daemon_update_readiness_and_ipc_error_formatting_enforce_fail_closed_guidance() {
    // 独立模式或 daemon 正常运行均放行。
    assert!(check_daemon_update_readiness(false, false, false).is_ok());
    assert!(check_daemon_update_readiness(false, false, true).is_ok());
    assert!(check_daemon_update_readiness(true, true, true).is_ok());

    // 已安装系统服务但 socket 不存在：fail-closed 并提示修复服务。
    let err_missing = check_daemon_update_readiness(true, false, false).unwrap_err();
    assert!(err_missing.contains("未运行"));
    assert!(err_missing.contains("修复并重载服务"));

    // 已安装系统服务、磁盘存在孤儿死 socket 但 daemon 未响应：必须 fail-closed，不能穿透报裸 os error 61。
    let err_stale = check_daemon_update_readiness(true, false, true).unwrap_err();
    assert!(err_stale.contains("socket 无响应"));
    assert!(err_stale.contains("修复并重载服务"));

    // IPC 连接竞态错误包装：保留底层摘要同时提供明确恢复指引。
    let wrapped = format_daemon_update_ipc_error(
        "连接本地服务失败 /Library/Application Support/RabbitControl/run/daemon.sock: Connection refused (os error 61)",
    );
    assert!(wrapped.contains("修复并重载服务"));
    assert!(wrapped.contains("Connection refused"));

    // 业务类错误原样透传。
    let biz = format_daemon_update_ipc_error("已有更新安装任务正在执行，请稍候");
    assert_eq!(biz, "已有更新安装任务正在执行，请稍候");
}
