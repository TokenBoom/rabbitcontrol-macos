//! Tauri IPC 命令集合（按领域拆分，T21 API 契约 §6）。
//!
//! 全模块 `#![deny(unsafe_code)]`（由 crate 根强制）：
//! - 所有纯逻辑校验委托 [`rc_ui::model`]；
//! - 所有输入映射委托 [`rc_ui::input_bridge`]；
//! - Retina 物理像素换算在 Rust 侧统一完成（T21 坑 3）；
//! - AppKit / CoreAnimation 层操作统一经 `app.run_on_main_thread` 派发到主线程（T21 坑 2）。
//!
//! 注意：Tauri v2 的 `#[tauri::command]` 会在定义命令的子模块内生成隐藏的 `__cmd__<name>` 宏，
//! 因此 `main.rs` 中的 `tauri::generate_handler![...]` 直接按 `commands::<domain>::<cmd>` 引用，
//! 本文件仅重导出供 `main.rs` / `window.rs` 调用的非命令 `pub(crate)` 辅助入口。

pub(crate) mod auth;
pub(crate) mod auto_unlock;
pub(crate) mod devices_security;
pub(crate) mod error;
pub(crate) mod host;
pub(crate) mod network_reconnect;
pub(crate) mod power_action;
pub(crate) mod prefs_general;
pub(crate) mod server_prefs;
pub(crate) mod service_lifecycle;
pub(crate) mod session;
pub(crate) mod session_controls;
pub(crate) mod session_dispatch;
pub(crate) mod session_modes;
pub(crate) mod session_routing;
pub(crate) mod session_teardown;
pub(crate) mod session_types;
pub(crate) mod tools_file;
pub(crate) mod tools_portmap;
pub(crate) mod tools_terminal;
pub(crate) mod updater;

pub(crate) use auth::{
    force_logout_from_kick, post_auth_ready, restore_proxy_session_from_daemon,
    start_auth_maintainer,
};
pub(crate) use host::{
    auto_start_host_if_permitted, shutdown_host_and_lan, sync_lan_advertising_locked,
    sync_standalone_status_bar,
};
pub(crate) use network_reconnect::{spawn_auto_reconnect_task, AUTO_RECONNECT_MAX_ATTEMPTS};
pub(crate) use service_lifecycle::{
    call_agent_ipc, has_any_auxiliary_window, has_other_auxiliary_windows,
    install_standalone_status_bar, mark_tray_perm_check_pending, notify_background_services_reload,
    quit_frontend_for_background_quit_all, rebind_gui_ipc,
    register_cross_process_udp_port_hold_hook, show_and_focus_main_window, stop_gui_ipc,
    trigger_background_service_wake_if_needed,
};
pub(crate) use session::{
    cancel_entry_auto_reconnect, detach_terminals_for_session, disconnect_all_sessions_blocking,
    disconnect_session_if_unchanged, disconnect_session_with_lock,
    preallocate_metal_layer_for_session, resolve_still_refinement_for_desktop_upgrade,
    still_refinement_pref_snapshot, teardown_session,
};
pub(crate) use session_controls::{
    clear_shortcut_tap_focus_if_sid, notify_session_window_focus,
    reconcile_session_window_clipboard_focus, sync_shortcut_tap_runtime,
};
pub(crate) use session_routing::{
    apply_local_device_status_policy, build_relay_reject_mtls, refresh_host_security_runtime,
};
pub(crate) use tools_portmap::restore_saved_portmaps_for_session;
pub(crate) use updater::resolve_app_version_info;

#[cfg(test)]
mod tests;
