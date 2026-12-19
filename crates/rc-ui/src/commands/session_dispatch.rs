//! 会话快照补发、低频控制命令派发、高频输入快路径与 Metal 舞台矩形同步 IPC 命令。
//!
//! 从 `session_modes.rs` 拆出以遵守单文件 1200 行上限，所有命令均按多会话 `sid` 权威路由，
//! 严禁全局 `app.emit("session://update", ...)` 造成跨窗串台。

use std::sync::atomic::Ordering;

use rc_input::InputEvent;
use rc_ui::input_bridge;
use rc_ui::metal_attach::{self, Frame};
use rc_ui::model;
use rc_ui::session_bridge::{SessionCommand, SessionUpdate};
use tauri::{AppHandle, Emitter, Manager, State, WebviewWindow};
use tauri_plugin_clipboard_manager::ClipboardExt;

use crate::main_app::emit_router;
use crate::state::{self, ActiveSessionInfo, AppState};
use crate::window::labels::{parse_session_window_sid_fast, resolve_command_session_id};

use super::error::{classify_macos_session_or_signal_error, session_ended_user_cancelled};
use super::network_reconnect::AUTO_RECONNECT_MAX_ATTEMPTS;
use super::session::{cancel_entry_auto_reconnect, spawn_sync_shortcut_tap};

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
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn map_web_input_event(ev: &WebInputEvent) -> (Vec<InputEvent>, bool) {
    map_web_input_event_for_video(ev, None)
}

/// 按当前协商视频分辨率 `video_size` 将 `WebInputEvent` 映射为 `InputEvent`。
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

/// 纯状态读取指定 `sid` 会话初始化所需的会话快照与缓存辅助状态（便于离线单测）。
pub(crate) fn resolve_session_snapshot_with_aux(
    state: &AppState,
    sid: u64,
) -> (Option<SessionUpdate>, state::CachedSessionAuxUpdates) {
    let Some(entry) = state.get_session_entry(sid) else {
        return (None, state::CachedSessionAuxUpdates::default());
    };
    let (snap, aux) = entry.current_snapshot_and_aux();
    if snap.is_some() {
        return (snap, aux);
    }
    let has_live_session = {
        let slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
        slot.active.as_ref().is_some_and(|a| !a.disconnecting)
    };
    if has_live_session {
        return (None, aux);
    }
    let cur_epoch = entry.open_epoch.load(Ordering::Acquire);
    if entry.is_auto_reconnect_active() {
        let (attempt, reason) = entry.current_auto_reconnect_status(AUTO_RECONNECT_MAX_ATTEMPTS);
        return (
            Some(SessionUpdate::Reconnecting {
                attempt,
                max_attempts: AUTO_RECONNECT_MAX_ATTEMPTS,
                reason,
            }),
            state::CachedSessionAuxUpdates::default(),
        );
    }
    if entry.is_connecting_current_epoch() {
        let watch_only = entry
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .last_session_params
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
    if let Some((err_epoch, reason, stored_ui_error)) = entry
        .state
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .last_terminal_error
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
    sid: u64,
) -> (Option<SessionUpdate>, Option<(bool, bool)>) {
    let (snap, aux) = resolve_session_snapshot_with_aux(state, sid);
    (
        snap,
        aux.screen_state.map(|s| (s.locked, s.capture_suspended)),
    )
}

/// 判定晚挂载 S1 窗口拉取 `session_snapshot` 时，是否需要先于 `aux` 辅助状态发射主生命周期快照。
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

/// IPC 命令：拉取指定 `sid` 会话状态快照并仅向调用窗口定向补发缓存辅助事件（带 `"sessionId"`）。
#[tauri::command]
pub fn session_snapshot(
    session_id: Option<u64>,
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Option<serde_json::Value> {
    let sid = resolve_command_session_id(&window, session_id).ok()?;
    let target_label = window.label();
    let (snap, aux) = resolve_session_snapshot_with_aux(&state, sid);
    let av1_hw = crate::main_app::local_client_supports_hardware_av1_decode();

    if should_emit_snap_before_aux(snap.as_ref(), &aux) {
        if let Some(ref primary) = snap {
            emit_router::emit_session_update_to_window(
                &app,
                target_label,
                sid,
                primary,
                Some(av1_hw),
            );
        }
    }
    if let Some(ref neg) = aux.negotiated {
        if !matches!(snap, Some(SessionUpdate::Negotiated { .. })) {
            emit_router::emit_session_update_to_window(&app, target_label, sid, neg, Some(av1_hw));
        }
    }
    if let Some(ref dc) = aux.display_config {
        emit_router::emit_session_update_to_window(&app, target_label, sid, dc, Some(av1_hw));
    }
    if let Some(ref cc) = aux.codec_choice_state {
        emit_router::emit_session_update_to_window(&app, target_label, sid, cc, Some(av1_hw));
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
        emit_router::emit_session_update_to_window(&app, target_label, sid, cached, Some(av1_hw));
    }
    if let Some(screen) = aux.screen_state {
        emit_router::emit_session_update_to_window(
            &app,
            target_label,
            sid,
            &SessionUpdate::HostScreenState {
                locked: screen.locked,
                capture_suspended: screen.capture_suspended,
                login_window: screen.login_window,
                username: screen.username,
                supports_desktop_unlock: screen.supports_desktop_unlock,
                no_display_output: screen.no_display_output,
                no_display_hint: screen.no_display_hint,
            },
            Some(av1_hw),
        );
    }
    let active_perms = state.get_session_entry(sid).and_then(|entry| {
        let slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
        slot.active
            .as_ref()
            .filter(|a| !a.disconnecting)
            .map(|a| a.meta.tool_permissions)
    });
    if let Some(perms) = active_perms {
        if !perms.allow_file_transfer || !perms.allow_terminal || !perms.allow_port_map {
            emit_router::emit_session_update_to_window(
                &app,
                target_label,
                sid,
                &SessionUpdate::ToolPermissionsUpdated(rc_session::ToolPermissions {
                    allow_file_transfer: perms.allow_file_transfer,
                    allow_terminal: perms.allow_terminal,
                    allow_port_map: perms.allow_port_map,
                }),
                Some(av1_hw),
            );
        }
    }
    snap.as_ref()
        .map(|s| emit_router::serialize_scoped_session_update(s, sid, Some(av1_hw)))
}

/// `SessionCommand::Disconnect` 原子前置状态收敛结果（绑定 `(sid, handle_gen)` 防 ABA，P0-5）。
pub(super) enum DisconnectCommandOutcome {
    /// 槽位为空（例如处于自动重连退避期或信令协商等待期），需立即广播 `inactive` + `Ended`；携带 `(entry, new_epoch, claim_seq)` 供安全回收。
    EmptySlot(Option<(std::sync::Arc<state::SessionEntry>, u64, u64)>),
    /// 槽位中会话已在断开中（幂等忽略）。
    AlreadyDisconnecting,
    /// 已向无图层的活动会话发送 `Disconnect`。
    SentNow,
    /// 活动会话持有 Metal 图层租约，需先在主线程摘除再按 `(sid, handle_gen)` 发送 `Disconnect`。
    NeedsMainThreadDetach(u64, u64, rc_ui::session_bridge::LayerLease, bool),
}

pub(super) fn prepare_disconnect_command(
    state: &AppState,
    sid: u64,
    lock_on_exit: bool,
) -> DisconnectCommandOutcome {
    let Some(entry) = state.get_session_entry(sid) else {
        return DisconnectCommandOutcome::EmptySlot(None);
    };
    let outcome = {
        let mut slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
        let new_epoch = entry.open_epoch.fetch_add(1, Ordering::AcqRel) + 1;
        let claim_seq = entry.claim_seq.load(Ordering::Acquire);
        entry.connecting_epoch.store(0, Ordering::Release);
        slot.last_terminal_error = None;
        entry.cancel_auto_reconnect();

        let Some(active) = slot.active.as_mut() else {
            slot.last_session_update = None;
            return DisconnectCommandOutcome::EmptySlot(Some((
                std::sync::Arc::clone(&entry),
                new_epoch,
                claim_seq,
            )));
        };
        if active.disconnecting {
            return DisconnectCommandOutcome::AlreadyDisconnecting;
        }
        active.disconnecting = true;
        let should_lock = lock_on_exit && !active.watch_only;
        if let Some(lease) = active.layer_state.take_lease() {
            DisconnectCommandOutcome::NeedsMainThreadDetach(
                active.id,
                active.handle_gen,
                lease,
                should_lock,
            )
        } else {
            if should_lock {
                active.handle.request_lock_on_disconnect();
            }
            active.handle.send(SessionCommand::Disconnect);
            DisconnectCommandOutcome::SentNow
        }
    };
    cancel_entry_auto_reconnect(state, &entry);
    outcome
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

/// 将非 `Disconnect` 控制命令转发给指定 `sid` 活动会话并同步 `active.meta` 与 `last_session_params`。
pub(super) fn forward_session_command_inner(
    state: &AppState,
    sid: u64,
    cmd: SessionCommand,
) -> Result<Option<ActiveSessionInfo>, String> {
    let Some(entry) = state.get_session_entry(sid) else {
        return Err("当前无活动远控会话".to_string());
    };
    let is_reprobe = matches!(cmd, SessionCommand::TriggerCodecReprobe);
    let rev_before = if is_reprobe {
        rc_client_core::codec_selector::default_hardware_caps_revision()
    } else {
        0
    };
    let mut emit_active_state_info: Option<ActiveSessionInfo> = None;
    let (watch_only, audio_sync) = {
        let mut slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(active) = slot.active.as_mut().filter(|a| !a.disconnecting) else {
            return Err("当前无活动远控会话".to_string());
        };
        if matches!(cmd, SessionCommand::LockRemoteScreen) && active.watch_only {
            return Err("观看模式下不可锁定被控端屏幕".to_string());
        }
        if matches!(cmd, SessionCommand::LockRemoteScreen) {
            slot.auto_unlock.on_user_locked_remote_screen();
        }
        let Some(active) = slot.active.as_mut().filter(|a| !a.disconnecting) else {
            return Err("当前无活动远控会话".to_string());
        };
        let mut meta_changed = false;
        let mut info_changed = false;
        let mut audio_sync = None;
        match &cmd {
            SessionCommand::SetBitrate { bps } => {
                if active.meta.bitrate_bps != *bps {
                    active.meta.bitrate_bps = *bps;
                    meta_changed = true;
                }
            }
            SessionCommand::SetStreamParams { width, height, fps } => {
                if *width == 0 && *height == 0 && *fps == 0 {
                    return Err("无效的流参数：分辨率与帧率不能同时为 0".to_string());
                }
                if (*width == 0) != (*height == 0) {
                    return Err("无效的流参数：分辨率宽与高必须同时有效".to_string());
                }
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
                audio_sync = Some((std::sync::Arc::clone(&active.handle), *muted));
            }
            SessionCommand::SetClipboardEnabled { enabled } => {
                let next_user_disabled = !*enabled;
                if active.meta.clipboard_user_disabled != next_user_disabled {
                    active.meta.clipboard_user_disabled = next_user_disabled;
                    meta_changed = true;
                }
                if active.meta.clipboard_enabled != *enabled {
                    active.meta.clipboard_enabled = *enabled;
                    meta_changed = true;
                    info_changed = true;
                }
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
        if let Some(meta) = next_meta {
            slot.last_session_params = Some((watch_only, meta));
        }
        (watch_only, audio_sync)
    };
    if is_reprobe && state.is_service_proxy() {
        notify_host_agent_reload_hardware_caps_async(rev_before);
    }
    if let Some((handle, muted)) = audio_sync {
        crate::window_mode::commands::sync_window_mode_audio_from_desktop_mute(
            state, sid, &handle, watch_only, muted,
        );
    }
    Ok(emit_active_state_info)
}

/// 单飞异步通知后台 `rc-host-agent` 在本机前台重检落盘后重载硬件编解码能力缓存（防并发点击风暴、绝不阻塞 IPC）。
fn notify_host_agent_reload_hardware_caps_async(rev_before: u64) {
    use std::sync::atomic::AtomicBool;
    use std::time::{Duration, Instant};

    static IN_FLIGHT: AtomicBool = AtomicBool::new(false);
    if IN_FLIGHT
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let spawn_res = std::thread::Builder::new()
        .name("rc-reprobe-ipc".to_string())
        .spawn(move || {
            struct ResetGuard;
            impl Drop for ResetGuard {
                fn drop(&mut self) {
                    IN_FLIGHT.store(false, Ordering::Release);
                }
            }
            let _guard = ResetGuard;
            // 阶段 1：等待异步 session_loop 消费 TriggerCodecReprobe 并进入探测（或 revision 已推进）。
            let start_deadline = Instant::now() + Duration::from_millis(600);
            while !rc_client_core::codec_selector::is_default_hardware_caps_probe_in_flight()
                && rc_client_core::codec_selector::default_hardware_caps_revision() == rev_before
                && Instant::now() < start_deadline
            {
                std::thread::sleep(Duration::from_millis(20));
            }
            // 阶段 2：等待前台探测写盘完成（与 Core 20s 租约上限对齐）。
            let probe_deadline = Instant::now() + Duration::from_secs(20);
            while rc_client_core::codec_selector::is_default_hardware_caps_probe_in_flight()
                && Instant::now() < probe_deadline
            {
                std::thread::sleep(Duration::from_millis(100));
            }
            let _ = rc_ui::service_ipc::IpcClient::call(
                &rc_client_core::config_paths::agent_socket_path(),
                &rc_client_core::config_paths::ipc_secret_path(),
                rc_ui::service_ipc::ServiceRequest::ReloadHardwareCaps,
                Duration::from_millis(350),
            );
        });
    if spawn_res.is_err() {
        IN_FLIGHT.store(false, Ordering::Release);
    }
}

/// IPC 命令：转发低频控制命令（`Disconnect` / `SetBitrate` / `StageRect` /
/// `SetClipboardEnabled` / `SetAudioMuted` / `LockRemoteScreen`）。
#[tauri::command]
pub fn session_command(
    cmd: SessionCommandArg,
    session_id: Option<u64>,
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<(), String> {
    state.require_unlocked()?;
    state.require_authenticated()?;
    let sid = resolve_command_session_id(&window, session_id)?;
    let cmd = cmd.0;
    match cmd {
        SessionCommand::Disconnect => {
            super::session_controls::clear_shortcut_tap_focus_if_sid(&state, sid);
            state.release_session_inputs(sid);
            let lock_on_exit = state
                .prefs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .lock_on_exit;
            match prepare_disconnect_command(&state, sid, lock_on_exit) {
                DisconnectCommandOutcome::EmptySlot(slot_info) => {
                    state.clear_active_input_if_sid(sid);
                    let _ = state.clear_focused_session_if_sid(sid);
                    if let Some((entry, new_epoch, claim_seq)) = slot_info {
                        let app_wm = app.clone();
                        tauri::async_runtime::spawn_blocking(move || {
                            let st_wm = app_wm.state::<AppState>();
                            // P1-1：在阻塞池内严格核验 open_epoch 且无新会话激活，避免与并发重连竞态误清，
                            // 并在拆除单应用代理后再尝试回收空槽，杜绝无头代理槽位泄漏。
                            let still_empty = {
                                let slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
                                entry.open_epoch.load(Ordering::Acquire) == new_epoch
                                    && slot.active.is_none()
                            };
                            if !still_empty {
                                return;
                            }
                            crate::window_mode::on_session_ended_terminal(&app_wm, &st_wm, sid);
                            if !crate::window::labels::has_other_windows_for_session(
                                &app_wm, &st_wm, sid, "",
                            ) && st_wm
                                .sessions
                                .write()
                                .unwrap_or_else(|e| e.into_inner())
                                .remove_if_unchanged(sid, &entry, new_epoch, claim_seq)
                                .is_some()
                            {
                                emit_router::emit_active_sessions_snapshot(
                                    &app_wm,
                                    &st_wm,
                                    Some(sid),
                                );
                            }
                        });
                    }
                    emit_router::emit_active_sessions_snapshot(&app, &state, Some(sid));
                    emit_router::emit_session_update(
                        &app,
                        sid,
                        &session_ended_user_cancelled("已主动断开远控会话"),
                        None,
                    );
                }
                DisconnectCommandOutcome::NeedsMainThreadDetach(
                    detach_sid,
                    handle_gen,
                    lease,
                    should_lock,
                ) => {
                    let app_clone = app.clone();
                    let lease = crate::main_app::MainThreadLeaseGuard::new(lease);
                    let _ = app.run_on_main_thread(move || {
                        metal_attach::detach_leased_layer(&lease);
                        let st = app_clone.state::<AppState>();
                        if let Some(entry) = st.get_session_entry(detach_sid) {
                            let _ = entry.finish_disconnect_on_main_thread(handle_gen, |h| {
                                if should_lock {
                                    h.request_lock_on_disconnect();
                                }
                                h.send(SessionCommand::Disconnect);
                            });
                        }
                    });
                }
                DisconnectCommandOutcome::SentNow
                | DisconnectCommandOutcome::AlreadyDisconnecting => {}
            }
            spawn_sync_shortcut_tap(&app);
        }
        other => {
            let is_audio_muted = matches!(other, SessionCommand::SetAudioMuted { .. });
            if forward_session_command_inner(&state, sid, other)?.is_some() {
                emit_router::emit_active_sessions_snapshot(&app, &state, Some(sid));
            }
            if is_audio_muted {
                let snap = state
                    .window_mode
                    .snapshot_incremental_for_session(&state.dock_proxies, sid);
                let _ = app.emit("window-mode://state", &snap);
            }
        }
    }
    Ok(())
}

/// IPC 命令：WebView DOM 输入事件 → 窗口权威 `sid` 零分配解析 → `input_targets.read()` 快路径。
#[tauri::command]
pub fn send_input_event(
    ev: WebInputEvent,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let Some(sid) = parse_session_window_sid_fast(window.label()) else {
        return Ok(());
    };
    state.send_input_fast(sid, &ev)
}

/// IPC 命令：前端 `ResizeObserver` 上报 stage 矩形（CSS 像素），定向同步至本窗口对应的 `CAMetalLayer`。
#[tauri::command]
pub fn stage_rect(
    rect: StageRectMsg,
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
) {
    let Some(sid) = parse_session_window_sid_fast(window.label()) else {
        return;
    };
    let Some(entry) = state.get_session_entry(sid) else {
        return;
    };
    let scale = window.scale_factor().unwrap_or(1.0);
    let css_rect = (rect.x, rect.y, rect.width, rect.height);
    let frame = css_rect_to_physical_frame(rect, scale);

    let sync_target =
        entry.prepare_stage_rect_capped(frame, Some(css_rect), |handle, cap_w, cap_h| {
            if cap_w > 0 && cap_h > 0 {
                handle.send(SessionCommand::StageRect {
                    width: cap_w,
                    height: cap_h,
                });
            }
        });

    if let Some((handle_gen, lease, effective_frame)) = sync_target {
        let app_clone = app.clone();
        let lease = crate::main_app::MainThreadLeaseGuard::new(lease);
        let _ = app.run_on_main_thread(move || {
            let st = app_clone.state::<AppState>();
            if let Some(entry_main) = st.get_session_entry(sid) {
                if entry_main.should_sync_layer_on_main_thread(handle_gen, &lease) {
                    let _ = metal_attach::sync_leased_layer_frame(&lease, effective_frame);
                }
            }
        });
    }
}

/// 响应 `WindowEvent::ScaleFactorChanged`：按实时 `live_scale` 同步本会话 `drawableSize` 与 `CAMetalLayer.contentsScale`。
pub(crate) fn handle_session_scale_factor_changed(app: &AppHandle, sid: u64, live_scale: f64) {
    let state = app.state::<AppState>();
    let Some(entry) = state.get_session_entry(sid) else {
        return;
    };
    let sync_target = entry.prepare_scale_factor_resync(live_scale, |handle, cap_w, cap_h| {
        if cap_w > 0 && cap_h > 0 {
            handle.send(SessionCommand::StageRect {
                width: cap_w,
                height: cap_h,
            });
        }
    });
    if let Some((handle_gen, lease, effective_frame)) = sync_target {
        let app_clone = app.clone();
        let lease = crate::main_app::MainThreadLeaseGuard::new(lease);
        let _ = app.run_on_main_thread(move || {
            let st = app_clone.state::<AppState>();
            if let Some(entry_main) = st.get_session_entry(sid) {
                if entry_main.should_sync_layer_on_main_thread(handle_gen, &lease) {
                    let _ = metal_attach::sync_leased_layer_frame(&lease, effective_frame);
                }
            }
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
