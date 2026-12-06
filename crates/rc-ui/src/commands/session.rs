//! 远控会话生命周期、打开会话与会话摘除 IPC 命令。

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rc_tools::PortMapRuleSnapshot;
use rc_ui::app_prefs::{self, AppPrefs, ConnectionMode};
use rc_ui::metal_attach::{self, Frame};
use rc_ui::model::{self};
use rc_ui::session_bridge::{SessionCommand, SessionHandle, SessionUpdate, UiSessionConfig};
use tauri::{AppHandle, Emitter, Manager, State};

use crate::state::{
    self, ActiveSession, ActiveSessionInfo, ActiveSessionMeta, AppState, DeviceEntry,
};
use crate::window;

use super::error::{
    resolve_target_in_session_failure_action, session_ended_user_cancelled,
    session_ended_with_error, TargetInSessionFailureAction, UiCommandError,
    CODE_SIGNAL_TARGET_IN_SESSION,
};
use super::host::local_controller_identity;
use super::service_lifecycle::show_and_focus_main_window;
use super::session_controls::{stop_shortcut_tap_runtime, sync_shortcut_tap_runtime};
use super::session_routing::{
    can_reuse_headless_session, effective_target_for_mode, is_same_session_target,
    prepare_session_security, resolve_connection_mode_for_target, resolve_endpoint_and_grant,
    resolve_session_target_meta,
};

/// `open_session` 默认请求宽度（0 表示采用被控端当前分辨率）。
pub(super) const DEFAULT_SESSION_WIDTH: u32 = 0;

/// `open_session` 默认请求高度（0 表示采用被控端当前分辨率）。
pub(super) const DEFAULT_SESSION_HEIGHT: u32 = 0;

/// `open_session` 默认优先硬件后端。
fn default_prefer_hardware() -> bool {
    true
}

/// `open_session` 默认开启剪贴板与音频。
pub(super) fn default_true() -> bool {
    true
}

/// 前端发起远控会话的请求负载。
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenSessionRequest {
    /// 对端地址（M2 直连格式 `ip:port`，如 `"127.0.0.1:9901"`，或 9 位设备码）。
    pub target: String,
    /// 可选访问密码（对端被控端启用密码鉴权时传入）。
    #[serde(default)]
    pub password: Option<String>,
    /// 观看模式（`true` 时只读不注入输入，T21 U9）。
    #[serde(default)]
    pub watch_only: bool,
    /// 请求宽度（像素；未传时使用默认占位，实际以 Welcome 裁定为准）。
    #[serde(default)]
    pub width: Option<u32>,
    /// 请求高度（像素；未传时使用默认占位，实际以 Welcome 裁定为准）。
    #[serde(default)]
    pub height: Option<u32>,
    /// 请求帧率（fps；未传时从持久化的 `AppPrefs.fps` 读取）。
    #[serde(default)]
    pub fps: Option<u32>,
    /// 请求码率（bps；未传时从持久化的 `AppPrefs.bitrate_bps` 读取）。
    #[serde(default)]
    pub bitrate_bps: Option<u32>,
    /// 优先硬件后端（VT 解码 + Metal 呈现）。
    #[serde(default = "default_prefer_hardware")]
    pub prefer_hardware: bool,
    /// 是否启用双向剪贴板同步（默认 `true`）。
    #[serde(default = "default_true")]
    pub clipboard_enabled: bool,
    /// 是否启用远端音频流（默认 `true`）。
    #[serde(default = "default_true")]
    pub audio_enabled: bool,
    /// 对端设备名称（用于 S1 窗标题、主窗控制状态与壁纸快照归档）。
    #[serde(default)]
    pub device_name: Option<String>,
    /// 是否强制通过 TCP 中继连接（忽略 P2P 直连）。
    #[serde(default)]
    pub force_relay: bool,
    /// 连接路由模式（`"auto"` / `"p2p_only"` / `"tcp_relay"`；未传时读取持久化偏好）。
    #[serde(default)]
    pub connection_mode: Option<String>,
    /// 后台静默工具会话模式（`true` 时仅建立底层传输会话，不弹出 S1 远程桌面窗口，供 W2/W3/W4 工具按需静默建连）。
    #[serde(default)]
    pub headless: bool,
    /// 本次会话是否开启端到端 mTLS 加密握手（未传时读取 `AppPrefs.default_encrypt_connection`）。
    #[serde(default)]
    pub encrypt_connection: Option<bool>,
    /// 是否显式接管正在控制目标设备的同账号其他控制端会话（默认 `false`）。
    #[serde(default)]
    pub takeover: bool,
}

/// 安全回收旧会话：若持有待挂载/已挂载的 `CAMetalLayer` 租约，先在主线程 `detach_layer`
/// （期间由 [`rc_ui::session_bridge::LayerLease`] 保活底层 `MetalRenderer`，即使会话线程已
/// 退出或 `"session"` 窗口已销毁也不会 UAF），再在后台短线程 drop `lease` 与 `SessionHandle`
/// （避免主线程阻塞等待 QUIC `Bye` / `join`）。
pub(crate) fn teardown_session(app: &AppHandle, mut old: ActiveSession) {
    stop_shortcut_tap_runtime(&app.state::<AppState>());
    if let Some(lease) = old.layer_state.take_lease() {
        let _ = app.run_on_main_thread(move || {
            metal_attach::detach_leased_layer(&lease);
            std::thread::spawn(move || {
                drop(lease);
                drop(old);
            });
        });
    } else {
        std::thread::spawn(move || drop(old));
    }
}

fn detach_and_abort_arc(handle: Arc<SessionHandle>, max_wait: Duration) {
    match Arc::try_unwrap(handle) {
        Ok(h) => h.detach_and_abort(max_wait),
        Err(mut arc_h) => {
            arc_h.send(SessionCommand::Disconnect);
            let deadline = Instant::now() + max_wait;
            while Instant::now() < deadline {
                match Arc::try_unwrap(arc_h) {
                    Ok(h) => {
                        let rem = deadline.saturating_duration_since(Instant::now());
                        h.detach_and_abort(rem);
                        return;
                    }
                    Err(still) => {
                        arc_h = still;
                        std::thread::sleep(Duration::from_millis(2));
                    }
                }
            }
            match Arc::try_unwrap(arc_h) {
                Ok(h) => h.detach_and_abort(Duration::ZERO),
                Err(still) => {
                    let _ = std::thread::Builder::new()
                        .name("rc-session-drop".to_string())
                        .spawn(move || drop(still));
                }
            }
        }
    }
}

/// 同步等待旧会话发完 `Bye(Normal)` / 断开并摘除 Metal 图层（有界超时 300ms），
/// 避免在切换传输模式或加密模式时旧连接尚未退场就向服务端申请新中继凭据，同时绝不阻塞新连接启动。
pub(super) async fn teardown_session_and_wait(app: &AppHandle, mut old: ActiveSession) {
    stop_shortcut_tap_runtime(&app.state::<AppState>());
    let app_bg = app.clone();
    let _ = tauri::async_runtime::spawn_blocking(move || {
        if let Some(lease) = old.layer_state.take_lease() {
            let (tx, rx) = std::sync::mpsc::sync_channel(1);
            let scheduled = app_bg.run_on_main_thread(move || {
                metal_attach::detach_leased_layer(&lease);
                let _ = tx.send(lease);
            });
            let returned_lease = if scheduled.is_ok() {
                rx.recv_timeout(Duration::from_millis(500)).ok()
            } else {
                None
            };
            drop(returned_lease);
        }
        detach_and_abort_arc(old.handle, Duration::from_millis(300));
    })
    .await;
}

/// 同步有界等待旧会话发完 QUIC `Bye(Normal)`（用于 `Cmd+Q` / 托盘退出前冲刷，不阻塞主线程死锁，LIFE-P1-2）。
pub(crate) fn teardown_session_blocking(
    app: &AppHandle,
    mut old: ActiveSession,
    max_wait: Duration,
) {
    stop_shortcut_tap_runtime(&app.state::<AppState>());
    if let Some(lease) = old.layer_state.take_lease() {
        let _ = app.run_on_main_thread(move || {
            metal_attach::detach_leased_layer(&lease);
            drop(lease);
        });
    }
    detach_and_abort_arc(old.handle, max_wait);
}

fn disconnect_active_session_inner(
    app: &AppHandle,
    lock_override: Option<bool>,
    sync_wait: Option<Duration>,
) -> u64 {
    let (old, should_lock, new_epoch) = {
        let state = app.state::<AppState>();
        let lock_pref = state
            .prefs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .lock_on_exit;
        let should_lock = lock_override.unwrap_or(lock_pref);
        let mut slot = state.session.lock().unwrap_or_else(|e| e.into_inner());
        // H9：递增会话打开代次，使任何在途的 `open_session` / 自动重连任务醒来后自动作废。
        let new_epoch = state.session_open_epoch.fetch_add(1, Ordering::AcqRel) + 1;
        state.connecting_epoch.store(0, Ordering::Release);
        state.clear_active_input();
        state.clear_terminal_error();
        cancel_auto_reconnect(&state);
        state::clear_session_snapshot_locked(&state.last_session_update);
        *state.host_version.lock().unwrap_or_else(|e| e.into_inner()) = None;
        (slot.take(), should_lock, new_epoch)
    };
    if let Some(session) = old {
        if should_lock && !session.watch_only {
            session.handle.request_lock_on_disconnect();
        }
        let _ = session.handle.tools().detach_all_terminals();
        let _ = app.emit("portmap://update", &Vec::<PortMapRuleSnapshot>::new());
        let _ = app.emit(
            "session://update",
            &session_ended_user_cancelled("已主动断开远控会话"),
        );
        if let Some(wait) = sync_wait {
            teardown_session_blocking(app, session, wait);
        } else {
            teardown_session(app, session);
        }
    }
    let state = app.state::<AppState>();
    state.window_mode.clear_session_runtime();
    state.dock_proxies.set_remote_device_name(None);
    state.dock_proxies.set_reconnecting(false, 0, 0);
    state.dock_proxies.set_host_screen_locked(false);
    if state.dock_proxies.shutdown_all_silent() {
        let _ = app.emit("window-mode://active-apps", &Vec::<String>::new());
    }
    let wm_snap = state.window_mode.snapshot_incremental(&state.dock_proxies);
    let _ = app.emit("window-mode://state", &wm_snap);
    stop_shortcut_tap_runtime(&state);
    let _ = app.emit("session://active-state", &ActiveSessionInfo::inactive());
    new_epoch
}

/// 断开并回收当前活动会话；可按需覆写或在未传入时读取 `prefs.lock_on_exit` 在断线前发送锁屏指令。
/// 返回递增后的 `session_open_epoch`。
pub(crate) fn disconnect_active_session_with_lock(
    app: &AppHandle,
    lock_override: Option<bool>,
) -> u64 {
    disconnect_active_session_inner(app, lock_override, None)
}

/// 断开并以有界超时同步等待 QUIC `Bye` 发出（供 `Cmd+Q` / 托盘退出前收口使用，LIFE-P1-2）。
pub(crate) fn disconnect_active_session_blocking(app: &AppHandle, max_wait: Duration) {
    let _ = disconnect_active_session_inner(app, None, Some(max_wait));
}

/// 断开并回收当前活动会话（供 S1 窗口关闭事件兜底调用，T21 U10 + U-H2 + H9）。
pub(crate) fn disconnect_active_session(app: &AppHandle) {
    let _ = disconnect_active_session_with_lock(app, None);
}

/// 脱离当前活动会话上已附着的远端终端视图（供 W3 `"terminal"` 窗口销毁事件兜底调用，保持被控端后台 PTY 存活）。
pub(crate) fn detach_active_terminals(app: &AppHandle) {
    let tools = {
        let state = app.state::<AppState>();
        let slot = state.session.lock().unwrap_or_else(|e| e.into_inner());
        slot.as_ref().map(|active| active.handle.tools())
    };
    if let Some(tools) = tools {
        let _ = tools.detach_all_terminals();
    }
}

/// IPC 命令：返回 §6.0 mock 设备表（`state.rs` 单一数据源）。
#[tauri::command]
pub fn list_devices(state: State<'_, AppState>) -> Result<Vec<DeviceEntry>, String> {
    state.require_authenticated()?;
    Ok(state.devices())
}

/// IPC 命令：校验连接目标（`model::parse_connect_target` 的 IPC 壳）。
#[tauri::command]
pub fn parse_connect_target(target: String) -> Result<String, String> {
    model::parse_connect_target(&target).map(|addr| addr.to_string())
}

pub(crate) fn preallocate_metal_layer_for_session(
    app: &AppHandle,
    prefer_hardware: bool,
) -> Option<metal_attach::MainThreadMetalLayer> {
    if cfg!(target_os = "macos") && prefer_hardware {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let _ = app.run_on_main_thread(move || {
            let _ = tx.send(metal_attach::new_metal_layer_on_main_thread().ok());
        });
        rx.recv_timeout(Duration::from_secs(5)).ok().flatten()
    } else {
        None
    }
}

/// 根据 `AppPrefs.still_refinement_enabled` 计算开启/升级桌面会话时是否需要下发关闭补帧指令。
///
/// - 仅在桌面会话（`!tools_only`）且用户显式关闭（`still_refinement_enabled == false`）时返回
///   `Some(SessionCommand::SetStillRefinementEnabled { enabled: false })`；
/// - 纯工具无头会话（`tools_only == true`）或保持默认开启（`true`）时返回 `None`。
pub(crate) fn still_refinement_command_for_desktop_open(
    state: &AppState,
    tools_only: bool,
) -> Option<SessionCommand> {
    if tools_only {
        return None;
    }
    let enabled = state
        .prefs
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .still_refinement_enabled;
    (!enabled).then_some(SessionCommand::SetStillRefinementEnabled { enabled: false })
}

/// 解析新开/重连会话的初始请求码率（bps）：
/// - 若请求显式指定 `cfg_bps`，优先采用（保底 `>= 1`）；
/// - 否则若偏好预设为 `"auto"`，始终以核心默认起始码率 `app_prefs::DEFAULT_BITRATE_BPS`（`14 Mbps`）起步，
///   杜绝跨版本继承存量高额 `prefs.bitrate_bps`（如旧版 `50M/80M/120M`）污染初始协商与 `BwProbe` 上限；
/// - 其他非 `"auto"` 固定预设沿用持久化 `prefs.bitrate_bps`（保底 `>= 1`）。
pub(super) fn resolve_session_initial_bitrate_bps(cfg_bps: Option<u32>, prefs: &AppPrefs) -> u32 {
    if let Some(bps) = cfg_bps {
        return bps.max(1);
    }
    if prefs
        .bitrate_preset
        .trim()
        .eq_ignore_ascii_case(app_prefs::DEFAULT_BITRATE_PRESET)
    {
        app_prefs::DEFAULT_BITRATE_BPS
    } else {
        prefs.bitrate_bps.max(1)
    }
}

pub(super) fn activate_session_with_cfg(
    app: &AppHandle,
    state: &AppState,
    my_epoch: u64,
    ui_cfg: UiSessionConfig,
    watch_only: bool,
    meta: ActiveSessionMeta,
    preallocated_override: Option<Option<metal_attach::MainThreadMetalLayer>>,
) -> Result<(), String> {
    state.require_authenticated()?;
    if state.session_open_epoch.load(Ordering::Acquire) != my_epoch {
        return Ok(());
    }

    // 锁顺序约定：在获取 `state.session` 锁之前读取 `state.prefs`，杜绝锁顺序反转。
    let still_refine_cmd = still_refinement_command_for_desktop_open(state, ui_cfg.tools_only);
    let (pref_lock_on_exit, pref_restore_audio, pref_privacy_preset, pref_window_display_scheme) = {
        let p = state.prefs.lock().unwrap_or_else(|e| e.into_inner());
        (
            p.lock_on_exit,
            p.host_restore_audio_on_exit,
            if p.privacy_preset.trim().is_empty() {
                "preset-1".to_string()
            } else {
                p.privacy_preset.clone()
            },
            state.window_mode.resolve_persisted_display_scheme(
                crate::window_mode::commands::parse_display_scheme(Some(
                    p.window_display_scheme.as_str(),
                )),
            ),
        )
    };

    let preallocated_layer = match preallocated_override {
        Some(layer) => layer,
        None if meta.tools_only => None,
        None => {
            window::ensure_session_window(app, state, watch_only)?;
            window::set_session_window_title(app, &meta.device_name);
            preallocate_metal_layer_for_session(app, ui_cfg.prefer_hardware)
        }
    };

    let (previous, active_info) = {
        let mut slot = state.session.lock().unwrap_or_else(|e| e.into_inner());
        if state.require_authenticated().is_err()
            || state.session_open_epoch.load(Ordering::Acquire) != my_epoch
        {
            return Ok(());
        }
        *state
            .last_session_params
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some((watch_only, meta.clone()));
        let old = slot.take();
        // 在 `session` 锁内原子清空旧快照（U-H2 / U-H3），防止新窗口拉到旧会话的 `Ended` / `Negotiated`。
        state::clear_session_snapshot_locked(&state.last_session_update);
        *state.host_version.lock().unwrap_or_else(|e| e.into_inner()) = None;
        let handle = Arc::new(SessionHandle::spawn_with_surface(
            ui_cfg,
            preallocated_layer.map(metal_attach::MainThreadMetalLayer::into_render_surface),
        ));
        let sid = state.next_session_id();
        crate::window_mode::on_session_attached(
            state,
            &handle,
            watch_only,
            sid,
            &meta.device_key,
            &meta.device_name,
            pref_lock_on_exit,
            pref_restore_audio,
            pref_privacy_preset,
            pref_window_display_scheme,
        );
        if let Some(cmd) = still_refine_cmd {
            handle.send(cmd);
        }
        let mut active = ActiveSession::new(sid, handle, watch_only);
        active.set_meta(meta);
        let input_target = active.input_target();
        let info = active.info();
        *slot = Some(active);
        state.set_active_input(input_target);
        state.input_gate_ok.store(true, Ordering::Release);
        state.clear_connecting_epoch(my_epoch);
        state.clear_terminal_error();
        (old, info)
    };

    let _ = app.emit("session://active-state", &active_info);

    if let Some(old) = previous {
        // 替换旧会话前脱离其已附着的终端视图并清空 W4 端口映射列表，同时保留主机侧后台 PTY。
        let _ = old.handle.tools().detach_all_terminals();
        let _ = app.emit("portmap://update", &Vec::<PortMapRuleSnapshot>::new());
        teardown_session(app, old);
    }

    Ok(())
}

pub(super) fn save_last_session_params(
    state: &AppState,
    watch_only: bool,
    meta: ActiveSessionMeta,
) {
    *state
        .last_session_params
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = Some((watch_only, meta));
}

/// 信令/安全协商期 RAII 守卫：在异常早退、取消或完成后通过 CAS 仅清零自身代次的 `connecting_epoch`。
pub(super) struct ConnectingEpochGuard<'a> {
    pub(super) state: &'a AppState,
    pub(super) epoch: u64,
}

impl<'a> ConnectingEpochGuard<'a> {
    pub(super) fn begin(state: &'a AppState, epoch: u64) -> Self {
        state.connecting_epoch.store(epoch, Ordering::Release);
        Self { state, epoch }
    }
}

impl Drop for ConnectingEpochGuard<'_> {
    fn drop(&mut self) {
        self.state.clear_connecting_epoch(self.epoch);
    }
}

pub(crate) fn cancel_auto_reconnect(state: &AppState) {
    // 仅重置重试计数并唤醒睡眠，让已过期的旧任务根据调用方递增的 `session_open_epoch` 自行退出并 CAS 释放自身令牌，
    // 绝不强行 `store(0)` 覆盖可能并发启动的后代重连任务令牌。
    state.auto_reconnect_attempts.store(0, Ordering::Release);
    state.dock_proxies.set_reconnecting(false, 0, 0);
    state.wake_auto_reconnect();
}

/// 判定切换到新设备时是否应先保留当前活动会话/单应用代理直至信令与安全校验通过（MODE-P1-2）。
#[must_use]
pub(crate) const fn should_preserve_existing_session_before_connect(
    has_live_previous: bool,
    is_same_target: bool,
) -> bool {
    has_live_previous && !is_same_target
}

/// IPC 命令：打开远控会话（支持纯工具同目标免拆复用、纯工具原地热升级桌面、三档连接模式与失败常驻绝不关窗）。
#[tauri::command]
pub async fn open_session(
    cfg: OpenSessionRequest,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<(), UiCommandError> {
    state
        .require_unlocked()
        .map_err(UiCommandError::from_auth_gate_error)?;
    state
        .require_authenticated()
        .map_err(UiCommandError::from_auth_gate_error)?;
    let started_with_picker_open = state.window_mode.is_picker_open();

    let parsed =
        model::parse_connect_input(&cfg.target).map_err(UiCommandError::from_validation_error)?;
    let (device_key, device_name, relay_target_id) =
        resolve_session_target_meta(&state, &cfg.target, &parsed, cfg.device_name.as_deref());

    // 在拆旧会话前优先判定同目标复用或纯工具原地热升级，避免工具秒开窗竞态或重复建连。
    enum ReuseDecision {
        None,
        ReuseHeadless,
        WakeReconnectingHeadless,
        UpgradeToDesktop {
            sid: u64,
            device_name: String,
            prefer_hardware: bool,
            video_size: Option<(u32, u32)>,
        },
    }

    let reuse = {
        let slot = state.session.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(active) = slot.as_ref() {
            if cfg.headless
                && can_reuse_headless_session(
                    active,
                    &cfg.target,
                    &parsed,
                    &device_key,
                    relay_target_id.as_deref(),
                )
            {
                ReuseDecision::ReuseHeadless
            } else if !cfg.headless
                && !active.disconnecting
                && !active.meta.media_active
                && is_same_session_target(
                    &active.meta,
                    &cfg.target,
                    &parsed,
                    &device_key,
                    relay_target_id.as_deref(),
                )
            {
                ReuseDecision::UpgradeToDesktop {
                    sid: active.id,
                    device_name: if !active.meta.device_name.is_empty() {
                        active.meta.device_name.clone()
                    } else {
                        device_name.clone()
                    },
                    prefer_hardware: active.meta.prefer_hardware,
                    video_size: active.video_size,
                }
            } else {
                ReuseDecision::None
            }
        } else if cfg.headless && state.is_auto_reconnect_active() {
            let matches_reconnecting = state
                .last_session_params
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .is_some_and(|(watch_only, meta)| {
                    !*watch_only
                        && is_same_session_target(
                            meta,
                            &cfg.target,
                            &parsed,
                            &device_key,
                            relay_target_id.as_deref(),
                        )
                });
            if matches_reconnecting {
                ReuseDecision::WakeReconnectingHeadless
            } else {
                ReuseDecision::None
            }
        } else if cfg.headless && state.is_connecting_current_epoch() {
            let matches_connecting = state
                .last_session_params
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .is_some_and(|(watch_only, meta)| {
                    !*watch_only
                        && is_same_session_target(
                            meta,
                            &cfg.target,
                            &parsed,
                            &device_key,
                            relay_target_id.as_deref(),
                        )
                });
            if matches_connecting {
                ReuseDecision::ReuseHeadless
            } else {
                ReuseDecision::None
            }
        } else {
            ReuseDecision::None
        }
    };

    match reuse {
        ReuseDecision::ReuseHeadless => return Ok(()),
        ReuseDecision::WakeReconnectingHeadless => {
            state.wake_auto_reconnect();
            return Ok(());
        }
        ReuseDecision::UpgradeToDesktop {
            sid,
            device_name: upgrade_name,
            prefer_hardware,
            video_size,
        } => {
            window::ensure_session_window(&app, &state, cfg.watch_only)
                .map_err(UiCommandError::from_session_or_signal_error)?;
            window::set_session_window_title(&app, &upgrade_name);
            if let Some((vw, vh)) = video_size {
                if vw > 0 && vh > 0 {
                    let _ = window::fit_session_window_to_video(&app, vw, vh, false);
                }
            }
            let app_prealloc = app.clone();
            let preallocated = tauri::async_runtime::spawn_blocking(move || {
                preallocate_metal_layer_for_session(&app_prealloc, prefer_hardware)
            })
            .await
            .ok()
            .flatten()
            .map(metal_attach::MainThreadMetalLayer::into_render_surface);
            let still_refine_cmd = still_refinement_command_for_desktop_open(&state, false);
            let wm_audio_enabled = state.window_mode.is_audio_enabled();
            let upgrade_result = {
                let mut slot = state.session.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(active) = slot
                    .as_mut()
                    .filter(|a| a.id == sid && !a.disconnecting && !a.meta.media_active)
                {
                    if active.watch_only != cfg.watch_only {
                        if cfg.watch_only {
                            state.release_active_inputs();
                        }
                        active.watch_only = cfg.watch_only;
                        active.handle.set_watch_only(cfg.watch_only);
                        state.set_active_input_watch_only(active.id, cfg.watch_only);
                        state.dock_proxies.set_watch_only(cfg.watch_only);
                    }
                    let tools_to_detach = cfg.watch_only.then(|| active.handle.tools());
                    if let Some(cmd) = still_refine_cmd {
                        active.handle.send(cmd);
                    }
                    active.handle.upgrade_to_desktop(preallocated);
                    // AUDIO-P0-1：热升级至桌面时尊重单应用静音状态，用户已在单应用模式静音则绝不盲目解静音。
                    let effective_audio_enabled = active.meta.audio_enabled && wm_audio_enabled;
                    active.meta.audio_enabled = effective_audio_enabled;
                    active.handle.send(SessionCommand::SetAudioMuted {
                        muted: !effective_audio_enabled,
                    });
                    active.handle.send_display_ctrl(
                        rc_client_core::display_ctrl::DisplayControlMsg::ListDisplays,
                    );
                    active.meta.media_active = true;
                    active.meta.tools_only = false;
                    save_last_session_params(&state, active.watch_only, active.meta.clone());
                    let fallback = Frame {
                        x: 0.0,
                        y: 0.0,
                        width: f64::from(active.meta.width.max(1)),
                        height: f64::from(active.meta.height.max(1)),
                    };
                    let attach_req = active
                        .handle
                        .layer_lease()
                        .and_then(|lease| active.begin_attach(lease, fallback));
                    Some((active.info(), attach_req, tools_to_detach))
                } else {
                    None
                }
            };
            if let Some((info, attach_req, tools_to_detach)) = upgrade_result {
                if let Some(tools) = tools_to_detach {
                    let _ = tools.detach_all_terminals();
                }
                let _ = app.emit("session://active-state", &info);
                if let Some((attach_sid, lease, frame)) = attach_req {
                    crate::attach_layer_on_main_thread(&app, attach_sid, lease, frame);
                }
                let app_tap = app.clone();
                let _ = tauri::async_runtime::spawn_blocking(move || {
                    let st_tap = app_tap.state::<AppState>();
                    let _ = sync_shortcut_tap_runtime(&app_tap, &st_tap);
                })
                .await;
                return Ok(());
            }
            // 若并发期间该纯工具会话恰好断开或已被替换，落回正常建连路径。
        }
        ReuseDecision::None => {}
    }

    let prefs_snap = state
        .prefs
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let connection_mode = resolve_connection_mode_for_target(
        cfg.force_relay,
        cfg.connection_mode.as_deref(),
        prefs_snap.connection_mode,
        &parsed,
        relay_target_id.as_deref(),
    );
    let force_relay = connection_mode == ConnectionMode::TcpRelay;
    let (has_live_previous, is_same_prev_target) = {
        let slot = state.session.lock().unwrap_or_else(|e| e.into_inner());
        let same = slot.as_ref().is_some_and(|a| {
            !a.disconnecting
                && is_same_session_target(
                    &a.meta,
                    &cfg.target,
                    &parsed,
                    &device_key,
                    relay_target_id.as_deref(),
                )
        });
        let live = slot.as_ref().is_some_and(|a| !a.disconnecting)
            || state.dock_proxies.has_active_proxies();
        (live, same)
    };
    let preserve_existing =
        should_preserve_existing_session_before_connect(has_live_previous, is_same_prev_target);
    let effective_target =
        effective_target_for_mode(parsed, relay_target_id.as_deref(), connection_mode)
            .map_err(UiCommandError::from_validation_error)?;

    let (req_width, req_height) = match (cfg.width, cfg.height) {
        (Some(w), Some(h)) if w > 0 && h > 0 => (w, h),
        _ => (DEFAULT_SESSION_WIDTH, DEFAULT_SESSION_HEIGHT),
    };
    let req_fps = cfg.fps.unwrap_or(prefs_snap.fps).max(1);
    let req_bitrate_bps = resolve_session_initial_bitrate_bps(cfg.bitrate_bps, &prefs_snap);
    let password = cfg.password.filter(|p| !p.is_empty());
    let encrypt_connection = cfg
        .encrypt_connection
        .unwrap_or(prefs_snap.default_encrypt_connection);

    let mut meta = ActiveSessionMeta {
        target: cfg.target.trim().to_string(),
        device_key,
        device_name: device_name.clone(),
        relay_target_id: relay_target_id.clone(),
        password: password.clone(),
        width: req_width,
        height: req_height,
        fps: req_fps,
        bitrate_bps: req_bitrate_bps,
        prefer_hardware: cfg.prefer_hardware,
        clipboard_enabled: cfg.clipboard_enabled,
        audio_enabled: cfg.audio_enabled,
        force_relay,
        connection_mode,
        media_active: !cfg.headless,
        phase: "connecting".to_string(),
        tools_only: cfg.headless,
        encrypt_connection,
        mtls_active: false,
        peer_cert_fingerprint: None,
        connected: false,
        transport: None,
        tool_permissions: state::ToolPermissionsSnapshot::default(),
    };

    // MODE-P1-2：当已有设备 A 活动会话/代理且正在切换到不同目标设备 B 时，
    // 先完成设备 B 的信令连接校验（含接管确认）与安全准备，全部成功后再拆除设备 A 的会话与单应用代理，
    // 避免连接设备 B 失败或取消接管时误毁设备 A 正在运行的所有代理窗口。
    let (my_epoch, _connecting_guard, preallocated_layer, connect_addr, relay_grant, security) =
        if preserve_existing {
            let base_epoch = state.session_open_epoch.load(Ordering::Acquire);
            let (connect_addr, relay_grant) = match resolve_endpoint_and_grant(
                &state,
                effective_target,
                force_relay,
                cfg.takeover,
                Some(base_epoch),
            )
            .await
            {
                Ok(res) => res,
                Err(err) => {
                    let cmd_err = UiCommandError::from_session_or_signal_error(err);
                    if cmd_err.ui_error.code == CODE_SIGNAL_TARGET_IN_SESSION && !cfg.takeover {
                        show_and_focus_main_window(&app);
                    }
                    return Err(cmd_err);
                }
            };
            if state.session_open_epoch.load(Ordering::Acquire) != base_epoch {
                return Ok(());
            }
            let relay_target_for_sec = relay_target_id.clone();
            let grant_for_sec = relay_grant.clone();
            let app_sec = app.clone();
            let sec_res = tauri::async_runtime::spawn_blocking(move || {
                let st_sec = app_sec.state::<AppState>();
                prepare_session_security(
                    &st_sec,
                    relay_target_for_sec.as_deref(),
                    grant_for_sec.as_ref(),
                    force_relay,
                    encrypt_connection,
                )
            })
            .await
            .map_err(|e| format!("准备会话安全配置异常：{e}"))
            .and_then(|res| res);
            let security = match sec_res {
                Ok(sec) => sec,
                Err(err) => return Err(UiCommandError::from_session_or_signal_error(err)),
            };
            if state.session_open_epoch.load(Ordering::Acquire) != base_epoch {
                return Ok(());
            }

            let my_epoch = state.session_open_epoch.fetch_add(1, Ordering::AcqRel) + 1;
            cancel_auto_reconnect(&state);
            state.clear_terminal_error();
            save_last_session_params(&state, cfg.watch_only, meta.clone());
            let connecting_guard = ConnectingEpochGuard::begin(&state, my_epoch);

            let previous = {
                let mut slot = state.session.lock().unwrap_or_else(|e| e.into_inner());
                state.clear_active_input();
                state::clear_session_snapshot_locked(&state.last_session_update);
                *state.host_version.lock().unwrap_or_else(|e| e.into_inner()) = None;
                slot.take()
            };
            crate::window_mode::on_session_replaced_for_new_connect(&app, &state);
            if let Some(old) = previous {
                let _ = old.handle.tools().detach_all_terminals();
                let _ = app.emit("portmap://update", &Vec::<PortMapRuleSnapshot>::new());
                let _ = app.emit("session://active-state", &ActiveSessionInfo::inactive());
                teardown_session_and_wait(&app, old).await;
            }

            let preallocated_layer = if !cfg.headless {
                window::ensure_session_window(&app, &state, cfg.watch_only)
                    .map_err(UiCommandError::from_session_or_signal_error)?;
                window::set_session_window_title(&app, &device_name);
                let _ = app.emit(
                    "session://update",
                    &SessionUpdate::Connecting {
                        phase: rc_ui::session_bridge::ConnectPhase::EndpointCreating,
                        watch_only: cfg.watch_only,
                    },
                );
                let app_prealloc = app.clone();
                let prefer_hw = cfg.prefer_hardware;
                tauri::async_runtime::spawn_blocking(move || {
                    preallocate_metal_layer_for_session(&app_prealloc, prefer_hw)
                })
                .await
                .ok()
                .flatten()
            } else {
                None
            };
            let connecting_info = ActiveSessionInfo::connecting_from_meta(cfg.watch_only, &meta);
            let _ = app.emit("session://active-state", &connecting_info);
            (
                my_epoch,
                connecting_guard,
                preallocated_layer,
                connect_addr,
                relay_grant,
                security,
            )
        } else {
            // H9：在打开窗口与 `request_connect` 之前递增代次并取消任何在途自动重连；
            // 同时立即落盘 `last_session_params` 并置位 `connecting_epoch`，确保秒开工具窗与晚加载 S1 都能读到协商态，
            // 且即便后续信令或安全准备失败，用户在失败面板切换模式/立即重试仍能拿到目标。
            let my_epoch = state.session_open_epoch.fetch_add(1, Ordering::AcqRel) + 1;
            cancel_auto_reconnect(&state);
            state.clear_terminal_error();
            save_last_session_params(&state, cfg.watch_only, meta.clone());
            let connecting_guard = ConnectingEpochGuard::begin(&state, my_epoch);

            // 先回收旧会话并推送初始 Connecting 状态，再立即创建/展示 S1 窗口，使控制界面秒开。
            let previous = {
                let mut slot = state.session.lock().unwrap_or_else(|e| e.into_inner());
                state.clear_active_input();
                state::clear_session_snapshot_locked(&state.last_session_update);
                *state.host_version.lock().unwrap_or_else(|e| e.into_inner()) = None;
                slot.take()
            };
            // 切设备或新建会话前清理旧设备的单应用代理与缓存（保留 picker_open 且绝不触发空闲断连自毁新连接）。
            crate::window_mode::on_session_replaced_for_new_connect(&app, &state);
            if let Some(old) = previous {
                let _ = old.handle.tools().detach_all_terminals();
                let _ = app.emit("portmap://update", &Vec::<PortMapRuleSnapshot>::new());
                let _ = app.emit("session://active-state", &ActiveSessionInfo::inactive());
                teardown_session_and_wait(&app, old).await;
            }

            let preallocated_layer = if !cfg.headless {
                window::ensure_session_window(&app, &state, cfg.watch_only)
                    .map_err(UiCommandError::from_session_or_signal_error)?;
                window::set_session_window_title(&app, &device_name);
                let _ = app.emit(
                    "session://update",
                    &SessionUpdate::Connecting {
                        phase: rc_ui::session_bridge::ConnectPhase::EndpointCreating,
                        watch_only: cfg.watch_only,
                    },
                );
                let app_prealloc = app.clone();
                let prefer_hw = cfg.prefer_hardware;
                tauri::async_runtime::spawn_blocking(move || {
                    preallocate_metal_layer_for_session(&app_prealloc, prefer_hw)
                })
                .await
                .ok()
                .flatten()
            } else {
                None
            };

            // 推送初始 connecting 快照，供秒开工具窗或主窗展示「正在建立安全连接…」。
            let connecting_info = ActiveSessionInfo::connecting_from_meta(cfg.watch_only, &meta);
            let _ = app.emit("session://active-state", &connecting_info);

            let (connect_addr, relay_grant) = match resolve_endpoint_and_grant(
                &state,
                effective_target,
                force_relay,
                cfg.takeover,
                Some(my_epoch),
            )
            .await
            {
                Ok(res) => res,
                Err(err) => {
                    state.clear_connecting_epoch(my_epoch);
                    let cmd_err = UiCommandError::from_session_or_signal_error(err.clone());
                    let is_target_in_session =
                        cmd_err.ui_error.code == CODE_SIGNAL_TARGET_IN_SESSION;
                    if state.session_open_epoch.load(Ordering::Acquire) == my_epoch {
                        let ended = session_ended_with_error(err.clone(), false);
                        let ui_err = match &ended {
                            SessionUpdate::Ended { ui_error, .. } => ui_error.clone(),
                            _ => None,
                        };
                        state.record_terminal_error_with_ui_if_epoch(my_epoch, err, ui_err);
                        let _ = app.emit("session://active-state", &ActiveSessionInfo::inactive());
                        match resolve_target_in_session_failure_action(
                            is_target_in_session,
                            cfg.headless,
                            cfg.takeover,
                        ) {
                            TargetInSessionFailureAction::PromptTakeoverOnMain {
                                destroy_session_window,
                            } => {
                                if destroy_session_window {
                                    // 目标被控中需要弹窗询问接管：销毁尚未握手成功的空白 S1 窗口。
                                    window::destroy_session_window_if_epoch(&app, my_epoch);
                                }
                                // 无论桌面还是无头工具建连，均切回并聚焦主窗口以弹出「接管当前设备」确认框。
                                show_and_focus_main_window(&app);
                            }
                            TargetInSessionFailureAction::EmitSessionEnded => {
                                // 铁律：其他连接失败绝不自动关闭或销毁 S1 远控窗口，仅推送不可恢复终态由界面常驻展示错误。
                                let _ = app.emit("session://update", &ended);
                            }
                        }
                    }
                    return Err(cmd_err);
                }
            };

            // 若等待 `request_connect` 期间已被更新的 `open_session` 或 `disconnect_active_session` 取代，静默丢弃。
            if state.session_open_epoch.load(Ordering::Acquire) != my_epoch {
                return Ok(());
            }

            let relay_target_for_sec = relay_target_id.clone();
            let grant_for_sec = relay_grant.clone();
            let app_sec = app.clone();
            let sec_res = tauri::async_runtime::spawn_blocking(move || {
                let st_sec = app_sec.state::<AppState>();
                prepare_session_security(
                    &st_sec,
                    relay_target_for_sec.as_deref(),
                    grant_for_sec.as_ref(),
                    force_relay,
                    encrypt_connection,
                )
            })
            .await
            .map_err(|e| format!("准备会话安全配置异常：{e}"))
            .and_then(|res| res);
            let security = match sec_res {
                Ok(sec) => sec,
                Err(err) => {
                    state.clear_connecting_epoch(my_epoch);
                    if state.session_open_epoch.load(Ordering::Acquire) == my_epoch {
                        let ended = session_ended_with_error(err.clone(), false);
                        let ui_err = match &ended {
                            SessionUpdate::Ended { ui_error, .. } => ui_error.clone(),
                            _ => None,
                        };
                        state.record_terminal_error_with_ui_if_epoch(my_epoch, err.clone(), ui_err);
                        let _ = app.emit("session://active-state", &ActiveSessionInfo::inactive());
                        // 铁律：安全配置失败同样绝不自动销毁 S1 远控窗口。
                        let _ = app.emit("session://update", &ended);
                    }
                    return Err(UiCommandError::from_session_or_signal_error(err));
                }
            };
            (
                my_epoch,
                connecting_guard,
                preallocated_layer,
                connect_addr,
                relay_grant,
                security,
            )
        };

    let upgraded_to_desktop_while_connecting =
        cfg.headless && app.get_webview_window("session").is_some();
    let effective_headless = cfg.headless && !upgraded_to_desktop_while_connecting;
    if upgraded_to_desktop_while_connecting {
        meta.tools_only = false;
        meta.media_active = true;
    }

    let signal_client = state
        .server
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .signal_client
        .clone();
    let (self_device_id, self_device_name, self_os) = local_controller_identity(&state);
    let ui_cfg = UiSessionConfig {
        connect_addr,
        password,
        watch_only: cfg.watch_only,
        width: req_width,
        height: req_height,
        fps: req_fps,
        bitrate_bps: req_bitrate_bps,
        prefer_hardware: cfg.prefer_hardware,
        prefer_hardware_decode: cfg.prefer_hardware,
        clipboard_enabled: cfg.clipboard_enabled,
        audio_enabled: if effective_headless {
            false
        } else {
            cfg.audio_enabled
        },
        still_refinement_enabled: prefs_snap.still_refinement_enabled,
        codec_selection_pref: prefs_snap.codec_selection_pref.sanitize_user_pref(),
        relay_grant,
        force_relay,
        connection_mode,
        tools_only: effective_headless,
        encrypt_connection,
        mtls_config: security.mtls_config,
        owner_grant: security.owner_grant,
        owner_signer: security.owner_signer,
        lan_direct_addr: security.lan_direct_addr,
        lan_direct_addrs: security.lan_direct_addrs,
        signal_client,
        target_device_id: relay_target_id,
        self_device_id,
        self_device_name,
        self_os,
    };

    let preallocated_override = if upgraded_to_desktop_while_connecting {
        None
    } else {
        Some(preallocated_layer)
    };

    let is_tools_only = meta.tools_only;
    let res = activate_session_with_cfg(
        &app,
        &state,
        my_epoch,
        ui_cfg,
        cfg.watch_only,
        meta,
        preallocated_override,
    )
    .map_err(UiCommandError::from_session_or_signal_error);
    if res.is_ok() && is_tools_only && started_with_picker_open {
        // LIFE-P0-1：若用户在单应用无头建连期间已按 Esc 关闭选择器，激活完成后立即清理空闲无头会话。
        crate::window_mode::events::maybe_disconnect_idle_window_mode_session(&app);
    }
    res
}
