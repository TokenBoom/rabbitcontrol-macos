//! 多会话分级定向事件路由器（P0-3 / P2-6 闭环）。
//!
//! 职责边界：
//! - 统一在每条 `session://update` 序列化载荷顶层注入 `"sessionId": sid`；
//! - 按事件消费方精准 `emit_to` 到目标窗口，彻底消除全局 `app.emit` 导致的多窗串台，
//!   同时确保 W2 文件传输、W3 远程终端锁屏验证、W4 端口映射延迟与主窗无头远程升级均不断链；
//! - 统一推送主窗多会话总览 `"session://active-list"`（并向后兼容 `"session://active-state"`）。

use rc_tools::{FileEvent, PortMapRuleSnapshot, TerminalEvent};
use rc_ui::session_bridge::SessionUpdate;
use tauri::{AppHandle, Emitter, Manager};

use crate::state::{ActiveSessionInfo, AppState};
use crate::window::labels::{open_session_windows, WindowLabel};

use super::proxy_sync::{
    local_client_supports_hardware_av1_decode, serialize_session_update_for_ui,
};

/// 注入 `"sessionId": sid` 到任意序列化为 JSON Object 的事件载荷中。
pub(crate) fn inject_session_id_json(mut value: serde_json::Value, sid: u64) -> serde_json::Value {
    if let Some(obj) = value.as_object_mut() {
        obj.insert("sessionId".to_string(), serde_json::json!(sid));
    }
    value
}

/// 向指定会话的 S1 桌面窗下发本机 OS CapsLock 基线（供前端精准区分中文输入法短按与真实关闭）。
#[cfg(target_os = "macos")]
pub(crate) fn emit_caps_lock_baseline(app: &AppHandle, sid: u64, caps_lock: bool) {
    let session_label = WindowLabel::Session(sid).to_label_string();
    if app.get_webview_window(&session_label).is_some() {
        let _ = app.emit_to(
            &session_label,
            "session://caps-lock-baseline",
            serde_json::json!({
                "sessionId": sid,
                "capsLock": caps_lock,
            }),
        );
    }
}

/// 序列化 [`SessionUpdate`] 为面向前端的 JSON（含 `DisplayConfig` AV1 硬件能力注入与顶层 `"sessionId"`）。
pub(crate) fn serialize_scoped_session_update(
    upd: &SessionUpdate,
    sid: u64,
    av1_hw_supported: Option<bool>,
) -> serde_json::Value {
    let base = match upd {
        SessionUpdate::DisplayConfig { .. } => {
            let av1 = av1_hw_supported.unwrap_or_else(local_client_supports_hardware_av1_decode);
            serialize_session_update_for_ui(upd, av1).unwrap_or_else(|| {
                serde_json::to_value(upd).unwrap_or_else(|_| serde_json::json!({}))
            })
        }
        _ => serde_json::to_value(upd).unwrap_or_else(|_| serde_json::json!({})),
    };
    inject_session_id_json(base, sid)
}

/// 分级定向路由单条 `SessionUpdate`（P0-3）：
/// - S1 桌面专属高频/视觉事件 → 仅 `session-{sid}`；
/// - `Hud` → `session-{sid}` + 若 `portmap-{sid}` 存在则同步送达；
/// - W3 终端锁屏验证事件（`TerminalLockState` / `TerminalUnlockResult`）→ `terminal-{sid}`；
/// - 通用生命周期 / 权限 / 远端版本更新事件 → `sid` 下所有已开子窗（S1/W2/W3/W4）+ `"main"`。
pub(crate) fn emit_session_update(
    app: &AppHandle,
    sid: u64,
    upd: &SessionUpdate,
    av1_hw_supported: Option<bool>,
) {
    let session_label = WindowLabel::Session(sid).to_label_string();
    let terminal_label = WindowLabel::Terminal(sid).to_label_string();
    let transfer_label = WindowLabel::Transfer(sid).to_label_string();
    let portmap_label = WindowLabel::PortMap(sid).to_label_string();

    // 惰性序列化：先检查至少存在一个目标窗口后再构造 JSON（避免无头/单应用模式下无效序列化高频 CursorShapeState / Hud）。
    let mut payload_cache: Option<serde_json::Value> = None;
    let mut send_to = |target: &str| {
        if app.get_webview_window(target).is_some() {
            let payload: &serde_json::Value = payload_cache
                .get_or_insert_with(|| serialize_scoped_session_update(upd, sid, av1_hw_supported));
            let _ = app.emit_to(target, "session://update", payload);
        }
    };

    match upd {
        SessionUpdate::TerminalLockState { .. } | SessionUpdate::TerminalUnlockResult { .. } => {
            send_to(&terminal_label);
        }
        SessionUpdate::Hud(_) => {
            send_to(&session_label);
            send_to(&portmap_label);
        }
        SessionUpdate::DisplayConfig { .. }
        | SessionUpdate::NetworkDiagnostics(_)
        | SessionUpdate::PrivacyState { .. }
        | SessionUpdate::HostMuteState { .. }
        | SessionUpdate::MouseModeState { .. }
        | SessionUpdate::DisplaysState { .. }
        | SessionUpdate::CursorShapeState { .. }
        | SessionUpdate::HostScreenState { .. }
        | SessionUpdate::DesktopUnlockResult { .. }
        | SessionUpdate::VirtualDisplayError { .. }
        | SessionUpdate::CodecChoiceState(_) => {
            send_to(&session_label);
        }
        _ => {
            for target in [
                session_label.as_str(),
                terminal_label.as_str(),
                transfer_label.as_str(),
                portmap_label.as_str(),
                "main",
            ] {
                send_to(target);
            }
        }
    }
}

/// 向指定窗口直接定向发射单条带 `"sessionId"` 的 `session://update`（供 `session_snapshot` 补发使用）。
pub(crate) fn emit_session_update_to_window(
    app: &AppHandle,
    window_label: &str,
    sid: u64,
    upd: &SessionUpdate,
    av1_hw_supported: Option<bool>,
) {
    let payload = serialize_scoped_session_update(upd, sid, av1_hw_supported);
    let _ = app.emit_to(window_label, "session://update", &payload);
}

/// 定向向 `transfer-{sid}` 发射带 `"sessionId"` 的 `file://event`。
pub(crate) fn emit_file_event(app: &AppHandle, sid: u64, ev: &FileEvent) {
    let label = WindowLabel::Transfer(sid).to_label_string();
    if app.get_webview_window(&label).is_some() {
        let payload = inject_session_id_json(
            serde_json::to_value(ev).unwrap_or_else(|_| serde_json::json!({})),
            sid,
        );
        let _ = app.emit_to(&label, "file://event", &payload);
    }
}

/// 定向向 `terminal-{sid}` 发射带 `"sessionId"` 的 `terminal://event`。
pub(crate) fn emit_terminal_event(app: &AppHandle, sid: u64, ev: &TerminalEvent) {
    let label = WindowLabel::Terminal(sid).to_label_string();
    if app.get_webview_window(&label).is_some() {
        let payload = inject_session_id_json(
            serde_json::to_value(ev).unwrap_or_else(|_| serde_json::json!({})),
            sid,
        );
        let _ = app.emit_to(&label, "terminal://event", &payload);
    }
}

/// 定向向 `portmap-{sid}` 发射 `portmap://update`（保持数组载荷供既有前端零改解析，且定向绝不串台）。
pub(crate) fn emit_portmap_update(app: &AppHandle, sid: u64, rules: &[PortMapRuleSnapshot]) {
    let label = WindowLabel::PortMap(sid).to_label_string();
    if app.get_webview_window(&label).is_some() {
        let _ = app.emit_to(&label, "portmap://update", rules);
    }
}

fn build_portmap_conflict_payload(
    sid: u64,
    device_name: &str,
    local_port: u16,
    rule_name: &str,
    reason: &str,
) -> serde_json::Value {
    serde_json::json!({
        "sessionId": sid,
        "deviceName": device_name,
        "localPort": local_port,
        "name": rule_name,
        "reason": reason,
    })
}

/// 仅向已打开的 `portmap-{sid}` 定向发射本地端口冲突提示（绝不回退主窗，供冷启补发与就绪直发复用）。
pub(crate) fn emit_portmap_conflict_to_portmap_window(
    app: &AppHandle,
    sid: u64,
    device_name: &str,
    local_port: u16,
    rule_name: &str,
    reason: &str,
) -> bool {
    let label = WindowLabel::PortMap(sid).to_label_string();
    if app.get_webview_window(&label).is_some() {
        let payload =
            build_portmap_conflict_payload(sid, device_name, local_port, rule_name, reason);
        let _ = app.emit_to(&label, "portmap://conflict", &payload);
        return true;
    }
    false
}

/// 当 `portmap-{sid}` 尚未打开时，向主窗 `"main"` 发射本地端口冲突提示。
pub(crate) fn emit_portmap_conflict_to_main(
    app: &AppHandle,
    sid: u64,
    device_name: &str,
    local_port: u16,
    rule_name: &str,
    reason: &str,
) {
    if app.get_webview_window("main").is_some() {
        let payload =
            build_portmap_conflict_payload(sid, device_name, local_port, rule_name, reason);
        let _ = app.emit_to("main", "portmap://conflict", &payload);
    }
}

/// 向主窗及所有 `sid` 相关窗口推送最新多会话总览（`session://active-list`）及单路兼容快照（`session://active-state`）。
pub(crate) fn emit_active_sessions_snapshot(
    app: &AppHandle,
    state: &AppState,
    changed_sid: Option<u64>,
) {
    let list: Vec<ActiveSessionInfo> = state.active_sessions_list();
    if app.get_webview_window("main").is_some() {
        let _ = app.emit_to("main", "session://active-list", &list);
    }
    if let Some(sid) = changed_sid {
        let info = list
            .iter()
            .find(|i| i.session_id == sid)
            .cloned()
            .unwrap_or_else(|| ActiveSessionInfo::inactive_for_sid(sid));
        for wl in [
            WindowLabel::Session(sid),
            WindowLabel::Terminal(sid),
            WindowLabel::Transfer(sid),
            WindowLabel::PortMap(sid),
        ] {
            let label = wl.to_label_string();
            if app.get_webview_window(&label).is_some() {
                let _ = app.emit_to(&label, "session://active-state", &info);
            }
        }
    }
}

/// 向所有当前打开的 `session-*` 窗口同步 `lock_on_exit` 偏好变更（P0-3）。
pub(crate) fn emit_lock_on_exit_pref_to_sessions(app: &AppHandle, enabled: bool) {
    for (sid, win) in open_session_windows(app) {
        let _ = app.emit_to(
            win.label(),
            "session://lock-on-exit-pref",
            serde_json::json!({ "sessionId": sid, "lockOnExit": enabled }),
        );
    }
}

/// 向所有当前打开的 `session-*` 窗口（及 W1 设置窗口）同步用户显式切换的 `still_refinement_enabled` 偏好变更。
pub(crate) fn emit_still_refinement_pref_to_sessions(app: &AppHandle, enabled: bool) {
    for (_, win) in open_session_windows(app) {
        let _ = app.emit_to(win.label(), "session://still-refinement-pref", enabled);
    }
    emit_still_refinement_pref_to_settings(app, enabled);
}

/// 仅向 W1 设置窗口同步因码率阈值联动而变化的 `still_refinement_enabled` 默认值，
/// 避免广播覆盖其他并发会话或 `"auto"` 高分高刷会话各自的运行期状态。
pub(crate) fn emit_still_refinement_pref_to_settings(app: &AppHandle, enabled: bool) {
    if app.get_webview_window("settings").is_some() {
        let _ = app.emit_to("settings", "session://still-refinement-pref", enabled);
    }
}
