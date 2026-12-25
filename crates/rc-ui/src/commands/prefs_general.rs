//! 常规偏好设置与文件传输默认存储目录选择/打开 IPC 命令。

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::Duration;

use rc_ui::app_prefs::{self, AppPrefs};
use tauri::{AppHandle, Manager, State};

use crate::state::AppState;

use super::host::sync_prefs_from_disk_if_proxy;
use super::server_prefs::apply_wol_state_to_signal;
use super::service_lifecycle::notify_background_services_reload;

/// 常规窗口行为、文件存储路径、开机自启、防休眠与远程开机偏好快照（IPC `camelCase`）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GeneralPrefsSnapshot {
    /// 关闭主窗口时是否隐藏到顶部菜单栏而非退出程序。
    pub close_to_tray: bool,
    /// 当前生效的 W2 文件传输存储目录路径。
    pub file_transfer_dir: String,
    /// 当前文件传输存储路径是否为平台默认目录。
    pub file_transfer_dir_is_default: bool,
    /// 是否允许通过 Wake-on-LAN 远程开机启动本机。
    pub allow_wol: bool,
    /// 是否允许本机作为被控设备接受同账号远程重启 / 关机指令。
    pub allow_remote_power: bool,
    /// 本机处于活跃未锁屏桌面时，收到远程重启 / 关机指令前是否弹出本地倒计时确认窗口。
    pub confirm_remote_power_when_active: bool,
    /// 本机系统级后台服务是否已就绪以执行远程重启 / 关机指令。
    pub power_service_ready: bool,
    /// 是否在用户登录桌面时自动启动 GUI 客户端。
    pub autostart: bool,
    /// 防系统休眠策略（`"never"` | `"10m"` | `"30m"` | `"1h"`）。
    pub keep_awake_mode: String,
    /// 是否开启 1 秒帧级对账与网络调试日志输出。
    pub debug_log_enabled: bool,
    /// 当前生效的调试日志目录路径。
    pub debug_log_dir: String,
}

/// 常规偏好增量更新补丁（IPC `camelCase`）。
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct GeneralPrefsPatch {
    /// 关闭主窗口时是否隐藏到顶部菜单栏。
    pub close_to_tray: Option<bool>,
    /// W2 文件传输存储目录（`Some("")` 表示恢复默认目录）。
    pub file_transfer_dir: Option<String>,
    /// 是否允许通过 Wake-on-LAN 远程开机启动本机。
    pub allow_wol: Option<bool>,
    /// 是否允许本机作为被控设备接受同账号远程重启 / 关机指令。
    pub allow_remote_power: Option<bool>,
    /// 本机活跃桌面收到远程重启 / 关机前是否弹出倒计时确认窗口。
    pub confirm_remote_power_when_active: Option<bool>,
    /// 是否在用户登录桌面时自动启动 GUI 客户端。
    pub autostart: Option<bool>,
    /// 防系统休眠策略（`"never"` | `"10m"` | `"30m"` | `"1h"`）。
    pub keep_awake_mode: Option<String>,
    /// 是否开启 1 秒帧级对账与网络调试日志输出。
    pub debug_log_enabled: Option<bool>,
}

pub(super) fn general_prefs_snapshot_from_prefs(prefs: &AppPrefs) -> GeneralPrefsSnapshot {
    GeneralPrefsSnapshot {
        close_to_tray: prefs.close_to_tray,
        file_transfer_dir: prefs
            .resolved_file_transfer_dir()
            .to_string_lossy()
            .into_owned(),
        file_transfer_dir_is_default: prefs.is_default_file_transfer_dir(),
        allow_wol: prefs.allow_wol,
        allow_remote_power: prefs.allow_remote_power,
        confirm_remote_power_when_active: prefs.confirm_remote_power_when_active,
        power_service_ready: matches!(
            rc_ui::platform::power_action_capability(),
            rc_ui::platform::PowerActionCapability::Supported
        ),
        autostart: prefs.autostart,
        keep_awake_mode: prefs.keep_awake_mode.clone(),
        debug_log_enabled: prefs.debug_log_enabled,
        debug_log_dir: rc_ui::debug_log::debug_log_dir()
            .to_string_lossy()
            .into_owned(),
    }
}

/// macOS 软件包/应用包扩展名黑名单：禁止作为传输文件存储路径或被 `/usr/bin/open` 意外执行。
const MACOS_PACKAGE_BUNDLE_EXTS: &[&str] = &[
    "app",
    "bundle",
    "pkg",
    "mpkg",
    "scptd",
    "workflow",
    "action",
    "prefpane",
    "saver",
    "framework",
    "plugin",
    "appex",
    "xpc",
    "kext",
];

/// 判断给定路径是否具有 macOS 应用程序包或系统软件包扩展名（大小写不敏感）。
pub(super) fn is_macos_package_bundle(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            MACOS_PACKAGE_BUNDLE_EXTS
                .iter()
                .any(|blocked| ext.eq_ignore_ascii_case(blocked))
        })
}

/// 校验文件传输存储目录存在、为普通目录（非 macOS 软件包/符号链接指向包）且具备实际写入权限
/// （不覆盖既有文件，自动清理探针文件）。
pub(super) fn validate_transfer_dir_writable(
    dir: &Path,
    create_if_missing: bool,
) -> Result<(), String> {
    if is_macos_package_bundle(dir) {
        return Err(format!(
            "不能选择应用程序包或系统软件包作为存储路径：{}",
            dir.display()
        ));
    }
    if !dir.exists() {
        if create_if_missing {
            std::fs::create_dir_all(dir)
                .map_err(|e| format!("无法创建默认存储目录：{}（{e}）", dir.display()))?;
        } else {
            return Err(format!("所选目录不存在：{}", dir.display()));
        }
    }
    let canonical = std::fs::canonicalize(dir)
        .map_err(|e| format!("无法访问所选目录：{}（{e}）", dir.display()))?;
    if is_macos_package_bundle(&canonical) {
        return Err(format!(
            "不能选择应用程序包或系统软件包作为存储路径：{}",
            canonical.display()
        ));
    }
    let meta = std::fs::metadata(&canonical)
        .map_err(|e| format!("无法访问所选目录：{}（{e}）", canonical.display()))?;
    if !meta.is_dir() {
        return Err(format!("所选路径不是有效文件夹：{}", canonical.display()));
    }

    static PROBE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let probe_path = canonical.join(format!(
        ".rc-write-probe-{}-{nanos}-{seq}",
        std::process::id()
    ));
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe_path)
    {
        Ok(file) => {
            drop(file);
            let _ = std::fs::remove_file(&probe_path);
            Ok(())
        }
        Err(e) => Err(format!(
            "所选文件夹不可写，请检查目录权限：{}（{e}）",
            canonical.display()
        )),
    }
}

/// 判断 `/usr/bin/osascript` 的失败输出是否属于用户主动取消对话框。
#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
pub(super) fn is_osascript_user_canceled(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    stderr.contains("(-128)") || lower.contains("user canceled") || lower.contains("user cancelled")
}

/// 规范化文件夹选择器返回的 POSIX 路径（去除首尾换行及除根 `/` 外的多余末尾斜杠）。
#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
pub(super) fn normalize_picked_dir_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim_end_matches(&['\r', '\n'][..]).trim();
    if trimmed.is_empty() {
        return None;
    }
    let stripped = trimmed.trim_end_matches('/');
    if stripped.is_empty() {
        Some("/".to_string())
    } else {
        Some(stripped.to_string())
    }
}

pub(super) fn save_general_prefs_to_path(
    state: &AppState,
    patch: GeneralPrefsPatch,
    prefs_path: &Path,
) -> Result<GeneralPrefsSnapshot, String> {
    let _io = state
        .prefs_io_lock
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _file_lock =
        rc_ui::file_lock::acquire_file_lock_or_err(prefs_path, Duration::from_secs(3))?;
    let mut next = if state.is_service_proxy() && prefs_path.exists() {
        app_prefs::load_from_path(prefs_path)
    } else {
        state
            .prefs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    };

    if let Some(close_to_tray) = patch.close_to_tray {
        next.close_to_tray = close_to_tray;
    }
    if let Some(allow_wol) = patch.allow_wol {
        next.allow_wol = allow_wol;
    }
    if let Some(allow_remote_power) = patch.allow_remote_power {
        next.allow_remote_power = allow_remote_power;
    }
    if let Some(confirm) = patch.confirm_remote_power_when_active {
        next.confirm_remote_power_when_active = confirm;
    }
    if let Some(autostart) = patch.autostart {
        next.autostart = autostart;
    }
    if let Some(ref mode) = patch.keep_awake_mode {
        next.apply_keep_awake_mode(mode)?;
    }
    if let Some(debug_log_enabled) = patch.debug_log_enabled {
        next.debug_log_enabled = debug_log_enabled;
    }

    let mut updated_transfer_dir: Option<PathBuf> = None;
    if let Some(raw_dir) = patch.file_transfer_dir {
        let resolved = next.apply_file_transfer_dir(Some(raw_dir))?;
        let is_default = next.is_default_file_transfer_dir();
        validate_transfer_dir_writable(&resolved, is_default)?;
        updated_transfer_dir = Some(resolved);
    }

    app_prefs::save_to_path(prefs_path, &next)?;
    *state.prefs.lock().unwrap_or_else(|e| e.into_inner()) = next.clone();
    if let Some(debug_log_enabled) = patch.debug_log_enabled {
        rc_ui::debug_log::set_debug_log_enabled(debug_log_enabled);
    }

    if let Some(resolved) = updated_transfer_dir {
        let host = state.host.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(handle) = host.handle.as_ref() {
            handle.set_file_transfer_dir(Some(resolved));
        }
    }

    if let Some(allow_wol) = patch.allow_wol {
        if !state.is_service_proxy() {
            let client = {
                let rt = state.server.lock().unwrap_or_else(|e| e.into_inner());
                rt.signal_client.as_ref().cloned()
            };
            if let Some(sig) = client {
                let local_mac = if allow_wol {
                    rc_ui::platform::primary_mac_address()
                } else {
                    None
                };
                apply_wol_state_to_signal(&sig, allow_wol, local_mac);
            }
        }
    }

    if patch.allow_remote_power.is_some() && !state.is_service_proxy() {
        let client = {
            let rt = state.server.lock().unwrap_or_else(|e| e.into_inner());
            rt.signal_client.as_ref().cloned()
        };
        if let Some(sig) = client {
            let capable =
                crate::main_app::power_standalone::compute_standalone_power_capable(state);
            let _ = sig.set_power_control_capable(capable);
        }
    }

    Ok(general_prefs_snapshot_from_prefs(&next))
}

/// IPC 命令：读取常规偏好（关闭窗口行为、文件传输存储路径等；在阻塞线程池执行代理同步读盘）。
#[tauri::command]
pub async fn get_general_prefs(app: AppHandle) -> Result<GeneralPrefsSnapshot, String> {
    let app_bg = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app_bg.state::<AppState>();
        let prefs = sync_prefs_from_disk_if_proxy(&state);
        general_prefs_snapshot_from_prefs(&prefs)
    })
    .await
    .map_err(|e| format!("读取常规偏好任务异常：{e}"))
}

/// IPC 命令：保存常规偏好至 `prefs.json` 并应用系统侧副作用（开机自启 / 防休眠；在阻塞线程池串行执行）。
#[tauri::command]
pub async fn save_general_prefs(
    patch: GeneralPrefsPatch,
    app: AppHandle,
) -> Result<GeneralPrefsSnapshot, String> {
    app.state::<AppState>().require_unlocked()?;
    let app_bg = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app_bg.state::<AppState>();
        let _apply_guard = state
            .general_prefs_apply_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let prefs_path = app_prefs::default_prefs_path();
        let prev = sync_prefs_from_disk_if_proxy(&state);
        let autostart_patch = patch.autostart;
        let awake_patch = patch.keep_awake_mode.clone();

        let snap = save_general_prefs_to_path(&state, patch, &prefs_path)?;

        if let Some(enabled) = autostart_patch {
            if let Err(err) = rc_ui::power::apply_autostart(enabled) {
                let _ = save_general_prefs_to_path(
                    &state,
                    GeneralPrefsPatch {
                        autostart: Some(prev.autostart),
                        ..Default::default()
                    },
                    &prefs_path,
                );
                return Err(err);
            }
        }

        if let Some(ref mode) = awake_patch {
            if !state.is_service_proxy() {
                if let Err(err) = state.keep_awake.apply_mode(mode) {
                    let _ = save_general_prefs_to_path(
                        &state,
                        GeneralPrefsPatch {
                            keep_awake_mode: Some(prev.keep_awake_mode),
                            ..Default::default()
                        },
                        &prefs_path,
                    );
                    return Err(err);
                }
            }
        }

        drop(_apply_guard);
        notify_background_services_reload(&state, false);
        Ok(snap)
    })
    .await
    .map_err(|e| format!("保存常规偏好任务异常：{e}"))?
}

fn pick_transfer_storage_dir_blocking(current_dir: &Path) -> Result<Option<String>, String> {
    #[cfg(target_os = "macos")]
    {
        let script = r#"on run argv
set defaultLoc to missing value
if (count of argv) >= 1 then
    try
        set defaultLoc to (POSIX file (item 1 of argv)) as alias
    on error
        set defaultLoc to missing value
    end try
end if
if defaultLoc is not missing value then
    set chosenFolder to choose folder with prompt "选择传输文件存储路径" default location defaultLoc
else
    set chosenFolder to choose folder with prompt "选择传输文件存储路径"
end if
return POSIX path of chosenFolder
end run"#;
        let mut cmd = std::process::Command::new("/usr/bin/osascript");
        cmd.arg("-e").arg(script);
        if current_dir.is_dir() {
            cmd.arg("--").arg(current_dir);
        }
        let output = cmd
            .output()
            .map_err(|e| format!("启动系统文件夹选择器失败：{e}"))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            if is_osascript_user_canceled(&stderr) {
                return Ok(None);
            }
            let msg = stderr.trim();
            return Err(if msg.is_empty() {
                "打开系统文件夹选择器失败".to_string()
            } else {
                format!("打开系统文件夹选择器失败：{msg}")
            });
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        Ok(normalize_picked_dir_path(&stdout))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = current_dir;
        Err("当前平台暂不支持原生文件夹选择器".to_string())
    }
}

/// IPC 命令：弹出系统原生文件夹选择框选择 W2 传输文件存储路径；取消时返回 `Ok(None)`。
#[tauri::command]
pub async fn pick_transfer_storage_dir(app: AppHandle) -> Result<Option<String>, String> {
    app.state::<AppState>().require_unlocked()?;
    let app_bg = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app_bg.state::<AppState>();
        let current_dir = sync_prefs_from_disk_if_proxy(&state).resolved_file_transfer_dir();
        pick_transfer_storage_dir_blocking(&current_dir)
    })
    .await
    .map_err(|e| format!("打开文件夹选择器任务异常：{e}"))?
}

pub(super) fn open_transfer_storage_dir_blocking(
    dir: &Path,
    is_default: bool,
) -> Result<(), String> {
    if is_macos_package_bundle(dir) {
        return Err(format!(
            "不能打开应用程序包或系统软件包路径：{}",
            dir.display()
        ));
    }
    if !dir.exists() {
        if is_default {
            std::fs::create_dir_all(dir)
                .map_err(|e| format!("无法创建默认存储目录：{}（{e}）", dir.display()))?;
        } else {
            return Err("存储目录不存在或尚未挂载，请重新选择路径".to_string());
        }
    }
    let canonical = std::fs::canonicalize(dir)
        .map_err(|e| format!("无法访问存储目录：{}（{e}）", dir.display()))?;
    if is_macos_package_bundle(&canonical) {
        return Err(format!(
            "不能打开应用程序包或系统软件包路径：{}",
            canonical.display()
        ));
    }
    if !canonical.is_dir() {
        return Err(format!("存储路径不是有效文件夹：{}", canonical.display()));
    }
    #[cfg(target_os = "macos")]
    {
        let status = std::process::Command::new("/usr/bin/open")
            .args(["-a", "Finder", "--"])
            .arg(&canonical)
            .status()
            .map_err(|e| format!("在访达中打开文件夹失败：{e}"))?;
        if !status.success() {
            return Err(format!(
                "在访达中打开文件夹失败（退出码 {:?}）",
                status.code()
            ));
        }
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = canonical;
        Err("当前平台暂不支持打开系统文件夹".to_string())
    }
}

/// IPC 命令：在访达中打开当前生效的 W2 传输文件存储目录（默认目录不存在时自动创建，自定义目录缺失时返回可读错误）。
#[tauri::command]
pub async fn open_transfer_storage_dir(app: AppHandle) -> Result<(), String> {
    app.state::<AppState>().require_unlocked()?;
    let app_bg = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app_bg.state::<AppState>();
        let prefs = sync_prefs_from_disk_if_proxy(&state);
        let dir = prefs.resolved_file_transfer_dir();
        let is_default = prefs.is_default_file_transfer_dir();
        open_transfer_storage_dir_blocking(&dir, is_default)
    })
    .await
    .map_err(|e| format!("打开存储目录任务异常：{e}"))?
}

/// IPC 命令：在访达中打开调试日志目录（不存在时自动创建）。
#[tauri::command]
pub async fn open_debug_log_dir(state: State<'_, AppState>) -> Result<(), String> {
    state.require_unlocked()?;
    let dir = rc_ui::debug_log::debug_log_dir();
    tauri::async_runtime::spawn_blocking(move || open_transfer_storage_dir_blocking(&dir, true))
        .await
        .map_err(|e| format!("打开日志目录任务异常：{e}"))?
}
