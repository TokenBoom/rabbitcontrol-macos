use rc_ui::app_prefs::{self, AppPrefs};
use rc_ui::auth_client::MyDeviceInfo;
use rc_ui::service_ipc::power::validate_power_action_wire;

use crate::commands::devices_security::{apply_wol_reachability_fallback, map_my_device_entry};
use crate::commands::power_action::{
    cancel_device_power_action_inner, request_device_power_action_inner,
};
use crate::commands::prefs_general::{
    general_prefs_snapshot_from_prefs, save_general_prefs_to_path, GeneralPrefsPatch,
};
use crate::state::AppState;

#[test]
fn power_action_wire_validator_accepts_only_reboot_and_shutdown() {
    assert_eq!(validate_power_action_wire("reboot"), Some("reboot"));
    assert_eq!(validate_power_action_wire("shutdown"), Some("shutdown"));
    assert!(validate_power_action_wire("sleep").is_none());
    assert!(validate_power_action_wire("REBOOT").is_none());
    assert!(validate_power_action_wire("").is_none());
}

#[test]
fn power_action_commands_reject_unauthenticated_and_invalid_inputs() {
    let state = AppState::new_for_test();
    // 未登录直接被鉴权门禁拒绝（不触及任何系统命令或网络）。
    let err = request_device_power_action_inner(&state, "604928235", "reboot", 0, false)
        .expect_err("未登录必须拒绝远程电源指令");
    assert!(!err.ui_error.code.is_empty());

    let cancel_err = cancel_device_power_action_inner(&state, "604928235", "req-1")
        .expect_err("未登录必须拒绝取消指令");
    assert!(!cancel_err.ui_error.code.is_empty());
}

#[test]
fn wol_reachability_fallback_never_overrides_authoritative_server_false() {
    let info = MyDeviceInfo {
        device_id: "222333444".to_string(),
        hostname: "office-mac".to_string(),
        os: "macos".to_string(),
        online: false,
        wol_capable: true,
        wol_reachable: Some(false),
        wol_reachability_reason: "no_relay_peer".to_string(),
        last_lan_addrs: vec!["192.168.1.50".to_string()],
        ..MyDeviceInfo::default()
    };
    let mut entry = map_my_device_entry(info, Some("111222333"));
    apply_wol_reachability_fallback(&mut entry, &["192.168.1.10".to_string()]);
    assert_eq!(
        entry.wol_reachable,
        Some(false),
        "服务端权威返回 Some(false) 时，本地 /24 兜底绝不可覆盖为 Some(true)"
    );
    assert_eq!(entry.wol_reachability_reason, "no_relay_peer");
}

#[test]
fn wol_reachability_fallback_populates_self_lan_when_server_omits_field() {
    let info = MyDeviceInfo {
        device_id: "222333444".to_string(),
        hostname: "office-mac".to_string(),
        os: "macos".to_string(),
        online: false,
        wol_capable: true,
        wol_reachable: None,
        wol_reachability_reason: String::new(),
        last_lan_addrs: vec!["192.168.1.50".to_string()],
        ..MyDeviceInfo::default()
    };
    let mut entry = map_my_device_entry(info, Some("111222333"));
    apply_wol_reachability_fallback(&mut entry, &["192.168.1.10".to_string()]);
    assert_eq!(entry.wol_reachable, Some(true));
    assert_eq!(entry.wol_reachability_reason, "self_lan");
}

#[test]
fn general_prefs_patch_persists_remote_power_flags() {
    let state = AppState::new_for_test();
    let unique = format!(
        "rc-power-prefs-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    );
    let dir = std::env::temp_dir().join(unique);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("prefs.json");

    let snap_default = general_prefs_snapshot_from_prefs(&AppPrefs::default());
    assert!(snap_default.allow_remote_power);
    assert!(snap_default.confirm_remote_power_when_active);

    let saved = save_general_prefs_to_path(
        &state,
        GeneralPrefsPatch {
            allow_remote_power: Some(false),
            confirm_remote_power_when_active: Some(false),
            ..GeneralPrefsPatch::default()
        },
        &path,
    )
    .expect("保存远程电源偏好应成功");
    assert!(!saved.allow_remote_power);
    assert!(!saved.confirm_remote_power_when_active);

    let reloaded = app_prefs::load_from_path(&path);
    assert!(!reloaded.allow_remote_power);
    assert!(!reloaded.confirm_remote_power_when_active);
    let _ = std::fs::remove_dir_all(&dir);
}
