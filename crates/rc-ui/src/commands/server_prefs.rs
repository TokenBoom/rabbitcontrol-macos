//! 信令/中继服务器配置、设备 ID 刷新与流媒体偏好 IPC 命令。

use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use rc_ui::app_prefs::{self, AppPrefs, DeviceSnapshotView, StreamPrefsPatch, TerminalPrefsPatch};
use rc_ui::auth_client::AuthSessionManager;
use rc_ui::host_bridge::{self, HostHandle};
use rc_ui::lan_discovery::{self};
use rc_ui::server_config::{self, ServerConfig, ServerStatusSnapshot};
use rc_ui::service_ipc::{ServiceRequest, ServiceResponse};
use rc_ui::signal_client::{self, SignalClientHandle};
use tauri::{AppHandle, Emitter, Manager, State};

use crate::state::{ActiveSessionInfo, AppGateState, AppState};

use super::auth::{bind_device_and_ensure_cert, cleanup_unauthenticated_runtime};
use super::host::sync_prefs_from_disk_if_proxy;
use super::service_lifecycle::{
    call_agent_ipc, notify_background_services_reload, notify_background_services_reload_sync,
};
use super::session_routing::{build_signal_client_options, refresh_host_security_runtime};

/// 前端「设置 → 网络」保存信令与中继服务器配置的请求负载。
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveServerConfigRequest {
    /// 是否启用信令与中继服务器。
    pub enabled: bool,
    /// 服务器主机名或 IP（支持可选 `:端口`）。
    pub server_host: String,
    /// 信令端口（1..=65535，默认 `21116`）。
    pub signal_port: u16,
    /// 中继端口（1..=65535，默认 `21117`）。
    pub relay_port: u16,
}

pub(super) fn filter_usable_display_lan_addr(addr: &str) -> Option<String> {
    let trimmed = addr.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed: SocketAddr = trimmed.parse().ok()?;
    let canonical_ip = parsed.ip().to_canonical();
    let usable = match canonical_ip {
        std::net::IpAddr::V4(v4) => lan_discovery::is_usable_lan_ipv4(v4),
        std::net::IpAddr::V6(v6) => {
            !v6.is_loopback()
                && !v6.is_unspecified()
                && !v6.is_multicast()
                && (v6.segments()[0] & 0xffc0) != 0xfe80
        }
    };
    usable.then(|| SocketAddr::new(canonical_ip, parsed.port()).to_string())
}

pub(super) fn collect_local_lan_addrs(state: &AppState) -> Vec<String> {
    let mut out = Vec::new();
    let display = state
        .host
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .display_addr
        .clone();
    let mut port = host_bridge::DEFAULT_HOST_PORT;
    if let Some(addr) = display.as_deref().and_then(filter_usable_display_lan_addr) {
        if let Ok(parsed) = addr.parse::<SocketAddr>() {
            if parsed.port() != 0 {
                port = parsed.port();
            }
        }
        out.push(addr);
    }
    for raw in host_bridge::collect_host_lan_addrs(port) {
        if let Some(usable) = filter_usable_display_lan_addr(&raw) {
            if !out.contains(&usable) {
                out.push(usable);
            }
        }
    }
    out
}

/// 在独立后台短线程中异步停机并回收旧 `SignalClientHandle`，绝不在持锁状态或 UI/轮询线程上 `join`（H2 / H8）。
pub(super) fn reap_signal_client_async(old: Option<Arc<SignalClientHandle>>) {
    if let Some(arc) = old {
        arc.request_stop();
        if let Err(err) = std::thread::Builder::new()
            .name("rc-reap-signal".into())
            .spawn(move || {
                drop(arc);
            })
        {
            eprintln!("[rc-ui] spawn rc-reap-signal thread failed ({err}); dropping inline");
        }
    }
}

#[cfg(test)]
std::thread_local! {
    pub(super) static TEST_HOST_SIGNAL_SYNC_LOG: std::cell::RefCell<Option<Vec<Option<usize>>>> =
        const { std::cell::RefCell::new(None) };
}

pub(super) fn apply_host_signal_client(
    handle: &HostHandle,
    signal_client: Option<Arc<SignalClientHandle>>,
) {
    #[cfg(test)]
    TEST_HOST_SIGNAL_SYNC_LOG.with(|slot| {
        if let Some(ref mut log) = *slot.borrow_mut() {
            log.push(signal_client.as_ref().map(|s| Arc::as_ptr(s) as usize));
        }
    });
    handle.set_signal_client(signal_client);
}

/// 将最新信令客户端句柄同步至运行中的独立模式 `HostHandle`（绝不在持有 `state.server` 锁时调用）。
pub(super) fn sync_running_host_signal_client(
    state: &AppState,
    signal_client: Option<Arc<SignalClientHandle>>,
) {
    let host = state.host.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(handle) = host.handle.as_ref() {
        apply_host_signal_client(handle, signal_client);
    }
}

/// 退出应用时停机并同步回收信令客户端：先置位 `shutting_down = true` 阻止新客户端派生，
/// 再释放 `ServerRuntime` 锁后调用 `request_stop()` 与 `stop()` 同步等待回收（可中断拨号 <= 150ms）。
pub(crate) fn shutdown_signal_client(state: &AppState) {
    let old = {
        let mut rt = state.server.lock().unwrap_or_else(|e| e.into_inner());
        rt.shutting_down = true;
        rt.signal_client.take()
    };
    sync_running_host_signal_client(state, None);
    if let Some(arc) = old {
        arc.request_stop();
        if let Some(mut handle) = Arc::into_inner(arc) {
            handle.stop();
        }
    }
}

/// 登出时停机并回收信令客户端（不置 `shutting_down = true`，支持同进程重新登录恢复连接）。
pub(super) fn stop_signal_client_for_logout(state: &AppState) -> ServerStatusSnapshot {
    state.input_gate_ok.store(false, Ordering::Release);
    state.clear_all_active_inputs();
    stop_signal_client_for_mode_switch(state)
}

/// 独立模式切入后台代理模式时停机并回收本地信令客户端（不触碰 `input_gate_ok` 与 `active_input`，确保进行中的出站远控会话键鼠输入不受影响）。
pub(crate) fn stop_signal_client_for_mode_switch(state: &AppState) -> ServerStatusSnapshot {
    let (old, snap) = {
        let mut rt = state.server.lock().unwrap_or_else(|e| e.into_inner());
        let old = rt.signal_client.take();
        let snap = rt.config.disabled_snapshot();
        rt.last_status = snap.clone();
        (old, snap)
    };
    sync_running_host_signal_client(state, None);
    reap_signal_client_async(old);
    snap
}

/// 将本机 Wake-on-LAN 隐私开关与主网卡 MAC 同步至活跃信令句柄：
/// - `allow_wol == true`：上报已探测到的合法单播 MAC 并开启 `wol_enabled`；
/// - `allow_wol == false`：显式清空缓存 MAC（`set_mac_addr(None)`）并关闭 `wol_enabled`，避免后续心跳携带 MAC。
pub(super) fn apply_wol_state_to_signal(
    sig: &SignalClientHandle,
    allow_wol: bool,
    local_mac: Option<String>,
) {
    if allow_wol {
        if let Some(mac) = local_mac {
            let _ = sig.set_mac_addr(Some(mac));
        }
        let _ = sig.set_wol_enabled(true);
    } else {
        let _ = sig.set_mac_addr(None);
        let _ = sig.set_wol_enabled(false);
    }
}

/// 在获取 `state.server` 锁之前采集独立模式 WoL 状态与主网卡 MAC（仅读叶锁 `state.prefs`，零 `prefs_io_lock` 交叉）。
fn prepare_standalone_wol_state(state: &AppState, authenticated: bool) -> (bool, Option<String>) {
    if !authenticated || state.is_service_proxy() {
        return (false, None);
    }
    let allow_wol = state
        .prefs
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .allow_wol;
    let local_mac = if allow_wol {
        rc_ui::platform::primary_mac_address()
    } else {
        None
    };
    (allow_wol, local_mac)
}

/// 在 `state.server` 锁内复检叶锁 `state.prefs.allow_wol` 并应用 WoL 状态，彻底消除并发关闭/开启 WoL 的 TOCTOU 倒挂。
///
/// 锁序严格固定为 `state.server -> state.prefs`（叶锁），返回 `true` 表示并发发生了 `false -> true` 切换需在锁外补探 MAC。
fn apply_standalone_wol_under_server_lock(
    state: &AppState,
    handle: &SignalClientHandle,
    pre_allow_wol: bool,
    pre_local_mac: Option<String>,
) -> bool {
    let latest_allow_wol = state
        .prefs
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .allow_wol;
    if !latest_allow_wol {
        apply_wol_state_to_signal(handle, false, None);
        false
    } else if pre_allow_wol {
        apply_wol_state_to_signal(handle, true, pre_local_mac);
        false
    } else {
        apply_wol_state_to_signal(handle, false, None);
        true
    }
}

/// 若建连期间并发发生了 `allow_wol: false -> true` 切换，在释放 `state.server` 与 I/O 锁之后补探 MAC 并原子对账。
fn finish_standalone_wol_resync_if_needed(
    state: &AppState,
    new_signal: &Option<Arc<SignalClientHandle>>,
    need_resync: bool,
) {
    if !need_resync {
        return;
    }
    let Some(target_sig) = new_signal.as_ref() else {
        return;
    };
    let probed_mac = rc_ui::platform::primary_mac_address();
    let rt = state.server.lock().unwrap_or_else(|e| e.into_inner());
    let still_current = rt
        .signal_client
        .as_ref()
        .is_some_and(|cur| Arc::ptr_eq(cur, target_sig));
    if !still_current {
        return;
    }
    let latest_allow_wol = state
        .prefs
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .allow_wol;
    if latest_allow_wol {
        apply_wol_state_to_signal(target_sig, true, probed_mac);
    } else {
        apply_wol_state_to_signal(target_sig, false, None);
    }
}

/// 根据当前 `state.server.config` 启动或停用信令服务器长连接客户端，并返回最新状态快照。
pub(crate) fn start_signal_client_if_enabled(state: &AppState) -> ServerStatusSnapshot {
    let lan_addrs = collect_local_lan_addrs(state);
    let authenticated = state.gate_state() == AppGateState::Authenticated;
    let (allow_wol, local_mac) = prepare_standalone_wol_state(state, authenticated);
    let options = build_signal_client_options(state);
    let (old, new_signal, snap, need_wol_resync) = {
        let mut rt = state.server.lock().unwrap_or_else(|e| e.into_inner());
        let old = rt.signal_client.take();
        let can_start = authenticated
            && !state.is_service_proxy()
            && !rt.shutting_down
            && rt.config.enabled
            && !rt.config.server_host.trim().is_empty()
            && rt.config.signal_port != 0;
        let (snap, need_wol_resync) = if can_start {
            let handle = Arc::new(SignalClientHandle::spawn_with_options(
                rt.config.clone(),
                lan_discovery::local_hostname(),
                lan_addrs,
                options,
                |_| {},
            ));
            let resync =
                apply_standalone_wol_under_server_lock(state, &handle, allow_wol, local_mac);
            let power_cap =
                crate::main_app::power_standalone::compute_standalone_power_capable(state);
            let _ = handle.set_power_control_capable(power_cap);
            let snap = handle.status();
            rt.signal_client = Some(handle);
            (snap, resync)
        } else {
            (rt.config.disabled_snapshot(), false)
        };
        rt.last_status = snap.clone();
        (old, rt.signal_client.clone(), snap, need_wol_resync)
    };
    finish_standalone_wol_resync_if_needed(state, &new_signal, need_wol_resync);
    sync_running_host_signal_client(state, new_signal);
    reap_signal_client_async(old);
    snap
}

/// 获取当前服务器状态快照的纯状态实现（代理模式下优先从后台 Agent 获取，否则读取活动 `SignalClientHandle::status()`）。
pub(crate) fn get_server_config_inner(state: &AppState) -> ServerStatusSnapshot {
    if state.is_service_proxy() {
        if let Ok(ServiceResponse::ServerStatus(mut snap)) =
            call_agent_ipc(ServiceRequest::GetServerStatus, Duration::from_millis(350))
        {
            snap.revision = server_config::next_status_revision();
            return *snap;
        }
    }
    state
        .server
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .current_status()
}

/// 保存信令/中继服务器配置到指定路径并重启信令客户端的纯状态实现（H2 + H8，便于离线单元测试）。
pub(super) fn save_server_config_to_path(
    state: &AppState,
    req: SaveServerConfigRequest,
    path: &Path,
) -> Result<ServerStatusSnapshot, String> {
    if req.signal_port == 0 || req.relay_port == 0 {
        return Err("信令端口与中继端口必须为 1–65535".to_string());
    }

    let (clean_host, effective_signal_port) = if req.enabled {
        server_config::parse_server_input(&req.server_host, req.signal_port)?
    } else {
        let trimmed = req.server_host.trim();
        if trimmed.is_empty() {
            (String::new(), req.signal_port)
        } else {
            server_config::parse_server_input(trimmed, req.signal_port)
                .unwrap_or_else(|_| (trimmed.to_string(), req.signal_port))
        }
    };

    // 锁序恒为 `server_io_lock -> server`，绝不在持有 `server` 锁期间执行磁盘 I/O。
    let _io_guard = state
        .server_io_lock
        .lock()
        .unwrap_or_else(|e| e.into_inner());

    let (next_cfg, should_wipe_auth) = {
        let rt = state.server.lock().unwrap_or_else(|e| e.into_inner());
        let same_endpoint =
            rt.config.server_host == clean_host && rt.config.signal_port == effective_signal_port;
        let next = ServerConfig {
            enabled: req.enabled,
            server_host: clean_host,
            signal_port: effective_signal_port,
            relay_port: req.relay_port,
            api_port: rt.config.api_port,
            use_https: true,
            ca_fingerprint_sha256: if same_endpoint {
                rt.config.ca_fingerprint_sha256.clone()
            } else {
                None
            },
            ca_cert_pem: if same_endpoint {
                rt.config.ca_cert_pem.clone()
            } else {
                None
            },
            server_auth_pubkey_hex: if same_endpoint {
                rt.config.server_auth_pubkey_hex.clone()
            } else {
                None
            },
            device_key: rt.config.device_key.clone(),
            cached_device_id: if same_endpoint && req.enabled {
                rt.config.cached_device_id.clone()
            } else {
                None
            },
        };
        let should_wipe = !same_endpoint || !next.is_configured();
        (next, should_wipe)
    };

    server_config::save_to_path(path, &next_cfg)?;
    let old_logout_ctx = if should_wipe_auth {
        Some(state.auth.take_logout_context_and_wipe())
    } else {
        None
    };
    state.auth.update_server_config(next_cfg.clone());

    let lan_addrs =
        if next_cfg.enabled && !next_cfg.server_host.trim().is_empty() && next_cfg.signal_port != 0
        {
            collect_local_lan_addrs(state)
        } else {
            Vec::new()
        };

    let authenticated = state
        .auth
        .current_session()
        .is_some_and(|s| !s.must_change_password)
        && next_cfg.is_configured();
    let (allow_wol, local_mac) = prepare_standalone_wol_state(state, authenticated);
    let options = build_signal_client_options(state);
    let (old, new_signal, snap, need_wol_resync) = {
        let mut rt = state.server.lock().unwrap_or_else(|e| e.into_inner());
        rt.config = next_cfg.clone();
        rt.config_epoch = rt.config_epoch.wrapping_add(1);
        let old = rt.signal_client.take();
        let can_start = authenticated
            && !state.is_service_proxy()
            && !rt.shutting_down
            && next_cfg.enabled
            && !next_cfg.server_host.trim().is_empty()
            && next_cfg.signal_port != 0;
        let (snap, need_wol_resync) = if can_start {
            let handle = Arc::new(SignalClientHandle::spawn_with_options(
                next_cfg,
                lan_discovery::local_hostname(),
                lan_addrs,
                options,
                |_| {},
            ));
            let resync =
                apply_standalone_wol_under_server_lock(state, &handle, allow_wol, local_mac);
            let power_cap =
                crate::main_app::power_standalone::compute_standalone_power_capable(state);
            let _ = handle.set_power_control_capable(power_cap);
            let snap = handle.status();
            rt.signal_client = Some(handle);
            (snap, resync)
        } else {
            (rt.config.disabled_snapshot(), false)
        };
        rt.last_status = snap.clone();
        (old, rt.signal_client.clone(), snap, need_wol_resync)
    };

    drop(_io_guard);
    finish_standalone_wol_resync_if_needed(state, &new_signal, need_wol_resync);
    sync_running_host_signal_client(state, new_signal);
    reap_signal_client_async(old);
    if let Some((old_cfg, prev_sess)) = old_logout_ctx {
        if prev_sess.is_some() {
            let _ = std::thread::Builder::new()
                .name("rc-server-switch-logout".to_string())
                .spawn(move || {
                    let _ = AuthSessionManager::notify_remote_logout(
                        &old_cfg,
                        prev_sess.as_ref(),
                        None,
                    );
                });
        }
    }
    notify_background_services_reload(state, true);
    Ok(snap)
}

/// IPC 命令：获取当前信令与中继服务器配置与实时连接状态快照（在阻塞线程池执行代理 IPC）。
#[tauri::command]
pub async fn get_server_config(app: AppHandle) -> Result<ServerStatusSnapshot, String> {
    let app_bg = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app_bg.state::<AppState>();
        get_server_config_inner(&state)
    })
    .await
    .map_err(|e| format!("获取服务器配置任务异常：{e}"))
}

/// IPC 命令：在后台线程池校验、持久化信令与中继服务器配置，重启信令客户端并广播 `"server://status"`（H2 + H8）。
#[tauri::command]
pub async fn save_server_config(
    cfg: SaveServerConfigRequest,
    app: AppHandle,
) -> Result<ServerStatusSnapshot, String> {
    let state_gate = app.state::<AppState>();
    state_gate.require_unlocked()?;
    state_gate.require_authenticated()?;
    let app_for_blocking = app.clone();
    let snap = tauri::async_runtime::spawn_blocking(move || {
        let state = app_for_blocking.state::<AppState>();
        save_server_config_to_path(&state, cfg, &server_config::default_config_path())
    })
    .await
    .map_err(|e| format!("保存服务器配置任务异常：{e}"))??;
    {
        let state = app.state::<AppState>();
        if state.gate_state() != AppGateState::Authenticated {
            cleanup_unauthenticated_runtime(&app, &state);
        }
        {
            let guard = state.lan.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(lan) = guard.as_ref() {
                lan.set_local_device_id(snap.device_id.clone());
            }
        }
        let _ = app.emit("gate://status", &state.gate_status_snapshot());
    }
    let _ = app.emit("server://status", &snap);
    Ok(snap)
}

/// 生成全新 `device_key`、清空 `cached_device_id` 并持久化，重启信令客户端换取新 9 位设备 ID。
pub(super) fn refresh_device_id_to_path(
    state: &AppState,
    path: &Path,
) -> Result<ServerStatusSnapshot, String> {
    let _io_guard = state
        .server_io_lock
        .lock()
        .unwrap_or_else(|e| e.into_inner());

    let next_cfg = {
        let rt = state.server.lock().unwrap_or_else(|e| e.into_inner());
        let mut cloned = rt.config.clone();
        cloned.device_key = server_config::generate_device_key();
        cloned.cached_device_id = None;
        cloned
    };

    server_config::save_to_path(path, &next_cfg)?;
    let _ = state.auth.cert_manager().clear_device_cert();
    state.auth.update_server_config(next_cfg.clone());

    let lan_addrs =
        if next_cfg.enabled && !next_cfg.server_host.trim().is_empty() && next_cfg.signal_port != 0
        {
            collect_local_lan_addrs(state)
        } else {
            Vec::new()
        };

    let authenticated = state
        .auth
        .current_session()
        .is_some_and(|s| !s.must_change_password)
        && next_cfg.is_configured();
    let (allow_wol, local_mac) = prepare_standalone_wol_state(state, authenticated);
    let options = build_signal_client_options(state);
    let (old, new_signal, snap, need_wol_resync) = {
        let mut rt = state.server.lock().unwrap_or_else(|e| e.into_inner());
        rt.config = next_cfg.clone();
        rt.config_epoch = rt.config_epoch.wrapping_add(1);
        let old = rt.signal_client.take();
        let can_start = authenticated
            && !state.is_service_proxy()
            && !rt.shutting_down
            && next_cfg.enabled
            && !next_cfg.server_host.trim().is_empty()
            && next_cfg.signal_port != 0;
        let (snap, need_wol_resync) = if can_start {
            let handle = Arc::new(SignalClientHandle::spawn_with_options(
                next_cfg,
                lan_discovery::local_hostname(),
                lan_addrs,
                options,
                |_| {},
            ));
            let resync =
                apply_standalone_wol_under_server_lock(state, &handle, allow_wol, local_mac);
            let power_cap =
                crate::main_app::power_standalone::compute_standalone_power_capable(state);
            let _ = handle.set_power_control_capable(power_cap);
            let snap = handle.status();
            rt.signal_client = Some(handle);
            (snap, resync)
        } else if state.is_service_proxy() {
            let mut preserved = rt.last_status.clone();
            preserved.device_id = None;
            preserved.device_id_formatted = None;
            preserved.error_message = None;
            preserved.revision = server_config::next_status_revision();
            (preserved, false)
        } else {
            (rt.config.disabled_snapshot(), false)
        };
        rt.last_status = snap.clone();
        (old, rt.signal_client.clone(), snap, need_wol_resync)
    };

    drop(_io_guard);
    finish_standalone_wol_resync_if_needed(state, &new_signal, need_wol_resync);
    sync_running_host_signal_client(state, new_signal);
    reap_signal_client_async(old);
    refresh_host_security_runtime(state);
    Ok(snap)
}

/// IPC 命令：更换本机 `device_key` 并重新向信令服务器注册，刷新 9 位设备 ID。
#[tauri::command]
pub async fn refresh_device_id(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<ServerStatusSnapshot, String> {
    state.require_unlocked()?;
    state.require_authenticated()?;
    let app_for_blocking = app.clone();
    let snap = tauri::async_runtime::spawn_blocking(move || {
        let state = app_for_blocking.state::<AppState>();
        let mut snap = refresh_device_id_to_path(&state, &server_config::default_config_path())?;
        match bind_device_and_ensure_cert(
            &state,
            &server_config::default_config_path(),
            Some(&app_for_blocking),
        ) {
            Ok(new_did) => {
                snap.device_id = Some(new_did.clone());
                snap.device_id_formatted = Some(server_config::format_device_id(&new_did));
                {
                    let mut rt = state.server.lock().unwrap_or_else(|e| e.into_inner());
                    rt.last_status = snap.clone();
                }
                refresh_host_security_runtime(&state);
                notify_background_services_reload_sync(&state, true);
                if state.is_service_proxy() {
                    if let Ok(ServiceResponse::ServerStatus(live)) =
                        call_agent_ipc(ServiceRequest::GetServerStatus, Duration::from_millis(400))
                    {
                        let mut live = *live;
                        if live.device_id.as_deref() != Some(new_did.as_str()) {
                            live.device_id = Some(new_did.clone());
                            live.device_id_formatted =
                                Some(server_config::format_device_id(&new_did));
                        }
                        live.revision = server_config::next_status_revision();
                        snap = live.clone();
                        let mut rt = state.server.lock().unwrap_or_else(|e| e.into_inner());
                        rt.apply_status_snapshot(&live);
                    }
                }
                Ok::<_, String>(snap)
            }
            Err(err) => {
                {
                    let guard = state.lan.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(lan) = guard.as_ref() {
                        lan.set_local_device_id(snap.device_id.clone());
                    }
                }
                refresh_host_security_runtime(&state);
                notify_background_services_reload(&state, true);
                let _ = app_for_blocking.emit("gate://status", &state.gate_status_snapshot());
                let _ = app_for_blocking.emit("server://status", &snap);
                Err(err)
            }
        }
    })
    .await
    .map_err(|e| format!("刷新设备 ID 任务异常：{e}"))??;
    {
        let state = app.state::<AppState>();
        {
            let guard = state.lan.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(lan) = guard.as_ref() {
                lan.set_local_device_id(snap.device_id.clone());
            }
        }
        let _ = app.emit("gate://status", &state.gate_status_snapshot());
    }
    let _ = app.emit("server://status", &snap);
    Ok(snap)
}

/// 校验并持久化远控流与 HUD 偏好的纯状态实现（便于离线单测）。
pub(super) fn save_stream_prefs_to_path(
    state: &AppState,
    patch: StreamPrefsPatch,
    path: &Path,
) -> Result<AppPrefs, String> {
    save_stream_prefs_to_path_with_prev(state, patch, path).map(|(_, next)| next)
}

/// 校验并持久化远控流与 HUD 偏好，在文件锁内同步返回写入前的 `still_refinement_enabled`。
pub(super) fn save_stream_prefs_to_path_with_prev(
    state: &AppState,
    patch: StreamPrefsPatch,
    path: &Path,
) -> Result<(bool, AppPrefs), String> {
    let _io = state
        .prefs_io_lock
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _file_lock = rc_ui::file_lock::acquire_file_lock_or_err(path, Duration::from_secs(3))?;
    let mut next = if state.is_service_proxy() && path.exists() {
        app_prefs::load_from_path(path)
    } else {
        state
            .prefs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    };
    let before_still = next.still_refinement_enabled;
    next.apply_stream_patch(patch)?;
    app_prefs::save_to_path(path, &next)?;
    *state.prefs.lock().unwrap_or_else(|e| e.into_inner()) = next.clone();
    notify_background_services_reload(state, false);
    Ok((before_still, next))
}

pub(super) fn save_terminal_prefs_to_path(
    state: &AppState,
    patch: TerminalPrefsPatch,
    path: &Path,
) -> Result<AppPrefs, String> {
    let _io = state
        .prefs_io_lock
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _file_lock = rc_ui::file_lock::acquire_file_lock_or_err(path, Duration::from_secs(3))?;
    let mut next = if state.is_service_proxy() && path.exists() {
        app_prefs::load_from_path(path)
    } else {
        state
            .prefs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    };
    next.apply_terminal_patch(patch)?;
    app_prefs::save_to_path(path, &next)?;
    *state.prefs.lock().unwrap_or_else(|e| e.into_inner()) = next.clone();
    notify_background_services_reload(state, false);
    Ok(next)
}

/// 脱敏面向前端返回的 `AppPrefs` 副本，确保代理密码、自定义被控密码与锁屏口令哈希/盐绝不经通用偏好 IPC 泄露至渲染层。
pub(super) fn sanitize_app_prefs_for_ui(mut prefs: AppPrefs) -> AppPrefs {
    prefs.proxy.password = None;
    prefs.custom_host_password = None;
    prefs.client_lock_salt_hex = None;
    prefs.client_lock_hash_hex = None;
    prefs
}

/// IPC 命令：读取持久化应用偏好（异步在工作线程执行，避免文件锁与磁盘读阻塞主线程）。
#[tauri::command]
pub async fn get_app_prefs(app: AppHandle) -> Result<AppPrefs, String> {
    app.state::<AppState>().require_authenticated()?;
    let app_for_blocking = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app_for_blocking.state::<AppState>();
        sanitize_app_prefs_for_ui(sync_prefs_from_disk_if_proxy(&state))
    })
    .await
    .map_err(|e| format!("读取应用偏好任务异常：{e}"))
}

/// 向全部未断开的桌面远控会话同步静止画面无损文字锐化开关（P1-1）。
pub(crate) fn sync_live_still_refinement(state: &AppState, enabled: bool) -> bool {
    let mut synced = false;
    for entry in state.all_session_entries() {
        let slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(active) = slot
            .active
            .as_ref()
            .filter(|a| !a.disconnecting && !a.meta.tools_only)
        {
            active.handle.set_still_refinement_enabled(enabled);
            synced = true;
        }
    }
    synced
}

/// IPC 命令：增量保存远控流画质、帧率、分辨率与 HUD 显隐偏好。
#[tauri::command]
pub async fn save_stream_prefs(
    patch: StreamPrefsPatch,
    app: AppHandle,
) -> Result<AppPrefs, String> {
    let state_gate = app.state::<AppState>();
    state_gate.require_unlocked()?;
    state_gate.require_authenticated()?;
    let still_refine_patch = patch.still_refinement_enabled;
    let lock_on_exit_patch = patch.lock_on_exit;
    let app_for_blocking = app.clone();
    let (before_still, saved) = tauri::async_runtime::spawn_blocking(move || {
        let state = app_for_blocking.state::<AppState>();
        save_stream_prefs_to_path_with_prev(&state, patch, &app_prefs::default_prefs_path())
            .map(|(prev, next)| (prev, sanitize_app_prefs_for_ui(next)))
    })
    .await
    .map_err(|e| format!("保存偏好设置任务异常：{e}"))??;
    if let Some(enabled) = still_refine_patch {
        let st = app.state::<AppState>();
        let _ = sync_live_still_refinement(&st, enabled);
        crate::main_app::emit_router::emit_still_refinement_pref_to_sessions(&app, enabled);
    } else if saved.still_refinement_enabled != before_still {
        crate::main_app::emit_router::emit_still_refinement_pref_to_settings(
            &app,
            saved.still_refinement_enabled,
        );
    }
    if lock_on_exit_patch.is_some() {
        let st = app.state::<AppState>();
        crate::window_mode::security::sync_security_state_everywhere(&app, &st);
    }
    Ok(saved)
}

/// IPC 命令：获取已连接设备的历史快照与壁纸 Data URL 视图列表（在阻塞线程池读盘与编码）。
#[tauri::command]
pub async fn get_device_snapshots(app: AppHandle) -> Result<Vec<DeviceSnapshotView>, String> {
    app.state::<AppState>().require_authenticated()?;
    let app_bg = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app_bg.state::<AppState>();
        let wallpapers_dir = app_prefs::default_wallpapers_dir();
        let prefs = sync_prefs_from_disk_if_proxy(&state);
        Ok(prefs.snapshot_views(&wallpapers_dir))
    })
    .await
    .map_err(|e| format!("读取设备快照列表任务异常：{e}"))?
}

/// IPC 命令：获取指定 `session_id`（或兼容缺省时的当前获焦/首个）活动远控会话只读状态快照。
#[tauri::command]
pub fn get_active_session_info(
    session_id: Option<u64>,
    window: tauri::WebviewWindow,
    state: State<'_, AppState>,
) -> ActiveSessionInfo {
    if let Ok(sid) = crate::window::labels::resolve_command_session_id(&window, session_id) {
        return state.session_info_for_sid(sid);
    }
    state.active_session_info()
}

/// IPC 命令：列出当前全部并发活动/协商中/重连中远控会话的只读状态快照（按 `sessionId` 升序，供主窗 1-to-N 控制条与设备卡片展示）。
#[tauri::command]
pub fn list_active_sessions(state: State<'_, AppState>) -> Vec<ActiveSessionInfo> {
    state.active_sessions_list()
}

/// IPC 命令：在后台工作线程探测信令端口与中继端口的 TCP 连通性，返回实测 RTT 文案。
#[tauri::command]
pub async fn test_server_connection(
    server_host: String,
    signal_port: u16,
    relay_port: u16,
) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let (clean_host, effective_signal_port) =
            server_config::parse_server_input(&server_host, signal_port)?;
        signal_client::probe_server_connectivity(
            &clean_host,
            effective_signal_port,
            relay_port,
            Duration::from_secs(5),
        )
    })
    .await
    .map_err(|e| format!("连通性测试任务异常：{e}"))?
}
