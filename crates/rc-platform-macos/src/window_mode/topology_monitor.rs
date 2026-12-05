//! macOS 宿主机 [`WindowTopologyMonitor`] 运行时轮询桥接（由 [`super`] 挂载）。

#![deny(unsafe_code)]
#![deny(missing_docs)]

use std::collections::{HashMap, HashSet};
#[cfg(target_os = "macos")]
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rc_client_core::display_ctrl::WindowDisplaySchemeMode;
#[cfg(target_os = "macos")]
use rc_client_core::display_ctrl::DEFAULT_WINDOW_SCALE_FACTOR;
use rc_client_core::window_platform::{WindowTopologyMonitor, WindowTopologySnapshot};

#[cfg(target_os = "macos")]
use super::{ObservedWindow, MAX_CAPTURABLE_POPOVER_LAYER};
use super::{PollCadenceScheduler, TopologyEngine};
#[cfg(target_os = "macos")]
use crate::window_mode::ax_lookup::AxRect;

/// `pid_map` 定期保鲜间隔（无新窗口 PID 出现时优先走快速签名零开销短路；超时后同步刷新以防冷启应用上线）。
pub const PID_MAP_REFRESH_INTERVAL: Duration = Duration::from_secs(5);

/// 判断本轮拓扑巡检是否需要刷新 `pid_map`（避免每次 750ms / 45ms 轮询都触发主线程 `NSWorkspace` 与 `sysctl`）。
#[must_use]
pub fn should_refresh_pid_map(
    force: bool,
    pid_map_empty: bool,
    last_refreshed_at: Option<Instant>,
    now: Instant,
    current_window_pids: &HashSet<i32>,
    last_seen_window_pids: &HashSet<i32>,
) -> bool {
    if force {
        return true;
    }
    let Some(refreshed) = last_refreshed_at else {
        return true;
    };
    if !current_window_pids.is_subset(last_seen_window_pids) {
        return true;
    }
    if pid_map_empty && now.saturating_duration_since(refreshed) >= PID_MAP_REFRESH_INTERVAL {
        return true;
    }
    false
}

/// macOS 宿主机 [`WindowTopologyMonitor`] 实现（默认物理屏直采，支持可选虚拟屏隔离）。
pub struct MacosWindowTopologyMonitor {
    engine: TopologyEngine,
    cadence: PollCadenceScheduler,
    tracked_apps: Vec<String>,
    tracked_pids: Vec<u32>,
    cached_pid_map: HashMap<i32, String>,
    pid_map_refreshed_at: Option<Instant>,
    last_seen_window_pids: HashSet<i32>,
    display_scheme: WindowDisplaySchemeMode,
    force_next_publish: bool,
    stopped: bool,
}

impl Default for MacosWindowTopologyMonitor {
    fn default() -> Self {
        Self::new()
    }
}

impl MacosWindowTopologyMonitor {
    /// 创建新的 macOS 拓扑监控器实例。
    #[must_use]
    pub fn new() -> Self {
        Self {
            engine: TopologyEngine::new(),
            cadence: PollCadenceScheduler::new(),
            tracked_apps: Vec::new(),
            tracked_pids: Vec::new(),
            cached_pid_map: HashMap::new(),
            pid_map_refreshed_at: None,
            last_seen_window_pids: HashSet::new(),
            display_scheme: WindowDisplaySchemeMode::PhysicalScreen,
            force_next_publish: true,
            stopped: false,
        }
    }

    #[cfg(target_os = "macos")]
    fn poll_macos_snapshot(&mut self) -> Option<WindowTopologySnapshot> {
        use crate::window_mode::{ax_lookup, catalog, private_apis, sck_cache};

        if self.tracked_apps.is_empty() {
            self.tracked_pids.clear();
            self.cached_pid_map.clear();
            self.pid_map_refreshed_at = None;
            self.last_seen_window_pids.clear();
            return self.engine.step(&[], self.force_next_publish).snapshot;
        }

        let my_pid = std::process::id() as i32;
        let cg_on_screen = ax_lookup::list_cg_windows(true);
        let mut current_window_pids: HashSet<i32> = HashSet::new();
        for w in &cg_on_screen {
            if w.owner_pid <= 1 || w.owner_pid == my_pid || w.alpha <= 0.01 {
                continue;
            }
            if (0..MAX_CAPTURABLE_POPOVER_LAYER).contains(&w.layer) {
                current_window_pids.insert(w.owner_pid);
            }
        }

        let shared_set: HashSet<String> = self.tracked_apps.iter().cloned().collect();
        let force = std::mem::take(&mut self.force_next_publish);
        let now = Instant::now();
        if should_refresh_pid_map(
            force,
            self.cached_pid_map.is_empty(),
            self.pid_map_refreshed_at,
            now,
            &current_window_pids,
            &self.last_seen_window_pids,
        ) {
            let refreshed_map = catalog::resolve_shared_pid_to_bundle_map_for_window_pids(
                &shared_set,
                &current_window_pids,
            );
            let mut pids: Vec<u32> = refreshed_map
                .keys()
                .filter_map(|&p| u32::try_from(p).ok())
                .collect();
            pids.sort_unstable();
            self.tracked_pids = pids;
            self.cached_pid_map = refreshed_map;
            self.pid_map_refreshed_at = Some(now);
            self.last_seen_window_pids = current_window_pids;
        }

        let pid_map = &self.cached_pid_map;
        let mut z_rank_by_wid: HashMap<u32, i32> = HashMap::new();
        let mut visible_ids: HashSet<u32> = HashSet::new();
        let mut fast_sig: Vec<i64> = Vec::with_capacity(cg_on_screen.len() * 6);

        for (idx, w) in cg_on_screen.iter().enumerate() {
            if w.owner_pid <= 1 || w.owner_pid == my_pid || w.alpha <= 0.01 {
                continue;
            }
            if !(0..MAX_CAPTURABLE_POPOVER_LAYER).contains(&w.layer) {
                continue;
            }
            z_rank_by_wid.insert(w.window_id, idx as i32);
            visible_ids.insert(w.window_id);
            if pid_map.contains_key(&w.owner_pid) {
                fast_sig.push(i64::from(w.window_id));
                fast_sig.push(i64::from(w.layer));
                fast_sig.push(w.bounds.x.round() as i64);
                fast_sig.push(w.bounds.y.round() as i64);
                fast_sig.push(w.bounds.width.round() as i64);
                fast_sig.push(w.bounds.height.round() as i64);
            }
        }

        if !force && self.engine.matches_fast_signature(&fast_sig) {
            return None;
        }

        // CGS 全 Space 扫描（严格过滤 spaces == [] 幽灵窗）。
        let cg_all = ax_lookup::list_cg_windows(false);
        let space_snap = private_apis::current_space_snapshot();
        let mut mem_by_wid: HashMap<u32, i64> = HashMap::new();
        let mut off_space_ids: HashSet<u32> = HashSet::new();
        for w in &cg_all {
            if !pid_map.contains_key(&w.owner_pid) {
                continue;
            }
            if w.memory_usage > 0 {
                mem_by_wid.insert(w.window_id, w.memory_usage);
            }
            if w.alpha <= 0.01 || visible_ids.contains(&w.window_id) {
                continue;
            }
            if (0..=25).contains(&w.layer) && w.bounds.width >= 140.0 && w.bounds.height >= 120.0 {
                if let Some(ref snap) = space_snap {
                    let spaces =
                        private_apis::space_ids_for_window(w.window_id, snap.connection_id);
                    if snap.is_window_off_space(&spaces) {
                        off_space_ids.insert(w.window_id);
                    }
                }
            }
        }

        // AX 扫描：识别最小化、标准/Sheet 属性、可缩放性、聚焦态及屏外自动救回。
        let mut ax_meta: HashMap<u32, (bool, bool, bool, bool, bool)> = HashMap::new();
        let mut ax_elements_for_rescue: Vec<(u32, i32, AxRect)> = Vec::new();
        if ax_lookup::ax_is_process_trusted() {
            for &pid in pid_map.keys() {
                let focused_or_main = ax_lookup::focused_or_main_window_id(pid);
                for el in ax_lookup::all_windows(pid) {
                    let Some(wid) = ax_lookup::window_id(&el) else {
                        continue;
                    };
                    let minimized = ax_lookup::is_minimized(&el);
                    let is_std = ax_lookup::is_standard_or_dialog_window(&el);
                    let is_sheet = ax_lookup::is_sheet_window(&el);
                    let resizable = ax_lookup::is_size_settable(&el);
                    let is_focused = focused_or_main == Some(wid);
                    ax_meta.insert(wid, (minimized, is_std, is_sheet, resizable, is_focused));
                    if !minimized && self.display_scheme == WindowDisplaySchemeMode::PhysicalScreen
                    {
                        if let Some(frame) = ax_lookup::frame(&el) {
                            if frame.width >= 140.0 && frame.height >= 120.0 {
                                ax_elements_for_rescue.push((wid, pid, frame));
                            }
                        }
                    }
                }
            }
        }

        if self.display_scheme == WindowDisplaySchemeMode::PhysicalScreen
            && !ax_elements_for_rescue.is_empty()
        {
            spawn_rescue_offscreen_candidates_async(ax_elements_for_rescue);
        }

        let on_screen_only = off_space_ids.is_empty();
        let sc_wins = sck_cache::get_shareable_windows(on_screen_only, false).unwrap_or_default();

        let mut observed: Vec<ObservedWindow> = Vec::new();
        if !sc_wins.is_empty() {
            for w in sc_wins {
                let Some(canonical) =
                    catalog::canonical_shared_bundle_id(&w.bundle_id, &shared_set)
                        .or_else(|| pid_map.get(&w.pid).cloned())
                else {
                    continue;
                };
                let (is_min, is_std, is_sheet, resizable, is_focused) = ax_meta
                    .get(&w.window_id)
                    .copied()
                    .unwrap_or((false, w.layer == 0, false, w.layer == 0, false));
                observed.push(ObservedWindow {
                    window_id: w.window_id,
                    pid: w.pid,
                    raw_bundle_id: w.bundle_id,
                    canonical_bundle_id: canonical,
                    app_name: w.app_name,
                    title: w.title,
                    frame: w.frame,
                    layer: w.layer,
                    z_rank: z_rank_by_wid.get(&w.window_id).copied().unwrap_or(i32::MAX),
                    scale_factor: DEFAULT_WINDOW_SCALE_FACTOR,
                    resizable,
                    is_standard_ax: is_std,
                    is_sheet_ax: is_sheet,
                    is_minimized: is_min,
                    is_off_space: off_space_ids.contains(&w.window_id),
                    memory_usage: mem_by_wid.get(&w.window_id).copied().unwrap_or(0),
                    is_focused_or_main: is_focused,
                });
            }
        } else {
            for w in &cg_all {
                let Some(canonical) = pid_map.get(&w.owner_pid).cloned() else {
                    continue;
                };
                if w.alpha <= 0.01 {
                    continue;
                }
                let is_off_space = off_space_ids.contains(&w.window_id);
                let (is_min, is_std, is_sheet, resizable, is_focused) = ax_meta
                    .get(&w.window_id)
                    .copied()
                    .unwrap_or((false, w.layer == 0, false, w.layer == 0, false));
                if !visible_ids.contains(&w.window_id) && !is_off_space && !is_min {
                    continue;
                }
                observed.push(ObservedWindow {
                    window_id: w.window_id,
                    pid: w.owner_pid,
                    raw_bundle_id: canonical.clone(),
                    canonical_bundle_id: canonical,
                    app_name: w.owner_name.clone(),
                    title: w.name.clone(),
                    frame: w.bounds,
                    layer: w.layer,
                    z_rank: z_rank_by_wid.get(&w.window_id).copied().unwrap_or(i32::MAX),
                    scale_factor: DEFAULT_WINDOW_SCALE_FACTOR,
                    resizable,
                    is_standard_ax: is_std,
                    is_sheet_ax: is_sheet,
                    is_minimized: is_min,
                    is_off_space,
                    memory_usage: w.memory_usage,
                    is_focused_or_main: is_focused,
                });
            }
        }

        self.engine.update_fast_signature(fast_sig);
        let step_out = self.engine.step(&observed, force);

        if ax_lookup::ax_is_process_trusted() {
            for wid in step_out.windows_to_unminimize {
                if let Some(info) = ax_lookup::cg_window_info_single(wid) {
                    ax_lookup::activate_process(info.owner_pid, wid);
                    if let Some(el) = ax_lookup::find(info.owner_pid, wid, Some(info.bounds)) {
                        let _ = ax_lookup::unminimize(&el);
                        ax_lookup::raise(&el);
                    }
                }
            }
        }

        step_out.snapshot
    }
}

#[cfg(target_os = "macos")]
static OFFSCREEN_RESCUE_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

/// 在独立单飞后台线程异步执行屏外救窗（每窗含 `30ms` AX 落位等待），绝不阻塞媒体主循环（P1-10）。
#[cfg(target_os = "macos")]
fn spawn_rescue_offscreen_candidates_async(candidates: Vec<(u32, i32, AxRect)>) {
    if OFFSCREEN_RESCUE_IN_FLIGHT
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("rc-win-rescue-offscreen".to_string())
        .spawn(move || {
            struct Guard;
            impl Drop for Guard {
                fn drop(&mut self) {
                    OFFSCREEN_RESCUE_IN_FLIGHT.store(false, Ordering::Release);
                }
            }
            let _guard = Guard;
            rescue_offscreen_candidates(candidates);
        });
    if spawned.is_err() {
        OFFSCREEN_RESCUE_IN_FLIGHT.store(false, Ordering::Release);
    }
}

#[cfg(target_os = "macos")]
fn rescue_offscreen_candidates(candidates: Vec<(u32, i32, AxRect)>) {
    use crate::window_mode::window_ops;

    let displays = rc_capture_macos::list_online_displays();
    let physical: Vec<AxRect> = displays
        .iter()
        .filter(|d| !d.is_virtual)
        .map(|d| {
            AxRect::new(
                d.origin_x,
                d.origin_y,
                f64::from(d.width),
                f64::from(d.height),
            )
        })
        .collect();
    let Some(main_rect) = displays
        .iter()
        .find(|d| d.is_main && !d.is_virtual)
        .map(|d| {
            AxRect::new(
                d.origin_x,
                d.origin_y,
                f64::from(d.width),
                f64::from(d.height),
            )
        })
        .or_else(|| physical.first().copied())
    else {
        return;
    };
    let mut cascade = 0usize;
    for (wid, pid, frame) in candidates {
        let on_phys = physical
            .iter()
            .any(|d| window_ops::is_window_on_display(frame, *d));
        if !on_phys
            && window_ops::rescue_offscreen_window_to_physical(pid, wid, frame, main_rect, cascade)
        {
            cascade += 1;
        }
    }
}

impl WindowTopologyMonitor for MacosWindowTopologyMonitor {
    fn set_tracked_apps(&mut self, app_ids: &[String]) {
        self.tracked_apps = app_ids.to_vec();
        self.engine.set_tracked_apps(app_ids);
        self.cached_pid_map.clear();
        self.pid_map_refreshed_at = None;
        self.last_seen_window_pids.clear();
        self.force_next_publish = true;
    }

    fn set_display_scheme(&mut self, scheme: WindowDisplaySchemeMode) -> Result<(), String> {
        self.display_scheme = scheme;
        self.force_next_publish = true;
        Ok(())
    }

    fn notify_user_interaction(&mut self) {
        self.engine.record_user_interaction(0);
        self.cadence.on_user_interaction(Instant::now());
    }

    fn poll_topology(&mut self) -> Option<WindowTopologySnapshot> {
        if self.stopped {
            return None;
        }
        let now = Instant::now();
        if !self.force_next_publish && !self.cadence.should_poll(now) {
            return None;
        }
        #[cfg(target_os = "macos")]
        {
            self.poll_macos_snapshot()
        }
        #[cfg(not(target_os = "macos"))]
        {
            self.force_next_publish = false;
            None
        }
    }

    fn tracked_app_pids(&self) -> Vec<u32> {
        self.tracked_pids.clone()
    }

    fn stop(&mut self) {
        self.stopped = true;
        self.tracked_apps.clear();
        self.tracked_pids.clear();
        self.cached_pid_map.clear();
        self.pid_map_refreshed_at = None;
        self.last_seen_window_pids.clear();
        self.engine.set_tracked_apps(&[]);
    }
}
