//! 远程重启 / 关机与本地电源控制能力 Tauri IPC 命令。

use std::time::Duration;

use rc_ui::platform::{PowerActionCapability, PowerActionKind};
use rc_ui::server_config::ServerConnectionState;
use rc_ui::service_ipc::{ServiceRequest, ServiceResponse};
use rc_ui::signal_client::PowerActionAckResult;
use rc_ui::ui_error::{self, codes, ErrorPlatform};
use tauri::{AppHandle, Manager};

use crate::state::AppState;

use super::error::UiCommandError;
use super::service_lifecycle::call_agent_ipc;

/// 远程电源请求默认超时（18s：略大于服务端 15s AwaitingAck 超时，优先呈现服务端结构化错误）。
const DEFAULT_POWER_ACTION_TIMEOUT: Duration = Duration::from_secs(18);
/// 允许通过 IPC 传入的最大延迟秒数。
const MAX_POWER_DELAY_SECS: u16 = 300;

/// 本机是否具备执行远程重启 / 关机的系统服务能力快照（供设置页展示引导提示）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalPowerCapabilitySnapshot {
    /// 当前是否可直接响应远程重启 / 关机指令。
    pub supported: bool,
    /// 是否需要安装并运行 macOS 系统级后台服务。
    pub requires_service: bool,
    /// 可读说明（就绪时为空串）。
    pub detail: String,
}

pub(super) fn local_power_capability_snapshot() -> LocalPowerCapabilitySnapshot {
    match rc_ui::platform::power_action_capability() {
        PowerActionCapability::Supported => LocalPowerCapabilitySnapshot {
            supported: true,
            requires_service: false,
            detail: String::new(),
        },
        PowerActionCapability::RequiresService { detail } => LocalPowerCapabilitySnapshot {
            supported: false,
            requires_service: true,
            detail,
        },
        PowerActionCapability::Unsupported => LocalPowerCapabilitySnapshot {
            supported: false,
            requires_service: false,
            detail: "当前平台暂不支持远程重启或关机".to_string(),
        },
    }
}

pub(super) fn request_device_power_action_inner(
    state: &AppState,
    target_device_id: &str,
    action_raw: &str,
    delay_secs: u16,
    force: bool,
) -> Result<PowerActionAckResult, UiCommandError> {
    state
        .require_unlocked()
        .map_err(UiCommandError::from_auth_gate_error)?;
    state
        .require_authenticated()
        .map_err(UiCommandError::from_auth_gate_error)?;

    let action = PowerActionKind::parse(action_raw).ok_or_else(|| {
        UiCommandError::from_validation_error("不支持的远程电源指令（仅允许 reboot 或 shutdown）")
    })?;
    if delay_secs > MAX_POWER_DELAY_SECS {
        return Err(UiCommandError::from_validation_error(format!(
            "延迟秒数不能超过 {MAX_POWER_DELAY_SECS} 秒"
        )));
    }
    let normalized =
        rc_ui::server_config::parse_device_id_input(target_device_id).ok_or_else(|| {
            UiCommandError::from_validation_error("目标设备码格式无效，请输入 9 位数字设备码")
        })?;

    if state.is_service_proxy() {
        let resp = call_agent_ipc(
            ServiceRequest::RequestPowerAction {
                target_device_id: normalized,
                action: action.as_str().to_string(),
                delay_secs,
                force,
                timeout_ms: DEFAULT_POWER_ACTION_TIMEOUT.as_millis() as u64,
            },
            DEFAULT_POWER_ACTION_TIMEOUT + Duration::from_secs(2),
        )
        .map_err(|err| {
            UiCommandError::from_ui_error(ui_error::resolve_ui_error(
                codes::SERVICE_IPC_UNAVAILABLE,
                ErrorPlatform::Macos,
                &[],
                None,
                Some(err),
            ))
        })?;
        return match resp {
            ServiceResponse::PowerActionAck(ack) => Ok(*ack),
            ServiceResponse::PowerActionError(err) => Err(UiCommandError::from_ui_error(*err)),
            ServiceResponse::Error { message } => Err(UiCommandError::from_ui_error(
                ui_error::classify_signal_error(&message, ErrorPlatform::Macos),
            )),
            other => Err(UiCommandError::from_ui_error(ui_error::resolve_ui_error(
                codes::SERVICE_IPC_UNAVAILABLE,
                ErrorPlatform::Macos,
                &[],
                None,
                Some(format!("后台服务返回非预期电源响应：{other:?}")),
            ))),
        };
    }

    let sig_opt = {
        let rt = state.server.lock().unwrap_or_else(|e| e.into_inner());
        rt.signal_client.as_ref().cloned()
    };
    let Some(sig) = sig_opt else {
        return Err(UiCommandError::from_ui_error(ui_error::resolve_ui_error(
            codes::NETWORK_UNREACHABLE,
            ErrorPlatform::Macos,
            &[],
            None,
            Some("请先在「设置 → 网络」配置并连接服务器".to_string()),
        )));
    };
    if sig.status().state != ServerConnectionState::Connected {
        return Err(UiCommandError::from_ui_error(ui_error::resolve_ui_error(
            codes::NETWORK_UNREACHABLE,
            ErrorPlatform::Macos,
            &[],
            None,
            Some("信令服务器尚未连接，暂无法发送远程电源指令".to_string()),
        )));
    }
    sig.request_power_action(
        &normalized,
        action,
        delay_secs,
        force,
        DEFAULT_POWER_ACTION_TIMEOUT,
    )
    .map_err(UiCommandError::from_ui_error)
}

pub(super) fn cancel_device_power_action_inner(
    state: &AppState,
    target_device_id: &str,
    request_id: &str,
) -> Result<(), UiCommandError> {
    state
        .require_unlocked()
        .map_err(UiCommandError::from_auth_gate_error)?;
    state
        .require_authenticated()
        .map_err(UiCommandError::from_auth_gate_error)?;

    let normalized =
        rc_ui::server_config::parse_device_id_input(target_device_id).ok_or_else(|| {
            UiCommandError::from_validation_error("目标设备码格式无效，请输入 9 位数字设备码")
        })?;
    let req_id = request_id.trim();
    if req_id.is_empty()
        || req_id.len() > 64
        || !req_id.is_ascii()
        || req_id.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(UiCommandError::from_validation_error("请求 ID 格式无效"));
    }

    if state.is_service_proxy() {
        let resp = call_agent_ipc(
            ServiceRequest::CancelPowerAction {
                target_device_id: normalized,
                request_id: req_id.to_string(),
            },
            Duration::from_secs(3),
        )
        .map_err(|err| {
            UiCommandError::from_ui_error(ui_error::resolve_ui_error(
                codes::SERVICE_IPC_UNAVAILABLE,
                ErrorPlatform::Macos,
                &[],
                None,
                Some(err),
            ))
        })?;
        return match resp {
            ServiceResponse::Ok => Ok(()),
            ServiceResponse::Error { message } => Err(UiCommandError::from_ui_error(
                ui_error::classify_signal_error(&message, ErrorPlatform::Macos),
            )),
            other => Err(UiCommandError::from_ui_error(ui_error::resolve_ui_error(
                codes::SERVICE_IPC_UNAVAILABLE,
                ErrorPlatform::Macos,
                &[],
                None,
                Some(format!("后台服务返回非预期取消响应：{other:?}")),
            ))),
        };
    }

    let sig_opt = {
        let rt = state.server.lock().unwrap_or_else(|e| e.into_inner());
        rt.signal_client.as_ref().cloned()
    };
    let Some(sig) = sig_opt else {
        return Err(UiCommandError::from_ui_error(ui_error::resolve_ui_error(
            codes::NETWORK_UNREACHABLE,
            ErrorPlatform::Macos,
            &[],
            None,
            Some("请先在「设置 → 网络」配置并连接服务器".to_string()),
        )));
    };
    sig.cancel_power_action(&normalized, req_id).map_err(|err| {
        UiCommandError::from_ui_error(ui_error::classify_signal_error(&err, ErrorPlatform::Macos))
    })
}

/// IPC 命令：向同账号目标在线设备发起远程重启 / 关机指令。
#[tauri::command]
pub async fn request_device_power_action(
    target_device_id: String,
    action: String,
    delay_secs: Option<u16>,
    force: Option<bool>,
    app: AppHandle,
) -> Result<PowerActionAckResult, UiCommandError> {
    let app_bg = app.clone();
    let delay = delay_secs.unwrap_or(0);
    let force_flag = force.unwrap_or(false);
    tauri::async_runtime::spawn_blocking(move || {
        let st = app_bg.state::<AppState>();
        request_device_power_action_inner(&st, &target_device_id, &action, delay, force_flag)
    })
    .await
    .map_err(|e| {
        UiCommandError::from_ui_error(ui_error::resolve_ui_error(
            codes::COMMON_UNKNOWN,
            ErrorPlatform::Macos,
            &[],
            None,
            Some(format!("远程电源指令任务异常：{e}")),
        ))
    })?
}

/// IPC 命令：取消在途远程重启 / 关机倒计时。
#[tauri::command]
pub async fn cancel_device_power_action(
    target_device_id: String,
    request_id: String,
    app: AppHandle,
) -> Result<(), UiCommandError> {
    let app_bg = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let st = app_bg.state::<AppState>();
        cancel_device_power_action_inner(&st, &target_device_id, &request_id)
    })
    .await
    .map_err(|e| {
        UiCommandError::from_ui_error(ui_error::resolve_ui_error(
            codes::COMMON_UNKNOWN,
            ErrorPlatform::Macos,
            &[],
            None,
            Some(format!("取消远程电源指令任务异常：{e}")),
        ))
    })?
}

/// IPC 命令：查询本机是否具备响应远程重启 / 关机的系统级后台服务能力。
#[tauri::command]
pub async fn get_local_power_capability() -> Result<LocalPowerCapabilitySnapshot, String> {
    tauri::async_runtime::spawn_blocking(local_power_capability_snapshot)
        .await
        .map_err(|e| format!("检测本机远程电源能力异常：{e}"))
}
