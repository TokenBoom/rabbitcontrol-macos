use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use rc_session::proto::ByeReason;
use rc_ui::app_prefs::AppPrefs;
use rc_ui::auth_client::AuthSessionManager;
use rc_ui::config_paths;
use rc_ui::host_bridge::{self, HostHandle};
use rc_ui::lan_discovery::LanDiscoveryHandle;
use rc_ui::server_config::{ServerConfig, ServerConnectionState};
use rc_ui::service_ipc::{IpcClient, ServiceRequest, ServiceResponse, ServiceSessionType};
#[cfg(target_os = "macos")]
use rc_ui::service_manager;
use rc_ui::signal_client::{
    acquire_local_udp_port_for_p2p, DeviceStatusEvent, DeviceWolCapabilityEvent,
    LocalUdpPortHoldGuard, SignalClientHandle, SignalClientOptions,
};
use rc_ui::ui_error::{self, codes, ErrorPlatform};

use crate::agent_state::AgentInner;
use crate::host_lifecycle::AgentCoordinator;

pub(crate) const DEFAULT_REQUEST_CONNECT_TIMEOUT_MS: u64 = 5_000;
pub(crate) const MAX_EXTERNAL_P2P_PORT_LEASES: usize = 16;
const MIN_EXTERNAL_P2P_LEASE_TTL_MS: u64 = 5_000;
const MAX_EXTERNAL_P2P_LEASE_TTL_MS: u64 = 60_000;
const DEFAULT_EXTERNAL_P2P_LEASE_TTL_MS: u64 = 30_000;

pub(crate) struct ExternalP2pPortLease {
    pub(crate) port: u16,
    _hold: LocalUdpPortHoldGuard,
    pub(crate) expires_at: Instant,
}

fn clamp_p2p_lease_ttl(lease_ttl_ms: u64) -> Duration {
    let ms = if lease_ttl_ms == 0 {
        DEFAULT_EXTERNAL_P2P_LEASE_TTL_MS
    } else {
        lease_ttl_ms.clamp(MIN_EXTERNAL_P2P_LEASE_TTL_MS, MAX_EXTERNAL_P2P_LEASE_TTL_MS)
    };
    Duration::from_millis(ms)
}

pub(crate) fn resolve_request_connect_timeout(timeout_ms: u64) -> Duration {
    let effective_ms = if timeout_ms == 0 {
        DEFAULT_REQUEST_CONNECT_TIMEOUT_MS
    } else {
        timeout_ms.clamp(1_000, 30_000)
    };
    Duration::from_millis(effective_ms)
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct SignalIdentityKey {
    pub(crate) authenticated: bool,
    pub(crate) enabled: bool,
    pub(crate) server_host: String,
    pub(crate) signal_port: u16,
    pub(crate) relay_port: u16,
    pub(crate) use_https: bool,
    pub(crate) ca_cert_pem: Option<String>,
    pub(crate) ca_fingerprint_sha256: Option<String>,
    pub(crate) device_key: String,
    pub(crate) user_id: Option<String>,
    pub(crate) device_pubkey_hex: String,
}

impl std::fmt::Debug for SignalIdentityKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SignalIdentityKey")
            .field("authenticated", &self.authenticated)
            .field("enabled", &self.enabled)
            .field("server_host", &self.server_host)
            .field("signal_port", &self.signal_port)
            .field("relay_port", &self.relay_port)
            .field("use_https", &self.use_https)
            .field("ca_cert_pem", &self.ca_cert_pem.as_ref().map(|_| "<pem>"))
            .field("ca_fingerprint_sha256", &self.ca_fingerprint_sha256)
            .field("device_key", &"[REDACTED]")
            .field("user_id", &self.user_id)
            .field("device_pubkey_hex", &self.device_pubkey_hex)
            .finish()
    }
}

fn fetch_access_token(
    auth_slot: &RwLock<Arc<AuthSessionManager>>,
    failed_token: Option<&str>,
) -> Result<String, String> {
    let auth = auth_slot.read().unwrap_or_else(|e| e.into_inner()).clone();
    let daemon_sock = config_paths::daemon_socket_path();
    let secret_path = config_paths::ipc_secret_path();
    if daemon_sock.exists() {
        match IpcClient::call(
            &daemon_sock,
            &secret_path,
            ServiceRequest::EnsureAccessToken {
                failed_token: failed_token.map(str::to_string),
            },
            Duration::from_secs(5),
        ) {
            Ok(ServiceResponse::AuthSession(sess)) => {
                let token = sess.access_token.clone();
                auth.apply_external_session(*sess);
                return Ok(token);
            }
            Ok(ServiceResponse::ReloginRequired { message }) => {
                let _ = auth.reload_from_disk();
                return Err(message);
            }
            Ok(ServiceResponse::Error { message }) => {
                return Err(message);
            }
            Ok(_) | Err(_) => {}
        }
    }
    match failed_token {
        Some(stale) => auth
            .refresh_after_unauthorized(stale)
            .map_err(|e| format!("{e:?}")),
        None => auth
            .ensure_valid_access_token()
            .map_err(|e| format!("{e:?}")),
    }
}

pub(crate) fn should_restart_signal(
    authenticated: bool,
    prev_key: &SignalIdentityKey,
    next_key: &SignalIdentityKey,
    signal_state: Option<ServerConnectionState>,
) -> bool {
    !authenticated
        || prev_key != next_key
        || matches!(signal_state, None | Some(ServerConnectionState::Error))
}

#[derive(Default)]
pub(crate) struct RetiredHandles {
    pub(crate) hosts: Vec<HostHandle>,
    pub(crate) signal: Option<Arc<SignalClientHandle>>,
    pub(crate) lan: Option<LanDiscoveryHandle>,
}

impl RetiredHandles {
    pub(crate) fn push_host(&mut self, host: Option<HostHandle>) {
        if let Some(h) = host {
            self.hosts.push(h);
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.hosts.is_empty() && self.signal.is_none() && self.lan.is_none()
    }

    pub(crate) fn stop_all(mut self, host_bye_reason: ByeReason) {
        for mut h in self.hosts.drain(..) {
            h.stop_with_reason(host_bye_reason);
        }
        if let Some(s) = self.signal.take() {
            s.request_stop();
            if let Some(mut owned) = Arc::into_inner(s) {
                owned.stop();
            }
        }
        if let Some(mut l) = self.lan.take() {
            l.stop();
        }
    }
}

pub(crate) struct ReloadedContext {
    pub(crate) server_cfg: ServerConfig,
    pub(crate) prefs: AppPrefs,
    pub(crate) auth: Option<Arc<AuthSessionManager>>,
    pub(crate) local_wol_mac: Option<String>,
    pub(crate) local_hostname: String,
    pub(crate) lan_addrs: Vec<String>,
}

pub(crate) fn probe_local_wol_mac_if_enabled(allow_wol: bool) -> Option<String> {
    if allow_wol {
        rc_ui::platform::primary_mac_address()
    } else {
        None
    }
}

pub(crate) fn format_display_addr(actual: SocketAddr) -> String {
    host_bridge::format_display_addr(actual)
}

pub(crate) fn launch_main_gui() {
    #[cfg(target_os = "macos")]
    {
        // 防抖：短时间内连续点击菜单或 Dock Reopen 时避免重复触发唤醒/拉起线程。
        static LAST_SPAWN: std::sync::OnceLock<std::sync::Mutex<Option<Instant>>> =
            std::sync::OnceLock::new();
        let guard_slot = LAST_SPAWN.get_or_init(|| std::sync::Mutex::new(None));
        {
            let mut last = guard_slot.lock().unwrap_or_else(|e| e.into_inner());
            if last.is_some_and(|t| t.elapsed() < Duration::from_millis(600)) {
                return;
            }
            *last = Some(Instant::now());
        }

        // 卸载到短生命周期后台线程，避免 350ms 同步 IPC 阻塞 AppKit 主线程并确保 `open` 子进程被 `.status()` 回收防僵尸进程。
        let _ = std::thread::Builder::new()
            .name("rc-agent-open-gui".to_string())
            .spawn(|| {
                let gui_sock = config_paths::gui_socket_path();
                let secret_path = config_paths::ipc_secret_path();
                if gui_sock.exists()
                    && matches!(
                        IpcClient::call(
                            &gui_sock,
                            &secret_path,
                            ServiceRequest::OpenMainGui,
                            Duration::from_millis(350),
                        ),
                        Ok(ServiceResponse::Ok)
                    )
                {
                    return;
                }

                if let Some(bundle) = service_manager::locate_app_bundle() {
                    // 必须带 `-n`：否则 LaunchServices 会将同 Bundle 下的本 `rc-host-agent` 视为已运行实例，
                    // 只发 Reopen 而不真正启动 `Contents/MacOS/RabbitControl` 主界面进程。
                    let _ = std::process::Command::new("open")
                        .arg("-n")
                        .arg("-a")
                        .arg(&bundle)
                        .status();
                    return;
                }
                if let Ok(exe) = std::env::current_exe() {
                    if let Some(dir) = exe.parent() {
                        for candidate in ["RabbitControl", "rc-ui"] {
                            let bin = dir.join(candidate);
                            if bin.is_file() {
                                let _ = std::process::Command::new(bin).spawn();
                                return;
                            }
                        }
                    }
                }
            });
    }
}

pub(crate) fn resolve_host_password_mode(
    session_type: ServiceSessionType,
    custom_host_password: Option<String>,
    prev_custom: bool,
    current_pw: &str,
) -> (String, bool) {
    match rc_ui::host_password::sanitize_loaded_custom_host_password(
        custom_host_password.as_deref(),
    ) {
        // 空串明确表示「无密码（仅机主交互审批）」；LoginWindow 会在 effective_allow_remote_assist 中拒绝无密码协助。
        rc_ui::host_password::LoadedHostPassword::Passwordless => (String::new(), true),
        rc_ui::host_password::LoadedHostPassword::Custom(pw) => (pw, true),
        rc_ui::host_password::LoadedHostPassword::TempCode => {
            if session_type == ServiceSessionType::LoginWindow {
                (String::new(), false)
            } else if !prev_custom && !current_pw.is_empty() {
                (current_pw.to_string(), false)
            } else {
                (host_bridge::generate_temp_code(), false)
            }
        }
        rc_ui::host_password::LoadedHostPassword::RejectedFallback(reason) => {
            eprintln!(
                "[rc-host-agent] 历史 custom_host_password 不满足安全要求（{reason}），已 fail-closed 回退"
            );
            if session_type == ServiceSessionType::LoginWindow {
                (String::new(), false)
            } else if !prev_custom && !current_pw.is_empty() {
                (current_pw.to_string(), false)
            } else {
                (host_bridge::generate_temp_code(), false)
            }
        }
    }
}

impl AgentInner {
    pub(crate) fn signal_allow_remote_assist(&self) -> bool {
        self.host.is_some() && self.effective_allow_remote_assist()
    }

    pub(crate) fn sync_signal_allow_assist(&self) {
        if let Some(ref sig) = self.signal {
            let _ = sig.set_allow_remote_assist(self.signal_allow_remote_assist());
        }
    }

    pub(crate) fn sync_signal_wol(&self, local_mac: Option<String>) {
        if let Some(ref sig) = self.signal {
            if self.prefs.allow_wol {
                if let Some(mac) = local_mac {
                    let _ = sig.set_mac_addr(Some(mac));
                }
                let _ = sig.set_wol_enabled(true);
            } else {
                let _ = sig.set_mac_addr(None);
                let _ = sig.set_wol_enabled(false);
            }
        }
    }

    /// 将当前 `self.signal` 实时同步至运行中的 `HostHandle`（支持后启动、替换或清空信令句柄）。
    pub(crate) fn sync_host_signal_client(&self) {
        if let Some(ref host) = self.host {
            host.set_signal_client(self.signal.clone());
            #[cfg(test)]
            if let Some(ref log) = self.signal_sync_log {
                log.lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(self.signal.as_ref().map(|s| Arc::as_ptr(s) as usize));
            }
        }
    }

    #[must_use]
    pub(crate) fn start_signal(
        &mut self,
        local_mac: Option<String>,
        local_hostname: String,
        lan_addrs: Vec<String>,
    ) -> Option<Arc<SignalClientHandle>> {
        let old = self.signal.take();
        if let Some(ref o) = old {
            o.request_stop();
        }
        let authenticated = self.is_authenticated();
        if !authenticated
            || !self.server_cfg.enabled
            || self.server_cfg.server_host.trim().is_empty()
            || self.server_cfg.signal_port == 0
        {
            self.signal_online = false;
            self.bump_state_epoch();
            self.sync_host_signal_client();
            return old;
        }

        let auth_slot_provider = Arc::clone(&self.auth);
        let token_provider: rc_ui::signal_client::TokenProvider =
            Arc::new(move || fetch_access_token(&auth_slot_provider, None));
        let auth_slot_refresher = Arc::clone(&self.auth);
        let token_refresher: rc_ui::signal_client::TokenRefresher =
            Arc::new(move |stale| fetch_access_token(&auth_slot_refresher, Some(stale)));
        let options = SignalClientOptions {
            token_provider: Some(token_provider),
            token_refresher: Some(token_refresher),
            device_pubkey: Some(self.current_auth().cert_manager().device_pubkey_hex()),
            allow_remote_assist: self.signal_allow_remote_assist(),
            allow_remote_control: Some(self.allow_owner_control),
            dynamic_lan_discovery: true,
            upnp_enabled: self.prefs.upnp_enabled,
        };
        let handle = SignalClientHandle::spawn_with_options(
            self.server_cfg.clone(),
            local_hostname,
            lan_addrs,
            options,
            |_| {},
        );
        handle.set_event_waker(self.event_waker.clone());
        if self.prefs.allow_wol {
            if let Some(mac) = local_mac {
                let _ = handle.set_mac_addr(Some(mac));
            }
            let _ = handle.set_wol_enabled(true);
        } else {
            let _ = handle.set_mac_addr(None);
            let _ = handle.set_wol_enabled(false);
        }
        let power_cap = crate::power_ctrl::compute_power_control_capable(
            self.prefs.allow_remote_power,
            self.allow_owner_control,
        );
        let _ = handle.set_power_control_capable(power_cap);
        let snap = handle.status();
        self.signal_online = snap.state == ServerConnectionState::Connected;
        if let Some(did) = snap.device_id {
            self.device_id = Some(did.clone());
            if let Some(ref lan) = self.lan {
                lan.set_local_device_id(Some(did));
            }
        }
        self.signal = Some(Arc::new(handle));
        self.bump_state_epoch();
        self.sync_host_signal_client();
        old
    }

    pub(crate) fn signal_identity_key(&self) -> SignalIdentityKey {
        let auth = self.current_auth();
        SignalIdentityKey {
            authenticated: self.is_authenticated(),
            enabled: self.server_cfg.enabled,
            server_host: self.server_cfg.server_host.clone(),
            signal_port: self.server_cfg.signal_port,
            relay_port: self.server_cfg.relay_port,
            use_https: true,
            ca_cert_pem: self.server_cfg.ca_cert_pem.clone(),
            ca_fingerprint_sha256: self.server_cfg.ca_fingerprint_sha256.clone(),
            device_key: self.server_cfg.device_key.clone(),
            user_id: auth.current_session().map(|s| s.user_id),
            device_pubkey_hex: auth.cert_manager().device_pubkey_hex(),
        }
    }

    pub(crate) fn prune_expired_p2p_port_leases(&mut self, now: Instant) {
        self.p2p_port_leases.retain(|id, lease| {
            let keep = lease.expires_at > now;
            if !keep {
                eprintln!(
                    "[rc-host-agent] 跨进程 P2P UDP 端口租约已过期释放: lease_id={id}, port={}",
                    lease.port
                );
            }
            keep
        });
    }

    pub(crate) fn acquire_p2p_port_lease(
        &mut self,
        port: u16,
        lease_ttl_ms: u64,
    ) -> ServiceResponse {
        let now = Instant::now();
        self.prune_expired_p2p_port_leases(now);
        if port == 0 {
            return ServiceResponse::Error {
                message: "无效 UDP 端口号 0".to_string(),
            };
        }
        if self.p2p_port_leases.len() >= MAX_EXTERNAL_P2P_PORT_LEASES {
            return ServiceResponse::Error {
                message: format!(
                    "跨进程 P2P UDP 端口租约数已达上限（{MAX_EXTERNAL_P2P_PORT_LEASES}）"
                ),
            };
        }
        let hold = acquire_local_udp_port_for_p2p(Some(port));
        if !hold.is_holding_local_slot() {
            return ServiceResponse::Error {
                message: format!("后台进程当前未持有 UDP 端口 {port} 的探测槽位"),
            };
        }
        let mut lease_id = self.next_p2p_lease_id.max(1);
        while self.p2p_port_leases.contains_key(&lease_id) {
            lease_id = lease_id.wrapping_add(1).max(1);
        }
        self.next_p2p_lease_id = lease_id.wrapping_add(1).max(1);
        let expires_at = now + clamp_p2p_lease_ttl(lease_ttl_ms);
        self.p2p_port_leases.insert(
            lease_id,
            ExternalP2pPortLease {
                port,
                _hold: hold,
                expires_at,
            },
        );
        ServiceResponse::P2pUdpPortLease { lease_id }
    }

    pub(crate) fn renew_p2p_port_lease(
        &mut self,
        lease_id: u64,
        lease_ttl_ms: u64,
    ) -> ServiceResponse {
        let now = Instant::now();
        self.prune_expired_p2p_port_leases(now);
        let Some(lease) = self.p2p_port_leases.get_mut(&lease_id) else {
            return ServiceResponse::Error {
                message: format!("UDP 端口租约 {lease_id} 不存在或已过期"),
            };
        };
        lease.expires_at = now + clamp_p2p_lease_ttl(lease_ttl_ms);
        ServiceResponse::Ok
    }

    pub(crate) fn release_p2p_port_lease(&mut self, lease_id: u64) -> ServiceResponse {
        let _ = self.p2p_port_leases.remove(&lease_id);
        self.prune_expired_p2p_port_leases(Instant::now());
        ServiceResponse::Ok
    }
}

pub(crate) fn handle_ipc_request(
    req: ServiceRequest,
    coordinator: &Arc<AgentCoordinator>,
    secret_ipc: &str,
    session_type: ServiceSessionType,
    binary_sha_ipc: Option<&str>,
    app_ver_ipc: Option<&str>,
) -> ServiceResponse {
    // 停机门禁：一旦进入退出流程，仅允许 Ping / QuitAll / RestartForUpgrade，杜绝停机窗口泄漏 lan/signal/host。
    if coordinator.is_stopping()
        && !matches!(
            req,
            ServiceRequest::Ping | ServiceRequest::QuitAll | ServiceRequest::RestartForUpgrade
        )
    {
        return ServiceResponse::Error {
            message: "后台被控服务正在关闭".to_string(),
        };
    }

    let agent_ipc = &coordinator.agent;
    match req {
        ServiceRequest::Ping => ServiceResponse::Pong {
            pid: std::process::id(),
            session_type,
            binary_sha256: binary_sha_ipc.map(str::to_string),
            app_version: app_ver_ipc.map(str::to_string),
        },
        ServiceRequest::GetSnapshot => {
            let guard = agent_ipc.lock().unwrap_or_else(|e| e.into_inner());
            ServiceResponse::Snapshot(Box::new(guard.snapshot()))
        }
        ServiceRequest::SetRemoteAssist { enabled } => {
            coordinator.handle_set_remote_assist(enabled)
        }
        ServiceRequest::SetAssistFileTransfer { enabled } => {
            coordinator.handle_set_assist_file_transfer(enabled)
        }
        ServiceRequest::SetPassword { password } => coordinator.handle_set_password(password),
        ServiceRequest::RotateTempCode => coordinator.handle_rotate_temp_code(),
        ServiceRequest::RespondApproval { generation, accept } => {
            let guard = agent_ipc.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ref host) = guard.host {
                let _ = host.respond_approval(generation, accept);
            }
            ServiceResponse::Ok
        }
        ServiceRequest::DisconnectClient => {
            let guard = agent_ipc.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ref host) = guard.host {
                host.disconnect_client();
            }
            ServiceResponse::Ok
        }
        ServiceRequest::DisconnectControllers { session_id } => {
            let guard = agent_ipc.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ref host) = guard.host {
                let disconnected = host.disconnect_controller(session_id);
                ServiceResponse::ControllersDisconnected { disconnected }
            } else {
                ServiceResponse::Error {
                    message: "被控端服务未启动".to_string(),
                }
            }
        }
        ServiceRequest::RefreshAuthAndCerts => coordinator.handle_refresh_auth_and_certs(),
        ServiceRequest::ReloadPrefs => coordinator.handle_reload_prefs(),
        ServiceRequest::ReloadHardwareCaps => coordinator.handle_reload_hardware_caps(),
        ServiceRequest::TriggerPermissionCheck => coordinator.handle_trigger_permission_check(),
        ServiceRequest::OpenMainGui => {
            launch_main_gui();
            ServiceResponse::Ok
        }
        ServiceRequest::GetServerStatus => {
            let guard = agent_ipc.lock().unwrap_or_else(|e| e.into_inner());
            let snap = match guard.signal.as_ref() {
                Some(sig) => sig.status(),
                None => guard.server_cfg.disabled_snapshot(),
            };
            ServiceResponse::ServerStatus(Box::new(snap))
        }
        ServiceRequest::DrainDeviceStatusEvents => {
            let mut guard = agent_ipc.lock().unwrap_or_else(|e| e.into_inner());
            let events: Vec<DeviceStatusEvent> = guard.pending_device_events.drain(..).collect();
            ServiceResponse::DeviceStatusEvents(events)
        }
        ServiceRequest::DrainDeviceWolEvents => {
            let mut guard = agent_ipc.lock().unwrap_or_else(|e| e.into_inner());
            let events: Vec<DeviceWolCapabilityEvent> =
                guard.pending_device_wol_events.drain(..).collect();
            ServiceResponse::DeviceWolEvents { events }
        }
        ServiceRequest::DrainControlStateEvents => {
            let mut guard = agent_ipc.lock().unwrap_or_else(|e| e.into_inner());
            let events = guard.pending_control_state_events.drain(..).collect();
            ServiceResponse::ControlStateEvents { events }
        }
        ServiceRequest::GetPowerCapableSnapshot => {
            let guard = agent_ipc.lock().unwrap_or_else(|e| e.into_inner());
            let devices = guard
                .signal
                .as_ref()
                .map(|s| s.device_power_capable_snapshot())
                .unwrap_or_default();
            ServiceResponse::PowerCapableSnapshot { devices }
        }
        ServiceRequest::DrainPowerEvents => {
            let mut guard = agent_ipc.lock().unwrap_or_else(|e| e.into_inner());
            let device_events = guard.power.pending_device_power_events.drain(..).collect();
            let status_events = guard.power.pending_power_status_events.drain(..).collect();
            ServiceResponse::PowerEvents(rc_ui::service_ipc::PowerEventsBatch {
                device_events,
                status_events,
            })
        }
        ServiceRequest::RequestPowerAction {
            target_device_id,
            action,
            delay_secs,
            force,
            timeout_ms,
        } => {
            let Some(kind) = rc_ui::platform::PowerActionKind::parse(&action) else {
                return ServiceResponse::PowerActionError(Box::new(ui_error::resolve_ui_error(
                    codes::VALIDATION_INVALID_INPUT,
                    ErrorPlatform::Macos,
                    &[],
                    None,
                    Some("不支持的远程电源指令（仅允许 reboot 或 shutdown）".to_string()),
                )));
            };
            let sig_opt = {
                let guard = agent_ipc.lock().unwrap_or_else(|e| e.into_inner());
                guard.signal.as_ref().cloned()
            };
            let Some(sig) = sig_opt else {
                return ServiceResponse::PowerActionError(Box::new(ui_error::resolve_ui_error(
                    codes::NETWORK_UNREACHABLE,
                    ErrorPlatform::Macos,
                    &[],
                    None,
                    Some("请先在「设置 → 网络」配置并连接服务器".to_string()),
                )));
            };
            if sig.status().state != ServerConnectionState::Connected {
                return ServiceResponse::PowerActionError(Box::new(ui_error::resolve_ui_error(
                    codes::NETWORK_UNREACHABLE,
                    ErrorPlatform::Macos,
                    &[],
                    None,
                    Some("信令服务器尚未连接，暂无法发送远程电源指令".to_string()),
                )));
            }
            let timeout = resolve_request_connect_timeout(timeout_ms);
            match sig.request_power_action(&target_device_id, kind, delay_secs, force, timeout) {
                Ok(ack) => ServiceResponse::PowerActionAck(Box::new(ack)),
                Err(ui_err) => ServiceResponse::PowerActionError(Box::new(ui_err)),
            }
        }
        ServiceRequest::CancelPowerAction {
            target_device_id,
            request_id,
        } => {
            let sig_opt = {
                let guard = agent_ipc.lock().unwrap_or_else(|e| e.into_inner());
                guard.signal.as_ref().cloned()
            };
            let Some(sig) = sig_opt else {
                return ServiceResponse::Error {
                    message: "请先在「设置 → 网络」配置并连接服务器".to_string(),
                };
            };
            match sig.cancel_power_action(&target_device_id, &request_id) {
                Ok(()) => ServiceResponse::Ok,
                Err(message) => ServiceResponse::Error { message },
            }
        }
        ServiceRequest::ForceDisconnectRemoteDevice {
            device_id,
            controller_device_id,
            session_id,
        } => {
            let sig_opt = {
                let guard = agent_ipc.lock().unwrap_or_else(|e| e.into_inner());
                guard.signal.as_ref().cloned()
            };
            let Some(sig) = sig_opt else {
                return ServiceResponse::Error {
                    message: "请先在「设置 → 网络」配置并连接服务器".to_string(),
                };
            };
            if sig.status().state != ServerConnectionState::Connected {
                return ServiceResponse::Error {
                    message: "请先在「设置 → 网络」配置并连接服务器".to_string(),
                };
            }
            match sig.force_disconnect_device(
                &device_id,
                controller_device_id.as_deref(),
                session_id.as_deref(),
            ) {
                Ok(()) => ServiceResponse::Ok,
                Err(message) => ServiceResponse::Error { message },
            }
        }
        ServiceRequest::GetWolCapableSnapshot => {
            let guard = agent_ipc.lock().unwrap_or_else(|e| e.into_inner());
            let devices = guard
                .signal
                .as_ref()
                .map(|s| s.device_wol_capable_snapshot())
                .unwrap_or_default();
            ServiceResponse::WolCapableSnapshot { devices }
        }
        ServiceRequest::RequestWol {
            target_device_id,
            timeout_ms,
        } => {
            let sig_opt = {
                let guard = agent_ipc.lock().unwrap_or_else(|e| e.into_inner());
                guard.signal.as_ref().cloned()
            };
            let Some(sig) = sig_opt else {
                return ServiceResponse::WolError(Box::new(ui_error::resolve_ui_error(
                    codes::NETWORK_UNREACHABLE,
                    ErrorPlatform::Macos,
                    &[],
                    None,
                    Some("请先在「设置 → 网络」配置并连接服务器".to_string()),
                )));
            };
            if sig.status().state != ServerConnectionState::Connected {
                return ServiceResponse::WolError(Box::new(ui_error::resolve_ui_error(
                    codes::NETWORK_UNREACHABLE,
                    ErrorPlatform::Macos,
                    &[],
                    None,
                    Some("信令服务器尚未连接，暂无法发送远程开机指令".to_string()),
                )));
            }
            let timeout = resolve_request_connect_timeout(timeout_ms);
            match sig.request_wol(&target_device_id, timeout) {
                Ok(ack) => ServiceResponse::WolAck(Box::new(ack)),
                Err(ui_err) => ServiceResponse::WolError(Box::new(ui_err)),
            }
        }
        ServiceRequest::RequestConnect {
            target_id,
            timeout_ms,
            force_relay,
            takeover,
            connection_mode,
        } => {
            let sig_opt = {
                let guard = agent_ipc.lock().unwrap_or_else(|e| e.into_inner());
                guard.signal.as_ref().cloned()
            };
            let Some(sig) = sig_opt else {
                return ServiceResponse::Error {
                    message: "请先在「设置 → 网络」配置并连接服务器".to_string(),
                };
            };
            if sig.status().state != ServerConnectionState::Connected {
                return ServiceResponse::Error {
                    message: "请先在「设置 → 网络」配置并连接服务器".to_string(),
                };
            }
            let timeout = resolve_request_connect_timeout(timeout_ms);
            let effective_force_relay = force_relay
                || connection_mode
                    .as_deref()
                    .map(str::trim)
                    .is_some_and(|m| m.eq_ignore_ascii_case("tcp_relay"));
            let res = if effective_force_relay {
                sig.request_relay_with_takeover(&target_id, timeout, takeover)
            } else {
                sig.request_connect_with_options(
                    &target_id,
                    timeout,
                    takeover,
                    connection_mode.as_deref(),
                )
            };
            match res {
                Ok(grant) => ServiceResponse::from_connect_grant(grant),
                Err(message) => ServiceResponse::Error { message },
            }
        }
        ServiceRequest::CancelConnect {
            session_id,
            target_id,
        } => {
            coordinator.cancel_tcp_punch_session(&session_id);
            let sig_opt = {
                let guard = agent_ipc.lock().unwrap_or_else(|e| e.into_inner());
                guard.signal.as_ref().cloned()
            };
            if let Some(sig) = sig_opt {
                sig.send_connect_cancel(&session_id, target_id);
            }
            ServiceResponse::Ok
        }
        ServiceRequest::GetSignalProxyActive => {
            let sig_opt = {
                let guard = agent_ipc.lock().unwrap_or_else(|e| e.into_inner());
                guard.signal.as_ref().cloned()
            };
            let active = sig_opt.as_ref().is_some_and(|s| s.is_proxy_active());
            ServiceResponse::SignalProxyActive { active }
        }
        ServiceRequest::LookupLanAddrs { target_device_id } => {
            let did = target_device_id.trim();
            let addrs = if did.is_empty() {
                Vec::new()
            } else {
                let guard = agent_ipc.lock().unwrap_or_else(|e| e.into_inner());
                guard
                    .lan
                    .as_ref()
                    .map(|lan| {
                        lan.lookup_lan_addrs(did)
                            .into_iter()
                            .map(|a| a.to_string())
                            .collect()
                    })
                    .unwrap_or_default()
            };
            ServiceResponse::LanAddrs { addrs }
        }
        ServiceRequest::ProbeTcpExternalAddr {
            outbound_iface,
            timeout_ms,
        } => {
            let sig_opt = {
                let guard = agent_ipc.lock().unwrap_or_else(|e| e.into_inner());
                guard.signal.as_ref().cloned()
            };
            let Some(sig) = sig_opt else {
                return ServiceResponse::Error {
                    message: "未启用信令服务器".to_string(),
                };
            };
            let timeout = Duration::from_millis(timeout_ms.clamp(200, 4_000));
            match sig.probe_tcp_external_addr(
                outbound_iface.as_ref(),
                timeout,
                &coordinator.stop_flag,
            ) {
                Ok(outcome) => ServiceResponse::TcpProbeResult {
                    outcome: Some(outcome),
                    error: None,
                },
                Err(error) => ServiceResponse::TcpProbeResult {
                    outcome: None,
                    error: Some(error),
                },
            }
        }
        ServiceRequest::ExchangeTcpPunchCoord {
            target_id,
            session_id,
            public_tcp_addrs,
            lan_tcp_addrs,
            nonce,
            timeout_ms,
        } => {
            let sig_opt = {
                let guard = agent_ipc.lock().unwrap_or_else(|e| e.into_inner());
                guard.signal.as_ref().cloned()
            };
            let Some(sig) = sig_opt else {
                return ServiceResponse::Error {
                    message: "未启用信令服务器".to_string(),
                };
            };
            if sig.status().state != ServerConnectionState::Connected {
                return ServiceResponse::Error {
                    message: "信令服务器未连接".to_string(),
                };
            }
            let timeout = Duration::from_millis(timeout_ms.clamp(200, 5_000));
            let cancel_guard = coordinator.register_tcp_punch_cancel(&session_id);
            match sig.exchange_tcp_punch_coord(
                &target_id,
                &session_id,
                public_tcp_addrs,
                lan_tcp_addrs,
                nonce.as_deref(),
                timeout,
                cancel_guard.flag(),
            ) {
                Ok(coord) => ServiceResponse::TcpPunchCoord(Box::new(coord)),
                Err(message) => ServiceResponse::Error { message },
            }
        }
        ServiceRequest::QuitAll => {
            coordinator.initiate_quit_all(secret_ipc.to_string());
            ServiceResponse::Ok
        }
        ServiceRequest::RestartForUpgrade => {
            // 绝不写入 manual-stop：令主循环按 ByeReason::SessionSwitching 优雅退场，由 launchd 拉起新版。
            coordinator.stop_flag.store(true, Ordering::Release);
            coordinator.wake_loop();
            coordinator.cancel_all_tcp_punches();
            coordinator.cancel_active_spawn();
            ServiceResponse::Ok
        }
        ServiceRequest::AcquireP2pUdpPort { port, lease_ttl_ms } => {
            let mut guard = agent_ipc.lock().unwrap_or_else(|e| e.into_inner());
            guard.acquire_p2p_port_lease(port, lease_ttl_ms)
        }
        ServiceRequest::RenewP2pUdpPort {
            lease_id,
            lease_ttl_ms,
        } => {
            let mut guard = agent_ipc.lock().unwrap_or_else(|e| e.into_inner());
            guard.renew_p2p_port_lease(lease_id, lease_ttl_ms)
        }
        ServiceRequest::ReleaseP2pUdpPort { lease_id } => {
            let mut guard = agent_ipc.lock().unwrap_or_else(|e| e.into_inner());
            guard.release_p2p_port_lease(lease_id)
        }
        ServiceRequest::EnsureAccessToken { .. }
        | ServiceRequest::InstallVerifiedUpdate { .. }
        | ServiceRequest::GetInstallUpdateStatus
        | ServiceRequest::ExecutePowerAction { .. } => ServiceResponse::Error {
            message: "该请求仅由 rc-daemon 处理".to_string(),
        },
        ServiceRequest::ExitForUpgradeTakeover | ServiceRequest::ShowControlledPanel => {
            ServiceResponse::Error {
                message: "该请求仅由前台 gui.sock 处理".to_string(),
            }
        }
    }
}
