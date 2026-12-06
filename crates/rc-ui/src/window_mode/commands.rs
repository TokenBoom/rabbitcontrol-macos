//! 单应用无缝窗口模式前端 Tauri IPC 命令集合（全部强门禁 `require_unlocked` + `require_authenticated`）。

#![deny(unsafe_code)]
#![deny(missing_docs)]

use rc_ui::display_ctrl::{
    DisplayControlMsg, WindowAudioMode, WindowDisplaySchemeMode, MAX_APP_ICONS_PER_REQUEST,
};
use tauri::{AppHandle, Emitter, State};

use crate::state::AppState;

use super::WindowModeStateSnapshot;

pub(crate) fn parse_display_scheme(raw: Option<&str>) -> WindowDisplaySchemeMode {
    match raw.map(str::trim) {
        Some(s)
            if s.eq_ignore_ascii_case("virtual_display") || s.eq_ignore_ascii_case("virtual") =>
        {
            WindowDisplaySchemeMode::VirtualDisplay
        }
        _ => WindowDisplaySchemeMode::PhysicalScreen,
    }
}

pub(crate) fn parse_audio_mode(raw: Option<&str>, enabled: bool) -> WindowAudioMode {
    if !enabled {
        return WindowAudioMode::Muted;
    }
    match raw.map(str::trim) {
        Some(s) if s.eq_ignore_ascii_case("system_mix") => WindowAudioMode::SystemMix,
        Some(s) if s.eq_ignore_ascii_case("muted") => WindowAudioMode::Muted,
        _ => WindowAudioMode::SharedAppsOnly,
    }
}

pub(crate) fn validate_audio_control_for_watch_only(
    watch_only: bool,
    mute_host: bool,
) -> Result<(), String> {
    if watch_only && mute_host {
        return Err("观看模式为只读，禁止修改被控端宿主静音状态".to_string());
    }
    Ok(())
}

fn is_active_session_watch_only(state: &AppState) -> bool {
    if state.dock_proxies.is_watch_only() {
        return true;
    }
    let slot = state.session.lock().unwrap_or_else(|e| e.into_inner());
    slot.as_ref()
        .is_some_and(|a| !a.disconnecting && a.watch_only)
}

fn send_ctrl_to_active_session(
    state: &AppState,
    msg: DisplayControlMsg,
    require_writable: bool,
) -> Result<(), String> {
    let slot = state.session.lock().unwrap_or_else(|e| e.into_inner());
    let Some(active) = slot.as_ref().filter(|a| !a.disconnecting) else {
        return Err("当前无活动远控会话".to_string());
    };
    if require_writable && active.watch_only {
        return Err("观看模式为只读，无法执行单应用窗口控制操作".to_string());
    }
    active.handle.send_window_ctrl(msg);
    Ok(())
}

/// IPC 命令：查询当前单应用窗口模式完整状态快照（能力、应用列表、缓存图标、已开代理与音频/显示配置）。
#[tauri::command]
pub fn window_mode_get_state(
    state: State<'_, AppState>,
) -> Result<WindowModeStateSnapshot, String> {
    state.require_unlocked()?;
    state.require_authenticated()?;
    Ok(state.window_mode.snapshot(&state.dock_proxies))
}

/// IPC 命令：向当前活动远控会话请求刷新被控端应用列表。
#[tauri::command]
pub fn window_mode_list_apps(state: State<'_, AppState>) -> Result<(), String> {
    state.require_unlocked()?;
    state.require_authenticated()?;
    send_ctrl_to_active_session(&state, DisplayControlMsg::WindowListAppsReq, false)
}

/// IPC 命令：按批（每批 `<= 8`）向被控端请求指定应用的静态 PNG 图标。
#[tauri::command]
pub fn window_mode_get_app_icons(
    app_ids: Vec<String>,
    state: State<'_, AppState>,
) -> Result<(), String> {
    state.require_unlocked()?;
    state.require_authenticated()?;
    let filtered: Vec<String> = app_ids
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if filtered.is_empty() {
        return Ok(());
    }
    for chunk in filtered.chunks(MAX_APP_ICONS_PER_REQUEST) {
        send_ctrl_to_active_session(
            &state,
            DisplayControlMsg::WindowGetAppIconsReq {
                app_ids: chunk.to_vec(),
            },
            false,
        )?;
    }
    Ok(())
}

/// IPC 命令：拉起或共享指定远端应用的独立无缝窗口（同步下发当前音频与显示方案偏好）。
#[tauri::command]
pub fn window_mode_open_app(
    app_id: String,
    display_scheme: Option<String>,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<WindowModeStateSnapshot, String> {
    state.require_unlocked()?;
    state.require_authenticated()?;
    let trimmed = app_id.trim().to_string();
    if trimmed.is_empty() {
        return Err("应用标识不能为空".to_string());
    }
    let (scheme, audio_enabled, mute_host, audio_mode) = {
        let cache = state
            .window_mode
            .cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let scheme = if display_scheme.is_some() {
            parse_display_scheme(display_scheme.as_deref())
        } else {
            cache.display_scheme
        };
        let eff_audio_mode = if cache.audio_enabled {
            cache.audio_mode
        } else {
            WindowAudioMode::Muted
        };
        (scheme, cache.audio_enabled, cache.mute_host, eff_audio_mode)
    };
    state.window_mode.track_desired_app(&trimmed);
    if let Err(err) = send_ctrl_to_active_session(
        &state,
        DisplayControlMsg::WindowAudioControl {
            enabled: audio_enabled,
            mute_host,
            mode: audio_mode,
        },
        true,
    ) {
        state.window_mode.untrack_desired_app(&trimmed);
        return Err(err);
    }
    if let Err(err) = send_ctrl_to_active_session(
        &state,
        DisplayControlMsg::WindowOpenAppReq {
            app_id: trimmed.clone(),
            display_scheme: scheme,
        },
        true,
    ) {
        state.window_mode.untrack_desired_app(&trimmed);
        return Err(err);
    }
    if display_scheme.is_some() {
        let mut cache = state
            .window_mode
            .cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        cache.display_scheme = scheme;
    }
    let snap = state.window_mode.snapshot(&state.dock_proxies);
    let _ = app.emit("window-mode://state", &snap);
    Ok(snap)
}

/// IPC 命令：停止共享指定远端应用（可选请求优雅退出远端应用进程）。
#[tauri::command]
pub fn window_mode_close_app(
    app_id: String,
    quit_app: Option<bool>,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<WindowModeStateSnapshot, String> {
    state.require_unlocked()?;
    state.require_authenticated()?;
    let trimmed = app_id.trim().to_string();
    if trimmed.is_empty() {
        return Err("应用标识不能为空".to_string());
    }
    state.window_mode.untrack_desired_app(&trimmed);
    let _ = send_ctrl_to_active_session(
        &state,
        DisplayControlMsg::WindowCloseAppReq {
            app_id: trimmed,
            quit_app: quit_app.unwrap_or(false),
        },
        true,
    );
    let snap = state.window_mode.snapshot(&state.dock_proxies);
    let _ = app.emit("window-mode://state", &snap);
    Ok(snap)
}

/// IPC 命令：前置激活本地对应的独立 Dock 代理窗口，并同步聚焦远端窗口。
#[tauri::command]
pub fn window_mode_focus_app(
    app_id: String,
    window_id: Option<u32>,
    state: State<'_, AppState>,
) -> Result<bool, String> {
    state.require_unlocked()?;
    state.require_authenticated()?;
    let trimmed = app_id.trim();
    if trimmed.is_empty() {
        return Err("应用标识不能为空".to_string());
    }
    let focused = state.dock_proxies.activate_and_focus(trimmed, window_id);
    if let Some(wid) = window_id {
        let _ = send_ctrl_to_active_session(
            &state,
            DisplayControlMsg::WindowFocusReq { window_id: wid },
            true,
        );
    }
    Ok(focused)
}

/// IPC 命令：动态更新单应用远程音频推送、宿主静音策略与音频采集范围。
#[tauri::command]
pub fn window_mode_set_audio(
    enabled: bool,
    mute_host: bool,
    mode: Option<String>,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<WindowModeStateSnapshot, String> {
    state.require_unlocked()?;
    state.require_authenticated()?;
    validate_audio_control_for_watch_only(is_active_session_watch_only(&state), mute_host)?;
    let parsed_mode = parse_audio_mode(mode.as_deref(), enabled);
    // 若活动会话处于 `watch_only` 并发切换，发送门禁仍拦截 `mute_host: true`。
    let send_res = send_ctrl_to_active_session(
        &state,
        DisplayControlMsg::WindowAudioControl {
            enabled,
            mute_host,
            mode: parsed_mode,
        },
        mute_host,
    );
    if let Err(err) = send_res {
        if mute_host && is_active_session_watch_only(&state) {
            return Err(err);
        }
    }
    {
        let mut cache = state
            .window_mode
            .cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        cache.audio_enabled = enabled;
        cache.mute_host = mute_host;
        if enabled {
            cache.audio_mode = parsed_mode;
        }
    }
    state.dock_proxies.set_audio_muted(!enabled);
    let snap = state.window_mode.snapshot(&state.dock_proxies);
    let _ = app.emit("window-mode://state", &snap);
    Ok(snap)
}

/// IPC 命令：切换被控端窗口采集显示方案（物理屏直采 vs 虚拟屏隔离）或触发救回主屏。
#[tauri::command]
pub fn window_mode_set_display_scheme(
    scheme: String,
    rescue_to_main: Option<bool>,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<WindowModeStateSnapshot, String> {
    state.require_unlocked()?;
    state.require_authenticated()?;
    let rescue = rescue_to_main.unwrap_or(false);
    let parsed_scheme = if rescue {
        WindowDisplaySchemeMode::PhysicalScreen
    } else {
        parse_display_scheme(Some(scheme.as_str()))
    };
    // 先校验并发送控制帧，发送成功后再更新本地缓存，避免只读或无会话失败时污染缓存。
    send_ctrl_to_active_session(
        &state,
        DisplayControlMsg::WindowDisplayScheme {
            scheme: parsed_scheme,
            rescue_to_main: rescue,
        },
        true,
    )?;
    {
        let mut cache = state
            .window_mode
            .cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        cache.display_scheme = parsed_scheme;
    }
    let snap = state.window_mode.snapshot(&state.dock_proxies);
    let _ = app.emit("window-mode://state", &snap);
    Ok(snap)
}

/// IPC 命令：一键将虚拟屏中的全部共享窗口救回主物理显示器并释放隔离虚拟屏。
#[tauri::command]
pub fn window_mode_rescue_windows(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<WindowModeStateSnapshot, String> {
    window_mode_set_display_scheme("physical_screen".to_string(), Some(true), app, state)
}

/// IPC 命令：关闭当前所有已打开的单应用无缝窗口并清理本地 Dock 代理进程。
#[tauri::command]
pub fn window_mode_close_all(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<WindowModeStateSnapshot, String> {
    state.require_unlocked()?;
    state.require_authenticated()?;
    let apps = {
        let mut cache = state
            .window_mode
            .cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut cache.desired_open_apps)
    };
    for app_id in apps {
        let _ = send_ctrl_to_active_session(
            &state,
            DisplayControlMsg::WindowCloseAppReq {
                app_id,
                quit_app: false,
            },
            true,
        );
    }
    state.dock_proxies.shutdown_all();
    let snap = state.window_mode.snapshot(&state.dock_proxies);
    let _ = app.emit("window-mode://state", &snap);
    super::events::maybe_disconnect_idle_window_mode_session(&app);
    Ok(snap)
}

/// IPC 命令：同步前端单应用窗口选择器的开合状态；关闭时自动检查并断开空闲的纯工具无头会话。
#[tauri::command]
pub fn window_mode_set_picker_open(
    open: bool,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<(), String> {
    state.require_unlocked()?;
    state.require_authenticated()?;
    state.window_mode.set_picker_open(open);
    if !open {
        super::events::maybe_disconnect_idle_window_mode_session(&app);
    }
    Ok(())
}
