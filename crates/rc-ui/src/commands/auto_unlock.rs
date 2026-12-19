//! 被控端系统登录密码本机钥匙串托管、在线预校验与「连接时自动解锁锁屏」控制面编排。
//!
//! 设计红线：
//! - 全模块 `#![deny(unsafe_code)]`，明文密码仅经 `Zeroizing<String>` 与登录钥匙串流转，绝不回传前端或落盘 JSON；
//! - 自动解锁仅由 Rust 后端 `AutoDesktopUnlockMachine` 唯一驱动，前端仅负责展示与转发取消/配置命令；
//! - 提前录入密码绝不暗地新建远控会话：仅当已有到该设备的活动 Owner 会话且对端通告
//!   `peer_supports_password_verify() == true` 时在线校验（8 秒硬超时），否则直接本地加密保存；
//! - 登出 / 踢线 / 切服时级联清空全部设备自动解锁偏好与钥匙串条目；移除设备时级联清理对应设备条目。

#![deny(unsafe_code)]

use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use rc_ui::app_prefs;
use rc_ui::auto_unlock::{
    canonical_device_cred_key, legacy_fallback_cred_key, AutoDesktopUnlockAction,
    AutoDesktopUnlockContext, AutoDesktopUnlockPhase, AutoDesktopUnlockSurface,
};
use rc_ui::display_ctrl::DesktopUnlockPrivacyConfig;
use tauri::{AppHandle, Emitter, Manager, WebviewWindow};
use zeroize::Zeroizing;

use crate::state::{
    ActiveSession, AppState, PendingPasswordVerify, SessionEntry, VerifyPasswordReply,
};
use crate::window::labels::{resolve_command_session_id, WindowLabel};

/// 在线系统密码预校验的硬超时时长（防止弱网或对端掉线导致前端按钮永久转圈）。
const ONLINE_PASSWORD_VERIFY_TIMEOUT: Duration = Duration::from_secs(8);

/// 单个设备的自动解锁与本地密码记忆状态摘要（零明文，安全返回前端）。
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceAutoUnlockStatus {
    /// 规范化设备键。
    pub device_key: String,
    /// 是否开启「连接时自动解锁被控端锁屏」。
    pub auto_unlock_enabled: bool,
    /// 本机登录钥匙串是否存有该设备的系统登录密码。
    pub has_saved_password: bool,
    /// 当前是否已有到该设备的活动 Owner 会话且对端支持在线预校验密码。
    pub online_verifiable: bool,
}

/// 保存被控端系统登录密码命令的结构化回执。
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveDevicePasswordOutcome {
    /// 是否已写入本机登录钥匙串。
    pub saved: bool,
    /// 本次保存前是否已通过目标被控端在线核验真伪。
    pub verified_online: bool,
    /// 保存后的「连接时自动解锁」开关状态。
    pub auto_unlock_enabled: bool,
    /// 给用户展示的温和状态说明。
    pub hint: String,
}

/// 从活动会话元数据提取 `(规范键, 历史兼容回查键)`。
#[must_use]
pub(crate) fn session_cred_keys(active: &ActiveSession) -> Option<(String, Option<String>)> {
    let raw = if !active.meta.device_key.trim().is_empty() {
        active.meta.device_key.trim()
    } else {
        active.meta.target.trim()
    };
    let canonical = canonical_device_cred_key(raw, active.meta.relay_target_id.as_deref())?;
    let legacy = legacy_fallback_cred_key(raw, &canonical);
    Some((canonical, legacy))
}

/// 广播会话级自动解锁运行态至主窗口与对应 S1 会话窗口。
pub(crate) fn emit_auto_unlock_state(
    app: &AppHandle,
    sid: u64,
    in_flight: bool,
    auto: bool,
    message: Option<&str>,
) {
    let payload = serde_json::json!({
        "sessionId": sid,
        "inFlight": in_flight,
        "auto": auto,
        "message": message,
    });
    let _ = app.emit_to("main", "session://auto-unlock-state", &payload);
    let label = WindowLabel::Session(sid).to_label_string();
    let _ = app.emit_to(&label, "session://auto-unlock-state", &payload);
}

/// 计算当前会话在自动解锁视角下的控制面形态（精确区分纯工具无头与单应用窗口模式 / S1 全屏桌面）。
#[cfg(test)]
#[must_use]
pub(crate) fn resolve_auto_unlock_surface(
    st: &AppState,
    sid: u64,
    tools_only: bool,
) -> AutoDesktopUnlockSurface {
    let globals = snapshot_auto_unlock_globals(st, sid);
    resolve_surface_from_flags(tools_only, globals.window_mode_active)
}

#[must_use]
fn resolve_surface_from_flags(
    tools_only: bool,
    window_mode_active: bool,
) -> AutoDesktopUnlockSurface {
    if !tools_only {
        AutoDesktopUnlockSurface::Desktop
    } else if window_mode_active {
        AutoDesktopUnlockSurface::WindowMode
    } else {
        AutoDesktopUnlockSurface::ToolsOnly
    }
}

/// 锁外预先采样的全局门禁与偏好快照（严格遵守 `Level 1 (prefs/server) -> Level 3 (entry.state)` 锁序）。
struct AutoUnlockGlobalSnapshot {
    client_locked: bool,
    authenticated: bool,
    window_mode_active: bool,
    auto_unlock_prefs: std::collections::BTreeMap<String, bool>,
}

fn snapshot_auto_unlock_globals(st: &AppState, sid: u64) -> AutoUnlockGlobalSnapshot {
    let client_locked = st.is_client_locked();
    let authenticated = st.require_authenticated().is_ok();
    let window_mode_active = (st.window_mode.is_picker_open()
        && st.window_mode.picker_session_id() == Some(sid))
        || st.dock_proxies.has_active_proxies_for_session(sid);
    let auto_unlock_prefs = st
        .prefs
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .device_auto_unlock
        .clone();
    AutoUnlockGlobalSnapshot {
        client_locked,
        authenticated,
        window_mode_active,
        auto_unlock_prefs,
    }
}

fn build_auto_unlock_context(
    globals: &AutoUnlockGlobalSnapshot,
    active: &ActiveSession,
    canonical_key: &str,
    has_saved_password: bool,
) -> AutoDesktopUnlockContext {
    let surface = resolve_surface_from_flags(active.meta.tools_only, globals.window_mode_active);
    let (screen_state_confirmed, screen_locked, login_window, supports_desktop_unlock) =
        match active.host_screen_state.as_ref() {
            Some(s) => (true, s.locked, s.login_window, s.supports_desktop_unlock),
            None => {
                // 兼容老版被控端（初始未锁屏时不发 HostScreenState，但会先发 TerminalLockState { required: false, unlocked: true }）。
                let confirmed_unlocked =
                    !active.terminal_lock_state.required && active.terminal_lock_state.unlocked;
                (confirmed_unlocked, false, false, false)
            }
        };
    let cooldown_active = active
        .terminal_cooldown_until
        .is_some_and(|until| until > Instant::now());
    let auto_unlock_enabled = globals
        .auto_unlock_prefs
        .get(canonical_key)
        .copied()
        .unwrap_or(false);
    AutoDesktopUnlockContext {
        client_locked: globals.client_locked,
        authenticated: globals.authenticated,
        watch_only: active.watch_only,
        surface,
        screen_state_confirmed,
        screen_locked,
        login_window,
        supports_desktop_unlock,
        auto_unlock_enabled,
        has_saved_password,
        manual_in_flight: active.desktop_unlock_in_flight,
        cooldown_active,
    }
}

fn build_privacy_after_unlock_for_auto(st: &AppState) -> Option<DesktopUnlockPrivacyConfig> {
    let (saved_mode, saved_preset, custom_fname) = {
        let p = st.prefs.lock().unwrap_or_else(|e| e.into_inner());
        (
            p.privacy_mode.clone(),
            p.privacy_preset.clone(),
            p.privacy_custom_image.clone(),
        )
    };
    let mode = match saved_mode.as_str() {
        "privacy" => "privacy".to_string(),
        "black" => "black".to_string(),
        _ => return None,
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

/// 在不阻塞 `session_poller` 线程的前提下评估当前会话是否应启动自动解锁；
/// 满足 7 道门禁时将钥匙串读取卸出至后台线程，读完后经 `try_commit_dispatch` 二次复核再发包。
pub(crate) fn evaluate_auto_unlock_for_session(app: &AppHandle, st: &AppState, sid: u64) {
    if sid == 0 {
        return;
    }
    // 严格遵守锁序 DAG：在进入 `sessions` / `entry.state` 之前完成全部 Level 1 / `dock_proxies` 采样。
    let globals = snapshot_auto_unlock_globals(st, sid);
    let Some(entry) = st.get_session_entry(sid) else {
        return;
    };

    enum EvalOutcome {
        Noop {
            cleared_banner: bool,
        },
        Start {
            canonical_key: String,
            legacy_key: Option<String>,
            fallback_user: Option<String>,
            handle_gen: u64,
            seq: u64,
        },
    }

    let outcome = {
        let mut slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
        let crate::state::SessionSlotState {
            active: ref mut active_slot,
            auto_unlock: ref mut auto_unlock_sm,
            ..
        } = *slot;
        let Some(active) = active_slot
            .as_mut()
            .filter(|a| !a.disconnecting && a.meta.connected && a.handle.is_running())
        else {
            return;
        };
        let Some((canonical_key, legacy_key)) = session_cred_keys(active) else {
            return;
        };
        let prev_phase = auto_unlock_sm.phase();
        // 在 poller 热路径不做钥匙串同步 I/O：以 `has_saved_password = true` 试探门禁，
        // 若真进入 `StartAutoUnlock` 则在后台线程读取钥匙串；若实际未存密码则 `on_dispatch_aborted` 静默收敛。
        let ctx = build_auto_unlock_context(&globals, active, &canonical_key, true);
        let fallback_user = active
            .host_screen_state
            .as_ref()
            .and_then(|s| s.username.clone());
        let action = auto_unlock_sm.evaluate(&ctx);
        match action {
            AutoDesktopUnlockAction::None => {
                let cleared_banner = prev_phase != AutoDesktopUnlockPhase::Idle
                    && auto_unlock_sm.phase() == AutoDesktopUnlockPhase::Idle;
                if cleared_banner && prev_phase == AutoDesktopUnlockPhase::AwaitingHostResult {
                    active.desktop_unlock_in_flight = false;
                    active.desktop_unlock_auto_in_flight = false;
                }
                EvalOutcome::Noop { cleared_banner }
            }
            AutoDesktopUnlockAction::StartAutoUnlock { handle_gen, seq } => EvalOutcome::Start {
                canonical_key,
                legacy_key,
                fallback_user,
                handle_gen,
                seq,
            },
        }
    };

    let (canonical_key, legacy_key, fallback_user, handle_gen, seq) = match outcome {
        EvalOutcome::Noop { cleared_banner } => {
            if cleared_banner {
                emit_auto_unlock_state(app, sid, false, true, None);
            }
            return;
        }
        EvalOutcome::Start {
            canonical_key,
            legacy_key,
            fallback_user,
            handle_gen,
            seq,
        } => (canonical_key, legacy_key, fallback_user, handle_gen, seq),
    };

    let keychain = st.keychain.clone();
    let app_bg = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let loaded = keychain.load_password_with_fallback(&canonical_key, legacy_key.as_deref());
        let state = app_bg.state::<AppState>();
        // 严格锁序：先采样 Level 1，再获取 sessions -> entry.state。
        let globals = snapshot_auto_unlock_globals(&state, sid);
        let privacy_cfg = build_privacy_after_unlock_for_auto(&state);
        let Some(entry) = state.get_session_entry(sid) else {
            return;
        };

        let secret = match loaded {
            Ok(Some(pw)) => pw,
            Ok(None) => {
                let mut slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
                let _ = slot.auto_unlock.on_dispatch_aborted(handle_gen, seq);
                return;
            }
            Err(err) => {
                eprintln!("[rc-ui] 自动解锁读取钥匙串密码失败（不删除已存凭据）: {err}");
                let mut slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
                let _ = slot.auto_unlock.on_dispatch_aborted(handle_gen, seq);
                return;
            }
        };

        let submitted = {
            let mut slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
            let mut ctx_opt = None;
            if let Some(active) = slot.active.as_ref().filter(|a| {
                !a.disconnecting
                    && a.meta.connected
                    && a.handle.is_running()
                    && a.handle_gen == handle_gen
            }) {
                ctx_opt = Some(build_auto_unlock_context(
                    &globals,
                    active,
                    &canonical_key,
                    true,
                ));
            }
            let Some(ctx) = ctx_opt else {
                let _ = slot.auto_unlock.on_dispatch_aborted(handle_gen, seq);
                return;
            };
            if !slot.auto_unlock.try_commit_dispatch(handle_gen, seq, &ctx) {
                let _ = slot.auto_unlock.on_dispatch_aborted(handle_gen, seq);
                return;
            }
            let Some(active) = slot.active.as_mut() else {
                let _ = slot.auto_unlock.on_dispatch_aborted(handle_gen, seq);
                return;
            };
            active.clear_pending_desktop_remember();
            active.desktop_unlock_in_flight = true;
            active.desktop_unlock_auto_in_flight = true;
            active.desktop_unlock_seq = entry.next_desktop_unlock_seq();
            match active
                .handle
                .submit_desktop_unlock((*secret).clone(), fallback_user, privacy_cfg)
            {
                Ok(()) => true,
                Err(err) => {
                    eprintln!("[rc-ui] 提交自动解锁请求失败: {err}");
                    active.desktop_unlock_in_flight = false;
                    active.desktop_unlock_auto_in_flight = false;
                    let _ = slot.auto_unlock.on_dispatch_aborted(handle_gen, seq);
                    false
                }
            }
        };

        if submitted {
            emit_auto_unlock_state(&app_bg, sid, true, true, Some("检测到锁屏，正在自动解锁…"));
        }
    });
}

/// 将 `VerifySystemPasswordResult` 路由回正在等待在线校验的命令调用方。
pub(crate) fn deliver_password_verify_result(
    entry: &SessionEntry,
    handle_gen: u64,
    ok: bool,
    invalid_password: bool,
    error: Option<String>,
    retry_after_secs: u32,
) {
    let waiter = {
        let mut slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
        if slot.orphaned_verify_replies > 0 {
            slot.orphaned_verify_replies -= 1;
            None
        } else if slot
            .pending_password_verify
            .as_ref()
            .is_some_and(|w| w.handle_gen == handle_gen)
        {
            slot.pending_password_verify.take()
        } else {
            None
        }
    };
    if let Some(w) = waiter {
        let _ = w.tx.send(VerifyPasswordReply {
            ok,
            invalid_password,
            error,
            retry_after_secs,
        });
    }
}

/// 在 `prefs_io_lock` + 文件锁下原子更新 `AppPrefs.device_auto_unlock`（纯控制端偏好，不扰动后台服务）。
pub(crate) fn persist_device_auto_unlock_pref(
    state: &AppState,
    mutate: impl FnOnce(&mut app_prefs::AppPrefs) -> bool,
) -> Result<(), String> {
    let prefs_path = app_prefs::default_prefs_path();
    let _io = state
        .prefs_io_lock
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _fl = rc_ui::file_lock::acquire_file_lock_or_err(&prefs_path, Duration::from_secs(3))?;
    let mut next = if state.is_service_proxy() && prefs_path.exists() {
        app_prefs::load_from_path(&prefs_path)
    } else {
        state
            .prefs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    };
    if mutate(&mut next) {
        app_prefs::save_to_path(&prefs_path, &next)?;
        *state.prefs.lock().unwrap_or_else(|e| e.into_inner()) = next;
    }
    Ok(())
}

/// 登出 / 踢线 / 切换服务器时级联清空全部设备的自动解锁开关与本机钥匙串密码。
pub(crate) fn clear_all_device_auto_unlock_and_keychain(state: &AppState) {
    state
        .cred_clear_epoch
        .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    let _ =
        persist_device_auto_unlock_pref(state, app_prefs::AppPrefs::clear_all_device_auto_unlock);
    let _ = state.keychain.delete_all_passwords();
}

/// 移除设备或用户主动清除设备密码时级联删除钥匙串条目并关闭该设备自动解锁开关。
pub(crate) fn clear_device_auto_unlock_and_keychain(state: &AppState, device_key: &str) {
    let Some(canonical) = canonical_device_cred_key(device_key, None) else {
        return;
    };
    let legacy = legacy_fallback_cred_key(device_key, &canonical);
    clear_device_auto_unlock_and_keychain_keys(state, &canonical, legacy.as_deref());
}

/// 按已解析的规范键与可选历史回退键级联删除钥匙串条目并关闭自动解锁开关。
pub(crate) fn clear_device_auto_unlock_and_keychain_keys(
    state: &AppState,
    canonical: &str,
    legacy: Option<&str>,
) {
    state
        .cred_clear_epoch
        .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    let _ = persist_device_auto_unlock_pref(state, |p| p.remove_auto_unlock_for_device(canonical));
    let _ = state
        .keychain
        .delete_password_with_fallback(canonical, legacy);
}

fn find_online_verifiable_session_for_device(
    state: &AppState,
    canonical_key: &str,
) -> Option<(Arc<SessionEntry>, u64)> {
    for entry in state.all_session_entries() {
        let slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(active) = slot
            .active
            .as_ref()
            .filter(|a| !a.disconnecting && !a.watch_only && a.handle.is_running())
        else {
            continue;
        };
        let Some((sess_canonical, _)) = session_cred_keys(active) else {
            continue;
        };
        if sess_canonical == canonical_key && active.handle.peer_supports_password_verify() {
            return Some((Arc::clone(&entry), active.handle_gen));
        }
    }
    None
}

fn build_device_status(
    state: &AppState,
    raw_device_key: &str,
) -> Result<DeviceAutoUnlockStatus, String> {
    let canonical = canonical_device_cred_key(raw_device_key, None)
        .ok_or_else(|| "设备标识无效".to_string())?;
    let legacy = legacy_fallback_cred_key(raw_device_key, &canonical);
    let auto_unlock_enabled = state
        .prefs
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .auto_unlock_for_device(&canonical);
    let has_saved_password = state
        .keychain
        .has_password_with_fallback(&canonical, legacy.as_deref());
    let online_verifiable = find_online_verifiable_session_for_device(state, &canonical).is_some();
    Ok(DeviceAutoUnlockStatus {
        device_key: canonical,
        auto_unlock_enabled,
        has_saved_password,
        online_verifiable,
    })
}

/// IPC 命令：查询单台设备的自动解锁开关与钥匙串记忆状态（绝不返回明文密码）。
#[tauri::command]
pub async fn get_device_auto_unlock_status(
    device_key: String,
    app: AppHandle,
) -> Result<DeviceAutoUnlockStatus, String> {
    {
        let st = app.state::<AppState>();
        st.require_unlocked()?;
        st.require_authenticated()?;
    }
    let app_bg = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let st = app_bg.state::<AppState>();
        build_device_status(&st, &device_key)
    })
    .await
    .map_err(|e| format!("查询设备自动解锁状态任务异常：{e}"))?
}

/// IPC 命令：批量查询给定设备清单及已配置自动解锁设备的钥匙串密码记忆状态（供 W1 设置 → 安全页展示）。
#[tauri::command]
pub async fn list_saved_device_passwords(
    device_keys: Vec<String>,
    app: AppHandle,
) -> Result<Vec<DeviceAutoUnlockStatus>, String> {
    {
        let st = app.state::<AppState>();
        st.require_unlocked()?;
        st.require_authenticated()?;
    }
    let app_bg = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let st = app_bg.state::<AppState>();
        let mut keys: Vec<String> = Vec::new();
        for raw in device_keys {
            if let Some(c) = canonical_device_cred_key(&raw, None) {
                if !keys.contains(&c) {
                    keys.push(c);
                }
            }
        }
        {
            let p = st.prefs.lock().unwrap_or_else(|e| e.into_inner());
            for k in p.device_auto_unlock.keys() {
                if !keys.contains(k) {
                    keys.push(k.clone());
                }
            }
        }
        let mut out = Vec::new();
        for key in keys {
            if let Ok(status) = build_device_status(&st, &key) {
                if status.has_saved_password || status.auto_unlock_enabled {
                    out.push(status);
                }
            }
        }
        Ok(out)
    })
    .await
    .map_err(|e| format!("查询已保存密码列表任务异常：{e}"))?
}

/// IPC 命令：切换指定设备的「连接时自动解锁被控端锁屏」开关。
#[tauri::command]
pub async fn set_device_auto_unlock_enabled(
    device_key: String,
    enabled: bool,
    app: AppHandle,
) -> Result<DeviceAutoUnlockStatus, String> {
    {
        let st = app.state::<AppState>();
        st.require_unlocked()?;
        st.require_authenticated()?;
    }
    let app_bg = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let st = app_bg.state::<AppState>();
        let clear_epoch = st
            .cred_clear_epoch
            .load(std::sync::atomic::Ordering::Acquire);
        let canonical = canonical_device_cred_key(&device_key, None)
            .ok_or_else(|| "设备标识无效".to_string())?;
        let legacy = legacy_fallback_cred_key(&device_key, &canonical);
        if enabled
            && !st
                .keychain
                .has_password_with_fallback(&canonical, legacy.as_deref())
        {
            return Err("请先设置该设备的系统登录密码后再开启自动解锁".to_string());
        }
        if enabled
            && st
                .cred_clear_epoch
                .load(std::sync::atomic::Ordering::Acquire)
                != clear_epoch
        {
            return Err("密码已被清除，请重新设置系统登录密码".to_string());
        }
        persist_device_auto_unlock_pref(&st, |p| {
            p.set_auto_unlock_for_device(&canonical, enabled)
        })?;
        build_device_status(&st, &canonical)
    })
    .await
    .map_err(|e| format!("更新自动解锁开关任务异常：{e}"))?
}

/// IPC 命令：保存（并在条件具备时在线预校验）被控端系统登录密码至本机登录钥匙串。
///
/// 绝不暗地新建会话；仅当当前已存在到该设备的活动 Owner 会话且对端通告 `supports_password_verify` 时
/// 先在线验密（8 秒硬超时），其余场景直接加密存入钥匙串并明确提示将在下次锁屏连接时验证。
#[tauri::command]
pub async fn save_device_os_password(
    device_key: String,
    password: String,
    enable_auto_unlock: Option<bool>,
    app: AppHandle,
) -> Result<SaveDevicePasswordOutcome, String> {
    let pw = Zeroizing::new(password);
    {
        let st = app.state::<AppState>();
        st.require_unlocked()?;
        st.require_authenticated()?;
    }
    if pw.is_empty() || pw.len() > 512 {
        return Err("系统密码不能为空且长度不能超过 512 字节".to_string());
    }
    let enable_auto = enable_auto_unlock.unwrap_or(true);
    let app_bg = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let st = app_bg.state::<AppState>();
        let clear_epoch = st
            .cred_clear_epoch
            .load(std::sync::atomic::Ordering::Acquire);
        let canonical = canonical_device_cred_key(&device_key, None)
            .ok_or_else(|| "设备标识无效".to_string())?;
        let legacy = legacy_fallback_cred_key(&device_key, &canonical);

        let mut verified_online = false;
        let mut hint = "已加密保存至本机钥匙串，将在下次锁屏连接时自动验证".to_string();

        if let Some((entry, handle_gen)) =
            find_online_verifiable_session_for_device(&st, &canonical)
        {
            let (tx, rx) = mpsc::sync_channel::<VerifyPasswordReply>(1);
            let submit_res = {
                let mut slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(active) = slot.active.as_ref().filter(|a| {
                    !a.disconnecting
                        && !a.watch_only
                        && a.handle_gen == handle_gen
                        && a.handle.is_running()
                        && a.handle.peer_supports_password_verify()
                }) {
                    if slot.pending_password_verify.is_some() {
                        Err("正在校验该设备的系统密码，请稍候".to_string())
                    } else {
                        let username = active
                            .host_screen_state
                            .as_ref()
                            .and_then(|s| s.username.clone());
                        match active
                            .handle
                            .submit_verify_system_password((*pw).clone(), username)
                        {
                            Ok(()) => {
                                slot.pending_password_verify =
                                    Some(PendingPasswordVerify { handle_gen, tx });
                                Ok(true)
                            }
                            Err(err) => Err(err),
                        }
                    }
                } else {
                    Ok(false)
                }
            };
            match submit_res {
                Ok(true) => match rx.recv_timeout(ONLINE_PASSWORD_VERIFY_TIMEOUT) {
                    Ok(reply) if reply.ok => {
                        verified_online = true;
                        hint = "密码已在线校验通过并加密保存至本机钥匙串".to_string();
                    }
                    Ok(reply) => {
                        return Err(reply.error.unwrap_or_else(|| {
                            if reply.invalid_password {
                                "系统密码错误，请核对后重新输入".to_string()
                            } else {
                                "在线校验系统密码失败，请重试".to_string()
                            }
                        }));
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        let mut slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
                        if slot
                            .pending_password_verify
                            .as_ref()
                            .is_some_and(|w| w.handle_gen == handle_gen)
                        {
                            slot.pending_password_verify = None;
                            if slot.active.as_ref().is_some_and(|a| {
                                !a.disconnecting
                                    && a.handle_gen == handle_gen
                                    && a.handle.is_running()
                            }) {
                                slot.orphaned_verify_replies =
                                    slot.orphaned_verify_replies.saturating_add(1);
                            }
                        }
                        return Err("在线校验系统密码超时，请检查网络连接后重试".to_string());
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        return Err("会话已断开，未能完成在线密码校验，请重试".to_string());
                    }
                },
                Ok(false) => {}
                Err(err) => return Err(err),
            }
        }

        // 等待在线校验返回后二次复检锁屏、登录与清除代次门禁，防止等待期间登出、锁屏或清除后误写钥匙串/偏好。
        st.require_unlocked()?;
        st.require_authenticated()?;
        if st
            .cred_clear_epoch
            .load(std::sync::atomic::Ordering::Acquire)
            != clear_epoch
        {
            return Err("保存期间密码已被清除，请重新保存".to_string());
        }

        st.keychain.save_password(canonical.clone(), pw)?;
        if let Some(old) = legacy.as_deref().filter(|k| *k != canonical) {
            let _ = st.keychain.delete_password(old.to_string());
        }
        if st
            .cred_clear_epoch
            .load(std::sync::atomic::Ordering::Acquire)
            != clear_epoch
            || st.is_client_locked()
            || st.require_authenticated().is_err()
        {
            let _ = st.keychain.delete_password(canonical);
            return Err("保存期间状态已变更，操作已取消".to_string());
        }
        persist_device_auto_unlock_pref(&st, |p| {
            p.set_auto_unlock_for_device(&canonical, enable_auto)
        })?;
        Ok(SaveDevicePasswordOutcome {
            saved: true,
            verified_online,
            auto_unlock_enabled: enable_auto,
            hint,
        })
    })
    .await
    .map_err(|e| format!("保存设备系统密码任务异常：{e}"))?
}

/// IPC 命令：清除指定设备的已保存系统密码并关闭其自动解锁开关。
#[tauri::command]
pub async fn clear_device_os_password(
    device_key: String,
    app: AppHandle,
) -> Result<DeviceAutoUnlockStatus, String> {
    {
        let st = app.state::<AppState>();
        st.require_unlocked()?;
        st.require_authenticated()?;
    }
    let app_bg = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let st = app_bg.state::<AppState>();
        let canonical = canonical_device_cred_key(&device_key, None)
            .ok_or_else(|| "设备标识无效".to_string())?;
        clear_device_auto_unlock_and_keychain(&st, &device_key);
        build_device_status(&st, &canonical)
    })
    .await
    .map_err(|e| format!("清除设备密码任务异常：{e}"))?
}

/// IPC 命令：一键清空全部设备的已保存系统密码与自动解锁开关。
#[tauri::command]
pub async fn clear_all_device_os_passwords(app: AppHandle) -> Result<(), String> {
    {
        let st = app.state::<AppState>();
        st.require_unlocked()?;
        st.require_authenticated()?;
    }
    let app_bg = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let st = app_bg.state::<AppState>();
        st.cred_clear_epoch
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        persist_device_auto_unlock_pref(&st, app_prefs::AppPrefs::clear_all_device_auto_unlock)?;
        st.keychain.delete_all_passwords()
    })
    .await
    .map_err(|e| format!("清空全部已保存密码任务异常：{e}"))?
}

/// IPC 命令：取消当前会话正在进行的自动解锁（若已发往被控端则补发 `DesktopUnlockCancel` 立即中断键击）。
#[tauri::command]
pub fn cancel_auto_desktop_unlock(
    window: WebviewWindow,
    session_id: Option<u64>,
    app: AppHandle,
) -> Result<bool, String> {
    let st = app.state::<AppState>();
    st.require_unlocked()?;
    st.require_authenticated()?;
    let target_sid = match WindowLabel::parse(window.label()) {
        Some(WindowLabel::Main) => session_id
            .filter(|&s| s > 0)
            .or_else(|| st.window_mode.picker_session_id())
            .or_else(|| st.single_session_entry().map(|e| e.sid)),
        Some(label) if label.sid().is_some() => {
            Some(resolve_command_session_id(&window, session_id)?)
        }
        _ => return Err("当前窗口无权取消自动解锁".to_string()),
    };
    let Some(sid) = target_sid else {
        return Ok(false);
    };
    let Some(entry) = st.get_session_entry(sid) else {
        return Ok(false);
    };
    let cancelled = {
        let mut slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
        let outcome = slot.auto_unlock.on_cancel_auto_unlock();
        if outcome.should_send_wire_cancel {
            if let Some(active) = slot
                .active
                .as_mut()
                .filter(|a| !a.disconnecting && a.handle.is_running())
            {
                if active.desktop_unlock_auto_in_flight {
                    active.desktop_unlock_auto_in_flight = false;
                    active.desktop_unlock_in_flight = false;
                }
                active.handle.cancel_desktop_unlock();
                slot.canceled_auto_unlock_replies =
                    slot.canceled_auto_unlock_replies.saturating_add(1);
            }
        }
        outcome.was_in_flight
    };
    if cancelled {
        emit_auto_unlock_state(&app, sid, false, true, None);
    }
    Ok(cancelled)
}
