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

#[test]
fn fetch_latest_release_tries_mirror_first_and_falls_back_on_err_or_html() {
    use crate::updater::parse_github_release_json;

    let valid_release_json = r#"{"tag_name":"v0.2.99","body":"ok","assets":[]}"#;

    // 1) 配置镜像且镜像返回合法 JSON：绝不发直连请求（避免受限网络 15-25s 死等）
    let mut visited = Vec::new();
    let ok = super::fetch_latest_release_with("https://mirror.example.com/", |url| {
        visited.push(url.to_string());
        parse_github_release_json(valid_release_json)
    })
    .expect("mirror success should return immediately");
    assert_eq!(ok.version, "0.2.99");
    assert_eq!(visited.len(), 1);
    assert!(visited[0].starts_with("https://mirror.example.com/"));

    // 2) 镜像返回 HTTP 200 HTML（仅代理下载不支持 api.github.com）：解析失败后自动回退直连 GitHub
    let mut visited_html = Vec::new();
    let fallback_html = super::fetch_latest_release_with("https://mirror.example.com/", |url| {
        visited_html.push(url.to_string());
        let body = if url.starts_with("https://mirror.example.com/") {
            "<html><body>404 proxy error</body></html>"
        } else {
            r#"{"tag_name":"v0.2.98","body":"direct","assets":[]}"#
        };
        parse_github_release_json(body)
    })
    .expect("HTTP 200 HTML from mirror must fall back to direct GitHub");
    assert_eq!(fallback_html.version, "0.2.98");
    assert_eq!(visited_html.len(), 2);
    assert!(visited_html[0].starts_with("https://mirror.example.com/"));
    assert!(visited_html[1].starts_with("https://api.github.com/"));

    // 3) 镜像与直连均失败：双向错误上下文完整保留
    let err_both =
        super::fetch_latest_release_with::<(), _>("https://mirror.example.com/", |url| {
            if url.starts_with("https://mirror.example.com/") {
                Err("mirror 502".to_string())
            } else {
                Err("direct timeout".to_string())
            }
        })
        .unwrap_err();
    assert!(err_both.contains("mirror 502"));
    assert!(err_both.contains("direct timeout"));

    // 4) 未配置镜像时仅直连一次
    let mut visited3 = Vec::new();
    let direct_only = super::fetch_latest_release_with("", |url| {
        visited3.push(url.to_string());
        parse_github_release_json(r#"{"tag_name":"v0.2.97","body":"","assets":[]}"#)
    })
    .expect("direct without mirror should succeed");
    assert_eq!(direct_only.version, "0.2.97");
    assert_eq!(visited3.len(), 1);
    assert!(visited3[0].starts_with("https://api.github.com/"));
}

#[test]
fn swap_staged_app_preserves_backup_dir_on_double_failure_and_cleans_otherwise() {
    use super::install_and_verify::{swap_staged_app_with_rollback, StageDirGuard};

    let root = std::env::temp_dir().join(format!(
        "rc-b4-rollback-{}-{}",
        std::process::id(),
        random_hex8()
    ));
    let stage = root.join("stage");
    fs::create_dir_all(&stage).unwrap();
    let target = root.join("RabbitControl.app");
    let staging_new = stage.join("RabbitControl.app");
    let backup_old = stage.join("RabbitControl.app.bak");
    fs::write(&target, "old-app").unwrap();
    fs::write(&staging_new, "new-app").unwrap();

    // 双重失败：备份成功，但新包替换失败且回滚也失败 → StageDirGuard 绝不得删除 stage 目录与 .bak！
    let err = {
        let mut guard = StageDirGuard::new(stage.clone());
        let mut call_idx = 0usize;
        swap_staged_app_with_rollback(
            &staging_new,
            &target,
            &backup_old,
            true,
            &mut guard,
            |from, to| {
                call_idx += 1;
                if call_idx == 1 {
                    fs::rename(from, to)
                } else {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "simulated failure",
                    ))
                }
            },
        )
        .unwrap_err()
    };
    assert!(err.contains("已保留旧版本备份于"), "err={err}");
    assert!(
        backup_old.exists(),
        "backup must survive StageDirGuard drop on double failure"
    );

    // 正常单次失败（回滚成功）：StageDirGuard 正常清理 stage 目录，旧应用回到 target
    fs::rename(&backup_old, &target).unwrap();
    let stage2 = root.join("stage2");
    fs::create_dir_all(&stage2).unwrap();
    let staging_new2 = stage2.join("RabbitControl.app");
    let backup_old2 = stage2.join("RabbitControl.app.bak");
    fs::write(&staging_new2, "new-app-2").unwrap();
    let err2 = {
        let mut guard = StageDirGuard::new(stage2.clone());
        let mut call_idx = 0usize;
        swap_staged_app_with_rollback(
            &staging_new2,
            &target,
            &backup_old2,
            true,
            &mut guard,
            |from, to| {
                call_idx += 1;
                if call_idx == 2 {
                    Err(std::io::Error::other("replace fail"))
                } else {
                    fs::rename(from, to)
                }
            },
        )
        .unwrap_err()
    };
    assert!(err2.contains("已回滚旧版本"), "err2={err2}");
    assert!(target.exists(), "old app must be restored");
    assert!(
        !stage2.exists(),
        "stage2 must be cleaned up when rollback succeeds"
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn reconcile_daemon_install_status_handles_running_succeeded_failed_and_legacy_daemon() {
    use super::install_and_verify::{is_ipc_timeout_error, reconcile_daemon_install_status_with};
    use crate::service_ipc::{DaemonUpdateInstallStatus, ServiceResponse};

    assert!(is_ipc_timeout_error(
        "读取 IPC 响应超时: Resource temporarily unavailable (os error 35)"
    ));
    assert!(is_ipc_timeout_error(
        "读取 IPC 响应失败: Resource temporarily unavailable (os error 35)"
    ));
    assert!(!is_ipc_timeout_error(
        "连接本地服务失败: Connection refused"
    ));

    let sha = "a".repeat(64);

    // 1) Running -> Succeeded：消除 120s 超时状态分叉，返回 Ok(())
    let mut polls = 0usize;
    let res = reconcile_daemon_install_status_with(
        &sha,
        "读取 IPC 响应超时: EAGAIN",
        Duration::from_millis(200),
        Duration::from_millis(5),
        || {
            polls += 1;
            if polls < 3 {
                Ok(ServiceResponse::InstallUpdateStatus(
                    DaemonUpdateInstallStatus::Running {
                        expected_sha256: sha.clone(),
                        started_at_unix_sec: 1_700_000_000,
                    },
                ))
            } else {
                Ok(ServiceResponse::InstallUpdateStatus(
                    DaemonUpdateInstallStatus::Succeeded {
                        expected_sha256: sha.clone(),
                    },
                ))
            }
        },
    );
    assert!(res.is_ok());
    assert_eq!(polls, 3);

    // 2) Running -> Failed：精准透传后台真实错误
    let err_failed = reconcile_daemon_install_status_with(
        &sha,
        "读取 IPC 响应超时: EAGAIN",
        Duration::from_millis(100),
        Duration::from_millis(5),
        || {
            Ok(ServiceResponse::InstallUpdateStatus(
                DaemonUpdateInstallStatus::Failed {
                    expected_sha256: sha.clone(),
                    message: "codesign mismatch".to_string(),
                },
            ))
        },
    )
    .unwrap_err();
    assert_eq!(err_failed, "codesign mismatch");

    // 3) 持续 Running 耗尽对账预算：明确提示仍在安装、切勿重复触发
    let err_still_running = reconcile_daemon_install_status_with(
        &sha,
        "读取 IPC 响应超时: EAGAIN",
        Duration::from_millis(20),
        Duration::from_millis(5),
        || {
            Ok(ServiceResponse::InstallUpdateStatus(
                DaemonUpdateInstallStatus::Running {
                    expected_sha256: sha.clone(),
                    started_at_unix_sec: 1_700_000_000,
                },
            ))
        },
    )
    .unwrap_err();
    assert!(err_still_running.contains("仍在安装更新"));

    // 4) 旧版 rc-daemon 不认识 GetInstallUpdateStatus 返回解析错误、ServiceResponse::Ok、Idle 或 SHA 不匹配：立即回退原超时错误
    for (label, resp) in [
        (
            "legacy_parse_err",
            ServiceResponse::Error {
                message: "IPC 请求解析失败: unknown variant `get_install_update_status`"
                    .to_string(),
            },
        ),
        ("legacy_ok", ServiceResponse::Ok),
        (
            "idle",
            ServiceResponse::InstallUpdateStatus(DaemonUpdateInstallStatus::Idle),
        ),
        (
            "sha_mismatch",
            ServiceResponse::InstallUpdateStatus(DaemonUpdateInstallStatus::Succeeded {
                expected_sha256: "b".repeat(64),
            }),
        ),
    ] {
        let mut count = 0usize;
        let err = reconcile_daemon_install_status_with(
            &sha,
            "读取 IPC 响应超时: EAGAIN",
            Duration::from_millis(100),
            Duration::from_millis(5),
            || {
                count += 1;
                Ok(resp.clone())
            },
        )
        .unwrap_err();
        assert_eq!(count, 1, "{label} must abort reconciliation immediately");
        assert!(err.contains("读取 IPC 响应超时"), "{label}: {err}");
    }

    // 5) 线协议 serde_json 往返验证（覆盖内部标记嵌套与全部 4 种 DaemonUpdateInstallStatus 变体）
    let req_json = serde_json::to_string(&ServiceRequest::GetInstallUpdateStatus).unwrap();
    let req_back: ServiceRequest = serde_json::from_str(&req_json).unwrap();
    assert_eq!(req_back, ServiceRequest::GetInstallUpdateStatus);

    for status in [
        DaemonUpdateInstallStatus::Idle,
        DaemonUpdateInstallStatus::Running {
            expected_sha256: sha.clone(),
            started_at_unix_sec: 1_700_000_000,
        },
        DaemonUpdateInstallStatus::Succeeded {
            expected_sha256: sha.clone(),
        },
        DaemonUpdateInstallStatus::Failed {
            expected_sha256: sha.clone(),
            message: "verify failed".to_string(),
        },
    ] {
        let resp = ServiceResponse::InstallUpdateStatus(status);
        let wire = serde_json::to_string(&resp).expect("serialize InstallUpdateStatus");
        let back: ServiceResponse =
            serde_json::from_str(&wire).expect("deserialize InstallUpdateStatus");
        assert_eq!(back, resp);
    }
}

#[cfg(target_os = "macos")]
#[test]
fn osascript_install_script_preserves_backup_on_rollback_failure_and_quotes_paths() {
    let (shell_cmd, script) = super::install_and_verify::build_osascript_install_script(
        "/tmp/stage dir/Rabbit's.app",
        "/Applications/My Apps",
        "/Applications/My Apps/RabbitControl.app",
        "0.2.66",
        super::DEV_CERT_LEAF_SHA1,
    );
    assert!(shell_cmd.contains("KEEP_STAGE=0;"));
    assert!(shell_cmd.contains(
        "trap 'if [ \"$KEEP_STAGE\" = \"0\" ]; then /bin/rm -rf \"$ROOT_STAGE\"; fi' EXIT;"
    ));
    assert!(shell_cmd.contains("if ! /bin/mv \"$ROOT_STAGE/RabbitControl.app.bak\""));
    assert!(shell_cmd.contains("KEEP_STAGE=1;"));
    assert!(shell_cmd.contains("rollback failed, backup preserved at"));
    assert!(script.starts_with("do shell script \""));
    assert!(script.ends_with("\" with administrator privileges\n"));
    assert!(shell_cmd.contains("Rabbit'\\''s.app"));
}

#[test]
fn update_target_platform_normalizes_supported_os_and_rejects_others() {
    use super::{
        UpdateTargetPlatform, GITHUB_LATEST_RELEASE_URL, WINDOWS_GITHUB_LATEST_RELEASE_URL,
    };

    assert_eq!(
        UpdateTargetPlatform::from_os("macos"),
        Some(UpdateTargetPlatform::Macos)
    );
    assert_eq!(
        UpdateTargetPlatform::from_os("Darwin"),
        Some(UpdateTargetPlatform::Macos)
    );
    assert_eq!(
        UpdateTargetPlatform::from_os("windows"),
        Some(UpdateTargetPlatform::Windows)
    );
    assert_eq!(
        UpdateTargetPlatform::from_os("WIN32"),
        Some(UpdateTargetPlatform::Windows)
    );
    assert_eq!(UpdateTargetPlatform::from_os("android"), None);
    assert_eq!(UpdateTargetPlatform::from_os("ios"), None);
    assert_eq!(UpdateTargetPlatform::from_os("linux"), None);
    assert_eq!(UpdateTargetPlatform::from_os(""), None);

    assert_eq!(
        UpdateTargetPlatform::from_optional_os(None),
        Ok(UpdateTargetPlatform::Macos)
    );
    assert_eq!(
        UpdateTargetPlatform::from_optional_os(Some("  ")),
        Ok(UpdateTargetPlatform::Macos)
    );
    assert_eq!(
        UpdateTargetPlatform::from_optional_os(Some("windows")),
        Ok(UpdateTargetPlatform::Windows)
    );
    assert!(UpdateTargetPlatform::from_optional_os(Some("android")).is_err());

    assert_eq!(
        UpdateTargetPlatform::Macos.latest_release_api_url(),
        GITHUB_LATEST_RELEASE_URL
    );
    assert_eq!(
        UpdateTargetPlatform::Windows.latest_release_api_url(),
        WINDOWS_GITHUB_LATEST_RELEASE_URL
    );
    assert_eq!(
        UpdateTargetPlatform::Macos.sidecar_asset_extension(),
        ".dmg"
    );
    assert_eq!(
        UpdateTargetPlatform::Windows.sidecar_asset_extension(),
        ".exe"
    );
}

#[test]
fn select_asset_for_platform_matches_windows_setup_exe_and_rejects_zip_and_wrong_arch() {
    use super::{select_asset_for_platform, UpdateTargetPlatform};
    use crate::updater::{ReleaseAsset, ReleaseInfo};

    let release = ReleaseInfo {
        version: "0.2.20".to_string(),
        tag: "v0.2.20".to_string(),
        title: "v0.2.20".to_string(),
        notes: String::new(),
        published_at: String::new(),
        html_url: "https://github.com/TokenBoom/rabbitcontrol-win/releases/tag/v0.2.20".to_string(),
        assets: vec![
            ReleaseAsset {
                name: "rabbitcontrol-win-v0.2.20.zip".to_string(),
                download_url: "https://github.com/TokenBoom/rabbitcontrol-win/releases/download/v0.2.20/rabbitcontrol-win-v0.2.20.zip".to_string(),
                size: 100,
                sha256: Some("a".repeat(64)),
            },
            ReleaseAsset {
                name: "rabbitcontrol-win-v0.2.20-setup.exe".to_string(),
                download_url: "https://github.com/TokenBoom/rabbitcontrol-win/releases/download/v0.2.20/rabbitcontrol-win-v0.2.20-setup.exe".to_string(),
                size: 200,
                sha256: Some("b".repeat(64)),
            },
        ],
    };

    let x64 = select_asset_for_platform(&release, UpdateTargetPlatform::Windows, "x86_64")
        .expect("x86_64 应匹配 setup.exe");
    assert_eq!(x64.name, "rabbitcontrol-win-v0.2.20-setup.exe");

    let amd64 = select_asset_for_platform(&release, UpdateTargetPlatform::Windows, "amd64")
        .expect("amd64 归一化后应匹配 setup.exe");
    assert_eq!(amd64.name, "rabbitcontrol-win-v0.2.20-setup.exe");

    assert!(
        select_asset_for_platform(&release, UpdateTargetPlatform::Windows, "aarch64").is_none(),
        "Windows ARM64 不得错误匹配 x64 安装包"
    );

    let zip_only = ReleaseInfo {
        assets: vec![release.assets[0].clone()],
        ..release.clone()
    };
    assert!(
        select_asset_for_platform(&zip_only, UpdateTargetPlatform::Windows, "x86_64").is_none(),
        "远程静默更新绝不能回退到 .zip 便携包"
    );

    let arm_release = ReleaseInfo {
        assets: vec![
            release.assets[1].clone(),
            ReleaseAsset {
                name: "rabbitcontrol-win-v0.2.20-arm64-setup.exe".to_string(),
                download_url: "https://github.com/TokenBoom/rabbitcontrol-win/releases/download/v0.2.20/rabbitcontrol-win-v0.2.20-arm64-setup.exe".to_string(),
                size: 210,
                sha256: Some("c".repeat(64)),
            },
        ],
        ..release
    };
    let arm_picked =
        select_asset_for_platform(&arm_release, UpdateTargetPlatform::Windows, "arm64")
            .expect("存在显式 arm64 安装包时应匹配");
    assert_eq!(arm_picked.name, "rabbitcontrol-win-v0.2.20-arm64-setup.exe");
}

#[test]
fn fetch_latest_release_for_url_with_targets_windows_repo_with_mirror_fallback() {
    use super::{fetch_latest_release_for_url_with, WINDOWS_GITHUB_LATEST_RELEASE_URL};

    let mut seen = Vec::new();
    let res = fetch_latest_release_for_url_with(
        WINDOWS_GITHUB_LATEST_RELEASE_URL,
        "https://mirror.example.com/",
        |url| {
            seen.push(url.to_string());
            if url.starts_with("https://mirror.example.com/") {
                Err("mirror down".to_string())
            } else {
                Ok("win-ok")
            }
        },
    )
    .expect("镜像失败后应回退 Windows 官方 API");
    assert_eq!(res, "win-ok");
    assert_eq!(
        seen,
        vec![
            format!("https://mirror.example.com/{WINDOWS_GITHUB_LATEST_RELEASE_URL}"),
            WINDOWS_GITHUB_LATEST_RELEASE_URL.to_string(),
        ]
    );
}
