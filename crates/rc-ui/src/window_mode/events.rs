//! 会话生命周期绑定、单应用 `SessionUpdate::Window*` 事件转发与重连自动重放。

#![deny(unsafe_code)]
#![deny(missing_docs)]

use std::sync::Arc;

use rc_dock_proxy_macos::{DockProxyCoordinator, DockProxyError, RemoteNotificationRequest};
use rc_ui::display_ctrl::{
    base64_decode, DisplayControlMsg, WindowAudioMode, WindowDisplaySchemeMode,
    MAX_APP_ICONS_PER_REQUEST,
};
use rc_ui::session_bridge::{SessionHandle, SessionUpdate};
use tauri::{AppHandle, Emitter};

use crate::state::AppState;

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

/// 在新建或重连会话激活时绑定零主线程视频帧接收回调并同步只读状态。
pub(crate) fn on_session_attached(st: &AppState, handle: &SessionHandle, watch_only: bool) {
    handle.set_window_frame_sink(Some(DockProxyCoordinator::make_window_frame_sink(
        Arc::clone(&st.dock_proxies),
    )));
    st.dock_proxies.set_watch_only(watch_only);
    st.window_mode.prepare_for_new_session_replay();
}

/// 在会话终态结束（非自动重连中）或重连彻底耗尽时清理所有 Dock 代理与窗口模式缓存。
pub(crate) fn on_session_ended_terminal(app: &AppHandle, st: &AppState) {
    st.window_mode.clear_session_runtime();
    st.dock_proxies.on_session_ended();
    let snap = st.window_mode.snapshot(&st.dock_proxies);
    let _ = app.emit("window-mode://state", &snap);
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
    active
        .handle
        .send_window_ctrl(DisplayControlMsg::WindowAudioControl {
            enabled: audio_enabled,
            mute_host,
            mode: audio_mode,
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
    match upd {
        SessionUpdate::WindowModeCapabilities(caps) => {
            let should_auto_list_apps = {
                let mut cache = st
                    .window_mode
                    .cache
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                cache.capabilities = *caps;
                cache.capabilities_received = true;
                caps.supports_window_mode && cache.apps.is_empty()
            };
            if caps.supports_window_mode {
                replay_open_apps_after_capabilities(st, sid);
            }
            if should_auto_list_apps {
                let slot = st.session.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(active) = slot.as_ref().filter(|a| a.id == sid && !a.disconnecting) {
                    active
                        .handle
                        .send_window_ctrl(DisplayControlMsg::WindowListAppsReq);
                }
            }
            let _ = app.emit("window-mode://capabilities", caps);
            let snap = st.window_mode.snapshot(&st.dock_proxies);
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
            let snap = st.window_mode.snapshot(&st.dock_proxies);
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
            let _ = app.emit("window-mode://app-icons", icons);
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
            if !ok {
                st.window_mode.untrack_desired_app(app_id);
            }
            let _ = app.emit(
                "window-mode://open-result",
                serde_json::json!({
                    "appId": app_id,
                    "ok": ok,
                    "error": error,
                    "windows": windows,
                }),
            );
            let snap = st.window_mode.snapshot(&st.dock_proxies);
            let _ = app.emit("window-mode://state", &snap);
            true
        }
        SessionUpdate::WindowTopology { revision, windows } => {
            {
                let mut cache = st
                    .window_mode
                    .cache
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                cache.topology = windows.clone();
            }
            if let Err(err) = st.dock_proxies.handle_topology_update(*revision, windows) {
                let restart_required =
                    matches!(err, DockProxyError::BinaryUpdatedRestartRequired { .. });
                let _ = app.emit(
                    "window-mode://error",
                    serde_json::json!({
                        "message": err.to_string(),
                        "restartRequired": restart_required,
                    }),
                );
            }
            let _ = app.emit(
                "window-mode://topology",
                serde_json::json!({
                    "revision": revision,
                    "windows": windows,
                }),
            );
            let snap = st.window_mode.snapshot(&st.dock_proxies);
            let _ = app.emit("window-mode://state", &snap);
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
