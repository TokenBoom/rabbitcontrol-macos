use std::sync::Arc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rc_ui::app_prefs;
use rc_ui::display_ctrl;
use rc_ui::host_bridge::HostUpdate;
use rc_ui::server_config;
use rc_ui::session_bridge::SessionUpdate;
use tauri::{AppHandle, Emitter, Manager};

use super::proxy_sync::{
    map_control_state_event, reconcile_standalone_controllers_on_tick, start_status_sync_worker,
};
use super::session_poller::{dispatch_polled_session_batch, poll_single_session_entry};
use crate::commands;
use crate::state::{self, AppGateState, AppState};

/// 后台状态更新轮询粒度（低开销且保证 `Connecting`/`Negotiated`/`Ended` 与审批弹窗实时送达；
/// HUD 本身在会话线程内已做 1s 节流）。
const POLLER_INTERVAL: Duration = Duration::from_millis(20);

/// 判断单条 [`SessionUpdate`] 是否可作为 `last_session_update` 顶层生命周期快照。
pub(crate) fn is_cacheable_session_snapshot(upd: &SessionUpdate) -> bool {
    if crate::window_mode::is_window_mode_update(upd) {
        return false;
    }
    !matches!(
        upd,
        SessionUpdate::DisplayConfig { .. }
            | SessionUpdate::NetworkDiagnostics(_)
            | SessionUpdate::PrivacyState { .. }
            | SessionUpdate::HostMuteState { .. }
            | SessionUpdate::MouseModeState { .. }
            | SessionUpdate::DisplaysState { .. }
            | SessionUpdate::CursorShapeState { .. }
            | SessionUpdate::VirtualDisplayError { .. }
            | SessionUpdate::HostVersion(_)
            | SessionUpdate::RemoteUpdateStatus(_)
            | SessionUpdate::HostScreenState { .. }
            | SessionUpdate::MediaState { .. }
            | SessionUpdate::ToolPermissionsUpdated(_)
            | SessionUpdate::ToolPermissionDenied { .. }
            | SessionUpdate::TerminalLockState { .. }
            | SessionUpdate::TerminalUnlockResult { .. }
            | SessionUpdate::DesktopUnlockResult { .. }
            | SessionUpdate::VerifySystemPasswordResult { .. }
            | SessionUpdate::CodecChoiceState(_)
            | SessionUpdate::Disconnected { .. }
    )
}

/// 同步维护当前会话缓存的网络诊断快照：收到 `NetworkDiagnostics` 时更新缓存，
/// 收到 `Reconnecting` 时清空过期诊断，供晚挂载 S1 窗口重放。
pub(crate) fn sync_network_diagnostics_cache<H>(
    active: &mut state::ActiveSession<H>,
    upd: &SessionUpdate,
) {
    match upd {
        SessionUpdate::NetworkDiagnostics(_) => {
            active.last_network_diagnostics = Some(upd.clone());
        }
        SessionUpdate::Reconnecting { .. } => {
            active.last_network_diagnostics = None;
        }
        _ => {}
    }
}

/// 同步维护当前会话缓存的被控端屏幕状态：收到 `HostScreenState` 时更新缓存，
/// 收到 `Reconnecting` 时清空断连前的旧状态，避免重连恢复正常后向晚挂载 S1 窗口重放过期无屏/锁屏遮罩。
pub(crate) fn sync_host_screen_state_cache<H>(
    active: &mut state::ActiveSession<H>,
    upd: &SessionUpdate,
) {
    match upd {
        SessionUpdate::HostScreenState {
            locked,
            capture_suspended,
            login_window,
            username,
            supports_desktop_unlock,
            no_display_output,
            no_display_hint,
        } => {
            active.host_screen_state = Some(state::CachedHostScreenState {
                locked: *locked,
                capture_suspended: *capture_suspended,
                login_window: *login_window,
                username: username.clone(),
                supports_desktop_unlock: *supports_desktop_unlock,
                no_display_output: *no_display_output,
                no_display_hint: no_display_hint.clone(),
            });
        }
        SessionUpdate::Reconnecting { .. } => {
            active.host_screen_state = None;
        }
        _ => {}
    }
}

/// 启动后台状态轮询线程：
/// 1) 并发遍历全部 `SessionEntry` 排空更新队列 → 锁外定向 `emit_to` 路由与主线程 `CAMetalLayer` 挂载/同步；
/// 2) 排空 `HostHandle` 更新队列 → 折算 `HostRuntime` 状态 → emit `"host://update"`；
/// 3) 排空信令状态与入站中继分发（代理状态与系统托盘同步由独立的 `rc-ui-status-sync` 承担）。
pub(crate) fn start_background_poller(app: AppHandle) {
    start_status_sync_worker(app.clone());
    let _ = thread::Builder::new()
        .name("rc-ui-poller".to_string())
        .spawn(move || {
            let mut standalone_power = super::power_standalone::StandalonePowerRuntime::new();
            loop {
                thread::sleep(POLLER_INTERVAL);

                // ── 1) 多路并发控制端会话更新 + 外围工具事件 + Metal 挂载/摘除 ──
                let mut negotiated_records: Vec<(String, String)> = Vec::new();
                let mut wallpaper_updates: Vec<(String, String, String)> = Vec::new();
                {
                    let st = app.state::<AppState>();
                    let entries = st.all_session_entries();
                    let mut batches = Vec::with_capacity(entries.len());
                    for entry in &entries {
                        if let Some(batch) = poll_single_session_entry(&app, &st, entry) {
                            batches.push(batch);
                        }
                    }
                    for batch in batches {
                        dispatch_polled_session_batch(
                            &app,
                            &st,
                            batch,
                            &mut negotiated_records,
                            &mut wallpaper_updates,
                        );
                    }
                }

                if !negotiated_records.is_empty() || !wallpaper_updates.is_empty() {
                    let app_wp = app.clone();
                    let _ = thread::Builder::new()
                        .name("rc-snapshot-persist".to_string())
                        .spawn(move || {
                            let st = app_wp.state::<AppState>();
                            let wallpapers_dir = app_prefs::default_wallpapers_dir();
                            let prefs_path = app_prefs::default_prefs_path();
                            let _io = st.prefs_io_lock.lock().unwrap_or_else(|e| e.into_inner());
                            let Ok(_file_lock) = rc_ui::file_lock::acquire_file_lock_or_err(
                                &prefs_path,
                                Duration::from_secs(2),
                            ) else {
                                eprintln!(
                                    "[rc-ui] 保存设备快照获取 prefs.json 文件锁超时，跳过本次写盘以避免覆盖并发变更"
                                );
                                return;
                            };
                            let now_ts = SystemTime::now()
                                .duration_since(UNIX_EPOCH)
                                .unwrap_or_default()
                                .as_secs();

                            let mut saved_wallpapers: Vec<(String, String, String)> = Vec::new();
                            for (key, name, data_url) in wallpaper_updates {
                                let b64 = data_url
                                    .split_once("base64,")
                                    .map(|(_, rest)| rest)
                                    .unwrap_or(data_url.as_str());
                                if let Some(bytes) = display_ctrl::base64_decode(b64) {
                                    if let Ok(filename) = app_prefs::save_device_wallpaper(
                                        &wallpapers_dir,
                                        &key,
                                        &bytes,
                                    ) {
                                        saved_wallpapers.push((key, name, filename));
                                    }
                                }
                            }

                            let mut next_prefs = if st.is_service_proxy() && prefs_path.exists() {
                                app_prefs::load_from_path(&prefs_path)
                            } else {
                                st.prefs.lock().unwrap_or_else(|e| e.into_inner()).clone()
                            };
                            for (key, name) in negotiated_records {
                                let rec = next_prefs.device_snapshots.entry(key).or_default();
                                if !name.is_empty() {
                                    rec.name = name;
                                }
                                rec.last_connected_ts = now_ts;
                            }
                            for (key, name, filename) in saved_wallpapers {
                                let rec = next_prefs.device_snapshots.entry(key).or_default();
                                if !name.is_empty() {
                                    rec.name = name;
                                }
                                rec.last_connected_ts = rec.last_connected_ts.max(now_ts);
                                rec.wallpaper_file = Some(filename);
                            }
                            let _ = app_prefs::save_to_path(&prefs_path, &next_prefs);
                            *st.prefs.lock().unwrap_or_else(|e| e.into_inner()) =
                                next_prefs.clone();
                            drop(_file_lock);
                            drop(_io);
                            let views = next_prefs.snapshot_views(&wallpapers_dir);
                            commands::notify_background_services_reload(&st, false);
                            let _ = app_wp.emit("device://snapshots", &views);
                        });
                }

                // ── 2) 本机被控端状态更新 ──
                let mut host_updates: Vec<HostUpdate> = Vec::new();
                let mut stopped_host_handle = None;
                let prev_controllers_empty;
                let mut latest_controllers_update: Option<
                    Vec<rc_client_core::host_bridge::ActiveControllerSession>,
                > = None;

                {
                    let st = app.state::<AppState>();
                    let mut host = st.host.lock().unwrap_or_else(|e| e.into_inner());
                    prev_controllers_empty = host.active_controllers.is_empty();
                    let mut host_stopped = false;
                    let mut host_listening_updated = false;
                    while let Some(upd) = host.handle.as_ref().and_then(|h| h.try_recv_update()) {
                        if matches!(upd, HostUpdate::Listening { .. }) {
                            host_listening_updated = true;
                        }
                        if !host.allow_remote_assist {
                            if let HostUpdate::ApprovalRequested(ref prompt) = upd {
                                if let Some(ref handle) = host.handle {
                                    let _ = handle.respond_approval(prompt.generation, false);
                                }
                                continue;
                            }
                        }
                        if let HostUpdate::ActiveControllersChanged { ref controllers } = upd {
                            latest_controllers_update = Some(controllers.clone());
                        }
                        if host.apply_update(&upd) {
                            host_stopped = true;
                        }
                        host_updates.push(upd);
                    }
                    if host_stopped {
                        latest_controllers_update = reconcile_standalone_controllers_on_tick(
                            prev_controllers_empty,
                            host_stopped,
                            latest_controllers_update,
                        );
                        stopped_host_handle = host.handle.take();
                        commands::sync_lan_advertising_locked(&st, &host);
                    } else if host_listening_updated {
                        commands::sync_lan_advertising_locked(&st, &host);
                    }
                }

                drop(stopped_host_handle);

                let host_changed = !host_updates.is_empty();
                for upd in host_updates {
                    let _ = app.emit("host://update", &upd);
                }
                if let Some(controllers) = latest_controllers_update {
                    let _ = app.emit("host://controllers-changed", &controllers);
                }
                if host_changed {
                    let st = app.state::<AppState>();
                    commands::sync_standalone_status_bar(&st);
                }

                // ── 3) 信令服务器状态更新与入站中继会话分发（H2 + H8 + H10） ──
                let signal_client = {
                    let st = app.state::<AppState>();
                    let rt = st.server.lock().unwrap_or_else(|e| e.into_inner());
                    rt.signal_client.as_ref().cloned()
                };
                if let Some(client) = signal_client {
                    let st = app.state::<AppState>();
                    while let Some(snap) = client.try_recv_status() {
                        let (accepted, persist_target) = {
                            let mut rt = st.server.lock().unwrap_or_else(|e| e.into_inner());
                            let is_current = rt
                                .signal_client
                                .as_ref()
                                .is_some_and(|cur| Arc::ptr_eq(cur, &client));
                            if !is_current {
                                break;
                            }
                            if !rt.apply_status_snapshot(&snap) {
                                (false, None)
                            } else {
                                let persist = snap.device_id.as_ref().and_then(|new_id| {
                                    if rt.config.cached_device_id.as_deref()
                                        != Some(new_id.as_str())
                                    {
                                        rt.config.cached_device_id = Some(new_id.clone());
                                        Some((rt.config_epoch, rt.config.clone()))
                                    } else {
                                        None
                                    }
                                });
                                (true, persist)
                            }
                        };

                        if !accepted {
                            continue;
                        }

                        let updated_device_id = persist_target.is_some();
                        if let Some((epoch, cfg_to_save)) = persist_target {
                            let _io_guard =
                                st.server_io_lock.lock().unwrap_or_else(|e| e.into_inner());
                            let still_same_epoch = st
                                .server
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .config_epoch
                                == epoch;
                            if still_same_epoch {
                                let _ = server_config::save_to_path(
                                    &server_config::default_config_path(),
                                    &cfg_to_save,
                                );
                                st.auth.update_server_config(cfg_to_save);
                            }
                        }

                        if let Some(lan) = st.lan.lock().unwrap_or_else(|e| e.into_inner()).as_ref()
                        {
                            lan.set_local_device_id(snap.device_id.clone());
                        }
                        if updated_device_id {
                            if let Some(new_did) = snap.device_id.clone() {
                                let cert_matches = st
                                    .auth
                                    .cert_manager()
                                    .load_device_cert()
                                    .is_some_and(|(_, m)| m.device_id == new_did);
                                if !cert_matches && st.gate_state() == AppGateState::Authenticated {
                                    let _ = st.auth.cert_manager().clear_device_cert();
                                    let _ = app.emit("gate://status", &st.gate_status_snapshot());
                                    let app_cert = app.clone();
                                    let _ = thread::Builder::new()
                                        .name("rc-cert-sync-did".to_string())
                                        .spawn(move || {
                                            let s = app_cert.state::<AppState>();
                                            if s.auth.ensure_device_cert(&new_did).is_ok() {
                                                commands::auto_start_host_if_permitted(&s);
                                                commands::refresh_host_security_runtime(&s);
                                            }
                                            let _ = app_cert
                                                .emit("gate://status", &s.gate_status_snapshot());
                                        });
                                }
                            }
                            commands::auto_start_host_if_permitted(&st);
                            commands::refresh_host_security_runtime(&st);
                        }
                        let _ = app.emit("server://status", &snap);
                    }

                    while let Some(dev_ev) = client.try_recv_device_status() {
                        let is_current = {
                            let rt = st.server.lock().unwrap_or_else(|e| e.into_inner());
                            rt.signal_client
                                .as_ref()
                                .is_some_and(|cur| Arc::ptr_eq(cur, &client))
                        };
                        if !is_current {
                            break;
                        }
                        commands::apply_local_device_status_policy(&st, &dev_ev);
                        let _ = app.emit("device://status-changed", &dev_ev);
                    }

                    while let Some(wol_ev) = client.try_recv_device_wol_status() {
                        let is_current = {
                            let rt = st.server.lock().unwrap_or_else(|e| e.into_inner());
                            rt.signal_client
                                .as_ref()
                                .is_some_and(|cur| Arc::ptr_eq(cur, &client))
                        };
                        if !is_current {
                            break;
                        }
                        let _ = app.emit("device://wol-changed", &wol_ev);
                    }

                    while let Some(power_ev) = client.try_recv_device_power_status() {
                        let is_current = {
                            let rt = st.server.lock().unwrap_or_else(|e| e.into_inner());
                            rt.signal_client
                                .as_ref()
                                .is_some_and(|cur| Arc::ptr_eq(cur, &client))
                        };
                        if !is_current {
                            break;
                        }
                        let _ = app.emit("device://power-changed", &power_ev);
                    }

                    while let Some(power_st) = client.try_recv_power_action_status() {
                        let is_current = {
                            let rt = st.server.lock().unwrap_or_else(|e| e.into_inner());
                            rt.signal_client
                                .as_ref()
                                .is_some_and(|cur| Arc::ptr_eq(cur, &client))
                        };
                        if !is_current {
                            break;
                        }
                        let _ = app.emit("power://status", &power_st);
                    }

                    let mut kicked_revocation = false;
                    while let Some(raw_reason) = client.try_recv_kicked_reason() {
                        let Some(zh_reason) =
                            rc_ui::signal_client::classify_auth_revocation_kick(&raw_reason)
                        else {
                            continue;
                        };
                        let is_current = {
                            let rt = st.server.lock().unwrap_or_else(|e| e.into_inner());
                            rt.signal_client
                                .as_ref()
                                .is_some_and(|cur| Arc::ptr_eq(cur, &client))
                        };
                        if is_current {
                            kicked_revocation = true;
                            let app_for_kick = app.clone();
                            let _ = thread::Builder::new()
                                .name("rc-auth-kicked".to_string())
                                .spawn(move || {
                                    commands::force_logout_from_kick(&app_for_kick, zh_reason);
                                });
                            break;
                        }
                    }

                    let power_is_current = {
                        let rt = st.server.lock().unwrap_or_else(|e| e.into_inner());
                        rt.signal_client
                            .as_ref()
                            .is_some_and(|cur| Arc::ptr_eq(cur, &client))
                    };
                    if kicked_revocation || !power_is_current {
                        while client.try_recv_power_action().is_some() {}
                        while client.try_recv_power_action_cancel().is_some() {}
                        standalone_power.reset_if_active();
                    } else {
                        standalone_power.pump(&st, &client, std::time::Instant::now());
                    }

                    for (device_id, active_controllers) in client.drain_control_state_events() {
                        let is_current = {
                            let rt = st.server.lock().unwrap_or_else(|e| e.into_inner());
                            rt.signal_client
                                .as_ref()
                                .is_some_and(|cur| Arc::ptr_eq(cur, &client))
                        };
                        if !is_current {
                            break;
                        }
                        let ctrl_ev = map_control_state_event(device_id, active_controllers);
                        let _ = app.emit("signal://device-control-state", &ctrl_ev);
                    }

                    while let Some(incoming) = client.try_recv_incoming() {
                        let is_current = {
                            let rt = st.server.lock().unwrap_or_else(|e| e.into_inner());
                            rt.signal_client
                                .as_ref()
                                .is_some_and(|cur| Arc::ptr_eq(cur, &client))
                        };
                        if !is_current {
                            break;
                        }
                        let rejected = {
                            let host = st.host.lock().unwrap_or_else(|e| e.into_inner());
                            if let Some(host_handle) = host.handle.as_ref() {
                                host_handle.offer_relay_incoming(incoming);
                                None
                            } else {
                                Some(incoming)
                            }
                        };
                        if let Some(incoming) = rejected {
                            let mtls_cfg = commands::build_relay_reject_mtls(&st);
                            rc_ui::relay_transport::reject_relay_incoming_fast(incoming, mtls_cfg);
                        }
                    }

                    if let Some(owned) = Arc::into_inner(client) {
                        let _ = thread::Builder::new()
                            .name("rc-signal-reaper".to_string())
                            .spawn(move || drop(owned));
                    }
                } else {
                    standalone_power.reset_if_active();
                }
            }
        });
}
