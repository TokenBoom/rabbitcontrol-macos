//! 被控端服务启停、权限探测、入站审批与局域网发现 IPC 命令。

use std::net::SocketAddr;
use std::path::Path;
use std::time::Duration;

use rc_ui::app_prefs::{self, AppPrefs};
use rc_ui::host_bridge::{self, HostHandle, HostUpdate, UiHostConfig};
use rc_ui::lan_discovery::{self, LanPeer};
use rc_ui::metal_attach::{self, StatusBarDisplay};
use rc_ui::permissions::{self, PermissionSnapshot};
use rc_ui::server_config::ServerConnectionState;
use rc_ui::service_ipc::{ServiceRequest, ServiceResponse};
use tauri::{AppHandle, Emitter, Manager, State};

use crate::state::{AppGateState, AppState, HostRuntime, HostStatusSnapshot};
use crate::window;

use super::auth::stop_auth_maintainer;
use super::error::UiCommandError;
use super::server_prefs::{apply_host_signal_client, shutdown_signal_client};
use super::service_lifecycle::call_agent_ipc;
use super::session::disconnect_all_sessions_blocking;
use super::session_controls::stop_shortcut_tap_runtime;
use super::session_routing::{
    build_owner_verifier, build_session_mtls_bundle, normalize_device_id_for_match,
    refresh_host_security_runtime, sync_assist_state_to_server,
};

/// 在独立模式下将当前本机状态同步到顶部菜单栏 `NSStatusItem`。
pub(crate) fn sync_standalone_status_bar(state: &AppState) {
    if state.is_service_proxy() {
        return;
    }
    let server_snap = {
        let rt = state.server.lock().unwrap_or_else(|e| e.into_inner());
        rt.current_status()
    };
    let (connected_peer, active_controllers) = {
        let host = state.host.lock().unwrap_or_else(|e| e.into_inner());
        let list = host
            .handle
            .as_ref()
            .map(|h| h.active_controllers())
            .unwrap_or_else(|| host.active_controllers.clone());
        let labels = list
            .iter()
            .map(metal_attach::format_controller_menu_label)
            .collect::<Vec<_>>();
        (host.connected_peer.clone(), labels)
    };
    let perms = permissions::check_permissions();
    metal_attach::update_status_bar(StatusBarDisplay {
        device_id: server_snap.device_id.or_else(|| {
            state
                .server
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .config
                .cached_device_id
                .clone()
        }),
        signal_online: server_snap.state == ServerConnectionState::Connected,
        connected_peer,
        active_controllers,
        missing_permissions: perms.platform_supported && !perms.host_ready,
        session_label: "独立托管模式".to_string(),
    });
}

/// 在已持有 `state.host` 锁的前提下同步局域网信标广播状态（U-M6：严格遵守 `host -> lan` 锁序，消除 TOCTOU）。
pub(crate) fn sync_lan_advertising_locked(state: &AppState, host: &HostRuntime) {
    let target = if state.is_service_proxy() {
        None
    } else {
        host.handle.as_ref().map(|h| {
            (
                h.listen_addr().port(),
                host.allow_remote_assist && !host.password.is_empty(),
            )
        })
    };
    if let Some(lan) = state.lan.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        lan.set_advertising(target);
    }
}

/// 启动被控端服务（可指定绑定地址、后端偏好与是否允许他人远程协助）。
pub(crate) fn start_host_service_with_policy(
    state: &AppState,
    listen_addr: SocketAddr,
    prefer_hardware: bool,
    allow_remote_assist: bool,
) -> Result<HostStatusSnapshot, String> {
    if state.is_service_proxy() {
        return match call_agent_ipc(
            ServiceRequest::SetRemoteAssist {
                enabled: allow_remote_assist,
            },
            Duration::from_secs(3),
        )? {
            ServiceResponse::Snapshot(snap) => Ok(HostStatusSnapshot::from_agent_snapshot(*snap)),
            ServiceResponse::Error { message } => Err(message),
            other => Err(format!("后台服务返回异常响应: {other:?}")),
        };
    }
    let (allow_assist_file_transfer, file_transfer_dir) = {
        let prefs = state.prefs.lock().unwrap_or_else(|e| e.into_inner());
        (
            prefs.allow_assist_file_transfer,
            prefs.resolved_file_transfer_dir(),
        )
    };
    let owner_verifier = build_owner_verifier(state);
    let mtls_config = build_session_mtls_bundle(state, None, None);
    let accept_mtls_lan = true;
    let signal_client = state
        .server
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .signal_client
        .clone();

    let mut host = state.host.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(handle) = host.handle.as_ref() {
        handle.set_allow_owner_control(host.allow_owner_control);
        handle.set_allow_remote_assist(allow_remote_assist);
        handle.set_allow_assist_file_transfer(allow_assist_file_transfer);
        handle.set_owner_verifier(owner_verifier);
        handle.set_mtls_config(mtls_config, accept_mtls_lan);
        handle.set_file_transfer_dir(Some(file_transfer_dir));
        apply_host_signal_client(handle, signal_client);
        host.allow_remote_assist = allow_remote_assist;
    } else {
        let password = (!host.password.is_empty()).then(|| host.password.clone());
        let handle = HostHandle::spawn(UiHostConfig {
            listen_addr,
            password,
            approval_timeout_us: rc_session::auth::DEFAULT_AUTH_TIMEOUT_US,
            prefer_hardware,
            require_approval: true,
            auto_accept_with_password: true,
            auto_rotate_password: !host.custom_password,
            clipboard_enabled: true,
            audio_enabled: true,
            allow_owner_control: host.allow_owner_control,
            allow_remote_assist,
            owner_verifier,
            mtls_config,
            accept_mtls_lan,
            forbid_passwordless_auto_approve: false,
            file_transfer_dir: Some(file_transfer_dir),
            allow_assist_file_transfer,
            signal_client,
        })?;
        host.allow_remote_assist = allow_remote_assist;
        let actual = handle.listen_addr();
        host.listen_addr = Some(actual.to_string());
        host.display_addr = Some(HostRuntime::format_display_addr(actual));
        host.backend = if prefer_hardware {
            "auto".to_string()
        } else {
            "fake".to_string()
        };
        host.connected_peer = None;
        host.pending_approval = None;
        host.handle = Some(handle);
    }
    sync_lan_advertising_locked(state, &host);
    Ok(host.snapshot())
}

/// 停止被控端服务并撤回局域网广播，同时返回被取消的在途审批代次（U-M5 / U-M6）；
/// `blocking = true` 时同步回收工作线程（供退出时调用）。
pub(crate) fn stop_host_service_with_cancelled(
    state: &AppState,
    blocking: bool,
) -> (HostStatusSnapshot, Option<u64>) {
    let (old_handle, snapshot, cancelled_gen) = {
        let mut host = state.host.lock().unwrap_or_else(|e| e.into_inner());
        let old = host.handle.take();
        let cancelled = host.pending_approval.take().map(|p| p.generation);
        host.listen_addr = None;
        host.display_addr = None;
        host.connected_peer = None;
        host.active_controllers.clear();
        host.backend.clear();
        sync_lan_advertising_locked(state, &host);
        (old, host.snapshot(), cancelled)
    };

    if let Some(mut handle) = old_handle {
        if blocking {
            handle.stop();
        } else if let Err(err) = std::thread::Builder::new()
            .name("rc-stop-host".into())
            .spawn(move || {
                handle.stop();
            })
        {
            eprintln!("[rc-ui] spawn rc-stop-host thread failed ({err}); stopping inline");
        }
    }

    (snapshot, cancelled_gen)
}

/// 停止被控端服务并撤回局域网广播；`blocking = true` 时同步回收工作线程（供退出时调用）。
pub(crate) fn stop_host_service(state: &AppState, blocking: bool) -> HostStatusSnapshot {
    stop_host_service_with_cancelled(state, blocking).0
}

/// 应用退出或主窗口销毁时幂等回收认证维护线程、被控端服务、局域网发现线程与信令服务器客户端。
pub(crate) fn shutdown_host_and_lan(app: &AppHandle) {
    let state = app.state::<AppState>();
    state.keep_awake.stop();
    stop_shortcut_tap_runtime(&state);
    // LIFE-P1-2 + P2-2：Cmd+Q / 托盘退出前并行有界等待全部并发会话 QUIC `Bye` 冲刷至被控端（共享上限 300ms）。
    disconnect_all_sessions_blocking(app, Duration::from_millis(300));
    window::close_all_child_windows(app);
    // 退出前在主线程主动清理物理防窥隐私幕布，防止后续 `stop_host_service` join 线程时主队列已停而超时。
    #[cfg(target_os = "macos")]
    rc_capture_macos::clear_privacy_curtain();
    stop_auth_maintainer(&state);
    if let Some(mut mon) = state
        .network_monitor
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
    {
        mon.stop();
    }
    shutdown_signal_client(&state);
    let _ = stop_host_service(&state, true);
    let old_lan = state.lan.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(mut lan) = old_lan {
        lan.stop();
    }
}

/// 更新被控端密码的纯状态实现（便于离线单元测试）。
pub(super) fn set_host_password_inner(
    state: &AppState,
    password: Option<String>,
    regenerate: bool,
) -> Result<HostStatusSnapshot, String> {
    let validated_password = if regenerate {
        None
    } else {
        rc_ui::host_password::validate_custom_host_password(password)?
    };
    if state.is_service_proxy() {
        let req = if regenerate {
            ServiceRequest::RotateTempCode
        } else {
            ServiceRequest::SetPassword {
                password: validated_password,
            }
        };
        match call_agent_ipc(req, Duration::from_secs(3))? {
            ServiceResponse::PasswordChanged { .. } | ServiceResponse::Ok => {}
            ServiceResponse::Error { message } => return Err(message),
            other => return Err(format!("后台服务密码更新返回异常: {other:?}")),
        }
        return match call_agent_ipc(ServiceRequest::GetSnapshot, Duration::from_secs(2))? {
            ServiceResponse::Snapshot(snap) => Ok(HostStatusSnapshot::from_agent_snapshot(*snap)),
            ServiceResponse::Error { message } => Err(message),
            other => Err(format!("读取后台状态失败: {other:?}")),
        };
    }
    let mut host = state.host.lock().unwrap_or_else(|e| e.into_inner());
    if regenerate {
        host.password = host_bridge::generate_temp_code();
        host.custom_password = false;
    } else {
        match validated_password {
            Some(pw) => {
                host.password = pw;
                host.custom_password = true;
            }
            None => {
                host.password.clear();
                host.custom_password = true;
            }
        }
    }
    let opt_pw = (!host.password.is_empty()).then(|| host.password.clone());
    if let Some(handle) = host.handle.as_ref() {
        handle.set_password_mode(opt_pw, !host.custom_password);
    }
    sync_lan_advertising_locked(state, &host);
    Ok(host.snapshot())
}

/// 回写机主审批裁决的纯状态实现。
pub(super) fn respond_approval_inner(
    state: &AppState,
    generation: u64,
    accepted: bool,
) -> Result<(), String> {
    if state.is_service_proxy() {
        return match call_agent_ipc(
            ServiceRequest::RespondApproval {
                generation,
                accept: accepted,
            },
            Duration::from_secs(2),
        )? {
            ServiceResponse::Ok => Ok(()),
            ServiceResponse::Error { message } => Err(message),
            other => Err(format!("后台审批应答异常: {other:?}")),
        };
    }
    let mut host = state.host.lock().unwrap_or_else(|e| e.into_inner());
    let Some(handle) = host.handle.as_ref() else {
        return Err("被控端服务未启动".to_string());
    };
    let applied = handle.respond_approval(generation, accepted);
    if host
        .pending_approval
        .as_ref()
        .is_some_and(|p| p.generation == generation)
    {
        host.pending_approval = None;
    }
    if applied {
        Ok(())
    } else {
        Err("审批请求已过期或不存在".to_string())
    }
}

/// 返回本端作为控制端发起远控时上报给被控端的身份元数据 `(self_device_id, self_device_name, self_os)`。
pub(super) fn local_controller_identity(
    state: &AppState,
) -> (Option<String>, Option<String>, Option<String>) {
    let device_id = {
        let rt = state.server.lock().unwrap_or_else(|e| e.into_inner());
        rt.last_status
            .device_id
            .clone()
            .or_else(|| rt.config.cached_device_id.clone())
    };
    let name = Some(lan_discovery::local_hostname()).filter(|s| !s.trim().is_empty());
    let os = Some(std::env::consts::OS.to_string());
    (device_id, name, os)
}

/// 断开当前控制端连接的纯状态实现。
pub(super) fn disconnect_host_client_inner(state: &AppState) -> Result<(), String> {
    if state.is_service_proxy() {
        return match call_agent_ipc(ServiceRequest::DisconnectClient, Duration::from_secs(2))? {
            ServiceResponse::Ok => Ok(()),
            ServiceResponse::Error { message } => Err(message),
            other => Err(format!("后台断开控制端返回异常: {other:?}")),
        };
    }
    let host = state.host.lock().unwrap_or_else(|e| e.into_inner());
    let Some(handle) = host.handle.as_ref() else {
        return Err("被控端服务未启动".to_string());
    };
    handle.disconnect_client();
    Ok(())
}

/// 查询当前活跃控制端会话列表的纯状态实现（代理模式读 `AgentSnapshot`，独立模式读 `HostRuntime`）。
pub(super) fn get_active_controllers_inner(
    state: &AppState,
) -> Result<Vec<rc_client_core::host_bridge::ActiveControllerSession>, String> {
    if state.is_service_proxy() {
        return match call_agent_ipc(ServiceRequest::GetSnapshot, Duration::from_millis(800))? {
            ServiceResponse::Snapshot(snap) => Ok(snap.active_controllers),
            ServiceResponse::Error { message } => Err(message),
            other => Err(format!("读取后台活跃控制端列表返回异常: {other:?}")),
        };
    }
    let host = state.host.lock().unwrap_or_else(|e| e.into_inner());
    Ok(host
        .handle
        .as_ref()
        .map(|h| h.active_controllers())
        .unwrap_or_else(|| host.active_controllers.clone()))
}

/// 断开指定或全部活跃控制端远控连接的纯状态实现。
pub(super) fn disconnect_active_controllers_inner(
    state: &AppState,
    session_id: Option<String>,
) -> Result<bool, String> {
    if state.is_service_proxy() {
        return match call_agent_ipc(
            ServiceRequest::DisconnectControllers { session_id },
            Duration::from_secs(2),
        )? {
            ServiceResponse::ControllersDisconnected { disconnected } => Ok(disconnected),
            ServiceResponse::Ok => Ok(true),
            ServiceResponse::Error { message } => Err(message),
            other => Err(format!("后台断开控制端返回异常: {other:?}")),
        };
    }
    let host = state.host.lock().unwrap_or_else(|e| e.into_inner());
    let Some(handle) = host.handle.as_ref() else {
        return Err("被控端服务未启动".to_string());
    };
    Ok(handle.disconnect_controller(session_id))
}

/// IPC 命令：获取当前本机被控端状态快照（在阻塞线程池执行代理 IPC，避免阻塞 WebKit 主线程）。
#[tauri::command]
pub async fn get_host_status(app: AppHandle) -> Result<HostStatusSnapshot, String> {
    app.state::<AppState>().require_authenticated()?;
    let app_bg = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app_bg.state::<AppState>();
        if state.is_service_proxy() {
            if let Ok(ServiceResponse::Snapshot(snap)) =
                call_agent_ipc(ServiceRequest::GetSnapshot, Duration::from_millis(500))
            {
                return Ok(HostStatusSnapshot::from_agent_snapshot(*snap));
            }
        }
        let snap = state
            .host
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .snapshot();
        Ok(snap)
    })
    .await
    .map_err(|e| format!("获取被控端状态任务异常：{e}"))?
}

/// IPC 命令：检测当前系统权限状态（代理模式下优先探测后台 `rc-host-agent` 进程真实权限；在阻塞线程池执行避免冻结主线程）。
#[tauri::command]
pub async fn check_permissions(app: AppHandle) -> Result<PermissionSnapshot, String> {
    let app_bg = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app_bg.state::<AppState>();
        if state.is_service_proxy() {
            if let Ok(ServiceResponse::Snapshot(snap)) = call_agent_ipc(
                ServiceRequest::TriggerPermissionCheck,
                Duration::from_secs(2),
            ) {
                return snap.permissions;
            }
        }
        let perms = permissions::check_permissions();
        if !state.is_service_proxy()
            && state.gate_state() == AppGateState::Authenticated
            && permissions::ensure_host_ready(&perms).is_ok()
            && state
                .host
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .handle
                .is_none()
        {
            auto_start_host_if_permitted(&state);
        }
        perms
    })
    .await
    .map_err(|e| format!("检测系统权限任务异常：{e}"))
}

/// IPC 命令：请求 macOS 屏幕录制权限并返回最新系统权限快照（在阻塞线程池执行，避免 XPC 与自动启动被控端阻塞主线程）。
#[tauri::command]
pub async fn request_screen_recording_permission(
    app: AppHandle,
) -> Result<PermissionSnapshot, String> {
    let app_bg = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app_bg.state::<AppState>();
        let perms = permissions::request_screen_recording();
        if !state.is_service_proxy()
            && state.gate_state() == AppGateState::Authenticated
            && permissions::ensure_host_ready(&perms).is_ok()
            && state
                .host
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .handle
                .is_none()
        {
            auto_start_host_if_permitted(&state);
        }
        perms
    })
    .await
    .map_err(|e| format!("请求屏幕录制权限任务异常：{e}"))
}

/// IPC 命令：打开指定权限对应的系统设置隐私面板（`"screen_recording"` / `"accessibility"` / `"input_monitoring"`）。
#[tauri::command]
pub fn open_permission_settings(kind: String) -> Result<(), UiCommandError> {
    permissions::open_permission_settings(&kind).map_err(|err| {
        let ui_err = permissions::permission_kind_ui_error(&kind, Some(err.clone()));
        UiCommandError::from_ui_error_with_message(err, ui_err)
    })
}

pub(super) fn persist_prefs_mutation(
    state: &AppState,
    path: &Path,
    mutate: impl FnOnce(&mut AppPrefs),
) -> Result<(), String> {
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
    mutate(&mut next);
    app_prefs::save_to_path(path, &next)?;
    *state.prefs.lock().unwrap_or_else(|e| e.into_inner()) = next;
    Ok(())
}

pub(super) fn persist_custom_host_password_to_path(
    state: &AppState,
    custom_password: Option<String>,
    path: &Path,
) -> Result<(), String> {
    let custom_password = match custom_password {
        None => None,
        Some(pw) if pw.is_empty() => Some(String::new()),
        Some(pw) => {
            Some(rc_ui::host_password::validate_custom_host_password(Some(pw))?.unwrap_or_default())
        }
    };
    persist_prefs_mutation(state, path, |prefs| {
        prefs.custom_host_password = custom_password;
    })
}

/// 认证放行且系统权限均就绪时自动启用被控端监听（默认始终承接同账号本人免密自控；是否放行他人由 `prefs.allow_remote_assist` 控制）。
pub(crate) fn auto_start_host_if_permitted(state: &AppState) {
    let allow_assist = state
        .prefs
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .allow_remote_assist;
    let perms = permissions::check_permissions();
    if permissions::ensure_host_ready(&perms).is_ok() {
        let default_addr = host_bridge::default_host_listen_addr();
        let _ = start_host_service_with_policy(state, default_addr, true, allow_assist);
    }
}

/// IPC 命令：开启或关闭本机「允许他人远程协助」服务（入口强门禁校验 `gate == Authenticated`；
/// 开启前在 macOS 校验必需系统权限；关闭时始终保留仅本人免密自控通道监听并拒绝外来协助；
/// 同步更新局域网信标、信令服务器在线状态与持久化偏好，关闭时取消在途外来审批弹窗 U-M5）。
#[tauri::command]
pub async fn set_host_enabled(
    enabled: bool,
    app: AppHandle,
) -> Result<HostStatusSnapshot, UiCommandError> {
    {
        let state = app.state::<AppState>();
        state
            .require_unlocked()
            .map_err(UiCommandError::from_auth_gate_error)?;
        state
            .require_authenticated()
            .map_err(UiCommandError::from_auth_gate_error)?;
    }
    let app_bg = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app_bg.state::<AppState>();
        let _host_mut = state
            .host_mutation_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if enabled {
            let prefs_path = app_prefs::default_prefs_path();
            let snapshot = {
                if state.is_service_proxy() {
                    let snap = match call_agent_ipc(
                        ServiceRequest::SetRemoteAssist { enabled: true },
                        Duration::from_secs(3),
                    )
                    .map_err(UiCommandError::from_host_error)?
                    {
                        ServiceResponse::Snapshot(s) => HostStatusSnapshot::from_agent_snapshot(*s),
                        ServiceResponse::Error { message } => {
                            return Err(UiCommandError::from_host_error(message));
                        }
                        other => {
                            return Err(UiCommandError::from_host_error(format!(
                                "后台开启远程协助返回异常: {other:?}"
                            )));
                        }
                    };
                    let _io = state
                        .prefs_io_lock
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    if let Ok(_file_lock) = rc_ui::file_lock::acquire_file_lock_or_err(
                        &prefs_path,
                        Duration::from_secs(3),
                    ) {
                        let loaded = app_prefs::load_from_path(&prefs_path);
                        *state.prefs.lock().unwrap_or_else(|e| e.into_inner()) = loaded;
                    } else {
                        eprintln!(
                            "[rc-ui] 代理开启远程协助后刷新 prefs 缓存获取文件锁超时，保留内存副本"
                        );
                    }
                    snap
                } else {
                    let perms = permissions::check_permissions();
                    if let Err(ui_err) = permissions::ensure_host_ready_ui_error(&perms) {
                        let msg = permissions::ensure_host_ready(&perms)
                            .err()
                            .unwrap_or_else(|| ui_err.message.clone());
                        return Err(UiCommandError::from_ui_error_with_message(msg, *ui_err));
                    }

                    let _io = state
                        .prefs_io_lock
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    let _file_lock = rc_ui::file_lock::acquire_file_lock_or_err(
                        &prefs_path,
                        Duration::from_secs(3),
                    )
                    .map_err(UiCommandError::from_host_error)?;
                    let (prev_allow, mut next_prefs) = {
                        let prefs = state.prefs.lock().unwrap_or_else(|e| e.into_inner());
                        (prefs.allow_remote_assist, prefs.clone())
                    };
                    next_prefs.allow_remote_assist = true;
                    app_prefs::save_to_path(&prefs_path, &next_prefs)
                        .map_err(UiCommandError::from_host_error)?;
                    *state.prefs.lock().unwrap_or_else(|e| e.into_inner()) = next_prefs;

                    let default_addr = host_bridge::default_host_listen_addr();
                    match start_host_service_with_policy(&state, default_addr, true, true) {
                        Ok(snap) => snap,
                        Err(err) => {
                            let mut reverted = state
                                .prefs
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .clone();
                            reverted.allow_remote_assist = prev_allow;
                            let _ = app_prefs::save_to_path(&prefs_path, &reverted);
                            *state.prefs.lock().unwrap_or_else(|e| e.into_inner()) = reverted;
                            return Err(UiCommandError::from_host_error(err));
                        }
                    }
                }
            };
            drop(_host_mut);
            sync_assist_state_to_server(&app_bg, &state, true);
            Ok(snapshot)
        } else {
            let prefs_path = app_prefs::default_prefs_path();
            let (snapshot, cancelled_gen) = {
                if state.is_service_proxy() {
                    let snap = match call_agent_ipc(
                        ServiceRequest::SetRemoteAssist { enabled: false },
                        Duration::from_secs(3),
                    )
                    .map_err(UiCommandError::from_host_error)?
                    {
                        ServiceResponse::Snapshot(s) => HostStatusSnapshot::from_agent_snapshot(*s),
                        ServiceResponse::Error { message } => {
                            return Err(UiCommandError::from_host_error(message));
                        }
                        other => {
                            return Err(UiCommandError::from_host_error(format!(
                                "后台关闭远程协助返回异常: {other:?}"
                            )));
                        }
                    };
                    {
                        let mut host = state.host.lock().unwrap_or_else(|e| e.into_inner());
                        host.allow_remote_assist = false;
                    }
                    let _io = state
                        .prefs_io_lock
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    if let Ok(_file_lock) = rc_ui::file_lock::acquire_file_lock_or_err(
                        &prefs_path,
                        Duration::from_secs(3),
                    ) {
                        let loaded = app_prefs::load_from_path(&prefs_path);
                        *state.prefs.lock().unwrap_or_else(|e| e.into_inner()) = loaded;
                    } else {
                        eprintln!(
                            "[rc-ui] 代理关闭远程协助后刷新 prefs 缓存获取文件锁超时，保留内存副本"
                        );
                    }
                    (snap, None)
                } else {
                    let _io = state
                        .prefs_io_lock
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    let _file_lock = rc_ui::file_lock::acquire_file_lock_or_err(
                        &prefs_path,
                        Duration::from_secs(3),
                    )
                    .map_err(UiCommandError::from_host_error)?;
                    let mut next_prefs = state
                        .prefs
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone();
                    next_prefs.allow_remote_assist = false;
                    app_prefs::save_to_path(&prefs_path, &next_prefs)
                        .map_err(UiCommandError::from_host_error)?;
                    *state.prefs.lock().unwrap_or_else(|e| e.into_inner()) = next_prefs;
                    let (snapshot, cancelled_gen) = {
                        let mut host = state.host.lock().unwrap_or_else(|e| e.into_inner());
                        host.allow_remote_assist = false;
                        let cancelled = host.pending_approval.take().map(|p| p.generation);
                        if let Some(handle) = host.handle.as_ref() {
                            if let Some(gen) = cancelled {
                                let _ = handle.respond_approval(gen, false);
                            }
                            handle.set_allow_remote_assist(false);
                        }
                        sync_lan_advertising_locked(&state, &host);
                        (host.snapshot(), cancelled)
                    };
                    (snapshot, cancelled_gen)
                }
            };
            refresh_host_security_runtime(&state);
            drop(_host_mut);
            sync_assist_state_to_server(&app_bg, &state, false);
            if let Some(generation) = cancelled_gen {
                let _ = app_bg.emit(
                    "host://update",
                    &HostUpdate::ApprovalCancelled { generation },
                );
            }
            Ok(snapshot)
        }
    })
    .await
    .map_err(|e| UiCommandError::from_host_error(format!("切换远程协助服务任务异常：{e}")))?
}

/// IPC 命令：设置自定义访问密码或重新生成临时验证码，并立即同步至活动被控端及持久化偏好。
#[tauri::command]
pub async fn set_host_password(
    password: Option<String>,
    regenerate: bool,
    app: AppHandle,
) -> Result<HostStatusSnapshot, String> {
    {
        let state = app.state::<AppState>();
        state.require_unlocked()?;
        state.require_authenticated()?;
    }
    let app_bg = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app_bg.state::<AppState>();
        let _host_mut = state
            .host_mutation_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let snap = set_host_password_inner(&state, password, regenerate)?;
        if state.is_service_proxy() {
            let prefs_path = app_prefs::default_prefs_path();
            let _io = state
                .prefs_io_lock
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Ok(_file_lock) =
                rc_ui::file_lock::acquire_file_lock_or_err(&prefs_path, Duration::from_secs(3))
            {
                let loaded = app_prefs::load_from_path(&prefs_path);
                *state.prefs.lock().unwrap_or_else(|e| e.into_inner()) = loaded;
            } else {
                eprintln!("[rc-ui] 代理改密后刷新 prefs 缓存获取文件锁超时，保留内存副本");
            }
            return Ok(snap);
        }
        let persisted_pw = if regenerate {
            None
        } else {
            Some(snap.password.clone())
        };
        if let Err(err) = persist_custom_host_password_to_path(
            &state,
            persisted_pw,
            &app_prefs::default_prefs_path(),
        ) {
            eprintln!("[rc-ui] 持久化 custom_host_password 失败：{err}");
        }
        sync_standalone_status_bar(&state);
        Ok(snap)
    })
    .await
    .map_err(|e| format!("更新被控端密码任务异常：{e}"))?
}

/// IPC 命令：回写机主连接审批弹窗的同意/拒绝裁决。
#[tauri::command]
pub async fn respond_approval(
    generation: u64,
    accepted: bool,
    app: AppHandle,
) -> Result<(), String> {
    {
        let state = app.state::<AppState>();
        state.require_unlocked()?;
        state.require_authenticated()?;
    }
    let app_bg = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app_bg.state::<AppState>();
        respond_approval_inner(&state, generation, accepted)
    })
    .await
    .map_err(|e| format!("回写连接审批任务异常：{e}"))?
}

/// IPC 命令：主动断开当前接入本机的控制端会话（被控端继续监听新连接）。
#[tauri::command]
pub async fn disconnect_host_client(app: AppHandle) -> Result<(), String> {
    {
        let state = app.state::<AppState>();
        state.require_unlocked()?;
        state.require_authenticated()?;
    }
    let app_bg = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app_bg.state::<AppState>();
        disconnect_host_client_inner(&state)
    })
    .await
    .map_err(|e| format!("断开控制端会话任务异常：{e}"))?
}

/// IPC 命令：获取当前正在控制本机的活跃控制端会话列表（兼容代理模式与独立模式）。
#[tauri::command]
pub async fn get_active_controllers(
    app: AppHandle,
) -> Result<Vec<rc_client_core::host_bridge::ActiveControllerSession>, String> {
    let app_bg = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app_bg.state::<AppState>();
        get_active_controllers_inner(&state)
    })
    .await
    .map_err(|e| format!("查询活跃控制端列表任务异常：{e}"))?
}

/// IPC 命令：主动断开指定或全部正在控制本机的活跃控制端连接。
#[tauri::command]
pub async fn disconnect_active_controllers(
    session_id: Option<String>,
    app: AppHandle,
) -> Result<bool, String> {
    let app_bg = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app_bg.state::<AppState>();
        disconnect_active_controllers_inner(&state, session_id)
    })
    .await
    .map_err(|e| format!("断开活跃控制端连接任务异常：{e}"))?
}

pub(super) async fn force_disconnect_remote_device_inner(
    state: &AppState,
    device_id: String,
    controller_device_id: Option<String>,
    session_id: Option<String>,
) -> Result<(), UiCommandError> {
    state
        .require_unlocked()
        .map_err(UiCommandError::from_auth_gate_error)?;
    state
        .require_authenticated()
        .map_err(UiCommandError::from_auth_gate_error)?;

    let norm_device_id = normalize_device_id_for_match(&device_id);
    if norm_device_id.is_empty() {
        return Err(UiCommandError::from_validation_error(
            "目标设备 ID 不能为空",
        ));
    }
    let controller_device_id = controller_device_id
        .map(|s| normalize_device_id_for_match(&s))
        .filter(|s| !s.is_empty());
    let session_id = session_id
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    if state.is_service_proxy() {
        let res = tauri::async_runtime::spawn_blocking(move || {
            match call_agent_ipc(
                ServiceRequest::ForceDisconnectRemoteDevice {
                    device_id: norm_device_id,
                    controller_device_id,
                    session_id,
                },
                Duration::from_secs(5),
            )? {
                ServiceResponse::Ok => Ok(()),
                ServiceResponse::Error { message } => Err(message),
                other => Err(format!("后台远程断开设备返回异常: {other:?}")),
            }
        })
        .await
        .map_err(|e| {
            UiCommandError::from_session_or_signal_error(format!("远程断开设备任务异常：{e}"))
        })?;
        return res.map_err(UiCommandError::from_session_or_signal_error);
    }

    let client = {
        let rt = state.server.lock().unwrap_or_else(|e| e.into_inner());
        rt.signal_client.as_ref().cloned()
    };
    let Some(client) = client else {
        return Err(UiCommandError::from_session_or_signal_error(
            "请先在「设置 → 网络」配置并连接服务器",
        ));
    };
    if client.status().state != ServerConnectionState::Connected {
        return Err(UiCommandError::from_session_or_signal_error(
            "请先在「设置 → 网络」配置并连接服务器",
        ));
    }

    let res = tauri::async_runtime::spawn_blocking(move || {
        client.force_disconnect_device(
            &norm_device_id,
            controller_device_id.as_deref(),
            session_id.as_deref(),
        )
    })
    .await
    .map_err(|e| {
        UiCommandError::from_session_or_signal_error(format!("远程断开设备任务异常：{e}"))
    })?;
    res.map_err(UiCommandError::from_session_or_signal_error)
}

/// IPC 命令：远程断开同账号目标被控端上的指定或全部活跃控制端会话（`force_disconnect_request`）。
#[tauri::command]
pub async fn force_disconnect_remote_device(
    device_id: String,
    controller_device_id: Option<String>,
    session_id: Option<String>,
    state: State<'_, AppState>,
) -> Result<(), UiCommandError> {
    force_disconnect_remote_device_inner(&state, device_id, controller_device_id, session_id).await
}

pub(super) fn sync_prefs_from_disk_if_proxy(state: &AppState) -> AppPrefs {
    if !state.is_service_proxy() {
        return state
            .prefs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
    }
    let prefs_path = app_prefs::default_prefs_path();
    let _io = state
        .prefs_io_lock
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let Ok(_file_lock) =
        rc_ui::file_lock::acquire_file_lock_or_err(&prefs_path, Duration::from_secs(3))
    else {
        eprintln!("[rc-ui] 代理模式同步磁盘 prefs 获取文件锁超时，回退返回内存副本");
        return state
            .prefs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
    };
    let latest = app_prefs::load_from_path(&prefs_path);
    *state.prefs.lock().unwrap_or_else(|e| e.into_inner()) = latest.clone();
    latest
}

/// IPC 命令：返回当前局域网发现的在线被控端设备列表快照（仅当启用 `show_lan_devices` 时返回，默认隐藏不暴露）。
#[tauri::command]
pub async fn list_lan_devices(app: AppHandle) -> Result<Vec<LanPeer>, String> {
    app.state::<AppState>().require_authenticated()?;
    let app_bg = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app_bg.state::<AppState>();
        let show_lan = sync_prefs_from_disk_if_proxy(&state).show_lan_devices;
        if !show_lan {
            return Ok(Vec::new());
        }
        let peers = state
            .lan
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|lan| lan.peers())
            .unwrap_or_default();
        Ok(peers)
    })
    .await
    .map_err(|e| format!("读取局域网设备列表任务异常：{e}"))?
}
