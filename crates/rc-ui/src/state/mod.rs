//! 应用状态管理（T21 API 契约 §6 / `08-ui-design.md` §6.0 & §8.1）。
//!
//! 持有当前唯一活动会话（代际号 + `SessionHandle` + `CAMetalLayer` 保活租约状态机 +
//! 最新 stage 物理矩形）以及 §6.0 mock 设备表单一数据源。
//!
//! 全模块 `#![deny(unsafe_code)]`：通过 [`rc_ui::session_bridge::LayerLease`] 持有底层
//! 渲染器强引用，确保任意派发到主线程的 `attach_layer` / `sync_layer_frame` / `detach_layer`
//! 闭包执行时 `CAMetalLayer` 必然存活；通过会话代际号 `id` 防止旧会话闭包误操作新会话。

#![deny(unsafe_code)]

mod runtime;
mod session_sync;

pub use runtime::*;
pub use session_sync::*;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use rc_ui::app_prefs::{self, AppPrefs};
use rc_ui::auth_client::{self, AuthMaintainerHandle, AuthSessionManager};
use rc_ui::cert_manager::{self, CertManager};
use rc_ui::input_bridge::UiInputEvent;
use rc_ui::lan_discovery::LanDiscoveryHandle;
use rc_ui::server_config::{self, ServerConfig};
use rc_ui::session_bridge::SessionUpdate;
use rc_ui::ui_error::UiError;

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

impl Drop for AutoReconnectActiveGuard {
    fn drop(&mut self) {
        let _ = self
            .active
            .compare_exchange(self.token, 0, Ordering::AcqRel, Ordering::Acquire);
    }
}

/// Tauri 全局托管应用状态。
pub struct AppState {
    /// 当前唯一活动会话。
    pub session: Mutex<Option<ActiveSession>>,
    /// 高频键鼠输入快路径目标（与 `AppState::session`、`prefs`、`server`、`auth` 锁解耦）。
    pub active_input: Mutex<Option<ActiveInputTarget>>,
    /// `prefs.client_lock_enabled` 的无锁镜像，供输入快路径零锁校验应用内安全锁定状态。
    pub client_locked: AtomicBool,
    /// macOS 系统锁屏/休眠/会话切离的无锁镜像（独立于 `client_locked`，SEC-P0-3）。
    pub os_screen_locked: AtomicBool,
    /// macOS 系统锁屏/休眠事件监听器 RAII 句柄（退出时自动注销）。
    pub os_lock_observer: Mutex<Option<rc_dock_proxy_macos::OsLockObserver>>,
    /// `gate_state() == Authenticated` 的无锁镜像，供输入快路径避免每次鼠标移动争用 `server`/`auth` 锁。
    pub input_gate_ok: AtomicBool,
    /// 最近一次会话状态更新快照，附带会话代际号 `sid`（Review M8 + U-H2 / U-H3：
    /// 锁序恒为 `session -> last_session_update`，防旧会话快照串台或泄露过期 `Ended`）。
    pub last_session_update: Mutex<Option<(u64, SessionUpdate)>>,
    /// 绑定 `session_open_epoch` 的最近一次不可恢复会话终态错误（供晚挂载 S1 窗口通过 `session_snapshot` 补领失败面板）。
    pub last_terminal_error: Mutex<Option<(u64, String, Option<UiError>)>>,
    /// 会话打开代次计数器（H9：`open_session` 与 `disconnect_active_session` 递增，
    /// 使在途 `request_connect` 在被更新请求或关窗取消后自动作废）。
    pub session_open_epoch: AtomicU64,
    /// 当前正在执行信令/安全协商的会话代次（`0` 表示无在途协商）。
    pub connecting_epoch: AtomicU64,
    /// 记录最近一次由 `close_session_window` 主动关闭的代次，避免异步 `WindowEvent::Destroyed` 二次递增 `session_open_epoch` 或误杀新会话窗。
    pub programmatic_close_epoch: AtomicU64,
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
    /// macOS 系统快捷键主动拦截器（开启「发送系统快捷键到被控端」且 S1 窗口获焦时生效）。
    #[cfg(target_os = "macos")]
    pub shortcut_tap: Mutex<Option<rc_input_macos::SystemShortcutTap>>,
    /// macOS 系统快捷键拦截器状态代次（用于淘汰并发 `stop` / `disable` 期间在途的 `SystemShortcutTap::spawn`）。
    #[cfg(target_os = "macos")]
    pub shortcut_tap_epoch: AtomicU64,
    /// 最近一次建立的活动会话连接参数（供 `ByeReason::SessionSwitching` / 自动重连 / 切换模式复用，不含口令出参）。
    pub last_session_params: Mutex<Option<(bool, ActiveSessionMeta)>>,
    /// 自动重连退避期唤醒信号（切网恢复或用户点击「立即重试」时递增序列并通知条件变量）。
    pub auto_reconnect_wake: Arc<(Mutex<u64>, Condvar)>,
    /// 当前活跃自动重连任务的单调递增令牌（`0` 表示空闲，非零为任务专属 `task_token`）。
    pub auto_reconnect_active: Arc<AtomicU64>,
    /// 自动重连任务令牌单调递增序列。
    pub auto_reconnect_token_seq: AtomicU64,
    /// 当前活跃自动重连任务绑定的 `session_open_epoch`（用于区分在途旧代次与当前代次）。
    pub auto_reconnect_epoch: AtomicU64,
    /// 当前自动重连任务的最新状态 `(epoch, attempt, reason)`（供 `session_snapshot` 与 `focus_session_window` 补发，同时串行化抢占）。
    pub auto_reconnect_status: Mutex<Option<(u64, u32, String)>>,
    /// 当前连续自动重连已消耗的尝试次数（每次收到 `Negotiated` 或用户发起新连接/断开后清零）。
    pub auto_reconnect_attempts: AtomicU32,
    /// 本机网络路由切换监测器句柄（随 `AppState` 生命周期驻留并在退出时干净回收）。
    pub network_monitor: Mutex<Option<rc_ui::network_monitor::NetworkMonitorHandle>>,
    /// 最近一次网络路由变更触发信令快重连 / 自动重连唤醒的单调时间戳（用于 3 秒抖动合并冷却）。
    pub network_reconnect_last_trigger: Mutex<Option<std::time::Instant>>,
    /// 最近一次拉取到的 GitHub Release 元数据缓存（供检查更新、自更新与远程更新复用）。
    pub latest_release: Mutex<Option<rc_ui::updater::ReleaseInfo>>,
    /// 当前是否已有本机自更新后台任务在执行（单任务防重入）。
    pub self_update_running: Arc<AtomicBool>,
    /// 本机自更新取消标志。
    pub self_update_cancel: Arc<AtomicBool>,
    /// 当前活动会话对端被控端上报的版本与更新能力元数据（绑定会话代际号 `sid`）。
    pub host_version: Mutex<Option<(u64, rc_ui::updater::RemoteHostVersion)>>,
    /// W3 终端密码登录钥匙串异步串行工作器。
    pub keychain: rc_ui::keychain::KeychainWorker,
    /// 防系统休眠（caffeinate）进程句柄管理器。
    pub keep_awake: rc_ui::power::KeepAwakeManager,
    /// 单应用无缝窗口模式独立 Dock 代理总协调器。
    pub dock_proxies: Arc<rc_dock_proxy_macos::DockProxyCoordinator>,
    /// 单应用无缝窗口模式状态缓存与重连重放运行时。
    pub window_mode: crate::window_mode::WindowModeRuntime,
    /// 单调递增会话代际号分配器（从 1 开始）。
    next_session_id: AtomicU64,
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
    /// 构造默认应用状态（空会话 + 预生成临时验证码的被控端运行时 + 加载本地服务器配置 + 应用偏好 + 认证与证书管理器）。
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
        if let Some(ref pw) = initial_prefs.custom_host_password {
            host_rt.password = pw.clone();
            host_rt.custom_password = true;
        }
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
            session: Mutex::new(None),
            active_input: Mutex::new(None),
            client_locked: AtomicBool::new(initial_locked),
            os_screen_locked: AtomicBool::new(false),
            os_lock_observer: Mutex::new(None),
            input_gate_ok: AtomicBool::new(initial_gate_ok),
            last_session_update: Mutex::new(None),
            last_terminal_error: Mutex::new(None),
            session_open_epoch: AtomicU64::new(0),
            connecting_epoch: AtomicU64::new(0),
            programmatic_close_epoch: AtomicU64::new(0),
            host: Mutex::new(host_rt),
            lan: Mutex::new(None),
            server: Mutex::new(ServerRuntime::new(initial_server_cfg)),
            server_io_lock: Mutex::new(()),
            prefs: Mutex::new(initial_prefs),
            prefs_io_lock: Mutex::new(()),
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
            last_session_params: Mutex::new(None),
            auto_reconnect_wake: Arc::new((Mutex::new(0), Condvar::new())),
            auto_reconnect_active: Arc::new(AtomicU64::new(0)),
            auto_reconnect_token_seq: AtomicU64::new(0),
            auto_reconnect_epoch: AtomicU64::new(0),
            auto_reconnect_status: Mutex::new(None),
            auto_reconnect_attempts: AtomicU32::new(0),
            network_monitor: Mutex::new(None),
            network_reconnect_last_trigger: Mutex::new(None),
            latest_release: Mutex::new(None),
            self_update_running: Arc::new(AtomicBool::new(false)),
            self_update_cancel: Arc::new(AtomicBool::new(false)),
            host_version: Mutex::new(None),
            keychain: rc_ui::keychain::KeychainWorker::new(),
            keep_awake: rc_ui::power::KeepAwakeManager::new(),
            dock_proxies,
            window_mode,
            next_session_id: AtomicU64::new(1),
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

    /// 更新应用安全锁定镜像位，并同步将有效锁定态（`app_lock || os_screen_locked`）下发至 `dock_proxies`。
    pub fn set_app_client_locked(&self, locked: bool) {
        self.client_locked.store(locked, Ordering::Release);
        if locked {
            self.dock_proxies.set_client_locked(true);
        } else {
            self.dock_proxies
                .set_write_gate_locked(self.is_client_locked());
        }
    }

    /// 更新 macOS 系统锁屏/休眠状态，非破坏性冻结/恢复代理写门禁（零主线程阻塞，P0-1 / SEC-P0-3）。
    pub fn set_os_screen_locked(&self, locked: bool) {
        if locked {
            self.release_active_inputs();
        }
        self.os_screen_locked.store(locked, Ordering::Release);
        self.dock_proxies
            .set_write_gate_locked(self.is_client_locked());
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

    /// 判断当前是否存在活跃出站远控会话（已建立、协商中或自动重连中）。
    pub fn has_outbound_session_activity(&self) -> bool {
        let has_session = self
            .session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some();
        has_session
            || self.is_connecting_current_epoch()
            || self.is_auto_reconnect_active()
            || self.dock_proxies.has_active_proxies()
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

        let loaded_display_scheme = {
            let _io = self.prefs_io_lock.lock().unwrap_or_else(|e| e.into_inner());
            let loaded_prefs = app_prefs::load_from_path(&app_prefs::default_prefs_path());
            rc_ui::proxy::set_global_proxy_config(loaded_prefs.proxy.clone());
            let custom_pw = loaded_prefs.custom_host_password.clone();
            let allow_assist = loaded_prefs.allow_remote_assist;
            let locked = loaded_prefs.client_lock_enabled;
            let scheme = crate::window_mode::commands::parse_display_scheme(Some(
                loaded_prefs.window_display_scheme.as_str(),
            ));
            *self.prefs.lock().unwrap_or_else(|e| e.into_inner()) = loaded_prefs;
            // 在 `prefs_io_lock` 内刷新原子意图槽，立即作废重绑前仍在排队等待 `prefs_io_lock` 的旧路径写盘任务，
            // 且不干扰重绑释放锁之后发起的新用户偏好切换。
            let _ = self.window_mode.record_display_scheme_pref_intent(scheme);
            self.set_app_client_locked(locked);
            let mut host = self.host.lock().unwrap_or_else(|e| e.into_inner());
            if host.handle.is_none() {
                host.allow_remote_assist = allow_assist;
                if let Some(pw) = custom_pw {
                    host.password = pw;
                    host.custom_password = true;
                } else {
                    host.custom_password = false;
                }
            }
            scheme
        };
        self.window_mode
            .sync_idle_display_scheme_cache(loaded_display_scheme);
        self.sync_input_gates();
    }

    /// 设置当前高频输入快路径目标。
    pub fn set_active_input(&self, target: ActiveInputTarget) {
        *self.active_input.lock().unwrap_or_else(|e| e.into_inner()) = Some(target);
    }

    /// 清空高频输入快路径目标。
    pub fn clear_active_input(&self) {
        *self.active_input.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// 若当前输入快路径目标仍绑定指定会话 `sid`，则原子清空（避免误伤新建会话）。
    pub fn clear_active_input_if_sid(&self, sid: u64) {
        let mut guard = self.active_input.lock().unwrap_or_else(|e| e.into_inner());
        if guard.as_ref().is_some_and(|t| t.sid == sid) {
            *guard = None;
        }
    }

    /// 排空当前活动会话已记录的按住键鼠并补发配对抬起事件（必须在置位 `watch_only = true` 之前调用）。
    pub fn release_active_inputs(&self) {
        let target = {
            let guard = self.active_input.lock().unwrap_or_else(|e| e.into_inner());
            guard.clone()
        };
        if let Some(target) = target {
            target.release_all_held();
        }
    }

    /// 同步更新当前输入快路径目标的 `watch_only` 镜像位（按会话 `sid` 校验）。
    pub fn set_active_input_watch_only(&self, sid: u64, enabled: bool) {
        let target = {
            let guard = self.active_input.lock().unwrap_or_else(|e| e.into_inner());
            guard.as_ref().filter(|t| t.sid == sid).cloned()
        };
        if let Some(target) = target {
            target.set_watch_only(enabled);
        }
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

    /// 单应用窗口高频键鼠输入快路径（绕开 `AppState::session` 粗锁，PERF-P2-3）。
    pub fn send_window_input_fast(&self, window_id: u32, event: rc_input::InputEvent) {
        if self.is_client_locked() {
            return;
        }
        let target = {
            let guard = self.active_input.lock().unwrap_or_else(|e| e.into_inner());
            guard.clone()
        };
        if let Some(target) = target {
            target.send_window_input(window_id, event);
        }
    }

    /// 单应用窗口本地 IME Unicode 文本快路径（绕开 `AppState::session` 粗锁）。
    pub fn send_window_unicode_text_fast(&self, window_id: u32, text: String) {
        if self.is_client_locked() {
            return;
        }
        let target = {
            let guard = self.active_input.lock().unwrap_or_else(|e| e.into_inner());
            guard.clone()
        };
        if let Some(target) = target {
            target.send_window_unicode_text(window_id, text);
        }
    }

    /// 高频键鼠输入快路径：
    /// 1) 原子检查 `client_locked` 与 `input_gate_ok`（零 `prefs`/`server`/`auth` 锁争用；仅在门禁未就绪时回退慢路径给出准确报错）；
    /// 2) 仅短持独立 `active_input` 锁克隆 [`ActiveInputTarget`] 并立即放锁（与 `AppState::session` 彻底解耦）；
    /// 3) 直接投递至 [`SessionInputHandle`] 并按需计数未收录键码。
    pub fn send_input_fast(&self, ev: &UiInputEvent) -> Result<(), String> {
        if self.is_client_locked() {
            return Err("客户端已锁定，请先输入安全密码解锁".to_string());
        }
        if !self.input_gate_ok.load(Ordering::Acquire) {
            self.require_unlocked()?;
            self.require_authenticated()?;
            self.input_gate_ok.store(true, Ordering::Release);
        }
        let target = {
            let guard = self.active_input.lock().unwrap_or_else(|e| e.into_inner());
            guard.clone()
        };
        let Some(target) = target else {
            return Ok(());
        };
        let unmapped_key = target.input.send_ui_input(ev, target.video_size());
        if unmapped_key {
            let _ = self.record_dropped_key();
        } else {
            target.record_ui_input(ev);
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
            use_https: cfg.use_https,
            ca_fingerprint_sha256: cfg.ca_fingerprint_sha256,
            allow_registration,
            user,
            cert_status: Some(self.cert_status()),
            device_id,
            device_id_formatted,
        }
    }

    /// 唤醒处于自动重连退避期的后台任务（切网恢复或用户点击「立即重试」时调用）。
    pub fn wake_auto_reconnect(&self) {
        let (lock, cv) = &*self.auto_reconnect_wake;
        let mut seq = lock.lock().unwrap_or_else(|e| e.into_inner());
        *seq = seq.wrapping_add(1);
        cv.notify_all();
    }

    /// 当前会话代次是否正处于活跃自动重连中。
    pub fn is_auto_reconnect_active(&self) -> bool {
        self.auto_reconnect_active.load(Ordering::Acquire) != 0
            && self.auto_reconnect_epoch.load(Ordering::Acquire)
                == self.session_open_epoch.load(Ordering::Acquire)
    }

    /// 抢占当前会话代次的自动重连任务令牌；若同代次已有活跃任务或当前代次已过期则返回 `None`。
    /// 若槽位中残留旧代次正在退出的任务令牌，则直接接管为新令牌（旧守卫退出时 CAS 自动失败，绝不误清）。
    pub fn try_acquire_auto_reconnect(
        &self,
        expected_epoch: u64,
        initial_attempt: u32,
        initial_reason: String,
    ) -> Option<AutoReconnectActiveGuard> {
        let mut status_guard = self
            .auto_reconnect_status
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if self.session_open_epoch.load(Ordering::Acquire) != expected_epoch {
            return None;
        }
        let mut my_token = self
            .auto_reconnect_token_seq
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(1);
        if my_token == 0 {
            my_token = self
                .auto_reconnect_token_seq
                .fetch_add(1, Ordering::Relaxed)
                .wrapping_add(1);
        }
        loop {
            let cur = self.auto_reconnect_active.load(Ordering::Acquire);
            if cur == 0 {
                self.auto_reconnect_epoch
                    .store(expected_epoch, Ordering::Release);
                if self
                    .auto_reconnect_active
                    .compare_exchange(0, my_token, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    break;
                }
            } else {
                let cur_ep = self.auto_reconnect_epoch.load(Ordering::Acquire);
                if cur_ep == expected_epoch {
                    return None;
                }
                if self.session_open_epoch.load(Ordering::Acquire) != expected_epoch {
                    return None;
                }
                self.auto_reconnect_epoch
                    .store(expected_epoch, Ordering::Release);
                if self
                    .auto_reconnect_active
                    .compare_exchange(cur, my_token, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    break;
                }
            }
        }
        *status_guard = Some((expected_epoch, initial_attempt, initial_reason));
        Some(AutoReconnectActiveGuard {
            active: Arc::clone(&self.auto_reconnect_active),
            token: my_token,
        })
    }

    /// 更新当前自动重连任务的最新尝试次数与原因。
    pub fn update_auto_reconnect_status(&self, epoch: u64, attempt: u32, reason: String) {
        let mut guard = self
            .auto_reconnect_status
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if self.session_open_epoch.load(Ordering::Acquire) == epoch {
            *guard = Some((epoch, attempt, reason));
        }
    }

    /// 读取当前会话代次的自动重连尝试次数与原因（供 `session_snapshot` / `focus_session_window` 补发）。
    pub fn current_auto_reconnect_status(&self, max_attempts: u32) -> (u32, String) {
        let cur_epoch = self.session_open_epoch.load(Ordering::Acquire);
        let guard = self
            .auto_reconnect_status
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some((ep, attempt, ref reason)) = *guard {
            if ep == cur_epoch {
                return (attempt.clamp(1, max_attempts.max(1)), reason.clone());
            }
        }
        let attempts = self.auto_reconnect_attempts.load(Ordering::Acquire);
        (
            attempts.clamp(1, max_attempts.max(1)),
            "网络中断，正在自动重连".to_string(),
        )
    }

    /// 当前会话代次是否处于信令/安全协商期。
    pub fn is_connecting_current_epoch(&self) -> bool {
        let cur = self.session_open_epoch.load(Ordering::Acquire);
        cur != 0 && self.connecting_epoch.load(Ordering::Acquire) == cur
    }

    /// 原子清零指定代次的信令/安全协商期标记（仅匹配 `epoch` 时归零，防旧请求误清新一代次）。
    pub fn clear_connecting_epoch(&self, epoch: u64) {
        let _ =
            self.connecting_epoch
                .compare_exchange(epoch, 0, Ordering::AcqRel, Ordering::Acquire);
    }

    /// 在当前代次仍等于 `epoch` 时记录不可恢复终态错误（供晚加载 S1 窗口通过 `session_snapshot` 补领失败面板）。
    #[cfg(test)]
    pub fn record_terminal_error_if_epoch(&self, epoch: u64, reason: String) {
        self.record_terminal_error_with_ui_if_epoch(epoch, reason, None);
    }

    /// 在当前代次仍等于 `epoch` 时记录带结构化 [`UiError`] 的不可恢复终态错误。
    pub fn record_terminal_error_with_ui_if_epoch(
        &self,
        epoch: u64,
        reason: String,
        ui_error: Option<UiError>,
    ) {
        let mut guard = self
            .last_terminal_error
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if self.session_open_epoch.load(Ordering::Acquire) == epoch {
            *guard = Some((epoch, reason, ui_error));
        }
    }

    /// 清空已记录的会话终态错误。
    pub fn clear_terminal_error(&self) {
        *self
            .last_terminal_error
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// 获取当前活动会话状态只读快照（未连接或已发起断开时返回 `active: false`；自动重连中返回 `reconnecting` 快照；信令协商期返回 `connecting` 快照）。
    pub fn active_session_info(&self) -> ActiveSessionInfo {
        let slot = self.session.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(active) = slot.as_ref() {
            return active.info();
        }
        drop(slot);
        if self.is_auto_reconnect_active() {
            if let Some((watch_only, ref meta)) = *self
                .last_session_params
                .lock()
                .unwrap_or_else(|e| e.into_inner())
            {
                return ActiveSessionInfo::reconnecting_from_meta(watch_only, meta);
            }
        }
        if self.is_connecting_current_epoch() {
            if let Some((watch_only, ref meta)) = *self
                .last_session_params
                .lock()
                .unwrap_or_else(|e| e.into_inner())
            {
                return ActiveSessionInfo::connecting_from_meta(watch_only, meta);
            }
        }
        ActiveSessionInfo::inactive()
    }

    /// 分配下一个唯一的会话代际号。
    pub fn next_session_id(&self) -> u64 {
        self.next_session_id.fetch_add(1, Ordering::Relaxed)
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
mod tests;
