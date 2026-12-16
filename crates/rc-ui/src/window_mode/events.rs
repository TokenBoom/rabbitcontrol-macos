//! 会话生命周期绑定、单应用 `SessionUpdate::Window*` 事件转发与重连自动重放。

#![deny(unsafe_code)]
#![deny(missing_docs)]

use std::collections::HashSet;
use std::sync::Arc;

use rc_dock_proxy_macos::{DockProxyCoordinator, DockProxyError, RemoteNotificationRequest};
use rc_ui::display_ctrl::{
    base64_decode, DisplayControlMsg, WindowAudioMode, WindowDisplaySchemeMode, WindowTopologyItem,
    WindowTopologyState, MAX_APP_ICONS_PER_REQUEST,
};
use rc_ui::session_bridge::{SessionCommand, SessionHandle, SessionUpdate};
use tauri::{AppHandle, Emitter, Manager};

use crate::state::AppState;

use super::WindowModeCache;

/// 判定一条 [`SessionUpdate`] 是否属于单应用窗口模式事件（不覆盖 `last_session_update` 顶层连接态快照）。
#[must_use]
pub(crate) fn is_window_mode_update(upd: &SessionUpdate) -> bool {
    matches!(
        upd,
        SessionUpdate::WindowModeCapabilities(_)
            | SessionUpdate::WindowAppsList { .. }
            | SessionUpdate::WindowAppIcons { .. }
            | SessionUpdate::WindowLiveIcon { .. }
            | SessionUpdate::WindowOpenResult { .. }
            | SessionUpdate::WindowTopology { .. }
            | SessionUpdate::WindowNotification { .. }
            | SessionUpdate::WindowBadge { .. }
            | SessionUpdate::WindowDropEvent(_)
    )
}

/// 在 `activate_session_with_cfg` 中带 `(expected_epoch, handle_gen)` 守卫绑定单应用窗口模式，
/// 杜绝并发重连/断开竞争导致旧会话覆盖新会话 `watch_only` 门禁或重建幽灵缓存（P1-2）。
#[allow(clippy::too_many_arguments)]
pub(crate) fn on_session_attached_for_epoch(
    st: &AppState,
    entry: &Arc<crate::state::SessionEntry>,
    expected_epoch: u64,
    handle_gen: u64,
    handle: &SessionHandle,
    watch_only: bool,
    device_key: &str,
    device_name: &str,
    pref_lock_on_exit: bool,
    pref_restore_audio: bool,
    pref_privacy_preset: String,
    pref_window_display_scheme: super::ResolvedDisplayScheme,
) {
    use std::sync::atomic::Ordering;

    let sid = entry.sid;
    if sid == 0 || entry.open_epoch.load(Ordering::Acquire) != expected_epoch {
        return;
    }
    let next_device_key = (!device_key.trim().is_empty()).then(|| device_key.trim().to_string());
    // 在标准 `entry.state (Level 3) -> window_mode.caches (Level 4)` 锁序内原子核验 `(open_epoch, handle_gen)` 后写入缓存。
    let proxy_sec = {
        let slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
        if entry.open_epoch.load(Ordering::Acquire) != expected_epoch
            || !slot
                .active
                .as_ref()
                .is_some_and(|a| a.handle_gen == handle_gen && !a.disconnecting)
        {
            return;
        }
        let mut caches = st
            .window_mode
            .caches
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let cache = caches.entry_mut(sid);
        let is_same_device_reconnect = cache.session_id == Some(sid)
            && cache.device_key == next_device_key
            && !cache.desired_open_apps.is_empty();
        super::WindowModeRuntime::reset_cache_for_new_session(cache);
        cache.session_id = Some(sid);
        cache.device_key = next_device_key;
        if !is_same_device_reconnect {
            cache.display_scheme = pref_window_display_scheme.scheme;
            cache.display_scheme_auto = false;
            cache.display_scheme_explicit = pref_window_display_scheme.explicit;
            super::bump_display_scheme_rev(cache);
        }
        cache.lock_on_exit = pref_lock_on_exit;
        cache.host_restore_audio_on_exit = pref_restore_audio;
        cache.privacy_preset = pref_privacy_preset;
        rc_dock_proxy_macos::ProxySecurityState {
            privacy_mode: cache.privacy_mode.clone(),
            privacy_preset: cache.privacy_preset.clone(),
            privacy_supported: cache.privacy_supported,
            host_muted: cache.host_system_muted,
            restore_audio_on_exit: pref_restore_audio,
            lock_on_exit: pref_lock_on_exit,
            transport_label: cache.transport_label.clone(),
            peer_fingerprint: cache.peer_fingerprint.clone(),
            can_desktop_unlock: cache.supports_desktop_unlock && !watch_only,
        }
    };
    if entry.open_epoch.load(Ordering::Acquire) != expected_epoch {
        return;
    }
    handle.set_window_frame_sink(Some(
        DockProxyCoordinator::make_window_frame_sink_for_session(Arc::clone(&st.dock_proxies), sid),
    ));
    st.dock_proxies.set_watch_only_for_session(sid, watch_only);
    st.dock_proxies.set_remote_device_name_for_session(
        sid,
        (!device_name.trim().is_empty()).then(|| device_name.trim().to_string()),
    );
    st.dock_proxies
        .set_reconnecting_for_session(sid, false, 0, 0);
    st.dock_proxies
        .set_host_screen_locked_for_session(sid, false);
    st.dock_proxies
        .set_security_state_for_session(sid, proxy_sec);
    // 复核并发 epoch 切换：若期间已被更高代次的会话接管，强制收敛为最新 `watch_only` 防止安全降级；
    // 若目标会话已无活跃句柄且未处于新建/重连中，在独立后台线程二次核验 `(observed_epoch, slot.active)` 后再静默清理，
    // 绝不阻塞调用线程、不依赖 Tokio 运行时、也不误杀后来激活的新代次代理。
    let observed_epoch = entry.open_epoch.load(Ordering::Acquire);
    if observed_epoch != expected_epoch {
        enum EpochDriftAction {
            ConvergeWatchOnly(bool),
            ShutdownIfStillIdle,
            Skip,
        }
        let action = {
            let slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(active) = slot.active.as_ref() {
                EpochDriftAction::ConvergeWatchOnly(active.watch_only)
            } else if entry.is_connecting_current_epoch() || entry.is_auto_reconnect_active() {
                match slot.last_session_params.as_ref() {
                    Some((w, _)) => EpochDriftAction::ConvergeWatchOnly(*w),
                    None => EpochDriftAction::Skip,
                }
            } else {
                EpochDriftAction::ShutdownIfStillIdle
            }
        };
        match action {
            EpochDriftAction::ConvergeWatchOnly(w) => {
                st.dock_proxies.set_watch_only_for_session(sid, w);
            }
            EpochDriftAction::ShutdownIfStillIdle => {
                let proxies = Arc::clone(&st.dock_proxies);
                let entry_bg = Arc::clone(entry);
                let _ = std::thread::Builder::new()
                    .name("rc-dock-shutdown".to_string())
                    .spawn(move || {
                        enum BgAction {
                            ConvergeWatchOnly(bool),
                            Shutdown,
                            Skip,
                        }
                        let bg = {
                            let slot = entry_bg.state.lock().unwrap_or_else(|e| e.into_inner());
                            if let Some(active) = slot.active.as_ref() {
                                BgAction::ConvergeWatchOnly(active.watch_only)
                            } else if entry_bg.is_connecting_current_epoch()
                                || entry_bg.is_auto_reconnect_active()
                            {
                                match slot.last_session_params.as_ref() {
                                    Some((w, _)) => BgAction::ConvergeWatchOnly(*w),
                                    None => BgAction::Skip,
                                }
                            } else if entry_bg.open_epoch.load(Ordering::Acquire) == observed_epoch
                            {
                                BgAction::Shutdown
                            } else {
                                BgAction::Skip
                            }
                        };
                        match bg {
                            BgAction::ConvergeWatchOnly(w) => {
                                proxies.set_watch_only_for_session(sid, w);
                            }
                            BgAction::Shutdown => {
                                proxies.shutdown_session_silent(sid);
                            }
                            BgAction::Skip => {}
                        }
                    });
            }
            EpochDriftAction::Skip => {}
        }
    }
}

/// 新建或重连会话在释放 `entry.state` 锁后绑定该 `sid` 专属的单应用视频帧接收器、复位会话缓存并同步代理协调器。
///
/// 每路会话（`sid > 0`）独立拥有各自的 `WindowModeCache` 与 `DockProxyCoordinator` 会话视图，多设备并发互不干扰。
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn on_session_attached(
    st: &AppState,
    handle: &SessionHandle,
    watch_only: bool,
    sid: u64,
    device_key: &str,
    device_name: &str,
    pref_lock_on_exit: bool,
    pref_restore_audio: bool,
    pref_privacy_preset: String,
    pref_window_display_scheme: super::ResolvedDisplayScheme,
) {
    if sid == 0 {
        return;
    }
    handle.set_window_frame_sink(Some(
        DockProxyCoordinator::make_window_frame_sink_for_session(Arc::clone(&st.dock_proxies), sid),
    ));
    let next_device_key = (!device_key.trim().is_empty()).then(|| device_key.trim().to_string());
    let proxy_sec = {
        let mut caches = st
            .window_mode
            .caches
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let cache = caches.entry_mut(sid);
        let is_same_device_reconnect = cache.session_id == Some(sid)
            && cache.device_key == next_device_key
            && !cache.desired_open_apps.is_empty();
        super::WindowModeRuntime::reset_cache_for_new_session(cache);
        cache.session_id = Some(sid);
        cache.device_key = next_device_key;
        if !is_same_device_reconnect {
            cache.display_scheme = pref_window_display_scheme.scheme;
            cache.display_scheme_auto = false;
            cache.display_scheme_explicit = pref_window_display_scheme.explicit;
            super::bump_display_scheme_rev(cache);
        }
        cache.lock_on_exit = pref_lock_on_exit;
        cache.host_restore_audio_on_exit = pref_restore_audio;
        cache.privacy_preset = pref_privacy_preset;
        rc_dock_proxy_macos::ProxySecurityState {
            privacy_mode: cache.privacy_mode.clone(),
            privacy_preset: cache.privacy_preset.clone(),
            privacy_supported: cache.privacy_supported,
            host_muted: cache.host_system_muted,
            restore_audio_on_exit: pref_restore_audio,
            lock_on_exit: pref_lock_on_exit,
            transport_label: cache.transport_label.clone(),
            peer_fingerprint: cache.peer_fingerprint.clone(),
            can_desktop_unlock: cache.supports_desktop_unlock && !watch_only,
        }
    };
    st.dock_proxies.set_watch_only_for_session(sid, watch_only);
    st.dock_proxies.set_remote_device_name_for_session(
        sid,
        (!device_name.trim().is_empty()).then(|| device_name.trim().to_string()),
    );
    st.dock_proxies
        .set_reconnecting_for_session(sid, false, 0, 0);
    st.dock_proxies
        .set_host_screen_locked_for_session(sid, false);
    st.dock_proxies
        .set_security_state_for_session(sid, proxy_sec);
}

/// 会话终态结束时的纯状态清理逻辑（`sid > 0` 仅清理该会话；`sid == 0` 全量清理）。
pub(crate) fn on_session_ended_terminal_state(
    st: &AppState,
    sid: u64,
) -> (bool, super::WindowModeStateSnapshot) {
    let is_connecting = sid != 0
        && st
            .get_session_entry(sid)
            .is_some_and(|e| e.is_connecting_current_epoch());
    if !is_connecting {
        st.window_mode.clear_picker_if_sid(sid);
    }
    st.window_mode.clear_session_runtime(sid);
    let had_proxies = if sid == 0 {
        st.dock_proxies.shutdown_all_silent()
    } else {
        st.dock_proxies.shutdown_session_silent(sid)
    };
    let snap = st
        .window_mode
        .snapshot_incremental_for_session(&st.dock_proxies, sid);
    (had_proxies, snap)
}

/// 在会话终态结束（非自动重连中）或重连彻底耗尽时清理归属该 `sid` 的 Dock 代理与窗口模式缓存（LIFE-P1-1）。
pub(crate) fn on_session_ended_terminal(app: &AppHandle, st: &AppState, sid: u64) {
    let (had_proxies, snap) = on_session_ended_terminal_state(st, sid);
    if had_proxies || sid == 0 {
        let _ = app.emit(
            "window-mode://active-apps",
            serde_json::json!({
                "sessionId": sid,
                "apps": Vec::<String>::new(),
            }),
        );
    }
    let _ = app.emit("window-mode://state", &snap);
    let app_fin = app.clone();
    let _ = app.run_on_main_thread(move || {
        crate::main_app::finalize_after_child_window_destroyed(&app_fin, "");
    });
}

/// 供 `open_session` 重连替换同一槽位或全量清理时执行单应用运行时清理（`sid == 0` 表示全量清理）。
pub(crate) fn reset_window_mode_for_new_connect_state(
    st: &AppState,
    sid: u64,
) -> (bool, super::WindowModeStateSnapshot) {
    st.window_mode.clear_session_runtime(sid);
    let had_proxies = if sid == 0 {
        st.dock_proxies.shutdown_all_silent()
    } else {
        st.dock_proxies.shutdown_session_silent(sid)
    };
    let snap = st
        .window_mode
        .snapshot_incremental_for_session(&st.dock_proxies, sid);
    (had_proxies, snap)
}

/// 当指定 `sid` 会话最后一个单应用代理关闭且仍保持纯工具无头会话（如选择器仍开启）时，
/// 通知该路会话静音，使被控端音频采集与控制端播放器进入空闲态（AUDIO-P0-1）。
pub(crate) fn mute_audio_if_idle_tools_only(st: &AppState, sid: u64) {
    if sid == 0 || st.dock_proxies.has_active_proxies_for_session(sid) {
        return;
    }
    let Some(entry) = st.get_session_entry(sid) else {
        return;
    };
    let slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(active) = slot
        .active
        .as_ref()
        .filter(|a| !a.disconnecting && a.meta.tools_only)
    {
        active
            .handle
            .send(SessionCommand::SetAudioMuted { muted: true });
    }
}

/// 核验 `sid` 会话当前仍存活且未断开，返回 `(handle_gen, device_key)`（消除 poller TOCTOU，LIFE-P0-3）。
pub(crate) fn active_session_device_key_if_sid(
    st: &AppState,
    sid: u64,
) -> Option<(u64, Option<String>)> {
    let entry = st.get_session_entry(sid)?;
    let slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
    slot.active
        .as_ref()
        .filter(|a| a.id == sid && !a.disconnecting)
        .map(|a| {
            let dk = (!a.meta.device_key.trim().is_empty())
                .then(|| a.meta.device_key.trim().to_string());
            (a.handle_gen, dk)
        })
}

/// 纯状态回退逻辑：收到对端 `SessionUpdate::VirtualDisplayError` 时校验活动会话 `sid`，
/// 仅当该会话窗口模式处于 `VirtualDisplay` 且确曾由窗口模式显式请求过虚拟屏（`window_mode_vd_requested`）时，
/// 原子回退**当前会话运行态** `cache.display_scheme = PhysicalScreen` 并清零 `window_mode_vd_requested`，
/// **不覆写用户持久化偏好**（防止一次锁屏/瞬态虚拟屏异常把 Mac mini 等 1× 设备永久降级回物理屏）。
pub(crate) fn apply_virtual_display_error_state(
    st: &AppState,
    sid: u64,
    handle_gen: u64,
) -> Option<(Option<String>, super::WindowModeStateSnapshot)> {
    if sid == 0 {
        return None;
    }
    let entry = st.get_session_entry(sid)?;
    let device_key = {
        let slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
        let active = slot
            .active
            .as_ref()
            .filter(|a| a.id == sid && a.handle_gen == handle_gen && !a.disconnecting)?;
        let device_key = (!active.meta.device_key.trim().is_empty())
            .then(|| active.meta.device_key.trim().to_string());
        let mut caches = st
            .window_mode
            .caches
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let cache = caches.get_mut(sid)?;
        if cache.display_scheme == WindowDisplaySchemeMode::VirtualDisplay
            && cache.window_mode_vd_requested
        {
            cache.display_scheme = WindowDisplaySchemeMode::PhysicalScreen;
            cache.display_scheme_auto = false;
            cache.window_mode_vd_requested = false;
            cache.vd_auto_suppressed = true;
            super::bump_display_scheme_rev(cache);
            device_key
        } else {
            return None;
        }
    };
    let snap = st
        .window_mode
        .snapshot_incremental_for_session(&st.dock_proxies, sid);
    Some((device_key, snap))
}

/// 处理 `poller` 收到的 `SessionUpdate::VirtualDisplayError`：
/// 保留 `"session://update"` 给全屏分支透传的同时，若该会话单应用窗口模式正处于 `VirtualDisplay`，
/// 则仅回退本会话运行态为 `PhysicalScreen`（保留持久化偏好）并向前端广播状态与结构化错误。
pub(crate) fn handle_virtual_display_error(
    app: &AppHandle,
    st: &AppState,
    sid: u64,
    handle_gen: u64,
    message: &str,
) {
    let Some((device_key, snap)) = apply_virtual_display_error_state(st, sid, handle_gen) else {
        return;
    };
    let _ = app.emit("window-mode://state", &snap);
    let _ = app.emit(
        "window-mode://error",
        serde_json::json!({
            "sessionId": sid,
            "deviceKey": device_key,
            "message": message,
            "restartRequired": false,
            "virtualDisplayFallback": true,
            "displaySchemeRev": snap.display_scheme_rev,
        }),
    );
}

/// 仅由 `open_session` 替换同一槽位或全量清理时调用（`sid == 0` 表示全量清理）。
pub(crate) fn on_session_replaced_for_new_connect(app: &AppHandle, st: &AppState, sid: u64) {
    let (had_proxies, snap) = reset_window_mode_for_new_connect_state(st, sid);
    if had_proxies || sid == 0 {
        let _ = app.emit(
            "window-mode://active-apps",
            serde_json::json!({
                "sessionId": sid,
                "apps": Vec::<String>::new(),
            }),
        );
    }
    let _ = app.emit("window-mode://state", &snap);
}

/// 判定纯工具无头单应用会话是否已完全空闲并应当自动断开（避免被控端残留「被控中」状态）。
#[must_use]
pub(crate) fn should_disconnect_idle_window_mode_session(
    picker_open: bool,
    has_desired_apps: bool,
    has_any_session_or_tool_window: bool,
    active_session_tools_only_and_live: bool,
    pending_tools_only_session: bool,
) -> bool {
    if picker_open || has_desired_apps || has_any_session_or_tool_window {
        return false;
    }
    active_session_tools_only_and_live || pending_tools_only_session
}

/// 清理宿主拓扑中已消失的本地分离窗口抑制记录，并过滤仍在分离集中的窗口及其子弹窗（P0-2）。
#[must_use]
pub(crate) fn filter_and_prune_detached_topology(
    cache: &mut WindowModeCache,
    raw_windows: &[WindowTopologyItem],
) -> Vec<WindowTopologyItem> {
    if cache.detached_window_ids.is_empty() {
        return raw_windows.to_vec();
    }
    let live_ids: HashSet<u32> = raw_windows.iter().map(|w| w.window_id).collect();
    cache
        .detached_window_ids
        .retain(|wid, _| live_ids.contains(wid));
    if cache.detached_window_ids.is_empty() {
        return raw_windows.to_vec();
    }
    raw_windows
        .iter()
        .filter(|w| {
            !cache.detached_window_ids.contains_key(&w.window_id)
                && !w
                    .parent_window_id
                    .is_some_and(|pid| cache.detached_window_ids.contains_key(&pid))
        })
        .cloned()
        .collect()
}

/// 比较前后拓扑快照中的活跃 `app_id` 集合：若某应用此前存在窗口而新快照中已无任何窗口，
/// 自动将其从 `desired_open_apps` 移除，使关闭最后一个窗口后能正常触发空闲断连。
pub(crate) fn reconcile_topology_and_desired_apps(
    cache: &mut WindowModeCache,
    windows: &[WindowTopologyItem],
) {
    let prev_app_ids: HashSet<String> = cache
        .topology
        .iter()
        .filter(|w| {
            matches!(
                w.state,
                WindowTopologyState::Normal | WindowTopologyState::Minimized
            )
        })
        .map(|w| w.app_id.clone())
        .collect();
    let next_app_ids: HashSet<&str> = windows
        .iter()
        .filter(|w| {
            matches!(
                w.state,
                WindowTopologyState::Normal | WindowTopologyState::Minimized
            )
        })
        .map(|w| w.app_id.as_str())
        .collect();
    for gone_app in prev_app_ids {
        if !next_app_ids.contains(gone_app.as_str()) {
            cache.desired_open_apps.retain(|id| id != &gone_app);
        }
    }
    cache.topology = windows.to_vec();
}

/// 若指定 `sid` 会话未处于应用选择器展示态、无期望/活跃单应用代理且无桌面或工具窗口，则仅断开该路空闲纯工具无头会话。
pub(crate) fn maybe_disconnect_idle_window_mode_session(app: &AppHandle, sid: u64) {
    if sid == 0 {
        return;
    }
    let st = app.state::<AppState>();
    let picker_open = st.window_mode.is_picker_open_for_session(sid);
    let has_desired_apps = st.window_mode.has_desired_apps_for_session(sid);
    let has_any_win = crate::window::labels::has_other_windows_for_session(app, &st, sid, "");
    if picker_open || has_desired_apps || has_any_win {
        return;
    }
    let Some(entry) = st.get_session_entry(sid) else {
        return;
    };
    let (active_tools_only_live, pending_tools_only) = {
        let slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
        let live = slot
            .active
            .as_ref()
            .is_some_and(|a| !a.disconnecting && a.meta.tools_only);
        let pending = !live
            && (entry.is_connecting_current_epoch() || entry.is_auto_reconnect_active())
            && slot
                .last_session_params
                .as_ref()
                .is_some_and(|(_, meta)| meta.tools_only);
        (live, pending)
    };

    if should_disconnect_idle_window_mode_session(
        picker_open,
        has_desired_apps,
        has_any_win,
        active_tools_only_live,
        pending_tools_only,
    ) {
        let _ = crate::commands::disconnect_session_with_lock(app, sid, None);
    }
}

/// 根据新会话确认的能力位自动重放重连前用户已打开的应用与音频/显示配置（绑定 `(sid, handle_gen)` 防同槽位重连跳过，P0-5/P1-5）。
fn replay_open_apps_after_capabilities(st: &AppState, sid: u64, handle_gen: u64) {
    let replay_plan = {
        let mut caches = st
            .window_mode
            .caches
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let Some(cache) = caches.get_mut(sid) else {
            return;
        };
        if !cache.capabilities.supports_window_mode
            || cache.replayed_for_handle_gen == Some((sid, handle_gen))
        {
            return;
        }
        cache.replayed_for_handle_gen = Some((sid, handle_gen));
        if cache.desired_open_apps.is_empty() {
            return;
        }
        let audio_mode = if cache.audio_enabled {
            cache.audio_mode
        } else {
            WindowAudioMode::Muted
        };
        (
            cache.desired_open_apps.clone(),
            cache.audio_enabled,
            cache.mute_host,
            audio_mode,
            cache.display_scheme,
        )
    };

    let (apps, audio_enabled, mute_host, audio_mode, display_scheme) = replay_plan;
    let Some(entry) = st.get_session_entry(sid) else {
        return;
    };
    let slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
    let Some(active) = slot
        .active
        .as_ref()
        .filter(|a| a.handle_gen == handle_gen && !a.disconnecting && !a.watch_only)
    else {
        return;
    };
    let handle = Arc::clone(&active.handle);
    drop(slot);
    st.dock_proxies
        .set_audio_muted_for_session(sid, !audio_enabled);
    handle.send_window_ctrl(DisplayControlMsg::WindowAudioControl {
        enabled: audio_enabled,
        mute_host,
        mode: audio_mode,
    });
    handle.send(SessionCommand::SetAudioMuted {
        muted: !audio_enabled,
    });
    if display_scheme == WindowDisplaySchemeMode::VirtualDisplay {
        handle.send_window_ctrl(DisplayControlMsg::WindowDisplayScheme {
            scheme: display_scheme,
            rescue_to_main: false,
        });
    }
    for app_id in apps {
        handle.send_window_ctrl(DisplayControlMsg::WindowOpenAppReq {
            app_id,
            display_scheme,
        });
    }
    if display_scheme == WindowDisplaySchemeMode::VirtualDisplay {
        let mut caches = st
            .window_mode
            .caches
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(cache) = caches.get_mut(sid) {
            if cache.display_scheme == WindowDisplaySchemeMode::VirtualDisplay {
                cache.window_mode_vd_requested = true;
            }
        }
    }
}

/// 更新指定 `sid` 会话单应用窗口模式能力缓存并驱动重连/解锁重放（`!supports_window_mode` 时清除 `replayed_for_handle_gen`，P1-4 / P2-1）。
pub(crate) fn apply_window_mode_capabilities_state(
    st: &AppState,
    sid: u64,
    handle_gen: u64,
    device_key: Option<String>,
    watch_only: bool,
    caps: rc_ui::display_ctrl::WindowModeCapabilities,
) -> bool {
    if sid == 0 {
        return false;
    }
    let should_auto_list_apps = {
        let mut caches = st
            .window_mode
            .caches
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let cache = caches.entry_mut(sid);
        cache.session_id = Some(sid);
        cache.device_key = device_key;
        cache.capabilities = caps;
        cache.capabilities_received = true;
        if !caps.supports_window_mode {
            cache.replayed_for_handle_gen = None;
            cache.auto_list_apps_requested_for_gen = None;
        }
        let _ = super::reconcile_auto_display_scheme(cache, watch_only);
        let should_auto = caps.supports_window_mode
            && cache.apps.is_empty()
            && cache.auto_list_apps_requested_for_gen != Some((sid, handle_gen));
        if should_auto {
            cache.auto_list_apps_requested_for_gen = Some((sid, handle_gen));
        }
        should_auto
    };
    if caps.supports_window_mode {
        st.dock_proxies
            .set_reconnecting_for_session(sid, false, 0, 0);
        replay_open_apps_after_capabilities(st, sid, handle_gen);
    }
    should_auto_list_apps
}

/// 将任意活跃会话 `sid` 的单应用窗口模式 `SessionUpdate::Window*` 分发至 `DockProxyCoordinator`、本地通知中心与前端事件。
///
/// 返回 `true` 表示该更新已被消费并转发。
pub(crate) fn handle_window_session_update(
    app: &AppHandle,
    st: &AppState,
    sid: u64,
    handle_gen: u64,
    upd: &SessionUpdate,
) -> bool {
    if !is_window_mode_update(upd) {
        return false;
    }
    if sid == 0 {
        return true;
    }
    let mut watch_only_for_caps = false;
    if let SessionUpdate::WindowModeCapabilities(caps) = upd {
        if let Some(entry) = st.get_session_entry(sid) {
            let mut slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(active) = slot
                .active
                .as_mut()
                .filter(|a| a.handle_gen == handle_gen && !a.disconnecting)
            {
                active.last_window_mode_caps = Some(*caps);
                watch_only_for_caps = active.watch_only;
            }
        }
    }
    let Some((live_gen, device_key)) = active_session_device_key_if_sid(st, sid) else {
        return true;
    };
    if live_gen != handle_gen {
        return true;
    }
    match upd {
        SessionUpdate::WindowModeCapabilities(caps) => {
            let should_auto_list_apps = apply_window_mode_capabilities_state(
                st,
                sid,
                handle_gen,
                device_key.clone(),
                watch_only_for_caps,
                *caps,
            );
            if should_auto_list_apps {
                if let Some(entry) = st.get_session_entry(sid) {
                    let slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(active) = slot
                        .active
                        .as_ref()
                        .filter(|a| a.handle_gen == handle_gen && !a.disconnecting)
                    {
                        active
                            .handle
                            .send_window_ctrl(DisplayControlMsg::WindowListAppsReq);
                    }
                }
            }
            let _ = app.emit(
                "window-mode://capabilities",
                serde_json::json!({
                    "sessionId": sid,
                    "deviceKey": device_key,
                    "capabilities": caps,
                }),
            );
            let snap = st
                .window_mode
                .snapshot_incremental_for_session(&st.dock_proxies, sid);
            let _ = app.emit("window-mode://state", &snap);
            true
        }
        SessionUpdate::WindowAppsList { apps } => {
            let (missing_icon_ids, meta_updates) = {
                let mut caches = st
                    .window_mode
                    .caches
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let cache = caches.entry_mut(sid);
                cache.apps = apps.clone();
                let missing: Vec<String> = apps
                    .iter()
                    .filter(|a| !a.app_id.is_empty() && !cache.icons_base64.contains_key(&a.app_id))
                    .map(|a| a.app_id.clone())
                    .collect();
                let metas: Vec<_> = apps
                    .iter()
                    .map(|a| {
                        (
                            a.app_id.clone(),
                            a.name.clone(),
                            cache.icons_png_bytes.get(&a.app_id).cloned(),
                        )
                    })
                    .collect();
                (missing, metas)
            };
            for (app_id, name, cached_png) in meta_updates {
                st.dock_proxies.register_app_metadata_for_session(
                    sid,
                    &app_id,
                    &name,
                    cached_png.as_deref(),
                );
            }
            if !missing_icon_ids.is_empty() {
                if let Some(entry) = st.get_session_entry(sid) {
                    let slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(active) = slot
                        .active
                        .as_ref()
                        .filter(|a| a.handle_gen == handle_gen && !a.disconnecting)
                    {
                        for chunk in missing_icon_ids.chunks(MAX_APP_ICONS_PER_REQUEST) {
                            active.handle.send_window_ctrl(
                                DisplayControlMsg::WindowGetAppIconsReq {
                                    app_ids: chunk.to_vec(),
                                },
                            );
                        }
                    }
                }
            }
            let _ = app.emit(
                "window-mode://apps-list",
                serde_json::json!({
                    "sessionId": sid,
                    "deviceKey": device_key,
                    "apps": apps,
                }),
            );
            let snap = st
                .window_mode
                .snapshot_incremental_for_session(&st.dock_proxies, sid);
            let _ = app.emit("window-mode://state", &snap);
            true
        }
        SessionUpdate::WindowAppIcons { icons } => {
            let mut updates_for_proxy: Vec<(String, String, Vec<u8>)> = Vec::new();
            {
                let mut caches = st
                    .window_mode
                    .caches
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let cache = caches.entry_mut(sid);
                for icon in icons {
                    cache
                        .icons_base64
                        .insert(icon.app_id.clone(), icon.png_base64.clone());
                    if let Some(bytes) = base64_decode(&icon.png_base64) {
                        let name = cache
                            .apps
                            .iter()
                            .find(|a| a.app_id == icon.app_id)
                            .map(|a| a.name.clone())
                            .unwrap_or_else(|| icon.app_id.clone());
                        cache
                            .icons_png_bytes
                            .insert(icon.app_id.clone(), bytes.clone());
                        updates_for_proxy.push((icon.app_id.clone(), name, bytes));
                    }
                }
            }
            for (app_id, name, bytes) in updates_for_proxy {
                st.dock_proxies.register_app_metadata_for_session(
                    sid,
                    &app_id,
                    &name,
                    Some(&bytes),
                );
            }
            let _ = app.emit(
                "window-mode://app-icons",
                serde_json::json!({
                    "icons": icons,
                    "sessionId": sid,
                    "deviceKey": device_key,
                }),
            );
            true
        }
        SessionUpdate::WindowLiveIcon {
            window_id,
            app_id,
            live_icon_hash,
            mime,
            png_base64,
        } => {
            st.dock_proxies
                .handle_live_icon_for_session(sid, app_id, png_base64);
            let _ = app.emit(
                "window-mode://live-icon",
                serde_json::json!({
                    "windowId": window_id,
                    "appId": app_id,
                    "liveIconHash": live_icon_hash,
                    "mime": mime,
                    "pngBase64": png_base64,
                    "sessionId": sid,
                    "deviceKey": device_key,
                }),
            );
            true
        }
        SessionUpdate::WindowOpenResult {
            app_id,
            ok,
            error,
            windows,
        } => {
            let empty_or_failed = !ok || windows.is_empty();
            if empty_or_failed {
                st.window_mode.untrack_desired_app_for_session(sid, app_id);
            }
            let _ = app.emit(
                "window-mode://open-result",
                serde_json::json!({
                    "appId": app_id,
                    "ok": ok,
                    "error": error,
                    "windows": windows,
                    "sessionId": sid,
                    "deviceKey": device_key,
                }),
            );
            let snap = st
                .window_mode
                .snapshot_incremental_for_session(&st.dock_proxies, sid);
            let _ = app.emit("window-mode://state", &snap);
            if empty_or_failed {
                let app_idle = app.clone();
                tauri::async_runtime::spawn_blocking(move || {
                    maybe_disconnect_idle_window_mode_session(&app_idle, sid);
                });
            }
            true
        }
        SessionUpdate::WindowTopology { revision, windows } => {
            let filtered_windows = {
                let mut caches = st
                    .window_mode
                    .caches
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let cache = caches.entry_mut(sid);
                let filtered = filter_and_prune_detached_topology(cache, windows);
                reconcile_topology_and_desired_apps(cache, &filtered);
                filtered
            };
            if !matches!(
                active_session_device_key_if_sid(st, sid),
                Some((g, _)) if g == handle_gen
            ) {
                return true;
            }
            if let Err(err) = st.dock_proxies.handle_topology_update_for_session(
                sid,
                *revision,
                &filtered_windows,
            ) {
                let restart_required =
                    matches!(err, DockProxyError::BinaryUpdatedRestartRequired { .. });
                let _ = app.emit(
                    "window-mode://error",
                    serde_json::json!({
                        "message": err.to_string(),
                        "restartRequired": restart_required,
                        "sessionId": sid,
                        "deviceKey": device_key,
                    }),
                );
            }
            let _ = app.emit(
                "window-mode://topology",
                serde_json::json!({
                    "revision": revision,
                    "windows": &filtered_windows,
                    "sessionId": sid,
                    "deviceKey": device_key,
                }),
            );
            let snap = st
                .window_mode
                .snapshot_incremental_for_session(&st.dock_proxies, sid);
            let _ = app.emit("window-mode://state", &snap);
            if filtered_windows.is_empty() {
                mute_audio_if_idle_tools_only(st, sid);
                let app_idle = app.clone();
                tauri::async_runtime::spawn_blocking(move || {
                    maybe_disconnect_idle_window_mode_session(&app_idle, sid);
                });
            }
            true
        }
        SessionUpdate::WindowNotification {
            app_id,
            window_id,
            title,
            subtitle,
            body,
            fingerprint,
            timestamp_ms,
        } => {
            let (app_name, icon_png) = {
                let caches = st
                    .window_mode
                    .caches
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if let Some(cache) = caches.get(sid) {
                    let name = cache
                        .apps
                        .iter()
                        .find(|a| a.app_id == *app_id)
                        .map(|a| a.name.clone())
                        .unwrap_or_else(|| app_id.clone());
                    let icon = cache.icons_png_bytes.get(app_id).cloned();
                    (name, icon)
                } else {
                    (app_id.clone(), None)
                }
            };
            if !st.is_client_locked() {
                rc_dock_proxy_macos::present_remote_notification(RemoteNotificationRequest {
                    session_id: sid,
                    app_id: app_id.clone(),
                    window_id: *window_id,
                    app_name,
                    title: title.clone(),
                    subtitle: subtitle.clone(),
                    body: body.clone(),
                    icon_png,
                });
            }
            let _ = app.emit(
                "window-mode://notification",
                serde_json::json!({
                    "sessionId": sid,
                    "deviceKey": device_key,
                    "appId": app_id,
                    "windowId": window_id,
                    "title": title,
                    "subtitle": subtitle,
                    "body": body,
                    "fingerprint": fingerprint,
                    "timestampMs": timestamp_ms,
                }),
            );
            true
        }
        SessionUpdate::WindowBadge {
            app_id,
            badge_label,
            count,
        } => {
            {
                let mut caches = st
                    .window_mode
                    .caches
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                caches
                    .entry_mut(sid)
                    .badges
                    .insert(app_id.clone(), badge_label.clone());
            }
            st.dock_proxies
                .handle_badge_update_for_session(sid, app_id, badge_label.as_deref());
            let _ = app.emit(
                "window-mode://badge",
                serde_json::json!({
                    "sessionId": sid,
                    "deviceKey": device_key,
                    "appId": app_id,
                    "badgeLabel": badge_label,
                    "count": count,
                }),
            );
            true
        }
        SessionUpdate::WindowDropEvent(ev) => {
            st.dock_proxies.handle_drop_event_for_session(sid, ev);
            let _ = app.emit(
                "window-mode://drop-event",
                serde_json::json!({
                    "sessionId": sid,
                    "deviceKey": device_key,
                    "event": ev,
                }),
            );
            true
        }
        _ => false,
    }
}

/// 当用户点击尚未打开独立 Dock 代理的远端应用通知时，校验未锁屏且目标 `sid` 非只读后拉起该应用并标记用户主动打开。
pub(crate) fn handle_unopened_app_notification_click(app: &AppHandle, sid: u64, app_id: &str) {
    let trimmed = app_id.trim();
    if sid == 0 || trimmed.is_empty() {
        return;
    }
    let st = app.state::<AppState>();
    if st.is_client_locked() || st.dock_proxies.is_watch_only_for_session(sid) {
        return;
    }
    let (scheme, audio_enabled, mute_host, audio_mode) = {
        let caches = st
            .window_mode
            .caches
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(cache) = caches.get(sid) {
            let mode = if cache.audio_enabled {
                cache.audio_mode
            } else {
                WindowAudioMode::Muted
            };
            (
                cache.display_scheme,
                cache.audio_enabled,
                cache.mute_host,
                mode,
            )
        } else {
            (
                caches.default_display_scheme,
                true,
                true,
                WindowAudioMode::SharedAppsOnly,
            )
        }
    };
    let Some(entry) = st.get_session_entry(sid) else {
        return;
    };
    let handle_to_send = {
        let slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
        slot.active
            .as_ref()
            .filter(|a| !a.disconnecting && !a.watch_only)
            .map(|a| Arc::clone(&a.handle))
    };
    let sent = if let Some(handle) = handle_to_send {
        st.window_mode.track_desired_app_for_session(sid, trimmed);
        st.window_mode.clear_detached_windows_for_app(sid, trimmed);
        st.dock_proxies
            .mark_user_initiated_open_for_session(sid, trimmed);
        st.dock_proxies
            .set_audio_muted_for_session(sid, !audio_enabled);
        handle.send_window_ctrl(DisplayControlMsg::WindowAudioControl {
            enabled: audio_enabled,
            mute_host,
            mode: audio_mode,
        });
        handle.send(SessionCommand::SetAudioMuted {
            muted: !audio_enabled,
        });
        handle.send_window_ctrl(DisplayControlMsg::WindowOpenAppReq {
            app_id: trimmed.to_string(),
            display_scheme: scheme,
        });
        if scheme == WindowDisplaySchemeMode::VirtualDisplay {
            let mut caches = st
                .window_mode
                .caches
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            caches.entry_mut(sid).window_mode_vd_requested = true;
        }
        true
    } else {
        false
    };
    if sent {
        let snap = st
            .window_mode
            .snapshot_incremental_for_session(&st.dock_proxies, sid);
        let _ = app.emit("window-mode://state", &snap);
    }
}

#[cfg(test)]
pub(crate) use super::cursor::classify_cursor_shape_kind;
pub(crate) use super::cursor::forward_cursor_shape_to_proxies;
