use crate::power_prompt::format_power_prompt_copy;
use rc_client_core::platform::PowerActionKind;

#[test]
fn power_prompt_copy_formats_reboot_and_shutdown_in_zh_cn() {
    let (title, body, primary) =
        format_power_prompt_copy("Alice-MacBook", PowerActionKind::Reboot, 15);
    assert!(title.contains("重启"));
    assert!(body.contains("Alice-MacBook"));
    assert!(body.contains("15"));
    assert!(primary.contains("重启"));

    let (title2, body2, primary2) = format_power_prompt_copy("", PowerActionKind::Shutdown, 30);
    assert!(title2.contains("关机"));
    assert!(body2.contains("同账号远程设备"));
    assert!(body2.contains("30"));
    assert!(primary2.contains("关机"));
}
