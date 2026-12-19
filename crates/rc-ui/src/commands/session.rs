//! 远控会话生命周期、多设备并发建连（1-to-N）与会话摘除 IPC 命令。

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use rc_ui::app_prefs::{self, AppPrefs, ConnectionMode};
use rc_ui::metal_attach::{self, Frame};
use rc_ui::model;
use rc_ui::session_bridge::{SessionCommand, SessionHandle, SessionUpdate, UiSessionConfig};
use tauri::{AppHandle, Manager, State, WebviewWindow};

use crate::main_app::emit_router;
use crate::state::{
    self, ActiveSession, ActiveSessionMeta, AppState, DeviceEntry, ReserveSlotOutcome,
    SessionEntry, SessionTargetIdentity,
};
use crate::window;
use crate::window::labels::{
    has_other_windows_for_session, resolve_command_session_id, WindowLabel,
};

use super::error::{
    resolve_target_in_session_failure_action, session_ended_user_cancelled,
    session_ended_with_error, TargetInSessionFailureAction, UiCommandError,
    CODE_SIGNAL_TARGET_IN_SESSION,
};
use super::host::local_controller_identity;
use super::service_lifecycle::show_and_focus_main_window;
use super::session_controls::{
    clear_shortcut_tap_focus_if_sid, reconcile_session_window_clipboard_focus,
    stop_shortcut_tap_runtime,
};
use super::session_routing::{
    effective_target_for_mode, prepare_session_security, resolve_connection_mode_for_target,
    resolve_endpoint_and_grant, resolve_session_target_meta,
};
pub(super) use super::session_teardown::teardown_session_and_wait;
use super::session_teardown::teardown_sessions_parallel_blocking;
pub(crate) use super::session_teardown::{
    spawn_sync_shortcut_tap, teardown_session, teardown_session_blocking,
};

/// `open_session` 默认请求宽度（0 表示采用被控端当前分辨率）。
pub(super) const DEFAULT_SESSION_WIDTH: u32 = 0;

/// `open_session` 默认请求高度（0 表示采用被控端当前分辨率）。
pub(super) const DEFAULT_SESSION_HEIGHT: u32 = 0;

pub(super) use super::session_types::default_true;
pub use super::session_types::{OpenSessionRequest, OpenSessionResult};

fn disconnect_session_inner(
    app: &AppHandle,
    sid: u64,
    lock_override: Option<bool>,
    sync_wait: Option<Duration>,
    expected: Option<(&Arc<SessionEntry>, u64, u64)>,
) -> u64 {
    let state = app.state::<AppState>();
    let lock_pref = state
        .prefs
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .lock_on_exit;
    let should_lock = lock_override.unwrap_or(lock_pref);
    let removed_entry = {
        let mut reg = state.sessions.write().unwrap_or_else(|e| e.into_inner());
        match expected {
            Some((expected_entry, expected_epoch, expected_claim_seq)) => {
                reg.remove_if_unchanged(sid, expected_entry, expected_epoch, expected_claim_seq)
            }
            None => reg.remove(sid),
        }
    };
    let Some(entry) = removed_entry else {
        if expected.is_none() {
            emit_router::emit_active_sessions_snapshot(app, &state, Some(sid));
        }
        return 0;
    };
    let (old, new_epoch) = {
        let mut slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
        let new_epoch = entry.open_epoch.fetch_add(1, Ordering::AcqRel) + 1;
        entry.connecting_epoch.store(0, Ordering::Release);
        entry.cancel_auto_reconnect();
        slot.last_session_update = None;
        slot.last_terminal_error = None;
        slot.host_version = None;
        slot.pending_password_verify = None;
        slot.canceled_auto_unlock_replies = 0;
        slot.orphaned_verify_replies = 0;
        let _ = slot.auto_unlock.on_cancel_auto_unlock();
        (slot.active.take(), new_epoch)
    };
    // 先在 input_targets 仍有效时定向释放本路系统快捷键与常规按压键鼠，再清快路径与焦点。
    clear_shortcut_tap_focus_if_sid(&state, sid);
    state.release_session_inputs(sid);
    state.clear_active_input_if_sid(sid);
    state.clear_focused_session_if_sid(sid);
    state.clear_proxy_clipboard_focus_if_sid(sid);
    entry.clipboard_outbound_gate.set_allowed(false);
    if let Some(session) = old {
        if should_lock && !session.watch_only {
            session.handle.request_lock_on_disconnect();
        }
        let _ = session.handle.tools().detach_all_terminals();
        emit_router::emit_portmap_update(app, sid, &[]);
        emit_router::emit_session_update(
            app,
            sid,
            &session_ended_user_cancelled("已主动断开远控会话"),
            None,
        );
        if let Some(wait) = sync_wait {
            teardown_session_blocking(app, session, wait);
        } else {
            teardown_session(app, session);
        }
    }
    crate::window_mode::on_session_ended_terminal(app, &state, sid);
    spawn_sync_shortcut_tap(app);
    emit_router::emit_active_sessions_snapshot(app, &state, Some(sid));
    new_epoch
}

/// 断开并回收指定 `sid` 的远控会话；返回递增后的 `entry.open_epoch`。
pub(crate) fn disconnect_session_with_lock(
    app: &AppHandle,
    sid: u64,
    lock_override: Option<bool>,
) -> u64 {
    disconnect_session_inner(app, sid, lock_override, None, None)
}

/// 仅当注册表槽位仍为同一 `entry` 且 `(open_epoch, claim_seq)` 未变化时断开并回收该会话（防延迟后台任务误杀同 `sid` 新建会话）。
pub(crate) fn disconnect_session_if_unchanged(
    app: &AppHandle,
    entry: &Arc<SessionEntry>,
    expected_epoch: u64,
    expected_claim_seq: u64,
    lock_override: Option<bool>,
) -> u64 {
    disconnect_session_inner(
        app,
        entry.sid,
        lock_override,
        None,
        Some((entry, expected_epoch, expected_claim_seq)),
    )
}

/// 全量断开并回收所有并发远控会话（异步或并行有界等待；供登出 / 切服 / 安全锁定 / `Cmd+Q` / 重启前收口调用）。
fn disconnect_all_sessions_inner(
    app: &AppHandle,
    lock_override: Option<bool>,
    sync_wait: Option<Duration>,
) {
    let state = app.state::<AppState>();
    let lock_pref = state
        .prefs
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .lock_on_exit;
    let should_lock = lock_override.unwrap_or(lock_pref);
    let entries = state
        .sessions
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .drain_all();
    // 全量断开前先停用并释放系统快捷键拦截器与全部会话按压键鼠，避免释放事件因 input_targets/焦点已清空而丢失。
    stop_shortcut_tap_runtime(&state);
    state.release_active_inputs();
    state.clear_all_active_inputs();
    state.set_focused_session(0);

    let mut active_sessions = Vec::new();
    for entry in entries {
        let sid = entry.sid;
        entry.clipboard_outbound_gate.set_allowed(false);
        let old = {
            let mut slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
            let _ = entry.open_epoch.fetch_add(1, Ordering::AcqRel);
            entry.connecting_epoch.store(0, Ordering::Release);
            entry.cancel_auto_reconnect();
            slot.last_session_update = None;
            slot.last_terminal_error = None;
            slot.host_version = None;
            slot.active.take()
        };
        if let Some(session) = old {
            if should_lock && !session.watch_only {
                session.handle.request_lock_on_disconnect();
            }
            let _ = session.handle.tools().detach_all_terminals();
            emit_router::emit_portmap_update(app, sid, &[]);
            emit_router::emit_session_update(
                app,
                sid,
                &session_ended_user_cancelled("已主动断开远控会话"),
                None,
            );
            active_sessions.push(session);
        }
    }

    stop_shortcut_tap_runtime(&state);
    if let Some(wait) = sync_wait {
        teardown_sessions_parallel_blocking(app, active_sessions, wait);
    } else {
        for session in active_sessions {
            teardown_session(app, session);
        }
    }
    crate::window_mode::on_session_ended_terminal(app, &state, 0);
    emit_router::emit_active_sessions_snapshot(app, &state, None);
}

/// 断开全部并发远控会话（非阻塞，供登出 / 切服 / 客户端安全锁定调用）。
pub(crate) fn disconnect_all_sessions(app: &AppHandle) {
    disconnect_all_sessions_inner(app, None, None);
}

/// 断开全部并发远控会话并并行有界等待 QUIC `Bye` 发出（供 `Cmd+Q` / 托盘退出 / 自更新重启前收口，P2-2）。
pub(crate) fn disconnect_all_sessions_blocking(app: &AppHandle, max_wait: Duration) {
    disconnect_all_sessions_inner(app, None, Some(max_wait));
}

/// IPC 命令：主动断开指定 `session_id` 的远控会话并关闭该会话关联的全部 S1 / W2 / W3 / W4 窗口（异步避开主线程阻塞 Dock 代理回收）。
#[tauri::command]
pub async fn disconnect_session(
    session_id: Option<u64>,
    lock_remote: Option<bool>,
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<(), String> {
    state.require_unlocked()?;
    state.require_authenticated()?;
    let sid = resolve_command_session_id(&window, session_id)?;
    let app_bg = app.clone();
    let _ = tauri::async_runtime::spawn_blocking(move || {
        let _ = disconnect_session_with_lock(&app_bg, sid, lock_remote);
    })
    .await;
    window::close_windows_for_session(&app, sid);
    Ok(())
}

/// 脱离指定 `sid` 会话上已附着的远端终端视图（供 `terminal-{sid}` 窗口销毁事件兜底调用，保持被控端后台 PTY 存活）。
pub(crate) fn detach_terminals_for_session(app: &AppHandle, sid: u64) {
    let state = app.state::<AppState>();
    let Some(entry) = state.get_session_entry(sid) else {
        return;
    };
    let tools = {
        let slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
        slot.active.as_ref().map(|active| active.handle.tools())
    };
    if let Some(tools) = tools {
        let _ = tools.detach_all_terminals();
    }
}

/// IPC 命令：返回 §6.0 mock 设备表（`state.rs` 单一数据源）。
#[tauri::command]
pub fn list_devices(state: State<'_, AppState>) -> Result<Vec<DeviceEntry>, String> {
    state.require_authenticated()?;
    Ok(state.devices())
}

/// IPC 命令：校验连接目标（`model::parse_connect_target` 的 IPC 壳）。
#[tauri::command]
pub fn parse_connect_target(target: String) -> Result<String, String> {
    model::parse_connect_target(&target).map(|addr| addr.to_string())
}

pub(crate) use super::session_teardown::preallocate_metal_layer_for_session;

/// 读取用于桌面升级的文字锐化偏好快照 `(still_refinement_enabled, still_refinement_user_override)`，
/// 须在获取 `entry.state` 锁之前调用以维持全局锁序。
pub(crate) fn still_refinement_pref_snapshot(state: &AppState) -> (bool, bool) {
    let p = state.prefs.lock().unwrap_or_else(|e| e.into_inner());
    (p.still_refinement_enabled, p.still_refinement_user_override)
}

/// 结合偏好快照与活跃会话当前码率计算升级桌面时应下发的文字锐化开关，
/// 避免此前已切至 `>= 30 Mbps` 的自动会话从窗口模式恢复桌面时出现 `false -> true -> false` 瞬态抖动。
pub(crate) fn resolve_still_refinement_for_desktop_upgrade(
    pref_still: bool,
    pref_override: bool,
    active_bitrate_bps: u32,
) -> bool {
    if pref_override {
        pref_still
    } else if active_bitrate_bps > 0 {
        app_prefs::default_still_refinement_for_bitrate(active_bitrate_bps)
    } else {
        pref_still
    }
}

/// 根据 `AppPrefs.still_refinement_enabled` 计算升级桌面会话时应下发的文字锐化同步指令。
///
/// 无条件返回 `Some(SetStillRefinementEnabled { enabled })`（非纯工具态），
/// 避免纯工具态启动时为 `false`、升级前被切换为 `true` 时遗漏正向同步。
#[cfg(test)]
pub(crate) fn still_refinement_command_for_desktop_open(
    state: &AppState,
    tools_only: bool,
) -> Option<SessionCommand> {
    if tools_only {
        return None;
    }
    let enabled = state
        .prefs
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .still_refinement_enabled;
    Some(SessionCommand::SetStillRefinementEnabled { enabled })
}

/// 解析新开/重连会话的初始请求码率（bps）。
pub(super) fn resolve_session_initial_bitrate_bps(cfg_bps: Option<u32>, prefs: &AppPrefs) -> u32 {
    if let Some(bps) = cfg_bps {
        return bps.max(1);
    }
    if prefs
        .bitrate_preset
        .trim()
        .eq_ignore_ascii_case(app_prefs::DEFAULT_BITRATE_PRESET)
    {
        app_prefs::DEFAULT_BITRATE_BPS
    } else {
        prefs.bitrate_bps.max(1)
    }
}

/// 激活并挂载指定 `entry` 槽位上的底层 `SessionHandle`（贯穿首连、自动重连与路由/mTLS 切换）。
#[allow(clippy::too_many_arguments)]
pub(super) async fn activate_session_with_cfg(
    app: &AppHandle,
    state: &AppState,
    entry: &Arc<SessionEntry>,
    my_epoch: u64,
    mut ui_cfg: UiSessionConfig,
    watch_only: bool,
    meta: ActiveSessionMeta,
    preallocated_override: Option<Option<metal_attach::MainThreadMetalLayer>>,
) -> Result<(), String> {
    state.require_authenticated()?;
    if entry.open_epoch.load(Ordering::Acquire) != my_epoch {
        return Ok(());
    }
    let sid = entry.sid;
    // 确保每路并发会话均绑定槽位级单消费者出站剪贴板焦点门控。
    if ui_cfg.clipboard_outbound_gate.is_none() {
        ui_cfg.clipboard_outbound_gate = Some(Arc::clone(&entry.clipboard_outbound_gate));
    }

    // 锁顺序约定：在获取 `sessions` / `entry.state` 锁之前读取 `state.prefs`。
    let (pref_lock_on_exit, pref_restore_audio, pref_privacy_preset, pref_window_display_scheme) = {
        let p = state.prefs.lock().unwrap_or_else(|e| e.into_inner());
        ui_cfg.still_refinement_enabled = if p.still_refinement_user_override {
            p.still_refinement_enabled
        } else {
            app_prefs::default_still_refinement_for_bitrate(ui_cfg.bitrate_bps)
        };
        (
            p.lock_on_exit,
            p.host_restore_audio_on_exit,
            if p.privacy_preset.trim().is_empty() {
                "preset-1".to_string()
            } else {
                p.privacy_preset.clone()
            },
            state
                .window_mode
                .resolve_display_scheme_for_prefs(&p, &meta.device_key),
        )
    };

    let preallocated_layer = match preallocated_override {
        Some(layer) => layer,
        None if meta.tools_only => None,
        None => {
            window::ensure_session_window(app, state, sid, watch_only)?;
            window::set_session_window_title(app, sid, &meta.device_name);
            let app_pre = app.clone();
            let prefer_hw = ui_cfg.prefer_hardware;
            tauri::async_runtime::spawn_blocking(move || {
                preallocate_metal_layer_for_session(&app_pre, prefer_hw)
            })
            .await
            .ok()
            .flatten()
        }
    };

    // Level 2（独立短锁）核验槽位仍在注册表内并刷新三键索引；若已被登出/锁定/断开摘除则直接中止，杜绝孤儿 SessionHandle。
    {
        let ident = SessionTargetIdentity::from_meta(&meta);
        let mut reg = state.sessions.write().unwrap_or_else(|e| e.into_inner());
        if !reg.get(sid).is_some_and(|cur| Arc::ptr_eq(&cur, entry)) {
            return Ok(());
        }
        reg.update_identity(sid, ident);
    }

    let device_key_for_wm = meta.device_key.clone();
    let device_name_for_wm = meta.device_name.clone();
    let is_desktop_session = !meta.tools_only;

    let activated = {
        let mut slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.require_authenticated().is_err()
            || entry.open_epoch.load(Ordering::Acquire) != my_epoch
        {
            return Ok(());
        }
        // 先以可失败接口启动会话工作线程；若 OS 线程创建失败则完全保留 slot 原状并清理 connecting 状态，绝不 panic。
        let handle = match SessionHandle::try_spawn_with_surface(
            ui_cfg,
            preallocated_layer.map(metal_attach::MainThreadMetalLayer::into_render_surface),
        ) {
            Ok(h) => Arc::new(h),
            Err(err) => {
                entry.clear_connecting_epoch(my_epoch);
                return Err(format!("启动会话工作线程失败: {err}"));
            }
        };
        slot.target_identity = SessionTargetIdentity::from_meta(&meta);
        slot.last_session_params = Some((watch_only, meta.clone()));
        let old = slot.active.take();
        slot.last_session_update = None;
        slot.host_version = None;
        slot.pending_portmap_conflicts.clear();
        slot.pending_password_verify = None;
        slot.canceled_auto_unlock_replies = 0;
        slot.orphaned_verify_replies = 0;
        let handle_gen = state.next_handle_gen();
        if slot.auto_unlock.handle_gen() == 0 {
            slot.auto_unlock.reset_for_new_session(handle_gen);
        } else {
            slot.auto_unlock.on_reconnected(handle_gen);
        }
        let mut active =
            ActiveSession::with_handle_gen(sid, handle_gen, handle.clone(), watch_only);
        active.set_meta(meta);
        // 严格遵守 Level 3 (entry.state) -> Level 4 (input_targets) 锁序：
        // 在 entry.state 内同步登记输入目标，与 disconnect_* 彻底原子化，杜绝登出后泄漏残留目标。
        state.set_active_input(active.input_target());
        slot.active = Some(active);
        slot.last_terminal_error = None;
        entry.clear_connecting_epoch(my_epoch);
        (old, handle, handle_gen)
    };

    let (previous, handle, handle_gen) = activated;
    if entry.open_epoch.load(Ordering::Acquire) != my_epoch
        || state.require_authenticated().is_err()
    {
        state.clear_active_input_if_gen(sid, handle_gen);
        if let Some(old) = previous {
            teardown_session(app, old);
        }
        return Ok(());
    }
    state.input_gate_ok.store(true, Ordering::Release);
    state.sync_new_entry_clipboard_gate(entry);
    if is_desktop_session && !watch_only {
        reconcile_session_window_clipboard_focus(app, state, sid);
    }

    // 在 `entry.state` 锁外按 `(my_epoch, handle_gen)` 守卫绑定单应用窗口模式与视频帧接收器，杜绝并发重连覆盖。
    crate::window_mode::on_session_attached_for_epoch(
        state,
        entry,
        my_epoch,
        handle_gen,
        &handle,
        watch_only,
        &device_key_for_wm,
        &device_name_for_wm,
        pref_lock_on_exit,
        pref_restore_audio,
        pref_privacy_preset,
        pref_window_display_scheme,
    );

    emit_router::emit_active_sessions_snapshot(app, state, Some(sid));
    spawn_sync_shortcut_tap(app);

    if let Some(old) = previous {
        let _ = old.handle.tools().detach_all_terminals();
        emit_router::emit_portmap_update(app, sid, &[]);
        teardown_session(app, old);
    }

    Ok(())
}

/// 信令/安全协商期 RAII 守卫：在异常早退、取消或完成后通过 CAS 仅清零该槽位自身代次的 `connecting_epoch`。
pub(super) struct ConnectingEpochGuard {
    pub(super) entry: Arc<SessionEntry>,
    pub(super) epoch: u64,
}

impl ConnectingEpochGuard {
    pub(super) fn begin(entry: Arc<SessionEntry>, epoch: u64) -> Self {
        entry.connecting_epoch.store(epoch, Ordering::Release);
        Self { entry, epoch }
    }
}

impl Drop for ConnectingEpochGuard {
    fn drop(&mut self) {
        self.entry.clear_connecting_epoch(self.epoch);
    }
}

/// 取消指定 `entry` 槽位的自动重连并通知该会话单应用代理复位重连横幅。
pub(crate) fn cancel_entry_auto_reconnect(state: &AppState, entry: &SessionEntry) {
    entry.cancel_auto_reconnect();
    state
        .dock_proxies
        .set_reconnecting_for_session(entry.sid, false, 0, 0);
}

/// 当空槽在握手/重连/重建失败后已无任何关联窗口、选择器或单应用期望存活时，原子回收空槽避免挤占 `MAX_CONCURRENT_SESSIONS` 并发配额。
pub(crate) fn cleanup_empty_slot_if_unused(
    app: &AppHandle,
    state: &AppState,
    entry: &Arc<SessionEntry>,
    expected_epoch: u64,
    expected_claim_seq: u64,
) -> bool {
    let sid = entry.sid;
    if has_other_windows_for_session(app, state, sid, "")
        || state.window_mode.is_picker_open_for_session(sid)
        || state.window_mode.has_desired_apps_for_session(sid)
    {
        return false;
    }
    let is_idle_same_epoch = {
        let slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
        entry.open_epoch.load(Ordering::Acquire) == expected_epoch
            && entry.claim_seq.load(Ordering::Acquire) == expected_claim_seq
            && slot.active.is_none()
            && !entry.is_connecting_current_epoch()
            && !entry.is_auto_reconnect_active()
    };
    if is_idle_same_epoch {
        let mut reg = state.sessions.write().unwrap_or_else(|e| e.into_inner());
        return reg
            .remove_if_unchanged(sid, entry, expected_epoch, expected_claim_seq)
            .is_some();
    }
    false
}

/// IPC 命令：打开（或复用/聚焦/无头热升级）指定设备的远控会话（支持最多 6 台并发 1-to-N，不拆除其他设备会话）。
#[tauri::command]
pub async fn open_session(
    cfg: OpenSessionRequest,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<OpenSessionResult, UiCommandError> {
    state
        .require_unlocked()
        .map_err(UiCommandError::from_auth_gate_error)?;
    state
        .require_authenticated()
        .map_err(UiCommandError::from_auth_gate_error)?;
    let started_with_picker_open = cfg.for_window_picker && state.window_mode.is_picker_open();

    let parsed =
        model::parse_connect_input(&cfg.target).map_err(UiCommandError::from_validation_error)?;
    let (device_key, device_name, relay_target_id) =
        resolve_session_target_meta(&state, &cfg.target, &parsed, cfg.device_name.as_deref());

    // 原子完成同设备三键等价去重、并发上限检查与新槽位登记（杜绝双并发建重槽）。
    let (entry, was_existing, my_claim_seq) = {
        let mut reg = state.sessions.write().unwrap_or_else(|e| e.into_inner());
        match reg.reserve_or_find_slot(
            &cfg.target,
            &parsed,
            &device_key,
            relay_target_id.as_deref(),
            || state.next_session_id(),
            &state.clipboard_broker,
        ) {
            ReserveSlotOutcome::Existing(e) => {
                let claim = e.claim_seq.load(Ordering::Acquire);
                (e, true, claim)
            }
            ReserveSlotOutcome::Created(e) => {
                let claim = e.claim_seq.load(Ordering::Acquire);
                (e, false, claim)
            }
            ReserveSlotOutcome::LimitReached { max } => {
                return Err(UiCommandError::from_validation_error(format!(
                    "同时远控设备数量已达上限（最多 {max} 台），请先断开其他会话"
                )));
            }
        }
    };
    let sid = entry.sid;
    let window_label = WindowLabel::Session(sid).to_label_string();
    // 若本次新建槽位，预置 ConnectingEpochGuard(epoch = 1) 保证早退/校验失败必然清零 connecting_epoch。
    let mut created_guard =
        (!was_existing).then(|| ConnectingEpochGuard::begin(Arc::clone(&entry), 1));

    if was_existing {
        enum ReuseDecision {
            ProceedReconnect,
            ReuseAsIs,
            FocusExistingDesktop {
                watch_only: bool,
                device_name: String,
            },
            WakeReconnecting {
                upgrade_to_desktop: bool,
                watch_only: bool,
                device_name: String,
            },
            UpgradeToDesktop {
                handle_gen: u64,
                device_name: String,
                prefer_hardware: bool,
                video_size: Option<(u32, u32)>,
            },
        }

        let reuse = {
            let mut slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(active) = slot.active.as_ref().filter(|a| !a.disconnecting) {
                if cfg.headless && !active.watch_only {
                    ReuseDecision::ReuseAsIs
                } else if !cfg.headless && active.meta.media_active {
                    ReuseDecision::FocusExistingDesktop {
                        watch_only: active.watch_only,
                        device_name: active.meta.device_name.clone(),
                    }
                } else if !cfg.headless && !active.meta.media_active {
                    ReuseDecision::UpgradeToDesktop {
                        handle_gen: active.handle_gen,
                        device_name: if !active.meta.device_name.is_empty() {
                            active.meta.device_name.clone()
                        } else {
                            device_name.clone()
                        },
                        prefer_hardware: active.meta.prefer_hardware,
                        video_size: active.video_size,
                    }
                } else {
                    ReuseDecision::ProceedReconnect
                }
            } else if entry.is_auto_reconnect_active() {
                if let Some((watch_only, ref mut meta)) = slot.last_session_params {
                    let upgrade_to_desktop = !cfg.headless;
                    if upgrade_to_desktop {
                        meta.upgrade_headless_to_desktop(cfg.clipboard_enabled);
                    }
                    ReuseDecision::WakeReconnecting {
                        upgrade_to_desktop,
                        watch_only,
                        device_name: meta.device_name.clone(),
                    }
                } else {
                    ReuseDecision::ProceedReconnect
                }
            } else if entry.is_connecting_current_epoch() {
                if !cfg.headless {
                    if let Some((_, ref mut meta)) = slot.last_session_params {
                        meta.upgrade_headless_to_desktop(cfg.clipboard_enabled);
                    }
                    ReuseDecision::FocusExistingDesktop {
                        watch_only: cfg.watch_only,
                        device_name: device_name.clone(),
                    }
                } else {
                    ReuseDecision::ReuseAsIs
                }
            } else {
                ReuseDecision::ProceedReconnect
            }
        };

        match reuse {
            ReuseDecision::ReuseAsIs => {
                if cfg.headless && started_with_picker_open {
                    state.window_mode.bind_unbound_picker_to_session(sid);
                    super::auto_unlock::evaluate_auto_unlock_for_session(&app, &state, sid);
                }
                return Ok(OpenSessionResult {
                    session_id: sid,
                    window_label,
                    reused: true,
                });
            }
            ReuseDecision::FocusExistingDesktop {
                watch_only,
                device_name: existing_name,
            } => {
                window::ensure_session_window(&app, &state, sid, watch_only)
                    .map_err(UiCommandError::from_session_or_signal_error)?;
                window::set_session_window_title(&app, sid, &existing_name);
                if !watch_only {
                    reconcile_session_window_clipboard_focus(&app, &state, sid);
                }
                return Ok(OpenSessionResult {
                    session_id: sid,
                    window_label,
                    reused: true,
                });
            }
            ReuseDecision::WakeReconnecting {
                upgrade_to_desktop,
                watch_only,
                device_name: existing_name,
            } => {
                if upgrade_to_desktop {
                    window::ensure_session_window(&app, &state, sid, watch_only)
                        .map_err(UiCommandError::from_session_or_signal_error)?;
                    window::set_session_window_title(&app, sid, &existing_name);
                    emit_router::emit_active_sessions_snapshot(&app, &state, Some(sid));
                } else if cfg.headless && started_with_picker_open {
                    state.window_mode.bind_unbound_picker_to_session(sid);
                }
                entry.wake_auto_reconnect();
                return Ok(OpenSessionResult {
                    session_id: sid,
                    window_label,
                    reused: true,
                });
            }
            ReuseDecision::UpgradeToDesktop {
                handle_gen,
                device_name: upgrade_name,
                prefer_hardware,
                video_size,
            } => {
                window::ensure_session_window(&app, &state, sid, cfg.watch_only)
                    .map_err(UiCommandError::from_session_or_signal_error)?;
                window::set_session_window_title(&app, sid, &upgrade_name);
                if let Some((vw, vh)) = video_size {
                    if vw > 0 && vh > 0 {
                        let _ = window::fit_session_window_to_video(&app, sid, vw, vh, false);
                    }
                }
                let app_prealloc = app.clone();
                let preallocated = tauri::async_runtime::spawn_blocking(move || {
                    preallocate_metal_layer_for_session(&app_prealloc, prefer_hardware)
                })
                .await
                .ok()
                .flatten()
                .map(metal_attach::MainThreadMetalLayer::into_render_surface);
                let (pref_still, pref_override) = still_refinement_pref_snapshot(&state);
                let wm_audio_enabled = state.window_mode.is_audio_enabled_for_session(sid);
                if cfg.watch_only {
                    // 复用升级切换为只读前先释放残留系统快捷键与常规键鼠，早于 `handle.set_watch_only(true)` 关门。
                    clear_shortcut_tap_focus_if_sid(&state, sid);
                    state.release_session_inputs(sid);
                }
                let upgrade_result = {
                    let mut slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(active) = slot.active.as_mut().filter(|a| {
                        a.handle_gen == handle_gen && !a.disconnecting && !a.meta.media_active
                    }) {
                        let watch_changed = active.watch_only != cfg.watch_only;
                        if watch_changed {
                            active.watch_only = cfg.watch_only;
                            active.handle.set_watch_only(cfg.watch_only);
                        }
                        let tools_to_detach = cfg.watch_only.then(|| active.handle.tools());
                        let still_enabled = resolve_still_refinement_for_desktop_upgrade(
                            pref_still,
                            pref_override,
                            active.meta.bitrate_bps,
                        );
                        active
                            .handle
                            .send(SessionCommand::SetStillRefinementEnabled {
                                enabled: still_enabled,
                            });
                        active.handle.upgrade_to_desktop(preallocated);
                        let enable_clipboard = active
                            .meta
                            .upgrade_headless_to_desktop(cfg.clipboard_enabled);
                        if enable_clipboard {
                            active
                                .handle
                                .send(SessionCommand::SetClipboardEnabled { enabled: true });
                        }
                        let effective_audio_enabled = active.meta.audio_enabled && wm_audio_enabled;
                        active.meta.audio_enabled = effective_audio_enabled;
                        active.handle.send(SessionCommand::SetAudioMuted {
                            muted: !effective_audio_enabled,
                        });
                        active.handle.send_display_ctrl(
                            rc_client_core::display_ctrl::DisplayControlMsg::ListDisplays,
                        );
                        let watch = active.watch_only;
                        let meta_clone = active.meta.clone();
                        let fallback = Frame {
                            x: 0.0,
                            y: 0.0,
                            width: f64::from(active.meta.width.max(1)),
                            height: f64::from(active.meta.height.max(1)),
                        };
                        let attach_req = active
                            .handle
                            .layer_lease()
                            .and_then(|lease| active.begin_attach(lease, fallback));
                        slot.last_session_params = Some((watch, meta_clone));
                        Some((watch_changed, attach_req, tools_to_detach))
                    } else {
                        None
                    }
                };
                if let Some((watch_changed, attach_req, tools_to_detach)) = upgrade_result {
                    super::auto_unlock::evaluate_auto_unlock_for_session(&app, &state, sid);
                    if watch_changed {
                        if cfg.watch_only {
                            state.release_session_inputs(sid);
                        }
                        state.set_active_input_watch_only(sid, cfg.watch_only);
                        state
                            .dock_proxies
                            .set_watch_only_for_session(sid, cfg.watch_only);
                        crate::window_mode::security::sync_security_state_for_session(
                            &app, &state, sid,
                        );
                    }
                    if let Some(tools) = tools_to_detach {
                        let _ = tools.detach_all_terminals();
                    }
                    emit_router::emit_active_sessions_snapshot(&app, &state, Some(sid));
                    if !cfg.watch_only {
                        reconcile_session_window_clipboard_focus(&app, &state, sid);
                    }
                    if let Some((attach_sid, attach_gen, lease, frame)) = attach_req {
                        crate::attach_layer_on_main_thread(
                            &app, attach_sid, attach_gen, lease, frame,
                        );
                    }
                    spawn_sync_shortcut_tap(&app);
                    return Ok(OpenSessionResult {
                        session_id: sid,
                        window_label,
                        reused: true,
                    });
                }
            }
            ReuseDecision::ProceedReconnect => {}
        }
    }

    let prefs_snap = state
        .prefs
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let connection_mode = resolve_connection_mode_for_target(
        cfg.force_relay,
        cfg.connection_mode.as_deref(),
        prefs_snap.connection_mode,
        &parsed,
        relay_target_id.as_deref(),
    );
    let force_relay = connection_mode == ConnectionMode::TcpRelay;
    let effective_target = match relay_target_id
        .as_deref()
        .ok_or_else(|| "仅支持通过 9 位设备码建立 mTLS 加密连接".to_string())
        .and_then(|did| effective_target_for_mode(parsed, Some(did), connection_mode))
    {
        Ok(t) => t,
        Err(err) => {
            if !was_existing {
                drop(created_guard.take());
                cleanup_empty_slot_if_unused(&app, &state, &entry, 1, my_claim_seq);
            }
            return Err(UiCommandError::from_validation_error(err));
        }
    };

    let (req_width, req_height) = match (cfg.width, cfg.height) {
        (Some(w), Some(h)) if w > 0 && h > 0 => (w, h),
        _ => (DEFAULT_SESSION_WIDTH, DEFAULT_SESSION_HEIGHT),
    };
    let req_fps = cfg.fps.unwrap_or(prefs_snap.fps).max(1);
    let req_bitrate_bps = resolve_session_initial_bitrate_bps(cfg.bitrate_bps, &prefs_snap);
    let password = cfg.password.filter(|p| !p.is_empty());
    let encrypt_connection = true;

    let mut meta = ActiveSessionMeta {
        target: cfg.target.trim().to_string(),
        device_key,
        device_name: device_name.clone(),
        relay_target_id: relay_target_id.clone(),
        password: password.clone(),
        width: req_width,
        height: req_height,
        fps: req_fps,
        bitrate_bps: req_bitrate_bps,
        prefer_hardware: cfg.prefer_hardware,
        clipboard_enabled: cfg.clipboard_enabled,
        clipboard_user_disabled: !cfg.headless && !cfg.clipboard_enabled,
        audio_enabled: cfg.audio_enabled,
        force_relay,
        connection_mode,
        media_active: !cfg.headless,
        phase: "connecting".to_string(),
        tools_only: cfg.headless,
        picker_owned: cfg.for_window_picker && cfg.headless,
        encrypt_connection,
        mtls_active: false,
        peer_cert_fingerprint: None,
        connected: false,
        transport: None,
        tool_permissions: state::ToolPermissionsSnapshot::default(),
    };

    // 仅递增本槽位 `open_epoch` 并替换本槽位残留连接，绝不影响其他并发设备！
    let my_epoch = if was_existing {
        entry.open_epoch.fetch_add(1, Ordering::AcqRel) + 1
    } else {
        1
    };
    cancel_entry_auto_reconnect(&state, &entry);
    entry.clear_terminal_error();
    entry.save_last_params(cfg.watch_only, meta.clone());
    let _connecting_guard = match created_guard.take() {
        Some(g) => g,
        None => ConnectingEpochGuard::begin(Arc::clone(&entry), my_epoch),
    };

    let previous = {
        let mut slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
        slot.last_session_update = None;
        slot.host_version = None;
        slot.active.take()
    };
    clear_shortcut_tap_focus_if_sid(&state, sid);
    state.release_session_inputs(sid);
    state.clear_active_input_if_sid(sid);
    {
        let app_wm = app.clone();
        let entry_wm = Arc::clone(&entry);
        let _ = tauri::async_runtime::spawn_blocking(move || {
            if entry_wm.open_epoch.load(Ordering::Acquire) != my_epoch {
                return;
            }
            let st_wm = app_wm.state::<AppState>();
            crate::window_mode::on_session_replaced_for_new_connect(&app_wm, &st_wm, sid);
        })
        .await;
    }
    if let Some(old) = previous {
        let _ = old.handle.tools().detach_all_terminals();
        emit_router::emit_portmap_update(&app, sid, &[]);
        teardown_session_and_wait(&app, old).await;
    }

    let preallocated_layer = if !cfg.headless {
        if let Err(err) = window::ensure_session_window(&app, &state, sid, cfg.watch_only) {
            entry.clear_connecting_epoch(my_epoch);
            cleanup_empty_slot_if_unused(&app, &state, &entry, my_epoch, my_claim_seq);
            emit_router::emit_active_sessions_snapshot(&app, &state, Some(sid));
            return Err(UiCommandError::from_session_or_signal_error(err));
        }
        window::set_session_window_title(&app, sid, &device_name);
        emit_router::emit_session_update(
            &app,
            sid,
            &SessionUpdate::Connecting {
                phase: rc_ui::session_bridge::ConnectPhase::EndpointCreating,
                watch_only: cfg.watch_only,
            },
            None,
        );
        let app_prealloc = app.clone();
        let prefer_hw = cfg.prefer_hardware;
        tauri::async_runtime::spawn_blocking(move || {
            preallocate_metal_layer_for_session(&app_prealloc, prefer_hw)
        })
        .await
        .ok()
        .flatten()
    } else {
        None
    };

    emit_router::emit_active_sessions_snapshot(&app, &state, Some(sid));

    let (connect_addr, relay_grant) = match resolve_endpoint_and_grant(
        &state,
        Some(&entry),
        effective_target,
        force_relay,
        cfg.takeover,
        Some(my_epoch),
    )
    .await
    {
        Ok(res) => res,
        Err(err) => {
            entry.clear_connecting_epoch(my_epoch);
            let cmd_err = UiCommandError::from_session_or_signal_error(err.clone());
            let is_target_in_session = cmd_err.ui_error.code == CODE_SIGNAL_TARGET_IN_SESSION;
            if entry.open_epoch.load(Ordering::Acquire) == my_epoch {
                let ended = session_ended_with_error(err.clone(), false);
                let ui_err = match &ended {
                    SessionUpdate::Ended { ui_error, .. } => ui_error.clone(),
                    _ => None,
                };
                entry.record_terminal_error_with_ui_if_epoch(my_epoch, err, ui_err);
                match resolve_target_in_session_failure_action(
                    is_target_in_session,
                    cfg.headless,
                    cfg.takeover,
                ) {
                    TargetInSessionFailureAction::PromptTakeoverOnMain {
                        destroy_session_window,
                    } => {
                        if destroy_session_window {
                            window::destroy_session_window_if_epoch(&app, sid, my_epoch);
                            let _ = state
                                .sessions
                                .write()
                                .unwrap_or_else(|e| e.into_inner())
                                .remove_if_unchanged(sid, &entry, my_epoch, my_claim_seq);
                        } else {
                            cleanup_empty_slot_if_unused(
                                &app,
                                &state,
                                &entry,
                                my_epoch,
                                my_claim_seq,
                            );
                        }
                        show_and_focus_main_window(&app);
                    }
                    TargetInSessionFailureAction::EmitSessionEnded => {
                        emit_router::emit_session_update(&app, sid, &ended, None);
                        cleanup_empty_slot_if_unused(&app, &state, &entry, my_epoch, my_claim_seq);
                    }
                }
                emit_router::emit_active_sessions_snapshot(&app, &state, Some(sid));
            }
            return Err(cmd_err);
        }
    };

    if entry.open_epoch.load(Ordering::Acquire) != my_epoch {
        return Ok(OpenSessionResult {
            session_id: sid,
            window_label,
            reused: false,
        });
    }

    let relay_target_for_sec = relay_target_id.clone();
    let grant_for_sec = relay_grant.clone();
    let app_sec = app.clone();
    let sec_res = tauri::async_runtime::spawn_blocking(move || {
        let st_sec = app_sec.state::<AppState>();
        prepare_session_security(
            &st_sec,
            relay_target_for_sec.as_deref(),
            grant_for_sec.as_ref(),
            force_relay,
            encrypt_connection,
        )
    })
    .await
    .map_err(|e| UiCommandError::from_session_or_signal_error(format!("准备会话安全配置异常：{e}")))
    .and_then(|res| res);
    let security = match sec_res {
        Ok(sec) => sec,
        Err(cmd_err) => {
            entry.clear_connecting_epoch(my_epoch);
            if entry.open_epoch.load(Ordering::Acquire) == my_epoch {
                let ended = super::error::session_ended_with_cmd_error(&cmd_err, false);
                entry.record_terminal_error_with_ui_if_epoch(
                    my_epoch,
                    cmd_err.message.clone(),
                    Some((*cmd_err.ui_error).clone()),
                );
                emit_router::emit_session_update(&app, sid, &ended, None);
                cleanup_empty_slot_if_unused(&app, &state, &entry, my_epoch, my_claim_seq);
                emit_router::emit_active_sessions_snapshot(&app, &state, Some(sid));
            }
            return Err(cmd_err);
        }
    };

    let upgraded_to_desktop_while_connecting =
        cfg.headless && app.get_webview_window(&window_label).is_some();
    let effective_headless = cfg.headless && !upgraded_to_desktop_while_connecting;
    if upgraded_to_desktop_while_connecting {
        let allow_clipboard = entry
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .last_session_params
            .as_ref()
            .is_none_or(|(_, saved)| !saved.clipboard_user_disabled);
        meta.upgrade_headless_to_desktop(allow_clipboard);
    }

    let signal_client = state
        .server
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .signal_client
        .clone();
    let (self_device_id, self_device_name, self_os) = local_controller_identity(&state);
    let ui_cfg = UiSessionConfig {
        connect_addr,
        password,
        watch_only: cfg.watch_only,
        width: req_width,
        height: req_height,
        fps: req_fps,
        bitrate_bps: req_bitrate_bps,
        prefer_hardware: cfg.prefer_hardware,
        prefer_hardware_decode: cfg.prefer_hardware,
        clipboard_enabled: meta.clipboard_enabled,
        clipboard_outbound_gate: Some(Arc::clone(&entry.clipboard_outbound_gate)),
        audio_enabled: if effective_headless {
            false
        } else {
            cfg.audio_enabled
        },
        still_refinement_enabled: prefs_snap.still_refinement_enabled,
        codec_selection_pref: prefs_snap.codec_selection_pref.sanitize_user_pref(),
        initial_mouse_mode: (!cfg.watch_only).then(|| prefs_snap.mouse_mode.clone()),
        relay_grant,
        force_relay,
        connection_mode,
        tools_only: effective_headless,
        encrypt_connection,
        mtls_config: security.mtls_config,
        owner_grant: security.owner_grant,
        owner_signer: security.owner_signer,
        lan_direct_addr: security.lan_direct_addr,
        lan_direct_addrs: security.lan_direct_addrs,
        signal_client,
        target_device_id: relay_target_id,
        self_device_id,
        self_device_name,
        self_os,
    };

    let preallocated_override = if upgraded_to_desktop_while_connecting {
        None
    } else {
        Some(preallocated_layer)
    };

    let is_tools_only = meta.tools_only;
    if let Err(err) = activate_session_with_cfg(
        &app,
        &state,
        &entry,
        my_epoch,
        ui_cfg,
        cfg.watch_only,
        meta,
        preallocated_override,
    )
    .await
    {
        entry.clear_connecting_epoch(my_epoch);
        cleanup_empty_slot_if_unused(&app, &state, &entry, my_epoch, my_claim_seq);
        emit_router::emit_active_sessions_snapshot(&app, &state, Some(sid));
        return Err(UiCommandError::from_session_or_signal_error(err));
    }

    if is_tools_only && started_with_picker_open {
        state.window_mode.bind_unbound_picker_to_session(sid);
        if state.window_mode.is_picker_open_for_session(sid) {
            super::auto_unlock::evaluate_auto_unlock_for_session(&app, &state, sid);
        } else {
            let app_idle = app.clone();
            let _ = tauri::async_runtime::spawn_blocking(move || {
                crate::window_mode::events::maybe_disconnect_idle_window_mode_session(
                    &app_idle, sid,
                );
            })
            .await;
        }
    }

    Ok(OpenSessionResult {
        session_id: sid,
        window_label,
        reused: false,
    })
}
