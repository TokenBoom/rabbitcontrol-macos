//! `updater_tests` 单元测试。

use rc_ui::service_manager::ServiceStatusReport;

use crate::commands::updater::{
    apply_service_status_to_app_info, parse_plist_string_value, resolve_app_version_from_sources,
    resolve_app_version_info_for_exe, resolve_cached_app_version_info_in, AppInfo, AppVersionInfo,
    CoreBuildInfoDto,
};

#[test]
fn parse_plist_string_value_extracts_versions() {
    let plist = r#"
<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0">
<dict>
<key>CFBundleName</key>
<string>RabbitControl</string>
<key>CFBundleShortVersionString</key>
<string>0.1.7</string>
<key>CFBundleVersion</key>
<string> 245 </string>
<key>EmptyKey</key>
<string>   </string>
</dict>
</plist>
"#;
    assert_eq!(
        parse_plist_string_value(plist, "CFBundleShortVersionString").as_deref(),
        Some("0.1.7")
    );
    assert_eq!(
        parse_plist_string_value(plist, "CFBundleVersion").as_deref(),
        Some("245")
    );
    assert_eq!(parse_plist_string_value(plist, "EmptyKey"), None);
    assert_eq!(parse_plist_string_value(plist, "MissingKey"), None);
}

#[test]
fn resolve_app_version_prefers_plist_then_compile_env_then_pkg() {
    let plist = r#"
<dict>
<key>CFBundleShortVersionString</key>
<string>v0.1.9</string>
<key>CFBundleVersion</key>
<string>900</string>
</dict>
"#;
    // 1) Info.plist 优先，且 git_sha 非空时作为 build。
    let from_plist = resolve_app_version_from_sources(Some(plist), "0.1.7", "0.1.0", "abc1234");
    assert_eq!(
        from_plist,
        AppVersionInfo {
            version: "0.1.9".to_string(),
            bundle_version: "900".to_string(),
            build: "abc1234".to_string(),
        }
    );

    // 2) Info.plist 优先且 git_sha 为空时，若 bundle_version != version 则回退至 bundle_version。
    let from_plist_no_sha = resolve_app_version_from_sources(Some(plist), "0.1.7", "0.1.0", "");
    assert_eq!(
        from_plist_no_sha,
        AppVersionInfo {
            version: "0.1.9".to_string(),
            bundle_version: "900".to_string(),
            build: "900".to_string(),
        }
    );

    // 3) 无 Info.plist 时回退到编译期 RC_APP_VERSION（自动去 v 前缀）。
    let from_compile = resolve_app_version_from_sources(None, "v0.1.8", "0.1.0", "def5678");
    assert_eq!(
        from_compile,
        AppVersionInfo {
            version: "0.1.8".to_string(),
            bundle_version: "0.1.8".to_string(),
            build: "def5678".to_string(),
        }
    );

    // 4) 编译期 RC_APP_VERSION 与 git_sha 均为空时回退 CARGO_PKG_VERSION，build 置空。
    let from_pkg = resolve_app_version_from_sources(None, "", "v0.1.7", "");
    assert_eq!(
        from_pkg,
        AppVersionInfo {
            version: "0.1.7".to_string(),
            bundle_version: "0.1.7".to_string(),
            build: String::new(),
        }
    );
}

#[test]
fn app_info_exposes_core_version_and_build_info_without_breaking_legacy_json() {
    let core_info = rc_client_core::version::core_build_info();
    let app_info = AppInfo {
        name: "RabbitControl".to_string(),
        version: "0.1.13".to_string(),
        build: "abc1234".to_string(),
        bundle_id: "com.rabbitcontrol.dev".to_string(),
        os: "macOS".to_string(),
        arch: "aarch64".to_string(),
        license: "AGPL-3.0-only".to_string(),
        description: "低延迟远程桌面控制软件".to_string(),
        core_version: core_info.core_version.to_string(),
        core_build_info: Some(CoreBuildInfoDto::from(core_info.clone())),
        service_installed: true,
        daemon_running: true,
        daemon_version: Some("0.1.13".to_string()),
        daemon_outdated: false,
        agent_running: true,
        agent_version: Some("0.1.12".to_string()),
        agent_outdated: true,
    };

    let val = serde_json::to_value(&app_info).expect("serialize AppInfo");
    assert_eq!(
        val.get("serviceInstalled").and_then(|v| v.as_bool()),
        Some(true)
    );
    assert_eq!(
        val.get("daemonRunning").and_then(|v| v.as_bool()),
        Some(true)
    );
    assert_eq!(
        val.get("daemonVersion").and_then(|v| v.as_str()),
        Some("0.1.13")
    );
    assert_eq!(
        val.get("daemonOutdated").and_then(|v| v.as_bool()),
        Some(false)
    );
    assert_eq!(
        val.get("agentRunning").and_then(|v| v.as_bool()),
        Some(true)
    );
    assert_eq!(
        val.get("agentVersion").and_then(|v| v.as_str()),
        Some("0.1.12")
    );
    assert_eq!(
        val.get("agentOutdated").and_then(|v| v.as_bool()),
        Some(true)
    );
    let expected_core_version = rc_client_core::version::core_version();
    assert!(
        !expected_core_version.is_empty(),
        "rc_client_core::version::core_version() 不得为空"
    );
    assert_eq!(
        val.get("coreVersion").and_then(|v| v.as_str()),
        Some(expected_core_version)
    );
    let cbi = val
        .get("coreBuildInfo")
        .and_then(|v| v.as_object())
        .expect("coreBuildInfo object");
    assert_eq!(
        cbi.get("coreVersion").and_then(|v| v.as_str()),
        Some(core_info.core_version)
    );
    assert_eq!(
        cbi.get("gitCommit").and_then(|v| v.as_str()),
        Some(core_info.git_commit)
    );
    assert_eq!(
        cbi.get("buildTimestamp").and_then(|v| v.as_str()),
        Some(core_info.build_timestamp)
    );
    assert_eq!(
        cbi.get("sessionProtocolVersion").and_then(|v| v.as_u64()),
        Some(u64::from(core_info.session_protocol_version))
    );
    assert_eq!(
        cbi.get("punchVersion").and_then(|v| v.as_u64()),
        Some(u64::from(core_info.punch_version))
    );
    assert_eq!(
        cbi.get("beaconVersion").and_then(|v| v.as_u64()),
        Some(u64::from(core_info.beacon_version))
    );
    assert_eq!(
        cbi.get("abiVersion").and_then(|v| v.as_u64()),
        Some(u64::from(core_info.abi_version))
    );

    // 旧版 JSON 不含 coreVersion / coreBuildInfo 时仍可零破坏反序列化。
    let legacy = serde_json::json!({
        "name": "RabbitControl",
        "version": "0.1.12",
        "build": "",
        "bundleId": "com.rabbitcontrol.dev",
        "os": "macOS",
        "arch": "aarch64",
        "license": "AGPL-3.0-only",
        "description": "低延迟远程桌面控制软件"
    });
    let parsed: AppInfo = serde_json::from_value(legacy).expect("deserialize legacy AppInfo");
    assert_eq!(parsed.core_version, "");
    assert_eq!(parsed.core_build_info, None);
    assert!(!parsed.service_installed);
    assert!(!parsed.daemon_running);
    assert_eq!(parsed.daemon_version, None);
    assert!(!parsed.daemon_outdated);
    assert!(!parsed.agent_running);
    assert_eq!(parsed.agent_version, None);
    assert!(!parsed.agent_outdated);
}

#[test]
fn apply_service_status_preserves_outdated_legacy_none_version() {
    let mut info = AppInfo {
        name: "RabbitControl".to_string(),
        version: "0.1.14".to_string(),
        build: "abc1234".to_string(),
        bundle_id: "com.rabbitcontrol.dev".to_string(),
        os: "macOS".to_string(),
        arch: "aarch64".to_string(),
        license: "AGPL-3.0-only".to_string(),
        description: "低延迟远程桌面控制软件".to_string(),
        core_version: "0.1.14".to_string(),
        core_build_info: None,
        service_installed: false,
        daemon_running: false,
        daemon_version: None,
        daemon_outdated: false,
        agent_running: false,
        agent_version: None,
        agent_outdated: false,
    };

    let svc = ServiceStatusReport {
        supported: true,
        installed: true,
        daemon_running: true,
        agent_running: true,
        proxy_active: true,
        session_type: Some(rc_ui::service_ipc::ServiceSessionType::Aqua),
        filevault_enabled: false,
        app_bundle_path: Some("/Applications/RabbitControl.app".to_string()),
        manual_stopped: false,
        message: None,
        // 旧版 daemon 未返回 app_version 且已过期；agent 返回了旧版本号
        daemon_version: None,
        agent_version: Some("0.1.12".to_string()),
        daemon_outdated: true,
        agent_outdated: true,
    };

    apply_service_status_to_app_info(&mut info, &svc);
    assert!(info.service_installed);
    assert!(info.daemon_running);
    assert_eq!(
        info.daemon_version, None,
        "旧版本进程未上报版本号时不得误填成前台新版号"
    );
    assert!(info.daemon_outdated);
    assert!(info.agent_running);
    assert_eq!(info.agent_version.as_deref(), Some("0.1.12"));
    assert!(info.agent_outdated);
}

#[test]
fn resolve_app_version_info_snapshot_stays_immutable_after_plist_replacement() {
    let mut rand_bytes = [0u8; 8];
    rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut rand_bytes);
    let hex: String = rand_bytes.iter().map(|b| format!("{b:02x}")).collect();
    let root = std::env::temp_dir().join(format!("rc-cmd-ver-snap-{hex}"));
    let contents = root.join("RabbitControl.app/Contents");
    let macos = contents.join("MacOS");
    std::fs::create_dir_all(&macos).unwrap();
    let exe = macos.join("RabbitControl");
    std::fs::write(&exe, b"old-exe").unwrap();
    let plist = contents.join("Info.plist");
    std::fs::write(
        &plist,
        "<dict><key>CFBundleShortVersionString</key><string>0.2.6</string><key>CFBundleVersion</key><string>260</string></dict>",
    )
    .unwrap();

    let slot = std::sync::OnceLock::new();
    let snap1 = resolve_cached_app_version_info_in(&slot, || Some(exe.clone()));
    assert_eq!(snap1.version, "0.2.6");
    assert_eq!(snap1.bundle_version, "260");

    // 模拟后台升级热替换磁盘 Info.plist
    std::fs::write(
        &plist,
        "<dict><key>CFBundleShortVersionString</key><string>0.2.7</string><key>CFBundleVersion</key><string>270</string></dict>",
    )
    .unwrap();
    let snap2 = resolve_cached_app_version_info_in(&slot, || Some(exe.clone()));
    assert_eq!(snap2, snap1);
    assert_eq!(
        resolve_app_version_info_for_exe(Some(&exe)).version,
        "0.2.7"
    );

    let _ = std::fs::remove_dir_all(&root);
}
