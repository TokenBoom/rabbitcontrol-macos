//! 会话目标解析、连接模式决策、mTLS/鉴权构建与热同步辅助。

use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rc_session::auth::{OwnerTicketSigner, OwnerTicketVerifier};
use rc_ui::app_prefs::ConnectionMode;
use rc_ui::cert_manager::{OwnerGrantPayload, RcOwnerTicketVerifier};
use rc_ui::host_bridge::SessionMtlsBundle;
#[cfg(test)]
use rc_ui::model;
use rc_ui::model::ConnectTarget;
use rc_ui::server_config::{self, ServerConnectionState};
use rc_ui::service_ipc::{ServiceRequest, ServiceResponse};
use rc_ui::signal_client::SignalClientOptions;
use rc_ui::ui_error::{self, codes, ErrorPlatform};
use tauri::{AppHandle, Manager};

#[cfg(test)]
use crate::state::{ActiveSession, ActiveSessionMeta};
use crate::state::{AppState, SessionEntry};

use super::auth::{format_auth_error, with_valid_token_in_app};
use super::error::UiCommandError;
use super::host::{sync_lan_advertising_locked, sync_prefs_from_disk_if_proxy};
use super::service_lifecycle::call_agent_ipc;

pub(super) fn resolve_session_target_meta(
    state: &AppState,
    raw_target: &str,
    parsed: &ConnectTarget,
    requested_name: Option<&str>,
) -> (String, String, Option<String>) {
    let trimmed = raw_target.trim();
    // P1-2：内部三键等价去重与 LAN->DeviceId 反查始终查询 `state.lan` 静默发现缓存，
    // 不受「侧栏是否展示局域网设备」开关（`show_lan_devices`）影响，避免 IP 与 9 位设备码重复建连。
    let peer = {
        let guard = state.lan.lock().unwrap_or_else(|e| e.into_inner());
        guard.as_ref().and_then(|lan| {
            let peers = lan.peers();
            match parsed {
                ConnectTarget::Direct(addr) => {
                    let addr_str = addr.to_string();
                    peers.into_iter().find(|p| p.addr == addr_str)
                }
                ConnectTarget::DeviceId(id) => peers
                    .into_iter()
                    .find(|p| p.device_id.as_deref() == Some(id.as_str())),
            }
        })
    };
    let relay_target_id = match parsed {
        ConnectTarget::DeviceId(id) => Some(id.clone()),
        ConnectTarget::Direct(_) => peer.as_ref().and_then(|p| p.device_id.clone()),
    };
    let device_key = match (parsed, &peer) {
        (ConnectTarget::DeviceId(id), _) => id.clone(),
        (ConnectTarget::Direct(_), Some(p)) => format!("lan:{}", p.instance_id),
        (ConnectTarget::Direct(addr), None) => addr.to_string(),
    };
    let device_name = requested_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| peer.as_ref().map(|p| p.name.clone()))
        .unwrap_or_else(|| match parsed {
            ConnectTarget::DeviceId(id) => server_config::format_device_id(id),
            ConnectTarget::Direct(addr) => addr.to_string(),
            #[allow(unreachable_patterns)]
            _ => trimmed.to_string(),
        });
    (device_key, device_name, relay_target_id)
}

/// 单次信令连接请求超时（收紧至 5 秒，降低切网或节点离线时的等待感）。
const SIGNAL_REQUEST_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// 当信令通道正处于 `Connecting`（例如刚切网恢复瞬间）时，最多短等 4 秒待信令就绪再发起请求。
const SIGNAL_CONNECTING_WAIT_CAP: Duration = Duration::from_secs(4);

/// 后台代理模式下（`signal_client == None`）为 `UiSessionConfig` 构建跨进程信令代理句柄。
pub(super) fn build_session_signaling_proxy(
    state: &AppState,
    signal_client: &Option<Arc<rc_ui::signal_client::SignalClientHandle>>,
) -> Option<Arc<dyn rc_ui::session_bridge::SessionSignalingProxy>> {
    if signal_client.is_none() && state.is_service_proxy() {
        Some(Arc::new(
            rc_ui::service_ipc::AgentIpcSignalingProxy::default_agent(),
        ))
    } else {
        None
    }
}

/// 当已获取 `ConnectGrant` 但在 `SessionHandle` 接管前取消或失败时，向服务端补发 `ConnectCancel`。
pub(super) fn send_connect_cancel_for_grant(
    state: &AppState,
    grant: &rc_ui::signal_client::ConnectGrant,
) {
    let sid = grant.session_id.trim();
    if sid.is_empty() {
        return;
    }
    let target_id = {
        let t = grant.target_id.trim();
        (!t.is_empty()).then(|| t.to_string())
    };
    if state.is_service_proxy() {
        use rc_ui::session_bridge::SessionSignalingProxy;
        rc_ui::service_ipc::AgentIpcSignalingProxy::default_agent()
            .send_connect_cancel(sid, target_id);
        return;
    }
    let client = {
        let rt = state.server.lock().unwrap_or_else(|e| e.into_inner());
        rt.signal_client.as_ref().cloned()
    };
    if let Some(client) = client {
        client.send_connect_cancel(sid, target_id);
    }
}

/// RAII 守卫：在 `resolve_endpoint_and_grant` 返回 `ConnectGrant` 后直至 `SessionHandle::try_spawn_with_surface`
/// 成功接管前，若经任意早退/取消/失败分支退出，析构时自动向服务端补发 `ConnectCancel`。
pub(super) struct ConnectGrantCancelGuard<'a> {
    state: &'a AppState,
    grant: Option<rc_ui::signal_client::ConnectGrant>,
}

impl<'a> ConnectGrantCancelGuard<'a> {
    pub(super) fn new(
        state: &'a AppState,
        grant: Option<&rc_ui::signal_client::ConnectGrant>,
    ) -> Self {
        Self {
            state,
            grant: grant.cloned(),
        }
    }

    pub(super) fn disarm(&mut self) {
        self.grant = None;
    }
}

impl Drop for ConnectGrantCancelGuard<'_> {
    fn drop(&mut self) {
        if let Some(ref grant) = self.grant {
            send_connect_cancel_for_grant(self.state, grant);
        }
    }
}

pub(super) async fn resolve_endpoint_and_grant(
    state: &AppState,
    entry: Option<&Arc<SessionEntry>>,
    target: ConnectTarget,
    connection_mode: ConnectionMode,
    takeover: bool,
    expected_epoch: Option<u64>,
) -> Result<(SocketAddr, Option<rc_ui::signal_client::ConnectGrant>), String> {
    let force_relay = connection_mode == ConnectionMode::TcpRelay;
    let mode_str = connection_mode.as_str().to_string();
    let is_cancelled = || -> bool {
        match (entry, expected_epoch) {
            (Some(e), Some(ep)) => e.open_epoch.load(Ordering::Acquire) != ep,
            _ => false,
        }
    };
    match target {
        ConnectTarget::Direct(addr) => Ok((addr, None)),
        ConnectTarget::DeviceId(target_id) => {
            if state.is_service_proxy() {
                let wait_deadline = Instant::now() + SIGNAL_CONNECTING_WAIT_CAP;
                loop {
                    if is_cancelled() {
                        return Err("连接请求已取消".to_string());
                    }
                    let srv_state = tauri::async_runtime::spawn_blocking(|| {
                        match call_agent_ipc(
                            ServiceRequest::GetServerStatus,
                            Duration::from_millis(350),
                        ) {
                            Ok(ServiceResponse::ServerStatus(s)) => Some(s.state),
                            _ => None,
                        }
                    })
                    .await
                    .ok()
                    .flatten();
                    if srv_state != Some(ServerConnectionState::Connecting)
                        || Instant::now() >= wait_deadline
                    {
                        break;
                    }
                    let _ = tauri::async_runtime::spawn_blocking(|| {
                        std::thread::sleep(Duration::from_millis(150));
                    })
                    .await;
                }
                if is_cancelled() {
                    return Err("连接请求已取消".to_string());
                }
                let timeout_ms = SIGNAL_REQUEST_CONNECT_TIMEOUT.as_millis() as u64;
                let mode_for_ipc = mode_str.clone();
                let grant = tauri::async_runtime::spawn_blocking(move || {
                    match call_agent_ipc(
                        ServiceRequest::RequestConnect {
                            target_id,
                            timeout_ms,
                            force_relay,
                            takeover,
                            connection_mode: Some(mode_for_ipc),
                        },
                        SIGNAL_REQUEST_CONNECT_TIMEOUT + Duration::from_secs(2),
                    )? {
                        resp @ (ServiceResponse::ConnectGrant(_)
                        | ServiceResponse::ConnectGrantEx { .. }) => resp
                            .into_connect_grant()
                            .ok_or_else(|| "后台服务返回异常连接应答".to_string()),
                        ServiceResponse::Error { message } => Err(message),
                        other => Err(format!("后台服务返回异常连接应答: {other:?}")),
                    }
                })
                .await
                .map_err(|e| format!("发起中继连接任务异常：{e}"))??;
                if is_cancelled() {
                    send_connect_cancel_for_grant(state, &grant);
                    return Err("连接请求已取消".to_string());
                }
                return Ok((SocketAddr::from(([0, 0, 0, 0], 0)), Some(grant)));
            }
            let client = {
                let rt = state.server.lock().unwrap_or_else(|e| e.into_inner());
                rt.signal_client.as_ref().cloned()
            };
            let Some(client) = client else {
                return Err("请先在「设置 → 网络」配置并连接服务器".to_string());
            };
            if client.status().state == ServerConnectionState::Connecting {
                let wait_deadline = Instant::now() + SIGNAL_CONNECTING_WAIT_CAP;
                while client.status().state == ServerConnectionState::Connecting
                    && Instant::now() < wait_deadline
                {
                    if is_cancelled() {
                        return Err("连接请求已取消".to_string());
                    }
                    let _ = tauri::async_runtime::spawn_blocking(|| {
                        std::thread::sleep(Duration::from_millis(100));
                    })
                    .await;
                }
            }
            if is_cancelled() {
                return Err("连接请求已取消".to_string());
            }
            if client.status().state != ServerConnectionState::Connected {
                return Err("请先在「设置 → 网络」配置并连接服务器".to_string());
            }
            let grant = tauri::async_runtime::spawn_blocking(move || {
                if force_relay {
                    client.request_relay_with_takeover(
                        &target_id,
                        SIGNAL_REQUEST_CONNECT_TIMEOUT,
                        takeover,
                    )
                } else {
                    client.request_connect_with_options(
                        &target_id,
                        SIGNAL_REQUEST_CONNECT_TIMEOUT,
                        takeover,
                        Some(&mode_str),
                    )
                }
            })
            .await
            .map_err(|e| format!("发起中继连接任务异常：{e}"))??;
            if is_cancelled() {
                send_connect_cancel_for_grant(state, &grant);
                return Err("连接请求已取消".to_string());
            }
            Ok((SocketAddr::from(([0, 0, 0, 0], 0)), Some(grant)))
        }
    }
}

pub(super) fn local_device_id_snapshot(state: &AppState) -> Option<String> {
    let rt = state.server.lock().unwrap_or_else(|e| e.into_inner());
    rt.current_status()
        .device_id
        .or_else(|| rt.config.cached_device_id.clone())
        .or_else(|| state.auth.server_config().cached_device_id)
}

pub(super) fn build_session_mtls_bundle(
    state: &AppState,
    expected_peer_device_id: Option<String>,
    expected_peer_user_id: Option<String>,
) -> Option<SessionMtlsBundle> {
    let ca_cert_pem = {
        let rt = state.server.lock().unwrap_or_else(|e| e.into_inner());
        rt.config
            .ca_cert_pem
            .clone()
            .or_else(|| state.auth.server_config().ca_cert_pem)
    }?;
    let current_uid = state.auth.current_session()?.user_id;
    let local_did = local_device_id_snapshot(state);
    let cert_mgr = state.auth.cert_manager();
    let (cert_pem, meta) = cert_mgr.load_device_cert()?;
    if !meta.user_id.eq_ignore_ascii_case(current_uid.trim()) {
        return None;
    }
    if let Some(ref did) = local_did {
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
        expected_peer_device_id,
        expected_peer_user_id,
    })
}

pub(crate) fn build_relay_reject_mtls(
    state: &AppState,
) -> Option<rc_ui::relay_transport::RelayMtlsConfig> {
    build_session_mtls_bundle(state, None, None).map(|b| b.to_relay_mtls_config(None))
}

pub(super) fn build_owner_verifier(state: &AppState) -> Option<Arc<dyn OwnerTicketVerifier>> {
    let server_auth_pubkey_hex = {
        let rt = state.server.lock().unwrap_or_else(|e| e.into_inner());
        rt.config
            .server_auth_pubkey_hex
            .clone()
            .or_else(|| state.auth.server_config().server_auth_pubkey_hex)
    }?;
    let user_id = state.auth.current_session()?.user_id;
    let local_device_id = local_device_id_snapshot(state)?;
    RcOwnerTicketVerifier::new(&server_auth_pubkey_hex, user_id, local_device_id)
        .ok()
        .map(|v| Arc::new(v) as Arc<dyn OwnerTicketVerifier>)
}

pub(super) fn build_signal_client_options(state: &AppState) -> SignalClientOptions {
    let auth = Arc::clone(&state.auth);
    let token_provider: rc_ui::signal_client::TokenProvider =
        Arc::new(move || auth.ensure_valid_access_token().map_err(format_auth_error));
    let auth_refresh = Arc::clone(&state.auth);
    let token_refresher: rc_ui::signal_client::TokenRefresher = Arc::new(move |stale| {
        auth_refresh
            .refresh_after_unauthorized(stale)
            .map_err(format_auth_error)
    });
    let device_pubkey = Some(state.auth.cert_manager().device_pubkey_hex());
    let prefs_snap = sync_prefs_from_disk_if_proxy(state);
    let allow_remote_assist = prefs_snap.allow_remote_assist;
    let upnp_enabled = prefs_snap.upnp_enabled;
    let allow_remote_control = state
        .host
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .allow_owner_control;
    SignalClientOptions {
        token_provider: Some(token_provider),
        token_refresher: Some(token_refresher),
        device_pubkey,
        allow_remote_assist,
        allow_remote_control: Some(allow_remote_control),
        dynamic_lan_discovery: true,
        upnp_enabled,
    }
}

pub(super) fn normalize_device_id_for_match(raw: &str) -> String {
    raw.chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .collect()
}

/// 若收到的 `DeviceStatusChanged` 指向本机设备，则热同步本机 `HostRuntime` 与活跃 `HostHandle` 的
/// `allow_owner_control` 门控状态（防止远端 REST `PATCH` 关闭本机远控后局域网直连仍放行）。
pub(crate) fn apply_local_device_status_policy(
    state: &AppState,
    ev: &rc_ui::signal_client::DeviceStatusEvent,
) -> bool {
    let Some(local_did) = local_device_id_snapshot(state) else {
        return false;
    };
    let norm_local = normalize_device_id_for_match(&local_did);
    let norm_ev = normalize_device_id_for_match(&ev.device_id);
    if norm_local.is_empty() || norm_local != norm_ev {
        return false;
    }
    {
        let mut host = state.host.lock().unwrap_or_else(|e| e.into_inner());
        host.allow_owner_control = ev.allow_remote_control;
        if let Some(handle) = host.handle.as_ref() {
            handle.set_allow_owner_control(ev.allow_remote_control);
        }
    }
    if !state.is_service_proxy() {
        let sig = state
            .server
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .signal_client
            .as_ref()
            .cloned();
        if let Some(sig) = sig {
            let capable =
                crate::main_app::power_standalone::compute_standalone_power_capable(state);
            let _ = sig.set_power_control_capable(capable);
        }
    }
    true
}

/// 将最新的 `allow_remote_assist` / `allow_assist_file_transfer` / `allow_owner_control` / `OwnerTicketVerifier` / `mTLS` 策略热同步至正在运行的被控端监听服务。
pub(crate) fn refresh_host_security_runtime(state: &AppState) {
    let (allow_remote_assist, allow_assist_file_transfer) = {
        let prefs = state.prefs.lock().unwrap_or_else(|e| e.into_inner());
        (prefs.allow_remote_assist, prefs.allow_assist_file_transfer)
    };
    let owner_verifier = build_owner_verifier(state);
    let mtls_bundle = build_session_mtls_bundle(state, None, None);
    let accept_mtls_lan = true;
    let mut host = state.host.lock().unwrap_or_else(|e| e.into_inner());
    host.allow_remote_assist = allow_remote_assist;
    if let Some(handle) = host.handle.as_ref() {
        handle.set_allow_owner_control(host.allow_owner_control);
        handle.set_allow_remote_assist(allow_remote_assist);
        handle.set_allow_assist_file_transfer(allow_assist_file_transfer);
        handle.set_owner_verifier(owner_verifier);
        handle.set_mtls_config(mtls_bundle, accept_mtls_lan);
    }
    sync_lan_advertising_locked(state, &host);
}

pub(super) fn sync_assist_state_to_server(app: &AppHandle, state: &AppState, allow: bool) {
    let signal_client = {
        let rt = state.server.lock().unwrap_or_else(|e| e.into_inner());
        rt.signal_client.as_ref().cloned()
    };
    if let Some(client) = signal_client {
        let _ = client.set_allow_remote_assist(allow);
    }
    if let Some(device_id) = local_device_id_snapshot(state) {
        let app_bg = app.clone();
        let _ = std::thread::Builder::new()
            .name("rc-sync-assist-rest".to_string())
            .spawn(move || {
                let st_bg = app_bg.state::<AppState>();
                let _ = with_valid_token_in_app(&app_bg, &st_bg, |client, token| {
                    client.set_device_allow_remote_assist(token, &device_id, allow)
                });
            });
    }
}

pub(super) struct PreparedSessionSecurity {
    pub(super) mtls_config: Option<SessionMtlsBundle>,
    pub(super) owner_grant: Option<OwnerGrantPayload>,
    pub(super) owner_signer: Option<Arc<dyn OwnerTicketSigner>>,
    pub(super) lan_direct_addr: Option<SocketAddr>,
    pub(super) lan_direct_addrs: Vec<SocketAddr>,
}

pub(super) fn prepare_session_security(
    state: &AppState,
    relay_target_id: Option<&str>,
    relay_grant: Option<&rc_ui::signal_client::ConnectGrant>,
    force_relay: bool,
    _encrypt_connection: bool,
) -> Result<PreparedSessionSecurity, UiCommandError> {
    let lan_direct_addrs = if !force_relay {
        relay_target_id
            .map(|did| {
                let lan = state.lan.lock().unwrap_or_else(|e| e.into_inner());
                lan.as_ref()
                    .map(|h| h.lookup_lan_addrs(did))
                    .unwrap_or_default()
            })
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let lan_direct_addr = lan_direct_addrs.first().copied();

    let owner_grant = relay_grant.and_then(|g| g.owner_grant.clone());
    let owner_signer = match owner_grant.as_ref() {
        Some(grant) => Some(Arc::new(
            state
                .auth
                .cert_manager()
                .create_owner_ticket_signer(grant.clone())
                .map_err(|e| {
                    UiCommandError::from_ui_error(ui_error::resolve_ui_error(
                        codes::PKI_ERROR,
                        ErrorPlatform::Macos,
                        &[],
                        None,
                        Some(format!("构造本人自控签名器失败：{e}")),
                    ))
                })?,
        ) as Arc<dyn OwnerTicketSigner>),
        None => None,
    };

    if relay_target_id.is_none() {
        return Err(UiCommandError::from_validation_error(
            "仅支持通过 9 位设备码建立 mTLS 加密连接",
        ));
    }

    let expected_peer_user_id = if owner_grant.is_some() {
        state.auth.current_session().map(|s| s.user_id)
    } else {
        None
    };
    let mtls_config = build_session_mtls_bundle(
        state,
        relay_target_id.map(str::to_string),
        expected_peer_user_id,
    );

    if mtls_config.is_none() {
        return Err(UiCommandError::from_ui_error(ui_error::resolve_ui_error(
            codes::PKI_CERT_MISSING,
            ErrorPlatform::Macos,
            &[],
            None,
            Some(
                "本机设备证书或服务器 Root CA 未就绪，请先在「设置 → 安全」续签设备证书"
                    .to_string(),
            ),
        )));
    }

    Ok(PreparedSessionSecurity {
        mtls_config,
        owner_grant,
        owner_signer,
        lan_direct_addr,
        lan_direct_addrs,
    })
}

#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn resolve_connection_mode(
    force_relay: bool,
    requested: Option<&str>,
    persisted: ConnectionMode,
) -> ConnectionMode {
    if force_relay {
        return ConnectionMode::TcpRelay;
    }
    requested
        .and_then(ConnectionMode::parse_lossy)
        .unwrap_or(persisted)
}

/// 解析本次会话实际使用的连接路由模式：
/// - 若本次请求显式传了 `force_relay: true` 或有效的 `connection_mode`，优先采用本次显式模式；
/// - 否则使用全局持久化偏好 `persisted`，但若目标为纯 IP 直连（`ConnectTarget::Direct` 且无
///   `relay_target_id`）且全局偏好为 `TcpRelay`，本次自动回退为 `ConnectionMode::Auto`（允许直连，
///   不锁死纯 IP 且不覆盖全局偏好）。
pub(super) fn resolve_connection_mode_for_target(
    force_relay: bool,
    requested: Option<&str>,
    persisted: ConnectionMode,
    parsed: &ConnectTarget,
    relay_target_id: Option<&str>,
) -> ConnectionMode {
    let explicit_mode = if force_relay {
        Some(ConnectionMode::TcpRelay)
    } else {
        requested.and_then(ConnectionMode::parse_lossy)
    };
    match explicit_mode {
        Some(mode) => mode,
        None => {
            if persisted == ConnectionMode::TcpRelay
                && matches!(parsed, ConnectTarget::Direct(_))
                && relay_target_id.is_none()
            {
                ConnectionMode::Auto
            } else {
                persisted
            }
        }
    }
}

pub(super) fn connection_mode_label(mode: ConnectionMode) -> &'static str {
    match mode {
        ConnectionMode::Auto => "自动模式",
        ConnectionMode::P2pOnly => "仅 P2P",
        ConnectionMode::TcpRelay => "TCP Relay",
    }
}

pub(super) fn effective_target_for_mode(
    parsed: ConnectTarget,
    relay_target_id: Option<&str>,
    mode: ConnectionMode,
) -> Result<ConnectTarget, String> {
    if mode == ConnectionMode::TcpRelay {
        match (&parsed, relay_target_id) {
            (ConnectTarget::DeviceId(_), _) => Ok(parsed),
            (ConnectTarget::Direct(_), Some(id)) => Ok(ConnectTarget::DeviceId(id.to_string())),
            (ConnectTarget::Direct(_), None) => Err(
                "直连地址未绑定 9 位设备码，无法强制开启 TCP 中继；请使用对方 9 位设备码连接"
                    .to_string(),
            ),
        }
    } else {
        Ok(parsed)
    }
}

#[cfg(test)]
pub(super) fn is_same_session_target(
    active_meta: &ActiveSessionMeta,
    raw_target: &str,
    parsed: &ConnectTarget,
    device_key: &str,
    relay_target_id: Option<&str>,
) -> bool {
    let active_key = active_meta.device_key.trim();
    let next_key = device_key.trim();
    if !active_key.is_empty() && !next_key.is_empty() && active_key == next_key {
        return true;
    }
    let active_did = active_meta
        .relay_target_id
        .as_deref()
        .map(normalize_device_id_for_match)
        .filter(|s| !s.is_empty())
        .or_else(|| match model::parse_connect_input(&active_meta.target) {
            Ok(ConnectTarget::DeviceId(id)) => Some(normalize_device_id_for_match(&id)),
            _ => None,
        });
    let next_did = relay_target_id
        .map(normalize_device_id_for_match)
        .filter(|s| !s.is_empty())
        .or_else(|| match parsed {
            ConnectTarget::DeviceId(id) => Some(normalize_device_id_for_match(id)),
            ConnectTarget::Direct(_) => None,
        });
    if let (Some(a), Some(b)) = (active_did.as_deref(), next_did.as_deref()) {
        if a == b {
            return true;
        }
    }
    let active_target = active_meta.target.trim();
    let next_target = raw_target.trim();
    if !active_target.is_empty() && !next_target.is_empty() {
        if active_target == next_target {
            return true;
        }
        if let Ok(active_parsed) = model::parse_connect_input(active_target) {
            if active_parsed == *parsed {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
pub(super) fn can_reuse_headless_session<H>(
    active: &ActiveSession<H>,
    raw_target: &str,
    parsed: &ConnectTarget,
    device_key: &str,
    relay_target_id: Option<&str>,
) -> bool {
    !active.disconnecting
        && !active.watch_only
        && is_same_session_target(
            &active.meta,
            raw_target,
            parsed,
            device_key,
            relay_target_id,
        )
}
