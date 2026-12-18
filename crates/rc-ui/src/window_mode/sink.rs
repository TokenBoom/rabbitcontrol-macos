//! `DockProxyActionSink` 的 `rc-ui` 桥接实现：将代理进程交互事件安全转发至活动 `SessionHandle` 与主界面。

#![deny(unsafe_code)]
#![deny(missing_docs)]

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use rc_dock_proxy_macos::DockProxyActionSink;
use rc_input::InputEvent;
use rc_ui::display_ctrl::{DisplayControlMsg, WindowAudioMode, WindowTopologyState};
use rc_ui::session_bridge::SessionCommand;
use tauri::{AppHandle, Emitter, Manager};

use crate::commands;
use crate::state::AppState;

use super::WindowModeCache;

/// 判定一条窗口控制消息是否属于写/状态变更操作（在 `watch_only` 观看只读模式下必须拦截）。
#[must_use]
pub(crate) fn is_window_ctrl_write_op(msg: &DisplayControlMsg) -> bool {
    !matches!(
        msg,
        DisplayControlMsg::WindowRequestIdr { .. }
            | DisplayControlMsg::WindowListAppsReq
            | DisplayControlMsg::WindowGetAppIconsReq { .. }
    )
}

/// 判定在给定 `watch_only` 状态下是否放行指定窗口控制消息。
#[must_use]
pub(crate) fn should_allow_window_ctrl(watch_only: bool, msg: &DisplayControlMsg) -> bool {
    !watch_only || !is_window_ctrl_write_op(msg)
}

/// 本地分离单个代理窗口（`DetachWindow`）的结果：须在本地解绑路由的窗口集合与是否停止共享整应用。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DetachWindowOutcome {
    /// 被本次分离摘除的主窗口及其子级弹窗 ID 集合。
    pub(crate) detached_window_ids: Vec<u32>,
    /// 若该应用本地已无剩余非分离窗口，则返回需停止共享的 `app_id`。
    pub(crate) stop_app_id: Option<String>,
}

/// 本地分离单个代理窗口（`DetachWindow`）：将窗口及其从属弹窗记入 `detached_window_ids` 并从本地拓扑摘除，
/// 避免宿主下一次拓扑刷新重新拉起已分离窗口；若该应用已无剩余非分离窗口，则将其移出 `desired_open_apps`
/// 并返回 `stop_app_id = Some(app_id)` 指示发送 `WindowCloseAppReq { app_id, quit_app: false }`。
#[must_use]
pub(crate) fn resolve_detach_window_action(
    cache: &mut WindowModeCache,
    window_id: u32,
) -> DetachWindowOutcome {
    let Some(app_id) = cache
        .topology
        .iter()
        .find(|w| w.window_id == window_id)
        .map(|w| w.app_id.clone())
    else {
        return DetachWindowOutcome {
            detached_window_ids: Vec::new(),
            stop_app_id: None,
        };
    };
    let mut detached_window_ids = vec![window_id];
    for w in &cache.topology {
        if w.parent_window_id == Some(window_id) && w.window_id != window_id {
            detached_window_ids.push(w.window_id);
        }
    }
    for &wid in &detached_window_ids {
        cache.detached_window_ids.insert(wid, app_id.clone());
    }
    cache
        .topology
        .retain(|w| w.window_id != window_id && w.parent_window_id != Some(window_id));
    let remaining = cache.topology.iter().any(|w| {
        w.app_id == app_id
            && matches!(
                w.state,
                WindowTopologyState::Normal | WindowTopologyState::Minimized
            )
            && !cache.detached_window_ids.contains_key(&w.window_id)
    });
    let stop_app_id = if remaining {
        None
    } else {
        cache.desired_open_apps.retain(|id| id != &app_id);
        Some(app_id)
    };
    DetachWindowOutcome {
        detached_window_ids,
        stop_app_id,
    }
}

/// 代理进程被用户关闭（如 `Cmd+Q`/Dock 退出、或末窗关闭后退出）或退出远端应用时的本地收敛：
/// 移出 `desired_open_apps`，并将该应用当前拓扑中残留的所有窗口记入 `detached_window_ids`
/// 并从本地拓扑摘除（绝不清空先前已分离记录），从而：
/// 1. `watch_only` 下不发送 `WindowCloseAppReq` 时，后续宿主拓扑刷新不会无限复活僵尸代理；
/// 2. 交互模式下在 `WindowCloseAppReq` 尚未到达宿主前的在途拓扑包不会闪回复活代理；
/// 3. 宿主确认停止共享后，`filter_and_prune_detached_topology` 会自动修剪 `detached_window_ids`。
pub(crate) fn resolve_proxy_closed_by_user(cache: &mut WindowModeCache, app_id: &str) -> Vec<u32> {
    let trimmed = app_id.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    cache.desired_open_apps.retain(|id| id != trimmed);
    let mut detached = Vec::new();
    for w in &cache.topology {
        if w.app_id == trimmed {
            cache
                .detached_window_ids
                .insert(w.window_id, trimmed.to_string());
            detached.push(w.window_id);
        }
    }
    cache.topology.retain(|w| w.app_id != trimmed);
    detached
}

/// 判定在给定 `watch_only` 状态下，点击悬浮栏静音切换后是否允许继续发送 `mute_host` 写标志。
#[must_use]
pub(crate) const fn effective_mute_host_for_toggle(
    watch_only: bool,
    cached_mute_host: bool,
) -> bool {
    if watch_only {
        false
    } else {
        cached_mute_host
    }
}

/// 将 `--dock-proxy` 子进程经 UDS 发回的控制与输入事件安全桥接到 `rc-ui` 活动会话。
pub struct UiDockProxyActionSink {
    app_handle: Arc<OnceLock<AppHandle>>,
}

impl UiDockProxyActionSink {
    /// 构造桥接回调接收器（`AppHandle` 在 Tauri `.setup()` 阶段延迟注入）。
    #[must_use]
    pub fn new(app_handle: Arc<OnceLock<AppHandle>>) -> Self {
        Self { app_handle }
    }

    fn with_app(&self, f: impl FnOnce(&AppHandle)) {
        if let Some(app) = self.app_handle.get() {
            f(app);
        }
    }
}

impl DockProxyActionSink for UiDockProxyActionSink {
    fn send_window_input_for_session(&self, sid: u64, window_id: u32, event: InputEvent) {
        if sid == 0 {
            return;
        }
        self.with_app(|app| {
            let st = app.state::<AppState>();
            st.send_window_input_fast(sid, window_id, event);
        });
    }

    fn send_window_unicode_text_for_session(&self, sid: u64, window_id: u32, text: String) {
        if sid == 0 {
            return;
        }
        self.with_app(|app| {
            let st = app.state::<AppState>();
            st.send_window_unicode_text_fast(sid, window_id, text);
        });
    }

    fn send_window_ctrl_for_session(&self, sid: u64, msg: DisplayControlMsg) {
        if sid == 0 {
            return;
        }
        self.with_app(|app| {
            let st = app.state::<AppState>();
            if st.is_client_locked() {
                return;
            }
            // 纵深防御：仅写/状态变更操作需要查询 `Coordinator::inner` 下的 `is_watch_only_for_session`，
            // `WindowRequestIdr` 等只读/恢复请求短路放行，彻底避免任何路径重入 `Coordinator::inner`。
            if is_window_ctrl_write_op(&msg) && st.dock_proxies.is_watch_only_for_session(sid) {
                return;
            }
            if let DisplayControlMsg::WindowCloseAppReq { ref app_id, .. } = msg {
                st.window_mode.untrack_desired_app_for_session(sid, app_id);
            }
            let Some(entry) = st.get_session_entry(sid) else {
                return;
            };
            let slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(active) = slot
                .active
                .as_ref()
                .filter(|a| !a.disconnecting && should_allow_window_ctrl(a.watch_only, &msg))
            else {
                return;
            };
            active.handle.send_window_ctrl(msg);
        });
    }

    fn start_window_file_drop_for_session(
        &self,
        sid: u64,
        window_id: u32,
        x: i32,
        y: i32,
        path: PathBuf,
    ) {
        if sid == 0 {
            return;
        }
        self.with_app(|app| {
            let st = app.state::<AppState>();
            if st.is_client_locked() || st.dock_proxies.is_watch_only_for_session(sid) {
                return;
            }
            let Some(entry) = st.get_session_entry(sid) else {
                return;
            };
            let slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(active) = slot
                .active
                .as_ref()
                .filter(|a| !a.disconnecting && !a.watch_only)
            {
                let _ = active
                    .handle
                    .start_window_file_drop(window_id, x, y, path, None);
            }
        });
    }

    fn cancel_window_file_drop_for_session(&self, sid: u64, blob_id: u64) {
        if sid == 0 {
            return;
        }
        self.with_app(|app| {
            let st = app.state::<AppState>();
            if st.is_client_locked() {
                return;
            }
            let Some(entry) = st.get_session_entry(sid) else {
                return;
            };
            let slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(active) = slot.active.as_ref().filter(|a| !a.disconnecting) {
                let _ = active.handle.cancel_window_file_drop(blob_id);
            }
        });
    }

    fn notify_window_idr_decoded_for_session(&self, sid: u64, stream_id: u8, frame_seq: u64) {
        if sid == 0 {
            return;
        }
        self.with_app(|app| {
            let st = app.state::<AppState>();
            let Some(entry) = st.get_session_entry(sid) else {
                return;
            };
            let slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(active) = slot.active.as_ref().filter(|a| !a.disconnecting) {
                active
                    .handle
                    .notify_window_idr_decoded(stream_id, frame_seq);
            }
        });
    }

    fn on_toggle_audio_mute_for_session(&self, sid: u64) {
        if sid == 0 {
            return;
        }
        self.with_app(|app| {
            let st = app.state::<AppState>();
            if st.is_client_locked() {
                return;
            }
            let Some(entry) = st.get_session_entry(sid) else {
                return;
            };
            let proxy_watch_only = st.dock_proxies.is_watch_only_for_session(sid);
            let session_watch_only = {
                let slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
                let Some(active) = slot.active.as_ref().filter(|a| !a.disconnecting) else {
                    return;
                };
                proxy_watch_only || active.watch_only
            };
            let (enabled, mute_host, mode) = {
                let mut caches = st
                    .window_mode
                    .caches
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let cache = caches.entry_mut(sid);
                cache.audio_enabled = !cache.audio_enabled;
                if cache.audio_enabled && cache.audio_mode == WindowAudioMode::Muted {
                    cache.audio_mode = WindowAudioMode::SharedAppsOnly;
                }
                let effective_mode = if cache.audio_enabled {
                    cache.audio_mode
                } else {
                    WindowAudioMode::Muted
                };
                let eff_mute_host =
                    effective_mute_host_for_toggle(session_watch_only, cache.mute_host);
                (cache.audio_enabled, eff_mute_host, effective_mode)
            };
            st.dock_proxies.set_audio_muted_for_session(sid, !enabled);
            {
                let mut slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
                let mut updated = false;
                if let Some(active) = slot.active.as_mut().filter(|a| !a.disconnecting) {
                    active.meta.audio_enabled = enabled;
                    active
                        .handle
                        .send(SessionCommand::SetAudioMuted { muted: !enabled });
                    let final_watch_only = session_watch_only || active.watch_only;
                    let final_mute_host =
                        effective_mute_host_for_toggle(final_watch_only, mute_host);
                    let final_mode = if final_watch_only && mode == WindowAudioMode::SystemMix {
                        WindowAudioMode::SharedAppsOnly
                    } else {
                        mode
                    };
                    active
                        .handle
                        .send_window_ctrl(DisplayControlMsg::WindowAudioControl {
                            enabled,
                            mute_host: final_mute_host,
                            mode: final_mode,
                        });
                    updated = true;
                }
                if updated {
                    if let Some((_, saved_meta)) = slot.last_session_params.as_mut() {
                        saved_meta.audio_enabled = enabled;
                    }
                }
            }
            let snap = st
                .window_mode
                .snapshot_incremental_for_session(&st.dock_proxies, sid);
            let _ = app.emit("window-mode://state", &snap);
        });
    }

    fn on_before_paste_shortcut_for_session(&self, sid: u64) {
        if sid == 0 {
            return;
        }
        self.with_app(|app| {
            let st = app.state::<AppState>();
            if st.is_client_locked() || st.dock_proxies.is_watch_only_for_session(sid) {
                return;
            }
            let Some(entry) = st.get_session_entry(sid) else {
                return;
            };
            // 先在叶锁内将单消费者出站剪贴板门控原子切换至当前单应用代理所属会话，再无锁唤醒剪贴板即时同步。
            st.set_proxy_clipboard_focus(sid, None);
            let slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(active) = slot
                .active
                .as_ref()
                .filter(|a| !a.disconnecting && !a.watch_only && a.meta.clipboard_enabled)
            {
                active.handle.sync_clipboard_now();
            }
        });
    }

    fn on_open_main_panel(&self) {
        self.with_app(|app| {
            if app.state::<AppState>().is_client_locked() {
                return;
            }
            let app_ui = app.clone();
            let _ = app.run_on_main_thread(move || {
                if app_ui.state::<AppState>().is_client_locked() {
                    return;
                }
                commands::show_and_focus_main_window(&app_ui);
            });
        });
    }

    fn on_detach_window_for_session(&self, sid: u64, window_id: u32) {
        if sid == 0 {
            return;
        }
        self.with_app(|app| {
            let st = app.state::<AppState>();
            if st.is_client_locked() {
                return;
            }
            let outcome = {
                let mut caches = st
                    .window_mode
                    .caches
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                caches
                    .get_mut(sid)
                    .map(|cache| resolve_detach_window_action(cache, window_id))
                    .unwrap_or(DetachWindowOutcome {
                        detached_window_ids: Vec::new(),
                        stop_app_id: None,
                    })
            };
            if outcome.detached_window_ids.is_empty() {
                st.dock_proxies
                    .unbind_local_window_for_session(sid, window_id);
            } else {
                for wid in outcome.detached_window_ids {
                    st.dock_proxies.unbind_local_window_for_session(sid, wid);
                }
            }
            if let Some(app_id) = outcome.stop_app_id {
                if !st.dock_proxies.is_watch_only_for_session(sid) {
                    if let Some(entry) = st.get_session_entry(sid) {
                        let slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(active) = slot
                            .active
                            .as_ref()
                            .filter(|a| !a.disconnecting && !a.watch_only)
                        {
                            active
                                .handle
                                .send_window_ctrl(DisplayControlMsg::WindowCloseAppReq {
                                    app_id,
                                    quit_app: false,
                                });
                        }
                    }
                }
            }
            let snap = st
                .window_mode
                .snapshot_incremental_for_session(&st.dock_proxies, sid);
            let _ = app.emit("window-mode://state", &snap);
        });
    }

    fn on_quit_remote_app_for_session(&self, sid: u64, app_id: &str) {
        if sid == 0 {
            return;
        }
        self.with_app(|app| {
            let st = app.state::<AppState>();
            if st.is_client_locked() || st.dock_proxies.is_watch_only_for_session(sid) {
                return;
            }
            let trimmed = app_id.trim();
            if trimmed.is_empty() {
                return;
            }
            let detached_wids = {
                let mut caches = st
                    .window_mode
                    .caches
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                caches
                    .get_mut(sid)
                    .map(|cache| resolve_proxy_closed_by_user(cache, trimmed))
                    .unwrap_or_default()
            };
            for wid in detached_wids {
                st.dock_proxies.unbind_local_window_for_session(sid, wid);
            }
            if let Some(entry) = st.get_session_entry(sid) {
                let slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(active) = slot
                    .active
                    .as_ref()
                    .filter(|a| !a.disconnecting && !a.watch_only)
                {
                    active
                        .handle
                        .send_window_ctrl(DisplayControlMsg::WindowCloseAppReq {
                            app_id: trimmed.to_string(),
                            quit_app: true,
                        });
                }
            }
            let snap = st
                .window_mode
                .snapshot_incremental_for_session(&st.dock_proxies, sid);
            let _ = app.emit("window-mode://state", &snap);
        });
    }

    fn on_set_privacy_mode_for_session(&self, sid: u64, mode: String) {
        if sid == 0 {
            return;
        }
        self.with_app(|app| {
            super::security::handle_proxy_set_privacy_mode(app, sid, mode);
        });
    }

    fn on_open_privacy_style_config_for_session(&self, sid: u64) {
        if sid == 0 {
            return;
        }
        self.with_app(|app| {
            super::security::handle_proxy_open_main_prompt(
                app,
                sid,
                "window-mode://open-privacy-style",
            );
        });
    }

    fn on_toggle_host_mute_for_session(&self, sid: u64) {
        if sid == 0 {
            return;
        }
        self.with_app(|app| {
            super::security::handle_proxy_toggle_host_mute(app, sid);
        });
    }

    fn on_toggle_lock_on_exit_for_session(&self, sid: u64) {
        if sid == 0 {
            return;
        }
        self.with_app(|app| {
            super::security::handle_proxy_toggle_lock_on_exit(app, sid);
        });
    }

    fn on_lock_remote_screen_for_session(&self, sid: u64) {
        if sid == 0 {
            return;
        }
        self.with_app(|app| {
            super::security::handle_proxy_lock_remote_screen(app, sid);
        });
    }

    fn on_open_desktop_unlock_for_session(&self, sid: u64) {
        if sid == 0 {
            return;
        }
        self.with_app(|app| {
            super::security::handle_proxy_open_main_prompt(
                app,
                sid,
                "window-mode://open-desktop-unlock",
            );
        });
    }

    fn on_proxy_window_focus_changed_for_session(&self, sid: u64, window_id: u32, focused: bool) {
        if sid == 0 {
            return;
        }
        self.with_app(|app| {
            let st = app.state::<AppState>();
            if focused && !st.is_client_locked() && !st.dock_proxies.is_watch_only_for_session(sid)
            {
                st.set_proxy_clipboard_focus(sid, Some(window_id));
                if let Some(entry) = st.get_session_entry(sid) {
                    let slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(active) = slot
                        .active
                        .as_ref()
                        .filter(|a| !a.disconnecting && !a.watch_only && a.meta.clipboard_enabled)
                    {
                        active.handle.sync_clipboard_now();
                    }
                }
                #[cfg(target_os = "macos")]
                {
                    let _ = st.sync_local_caps_lock_to_session(sid, false);
                }
            } else {
                st.clear_proxy_clipboard_focus_if_match(sid, Some(window_id));
            }
        });
    }

    fn on_proxy_closed_by_user_for_session(&self, sid: u64, app_id: &str) {
        if sid == 0 {
            return;
        }
        self.with_app(|app| {
            let st = app.state::<AppState>();
            st.clear_proxy_clipboard_focus_if_sid(sid);
            let detached_wids = {
                let mut caches = st
                    .window_mode
                    .caches
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                caches
                    .get_mut(sid)
                    .map(|cache| resolve_proxy_closed_by_user(cache, app_id))
                    .unwrap_or_default()
            };
            for wid in detached_wids {
                st.dock_proxies.unbind_local_window_for_session(sid, wid);
            }
            if st.is_client_locked() {
                return;
            }
            if let Some(entry) = st.get_session_entry(sid) {
                let slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(active) = slot
                    .active
                    .as_ref()
                    .filter(|a| !a.disconnecting && !a.watch_only)
                {
                    active
                        .handle
                        .send_window_ctrl(DisplayControlMsg::WindowCloseAppReq {
                            app_id: app_id.to_string(),
                            quit_app: false,
                        });
                }
            }
        });
    }

    fn on_proxy_list_changed_for_session(&self, sid: u64, active_apps: Vec<String>) {
        if sid == 0 {
            return;
        }
        self.with_app(|app| {
            let st = app.state::<AppState>();
            let is_empty = active_apps.is_empty();
            let _ = app.emit(
                "window-mode://active-apps",
                serde_json::json!({
                    "sessionId": sid,
                    "apps": &active_apps,
                }),
            );
            let snap = st
                .window_mode
                .snapshot_incremental_for_session(&st.dock_proxies, sid);
            let _ = app.emit("window-mode://state", &snap);
            if is_empty {
                st.clear_proxy_clipboard_focus_if_sid(sid);
                super::events::mute_audio_if_idle_tools_only(&st, sid);
                let app_idle = app.clone();
                tauri::async_runtime::spawn_blocking(move || {
                    super::events::maybe_disconnect_idle_window_mode_session(&app_idle, sid);
                });
                let app_fin = app.clone();
                let _ = app.run_on_main_thread(move || {
                    crate::main_app::finalize_after_child_window_destroyed(&app_fin, "");
                });
            }
        });
    }
}
