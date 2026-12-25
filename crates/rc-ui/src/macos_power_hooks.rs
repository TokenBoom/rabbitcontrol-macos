//! macOS 远程重启 / 关机平台执行钩子（经 `daemon.sock` 委托 root `rc-daemon` 执行 `/sbin/shutdown`）。
//!
//! 独立实现于 `rc-ui` 并注册至 `rc_client_core::platform::register_power_hooks`，
//! 彻底消除 `rc-platform-macos` ↔ `rc-ui` 循环依赖并保持 `rc-ui` 100% 零 `unsafe`。

use std::sync::Arc;
use std::time::Duration;

use rc_client_core::config_paths;
use rc_client_core::platform::{ClientPowerHooks, PowerActionCapability, PowerActionKind};

use crate::service_ipc::{is_unix_socket_listening, IpcClient, ServiceRequest, ServiceResponse};

/// 未安装或未运行系统级后台服务时返回的统一引导提示。
pub const MACOS_POWER_SERVICE_REQUIRED_HINT: &str =
    "需安装并运行系统级后台被控服务后方可执行远程重启/关机（请前往「设置 → 常规 → 系统级后台被控服务」一键安装）";

/// macOS 远程电源钩子实现。
pub struct MacosPowerHooks;

impl MacosPowerHooks {
    /// 检测 `daemon.sock` 是否在线并返回当前能力快照。
    #[must_use]
    pub fn probe_capability() -> PowerActionCapability {
        #[cfg(target_os = "macos")]
        {
            if is_unix_socket_listening(&config_paths::daemon_socket_path()) {
                PowerActionCapability::Supported
            } else {
                PowerActionCapability::RequiresService {
                    detail: MACOS_POWER_SERVICE_REQUIRED_HINT.to_string(),
                }
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            PowerActionCapability::Unsupported
        }
    }
}

impl ClientPowerHooks for MacosPowerHooks {
    fn power_action_capability(&self) -> PowerActionCapability {
        Self::probe_capability()
    }

    fn execute_power_action(&self, action: PowerActionKind, force: bool) -> Result<(), String> {
        #[cfg(target_os = "macos")]
        {
            let daemon_sock = config_paths::daemon_socket_path();
            if !is_unix_socket_listening(&daemon_sock) {
                return Err(MACOS_POWER_SERVICE_REQUIRED_HINT.to_string());
            }
            let secret_path = config_paths::ipc_secret_path();
            match IpcClient::call(
                &daemon_sock,
                &secret_path,
                ServiceRequest::ExecutePowerAction {
                    action: action.as_str().to_string(),
                    force,
                },
                Duration::from_secs(5),
            ) {
                Ok(ServiceResponse::Ok) => Ok(()),
                Ok(ServiceResponse::Error { message }) => Err(message),
                Ok(other) => Err(format!("后台守护服务返回非预期响应：{other:?}")),
                Err(err) => Err(format!("连接系统后台守护服务失败：{err}")),
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (action, force);
            Err("当前平台暂不支持远程重启或关机".to_string())
        }
    }
}

/// 幂等注册 macOS 远程电源执行钩子至 `rc-client-core`。
pub fn register_macos_power_hooks() {
    let _ = rc_client_core::platform::register_power_hooks(Arc::new(MacosPowerHooks));
}
