use std::sync::Arc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rc_tools::{FileEvent, PortMapRuleSnapshot, TerminalEvent};
use rc_ui::app_prefs;
use rc_ui::config_paths;
use rc_ui::display_ctrl;
use rc_ui::host_bridge::HostUpdate;
use rc_ui::metal_attach::Frame;
use rc_ui::server_config;
use rc_ui::session_bridge::{LayerLease, SessionUpdate};
use tauri::{AppHandle, Emitter, Manager};

use super::layer_attach::attach_layer_on_main_thread;
use super::proxy_sync::{
    local_client_supports_hardware_av1_decode, map_control_state_event,
    reconcile_standalone_controllers_on_tick, resolve_disconnect_terminal_info,
    resolve_ended_terminal_outcome, serialize_session_update_for_ui, start_status_sync_worker,
};
use crate::state::{self, AppGateState, AppState};
use crate::{commands, window};

/// 后台状态更新轮询粒度（低开销且保证 `Connecting`/`Negotiated`/`Ended` 与审批弹窗实时送达；
/// HUD 本身在会话线程内已做 1s 节流）。
const POLLER_INTERVAL: Duration = Duration::from_millis(20);

/// 判断单条 [`SessionUpdate`] 是否可作为 `last_session_update` 顶层生命周期快照。
///
/// 跳过纯控制元数据与低频诊断帧（如 `DisplayConfig`、`NetworkDiagnostics`），
/// 防止其覆盖 `Connecting` / `Negotiated` / `Hud` 导致晚挂载 S1 窗口误判连接态。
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

/// 启动后台状态轮询线程：
/// 1) 排空 `SessionHandle` 更新队列 → 缓存快照（M8）→ emit `"session://update"`，
///    并协调主线程上的 `CAMetalLayer` 挂载 / 摘除；
/// 2) 排空 `HostHandle` 更新队列 → 折算 `HostRuntime` 状态（含断开后刷新临时验证码）
///    → emit `"host://update"`；
/// 3) 排空信令状态与入站中继分发（代理状态与系统托盘同步由独立的 `rc-ui-status-sync` 承担）。
pub(crate) fn start_background_poller(app: AppHandle) {
    start_status_sync_worker(app.clone());
    let _ = thread::Builder::new()
        .name("rc-ui-poller".to_string())
        .spawn(move || {
            loop {
                thread::sleep(POLLER_INTERVAL);

                // ── 1) 控制端会话更新 + 外围工具事件 + Metal 挂载/摘除 ──
                let mut polled_sid: Option<u64> = None;
                let mut polled_saw_ended = false;
                let mut updates: Vec<SessionUpdate> = Vec::new();
                let mut file_events: Vec<FileEvent> = Vec::new();
                let mut terminal_events: Vec<TerminalEvent> = Vec::new();
                let mut portmap_update: Option<Vec<PortMapRuleSnapshot>> = None;
                let mut attach_req: Option<(u64, LayerLease, Frame)> = None;
                let mut sync_layer_req: Option<(u64, LayerLease, Frame)> = None;
                let mut auto_fit_req: Option<(u32, u32)> = None;
                let mut emit_active_state = false;
                let mut negotiated_record: Option<(String, String)> = None;
                let mut restore_portmaps_req: Option<(u64, String)> = None;
                let mut wallpaper_updates: Vec<(String, String, String)> = Vec::new();
                let mut keychain_sync_op: Option<rc_ui::keychain::KeychainSyncOp> = None;
                let mut desktop_unlock_interrupted_by_reconnect = false;
                let mut ended_session = None;
                let mut auto_reconnect_req: Option<(u64, String)> = None;

                {
                    let st = app.state::<AppState>();
                    let mut slot = st.session.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(active) = slot.as_mut() {
                        let sid = active.id;
                        polled_sid = Some(sid);
                        let mut saw_ended = false;
                        let mut disallow_auto_reconnect = false;
                        let mut saw_preempted = false;
                        let mut saw_busy_controlled = false;
                        while let Some(mut upd) = active.handle.try_recv_update() {
                            sync_network_diagnostics_cache(active, &upd);
                            match upd {
                                SessionUpdate::Connecting {
                                    ref mut watch_only, ..
                                } => {
                                    *watch_only = active.watch_only;
                                    active.meta.phase = "connecting".to_string();
                                }
                                SessionUpdate::Negotiated {
                                    width,
                                    height,
                                    ref transport,
                                    mtls_active,
                                    ref peer_cert_fingerprint,
                                    ref mut watch_only,
                                    ..
                                } => {
                                    *watch_only = active.watch_only;
                                    active.set_video_size(width, height);
                                    active.meta.width = width;
                                    active.meta.height = height;
                                    active.meta.connected = true;
                                    active.meta.phase = "connected".to_string();
                                    active.meta.transport = Some(transport.clone());
                                    active.meta.mtls_active = mtls_active;
                                    active.meta.peer_cert_fingerprint =
                                        peer_cert_fingerprint.clone();
                                    st.auto_reconnect_attempts
                                        .store(0, std::sync::atomic::Ordering::Release);
                                    *st.auto_reconnect_status
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner()) = None;
                                    st.clear_terminal_error();
                                    emit_active_state = true;
                                    if !active.meta.device_key.is_empty() {
                                        negotiated_record = Some((
                                            active.meta.device_key.clone(),
                                            active.meta.device_name.clone(),
                                        ));
                                    }
                                    if !active.watch_only && !active.portmaps_restored {
                                        active.portmaps_restored = true;
                                        let restore_key =
                                            if !active.meta.device_key.trim().is_empty() {
                                                active.meta.device_key.trim().to_string()
                                            } else {
                                                active.meta.target.trim().to_string()
                                            };
                                        if !restore_key.is_empty() {
                                            restore_portmaps_req = Some((sid, restore_key));
                                        }
                                    }
                                    if !active.meta.tools_only {
                                        auto_fit_req = Some((width, height));
                                        let fallback = Frame {
                                            x: 0.0,
                                            y: 0.0,
                                            width: f64::from(width),
                                            height: f64::from(height),
                                        };
                                        let eff = active.effective_layer_frame(fallback);
                                        let (eff_w, eff_h) = active.capped_stage_rect_size(eff);
                                        if eff_w > 0 && eff_h > 0 {
                                            active.handle.send(
                                                rc_ui::session_bridge::SessionCommand::StageRect {
                                                    width: eff_w,
                                                    height: eff_h,
                                                },
                                            );
                                        }
                                        if let Some(lease) = active.handle.layer_lease() {
                                            if let Some(req) = active.begin_attach(lease, fallback)
                                            {
                                                attach_req = Some(req);
                                            }
                                        }
                                    }
                                }
                                SessionUpdate::MediaResumed { width, height, .. } => {
                                    active.meta.media_active = true;
                                    active.meta.tools_only = false;
                                    if width > 0 && height > 0 {
                                        active.set_video_size(width, height);
                                        active.meta.width = width;
                                        active.meta.height = height;
                                        auto_fit_req = Some((width, height));
                                    }
                                    *st.last_session_params
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner()) =
                                        Some((active.watch_only, active.meta.clone()));
                                    emit_active_state = true;
                                    let fallback_w = if width > 0 {
                                        width
                                    } else {
                                        active.meta.width.max(1)
                                    };
                                    let fallback_h = if height > 0 {
                                        height
                                    } else {
                                        active.meta.height.max(1)
                                    };
                                    let fallback = Frame {
                                        x: 0.0,
                                        y: 0.0,
                                        width: f64::from(fallback_w),
                                        height: f64::from(fallback_h),
                                    };
                                    let eff = active.effective_layer_frame(fallback);
                                    let (eff_w, eff_h) = active.capped_stage_rect_size(eff);
                                    if eff_w > 0 && eff_h > 0 {
                                        active.handle.send(
                                            rc_ui::session_bridge::SessionCommand::StageRect {
                                                width: eff_w,
                                                height: eff_h,
                                            },
                                        );
                                    }
                                    if let Some(lease) = active.handle.layer_lease() {
                                        if let Some(req) = active.begin_attach(lease, fallback) {
                                            attach_req = Some(req);
                                        }
                                    }
                                }
                                SessionUpdate::MediaState { paused } => {
                                    active.meta.media_active = !paused;
                                    active.meta.tools_only = paused;
                                    emit_active_state = true;
                                }
                                SessionUpdate::Reconnecting { .. } => {
                                    active.meta.phase = "reconnecting".to_string();
                                    active.meta.connected = false;
                                    active.last_negotiated = None;
                                    active.terminal_auto_unlock_in_flight = false;
                                    active.terminal_unlock_seq =
                                        active.terminal_unlock_seq.wrapping_add(1);
                                    active.clear_pending_terminal_remember();
                                    if active.desktop_unlock_in_flight
                                        || active.desktop_unlock_auto_in_flight
                                    {
                                        desktop_unlock_interrupted_by_reconnect = true;
                                    }
                                    active.desktop_unlock_in_flight = false;
                                    active.desktop_unlock_auto_in_flight = false;
                                    active.desktop_unlock_seq =
                                        active.desktop_unlock_seq.wrapping_add(1);
                                    active.clear_pending_desktop_remember();
                                    active.terminal_lock_state.required = false;
                                    active.terminal_lock_state.unlocked = false;
                                    active.terminal_lock_state.username = None;
                                    active.set_terminal_cooldown(0, std::time::Instant::now());
                                    emit_active_state = true;
                                }
                                ref dc @ SessionUpdate::DisplayConfig { width, height, .. } => {
                                    active.last_display_config = Some(dc.clone());
                                    if width > 0 && height > 0 {
                                        let prev_size = active.video_size;
                                        active.set_video_size(width, height);
                                        active.meta.width = width;
                                        active.meta.height = height;
                                        if let Some((pw, ph)) = prev_size {
                                            if pw > 0 && ph > 0 {
                                                let prev_ratio = f64::from(pw) / f64::from(ph);
                                                let next_ratio = f64::from(width) / f64::from(height);
                                                if (prev_ratio - next_ratio).abs() > 0.01 {
                                                    auto_fit_req = Some((width, height));
                                                }
                                            }
                                        }
                                        if let Some(stage_frame) = active.last_stage_frame {
                                            let eff = active.effective_layer_frame(stage_frame);
                                            let (eff_w, eff_h) = active.capped_stage_rect_size(eff);
                                            if eff_w > 0 && eff_h > 0 {
                                                active.handle.send(
                                                    rc_ui::session_bridge::SessionCommand::StageRect {
                                                        width: eff_w,
                                                        height: eff_h,
                                                    },
                                                );
                                            }
                                            if let Some(lease) = active.layer_state.attached_lease() {
                                                sync_layer_req = Some((sid, lease, eff));
                                            }
                                        }
                                    }
                                }
                                ref upd_cache @ SessionUpdate::PrivacyState { .. } => {
                                    active.last_privacy_state = Some(upd_cache.clone());
                                }
                                ref upd_cache @ SessionUpdate::HostMuteState { .. } => {
                                    active.last_host_mute_state = Some(upd_cache.clone());
                                }
                                ref upd_cache @ SessionUpdate::MouseModeState { .. } => {
                                    active.last_mouse_mode_state = Some(upd_cache.clone());
                                }
                                ref upd_cache @ SessionUpdate::DisplaysState { .. } => {
                                    active.last_displays_state = Some(upd_cache.clone());
                                }
                                ref upd_cache @ SessionUpdate::CursorShapeState { .. } => {
                                    active.cache_cursor_shape_state(upd_cache.clone());
                                }
                                SessionUpdate::Wallpaper { data_url } => {
                                    if !active.meta.device_key.is_empty() {
                                        wallpaper_updates.push((
                                            active.meta.device_key.clone(),
                                            active.meta.device_name.clone(),
                                            data_url,
                                        ));
                                    }
                                    // 不并入 `"session://update"`，亦不覆写 `last_session_update`。
                                    continue;
                                }
                                SessionUpdate::HostVersion(ref hv) => {
                                    *st.host_version.lock().unwrap_or_else(|e| e.into_inner()) =
                                        Some((sid, hv.clone()));
                                }
                                SessionUpdate::HostScreenState {
                                    locked,
                                    capture_suspended,
                                    login_window,
                                    ref username,
                                    supports_desktop_unlock,
                                } => {
                                    active.host_screen_state =
                                        Some(state::CachedHostScreenState {
                                            locked,
                                            capture_suspended,
                                            login_window,
                                            username: username.clone(),
                                            supports_desktop_unlock,
                                        });
                                }
                                SessionUpdate::ToolPermissionsUpdated(perms) => {
                                    active.meta.tool_permissions = perms.into();
                                    active.terminal_lock_state.allow_terminal =
                                        perms.allow_terminal;
                                    emit_active_state = true;
                                }
                                SessionUpdate::TerminalLockState {
                                    required,
                                    unlocked,
                                    ref username,
                                    retry_after_secs,
                                } => {
                                    active.terminal_lock_state.required = required;
                                    active.terminal_lock_state.unlocked = unlocked;
                                    active.terminal_lock_state.username = username.clone();
                                    active.set_terminal_cooldown(
                                        retry_after_secs,
                                        std::time::Instant::now(),
                                    );
                                    if required && !unlocked {
                                        active.clear_pending_terminal_remember();
                                    }
                                    if !required || unlocked {
                                        active.terminal_cooldown_until = None;
                                        active.terminal_auto_unlock_in_flight = false;
                                        active.terminal_unlock_seq =
                                            active.terminal_unlock_seq.wrapping_add(1);
                                    }
                                }
                                SessionUpdate::TerminalUnlockResult {
                                    ok,
                                    ref error,
                                    retry_after_secs,
                                } => {
                                    let _ = error;
                                    let was_auto = std::mem::replace(
                                        &mut active.terminal_auto_unlock_in_flight,
                                        false,
                                    );
                                    let dk = if !active.meta.device_key.trim().is_empty() {
                                        active.meta.device_key.trim().to_string()
                                    } else {
                                        active.meta.target.trim().to_string()
                                    };
                                    if ok {
                                        active.terminal_lock_state.required = false;
                                        active.terminal_lock_state.unlocked = true;
                                        active.set_terminal_cooldown(0, std::time::Instant::now());
                                        if let Some((save_dk, pw)) =
                                            active.pending_terminal_remember.take()
                                        {
                                            rc_ui::keychain::KeychainSyncOp::set_latest(
                                                &mut keychain_sync_op,
                                                rc_ui::keychain::KeychainSyncOp::Save(
                                                    save_dk.as_str().to_string(),
                                                    pw,
                                                ),
                                            );
                                        }
                                    } else {
                                        active.set_terminal_cooldown(
                                            retry_after_secs,
                                            std::time::Instant::now(),
                                        );
                                        active.clear_pending_terminal_remember();
                                        if was_auto && !dk.is_empty() {
                                            rc_ui::keychain::KeychainSyncOp::set_latest(
                                                &mut keychain_sync_op,
                                                rc_ui::keychain::KeychainSyncOp::Delete(dk),
                                            );
                                        }
                                    }
                                }
                                SessionUpdate::DesktopUnlockResult {
                                    ok,
                                    already_unlocked,
                                    invalid_password,
                                    ref error,
                                    retry_after_secs,
                                } => {
                                    let _ = (error, retry_after_secs);
                                    active.desktop_unlock_in_flight = false;
                                    let was_auto = std::mem::replace(
                                        &mut active.desktop_unlock_auto_in_flight,
                                        false,
                                    );
                                    let dk = if !active.meta.device_key.trim().is_empty() {
                                        active.meta.device_key.trim().to_string()
                                    } else {
                                        active.meta.target.trim().to_string()
                                    };
                                    if ok && !already_unlocked {
                                        if let Some((save_dk, pw)) =
                                            active.pending_desktop_remember.take()
                                        {
                                            rc_ui::keychain::KeychainSyncOp::set_latest(
                                                &mut keychain_sync_op,
                                                rc_ui::keychain::KeychainSyncOp::Save(
                                                    save_dk.as_str().to_string(),
                                                    pw,
                                                ),
                                            );
                                        }
                                    } else {
                                        active.clear_pending_desktop_remember();
                                        // P1-2：仅当系统认证明确判定密码错误时才删除过期钥匙串密码，避免焦点超时/权限缺失误删有效凭据。
                                        if !ok && was_auto && invalid_password && !dk.is_empty() {
                                            rc_ui::keychain::KeychainSyncOp::set_latest(
                                                &mut keychain_sync_op,
                                                rc_ui::keychain::KeychainSyncOp::Delete(dk),
                                            );
                                        }
                                    }
                                }
                                SessionUpdate::Disconnected {
                                    ref reason,
                                    preempted,
                                    busy_controlled,
                                    auto_reconnect_eligible,
                                    ref ui_error,
                                } => {
                                    if preempted || busy_controlled || !auto_reconnect_eligible {
                                        disallow_auto_reconnect = true;
                                    }
                                    if preempted {
                                        saw_preempted = true;
                                    }
                                    if busy_controlled {
                                        saw_busy_controlled = true;
                                    }
                                    if !active.disconnecting && (preempted || busy_controlled) {
                                        let cur_epoch = st
                                            .session_open_epoch
                                            .load(std::sync::atomic::Ordering::Acquire);
                                        let (rec_reason, rec_ui) = resolve_disconnect_terminal_info(
                                            reason,
                                            preempted,
                                            busy_controlled,
                                            ui_error.as_ref(),
                                        );
                                        st.record_terminal_error_with_ui_if_epoch(
                                            cur_epoch, rec_reason, rec_ui,
                                        );
                                        commands::cancel_auto_reconnect(&st);
                                        emit_active_state = true;
                                    }
                                }
                                SessionUpdate::Ended {
                                    ref reason,
                                    recoverable,
                                    ref ui_error,
                                } => {
                                    saw_ended = true;
                                    let (effective_recoverable, rec_reason, rec_ui) =
                                        resolve_ended_terminal_outcome(
                                            reason,
                                            recoverable,
                                            disallow_auto_reconnect,
                                            saw_preempted,
                                            saw_busy_controlled,
                                            ui_error.as_ref(),
                                        );
                                    let should_auto_reconnect = effective_recoverable
                                        && !active.disconnecting
                                        && !st.is_quitting()
                                        && st.gate_state() == AppGateState::Authenticated
                                        && (commands::has_any_session_or_tool_window(&app)
                                            || st.dock_proxies.has_active_proxies());
                                    if should_auto_reconnect {
                                        let cur_epoch = st
                                            .session_open_epoch
                                            .load(std::sync::atomic::Ordering::Acquire);
                                        auto_reconnect_req = Some((cur_epoch, reason.clone()));
                                        continue;
                                    }
                                    if !active.disconnecting && !effective_recoverable {
                                        let cur_epoch = st
                                            .session_open_epoch
                                            .load(std::sync::atomic::Ordering::Acquire);
                                        st.record_terminal_error_with_ui_if_epoch(
                                            cur_epoch, rec_reason, rec_ui,
                                        );
                                        commands::cancel_auto_reconnect(&st);
                                    }
                                    emit_active_state = true;
                                }
                                _ => {}
                            }
                            if matches!(upd, SessionUpdate::Negotiated { .. }) {
                                active.last_negotiated = Some(upd.clone());
                            }
                            updates.push(upd);
                        }
                        while let Some(ev) = active.handle.try_recv_file_event() {
                            file_events.push(ev);
                        }
                        while let Some(ev) = active.handle.try_recv_terminal_event() {
                            terminal_events.push(ev);
                        }
                        portmap_update = active.handle.take_portmap_update();
                        polled_saw_ended = saw_ended;

                        if saw_ended {
                            // U-H2 / U-H3：会话结束时在 `session` 锁内原子摘除并清空快照，
                            // 防止新窗口拉到过期 `Ended` 并清空 W4 映射列表；远端后台 PTY 继续由被控端保活。
                            ended_session = slot.take();
                            st.clear_active_input_if_sid(sid);
                            state::clear_session_snapshot_locked(&st.last_session_update);
                            *st.host_version.lock().unwrap_or_else(|e| e.into_inner()) = None;
                            portmap_update = Some(Vec::new());
                        } else if let Some(latest) =
                            updates.iter().rev().find(|u| is_cacheable_session_snapshot(u))
                        {
                            // Review M8 + U-H3：在 `session` 锁内绑定 `sid` 缓存最新快照，跳过纯控制元数据与诊断帧。
                            state::record_session_update_locked(
                                &st.last_session_update,
                                sid,
                                latest.clone(),
                            );
                        }
                    }
                }

                // 若同批次内会话尚未结束：
                // 1) 首次 Negotiated 自动将 S1 窗口适配到远端画面宽高比（消除左右/上下黑条，仍保留自由缩放能力）；
                // 2) 硬件 layer 就绪时在主线程挂载到 S1 窗口 NSView；
                // 3) 分辨率切换后若已挂载，同步更新 `CAMetalLayer` 等比视口。
                if ended_session.is_none() {
                    if let Some((pm_sid, pm_key)) = restore_portmaps_req {
                        let app_for_pm = app.clone();
                        let _ = thread::Builder::new()
                            .name("rc-portmap-restore".to_string())
                            .spawn(move || {
                                let st = app_for_pm.state::<AppState>();
                                commands::restore_saved_portmaps_for_active_session(
                                    &st, pm_sid, &pm_key,
                                );
                            });
                    }
                    if let Some((fw, fh)) = auto_fit_req {
                        let app_for_fit = app.clone();
                        let _ = app.run_on_main_thread(move || {
                            let _ =
                                window::fit_session_window_to_video(&app_for_fit, fw, fh, false);
                        });
                    }
                    if let Some((sid, lease, frame)) = attach_req {
                        attach_layer_on_main_thread(&app, sid, lease, frame);
                    } else if let Some((sid, lease, eff_frame)) = sync_layer_req {
                        let app_for_sync = app.clone();
                        let _ = app.run_on_main_thread(move || {
                            let st = app_for_sync.state::<AppState>();
                            if state::should_sync_layer_on_main_thread(&st.session, sid, &lease) {
                                let _ =
                                    rc_ui::metal_attach::sync_leased_layer_frame(&lease, eff_frame);
                            }
                            drop(lease);
                        });
                    }
                }

                if let Some(op) = keychain_sync_op.take() {
                    let st = app.state::<AppState>();
                    st.keychain.enqueue_sync(op);
                }

                // U-H3 + H11：发射 `"session://update"` 与 W2/W3/W4 工具事件前复核 `sid` 未被替换，
                // 且若槽位已被 `disconnect_active_session` 清空则屏蔽陈旧非终态批次。
                if let Some(sid) = polled_sid {
                    let st = app.state::<AppState>();
                    let (should_emit, latest_active_state) = state::resolve_session_update_emit(
                        &st.session,
                        sid,
                        polled_saw_ended,
                        emit_active_state,
                    );
                    if should_emit {
                        let client_supports_av1 = local_client_supports_hardware_av1_decode();
                        // P2-4：合并单批次 poller 内多次安全态变更（Negotiated/Privacy/Mute/Screen），批末统一广播一次。
                        let mut security_dirty = false;
                        for upd in updates {
                            // PERF-P1-3：单应用窗口模式事件已由专用频道下发，跳过冗余 `"session://update"` 序列化与广播。
                            if crate::window_mode::handle_window_session_update(
                                &app, &st, sid, &upd,
                            ) {
                                continue;
                            }
                            // NOTIF-P1-1：同步被控端主机锁屏状态、防窥状态、静音与链路加密至单应用窗口与代理。
                            match &upd {
                                SessionUpdate::HostScreenState {
                                    locked,
                                    login_window,
                                    username,
                                    supports_desktop_unlock,
                                    ..
                                } => {
                                    {
                                        let mut cache = st
                                            .window_mode
                                            .cache
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner());
                                        cache.host_screen_locked = *locked;
                                        cache.host_login_window = *login_window;
                                        cache.host_lock_username = username.clone();
                                        cache.supports_desktop_unlock = *supports_desktop_unlock;
                                    }
                                    st.dock_proxies
                                        .set_host_screen_locked(*locked || *login_window);
                                    security_dirty = true;
                                }
                                SessionUpdate::PrivacyState {
                                    mode,
                                    preset,
                                    supported,
                                } => {
                                    {
                                        let mut cache = st
                                            .window_mode
                                            .cache
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner());
                                        cache.privacy_mode = mode.clone();
                                        cache.privacy_preset = preset.clone();
                                        cache.privacy_supported = *supported;
                                    }
                                    security_dirty = true;
                                }
                                SessionUpdate::HostMuteState { muted, .. } => {
                                    {
                                        let mut cache = st
                                            .window_mode
                                            .cache
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner());
                                        cache.host_system_muted = *muted;
                                    }
                                    security_dirty = true;
                                }
                                SessionUpdate::Negotiated {
                                    transport,
                                    peer_cert_fingerprint,
                                    ..
                                } => {
                                    {
                                        let mut cache = st
                                            .window_mode
                                            .cache
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner());
                                        cache.transport_label = transport.clone();
                                        cache.peer_fingerprint = peer_cert_fingerprint.clone();
                                    }
                                    security_dirty = true;
                                }
                                SessionUpdate::DesktopUnlockResult {
                                    ok,
                                    already_unlocked,
                                    invalid_password,
                                    error,
                                    retry_after_secs,
                                } => {
                                    let _ = app.emit_to(
                                        "main",
                                        "window-mode://desktop-unlock-result",
                                        serde_json::json!({
                                            "ok": ok,
                                            "alreadyUnlocked": already_unlocked,
                                            "invalidPassword": invalid_password,
                                            "error": error,
                                            "retryAfterSecs": retry_after_secs,
                                        }),
                                    );
                                }
                                SessionUpdate::VirtualDisplayError { message } => {
                                    // 保留 `"session://update"` 给全屏分支透传，同时在窗口模式处于 `VirtualDisplay` 时
                                    // 同步回退状态、回滚持久化偏好并发射带 `virtualDisplayFallback: true` 的错误事件。
                                    crate::window_mode::handle_virtual_display_error(
                                        &app, &st, sid, message,
                                    );
                                }
                                _ => {}
                            }
                            // P2-1：同步纯 IP 底层重连与协商恢复状态至活跃单应用代理重连横幅。
                            match &upd {
                                SessionUpdate::Reconnecting {
                                    attempt,
                                    max_attempts,
                                    ..
                                } => {
                                    st.dock_proxies
                                        .set_reconnecting(true, *attempt, *max_attempts);
                                }
                                SessionUpdate::Negotiated { .. } => {
                                    st.dock_proxies.set_reconnecting(false, 0, 0);
                                }
                                _ => {}
                            }
                            // UX-P0-6：同步远端光标形状至活跃单应用代理窗口。
                            if matches!(upd, SessionUpdate::CursorShapeState { .. })
                                && st.dock_proxies.has_active_proxies()
                            {
                                crate::window_mode::events::forward_cursor_shape_to_proxies(
                                    &st, &upd,
                                );
                            }
                            if let Some(payload) =
                                serialize_session_update_for_ui(&upd, client_supports_av1)
                            {
                                let _ = app.emit("session://update", &payload);
                            } else {
                                let _ = app.emit("session://update", &upd);
                            }
                        }
                        if security_dirty {
                            crate::window_mode::security::sync_security_state_everywhere(&app, &st);
                        }
                        if desktop_unlock_interrupted_by_reconnect {
                            let _ = app.emit_to(
                                "main",
                                "window-mode://desktop-unlock-result",
                                serde_json::json!({
                                    "ok": false,
                                    "alreadyUnlocked": false,
                                    "invalidPassword": false,
                                    "error": "连接中断正在重连，请重连后重试",
                                    "retryAfterSecs": 0,
                                }),
                            );
                        }
                        if polled_saw_ended && auto_reconnect_req.is_none() {
                            crate::window_mode::on_session_ended_terminal(&app, &st);
                        }
                        for ev in file_events {
                            let _ = app.emit("file://event", &ev);
                        }
                        for ev in terminal_events {
                            let _ = app.emit("terminal://event", &ev);
                        }
                        if let Some(rules) = portmap_update {
                            let _ = app.emit("portmap://update", &rules);
                        }
                        if let Some(info) = latest_active_state {
                            let _ = app.emit("session://active-state", &info);
                        }
                    }
                }

                if negotiated_record.is_some() || !wallpaper_updates.is_empty() {
                    let app_wp = app.clone();
                    let _ = thread::Builder::new()
                        .name("rc-snapshot-persist".to_string())
                        .spawn(move || {
                            let st = app_wp.state::<AppState>();
                            let wallpapers_dir = app_prefs::default_wallpapers_dir();
                            let prefs_path = app_prefs::default_prefs_path();
                            let _io = st.prefs_io_lock.lock().unwrap_or_else(|e| e.into_inner());
                            let _file_lock = config_paths::acquire_file_lock(
                                &prefs_path,
                                Duration::from_secs(2),
                            );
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
                            if let Some((key, name)) = negotiated_record {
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

                if let Some(old) = ended_session {
                    commands::teardown_session(&app, old);
                }
                if let Some((epoch, reason)) = auto_reconnect_req {
                    commands::spawn_auto_reconnect_task(app.clone(), epoch, reason);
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
                    while let Some(upd) = host.handle.as_ref().and_then(|h| h.try_recv_update()) {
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
                        // M8：收到 HostUpdate::Stopped 时无条件回收句柄（工作线程已先清除 running 再推送 Stopped）。
                        stopped_host_handle = host.handle.take();
                        // U-M6：在持有 `st.host` 锁期间按 `host -> lan` 锁序同步撤回广播。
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
                            let app_for_kick = app.clone();
                            let _ = thread::Builder::new()
                                .name("rc-auth-kicked".to_string())
                                .spawn(move || {
                                    commands::force_logout_from_kick(&app_for_kick, zh_reason);
                                });
                            break;
                        }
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

                    // H2：绝不在轮询线程上 drop/join 最后一个旧 SignalClientHandle 引用。
                    if let Some(owned) = Arc::into_inner(client) {
                        let _ = thread::Builder::new()
                            .name("rc-signal-reaper".to_string())
                            .spawn(move || drop(owned));
                    }
                }
            }
        });
}
