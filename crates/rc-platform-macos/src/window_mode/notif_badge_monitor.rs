//! macOS 独立低优先级后台通知/角标监听线程与 AX 轮询桥接（由 [`super`] 挂载）。

#![allow(unsafe_code)]
#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::undocumented_unsafe_blocks)]
#![deny(missing_docs)]

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rc_client_core::window_platform::{
    WindowBadgePayload, WindowNotificationBadgeMonitor, WindowNotificationPayload,
};

use super::{
    NotifBadgeStateMachine, RawBannerWindow, DOCK_BADGE_POLL_INTERVAL, MAX_BANNER_DFS_DEPTH,
    MAX_BANNER_WINDOW_HEIGHT, NOTIF_BANNER_POLL_INTERVAL,
};
use crate::window_mode::catalog::WECHAT_BUNDLE_ID;

const MAX_PENDING_EVENTS: usize = 256;
/// `CachedSystemPids` 强制刷新 TTL（60s，防止 PID 复用或系统进程重启后长期命中陈旧 PID）。
#[cfg(target_os = "macos")]
const SYSTEM_PIDS_CACHE_TTL: Duration = Duration::from_secs(60);
/// `url_bundle_cache` 最大缓存条目数，防止长生命周期进程无限增长（Host P2-1）。
pub const MAX_URL_BUNDLE_CACHE_ENTRIES: usize = 256;

#[cfg(target_os = "macos")]
fn is_pid_alive(pid: i32) -> bool {
    if pid <= 1 {
        return false;
    }
    // SAFETY: `kill(pid, 0)` 为 POSIX 存活探针，不投递实际信号。
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(target_os = "macos")]
#[derive(Default)]
struct CachedSystemPids {
    dock_pid: Option<i32>,
    notification_center_pid: Option<i32>,
    refreshed_at: Option<Instant>,
}

#[cfg(target_os = "macos")]
impl CachedSystemPids {
    fn is_expired(&self) -> bool {
        match self.refreshed_at {
            None => true,
            Some(ts) => ts.elapsed() >= SYSTEM_PIDS_CACHE_TTL,
        }
    }

    fn refresh(&mut self) {
        let running = crate::window_mode::catalog::snapshot_running_apps();
        self.dock_pid = running
            .iter()
            .find(|a| a.bundle_id == "com.apple.dock")
            .map(|a| a.pid);
        self.notification_center_pid = running
            .iter()
            .find(|a| a.bundle_id == "com.apple.notificationcenterui")
            .map(|a| a.pid);
        self.refreshed_at = Some(Instant::now());
    }

    fn invalidate_dock(&mut self) {
        self.dock_pid = None;
    }

    fn dock_pid(&mut self) -> Option<i32> {
        if !self.is_expired() {
            if let Some(pid) = self.dock_pid {
                if is_pid_alive(pid) {
                    return Some(pid);
                }
            }
        }
        self.refresh();
        self.dock_pid
    }

    fn notification_center_pid(&mut self) -> Option<i32> {
        if !self.is_expired() {
            if let Some(pid) = self.notification_center_pid {
                if is_pid_alive(pid) {
                    return Some(pid);
                }
            }
        }
        self.refresh();
        self.notification_center_pid
    }
}

/// 维持 `url_bundle_cache` 有界：达到上限时优先淘汰非监听应用条目，仍满则清空（Host P2-1）。
pub fn insert_bounded_url_bundle_cache(
    cache: &mut HashMap<String, String>,
    watched_apps: &HashMap<String, Vec<String>>,
    path: String,
    bundle_id: String,
) {
    if cache.len() >= MAX_URL_BUNDLE_CACHE_ENTRIES && !cache.contains_key(&path) {
        cache.retain(|_, bid| watched_apps.contains_key(bid));
        if cache.len() >= MAX_URL_BUNDLE_CACHE_ENTRIES {
            cache.clear();
        }
    }
    cache.insert(path, bundle_id);
}

fn current_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

#[derive(Default)]
struct SharedMonitorState {
    stop_requested: bool,
    watched_dirty: bool,
    watched_app_ids: Vec<String>,
    pending_notifs: VecDeque<WindowNotificationPayload>,
    pending_badges: VecDeque<WindowBadgePayload>,
}

/// macOS 宿主机 [`WindowNotificationBadgeMonitor`] 实现（独立低优先级后台线程）。
pub struct MacosNotificationBadgeMonitor {
    shared: Arc<(Mutex<SharedMonitorState>, Condvar)>,
    worker: Option<JoinHandle<()>>,
}

impl Default for MacosNotificationBadgeMonitor {
    fn default() -> Self {
        Self::new()
    }
}

impl MacosNotificationBadgeMonitor {
    /// 启动独立低优先级后台监听线程。
    #[must_use]
    pub fn new() -> Self {
        let shared = Arc::new((Mutex::new(SharedMonitorState::default()), Condvar::new()));
        let worker_shared = Arc::clone(&shared);
        let handle = std::thread::Builder::new()
            .name("rc-macos-notif-badge".to_string())
            .spawn(move || run_monitor_loop(worker_shared))
            .ok();
        Self {
            shared,
            worker: handle,
        }
    }
}

impl Drop for MacosNotificationBadgeMonitor {
    fn drop(&mut self) {
        self.stop();
    }
}

impl WindowNotificationBadgeMonitor for MacosNotificationBadgeMonitor {
    fn set_watched_apps(&mut self, app_ids: &[String]) {
        let (lock, cvar) = &*self.shared;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        guard.watched_app_ids = app_ids.iter().filter(|s| !s.is_empty()).cloned().collect();
        guard.watched_dirty = true;
        cvar.notify_all();
    }

    fn poll_notifications(&mut self) -> Vec<WindowNotificationPayload> {
        let (lock, _) = &*self.shared;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        guard.pending_notifs.drain(..).collect()
    }

    fn poll_badges(&mut self) -> Vec<WindowBadgePayload> {
        let (lock, _) = &*self.shared;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        guard.pending_badges.drain(..).collect()
    }

    fn stop(&mut self) {
        {
            let (lock, cvar) = &*self.shared;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            guard.stop_requested = true;
            cvar.notify_all();
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

fn push_bounded<T>(queue: &mut VecDeque<T>, item: T) {
    if queue.len() >= MAX_PENDING_EVENTS {
        queue.pop_front();
    }
    queue.push_back(item);
}

fn run_monitor_loop(shared: Arc<(Mutex<SharedMonitorState>, Condvar)>) {
    #[cfg(target_os = "macos")]
    set_utility_thread_qos();

    let mut sm = NotifBadgeStateMachine::new();
    let mut url_bundle_cache: HashMap<String, String> = HashMap::new();
    #[cfg(target_os = "macos")]
    let mut cached_pids = CachedSystemPids::default();
    let now = Instant::now();
    let mut next_badge_poll = now + Duration::from_millis(500);
    let mut next_banner_poll = now + Duration::from_millis(600);

    loop {
        let watched_to_refresh = {
            let (lock, cvar) = &*shared;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            if guard.stop_requested {
                break;
            }
            if guard.watched_dirty {
                guard.watched_dirty = false;
                Some(guard.watched_app_ids.clone())
            } else {
                let now = Instant::now();
                let next_wakeup = next_badge_poll.min(next_banner_poll);
                if next_wakeup > now {
                    let wait_for = next_wakeup.saturating_duration_since(now);
                    let _ = cvar.wait_timeout(guard, wait_for);
                    continue;
                }
                None
            }
        };

        if let Some(app_ids) = watched_to_refresh {
            let aliases = resolve_watched_app_aliases(&app_ids);
            sm.set_watched_apps(aliases);
        }

        let now = Instant::now();
        let do_badge = now >= next_badge_poll;
        let do_banner = now >= next_banner_poll;
        if do_badge {
            next_badge_poll = now + DOCK_BADGE_POLL_INTERVAL;
        }
        if do_banner {
            next_banner_poll = now + NOTIF_BANNER_POLL_INTERVAL;
        }

        #[cfg(target_os = "macos")]
        {
            if cfg!(test) || !crate::window_mode::ax_lookup::ax_is_process_trusted() {
                continue;
            }
            let ts_ms = current_unix_ms();
            let mut new_badges = Vec::new();
            let mut new_notifs = Vec::new();

            if do_badge && !sm.watched_apps().is_empty() {
                let observed = macos_poll_dock_badges(
                    sm.watched_apps(),
                    &mut url_bundle_cache,
                    &mut cached_pids,
                );
                let (b, n) = sm.process_dock_badges(&observed, now, ts_ms);
                new_badges.extend(b);
                new_notifs.extend(n);
            }

            if do_banner && !sm.watched_apps().is_empty() {
                let raw_banners = macos_poll_notification_banners(&mut cached_pids);
                let n = sm.process_banners(&raw_banners, now, ts_ms);
                new_notifs.extend(n);
            }

            if !new_badges.is_empty() || !new_notifs.is_empty() {
                let (lock, _) = &*shared;
                let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                for b in new_badges {
                    push_bounded(&mut guard.pending_badges, b);
                }
                for n in new_notifs {
                    push_bounded(&mut guard.pending_notifs, n);
                }
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (
                &mut url_bundle_cache,
                &mut sm,
                current_unix_ms(),
                push_bounded::<u8>,
            );
        }
    }
}

fn resolve_watched_app_aliases(app_ids: &[String]) -> HashMap<String, Vec<String>> {
    let mut map = HashMap::new();
    #[cfg(target_os = "macos")]
    let running = if cfg!(test) {
        Vec::new()
    } else {
        crate::window_mode::catalog::snapshot_running_apps()
    };

    for app_id in app_ids {
        if app_id.is_empty() {
            continue;
        }
        let mut aliases = Vec::new();
        #[cfg(target_os = "macos")]
        {
            if let Some(app) = running.iter().find(|a| a.bundle_id == *app_id) {
                if !app.localized_name.is_empty() {
                    aliases.push(app.localized_name.clone());
                }
            }
        }
        if app_id == WECHAT_BUNDLE_ID {
            for alias in ["微信", "WeChat"] {
                if !aliases.iter().any(|a| a == alias) {
                    aliases.push(alias.to_string());
                }
            }
        }
        if aliases.is_empty() {
            aliases.push(app_id.clone());
        }
        map.insert(app_id.clone(), aliases);
    }
    map
}

#[cfg(target_os = "macos")]
fn set_utility_thread_qos() {
    extern "C" {
        fn pthread_set_qos_class_self_np(qos_class: u32, relative_priority: i32) -> i32;
    }
    // QOS_CLASS_UTILITY = 0x11
    // SAFETY: macOS 线程安全 QoS 设置函数。
    let _ = unsafe { pthread_set_qos_class_self_np(0x11, 0) };
}

#[cfg(target_os = "macos")]
fn bundle_id_from_app_path(path: &str) -> Option<String> {
    use std::ffi::{c_char, CStr};

    use objc2::msg_send;
    use objc2::rc::autoreleasepool;
    use objc2::runtime::{AnyClass, AnyObject};
    use objc2_foundation::NSString;

    // P2-12：后台监听线程无主线程 RunLoop 自动释放池，必须显式包裹 autoreleasepool 防内存累积泄漏。
    autoreleasepool(|_| {
        let cls = AnyClass::get(c"NSBundle")?;
        let ns_path = NSString::from_str(path);
        // SAFETY: `NSBundle.bundleWithPath:` 纯只读读取 Info.plist。
        let bundle: *mut AnyObject = unsafe { msg_send![cls, bundleWithPath: &*ns_path] };
        if bundle.is_null() {
            return None;
        }
        // SAFETY: 读取只读 `bundleIdentifier`。
        let bid: *mut AnyObject = unsafe { msg_send![bundle, bundleIdentifier] };
        if bid.is_null() {
            return None;
        }
        // SAFETY: `UTF8String` 返回当前 autoreleasepool 内有效 C 串。
        let cptr: *const c_char = unsafe { msg_send![bid, UTF8String] };
        if cptr.is_null() {
            return None;
        }
        // SAFETY: 非空 NUL 结尾 UTF-8 字符串，在离开 autoreleasepool 前转为拥有型 Rust `String`。
        Some(
            unsafe { CStr::from_ptr(cptr) }
                .to_string_lossy()
                .into_owned(),
        )
    })
}

#[cfg(target_os = "macos")]
fn macos_poll_dock_badges(
    watched_apps: &HashMap<String, Vec<String>>,
    url_bundle_cache: &mut HashMap<String, String>,
    cached_pids: &mut CachedSystemPids,
) -> HashMap<String, String> {
    use crate::window_mode::ax_lookup;

    let Some(dock_pid) = cached_pids.dock_pid() else {
        return HashMap::new();
    };
    let Some(ax_dock) = ax_lookup::AxElement::application(dock_pid) else {
        return HashMap::new();
    };
    let mut observed = HashMap::new();
    let lists = ax_lookup::ax_element_list_attr(&ax_dock, "AXChildren");
    if lists.is_empty() {
        cached_pids.invalidate_dock();
        return observed;
    }
    for list in lists {
        for item in ax_lookup::ax_element_list_attr(&list, "AXChildren") {
            let title = ax_lookup::ax_string_attr(&item, "AXTitle").unwrap_or_default();
            let url_path = ax_lookup::ax_url_path_attr(&item, "AXURL");
            let matched_bid = url_path
                .as_deref()
                .and_then(|path| {
                    if let Some(cached) = url_bundle_cache.get(path) {
                        return watched_apps.contains_key(cached).then(|| cached.clone());
                    }
                    let bid = bundle_id_from_app_path(path)?;
                    insert_bounded_url_bundle_cache(
                        url_bundle_cache,
                        watched_apps,
                        path.to_string(),
                        bid.clone(),
                    );
                    watched_apps.contains_key(&bid).then_some(bid)
                })
                .or_else(|| {
                    if title.is_empty() {
                        return None;
                    }
                    watched_apps.iter().find_map(|(bid, aliases)| {
                        aliases
                            .iter()
                            .any(|a| a.eq_ignore_ascii_case(&title))
                            .then(|| bid.clone())
                    })
                });
            let Some(bid) = matched_bid else {
                continue;
            };
            let status = ax_lookup::ax_string_attr(&item, "AXStatusLabel")
                .unwrap_or_default()
                .trim()
                .to_string();
            observed.insert(bid, status);
        }
    }
    observed
}

#[cfg(target_os = "macos")]
fn collect_banner_texts_dfs(
    el: &crate::window_mode::ax_lookup::AxElement,
    depth: usize,
    out: &mut Vec<String>,
) {
    use crate::window_mode::ax_lookup;

    if depth > MAX_BANNER_DFS_DEPTH {
        return;
    }
    if ax_lookup::ax_string_attr(el, "AXRole").as_deref() == Some("AXStaticText") {
        if let Some(val) = ax_lookup::ax_string_attr(el, "AXValue") {
            let t = val.trim();
            if !t.is_empty() {
                out.push(t.to_string());
            }
        } else if let Some(title) = ax_lookup::ax_string_attr(el, "AXTitle") {
            let t = title.trim();
            if !t.is_empty() {
                out.push(t.to_string());
            }
        }
    }
    for child in ax_lookup::ax_element_list_attr(el, "AXChildren") {
        collect_banner_texts_dfs(&child, depth + 1, out);
    }
}

#[cfg(target_os = "macos")]
fn macos_poll_notification_banners(cached_pids: &mut CachedSystemPids) -> Vec<RawBannerWindow> {
    use crate::window_mode::ax_lookup;

    let Some(nc_pid) = cached_pids.notification_center_pid() else {
        return Vec::new();
    };
    let Some(ax_nc) = ax_lookup::AxElement::application(nc_pid) else {
        return Vec::new();
    };
    let windows = ax_lookup::ax_element_list_attr(&ax_nc, "AXWindows");
    let mut out = Vec::with_capacity(windows.len());
    for win in windows {
        let subrole = ax_lookup::ax_string_attr(&win, "AXSubrole").unwrap_or_default();
        let height = ax_lookup::frame(&win).map_or(0.0, |f| f.height);
        if subrole == "AXNotificationCenter" || height > MAX_BANNER_WINDOW_HEIGHT {
            continue;
        }
        let description = ax_lookup::ax_string_attr(&win, "AXDescription").unwrap_or_default();
        let mut texts = Vec::new();
        collect_banner_texts_dfs(&win, 0, &mut texts);
        out.push(RawBannerWindow {
            subrole,
            height,
            description,
            texts,
        });
    }
    out
}
