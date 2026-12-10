//! W2 文件传输（本地/远端文件操作与传输队列）IPC 命令。

use std::path::{Path, PathBuf};

use rc_tools::{FileEntry, TransferItem};
use rc_ui::session_bridge::ToolClientHandle;
use tauri::{AppHandle, Manager, State, WebviewWindow};

use crate::state::AppState;
use crate::window::labels::resolve_command_session_id;

use super::error::{session_file_transfer_allowed, UiCommandError};
use super::host::sync_prefs_from_disk_if_proxy;
use super::prefs_general::is_macos_package_bundle;

/// W2 本地目录浏览快照（IPC `camelCase`）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalDirSnapshot {
    /// 规范化后的目录路径。
    pub path: String,
    /// 目录下的条目列表。
    pub entries: Vec<FileEntry>,
}

/// 在极短单次持锁窗口内取出指定 `sid` 会话的工具操作句柄及其归一化设备持久化键。
pub(super) fn session_tools_with_portmap_key(
    state: &AppState,
    sid: u64,
) -> Result<(ToolClientHandle, Option<String>), String> {
    state.require_unlocked()?;
    state.require_authenticated()?;
    let Some(entry) = state.get_session_entry(sid) else {
        return Err("请先建立远控会话".to_string());
    };
    let slot = entry.state.lock().unwrap_or_else(|e| e.into_inner());
    let Some(active) = slot.active.as_ref() else {
        return Err("请先建立远控会话".to_string());
    };
    if active.disconnecting || !active.handle.is_running() {
        return Err("请先建立远控会话".to_string());
    }
    if active.watch_only {
        return Err("当前为只读观看模式，无法使用文件传输、终端或端口映射".to_string());
    }
    let raw_key = if !active.meta.device_key.trim().is_empty() {
        active.meta.device_key.trim()
    } else {
        active.meta.target.trim()
    };
    let key = (!raw_key.is_empty()).then(|| raw_key.to_string());
    Ok((active.handle.tools(), key))
}

/// 在极短持锁窗口内取出指定 `sid` 会话的工具操作句柄。
pub(super) fn session_tools(state: &AppState, sid: u64) -> Result<ToolClientHandle, String> {
    session_tools_with_portmap_key(state, sid).map(|(tools, _)| tools)
}

/// 列举本机目录的纯同步实现（在 `spawn_blocking` 中执行，避免阻塞 UI 主线程）。
///
/// 当 `path` 为空时优先使用已配置的文件传输存储目录：
/// - 若为默认目录且尚未创建，自动 `create_dir_all`；
/// - 若存在且为目录则列举；
/// - 若自定义目录已被外部删除或失效，优雅回退至 `rc_tools::default_home_dir()`。
pub(super) fn file_list_local_inner(
    path: Option<String>,
    configured_dir: Option<(&Path, bool)>,
) -> Result<LocalDirSnapshot, String> {
    let target = match path {
        Some(p) if !p.trim().is_empty() => p,
        _ => {
            let mut chosen: Option<PathBuf> = None;
            if let Some((dir, is_default)) = configured_dir {
                if is_default && !dir.exists() {
                    let _ = std::fs::create_dir_all(dir);
                }
                if dir.is_dir() {
                    chosen = Some(dir.to_path_buf());
                }
            }
            chosen
                .unwrap_or_else(rc_tools::default_home_dir)
                .to_string_lossy()
                .into_owned()
        }
    };
    let (resolved, entries) = rc_tools::list_local_dir(&target)?;
    Ok(LocalDirSnapshot {
        path: resolved,
        entries,
    })
}

/// 在本机创建目录的纯同步实现（在 `spawn_blocking` 中执行，避免阻塞 UI 主线程）。
pub(super) fn file_mkdir_local_inner(parent: String, name: String) -> Result<String, String> {
    rc_tools::create_local_dir(&parent, &name)
}

/// IPC 命令：异步列举本机目录（`spawn_blocking`，无需活动远控会话即可工作）。
#[tauri::command]
pub async fn file_list_local(
    path: Option<String>,
    app: AppHandle,
) -> Result<LocalDirSnapshot, String> {
    {
        let state = app.state::<AppState>();
        state.require_unlocked()?;
        state.require_authenticated()?;
    }
    let app_bg = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app_bg.state::<AppState>();
        let prefs = sync_prefs_from_disk_if_proxy(&state);
        let transfer_dir = prefs.resolved_file_transfer_dir();
        let is_default = prefs.is_default_file_transfer_dir();
        file_list_local_inner(path, Some((&transfer_dir, is_default)))
    })
    .await
    .map_err(|e| format!("列举本地目录任务异常：{e}"))?
}

/// IPC 命令：异步在本机指定父目录下创建新目录（`spawn_blocking`，无需活动远控会话即可工作）。
#[tauri::command]
pub async fn file_mkdir_local(
    parent: String,
    name: String,
    state: State<'_, AppState>,
) -> Result<String, String> {
    state.require_unlocked()?;
    state.require_authenticated()?;
    tauri::async_runtime::spawn_blocking(move || file_mkdir_local_inner(parent, name))
        .await
        .map_err(|e| format!("创建本地目录任务异常：{e}"))?
}

/// IPC 命令：异步删除本机文件或目录（`spawn_blocking`）。
#[tauri::command]
pub async fn file_delete_local(path: String, state: State<'_, AppState>) -> Result<(), String> {
    state.require_unlocked()?;
    state.require_authenticated()?;
    tauri::async_runtime::spawn_blocking(move || rc_tools::file_transfer::delete_local_path(&path))
        .await
        .map_err(|e| format!("删除本地文件任务异常：{e}"))?
}

/// IPC 命令：异步重命名本机文件或目录（`spawn_blocking`）。
#[tauri::command]
pub async fn file_rename_local(
    path: String,
    new_name: String,
    state: State<'_, AppState>,
) -> Result<String, String> {
    state.require_unlocked()?;
    state.require_authenticated()?;
    tauri::async_runtime::spawn_blocking(move || {
        rc_tools::file_transfer::rename_local_path(&path, &new_name)
    })
    .await
    .map_err(|e| format!("重命名本地文件任务异常：{e}"))?
}

/// IPC 命令：请求列举远端目录（结果通过 `"file://event"` 定向推送至 `transfer-{sid}`）。
#[tauri::command]
pub async fn file_list_remote(
    path: Option<String>,
    session_id: Option<u64>,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<(), UiCommandError> {
    let sid = resolve_command_session_id(&window, session_id)
        .map_err(UiCommandError::from_validation_error)?;
    let allow_ft = session_file_transfer_allowed(&state, sid);
    let tools = session_tools(&state, sid)
        .map_err(|e| UiCommandError::from_file_tool_error_with_policy(e, allow_ft))?;
    tauri::async_runtime::spawn_blocking(move || tools.file_list_remote(path))
        .await
        .map_err(|e| {
            UiCommandError::from_file_tool_error_with_policy(
                format!("列举远端目录任务异常：{e}"),
                allow_ft,
            )
        })?
        .map_err(|e| {
            let cur_allow_ft = session_file_transfer_allowed(&state, sid);
            UiCommandError::from_file_tool_error_with_policy(e, cur_allow_ft)
        })
}

/// IPC 命令：请求在远端创建目录（结果通过 `"file://event"` 定向推送）。
#[tauri::command]
pub async fn file_mkdir_remote(
    parent: String,
    name: String,
    session_id: Option<u64>,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<(), UiCommandError> {
    let sid = resolve_command_session_id(&window, session_id)
        .map_err(UiCommandError::from_validation_error)?;
    let allow_ft = session_file_transfer_allowed(&state, sid);
    let tools = session_tools(&state, sid)
        .map_err(|e| UiCommandError::from_file_tool_error_with_policy(e, allow_ft))?;
    tauri::async_runtime::spawn_blocking(move || tools.file_mkdir_remote(parent, name))
        .await
        .map_err(|e| {
            UiCommandError::from_file_tool_error_with_policy(
                format!("创建远端目录任务异常：{e}"),
                allow_ft,
            )
        })?
        .map_err(|e| {
            let cur_allow_ft = session_file_transfer_allowed(&state, sid);
            UiCommandError::from_file_tool_error_with_policy(e, cur_allow_ft)
        })
}

/// IPC 命令：请求删除远端文件或目录（结果通过 `"file://event"` 定向推送）。
#[tauri::command]
pub async fn file_delete_remote(
    path: String,
    session_id: Option<u64>,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<(), UiCommandError> {
    let sid = resolve_command_session_id(&window, session_id)
        .map_err(UiCommandError::from_validation_error)?;
    let allow_ft = session_file_transfer_allowed(&state, sid);
    let tools = session_tools(&state, sid)
        .map_err(|e| UiCommandError::from_file_tool_error_with_policy(e, allow_ft))?;
    tauri::async_runtime::spawn_blocking(move || tools.file_delete_remote(path))
        .await
        .map_err(|e| {
            UiCommandError::from_file_tool_error_with_policy(
                format!("删除远端文件任务异常：{e}"),
                allow_ft,
            )
        })?
        .map_err(|e| {
            let cur_allow_ft = session_file_transfer_allowed(&state, sid);
            UiCommandError::from_file_tool_error_with_policy(e, cur_allow_ft)
        })
}

/// IPC 命令：请求重命名远端文件或目录（结果通过 `"file://event"` 定向推送）。
#[tauri::command]
pub async fn file_rename_remote(
    path: String,
    new_name: String,
    session_id: Option<u64>,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<(), UiCommandError> {
    let sid = resolve_command_session_id(&window, session_id)
        .map_err(UiCommandError::from_validation_error)?;
    let allow_ft = session_file_transfer_allowed(&state, sid);
    let tools = session_tools(&state, sid)
        .map_err(|e| UiCommandError::from_file_tool_error_with_policy(e, allow_ft))?;
    tauri::async_runtime::spawn_blocking(move || tools.file_rename_remote(path, new_name))
        .await
        .map_err(|e| {
            UiCommandError::from_file_tool_error_with_policy(
                format!("重命名远端文件任务异常：{e}"),
                allow_ft,
            )
        })?
        .map_err(|e| {
            let cur_allow_ft = session_file_transfer_allowed(&state, sid);
            UiCommandError::from_file_tool_error_with_policy(e, cur_allow_ft)
        })
}

/// IPC 命令：上传本地文件至远端目录，返回传输任务 ID（H12：不阻塞 UI IPC 线程与 60fps 视频线程）。
#[tauri::command]
pub async fn file_upload(
    local_path: String,
    remote_dir: String,
    session_id: Option<u64>,
    conflict_policy: Option<rc_tools::ConflictPolicy>,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<u64, UiCommandError> {
    let sid = resolve_command_session_id(&window, session_id)
        .map_err(UiCommandError::from_validation_error)?;
    let allow_ft = session_file_transfer_allowed(&state, sid);
    let tools = session_tools(&state, sid)
        .map_err(|e| UiCommandError::from_file_tool_error_with_policy(e, allow_ft))?;
    let policy = conflict_policy.unwrap_or_default();
    tauri::async_runtime::spawn_blocking(move || {
        tools.file_upload_with_policy(&local_path, &remote_dir, policy)
    })
    .await
    .map_err(|e| {
        UiCommandError::from_file_tool_error_with_policy(
            format!("发起文件上传任务异常：{e}"),
            allow_ft,
        )
    })?
    .map_err(|e| {
        let cur_allow_ft = session_file_transfer_allowed(&state, sid);
        UiCommandError::from_file_tool_error_with_policy(e, cur_allow_ft)
    })
}

/// IPC 命令：从远端下载文件至本地目录，返回传输任务 ID（H12：不阻塞 UI IPC 线程与 60fps 视频线程）。
#[tauri::command]
pub async fn file_download(
    remote_path: String,
    local_dir: String,
    session_id: Option<u64>,
    conflict_policy: Option<rc_tools::ConflictPolicy>,
    app: AppHandle,
    window: WebviewWindow,
) -> Result<u64, UiCommandError> {
    let sid = resolve_command_session_id(&window, session_id)
        .map_err(UiCommandError::from_validation_error)?;
    let (allow_ft, tools) = {
        let state = app.state::<AppState>();
        let allow_ft = session_file_transfer_allowed(&state, sid);
        let tools = session_tools(&state, sid)
            .map_err(|e| UiCommandError::from_file_tool_error_with_policy(e, allow_ft))?;
        (allow_ft, tools)
    };
    let policy = conflict_policy.unwrap_or_default();
    let app_bg = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let fallback_dir = if local_dir.trim().is_empty() {
            let state = app_bg.state::<AppState>();
            let prefs = sync_prefs_from_disk_if_proxy(&state);
            Some((
                prefs.resolved_file_transfer_dir(),
                prefs.is_default_file_transfer_dir(),
            ))
        } else {
            None
        };
        let effective_dir = match fallback_dir {
            Some((dir, is_default)) => {
                if is_macos_package_bundle(&dir) {
                    return Err(format!(
                        "不能使用应用程序包或系统软件包作为存储路径：{}",
                        dir.display()
                    ));
                }
                if !dir.exists() {
                    if is_default {
                        std::fs::create_dir_all(&dir).map_err(|e| {
                            format!("无法创建默认存储目录：{}（{e}）", dir.display())
                        })?;
                    } else {
                        return Err("存储目录不存在或尚未挂载，请重新选择路径".to_string());
                    }
                }
                let canonical = std::fs::canonicalize(&dir)
                    .map_err(|e| format!("无法访问传输文件存储目录：{}（{e}）", dir.display()))?;
                if is_macos_package_bundle(&canonical) {
                    return Err(format!(
                        "不能使用应用程序包或系统软件包作为存储路径：{}",
                        canonical.display()
                    ));
                }
                if !canonical.is_dir() {
                    return Err(format!(
                        "文件传输存储路径不是有效文件夹：{}",
                        canonical.display()
                    ));
                }
                canonical.to_string_lossy().into_owned()
            }
            None => local_dir,
        };
        tools.file_download_with_policy(&remote_path, &effective_dir, policy)
    })
    .await
    .map_err(|e| {
        UiCommandError::from_file_tool_error_with_policy(
            format!("发起文件下载任务异常：{e}"),
            allow_ft,
        )
    })?
    .map_err(|e| {
        let state = app.state::<AppState>();
        let cur_allow_ft = session_file_transfer_allowed(&state, sid);
        UiCommandError::from_file_tool_error_with_policy(e, cur_allow_ft)
    })
}

/// IPC 命令：取消进行中的文件传输任务（H12）。
#[tauri::command]
pub async fn file_cancel(
    id: u64,
    session_id: Option<u64>,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let sid = resolve_command_session_id(&window, session_id)?;
    let tools = session_tools(&state, sid)?;
    tauri::async_runtime::spawn_blocking(move || tools.file_cancel(id))
        .await
        .map_err(|e| format!("取消文件传输任务异常：{e}"))?
}

/// IPC 命令：获取指定 `sid` 会话的文件传输队列快照（无活动会话时返回空表；读取轻量缓存副本，永不阻塞）。
#[tauri::command]
pub fn file_list_transfers(
    session_id: Option<u64>,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Vec<TransferItem> {
    let Ok(sid) = resolve_command_session_id(&window, session_id) else {
        return Vec::new();
    };
    match session_tools(&state, sid) {
        Ok(tools) => tools.file_list_transfers(),
        Err(_) => Vec::new(),
    }
}

/// IPC 命令：清除已终态的文件传输任务记录（H12）。
#[tauri::command]
pub async fn file_clear_finished(
    session_id: Option<u64>,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let sid = resolve_command_session_id(&window, session_id)?;
    let tools = session_tools(&state, sid)?;
    tauri::async_runtime::spawn_blocking(move || tools.file_clear_finished())
        .await
        .map_err(|e| format!("清理已完成传输记录任务异常：{e}"))?
}

/// IPC 命令：移除单条文件传输任务记录（H12）。
#[tauri::command]
pub async fn file_remove_transfer(
    id: u64,
    session_id: Option<u64>,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let sid = resolve_command_session_id(&window, session_id)?;
    let tools = session_tools(&state, sid)?;
    tauri::async_runtime::spawn_blocking(move || tools.file_remove_transfer(id))
        .await
        .map_err(|e| format!("移除传输记录任务异常：{e}"))?
}
