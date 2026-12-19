//! 会话连接模式切换、编解码画质偏好、观看只读模式与 mTLS 动态重连 IPC 命令。

use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use rc_ui::app_prefs::{self, ConnectionMode, StreamPrefsPatch};
use rc_ui::model::{self, ConnectTarget};
use rc_ui::session_bridge::{SessionUpdate, UiSessionConfig};
use rc_ui::ui_error::{self, codes, ErrorPlatform};
use tauri::{AppHandle, Manager, State, WebviewWindow};

use crate::main_app::emit_router;
use crate::state::{self, ActiveSessionInfo, AppState, SessionEntry};
use crate::window::labels::{resolve_command_session_id, WindowLabel};

use super::error::{session_ended_with_error, UiCommandError};
use super::host::{local_controller_identity, persist_prefs_mutation};
use super::server_prefs::save_stream_prefs_to_path;
use super::service_lifecycle::notify_background_services_reload;
use super::session::{
    activate_session_with_cfg, cancel_entry_auto_reconnect, resolve_session_initial_bitrate_bps,
    teardown_session_and_wait, ConnectingEpochGuard, DEFAULT_SESSION_HEIGHT, DEFAULT_SESSION_WIDTH,
};
use super::session_controls::{clear_shortcut_tap_focus_if_sid, sync_shortcut_tap_runtime};
use super::session_routing::{
    build_session_mtls_bundle, build_session_signaling_proxy, connection_mode_label,
    effective_target_for_mode, prepare_session_security, resolve_endpoint_and_grant,
    resolve_session_target_meta, ConnectGrantCancelGuard,
};
use super::tools_portmap::restore_saved_portmaps_for_session;

/// 会话模式/加密重建失败时统一收口：清零本槽位协商代次、保留精确结构化 `UiError` 并推送不可恢复 `Ended`。
async fn handle_terminal_rebuild_failure_with_ended(
    app: &AppHandle,
    state: &AppState,
    entry: &Arc<SessionEntry>,
    my_epoch: u64,
    ended: SessionUpdate,
) {
    let sid = entry.sid;
    let claim_seq = entry.claim_seq.load(Ordering::Acquire);
    entry.clear_connecting_epoch(my_epoch);
    if entry.open_epoch.load(Ordering::Acquire) == my_epoch {
        let (reason, ui_err) = match &ended {
            SessionUpdate::Ended {
                reason, ui_error, ..
            } => (reason.clone(), ui_error.clone()),
            _ => (String::new(), None),
        };
        entry.record_terminal_error_with_ui_if_epoch(my_epoch, reason, ui_err);
        let app_wm = app.clone();
        let entry_wm = Arc::clone(entry);
        let _ = tauri::async_runtime::spawn_blocking(move || {
            if entry_wm.open_epoch.load(Ordering::Acquire) != my_epoch {
                return;
            }
            let st_wm = app_wm.state::<AppState>();
            crate::window_mode::on_session_ended_terminal(&app_wm, &st_wm, sid);
            super::session::cleanup_empty_slot_if_unused(
                &app_wm, &st_wm, &entry_wm, my_epoch, claim_seq,
            );
        })
        .await;
        emit_router::emit_active_sessions_snapshot(app, state, Some(sid));
        emit_router::emit_session_update(app, sid, &ended, None);
    }
}

async fn handle_terminal_rebuild_failure(
    app: &AppHandle,
    state: &AppState,
    entry: &Arc<SessionEntry>,
    my_epoch: u64,
    err: &str,
) {
    let ended = session_ended_with_error(err.to_string(), false);
    handle_terminal_rebuild_failure_with_ended(app, state, entry, my_epoch, ended).await;
}

async fn handle_terminal_rebuild_failure_cmd_error(
    app: &AppHandle,
    state: &AppState,
    entry: &Arc<SessionEntry>,
    my_epoch: u64,
    cmd_err: &UiCommandError,
) {
    let ended = super::error::session_ended_with_cmd_error(cmd_err, false);
    handle_terminal_rebuild_failure_with_ended(app, state, entry, my_epoch, ended).await;
}

/// IPC 命令：切换指定 `sid` 会话的连接路由模式（`"auto"` / `"p2p_only"` / `"tcp_relay"`），持久化偏好并立即按新模式重连。
#[tauri::command]
pub async fn set_session_connection_mode(
    mode: String,
    session_id: Option<u64>,
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<String, String> {
    state.require_unlocked()?;
    state.require_authenticated()?;
    let sid = resolve_command_session_id(&window, session_id)?;
    let Some(entry) = state.get_session_entry(sid) else {
        return Err("当前无活动或可重连的远控会话".to_string());
    };

    let parsed_mode = ConnectionMode::parse_lossy(&mode)
        .ok_or_else(|| format!("无效的连接模式：{mode}（仅支持 auto / p2p_only / tcp_relay）"))?;

    let (watch_only, mut meta) = {
        let slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(active) = slot.active.as_ref().filter(|a| !a.disconnecting) {
            (active.watch_only, active.meta.clone())
        } else if let Some(saved) = slot.last_session_params.clone() {
            saved
        } else {
            return Err("当前无活动或可重连的远控会话".to_string());
        }
    };
    if meta.target.trim().is_empty() {
        return Err("当前会话缺少连接目标，无法切换连接模式".to_string());
    }

    let parsed = model::parse_connect_input(&meta.target)?;
    if meta.relay_target_id.is_none() {
        let (_, _, found_relay_id) =
            resolve_session_target_meta(&state, &meta.target, &parsed, Some(&meta.device_name));
        meta.relay_target_id = found_relay_id;
    }

    let force_relay = parsed_mode == ConnectionMode::TcpRelay;
    let effective_target =
        effective_target_for_mode(parsed, meta.relay_target_id.as_deref(), parsed_mode)?;

    let app_persist = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let st = app_persist.state::<AppState>();
        persist_prefs_mutation(&st, &app_prefs::default_prefs_path(), |prefs| {
            prefs.connection_mode = parsed_mode;
        })?;
        notify_background_services_reload(&st, false);
        Ok::<(), String>(())
    })
    .await
    .map_err(|e| format!("保存连接模式偏好任务异常：{e}"))??;

    let my_epoch = entry.open_epoch.fetch_add(1, Ordering::AcqRel) + 1;
    cancel_entry_auto_reconnect(&state, &entry);
    entry.clear_terminal_error();

    let prefs_snap = state
        .prefs
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    meta.fps = prefs_snap.fps.max(1);
    meta.bitrate_bps = resolve_session_initial_bitrate_bps(None, &prefs_snap);
    meta.connection_mode = parsed_mode;
    meta.force_relay = force_relay;
    meta.phase = "connecting".to_string();
    meta.mtls_active = false;
    meta.peer_cert_fingerprint = None;
    meta.connected = false;
    meta.transport = None;
    meta.tool_permissions = state::ToolPermissionsSnapshot::default();
    entry.save_last_params(watch_only, meta.clone());
    let _connecting_guard = ConnectingEpochGuard::begin(Arc::clone(&entry), my_epoch);

    let previous = {
        let mut slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
        slot.last_session_update = None;
        slot.host_version = None;
        slot.active.take()
    };
    clear_shortcut_tap_focus_if_sid(&state, sid);
    state.release_session_inputs(sid);
    state.clear_active_input_if_sid(sid);
    if let Some(old) = previous {
        let _ = old.handle.tools().detach_all_terminals();
        emit_router::emit_portmap_update(&app, sid, &[]);
        teardown_session_and_wait(&app, old).await;
    }
    emit_router::emit_active_sessions_snapshot(&app, &state, Some(sid));
    emit_router::emit_session_update(
        &app,
        sid,
        &SessionUpdate::Connecting {
            phase: rc_ui::session_bridge::ConnectPhase::Connecting,
            watch_only,
        },
        None,
    );

    let (connect_addr, relay_grant) = match resolve_endpoint_and_grant(
        &state,
        Some(&entry),
        effective_target,
        parsed_mode,
        false,
        Some(my_epoch),
    )
    .await
    {
        Ok(res) => res,
        Err(err) => {
            handle_terminal_rebuild_failure(&app, &state, &entry, my_epoch, &err).await;
            return Err(err);
        }
    };
    let mut grant_guard = ConnectGrantCancelGuard::new(&state, relay_grant.as_ref());
    if entry.open_epoch.load(Ordering::Acquire) != my_epoch {
        return Err("会话状态已变更，请重试".to_string());
    }

    let relay_target_for_sec = meta.relay_target_id.clone();
    let grant_for_sec = relay_grant.clone();
    let encrypt_conn = true;
    meta.encrypt_connection = true;
    let app_sec = app.clone();
    let sec_res = tauri::async_runtime::spawn_blocking(move || {
        let st_sec = app_sec.state::<AppState>();
        prepare_session_security(
            &st_sec,
            relay_target_for_sec.as_deref(),
            grant_for_sec.as_ref(),
            force_relay,
            encrypt_conn,
        )
    })
    .await
    .map_err(|e| UiCommandError::from_session_or_signal_error(format!("准备会话安全配置异常：{e}")))
    .and_then(|res| res);
    let security = match sec_res {
        Ok(sec) => sec,
        Err(cmd_err) => {
            handle_terminal_rebuild_failure_cmd_error(&app, &state, &entry, my_epoch, &cmd_err)
                .await;
            return Err(cmd_err.message);
        }
    };

    let session_label = WindowLabel::Session(sid).to_label_string();
    if meta.tools_only && app.get_webview_window(&session_label).is_some() {
        meta.upgrade_headless_to_desktop(true);
    }

    let (req_width, req_height) = if meta.width > 0 && meta.height > 0 {
        (meta.width, meta.height)
    } else {
        (DEFAULT_SESSION_WIDTH, DEFAULT_SESSION_HEIGHT)
    };
    let signal_client = state
        .server
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .signal_client
        .clone();
    let (still_refinement_enabled, codec_selection_pref, pref_mouse_mode) = {
        let prefs = state.prefs.lock().unwrap_or_else(|e| e.into_inner());
        (
            prefs.still_refinement_enabled,
            prefs.codec_selection_pref.sanitize_user_pref(),
            prefs.mouse_mode.clone(),
        )
    };
    let (self_device_id, self_device_name, self_os) = local_controller_identity(&state);
    let ui_cfg = UiSessionConfig {
        connect_addr,
        password: meta.password.clone(),
        watch_only,
        width: req_width,
        height: req_height,
        fps: meta.fps,
        bitrate_bps: meta.bitrate_bps,
        prefer_hardware: meta.prefer_hardware,
        prefer_hardware_decode: meta.prefer_hardware,
        clipboard_enabled: meta.clipboard_enabled,
        clipboard_outbound_gate: Some(Arc::clone(&entry.clipboard_outbound_gate)),
        audio_enabled: if meta.tools_only {
            false
        } else {
            meta.audio_enabled
        },
        still_refinement_enabled,
        codec_selection_pref,
        initial_mouse_mode: (!watch_only).then_some(pref_mouse_mode),
        relay_grant,
        force_relay,
        connection_mode: parsed_mode,
        tools_only: meta.tools_only,
        encrypt_connection: meta.encrypt_connection,
        mtls_config: security.mtls_config,
        owner_grant: security.owner_grant,
        owner_signer: security.owner_signer,
        lan_direct_addr: security.lan_direct_addr,
        lan_direct_addrs: security.lan_direct_addrs,
        signal_client: signal_client.clone(),
        signaling_proxy: build_session_signaling_proxy(&state, &signal_client),
        target_device_id: meta.relay_target_id.clone(),
        self_device_id,
        self_device_name,
        self_os,
    };

    grant_guard.disarm();
    if let Err(err) = activate_session_with_cfg(
        &app, &state, &entry, my_epoch, ui_cfg, watch_only, meta, None,
    )
    .await
    {
        handle_terminal_rebuild_failure(&app, &state, &entry, my_epoch, &err).await;
        return Err(err);
    }
    Ok(connection_mode_label(parsed_mode).to_string())
}

/// 校验、持久化编解码画质偏好并向指定 `target_sid`（或全部活跃未断开会话）同步下发 `SetCodecPref`（P1-1）。
pub(super) fn save_and_apply_codec_pref_to_path_scoped(
    state: &AppState,
    pref: &str,
    path: &Path,
    target_sid: Option<u64>,
) -> Result<String, String> {
    let parsed_pref = app_prefs::parse_user_codec_pref(pref).ok_or_else(|| {
        format!("无效的编解码画质偏好：{pref}（仅支持 auto / office_clear / ultra_low_latency）")
    })?;
    persist_prefs_mutation(state, path, |prefs| {
        prefs.codec_selection_pref = parsed_pref;
    })?;
    notify_background_services_reload(state, false);
    if let Some(sid) = target_sid {
        if let Some(entry) = state.get_session_entry(sid) {
            let slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(active) = slot.active.as_ref().filter(|a| !a.disconnecting) {
                active.handle.set_codec_pref(parsed_pref);
            }
        }
    } else {
        for entry in state.all_session_entries() {
            let slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(active) = slot.active.as_ref().filter(|a| !a.disconnecting) {
                active.handle.set_codec_pref(parsed_pref);
            }
        }
    }
    Ok(parsed_pref.as_user_mode_str().to_string())
}

/// 校验、持久化编解码画质偏好并向全部活跃未断开会话同步下发 `SetCodecPref`（保留供既有单测调用）。
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn save_and_apply_codec_pref_to_path(
    state: &AppState,
    pref: &str,
    path: &Path,
) -> Result<String, String> {
    save_and_apply_codec_pref_to_path_scoped(state, pref, path, None)
}

/// IPC 命令：切换并持久化编解码画质偏好；从会话窗口调用时仅作用于当前会话 `sid`，不误改其他并发会话。
#[tauri::command]
pub async fn set_session_codec_pref(
    pref: String,
    session_id: Option<u64>,
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<String, String> {
    state.require_unlocked()?;
    state.require_authenticated()?;
    app_prefs::parse_user_codec_pref(&pref).ok_or_else(|| {
        format!("无效的编解码画质偏好：{pref}（仅支持 auto / office_clear / ultra_low_latency）")
    })?;
    let target_sid = Some(resolve_command_session_id(&window, session_id)?);
    let app_for_blocking = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let st = app_for_blocking.state::<AppState>();
        save_and_apply_codec_pref_to_path_scoped(
            &st,
            &pref,
            &app_prefs::default_prefs_path(),
            target_sid,
        )
    })
    .await
    .map_err(|e| format!("保存编解码画质偏好任务异常：{e}"))?
}

/// IPC 命令：无会话设置页保存默认编解码画质偏好；若存在活跃会话则同步广播下发。
#[tauri::command]
pub async fn save_codec_selection_pref(
    pref: String,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<String, String> {
    state.require_unlocked()?;
    state.require_authenticated()?;
    app_prefs::parse_user_codec_pref(&pref).ok_or_else(|| {
        format!("无效的编解码画质偏好：{pref}（仅支持 auto / office_clear / ultra_low_latency）")
    })?;
    let app_for_blocking = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let st = app_for_blocking.state::<AppState>();
        save_and_apply_codec_pref_to_path_scoped(&st, &pref, &app_prefs::default_prefs_path(), None)
    })
    .await
    .map_err(|e| format!("保存编解码画质偏好任务异常：{e}"))?
}

/// IPC 命令：无会话持久化默认连接路由模式（不强制断连当前活跃会话）。
#[tauri::command]
pub async fn save_connection_mode(
    mode: String,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<String, String> {
    state.require_unlocked()?;
    state.require_authenticated()?;
    ConnectionMode::parse_lossy(&mode)
        .ok_or_else(|| format!("无效的连接模式：{mode}（仅支持 auto / p2p_only / tcp_relay）"))?;
    let app_for_blocking = app.clone();
    let saved = tauri::async_runtime::spawn_blocking(move || {
        let st = app_for_blocking.state::<AppState>();
        save_stream_prefs_to_path(
            &st,
            StreamPrefsPatch {
                connection_mode: Some(mode),
                ..Default::default()
            },
            &app_prefs::default_prefs_path(),
        )
    })
    .await
    .map_err(|e| format!("保存连接模式偏好任务异常：{e}"))??;
    Ok(saved.connection_mode.as_str().to_string())
}

/// IPC 命令：兼容旧版「使用安全中转连接」布尔开关，内部转发至 [`set_session_connection_mode`]。
#[tauri::command]
pub async fn set_session_relay_mode(
    force_relay: bool,
    session_id: Option<u64>,
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<String, String> {
    let mode = if force_relay {
        ConnectionMode::TcpRelay
    } else {
        ConnectionMode::Auto
    };
    set_session_connection_mode(mode.as_str().to_string(), session_id, app, window, state).await
}

/// IPC 命令：在指定 `sid` 会话中动态切换观看模式（只读禁止本地输入注入），绝不影响其他并发会话。
#[tauri::command]
pub async fn set_session_watch_only(
    enabled: bool,
    session_id: Option<u64>,
    app: AppHandle,
    window: WebviewWindow,
) -> Result<ActiveSessionInfo, String> {
    let sid = {
        let state = app.state::<AppState>();
        state.require_unlocked()?;
        state.require_authenticated()?;
        let sid = resolve_command_session_id(&window, session_id)?;
        if enabled {
            // 切入只读前先定向释放本路系统快捷键合成态与常规按压键鼠，绝不误放其他并发会话。
            clear_shortcut_tap_focus_if_sid(&state, sid);
            state.release_session_inputs(sid);
        }
        sid
    };
    let (info, was_watch_only, tools_to_detach, restore_req) = {
        let state = app.state::<AppState>();
        let Some(entry) = state.get_session_entry(sid) else {
            return Err("当前无活动远控会话".to_string());
        };
        let mut slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(active) = slot.active.as_mut().filter(|a| !a.disconnecting) else {
            return Err("当前无活动远控会话".to_string());
        };
        let was_watch_only = active.watch_only;
        active.watch_only = enabled;
        active.handle.set_watch_only(enabled);
        let tools_to_detach = enabled.then(|| active.handle.tools());
        let restore_req = if !enabled && active.meta.connected && !active.portmaps_restored {
            active.portmaps_restored = true;
            let raw_key = if !active.meta.device_key.trim().is_empty() {
                active.meta.device_key.trim()
            } else {
                active.meta.target.trim()
            };
            (!raw_key.is_empty()).then(|| (sid, active.handle_gen, raw_key.to_string()))
        } else {
            None
        };
        let active_info = active.info();
        let meta_clone = active.meta.clone();
        slot.last_session_params = Some((enabled, meta_clone));
        (active_info, was_watch_only, tools_to_detach, restore_req)
    };
    {
        let state = app.state::<AppState>();
        state.set_active_input_watch_only(sid, enabled);
        state.dock_proxies.set_watch_only_for_session(sid, enabled);
        if enabled {
            state.clear_proxy_clipboard_focus_if_sid(sid);
        } else if was_watch_only {
            super::session_controls::reconcile_session_window_clipboard_focus(&app, &state, sid);
            #[cfg(target_os = "macos")]
            if let Some(caps_on) = state.sync_local_caps_lock_to_session(sid, true) {
                emit_router::emit_caps_lock_baseline(&app, sid, caps_on);
            }
        }
    }
    if let Some(tools) = tools_to_detach {
        let _ = tools.detach_all_terminals();
    }
    if let Some((restore_sid, handle_gen, restore_key)) = restore_req {
        let app_handle = app.clone();
        let _ = std::thread::Builder::new()
            .name("rc-portmap-restore".to_string())
            .spawn(move || {
                let st = app_handle.state::<AppState>();
                restore_saved_portmaps_for_session(
                    &app_handle,
                    &st,
                    restore_sid,
                    handle_gen,
                    &restore_key,
                );
            });
    }
    let app_tap = app.clone();
    let _ = tauri::async_runtime::spawn_blocking(move || {
        let st = app_tap.state::<AppState>();
        let _ = sync_shortcut_tap_runtime(&app_tap, &st);
    })
    .await;
    {
        let st = app.state::<AppState>();
        emit_router::emit_active_sessions_snapshot(&app, &st, Some(sid));
        crate::window_mode::security::sync_security_state_for_session(&app, &st, sid);
    }
    Ok(info)
}

/// IPC 命令：保留历史签名以兼容 Tauri ACL；mTLS 1.3 已全局强制开启，传入 `enabled = false` 直接返回结构化校验错误。
#[tauri::command]
pub async fn set_session_mtls_mode(
    enabled: bool,
    session_id: Option<u64>,
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<ActiveSessionInfo, UiCommandError> {
    state
        .require_unlocked()
        .map_err(UiCommandError::from_auth_gate_error)?;
    state
        .require_authenticated()
        .map_err(UiCommandError::from_auth_gate_error)?;
    if !enabled {
        return Err(UiCommandError::from_validation_error(
            "mTLS 1.3 加密连接已全局强制开启，不支持关闭",
        ));
    }
    let sid = resolve_command_session_id(&window, session_id)
        .map_err(UiCommandError::from_validation_error)?;
    let Some(entry) = state.get_session_entry(sid) else {
        return Err(UiCommandError::from_ui_error(ui_error::resolve_ui_error(
            codes::SESSION_NOT_FOUND,
            ErrorPlatform::Macos,
            &[],
            None,
            Some("当前无活动远控会话".to_string()),
        )));
    };
    let (watch_only, mut meta) = {
        let slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(active) = slot.active.as_ref().filter(|a| !a.disconnecting) else {
            return Err(UiCommandError::from_ui_error(ui_error::resolve_ui_error(
                codes::SESSION_NOT_FOUND,
                ErrorPlatform::Macos,
                &[],
                None,
                Some("当前无活动远控会话".to_string()),
            )));
        };
        (active.watch_only, active.meta.clone())
    };
    if meta.target.trim().is_empty() {
        return Err(UiCommandError::from_validation_error(
            "当前会话缺少连接目标，无法重建加密连接",
        ));
    }

    let parsed =
        model::parse_connect_input(&meta.target).map_err(UiCommandError::from_validation_error)?;
    if meta.relay_target_id.is_none() {
        let (_, _, found_relay_id) =
            resolve_session_target_meta(&state, &meta.target, &parsed, Some(&meta.device_name));
        meta.relay_target_id = found_relay_id;
    }

    let effective_target = if meta.force_relay {
        match (&parsed, &meta.relay_target_id) {
            (ConnectTarget::DeviceId(_), _) => parsed,
            (ConnectTarget::Direct(_), Some(id)) => ConnectTarget::DeviceId(id.clone()),
            (ConnectTarget::Direct(_), None) => {
                return Err(UiCommandError::from_validation_error(
                    "当前直连会话未绑定 9 位设备码，无法在强制中转模式下重建",
                ));
            }
        }
    } else {
        parsed
    };

    if meta.relay_target_id.is_none() {
        return Err(UiCommandError::from_validation_error(
            "仅支持通过 9 位设备码建立 mTLS 加密连接",
        ));
    }
    let app_mtls = app.clone();
    let relay_target_for_check = meta.relay_target_id.clone();
    let has_mtls = tauri::async_runtime::spawn_blocking(move || {
        let st_mtls = app_mtls.state::<AppState>();
        build_session_mtls_bundle(&st_mtls, relay_target_for_check, None).is_some()
    })
    .await
    .map_err(|e| {
        UiCommandError::from_session_or_signal_error(format!("校验设备证书任务异常：{e}"))
    })?;
    if !has_mtls {
        return Err(UiCommandError::from_ui_error(ui_error::resolve_ui_error(
            codes::PKI_CERT_MISSING,
            ErrorPlatform::Macos,
            &[],
            None,
            Some(
                "本机设备证书或服务器 Root CA 未就绪，请先在「设置 → 安全」续签设备证书"
                    .to_string(),
            ),
        )));
    }

    let my_epoch = entry.open_epoch.fetch_add(1, Ordering::AcqRel) + 1;
    cancel_entry_auto_reconnect(&state, &entry);
    entry.clear_terminal_error();
    let prefs_snap = state
        .prefs
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    meta.fps = prefs_snap.fps.max(1);
    meta.bitrate_bps = resolve_session_initial_bitrate_bps(None, &prefs_snap);
    meta.encrypt_connection = true;
    meta.phase = "connecting".to_string();
    meta.mtls_active = false;
    meta.peer_cert_fingerprint = None;
    meta.connected = false;
    meta.transport = None;
    meta.tool_permissions = state::ToolPermissionsSnapshot::default();
    entry.save_last_params(watch_only, meta.clone());
    let _connecting_guard = ConnectingEpochGuard::begin(Arc::clone(&entry), my_epoch);

    let previous = {
        let mut slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
        slot.last_session_update = None;
        slot.host_version = None;
        slot.active.take()
    };
    clear_shortcut_tap_focus_if_sid(&state, sid);
    state.release_session_inputs(sid);
    state.clear_active_input_if_sid(sid);
    if let Some(old) = previous {
        let _ = old.handle.tools().detach_all_terminals();
        emit_router::emit_portmap_update(&app, sid, &[]);
        teardown_session_and_wait(&app, old).await;
    }
    emit_router::emit_active_sessions_snapshot(&app, &state, Some(sid));
    emit_router::emit_session_update(
        &app,
        sid,
        &SessionUpdate::Connecting {
            phase: rc_ui::session_bridge::ConnectPhase::Connecting,
            watch_only,
        },
        None,
    );

    let (connect_addr, relay_grant) = match resolve_endpoint_and_grant(
        &state,
        Some(&entry),
        effective_target,
        meta.connection_mode,
        false,
        Some(my_epoch),
    )
    .await
    {
        Ok(res) => res,
        Err(err) => {
            handle_terminal_rebuild_failure(&app, &state, &entry, my_epoch, &err).await;
            return Err(UiCommandError::from_session_or_signal_error(err));
        }
    };
    let mut grant_guard = ConnectGrantCancelGuard::new(&state, relay_grant.as_ref());
    if entry.open_epoch.load(Ordering::Acquire) != my_epoch {
        return Err(UiCommandError::from_ui_error(ui_error::resolve_ui_error(
            codes::SESSION_CANCELLED,
            ErrorPlatform::Macos,
            &[],
            None,
            Some("会话状态已变更，请重试".to_string()),
        )));
    }

    let relay_target_for_sec = meta.relay_target_id.clone();
    let grant_for_sec = relay_grant.clone();
    let force_relay_for_sec = meta.force_relay;
    let app_sec = app.clone();
    let sec_res = tauri::async_runtime::spawn_blocking(move || {
        let st_sec = app_sec.state::<AppState>();
        prepare_session_security(
            &st_sec,
            relay_target_for_sec.as_deref(),
            grant_for_sec.as_ref(),
            force_relay_for_sec,
            true,
        )
    })
    .await
    .map_err(|e| UiCommandError::from_session_or_signal_error(format!("准备会话安全配置异常：{e}")))
    .and_then(|res| res);
    let security = match sec_res {
        Ok(sec) => sec,
        Err(cmd_err) => {
            handle_terminal_rebuild_failure_cmd_error(&app, &state, &entry, my_epoch, &cmd_err)
                .await;
            return Err(cmd_err);
        }
    };

    let session_label = WindowLabel::Session(sid).to_label_string();
    if meta.tools_only && app.get_webview_window(&session_label).is_some() {
        meta.upgrade_headless_to_desktop(true);
    }

    let (req_width, req_height) = if meta.width > 0 && meta.height > 0 {
        (meta.width, meta.height)
    } else {
        (DEFAULT_SESSION_WIDTH, DEFAULT_SESSION_HEIGHT)
    };
    let signal_client = state
        .server
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .signal_client
        .clone();
    let (still_refinement_enabled, codec_selection_pref, pref_mouse_mode) = {
        let prefs = state.prefs.lock().unwrap_or_else(|e| e.into_inner());
        (
            prefs.still_refinement_enabled,
            prefs.codec_selection_pref.sanitize_user_pref(),
            prefs.mouse_mode.clone(),
        )
    };
    let (self_device_id, self_device_name, self_os) = local_controller_identity(&state);
    let ui_cfg = UiSessionConfig {
        connect_addr,
        password: meta.password.clone(),
        watch_only,
        width: req_width,
        height: req_height,
        fps: meta.fps,
        bitrate_bps: meta.bitrate_bps,
        prefer_hardware: meta.prefer_hardware,
        prefer_hardware_decode: meta.prefer_hardware,
        clipboard_enabled: meta.clipboard_enabled,
        clipboard_outbound_gate: Some(Arc::clone(&entry.clipboard_outbound_gate)),
        audio_enabled: if meta.tools_only {
            false
        } else {
            meta.audio_enabled
        },
        still_refinement_enabled,
        codec_selection_pref,
        initial_mouse_mode: (!watch_only).then_some(pref_mouse_mode),
        relay_grant,
        force_relay: meta.force_relay,
        connection_mode: meta.connection_mode,
        tools_only: meta.tools_only,
        encrypt_connection: true,
        mtls_config: security.mtls_config,
        owner_grant: security.owner_grant,
        owner_signer: security.owner_signer,
        lan_direct_addr: security.lan_direct_addr,
        lan_direct_addrs: security.lan_direct_addrs,
        signal_client: signal_client.clone(),
        signaling_proxy: build_session_signaling_proxy(&state, &signal_client),
        target_device_id: meta.relay_target_id.clone(),
        self_device_id,
        self_device_name,
        self_os,
    };

    grant_guard.disarm();
    if let Err(err) = activate_session_with_cfg(
        &app, &state, &entry, my_epoch, ui_cfg, watch_only, meta, None,
    )
    .await
    {
        handle_terminal_rebuild_failure(&app, &state, &entry, my_epoch, &err).await;
        return Err(UiCommandError::from_session_or_signal_error(err));
    }
    Ok(state.session_info_for_sid(sid))
}
