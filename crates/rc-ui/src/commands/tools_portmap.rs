//! W4 TCP 端口映射增删启停与按设备持久化恢复 IPC 命令。

use std::path::Path;
use std::time::Duration;

use rc_tools::{PortMapRuleSnapshot, PortMapStatus};
use rc_ui::app_prefs::{self, SavedPortMapRule};
use rc_ui::model;
use tauri::{AppHandle, Manager, WebviewWindow};

use crate::main_app::emit_router;
use crate::state::{AppState, PortMapConflictNotice};
use crate::window::labels::{resolve_command_session_id, WindowLabel};

use super::service_lifecycle::notify_background_services_reload;
use super::tools_file::{session_tools, session_tools_with_portmap_key};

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
    let Ok(_file_lock) = rc_ui::file_lock::acquire_file_lock_or_err(path, Duration::from_secs(3))
    else {
        eprintln!("[rc-ui] 持久化端口映射规则获取 prefs.json 文件锁超时，跳过本次写盘");
        return;
    };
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

/// 端口映射恢复操作抽象（生产期由 `ToolClientHandle` 实现，单测期可直接对接真实 `PortMapClientEngine`）。
pub(super) trait PortMapRestoreOps {
    fn list_rules(&self) -> Vec<PortMapRuleSnapshot>;
    fn add_rule_with_enabled(
        &self,
        name: String,
        local_port: u16,
        target_addr: String,
        target_port: u16,
        enabled: bool,
    ) -> Result<(PortMapRuleSnapshot, Vec<PortMapRuleSnapshot>), String>;
    fn toggle_rule(
        &self,
        id: u64,
        enabled: bool,
    ) -> Result<(PortMapRuleSnapshot, Vec<PortMapRuleSnapshot>), String>;
}

impl PortMapRestoreOps for rc_ui::session_bridge::ToolClientHandle {
    fn list_rules(&self) -> Vec<PortMapRuleSnapshot> {
        self.portmap_list()
    }

    fn add_rule_with_enabled(
        &self,
        name: String,
        local_port: u16,
        target_addr: String,
        target_port: u16,
        enabled: bool,
    ) -> Result<(PortMapRuleSnapshot, Vec<PortMapRuleSnapshot>), String> {
        self.portmap_add_with_enabled(name, local_port, target_addr, target_port, enabled)
    }

    fn toggle_rule(
        &self,
        id: u64,
        enabled: bool,
    ) -> Result<(PortMapRuleSnapshot, Vec<PortMapRuleSnapshot>), String> {
        self.portmap_toggle(id, enabled)
    }
}

/// 将已保存的端口映射规则恢复到指定会话工具句柄；遇到已启用规则绑定本地端口失败（如多设备 `AddrInUse` 冲突）时，
/// 自动将新添加规则切换为禁用态（不覆盖磁盘偏好）并返回 `(local_port, rule_name, error)` 冲突清单（P1-4）。
pub(super) fn restore_saved_portmaps_into_tools<T: PortMapRestoreOps>(
    tools: &T,
    saved: Vec<SavedPortMapRule>,
) -> Vec<(u16, String, String)> {
    let existing = tools.list_rules();
    let mut conflicts: Vec<(u16, String, String)> = Vec::new();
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
        let res = tools.add_rule_with_enabled(
            rule.name.clone(),
            rule.local_port,
            rule.target_addr.clone(),
            rule.target_port,
            rule.enabled,
        );
        match res {
            Ok((added, _)) if rule.enabled && added.status == PortMapStatus::Fail => {
                // P1-4：多设备并发本地端口冲突时 `add_rule_with_enabled` 返回 `Ok((status=Fail, ..))`，
                // 需显式暂停规则（保留禁用态且不污染磁盘偏好）并上报冲突提示。
                let err = added
                    .error
                    .unwrap_or_else(|| format!("本地端口 {} 绑定失败", rule.local_port));
                let _ = tools.toggle_rule(added.id, false);
                conflicts.push((rule.local_port, rule.name, err));
            }
            Ok(_) | Err(_) => {}
        }
    }
    conflicts
}

/// 在远控会话首次协商完成后按 `(sid, handle_gen)` 自动恢复该设备持久化的 W4 TCP 端口映射规则；
/// 多设备同时使用相同本地端口导致 `AddrInUse` 时自动降级为禁用态保留规则并通知用户（P1-4）。
pub(crate) fn restore_saved_portmaps_for_session(
    app: &AppHandle,
    state: &AppState,
    sid: u64,
    handle_gen: u64,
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
    let Some(entry) = state.get_session_entry(sid) else {
        return;
    };
    let (tools, device_name) = {
        let slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(active) = slot.active.as_ref() else {
            return;
        };
        if active.id != sid
            || active.handle_gen != handle_gen
            || active.watch_only
            || active.disconnecting
            || !active.meta.tool_permissions.allow_port_map
            || !active.handle.is_running()
        {
            return;
        }
        let dev_name = if !active.meta.device_name.trim().is_empty() {
            active.meta.device_name.clone()
        } else {
            active.meta.target.clone()
        };
        (active.handle.tools(), dev_name)
    };
    let conflicts = restore_saved_portmaps_into_tools(&tools, saved);
    if conflicts.is_empty() {
        return;
    }
    let portmap_label = WindowLabel::PortMap(sid).to_label_string();
    let portmap_window_open = app.get_webview_window(&portmap_label).is_some();
    let portmap_ready = {
        let slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
        slot.portmap_window_ready
    };
    let mut undelivered = Vec::new();
    for (local_port, name, err) in conflicts {
        let delivered_to_portmap = portmap_ready
            && emit_router::emit_portmap_conflict_to_portmap_window(
                app,
                sid,
                &device_name,
                local_port,
                &name,
                &err,
            );
        if !delivered_to_portmap {
            if !portmap_window_open {
                emit_router::emit_portmap_conflict_to_main(
                    app,
                    sid,
                    &device_name,
                    local_port,
                    &name,
                    &err,
                );
            }
            undelivered.push(PortMapConflictNotice {
                handle_gen,
                device_name: device_name.clone(),
                local_port,
                rule_name: name,
                reason: err,
            });
        }
    }
    if !undelivered.is_empty() {
        const MAX_PENDING_CONFLICTS: usize = 16;
        let late_deliver: Vec<PortMapConflictNotice> = {
            let mut slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
            let same_gen = slot
                .active
                .as_ref()
                .is_some_and(|a| a.id == sid && a.handle_gen == handle_gen && !a.disconnecting);
            if !same_gen {
                Vec::new()
            } else if slot.portmap_window_ready {
                // 若在首次读锁与二次入队之间 `portmap_list` 已把窗口标记为 ready 并排空缓冲，
                // 直接出锁补发至 `portmap-{sid}`，消除 lost-wakeup 竞态窗口。
                undelivered
            } else {
                slot.pending_portmap_conflicts
                    .retain(|n| n.handle_gen == handle_gen);
                for notice in undelivered {
                    if slot.pending_portmap_conflicts.len() >= MAX_PENDING_CONFLICTS {
                        break;
                    }
                    slot.pending_portmap_conflicts.push(notice);
                }
                Vec::new()
            }
        };
        for notice in late_deliver {
            let _ = emit_router::emit_portmap_conflict_to_portmap_window(
                app,
                sid,
                &notice.device_name,
                notice.local_port,
                &notice.rule_name,
                &notice.reason,
            );
        }
    }
}

/// IPC 命令：列出指定 `sid` 会话的全部 TCP 端口映射规则（无活动会话或处于观看模式时返回空表）。
#[tauri::command]
pub async fn portmap_list(
    session_id: Option<u64>,
    app: AppHandle,
    window: WebviewWindow,
) -> Result<Vec<PortMapRuleSnapshot>, String> {
    let Ok(sid) = resolve_command_session_id(&window, session_id) else {
        return Ok(Vec::new());
    };
    let app_bg = app.clone();
    let from_portmap_window = window.label() == format!("portmap-{sid}");
    tauri::async_runtime::spawn_blocking(move || {
        let state = app_bg.state::<AppState>();
        let rules = match session_tools(&state, sid) {
            Ok(tools) => tools.portmap_list(),
            Err(_) => Vec::new(),
        };
        if from_portmap_window {
            if let Some(entry) = state.get_session_entry(sid) {
                let pending: Vec<PortMapConflictNotice> = {
                    let mut slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
                    slot.portmap_window_ready = true;
                    let cur_gen = slot.active.as_ref().map(|a| a.handle_gen);
                    let drained: Vec<PortMapConflictNotice> =
                        std::mem::take(&mut slot.pending_portmap_conflicts);
                    match cur_gen {
                        Some(g) => drained.into_iter().filter(|n| n.handle_gen == g).collect(),
                        None => Vec::new(),
                    }
                };
                for notice in pending {
                    let _ = emit_router::emit_portmap_conflict_to_portmap_window(
                        &app_bg,
                        sid,
                        &notice.device_name,
                        notice.local_port,
                        &notice.rule_name,
                        &notice.reason,
                    );
                }
            }
        }
        rules
    })
    .await
    .map_err(|e| format!("读取端口映射列表任务异常：{e}"))
}

/// IPC 命令：为指定 `sid` 会话添加一条 TCP 端口映射规则并持久化到设备偏好。
#[tauri::command]
pub async fn portmap_add(
    name: String,
    local_port: u16,
    target_addr: String,
    target_port: u16,
    session_id: Option<u64>,
    app: AppHandle,
    window: WebviewWindow,
) -> Result<PortMapRuleSnapshot, String> {
    let sid = resolve_command_session_id(&window, session_id)?;
    let name = name.trim().to_string();
    let target_addr = target_addr.trim().to_string();
    validate_portmap_add(&name, local_port, &target_addr, target_port)?;
    let app_bg = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app_bg.state::<AppState>();
        let (tools, device_key) = session_tools_with_portmap_key(&state, sid)?;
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

/// IPC 命令：启用或暂停指定 `sid` 会话的 TCP 端口映射规则并同步持久化。
#[tauri::command]
pub async fn portmap_toggle(
    id: u64,
    enabled: bool,
    session_id: Option<u64>,
    app: AppHandle,
    window: WebviewWindow,
) -> Result<PortMapRuleSnapshot, String> {
    let sid = resolve_command_session_id(&window, session_id)?;
    let app_bg = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app_bg.state::<AppState>();
        let (tools, device_key) = session_tools_with_portmap_key(&state, sid)?;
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

/// IPC 命令：删除指定 `sid` 会话的 TCP 端口映射规则并同步持久化。
#[tauri::command]
pub async fn portmap_delete(
    id: u64,
    session_id: Option<u64>,
    app: AppHandle,
    window: WebviewWindow,
) -> Result<(), String> {
    let sid = resolve_command_session_id(&window, session_id)?;
    let app_bg = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app_bg.state::<AppState>();
        let (tools, device_key) = session_tools_with_portmap_key(&state, sid)?;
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
