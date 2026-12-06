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

/// IPC 命令：读取本机已保存的自定义隐私屏保图片（返回 Data URL；在阻塞线程池读盘与编码，避免阻塞主线程）。
#[tauri::command]
pub async fn get_privacy_custom_image(app: AppHandle) -> Result<Option<String>, String> {
    let app_bg = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app_bg.state::<AppState>();
        let fname = state
            .prefs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .privacy_custom_image
            .clone();
        fname.and_then(|f| privacy_file_to_data_url(&f))
    })
    .await
    .map_err(|e| format!("读取隐私屏保图片任务异常：{e}"))
}

/// IPC 命令：保存并持久化用户选择的自定义隐私屏保图片（返回 Data URL；在阻塞线程池执行）。
#[tauri::command]
pub async fn save_privacy_custom_image(data_url: String, app: AppHandle) -> Result<String, String> {
    {
        let state = app.state::<AppState>();
        state.require_unlocked()?;
        state.require_authenticated()?;
    }
    let app_bg = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app_bg.state::<AppState>();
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
            let mut next = if state.is_service_proxy() && prefs_path.exists() {
                app_prefs::load_from_path(&prefs_path)
            } else {
                state
                    .prefs
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone()
            };
            next.privacy_custom_image = Some(filename.clone());
            app_prefs::save_to_path(&prefs_path, &next)?;
            *state.prefs.lock().unwrap_or_else(|e| e.into_inner()) = next;
        }
        privacy_file_to_data_url(&filename).ok_or_else(|| "保存隐私屏保图片后读取失败".to_string())
    })
    .await
    .map_err(|e| format!("保存隐私屏保图片任务异常：{e}"))?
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

/// IPC 命令：设置当前远控会话的防窥模式并持久化偏好（在阻塞线程池执行单次原子文件锁写盘）。
#[tauri::command]
pub async fn set_session_privacy_mode(
    mode: String,
    preset: Option<String>,
    custom_image_data_url: Option<String>,
    persist: Option<bool>,
    app: AppHandle,
) -> Result<(), String> {
    {
        let state = app.state::<AppState>();
        state.require_unlocked()?;
        state.require_authenticated()?;
        ensure_active_session_not_watch_only(&state, "防窥隐私设置")?;
    }
    let app_bg = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app_bg.state::<AppState>();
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
        let do_persist = persist.unwrap_or(true);
        let mut saved_custom_filename: Option<String> = None;

        let custom_b64: Option<String> = if norm_mode == "privacy" && resolved_preset == "custom" {
            if let Some(ref du) = custom_image_data_url {
                let (_ext, raw) = decode_privacy_data_url(du)?;
                if do_persist {
                    let dir = app_prefs::default_privacy_dir();
                    if let Ok(fname) = app_prefs::save_privacy_custom_image(&dir, &raw) {
                        saved_custom_filename = Some(fname);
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

        if do_persist {
            let prefs_path = app_prefs::default_prefs_path();
            let _io = state
                .prefs_io_lock
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let _fl = config_paths::acquire_file_lock(&prefs_path, Duration::from_secs(3));
            let mut next = if state.is_service_proxy() && prefs_path.exists() {
                app_prefs::load_from_path(&prefs_path)
            } else {
                state
                    .prefs
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone()
            };
            if let Some(fname) = saved_custom_filename {
                next.privacy_custom_image = Some(fname);
            }
            next.apply_privacy_patch(app_prefs::PrivacyPrefsPatch {
                privacy_mode: Some(norm_mode.to_string()),
                privacy_preset: Some(resolved_preset.clone()),
                host_mute_on_connect: None,
                host_restore_audio_on_exit: None,
            })?;
            app_prefs::save_to_path(&prefs_path, &next)?;
            *state.prefs.lock().unwrap_or_else(|e| e.into_inner()) = next;
        }

        {
            let mut cache = state
                .window_mode
                .cache
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            cache.privacy_mode = norm_mode.to_string();
            cache.privacy_preset = resolved_preset.clone();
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
        drop(guard);
        crate::window_mode::security::sync_security_state_everywhere(&app_bg, &state);
        Ok(())
    })
    .await
    .map_err(|e| format!("设置防窥隐私模式任务异常：{e}"))?
}

/// IPC 命令：设置被控端本机静音运行及远控结束后是否恢复声音设置（在阻塞线程池执行）。
#[tauri::command]
pub async fn set_session_host_mute(
    muted: bool,
    restore_on_exit: Option<bool>,
    persist: Option<bool>,
    app: AppHandle,
) -> Result<(), String> {
    {
        let state = app.state::<AppState>();
        state.require_unlocked()?;
        state.require_authenticated()?;
        ensure_active_session_not_watch_only(&state, "声音与静音设置")?;
    }
    let app_bg = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app_bg.state::<AppState>();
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
            let mut next = if state.is_service_proxy() && prefs_path.exists() {
                app_prefs::load_from_path(&prefs_path)
            } else {
                state
                    .prefs
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone()
            };
            next.apply_privacy_patch(app_prefs::PrivacyPrefsPatch {
                privacy_mode: None,
                privacy_preset: None,
                host_mute_on_connect: Some(muted),
                host_restore_audio_on_exit: Some(eff_restore),
            })?;
            app_prefs::save_to_path(&prefs_path, &next)?;
            *state.prefs.lock().unwrap_or_else(|e| e.into_inner()) = next;
        }

        {
            let mut cache = state
                .window_mode
                .cache
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            cache.host_system_muted = muted;
            cache.host_restore_audio_on_exit = eff_restore;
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
        drop(guard);
        crate::window_mode::security::sync_security_state_everywhere(&app_bg, &state);
        Ok(())
    })
    .await
    .map_err(|e| format!("设置被控端静音任务异常：{e}"))?
}

/// 卸载并释放当前运行的 macOS 系统快捷键拦截器（关闭 S1 / 断线 / 锁定 / 停机时调用，不留常驻全局钩子）。
///
/// 先递增 `shortcut_tap_epoch` 淘汰任何在途 `SystemShortcutTap::spawn`，再立即原子停用拦截并释放合成修饰键，
/// 最后将 `SystemShortcutTap::drop`（含最长 80ms 线程 join）交由阻塞池回收，避免阻塞主线程。
pub(crate) fn stop_shortcut_tap_runtime(state: &AppState) {
    #[cfg(target_os = "macos")]
    {
        state
            .shortcut_tap_epoch
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        let old = state
            .shortcut_tap
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(tap) = old {
            tap.set_enabled(false);
            tauri::async_runtime::spawn_blocking(move || {
                drop(tap);
            });
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = state;
    }
}

/// 按显式 `(enabled, exceptions)` 同步 macOS 主动系统快捷键拦截器；关闭时直接卸载释放钩子线程。
///
/// 绝不在持有 `shortcut_tap` 锁期间执行 `SystemShortcutTap::spawn`（最长 3s 等待）或调用 `is_focused()`，
/// 防止阻塞主线程 `WindowEvent::Focused` / `Destroyed`；安装前复查 `shortcut_tap_epoch` 与会话窗口状态消除竞态残留。
#[cfg(target_os = "macos")]
pub(crate) fn sync_shortcut_tap_with_params(
    app: &AppHandle,
    state: &AppState,
    enabled: bool,
    exceptions: &[String],
) -> Result<(), String> {
    let is_session_ready = || {
        let has_controllable_session = {
            let guard = state.session.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .as_ref()
                .is_some_and(|active| !active.disconnecting && !active.watch_only)
        };
        has_controllable_session && app.get_webview_window("session").is_some()
    };
    if !enabled || !is_session_ready() {
        stop_shortcut_tap_runtime(state);
        return Ok(());
    }
    let my_epoch = state
        .shortcut_tap_epoch
        .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
        + 1;
    let session_focused = app
        .get_webview_window("session")
        .and_then(|w| w.is_focused().ok())
        .unwrap_or(false);

    {
        let slot = state.shortcut_tap.lock().unwrap_or_else(|e| e.into_inner());
        if state
            .shortcut_tap_epoch
            .load(std::sync::atomic::Ordering::Acquire)
            != my_epoch
        {
            return Ok(());
        }
        if let Some(tap) = slot.as_ref() {
            tap.set_enabled(true);
            tap.set_exceptions(exceptions);
            tap.set_window_focused(session_focused);
            return Ok(());
        }
    }

    let app_cb = app.clone();
    let on_event = Arc::new(move |ev: rc_input_macos::InterceptedShortcutEvent| {
        // 仅短持独立 `active_input` 轻锁并立即放锁，绝不在系统全局 Active CGEventTap 回调内
        // 触碰粗锁 `AppState::session`，防止锁争用触发 `kCGEventTapDisabledByTimeout`。
        let st = app_cb.state::<AppState>();
        let target = {
            let guard = st.active_input.lock().unwrap_or_else(|e| e.into_inner());
            guard.clone()
        };
        let Some(target) = target else {
            return;
        };
        // `SystemShortcutTap` 已通过 `FlagsChanged` 精确配对修饰键按下/抬起，此处直接按原序发送每个扫描码。
        target.send_native_key(ev.scancode, ev.pressed, ev.modifiers);
    });

    let tap = rc_input_macos::SystemShortcutTap::spawn(true, exceptions, on_event)?;
    let still_ready = is_session_ready();
    let focused_now = if still_ready {
        app.get_webview_window("session")
            .and_then(|w| w.is_focused().ok())
            .unwrap_or(session_focused)
    } else {
        false
    };

    let redundant = {
        let mut slot = state.shortcut_tap.lock().unwrap_or_else(|e| e.into_inner());
        let epoch_current = state
            .shortcut_tap_epoch
            .load(std::sync::atomic::Ordering::Acquire)
            == my_epoch;
        if !epoch_current || !still_ready {
            tap.set_enabled(false);
            Some(tap)
        } else if let Some(existing) = slot.as_ref() {
            existing.set_enabled(true);
            existing.set_exceptions(exceptions);
            existing.set_window_focused(focused_now);
            tap.set_enabled(false);
            Some(tap)
        } else {
            tap.set_window_focused(focused_now);
            *slot = Some(tap);
            None
        }
    };
    if let Some(extra) = redundant {
        tauri::async_runtime::spawn_blocking(move || drop(extra));
    }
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

/// IPC 命令：保存并实时应用外设偏好（发送系统快捷键、例外快捷键列表、鼠标模式；在阻塞线程池串行执行）。
#[tauri::command]
pub async fn set_session_peripherals(
    send_system_shortcuts: Option<bool>,
    shortcut_exceptions: Option<Vec<String>>,
    mouse_mode: Option<String>,
    persist: Option<bool>,
    app: AppHandle,
) -> Result<AppPrefs, String> {
    {
        let state = app.state::<AppState>();
        state.require_unlocked()?;
        state.require_authenticated()?;
        ensure_active_session_not_watch_only(&state, "外设与快捷键设置")?;
    }
    let app_bg = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app_bg.state::<AppState>();
        let _periph_mut = state
            .peripherals_mutation_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        ensure_active_session_not_watch_only(&state, "外设与快捷键设置")?;
        let do_persist = persist.unwrap_or(true);
        let (prev_fields, next_prefs) = if do_persist {
            let prefs_path = app_prefs::default_prefs_path();
            let _io = state
                .prefs_io_lock
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let _fl = config_paths::acquire_file_lock(&prefs_path, Duration::from_secs(3));
            let mut next = if state.is_service_proxy() && prefs_path.exists() {
                app_prefs::load_from_path(&prefs_path)
            } else {
                state
                    .prefs
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone()
            };
            let prev = (
                next.send_system_shortcuts,
                next.shortcut_exceptions.clone(),
                next.mouse_mode.clone(),
            );
            next.apply_peripherals_patch(app_prefs::PeripheralsPrefsPatch {
                send_system_shortcuts,
                shortcut_exceptions: shortcut_exceptions.clone(),
                mouse_mode: mouse_mode.clone(),
            })?;
            app_prefs::save_to_path(&prefs_path, &next)?;
            *state.prefs.lock().unwrap_or_else(|e| e.into_inner()) = next.clone();
            (Some(prev), next)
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
                &app_bg,
                &state,
                next_prefs.send_system_shortcuts,
                &next_prefs.shortcut_exceptions,
            ) {
                if send_system_shortcuts == Some(true) {
                    // 拦截器初始化失败（如缺少辅助功能权限）时仅回滚外设字段，避免覆盖其他并发保存的偏好。
                    if let Some((prev_send, prev_exc, prev_mouse)) = prev_fields {
                        let prefs_path = app_prefs::default_prefs_path();
                        let _io = state
                            .prefs_io_lock
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        let _fl =
                            config_paths::acquire_file_lock(&prefs_path, Duration::from_secs(3));
                        let mut reverted = if state.is_service_proxy() && prefs_path.exists() {
                            app_prefs::load_from_path(&prefs_path)
                        } else {
                            state
                                .prefs
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .clone()
                        };
                        reverted.send_system_shortcuts = prev_send;
                        reverted.shortcut_exceptions = prev_exc;
                        reverted.mouse_mode = prev_mouse;
                        let _ = app_prefs::save_to_path(&prefs_path, &reverted);
                        *state.prefs.lock().unwrap_or_else(|e| e.into_inner()) = reverted;
                    }
                    return Err(err);
                }
            }
        } else {
            let _ = sync_shortcut_tap_with_params(
                &app_bg,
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
    })
    .await
    .map_err(|e| format!("保存外设与快捷键偏好任务异常：{e}"))?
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
