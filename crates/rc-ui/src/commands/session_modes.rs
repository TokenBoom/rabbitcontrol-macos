//! 会话连接模式切换、快照查询、命令派发与键鼠输入映射 IPC 命令。

use std::path::Path;
use std::sync::atomic::Ordering;

use rc_input::InputEvent;
use rc_tools::PortMapRuleSnapshot;
use rc_ui::app_prefs::{self, ConnectionMode, StreamPrefsPatch};
use rc_ui::input_bridge;
use rc_ui::metal_attach::{self, Frame};
use rc_ui::model::{self, ConnectTarget};
use rc_ui::session_bridge::{SessionCommand, SessionUpdate, UiSessionConfig};
use tauri::{AppHandle, Emitter, Manager, State, WebviewWindow};
use tauri_plugin_clipboard_manager::ClipboardExt;

use crate::state::{self, ActiveSessionInfo, AppState};

use super::error::{
    classify_macos_session_or_signal_error, session_ended_user_cancelled, session_ended_with_error,
};
use super::host::{local_controller_identity, persist_prefs_mutation};
use super::network_reconnect::AUTO_RECONNECT_MAX_ATTEMPTS;
use super::server_prefs::save_stream_prefs_to_path;
use super::service_lifecycle::notify_background_services_reload;
use super::session::{
    activate_session_with_cfg, cancel_auto_reconnect, resolve_session_initial_bitrate_bps,
    save_last_session_params, teardown_session_and_wait, ConnectingEpochGuard,
    DEFAULT_SESSION_HEIGHT, DEFAULT_SESSION_WIDTH,
};
use super::session_controls::{stop_shortcut_tap_runtime, sync_shortcut_tap_runtime};
use super::session_routing::{
    build_session_mtls_bundle, connection_mode_label, effective_target_for_mode,
    prepare_session_security, resolve_endpoint_and_grant, resolve_session_target_meta,
};
use super::tools_portmap::restore_saved_portmaps_for_active_session;

/// WebView DOM 输入事件负载（直接复用 [`input_bridge::UiInputEvent`]，含 `delta_mode`）。
pub type WebInputEvent = input_bridge::UiInputEvent;

/// 前端 `ResizeObserver` 上报的 stage 占位矩形（CSS 像素）。
#[derive(Debug, Clone, Copy, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StageRectMsg {
    /// 左上角 X（CSS 像素）。
    pub x: f64,
    /// 左上角 Y（CSS 像素）。
    pub y: f64,
    /// 宽度（CSS 像素）。
    pub width: f64,
    /// 高度（CSS 像素）。
    pub height: f64,
}

/// W4 添加端口映射表单输入。
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MapForm {
    /// 映射名称。
    pub name: String,
    /// 本地端口字符串。
    pub local_port: String,
    /// 目标地址字符串。
    pub target_addr: String,
    /// 目标端口字符串。
    pub target_port: String,
}

/// W4 添加端口映射表单校验结果（错误文案原样返给前端红框）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MapFormErrors {
    /// 名称错误文案（通过为 `None`）。
    pub name: Option<String>,
    /// 本地端口错误文案（通过为 `None`）。
    pub local_port: Option<String>,
    /// 目标地址错误文案（通过为 `None`）。
    pub target_addr: Option<String>,
    /// 目标端口错误文案（通过为 `None`）。
    pub target_port: Option<String>,
    /// 四个字段全部通过时为 `true`。
    pub valid: bool,
}

/// 将 `WebInputEvent` 映射为 0..=2 条 `InputEvent`（纯映射，便于离线单测）。
///
/// 返回 `(events, unmapped_key)`；若遇到未收录的 DOM `KeyboardEvent.code`，
/// `unmapped_key` 为 `true` 且 `events` 为空。
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn map_web_input_event(ev: &WebInputEvent) -> (Vec<InputEvent>, bool) {
    map_web_input_event_for_video(ev, None)
}

/// 按当前协商视频分辨率 `video_size` 将 `WebInputEvent` 映射为 `InputEvent`（默认按行回落口径，单测用）。
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn map_web_input_event_for_video(
    ev: &WebInputEvent,
    video_size: Option<(u32, u32)>,
) -> (Vec<InputEvent>, bool) {
    let mut acc = input_bridge::WheelAccumulator::new();
    input_bridge::map_ui_input_event(ev, video_size, &mut acc, false)
}

/// 将 CSS 像素矩形乘以 `scale_factor` 换算为物理像素 [`Frame`]（T21 坑 3）。
pub(super) fn css_rect_to_physical_frame(rect: StageRectMsg, scale_factor: f64) -> Frame {
    let scale = if scale_factor.is_finite() && scale_factor > 0.0 {
        scale_factor
    } else {
        1.0
    };
    Frame {
        x: if rect.x.is_finite() {
            rect.x * scale
        } else {
            0.0
        },
        y: if rect.y.is_finite() {
            rect.y * scale
        } else {
            0.0
        },
        width: if rect.width.is_finite() {
            (rect.width * scale).max(0.0)
        } else {
            0.0
        },
        height: if rect.height.is_finite() {
            (rect.height * scale).max(0.0)
        } else {
            0.0
        },
    }
}

/// IPC 命令：切换连接路由模式（`"auto"` / `"p2p_only"` / `"tcp_relay"`），持久化偏好并立即按新模式重连；
/// 当前无活动会话（如刚连接失败）时自动从 `last_session_params` 取回当前目标参数，绝不因失败关闭窗口。
#[tauri::command]
pub async fn set_session_connection_mode(
    mode: String,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<String, String> {
    state.require_unlocked()?;
    state.require_authenticated()?;

    let parsed_mode = ConnectionMode::parse_lossy(&mode)
        .ok_or_else(|| format!("无效的连接模式：{mode}（仅支持 auto / p2p_only / tcp_relay）"))?;

    let (watch_only, mut meta) = {
        let slot = state.session.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(active) = slot.as_ref().filter(|a| !a.disconnecting) {
            (active.watch_only, active.meta.clone())
        } else {
            drop(slot);
            let saved = state
                .last_session_params
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            saved.ok_or_else(|| "当前无活动或可重连的远控会话".to_string())?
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

    // 目标与路由模式校验全部通过后再落盘持久化偏好，防止纯 IP 会话误点 TCP 中继污染全局偏好。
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

    let my_epoch = state.session_open_epoch.fetch_add(1, Ordering::AcqRel) + 1;
    cancel_auto_reconnect(&state);
    state.clear_terminal_error();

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
    save_last_session_params(&state, watch_only, meta.clone());
    let _connecting_guard = ConnectingEpochGuard::begin(&state, my_epoch);

    // 切换传输模式前先断开并回收旧会话（有界 300ms 非阻塞），避免旧连接与新配对竞争。
    let previous = {
        let mut slot = state.session.lock().unwrap_or_else(|e| e.into_inner());
        state.clear_active_input();
        state::clear_session_snapshot_locked(&state.last_session_update);
        *state.host_version.lock().unwrap_or_else(|e| e.into_inner()) = None;
        slot.take()
    };
    if let Some(old) = previous {
        let _ = old.handle.tools().detach_all_terminals();
        let _ = app.emit("portmap://update", &Vec::<PortMapRuleSnapshot>::new());
        teardown_session_and_wait(&app, old).await;
    }
    let _ = app.emit(
        "session://active-state",
        &ActiveSessionInfo::connecting_from_meta(watch_only, &meta),
    );
    let _ = app.emit(
        "session://update",
        &SessionUpdate::Connecting {
            phase: rc_ui::session_bridge::ConnectPhase::Connecting,
            watch_only,
        },
    );

    let (connect_addr, relay_grant) = match resolve_endpoint_and_grant(
        &state,
        effective_target,
        force_relay,
        false,
        Some(my_epoch),
    )
    .await
    {
        Ok(res) => res,
        Err(err) => {
            state.clear_connecting_epoch(my_epoch);
            if state.session_open_epoch.load(Ordering::Acquire) == my_epoch {
                let ended = session_ended_with_error(err.clone(), false);
                let ui_err = match &ended {
                    SessionUpdate::Ended { ui_error, .. } => ui_error.clone(),
                    _ => None,
                };
                state.record_terminal_error_with_ui_if_epoch(my_epoch, err.clone(), ui_err);
                let _ = app.emit("session://active-state", &ActiveSessionInfo::inactive());
                let _ = app.emit("session://update", &ended);
            }
            return Err(err);
        }
    };
    if state.session_open_epoch.load(Ordering::Acquire) != my_epoch {
        return Err("会话状态已变更，请重试".to_string());
    }

    let relay_target_for_sec = meta.relay_target_id.clone();
    let grant_for_sec = relay_grant.clone();
    let encrypt_conn = meta.encrypt_connection;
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
    .map_err(|e| format!("准备会话安全配置异常：{e}"))
    .and_then(|res| res);
    let security = match sec_res {
        Ok(sec) => sec,
        Err(err) => {
            state.clear_connecting_epoch(my_epoch);
            if state.session_open_epoch.load(Ordering::Acquire) == my_epoch {
                let ended = session_ended_with_error(err.clone(), false);
                let ui_err = match &ended {
                    SessionUpdate::Ended { ui_error, .. } => ui_error.clone(),
                    _ => None,
                };
                state.record_terminal_error_with_ui_if_epoch(my_epoch, err.clone(), ui_err);
                let _ = app.emit("session://active-state", &ActiveSessionInfo::inactive());
                let _ = app.emit("session://update", &ended);
            }
            return Err(err);
        }
    };

    if meta.tools_only && app.get_webview_window("session").is_some() {
        meta.tools_only = false;
        meta.media_active = true;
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
    let (still_refinement_enabled, codec_selection_pref) = {
        let prefs = state.prefs.lock().unwrap_or_else(|e| e.into_inner());
        (
            prefs.still_refinement_enabled,
            prefs.codec_selection_pref.sanitize_user_pref(),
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
        audio_enabled: if meta.tools_only {
            false
        } else {
            meta.audio_enabled
        },
        still_refinement_enabled,
        codec_selection_pref,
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
        signal_client,
        target_device_id: meta.relay_target_id.clone(),
        self_device_id,
        self_device_name,
        self_os,
    };

    activate_session_with_cfg(&app, &state, my_epoch, ui_cfg, watch_only, meta, None)?;
    Ok(connection_mode_label(parsed_mode).to_string())
}

/// 校验、持久化编解码画质偏好并在存在活跃会话时同步下发 `SetCodecPref`（纯状态实现，便于离线单测）。
pub(super) fn save_and_apply_codec_pref_to_path(
    state: &AppState,
    pref: &str,
    path: &Path,
) -> Result<String, String> {
    let parsed_pref = app_prefs::parse_user_codec_pref(pref).ok_or_else(|| {
        format!("无效的编解码画质偏好：{pref}（仅支持 auto / office_clear / ultra_low_latency）")
    })?;
    persist_prefs_mutation(state, path, |prefs| {
        prefs.codec_selection_pref = parsed_pref;
    })?;
    notify_background_services_reload(state, false);
    {
        let slot = state.session.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(active) = slot.as_ref().filter(|a| !a.disconnecting) {
            active.handle.set_codec_pref(parsed_pref);
        }
    }
    Ok(parsed_pref.as_user_mode_str().to_string())
}

/// IPC 命令：切换并持久化编解码画质偏好（`"auto"` / `"office_clear"` / `"ultra_low_latency"`），
/// 若当前存在活跃远控会话则同步下发 `SessionCommand::SetCodecPref`；无活跃会话时仅落盘偏好并返回 `Ok`。
#[tauri::command]
pub async fn set_session_codec_pref(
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
        save_and_apply_codec_pref_to_path(&st, &pref, &app_prefs::default_prefs_path())
    })
    .await
    .map_err(|e| format!("保存编解码画质偏好任务异常：{e}"))?
}

/// IPC 命令：无会话设置页保存默认编解码画质偏好（`"auto"` / `"office_clear"` / `"ultra_low_latency"`）；
/// 若恰好存在活跃远控会话则同步下发，避免设置与当前会话漂移。
#[tauri::command]
pub async fn save_codec_selection_pref(
    pref: String,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<String, String> {
    set_session_codec_pref(pref, app, state).await
}

/// IPC 命令：无会话持久化默认连接路由模式（`"auto"` / `"p2p_only"` / `"tcp_relay"`），
/// 不要求当前存在活动会话，且若存在活动会话不强制断连（下次连接生效）。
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
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<String, String> {
    let mode = if force_relay {
        ConnectionMode::TcpRelay
    } else {
        ConnectionMode::Auto
    };
    set_session_connection_mode(mode.as_str().to_string(), app, state).await
}

/// IPC 命令：在当前活动会话中动态切换观看模式（只读禁止本地输入注入），并向主窗推送状态快照。
#[tauri::command]
pub async fn set_session_watch_only(
    enabled: bool,
    app: AppHandle,
) -> Result<ActiveSessionInfo, String> {
    {
        let state = app.state::<AppState>();
        state.require_unlocked()?;
        state.require_authenticated()?;
        if enabled {
            // 切入观看模式前先停用系统快捷键拦截器并释放已按住键鼠（此时 watch_only 仍为 false），
            // 避免释放事件被 watch_only 门控吞掉导致被控端卡键，切入后仍保持严格零注入（T21 U9）。
            stop_shortcut_tap_runtime(&state);
            state.release_active_inputs();
        }
    }
    let (info, tools_to_detach, restore_req) = {
        let state = app.state::<AppState>();
        let mut slot = state.session.lock().unwrap_or_else(|e| e.into_inner());
        let Some(active) = slot.as_mut().filter(|a| !a.disconnecting) else {
            return Err("当前无活动远控会话".to_string());
        };
        if enabled && !active.watch_only {
            state.release_active_inputs();
        }
        active.watch_only = enabled;
        active.handle.set_watch_only(enabled);
        state.dock_proxies.set_watch_only(enabled);
        state.set_active_input_watch_only(active.id, enabled);
        let tools_to_detach = enabled.then(|| active.handle.tools());
        let restore_req = if !enabled && active.meta.connected && !active.portmaps_restored {
            active.portmaps_restored = true;
            let raw_key = if !active.meta.device_key.trim().is_empty() {
                active.meta.device_key.trim()
            } else {
                active.meta.target.trim()
            };
            (!raw_key.is_empty()).then(|| (active.id, raw_key.to_string()))
        } else {
            None
        };
        let active_info = active.info();
        *state
            .last_session_params
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some((enabled, active.meta.clone()));
        (active_info, tools_to_detach, restore_req)
    };
    if let Some(tools) = tools_to_detach {
        let _ = tools.detach_all_terminals();
    }
    if let Some((sid, restore_key)) = restore_req {
        let app_handle = app.clone();
        let _ = std::thread::Builder::new()
            .name("rc-portmap-restore".to_string())
            .spawn(move || {
                let st = app_handle.state::<AppState>();
                restore_saved_portmaps_for_active_session(&st, sid, &restore_key);
            });
    }
    let app_tap = app.clone();
    let _ = tauri::async_runtime::spawn_blocking(move || {
        let st = app_tap.state::<AppState>();
        let _ = sync_shortcut_tap_runtime(&app_tap, &st);
    })
    .await;
    let _ = app.emit("session://active-state", &info);
    Ok(info)
}

/// IPC 命令：在当前活动会话中动态切换「加密连接 (mTLS)」模式并触发安全握手重建会话。
#[tauri::command]
pub async fn set_session_mtls_mode(
    enabled: bool,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<ActiveSessionInfo, String> {
    state.require_unlocked()?;
    state.require_authenticated()?;
    let (watch_only, mut meta) = {
        let slot = state.session.lock().unwrap_or_else(|e| e.into_inner());
        let Some(active) = slot.as_ref().filter(|a| !a.disconnecting) else {
            return Err("当前无活动远控会话".to_string());
        };
        (active.watch_only, active.meta.clone())
    };
    if meta.target.trim().is_empty() {
        return Err("当前会话缺少连接目标，无法切换加密连接模式".to_string());
    }

    let parsed = model::parse_connect_input(&meta.target)?;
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
                return Err("当前直连会话未绑定 9 位设备码，无法在强制中转模式下重建".to_string());
            }
        }
    } else {
        parsed
    };

    // 若开启 mTLS 但本机证书或 Root CA 缺失，在断开旧会话之前提前拦截（零静默降级；在阻塞池读取证书避免阻塞 Tokio 工作线程）。
    if enabled {
        let app_mtls = app.clone();
        let relay_target_for_check = meta.relay_target_id.clone();
        let has_mtls = tauri::async_runtime::spawn_blocking(move || {
            let st_mtls = app_mtls.state::<AppState>();
            build_session_mtls_bundle(&st_mtls, relay_target_for_check, None).is_some()
        })
        .await
        .map_err(|e| format!("校验设备证书任务异常：{e}"))?;
        if !has_mtls {
            return Err(
                "已开启加密连接 (mTLS)，但本机设备证书或服务器 Root CA 未就绪，请先在「设置 → 安全」续签设备证书".to_string(),
            );
        }
    }

    let my_epoch = state.session_open_epoch.fetch_add(1, Ordering::AcqRel) + 1;
    cancel_auto_reconnect(&state);
    state.clear_terminal_error();
    let prefs_snap = state
        .prefs
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    meta.fps = prefs_snap.fps.max(1);
    meta.bitrate_bps = resolve_session_initial_bitrate_bps(None, &prefs_snap);
    meta.encrypt_connection = enabled;
    meta.phase = "connecting".to_string();
    meta.mtls_active = false;
    meta.peer_cert_fingerprint = None;
    meta.connected = false;
    meta.transport = None;
    meta.tool_permissions = state::ToolPermissionsSnapshot::default();
    save_last_session_params(&state, watch_only, meta.clone());
    let _connecting_guard = ConnectingEpochGuard::begin(&state, my_epoch);

    let previous = {
        let mut slot = state.session.lock().unwrap_or_else(|e| e.into_inner());
        state.clear_active_input();
        state::clear_session_snapshot_locked(&state.last_session_update);
        *state.host_version.lock().unwrap_or_else(|e| e.into_inner()) = None;
        slot.take()
    };
    if let Some(old) = previous {
        let _ = old.handle.tools().detach_all_terminals();
        let _ = app.emit("portmap://update", &Vec::<PortMapRuleSnapshot>::new());
        teardown_session_and_wait(&app, old).await;
    }
    let _ = app.emit(
        "session://active-state",
        &ActiveSessionInfo::connecting_from_meta(watch_only, &meta),
    );
    let _ = app.emit(
        "session://update",
        &SessionUpdate::Connecting {
            phase: rc_ui::session_bridge::ConnectPhase::Connecting,
            watch_only,
        },
    );

    let (connect_addr, relay_grant) = match resolve_endpoint_and_grant(
        &state,
        effective_target,
        meta.force_relay,
        false,
        Some(my_epoch),
    )
    .await
    {
        Ok(res) => res,
        Err(err) => {
            state.clear_connecting_epoch(my_epoch);
            if state.session_open_epoch.load(Ordering::Acquire) == my_epoch {
                let ended = session_ended_with_error(err.clone(), false);
                let ui_err = match &ended {
                    SessionUpdate::Ended { ui_error, .. } => ui_error.clone(),
                    _ => None,
                };
                state.record_terminal_error_with_ui_if_epoch(my_epoch, err.clone(), ui_err);
                let _ = app.emit("session://active-state", &ActiveSessionInfo::inactive());
                let _ = app.emit("session://update", &ended);
            }
            return Err(err);
        }
    };
    if state.session_open_epoch.load(Ordering::Acquire) != my_epoch {
        return Err("会话状态已变更，请重试".to_string());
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
            enabled,
        )
    })
    .await
    .map_err(|e| format!("准备会话安全配置异常：{e}"))
    .and_then(|res| res);
    let security = match sec_res {
        Ok(sec) => sec,
        Err(err) => {
            state.clear_connecting_epoch(my_epoch);
            if state.session_open_epoch.load(Ordering::Acquire) == my_epoch {
                let ended = session_ended_with_error(err.clone(), false);
                let ui_err = match &ended {
                    SessionUpdate::Ended { ui_error, .. } => ui_error.clone(),
                    _ => None,
                };
                state.record_terminal_error_with_ui_if_epoch(my_epoch, err.clone(), ui_err);
                let _ = app.emit("session://active-state", &ActiveSessionInfo::inactive());
                let _ = app.emit("session://update", &ended);
            }
            return Err(err);
        }
    };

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
    let (still_refinement_enabled, codec_selection_pref) = {
        let prefs = state.prefs.lock().unwrap_or_else(|e| e.into_inner());
        (
            prefs.still_refinement_enabled,
            prefs.codec_selection_pref.sanitize_user_pref(),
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
        audio_enabled: if meta.tools_only {
            false
        } else {
            meta.audio_enabled
        },
        still_refinement_enabled,
        codec_selection_pref,
        relay_grant,
        force_relay: meta.force_relay,
        connection_mode: meta.connection_mode,
        tools_only: meta.tools_only,
        encrypt_connection: enabled,
        mtls_config: security.mtls_config,
        owner_grant: security.owner_grant,
        owner_signer: security.owner_signer,
        lan_direct_addr: security.lan_direct_addr,
        lan_direct_addrs: security.lan_direct_addrs,
        signal_client,
        target_device_id: meta.relay_target_id.clone(),
        self_device_id,
        self_device_name,
        self_os,
    };

    activate_session_with_cfg(&app, &state, my_epoch, ui_cfg, watch_only, meta, None)?;
    Ok(state.active_session_info())
}

/// 纯状态读取 S1 窗口初始化所需的会话快照与被控端锁屏状态（便于离线单测）。
///
/// 当活动会话快照为空且无正在运行的未断开会话时，按优先级回退补发：
/// 1) 当前代次正在自动重连 → `SessionUpdate::Reconnecting`；
/// 2) 当前代次正在信令/安全协商 → `SessionUpdate::Connecting`；
/// 3) 当前代次存在不可恢复终态错误 → `SessionUpdate::Ended { recoverable: false }`。
pub(crate) fn resolve_session_snapshot_with_aux(
    state: &AppState,
) -> (Option<SessionUpdate>, state::CachedSessionAuxUpdates) {
    let (snap, aux) =
        state::current_session_snapshot_and_aux(&state.session, &state.last_session_update);
    if snap.is_some() {
        return (snap, aux);
    }
    let has_live_session = {
        let slot = state.session.lock().unwrap_or_else(|e| e.into_inner());
        slot.as_ref().is_some_and(|a| !a.disconnecting)
    };
    if has_live_session {
        return (None, aux);
    }
    let cur_epoch = state.session_open_epoch.load(Ordering::Acquire);
    if state.is_auto_reconnect_active() {
        let (attempt, reason) = state.current_auto_reconnect_status(AUTO_RECONNECT_MAX_ATTEMPTS);
        return (
            Some(SessionUpdate::Reconnecting {
                attempt,
                max_attempts: AUTO_RECONNECT_MAX_ATTEMPTS,
                reason,
            }),
            state::CachedSessionAuxUpdates::default(),
        );
    }
    if state.is_connecting_current_epoch() {
        let watch_only = state
            .last_session_params
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|(w, _)| *w)
            .unwrap_or(false);
        return (
            Some(SessionUpdate::Connecting {
                phase: rc_ui::session_bridge::ConnectPhase::Connecting,
                watch_only,
            }),
            state::CachedSessionAuxUpdates::default(),
        );
    }
    if let Some((err_epoch, reason, stored_ui_error)) = state
        .last_terminal_error
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
    {
        if err_epoch == cur_epoch {
            let ui_error =
                stored_ui_error.or_else(|| Some(classify_macos_session_or_signal_error(&reason)));
            return (
                Some(SessionUpdate::Ended {
                    reason,
                    recoverable: false,
                    ui_error,
                }),
                state::CachedSessionAuxUpdates::default(),
            );
        }
    }
    (None, aux)
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn resolve_session_snapshot(
    state: &AppState,
) -> (Option<SessionUpdate>, Option<(bool, bool)>) {
    let (snap, aux) = resolve_session_snapshot_with_aux(state);
    (snap, aux.screen_state)
}

/// 判定晚挂载 S1 窗口拉取 `session_snapshot` 时，是否需要先于 `aux` 辅助状态发射主生命周期快照，
/// 确保前端先切入 `connecting` / `active` 主态后再接收 `network_diagnostics` / `display_config` 等辅助事件。
pub(crate) fn should_emit_snap_before_aux(
    snap: Option<&SessionUpdate>,
    aux: &state::CachedSessionAuxUpdates,
) -> bool {
    aux.has_any_replayable()
        && matches!(
            snap,
            Some(SessionUpdate::Connecting { .. } | SessionUpdate::Negotiated { .. })
        )
}

/// IPC 命令：拉取最近一次会话状态快照（Review M8 + U-H2 / U-H3 + M1：
/// 在单次 `session` 锁内校验 `!disconnecting` 与匹配 `sid`，同时原子取出缓存的辅助会话状态；
/// 若存在待重放辅助状态且主快照为 `Connecting`/`Negotiated`，先发射主生命周期快照再依次重放
/// `Negotiated`（不重复）、`DisplayConfig`（含 `client_supports_av1`）、`NetworkDiagnostics`、
/// 外设/隐私/静音/显示器/光标状态及锁屏/工具权限；
/// 若当前无活动会话但处于重连中 / 协商中 / 当前代次终态失败，则补发对应状态避免 S1 永久转圈）。
#[tauri::command]
pub fn session_snapshot(app: AppHandle, state: State<'_, AppState>) -> Option<SessionUpdate> {
    let (snap, aux) = resolve_session_snapshot_with_aux(&state);
    if should_emit_snap_before_aux(snap.as_ref(), &aux) {
        if let Some(ref primary) = snap {
            let _ = app.emit_to("session", "session://update", primary);
        }
    }
    if let Some(ref neg) = aux.negotiated {
        if !matches!(snap, Some(SessionUpdate::Negotiated { .. })) {
            let _ = app.emit_to("session", "session://update", neg);
        }
    }
    if let Some(ref dc) = aux.display_config {
        let payload = crate::main_app::serialize_session_update_for_ui(
            dc,
            crate::main_app::local_client_supports_hardware_av1_decode(),
        );
        let _ = app.emit_to("session", "session://update", &payload);
    }
    for cached in [
        aux.network_diagnostics.as_ref(),
        aux.privacy_state.as_ref(),
        aux.host_mute_state.as_ref(),
        aux.mouse_mode_state.as_ref(),
        aux.displays_state.as_ref(),
        aux.cursor_shape_state.as_ref(),
    ]
    .into_iter()
    .flatten()
    {
        let _ = app.emit_to("session", "session://update", cached);
    }
    if let Some((locked, capture_suspended)) = aux.screen_state {
        let _ = app.emit_to(
            "session",
            "session://update",
            &SessionUpdate::HostScreenState {
                locked,
                capture_suspended,
            },
        );
    }
    let active_perms = {
        let slot = state.session.lock().unwrap_or_else(|e| e.into_inner());
        slot.as_ref()
            .filter(|a| !a.disconnecting)
            .map(|a| a.meta.tool_permissions)
    };
    if let Some(perms) = active_perms {
        if !perms.allow_file_transfer || !perms.allow_terminal || !perms.allow_port_map {
            let _ = app.emit_to(
                "session",
                "session://update",
                &SessionUpdate::ToolPermissionsUpdated(rc_session::ToolPermissions {
                    allow_file_transfer: perms.allow_file_transfer,
                    allow_terminal: perms.allow_terminal,
                    allow_port_map: perms.allow_port_map,
                }),
            );
        }
    }
    snap
}

/// `SessionCommand::Disconnect` 原子前置状态收敛结果（便于离线单测）。
pub(super) enum DisconnectCommandOutcome {
    /// 槽位为空（例如处于自动重连退避期或信令协商等待期），需立即广播 `inactive` + `Ended`。
    EmptySlot,
    /// 槽位中会话已在断开中（幂等忽略）。
    AlreadyDisconnecting,
    /// 已向无图层的活动会话发送 `Disconnect`。
    SentNow,
    /// 活动会话持有 Metal 图层租约，需先在主线程摘除再按 `sid` 发送 `Disconnect`；
    /// 第 3 个字段标记是否在断开时请求锁定被控端屏幕（观看模式恒为 `false`）。
    NeedsMainThreadDetach(u64, rc_ui::session_bridge::LayerLease, bool),
}

pub(super) fn prepare_disconnect_command(
    state: &AppState,
    lock_on_exit: bool,
) -> DisconnectCommandOutcome {
    let mut slot = state.session.lock().unwrap_or_else(|e| e.into_inner());
    let _new_epoch = state.session_open_epoch.fetch_add(1, Ordering::AcqRel) + 1;
    state.connecting_epoch.store(0, Ordering::Release);
    state.clear_terminal_error();
    cancel_auto_reconnect(state);

    let Some(active) = slot.as_mut() else {
        state::clear_session_snapshot_locked(&state.last_session_update);
        return DisconnectCommandOutcome::EmptySlot;
    };
    if active.disconnecting {
        return DisconnectCommandOutcome::AlreadyDisconnecting;
    }
    active.disconnecting = true;
    let should_lock = lock_on_exit && !active.watch_only;
    if let Some(lease) = active.layer_state.take_lease() {
        DisconnectCommandOutcome::NeedsMainThreadDetach(active.id, lease, should_lock)
    } else {
        if should_lock {
            active.handle.request_lock_on_disconnect();
        }
        active.handle.send(SessionCommand::Disconnect);
        DisconnectCommandOutcome::SentNow
    }
}

/// 兼容 `{ "type": "..." }`（规范）与 `{ "kind": "..." }`（历史别名）的会话控制命令反序列化包装。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionCommandArg(pub SessionCommand);

impl<'de> serde::Deserialize<'de> for SessionCommandArg {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let mut val = serde_json::Value::deserialize(deserializer)?;
        if let Some(obj) = val.as_object_mut() {
            // L5：若 `"type"` 缺失或为 `null`，回退采用 `"kind"` 作为标签字段。
            if !obj.get("type").is_some_and(|v| !v.is_null()) {
                if let Some(kind) = obj.remove("kind") {
                    obj.insert("type".to_string(), kind);
                }
            }
        }
        serde_json::from_value(val)
            .map(SessionCommandArg)
            .map_err(serde::de::Error::custom)
    }
}

/// 将非 `Disconnect` 控制命令转发给活动会话并同步 `active.meta` 与 `last_session_params`（便于离线单测）。
pub(super) fn forward_session_command_inner(
    state: &AppState,
    cmd: SessionCommand,
) -> Result<Option<ActiveSessionInfo>, String> {
    let mut emit_active_state_info: Option<ActiveSessionInfo> = None;
    let (watch_only, next_meta) = {
        let mut slot = state.session.lock().unwrap_or_else(|e| e.into_inner());
        let Some(active) = slot.as_mut().filter(|a| !a.disconnecting) else {
            return Err("当前无活动远控会话".to_string());
        };
        if matches!(cmd, SessionCommand::LockRemoteScreen) && active.watch_only {
            return Err("观看模式下不可锁定被控端屏幕".to_string());
        }
        let mut meta_changed = false;
        let mut info_changed = false;
        match &cmd {
            SessionCommand::SetBitrate { bps } => {
                if active.meta.bitrate_bps != *bps {
                    active.meta.bitrate_bps = *bps;
                    meta_changed = true;
                }
            }
            SessionCommand::SetStreamParams { width, height, fps } => {
                if *width > 0 {
                    active.meta.width = *width;
                }
                if *height > 0 {
                    active.meta.height = *height;
                }
                if *fps > 0 {
                    active.meta.fps = *fps;
                }
                meta_changed = true;
            }
            SessionCommand::SetAudioMuted { muted } => {
                let next_audio_enabled = !*muted;
                if active.meta.audio_enabled != next_audio_enabled {
                    active.meta.audio_enabled = next_audio_enabled;
                    meta_changed = true;
                    info_changed = true;
                }
            }
            SessionCommand::SetClipboardEnabled { enabled }
                if active.meta.clipboard_enabled != *enabled =>
            {
                active.meta.clipboard_enabled = *enabled;
                meta_changed = true;
                info_changed = true;
            }
            _ => {}
        }
        let watch_only = active.watch_only;
        let next_meta = meta_changed.then(|| active.meta.clone());
        if info_changed {
            emit_active_state_info = Some(active.info());
        }
        if let SessionCommand::SetStillRefinementEnabled { enabled } = cmd {
            active.handle.set_still_refinement_enabled(enabled);
        } else {
            active.handle.send(cmd);
        }
        (watch_only, next_meta)
    };
    if let Some(meta) = next_meta {
        save_last_session_params(state, watch_only, meta);
    }
    Ok(emit_active_state_info)
}

/// IPC 命令：转发低频控制命令（`Disconnect` / `SetBitrate` / `StageRect` /
/// `SetClipboardEnabled` / `SetAudioMuted` / `LockRemoteScreen`）。
///
/// 收到 `Disconnect` 时先在主线程摘除已挂载的 `CAMetalLayer`，再发送 `Disconnect`
/// 让会话线程走 `Bye` 优雅收尾并经轮询器推送 `Ended`（T21 U10 / 坑 2）。
#[tauri::command]
pub fn session_command(
    cmd: SessionCommandArg,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<(), String> {
    state.require_unlocked()?;
    state.require_authenticated()?;
    let cmd = cmd.0;
    match cmd {
        SessionCommand::Disconnect => {
            stop_shortcut_tap_runtime(&state);
            let lock_on_exit = state
                .prefs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .lock_on_exit;
            match prepare_disconnect_command(&state, lock_on_exit) {
                DisconnectCommandOutcome::EmptySlot => {
                    crate::window_mode::on_session_ended_terminal(&app, &state);
                    let _ = app.emit("session://active-state", &ActiveSessionInfo::inactive());
                    let _ = app.emit(
                        "session://update",
                        &session_ended_user_cancelled("已主动断开远控会话"),
                    );
                }
                DisconnectCommandOutcome::NeedsMainThreadDetach(sid, lease, should_lock) => {
                    let app_clone = app.clone();
                    let _ = app.run_on_main_thread(move || {
                        metal_attach::detach_leased_layer(&lease);
                        let st = app_clone.state::<AppState>();
                        let _ = state::finish_disconnect_on_main_thread(&st.session, sid, |h| {
                            if should_lock {
                                h.request_lock_on_disconnect();
                            }
                            h.send(SessionCommand::Disconnect);
                        });
                        drop(lease);
                    });
                }
                DisconnectCommandOutcome::SentNow
                | DisconnectCommandOutcome::AlreadyDisconnecting => {}
            }
        }
        other => {
            if let Some(info) = forward_session_command_inner(&state, other)? {
                let _ = app.emit("session://active-state", &info);
            }
        }
    }
    Ok(())
}

/// IPC 命令：WebView DOM 输入事件 → `input_bridge` 映射 → `SessionHandle::send_input`。
///
/// 未收录键码静默丢弃并计数；观看模式（`watch_only`）或无活动会话时静默忽略（T21 U9）。
#[tauri::command]
pub fn send_input_event(ev: WebInputEvent, state: State<'_, AppState>) -> Result<(), String> {
    state.send_input_fast(&ev)
}

/// IPC 命令：前端 `ResizeObserver` 上报 stage 矩形（CSS 像素）。
///
/// Rust 侧乘以 `window.scale_factor()` 换算物理像素（T21 坑 3），按协商视频宽高比计算等比居中
/// 视口后转发 `StageRect` 命令，并在 `CAMetalLayer` 已挂载时经主线程调用
/// `metal_attach::sync_layer_frame`（T21 坑 2）。
#[tauri::command]
pub fn stage_rect(
    rect: StageRectMsg,
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
) {
    let scale = window.scale_factor().unwrap_or(1.0);
    let frame = css_rect_to_physical_frame(rect, scale);

    let sync_target =
        state::prepare_stage_rect_capped(&state.session, frame, |handle, cap_w, cap_h| {
            if cap_w > 0 && cap_h > 0 {
                handle.send(SessionCommand::StageRect {
                    width: cap_w,
                    height: cap_h,
                });
            }
        });

    if let Some((sid, lease, effective_frame)) = sync_target {
        let app_clone = app.clone();
        let _ = app.run_on_main_thread(move || {
            let st = app_clone.state::<AppState>();
            if state::should_sync_layer_on_main_thread(&st.session, sid, &lease) {
                let _ = metal_attach::sync_leased_layer_frame(&lease, effective_frame);
            }
            drop(lease);
        });
    }
}

/// IPC 命令：W4 添加端口映射表单校验（`model` 三函数的 IPC 壳）。
#[tauri::command]
pub fn validate_map_form(form: MapForm) -> MapFormErrors {
    let name = model::validate_map_name(&form.name).err();
    let local_port = model::validate_port(&form.local_port).err();
    let target_addr = model::validate_target_addr(&form.target_addr).err();
    let target_port = model::validate_port(&form.target_port).err();
    let valid =
        name.is_none() && local_port.is_none() && target_addr.is_none() && target_port.is_none();
    MapFormErrors {
        name,
        local_port,
        target_addr,
        target_port,
        valid,
    }
}

/// IPC 命令：写入系统剪贴板（P2「复制并分享」，经 `tauri-plugin-clipboard-manager`）。
#[tauri::command]
pub fn copy_text(text: String, app: AppHandle) -> Result<(), String> {
    app.clipboard().write_text(text).map_err(|e| e.to_string())
}
