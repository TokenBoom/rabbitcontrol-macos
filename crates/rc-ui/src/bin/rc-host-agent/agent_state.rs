use std::collections::{HashMap, VecDeque};
#[cfg(test)]
use std::sync::Mutex;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use rand::rngs::OsRng;
use rand::RngCore;
use rc_session::auth::OwnerTicketVerifier;
use rc_ui::app_prefs::{self, AppPrefs};
use rc_ui::auth_client::{self, AuthSessionManager};
use rc_ui::cert_manager::{self, CertManager, RcOwnerTicketVerifier};
use rc_ui::config_paths;
use rc_ui::host_bridge::{
    self, ActiveControllerSession, HostApprovalPrompt, HostHandle, HostUpdate, SessionMtlsBundle,
    UiHostConfig,
};
use rc_ui::lan_discovery::{self, LanDiscoveryHandle};
use rc_ui::metal_attach::{self, StatusBarDisplay};
use rc_ui::permissions::{self, PermissionSnapshot};
use rc_ui::server_config::{self, ServerConfig, ServerConnectionState};
use rc_ui::service_ipc::{
    ActiveControllerEntry, AgentSnapshot, DeviceControlStateEvent, IpcClient, ServiceRequest,
    ServiceSessionType,
};
use rc_ui::signal_client::{DeviceStatusEvent, DeviceWolCapabilityEvent, SignalClientHandle};

use crate::ipc_and_signal::{
    format_display_addr, resolve_host_password_mode, should_restart_signal, ExternalP2pPortLease,
    ReloadedContext, RetiredHandles,
};

pub(crate) const MAX_PENDING_DEVICE_EVENTS: usize = 64;

pub(crate) fn normalize_device_id_digits(raw: &str) -> String {
    raw.chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .collect()
}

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
    pub(crate) last_offline_disk_check: std::time::Instant,
    pub(crate) p2p_port_leases: HashMap<u64, ExternalP2pPortLease>,
    pub(crate) next_p2p_lease_id: u64,
    pub(crate) keep_awake: rc_ui::power::KeepAwakeManager,
    #[cfg(test)]
    pub(crate) signal_sync_log: Option<Arc<Mutex<Vec<Option<usize>>>>>,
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
        let keep_awake = rc_ui::power::KeepAwakeManager::new();
        if session_type != ServiceSessionType::LoginWindow {
            if let Err(err) = keep_awake.apply_mode(&prefs.keep_awake_mode) {
                eprintln!(
                    "[rc-host-agent] 启动应用防休眠失败（mode={}）：{err}",
                    prefs.keep_awake_mode
                );
            }
        }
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
            last_offline_disk_check: std::time::Instant::now(),
            p2p_port_leases: HashMap::new(),
            next_p2p_lease_id: 1,
            keep_awake,
            #[cfg(test)]
            signal_sync_log: None,
        })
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

    pub(crate) fn build_mtls_bundle(&self) -> Option<SessionMtlsBundle> {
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
        Some(SessionMtlsBundle {
            ca_cert_pem,
            cert_pem,
            key_pem,
            local_user_id: meta.user_id,
            expected_peer_device_id: None,
            expected_peer_user_id: None,
        })
    }

    pub(crate) fn start_lan(&mut self) {
        if let Some(mut old) = self.lan.take() {
            old.stop();
        }
        let mut instance_id = OsRng.next_u64();
        if instance_id == 0 {
            instance_id = 1;
        }
        let handle = LanDiscoveryHandle::spawn(instance_id, lan_discovery::local_hostname());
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

    #[must_use]
    pub(crate) fn ensure_host_state(&mut self) -> Option<HostHandle> {
        self.try_ensure_host_state().ok().flatten()
    }

    pub(crate) fn try_ensure_host_state(&mut self) -> Result<Option<HostHandle>, String> {
        self.try_ensure_host_state_with_permissions(permissions::check_permissions())
    }

    pub(crate) fn try_ensure_host_state_with_permissions(
        &mut self,
        perms: permissions::PermissionSnapshot,
    ) -> Result<Option<HostHandle>, String> {
        self.permissions = perms;
        let owner_verifier = self.build_owner_verifier();
        let allow_remote_assist = self.effective_allow_remote_assist();
        let _ = (owner_verifier.is_some(), allow_remote_assist);
        let want_host = self.is_authenticated();

        if !want_host {
            let old = self.host.take();
            self.listen_addr = None;
            self.display_addr = None;
            self.backend.clear();
            self.connected_peer = None;
            self.pending_approval = None;
            self.active_controllers.clear();
            self.degraded_permissions = false;
            self.sync_lan_advertising();
            return Ok(old);
        }

        if self.session_type == ServiceSessionType::Aqua
            && permissions::ensure_host_ready(&self.permissions).is_err()
        {
            let old = self.host.take();
            self.listen_addr = None;
            self.display_addr = None;
            self.backend = "degraded".to_string();
            self.connected_peer = None;
            self.pending_approval = None;
            self.active_controllers.clear();
            self.degraded_permissions = true;
            self.sync_lan_advertising();
            return Ok(old);
        }

        self.degraded_permissions = false;
        let mtls_bundle = self.build_mtls_bundle();
        let accept_mtls_lan = self.prefs.default_encrypt_connection;
        let file_transfer_dir = Some(self.prefs.resolved_file_transfer_dir());

        if let Some(ref host) = self.host {
            if !allow_remote_assist {
                if let Some(prompt) = self.pending_approval.take() {
                    let _ = host.respond_approval(prompt.generation, false);
                }
            }
            host.set_allow_owner_control(self.allow_owner_control);
            host.set_allow_remote_assist(allow_remote_assist);
            host.set_allow_assist_file_transfer(self.prefs.allow_assist_file_transfer);
            host.set_window_mode_allowed(self.session_type != ServiceSessionType::LoginWindow);
            host.set_owner_verifier(owner_verifier);
            host.set_mtls_config(mtls_bundle, accept_mtls_lan);
            host.set_file_transfer_dir(file_transfer_dir);
            host.set_signal_client(self.signal.clone());
            self.sync_lan_advertising();
            return Ok(None);
        }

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
            accept_mtls_lan,
            forbid_passwordless_auto_approve: self.session_type == ServiceSessionType::LoginWindow,
            file_transfer_dir,
            allow_assist_file_transfer: self.prefs.allow_assist_file_transfer,
            signal_client: self.signal.clone(),
        };

        match HostHandle::spawn(cfg) {
            Ok(handle) => {
                handle
                    .set_window_mode_allowed(self.session_type != ServiceSessionType::LoginWindow);
                let actual = handle.listen_addr();
                self.listen_addr = Some(actual.to_string());
                self.display_addr = Some(format_display_addr(actual));
                self.backend = if self.session_type == ServiceSessionType::LoginWindow {
                    "loginwindow".to_string()
                } else {
                    "sck+videotoolbox".to_string()
                };
                self.host = Some(handle);
                self.sync_lan_advertising();
                Ok(None)
            }
            Err(err) => {
                eprintln!("[rc-host-agent] 启动 HostHandle 失败: {err}");
                self.backend = "error".to_string();
                self.sync_lan_advertising();
                Err(err)
            }
        }
    }

    #[must_use]
    pub(crate) fn apply_reloaded_context(&mut self, ctx: ReloadedContext) -> RetiredHandles {
        let prev_sig_key = self.signal_identity_key();
        let prev_proxy = self.prefs.proxy.clone();
        let prev_allow_wol = self.prefs.allow_wol;
        self.server_cfg = ctx.server_cfg;
        self.prefs = ctx.prefs;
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
            self.lan.take()
        } else {
            if self.lan.is_none() {
                self.start_lan();
            } else if let Some(ref l) = self.lan {
                l.set_local_device_id(self.device_id.clone());
            }
            None
        };

        // 先收敛 host 状态与 allow_remote_assist（若 LoginWindow 下不再具备固定密码则先停机或禁用协助），
        // 再同步 password_mode 与 SignalClient 广播，消除暴露空密码或权限降级期间误宣告可协助的窗口。
        let host = self.ensure_host_state();
        if let Some(ref running_host) = self.host {
            let pw_opt = if self.password.is_empty() {
                None
            } else {
                Some(self.password.clone())
            };
            running_host.set_password_mode(
                pw_opt,
                self.session_type != ServiceSessionType::LoginWindow && !self.custom_password,
            );
        }
        let next_sig_key = self.signal_identity_key();
        let signal_state = self.signal.as_ref().map(|s| s.status().state);
        let signal = if should_restart_signal(
            self.is_authenticated(),
            &prev_sig_key,
            &next_sig_key,
            signal_state,
        ) {
            self.start_signal(ctx.local_wol_mac)
        } else {
            self.sync_signal_allow_assist();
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
        RetiredHandles { host, signal, lan }
    }

    #[must_use]
    pub(crate) fn reload_prefs(
        &mut self,
        next_prefs: AppPrefs,
        local_wol_mac: Option<String>,
    ) -> Option<HostHandle> {
        let prev_proxy = self.prefs.proxy.clone();
        let prev_allow_wol = self.prefs.allow_wol;
        self.prefs = next_prefs;
        rc_ui::proxy::set_global_proxy_config(self.prefs.proxy.clone());
        rc_ui::debug_log::set_debug_log_enabled(self.prefs.debug_log_enabled);
        if self.session_type == ServiceSessionType::LoginWindow {
            self.keep_awake.stop();
        } else if let Err(err) = self.keep_awake.apply_mode(&self.prefs.keep_awake_mode) {
            eprintln!(
                "[rc-host-agent] 重载防休眠策略失败（mode={}）：{err}",
                self.prefs.keep_awake_mode
            );
        }
        let (pw, custom) = resolve_host_password_mode(
            self.session_type,
            self.prefs.custom_host_password.clone(),
            self.custom_password,
            &self.password,
        );
        self.password = pw;
        self.custom_password = custom;
        let retired = self.ensure_host_state();
        self.sync_signal_allow_assist();
        if prev_allow_wol != self.prefs.allow_wol {
            self.sync_signal_wol(local_wol_mac);
        }
        if let Some(ref sig) = self.signal {
            sig.set_upnp_enabled(self.prefs.upnp_enabled);
            if prev_proxy != self.prefs.proxy {
                sig.trigger_reconnect("proxy_config_changed");
            }
        }
        if let Some(ref running_host) = self.host {
            let pw_opt = if self.password.is_empty() {
                None
            } else {
                Some(self.password.clone())
            };
            running_host.set_password_mode(
                pw_opt,
                self.session_type != ServiceSessionType::LoginWindow && !self.custom_password,
            );
            running_host.set_file_transfer_dir(Some(self.prefs.resolved_file_transfer_dir()));
            running_host.set_allow_assist_file_transfer(self.prefs.allow_assist_file_transfer);
        }
        retired
    }

    pub(crate) fn snapshot(&self) -> AgentSnapshot {
        AgentSnapshot {
            enabled: self.host.is_some() && self.effective_allow_remote_assist(),
            allow_assist_file_transfer: self.prefs.allow_assist_file_transfer,
            host_running: self.host.is_some(),
            listen_addr: self.listen_addr.clone(),
            display_addr: self.display_addr.clone(),
            password: self.password.clone(),
            custom_password: self.custom_password,
            backend: self.backend.clone(),
            connected_peer: self.connected_peer.clone(),
            pending_approval: self.pending_approval.clone(),
            device_id: self.device_id.clone(),
            signal_online: self.signal_online,
            session_type: self.session_type,
            degraded_permissions: self.degraded_permissions,
            permissions: self.permissions.clone(),
            upnp_status: self.signal.as_ref().map(|s| s.upnp_status()),
            active_controllers: self
                .host
                .as_ref()
                .map(|h| h.active_controllers())
                .unwrap_or_else(|| self.active_controllers.clone()),
        }
    }

    pub(crate) fn status_bar_display(&self) -> StatusBarDisplay {
        let session_label = match self.session_type {
            ServiceSessionType::LoginWindow => "登录界面托管".to_string(),
            ServiceSessionType::Aqua => "后台服务运行中".to_string(),
            ServiceSessionType::Standalone => "独立后台模式".to_string(),
        };
        let list = self
            .host
            .as_ref()
            .map(|h| h.active_controllers())
            .unwrap_or_else(|| self.active_controllers.clone());
        let active_controllers = list
            .iter()
            .map(metal_attach::format_controller_menu_label)
            .collect::<Vec<_>>();
        StatusBarDisplay {
            device_id: self.device_id.clone(),
            signal_online: self.signal_online,
            connected_peer: self.connected_peer.clone(),
            active_controllers,
            missing_permissions: self.degraded_permissions
                || (self.permissions.platform_supported && !self.permissions.host_ready),
            session_label,
        }
    }

    pub(crate) fn apply_device_status_event(&mut self, ev: &DeviceStatusEvent) -> bool {
        let Some(ref local_did) = self.device_id else {
            return false;
        };
        let norm_local = normalize_device_id_digits(local_did);
        let norm_ev = normalize_device_id_digits(&ev.device_id);
        if norm_local.is_empty() || norm_local != norm_ev {
            return false;
        }
        let changed = self.allow_owner_control != ev.allow_remote_control;
        self.allow_owner_control = ev.allow_remote_control;
        if let Some(ref host) = self.host {
            host.set_allow_owner_control(ev.allow_remote_control);
        }
        changed
    }

    pub(crate) fn enqueue_device_status_event(&mut self, ev: DeviceStatusEvent) {
        if self.pending_device_events.len() >= MAX_PENDING_DEVICE_EVENTS {
            self.pending_device_events.pop_front();
        }
        self.pending_device_events.push_back(ev);
    }

    pub(crate) fn enqueue_device_wol_event(&mut self, ev: DeviceWolCapabilityEvent) {
        if self.pending_device_wol_events.len() >= MAX_PENDING_DEVICE_EVENTS {
            self.pending_device_wol_events.pop_front();
        }
        self.pending_device_wol_events.push_back(ev);
    }

    pub(crate) fn enqueue_control_state_event(&mut self, ev: DeviceControlStateEvent) {
        if self.pending_control_state_events.len() >= MAX_PENDING_DEVICE_EVENTS {
            self.pending_control_state_events.pop_front();
        }
        self.pending_control_state_events.push_back(ev);
    }

    pub(crate) fn pump_events(&mut self) -> (bool, RetiredHandles) {
        self.prune_expired_p2p_port_leases(Instant::now());
        let mut changed = false;
        let mut retired_host = None;
        let mut revoked_reason: Option<String> = None;

        if let Some(sig) = self.signal.clone() {
            while let Some(raw_reason) = sig.try_recv_kicked_reason() {
                if let Some(zh) = rc_ui::signal_client::classify_auth_revocation_kick(&raw_reason) {
                    revoked_reason = Some(zh);
                    break;
                }
            }

            while let Some(status) = sig.try_recv_status() {
                if revoked_reason.is_some() {
                    break;
                }
                let next_online = status.state == ServerConnectionState::Connected;
                if next_online != self.signal_online {
                    self.signal_online = next_online;
                    changed = true;
                }
                if let Some(did) = status.device_id {
                    if self.device_id.as_deref() != Some(did.as_str()) {
                        self.device_id = Some(did.clone());
                        if let Some(ref lan) = self.lan {
                            lan.set_local_device_id(Some(did));
                        }
                        changed = true;
                        // device_id 首次就绪后立即同步 host 状态，避免 allow_remote_assist=false 时自控监听长期未启动。
                        if let Some(retired) = self.ensure_host_state() {
                            if let Some(mut prev) = retired_host.replace(retired) {
                                prev.stop();
                            }
                        }
                        self.sync_signal_allow_assist();
                    }
                }
            }

            while let Some(dev_ev) = sig.try_recv_device_status() {
                if revoked_reason.is_some() {
                    break;
                }
                if self.apply_device_status_event(&dev_ev) {
                    changed = true;
                }
                self.enqueue_device_status_event(dev_ev);
            }

            while let Some(wol_ev) = sig.try_recv_device_wol_status() {
                if revoked_reason.is_some() {
                    break;
                }
                self.enqueue_device_wol_event(wol_ev);
            }

            if revoked_reason.is_none() {
                for (device_id, active_controllers) in sig.drain_control_state_events() {
                    self.enqueue_control_state_event(DeviceControlStateEvent {
                        device_id,
                        active_controllers: active_controllers
                            .into_iter()
                            .map(ActiveControllerEntry::from)
                            .collect(),
                    });
                }
            }

            let reject_mtls = if revoked_reason.is_some() || self.host.is_none() {
                self.build_mtls_bundle()
                    .map(|b| b.to_relay_mtls_config(None))
            } else {
                None
            };
            while let Some(incoming) = sig.try_recv_incoming() {
                if revoked_reason.is_none() {
                    if let Some(ref host) = self.host {
                        host.offer_relay_incoming(incoming);
                        continue;
                    }
                }
                rc_ui::relay_transport::reject_relay_incoming_fast(incoming, reject_mtls.clone());
            }
        }

        if let Some(reason) = revoked_reason {
            eprintln!("[rc-host-agent] 收到服务端强制下线通知 ({reason})，清空本地凭据");
            self.current_auth().wipe_local_credentials();
            let secret = self.ipc_secret.clone();
            let _ = std::thread::Builder::new()
                .name("rc-agent-daemon-kick".to_string())
                .spawn(move || {
                    let _ = IpcClient::call_with_secret(
                        &config_paths::daemon_socket_path(),
                        &secret,
                        ServiceRequest::RefreshAuthAndCerts,
                        Duration::from_secs(2),
                    );
                });
        }

        if !self.is_authenticated()
            && (self.host.is_some() || self.signal.is_some() || self.lan.is_some())
        {
            if let Some(mut old_retired) = retired_host.take() {
                old_retired.stop();
            }
            let retired_all = self.take_all_handles();
            self.signal_online = false;
            self.device_id = None;
            self.allow_owner_control = true;
            self.pending_device_events.clear();
            self.pending_device_wol_events.clear();
            self.pending_control_state_events.clear();
            self.listen_addr = None;
            self.display_addr = None;
            self.backend.clear();
            self.connected_peer = None;
            self.pending_approval = None;
            self.active_controllers.clear();
            self.degraded_permissions = false;
            return (true, retired_all);
        }

        // 离线启动恢复兜底：若开机时无网且本地 access token 已过期，rc-daemon 恢复网络后会在后台静默刷新写入 auth.json；
        // 若 RefreshAuthAndCerts IPC 恰好赶在 agent.sock 就绪前完成，此处每 5s 仅做零网络开销的本地磁盘检测即可自动拉起托管。
        if !self.is_authenticated()
            && self.server_cfg.is_configured()
            && self.host.is_none()
            && self.signal.is_none()
            && self.lan.is_none()
            && self.last_offline_disk_check.elapsed() >= Duration::from_secs(5)
        {
            self.last_offline_disk_check = std::time::Instant::now();
            let now_sec = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            let auth = self.current_auth();
            if let Some(sess) = auth_client::load_auth_session(&auth.auth_path()) {
                if !sess.must_change_password && sess.access_expires_at_unix_sec > now_sec + 90 {
                    self.server_cfg =
                        server_config::load_from_path(&server_config::default_config_path());
                    self.prefs = app_prefs::load_from_path(&app_prefs::default_prefs_path());
                    rc_ui::proxy::set_global_proxy_config(self.prefs.proxy.clone());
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
                    if self.is_authenticated() {
                        if self.lan.is_none() {
                            self.start_lan();
                        }
                        let retired_all = RetiredHandles {
                            host: self.ensure_host_state(),
                            signal: self.start_signal(None),
                            lan: None,
                        };
                        if self.prefs.allow_wol {
                            if let Some(sig) = self.signal.clone() {
                                let _ = std::thread::Builder::new()
                                    .name("rc-agent-wol-mac".to_string())
                                    .spawn(move || {
                                        if let Some(mac) = rc_ui::platform::primary_mac_address() {
                                            let _ = sig.set_mac_addr(Some(mac));
                                        }
                                        let _ = sig.set_wol_enabled(true);
                                    });
                            }
                        }
                        self.sync_lan_advertising();
                        return (true, retired_all);
                    }
                }
            }
        }

        let allow_assist = self.effective_allow_remote_assist();
        let mut host_stopped = false;
        let mut lan_dirty = false;
        if let Some(ref host) = self.host {
            while let Some(upd) = host.try_recv_update() {
                changed = true;
                match upd {
                    HostUpdate::Listening {
                        listen_addr,
                        display_addr,
                        backend,
                    } => {
                        self.listen_addr = Some(listen_addr);
                        self.display_addr = Some(display_addr);
                        self.backend = backend;
                        self.active_controllers.clear();
                        lan_dirty = true;
                    }
                    HostUpdate::ApprovalRequested(prompt) => {
                        if !allow_assist {
                            let _ = host.respond_approval(prompt.generation, false);
                        } else {
                            self.pending_approval = Some(prompt);
                        }
                    }
                    HostUpdate::ApprovalCancelled { generation } => {
                        if self
                            .pending_approval
                            .as_ref()
                            .is_some_and(|p| p.generation == generation)
                        {
                            self.pending_approval = None;
                        }
                    }
                    HostUpdate::ClientConnected { remote_addr } => {
                        self.pending_approval = None;
                        self.connected_peer = Some(remote_addr);
                    }
                    HostUpdate::OwnerConnected {
                        caller_device_id, ..
                    } => {
                        self.pending_approval = None;
                        self.connected_peer = Some(format!("自控设备 {caller_device_id}"));
                    }
                    HostUpdate::ClientDisconnected { .. } => {
                        self.connected_peer = None;
                    }
                    HostUpdate::PasswordRotated { password } => {
                        if !self.custom_password {
                            self.password = password;
                        }
                    }
                    HostUpdate::ActiveControllersChanged { controllers } => {
                        self.active_controllers = controllers;
                    }
                    HostUpdate::Stopped => {
                        self.listen_addr = None;
                        self.display_addr = None;
                        self.backend.clear();
                        self.connected_peer = None;
                        self.pending_approval = None;
                        self.active_controllers.clear();
                        host_stopped = true;
                        lan_dirty = true;
                        break;
                    }
                    HostUpdate::Error { message, ui_error } => {
                        if let Some(ref ui) = ui_error {
                            eprintln!(
                                "[rc-host-agent] 被控端运行异常 [{}] {}: {}",
                                ui.code, ui.title, message
                            );
                        } else {
                            eprintln!("[rc-host-agent] 被控端运行异常: {message}");
                        }
                    }
                }
            }
        }
        if host_stopped {
            if let Some(old) = self.host.take() {
                if let Some(mut prev) = retired_host.replace(old) {
                    prev.stop();
                }
            }
            self.sync_signal_allow_assist();
        }
        if lan_dirty {
            self.sync_lan_advertising();
        }
        (
            changed,
            RetiredHandles {
                host: retired_host,
                signal: None,
                lan: None,
            },
        )
    }

    pub(crate) fn set_remote_assist(
        &mut self,
        enabled: bool,
    ) -> Result<(AgentSnapshot, Option<HostHandle>), String> {
        if !self.is_authenticated() {
            return Err("请先登录并完成初始化后再切换远程协助".to_string());
        }
        if enabled && self.session_type == ServiceSessionType::Aqua {
            self.permissions = permissions::check_permissions();
            permissions::ensure_host_ready(&self.permissions)?;
        }
        // 先从磁盘重读最新 prefs.json 并加跨进程锁，避免覆写前台保存的流参数/安全/端口映射/快照字段。
        let prefs_path = app_prefs::default_prefs_path();
        let prev_allow = {
            let _prefs_lock = config_paths::acquire_file_lock(&prefs_path, Duration::from_secs(3));
            let mut latest = app_prefs::load_from_path(&prefs_path);
            let prev = latest.allow_remote_assist;
            latest.allow_remote_assist = enabled;
            app_prefs::save_to_path(&prefs_path, &latest)?;
            rc_ui::service_manager::permissions::tighten_path_mode_and_owner(&prefs_path);
            self.prefs = latest;
            prev
        };
        match self.try_ensure_host_state() {
            Ok(retired) => {
                self.sync_signal_allow_assist();
                Ok((self.snapshot(), retired))
            }
            Err(err) => {
                {
                    let _prefs_lock =
                        config_paths::acquire_file_lock(&prefs_path, Duration::from_secs(3));
                    let mut reverted = app_prefs::load_from_path(&prefs_path);
                    reverted.allow_remote_assist = prev_allow;
                    let _ = app_prefs::save_to_path(&prefs_path, &reverted);
                    rc_ui::service_manager::permissions::tighten_path_mode_and_owner(&prefs_path);
                    self.prefs = reverted;
                }
                if self.host.is_none() {
                    self.backend.clear();
                }
                self.sync_lan_advertising();
                self.sync_signal_allow_assist();
                Err(err)
            }
        }
    }

    pub(crate) fn set_assist_file_transfer(
        &mut self,
        enabled: bool,
    ) -> Result<AgentSnapshot, String> {
        let prefs_path = app_prefs::default_prefs_path();
        {
            let _prefs_lock = config_paths::acquire_file_lock(&prefs_path, Duration::from_secs(3));
            let mut latest = app_prefs::load_from_path(&prefs_path);
            latest.allow_assist_file_transfer = enabled;
            app_prefs::save_to_path(&prefs_path, &latest)?;
            rc_ui::service_manager::permissions::tighten_path_mode_and_owner(&prefs_path);
            self.prefs = latest;
        }
        if let Some(ref host) = self.host {
            host.set_allow_assist_file_transfer(enabled);
        }
        Ok(self.snapshot())
    }

    pub(crate) fn set_password(
        &mut self,
        pw: Option<String>,
    ) -> Result<(String, bool, Option<HostHandle>), String> {
        let cleaned = pw.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        if let Some(ref p) = cleaned {
            if p.chars().count() > 64 || p.chars().any(|c| c.is_control() || c == '\0') {
                return Err("密码长度不能超过 64 个字符且不能包含控制字符".to_string());
            }
        }
        let persisted_pw = cleaned.clone().unwrap_or_default();
        let prefs_path = app_prefs::default_prefs_path();
        let _prefs_lock = config_paths::acquire_file_lock(&prefs_path, Duration::from_secs(3));
        let mut latest = app_prefs::load_from_path(&prefs_path);
        latest.custom_host_password = Some(persisted_pw.clone());
        app_prefs::save_to_path(&prefs_path, &latest)?;
        rc_ui::service_manager::permissions::tighten_path_mode_and_owner(&prefs_path);
        self.prefs = latest;

        self.custom_password = true;
        self.password = persisted_pw;
        let retired = self.ensure_host_state();
        self.sync_signal_allow_assist();
        if let Some(ref host) = self.host {
            let pw_opt = if self.password.is_empty() {
                None
            } else {
                Some(self.password.clone())
            };
            host.set_password_mode(pw_opt, false);
        }
        self.sync_lan_advertising();
        Ok((self.password.clone(), self.custom_password, retired))
    }

    pub(crate) fn rotate_temp_code(&mut self) -> Result<(String, bool), String> {
        if self.session_type == ServiceSessionType::LoginWindow {
            return Err("登录界面前会话不支持随机临时验证码，请使用账号免密或固定密码".to_string());
        }
        let prefs_path = app_prefs::default_prefs_path();
        let _prefs_lock = config_paths::acquire_file_lock(&prefs_path, Duration::from_secs(3));
        let mut latest = app_prefs::load_from_path(&prefs_path);
        latest.custom_host_password = None;
        app_prefs::save_to_path(&prefs_path, &latest)?;
        rc_ui::service_manager::permissions::tighten_path_mode_and_owner(&prefs_path);
        self.prefs = latest;
        let code = host_bridge::generate_temp_code();
        self.password = code.clone();
        self.custom_password = false;
        if let Some(ref host) = self.host {
            host.set_password_mode(Some(code), true);
        }
        self.sync_lan_advertising();
        Ok((self.password.clone(), false))
    }

    #[must_use]
    pub(crate) fn take_all_handles(&mut self) -> RetiredHandles {
        self.p2p_port_leases.clear();
        self.active_controllers.clear();
        if let Some(ref s) = self.signal {
            s.request_stop();
        }
        RetiredHandles {
            host: self.host.take(),
            signal: self.signal.take(),
            lan: self.lan.take(),
        }
    }
}
