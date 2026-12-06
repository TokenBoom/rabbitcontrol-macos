//! 控制端 `--dock-proxy` 生命周期编排器（固定槽位 `slot0..7` + 动态 `.app` wrapper + 版本防撕裂）。
//!
//! 关键防线（红队 M-P0-1 / M-P0-2 / M-P0-3，参考 OpenUU `DockProxyManager.swift`）：
//! - 启动时清扫 `~/Library/Caches/RabbitControl/DockProxies/` 遗留目录；
//! - 严格使用有界固定槽位 Bundle ID `com.rabbitcontrol.dockproxy.slot0..7`；
//! - 写死 `Command::new(symlink)` 直接 `posix_spawn`，绝不走 `open`/LaunchServices；
//! - 拉起新代理前校验磁盘 `current_exe_sha256()` 仍等于启动期缓存 SHA，防自更新跨版本撕裂。

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::thread;
use std::time::Duration;

use base64::Engine as _;
use rc_client_core::display_ctrl::{DisplayControlMsg, WindowTopologyItem, WindowTopologyState};
use rc_client_core::session_bridge::WindowDropUpdateEvent;
use rc_session::{WindowEncodedFrame, WindowFrameSink};

use crate::icon_compositor::{composite_dock_icon_base64, composite_dock_icon_png};
use crate::ipc::{
    resolve_socket_path, DockProxyIpcServer, IpcServerCallbacks, ParentToProxyControl,
    ParentToProxyWindowSpec, ProxyToParentControl,
};
use crate::manager_wrapper::{activate_proxy_pid_once, dispatch_child_control_to_sink};
use crate::proxy_window::WindowLevelKind;

pub use crate::manager_wrapper::{
    build_proxy_app_wrapper, compute_file_sha256, current_exe_sha256,
    default_dock_proxies_cache_root, sanitize_app_title, slot_bundle_id, sweep_stale_cache_dir,
    BuiltProxyWrapper, DockProxyActionSink, DockProxyConfig, DockProxyError, ExeShaProvider,
    NoopActionSink, ACTIVATE_RETRY_DELAYS_MS, MAX_DOCK_PROXY_SLOTS, PROXY_EXEC_NAME,
};

struct AppMetadata {
    display_name: String,
    icon_png: Option<Vec<u8>>,
}

struct ActiveProxyEntry {
    app_key: String,
    slot: usize,
    generation: u64,
    wrapper: BuiltProxyWrapper,
    child: Option<Child>,
    child_pid: Option<u32>,
    window_ids: HashSet<u32>,
}

struct CoordinatorInner {
    proxies: HashMap<String, ActiveProxyEntry>,
    used_slots: [bool; MAX_DOCK_PROXY_SLOTS],
    window_to_app: HashMap<u32, String>,
    metadata_by_app: HashMap<String, AppMetadata>,
    audio_muted: bool,
    debug_hud: bool,
    last_revision: u64,
}

impl Default for CoordinatorInner {
    fn default() -> Self {
        Self {
            proxies: HashMap::new(),
            used_slots: [false; MAX_DOCK_PROXY_SLOTS],
            window_to_app: HashMap::new(),
            metadata_by_app: HashMap::new(),
            audio_muted: false,
            debug_hud: false,
            last_revision: 0,
        }
    }
}

/// 控制端多应用 Dock 代理总协调器（线程安全，供 `rc-ui` 主状态与 7 处生命周期钩子共享持有）。
pub struct DockProxyCoordinator {
    config: DockProxyConfig,
    startup_exe_sha256: String,
    client_locked: Arc<AtomicBool>,
    watch_only: Arc<AtomicBool>,
    next_generation: AtomicU64,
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
        let _ = std::fs::create_dir_all(&config.cache_root);
        sweep_stale_cache_dir(&config.cache_root);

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
                    let pid_opt = ipc_for_ctrl
                        .get()
                        .and_then(Weak::upgrade)
                        .and_then(|ipc| ipc.child_pid(app_key))
                        .or_else(|| {
                            let inner = inner_for_ctrl.lock().unwrap_or_else(|e| e.into_inner());
                            inner.proxies.get(app_key).and_then(|e| e.child_pid)
                        });
                    if let Some(pid) = pid_opt {
                        activate_proxy_pid_once(pid as i32);
                    }
                }
                dispatch_child_control_to_sink(&*sink_for_ctrl, msg);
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
        let _ = ipc_weak_holder.set(Arc::downgrade(&ipc));

        Ok(Self {
            config,
            startup_exe_sha256,
            client_locked,
            watch_only,
            next_generation: AtomicU64::new(1),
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
            .broadcast_control(&ParentToProxyControl::SetWatchOnly { watch_only });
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

    /// 预先登记远端应用的本地化展示名称与静态 PNG 图标（来自 `WindowAppsList` / `WindowAppIcons`）。
    pub fn register_app_metadata(&self, app_id: &str, display_name: &str, icon_png: Option<&[u8]>) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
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

    /// 零主线程视频快路径入口：直接按流路由转发给对应子进程独立写线程。
    pub fn forward_video_frame_fast(&self, frame: WindowEncodedFrame) -> bool {
        self.ipc.forward_window_frame_fast(frame)
    }

    /// 处理核心会话推送的全量拓扑快照：串行化执行、按固定槽位拉起/复用代理、同步窗口增删改并拆除空代理。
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
        let mut list_changed = false;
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
        //    重加锁前/后双重校验 `client_locked` 与 `!contains_key`。
        let mut apps_to_activate: Vec<String> = Vec::new();
        for app_key in &new_apps {
            let (slot, display_name, remote_icon) = {
                let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                if self.client_locked.load(Ordering::Acquire) {
                    drop(inner);
                    if list_changed {
                        self.sink.on_proxy_list_changed(self.active_app_ids());
                    }
                    return Err(DockProxyError::ClientLocked);
                }
                if inner.proxies.contains_key(app_key) {
                    continue;
                }
                let Some(slot) = inner.used_slots.iter().position(|&used| !used) else {
                    drop(inner);
                    if list_changed {
                        self.sink.on_proxy_list_changed(self.active_app_ids());
                    }
                    return Err(DockProxyError::SlotsExhausted);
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
                (slot, display_name, remote_icon)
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
                    &current_exe,
                    &composited,
                )
                .map_err(|e| DockProxyError::Io(format!("build wrapper: {e}")))?;
                if self.client_locked.load(Ordering::Acquire) {
                    let _ = std::fs::remove_dir_all(&wrapper.slot_dir);
                    return Err(DockProxyError::ClientLocked);
                }
                let generation = self.next_generation.fetch_add(1, Ordering::AcqRel);
                let (child, child_pid) = if self.config.spawn_processes {
                    let spawned = match self.spawn_proxy_process(
                        &wrapper,
                        app_key,
                        &display_name,
                        generation,
                    ) {
                        Ok(c) => c,
                        Err(e) => {
                            let _ = std::fs::remove_dir_all(&wrapper.slot_dir);
                            return Err(e);
                        }
                    };
                    let pid = spawned.id();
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
                    if list_changed {
                        self.sink.on_proxy_list_changed(self.active_app_ids());
                    }
                    return Err(err);
                }
            };

            let entry = ActiveProxyEntry {
                app_key: app_key.clone(),
                slot,
                generation,
                wrapper,
                child,
                child_pid,
                window_ids: HashSet::new(),
            };

            let aborted_entry = {
                let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                if self.client_locked.load(Ordering::Acquire) || inner.proxies.contains_key(app_key)
                {
                    Some(entry)
                } else {
                    inner.proxies.insert(app_key.clone(), entry);
                    list_changed = true;
                    // 向冷启动 PendingBuffer 压入初始状态。
                    self.ipc.send_control(
                        app_key,
                        &ParentToProxyControl::SyncInitialState {
                            watch_only: self.watch_only.load(Ordering::Acquire),
                            audio_muted: inner.audio_muted,
                            debug_hud: inner.debug_hud,
                        },
                    );
                    None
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
            } else if !apps_to_activate.iter().any(|k| k == app_key) {
                apps_to_activate.push(app_key.clone());
            }
        }

        let mut active_ids_snapshot = Vec::new();
        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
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

                let mut added_normal_window = false;
                for (idx, item) in desired_items.iter().enumerate() {
                    if !prev_wids.contains(&item.window_id)
                        && WindowLevelKind::from_spec(item.kind, item.is_overlay_preview)
                            == WindowLevelKind::Normal
                    {
                        added_normal_window = true;
                    }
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
                        width: item.rel_w.max(50),
                        height: item.rel_h.max(50),
                        scale_factor: item.scale_factor,
                        resizable: item.resizable,
                        is_overlay_preview: item.is_overlay_preview,
                        suggested_origin_x: 180.0 + (idx as f32) * 36.0,
                        suggested_origin_y: 180.0 + (idx as f32) * 28.0,
                        content_inset: item.content_inset,
                    };
                    self.ipc
                        .send_control(&app_key, &ParentToProxyControl::WindowTopologyItem { spec });
                }

                if let Some(entry) = inner.proxies.get_mut(&app_key) {
                    entry.window_ids = desired_ids;
                }
                if added_normal_window && !apps_to_activate.iter().any(|k| k == &app_key) {
                    apps_to_activate.push(app_key);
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
                if let Some(app_key) = self.app_key_for_window(*window_id) {
                    self.ipc.send_control(
                        &app_key,
                        &ParentToProxyControl::DragOutCompleted {
                            blob_id: *blob_id,
                            filename: filename.clone(),
                            file_path: temp_path.clone(),
                            total_bytes: *total_bytes,
                        },
                    );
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
        self.activation_epoch.fetch_add(1, Ordering::AcqRel);
        let entries: Vec<ActiveProxyEntry> = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.window_to_app.clear();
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
    ) -> Result<Child, DockProxyError> {
        // 红队 M-P0-1：严禁走 `open` / LaunchServices；强制 `Command::new(symlink)` 直接 `posix_spawn`！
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
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        cmd.spawn()
            .map_err(|e| DockProxyError::Io(format!("spawn dock proxy: {e}")))
    }

    fn teardown_proxy_entry(&self, mut entry: ActiveProxyEntry) {
        self.ipc
            .send_control(&entry.app_key, &ParentToProxyControl::Terminate);
        self.ipc.remove_app_channel(&entry.app_key);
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

/// 回收已断开子进程句柄，先短暂轮询 `try_wait` 等待优雅退出，超时则强杀并 `wait` 杜绝僵尸进程。
fn reap_child_process(mut child: Child) {
    for _ in 0..10 {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) => thread::sleep(Duration::from_millis(10)),
            Err(_) => return,
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// 子进程异常退出或 `Cmd+Q` 断开 UDS 后按代次精确摘除代理、回收僵尸、清理槽位目录、归还槽位并通知 UI。
fn handle_child_disconnected(
    inner_arc: &Arc<Mutex<CoordinatorInner>>,
    ipc_weak: &Arc<OnceLock<Weak<DockProxyIpcServer>>>,
    sink: &dyn DockProxyActionSink,
    app_key: &str,
    generation: u64,
) {
    let removed = {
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
        let mut active_ids: Vec<String> = inner.proxies.keys().cloned().collect();
        active_ids.sort();
        (entry, active_ids)
    };

    let (mut entry, active_ids) = removed;
    let slot = entry.slot;
    if let Some(ipc) = ipc_weak.get().and_then(Weak::upgrade) {
        for wid in &entry.window_ids {
            ipc.unbind_window_route(*wid);
        }
        ipc.clear_app_routes_if_absent(&entry.app_key);
    }
    if let Some(child) = entry.child.take() {
        reap_child_process(child);
    }
    let _ = std::fs::remove_dir_all(&entry.wrapper.slot_dir);
    {
        let mut inner = inner_arc.lock().unwrap_or_else(|e| e.into_inner());
        inner.used_slots[slot] = false;
    }
    sink.on_proxy_closed_by_user(&entry.app_key);
    sink.on_proxy_list_changed(active_ids);
}
