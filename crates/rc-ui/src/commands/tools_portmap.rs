//! W4 TCP 端口映射增删启停与按设备持久化恢复 IPC 命令。

use std::path::Path;
use std::time::Duration;

use rc_tools::PortMapRuleSnapshot;
use rc_ui::app_prefs::{self, SavedPortMapRule};
use rc_ui::config_paths;
use rc_ui::model::{self};
use tauri::{AppHandle, Manager};

use crate::state::AppState;

use super::service_lifecycle::notify_background_services_reload;
use super::tools_file::{active_session_tools, active_session_tools_with_portmap_key};

/// 校验 W4 添加端口映射参数（M10：名称、非零端口与目标地址）。
pub(super) fn validate_portmap_add(
    name: &str,
    local_port: u16,
    target_addr: &str,
    target_port: u16,
) -> Result<(), String> {
    model::validate_map_name(name)?;
    if local_port == 0 || target_port == 0 {
        return Err("端口不能为 0，范围必须为 1–65535".to_string());
    }
    model::validate_target_addr(target_addr)?;
    Ok(())
}

fn persist_portmaps_locked(
    state: &AppState,
    _io_guard: &std::sync::MutexGuard<'_, ()>,
    device_key: &str,
    rules: &[PortMapRuleSnapshot],
    path: &Path,
) {
    let clean_key = device_key.trim();
    if clean_key.is_empty() {
        return;
    }
    let _file_lock = config_paths::acquire_file_lock(path, Duration::from_secs(3));
    let saved: Vec<SavedPortMapRule> = rules
        .iter()
        .map(|r| SavedPortMapRule {
            name: r.name.clone(),
            local_port: r.local_port,
            target_addr: r.target_addr.clone(),
            target_port: r.target_port,
            enabled: r.enabled,
        })
        .collect();
    let mut next = if state.is_service_proxy() && path.exists() {
        app_prefs::load_from_path(path)
    } else {
        state
            .prefs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    };
    next.set_device_portmaps(clean_key, saved);
    let _ = app_prefs::save_to_path(path, &next);
    *state.prefs.lock().unwrap_or_else(|e| e.into_inner()) = next;
    notify_background_services_reload(state, false);
}

#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn persist_portmaps_to_path(
    state: &AppState,
    device_key: &str,
    rules: &[PortMapRuleSnapshot],
    path: &Path,
) {
    let io_guard = state
        .prefs_io_lock
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    persist_portmaps_locked(state, &io_guard, device_key, rules, path);
}

/// 在远控会话首次协商完成后自动恢复该设备持久化的 W4 TCP 端口映射规则。
pub(crate) fn restore_saved_portmaps_for_active_session(
    state: &AppState,
    sid: u64,
    device_key: &str,
) {
    if state.require_authenticated().is_err() {
        return;
    }
    let clean_key = device_key.trim();
    if clean_key.is_empty() {
        return;
    }
    let saved = {
        let prefs = state.prefs.lock().unwrap_or_else(|e| e.into_inner());
        prefs.saved_portmaps.get(clean_key).cloned()
    };
    let Some(saved) = saved else {
        return;
    };
    if saved.is_empty() {
        return;
    }
    let tools = {
        let slot = state.session.lock().unwrap_or_else(|e| e.into_inner());
        let Some(active) = slot.as_ref() else {
            return;
        };
        if active.id != sid
            || active.watch_only
            || active.disconnecting
            || !active.handle.is_running()
        {
            return;
        }
        active.handle.tools()
    };
    let _io = state
        .prefs_io_lock
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let existing = tools.portmap_list();
    for rule in saved {
        let dup = existing.iter().any(|cur| {
            cur.name == rule.name
                && cur.local_port == rule.local_port
                && cur.target_addr == rule.target_addr
                && cur.target_port == rule.target_port
        });
        if dup {
            continue;
        }
        let _ = tools.portmap_add_with_enabled(
            rule.name,
            rule.local_port,
            rule.target_addr,
            rule.target_port,
            rule.enabled,
        );
    }
}

/// IPC 命令：列出当前全部 TCP 端口映射规则（无活动会话或处于观看模式时返回空表；在阻塞线程池读取避免 `hub` 锁争抢）。
#[tauri::command]
pub async fn portmap_list(app: AppHandle) -> Result<Vec<PortMapRuleSnapshot>, String> {
    let app_bg = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app_bg.state::<AppState>();
        match active_session_tools(&state) {
            Ok(tools) => tools.portmap_list(),
            Err(_) => Vec::new(),
        }
    })
    .await
    .map_err(|e| format!("读取端口映射列表任务异常：{e}"))
}

/// IPC 命令：添加一条 TCP 端口映射规则并持久化到设备偏好（M10：校验名称/端口；在阻塞线程池执行绑定与写盘）。
#[tauri::command]
pub async fn portmap_add(
    name: String,
    local_port: u16,
    target_addr: String,
    target_port: u16,
    app: AppHandle,
) -> Result<PortMapRuleSnapshot, String> {
    let name = name.trim().to_string();
    let target_addr = target_addr.trim().to_string();
    validate_portmap_add(&name, local_port, &target_addr, target_port)?;
    let app_bg = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app_bg.state::<AppState>();
        let (tools, device_key) = active_session_tools_with_portmap_key(&state)?;
        let io_guard = state
            .prefs_io_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (rule, all) = tools.portmap_add(name, local_port, target_addr, target_port)?;
        if let Some(ref key) = device_key {
            persist_portmaps_locked(
                &state,
                &io_guard,
                key,
                &all,
                &app_prefs::default_prefs_path(),
            );
        }
        Ok(rule)
    })
    .await
    .map_err(|e| format!("添加端口映射任务异常：{e}"))?
}

/// IPC 命令：启用或暂停指定 TCP 端口映射规则并同步持久化（在阻塞线程池执行）。
#[tauri::command]
pub async fn portmap_toggle(
    id: u64,
    enabled: bool,
    app: AppHandle,
) -> Result<PortMapRuleSnapshot, String> {
    let app_bg = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app_bg.state::<AppState>();
        let (tools, device_key) = active_session_tools_with_portmap_key(&state)?;
        let io_guard = state
            .prefs_io_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (rule, all) = tools.portmap_toggle(id, enabled)?;
        if let Some(ref key) = device_key {
            persist_portmaps_locked(
                &state,
                &io_guard,
                key,
                &all,
                &app_prefs::default_prefs_path(),
            );
        }
        Ok(rule)
    })
    .await
    .map_err(|e| format!("切换端口映射状态任务异常：{e}"))?
}

/// IPC 命令：删除指定 TCP 端口映射规则并同步持久化（在阻塞线程池执行）。
#[tauri::command]
pub async fn portmap_delete(id: u64, app: AppHandle) -> Result<(), String> {
    let app_bg = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app_bg.state::<AppState>();
        let (tools, device_key) = active_session_tools_with_portmap_key(&state)?;
        let io_guard = state
            .prefs_io_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let all = tools.portmap_delete(id)?;
        if let Some(ref key) = device_key {
            persist_portmaps_locked(
                &state,
                &io_guard,
                key,
                &all,
                &app_prefs::default_prefs_path(),
            );
        }
        Ok(())
    })
    .await
    .map_err(|e| format!("删除端口映射任务异常：{e}"))?
}
