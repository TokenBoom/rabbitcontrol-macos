//! 单应用窗口模式安全控制（防窥模式 / 被控静音 / 断开自动锁屏 / 立即锁屏 / 本人密码解锁桌面）
//! 与独立代理窗口的单一真相源同步逻辑。

#![deny(unsafe_code)]
#![deny(missing_docs)]

use std::time::Duration;

use rc_dock_proxy_macos::ProxySecurityState;
use rc_ui::app_prefs::{self, PrivacyPrefsPatch};
use rc_ui::display_ctrl::{DesktopUnlockPrivacyConfig, DisplayControlMsg};
use tauri::{AppHandle, Emitter, Manager, WebviewWindow};

use crate::commands;
use crate::state::AppState;
use crate::window::labels::{resolve_command_session_id, WindowLabel};

/// 前端查询的单应用安全面板初始配置快照（含已保存的自定义防窥屏保 Data URL）。
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowModeSecurityConfig {
    /// 持久化保存的防窥模式（`"off"` | `"privacy"` | `"black"`）。
    pub saved_privacy_mode: String,
    /// 持久化保存的防窥预设 ID（`"preset-1"`..`"preset-6"` | `"custom"`）。
    pub saved_privacy_preset: String,
    /// 已保存的自定义隐私屏保图片 Data URL（若存在）。
    pub custom_image_data_url: Option<String>,
    /// 持久化保存的被控端静音运行开关。
    pub saved_host_muted: bool,
    /// 持久化保存的远控结束后恢复被控端声音开关。
    pub saved_restore_audio_on_exit: bool,
    /// 持久化保存的断开自动锁屏开关。
    pub saved_lock_on_exit: bool,
    /// 当前会话对应的设备是否已在登录钥匙串记住系统登录密码。
    pub has_saved_password: bool,
}

/// 根据指定 `sid` 会话的 `window_mode` 缓存与本地 `prefs` 构造广播给该会话代理进程的安全状态摘要。
#[must_use]
pub(crate) fn build_proxy_security_state_for_session(
    st: &AppState,
    sid: u64,
) -> ProxySecurityState {
    let (prefs_lock, prefs_restore) = {
        let p = st.prefs.lock().unwrap_or_else(|e| e.into_inner());
        (p.lock_on_exit, p.host_restore_audio_on_exit)
    };
    let watch_only = st.dock_proxies.is_watch_only_for_session(sid);
    let caches = st
        .window_mode
        .caches
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(cache) = caches.get(sid) {
        ProxySecurityState {
            privacy_mode: cache.privacy_mode.clone(),
            privacy_preset: cache.privacy_preset.clone(),
            privacy_supported: cache.privacy_supported,
            host_muted: cache.host_system_muted,
            restore_audio_on_exit: cache.host_restore_audio_on_exit,
            lock_on_exit: prefs_lock,
            transport_label: cache.transport_label.clone(),
            peer_fingerprint: cache.peer_fingerprint.clone(),
            can_desktop_unlock: cache.supports_desktop_unlock && !watch_only,
        }
    } else {
        ProxySecurityState {
            privacy_mode: "off".to_string(),
            privacy_preset: "preset-1".to_string(),
            privacy_supported: true,
            host_muted: false,
            restore_audio_on_exit: prefs_restore,
            lock_on_exit: prefs_lock,
            transport_label: String::new(),
            peer_fingerprint: None,
            can_desktop_unlock: false,
        }
    }
}

/// 将指定 `sid` 会话的最新安全配置同步到该会话缓存、该会话全部活跃代理以及主前端 `"window-mode://state"`。
pub(crate) fn sync_security_state_for_session(app: &AppHandle, st: &AppState, sid: u64) {
    if sid == 0 {
        return;
    }
    let lock_on_exit = st
        .prefs
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .lock_on_exit;
    {
        let mut caches = st
            .window_mode
            .caches
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(cache) = caches.get_mut(sid) {
            cache.lock_on_exit = lock_on_exit;
        }
    }
    let proxy_sec = build_proxy_security_state_for_session(st, sid);
    st.dock_proxies
        .set_security_state_for_session(sid, proxy_sec);
    let snap = st
        .window_mode
        .snapshot_incremental_for_session(&st.dock_proxies, sid);
    let _ = app.emit("window-mode://state", &snap);
}

/// 将全局安全偏好变更（断开自动锁屏 / 退出恢复被控声音）同步到全部活动会话的 `window_mode` 缓存、
/// 全部活跃独立代理窗口、全屏会话窗以及主前端 `"window-mode://state"`。
pub(crate) fn sync_security_state_everywhere(app: &AppHandle, st: &AppState) {
    let (lock_on_exit, restore_audio) = {
        let p = st.prefs.lock().unwrap_or_else(|e| e.into_inner());
        (p.lock_on_exit, p.host_restore_audio_on_exit)
    };
    let mut sids: Vec<u64> = st
        .all_session_entries()
        .into_iter()
        .map(|e| e.sid)
        .collect();
    {
        let mut caches = st
            .window_mode
            .caches
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for (&sid, cache) in &mut caches.by_sid {
            cache.lock_on_exit = lock_on_exit;
            cache.host_restore_audio_on_exit = restore_audio;
            if sid != 0 {
                sids.push(sid);
            }
        }
    }
    sids.sort_unstable();
    sids.dedup();
    crate::main_app::emit_router::emit_lock_on_exit_pref_to_sessions(app, lock_on_exit);
    if sids.is_empty() {
        let mut snap = st
            .window_mode
            .snapshot_incremental_for_session(&st.dock_proxies, 0);
        snap.lock_on_exit = lock_on_exit;
        snap.host_restore_audio_on_exit = restore_audio;
        let _ = app.emit("window-mode://state", &snap);
        return;
    }
    for sid in sids {
        let proxy_sec = build_proxy_security_state_for_session(st, sid);
        st.dock_proxies
            .set_security_state_for_session(sid, proxy_sec);
        let snap = st
            .window_mode
            .snapshot_incremental_for_session(&st.dock_proxies, sid);
        let _ = app.emit("window-mode://state", &snap);
    }
}

/// 代理进程点击安全菜单切换防窥模式时由后台线程池执行（严格路由至发起代理所属 `sid`）。
pub(crate) fn handle_proxy_set_privacy_mode(app: &AppHandle, sid: u64, mode: String) {
    let st = app.state::<AppState>();
    if sid == 0 || st.is_client_locked() || st.dock_proxies.is_watch_only_for_session(sid) {
        return;
    }
    let norm_mode = match mode.trim() {
        "privacy" => "privacy".to_string(),
        "black" => "black".to_string(),
        _ => "off".to_string(),
    };
    let preset = {
        let p = st.prefs.lock().unwrap_or_else(|e| e.into_inner());
        if p.privacy_preset.trim().is_empty() {
            "preset-1".to_string()
        } else {
            p.privacy_preset.clone()
        }
    };
    let app_bg = app.clone();
    tauri::async_runtime::spawn(async move {
        if let Err(err) = commands::session_controls::set_session_privacy_mode_for_sid(
            sid,
            norm_mode,
            Some(preset),
            None,
            Some(true),
            app_bg,
        )
        .await
        {
            eprintln!("[rc-ui] 代理安全菜单切换防窥模式失败: {err}");
        }
    });
}

/// 代理进程点击安全菜单切换被控端静音运行（严格路由至发起代理所属 `sid`）。
pub(crate) fn handle_proxy_toggle_host_mute(app: &AppHandle, sid: u64) {
    let st = app.state::<AppState>();
    if sid == 0 || st.is_client_locked() || st.dock_proxies.is_watch_only_for_session(sid) {
        return;
    }
    let (next_muted, restore_on_exit) = {
        let cur_muted = st
            .window_mode
            .caches
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(sid)
            .is_some_and(|c| c.host_system_muted);
        let restore = st
            .prefs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .host_restore_audio_on_exit;
        (!cur_muted, restore)
    };
    let app_bg = app.clone();
    tauri::async_runtime::spawn(async move {
        if let Err(err) = commands::session_controls::set_session_host_mute_for_sid(
            sid,
            next_muted,
            Some(restore_on_exit),
            Some(true),
            app_bg,
        )
        .await
        {
            eprintln!("[rc-ui] 代理安全菜单切换被控端静音失败: {err}");
        }
    });
}

/// 代理进程点击安全菜单切换「断开后自动锁屏」（校验发起会话 `sid` 非只读后更新全局偏好并广播至所有活跃会话）。
pub(crate) fn handle_proxy_toggle_lock_on_exit(app: &AppHandle, sid: u64) {
    let st = app.state::<AppState>();
    if sid == 0
        || st.require_unlocked().is_err()
        || st.require_authenticated().is_err()
        || st.dock_proxies.is_watch_only_for_session(sid)
    {
        return;
    }
    let app_bg = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app_bg.state::<AppState>();
        {
            let prefs_path = app_prefs::default_prefs_path();
            let _io = state
                .prefs_io_lock
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if state.require_unlocked().is_err()
                || state.require_authenticated().is_err()
                || state.dock_proxies.is_watch_only_for_session(sid)
                || crate::commands::session_controls::ensure_session_not_watch_only(
                    &state,
                    sid,
                    "修改断开自动锁屏设置",
                )
                .is_err()
            {
                return;
            }
            let Ok(_fl) =
                rc_ui::file_lock::acquire_file_lock_or_err(&prefs_path, Duration::from_secs(3))
            else {
                eprintln!("[rc-ui] 代理安全菜单切换断开自动锁屏获取文件锁超时，跳过本次写盘");
                return;
            };
            let mut next = if state.is_service_proxy() && prefs_path.exists() {
                app_prefs::load_from_path(&prefs_path)
            } else {
                state
                    .prefs
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone()
            };
            // P1-6：在 `prefs_io_lock` + 文件锁内就地翻转，消除并发双击或外部配置更新引起的 RMW 丢更新。
            next.lock_on_exit = !next.lock_on_exit;
            if let Err(err) = app_prefs::save_to_path(&prefs_path, &next) {
                eprintln!("[rc-ui] 代理安全菜单保存断开自动锁屏失败: {err}");
                return;
            }
            *state.prefs.lock().unwrap_or_else(|e| e.into_inner()) = next;
        }
        sync_security_state_everywhere(&app_bg, &state);
    });
}

/// 代理进程点击安全菜单「立即锁定被控端屏幕」（严格路由至发起代理所属 `sid`）。
pub(crate) fn handle_proxy_lock_remote_screen(app: &AppHandle, sid: u64) {
    let st = app.state::<AppState>();
    if sid == 0 || st.is_client_locked() || st.dock_proxies.is_watch_only_for_session(sid) {
        return;
    }
    let Some(entry) = st.get_session_entry(sid) else {
        return;
    };
    let mut slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
    let has_active = slot
        .active
        .as_ref()
        .is_some_and(|a| !a.disconnecting && !a.watch_only);
    if has_active {
        slot.auto_unlock.on_user_locked_remote_screen();
    }
    if let Some(active) = slot
        .active
        .as_ref()
        .filter(|a| !a.disconnecting && !a.watch_only)
    {
        active
            .handle
            .send_display_ctrl(DisplayControlMsg::LockScreen);
    }
}

/// 代理进程点击「配置隐私屏保样式…」或锁屏横幅「输入密码解锁」：前置主窗并发射携带 `sessionId` 的前端导航事件。
pub(crate) fn handle_proxy_open_main_prompt(app: &AppHandle, sid: u64, event_name: &'static str) {
    let st = app.state::<AppState>();
    if sid == 0 || st.is_client_locked() || st.dock_proxies.is_watch_only_for_session(sid) {
        return;
    }
    let app_ui = app.clone();
    let _ = app.run_on_main_thread(move || {
        let st_ui = app_ui.state::<AppState>();
        if st_ui.is_client_locked() || st_ui.dock_proxies.is_watch_only_for_session(sid) {
            return;
        }
        commands::show_and_focus_main_window(&app_ui);
        let _ = app_ui.emit_to("main", event_name, serde_json::json!({ "sessionId": sid }));
    });
}

fn build_privacy_after_unlock_config(
    state: &AppState,
    enable_privacy_after: bool,
    requested_mode: Option<&str>,
) -> Option<DesktopUnlockPrivacyConfig> {
    if !enable_privacy_after {
        return None;
    }
    let (saved_mode, saved_preset, custom_fname) = {
        let p = state.prefs.lock().unwrap_or_else(|e| e.into_inner());
        (
            p.privacy_mode.clone(),
            p.privacy_preset.clone(),
            p.privacy_custom_image.clone(),
        )
    };
    let mode = match requested_mode.map(str::trim) {
        Some("privacy") => "privacy".to_string(),
        Some("black") => "black".to_string(),
        _ => match saved_mode.as_str() {
            "black" => "black".to_string(),
            _ => "privacy".to_string(),
        },
    };
    let preset = if saved_preset.trim().is_empty() {
        "preset-1".to_string()
    } else {
        saved_preset
    };
    let custom_image_base64 = if mode == "privacy" && preset == "custom" {
        let dir = app_prefs::default_privacy_dir();
        custom_fname
            .and_then(|f| app_prefs::load_privacy_custom_image(&dir, &f))
            .map(|raw| rc_client_core::display_ctrl::base64_encode(&raw))
    } else {
        None
    };
    Some(DesktopUnlockPrivacyConfig {
        mode,
        preset,
        custom_image_base64,
    })
}

fn resolve_security_target_sid(state: &AppState, session_id: Option<u64>) -> Option<u64> {
    session_id
        .filter(|&s| s > 0)
        .or_else(|| state.window_mode.picker_session_id())
        .or_else(|| state.single_session_entry().map(|e| e.sid))
}

/// 校验调用窗口的会话归属权威：
/// - 会话绑定子窗（`session-{sid}` 等）严格锁定自身 `sid` 并拒绝跨会话越权；
/// - 仅 `"main"` 主窗口允许使用 `picker_session_id` / 单会话回退解析；
/// - `"settings"` 或未知窗口标签 fail-closed 拒绝调用。
fn resolve_window_security_target_sid(
    window: &WebviewWindow,
    state: &AppState,
    session_id: Option<u64>,
) -> Result<Option<u64>, String> {
    match WindowLabel::parse(window.label()) {
        Some(WindowLabel::Main) => Ok(resolve_security_target_sid(state, session_id)),
        Some(label) if label.sid().is_some() => {
            resolve_command_session_id(window, session_id).map(Some)
        }
        _ => Err("当前窗口无权调用会话安全控制命令".to_string()),
    }
}

fn active_device_key_if_desktop_unlock_allowed(
    state: &AppState,
    resolved_sid: Option<u64>,
) -> Option<(String, Option<String>)> {
    let sid = resolved_sid?;
    let entry = state.get_session_entry(sid)?;
    let guard = entry.state.lock().unwrap_or_else(|e| e.into_inner());
    let active = guard
        .active
        .as_ref()
        .filter(|a| !a.disconnecting && !a.watch_only)?;
    let allowed = active
        .host_screen_state
        .as_ref()
        .is_some_and(|s| s.supports_desktop_unlock && !s.login_window);
    if !allowed {
        return None;
    }
    commands::auto_unlock::session_cred_keys(active)
}

/// IPC 命令：读取应用窗口安全面板所需的偏好设置、自定义屏保缩略图与钥匙串记忆状态。
#[tauri::command]
pub async fn window_mode_get_security_config(
    window: WebviewWindow,
    session_id: Option<u64>,
    app: AppHandle,
) -> Result<WindowModeSecurityConfig, String> {
    let target_sid = {
        let st = app.state::<AppState>();
        st.require_unlocked()?;
        st.require_authenticated()?;
        resolve_window_security_target_sid(&window, &st, session_id)?
    };
    let app_bg = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app_bg.state::<AppState>();
        let (
            saved_privacy_mode,
            saved_privacy_preset,
            custom_fname,
            saved_host_muted,
            saved_restore_audio_on_exit,
            saved_lock_on_exit,
        ) = {
            let p = state.prefs.lock().unwrap_or_else(|e| e.into_inner());
            (
                p.privacy_mode.clone(),
                p.privacy_preset.clone(),
                p.privacy_custom_image.clone(),
                p.host_mute_on_connect,
                p.host_restore_audio_on_exit,
                p.lock_on_exit,
            )
        };
        let custom_image_data_url = custom_fname.and_then(|fname| {
            let dir = app_prefs::default_privacy_dir();
            let raw = app_prefs::load_privacy_custom_image(&dir, &fname)?;
            let mime = if fname.ends_with(".png") {
                "image/png"
            } else {
                "image/jpeg"
            };
            let b64 = rc_client_core::display_ctrl::base64_encode(&raw);
            Some(format!("data:{mime};base64,{b64}"))
        });
        let has_saved_password = active_device_key_if_desktop_unlock_allowed(&state, target_sid)
            .is_some_and(|(canonical, legacy)| {
                state
                    .keychain
                    .has_password_with_fallback(&canonical, legacy.as_deref())
            });
        Ok(WindowModeSecurityConfig {
            saved_privacy_mode,
            saved_privacy_preset,
            custom_image_data_url,
            saved_host_muted,
            saved_restore_audio_on_exit,
            saved_lock_on_exit,
            has_saved_password,
        })
    })
    .await
    .map_err(|e| format!("读取安全配置任务异常：{e}"))?
}

/// IPC 命令：在应用窗口界面提交被控端系统密码直接解锁物理桌面（仅限本人账号自控）。
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn window_mode_unlock_desktop(
    window: WebviewWindow,
    password: String,
    username: Option<String>,
    remember: bool,
    enable_privacy_after: bool,
    privacy_mode_after: Option<String>,
    session_id: Option<u64>,
    app: AppHandle,
) -> Result<(), String> {
    let mut password = zeroize::Zeroizing::new(password);
    let target_sid = {
        let st = app.state::<AppState>();
        st.require_unlocked()?;
        st.require_authenticated()?;
        resolve_window_security_target_sid(&window, &st, session_id)?
    };
    if password.is_empty() || password.len() > 512 {
        return Err("系统密码不能为空且长度不能超过 512 字节".to_string());
    }
    let clean_username = username
        .map(|u| u.trim().to_string())
        .filter(|u| !u.is_empty());

    let app_bg = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app_bg.state::<AppState>();
        let Some(sid) = target_sid else {
            return Err("请先建立远控会话".to_string());
        };
        let Some(entry) = state.get_session_entry(sid) else {
            return Err("请先建立远控会话".to_string());
        };
        let privacy_cfg = build_privacy_after_unlock_config(
            &state,
            enable_privacy_after,
            privacy_mode_after.as_deref(),
        );
        let mut guard = entry.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(active) = guard.active.as_mut() else {
            return Err("请先建立远控会话".to_string());
        };
        if active.disconnecting || !active.handle.is_running() {
            return Err("请先建立远控会话".to_string());
        }
        if active.watch_only {
            return Err("当前为只读观看模式，无法远程解锁桌面".to_string());
        }
        let can_unlock = active
            .host_screen_state
            .as_ref()
            .is_some_and(|s| s.supports_desktop_unlock && !s.login_window);
        if !can_unlock {
            return Err(
                "当前会话不支持远程密码解锁桌面（仅限本人账号自控且非登录前界面）".to_string(),
            );
        }
        if active.desktop_unlock_in_flight || active.desktop_unlock_auto_in_flight {
            return Err("正在解锁被控端桌面，请稍候".to_string());
        }

        if let Some((canonical_dk, _)) = commands::auto_unlock::session_cred_keys(active) {
            if remember {
                active.pending_desktop_remember = Some((
                    zeroize::Zeroizing::new(canonical_dk),
                    zeroize::Zeroizing::new((*password).clone()),
                ));
            } else {
                active.clear_pending_desktop_remember();
            }
        } else {
            active.clear_pending_desktop_remember();
        }
        let next_seq = entry.next_desktop_unlock_seq();
        active.desktop_unlock_in_flight = true;
        active.desktop_unlock_auto_in_flight = false;
        active.desktop_unlock_seq = next_seq;
        if let Err(err) = active.handle.submit_desktop_unlock(
            std::mem::take(&mut *password),
            clean_username,
            privacy_cfg,
        ) {
            active.desktop_unlock_in_flight = false;
            active.clear_pending_desktop_remember();
            return Err(err);
        }
        Ok(())
    })
    .await
    .map_err(|e| format!("提交桌面解锁任务异常：{e}"))?
}

/// IPC 命令：使用本机登录钥匙串中已保存的设备系统密码一键解锁被控端桌面（密码绝不暴露给前端）。
#[tauri::command]
pub async fn window_mode_unlock_desktop_with_saved_password(
    window: WebviewWindow,
    username: Option<String>,
    enable_privacy_after: bool,
    privacy_mode_after: Option<String>,
    session_id: Option<u64>,
    app: AppHandle,
) -> Result<bool, String> {
    let target_sid = {
        let st = app.state::<AppState>();
        st.require_unlocked()?;
        st.require_authenticated()?;
        resolve_window_security_target_sid(&window, &st, session_id)?
    };
    let clean_username = username
        .map(|u| u.trim().to_string())
        .filter(|u| !u.is_empty());

    let (sid, handle_gen, seq, device_key, legacy_dk, fallback_user, keychain) = {
        let state = app.state::<AppState>();
        let Some(sid) = target_sid else {
            return Err("请先建立远控会话".to_string());
        };
        let Some(entry) = state.get_session_entry(sid) else {
            return Err("请先建立远控会话".to_string());
        };
        let mut guard = entry.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(active) = guard.active.as_mut() else {
            return Err("请先建立远控会话".to_string());
        };
        if active.disconnecting || !active.handle.is_running() {
            return Err("请先建立远控会话".to_string());
        }
        if active.watch_only {
            return Err("当前为只读观看模式，无法远程解锁桌面".to_string());
        }
        let can_unlock = active
            .host_screen_state
            .as_ref()
            .is_some_and(|s| s.supports_desktop_unlock && !s.login_window);
        if !can_unlock {
            return Err(
                "当前会话不支持远程密码解锁桌面（仅限本人账号自控且非登录前界面）".to_string(),
            );
        }
        if active.desktop_unlock_in_flight || active.desktop_unlock_auto_in_flight {
            return Err("正在解锁被控端桌面，请稍候".to_string());
        }
        let Some((dk, legacy_dk)) = commands::auto_unlock::session_cred_keys(active) else {
            return Ok(false);
        };
        let next_seq = entry.next_desktop_unlock_seq();
        active.clear_pending_desktop_remember();
        active.desktop_unlock_seq = next_seq;
        active.desktop_unlock_in_flight = true;
        active.desktop_unlock_auto_in_flight = true;
        (
            sid,
            active.handle_gen,
            next_seq,
            dk,
            legacy_dk,
            active
                .host_screen_state
                .as_ref()
                .and_then(|s| s.username.clone()),
            state.keychain.clone(),
        )
    };

    let app_bg = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let loaded = keychain.load_password_with_fallback(&device_key, legacy_dk.as_deref());
        let state = app_bg.state::<AppState>();
        let privacy_cfg = build_privacy_after_unlock_config(
            &state,
            enable_privacy_after,
            privacy_mode_after.as_deref(),
        );
        let Some(entry) = state.get_session_entry(sid) else {
            return Ok(false);
        };
        let mut guard = entry.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(active) = guard.active.as_mut() else {
            return Ok(false);
        };
        // P0-5：严格核验 `(sid, handle_gen, seq)` 三元组，杜绝同槽位自动重连 ABA 串发凭据。
        if active.id != sid
            || active.handle_gen != handle_gen
            || active.desktop_unlock_seq != seq
            || !active.desktop_unlock_auto_in_flight
        {
            return Ok(false);
        }
        let still_can_unlock = active
            .host_screen_state
            .as_ref()
            .is_some_and(|s| s.locked && s.supports_desktop_unlock && !s.login_window);
        if active.disconnecting
            || !active.handle.is_running()
            || active.watch_only
            || !still_can_unlock
        {
            active.desktop_unlock_in_flight = false;
            active.desktop_unlock_auto_in_flight = false;
            return Ok(false);
        }
        match loaded {
            Ok(Some(pw)) => {
                if let Err(err) = active.handle.submit_desktop_unlock(
                    (*pw).clone(),
                    clean_username.or(fallback_user),
                    privacy_cfg,
                ) {
                    active.desktop_unlock_in_flight = false;
                    active.desktop_unlock_auto_in_flight = false;
                    return Err(err);
                }
                Ok(true)
            }
            Ok(None) => {
                active.desktop_unlock_in_flight = false;
                active.desktop_unlock_auto_in_flight = false;
                Ok(false)
            }
            Err(err) => {
                active.desktop_unlock_in_flight = false;
                active.desktop_unlock_auto_in_flight = false;
                Err(format!("读取钥匙串密码失败：{err}"))
            }
        }
    })
    .await
    .map_err(|e| format!("钥匙串解锁任务异常：{e}"))?
}

/// IPC 命令：保存「断开后自动锁屏」偏好并同步更新全屏窗、应用选择器与全部独立代理窗口。
#[tauri::command]
pub async fn window_mode_set_lock_on_exit(
    window: WebviewWindow,
    enabled: bool,
    session_id: Option<u64>,
    app: AppHandle,
) -> Result<bool, String> {
    let target_sid = {
        let st = app.state::<AppState>();
        st.require_unlocked()?;
        st.require_authenticated()?;
        let sid = resolve_window_security_target_sid(&window, &st, session_id)?;
        if let Some(sid) = sid {
            commands::session_controls::ensure_session_not_watch_only(
                &st,
                sid,
                "断开自动锁屏设置",
            )?;
        }
        sid
    };
    let app_bg = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app_bg.state::<AppState>();
        if let Some(sid) = target_sid {
            commands::session_controls::ensure_session_not_watch_only(
                &state,
                sid,
                "断开自动锁屏设置",
            )?;
        }
        {
            let prefs_path = app_prefs::default_prefs_path();
            let _io = state
                .prefs_io_lock
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let _fl =
                rc_ui::file_lock::acquire_file_lock_or_err(&prefs_path, Duration::from_secs(3))?;
            let mut next = if state.is_service_proxy() && prefs_path.exists() {
                app_prefs::load_from_path(&prefs_path)
            } else {
                state
                    .prefs
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone()
            };
            next.lock_on_exit = enabled;
            let _ = next.apply_privacy_patch(PrivacyPrefsPatch {
                privacy_mode: None,
                privacy_preset: None,
                host_mute_on_connect: None,
                host_restore_audio_on_exit: None,
            });
            app_prefs::save_to_path(&prefs_path, &next)?;
            *state.prefs.lock().unwrap_or_else(|e| e.into_inner()) = next;
        }
        sync_security_state_everywhere(&app_bg, &state);
        Ok(enabled)
    })
    .await
    .map_err(|e| format!("保存断开自动锁屏设置任务异常：{e}"))?
}
