//! `session_tests` 单元测试。

use std::sync::atomic::Ordering;

use rc_input::InputEvent;
#[cfg(test)]
use rc_input::MouseButton;
use rc_ui::app_prefs::{self, AppPrefs, ConnectionMode};
use rc_ui::auth_client::AuthClientError;
use rc_ui::input_bridge;
use rc_ui::metal_attach::Frame;
use rc_ui::model::{self};
use rc_ui::session_bridge::{SessionCommand, SessionHandle, SessionUpdate, UiSessionConfig};
use rc_ui::ui_error::{self, codes, ErrorPlatform};

use crate::state::tests::{insert_active_session_for_test, insert_empty_session_entry_for_test};
use crate::state::{ActiveSession, ActiveSessionMeta, AppState, SessionTargetIdentity};

use rc_input::batch::modifier_bits as rc_mod;

use crate::commands::error::{
    classify_macos_session_or_signal_error, resolve_target_in_session_failure_action,
    TargetInSessionFailureAction, UiCommandError, CODE_SESSION_PREEMPTED,
    CODE_SIGNAL_TARGET_IN_SESSION,
};
use crate::commands::network_reconnect::AUTO_RECONNECT_MAX_ATTEMPTS;
use crate::commands::session::{
    parse_connect_target, resolve_session_initial_bitrate_bps,
    still_refinement_command_for_desktop_open, OpenSessionRequest,
};
use crate::commands::session_controls::ensure_session_not_watch_only;
use crate::commands::session_dispatch::{
    css_rect_to_physical_frame, forward_session_command_inner, map_web_input_event,
    map_web_input_event_for_video, prepare_disconnect_command, resolve_session_snapshot,
    resolve_session_snapshot_with_aux, validate_map_form, DisconnectCommandOutcome, MapForm,
    SessionCommandArg, StageRectMsg, WebInputEvent,
};
use crate::commands::session_routing::{
    can_reuse_headless_session, effective_target_for_mode, resolve_connection_mode,
    resolve_connection_mode_for_target,
};

#[test]
fn parse_connect_target_command_delegates_to_model() {
    assert_eq!(
        parse_connect_target("127.0.0.1:9901".to_string()).unwrap(),
        "127.0.0.1:9901"
    );
    let err = parse_connect_target("example.com:9901".to_string()).unwrap_err();
    assert!(err.contains("暂仅支持 IP:端口直连"));
}

#[test]
fn validate_map_form_command_reports_field_errors() {
    let bad = validate_map_form(MapForm {
        name: String::new(),
        local_port: "0".to_string(),
        target_addr: "  ".to_string(),
        target_port: "70000".to_string(),
    });
    assert!(!bad.valid);
    assert!(bad.name.is_some());
    assert!(bad.local_port.is_some());
    assert!(bad.target_addr.is_some());
    assert!(bad.target_port.is_some());

    let good = validate_map_form(MapForm {
        name: "ssh-tunnel".to_string(),
        local_port: "2222".to_string(),
        target_addr: "127.0.0.1".to_string(),
        target_port: "22".to_string(),
    });
    assert!(good.valid);
    assert_eq!(good.name, None);
    assert_eq!(good.local_port, None);
    assert_eq!(good.target_addr, None);
    assert_eq!(good.target_port, None);
}

#[test]
fn map_web_input_event_handles_all_kinds_and_unmapped_keys() {
    let (evs, unmapped) = map_web_input_event(&WebInputEvent::MouseMove {
        x: 500.0,
        y: 250.0,
        stage_w: 1000.0,
        stage_h: 500.0,
    });
    assert!(!unmapped);
    assert_eq!(evs, vec![InputEvent::MouseMove { x: 32768, y: 32768 }]);

    // 等比居中视频区对齐：14" MBP (1512x982) 渲染进 1280x752 stage 时，
    // metal_attach 的 Frame::fit_aspect 左右边缘精确对应 0 与 65535，无偏移。
    let stage_frame = Frame {
        x: 0.0,
        y: 48.0,
        width: 1280.0,
        height: 752.0,
    };
    let fitted = stage_frame.fit_aspect(1512, 982);
    let (left_evs, _) = map_web_input_event_for_video(
        &WebInputEvent::MouseMove {
            x: fitted.x,
            y: 0.0,
            stage_w: 1280.0,
            stage_h: 752.0,
        },
        Some((1512, 982)),
    );
    assert_eq!(left_evs, vec![InputEvent::MouseMove { x: 0, y: 0 }]);
    let (right_evs, _) = map_web_input_event_for_video(
        &WebInputEvent::MouseMove {
            x: fitted.x + fitted.width,
            y: fitted.height,
            stage_w: 1280.0,
            stage_h: 752.0,
        },
        Some((1512, 982)),
    );
    assert_eq!(
        right_evs,
        vec![InputEvent::MouseMove { x: 65535, y: 65535 }]
    );

    // DOM button: 0=Left, 1=Middle, 2=Right
    let (evs, _) = map_web_input_event(&WebInputEvent::MouseButton {
        button: 1,
        pressed: true,
    });
    assert_eq!(
        evs,
        vec![InputEvent::MouseButton {
            button: MouseButton::Middle,
            pressed: true
        }]
    );
    let (evs, _) = map_web_input_event(&WebInputEvent::MouseButton {
        button: 2,
        pressed: false,
    });
    assert_eq!(
        evs,
        vec![InputEvent::MouseButton {
            button: MouseButton::Right,
            pressed: false
        }]
    );

    let (evs, _) = map_web_input_event(&WebInputEvent::MouseWheel {
        delta_y_px: 32.0,
        line_height_px: 16.0,
        delta_x_px: 0.0,
        delta_mode: 0,
    });
    assert_eq!(
        evs,
        vec![InputEvent::MouseWheel {
            delta: -2,
            horizontal: false
        }]
    );

    let mut pixel_acc = input_bridge::WheelAccumulator::new();
    let (pixel_evs, _) = input_bridge::map_ui_input_event(
        &WebInputEvent::MouseWheel {
            delta_y_px: 6.0,
            line_height_px: 16.0,
            delta_x_px: 3.0,
            delta_mode: 0,
        },
        None,
        &mut pixel_acc,
        true,
    );
    assert_eq!(
        pixel_evs,
        vec![InputEvent::MouseWheelPixel { dx: -3, dy: -6 }]
    );

    let (line_mode_evs, _) = input_bridge::map_ui_input_event(
        &WebInputEvent::MouseWheel {
            delta_y_px: 3.0,
            line_height_px: 16.0,
            delta_x_px: 0.0,
            delta_mode: 1,
        },
        None,
        &mut pixel_acc,
        true,
    );
    assert_eq!(
        line_mode_evs,
        vec![InputEvent::MouseWheel {
            delta: -3,
            horizontal: false
        }]
    );

    let (evs, unmapped) = map_web_input_event(&WebInputEvent::Key {
        code: "KeyA".to_string(),
        pressed: true,
        ctrl: true,
        shift: false,
        alt: false,
        meta: false,
    });
    assert!(!unmapped);
    assert_eq!(
        evs,
        vec![InputEvent::Key {
            scancode: 0x1E,
            pressed: true,
            modifiers: rc_mod::LEFT_CTRL,
        }]
    );

    // 未收录键码：静默丢弃并标记 unmapped=true
    let (evs, unmapped) = map_web_input_event(&WebInputEvent::Key {
        code: "UnknownVendorKey".to_string(),
        pressed: true,
        ctrl: false,
        shift: false,
        alt: false,
        meta: false,
    });
    assert!(unmapped);
    assert!(evs.is_empty());
}

#[test]
fn css_rect_scales_to_physical_pixels() {
    let frame = css_rect_to_physical_frame(
        StageRectMsg {
            x: 10.0,
            y: 48.0,
            width: 1280.0,
            height: 752.0,
        },
        2.0,
    );
    assert_eq!(
        frame,
        Frame {
            x: 20.0,
            y: 96.0,
            width: 2560.0,
            height: 1504.0,
        }
    );
}

#[test]
fn session_command_arg_accepts_type_and_kind_tags() {
    let a: SessionCommandArg =
        serde_json::from_str(r#"{"type":"set_audio_muted","muted":true}"#).unwrap();
    assert_eq!(a.0, SessionCommand::SetAudioMuted { muted: true });

    let b: SessionCommandArg =
        serde_json::from_str(r#"{"kind":"set_audio_muted","muted":false}"#).unwrap();
    assert_eq!(b.0, SessionCommand::SetAudioMuted { muted: false });

    let c: SessionCommandArg =
        serde_json::from_str(r#"{"type":"set_clipboard_enabled","enabled":false}"#).unwrap();
    assert_eq!(c.0, SessionCommand::SetClipboardEnabled { enabled: false });

    let d: SessionCommandArg =
        serde_json::from_str(r#"{"kind":"set_clipboard_enabled","enabled":true}"#).unwrap();
    assert_eq!(d.0, SessionCommand::SetClipboardEnabled { enabled: true });

    let e: SessionCommandArg = serde_json::from_str(r#"{"type":"disconnect"}"#).unwrap();
    assert_eq!(e.0, SessionCommand::Disconnect);

    // L5：`type: null` 时回退使用 `kind`。
    let f: SessionCommandArg =
        serde_json::from_str(r#"{"type":null,"kind":"disconnect"}"#).unwrap();
    assert_eq!(f.0, SessionCommand::Disconnect);

    let g: SessionCommandArg =
        serde_json::from_str(r#"{"type":null,"kind":"set_audio_muted","muted":true}"#).unwrap();
    assert_eq!(g.0, SessionCommand::SetAudioMuted { muted: true });

    let h: SessionCommandArg =
        serde_json::from_str(r#"{"type":"set_codec","codec":"hevc"}"#).unwrap();
    assert_eq!(
        h.0,
        SessionCommand::SetCodec {
            codec: rc_ui::display_ctrl::StreamCodec::Hevc
        }
    );

    let i: SessionCommandArg =
        serde_json::from_str(r#"{"kind":"set_codec","codec":"h264"}"#).unwrap();
    assert_eq!(
        i.0,
        SessionCommand::SetCodec {
            codec: rc_ui::display_ctrl::StreamCodec::H264
        }
    );

    let j: SessionCommandArg =
        serde_json::from_str(r#"{"type":"set_codec","codec":"av1"}"#).unwrap();
    assert_eq!(
        j.0,
        SessionCommand::SetCodec {
            codec: rc_ui::display_ctrl::StreamCodec::Av1
        }
    );

    let k: SessionCommandArg =
        serde_json::from_str(r#"{"type":"set_still_refinement_enabled","enabled":false}"#).unwrap();
    assert_eq!(
        k.0,
        SessionCommand::SetStillRefinementEnabled { enabled: false }
    );

    let l: SessionCommandArg =
        serde_json::from_str(r#"{"kind":"set_still_refinement_enabled","enabled":true}"#).unwrap();
    assert_eq!(
        l.0,
        SessionCommand::SetStillRefinementEnabled { enabled: true }
    );
}

#[test]
fn still_refinement_command_respects_app_prefs_and_tools_only_mode() {
    let state = AppState::new_for_test();
    // 默认偏好为 true：升级桌面会话时无条件同步 SetStillRefinementEnabled { enabled: true }；
    // 纯工具无头会话保持 None（待后续升级桌面时再下发）。
    assert!(state.prefs.lock().unwrap().still_refinement_enabled);
    assert_eq!(
        still_refinement_command_for_desktop_open(&state, false),
        Some(SessionCommand::SetStillRefinementEnabled { enabled: true })
    );
    assert_eq!(
        still_refinement_command_for_desktop_open(&state, true),
        None
    );

    // 用户偏好关闭时：升级桌面会话下发 SetStillRefinementEnabled { enabled: false }；
    // 纯工具无头会话保持 None（待后续升级桌面时再下发）。
    state.prefs.lock().unwrap().still_refinement_enabled = false;
    assert_eq!(
        still_refinement_command_for_desktop_open(&state, false),
        Some(SessionCommand::SetStillRefinementEnabled { enabled: false })
    );
    assert_eq!(
        still_refinement_command_for_desktop_open(&state, true),
        None
    );
}

#[test]
fn open_session_request_allows_omitted_optional_stream_fields() {
    let raw = r#"{"target":"192.168.1.10:9901","watchOnly":true,"deviceName":"Studio"}"#;
    let req: OpenSessionRequest =
        serde_json::from_str(raw).expect("OpenSessionRequest 应支持省略可选宽高帧率码率字段");
    assert_eq!(req.target, "192.168.1.10:9901");
    assert!(req.watch_only);
    assert_eq!(req.device_name.as_deref(), Some("Studio"));
    assert!(!req.force_relay);
    assert_eq!(req.width, None);
    assert_eq!(req.height, None);
    assert_eq!(req.fps, None);
    assert_eq!(req.bitrate_bps, None);
}

#[test]
fn resolve_session_initial_bitrate_bps_handles_auto_explicit_and_custom_presets() {
    let mut prefs = AppPrefs::default();
    assert_eq!(prefs.bitrate_preset, app_prefs::DEFAULT_BITRATE_PRESET);

    // 默认 auto 预设，若存量持久化 bitrate_bps 偏低或来自旧版高档（如 80M），均回归核心默认 DEFAULT_BITRATE_BPS（14M）起步
    prefs.bitrate_bps = 4_000_000;
    assert_eq!(
        resolve_session_initial_bitrate_bps(None, &prefs),
        app_prefs::DEFAULT_BITRATE_BPS
    );

    prefs.bitrate_bps = 80_000_000;
    assert_eq!(
        resolve_session_initial_bitrate_bps(None, &prefs),
        app_prefs::DEFAULT_BITRATE_BPS
    );

    // 显式 cfg_bps 始终优先生效（且保底 >= 1）
    assert_eq!(
        resolve_session_initial_bitrate_bps(Some(12_000_000), &prefs),
        12_000_000
    );
    assert_eq!(resolve_session_initial_bitrate_bps(Some(0), &prefs), 1);

    // 非 auto 固定档位直接沿用 prefs.bitrate_bps（保底 >= 1）
    prefs.bitrate_preset = "14m".to_string();
    prefs.bitrate_bps = 14_000_000;
    assert_eq!(
        resolve_session_initial_bitrate_bps(None, &prefs),
        14_000_000
    );

    prefs.bitrate_bps = 0;
    assert_eq!(resolve_session_initial_bitrate_bps(None, &prefs), 1);
}

#[test]
fn resolve_connection_mode_respects_force_relay_then_request_then_prefs() {
    assert_eq!(
        resolve_connection_mode(true, Some("p2p_only"), ConnectionMode::Auto),
        ConnectionMode::TcpRelay
    );
    assert_eq!(
        resolve_connection_mode(false, Some("p2p_only"), ConnectionMode::Auto),
        ConnectionMode::P2pOnly
    );
    assert_eq!(
        resolve_connection_mode(false, Some("invalid"), ConnectionMode::TcpRelay),
        ConnectionMode::TcpRelay
    );
    assert_eq!(
        resolve_connection_mode(false, None, ConnectionMode::P2pOnly),
        ConnectionMode::P2pOnly
    );
}

#[test]
fn headless_reuse_matches_same_target_across_phases_without_teardown() {
    let mut active = ActiveSession::new(42, (), false);
    active.set_meta(ActiveSessionMeta {
        target: "604 928 235".to_string(),
        device_key: "604928235".to_string(),
        device_name: "Studio Mac".to_string(),
        relay_target_id: Some("604928235".to_string()),
        tools_only: true,
        media_active: false,
        phase: "connecting".to_string(),
        connection_mode: ConnectionMode::Auto,
        ..Default::default()
    });
    let parsed_same = model::parse_connect_input("604928235").unwrap();
    let parsed_other = model::parse_connect_input("999888777").unwrap();

    // connecting / connected / reconnecting 同目标纯工具会话均直接复用，不拆旧会话。
    for phase in ["connecting", "connected", "reconnecting"] {
        active.meta.phase = phase.to_string();
        assert!(
            can_reuse_headless_session(
                &active,
                "604928235",
                &parsed_same,
                "604928235",
                Some("604928235"),
            ),
            "phase={phase} should reuse same-target session"
        );
    }

    // 不同目标不可复用。
    assert!(!can_reuse_headless_session(
        &active,
        "999888777",
        &parsed_other,
        "999888777",
        Some("999888777"),
    ));

    // 观看模式不可复用于可写工具会话。
    active.watch_only = true;
    assert!(!can_reuse_headless_session(
        &active,
        "604928235",
        &parsed_same,
        "604928235",
        Some("604928235"),
    ));

    // disconnecting 中不可复用。
    active.watch_only = false;
    active.disconnecting = true;
    assert!(!can_reuse_headless_session(
        &active,
        "604928235",
        &parsed_same,
        "604928235",
        Some("604928235"),
    ));
}

#[test]
fn session_snapshot_returns_reconnecting_connecting_and_terminal_error_for_current_epoch() {
    let state = AppState::new_for_test();
    let meta = ActiveSessionMeta {
        target: "604928235".to_string(),
        device_key: "604928235".to_string(),
        device_name: "Studio Mac".to_string(),
        ..Default::default()
    };
    let entry =
        insert_empty_session_entry_for_test(&state, 1, SessionTargetIdentity::from_meta(&meta));
    let epoch = entry.open_epoch.fetch_add(1, Ordering::AcqRel) + 1;
    entry.save_last_params(true, meta);

    // 1) 信令协商期返回 Connecting（携带 watch_only）。
    entry.connecting_epoch.store(epoch, Ordering::Release);
    assert_eq!(
        resolve_session_snapshot(&state, 1).0,
        Some(SessionUpdate::Connecting {
            phase: rc_ui::session_bridge::ConnectPhase::Connecting,
            watch_only: true,
        })
    );
    entry.clear_connecting_epoch(epoch);

    // 2) 自动重连期返回 Reconnecting（携带最新 attempt/max_attempts/reason）。
    let reconn_guard = entry
        .try_acquire_auto_reconnect(epoch, 2, "对端短暂失联".to_string())
        .expect("acquire reconnect");
    assert_eq!(
        resolve_session_snapshot(&state, 1).0,
        Some(SessionUpdate::Reconnecting {
            attempt: 2,
            max_attempts: AUTO_RECONNECT_MAX_ATTEMPTS,
            reason: "对端短暂失联".to_string(),
        })
    );
    drop(reconn_guard);

    // 3) 快速/早期失败写入当前 epoch 终态错误后，晚加载 S1 通过 session_snapshot 可 100% 补领 Ended（附带结构化 UiError）。
    entry.record_terminal_error_with_ui_if_epoch(epoch, "对端设备离线".to_string(), None);
    assert_eq!(
        resolve_session_snapshot(&state, 1).0,
        Some(SessionUpdate::Ended {
            reason: "对端设备离线".to_string(),
            recoverable: false,
            ui_error: Some(classify_macos_session_or_signal_error("对端设备离线")),
        })
    );

    // 4) 进入新一代次后，旧 epoch 终态错误绝不会串台返回给新窗口。
    let _next_epoch = entry.open_epoch.fetch_add(1, Ordering::AcqRel) + 1;
    assert_eq!(resolve_session_snapshot(&state, 1).0, None);
}

#[test]
fn disconnect_command_on_empty_slot_cancels_auto_reconnect_and_connecting_epoch() {
    let state = AppState::new_for_test();
    let entry = insert_empty_session_entry_for_test(&state, 2, SessionTargetIdentity::default());
    let epoch1 = entry.open_epoch.fetch_add(1, Ordering::AcqRel) + 1;
    let reconn_guard = entry
        .try_acquire_auto_reconnect(epoch1, 3, "网络波动".to_string())
        .expect("acquire auto reconnect");
    entry.auto_reconnect_attempts.store(3, Ordering::Release);
    entry.connecting_epoch.store(epoch1, Ordering::Release);
    entry.record_terminal_error_with_ui_if_epoch(epoch1, "旧失败".to_string(), None);
    let wake_before = *entry.auto_reconnect_wake.0.lock().unwrap();

    let outcome = prepare_disconnect_command(&state, 2, false);
    assert!(matches!(outcome, DisconnectCommandOutcome::EmptySlot(_)));
    assert_eq!(entry.open_epoch.load(Ordering::Acquire), epoch1 + 1);
    assert_eq!(entry.connecting_epoch.load(Ordering::Acquire), 0);
    assert_eq!(entry.auto_reconnect_attempts.load(Ordering::Acquire), 0);
    assert!(entry.state.lock().unwrap().last_terminal_error.is_none());
    assert!(
        !entry.is_auto_reconnect_active(),
        "Disconnect 后即使旧任务尚未 drop 守卫，is_auto_reconnect_active 也必须立即为 false"
    );
    assert!(
        *entry.auto_reconnect_wake.0.lock().unwrap() > wake_before,
        "Disconnect 必须唤醒退避睡眠中的自动重连任务"
    );
    assert!(!entry.session_info().active);

    drop(reconn_guard);
    assert_eq!(entry.auto_reconnect_active.load(Ordering::Acquire), 0);
}

#[test]
fn persisted_tcp_relay_falls_back_to_auto_for_pure_direct_ip_without_overwriting_prefs() {
    let direct = model::parse_connect_input("192.168.1.50:9901").unwrap();
    let device_id = model::parse_connect_input("604928235").unwrap();

    // 1) 全局持久化偏好为 TcpRelay，未显式传 force_relay / connection_mode，纯 IP 直连（无 relay_target_id）自动回退 Auto。
    let fallback_mode =
        resolve_connection_mode_for_target(false, None, ConnectionMode::TcpRelay, &direct, None);
    assert_eq!(fallback_mode, ConnectionMode::Auto);
    assert_eq!(
        effective_target_for_mode(direct.clone(), None, fallback_mode).unwrap(),
        direct
    );

    // 2) 若显式传 force_relay=true 或 connection_mode="tcp_relay"，仍保持 TcpRelay 并由 effective_target_for_mode 报错。
    let explicit_force =
        resolve_connection_mode_for_target(true, None, ConnectionMode::Auto, &direct, None);
    assert_eq!(explicit_force, ConnectionMode::TcpRelay);
    assert!(effective_target_for_mode(direct.clone(), None, explicit_force).is_err());

    let explicit_mode = resolve_connection_mode_for_target(
        false,
        Some("tcp_relay"),
        ConnectionMode::Auto,
        &direct,
        None,
    );
    assert_eq!(explicit_mode, ConnectionMode::TcpRelay);
    assert!(effective_target_for_mode(direct.clone(), None, explicit_mode).is_err());

    // 3) 9 位设备码或绑定了 relay_target_id 的局域网直连仍尊重持久化 TcpRelay。
    assert_eq!(
        resolve_connection_mode_for_target(
            false,
            None,
            ConnectionMode::TcpRelay,
            &device_id,
            Some("604928235"),
        ),
        ConnectionMode::TcpRelay
    );
    assert_eq!(
        resolve_connection_mode_for_target(
            false,
            None,
            ConnectionMode::TcpRelay,
            &direct,
            Some("604928235"),
        ),
        ConnectionMode::TcpRelay
    );
}

#[test]
fn ui_command_error_maps_auth_signal_session_tcc_and_tool_forbidden() {
    let auth_err = AuthClientError::Api {
        status: 401,
        code: "INVALID_CREDENTIALS".to_string(),
        message: "邮箱或密码错误".to_string(),
    };
    let cmd_auth = UiCommandError::from_auth_error(&auth_err);
    assert_eq!(cmd_auth.ui_error.code, codes::AUTH_INVALID_CREDENTIALS);
    assert_eq!(cmd_auth.ui_error.status, Some(401));
    let auth_json = serde_json::to_value(&cmd_auth).expect("serialize UiCommandError");
    assert_eq!(
        auth_json["uiError"]["code"],
        codes::AUTH_INVALID_CREDENTIALS
    );
    assert!(!auth_json["message"].as_str().unwrap_or("").is_empty());

    let reuse_err = AuthClientError::ReloginRequired("TOKEN_REUSE_DETECTED".to_string());
    let cmd_reuse = UiCommandError::from_auth_error(&reuse_err);
    assert_eq!(cmd_reuse.ui_error.code, codes::AUTH_TOKEN_REUSE_DETECTED);

    let offline_ui = classify_macos_session_or_signal_error("对端设备离线");
    assert_eq!(offline_ui.code, codes::SIGNAL_PEER_OFFLINE);

    let auth_rej_ui = classify_macos_session_or_signal_error("访问密码校验失败");
    assert_eq!(auth_rej_ui.code, codes::SESSION_AUTH_REJECTED);

    let host_tcc = UiCommandError::from_host_error("缺少屏幕录制权限，无法采集画面");
    assert_eq!(
        host_tcc.ui_error.code,
        codes::PLATFORM_MACOS_SCREEN_RECORDING_DENIED
    );

    // 本地磁盘 I/O Permission denied（会话允许文件互传）绝不得误判为 tool.forbidden。
    let os_perm_denied = UiCommandError::from_file_tool_error_with_policy(
        "打开本地文件失败: Permission denied (os error 13)",
        true,
    );
    assert_eq!(
        os_perm_denied.ui_error.code,
        codes::TOOL_FILE_TRANSFER_FAILED
    );

    let zh_perm_denied =
        UiCommandError::from_file_tool_error_with_policy("写入目标目录失败：目录权限不足", true);
    assert_eq!(
        zh_perm_denied.ui_error.code,
        codes::TOOL_FILE_TRANSFER_FAILED
    );

    // 会话策略明确关闭文件互传，或核心层返回规范 tool.forbidden 文案时才映射为 tool.forbidden。
    let policy_denied = UiCommandError::from_file_tool_error_with_policy("任意文件调用失败", false);
    assert_eq!(policy_denied.ui_error.code, codes::TOOL_FORBIDDEN);
    assert!(policy_denied.ui_error.message.contains("文件传输"));

    let core_forbidden_msg = ui_error::tool_forbidden_ui_error(
        rc_session::TOOL_CHANNEL_FILE,
        ErrorPlatform::Macos,
        None,
    )
    .message;
    let core_denied = UiCommandError::from_file_tool_error_with_policy(core_forbidden_msg, true);
    assert_eq!(core_denied.ui_error.code, codes::TOOL_FORBIDDEN);

    let file_generic = UiCommandError::from_file_tool_error_with_policy("磁盘空间不足", true);
    assert_eq!(file_generic.ui_error.code, codes::TOOL_FILE_TRANSFER_FAILED);
}

#[test]
fn open_session_request_takeover_defaults_false_and_parses_true() {
    let base: OpenSessionRequest = serde_json::from_str(r#"{"target":"604928235"}"#)
        .expect("parse OpenSessionRequest without takeover");
    assert!(!base.takeover);

    let takeover_req: OpenSessionRequest =
        serde_json::from_str(r#"{"target":"604928235","takeover":true}"#)
            .expect("parse OpenSessionRequest with takeover");
    assert!(takeover_req.takeover);
}

#[test]
fn session_or_signal_error_classifies_target_in_session_and_preempted() {
    let sig_busy = UiCommandError::from_session_or_signal_error(
        "服务器拒绝请求 (target_in_session)：目标设备正在被控制中，需要确认接管",
    );
    assert_eq!(sig_busy.ui_error.code, CODE_SIGNAL_TARGET_IN_SESSION);

    let lan_busy = UiCommandError::from_session_or_signal_error(
        "HostBusyControlled: host already has an active controller",
    );
    assert_eq!(lan_busy.ui_error.code, CODE_SIGNAL_TARGET_IN_SESSION);

    let preempted = UiCommandError::from_session_or_signal_error("ByeReceived(Preempted)");
    assert_eq!(preempted.ui_error.code, CODE_SESSION_PREEMPTED);
    assert!(!preempted.ui_error.retryable);
}

#[test]
fn target_in_session_failure_action_focuses_main_even_for_headless_tools() {
    assert_eq!(
        resolve_target_in_session_failure_action(true, false, false),
        TargetInSessionFailureAction::PromptTakeoverOnMain {
            destroy_session_window: true,
        }
    );
    assert_eq!(
        resolve_target_in_session_failure_action(true, true, false),
        TargetInSessionFailureAction::PromptTakeoverOnMain {
            destroy_session_window: false,
        }
    );
    assert_eq!(
        resolve_target_in_session_failure_action(true, true, true),
        TargetInSessionFailureAction::EmitSessionEnded
    );
    assert_eq!(
        resolve_target_in_session_failure_action(false, true, false),
        TargetInSessionFailureAction::EmitSessionEnded
    );
}

#[test]
fn watch_only_guards_host_controls_and_lock_on_exit() {
    let state = AppState::new_for_test();
    let handle = SessionHandle::spawn(UiSessionConfig {
        connect_addr: std::net::SocketAddr::from(([127, 0, 0, 1], 1)),
        tools_only: true,
        watch_only: true,
        ..Default::default()
    });
    let mut active = ActiveSession::new(101, std::sync::Arc::new(handle), true);
    active.meta.audio_enabled = true;
    active.meta.clipboard_enabled = true;
    insert_active_session_for_test(&state, active);

    let err_ctrl = ensure_session_not_watch_only(&state, 101, "防窥隐私设置").unwrap_err();
    assert!(
        err_ctrl.contains("观看模式"),
        "watch_only control guard must reject: {err_ctrl}"
    );

    let err_lock = forward_session_command_inner(&state, 101, SessionCommand::LockRemoteScreen)
        .expect_err("watch_only must reject LockRemoteScreen");
    assert!(
        err_lock.contains("观看模式"),
        "unexpected watch_only lock err: {err_lock}"
    );

    // 观看模式即使设置 lock_on_exit=true，断开也绝不锁定被控端。
    let outcome = prepare_disconnect_command(&state, 101, true);
    assert!(matches!(outcome, DisconnectCommandOutcome::SentNow));
}

#[test]
fn forward_session_command_syncs_active_meta_and_last_session_params() {
    let state = AppState::new_for_test();
    let handle = SessionHandle::spawn(UiSessionConfig {
        connect_addr: std::net::SocketAddr::from(([127, 0, 0, 1], 1)),
        tools_only: true,
        ..Default::default()
    });
    let mut active = ActiveSession::new(202, std::sync::Arc::new(handle), false);
    active.meta.audio_enabled = true;
    active.meta.clipboard_enabled = true;
    active.meta.bitrate_bps = 8_000_000;
    let entry = insert_active_session_for_test(&state, active);

    let no_info =
        forward_session_command_inner(&state, 202, SessionCommand::SetBitrate { bps: 4_000_000 })
            .expect("set_bitrate");
    assert!(no_info.is_none());

    forward_session_command_inner(
        &state,
        202,
        SessionCommand::SetStreamParams {
            width: 1280,
            height: 720,
            fps: 90,
        },
    )
    .expect("set_stream_params");

    let info_audio =
        forward_session_command_inner(&state, 202, SessionCommand::SetAudioMuted { muted: true })
            .expect("set_audio_muted")
            .expect("audio change emits ActiveSessionInfo");
    assert!(!info_audio.audio_enabled);

    let info_clip = forward_session_command_inner(
        &state,
        202,
        SessionCommand::SetClipboardEnabled { enabled: false },
    )
    .expect("set_clipboard_enabled")
    .expect("clipboard change emits ActiveSessionInfo");
    assert!(!info_clip.clipboard_enabled);

    let (_, saved_meta) = entry
        .state
        .lock()
        .unwrap()
        .last_session_params
        .clone()
        .expect("last_session_params must be updated");
    assert_eq!(saved_meta.bitrate_bps, 4_000_000);
    assert_eq!(saved_meta.width, 1280);
    assert_eq!(saved_meta.height, 720);
    assert_eq!(saved_meta.fps, 90);
    assert!(!saved_meta.audio_enabled);
    assert!(!saved_meta.clipboard_enabled);

    let cur_info = entry.session_info();
    assert!(!cur_info.audio_enabled);
    assert!(!cur_info.clipboard_enabled);
}

#[test]
fn resolve_session_snapshot_with_aux_replays_cached_updates_for_live_session() {
    let state = AppState::new_for_test();
    let handle = SessionHandle::spawn(UiSessionConfig {
        connect_addr: std::net::SocketAddr::from(([127, 0, 0, 1], 1)),
        tools_only: true,
        ..Default::default()
    });
    let mut active = ActiveSession::new(303, std::sync::Arc::new(handle), false);
    active.last_display_config = Some(SessionUpdate::DisplayConfig {
        width: 3024,
        height: 1964,
        display_width: 1512,
        display_height: 982,
        display_hidpi: true,
        fps: 120,
        native_width: 1512,
        native_height: 982,
        max_fps: 120,
        codec: Some("hevc".to_string()),
        supported_codecs: vec!["hevc".to_string(), "h264".to_string()],
        client_supports_hevc: true,
        capture_backend: Some("SCK".to_string()),
        encoder_hardware: Some(true),
        presets: Vec::new(),
        advisory: rc_ui::display_ctrl::HighRefreshAdvisory::default(),
        adaptive_reason: None,
        requested_width: None,
        requested_height: None,
        requested_fps: None,
        refinement_caps: None,
    });
    active.last_privacy_state = Some(SessionUpdate::PrivacyState {
        mode: "black".to_string(),
        preset: "preset-1".to_string(),
        supported: true,
    });
    active.last_host_mute_state = Some(SessionUpdate::HostMuteState {
        muted: true,
        supported: true,
    });
    active.last_mouse_mode_state = Some(SessionUpdate::MouseModeState {
        mode: "local".to_string(),
    });
    active.last_displays_state = Some(SessionUpdate::DisplaysState {
        displays: Vec::new(),
        active_display_id: 1,
    });
    active.last_network_diagnostics = Some(SessionUpdate::NetworkDiagnostics(
        rc_ui::session_bridge::NetworkDiagnostics {
            self_nat_type: "cone_verified".to_string(),
            self_nat_port_delta: Some(0),
            self_nat_filtering: Some("port_independent".to_string()),
            peer_nat_type: "apdm_random".to_string(),
            peer_nat_port_delta: None,
            peer_nat_filtering: None,
            active_transport: Some("UDP P2P".to_string()),
            stages: Vec::new(),
            direct_fail_reasons: Vec::new(),
        },
    ));
    active.cache_cursor_shape_state(SessionUpdate::CursorShapeState {
        visible: true,
        has_custom_shape: true,
        shape_id: 42,
        width: 18,
        height: 36,
        hotspot_x: 8,
        hotspot_y: 18,
        scale_pct: 200,
        rgba_b64: Some("AAAA".to_string()),
    });
    // Repeat shape_id with rgba_b64=None must preserve cached RGBA bytes for S1 snapshot replay.
    active.cache_cursor_shape_state(SessionUpdate::CursorShapeState {
        visible: true,
        has_custom_shape: true,
        shape_id: 42,
        width: 18,
        height: 36,
        hotspot_x: 8,
        hotspot_y: 18,
        scale_pct: 200,
        rgba_b64: None,
    });
    let entry = insert_active_session_for_test(&state, active);

    let (_snap, aux) = resolve_session_snapshot_with_aux(&state, 303);
    assert!(aux.display_config.is_some());
    assert!(aux.privacy_state.is_some());
    assert!(aux.host_mute_state.is_some());
    assert!(aux.mouse_mode_state.is_some());
    assert!(aux.displays_state.is_some());
    assert!(matches!(
        aux.network_diagnostics,
        Some(SessionUpdate::NetworkDiagnostics(_))
    ));
    match aux.cursor_shape_state {
        Some(SessionUpdate::CursorShapeState {
            shape_id: 42,
            scale_pct: 200,
            rgba_b64: Some(ref b64),
            ..
        }) => assert_eq!(b64, "AAAA"),
        other => panic!("expected rehydrated cursor_shape_state, got {other:?}"),
    }

    // disconnecting 后禁止重放任何陈旧辅助状态。
    entry
        .state
        .lock()
        .unwrap()
        .active
        .as_mut()
        .unwrap()
        .disconnecting = true;
    let (_snap2, aux2) = resolve_session_snapshot_with_aux(&state, 303);
    assert!(aux2.display_config.is_none());
    assert!(aux2.network_diagnostics.is_none());
    assert!(aux2.cursor_shape_state.is_none());
}

#[test]
fn poller_excludes_network_diagnostics_from_top_snapshot_and_clears_on_reconnecting() {
    use crate::commands::session_dispatch::should_emit_snap_before_aux;
    use crate::main_app::{is_cacheable_session_snapshot, sync_network_diagnostics_cache};
    use crate::state::CachedSessionAuxUpdates;
    use rc_ui::hud::HudSnapshot;
    use rc_ui::session_bridge::{ConnectPhase, NetworkDiagnostics};

    let diag = SessionUpdate::NetworkDiagnostics(NetworkDiagnostics {
        self_nat_type: "apdm_random".to_string(),
        self_nat_port_delta: None,
        self_nat_filtering: Some("address_port_dependent".to_string()),
        peer_nat_type: "apdm_random".to_string(),
        peer_nat_port_delta: None,
        peer_nat_filtering: None,
        active_transport: Some("TCP Relay".to_string()),
        stages: Vec::new(),
        direct_fail_reasons: vec!["UDP P2P 350ms 超时".to_string()],
    });
    let connecting = SessionUpdate::Connecting {
        phase: ConnectPhase::Connecting,
        watch_only: false,
    };
    let negotiated = SessionUpdate::Negotiated {
        width: 1920,
        height: 1080,
        fps: 60,
        bitrate_bps: 14_000_000,
        backend: "videotoolbox+metal".to_string(),
        watch_only: false,
        transport: "TCP Relay".to_string(),
        mtls_active: true,
        peer_cert_fingerprint: None,
        local_ip: None,
        remote_ip: None,
    };
    let hud = SessionUpdate::Hud(HudSnapshot {
        elapsed: "00:00:05".to_string(),
        transport: "TCP Relay",
        fps: 60.0,
        bitrate_kbps: 8200.0,
        rtt_ms: Some(18.5),
        frame_ms: Some(9.2),
        loss_pct: 0.0,
        resolution: "1920x1080".to_string(),
        display_width: 1920,
        display_height: 1080,
        display_hidpi: false,
        resolution_label: "1920x1080".to_string(),
    });
    let reconnecting = SessionUpdate::Reconnecting {
        attempt: 1,
        max_attempts: 8,
        reason: "网络中断".to_string(),
    };

    // 1) NetworkDiagnostics 严禁覆盖 Connecting / Negotiated / Hud 顶层快照。
    assert!(!is_cacheable_session_snapshot(&diag));
    assert!(is_cacheable_session_snapshot(&connecting));
    assert!(is_cacheable_session_snapshot(&negotiated));
    assert!(is_cacheable_session_snapshot(&hud));

    let batch = [negotiated.clone(), diag.clone()];
    let latest_top = batch
        .iter()
        .rev()
        .find(|u| is_cacheable_session_snapshot(u));
    assert_eq!(latest_top, Some(&negotiated));

    let hud_batch = [hud.clone(), diag.clone()];
    let latest_hud_top = hud_batch
        .iter()
        .rev()
        .find(|u| is_cacheable_session_snapshot(u));
    assert_eq!(latest_hud_top, Some(&hud));

    // 2) 晚挂载存在辅助重放事件时，Connecting / Negotiated 必须先于 aux 发射。
    let empty_aux = CachedSessionAuxUpdates::default();
    assert!(!empty_aux.has_any_replayable());
    assert!(!should_emit_snap_before_aux(Some(&connecting), &empty_aux));

    let diag_aux = CachedSessionAuxUpdates {
        network_diagnostics: Some(diag.clone()),
        ..Default::default()
    };
    assert!(diag_aux.has_any_replayable());
    assert!(should_emit_snap_before_aux(Some(&connecting), &diag_aux));
    assert!(should_emit_snap_before_aux(Some(&negotiated), &diag_aux));
    assert!(!should_emit_snap_before_aux(Some(&hud), &diag_aux));
    assert!(!should_emit_snap_before_aux(None, &diag_aux));

    // 3) poller 缓存 NetworkDiagnostics，Connecting/Negotiated 不误清，Reconnecting 清空。
    let handle = SessionHandle::spawn(UiSessionConfig {
        connect_addr: std::net::SocketAddr::from(([127, 0, 0, 1], 1)),
        tools_only: true,
        ..Default::default()
    });
    let mut active = ActiveSession::new(501, handle, false);
    assert!(active.last_network_diagnostics.is_none());

    sync_network_diagnostics_cache(&mut active, &diag);
    assert_eq!(active.last_network_diagnostics, Some(diag.clone()));

    // Connecting / Negotiated 等非重连事件不得误清缓存。
    sync_network_diagnostics_cache(&mut active, &connecting);
    assert_eq!(active.last_network_diagnostics, Some(diag.clone()));
    sync_network_diagnostics_cache(&mut active, &negotiated);
    assert_eq!(active.last_network_diagnostics, Some(diag));

    // Reconnecting 必须清空旧网络诊断缓存。
    sync_network_diagnostics_cache(&mut active, &reconnecting);
    assert!(active.last_network_diagnostics.is_none());

    // 4) poller 缓存 HostScreenState，Reconnecting 必须清空陈旧无屏/锁屏状态，
    //    而重连后 Negotiated 不得误清重连期间收到的新 HostScreenState。
    let no_display = SessionUpdate::HostScreenState {
        locked: false,
        capture_suspended: true,
        login_window: false,
        username: None,
        supports_desktop_unlock: false,
        no_display_output: true,
        no_display_hint: Some("被控端未检测到可用显示器输出".to_string()),
    };
    crate::main_app::sync_host_screen_state_cache(&mut active, &no_display);
    let cached = active
        .host_screen_state
        .as_ref()
        .expect("HostScreenState must be cached");
    assert!(cached.no_display_output);
    assert_eq!(
        cached.no_display_hint.as_deref(),
        Some("被控端未检测到可用显示器输出")
    );

    // Reconnecting 清空旧屏幕状态，防止重连恢复正常后向晚挂载 S1 重放陈旧遮罩。
    crate::main_app::sync_host_screen_state_cache(&mut active, &reconnecting);
    assert!(active.host_screen_state.is_none());

    // 重连期间收到新的 HostScreenState 后，紧随其后的 Negotiated 不得覆盖/清空。
    crate::main_app::sync_host_screen_state_cache(&mut active, &no_display);
    crate::main_app::sync_host_screen_state_cache(&mut active, &negotiated);
    assert!(active
        .host_screen_state
        .as_ref()
        .is_some_and(|s| s.no_display_output));
}

#[test]
fn still_refinement_live_sync_and_command_dispatch() {
    use crate::commands::server_prefs::sync_live_still_refinement;

    let state = AppState::new_for_test();
    assert!(!sync_live_still_refinement(&state, false));
    assert!(forward_session_command_inner(
        &state,
        401,
        SessionCommand::SetStillRefinementEnabled { enabled: false }
    )
    .is_err());

    // tools_only 会话跳过静止锐化下发。
    let tools_handle = SessionHandle::spawn(UiSessionConfig {
        connect_addr: std::net::SocketAddr::from(([127, 0, 0, 1], 1)),
        tools_only: true,
        ..Default::default()
    });
    let mut tools_active = ActiveSession::new(401, std::sync::Arc::new(tools_handle), false);
    tools_active.meta.tools_only = true;
    insert_active_session_for_test(&state, tools_active);
    assert!(!sync_live_still_refinement(&state, false));

    // 桌面活动会话同步成功，并允许 via session_command 热切（黑洞地址 + 临时 mTLS 避免 10µs fail-closed 竞态）。
    let desktop_handle = std::sync::Arc::new(SessionHandle::spawn(UiSessionConfig {
        connect_addr: std::net::SocketAddr::from(([192, 0, 2, 1], 9901)),
        tools_only: true,
        still_refinement_enabled: false,
        mtls_config: Some(
            crate::state::multi_session_tests::ephemeral_test_mtls_bundle("402000001"),
        ),
        ..Default::default()
    }));
    let mut desktop_active = ActiveSession::new(402, desktop_handle, false);
    desktop_active.meta.tools_only = false;
    let desktop_entry = insert_active_session_for_test(&state, desktop_active);

    assert!(sync_live_still_refinement(&state, true));
    assert!(forward_session_command_inner(
        &state,
        402,
        SessionCommand::SetStillRefinementEnabled { enabled: false }
    )
    .is_ok());

    desktop_entry
        .state
        .lock()
        .unwrap()
        .active
        .as_mut()
        .unwrap()
        .disconnecting = true;
    assert!(!sync_live_still_refinement(&state, true));
}

#[test]
fn prepare_session_security_enforces_device_id_and_mtls_with_spec_codes() {
    use crate::commands::session_routing::prepare_session_security;
    use rc_ui::ui_error::codes;

    let state = AppState::new_for_test();

    // 1) 无 9 位设备码（裸 IP）即使传 encrypt_connection=false 也必须返回 VALIDATION_INVALID_INPUT。
    let err_no_did = match prepare_session_security(&state, None, None, false, false) {
        Ok(_) => panic!("missing relay_target_id must be rejected"),
        Err(err) => err,
    };
    assert_eq!(err_no_did.ui_error.code, codes::VALIDATION_INVALID_INPUT);

    // 2) 有 9 位设备码但本机设备证书 / CA 未就绪，即使传 encrypt_connection=false 也必须返回 PKI_CERT_MISSING。
    let err_no_cert = match prepare_session_security(&state, Some("604928235"), None, false, false)
    {
        Ok(_) => panic!("missing mTLS cert bundle must be rejected"),
        Err(err) => err,
    };
    assert_eq!(err_no_cert.ui_error.code, codes::PKI_CERT_MISSING);
}

#[test]
fn forward_session_command_validates_set_stream_params_structure() {
    let state = AppState::new_for_test();
    let handle = SessionHandle::spawn(UiSessionConfig {
        connect_addr: std::net::SocketAddr::from(([127, 0, 0, 1], 1)),
        tools_only: true,
        ..Default::default()
    });
    let active = ActiveSession::new(303, std::sync::Arc::new(handle), false);
    let _entry = insert_active_session_for_test(&state, active);

    assert!(forward_session_command_inner(
        &state,
        303,
        SessionCommand::SetStreamParams {
            width: 0,
            height: 0,
            fps: 0,
        },
    )
    .is_err());
    assert!(forward_session_command_inner(
        &state,
        303,
        SessionCommand::SetStreamParams {
            width: 1920,
            height: 0,
            fps: 60,
        },
    )
    .is_err());
    assert!(forward_session_command_inner(
        &state,
        303,
        SessionCommand::SetStreamParams {
            width: 0,
            height: 1080,
            fps: 60,
        },
    )
    .is_err());

    // 纯切换帧率 (width=0, height=0, fps>0) 与完整切换分辨率均必须放行。
    assert!(forward_session_command_inner(
        &state,
        303,
        SessionCommand::SetStreamParams {
            width: 0,
            height: 0,
            fps: 120,
        },
    )
    .is_ok());
    assert!(forward_session_command_inner(
        &state,
        303,
        SessionCommand::SetStreamParams {
            width: 1920,
            height: 1080,
            fps: 60,
        },
    )
    .is_ok());
}

#[test]
fn codec_choice_state_is_not_cacheable_as_top_level_session_snapshot() {
    let snap = rc_ui::session_bridge::CodecChoiceSnapshot {
        v1_active: true,
        probing: false,
        desired_mode: rc_ui::display_ctrl::CodecChoiceMode::Auto,
        desired_codec: None,
        host_actual_codec: rc_ui::display_ctrl::StreamCodec::H264,
        client_rendered_codec: Some(rc_ui::display_ctrl::StreamCodec::H264),
        host_acceleration: rc_pipeline::CodecAccelerationEvidence::VerifiedHardware,
        host_backend: Some("videotoolbox".to_string()),
        client_acceleration: rc_pipeline::CodecAccelerationEvidence::Unverified,
        client_backend: Some("videotoolbox".to_string()),
        switch_state: rc_ui::session_bridge::CodecChoiceUiState::Idle,
        last_reason: rc_pipeline::CodecRestrictionReason::None,
        options: Vec::new(),
    };
    assert!(!crate::is_cacheable_session_snapshot(
        &SessionUpdate::CodecChoiceState(snap),
    ));
}
