use super::*;

#[test]
fn format_controller_menu_label_renders_owner_assist_modes_and_fallbacks() {
    let base = rc_client_core::host_bridge::ActiveControllerSession {
        session_id: "s1".to_string(),
        controller_device_id: "604928235".to_string(),
        controller_device_name: "Alice MacBook".to_string(),
        controller_os: "macos".to_string(),
        is_owner: true,
        mode: "remote_control".to_string(),
        connected_at_ms: 1_760_000_000_000,
    };
    assert_eq!(
        format_controller_menu_label(&base),
        "Alice MacBook · 本人 · 远控"
    );

    let watch = rc_client_core::host_bridge::ActiveControllerSession {
        controller_device_name: "  ".to_string(),
        is_owner: false,
        mode: "watch_only".to_string(),
        ..base.clone()
    };
    assert_eq!(
        format_controller_menu_label(&watch),
        "设备 604928235 · 协助 · 仅观看"
    );

    let tools = rc_client_core::host_bridge::ActiveControllerSession {
        controller_device_name: String::new(),
        controller_device_id: String::new(),
        is_owner: false,
        mode: "tools".to_string(),
        ..base
    };
    assert_eq!(
        format_controller_menu_label(&tools),
        "未知控制端 · 协助 · 工具箱"
    );
}
