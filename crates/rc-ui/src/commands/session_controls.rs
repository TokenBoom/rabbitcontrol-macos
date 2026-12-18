//! 防窥隐私幕布、被控端静音、外设快捷键与虚拟显示器 IPC 命令。

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use rc_ui::app_prefs::{self, AppPrefs};
use tauri::{AppHandle, Manager, State, WebviewWindow};

use crate::state::AppState;
use crate::window::labels::{open_session_windows, resolve_command_session_id};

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
            let _file_lock =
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
            next.privacy_custom_image = Some(filename.clone());
            app_prefs::save_to_path(&prefs_path, &next)?;
            *state.prefs.lock().unwrap_or_else(|e| e.into_inner()) = next;
        }
        privacy_file_to_data_url(&filename).ok_or_else(|| "保存隐私屏保图片后读取失败".to_string())
    })
    .await
    .map_err(|e| format!("保存隐私屏保图片任务异常：{e}"))?
}

/// 校验指定 `sid` 会话当前未处于观看只读模式；观看模式下禁止修改被控端设置。
pub(crate) fn ensure_session_not_watch_only(
    state: &AppState,
    sid: u64,
    action_label: &str,
) -> Result<(), String> {
    if sid == 0 {
        return Ok(());
    }
    if let Some(entry) = state.get_session_entry(sid) {
        let slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
        if slot
            .active
            .as_ref()
            .is_some_and(|active| !active.disconnecting && active.watch_only)
        {
            return Err(format!("观看模式下不可修改被控端{action_label}"));
        }
    }
    Ok(())
}

/// 内部按 `sid` 执行防窥模式设置与持久化（供 `set_session_privacy_mode` 与 `window_mode/security.rs` 代理安全菜单复用，P1-1）。
pub(crate) async fn set_session_privacy_mode_for_sid(
    target_sid: u64,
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
        ensure_session_not_watch_only(&state, target_sid, "防窥隐私设置")?;
    }
    let app_bg = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app_bg.state::<AppState>();
        ensure_session_not_watch_only(&state, target_sid, "防窥隐私设置")?;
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

        if target_sid != 0 {
            // P2-1：按 Level 3 (entry.state) -> Level 4 (window_mode.caches) 锁序核验会话仍存活且非只读，
            // 再同步下发与写入缓存，杜绝断连/只读竞态下产生幽灵缓存或错误同步代理。
            let mut applied_to_session = false;
            if let Some(entry) = state.get_session_entry(target_sid) {
                let guard = entry.state.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(active) = guard.active.as_ref() {
                    if !active.disconnecting && !active.watch_only {
                        active.handle.send_display_ctrl(
                            rc_client_core::display_ctrl::DisplayControlMsg::SetPrivacyMode {
                                mode: norm_mode.to_string(),
                                preset: resolved_preset.clone(),
                                custom_image_base64: custom_b64,
                            },
                        );
                        let mut caches = state
                            .window_mode
                            .caches
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        let cache = caches.entry_mut(target_sid);
                        cache.privacy_mode = norm_mode.to_string();
                        cache.privacy_preset = resolved_preset;
                        applied_to_session = true;
                    }
                }
            }
            if applied_to_session {
                crate::window_mode::security::sync_security_state_for_session(
                    &app_bg, &state, target_sid,
                );
            }
        }
        Ok(())
    })
    .await
    .map_err(|e| format!("设置防窥隐私模式任务异常：{e}"))?
}

/// 解析允许主窗/设置窗全局调用（无会话 `0`）但严禁会话窗越权或伪造 `sessionId` 的目标会话 ID。
fn resolve_optional_command_session_id(
    window: &WebviewWindow,
    session_id: Option<u64>,
) -> Result<u64, String> {
    let is_session_bound = crate::window::labels::WindowLabel::parse(window.label())
        .is_some_and(crate::window::labels::WindowLabel::is_session_or_tool);
    if !is_session_bound && session_id.unwrap_or(0) == 0 {
        return Ok(0);
    }
    resolve_command_session_id(window, session_id)
}

/// IPC 命令：设置目标远控会话的防窥模式并持久化偏好（在阻塞线程池执行单次原子文件锁写盘）。
#[tauri::command]
pub async fn set_session_privacy_mode(
    mode: String,
    preset: Option<String>,
    custom_image_data_url: Option<String>,
    persist: Option<bool>,
    session_id: Option<u64>,
    app: AppHandle,
    window: WebviewWindow,
) -> Result<(), String> {
    let target_sid = resolve_optional_command_session_id(&window, session_id)?;
    set_session_privacy_mode_for_sid(
        target_sid,
        mode,
        preset,
        custom_image_data_url,
        persist,
        app,
    )
    .await
}

/// 内部按 `sid` 执行被控端本机静音设置与持久化（供 `set_session_host_mute` 与 `window_mode/security.rs` 复用，P1-1）。
pub(crate) async fn set_session_host_mute_for_sid(
    target_sid: u64,
    muted: bool,
    restore_on_exit: Option<bool>,
    persist: Option<bool>,
    app: AppHandle,
) -> Result<(), String> {
    {
        let state = app.state::<AppState>();
        state.require_unlocked()?;
        state.require_authenticated()?;
        ensure_session_not_watch_only(&state, target_sid, "声音与静音设置")?;
    }
    let app_bg = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app_bg.state::<AppState>();
        ensure_session_not_watch_only(&state, target_sid, "声音与静音设置")?;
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
            next.apply_privacy_patch(app_prefs::PrivacyPrefsPatch {
                privacy_mode: None,
                privacy_preset: None,
                host_mute_on_connect: Some(muted),
                host_restore_audio_on_exit: Some(eff_restore),
            })?;
            app_prefs::save_to_path(&prefs_path, &next)?;
            *state.prefs.lock().unwrap_or_else(|e| e.into_inner()) = next;
        }

        let mut applied_to_session = false;
        if target_sid != 0 {
            if let Some(entry) = state.get_session_entry(target_sid) {
                let guard = entry.state.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(active) = guard.active.as_ref() {
                    if !active.disconnecting && !active.watch_only {
                        active.handle.send_display_ctrl(
                            rc_client_core::display_ctrl::DisplayControlMsg::SetHostMute {
                                muted,
                                restore_on_exit: eff_restore,
                            },
                        );
                        let mut caches = state
                            .window_mode
                            .caches
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        let cache = caches.entry_mut(target_sid);
                        cache.host_system_muted = muted;
                        cache.host_restore_audio_on_exit = eff_restore;
                        applied_to_session = true;
                    }
                }
            }
        }
        if persist.unwrap_or(true) {
            crate::window_mode::security::sync_security_state_everywhere(&app_bg, &state);
        } else if applied_to_session {
            crate::window_mode::security::sync_security_state_for_session(
                &app_bg, &state, target_sid,
            );
        }
        Ok(())
    })
    .await
    .map_err(|e| format!("设置被控端静音任务异常：{e}"))?
}

/// IPC 命令：设置被控端本机静音运行及远控结束后是否恢复声音设置（在阻塞线程池执行）。
#[tauri::command]
pub async fn set_session_host_mute(
    muted: bool,
    restore_on_exit: Option<bool>,
    persist: Option<bool>,
    session_id: Option<u64>,
    app: AppHandle,
    window: WebviewWindow,
) -> Result<(), String> {
    let target_sid = resolve_optional_command_session_id(&window, session_id)?;
    set_session_host_mute_for_sid(target_sid, muted, restore_on_exit, persist, app).await
}

/// 卸载并释放当前运行的 macOS 系统快捷键拦截器（关闭 S1 / 断线 / 锁定 / 停机时调用，不留常驻全局钩子）。
///
/// 先递增 `shortcut_tap_epoch` 淘汰任何在途 `SystemShortcutTap::spawn`，再立即原子停用拦截并向原归属会话
/// 定向释放合成修饰键与被吞主键，最后将 `SystemShortcutTap::drop`（含最长 80ms 线程 join）交由阻塞池回收，
/// 避免阻塞主线程。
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

/// 在短持 Level 3 `entry.state` 锁内无锁触发指定可控会话的剪贴板立即同步（严禁克隆 `Arc<SessionHandle>`）。
fn request_session_clipboard_sync(state: &AppState, sid: u64) {
    if sid == 0 || state.is_client_locked() {
        return;
    }
    if let Some(entry) = state.get_session_entry(sid) {
        let slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(active) = slot
            .active
            .as_ref()
            .filter(|a| !a.disconnecting && !a.watch_only && a.meta.clipboard_enabled)
        {
            active.handle.sync_clipboard_now();
        }
    }
}

/// 在锁外解析当前应绑定至拦截器的权威可控会话 ID（严禁持 Level 4 `shortcut_tap` 锁调用）：
/// - 优先采用 `AppState::focused_session_id` + `input_targets` 作为单一焦点真源；
/// - 仅当 `focused_session_id == 0` 且 `focus_epoch` 未变化（例如已聚焦 S1 窗内点击重连恢复连接）时，
///   才采纳经 `focus_epoch` 守卫的 `fallback_focused_sid` 并 CAS 回填 `focused_session_id`，
///   绝不用过期的 `win.is_focused()` 快照覆写已发生的 `WindowEvent::Focused(false)`。
#[cfg(target_os = "macos")]
fn resolve_authoritative_tap_sid(
    state: &AppState,
    focus_epoch_before: u64,
    fallback_focused_sid: u64,
) -> u64 {
    let live = state.resolve_focused_controllable_sid_fast();
    if live != 0 {
        if state.restore_session_window_clipboard_focus_if_unowned(live) {
            request_session_clipboard_sync(state, live);
        }
        return live;
    }
    if state.claim_fallback_focused_session(fallback_focused_sid, focus_epoch_before) {
        request_session_clipboard_sync(state, fallback_focused_sid);
        return fallback_focused_sid;
    }
    0
}

/// 按显式 `(enabled, exceptions)` 同步 macOS 主动系统快捷键拦截器；关闭时直接卸载释放钩子线程。
///
/// 绝不在持有 `shortcut_tap` 锁期间执行 `SystemShortcutTap::spawn`（最长 3s 等待）或调用 `is_focused()`，
/// 防止阻塞主线程 `WindowEvent::Focused` / `Destroyed`；安装前复查 `shortcut_tap_epoch` 与 `focus_epoch` 消除竞态残留。
#[cfg(target_os = "macos")]
pub(crate) fn sync_shortcut_tap_with_params(
    app: &AppHandle,
    state: &AppState,
    enabled: bool,
    exceptions: &[String],
) -> Result<(), String> {
    let is_controllable_sid = |sid: u64| -> bool {
        state.get_session_entry(sid).is_some_and(|entry| {
            let slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
            slot.active
                .as_ref()
                .is_some_and(|active| !active.disconnecting && !active.watch_only)
        })
    };
    let check_ready_and_fallback = || -> (bool, u64, u64) {
        let focus_epoch_before = state.focus_epoch.load(Ordering::Acquire);
        let live_focused = state.resolve_focused_controllable_sid_fast();
        let mut any_ready = false;
        let mut fallback_focused_sid = 0u64;
        for (sid, win) in open_session_windows(app) {
            if is_controllable_sid(sid) {
                any_ready = true;
                if live_focused == 0
                    && fallback_focused_sid == 0
                    && win.is_focused().unwrap_or(false)
                {
                    fallback_focused_sid = sid;
                }
            }
        }
        (any_ready, focus_epoch_before, fallback_focused_sid)
    };
    let (ready, focus_epoch_before, fallback_sid) = check_ready_and_fallback();
    if !enabled || !ready {
        stop_shortcut_tap_runtime(state);
        return Ok(());
    }
    let my_epoch = state.shortcut_tap_epoch.fetch_add(1, Ordering::AcqRel) + 1;

    // 必须在获取 Level 4 `shortcut_tap` 锁前完成兜底焦点与剪贴板门控对齐（严禁持 Level 4 锁时调用 Level 2 `sessions`）。
    let _ = resolve_authoritative_tap_sid(state, focus_epoch_before, fallback_sid);

    {
        let slot = state.shortcut_tap.lock().unwrap_or_else(|e| e.into_inner());
        if state.shortcut_tap_epoch.load(Ordering::Acquire) != my_epoch {
            return Ok(());
        }
        if let Some(tap) = slot.as_ref() {
            let target_sid = state.resolve_focused_controllable_sid_fast();
            tap.set_enabled(true);
            tap.set_exceptions(exceptions);
            tap.set_focused_session(target_sid);
            return Ok(());
        }
    }

    let app_cb = app.clone();
    let on_event = Arc::new(move |ev: rc_input_macos::InterceptedShortcutEvent| {
        // 严格按 `ev.target_sid`（由拦截器在按下时锁定归属）+ 共享读锁 `input_targets.read()` 定向投递，
        // 绝不读取易变 `focused_session_id` 路由释放事件，也绝不触碰 `sessions` / `entry.state` 粗锁，
        // 杜绝多会话串台、失焦丢释放与 `kCGEventTapDisabledByTimeout`。
        let st = app_cb.state::<AppState>();
        if ev.pressed && st.is_client_locked() {
            return;
        }
        let sid = ev.target_sid;
        if sid == 0 {
            return;
        }
        let target = {
            let guard = st.input_targets.read().unwrap_or_else(|e| e.into_inner());
            guard.get(&sid).cloned()
        };
        let Some(target) = target else {
            return;
        };
        target.send_native_key(ev.scancode, ev.pressed, ev.modifiers);
    });

    let tap = rc_input_macos::SystemShortcutTap::spawn(true, exceptions, on_event)?;
    let (still_ready, focus_epoch_after, fallback_sid_after) = check_ready_and_fallback();
    if still_ready {
        let _ = resolve_authoritative_tap_sid(state, focus_epoch_after, fallback_sid_after);
    }

    let redundant = {
        let mut slot = state.shortcut_tap.lock().unwrap_or_else(|e| e.into_inner());
        let epoch_current = state.shortcut_tap_epoch.load(Ordering::Acquire) == my_epoch;
        if !epoch_current || !still_ready {
            tap.set_enabled(false);
            Some(tap)
        } else {
            let target_sid = state.resolve_focused_controllable_sid_fast();
            if let Some(existing) = slot.as_ref() {
                existing.set_enabled(true);
                existing.set_exceptions(exceptions);
                existing.set_focused_session(target_sid);
                tap.set_enabled(false);
                Some(tap)
            } else {
                tap.set_focused_session(target_sid);
                *slot = Some(tap);
                None
            }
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

/// 更新 S1 远控窗口获焦的可控会话 ID 至系统快捷键拦截器（`0` 表示失焦或不可控；先向原归属会话定向释放）。
pub(crate) fn notify_session_window_focus(state: &AppState, sid: u64) {
    #[cfg(target_os = "macos")]
    {
        if let Some(tap) = state
            .shortcut_tap
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            tap.set_focused_session(sid);
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (state, sid);
    }
}

/// 兜底对齐 S1 会话窗口的出站剪贴板门控：异步派发至 AppKit 主线程，确保在已排队的
/// `win.set_focus()`（及前窗失焦事件）之后再采样 `focus_epoch` 与 `win.is_focused()`，
/// 既绝不阻塞 Tokio 异步工作线程，又消除跨线程 `focus_epoch` 误拒。
pub(crate) fn reconcile_session_window_clipboard_focus(
    app: &AppHandle,
    state: &AppState,
    sid: u64,
) {
    if sid == 0 || state.is_client_locked() {
        return;
    }
    let app_main = app.clone();
    let _ = app.run_on_main_thread(move || {
        let st = app_main.state::<AppState>();
        if st.is_client_locked() {
            return;
        }
        let focus_epoch_before = st.focus_epoch.load(Ordering::Acquire);
        let label = crate::window::labels::WindowLabel::Session(sid).to_label_string();
        let is_focused = app_main
            .get_webview_window(&label)
            .is_some_and(|win| win.is_focused().unwrap_or(false));
        if is_focused && st.claim_fallback_focused_session(sid, focus_epoch_before) {
            request_session_clipboard_sync(&st, sid);
        }
    });
}

/// 当指定 `sid` 失焦、销毁、切入只读或断开前，先定向释放其残留系统快捷键按压态并按需清零焦点（绝不误伤已获焦的新会话）。
pub(crate) fn clear_shortcut_tap_focus_if_sid(state: &AppState, sid: u64) {
    #[cfg(target_os = "macos")]
    {
        if let Some(tap) = state
            .shortcut_tap
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            tap.clear_focused_session_if_sid(sid);
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (state, sid);
    }
}

/// IPC 命令：S1 窗口内打开菜单/弹窗或聚焦输入框时暂停/恢复该会话的 macOS 系统快捷键拦截（零阻塞叶操作）。
#[tauri::command]
pub fn set_session_shortcut_tap_suspended(
    suspended: bool,
    window: WebviewWindow,
    state: State<'_, AppState>,
) {
    let Some(sid) = crate::window::labels::parse_session_window_sid_fast(window.label()) else {
        return;
    };
    #[cfg(target_os = "macos")]
    {
        if let Some(tap) = state
            .shortcut_tap
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            tap.set_overlay_suspended(sid, suspended);
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (sid, suspended, state);
    }
}

/// IPC 命令：保存并实时应用外设偏好（发送系统快捷键、例外快捷键列表、鼠标模式；在阻塞线程池串行执行）。
#[tauri::command]
pub async fn set_session_peripherals(
    send_system_shortcuts: Option<bool>,
    shortcut_exceptions: Option<Vec<String>>,
    mouse_mode: Option<String>,
    persist: Option<bool>,
    session_id: Option<u64>,
    app: AppHandle,
    window: WebviewWindow,
) -> Result<AppPrefs, String> {
    let target_sid = resolve_optional_command_session_id(&window, session_id)?;
    {
        let state = app.state::<AppState>();
        state.require_unlocked()?;
        state.require_authenticated()?;
        ensure_session_not_watch_only(&state, target_sid, "外设与快捷键设置")?;
    }
    let app_bg = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app_bg.state::<AppState>();
        let _periph_mut = state
            .peripherals_mutation_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        ensure_session_not_watch_only(&state, target_sid, "外设与快捷键设置")?;
        let do_persist = persist.unwrap_or(true);
        let (prev_fields, next_prefs) = if do_persist {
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
                        if let Ok(_fl) = rc_ui::file_lock::acquire_file_lock_or_err(
                            &prefs_path,
                            Duration::from_secs(3),
                        ) {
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
                        } else {
                            eprintln!("[rc-ui] 回滚快捷键偏好获取文件锁超时，跳过本次磁盘回滚");
                        }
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
            let targets = if target_sid != 0 {
                state.get_session_entry(target_sid).into_iter().collect()
            } else {
                state.all_session_entries()
            };
            for entry in targets {
                let guard = entry.state.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(active) = guard.active.as_ref() {
                    if !active.disconnecting && !active.watch_only {
                        active.handle.send_display_ctrl(
                            rc_client_core::display_ctrl::DisplayControlMsg::SetMouseMode {
                                mode: norm.to_string(),
                            },
                        );
                    }
                }
            }
        }

        Ok(sanitize_app_prefs_for_ui(next_prefs))
    })
    .await
    .map_err(|e| format!("保存外设与快捷键偏好任务异常：{e}"))?
}

/// IPC 命令：请求目标被控端刷新全部可用物理与虚拟显示器列表。
#[tauri::command]
pub fn list_session_displays(
    session_id: Option<u64>,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<(), String> {
    state.require_unlocked()?;
    state.require_authenticated()?;
    let sid = resolve_command_session_id(&window, session_id)?;
    let Some(entry) = state.get_session_entry(sid) else {
        return Err("当前无活动远控会话".to_string());
    };
    let guard = entry.state.lock().unwrap_or_else(|e| e.into_inner());
    let Some(active) = guard.active.as_ref() else {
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

/// IPC 命令：切换指定 `sid` 会话当前采集与控制的目标显示器。
#[tauri::command]
pub fn switch_session_display(
    display_id: u32,
    session_id: Option<u64>,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<(), String> {
    state.require_unlocked()?;
    state.require_authenticated()?;
    let sid = resolve_command_session_id(&window, session_id)?;
    let Some(entry) = state.get_session_entry(sid) else {
        return Err("当前无活动远控会话".to_string());
    };
    let guard = entry.state.lock().unwrap_or_else(|e| e.into_inner());
    let Some(active) = guard.active.as_ref() else {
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

/// IPC 命令：在目标被控端创建一个新的虚拟显示器并切至该屏。
#[tauri::command]
pub fn create_session_virtual_display(
    width: Option<u32>,
    height: Option<u32>,
    hidpi: Option<bool>,
    session_id: Option<u64>,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<(), String> {
    state.require_unlocked()?;
    state.require_authenticated()?;
    let sid = resolve_command_session_id(&window, session_id)?;
    let Some(entry) = state.get_session_entry(sid) else {
        return Err("当前无活动远控会话".to_string());
    };
    let guard = entry.state.lock().unwrap_or_else(|e| e.into_inner());
    let Some(active) = guard.active.as_ref() else {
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

/// IPC 命令：销毁目标被控端指定的虚拟显示器。
#[tauri::command]
pub fn remove_session_virtual_display(
    display_id: u32,
    session_id: Option<u64>,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<(), String> {
    state.require_unlocked()?;
    state.require_authenticated()?;
    let sid = resolve_command_session_id(&window, session_id)?;
    let Some(entry) = state.get_session_entry(sid) else {
        return Err("当前无活动远控会话".to_string());
    };
    let guard = entry.state.lock().unwrap_or_else(|e| e.into_inner());
    let Some(active) = guard.active.as_ref() else {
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
