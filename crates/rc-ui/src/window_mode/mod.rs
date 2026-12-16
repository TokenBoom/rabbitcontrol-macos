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
pub(crate) mod cursor;
pub(crate) mod events;
pub(crate) mod security;
pub(crate) mod sink;

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use rc_dock_proxy_macos::{
    DockProxyActionSink, DockProxyConfig, DockProxyCoordinator, NoopActionSink,
};
use rc_ui::display_ctrl::{
    RemoteAppInfo, WindowAudioMode, WindowDisplaySchemeMode, WindowModeCapabilities,
    WindowTopologyItem,
};
use tauri::{AppHandle, Manager};

pub(crate) use events::{
    handle_virtual_display_error, handle_window_session_update, is_window_mode_update,
    on_session_attached_for_epoch, on_session_ended_terminal, on_session_replaced_for_new_connect,
};
pub(crate) use sink::UiDockProxyActionSink;

/// 将 `WindowDisplaySchemeMode` 映射为 `AppPrefs::window_display_scheme` 规范化字符串。
#[must_use]
pub(crate) fn display_scheme_to_pref_str(mode: WindowDisplaySchemeMode) -> &'static str {
    match mode {
        WindowDisplaySchemeMode::VirtualDisplay => "virtual_display",
        WindowDisplaySchemeMode::PhysicalScreen => "physical_screen",
    }
}

/// 从持久化偏好与内存意图解析出的会话初始窗口显示方案及其显式来源标记。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ResolvedDisplayScheme {
    /// 初始显示方案。
    pub(crate) scheme: WindowDisplaySchemeMode,
    /// `true` 表示用户曾为该设备显式指定方案，禁止策略 2 自动改写。
    pub(crate) explicit: bool,
}

/// 单调递增会话级 `display_scheme_rev`（绕回跳过 `0`），供前端屏蔽迟到 `"window-mode://state"` 乱序覆写。
#[inline]
pub(crate) fn bump_display_scheme_rev(cache: &mut WindowModeCache) {
    cache.display_scheme_rev = cache.display_scheme_rev.wrapping_add(1).max(1);
}

/// 策略 2（1× 非 HiDPI 自动启用 2× 虚拟屏，2× 默认物理屏，不支持虚拟屏的宿主强制物理屏）纯内存状态收敛。
///
/// 返回 `true` 表示 `cache.display_scheme`（或 `window_mode_vd_requested`）发生变化，调用方应广播最新快照。
pub(crate) fn reconcile_auto_display_scheme(cache: &mut WindowModeCache, watch_only: bool) -> bool {
    if cache.capabilities_received
        && cache.capabilities.supports_window_virtual_display == Some(false)
    {
        if cache.display_scheme != WindowDisplaySchemeMode::PhysicalScreen
            || cache.window_mode_vd_requested
            || cache.display_scheme_auto
        {
            cache.display_scheme = WindowDisplaySchemeMode::PhysicalScreen;
            cache.display_scheme_auto = false;
            cache.window_mode_vd_requested = false;
            bump_display_scheme_rev(cache);
            return true;
        }
        return false;
    }

    if watch_only
        || cache.display_scheme_explicit
        || cache.vd_auto_suppressed
        || !cache.desired_open_apps.is_empty()
        || !cache.topology.is_empty()
        || !cache.capabilities_received
        || !cache.capabilities.supports_window_mode
    {
        return false;
    }

    let (desired, next_auto) = if cache.capabilities.supports_window_virtual_display == Some(true)
        && cache.host_display_hidpi == Some(false)
    {
        (WindowDisplaySchemeMode::VirtualDisplay, true)
    } else if cache.host_display_hidpi == Some(true) {
        (WindowDisplaySchemeMode::PhysicalScreen, false)
    } else {
        return false;
    };

    if cache.display_scheme != desired || cache.display_scheme_auto != next_auto {
        cache.display_scheme = desired;
        cache.display_scheme_auto = next_auto;
        bump_display_scheme_rev(cache);
        true
    } else {
        false
    }
}

/// 62 位意图代次掩码（低 2 位分别打包 `explicit` 与 `mode`，且显式写回绕跳过 `0` 以区分启动初态）。
const DISPLAY_SCHEME_INTENT_SEQ_MASK: u64 = u64::MAX >> 2;

fn encode_display_scheme_bits(mode: WindowDisplaySchemeMode, explicit: bool) -> u64 {
    let mode_bit = u64::from(matches!(mode, WindowDisplaySchemeMode::VirtualDisplay));
    let explicit_bit = u64::from(explicit) << 1;
    explicit_bit | mode_bit
}

fn next_display_scheme_intent_seq(cur_seq: u64) -> u64 {
    let next = (cur_seq.wrapping_add(1)) & DISPLAY_SCHEME_INTENT_SEQ_MASK;
    if next == 0 {
        1
    } else {
        next
    }
}

fn decode_display_scheme_intent_full(packed: u64) -> (u64, WindowDisplaySchemeMode, bool) {
    let seq = (packed >> 2) & DISPLAY_SCHEME_INTENT_SEQ_MASK;
    let explicit = (packed & 0b10) != 0;
    let mode = if (packed & 0b01) != 0 {
        WindowDisplaySchemeMode::VirtualDisplay
    } else {
        WindowDisplaySchemeMode::PhysicalScreen
    };
    (seq, mode, explicit)
}

fn decode_display_scheme_intent(packed: u64) -> (u64, WindowDisplaySchemeMode) {
    let (seq, mode, _) = decode_display_scheme_intent_full(packed);
    (seq, mode)
}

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
    /// 当前会话的 `VirtualDisplay` 是否由策略 2（1× 非 HiDPI 自动清晰）自动启用（用户未显式保存偏好）。
    pub display_scheme_auto: bool,
    /// 单调递增的会话级显示方案版本号，供前端屏蔽并发/迟到 `"window-mode://state"` 乱序覆写。
    pub display_scheme_rev: u64,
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
    /// 被控端当前主显示器是否处于 HiDPI 模式（`Some(false)` 表示 1× 非 HiDPI，用于应用选择器未开窗前即展示 2× 虚拟屏引导）。
    pub host_display_hidpi: Option<bool>,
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
    /// 当前会话的 `VirtualDisplay` 是否由策略 2（1× 非 HiDPI 自动清晰）显式触发（避免旧全局虚拟屏误报自动态）。
    pub(crate) display_scheme_auto: bool,
    /// 单调递增的会话级显示方案版本号（受 Level 4 `caches` 锁保护，每次变更递增）。
    pub(crate) display_scheme_rev: u64,
    /// 当前会话的显示方案是否来自用户显式配置（设备级持久化偏好或本会话手动切换）；
    /// 为 `false` 时允许策略 2 在 1× 非 HiDPI 且宿主支持虚拟屏时自动启用 `VirtualDisplay`。
    pub(crate) display_scheme_explicit: bool,
    /// 本会话内是否因 `VirtualDisplayError` 或主动救回主屏而抑制策略 2 再次自动切入虚拟屏（防乒乓循环）。
    pub(crate) vd_auto_suppressed: bool,
    /// 本次活动会话内是否曾由单应用窗口模式显式向宿主机发起过 `VirtualDisplay` 请求
    ///（用于区分窗口模式隔离虚拟屏失败与全屏桌面自建虚拟屏失败，防止全屏错误误回滚窗口偏好）。
    pub(crate) window_mode_vd_requested: bool,
    pub(crate) replayed_for_handle_gen: Option<(u64, u64)>,
    /// 本活跃 `(sid, handle_gen)` 是否已因能力上线自动下发过一次 `WindowListAppsReq`（防二次 `Capabilities` 刷新引发冗余/乒乓拉取）。
    pub(crate) auto_list_apps_requested_for_gen: Option<(u64, u64)>,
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
    pub(crate) host_display_hidpi: Option<bool>,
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
            display_scheme_auto: false,
            display_scheme_rev: 0,
            display_scheme_explicit: false,
            vd_auto_suppressed: false,
            window_mode_vd_requested: false,
            replayed_for_handle_gen: None,
            auto_list_apps_requested_for_gen: None,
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
            host_display_hidpi: None,
        }
    }
}

/// 前端单应用选择器关闭标记值（存入 `picker_slot`）。
const PICKER_SLOT_CLOSED: u64 = 0;
/// 前端单应用选择器已打开但尚未拿到无头建连返回 `sid` 时的占位标记值。
const PICKER_SLOT_OPEN_UNBOUND: u64 = u64::MAX;
/// 每会话 `WindowModeCache` 映射表的软上限，避免异常路径残留导致无限增长。
const MAX_CACHED_WINDOW_MODE_SESSIONS: usize = 32;

/// 按会话槽位 `sid` 隔离存储的单应用窗口模式缓存集合。
#[derive(Debug, Clone)]
pub(crate) struct WindowModeCaches {
    pub(crate) default_display_scheme: WindowDisplaySchemeMode,
    pub(crate) by_sid: HashMap<u64, WindowModeCache>,
    /// 按规范化 `device_key` 暂存最新一次待落盘/已提交的显示方案意图 `(seq, mode)`（上限对齐 `MAX_DEVICE_WINDOW_DISPLAY_SCHEMES`）。
    pub(crate) device_scheme_intents: HashMap<String, (u64, WindowDisplaySchemeMode)>,
}

impl WindowModeCaches {
    pub(crate) fn new(default_display_scheme: WindowDisplaySchemeMode) -> Self {
        Self {
            default_display_scheme,
            by_sid: HashMap::new(),
            device_scheme_intents: HashMap::new(),
        }
    }

    pub(crate) fn record_device_scheme_intent(
        &mut self,
        normalized_device_key: &str,
        seq: u64,
        mode: WindowDisplaySchemeMode,
    ) {
        if !self
            .device_scheme_intents
            .contains_key(normalized_device_key)
            && self.device_scheme_intents.len()
                >= rc_ui::app_prefs::MAX_DEVICE_WINDOW_DISPLAY_SCHEMES
        {
            if let Some(oldest_key) = self
                .device_scheme_intents
                .iter()
                .min_by_key(|(_, (s, _))| *s)
                .map(|(k, _)| k.clone())
            {
                self.device_scheme_intents.remove(&oldest_key);
            }
        }
        self.device_scheme_intents
            .insert(normalized_device_key.to_string(), (seq, mode));
    }

    pub(crate) fn get(&self, sid: u64) -> Option<&WindowModeCache> {
        (sid != 0).then(|| self.by_sid.get(&sid)).flatten()
    }

    pub(crate) fn get_mut(&mut self, sid: u64) -> Option<&mut WindowModeCache> {
        (sid != 0).then(|| self.by_sid.get_mut(&sid)).flatten()
    }

    pub(crate) fn entry_mut(&mut self, sid: u64) -> &mut WindowModeCache {
        if !self.by_sid.contains_key(&sid) && self.by_sid.len() >= MAX_CACHED_WINDOW_MODE_SESSIONS {
            if let Some(evict_sid) = self
                .by_sid
                .iter()
                .filter(|(&k, c)| {
                    k != sid
                        && c.desired_open_apps.is_empty()
                        && c.topology.is_empty()
                        && c.detached_window_ids.is_empty()
                })
                .map(|(&k, _)| k)
                .min()
            {
                self.by_sid.remove(&evict_sid);
            }
        }
        let default_scheme = self.default_display_scheme;
        self.by_sid.entry(sid).or_insert_with(|| WindowModeCache {
            session_id: (sid != 0).then_some(sid),
            display_scheme: default_scheme,
            ..WindowModeCache::default()
        })
    }
}

/// 挂载在 [`crate::state::AppState`] 中的单应用窗口模式运行时状态容器（支持 1-to-N 多设备并发单应用窗口）。
pub struct WindowModeRuntime {
    pub(crate) app_handle: Arc<OnceLock<AppHandle>>,
    pub(crate) caches: Mutex<WindowModeCaches>,
    /// 单一原子槽编码前端单应用选择器开合与当前查看的 `sid`：
    /// `0` 表示关闭；`u64::MAX` 表示已打开但目标会话尚未完成无头建连；`1..u64::MAX` 表示已绑定具体 `sid`。
    pub(crate) picker_slot: AtomicU64,
    /// 单一原子槽打包 `(seq << 1) | bit`（bit: `0 = PhysicalScreen`, `1 = VirtualDisplay`），
    /// 供全局兜底偏好写盘防乱序使用。
    pub(crate) display_scheme_pref_intent: AtomicU64,
    /// 按设备显示方案持久化单调非零代次计数器（避免双击/并发 `spawn_blocking` 写盘乱序覆盖）。
    pub(crate) device_display_scheme_seq: AtomicU64,
}

impl WindowModeRuntime {
    /// 构造默认运行时状态及配对的 [`DockProxyCoordinator`]。
    ///
    /// - 当 `test_temp_dir` 为 `Some` 时使用独立临时目录、唯一 UDS 路径与 `spawn_processes = false`，
    ///   保证并发单元测试零端口/套接字碰撞且不真实拉起子进程；
    /// - 生产环境绑定默认 UDS 并携带内置品牌角标 PNG 供合成独立 Dock 图标。
    pub fn new_with_coordinator(
        initial_locked: bool,
        initial_display_scheme: WindowDisplaySchemeMode,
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
                caches: Mutex::new(WindowModeCaches::new(initial_display_scheme)),
                picker_slot: AtomicU64::new(PICKER_SLOT_CLOSED),
                display_scheme_pref_intent: AtomicU64::new(encode_display_scheme_bits(
                    initial_display_scheme,
                    initial_display_scheme == WindowDisplaySchemeMode::VirtualDisplay,
                )),
                device_display_scheme_seq: AtomicU64::new(0),
            },
            coordinator,
        )
    }

    /// 在 Tauri `.setup()` 阶段绑定 `AppHandle` 并注册按 `session_id` 路由的 `UNUserNotificationCenter` 点击跳转与拉起回调。
    pub fn bind_app_handle(&self, app: AppHandle, coordinator: Arc<DockProxyCoordinator>) {
        let app_for_notif = app.clone();
        let _ = self.app_handle.set(app);
        rc_dock_proxy_macos::configure_with_coordinator_for_sessions(
            coordinator,
            Some(Arc::new(move |sid, app_id, _window_id, _fallback_name| {
                events::handle_unopened_app_notification_click(&app_for_notif, sid, &app_id);
            })),
        );
    }

    fn build_snapshot_for_session(
        &self,
        coordinator: &DockProxyCoordinator,
        sid: u64,
        include_icons: bool,
    ) -> WindowModeStateSnapshot {
        let (active_apps, watch_only) = if sid != 0 {
            (
                coordinator.active_app_ids_for_session(sid),
                coordinator.is_watch_only_for_session(sid),
            )
        } else {
            (Vec::new(), false)
        };
        let caches = self.caches.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cache) = caches.get(sid) {
            WindowModeStateSnapshot {
                session_id: cache.session_id.or(Some(sid)),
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
                display_scheme_auto: cache.display_scheme_auto,
                display_scheme_rev: cache.display_scheme_rev,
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
                host_display_hidpi: cache.host_display_hidpi,
            }
        } else {
            let def = WindowModeCache {
                session_id: (sid != 0).then_some(sid),
                display_scheme: caches.default_display_scheme,
                ..WindowModeCache::default()
            };
            WindowModeStateSnapshot {
                session_id: def.session_id,
                device_key: None,
                capabilities_received: false,
                capabilities: def.capabilities,
                apps: Vec::new(),
                icons: HashMap::new(),
                active_apps,
                desired_apps: Vec::new(),
                audio_enabled: def.audio_enabled,
                mute_host: def.mute_host,
                audio_mode: def.audio_mode,
                display_scheme: def.display_scheme,
                display_scheme_auto: false,
                display_scheme_rev: 0,
                badges: HashMap::new(),
                topology: Vec::new(),
                watch_only,
                host_screen_locked: false,
                host_login_window: false,
                host_lock_username: None,
                supports_desktop_unlock: false,
                can_desktop_unlock: false,
                privacy_mode: def.privacy_mode,
                privacy_preset: def.privacy_preset,
                privacy_supported: def.privacy_supported,
                host_system_muted: false,
                host_restore_audio_on_exit: def.host_restore_audio_on_exit,
                lock_on_exit: def.lock_on_exit,
                transport_label: String::new(),
                peer_fingerprint: None,
                host_display_hidpi: None,
            }
        }
    }

    /// 构建供前端拉取（`window_mode_get_state`）的指定会话单应用窗口模式完整状态快照（含全量静态图标）。
    #[must_use]
    pub fn snapshot_for_session(
        &self,
        coordinator: &DockProxyCoordinator,
        sid: u64,
    ) -> WindowModeStateSnapshot {
        self.build_snapshot_for_session(coordinator, sid, true)
    }

    /// 构建供 `"window-mode://state"` 增量事件广播的指定会话轻量状态快照（省略全量 `icons` 映射，PERF-P1-3）。
    #[must_use]
    pub fn snapshot_incremental_for_session(
        &self,
        coordinator: &DockProxyCoordinator,
        sid: u64,
    ) -> WindowModeStateSnapshot {
        self.build_snapshot_for_session(coordinator, sid, false)
    }

    /// 查询指定 `sid` 会话单应用窗口模式缓存的音频推送开关（供桌面热升级尊重单应用静音偏好，AUDIO-P0-1）。
    #[must_use]
    pub(crate) fn is_audio_enabled_for_session(&self, sid: u64) -> bool {
        if sid == 0 {
            return true;
        }
        let caches = self.caches.lock().unwrap_or_else(|e| e.into_inner());
        caches.get(sid).is_none_or(|c| c.audio_enabled)
    }

    /// 原子记录最新一次用户显式持久化显示方案意图（`explicit = true`）并返回单调非零写入代次 `seq`。
    pub(crate) fn record_display_scheme_pref_intent(&self, mode: WindowDisplaySchemeMode) -> u64 {
        self.record_display_scheme_intent_with_explicit(mode, true)
    }

    /// 切换配置目录重绑时推进全局代次 `seq` 以失效旧目录在途写盘，但不把默认 `PhysicalScreen` 误标为用户显式偏好。
    pub(crate) fn record_display_scheme_rebind_intent(&self, mode: WindowDisplaySchemeMode) -> u64 {
        self.record_display_scheme_intent_with_explicit(
            mode,
            mode == WindowDisplaySchemeMode::VirtualDisplay,
        )
    }

    fn record_display_scheme_intent_with_explicit(
        &self,
        mode: WindowDisplaySchemeMode,
        explicit: bool,
    ) -> u64 {
        let bits = encode_display_scheme_bits(mode, explicit);
        let prev = self
            .display_scheme_pref_intent
            .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                let next_seq = next_display_scheme_intent_seq(cur >> 2);
                Some((next_seq << 2) | bits)
            })
            .unwrap_or_else(|e| e);
        next_display_scheme_intent_seq(prev >> 2)
    }

    /// 读取最新一次显示方案持久化意图 `(seq, mode)`。
    #[must_use]
    pub(crate) fn latest_display_scheme_pref_intent(&self) -> (u64, WindowDisplaySchemeMode) {
        decode_display_scheme_intent(self.display_scheme_pref_intent.load(Ordering::Acquire))
    }

    /// 分配下一个单调非零的按设备显示方案意图代次。
    pub(crate) fn next_device_display_scheme_seq(&self) -> u64 {
        loop {
            let cur = self.device_display_scheme_seq.load(Ordering::Acquire);
            let next = cur.wrapping_add(1).max(1);
            if self
                .device_display_scheme_seq
                .compare_exchange(cur, next, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return next;
            }
        }
    }

    /// 读取指定设备的最新在途/已提交显示方案意图 `(seq, mode)`（`device_key` 为 `None` 或非法时回退全局槽）。
    #[must_use]
    pub(crate) fn latest_display_scheme_pref_intent_for_device(
        &self,
        device_key: Option<&str>,
    ) -> Option<(u64, WindowDisplaySchemeMode)> {
        let Some(norm_key) =
            device_key.and_then(rc_ui::app_prefs::normalize_device_window_scheme_key)
        else {
            return Some(self.latest_display_scheme_pref_intent());
        };
        let caches = self.caches.lock().unwrap_or_else(|e| e.into_inner());
        caches.device_scheme_intents.get(&norm_key).copied()
    }

    /// 在切换配置存储目录并已在 `prefs_io_lock` 内刷新意图槽后，同步空闲默认显示方案并清空旧目录按设备意图缓存。
    pub(crate) fn sync_idle_display_scheme_cache(&self, mode: WindowDisplaySchemeMode) {
        let mut caches = self.caches.lock().unwrap_or_else(|e| e.into_inner());
        caches.default_display_scheme = mode;
        caches.device_scheme_intents.clear();
        for cache in caches.by_sid.values_mut() {
            if cache.session_id.is_none() {
                cache.display_scheme = mode;
            }
        }
    }

    /// 原子更新前端应用窗口选择器模态框的开合与绑定 `sid` 状态。
    ///
    /// 返回因关闭或切换目标而被释放的前任绑定 `sid`（若有），供调用方顺势执行空闲无头会话收口。
    pub(crate) fn set_picker_open(&self, open: bool, sid: Option<u64>) -> Option<u64> {
        let clean_sid = sid.filter(|&s| s > 0 && s != PICKER_SLOT_OPEN_UNBOUND);
        if open {
            let next = clean_sid.unwrap_or(PICKER_SLOT_OPEN_UNBOUND);
            let prev = self.picker_slot.swap(next, Ordering::AcqRel);
            (prev != PICKER_SLOT_CLOSED && prev != PICKER_SLOT_OPEN_UNBOUND && prev != next)
                .then_some(prev)
        } else if let Some(target) = clean_sid {
            let _ = self.picker_slot.compare_exchange(
                target,
                PICKER_SLOT_CLOSED,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
            // 仅当选择器确绑定至 `target` 时才关闭，绝不误关处于 `OPEN_UNBOUND` 或其他设备的选择器；
            // 始终返回 `Some(target)` 供调用方检查旧 `target` 是否已空闲。
            Some(target)
        } else {
            let prev = self.picker_slot.swap(PICKER_SLOT_CLOSED, Ordering::AcqRel);
            (prev != PICKER_SLOT_CLOSED && prev != PICKER_SLOT_OPEN_UNBOUND).then_some(prev)
        }
    }

    /// 当选择器当前处于尚未绑定 `sid` 的过渡态（`OPEN_UNBOUND`）时，原子将其绑定至刚就绪的 `sid`。
    pub(crate) fn bind_unbound_picker_to_session(&self, sid: u64) {
        if sid == 0 || sid == PICKER_SLOT_OPEN_UNBOUND {
            return;
        }
        let _ = self.picker_slot.compare_exchange(
            PICKER_SLOT_OPEN_UNBOUND,
            sid,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }

    /// 仅当选择器当前绑定至 `sid`（或 `sid == 0` 全量清空）时复位选择器开合态，绝不误关其他设备选择器。
    pub(crate) fn clear_picker_if_sid(&self, sid: u64) {
        if sid == 0 {
            self.picker_slot
                .store(PICKER_SLOT_CLOSED, Ordering::Release);
            return;
        }
        let _ = self.picker_slot.compare_exchange(
            sid,
            PICKER_SLOT_CLOSED,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }

    /// 查询前端应用窗口选择器模态框当前是否处于打开态（含无头建连尚未绑定 `sid` 的过渡态）。
    #[must_use]
    pub(crate) fn is_picker_open(&self) -> bool {
        self.picker_slot.load(Ordering::Acquire) != PICKER_SLOT_CLOSED
    }

    /// 读取前端应用窗口选择器当前绑定的会话 `sid`（关闭或尚未绑定 `sid` 时返回 `None`）。
    #[must_use]
    pub(crate) fn picker_session_id(&self) -> Option<u64> {
        let v = self.picker_slot.load(Ordering::Acquire);
        (v != PICKER_SLOT_CLOSED && v != PICKER_SLOT_OPEN_UNBOUND).then_some(v)
    }

    /// 查询前端应用窗口选择器当前是否正绑定并展示指定 `sid` 会话。
    #[must_use]
    pub(crate) fn is_picker_open_for_session(&self, sid: u64) -> bool {
        sid != 0 && self.picker_slot.load(Ordering::Acquire) == sid
    }

    /// 查询指定 `sid` 会话当前是否仍有用户期望保持打开的单应用列表。
    #[must_use]
    pub(crate) fn has_desired_apps_for_session(&self, sid: u64) -> bool {
        if sid == 0 {
            return false;
        }
        let caches = self.caches.lock().unwrap_or_else(|e| e.into_inner());
        caches
            .get(sid)
            .is_some_and(|c| !c.desired_open_apps.is_empty())
    }

    /// 为指定 `sid` 会话记录用户期望打开的 `app_id`（幂等去重，保序）。
    pub(crate) fn track_desired_app_for_session(&self, sid: u64, app_id: &str) {
        if sid == 0 || app_id.is_empty() {
            return;
        }
        let mut caches = self.caches.lock().unwrap_or_else(|e| e.into_inner());
        let cache = caches.entry_mut(sid);
        if !cache.desired_open_apps.iter().any(|id| id == app_id) {
            cache.desired_open_apps.push(app_id.to_string());
        }
    }

    /// 为指定 `sid` 会话移除不再需要保持打开的 `app_id`。
    pub(crate) fn untrack_desired_app_for_session(&self, sid: u64, app_id: &str) {
        if sid == 0 || app_id.is_empty() {
            return;
        }
        let mut caches = self.caches.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cache) = caches.get_mut(sid) {
            cache.desired_open_apps.retain(|id| id != app_id);
        }
    }

    /// 清除指定 `sid` 会话下指定应用的已本地分离窗口抑制记录（重新打开、关闭或退出该应用时调用）。
    pub(crate) fn clear_detached_windows_for_app(&self, sid: u64, app_id: &str) {
        if sid == 0 || app_id.is_empty() {
            return;
        }
        let mut caches = self.caches.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cache) = caches.get_mut(sid) {
            cache.detached_window_ids.retain(|_, aid| aid != app_id);
        }
    }

    /// 清空指定 `sid`（或 `sid == 0` 全部会话）的期望打开应用与会话期临时拓扑缓存（终态断开、锁屏或登出时调用）。
    pub(crate) fn clear_session_runtime(&self, sid: u64) {
        let mut caches = self.caches.lock().unwrap_or_else(|e| e.into_inner());
        if sid == 0 {
            caches.by_sid.clear();
        } else {
            caches.by_sid.remove(&sid);
        }
    }

    /// 重置重连重放标记（保留 `desired_open_apps` 与音频/显示方案供新会话自动重放）。
    /// 仅清空与旧会话强绑定的瞬态拓扑/能力/光标/安全缓存字段（调用方已持有 `caches` 锁）。
    pub(crate) fn reset_cache_for_new_session(cache: &mut WindowModeCache) {
        cache.capabilities_received = false;
        cache.window_mode_vd_requested = false;
        cache.vd_auto_suppressed = false;
        cache.replayed_for_handle_gen = None;
        cache.auto_list_apps_requested_for_gen = None;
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
        cache.host_display_hidpi = None;
    }

    /// 结合 `AppPrefs` 与内存中最新意图，解析指定设备最终应生效的窗口显示方案及是否显式配置。
    pub(crate) fn resolve_display_scheme_for_prefs(
        &self,
        prefs: &rc_ui::app_prefs::AppPrefs,
        device_key: &str,
    ) -> ResolvedDisplayScheme {
        if let Some(norm_key) = rc_ui::app_prefs::normalize_device_window_scheme_key(device_key) {
            {
                let caches = self.caches.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(&(seq, mode)) = caches.device_scheme_intents.get(&norm_key) {
                    if seq > 0 {
                        return ResolvedDisplayScheme {
                            scheme: mode,
                            explicit: true,
                        };
                    }
                }
            }
            if let Some(raw) = prefs.window_display_scheme_for_device(&norm_key) {
                return ResolvedDisplayScheme {
                    scheme: commands::parse_display_scheme(Some(raw)),
                    explicit: true,
                };
            }
            // 未按设备显式配置：以 PhysicalScreen 为连接前安全初态，待能力帧与 DisplayConfig 到达后由策略 2 自动决策。
            return ResolvedDisplayScheme {
                scheme: WindowDisplaySchemeMode::PhysicalScreen,
                explicit: false,
            };
        }
        let (seq, mode, explicit) = decode_display_scheme_intent_full(
            self.display_scheme_pref_intent.load(Ordering::Acquire),
        );
        if seq > 0 {
            return ResolvedDisplayScheme {
                scheme: mode,
                explicit,
            };
        }
        let fallback = commands::parse_display_scheme(Some(prefs.window_display_scheme.as_str()));
        ResolvedDisplayScheme {
            scheme: fallback,
            explicit: fallback == WindowDisplaySchemeMode::VirtualDisplay,
        }
    }

    #[cfg(test)]
    pub(crate) fn prepare_for_new_session_replay(&self, sid: u64) {
        let mut caches = self.caches.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cache) = caches.get_mut(sid) {
            Self::reset_cache_for_new_session(cache);
        }
    }
}

/// 同步在 `prefs_io_lock -> file_lock -> prefs` 锁序内持久化显示方案偏好（支持按 `device_key` 独立持久化，避免多设备串台）。
///
/// 若在取得 `prefs_io_lock` 时已有更新的 `seq` 进入对应意图槽，本旧任务立即跳过（返回 `false`），
/// 严禁把旧值反写覆盖新意图；仅当 `latest_seq == expected_seq` 时落盘并更新 `state.prefs`。
/// 当 `prefs_path` 为 `None` 时在取得 `prefs_io_lock` 后再解析 `default_prefs_path()`，防止跨配置目录重绑写错目录。
pub(crate) fn persist_window_display_scheme_blocking_for_device(
    state: &crate::state::AppState,
    prefs_path: Option<&Path>,
    device_key: Option<&str>,
    expected_seq: u64,
) -> bool {
    let norm_device_key = device_key.and_then(rc_ui::app_prefs::normalize_device_window_scheme_key);
    let _io = state
        .prefs_io_lock
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let Some((latest_seq, latest_mode)) = state
        .window_mode
        .latest_display_scheme_pref_intent_for_device(norm_device_key.as_deref())
    else {
        return false;
    };
    if latest_seq != expected_seq {
        return false;
    }
    let resolved_path;
    let prefs_path = match prefs_path {
        Some(path) => path,
        None => {
            resolved_path = rc_ui::app_prefs::default_prefs_path();
            resolved_path.as_path()
        }
    };
    let target_str = display_scheme_to_pref_str(latest_mode);
    let Ok(_fl) = rc_ui::file_lock::acquire_file_lock_or_err(prefs_path, Duration::from_secs(3))
    else {
        eprintln!("[rc-ui] 持久化窗口显示方案获取 prefs.json 文件锁超时，跳过本次写盘");
        return false;
    };
    let is_proxy_reload = state.is_service_proxy() && prefs_path.exists();
    let mut next = if is_proxy_reload {
        rc_ui::app_prefs::load_from_path(prefs_path)
    } else {
        state
            .prefs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    };
    let changed = if let Some(ref dk) = norm_device_key {
        next.set_window_display_scheme_for_device(dk, target_str)
    } else if next.window_display_scheme == target_str {
        false
    } else {
        next.window_display_scheme = target_str.to_string();
        true
    };
    if !changed {
        let mut prefs_guard = state.prefs.lock().unwrap_or_else(|e| e.into_inner());
        if is_proxy_reload {
            *prefs_guard = next;
        } else if let Some(ref dk) = norm_device_key {
            let _ = prefs_guard.set_window_display_scheme_for_device(dk, target_str);
        } else if prefs_guard.window_display_scheme != target_str {
            prefs_guard.window_display_scheme = target_str.to_string();
        }
        return true;
    }
    if let Err(err) = rc_ui::app_prefs::save_to_path(prefs_path, &next) {
        eprintln!("[rc-ui] 保存窗口显示方案偏好失败: {err}");
        return false;
    }
    *state.prefs.lock().unwrap_or_else(|e| e.into_inner()) = next;
    true
}

/// 按已在 `window_mode.caches` 锁内原子记录的意图代次 `seq` 在 `spawn_blocking` 中异步写盘（按设备隔离）。
pub(crate) fn persist_window_display_scheme_async_with_seq_for_device(
    app: &AppHandle,
    device_key: Option<String>,
    seq: u64,
) {
    let app_bg = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let st = app_bg.state::<crate::state::AppState>();
        let _ = persist_window_display_scheme_blocking_for_device(
            &st,
            None,
            device_key.as_deref(),
            seq,
        );
    });
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;

#[cfg(test)]
#[path = "extra_tests.rs"]
mod extra_tests;
