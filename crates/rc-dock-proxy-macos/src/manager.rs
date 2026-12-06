//! 控制端 `--dock-proxy` 生命周期编排器（固定槽位 `slot0..7` + 动态 `.app` wrapper + 版本防撕裂）。
//!
//! 关键防线（红队 M-P0-1 / M-P0-2 / M-P0-3，参考 OpenUU `DockProxyManager.swift`）：
//! - 启动时清扫 `~/Library/Caches/RabbitControl/DockProxies/` 遗留目录；
//! - 严格使用有界固定槽位 Bundle ID `com.rabbitcontrol.dockproxy.slot0..7`；
//! - 写死 `Command::new(symlink)` 直接 `posix_spawn`，绝不走 `open`/LaunchServices；
//! - 拉起新代理前校验磁盘 `current_exe_sha256()` 仍等于启动期缓存 SHA，防自更新跨版本撕裂。

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::thread;
use std::time::{Duration, Instant};

use base64::Engine as _;
use rc_client_core::display_ctrl::{DisplayControlMsg, WindowTopologyItem, WindowTopologyState};
use rc_client_core::session_bridge::WindowDropUpdateEvent;
use rc_session::{WindowEncodedFrame, WindowFrameSink};

use crate::icon_compositor::{composite_dock_icon_base64, composite_dock_icon_png};
use crate::ipc::{
    generate_auth_token, resolve_socket_path, sweep_default_temp_artifacts, DockProxyIpcServer,
    IpcServerCallbacks, ParentToProxyControl, ParentToProxyWindowSpec, ProxySecurityState,
    ProxyToParentControl, RC_DOCK_PROXY_AUTH_TOKEN_ENV,
};
use crate::ipc_security::remove_regular_file_only;
use crate::manager_wrapper::{
    activate_proxy_pid_once, current_exe_stat_fingerprint, dispatch_child_control_to_sink,
    ensure_private_cache_root, format_proxy_bundle_display_name, reap_child_process,
    ExeStatFingerprint,
};
use crate::proxy_window::WindowLevelKind;

pub use crate::manager_wrapper::{
    build_proxy_app_wrapper, compute_file_sha256, current_exe_sha256,
    default_dock_proxies_cache_root, file_stat_fingerprint, sanitize_app_title, slot_bundle_id,
    sweep_stale_cache_dir, BuiltProxyWrapper, DockProxyActionSink, DockProxyConfig, DockProxyError,
    ExeShaProvider, NoopActionSink, ACTIVATE_RETRY_DELAYS_MS, MAX_DOCK_PROXY_SLOTS,
    PROXY_EXEC_NAME,
};

/// `metadata_by_app` 缓存上限，防止长会话或频繁切换远端应用导致无界内存增长。
pub const MAX_APP_METADATA_ENTRIES: usize = 128;

/// 代理子进程启动后未完成 `Hello` 握手的超时上限（超时则判定挂起并回收槽位与路由）。
pub const PRE_HELLO_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(8);

struct AppMetadata {
    display_name: String,
    icon_png: Option<Vec<u8>>,
}

struct ActiveProxyEntry {
    app_key: String,
    slot: usize,
    generation: u64,
    spawned_at: Instant,
    wrapper: BuiltProxyWrapper,
    child: Option<Child>,
    child_pid: Option<u32>,
    window_ids: HashSet<u32>,
    allow_first_window_activate: bool,
}

struct CoordinatorInner {
    proxies: HashMap<String, ActiveProxyEntry>,
    used_slots: [bool; MAX_DOCK_PROXY_SLOTS],
    window_to_app: HashMap<u32, String>,
    metadata_by_app: HashMap<String, AppMetadata>,
    metadata_order: VecDeque<String>,
    pending_user_open_apps: HashMap<String, Instant>,
    remote_device_name: Option<String>,
    audio_muted: bool,
    debug_hud: bool,
    security_state: ProxySecurityState,
    last_revision: u64,
}

impl Default for CoordinatorInner {
    fn default() -> Self {
        Self {
            proxies: HashMap::new(),
            used_slots: [false; MAX_DOCK_PROXY_SLOTS],
            window_to_app: HashMap::new(),
            metadata_by_app: HashMap::new(),
            metadata_order: VecDeque::new(),
            pending_user_open_apps: HashMap::new(),
            remote_device_name: None,
            audio_muted: false,
            debug_hud: false,
            security_state: ProxySecurityState::default(),
            last_revision: 0,
        }
    }
}

/// 控制端多应用 Dock 代理总协调器（线程安全，供 `rc-ui` 主状态与 7 处生命周期钩子共享持有）。
pub struct DockProxyCoordinator {
    config: DockProxyConfig,
    startup_exe_sha256: String,
    startup_exe_stat: Option<ExeStatFingerprint>,
    pub(crate) client_locked: Arc<AtomicBool>,
    watch_only: Arc<AtomicBool>,
    next_generation: AtomicU64,
    session_epoch: AtomicU64,
    activation_epoch: Arc<AtomicU64>,
    ipc: Arc<DockProxyIpcServer>,
    sink: Arc<dyn DockProxyActionSink>,
    topology_lock: Mutex<()>,
    inner: Arc<Mutex<CoordinatorInner>>,
}

impl DockProxyCoordinator {
    /// 使用默认配置初始化协调器（自动清扫缓存目录、采样启动 SHA-256 并绑定 UDS）。
    pub fn new(sink: Arc<dyn DockProxyActionSink>) -> Result<Self, DockProxyError> {
        Self::with_config(DockProxyConfig::default(), sink)
    }

    /// 使用自定义配置初始化协调器（供集成测试注入临时目录、关闭真实进程拉起或模拟自更新）。
    pub fn with_config(
        config: DockProxyConfig,
        sink: Arc<dyn DockProxyActionSink>,
    ) -> Result<Self, DockProxyError> {
        ensure_private_cache_root(&config.cache_root)
            .map_err(|e| DockProxyError::Io(format!("prepare cache_root: {e}")))?;
        sweep_stale_cache_dir(&config.cache_root);
        let _ = sweep_default_temp_artifacts();

        let startup_exe_stat = if config.exe_sha_provider.is_none() {
            current_exe_stat_fingerprint().ok()
        } else {
            None
        };
        let startup_exe_sha256 = Self::sample_exe_sha(&config)
            .map_err(|e| DockProxyError::Io(format!("read current exe sha256: {e}")))?;

        let client_locked = Arc::new(AtomicBool::new(false));
        let watch_only = Arc::new(AtomicBool::new(false));
        let socket_path = config
            .socket_path
            .clone()
            .unwrap_or_else(|| resolve_socket_path(std::process::id()));

        let inner = Arc::new(Mutex::new(CoordinatorInner::default()));
        let ipc_weak_holder: Arc<OnceLock<Weak<DockProxyIpcServer>>> = Arc::new(OnceLock::new());

        let sink_for_ctrl = Arc::clone(&sink);
        let inner_for_ctrl = Arc::clone(&inner);
        let ipc_for_ctrl = Arc::clone(&ipc_weak_holder);
        let inner_for_disc = Arc::clone(&inner);
        let sink_for_disc = Arc::clone(&sink);
        let ipc_for_disc = Arc::clone(&ipc_weak_holder);
        let sink_for_broken = Arc::clone(&sink);
        let callbacks = IpcServerCallbacks {
            on_child_connected: None,
            on_child_disconnected: Some(Arc::new(move |app_key, generation| {
                handle_child_disconnected(
                    &inner_for_disc,
                    &ipc_for_disc,
                    &*sink_for_disc,
                    app_key,
                    generation,
                );
            })),
            on_control_message: Some(Arc::new(move |app_key, msg| {
                if let ProxyToParentControl::FirstWindowShown { .. } = &msg {
                    let (allow_activate, fallback_pid) = {
                        let mut inner = inner_for_ctrl.lock().unwrap_or_else(|e| e.into_inner());
                        match inner.proxies.get_mut(app_key) {
                            Some(entry) => (
                                std::mem::take(&mut entry.allow_first_window_activate),
                                entry.child_pid,
                            ),
                            None => (false, None),
                        }
                    };
                    if allow_activate {
                        let pid_opt = ipc_for_ctrl
                            .get()
                            .and_then(Weak::upgrade)
                            .and_then(|ipc| ipc.child_pid(app_key))
                            .or(fallback_pid);
                        if let Some(pid) = pid_opt {
                            activate_proxy_pid_once(pid as i32);
                        }
                    }
                }
                dispatch_child_control_to_sink(&*sink_for_ctrl, app_key, msg);
            })),
            on_video_chain_broken: Some(Arc::new(move |_window_id, stream_id| {
                if stream_id != 0 {
                    sink_for_broken.send_window_ctrl(DisplayControlMsg::WindowRequestIdr {
                        stream_id,
                        reason: 0,
                    });
                }
            })),
        };

        let ipc = Arc::new(
            DockProxyIpcServer::bind(
                socket_path,
                startup_exe_sha256.clone(),
                Arc::clone(&client_locked),
                Arc::clone(&watch_only),
                callbacks,
            )
            .map_err(|e| DockProxyError::Io(format!("bind dock proxy UDS: {e}")))?,
        );
        if !config.spawn_processes {
            ipc.set_require_child_auth(false);
        }
        let _ = ipc_weak_holder.set(Arc::downgrade(&ipc));

        Ok(Self {
            config,
            startup_exe_sha256,
            startup_exe_stat,
            client_locked,
            watch_only,
            next_generation: AtomicU64::new(1),
            session_epoch: AtomicU64::new(0),
            activation_epoch: Arc::new(AtomicU64::new(0)),
            ipc,
            sink,
            topology_lock: Mutex::new(()),
            inner,
        })
    }

    fn sample_exe_sha(config: &DockProxyConfig) -> std::io::Result<String> {
        if let Some(provider) = &config.exe_sha_provider {
            provider()
        } else {
            current_exe_sha256()
        }
    }

    /// 构造可直接挂到 `SessionHandle::set_window_frame_sink` 的零主线程视频快路径回调。
    #[must_use]
    pub fn make_window_frame_sink(coordinator: Arc<Self>) -> WindowFrameSink {
        Arc::new(move |frame: WindowEncodedFrame| {
            let _ = coordinator.forward_video_frame_fast(frame);
        })
    }

    /// 返回当前监听的 UDS 路径。
    #[must_use]
    pub fn socket_path(&self) -> &Path {
        self.ipc.socket_path()
    }

    /// 返回启动期锁定的自身可执行文件 SHA-256 指纹。
    #[must_use]
    pub fn startup_exe_sha256(&self) -> &str {
        &self.startup_exe_sha256
    }

    /// 返回底层 UDS 服务端引用（供诊断或测试校验安全门禁统计）。
    #[must_use]
    pub fn ipc_server(&self) -> &Arc<DockProxyIpcServer> {
        &self.ipc
    }

    /// 当前是否存在至少一个活跃的单应用 Dock 代理（供 `rc-ui` 7 处状态机钩子判定）。
    #[must_use]
    pub fn has_active_proxies(&self) -> bool {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        !inner.proxies.is_empty()
    }

    /// 返回当前全部活跃代理对应的 `app_id` 列表（按字典序稳定排序）。
    #[must_use]
    pub fn active_app_ids(&self) -> Vec<String> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut ids: Vec<String> = inner.proxies.keys().cloned().collect();
        ids.sort();
        ids
    }

    /// 查询某应用当前分配到的槽位编号与 `.app` wrapper 路径（供诊断与集成测试断言）。
    #[must_use]
    pub fn proxy_wrapper_info(&self, app_key: &str) -> Option<(usize, BuiltProxyWrapper)> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner
            .proxies
            .get(app_key)
            .map(|e| (e.slot, e.wrapper.clone()))
    }

    /// 切换观看只读模式：原子更新 IPC 安全门禁并立即广播给全部活跃代理进程释键。
    pub fn set_watch_only(&self, watch_only: bool) {
        self.watch_only.store(watch_only, Ordering::Release);
        self.ipc
            .broadcast_control(&ParentToProxyControl::SetWatchOnly {
                watch_only: watch_only || self.is_client_locked(),
            });
    }

    /// 当前是否处于观看只读模式。
    #[must_use]
    pub fn is_watch_only(&self) -> bool {
        self.watch_only.load(Ordering::Acquire)
    }

    /// 切换客户端锁屏门禁；置为 `true` 时立即原子封禁全部代理交互并秒杀全部活跃代理进程。
    pub fn set_client_locked(&self, locked: bool) {
        self.client_locked.store(locked, Ordering::Release);
        if locked {
            self.shutdown_all();
        }
    }

    /// 当前是否处于客户端锁屏态。
    #[must_use]
    pub fn is_client_locked(&self) -> bool {
        self.client_locked.load(Ordering::Acquire)
    }

    /// 同步所有代理悬浮栏静音图标状态。
    pub fn set_audio_muted(&self, muted: bool) {
        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.audio_muted = muted;
        }
        self.ipc
            .broadcast_control(&ParentToProxyControl::SetAudioMuted { muted });
    }

    /// 同步所有代理调试 HUD 显隐状态。
    pub fn set_debug_hud(&self, enabled: bool) {
        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.debug_hud = enabled;
        }
        self.ipc
            .broadcast_control(&ParentToProxyControl::SetDebugHud { enabled });
    }

    /// 广播底层会话重连横幅状态至全部活跃代理进程。
    pub fn set_reconnecting(&self, active: bool, attempt: u32, max_attempts: u32) {
        self.ipc
            .broadcast_control(&ParentToProxyControl::SetReconnecting {
                active,
                attempt,
                max_attempts,
            });
    }

    pub(crate) fn update_cached_security_state(&self, security: ProxySecurityState) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.security_state = security;
    }

    /// 广播被控端主机锁屏提示横幅状态至全部活跃代理进程。
    pub fn set_host_screen_locked(&self, locked: bool) {
        self.ipc
            .broadcast_control(&ParentToProxyControl::SetHostScreenLocked { locked });
    }

    /// 标记某个应用为用户主动发起打开（仅允许该应用首次出现于拓扑时执行一次 `activate_and_focus`，
    /// 避免后台新拓扑窗口无条件反复抢夺前台焦点）。
    pub fn mark_user_initiated_open(&self, app_id: &str) {
        let trimmed = app_id.trim();
        if trimmed.is_empty() {
            return;
        }
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner
            .pending_user_open_apps
            .retain(|_, ts| ts.elapsed() < Duration::from_secs(15));
        inner
            .pending_user_open_apps
            .insert(trimmed.to_string(), Instant::now());
    }

    /// 设置当前远端设备展示名（非空时代理应用名在 Dock / `Cmd+Tab` 渲染为 `"<AppName> · <DeviceName>"`）。
    pub fn set_remote_device_name(&self, device_name: Option<String>) {
        let normalized = device_name
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.remote_device_name = normalized;
    }

    /// 返回当前已设置的远端设备展示名。
    #[must_use]
    pub fn remote_device_name(&self) -> Option<String> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.remote_device_name.clone()
    }

    /// 预先登记远端应用的本地化展示名称与静态 PNG 图标（有界缓存上限 128 条）。
    pub fn register_app_metadata(&self, app_id: &str, display_name: &str, icon_png: Option<&[u8]>) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !inner.metadata_by_app.contains_key(app_id)
            && inner.metadata_by_app.len() >= MAX_APP_METADATA_ENTRIES
        {
            // 优先淘汰最旧的非活跃应用元数据，确保当前活跃代理的元数据不被挤出。
            let evict_idx = inner
                .metadata_order
                .iter()
                .position(|k| !inner.proxies.contains_key(k))
                .or(Some(0));
            if let Some(idx) = evict_idx {
                if let Some(evicted) = inner.metadata_order.remove(idx) {
                    inner.metadata_by_app.remove(&evicted);
                }
            }
        }
        let is_new = !inner.metadata_by_app.contains_key(app_id);
        if is_new {
            inner.metadata_order.push_back(app_id.to_string());
        }
        let entry = inner
            .metadata_by_app
            .entry(app_id.to_string())
            .or_insert_with(|| AppMetadata {
                display_name: display_name.to_string(),
                icon_png: None,
            });
        if !display_name.is_empty() {
            entry.display_name = display_name.to_string();
        }
        if let Some(bytes) = icon_png {
            entry.icon_png = Some(bytes.to_vec());
        }
    }

    /// 返回当前已缓存的远端应用元数据条目数（供测试校验上限与清理）。
    #[must_use]
    pub fn metadata_cache_len(&self) -> usize {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.metadata_by_app.len()
    }

    /// 巡检并回收所有「尚未完成 `Hello` 握手且进程已退出（`try_wait`）或超过默认 8s 挂起」的代理槽位。
    pub fn reap_dead_or_hung_proxies(&self) -> usize {
        self.reap_dead_or_hung_proxies_with_timeout(PRE_HELLO_HANDSHAKE_TIMEOUT)
    }

    /// 可配置预握手超时阈值的僵尸/挂起代理巡检回收（供单测确定性验证）。
    pub fn reap_dead_or_hung_proxies_with_timeout(&self, pre_hello_timeout: Duration) -> usize {
        let evicted: Vec<ActiveProxyEntry> = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let mut dead_keys = Vec::new();
            for (key, entry) in &mut inner.proxies {
                if self.ipc.child_pid(key).is_some() {
                    continue;
                }
                let exited_before_hello = entry
                    .child
                    .as_mut()
                    .is_some_and(|c| matches!(c.try_wait(), Ok(Some(_))));
                let hung_before_hello = entry.spawned_at.elapsed() > pre_hello_timeout;
                if exited_before_hello || hung_before_hello {
                    dead_keys.push(key.clone());
                }
            }
            let mut out = Vec::with_capacity(dead_keys.len());
            for key in dead_keys {
                if let Some(entry) = inner.proxies.remove(&key) {
                    for wid in &entry.window_ids {
                        inner.window_to_app.remove(wid);
                        self.ipc.unbind_window_route(*wid);
                    }
                    self.ipc
                        .revoke_expected_child(&entry.app_key, entry.generation);
                    self.ipc.clear_app_routes_if_absent(&entry.app_key);
                    out.push(entry);
                }
            }
            out
        };
        let count = evicted.len();
        for entry in evicted {
            let slot = entry.slot;
            self.teardown_proxy_entry(entry);
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.used_slots[slot] = false;
        }
        count
    }

    /// 零主线程视频快路径入口：直接按流路由转发给对应子进程独立写线程。
    pub fn forward_video_frame_fast(&self, frame: WindowEncodedFrame) -> bool {
        self.ipc.forward_window_frame_fast(frame)
    }

    /// 处理核心会话推送的全量拓扑快照：串行化执行、巡检预握手僵死代理、按固定槽位拉起/复用代理、
    /// 同步窗口增删改并拆除空代理；单应用非致命错误（`SlotsExhausted` / `Io`）绝不阻断 Step 2 既有代理更新。
    pub fn handle_topology_update(
        &self,
        revision: u64,
        windows: &[WindowTopologyItem],
    ) -> Result<(), DockProxyError> {
        // 严格串行化拓扑更新，杜绝并发双开同 `app_key`、双占槽位与槽位目录竞争删除。
        let _topo_guard = self.topology_lock.lock().unwrap_or_else(|e| e.into_inner());
        if self.client_locked.load(Ordering::Acquire) {
            return Err(DockProxyError::ClientLocked);
        }
        let topo_session_epoch = self.session_epoch.load(Ordering::Acquire);

        // 先回收预握手阶段已退出或超时挂起（>8s）的僵尸/僵死代理，释放槽位与路由。
        let mut list_changed = self.reap_dead_or_hung_proxies() > 0;

        // 按 app_id 分组当前可见/活跃窗口。
        let mut grouped: HashMap<String, Vec<&WindowTopologyItem>> = HashMap::new();
        for item in windows {
            if matches!(
                item.state,
                WindowTopologyState::Normal | WindowTopologyState::Minimized
            ) {
                grouped.entry(item.app_id.clone()).or_default().push(item);
            }
        }

        // 0. 先摘除已无任何窗口的旧应用；保持其 `used_slots[slot] = true` 直至 `kill+wait+remove_dir_all`
        // 彻底完成后再归还槽位，避免并发复用槽位时误删新 wrapper。
        let disappeared_entries: Vec<ActiveProxyEntry> = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let gone_keys: Vec<String> = inner
                .proxies
                .keys()
                .filter(|k| !grouped.contains_key(*k))
                .cloned()
                .collect();
            let mut out = Vec::with_capacity(gone_keys.len());
            for key in gone_keys {
                if let Some(entry) = inner.proxies.remove(&key) {
                    for wid in &entry.window_ids {
                        inner.window_to_app.remove(wid);
                        self.ipc.unbind_window_route(*wid);
                    }
                    self.ipc
                        .revoke_expected_child(&entry.app_key, entry.generation);
                    out.push(entry);
                    list_changed = true;
                }
            }
            out
        };
        for entry in disappeared_entries {
            let slot = entry.slot;
            self.teardown_proxy_entry(entry);
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.used_slots[slot] = false;
        }

        if self.session_epoch.load(Ordering::Acquire) != topo_session_epoch {
            return Ok(());
        }

        // 检查磁盘可执行文件是否已被自更新替换（仅在需要拉起新代理时校验，持锁外完成 I/O）。
        let new_apps: Vec<String> = {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            grouped
                .keys()
                .filter(|k| !inner.proxies.contains_key(*k))
                .cloned()
                .collect()
        };
        if !new_apps.is_empty() {
            if let Err(err) = self.verify_exe_not_updated() {
                if list_changed {
                    self.sink.on_proxy_list_changed(self.active_app_ids());
                }
                return Err(err);
            }
        }

        // 1. 为新出现的应用逐个预留槽位，并在 `inner` 锁外完成 PNG 合成、wrapper 写盘与 `posix_spawn`，
        //    重加锁前/后校验 `client_locked`、`session_epoch` 与 `!contains_key`。
        //    Proxy P1-8：非致命单应用错误（`SlotsExhausted` / `Io`）记录后继续处理其余应用与 Step 2。
        let mut apps_to_activate: Vec<String> = Vec::new();
        let mut first_non_fatal_err: Option<DockProxyError> = None;
        for app_key in &new_apps {
            let (slot, display_name, remote_icon, remote_device_name) = {
                let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                if self.client_locked.load(Ordering::Acquire) {
                    drop(inner);
                    if list_changed {
                        self.sink.on_proxy_list_changed(self.active_app_ids());
                    }
                    return Err(DockProxyError::ClientLocked);
                }
                if self.session_epoch.load(Ordering::Acquire) != topo_session_epoch {
                    return Ok(());
                }
                if inner.proxies.contains_key(app_key) {
                    continue;
                }
                let Some(slot) = inner.used_slots.iter().position(|&used| !used) else {
                    first_non_fatal_err.get_or_insert(DockProxyError::SlotsExhausted);
                    continue;
                };
                inner.used_slots[slot] = true;
                let (display_name, remote_icon) = inner
                    .metadata_by_app
                    .get(app_key)
                    .map(|m| (m.display_name.clone(), m.icon_png.clone()))
                    .unwrap_or_else(|| {
                        let fallback = grouped
                            .get(app_key)
                            .and_then(|v| v.first())
                            .map(|w| w.title.clone())
                            .filter(|t| !t.is_empty())
                            .unwrap_or_else(|| app_key.clone());
                        (fallback, None)
                    });
                let device_name = inner.remote_device_name.clone();
                (slot, display_name, remote_icon, device_name)
            };

            let build_res = (|| -> Result<(BuiltProxyWrapper, u64, Option<Child>, Option<u32>), DockProxyError> {
                let composited = composite_dock_icon_png(
                    remote_icon.as_deref(),
                    self.config.brand_icon_png.as_deref(),
                )
                .map_err(DockProxyError::Io)?;
                let current_exe = std::env::current_exe()
                    .map_err(|e| DockProxyError::Io(format!("current_exe: {e}")))?;
                let wrapper = build_proxy_app_wrapper(
                    &self.config.cache_root,
                    slot,
                    &display_name,
                    remote_device_name.as_deref(),
                    &current_exe,
                    &composited,
                )
                .map_err(|e| DockProxyError::Io(format!("build wrapper: {e}")))?;
                if self.client_locked.load(Ordering::Acquire) {
                    let _ = std::fs::remove_dir_all(&wrapper.slot_dir);
                    return Err(DockProxyError::ClientLocked);
                }
                let generation = self.next_generation.fetch_add(1, Ordering::AcqRel);
                let bundle_title =
                    format_proxy_bundle_display_name(&display_name, remote_device_name.as_deref());
                let (child, child_pid) = if self.config.spawn_processes {
                    let auth_token = generate_auth_token();
                    self.ipc
                        .prepare_expected_child(app_key, generation, auth_token.clone());
                    let spawned = match self.spawn_proxy_process(
                        &wrapper,
                        app_key,
                        &bundle_title,
                        generation,
                        &auth_token,
                    ) {
                        Ok(c) => c,
                        Err(e) => {
                            self.ipc.revoke_expected_child(app_key, generation);
                            let _ = std::fs::remove_dir_all(&wrapper.slot_dir);
                            return Err(e);
                        }
                    };
                    let pid = spawned.id();
                    self.ipc.confirm_expected_child_pid(app_key, generation, pid);
                    (Some(spawned), Some(pid))
                } else {
                    (None, None)
                };
                Ok((wrapper, generation, child, child_pid))
            })();

            let (wrapper, generation, child, child_pid) = match build_res {
                Ok(v) => v,
                Err(err) => {
                    let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                    inner.used_slots[slot] = false;
                    drop(inner);
                    if matches!(
                        err,
                        DockProxyError::ClientLocked
                            | DockProxyError::BinaryUpdatedRestartRequired { .. }
                    ) {
                        if list_changed {
                            self.sink.on_proxy_list_changed(self.active_app_ids());
                        }
                        return Err(err);
                    }
                    first_non_fatal_err.get_or_insert(err);
                    continue;
                }
            };

            let mut entry = ActiveProxyEntry {
                app_key: app_key.clone(),
                slot,
                generation,
                spawned_at: Instant::now(),
                wrapper,
                child,
                child_pid,
                window_ids: HashSet::new(),
                allow_first_window_activate: false,
            };

            let (aborted_entry, epoch_changed, is_user_open) = {
                let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                let epoch_changed =
                    self.session_epoch.load(Ordering::Acquire) != topo_session_epoch;
                if self.client_locked.load(Ordering::Acquire)
                    || epoch_changed
                    || inner.proxies.contains_key(app_key)
                {
                    (Some(entry), epoch_changed, false)
                } else {
                    let is_user_open = inner
                        .pending_user_open_apps
                        .remove(app_key)
                        .is_some_and(|ts| ts.elapsed() < Duration::from_secs(15));
                    entry.allow_first_window_activate = is_user_open;
                    inner.proxies.insert(app_key.clone(), entry);
                    list_changed = true;
                    // 向冷启动 PendingBuffer 压入初始状态。
                    self.ipc.send_control(
                        app_key,
                        &ParentToProxyControl::SyncInitialState {
                            watch_only: self.watch_only.load(Ordering::Acquire),
                            audio_muted: inner.audio_muted,
                            debug_hud: inner.debug_hud,
                            security: inner.security_state.clone(),
                        },
                    );
                    (None, false, is_user_open)
                }
            };

            if let Some(aborted) = aborted_entry {
                self.teardown_proxy_entry(aborted);
                let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                inner.used_slots[slot] = false;
                drop(inner);
                if self.client_locked.load(Ordering::Acquire) {
                    if list_changed {
                        self.sink.on_proxy_list_changed(self.active_app_ids());
                    }
                    return Err(DockProxyError::ClientLocked);
                }
                if epoch_changed {
                    return Ok(());
                }
            } else if is_user_open && !apps_to_activate.iter().any(|k| k == app_key) {
                apps_to_activate.push(app_key.clone());
            }
        }

        let mut active_ids_snapshot = Vec::new();
        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if self.session_epoch.load(Ordering::Acquire) != topo_session_epoch {
                return Ok(());
            }
            inner.last_revision = revision;

            // 2. 更新每个活跃应用的窗口列表与视频路由，关闭消失的窗口。
            let existing_keys: Vec<String> = inner.proxies.keys().cloned().collect();
            for app_key in existing_keys {
                let desired_items = grouped.get(&app_key).cloned().unwrap_or_default();
                let desired_ids: HashSet<u32> = desired_items.iter().map(|w| w.window_id).collect();

                let prev_wids: HashSet<u32> = inner
                    .proxies
                    .get(&app_key)
                    .map(|entry| entry.window_ids.clone())
                    .unwrap_or_default();
                let removed_wids: Vec<u32> = prev_wids.difference(&desired_ids).copied().collect();

                for wid in removed_wids {
                    inner.window_to_app.remove(&wid);
                    self.ipc.unbind_window_route(wid);
                    self.ipc.send_control(
                        &app_key,
                        &ParentToProxyControl::CloseWindow { window_id: wid },
                    );
                }

                for (idx, item) in desired_items.iter().enumerate() {
                    let level = WindowLevelKind::from_spec(item.kind, item.is_overlay_preview);
                    let min_dim = if level == WindowLevelKind::Normal {
                        50
                    } else {
                        20
                    };
                    let scale = item.scale_factor_f32();
                    let phys_w = ((item.rel_w as f32) * scale).round().clamp(1.0, 65535.0) as u16;
                    let phys_h = ((item.rel_h as f32) * scale).round().clamp(1.0, 65535.0) as u16;
                    inner.window_to_app.insert(item.window_id, app_key.clone());
                    self.ipc.bind_window_route(
                        item.window_id,
                        item.stream_id,
                        &app_key,
                        (phys_w, phys_h),
                    );
                    let spec = ParentToProxyWindowSpec {
                        window_id: item.window_id,
                        stream_id: item.stream_id,
                        title: item.title.clone(),
                        kind: item.kind,
                        parent_window_id: item.parent_window_id,
                        rel_x: item.rel_x,
                        rel_y: item.rel_y,
                        width: item.rel_w.max(min_dim),
                        height: item.rel_h.max(min_dim),
                        scale_factor: item.scale_factor,
                        resizable: item.resizable,
                        is_overlay_preview: item.is_overlay_preview,
                        suggested_origin_x: 180.0 + (idx as f32) * 36.0,
                        suggested_origin_y: 180.0 + (idx as f32) * 28.0,
                        content_inset: item.content_inset,
                        minimized: item.state == WindowTopologyState::Minimized,
                        z_order: item.z_order,
                    };
                    self.ipc
                        .send_control(&app_key, &ParentToProxyControl::WindowTopologyItem { spec });
                }

                if let Some(entry) = inner.proxies.get_mut(&app_key) {
                    entry.window_ids = desired_ids;
                }
            }

            if list_changed {
                active_ids_snapshot = inner.proxies.keys().cloned().collect();
                active_ids_snapshot.sort();
            }
        }

        if list_changed {
            self.sink.on_proxy_list_changed(active_ids_snapshot);
        }
        // 在锁外触发新拉起代理或新增正常窗口的协同激活置前（macOS 14+ yieldActivation + 4 档重试）。
        for app_key in apps_to_activate {
            let _ = self.activate_and_focus(&app_key, None);
        }
        if let Some(err) = first_non_fatal_err {
            return Err(err);
        }
        Ok(())
    }

    /// 推送远端应用未读红点角标更新到对应代理进程。
    pub fn handle_badge_update(&self, app_id: &str, badge_label: Option<&str>) {
        let has_proxy = {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.proxies.contains_key(app_id)
        };
        if has_proxy {
            self.ipc.send_control(
                app_id,
                &ParentToProxyControl::UpdateBadge {
                    badge_label: badge_label
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string),
                },
            );
        }
    }

    /// 收到远端动态 Dock 图标（Helper/小程序）时合成品牌角标并实时下发代理进程更新 Dock 图标。
    pub fn handle_live_icon(&self, app_id: &str, png_base64: &str) {
        let Ok(composited) =
            composite_dock_icon_base64(Some(png_base64), self.config.brand_icon_png.as_deref())
        else {
            return;
        };
        let encoded_b64 = base64::engine::general_purpose::STANDARD.encode(&composited);
        let has_proxy = {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.proxies.contains_key(app_id)
        };
        if has_proxy {
            self.ipc.send_control(
                app_id,
                &ParentToProxyControl::UpdateIcon {
                    png_base64: encoded_b64,
                },
            );
        }
    }

    /// 路由核心层上报的双向文件拖放状态事件至对应代理进程（驱动 0ms 拖出与非激活进度 HUD）。
    pub fn handle_drop_event(&self, event: &WindowDropUpdateEvent) {
        match event {
            WindowDropUpdateEvent::InboundStarted {
                blob_id,
                window_id,
                filename,
                total_bytes,
                ..
            } => {
                if let Some(app_key) = self.app_key_for_window(*window_id) {
                    self.ipc.send_control(
                        &app_key,
                        &ParentToProxyControl::DragOutStarted {
                            blob_id: *blob_id,
                            window_id: *window_id,
                            filename: filename.clone(),
                            total_bytes: *total_bytes,
                        },
                    );
                }
            }
            WindowDropUpdateEvent::Progress {
                blob_id,
                transferred_bytes,
                total_bytes,
                ..
            } => {
                self.ipc
                    .broadcast_control(&ParentToProxyControl::DragOutProgress {
                        blob_id: *blob_id,
                        received_bytes: *transferred_bytes,
                        total_bytes: *total_bytes,
                    });
            }
            WindowDropUpdateEvent::InboundCompleted {
                blob_id,
                window_id,
                filename,
                total_bytes,
                temp_path,
                ..
            } => {
                let delivered = if let Some(app_key) = self.app_key_for_window(*window_id) {
                    self.ipc.send_control_checked(
                        &app_key,
                        &ParentToProxyControl::DragOutCompleted {
                            blob_id: *blob_id,
                            filename: filename.clone(),
                            file_path: temp_path.clone(),
                            total_bytes: *total_bytes,
                        },
                    )
                } else {
                    false
                };
                if !delivered {
                    remove_regular_file_only(Path::new(temp_path));
                }
            }
            WindowDropUpdateEvent::TransferFailed { blob_id, error } => {
                self.ipc
                    .broadcast_control(&ParentToProxyControl::DragOutFailed {
                        blob_id: *blob_id,
                        error: error.clone(),
                    });
            }
            WindowDropUpdateEvent::TransferCancelled { blob_id, reason } => {
                self.ipc
                    .broadcast_control(&ParentToProxyControl::DragOutFailed {
                        blob_id: *blob_id,
                        error: reason.clone(),
                    });
            }
            WindowDropUpdateEvent::OutboundCompleted { .. }
            | WindowDropUpdateEvent::TransferRejected { .. } => {}
        }
    }

    /// 激活并置前指定应用的代理窗口（macOS 14+ `yieldActivation` + `60/140/260/480ms` 四档重试）。
    pub fn activate_and_focus(&self, app_key: &str, window_id: Option<u32>) -> bool {
        let target_pid = {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let Some(entry) = inner.proxies.get(app_key) else {
                return false;
            };
            self.ipc.child_pid(app_key).or(entry.child_pid)
        };

        let my_epoch = self.activation_epoch.fetch_add(1, Ordering::AcqRel) + 1;

        self.ipc
            .send_control(app_key, &ParentToProxyControl::FocusWindows { window_id });

        let Some(pid) = target_pid else {
            return true;
        };
        let pid_i32 = pid as i32;
        activate_proxy_pid_once(pid_i32);

        let ipc_clone = Arc::clone(&self.ipc);
        let inner_clone = Arc::clone(&self.inner);
        let epoch_clone = Arc::clone(&self.activation_epoch);
        let key_owned = app_key.to_string();
        let _ = thread::Builder::new()
            .name("rc-dock-activate".to_string())
            .spawn(move || {
                let mut elapsed = 0u64;
                for &delay_ms in &ACTIVATE_RETRY_DELAYS_MS {
                    let delta = delay_ms.saturating_sub(elapsed);
                    elapsed = delay_ms;
                    thread::sleep(Duration::from_millis(delta));
                    if epoch_clone.load(Ordering::Acquire) != my_epoch {
                        break;
                    }
                    let still_tracked = {
                        let inner = inner_clone.lock().unwrap_or_else(|e| e.into_inner());
                        inner.proxies.contains_key(&key_owned)
                    };
                    if !still_tracked {
                        break;
                    }
                    // 严格校验存活同 PID 才激活与发送，杜绝向已拆除应用泄漏 `pending_by_app`。
                    if ipc_clone.child_pid(&key_owned) != Some(pid) {
                        continue;
                    }
                    if epoch_clone.load(Ordering::Acquire) != my_epoch {
                        break;
                    }
                    activate_proxy_pid_once(pid_i32);
                    let _ = ipc_clone.send_control_if_connected_pid(
                        &key_owned,
                        pid,
                        &ParentToProxyControl::FocusWindows { window_id },
                    );
                }
            });
        true
    }

    /// 会话结束时静默清理全部活跃代理与路由（供 `rc-ui` 会话结束/替换钩子调用，绝不触发 `on_proxy_list_changed`）。
    pub fn on_session_ended(&self) {
        let _ = self.shutdown_all_silent();
    }

    /// 立即终止全部活跃代理进程、关闭通道并清扫所有槽位临时 `.app` 目录，但不回调 `on_proxy_list_changed`。
    ///
    /// 返回 `true` 表示此前存在至少一个活跃代理并已完成清理（用于 `on_session_ended_terminal` /
    /// `on_session_replaced_for_new_connect` 等程序化收尾路径，避免误触发空闲会话自动断连）。
    pub fn shutdown_all_silent(&self) -> bool {
        self.session_epoch.fetch_add(1, Ordering::AcqRel);
        self.activation_epoch.fetch_add(1, Ordering::AcqRel);
        let entries: Vec<ActiveProxyEntry> = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.window_to_app.clear();
            inner.metadata_by_app.clear();
            inner.metadata_order.clear();
            inner.pending_user_open_apps.clear();
            inner.proxies.drain().map(|(_, e)| e).collect()
        };
        let had_any = !entries.is_empty();
        for entry in entries {
            let slot = entry.slot;
            self.teardown_proxy_entry(entry);
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.used_slots[slot] = false;
        }
        had_any
    }

    /// 立即终止全部活跃代理进程、关闭通道并清扫所有槽位临时 `.app` 目录。
    pub fn shutdown_all(&self) {
        if self.shutdown_all_silent() {
            self.sink.on_proxy_list_changed(Vec::new());
        }
    }

    fn app_key_for_window(&self, window_id: u32) -> Option<String> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.window_to_app.get(&window_id).cloned()
    }

    fn verify_exe_not_updated(&self) -> Result<(), DockProxyError> {
        // PERF-P1-4：生产路径优先比对 `(dev, ino, mtime, len)` 元信息指纹，仅当磁盘元信息变更时才全量重算 SHA-256。
        if self.config.exe_sha_provider.is_none() {
            if let Some(expected_stat) = self.startup_exe_stat {
                if current_exe_stat_fingerprint().ok() == Some(expected_stat) {
                    return Ok(());
                }
            }
        }
        let disk_sha = Self::sample_exe_sha(&self.config)
            .map_err(|e| DockProxyError::Io(format!("recheck current exe sha256: {e}")))?;
        if disk_sha != self.startup_exe_sha256 {
            return Err(DockProxyError::BinaryUpdatedRestartRequired {
                expected: self.startup_exe_sha256.clone(),
                actual: disk_sha,
            });
        }
        Ok(())
    }

    fn spawn_proxy_process(
        &self,
        wrapper: &BuiltProxyWrapper,
        app_key: &str,
        display_name: &str,
        generation: u64,
        auth_token: &str,
    ) -> Result<Child, DockProxyError> {
        // 红队 M-P0-1：严禁走 `open` / LaunchServices；强制 `Command::new(symlink)` 直接 `posix_spawn`！
        // SEC-P0-1：256-bit 随机令牌仅经环境变量 `RC_DOCK_PROXY_AUTH_TOKEN` 传递，绝不暴露于 `argv`。
        let mut cmd = Command::new(&wrapper.exec_symlink);
        cmd.arg("--dock-proxy")
            .arg("--socket")
            .arg(self.ipc.socket_path())
            .arg("--app-key")
            .arg(app_key)
            .arg("--app-name")
            .arg(display_name)
            .arg("--generation")
            .arg(generation.to_string())
            .arg("--parent-pid")
            .arg(std::process::id().to_string())
            .arg("--parent-sha256")
            .arg(&self.startup_exe_sha256)
            .arg("--wrapper-dir")
            .arg(&wrapper.slot_dir)
            .arg("--icon-path")
            .arg(&wrapper.icon_png_path)
            .env(RC_DOCK_PROXY_AUTH_TOKEN_ENV, auth_token)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        cmd.spawn()
            .map_err(|e| DockProxyError::Io(format!("spawn dock proxy: {e}")))
    }

    fn teardown_proxy_entry(&self, mut entry: ActiveProxyEntry) {
        self.ipc
            .terminate_and_remove_app_channel_for_generation(&entry.app_key, entry.generation);
        if let Some(mut child) = entry.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = std::fs::remove_dir_all(&entry.wrapper.slot_dir);
    }
}

impl Drop for DockProxyCoordinator {
    fn drop(&mut self) {
        self.shutdown_all();
        self.ipc.stop();
    }
}

/// 子进程异常退出或 `Cmd+Q` 断开 UDS 后按代次精确摘除代理、原子解绑路由、回收僵尸、清理槽位目录并通知 UI。
///
/// STAB-P0-10（防快速重拉竞态）：
/// - 在同一 `inner` 临界区内同步完成 `proxies.remove` + `unbind_window_route` + `clear_app_routes_if_absent`；
/// - 在 `reap_child_process` 之后重新加锁释放槽位，重新确认 `!inner.proxies.contains_key(app_key)`
///   并新鲜计算 `active_ids`，避免快速重拉时发出陈旧的 `on_proxy_closed_by_user` / `on_proxy_list_changed`。
fn handle_child_disconnected(
    inner_arc: &Arc<Mutex<CoordinatorInner>>,
    ipc_weak: &Arc<OnceLock<Weak<DockProxyIpcServer>>>,
    sink: &dyn DockProxyActionSink,
    app_key: &str,
    generation: u64,
) {
    let mut entry = {
        let mut inner = inner_arc.lock().unwrap_or_else(|e| e.into_inner());
        let matches = inner
            .proxies
            .get(app_key)
            .is_some_and(|e| e.generation == generation);
        if !matches {
            return;
        }
        let Some(entry) = inner.proxies.remove(app_key) else {
            return;
        };
        for wid in &entry.window_ids {
            inner.window_to_app.remove(wid);
        }
        if let Some(ipc) = ipc_weak.get().and_then(Weak::upgrade) {
            for wid in &entry.window_ids {
                ipc.unbind_window_route(*wid);
            }
            ipc.revoke_expected_child(&entry.app_key, entry.generation);
            ipc.clear_app_routes_if_absent(&entry.app_key);
        }
        entry
    };

    let slot = entry.slot;
    if let Some(child) = entry.child.take() {
        reap_child_process(child);
    }
    let _ = std::fs::remove_dir_all(&entry.wrapper.slot_dir);

    let (still_absent, active_ids) = {
        let mut inner = inner_arc.lock().unwrap_or_else(|e| e.into_inner());
        inner.used_slots[slot] = false;
        let still_absent = !inner.proxies.contains_key(&entry.app_key);
        let mut ids: Vec<String> = inner.proxies.keys().cloned().collect();
        ids.sort();
        (still_absent, ids)
    };
    if still_absent {
        sink.on_proxy_closed_by_user(&entry.app_key);
        sink.on_proxy_list_changed(active_ids);
    }
}
