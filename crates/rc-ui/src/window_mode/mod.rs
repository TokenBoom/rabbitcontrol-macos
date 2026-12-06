//! 控制端单应用无缝窗口模式状态机、Dock 代理桥接、事件转发与 IPC 命令模块。
//!
//! 职责边界（Wave 2B）：
//! - 全模块 `#![deny(unsafe_code)]` 与 `#![deny(missing_docs)]`（原生 AppKit / Metal / UDS FFI
//!   完整隔离在独立 crate `rc-dock-proxy-macos` 内）；
//! - 封装 [`WindowModeRuntime`] 缓存远端能力、应用目录、静态图标、未读角标、音频/显示偏好与
//!   当前已打开的 `app_id` 列表，支持断网重连后自动重放打开的应用与音频/显示配置；
//! - 向 `rc-ui` 的 7 处最小状态机钩子提供 1~3 行清晰委托入口，不膨胀既有高压文件。

#![deny(unsafe_code)]
#![deny(missing_docs)]

pub(crate) mod commands;
pub(crate) mod events;
pub(crate) mod security;
pub(crate) mod sink;

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use rc_dock_proxy_macos::{
    DockProxyActionSink, DockProxyConfig, DockProxyCoordinator, NoopActionSink,
};
use rc_ui::display_ctrl::{
    RemoteAppInfo, WindowAudioMode, WindowDisplaySchemeMode, WindowModeCapabilities,
    WindowTopologyItem,
};
use tauri::AppHandle;

pub(crate) use events::{
    handle_window_session_update, is_window_mode_update, on_session_attached,
    on_session_ended_terminal, on_session_replaced_for_new_connect,
};
pub(crate) use sink::UiDockProxyActionSink;

/// 内置 RabbitControl 品牌角标 PNG 字节，用于合成独立 Dock 代理图标右下角角标。
const BRAND_ICON_PNG: &[u8] = include_bytes!("../../icons/128x128.png");

static TEST_SOCKET_SEQ: AtomicU64 = AtomicU64::new(1);

/// 前端应用选择器读取的单应用窗口模式完整状态快照。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowModeStateSnapshot {
    /// 当前活动远控会话代际号（无活动会话时为 `None`，用于前端防跨会话串台，LIFE-P0-3）。
    pub session_id: Option<u64>,
    /// 当前活动远控会话绑定的规范化设备键（无活动会话时为 `None`，用于前端防跨设备串台，LIFE-P0-3）。
    pub device_key: Option<String>,
    /// 是否已收到当前会话对端上报的能力协商帧（未收到前前端维持加载态，不误报不支持）。
    pub capabilities_received: bool,
    /// 对端上报的单应用窗口模式能力摘要。
    pub capabilities: WindowModeCapabilities,
    /// 最近一次拉取的远端应用列表。
    pub apps: Vec<RemoteAppInfo>,
    /// 已缓存的应用静态图标（`app_id -> png_base64`）。
    pub icons: HashMap<String, String>,
    /// 当前运行中的独立 Dock 代理 `app_id` 列表。
    pub active_apps: Vec<String>,
    /// 用户当前期望保持打开的 `app_id` 列表（用于重连自动重放）。
    pub desired_apps: Vec<String>,
    /// 当前开启的单应用窗口音频推送开关（默认 `true`）。
    pub audio_enabled: bool,
    /// 当前开启的被控端应用/宿主静音开关（默认 `true`）。
    pub mute_host: bool,
    /// 当前单应用音频采集模式（`"shared_apps_only"` / `"system_mix"` / `"muted"`）。
    pub audio_mode: WindowAudioMode,
    /// 当前宿主机窗口采集显示方案（`"physical_screen"` / `"virtual_display"`）。
    pub display_scheme: WindowDisplaySchemeMode,
    /// 各应用最新未读红点角标文案（`app_id -> badge_label`）。
    pub badges: HashMap<String, Option<String>>,
    /// 当前活跃共享窗口拓扑快照。
    pub topology: Vec<WindowTopologyItem>,
    /// 当前是否处于观看只读模式。
    pub watch_only: bool,
    /// 被控端当前是否处于系统锁屏界面。
    pub host_screen_locked: bool,
    /// 被控端当前是否处于登录前界面（`LoginWindow`）。
    pub host_login_window: bool,
    /// 当前被控端锁屏系统登录用户名（仅本人账号自控时由被控端提供）。
    pub host_lock_username: Option<String>,
    /// 被控端是否具备通过密码直接解锁物理桌面的平台能力。
    pub supports_desktop_unlock: bool,
    /// 本会话当前是否允许直接输入密码解锁被控端桌面（本人自控且非只读观看）。
    pub can_desktop_unlock: bool,
    /// 当前生效防窥模式（`"off"` | `"privacy"` | `"black"`）。
    pub privacy_mode: String,
    /// 当前生效防窥预设 ID（`"preset-1"`..`"preset-6"` | `"custom"`）。
    pub privacy_preset: String,
    /// 被控端是否支持物理隐私幕布。
    pub privacy_supported: bool,
    /// 被控端本机扬声器是否静音运行。
    pub host_system_muted: bool,
    /// 远控结束时是否恢复被控端原声音设置。
    pub host_restore_audio_on_exit: bool,
    /// 远控结束时是否自动锁定被控端屏幕。
    pub lock_on_exit: bool,
    /// 当前链路传输模式展示文案（如 `"UDP LAN"` / `"UDP P2P"` / `"mTLS 中继"`）。
    pub transport_label: String,
    /// 对端设备证书指纹摘要（可选）。
    pub peer_fingerprint: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct WindowModeCache {
    pub(crate) session_id: Option<u64>,
    pub(crate) device_key: Option<String>,
    pub(crate) capabilities_received: bool,
    pub(crate) capabilities: WindowModeCapabilities,
    pub(crate) apps: Vec<RemoteAppInfo>,
    pub(crate) icons_base64: HashMap<String, String>,
    pub(crate) icons_png_bytes: HashMap<String, Vec<u8>>,
    pub(crate) badges: HashMap<String, Option<String>>,
    pub(crate) topology: Vec<WindowTopologyItem>,
    pub(crate) detached_window_ids: HashMap<u32, String>,
    pub(crate) desired_open_apps: Vec<String>,
    pub(crate) audio_enabled: bool,
    pub(crate) mute_host: bool,
    pub(crate) audio_mode: WindowAudioMode,
    pub(crate) display_scheme: WindowDisplaySchemeMode,
    pub(crate) replayed_for_sid: Option<u64>,
    pub(crate) cursor_kind_by_shape_id: HashMap<u64, &'static str>,
    pub(crate) last_forwarded_cursor_kind: Option<&'static str>,
    pub(crate) host_screen_locked: bool,
    pub(crate) host_login_window: bool,
    pub(crate) host_lock_username: Option<String>,
    pub(crate) supports_desktop_unlock: bool,
    pub(crate) privacy_mode: String,
    pub(crate) privacy_preset: String,
    pub(crate) privacy_supported: bool,
    pub(crate) host_system_muted: bool,
    pub(crate) host_restore_audio_on_exit: bool,
    pub(crate) lock_on_exit: bool,
    pub(crate) transport_label: String,
    pub(crate) peer_fingerprint: Option<String>,
}

impl Default for WindowModeCache {
    fn default() -> Self {
        Self {
            session_id: None,
            device_key: None,
            capabilities_received: false,
            capabilities: WindowModeCapabilities::default(),
            apps: Vec::new(),
            icons_base64: HashMap::new(),
            icons_png_bytes: HashMap::new(),
            badges: HashMap::new(),
            topology: Vec::new(),
            detached_window_ids: HashMap::new(),
            desired_open_apps: Vec::new(),
            audio_enabled: true,
            mute_host: true,
            audio_mode: WindowAudioMode::SharedAppsOnly,
            display_scheme: WindowDisplaySchemeMode::PhysicalScreen,
            replayed_for_sid: None,
            cursor_kind_by_shape_id: HashMap::new(),
            last_forwarded_cursor_kind: None,
            host_screen_locked: false,
            host_login_window: false,
            host_lock_username: None,
            supports_desktop_unlock: false,
            privacy_mode: "off".to_string(),
            privacy_preset: "preset-1".to_string(),
            privacy_supported: true,
            host_system_muted: false,
            host_restore_audio_on_exit: true,
            lock_on_exit: false,
            transport_label: String::new(),
            peer_fingerprint: None,
        }
    }
}

/// 挂载在 [`crate::state::AppState`] 中的单应用窗口模式运行时状态容器。
pub struct WindowModeRuntime {
    pub(crate) app_handle: Arc<OnceLock<AppHandle>>,
    pub(crate) cache: Mutex<WindowModeCache>,
    pub(crate) picker_open: AtomicBool,
}

impl WindowModeRuntime {
    /// 构造默认运行时状态及配对的 [`DockProxyCoordinator`]。
    ///
    /// - 当 `test_temp_dir` 为 `Some` 时使用独立临时目录、唯一 UDS 路径与 `spawn_processes = false`，
    ///   保证并发单元测试零端口/套接字碰撞且不真实拉起子进程；
    /// - 生产环境绑定默认 UDS 并携带内置品牌角标 PNG 供合成独立 Dock 图标。
    pub fn new_with_coordinator(
        initial_locked: bool,
        test_temp_dir: Option<&Path>,
    ) -> (Self, Arc<DockProxyCoordinator>) {
        let app_handle = Arc::new(OnceLock::new());
        let sink: Arc<dyn DockProxyActionSink> =
            Arc::new(UiDockProxyActionSink::new(Arc::clone(&app_handle)));

        let config = if cfg!(test) || test_temp_dir.is_some() {
            let seq = TEST_SOCKET_SEQ.fetch_add(1, Ordering::AcqRel);
            let cache_root = match test_temp_dir {
                Some(dir) => dir.join(format!("dock-proxies-{seq}")),
                None => std::env::temp_dir()
                    .join(format!("rc-dp-test-cache-{}-{seq}", std::process::id())),
            };
            DockProxyConfig {
                cache_root,
                socket_path: Some(
                    std::env::temp_dir()
                        .join(format!("rc-dp-test-{}-{seq}.sock", std::process::id())),
                ),
                brand_icon_png: Some(BRAND_ICON_PNG.to_vec()),
                spawn_processes: false,
                exe_sha_provider: None,
            }
        } else {
            DockProxyConfig {
                brand_icon_png: Some(BRAND_ICON_PNG.to_vec()),
                ..DockProxyConfig::default()
            }
        };

        let coordinator = match DockProxyCoordinator::with_config(config, Arc::clone(&sink)) {
            Ok(coord) => Arc::new(coord),
            Err(err) => {
                eprintln!("[rc-ui] 初始化 DockProxyCoordinator 失败，降级离线兜底实例: {err}");
                let fallback_seq = TEST_SOCKET_SEQ.fetch_add(1, Ordering::AcqRel);
                let fallback_cfg = DockProxyConfig {
                    cache_root: std::env::temp_dir().join(format!(
                        "rc-dp-fallback-{}-{fallback_seq}",
                        std::process::id()
                    )),
                    socket_path: Some(std::env::temp_dir().join(format!(
                        "rc-dp-fb-{}-{fallback_seq}.sock",
                        std::process::id()
                    ))),
                    brand_icon_png: Some(BRAND_ICON_PNG.to_vec()),
                    spawn_processes: false,
                    exe_sha_provider: None,
                };
                Arc::new(
                    DockProxyCoordinator::with_config(fallback_cfg, Arc::new(NoopActionSink))
                        .expect("init fallback DockProxyCoordinator"),
                )
            }
        };
        if initial_locked {
            coordinator.set_client_locked(true);
        }

        (
            Self {
                app_handle,
                cache: Mutex::new(WindowModeCache::default()),
                picker_open: AtomicBool::new(false),
            },
            coordinator,
        )
    }

    /// 在 Tauri `.setup()` 阶段绑定 `AppHandle` 并注册 `UNUserNotificationCenter` 点击跳转与未打开应用拉起回调。
    pub fn bind_app_handle(&self, app: AppHandle, coordinator: Arc<DockProxyCoordinator>) {
        let app_for_notif = app.clone();
        let _ = self.app_handle.set(app);
        rc_dock_proxy_macos::configure_with_coordinator_and_fallback(
            coordinator,
            Some(Arc::new(move |app_id, _window_id, _fallback_name| {
                events::handle_unopened_app_notification_click(&app_for_notif, &app_id);
            })),
        );
    }

    fn build_snapshot(
        &self,
        coordinator: &DockProxyCoordinator,
        include_icons: bool,
    ) -> WindowModeStateSnapshot {
        let active_apps = coordinator.active_app_ids();
        let watch_only = coordinator.is_watch_only();
        let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        WindowModeStateSnapshot {
            session_id: cache.session_id,
            device_key: cache.device_key.clone(),
            capabilities_received: cache.capabilities_received,
            capabilities: cache.capabilities,
            apps: cache.apps.clone(),
            icons: if include_icons {
                cache.icons_base64.clone()
            } else {
                HashMap::new()
            },
            active_apps,
            desired_apps: cache.desired_open_apps.clone(),
            audio_enabled: cache.audio_enabled,
            mute_host: cache.mute_host,
            audio_mode: cache.audio_mode,
            display_scheme: cache.display_scheme,
            badges: cache.badges.clone(),
            topology: cache.topology.clone(),
            watch_only,
            host_screen_locked: cache.host_screen_locked,
            host_login_window: cache.host_login_window,
            host_lock_username: cache.host_lock_username.clone(),
            supports_desktop_unlock: cache.supports_desktop_unlock,
            can_desktop_unlock: cache.supports_desktop_unlock && !watch_only,
            privacy_mode: cache.privacy_mode.clone(),
            privacy_preset: cache.privacy_preset.clone(),
            privacy_supported: cache.privacy_supported,
            host_system_muted: cache.host_system_muted,
            host_restore_audio_on_exit: cache.host_restore_audio_on_exit,
            lock_on_exit: cache.lock_on_exit,
            transport_label: cache.transport_label.clone(),
            peer_fingerprint: cache.peer_fingerprint.clone(),
        }
    }

    /// 构建供前端拉取（`window_mode_get_state`）的单应用窗口模式完整状态快照（含全量静态图标）。
    #[must_use]
    pub fn snapshot(&self, coordinator: &DockProxyCoordinator) -> WindowModeStateSnapshot {
        self.build_snapshot(coordinator, true)
    }

    /// 构建供 `"window-mode://state"` 增量事件广播的轻量状态快照（省略全量 `icons` 映射，PERF-P1-3）。
    #[must_use]
    pub fn snapshot_incremental(
        &self,
        coordinator: &DockProxyCoordinator,
    ) -> WindowModeStateSnapshot {
        self.build_snapshot(coordinator, false)
    }

    /// 查询当前单应用窗口模式缓存的音频推送开关（供桌面热升级尊重单应用静音偏好，AUDIO-P0-1）。
    #[must_use]
    pub(crate) fn is_audio_enabled(&self) -> bool {
        let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        cache.audio_enabled
    }

    /// 更新前端应用窗口选择器模态框的开合状态。
    pub(crate) fn set_picker_open(&self, open: bool) {
        self.picker_open.store(open, Ordering::Release);
    }

    /// 查询前端应用窗口选择器模态框当前是否处于打开态。
    #[must_use]
    pub(crate) fn is_picker_open(&self) -> bool {
        self.picker_open.load(Ordering::Acquire)
    }

    /// 查询当前是否仍有用户期望保持打开的单应用列表。
    #[must_use]
    pub(crate) fn has_desired_apps(&self) -> bool {
        let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        !cache.desired_open_apps.is_empty()
    }

    /// 记录用户期望打开的 `app_id`（幂等去重，保序）。
    pub(crate) fn track_desired_app(&self, app_id: &str) {
        if app_id.is_empty() {
            return;
        }
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        if !cache.desired_open_apps.iter().any(|id| id == app_id) {
            cache.desired_open_apps.push(app_id.to_string());
        }
    }

    /// 移除不再需要保持打开的 `app_id`。
    pub(crate) fn untrack_desired_app(&self, app_id: &str) {
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        cache.desired_open_apps.retain(|id| id != app_id);
    }

    /// 清除指定应用下已本地分离的窗口抑制记录（重新打开、关闭或退出该应用时调用）。
    pub(crate) fn clear_detached_windows_for_app(&self, app_id: &str) {
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        cache.detached_window_ids.retain(|_, aid| aid != app_id);
    }

    /// 清空全部期望打开应用与会话期临时拓扑缓存（终态断开、锁屏或登出时调用）。
    pub(crate) fn clear_session_runtime(&self) {
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        cache.session_id = None;
        cache.device_key = None;
        cache.capabilities_received = false;
        cache.capabilities = WindowModeCapabilities::default();
        cache.apps.clear();
        cache.icons_base64.clear();
        cache.icons_png_bytes.clear();
        cache.badges.clear();
        cache.topology.clear();
        cache.detached_window_ids.clear();
        cache.desired_open_apps.clear();
        cache.replayed_for_sid = None;
        cache.cursor_kind_by_shape_id.clear();
        cache.last_forwarded_cursor_kind = None;
        cache.host_screen_locked = false;
        cache.host_login_window = false;
        cache.host_lock_username = None;
        cache.supports_desktop_unlock = false;
        cache.privacy_mode = "off".to_string();
        cache.host_system_muted = false;
        cache.transport_label.clear();
        cache.peer_fingerprint = None;
    }

    /// 重置重连重放标记（保留 `desired_open_apps` 与音频/显示方案供新会话自动重放）。
    /// 仅清空与旧会话强绑定的瞬态拓扑/能力/光标/安全缓存字段（调用方已持有 `cache` 锁）。
    pub(crate) fn reset_cache_for_new_session(cache: &mut WindowModeCache) {
        cache.capabilities_received = false;
        cache.replayed_for_sid = None;
        cache.topology.clear();
        cache.detached_window_ids.clear();
        cache.cursor_kind_by_shape_id.clear();
        cache.last_forwarded_cursor_kind = None;
        cache.host_screen_locked = false;
        cache.host_login_window = false;
        cache.host_lock_username = None;
        cache.supports_desktop_unlock = false;
        cache.privacy_mode = "off".to_string();
        cache.host_system_muted = false;
        cache.transport_label.clear();
        cache.peer_fingerprint = None;
    }

    #[cfg(test)]
    pub(crate) fn prepare_for_new_session_replay(&self) {
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        Self::reset_cache_for_new_session(&mut cache);
    }
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
