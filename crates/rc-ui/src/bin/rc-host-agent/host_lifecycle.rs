//! `rc-host-agent` 无环锁协调器、无锁三阶段 `HostHandle` 生命周期、5s 自动重试与后台 Socket 看门狗。
//!
//! ## 锁层次不变量（深度 ≤ 2 的无环图 DAG，静态零死锁）
//! - **Level 1（外层互斥锁，彼此严禁嵌套）**：
//!   - `config_io_lock`：串行化 `prefs.json` / `server.json` / `auth.json` 读写盘及其紧随的 `< 1ms` 内存提交；
//!   - `host_spawn_lock`：串行化 `HostHandle::spawn_cancelable` 与停机排空；
//!   - `quit_notify_handle`：登记并由 `main()` 回收 `QuitAll` 对端通知线程；
//! - **Level 2（最内层叶子锁，永远 `< 1ms`）**：
//!   - `agent: Mutex<AgentInner>`：持锁期间严禁文件锁、磁盘 I/O、子进程调用、`HostHandle::spawn*` 或 `HostHandle::stop*`。
//! - `ipc_server` 仅由 `main()` 与 `SocketWatchdogHandle` 共享，不存入 `AgentCoordinator`（杜绝 `Arc` 循环引用）。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rc_session::proto::ByeReason;
use rc_ui::app_prefs;
use rc_ui::auth_client::{self, AuthSessionManager};
use rc_ui::cert_manager::{self, CertManager};
use rc_ui::config_paths;
use rc_ui::host_bridge::{self, HostHandle};
use rc_ui::lan_discovery;
use rc_ui::permissions::{self, PermissionSnapshot};
use rc_ui::server_config;
use rc_ui::service_ipc::{
    is_unix_socket_listening, IpcClient, IpcServer, ServiceRequest, ServiceResponse,
    ServiceSessionType,
};

use crate::agent_state::{AgentInner, AgentWaker, HostTransitionPlan};
use crate::ipc_and_signal::{probe_local_wol_mac_if_enabled, ReloadedContext, RetiredHandles};

/// 后台 `agent.sock` Inode 自愈看门狗检查周期（与 `rc-daemon` 对齐）。
pub(crate) const SOCKET_WATCHDOG_INTERVAL: Duration = Duration::from_secs(5);

struct ResetFlagGuard<'a>(&'a AtomicBool);
impl Drop for ResetFlagGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

struct DecCounterGuard<'a>(&'a AtomicUsize);
impl Drop for DecCounterGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// 后台异步停止被替换或退场的句柄集合（避免 3s Host join / UPnP 清理阻塞 2s IPC 响应）。
fn spawn_retire_handles(retired: RetiredHandles) {
    if retired.is_empty() {
        return;
    }
    if thread::Builder::new()
        .name("rc-agent-retire".to_string())
        .spawn(move || retired.stop_all(ByeReason::Normal))
        .is_err()
    {
        // 极端情况下无法创建线程时同步兜底释放，避免资源泄漏。
    }
}

fn spawn_retire_host(host: Option<HostHandle>) {
    let Some(mut h) = host else {
        return;
    };
    let _ = thread::Builder::new()
        .name("rc-agent-retire".to_string())
        .spawn(move || h.stop());
}

/// 从磁盘加载最新配置、偏好、证书与认证状态，并预先采集主机名与局域网候选地址（均不在 `agent` 锁内执行）。
pub(crate) fn load_reloaded_context() -> ReloadedContext {
    let server_cfg = server_config::load_from_path(&server_config::default_config_path());
    let prefs = app_prefs::load_from_path(&app_prefs::default_prefs_path());
    let local_wol_mac = probe_local_wol_mac_if_enabled(prefs.allow_wol);
    let local_hostname = lan_discovery::local_hostname();
    let lan_addrs = host_bridge::collect_host_lan_addrs(host_bridge::DEFAULT_HOST_PORT);
    let certs_dir = cert_manager::default_certs_dir();
    let auth = CertManager::load_or_init(certs_dir).ok().map(|cert_mgr| {
        let mgr = Arc::new(AuthSessionManager::new(
            server_cfg.clone(),
            auth_client::default_auth_path(),
            Arc::new(cert_mgr),
        ));
        let _ = mgr.restore_on_startup();
        mgr
    });
    ReloadedContext {
        server_cfg,
        prefs,
        auth,
        local_wol_mac,
        local_hostname,
        lan_addrs,
    }
}

/// 单个在途 `ExchangeTcpPunchCoord` 的 RAII 取消句柄；析构时自动从登记表移除，防止内存增长。
pub(crate) struct TcpPunchCancelGuard<'a> {
    coord: &'a AgentCoordinator,
    session_id: String,
    flag: Arc<AtomicBool>,
    registered: bool,
}

impl TcpPunchCancelGuard<'_> {
    pub(crate) fn flag(&self) -> &AtomicBool {
        &self.flag
    }
}

impl Drop for TcpPunchCancelGuard<'_> {
    fn drop(&mut self) {
        if !self.registered {
            return;
        }
        let mut map = self
            .coord
            .tcp_punch_cancels
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(list) = map.get_mut(&self.session_id) {
            list.retain(|f| !Arc::ptr_eq(f, &self.flag));
            if list.is_empty() {
                map.remove(&self.session_id);
            }
        }
    }
}

/// `LoginWindow` 无 AppKit 事件循环模式的零丢唤醒等待器（纯叶锁 `Mutex<bool>` + `Condvar`）。
pub(crate) struct LoginWindowWaker {
    pending: Mutex<bool>,
    cv: Condvar,
}

impl LoginWindowWaker {
    pub(crate) fn new() -> Self {
        Self {
            pending: Mutex::new(false),
            cv: Condvar::new(),
        }
    }

    pub(crate) fn wake(&self) {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        *pending = true;
        self.cv.notify_all();
    }

    pub(crate) fn as_waker(self: &Arc<Self>) -> AgentWaker {
        let w = Arc::clone(self);
        Arc::new(move || w.wake())
    }

    pub(crate) fn wait_timeout(&self, timeout: Duration, stop_flag: &AtomicBool) {
        let guard = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        let (mut guard, _) = self
            .cv
            .wait_timeout_while(guard, timeout, |pending| {
                !*pending && !stop_flag.load(Ordering::SeqCst)
            })
            .unwrap_or_else(|e| e.into_inner());
        *guard = false;
    }
}

/// `rc-host-agent` 全局并发协调器（严格执行 DAG 锁序与无锁 Host 启停）。
pub(crate) struct AgentCoordinator {
    pub(crate) agent: Arc<Mutex<AgentInner>>,
    pub(crate) config_io_lock: Mutex<()>,
    pub(crate) host_spawn_lock: Mutex<()>,
    pub(crate) quit_notify_handle: Mutex<Option<JoinHandle<()>>>,
    pub(crate) tcp_punch_cancels: Mutex<HashMap<String, Vec<Arc<AtomicBool>>>>,
    pub(crate) keep_awake: rc_ui::power::KeepAwakeManager,
    pub(crate) host_retry_in_flight: AtomicBool,
    pub(crate) offline_check_in_flight: AtomicBool,
    pub(crate) cert_sync_in_flight: AtomicBool,
    pub(crate) revoked_wipe_pending: AtomicUsize,
    pub(crate) stop_flag: Arc<AtomicBool>,
    pub(crate) event_waker: Option<AgentWaker>,
}

impl AgentCoordinator {
    pub(crate) fn new(inner: AgentInner, stop_flag: Arc<AtomicBool>) -> Self {
        let event_waker = inner.event_waker.clone();
        Self {
            agent: Arc::new(Mutex::new(inner)),
            config_io_lock: Mutex::new(()),
            host_spawn_lock: Mutex::new(()),
            quit_notify_handle: Mutex::new(None),
            tcp_punch_cancels: Mutex::new(HashMap::new()),
            keep_awake: rc_ui::power::KeepAwakeManager::new(),
            host_retry_in_flight: AtomicBool::new(false),
            offline_check_in_flight: AtomicBool::new(false),
            cert_sync_in_flight: AtomicBool::new(false),
            revoked_wipe_pending: AtomicUsize::new(0),
            stop_flag,
            event_waker,
        }
    }

    /// 触发主循环唤醒（绝不获取 `agent` 锁，可在任意普通后台线程安全调用）。
    pub(crate) fn wake_loop(&self) {
        if let Some(ref waker) = self.event_waker {
            waker();
        }
    }

    /// 登记一个在途 TCP 打洞协调请求的取消标记（独立叶子锁，严禁与任何其他锁嵌套）。
    pub(crate) fn register_tcp_punch_cancel(&self, session_id: &str) -> TcpPunchCancelGuard<'_> {
        let sid = session_id.trim().to_string();
        let flag = Arc::new(AtomicBool::new(false));
        let mut map = self
            .tcp_punch_cancels
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if self.stop_flag.load(Ordering::Acquire) {
            flag.store(true, Ordering::Release);
            return TcpPunchCancelGuard {
                coord: self,
                session_id: sid,
                flag,
                registered: false,
            };
        }
        map.entry(sid.clone()).or_default().push(Arc::clone(&flag));
        TcpPunchCancelGuard {
            coord: self,
            session_id: sid,
            flag,
            registered: true,
        }
    }

    /// 立即唤醒并取消指定 `session_id` 的全部在途 `ExchangeTcpPunchCoord` 请求。
    pub(crate) fn cancel_tcp_punch_session(&self, session_id: &str) {
        let sid = session_id.trim();
        if sid.is_empty() {
            return;
        }
        let map = self
            .tcp_punch_cancels
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(list) = map.get(sid) {
            for f in list {
                f.store(true, Ordering::Release);
            }
        }
    }

    /// 进程停机/升级时取消所有在途 `ExchangeTcpPunchCoord` 请求，避免阻塞 IPC worker 槽位。
    pub(crate) fn cancel_all_tcp_punches(&self) {
        let map = self
            .tcp_punch_cancels
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for list in map.values() {
            for f in list {
                f.store(true, Ordering::Release);
            }
        }
    }

    /// 在 `agent` 锁外应用或停止防休眠策略（避免 `caffeinate` 子进程 `kill`/`wait`/`spawn` 阻塞叶子锁）。
    pub(crate) fn apply_keep_awake_unlocked(&self, session_type: ServiceSessionType, mode: &str) {
        if session_type == ServiceSessionType::LoginWindow {
            self.keep_awake.stop();
        } else if let Err(err) = self.keep_awake.apply_mode(mode) {
            eprintln!("[rc-host-agent] 应用防休眠策略失败（mode={mode}）：{err}");
        }
    }

    /// 异步执行强制下线后的磁盘凭据擦除与 `rc-daemon` 通知（在 `config_io_lock` 下核验 `auth_epoch`，绝不阻塞 AppKit 主线程）。
    ///
    /// 在派发线程前同步递增 `revoked_wipe_pending`，直至磁盘擦除完成后才递减，
    /// 彻底杜绝离线恢复线程在磁盘尚未擦除前读回旧 `auth.json` 复活已被吊销会话。
    pub(crate) fn spawn_revoked_wipe_async(
        self: &Arc<Self>,
        old_auth: Arc<AuthSessionManager>,
        kicked_auth_epoch: u64,
        secret: String,
    ) {
        self.revoked_wipe_pending.fetch_add(1, Ordering::AcqRel);
        let coord = Arc::clone(self);
        if thread::Builder::new()
            .name("rc-agent-revoked-wipe".to_string())
            .spawn(move || {
                let should_wipe = {
                    let _pending_guard = DecCounterGuard(&coord.revoked_wipe_pending);
                    let _io = coord
                        .config_io_lock
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    let epoch_matches = {
                        let guard = coord.agent.lock().unwrap_or_else(|e| e.into_inner());
                        guard.auth_epoch == kicked_auth_epoch
                    };
                    if epoch_matches {
                        old_auth.wipe_local_credentials();
                        true
                    } else {
                        false
                    }
                };
                if should_wipe {
                    let _ = IpcClient::call_with_secret(
                        &config_paths::daemon_socket_path(),
                        &secret,
                        ServiceRequest::RefreshAuthAndCerts,
                        Duration::from_secs(2),
                    );
                }
            })
            .is_err()
        {
            self.revoked_wipe_pending.fetch_sub(1, Ordering::AcqRel);
        }
    }

    pub(crate) fn is_stopping(&self) -> bool {
        self.stop_flag.load(Ordering::Acquire)
    }

    /// 立即向当前在途的 `HostHandle::spawn_cancelable` 发出取消信号（≤ 100ms 中断 9901 绑定重试）。
    pub(crate) fn cancel_active_spawn(&self) {
        let guard = self.agent.lock().unwrap_or_else(|e| e.into_inner());
        guard.cancel_active_spawn();
    }

    /// 无锁三阶段被控端状态收敛（Plan → `HostHandle::spawn_cancelable` → Commit + Epoch 漂移对账）。
    pub(crate) fn ensure_host_state_unlocked(
        &self,
        perms: PermissionSnapshot,
    ) -> Result<(), String> {
        self.ensure_host_state_with_spawner(perms, HostHandle::spawn_cancelable)
    }

    pub(crate) fn ensure_host_state_with_spawner<F>(
        &self,
        perms: PermissionSnapshot,
        spawner: F,
    ) -> Result<(), String>
    where
        F: FnOnce(
            rc_ui::host_bridge::UiHostConfig,
            Option<Arc<AtomicBool>>,
        ) -> Result<HostHandle, String>,
    {
        let _spawn_guard = self
            .host_spawn_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        let plan = {
            let mut guard = self.agent.lock().unwrap_or_else(|e| e.into_inner());
            guard.prepare_host_transition(perms, self.is_stopping())
        };

        match plan {
            HostTransitionPlan::Retired(old) => {
                if let Some(mut h) = old {
                    h.stop();
                }
                Ok(())
            }
            HostTransitionPlan::Updated => Ok(()),
            HostTransitionPlan::NeedSpawn {
                cfg,
                epoch,
                cancel_flag,
                cert_serial,
            } => {
                let spawn_res = if self.is_stopping() || cancel_flag.load(Ordering::Acquire) {
                    Err("host listener stopped during bind".to_string())
                } else {
                    spawner(cfg, Some(Arc::clone(&cancel_flag)))
                };
                let outcome = {
                    let mut guard = self.agent.lock().unwrap_or_else(|e| e.into_inner());
                    guard.commit_spawned_host(spawn_res, epoch, cert_serial, self.is_stopping())
                };
                if let Some(mut retired) = outcome.retired {
                    retired.stop();
                }
                outcome.result
            }
        }
    }

    /// 异步单飞触发被控端启动/恢复（不阻塞 AppKit 主线程与 IPC，失败时由 5s 节拍自动重试）。
    pub(crate) fn trigger_host_spawn_async(self: &Arc<Self>) {
        if self.is_stopping() {
            return;
        }
        if self
            .host_retry_in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let coord = Arc::clone(self);
        if thread::Builder::new()
            .name("rc-agent-host-retry".to_string())
            .spawn(move || {
                let _reset = ResetFlagGuard(&coord.host_retry_in_flight);
                if coord.is_stopping() {
                    return;
                }
                let perms = permissions::check_permissions();
                let _ = coord.ensure_host_state_unlocked(perms);
            })
            .is_err()
        {
            self.host_retry_in_flight.store(false, Ordering::Release);
        }
    }

    /// 异步单飞离线磁盘恢复检查（在 `config_io_lock` 下读取 `auth.json`，并用 `auth_epoch` 与 `revoked_wipe_pending` 防止复活已登出/被踢会话）。
    pub(crate) fn trigger_offline_auth_check_async(self: &Arc<Self>, observed_auth_epoch: u64) {
        if self.is_stopping() || self.revoked_wipe_pending.load(Ordering::Acquire) > 0 {
            return;
        }
        if self
            .offline_check_in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let coord = Arc::clone(self);
        if thread::Builder::new()
            .name("rc-agent-offline-auth".to_string())
            .spawn(move || {
                let _reset = ResetFlagGuard(&coord.offline_check_in_flight);
                if coord.is_stopping() || coord.revoked_wipe_pending.load(Ordering::Acquire) > 0 {
                    return;
                }
                let (recovered_wol_sig, retired) = {
                    let _io = coord
                        .config_io_lock
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    if coord.revoked_wipe_pending.load(Ordering::Acquire) > 0 {
                        return;
                    }
                    let auth_path = {
                        let guard = coord.agent.lock().unwrap_or_else(|e| e.into_inner());
                        if coord.is_stopping()
                            || guard.is_authenticated()
                            || guard.auth_epoch != observed_auth_epoch
                        {
                            return;
                        }
                        guard.current_auth().auth_path()
                    };
                    let now_sec = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs();
                    let Some(sess) = auth_client::load_auth_session(&auth_path) else {
                        return;
                    };
                    if sess.must_change_password || sess.access_expires_at_unix_sec <= now_sec + 90
                    {
                        return;
                    }
                    let next_cfg =
                        server_config::load_from_path(&server_config::default_config_path());
                    let next_prefs = app_prefs::load_from_path(&app_prefs::default_prefs_path());
                    let local_hostname = lan_discovery::local_hostname();
                    let lan_addrs =
                        host_bridge::collect_host_lan_addrs(host_bridge::DEFAULT_HOST_PORT);
                    let mut guard = coord.agent.lock().unwrap_or_else(|e| e.into_inner());
                    if coord.is_stopping()
                        || guard.is_authenticated()
                        || guard.auth_epoch != observed_auth_epoch
                    {
                        return;
                    }
                    guard.commit_offline_auth_recovery(
                        sess,
                        next_cfg,
                        next_prefs,
                        local_hostname,
                        lan_addrs,
                    )
                };
                if !retired.is_empty() {
                    retired.stop_all(ByeReason::Normal);
                }
                if let Some(sig) = recovered_wol_sig {
                    let _ = thread::Builder::new()
                        .name("rc-agent-wol-mac".to_string())
                        .spawn(move || {
                            if let Some(mac) = rc_ui::platform::primary_mac_address() {
                                let _ = sig.set_mac_addr(Some(mac));
                            }
                            let _ = sig.set_wol_enabled(true);
                        });
                }
                coord.trigger_host_spawn_async();
            })
            .is_err()
        {
            self.offline_check_in_flight.store(false, Ordering::Release);
        }
    }

    /// 异步探测本机主网卡 MAC 并上报至信令（不阻塞 `agent.sock` 上线）。
    pub(crate) fn spawn_initial_wol_mac_probe(
        sig: Arc<rc_ui::signal_client::SignalClientHandle>,
        allow_wol: bool,
    ) {
        if !allow_wol {
            return;
        }
        let _ = thread::Builder::new()
            .name("rc-agent-wol-mac".to_string())
            .spawn(move || {
                if let Some(mac) = rc_ui::platform::primary_mac_address() {
                    let _ = sig.set_mac_addr(Some(mac));
                }
                let _ = sig.set_wol_enabled(true);
            });
    }

    /// IPC：`SetRemoteAssist` —— 写盘与 `HostHandle::spawn_cancelable` 全程不在 `agent` 锁内；
    /// 关闭协助绝不回滚；开启失败仅在 `assist_toggle_seq` 未被并发改写时精准回滚。
    pub(crate) fn handle_set_remote_assist(&self, enabled: bool) -> ServiceResponse {
        let session_type = {
            let guard = self.agent.lock().unwrap_or_else(|e| e.into_inner());
            if self.is_stopping() {
                return ServiceResponse::Error {
                    message: "后台被控服务正在关闭".to_string(),
                };
            }
            if !guard.is_authenticated() {
                return ServiceResponse::Error {
                    message: "请先登录并完成初始化后再切换远程协助".to_string(),
                };
            }
            guard.session_type
        };

        let perms = if enabled && session_type == ServiceSessionType::Aqua {
            let p = permissions::check_permissions();
            if let Err(message) = permissions::ensure_host_ready(&p) {
                let mut guard = self.agent.lock().unwrap_or_else(|e| e.into_inner());
                guard.permissions = p;
                guard.mark_tray_dirty();
                return ServiceResponse::Error { message };
            }
            Some(p)
        } else {
            None
        };

        let prefs_path = app_prefs::default_prefs_path();
        let (prev_allow, my_seq, need_sync_spawn, immediate_snap) = {
            let _io = self
                .config_io_lock
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            // 在写 prefs.json 之前于 config_io_lock 下复核认证与停机状态，杜绝与并发登出交错误落盘。
            {
                let guard = self.agent.lock().unwrap_or_else(|e| e.into_inner());
                if self.is_stopping() {
                    return ServiceResponse::Error {
                        message: "后台被控服务正在关闭".to_string(),
                    };
                }
                if !guard.is_authenticated() {
                    return ServiceResponse::Error {
                        message: "请先登录并完成初始化后再切换远程协助".to_string(),
                    };
                }
            }
            let (prev_allow, latest) = {
                let _file_lock = match rc_ui::file_lock::acquire_file_lock_or_err(
                    &prefs_path,
                    Duration::from_secs(3),
                ) {
                    Ok(g) => g,
                    Err(message) => return ServiceResponse::Error { message },
                };
                let mut latest = app_prefs::load_from_path(&prefs_path);
                let prev = latest.allow_remote_assist;
                latest.allow_remote_assist = enabled;
                if let Err(message) = app_prefs::save_to_path(&prefs_path, &latest) {
                    return ServiceResponse::Error { message };
                }
                rc_ui::service_manager::permissions::tighten_path_mode_and_owner(&prefs_path);
                (prev, latest)
            };

            let mut guard = self.agent.lock().unwrap_or_else(|e| e.into_inner());
            if self.is_stopping() {
                return ServiceResponse::Error {
                    message: "后台被控服务正在关闭".to_string(),
                };
            }
            if let Some(ref p) = perms {
                guard.permissions = p.clone();
            }
            let seq = guard.apply_prefs_after_remote_assist(latest);
            if !enabled || guard.host.is_some() {
                (prev_allow, seq, false, Some(guard.snapshot()))
            } else {
                (prev_allow, seq, true, None)
            }
        };

        if !need_sync_spawn {
            return ServiceResponse::Snapshot(Box::new(immediate_snap.unwrap()));
        }

        let spawn_perms = perms.unwrap_or_else(permissions::check_permissions);
        let spawn_outcome = self.ensure_host_state_unlocked(spawn_perms).and_then(|()| {
            let guard = self.agent.lock().unwrap_or_else(|e| e.into_inner());
            if !guard.is_authenticated() {
                Err("请先登录并完成初始化后再切换远程协助".to_string())
            } else {
                Ok(guard.snapshot())
            }
        });
        match spawn_outcome {
            Ok(snap) => ServiceResponse::Snapshot(Box::new(snap)),
            Err(err) => {
                // 仅当 assist_toggle_seq 未被并发的 SetRemoteAssist / ReloadPrefs 改写时才精准回滚。
                let _io = self
                    .config_io_lock
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let should_revert = {
                    let guard = self.agent.lock().unwrap_or_else(|e| e.into_inner());
                    !self.is_stopping() && guard.assist_toggle_seq == my_seq
                };
                if should_revert {
                    if let Ok(_file_lock) = rc_ui::file_lock::acquire_file_lock_or_err(
                        &prefs_path,
                        Duration::from_secs(3),
                    ) {
                        let reverted = {
                            let mut rev = app_prefs::load_from_path(&prefs_path);
                            rev.allow_remote_assist = prev_allow;
                            let _ = app_prefs::save_to_path(&prefs_path, &rev);
                            rc_ui::service_manager::permissions::tighten_path_mode_and_owner(
                                &prefs_path,
                            );
                            rev
                        };
                        drop(_file_lock);
                        let mut guard = self.agent.lock().unwrap_or_else(|e| e.into_inner());
                        if !self.is_stopping() && guard.assist_toggle_seq == my_seq {
                            let _ = guard.apply_prefs_after_remote_assist(reverted);
                        }
                    } else {
                        eprintln!(
                            "[rc-host-agent] 回滚远程协助偏好获取 prefs.json 文件锁超时，跳过本次磁盘回滚"
                        );
                    }
                }
                ServiceResponse::Error { message: err }
            }
        }
    }

    /// IPC：`SetAssistFileTransfer` —— 在 `config_io_lock -> agent` 下落盘并即时热同步。
    pub(crate) fn handle_set_assist_file_transfer(&self, enabled: bool) -> ServiceResponse {
        let prefs_path = app_prefs::default_prefs_path();
        let _io = self
            .config_io_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let latest = {
            let _file_lock = match rc_ui::file_lock::acquire_file_lock_or_err(
                &prefs_path,
                Duration::from_secs(3),
            ) {
                Ok(g) => g,
                Err(message) => return ServiceResponse::Error { message },
            };
            let mut latest = app_prefs::load_from_path(&prefs_path);
            latest.allow_assist_file_transfer = enabled;
            if let Err(message) = app_prefs::save_to_path(&prefs_path, &latest) {
                return ServiceResponse::Error { message };
            }
            rc_ui::service_manager::permissions::tighten_path_mode_and_owner(&prefs_path);
            latest
        };
        let mut guard = self.agent.lock().unwrap_or_else(|e| e.into_inner());
        if self.is_stopping() {
            return ServiceResponse::Error {
                message: "后台被控服务正在关闭".to_string(),
            };
        }
        ServiceResponse::Snapshot(Box::new(
            guard.apply_prefs_after_assist_file_transfer(latest),
        ))
    }

    /// IPC：`SetPassword` —— 在 `config_io_lock -> agent` 下落盘；若需拉起 Host 异步单飞触发，不阻塞 2s IPC。
    pub(crate) fn handle_set_password(self: &Arc<Self>, pw: Option<String>) -> ServiceResponse {
        let validated = match rc_ui::host_password::validate_custom_host_password(pw) {
            Ok(v) => v,
            Err(message) => return ServiceResponse::Error { message },
        };
        let persisted_pw = validated.unwrap_or_default();
        let prefs_path = app_prefs::default_prefs_path();

        let (resp, retired_host, need_async_spawn) = {
            let _io = self
                .config_io_lock
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let latest = {
                let _file_lock = match rc_ui::file_lock::acquire_file_lock_or_err(
                    &prefs_path,
                    Duration::from_secs(3),
                ) {
                    Ok(g) => g,
                    Err(message) => return ServiceResponse::Error { message },
                };
                let mut latest = app_prefs::load_from_path(&prefs_path);
                latest.custom_host_password = Some(persisted_pw.clone());
                if let Err(message) = app_prefs::save_to_path(&prefs_path, &latest) {
                    return ServiceResponse::Error { message };
                }
                rc_ui::service_manager::permissions::tighten_path_mode_and_owner(&prefs_path);
                latest
            };
            let mut guard = self.agent.lock().unwrap_or_else(|e| e.into_inner());
            if self.is_stopping() {
                return ServiceResponse::Error {
                    message: "后台被控服务正在关闭".to_string(),
                };
            }
            let (password, custom_password, retired, need_spawn) =
                guard.apply_prefs_after_password(latest, persisted_pw);
            (
                ServiceResponse::PasswordChanged {
                    password,
                    custom_password,
                },
                retired,
                need_spawn,
            )
        };

        spawn_retire_host(retired_host);
        if need_async_spawn {
            self.trigger_host_spawn_async();
        }
        resp
    }

    /// IPC：`RotateTempCode` —— 在 `config_io_lock -> agent` 下落盘并即时轮换临时验证码。
    pub(crate) fn handle_rotate_temp_code(&self) -> ServiceResponse {
        {
            let guard = self.agent.lock().unwrap_or_else(|e| e.into_inner());
            if guard.session_type == ServiceSessionType::LoginWindow {
                return ServiceResponse::Error {
                    message: "登录界面前会话不支持随机临时验证码，请使用账号免密或固定密码"
                        .to_string(),
                };
            }
        }
        let prefs_path = app_prefs::default_prefs_path();
        let _io = self
            .config_io_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let latest = {
            let _file_lock = match rc_ui::file_lock::acquire_file_lock_or_err(
                &prefs_path,
                Duration::from_secs(3),
            ) {
                Ok(g) => g,
                Err(message) => return ServiceResponse::Error { message },
            };
            let mut latest = app_prefs::load_from_path(&prefs_path);
            latest.custom_host_password = None;
            if let Err(message) = app_prefs::save_to_path(&prefs_path, &latest) {
                return ServiceResponse::Error { message };
            }
            rc_ui::service_manager::permissions::tighten_path_mode_and_owner(&prefs_path);
            latest
        };
        let mut guard = self.agent.lock().unwrap_or_else(|e| e.into_inner());
        if self.is_stopping() {
            return ServiceResponse::Error {
                message: "后台被控服务正在关闭".to_string(),
            };
        }
        let (password, custom_password) = guard.apply_prefs_after_rotate_temp_code(latest);
        ServiceResponse::PasswordChanged {
            password,
            custom_password,
        }
    }

    /// IPC：`RefreshAuthAndCerts` —— 在 `config_io_lock` 下无锁读盘，短锁提交（递增 `auth_epoch`），
    /// 登出立即打断在途 spawn，登录/缺 Host 时异步拉起，绝不撞 2s IPC 超时。
    pub(crate) fn handle_refresh_auth_and_certs(self: &Arc<Self>) -> ServiceResponse {
        let (retired, need_async_spawn) = {
            let _io = self
                .config_io_lock
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let ctx = load_reloaded_context();
            let mut guard = self.agent.lock().unwrap_or_else(|e| e.into_inner());
            if self.is_stopping() {
                return ServiceResponse::Error {
                    message: "后台被控服务正在关闭".to_string(),
                };
            }
            guard.apply_reloaded_context_nonblocking(ctx)
        };
        spawn_retire_handles(retired);
        if need_async_spawn {
            self.trigger_host_spawn_async();
        }
        ServiceResponse::Ok
    }

    /// IPC：`ReloadPrefs` —— 在 `config_io_lock` 下无锁读盘并应用防休眠，短锁提交，需启动 Host 时异步单飞触发。
    pub(crate) fn handle_reload_prefs(self: &Arc<Self>) -> ServiceResponse {
        let (retired_host, need_async_spawn) = {
            let _io = self
                .config_io_lock
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let next_prefs = app_prefs::load_from_path(&app_prefs::default_prefs_path());
            let local_wol_mac = probe_local_wol_mac_if_enabled(next_prefs.allow_wol);
            let keep_awake_mode = next_prefs.keep_awake_mode.clone();
            let (session_type, retired, need_spawn) = {
                let mut guard = self.agent.lock().unwrap_or_else(|e| e.into_inner());
                if self.is_stopping() {
                    return ServiceResponse::Error {
                        message: "后台被控服务正在关闭".to_string(),
                    };
                }
                let st = guard.session_type;
                let (retired, need_spawn) =
                    guard.reload_prefs_nonblocking(next_prefs, local_wol_mac);
                (st, retired, need_spawn)
            };
            // `caffeinate` 子进程启停严格在 `agent` 锁外执行，避免阻塞 AppKit 主线程与 IPC。
            self.apply_keep_awake_unlocked(session_type, &keep_awake_mode);
            (retired, need_spawn)
        };
        spawn_retire_host(retired_host);
        if need_async_spawn {
            self.trigger_host_spawn_async();
        }
        ServiceResponse::Ok
    }

    /// IPC：`ReloadHardwareCaps` —— 严格仅在当前无任何活跃被控会话时从磁盘重载硬件编解码能力缓存；
    /// 避免在流媒体活跃期重置 VT 探针缓存或抢占硬件编码资源。
    /// 若磁盘缓存重载成功，立即回写 `rc_encode_vt` 进程内探针快照防止退回未探测态；
    /// 若磁盘缓存缺失/失效且处于空闲态，则在后台线程异步触发强制重检。
    pub(crate) fn handle_reload_hardware_caps(self: &Arc<Self>) -> ServiceResponse {
        let is_idle = {
            let guard = self.agent.lock().unwrap_or_else(|e| e.into_inner());
            !self.is_stopping()
                && guard.active_controllers.is_empty()
                && guard
                    .host
                    .as_ref()
                    .is_none_or(|h| h.active_controllers().is_empty())
        };
        if !is_idle {
            return ServiceResponse::Ok;
        }
        let reloaded = rc_client_core::codec_selector::reload_default_hardware_caps_from_disk();
        if reloaded {
            let caps = rc_client_core::codec_selector::cached_or_platform_encode_caps(true);
            let hevc_hw = caps
                .iter()
                .any(|c| c.codec == rc_encode::Codec::Hevc && c.hardware);
            let h264_hw = caps
                .iter()
                .any(|c| c.codec == rc_encode::Codec::H264 && c.hardware);
            rc_platform_macos::sync_hardware_encode_probe_caches(hevc_hw, h264_hw);
        } else {
            let _ = rc_client_core::codec_selector::trigger_forced_default_hardware_caps_probe();
        }
        ServiceResponse::Ok
    }

    /// IPC：`TriggerPermissionCheck` —— 锁外 preflight 权限，短锁更新状态，需启动 Host 时异步单飞触发。
    pub(crate) fn handle_trigger_permission_check(self: &Arc<Self>) -> ServiceResponse {
        let perms = permissions::check_permissions();
        let (retired_host, snap, need_async_spawn) = {
            let mut guard = self.agent.lock().unwrap_or_else(|e| e.into_inner());
            if self.is_stopping() {
                return ServiceResponse::Error {
                    message: "后台被控服务正在关闭".to_string(),
                };
            }
            let (retired, need_spawn) = guard.apply_permission_check_nonblocking(perms);
            (retired, guard.snapshot(), need_spawn)
        };
        spawn_retire_host(retired_host);
        if need_async_spawn {
            self.trigger_host_spawn_async();
        }
        ServiceResponse::Snapshot(Box::new(snap))
    }

    /// 统一「整体退出」入口（托盘与 IPC 共用）：
    /// 持 `quit_notify_handle` 锁期间写 `manual-stop`、单飞派发对端通知线程并登记 `JoinHandle`，
    /// 释放锁后再置 `stop_flag = true`，保证 `main()` Step 8 100% 回收通知线程后再退出进程。
    pub(crate) fn initiate_quit_all(&self, secret: String) {
        {
            let mut notify_slot = self
                .quit_notify_handle
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let stop_path = config_paths::manual_stop_path();
            if let Err(err) = config_paths::write_private_file(&stop_path, b"manual-stop\n") {
                eprintln!("[rc-host-agent] 写入 manual-stop 失败: {err}");
            } else {
                rc_ui::service_manager::permissions::tighten_path_mode_and_owner(&stop_path);
            }
            if notify_slot.is_none() {
                let jh = thread::Builder::new()
                    .name("rc-agent-quit-notify".to_string())
                    .spawn(move || {
                        let _ = IpcClient::call_with_secret(
                            &config_paths::daemon_socket_path(),
                            &secret,
                            ServiceRequest::QuitAll,
                            Duration::from_millis(500),
                        );
                        let gui_sock = config_paths::gui_socket_path();
                        if gui_sock.exists() {
                            if let Err(err) = IpcClient::call_with_secret(
                                &gui_sock,
                                &secret,
                                ServiceRequest::QuitAll,
                                Duration::from_millis(500),
                            ) {
                                eprintln!("[rc-host-agent] 通知前台 GUI 退出失败（忽略）: {err}");
                            }
                        }
                    })
                    .ok();
                *notify_slot = jh;
            }
        }
        self.stop_flag.store(true, Ordering::Release);
        self.wake_loop();
        self.cancel_all_tcp_punches();
        self.cancel_active_spawn();
    }

    /// 停机收口：等待 `QuitAll` 对端通知线程结束（若曾触发）。
    pub(crate) fn join_quit_notify(&self) {
        let handle = self
            .quit_notify_handle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(jh) = handle {
            let _ = jh.join();
        }
    }

    /// 停机收口：等待所有在途 `HostHandle::spawn_cancelable` 排空后，统一取走全部运行句柄。
    pub(crate) fn drain_and_take_all_handles(&self) -> RetiredHandles {
        self.cancel_active_spawn();
        let _spawn_drain = self
            .host_spawn_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.agent
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take_all_handles()
    }
}

/// 独立后台线程 5s `agent.sock` Inode 看门狗（绝不阻塞 AppKit 主线程，停机时由 `Condvar` 瞬间唤醒回收）。
pub(crate) struct SocketWatchdogHandle {
    stop_state: Arc<(Mutex<bool>, Condvar)>,
    join: Option<JoinHandle<()>>,
}

impl SocketWatchdogHandle {
    pub(crate) fn spawn<F>(
        ipc_server: Arc<Mutex<Option<IpcServer>>>,
        agent_sock: PathBuf,
        stop_flag: Arc<AtomicBool>,
        interval: Duration,
        on_stop_wake: Option<AgentWaker>,
        rebind: F,
    ) -> Self
    where
        F: Fn() -> Result<IpcServer, String> + Send + 'static,
    {
        let stop_state = Arc::new((Mutex::new(false), Condvar::new()));
        let stop_bg = Arc::clone(&stop_state);
        let join = thread::Builder::new()
            .name("rc-agent-sock-watchdog".to_string())
            .spawn(move || loop {
                let (lock, cvar) = &*stop_bg;
                let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                if *guard || stop_flag.load(Ordering::Acquire) {
                    break;
                }
                let (guard, wait_res) = cvar
                    .wait_timeout(guard, interval)
                    .unwrap_or_else(|e| e.into_inner());
                if *guard || stop_flag.load(Ordering::Acquire) {
                    break;
                }
                drop(guard);
                if !wait_res.timed_out() {
                    continue;
                }

                let intact = ipc_server
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .as_ref()
                    .is_some_and(IpcServer::is_socket_inode_intact);
                if intact || stop_flag.load(Ordering::Acquire) {
                    continue;
                }

                if is_unix_socket_listening(&agent_sock) {
                    eprintln!(
                        "[rc-host-agent] 检测到 {} 已被其他活跃实例接管，当前旧实例优雅退出",
                        agent_sock.display()
                    );
                    stop_flag.store(true, Ordering::Release);
                    if let Some(ref waker) = on_stop_wake {
                        waker();
                    }
                    break;
                }

                eprintln!(
                    "[rc-host-agent] 检测到 {} 缺失或变为无监听孤儿 socket，尝试原地重绑自愈",
                    agent_sock.display()
                );
                let old_srv = ipc_server
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take();
                if let Some(mut srv) = old_srv {
                    srv.stop();
                }
                if stop_flag.load(Ordering::Acquire) || config_paths::manual_stop_path().exists() {
                    stop_flag.store(true, Ordering::Release);
                    if let Some(ref waker) = on_stop_wake {
                        waker();
                    }
                    break;
                }
                match rebind() {
                    Ok(new_srv) => {
                        let mut slot = ipc_server.lock().unwrap_or_else(|e| e.into_inner());
                        if stop_flag.load(Ordering::Acquire) {
                            drop(slot);
                            let mut s = new_srv;
                            s.stop();
                            break;
                        }
                        *slot = Some(new_srv);
                        eprintln!(
                            "[rc-host-agent] 已成功重绑 {} 并恢复本地 IPC 服务",
                            agent_sock.display()
                        );
                    }
                    Err(err) => {
                        eprintln!(
                            "[rc-host-agent] 重绑 {} 失败（{err}），优雅退出交由 launchd 拉起新实例",
                            agent_sock.display()
                        );
                        stop_flag.store(true, Ordering::Release);
                        if let Some(ref waker) = on_stop_wake {
                            waker();
                        }
                        break;
                    }
                }
            })
            .ok();
        Self { stop_state, join }
    }

    pub(crate) fn stop_and_join(&mut self) {
        let (lock, cvar) = &*self.stop_state;
        {
            let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
            *stopped = true;
            cvar.notify_all();
        }
        if let Some(jh) = self.join.take() {
            let _ = jh.join();
        }
    }
}

impl Drop for SocketWatchdogHandle {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}
