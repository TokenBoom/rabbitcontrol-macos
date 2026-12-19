//! 首次启动双阶强门禁、账号认证、Token 保活与登出清理 IPC 命令。

use std::path::Path;
use std::time::Duration;

use rc_ui::auth_client::{AuthClientError, AuthHttpClient, AuthSessionManager, BindDeviceRequest};
use rc_ui::config_paths;
use rc_ui::host_bridge::HostUpdate;
use rc_ui::lan_discovery::{self};
use rc_ui::server_config::{self, ServerConfig};
use rc_ui::service_ipc::{IpcClient, ServiceRequest, ServiceResponse};
use rc_ui::ui_error::{self, codes, ErrorPlatform, IntoUiError, UiError};
use tauri::{AppHandle, Emitter, Manager};

use crate::state::{AppGateState, AppState, GateStatusSnapshot};
use crate::window;

use super::error::UiCommandError;
use super::host::{
    auto_start_host_if_permitted, stop_host_service_with_cancelled, sync_prefs_from_disk_if_proxy,
    sync_standalone_status_bar,
};
use super::server_prefs::{
    get_server_config_inner, reap_signal_client_async, start_signal_client_if_enabled,
    stop_signal_client_for_logout, sync_running_host_signal_client,
};
use super::service_lifecycle::{
    notify_background_services_reload, notify_background_services_reload_sync,
};
use super::session::{default_true, disconnect_all_sessions};
use super::session_routing::{local_device_id_snapshot, refresh_host_security_runtime};

/// 探测并保存服务器配置请求负载。
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProbeAndSaveServerRequest {
    /// 服务器域名、IP 或 `host:port`。
    pub server_host: String,
    /// HTTP/HTTPS API 端口（默认 `21118`）。
    #[serde(default)]
    pub api_port: Option<u16>,
    /// 信令端口（默认 `21116`）。
    #[serde(default)]
    pub signal_port: Option<u16>,
    /// 中继端口（默认 `21117`）。
    #[serde(default)]
    pub relay_port: Option<u16>,
    /// API 通信是否使用 HTTPS（默认 `true`）。
    #[serde(default = "default_true")]
    pub use_https: bool,
    /// 可选期望 Root CA SHA-256 指纹（用于 TOFU 二次确认锁定）。
    #[serde(default)]
    pub expected_ca_fingerprint_sha256: Option<String>,
    /// 是否将探测成功的配置与 CA 锚定保存至 `server.json`（默认 `true`）。
    #[serde(default = "default_true")]
    pub save: bool,
}

/// 探测并保存服务器响应负载。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProbeServerResponse {
    /// 规范化后的服务器主机名或 IP。
    pub server_host: String,
    /// API 端口。
    pub api_port: u16,
    /// 信令端口。
    pub signal_port: u16,
    /// 中继端口。
    pub relay_port: u16,
    /// 是否启用 HTTPS。
    pub use_https: bool,
    /// 服务端健康状态。
    pub status: String,
    /// 服务端版本号。
    pub version: String,
    /// 探测往返延迟（毫秒）。
    pub latency_ms: u64,
    /// 服务端是否启用了 TLS。
    pub tls_enabled: bool,
    /// Root CA 证书 SHA-256 指纹。
    pub ca_fingerprint_sha256: Option<String>,
    /// TLS 叶子证书 SHA-256 指纹。
    pub tls_leaf_fingerprint_sha256: Option<String>,
    /// 服务端是否开放自助注册。
    pub allow_registration: bool,
    /// 本次是否已持久化保存。
    pub saved: bool,
    /// 最新门禁状态快照。
    pub gate_status: GateStatusSnapshot,
}

/// 认证公共配置响应。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthConfigView {
    /// 是否开放自助注册。
    pub allow_registration: bool,
}

/// 邮箱登录请求负载。
#[derive(Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthLoginRequest {
    /// 登录邮箱。
    pub email: String,
    /// 登录密码。
    pub password: String,
}

impl std::fmt::Debug for AuthLoginRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthLoginRequest")
            .field("email", &self.email)
            .field("password", &"[REDACTED]")
            .finish()
    }
}

/// 邮箱注册请求负载。
#[derive(Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthRegisterRequest {
    /// 注册邮箱。
    pub email: String,
    /// 登录密码。
    pub password: String,
    /// 可选显示名称。
    #[serde(default)]
    pub display_name: Option<String>,
}

impl std::fmt::Debug for AuthRegisterRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthRegisterRequest")
            .field("email", &self.email)
            .field("password", &"[REDACTED]")
            .field("display_name", &self.display_name)
            .finish()
    }
}

/// 修改密码请求负载。
#[derive(Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthChangePasswordRequest {
    /// 当前密码。
    pub current_password: String,
    /// 新密码。
    pub new_password: String,
}

impl std::fmt::Debug for AuthChangePasswordRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthChangePasswordRequest")
            .field("current_password", &"[REDACTED]")
            .field("new_password", &"[REDACTED]")
            .finish()
    }
}

pub(super) fn format_auth_error(err: AuthClientError) -> String {
    match err {
        AuthClientError::Api { code, message, .. } => {
            if !message.trim().is_empty() {
                message
            } else {
                format!("请求失败（{code}）")
            }
        }
        AuthClientError::ReloginRequired(msg) => {
            let trimmed = msg.trim();
            if trimmed.is_empty() {
                "登录已过期，请重新登录".to_string()
            } else if trimmed.contains("登录") {
                msg
            } else {
                format!("登录状态已失效，请重新登录（{trimmed}）")
            }
        }
        other => other.to_string(),
    }
}

fn sync_access_token_via_daemon_inner(
    auth: &AuthSessionManager,
    failed_token: Option<&str>,
    allow_initial_login: bool,
) -> Result<Option<String>, AuthClientError> {
    let daemon_sock = config_paths::daemon_socket_path();
    let secret_path = config_paths::ipc_secret_path();
    if !daemon_sock.exists() {
        return Ok(None);
    }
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
            if allow_initial_login {
                auth.apply_external_session(*sess);
                Ok(Some(token))
            } else if auth.apply_external_session_if_logged_in(*sess) {
                Ok(Some(token))
            } else {
                Ok(None)
            }
        }
        Ok(ServiceResponse::ReloginRequired { message }) => {
            let _ = auth.reload_session_from_disk_without_cert_check();
            Err(AuthClientError::ReloginRequired(message))
        }
        Ok(ServiceResponse::Error { message }) => Err(AuthClientError::Api {
            status: 500,
            code: "daemon_refresh_error".to_string(),
            message,
        }),
        Ok(_) | Err(_) => Ok(None),
    }
}

fn sync_access_token_via_daemon(
    auth: &AuthSessionManager,
    failed_token: Option<&str>,
) -> Result<Option<String>, AuthClientError> {
    sync_access_token_via_daemon_inner(auth, failed_token, false)
}

/// 代理模式下控制端启动时优先通过 `daemon.sock` 复用单点维护的会话令牌，避免并发刷新轮换 token。
pub(crate) fn restore_proxy_session_from_daemon(
    auth: &AuthSessionManager,
) -> Result<Option<rc_ui::auth_client::StoredAuthSession>, AuthClientError> {
    match sync_access_token_via_daemon_inner(auth, None, true) {
        Ok(Some(_)) => Ok(auth.current_session()),
        Ok(None) => auth.restore_on_startup(),
        Err(err) => Err(err),
    }
}

pub(super) fn with_valid_token_in_mode_raw<T>(
    auth: &AuthSessionManager,
    use_daemon_ipc: bool,
    f: impl Fn(&AuthHttpClient, &str) -> Result<T, AuthClientError>,
) -> Result<T, AuthClientError> {
    let cfg = auth.server_config();
    let client = AuthHttpClient::from_server_config(&cfg)?;
    let mut token = if use_daemon_ipc {
        match sync_access_token_via_daemon(auth, None)? {
            Some(tok) => tok,
            None => auth.ensure_valid_access_token()?,
        }
    } else {
        auth.ensure_valid_access_token()?
    };
    match f(&client, &token) {
        Ok(res) => Ok(res),
        Err(err) if err.is_unauthorized() => {
            token = if use_daemon_ipc {
                match sync_access_token_via_daemon(auth, Some(&token))? {
                    Some(tok) => tok,
                    None => auth.refresh_after_unauthorized(&token)?,
                }
            } else {
                auth.refresh_after_unauthorized(&token)?
            };
            f(&client, &token)
        }
        Err(err) => Err(err),
    }
}

fn handle_relogin_required_error(app: &AppHandle, err: AuthClientError) -> String {
    match err {
        AuthClientError::ReloginRequired(msg) => {
            let ui_err =
                AuthClientError::ReloginRequired(msg.clone()).to_ui_error(ErrorPlatform::Macos);
            let zh = format_auth_error(AuthClientError::ReloginRequired(msg));
            force_logout_from_kick_with_ui_error(app, zh.clone(), ui_err);
            zh
        }
        other => format_auth_error(other),
    }
}

fn handle_relogin_required_ui_error(app: &AppHandle, err: AuthClientError) -> UiCommandError {
    match err {
        AuthClientError::ReloginRequired(msg) => {
            let ui_err =
                AuthClientError::ReloginRequired(msg.clone()).to_ui_error(ErrorPlatform::Macos);
            let zh = format_auth_error(AuthClientError::ReloginRequired(msg));
            force_logout_from_kick_with_ui_error(app, zh.clone(), ui_err.clone());
            UiCommandError::from_ui_error_with_message(zh, ui_err)
        }
        other => UiCommandError::from_auth_error(&other),
    }
}

pub(super) fn map_auth_client_err(kick_app: Option<&AppHandle>, err: AuthClientError) -> String {
    match kick_app {
        Some(app) => handle_relogin_required_error(app, err),
        None => format_auth_error(err),
    }
}

pub(super) fn with_valid_token_in_app<T>(
    app: &AppHandle,
    state: &AppState,
    f: impl Fn(&AuthHttpClient, &str) -> Result<T, AuthClientError>,
) -> Result<T, String> {
    with_valid_token_in_mode_raw(&state.auth, state.is_service_proxy(), f)
        .map_err(|err| handle_relogin_required_error(app, err))
}

/// 启动后台认证维护线程（周期性轮换临期 Token 与 `< 48h` 设备证书自动续签）。
pub(crate) fn start_auth_maintainer(app: &AppHandle, state: &AppState) {
    if state.is_service_proxy() {
        return;
    }
    let mut slot = state
        .auth_maintainer
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if slot.is_some() {
        return;
    }
    let app_for_dev = app.clone();
    let app_for_renew = app.clone();
    let app_for_relogin = app.clone();
    let handle = state.auth.spawn_background_maintainer_with_callbacks(
        Duration::from_secs(60),
        move || {
            let st = app_for_dev.state::<AppState>();
            let rt = st.server.lock().unwrap_or_else(|e| e.into_inner());
            rt.current_status()
                .device_id
                .or_else(|| rt.config.cached_device_id.clone())
        },
        move || {
            let st = app_for_renew.state::<AppState>();
            if st.gate_state() == AppGateState::Authenticated {
                let signal_missing = st
                    .server
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .signal_client
                    .is_none();
                if signal_missing {
                    post_auth_ready(&app_for_renew, &st);
                    return;
                }
            }
            refresh_host_security_runtime(&st);
            let _ = app_for_renew.emit("gate://status", &st.gate_status_snapshot());
        },
        move |reason| {
            let app_kick = app_for_relogin.clone();
            let _ = std::thread::Builder::new()
                .name("rc-auth-maintainer-kick".to_string())
                .spawn(move || {
                    force_logout_from_kick(&app_kick, reason);
                });
        },
    );
    *slot = Some(handle);
}

/// 停止并回收后台认证维护线程（同步等待，供应用退出清理使用）。
pub(crate) fn stop_auth_maintainer(state: &AppState) {
    let old = state
        .auth_maintainer
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take();
    if let Some(mut handle) = old {
        handle.stop();
    }
}

/// 在后台短线程异步通知并回收认证维护线程，避免同步 HTTP 刷新阻塞登出或被踢清理。
fn stop_auth_maintainer_async(state: &AppState) {
    let old = state
        .auth_maintainer
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take();
    if let Some(handle) = old {
        let _ = std::thread::Builder::new()
            .name("rc-auth-maintainer-reaper".to_string())
            .spawn(move || drop(handle));
    }
}

fn persist_cached_device_id(state: &AppState, path: &Path, device_id: &str) -> Result<(), String> {
    let _io_guard = state
        .server_io_lock
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let next_cfg = {
        let mut rt = state.server.lock().unwrap_or_else(|e| e.into_inner());
        if rt.config.cached_device_id.as_deref() == Some(device_id) {
            return Ok(());
        }
        rt.config.cached_device_id = Some(device_id.to_string());
        rt.config.clone()
    };
    server_config::save_to_path(path, &next_cfg)?;
    state.auth.update_server_config(next_cfg);
    Ok(())
}

pub(super) fn bind_device_and_ensure_cert(
    state: &AppState,
    server_cfg_path: &Path,
    kick_app: Option<&AppHandle>,
) -> Result<String, String> {
    let map_auth_err = |err: AuthClientError| match kick_app {
        Some(app) => handle_relogin_required_error(app, err),
        None => format_auth_error(err),
    };
    let cfg = state.auth.server_config();
    let pubkey_hex = state.auth.cert_manager().device_pubkey_hex();
    let allow_remote_assist = sync_prefs_from_disk_if_proxy(state).allow_remote_assist;
    let hostname = lan_discovery::local_hostname();
    let os_name = std::env::consts::OS.to_string();

    let bound =
        with_valid_token_in_mode_raw(&state.auth, state.is_service_proxy(), |client, token| {
            client.bind_device(
                token,
                &BindDeviceRequest {
                    device_key: cfg.device_key.clone(),
                    hostname: Some(hostname.clone()),
                    os: Some(os_name.clone()),
                    app_version: Some(rc_ui::updater_macos::resolve_current_app_version()),
                    arch: Some(rc_ui::updater_macos::current_macos_arch().to_string()),
                    alias: None,
                    device_pubkey: Some(pubkey_hex.clone()),
                    allow_remote_assist: Some(allow_remote_assist),
                },
            )
        })
        .map_err(map_auth_err)?;

    persist_cached_device_id(state, server_cfg_path, &bound.device_id)?;
    if state.is_service_proxy() {
        let _ = sync_access_token_via_daemon(&state.auth, None).map_err(map_auth_err)?;
    }
    state
        .auth
        .ensure_device_cert(&bound.device_id)
        .map_err(map_auth_err)?;
    Ok(bound.device_id)
}

/// 认证就绪后激活后台维护、信令长连接与本机常驻被控监听（支持仅本人自控通道或完整远程协助），并向前端推送最新门禁/服务器状态。
pub(crate) fn post_auth_ready(app: &AppHandle, state: &AppState) {
    post_auth_ready_with_reload(app, state, false);
}

fn post_auth_ready_with_reload(app: &AppHandle, state: &AppState, reload_proxy: bool) {
    if state.gate_state() != AppGateState::Authenticated {
        let _ = app.emit("gate://status", &state.gate_status_snapshot());
        return;
    }
    state
        .dock_proxies
        .set_client_locked(state.is_client_locked());
    if state.is_service_proxy() {
        if reload_proxy {
            notify_background_services_reload_sync(state, true);
        }
        let snap = get_server_config_inner(state);
        if let Some(lan) = state.lan.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            lan.set_local_device_id(snap.device_id.clone());
        }
        let _ = app.emit("server://status", &snap);
        let _ = app.emit("gate://status", &state.gate_status_snapshot());
        return;
    }
    start_auth_maintainer(app, state);
    let snap = start_signal_client_if_enabled(state);
    if let Some(lan) = state.lan.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        lan.set_local_device_id(snap.device_id.clone());
    }
    auto_start_host_if_permitted(state);
    refresh_host_security_runtime(state);
    let host_snap = state
        .host
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .snapshot();
    if host_snap.enabled {
        if let (Some(listen_addr), Some(display_addr)) =
            (host_snap.listen_addr, host_snap.display_addr)
        {
            let _ = app.emit(
                "host://update",
                &HostUpdate::Listening {
                    listen_addr,
                    display_addr,
                    backend: host_snap.backend,
                },
            );
        }
    }
    let _ = app.emit("server://status", &snap);
    let _ = app.emit("gate://status", &state.gate_status_snapshot());
}

/// 规范化 CA SHA-256 指纹字符串（去除空格与冒号并转小写；空白或全分隔符归 `None`）。
pub(super) fn normalize_ca_fingerprint(raw: Option<&str>) -> Option<String> {
    let cleaned: String = raw?
        .chars()
        .filter(|c| !c.is_whitespace() && *c != ':')
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned)
    }
}

fn probe_and_save_server_to_path_ui(
    state: &AppState,
    req: ProbeAndSaveServerRequest,
    path: &Path,
) -> Result<ProbeServerResponse, UiCommandError> {
    let default_api_port = req.api_port.unwrap_or(server_config::DEFAULT_API_PORT);
    let signal_port = req
        .signal_port
        .unwrap_or(server_config::DEFAULT_SIGNAL_PORT);
    let relay_port = req.relay_port.unwrap_or(server_config::DEFAULT_RELAY_PORT);
    if default_api_port == 0 || signal_port == 0 || relay_port == 0 {
        return Err(UiCommandError::from_validation_error(
            "API 端口、信令端口与中继端口必须为 1–65535",
        ));
    }

    let (clean_host, effective_api_port) =
        server_config::parse_server_input(&req.server_host, default_api_port)
            .map_err(UiCommandError::from_validation_error)?;

    let expected_fp = normalize_ca_fingerprint(req.expected_ca_fingerprint_sha256.as_deref());
    let client = AuthHttpClient::new(clean_host.clone(), effective_api_port, req.use_https, None)
        .map_err(|e| UiCommandError::from_auth_error(&e))?;
    let probe = client
        .probe_server(expected_fp.as_deref())
        .map_err(|e| UiCommandError::from_auth_error(&e))?;

    let ca_fp = probe
        .ca_bundle
        .as_ref()
        .map(|b| b.ca_fingerprint_sha256.clone())
        .or_else(|| probe.health.ca_fingerprint_sha256.clone());

    if req.save {
        let norm_server_fp = normalize_ca_fingerprint(ca_fp.as_deref()).ok_or_else(|| {
            UiCommandError::from_validation_error(
                "服务器未返回有效的 Root CA 证书指纹，无法信任并保存该服务器",
            )
        })?;
        match expected_fp.as_deref() {
            None => {
                return Err(UiCommandError::from_validation_error(
                    "首次连接服务器前请先点击「检测连接」并核对服务器 CA 证书指纹",
                ));
            }
            Some(exp) if exp != norm_server_fp => {
                return Err(UiCommandError::from_validation_error(format!(
                    "服务器 CA 证书指纹不匹配（期望 {exp}，实际 {norm_server_fp}）"
                )));
            }
            Some(_) => {}
        }
    }

    *state
        .allow_registration
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = probe.allow_registration;

    let mut endpoint_logout_task: Option<(
        ServerConfig,
        Option<rc_ui::auth_client::StoredAuthSession>,
        Option<String>,
    )> = None;

    if req.save {
        let _io_guard = state
            .server_io_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        let (next_cfg, endpoint_changed, old_did) = {
            let rt = state.server.lock().unwrap_or_else(|e| e.into_inner());
            let same_endpoint = rt.config.server_host == clean_host
                && rt.config.api_port == effective_api_port
                && rt.config.use_https
                && rt.config.ca_fingerprint_sha256 == ca_fp;
            let old_did = rt
                .current_status()
                .device_id
                .or_else(|| rt.config.cached_device_id.clone());
            let next = ServerConfig {
                enabled: true,
                server_host: clean_host.clone(),
                signal_port,
                relay_port,
                api_port: effective_api_port,
                use_https: true,
                ca_fingerprint_sha256: ca_fp.clone(),
                ca_cert_pem: probe.ca_bundle.as_ref().map(|b| b.ca_cert_pem.clone()),
                server_auth_pubkey_hex: probe.ca_bundle.as_ref().map(|b| b.auth_pubkey_hex.clone()),
                device_key: rt.config.device_key.clone(),
                cached_device_id: if same_endpoint {
                    rt.config.cached_device_id.clone()
                } else {
                    None
                },
            };
            (next, !same_endpoint, old_did)
        };

        server_config::save_to_path(path, &next_cfg).map_err(|err| {
            UiCommandError::from_ui_error_with_message(
                err.clone(),
                ui_error::resolve_ui_error(
                    codes::VALIDATION_INVALID_CONFIG,
                    ErrorPlatform::Macos,
                    &[],
                    None,
                    Some(err),
                ),
            )
        })?;
        if endpoint_changed {
            let (old_cfg, prev_sess) = state.auth.take_logout_context_and_wipe();
            if prev_sess.is_some() {
                endpoint_logout_task = Some((old_cfg, prev_sess, old_did));
            }
        }
        state.auth.update_server_config(next_cfg.clone());

        let old = {
            let mut rt = state.server.lock().unwrap_or_else(|e| e.into_inner());
            rt.config = next_cfg;
            rt.config_epoch = rt.config_epoch.wrapping_add(1);
            rt.signal_client.take()
        };
        drop(_io_guard);
        sync_running_host_signal_client(state, None);
        reap_signal_client_async(old);
        notify_background_services_reload(state, true);
        if let Some((old_cfg, prev_sess, old_did)) = endpoint_logout_task {
            let _ = std::thread::Builder::new()
                .name("rc-probe-old-logout".to_string())
                .spawn(move || {
                    let _ = AuthSessionManager::notify_remote_logout(
                        &old_cfg,
                        prev_sess.as_ref(),
                        old_did.as_deref(),
                    );
                });
        }
    }

    Ok(ProbeServerResponse {
        server_host: clean_host,
        api_port: effective_api_port,
        signal_port,
        relay_port,
        use_https: true,
        status: probe.health.status,
        version: probe.health.version,
        latency_ms: probe.latency_ms,
        tls_enabled: probe.health.tls_enabled,
        ca_fingerprint_sha256: ca_fp,
        tls_leaf_fingerprint_sha256: probe.tls_leaf_fingerprint_sha256,
        allow_registration: probe.allow_registration,
        saved: req.save,
        gate_status: state.gate_status_snapshot(),
    })
}

#[cfg(test)]
pub(super) fn probe_and_save_server_to_path(
    state: &AppState,
    req: ProbeAndSaveServerRequest,
    path: &Path,
) -> Result<ProbeServerResponse, String> {
    probe_and_save_server_to_path_ui(state, req, path).map_err(|e| e.message)
}

/// IPC 命令：查询首次启动双阶门禁状态、服务器配置、当前登录用户与设备证书状态（在阻塞线程池读取并解析证书）。
#[tauri::command]
pub async fn get_gate_status(app: AppHandle) -> Result<GateStatusSnapshot, String> {
    let app_bg = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app_bg.state::<AppState>();
        state.gate_status_snapshot()
    })
    .await
    .map_err(|e| format!("查询门禁状态任务异常：{e}"))
}

/// IPC 命令：探测服务器 `/api/v1/health` 与 `/api/v1/pki/ca`，校验并保存 CA 指纹与服务器配置。
#[tauri::command]
pub async fn probe_and_save_server(
    req: ProbeAndSaveServerRequest,
    app: AppHandle,
) -> Result<ProbeServerResponse, UiCommandError> {
    app.state::<AppState>()
        .require_unlocked()
        .map_err(UiCommandError::from_auth_gate_error)?;
    let app_for_blocking = app.clone();
    let res = tauri::async_runtime::spawn_blocking(move || {
        let state = app_for_blocking.state::<AppState>();
        probe_and_save_server_to_path_ui(&state, req, &server_config::default_config_path())
    })
    .await
    .map_err(|e| {
        let msg = format!("探测服务器任务异常：{e}");
        UiCommandError::from_ui_error_with_message(
            msg.clone(),
            ui_error::classify_signal_error(&msg, ErrorPlatform::Macos),
        )
    })??;
    if res.saved {
        let state = app.state::<AppState>();
        if state.gate_state() != AppGateState::Authenticated {
            cleanup_unauthenticated_runtime(&app, &state);
        }
        let _ = app.emit("gate://status", &state.gate_status_snapshot());
    }
    Ok(res)
}

/// IPC 命令：刷新并返回服务端 `allowRegistration` 公共配置。
#[tauri::command]
pub async fn fetch_auth_config(app: AppHandle) -> Result<AuthConfigView, UiCommandError> {
    let app_for_blocking = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app_for_blocking.state::<AppState>();
        let cfg = state.auth.server_config();
        let client = AuthHttpClient::from_server_config(&cfg)
            .map_err(|e| UiCommandError::from_auth_error(&e))?;
        let auth_cfg = client
            .fetch_auth_config()
            .map_err(|e| UiCommandError::from_auth_error(&e))?;
        *state
            .allow_registration
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = auth_cfg.allow_registration;
        Ok(AuthConfigView {
            allow_registration: auth_cfg.allow_registration,
        })
    })
    .await
    .map_err(|e| {
        let msg = format!("拉取认证配置任务异常：{e}");
        UiCommandError::from_ui_error_with_message(
            msg.clone(),
            ui_error::classify_signal_error(&msg, ErrorPlatform::Macos),
        )
    })?
}

/// IPC 命令：注册新账号并在成功后签发设备证书、绑定设备及启动后台服务。
#[tauri::command]
pub async fn auth_register(
    req: AuthRegisterRequest,
    app: AppHandle,
) -> Result<GateStatusSnapshot, UiCommandError> {
    app.state::<AppState>()
        .require_unlocked()
        .map_err(UiCommandError::from_auth_gate_error)?;
    if req.email.trim().is_empty() {
        return Err(UiCommandError::from_validation_error("请输入邮箱地址"));
    }
    if req.password.is_empty() {
        return Err(UiCommandError::from_validation_error("请输入密码"));
    }
    let app_for_blocking = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app_for_blocking.state::<AppState>();
        if state.gate_state() == AppGateState::Unconfigured {
            return Err(UiCommandError::from_auth_gate_error(
                "请先配置并连接 RabbitControl 服务器",
            ));
        }
        let hostname = lan_discovery::local_hostname();
        let os_name = std::env::consts::OS;
        let sess = state
            .auth
            .register(
                &req.email,
                &req.password,
                req.display_name.as_deref(),
                Some(&hostname),
                Some(os_name),
            )
            .map_err(|e| UiCommandError::from_auth_error(&e))?;
        if !sess.must_change_password {
            if let Err(err) =
                bind_device_and_ensure_cert(&state, &server_config::default_config_path(), None)
            {
                let _ = perform_logout_cleanup(&app_for_blocking, false);
                return Err(UiCommandError::from_ui_error_with_message(
                    err.clone(),
                    ui_error::classify_signal_error(&err, ErrorPlatform::Macos),
                ));
            }
            post_auth_ready_with_reload(&app_for_blocking, &state, true);
        } else {
            let _ = app_for_blocking.emit("gate://status", &state.gate_status_snapshot());
        }
        Ok(state.gate_status_snapshot())
    })
    .await
    .map_err(|e| {
        let msg = format!("注册任务异常：{e}");
        UiCommandError::from_ui_error_with_message(
            msg.clone(),
            ui_error::classify_signal_error(&msg, ErrorPlatform::Macos),
        )
    })?
}

/// IPC 命令：邮箱密码登录并在成功后签发设备证书、绑定设备及启动后台服务。
#[tauri::command]
pub async fn auth_login(
    req: AuthLoginRequest,
    app: AppHandle,
) -> Result<GateStatusSnapshot, UiCommandError> {
    app.state::<AppState>()
        .require_unlocked()
        .map_err(UiCommandError::from_auth_gate_error)?;
    if req.email.trim().is_empty() {
        return Err(UiCommandError::from_validation_error("请输入邮箱地址"));
    }
    if req.password.is_empty() {
        return Err(UiCommandError::from_validation_error("请输入密码"));
    }
    let app_for_blocking = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app_for_blocking.state::<AppState>();
        if state.gate_state() == AppGateState::Unconfigured {
            return Err(UiCommandError::from_auth_gate_error(
                "请先配置并连接 RabbitControl 服务器",
            ));
        }
        let hostname = lan_discovery::local_hostname();
        let os_name = std::env::consts::OS;
        let sess = state
            .auth
            .login(&req.email, &req.password, Some(&hostname), Some(os_name))
            .map_err(|e| UiCommandError::from_auth_error(&e))?;
        if !sess.must_change_password {
            if let Err(err) =
                bind_device_and_ensure_cert(&state, &server_config::default_config_path(), None)
            {
                let _ = perform_logout_cleanup(&app_for_blocking, false);
                return Err(UiCommandError::from_ui_error_with_message(
                    err.clone(),
                    ui_error::classify_signal_error(&err, ErrorPlatform::Macos),
                ));
            }
            post_auth_ready_with_reload(&app_for_blocking, &state, true);
        } else {
            let _ = app_for_blocking.emit("gate://status", &state.gate_status_snapshot());
        }
        Ok(state.gate_status_snapshot())
    })
    .await
    .map_err(|e| {
        let msg = format!("登录任务异常：{e}");
        UiCommandError::from_ui_error_with_message(
            msg.clone(),
            ui_error::classify_signal_error(&msg, ErrorPlatform::Macos),
        )
    })?
}

/// IPC 命令：修改当前登录账号密码；若由首次强制改密解锁则立即完成设备绑定与证书签发。
#[tauri::command]
pub async fn auth_change_password(
    req: AuthChangePasswordRequest,
    app: AppHandle,
) -> Result<GateStatusSnapshot, UiCommandError> {
    app.state::<AppState>()
        .require_unlocked()
        .map_err(UiCommandError::from_auth_gate_error)?;
    if req.current_password.is_empty() || req.new_password.is_empty() {
        return Err(UiCommandError::from_validation_error(
            "请填写当前密码与新密码",
        ));
    }
    let app_for_blocking = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app_for_blocking.state::<AppState>();
        if state.auth.current_session().is_none() {
            return Err(UiCommandError::from_auth_gate_error("当前未登录"));
        }
        let prev_must_change = state
            .auth
            .current_session()
            .is_some_and(|s| s.must_change_password);
        if state.is_service_proxy() {
            let _ = sync_access_token_via_daemon(&state.auth, None)
                .map_err(|err| handle_relogin_required_ui_error(&app_for_blocking, err))?;
        }
        let updated = state
            .auth
            .change_password(&req.current_password, &req.new_password)
            .map_err(|err| handle_relogin_required_ui_error(&app_for_blocking, err))?;
        if !updated.must_change_password {
            if !prev_must_change {
                let _ = state.auth.cert_manager().clear_device_cert();
            }
            if let Err(err) =
                bind_device_and_ensure_cert(&state, &server_config::default_config_path(), None)
            {
                let _ = perform_logout_cleanup(&app_for_blocking, false);
                return Err(UiCommandError::from_ui_error_with_message(
                    err.clone(),
                    ui_error::classify_signal_error(&err, ErrorPlatform::Macos),
                ));
            }
            post_auth_ready_with_reload(&app_for_blocking, &state, true);
        } else {
            let _ = app_for_blocking.emit("gate://status", &state.gate_status_snapshot());
        }
        Ok(state.gate_status_snapshot())
    })
    .await
    .map_err(|e| {
        let msg = format!("修改密码任务异常：{e}");
        UiCommandError::from_ui_error_with_message(
            msg.clone(),
            ui_error::classify_signal_error(&msg, ErrorPlatform::Macos),
        )
    })?
}

pub(super) const HOST_CONTROLLERS_CHANGED_EVENT: &str = "host://controllers-changed";

pub(super) fn clear_controlled_panel_ui_with(
    emit_controllers: impl FnOnce(&str, &[rc_client_core::host_bridge::ActiveControllerSession]),
) {
    let empty: Vec<rc_client_core::host_bridge::ActiveControllerSession> = Vec::new();
    emit_controllers(HOST_CONTROLLERS_CHANGED_EVENT, &empty);
}

/// 清空前端主界面内嵌「本机被控中」横幅的控制端列表。
pub(super) fn clear_controlled_panel_ui(app: &AppHandle) {
    clear_controlled_panel_ui_with(|event, empty| {
        let _ = app.emit(event, empty);
    });
}

/// 登出、踢线或切换/停用服务器后统一清理独立模式被控端与会话 UI（含清空并关闭「本机被控中」悬浮窗）。
pub(super) fn cleanup_unauthenticated_runtime(app: &AppHandle, state: &AppState) {
    stop_auth_maintainer_async(state);
    disconnect_all_sessions(app);
    window::close_session_and_tool_windows(app);
    let (host_snap, cancelled_gen) = stop_host_service_with_cancelled(state, false);
    state
        .host
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .allow_owner_control = true;
    if let Some(generation) = cancelled_gen {
        let _ = app.emit(
            "host://update",
            &HostUpdate::ApprovalCancelled { generation },
        );
    }
    if !host_snap.enabled {
        let _ = app.emit("host://update", &HostUpdate::Stopped);
    }
    clear_controlled_panel_ui(app);
    super::auto_unlock::clear_all_device_auto_unlock_and_keychain(state);
}

fn perform_logout_cleanup(app: &AppHandle, notify_remote: bool) -> GateStatusSnapshot {
    let state = app.state::<AppState>();
    state.dock_proxies.set_client_locked(true);
    state.dock_proxies.shutdown_all();
    state.window_mode.clear_session_runtime(0);
    state.window_mode.clear_picker_if_sid(0);
    let device_id = local_device_id_snapshot(&state);
    let (old_cfg, prev_sess) = state.auth.take_logout_context_and_wipe();

    cleanup_unauthenticated_runtime(app, &state);
    let srv_snap = stop_signal_client_for_logout(&state);
    // 先同步通知后台服务清空凭据与停机，避免随后阻塞式远程 /logout HTTP 调用期间被控端仍接收连接。
    notify_background_services_reload_sync(&state, true);
    if notify_remote && prev_sess.is_some() {
        let _ = AuthSessionManager::notify_remote_logout(
            &old_cfg,
            prev_sess.as_ref(),
            device_id.as_deref(),
        );
    }

    let gate_snap = state.gate_status_snapshot();
    sync_standalone_status_bar(&state);
    let _ = app.emit("server://status", &srv_snap);
    let _ = app.emit("gate://status", &gate_snap);
    gate_snap
}

/// 当账号被管理员禁用/删除/踢线时，强制清理本地凭据与证书并回退门禁至 `Unauthenticated`。
pub(crate) fn force_logout_from_kick(app: &AppHandle, reason: String) {
    let ui_error = ui_error::classify_signal_error(&reason, ErrorPlatform::Macos);
    force_logout_from_kick_with_ui_error(app, reason, ui_error);
}

fn force_logout_from_kick_with_ui_error(app: &AppHandle, reason: String, ui_error: UiError) {
    let _ = perform_logout_cleanup(app, false);
    let _ = app.emit(
        "auth://kicked",
        serde_json::json!({ "reason": reason, "uiError": ui_error }),
    );
}

/// IPC 命令：退出当前账号登录，清空凭据与设备证书、停信令与被控端并回退门禁至 `Unauthenticated`。
#[tauri::command]
pub async fn auth_logout(app: AppHandle) -> Result<GateStatusSnapshot, String> {
    app.state::<AppState>().require_unlocked()?;
    let app_for_blocking = app.clone();
    tauri::async_runtime::spawn_blocking(move || perform_logout_cleanup(&app_for_blocking, true))
        .await
        .map_err(|e| format!("退出登录任务异常：{e}"))
}
