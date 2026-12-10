//! Tauri IPC 结构化错误信封与会话/信令错误归类。

use rc_ui::auth_client::AuthClientError;
use rc_ui::session_bridge::SessionUpdate;
use rc_ui::ui_error::{self, codes, ErrorPlatform, IntoUiError, UiError};

use crate::state::AppState;

/// Tauri IPC 结构化错误信封（增量附加 4 级 [`UiError`]，同时保留顶层 `message` 兼容字符串回退）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UiCommandError {
    /// 面向兼容路径的人类可读主错误文案。
    pub message: String,
    /// 基于 `rabbitcontrol-spec` 与 `ErrorPlatform::Macos` 生成的结构化 4 级 UI 错误对象。
    pub ui_error: Box<UiError>,
}

impl std::fmt::Display for UiCommandError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl UiCommandError {
    pub(crate) fn from_ui_error(ui_error: UiError) -> Self {
        let message = if !ui_error.message.trim().is_empty() {
            ui_error.message.clone()
        } else {
            ui_error.title.clone()
        };
        Self {
            message,
            ui_error: Box::new(ui_error),
        }
    }

    pub(crate) fn from_ui_error_with_message(
        message: impl Into<String>,
        ui_error: UiError,
    ) -> Self {
        Self {
            message: message.into(),
            ui_error: Box::new(ui_error),
        }
    }

    pub(crate) fn from_auth_error(err: &AuthClientError) -> Self {
        let ui_error = err.to_ui_error(ErrorPlatform::Macos);
        Self::from_ui_error(ui_error)
    }

    pub(crate) fn from_host_error(raw: impl Into<String>) -> Self {
        let raw = raw.into();
        let ui_error = ui_error::classify_host_error(&raw, ErrorPlatform::Macos);
        Self::from_ui_error_with_message(raw, ui_error)
    }

    pub(crate) fn from_validation_error(raw: impl Into<String>) -> Self {
        let raw = raw.into();
        let ui_error = ui_error::resolve_ui_error(
            codes::VALIDATION_INVALID_INPUT,
            ErrorPlatform::Macos,
            &[],
            None,
            Some(raw.clone()),
        );
        Self::from_ui_error_with_message(raw, ui_error)
    }

    pub(crate) fn from_auth_gate_error(raw: impl Into<String>) -> Self {
        let raw = raw.into();
        let code = if raw.contains("修改密码") {
            codes::AUTH_PASSWORD_CHANGE_REQUIRED
        } else if raw.contains("服务器") {
            codes::VALIDATION_INVALID_CONFIG
        } else {
            codes::AUTH_UNAUTHORIZED
        };
        let ui_error =
            ui_error::resolve_ui_error(code, ErrorPlatform::Macos, &[], None, Some(raw.clone()));
        Self::from_ui_error_with_message(raw, ui_error)
    }

    pub(crate) fn from_session_or_signal_error(raw: impl Into<String>) -> Self {
        let raw = raw.into();
        let ui_error = classify_macos_session_or_signal_error(&raw);
        Self::from_ui_error_with_message(raw, ui_error)
    }

    pub(crate) fn from_file_tool_error_with_policy(
        raw: impl Into<String>,
        allow_file_transfer: bool,
    ) -> Self {
        let raw = raw.into();
        let core_forbidden_msg = ui_error::tool_forbidden_ui_error(
            rc_session::TOOL_CHANNEL_FILE,
            ErrorPlatform::Macos,
            None,
        )
        .message;
        let conflict_suffix = raw
            .trim()
            .strip_prefix(rc_tools::FILE_CONFLICT_ERROR_PREFIX)
            .and_then(|rest| {
                if rest.is_empty() || rest.starts_with(':') || rest.starts_with('：') {
                    Some(rest.trim_start_matches([':', '：']).trim())
                } else {
                    None
                }
            });
        let is_tool_forbidden = !allow_file_transfer
            || (conflict_suffix.is_none()
                && (raw == core_forbidden_msg
                    || raw.contains(codes::TOOL_FORBIDDEN)
                    || raw.contains("TOOL_FORBIDDEN")
                    || raw.contains("已禁用工具")));
        let mut ui_error = if is_tool_forbidden {
            ui_error::tool_forbidden_ui_error(
                rc_session::TOOL_CHANNEL_FILE,
                ErrorPlatform::Macos,
                Some(raw.clone()),
            )
        } else {
            ui_error::resolve_ui_error(
                codes::TOOL_FILE_TRANSFER_FAILED,
                ErrorPlatform::Macos,
                &[],
                None,
                Some(raw.clone()),
            )
        };
        if !is_tool_forbidden {
            if let Some(suffix) = conflict_suffix {
                ui_error.message = if suffix.is_empty() {
                    "目标文件已存在".to_string()
                } else {
                    suffix.to_string()
                };
            }
        }
        Self::from_ui_error_with_message(raw, ui_error)
    }
}

pub(super) fn session_file_transfer_allowed(state: &AppState, sid: u64) -> bool {
    let Some(entry) = state.get_session_entry(sid) else {
        return true;
    };
    let slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
    slot.active
        .as_ref()
        .filter(|a| !a.disconnecting)
        .map(|a| a.meta.tool_permissions.allow_file_transfer)
        .unwrap_or(true)
}

pub(super) const CODE_SIGNAL_TARGET_IN_SESSION: &str = codes::SIGNAL_TARGET_IN_SESSION;

pub(super) const CODE_SESSION_PREEMPTED: &str = codes::SESSION_PREEMPTED;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TargetInSessionFailureAction {
    PromptTakeoverOnMain { destroy_session_window: bool },
    EmitSessionEnded,
}

pub(super) fn resolve_target_in_session_failure_action(
    is_target_in_session: bool,
    headless: bool,
    takeover: bool,
) -> TargetInSessionFailureAction {
    if is_target_in_session && !takeover {
        TargetInSessionFailureAction::PromptTakeoverOnMain {
            destroy_session_window: !headless,
        }
    } else {
        TargetInSessionFailureAction::EmitSessionEnded
    }
}

pub(super) fn classify_macos_session_or_signal_error(raw: &str) -> UiError {
    let session_err = ui_error::classify_session_reason(raw, ErrorPlatform::Macos);
    if session_err.code != codes::COMMON_UNKNOWN {
        session_err
    } else {
        ui_error::classify_signal_error(raw, ErrorPlatform::Macos)
    }
}

pub(super) fn session_ended_user_cancelled(reason: impl Into<String>) -> SessionUpdate {
    let reason = reason.into();
    let ui_error = ui_error::resolve_ui_error(
        codes::SESSION_CANCELLED,
        ErrorPlatform::Macos,
        &[],
        None,
        Some(reason.clone()),
    );
    SessionUpdate::Ended {
        reason,
        recoverable: false,
        ui_error: Some(ui_error),
    }
}

pub(super) fn session_ended_with_error(
    reason: impl Into<String>,
    recoverable: bool,
) -> SessionUpdate {
    let reason = reason.into();
    let ui_error = classify_macos_session_or_signal_error(&reason);
    SessionUpdate::Ended {
        reason,
        recoverable,
        ui_error: Some(ui_error),
    }
}

pub(super) fn session_ended_with_cmd_error(
    err: &UiCommandError,
    recoverable: bool,
) -> SessionUpdate {
    SessionUpdate::Ended {
        reason: err.message.clone(),
        recoverable,
        ui_error: Some((*err.ui_error).clone()),
    }
}
