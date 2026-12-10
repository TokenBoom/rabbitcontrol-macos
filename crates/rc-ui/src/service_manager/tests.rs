use super::plist::{render_launchctl_bootstrap_with_retry, render_launchctl_wait_unloaded};
use super::*;
use crate::config_paths::ENV_DAEMON_MODE;

#[test]
fn renders_valid_plists_with_dual_session_and_xml_escaping() {
    let daemon_bin = Path::new("/Applications/RabbitControl & Dev.app/Contents/MacOS/rc-daemon");
    let agent_bin = Path::new("/Applications/RabbitControl & Dev.app/Contents/MacOS/rc-host-agent");
    let stop_path = Path::new("/Library/Application Support/RabbitControl/run/manual-stop");
    let daemon_log_dir = Path::new(permissions::MACOS_SYSTEM_LOG_DIR);
    let cfg_dir = Path::new("/Library/Application Support/RabbitControl");

    let expected_soft_limits = concat!(
        "<key>SoftResourceLimits</key>\n",
        "    <dict>\n",
        "        <key>NumberOfFiles</key>\n",
        "        <integer>4096</integer>\n",
        "    </dict>",
    );
    let expected_hard_limits = concat!(
        "<key>HardResourceLimits</key>\n",
        "    <dict>\n",
        "        <key>NumberOfFiles</key>\n",
        "        <integer>8192</integer>\n",
        "    </dict>",
    );

    let d = render_daemon_plist(daemon_bin, stop_path, daemon_log_dir, cfg_dir, Some(501));
    assert!(d.contains(DAEMON_LABEL));
    assert!(d.contains("RabbitControl &amp; Dev.app"));
    assert!(d.contains("<key>PathState</key>"));
    assert!(d.contains("<false/>"));
    assert!(d.contains(APP_BUNDLE_ID));
    assert!(d.contains("<key>RC_SERVICE_OWNER_UID</key>"));
    assert!(d.contains("<string>501</string>"));
    assert!(d.contains("/Library/Logs/RabbitControl/daemon.stdout.log"));
    assert!(d.contains("/Library/Logs/RabbitControl/daemon.stderr.log"));
    assert!(!d.contains("/Library/Application Support/RabbitControl/logs/daemon"));
    assert!(d.contains(expected_soft_limits));
    assert!(d.contains(expected_hard_limits));
    assert!(d.contains("<key>ThrottleInterval</key>\n    <integer>10</integer>"));

    let a = render_agent_plist(agent_bin, stop_path, cfg_dir, Some(501));
    assert!(a.contains(AGENT_LABEL));
    assert!(a.contains("<string>LoginWindow</string>"));
    assert!(a.contains("<string>Aqua</string>"));
    assert!(a.contains("<string>Interactive</string>"));
    assert!(a.contains(ENV_DAEMON_MODE));
    assert!(a.contains("<key>RC_SERVICE_OWNER_UID</key>"));
    assert!(!a.contains("<key>StandardOutPath</key>"));
    assert!(!a.contains("<key>StandardErrorPath</key>"));
    assert!(a.contains(expected_soft_limits));
    assert!(a.contains(expected_hard_limits));
    assert!(a.contains("<key>ThrottleInterval</key>\n    <integer>10</integer>"));
    assert!(!is_plist_security_outdated(&d, &a, cfg_dir));

    #[cfg(target_os = "macos")]
    {
        use std::io::Write;
        use std::process::{Command, Stdio};
        for (name, xml) in [("daemon", &d), ("agent", &a)] {
            let mut child = Command::new("plutil")
                .args(["-lint", "-s", "-"])
                .stdin(Stdio::piped())
                .spawn()
                .expect("spawn plutil");
            child
                .stdin
                .as_mut()
                .expect("plutil stdin")
                .write_all(xml.as_bytes())
                .expect("write plist to plutil");
            let status = child.wait().expect("wait plutil");
            assert!(status.success(), "{name} plist XML must pass plutil -lint");
        }
    }
}

#[test]
fn parses_fdesetup_and_shell_quotes() {
    assert!(parse_fdesetup_output("FileVault is On.\n"));
    assert!(!parse_fdesetup_output("FileVault is Off.\n"));
    assert!(!parse_fdesetup_output(""));

    assert_eq!(shell_quote_posix("a'b c"), "'a'\\''b c'");
}

#[test]
fn locates_app_bundle_only_when_both_daemons_present() {
    use rand::rngs::OsRng;
    use rand::RngCore;
    let mut b = [0u8; 8];
    OsRng.fill_bytes(&mut b);
    let root = std::env::temp_dir().join(format!(
        "rc-ui-bundle-test-{}.app",
        crate::service_ipc::encode_hex_lower(&b)
    ));
    let macos = root.join("Contents/MacOS");
    std::fs::create_dir_all(&macos).unwrap();
    let gui_exe = macos.join("RabbitControl");
    std::fs::write(&gui_exe, b"gui").unwrap();
    assert!(locate_app_bundle_from_exe(&gui_exe).is_none());

    std::fs::write(macos.join("rc-daemon"), b"d").unwrap();
    std::fs::write(macos.join("rc-host-agent"), b"a").unwrap();
    assert_eq!(locate_app_bundle_from_exe(&gui_exe), Some(root.clone()));

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn parses_plist_program_path_with_xml_escaping_and_rejects_invalid() {
    let daemon_bin = Path::new("/Applications/RabbitControl & Dev.app/Contents/MacOS/rc-daemon");
    let stop_path = Path::new("/Library/Application Support/RabbitControl/run/manual-stop");
    let log_dir = Path::new(permissions::MACOS_SYSTEM_LOG_DIR);
    let cfg_dir = Path::new("/Library/Application Support/RabbitControl");

    let plist = render_daemon_plist(daemon_bin, stop_path, log_dir, cfg_dir, Some(501));
    assert_eq!(
        parse_plist_program_path(&plist),
        Some(daemon_bin.to_path_buf())
    );

    assert_eq!(unescape_xml("a&amp;lt;b"), "a&lt;b");
    assert_eq!(unescape_xml("a & b &amp; c"), "a & b & c");
    assert!(parse_plist_program_path("<dict></dict>").is_none());
    assert!(parse_plist_program_path(
        "<key>ProgramArguments</key><array><string>   </string></array>"
    )
    .is_none());
}

#[test]
fn needs_binary_upgrade_and_bundle_mismatch_checks() {
    assert!(!needs_binary_upgrade(Some("abc"), ""));
    assert!(needs_binary_upgrade(None, "abc"));
    assert!(needs_binary_upgrade(Some("old"), "new"));
    assert!(!needs_binary_upgrade(Some("same"), "same"));

    let cur_bundle = Path::new("/Applications/RabbitControl.app");
    let inside = Path::new("/Applications/RabbitControl.app/Contents/MacOS/rc-daemon");
    let sibling_prefix = Path::new("/Applications/RabbitControl.app.bak/Contents/MacOS/rc-daemon");
    let outside = Path::new("/Users/tester/Desktop/RabbitControl.app/Contents/MacOS/rc-daemon");
    assert!(!is_plist_pointing_to_other_bundle(inside, Some(cur_bundle)));
    assert!(is_plist_pointing_to_other_bundle(
        sibling_prefix,
        Some(cur_bundle)
    ));
    assert!(is_plist_pointing_to_other_bundle(outside, Some(cur_bundle)));
    assert!(!is_plist_pointing_to_other_bundle(outside, None));
}

#[cfg(unix)]
#[test]
fn request_restart_if_outdated_handles_match_mismatch_and_legacy_error() {
    use crate::service_ipc::{
        encode_hex_lower, read_or_create_ipc_secret, IpcServer, ServiceRequest, ServiceResponse,
    };
    use rand::rngs::OsRng;
    use rand::RngCore;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    let mut b = [0u8; 8];
    OsRng.fill_bytes(&mut b);
    let root = std::env::temp_dir().join(format!("rc-ui-upgrade-mgr-{}", encode_hex_lower(&b)));
    std::fs::create_dir_all(&root).unwrap();
    let sock = root.join("run/agent.sock");
    let secret_path = root.join("run/ipc.secret");
    let manual_stop = root.join("run/manual-stop");
    let secret = read_or_create_ipc_secret(&secret_path).unwrap();

    // 1) 未启动时返回 NotRunning
    assert_eq!(
        request_restart_if_outdated(&sock, &secret_path, "sha_new"),
        UpgradeRestartOutcome::NotRunning
    );

    // 2) 指纹一致时返回 UpToDate 且不触发重启
    let restarted = Arc::new(AtomicBool::new(false));
    let restarted_flag = Arc::clone(&restarted);
    let mut srv_ok = IpcServer::bind(sock.clone(), secret.clone(), move |req| match req {
        ServiceRequest::Ping => ServiceResponse::Pong {
            pid: 101,
            session_type: ServiceSessionType::Aqua,
            binary_sha256: Some("sha_new".to_string()),
            app_version: Some("0.2.7".to_string()),
        },
        ServiceRequest::RestartForUpgrade => {
            restarted_flag.store(true, Ordering::Release);
            ServiceResponse::Ok
        }
        _ => ServiceResponse::Error {
            message: "unexpected".to_string(),
        },
    })
    .unwrap();
    assert_eq!(
        request_restart_if_outdated(&sock, &secret_path, "sha_new"),
        UpgradeRestartOutcome::UpToDate
    );
    assert!(!restarted.load(Ordering::Acquire));
    srv_ok.stop();

    // 3) 指纹不一致时发送 RestartForUpgrade 且绝不创建 manual-stop
    let restarted2 = Arc::new(AtomicBool::new(false));
    let restarted2_flag = Arc::clone(&restarted2);
    let mut srv_outdated = IpcServer::bind(sock.clone(), secret.clone(), move |req| match req {
        ServiceRequest::Ping => ServiceResponse::Pong {
            pid: 202,
            session_type: ServiceSessionType::Aqua,
            binary_sha256: Some("sha_old".to_string()),
            app_version: Some("0.2.6".to_string()),
        },
        ServiceRequest::RestartForUpgrade => {
            restarted2_flag.store(true, Ordering::Release);
            ServiceResponse::Ok
        }
        _ => ServiceResponse::Error {
            message: "unexpected".to_string(),
        },
    })
    .unwrap();
    assert_eq!(
        request_restart_if_outdated(&sock, &secret_path, "sha_new"),
        UpgradeRestartOutcome::RestartRequested { old_pid: 202 }
    );
    assert!(restarted2.load(Ordering::Acquire));
    assert!(!manual_stop.exists());
    srv_outdated.stop();

    // 4) 旧版本后台（binary_sha256: None 且拒绝 RestartForUpgrade）返回 UnsupportedByLegacy
    let mut srv_legacy = IpcServer::bind(sock.clone(), secret, move |req| match req {
        ServiceRequest::Ping => ServiceResponse::Pong {
            pid: 303,
            session_type: ServiceSessionType::Aqua,
            binary_sha256: None,
            app_version: None,
        },
        ServiceRequest::RestartForUpgrade => ServiceResponse::Error {
            message: "unknown op".to_string(),
        },
        _ => ServiceResponse::Ok,
    })
    .unwrap();
    assert_eq!(
        request_restart_if_outdated(&sock, &secret_path, "sha_new"),
        UpgradeRestartOutcome::UnsupportedByLegacy { old_pid: 303 }
    );
    srv_legacy.stop();

    // 5) 服务端收到 RestartForUpgrade 后在写回 Ok 前提前断连（EOF / Err(_)），仍应视为 RestartRequested
    {
        use crate::service_ipc::ServiceResponse;
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;

        let listener = UnixListener::bind(&sock).unwrap();
        let eof_jh = std::thread::spawn(move || {
            // 连接 1：Ping -> 返回旧 SHA-256 的 Pong
            let (mut s1, _) = listener.accept().unwrap();
            let mut r1 = BufReader::new(s1.try_clone().unwrap());
            let mut line = String::new();
            let _ = r1.read_line(&mut line);
            let mut pong = serde_json::to_vec(&ServiceResponse::Pong {
                pid: 404,
                session_type: ServiceSessionType::Aqua,
                binary_sha256: Some("sha_old".to_string()),
                app_version: Some("0.2.6".to_string()),
            })
            .unwrap();
            pong.push(b'\n');
            s1.write_all(&pong).unwrap();
            s1.flush().unwrap();
            drop(s1);

            // 连接 2：RestartForUpgrade -> 读取请求后直接断开不写回，模拟进程退出竞态 EOF
            let (s2, _) = listener.accept().unwrap();
            let mut r2 = BufReader::new(s2);
            line.clear();
            let _ = r2.read_line(&mut line);
        });

        assert_eq!(
            request_restart_if_outdated(&sock, &secret_path, "sha_new"),
            UpgradeRestartOutcome::RestartRequested { old_pid: 404 }
        );
        eof_jh.join().unwrap();
    }

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn launchctl_reload_snippets_wait_unload_retry_bootstrap_and_pass_sh_syntax() {
    let wait_daemon = render_launchctl_wait_unloaded("system/com.rabbitcontrol.daemon");
    let wait_agent = render_launchctl_wait_unloaded("\"gui/$CONSOLE_UID/com.rabbitcontrol.agent\"");
    let boot_daemon = render_launchctl_bootstrap_with_retry(
        "system",
        "system/com.rabbitcontrol.daemon",
        "'/Library/LaunchDaemons/com.rabbitcontrol.daemon.plist'",
    );
    let boot_agent = render_launchctl_bootstrap_with_retry(
        "\"gui/$CONSOLE_UID\"",
        "\"gui/$CONSOLE_UID/com.rabbitcontrol.agent\"",
        "'/Library/LaunchAgents/com.rabbitcontrol.agent.plist'",
    );

    assert!(wait_daemon.contains("launchctl print system/com.rabbitcontrol.daemon"));
    assert!(wait_agent.contains("launchctl print \"gui/$CONSOLE_UID/com.rabbitcontrol.agent\""));
    assert!(boot_daemon.contains("launchctl enable system/com.rabbitcontrol.daemon"));
    assert!(boot_daemon.contains(
        "launchctl bootstrap system '/Library/LaunchDaemons/com.rabbitcontrol.daemon.plist'"
    ));
    assert!(boot_agent.contains("launchctl enable \"gui/$CONSOLE_UID/com.rabbitcontrol.agent\""));
    assert!(boot_agent.contains("launchctl bootstrap \"gui/$CONSOLE_UID\" '/Library/LaunchAgents/com.rabbitcontrol.agent.plist'"));

    #[cfg(unix)]
    {
        let full_script = format!(
            "set -e; CONSOLE_UID=501; {wait_daemon}; {wait_agent}; {boot_daemon}; {boot_agent}"
        );
        let status = std::process::Command::new("/bin/sh")
            .args(["-n", "-c", &full_script])
            .status()
            .expect("spawn /bin/sh -n");
        assert!(
            status.success(),
            "生成的 POSIX sh 脚本必须语法合法: {full_script}"
        );
    }
}

#[test]
fn service_status_report_backward_compatible_serde() {
    let legacy = serde_json::json!({
        "supported": true,
        "installed": true,
        "daemonRunning": true,
        "agentRunning": true,
        "proxyActive": true,
        "sessionType": "aqua",
        "filevaultEnabled": false,
        "appBundlePath": "/Applications/RabbitControl.app",
        "manualStopped": false,
        "message": null
    });
    let parsed: ServiceStatusReport =
        serde_json::from_value(legacy).expect("deserialize legacy ServiceStatusReport");
    assert_eq!(parsed.daemon_version, None);
    assert_eq!(parsed.agent_version, None);
    assert!(!parsed.daemon_outdated);
    assert!(!parsed.agent_outdated);

    let full = ServiceStatusReport {
        daemon_version: Some("0.1.13".to_string()),
        agent_version: None,
        daemon_outdated: true,
        agent_outdated: true,
        ..parsed
    };
    let encoded = serde_json::to_value(&full).expect("serialize ServiceStatusReport");
    assert_eq!(
        encoded.get("daemonVersion").and_then(|v| v.as_str()),
        Some("0.1.13")
    );
    assert_eq!(encoded.get("agentVersion"), Some(&serde_json::Value::Null));
    assert_eq!(
        encoded.get("daemonOutdated").and_then(|v| v.as_bool()),
        Some(true)
    );
    assert_eq!(
        encoded.get("agentOutdated").and_then(|v| v.as_bool()),
        Some(true)
    );
}

#[test]
fn resolve_pong_version_and_outdated_never_misreports_legacy_process() {
    // 未运行：版本为空且不标 outdated
    assert_eq!(
        resolve_pong_version_and_outdated(false, Some("0.2.7"), Some("sha_new"), Some("sha_new")),
        (None, false)
    );

    // 新版本且指纹一致：准确回传版本，不标 outdated
    assert_eq!(
        resolve_pong_version_and_outdated(true, Some("v0.2.7 "), Some("sha_new"), Some("sha_new")),
        (Some("0.2.7".to_string()), false)
    );

    // 旧版本有 app_version 且指纹不一致：保留旧版本号且标 outdated
    assert_eq!(
        resolve_pong_version_and_outdated(true, Some("0.2.6"), Some("sha_old"), Some("sha_new")),
        (Some("0.2.6".to_string()), true)
    );

    // 旧版本无 app_version 且无 SHA-256（或 SHA 不匹配）：outdated = true 且绝不可误填新版号
    assert_eq!(
        resolve_pong_version_and_outdated(true, None, None, Some("sha_new")),
        (None, true)
    );
    assert_eq!(
        resolve_pong_version_and_outdated(true, Some("   "), Some("sha_old"), Some("sha_new")),
        (None, true)
    );

    // 无 app_version 但 SHA-256 与磁盘一致：不标 outdated，版本保持 None 不猜测
    assert_eq!(
        resolve_pong_version_and_outdated(true, None, Some("sha_new"), Some("sha_new")),
        (None, false)
    );
}

#[cfg(unix)]
#[test]
fn ping_service_pong_reads_legacy_and_versioned_sockets_without_false_version() {
    use crate::service_ipc::{
        encode_hex_lower, read_or_create_ipc_secret, IpcServer, ServiceRequest, ServiceResponse,
    };
    use rand::rngs::OsRng;
    use rand::RngCore;

    let mut b = [0u8; 8];
    OsRng.fill_bytes(&mut b);
    let root = std::env::temp_dir().join(format!("rc-ui-pong-ver-{}", encode_hex_lower(&b)));
    std::fs::create_dir_all(&root).unwrap();
    let daemon_sock = root.join("run/daemon.sock");
    let agent_sock = root.join("run/agent.sock");
    let secret_path = root.join("run/ipc.secret");
    let secret = read_or_create_ipc_secret(&secret_path).unwrap();

    // 模拟旧版 daemon：未携带 app_version 与 binary_sha256
    let mut srv_daemon = IpcServer::bind(daemon_sock.clone(), secret.clone(), |req| match req {
        ServiceRequest::Ping => ServiceResponse::Pong {
            pid: 1001,
            session_type: ServiceSessionType::Standalone,
            binary_sha256: None,
            app_version: None,
        },
        _ => ServiceResponse::Ok,
    })
    .unwrap();

    // 模拟旧版 agent：携带旧 app_version 与旧 SHA-256
    let mut srv_agent = IpcServer::bind(agent_sock.clone(), secret, |req| match req {
        ServiceRequest::Ping => ServiceResponse::Pong {
            pid: 1002,
            session_type: ServiceSessionType::Aqua,
            binary_sha256: Some("sha_old".to_string()),
            app_version: Some("0.1.12".to_string()),
        },
        _ => ServiceResponse::Ok,
    })
    .unwrap();

    let (d_run, _, d_sha, d_ver) = ping_service_pong(&daemon_sock, &secret_path);
    assert_eq!(
        resolve_pong_version_and_outdated(
            d_run,
            d_ver.as_deref(),
            d_sha.as_deref(),
            Some("sha_new")
        ),
        (None, true)
    );

    let (a_run, a_sess, a_sha, a_ver) = ping_service_pong(&agent_sock, &secret_path);
    assert_eq!(a_sess, Some(ServiceSessionType::Aqua));
    assert_eq!(
        resolve_pong_version_and_outdated(
            a_run,
            a_ver.as_deref(),
            a_sha.as_deref(),
            Some("sha_new")
        ),
        (Some("0.1.12".to_string()), true)
    );

    srv_daemon.stop();
    srv_agent.stop();
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn reentry_guard_prevents_concurrent_wake_storm_and_resets_after_completion() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier};

    let in_flight = Arc::new(AtomicBool::new(false));
    let executed = Arc::new(AtomicUsize::new(0));
    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));

    let f1 = Arc::clone(&in_flight);
    let e1 = Arc::clone(&executed);
    let b_enter = Arc::clone(&entered);
    let b_rel = Arc::clone(&release);
    let worker = std::thread::spawn(move || {
        run_with_reentry_guard(&f1, || {
            e1.fetch_add(1, Ordering::AcqRel);
            b_enter.wait();
            b_rel.wait();
        })
    });

    // 等第一个唤醒进入临界区后，并发发起 8 次重复唤醒，必须全部立即被拦截。
    entered.wait();
    let mut skipped = 0usize;
    for _ in 0..8 {
        let ran = run_with_reentry_guard(&in_flight, || {
            executed.fetch_add(1, Ordering::AcqRel);
        });
        assert!(!ran, "并发重入唤醒必须被防重入守卫跳过");
        skipped += 1;
    }
    assert_eq!(skipped, 8);
    assert_eq!(executed.load(Ordering::Acquire), 1);

    release.wait();
    assert!(worker.join().unwrap(), "首个唤醒应成功执行并返回 true");
    assert!(!in_flight.load(Ordering::Acquire), "完成后守卫必须自动复位");

    // 复位后下一次唤醒应可正常执行；即使闭包 panic 也必须复位，不永久卡死。
    let panic_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = run_with_reentry_guard(&in_flight, || {
            panic!("simulated wake panic");
        });
    }));
    assert!(panic_res.is_err());
    assert!(
        !in_flight.load(Ordering::Acquire),
        "panic unwind 后防重入守卫也必须复位"
    );

    let ran_after = run_with_reentry_guard(&in_flight, || {
        executed.fetch_add(1, Ordering::AcqRel);
    });
    assert!(ran_after);
    assert_eq!(executed.load(Ordering::Acquire), 2);
}

#[test]
fn install_and_uninstall_scripts_eliminate_staff_2770_660_and_clean_secrets() {
    let sys_cfg = Path::new("/Library/Application Support/RabbitControl");
    let daemon_logs = Path::new(permissions::MACOS_SYSTEM_LOG_DIR);
    let user_cfg = Path::new("/Users/tester/.config/rabbitcontrol");
    let tmp_d = Path::new("/var/folders/xx/rc-svc-install/com.rabbitcontrol.daemon.plist");
    let tmp_a = Path::new("/var/folders/xx/rc-svc-install/com.rabbitcontrol.agent.plist");

    let install_sh = permissions::build_install_privilege_script(
        502,
        sys_cfg,
        daemon_logs,
        user_cfg,
        tmp_d,
        tmp_a,
        true,
    );
    assert!(!install_sh.contains(":20"), "安装脚本严禁出现 staff gid 20");
    assert!(!install_sh.contains("2770"), "安装脚本严禁出现 2770");
    assert!(!install_sh.contains("660"), "安装脚本严禁出现 660");
    assert!(
        !install_sh.contains("/dev/console"),
        "安装脚本不得依赖 /dev/console 猜测 UID"
    );
    assert!(install_sh.contains("TARGET_UID=502"));
    assert!(install_sh.contains("chown -Rh \"$TARGET_UID:0\""));
    assert!(install_sh
        .contains("find '/Library/Application Support/RabbitControl' -type d -exec chmod 700"));
    assert!(install_sh
        .contains("find '/Library/Application Support/RabbitControl' -type f -exec chmod 600"));
    assert!(install_sh.contains("chown -Rh root:wheel '/Library/Logs/RabbitControl'"));
    assert!(install_sh.contains("chmod 700 '/Library/Logs/RabbitControl'"));
    assert!(install_sh.contains("ipc.secret"));
    assert!(install_sh.contains("cp -P "));

    // 确认先 bootout 停旧服务，再清密钥/刷权限并 bootstrap 新服务，防止旧进程竞态回写。
    let bootout_pos = install_sh.find("launchctl bootout").unwrap();
    let rm_secret_pos = install_sh.find("ipc.secret").unwrap();
    let bootstrap_pos = install_sh.find("launchctl bootstrap").unwrap();
    assert!(bootout_pos < rm_secret_pos && rm_secret_pos < bootstrap_pos);

    let uninstall_sh =
        permissions::build_uninstall_privilege_script(502, 20, sys_cfg, daemon_logs, user_cfg);
    assert!(!uninstall_sh.contains(":20\""), "卸载脚本不得硬编码 :20");
    assert!(!uninstall_sh.contains("/dev/console"));
    assert!(uninstall_sh.contains("TARGET_UID=502; TARGET_GID=20;"));
    assert!(uninstall_sh.contains("chmod 700 '/Users/tester/.config/rabbitcontrol'"));
    assert!(uninstall_sh.contains("'/Library/Application Support/RabbitControl/run'"));
    assert!(uninstall_sh.contains("'/Library/Application Support/RabbitControl/wallpapers'"));
    assert!(uninstall_sh.contains("'/Library/Logs/RabbitControl'"));
}

#[test]
fn detects_legacy_outdated_plists() {
    let sys_cfg = Path::new("/Library/Application Support/RabbitControl");
    let daemon_bin = Path::new("/Applications/RabbitControl.app/Contents/MacOS/rc-daemon");
    let agent_bin = Path::new("/Applications/RabbitControl.app/Contents/MacOS/rc-host-agent");
    let stop_path = sys_cfg.join("run/manual-stop");

    let new_d = render_daemon_plist(
        daemon_bin,
        &stop_path,
        Path::new(permissions::MACOS_SYSTEM_LOG_DIR),
        sys_cfg,
        Some(501),
    );
    let new_a = render_agent_plist(agent_bin, &stop_path, sys_cfg, Some(501));
    assert!(!is_plist_security_outdated(&new_d, &new_a, sys_cfg));

    // 旧版缺少 RC_SERVICE_OWNER_UID
    let legacy_d =
        render_daemon_plist(daemon_bin, &stop_path, &sys_cfg.join("logs"), sys_cfg, None);
    assert!(is_plist_security_outdated(&legacy_d, &new_a, sys_cfg));

    // 旧版 agent 仍含 StandardOutPath
    let legacy_a = format!(
        "{}<key>StandardOutPath</key><string>/Library/Application Support/RabbitControl/logs/agent.stdout.log</string>",
        new_a
    );
    assert!(is_plist_security_outdated(&new_d, &legacy_a, sys_cfg));
}

#[cfg(unix)]
#[test]
fn harden_config_tree_and_daemon_log_rotation_enforce_security_invariants() {
    use std::os::unix::fs::PermissionsExt;

    let stage = permissions::create_secure_staging_dir("rc-harden-test").unwrap();
    let stage_mode = std::fs::symlink_metadata(&stage)
        .unwrap()
        .permissions()
        .mode()
        & 0o7777;
    assert_eq!(stage_mode, 0o700);

    let staged_file = stage.join("test.plist");
    permissions::write_staged_file_0600(&staged_file, b"<plist/>").unwrap();
    let staged_mode = std::fs::symlink_metadata(&staged_file)
        .unwrap()
        .permissions()
        .mode()
        & 0o7777;
    assert_eq!(staged_mode, 0o600);

    // 模拟旧版宽松权限目录树（含 0755 wallpapers、0660 凭证、符号链接）
    let tree = stage.join("sys");
    let run_dir = tree.join("run");
    let wallpapers = tree.join("wallpapers");
    std::fs::create_dir_all(&run_dir).unwrap();
    std::fs::create_dir_all(&wallpapers).unwrap();
    std::fs::set_permissions(&tree, std::fs::Permissions::from_mode(0o770)).unwrap();
    std::fs::set_permissions(&wallpapers, std::fs::Permissions::from_mode(0o755)).unwrap();

    let secret = run_dir.join("ipc.secret");
    std::fs::write(&secret, b"deadbeef01234567deadbeef01234567\n").unwrap();
    std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o660)).unwrap();
    let victim = stage.join("outside-victim.txt");
    std::fs::write(&victim, b"safe").unwrap();
    let evil_link = tree.join("evil-link");
    std::os::unix::fs::symlink(&victim, &evil_link).unwrap();

    // 热升级模式（rotate=false）：收紧全部目录/文件、清除 symlink，但不删 ipc.secret。
    let r1 = permissions::harden_config_tree_at(&tree, None, false);
    assert!(r1.had_legacy_permissive_mode);
    assert_eq!(r1.removed_symlinks, 1);
    assert!(!r1.rotated_ipc_secret);
    assert!(secret.exists());
    assert!(!evil_link.exists());
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), "safe");
    assert_eq!(
        std::fs::symlink_metadata(&tree)
            .unwrap()
            .permissions()
            .mode()
            & 0o7777,
        0o700
    );
    assert_eq!(
        std::fs::symlink_metadata(&wallpapers)
            .unwrap()
            .permissions()
            .mode()
            & 0o7777,
        0o700
    );
    assert_eq!(
        std::fs::symlink_metadata(&secret)
            .unwrap()
            .permissions()
            .mode()
            & 0o7777,
        0o600
    );

    // 冷启动模式（rotate=true）且检测到宽松权限：轮换删除旧 ipc.secret。
    std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o660)).unwrap();
    let r2 = permissions::harden_config_tree_at(&tree, None, true);
    assert!(r2.had_legacy_permissive_mode);
    assert!(r2.rotated_ipc_secret);
    assert!(!secret.exists());

    // 测试 daemon launchd 日志 8 MiB（测试用 32B）原地截断轮转与 symlink 拒绝。
    let daemon_log = stage.join("daemon.stderr.log");
    std::fs::write(&daemon_log, b"0123456789abcdef0123456789abcdef-extra").unwrap();
    assert!(permissions::rotate_launchd_log_if_oversized(
        &daemon_log,
        32
    ));
    assert_eq!(std::fs::metadata(&daemon_log).unwrap().len(), 0);
    let backup = stage.join("daemon.stderr.log.1");
    assert_eq!(std::fs::read(&backup).unwrap().len(), 32);
    assert_eq!(
        std::fs::symlink_metadata(&backup)
            .unwrap()
            .permissions()
            .mode()
            & 0o7777,
        0o600
    );

    // 指向外部受害文件的 symlink 日志必须被拒绝轮转与截断。
    let sym_log = stage.join("daemon.stdout.log");
    std::fs::write(&victim, b"0123456789abcdef0123456789abcdef-long-data").unwrap();
    std::os::unix::fs::symlink(&victim, &sym_log).unwrap();
    assert!(!permissions::rotate_launchd_log_if_oversized(&sym_log, 16));
    assert_eq!(
        std::fs::read_to_string(&victim).unwrap(),
        "0123456789abcdef0123456789abcdef-long-data"
    );

    let _ = std::fs::remove_dir_all(&stage);
}

#[test]
fn helper_cli_args_and_daemon_launch_guard_enforce_isolation() {
    use daemon_guard::{parse_helper_cli_args, validate_daemon_launch_guard, HelperCliAction};

    assert_eq!(parse_helper_cli_args([""; 0]), HelperCliAction::Run);
    assert_eq!(
        parse_helper_cli_args(["--version"]),
        HelperCliAction::PrintVersion
    );
    assert_eq!(parse_helper_cli_args(["-V"]), HelperCliAction::PrintVersion);
    assert_eq!(
        parse_helper_cli_args(["--help"]),
        HelperCliAction::PrintHelp
    );
    assert_eq!(parse_helper_cli_args(["-h"]), HelperCliAction::PrintHelp);
    assert_eq!(
        parse_helper_cli_args(["--unknown"]),
        HelperCliAction::RejectUnknownArg("--unknown".to_string())
    );
    assert_eq!(
        parse_helper_cli_args(["--version", "extra"]),
        HelperCliAction::RejectUnknownArg("--version".to_string())
    );

    // 独立隔离目录（例如设置了 RC_CONFIG_DIR）始终放行本地调试与测试。
    assert!(validate_daemon_launch_guard(false, false, Some(501), true).is_ok());

    // 系统共享目录缺少 RC_DAEMON_MODE 必须拒绝。
    let err_env = validate_daemon_launch_guard(true, false, Some(0), true).unwrap_err();
    assert!(err_env.contains("RC_DAEMON_MODE"));

    // macOS 系统共享目录非 root（如普通桌面用户 uid=501 误启动）必须拒绝。
    let err_uid = validate_daemon_launch_guard(true, true, Some(501), true).unwrap_err();
    assert!(err_uid.contains("非 root"));
    assert!(validate_daemon_launch_guard(true, true, None, true).is_err());

    // 合法 launchd LaunchDaemon（root + RC_DAEMON_MODE=1）放行。
    assert!(validate_daemon_launch_guard(true, true, Some(0), true).is_ok());

    // 非 macOS 平台若无需 root 校验，仅要求 RC_DAEMON_MODE=1。
    assert!(validate_daemon_launch_guard(true, true, Some(501), false).is_ok());

    // rc-host-agent 启动护栏：独立目录放行，系统目录必须设置 RC_DAEMON_MODE=1。
    assert!(daemon_guard::validate_agent_launch_guard(false, false).is_ok());
    let agent_err = daemon_guard::validate_agent_launch_guard(true, false).unwrap_err();
    assert!(agent_err.contains("RC_DAEMON_MODE"));
    assert!(daemon_guard::validate_agent_launch_guard(true, true).is_ok());
}

#[test]
fn c2_harden_tree_report_debug_redacts_rotated_secret() {
    let report = permissions::HardenTreeReport {
        hardened_dirs: 2,
        hardened_files: 3,
        removed_symlinks: 0,
        had_legacy_permissive_mode: true,
        rotated_ipc_secret: true,
        rotated_previous_secret: Some("SENTINEL_ROTATED_PREV_SECRET".to_string()),
    };
    let s = format!("{report:?}");
    assert!(s.contains("[REDACTED]"));
    assert!(!s.contains("SENTINEL_ROTATED_PREV_SECRET"));
}
