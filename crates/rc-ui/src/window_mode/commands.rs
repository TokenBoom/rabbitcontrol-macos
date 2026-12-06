//! 单应用无缝窗口模式前端 Tauri IPC 命令集合（全部强门禁 `require_unlocked` + `require_authenticated`）。

#![deny(unsafe_code)]
#![deny(missing_docs)]

use std::sync::Arc;

use rc_ui::display_ctrl::{
    DisplayControlMsg, WindowAudioMode, WindowDisplaySchemeMode, MAX_APP_ICONS_PER_REQUEST,
};
use rc_ui::session_bridge::SessionCommand;
use tauri::{AppHandle, Emitter, State};

use crate::state::AppState;

use super::WindowModeStateSnapshot;

pub(crate) fn parse_display_scheme(raw: Option<&str>) -> WindowDisplaySchemeMode {
    match raw.map(str::trim) {
        Some(s)
            if s.eq_ignore_ascii_case("virtual_display")
                || s.eq_ignore_ascii_case("virtual-display")
                || s.eq_ignore_ascii_case("virtual") =>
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
    parsed_mode: WindowAudioMode,
) -> Result<(), String> {
    if watch_only && mute_host {
        return Err("观看模式为只读，禁止修改被控端宿主静音状态".to_string());
    }
    if watch_only && parsed_mode == WindowAudioMode::SystemMix {
        return Err("观看模式为只读，禁止切换为被控端整机混音模式".to_string());
    }
    Ok(())
}

/// 全屏桌面控制栏切换 `SetAudioMuted` 时同步 `window_mode` 缓存、`dock_proxies` 与宿主 `WindowAudioControl`（P1-2）。
pub(crate) fn sync_window_mode_audio_from_desktop_mute(
    state: &AppState,
    handle: &rc_ui::session_bridge::SessionHandle,
    watch_only: bool,
    muted: bool,
) {
    let enabled = !muted;
    let eff_watch_only = watch_only || state.dock_proxies.is_watch_only();
    let (mute_host, mode) = {
        let mut cache = state
            .window_mode
            .cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        cache.audio_enabled = enabled;
        if enabled && cache.audio_mode == WindowAudioMode::Muted {
            cache.audio_mode = WindowAudioMode::SharedAppsOnly;
        }
        let raw_mode = if enabled {
            cache.audio_mode
        } else {
            WindowAudioMode::Muted
        };
        let effective_mode = if eff_watch_only && raw_mode == WindowAudioMode::SystemMix {
            WindowAudioMode::SharedAppsOnly
        } else {
            raw_mode
        };
        let mute_host =
            super::sink::effective_mute_host_for_toggle(eff_watch_only, cache.mute_host);
        (mute_host, effective_mode)
    };
    state.dock_proxies.set_audio_muted(muted);
    handle.send_window_ctrl(DisplayControlMsg::WindowAudioControl {
        enabled,
        mute_host,
        mode,
    });
}

fn is_active_session_watch_only(state: &AppState) -> bool {
    if state.dock_proxies.is_watch_only() {
        return true;
    }
    let slot = state.session.lock().unwrap_or_else(|e| e.into_inner());
    slot.as_ref()
        .is_some_and(|a| !a.disconnecting && a.watch_only)
}

pub(crate) fn send_session_audio_muted(state: &AppState, muted: bool) {
    let next_audio_enabled = !muted;
    let updated = {
        let mut slot = state.session.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(active) = slot.as_mut().filter(|a| !a.disconnecting) {
            active.meta.audio_enabled = next_audio_enabled;
            active.handle.send(SessionCommand::SetAudioMuted { muted });
            true
        } else {
            false
        }
    };
    if updated {
        let mut saved = state
            .last_session_params
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some((_, saved_meta)) = saved.as_mut() {
            saved_meta.audio_enabled = next_audio_enabled;
        }
    }
}

pub(crate) fn apply_audio_settings_to_cache(
    cache: &mut super::WindowModeCache,
    watch_only: bool,
    enabled: bool,
    mute_host: bool,
    parsed_mode: WindowAudioMode,
) {
    cache.audio_enabled = enabled;
    if !watch_only {
        cache.mute_host = mute_host;
    }
    if enabled {
        cache.audio_mode = parsed_mode;
    }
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

/// 在标准 `L_session -> L_wm_cache` 锁序内原子校验可写活动会话、发送窗口控制帧并同步更新本地缓存，
/// 彻底消除发包与写缓存间隙被 `poller` 抢先消费 `VirtualDisplayError` 引发的回退覆盖竞态。
fn send_ctrl_and_update_cache<R>(
    state: &AppState,
    msg: DisplayControlMsg,
    require_writable: bool,
    on_sent: impl FnOnce(&mut super::WindowModeCache) -> R,
) -> Result<R, String> {
    let slot = state.session.lock().unwrap_or_else(|e| e.into_inner());
    let Some(active) = slot.as_ref().filter(|a| !a.disconnecting) else {
        return Err("当前无活动远控会话".to_string());
    };
    if require_writable && active.watch_only {
        return Err("观看模式为只读，无法执行单应用窗口控制操作".to_string());
    }
    active.handle.send_window_ctrl(msg);
    let mut cache = state
        .window_mode
        .cache
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    Ok(on_sent(&mut cache))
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
    // AUDIO-P0-1：同步解除/恢复底层会话音频静音，使纯单应用无头会话两端音频管线同步激活。
    send_session_audio_muted(&state, !audio_enabled);
    state.dock_proxies.set_audio_muted(!audio_enabled);
    state.dock_proxies.mark_user_initiated_open(&trimmed);
    if let Err(err) = send_ctrl_and_update_cache(
        &state,
        DisplayControlMsg::WindowOpenAppReq {
            app_id: trimmed.clone(),
            display_scheme: scheme,
        },
        true,
        |cache| {
            cache.detached_window_ids.retain(|_, aid| aid != &trimmed);
            if display_scheme.is_some() {
                cache.display_scheme = scheme;
            }
            if scheme == WindowDisplaySchemeMode::VirtualDisplay {
                cache.window_mode_vd_requested = true;
            }
        },
    ) {
        state.window_mode.untrack_desired_app(&trimmed);
        return Err(err);
    }
    let snap = state.window_mode.snapshot_incremental(&state.dock_proxies);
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
    state.window_mode.clear_detached_windows_for_app(&trimmed);
    let _ = send_ctrl_to_active_session(
        &state,
        DisplayControlMsg::WindowCloseAppReq {
            app_id: trimmed,
            quit_app: quit_app.unwrap_or(false),
        },
        true,
    );
    let snap = state.window_mode.snapshot_incremental(&state.dock_proxies);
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
    let parsed_mode = parse_audio_mode(mode.as_deref(), enabled);
    validate_audio_control_for_watch_only(
        is_active_session_watch_only(&state),
        mute_host,
        parsed_mode,
    )?;
    // 若活动会话处于 `watch_only` 并发切换，发送门禁仍拦截 `mute_host: true` 与 `SystemMix`。
    let require_writable = mute_host || parsed_mode == WindowAudioMode::SystemMix;
    let send_res = send_ctrl_to_active_session(
        &state,
        DisplayControlMsg::WindowAudioControl {
            enabled,
            mute_host,
            mode: parsed_mode,
        },
        require_writable,
    );
    if let Err(err) = send_res {
        if require_writable && is_active_session_watch_only(&state) {
            return Err(err);
        }
    }
    // AUDIO-P0-1：同步下发底层会话本地扬声器静音/解静音指令（观看只读模式亦允许开关本地扬声器）。
    send_session_audio_muted(&state, !enabled);
    let watch_only = is_active_session_watch_only(&state);
    {
        let mut cache = state
            .window_mode
            .cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        apply_audio_settings_to_cache(&mut cache, watch_only, enabled, mute_host, parsed_mode);
    }
    state.dock_proxies.set_audio_muted(!enabled);
    let snap = state.window_mode.snapshot_incremental(&state.dock_proxies);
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
    // 在 `L_session -> L_wm_cache` 锁序内原子发包、更新缓存并记录持久化原子意图代次（仅 `!rescue`），
    // 消除与 `poller` 处理 `VirtualDisplayError` 或并发双击之间的状态/意图倒挂竞态。
    let persist_seq = send_ctrl_and_update_cache(
        &state,
        DisplayControlMsg::WindowDisplayScheme {
            scheme: parsed_scheme,
            rescue_to_main: rescue,
        },
        true,
        |cache| {
            cache.display_scheme = parsed_scheme;
            cache.window_mode_vd_requested =
                !rescue && parsed_scheme == WindowDisplaySchemeMode::VirtualDisplay;
            if !rescue {
                Some(
                    state
                        .window_mode
                        .record_display_scheme_pref_intent(parsed_scheme),
                )
            } else {
                None
            }
        },
    )?;
    if let Some(seq) = persist_seq {
        super::persist_window_display_scheme_async_with_seq(&app, seq);
    }
    let snap = state.window_mode.snapshot_incremental(&state.dock_proxies);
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

/// IPC 命令：关闭当前所有已打开的单应用无缝窗口并清理本地 Dock 代理进程（异步阻塞池回收，避免卡顿主线程，Proxy P1-7）。
#[tauri::command]
pub async fn window_mode_close_all(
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
        cache.detached_window_ids.clear();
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
    let proxies = Arc::clone(&state.dock_proxies);
    let had_proxies = tauri::async_runtime::spawn_blocking(move || proxies.shutdown_all_silent())
        .await
        .unwrap_or(false);
    if had_proxies {
        let _ = app.emit("window-mode://active-apps", &Vec::<String>::new());
    }
    super::events::mute_audio_if_idle_tools_only(&state);
    let snap = state.window_mode.snapshot_incremental(&state.dock_proxies);
    let _ = app.emit("window-mode://state", &snap);
    super::events::maybe_disconnect_idle_window_mode_session(&app);
    if had_proxies {
        let app_fin = app.clone();
        let _ = app.run_on_main_thread(move || {
            crate::main_app::finalize_after_child_window_destroyed(&app_fin, "");
        });
    }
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
