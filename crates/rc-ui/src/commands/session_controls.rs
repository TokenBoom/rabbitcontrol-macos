//! 防窥隐私幕布、被控端静音、外设快捷键与虚拟显示器 IPC 命令。

use std::sync::Arc;
use std::time::Duration;

use rc_ui::app_prefs::{self, AppPrefs};
use rc_ui::config_paths;
use tauri::{AppHandle, Manager, State};

use crate::state::AppState;

use super::server_prefs::sanitize_app_prefs_for_ui;

/// 将 `data:image/<mime>;base64,<payload>` 解析为 `(ext, raw_bytes)` 并限制大小在 320 KiB 内。
fn decode_privacy_data_url(data_url: &str) -> Result<(String, Vec<u8>), String> {
    let trimmed = data_url.trim();
    let Some(rest) = trimmed.strip_prefix("data:") else {
        return Err("图片数据格式无效，缺少 data: 前缀".to_string());
    };
    let Some((header, b64)) = rest.split_once(',') else {
        return Err("图片数据格式无效，缺少 base64 分隔符".to_string());
    };
    if !header.ends_with(";base64") {
        return Err("仅支持 Base64 编码的 JPEG/PNG/WebP 图片".to_string());
    }
    let mime = header
        .trim_end_matches(";base64")
        .trim()
        .to_ascii_lowercase();
    let ext = match mime.as_str() {
        "image/jpeg" | "image/jpg" => "jpg",
        "image/png" => "png",
        "image/webp" => "webp",
        _ => return Err("仅支持 JPEG、PNG 或 WebP 图片".to_string()),
    };
    let raw = rc_client_core::display_ctrl::base64_decode(b64.trim())
        .ok_or_else(|| "图片 Base64 解码失败".to_string())?;
    if raw.is_empty() {
        return Err("图片内容不能为空".to_string());
    }
    if raw.len() > 320 * 1024 {
        return Err("自定义屏保图片压缩后不能超过 320 KiB".to_string());
    }
    Ok((ext.to_string(), raw))
}

fn privacy_file_to_data_url(filename: &str) -> Option<String> {
    let dir = app_prefs::default_privacy_dir();
    let bytes = app_prefs::load_privacy_custom_image(&dir, filename)?;
    let mime = if bytes.starts_with(&[0x89, b'P', b'N', b'G']) {
        "image/png"
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        "image/webp"
    } else {
        "image/jpeg"
    };
    let b64 = rc_client_core::display_ctrl::base64_encode(&bytes);
    Some(format!("data:{mime};base64,{b64}"))
}

/// IPC 命令：读取本机已保存的自定义隐私屏保图片（返回 Data URL）。
#[tauri::command]
pub fn get_privacy_custom_image(state: State<'_, AppState>) -> Option<String> {
    let fname = state
        .prefs
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .privacy_custom_image
        .clone()?;
    privacy_file_to_data_url(&fname)
}

/// IPC 命令：保存并持久化用户选择的自定义隐私屏保图片（返回 Data URL）。
#[tauri::command]
pub fn save_privacy_custom_image(
    data_url: String,
    state: State<'_, AppState>,
) -> Result<String, String> {
    state.require_unlocked()?;
    state.require_authenticated()?;
    let (_ext, raw) = decode_privacy_data_url(&data_url)?;
    let dir = app_prefs::default_privacy_dir();
    let filename = app_prefs::save_privacy_custom_image(&dir, &raw)?;
    let prefs_path = app_prefs::default_prefs_path();
    {
        let _io = state
            .prefs_io_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _file_lock = config_paths::acquire_file_lock(&prefs_path, Duration::from_secs(3));
        let mut prefs = state.prefs.lock().unwrap_or_else(|e| e.into_inner());
        if state.is_service_proxy() && prefs_path.exists() {
            *prefs = app_prefs::load_from_path(&prefs_path);
        }
        let prev = prefs.clone();
        prefs.privacy_custom_image = Some(filename.clone());
        if let Err(err) = app_prefs::save_to_path(&prefs_path, &prefs) {
            *prefs = prev;
            return Err(err);
        }
    }
    privacy_file_to_data_url(&filename).ok_or_else(|| "保存隐私屏保图片后读取失败".to_string())
}

/// 校验当前不存在处于活动态的观看模式会话；观看模式下禁止修改任何被控端设置。
pub(crate) fn ensure_active_session_not_watch_only(
    state: &AppState,
    action_label: &str,
) -> Result<(), String> {
    let slot = state.session.lock().unwrap_or_else(|e| e.into_inner());
    if slot
        .as_ref()
        .is_some_and(|active| !active.disconnecting && active.watch_only)
    {
        return Err(format!("观看模式下不可修改被控端{action_label}"));
    }
    Ok(())
}

/// IPC 命令：设置当前远控会话的防窥模式并持久化偏好。
#[tauri::command]
pub fn set_session_privacy_mode(
    mode: String,
    preset: Option<String>,
    custom_image_data_url: Option<String>,
    persist: Option<bool>,
    state: State<'_, AppState>,
) -> Result<(), String> {
    state.require_unlocked()?;
    state.require_authenticated()?;
    ensure_active_session_not_watch_only(&state, "防窥隐私设置")?;
    let norm_mode = match mode.trim() {
        "privacy" => "privacy",
        "black" => "black",
        _ => "off",
    };
    let mut resolved_preset = preset
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            state
                .prefs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .privacy_preset
                .clone()
        });
    if resolved_preset.is_empty() {
        resolved_preset = "preset-1".to_string();
    }

    let custom_b64: Option<String> = if norm_mode == "privacy" && resolved_preset == "custom" {
        if let Some(ref du) = custom_image_data_url {
            let (_ext, raw) = decode_privacy_data_url(du)?;
            if persist.unwrap_or(true) {
                let dir = app_prefs::default_privacy_dir();
                if let Ok(fname) = app_prefs::save_privacy_custom_image(&dir, &raw) {
                    let prefs_path = app_prefs::default_prefs_path();
                    let _io = state
                        .prefs_io_lock
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    let _fl = config_paths::acquire_file_lock(&prefs_path, Duration::from_secs(3));
                    let mut prefs = state.prefs.lock().unwrap_or_else(|e| e.into_inner());
                    if state.is_service_proxy() && prefs_path.exists() {
                        *prefs = app_prefs::load_from_path(&prefs_path);
                    }
                    prefs.privacy_custom_image = Some(fname);
                    let _ = app_prefs::save_to_path(&prefs_path, &prefs);
                }
            }
            Some(rc_client_core::display_ctrl::base64_encode(&raw))
        } else {
            let fname = state
                .prefs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .privacy_custom_image
                .clone();
            let dir = app_prefs::default_privacy_dir();
            fname
                .and_then(|f| app_prefs::load_privacy_custom_image(&dir, &f))
                .map(|raw| rc_client_core::display_ctrl::base64_encode(&raw))
        }
    } else {
        None
    };

    if persist.unwrap_or(true) {
        let prefs_path = app_prefs::default_prefs_path();
        let _io = state
            .prefs_io_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _fl = config_paths::acquire_file_lock(&prefs_path, Duration::from_secs(3));
        let mut prefs = state.prefs.lock().unwrap_or_else(|e| e.into_inner());
        if state.is_service_proxy() && prefs_path.exists() {
            *prefs = app_prefs::load_from_path(&prefs_path);
        }
        let prev = prefs.clone();
        if let Err(err) = prefs.apply_privacy_patch(app_prefs::PrivacyPrefsPatch {
            privacy_mode: Some(norm_mode.to_string()),
            privacy_preset: Some(resolved_preset.clone()),
            host_mute_on_connect: None,
            host_restore_audio_on_exit: None,
        }) {
            *prefs = prev;
            return Err(err);
        }
        if let Err(err) = app_prefs::save_to_path(&prefs_path, &prefs) {
            *prefs = prev;
            return Err(err);
        }
    }

    let guard = state.session.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(active) = guard.as_ref() {
        if !active.disconnecting && !active.watch_only {
            active.handle.send_display_ctrl(
                rc_client_core::display_ctrl::DisplayControlMsg::SetPrivacyMode {
                    mode: norm_mode.to_string(),
                    preset: resolved_preset,
                    custom_image_base64: custom_b64,
                },
            );
        }
    }
    Ok(())
}

/// IPC 命令：设置被控端本机静音运行及远控结束后是否恢复声音设置。
#[tauri::command]
pub fn set_session_host_mute(
    muted: bool,
    restore_on_exit: Option<bool>,
    persist: Option<bool>,
    state: State<'_, AppState>,
) -> Result<(), String> {
    state.require_unlocked()?;
    state.require_authenticated()?;
    ensure_active_session_not_watch_only(&state, "声音与静音设置")?;
    let eff_restore = restore_on_exit.unwrap_or_else(|| {
        state
            .prefs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .host_restore_audio_on_exit
    });

    if persist.unwrap_or(true) {
        let prefs_path = app_prefs::default_prefs_path();
        let _io = state
            .prefs_io_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _fl = config_paths::acquire_file_lock(&prefs_path, Duration::from_secs(3));
        let mut prefs = state.prefs.lock().unwrap_or_else(|e| e.into_inner());
        if state.is_service_proxy() && prefs_path.exists() {
            *prefs = app_prefs::load_from_path(&prefs_path);
        }
        let prev = prefs.clone();
        if let Err(err) = prefs.apply_privacy_patch(app_prefs::PrivacyPrefsPatch {
            privacy_mode: None,
            privacy_preset: None,
            host_mute_on_connect: Some(muted),
            host_restore_audio_on_exit: Some(eff_restore),
        }) {
            *prefs = prev;
            return Err(err);
        }
        if let Err(err) = app_prefs::save_to_path(&prefs_path, &prefs) {
            *prefs = prev;
            return Err(err);
        }
    }

    let guard = state.session.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(active) = guard.as_ref() {
        if !active.disconnecting && !active.watch_only {
            active.handle.send_display_ctrl(
                rc_client_core::display_ctrl::DisplayControlMsg::SetHostMute {
                    muted,
                    restore_on_exit: eff_restore,
                },
            );
        }
    }
    Ok(())
}

/// 卸载并释放当前运行的 macOS 系统快捷键拦截器（关闭 S1 / 断线 / 锁定 / 停机时调用，不留常驻全局钩子）。
pub(crate) fn stop_shortcut_tap_runtime(state: &AppState) {
    #[cfg(target_os = "macos")]
    {
        let old = state
            .shortcut_tap
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(tap) = old {
            tap.set_enabled(false);
            drop(tap);
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = state;
    }
}

/// 按显式 `(enabled, exceptions)` 同步 macOS 主动系统快捷键拦截器；关闭时直接卸载释放钩子线程。
#[cfg(target_os = "macos")]
pub(crate) fn sync_shortcut_tap_with_params(
    app: &AppHandle,
    state: &AppState,
    enabled: bool,
    exceptions: &[String],
) -> Result<(), String> {
    let has_controllable_session = {
        let guard = state.session.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .as_ref()
            .is_some_and(|active| !active.disconnecting && !active.watch_only)
    };
    if !enabled || !has_controllable_session {
        stop_shortcut_tap_runtime(state);
        return Ok(());
    }
    let session_focused = app
        .get_webview_window("session")
        .and_then(|w| w.is_focused().ok())
        .unwrap_or(false);

    let mut slot = state.shortcut_tap.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(tap) = slot.as_ref() {
        tap.set_enabled(true);
        tap.set_exceptions(exceptions);
        tap.set_window_focused(session_focused);
        return Ok(());
    }

    let app_cb = app.clone();
    let on_event = Arc::new(move |ev: rc_input_macos::InterceptedShortcutEvent| {
        let st = app_cb.state::<AppState>();
        let guard = st.session.lock().unwrap_or_else(|e| e.into_inner());
        let Some(active) = guard.as_ref() else {
            return;
        };
        if active.disconnecting || active.watch_only {
            return;
        }
        // `SystemShortcutTap` 已通过 `FlagsChanged` 精确配对修饰键按下/抬起，此处直接按原序发送每个扫描码。
        active.handle.send_input(rc_input::InputEvent::Key {
            scancode: ev.scancode,
            pressed: ev.pressed,
            modifiers: ev.modifiers,
        });
    });

    let tap = rc_input_macos::SystemShortcutTap::spawn(true, exceptions, on_event)?;
    tap.set_window_focused(session_focused);
    *slot = Some(tap);
    Ok(())
}

/// 按当前持久化偏好同步 macOS 主动系统快捷键拦截器。
#[cfg(target_os = "macos")]
pub(crate) fn sync_shortcut_tap_runtime(app: &AppHandle, state: &AppState) -> Result<(), String> {
    let (enabled, exceptions) = {
        let p = state.prefs.lock().unwrap_or_else(|e| e.into_inner());
        (p.send_system_shortcuts, p.shortcut_exceptions.clone())
    };
    sync_shortcut_tap_with_params(app, state, enabled, &exceptions)
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn sync_shortcut_tap_with_params(
    _app: &AppHandle,
    _state: &AppState,
    _enabled: bool,
    _exceptions: &[String],
) -> Result<(), String> {
    Ok(())
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn sync_shortcut_tap_runtime(_app: &AppHandle, _state: &AppState) -> Result<(), String> {
    Ok(())
}

/// 更新 S1 远控窗口焦点变化至系统快捷键拦截器。
pub(crate) fn notify_session_window_focus(state: &AppState, focused: bool) {
    #[cfg(target_os = "macos")]
    {
        if let Some(tap) = state
            .shortcut_tap
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            tap.set_window_focused(focused);
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (state, focused);
    }
}

/// IPC 命令：保存并实时应用外设偏好（发送系统快捷键、例外快捷键列表、鼠标模式）。
#[tauri::command]
pub fn set_session_peripherals(
    send_system_shortcuts: Option<bool>,
    shortcut_exceptions: Option<Vec<String>>,
    mouse_mode: Option<String>,
    persist: Option<bool>,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<AppPrefs, String> {
    state.require_unlocked()?;
    state.require_authenticated()?;
    ensure_active_session_not_watch_only(&state, "外设与快捷键设置")?;
    let do_persist = persist.unwrap_or(true);
    let (prev_prefs_snapshot, next_prefs) = if do_persist {
        let prefs_path = app_prefs::default_prefs_path();
        let _io = state
            .prefs_io_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _fl = config_paths::acquire_file_lock(&prefs_path, Duration::from_secs(3));
        let mut prefs = state.prefs.lock().unwrap_or_else(|e| e.into_inner());
        if state.is_service_proxy() && prefs_path.exists() {
            *prefs = app_prefs::load_from_path(&prefs_path);
        }
        let prev = prefs.clone();
        if let Err(err) = prefs.apply_peripherals_patch(app_prefs::PeripheralsPrefsPatch {
            send_system_shortcuts,
            shortcut_exceptions: shortcut_exceptions.clone(),
            mouse_mode: mouse_mode.clone(),
        }) {
            *prefs = prev;
            return Err(err);
        }
        if let Err(err) = app_prefs::save_to_path(&prefs_path, &prefs) {
            *prefs = prev;
            return Err(err);
        }
        (Some(prev), prefs.clone())
    } else {
        let mut effective = state
            .prefs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        effective.apply_peripherals_patch(app_prefs::PeripheralsPrefsPatch {
            send_system_shortcuts,
            shortcut_exceptions,
            mouse_mode: mouse_mode.clone(),
        })?;
        (None, effective)
    };

    if send_system_shortcuts.is_some()
        || next_prefs.send_system_shortcuts
        || !next_prefs.shortcut_exceptions.is_empty()
    {
        if let Err(err) = sync_shortcut_tap_with_params(
            &app,
            &state,
            next_prefs.send_system_shortcuts,
            &next_prefs.shortcut_exceptions,
        ) {
            if send_system_shortcuts == Some(true) {
                // 拦截器初始化失败（如缺少辅助功能权限）时回滚持久化状态，避免磁盘与 UI 脱节。
                if let Some(prev) = prev_prefs_snapshot {
                    let prefs_path = app_prefs::default_prefs_path();
                    let _io = state
                        .prefs_io_lock
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    let _fl = config_paths::acquire_file_lock(&prefs_path, Duration::from_secs(3));
                    let mut prefs = state.prefs.lock().unwrap_or_else(|e| e.into_inner());
                    *prefs = prev;
                    let _ = app_prefs::save_to_path(&prefs_path, &prefs);
                }
                return Err(err);
            }
        }
    } else {
        let _ = sync_shortcut_tap_with_params(
            &app,
            &state,
            next_prefs.send_system_shortcuts,
            &next_prefs.shortcut_exceptions,
        );
    }

    if let Some(ref mode) = mouse_mode {
        let norm = match mode.trim() {
            "remote" => "remote",
            "local" => "local",
            _ => "smart",
        };
        let guard = state.session.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(active) = guard.as_ref() {
            if !active.disconnecting && !active.watch_only {
                active.handle.send_display_ctrl(
                    rc_client_core::display_ctrl::DisplayControlMsg::SetMouseMode {
                        mode: norm.to_string(),
                    },
                );
            }
        }
    }

    Ok(sanitize_app_prefs_for_ui(next_prefs))
}

/// IPC 命令：请求被控端刷新全部可用物理与虚拟显示器列表。
#[tauri::command]
pub fn list_session_displays(state: State<'_, AppState>) -> Result<(), String> {
    state.require_unlocked()?;
    state.require_authenticated()?;
    let guard = state.session.lock().unwrap_or_else(|e| e.into_inner());
    let Some(active) = guard.as_ref() else {
        return Err("当前无活动远控会话".to_string());
    };
    if active.disconnecting {
        return Err("远控会话正在断开".to_string());
    }
    active
        .handle
        .send_display_ctrl(rc_client_core::display_ctrl::DisplayControlMsg::ListDisplays);
    Ok(())
}

/// IPC 命令：切换当前远控采集与控制的目标显示器。
#[tauri::command]
pub fn switch_session_display(display_id: u32, state: State<'_, AppState>) -> Result<(), String> {
    state.require_unlocked()?;
    state.require_authenticated()?;
    let guard = state.session.lock().unwrap_or_else(|e| e.into_inner());
    let Some(active) = guard.as_ref() else {
        return Err("当前无活动远控会话".to_string());
    };
    if active.disconnecting {
        return Err("远控会话正在断开".to_string());
    }
    active.handle.send_display_ctrl(
        rc_client_core::display_ctrl::DisplayControlMsg::SwitchDisplay { display_id },
    );
    Ok(())
}

/// IPC 命令：在被控端创建一个新的虚拟显示器并切至该屏。
#[tauri::command]
pub fn create_session_virtual_display(
    width: Option<u32>,
    height: Option<u32>,
    hidpi: Option<bool>,
    state: State<'_, AppState>,
) -> Result<(), String> {
    state.require_unlocked()?;
    state.require_authenticated()?;
    let guard = state.session.lock().unwrap_or_else(|e| e.into_inner());
    let Some(active) = guard.as_ref() else {
        return Err("当前无活动远控会话".to_string());
    };
    if active.disconnecting {
        return Err("远控会话正在断开".to_string());
    }
    if active.watch_only {
        return Err("观看模式下无法创建虚拟屏".to_string());
    }
    active.handle.send_display_ctrl(
        rc_client_core::display_ctrl::DisplayControlMsg::CreateVirtualDisplay {
            width: width.unwrap_or(1920),
            height: height.unwrap_or(1080),
            hidpi: hidpi.unwrap_or(true),
        },
    );
    Ok(())
}

/// IPC 命令：销毁被控端指定的虚拟显示器。
#[tauri::command]
pub fn remove_session_virtual_display(
    display_id: u32,
    state: State<'_, AppState>,
) -> Result<(), String> {
    state.require_unlocked()?;
    state.require_authenticated()?;
    let guard = state.session.lock().unwrap_or_else(|e| e.into_inner());
    let Some(active) = guard.as_ref() else {
        return Err("当前无活动远控会话".to_string());
    };
    if active.disconnecting {
        return Err("远控会话正在断开".to_string());
    }
    if active.watch_only {
        return Err("观看模式下无法移除虚拟屏".to_string());
    }
    active.handle.send_display_ctrl(
        rc_client_core::display_ctrl::DisplayControlMsg::RemoveVirtualDisplay { display_id },
    );
    Ok(())
}
