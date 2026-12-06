//! 多会话单应用 Dock 代理复合键编解码与每会话状态表。
//!
//! 复合键格式：
//! - `session_id == 0`（单会话兼容路径）：直接沿用原始 `app_id`；
//! - `session_id > 0`（多设备 1-to-N 并发路径）：编码为 `"s{session_id}:{app_id}"`。
//!
//! 由于 macOS Bundle ID 与 Windows 应用标识均不含 `:`，且前缀固定为 `"s<正整数>:"`，
//! 编解码严格一一对应且绝不与原始 `app_id` 冲突；子进程侧 `--app-key` 透传该复合键，
//! 无需改动 UDS 线协议版本即可实现多设备同名应用并发隔离。

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::thread;
use std::time::{Duration, Instant};

use base64::Engine as _;
use rc_client_core::session_bridge::WindowDropUpdateEvent;

use crate::icon_compositor::composite_dock_icon_base64;
use crate::ipc::{
    DockProxyIpcServer, ParentToProxyControl, ProxySecurityState, RC_DOCK_PROXY_AUTH_TOKEN_ENV,
};
use crate::ipc_security::remove_regular_file_only;
use crate::manager::DockProxyCoordinator;
use crate::manager_wrapper::{
    activate_proxy_pid_once, current_exe_stat_fingerprint, reap_child_process, BuiltProxyWrapper,
    DockProxyActionSink, DockProxyError, ACTIVATE_RETRY_DELAYS_MS, MAX_DOCK_PROXY_SLOTS,
};

/// 默认单会话兼容标识（`0`）。
pub const DEFAULT_SESSION_ID: u64 = 0;

/// 将 `(session_id, app_id)` 编码为 UDS / 槽位复合 `proxy_key`。
#[must_use]
pub fn encode_proxy_key(session_id: u64, app_id: &str) -> String {
    if session_id == DEFAULT_SESSION_ID {
        app_id.to_string()
    } else {
        format!("s{session_id}:{app_id}")
    }
}

/// 将复合 `proxy_key` 解析还原为 `(session_id, raw_app_id)`。
///
/// 严格要求正整数前缀无前导零且 `app_id` 非空，确保编解码单射无歧义。
#[must_use]
pub fn decode_proxy_key(proxy_key: &str) -> (u64, &str) {
    if let Some(rest) = proxy_key.strip_prefix('s') {
        if let Some((digits, app_id)) = rest.split_once(':') {
            if !digits.is_empty()
                && !digits.starts_with('0')
                && !app_id.is_empty()
                && digits.bytes().all(|b| b.is_ascii_digit())
            {
                if let Ok(sid) = digits.parse::<u64>() {
                    if sid > 0 {
                        return (sid, app_id);
                    }
                }
            }
        }
    }
    (DEFAULT_SESSION_ID, proxy_key)
}

/// 失活会话（零活跃代理）在 `CoordinatorInner::sessions` 中允许缓存的上限，防止断连后迟到事件复活导致无界增长。
const MAX_INACTIVE_SESSION_STATES: usize = 16;

pub(crate) struct AppMetadata {
    pub(crate) display_name: String,
    pub(crate) icon_png: Option<Vec<u8>>,
}

/// 单路远控会话在 Dock 代理协调器内独立持有的上下文状态（互不串台）。
#[derive(Default)]
pub(crate) struct SessionProxyState {
    pub(crate) session_epoch: u64,
    pub(crate) remote_device_name: Option<String>,
    pub(crate) audio_muted: bool,
    pub(crate) watch_only: bool,
    pub(crate) security_state: ProxySecurityState,
    pub(crate) metadata_by_app: HashMap<String, AppMetadata>,
    pub(crate) metadata_order: VecDeque<String>,
    pub(crate) pending_user_open_apps: HashMap<String, Instant>,
}

pub(crate) struct ActiveProxyEntry {
    pub(crate) session_id: u64,
    pub(crate) raw_app_id: String,
    pub(crate) app_key: String,
    pub(crate) slot: usize,
    pub(crate) generation: u64,
    pub(crate) spawned_at: Instant,
    /// 该代理子进程是否已至少完成过一次 `Hello` 握手（P1-5：已连过的代理退出仅交由 `handle_child_disconnected` 处理，绝不被预握手巡检误收）。
    pub(crate) ever_connected: bool,
    pub(crate) wrapper: BuiltProxyWrapper,
    pub(crate) child: Option<Child>,
    pub(crate) child_pid: Option<u32>,
    pub(crate) window_ids: HashSet<u32>,
    pub(crate) allow_first_window_activate: bool,
}

pub(crate) struct CoordinatorInner {
    /// `proxy_key -> ActiveProxyEntry`（跨所有并发会话共享 `MAX_DOCK_PROXY_SLOTS` 固定槽位）。
    pub(crate) proxies: HashMap<String, ActiveProxyEntry>,
    pub(crate) used_slots: [bool; MAX_DOCK_PROXY_SLOTS],
    /// `(session_id, window_id) -> proxy_key`，防止多设备相同远端窗口 ID 碰撞。
    pub(crate) window_to_app: HashMap<(u64, u32), String>,
    /// 按 `session_id` 隔离的会话级状态表。
    pub(crate) sessions: HashMap<u64, SessionProxyState>,
    /// 按 `session_id` 隔离的拓扑串行化锁（P1-2：设备 A 拉起/拆除代理绝不阻塞设备 B 拓扑更新）。
    pub(crate) topo_locks: HashMap<u64, Arc<Mutex<()>>>,
    /// 全局调试 HUD 开关。
    pub(crate) debug_hud: bool,
}

impl Default for CoordinatorInner {
    fn default() -> Self {
        Self {
            proxies: HashMap::new(),
            used_slots: [false; MAX_DOCK_PROXY_SLOTS],
            window_to_app: HashMap::new(),
            sessions: HashMap::new(),
            topo_locks: HashMap::new(),
            debug_hud: false,
        }
    }
}

impl CoordinatorInner {
    pub(crate) fn session_topo_lock(&mut self, session_id: u64) -> Arc<Mutex<()>> {
        Arc::clone(
            self.topo_locks
                .entry(session_id)
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    }

    pub(crate) fn session_mut_with_epoch(
        &mut self,
        session_id: u64,
        next_epoch: &std::sync::atomic::AtomicU64,
        ipc: &DockProxyIpcServer,
    ) -> &mut SessionProxyState {
        if !self.sessions.contains_key(&session_id) {
            let active_sids: HashSet<u64> = self.proxies.values().map(|e| e.session_id).collect();
            let inactive_count = self
                .sessions
                .keys()
                .filter(|sid| **sid != DEFAULT_SESSION_ID && !active_sids.contains(sid))
                .count();
            if inactive_count >= MAX_INACTIVE_SESSION_STATES {
                // 仅淘汰最旧且无任何在途拓扑锁引用（Arc::strong_count == 1）的单条失活会话，
                // 同步清理其 `topo_locks` 与 `ipc.watch_only_by_session`，绝不误伤在途建连或破坏互斥。
                let oldest_evictable = self
                    .sessions
                    .iter()
                    .filter(|(&sid, _)| {
                        sid != DEFAULT_SESSION_ID
                            && !active_sids.contains(&sid)
                            && self
                                .topo_locks
                                .get(&sid)
                                .map_or(true, |lock| Arc::strong_count(lock) == 1)
                    })
                    .min_by_key(|(_, st)| st.session_epoch)
                    .map(|(&sid, _)| sid);
                if let Some(evict_sid) = oldest_evictable {
                    self.sessions.remove(&evict_sid);
                    self.topo_locks.remove(&evict_sid);
                    ipc.clear_session_watch_only(evict_sid);
                }
            }
        }
        self.sessions.entry(session_id).or_insert_with(|| {
            let ep = next_epoch.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            SessionProxyState {
                session_epoch: ep,
                ..SessionProxyState::default()
            }
        })
    }

    pub(crate) fn session(&self, session_id: u64) -> Option<&SessionProxyState> {
        self.sessions.get(&session_id)
    }

    pub(crate) fn active_raw_app_ids_for_session(&self, session_id: u64) -> Vec<String> {
        let mut ids: Vec<String> = self
            .proxies
            .values()
            .filter(|e| e.session_id == session_id)
            .map(|e| e.raw_app_id.clone())
            .collect();
        ids.sort();
        ids
    }
}

impl DockProxyCoordinator {
    /// 推送默认单会话远端应用未读红点角标更新。
    pub fn handle_badge_update(&self, app_id: &str, badge_label: Option<&str>) {
        self.handle_badge_update_for_session(DEFAULT_SESSION_ID, app_id, badge_label);
    }

    /// 推送指定会话的远端应用未读红点角标更新到对应代理进程（在 `inner` 锁内原子校验并发送，防僵尸 `PendingBuffer` 泄漏）。
    pub fn handle_badge_update_for_session(
        &self,
        session_id: u64,
        app_id: &str,
        badge_label: Option<&str>,
    ) {
        let proxy_key = encode_proxy_key(session_id, app_id);
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner
            .proxies
            .get(&proxy_key)
            .is_some_and(|e| e.session_id == session_id)
        {
            self.ipc.send_control(
                &proxy_key,
                &ParentToProxyControl::UpdateBadge {
                    badge_label: badge_label
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string),
                },
            );
        }
    }

    /// 推送默认单会话远端动态 Dock 图标。
    pub fn handle_live_icon(&self, app_id: &str, png_base64: &str) {
        self.handle_live_icon_for_session(DEFAULT_SESSION_ID, app_id, png_base64);
    }

    /// 收到指定会话的远端动态 Dock 图标时合成品牌角标并实时下发对应代理进程更新 Dock 图标。
    pub fn handle_live_icon_for_session(&self, session_id: u64, app_id: &str, png_base64: &str) {
        let Ok(composited) =
            composite_dock_icon_base64(Some(png_base64), self.config.brand_icon_png.as_deref())
        else {
            return;
        };
        let encoded_b64 = base64::engine::general_purpose::STANDARD.encode(&composited);
        let proxy_key = encode_proxy_key(session_id, app_id);
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner
            .proxies
            .get(&proxy_key)
            .is_some_and(|e| e.session_id == session_id)
        {
            self.ipc.send_control(
                &proxy_key,
                &ParentToProxyControl::UpdateIcon {
                    png_base64: encoded_b64,
                },
            );
        }
    }

    /// 路由默认单会话双向文件拖放状态事件（单会话兼容入口）。
    pub fn handle_drop_event(&self, event: &WindowDropUpdateEvent) {
        self.handle_drop_event_for_session(DEFAULT_SESSION_ID, event);
    }

    /// 路由指定会话核心层上报的双向文件拖放状态事件至对应代理进程（绝不跨设备广播，且防 TOCTOU 残留临时文件）。
    pub fn handle_drop_event_for_session(&self, session_id: u64, event: &WindowDropUpdateEvent) {
        match event {
            WindowDropUpdateEvent::InboundStarted {
                blob_id,
                window_id,
                filename,
                total_bytes,
                ..
            } => {
                let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(proxy_key) = inner.window_to_app.get(&(session_id, *window_id)) {
                    if inner.proxies.contains_key(proxy_key) {
                        self.ipc.send_control(
                            proxy_key,
                            &ParentToProxyControl::DragOutStarted {
                                blob_id: *blob_id,
                                window_id: *window_id,
                                filename: filename.clone(),
                                total_bytes: *total_bytes,
                            },
                        );
                    }
                }
            }
            WindowDropUpdateEvent::Progress {
                blob_id,
                transferred_bytes,
                total_bytes,
                ..
            } => {
                self.ipc.broadcast_control_for_session(
                    session_id,
                    &ParentToProxyControl::DragOutProgress {
                        blob_id: *blob_id,
                        received_bytes: *transferred_bytes,
                        total_bytes: *total_bytes,
                    },
                );
            }
            WindowDropUpdateEvent::InboundCompleted {
                blob_id,
                window_id,
                filename,
                total_bytes,
                temp_path,
                ..
            } => {
                let delivered = {
                    let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(proxy_key) = inner.window_to_app.get(&(session_id, *window_id)) {
                        if inner.proxies.contains_key(proxy_key) {
                            self.ipc.send_control_checked(
                                proxy_key,
                                &ParentToProxyControl::DragOutCompleted {
                                    blob_id: *blob_id,
                                    filename: filename.clone(),
                                    file_path: temp_path.clone(),
                                    total_bytes: *total_bytes,
                                },
                            )
                        } else {
                            false
                        }
                    } else {
                        false
                    }
                };
                if !delivered {
                    remove_regular_file_only(Path::new(temp_path));
                }
            }
            WindowDropUpdateEvent::TransferFailed { blob_id, error } => {
                self.ipc.broadcast_control_for_session(
                    session_id,
                    &ParentToProxyControl::DragOutFailed {
                        blob_id: *blob_id,
                        error: error.clone(),
                    },
                );
            }
            WindowDropUpdateEvent::TransferCancelled { blob_id, reason } => {
                self.ipc.broadcast_control_for_session(
                    session_id,
                    &ParentToProxyControl::DragOutFailed {
                        blob_id: *blob_id,
                        error: reason.clone(),
                    },
                );
            }
            WindowDropUpdateEvent::OutboundCompleted { .. }
            | WindowDropUpdateEvent::TransferRejected { .. } => {}
        }
    }

    /// 激活并置前默认单会话指定应用的代理窗口（单会话兼容入口）。
    pub fn activate_and_focus(&self, app_key: &str, window_id: Option<u32>) -> bool {
        self.activate_and_focus_for_session(DEFAULT_SESSION_ID, app_key, window_id)
    }

    /// 激活并置前指定会话某应用的代理窗口（macOS 14+ `yieldActivation` + 4 档重试）。
    pub fn activate_and_focus_for_session(
        &self,
        session_id: u64,
        app_id: &str,
        window_id: Option<u32>,
    ) -> bool {
        let proxy_key = encode_proxy_key(session_id, app_id);
        let (my_epoch, target_pid) = {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let Some(entry) = inner
                .proxies
                .get(&proxy_key)
                .filter(|e| e.session_id == session_id)
            else {
                return false;
            };
            let ep = self.activation_epoch.fetch_add(1, Ordering::AcqRel) + 1;
            self.ipc.send_control(
                &proxy_key,
                &ParentToProxyControl::FocusWindows { window_id },
            );
            (ep, self.ipc.child_pid(&proxy_key).or(entry.child_pid))
        };

        let Some(pid) = target_pid else {
            return true;
        };
        let pid_i32 = pid as i32;
        activate_proxy_pid_once(pid_i32);

        let ipc_clone = Arc::clone(&self.ipc);
        let inner_clone = Arc::clone(&self.inner);
        let epoch_clone = Arc::clone(&self.activation_epoch);
        let key_owned = proxy_key;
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

    /// 默认单会话结束时静默清理全部活跃代理（单会话兼容入口）。
    pub fn on_session_ended(&self) {
        let _ = self.shutdown_all_silent();
    }

    /// 仅静默关闭指定 `session_id` 下全部活跃代理进程并解绑窗口路由，完整保留会话期元数据、
    /// `watch_only` 安全门禁、安全菜单状态与设备名称（供仍在连接中的会话执行「关闭全部应用窗口」）。
    pub fn close_all_proxies_for_session_silent(&self, session_id: u64) -> bool {
        let entries: Vec<ActiveProxyEntry> = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(sess) = inner.sessions.get_mut(&session_id) {
                // E2E-RS-P1-3：递增会话代次，使并发在途的 `handle_topology_update_locked` 在重获锁时识别并放弃挂起僵尸代理。
                sess.session_epoch = self.next_session_epoch.fetch_add(1, Ordering::AcqRel);
                sess.pending_user_open_apps.clear();
            }
            inner.window_to_app.retain(|&(sid, _), _| sid != session_id);
            let keys: Vec<String> = inner
                .proxies
                .iter()
                .filter(|(_, e)| e.session_id == session_id)
                .map(|(k, _)| k.clone())
                .collect();
            let mut out = Vec::with_capacity(keys.len());
            for key in keys {
                if let Some(entry) = inner.proxies.remove(&key) {
                    for wid in &entry.window_ids {
                        self.ipc.unbind_window_route_for_session(session_id, *wid);
                    }
                    out.push(entry);
                }
            }
            out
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

    /// 静默终止并清理指定 `session_id` 下的全部活跃代理、路由与元数据，绝不影响其他并发设备。
    ///
    /// 安全守卫（P0-1）：拆除子进程期间保持 `watch_only` 门禁有效，待全部代理彻底退出后再条件清理。
    pub fn shutdown_session_silent(&self, session_id: u64) -> bool {
        let entries: Vec<ActiveProxyEntry> = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.sessions.remove(&session_id);
            inner.topo_locks.remove(&session_id);
            inner.window_to_app.retain(|&(sid, _), _| sid != session_id);
            let keys: Vec<String> = inner
                .proxies
                .iter()
                .filter(|(_, e)| e.session_id == session_id)
                .map(|(k, _)| k.clone())
                .collect();
            let mut out = Vec::with_capacity(keys.len());
            for key in keys {
                if let Some(entry) = inner.proxies.remove(&key) {
                    for wid in &entry.window_ids {
                        self.ipc.unbind_window_route_for_session(session_id, *wid);
                    }
                    out.push(entry);
                }
            }
            out
        };
        let had_any = !entries.is_empty();
        for entry in entries {
            let slot = entry.slot;
            self.teardown_proxy_entry(entry);
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.used_slots[slot] = false;
        }
        {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if !inner.sessions.contains_key(&session_id) {
                self.ipc.clear_session_watch_only(session_id);
            }
        }
        had_any
    }

    /// 终止并清理指定 `session_id` 下的全部活跃代理，并向该会话通知 `on_proxy_list_changed_for_session([])`。
    pub fn shutdown_session(&self, session_id: u64) {
        if self.shutdown_session_silent(session_id) {
            self.sink
                .on_proxy_list_changed_for_session(session_id, Vec::new());
        }
    }

    /// 立即终止全部活跃代理进程、关闭通道并清扫所有槽位临时 `.app` 目录，但不回调 `on_proxy_list_changed`。
    pub fn shutdown_all_silent(&self) -> bool {
        self.shutdown_all_silent_returning_sids().0
    }

    fn shutdown_all_silent_returning_sids(&self) -> (bool, Vec<u64>) {
        self.shutdown_epoch.fetch_add(1, Ordering::AcqRel);
        self.activation_epoch.fetch_add(1, Ordering::AcqRel);
        let (entries, affected_sids, cleared_session_ids): (
            Vec<ActiveProxyEntry>,
            Vec<u64>,
            Vec<u64>,
        ) = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.window_to_app.clear();
            let mut sids: Vec<u64> = inner
                .proxies
                .values()
                .map(|e| e.session_id)
                .collect::<HashSet<_>>()
                .into_iter()
                .collect();
            sids.sort_unstable();
            let mut all_session_ids: HashSet<u64> = inner.sessions.keys().copied().collect();
            all_session_ids.extend(sids.iter().copied());
            inner.sessions.clear();
            inner.topo_locks.clear();
            let drained: Vec<ActiveProxyEntry> = inner.proxies.drain().map(|(_, e)| e).collect();
            for entry in &drained {
                for wid in &entry.window_ids {
                    self.ipc
                        .unbind_window_route_for_session(entry.session_id, *wid);
                }
            }
            (drained, sids, all_session_ids.into_iter().collect())
        };
        let had_any = !entries.is_empty();
        for entry in entries {
            let slot = entry.slot;
            self.teardown_proxy_entry(entry);
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.used_slots[slot] = false;
        }
        {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            for sid in cleared_session_ids {
                if !inner.sessions.contains_key(&sid) {
                    self.ipc.clear_session_watch_only(sid);
                }
            }
        }
        (had_any, affected_sids)
    }

    /// 立即终止全部活跃代理进程、关闭通道并清扫所有槽位临时 `.app` 目录。
    pub fn shutdown_all(&self) {
        let (had_any, sids) = self.shutdown_all_silent_returning_sids();
        if had_any {
            for sid in sids {
                self.sink.on_proxy_list_changed_for_session(sid, Vec::new());
            }
        }
    }

    pub(crate) fn verify_exe_not_updated(&self) -> Result<(), DockProxyError> {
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

    pub(crate) fn spawn_proxy_process(
        &self,
        wrapper: &BuiltProxyWrapper,
        app_key: &str,
        display_name: &str,
        generation: u64,
        auth_token: &str,
    ) -> Result<Child, DockProxyError> {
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

    pub(crate) fn teardown_proxy_entry(&self, mut entry: ActiveProxyEntry) {
        self.ipc
            .terminate_and_remove_app_channel_for_generation(&entry.app_key, entry.generation);
        if let Some(mut child) = entry.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = std::fs::remove_dir_all(&entry.wrapper.slot_dir);
    }
}

/// 子进程异常退出或 `Cmd+Q` 断开 UDS 后按代次精确摘除代理、原子解绑路由、回收僵尸、清理槽位目录并通知所属会话 UI。
pub(crate) fn handle_child_disconnected(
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
            inner.window_to_app.remove(&(entry.session_id, *wid));
        }
        if let Some(ipc) = ipc_weak.get().and_then(Weak::upgrade) {
            for wid in &entry.window_ids {
                ipc.unbind_window_route_for_session(entry.session_id, *wid);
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
        let ids = inner.active_raw_app_ids_for_session(entry.session_id);
        (still_absent, ids)
    };
    if still_absent {
        sink.on_proxy_closed_by_user_for_session(entry.session_id, &entry.raw_app_id);
        sink.on_proxy_list_changed_for_session(entry.session_id, active_ids);
    }
}
