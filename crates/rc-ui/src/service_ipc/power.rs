//! 远程重启 / 关机本地 IPC 载荷类型（拆分自 `service_ipc/mod.rs` 以守住 1,200 行上限）。

use serde::{Deserialize, Serialize};

use crate::signal_client::{DevicePowerCapabilityEvent, PowerActionStatusEvent};

/// 后台 `rc-host-agent` 一次性排空的远程电源增量事件批次（能力变更 + 控制端状态更新）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PowerEventsBatch {
    /// 同账号在线设备的 `power_control_capable` 能力增量变更事件。
    #[serde(default)]
    pub device_events: Vec<DevicePowerCapabilityEvent>,
    /// 本机作为控制端发出的远程电源请求后续状态更新事件。
    #[serde(default)]
    pub status_events: Vec<PowerActionStatusEvent>,
}

/// 校验远程电源动作严格白名单（仅允许小写 `"reboot"` 或 `"shutdown"`）。
#[must_use]
pub fn validate_power_action_wire(raw: &str) -> Option<&'static str> {
    match raw {
        "reboot" => Some("reboot"),
        "shutdown" => Some("shutdown"),
        _ => None,
    }
}
