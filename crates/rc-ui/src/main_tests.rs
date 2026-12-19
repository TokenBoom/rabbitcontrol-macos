use super::*;
use rc_ui::session_bridge::SessionUpdate;

#[test]
fn serialize_session_update_injects_client_supports_av1_on_display_config_without_overwriting() {
    let upd = SessionUpdate::DisplayConfig {
        width: 1920,
        height: 1080,
        fps: 60,
        native_width: 1920,
        native_height: 1080,
        max_fps: 120,
        presets: Vec::new(),
        codec: Some("hevc".to_string()),
        supported_codecs: vec!["av1".to_string(), "hevc".to_string(), "h264".to_string()],
        client_supports_hevc: true,
        advisory: rc_ui::display_ctrl::HighRefreshAdvisory::default(),
        display_width: 1920,
        display_height: 1080,
        display_hidpi: false,
        adaptive_reason: None,
        requested_width: None,
        requested_height: None,
        requested_fps: None,
        capture_backend: Some("SCK".to_string()),
        encoder_hardware: Some(true),
        refinement_caps: None,
    };

    let val_false = serialize_session_update_for_ui(&upd, false).expect("应成功序列化");
    assert_eq!(val_false["kind"], "display_config");
    assert_eq!(val_false["data"]["codec"], "hevc");
    assert_eq!(val_false["data"]["client_supports_hevc"], true);
    assert_eq!(val_false["data"]["client_supports_av1"], false);
    assert!(val_false["data"].get("adaptive_reason").is_none());
    assert!(val_false["data"].get("requested_width").is_none());
    assert!(val_false["data"].get("requested_height").is_none());
    assert!(val_false["data"].get("requested_fps").is_none());
    assert!(val_false["data"].get("refinement_caps").is_none());

    // 携带远端 RefinementCapability 时原样透传给前端 session-lifecycle.js。
    let mut upd_with_caps = upd.clone();
    if let SessionUpdate::DisplayConfig {
        ref mut refinement_caps,
        ..
    } = upd_with_caps
    {
        *refinement_caps = Some(rc_pipeline::RefinementCapability {
            supported: true,
            true_rgb_capture: true,
            formats: Vec::new(),
        });
    }
    let val_caps = serialize_session_update_for_ui(&upd_with_caps, true).expect("应成功序列化");
    assert_eq!(val_caps["data"]["refinement_caps"]["supported"], true);
    assert_eq!(
        val_caps["data"]["refinement_caps"]["true_rgb_capture"],
        true
    );

    let val_true = serialize_session_update_for_ui(&upd, true).expect("应成功序列化");
    assert_eq!(val_true["data"]["client_supports_av1"], true);

    // 携带 Compute-BWE 自适应降档字段时，原样透传给前端。
    let adaptive_upd = SessionUpdate::DisplayConfig {
        width: 2560,
        height: 1664,
        fps: 60,
        native_width: 1512,
        native_height: 982,
        max_fps: 120,
        presets: Vec::new(),
        codec: Some("hevc".to_string()),
        supported_codecs: vec!["hevc".to_string(), "h264".to_string()],
        client_supports_hevc: true,
        advisory: rc_ui::display_ctrl::HighRefreshAdvisory::default(),
        display_width: 1512,
        display_height: 982,
        display_hidpi: true,
        adaptive_reason: Some("encode_overload_res".to_string()),
        requested_width: Some(3024),
        requested_height: Some(1964),
        requested_fps: Some(120),
        capture_backend: None,
        encoder_hardware: None,
        refinement_caps: None,
    };
    let adaptive_val =
        serialize_session_update_for_ui(&adaptive_upd, false).expect("应成功序列化自适应更新");
    assert_eq!(
        adaptive_val["data"]["adaptive_reason"],
        "encode_overload_res"
    );
    assert_eq!(adaptive_val["data"]["requested_width"], 3024);
    assert_eq!(adaptive_val["data"]["requested_height"], 1964);
    assert_eq!(adaptive_val["data"]["requested_fps"], 120);

    // 若上游未来已显式提供 `client_supports_av1`，不得覆盖原值。
    let mut upstream = serde_json::json!({
        "kind": "display_config",
        "data": {
            "codec": "hevc",
            "client_supports_av1": false
        }
    });
    inject_client_supports_av1_if_missing(&mut upstream, true);
    assert_eq!(upstream["data"]["client_supports_av1"], false);

    // 非 DisplayConfig 更新不注入该字段。
    let media = SessionUpdate::MediaState { paused: true };
    let media_val = serialize_session_update_for_ui(&media, true).expect("应成功序列化");
    assert!(media_val["data"].get("client_supports_av1").is_none());
}

#[test]
fn main_window_close_action_proxy_mode_branches() {
    // 代理模式 + 无活跃会话/工具窗口 -> 直接优雅退出前台进程（移除 Dock，保留后台菜单栏）。
    for close_to_tray in [true, false] {
        assert_eq!(
            decide_main_window_close_action(MainWindowCloseContext {
                is_macos: true,
                is_quitting: false,
                is_service_proxy: true,
                close_to_tray,
                has_active_session_or_tools: false,
            }),
            MainWindowCloseAction::QuitForeground
        );
    }

    // 代理模式 + 仍有活跃会话/工具窗口 -> 仅隐藏主窗口并保持 Regular Dock 图标。
    assert_eq!(
        decide_main_window_close_action(MainWindowCloseContext {
            is_macos: true,
            is_quitting: false,
            is_service_proxy: true,
            close_to_tray: true,
            has_active_session_or_tools: true,
        }),
        MainWindowCloseAction::HideOnlyKeepDock
    );
}

#[test]
fn main_window_close_action_standalone_mode_branches() {
    // 独立模式 + close_to_tray=true + 无会话/工具窗口 -> 隐藏主窗口并切换 Accessory 隐藏 Dock。
    assert_eq!(
        decide_main_window_close_action(MainWindowCloseContext {
            is_macos: true,
            is_quitting: false,
            is_service_proxy: false,
            close_to_tray: true,
            has_active_session_or_tools: false,
        }),
        MainWindowCloseAction::HideAndAccessory
    );

    // 独立模式 + close_to_tray=true + 仍有会话/工具窗口 -> 仅隐藏主窗口、暂留 Dock。
    assert_eq!(
        decide_main_window_close_action(MainWindowCloseContext {
            is_macos: true,
            is_quitting: false,
            is_service_proxy: false,
            close_to_tray: true,
            has_active_session_or_tools: true,
        }),
        MainWindowCloseAction::HideOnlyKeepDock
    );

    // 独立模式 + close_to_tray=false + 无活跃会话/工具/单应用代理 -> 正常放行关闭。
    assert_eq!(
        decide_main_window_close_action(MainWindowCloseContext {
            is_macos: true,
            is_quitting: false,
            is_service_proxy: false,
            close_to_tray: false,
            has_active_session_or_tools: false,
        }),
        MainWindowCloseAction::NormalClose
    );

    // 独立模式 + close_to_tray=false + 仍有活跃会话/工具/单应用代理 -> 隐藏主窗保 Dock，防止误退杀代理窗！
    assert_eq!(
        decide_main_window_close_action(MainWindowCloseContext {
            is_macos: true,
            is_quitting: false,
            is_service_proxy: false,
            close_to_tray: false,
            has_active_session_or_tools: true,
        }),
        MainWindowCloseAction::HideOnlyKeepDock
    );

    // RunEvent::ExitRequested 在非主动退出且仍有活跃单应用代理时必须阻止退出。
    assert!(main_app::should_prevent_exit_for_active_proxies(
        None, false, true
    ));
    assert!(!main_app::should_prevent_exit_for_active_proxies(
        None, true, true
    ));
    assert!(!main_app::should_prevent_exit_for_active_proxies(
        Some(0),
        false,
        true
    ));
    assert!(!main_app::should_prevent_exit_for_active_proxies(
        None, false, false
    ));
}

#[test]
fn main_window_close_action_respects_quitting_and_platform() {
    assert_eq!(
        decide_main_window_close_action(MainWindowCloseContext {
            is_macos: true,
            is_quitting: true,
            is_service_proxy: true,
            close_to_tray: true,
            has_active_session_or_tools: true,
        }),
        MainWindowCloseAction::NormalClose
    );
    assert_eq!(
        decide_main_window_close_action(MainWindowCloseContext {
            is_macos: false,
            is_quitting: false,
            is_service_proxy: false,
            close_to_tray: true,
            has_active_session_or_tools: false,
        }),
        MainWindowCloseAction::NormalClose
    );
}

#[test]
fn child_window_destroyed_closes_out_only_when_last_and_main_hidden() {
    // 代理模式：仍有其他工具窗口时不退出；最后一个销毁且主窗口隐藏时退出前台。
    assert_eq!(
        decide_child_window_destroyed_action(ChildWindowDestroyedContext {
            is_macos: true,
            is_quitting: false,
            is_service_proxy: true,
            close_to_tray: true,
            main_hidden_to_tray: true,
            has_other_session_or_tool_windows: true,
        }),
        ChildWindowDestroyedAction::NoOp
    );
    assert_eq!(
        decide_child_window_destroyed_action(ChildWindowDestroyedContext {
            is_macos: true,
            is_quitting: false,
            is_service_proxy: true,
            close_to_tray: true,
            main_hidden_to_tray: true,
            has_other_session_or_tool_windows: false,
        }),
        ChildWindowDestroyedAction::QuitForeground
    );
    assert_eq!(
        decide_child_window_destroyed_action(ChildWindowDestroyedContext {
            is_macos: true,
            is_quitting: false,
            is_service_proxy: true,
            close_to_tray: true,
            main_hidden_to_tray: false,
            has_other_session_or_tool_windows: false,
        }),
        ChildWindowDestroyedAction::NoOp
    );

    // 独立模式：仍有其他工具窗口时保留 Regular；最后一个销毁且主窗口隐藏时切回 Accessory。
    assert_eq!(
        decide_child_window_destroyed_action(ChildWindowDestroyedContext {
            is_macos: true,
            is_quitting: false,
            is_service_proxy: false,
            close_to_tray: true,
            main_hidden_to_tray: true,
            has_other_session_or_tool_windows: true,
        }),
        ChildWindowDestroyedAction::NoOp
    );
    assert_eq!(
        decide_child_window_destroyed_action(ChildWindowDestroyedContext {
            is_macos: true,
            is_quitting: false,
            is_service_proxy: false,
            close_to_tray: true,
            main_hidden_to_tray: true,
            has_other_session_or_tool_windows: false,
        }),
        ChildWindowDestroyedAction::SwitchToAccessory
    );
    assert_eq!(
        decide_child_window_destroyed_action(ChildWindowDestroyedContext {
            is_macos: true,
            is_quitting: false,
            is_service_proxy: false,
            close_to_tray: true,
            main_hidden_to_tray: false,
            has_other_session_or_tool_windows: false,
        }),
        ChildWindowDestroyedAction::NoOp
    );
    assert_eq!(
        decide_child_window_destroyed_action(ChildWindowDestroyedContext {
            is_macos: true,
            is_quitting: false,
            is_service_proxy: false,
            close_to_tray: false,
            main_hidden_to_tray: true,
            has_other_session_or_tool_windows: false,
        }),
        ChildWindowDestroyedAction::QuitForeground
    );
    assert_eq!(
        decide_child_window_destroyed_action(ChildWindowDestroyedContext {
            is_macos: true,
            is_quitting: true,
            is_service_proxy: false,
            close_to_tray: true,
            main_hidden_to_tray: true,
            has_other_session_or_tool_windows: false,
        }),
        ChildWindowDestroyedAction::NoOp
    );
}

#[test]
fn reopen_restores_regular_policy_and_main_window_when_hidden_or_minimized() {
    // 独立模式处于 Accessory（无可见窗口、主窗口隐藏）时 Reopen 必须恢复 Regular 并前置主窗口。
    assert_eq!(
        decide_reopen_action(ReopenContext {
            has_visible_windows: false,
            main_exists: true,
            main_visible: false,
            main_minimized: false,
            main_hidden_to_tray: true,
        }),
        ReopenAction::ShowAndFocusMainRegular
    );

    // 仍有会话窗口可见但主窗口被隐藏到托盘，点 Dock 图标触发 Reopen 时恢复主窗口。
    assert_eq!(
        decide_reopen_action(ReopenContext {
            has_visible_windows: true,
            main_exists: true,
            main_visible: false,
            main_minimized: false,
            main_hidden_to_tray: true,
        }),
        ReopenAction::ShowAndFocusMainRegular
    );

    // 主窗口最小化到 Dock 时 Reopen 恢复前置。
    assert_eq!(
        decide_reopen_action(ReopenContext {
            has_visible_windows: true,
            main_exists: true,
            main_visible: true,
            main_minimized: true,
            main_hidden_to_tray: false,
        }),
        ReopenAction::ShowAndFocusMainRegular
    );

    // 主窗口本身已可见且未最小化/隐藏时不打断当前聚焦窗口。
    assert_eq!(
        decide_reopen_action(ReopenContext {
            has_visible_windows: true,
            main_exists: true,
            main_visible: true,
            main_minimized: false,
            main_hidden_to_tray: false,
        }),
        ReopenAction::NoOp
    );
}

#[test]
fn settings_window_keeps_dock_and_foreground_alive_until_last_child_destroyed() {
    // 场景 A（代理模式）：仅打开 `"settings"` 设置窗口时点主窗红叉 -> 隐藏主窗保 Dock，绝不强杀设置窗口；
    // 随后关闭 `"settings"`（无其他子窗/活跃会话）-> 收口退出前台进程。
    assert_eq!(
        decide_main_window_close_action(MainWindowCloseContext {
            is_macos: true,
            is_quitting: false,
            is_service_proxy: true,
            close_to_tray: true,
            has_active_session_or_tools: true,
        }),
        MainWindowCloseAction::HideOnlyKeepDock
    );
    assert_eq!(
        decide_child_window_destroyed_action(ChildWindowDestroyedContext {
            is_macos: true,
            is_quitting: false,
            is_service_proxy: true,
            close_to_tray: true,
            main_hidden_to_tray: true,
            has_other_session_or_tool_windows: false,
        }),
        ChildWindowDestroyedAction::QuitForeground
    );

    // 场景 B（独立模式 close_to_tray = true）：仅打开 `"settings"` 时点主窗红叉 -> 暂留 Regular Dock；
    // 关闭 `"settings"` 时若仍有活跃无头会话/其他工具窗 -> 不收口；最后一个收口时 -> 切回 Accessory。
    assert_eq!(
        decide_main_window_close_action(MainWindowCloseContext {
            is_macos: true,
            is_quitting: false,
            is_service_proxy: false,
            close_to_tray: true,
            has_active_session_or_tools: true,
        }),
        MainWindowCloseAction::HideOnlyKeepDock
    );
    assert_eq!(
        decide_child_window_destroyed_action(ChildWindowDestroyedContext {
            is_macos: true,
            is_quitting: false,
            is_service_proxy: false,
            close_to_tray: true,
            main_hidden_to_tray: true,
            has_other_session_or_tool_windows: true,
        }),
        ChildWindowDestroyedAction::NoOp
    );
    assert_eq!(
        decide_child_window_destroyed_action(ChildWindowDestroyedContext {
            is_macos: true,
            is_quitting: false,
            is_service_proxy: false,
            close_to_tray: true,
            main_hidden_to_tray: true,
            has_other_session_or_tool_windows: false,
        }),
        ChildWindowDestroyedAction::SwitchToAccessory
    );
}

#[test]
fn gui_ping_and_takeover_decision_matrix() {
    assert!(!decide_gui_ping_needs_upgrade(
        Some("sha_same"),
        Some("sha_same")
    ));
    assert!(decide_gui_ping_needs_upgrade(
        Some("sha_old"),
        Some("sha_new")
    ));
    assert!(decide_gui_ping_needs_upgrade(None, Some("sha_new")));
    assert!(!decide_gui_ping_needs_upgrade(Some("sha_old"), None));
    assert!(!decide_gui_ping_needs_upgrade(None, None));

    assert_eq!(
        decide_gui_upgrade_takeover_action(Ok(&ServiceResponse::Ok)),
        GuiStartupProbeDecision::WaitSocketReleaseThenStartup
    );
    assert_eq!(
        decide_gui_upgrade_takeover_action(Err("eof")),
        GuiStartupProbeDecision::WaitSocketReleaseThenStartup
    );
    let busy_err = ServiceResponse::Error {
        message: "active_session_busy".to_string(),
    };
    assert_eq!(
        decide_gui_upgrade_takeover_action(Ok(&busy_err)),
        GuiStartupProbeDecision::WakeExistingAndExit
    );
    let legacy_err = ServiceResponse::Error {
        message: "unknown op".to_string(),
    };
    assert_eq!(
        decide_gui_upgrade_takeover_action(Ok(&legacy_err)),
        GuiStartupProbeDecision::WakeExistingAndExit
    );
}

#[cfg(unix)]
#[test]
fn handle_existing_gui_instance_upgrades_idle_and_wakes_same_or_busy() {
    use rc_ui::service_ipc::{read_or_create_ipc_secret, IpcServer, ServiceSessionType};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    let mut b = [0u8; 8];
    OsRng.fill_bytes(&mut b);
    let hex: String = b.iter().map(|v| format!("{v:02x}")).collect();
    let root = std::env::temp_dir().join(format!("rc-gui-guard-{hex}"));
    let run = root.join("run");
    std::fs::create_dir_all(&run).unwrap();
    let sock = run.join("gui.sock");
    let secret_path = run.join("ipc.secret");
    let secret = read_or_create_ipc_secret(&secret_path).unwrap();

    // 1) 同指纹：发送 OpenMainGui 并返回 true（新版退出）。
    let opened = Arc::new(AtomicUsize::new(0));
    let opened_flag = Arc::clone(&opened);
    let mut srv_same = IpcServer::bind(sock.clone(), secret.clone(), move |req| match req {
        ServiceRequest::Ping => ServiceResponse::Pong {
            pid: 1,
            session_type: ServiceSessionType::Standalone,
            binary_sha256: Some("sha_new".to_string()),
            app_version: Some("0.2.7".to_string()),
        },
        ServiceRequest::OpenMainGui => {
            opened_flag.fetch_add(1, Ordering::AcqRel);
            ServiceResponse::Ok
        }
        _ => ServiceResponse::Error {
            message: "unexpected".to_string(),
        },
    })
    .unwrap();
    assert!(handle_existing_gui_instance(
        &sock,
        &secret_path,
        Some("sha_new"),
    ));
    assert_eq!(opened.load(Ordering::Acquire), 1);
    srv_same.stop();

    // 2) 指纹不一致且旧实例忙碌：发送 ExitForUpgradeTakeover 被 active_session_busy 拒绝后，转而发 OpenMainGui 唤起并退出。
    let opened2 = Arc::new(AtomicUsize::new(0));
    let opened2_flag = Arc::clone(&opened2);
    let restart_busy_hits = Arc::new(AtomicUsize::new(0));
    let busy_flag = Arc::clone(&restart_busy_hits);
    let mut srv_busy = IpcServer::bind(sock.clone(), secret.clone(), move |req| match req {
        ServiceRequest::Ping => ServiceResponse::Pong {
            pid: 2,
            session_type: ServiceSessionType::Standalone,
            binary_sha256: Some("sha_old".to_string()),
            app_version: Some("0.2.6".to_string()),
        },
        ServiceRequest::ExitForUpgradeTakeover => {
            busy_flag.fetch_add(1, Ordering::AcqRel);
            ServiceResponse::Error {
                message: "active_session_busy".to_string(),
            }
        }
        ServiceRequest::OpenMainGui => {
            opened2_flag.fetch_add(1, Ordering::AcqRel);
            ServiceResponse::Ok
        }
        _ => ServiceResponse::Error {
            message: "unexpected".to_string(),
        },
    })
    .unwrap();
    assert!(handle_existing_gui_instance(
        &sock,
        &secret_path,
        Some("sha_new"),
    ));
    assert_eq!(restart_busy_hits.load(Ordering::Acquire), 1);
    assert_eq!(opened2.load(Ordering::Acquire), 1);
    srv_busy.stop();

    // 3) 旧版本 GUI（binary_sha256: None 且拒绝 ExitForUpgradeTakeover）：回退 OpenMainGui 并退出。
    let opened3 = Arc::new(AtomicUsize::new(0));
    let opened3_flag = Arc::clone(&opened3);
    let mut srv_legacy = IpcServer::bind(sock.clone(), secret.clone(), move |req| match req {
        ServiceRequest::Ping => ServiceResponse::Pong {
            pid: 3,
            session_type: ServiceSessionType::Standalone,
            binary_sha256: None,
            app_version: None,
        },
        ServiceRequest::ExitForUpgradeTakeover => ServiceResponse::Error {
            message: "gui.sock 仅支持 Ping 与 OpenMainGui".to_string(),
        },
        ServiceRequest::OpenMainGui => {
            opened3_flag.fetch_add(1, Ordering::AcqRel);
            ServiceResponse::Ok
        }
        _ => ServiceResponse::Error {
            message: "unexpected".to_string(),
        },
    })
    .unwrap();
    assert!(handle_existing_gui_instance(
        &sock,
        &secret_path,
        Some("sha_new"),
    ));
    assert_eq!(opened3.load(Ordering::Acquire), 1);
    srv_legacy.stop();

    // 4) 指纹不一致且旧实例空闲退出：必须发送 ExitForUpgradeTakeover（而非 RestartForUpgrade），等待 gui.sock 释放后返回 false（由新版接管启动）。
    let stop_trigger = Arc::new(AtomicBool::new(false));
    let stop_trigger_srv = Arc::clone(&stop_trigger);
    let takeover_hits = Arc::new(AtomicUsize::new(0));
    let takeover_hits_srv = Arc::clone(&takeover_hits);
    let restart_relaunch_hits = Arc::new(AtomicUsize::new(0));
    let restart_relaunch_hits_srv = Arc::clone(&restart_relaunch_hits);
    let srv_idle = Arc::new(std::sync::Mutex::new(Some(
        IpcServer::bind(sock.clone(), secret, move |req| match req {
            ServiceRequest::Ping => ServiceResponse::Pong {
                pid: 4,
                session_type: ServiceSessionType::Standalone,
                binary_sha256: Some("sha_old".to_string()),
                app_version: Some("0.2.6".to_string()),
            },
            ServiceRequest::ExitForUpgradeTakeover => {
                takeover_hits_srv.fetch_add(1, Ordering::AcqRel);
                stop_trigger_srv.store(true, Ordering::Release);
                ServiceResponse::Ok
            }
            ServiceRequest::RestartForUpgrade => {
                restart_relaunch_hits_srv.fetch_add(1, Ordering::AcqRel);
                ServiceResponse::Error {
                    message: "takeover must not request relaunch".to_string(),
                }
            }
            _ => ServiceResponse::Ok,
        })
        .unwrap(),
    )));
    let srv_idle_bg = Arc::clone(&srv_idle);
    let stop_trigger_bg = Arc::clone(&stop_trigger);
    let bg = thread::spawn(move || {
        for _ in 0..100 {
            if stop_trigger_bg.load(Ordering::Acquire) {
                thread::sleep(Duration::from_millis(30));
                if let Some(mut s) = srv_idle_bg.lock().unwrap().take() {
                    s.stop();
                }
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
    });
    assert!(!handle_existing_gui_instance(
        &sock,
        &secret_path,
        Some("sha_new"),
    ));
    assert_eq!(takeover_hits.load(Ordering::Acquire), 1);
    assert_eq!(restart_relaunch_hits.load(Ordering::Acquire), 0);
    assert!(!sock.exists());
    bg.join().unwrap();

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn ipc_commands_are_permitted_in_acl_manifest() {
    let main_src = include_str!("main.rs");
    let marker = "tauri::generate_handler![";
    let start = main_src
        .find(marker)
        .expect("main.rs must contain tauri::generate_handler![")
        + marker.len();
    let end = main_src[start..]
        .find("])")
        .expect("generate_handler! must be closed");
    let registered: Vec<String> = main_src[start..start + end]
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with("//"))
        .map(|line| {
            line.trim_end_matches(',')
                .rsplit("::")
                .next()
                .unwrap()
                .to_string()
        })
        .collect();
    assert!(
        registered.iter().any(|c| c == "restart_app_for_update"),
        "restart_app_for_update must be registered in generate_handler!"
    );

    let default_toml = include_str!("../permissions/default.toml");
    let mut perm_allowed = std::collections::BTreeSet::new();
    let mut in_allow = false;
    for line in default_toml.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("commands.allow") {
            in_allow = true;
        }
        if in_allow {
            let mut rest = trimmed;
            while let Some(q1) = rest.find('"') {
                let after = &rest[q1 + 1..];
                if let Some(q2) = after.find('"') {
                    perm_allowed.insert(after[..q2].to_string());
                    rest = &after[q2 + 1..];
                } else {
                    break;
                }
            }
            if trimmed.contains(']') {
                in_allow = false;
            }
        }
    }

    let acl_json: serde_json::Value =
        serde_json::from_str(include_str!("../gen/schemas/acl-manifests.json"))
            .expect("acl-manifests.json must be valid JSON");
    let mut acl_allowed = std::collections::BTreeSet::new();
    if let Some(perms) = acl_json["__app-acl__"]["permissions"].as_object() {
        for perm in perms.values() {
            if let Some(arr) = perm["commands"]["allow"].as_array() {
                for cmd in arr {
                    if let Some(s) = cmd.as_str() {
                        acl_allowed.insert(s.to_string());
                    }
                }
            }
        }
    }

    let missing_perm: Vec<&str> = registered
        .iter()
        .filter(|cmd| !perm_allowed.contains(cmd.as_str()))
        .map(String::as_str)
        .collect();
    assert!(
        missing_perm.is_empty(),
        "commands missing from permissions/default.toml: {missing_perm:?}"
    );

    let missing_acl: Vec<&str> = registered
        .iter()
        .filter(|cmd| !acl_allowed.contains(cmd.as_str()))
        .map(String::as_str)
        .collect();
    assert!(
        missing_acl.is_empty(),
        "commands missing from gen/schemas/acl-manifests.json: {missing_acl:?}"
    );
}

#[test]
fn standalone_poller_resets_non_empty_controllers_when_host_stopped_in_same_tick() {
    let sample = rc_client_core::host_bridge::ActiveControllerSession {
        session_id: "sess-race".to_string(),
        controller_device_id: "604928235".to_string(),
        controller_device_name: "MacBook Pro".to_string(),
        controller_os: "macos".to_string(),
        is_owner: true,
        mode: "remote_control".to_string(),
        connected_at_ms: 1_760_000_000_000,
    };
    assert_eq!(
        reconcile_standalone_controllers_on_tick(true, true, Some(vec![sample.clone()])),
        Some(Vec::new())
    );
    assert_eq!(
        reconcile_standalone_controllers_on_tick(false, true, Some(vec![sample.clone()])),
        Some(Vec::new())
    );
    assert_eq!(
        reconcile_standalone_controllers_on_tick(false, true, None),
        Some(Vec::new())
    );
    assert_eq!(
        reconcile_standalone_controllers_on_tick(true, true, None),
        None
    );
    assert_eq!(
        reconcile_standalone_controllers_on_tick(true, false, Some(vec![sample])),
        Some(vec![rc_client_core::host_bridge::ActiveControllerSession {
            session_id: "sess-race".to_string(),
            controller_device_id: "604928235".to_string(),
            controller_device_name: "MacBook Pro".to_string(),
            controller_os: "macos".to_string(),
            is_owner: true,
            mode: "remote_control".to_string(),
            connected_at_ms: 1_760_000_000_000,
        }])
    );
}

#[test]
fn preempted_and_busy_controlled_forbid_auto_reconnect_and_map_control_state_event() {
    let (rec, reason, ui) =
        resolve_ended_terminal_outcome("ByeReceived(Preempted)", true, true, true, false, None);
    assert!(!rec, "preempted 必须严格禁止自动重连");
    assert_eq!(reason, "当前连接已被其他设备接管");
    assert_eq!(ui.expect("preempted ui error").code, CODE_SESSION_PREEMPTED);

    let (busy_rec, _, busy_ui) =
        resolve_ended_terminal_outcome("HostBusyControlled", true, true, false, true, None);
    assert!(!busy_rec, "busy_controlled 必须严格禁止自动重连");
    assert_eq!(
        busy_ui.expect("busy ui error").code,
        CODE_SIGNAL_TARGET_IN_SESSION
    );

    let ev = map_control_state_event(
        "604928235".to_string(),
        vec![rc_ui::signal_client::ActiveControllerSummary {
            session_id: "s-1".to_string(),
            controller_device_id: "111222333".to_string(),
            controller_device_name: "Test Mac".to_string(),
            controller_os: "macos".to_string(),
            is_owner: true,
            mode: "remote_control".to_string(),
            connected_at_ms: 1234,
        }],
    );
    let ev_json = serde_json::to_value(&ev).unwrap();
    assert_eq!(ev_json["deviceId"], "604928235");
    assert_eq!(ev_json["activeControllers"][0]["sessionId"], "s-1");
}

#[test]
fn proxy_quit_watchdog_prevents_startup_false_positive_and_catches_missed_quit_all() {
    let mut wd = ProxyQuitWatchdog::default();

    // 1) 刚重开应用、尚未观测到稳定在线态（仍在删 manual-stop 唤醒服务）时，绝不能误杀前台。
    assert!(!wd.observe(false, true));
    assert!(!wd.observe(false, true));
    assert!(!wd.observe(false, true));

    // 2) 观测到一次 agent 在线且无 manual-stop 后进入武装态。
    assert!(!wd.observe(true, false));

    // 3) 后台热重启升级（无 manual-stop）时短暂断连，绝不触发退出。
    assert!(!wd.observe(false, false));
    assert!(!wd.observe(false, false));

    // 4) 后台整体退出：出现 manual-stop 且 agent.sock 断开 -> 第 1 次 tick 缓冲，连续 2 次触发兜底退出。
    assert!(!wd.observe(false, true));
    assert!(wd.observe(false, true));

    // 5) 切回独立模式 reset() 后解除武装，重新进入不会沿用旧计数。
    wd.reset();
    assert!(!wd.observe(false, true));
    assert!(!wd.observe(false, true));
}

#[test]
fn sync_tauri_commands_forbid_blocking_calls() {
    let commands_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/commands");
    let forbidden = [
        "call_agent_ipc",
        "acquire_file_lock",
        "IpcClient::call",
        ".output(",
        "sync_prefs_from_disk_if_proxy",
        "apply_autostart",
        "set_client_lock_password",
        "verify_client_lock_password",
        "terminal_get_cached_remote_font",
        "sync_shortcut_tap_runtime",
        "sync_shortcut_tap_with_params",
        "load_from_path",
        "save_to_path",
        "snapshot_views",
        "privacy_file_to_data_url",
        "gate_status_snapshot",
    ];

    let mut files_scanned = 0usize;
    let mut sync_commands_scanned = 0usize;
    let mut violations: Vec<String> = Vec::new();

    for entry in std::fs::read_dir(&commands_dir).expect("read src/commands dir") {
        let entry = entry.expect("dir entry");
        let path = entry.path();
        if !path.is_file() || path.extension().and_then(|s| s.to_str()) != Some("rs") {
            continue;
        }
        files_scanned += 1;
        let file_name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let src = std::fs::read_to_string(&path).expect("read command source");
        let lines: Vec<&str> = src.lines().collect();

        let mut i = 0;
        while i < lines.len() {
            let trimmed = lines[i].trim();
            if trimmed.starts_with("#[tauri::command") {
                let is_attr_async = trimmed.contains("async");
                let mut j = i + 1;
                while j < lines.len() && !lines[j].contains("fn ") {
                    j += 1;
                }
                if j >= lines.len() {
                    break;
                }
                let sig = lines[j].trim();
                let is_async_fn = sig.contains("async fn ");
                if !is_async_fn && !is_attr_async {
                    sync_commands_scanned += 1;
                    let mut depth: i32 = 0;
                    let mut started = false;
                    let mut k = j;
                    while k < lines.len() {
                        let line = lines[k];
                        let code_part = line.split("//").next().unwrap_or("");
                        for pat in forbidden {
                            if code_part.contains(pat) {
                                violations.push(format!(
                                    "{file_name}:{} ({sig}) contains forbidden blocking call `{pat}`",
                                    k + 1
                                ));
                            }
                        }
                        depth += code_part.matches('{').count() as i32;
                        depth -= code_part.matches('}').count() as i32;
                        if code_part.contains('{') {
                            started = true;
                        }
                        if started && depth <= 0 {
                            break;
                        }
                        k += 1;
                    }
                    i = k + 1;
                    continue;
                }
            }
            i += 1;
        }
    }

    assert!(
        files_scanned >= 10 && sync_commands_scanned >= 10,
        "static gate failed to scan expected command files (files={files_scanned}, sync_cmds={sync_commands_scanned})"
    );
    assert!(
        violations.is_empty(),
        "synchronous #[tauri::command] functions must not run blocking work on WebKit main thread:\n{}",
        violations.join("\n")
    );
}

#[test]
fn offload_drop_off_main_thread_runs_drop_on_background_worker() {
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    struct DropProbe(mpsc::Sender<(thread::ThreadId, Option<String>)>);
    impl Drop for DropProbe {
        fn drop(&mut self) {
            let cur = thread::current();
            let _ = self
                .0
                .send((cur.id(), cur.name().map(std::string::ToString::to_string)));
        }
    }

    let caller_tid = thread::current().id();
    let (tx, rx) = mpsc::channel();
    crate::main_app::layer_attach::offload_drop_off_main_thread(DropProbe(tx));
    let (drop_tid, drop_name) = rx
        .recv_timeout(Duration::from_secs(2))
        .expect("drop must complete promptly on background worker");
    assert_ne!(
        drop_tid, caller_tid,
        "offloaded value must not drop inline on caller thread"
    );
    assert_eq!(drop_name.as_deref(), Some("rc-lease-dropper"));
}

#[test]
fn session_fullscreen_dedup_tracks_transitions_and_clears_on_destroy() {
    let st = AppState::new_for_test();
    assert!(st.check_and_update_session_fullscreen(1, false));
    assert!(!st.check_and_update_session_fullscreen(1, false));
    assert!(st.check_and_update_session_fullscreen(1, true));
    assert!(!st.check_and_update_session_fullscreen(1, true));
    assert!(st.check_and_update_session_fullscreen(2, false));
    assert!(!st.check_and_update_session_fullscreen(2, false));

    st.clear_session_window_fullscreen(1);
    assert!(
        st.check_and_update_session_fullscreen(1, true),
        "reopened window after destroy must emit initial state again"
    );
    assert!(!st.check_and_update_session_fullscreen(2, false));
}

#[test]
fn scale_factor_resync_recomputes_physical_frame_and_rejects_invalid_scales() {
    use rc_ui::metal_attach::Frame;

    let entry = crate::state::SessionEntry::new(
        7,
        &std::sync::Arc::new(rc_ui::session_bridge::ClipboardOutboundBroker::new()),
        crate::state::SessionTargetIdentity::default(),
    );
    let handle = std::sync::Arc::new(rc_ui::session_bridge::SessionHandle::spawn(
        rc_ui::session_bridge::UiSessionConfig {
            connect_addr: std::net::SocketAddr::from(([127, 0, 0, 1], 1)),
            tools_only: true,
            ..Default::default()
        },
    ));
    {
        let mut slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut active = crate::state::ActiveSession::new(7, handle, false);
        active.video_size = Some((3840, 2160));
        slot.active = Some(active);
    }

    // 尚未缓存 CSS 矩形时，ScaleFactorChanged 不应发空 StageRect。
    let mut sent = Vec::new();
    let res = entry.prepare_scale_factor_resync(2.0, |_h, w, h| sent.push((w, h)));
    assert!(res.is_none());
    assert!(sent.is_empty());

    // 先通过 prepare_stage_rect_capped 写入 1x 下的 CSS 矩形 (1000x600)。
    let _ = entry.prepare_stage_rect_capped(
        Frame {
            x: 0.0,
            y: 36.0,
            width: 1000.0,
            height: 600.0,
        },
        Some((0.0, 36.0, 1000.0, 600.0)),
        |_h, w, h| sent.push((w, h)),
    );
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].0, 1000);
    assert!(sent[0].1 >= 562 && sent[0].1 <= 564);

    // 移至 2x Retina 屏：物理尺寸应等比放大到 2000x1200（按 16:9 钳制为 2000x1125）。
    sent.clear();
    let _ = entry.prepare_scale_factor_resync(2.0, |_h, w, h| sent.push((w, h)));
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].0, 2000);
    assert!(sent[0].1 >= 1124 && sent[0].1 <= 1126);

    // 移回 1x 屏：物理尺寸回落至 1000x563。
    sent.clear();
    let _ = entry.prepare_scale_factor_resync(1.0, |_h, w, h| sent.push((w, h)));
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].0, 1000);
    assert!(sent[0].1 >= 562 && sent[0].1 <= 564);

    // 非法 scale_factor（0 / 负值 / NaN）必须静默拒绝。
    sent.clear();
    for bad in [0.0, -1.0, f64::NAN, f64::INFINITY] {
        assert!(entry
            .prepare_scale_factor_resync(bad, |_h, w, h| sent.push((w, h)))
            .is_none());
    }
    assert!(sent.is_empty());
}
