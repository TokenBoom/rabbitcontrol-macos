//! macOS 应用枚举、三层 PID/Helper 归属链与静态图标抓取。
//!
//! 借鉴自 MIT 协议项目 OpenUU（`Copyright (c) 2026 onekb`，`WindowCatalog.swift` /
//! `MultiWindowCaptureManager.swift`）：
//! - 三层多进程/Helper 归属链：
//!   1. `NSWorkspace.runningApplications`（经 [`super::main_thread::run_on_main_thread_default`]
//!      安全切至主线程）+ Bundle ID 别名映射（含微信 `WeChatAppEx`/`WeixinAppEx`/`RadiumWMPF`/`WeChatPlayer`
//!      与 `<shared>.` 前缀匹配）；
//!   2. `sysctl(KERN_PROC_ALL)` 进程表向上追溯最多 **8 层** `ppid` 祖先；
//!   3. `proc_pidpath` 判定 `ppid == 1` 的 launchd 孤儿 Helper 是否位于共享 `.app/` 目录内；
//! - 严格排除自身 PID、`.inputmethod.` 输入法进程与 `alpha <= 0.01` 不可见窗口；
//! - 静态图标按批 `<= 8` 且总载荷预算 `<= 160 KiB` 编码为 `128×128` PNG Base64。

#![deny(unsafe_code)]
#![deny(missing_docs)]

use std::collections::{HashMap, HashSet};

#[cfg(not(target_os = "macos"))]
use rc_client_core::display_ctrl::{RemoteAppIcon, RemoteAppInfo};
use sha2::{Digest, Sha256};

#[cfg(target_os = "macos")]
#[path = "catalog_macos.rs"]
mod imp;

#[cfg(target_os = "macos")]
#[path = "catalog_icons_macos.rs"]
mod icons_imp;

#[cfg(target_os = "macos")]
pub(crate) use icons_imp::fallback_process_icon_png;
#[cfg(target_os = "macos")]
pub use icons_imp::{fetch_app_icons, launch_or_reopen_app, terminate_app_gracefully};
#[cfg(target_os = "macos")]
pub use imp::{
    executable_path_for_pid, list_remote_apps, resolve_shared_pid_to_bundle_map,
    resolve_shared_pid_to_bundle_map_for_window_pids, snapshot_ppid_map, snapshot_running_apps,
    try_resolve_shared_pid_to_bundle_map_for_window_pids,
};

#[cfg(not(target_os = "macos"))]
/// 非 macOS 平台上的空应用列表桩。
pub fn list_remote_apps() -> Result<Vec<RemoteAppInfo>, String> {
    Ok(Vec::new())
}

#[cfg(not(target_os = "macos"))]
/// 非 macOS 平台上的空图标列表桩。
pub fn fetch_app_icons(_app_ids: &[String]) -> Result<Vec<RemoteAppIcon>, String> {
    Ok(Vec::new())
}

/// 微信标准 Bundle ID（用于 Helper 归属别名与置顶排序）。
pub const WECHAT_BUNDLE_ID: &str = "com.tencent.xinWeChat";

/// `ppid` 向上追溯的最大祖先深度。
pub const MAX_PPID_ANCESTOR_DEPTH: usize = 8;

/// 静态图标归一化像素尺寸（`128×128`）。
pub const APP_ICON_TARGET_SIZE: u32 = 128;

/// 运行中应用元数据快照（纯 Rust 可跨平台单测结构）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningAppSnapshot {
    /// 进程 PID。
    pub pid: i32,
    /// 应用 Bundle Identifier。
    pub bundle_id: String,
    /// 本地化应用名称。
    pub localized_name: String,
    /// `.app` 包路径（若可用）。
    pub bundle_path: Option<String>,
    /// 应用当前是否处于隐藏状态（`Cmd+H`）。
    pub is_hidden: bool,
    /// 是否为前台常规应用（`NSApplicationActivationPolicyRegular`）。
    pub is_regular: bool,
}

/// 应从远程单应用选择器中排除的 macOS 系统 UI / Shell 守护进程 Bundle ID（小写归一化）。
const EXCLUDED_SYSTEM_UI_BUNDLES: &[&str] = &[
    "com.apple.dock",
    "com.apple.windowmanager",
    "com.apple.controlcenter",
    "com.apple.notificationcenterui",
    "com.apple.systemuiserver",
    "com.apple.spotlight",
    "com.apple.loginwindow",
    "com.apple.screensaver.engine",
    "com.apple.wallpaper.agent",
    "com.apple.wallpaper",
    "com.apple.universalcontrol",
    "com.apple.accessibilityvisualsagent",
    "com.apple.corelocationagent",
    "com.apple.siri",
    "com.apple.textinputmenuagent",
    "com.apple.textinputswitcher",
    "com.apple.osduihelper",
    "com.apple.viewbridgeauxiliary",
    "com.apple.screencaptureui",
    "com.apple.securityagent",
    "com.apple.usernotificationcenter",
    "com.apple.wifi.wifiagent",
    "com.apple.airplayuiagent",
    "com.apple.controlstrip",
];

/// 判断 Bundle ID 是否属于应被过滤的系统输入法进程（`.inputmethod.`）。
#[must_use]
pub fn is_excluded_input_method_bundle(bundle_id: &str) -> bool {
    bundle_id.to_ascii_lowercase().contains(".inputmethod.")
}

/// 判断 Bundle ID 是否应从远程单应用选择器、图标拉取与启停控制中排除。
///
/// 排除范围：
/// - 所有输入法进程（`.inputmethod.`）；
/// - 所有 RabbitControl 自身组件（`com.rabbitcontrol` 及 `com.rabbitcontrol.*`）；
/// - macOS 系统 UI / Shell 守护进程（如 `com.apple.dock`、`com.apple.WindowManager`、`com.apple.controlcenter` 等）。
#[must_use]
pub fn is_excluded_app_bundle(bundle_id: &str) -> bool {
    let lower = bundle_id.to_ascii_lowercase();
    if lower.contains(".inputmethod.") {
        return true;
    }
    if lower == "com.rabbitcontrol" || lower.starts_with("com.rabbitcontrol.") {
        return true;
    }
    EXCLUDED_SYSTEM_UI_BUNDLES.contains(&lower.as_str())
}

/// 判断运行中的应用进程是否应被纳入远程单应用列表。
///
/// 排除：
/// - `pid <= 1`、当前进程自身 `my_pid` 或命中 [`is_excluded_app_bundle`] 的应用；
/// - 非前台常规应用（`!is_regular`）中所有 `com.apple.` 系统辅助进程，或无可见窗口（`win_count == 0`）的第三方后台进程。
#[must_use]
pub fn should_include_running_app(app: &RunningAppSnapshot, my_pid: i32, win_count: u32) -> bool {
    if app.pid <= 1 || app.pid == my_pid || is_excluded_app_bundle(&app.bundle_id) {
        return false;
    }
    if !app.is_regular
        && (win_count == 0 || app.bundle_id.to_ascii_lowercase().starts_with("com.apple."))
    {
        return false;
    }
    true
}

/// 将原始 Bundle ID 归一化映射至当前共享集合中的标准 Bundle ID。
#[must_use]
pub fn canonical_shared_bundle_id(
    raw_bundle_id: &str,
    shared_bundle_ids: &HashSet<String>,
) -> Option<String> {
    if raw_bundle_id.is_empty() || is_excluded_app_bundle(raw_bundle_id) {
        return None;
    }
    if shared_bundle_ids.contains(raw_bundle_id) {
        return Some(raw_bundle_id.to_string());
    }
    if shared_bundle_ids.contains(WECHAT_BUNDLE_ID) {
        let lower = raw_bundle_id.to_ascii_lowercase();
        if lower.contains("wechatappex")
            || lower.contains("weixinappex")
            || lower.contains("wechatplayer")
            || lower.contains("radiumwmpf")
            || lower.starts_with("com.tencent.weixin")
        {
            return Some(WECHAT_BUNDLE_ID.to_string());
        }
    }
    for shared in shared_bundle_ids {
        if !shared.is_empty()
            && raw_bundle_id.len() > shared.len()
            && raw_bundle_id.starts_with(shared.as_str())
            && raw_bundle_id.as_bytes()[shared.len()] == b'.'
        {
            return Some(shared.clone());
        }
    }
    None
}

/// 纯 Rust 三层 PID/Helper 归属链解析（供真实采集与外置单测共用）。
#[must_use]
pub fn resolve_pid_attribution(
    my_pid: i32,
    shared_bundle_ids: &HashSet<String>,
    running_apps: &[RunningAppSnapshot],
    ppid_map: &HashMap<i32, i32>,
    exec_paths: &HashMap<i32, String>,
) -> HashMap<i32, String> {
    if shared_bundle_ids.is_empty() {
        return HashMap::new();
    }

    let mut root_map: HashMap<i32, String> = HashMap::new();
    let mut shared_bundle_prefixes: Vec<(String, String)> = Vec::new();

    for app in running_apps {
        if app.pid <= 1 || app.pid == my_pid {
            continue;
        }
        let Some(canonical) = canonical_shared_bundle_id(&app.bundle_id, shared_bundle_ids) else {
            continue;
        };
        root_map.insert(app.pid, canonical.clone());
        if app.bundle_id == canonical {
            if let Some(ref path) = app.bundle_path {
                let normalized = path.trim_end_matches('/');
                if normalized.ends_with(".app") {
                    let prefix = format!("{normalized}/");
                    if !shared_bundle_prefixes.iter().any(|(p, _)| p == &prefix) {
                        shared_bundle_prefixes.push((prefix, canonical));
                    }
                }
            }
        }
    }

    if root_map.is_empty() {
        return root_map;
    }

    let mut full_map = root_map.clone();
    let shares_wechat = shared_bundle_ids.contains(WECHAT_BUNDLE_ID);

    let mut all_candidates: HashSet<i32> = ppid_map.keys().copied().collect();
    all_candidates.extend(exec_paths.keys().copied());

    for candidate_pid in all_candidates {
        if candidate_pid <= 1 || candidate_pid == my_pid || full_map.contains_key(&candidate_pid) {
            continue;
        }

        let mut cur = candidate_pid;
        let mut matched = None;
        for _ in 0..MAX_PPID_ANCESTOR_DEPTH {
            let Some(&parent) = ppid_map.get(&cur) else {
                break;
            };
            if parent <= 1 || parent == cur {
                break;
            }
            if let Some(bid) = root_map.get(&parent) {
                matched = Some(bid.clone());
                break;
            }
            cur = parent;
        }

        if let Some(bid) = matched {
            full_map.insert(candidate_pid, bid);
            continue;
        }

        if !shared_bundle_prefixes.is_empty() || shares_wechat {
            if let Some(exec_path) = exec_paths.get(&candidate_pid) {
                if let Some((_, bid)) = shared_bundle_prefixes
                    .iter()
                    .find(|(prefix, _)| exec_path.starts_with(prefix.as_str()))
                {
                    full_map.insert(candidate_pid, bid.clone());
                } else if shares_wechat && is_wechat_helper_exec_path(exec_path) {
                    full_map.insert(candidate_pid, WECHAT_BUNDLE_ID.to_string());
                }
            }
        }
    }

    full_map
}

fn is_wechat_helper_exec_path(exec_path: &str) -> bool {
    let lower = exec_path.to_ascii_lowercase();
    lower.contains("/wechat.app/")
        || lower.contains("wechatappex")
        || lower.contains("weixinappex")
        || lower.contains("radiumwmpf")
        || lower.contains("wechatplayer")
}

/// 将 RGBA8 图像编码为标准 PNG 字节流。
pub fn encode_rgba_to_png(rgba: &[u8], width: u32, height: u32) -> Result<Vec<u8>, String> {
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| "PNG 尺寸溢出".to_string())?;
    if width == 0 || height == 0 || rgba.len() != expected {
        return Err("PNG RGBA 缓冲尺寸不匹配".to_string());
    }
    let mut buf = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut buf, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder
            .write_header()
            .map_err(|e| format!("写入 PNG 头失败: {e}"))?;
        writer
            .write_image_data(rgba)
            .map_err(|e| format!("写入 PNG 像素失败: {e}"))?;
    }
    Ok(buf)
}

/// 计算字节切片的 16 字节截断 SHA-256 十六进制哈希（32 hex chars）。
#[must_use]
pub fn sha256_short_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    let mut out = String::with_capacity(32);
    for byte in &digest[..16] {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// 按元数据生成稳定的应用图标缓存键哈希（在未拉取真实 PNG 前供去重使用）。
#[must_use]
pub fn compute_app_icon_meta_hash(app_id: &str, bundle_path: Option<&str>) -> String {
    let mut hasher = Sha256::new();
    hasher.update(app_id.as_bytes());
    hasher.update(b"|");
    if let Some(path) = bundle_path {
        hasher.update(path.as_bytes());
    }
    let digest = hasher.finalize();
    let mut out = String::with_capacity(32);
    for byte in &digest[..16] {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}
