use super::*;

#[test]
fn snapshot_from_flags_computes_host_ready_all_granted_and_missing_required() {
    let none = PermissionSnapshot::from_flags(true, false, false, false, None);
    assert!(none.platform_supported);
    assert!(!none.host_ready);
    assert!(!none.all_granted);
    assert_eq!(none.missing_required, vec!["屏幕录制", "辅助功能"]);
    assert_eq!(none.restart_hint, None);

    let only_screen = PermissionSnapshot::from_flags(true, true, false, false, None);
    assert!(!only_screen.host_ready);
    assert!(!only_screen.all_granted);
    assert_eq!(only_screen.missing_required, vec!["辅助功能"]);

    let only_ax = PermissionSnapshot::from_flags(true, false, true, true, None);
    assert!(!only_ax.host_ready);
    assert!(!only_ax.all_granted);
    assert_eq!(only_ax.missing_required, vec!["屏幕录制"]);

    let host_ready_without_input = PermissionSnapshot::from_flags(
        true,
        true,
        true,
        false,
        Some("屏幕录制授权已变更，需要重启本进程后才能生效（macOS 限制）".to_string()),
    );
    assert!(host_ready_without_input.host_ready);
    assert!(!host_ready_without_input.all_granted);
    assert!(host_ready_without_input.missing_required.is_empty());
    assert!(host_ready_without_input.restart_hint.is_some());

    let all = PermissionSnapshot::from_flags(true, true, true, true, None);
    assert!(all.host_ready);
    assert!(all.all_granted);
    assert!(all.missing_required.is_empty());
}

#[test]
fn snapshot_serializes_with_camel_case_fields() {
    let snap =
        PermissionSnapshot::from_flags(true, true, false, false, Some("需重启生效".to_string()));
    let json = serde_json::to_value(&snap).expect("serialize PermissionSnapshot");
    assert_eq!(json["platformSupported"], true);
    assert_eq!(json["screenRecording"], true);
    assert_eq!(json["accessibility"], false);
    assert_eq!(json["inputMonitoring"], false);
    assert_eq!(json["hostReady"], false);
    assert_eq!(json["allGranted"], false);
    assert_eq!(json["missingRequired"], serde_json::json!(["辅助功能"]));
    assert_eq!(json["restartHint"], "需重启生效");
}

#[test]
fn ensure_host_ready_enforces_required_permissions_only_when_supported() {
    let missing_both = PermissionSnapshot::from_flags(true, false, false, false, None);
    let err = ensure_host_ready(&missing_both).unwrap_err();
    assert!(err.contains("屏幕录制"), "错误信息应包含屏幕录制: {err}");
    assert!(err.contains("辅助功能"), "错误信息应包含辅助功能: {err}");

    let ready = PermissionSnapshot::from_flags(true, true, true, false, None);
    assert!(ensure_host_ready(&ready).is_ok());

    let unsupported = PermissionSnapshot::from_flags(false, false, false, false, None);
    assert!(ensure_host_ready(&unsupported).is_ok());
}

#[test]
fn open_permission_settings_rejects_invalid_kind_without_spawning() {
    assert_eq!(
        parse_permission_kind("screen_recording"),
        Ok(ParsedPermissionKind::ScreenRecording)
    );
    assert_eq!(
        parse_permission_kind("accessibility"),
        Ok(ParsedPermissionKind::Accessibility)
    );
    assert_eq!(
        parse_permission_kind("input_monitoring"),
        Ok(ParsedPermissionKind::InputMonitoring)
    );

    let err = open_permission_settings("camera").unwrap_err();
    assert!(err.contains("camera"), "错误信息应指明非法类型: {err}");
    assert!(open_permission_settings("").is_err());
}

#[test]
fn permission_snapshot_maps_macos_tcc_ui_errors_and_camel_case_json() {
    let missing_screen = PermissionSnapshot::from_flags(true, false, true, true, None);
    let ui_screen = missing_screen
        .ui_error
        .as_ref()
        .expect("missing screen recording must populate ui_error");
    assert_eq!(
        ui_screen.code,
        codes::PLATFORM_MACOS_SCREEN_RECORDING_DENIED
    );
    assert_eq!(
        ui_screen.action,
        rc_client_core::ui_error::ErrorAction::OpenPermissions
    );
    let err_screen = ensure_host_ready_ui_error(&missing_screen).unwrap_err();
    assert_eq!(
        err_screen.code,
        codes::PLATFORM_MACOS_SCREEN_RECORDING_DENIED
    );

    let missing_ax = PermissionSnapshot::from_flags(true, true, false, true, None);
    assert_eq!(
        missing_ax.ui_error.as_ref().map(|e| e.code.as_str()),
        Some(codes::PLATFORM_MACOS_ACCESSIBILITY_DENIED)
    );
    assert_eq!(
        ensure_host_ready_ui_error(&missing_ax).unwrap_err().code,
        codes::PLATFORM_MACOS_ACCESSIBILITY_DENIED
    );

    let missing_input = PermissionSnapshot::from_flags(true, true, true, false, None);
    assert_eq!(
        missing_input.ui_error.as_ref().map(|e| e.code.as_str()),
        Some(codes::PLATFORM_MACOS_INPUT_MONITORING_DENIED)
    );
    assert!(ensure_host_ready_ui_error(&missing_input).is_ok());

    let all_ok = PermissionSnapshot::from_flags(true, true, true, true, None);
    assert!(all_ok.ui_error.is_none());
    let ok_json = serde_json::to_value(&all_ok).unwrap();
    assert!(ok_json.get("uiError").is_none());

    assert_eq!(
        permission_kind_ui_error("screen_recording", None).code,
        codes::PLATFORM_MACOS_SCREEN_RECORDING_DENIED
    );
    assert_eq!(
        permission_kind_ui_error("accessibility", None).code,
        codes::PLATFORM_MACOS_ACCESSIBILITY_DENIED
    );
    assert_eq!(
        permission_kind_ui_error("input_monitoring", None).code,
        codes::PLATFORM_MACOS_INPUT_MONITORING_DENIED
    );
    assert_eq!(
        permission_kind_ui_error("unknown", None).code,
        codes::VALIDATION_INVALID_INPUT
    );
}
