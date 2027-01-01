use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(test)]
use std::sync::Mutex;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use rand::rngs::OsRng;
use rand::RngCore;
use rc_session::auth::OwnerTicketVerifier;
use rc_ui::app_prefs::{self, AppPrefs};
use rc_ui::auth_client::{self, AuthSessionManager, StoredAuthSession};
use rc_ui::cert_manager::{self, CertManager, RcOwnerTicketVerifier};
use rc_ui::host_bridge::{
    self, ActiveControllerSession, HostApprovalPrompt, HostHandle, SessionMtlsBundle, UiHostConfig,
};
use rc_ui::lan_discovery::LanDiscoveryHandle;
use rc_ui::permissions::{self, PermissionSnapshot};
use rc_ui::server_config::{self, ServerConfig};
use rc_ui::service_ipc::{AgentSnapshot, DeviceControlStateEvent, ServiceSessionType};
use rc_ui::signal_client::{DeviceStatusEvent, DeviceWolCapabilityEvent, SignalClientHandle};

use crate::ipc_and_signal::{
    format_display_addr, resolve_host_password_mode, should_restart_signal, ExternalP2pPortLease,
    ReloadedContext, RetiredHandles,
};

pub(crate) const MAX_PENDING_DEVICE_EVENTS: usize = 64;
pub(crate) const HOST_RETRY_INTERVAL: Duration = Duration::from_secs(5);
/// 运行态检查磁盘设备证书序列号漂移的兜底周期（防 `rc-daemon` 续签 IPC 瞬态丢失）。
pub(crate) const CERT_SYNC_CHECK_INTERVAL: Duration = Duration::from_secs(30);
pub(crate) const OFFLINE_DISK_CHECK_INTERVAL: Duration = Duration::from_secs(5);

pub(crate) fn normalize_device_id_digits(raw: &str) -> String {
    raw.chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .collect()
}

/// 无锁三阶段 Host 启停状态转移规划。
pub(crate) enum HostTransitionPlan {
    /// 目标态不运行 Host（未登录/停机/权限降级），返回需在锁外停止的旧句柄。
    Retired(Option<HostHandle>),
    /// 既有运行中 Host 已在锁内完成热更新。
    Updated,
    /// 需在释放 `agent` 锁后调用 `HostHandle::spawn_cancelable`。
    NeedSpawn {
        cfg: UiHostConfig,
        epoch: u64,
        cancel_flag: Arc<AtomicBool>,
        cert_serial: Option<String>,
    },
}

/// 三阶段提交结果（若提交时状态已失效，需在锁外释放 `retired`）。
pub(crate) struct CommitHostOutcome {
    pub(crate) result: Result<(), String>,
    pub(crate) retired: Option<HostHandle>,
}

/// 主循环单次 `pump_events` 非阻塞返回动作（杜绝在 AppKit 主线程执行阻塞 I/O 或 `HostHandle::spawn`）。
pub(crate) struct PumpOutcome {
    pub(crate) tray_changed: bool,
    pub(crate) retired: RetiredHandles,
    pub(crate) schedule_host_retry: bool,
    pub(crate) schedule_offline_auth_check: Option<u64>,
    pub(crate) schedule_cert_sync_check: Option<u64>,
    pub(crate) revoked_wipe: Option<(Arc<AuthSessionManager>, u64, String)>,
    pub(crate) pending_power_commit: Option<crate::power_ctrl::PendingPowerCommit>,
}

pub(crate) type AgentWaker = Arc<dyn Fn() + Send + Sync>;

pub(crate) struct AgentInner {
    pub(crate) session_type: ServiceSessionType,
    pub(crate) ipc_secret: String,
    pub(crate) server_cfg: ServerConfig,
    pub(crate) prefs: AppPrefs,
    /// 使用 RwLock 包装以便保活信令连接时，token_provider 闭包能动态读取刷新后的最新 AuthSessionManager。
    pub(crate) auth: Arc<RwLock<Arc<AuthSessionManager>>>,
    pub(crate) signal: Option<Arc<SignalClientHandle>>,
    pub(crate) lan: Option<LanDiscoveryHandle>,
    pub(crate) host: Option<HostHandle>,
    pub(crate) allow_owner_control: bool,
    pub(crate) pending_device_events: VecDeque<DeviceStatusEvent>,
    pub(crate) pending_device_wol_events: VecDeque<DeviceWolCapabilityEvent>,
    pub(crate) pending_control_state_events: VecDeque<DeviceControlStateEvent>,
    pub(crate) password: String,
    pub(crate) custom_password: bool,
    pub(crate) listen_addr: Option<String>,
    pub(crate) display_addr: Option<String>,
    pub(crate) backend: String,
    pub(crate) connected_peer: Option<String>,
    pub(crate) pending_approval: Option<HostApprovalPrompt>,
    pub(crate) active_controllers: Vec<ActiveControllerSession>,
    pub(crate) device_id: Option<String>,
    pub(crate) signal_online: bool,
    pub(crate) permissions: PermissionSnapshot,
    pub(crate) degraded_permissions: bool,
    pub(crate) last_offline_disk_check: Instant,
    pub(crate) last_cert_sync_check: Instant,
    pub(crate) loaded_cert_serial: Option<String>,
    pub(crate) last_host_retry_at: Option<Instant>,
    pub(crate) state_epoch: u64,
    pub(crate) auth_epoch: u64,
    pub(crate) assist_toggle_seq: u64,
    pub(crate) active_spawn_cancel: Option<Arc<AtomicBool>>,
    pub(crate) tray_dirty: bool,
    pub(crate) event_waker: Option<AgentWaker>,
    pub(crate) p2p_port_leases: HashMap<u64, ExternalP2pPortLease>,
    pub(crate) next_p2p_lease_id: u64,
    pub(crate) power: crate::power_ctrl::AgentPowerState,
    #[cfg(test)]
    pub(crate) signal_sync_log: Option<Arc<Mutex<Vec<Option<usize>>>>>,
    #[cfg(test)]
    pub(crate) mtls_build_count: usize,
}

impl AgentInner {
    pub(crate) fn new(
        session_type: ServiceSessionType,
        ipc_secret: String,
    ) -> Result<Self, String> {
        let cfg = server_config::load_from_path(&server_config::default_config_path());
        let prefs = app_prefs::load_from_path(&app_prefs::default_prefs_path());
        rc_ui::proxy::set_global_proxy_config(prefs.proxy.clone());
        rc_ui::debug_log::set_debug_log_enabled(prefs.debug_log_enabled);
        let certs_dir = cert_manager::default_certs_dir();
        let cert_mgr = Arc::new(CertManager::load_or_init(certs_dir.clone())?);
        let auth_path = auth_client::default_auth_path();
        let auth = Arc::new(AuthSessionManager::new(
            cfg.clone(),
            auth_path.clone(),
            cert_mgr,
        ));
        let _ = auth.restore_on_startup();
        if session_type == ServiceSessionType::LoginWindow {
            rc_ui::service_manager::permissions::tighten_dir_tree_shallow(&certs_dir);
            rc_ui::service_manager::permissions::tighten_path_mode_and_owner(&auth_path);
        }

        let (password, custom_password) =
            resolve_host_password_mode(session_type, prefs.custom_host_password.clone(), false, "");
        let device_id = cfg.cached_device_id.clone();
        let permissions = permissions::check_permissions();

        Ok(Self {
            session_type,
            ipc_secret,
            server_cfg: cfg,
            prefs,
            auth: Arc::new(RwLock::new(auth)),
            signal: None,
            lan: None,
            host: None,
            allow_owner_control: true,
            pending_device_events: VecDeque::new(),
            pending_device_wol_events: VecDeque::new(),
            pending_control_state_events: VecDeque::new(),
            password,
            custom_password,
            listen_addr: None,
            display_addr: None,
            backend: String::new(),
            connected_peer: None,
            pending_approval: None,
            active_controllers: Vec::new(),
            device_id,
            signal_online: false,
            permissions,
            degraded_permissions: false,
            last_offline_disk_check: Instant::now(),
            last_cert_sync_check: Instant::now(),
            loaded_cert_serial: None,
            last_host_retry_at: None,
            state_epoch: 0,
            auth_epoch: 0,
            assist_toggle_seq: 0,
            active_spawn_cancel: None,
            tray_dirty: false,
            event_waker: None,
            p2p_port_leases: HashMap::new(),
            next_p2p_lease_id: 1,
            power: crate::power_ctrl::AgentPowerState::default(),
            #[cfg(test)]
            signal_sync_log: None,
            #[cfg(test)]
            mtls_build_count: 0,
        })
    }

    pub(crate) fn set_ipc_secret(&mut self, secret: String) {
        self.ipc_secret = secret;
    }

    pub(crate) fn set_event_waker(&mut self, waker: Option<AgentWaker>) {
        self.event_waker = waker.clone();
        if let Some(ref sig) = self.signal {
            sig.set_event_waker(waker.clone());
        }
        if let Some(ref host) = self.host {
            host.set_event_waker(waker);
        }
    }

    pub(crate) fn notify_main_loop(&self) {
        if let Some(ref waker) = self.event_waker {
            waker();
        }
    }

    pub(crate) fn mark_tray_dirty(&mut self) {
        self.tray_dirty = true;
        self.notify_main_loop();
    }

    pub(crate) fn bump_state_epoch(&mut self) {
        self.state_epoch = self.state_epoch.wrapping_add(1);
    }

    pub(crate) fn cancel_active_spawn(&self) {
        if let Some(ref flag) = self.active_spawn_cancel {
            flag.store(true, Ordering::Release);
        }
    }

    pub(crate) fn effective_allow_remote_assist(&self) -> bool {
        if self.session_type == ServiceSessionType::LoginWindow {
            // 登录窗前严格禁止无固定密码或交互弹窗的外来远程协助。
            self.prefs.allow_remote_assist && self.custom_password && !self.password.is_empty()
        } else {
            self.prefs.allow_remote_assist
        }
    }

    pub(crate) fn current_auth(&self) -> Arc<AuthSessionManager> {
        self.auth.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub(crate) fn replace_auth(&self, next: Arc<AuthSessionManager>) {
        *self.auth.write().unwrap_or_else(|e| e.into_inner()) = next;
    }

    pub(crate) fn is_authenticated(&self) -> bool {
        self.server_cfg.is_configured()
            && self
                .current_auth()
                .current_session()
                .is_some_and(|s| !s.must_change_password)
    }

    pub(crate) fn build_owner_verifier(&self) -> Option<Arc<dyn OwnerTicketVerifier>> {
        if !self.is_authenticated() {
            return None;
        }
        let auth = self.current_auth();
        let pubkey_hex = self
            .server_cfg
            .server_auth_pubkey_hex
            .clone()
            .or_else(|| auth.server_config().server_auth_pubkey_hex)?;
        let user_id = auth.current_session()?.user_id;
        let did = self
            .device_id
            .clone()
            .or_else(|| self.server_cfg.cached_device_id.clone())?;
        RcOwnerTicketVerifier::new(&pubkey_hex, user_id, did)
            .ok()
            .map(|v| Arc::new(v) as Arc<dyn OwnerTicketVerifier>)
    }

    pub(crate) fn build_mtls_bundle(&mut self) -> Option<SessionMtlsBundle> {
        self.build_mtls_bundle_with_serial().map(|(b, _)| b)
    }

    pub(crate) fn build_mtls_bundle_with_serial(&mut self) -> Option<(SessionMtlsBundle, String)> {
        #[cfg(test)]
        {
            self.mtls_build_count = self.mtls_build_count.saturating_add(1);
        }
        if !self.is_authenticated() {
            return None;
        }
        let auth = self.current_auth();
        let ca_cert_pem = self
            .server_cfg
            .ca_cert_pem
            .clone()
            .or_else(|| auth.server_config().ca_cert_pem)?;
        let user_id = auth.current_session()?.user_id;
        let cert_mgr = auth.cert_manager();
        let (cert_pem, meta) = cert_mgr.load_device_cert()?;
        if !meta.user_id.eq_ignore_ascii_case(user_id.trim()) {
            return None;
        }
        if let Some(ref did) = self.device_id {
            if meta.device_id != *did {
                return None;
            }
        }
        let key_pem = cert_mgr.tls_key_pem().ok()?;
        let serial_hex = meta.serial_hex;
        Some((
            SessionMtlsBundle {
                ca_cert_pem,
                cert_pem,
                key_pem,
                local_user_id: meta.user_id,
                expected_peer_device_id: None,
                expected_peer_user_id: None,
            },
            serial_hex,
        ))
    }

    pub(crate) fn start_lan(&mut self, local_hostname: String) {
        if let Some(mut old) = self.lan.take() {
            old.stop();
        }
        let mut instance_id = OsRng.next_u64();
        if instance_id == 0 {
            instance_id = 1;
        }
        let handle = LanDiscoveryHandle::spawn(instance_id, local_hostname);
        handle.set_local_device_id(self.device_id.clone());
        self.lan = Some(handle);
    }

    pub(crate) fn sync_lan_advertising(&self) {
        let Some(ref lan) = self.lan else {
            return;
        };
        let target = if let Some(ref host) = self.host {
            let allow = self.effective_allow_remote_assist();
            let owner_ready = self.build_owner_verifier().is_some();
            if allow || owner_ready {
                let requires_password = allow && !self.password.is_empty();
                Some((host.listen_addr().port(), requires_password))
            } else {
                None
            }
        } else {
            None
        };
        lan.set_advertising(target);
    }

    pub(crate) fn clear_host_runtime_fields(&mut self, backend_label: &str, degraded: bool) {
        self.listen_addr = None;
        self.display_addr = None;
        self.backend = backend_label.to_string();
        self.connected_peer = None;
        self.pending_approval = None;
        self.active_controllers.clear();
        self.loaded_cert_serial = None;
        self.degraded_permissions = degraded;
    }

    /// 将当前 `AgentInner` 全部运行期策略一次性同步至在途 `HostHandle`（用于热更新与 epoch 漂移对账）。
    pub(crate) fn sync_running_host_runtime_fields(&mut self) {
        let allow_remote_assist = self.effective_allow_remote_assist();
        let owner_verifier = self.build_owner_verifier();
        let (mtls_bundle, cert_serial) = match self.build_mtls_bundle_with_serial() {
            Some((bundle, serial)) => (Some(bundle), Some(serial)),
            None => (None, None),
        };
        let file_transfer_dir = Some(self.prefs.resolved_file_transfer_dir());
        let pw_opt = if self.password.is_empty() {
            None
        } else {
            Some(self.password.clone())
        };
        let auto_rotate =
            self.session_type != ServiceSessionType::LoginWindow && !self.custom_password;
        let window_mode_allowed = self.session_type != ServiceSessionType::LoginWindow;
        let allow_owner = self.allow_owner_control;
        let allow_assist_ft = self.prefs.allow_assist_file_transfer;
        let sig = self.signal.clone();

        if !allow_remote_assist {
            if let (Some(host), Some(prompt)) = (self.host.as_ref(), self.pending_approval.take()) {
                let _ = host.respond_approval(prompt.generation, false);
            }
        }

        if let Some(ref host) = self.host {
            host.set_allow_owner_control(allow_owner);
            host.set_allow_remote_assist(allow_remote_assist);
            host.set_allow_assist_file_transfer(allow_assist_ft);
            host.set_window_mode_allowed(window_mode_allowed);
            host.set_owner_verifier(owner_verifier);
            host.set_mtls_config(mtls_bundle, true);
            self.loaded_cert_serial = cert_serial;
            host.set_file_transfer_dir(file_transfer_dir);
            host.set_password_mode(pw_opt, auto_rotate);
            host.set_signal_client(sig);
        }
        self.sync_lan_advertising();
        self.sync_signal_allow_assist();
    }

    /// 无锁三阶段 Phase 1（短持 `agent` 锁 `< 1ms`）：决策退场、热更新或组装 `UiHostConfig` 交由锁外启动。
    pub(crate) fn prepare_host_transition(
        &mut self,
        perms: PermissionSnapshot,
        stopping: bool,
    ) -> HostTransitionPlan {
        self.permissions = perms;
        let want_host = !stopping && self.is_authenticated();

        if !want_host {
            self.cancel_active_spawn();
            let old = self.host.take();
            self.clear_host_runtime_fields("", false);
            self.mark_tray_dirty();
            self.sync_lan_advertising();
            self.sync_signal_allow_assist();
            return HostTransitionPlan::Retired(old);
        }

        if self.session_type == ServiceSessionType::Aqua
            && permissions::ensure_host_ready(&self.permissions).is_err()
        {
            self.cancel_active_spawn();
            let old = self.host.take();
            self.clear_host_runtime_fields("degraded", true);
            self.last_host_retry_at = Some(Instant::now());
            self.mark_tray_dirty();
            self.sync_lan_advertising();
            self.sync_signal_allow_assist();
            return HostTransitionPlan::Retired(old);
        }

        self.degraded_permissions = false;
        if self.host.is_some() {
            self.sync_running_host_runtime_fields();
            return HostTransitionPlan::Updated;
        }

        let owner_verifier = self.build_owner_verifier();
        let allow_remote_assist = self.effective_allow_remote_assist();
        let (mtls_bundle, cert_serial) = match self.build_mtls_bundle_with_serial() {
            Some((bundle, serial)) => (Some(bundle), Some(serial)),
            None => (None, None),
        };
        let file_transfer_dir = Some(self.prefs.resolved_file_transfer_dir());
        let listen_addr = host_bridge::default_host_listen_addr();
        let require_approval = self.session_type != ServiceSessionType::LoginWindow;
        let pw_opt = if self.password.is_empty() {
            None
        } else {
            Some(self.password.clone())
        };
        let cfg = UiHostConfig {
            listen_addr,
            password: pw_opt,
            approval_timeout_us: rc_session::auth::DEFAULT_AUTH_TIMEOUT_US,
            prefer_hardware: true,
            require_approval,
            auto_accept_with_password: true,
            auto_rotate_password: self.session_type != ServiceSessionType::LoginWindow
                && !self.custom_password,
            clipboard_enabled: self.session_type != ServiceSessionType::LoginWindow,
            audio_enabled: self.session_type != ServiceSessionType::LoginWindow,
            allow_owner_control: self.allow_owner_control,
            allow_remote_assist,
            owner_verifier,
            mtls_config: mtls_bundle,
            accept_mtls_lan: true,
            forbid_passwordless_auto_approve: self.session_type == ServiceSessionType::LoginWindow,
            file_transfer_dir,
            allow_assist_file_transfer: self.prefs.allow_assist_file_transfer,
            signal_client: self.signal.clone(),
        };

        let cancel_flag = Arc::new(AtomicBool::new(false));
        self.active_spawn_cancel = Some(Arc::clone(&cancel_flag));
        HostTransitionPlan::NeedSpawn {
            cfg,
            epoch: self.state_epoch,
            cancel_flag,
            cert_serial,
        }
    }

    /// 无锁三阶段 Phase 3（短持 `agent` 锁 `< 1ms`）：先做有效态总门禁（同时覆盖 `Ok` 与 `Err`），
    /// 通过后挂载句柄并执行 epoch 漂移全字段对账。
    pub(crate) fn commit_spawned_host(
        &mut self,
        res: Result<HostHandle, String>,
        spawned_epoch: u64,
        cert_serial: Option<String>,
        stopping: bool,
    ) -> CommitHostOutcome {
        self.active_spawn_cancel = None;

        if stopping || !self.is_authenticated() || self.degraded_permissions {
            return CommitHostOutcome {
                result: Err("被控端状态已变更，取消提交本次启动".to_string()),
                retired: res.ok(),
            };
        }

        if self.host.is_some() {
            return CommitHostOutcome {
                result: Ok(()),
                retired: res.ok(),
            };
        }

        match res {
            Ok(handle) => {
                handle
                    .set_window_mode_allowed(self.session_type != ServiceSessionType::LoginWindow);
                handle.set_event_waker(self.event_waker.clone());
                let actual = handle.listen_addr();
                self.listen_addr = Some(actual.to_string());
                self.display_addr = Some(format_display_addr(actual));
                self.backend = if self.session_type == ServiceSessionType::LoginWindow {
                    "loginwindow".to_string()
                } else {
                    "sck+videotoolbox".to_string()
                };
                self.loaded_cert_serial = cert_serial;
                self.host = Some(handle);
                self.mark_tray_dirty();
                if self.state_epoch != spawned_epoch {
                    self.sync_running_host_runtime_fields();
                } else {
                    self.sync_lan_advertising();
                    self.sync_signal_allow_assist();
                }
                CommitHostOutcome {
                    result: Ok(()),
                    retired: None,
                }
            }
            Err(err) => {
                eprintln!("[rc-host-agent] 启动 HostHandle 失败: {err}");
                self.backend = "error".to_string();
                self.last_host_retry_at = Some(Instant::now());
                self.mark_tray_dirty();
                self.sync_lan_advertising();
                self.sync_signal_allow_assist();
                CommitHostOutcome {
                    result: Err(err),
                    retired: None,
                }
            }
        }
    }

    /// 非阻塞提交 `RefreshAuthAndCerts` 磁盘上下文：返回需锁外停止的旧句柄以及是否应异步启动 Host。
    #[must_use]
    pub(crate) fn apply_reloaded_context_nonblocking(
        &mut self,
        ctx: ReloadedContext,
    ) -> (RetiredHandles, bool) {
        let prev_sig_key = self.signal_identity_key();
        let prev_proxy = self.prefs.proxy.clone();
        let prev_allow_wol = self.prefs.allow_wol;
        let prev_allow_assist = self.prefs.allow_remote_assist;

        self.auth_epoch = self.auth_epoch.wrapping_add(1);
        self.bump_state_epoch();
        self.mark_tray_dirty();

        self.server_cfg = ctx.server_cfg;
        self.prefs = ctx.prefs;
        if self.prefs.allow_remote_assist != prev_allow_assist {
            self.assist_toggle_seq = self.assist_toggle_seq.wrapping_add(1);
        }
        rc_ui::proxy::set_global_proxy_config(self.prefs.proxy.clone());
        if let Some(auth) = ctx.auth {
            self.replace_auth(auth);
        } else {
            self.current_auth()
                .update_server_config(self.server_cfg.clone());
        }
        let (pw, custom) = resolve_host_password_mode(
            self.session_type,
            self.prefs.custom_host_password.clone(),
            self.custom_password,
            &self.password,
        );
        self.password = pw;
        self.custom_password = custom;
        self.device_id = self.server_cfg.cached_device_id.clone();

        let lan = if !self.is_authenticated() {
            self.power.reset_and_dismiss();
            self.lan.take()
        } else {
            if self.lan.is_none() {
                self.start_lan(ctx.local_hostname.clone());
            } else if let Some(ref l) = self.lan {
                l.set_local_device_id(self.device_id.clone());
            }
            None
        };

        let mut retired = RetiredHandles {
            hosts: Vec::new(),
            signal: None,
            lan,
        };
        let mut need_async_spawn = false;

        if !self.is_authenticated() {
            self.cancel_active_spawn();
            retired.push_host(self.host.take());
            self.clear_host_runtime_fields("", false);
        } else if self.session_type == ServiceSessionType::Aqua
            && permissions::ensure_host_ready(&self.permissions).is_err()
        {
            self.cancel_active_spawn();
            retired.push_host(self.host.take());
            self.clear_host_runtime_fields("degraded", true);
            self.last_host_retry_at = Some(Instant::now());
        } else {
            self.degraded_permissions = false;
            if self.host.is_some() {
                self.sync_running_host_runtime_fields();
            } else {
                self.last_host_retry_at = Some(Instant::now());
                need_async_spawn = true;
            }
        }

        let next_sig_key = self.signal_identity_key();
        let signal_state = self.signal.as_ref().map(|s| s.status().state);
        retired.signal = if should_restart_signal(
            self.is_authenticated(),
            &prev_sig_key,
            &next_sig_key,
            signal_state,
        ) {
            self.start_signal(ctx.local_wol_mac, ctx.local_hostname, ctx.lan_addrs)
        } else {
            self.sync_signal_allow_assist();
            self.sync_signal_power_capable();
            if prev_allow_wol != self.prefs.allow_wol {
                self.sync_signal_wol(ctx.local_wol_mac);
            }
            if let Some(ref sig) = self.signal {
                sig.set_upnp_enabled(self.prefs.upnp_enabled);
                if prev_proxy != self.prefs.proxy {
                    sig.trigger_reconnect("proxy_config_changed");
                }
            }
            None
        };
        self.sync_lan_advertising();
        (retired, need_async_spawn)
    }

    /// 非阻塞提交 `ReloadPrefs`：返回需锁外停止的旧 Host 以及是否应异步启动 Host。
    #[must_use]
    pub(crate) fn reload_prefs_nonblocking(
        &mut self,
        next_prefs: AppPrefs,
        local_wol_mac: Option<String>,
    ) -> (Option<HostHandle>, bool) {
        let prev_proxy = self.prefs.proxy.clone();
        let prev_allow_wol = self.prefs.allow_wol;
        let prev_allow_assist = self.prefs.allow_remote_assist;

        self.bump_state_epoch();
        self.mark_tray_dirty();
        self.prefs = next_prefs;
        if self.prefs.allow_remote_assist != prev_allow_assist {
            self.assist_toggle_seq = self.assist_toggle_seq.wrapping_add(1);
        }
        rc_ui::proxy::set_global_proxy_config(self.prefs.proxy.clone());
        rc_ui::debug_log::set_debug_log_enabled(self.prefs.debug_log_enabled);
        let (pw, custom) = resolve_host_password_mode(
            self.session_type,
            self.prefs.custom_host_password.clone(),
            self.custom_password,
            &self.password,
        );
        self.password = pw;
        self.custom_password = custom;

        let mut retired = None;
        let mut need_async_spawn = false;
        if !self.is_authenticated() {
            self.cancel_active_spawn();
            retired = self.host.take();
            self.clear_host_runtime_fields("", false);
        } else if self.session_type == ServiceSessionType::Aqua
            && permissions::ensure_host_ready(&self.permissions).is_err()
        {
            self.cancel_active_spawn();
            retired = self.host.take();
            self.clear_host_runtime_fields("degraded", true);
            self.last_host_retry_at = Some(Instant::now());
        } else {
            self.degraded_permissions = false;
            if self.host.is_some() {
                self.sync_running_host_runtime_fields();
            } else {
                self.last_host_retry_at = Some(Instant::now());
                need_async_spawn = true;
            }
        }

        self.sync_signal_allow_assist();
        self.sync_signal_power_capable();
        if prev_allow_wol != self.prefs.allow_wol {
            self.sync_signal_wol(local_wol_mac);
        }
        if let Some(ref sig) = self.signal {
            sig.set_upnp_enabled(self.prefs.upnp_enabled);
            if prev_proxy != self.prefs.proxy {
                sig.trigger_reconnect("proxy_config_changed");
            }
        }
        self.sync_lan_advertising();
        (retired, need_async_spawn)
    }

    /// 非阻塞提交权限刷新结果：返回需锁外停止的旧 Host 以及是否应异步启动 Host。
    #[must_use]
    pub(crate) fn apply_permission_check_nonblocking(
        &mut self,
        perms: PermissionSnapshot,
    ) -> (Option<HostHandle>, bool) {
        self.permissions = perms;
        self.bump_state_epoch();
        self.mark_tray_dirty();

        if !self.is_authenticated() {
            self.cancel_active_spawn();
            let old = self.host.take();
            self.clear_host_runtime_fields("", false);
            self.sync_lan_advertising();
            self.sync_signal_allow_assist();
            return (old, false);
        }

        if self.session_type == ServiceSessionType::Aqua
            && permissions::ensure_host_ready(&self.permissions).is_err()
        {
            self.cancel_active_spawn();
            let old = self.host.take();
            self.clear_host_runtime_fields("degraded", true);
            self.last_host_retry_at = Some(Instant::now());
            self.sync_lan_advertising();
            self.sync_signal_allow_assist();
            return (old, false);
        }

        self.degraded_permissions = false;
        if self.host.is_some() {
            self.sync_running_host_runtime_fields();
            (None, false)
        } else {
            self.last_host_retry_at = Some(Instant::now());
            self.sync_lan_advertising();
            self.sync_signal_allow_assist();
            (None, true)
        }
    }

    /// 离线磁盘恢复提交（由 `config_io_lock -> agent` 保护，且外部已核验 `auth_epoch` 未变）。
    pub(crate) fn commit_offline_auth_recovery(
        &mut self,
        sess: StoredAuthSession,
        next_cfg: ServerConfig,
        next_prefs: AppPrefs,
        local_hostname: String,
        lan_addrs: Vec<String>,
    ) -> (Option<Arc<SignalClientHandle>>, RetiredHandles) {
        let prev_allow_assist = self.prefs.allow_remote_assist;
        self.auth_epoch = self.auth_epoch.wrapping_add(1);
        self.bump_state_epoch();
        self.mark_tray_dirty();

        self.server_cfg = next_cfg;
        self.prefs = next_prefs;
        if self.prefs.allow_remote_assist != prev_allow_assist {
            self.assist_toggle_seq = self.assist_toggle_seq.wrapping_add(1);
        }
        rc_ui::proxy::set_global_proxy_config(self.prefs.proxy.clone());
        let auth = self.current_auth();
        auth.update_server_config(self.server_cfg.clone());
        auth.apply_external_session(sess);
        let (pw, custom) = resolve_host_password_mode(
            self.session_type,
            self.prefs.custom_host_password.clone(),
            self.custom_password,
            &self.password,
        );
        self.password = pw;
        self.custom_password = custom;
        self.device_id = self.server_cfg.cached_device_id.clone();

        if !self.is_authenticated() {
            return (None, RetiredHandles::default());
        }
        if self.lan.is_none() {
            self.start_lan(local_hostname.clone());
        }
        let old_sig = self.start_signal(None, local_hostname, lan_addrs);
        self.last_host_retry_at = Some(Instant::now());
        self.sync_lan_advertising();
        let wol_sig = if self.prefs.allow_wol {
            self.signal.clone()
        } else {
            None
        };
        (
            wol_sig,
            RetiredHandles {
                hosts: Vec::new(),
                signal: old_sig,
                lan: None,
            },
        )
    }

    pub(crate) fn apply_prefs_after_remote_assist(&mut self, latest: AppPrefs) -> u64 {
        self.prefs = latest;
        self.bump_state_epoch();
        self.assist_toggle_seq = self.assist_toggle_seq.wrapping_add(1);
        self.mark_tray_dirty();
        if self.host.is_some() {
            self.sync_running_host_runtime_fields();
        } else {
            if self.prefs.allow_remote_assist {
                self.last_host_retry_at = Some(Instant::now());
            }
            self.sync_lan_advertising();
            self.sync_signal_allow_assist();
        }
        self.assist_toggle_seq
    }

    pub(crate) fn apply_prefs_after_assist_file_transfer(
        &mut self,
        latest: AppPrefs,
    ) -> AgentSnapshot {
        self.prefs = latest;
        self.bump_state_epoch();
        if let Some(ref host) = self.host {
            host.set_allow_assist_file_transfer(self.prefs.allow_assist_file_transfer);
        }
        self.snapshot()
    }

    pub(crate) fn apply_prefs_after_password(
        &mut self,
        latest: AppPrefs,
        persisted_pw: String,
    ) -> (String, bool, Option<HostHandle>, bool) {
        self.prefs = latest;
        self.custom_password = true;
        self.password = persisted_pw;
        self.bump_state_epoch();
        self.mark_tray_dirty();

        let mut retired = None;
        let mut need_spawn = false;
        if !self.is_authenticated() {
            self.cancel_active_spawn();
            retired = self.host.take();
            self.clear_host_runtime_fields("", false);
        } else if self.host.is_some() {
            self.sync_running_host_runtime_fields();
        } else if self.session_type != ServiceSessionType::Aqua
            || permissions::ensure_host_ready(&self.permissions).is_ok()
        {
            self.last_host_retry_at = Some(Instant::now());
            need_spawn = true;
        }
        self.sync_signal_allow_assist();
        self.sync_lan_advertising();
        (
            self.password.clone(),
            self.custom_password,
            retired,
            need_spawn,
        )
    }

    pub(crate) fn apply_prefs_after_rotate_temp_code(
        &mut self,
        latest: AppPrefs,
    ) -> (String, bool) {
        self.prefs = latest;
        let code = host_bridge::generate_temp_code();
        self.password = code.clone();
        self.custom_password = false;
        self.bump_state_epoch();
        if let Some(ref host) = self.host {
            host.set_password_mode(Some(code), true);
        }
        self.sync_lan_advertising();
        (self.password.clone(), false)
    }

    #[must_use]
    pub(crate) fn take_all_handles(&mut self) -> RetiredHandles {
        self.cancel_active_spawn();
        self.p2p_port_leases.clear();
        self.active_controllers.clear();
        self.loaded_cert_serial = None;
        if let Some(ref s) = self.signal {
            s.request_stop();
        }
        let mut retired = RetiredHandles {
            hosts: Vec::new(),
            signal: self.signal.take(),
            lan: self.lan.take(),
        };
        retired.push_host(self.host.take());
        retired
    }
}
