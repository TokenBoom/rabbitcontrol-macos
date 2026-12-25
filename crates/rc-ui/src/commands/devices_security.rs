//! 我的设备管理、安全偏好、设备证书续签与客户端锁屏 IPC 命令。

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::time::Duration;

use rc_ui::app_prefs::{self, AppPrefs, SecurityPrefsPatch};
use rc_ui::auth_client::MyDeviceInfo;
use rc_ui::host_bridge::{self, HostUpdate};
use rc_ui::permissions::{self};
use rc_ui::server_config::{self};
use rc_ui::service_ipc::{ActiveControllerEntry, ServiceRequest, ServiceResponse};
use std::path::Path;
use tauri::{AppHandle, Emitter, Manager, State};

use crate::state::{AppGateState, AppState, GateCertStatus};
use crate::window;

use super::auth::{bind_device_and_ensure_cert, with_valid_token_in_app};
use super::host::{
    start_host_service_with_policy, sync_prefs_from_disk_if_proxy, sync_standalone_status_bar,
};
use super::service_lifecycle::{call_agent_ipc, notify_background_services_reload};
use super::session::disconnect_all_sessions;
use super::session_controls::stop_shortcut_tap_runtime;
use super::session_routing::{
    local_device_id_snapshot, normalize_device_id_for_match, refresh_host_security_runtime,
    sync_assist_state_to_server,
};

/// 「我的设备」列表条目（面向前端的 `camelCase` DTO）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MyDeviceEntry {
    /// 9 位纯数字设备码。
    pub device_id: String,
    /// 格式化设备码（如 `"604 928 235"`）。
    pub formatted_id: String,
    /// 主机名。
    pub hostname: String,
    /// 操作系统标识（`"macos"` / `"windows"` / `"linux"`）。
    pub os: String,
    /// 客户端上报的语义版本号（旧版本客户端为空串）。
    pub app_version: String,
    /// 客户端上报的 CPU 架构（如 `"arm64"` / `"x86_64"`，旧版本客户端为空串）。
    pub arch: String,
    /// CPU 型号（旧版本或未上报时为空串）。
    pub cpu_model: String,
    /// 主网卡 MAC 地址（旧版本或未上报时为空串）。
    pub mac_address: String,
    /// 物理内存总容量（MB，未上报时为 `0`）。
    pub total_memory_mb: u64,
    /// 操作系统版本描述（未上报时为空串）。
    pub os_version: String,
    /// 显卡型号（未上报时为空串）。
    pub gpu_model: String,
    /// 用户自定义设备备注。
    pub alias: String,
    /// 展示名称（优先 `alias`，其次 `hostname`，兜底 `formatted_id`）。
    pub display_name: String,
    /// 是否允许他人远程协助。
    pub allow_remote_assist: bool,
    /// 是否允许被远程控制（含同账号本人自控）。
    pub allow_remote_control: bool,
    /// 是否已被禁用。
    pub disabled: bool,
    /// 是否在线。
    pub online: bool,
    /// 是否正处于会话中。
    pub in_session: bool,
    /// 当前正在控制该设备的活跃控制端会话列表。
    pub active_controllers: Vec<ActiveControllerEntry>,
    /// 是否当前本机。
    pub is_local: bool,
    /// 是否具备 Wake-on-LAN 远程开机能力（目标已开启且已上报合法单播 MAC）。
    pub wol_capable: bool,
    /// 服务端或本地回退判定的远程开机可达性（`Some(true)` 可达、`Some(false)` 不可达、`None` 未知）。
    pub wol_reachable: Option<bool>,
    /// 远程开机可达性原因码（如 `"self_lan"` / `"lan_peer"` / `"server"` / `"no_relay_peer"` / `"wol_disabled"` / `"device_disabled"`）。
    pub wol_reachability_reason: String,
    /// 目标在线设备当前是否支持并允许远程重启 / 关机。
    pub power_control_capable: bool,
    /// 目标设备最近上报的脱敏私有局域网 IPv4 列表。
    pub last_lan_addrs: Vec<String>,
    /// 绑定时间（RFC3339）。
    pub bound_at: Option<String>,
    /// 最近活跃时间（RFC3339）。
    pub last_seen_at: Option<String>,
}

/// 安全设置偏好快照（面向「设置 → 安全」与 S3 控制中心）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SecurityPrefsSnapshot {
    /// 默认开启端到端加密连接 (mTLS)。
    pub default_encrypt_connection: bool,
    /// 是否开启允许他人远程协助。
    pub allow_remote_assist: bool,
    /// 他人远程协助本机时是否允许文件互传（默认 `true`；同账号本人自控始终豁免）。
    pub allow_assist_file_transfer: bool,
    /// 是否显示局域网设备（默认关闭）。
    pub show_lan_devices: bool,
    /// 本机设备证书状态。
    pub cert_status: GateCertStatus,
}

/// 桌面端安全设置偏好补丁（包含核心 `SecurityPrefsPatch` 与 Issue #6 文件互传门控）。
#[derive(Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct UiSecurityPrefsPatch {
    /// 可选「允许其他设备远程协助本机」开关。
    pub allow_remote_assist: Option<bool>,
    /// 可选「被远程协助时允许文件互传」开关。
    pub allow_assist_file_transfer: Option<bool>,
    /// 可选「默认开启加密连接（mTLS）」开关。
    pub default_encrypt_connection: Option<bool>,
    /// 可选「显示局域网设备」开关。
    pub show_lan_devices: Option<bool>,
    /// 可选自定义访问验证码。
    pub custom_host_password: Option<String>,
    /// 为 `Some(true)` 时清除自定义密码并切回临时验证码模式。
    pub clear_custom_host_password: Option<bool>,
}

impl std::fmt::Debug for UiSecurityPrefsPatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UiSecurityPrefsPatch")
            .field("allow_remote_assist", &self.allow_remote_assist)
            .field(
                "allow_assist_file_transfer",
                &self.allow_assist_file_transfer,
            )
            .field(
                "default_encrypt_connection",
                &self.default_encrypt_connection,
            )
            .field("show_lan_devices", &self.show_lan_devices)
            .field(
                "custom_host_password",
                &self.custom_host_password.as_deref().map(|_| "[REDACTED]"),
            )
            .field(
                "clear_custom_host_password",
                &self.clear_custom_host_password,
            )
            .finish()
    }
}

impl From<SecurityPrefsPatch> for UiSecurityPrefsPatch {
    fn from(p: SecurityPrefsPatch) -> Self {
        Self {
            allow_remote_assist: p.allow_remote_assist,
            allow_assist_file_transfer: None,
            default_encrypt_connection: p.default_encrypt_connection,
            show_lan_devices: p.show_lan_devices,
            custom_host_password: p.custom_host_password,
            clear_custom_host_password: p.clear_custom_host_password,
        }
    }
}

impl UiSecurityPrefsPatch {
    pub(super) fn apply_to(self, prefs: &mut AppPrefs) -> Result<(), String> {
        let allow_ft = self.allow_assist_file_transfer;
        let validated_custom_pw = if self.clear_custom_host_password == Some(true) {
            self.custom_host_password
        } else {
            match self.custom_host_password {
                None => None,
                Some(pw) if pw.is_empty() => Some(String::new()),
                Some(pw) => Some(
                    rc_ui::host_password::validate_custom_host_password(Some(pw))?
                        .unwrap_or_default(),
                ),
            }
        };
        prefs.apply_security_patch(SecurityPrefsPatch {
            allow_remote_assist: self.allow_remote_assist,
            default_encrypt_connection: self.default_encrypt_connection,
            show_lan_devices: self.show_lan_devices,
            custom_host_password: validated_custom_pw,
            clear_custom_host_password: self.clear_custom_host_password,
        })?;
        if let Some(v) = allow_ft {
            prefs.allow_assist_file_transfer = v;
        }
        Ok(())
    }
}

#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn map_my_device_entry(
    info: MyDeviceInfo,
    local_device_id: Option<&str>,
) -> MyDeviceEntry {
    let wol_capable = info.wol_capable;
    map_my_device_entry_with_wol(info, local_device_id, wol_capable)
}

/// 解析设备最终的 `wolCapable` 状态：
/// 1. 优先采用信令连接实时缓存的 `device_wol_capable_snapshot`（最新变更）；
/// 2. 未命中信令缓存时回退至 REST `/api/v1/me/devices` 返回的 `info.wol_capable`（确保已离线设备首次启动即可展示远程开机）；
/// 3. 本机设备无信令缓存时额外兼容本机实时 `local_wol_fallback`。
pub(super) fn resolve_device_wol_capable(
    info: &MyDeviceInfo,
    is_local: bool,
    wol_map: &HashMap<String, bool>,
    local_wol_fallback: bool,
) -> bool {
    let norm_id = normalize_device_id_for_match(&info.device_id);
    wol_map.get(&norm_id).copied().unwrap_or(if is_local {
        info.wol_capable || local_wol_fallback
    } else {
        info.wol_capable
    })
}

fn map_my_device_entry_with_wol(
    info: MyDeviceInfo,
    local_device_id: Option<&str>,
    wol_capable: bool,
) -> MyDeviceEntry {
    let norm_id = normalize_device_id_for_match(&info.device_id);
    let is_local = local_device_id.is_some_and(|local| {
        !norm_id.is_empty() && normalize_device_id_for_match(local) == norm_id
    });
    let local_hw = is_local.then(rc_client_core::platform::device_hardware_info);
    map_my_device_entry_with_hw(info, local_device_id, wol_capable, local_hw.as_ref())
}

fn is_placeholder_mac(mac: &str) -> bool {
    let trimmed = mac.trim();
    let sep = if trimmed.contains(':') {
        ':'
    } else if trimmed.contains('-') {
        '-'
    } else {
        return false;
    };
    let mut parts = trimmed.split(sep);
    let mut bytes = [0u8; 6];
    for slot in &mut bytes {
        let Some(part) = parts.next() else {
            return false;
        };
        if part.len() != 2 || !part.bytes().all(|b| b.is_ascii_hexdigit()) {
            return false;
        }
        let Ok(val) = u8::from_str_radix(part, 16) else {
            return false;
        };
        *slot = val;
    }
    parts.next().is_none() && bytes == [0x02, 0x00, 0x00, 0x00, 0x00, 0x00]
}

fn sanitize_mac_text(raw: String) -> String {
    if is_placeholder_mac(&raw) {
        String::new()
    } else {
        raw
    }
}

fn pick_hw_text(primary: String, is_local: bool, fallback: Option<&str>) -> String {
    if !primary.trim().is_empty() {
        return primary.trim().to_string();
    }
    if is_local {
        if let Some(fb) = fallback {
            let trimmed = fb.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    String::new()
}

pub(super) fn map_my_device_entry_with_hw(
    info: MyDeviceInfo,
    local_device_id: Option<&str>,
    wol_capable: bool,
    local_hw_fallback: Option<&rc_client_core::platform::DeviceHardwareInfo>,
) -> MyDeviceEntry {
    let formatted_id = if info.formatted_id.trim().is_empty() {
        server_config::format_device_id(&info.device_id)
    } else {
        info.formatted_id.clone()
    };
    let alias_trimmed = info.alias.trim();
    let host_trimmed = info.hostname.trim();
    let display_name = if !alias_trimmed.is_empty() {
        alias_trimmed.to_string()
    } else if !host_trimmed.is_empty() {
        host_trimmed.to_string()
    } else {
        formatted_id.clone()
    };
    let norm_id = normalize_device_id_for_match(&info.device_id);
    let is_local = local_device_id.is_some_and(|local| {
        !norm_id.is_empty() && normalize_device_id_for_match(local) == norm_id
    });
    let cpu_model = pick_hw_text(
        info.cpu_model,
        is_local,
        local_hw_fallback.map(|hw| hw.cpu_model.as_str()),
    );
    let mac_address = pick_hw_text(
        sanitize_mac_text(info.mac_address),
        is_local,
        local_hw_fallback
            .map(|hw| hw.mac_address.as_str())
            .filter(|m| !is_placeholder_mac(m)),
    );
    let total_memory_mb = if info.total_memory_mb > 0 {
        info.total_memory_mb
    } else if is_local {
        local_hw_fallback.map_or(0, |hw| hw.total_memory_mb)
    } else {
        0
    };
    let os_version = pick_hw_text(
        info.os_version,
        is_local,
        local_hw_fallback.map(|hw| hw.os_version.as_str()),
    );
    let gpu_model = pick_hw_text(
        info.gpu_model,
        is_local,
        local_hw_fallback.map(|hw| hw.gpu_model.as_str()),
    );
    let active_controllers = if info.online {
        info.active_controllers
            .into_iter()
            .map(ActiveControllerEntry::from)
            .collect()
    } else {
        Vec::new()
    };
    MyDeviceEntry {
        device_id: info.device_id,
        formatted_id,
        hostname: info.hostname,
        os: info.os,
        app_version: info.app_version,
        arch: info.arch,
        cpu_model,
        mac_address,
        total_memory_mb,
        os_version,
        gpu_model,
        alias: info.alias,
        display_name,
        allow_remote_assist: info.allow_remote_assist,
        allow_remote_control: info.allow_remote_control,
        disabled: info.disabled,
        online: info.online,
        in_session: info.in_session,
        active_controllers,
        is_local,
        wol_capable,
        wol_reachable: info.wol_reachable,
        wol_reachability_reason: info.wol_reachability_reason,
        power_control_capable: info.online && info.power_control_capable,
        last_lan_addrs: info.last_lan_addrs,
        bound_at: info.bound_at,
        last_seen_at: info.last_seen_at,
    }
}

fn query_wol_capable_snapshot(state: &AppState) -> HashMap<String, bool> {
    if state.is_service_proxy() {
        match call_agent_ipc(
            ServiceRequest::GetWolCapableSnapshot,
            Duration::from_millis(400),
        ) {
            Ok(ServiceResponse::WolCapableSnapshot { devices }) => devices,
            _ => HashMap::new(),
        }
    } else {
        let client = {
            let rt = state.server.lock().unwrap_or_else(|e| e.into_inner());
            rt.signal_client.as_ref().cloned()
        };
        client
            .map(|c| c.device_wol_capable_snapshot())
            .unwrap_or_default()
    }
}

fn query_power_capable_snapshot(state: &AppState) -> HashMap<String, bool> {
    if state.is_service_proxy() {
        match call_agent_ipc(
            ServiceRequest::GetPowerCapableSnapshot,
            Duration::from_millis(400),
        ) {
            Ok(ServiceResponse::PowerCapableSnapshot { devices }) => devices,
            _ => HashMap::new(),
        }
    } else {
        let client = {
            let rt = state.server.lock().unwrap_or_else(|e| e.into_inner());
            rt.signal_client.as_ref().cloned()
        };
        client
            .map(|c| c.device_power_capable_snapshot())
            .unwrap_or_default()
    }
}

/// 合并服务端与本地兜底的 WoL 可达性判定：绝不覆盖服务端权威下发的 `Some(false)`，
/// 仅在旧服务端未下发 `wol_reachable`（`None`）且目标离线开启 WoL 且存在 `last_lan_addrs` 时做 `/24` 兜底提示。
pub(super) fn apply_wol_reachability_fallback(
    entry: &mut MyDeviceEntry,
    local_lan_addrs: &[String],
) {
    if entry.wol_reachable.is_some() || entry.online || !entry.wol_capable {
        return;
    }
    if !entry.last_lan_addrs.is_empty()
        && !local_lan_addrs.is_empty()
        && rc_ui::wol::is_same_lan_subnet(local_lan_addrs, &entry.last_lan_addrs)
    {
        entry.wol_reachable = Some(true);
        if entry.wol_reachability_reason.is_empty() {
            entry.wol_reachability_reason = "self_lan".to_string();
        }
    }
}

/// 对「我的设备」列表排序：在线设备置顶、离线设备沉底，
/// 同在线状态下本机置前并保留服务端返回的 `last_seen_at DESC, device_id ASC` 相对顺序。
pub(super) fn sort_my_device_entries(entries: &mut [MyDeviceEntry]) {
    entries.sort_by(|a, b| {
        b.online
            .cmp(&a.online)
            .then_with(|| b.is_local.cmp(&a.is_local))
    });
}

/// IPC 命令：列出当前账号下绑定的所有设备（`/api/v1/me/devices`）。
#[tauri::command]
pub async fn list_my_devices(app: AppHandle) -> Result<Vec<MyDeviceEntry>, String> {
    let app_for_blocking = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app_for_blocking.state::<AppState>();
        state.require_authenticated()?;
        let local_did = local_device_id_snapshot(&state);
        let list = with_valid_token_in_app(&app_for_blocking, &state, |client, token| {
            client.list_my_devices_for_device(token, local_did.as_deref())
        })?;
        let wol_map = query_wol_capable_snapshot(&state);
        let power_map = query_power_capable_snapshot(&state);
        let local_lan_addrs = host_bridge::collect_host_lan_addrs(host_bridge::DEFAULT_HOST_PORT);
        let local_wol_fallback = sync_prefs_from_disk_if_proxy(&state).allow_wol
            && rc_ui::platform::primary_mac_address().is_some();
        let mut entries: Vec<MyDeviceEntry> = list
            .into_iter()
            .map(|d| {
                let norm_id = normalize_device_id_for_match(&d.device_id);
                let is_local = local_did
                    .as_deref()
                    .is_some_and(|local| normalize_device_id_for_match(local) == norm_id);
                let wol_capable =
                    resolve_device_wol_capable(&d, is_local, &wol_map, local_wol_fallback);
                let power_override = power_map.get(&norm_id).copied();
                let mut entry = map_my_device_entry_with_wol(d, local_did.as_deref(), wol_capable);
                if let Some(cap) = power_override {
                    entry.power_control_capable = entry.online && cap;
                }
                apply_wol_reachability_fallback(&mut entry, &local_lan_addrs);
                entry
            })
            .collect();
        sort_my_device_entries(&mut entries);
        Ok(entries)
    })
    .await
    .map_err(|e| format!("拉取我的设备列表任务异常：{e}"))?
}

/// IPC 命令：修改「我的设备」中指定设备的备注名称。
#[tauri::command]
pub async fn rename_my_device(
    device_id: String,
    alias: String,
    app: AppHandle,
) -> Result<MyDeviceEntry, String> {
    let app_for_blocking = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app_for_blocking.state::<AppState>();
        state.require_unlocked()?;
        state.require_authenticated()?;
        let local_did = local_device_id_snapshot(&state);
        let updated = with_valid_token_in_app(&app_for_blocking, &state, |client, token| {
            client.rename_device(token, &device_id, &alias)
        })?;
        let wol_map = query_wol_capable_snapshot(&state);
        let power_map = query_power_capable_snapshot(&state);
        let norm_id = normalize_device_id_for_match(&updated.device_id);
        let is_local = local_did
            .as_deref()
            .is_some_and(|local| normalize_device_id_for_match(local) == norm_id);
        let local_wol_fallback = is_local
            && sync_prefs_from_disk_if_proxy(&state).allow_wol
            && rc_ui::platform::primary_mac_address().is_some();
        let wol_capable =
            resolve_device_wol_capable(&updated, is_local, &wol_map, local_wol_fallback);
        let mut entry = map_my_device_entry_with_wol(updated, local_did.as_deref(), wol_capable);
        if let Some(cap) = power_map.get(&norm_id).copied() {
            entry.power_control_capable = entry.online && cap;
        }
        let local_lan_addrs = host_bridge::collect_host_lan_addrs(host_bridge::DEFAULT_HOST_PORT);
        apply_wol_reachability_fallback(&mut entry, &local_lan_addrs);
        Ok(entry)
    })
    .await
    .map_err(|e| format!("修改设备备注任务异常：{e}"))?
}

/// IPC 命令：从「我的设备」解绑并移除指定设备。
#[tauri::command]
pub async fn remove_my_device(device_id: String, app: AppHandle) -> Result<(), String> {
    let app_for_blocking = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app_for_blocking.state::<AppState>();
        state.require_unlocked()?;
        state.require_authenticated()?;
        let norm_target = server_config::parse_device_id_input(&device_id)
            .ok_or_else(|| format!("设备码格式无效：{device_id:?}"))?;
        let local_did = local_device_id_snapshot(&state);
        with_valid_token_in_app(&app_for_blocking, &state, |client, token| {
            client.remove_device(token, &norm_target)
        })?;
        super::auto_unlock::clear_device_auto_unlock_and_keychain(&state, &norm_target);
        if local_did.as_deref() == Some(norm_target.as_str()) {
            let _ = state.auth.cert_manager().clear_device_cert();
            refresh_host_security_runtime(&state);
            notify_background_services_reload(&state, true);
            let _ = app_for_blocking.emit("gate://status", &state.gate_status_snapshot());
        }
        Ok(())
    })
    .await
    .map_err(|e| format!("移除设备任务异常：{e}"))?
}

pub(super) fn security_prefs_snapshot(state: &AppState) -> SecurityPrefsSnapshot {
    let prefs = sync_prefs_from_disk_if_proxy(state);
    SecurityPrefsSnapshot {
        default_encrypt_connection: prefs.default_encrypt_connection,
        allow_remote_assist: prefs.allow_remote_assist,
        allow_assist_file_transfer: prefs.allow_assist_file_transfer,
        show_lan_devices: prefs.show_lan_devices,
        cert_status: state.cert_status(),
    }
}

/// IPC 命令：读取安全与 mTLS 加密偏好设置（异步在工作线程执行，避免文件锁与证书解析阻塞主线程）。
#[tauri::command]
pub async fn get_security_prefs(app: AppHandle) -> Result<SecurityPrefsSnapshot, String> {
    app.state::<AppState>().require_authenticated()?;
    let app_for_blocking = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app_for_blocking.state::<AppState>();
        security_prefs_snapshot(&state)
    })
    .await
    .map_err(|e| format!("读取安全偏好任务异常：{e}"))
}

/// IPC 命令：保存安全与 mTLS 加密偏好设置，并实时同步被控端策略（始终保留同账号本人免密自控监听）。
#[tauri::command]
pub async fn save_security_prefs(
    patch: UiSecurityPrefsPatch,
    app: AppHandle,
) -> Result<SecurityPrefsSnapshot, String> {
    let state_gate = app.state::<AppState>();
    state_gate.require_unlocked()?;
    state_gate.require_authenticated()?;
    let assist_changed = patch.allow_remote_assist;
    let assist_ft_changed = patch.allow_assist_file_transfer;
    let app_for_blocking = app.clone();
    let snap = tauri::async_runtime::spawn_blocking(move || {
        let state = app_for_blocking.state::<AppState>();
        let next = {
            let prefs_path = app_prefs::default_prefs_path();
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
            patch.apply_to(&mut next)?;
            app_prefs::save_to_path(&prefs_path, &next)?;
            *state.prefs.lock().unwrap_or_else(|e| e.into_inner()) = next.clone();
            next
        };
        if state.gate_state() == AppGateState::Authenticated && !state.is_service_proxy() {
            let host_missing = state
                .host
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .handle
                .is_none();
            if host_missing {
                let perms = permissions::check_permissions();
                if permissions::ensure_host_ready(&perms).is_ok() {
                    let default_addr = host_bridge::default_host_listen_addr();
                    let _ = start_host_service_with_policy(
                        &state,
                        default_addr,
                        true,
                        next.allow_remote_assist,
                    );
                }
            } else {
                if !next.allow_remote_assist {
                    let cancelled_gen = {
                        let mut host = state.host.lock().unwrap_or_else(|e| e.into_inner());
                        host.allow_remote_assist = false;
                        let cancelled = host.pending_approval.take().map(|p| p.generation);
                        if let Some(handle) = host.handle.as_ref() {
                            if let Some(gen) = cancelled {
                                let _ = handle.respond_approval(gen, false);
                            }
                            handle.set_allow_remote_assist(false);
                        }
                        cancelled
                    };
                    if let Some(generation) = cancelled_gen {
                        let _ = app_for_blocking.emit(
                            "host://update",
                            &HostUpdate::ApprovalCancelled { generation },
                        );
                    }
                }
                refresh_host_security_runtime(&state);
            }
        }
        let snap = SecurityPrefsSnapshot {
            default_encrypt_connection: next.default_encrypt_connection,
            allow_remote_assist: next.allow_remote_assist,
            allow_assist_file_transfer: next.allow_assist_file_transfer,
            show_lan_devices: next.show_lan_devices,
            cert_status: state.cert_status(),
        };
        if let Some(allow) = assist_changed {
            sync_assist_state_to_server(&app_for_blocking, &state, allow);
        }
        if state.is_service_proxy() {
            if let Some(allow_ft) = assist_ft_changed {
                match call_agent_ipc(
                    ServiceRequest::SetAssistFileTransfer { enabled: allow_ft },
                    Duration::from_secs(2),
                ) {
                    Ok(ServiceResponse::Snapshot(_)) | Ok(ServiceResponse::Ok) => {}
                    Ok(ServiceResponse::Error { message }) => {
                        eprintln!(
                            "[rc-ui] 后台服务同步远程协助文件互传策略被拒绝: {message}"
                        );
                        return Err(format!("后台服务同步文件互传策略失败：{message}"));
                    }
                    Ok(other) => {
                        eprintln!(
                            "[rc-ui] 后台服务同步远程协助文件互传策略返回异常响应: {other:?}"
                        );
                    }
                    Err(err) => {
                        eprintln!(
                            "[rc-ui] 通知后台服务热更新文件互传策略失败（已落盘并由 ReloadPrefs 兜底）: {err}"
                        );
                    }
                }
            }
        }
        notify_background_services_reload(&state, false);
        sync_standalone_status_bar(&state);
        Ok::<_, String>(snap)
    })
    .await
    .map_err(|e| format!("保存安全偏好任务异常：{e}"))??;
    Ok(snap)
}

/// 零空窗原子续签本机 mTLS 设备证书（绝不先删旧证书；联网失败或并发登出时旧证书完整保留）。
pub(super) fn renew_device_cert_atomic(
    state: &AppState,
    server_cfg_path: &Path,
    kick_app: Option<&AppHandle>,
) -> Result<GateCertStatus, String> {
    let initial_sess = state
        .auth
        .current_session()
        .ok_or_else(|| "尚未登录，无法续签设备证书".to_string())?;
    if initial_sess.must_change_password {
        return Err("首次登录必须修改密码后才能续签设备证书".to_string());
    }

    let cached_did = {
        let rt = state.server.lock().unwrap_or_else(|e| e.into_inner());
        rt.current_status()
            .device_id
            .or_else(|| rt.config.cached_device_id.clone())
    };
    let raw_did = match cached_did {
        Some(did) if !did.trim().is_empty() => did,
        _ => bind_device_and_ensure_cert(state, server_cfg_path, kick_app)?,
    };
    let norm_did = rc_ui::server_config::parse_device_id_input(&raw_did)
        .ok_or_else(|| format!("无效设备码：{raw_did:?}"))?;

    let cert_mgr = state.auth.cert_manager();
    let csr_pem = cert_mgr.generate_csr_pem(Some(&format!("rc-device-{norm_did}")))?;
    let issued = super::auth::with_valid_token_in_mode_raw(
        &state.auth,
        state.is_service_proxy(),
        |client, token| client.issue_device_cert(token, &norm_did, &csr_pem),
    )
    .map_err(|err| super::auth::map_auth_client_err(kick_app, err))?;

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|_| "系统时间异常，无法签发设备证书".to_string())?
        .as_secs();
    if now == 0 || now == u64::MAX {
        return Err("系统时间异常，无法签发设备证书".to_string());
    }
    let expires_at_unix_sec = issued
        .expires_at_unix_sec
        .filter(|&v| v > 0 && v != u64::MAX)
        .or_else(|| {
            rc_ui::auth_client::parse_rfc3339_unix_sec(&issued.expires_at)
                .filter(|&v| v > 0 && v != u64::MAX)
        })
        .or_else(|| now.checked_add(7 * 86_400))
        .ok_or_else(|| "设备证书过期时间无效".to_string())?;
    let issued_at_unix_sec = rc_ui::auth_client::parse_rfc3339_unix_sec(&issued.issued_at)
        .filter(|&v| v > 0 && v != u64::MAX)
        .unwrap_or(now);

    // 复检并发登出或切号，防止在联网期间会话已变更后回写旧账号证书。
    let latest_sess = state
        .auth
        .current_session()
        .ok_or_else(|| "登录状态已失效，已取消写入续签证书".to_string())?;
    if latest_sess.must_change_password
        || !latest_sess
            .user_id
            .eq_ignore_ascii_case(&initial_sess.user_id)
    {
        return Err("当前登录账号已变更，已取消写入续签证书".to_string());
    }

    let meta = rc_ui::cert_manager::DeviceCertMetadata {
        serial_hex: issued.serial_hex,
        user_id: issued.user_id,
        device_id: issued.device_id,
        expires_at_unix_sec,
        fingerprint_sha256: issued.fingerprint_sha256,
        issued_at_unix_sec,
    };
    cert_mgr.save_device_cert(&issued.cert_pem, &meta)?;
    rc_ui::service_manager::permissions::tighten_dir_tree_shallow(cert_mgr.certs_dir());
    Ok(state.cert_status())
}

/// IPC 命令：手动立即续签本机 mTLS 设备证书（零空窗原子覆盖，失败保留原有效证书）。
#[tauri::command]
pub async fn renew_device_cert(app: AppHandle) -> Result<GateCertStatus, String> {
    let app_for_blocking = app.clone();
    let status = tauri::async_runtime::spawn_blocking(move || {
        let state = app_for_blocking.state::<AppState>();
        state.require_unlocked()?;
        state.require_authenticated()?;
        let status = renew_device_cert_atomic(
            &state,
            &server_config::default_config_path(),
            Some(&app_for_blocking),
        )?;
        refresh_host_security_runtime(&state);
        notify_background_services_reload(&state, true);
        Ok::<_, String>(status)
    })
    .await
    .map_err(|e| format!("续签设备证书任务异常：{e}"))??;
    let state = app.state::<AppState>();
    let _ = app.emit("gate://status", &state.gate_status_snapshot());
    Ok(status)
}

/// 客户端「安全锁定」状态快照（供主窗口锁屏遮罩与设置页读取）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientLockStatus {
    /// 当前主界面是否处于安全锁定状态。
    pub locked: bool,
    /// 是否已设置 8–16 位安全密码。
    pub has_password: bool,
    /// 脱敏展示的当前登录账号（未登录时为空）。
    pub account_masked: Option<String>,
}

fn build_client_lock_status(state: &AppState) -> ClientLockStatus {
    let (locked, has_password) = {
        let prefs = state.prefs.lock().unwrap_or_else(|e| e.into_inner());
        (prefs.client_lock_enabled, prefs.has_client_lock_password())
    };
    let account_masked = state
        .auth
        .current_session()
        .map(|s| app_prefs::mask_account_display(&s.email))
        .filter(|s| !s.is_empty());
    ClientLockStatus {
        locked,
        has_password,
        account_masked,
    }
}

/// IPC 命令：查询客户端「安全锁定」当前状态。
#[tauri::command]
pub fn get_client_lock_status(state: State<'_, AppState>) -> ClientLockStatus {
    build_client_lock_status(&state)
}

/// IPC 命令：开启客户端「安全锁定」（首次锁定或修改密码时传入 8–16 位安全密码，已设密码时可传 `None` 直接锁定；在阻塞线程池执行 PBKDF2 与落盘）。
#[tauri::command]
pub async fn lock_client(
    password: Option<String>,
    app: AppHandle,
) -> Result<ClientLockStatus, String> {
    let app_bg = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app_bg.state::<AppState>();
        let prefs_path = app_prefs::default_prefs_path();
        let already_locked = {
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
            if next.client_lock_enabled {
                if password.is_some() {
                    return Err("客户端已处于锁定状态，请先解锁后再修改安全密码".to_string());
                }
                *state.prefs.lock().unwrap_or_else(|e| e.into_inner()) = next;
                state.client_locked.store(true, Ordering::Release);
                state.clear_clipboard_focus();
                true
            } else {
                if let Some(pw) = password {
                    if next.has_client_lock_password() {
                        return Err("已设置安全密码，修改密码需先校验当前安全密码".to_string());
                    }
                    next.set_client_lock_password(&pw)?;
                } else if !next.has_client_lock_password() {
                    return Err("请先设置 8-16 位安全密码".to_string());
                }
                next.client_lock_enabled = true;
                app_prefs::save_to_path(&prefs_path, &next)?;
                *state.prefs.lock().unwrap_or_else(|e| e.into_inner()) = next;
                // 在置 client_locked = true 关死输入门禁前，先停止系统快捷键拦截器并释放全部按住键鼠。
                stop_shortcut_tap_runtime(&state);
                state.release_active_inputs();
                state.client_locked.store(true, Ordering::Release);
                state.clear_clipboard_focus();
                false
            }
        };
        // 释放 `prefs_io_lock` 与文件锁后再通知 Dock 代理门禁（`set_client_locked(true)` 内部会触发一次 `shutdown_all()`）。
        state
            .dock_proxies
            .set_client_locked(state.is_client_locked());
        if already_locked {
            return Ok(build_client_lock_status(&state));
        }
        // 锁定时关闭已打开的设置、远控与工具窗口并停止快捷键拦截器，防止通过已开窗口绕过锁定；
        // 复核原子锁定位避免与紧随其后的 `unlock_client` 交错误关窗。
        if state.client_locked.load(Ordering::Acquire) {
            stop_shortcut_tap_runtime(&state);
            disconnect_all_sessions(&app_bg);
            window::close_all_child_windows(&app_bg);
        }
        let status = build_client_lock_status(&state);
        let _ = app_bg.emit("client://lock-changed", &status);
        Ok(status)
    })
    .await
    .map_err(|e| format!("锁定客户端任务异常：{e}"))?
}

/// IPC 命令：校验安全密码并解除客户端「安全锁定」（在阻塞线程池执行 PBKDF2 与落盘）。
#[tauri::command]
pub async fn unlock_client(password: String, app: AppHandle) -> Result<ClientLockStatus, String> {
    let app_bg = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app_bg.state::<AppState>();
        let prefs_path = app_prefs::default_prefs_path();
        let already_unlocked = {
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
            if !next.client_lock_enabled {
                *state.prefs.lock().unwrap_or_else(|e| e.into_inner()) = next;
                state.set_app_client_locked(false);
                true
            } else {
                if !next.verify_client_lock_password(&password) {
                    return Err("安全密码错误，请重新输入".to_string());
                }
                next.client_lock_enabled = false;
                app_prefs::save_to_path(&prefs_path, &next)?;
                *state.prefs.lock().unwrap_or_else(|e| e.into_inner()) = next;
                state.set_app_client_locked(false);
                false
            }
        };
        let status = build_client_lock_status(&state);
        if !already_unlocked {
            let _ = app_bg.emit("client://lock-changed", &status);
        }
        Ok(status)
    })
    .await
    .map_err(|e| format!("解锁客户端任务异常：{e}"))?
}

/// IPC 命令：修改客户端「安全锁定」密码（需先处于已解锁态；在阻塞线程池执行 PBKDF2 与落盘）。
#[tauri::command]
pub async fn change_client_lock_password(
    current_password: Option<String>,
    new_password: String,
    app: AppHandle,
) -> Result<ClientLockStatus, String> {
    app.state::<AppState>().require_unlocked()?;
    let app_bg = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app_bg.state::<AppState>();
        let prefs_path = app_prefs::default_prefs_path();
        {
            let _io = state
                .prefs_io_lock
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            state.require_unlocked()?;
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
            if next.client_lock_enabled {
                return Err("客户端已锁定，请先输入安全密码解锁".to_string());
            }
            if next.has_client_lock_password() {
                let cur = current_password.as_deref().unwrap_or("");
                if !next.verify_client_lock_password(cur) {
                    return Err("当前安全密码不正确".to_string());
                }
            }
            next.set_client_lock_password(&new_password)?;
            app_prefs::save_to_path(&prefs_path, &next)?;
            *state.prefs.lock().unwrap_or_else(|e| e.into_inner()) = next;
        }
        let status = build_client_lock_status(&state);
        let _ = app_bg.emit("client://lock-changed", &status);
        Ok(status)
    })
    .await
    .map_err(|e| format!("修改安全锁定密码任务异常：{e}"))?
}
