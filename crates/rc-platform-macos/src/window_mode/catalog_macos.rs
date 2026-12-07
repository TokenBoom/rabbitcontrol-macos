//! macOS 进程枚举、`sysctl(KERN_PROC_ALL)` 与 `proc_pidpath` 归属采集（由 [`super`] 挂载）。

#![allow(unsafe_code)]
#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::undocumented_unsafe_blocks)]
#![deny(missing_docs)]

use std::collections::{HashMap, HashSet};
use std::ffi::{c_int, c_void};

use objc2::msg_send;
use objc2::runtime::{AnyClass, AnyObject};
use rc_client_core::display_ctrl::RemoteAppInfo;

use super::icons_imp::nsstring_to_rust;
use super::{
    compute_app_icon_meta_hash, resolve_pid_attribution, should_include_running_app,
    RunningAppSnapshot, WECHAT_BUNDLE_ID,
};
use crate::window_mode::ax_lookup;
use crate::window_mode::main_thread::run_on_main_thread_default;

extern "C" {
    fn proc_pidpath(pid: c_int, buffer: *mut c_void, buffersize: u32) -> c_int;
}

/// 经由有界主线程派发安全枚举 `NSWorkspace.sharedWorkspace.runningApplications`。
pub fn snapshot_running_apps() -> Vec<RunningAppSnapshot> {
    run_on_main_thread_default(|| {
        let Some(ws_cls) = AnyClass::get(c"NSWorkspace") else {
            return Vec::new();
        };
        // SAFETY: 主线程调用公开 AppKit `NSWorkspace.sharedWorkspace`。
        let ws: *mut AnyObject = unsafe { msg_send![ws_cls, sharedWorkspace] };
        if ws.is_null() {
            return Vec::new();
        }
        // SAFETY: `runningApplications` 返回有效 `NSArray<NSRunningApplication*>`。
        let apps: *mut AnyObject = unsafe { msg_send![ws, runningApplications] };
        if apps.is_null() {
            return Vec::new();
        }
        // SAFETY: `apps` 为有效 `NSArray`。
        let count: usize = unsafe { msg_send![apps, count] };
        let mut out = Vec::with_capacity(count);
        for i in 0..count {
            // SAFETY: `i < count`。
            let app: *mut AnyObject = unsafe { msg_send![apps, objectAtIndex: i] };
            if app.is_null() {
                continue;
            }
            // SAFETY: 位于主线程 autoreleasepool 内，读取 `NSRunningApplication` 各项只读属性。
            let (pid, bundle_id, localized_name, bundle_path, is_hidden, policy) = unsafe {
                let pid: i32 = msg_send![app, processIdentifier];
                let bid_obj: *mut AnyObject = msg_send![app, bundleIdentifier];
                let Some(bundle_id) = nsstring_to_rust(bid_obj) else {
                    continue;
                };
                if bundle_id.is_empty() {
                    continue;
                }
                let name_obj: *mut AnyObject = msg_send![app, localizedName];
                let localized_name = nsstring_to_rust(name_obj).unwrap_or_default();
                let url_obj: *mut AnyObject = msg_send![app, bundleURL];
                let bundle_path = if !url_obj.is_null() {
                    let path_obj: *mut AnyObject = msg_send![url_obj, path];
                    nsstring_to_rust(path_obj)
                } else {
                    None
                };
                let is_hidden: bool = msg_send![app, isHidden];
                let policy: isize = msg_send![app, activationPolicy];
                (
                    pid,
                    bundle_id,
                    localized_name,
                    bundle_path,
                    is_hidden,
                    policy,
                )
            };
            out.push(RunningAppSnapshot {
                pid,
                bundle_id,
                localized_name,
                bundle_path,
                is_hidden,
                is_regular: policy == 0,
            });
        }
        out
    })
    .unwrap_or_default()
}

/// macOS 64-bit Darwin `<sys/sysctl.h>` `struct kinfo_proc` 冻结内核 ABI 布局：
/// `sizeof = 648`, `align = 8`, `offsetof(kp_proc.p_pid) = 40`, `offsetof(kp_eproc.e_ppid) = 560`。
#[repr(C, align(8))]
struct RawKinfoProc([u8; 648]);

const KINFO_PROC_PID_OFFSET: usize = 40;
const KINFO_PROC_PPID_OFFSET: usize = 560;

/// 通过 `sysctl(KERN_PROC_ALL)` 读取全机 `pid -> ppid` 映射表。
pub fn snapshot_ppid_map() -> HashMap<i32, i32> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_ALL, 0];
    let mut size: usize = 0;
    // SAFETY: 首次调用 `oldp = null` 仅查询所需字节大小。
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as u32,
            std::ptr::null_mut(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || size == 0 {
        return HashMap::new();
    }
    let stride = std::mem::size_of::<RawKinfoProc>();
    let capacity = (size / stride) + 32;
    let mut procs: Vec<RawKinfoProc> = Vec::with_capacity(capacity);
    let mut actual_size = capacity * stride;
    // SAFETY: `procs` 已预分配 `capacity` 个 8 字节对齐的 648B `kinfo_proc` 槽位。
    let rc2 = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as u32,
            procs.as_mut_ptr().cast::<c_void>(),
            &mut actual_size,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc2 != 0 {
        return HashMap::new();
    }
    let count = (actual_size / stride).min(capacity);
    // SAFETY: 内核已初始化前 `count` 个 `RawKinfoProc` 元素。
    unsafe { procs.set_len(count) };
    let mut map = HashMap::with_capacity(count);
    for proc_info in &procs {
        let p = i32::from_ne_bytes([
            proc_info.0[KINFO_PROC_PID_OFFSET],
            proc_info.0[KINFO_PROC_PID_OFFSET + 1],
            proc_info.0[KINFO_PROC_PID_OFFSET + 2],
            proc_info.0[KINFO_PROC_PID_OFFSET + 3],
        ]);
        let pp = i32::from_ne_bytes([
            proc_info.0[KINFO_PROC_PPID_OFFSET],
            proc_info.0[KINFO_PROC_PPID_OFFSET + 1],
            proc_info.0[KINFO_PROC_PPID_OFFSET + 2],
            proc_info.0[KINFO_PROC_PPID_OFFSET + 3],
        ]);
        if p > 0 {
            map.insert(p, pp);
        }
    }
    map
}

/// 通过 `proc_pidpath` 读取指定 PID 的可执行文件完整路径。
pub fn executable_path_for_pid(pid: i32) -> Option<String> {
    if pid <= 1 {
        return None;
    }
    let mut buf = [0u8; 4096];
    // SAFETY: `buf` 大小为 4096（匹配 `PROC_PIDPATHINFO_MAXSIZE`）。
    let len = unsafe { proc_pidpath(pid, buf.as_mut_ptr().cast::<c_void>(), buf.len() as u32) };
    if len <= 0 {
        return None;
    }
    let n = (len as usize).min(buf.len());
    Some(String::from_utf8_lossy(&buf[..n]).into_owned())
}

/// 解析当前所有共享应用（含多进程/Helper/孤儿 Helper）的 `pid -> canonical_bundle_id` 归属表。
///
/// 仅对 `CGWindowList` 中实际拥有窗口的 PID 调用 `proc_pidpath`，彻底避免对全机 500–800 个
/// 后台无关进程逐一触发内核路径查询（P1-10）。
pub fn resolve_shared_pid_to_bundle_map(
    shared_bundle_ids: &HashSet<String>,
) -> HashMap<i32, String> {
    if shared_bundle_ids.is_empty() {
        return HashMap::new();
    }
    let window_pids: HashSet<i32> = ax_lookup::list_cg_windows(false)
        .into_iter()
        .filter(|w| w.owner_pid > 1)
        .map(|w| w.owner_pid)
        .collect();
    resolve_shared_pid_to_bundle_map_for_window_pids(shared_bundle_ids, &window_pids)
}

/// 同 [`resolve_shared_pid_to_bundle_map`]，由调用方传入已枚举的有窗口 PID 集合，避免重复拉取 `CGWindowList`
/// 且仅对有窗口的候选 PID 执行 `proc_pidpath`（P1-10）。
pub fn resolve_shared_pid_to_bundle_map_for_window_pids(
    shared_bundle_ids: &HashSet<String>,
    window_pids: &HashSet<i32>,
) -> HashMap<i32, String> {
    try_resolve_shared_pid_to_bundle_map_for_window_pids(shared_bundle_ids, window_pids)
        .unwrap_or_default()
}

/// 可区分主线程瞬态超时与合法全退出的共享 PID 归属解析：
/// - 若 `snapshot_running_apps()` 返回空列表（主线程 500ms dispatch 超时，正常运行的 macOS 不可能无运行中 App），
///   返回 `None` 供调用方保留旧 `cached_pid_map` 并在下拍重试；
/// - 否则返回 `Some(map)`（当全部追踪应用合法 `Cmd+Q` 退出时返回 `Some(HashMap::new())`）。
pub fn try_resolve_shared_pid_to_bundle_map_for_window_pids(
    shared_bundle_ids: &HashSet<String>,
    window_pids: &HashSet<i32>,
) -> Option<HashMap<i32, String>> {
    if shared_bundle_ids.is_empty() {
        return Some(HashMap::new());
    }
    let my_pid = std::process::id() as i32;
    let running = snapshot_running_apps();
    if running.is_empty() {
        return None;
    }
    let ppid_map = snapshot_ppid_map();

    let first_pass = resolve_pid_attribution(
        my_pid,
        shared_bundle_ids,
        &running,
        &ppid_map,
        &HashMap::new(),
    );
    if first_pass.is_empty() {
        return Some(first_pass);
    }
    let mut exec_paths = HashMap::new();
    for &pid in window_pids {
        if pid > 1 && pid != my_pid && !first_pass.contains_key(&pid) {
            if let Some(path) = executable_path_for_pid(pid) {
                exec_paths.insert(pid, path);
            }
        }
    }
    if exec_paths.is_empty() {
        return Some(first_pass);
    }
    Some(resolve_pid_attribution(
        my_pid,
        shared_bundle_ids,
        &running,
        &ppid_map,
        &exec_paths,
    ))
}

/// 枚举当前可供拉窗的 macOS 应用程序列表（排除自身、RabbitControl 组件、系统 UI/Shell、输入法与不可见窗口）。
pub fn list_remote_apps() -> Result<Vec<RemoteAppInfo>, String> {
    let my_pid = std::process::id() as i32;
    let running = snapshot_running_apps();
    let cg_wins = ax_lookup::list_cg_windows(true);

    let mut win_counts_by_pid: HashMap<i32, u32> = HashMap::new();
    for w in &cg_wins {
        if w.owner_pid <= 1 || w.owner_pid == my_pid || w.alpha <= 0.01 {
            continue;
        }
        if (0..=25).contains(&w.layer) && w.bounds.width >= 140.0 && w.bounds.height >= 120.0 {
            *win_counts_by_pid.entry(w.owner_pid).or_insert(0) += 1;
        }
    }

    let mut by_bundle: HashMap<String, RemoteAppInfo> = HashMap::new();
    for app in running {
        let win_count = win_counts_by_pid.get(&app.pid).copied().unwrap_or(0);
        if !should_include_running_app(&app, my_pid, win_count) {
            continue;
        }
        let entry = by_bundle
            .entry(app.bundle_id.clone())
            .or_insert_with(|| RemoteAppInfo {
                app_id: app.bundle_id.clone(),
                name: if app.localized_name.is_empty() {
                    app.bundle_id.clone()
                } else {
                    app.localized_name.clone()
                },
                pid: Some(app.pid as u32),
                is_running: true,
                window_count: 0,
                icon_hash: compute_app_icon_meta_hash(&app.bundle_id, app.bundle_path.as_deref()),
                badge_label: None,
                bundle_path: app.bundle_path.clone(),
            });
        entry.window_count = entry.window_count.saturating_add(win_count);
        if entry.bundle_path.is_none() {
            entry.bundle_path = app.bundle_path;
        }
    }

    let mut list: Vec<RemoteAppInfo> = by_bundle.into_values().collect();
    list.sort_by(|a, b| {
        let a_wc = a.app_id == WECHAT_BUNDLE_ID;
        let b_wc = b.app_id == WECHAT_BUNDLE_ID;
        b_wc.cmp(&a_wc)
            .then_with(|| (b.window_count > 0).cmp(&(a.window_count > 0)))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    Ok(list)
}
