use std::thread;
use std::time::Duration;

use rc_ui::config_paths;
use rc_ui::host_bridge::HostUpdate;
use rc_ui::server_config::{self, ServerStatusSnapshot};
use rc_ui::service_ipc::{AgentSnapshot, ServiceRequest, ServiceResponse};
use rc_ui::session_bridge::SessionUpdate;
use tauri::{AppHandle, Emitter, Manager};

use crate::commands;
use crate::state::AppState;

/// 独立模式下同一轮询 tick 内收到 `HostUpdate::Stopped` 时，强制将本 tick 控制端列表收敛为空。
pub(crate) fn reconcile_standalone_controllers_on_tick(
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

pub(crate) fn map_control_state_event(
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

pub(crate) fn resolve_disconnect_terminal_info(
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

pub(crate) const CODE_SIGNAL_TARGET_IN_SESSION: &str =
    rc_ui::ui_error::codes::SIGNAL_TARGET_IN_SESSION;
pub(crate) const CODE_SESSION_PREEMPTED: &str = rc_ui::ui_error::codes::SESSION_PREEMPTED;

pub(crate) fn resolve_ended_terminal_outcome(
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
) -> bool {
    let mut agent_reachable = false;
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
        agent_reachable = true;
        let cur = *cur;
        let prev = prev_agent.as_ref();
        if prev.is_none_or(|p| p.enabled != cur.enabled) {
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
                .is_none_or(|old| old.generation != new_ap.generation);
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
        let controllers_changed = prev.map_or(!cur.active_controllers.is_empty(), |p| {
            p.active_controllers != cur.active_controllers
        });
        if controllers_changed {
            let _ = app.emit("host://controllers-changed", &cur.active_controllers);
        }
        *prev_agent = Some(cur);
    }

    if let Ok(ServiceResponse::ServerStatus(srv)) =
        commands::call_agent_ipc(ServiceRequest::GetServerStatus, Duration::from_millis(350))
    {
        agent_reachable = true;
        let raw = *srv;
        let changed = prev_server.as_ref().is_none_or(|prev| {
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

    if let Ok(ServiceResponse::PowerEvents(batch)) =
        commands::call_agent_ipc(ServiceRequest::DrainPowerEvents, Duration::from_millis(350))
    {
        for dev_ev in batch.device_events {
            let _ = app.emit("device://power-changed", &dev_ev);
        }
        for st_ev in batch.status_events {
            let _ = app.emit("power://status", &st_ev);
        }
    }

    agent_reachable
}

/// 查询当前进程已注册平台是否具备 AV1 硬件解码能力（M3/M4 为 `true`，M1/M2 为 `false`）。
///
/// 按 `default_hardware_caps_revision()` 做无锁原子缓存（绝不使用 `OnceLock` 永久钉死，
/// 也不在 20ms 轮询热路径反复获取 `RwLock` 与深拷贝 `HardwareCapsCacheEntry`），
/// 强制重检递增 revision 后即时刷新。
pub(crate) fn local_client_supports_hardware_av1_decode() -> bool {
    use std::sync::atomic::{AtomicU64, Ordering};

    // 单原子字打包 `((rev.wrapping_add(1)) << 1) | supported`，`0` 为未初始化哨兵，零撕裂读。
    static CACHED_AV1: AtomicU64 = AtomicU64::new(0);

    let rev = rc_client_core::codec_selector::default_hardware_caps_revision();
    let tag = rev.wrapping_add(1) << 1;
    let packed = CACHED_AV1.load(Ordering::Acquire);
    if packed != 0 && (packed & !1u64) == tag {
        return (packed & 1u64) != 0;
    }
    let supported = rc_client_core::codec_selector::cached_or_platform_decode_caps(true)
        .iter()
        .any(|c| c.codec == rc_encode::Codec::Av1 && c.hardware);
    CACHED_AV1.store(tag | u64::from(supported), Ordering::Release);
    supported
}

/// 将 `SessionUpdate` 序列化为发往前端 `"session://update"` 的 JSON 载荷。
///
/// 对 `SessionUpdate::DisplayConfig` 在上游未显式携带 `client_supports_av1` 时注入本机硬件 AV1
/// 解码能力（不覆盖上游未来新增的同名字段），确保 M1/M2 与 M3/M4 严格按本机硬解能力 fail-closed 门控 AV1 菜单项。
pub(crate) fn serialize_session_update_for_ui(
    upd: &SessionUpdate,
    client_supports_av1: bool,
) -> Option<serde_json::Value> {
    let mut val = serde_json::to_value(upd).ok()?;
    if matches!(upd, SessionUpdate::DisplayConfig { .. }) {
        inject_client_supports_av1_if_missing(&mut val, client_supports_av1);
    }
    Some(val)
}

pub(crate) fn inject_client_supports_av1_if_missing(
    val: &mut serde_json::Value,
    client_supports_av1: bool,
) {
    if let Some(data) = val
        .get_mut("data")
        .and_then(serde_json::Value::as_object_mut)
    {
        data.entry("client_supports_av1".to_string())
            .or_insert(serde_json::Value::Bool(client_supports_av1));
    }
}

/// 代理模式后台「整体退出」兜底看门狗：
/// 仅在进入代理态并确认过一次「`agent.sock` 在线且无 `manual-stop`」的稳定基线后才进入武装状态，
/// 防止刚重开应用、正在删 `manual-stop` 唤醒后台的瞬间误杀；武装后若连续 2 个 tick 检测到
/// `agent.sock` 断开且 `manual-stop` 存在，则判定后台已整体退出（即便 `gui.sock` 通知漏发）并触发前台干净退出。
#[derive(Debug, Default)]
pub(crate) struct ProxyQuitWatchdog {
    armed: bool,
    consecutive_stopped_ticks: u8,
}

impl ProxyQuitWatchdog {
    pub(crate) fn reset(&mut self) {
        self.armed = false;
        self.consecutive_stopped_ticks = 0;
    }

    pub(crate) fn observe(&mut self, agent_reachable: bool, manual_stop_exists: bool) -> bool {
        if agent_reachable && !manual_stop_exists {
            self.armed = true;
            self.consecutive_stopped_ticks = 0;
            return false;
        }
        if !self.armed {
            self.consecutive_stopped_ticks = 0;
            return false;
        }
        if !agent_reachable && manual_stop_exists {
            self.consecutive_stopped_ticks = self.consecutive_stopped_ticks.saturating_add(1);
            return self.consecutive_stopped_ticks >= 2;
        }
        self.consecutive_stopped_ticks = 0;
        false
    }
}

/// 启动独立的低频系统状态同步线程（与 `rc-ui-poller` 彻底解耦）：
/// 每 500ms 执行代理状态 UDS 同步、打开权限检查信号、独立菜单栏图标刷新及无锁输入门禁镜像刷新，
/// 避免最多 4×350ms 的 UDS IPC 超时或 TCC 探针拖卡 20ms 音视频/键鼠前端事件泵。
pub(crate) fn start_status_sync_worker(app: AppHandle) {
    let _ = thread::Builder::new()
        .name("rc-ui-status-sync".to_string())
        .spawn(move || {
            let mut sync_tick: u64 = 0;
            let mut prev_proxy_agent: Option<AgentSnapshot> = None;
            let mut prev_proxy_server: Option<ServerStatusSnapshot> = None;
            let mut quit_watchdog = ProxyQuitWatchdog::default();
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
                    let agent_reachable = sync_proxy_state_and_emit(
                        &app,
                        &mut prev_proxy_agent,
                        &mut prev_proxy_server,
                    );
                    let manual_stop_exists = config_paths::manual_stop_path().exists();
                    if !st.is_quitting()
                        && quit_watchdog.observe(agent_reachable, manual_stop_exists)
                    {
                        eprintln!(
                            "[rc-ui] 检测到后台 agent.sock 断开且 manual-stop 已出现，触发前台兜底干净退出"
                        );
                        commands::quit_frontend_for_background_quit_all(&app);
                    }
                } else {
                    prev_proxy_agent = None;
                    prev_proxy_server = None;
                    quit_watchdog.reset();
                    if sync_tick.is_multiple_of(2) {
                        commands::sync_standalone_status_bar(&st);
                    }
                }
            }
        });
}
