//! `commands` 模块单元测试（按领域拆分，保持原 64 个测试用例不变）。

use std::net::SocketAddr;
use std::path::Path;

use rc_ui::app_prefs;

use crate::commands::devices_security::{SecurityPrefsSnapshot, UiSecurityPrefsPatch};
use crate::commands::host::{persist_prefs_mutation, start_host_service_with_policy};
use crate::state::{AppState, HostStatusSnapshot};

pub(super) fn save_security_prefs_to_path(
    state: &AppState,
    patch: impl Into<UiSecurityPrefsPatch>,
    path: &Path,
) -> Result<SecurityPrefsSnapshot, String> {
    let patch: UiSecurityPrefsPatch = patch.into();
    let _io = state
        .prefs_io_lock
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let next = {
        let mut prefs = state.prefs.lock().unwrap_or_else(|e| e.into_inner());
        patch.apply_to(&mut prefs)?;
        prefs.clone()
    };
    app_prefs::save_to_path(path, &next)?;
    Ok(SecurityPrefsSnapshot {
        default_encrypt_connection: next.default_encrypt_connection,
        allow_remote_assist: next.allow_remote_assist,
        allow_assist_file_transfer: next.allow_assist_file_transfer,
        show_lan_devices: next.show_lan_devices,
        cert_status: state.cert_status(),
    })
}

pub(super) fn start_host_service_on(
    state: &AppState,
    listen_addr: SocketAddr,
    prefer_hardware: bool,
) -> Result<HostStatusSnapshot, String> {
    start_host_service_with_policy(state, listen_addr, prefer_hardware, true)
}

pub(super) fn persist_allow_remote_assist_to_path(
    state: &AppState,
    enabled: bool,
    path: &Path,
) -> Result<(), String> {
    persist_prefs_mutation(state, path, |prefs| {
        prefs.allow_remote_assist = enabled;
    })
}

mod auth_devices_tests;
mod host_server_tests;
mod prefs_general_tests;
mod service_network_tests;
mod session_tests;
mod tools_tests;
mod updater_tests;
