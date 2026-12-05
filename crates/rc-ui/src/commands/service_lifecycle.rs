//! 系统级后台服务托管、托盘/窗口生命周期与 GUI IPC 调度。

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use rc_ui::config_paths;
use rc_ui::metal_attach::{self, StatusBarAction, StatusBarDisplay};
use rc_ui::permissions::{self};
use rc_ui::server_config::ServerConnectionState;
use rc_ui::service_ipc::{IpcClient, ServiceRequest, ServiceResponse};
use rc_ui::service_manager::{self, ServiceStatusReport};
use rc_ui::signal_client::{self};
use tauri::{AppHandle, Emitter, Manager, State};

use crate::state::AppState;

use super::auth::{clear_controlled_panel_ui, post_auth_ready, stop_auth_maintainer};
use super::host::{shutdown_host_and_lan, stop_host_service};
use super::server_prefs::stop_signal_client_for_mode_switch;

/// 向后台 `rc-host-agent` 发送单次 IPC 请求。
pub(crate) fn call_agent_ipc(
    req: ServiceRequest,
    timeout: Duration,
) -> Result<ServiceResponse, String> {
    IpcClient::call(
        &config_paths::agent_socket_path(),
        &config_paths::ipc_secret_path(),
        req,
        timeout,
    )
}

const P2P_UDP_PORT_LEASE_TTL_MS: u64 = 30_000;

const P2P_UDP_PORT_RENEW_INTERVAL: Duration = Duration::from_secs(10);

const P2P_UDP_PORT_IPC_TIMEOUT: Duration = Duration::from_millis(500);

pub(super) struct CrossProcessUdpPortLeaseGuard {
    pub(super) sock_path: PathBuf,
    pub(super) secret_path: PathBuf,
    pub(super) lease_id: u64,
    pub(super) stop_state: Arc<(Mutex<bool>, Condvar)>,
    pub(super) renew_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl CrossProcessUdpPortLeaseGuard {
    fn spawn(
        sock_path: PathBuf,
        secret_path: PathBuf,
        lease_id: u64,
        lease_ttl_ms: u64,
        renew_interval: Duration,
    ) -> Self {
        let stop_state = Arc::new((Mutex::new(false), Condvar::new()));
        let stop_clone = Arc::clone(&stop_state);
        let sock_clone = sock_path.clone();
        let secret_clone = secret_path.clone();
        let thread = std::thread::Builder::new()
            .name(format!("rc-ui-udp-lease-{lease_id}"))
            .spawn(move || loop {
                let (lock, cvar) = &*stop_clone;
                let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                if *guard {
                    break;
                }
                let (guard, wait_res) = cvar
                    .wait_timeout(guard, renew_interval)
                    .unwrap_or_else(|e| e.into_inner());
                if *guard {
                    break;
                }
                drop(guard);
                if wait_res.timed_out() {
                    let _ = IpcClient::call(
                        &sock_clone,
                        &secret_clone,
                        ServiceRequest::RenewP2pUdpPort {
                            lease_id,
                            lease_ttl_ms,
                        },
                        P2P_UDP_PORT_IPC_TIMEOUT,
                    );
                }
            })
            .ok();
        Self {
            sock_path,
            secret_path,
            lease_id,
            stop_state,
            renew_thread: Mutex::new(thread),
        }
    }
}

impl Drop for CrossProcessUdpPortLeaseGuard {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.stop_state;
        {
            let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
            *stopped = true;
            cvar.notify_all();
        }
        if let Some(jh) = self
            .renew_thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = jh.join();
        }
        let _ = IpcClient::call(
            &self.sock_path,
            &self.secret_path,
            ServiceRequest::ReleaseP2pUdpPort {
                lease_id: self.lease_id,
            },
            P2P_UDP_PORT_IPC_TIMEOUT,
        );
    }
}

pub(crate) fn acquire_cross_process_udp_port_lease_at(
    sock_path: &Path,
    secret_path: &Path,
    port: u16,
    lease_ttl_ms: u64,
    renew_interval: Duration,
) -> Option<Box<dyn std::any::Any + Send + Sync>> {
    if port == 0 || !sock_path.exists() {
        return None;
    }
    match IpcClient::call(
        sock_path,
        secret_path,
        ServiceRequest::AcquireP2pUdpPort { port, lease_ttl_ms },
        P2P_UDP_PORT_IPC_TIMEOUT,
    ) {
        Ok(ServiceResponse::P2pUdpPortLease { lease_id }) => {
            Some(Box::new(CrossProcessUdpPortLeaseGuard::spawn(
                sock_path.to_path_buf(),
                secret_path.to_path_buf(),
                lease_id,
                lease_ttl_ms,
                renew_interval,
            )))
        }
        _ => None,
    }
}

/// 在 `rc-ui` GUI 主进程注册跨进程 P2P UDP 端口租约回调：当本地进程未持有 `UdpProbeSlot`
/// 时（系统后台服务代理模式下由 `rc-host-agent` 持有），经 `agent.sock` 申请、续期并释放端口租约。
pub(crate) fn register_cross_process_udp_port_hold_hook() {
    signal_client::set_external_udp_port_hold_hook(Some(Arc::new(|port| {
        let sock_path = config_paths::agent_socket_path();
        let secret_path = config_paths::ipc_secret_path();
        acquire_cross_process_udp_port_lease_at(
            &sock_path,
            &secret_path,
            port,
            P2P_UDP_PORT_LEASE_TTL_MS,
            P2P_UDP_PORT_RENEW_INTERVAL,
        )
    })));
}

fn send_background_services_reload_ipc(auth_changed: bool) {
    let secret_path = config_paths::ipc_secret_path();
    let req = if auth_changed {
        ServiceRequest::RefreshAuthAndCerts
    } else {
        ServiceRequest::ReloadPrefs
    };
    let _ = IpcClient::call(
        &config_paths::daemon_socket_path(),
        &secret_path,
        req.clone(),
        Duration::from_secs(2),
    );
    let _ = IpcClient::call(
        &config_paths::agent_socket_path(),
        &secret_path,
        req,
        Duration::from_secs(2),
    );
}

/// 异步通知后台 `rc-daemon` 与 `rc-host-agent` 重新加载配置/认证状态。
pub(crate) fn notify_background_services_reload(state: &AppState, auth_changed: bool) {
    if !state.is_service_proxy() {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("rc-notify-bg-reload".to_string())
        .spawn(move || send_background_services_reload_ipc(auth_changed));
}

/// 同步通知后台 `rc-daemon` 与 `rc-host-agent` 重新加载配置/认证状态（登录/改密/登出/刷新设备码等关键切换路径使用）。
pub(crate) fn notify_background_services_reload_sync(state: &AppState, auth_changed: bool) {
    if !state.is_service_proxy() {
        return;
    }
    send_background_services_reload_ipc(auth_changed);
}

/// IPC 命令：查询后台系统服务（LaunchDaemon / LaunchAgent / FileVault）安装与运行状态。
#[tauri::command]
pub async fn get_service_status() -> Result<ServiceStatusReport, String> {
    tauri::async_runtime::spawn_blocking(service_manager::query_service_status)
        .await
        .map_err(|e| format!("查询后台服务状态任务异常：{e}"))
}

/// 显示并前置 `"main"` 控制端主窗口（macOS 上同步恢复 `ActivationPolicy::Regular`、取消应用隐藏并激活至最前）。
pub(crate) fn show_and_focus_main_window(app: &AppHandle) {
    let st = app.state::<AppState>();
    if st.is_quitting() {
        return;
    }
    st.set_main_hidden_to_tray(false);
    #[cfg(target_os = "macos")]
    {
        let _ = app.set_activation_policy(tauri::ActivationPolicy::Regular);
    }
    metal_attach::activate_app_and_unhide();
    if let Some(win) = app.get_webview_window("main") {
        let _ = win.unminimize();
        let _ = win.show();
        let _ = win.set_focus();
    }
}

/// 在独立模式下于 macOS 主线程安装顶部菜单栏图标与交互动作。
pub(crate) fn install_standalone_status_bar(app: &AppHandle) {
    let st = app.state::<AppState>();
    if st.is_service_proxy() {
        return;
    }
    let server_snap = {
        let rt = st.server.lock().unwrap_or_else(|e| e.into_inner());
        rt.current_status()
    };
    let (connected_peer, active_controllers) = {
        let host = st.host.lock().unwrap_or_else(|e| e.into_inner());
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
    let initial = StatusBarDisplay {
        device_id: server_snap.device_id.or_else(|| {
            st.server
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
    };
    let app_cb = app.clone();
    let _ = metal_attach::install_status_bar(
        initial,
        Arc::new(move |action| match action {
            StatusBarAction::OpenMainGui => {
                show_and_focus_main_window(&app_cb);
            }
            StatusBarAction::DisconnectAllControllers => {
                let app_dc = app_cb.clone();
                let _ = std::thread::Builder::new()
                    .name("rc-ui-tray-disconnect".to_string())
                    .spawn(move || {
                        let st = app_dc.state::<AppState>();
                        let _ = super::host::disconnect_active_controllers_inner(&st, None);
                    });
            }
            StatusBarAction::QuitAll => {
                quit_app_completely_inner(&app_cb);
            }
        }),
    );
}

/// 执行「整体退出」：设置退出标志、停止本地及后台守护服务并退出主程序。
pub(crate) fn quit_app_completely_inner(app: &AppHandle) {
    let st = app.state::<AppState>();
    if st.quitting.swap(true, Ordering::AcqRel) {
        return;
    }
    st.mark_quitting();
    let is_proxy = st.is_service_proxy();
    let app_worker = app.clone();
    let _ = std::thread::Builder::new()
        .name("rc-quit-all".to_string())
        .spawn(move || {
            let st_worker = app_worker.state::<AppState>();
            st_worker.dock_proxies.shutdown_all();
            stop_gui_ipc(&st_worker);
            if is_proxy {
                let secret_path = config_paths::ipc_secret_path();
                let _ = IpcClient::call(
                    &config_paths::agent_socket_path(),
                    &secret_path,
                    ServiceRequest::QuitAll,
                    Duration::from_millis(800),
                );
                let _ = IpcClient::call(
                    &config_paths::daemon_socket_path(),
                    &secret_path,
                    ServiceRequest::QuitAll,
                    Duration::from_millis(800),
                );
            }
            shutdown_host_and_lan(&app_worker);
            let app_ui = app_worker.clone();
            let _ = app_worker.run_on_main_thread(move || {
                metal_attach::remove_status_bar();
                app_ui.exit(0);
            });
        });
}

/// 收到后台菜单栏「整体退出」通知（经 `gui.sock` 或代理看门狗兜底）后干净退出前台 `rc-ui`：
/// - 绝不在持有任何锁期间调用 `exit(0)`；
/// - 异步在独立线程先留出极短窗口确保 IPC `Ok` 响应写回对端，再停 `gui.sock`、清理本地资源并在主线程退出。
pub(crate) fn quit_frontend_for_background_quit_all(app: &AppHandle) {
    let st = app.state::<AppState>();
    if st.quitting.swap(true, Ordering::AcqRel) {
        return;
    }
    st.mark_quitting();
    let app_worker = app.clone();
    let _ = std::thread::Builder::new()
        .name("rc-gui-quit-all".to_string())
        .spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            let st_worker = app_worker.state::<AppState>();
            st_worker.dock_proxies.shutdown_all();
            stop_gui_ipc(&st_worker);
            shutdown_host_and_lan(&app_worker);
            let app_ui = app_worker.clone();
            let _ = app_worker.run_on_main_thread(move || {
                metal_attach::remove_status_bar();
                app_ui.exit(0);
            });
        });
}

/// 在后台服务唤醒后，按最新运行态平滑切换前台至代理模式（持 `service_transition_lock` 串行化）。
fn sync_proxy_mode_after_wake(app: &AppHandle) -> ServiceStatusReport {
    let st = app.state::<AppState>();
    let _transition_guard = st
        .service_transition_lock
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if st.is_quitting() {
        return service_manager::query_service_status();
    }
    let mut report = service_manager::query_service_status();
    if report.installed && !report.manual_stopped && !report.proxy_active {
        for _ in 0..10 {
            if st.is_quitting() {
                break;
            }
            std::thread::sleep(Duration::from_millis(150));
            report = service_manager::query_service_status();
            if report.proxy_active {
                break;
            }
        }
    }
    if report.proxy_active && !st.is_service_proxy() && !st.is_quitting() {
        stop_auth_maintainer(&st);
        let _ = stop_host_service(&st, true);
        clear_controlled_panel_ui(app);
        let _ = stop_signal_client_for_mode_switch(&st);
        st.keep_awake.stop();

        st.set_service_proxy(true);
        st.rebind_storage_to_active_paths();
        rebind_gui_ipc(app);
        let _ = app.run_on_main_thread(move || {
            metal_attach::remove_status_bar();
        });
        notify_background_services_reload_sync(&st, true);
        let _ = app.emit("gate://status", &st.gate_status_snapshot());
    }
    report
}

/// 在 `RunEvent::Reopen` 或 `OpenMainGui` 触发时，若已安装系统服务且处于整体退出暂停态或尚未进入代理态，
/// 在独立后台线程非阻塞唤醒后台服务（由 `service_manager::try_wake_services_on_launch` 原子防重入，绝不阻塞主线程/IPC 线程）。
pub(crate) fn trigger_background_service_wake_if_needed(app: &AppHandle) {
    let st = app.state::<AppState>();
    if st.is_quitting() || !config_paths::is_service_managed() {
        return;
    }
    let manual_stopped = config_paths::manual_stop_path().exists();
    if !manual_stopped && st.is_service_proxy() {
        return;
    }
    let app_wake = app.clone();
    let _ = std::thread::Builder::new()
        .name("rc-wake-services".to_string())
        .spawn(move || {
            if !service_manager::try_wake_services_on_launch() {
                return;
            }
            let report = sync_proxy_mode_after_wake(&app_wake);
            let _ = app_wake.emit("service://status", &report);
        });
}

/// IPC 命令：手动唤醒已安装的 macOS 系统级后台服务（清除 `manual-stop` 并拉起后台进程，无需重装或管理员密码）。
#[tauri::command]
pub async fn wake_system_services(app: AppHandle) -> Result<ServiceStatusReport, String> {
    app.state::<AppState>().require_unlocked()?;
    let app_for_blocking = app.clone();
    let report = tauri::async_runtime::spawn_blocking(move || {
        let st = app_for_blocking.state::<AppState>();
        if st.is_quitting() {
            return Err("应用正在退出，无法启动后台服务".to_string());
        }
        service_manager::wake_services_on_launch();
        let report = sync_proxy_mode_after_wake(&app_for_blocking);
        if !report.installed {
            return Err("尚未安装系统级后台服务，请先点击「安装系统后台服务」".to_string());
        }
        if !report.proxy_active {
            return Err(
                "已尝试唤醒后台服务但进程仍未响应，请稍候重试或点击「重新安装服务」".to_string(),
            );
        }
        Ok(report)
    })
    .await
    .map_err(|e| format!("启动系统后台服务任务异常：{e}"))??;
    let _ = app.emit("service://status", &report);
    Ok(report)
}

/// IPC 命令：一键安装并启动 macOS 系统级后台服务（LaunchDaemon + 双会话 LaunchAgent）。
#[tauri::command]
pub async fn install_system_service(app: AppHandle) -> Result<ServiceStatusReport, String> {
    app.state::<AppState>().require_unlocked()?;
    let app_for_blocking = app.clone();
    let report = tauri::async_runtime::spawn_blocking(move || {
        let st = app_for_blocking.state::<AppState>();
        let _transition_guard = st
            .service_transition_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // 安装前先释放独立模式占用的 9901 端口与信令/认证线程，避免与后台 Agent 冲突。
        stop_auth_maintainer(&st);
        let _ = stop_host_service(&st, true);
        clear_controlled_panel_ui(&app_for_blocking);
        let _ = stop_signal_client_for_mode_switch(&st);

        let install_res = service_manager::install_system_service();
        match install_res {
            Ok(mut report) => {
                if report.installed && !report.manual_stopped && !report.proxy_active {
                    for _ in 0..20 {
                        std::thread::sleep(Duration::from_millis(200));
                        let latest = service_manager::query_service_status();
                        report = latest;
                        if report.proxy_active {
                            break;
                        }
                    }
                }
                let use_proxy = report.proxy_active || (report.installed && !report.manual_stopped);
                st.set_service_proxy(use_proxy);
                if use_proxy {
                    st.keep_awake.stop();
                    st.rebind_storage_to_active_paths();
                    rebind_gui_ipc(&app_for_blocking);
                    let _ = app_for_blocking.run_on_main_thread(move || {
                        metal_attach::remove_status_bar();
                    });
                    notify_background_services_reload_sync(&st, true);
                    let _ = app_for_blocking.emit("gate://status", &st.gate_status_snapshot());
                } else {
                    let app_main = app_for_blocking.clone();
                    let _ = app_for_blocking.run_on_main_thread(move || {
                        install_standalone_status_bar(&app_main);
                    });
                    post_auth_ready(&app_for_blocking, &st);
                }
                Ok(report)
            }
            Err(err) => {
                // 若用户取消管理员授权，先核查当前系统服务是否仍在托管：若仍在运行则保持代理模式，
                // 避免误切回独立模式产生双托盘图标与 9901 端口/设备连接冲突。
                let current = service_manager::query_service_status();
                let keep_proxy =
                    current.proxy_active || (current.installed && !current.manual_stopped);
                st.set_service_proxy(keep_proxy);
                if keep_proxy {
                    st.keep_awake.stop();
                    st.rebind_storage_to_active_paths();
                    rebind_gui_ipc(&app_for_blocking);
                    let _ = app_for_blocking.run_on_main_thread(move || {
                        metal_attach::remove_status_bar();
                    });
                    notify_background_services_reload_sync(&st, true);
                    let _ = app_for_blocking.emit("gate://status", &st.gate_status_snapshot());
                } else {
                    let app_main = app_for_blocking.clone();
                    let _ = app_for_blocking.run_on_main_thread(move || {
                        install_standalone_status_bar(&app_main);
                    });
                    post_auth_ready(&app_for_blocking, &st);
                }
                Err(err)
            }
        }
    })
    .await
    .map_err(|e| format!("安装系统后台服务任务异常：{e}"))??;
    let _ = app.emit("service://status", &report);
    Ok(report)
}

/// 卸载系统后台服务并切回独立托管模式时的运行时与 UI 收口动作接口（隔离 Tauri 与磁盘路径副作用，便于单元测试）。
pub(super) trait UninstallToStandaloneActions {
    fn clear_controlled_panel_ui(&mut self);
    fn rebind_storage_to_active_paths(&mut self);
    fn rebind_gui_ipc(&mut self);
    fn install_standalone_status_bar(&mut self);
    fn post_auth_ready(&mut self);
}

struct TauriUninstallToStandaloneActions<'a> {
    app: &'a AppHandle,
    state: &'a AppState,
}

impl UninstallToStandaloneActions for TauriUninstallToStandaloneActions<'_> {
    fn clear_controlled_panel_ui(&mut self) {
        clear_controlled_panel_ui(self.app);
    }

    fn rebind_storage_to_active_paths(&mut self) {
        self.state.rebind_storage_to_active_paths();
    }

    fn rebind_gui_ipc(&mut self) {
        rebind_gui_ipc(self.app);
    }

    fn install_standalone_status_bar(&mut self) {
        let app_main = self.app.clone();
        let _ = self.app.run_on_main_thread(move || {
            install_standalone_status_bar(&app_main);
        });
    }

    fn post_auth_ready(&mut self) {
        post_auth_ready(self.app, self.state);
    }
}

/// 卸载系统级后台服务后，收口代理模式「本机被控中」UI（发射空事件并关闭悬浮窗）并切回独立托管模式。
pub(super) fn complete_uninstall_to_standalone_with<A: UninstallToStandaloneActions>(
    state: &AppState,
    actions: &mut A,
) {
    state.set_service_proxy(false);
    // 卸载后 `sync_proxy_state_and_emit` 立即停止运行且新独立模式 poller 初始无状态，
    // 必须显式清空前端控制端列表并关闭代理期间可能残留的 `"controlled"` 悬浮窗。
    actions.clear_controlled_panel_ui();
    actions.rebind_storage_to_active_paths();
    actions.rebind_gui_ipc();
    {
        let mut rt = state.server.lock().unwrap_or_else(|e| e.into_inner());
        rt.shutting_down = false;
    }
    actions.install_standalone_status_bar();
    actions.post_auth_ready();
}

/// IPC 命令：卸载 macOS 系统级后台服务并无缝切回前台独立托管模式。
#[tauri::command]
pub async fn uninstall_system_service(app: AppHandle) -> Result<ServiceStatusReport, String> {
    app.state::<AppState>().require_unlocked()?;
    let app_for_blocking = app.clone();
    let report = tauri::async_runtime::spawn_blocking(move || {
        let st = app_for_blocking.state::<AppState>();
        let _transition_guard = st
            .service_transition_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let report = service_manager::uninstall_system_service()?;
        let mut actions = TauriUninstallToStandaloneActions {
            app: &app_for_blocking,
            state: &st,
        };
        complete_uninstall_to_standalone_with(&st, &mut actions);
        Ok::<_, String>(report)
    })
    .await
    .map_err(|e| format!("卸载系统后台服务任务异常：{e}"))??;
    let _ = app.emit("service://status", &report);
    Ok(report)
}

static PENDING_TRAY_PERM_CHECK: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// 记录一次尚未被前端确认的「从后台菜单栏发起的权限检查」唤醒信号。
pub(crate) fn mark_tray_perm_check_pending() {
    PENDING_TRAY_PERM_CHECK.store(true, Ordering::Release);
}

/// IPC 命令：消费一次后台菜单栏点击「检查系统权限…」留下的待处理唤醒标记。
#[tauri::command]
pub fn consume_tray_perm_check() -> bool {
    let marker = config_paths::run_dir().join("open-perm-check");
    let removed_file = std::fs::remove_file(&marker).is_ok();
    let had_pending = PENDING_TRAY_PERM_CHECK.swap(false, Ordering::AcqRel);
    removed_file || had_pending
}

/// S1 远控会话与 W2/W3/W4 远控工具窗口 label 列表（决定远控会话生命周期与断线自动重连）。
pub(super) const SESSION_AND_TOOL_LABELS: [&str; 4] =
    ["session", "terminal", "transfer", "portmap"];

/// 全部前台辅助子窗口 label 列表（在远控窗口外另含 W1 `"settings"`，用于 Dock 图标与代理前台存活判定）。
pub(super) const AUXILIARY_WINDOW_LABELS: [&str; 5] =
    ["session", "terminal", "transfer", "portmap", "settings"];

fn has_matching_window(app: &AppHandle, labels: &[&str], excluding_label: &str) -> bool {
    labels
        .iter()
        .any(|&label| label != excluding_label && app.get_webview_window(label).is_some())
}

/// 判断除 `excluding_label` 外是否仍有 S1 远控窗口、W2/W3/W4 工具窗口或单应用 Dock 代理打开（用于 `Destroyed` 回调防竞态与会话断连判定）。
pub(crate) fn has_other_session_or_tool_windows(app: &AppHandle, excluding_label: &str) -> bool {
    has_matching_window(app, &SESSION_AND_TOOL_LABELS, excluding_label)
        || app.state::<AppState>().dock_proxies.has_active_proxies()
}

/// 判断当前是否仍有 S1 远控窗口、任一 W2/W3/W4 工具窗口或单应用 Dock 代理打开。
pub(crate) fn has_any_session_or_tool_window(app: &AppHandle) -> bool {
    has_other_session_or_tool_windows(app, "")
}

/// 判断除 `excluding_label` 外是否仍有任意辅助子窗口或单应用 Dock 代理打开（含 W1 `"settings"`、S1 与 W2–W4）。
pub(crate) fn has_other_auxiliary_windows(app: &AppHandle, excluding_label: &str) -> bool {
    has_matching_window(app, &AUXILIARY_WINDOW_LABELS, excluding_label)
        || app.state::<AppState>().dock_proxies.has_active_proxies()
}

/// 判断当前是否仍有任意辅助子窗口打开（含 W1 `"settings"`、S1 与 W2–W4）。
pub(crate) fn has_any_auxiliary_window(app: &AppHandle) -> bool {
    has_other_auxiliary_windows(app, "")
}

/// IPC 命令：彻底「整体退出」RabbitControl（同时终止系统后台服务与控制端界面，不触发自动重启）。
#[tauri::command]
pub fn quit_app_completely(app: AppHandle) -> Result<(), String> {
    quit_app_completely_inner(&app);
    Ok(())
}

/// 立即停服并摘除当前前台单实例 `gui.sock`（幂等，防止退出时间窗内误应答 `OpenMainGui`）。
pub(crate) fn stop_gui_ipc(state: &AppState) {
    if let Some(mut old) = state
        .gui_ipc
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
    {
        old.stop();
    }
}

/// 推送给前端 `"app://update-restart-required"` 的事件载荷。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UpdateRestartRequiredPayload {
    /// 磁盘新应用包中的语义版本号（读取不到时为 `None`）。
    pub latest_version: Option<String>,
    /// 当前仍在运行的旧前台进程启动期版本号。
    pub current_version: String,
}

/// 判断主窗口当前是否处于可见且未最小化状态（决定升级退出后是否需要自拉起新版前台窗口）。
pub(crate) fn is_main_window_visible_for_relaunch(app: &AppHandle) -> bool {
    app.get_webview_window("main")
        .is_some_and(|w| w.is_visible().unwrap_or(false) && !w.is_minimized().unwrap_or(false))
}

/// 优雅退出当前前台 GUI 进程以完成版本升级（绝不写入 `manual-stop`，也不停掉后台服务）。
pub(crate) fn restart_gui_for_upgrade_inner(app: &AppHandle, relaunch: bool) {
    let st = app.state::<AppState>();
    if st.quitting.swap(true, Ordering::AcqRel) {
        return;
    }
    st.mark_quitting();
    let app_worker = app.clone();
    let _ = std::thread::Builder::new()
        .name("rc-gui-upgrade-restart".to_string())
        .spawn(move || {
            let st_worker = app_worker.state::<AppState>();
            st_worker.dock_proxies.shutdown_all();
            stop_gui_ipc(&st_worker);
            if !st_worker.is_service_proxy() {
                let handle_opt = {
                    let mut host = st_worker.host.lock().unwrap_or_else(|e| e.into_inner());
                    host.handle.take()
                };
                if let Some(mut handle) = handle_opt {
                    handle.stop_with_reason(rc_session::proto::ByeReason::SessionSwitching);
                }
            }
            shutdown_host_and_lan(&app_worker);
            if relaunch {
                let target_app = rc_ui::updater_macos::resolve_target_app_bundle();
                rc_ui::updater_macos::spawn_detached_relaunch(&target_app);
            }
            let app_ui = app_worker.clone();
            let _ = app_worker.run_on_main_thread(move || {
                metal_attach::remove_status_bar();
                app_ui.exit(0);
            });
        });
}

/// IPC 命令：用户在应用内点击「立即重启」后，重启当前前台 GUI 以切换至磁盘新版。
#[tauri::command]
pub fn restart_app_for_update(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    state.require_unlocked()?;
    restart_gui_for_upgrade_inner(&app, true);
    Ok(())
}

/// `gui.sock` 请求分发所需的轻量进程快照上下文（绝不触发主线程事件循环阻塞）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GuiIpcContext {
    pub pid: u32,
    pub binary_sha256: Option<String>,
    pub app_version: Option<String>,
    pub is_quitting: bool,
}

/// `gui.sock` 请求分发状态查询与动作回调接口（按需延迟查询并隔离 Tauri 副作用，便于单测验证空闲/忙碌语义）。
pub(crate) trait GuiIpcActions {
    fn is_busy(&mut self) -> bool;
    fn is_main_visible(&mut self) -> bool;
    fn on_open_main(&mut self);
    fn on_restart_busy(&mut self);
    fn on_restart_idle(&mut self, relaunch: bool);
    fn on_quit_all(&mut self);
}

/// 处理 `gui.sock` 收到的本地单实例唤醒、整体退出与升级重启请求（统一唯一实现，供 `rebind_gui_ipc` 与单测共用）。
///
/// - `Ping`：直接返回启动期缓存的 `binary_sha256` 与 `app_version`（不触及主线程事件循环）；
/// - `OpenMainGui`：`is_quitting == true` 时拒绝，否则异步前置主窗口并按需非阻塞唤醒暂停态后台服务；
/// - `QuitAll`（后台菜单栏发起「整体退出」）：先返回 `ServiceResponse::Ok` 避免阻塞后台退出，并异步触发前台干净退出；
/// - `RestartForUpgrade`（后台无头升级通知）：仅在 `!is_quitting` 时按需查询 `is_busy` 与 `is_main_visible`；
///   忙碌时发送 `"app://update-restart-required"` 并返回 `active_session_busy`，空闲时按主窗可见性决定是否自拉起后退出；
/// - `ExitForUpgradeTakeover`（新实例启动接管）：仅在 `!is_quitting` 时按需查询 `is_busy`；
///   忙碌时发送 `"app://update-restart-required"` 并返回 `active_session_busy`，空闲时直接静默退出（`relaunch = false`），不额外拉起进程。
pub(crate) fn dispatch_gui_ipc_request<A: GuiIpcActions>(
    req: ServiceRequest,
    ctx: &GuiIpcContext,
    actions: &mut A,
) -> ServiceResponse {
    match req {
        ServiceRequest::Ping => ServiceResponse::Pong {
            pid: ctx.pid,
            session_type: rc_ui::service_ipc::ServiceSessionType::Standalone,
            binary_sha256: ctx.binary_sha256.clone(),
            app_version: ctx.app_version.clone(),
        },
        ServiceRequest::OpenMainGui => {
            if ctx.is_quitting {
                return ServiceResponse::Error {
                    message: "前台控制端正在退出，请重新启动".to_string(),
                };
            }
            actions.on_open_main();
            ServiceResponse::Ok
        }
        ServiceRequest::QuitAll => {
            if ctx.is_quitting {
                return ServiceResponse::Ok;
            }
            actions.on_quit_all();
            ServiceResponse::Ok
        }
        ServiceRequest::ShowControlledPanel => {
            if ctx.is_quitting {
                return ServiceResponse::Error {
                    message: "前台控制端正在退出，请重新启动".to_string(),
                };
            }
            // 旧版兼容：独立悬浮状态窗已合入主界面全局横幅，此处保持安全 no-op。
            ServiceResponse::Ok
        }
        ServiceRequest::RestartForUpgrade => {
            if ctx.is_quitting {
                return ServiceResponse::Ok;
            }
            if actions.is_busy() {
                actions.on_restart_busy();
                return ServiceResponse::Error {
                    message: "active_session_busy".to_string(),
                };
            }
            let relaunch = actions.is_main_visible();
            actions.on_restart_idle(relaunch);
            ServiceResponse::Ok
        }
        ServiceRequest::ExitForUpgradeTakeover => {
            if ctx.is_quitting {
                return ServiceResponse::Ok;
            }
            if actions.is_busy() {
                actions.on_restart_busy();
                return ServiceResponse::Error {
                    message: "active_session_busy".to_string(),
                };
            }
            actions.on_restart_idle(false);
            ServiceResponse::Ok
        }
        _ => ServiceResponse::Error {
            message:
                "gui.sock 仅支持 Ping、OpenMainGui、QuitAll、ShowControlledPanel、RestartForUpgrade 与 ExitForUpgradeTakeover"
                    .to_string(),
        },
    }
}

struct TauriGuiIpcActions<'a> {
    app: &'a AppHandle,
    state: &'a AppState,
}

impl GuiIpcActions for TauriGuiIpcActions<'_> {
    fn is_busy(&mut self) -> bool {
        self.state.has_outbound_session_activity()
            || has_any_session_or_tool_window(self.app)
            || self.state.dock_proxies.has_active_proxies()
    }

    fn is_main_visible(&mut self) -> bool {
        is_main_window_visible_for_relaunch(self.app)
    }

    fn on_open_main(&mut self) {
        trigger_background_service_wake_if_needed(self.app);
        let app_ui = self.app.clone();
        let _ = self.app.run_on_main_thread(move || {
            show_and_focus_main_window(&app_ui);
        });
    }

    fn on_restart_busy(&mut self) {
        let target_app = rc_ui::updater_macos::resolve_target_app_bundle();
        let latest_version = rc_ui::updater_macos::read_app_bundle_version(&target_app);
        let payload = UpdateRestartRequiredPayload {
            latest_version,
            current_version: rc_ui::updater_macos::resolve_current_app_version(),
        };
        let _ = self.app.emit("app://update-restart-required", &payload);
    }

    fn on_restart_idle(&mut self, relaunch: bool) {
        restart_gui_for_upgrade_inner(self.app, relaunch);
    }

    fn on_quit_all(&mut self) {
        quit_frontend_for_background_quit_all(self.app);
    }
}

/// 在当前生效运行目录重新绑定前台 GUI 单实例唤醒与升级协调 `gui.sock`。
pub(crate) fn rebind_gui_ipc(app: &AppHandle) {
    let st = app.state::<AppState>();
    stop_gui_ipc(&st);
    if st.is_quitting() {
        return;
    }
    if let Ok(secret) =
        rc_ui::service_ipc::read_or_create_ipc_secret(&config_paths::ipc_secret_path())
    {
        let app_wake = app.clone();
        let cached_sha = rc_ui::service_ipc::current_exe_sha256();
        let cached_ver = Some(rc_ui::updater_macos::resolve_current_app_version());
        if let Ok(gui_srv) = rc_ui::service_ipc::IpcServer::bind(
            config_paths::gui_socket_path(),
            secret,
            move |req| {
                let st_req = app_wake.state::<AppState>();
                let ctx = GuiIpcContext {
                    pid: std::process::id(),
                    binary_sha256: cached_sha.clone(),
                    app_version: cached_ver.clone(),
                    is_quitting: st_req.is_quitting(),
                };
                let mut actions = TauriGuiIpcActions {
                    app: &app_wake,
                    state: &st_req,
                };
                dispatch_gui_ipc_request(req, &ctx, &mut actions)
            },
        ) {
            let mut slot = st.gui_ipc.lock().unwrap_or_else(|e| e.into_inner());
            if st.is_quitting() {
                drop(slot);
                let mut srv = gui_srv;
                srv.stop();
            } else {
                *slot = Some(gui_srv);
            }
        }
    }
}
