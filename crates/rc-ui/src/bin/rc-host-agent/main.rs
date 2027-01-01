//! RabbitControl 双会话被控端宿主 Agent（`com.rabbitcontrol.agent`）。
//!
//! 根据所在 macOS 会话自动切换行为：
//! - **LoginWindow（登录密码界面前）**：只启用本人自控 `OwnerTicket` PoP 或已显式配置固定
//!   密码的无人值守连接；不创建 Menu Bar 图标，不弹出交互式审批。
//! - **Aqua（已登录桌面）**：检测屏幕录制与辅助功能权限；权限齐备时挂载硬件采集与注入被控
//!   服务，缺权限时进入安全降级模式避免无限重启；安装顶部 Menu Bar `NSStatusItem` 图标，支持
//!   打开控制端 GUI、复制设备码、打开权限向导、切换远程协助以及无密码「整体退出」。

#![deny(unsafe_code)]

mod agent_state;
mod cert_sync;
mod event_pump;
mod host_lifecycle;
mod instance_lock;
mod ipc_and_signal;
mod power_ctrl;

use std::fs;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rc_session::proto::ByeReason;
use rc_ui::config_paths;
use rc_ui::metal_attach::{self, StatusBarAction};
use rc_ui::network_monitor::NetworkMonitorHandle;
use rc_ui::service_ipc::{
    current_exe_sha256, read_or_create_ipc_secret, IpcServer, ServiceSessionType,
};

use agent_state::{AgentInner, AgentWaker};
use host_lifecycle::{
    AgentCoordinator, LoginWindowWaker, SocketWatchdogHandle, SOCKET_WATCHDOG_INTERVAL,
};
use instance_lock::{
    acquire_agent_instance_lock_or_standby, agent_lock_path, current_process_agent_user_auth,
    fatal_startup_cooldown_cancelled, retry_startup_op_cancelable, sleep_cancelable,
    AgentLockOutcome, AgentUserAuth, StandbyConfig,
};
use ipc_and_signal::{handle_ipc_request, launch_main_gui};

const STARTUP_TRANSIENT_RETRY_DELAYS: [Duration; 3] = [
    Duration::from_millis(200),
    Duration::from_millis(500),
    Duration::from_millis(1_000),
];
const FATAL_STARTUP_COOLDOWN: Duration = Duration::from_secs(15);
/// `manual-stop` 标记文件检查节流间隔（退出请求本身经 IPC / 信号立即置位 `stop_flag` + 唤醒，1s 兜底足矣）。
const MANUAL_STOP_CHECK_INTERVAL: Duration = Duration::from_secs(1);
/// `LoginWindow` 无 AppKit 事件循环模式的稳态兜底唤醒间隔（500ms / 2 Hz）。
const LOGIN_WINDOW_IDLE_TICK: Duration = Duration::from_millis(500);

fn current_os_boot_id() -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        let out = std::process::Command::new("sysctl")
            .args(["-n", "kern.boottime"])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if s.is_empty() {
            None
        } else {
            Some(s)
        }
    }
    #[cfg(target_os = "linux")]
    {
        fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        None
    }
}

fn should_run_at_startup(stop_flag: &AtomicBool) -> bool {
    let stop_path = config_paths::manual_stop_path();
    if stop_flag.load(Ordering::Acquire) {
        return false;
    }
    if !stop_path.exists() {
        return true;
    }

    // 系统刚开机时，daemon 可能晚几十毫秒清理上一会话遗留的 manual-stop，稍作等待避免竞态误退。
    if let Some(cur_boot) = current_os_boot_id() {
        let boot_path = config_paths::boot_marker_path();
        let prev_boot = fs::read_to_string(&boot_path)
            .ok()
            .map(|s| s.trim().to_string());
        if prev_boot.as_deref() != Some(cur_boot.as_str()) {
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline {
                if stop_flag.load(Ordering::Acquire) {
                    return false;
                }
                if !stop_path.exists() {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }

    !stop_flag.load(Ordering::Acquire) && !stop_path.exists()
}

fn detect_session_type() -> ServiceSessionType {
    if let Ok(forced) = std::env::var("RC_FORCE_SESSION_TYPE") {
        match forced.trim().to_ascii_lowercase().as_str() {
            "login_window" | "loginwindow" => return ServiceSessionType::LoginWindow,
            "aqua" => return ServiceSessionType::Aqua,
            "standalone" => return ServiceSessionType::Standalone,
            _ => {}
        }
    }
    #[cfg(target_os = "macos")]
    {
        if rc_platform_macos::current_effective_uid() == Some(0) {
            return ServiceSessionType::LoginWindow;
        }
        ServiceSessionType::Aqua
    }
    #[cfg(not(target_os = "macos"))]
    {
        ServiceSessionType::Standalone
    }
}

fn is_daemon_mode_env() -> bool {
    std::env::var_os(config_paths::ENV_DAEMON_MODE)
        .is_some_and(|v| !v.to_string_lossy().trim().is_empty())
}

fn exit_on_fatal_startup(
    context: &str,
    err: &str,
    is_daemon_mode: bool,
    stop_flag: &AtomicBool,
    manual_stop_path: &std::path::Path,
) -> ! {
    eprintln!("[rc-host-agent] {context}: {err}");
    if fatal_startup_cooldown_cancelled(
        is_daemon_mode,
        stop_flag,
        manual_stop_path,
        FATAL_STARTUP_COOLDOWN,
    ) {
        std::process::exit(0);
    }
    std::process::exit(1);
}

fn main() {
    let cli_version = rc_ui::updater_macos::resolve_current_app_version();
    if let Some(code) = rc_ui::service_manager::daemon_guard::handle_helper_cli_args_from_env(
        "rc-host-agent",
        &cli_version,
    ) {
        std::process::exit(code);
    }

    let agent_sock = config_paths::agent_socket_path();
    if let Err(err) =
        rc_ui::service_manager::daemon_guard::check_agent_launch_guard_for_current_process(
            &agent_sock,
        )
    {
        eprintln!("[rc-host-agent] {err}");
        std::process::exit(1);
    }

    let stop_flag = Arc::new(AtomicBool::new(false));
    let _ = metal_attach::register_sigterm_flag(Arc::clone(&stop_flag));

    // 快速用户切换防护：非系统服务绑定用户会话拉起 LaunchAgent 时（兼容旧版缺环境变量 plist 回退目录属主），
    // 绝不触碰原绑定用户共享目录，也不以非零退出码触发 launchd 重启风暴，仅静默驻留等待 SIGTERM。
    if let AgentUserAuth::UnauthorizedNonOwner { euid, owner_uid } =
        current_process_agent_user_auth(&agent_sock)
    {
        eprintln!(
            "[rc-host-agent] 当前会话用户 uid={euid} 非系统后台服务绑定用户 uid={owner_uid}，静默待机不接管共享目录"
        );
        while !stop_flag.load(Ordering::Acquire) {
            if sleep_cancelable(
                Duration::from_secs(1),
                &stop_flag,
                None,
                Duration::from_millis(150),
            ) {
                break;
            }
        }
        return;
    }

    if !should_run_at_startup(&stop_flag) {
        return;
    }

    rc_platform_macos::register_all();
    rc_ui::updater_macos::register_macos_update_hooks();
    rc_ui::macos_power_hooks::register_macos_power_hooks();

    let is_daemon_mode = is_daemon_mode_env();
    let manual_stop_path = config_paths::manual_stop_path();
    let lock_path = agent_lock_path();
    let agent_lock = match acquire_agent_instance_lock_or_standby(
        &lock_path,
        &agent_sock,
        &manual_stop_path,
        &stop_flag,
        is_daemon_mode,
        StandbyConfig::production(),
    ) {
        Ok(AgentLockOutcome::Acquired(guard)) => guard,
        Ok(AgentLockOutcome::StandbyExited) => return,
        Err(err) => exit_on_fatal_startup(
            "获取单实例锁失败",
            &err,
            is_daemon_mode,
            &stop_flag,
            &manual_stop_path,
        ),
    };

    // 拿到单实例锁后再预热本机硬件编解码能力缓存并执行 Aqua 启动崩溃恢复，绝不干扰在途活跃会话。
    let _ = rc_client_core::codec_selector::trigger_default_hardware_caps_probe();

    let binary_sha256 = current_exe_sha256();
    let app_version = Some(rc_ui::updater_macos::resolve_current_app_version());
    let session_type = detect_session_type();
    if session_type == ServiceSessionType::Aqua {
        // 在任何权限检测、WindowServer/CoreGraphics 初始化与 NSStatusItem 安装之前，
        // 率先以 Accessory 模式初始化 NSApplication 并挂载 Reopen 转发委托（配合 Info.plist LSUIElement 双重防占 Dock）。
        let _ = metal_attach::init_accessory_app_with_reopen_handler(Arc::new(launch_main_gui));
        #[cfg(target_os = "macos")]
        {
            rc_platform_macos::recover_host_audio_mute_on_startup();
            let rescued = rc_platform_macos::window_mode::recover_window_mode_on_startup();
            if rescued > 0 {
                eprintln!(
                    "[rc-host-agent] 启动崩溃恢复已救回 {rescued} 个滞留虚拟屏窗口至主物理屏"
                );
            }
        }
    }

    let mut inner = match retry_startup_op_cancelable(
        &stop_flag,
        &manual_stop_path,
        &STARTUP_TRANSIENT_RETRY_DELAYS,
        || AgentInner::new(session_type, String::new()),
    ) {
        Ok(Some(i)) => i,
        Ok(None) => return,
        Err(err) => {
            drop(agent_lock);
            exit_on_fatal_startup(
                "初始化 Agent 失败",
                &err,
                is_daemon_mode,
                &stop_flag,
                &manual_stop_path,
            );
        }
    };

    // 紧邻 IpcServer 绑定前读取 ipc.secret，将冷启动 rc-daemon 密钥轮换竞态窗口压缩至 < 1ms。
    let secret_path = config_paths::ipc_secret_path();
    let ipc_secret = match retry_startup_op_cancelable(
        &stop_flag,
        &manual_stop_path,
        &STARTUP_TRANSIENT_RETRY_DELAYS,
        || read_or_create_ipc_secret(&secret_path),
    ) {
        Ok(Some(s)) => s,
        Ok(None) => return,
        Err(err) => {
            drop(agent_lock);
            exit_on_fatal_startup(
                "初始化 IPC 密钥失败",
                &err,
                is_daemon_mode,
                &stop_flag,
                &manual_stop_path,
            );
        }
    };
    inner.set_ipc_secret(ipc_secret.clone());

    // 在首次 `start_signal` 前即注入主循环唤醒器，确保冷启动与所有异步事件源零丢失唤醒。
    let login_waker = Arc::new(LoginWindowWaker::new());
    let agent_waker: AgentWaker = if session_type == ServiceSessionType::Aqua {
        Arc::new(metal_attach::wake_agent_app_loop)
    } else {
        login_waker.as_waker()
    };
    inner.set_event_waker(Some(Arc::clone(&agent_waker)));

    // 先启动纯非阻塞（< 1ms）的 LAN 发现与信令客户端，保证 agent.sock 首刻即可见活跃信令；
    // 主机名与局域网候选在锁外预先采集，WOL 主网卡 MAC 探测卸载至后台线程，HostHandle 9901 绑定经单飞异步通道执行。
    let initial_keep_awake_mode = inner.prefs.keep_awake_mode.clone();
    if inner.is_authenticated() {
        let local_hostname = rc_ui::lan_discovery::local_hostname();
        let lan_addrs =
            rc_ui::host_bridge::collect_host_lan_addrs(rc_ui::host_bridge::DEFAULT_HOST_PORT);
        inner.start_lan(local_hostname.clone());
        let _ = inner.start_signal(None, local_hostname, lan_addrs);
        if let Some(sig) = inner.signal.clone() {
            AgentCoordinator::spawn_initial_wol_mac_probe(sig, inner.prefs.allow_wol);
        }
        inner.last_host_retry_at = Some(Instant::now());
    }

    let initial_tray = inner.status_bar_display();
    let initial_authenticated = inner.is_authenticated();
    let coordinator = Arc::new(AgentCoordinator::new(inner, Arc::clone(&stop_flag)));
    coordinator.apply_keep_awake_unlocked(session_type, &initial_keep_awake_mode);

    let bind_agent_ipc = {
        let coord = Arc::clone(&coordinator);
        let sock = agent_sock.clone();
        let secret = ipc_secret.clone();
        let bin_sha = binary_sha256.clone();
        let app_ver = app_version.clone();
        move || {
            let coord_ipc = Arc::clone(&coord);
            let secret_ipc = secret.clone();
            let bin_sha_ipc = bin_sha.clone();
            let app_ver_ipc = app_ver.clone();
            IpcServer::bind_exclusive(sock.clone(), secret.clone(), move |req| {
                handle_ipc_request(
                    req,
                    &coord_ipc,
                    &secret_ipc,
                    session_type,
                    bin_sha_ipc.as_deref(),
                    app_ver_ipc.as_deref(),
                )
            })
        }
    };

    // 启动 agent.sock IPC 服务（非抢占模式，拒绝覆盖任何存活监听者）。
    let ipc_server = match bind_agent_ipc() {
        Ok(srv) => Arc::new(Mutex::new(Some(srv))),
        Err(err) => {
            let retired = coordinator.drain_and_take_all_handles();
            retired.stop_all(ByeReason::Normal);
            drop(agent_lock);
            exit_on_fatal_startup(
                "绑定 agent.sock 失败",
                &err,
                is_daemon_mode,
                &stop_flag,
                &manual_stop_path,
            );
        }
    };

    // 独立后台线程 5s agent.sock Inode 看门狗（不阻塞 AppKit 主线程，停机时由 Condvar 立即回收）。
    let mut sock_watchdog = SocketWatchdogHandle::spawn(
        Arc::clone(&ipc_server),
        agent_sock,
        Arc::clone(&stop_flag),
        SOCKET_WATCHDOG_INTERVAL,
        Some(Arc::clone(&agent_waker)),
        bind_agent_ipc,
    );

    if initial_authenticated {
        coordinator.trigger_host_spawn_async();
    }

    // 启动本机网络路由切换监测器：始终清空刷新旧网段 LAN 表；仅在恢复联网或满足 3s 防抖冷却时触发信令快重连。
    let agent_net = Arc::clone(&coordinator.agent);
    let coord_net = Arc::clone(&coordinator);
    let mut last_reconnect_trigger: Option<std::time::Instant> = None;
    let mut net_monitor = NetworkMonitorHandle::spawn(move |ev| {
        let should_reconnect = rc_ui::network_monitor::should_trigger_network_reconnect(
            &ev,
            &mut last_reconnect_trigger,
            std::time::Instant::now(),
        );
        eprintln!(
            "[rc-host-agent] 检测到本机网络变化 (connectivity: {} -> {}, addrs: {:?}, reconnect: {})",
            ev.had_connectivity, ev.has_connectivity, ev.fingerprint, should_reconnect
        );
        let sig_opt = {
            let guard = agent_net.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ref lan) = guard.lan {
                lan.clear_and_refresh();
            }
            if should_reconnect {
                guard.signal.clone()
            } else {
                None
            }
        };
        if let Some(sig) = sig_opt {
            sig.trigger_reconnect("network_route_changed");
        }
        coord_net.wake_loop();
    });

    if session_type == ServiceSessionType::Aqua {
        let coord_tray_quit = Arc::clone(&coordinator);
        let agent_tray_disconnect = Arc::clone(&coordinator.agent);
        let secret_tray = ipc_secret.clone();

        // NSApplication 已在 `main()` 开头（所有权限检查与宿主初始化之前）以 Accessory 模式初始化并挂载 Reopen 委托，
        // 配合主包 `Info.plist` 的 `LSUIElement=true` 确保 `rc-host-agent` 永不占用第二个 Dock 图标。
        let _ = metal_attach::install_status_bar(
            initial_tray,
            Arc::new(move |action| match action {
                StatusBarAction::OpenMainGui => {
                    launch_main_gui();
                }
                StatusBarAction::DisconnectAllControllers => {
                    let agent_bg = Arc::clone(&agent_tray_disconnect);
                    let _ = std::thread::Builder::new()
                        .name("rc-agent-tray-disconnect".to_string())
                        .spawn(move || {
                            let guard = agent_bg.lock().unwrap_or_else(|e| e.into_inner());
                            if let Some(ref host) = guard.host {
                                let _ = host.disconnect_controller(None);
                            }
                        });
                }
                StatusBarAction::QuitAll => {
                    let coord_bg = Arc::clone(&coord_tray_quit);
                    let secret_bg = secret_tray.clone();
                    let _ = std::thread::Builder::new()
                        .name("rc-agent-tray-quit".to_string())
                        .spawn(move || {
                            coord_bg.initiate_quit_all(secret_bg);
                        });
                }
            }),
        );

        let coord_tick = Arc::clone(&coordinator);
        let stop_tick = Arc::clone(&stop_flag);
        let mut last_manual_stop_check: Option<Instant> = None;
        let _ = metal_attach::run_agent_app_loop(&stop_flag, move || {
            let now = Instant::now();
            if last_manual_stop_check.is_none_or(|prev| {
                now.saturating_duration_since(prev) >= MANUAL_STOP_CHECK_INTERVAL
            }) {
                last_manual_stop_check = Some(now);
                if config_paths::manual_stop_path().exists() {
                    stop_tick.store(true, Ordering::Release);
                    return;
                }
            }
            let (tray_snap, outcome) = {
                let mut guard = coord_tick.agent.lock().unwrap_or_else(|e| e.into_inner());
                let outcome = guard.pump_events(now, stop_tick.load(Ordering::Acquire));
                let snap = outcome.tray_changed.then(|| guard.status_bar_display());
                (snap, outcome)
            };
            if !outcome.retired.is_empty() {
                let retired = outcome.retired;
                let _ = std::thread::Builder::new()
                    .name("rc-agent-retire".to_string())
                    .spawn(move || retired.stop_all(ByeReason::Normal));
            }
            if let Some((old_auth, kicked_epoch, secret)) = outcome.revoked_wipe {
                coord_tick.spawn_revoked_wipe_async(old_auth, kicked_epoch, secret);
            }
            if outcome.schedule_host_retry {
                coord_tick.trigger_host_spawn_async();
            }
            if let Some(auth_epoch) = outcome.schedule_offline_auth_check {
                coord_tick.trigger_offline_auth_check_async(auth_epoch);
            }
            if let Some(auth_epoch) = outcome.schedule_cert_sync_check {
                coord_tick.trigger_cert_sync_check_async(auth_epoch);
            }
            if let Some(power_commit) = outcome.pending_power_commit {
                power_ctrl::spawn_power_commit_async(power_commit);
            }
            if let Some(snap) = tray_snap {
                metal_attach::update_status_bar(snap);
            }
        });
        metal_attach::remove_status_bar();
    } else {
        let mut last_manual_stop_check: Option<Instant> = None;
        while !stop_flag.load(Ordering::Acquire) {
            let now = Instant::now();
            if last_manual_stop_check.is_none_or(|prev| {
                now.saturating_duration_since(prev) >= MANUAL_STOP_CHECK_INTERVAL
            }) {
                last_manual_stop_check = Some(now);
                if config_paths::manual_stop_path().exists() {
                    stop_flag.store(true, Ordering::Release);
                    break;
                }
            }
            let outcome = {
                let mut guard = coordinator.agent.lock().unwrap_or_else(|e| e.into_inner());
                guard.pump_events(now, stop_flag.load(Ordering::Acquire))
            };
            if !outcome.retired.is_empty() {
                let retired = outcome.retired;
                let _ = std::thread::Builder::new()
                    .name("rc-agent-retire".to_string())
                    .spawn(move || retired.stop_all(ByeReason::Normal));
            }
            if let Some((old_auth, kicked_epoch, secret)) = outcome.revoked_wipe {
                coordinator.spawn_revoked_wipe_async(old_auth, kicked_epoch, secret);
            }
            if outcome.schedule_host_retry {
                coordinator.trigger_host_spawn_async();
            }
            if let Some(auth_epoch) = outcome.schedule_offline_auth_check {
                coordinator.trigger_offline_auth_check_async(auth_epoch);
            }
            if let Some(auth_epoch) = outcome.schedule_cert_sync_check {
                coordinator.trigger_cert_sync_check_async(auth_epoch);
            }
            if let Some(power_commit) = outcome.pending_power_commit {
                power_ctrl::spawn_power_commit_async(power_commit);
            }
            login_waker.wait_timeout(LOGIN_WINDOW_IDLE_TICK, &stop_flag);
        }
    }

    // 有序停机收口（1→9）：
    // 1) 停网络监测；2) 清隐私幕布并通知主线程派发器停机；3) 置 stop_flag 并立即打断在途 9901 绑定重试；
    // 4) 停止后台 Socket 看门狗；5) 排空 host_spawn_lock 并取走全部句柄；6) 发送 Bye 并释放 9901/信令；
    // 7) 停止 IpcServer 并按 inode 清理 agent.sock；8) 等待 QuitAll 对端通知完成；9) 最后释放 agent.lock。
    let exit_reason = if !config_paths::manual_stop_path().exists() {
        ByeReason::SessionSwitching
    } else {
        ByeReason::Normal
    };
    net_monitor.stop();
    rc_platform_macos::power_prompt::dismiss_power_confirm_prompt(None);
    #[cfg(target_os = "macos")]
    rc_capture_macos::clear_privacy_curtain();
    #[cfg(target_os = "macos")]
    rc_platform_macos::window_mode::main_thread::signal_global_main_thread_shutdown();
    stop_flag.store(true, Ordering::Release);
    coordinator.cancel_active_spawn();
    sock_watchdog.stop_and_join();
    let retired = coordinator.drain_and_take_all_handles();
    retired.stop_all(exit_reason);
    let final_ipc = ipc_server.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(mut srv) = final_ipc {
        srv.stop();
    }
    coordinator.join_quit_notify();
    drop(agent_lock);
}

#[cfg(test)]
mod host_lifecycle_tests;
#[cfg(test)]
mod instance_lock_tests;
#[cfg(test)]
mod tests;
