//! 多会话轮询批次排空与锁外定向事件分发（P0-3 / P0-5 / P1-8）。
//!
//! 每路并发 `SessionEntry` 拥有独立 [`PolledSessionBatch`]：
//! 1. 先短持 `sessions.read()` 克隆 `Vec<Arc<SessionEntry>>` 并立即释放表锁；
//! 2. 逐条短持单个 `entry.state` 排空队列、更新槽位内缓存与状态机，并立即放锁（绝不同时锁两条 `SessionEntry`）；
//! 3. 锁外按各自 `(sid, handle_gen)` 独立执行主线程 Metal 挂载/缩放、自动适配、端口恢复、定向 `emit_to` 路由、
//!    单应用 `owner_sid` 门控同步及断线自动重连，彻底消除多会话单变量覆盖与串台。

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::thread;

use rc_tools::{FileEvent, PortMapRuleSnapshot, TerminalEvent, TransferStatus};
use rc_ui::metal_attach::Frame;
use rc_ui::session_bridge::{LayerLease, SessionUpdate};
use tauri::{AppHandle, Emitter, Manager};

use crate::state::{self, ActiveSession, AppGateState, AppState, SessionEntry};
use crate::window::labels::has_other_windows_for_session;
use crate::{commands, window};

use super::emit_router;
use super::layer_attach::{attach_layer_on_main_thread, MainThreadLeaseGuard};
use super::poller::{is_cacheable_session_snapshot, sync_network_diagnostics_cache};
use super::proxy_sync::{resolve_disconnect_terminal_info, resolve_ended_terminal_outcome};

/// 单 tick 单路会话最大排空预算，防止某路高吞吐会话（如持续刷屏终端）阻塞其余并发会话与宿主轮询。
const MAX_UPDATES_PER_TICK: usize = 64;
const MAX_FILE_EVENTS_PER_TICK: usize = 64;
const MAX_TERMINAL_EVENTS_PER_TICK: usize = 128;

/// 单路 `SessionEntry` 在单次轮询 tick 内收集的全部锁外待执行动作（P1-8 队列化，绝不跨会话覆盖）。
pub(super) struct PolledSessionBatch {
    pub(super) entry: Arc<SessionEntry>,
    pub(super) sid: u64,
    pub(super) handle_gen: u64,
    pub(super) open_epoch_at_poll: u64,
    pub(super) claim_seq_at_poll: u64,
    pub(super) saw_ended: bool,
    pub(super) updates: Vec<SessionUpdate>,
    pub(super) file_events: Vec<FileEvent>,
    pub(super) terminal_events: Vec<TerminalEvent>,
    pub(super) portmap_update: Option<Vec<PortMapRuleSnapshot>>,
    pub(super) attach_req: Option<(u64, u64, LayerLease, Frame)>,
    pub(super) sync_layer_req: Option<(u64, u64, LayerLease, Frame)>,
    pub(super) auto_fit_req: Option<(u32, u32)>,
    pub(super) emit_active_state: bool,
    pub(super) negotiated_record: Option<(String, String)>,
    pub(super) restore_portmaps_req: Option<(u64, u64, String)>,
    pub(super) wallpaper_updates: Vec<(String, String, String)>,
    pub(super) keychain_sync_op: Option<rc_ui::keychain::KeychainSyncOp>,
    pub(super) desktop_remember_save: Option<(String, zeroize::Zeroizing<String>, u64)>,
    pub(super) desktop_invalid_clear_keys: Option<(String, Option<String>)>,
    pub(super) emit_auto_unlock_cleared: bool,
    pub(super) should_eval_auto_unlock: bool,
    pub(super) password_verify_replies: Vec<crate::state::VerifyPasswordReply>,
    pub(super) desktop_unlock_interrupted_by_reconnect: bool,
    pub(super) ended_session: Option<ActiveSession>,
    pub(super) auto_reconnect_req: Option<(u64, String)>,
}

struct PendingEndedOutcome {
    ended_epoch: u64,
    reason: String,
    effective_recoverable: bool,
    was_disconnecting: bool,
    rec_reason: String,
    rec_ui: Option<rc_ui::ui_error::UiError>,
    ended_upd: SessionUpdate,
}

/// 在单次 `entry.state` 短锁内排空指定槽位的所有增量事件，并将全部锁外副作用打包返回。
pub(super) fn poll_single_session_entry(
    app: &AppHandle,
    st: &AppState,
    entry: &Arc<SessionEntry>,
) -> Option<PolledSessionBatch> {
    let sid = entry.sid;
    let mut updates: Vec<SessionUpdate> = Vec::new();
    let mut file_events: Vec<FileEvent> = Vec::new();
    let mut terminal_events: Vec<TerminalEvent> = Vec::new();
    let mut attach_req: Option<(u64, u64, LayerLease, Frame)> = None;
    let mut sync_layer_req: Option<(u64, u64, LayerLease, Frame)> = None;
    let mut auto_fit_req: Option<(u32, u32)> = None;
    let mut emit_active_state = false;
    let mut negotiated_record: Option<(String, String)> = None;
    let mut restore_portmaps_req: Option<(u64, u64, String)> = None;
    let mut wallpaper_updates: Vec<(String, String, String)> = Vec::new();
    let mut keychain_sync_op: Option<rc_ui::keychain::KeychainSyncOp> = None;
    let mut desktop_remember_save: Option<(String, zeroize::Zeroizing<String>, u64)> = None;
    let mut desktop_invalid_clear_keys: Option<(String, Option<String>)> = None;
    let mut emit_auto_unlock_cleared = false;
    let mut should_eval_auto_unlock = false;
    let mut password_verify_replies: Vec<crate::state::VerifyPasswordReply> = Vec::new();
    let mut desktop_unlock_interrupted_by_reconnect = false;
    let mut auto_reconnect_req: Option<(u64, String)> = None;
    let mut should_cancel_auto_reconnect = false;

    let mut ended_pending: Option<PendingEndedOutcome> = None;

    let (
        handle_gen,
        open_epoch_at_poll,
        claim_seq_at_poll,
        saw_ended,
        ended_session,
        portmap_update,
    ) = {
        let mut slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
        let handle_gen = slot.active.as_ref().map(|a| a.handle_gen)?;
        let cur_epoch = entry.open_epoch.load(Ordering::Acquire);
        let cur_claim_seq = entry.claim_seq.load(Ordering::Acquire);
        let mut saw_ended = false;
        let crate::state::SessionSlotState {
            active: ref mut active_slot,
            auto_unlock: ref mut auto_unlock_sm,
            pending_password_verify: ref mut pending_pw_verify_slot,
            canceled_auto_unlock_replies: ref mut canceled_auto_unlock_replies_slot,
            orphaned_verify_replies: ref mut orphaned_verify_replies_slot,
            ..
        } = *slot;
        let active = active_slot.as_mut()?;
        let mut disallow_auto_reconnect = false;
        let mut saw_preempted = false;
        let mut saw_busy_controlled = false;
        let mut clear_terminal_error = false;
        let mut clear_auto_reconnect_status = false;
        let mut host_version_update: Option<rc_ui::updater::RemoteHostVersion> = None;
        let mut terminal_error_to_record: Option<(u64, String, Option<rc_ui::ui_error::UiError>)> =
            None;
        let mut updated_params: Option<(bool, state::ActiveSessionMeta)> = None;

        for _ in 0..MAX_UPDATES_PER_TICK {
            let Some(mut upd) = active.handle.try_recv_update() else {
                break;
            };
            sync_network_diagnostics_cache(active, &upd);
            super::poller::sync_host_screen_state_cache(active, &upd);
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
                    active.meta.peer_cert_fingerprint = peer_cert_fingerprint.clone();
                    active.last_codec_choice_state = None;
                    entry.auto_reconnect_attempts.store(0, Ordering::Release);
                    clear_auto_reconnect_status = true;
                    clear_terminal_error = true;
                    emit_active_state = true;
                    should_eval_auto_unlock = true;
                    if !active.meta.device_key.is_empty() {
                        negotiated_record = Some((
                            active.meta.device_key.clone(),
                            active.meta.device_name.clone(),
                        ));
                    }
                    if !active.watch_only && !active.portmaps_restored {
                        active.portmaps_restored = true;
                        let restore_key = if !active.meta.device_key.trim().is_empty() {
                            active.meta.device_key.trim().to_string()
                        } else {
                            active.meta.target.trim().to_string()
                        };
                        if !restore_key.is_empty() {
                            restore_portmaps_req = Some((sid, handle_gen, restore_key));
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
                            active
                                .handle
                                .send(rc_ui::session_bridge::SessionCommand::StageRect {
                                    width: eff_w,
                                    height: eff_h,
                                });
                        }
                        if let Some(lease) = active.handle.layer_lease() {
                            if let Some(req) = active.begin_attach(lease, fallback) {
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
                    updated_params = Some((active.watch_only, active.meta.clone()));
                    emit_active_state = true;
                    should_eval_auto_unlock = true;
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
                        active
                            .handle
                            .send(rc_ui::session_bridge::SessionCommand::StageRect {
                                width: eff_w,
                                height: eff_h,
                            });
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
                    if !paused {
                        should_eval_auto_unlock = true;
                    }
                    emit_active_state = true;
                }
                SessionUpdate::Reconnecting { .. } => {
                    active.meta.phase = "reconnecting".to_string();
                    active.meta.connected = false;
                    active.last_negotiated = None;
                    active.last_codec_choice_state = None;
                    active.terminal_auto_unlock_in_flight = false;
                    active.terminal_unlock_seq = entry.next_terminal_unlock_seq();
                    active.clear_pending_terminal_remember();
                    if active.desktop_unlock_in_flight
                        || active.desktop_unlock_auto_in_flight
                        || auto_unlock_sm.is_auto_in_flight()
                    {
                        desktop_unlock_interrupted_by_reconnect = true;
                        emit_auto_unlock_cleared = true;
                    }
                    auto_unlock_sm.on_reconnected(handle_gen);
                    *pending_pw_verify_slot = None;
                    *canceled_auto_unlock_replies_slot = 0;
                    *orphaned_verify_replies_slot = 0;
                    active.host_screen_state = None;
                    active.desktop_unlock_in_flight = false;
                    active.desktop_unlock_auto_in_flight = false;
                    active.desktop_unlock_seq = entry.next_desktop_unlock_seq();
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
                                sync_layer_req = Some((sid, handle_gen, lease, eff));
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
                ref upd_cache @ SessionUpdate::CodecChoiceState(_) => {
                    active.last_codec_choice_state = Some(upd_cache.clone());
                }
                SessionUpdate::Wallpaper { data_url } => {
                    if !active.meta.device_key.is_empty() {
                        wallpaper_updates.push((
                            active.meta.device_key.clone(),
                            active.meta.device_name.clone(),
                            data_url,
                        ));
                    }
                    continue;
                }
                SessionUpdate::HostVersion(ref hv) => {
                    host_version_update = Some(hv.clone());
                }
                SessionUpdate::HostScreenState { .. } => {
                    // 已由循环首部的 `sync_host_screen_state_cache` 同步写入 `active.host_screen_state`。
                    should_eval_auto_unlock = true;
                }
                SessionUpdate::VerifySystemPasswordResult {
                    ok,
                    invalid_password,
                    ref error,
                    retry_after_secs,
                } => {
                    password_verify_replies.push(crate::state::VerifyPasswordReply {
                        ok,
                        invalid_password,
                        error: error.clone(),
                        retry_after_secs,
                    });
                    continue;
                }
                SessionUpdate::ToolPermissionsUpdated(perms) => {
                    active.meta.tool_permissions = perms.into();
                    active.terminal_lock_state.allow_terminal = perms.allow_terminal;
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
                    active.set_terminal_cooldown(retry_after_secs, std::time::Instant::now());
                    if required && !unlocked {
                        active.clear_pending_terminal_remember();
                    }
                    if !required || unlocked {
                        active.terminal_cooldown_until = None;
                        active.terminal_auto_unlock_in_flight = false;
                        active.terminal_unlock_seq = entry.next_terminal_unlock_seq();
                        should_eval_auto_unlock = true;
                    }
                }
                SessionUpdate::TerminalUnlockResult {
                    ok,
                    ref error,
                    retry_after_secs,
                } => {
                    let _ = error;
                    let was_auto =
                        std::mem::replace(&mut active.terminal_auto_unlock_in_flight, false);
                    let cred_keys = commands::auto_unlock::session_cred_keys(active);
                    if ok {
                        active.terminal_lock_state.required = false;
                        active.terminal_lock_state.unlocked = true;
                        active.set_terminal_cooldown(0, std::time::Instant::now());
                        if let Some((save_dk, pw)) = active.pending_terminal_remember.take() {
                            rc_ui::keychain::KeychainSyncOp::set_latest(
                                &mut keychain_sync_op,
                                rc_ui::keychain::KeychainSyncOp::Save(
                                    save_dk.as_str().to_string(),
                                    pw,
                                ),
                            );
                        }
                    } else {
                        active.set_terminal_cooldown(retry_after_secs, std::time::Instant::now());
                        active.clear_pending_terminal_remember();
                        if was_auto {
                            if let Some((canonical_dk, legacy_dk)) = cred_keys {
                                desktop_invalid_clear_keys = Some((canonical_dk, legacy_dk));
                            }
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
                    let _ = error;
                    let disp =
                        auto_unlock_sm.on_unlock_result(ok, already_unlocked, invalid_password);
                    if !disp.was_auto && *canceled_auto_unlock_replies_slot > 0 {
                        *canceled_auto_unlock_replies_slot -= 1;
                        active.set_terminal_cooldown(
                            if ok { 0 } else { retry_after_secs },
                            std::time::Instant::now(),
                        );
                        continue;
                    }
                    active.set_terminal_cooldown(
                        if ok { 0 } else { retry_after_secs },
                        std::time::Instant::now(),
                    );
                    active.desktop_unlock_in_flight = false;
                    let was_saved_btn =
                        std::mem::replace(&mut active.desktop_unlock_auto_in_flight, false);
                    if disp.was_auto {
                        emit_auto_unlock_cleared = true;
                    }
                    let cred_keys = commands::auto_unlock::session_cred_keys(active);
                    if ok && !already_unlocked {
                        if let Some((save_dk, pw)) = active.pending_desktop_remember.take() {
                            let clear_epoch = st.cred_clear_epoch.load(Ordering::Acquire);
                            desktop_remember_save =
                                Some((save_dk.as_str().to_string(), pw, clear_epoch));
                        }
                    } else {
                        active.clear_pending_desktop_remember();
                        let should_del = disp.should_delete_saved_password
                            || (!ok && was_saved_btn && invalid_password);
                        if should_del {
                            if let Some((canonical_dk, legacy_dk)) = cred_keys {
                                desktop_invalid_clear_keys = Some((canonical_dk, legacy_dk));
                            }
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
                        let (rec_reason, rec_ui) = resolve_disconnect_terminal_info(
                            reason,
                            preempted,
                            busy_controlled,
                            ui_error.as_ref(),
                        );
                        terminal_error_to_record = Some((cur_epoch, rec_reason, rec_ui));
                        should_cancel_auto_reconnect = true;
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
                    // 严禁在持有 entry.state（Level 3）时调用 gate_state()（Level 1）或 dock_proxies / webview_windows；
                    // 捕获终态信息留待释放 entry.state 后再判定自动重连与终态落盘。
                    ended_pending = Some(PendingEndedOutcome {
                        ended_epoch: cur_epoch,
                        reason: reason.clone(),
                        effective_recoverable,
                        was_disconnecting: active.disconnecting,
                        rec_reason,
                        rec_ui,
                        ended_upd: upd,
                    });
                    break;
                }
                _ => {}
            }
            if matches!(upd, SessionUpdate::Negotiated { .. }) {
                active.last_negotiated = Some(upd.clone());
            }
            updates.push(upd);
        }
        for _ in 0..MAX_FILE_EVENTS_PER_TICK {
            let Some(ev) = active.handle.try_recv_file_event() else {
                break;
            };
            file_events.push(ev);
        }
        for _ in 0..MAX_TERMINAL_EVENTS_PER_TICK {
            let Some(ev) = active.handle.try_recv_terminal_event() else {
                break;
            };
            terminal_events.push(ev);
        }
        let mut portmap_update = active.handle.take_portmap_update();

        if clear_auto_reconnect_status {
            slot.auto_reconnect_status = None;
        }
        if clear_terminal_error {
            slot.last_terminal_error = None;
        }
        if let Some(hv) = host_version_update {
            slot.host_version = Some((handle_gen, hv));
        }
        if let Some((ep, reason, ui_err)) = terminal_error_to_record {
            if entry.open_epoch.load(Ordering::Acquire) == ep {
                slot.last_terminal_error = Some((ep, reason, ui_err));
            }
        }
        if let Some((w, m)) = updated_params {
            slot.last_session_params = Some((w, m));
        }

        let ended_session = if saw_ended {
            let taken = slot.active.take();
            slot.last_session_update = None;
            slot.host_version = None;
            slot.pending_portmap_conflicts.clear();
            slot.pending_password_verify = None;
            slot.canceled_auto_unlock_replies = 0;
            slot.orphaned_verify_replies = 0;
            if slot.auto_unlock.on_cancel_auto_unlock().was_in_flight {
                emit_auto_unlock_cleared = true;
            }
            portmap_update = Some(Vec::new());
            taken
        } else {
            if let Some(latest) = updates
                .iter()
                .rev()
                .find(|u| is_cacheable_session_snapshot(u))
            {
                slot.last_session_update = Some((handle_gen, latest.clone()));
            }
            None
        };
        (
            handle_gen,
            cur_epoch,
            cur_claim_seq,
            saw_ended,
            ended_session,
            portmap_update,
        )
    };

    if let Some(PendingEndedOutcome {
        ended_epoch,
        reason,
        effective_recoverable,
        was_disconnecting,
        rec_reason,
        rec_ui,
        ended_upd,
    }) = ended_pending
    {
        let has_session_wins = has_other_windows_for_session(app, st, sid, "");
        let should_auto_reconnect = effective_recoverable
            && !was_disconnecting
            && !st.is_quitting()
            && st.gate_state() == AppGateState::Authenticated
            && has_session_wins;
        if should_auto_reconnect {
            auto_reconnect_req = Some((ended_epoch, reason));
        } else {
            if !was_disconnecting && !effective_recoverable {
                entry.record_terminal_error_with_ui_if_epoch(ended_epoch, rec_reason, rec_ui);
                should_cancel_auto_reconnect = true;
            }
            emit_active_state = true;
            updates.push(ended_upd);
        }
    }

    if should_cancel_auto_reconnect {
        commands::cancel_entry_auto_reconnect(st, entry);
    }
    if saw_ended {
        st.clear_active_input_if_gen(sid, handle_gen);
    }

    Some(PolledSessionBatch {
        entry: Arc::clone(entry),
        sid,
        handle_gen,
        open_epoch_at_poll,
        claim_seq_at_poll,
        saw_ended,
        updates,
        file_events,
        terminal_events,
        portmap_update,
        attach_req,
        sync_layer_req,
        auto_fit_req,
        emit_active_state,
        negotiated_record,
        restore_portmaps_req,
        wallpaper_updates,
        keychain_sync_op,
        desktop_remember_save,
        desktop_invalid_clear_keys,
        emit_auto_unlock_cleared,
        should_eval_auto_unlock,
        password_verify_replies,
        desktop_unlock_interrupted_by_reconnect,
        ended_session,
        auto_reconnect_req,
    })
}

/// 在释放全部会话锁后执行单路 [`PolledSessionBatch`] 的主线程挂载、定向事件推送与收尾动作。
pub(super) fn dispatch_polled_session_batch(
    app: &AppHandle,
    st: &AppState,
    batch: PolledSessionBatch,
    negotiated_records: &mut Vec<(String, String)>,
    wallpaper_updates: &mut Vec<(String, String, String)>,
) {
    let sid = batch.sid;
    let handle_gen = batch.handle_gen;
    if let Some(rec) = batch.negotiated_record {
        negotiated_records.push(rec);
    }
    wallpaper_updates.extend(batch.wallpaper_updates);

    if batch.ended_session.is_none() {
        if let Some((pm_sid, pm_gen, pm_key)) = batch.restore_portmaps_req {
            let app_for_pm = app.clone();
            let _ = thread::Builder::new()
                .name("rc-portmap-restore".to_string())
                .spawn(move || {
                    let st_pm = app_for_pm.state::<AppState>();
                    commands::restore_saved_portmaps_for_session(
                        &app_for_pm,
                        &st_pm,
                        pm_sid,
                        pm_gen,
                        &pm_key,
                    );
                });
        }
        if let Some((fw, fh)) = batch.auto_fit_req {
            let app_for_fit = app.clone();
            let _ = app.run_on_main_thread(move || {
                let _ = window::fit_session_window_to_video(&app_for_fit, sid, fw, fh, false);
            });
        }
        if let Some((req_sid, req_gen, lease, frame)) = batch.attach_req {
            attach_layer_on_main_thread(app, req_sid, req_gen, lease, frame);
        } else if let Some((req_sid, req_gen, lease, eff_frame)) = batch.sync_layer_req {
            let app_for_sync = app.clone();
            let lease = MainThreadLeaseGuard::new(lease);
            let _ = app.run_on_main_thread(move || {
                let st_sync = app_for_sync.state::<AppState>();
                if let Some(entry_sync) = st_sync.get_session_entry(req_sid) {
                    if entry_sync.should_sync_layer_on_main_thread(req_gen, &lease) {
                        let _ = rc_ui::metal_attach::sync_leased_layer_frame(&lease, eff_frame);
                    }
                }
            });
        }
    }

    if let Some(op) = batch.keychain_sync_op {
        st.keychain.enqueue_sync(op);
    }
    if let Some((canonical_dk, pw, saved_epoch)) = batch.desktop_remember_save {
        let app_save = app.clone();
        tauri::async_runtime::spawn_blocking(move || {
            let st_save = app_save.state::<AppState>();
            if st_save.require_authenticated().is_err()
                || st_save.is_client_locked()
                || st_save.cred_clear_epoch.load(Ordering::Acquire) != saved_epoch
            {
                return;
            }
            if st_save
                .keychain
                .save_password(canonical_dk.clone(), pw)
                .is_ok()
            {
                if st_save.require_authenticated().is_ok()
                    && !st_save.is_client_locked()
                    && st_save.cred_clear_epoch.load(Ordering::Acquire) == saved_epoch
                {
                    let _ = commands::auto_unlock::persist_device_auto_unlock_pref(&st_save, |p| {
                        p.set_auto_unlock_for_device(&canonical_dk, true)
                    });
                } else {
                    let _ = st_save.keychain.delete_password(canonical_dk);
                }
            }
        });
    }
    if let Some((canonical_dk, legacy_dk)) = batch.desktop_invalid_clear_keys {
        let app_del = app.clone();
        tauri::async_runtime::spawn_blocking(move || {
            let st_del = app_del.state::<AppState>();
            commands::auto_unlock::clear_device_auto_unlock_and_keychain_keys(
                &st_del,
                &canonical_dk,
                legacy_dk.as_deref(),
            );
        });
    }
    if batch.emit_auto_unlock_cleared {
        commands::auto_unlock::emit_auto_unlock_state(app, sid, false, true, None);
    }
    for reply in batch.password_verify_replies {
        commands::auto_unlock::deliver_password_verify_result(
            &batch.entry,
            handle_gen,
            reply.ok,
            reply.invalid_password,
            reply.error,
            reply.retry_after_secs,
        );
    }
    if batch.should_eval_auto_unlock && batch.ended_session.is_none() {
        commands::auto_unlock::evaluate_auto_unlock_for_session(app, st, sid);
    }

    let should_emit =
        batch
            .entry
            .resolve_update_emit(handle_gen, batch.open_epoch_at_poll, batch.saw_ended);
    if should_emit {
        let mut security_dirty = false;
        let mut wm_state_dirty = false;
        let update_cache_if_live =
            |f: &mut dyn FnMut(&mut crate::window_mode::WindowModeCache, bool)| -> bool {
                let slot = batch.entry.state.lock().unwrap_or_else(|e| e.into_inner());
                let Some(active) = slot
                    .active
                    .as_ref()
                    .filter(|a| a.handle_gen == handle_gen && !a.disconnecting)
                else {
                    return false;
                };
                if batch.entry.open_epoch.load(Ordering::Acquire) != batch.open_epoch_at_poll {
                    return false;
                }
                let watch_only = active.watch_only;
                let mut caches = st
                    .window_mode
                    .caches
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                f(caches.entry_mut(sid), watch_only);
                true
            };
        for upd in batch.updates {
            if crate::window_mode::handle_window_session_update(app, st, sid, handle_gen, &upd) {
                continue;
            }
            match &upd {
                SessionUpdate::HostScreenState {
                    locked,
                    login_window,
                    username,
                    supports_desktop_unlock,
                    ..
                } => {
                    if update_cache_if_live(&mut |cache, _| {
                        cache.host_screen_locked = *locked;
                        cache.host_login_window = *login_window;
                        cache.host_lock_username = username.clone();
                        cache.supports_desktop_unlock = *supports_desktop_unlock;
                    }) {
                        st.dock_proxies
                            .set_host_screen_locked_for_session(sid, *locked || *login_window);
                        security_dirty = true;
                    }
                }
                SessionUpdate::PrivacyState {
                    mode,
                    preset,
                    supported,
                } => {
                    if update_cache_if_live(&mut |cache, _| {
                        cache.privacy_mode = mode.clone();
                        cache.privacy_preset = preset.clone();
                        cache.privacy_supported = *supported;
                    }) {
                        security_dirty = true;
                    }
                }
                SessionUpdate::HostMuteState { muted, .. } => {
                    if update_cache_if_live(&mut |cache, _| {
                        cache.host_system_muted = *muted;
                    }) {
                        security_dirty = true;
                    }
                }
                SessionUpdate::Negotiated {
                    transport,
                    peer_cert_fingerprint,
                    ..
                } => {
                    if update_cache_if_live(&mut |cache, _| {
                        cache.transport_label = transport.clone();
                        cache.peer_fingerprint = peer_cert_fingerprint.clone();
                    }) {
                        security_dirty = true;
                    }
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
                            "sessionId": sid,
                            "ok": ok,
                            "alreadyUnlocked": already_unlocked,
                            "invalidPassword": invalid_password,
                            "error": error,
                            "retryAfterSecs": retry_after_secs,
                        }),
                    );
                }
                SessionUpdate::DisplayConfig { display_hidpi, .. } => {
                    let mut changed = false;
                    if update_cache_if_live(&mut |cache, watch_only| {
                        if cache.host_display_hidpi != Some(*display_hidpi) {
                            cache.host_display_hidpi = Some(*display_hidpi);
                            changed = true;
                        }
                        if crate::window_mode::reconcile_auto_display_scheme(cache, watch_only) {
                            changed = true;
                        }
                    }) && changed
                    {
                        wm_state_dirty = true;
                    }
                }
                SessionUpdate::VirtualDisplayError { message } => {
                    crate::window_mode::handle_virtual_display_error(
                        app, st, sid, handle_gen, message,
                    );
                }
                _ => {}
            }
            if batch.entry.open_epoch.load(Ordering::Acquire) == batch.open_epoch_at_poll {
                match &upd {
                    SessionUpdate::Reconnecting {
                        attempt,
                        max_attempts,
                        ..
                    } => {
                        st.dock_proxies.set_reconnecting_for_session(
                            sid,
                            true,
                            *attempt,
                            *max_attempts,
                        );
                    }
                    SessionUpdate::Negotiated { .. } => {
                        st.dock_proxies
                            .set_reconnecting_for_session(sid, false, 0, 0);
                        #[cfg(target_os = "macos")]
                        if let Some(caps_on) = st.sync_local_caps_lock_to_session(sid, true) {
                            emit_router::emit_caps_lock_baseline(app, sid, caps_on);
                        }
                    }
                    SessionUpdate::MediaResumed { .. } => {
                        #[cfg(target_os = "macos")]
                        if let Some(caps_on) = st.sync_local_caps_lock_to_session(sid, true) {
                            emit_router::emit_caps_lock_baseline(app, sid, caps_on);
                        }
                    }
                    _ => {}
                }
                if matches!(upd, SessionUpdate::CursorShapeState { .. })
                    && st.dock_proxies.has_active_proxies_for_session(sid)
                {
                    crate::window_mode::events::forward_cursor_shape_to_proxies(st, sid, &upd);
                }
            }
            emit_router::emit_session_update(app, sid, &upd, None);
        }
        if security_dirty
            && batch.entry.open_epoch.load(Ordering::Acquire) == batch.open_epoch_at_poll
        {
            crate::window_mode::security::sync_security_state_for_session(app, st, sid);
        } else if wm_state_dirty
            && batch.entry.open_epoch.load(Ordering::Acquire) == batch.open_epoch_at_poll
        {
            let snap = st
                .window_mode
                .snapshot_incremental_for_session(&st.dock_proxies, sid);
            let _ = app.emit("window-mode://state", &snap);
        }
        if batch.desktop_unlock_interrupted_by_reconnect {
            let _ = app.emit_to(
                "main",
                "window-mode://desktop-unlock-result",
                serde_json::json!({
                    "sessionId": sid,
                    "ok": false,
                    "alreadyUnlocked": false,
                    "invalidPassword": false,
                    "error": "连接中断正在重连，请重连后重试",
                    "retryAfterSecs": 0,
                }),
            );
        }
        for ev in coalesce_file_events(batch.file_events) {
            emit_router::emit_file_event(app, sid, &ev);
        }
        for ev in batch.terminal_events {
            emit_router::emit_terminal_event(app, sid, &ev);
        }
        if let Some(rules) = batch.portmap_update {
            emit_router::emit_portmap_update(app, sid, &rules);
        }
        if batch.emit_active_state {
            emit_router::emit_active_sessions_snapshot(app, st, Some(sid));
        }
    }

    if let Some(old) = batch.ended_session {
        commands::teardown_session(app, old);
    }
    if let Some((epoch, reason)) = batch.auto_reconnect_req {
        commands::spawn_auto_reconnect_task(app.clone(), sid, epoch, reason);
    } else if batch.saw_ended {
        // 在后台阻塞池先清理该会话残留单应用代理，再原子回收无关联窗口的空槽，绝不阻塞共享会话轮询线程。
        let app_wm = app.clone();
        let entry_wm = Arc::clone(&batch.entry);
        let expected_epoch = batch.open_epoch_at_poll;
        let expected_claim_seq = batch.claim_seq_at_poll;
        tauri::async_runtime::spawn_blocking(move || {
            if entry_wm.open_epoch.load(Ordering::Acquire) != expected_epoch
                || entry_wm.claim_seq.load(Ordering::Acquire) != expected_claim_seq
            {
                return;
            }
            let st_wm = app_wm.state::<AppState>();
            crate::window_mode::on_session_ended_terminal(&app_wm, &st_wm, sid);
            if commands::session::cleanup_empty_slot_if_unused(
                &app_wm,
                &st_wm,
                &entry_wm,
                expected_epoch,
                expected_claim_seq,
            ) {
                emit_router::emit_active_sessions_snapshot(&app_wm, &st_wm, Some(sid));
            }
        });
    }
}

/// 合并单 tick 内同一传输任务的冗余 `Active` 进度事件，降低前端 IPC 洪水：
/// - 同一 `transfer.id` 连续活跃进度仅保留最新快照；
/// - 任何终态（`Done` / `Failed` / `Cancelled`）永不丢弃且不跨越终态重排；
/// - 所有非传输事件（`RemoteDir` / `MkdirResult` / `DeleteResult` / `RenameResult`）严格保持原 FIFO 顺序。
pub(crate) fn coalesce_file_events(events: Vec<FileEvent>) -> Vec<FileEvent> {
    let mut out = Vec::with_capacity(events.len());
    let mut last_active_idx: HashMap<u64, usize> = HashMap::new();
    for ev in events {
        match ev {
            FileEvent::TransferUpdated(item) => {
                if item.status == TransferStatus::Active {
                    if let Some(&idx) = last_active_idx.get(&item.id) {
                        out[idx] = FileEvent::TransferUpdated(item);
                    } else {
                        let idx = out.len();
                        last_active_idx.insert(item.id, idx);
                        out.push(FileEvent::TransferUpdated(item));
                    }
                } else {
                    last_active_idx.remove(&item.id);
                    out.push(FileEvent::TransferUpdated(item));
                }
            }
            other => {
                out.push(other);
            }
        }
    }
    out
}
