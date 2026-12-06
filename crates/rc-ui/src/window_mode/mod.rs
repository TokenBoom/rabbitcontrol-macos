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
}

#[derive(Debug, Clone)]
pub(crate) struct WindowModeCache {
    pub(crate) capabilities_received: bool,
    pub(crate) capabilities: WindowModeCapabilities,
    pub(crate) apps: Vec<RemoteAppInfo>,
    pub(crate) icons_base64: HashMap<String, String>,
    pub(crate) icons_png_bytes: HashMap<String, Vec<u8>>,
    pub(crate) badges: HashMap<String, Option<String>>,
    pub(crate) topology: Vec<WindowTopologyItem>,
    pub(crate) desired_open_apps: Vec<String>,
    pub(crate) audio_enabled: bool,
    pub(crate) mute_host: bool,
    pub(crate) audio_mode: WindowAudioMode,
    pub(crate) display_scheme: WindowDisplaySchemeMode,
    pub(crate) replayed_for_sid: Option<u64>,
}

impl Default for WindowModeCache {
    fn default() -> Self {
        Self {
            capabilities_received: false,
            capabilities: WindowModeCapabilities::default(),
            apps: Vec::new(),
            icons_base64: HashMap::new(),
            icons_png_bytes: HashMap::new(),
            badges: HashMap::new(),
            topology: Vec::new(),
            desired_open_apps: Vec::new(),
            audio_enabled: true,
            mute_host: true,
            audio_mode: WindowAudioMode::SharedAppsOnly,
            display_scheme: WindowDisplaySchemeMode::PhysicalScreen,
            replayed_for_sid: None,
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

    /// 在 Tauri `.setup()` 阶段绑定 `AppHandle` 并注册 `UNUserNotificationCenter` 点击跳转协调器。
    pub fn bind_app_handle(&self, app: AppHandle, coordinator: Arc<DockProxyCoordinator>) {
        let _ = self.app_handle.set(app);
        rc_dock_proxy_macos::configure_with_coordinator(coordinator);
    }

    /// 构建供前端展示的单应用窗口模式状态快照。
    #[must_use]
    pub fn snapshot(&self, coordinator: &DockProxyCoordinator) -> WindowModeStateSnapshot {
        let active_apps = coordinator.active_app_ids();
        let watch_only = coordinator.is_watch_only();
        let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        WindowModeStateSnapshot {
            capabilities_received: cache.capabilities_received,
            capabilities: cache.capabilities,
            apps: cache.apps.clone(),
            icons: cache.icons_base64.clone(),
            active_apps,
            desired_apps: cache.desired_open_apps.clone(),
            audio_enabled: cache.audio_enabled,
            mute_host: cache.mute_host,
            audio_mode: cache.audio_mode,
            display_scheme: cache.display_scheme,
            badges: cache.badges.clone(),
            topology: cache.topology.clone(),
            watch_only,
        }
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

    /// 清空全部期望打开应用与会话期临时拓扑缓存（终态断开、锁屏或登出时调用）。
    pub(crate) fn clear_session_runtime(&self) {
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        cache.capabilities_received = false;
        cache.capabilities = WindowModeCapabilities::default();
        cache.apps.clear();
        cache.icons_base64.clear();
        cache.icons_png_bytes.clear();
        cache.badges.clear();
        cache.topology.clear();
        cache.desired_open_apps.clear();
        cache.replayed_for_sid = None;
    }

    /// 重置重连重放标记（保留 `desired_open_apps` 与音频/显示方案供新会话自动重放）。
    pub(crate) fn prepare_for_new_session_replay(&self) {
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        cache.capabilities_received = false;
        cache.replayed_for_sid = None;
        cache.topology.clear();
    }
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
