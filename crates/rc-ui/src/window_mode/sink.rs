//! `DockProxyActionSink` 的 `rc-ui` 桥接实现：将代理进程交互事件安全转发至活动 `SessionHandle` 与主界面。

#![deny(unsafe_code)]
#![deny(missing_docs)]

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use rc_dock_proxy_macos::DockProxyActionSink;
use rc_input::InputEvent;
use rc_ui::display_ctrl::{DisplayControlMsg, WindowAudioMode};
use rc_ui::session_bridge::SessionCommand;
use tauri::{AppHandle, Emitter, Manager};

use crate::commands;
use crate::state::AppState;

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
    fn send_window_input(&self, window_id: u32, event: InputEvent) {
        self.with_app(|app| {
            let st = app.state::<AppState>();
            if st.is_client_locked() {
                return;
            }
            let slot = st.session.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(active) = slot.as_ref().filter(|a| !a.disconnecting && !a.watch_only) {
                active.handle.send_window_input_fast(window_id, event);
            }
        });
    }

    fn send_window_unicode_text(&self, window_id: u32, text: String) {
        self.with_app(|app| {
            let st = app.state::<AppState>();
            if st.is_client_locked() {
                return;
            }
            let slot = st.session.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(active) = slot.as_ref().filter(|a| !a.disconnecting && !a.watch_only) {
                active.handle.send_window_unicode_text(window_id, text);
            }
        });
    }

    fn send_window_ctrl(&self, msg: DisplayControlMsg) {
        self.with_app(|app| {
            let st = app.state::<AppState>();
            if st.is_client_locked() {
                return;
            }
            if !should_allow_window_ctrl(st.dock_proxies.is_watch_only(), &msg) {
                return;
            }
            if let DisplayControlMsg::WindowCloseAppReq { ref app_id, .. } = msg {
                st.window_mode.untrack_desired_app(app_id);
            }
            let slot = st.session.lock().unwrap_or_else(|e| e.into_inner());
            let Some(active) = slot
                .as_ref()
                .filter(|a| !a.disconnecting && should_allow_window_ctrl(a.watch_only, &msg))
            else {
                return;
            };
            active.handle.send_window_ctrl(msg);
        });
    }

    fn start_window_file_drop(&self, window_id: u32, x: i32, y: i32, path: PathBuf) {
        self.with_app(|app| {
            let st = app.state::<AppState>();
            if st.is_client_locked() {
                return;
            }
            let slot = st.session.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(active) = slot.as_ref().filter(|a| !a.disconnecting && !a.watch_only) {
                let _ = active
                    .handle
                    .start_window_file_drop(window_id, x, y, path, None);
            }
        });
    }

    fn cancel_window_file_drop(&self, blob_id: u64) {
        self.with_app(|app| {
            let st = app.state::<AppState>();
            let slot = st.session.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(active) = slot.as_ref().filter(|a| !a.disconnecting) {
                let _ = active.handle.cancel_window_file_drop(blob_id);
            }
        });
    }

    fn notify_window_idr_decoded(&self, stream_id: u8, frame_seq: u64) {
        self.with_app(|app| {
            let st = app.state::<AppState>();
            let slot = st.session.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(active) = slot.as_ref().filter(|a| !a.disconnecting) {
                active
                    .handle
                    .notify_window_idr_decoded(stream_id, frame_seq);
            }
        });
    }

    fn on_toggle_audio_mute(&self) {
        self.with_app(|app| {
            let st = app.state::<AppState>();
            if st.is_client_locked() || st.dock_proxies.is_watch_only() {
                return;
            }
            // 观看只读模式下严禁修改被控端宿主静音状态或下发写音频控制。
            let is_writable_session = {
                let slot = st.session.lock().unwrap_or_else(|e| e.into_inner());
                slot.as_ref()
                    .is_some_and(|a| !a.disconnecting && !a.watch_only)
            };
            if !is_writable_session {
                return;
            }
            let (enabled, mute_host, mode) = {
                let mut cache = st
                    .window_mode
                    .cache
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                cache.audio_enabled = !cache.audio_enabled;
                if cache.audio_enabled && cache.audio_mode == WindowAudioMode::Muted {
                    cache.audio_mode = WindowAudioMode::SharedAppsOnly;
                }
                let effective_mode = if cache.audio_enabled {
                    cache.audio_mode
                } else {
                    WindowAudioMode::Muted
                };
                (cache.audio_enabled, cache.mute_host, effective_mode)
            };
            st.dock_proxies.set_audio_muted(!enabled);
            {
                let slot = st.session.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(active) = slot.as_ref().filter(|a| !a.disconnecting && !a.watch_only) {
                    active
                        .handle
                        .send_window_ctrl(DisplayControlMsg::WindowAudioControl {
                            enabled,
                            mute_host,
                            mode,
                        });
                }
            }
            let snap = st.window_mode.snapshot(&st.dock_proxies);
            let _ = app.emit("window-mode://state", &snap);
        });
    }

    fn on_before_paste_shortcut(&self) {
        self.with_app(|app| {
            let st = app.state::<AppState>();
            if st.is_client_locked() || st.dock_proxies.is_watch_only() {
                return;
            }
            let slot = st.session.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(active) = slot
                .as_ref()
                .filter(|a| !a.disconnecting && !a.watch_only && a.meta.clipboard_enabled)
            {
                // 立即唤醒会话循环执行一次本地剪贴板泵送（因已开启 `clipboard_enabled`，不会重置 epoch），
                // 确保紧随其后的 `Cmd+V` 在被控端粘贴最新剪贴板内容。
                active
                    .handle
                    .send(SessionCommand::SetClipboardEnabled { enabled: true });
            }
        });
    }

    fn on_open_main_panel(&self) {
        self.with_app(|app| {
            let app_ui = app.clone();
            let _ = app.run_on_main_thread(move || {
                commands::show_and_focus_main_window(&app_ui);
            });
        });
    }

    fn on_proxy_closed_by_user(&self, app_id: &str) {
        self.with_app(|app| {
            let st = app.state::<AppState>();
            st.window_mode.untrack_desired_app(app_id);
            if st.is_client_locked() {
                return;
            }
            let slot = st.session.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(active) = slot.as_ref().filter(|a| !a.disconnecting && !a.watch_only) {
                active
                    .handle
                    .send_window_ctrl(DisplayControlMsg::WindowCloseAppReq {
                        app_id: app_id.to_string(),
                        quit_app: false,
                    });
            }
        });
    }

    fn on_proxy_list_changed(&self, active_apps: Vec<String>) {
        self.with_app(|app| {
            let st = app.state::<AppState>();
            let is_empty = active_apps.is_empty();
            let _ = app.emit("window-mode://active-apps", &active_apps);
            let snap = st.window_mode.snapshot(&st.dock_proxies);
            let _ = app.emit("window-mode://state", &snap);
            if is_empty {
                super::events::maybe_disconnect_idle_window_mode_session(app);
            }
        });
    }
}
