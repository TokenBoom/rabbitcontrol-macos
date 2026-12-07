//! 控制端 `--dock-proxy` 多会话生命周期编排器（固定槽位 `slot0..15` + 动态 `.app` wrapper + 版本防撕裂）。
//!
//! 关键防线（红队 M-P0-1 / M-P0-2 / M-P0-3，参考 OpenUU `DockProxyManager.swift`）：
//! - 启动时清扫 `~/Library/Caches/RabbitControl/DockProxies/` 遗留目录；
//! - 严格使用有界固定槽位 Bundle ID `com.rabbitcontrol.dockproxy.slot0..15`；
//! - 写死 `Command::new(symlink)` 直接 `posix_spawn`，绝不走 `open`/LaunchServices；
//! - 拉起新代理前校验磁盘 `current_exe_sha256()` 仍等于启动期缓存 SHA，防自更新跨版本撕裂；
//! - 按 `(session_id, app_id)` 复合键彻底隔离多设备并发单应用代理、视频流路由与安全门禁。

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::process::Child;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use rc_client_core::display_ctrl::{DisplayControlMsg, WindowTopologyItem, WindowTopologyState};
use rc_session::{WindowEncodedFrame, WindowFrameSink};

use crate::icon_compositor::composite_dock_icon_png;
use crate::ipc::{
    generate_auth_token, resolve_socket_path, sweep_default_temp_artifacts, DockProxyIpcServer,
    IpcServerCallbacks, ParentToProxyControl, ParentToProxyWindowSpec, ProxySecurityState,
    ProxyToParentControl,
};
use crate::manager_session::{
    handle_child_disconnected, ActiveProxyEntry, AppMetadata, CoordinatorInner,
};
use crate::manager_wrapper::{
    activate_proxy_pid_once, current_exe_stat_fingerprint, dispatch_child_control_to_sink,
    ensure_private_cache_root, format_proxy_bundle_display_name, ExeStatFingerprint,
};
use crate::proxy_window::WindowLevelKind;

pub use crate::manager_session::{decode_proxy_key, encode_proxy_key, DEFAULT_SESSION_ID};
pub use crate::manager_wrapper::{
    build_proxy_app_wrapper, compute_file_sha256, current_exe_sha256,
    default_dock_proxies_cache_root, file_stat_fingerprint, sanitize_app_title, slot_bundle_id,
    sweep_stale_cache_dir, BuiltProxyWrapper, DockProxyActionSink, DockProxyConfig, DockProxyError,
    ExeShaProvider, NoopActionSink, ACTIVATE_RETRY_DELAYS_MS, MAX_DOCK_PROXY_SLOTS,
    PROXY_EXEC_NAME,
};

/// 单会话内 `metadata_by_app` 缓存上限，防止长会话或频繁切换远端应用导致无界内存增长。
pub const MAX_APP_METADATA_ENTRIES: usize = 128;

/// 代理子进程启动后未完成 `Hello` 握手的超时上限（超时则判定挂起并回收槽位与路由）。
pub const PRE_HELLO_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(8);

type TopologyUpdateLockedResult = (
    Result<(), DockProxyError>,
    Vec<u64>,
    Vec<String>,
    Vec<(u64, u8)>,
);

/// 控制端多设备多应用 Dock 代理总协调器（线程安全，供 `rc-ui` 主状态与多路并发会话共享持有）。
pub struct DockProxyCoordinator {
    pub(crate) config: DockProxyConfig,
    pub(crate) startup_exe_sha256: String,
    pub(crate) startup_exe_stat: Option<ExeStatFingerprint>,
    pub(crate) client_locked: Arc<AtomicBool>,
    pub(crate) watch_only: Arc<AtomicBool>,
    pub(crate) next_generation: AtomicU64,
    pub(crate) next_session_epoch: AtomicU64,
    pub(crate) shutdown_epoch: AtomicU64,
    pub(crate) activation_epoch: Arc<AtomicU64>,
    pub(crate) ipc: Arc<DockProxyIpcServer>,
    pub(crate) sink: Arc<dyn DockProxyActionSink>,
    pub(crate) inner: Arc<Mutex<CoordinatorInner>>,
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

        let inner_for_conn = Arc::clone(&inner);
        let sink_for_ctrl = Arc::clone(&sink);
        let inner_for_ctrl = Arc::clone(&inner);
        let ipc_for_ctrl = Arc::clone(&ipc_weak_holder);
        let inner_for_disc = Arc::clone(&inner);
        let sink_for_disc = Arc::clone(&sink);
        let ipc_for_disc = Arc::clone(&ipc_weak_holder);
        let sink_for_broken = Arc::clone(&sink);
        let callbacks = IpcServerCallbacks {
            on_child_connected: Some(Arc::new(move |app_key, pid| {
                let mut inner = inner_for_conn.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(entry) = inner.proxies.get_mut(app_key) {
                    entry.ever_connected = true;
                    entry.child_pid = Some(pid);
                }
            })),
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
            on_video_chain_broken: None,
            on_session_video_chain_broken: Some(Arc::new(move |sid, _window_id, stream_id| {
                if stream_id != 0 {
                    sink_for_broken.send_window_ctrl_for_session(
                        sid,
                        DisplayControlMsg::WindowRequestIdr {
                            stream_id,
                            reason: 0,
                        },
                    );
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
            next_session_epoch: AtomicU64::new(1),
            shutdown_epoch: AtomicU64::new(0),
            activation_epoch: Arc::new(AtomicU64::new(0)),
            ipc,
            sink,
            inner,
        })
    }

    pub(crate) fn sample_exe_sha(config: &DockProxyConfig) -> std::io::Result<String> {
        if let Some(provider) = &config.exe_sha_provider {
            provider()
        } else {
            current_exe_sha256()
        }
    }

    /// 构造默认单会话视频快路径回调（单会话兼容入口）。
    #[must_use]
    pub fn make_window_frame_sink(coordinator: Arc<Self>) -> WindowFrameSink {
        Self::make_window_frame_sink_for_session(coordinator, DEFAULT_SESSION_ID)
    }

    /// 构造绑定指定 `session_id` 的零主线程视频快路径回调（供 `SessionHandle::set_window_frame_sink`）。
    #[must_use]
    pub fn make_window_frame_sink_for_session(
        coordinator: Arc<Self>,
        session_id: u64,
    ) -> WindowFrameSink {
        Arc::new(move |frame: WindowEncodedFrame| {
            let _ = coordinator.forward_video_frame_fast_for_session(session_id, frame);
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

    /// 当前是否存在至少一个活跃的单应用 Dock 代理（任意会话）。
    #[must_use]
    pub fn has_active_proxies(&self) -> bool {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        !inner.proxies.is_empty()
    }

    /// 指定会话是否存在至少一个活跃的单应用 Dock 代理。
    #[must_use]
    pub fn has_active_proxies_for_session(&self, session_id: u64) -> bool {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.proxies.values().any(|e| e.session_id == session_id)
    }

    /// 返回默认单会话当前全部活跃代理对应的 `app_id` 列表（按字典序稳定排序）。
    #[must_use]
    pub fn active_app_ids(&self) -> Vec<String> {
        self.active_app_ids_for_session(DEFAULT_SESSION_ID)
    }

    /// 返回指定会话当前全部活跃代理对应的原始 `app_id` 列表（按字典序稳定排序）。
    #[must_use]
    pub fn active_app_ids_for_session(&self, session_id: u64) -> Vec<String> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.active_raw_app_ids_for_session(session_id)
    }

    /// 查询默认单会话某应用当前分配到的槽位编号与 `.app` wrapper 路径。
    #[must_use]
    pub fn proxy_wrapper_info(&self, app_key: &str) -> Option<(usize, BuiltProxyWrapper)> {
        self.proxy_wrapper_info_for_session(DEFAULT_SESSION_ID, app_key)
    }

    /// 查询指定会话某应用当前分配到的槽位编号与 `.app` wrapper 路径。
    #[must_use]
    pub fn proxy_wrapper_info_for_session(
        &self,
        session_id: u64,
        app_id: &str,
    ) -> Option<(usize, BuiltProxyWrapper)> {
        let key = encode_proxy_key(session_id, app_id);
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner
            .proxies
            .get(&key)
            .filter(|e| e.session_id == session_id)
            .map(|e| (e.slot, e.wrapper.clone()))
    }

    /// 切换默认单会话观看只读模式（单会话兼容入口）。
    pub fn set_watch_only(&self, watch_only: bool) {
        self.set_watch_only_for_session(DEFAULT_SESSION_ID, watch_only);
    }

    /// 切换指定会话的观看只读模式：在 `inner` 锁内原子同步更新协调器与 IPC 门禁，再向该会话活跃代理广播释键。
    pub fn set_watch_only_for_session(&self, session_id: u64, watch_only: bool) {
        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner
                .session_mut_with_epoch(session_id, &self.next_session_epoch, &self.ipc)
                .watch_only = watch_only;
            self.ipc.set_session_watch_only(session_id, watch_only);
        }
        self.ipc.broadcast_control_for_session(
            session_id,
            &ParentToProxyControl::SetWatchOnly {
                watch_only: watch_only || self.is_client_locked(),
            },
        );
    }

    /// 默认单会话当前是否处于观看只读模式。
    #[must_use]
    pub fn is_watch_only(&self) -> bool {
        self.is_watch_only_for_session(DEFAULT_SESSION_ID)
    }

    /// 指定会话当前是否处于观看只读模式。
    #[must_use]
    pub fn is_watch_only_for_session(&self, session_id: u64) -> bool {
        if session_id == DEFAULT_SESSION_ID {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            return inner
                .session(session_id)
                .map_or_else(|| self.watch_only.load(Ordering::Acquire), |s| s.watch_only);
        }
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.session(session_id).is_some_and(|s| s.watch_only)
    }

    pub(crate) fn snapshot_session_watch_only_states(&self) -> Vec<(u64, bool)> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut sids: HashSet<u64> = inner.sessions.keys().copied().collect();
        for entry in inner.proxies.values() {
            sids.insert(entry.session_id);
        }
        sids.into_iter()
            .map(|sid| {
                let w = inner.session(sid).is_some_and(|s| s.watch_only)
                    || (sid == DEFAULT_SESSION_ID && self.watch_only.load(Ordering::Acquire));
                (sid, w)
            })
            .collect()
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

    /// 同步默认单会话代理悬浮栏静音图标状态。
    pub fn set_audio_muted(&self, muted: bool) {
        self.set_audio_muted_for_session(DEFAULT_SESSION_ID, muted);
    }

    /// 同步指定会话的代理悬浮栏静音图标状态。
    pub fn set_audio_muted_for_session(&self, session_id: u64, muted: bool) {
        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner
                .session_mut_with_epoch(session_id, &self.next_session_epoch, &self.ipc)
                .audio_muted = muted;
        }
        self.ipc.broadcast_control_for_session(
            session_id,
            &ParentToProxyControl::SetAudioMuted { muted },
        );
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

    /// 广播默认单会话重连横幅状态至其活跃代理进程。
    pub fn set_reconnecting(&self, active: bool, attempt: u32, max_attempts: u32) {
        self.set_reconnecting_for_session(DEFAULT_SESSION_ID, active, attempt, max_attempts);
    }

    /// 广播指定会话重连横幅状态至该会话的活跃代理进程。
    pub fn set_reconnecting_for_session(
        &self,
        session_id: u64,
        active: bool,
        attempt: u32,
        max_attempts: u32,
    ) {
        self.ipc.broadcast_control_for_session(
            session_id,
            &ParentToProxyControl::SetReconnecting {
                active,
                attempt,
                max_attempts,
            },
        );
    }

    pub(crate) fn update_cached_security_state_for_session(
        &self,
        session_id: u64,
        security: ProxySecurityState,
    ) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner
            .session_mut_with_epoch(session_id, &self.next_session_epoch, &self.ipc)
            .security_state = security;
    }

    /// 广播默认单会话被控端主机锁屏提示横幅状态。
    pub fn set_host_screen_locked(&self, locked: bool) {
        self.set_host_screen_locked_for_session(DEFAULT_SESSION_ID, locked);
    }

    /// 广播指定会话被控端主机锁屏提示横幅状态。
    pub fn set_host_screen_locked_for_session(&self, session_id: u64, locked: bool) {
        self.ipc.broadcast_control_for_session(
            session_id,
            &ParentToProxyControl::SetHostScreenLocked { locked },
        );
    }

    /// 标记默认单会话某个应用为用户主动发起打开。
    pub fn mark_user_initiated_open(&self, app_id: &str) {
        self.mark_user_initiated_open_for_session(DEFAULT_SESSION_ID, app_id);
    }

    /// 标记指定会话的某个应用为用户主动发起打开（仅允许该应用首次出现于拓扑时执行一次 `activate_and_focus`）。
    pub fn mark_user_initiated_open_for_session(&self, session_id: u64, app_id: &str) {
        let trimmed = app_id.trim();
        if trimmed.is_empty() {
            return;
        }
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let sess = inner.session_mut_with_epoch(session_id, &self.next_session_epoch, &self.ipc);
        sess.pending_user_open_apps
            .retain(|_, ts| ts.elapsed() < Duration::from_secs(15));
        sess.pending_user_open_apps
            .insert(trimmed.to_string(), Instant::now());
    }

    /// 设置默认单会话远端设备展示名。
    pub fn set_remote_device_name(&self, device_name: Option<String>) {
        self.set_remote_device_name_for_session(DEFAULT_SESSION_ID, device_name);
    }

    /// 设置指定会话的远端设备展示名（非空时代理应用名渲染为 `"<AppName> · <DeviceName>"`）。
    pub fn set_remote_device_name_for_session(&self, session_id: u64, device_name: Option<String>) {
        let normalized = device_name
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner
            .session_mut_with_epoch(session_id, &self.next_session_epoch, &self.ipc)
            .remote_device_name = normalized;
    }

    /// 返回默认单会话已设置的远端设备展示名。
    #[must_use]
    pub fn remote_device_name(&self) -> Option<String> {
        self.remote_device_name_for_session(DEFAULT_SESSION_ID)
    }

    /// 返回指定会话已设置的远端设备展示名。
    #[must_use]
    pub fn remote_device_name_for_session(&self, session_id: u64) -> Option<String> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner
            .session(session_id)
            .and_then(|s| s.remote_device_name.clone())
    }

    /// 预先登记默认单会话远端应用的本地化展示名称与静态 PNG 图标。
    pub fn register_app_metadata(&self, app_id: &str, display_name: &str, icon_png: Option<&[u8]>) {
        self.register_app_metadata_for_session(DEFAULT_SESSION_ID, app_id, display_name, icon_png);
    }

    /// 预先登记指定会话远端应用的本地化展示名称与静态 PNG 图标（单会话有界缓存上限 128 条）。
    pub fn register_app_metadata_for_session(
        &self,
        session_id: u64,
        app_id: &str,
        display_name: &str,
        icon_png: Option<&[u8]>,
    ) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let active_raw_keys: HashSet<String> = inner
            .proxies
            .values()
            .filter(|e| e.session_id == session_id)
            .map(|e| e.raw_app_id.clone())
            .collect();
        let sess = inner.session_mut_with_epoch(session_id, &self.next_session_epoch, &self.ipc);
        if !sess.metadata_by_app.contains_key(app_id)
            && sess.metadata_by_app.len() >= MAX_APP_METADATA_ENTRIES
        {
            let evict_idx = sess
                .metadata_order
                .iter()
                .position(|k| !active_raw_keys.contains(k))
                .or(Some(0));
            if let Some(idx) = evict_idx {
                if let Some(evicted) = sess.metadata_order.remove(idx) {
                    sess.metadata_by_app.remove(&evicted);
                }
            }
        }
        let is_new = !sess.metadata_by_app.contains_key(app_id);
        if is_new {
            sess.metadata_order.push_back(app_id.to_string());
        }
        let entry = sess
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

    /// 返回默认单会话已缓存的远端应用元数据条目数。
    #[must_use]
    pub fn metadata_cache_len(&self) -> usize {
        self.metadata_cache_len_for_session(DEFAULT_SESSION_ID)
    }

    /// 返回指定会话已缓存的远端应用元数据条目数。
    #[must_use]
    pub fn metadata_cache_len_for_session(&self, session_id: u64) -> usize {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner
            .session(session_id)
            .map_or(0, |s| s.metadata_by_app.len())
    }

    /// 巡检并回收所有预握手僵死/退出代理槽位。
    pub fn reap_dead_or_hung_proxies(&self) -> usize {
        self.reap_dead_or_hung_proxies_with_timeout(PRE_HELLO_HANDSHAKE_TIMEOUT)
    }

    /// 可配置预握手超时阈值的僵尸/挂起代理巡检回收（供单测确定性验证）。
    pub fn reap_dead_or_hung_proxies_with_timeout(&self, pre_hello_timeout: Duration) -> usize {
        self.reap_dead_or_hung_proxies_affected(pre_hello_timeout).0
    }

    fn reap_dead_or_hung_proxies_affected(
        &self,
        pre_hello_timeout: Duration,
    ) -> (usize, HashSet<u64>) {
        let evicted: Vec<ActiveProxyEntry> = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let mut dead_keys = Vec::new();
            for (key, entry) in &mut inner.proxies {
                if entry.ever_connected || self.ipc.child_pid(key).is_some() {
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
                        inner.window_to_app.remove(&(entry.session_id, *wid));
                        self.ipc
                            .unbind_window_route_for_session(entry.session_id, *wid);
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
        let mut affected_sids = HashSet::new();
        for entry in evicted {
            affected_sids.insert(entry.session_id);
            let slot = entry.slot;
            self.teardown_proxy_entry(entry);
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.used_slots[slot] = false;
        }
        (count, affected_sids)
    }

    /// 零主线程视频快路径入口（单会话兼容入口）。
    pub fn forward_video_frame_fast(&self, frame: WindowEncodedFrame) -> bool {
        self.forward_video_frame_fast_for_session(DEFAULT_SESSION_ID, frame)
    }

    /// 按 `session_id` 的零主线程视频快路径入口：直接按 `(session_id, stream_id)` 路由转发给对应子进程写线程。
    pub fn forward_video_frame_fast_for_session(
        &self,
        session_id: u64,
        frame: WindowEncodedFrame,
    ) -> bool {
        self.ipc
            .forward_window_frame_fast_for_session(session_id, frame)
    }

    /// 处理默认单会话全量拓扑快照（单会话兼容入口）。
    pub fn handle_topology_update(
        &self,
        revision: u64,
        windows: &[WindowTopologyItem],
    ) -> Result<(), DockProxyError> {
        self.handle_topology_update_for_session(DEFAULT_SESSION_ID, revision, windows)
    }

    /// 处理指定会话推送的全量拓扑快照：按每会话独立锁串行化（绝不阻塞其他设备）、
    /// 彻底隔离不同 `session_id` 的代理与窗口路由，且严格在释放拓扑锁后再回调 `sink`（杜绝 ABBA 死锁）。
    pub fn handle_topology_update_for_session(
        &self,
        session_id: u64,
        revision: u64,
        windows: &[WindowTopologyItem],
    ) -> Result<(), DockProxyError> {
        let _ = revision;
        let session_topo_lock = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.session_topo_lock(session_id)
        };
        let topo_guard = session_topo_lock.lock().unwrap_or_else(|e| e.into_inner());
        let (result, notify_sids, apps_to_activate, broken_idr_reqs) =
            self.handle_topology_update_locked(session_id, windows);
        drop(topo_guard);

        for (sid, stream_id) in broken_idr_reqs {
            self.sink.send_window_ctrl_for_session(
                sid,
                DisplayControlMsg::WindowRequestIdr {
                    stream_id,
                    reason: 0,
                },
            );
        }
        for sid in notify_sids {
            self.sink
                .on_proxy_list_changed_for_session(sid, self.active_app_ids_for_session(sid));
        }
        for raw_app_id in apps_to_activate {
            let _ = self.activate_and_focus_for_session(session_id, &raw_app_id, None);
        }
        result
    }

    fn handle_topology_update_locked(
        &self,
        session_id: u64,
        windows: &[WindowTopologyItem],
    ) -> TopologyUpdateLockedResult {
        let mut notify_sids: Vec<u64> = Vec::new();
        let mut broken_idr_reqs: Vec<(u64, u8)> = Vec::new();
        let push_notify = |list: &mut Vec<u64>, sid: u64| {
            if !list.contains(&sid) {
                list.push(sid);
            }
        };

        if self.client_locked.load(Ordering::Acquire) {
            return (
                Err(DockProxyError::ClientLocked),
                notify_sids,
                Vec::new(),
                Vec::new(),
            );
        }
        let topo_shutdown_epoch = self.shutdown_epoch.load(Ordering::Acquire);
        let topo_session_epoch = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner
                .session_mut_with_epoch(session_id, &self.next_session_epoch, &self.ipc)
                .session_epoch
        };

        let (_, reaped_sids) = self.reap_dead_or_hung_proxies_affected(PRE_HELLO_HANDSHAKE_TIMEOUT);
        let mut list_changed = false;
        for sid in reaped_sids {
            if sid == session_id {
                list_changed = true;
            } else {
                push_notify(&mut notify_sids, sid);
            }
        }

        // 按原始 app_id 分组当前会话的可见/活跃窗口（过滤空 app_id 及默认单会话下伪造 `sN:` 前缀防跨会话键碰撞）。
        let mut grouped: HashMap<String, Vec<&WindowTopologyItem>> = HashMap::new();
        for item in windows {
            if !matches!(
                item.state,
                WindowTopologyState::Normal | WindowTopologyState::Minimized
            ) {
                continue;
            }
            if item.app_id.trim().is_empty() {
                continue;
            }
            if session_id == DEFAULT_SESSION_ID
                && decode_proxy_key(&item.app_id).0 != DEFAULT_SESSION_ID
            {
                continue;
            }
            grouped.entry(item.app_id.clone()).or_default().push(item);
        }

        // 0. 仅摘除当前 `session_id` 下已无任何窗口的旧应用，绝不触碰其他会话的代理。
        let disappeared_entries: Vec<ActiveProxyEntry> = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let gone_keys: Vec<String> = inner
                .proxies
                .iter()
                .filter(|(_, e)| e.session_id == session_id && !grouped.contains_key(&e.raw_app_id))
                .map(|(k, _)| k.clone())
                .collect();
            let mut out = Vec::with_capacity(gone_keys.len());
            for key in gone_keys {
                if let Some(entry) = inner.proxies.remove(&key) {
                    for wid in &entry.window_ids {
                        inner.window_to_app.remove(&(session_id, *wid));
                        self.ipc.unbind_window_route_for_session(session_id, *wid);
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

        if self.is_topo_epoch_stale(session_id, topo_shutdown_epoch, topo_session_epoch) {
            if list_changed {
                push_notify(&mut notify_sids, session_id);
            }
            return (Ok(()), notify_sids, Vec::new(), Vec::new());
        }

        // 仅检查当前会话尚未创建代理的新应用。
        let new_raw_apps: Vec<String> = {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            grouped
                .keys()
                .filter(|raw| {
                    !inner
                        .proxies
                        .contains_key(&encode_proxy_key(session_id, raw))
                })
                .cloned()
                .collect()
        };
        if !new_raw_apps.is_empty() {
            if let Err(err) = self.verify_exe_not_updated() {
                if list_changed {
                    push_notify(&mut notify_sids, session_id);
                }
                return (Err(err), notify_sids, Vec::new(), Vec::new());
            }
        }

        // 1. 为新出现的应用逐个预留槽位并在锁外完成 PNG 合成、wrapper 写盘与 `posix_spawn`。
        let mut apps_to_activate: Vec<String> = Vec::new();
        let mut first_non_fatal_err: Option<DockProxyError> = None;
        for raw_app_id in &new_raw_apps {
            let proxy_key = encode_proxy_key(session_id, raw_app_id);
            let (slot, display_name, remote_icon, remote_device_name) = {
                let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                if self.client_locked.load(Ordering::Acquire) {
                    drop(inner);
                    if list_changed {
                        push_notify(&mut notify_sids, session_id);
                    }
                    return (
                        Err(DockProxyError::ClientLocked),
                        notify_sids,
                        Vec::new(),
                        Vec::new(),
                    );
                }
                if self.shutdown_epoch.load(Ordering::Acquire) != topo_shutdown_epoch
                    || inner
                        .session(session_id)
                        .map_or(u64::MAX, |s| s.session_epoch)
                        != topo_session_epoch
                {
                    drop(inner);
                    if list_changed {
                        push_notify(&mut notify_sids, session_id);
                    }
                    return (Ok(()), notify_sids, Vec::new(), Vec::new());
                }
                if inner.proxies.contains_key(&proxy_key) {
                    continue;
                }
                let Some(slot) = inner.used_slots.iter().position(|&used| !used) else {
                    first_non_fatal_err.get_or_insert(DockProxyError::SlotsExhausted);
                    continue;
                };
                inner.used_slots[slot] = true;
                let (display_name, remote_icon, device_name) = {
                    let sess = inner.session(session_id);
                    let meta = sess
                        .and_then(|s| s.metadata_by_app.get(raw_app_id))
                        .map(|m| (m.display_name.clone(), m.icon_png.clone()))
                        .unwrap_or_else(|| {
                            let fallback = grouped
                                .get(raw_app_id)
                                .and_then(|v| v.first())
                                .map(|w| w.title.clone())
                                .filter(|t| !t.is_empty())
                                .unwrap_or_else(|| raw_app_id.clone());
                            (fallback, None)
                        });
                    let dev = sess.and_then(|s| s.remote_device_name.clone());
                    (meta.0, meta.1, dev)
                };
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
                        .prepare_expected_child(&proxy_key, generation, auth_token.clone());
                    let spawned = match self.spawn_proxy_process(
                        &wrapper,
                        &proxy_key,
                        &bundle_title,
                        generation,
                        &auth_token,
                    ) {
                        Ok(c) => c,
                        Err(e) => {
                            self.ipc.revoke_expected_child(&proxy_key, generation);
                            let _ = std::fs::remove_dir_all(&wrapper.slot_dir);
                            return Err(e);
                        }
                    };
                    let pid = spawned.id();
                    self.ipc
                        .confirm_expected_child_pid(&proxy_key, generation, pid);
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
                            push_notify(&mut notify_sids, session_id);
                        }
                        return (Err(err), notify_sids, Vec::new(), Vec::new());
                    }
                    first_non_fatal_err.get_or_insert(err);
                    continue;
                }
            };

            let mut entry = ActiveProxyEntry {
                session_id,
                raw_app_id: raw_app_id.clone(),
                app_key: proxy_key.clone(),
                slot,
                generation,
                spawned_at: Instant::now(),
                ever_connected: false,
                wrapper,
                child,
                child_pid,
                window_ids: HashSet::new(),
                allow_first_window_activate: false,
            };

            let (aborted_entry, epoch_changed, is_user_open) = {
                let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                let epoch_changed = self.shutdown_epoch.load(Ordering::Acquire)
                    != topo_shutdown_epoch
                    || inner
                        .session(session_id)
                        .map_or(u64::MAX, |s| s.session_epoch)
                        != topo_session_epoch;
                if self.client_locked.load(Ordering::Acquire)
                    || epoch_changed
                    || inner.proxies.contains_key(&proxy_key)
                {
                    (Some(entry), epoch_changed, false)
                } else {
                    let debug_hud = inner.debug_hud;
                    let (is_user_open, watch_only, audio_muted, security) = {
                        let sess = inner.session_mut_with_epoch(
                            session_id,
                            &self.next_session_epoch,
                            &self.ipc,
                        );
                        let user_open = sess
                            .pending_user_open_apps
                            .remove(raw_app_id)
                            .is_some_and(|ts| ts.elapsed() < Duration::from_secs(15));
                        let w = sess.watch_only
                            || (session_id == DEFAULT_SESSION_ID
                                && self.watch_only.load(Ordering::Acquire));
                        (user_open, w, sess.audio_muted, sess.security_state.clone())
                    };
                    entry.allow_first_window_activate = is_user_open;
                    inner.proxies.insert(proxy_key.clone(), entry);
                    list_changed = true;
                    self.ipc.send_control(
                        &proxy_key,
                        &ParentToProxyControl::SyncInitialState {
                            watch_only,
                            audio_muted,
                            debug_hud,
                            security,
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
                        push_notify(&mut notify_sids, session_id);
                    }
                    return (
                        Err(DockProxyError::ClientLocked),
                        notify_sids,
                        Vec::new(),
                        Vec::new(),
                    );
                }
                if epoch_changed {
                    if list_changed {
                        push_notify(&mut notify_sids, session_id);
                    }
                    return (Ok(()), notify_sids, Vec::new(), Vec::new());
                }
            } else if is_user_open && !apps_to_activate.iter().any(|k| k == raw_app_id) {
                apps_to_activate.push(raw_app_id.clone());
            }
        }

        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if self.shutdown_epoch.load(Ordering::Acquire) != topo_shutdown_epoch
                || inner
                    .session(session_id)
                    .map_or(u64::MAX, |s| s.session_epoch)
                    != topo_session_epoch
            {
                drop(inner);
                if list_changed {
                    push_notify(&mut notify_sids, session_id);
                }
                return (Ok(()), notify_sids, Vec::new(), Vec::new());
            }

            // 2. 仅更新当前 `session_id` 下各活跃应用的窗口列表与视频路由。
            let existing_entries: Vec<(String, String)> = inner
                .proxies
                .iter()
                .filter(|(_, e)| e.session_id == session_id)
                .map(|(k, e)| (k.clone(), e.raw_app_id.clone()))
                .collect();
            for (proxy_key, raw_app_id) in existing_entries {
                let desired_items = grouped.get(&raw_app_id).cloned().unwrap_or_default();
                let desired_ids: HashSet<u32> = desired_items.iter().map(|w| w.window_id).collect();

                let prev_wids: HashSet<u32> = inner
                    .proxies
                    .get(&proxy_key)
                    .map(|entry| entry.window_ids.clone())
                    .unwrap_or_default();
                let removed_wids: Vec<u32> = prev_wids.difference(&desired_ids).copied().collect();

                for wid in removed_wids {
                    inner.window_to_app.remove(&(session_id, wid));
                    self.ipc.unbind_window_route_for_session(session_id, wid);
                    self.ipc.send_control(
                        &proxy_key,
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
                    inner
                        .window_to_app
                        .insert((session_id, item.window_id), proxy_key.clone());
                    if self.ipc.bind_window_route_for_session_no_cb(
                        session_id,
                        item.window_id,
                        item.stream_id,
                        &proxy_key,
                        (phys_w, phys_h),
                    ) && item.stream_id > 0
                        && !broken_idr_reqs.contains(&(session_id, item.stream_id))
                    {
                        broken_idr_reqs.push((session_id, item.stream_id));
                    }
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
                    self.ipc.send_control(
                        &proxy_key,
                        &ParentToProxyControl::WindowTopologyItem { spec },
                    );
                }

                if let Some(entry) = inner.proxies.get_mut(&proxy_key) {
                    entry.window_ids = desired_ids;
                }
            }
        }

        if list_changed {
            push_notify(&mut notify_sids, session_id);
        }
        let outcome = match first_non_fatal_err {
            Some(err) => Err(err),
            None => Ok(()),
        };
        (outcome, notify_sids, apps_to_activate, broken_idr_reqs)
    }

    fn is_topo_epoch_stale(
        &self,
        session_id: u64,
        topo_shutdown_epoch: u64,
        topo_session_epoch: u64,
    ) -> bool {
        if self.shutdown_epoch.load(Ordering::Acquire) != topo_shutdown_epoch {
            return true;
        }
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner
            .session(session_id)
            .map_or(u64::MAX, |s| s.session_epoch)
            != topo_session_epoch
    }
}

impl Drop for DockProxyCoordinator {
    fn drop(&mut self) {
        self.shutdown_all();
        self.ipc.stop();
    }
}
