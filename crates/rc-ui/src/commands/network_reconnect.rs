//! UPnP 状态、出站网络代理、Wake-on-LAN 与自动重连 IPC 命令。

use std::fmt;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rc_ui::app_prefs::{self, ConnectionMode};
use rc_ui::model::{self, ConnectTarget};
use rc_ui::network_monitor::NetworkChangeEvent;
use rc_ui::proxy::{self, ProxyConfig, ProxyMode, ProxyProtocol};
use rc_ui::server_config::{self, ServerConnectionState};
use rc_ui::service_ipc::{ServiceRequest, ServiceResponse};
use rc_ui::session_bridge::{SessionUpdate, UiSessionConfig};
use rc_ui::signal_client::WolAckResult;
use rc_ui::ui_error::{self, codes, ErrorPlatform, IntoUiError};
use rc_ui::upnp::UpnpStatus;
use tauri::{AppHandle, Manager, State, WebviewWindow};

use crate::main_app::emit_router;
use crate::state::{self, ActiveSessionMeta, AppGateState, AppState, SessionEntry};
use crate::window::labels::{
    has_other_windows_for_session, resolve_command_session_id, WindowLabel,
};

use super::error::{
    classify_macos_session_or_signal_error, session_ended_with_error, UiCommandError,
    CODE_SESSION_PREEMPTED, CODE_SIGNAL_TARGET_IN_SESSION,
};
use super::host::{
    local_controller_identity, persist_prefs_mutation, sync_prefs_from_disk_if_proxy,
};
use super::service_lifecycle::{call_agent_ipc, notify_background_services_reload_sync};
use super::session::{
    activate_session_with_cfg, cancel_entry_auto_reconnect, resolve_session_initial_bitrate_bps,
    teardown_session_and_wait, ConnectingEpochGuard,
};
use super::session_routing::{
    build_session_signaling_proxy, effective_target_for_mode, prepare_session_security,
    resolve_endpoint_and_grant, resolve_session_target_meta, ConnectGrantCancelGuard,
};

/// 前端「设置 → 网络」UPnP / NAT-PMP 自动端口映射开关与实时状态快照。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpnpStatusPayload {
    /// 是否已开启 UPnP / NAT-PMP 自动端口映射。
    pub enabled: bool,
    /// 当前实时端口映射状态。
    pub status: UpnpStatus,
}

fn query_upnp_status_payload(state: &AppState) -> UpnpStatusPayload {
    let enabled = sync_prefs_from_disk_if_proxy(state).upnp_enabled;
    if !enabled {
        return UpnpStatusPayload {
            enabled: false,
            status: UpnpStatus::Disabled,
        };
    }
    let status = if state.is_service_proxy() {
        match call_agent_ipc(ServiceRequest::GetSnapshot, Duration::from_millis(500)) {
            Ok(ServiceResponse::Snapshot(snap)) => {
                snap.upnp_status.unwrap_or(UpnpStatus::Discovering)
            }
            _ => UpnpStatus::Unavailable {
                reason: "后台服务暂未响应".to_string(),
            },
        }
    } else {
        let client = {
            let rt = state.server.lock().unwrap_or_else(|e| e.into_inner());
            rt.signal_client.as_ref().cloned()
        };
        match client {
            Some(c) => c.upnp_status(),
            None => UpnpStatus::Unavailable {
                reason: "信令服务器未连接".to_string(),
            },
        }
    };
    UpnpStatusPayload { enabled, status }
}

pub(super) fn save_upnp_enabled_to_path(
    state: &AppState,
    enabled: bool,
    path: &Path,
) -> Result<(), String> {
    persist_prefs_mutation(state, path, |prefs| {
        prefs.upnp_enabled = enabled;
    })
}

/// IPC 命令：查询 UPnP / NAT-PMP 自动端口映射开关与当前状态。
#[tauri::command]
pub async fn get_upnp_status(app: AppHandle) -> Result<UpnpStatusPayload, String> {
    app.state::<AppState>().require_authenticated()?;
    let app_bg = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let st = app_bg.state::<AppState>();
        query_upnp_status_payload(&st)
    })
    .await
    .map_err(|e| format!("查询 UPnP 状态任务异常：{e}"))
}

/// IPC 命令：持久化开关 UPnP / NAT-PMP 自动端口映射并立即生效。
#[tauri::command]
pub async fn save_upnp_enabled(enabled: bool, app: AppHandle) -> Result<UpnpStatusPayload, String> {
    {
        let st = app.state::<AppState>();
        st.require_unlocked()?;
        st.require_authenticated()?;
    }
    let app_bg = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let st = app_bg.state::<AppState>();
        save_upnp_enabled_to_path(&st, enabled, &app_prefs::default_prefs_path())?;
        if st.is_service_proxy() {
            notify_background_services_reload_sync(&st, false);
        } else {
            let client = {
                let rt = st.server.lock().unwrap_or_else(|e| e.into_inner());
                rt.signal_client.as_ref().cloned()
            };
            if let Some(c) = client {
                c.set_upnp_enabled(enabled);
            }
        }
        Ok(query_upnp_status_payload(&st))
    })
    .await
    .map_err(|e| format!("保存 UPnP 设置任务异常：{e}"))?
}

/// 面向前端渲染层的脱敏网络代理配置视图（绝不回传代理密码明文）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxyPrefsView {
    /// 代理模式（`"none"` / `"system"` / `"manual"`）。
    pub mode: ProxyMode,
    /// 手动代理协议（`"socks5"` / `"http"`）。
    pub protocol: Option<ProxyProtocol>,
    /// 代理服务器主机名或 IP。
    pub host: String,
    /// 代理服务器端口。
    pub port: u16,
    /// 可选代理认证用户名。
    pub username: Option<String>,
    /// 是否已在本地保存了代理认证密码（用于 UI 展示脱敏占位，绝不回传明文）。
    pub has_password: bool,
}

/// 保存出站网络代理配置请求（自定义 `Debug` 对密码字段脱敏，防日志泄露）。
#[derive(Clone, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SaveProxyPrefsRequest {
    /// 代理模式（`"none"` / `"system"` / `"manual"`）。
    pub mode: ProxyMode,
    /// 手动代理协议（`"socks5"` / `"http"`）。
    pub protocol: Option<ProxyProtocol>,
    /// 代理服务器主机名或 IP。
    pub host: String,
    /// 代理服务器端口。
    pub port: u16,
    /// 可选代理认证用户名。
    pub username: Option<String>,
    /// 可选新代理认证密码（留空且 `clear_password == false` 时保留已保存密码）。
    pub password: Option<String>,
    /// 为 `true` 时显式清空已保存密码。
    pub clear_password: bool,
}

impl fmt::Debug for SaveProxyPrefsRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted = self.password.as_ref().map(|_| "<redacted>");
        f.debug_struct("SaveProxyPrefsRequest")
            .field("mode", &self.mode)
            .field("protocol", &self.protocol)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("username", &self.username)
            .field("password", &redacted)
            .field("clear_password", &self.clear_password)
            .finish()
    }
}

fn proxy_prefs_view_from_config(cfg: &ProxyConfig) -> ProxyPrefsView {
    ProxyPrefsView {
        mode: cfg.mode,
        protocol: cfg.protocol,
        host: cfg.host.clone(),
        port: cfg.port,
        username: cfg.username.clone(),
        has_password: cfg.password.as_deref().is_some_and(|p| !p.is_empty()),
    }
}

pub(super) fn save_proxy_prefs_to_path(
    state: &AppState,
    req: SaveProxyPrefsRequest,
    prefs_path: &Path,
) -> Result<(ProxyPrefsView, ProxyConfig, bool), UiCommandError> {
    let _io = state
        .prefs_io_lock
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _file_lock = rc_ui::file_lock::acquire_file_lock_or_err(prefs_path, Duration::from_secs(3))
        .map_err(UiCommandError::from_validation_error)?;

    let mut next = if state.is_service_proxy() && prefs_path.exists() {
        app_prefs::load_from_path(prefs_path)
    } else {
        state
            .prefs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    };

    let prev_proxy = next.proxy.clone();
    let username = req.username.filter(|u| !u.is_empty());
    let password = if req.clear_password {
        None
    } else if let Some(pw) = req.password.filter(|p| !p.is_empty()) {
        Some(pw)
    } else if username.is_none() && prev_proxy.username.is_some() {
        // 用户清空了先前保存的用户名且未提供新密码时，一并清空遗留密码避免孤立凭据。
        None
    } else {
        prev_proxy.password.clone()
    };

    let candidate = ProxyConfig {
        mode: req.mode,
        protocol: req.protocol,
        host: req.host.trim().to_string(),
        port: req.port,
        username,
        password,
    };

    if let Err(err) = candidate.validate() {
        return Err(UiCommandError::from_ui_error(
            err.to_ui_error(ErrorPlatform::Macos),
        ));
    }

    let changed = prev_proxy != candidate;
    next.proxy = candidate.clone();

    app_prefs::save_to_path(prefs_path, &next).map_err(|e| {
        UiCommandError::from_ui_error_with_message(
            e.clone(),
            ui_error::resolve_ui_error(
                codes::VALIDATION_INVALID_CONFIG,
                ErrorPlatform::Macos,
                &[],
                None,
                Some(e),
            ),
        )
    })?;
    *state.prefs.lock().unwrap_or_else(|e| e.into_inner()) = next;

    Ok((proxy_prefs_view_from_config(&candidate), candidate, changed))
}

/// IPC 命令：读取当前出站网络代理配置（脱敏视图，不返回明文密码；在阻塞线程池执行代理同步读盘）。
#[tauri::command]
pub async fn get_proxy_prefs(app: AppHandle) -> Result<ProxyPrefsView, String> {
    let app_bg = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app_bg.state::<AppState>();
        let prefs = sync_prefs_from_disk_if_proxy(&state);
        proxy_prefs_view_from_config(&prefs.proxy)
    })
    .await
    .map_err(|e| format!("读取代理配置任务异常：{e}"))
}

/// IPC 命令：校验并保存出站网络代理配置，立即更新全局代理并在变更时触发信令重连及后台服务重载。
#[tauri::command]
pub async fn save_proxy_prefs(
    req: SaveProxyPrefsRequest,
    app: AppHandle,
) -> Result<ProxyPrefsView, UiCommandError> {
    app.state::<AppState>()
        .require_unlocked()
        .map_err(UiCommandError::from_auth_gate_error)?;
    let app_bg = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let st = app_bg.state::<AppState>();
        let (view, active_cfg, changed) =
            save_proxy_prefs_to_path(&st, req, &app_prefs::default_prefs_path())?;
        proxy::set_global_proxy_config(active_cfg);
        if changed {
            if st.is_service_proxy() {
                notify_background_services_reload_sync(&st, false);
            } else {
                let client = {
                    let rt = st.server.lock().unwrap_or_else(|e| e.into_inner());
                    rt.signal_client.as_ref().cloned()
                };
                if let Some(sig) = client {
                    sig.trigger_reconnect("proxy_config_changed");
                }
            }
        }
        Ok(view)
    })
    .await
    .map_err(|e| {
        UiCommandError::from_ui_error(ui_error::resolve_ui_error(
            codes::COMMON_UNKNOWN,
            ErrorPlatform::Macos,
            &[],
            None,
            Some(format!("保存网络代理设置任务异常：{e}")),
        ))
    })?
}

/// 发起 Wake-on-LAN 远程开机请求的纯状态执行实现（兼容独立模式与系统服务代理模式）。
pub(super) fn request_device_wol_inner(
    state: &AppState,
    target_device_id: &str,
) -> Result<WolAckResult, UiCommandError> {
    state
        .require_unlocked()
        .map_err(UiCommandError::from_auth_gate_error)?;
    state
        .require_authenticated()
        .map_err(UiCommandError::from_auth_gate_error)?;

    let norm_id = server_config::parse_device_id_input(target_device_id).ok_or_else(|| {
        UiCommandError::from_validation_error("目标设备码格式无效，请输入 9 位数字设备码")
    })?;

    if state.is_service_proxy() {
        match call_agent_ipc(
            ServiceRequest::RequestWol {
                target_device_id: norm_id,
                timeout_ms: 8_000,
            },
            Duration::from_secs(10),
        ) {
            Ok(ServiceResponse::WolAck(ack)) => Ok(*ack),
            Ok(ServiceResponse::WolError(ui_err)) => Err(UiCommandError::from_ui_error(*ui_err)),
            Ok(ServiceResponse::Error { message }) => {
                let ui_err = ui_error::classify_signal_error(&message, ErrorPlatform::Macos);
                Err(UiCommandError::from_ui_error_with_message(message, ui_err))
            }
            Ok(other) => Err(UiCommandError::from_ui_error(ui_error::resolve_ui_error(
                codes::COMMON_UNKNOWN,
                ErrorPlatform::Macos,
                &[],
                None,
                Some(format!("后台服务返回了意外的远程开机响应：{other:?}")),
            ))),
            Err(err) => {
                let ui_err = ui_error::classify_signal_error(&err, ErrorPlatform::Macos);
                Err(UiCommandError::from_ui_error_with_message(err, ui_err))
            }
        }
    } else {
        let client = {
            let rt = state.server.lock().unwrap_or_else(|e| e.into_inner());
            rt.signal_client.as_ref().cloned()
        };
        let Some(sig) = client else {
            return Err(UiCommandError::from_ui_error(ui_error::resolve_ui_error(
                codes::NETWORK_UNREACHABLE,
                ErrorPlatform::Macos,
                &[],
                None,
                Some("请先在「设置 → 网络」配置并连接服务器".to_string()),
            )));
        };
        sig.request_wol(&norm_id, Duration::from_secs(8))
            .map_err(UiCommandError::from_ui_error)
    }
}

/// IPC 命令：向同账号离线设备发起 Wake-on-LAN 远程开机请求。
#[tauri::command]
pub async fn request_device_wol(
    target_device_id: String,
    app: AppHandle,
) -> Result<WolAckResult, UiCommandError> {
    let app_bg = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let st = app_bg.state::<AppState>();
        request_device_wol_inner(&st, &target_device_id)
    })
    .await
    .map_err(|e| {
        UiCommandError::from_ui_error(ui_error::resolve_ui_error(
            codes::COMMON_UNKNOWN,
            ErrorPlatform::Macos,
            &[],
            None,
            Some(format!("发送远程开机请求任务异常：{e}")),
        ))
    })?
}

fn is_signal_online_or_connecting(state: &AppState) -> bool {
    let rt = state.server.lock().unwrap_or_else(|e| e.into_inner());
    let snap = rt.current_status();
    matches!(
        snap.state,
        ServerConnectionState::Connected | ServerConnectionState::Connecting
    )
}

fn resolve_reconnect_target(
    state: &AppState,
    meta: &mut ActiveSessionMeta,
    prefer_device_id_upgrade: bool,
) -> Result<ConnectTarget, String> {
    let parsed = model::parse_connect_input(&meta.target)?;
    if meta.relay_target_id.is_none() {
        let (_, _, found_relay_id) =
            resolve_session_target_meta(state, &meta.target, &parsed, Some(&meta.device_name));
        meta.relay_target_id = found_relay_id;
    }
    if meta.connection_mode == ConnectionMode::TcpRelay {
        return effective_target_for_mode(
            parsed,
            meta.relay_target_id.as_deref(),
            ConnectionMode::TcpRelay,
        );
    }
    if prefer_device_id_upgrade {
        if let (ConnectTarget::Direct(_), Some(ref did)) = (&parsed, &meta.relay_target_id) {
            if is_signal_online_or_connecting(state) {
                return Ok(ConnectTarget::DeviceId(did.clone()));
            }
        }
    }
    Ok(parsed)
}

#[allow(clippy::too_many_arguments)]
async fn reconnect_with_saved_params(
    app: &AppHandle,
    state: &AppState,
    entry: &Arc<SessionEntry>,
    my_epoch: u64,
    watch_only: bool,
    mut meta: ActiveSessionMeta,
    prefer_device_id_upgrade: bool,
    takeover: bool,
) -> Result<(), String> {
    if entry.open_epoch.load(Ordering::Acquire) != my_epoch {
        return Ok(());
    }
    let effective_target = resolve_reconnect_target(state, &mut meta, prefer_device_id_upgrade)?;
    let (still_refinement_enabled, codec_selection_pref, pref_mouse_mode) = {
        let prefs_snap = state
            .prefs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        meta.fps = prefs_snap.fps.max(1);
        meta.bitrate_bps = super::session::resolve_session_initial_bitrate_bps(None, &prefs_snap);
        (
            prefs_snap.still_refinement_enabled,
            prefs_snap.codec_selection_pref.sanitize_user_pref(),
            prefs_snap.mouse_mode,
        )
    };
    let force_relay = meta.connection_mode == ConnectionMode::TcpRelay;
    meta.force_relay = force_relay;

    let (connect_addr, relay_grant) = resolve_endpoint_and_grant(
        state,
        Some(entry),
        effective_target,
        meta.connection_mode,
        takeover,
        Some(my_epoch),
    )
    .await?;
    let mut grant_guard = ConnectGrantCancelGuard::new(state, relay_grant.as_ref());
    if entry.open_epoch.load(Ordering::Acquire) != my_epoch {
        return Ok(());
    }

    let relay_target_for_sec = meta.relay_target_id.clone();
    let grant_for_sec = relay_grant.clone();
    let encrypt_conn = true;
    meta.encrypt_connection = true;
    let app_sec = app.clone();
    let security = tauri::async_runtime::spawn_blocking(move || {
        let st_sec = app_sec.state::<AppState>();
        prepare_session_security(
            &st_sec,
            relay_target_for_sec.as_deref(),
            grant_for_sec.as_ref(),
            force_relay,
            encrypt_conn,
        )
        .map_err(|e| e.message)
    })
    .await
    .map_err(|e| format!("准备重连安全配置异常：{e}"))??;

    if entry.open_epoch.load(Ordering::Acquire) != my_epoch {
        return Ok(());
    }

    let session_label = WindowLabel::Session(entry.sid).to_label_string();
    if meta.tools_only && app.get_webview_window(&session_label).is_some() {
        meta.upgrade_headless_to_desktop(true);
    }

    meta.connected = false;
    meta.transport = None;
    meta.mtls_active = false;
    meta.peer_cert_fingerprint = None;
    meta.phase = "connecting".to_string();
    meta.tool_permissions = state::ToolPermissionsSnapshot::default();

    let signal_client = state
        .server
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .signal_client
        .clone();
    let (self_device_id, self_device_name, self_os) = local_controller_identity(state);
    let ui_cfg = UiSessionConfig {
        connect_addr,
        password: meta.password.clone(),
        watch_only,
        width: meta.width,
        height: meta.height,
        fps: meta.fps,
        bitrate_bps: meta.bitrate_bps,
        prefer_hardware: meta.prefer_hardware,
        prefer_hardware_decode: meta.prefer_hardware,
        clipboard_enabled: meta.clipboard_enabled,
        clipboard_outbound_gate: Some(Arc::clone(&entry.clipboard_outbound_gate)),
        audio_enabled: if meta.tools_only {
            false
        } else {
            meta.audio_enabled
        },
        still_refinement_enabled,
        codec_selection_pref,
        initial_mouse_mode: (!watch_only).then_some(pref_mouse_mode),
        relay_grant,
        force_relay,
        connection_mode: meta.connection_mode,
        tools_only: meta.tools_only,
        encrypt_connection: true,
        mtls_config: security.mtls_config,
        owner_grant: security.owner_grant,
        owner_signer: security.owner_signer,
        lan_direct_addr: security.lan_direct_addr,
        lan_direct_addrs: security.lan_direct_addrs,
        signal_client: signal_client.clone(),
        signaling_proxy: build_session_signaling_proxy(state, &signal_client),
        target_device_id: meta.relay_target_id.clone(),
        self_device_id,
        self_device_name,
        self_os,
    };

    grant_guard.disarm();
    activate_session_with_cfg(app, state, entry, my_epoch, ui_cfg, watch_only, meta, None).await
}

/// 自动重连退避序列（8 次 / 约 49 秒）。
const AUTO_RECONNECT_BACKOFFS_SECS: [u64; 8] = [1, 2, 3, 5, 8, 10, 10, 10];

/// 自动重连最大重试次数。
pub(crate) const AUTO_RECONNECT_MAX_ATTEMPTS: u32 = AUTO_RECONNECT_BACKOFFS_SECS.len() as u32;

/// 切网或用户点击「立即重试」唤醒后的短防抖延迟（500ms）。
const AUTO_RECONNECT_WAKE_DEBOUNCE: Duration = Duration::from_millis(500);

/// 启动指定 `sid` 槽位的独立后台无感自动重连任务（仅判定本路 `sid` 关联窗口存活，绝不影响其他并发会话，P1-6）。
pub(crate) fn spawn_auto_reconnect_task(
    app: AppHandle,
    sid: u64,
    expected_epoch: u64,
    initial_reason: String,
) {
    let st = app.state::<AppState>();
    let Some(entry) = st.get_session_entry(sid) else {
        return;
    };
    let start_idx = entry.auto_reconnect_attempts.load(Ordering::Acquire) as usize;
    let initial_attempt = ((start_idx + 1) as u32).min(AUTO_RECONNECT_MAX_ATTEMPTS);
    let Some(guard) =
        entry.try_acquire_auto_reconnect(expected_epoch, initial_attempt, initial_reason.clone())
    else {
        return;
    };
    let app_bg = app.clone();
    tauri::async_runtime::spawn(async move {
        let guard = guard;
        let st = app_bg.state::<AppState>();
        struct ReconnectingBannerGuard<'a> {
            st: &'a AppState,
            entry: &'a SessionEntry,
            expected_epoch: u64,
        }
        impl Drop for ReconnectingBannerGuard<'_> {
            fn drop(&mut self) {
                if self.entry.open_epoch.load(Ordering::Acquire) == self.expected_epoch {
                    self.st
                        .dock_proxies
                        .set_reconnecting_for_session(self.entry.sid, false, 0, 0);
                }
            }
        }
        let _banner_guard = ReconnectingBannerGuard {
            st: &st,
            entry: &entry,
            expected_epoch,
        };
        let max_attempts = AUTO_RECONNECT_MAX_ATTEMPTS;
        let claim_seq = entry.claim_seq.load(Ordering::Acquire);
        let start_idx = entry.auto_reconnect_attempts.load(Ordering::Acquire) as usize;
        let mut last_err = initial_reason;
        let session_label = WindowLabel::Session(sid).to_label_string();
        let session_still_wanted = || {
            has_other_windows_for_session(&app_bg, &st, sid, "")
                || st.window_mode.is_picker_open_for_session(sid)
                || st.window_mode.has_desired_apps_for_session(sid)
        };

        for (idx, &delay_secs) in AUTO_RECONNECT_BACKOFFS_SECS
            .iter()
            .enumerate()
            .skip(start_idx)
        {
            if entry.open_epoch.load(Ordering::Acquire) != expected_epoch
                || !session_still_wanted()
                || st.is_quitting()
                || st.gate_state() != AppGateState::Authenticated
            {
                drop(guard);
                if super::session::cleanup_empty_slot_if_unused(
                    &app_bg,
                    &st,
                    &entry,
                    expected_epoch,
                    claim_seq,
                ) {
                    emit_router::emit_active_sessions_snapshot(&app_bg, &st, Some(sid));
                }
                return;
            }
            let Some((watch_only, mut meta)) = entry
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .last_session_params
                .clone()
            else {
                last_err = "暂无可重连的历史远控会话参数".to_string();
                break;
            };

            let has_session_window = app_bg.get_webview_window(&session_label).is_some();
            {
                let prefs_snap = st.prefs.lock().unwrap_or_else(|e| e.into_inner()).clone();
                meta.fps = prefs_snap.fps.max(1);
                meta.bitrate_bps =
                    super::session::resolve_session_initial_bitrate_bps(None, &prefs_snap);
            }
            if has_session_window {
                meta.upgrade_headless_to_desktop(true);
            } else {
                meta.media_active = false;
                meta.tools_only = true;
            }
            meta.phase = "reconnecting".to_string();
            meta.connected = false;
            meta.tool_permissions = state::ToolPermissionsSnapshot::default();
            entry.save_last_params(watch_only, meta.clone());

            let attempt = (idx + 1) as u32;
            entry.update_auto_reconnect_status(expected_epoch, attempt, last_err.clone());
            st.dock_proxies
                .set_reconnecting_for_session(sid, true, attempt, max_attempts);
            emit_router::emit_session_update(
                &app_bg,
                sid,
                &SessionUpdate::Reconnecting {
                    attempt,
                    max_attempts,
                    reason: last_err.clone(),
                },
                None,
            );
            emit_router::emit_active_sessions_snapshot(&app_bg, &st, Some(sid));

            let wake_pair = Arc::clone(&entry.auto_reconnect_wake);
            let wait_dur = Duration::from_secs(delay_secs);
            let woken_early = tauri::async_runtime::spawn_blocking(move || {
                let (lock, cv) = &*wake_pair;
                let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                let start_seq = *guard;
                let (after_guard, _wait_res) = cv
                    .wait_timeout_while(guard, wait_dur, |seq| *seq == start_seq)
                    .unwrap_or_else(|e| e.into_inner());
                *after_guard != start_seq
            })
            .await
            .unwrap_or(false);

            if entry.open_epoch.load(Ordering::Acquire) != expected_epoch
                || !session_still_wanted()
                || st.is_quitting()
            {
                drop(guard);
                if super::session::cleanup_empty_slot_if_unused(
                    &app_bg,
                    &st,
                    &entry,
                    expected_epoch,
                    claim_seq,
                ) {
                    emit_router::emit_active_sessions_snapshot(&app_bg, &st, Some(sid));
                }
                return;
            }
            if woken_early {
                let _ = tauri::async_runtime::spawn_blocking(|| {
                    std::thread::sleep(AUTO_RECONNECT_WAKE_DEBOUNCE);
                })
                .await;
                if entry.open_epoch.load(Ordering::Acquire) != expected_epoch
                    || !session_still_wanted()
                    || st.is_quitting()
                {
                    drop(guard);
                    if super::session::cleanup_empty_slot_if_unused(
                        &app_bg,
                        &st,
                        &entry,
                        expected_epoch,
                        claim_seq,
                    ) {
                        emit_router::emit_active_sessions_snapshot(&app_bg, &st, Some(sid));
                    }
                    return;
                }
            }

            entry
                .auto_reconnect_attempts
                .store(attempt, Ordering::Release);
            match reconnect_with_saved_params(
                &app_bg,
                &st,
                &entry,
                expected_epoch,
                watch_only,
                meta,
                true,
                false,
            )
            .await
            {
                Ok(()) => {
                    return;
                }
                Err(err) => {
                    let err_ui = classify_macos_session_or_signal_error(&err);
                    if err_ui.code == CODE_SIGNAL_TARGET_IN_SESSION
                        || err_ui.code == CODE_SESSION_PREEMPTED
                    {
                        last_err = err;
                        break;
                    }
                    last_err = err;
                }
            }
        }

        if entry.open_epoch.load(Ordering::Acquire) == expected_epoch {
            let reason = format!("自动重连失败（已重试 {max_attempts} 次）：{last_err}");
            let ended = session_ended_with_error(reason.clone(), false);
            let ui_err = match &ended {
                SessionUpdate::Ended { ui_error, .. } => ui_error.clone(),
                _ => None,
            };
            entry.auto_reconnect_attempts.store(0, Ordering::Release);
            entry.record_terminal_error_with_ui_if_epoch(expected_epoch, reason, ui_err);
            drop(guard);
            let app_wm = app_bg.clone();
            let entry_wm = Arc::clone(&entry);
            let _ = tauri::async_runtime::spawn_blocking(move || {
                if entry_wm.open_epoch.load(Ordering::Acquire) != expected_epoch {
                    return;
                }
                let st_wm = app_wm.state::<AppState>();
                crate::window_mode::on_session_ended_terminal(&app_wm, &st_wm, sid);
                super::session::cleanup_empty_slot_if_unused(
                    &app_wm,
                    &st_wm,
                    &entry_wm,
                    expected_epoch,
                    claim_seq,
                );
            })
            .await;
            emit_router::emit_active_sessions_snapshot(&app_bg, &st, Some(sid));
            emit_router::emit_session_update(&app_bg, sid, &ended, None);
        }
    });
}

/// IPC 命令：在远端触发 `ByeReason::SessionSwitching` 或连接失败后复用指定 `sid` 槽位上次参数重新连接。
#[tauri::command]
pub async fn reconnect_last_session(
    takeover: Option<bool>,
    session_id: Option<u64>,
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<(), UiCommandError> {
    state
        .require_unlocked()
        .map_err(UiCommandError::from_auth_gate_error)?;
    state
        .require_authenticated()
        .map_err(UiCommandError::from_auth_gate_error)?;
    let sid = resolve_command_session_id(&window, session_id)
        .map_err(UiCommandError::from_validation_error)?;
    let entry = state
        .get_session_entry(sid)
        .ok_or_else(|| UiCommandError::from_validation_error("暂无可重连的历史远控会话参数"))?;
    let (watch_only, mut meta) = {
        let guard = entry.state.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .last_session_params
            .clone()
            .ok_or_else(|| UiCommandError::from_validation_error("暂无可重连的历史远控会话参数"))?
    };

    let my_epoch = entry.open_epoch.fetch_add(1, Ordering::AcqRel) + 1;
    let claim_seq = entry.claim_seq.load(Ordering::Acquire);
    cancel_entry_auto_reconnect(&state, &entry);
    entry.clear_terminal_error();

    let prefs_snap = state
        .prefs
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    meta.fps = prefs_snap.fps.max(1);
    meta.bitrate_bps = resolve_session_initial_bitrate_bps(None, &prefs_snap);
    meta.phase = "connecting".to_string();
    meta.connected = false;
    meta.transport = None;
    meta.mtls_active = false;
    meta.peer_cert_fingerprint = None;
    meta.tool_permissions = state::ToolPermissionsSnapshot::default();
    entry.save_last_params(watch_only, meta.clone());
    let _connecting_guard = ConnectingEpochGuard::begin(Arc::clone(&entry), my_epoch);

    let previous = {
        let mut slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
        slot.last_session_update = None;
        slot.host_version = None;
        slot.active.take()
    };
    super::session_controls::clear_shortcut_tap_focus_if_sid(&state, sid);
    state.release_session_inputs(sid);
    state.clear_active_input_if_sid(sid);
    if let Some(old) = previous {
        let _ = old.handle.tools().detach_all_terminals();
        emit_router::emit_portmap_update(&app, sid, &[]);
        teardown_session_and_wait(&app, old).await;
    }

    emit_router::emit_active_sessions_snapshot(&app, &state, Some(sid));
    emit_router::emit_session_update(
        &app,
        sid,
        &SessionUpdate::Connecting {
            phase: rc_ui::session_bridge::ConnectPhase::Connecting,
            watch_only,
        },
        None,
    );

    if let Err(err) = reconnect_with_saved_params(
        &app,
        &state,
        &entry,
        my_epoch,
        watch_only,
        meta,
        true,
        takeover.unwrap_or(false),
    )
    .await
    {
        entry.clear_connecting_epoch(my_epoch);
        if entry.open_epoch.load(Ordering::Acquire) == my_epoch {
            let ended = session_ended_with_error(err.clone(), false);
            let ui_err = match &ended {
                SessionUpdate::Ended { ui_error, .. } => ui_error.clone(),
                _ => None,
            };
            entry.record_terminal_error_with_ui_if_epoch(my_epoch, err.clone(), ui_err);
            let app_wm = app.clone();
            let entry_wm = Arc::clone(&entry);
            let _ = tauri::async_runtime::spawn_blocking(move || {
                if entry_wm.open_epoch.load(Ordering::Acquire) != my_epoch {
                    return;
                }
                let st_wm = app_wm.state::<AppState>();
                crate::window_mode::on_session_ended_terminal(&app_wm, &st_wm, sid);
                super::session::cleanup_empty_slot_if_unused(
                    &app_wm, &st_wm, &entry_wm, my_epoch, claim_seq,
                );
            })
            .await;
            emit_router::emit_active_sessions_snapshot(&app, &state, Some(sid));
            emit_router::emit_session_update(&app, sid, &ended, None);
        }
        return Err(UiCommandError::from_session_or_signal_error(err));
    }
    Ok(())
}

/// 活动会话对底层网络路由变更的响应接口（隔离具体 `SessionHandle` 以便离线单测校验回调接线）。
pub(crate) trait NetworkChangeSessionTarget {
    /// 通知 `RuntimePathMonitor` 复位复探退避并启用切网快速直连复探。
    fn notify_network_changed(&self);
    /// 立即向当前活跃链路发送一次快检心跳探针。
    fn send_probe_now(&self);
}

impl NetworkChangeSessionTarget for rc_ui::session_bridge::SessionHandle {
    fn notify_network_changed(&self) {
        rc_ui::session_bridge::SessionHandle::notify_network_changed(self);
    }

    fn send_probe_now(&self) {
        self.send(rc_ui::session_bridge::SessionCommand::ProbeNow);
    }
}

impl<T: NetworkChangeSessionTarget> NetworkChangeSessionTarget for Arc<T> {
    fn notify_network_changed(&self) {
        (**self).notify_network_changed();
    }

    fn send_probe_now(&self) {
        (**self).send_probe_now();
    }
}

use rc_ui::network_monitor::should_trigger_network_reconnect;

/// 响应系统网络/网卡/VPN 路由切换时，对当前未处于断开中的活动会话同步执行：
/// 1) 仅在 `has_connectivity == true` 时调用 `notify_network_changed()`（重置 `RuntimePathMonitor`
///    退避并触发切网快速直连复探；断网态跳过，避免对着无网路由调度无效 P2P 复探）；
/// 2) 无论是否有网均发送 `SessionCommand::ProbeNow`（立即触发当前链路快检探针，加速断网死链感知）。
#[cfg(test)]
pub(crate) fn notify_active_session_network_changed<H: NetworkChangeSessionTarget>(
    session_slot: &std::sync::Mutex<Option<state::ActiveSession<H>>>,
    has_connectivity: bool,
) -> bool {
    let slot = session_slot.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(active) = slot.as_ref().filter(|a| !a.disconnecting) {
        if has_connectivity {
            active.handle.notify_network_changed();
        }
        active.handle.send_probe_now();
        true
    } else {
        false
    }
}

/// 使用显式单调时钟与可注入信令重连回调处理本机网络/网卡/VPN 路由切换事件（供生产入口与确定性单测复用）：
/// - 独立模式始终清空并刷新局域网节点表（`lan.clear_and_refresh()`），及时丢弃旧网段地址；
/// - 全模式通知未断开的活动会话：有网时触发 `notify_network_changed() + ProbeNow`，
///   断网时仅触发 `ProbeNow` 加速死链检测；
/// - 仅当 `should_trigger_network_reconnect` 放行时（有网且满足 3 秒冷却，或 `offline -> online`
///   即时恢复）才在独立模式触发信令快重连并在全模式唤醒自动重连退避任务。
///
/// 返回本次事件是否触发了信令快重连 / 自动重连唤醒。
pub(crate) fn handle_network_route_changed_with<F>(
    st: &AppState,
    ev: &NetworkChangeEvent,
    now: Instant,
    trigger_signal_reconnect: F,
) -> bool
where
    F: FnOnce(&str),
{
    if !st.is_service_proxy() {
        if let Some(lan) = st.lan.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            lan.clear_and_refresh();
        }
    }
    let entries = st.all_session_entries();
    for entry in &entries {
        let slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(active) = slot.active.as_ref().filter(|a| !a.disconnecting) {
            if ev.has_connectivity {
                active.handle.notify_network_changed();
            }
            active.handle.send_probe_now();
        }
    }

    let should_reconnect = {
        let mut last = st
            .network_reconnect_last_trigger
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        should_trigger_network_reconnect(ev, &mut last, now)
    };
    if !should_reconnect {
        return false;
    }

    if !st.is_service_proxy() {
        trigger_signal_reconnect("network_route_changed");
    }
    for entry in &entries {
        entry.wake_auto_reconnect();
    }
    true
}

/// 处理本机网络/网卡/VPN 路由切换事件（使用当前单调时钟 `Instant::now()`）。
pub(crate) fn handle_network_route_changed(st: &AppState, ev: &NetworkChangeEvent) {
    let _ = handle_network_route_changed_with(st, ev, Instant::now(), |reason| {
        let sig = st
            .server
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .signal_client
            .as_ref()
            .cloned();
        if let Some(client) = sig {
            client.trigger_reconnect(reason);
        }
    });
}

/// IPC 命令：立即重试指定 `sid` 会话的连接（若处于自动重连退避期则立刻唤醒；否则直接复用上次连接参数立即重连）。
#[tauri::command]
pub async fn trigger_reconnect_now(
    takeover: Option<bool>,
    session_id: Option<u64>,
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<(), UiCommandError> {
    state
        .require_unlocked()
        .map_err(UiCommandError::from_auth_gate_error)?;
    state
        .require_authenticated()
        .map_err(UiCommandError::from_auth_gate_error)?;
    let sid = resolve_command_session_id(&window, session_id)
        .map_err(UiCommandError::from_validation_error)?;
    let use_takeover = takeover.unwrap_or(false);
    if !use_takeover {
        if let Some(entry) = state.get_session_entry(sid) {
            if entry.is_auto_reconnect_active() {
                entry.wake_auto_reconnect();
                return Ok(());
            }
        }
    }
    reconnect_last_session(Some(use_takeover), Some(sid), app, window, state).await
}
