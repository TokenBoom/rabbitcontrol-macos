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

/// 全屏桌面控制栏切换 `SetAudioMuted` 时同步对应 `sid` 会话的 `window_mode` 缓存、`dock_proxies` 与宿主 `WindowAudioControl`（P1-2）。
pub(crate) fn sync_window_mode_audio_from_desktop_mute(
    state: &AppState,
    sid: u64,
    handle: &rc_ui::session_bridge::SessionHandle,
    watch_only: bool,
    muted: bool,
) {
    if sid == 0 {
        return;
    }
    let enabled = !muted;
    let eff_watch_only = watch_only || state.dock_proxies.is_watch_only_for_session(sid);
    let (mute_host, mode) = {
        let mut caches = state
            .window_mode
            .caches
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let cache = caches.entry_mut(sid);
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
    state.dock_proxies.set_audio_muted_for_session(sid, muted);
    handle.send_window_ctrl(DisplayControlMsg::WindowAudioControl {
        enabled,
        mute_host,
        mode,
    });
}

fn resolve_window_mode_sid(state: &AppState, explicit_sid: Option<u64>) -> Result<u64, String> {
    if let Some(sid) = explicit_sid.filter(|&s| s > 0) {
        return Ok(sid);
    }
    if let Some(picker_sid) = state.window_mode.picker_session_id() {
        return Ok(picker_sid);
    }
    if let Some(single) = state.single_session_entry() {
        return Ok(single.sid);
    }
    if state.all_session_entries().is_empty() {
        Err("当前无活动远控会话".to_string())
    } else {
        Err("当前存在多个并发远控会话，请指定目标会话 sessionId".to_string())
    }
}

fn resolve_window_mode_sid_allow_empty(
    state: &AppState,
    explicit_sid: Option<u64>,
) -> Result<u64, String> {
    if let Some(sid) = explicit_sid.filter(|&s| s > 0) {
        return Ok(sid);
    }
    if let Some(picker_sid) = state.window_mode.picker_session_id() {
        return Ok(picker_sid);
    }
    if let Some(single) = state.single_session_entry() {
        return Ok(single.sid);
    }
    if state.all_session_entries().is_empty() {
        Ok(0)
    } else {
        Err("当前存在多个并发远控会话，请指定目标会话 sessionId".to_string())
    }
}

fn is_active_session_watch_only(state: &AppState, sid: u64) -> bool {
    if sid == 0 {
        return false;
    }
    if state.dock_proxies.is_watch_only_for_session(sid) {
        return true;
    }
    let Some(entry) = state.get_session_entry(sid) else {
        return false;
    };
    let slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
    slot.active
        .as_ref()
        .is_some_and(|a| !a.disconnecting && a.watch_only)
}

pub(crate) fn send_session_audio_muted(state: &AppState, sid: u64, muted: bool) {
    let next_audio_enabled = !muted;
    let Some(entry) = state.get_session_entry(sid) else {
        return;
    };
    let mut slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
    let mut updated = false;
    if let Some(active) = slot.active.as_mut().filter(|a| !a.disconnecting) {
        active.meta.audio_enabled = next_audio_enabled;
        active.handle.send(SessionCommand::SetAudioMuted { muted });
        updated = true;
    }
    if updated {
        if let Some((_, saved_meta)) = slot.last_session_params.as_mut() {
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

fn send_ctrl_to_session(
    state: &AppState,
    sid: u64,
    msg: DisplayControlMsg,
    require_writable: bool,
) -> Result<(), String> {
    let Some(entry) = state.get_session_entry(sid) else {
        return Err("当前无活动远控会话".to_string());
    };
    let slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
    let Some(active) = slot.active.as_ref().filter(|a| !a.disconnecting) else {
        return Err("当前无活动远控会话".to_string());
    };
    if require_writable && active.watch_only {
        return Err("观看模式为只读，无法执行单应用窗口控制操作".to_string());
    }
    active.handle.send_window_ctrl(msg);
    Ok(())
}

/// 在标准 `entry.state -> window_mode.caches` 锁序内原子校验可写活动会话、发送窗口控制帧并同步更新该会话缓存。
fn send_ctrl_and_update_cache<R>(
    state: &AppState,
    sid: u64,
    msg: DisplayControlMsg,
    require_writable: bool,
    on_sent: impl FnOnce(&mut super::WindowModeCache) -> R,
) -> Result<R, String> {
    let Some(entry) = state.get_session_entry(sid) else {
        return Err("当前无活动远控会话".to_string());
    };
    let slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
    let Some(active) = slot.active.as_ref().filter(|a| !a.disconnecting) else {
        return Err("当前无活动远控会话".to_string());
    };
    if require_writable && active.watch_only {
        return Err("观看模式为只读，无法执行单应用窗口控制操作".to_string());
    }
    active.handle.send_window_ctrl(msg);
    let mut caches = state
        .window_mode
        .caches
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    Ok(on_sent(caches.entry_mut(sid)))
}

/// IPC 命令：查询指定（或当前聚焦）会话的单应用窗口模式完整状态快照（能力、应用列表、缓存图标、已开代理与音频/显示配置）。
#[tauri::command]
pub fn window_mode_get_state(
    session_id: Option<u64>,
    state: State<'_, AppState>,
) -> Result<WindowModeStateSnapshot, String> {
    state.require_unlocked()?;
    state.require_authenticated()?;
    let sid = session_id
        .filter(|&s| s > 0)
        .or_else(|| state.window_mode.picker_session_id())
        .or_else(|| state.single_session_entry().map(|e| e.sid))
        .unwrap_or(0);
    Ok(state
        .window_mode
        .snapshot_for_session(&state.dock_proxies, sid))
}

/// IPC 命令：向指定远控会话请求刷新被控端应用列表。
#[tauri::command]
pub fn window_mode_list_apps(
    session_id: Option<u64>,
    state: State<'_, AppState>,
) -> Result<(), String> {
    state.require_unlocked()?;
    state.require_authenticated()?;
    let sid = resolve_window_mode_sid(&state, session_id)?;
    send_ctrl_to_session(&state, sid, DisplayControlMsg::WindowListAppsReq, false)
}

/// IPC 命令：按批（每批 `<= 8`）向指定远控会话请求应用的静态 PNG 图标。
#[tauri::command]
pub fn window_mode_get_app_icons(
    app_ids: Vec<String>,
    session_id: Option<u64>,
    state: State<'_, AppState>,
) -> Result<(), String> {
    state.require_unlocked()?;
    state.require_authenticated()?;
    let sid = resolve_window_mode_sid(&state, session_id)?;
    let filtered: Vec<String> = app_ids
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if filtered.is_empty() {
        return Ok(());
    }
    for chunk in filtered.chunks(MAX_APP_ICONS_PER_REQUEST) {
        send_ctrl_to_session(
            &state,
            sid,
            DisplayControlMsg::WindowGetAppIconsReq {
                app_ids: chunk.to_vec(),
            },
            false,
        )?;
    }
    Ok(())
}

/// IPC 命令：拉起或共享指定远控会话中指定远端应用的独立无缝窗口（同步下发该会话音频与显示方案偏好）。
#[tauri::command]
pub fn window_mode_open_app(
    app_id: String,
    display_scheme: Option<String>,
    session_id: Option<u64>,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<WindowModeStateSnapshot, String> {
    state.require_unlocked()?;
    state.require_authenticated()?;
    let sid = resolve_window_mode_sid(&state, session_id)?;
    let trimmed = app_id.trim().to_string();
    if trimmed.is_empty() {
        return Err("应用标识不能为空".to_string());
    }
    // P2-1 / P1-R2-1：先在无锁状态下检查代理只读门禁，再校验目标会话存活且非只读（严格遵守锁 DAG）。
    if state.dock_proxies.is_watch_only_for_session(sid) {
        return Err("观看模式为只读，无法执行单应用窗口控制操作".to_string());
    }
    {
        let Some(entry) = state.get_session_entry(sid) else {
            return Err("当前无活动远控会话".to_string());
        };
        let slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(active) = slot.active.as_ref().filter(|a| !a.disconnecting) else {
            return Err("当前无活动远控会话".to_string());
        };
        if active.watch_only {
            return Err("观看模式为只读，无法执行单应用窗口控制操作".to_string());
        }
    }
    let (audio_enabled, mute_host, audio_mode) = {
        let caches = state
            .window_mode
            .caches
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(cache) = caches.get(sid) {
            let eff_audio_mode = if cache.audio_enabled {
                cache.audio_mode
            } else {
                WindowAudioMode::Muted
            };
            (cache.audio_enabled, cache.mute_host, eff_audio_mode)
        } else {
            (true, true, WindowAudioMode::SharedAppsOnly)
        }
    };
    send_ctrl_to_session(
        &state,
        sid,
        DisplayControlMsg::WindowAudioControl {
            enabled: audio_enabled,
            mute_host,
            mode: audio_mode,
        },
        true,
    )?;
    send_session_audio_muted(&state, sid, !audio_enabled);
    state
        .dock_proxies
        .set_audio_muted_for_session(sid, !audio_enabled);
    state
        .dock_proxies
        .mark_user_initiated_open_for_session(sid, &trimmed);
    // 在单次 `entry.state (Level 3) -> window_mode.caches (Level 4)` 临界区内原子解析最终生效的 display_scheme
    //（含 Windows `Some(false)` 强制降级与并发 `VirtualDisplayError`/救窗保护）并下发 `WindowOpenAppReq`，消除 TOCTOU。
    {
        let Some(entry) = state.get_session_entry(sid) else {
            return Err("当前无活动远控会话".to_string());
        };
        let slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(active) = slot.active.as_ref().filter(|a| !a.disconnecting) else {
            return Err("当前无活动远控会话".to_string());
        };
        if active.watch_only {
            return Err("观看模式为只读，无法执行单应用窗口控制操作".to_string());
        }
        let mut caches = state
            .window_mode
            .caches
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let cache = caches.entry_mut(sid);
        let requested = if display_scheme.is_some() {
            parse_display_scheme(display_scheme.as_deref())
        } else {
            cache.display_scheme
        };
        let effective_scheme = if cache.capabilities_received
            && cache.capabilities.supports_window_virtual_display == Some(false)
        {
            WindowDisplaySchemeMode::PhysicalScreen
        } else {
            requested
        };
        active
            .handle
            .send_window_ctrl(DisplayControlMsg::WindowOpenAppReq {
                app_id: trimmed.clone(),
                display_scheme: effective_scheme,
            });
        if !cache.desired_open_apps.iter().any(|id| id == &trimmed) {
            cache.desired_open_apps.push(trimmed.clone());
        }
        cache.detached_window_ids.retain(|_, aid| aid != &trimmed);
        if display_scheme.is_some() {
            cache.display_scheme = effective_scheme;
            cache.display_scheme_auto = false;
            super::bump_display_scheme_rev(cache);
        }
        if effective_scheme == WindowDisplaySchemeMode::VirtualDisplay {
            cache.window_mode_vd_requested = true;
        }
    }
    let snap = state
        .window_mode
        .snapshot_incremental_for_session(&state.dock_proxies, sid);
    let _ = app.emit("window-mode://state", &snap);
    Ok(snap)
}

/// IPC 命令：停止共享指定远控会话中的远端应用（可选请求优雅退出远端应用进程）。
#[tauri::command]
pub fn window_mode_close_app(
    app_id: String,
    quit_app: Option<bool>,
    session_id: Option<u64>,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<WindowModeStateSnapshot, String> {
    state.require_unlocked()?;
    state.require_authenticated()?;
    let sid = resolve_window_mode_sid_allow_empty(&state, session_id)?;
    let trimmed = app_id.trim().to_string();
    if trimmed.is_empty() {
        return Err("应用标识不能为空".to_string());
    }
    if sid != 0 {
        if is_active_session_watch_only(&state, sid) {
            return Err("观看模式为只读，无法执行单应用窗口控制操作".to_string());
        }
        let has_live_active = state.get_session_entry(sid).is_some_and(|e| {
            let slot = e.state.lock().unwrap_or_else(|er| er.into_inner());
            slot.active.as_ref().is_some_and(|a| !a.disconnecting)
        });
        if has_live_active {
            // P0-2：在标准锁序内原子校验可写会话、下发关闭指令并记入本地抑制集防在途拓扑复活。
            let detached_wids = send_ctrl_and_update_cache(
                &state,
                sid,
                DisplayControlMsg::WindowCloseAppReq {
                    app_id: trimmed.clone(),
                    quit_app: quit_app.unwrap_or(false),
                },
                true,
                |cache| super::sink::resolve_proxy_closed_by_user(cache, &trimmed),
            )?;
            for wid in detached_wids {
                state.dock_proxies.unbind_local_window_for_session(sid, wid);
            }
        } else {
            state
                .window_mode
                .untrack_desired_app_for_session(sid, &trimmed);
            state
                .window_mode
                .clear_detached_windows_for_app(sid, &trimmed);
        }
    }
    let snap = state
        .window_mode
        .snapshot_incremental_for_session(&state.dock_proxies, sid);
    let _ = app.emit("window-mode://state", &snap);
    Ok(snap)
}

/// IPC 命令：前置激活指定远控会话下本地对应的独立 Dock 代理窗口，并同步聚焦远端窗口。
#[tauri::command]
pub fn window_mode_focus_app(
    app_id: String,
    window_id: Option<u32>,
    session_id: Option<u64>,
    state: State<'_, AppState>,
) -> Result<bool, String> {
    state.require_unlocked()?;
    state.require_authenticated()?;
    let trimmed = app_id.trim();
    if trimmed.is_empty() {
        return Err("应用标识不能为空".to_string());
    }
    let sid = resolve_window_mode_sid(&state, session_id)?;
    let focused = state
        .dock_proxies
        .activate_and_focus_for_session(sid, trimmed, window_id);
    if let Some(wid) = window_id {
        let _ = send_ctrl_to_session(
            &state,
            sid,
            DisplayControlMsg::WindowFocusReq { window_id: wid },
            true,
        );
    }
    Ok(focused)
}

/// IPC 命令：动态更新指定远控会话的单应用远程音频推送、宿主静音策略与音频采集范围。
#[tauri::command]
pub fn window_mode_set_audio(
    enabled: bool,
    mute_host: bool,
    mode: Option<String>,
    session_id: Option<u64>,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<WindowModeStateSnapshot, String> {
    state.require_unlocked()?;
    state.require_authenticated()?;
    let sid = resolve_window_mode_sid_allow_empty(&state, session_id)?;
    let parsed_mode = parse_audio_mode(mode.as_deref(), enabled);
    validate_audio_control_for_watch_only(
        is_active_session_watch_only(&state, sid),
        mute_host,
        parsed_mode,
    )?;
    let require_writable = mute_host || parsed_mode == WindowAudioMode::SystemMix;
    if sid != 0 {
        let watch_only = is_active_session_watch_only(&state, sid);
        send_ctrl_and_update_cache(
            &state,
            sid,
            DisplayControlMsg::WindowAudioControl {
                enabled,
                mute_host,
                mode: parsed_mode,
            },
            require_writable,
            |cache| {
                apply_audio_settings_to_cache(cache, watch_only, enabled, mute_host, parsed_mode);
            },
        )?;
        send_session_audio_muted(&state, sid, !enabled);
        state
            .dock_proxies
            .set_audio_muted_for_session(sid, !enabled);
    }
    let snap = state
        .window_mode
        .snapshot_incremental_for_session(&state.dock_proxies, sid);
    let _ = app.emit("window-mode://state", &snap);
    Ok(snap)
}

/// IPC 命令：切换指定远控会话的窗口采集显示方案（物理屏直采 vs 虚拟屏隔离）或触发救回主屏。
#[tauri::command]
pub fn window_mode_set_display_scheme(
    scheme: String,
    rescue_to_main: Option<bool>,
    session_id: Option<u64>,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<WindowModeStateSnapshot, String> {
    state.require_unlocked()?;
    state.require_authenticated()?;
    let sid = resolve_window_mode_sid(&state, session_id)?;
    let rescue = rescue_to_main.unwrap_or(false);
    let parsed_scheme = if rescue {
        WindowDisplaySchemeMode::PhysicalScreen
    } else {
        parse_display_scheme(Some(scheme.as_str()))
    };
    // 在标准 `entry.state (Level 3) -> window_mode.caches (Level 4)` 单次锁序内原子校验可写会话、
    // 下发控制消息并记录按设备（或无设备键时全局）持久化意图，杜绝重入死锁与跨设备串台。
    let persist_req = {
        let Some(entry) = state.get_session_entry(sid) else {
            return Err("当前无活动远控会话".to_string());
        };
        let slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(active) = slot.active.as_ref().filter(|a| !a.disconnecting) else {
            return Err("当前无活动远控会话".to_string());
        };
        if active.watch_only {
            return Err("观看模式为只读，无法执行单应用窗口控制操作".to_string());
        }
        let session_device_key =
            rc_ui::app_prefs::normalize_device_window_scheme_key(active.meta.device_key.as_str());
        let mut caches = state
            .window_mode
            .caches
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !rescue
            && parsed_scheme == WindowDisplaySchemeMode::VirtualDisplay
            && caches.get(sid).is_some_and(|c| {
                c.capabilities_received
                    && c.capabilities.supports_window_virtual_display == Some(false)
            })
        {
            return Err(
                "当前被控端虚拟屏未就绪（Windows 需开启后台服务并安装 Parsec VDD 驱动后刷新列表）"
                    .to_string(),
            );
        }
        active
            .handle
            .send_window_ctrl(DisplayControlMsg::WindowDisplayScheme {
                scheme: parsed_scheme,
                rescue_to_main: rescue,
            });
        let effective_dk = session_device_key.or_else(|| {
            caches
                .get(sid)
                .and_then(|c| c.device_key.as_deref())
                .and_then(rc_ui::app_prefs::normalize_device_window_scheme_key)
        });
        {
            let cache = caches.entry_mut(sid);
            cache.display_scheme = parsed_scheme;
            cache.display_scheme_auto = false;
            super::bump_display_scheme_rev(cache);
            if rescue {
                cache.vd_auto_suppressed = true;
            } else {
                cache.display_scheme_explicit = true;
                cache.vd_auto_suppressed = false;
            }
            cache.window_mode_vd_requested =
                !rescue && parsed_scheme == WindowDisplaySchemeMode::VirtualDisplay;
        }
        if !rescue {
            if let Some(dk) = effective_dk {
                let seq = state.window_mode.next_device_display_scheme_seq();
                caches.record_device_scheme_intent(&dk, seq, parsed_scheme);
                Some((Some(dk), seq))
            } else {
                let seq = state
                    .window_mode
                    .record_display_scheme_pref_intent(parsed_scheme);
                Some((None, seq))
            }
        } else {
            None
        }
    };
    if let Some((dk, seq)) = persist_req {
        super::persist_window_display_scheme_async_with_seq_for_device(&app, dk, seq);
    }
    let snap = state
        .window_mode
        .snapshot_incremental_for_session(&state.dock_proxies, sid);
    let _ = app.emit("window-mode://state", &snap);
    Ok(snap)
}

/// IPC 命令：一键将指定远控会话虚拟屏中的全部共享窗口救回主物理显示器并释放隔离虚拟屏。
#[tauri::command]
pub fn window_mode_rescue_windows(
    session_id: Option<u64>,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<WindowModeStateSnapshot, String> {
    window_mode_set_display_scheme(
        "physical_screen".to_string(),
        Some(true),
        session_id,
        app,
        state,
    )
}

/// IPC 命令：仅关闭指定远控会话下已打开的单应用无缝窗口并清理其独立 Dock 代理（不影响其他设备并发单应用窗口，Proxy P1-7）。
#[tauri::command]
pub async fn window_mode_close_all(
    session_id: Option<u64>,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<WindowModeStateSnapshot, String> {
    state.require_unlocked()?;
    state.require_authenticated()?;
    let sid = resolve_window_mode_sid_allow_empty(&state, session_id)?;
    if sid == 0 {
        let snap = state
            .window_mode
            .snapshot_incremental_for_session(&state.dock_proxies, 0);
        return Ok(snap);
    }
    // P0-1：记入全部当前拓扑窗口至 `detached_window_ids` 并清空本地拓扑，防止 watch_only 或在途拓扑包复活代理；
    // 同时保留 `dock_proxies` 会话元数据与 `watch_only` 门禁（使用 `close_all_proxies_for_session_silent` 而非销毁会话）。
    let apps = {
        let mut caches = state
            .window_mode
            .caches
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(cache) = caches.get_mut(sid) {
            let mut affected = std::mem::take(&mut cache.desired_open_apps);
            for w in cache.topology.drain(..) {
                cache
                    .detached_window_ids
                    .insert(w.window_id, w.app_id.clone());
                if !affected.iter().any(|id| id == &w.app_id) {
                    affected.push(w.app_id);
                }
            }
            affected
        } else {
            Vec::new()
        }
    };
    if !is_active_session_watch_only(&state, sid) {
        for app_id in apps {
            let _ = send_ctrl_to_session(
                &state,
                sid,
                DisplayControlMsg::WindowCloseAppReq {
                    app_id,
                    quit_app: false,
                },
                true,
            );
        }
    }
    let proxies = Arc::clone(&state.dock_proxies);
    let had_proxies = tauri::async_runtime::spawn_blocking(move || {
        proxies.close_all_proxies_for_session_silent(sid)
    })
    .await
    .unwrap_or(false);
    if had_proxies {
        let _ = app.emit(
            "window-mode://active-apps",
            serde_json::json!({
                "sessionId": sid,
                "apps": Vec::<String>::new(),
            }),
        );
    }
    super::events::mute_audio_if_idle_tools_only(&state, sid);
    let snap = state
        .window_mode
        .snapshot_incremental_for_session(&state.dock_proxies, sid);
    let _ = app.emit("window-mode://state", &snap);
    let app_idle = app.clone();
    let _ = tauri::async_runtime::spawn_blocking(move || {
        super::events::maybe_disconnect_idle_window_mode_session(&app_idle, sid);
    })
    .await;
    if had_proxies {
        let app_fin = app.clone();
        let _ = app.run_on_main_thread(move || {
            crate::main_app::finalize_after_child_window_destroyed(&app_fin, "");
        });
    }
    Ok(snap)
}

/// IPC 命令：同步前端单应用窗口选择器的开合与目标 `sid` 绑定态；关闭或切换目标设备时在阻塞池自动检查并断开旧目标的空闲无头会话。
#[tauri::command]
pub async fn window_mode_set_picker_open(
    open: bool,
    session_id: Option<u64>,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<(), String> {
    state.require_unlocked()?;
    state.require_authenticated()?;
    if let Some(prev_sid) = state.window_mode.set_picker_open(open, session_id) {
        let app_idle = app.clone();
        let _ = tauri::async_runtime::spawn_blocking(move || {
            super::events::maybe_disconnect_idle_window_mode_session(&app_idle, prev_sid);
        })
        .await;
    }
    if open {
        let eval_sid = session_id
            .filter(|&s| s > 0)
            .or_else(|| state.window_mode.picker_session_id())
            .or_else(|| state.single_session_entry().map(|e| e.sid));
        if let Some(sid) = eval_sid {
            crate::commands::auto_unlock::evaluate_auto_unlock_for_session(&app, &state, sid);
        }
    }
    Ok(())
}
