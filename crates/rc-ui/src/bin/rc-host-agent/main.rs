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
mod ipc_and_signal;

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

use agent_state::AgentInner;
use ipc_and_signal::{
    handle_ipc_request, launch_main_gui, perform_quit_all, probe_local_wol_mac_if_enabled,
};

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

fn should_run_at_startup() -> bool {
    let stop_path = config_paths::manual_stop_path();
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
                if !stop_path.exists() {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }

    !stop_path.exists()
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

fn is_unauthorized_non_owner_agent_user() -> Option<(u32, u32)> {
    #[cfg(target_os = "macos")]
    {
        let euid = rc_platform_macos::current_effective_uid()?;
        if euid == 0 {
            return None;
        }
        let owner_uid =
            std::env::var_os(rc_ui::service_manager::permissions::ENV_SERVICE_OWNER_UID)
                .and_then(|v| v.to_string_lossy().trim().parse::<u32>().ok())
                .filter(|&uid| uid > 0)?;
        if euid != owner_uid {
            return Some((euid, owner_uid));
        }
    }
    None
}

fn main() {
    let cli_version = rc_ui::updater_macos::resolve_current_app_version();
    if let Some(code) = rc_ui::service_manager::daemon_guard::handle_helper_cli_args_from_env(
        "rc-host-agent",
        &cli_version,
    ) {
        std::process::exit(code);
    }

    rc_platform_macos::register_all();
    rc_ui::updater_macos::register_macos_update_hooks();

    // 快速用户切换防护：非系统服务绑定用户会话拉起 LaunchAgent 时，绝不触碰原绑定用户共享目录，
    // 也不以非零退出码触发 launchd 每 10 秒重启风暴，仅静默驻留等待 SIGTERM。
    if let Some((euid, owner_uid)) = is_unauthorized_non_owner_agent_user() {
        eprintln!(
            "[rc-host-agent] 当前会话用户 uid={euid} 非系统后台服务绑定用户 uid={owner_uid}，静默待机不接管共享目录"
        );
        let stop_flag = Arc::new(AtomicBool::new(false));
        let _ = metal_attach::register_sigterm_flag(Arc::clone(&stop_flag));
        while !stop_flag.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_secs(1));
        }
        return;
    }

    if !should_run_at_startup() {
        return;
    }

    // 平台提供者注册完成后非阻塞预热本机硬件编解码能力缓存（绝不阻塞 Agent 启动或建连热路径）。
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
    let secret_path = config_paths::ipc_secret_path();
    let ipc_secret = match read_or_create_ipc_secret(&secret_path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("[rc-host-agent] 初始化 IPC 密钥失败: {e}");
            std::process::exit(1);
        }
    };

    let mut inner = match AgentInner::new(session_type, ipc_secret.clone()) {
        Ok(i) => i,
        Err(e) => {
            eprintln!("[rc-host-agent] 初始化 Agent 失败: {e}");
            std::process::exit(1);
        }
    };
    if inner.is_authenticated() {
        inner.start_lan();
    }
    let initial_wol_mac = probe_local_wol_mac_if_enabled(inner.prefs.allow_wol);
    let _ = inner.ensure_host_state();
    let _ = inner.start_signal(initial_wol_mac);

    let initial_tray = inner.status_bar_display();
    let agent = Arc::new(Mutex::new(inner));
    let stop_flag = Arc::new(AtomicBool::new(false));
    let _ = metal_attach::register_sigterm_flag(Arc::clone(&stop_flag));

    // 启动 agent.sock IPC 服务。
    let agent_ipc = Arc::clone(&agent);
    let stop_ipc = Arc::clone(&stop_flag);
    let secret_ipc = ipc_secret.clone();
    let binary_sha_ipc = binary_sha256.clone();
    let app_ver_ipc = app_version.clone();
    let mut ipc_server = match IpcServer::bind(
        config_paths::agent_socket_path(),
        ipc_secret.clone(),
        move |req| {
            handle_ipc_request(
                req,
                &agent_ipc,
                &stop_ipc,
                &secret_ipc,
                session_type,
                binary_sha_ipc.as_deref(),
                app_ver_ipc.as_deref(),
            )
        },
    ) {
        Ok(srv) => srv,
        Err(e) => {
            eprintln!("[rc-host-agent] 绑定 agent.sock 失败: {e}");
            let retired = agent
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take_all_handles();
            retired.stop_all(ByeReason::Normal);
            std::process::exit(1);
        }
    };

    // 启动本机网络路由切换监测器：始终清空刷新旧网段 LAN 表；仅在恢复联网或满足 3s 防抖冷却时触发信令快重连。
    let agent_net = Arc::clone(&agent);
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
    });

    if session_type == ServiceSessionType::Aqua {
        let agent_tray = Arc::clone(&agent);
        let agent_tray_disconnect = Arc::clone(&agent);
        let stop_tray = Arc::clone(&stop_flag);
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
                    let agent_bg = Arc::clone(&agent_tray);
                    let stop_bg = Arc::clone(&stop_tray);
                    let secret_bg = secret_tray.clone();
                    let _ = std::thread::Builder::new()
                        .name("rc-agent-tray-quit".to_string())
                        .spawn(move || {
                            perform_quit_all(&agent_bg, &stop_bg, &secret_bg);
                        });
                }
            }),
        );

        let agent_tick = Arc::clone(&agent);
        let stop_tick = Arc::clone(&stop_flag);
        let _ = metal_attach::run_agent_app_loop(&stop_flag, move || {
            if config_paths::manual_stop_path().exists() {
                stop_tick.store(true, Ordering::Release);
                return;
            }
            let (tray_snap, retired) = {
                let mut guard = agent_tick.lock().unwrap_or_else(|e| e.into_inner());
                let (changed, retired) = guard.pump_events();
                (changed.then(|| guard.status_bar_display()), retired)
            };
            if !retired.is_empty() {
                let _ = std::thread::Builder::new()
                    .name("rc-agent-retire".to_string())
                    .spawn(move || retired.stop_all(ByeReason::Normal));
            }
            if let Some(snap) = tray_snap {
                metal_attach::update_status_bar(snap);
            }
        });
        metal_attach::remove_status_bar();
    } else {
        while !stop_flag.load(Ordering::Acquire) {
            if config_paths::manual_stop_path().exists() {
                stop_flag.store(true, Ordering::Release);
                break;
            }
            let retired = {
                let mut guard = agent.lock().unwrap_or_else(|e| e.into_inner());
                let (_, retired) = guard.pump_events();
                retired
            };
            if !retired.is_empty() {
                let _ = std::thread::Builder::new()
                    .name("rc-agent-retire".to_string())
                    .spawn(move || retired.stop_all(ByeReason::Normal));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    // 会话切换停机时优先释放被控监听（发出 ByeReason::SessionSwitching 并归还 9901 端口），
    // 再关闭本实例 IPC Server（inode 校验保护新 Aqua Agent 的 agent.sock 不被误删）。
    let exit_reason = if !config_paths::manual_stop_path().exists() {
        ByeReason::SessionSwitching
    } else {
        ByeReason::Normal
    };
    // 停机前先停止网络监测器，避免退出清理期间触发重连；在主线程显式清理物理隐私幕布窗口并立刻
    // 通知全局主线程派发器进入停机态（`run_agent_app_loop` 已返回，后续 `rescue_*` 仅用纯 CG/AX
    // 不依赖主线程派发器，避免 `stop_all` 期间后台线程再向已退出主循环死等超时）。
    net_monitor.stop();
    #[cfg(target_os = "macos")]
    rc_capture_macos::clear_privacy_curtain();
    #[cfg(target_os = "macos")]
    rc_platform_macos::window_mode::main_thread::signal_global_main_thread_shutdown();
    let retired = agent
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take_all_handles();
    retired.stop_all(exit_reason);
    ipc_server.stop();
}

#[cfg(test)]
mod tests;
