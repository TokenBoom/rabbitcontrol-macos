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
mod state;
mod window;

use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rand::rngs::OsRng;
use rand::RngCore;
use rc_tools::{FileEvent, PortMapRuleSnapshot, TerminalEvent};
use rc_ui::app_prefs;
use rc_ui::config_paths;
use rc_ui::display_ctrl;
use rc_ui::host_bridge::HostUpdate;
use rc_ui::lan_discovery::{self, LanDiscoveryHandle};
use rc_ui::metal_attach::{self, DockMenuAction, Frame};
use rc_ui::server_config::{self, ServerStatusSnapshot};
use rc_ui::service_ipc::{AgentSnapshot, IpcClient, ServiceRequest, ServiceResponse};
use rc_ui::service_manager;
use rc_ui::session_bridge::{LayerLease, SessionUpdate};
use tauri::{AppHandle, Emitter, Manager, RunEvent, WindowEvent};

use crate::state::{AppGateState, AppState};

/// 后台状态更新轮询粒度（低开销且保证 `Connecting`/`Negotiated`/`Ended` 与审批弹窗实时送达；
/// HUD 本身在会话线程内已做 1s 节流）。
const POLLER_INTERVAL: Duration = Duration::from_millis(20);

/// 代理模式下「本机被控中」悬浮状态窗口的状态转移决策。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ControlledWindowAction {
    None,
    EnsureOpen,
    Close { emit_empty: bool },
}

fn decide_proxy_controlled_window_action(
    prev_empty: bool,
    cur_empty: bool,
    controllers_changed: bool,
    controlled_panel_only: bool,
    has_controlled_window: bool,
) -> ControlledWindowAction {
    if prev_empty && !cur_empty {
        ControlledWindowAction::EnsureOpen
    } else if cur_empty && (!prev_empty || controlled_panel_only || has_controlled_window) {
        ControlledWindowAction::Close {
            emit_empty: !controllers_changed,
        }
    } else {
        ControlledWindowAction::None
    }
}

/// 独立模式下同一轮询 tick 内收到 `HostUpdate::Stopped` 时，强制将本 tick 控制端列表收敛为空。
fn reconcile_standalone_controllers_on_tick(
    prev_controllers_empty: bool,
    host_stopped: bool,
    latest_controllers_update: Option<Vec<rc_client_core::host_bridge::ActiveControllerSession>>,
) -> Option<Vec<rc_client_core::host_bridge::ActiveControllerSession>> {
    if host_stopped
        && (!prev_controllers_empty
            || latest_controllers_update
                .as_ref()
                .is_some_and(|c| !c.is_empty()))
    {
        Some(Vec::new())
    } else {
        latest_controllers_update
    }
}

fn map_control_state_event(
    device_id: String,
    active_controllers: Vec<rc_ui::signal_client::ActiveControllerSummary>,
) -> rc_ui::service_ipc::DeviceControlStateEvent {
    rc_ui::service_ipc::DeviceControlStateEvent {
        device_id,
        active_controllers: active_controllers
            .into_iter()
            .map(rc_ui::service_ipc::ActiveControllerEntry::from)
            .collect(),
    }
}

fn resolve_disconnect_terminal_info(
    reason: &str,
    preempted: bool,
    busy_controlled: bool,
    ui_error: Option<&rc_ui::ui_error::UiError>,
) -> (String, Option<rc_ui::ui_error::UiError>) {
    if preempted {
        let ui = ui_error
            .cloned()
            .unwrap_or_else(|| rc_ui::ui_error::preempted_ui_error(Some(reason.to_string())));
        return ("当前连接已被其他设备接管".to_string(), Some(ui));
    }
    if busy_controlled {
        let ui = ui_error.cloned().unwrap_or_else(|| {
            rc_ui::ui_error::target_in_session_ui_error(Some(reason.to_string()))
        });
        return (reason.to_string(), Some(ui));
    }
    (reason.to_string(), ui_error.cloned())
}

const CODE_SIGNAL_TARGET_IN_SESSION: &str = rc_ui::ui_error::codes::SIGNAL_TARGET_IN_SESSION;
const CODE_SESSION_PREEMPTED: &str = rc_ui::ui_error::codes::SESSION_PREEMPTED;

fn resolve_ended_terminal_outcome(
    reason: &str,
    recoverable: bool,
    disallow_auto_reconnect: bool,
    saw_preempted: bool,
    saw_busy_controlled: bool,
    ui_error: Option<&rc_ui::ui_error::UiError>,
) -> (bool, String, Option<rc_ui::ui_error::UiError>) {
    let is_preempted = saw_preempted
        || ui_error.is_some_and(|e| e.code == CODE_SESSION_PREEMPTED)
        || reason.contains("已被其他设备接管")
        || reason.to_ascii_lowercase().contains("preempted");
    let is_busy_controlled = !is_preempted
        && (saw_busy_controlled
            || ui_error.is_some_and(|e| e.code == CODE_SIGNAL_TARGET_IN_SESSION)
            || reason.contains("target_in_session")
            || reason.contains("HostBusyControlled"));
    let effective_recoverable =
        recoverable && !disallow_auto_reconnect && !is_preempted && !is_busy_controlled;
    let rec_reason = if is_preempted {
        "当前连接已被其他设备接管".to_string()
    } else {
        reason.to_string()
    };
    let rec_ui = ui_error.cloned().or_else(|| {
        if is_preempted {
            Some(rc_ui::ui_error::preempted_ui_error(Some(
                reason.to_string(),
            )))
        } else if is_busy_controlled {
            Some(rc_ui::ui_error::target_in_session_ui_error(Some(
                reason.to_string(),
            )))
        } else {
            None
        }
    });
    (effective_recoverable, rec_reason, rec_ui)
}

fn sync_proxy_state_and_emit(
    app: &AppHandle,
    prev_agent: &mut Option<AgentSnapshot>,
    prev_server: &mut Option<ServerStatusSnapshot>,
) {
    let st = app.state::<AppState>();
    if let Ok(_transition_guard) = st.service_transition_lock.try_lock() {
        if st.is_service_proxy() {
            if st.auth.sync_external_wipe_from_disk() {
                let app_for_kick = app.clone();
                let _ = thread::Builder::new()
                    .name("rc-auth-kicked".to_string())
                    .spawn(move || {
                        commands::force_logout_from_kick(
                            &app_for_kick,
                            "登录状态已失效或账号已下线，请重新登录".to_string(),
                        );
                    });
            } else if st.auth.sync_external_login_from_disk() {
                let app_rec = app.clone();
                let _ = thread::Builder::new()
                    .name("rc-proxy-auth-recover".to_string())
                    .spawn(move || {
                        let st_rec = app_rec.state::<AppState>();
                        let latest_cfg =
                            server_config::load_from_path(&server_config::default_config_path());
                        st_rec.auth.update_server_config(latest_cfg.clone());
                        {
                            let mut rt = st_rec.server.lock().unwrap_or_else(|e| e.into_inner());
                            rt.config = latest_cfg;
                        }
                        commands::post_auth_ready(&app_rec, &st_rec);
                    });
            }
        }
    }
    if let Ok(ServiceResponse::Snapshot(cur)) =
        commands::call_agent_ipc(ServiceRequest::GetSnapshot, Duration::from_millis(350))
    {
        let cur = *cur;
        let prev = prev_agent.as_ref();
        if prev.map_or(true, |p| p.enabled != cur.enabled) {
            if cur.enabled {
                if let (Some(listen_addr), Some(display_addr)) =
                    (cur.listen_addr.clone(), cur.display_addr.clone())
                {
                    let _ = app.emit(
                        "host://update",
                        &HostUpdate::Listening {
                            listen_addr,
                            display_addr,
                            backend: cur.backend.clone(),
                        },
                    );
                }
            } else if prev.is_some() {
                let _ = app.emit("host://update", &HostUpdate::Stopped);
            }
        }
        if prev.is_some_and(|p| !p.password.is_empty() && p.password != cur.password)
            && !cur.custom_password
        {
            let _ = app.emit(
                "host://update",
                &HostUpdate::PasswordRotated {
                    password: cur.password.clone(),
                },
            );
        }
        if let Some(old_ap) = prev.and_then(|p| p.pending_approval.as_ref()) {
            let same = cur
                .pending_approval
                .as_ref()
                .is_some_and(|n| n.generation == old_ap.generation);
            if !same {
                let _ = app.emit(
                    "host://update",
                    &HostUpdate::ApprovalCancelled {
                        generation: old_ap.generation,
                    },
                );
            }
        }
        if let Some(ref new_ap) = cur.pending_approval {
            let is_new = prev
                .and_then(|p| p.pending_approval.as_ref())
                .map_or(true, |old| old.generation != new_ap.generation);
            if is_new {
                let _ = app.emit(
                    "host://update",
                    &HostUpdate::ApprovalRequested(new_ap.clone()),
                );
            }
        }
        if prev.and_then(|p| p.connected_peer.as_ref()) != cur.connected_peer.as_ref() {
            match cur.connected_peer.as_ref() {
                Some(peer) => {
                    let _ = app.emit(
                        "host://update",
                        &HostUpdate::ClientConnected {
                            remote_addr: peer.clone(),
                        },
                    );
                }
                None if prev.is_some() => {
                    let _ = app.emit(
                        "host://update",
                        &HostUpdate::ClientDisconnected {
                            reason: "远端会话已结束".to_string(),
                        },
                    );
                }
                None => {}
            }
        }
        let prev_empty = prev.map_or(true, |p| p.active_controllers.is_empty());
        let cur_empty = cur.active_controllers.is_empty();
        let controllers_changed = prev.map_or(!cur_empty, |p| {
            p.active_controllers != cur.active_controllers
        });
        if controllers_changed {
            let _ = app.emit("host://controllers-changed", &cur.active_controllers);
        }
        let has_controlled_window = app
            .get_webview_window(window::CONTROLLED_WINDOW_LABEL)
            .is_some();
        match decide_proxy_controlled_window_action(
            prev_empty,
            cur_empty,
            controllers_changed,
            st.is_controlled_panel_only(),
            has_controlled_window,
        ) {
            ControlledWindowAction::EnsureOpen => {
                let app_ui = app.clone();
                let _ = app.run_on_main_thread(move || {
                    let _ = window::ensure_controlled_window(&app_ui);
                });
            }
            ControlledWindowAction::Close { emit_empty } => {
                if emit_empty {
                    let _ = app.emit("host://controllers-changed", &cur.active_controllers);
                }
                let app_ui = app.clone();
                let _ = app.run_on_main_thread(move || {
                    window::close_controlled_window(&app_ui);
                });
            }
            ControlledWindowAction::None => {}
        }
        *prev_agent = Some(cur);
    }

    if let Ok(ServiceResponse::ServerStatus(srv)) =
        commands::call_agent_ipc(ServiceRequest::GetServerStatus, Duration::from_millis(350))
    {
        let raw = *srv;
        let changed = prev_server.as_ref().map_or(true, |prev| {
            prev.enabled != raw.enabled
                || prev.server_host != raw.server_host
                || prev.signal_port != raw.signal_port
                || prev.relay_port != raw.relay_port
                || prev.state != raw.state
                || prev.device_id != raw.device_id
                || prev.device_id_formatted != raw.device_id_formatted
                || prev.error_message != raw.error_message
                || prev.ui_error != raw.ui_error
                || prev.signal_addr != raw.signal_addr
                || prev.relay_addr != raw.relay_addr
        });
        if changed {
            let mut emitted = raw.clone();
            emitted.revision = server_config::next_status_revision();
            let st = app.state::<AppState>();
            {
                let mut rt = st.server.lock().unwrap_or_else(|e| e.into_inner());
                rt.apply_status_snapshot(&emitted);
                if let Some(ref did) = emitted.device_id {
                    if rt.config.cached_device_id.is_none() {
                        rt.config.cached_device_id = Some(did.clone());
                    }
                }
            }
            if let Some(lan) = st.lan.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                lan.set_local_device_id(emitted.device_id.clone());
            }
            let _ = app.emit("server://status", &emitted);
            *prev_server = Some(raw);
        }
    }

    if let Ok(ServiceResponse::DeviceStatusEvents(events)) = commands::call_agent_ipc(
        ServiceRequest::DrainDeviceStatusEvents,
        Duration::from_millis(350),
    ) {
        for dev_ev in events {
            let _ = app.emit("device://status-changed", &dev_ev);
        }
    }

    if let Ok(ServiceResponse::DeviceWolEvents { events }) = commands::call_agent_ipc(
        ServiceRequest::DrainDeviceWolEvents,
        Duration::from_millis(350),
    ) {
        for wol_ev in events {
            let _ = app.emit("device://wol-changed", &wol_ev);
        }
    }

    if let Ok(ServiceResponse::ControlStateEvents { events }) = commands::call_agent_ipc(
        ServiceRequest::DrainControlStateEvents,
        Duration::from_millis(350),
    ) {
        for ctrl_ev in events {
            let _ = app.emit("signal://device-control-state", &ctrl_ev);
        }
    }
}

/// 查询当前进程已注册平台是否具备 AV1 硬件解码能力（M3/M4 为 `true`，M1/M2 为 `false`）。
///
/// 使用 [`OnceLock`] 缓存探测结果：视频流期间 `rc-ui-poller` 每 20ms 轮询都可能序列化
/// `SessionUpdate`，避免在热路径上反复枚举本机 VideoToolbox 硬件能力。
fn local_client_supports_hardware_av1_decode() -> bool {
    static CACHED: OnceLock<bool> = OnceLock::new();
    *CACHED.get_or_init(|| {
        rc_pipeline::platform_decode_capabilities()
            .iter()
            .any(|c| c.codec == rc_encode::Codec::Av1 && c.hardware)
    })
}

/// 将 `SessionUpdate` 序列化为发往前端 `"session://update"` 的 JSON 载荷。
///
/// 对 `SessionUpdate::DisplayConfig` 在上游未显式携带 `client_supports_av1` 时注入本机硬件 AV1
/// 解码能力（不覆盖上游未来新增的同名字段），确保 M1/M2 与 M3/M4 严格按本机硬解能力 fail-closed 门控 AV1 菜单项。
fn serialize_session_update_for_ui(
    upd: &SessionUpdate,
    client_supports_av1: bool,
) -> Option<serde_json::Value> {
    let mut val = serde_json::to_value(upd).ok()?;
    if matches!(upd, SessionUpdate::DisplayConfig { .. }) {
        inject_client_supports_av1_if_missing(&mut val, client_supports_av1);
    }
    Some(val)
}

fn inject_client_supports_av1_if_missing(val: &mut serde_json::Value, client_supports_av1: bool) {
    if let Some(data) = val
        .get_mut("data")
        .and_then(serde_json::Value::as_object_mut)
    {
        data.entry("client_supports_av1".to_string())
            .or_insert(serde_json::Value::Bool(client_supports_av1));
    }
}

/// 启动独立的低频系统状态同步线程（与 `rc-ui-poller` 彻底解耦）：
/// 每 500ms 执行代理状态 UDS 同步、打开权限检查信号、独立菜单栏图标刷新及无锁输入门禁镜像刷新，
/// 避免最多 4×350ms 的 UDS IPC 超时或 TCC 探针拖卡 20ms 音视频/键鼠前端事件泵。
fn start_status_sync_worker(app: AppHandle) {
    let _ = thread::Builder::new()
        .name("rc-ui-status-sync".to_string())
        .spawn(move || {
            let mut sync_tick: u64 = 0;
            let mut prev_proxy_agent: Option<AgentSnapshot> = None;
            let mut prev_proxy_server: Option<ServerStatusSnapshot> = None;
            loop {
                thread::sleep(Duration::from_millis(500));
                sync_tick = sync_tick.wrapping_add(1);

                let marker = config_paths::run_dir().join("open-perm-check");
                if std::fs::remove_file(&marker).is_ok() {
                    commands::mark_tray_perm_check_pending();
                    let app_perm = app.clone();
                    let _ = app.run_on_main_thread(move || {
                        commands::show_and_focus_main_window(&app_perm);
                        let _ = app_perm.emit("tray://open-permissions", ());
                    });
                }
                let st = app.state::<AppState>();
                st.sync_input_gates();
                if st.is_service_proxy() {
                    sync_proxy_state_and_emit(&app, &mut prev_proxy_agent, &mut prev_proxy_server);
                } else {
                    prev_proxy_agent = None;
                    prev_proxy_server = None;
                    if sync_tick % 2 == 0 {
                        commands::sync_standalone_status_bar(&st);
                    }
                }
            }
        });
}

/// 启动后台状态轮询线程：
/// 1) 排空 `SessionHandle` 更新队列 → 缓存快照（M8）→ emit `"session://update"`，
///    并协调主线程上的 `CAMetalLayer` 挂载 / 摘除；
/// 2) 排空 `HostHandle` 更新队列 → 折算 `HostRuntime` 状态（含断开后刷新临时验证码）
///    → emit `"host://update"`；
/// 3) 排空信令状态与入站中继分发（代理状态与系统托盘同步由独立的 `rc-ui-status-sync` 承担）。
fn start_background_poller(app: AppHandle) {
    start_status_sync_worker(app.clone());
    let _ = thread::Builder::new()
        .name("rc-ui-poller".to_string())
        .spawn(move || {
            loop {
                thread::sleep(POLLER_INTERVAL);

                // ── 1) 控制端会话更新 + 外围工具事件 + Metal 挂载/摘除 ──
                let mut polled_sid: Option<u64> = None;
                let mut polled_saw_ended = false;
                let mut updates: Vec<SessionUpdate> = Vec::new();
                let mut file_events: Vec<FileEvent> = Vec::new();
                let mut terminal_events: Vec<TerminalEvent> = Vec::new();
                let mut portmap_update: Option<Vec<PortMapRuleSnapshot>> = None;
                let mut attach_req: Option<(u64, LayerLease, Frame)> = None;
                let mut sync_layer_req: Option<(u64, LayerLease, Frame)> = None;
                let mut auto_fit_req: Option<(u32, u32)> = None;
                let mut emit_active_state = false;
                let mut negotiated_record: Option<(String, String)> = None;
                let mut restore_portmaps_req: Option<(u64, String)> = None;
                let mut wallpaper_updates: Vec<(String, String, String)> = Vec::new();
                let mut keychain_sync_op: Option<rc_ui::keychain::KeychainSyncOp> = None;
                let mut ended_session = None;
                let mut auto_reconnect_req: Option<(u64, String)> = None;

                {
                    let st = app.state::<AppState>();
                    let mut slot = st.session.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(active) = slot.as_mut() {
                        let sid = active.id;
                        polled_sid = Some(sid);
                        let mut saw_ended = false;
                        let mut disallow_auto_reconnect = false;
                        let mut saw_preempted = false;
                        let mut saw_busy_controlled = false;
                        while let Some(mut upd) = active.handle.try_recv_update() {
                            match upd {
                                SessionUpdate::Connecting {
                                    ref mut watch_only, ..
                                } => {
                                    *watch_only = active.watch_only;
                                    active.meta.phase = "connecting".to_string();
                                }
                                SessionUpdate::Negotiated {
                                    width,
                                    height,
                                    ref transport,
                                    mtls_active,
                                    ref peer_cert_fingerprint,
                                    ref mut watch_only,
                                    ..
                                } => {
                                    *watch_only = active.watch_only;
                                    active.set_video_size(width, height);
                                    active.meta.width = width;
                                    active.meta.height = height;
                                    active.meta.connected = true;
                                    active.meta.phase = "connected".to_string();
                                    active.meta.transport = Some(transport.clone());
                                    active.meta.mtls_active = mtls_active;
                                    active.meta.peer_cert_fingerprint =
                                        peer_cert_fingerprint.clone();
                                    st.auto_reconnect_attempts
                                        .store(0, std::sync::atomic::Ordering::Release);
                                    *st.auto_reconnect_status
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner()) = None;
                                    st.clear_terminal_error();
                                    emit_active_state = true;
                                    if !active.meta.device_key.is_empty() {
                                        negotiated_record = Some((
                                            active.meta.device_key.clone(),
                                            active.meta.device_name.clone(),
                                        ));
                                    }
                                    if !active.watch_only && !active.portmaps_restored {
                                        active.portmaps_restored = true;
                                        let restore_key =
                                            if !active.meta.device_key.trim().is_empty() {
                                                active.meta.device_key.trim().to_string()
                                            } else {
                                                active.meta.target.trim().to_string()
                                            };
                                        if !restore_key.is_empty() {
                                            restore_portmaps_req = Some((sid, restore_key));
                                        }
                                    }
                                    if !active.meta.tools_only {
                                        auto_fit_req = Some((width, height));
                                        let fallback = Frame {
                                            x: 0.0,
                                            y: 0.0,
                                            width: f64::from(width),
                                            height: f64::from(height),
                                        };
                                        let eff = active.effective_layer_frame(fallback);
                                        let (eff_w, eff_h) = active.capped_stage_rect_size(eff);
                                        if eff_w > 0 && eff_h > 0 {
                                            active.handle.send(
                                                rc_ui::session_bridge::SessionCommand::StageRect {
                                                    width: eff_w,
                                                    height: eff_h,
                                                },
                                            );
                                        }
                                        if let Some(lease) = active.handle.layer_lease() {
                                            if let Some(req) = active.begin_attach(lease, fallback)
                                            {
                                                attach_req = Some(req);
                                            }
                                        }
                                    }
                                }
                                SessionUpdate::MediaResumed { width, height, .. } => {
                                    active.meta.media_active = true;
                                    active.meta.tools_only = false;
                                    if width > 0 && height > 0 {
                                        active.set_video_size(width, height);
                                        active.meta.width = width;
                                        active.meta.height = height;
                                        auto_fit_req = Some((width, height));
                                    }
                                    *st.last_session_params
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner()) =
                                        Some((active.watch_only, active.meta.clone()));
                                    emit_active_state = true;
                                    let fallback_w = if width > 0 {
                                        width
                                    } else {
                                        active.meta.width.max(1)
                                    };
                                    let fallback_h = if height > 0 {
                                        height
                                    } else {
                                        active.meta.height.max(1)
                                    };
                                    let fallback = Frame {
                                        x: 0.0,
                                        y: 0.0,
                                        width: f64::from(fallback_w),
                                        height: f64::from(fallback_h),
                                    };
                                    let eff = active.effective_layer_frame(fallback);
                                    let (eff_w, eff_h) = active.capped_stage_rect_size(eff);
                                    if eff_w > 0 && eff_h > 0 {
                                        active.handle.send(
                                            rc_ui::session_bridge::SessionCommand::StageRect {
                                                width: eff_w,
                                                height: eff_h,
                                            },
                                        );
                                    }
                                    if let Some(lease) = active.handle.layer_lease() {
                                        if let Some(req) = active.begin_attach(lease, fallback) {
                                            attach_req = Some(req);
                                        }
                                    }
                                }
                                SessionUpdate::MediaState { paused } => {
                                    active.meta.media_active = !paused;
                                    active.meta.tools_only = paused;
                                    emit_active_state = true;
                                }
                                SessionUpdate::Reconnecting { .. } => {
                                    active.meta.phase = "reconnecting".to_string();
                                    active.meta.connected = false;
                                    active.terminal_auto_unlock_in_flight = false;
                                    active.terminal_unlock_seq =
                                        active.terminal_unlock_seq.wrapping_add(1);
                                    active.clear_pending_terminal_remember();
                                    active.terminal_lock_state.required = false;
                                    active.terminal_lock_state.unlocked = false;
                                    active.terminal_lock_state.username = None;
                                    active.set_terminal_cooldown(0, std::time::Instant::now());
                                    emit_active_state = true;
                                }
                                SessionUpdate::DisplayConfig { width, height, .. }
                                    if width > 0 && height > 0 =>
                                {
                                    let prev_size = active.video_size;
                                    active.set_video_size(width, height);
                                    active.meta.width = width;
                                    active.meta.height = height;
                                    if let Some((pw, ph)) = prev_size {
                                        if pw > 0 && ph > 0 {
                                            let prev_ratio = f64::from(pw) / f64::from(ph);
                                            let next_ratio = f64::from(width) / f64::from(height);
                                            if (prev_ratio - next_ratio).abs() > 0.01 {
                                                auto_fit_req = Some((width, height));
                                            }
                                        }
                                    }
                                    if let Some(stage_frame) = active.last_stage_frame {
                                        let eff = active.effective_layer_frame(stage_frame);
                                        let (eff_w, eff_h) = active.capped_stage_rect_size(eff);
                                        if eff_w > 0 && eff_h > 0 {
                                            active.handle.send(
                                                rc_ui::session_bridge::SessionCommand::StageRect {
                                                    width: eff_w,
                                                    height: eff_h,
                                                },
                                            );
                                        }
                                        if let Some(lease) = active.layer_state.attached_lease() {
                                            sync_layer_req = Some((sid, lease, eff));
                                        }
                                    }
                                }
                                SessionUpdate::Wallpaper { data_url } => {
                                    if !active.meta.device_key.is_empty() {
                                        wallpaper_updates.push((
                                            active.meta.device_key.clone(),
                                            active.meta.device_name.clone(),
                                            data_url,
                                        ));
                                    }
                                    // 不并入 `"session://update"`，亦不覆写 `last_session_update`。
                                    continue;
                                }
                                SessionUpdate::HostVersion(ref hv) => {
                                    *st.host_version.lock().unwrap_or_else(|e| e.into_inner()) =
                                        Some((sid, hv.clone()));
                                }
                                SessionUpdate::HostScreenState {
                                    locked,
                                    capture_suspended,
                                } => {
                                    active.host_screen_state = Some((locked, capture_suspended));
                                }
                                SessionUpdate::ToolPermissionsUpdated(perms) => {
                                    active.meta.tool_permissions = perms.into();
                                    active.terminal_lock_state.allow_terminal =
                                        perms.allow_terminal;
                                    emit_active_state = true;
                                }
                                SessionUpdate::TerminalLockState {
                                    required,
                                    unlocked,
                                    ref username,
                                    retry_after_secs,
                                } => {
                                    active.terminal_lock_state.required = required;
                                    active.terminal_lock_state.unlocked = unlocked;
                                    active.terminal_lock_state.username = username.clone();
                                    active.set_terminal_cooldown(
                                        retry_after_secs,
                                        std::time::Instant::now(),
                                    );
                                    if required && !unlocked {
                                        active.clear_pending_terminal_remember();
                                    }
                                    if !required || unlocked {
                                        active.terminal_cooldown_until = None;
                                        active.terminal_auto_unlock_in_flight = false;
                                        active.terminal_unlock_seq =
                                            active.terminal_unlock_seq.wrapping_add(1);
                                    }
                                }
                                SessionUpdate::TerminalUnlockResult {
                                    ok,
                                    ref error,
                                    retry_after_secs,
                                } => {
                                    let _ = error;
                                    let was_auto = std::mem::replace(
                                        &mut active.terminal_auto_unlock_in_flight,
                                        false,
                                    );
                                    let dk = if !active.meta.device_key.trim().is_empty() {
                                        active.meta.device_key.trim().to_string()
                                    } else {
                                        active.meta.target.trim().to_string()
                                    };
                                    if ok {
                                        active.terminal_lock_state.required = false;
                                        active.terminal_lock_state.unlocked = true;
                                        active.set_terminal_cooldown(0, std::time::Instant::now());
                                        if let Some((save_dk, pw)) =
                                            active.pending_terminal_remember.take()
                                        {
                                            rc_ui::keychain::KeychainSyncOp::set_latest(
                                                &mut keychain_sync_op,
                                                rc_ui::keychain::KeychainSyncOp::Save(
                                                    save_dk.as_str().to_string(),
                                                    pw,
                                                ),
                                            );
                                        }
                                    } else {
                                        active.set_terminal_cooldown(
                                            retry_after_secs,
                                            std::time::Instant::now(),
                                        );
                                        active.clear_pending_terminal_remember();
                                        if was_auto && !dk.is_empty() {
                                            rc_ui::keychain::KeychainSyncOp::set_latest(
                                                &mut keychain_sync_op,
                                                rc_ui::keychain::KeychainSyncOp::Delete(dk),
                                            );
                                        }
                                    }
                                }
                                SessionUpdate::Disconnected {
                                    ref reason,
                                    preempted,
                                    busy_controlled,
                                    auto_reconnect_eligible,
                                    ref ui_error,
                                } => {
                                    if preempted || busy_controlled || !auto_reconnect_eligible {
                                        disallow_auto_reconnect = true;
                                    }
                                    if preempted {
                                        saw_preempted = true;
                                    }
                                    if busy_controlled {
                                        saw_busy_controlled = true;
                                    }
                                    if !active.disconnecting && (preempted || busy_controlled) {
                                        let cur_epoch = st
                                            .session_open_epoch
                                            .load(std::sync::atomic::Ordering::Acquire);
                                        let (rec_reason, rec_ui) = resolve_disconnect_terminal_info(
                                            reason,
                                            preempted,
                                            busy_controlled,
                                            ui_error.as_ref(),
                                        );
                                        st.record_terminal_error_with_ui_if_epoch(
                                            cur_epoch, rec_reason, rec_ui,
                                        );
                                        commands::cancel_auto_reconnect(&st);
                                        emit_active_state = true;
                                    }
                                }
                                SessionUpdate::Ended {
                                    ref reason,
                                    recoverable,
                                    ref ui_error,
                                } => {
                                    saw_ended = true;
                                    let (effective_recoverable, rec_reason, rec_ui) =
                                        resolve_ended_terminal_outcome(
                                            reason,
                                            recoverable,
                                            disallow_auto_reconnect,
                                            saw_preempted,
                                            saw_busy_controlled,
                                            ui_error.as_ref(),
                                        );
                                    let should_auto_reconnect = effective_recoverable
                                        && !active.disconnecting
                                        && !st.is_quitting()
                                        && st.gate_state() == AppGateState::Authenticated
                                        && commands::has_any_session_or_tool_window(&app);
                                    if should_auto_reconnect {
                                        let cur_epoch = st
                                            .session_open_epoch
                                            .load(std::sync::atomic::Ordering::Acquire);
                                        auto_reconnect_req = Some((cur_epoch, reason.clone()));
                                        continue;
                                    }
                                    if !active.disconnecting && !effective_recoverable {
                                        let cur_epoch = st
                                            .session_open_epoch
                                            .load(std::sync::atomic::Ordering::Acquire);
                                        st.record_terminal_error_with_ui_if_epoch(
                                            cur_epoch, rec_reason, rec_ui,
                                        );
                                        commands::cancel_auto_reconnect(&st);
                                    }
                                    emit_active_state = true;
                                }
                                _ => {}
                            }
                            updates.push(upd);
                        }
                        while let Some(ev) = active.handle.try_recv_file_event() {
                            file_events.push(ev);
                        }
                        while let Some(ev) = active.handle.try_recv_terminal_event() {
                            terminal_events.push(ev);
                        }
                        portmap_update = active.handle.take_portmap_update();
                        polled_saw_ended = saw_ended;

                        if saw_ended {
                            // U-H2 / U-H3：会话结束时在 `session` 锁内原子摘除并清空快照，
                            // 防止新窗口拉到过期 `Ended` 并清空 W4 映射列表；远端后台 PTY 继续由被控端保活。
                            ended_session = slot.take();
                            st.clear_active_input_if_sid(sid);
                            state::clear_session_snapshot_locked(&st.last_session_update);
                            *st.host_version.lock().unwrap_or_else(|e| e.into_inner()) = None;
                            portmap_update = Some(Vec::new());
                        } else if let Some(latest) = updates.iter().rev().find(|u| {
                            !matches!(
                                u,
                                SessionUpdate::DisplayConfig { .. }
                                    | SessionUpdate::PrivacyState { .. }
                                    | SessionUpdate::HostMuteState { .. }
                                    | SessionUpdate::MouseModeState { .. }
                                    | SessionUpdate::DisplaysState { .. }
                                    | SessionUpdate::VirtualDisplayError { .. }
                                    | SessionUpdate::HostVersion(_)
                                    | SessionUpdate::RemoteUpdateStatus(_)
                                    | SessionUpdate::HostScreenState { .. }
                                    | SessionUpdate::MediaState { .. }
                                    | SessionUpdate::ToolPermissionsUpdated(_)
                                    | SessionUpdate::ToolPermissionDenied { .. }
                                    | SessionUpdate::TerminalLockState { .. }
                                    | SessionUpdate::TerminalUnlockResult { .. }
                                    | SessionUpdate::Disconnected { .. }
                            )
                        }) {
                            // Review M8 + U-H3：在 `session` 锁内绑定 `sid` 缓存最新快照，跳过纯控制元数据帧。
                            state::record_session_update_locked(
                                &st.last_session_update,
                                sid,
                                latest.clone(),
                            );
                        }
                    }
                }

                // 若同批次内会话尚未结束：
                // 1) 首次 Negotiated 自动将 S1 窗口适配到远端画面宽高比（消除左右/上下黑条，仍保留自由缩放能力）；
                // 2) 硬件 layer 就绪时在主线程挂载到 S1 窗口 NSView；
                // 3) 分辨率切换后若已挂载，同步更新 `CAMetalLayer` 等比视口。
                if ended_session.is_none() {
                    if let Some((pm_sid, pm_key)) = restore_portmaps_req {
                        let app_for_pm = app.clone();
                        let _ = thread::Builder::new()
                            .name("rc-portmap-restore".to_string())
                            .spawn(move || {
                                let st = app_for_pm.state::<AppState>();
                                commands::restore_saved_portmaps_for_active_session(
                                    &st, pm_sid, &pm_key,
                                );
                            });
                    }
                    if let Some((fw, fh)) = auto_fit_req {
                        let app_for_fit = app.clone();
                        let _ = app.run_on_main_thread(move || {
                            let _ =
                                window::fit_session_window_to_video(&app_for_fit, fw, fh, false);
                        });
                    }
                    if let Some((sid, lease, frame)) = attach_req {
                        attach_layer_on_main_thread(&app, sid, lease, frame);
                    } else if let Some((sid, lease, eff_frame)) = sync_layer_req {
                        let app_for_sync = app.clone();
                        let _ = app.run_on_main_thread(move || {
                            let st = app_for_sync.state::<AppState>();
                            if state::should_sync_layer_on_main_thread(&st.session, sid, &lease) {
                                let _ =
                                    rc_ui::metal_attach::sync_leased_layer_frame(&lease, eff_frame);
                            }
                            drop(lease);
                        });
                    }
                }

                if let Some(op) = keychain_sync_op.take() {
                    let st = app.state::<AppState>();
                    st.keychain.enqueue_sync(op);
                }

                // U-H3 + H11：发射 `"session://update"` 与 W2/W3/W4 工具事件前复核 `sid` 未被替换，
                // 且若槽位已被 `disconnect_active_session` 清空则屏蔽陈旧非终态批次。
                if let Some(sid) = polled_sid {
                    let st = app.state::<AppState>();
                    let (should_emit, latest_active_state) = state::resolve_session_update_emit(
                        &st.session,
                        sid,
                        polled_saw_ended,
                        emit_active_state,
                    );
                    if should_emit {
                        let client_supports_av1 = local_client_supports_hardware_av1_decode();
                        for upd in updates {
                            if let Some(payload) =
                                serialize_session_update_for_ui(&upd, client_supports_av1)
                            {
                                let _ = app.emit("session://update", &payload);
                            } else {
                                let _ = app.emit("session://update", &upd);
                            }
                        }
                        for ev in file_events {
                            let _ = app.emit("file://event", &ev);
                        }
                        for ev in terminal_events {
                            let _ = app.emit("terminal://event", &ev);
                        }
                        if let Some(rules) = portmap_update {
                            let _ = app.emit("portmap://update", &rules);
                        }
                        if let Some(info) = latest_active_state {
                            let _ = app.emit("session://active-state", &info);
                        }
                    }
                }

                if negotiated_record.is_some() || !wallpaper_updates.is_empty() {
                    let app_wp = app.clone();
                    let _ = thread::Builder::new()
                        .name("rc-snapshot-persist".to_string())
                        .spawn(move || {
                            let st = app_wp.state::<AppState>();
                            let wallpapers_dir = app_prefs::default_wallpapers_dir();
                            let prefs_path = app_prefs::default_prefs_path();
                            let _io = st.prefs_io_lock.lock().unwrap_or_else(|e| e.into_inner());
                            let _file_lock = config_paths::acquire_file_lock(
                                &prefs_path,
                                Duration::from_secs(2),
                            );
                            let now_ts = SystemTime::now()
                                .duration_since(UNIX_EPOCH)
                                .unwrap_or_default()
                                .as_secs();

                            let mut saved_wallpapers: Vec<(String, String, String)> = Vec::new();
                            for (key, name, data_url) in wallpaper_updates {
                                let b64 = data_url
                                    .split_once("base64,")
                                    .map(|(_, rest)| rest)
                                    .unwrap_or(data_url.as_str());
                                if let Some(bytes) = display_ctrl::base64_decode(b64) {
                                    if let Ok(filename) = app_prefs::save_device_wallpaper(
                                        &wallpapers_dir,
                                        &key,
                                        &bytes,
                                    ) {
                                        saved_wallpapers.push((key, name, filename));
                                    }
                                }
                            }

                            let (next_prefs, views) = {
                                let mut prefs = st.prefs.lock().unwrap_or_else(|e| e.into_inner());
                                if st.is_service_proxy() && prefs_path.exists() {
                                    *prefs = app_prefs::load_from_path(&prefs_path);
                                }
                                if let Some((key, name)) = negotiated_record {
                                    let rec = prefs.device_snapshots.entry(key).or_default();
                                    if !name.is_empty() {
                                        rec.name = name;
                                    }
                                    rec.last_connected_ts = now_ts;
                                }
                                for (key, name, filename) in saved_wallpapers {
                                    let rec = prefs.device_snapshots.entry(key).or_default();
                                    if !name.is_empty() {
                                        rec.name = name;
                                    }
                                    rec.last_connected_ts = rec.last_connected_ts.max(now_ts);
                                    rec.wallpaper_file = Some(filename);
                                }
                                let cloned = prefs.clone();
                                let views = cloned.snapshot_views(&wallpapers_dir);
                                (cloned, views)
                            };
                            let _ = app_prefs::save_to_path(&prefs_path, &next_prefs);
                            commands::notify_background_services_reload(&st, false);
                            let _ = app_wp.emit("device://snapshots", &views);
                        });
                }

                if let Some(old) = ended_session {
                    commands::teardown_session(&app, old);
                }
                if let Some((epoch, reason)) = auto_reconnect_req {
                    commands::spawn_auto_reconnect_task(app.clone(), epoch, reason);
                }

                // ── 2) 本机被控端状态更新 ──
                let mut host_updates: Vec<HostUpdate> = Vec::new();
                let mut stopped_host_handle = None;
                let prev_controllers_empty;
                let mut latest_controllers_update: Option<
                    Vec<rc_client_core::host_bridge::ActiveControllerSession>,
                > = None;

                {
                    let st = app.state::<AppState>();
                    let mut host = st.host.lock().unwrap_or_else(|e| e.into_inner());
                    prev_controllers_empty = host.active_controllers.is_empty();
                    let mut host_stopped = false;
                    while let Some(upd) = host.handle.as_ref().and_then(|h| h.try_recv_update()) {
                        if !host.allow_remote_assist {
                            if let HostUpdate::ApprovalRequested(ref prompt) = upd {
                                if let Some(ref handle) = host.handle {
                                    let _ = handle.respond_approval(prompt.generation, false);
                                }
                                continue;
                            }
                        }
                        if let HostUpdate::ActiveControllersChanged { ref controllers } = upd {
                            latest_controllers_update = Some(controllers.clone());
                        }
                        if host.apply_update(&upd) {
                            host_stopped = true;
                        }
                        host_updates.push(upd);
                    }
                    if host_stopped {
                        latest_controllers_update = reconcile_standalone_controllers_on_tick(
                            prev_controllers_empty,
                            host_stopped,
                            latest_controllers_update,
                        );
                        // M8：收到 HostUpdate::Stopped 时无条件回收句柄（工作线程已先清除 running 再推送 Stopped）。
                        stopped_host_handle = host.handle.take();
                        // U-M6：在持有 `st.host` 锁期间按 `host -> lan` 锁序同步撤回广播。
                        commands::sync_lan_advertising_locked(&st, &host);
                    }
                }

                drop(stopped_host_handle);

                let host_changed = !host_updates.is_empty();
                for upd in host_updates {
                    let _ = app.emit("host://update", &upd);
                }
                if let Some(controllers) = latest_controllers_update {
                    let _ = app.emit("host://controllers-changed", &controllers);
                    if prev_controllers_empty && !controllers.is_empty() {
                        let app_ui = app.clone();
                        let _ = app.run_on_main_thread(move || {
                            let st_ui = app_ui.state::<AppState>();
                            let still_active = {
                                let host = st_ui.host.lock().unwrap_or_else(|e| e.into_inner());
                                host.handle.is_some() && !host.active_controllers.is_empty()
                            };
                            if still_active {
                                let _ = window::ensure_controlled_window(&app_ui);
                            }
                        });
                    } else if controllers.is_empty() {
                        let app_ui = app.clone();
                        let _ = app.run_on_main_thread(move || {
                            window::close_controlled_window(&app_ui);
                        });
                    }
                }
                if host_changed {
                    let st = app.state::<AppState>();
                    commands::sync_standalone_status_bar(&st);
                }

                // ── 3) 信令服务器状态更新与入站中继会话分发（H2 + H8 + H10） ──
                let signal_client = {
                    let st = app.state::<AppState>();
                    let rt = st.server.lock().unwrap_or_else(|e| e.into_inner());
                    rt.signal_client.as_ref().cloned()
                };
                if let Some(client) = signal_client {
                    let st = app.state::<AppState>();
                    while let Some(snap) = client.try_recv_status() {
                        let (accepted, persist_target) = {
                            let mut rt = st.server.lock().unwrap_or_else(|e| e.into_inner());
                            let is_current = rt
                                .signal_client
                                .as_ref()
                                .is_some_and(|cur| Arc::ptr_eq(cur, &client));
                            if !is_current {
                                break;
                            }
                            if !rt.apply_status_snapshot(&snap) {
                                (false, None)
                            } else {
                                let persist = snap.device_id.as_ref().and_then(|new_id| {
                                    if rt.config.cached_device_id.as_deref()
                                        != Some(new_id.as_str())
                                    {
                                        rt.config.cached_device_id = Some(new_id.clone());
                                        Some((rt.config_epoch, rt.config.clone()))
                                    } else {
                                        None
                                    }
                                });
                                (true, persist)
                            }
                        };

                        if !accepted {
                            continue;
                        }

                        let updated_device_id = persist_target.is_some();
                        if let Some((epoch, cfg_to_save)) = persist_target {
                            let _io_guard =
                                st.server_io_lock.lock().unwrap_or_else(|e| e.into_inner());
                            let still_same_epoch = st
                                .server
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .config_epoch
                                == epoch;
                            if still_same_epoch {
                                let _ = server_config::save_to_path(
                                    &server_config::default_config_path(),
                                    &cfg_to_save,
                                );
                                st.auth.update_server_config(cfg_to_save);
                            }
                        }

                        if let Some(lan) = st.lan.lock().unwrap_or_else(|e| e.into_inner()).as_ref()
                        {
                            lan.set_local_device_id(snap.device_id.clone());
                        }
                        if updated_device_id {
                            if let Some(new_did) = snap.device_id.clone() {
                                let cert_matches = st
                                    .auth
                                    .cert_manager()
                                    .load_device_cert()
                                    .is_some_and(|(_, m)| m.device_id == new_did);
                                if !cert_matches && st.gate_state() == AppGateState::Authenticated {
                                    let _ = st.auth.cert_manager().clear_device_cert();
                                    let _ = app.emit("gate://status", &st.gate_status_snapshot());
                                    let app_cert = app.clone();
                                    let _ = thread::Builder::new()
                                        .name("rc-cert-sync-did".to_string())
                                        .spawn(move || {
                                            let s = app_cert.state::<AppState>();
                                            if s.auth.ensure_device_cert(&new_did).is_ok() {
                                                commands::auto_start_host_if_permitted(&s);
                                                commands::refresh_host_security_runtime(&s);
                                            }
                                            let _ = app_cert
                                                .emit("gate://status", &s.gate_status_snapshot());
                                        });
                                }
                            }
                            commands::auto_start_host_if_permitted(&st);
                            commands::refresh_host_security_runtime(&st);
                        }
                        let _ = app.emit("server://status", &snap);
                    }

                    while let Some(dev_ev) = client.try_recv_device_status() {
                        let is_current = {
                            let rt = st.server.lock().unwrap_or_else(|e| e.into_inner());
                            rt.signal_client
                                .as_ref()
                                .is_some_and(|cur| Arc::ptr_eq(cur, &client))
                        };
                        if !is_current {
                            break;
                        }
                        commands::apply_local_device_status_policy(&st, &dev_ev);
                        let _ = app.emit("device://status-changed", &dev_ev);
                    }

                    while let Some(wol_ev) = client.try_recv_device_wol_status() {
                        let is_current = {
                            let rt = st.server.lock().unwrap_or_else(|e| e.into_inner());
                            rt.signal_client
                                .as_ref()
                                .is_some_and(|cur| Arc::ptr_eq(cur, &client))
                        };
                        if !is_current {
                            break;
                        }
                        let _ = app.emit("device://wol-changed", &wol_ev);
                    }

                    for (device_id, active_controllers) in client.drain_control_state_events() {
                        let is_current = {
                            let rt = st.server.lock().unwrap_or_else(|e| e.into_inner());
                            rt.signal_client
                                .as_ref()
                                .is_some_and(|cur| Arc::ptr_eq(cur, &client))
                        };
                        if !is_current {
                            break;
                        }
                        let ctrl_ev = map_control_state_event(device_id, active_controllers);
                        let _ = app.emit("signal://device-control-state", &ctrl_ev);
                    }

                    while let Some(raw_reason) = client.try_recv_kicked_reason() {
                        let Some(zh_reason) =
                            rc_ui::signal_client::classify_auth_revocation_kick(&raw_reason)
                        else {
                            continue;
                        };
                        let is_current = {
                            let rt = st.server.lock().unwrap_or_else(|e| e.into_inner());
                            rt.signal_client
                                .as_ref()
                                .is_some_and(|cur| Arc::ptr_eq(cur, &client))
                        };
                        if is_current {
                            let app_for_kick = app.clone();
                            let _ = thread::Builder::new()
                                .name("rc-auth-kicked".to_string())
                                .spawn(move || {
                                    commands::force_logout_from_kick(&app_for_kick, zh_reason);
                                });
                            break;
                        }
                    }

                    while let Some(incoming) = client.try_recv_incoming() {
                        let is_current = {
                            let rt = st.server.lock().unwrap_or_else(|e| e.into_inner());
                            rt.signal_client
                                .as_ref()
                                .is_some_and(|cur| Arc::ptr_eq(cur, &client))
                        };
                        if !is_current {
                            break;
                        }
                        let rejected = {
                            let host = st.host.lock().unwrap_or_else(|e| e.into_inner());
                            if let Some(host_handle) = host.handle.as_ref() {
                                host_handle.offer_relay_incoming(incoming);
                                None
                            } else {
                                Some(incoming)
                            }
                        };
                        if let Some(incoming) = rejected {
                            let mtls_cfg = commands::build_relay_reject_mtls(&st);
                            rc_ui::relay_transport::reject_relay_incoming_fast(incoming, mtls_cfg);
                        }
                    }

                    // H2：绝不在轮询线程上 drop/join 最后一个旧 SignalClientHandle 引用。
                    if let Some(owned) = Arc::into_inner(client) {
                        let _ = thread::Builder::new()
                            .name("rc-signal-reaper".to_string())
                            .spawn(move || drop(owned));
                    }
                }
            }
        });
}

/// 在主线程将离屏 `CAMetalLayer` 挂载到 `"session"` 窗口的 `NSView`（T21 坑 2）。
///
/// 闭包持有 [`LayerLease`] 保活底层渲染器，并在挂载前后按会话代际号 `sid` 复核槽位：
/// - 挂载前会话已结束/替换：直接跳过；
/// - 挂载失败（窗口缺失/`ns_view` 失败/`attach_layer` 报错）：回滚状态机为 `None`；
/// - 挂载期间会话被并发替换/断开：立刻 `detach_layer` 避免残留子层。
#[cfg(target_os = "macos")]
pub(crate) fn attach_layer_on_main_thread(
    app: &AppHandle,
    sid: u64,
    lease: LayerLease,
    fallback_frame: Frame,
) {
    let app_for_attach = app.clone();
    let _ = app.run_on_main_thread(move || {
        let st = app_for_attach.state::<AppState>();
        let Some(effective_frame) =
            state::should_attach_on_main_thread(&st.session, sid, &lease, fallback_frame)
        else {
            return;
        };

        let attach_ok = match app_for_attach.get_webview_window("session") {
            Some(win) => {
                match rc_ui::metal_attach::attach_layer_to_window(&win, &lease, effective_frame) {
                    Ok(()) => true,
                    Err(e) => {
                        eprintln!("rc-ui: attach_layer_to_window 失败: {e}");
                        false
                    }
                }
            }
            None => false,
        };

        match state::complete_attach_on_main_thread(
            &st.session,
            sid,
            lease.clone(),
            effective_frame,
            attach_ok,
        ) {
            state::CompleteAttachOutcome::Attached {
                updated_frame: Some(latest),
            } => {
                let _ = rc_ui::metal_attach::sync_leased_layer_frame(&lease, latest);
            }
            state::CompleteAttachOutcome::Attached {
                updated_frame: None,
            }
            | state::CompleteAttachOutcome::Failed => {}
            state::CompleteAttachOutcome::MustDetachNow => {
                rc_ui::metal_attach::detach_leased_layer(&lease);
            }
        }
    });
}

/// 非 macOS 平台占位实现：回滚待挂载状态。
#[cfg(not(target_os = "macos"))]
pub(crate) fn attach_layer_on_main_thread(
    app: &AppHandle,
    sid: u64,
    lease: LayerLease,
    fallback_frame: Frame,
) {
    let st = app.state::<AppState>();
    let _ = state::complete_attach_on_main_thread(&st.session, sid, lease, fallback_frame, false);
}

/// 主窗口关闭按钮点击时的上下文输入（纯数据，便于跨平台确定性单元测试）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MainWindowCloseContext {
    /// 是否运行在 macOS 平台。
    pub is_macos: bool,
    /// 应用是否已进入完全退出流程（`quitting == true`）。
    pub is_quitting: bool,
    /// 是否处于系统服务代理模式（顶部菜单栏由后台 `rc-host-agent` 持有）。
    pub is_service_proxy: bool,
    /// 用户偏好「关闭窗口时隐藏到菜单栏」（独立模式下生效）。
    pub close_to_tray: bool,
    /// 当前是否仍有活跃出站远控会话或可见辅助子窗口（`session` / `terminal` / `transfer` / `portmap` / `settings`）。
    pub has_active_session_or_tools: bool,
}

/// 点击主窗口关闭按钮时的动作决策。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MainWindowCloseAction {
    /// 正常放行关闭（非 macOS、正在退出、或独立模式下未开启隐藏到托盘）。
    NormalClose,
    /// 隐藏主窗口并将前台应用切换为 `ActivationPolicy::Accessory`（仅保留顶部菜单栏图标，隐藏 Dock 图标）。
    HideAndAccessory,
    /// 仅隐藏主窗口并保持 `ActivationPolicy::Regular`（仍有活跃远控/工具窗口，待最后一个子窗口销毁时再收口）。
    HideOnlyKeepDock,
    /// 代理模式下无活跃会话/工具窗口：直接优雅退出前台 GUI 进程（不写 `manual-stop`、不停后台服务）。
    QuitForeground,
}

/// 纯逻辑决策：计算主窗口 `WindowEvent::CloseRequested` 应执行的动作。
pub(crate) fn decide_main_window_close_action(
    ctx: MainWindowCloseContext,
) -> MainWindowCloseAction {
    if !ctx.is_macos || ctx.is_quitting {
        return MainWindowCloseAction::NormalClose;
    }
    if ctx.is_service_proxy {
        if ctx.has_active_session_or_tools {
            MainWindowCloseAction::HideOnlyKeepDock
        } else {
            MainWindowCloseAction::QuitForeground
        }
    } else if !ctx.close_to_tray {
        MainWindowCloseAction::NormalClose
    } else if ctx.has_active_session_or_tools {
        MainWindowCloseAction::HideOnlyKeepDock
    } else {
        MainWindowCloseAction::HideAndAccessory
    }
}

/// 辅助子窗口（`session` / `terminal` / `transfer` / `portmap` / `settings`）销毁后的收口上下文。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ChildWindowDestroyedContext {
    /// 是否运行在 macOS 平台。
    pub is_macos: bool,
    /// 应用是否已进入完全退出流程。
    pub is_quitting: bool,
    /// 是否处于系统服务代理模式。
    pub is_service_proxy: bool,
    /// 用户偏好「关闭窗口时隐藏到菜单栏」。
    pub close_to_tray: bool,
    /// 主窗口当前是否处于隐藏到托盘/菜单栏状态。
    pub main_hidden_to_tray: bool,
    /// 除刚销毁窗口外，是否还有其他辅助子窗口（`session` / `terminal` / `transfer` / `portmap` / `settings`）或活跃出站远控会话存在。
    pub has_other_session_or_tool_windows: bool,
}

/// 远控/工具子窗口销毁后的 Dock / 前台收口动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChildWindowDestroyedAction {
    /// 保持现状（仍有其他子窗口、主窗口未隐藏、或未开启隐藏到托盘）。
    NoOp,
    /// 独立模式最后一个子窗口销毁且主窗口仍隐藏：切回 `ActivationPolicy::Accessory` 隐藏 Dock 图标。
    SwitchToAccessory,
    /// 代理模式最后一个子窗口销毁且主窗口仍隐藏：优雅退出前台 GUI 进程（保留后台菜单栏图标）。
    QuitForeground,
}

/// 纯逻辑决策：当远控或工具子窗口销毁时，判断是否需要收口 Dock 图标或退出前台进程。
pub(crate) fn decide_child_window_destroyed_action(
    ctx: ChildWindowDestroyedContext,
) -> ChildWindowDestroyedAction {
    if !ctx.is_macos
        || ctx.is_quitting
        || !ctx.main_hidden_to_tray
        || ctx.has_other_session_or_tool_windows
    {
        return ChildWindowDestroyedAction::NoOp;
    }
    if ctx.is_service_proxy {
        ChildWindowDestroyedAction::QuitForeground
    } else if ctx.close_to_tray {
        ChildWindowDestroyedAction::SwitchToAccessory
    } else {
        ChildWindowDestroyedAction::NoOp
    }
}

/// macOS `RunEvent::Reopen` 事件的上下文输入。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ReopenContext {
    /// 系统报告当前是否存在可见窗口。
    pub has_visible_windows: bool,
    /// `"main"` 主窗口实例是否存在。
    pub main_exists: bool,
    /// `"main"` 主窗口当前是否可见。
    pub main_visible: bool,
    /// `"main"` 主窗口当前是否最小化。
    pub main_minimized: bool,
    /// `"main"` 主窗口是否处于隐藏到托盘/菜单栏状态。
    pub main_hidden_to_tray: bool,
}

/// macOS `RunEvent::Reopen` 动作决策。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReopenAction {
    /// 无需切回主窗口（主窗口本就可见且未最小化/隐藏）。
    NoOp,
    /// 恢复 `ActivationPolicy::Regular` 并显示前置主窗口。
    ShowAndFocusMainRegular,
}

/// 纯逻辑决策：判断是否应在 `RunEvent::Reopen` 时恢复并前置主窗口。
pub(crate) fn decide_reopen_action(ctx: ReopenContext) -> ReopenAction {
    let main_needs_restore =
        ctx.main_exists && (!ctx.main_visible || ctx.main_minimized || ctx.main_hidden_to_tray);
    if !ctx.has_visible_windows || main_needs_restore {
        ReopenAction::ShowAndFocusMainRegular
    } else {
        ReopenAction::NoOp
    }
}

/// 当辅助子窗口（`session` / `terminal` / `transfer` / `portmap` / `settings`）销毁后，
/// 若主窗口仍处于隐藏态且已无任何剩余子窗口或活跃远控会话，按当前模式执行 Dock / 前台进程收口。
fn finalize_after_child_window_destroyed(ah: &AppHandle, destroyed_label: &str) {
    let st = ah.state::<AppState>();
    let close_to_tray = st
        .prefs
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .close_to_tray;
    let main_win = ah.get_webview_window("main");
    let main_exists = main_win.is_some();
    let main_visible = main_win.is_some_and(|w| w.is_visible().unwrap_or(false));
    let main_hidden_to_tray = main_exists && st.is_main_hidden_to_tray() && !main_visible;
    let action = decide_child_window_destroyed_action(ChildWindowDestroyedContext {
        is_macos: cfg!(target_os = "macos"),
        is_quitting: st.is_quitting(),
        is_service_proxy: st.is_service_proxy(),
        close_to_tray,
        main_hidden_to_tray,
        has_other_session_or_tool_windows: commands::has_other_auxiliary_windows(
            ah,
            destroyed_label,
        ) || st.has_outbound_session_activity(),
    });
    match action {
        ChildWindowDestroyedAction::NoOp => {}
        ChildWindowDestroyedAction::SwitchToAccessory => {
            #[cfg(target_os = "macos")]
            {
                let _ = ah.set_activation_policy(tauri::ActivationPolicy::Accessory);
            }
        }
        ChildWindowDestroyedAction::QuitForeground => {
            st.mark_quitting();
            commands::stop_gui_ipc(&st);
            ah.exit(0);
        }
    }
}

/// 构建应用原生菜单栏，确保 macOS「关于 RabbitControl」面板展示真实版本号与构建号。
fn build_app_menu(app: &AppHandle) -> tauri::Result<tauri::menu::Menu<tauri::Wry>> {
    use tauri::menu::{
        AboutMetadata, Menu, PredefinedMenuItem, Submenu, HELP_SUBMENU_ID, WINDOW_SUBMENU_ID,
    };

    let pkg_info = app.package_info();
    let config = app.config();
    let ver = commands::resolve_app_version_info();
    let short_version = if ver.build.is_empty() {
        ver.bundle_version.clone()
    } else {
        ver.build.clone()
    };
    let about_metadata = AboutMetadata {
        name: Some(pkg_info.name.clone()),
        version: Some(ver.version),
        short_version: Some(short_version),
        copyright: config.bundle.copyright.clone(),
        authors: config.bundle.publisher.clone().map(|p| vec![p]),
        ..Default::default()
    };

    let window_menu = Submenu::with_id_and_items(
        app,
        WINDOW_SUBMENU_ID,
        "Window",
        true,
        &[
            &PredefinedMenuItem::minimize(app, None)?,
            &PredefinedMenuItem::maximize(app, None)?,
            #[cfg(target_os = "macos")]
            &PredefinedMenuItem::separator(app)?,
            &PredefinedMenuItem::close_window(app, None)?,
        ],
    )?;

    let help_menu = Submenu::with_id_and_items(
        app,
        HELP_SUBMENU_ID,
        "Help",
        true,
        &[
            #[cfg(not(target_os = "macos"))]
            &PredefinedMenuItem::about(app, None, Some(about_metadata.clone()))?,
        ],
    )?;

    Menu::with_items(
        app,
        &[
            #[cfg(target_os = "macos")]
            &Submenu::with_items(
                app,
                pkg_info.name.clone(),
                true,
                &[
                    &PredefinedMenuItem::about(app, None, Some(about_metadata))?,
                    &PredefinedMenuItem::separator(app)?,
                    &PredefinedMenuItem::services(app, None)?,
                    &PredefinedMenuItem::separator(app)?,
                    &PredefinedMenuItem::hide(app, None)?,
                    &PredefinedMenuItem::hide_others(app, None)?,
                    &PredefinedMenuItem::separator(app)?,
                    &PredefinedMenuItem::quit(app, None)?,
                ],
            )?,
            #[cfg(not(any(
                target_os = "linux",
                target_os = "dragonfly",
                target_os = "freebsd",
                target_os = "netbsd",
                target_os = "openbsd"
            )))]
            &Submenu::with_items(
                app,
                "File",
                true,
                &[
                    &PredefinedMenuItem::close_window(app, None)?,
                    #[cfg(not(target_os = "macos"))]
                    &PredefinedMenuItem::quit(app, None)?,
                ],
            )?,
            &Submenu::with_items(
                app,
                "Edit",
                true,
                &[
                    &PredefinedMenuItem::undo(app, None)?,
                    &PredefinedMenuItem::redo(app, None)?,
                    &PredefinedMenuItem::separator(app)?,
                    &PredefinedMenuItem::cut(app, None)?,
                    &PredefinedMenuItem::copy(app, None)?,
                    &PredefinedMenuItem::paste(app, None)?,
                    &PredefinedMenuItem::select_all(app, None)?,
                ],
            )?,
            #[cfg(target_os = "macos")]
            &Submenu::with_items(
                app,
                "View",
                true,
                &[&PredefinedMenuItem::fullscreen(app, None)?],
            )?,
            &window_menu,
            &help_menu,
        ],
    )
}

/// 启动单实例守卫在探测现有 `gui.sock` 后的动作决策。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GuiStartupProbeDecision {
    /// 运行中实例指纹一致（或旧版拒绝升级重启）：发 `OpenMainGui` 唤起后退出。
    WakeExistingAndExit,
    /// 旧实例已接受升级退出（`Ok` 或 EOF 断连）：短轮询等待 `gui.sock` 释放后继续启动。
    WaitSocketReleaseThenStartup,
}

/// 纯逻辑决策：根据 `Pong.binary_sha256` 与本进程启动指纹判断是否需要请求旧前台升级重启。
pub(crate) fn decide_gui_ping_needs_upgrade(
    running_sha: Option<&str>,
    current_sha: Option<&str>,
) -> bool {
    match (running_sha, current_sha) {
        (Some(r), Some(c)) => r != c,
        (None, Some(_)) => true,
        (_, None) => false,
    }
}

/// 纯逻辑决策：在向指纹不一致的旧前台发送 `ExitForUpgradeTakeover` 后决定接管或退让。
pub(crate) fn decide_gui_upgrade_takeover_action(
    restart_resp: Result<&ServiceResponse, &str>,
) -> GuiStartupProbeDecision {
    match restart_resp {
        Ok(ServiceResponse::Ok) | Err(_) => GuiStartupProbeDecision::WaitSocketReleaseThenStartup,
        Ok(ServiceResponse::Error { message }) if message == "active_session_busy" => {
            GuiStartupProbeDecision::WakeExistingAndExit
        }
        Ok(_) => GuiStartupProbeDecision::WakeExistingAndExit,
    }
}

fn wait_for_gui_socket_release(
    gui_sock: &std::path::Path,
    secret_path: &std::path::Path,
    max_wait: Duration,
) {
    let deadline = std::time::Instant::now() + max_wait;
    while std::time::Instant::now() < deadline {
        if !gui_sock.exists() {
            return;
        }
        if IpcClient::call(
            gui_sock,
            secret_path,
            ServiceRequest::Ping,
            Duration::from_millis(120),
        )
        .is_err()
            && !gui_sock.exists()
        {
            return;
        }
        thread::sleep(Duration::from_millis(40));
    }
}

/// 启动前探测 `gui.sock`：
/// - 若存在一致指纹实例或忙碌旧实例（或旧版不识别 `ExitForUpgradeTakeover`），唤起旧实例并返回 `true`（本进程退出）；
///   当 `controlled_panel_mode == true` 时仅下发 `ShowControlledPanel`，绝不误弹主窗口；
/// - 若旧实例指纹不一致且空闲退出，发送 `ExitForUpgradeTakeover` 令其静默退场（不再次 `open -n`），
///   等待 `gui.sock` 释放（最多约 1.5s）并返回 `false`（由本新版进程接管）。
pub(crate) fn handle_existing_gui_instance(
    gui_sock: &std::path::Path,
    secret_path: &std::path::Path,
    my_sha: Option<&str>,
    controlled_panel_mode: bool,
) -> bool {
    if !gui_sock.exists() {
        return false;
    }

    let ping_res = IpcClient::call(
        gui_sock,
        secret_path,
        ServiceRequest::Ping,
        Duration::from_millis(300),
    );
    let Ok(ping_resp) = ping_res else {
        return false;
    };

    let needs_upgrade = match ping_resp {
        ServiceResponse::Pong { binary_sha256, .. } => {
            decide_gui_ping_needs_upgrade(binary_sha256.as_deref(), my_sha)
        }
        _ => false,
    };

    let wake_req = if controlled_panel_mode {
        ServiceRequest::ShowControlledPanel
    } else {
        ServiceRequest::OpenMainGui
    };

    if !needs_upgrade {
        return matches!(
            IpcClient::call(gui_sock, secret_path, wake_req, Duration::from_millis(300),),
            Ok(ServiceResponse::Ok)
        );
    }

    let restart_res = IpcClient::call(
        gui_sock,
        secret_path,
        ServiceRequest::ExitForUpgradeTakeover,
        Duration::from_secs(2),
    );
    match decide_gui_upgrade_takeover_action(restart_res.as_ref().map_err(|e| e.as_str())) {
        GuiStartupProbeDecision::WaitSocketReleaseThenStartup => {
            wait_for_gui_socket_release(gui_sock, secret_path, Duration::from_millis(1500));
            false
        }
        GuiStartupProbeDecision::WakeExistingAndExit => matches!(
            IpcClient::call(gui_sock, secret_path, wake_req, Duration::from_millis(300),),
            Ok(ServiceResponse::Ok)
        ),
    }
}

/// 应用入口：构建 Tauri 应用、启动局域网发现与信令客户端、注册全部 IPC 命令，然后进入事件循环。
///
/// 本机被控端服务默认关闭，仅在用户手动开启「允许他人远程协助」并通过系统权限预检后启动。
fn main() {
    // 进程启动第一时间采样并固定自身 SHA-256 指纹与版本信息，防止运行中被热替换后错读磁盘新版。
    let my_sha = rc_ui::service_ipc::current_exe_sha256();
    let _ = rc_ui::updater_macos::resolve_current_app_version();
    let _ = commands::resolve_app_version_info();
    let controlled_panel_mode = std::env::args().any(|arg| arg == "--controlled-panel");

    rc_platform_macos::register_all();
    rc_ui::updater_macos::register_macos_update_hooks();

    // 单实例守护：若已有控制端 GUI 实例正在监听 `gui.sock`，先校验可执行文件指纹；
    // 一致或处于远控忙碌态时唤起旧窗口并退出，指纹过期且空闲时令旧实例退场并由本新版接管。
    let gui_sock = config_paths::gui_socket_path();
    let secret_path = config_paths::ipc_secret_path();
    if handle_existing_gui_instance(
        &gui_sock,
        &secret_path,
        my_sha.as_deref(),
        controlled_panel_mode,
    ) {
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
                let handle_opt = {
                    let mut host = st.host.lock().unwrap_or_else(|e| e.into_inner());
                    host.handle.take()
                };
                if let Some(mut handle) = handle_opt {
                    handle.stop_with_reason(rc_session::proto::ByeReason::SessionSwitching);
                }
            }));

            // 0) 检测是否已安装并运行 macOS 系统后台服务：若已退出过则先唤醒，并探测 agent.sock 进入代理模式。
            let mut detected_proxy = false;
            if config_paths::is_service_managed() {
                if !controlled_panel_mode {
                    service_manager::wake_services_on_launch();
                }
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
                let manual_stopped = config_paths::manual_stop_path().exists();
                detected_proxy = proxy_ok || !manual_stopped;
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

            // 0.5) 区分普通主窗口启动与代理模式 `--controlled-panel` 轻量状态浮窗启动：
            //      打包 Info.plist 设置了 LSUIElement=true，使同包内后台 `rc-host-agent` 与轻量浮窗均以 Accessory 隐身 Dock；
            //      仅正常打开主界面时升格为 Regular 并显示主窗口。
            let is_headless_controlled = controlled_panel_mode && detected_proxy;
            if is_headless_controlled {
                #[cfg(target_os = "macos")]
                {
                    app.set_activation_policy(tauri::ActivationPolicy::Accessory);
                }
                let st_ctrl = app.state::<AppState>();
                st_ctrl.set_controlled_panel_only(true);
                st_ctrl.set_main_hidden_to_tray(true);
                commands::rebind_gui_ipc(app.handle());
                let should_exit_immediately = matches!(
                    commands::call_agent_ipc(
                        ServiceRequest::GetSnapshot,
                        Duration::from_millis(250),
                    ),
                    Ok(ServiceResponse::Snapshot(ref snap)) if snap.active_controllers.is_empty()
                );
                if should_exit_immediately {
                    st_ctrl.mark_quitting();
                    commands::stop_gui_ipc(&st_ctrl);
                    app.handle().exit(0);
                    return Ok(());
                }
                let _ = window::ensure_controlled_window(app.handle());
            } else {
                #[cfg(target_os = "macos")]
                {
                    app.set_activation_policy(tauri::ActivationPolicy::Regular);
                }
                window::adapt_main_window_on_startup(app.handle());
                commands::show_and_focus_main_window(app.handle());
                commands::rebind_gui_ipc(app.handle());
            }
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

            // 4) 启动网络路由切换监测器：切网时在独立模式触发信令快重连与局域网刷新，并在全模式下触发活动会话快检与唤醒自动重连。
            let app_net = app.handle().clone();
            let net_monitor = rc_ui::network_monitor::NetworkMonitorHandle::spawn(move |_ev| {
                let st = app_net.state::<AppState>();
                if !st.is_service_proxy() {
                    let sig = st
                        .server
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .signal_client
                        .as_ref()
                        .cloned();
                    if let Some(client) = sig {
                        client.trigger_reconnect("network_route_changed");
                    }
                    if let Some(lan) = st.lan.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                        lan.clear_and_refresh();
                    }
                }
                {
                    let slot = st.session.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(active) = slot.as_ref().filter(|a| !a.disconnecting) {
                        active
                            .handle
                            .send(rc_ui::session_bridge::SessionCommand::ProbeNow);
                    }
                }
                st.wake_auto_reconnect();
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
                    let has_open_tools = ah.get_webview_window("terminal").is_some()
                        || ah.get_webview_window("transfer").is_some()
                        || ah.get_webview_window("portmap").is_some();
                    if has_open_tools {
                        // 仍有终端/文件传输/端口映射窗口在使用同一会话：降级回纯工具无头模式（摘除 Metal 图层、静音并暂停远端视频推流），不断开底层连接。
                        let (detach_lease, emitted_info) = {
                            let mut slot = st.session.lock().unwrap_or_else(|e| e.into_inner());
                            if let Some(active) = slot.as_mut() {
                                active.handle.send(
                                    rc_client_core::session_bridge::SessionCommand::SetAudioMuted {
                                        muted: true,
                                    },
                                );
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
                "controlled" => {
                    let ah = win.app_handle();
                    // 关闭或自动销毁「本机被控中」状态小窗绝不断开当前远控；
                    // 仅在主界面原本未打开（或已隐藏）且无其他辅助窗口时按模式收口 Dock / 轻量前台进程。
                    finalize_after_child_window_destroyed(ah, "controlled");
                }
                "main" => {
                    let st = win.app_handle().state::<AppState>();
                    let keep_bg = !st.is_quitting() && st.is_service_proxy();
                    if !keep_bg {
                        st.mark_quitting();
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
            window::set_controlled_panel_collapsed,
            commands::session::list_devices,
            commands::session::parse_connect_target,
            commands::session::open_session,
            commands::session_modes::set_session_relay_mode,
            commands::session_modes::set_session_connection_mode,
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
            commands::service_lifecycle::get_service_status,
            commands::service_lifecycle::install_system_service,
            commands::service_lifecycle::uninstall_system_service,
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
        ])
        .build(tauri::generate_context!())
        .expect("RabbitControl 主窗口启动失败");

    app.run(|app_handle, event| match event {
        RunEvent::ExitRequested { .. } => {
            let st = app_handle.state::<AppState>();
            st.mark_quitting();
            commands::stop_gui_ipc(&st);
        }
        #[cfg(target_os = "macos")]
        RunEvent::Reopen {
            has_visible_windows,
            ..
        } => {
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
            commands::stop_gui_ipc(&st);
            commands::shutdown_host_and_lan(app_handle);
            metal_attach::remove_status_bar();
        }
        _ => {}
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serialize_session_update_injects_client_supports_av1_on_display_config_without_overwriting()
    {
        let upd = SessionUpdate::DisplayConfig {
            width: 1920,
            height: 1080,
            fps: 60,
            native_width: 1920,
            native_height: 1080,
            max_fps: 120,
            presets: Vec::new(),
            codec: Some("hevc".to_string()),
            supported_codecs: vec!["av1".to_string(), "hevc".to_string(), "h264".to_string()],
            client_supports_hevc: true,
            advisory: rc_ui::display_ctrl::HighRefreshAdvisory::default(),
            display_width: 1920,
            display_height: 1080,
            display_hidpi: false,
        };

        let val_false = serialize_session_update_for_ui(&upd, false).expect("应成功序列化");
        assert_eq!(val_false["kind"], "display_config");
        assert_eq!(val_false["data"]["codec"], "hevc");
        assert_eq!(val_false["data"]["client_supports_hevc"], true);
        assert_eq!(val_false["data"]["client_supports_av1"], false);

        let val_true = serialize_session_update_for_ui(&upd, true).expect("应成功序列化");
        assert_eq!(val_true["data"]["client_supports_av1"], true);

        // 若上游未来已显式提供 `client_supports_av1`，不得覆盖原值。
        let mut upstream = serde_json::json!({
            "kind": "display_config",
            "data": {
                "codec": "hevc",
                "client_supports_av1": false
            }
        });
        inject_client_supports_av1_if_missing(&mut upstream, true);
        assert_eq!(upstream["data"]["client_supports_av1"], false);

        // 非 DisplayConfig 更新不注入该字段。
        let media = SessionUpdate::MediaState { paused: true };
        let media_val = serialize_session_update_for_ui(&media, true).expect("应成功序列化");
        assert!(media_val["data"].get("client_supports_av1").is_none());
    }

    #[test]
    fn main_window_close_action_proxy_mode_branches() {
        // 代理模式 + 无活跃会话/工具窗口 -> 直接优雅退出前台进程（移除 Dock，保留后台菜单栏）。
        for close_to_tray in [true, false] {
            assert_eq!(
                decide_main_window_close_action(MainWindowCloseContext {
                    is_macos: true,
                    is_quitting: false,
                    is_service_proxy: true,
                    close_to_tray,
                    has_active_session_or_tools: false,
                }),
                MainWindowCloseAction::QuitForeground
            );
        }

        // 代理模式 + 仍有活跃会话/工具窗口 -> 仅隐藏主窗口并保持 Regular Dock 图标。
        assert_eq!(
            decide_main_window_close_action(MainWindowCloseContext {
                is_macos: true,
                is_quitting: false,
                is_service_proxy: true,
                close_to_tray: true,
                has_active_session_or_tools: true,
            }),
            MainWindowCloseAction::HideOnlyKeepDock
        );
    }

    #[test]
    fn main_window_close_action_standalone_mode_branches() {
        // 独立模式 + close_to_tray=true + 无会话/工具窗口 -> 隐藏主窗口并切换 Accessory 隐藏 Dock。
        assert_eq!(
            decide_main_window_close_action(MainWindowCloseContext {
                is_macos: true,
                is_quitting: false,
                is_service_proxy: false,
                close_to_tray: true,
                has_active_session_or_tools: false,
            }),
            MainWindowCloseAction::HideAndAccessory
        );

        // 独立模式 + close_to_tray=true + 仍有会话/工具窗口 -> 仅隐藏主窗口、暂留 Dock。
        assert_eq!(
            decide_main_window_close_action(MainWindowCloseContext {
                is_macos: true,
                is_quitting: false,
                is_service_proxy: false,
                close_to_tray: true,
                has_active_session_or_tools: true,
            }),
            MainWindowCloseAction::HideOnlyKeepDock
        );

        // 独立模式 + close_to_tray=false -> 无论是否有会话，正常放行关闭。
        for has_active in [false, true] {
            assert_eq!(
                decide_main_window_close_action(MainWindowCloseContext {
                    is_macos: true,
                    is_quitting: false,
                    is_service_proxy: false,
                    close_to_tray: false,
                    has_active_session_or_tools: has_active,
                }),
                MainWindowCloseAction::NormalClose
            );
        }
    }

    #[test]
    fn main_window_close_action_respects_quitting_and_platform() {
        assert_eq!(
            decide_main_window_close_action(MainWindowCloseContext {
                is_macos: true,
                is_quitting: true,
                is_service_proxy: true,
                close_to_tray: true,
                has_active_session_or_tools: true,
            }),
            MainWindowCloseAction::NormalClose
        );
        assert_eq!(
            decide_main_window_close_action(MainWindowCloseContext {
                is_macos: false,
                is_quitting: false,
                is_service_proxy: false,
                close_to_tray: true,
                has_active_session_or_tools: false,
            }),
            MainWindowCloseAction::NormalClose
        );
    }

    #[test]
    fn child_window_destroyed_closes_out_only_when_last_and_main_hidden() {
        // 代理模式：仍有其他工具窗口时不退出；最后一个销毁且主窗口隐藏时退出前台。
        assert_eq!(
            decide_child_window_destroyed_action(ChildWindowDestroyedContext {
                is_macos: true,
                is_quitting: false,
                is_service_proxy: true,
                close_to_tray: true,
                main_hidden_to_tray: true,
                has_other_session_or_tool_windows: true,
            }),
            ChildWindowDestroyedAction::NoOp
        );
        assert_eq!(
            decide_child_window_destroyed_action(ChildWindowDestroyedContext {
                is_macos: true,
                is_quitting: false,
                is_service_proxy: true,
                close_to_tray: true,
                main_hidden_to_tray: true,
                has_other_session_or_tool_windows: false,
            }),
            ChildWindowDestroyedAction::QuitForeground
        );
        assert_eq!(
            decide_child_window_destroyed_action(ChildWindowDestroyedContext {
                is_macos: true,
                is_quitting: false,
                is_service_proxy: true,
                close_to_tray: true,
                main_hidden_to_tray: false,
                has_other_session_or_tool_windows: false,
            }),
            ChildWindowDestroyedAction::NoOp
        );

        // 独立模式：仍有其他工具窗口时保留 Regular；最后一个销毁且主窗口隐藏时切回 Accessory。
        assert_eq!(
            decide_child_window_destroyed_action(ChildWindowDestroyedContext {
                is_macos: true,
                is_quitting: false,
                is_service_proxy: false,
                close_to_tray: true,
                main_hidden_to_tray: true,
                has_other_session_or_tool_windows: true,
            }),
            ChildWindowDestroyedAction::NoOp
        );
        assert_eq!(
            decide_child_window_destroyed_action(ChildWindowDestroyedContext {
                is_macos: true,
                is_quitting: false,
                is_service_proxy: false,
                close_to_tray: true,
                main_hidden_to_tray: true,
                has_other_session_or_tool_windows: false,
            }),
            ChildWindowDestroyedAction::SwitchToAccessory
        );
        assert_eq!(
            decide_child_window_destroyed_action(ChildWindowDestroyedContext {
                is_macos: true,
                is_quitting: false,
                is_service_proxy: false,
                close_to_tray: true,
                main_hidden_to_tray: false,
                has_other_session_or_tool_windows: false,
            }),
            ChildWindowDestroyedAction::NoOp
        );
        assert_eq!(
            decide_child_window_destroyed_action(ChildWindowDestroyedContext {
                is_macos: true,
                is_quitting: false,
                is_service_proxy: false,
                close_to_tray: false,
                main_hidden_to_tray: true,
                has_other_session_or_tool_windows: false,
            }),
            ChildWindowDestroyedAction::NoOp
        );
        assert_eq!(
            decide_child_window_destroyed_action(ChildWindowDestroyedContext {
                is_macos: true,
                is_quitting: true,
                is_service_proxy: false,
                close_to_tray: true,
                main_hidden_to_tray: true,
                has_other_session_or_tool_windows: false,
            }),
            ChildWindowDestroyedAction::NoOp
        );
    }

    #[test]
    fn reopen_restores_regular_policy_and_main_window_when_hidden_or_minimized() {
        // 独立模式处于 Accessory（无可见窗口、主窗口隐藏）时 Reopen 必须恢复 Regular 并前置主窗口。
        assert_eq!(
            decide_reopen_action(ReopenContext {
                has_visible_windows: false,
                main_exists: true,
                main_visible: false,
                main_minimized: false,
                main_hidden_to_tray: true,
            }),
            ReopenAction::ShowAndFocusMainRegular
        );

        // 仍有会话窗口可见但主窗口被隐藏到托盘，点 Dock 图标触发 Reopen 时恢复主窗口。
        assert_eq!(
            decide_reopen_action(ReopenContext {
                has_visible_windows: true,
                main_exists: true,
                main_visible: false,
                main_minimized: false,
                main_hidden_to_tray: true,
            }),
            ReopenAction::ShowAndFocusMainRegular
        );

        // 主窗口最小化到 Dock 时 Reopen 恢复前置。
        assert_eq!(
            decide_reopen_action(ReopenContext {
                has_visible_windows: true,
                main_exists: true,
                main_visible: true,
                main_minimized: true,
                main_hidden_to_tray: false,
            }),
            ReopenAction::ShowAndFocusMainRegular
        );

        // 主窗口本身已可见且未最小化/隐藏时不打断当前聚焦窗口。
        assert_eq!(
            decide_reopen_action(ReopenContext {
                has_visible_windows: true,
                main_exists: true,
                main_visible: true,
                main_minimized: false,
                main_hidden_to_tray: false,
            }),
            ReopenAction::NoOp
        );
    }

    #[test]
    fn settings_window_keeps_dock_and_foreground_alive_until_last_child_destroyed() {
        // 场景 A（代理模式）：仅打开 `"settings"` 设置窗口时点主窗红叉 -> 隐藏主窗保 Dock，绝不强杀设置窗口；
        // 随后关闭 `"settings"`（无其他子窗/活跃会话）-> 收口退出前台进程。
        assert_eq!(
            decide_main_window_close_action(MainWindowCloseContext {
                is_macos: true,
                is_quitting: false,
                is_service_proxy: true,
                close_to_tray: true,
                has_active_session_or_tools: true,
            }),
            MainWindowCloseAction::HideOnlyKeepDock
        );
        assert_eq!(
            decide_child_window_destroyed_action(ChildWindowDestroyedContext {
                is_macos: true,
                is_quitting: false,
                is_service_proxy: true,
                close_to_tray: true,
                main_hidden_to_tray: true,
                has_other_session_or_tool_windows: false,
            }),
            ChildWindowDestroyedAction::QuitForeground
        );

        // 场景 B（独立模式 close_to_tray = true）：仅打开 `"settings"` 时点主窗红叉 -> 暂留 Regular Dock；
        // 关闭 `"settings"` 时若仍有活跃无头会话/其他工具窗 -> 不收口；最后一个收口时 -> 切回 Accessory。
        assert_eq!(
            decide_main_window_close_action(MainWindowCloseContext {
                is_macos: true,
                is_quitting: false,
                is_service_proxy: false,
                close_to_tray: true,
                has_active_session_or_tools: true,
            }),
            MainWindowCloseAction::HideOnlyKeepDock
        );
        assert_eq!(
            decide_child_window_destroyed_action(ChildWindowDestroyedContext {
                is_macos: true,
                is_quitting: false,
                is_service_proxy: false,
                close_to_tray: true,
                main_hidden_to_tray: true,
                has_other_session_or_tool_windows: true,
            }),
            ChildWindowDestroyedAction::NoOp
        );
        assert_eq!(
            decide_child_window_destroyed_action(ChildWindowDestroyedContext {
                is_macos: true,
                is_quitting: false,
                is_service_proxy: false,
                close_to_tray: true,
                main_hidden_to_tray: true,
                has_other_session_or_tool_windows: false,
            }),
            ChildWindowDestroyedAction::SwitchToAccessory
        );
    }

    #[test]
    fn gui_ping_and_takeover_decision_matrix() {
        assert!(!decide_gui_ping_needs_upgrade(
            Some("sha_same"),
            Some("sha_same")
        ));
        assert!(decide_gui_ping_needs_upgrade(
            Some("sha_old"),
            Some("sha_new")
        ));
        assert!(decide_gui_ping_needs_upgrade(None, Some("sha_new")));
        assert!(!decide_gui_ping_needs_upgrade(Some("sha_old"), None));
        assert!(!decide_gui_ping_needs_upgrade(None, None));

        assert_eq!(
            decide_gui_upgrade_takeover_action(Ok(&ServiceResponse::Ok)),
            GuiStartupProbeDecision::WaitSocketReleaseThenStartup
        );
        assert_eq!(
            decide_gui_upgrade_takeover_action(Err("eof")),
            GuiStartupProbeDecision::WaitSocketReleaseThenStartup
        );
        let busy_err = ServiceResponse::Error {
            message: "active_session_busy".to_string(),
        };
        assert_eq!(
            decide_gui_upgrade_takeover_action(Ok(&busy_err)),
            GuiStartupProbeDecision::WakeExistingAndExit
        );
        let legacy_err = ServiceResponse::Error {
            message: "unknown op".to_string(),
        };
        assert_eq!(
            decide_gui_upgrade_takeover_action(Ok(&legacy_err)),
            GuiStartupProbeDecision::WakeExistingAndExit
        );
    }

    #[cfg(unix)]
    #[test]
    fn handle_existing_gui_instance_upgrades_idle_and_wakes_same_or_busy() {
        use rc_ui::service_ipc::{read_or_create_ipc_secret, IpcServer, ServiceSessionType};
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let mut b = [0u8; 8];
        OsRng.fill_bytes(&mut b);
        let hex: String = b.iter().map(|v| format!("{v:02x}")).collect();
        let root = std::env::temp_dir().join(format!("rc-gui-guard-{hex}"));
        let run = root.join("run");
        std::fs::create_dir_all(&run).unwrap();
        let sock = run.join("gui.sock");
        let secret_path = run.join("ipc.secret");
        let secret = read_or_create_ipc_secret(&secret_path).unwrap();

        // 1) 同指纹：发送 OpenMainGui 并返回 true（新版退出）。
        let opened = Arc::new(AtomicUsize::new(0));
        let opened_flag = Arc::clone(&opened);
        let mut srv_same = IpcServer::bind(sock.clone(), secret.clone(), move |req| match req {
            ServiceRequest::Ping => ServiceResponse::Pong {
                pid: 1,
                session_type: ServiceSessionType::Standalone,
                binary_sha256: Some("sha_new".to_string()),
                app_version: Some("0.2.7".to_string()),
            },
            ServiceRequest::OpenMainGui => {
                opened_flag.fetch_add(1, Ordering::AcqRel);
                ServiceResponse::Ok
            }
            _ => ServiceResponse::Error {
                message: "unexpected".to_string(),
            },
        })
        .unwrap();
        assert!(handle_existing_gui_instance(
            &sock,
            &secret_path,
            Some("sha_new"),
            false
        ));
        assert_eq!(opened.load(Ordering::Acquire), 1);
        srv_same.stop();

        // 1.5) 同指纹但以 --controlled-panel 启动：只下发 ShowControlledPanel，绝不误发 OpenMainGui。
        let shown_ctrl = Arc::new(AtomicUsize::new(0));
        let shown_ctrl_flag = Arc::clone(&shown_ctrl);
        let opened_ctrl = Arc::new(AtomicUsize::new(0));
        let opened_ctrl_flag = Arc::clone(&opened_ctrl);
        let mut srv_ctrl = IpcServer::bind(sock.clone(), secret.clone(), move |req| match req {
            ServiceRequest::Ping => ServiceResponse::Pong {
                pid: 10,
                session_type: ServiceSessionType::Standalone,
                binary_sha256: Some("sha_new".to_string()),
                app_version: Some("0.2.7".to_string()),
            },
            ServiceRequest::ShowControlledPanel => {
                shown_ctrl_flag.fetch_add(1, Ordering::AcqRel);
                ServiceResponse::Ok
            }
            ServiceRequest::OpenMainGui => {
                opened_ctrl_flag.fetch_add(1, Ordering::AcqRel);
                ServiceResponse::Ok
            }
            _ => ServiceResponse::Error {
                message: "unexpected".to_string(),
            },
        })
        .unwrap();
        assert!(handle_existing_gui_instance(
            &sock,
            &secret_path,
            Some("sha_new"),
            true
        ));
        assert_eq!(shown_ctrl.load(Ordering::Acquire), 1);
        assert_eq!(opened_ctrl.load(Ordering::Acquire), 0);
        srv_ctrl.stop();

        // 2) 指纹不一致且旧实例忙碌：发送 ExitForUpgradeTakeover 被 active_session_busy 拒绝后，转而发 OpenMainGui 唤起并退出。
        let opened2 = Arc::new(AtomicUsize::new(0));
        let opened2_flag = Arc::clone(&opened2);
        let restart_busy_hits = Arc::new(AtomicUsize::new(0));
        let busy_flag = Arc::clone(&restart_busy_hits);
        let mut srv_busy = IpcServer::bind(sock.clone(), secret.clone(), move |req| match req {
            ServiceRequest::Ping => ServiceResponse::Pong {
                pid: 2,
                session_type: ServiceSessionType::Standalone,
                binary_sha256: Some("sha_old".to_string()),
                app_version: Some("0.2.6".to_string()),
            },
            ServiceRequest::ExitForUpgradeTakeover => {
                busy_flag.fetch_add(1, Ordering::AcqRel);
                ServiceResponse::Error {
                    message: "active_session_busy".to_string(),
                }
            }
            ServiceRequest::OpenMainGui => {
                opened2_flag.fetch_add(1, Ordering::AcqRel);
                ServiceResponse::Ok
            }
            _ => ServiceResponse::Error {
                message: "unexpected".to_string(),
            },
        })
        .unwrap();
        assert!(handle_existing_gui_instance(
            &sock,
            &secret_path,
            Some("sha_new"),
            false
        ));
        assert_eq!(restart_busy_hits.load(Ordering::Acquire), 1);
        assert_eq!(opened2.load(Ordering::Acquire), 1);
        srv_busy.stop();

        // 3) 旧版本 GUI（binary_sha256: None 且拒绝 ExitForUpgradeTakeover）：回退 OpenMainGui 并退出。
        let opened3 = Arc::new(AtomicUsize::new(0));
        let opened3_flag = Arc::clone(&opened3);
        let mut srv_legacy = IpcServer::bind(sock.clone(), secret.clone(), move |req| match req {
            ServiceRequest::Ping => ServiceResponse::Pong {
                pid: 3,
                session_type: ServiceSessionType::Standalone,
                binary_sha256: None,
                app_version: None,
            },
            ServiceRequest::ExitForUpgradeTakeover => ServiceResponse::Error {
                message: "gui.sock 仅支持 Ping 与 OpenMainGui".to_string(),
            },
            ServiceRequest::OpenMainGui => {
                opened3_flag.fetch_add(1, Ordering::AcqRel);
                ServiceResponse::Ok
            }
            _ => ServiceResponse::Error {
                message: "unexpected".to_string(),
            },
        })
        .unwrap();
        assert!(handle_existing_gui_instance(
            &sock,
            &secret_path,
            Some("sha_new"),
            false
        ));
        assert_eq!(opened3.load(Ordering::Acquire), 1);
        srv_legacy.stop();

        // 4) 指纹不一致且旧实例空闲退出：必须发送 ExitForUpgradeTakeover（而非 RestartForUpgrade），等待 gui.sock 释放后返回 false（由新版接管启动）。
        let stop_trigger = Arc::new(AtomicBool::new(false));
        let stop_trigger_srv = Arc::clone(&stop_trigger);
        let takeover_hits = Arc::new(AtomicUsize::new(0));
        let takeover_hits_srv = Arc::clone(&takeover_hits);
        let restart_relaunch_hits = Arc::new(AtomicUsize::new(0));
        let restart_relaunch_hits_srv = Arc::clone(&restart_relaunch_hits);
        let srv_idle = Arc::new(std::sync::Mutex::new(Some(
            IpcServer::bind(sock.clone(), secret, move |req| match req {
                ServiceRequest::Ping => ServiceResponse::Pong {
                    pid: 4,
                    session_type: ServiceSessionType::Standalone,
                    binary_sha256: Some("sha_old".to_string()),
                    app_version: Some("0.2.6".to_string()),
                },
                ServiceRequest::ExitForUpgradeTakeover => {
                    takeover_hits_srv.fetch_add(1, Ordering::AcqRel);
                    stop_trigger_srv.store(true, Ordering::Release);
                    ServiceResponse::Ok
                }
                ServiceRequest::RestartForUpgrade => {
                    restart_relaunch_hits_srv.fetch_add(1, Ordering::AcqRel);
                    ServiceResponse::Error {
                        message: "takeover must not request relaunch".to_string(),
                    }
                }
                _ => ServiceResponse::Ok,
            })
            .unwrap(),
        )));
        let srv_idle_bg = Arc::clone(&srv_idle);
        let stop_trigger_bg = Arc::clone(&stop_trigger);
        let bg = thread::spawn(move || {
            for _ in 0..100 {
                if stop_trigger_bg.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(30));
                    if let Some(mut s) = srv_idle_bg.lock().unwrap().take() {
                        s.stop();
                    }
                    break;
                }
                thread::sleep(Duration::from_millis(10));
            }
        });
        assert!(!handle_existing_gui_instance(
            &sock,
            &secret_path,
            Some("sha_new"),
            false
        ));
        assert_eq!(takeover_hits.load(Ordering::Acquire), 1);
        assert_eq!(restart_relaunch_hits.load(Ordering::Acquire), 0);
        assert!(!sock.exists());
        bg.join().unwrap();

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn ipc_commands_are_permitted_in_acl_manifest() {
        let main_src = include_str!("main.rs");
        let marker = "tauri::generate_handler![";
        let start = main_src
            .find(marker)
            .expect("main.rs must contain tauri::generate_handler![")
            + marker.len();
        let end = main_src[start..]
            .find("])")
            .expect("generate_handler! must be closed");
        let registered: Vec<String> = main_src[start..start + end]
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with("//"))
            .map(|line| {
                line.trim_end_matches(',')
                    .rsplit("::")
                    .next()
                    .unwrap()
                    .to_string()
            })
            .collect();
        assert!(
            registered.iter().any(|c| c == "restart_app_for_update"),
            "restart_app_for_update must be registered in generate_handler!"
        );

        let default_toml = include_str!("../permissions/default.toml");
        let mut perm_allowed = std::collections::BTreeSet::new();
        let mut in_allow = false;
        for line in default_toml.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with("commands.allow") {
                in_allow = true;
            }
            if in_allow {
                let mut rest = trimmed;
                while let Some(q1) = rest.find('"') {
                    let after = &rest[q1 + 1..];
                    if let Some(q2) = after.find('"') {
                        perm_allowed.insert(after[..q2].to_string());
                        rest = &after[q2 + 1..];
                    } else {
                        break;
                    }
                }
                if trimmed.contains(']') {
                    in_allow = false;
                }
            }
        }

        let acl_json: serde_json::Value =
            serde_json::from_str(include_str!("../gen/schemas/acl-manifests.json"))
                .expect("acl-manifests.json must be valid JSON");
        let mut acl_allowed = std::collections::BTreeSet::new();
        if let Some(perms) = acl_json["__app-acl__"]["permissions"].as_object() {
            for perm in perms.values() {
                if let Some(arr) = perm["commands"]["allow"].as_array() {
                    for cmd in arr {
                        if let Some(s) = cmd.as_str() {
                            acl_allowed.insert(s.to_string());
                        }
                    }
                }
            }
        }

        let missing_perm: Vec<&str> = registered
            .iter()
            .filter(|cmd| !perm_allowed.contains(cmd.as_str()))
            .map(String::as_str)
            .collect();
        assert!(
            missing_perm.is_empty(),
            "commands missing from permissions/default.toml: {missing_perm:?}"
        );

        let missing_acl: Vec<&str> = registered
            .iter()
            .filter(|cmd| !acl_allowed.contains(cmd.as_str()))
            .map(String::as_str)
            .collect();
        assert!(
            missing_acl.is_empty(),
            "commands missing from gen/schemas/acl-manifests.json: {missing_acl:?}"
        );
    }

    #[test]
    fn proxy_controlled_window_action_closes_orphaned_window_after_quick_disconnect() {
        assert_eq!(
            decide_proxy_controlled_window_action(true, false, true, false, false),
            ControlledWindowAction::EnsureOpen
        );
        assert_eq!(
            decide_proxy_controlled_window_action(false, true, true, false, true),
            ControlledWindowAction::Close { emit_empty: false }
        );
        // 前台 GUI 已打开（controlled_panel_only == false），两次 GetSnapshot 轮询之间控制端闪连闪断：
        // gui.sock 的 ShowControlledPanel 已创建了 "controlled" 窗，即使 prev_empty 与 cur_empty 同为 true，
        // 也必须检测到 has_controlled_window == true 并关闭残留窗口。
        assert_eq!(
            decide_proxy_controlled_window_action(true, true, false, false, true),
            ControlledWindowAction::Close { emit_empty: true }
        );
        assert_eq!(
            decide_proxy_controlled_window_action(true, true, false, true, false),
            ControlledWindowAction::Close { emit_empty: true }
        );
        assert_eq!(
            decide_proxy_controlled_window_action(true, true, false, false, false),
            ControlledWindowAction::None
        );
    }

    #[test]
    fn standalone_poller_resets_non_empty_controllers_when_host_stopped_in_same_tick() {
        let sample = rc_client_core::host_bridge::ActiveControllerSession {
            session_id: "sess-race".to_string(),
            controller_device_id: "604928235".to_string(),
            controller_device_name: "MacBook Pro".to_string(),
            controller_os: "macos".to_string(),
            is_owner: true,
            mode: "remote_control".to_string(),
            connected_at_ms: 1_760_000_000_000,
        };
        assert_eq!(
            reconcile_standalone_controllers_on_tick(true, true, Some(vec![sample.clone()])),
            Some(Vec::new())
        );
        assert_eq!(
            reconcile_standalone_controllers_on_tick(false, true, Some(vec![sample.clone()])),
            Some(Vec::new())
        );
        assert_eq!(
            reconcile_standalone_controllers_on_tick(false, true, None),
            Some(Vec::new())
        );
        assert_eq!(
            reconcile_standalone_controllers_on_tick(true, true, None),
            None
        );
        assert_eq!(
            reconcile_standalone_controllers_on_tick(true, false, Some(vec![sample])),
            Some(vec![rc_client_core::host_bridge::ActiveControllerSession {
                session_id: "sess-race".to_string(),
                controller_device_id: "604928235".to_string(),
                controller_device_name: "MacBook Pro".to_string(),
                controller_os: "macos".to_string(),
                is_owner: true,
                mode: "remote_control".to_string(),
                connected_at_ms: 1_760_000_000_000,
            }])
        );
    }

    #[test]
    fn controlled_css_panel_disables_flex_shrink_and_js_avoids_inner_html() {
        let css = include_str!("../ui/assets/css/pages/controlled.css");
        let panel_start = css
            .find(".ctrl-panel {")
            .expect("controlled.css must define .ctrl-panel");
        let panel_end = css[panel_start..]
            .find('}')
            .expect(".ctrl-panel rule must be closed");
        let panel_rule = &css[panel_start..panel_start + panel_end];
        assert!(
            panel_rule.contains("flex-shrink: 0;"),
            ".ctrl-panel must specify `flex-shrink: 0;` so it does not shrink to .ctrl-shell height"
        );

        let js = include_str!("../ui/assets/js/controlled.js");
        assert!(!js.contains(".innerHTML"));
        assert!(!js.contains(".insertAdjacentHTML"));
    }

    #[test]
    fn preempted_and_busy_controlled_forbid_auto_reconnect_and_map_control_state_event() {
        let (rec, reason, ui) =
            resolve_ended_terminal_outcome("ByeReceived(Preempted)", true, true, true, false, None);
        assert!(!rec, "preempted 必须严格禁止自动重连");
        assert_eq!(reason, "当前连接已被其他设备接管");
        assert_eq!(ui.expect("preempted ui error").code, CODE_SESSION_PREEMPTED);

        let (busy_rec, _, busy_ui) =
            resolve_ended_terminal_outcome("HostBusyControlled", true, true, false, true, None);
        assert!(!busy_rec, "busy_controlled 必须严格禁止自动重连");
        assert_eq!(
            busy_ui.expect("busy ui error").code,
            CODE_SIGNAL_TARGET_IN_SESSION
        );

        let ev = map_control_state_event(
            "604928235".to_string(),
            vec![rc_ui::signal_client::ActiveControllerSummary {
                session_id: "s-1".to_string(),
                controller_device_id: "111222333".to_string(),
                controller_device_name: "Test Mac".to_string(),
                controller_os: "macos".to_string(),
                is_owner: true,
                mode: "remote_control".to_string(),
                connected_at_ms: 1234,
            }],
        );
        let ev_json = serde_json::to_value(&ev).unwrap();
        assert_eq!(ev_json["deviceId"], "604928235");
        assert_eq!(ev_json["activeControllers"][0]["sessionId"], "s-1");
    }
}
