//! 应用状态管理（T21 API 契约 §6 / `08-ui-design.md` §6.0 & §8.1）。
//!
//! 持有并发多设备远控会话注册表（`sessions: RwLock<SessionRegistry>`）、每会话高频键鼠快路径表
//! （`input_targets: RwLock<HashMap<u64, ActiveInputTarget>>`）、进程级出站剪贴板单消费者仲裁器
//! （`ClipboardOutboundBroker`）以及 §6.0 mock 设备表单一数据源。
//!
//! 严格锁序 DAG（严禁反向嵌套或持表锁期间锁 `entry.state`）：
//! `Level 0 (io/mutation locks)` → `Level 1 (prefs/server/host)` → `Level 2 (sessions)`
//! → `Level 3 (entry.state)` → `Level 4 (shortcut_tap)` → `Level 5 (input_targets / window_mode.cache)`
//! → `Leaf (ActiveInputTarget::held → BoundedInputQueue)`。

#![deny(unsafe_code)]

mod held_input;
pub(crate) mod registry;
mod runtime;
mod session_sync;

pub use held_input::*;
pub use registry::*;
pub use runtime::*;
pub use session_sync::*;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use rc_ui::app_prefs::{self, AppPrefs};
use rc_ui::auth_client::{self, AuthMaintainerHandle, AuthSessionManager};
use rc_ui::cert_manager::{self, CertManager};
use rc_ui::input_bridge::UiInputEvent;
use rc_ui::lan_discovery::LanDiscoveryHandle;
use rc_ui::model::ConnectTarget;
use rc_ui::server_config::{self, ServerConfig};
use rc_ui::session_bridge::ClipboardOutboundBroker;

/// §6.0 侧栏设备条目（IPC 序列化字段与 `mock.js` 保持一致）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceEntry {
    /// 路由用设备标识（非展示文案）。
    pub id: &'static str,
    /// 展示名称（逐字取自 `08-ui-design.md` §6.0）。
    pub name: &'static str,
    /// 设备类型（`"windows"` / `"mac"`）。
    pub kind: &'static str,
    /// Lucide 图标名（`"app-window"` / `"laptop"`）。
    pub icon: &'static str,
    /// 在线状态。
    pub online: bool,
    /// 是否本机。
    pub is_local: bool,
}

/// 自动重连任务活跃令牌 RAII 守卫：退出时仅通过 `compare_exchange(token, 0)` 释放自身所有权，
/// 绝不误清已被后代重连任务接管的活跃令牌。
pub struct AutoReconnectActiveGuard {
    active: Arc<AtomicU64>,
    token: u64,
}

impl AutoReconnectActiveGuard {
    /// 构造自动重连任务活跃令牌守卫。
    pub fn new(active: Arc<AtomicU64>, token: u64) -> Self {
        Self { active, token }
    }
}

impl Drop for AutoReconnectActiveGuard {
    fn drop(&mut self) {
        let _ = self
            .active
            .compare_exchange(self.token, 0, Ordering::AcqRel, Ordering::Acquire);
    }
}

/// 出站剪贴板焦点归属（Level 5 叶锁保护，串行化 S1 桌面窗、单应用 Dock 代理窗与新会话激活三方竞争）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardFocusOwner {
    /// 当前无任何远控窗口持有本机出站剪贴板所有权。
    None,
    /// 指定 `sid` 的 S1 桌面窗口持有出站剪贴板所有权。
    SessionWindow(u64),
    /// 指定 `sid` 的单应用 Dock 代理窗口持有出站剪贴板所有权（含可选 `window_id` 防止同会话多代理窗失焦乱序误清）。
    DockProxy {
        /// 代理窗口所属会话槽位 ID。
        sid: u64,
        /// 代理窗口对应的远端窗口 ID（`BeforePasteShortcut` 触发时可能为 `None`）。
        window_id: Option<u32>,
    },
}

impl ClipboardFocusOwner {
    fn sid(self) -> u64 {
        match self {
            Self::None => 0,
            Self::SessionWindow(sid) | Self::DockProxy { sid, .. } => sid,
        }
    }
}

/// Tauri 全局托管应用状态。
pub struct AppState {
    /// 并发多设备远控会话注册表（`sid -> Arc<SessionEntry>`）。
    pub sessions: RwLock<SessionRegistry>,
    /// 按 `sid` 分桶的高频键鼠输入快路径表（与 `sessions`、`entry.state`、`prefs`、`server`、`auth` 锁解耦）。
    pub input_targets: RwLock<HashMap<u64, ActiveInputTarget>>,
    /// 当前获焦 S1 会话窗口的 `sid`（`0` 表示当前无获焦 S1 窗口，供全局系统快捷键拦截与剪贴板门控路由）。
    pub focused_session_id: AtomicU64,
    /// S1 窗口焦点变更单调代次（用于淘汰后台 `sync_shortcut_tap` 期间过期焦点快照，杜绝本机快捷键黑洞）。
    pub focus_epoch: AtomicU64,
    /// 最近一次获焦 S1 会话窗口的 `sid`（`0` 表示无历史记录，用于非严格只读兜底）。
    pub last_focused_session_id: AtomicU64,
    /// 出站剪贴板焦点归属（Level 5 叶锁，严禁在持锁期间获取 Level 0–4 锁）。
    pub clipboard_focus: Mutex<ClipboardFocusOwner>,
    /// 进程级出站剪贴板单消费者仲裁器（供所有并发 `SessionEntry` 的 `ClipboardOutboundGate` 共享）。
    pub clipboard_broker: Arc<ClipboardOutboundBroker>,
    /// `prefs.client_lock_enabled` 的无锁镜像，供输入快路径零锁校验应用内安全锁定状态。
    pub client_locked: AtomicBool,
    /// macOS 系统锁屏/休眠/会话切离的无锁镜像（独立于 `client_locked`，SEC-P0-3）。
    pub os_screen_locked: AtomicBool,
    /// macOS 系统锁屏/休眠事件监听器 RAII 句柄（退出时自动注销）。
    pub os_lock_observer: Mutex<Option<rc_dock_proxy_macos::OsLockObserver>>,
    /// `gate_state() == Authenticated` 的无锁镜像，供输入快路径避免每次鼠标移动争用 `server`/`auth` 锁。
    pub input_gate_ok: AtomicBool,
    /// 本机被控端运行时状态（一体化 All-in-One 模式）。
    pub host: Mutex<HostRuntime>,
    /// 局域网多播发现后台线程句柄。
    pub lan: Mutex<Option<LanDiscoveryHandle>>,
    /// 信令与中继服务器运行时状态（单一互斥锁协调配置/客户端/快照/代次/停机标记）。
    pub server: Mutex<ServerRuntime>,
    /// 串行化 `server.json` 磁盘写入的专用锁（锁序恒为 `server_io_lock -> server`，不持 `server` 锁做 I/O）。
    pub server_io_lock: Mutex<()>,
    /// 应用级偏好设置（远程协助持久化开关、画质/帧率/分辨率记忆、设备壁纸快照）。
    pub prefs: Mutex<AppPrefs>,
    /// 串行化 `prefs.json` 磁盘写入的专用锁（锁序恒为 `prefs_io_lock -> prefs`，严禁持 `prefs` 锁做磁盘 I/O 或 PBKDF2）。
    pub prefs_io_lock: Mutex<()>,
    /// 设备系统密码清除代次（每次单设备清除/清空全部/登出级联清理递增，淘汰并发在途旧保存回写）。
    pub cred_clear_epoch: AtomicU64,
    /// 串行化被控端状态变更命令（`set_host_enabled` / `set_host_password`）的最外层锁，防止并发连点导致代理 IPC 乱序。
    pub host_mutation_lock: Mutex<()>,
    /// 串行化常规偏好系统副作用（`save_general_prefs` 写盘 + `launchctl` / `caffeinate` + 回滚）的最外层锁，防止连点导致磁盘与系统态倒挂。
    pub general_prefs_apply_lock: Mutex<()>,
    /// 串行化外设与快捷键偏好命令（`set_session_peripherals`）的最外层锁，防止并发切换或回滚覆盖其他字段。
    pub peripherals_mutation_lock: Mutex<()>,
    /// 认证会话、Refresh Token 自动轮换与设备证书生命周期管理器。
    pub auth: Arc<AuthSessionManager>,
    /// 后台令牌轮换与证书续签维护线程句柄。
    pub auth_maintainer: Mutex<Option<AuthMaintainerHandle>>,
    /// 服务端是否开放自助注册（默认 `true`，由探测与拉取认证配置更新）。
    pub allow_registration: Mutex<bool>,
    /// 控制端 GUI 是否处于后台系统服务代理模式（连接 `agent.sock` 单点托管）。
    pub service_proxy_active: AtomicBool,
    /// 安装或卸载系统服务迁移存储目录期间的互斥锁（防止 poller 误将迁移中的目录清理当成被踢下线）。
    pub service_transition_lock: Mutex<()>,
    /// 用户是否主动触发「整体退出 / 彻底退出」（为 `true` 时关闭主窗口不再隐藏到菜单栏）。
    pub quitting: AtomicBool,
    /// 主窗口当前是否因点击关闭按钮而处于隐藏到托盘/菜单栏状态（区别于最小化到 Dock）。
    pub main_hidden_to_tray: AtomicBool,
    /// 前台 GUI 单实例唤醒用 `gui.sock` IPC 服务句柄（供 `rc-host-agent` 直接唤起已运行主窗口）。
    pub gui_ipc: Mutex<Option<rc_ui::service_ipc::IpcServer>>,
    /// macOS 系统快捷键主动拦截器（开启「发送系统快捷键到被控端」且任意可控 S1 窗口存在时生效，Level 5 叶锁）。
    #[cfg(target_os = "macos")]
    pub shortcut_tap: Mutex<Option<rc_input_macos::SystemShortcutTap>>,
    /// macOS 系统快捷键拦截器状态代次（用于淘汰并发 `stop` / `disable` 期间在途的 `SystemShortcutTap::spawn`）。
    #[cfg(target_os = "macos")]
    pub shortcut_tap_epoch: AtomicU64,
    /// 本机网络路由切换监测器句柄（随 `AppState` 生命周期驻留并在退出时干净回收）。
    pub network_monitor: Mutex<Option<rc_ui::network_monitor::NetworkMonitorHandle>>,
    /// 最近一次网络路由变更触发信令快重连 / 自动重连唤醒的单调时间戳（用于 3 秒抖动合并冷却）。
    pub network_reconnect_last_trigger: Mutex<Option<std::time::Instant>>,
    /// 按目标操作系统分桶缓存的最新 GitHub Release 元数据（隔离 macOS 与 Windows 版本号，防跨平台污染）。
    pub latest_releases:
        Mutex<HashMap<rc_ui::updater_macos::UpdateTargetPlatform, rc_ui::updater::ReleaseInfo>>,
    /// 当前是否已有本机自更新后台任务在执行（单任务防重入）。
    pub self_update_running: Arc<AtomicBool>,
    /// 本机自更新取消标志。
    pub self_update_cancel: Arc<AtomicBool>,
    /// W3 终端密码登录钥匙串异步串行工作器。
    pub keychain: rc_ui::keychain::KeychainWorker,
    /// 防系统休眠（caffeinate）进程句柄管理器。
    pub keep_awake: rc_ui::power::KeepAwakeManager,
    /// 单应用无缝窗口模式独立 Dock 代理总协调器。
    pub dock_proxies: Arc<rc_dock_proxy_macos::DockProxyCoordinator>,
    /// 单应用无缝窗口模式状态缓存与重连重放运行时。
    pub window_mode: crate::window_mode::WindowModeRuntime,
    /// 单调递增稳定会话槽位 ID 分配器（从 1 开始）。
    next_session_id: AtomicU64,
    /// 单调递增底层连接句柄代际号分配器（从 1 开始，跨自动重连与热切严格递增，P0-5）。
    next_handle_gen: AtomicU64,
    /// 各 S1 会话窗口最近一次上报的全屏布尔值缓存（严格叶子锁，用于消除 `Resized` 拖拽每帧冗余 emit）。
    session_window_fullscreen: Mutex<HashMap<u64, bool>>,
    /// §6.0 mock 设备表（侧栏 3 台）。
    devices: Vec<DeviceEntry>,
    /// 未收录 DOM `KeyboardEvent.code` 的静默丢弃计数（T21 §6）。
    dropped_unmapped_keys: AtomicU64,
    /// 测试隔离临时目录（Drop 时清理）。
    test_temp_dir: Option<PathBuf>,
}

impl Drop for AppState {
    fn drop(&mut self) {
        if let Some(mut mon) = self
            .network_monitor
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            mon.stop();
        }
        if let Some(mut srv) = self
            .gui_ipc
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            srv.stop();
        }
        #[cfg(target_os = "macos")]
        {
            let _ = self
                .shortcut_tap
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
        }
        if let Some(mut handle) = self
            .auth_maintainer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            handle.stop();
        }
        if let Some(obs) = self
            .os_lock_observer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            obs.stop();
        }
        self.dock_proxies.shutdown_all();
        self.keep_awake.stop();
        if let Some(ref dir) = self.test_temp_dir {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

impl AppState {
    /// 构造默认应用状态（空会话注册表 + 预生成临时验证码的被控端运行时 + 加载本地服务器配置 + 应用偏好 + 认证与证书管理器）。
    pub fn new() -> Self {
        let initial_server_cfg =
            server_config::load_from_path(&server_config::default_config_path());
        let initial_prefs = app_prefs::load_from_path(&app_prefs::default_prefs_path());
        rc_ui::proxy::set_global_proxy_config(initial_prefs.proxy.clone());
        Self::with_initial_configs_and_paths(
            initial_server_cfg,
            initial_prefs,
            auth_client::default_auth_path(),
            cert_manager::default_certs_dir(),
            None,
        )
    }

    /// 以显式传入的初始配置与偏好构造 `AppState`（供生产入口与确定性单测复用）。
    #[allow(dead_code)]
    pub fn with_initial_configs(initial_server_cfg: ServerConfig, initial_prefs: AppPrefs) -> Self {
        Self::with_initial_configs_and_paths(
            initial_server_cfg,
            initial_prefs,
            auth_client::default_auth_path(),
            cert_manager::default_certs_dir(),
            None,
        )
    }

    /// 以显式传入的初始配置、偏好、认证凭据路径及证书目录构造 `AppState`。
    pub fn with_initial_configs_and_paths(
        initial_server_cfg: ServerConfig,
        initial_prefs: AppPrefs,
        auth_path: PathBuf,
        certs_dir: PathBuf,
        test_temp_dir: Option<PathBuf>,
    ) -> Self {
        let mut host_rt = HostRuntime::new();
        host_rt.apply_loaded_custom_host_password(
            initial_prefs.custom_host_password.as_deref(),
            "初始化状态时",
        );
        let cert_mgr = Arc::new(CertManager::load_or_init(certs_dir).unwrap_or_else(|err| {
            eprintln!("[rc-ui] 初始化设备证书目录失败，将回退临时目录：{err}");
            let fallback =
                std::env::temp_dir().join(format!("rc-certs-fallback-{}", std::process::id()));
            CertManager::load_or_init(fallback).expect("init fallback CertManager")
        }));
        let auth = Arc::new(AuthSessionManager::new(
            initial_server_cfg.clone(),
            auth_path,
            cert_mgr,
        ));
        let initial_locked = initial_prefs.client_lock_enabled;
        let initial_display_scheme = crate::window_mode::commands::parse_display_scheme(Some(
            initial_prefs.window_display_scheme.as_str(),
        ));
        let (window_mode, dock_proxies) =
            crate::window_mode::WindowModeRuntime::new_with_coordinator(
                initial_locked,
                initial_display_scheme,
                test_temp_dir.as_deref(),
            );
        let initial_gate_ok = initial_server_cfg.is_configured()
            && auth
                .current_session()
                .is_some_and(|sess| !sess.must_change_password);
        Self {
            sessions: RwLock::new(SessionRegistry::new()),
            input_targets: RwLock::new(HashMap::new()),
            focused_session_id: AtomicU64::new(0),
            focus_epoch: AtomicU64::new(0),
            last_focused_session_id: AtomicU64::new(0),
            clipboard_focus: Mutex::new(ClipboardFocusOwner::None),
            clipboard_broker: Arc::new(ClipboardOutboundBroker::new()),
            client_locked: AtomicBool::new(initial_locked),
            os_screen_locked: AtomicBool::new(false),
            os_lock_observer: Mutex::new(None),
            input_gate_ok: AtomicBool::new(initial_gate_ok),
            host: Mutex::new(host_rt),
            lan: Mutex::new(None),
            server: Mutex::new(ServerRuntime::new(initial_server_cfg)),
            server_io_lock: Mutex::new(()),
            prefs: Mutex::new(initial_prefs),
            prefs_io_lock: Mutex::new(()),
            cred_clear_epoch: AtomicU64::new(0),
            host_mutation_lock: Mutex::new(()),
            general_prefs_apply_lock: Mutex::new(()),
            peripherals_mutation_lock: Mutex::new(()),
            auth,
            auth_maintainer: Mutex::new(None),
            allow_registration: Mutex::new(true),
            service_proxy_active: AtomicBool::new(false),
            service_transition_lock: Mutex::new(()),
            quitting: AtomicBool::new(false),
            main_hidden_to_tray: AtomicBool::new(false),
            gui_ipc: Mutex::new(None),
            #[cfg(target_os = "macos")]
            shortcut_tap: Mutex::new(None),
            #[cfg(target_os = "macos")]
            shortcut_tap_epoch: AtomicU64::new(0),
            network_monitor: Mutex::new(None),
            network_reconnect_last_trigger: Mutex::new(None),
            latest_releases: Mutex::new(HashMap::new()),
            self_update_running: Arc::new(AtomicBool::new(false)),
            self_update_cancel: Arc::new(AtomicBool::new(false)),
            keychain: rc_ui::keychain::KeychainWorker::new(),
            keep_awake: rc_ui::power::KeepAwakeManager::new(),
            dock_proxies,
            window_mode,
            next_session_id: AtomicU64::new(1),
            next_handle_gen: AtomicU64::new(1),
            session_window_fullscreen: Mutex::new(HashMap::new()),
            devices: default_mock_devices(),
            dropped_unmapped_keys: AtomicU64::new(0),
            test_temp_dir,
        }
    }

    /// 供单元测试使用的隔离构造器（不读取 `$HOME/.config/rabbitcontrol/` 中的用户配置）。
    #[cfg(test)]
    pub fn new_for_test() -> Self {
        tests::build_app_state_for_test()
    }

    /// 分配下一个唯一的稳定会话槽位 ID。
    pub fn next_session_id(&self) -> u64 {
        self.next_session_id.fetch_add(1, Ordering::Relaxed)
    }

    /// 分配下一个全局单调递增的底层连接句柄代际号（P0-5）。
    pub fn next_handle_gen(&self) -> u64 {
        self.next_handle_gen.fetch_add(1, Ordering::Relaxed)
    }

    /// 检查并更新 `session-{sid}` 窗口的全屏状态去重缓存；仅当状态首次记录或真正翻转时返回 `true`。
    pub fn check_and_update_session_fullscreen(&self, sid: u64, is_fs: bool) -> bool {
        let mut map = self
            .session_window_fullscreen
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let prev = map.insert(sid, is_fs);
        prev != Some(is_fs)
    }

    /// 在 `session-{sid}` 窗口销毁时清理其全屏去重缓存，防长期会话 ID 递增泄漏与重建误抑制。
    pub fn clear_session_window_fullscreen(&self, sid: u64) {
        let mut map = self
            .session_window_fullscreen
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        map.remove(&sid);
    }

    /// 按 `sid` 获取会话槽位强引用（短持 `sessions.read()` 后立即释放）。
    pub fn get_session_entry(&self, sid: u64) -> Option<Arc<SessionEntry>> {
        self.sessions
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(sid)
    }

    /// 克隆全部已注册会话槽位（按 `sid` 升序排列，供锁外安全遍历）。
    pub fn all_session_entries(&self) -> Vec<Arc<SessionEntry>> {
        self.sessions
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .all_entries()
    }

    /// 若注册表恰有唯一一条会话槽位则返回之。
    pub fn single_session_entry(&self) -> Option<Arc<SessionEntry>> {
        self.sessions
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .single_entry()
    }

    /// 按三键等价匹配查找已注册的同设备槽位（仅访问注册表内只读索引，不锁 `entry.state`）。
    pub fn find_session_entry_by_identity(
        &self,
        raw_target: &str,
        parsed: &ConnectTarget,
        device_key: &str,
        relay_target_id: Option<&str>,
    ) -> Option<Arc<SessionEntry>> {
        self.sessions
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .find_by_identity(raw_target, parsed, device_key, relay_target_id)
    }

    /// 导出全部活跃/协商中/重连中会话的只读快照列表（按 `sid` 升序）。
    pub fn active_sessions_list(&self) -> Vec<ActiveSessionInfo> {
        self.all_session_entries()
            .into_iter()
            .map(|entry| entry.session_info())
            .filter(|info| info.active)
            .collect()
    }

    /// 获取指定 `sid` 会话的只读状态快照。
    pub fn session_info_for_sid(&self, sid: u64) -> ActiveSessionInfo {
        self.get_session_entry(sid)
            .map(|entry| entry.session_info())
            .unwrap_or_else(|| ActiveSessionInfo::inactive_for_sid(sid))
    }

    /// 兼容旧版只读查询：优先返回当前获焦/最近获焦会话，否则返回首个活跃会话或非活跃快照。
    pub fn active_session_info(&self) -> ActiveSessionInfo {
        let focused = self.focused_session_id();
        if focused != 0 {
            let info = self.session_info_for_sid(focused);
            if info.active {
                return info;
            }
        }
        let last_focused = self.last_focused_session_id.load(Ordering::Acquire);
        if last_focused != 0 && last_focused != focused {
            let info = self.session_info_for_sid(last_focused);
            if info.active {
                return info;
            }
        }
        self.active_sessions_list()
            .into_iter()
            .next()
            .unwrap_or_else(ActiveSessionInfo::inactive)
    }

    /// 判断是否处于后台系统服务代理模式。
    pub fn is_service_proxy(&self) -> bool {
        self.service_proxy_active.load(Ordering::Acquire)
    }

    /// 切换后台系统服务代理模式标志。
    pub fn set_service_proxy(&self, active: bool) {
        self.service_proxy_active.store(active, Ordering::Release);
    }

    /// 判断客户端当前是否处于有效「安全锁定」状态（应用安全锁定 OR macOS 系统锁屏/休眠，无锁原子读取）。
    pub fn is_client_locked(&self) -> bool {
        self.client_locked.load(Ordering::Acquire) || self.os_screen_locked.load(Ordering::Acquire)
    }

    /// 更新应用安全锁定镜像位，同步代理写门禁与出站剪贴板焦点归属（防锁定期外泄、解锁后自动恢复）。
    pub fn set_app_client_locked(&self, locked: bool) {
        self.client_locked.store(locked, Ordering::Release);
        if locked {
            self.clear_clipboard_focus();
            self.dock_proxies.set_client_locked(true);
        } else {
            self.dock_proxies
                .set_write_gate_locked(self.is_client_locked());
            if !self.is_client_locked() {
                let target_sid = self.resolve_focused_controllable_sid_fast();
                if target_sid != 0 {
                    let _ = self.restore_session_window_clipboard_focus_if_unowned(target_sid);
                }
            }
        }
    }

    /// 更新 macOS 系统锁屏/休眠状态，非破坏性冻结/恢复代理写门禁并收口系统快捷键与按压态（零主线程阻塞，P0-1 / SEC-P0-3）。
    pub fn set_os_screen_locked(&self, locked: bool) {
        if locked {
            // 先释放并暂停系统快捷键拦截器与已按住键鼠，避免释放事件被锁门禁拦截；
            // 再先置 os_screen_locked 后清剪贴板归属，消除锁屏与并发获焦的 TOCTOU 窗口。
            #[cfg(target_os = "macos")]
            if let Some(tap) = self
                .shortcut_tap
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
            {
                tap.set_focused_session(0);
            }
            self.release_active_inputs();
            self.os_screen_locked.store(true, Ordering::Release);
            self.clear_clipboard_focus();
        } else {
            self.os_screen_locked.store(false, Ordering::Release);
        }
        self.dock_proxies
            .set_write_gate_locked(self.is_client_locked());
        if !locked && !self.is_client_locked() {
            let target_sid = self.resolve_focused_controllable_sid_fast();
            if target_sid != 0 {
                let _ = self.restore_session_window_clipboard_focus_if_unowned(target_sid);
            }
            #[cfg(target_os = "macos")]
            {
                let slot = self.shortcut_tap.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(tap) = slot.as_ref() {
                    let tap_target_sid = self.resolve_focused_controllable_sid_fast();
                    tap.set_focused_session(tap_target_sid);
                }
            }
        }
    }

    /// 判断是否已触发完全退出（关闭窗口不应再隐藏到菜单栏）。
    pub fn is_quitting(&self) -> bool {
        self.quitting.load(Ordering::Acquire)
    }

    /// 标记应用进入完全退出流程。
    pub fn mark_quitting(&self) {
        self.quitting.store(true, Ordering::Release);
    }

    /// 判断主窗口当前是否处于点击红叉后隐藏到托盘/菜单栏的状态。
    pub fn is_main_hidden_to_tray(&self) -> bool {
        self.main_hidden_to_tray.load(Ordering::Acquire)
    }

    /// 更新主窗口「隐藏到托盘/菜单栏」状态标记。
    pub fn set_main_hidden_to_tray(&self, hidden: bool) {
        self.main_hidden_to_tray.store(hidden, Ordering::Release);
    }

    /// 判断当前是否存在任意活跃出站远控会话（已建立、协商中、自动重连中或单应用代理运行中）。
    pub fn has_outbound_session_activity(&self) -> bool {
        let any_entry = self
            .all_session_entries()
            .iter()
            .any(|e| e.has_outbound_activity());
        any_entry || self.dock_proxies.has_active_proxies()
    }

    /// 读取当前获焦的 S1 会话 ID（`0` 表示当前无获焦 S1 窗口）。
    pub fn focused_session_id(&self) -> u64 {
        self.focused_session_id.load(Ordering::Acquire)
    }

    /// 获取出站剪贴板焦点叶锁（屏蔽中毒，不持有 Level 0–4 锁）。
    fn lock_clipboard_focus(&self) -> std::sync::MutexGuard<'_, ClipboardFocusOwner> {
        self.clipboard_focus
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// 标记指定 `sid` 的 S1 会话窗口成为当前获焦会话，递增 `focus_epoch`，并在叶锁内串行同步全部出站剪贴板门控。
    pub fn set_focused_session(&self, sid: u64) {
        let entries = self.all_session_entries();
        let mut owner = self.lock_clipboard_focus();
        self.focused_session_id.store(sid, Ordering::Release);
        self.focus_epoch.fetch_add(1, Ordering::AcqRel);
        if sid != 0 {
            self.last_focused_session_id.store(sid, Ordering::Release);
        }
        *owner = if sid == 0 || self.is_client_locked() {
            ClipboardFocusOwner::None
        } else {
            ClipboardFocusOwner::SessionWindow(sid)
        };
        Self::apply_clipboard_focus_gates(&entries, *owner);
    }

    /// 若当前获焦 S1 会话仍是 `sid` 则原子归零并递增 `focus_epoch` 返回 `true`，同时仅当剪贴板归属仍为 `SessionWindow(sid)` 时释放门控（绝不误伤已抢先获焦的新 S1 窗或 Dock 代理窗）。
    pub fn clear_focused_session_if_sid(&self, sid: u64) -> bool {
        let entries = self.all_session_entries();
        let mut owner = self.lock_clipboard_focus();
        let cleared = self
            .focused_session_id
            .compare_exchange(sid, 0, Ordering::AcqRel, Ordering::Acquire)
            .is_ok();
        if cleared {
            self.focus_epoch.fetch_add(1, Ordering::AcqRel);
        }
        if *owner == ClipboardFocusOwner::SessionWindow(sid) {
            *owner = ClipboardFocusOwner::None;
        }
        Self::apply_clipboard_focus_gates(&entries, *owner);
        cleared
    }

    /// 无粗锁快速判定指定 `sid` 的输入快路径目标是否存活且非只读（仅短持 Level 5 `input_targets.read()`）。
    pub fn is_input_target_controllable(&self, sid: u64) -> bool {
        if sid == 0 || self.is_client_locked() {
            return false;
        }
        let guard = self.input_targets.read().unwrap_or_else(|e| e.into_inner());
        guard
            .get(&sid)
            .is_some_and(ActiveInputTarget::is_controllable)
    }

    /// 无粗锁读取当前获焦且可控的 S1 会话 ID（作为 `SystemShortcutTap` 唯一焦点真源，仅短持 Level 5 `input_targets.read()`）。
    pub fn resolve_focused_controllable_sid_fast(&self) -> u64 {
        let sid = self.focused_session_id();
        if self.is_input_target_controllable(sid) {
            sid
        } else {
            0
        }
    }

    /// 标记指定 `sid` 的单应用 Dock 代理窗口持有出站剪贴板焦点（供 `FocusWindow` 与 `BeforePasteShortcut` 调用）。
    pub fn set_proxy_clipboard_focus(&self, sid: u64, window_id: Option<u32>) {
        if sid == 0 || self.is_client_locked() || self.dock_proxies.is_watch_only_for_session(sid) {
            return;
        }
        let entries = self.all_session_entries();
        let targets = self.input_targets.read().unwrap_or_else(|e| e.into_inner());
        let mut owner = self.lock_clipboard_focus();
        if self.is_client_locked() || targets.get(&sid).is_some_and(|t| !t.is_controllable()) {
            return;
        }
        *owner = match (*owner, window_id) {
            (
                ClipboardFocusOwner::DockProxy {
                    sid: cur_sid,
                    window_id: Some(cur_wid),
                },
                None,
            ) if cur_sid == sid => ClipboardFocusOwner::DockProxy {
                sid,
                window_id: Some(cur_wid),
            },
            (_, wid) => ClipboardFocusOwner::DockProxy {
                sid,
                window_id: wid,
            },
        };
        Self::apply_clipboard_focus_gates(&entries, *owner);
    }

    /// 仅当当前剪贴板焦点属于 `DockProxy { sid, window_id }`（或 `window_id` 为 `None` 的通配归属）时释放门控，杜绝同会话多代理窗失焦乱序误清。
    pub fn clear_proxy_clipboard_focus_if_match(&self, sid: u64, window_id: Option<u32>) {
        let entries = self.all_session_entries();
        let mut owner = self.lock_clipboard_focus();
        let matches = match (*owner, window_id) {
            (
                ClipboardFocusOwner::DockProxy {
                    sid: cur_sid,
                    window_id: cur_wid,
                },
                Some(target_wid),
            ) => cur_sid == sid && (cur_wid.is_none() || cur_wid == Some(target_wid)),
            (ClipboardFocusOwner::DockProxy { sid: cur_sid, .. }, None) => cur_sid == sid,
            _ => false,
        };
        if matches {
            *owner = ClipboardFocusOwner::None;
        }
        Self::apply_clipboard_focus_gates(&entries, *owner);
    }

    /// 无条件释放指定 `sid` 持有的任意单应用 Dock 代理剪贴板焦点（供代理全部关闭、会话断开或切换只读时调用）。
    pub fn clear_proxy_clipboard_focus_if_sid(&self, sid: u64) {
        self.clear_proxy_clipboard_focus_if_match(sid, None);
    }

    /// 清空当前所有出站剪贴板焦点归属并关闭全部会话出站门控（供系统锁屏/安全锁定调用）。
    pub fn clear_clipboard_focus(&self) {
        let entries = self.all_session_entries();
        let mut owner = self.lock_clipboard_focus();
        *owner = ClipboardFocusOwner::None;
        Self::apply_clipboard_focus_gates(&entries, *owner);
    }

    /// 仅当当前出站剪贴板无归属（`ClipboardFocusOwner::None`）、未锁定且 `sid` 为当前获焦可控 S1 会话时，
    /// 原子恢复其出站剪贴板门控（绝不覆盖已获焦的其他 S1 窗或单应用 Dock 代理窗）。
    pub fn restore_session_window_clipboard_focus_if_unowned(&self, sid: u64) -> bool {
        if sid == 0 || self.is_client_locked() {
            return false;
        }
        let entries = self.all_session_entries();
        let targets = self.input_targets.read().unwrap_or_else(|e| e.into_inner());
        let mut owner = self.lock_clipboard_focus();
        if self.is_client_locked()
            || *owner != ClipboardFocusOwner::None
            || self.focused_session_id.load(Ordering::Acquire) != sid
            || !targets
                .get(&sid)
                .is_some_and(ActiveInputTarget::is_controllable)
        {
            return false;
        }
        *owner = ClipboardFocusOwner::SessionWindow(sid);
        Self::apply_clipboard_focus_gates(&entries, *owner);
        true
    }

    /// 经 `focus_epoch` 守卫的 S1 聚焦兜底回填：当 `WindowEvent::Focused(true)` 在建窗/复用时序中被跳过时，
    /// 在叶锁内原子回填 `focused_session_id` 与 `ClipboardFocusOwner::SessionWindow(sid)`，避免出站剪贴板门控永久关闭。
    pub fn claim_fallback_focused_session(&self, sid: u64, focus_epoch_before: u64) -> bool {
        if sid == 0 || self.is_client_locked() {
            return false;
        }
        let entries = self.all_session_entries();
        let targets = self.input_targets.read().unwrap_or_else(|e| e.into_inner());
        let mut owner = self.lock_clipboard_focus();
        if self.is_client_locked()
            || self.focus_epoch.load(Ordering::Acquire) != focus_epoch_before
            || !targets
                .get(&sid)
                .is_some_and(ActiveInputTarget::is_controllable)
        {
            return false;
        }
        let claimed = match self.focused_session_id.compare_exchange(
            0,
            sid,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => {
                self.focus_epoch.fetch_add(1, Ordering::AcqRel);
                self.last_focused_session_id.store(sid, Ordering::Release);
                true
            }
            Err(cur) if cur == sid => true,
            Err(_) => false,
        };
        if !claimed {
            return false;
        }
        // 已确认本进程 S1 窗口为系统 key window（独立 Dock 代理子进程不可能同时获焦），
        // 必须覆盖尚未落地的迟到 DockProxy 归属，防止随后到达的 UDS BlurWindow 永久关闭 S1 剪贴板门控。
        *owner = ClipboardFocusOwner::SessionWindow(sid);
        Self::apply_clipboard_focus_gates(&entries, *owner);
        true
    }

    /// 在叶锁内按当前剪贴板焦点归属同步新激活 `entry` 的出站剪贴板门控（杜绝激活与切焦竞争）。
    pub fn sync_new_entry_clipboard_gate(&self, entry: &SessionEntry) {
        let owner = self.lock_clipboard_focus();
        entry
            .clipboard_outbound_gate
            .set_allowed(owner.sid() != 0 && owner.sid() == entry.sid);
    }

    /// 仅根据已采集的会话列表与 `ClipboardFocusOwner` 无锁更新各会话出站剪贴板门控。
    fn apply_clipboard_focus_gates(entries: &[Arc<SessionEntry>], owner: ClipboardFocusOwner) {
        let active_sid = owner.sid();
        for entry in entries {
            entry
                .clipboard_outbound_gate
                .set_allowed(active_sid != 0 && entry.sid == active_sid);
        }
    }

    /// 切换用户态/系统托管模式后，同步将认证存储、证书目录、服务器配置与偏好切换至当前激活目录。
    pub fn rebind_storage_to_active_paths(&self) {
        let cfg_dir_cfg = server_config::load_from_path(&server_config::default_config_path());
        let new_certs_dir = cert_manager::default_certs_dir();
        let cert_mgr = Arc::new(
            CertManager::load_or_init(new_certs_dir).unwrap_or_else(|err| {
                eprintln!("[rc-ui] 重绑设备证书目录失败，回退临时目录：{err}");
                let fallback =
                    std::env::temp_dir().join(format!("rc-certs-fallback-{}", std::process::id()));
                CertManager::load_or_init(fallback).expect("init fallback CertManager")
            }),
        );
        self.auth.update_server_config(cfg_dir_cfg.clone());
        let _ = self
            .auth
            .rebind_storage(auth_client::default_auth_path(), cert_mgr);

        {
            let _io = self
                .server_io_lock
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut rt = self.server.lock().unwrap_or_else(|e| e.into_inner());
            rt.config = cfg_dir_cfg;
            rt.config_epoch = rt.config_epoch.wrapping_add(1);
            rt.last_status = rt.config.disabled_snapshot();
        }

        {
            let _io = self.prefs_io_lock.lock().unwrap_or_else(|e| e.into_inner());
            let loaded_prefs = app_prefs::load_from_path(&app_prefs::default_prefs_path());
            rc_ui::proxy::set_global_proxy_config(loaded_prefs.proxy.clone());
            let custom_pw = loaded_prefs.custom_host_password.clone();
            let allow_assist = loaded_prefs.allow_remote_assist;
            let scheme = crate::window_mode::commands::parse_display_scheme(Some(
                loaded_prefs.window_display_scheme.as_str(),
            ));
            *self.prefs.lock().unwrap_or_else(|e| e.into_inner()) = loaded_prefs;
            let _ = self.window_mode.record_display_scheme_rebind_intent(scheme);
            {
                let mut host = self.host.lock().unwrap_or_else(|e| e.into_inner());
                if host.handle.is_none() {
                    host.allow_remote_assist = allow_assist;
                    host.apply_loaded_custom_host_password(custom_pw.as_deref(), "重绑配置目录时");
                }
            }
            // 在 prefs_io_lock 保护内清空旧配置目录的按设备意图缓存，杜绝跨目录重绑时的旧盘回写或新意图被误清。
            self.window_mode.sync_idle_display_scheme_cache(scheme);
        }
        self.sync_input_gates();
    }

    /// 注册/覆盖指定 `sid` 的高频键鼠输入快路径目标（强制 `handle_gen` 单调递增，防并发激活乱序覆盖新会话）。
    pub fn set_active_input(&self, target: ActiveInputTarget) {
        let mut guard = self
            .input_targets
            .write()
            .unwrap_or_else(|e| e.into_inner());
        if guard
            .get(&target.sid)
            .is_some_and(|cur| cur.handle_gen >= target.handle_gen)
        {
            return;
        }
        guard.insert(target.sid, target);
    }

    /// 清空指定 `sid` 的高频键鼠输入快路径目标。
    pub fn clear_active_input_if_sid(&self, sid: u64) {
        self.input_targets
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&sid);
    }

    /// 仅当输入目标仍匹配 `(sid, handle_gen)` 时原子移除（防旧连接收尾误删重连新连接的目标，P0-5）。
    pub fn clear_active_input_if_gen(&self, sid: u64, handle_gen: u64) {
        let mut guard = self
            .input_targets
            .write()
            .unwrap_or_else(|e| e.into_inner());
        if guard.get(&sid).is_some_and(|t| t.handle_gen == handle_gen) {
            guard.remove(&sid);
        }
    }

    /// 清空所有会话的高频键鼠输入快路径目标（登出 / 切服 / 锁定全量清理）。
    pub fn clear_all_active_inputs(&self) {
        self.input_targets
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    /// 仅排空指定 `sid` 已记录的按住键鼠并补发配对抬起事件（单窗失焦或切换为只读前调用）。
    pub fn release_session_inputs(&self, sid: u64) {
        let target = {
            let guard = self.input_targets.read().unwrap_or_else(|e| e.into_inner());
            guard.get(&sid).cloned()
        };
        if let Some(target) = target {
            target.release_all_held();
        }
    }

    /// 排空全部并发会话已记录的按住键鼠并补发配对抬起事件（系统锁屏 / 应用安全锁定时调用）。
    pub fn release_active_inputs(&self) {
        let targets: Vec<ActiveInputTarget> = {
            let guard = self.input_targets.read().unwrap_or_else(|e| e.into_inner());
            guard.values().cloned().collect()
        };
        for target in targets {
            target.release_all_held();
        }
    }

    /// 同步更新指定 `sid` 输入快路径目标的 `watch_only` 镜像位。
    pub fn set_active_input_watch_only(&self, sid: u64, enabled: bool) {
        let target = {
            let guard = self.input_targets.read().unwrap_or_else(|e| e.into_inner());
            guard.get(&sid).cloned()
        };
        if let Some(target) = target {
            target.set_watch_only(enabled);
        }
    }

    /// 将本机 macOS 当前 CapsLock 锁定态对齐至指定可控会话（非阻塞、严守锁序、自动遵守锁定与只读门控）。
    ///
    /// - 当 `require_media_or_proxies == true`（如建连/重连恢复或退出只读模式）时，
    ///   纯工具无头会话（`tools_only && !has_active_proxies`）不发送 `SetLockState`，
    ///   避免终端/文件传输会话干扰被控端键盘态；
    /// - 先在锁外完成 `dock_proxies` 探测与 `current_caps_lock_state()`（~50ns 内存读），
    ///   再短持 `entry.state` 校验可控性并写入 `SessionHandle` 无锁原子槽。
    #[cfg(target_os = "macos")]
    pub fn sync_local_caps_lock_to_session(
        &self,
        sid: u64,
        require_media_or_proxies: bool,
    ) -> Option<bool> {
        if sid == 0 || self.is_client_locked() {
            return None;
        }
        let has_active_proxies = if require_media_or_proxies {
            self.dock_proxies.has_active_proxies_for_session(sid)
        } else {
            true
        };
        let caps_on = rc_input_macos::current_caps_lock_state();
        let entry = self.get_session_entry(sid)?;
        let slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
        let active = slot
            .active
            .as_ref()
            .filter(|a| !a.disconnecting && !a.watch_only && a.meta.connected)?;
        if require_media_or_proxies && active.meta.tools_only && !has_active_proxies {
            return None;
        }
        active.handle.sync_lock_state(Some(caps_on), None, None);
        Some(caps_on)
    }

    /// 同步刷新无锁输入门禁镜像原子位（从状态切换边界与后台同步线程调用，绝不在鼠标热路径调用）。
    pub fn sync_input_gates(&self) {
        let locked = self
            .prefs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .client_lock_enabled;
        self.set_app_client_locked(locked);
        let authed = self.gate_state() == AppGateState::Authenticated;
        self.input_gate_ok.store(authed, Ordering::Release);
    }

    /// 单应用窗口高频键鼠输入快路径（按 `sid` 定向查 `input_targets.read()`，零 `sessions` / `entry.state` 锁争用）。
    pub fn send_window_input_fast(&self, sid: u64, window_id: u32, event: rc_input::InputEvent) {
        if self.is_client_locked() || sid == 0 {
            return;
        }
        let target = {
            let guard = self.input_targets.read().unwrap_or_else(|e| e.into_inner());
            guard.get(&sid).cloned()
        };
        if let Some(target) = target {
            target.send_window_input(window_id, event);
        }
    }

    /// 单应用窗口本地 IME Unicode 文本快路径（按 `sid` 定向查 `input_targets.read()`）。
    pub fn send_window_unicode_text_fast(&self, sid: u64, window_id: u32, text: String) {
        if self.is_client_locked() || sid == 0 {
            return;
        }
        let target = {
            let guard = self.input_targets.read().unwrap_or_else(|e| e.into_inner());
            guard.get(&sid).cloned()
        };
        if let Some(target) = target {
            target.send_window_unicode_text(window_id, text);
        }
    }

    /// S1 桌面高频键鼠输入快路径（按窗口权威 `sid` 经共享 `RwLock::read` 投递，多路并发零互阻）。
    pub fn send_input_fast(&self, sid: u64, ev: &UiInputEvent) -> Result<(), String> {
        if self.is_client_locked() {
            return Err("客户端已锁定，请先输入安全密码解锁".to_string());
        }
        if !self.input_gate_ok.load(Ordering::Acquire) {
            self.require_unlocked()?;
            self.require_authenticated()?;
            self.input_gate_ok.store(true, Ordering::Release);
        }
        if sid == 0 {
            return Ok(());
        }
        let target = {
            let guard = self.input_targets.read().unwrap_or_else(|e| e.into_inner());
            guard.get(&sid).cloned()
        };
        let Some(target) = target else {
            return Ok(());
        };
        let unmapped_key = target.send_ui_input_tracked(ev);
        if unmapped_key {
            let _ = self.record_dropped_key();
        }
        Ok(())
    }

    /// 计算当前门禁阶段。
    pub fn gate_state(&self) -> AppGateState {
        let configured = self
            .server
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .config
            .is_configured();
        if !configured {
            return AppGateState::Unconfigured;
        }
        match self.auth.current_session() {
            None => AppGateState::Unauthenticated,
            Some(sess) if sess.must_change_password => AppGateState::PasswordChangeRequired,
            Some(_) => AppGateState::Authenticated,
        }
    }

    /// 严格校验当前门禁必须处于 [`AppGateState::Authenticated`]，否则返回明确中文拒绝提示。
    pub fn require_authenticated(&self) -> Result<(), String> {
        match self.gate_state() {
            AppGateState::Authenticated => Ok(()),
            AppGateState::Unconfigured => Err("请先配置并连接 RabbitControl 服务器".to_string()),
            AppGateState::Unauthenticated => Err("请先登录 RabbitControl 账号".to_string()),
            AppGateState::PasswordChangeRequired => {
                Err("首次登录必须修改密码后才能继续使用".to_string())
            }
        }
    }

    /// 校验客户端当前未处于「安全锁定」状态；已锁定时拒绝修改设置或发起远控操作。
    pub fn require_unlocked(&self) -> Result<(), String> {
        let locked = self
            .prefs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .client_lock_enabled;
        if locked {
            Err("客户端已锁定，请先输入安全密码解锁".to_string())
        } else {
            Ok(())
        }
    }

    /// 导出当前本机设备证书状态快照。
    pub fn cert_status(&self) -> GateCertStatus {
        match self.auth.cert_manager().load_device_cert_metadata() {
            Some(meta) => GateCertStatus {
                issued: true,
                serial_hex: Some(meta.serial_hex),
                expires_at_unix_sec: Some(meta.expires_at_unix_sec),
            },
            None => GateCertStatus {
                issued: false,
                serial_hex: None,
                expires_at_unix_sec: None,
            },
        }
    }

    /// 导出前端展示所需的首启双阶门禁状态快照。
    pub fn gate_status_snapshot(&self) -> GateStatusSnapshot {
        let (cfg, srv_snap) = {
            let rt = self.server.lock().unwrap_or_else(|e| e.into_inner());
            (rt.config.clone(), rt.current_status())
        };
        let gate = if !cfg.is_configured() {
            AppGateState::Unconfigured
        } else {
            match self.auth.current_session() {
                None => AppGateState::Unauthenticated,
                Some(sess) if sess.must_change_password => AppGateState::PasswordChangeRequired,
                Some(_) => AppGateState::Authenticated,
            }
        };
        let user = self.auth.current_session().map(|sess| GateUserInfo {
            id: sess.user_id,
            email: sess.email,
            display_name: sess.display_name,
            role: sess.role,
            must_change_password: sess.must_change_password,
        });
        let allow_registration = *self
            .allow_registration
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let device_id = srv_snap.device_id.or(cfg.cached_device_id.clone());
        let device_id_formatted = device_id.as_deref().map(server_config::format_device_id);
        GateStatusSnapshot {
            gate,
            server_configured: cfg.is_configured(),
            server_host: cfg.server_host,
            api_port: cfg.api_port,
            signal_port: cfg.signal_port,
            relay_port: cfg.relay_port,
            use_https: true,
            ca_fingerprint_sha256: cfg.ca_fingerprint_sha256,
            allow_registration,
            user,
            cert_status: Some(self.cert_status()),
            device_id,
            device_id_formatted,
        }
    }

    /// 返回 §6.0 mock 设备列表副本。
    pub fn devices(&self) -> Vec<DeviceEntry> {
        self.devices.clone()
    }

    /// 记录一次未收录键码静默丢弃并返回累计值。
    pub fn record_dropped_key(&self) -> u64 {
        self.dropped_unmapped_keys.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// 读取累计丢弃的未收录键码次数。
    #[cfg(test)]
    pub fn dropped_keys_count(&self) -> u64 {
        self.dropped_unmapped_keys.load(Ordering::Relaxed)
    }
}

impl Default for AppState {
    fn default() -> Self {
        Self::new()
    }
}

/// `08-ui-design.md` §6.0 侧栏 3 台 mock 设备（逐字对齐 `mock.js`）。
fn default_mock_devices() -> Vec<DeviceEntry> {
    vec![
        DeviceEntry {
            id: "desktop-q5q8e8r",
            name: "DESKTOP-Q5Q8E8R",
            kind: "windows",
            icon: "app-window",
            online: true,
            is_local: false,
        },
        DeviceEntry {
            id: "yii-mbp",
            name: "yii's MacBook Pro",
            kind: "mac",
            icon: "laptop",
            online: true,
            is_local: false,
        },
        DeviceEntry {
            id: "yii-mac-mini",
            name: "Y 的 Mac mini",
            kind: "mac",
            icon: "laptop",
            online: true,
            is_local: false,
        },
    ]
}

#[cfg(test)]
pub(crate) mod tests;

#[cfg(test)]
pub(crate) mod multi_session_tests;
