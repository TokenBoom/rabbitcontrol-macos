use super::*;

#[test]
fn permission_status_all_granted_requires_three() {
    // 纯逻辑：三项全真才算 granted。
    let all = PermissionStatus {
        screen_recording: true,
        accessibility: true,
        input_monitoring: true,
    };
    assert!(all.all_granted());

    // 缺任何一项都不行（三种单项缺失 + 全缺）。
    assert!(!PermissionStatus {
        screen_recording: false,
        accessibility: true,
        input_monitoring: true,
    }
    .all_granted());
    assert!(!PermissionStatus {
        screen_recording: true,
        accessibility: false,
        input_monitoring: true,
    }
    .all_granted());
    assert!(!PermissionStatus {
        screen_recording: true,
        accessibility: true,
        input_monitoring: false,
    }
    .all_granted());
    assert!(!PermissionStatus::default().all_granted());
}

#[test]
fn permission_open_settings_maps_kind_correctly() {
    // 只验证 kind → URL 的映射（open_settings 真正执行会弹系统设置 GUI，
    // 不能在单测里调用）。锚点写错会静默跳到设置主页，用户找不到条目。
    for kind in [
        PermissionKind::ScreenRecording,
        PermissionKind::Accessibility,
        PermissionKind::InputMonitoring,
    ] {
        let url = settings_url(kind);
        assert!(
            url.starts_with("x-apple.systempreferences:com.apple.preference.security?Privacy_"),
            "{kind:?} 的 URL 应指向隐私与安全性面板: {url}"
        );
    }
    assert!(settings_url(PermissionKind::ScreenRecording).contains("Privacy_ScreenCapture"));
    assert!(settings_url(PermissionKind::Accessibility).contains("Privacy_Accessibility"));
    assert!(settings_url(PermissionKind::InputMonitoring).contains("Privacy_ListenEvent"));
}

#[test]
fn restart_hint_reports_changed_kinds() {
    // M4 的辅助逻辑：变化才有提示，没变化不打扰。
    let before = PermissionStatus::default();
    let same = PermissionStatus::default();
    assert!(PermissionStatus::restart_hint(&before, &same).is_none());

    let after = PermissionStatus {
        screen_recording: true,
        ..before
    };
    let hint = PermissionStatus::restart_hint(&before, &after).expect("屏幕录制变化必须产生提示");
    assert!(hint.contains("屏幕录制"), "提示要点名变化的权限: {hint}");
    assert!(hint.contains("重启"), "提示必须要求重启进程: {hint}");
}
