//! macOS 单并发动态 Dock 图标抓取原生桥接（由 [`super`] 按 `cfg(target_os = "macos")` 挂载）。

#![deny(unsafe_code)]
#![deny(missing_docs)]

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use rc_client_core::window_platform::LiveWindowIcon;

use super::{
    compute_visible_icon_square, match_dock_tile, strip_dock_backdrop_to_png, DockTileInfo,
};
use crate::window_mode::ax_lookup::{self, AxRect};
use crate::window_mode::catalog::{self, sha256_short_hex, APP_ICON_TARGET_SIZE};
use crate::window_mode::sck_cache;

const LIVE_ICON_CACHE_TTL: Duration = Duration::from_secs(60);
const LIVE_ICON_MISS_COOLDOWN: Duration = Duration::from_secs(5);
const MAX_LIVE_ICON_CACHE_ENTRIES: usize = 64;

struct CachedIconEntry {
    fetched_at: Instant,
    icon: Option<LiveWindowIcon>,
}

#[derive(Default)]
struct LiveIconWorkerState {
    queue: VecDeque<(u32, String)>,
    in_flight: HashSet<(u32, String)>,
    cache: HashMap<(u32, String), CachedIconEntry>,
    shutdown: bool,
}

/// 单并发异步动态 Dock 图标抓取协调器（P1-10：调用方零阻塞返回，后台单线程顺序执行主线程派发与 SCK 截屏）。
pub struct AsyncLiveIconCoordinator {
    shared: Arc<(Mutex<LiveIconWorkerState>, Condvar)>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl AsyncLiveIconCoordinator {
    /// 使用指定阻塞抓取回调启动单并发后台工作线程。
    pub fn spawn<F>(fetcher: F) -> Self
    where
        F: Fn(u32, &str) -> Option<LiveWindowIcon> + Send + 'static,
    {
        let shared = Arc::new((Mutex::new(LiveIconWorkerState::default()), Condvar::new()));
        let bg = Arc::clone(&shared);
        let worker = std::thread::Builder::new()
            .name("rc-live-icon-worker".to_string())
            .spawn(move || {
                let (lock, cvar) = &*bg;
                loop {
                    let job = {
                        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                        while guard.queue.is_empty() && !guard.shutdown {
                            guard = cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
                        }
                        if guard.shutdown {
                            return;
                        }
                        guard.queue.pop_front()
                    };
                    let Some((wid, app_id)) = job else {
                        continue;
                    };
                    let fetched = fetcher(wid, &app_id);
                    let now = Instant::now();
                    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                    let key = (wid, app_id);
                    guard.in_flight.remove(&key);
                    if guard.cache.len() >= MAX_LIVE_ICON_CACHE_ENTRIES {
                        guard.cache.clear();
                    }
                    guard.cache.insert(
                        key,
                        CachedIconEntry {
                            fetched_at: now,
                            icon: fetched,
                        },
                    );
                }
            })
            .ok();
        Self { shared, worker }
    }

    /// 非阻塞查询缓存或在未命中时入队后台单并发抓取；绝不在调用线程阻塞等待 XPC 或主线程派发。
    pub fn poll_or_enqueue(&self, window_id: u32, app_id: &str) -> Option<LiveWindowIcon> {
        let key = (window_id, app_id.to_string());
        let now = Instant::now();
        let (lock, cvar) = &*self.shared;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.cache.get(&key) {
            let ttl = if entry.icon.is_some() {
                LIVE_ICON_CACHE_TTL
            } else {
                LIVE_ICON_MISS_COOLDOWN
            };
            if now.saturating_duration_since(entry.fetched_at) < ttl {
                return entry.icon.clone();
            }
        }
        if guard.in_flight.insert(key.clone()) {
            if guard.queue.len() >= MAX_LIVE_ICON_CACHE_ENTRIES {
                if let Some(dropped) = guard.queue.pop_front() {
                    guard.in_flight.remove(&dropped);
                }
            }
            guard.queue.push_back(key);
            cvar.notify_one();
        }
        None
    }
}

impl Drop for AsyncLiveIconCoordinator {
    fn drop(&mut self) {
        {
            let (lock, cvar) = &*self.shared;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            guard.shutdown = true;
            guard.queue.clear();
            cvar.notify_all();
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

fn global_live_icon_coordinator() -> &'static AsyncLiveIconCoordinator {
    static COORDINATOR: OnceLock<AsyncLiveIconCoordinator> = OnceLock::new();
    COORDINATOR.get_or_init(|| AsyncLiveIconCoordinator::spawn(capture_live_window_icon_blocking))
}

fn fetch_running_dock_tiles() -> Vec<DockTileInfo> {
    if !ax_lookup::ax_is_process_trusted() {
        return Vec::new();
    }
    let running = catalog::snapshot_running_apps();
    let Some(dock_pid) = running
        .iter()
        .find(|a| a.bundle_id == "com.apple.dock")
        .map(|a| a.pid)
    else {
        return Vec::new();
    };
    let Some(ax_dock) = ax_lookup::AxElement::application(dock_pid) else {
        return Vec::new();
    };
    let mut tiles = Vec::new();
    for list in ax_lookup::ax_element_list_attr(&ax_dock, "AXChildren") {
        for item in ax_lookup::ax_element_list_attr(&list, "AXChildren") {
            if ax_lookup::ax_string_attr(&item, "AXSubrole").as_deref()
                != Some("AXApplicationDockItem")
            {
                continue;
            }
            if ax_lookup::ax_bool_attr(&item, "AXIsApplicationRunning") != Some(true) {
                continue;
            }
            let Some(frame) = ax_lookup::frame(&item) else {
                continue;
            };
            if frame.width < 20.0 || frame.height < 20.0 {
                continue;
            }
            let title = ax_lookup::ax_string_attr(&item, "AXTitle")
                .unwrap_or_default()
                .trim()
                .to_string();
            let bundle_path = ax_lookup::ax_url_path_attr(&item, "AXURL");
            tiles.push(DockTileInfo {
                title,
                bundle_path,
                frame,
            });
        }
    }
    tiles
}

fn containing_display_bounds(rect: AxRect) -> AxRect {
    let displays = rc_capture_macos::list_online_displays();
    for d in &displays {
        let r = AxRect::new(
            d.origin_x,
            d.origin_y,
            f64::from(d.width),
            f64::from(d.height),
        );
        if r.contains_point(rect.mid_x(), rect.mid_y()) || r.intersection(rect).is_some() {
            return r;
        }
    }
    displays
        .into_iter()
        .find(|d| d.is_main)
        .map(|d| {
            AxRect::new(
                d.origin_x,
                d.origin_y,
                f64::from(d.width),
                f64::from(d.height),
            )
        })
        .unwrap_or_else(|| AxRect::new(0.0, 0.0, 1440.0, 900.0))
}

/// 非阻塞按需抓取指定窗口的动态 Dock 图标（P1-10：缓存命中立返，未命中异步入队单并发后台线程，绝不阻塞媒体主循环）。
pub fn capture_live_window_icon(
    window_id: u32,
    app_id: &str,
) -> Result<Option<LiveWindowIcon>, String> {
    if cfg!(test) {
        return Ok(None);
    }
    Ok(global_live_icon_coordinator().poll_or_enqueue(window_id, app_id))
}

fn capture_live_window_icon_blocking(window_id: u32, app_id: &str) -> Option<LiveWindowIcon> {
    let win_info = ax_lookup::cg_window_info_single(window_id)?;
    let pid = win_info.owner_pid;
    let running = catalog::snapshot_running_apps();
    let proc_app = running.iter().find(|a| a.pid == pid);
    let primary_app = running.iter().find(|a| a.bundle_id == app_id);

    let dock_tiles = fetch_running_dock_tiles();
    let png_from_dock = match_dock_tile(
        &dock_tiles,
        &win_info.name,
        &win_info.owner_name,
        proc_app.map_or("", |a| a.localized_name.as_str()),
        proc_app.and_then(|a| a.bundle_path.as_deref()),
        primary_app.map_or("", |a| a.localized_name.as_str()),
        primary_app.and_then(|a| a.bundle_path.as_deref()),
    )
    .and_then(|tile| {
        let disp = containing_display_bounds(tile.frame);
        let square = compute_visible_icon_square(tile.frame, disp)?;
        let (rgba, w, h) = sck_cache::capture_dock_tile_premultiplied_rgba(square)?;
        strip_dock_backdrop_to_png(&rgba, w, h, APP_ICON_TARGET_SIZE)
    });

    let png_bytes = png_from_dock.or_else(|| catalog::fallback_process_icon_png(pid))?;
    let live_icon_hash = sha256_short_hex(&png_bytes);
    Some(LiveWindowIcon {
        window_id,
        app_id: app_id.to_string(),
        live_icon_hash,
        mime: "image/png".to_string(),
        png_bytes,
    })
}
