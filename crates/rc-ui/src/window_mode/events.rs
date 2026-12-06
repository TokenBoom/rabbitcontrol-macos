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

/// 新建或重连会话在持 `state.session` 锁期原子绑定视频帧接收器、复位单应用缓存并同步代理协调器。
///
/// 锁顺序保证：调用方须在获取 `state.session` 锁之前读取 `state.prefs` 并经参数传入，
/// 本函数严禁再次获取 `state.prefs` 锁，从而严格保持 `L_prefs -> L_session -> L_wm_cache / L_dp_inner`，
/// 同时与 `poller` 和并发会话切换完全串行化。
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
    pref_window_display_scheme: WindowDisplaySchemeMode,
) {
    handle.set_window_frame_sink(Some(DockProxyCoordinator::make_window_frame_sink(
        Arc::clone(&st.dock_proxies),
    )));
    let next_device_key = (!device_key.trim().is_empty()).then(|| device_key.trim().to_string());
    let proxy_sec = {
        let mut cache = st
            .window_mode
            .cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let is_same_device_reconnect = cache.session_id.is_some()
            && cache.device_key == next_device_key
            && !cache.desired_open_apps.is_empty();
        super::WindowModeRuntime::reset_cache_for_new_session(&mut cache);
        cache.session_id = Some(sid);
        cache.device_key = next_device_key;
        if !is_same_device_reconnect {
            cache.display_scheme = pref_window_display_scheme;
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
    st.dock_proxies.set_watch_only(watch_only);
    st.dock_proxies.set_remote_device_name(
        (!device_name.trim().is_empty()).then(|| device_name.trim().to_string()),
    );
    st.dock_proxies.set_reconnecting(false, 0, 0);
    st.dock_proxies.set_host_screen_locked(false);
    st.dock_proxies.set_security_state(proxy_sec);
}

/// 会话终态结束时的纯状态清理逻辑（便于离线单测验证 `LIFE-P0-3`：在途连接期间绝不误清 `picker_open`）。
pub(crate) fn on_session_ended_terminal_state(
    st: &AppState,
) -> (bool, super::WindowModeStateSnapshot) {
    if !st.is_connecting_current_epoch() {
        st.window_mode.set_picker_open(false);
    }
    st.window_mode.clear_session_runtime();
    st.dock_proxies.set_remote_device_name(None);
    st.dock_proxies.set_reconnecting(false, 0, 0);
    st.dock_proxies.set_host_screen_locked(false);
    let had_proxies = st.dock_proxies.shutdown_all_silent();
    let snap = st.window_mode.snapshot_incremental(&st.dock_proxies);
    (had_proxies, snap)
}

/// 在会话终态结束（非自动重连中）或重连彻底耗尽时清理所有 Dock 代理与窗口模式缓存，并在主线程触发空闲窗口收口（LIFE-P1-1）。
pub(crate) fn on_session_ended_terminal(app: &AppHandle, st: &AppState) {
    let (had_proxies, snap) = on_session_ended_terminal_state(st);
    if had_proxies {
        let _ = app.emit("window-mode://active-apps", &Vec::<String>::new());
    }
    let _ = app.emit("window-mode://state", &snap);
    let app_fin = app.clone();
    let _ = app.run_on_main_thread(move || {
        crate::main_app::finalize_after_child_window_destroyed(&app_fin, "");
    });
}

/// 供 `open_session` 替换旧会话/切换目标设备时执行单应用运行时清理（无 GUI 依赖，便于单测直验）：
/// - 仅清空旧会话的拓扑、应用目录与 `desired_open_apps`，**绝不覆写 `picker_open`**；
/// - 调用 `shutdown_all_silent()` 静默回收旧设备代理，绝不借道 `on_proxy_list_changed([])`
///   触发 `maybe_disconnect_idle_window_mode_session` 误杀在途新连接；
/// - 返回 `(是否清理了旧代理, 增量快照)`。
pub(crate) fn reset_window_mode_for_new_connect_state(
    st: &AppState,
) -> (bool, super::WindowModeStateSnapshot) {
    st.window_mode.clear_session_runtime();
    st.dock_proxies.set_reconnecting(false, 0, 0);
    st.dock_proxies.set_host_screen_locked(false);
    let had_proxies = st.dock_proxies.shutdown_all_silent();
    let snap = st.window_mode.snapshot_incremental(&st.dock_proxies);
    (had_proxies, snap)
}

/// 当最后一个单应用代理关闭且当前仍保持纯工具无头会话（如选择器仍开启）时，
/// 通知底层会话静音，使被控端音频采集与控制端播放器进入空闲态（AUDIO-P0-1）。
pub(crate) fn mute_audio_if_idle_tools_only(st: &AppState) {
    if st.dock_proxies.has_active_proxies() {
        return;
    }
    let slot = st.session.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(active) = slot
        .as_ref()
        .filter(|a| !a.disconnecting && a.meta.tools_only)
    {
        active
            .handle
            .send(SessionCommand::SetAudioMuted { muted: true });
    }
}

/// 核验 `st.session` 当前仍为未断开的 `sid` 会话，并返回其规范化 `device_key`（消除 poller TOCTOU，LIFE-P0-3）。
pub(crate) fn active_session_device_key_if_sid(st: &AppState, sid: u64) -> Option<Option<String>> {
    let slot = st.session.lock().unwrap_or_else(|e| e.into_inner());
    slot.as_ref()
        .filter(|a| a.id == sid && !a.disconnecting)
        .map(|a| {
            (!a.meta.device_key.trim().is_empty()).then(|| a.meta.device_key.trim().to_string())
        })
}

/// 纯状态回退逻辑：收到对端 `SessionUpdate::VirtualDisplayError` 时校验当前活动会话 `sid`，
/// 仅当窗口模式处于 `VirtualDisplay` 且本会话确曾由窗口模式显式请求过虚拟屏（`window_mode_vd_requested`）时，
/// 原子回退 `cache.display_scheme = PhysicalScreen`、清零 `window_mode_vd_requested`
/// 并通过共用原子意图槽登记 `"physical_screen"` 回滚代次，返回 `(device_key, pref_seq, snapshot)`。
///
/// 当处于全屏模式（即便持久化偏好为 `VirtualDisplay` 但本会话未由窗口模式发起过虚拟屏请求）或会话已替换/断开时
/// 返回 `None`，零误报、零偏好污染。
pub(crate) fn apply_virtual_display_error_state(
    st: &AppState,
    sid: u64,
) -> Option<(Option<String>, u64, super::WindowModeStateSnapshot)> {
    let device_key = active_session_device_key_if_sid(st, sid)?;
    let rollback_seq = {
        let mut cache = st
            .window_mode
            .cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if cache.session_id == Some(sid)
            && cache.display_scheme == WindowDisplaySchemeMode::VirtualDisplay
            && cache.window_mode_vd_requested
        {
            cache.display_scheme = WindowDisplaySchemeMode::PhysicalScreen;
            cache.window_mode_vd_requested = false;
            // 在持 `cache` 锁期间原子登记回滚意图代次，与 `window_mode_set_display_scheme` 严格全序串行化。
            Some(
                st.window_mode
                    .record_display_scheme_pref_intent(WindowDisplaySchemeMode::PhysicalScreen),
            )
        } else {
            None
        }
    }?;
    let snap = st.window_mode.snapshot_incremental(&st.dock_proxies);
    Some((device_key, rollback_seq, snap))
}

/// 处理 `poller` 收到的 `SessionUpdate::VirtualDisplayError`：
/// 保留 `"session://update"` 给全屏分支透传的同时，若单应用窗口模式正处于 `VirtualDisplay`，
/// 则回退为 `PhysicalScreen`、经共用原子意图槽回滚持久化偏好并向前端广播状态与结构化错误。
pub(crate) fn handle_virtual_display_error(
    app: &AppHandle,
    st: &AppState,
    sid: u64,
    message: &str,
) {
    let Some((device_key, seq, snap)) = apply_virtual_display_error_state(st, sid) else {
        return;
    };
    super::persist_window_display_scheme_async_with_seq(app, seq);
    let _ = app.emit("window-mode://state", &snap);
    let _ = app.emit(
        "window-mode://error",
        serde_json::json!({
            "sessionId": sid,
            "deviceKey": device_key,
            "message": message,
            "restartRequired": false,
            "virtualDisplayFallback": true,
        }),
    );
}

/// 仅由 `open_session` 在替换前序会话/切换设备时调用：清理旧单应用代理与缓存，保留 `picker_open` 且绝不自毁新连接。
pub(crate) fn on_session_replaced_for_new_connect(app: &AppHandle, st: &AppState) {
    let (had_proxies, snap) = reset_window_mode_for_new_connect_state(st);
    if had_proxies {
        let _ = app.emit("window-mode://active-apps", &Vec::<String>::new());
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

/// 若单应用选择器已关闭、无期望/活跃单应用代理且无桌面或工具窗口，则自动断开空闲的纯工具无头会话。
///
/// 安全红线：桌面 `"session"` 窗口或 `"terminal"` / `"transfer"` / `"portmap"` 任意工具窗打开，
/// 或当前会话非纯工具无头会话（`!tools_only`）时，绝不断开！
pub(crate) fn maybe_disconnect_idle_window_mode_session(app: &AppHandle) {
    let st = app.state::<AppState>();
    let picker_open = st.window_mode.is_picker_open();
    let has_desired_apps = st.window_mode.has_desired_apps();
    let has_any_win = crate::commands::has_any_session_or_tool_window(app);
    if picker_open || has_desired_apps || has_any_win {
        return;
    }
    let active_tools_only_live = {
        let slot = st.session.lock().unwrap_or_else(|e| e.into_inner());
        slot.as_ref()
            .is_some_and(|a| !a.disconnecting && a.meta.tools_only)
    };
    let pending_tools_only = !active_tools_only_live
        && (st.is_connecting_current_epoch() || st.is_auto_reconnect_active())
        && st
            .last_session_params
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|(_, meta)| meta.tools_only);

    if should_disconnect_idle_window_mode_session(
        picker_open,
        has_desired_apps,
        has_any_win,
        active_tools_only_live,
        pending_tools_only,
    ) {
        crate::commands::disconnect_active_session(app);
    }
}

/// 根据新会话确认的能力位自动重放重连前用户已打开的应用与音频/显示配置。
fn replay_open_apps_after_capabilities(st: &AppState, sid: u64) {
    let replay_plan = {
        let mut cache = st
            .window_mode
            .cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !cache.capabilities.supports_window_mode || cache.replayed_for_sid == Some(sid) {
            return;
        }
        cache.replayed_for_sid = Some(sid);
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
    let slot = st.session.lock().unwrap_or_else(|e| e.into_inner());
    let Some(active) = slot
        .as_ref()
        .filter(|a| a.id == sid && !a.disconnecting && !a.watch_only)
    else {
        return;
    };
    st.dock_proxies.set_audio_muted(!audio_enabled);
    active
        .handle
        .send_window_ctrl(DisplayControlMsg::WindowAudioControl {
            enabled: audio_enabled,
            mute_host,
            mode: audio_mode,
        });
    // AUDIO-P0-1：重连重放单应用时同步解除/恢复底层音频会话静音，避免重连后无声。
    active.handle.send(SessionCommand::SetAudioMuted {
        muted: !audio_enabled,
    });
    if display_scheme == WindowDisplaySchemeMode::VirtualDisplay {
        active
            .handle
            .send_window_ctrl(DisplayControlMsg::WindowDisplayScheme {
                scheme: display_scheme,
                rescue_to_main: false,
            });
    }
    for app_id in apps {
        active
            .handle
            .send_window_ctrl(DisplayControlMsg::WindowOpenAppReq {
                app_id,
                display_scheme,
            });
    }
    if display_scheme == WindowDisplaySchemeMode::VirtualDisplay {
        // 遵守标准 `L_session -> L_wm_cache` 锁序，在持 `slot` 期间原子标记本会话已由窗口模式请求虚拟屏。
        let mut cache = st
            .window_mode
            .cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if cache.session_id == Some(sid)
            && cache.display_scheme == WindowDisplaySchemeMode::VirtualDisplay
        {
            cache.window_mode_vd_requested = true;
        }
    }
}

/// 更新单应用窗口模式能力缓存并驱动重连/解锁重放（`!supports_window_mode` 时清除 `replayed_for_sid`，P1-4 / P2-1）。
pub(crate) fn apply_window_mode_capabilities_state(
    st: &AppState,
    sid: u64,
    device_key: Option<String>,
    caps: rc_ui::display_ctrl::WindowModeCapabilities,
) -> bool {
    let should_auto_list_apps = {
        let mut cache = st
            .window_mode
            .cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        cache.session_id = Some(sid);
        cache.device_key = device_key;
        cache.capabilities = caps;
        cache.capabilities_received = true;
        if !caps.supports_window_mode {
            cache.replayed_for_sid = None;
        }
        caps.supports_window_mode && cache.apps.is_empty()
    };
    if caps.supports_window_mode {
        st.dock_proxies.set_reconnecting(false, 0, 0);
        replay_open_apps_after_capabilities(st, sid);
    }
    should_auto_list_apps
}

/// 将单应用窗口模式 `SessionUpdate::Window*` 分发至 `DockProxyCoordinator`、本地通知中心与前端事件。
///
/// 返回 `true` 表示该更新已被消费并转发。
pub(crate) fn handle_window_session_update(
    app: &AppHandle,
    st: &AppState,
    sid: u64,
    upd: &SessionUpdate,
) -> bool {
    if !is_window_mode_update(upd) {
        return false;
    }
    // LIFE-P0-3：在修改 `window_mode.cache` 或调用 `dock_proxies` 之前复核 `st.session` 仍为 `sid`，
    // 彻底消除 poller 锁释放后会话切换导致的 TOCTOU 跨设备污染；陈旧事件直接消费丢弃（返回 `true`）。
    let Some(device_key) = active_session_device_key_if_sid(st, sid) else {
        return true;
    };
    match upd {
        SessionUpdate::WindowModeCapabilities(caps) => {
            let should_auto_list_apps =
                apply_window_mode_capabilities_state(st, sid, device_key, *caps);
            if should_auto_list_apps {
                let slot = st.session.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(active) = slot.as_ref().filter(|a| a.id == sid && !a.disconnecting) {
                    active
                        .handle
                        .send_window_ctrl(DisplayControlMsg::WindowListAppsReq);
                }
            }
            let _ = app.emit("window-mode://capabilities", caps);
            let snap = st.window_mode.snapshot_incremental(&st.dock_proxies);
            let _ = app.emit("window-mode://state", &snap);
            true
        }
        SessionUpdate::WindowAppsList { apps } => {
            let missing_icon_ids: Vec<String> = {
                let mut cache = st
                    .window_mode
                    .cache
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                cache.apps = apps.clone();
                apps.iter()
                    .filter(|a| !a.app_id.is_empty() && !cache.icons_base64.contains_key(&a.app_id))
                    .map(|a| a.app_id.clone())
                    .collect()
            };
            for app_info in apps {
                let cached_png = {
                    let cache = st
                        .window_mode
                        .cache
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    cache.icons_png_bytes.get(&app_info.app_id).cloned()
                };
                st.dock_proxies.register_app_metadata(
                    &app_info.app_id,
                    &app_info.name,
                    cached_png.as_deref(),
                );
            }
            if !missing_icon_ids.is_empty() {
                let slot = st.session.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(active) = slot.as_ref().filter(|a| a.id == sid && !a.disconnecting) {
                    for chunk in missing_icon_ids.chunks(MAX_APP_ICONS_PER_REQUEST) {
                        active
                            .handle
                            .send_window_ctrl(DisplayControlMsg::WindowGetAppIconsReq {
                                app_ids: chunk.to_vec(),
                            });
                    }
                }
            }
            let _ = app.emit("window-mode://apps-list", apps);
            let snap = st.window_mode.snapshot_incremental(&st.dock_proxies);
            let _ = app.emit("window-mode://state", &snap);
            true
        }
        SessionUpdate::WindowAppIcons { icons } => {
            let mut updates_for_proxy: Vec<(String, String, Vec<u8>)> = Vec::new();
            {
                let mut cache = st
                    .window_mode
                    .cache
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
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
                st.dock_proxies
                    .register_app_metadata(&app_id, &name, Some(&bytes));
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
            st.dock_proxies.handle_live_icon(app_id, png_base64);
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
                st.window_mode.untrack_desired_app(app_id);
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
            let snap = st.window_mode.snapshot_incremental(&st.dock_proxies);
            let _ = app.emit("window-mode://state", &snap);
            if empty_or_failed {
                maybe_disconnect_idle_window_mode_session(app);
            }
            true
        }
        SessionUpdate::WindowTopology { revision, windows } => {
            if active_session_device_key_if_sid(st, sid).is_none() {
                return true;
            }
            let filtered_windows = {
                let mut cache = st
                    .window_mode
                    .cache
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let filtered = filter_and_prune_detached_topology(&mut cache, windows);
                reconcile_topology_and_desired_apps(&mut cache, &filtered);
                filtered
            };
            if active_session_device_key_if_sid(st, sid).is_none() {
                return true;
            }
            if let Err(err) = st
                .dock_proxies
                .handle_topology_update(*revision, &filtered_windows)
            {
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
            let snap = st.window_mode.snapshot_incremental(&st.dock_proxies);
            let _ = app.emit("window-mode://state", &snap);
            if filtered_windows.is_empty() {
                mute_audio_if_idle_tools_only(st);
                maybe_disconnect_idle_window_mode_session(app);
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
                let cache = st
                    .window_mode
                    .cache
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let name = cache
                    .apps
                    .iter()
                    .find(|a| a.app_id == *app_id)
                    .map(|a| a.name.clone())
                    .unwrap_or_else(|| app_id.clone());
                let icon = cache.icons_png_bytes.get(app_id).cloned();
                (name, icon)
            };
            if !st.is_client_locked() {
                rc_dock_proxy_macos::present_remote_notification(RemoteNotificationRequest {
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
                let mut cache = st
                    .window_mode
                    .cache
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                cache.badges.insert(app_id.clone(), badge_label.clone());
            }
            st.dock_proxies
                .handle_badge_update(app_id, badge_label.as_deref());
            let _ = app.emit(
                "window-mode://badge",
                serde_json::json!({
                    "appId": app_id,
                    "badgeLabel": badge_label,
                    "count": count,
                }),
            );
            true
        }
        SessionUpdate::WindowDropEvent(ev) => {
            st.dock_proxies.handle_drop_event(ev);
            let _ = app.emit("window-mode://drop-event", ev);
            true
        }
        _ => false,
    }
}

/// 当用户点击尚未打开独立 Dock 代理的远端应用通知时，校验未锁屏且非只读后拉起该应用并标记用户主动打开。
pub(crate) fn handle_unopened_app_notification_click(app: &AppHandle, app_id: &str) {
    let trimmed = app_id.trim();
    if trimmed.is_empty() {
        return;
    }
    let st = app.state::<AppState>();
    if st.is_client_locked() || st.dock_proxies.is_watch_only() {
        return;
    }
    let (scheme, audio_enabled, mute_host, audio_mode) = {
        let cache = st
            .window_mode
            .cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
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
    };
    let sent = {
        let slot = st.session.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(active) = slot.as_ref().filter(|a| !a.disconnecting && !a.watch_only) {
            st.window_mode.track_desired_app(trimmed);
            st.window_mode.clear_detached_windows_for_app(trimmed);
            st.dock_proxies.mark_user_initiated_open(trimmed);
            st.dock_proxies.set_audio_muted(!audio_enabled);
            active
                .handle
                .send_window_ctrl(DisplayControlMsg::WindowAudioControl {
                    enabled: audio_enabled,
                    mute_host,
                    mode: audio_mode,
                });
            active.handle.send(SessionCommand::SetAudioMuted {
                muted: !audio_enabled,
            });
            active
                .handle
                .send_window_ctrl(DisplayControlMsg::WindowOpenAppReq {
                    app_id: trimmed.to_string(),
                    display_scheme: scheme,
                });
            if scheme == WindowDisplaySchemeMode::VirtualDisplay {
                let mut cache = st
                    .window_mode
                    .cache
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                cache.window_mode_vd_requested = true;
            }
            true
        } else {
            false
        }
    };
    if sent {
        let snap = st.window_mode.snapshot_incremental(&st.dock_proxies);
        let _ = app.emit("window-mode://state", &snap);
    }
}

/// 根据 `CursorShapeState` 的热点归一化位置与可选 RGBA8 非透明包围盒推断 macOS 代理系统光标名称（UX-P0-6）。
#[must_use]
pub(crate) fn classify_cursor_shape_kind(
    visible: bool,
    has_custom_shape: bool,
    width: u32,
    height: u32,
    hotspot_x: i32,
    hotspot_y: i32,
    rgba_b64: Option<&str>,
) -> &'static str {
    if !visible || !has_custom_shape || width == 0 || height == 0 {
        return "arrow";
    }
    let hx = (hotspot_x.clamp(0, width as i32) as f32) / (width as f32);
    let hy = (hotspot_y.clamp(0, height as i32) as f32) / (height as f32);

    if hy <= 0.28 {
        if hx <= 0.28 {
            return "arrow";
        }
        if hx <= 0.54 {
            return "pointing_hand";
        }
    }

    if (0.30..=0.70).contains(&hx) && (0.30..=0.70).contains(&hy) {
        let mut bbox_w = width;
        let mut bbox_h = height;
        let mut corners_empty_center_cross = false;
        if let Some(b64) = rgba_b64 {
            if let Some(bytes) = base64_decode(b64) {
                let expected = (width as usize)
                    .saturating_mul(height as usize)
                    .saturating_mul(4);
                if bytes.len() == expected && expected > 0 {
                    let (mut min_x, mut min_y, mut max_x, mut max_y) = (width, height, 0u32, 0u32);
                    for y in 0..height {
                        for x in 0..width {
                            let idx = ((y as usize) * (width as usize) + (x as usize)) * 4 + 3;
                            if bytes[idx] > 24 {
                                min_x = min_x.min(x);
                                min_y = min_y.min(y);
                                max_x = max_x.max(x);
                                max_y = max_y.max(y);
                            }
                        }
                    }
                    if max_x >= min_x && max_y >= min_y {
                        bbox_w = max_x - min_x + 1;
                        bbox_h = max_y - min_y + 1;
                        let alpha_at = |x: u32, y: u32| -> u8 {
                            bytes[((y as usize) * (width as usize) + (x as usize)) * 4 + 3]
                        };
                        let cx = (min_x + max_x) / 2;
                        let cy = (min_y + max_y) / 2;
                        let hpx =
                            (hotspot_x.clamp(0, (width - 1) as i32) as u32).clamp(min_x, max_x);
                        let hpy =
                            (hotspot_y.clamp(0, (height - 1) as i32) as u32).clamp(min_y, max_y);
                        let has_vert_arms = (alpha_at(cx, min_y) > 24 || alpha_at(hpx, min_y) > 24)
                            && (alpha_at(cx, max_y) > 24 || alpha_at(hpx, max_y) > 24);
                        let has_horiz_arms = (alpha_at(min_x, cy) > 24
                            || alpha_at(min_x, hpy) > 24)
                            && (alpha_at(max_x, cy) > 24 || alpha_at(max_x, hpy) > 24);
                        corners_empty_center_cross = bbox_w >= 7
                            && bbox_h >= 7
                            && alpha_at(min_x, min_y) <= 24
                            && alpha_at(max_x, min_y) <= 24
                            && alpha_at(min_x, max_y) <= 24
                            && alpha_at(max_x, max_y) <= 24
                            && has_vert_arms
                            && has_horiz_arms;
                    }
                }
            }
        }
        let ratio = (bbox_w as f32) / (bbox_h.max(1) as f32);
        if ratio >= 1.35 {
            return "resize_lr";
        }
        if ratio <= 0.55 {
            return "ibeam";
        }
        if ratio <= 0.78 {
            return "resize_ud";
        }
        if corners_empty_center_cross {
            return "crosshair";
        }
    }

    "arrow"
}

/// 将 `SessionUpdate::CursorShapeState` 按 `shape_id` 缓存分类并去重转发至活跃单应用代理进程（UX-P0-6）。
pub(crate) fn forward_cursor_shape_to_proxies(st: &AppState, upd: &SessionUpdate) {
    let SessionUpdate::CursorShapeState {
        visible,
        has_custom_shape,
        shape_id,
        width,
        height,
        hotspot_x,
        hotspot_y,
        rgba_b64,
        ..
    } = upd
    else {
        return;
    };
    if !st.dock_proxies.has_active_proxies() {
        return;
    }
    let kind_to_send: Option<&'static str> = {
        let mut cache = st
            .window_mode
            .cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let resolved = if !*visible || !*has_custom_shape {
            "arrow"
        } else if *shape_id != 0 {
            if let Some(&cached) = cache.cursor_kind_by_shape_id.get(shape_id) {
                cached
            } else {
                let kind = classify_cursor_shape_kind(
                    *visible,
                    *has_custom_shape,
                    *width,
                    *height,
                    *hotspot_x,
                    *hotspot_y,
                    rgba_b64.as_deref(),
                );
                if cache.cursor_kind_by_shape_id.len() >= 64 {
                    cache.cursor_kind_by_shape_id.clear();
                }
                cache.cursor_kind_by_shape_id.insert(*shape_id, kind);
                kind
            }
        } else {
            classify_cursor_shape_kind(
                *visible,
                *has_custom_shape,
                *width,
                *height,
                *hotspot_x,
                *hotspot_y,
                rgba_b64.as_deref(),
            )
        };
        if cache.last_forwarded_cursor_kind == Some(resolved) {
            None
        } else {
            cache.last_forwarded_cursor_kind = Some(resolved);
            Some(resolved)
        }
    };
    if let Some(kind) = kind_to_send {
        st.dock_proxies.forward_cursor_shape(kind);
    }
}
