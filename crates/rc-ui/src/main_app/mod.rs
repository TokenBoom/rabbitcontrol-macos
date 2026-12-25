pub(crate) mod emit_router;
pub(crate) mod layer_attach;
mod menu;
mod poller;
pub(crate) mod power_standalone;
mod proxy_sync;
pub(crate) mod session_poller;
mod startup_guard;
mod window_lifecycle;

pub(crate) use emit_router::emit_active_sessions_snapshot;
pub(crate) use layer_attach::{
    attach_layer_on_main_thread, drop_layer_lease_off_main_thread, MainThreadLeaseGuard,
};
pub(crate) use menu::build_app_menu;
pub(crate) use poller::start_background_poller;
#[cfg(test)]
pub(crate) use poller::{
    is_cacheable_session_snapshot, sync_host_screen_state_cache, sync_network_diagnostics_cache,
};
pub(crate) use proxy_sync::local_client_supports_hardware_av1_decode;
#[cfg(test)]
pub(crate) use proxy_sync::serialize_session_update_for_ui;
#[cfg(test)]
pub(crate) use proxy_sync::{
    inject_client_supports_av1_if_missing, map_control_state_event,
    reconcile_standalone_controllers_on_tick, resolve_ended_terminal_outcome, ProxyQuitWatchdog,
    CODE_SESSION_PREEMPTED, CODE_SIGNAL_TARGET_IN_SESSION,
};
pub(crate) use startup_guard::handle_existing_gui_instance;
#[cfg(test)]
pub(crate) use startup_guard::{
    decide_gui_ping_needs_upgrade, decide_gui_upgrade_takeover_action, GuiStartupProbeDecision,
};
#[cfg(test)]
pub(crate) use window_lifecycle::{
    decide_child_window_destroyed_action, ChildWindowDestroyedAction, ChildWindowDestroyedContext,
};
pub(crate) use window_lifecycle::{
    decide_main_window_close_action, finalize_after_child_window_destroyed,
    should_prevent_exit_for_active_proxies, MainWindowCloseAction, MainWindowCloseContext,
};
#[cfg(any(target_os = "macos", test))]
pub(crate) use window_lifecycle::{decide_reopen_action, ReopenAction, ReopenContext};
