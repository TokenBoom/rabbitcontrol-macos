//! RabbitControl UI —— Tauri v2 应用入口（T21 M2-6 控制端界面）。
//!
//! 唯一依据：`docs/reference/design/08-ui-design.md` 与 `docs/reference/tickets/T21-controller-ui.md`。
//! - `window`：多窗口按需创建（W1–W4 / S1）
//! - `state`：当前唯一活动会话与 §6.0 mock 设备表
//! - `commands`：全部 Tauri IPC 命令（连接校验、会话启停、输入桥接、stage 尺寸同步、剪贴板）
//! - 后台轮询线程：非阻塞排空 `SessionHandle::try_recv_update()`，向前端推送
//!   `session://update` 事件，并在主线程完成 `CAMetalLayer` 挂载与摘除（T21 坑 2）。

// Windows 上以 GUI 子系统启动，避免附带控制台窗口。
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
#![deny(unsafe_code)]
#![deny(missing_docs)]

mod commands;
mod main_app;
mod state;
mod window;
mod window_mode;

pub(crate) use main_app::*;
#[cfg(test)]
use rc_ui::{app_prefs, server_config};

use std::sync::Arc;
use std::thread;
use std::time::Duration;

use rand::rngs::OsRng;
use rand::RngCore;
use rc_ui::config_paths;
use rc_ui::lan_discovery::{self, LanDiscoveryHandle};
use rc_ui::metal_attach::{self, DockMenuAction};
use rc_ui::service_ipc::{IpcClient, ServiceRequest, ServiceResponse};
use rc_ui::service_manager;
use tauri::{Emitter, Manager, RunEvent, WindowEvent};

use crate::state::{AppGateState, AppState};

/// 应用入口：构建 Tauri 应用、启动局域网发现与信令客户端、注册全部 IPC 命令，然后进入事件循环。
///
/// 本机被控端服务默认关闭，仅在用户手动开启「允许他人远程协助」并通过系统权限预检后启动。
fn main() {
    if let Some(code) = rc_dock_proxy_macos::try_run_dock_proxy_from_args() {
        std::process::exit(code);
    }

    // 进程启动第一时间采样并固定自身 SHA-256 指纹与版本信息，防止运行中被热替换后错读磁盘新版。
    let my_sha = rc_ui::service_ipc::current_exe_sha256();
    let _ = rc_ui::updater_macos::resolve_current_app_version();
    let _ = commands::resolve_app_version_info();

    rc_platform_macos::register_all();
    rc_ui::updater_macos::register_macos_update_hooks();

    // 单实例守护：若已有控制端 GUI 实例正在监听 `gui.sock`，先校验可执行文件指纹；
    // 一致或处于远控忙碌态时唤起旧窗口并退出，指纹过期且空闲时令旧实例退场并由本新版接管。
    let gui_sock = config_paths::gui_socket_path();
    let secret_path = config_paths::ipc_secret_path();
    if handle_existing_gui_instance(&gui_sock, &secret_path, my_sha.as_deref()) {
        return;
    }

    // 平台提供者注册完成后非阻塞预热本机硬件编解码能力缓存（绝不阻塞启动或首帧建连热路径）。
    let _ = rc_client_core::codec_selector::trigger_default_hardware_caps_probe();

    let app = tauri::Builder::default()
        .plugin(tauri_plugin_clipboard_manager::init())
        .menu(build_app_menu)
        .manage(AppState::new())
        .setup(move |app| {
            let app_for_standalone_upd = app.handle().clone();
            rc_ui::updater_macos::register_standalone_pre_restart_hook(Arc::new(move || {
                let st = app_for_standalone_upd.state::<AppState>();
                st.dock_proxies.shutdown_all();
                let handle_opt = {
                    let mut host = st.host.lock().unwrap_or_else(|e| e.into_inner());
                    host.handle.take()
                };
                if let Some(mut handle) = handle_opt {
                    handle.stop_with_reason(rc_session::proto::ByeReason::SessionSwitching);
                }
            }));
            {
                let st_wm = app.state::<AppState>();
                st_wm
                    .window_mode
                    .bind_app_handle(app.handle().clone(), Arc::clone(&st_wm.dock_proxies));
                // SEC-P0-3：订阅 macOS 锁屏 / 休眠 / 会话切离系统通知，联动冻结代理写门禁并抑制远端通知。
                let app_os_lock = app.handle().clone();
                let os_lock_obs = rc_dock_proxy_macos::OsLockObserver::start(Arc::new(
                    move |locked| {
                        let st = app_os_lock.state::<AppState>();
                        st.set_os_screen_locked(locked);
                    },
                ));
                *st_wm
                    .os_lock_observer
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = Some(os_lock_obs);
            }

            // 0) 检测是否已安装并运行 macOS 系统后台服务：若已退出过则先唤醒，并探测 agent.sock 进入代理模式。
            let mut detected_proxy = false;
            if config_paths::is_service_managed() {
                service_manager::wake_services_on_launch();
                let mut proxy_ok = false;
                for _ in 0..15 {
                    if matches!(
                        IpcClient::call(
                            &config_paths::agent_socket_path(),
                            &config_paths::ipc_secret_path(),
                            ServiceRequest::Ping,
                            Duration::from_millis(250),
                        ),
                        Ok(ServiceResponse::Pong { .. })
                    ) {
                        proxy_ok = true;
                        break;
                    }
                    thread::sleep(Duration::from_millis(150));
                }
                if !proxy_ok {
                    eprintln!(
                        "[rc-ui] 检测到已安装系统后台服务，但唤醒后 agent.sock 仍未就绪，暂回退独立托管模式（可在设置页一键启动后台服务）"
                    );
                }
                detected_proxy = proxy_ok;
            } else if matches!(
                IpcClient::call(
                    &config_paths::agent_socket_path(),
                    &config_paths::ipc_secret_path(),
                    ServiceRequest::Ping,
                    Duration::from_millis(200),
                ),
                Ok(ServiceResponse::Pong { .. })
            ) {
                detected_proxy = true;
            }
            app.state::<AppState>().set_service_proxy(detected_proxy);
            {
                let debug_log_on = app
                    .state::<AppState>()
                    .prefs
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .debug_log_enabled;
                rc_ui::debug_log::set_debug_log_enabled(debug_log_on);
            }
            if !detected_proxy {
                #[cfg(target_os = "macos")]
                {
                    rc_platform_macos::recover_host_audio_mute_on_startup();
                    let rescued = rc_platform_macos::window_mode::recover_window_mode_on_startup();
                    if rescued > 0 {
                        eprintln!(
                            "[rc-ui] 独立模式启动崩溃恢复已救回 {rescued} 个滞留虚拟屏窗口至主物理屏"
                        );
                    }
                }
                let awake_mode = app
                    .state::<AppState>()
                    .prefs
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .keep_awake_mode
                    .clone();
                if let Err(err) = app.state::<AppState>().keep_awake.apply_mode(&awake_mode) {
                    eprintln!("[rc-ui] 启动恢复防休眠状态失败（mode={awake_mode}）：{err}");
                }
            }

            #[cfg(target_os = "macos")]
            {
                app.set_activation_policy(tauri::ActivationPolicy::Regular);
            }
            window::adapt_main_window_on_startup(app.handle());
            commands::show_and_focus_main_window(app.handle());
            commands::rebind_gui_ipc(app.handle());
            let state = app.state::<AppState>();

            // 0.6) 仅在 GUI 主进程注册跨进程 P2P UDP 端口租约钩子：当本地未持有 UdpProbeSlot 时经 agent.sock 协调释放与续期。
            commands::register_cross_process_udp_port_hold_hook();

            // 1) 启动局域网多播发现后台线程（随机非零实例 ID + 本机设备名 + 已缓存 9 位设备码）。
            let mut instance_id = OsRng.next_u64();
            if instance_id == 0 {
                instance_id = 1;
            }
            let lan_handle =
                LanDiscoveryHandle::spawn(instance_id, lan_discovery::local_hostname());
            let initial_device_id = state
                .server
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .config
                .cached_device_id
                .clone();
            lan_handle.set_local_device_id(initial_device_id);
            *state.lan.lock().unwrap_or_else(|e| e.into_inner()) = Some(lan_handle);

            // 2) 安装 macOS Dock 右键菜单处理器与独立模式顶部菜单栏状态图标（需在主线程调用）。
            let app_dock = app.handle().clone();
            let is_proxy_mode = state.is_service_proxy();
            let _ = app.handle().run_on_main_thread(move || {
                if !is_proxy_mode {
                    commands::install_standalone_status_bar(&app_dock);
                }
                let app_cb = app_dock.clone();
                let _ =
                    metal_attach::install_dock_menu_handler(Arc::new(move |action| match action {
                        DockMenuAction::OpenMain => {
                            commands::show_and_focus_main_window(&app_cb);
                        }
                        DockMenuAction::ConnectDevice {
                            target,
                            name,
                            requires_password,
                        } => {
                            let st = app_cb.state::<AppState>();
                            if st.gate_state() != AppGateState::Authenticated {
                                commands::show_and_focus_main_window(&app_cb);
                                return;
                            }
                            let info = st.active_session_info();
                            if info.active && info.target.as_deref() == Some(target.as_str()) {
                                let _ = window::focus_session_window(app_cb.clone());
                                return;
                            }
                            commands::show_and_focus_main_window(&app_cb);
                            let _ = app_cb.emit(
                                "dock://connect-device",
                                serde_json::json!({
                                    "target": target,
                                    "name": name,
                                    "requiresPassword": requires_password,
                                }),
                            );
                        }
                    }));
            });

            // 3) 后台恢复登录态（`auth.json` + Token 静默刷新 + 设备证书续签），仅在门禁放行后启动信令、被控端与轮换维护线程。
            let app_for_restore = app.handle().clone();
            let _ = thread::Builder::new()
                .name("rc-auth-restore".to_string())
                .spawn(move || {
                    let st = app_for_restore.state::<AppState>();
                    let restored = if st.is_service_proxy() {
                        commands::restore_proxy_session_from_daemon(&st.auth)
                    } else {
                        st.auth.restore_on_startup()
                    };
                    match restored {
                        Ok(Some(sess)) if !sess.must_change_password => {
                            commands::post_auth_ready(&app_for_restore, &st);
                        }
                        Ok(_) => {
                            let _ =
                                app_for_restore.emit("gate://status", &st.gate_status_snapshot());
                        }
                        Err(_) => {
                            if st.gate_state() == AppGateState::Authenticated {
                                commands::post_auth_ready(&app_for_restore, &st);
                            } else {
                                if !st.is_service_proxy()
                                    && rc_ui::auth_client::load_auth_session(&st.auth.auth_path())
                                        .is_some()
                                    && st.auth.server_config().is_configured()
                                {
                                    commands::start_auth_maintainer(&app_for_restore, &st);
                                }
                                let _ = app_for_restore
                                    .emit("gate://status", &st.gate_status_snapshot());
                            }
                        }
                    }
                });

            // 4) 启动网络路由切换监测器：切网时按连通性与冷却窗口触发信令快重连、局域网刷新、活动会话快检/路径复探复位及自动重连唤醒。
            let app_net = app.handle().clone();
            let net_monitor = rc_ui::network_monitor::NetworkMonitorHandle::spawn(move |ev| {
                let st = app_net.state::<AppState>();
                commands::network_reconnect::handle_network_route_changed(&st, &ev);
            });
            *state
                .network_monitor
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(net_monitor);

            // 5) 启动后台轮询线程（会话更新 + 被控端更新 + 信令状态/中继分发）。
            start_background_poller(app.handle().clone());
            Ok(())
        })
        .on_window_event(|win, event| match event {
            WindowEvent::CloseRequested { api, .. } if win.label() == "main" => {
                let app_handle = win.app_handle();
                let st = app_handle.state::<AppState>();
                let close_to_tray = st
                    .prefs
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .close_to_tray;
                let has_active_session_or_tools = commands::has_any_auxiliary_window(app_handle)
                    || st.has_outbound_session_activity();
                match decide_main_window_close_action(MainWindowCloseContext {
                    is_macos: cfg!(target_os = "macos"),
                    is_quitting: st.is_quitting(),
                    is_service_proxy: st.is_service_proxy(),
                    close_to_tray,
                    has_active_session_or_tools,
                }) {
                    MainWindowCloseAction::NormalClose => {}
                    MainWindowCloseAction::HideAndAccessory => {
                        st.set_main_hidden_to_tray(true);
                        api.prevent_close();
                        let _ = win.hide();
                        // LIFE-P0-2：主窗口隐藏到托盘时强制关闭单应用选择器并断开空闲无头会话。
                        st.window_mode.set_picker_open(false);
                        let _ =
                            app_handle.emit("window-mode://picker-force-close", serde_json::json!({}));
                        crate::window_mode::events::maybe_disconnect_idle_window_mode_session(
                            app_handle,
                        );
                        #[cfg(target_os = "macos")]
                        {
                            let _ = app_handle
                                .set_activation_policy(tauri::ActivationPolicy::Accessory);
                        }
                    }
                    MainWindowCloseAction::HideOnlyKeepDock => {
                        st.set_main_hidden_to_tray(true);
                        api.prevent_close();
                        let _ = win.hide();
                        // LIFE-P0-2：主窗口隐藏时强制关闭单应用选择器，若已无活跃代理/工具窗则顺势收口。
                        st.window_mode.set_picker_open(false);
                        let _ =
                            app_handle.emit("window-mode://picker-force-close", serde_json::json!({}));
                        crate::window_mode::events::maybe_disconnect_idle_window_mode_session(
                            app_handle,
                        );
                        finalize_after_child_window_destroyed(app_handle, "");
                    }
                    MainWindowCloseAction::QuitForeground => {
                        st.mark_quitting();
                        commands::stop_gui_ipc(&st);
                        api.prevent_close();
                        app_handle.exit(0);
                    }
                }
            }
            WindowEvent::Focused(focused) if win.label() == "session" => {
                let st = win.app_handle().state::<AppState>();
                commands::notify_session_window_focus(&st, *focused);
            }
            WindowEvent::Destroyed => match win.label() {
                "session" => {
                    let ah = win.app_handle();
                    let st = ah.state::<AppState>();
                    commands::stop_shortcut_tap_runtime(&st);
                    st.clear_terminal_error();
                    let has_active_proxies = st.dock_proxies.has_active_proxies();
                    let has_open_tools = ah.get_webview_window("terminal").is_some()
                        || ah.get_webview_window("transfer").is_some()
                        || ah.get_webview_window("portmap").is_some()
                        || has_active_proxies;
                    if has_open_tools {
                        // 仍有终端/文件传输/端口映射/单应用窗口在使用同一会话：降级回无头模式（摘除 Metal 图层并暂停全屏视频推流），不断开底层连接。
                        let (detach_lease, emitted_info) = {
                            let mut slot = st.session.lock().unwrap_or_else(|e| e.into_inner());
                            if let Some(active) = slot.as_mut() {
                                if !has_active_proxies {
                                    active.handle.send(
                                        rc_client_core::session_bridge::SessionCommand::SetAudioMuted {
                                            muted: true,
                                        },
                                    );
                                }
                                active.handle.send(
                                    rc_client_core::session_bridge::SessionCommand::SetMediaPaused {
                                        paused: true,
                                    },
                                );
                                active.meta.media_active = false;
                                active.meta.tools_only = true;
                                *st.last_session_params
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner()) =
                                    Some((active.watch_only, active.meta.clone()));
                                let info = active.info();
                                (active.reset_layer_for_headless(), Some(info))
                            } else {
                                drop(slot);
                                let mut saved = st
                                    .last_session_params
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner());
                                let info = if let Some((watch_only, ref mut meta)) = *saved {
                                    meta.media_active = false;
                                    meta.tools_only = true;
                                    if st.is_auto_reconnect_active() {
                                        Some(state::ActiveSessionInfo::reconnecting_from_meta(
                                            watch_only, meta,
                                        ))
                                    } else if st.is_connecting_current_epoch() {
                                        Some(state::ActiveSessionInfo::connecting_from_meta(
                                            watch_only, meta,
                                        ))
                                    } else {
                                        None
                                    }
                                } else {
                                    None
                                };
                                (None, info)
                            }
                        };
                        if let Some(info) = emitted_info {
                            let _ = ah.emit("session://active-state", &info);
                        }
                        if let Some(lease) = detach_lease {
                            let _ = ah.run_on_main_thread(move || {
                                metal_attach::detach_leased_layer(&lease);
                                std::thread::spawn(move || drop(lease));
                            });
                        }
                    } else {
                        let cur_epoch = st
                            .session_open_epoch
                            .load(std::sync::atomic::Ordering::Acquire);
                        let prog_epoch = st
                            .programmatic_close_epoch
                            .load(std::sync::atomic::Ordering::Acquire);
                        let has_session = st
                            .session
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .is_some();
                        let reconnecting = st.is_auto_reconnect_active();
                        let connecting = st.is_connecting_current_epoch();
                        if has_session || reconnecting || connecting || cur_epoch != prog_epoch {
                            commands::disconnect_active_session(ah);
                        }
                    }
                    finalize_after_child_window_destroyed(ah, "session");
                }
                "terminal" | "transfer" | "portmap" => {
                    let ah = win.app_handle();
                    let label = win.label();
                    if label == "terminal" {
                        commands::detach_active_terminals(ah);
                    }
                    if !commands::has_other_session_or_tool_windows(ah, label) {
                        commands::disconnect_active_session(ah);
                    }
                    finalize_after_child_window_destroyed(ah, label);
                }
                "settings" => {
                    let ah = win.app_handle();
                    // 关闭 W1 设置窗口绝不触发 `disconnect_active_session`（避免误断活跃的远控/无头会话），
                    // 仅在主窗口已隐藏且已无其他辅助子窗口或活跃远控会话时收口 Dock / 前台进程。
                    finalize_after_child_window_destroyed(ah, "settings");
                }
                "main" => {
                    let st = win.app_handle().state::<AppState>();
                    let keep_bg = !st.is_quitting()
                        && (st.is_service_proxy() || st.dock_proxies.has_active_proxies());
                    if !keep_bg {
                        st.mark_quitting();
                        st.dock_proxies.shutdown_all();
                        commands::stop_gui_ipc(&st);
                        commands::shutdown_host_and_lan(win.app_handle());
                        metal_attach::remove_status_bar();
                    }
                }
                _ => {}
            },
            WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. }
                if win.label() == "session" =>
            {
                let is_fs = win.is_fullscreen().unwrap_or(false);
                let _ = win.app_handle().emit_to(
                    "session",
                    "session://fullscreen-changed",
                    serde_json::json!({ "fullscreen": is_fs }),
                );
            }
            _ => {}
        })
        .invoke_handler(tauri::generate_handler![
            window::open_tool_window,
            window::open_session_window,
            window::fit_session_window,
            window::is_session_fullscreen,
            window::set_session_fullscreen,
            window::toggle_session_fullscreen,
            window::focus_session_window,
            window::close_session_window,
            commands::session::list_devices,
            commands::session::parse_connect_target,
            commands::session::open_session,
            commands::session_modes::set_session_relay_mode,
            commands::session_modes::set_session_connection_mode,
            commands::session_modes::set_session_codec_pref,
            commands::session_modes::save_codec_selection_pref,
            commands::session_modes::save_connection_mode,
            commands::session_modes::set_session_watch_only,
            commands::session_modes::set_session_mtls_mode,
            commands::network_reconnect::get_upnp_status,
            commands::network_reconnect::save_upnp_enabled,
            commands::network_reconnect::get_proxy_prefs,
            commands::network_reconnect::save_proxy_prefs,
            commands::network_reconnect::request_device_wol,
            commands::network_reconnect::trigger_reconnect_now,
            commands::session_modes::session_command,
            commands::session_modes::session_snapshot,
            commands::server_prefs::get_app_prefs,
            commands::updater::get_app_info,
            commands::updater::check_for_updates,
            commands::updater::get_cached_release,
            commands::updater::start_self_update,
            commands::updater::cancel_self_update,
            commands::updater::get_update_mirror_url,
            commands::updater::save_update_mirror_url,
            commands::updater::get_session_host_version,
            commands::updater::trigger_remote_update,
            commands::updater::cancel_remote_update,
            commands::server_prefs::save_stream_prefs,
            commands::server_prefs::get_device_snapshots,
            commands::server_prefs::get_active_session_info,
            commands::server_prefs::refresh_device_id,
            commands::auth::get_gate_status,
            commands::auth::probe_and_save_server,
            commands::auth::fetch_auth_config,
            commands::auth::auth_register,
            commands::auth::auth_login,
            commands::auth::auth_logout,
            commands::auth::auth_change_password,
            commands::devices_security::list_my_devices,
            commands::devices_security::rename_my_device,
            commands::devices_security::remove_my_device,
            commands::devices_security::get_security_prefs,
            commands::devices_security::save_security_prefs,
            commands::devices_security::renew_device_cert,
            commands::prefs_general::get_general_prefs,
            commands::prefs_general::save_general_prefs,
            commands::prefs_general::pick_transfer_storage_dir,
            commands::prefs_general::open_transfer_storage_dir,
            commands::prefs_general::open_debug_log_dir,
            commands::service_lifecycle::get_service_status,
            commands::service_lifecycle::install_system_service,
            commands::service_lifecycle::uninstall_system_service,
            commands::service_lifecycle::wake_system_services,
            commands::service_lifecycle::consume_tray_perm_check,
            commands::service_lifecycle::quit_app_completely,
            commands::service_lifecycle::restart_app_for_update,
            commands::devices_security::get_client_lock_status,
            commands::devices_security::lock_client,
            commands::devices_security::unlock_client,
            commands::devices_security::change_client_lock_password,
            commands::session_controls::get_privacy_custom_image,
            commands::session_controls::save_privacy_custom_image,
            commands::session_controls::set_session_privacy_mode,
            commands::session_controls::set_session_host_mute,
            commands::session_controls::set_session_peripherals,
            commands::session_controls::list_session_displays,
            commands::session_controls::switch_session_display,
            commands::session_controls::create_session_virtual_display,
            commands::session_controls::remove_session_virtual_display,
            commands::network_reconnect::reconnect_last_session,
            commands::session_modes::send_input_event,
            commands::session_modes::stage_rect,
            commands::session_modes::validate_map_form,
            commands::session_modes::copy_text,
            commands::host::check_permissions,
            commands::host::request_screen_recording_permission,
            commands::host::open_permission_settings,
            commands::host::get_host_status,
            commands::host::set_host_enabled,
            commands::host::set_host_password,
            commands::host::respond_approval,
            commands::host::disconnect_host_client,
            commands::host::get_active_controllers,
            commands::host::disconnect_active_controllers,
            commands::host::force_disconnect_remote_device,
            commands::host::list_lan_devices,
            commands::server_prefs::get_server_config,
            commands::server_prefs::save_server_config,
            commands::server_prefs::test_server_connection,
            commands::tools_file::file_list_local,
            commands::tools_file::file_mkdir_local,
            commands::tools_file::file_delete_local,
            commands::tools_file::file_rename_local,
            commands::tools_file::file_list_remote,
            commands::tools_file::file_mkdir_remote,
            commands::tools_file::file_delete_remote,
            commands::tools_file::file_rename_remote,
            commands::tools_file::file_upload,
            commands::tools_file::file_download,
            commands::tools_file::file_cancel,
            commands::tools_file::file_list_transfers,
            commands::tools_file::file_clear_finished,
            commands::tools_file::file_remove_transfer,
            commands::tools_terminal::terminal_open,
            commands::tools_terminal::terminal_list,
            commands::tools_terminal::terminal_attach,
            commands::tools_terminal::terminal_detach,
            commands::tools_terminal::terminal_rename,
            commands::tools_terminal::terminal_input,
            commands::tools_terminal::terminal_resize,
            commands::tools_terminal::terminal_close,
            commands::tools_terminal::terminal_get_lock_state,
            commands::tools_terminal::terminal_unlock,
            commands::tools_terminal::terminal_try_auto_unlock,
            commands::tools_terminal::terminal_clear_saved_password,
            commands::tools_terminal::terminal_list_local_fonts,
            commands::tools_terminal::terminal_get_local_font_bytes,
            commands::tools_terminal::terminal_list_remote_fonts,
            commands::tools_terminal::terminal_fetch_remote_font,
            commands::tools_terminal::terminal_get_remote_font_bytes,
            commands::tools_terminal::terminal_set_font_prefs,
            commands::tools_portmap::portmap_list,
            commands::tools_portmap::portmap_add,
            commands::tools_portmap::portmap_toggle,
            commands::tools_portmap::portmap_delete,
            window_mode::commands::window_mode_get_state,
            window_mode::commands::window_mode_list_apps,
            window_mode::commands::window_mode_get_app_icons,
            window_mode::commands::window_mode_open_app,
            window_mode::commands::window_mode_close_app,
            window_mode::commands::window_mode_focus_app,
            window_mode::commands::window_mode_set_audio,
            window_mode::commands::window_mode_set_display_scheme,
            window_mode::commands::window_mode_rescue_windows,
            window_mode::commands::window_mode_close_all,
            window_mode::commands::window_mode_set_picker_open,
            window_mode::security::window_mode_get_security_config,
            window_mode::security::window_mode_unlock_desktop,
            window_mode::security::window_mode_unlock_desktop_with_saved_password,
            window_mode::security::window_mode_set_lock_on_exit,
        ])
        .build(tauri::generate_context!())
        .expect("RabbitControl 主窗口启动失败");

    app.run(|app_handle, event| match event {
        RunEvent::ExitRequested { api, code, .. } => {
            let st = app_handle.state::<AppState>();
            if main_app::should_prevent_exit_for_active_proxies(
                code,
                st.is_quitting(),
                st.dock_proxies.has_active_proxies(),
            ) {
                api.prevent_exit();
                return;
            }
            st.mark_quitting();
            commands::stop_gui_ipc(&st);
        }
        #[cfg(target_os = "macos")]
        RunEvent::Reopen {
            has_visible_windows,
            ..
        } => {
            if rc_dock_proxy_macos::is_notification_reopen_suppressed() {
                return;
            }
            commands::trigger_background_service_wake_if_needed(app_handle);
            let st = app_handle.state::<AppState>();
            let main_win = app_handle.get_webview_window("main");
            let ctx = ReopenContext {
                has_visible_windows,
                main_exists: main_win.is_some(),
                main_visible: main_win
                    .as_ref()
                    .is_some_and(|w| w.is_visible().unwrap_or(true)),
                main_minimized: main_win
                    .as_ref()
                    .is_some_and(|w| w.is_minimized().unwrap_or(false)),
                main_hidden_to_tray: st.is_main_hidden_to_tray(),
            };
            if decide_reopen_action(ctx) == ReopenAction::ShowAndFocusMainRegular {
                commands::show_and_focus_main_window(app_handle);
            }
        }
        RunEvent::Exit => {
            let st = app_handle.state::<AppState>();
            st.dock_proxies.shutdown_all();
            commands::stop_gui_ipc(&st);
            commands::shutdown_host_and_lan(app_handle);
            metal_attach::remove_status_bar();
        }
        _ => {}
    });
}

#[cfg(test)]
#[path = "main_tests.rs"]
mod tests;
