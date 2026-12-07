//! macOS 宿主机 [`WindowTopologyMonitor`] 非阻塞后台轮询桥接（由 [`super`] 挂载）。
//!
//! STAB-P0-4 / STAB-P0-5：
//! - 全部 `CGWindowList` / `NSWorkspace` / `AXUIElement` / `SCShareableContent` 采集均下沉到独立后台线程
//!   `"rc-macos-win-topo"`，[`MacosWindowTopologyMonitor::poll_topology`] 严格 O(1) 非阻塞读取最新快照，
//!   `Drop` / `stop()` 唤醒退出但不阻塞 `HostSession` 媒体主循环；
//! - 窗口最小化或应用 `Cmd+H` 隐藏时自动关闭 SCK `on_screen_only` 过滤并从 `cg_all` 补回被 SCK 遗漏的
//!   最小化/隐藏/跨 Space 窗口，确保拓扑平滑转换至 `Minimized`/`OffSpace` 而非错误拆窗。

#![deny(unsafe_code)]
#![deny(missing_docs)]

use std::collections::{HashMap, HashSet};
#[cfg(target_os = "macos")]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

#[cfg(target_os = "macos")]
use rc_client_core::display_ctrl::WindowTopologyItem;
use rc_client_core::display_ctrl::{WindowDisplaySchemeMode, DEFAULT_WINDOW_SCALE_FACTOR};
use rc_client_core::window_platform::{WindowTopologyMonitor, WindowTopologySnapshot};

use super::{
    is_capturable_popover_frame, ObservedWindow, PollCadenceScheduler, SckMissRetryTracker,
    TopologyEngine, MAX_CAPTURABLE_POPOVER_LAYER,
};
use crate::window_mode::ax_lookup::{AxRect, CgWindowRecord};

/// 单个在线显示器的逻辑区域与 backing 缩放百分比（每轮拓扑快照复用，避免逐窗重复查屏）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DisplayScaleEntry {
    /// 显示器全局桌面逻辑矩形（点，左上角原点）。
    pub bounds: AxRect,
    /// 显示器 backing 缩放百分比（`100` = 1.0×，`200` = 2.0× Retina）。
    pub scale_factor: u16,
    /// 是否为主显示器（窗口不落在任何在线显示器上时作兜底）。
    pub is_main: bool,
}

/// 由显示器逻辑点宽与合成帧缓冲物理像素宽计算缩放百分比（`100` = 1.0×，`200` = 2.0×）。
///
/// 逻辑宽为 0 或像素宽小于逻辑宽时回退 [`DEFAULT_WINDOW_SCALE_FACTOR`]（`100`），结果钳制在 `100..=400`。
#[must_use]
pub fn compute_display_scale_factor(logical_width: u32, backing_width: u32) -> u16 {
    if logical_width == 0 || backing_width < logical_width {
        return DEFAULT_WINDOW_SCALE_FACTOR;
    }
    let ratio = (f64::from(backing_width) / f64::from(logical_width)) * 100.0;
    if !ratio.is_finite() {
        return DEFAULT_WINDOW_SCALE_FACTOR;
    }
    (ratio.round() as u16).clamp(DEFAULT_WINDOW_SCALE_FACTOR, 400)
}

/// 由显示器逻辑宽高（已含旋转方向）与模式物理像素宽高（未旋转）计算缩放百分比（`100` = 1.0×，`200` = 2.0×）。
///
/// 比较双侧长边（`width.max(height)`），避免 90°/270° 旋转竖屏（如 `1080×1920` 逻辑 vs `3840×2160` 物理）误算为 `356%`。
#[must_use]
pub fn compute_display_scale_factor_2d(
    logical_width: u32,
    logical_height: u32,
    backing_width: u32,
    backing_height: u32,
) -> u16 {
    compute_display_scale_factor(
        logical_width.max(logical_height),
        backing_width.max(backing_height),
    )
}

/// 将单个受追踪可见窗口的几何与所在显示器 backing 缩放倍率打包进快速签名（含 `scale_factor`，
/// 确保显示器原地切 1×↔2× HiDPI 或虚拟屏延迟就绪时不会因坐标未变被快速签名错误短路吞掉）。
pub fn push_window_fast_signature_entry(
    fast_sig: &mut Vec<i64>,
    w: &CgWindowRecord,
    display_scales: &[DisplayScaleEntry],
) {
    fast_sig.push(i64::from(w.window_id));
    fast_sig.push(i64::from(w.layer));
    fast_sig.push(w.bounds.x.round() as i64);
    fast_sig.push(w.bounds.y.round() as i64);
    fast_sig.push(w.bounds.width.round() as i64);
    fast_sig.push(w.bounds.height.round() as i64);
    fast_sig.push(i64::from(resolve_window_scale_factor(
        w.bounds,
        display_scales,
    )));
}

/// 按窗口与在线显示器的最大重叠面积匹配所属显示器的 `scale_factor`（屏外或零面积时回退中心点与主屏）。
#[must_use]
pub fn resolve_window_scale_factor(frame: AxRect, displays: &[DisplayScaleEntry]) -> u16 {
    if displays.is_empty() {
        return DEFAULT_WINDOW_SCALE_FACTOR;
    }
    let mut best_area = 0.0_f64;
    let mut best_scale: Option<u16> = None;
    let fx2 = frame.x + frame.width.max(0.0);
    let fy2 = frame.y + frame.height.max(0.0);
    for d in displays {
        let dx2 = d.bounds.x + d.bounds.width.max(0.0);
        let dy2 = d.bounds.y + d.bounds.height.max(0.0);
        let ix = fx2.min(dx2) - frame.x.max(d.bounds.x);
        let iy = fy2.min(dy2) - frame.y.max(d.bounds.y);
        if ix > 0.0 && iy > 0.0 {
            let area = ix * iy;
            if area > best_area {
                best_area = area;
                best_scale = Some(d.scale_factor);
            }
        }
    }
    if let Some(scale) = best_scale {
        return scale;
    }
    let cx = frame.x + frame.width.max(0.0) * 0.5;
    let cy = frame.y + frame.height.max(0.0) * 0.5;
    if let Some(d) = displays.iter().find(|d| {
        cx >= d.bounds.x
            && cx <= d.bounds.x + d.bounds.width.max(0.0)
            && cy >= d.bounds.y
            && cy <= d.bounds.y + d.bounds.height.max(0.0)
    }) {
        return d.scale_factor;
    }
    displays
        .iter()
        .find(|d| d.is_main)
        .or_else(|| displays.first())
        .map_or(DEFAULT_WINDOW_SCALE_FACTOR, |d| d.scale_factor)
}

/// 判断本轮 `SCShareableContent` 查询是否可使用 `on_screen_only = true`（STAB-P0-5：存在跨 Space 或最小化窗口时必须关闭）。
#[must_use]
pub const fn should_query_sck_on_screen_only(off_space_empty: bool, has_minimized: bool) -> bool {
    off_space_empty && !has_minimized
}

/// 将 `cg_all` 中存在但被 `SCShareableContent` 遗漏的最小化、跨 Space 或 `Cmd+H` 隐藏窗口合并入 `observed`（STAB-P0-5）。
#[allow(clippy::too_many_arguments)]
pub fn merge_omitted_cg_windows(
    observed: &mut Vec<ObservedWindow>,
    cg_all: &[CgWindowRecord],
    pid_map: &HashMap<i32, String>,
    visible_ids: &HashSet<u32>,
    off_space_ids: &HashSet<u32>,
    hidden_pids: &HashSet<i32>,
    ax_meta: &HashMap<u32, (bool, bool, bool, bool, bool)>,
    z_rank_by_wid: &HashMap<u32, i32>,
    display_scales: &[DisplayScaleEntry],
    include_visible_fallback: bool,
) {
    let mut existing_ids: HashSet<u32> = observed.iter().map(|w| w.window_id).collect();
    for w in cg_all {
        if existing_ids.contains(&w.window_id) {
            continue;
        }
        let Some(canonical) = pid_map.get(&w.owner_pid).cloned() else {
            continue;
        };
        if w.alpha <= 0.01 || !(0..MAX_CAPTURABLE_POPOVER_LAYER).contains(&w.layer) {
            continue;
        }
        let is_off_space = off_space_ids.contains(&w.window_id);
        let (is_min, is_std, is_sheet, resizable, is_focused) = ax_meta
            .get(&w.window_id)
            .copied()
            .unwrap_or((false, w.layer == 0, false, w.layer == 0, false));
        let app_is_hidden = hidden_pids.contains(&w.owner_pid);
        let is_visible = visible_ids.contains(&w.window_id);
        if !is_min && !is_off_space && !app_is_hidden && !(include_visible_fallback && is_visible) {
            continue;
        }
        let scale_factor = resolve_window_scale_factor(w.bounds, display_scales);
        // `Cmd+H` 隐藏态且不在屏的窗口标记为 `is_minimized = true`，使拓扑平滑进入 `Minimized` 态而不拆窗。
        let effective_minimized = is_min || (app_is_hidden && !is_visible);
        existing_ids.insert(w.window_id);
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
            scale_factor,
            resizable,
            is_standard_ax: is_std,
            is_sheet_ax: is_sheet,
            is_minimized: effective_minimized,
            is_off_space,
            memory_usage: w.memory_usage,
            is_focused_or_main: is_focused,
        });
    }
}

/// 采集当前在线显示器逻辑区域与真实 backing 缩放倍率快照（每轮拓扑变化仅查一次）。
#[cfg(target_os = "macos")]
fn snapshot_display_scales() -> Vec<DisplayScaleEntry> {
    rc_capture_macos::list_online_displays()
        .into_iter()
        .map(|d| {
            let (backing_w, backing_h) = rc_capture_macos::display_backing_resolution(d.id)
                .map(|res| (res.width, res.height))
                .unwrap_or((d.width, d.height));
            DisplayScaleEntry {
                bounds: AxRect::new(
                    d.origin_x,
                    d.origin_y,
                    f64::from(d.width),
                    f64::from(d.height),
                ),
                scale_factor: compute_display_scale_factor_2d(
                    d.width, d.height, backing_w, backing_h,
                ),
                is_main: d.is_main,
            }
        })
        .collect()
}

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

/// `SCShareableContent` 瞬态滞后于 `CGWindowList` 时的有界复查延迟。
const SCK_MISS_RECHECK_DELAY: Duration = Duration::from_millis(80);

/// 后台拓扑轮询线程内部私有状态（仅供后台线程独占访问，零锁竞争）。
struct TopologyWorkerInner {
    engine: TopologyEngine,
    tracked_apps: Vec<String>,
    tracked_pids: Vec<u32>,
    cached_pid_map: HashMap<i32, String>,
    pid_map_refreshed_at: Option<Instant>,
    last_seen_window_pids: HashSet<i32>,
    sck_miss_retries: SckMissRetryTracker,
    display_scheme: WindowDisplaySchemeMode,
    force_next_publish: bool,
}

impl TopologyWorkerInner {
    fn new() -> Self {
        Self {
            engine: TopologyEngine::new(),
            tracked_apps: Vec::new(),
            tracked_pids: Vec::new(),
            cached_pid_map: HashMap::new(),
            pid_map_refreshed_at: None,
            last_seen_window_pids: HashSet::new(),
            sck_miss_retries: SckMissRetryTracker::default(),
            display_scheme: WindowDisplaySchemeMode::PhysicalScreen,
            force_next_publish: true,
        }
    }

    fn set_tracked_apps(&mut self, app_ids: Vec<String>) {
        self.engine.set_tracked_apps(&app_ids);
        self.tracked_apps = app_ids;
        self.cached_pid_map.clear();
        self.pid_map_refreshed_at = None;
        self.last_seen_window_pids.clear();
        self.sck_miss_retries.clear();
        self.force_next_publish = true;
    }

    fn set_display_scheme(&mut self, scheme: WindowDisplaySchemeMode) {
        self.display_scheme = scheme;
        self.force_next_publish = true;
    }

    #[cfg(target_os = "macos")]
    fn poll_macos_snapshot(&mut self) -> (Option<WindowTopologySnapshot>, bool) {
        use crate::window_mode::{ax_lookup, catalog, private_apis, sck_cache};

        if self.tracked_apps.is_empty() {
            self.tracked_pids.clear();
            self.cached_pid_map.clear();
            self.pid_map_refreshed_at = None;
            self.last_seen_window_pids.clear();
            self.sck_miss_retries.clear();
            let force = std::mem::take(&mut self.force_next_publish);
            return (self.engine.step(&[], force).snapshot, false);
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
            // 主线程瞬态超时返回 `None` 时保留旧 `cached_pid_map` 且不推进刷新时间戳，杜绝全窗蒸发 5 秒；
            // 合法退出应用时返回 `Some(empty)` 正常清空。
            if let Some(refreshed_map) =
                catalog::try_resolve_shared_pid_to_bundle_map_for_window_pids(
                    &shared_set,
                    &current_window_pids,
                )
            {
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
        }

        let pid_map = &self.cached_pid_map;
        let mut z_rank_by_wid: HashMap<u32, i32> = HashMap::new();
        let mut visible_ids: HashSet<u32> = HashSet::new();
        let mut cg_expected_wids: HashSet<u32> = HashSet::new();
        let mut fast_sig: Vec<i64> = Vec::with_capacity(cg_on_screen.len() * 7);
        let mut display_scales_opt: Option<Vec<DisplayScaleEntry>> = None;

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
                let scales = display_scales_opt.get_or_insert_with(snapshot_display_scales);
                push_window_fast_signature_entry(&mut fast_sig, w, scales);
                let is_expected_normal =
                    w.layer == 0 && w.bounds.width >= 140.0 && w.bounds.height >= 120.0;
                let is_expected_popover = w.layer > 0 && is_capturable_popover_frame(w.bounds);
                if is_expected_normal || is_expected_popover {
                    cg_expected_wids.insert(w.window_id);
                }
            }
        }

        if !force
            && self.engine.minimized_windows().is_empty()
            && self.engine.matches_fast_signature(&fast_sig)
        {
            return (None, false);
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

        // AX 扫描：单次读取 AXSubrole、识别最小化 / Cmd+H 隐藏 / 标准/Sheet / 可缩放 / 聚焦态及屏外自动救回。
        let mut ax_meta: HashMap<u32, (bool, bool, bool, bool, bool)> = HashMap::new();
        let mut hidden_pids: HashSet<i32> = HashSet::new();
        let mut ax_elements_for_rescue: Vec<(u32, i32, AxRect)> = Vec::new();
        if ax_lookup::ax_is_process_trusted() {
            for &pid in pid_map.keys() {
                if ax_lookup::is_app_hidden(pid) {
                    hidden_pids.insert(pid);
                }
                let focused_or_main = ax_lookup::focused_or_main_window_id(pid);
                for el in ax_lookup::all_windows(pid) {
                    let Some(wid) = ax_lookup::window_id(&el) else {
                        continue;
                    };
                    let minimized = ax_lookup::is_minimized(&el);
                    let (is_std, is_sheet) = ax_lookup::classify_window_subrole(&el);
                    let resizable = ax_lookup::is_size_settable(&el);
                    let is_focused = focused_or_main == Some(wid);
                    ax_meta.insert(wid, (minimized, is_std, is_sheet, resizable, is_focused));
                    if !minimized
                        && !hidden_pids.contains(&pid)
                        && self.display_scheme == WindowDisplaySchemeMode::PhysicalScreen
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

        let has_minimized = ax_meta.values().any(|m| m.0);
        let on_screen_only =
            should_query_sck_on_screen_only(off_space_ids.is_empty(), has_minimized);
        let sc_res = sck_cache::get_shareable_windows(on_screen_only, false);
        let sc_ok = sc_res.is_ok();
        let mut sc_wins = sc_res.unwrap_or_default();
        let mut sc_win_ids: HashSet<u32> = sc_wins.iter().map(|w| w.window_id).collect();
        // 仅当首次查询成功（可能命中 500ms 陈旧缓存）且缺失预期窗口时才强刷一次；
        // 若首次已走实时 XPC 失败/超时（Err），不立刻背靠背二次挂起 2.5s XPC，交由 80ms 有界复查。
        if sc_ok
            && self
                .sck_miss_retries
                .needs_force_refresh(&cg_expected_wids, &sc_win_ids)
        {
            sc_wins = sck_cache::get_shareable_windows(on_screen_only, true).unwrap_or_default();
            sc_win_ids = sc_wins.iter().map(|w| w.window_id).collect();
        }
        let has_pending_sck_miss = self
            .sck_miss_retries
            .reconcile_after_sck(&cg_expected_wids, &sc_win_ids);
        // 慢路径经过 AX/SCK XPC 后必须重新采样最新显示器缩放快照，避免 T1 缩放与 T2 窗口坐标拼出跨纪元撕裂快照。
        let display_scales = snapshot_display_scales();

        let mut observed: Vec<ObservedWindow> = Vec::new();
        let sck_was_empty = sc_wins.is_empty();
        if !sck_was_empty {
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
                let app_is_hidden = hidden_pids.contains(&w.pid);
                let effective_minimized =
                    is_min || (app_is_hidden && !visible_ids.contains(&w.window_id));
                let scale_factor = resolve_window_scale_factor(w.frame, &display_scales);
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
                    scale_factor,
                    resizable,
                    is_standard_ax: is_std,
                    is_sheet_ax: is_sheet,
                    is_minimized: effective_minimized,
                    is_off_space: off_space_ids.contains(&w.window_id),
                    memory_usage: mem_by_wid.get(&w.window_id).copied().unwrap_or(0),
                    is_focused_or_main: is_focused,
                });
            }
        }

        // STAB-P0-5：合并 `cg_all` 中存在但被 SCK 遗漏的最小化/隐藏/跨 Space 窗口（SCK 为空时同时回退在屏窗）。
        merge_omitted_cg_windows(
            &mut observed,
            &cg_all,
            pid_map,
            &visible_ids,
            &off_space_ids,
            &hidden_pids,
            &ax_meta,
            &z_rank_by_wid,
            &display_scales,
            sck_was_empty,
        );

        // 仅当慢路径期间显示器缩放未变且不存在未达上限的新窗 SCK 缺失时才提交 `fast_sig`；
        // 否则置空签名并触发 80ms 短补扫，彻底杜绝新右键菜单被陈旧缓存永久毒化踢出拓扑。
        if display_scales_opt.as_deref() == Some(display_scales.as_slice()) && !has_pending_sck_miss
        {
            self.engine.update_fast_signature(fast_sig);
        } else {
            self.engine.update_fast_signature(Vec::new());
        }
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

        (step_out.snapshot, has_pending_sck_miss)
    }
}

/// 供 `open_or_launch_app` 一次性拉取初始窗口拓扑列表（避免阻塞常驻拓扑监控器）。
#[cfg(target_os = "macos")]
pub(crate) fn poll_initial_windows_for_app(
    app_id: &str,
    display_scheme: WindowDisplaySchemeMode,
) -> Vec<WindowTopologyItem> {
    let mut inner = TopologyWorkerInner::new();
    inner.set_display_scheme(display_scheme);
    inner.set_tracked_apps(vec![app_id.to_string()]);
    inner
        .poll_macos_snapshot()
        .0
        .map(|snap| snap.windows)
        .unwrap_or_default()
}

struct SharedTopoState {
    tracked_apps: Vec<String>,
    tracked_dirty: bool,
    display_scheme: WindowDisplaySchemeMode,
    scheme_dirty: bool,
    interaction_seq: u64,
    force_poll: bool,
    stop_requested: bool,
    latest_snapshot: Option<WindowTopologySnapshot>,
    tracked_pids: Vec<u32>,
}

impl Default for SharedTopoState {
    fn default() -> Self {
        Self {
            tracked_apps: Vec::new(),
            tracked_dirty: false,
            display_scheme: WindowDisplaySchemeMode::PhysicalScreen,
            scheme_dirty: false,
            interaction_seq: 0,
            force_poll: false,
            stop_requested: false,
            latest_snapshot: None,
            tracked_pids: Vec::new(),
        }
    }
}

/// macOS 宿主机 [`WindowTopologyMonitor`] 非阻塞后台实现（默认物理屏直采，支持可选虚拟屏隔离）。
pub struct MacosWindowTopologyMonitor {
    shared: Arc<(Mutex<SharedTopoState>, Condvar)>,
    worker: Option<JoinHandle<()>>,
}

impl Default for MacosWindowTopologyMonitor {
    fn default() -> Self {
        Self::new()
    }
}

impl MacosWindowTopologyMonitor {
    /// 创建并启动独立后台拓扑轮询线程（[`Self::poll_topology`] 严格非阻塞）。
    #[must_use]
    pub fn new() -> Self {
        let mut inner = TopologyWorkerInner::new();
        Self::spawn_with_poller_inner(move |tracked_apps, scheme, _interacted, force| {
            if let Some(apps) = tracked_apps {
                inner.set_tracked_apps(apps);
            }
            if let Some(s) = scheme {
                inner.set_display_scheme(s);
            }
            if force {
                inner.force_next_publish = true;
            }
            #[cfg(target_os = "macos")]
            {
                if cfg!(test) {
                    return (None, inner.tracked_pids.clone(), false);
                }
                let (snap, needs_recheck) = inner.poll_macos_snapshot();
                (snap, inner.tracked_pids.clone(), needs_recheck)
            }
            #[cfg(not(target_os = "macos"))]
            {
                inner.force_next_publish = false;
                (None, inner.tracked_pids.clone(), false)
            }
        })
    }

    /// 使用自定义轮询回调启动后台拓扑监控线程（供外置单元测试验证非阻塞轮询、交互补扫与无阻塞 `Drop`）。
    pub fn spawn_with_poller<F>(mut poller: F) -> Self
    where
        F: FnMut(
                Option<Vec<String>>,
                Option<WindowDisplaySchemeMode>,
                bool,
                bool,
            ) -> (Option<WindowTopologySnapshot>, Vec<u32>)
            + Send
            + 'static,
    {
        Self::spawn_with_poller_inner(move |tracked, scheme, interacted, force| {
            let (snap, pids) = poller(tracked, scheme, interacted, force);
            (snap, pids, false)
        })
    }

    fn spawn_with_poller_inner<F>(mut poller: F) -> Self
    where
        F: FnMut(
                Option<Vec<String>>,
                Option<WindowDisplaySchemeMode>,
                bool,
                bool,
            ) -> (Option<WindowTopologySnapshot>, Vec<u32>, bool)
            + Send
            + 'static,
    {
        let shared = Arc::new((Mutex::new(SharedTopoState::default()), Condvar::new()));
        let bg = Arc::clone(&shared);
        let worker = std::thread::Builder::new()
            .name("rc-macos-win-topo".to_string())
            .spawn(move || {
                let mut cadence = PollCadenceScheduler::new();
                let mut last_interaction_seq = 0u64;
                let mut has_tracked_apps = false;
                let (lock, cvar) = &*bg;

                loop {
                    let (tracked_update, scheme_update, interacted, force) = {
                        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                        loop {
                            if guard.stop_requested {
                                return;
                            }
                            let dirty_tracked = guard.tracked_dirty;
                            let dirty_scheme = guard.scheme_dirty;
                            let new_interaction = guard.interaction_seq != last_interaction_seq;
                            let force_now = guard.force_poll;
                            let now = Instant::now();
                            if new_interaction {
                                last_interaction_seq = guard.interaction_seq;
                                if has_tracked_apps
                                    || (dirty_tracked && !guard.tracked_apps.is_empty())
                                {
                                    cadence.on_user_interaction(now);
                                }
                            }
                            if dirty_tracked || dirty_scheme || force_now {
                                let t = dirty_tracked.then(|| {
                                    guard.tracked_dirty = false;
                                    has_tracked_apps = !guard.tracked_apps.is_empty();
                                    guard.tracked_apps.clone()
                                });
                                let s = dirty_scheme.then(|| {
                                    guard.scheme_dirty = false;
                                    guard.display_scheme
                                });
                                let f = std::mem::take(&mut guard.force_poll);
                                break (t, s, new_interaction, f);
                            }

                            if !has_tracked_apps {
                                guard = cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
                                continue;
                            }

                            // 交互仅追加不后推补扫槽，随后正常检查 `should_poll`，彻底杜绝 60–120Hz `MouseMove` 饿死轮询。
                            if cadence.should_poll(now) {
                                break (None, None, new_interaction, false);
                            }
                            let next_due = cadence.next_poll_at(now);
                            let wait = next_due.saturating_duration_since(now);
                            if wait.is_zero() {
                                continue;
                            }
                            let (g, _) = cvar
                                .wait_timeout(guard, wait)
                                .unwrap_or_else(|e| e.into_inner());
                            guard = g;
                        }
                    };

                    if tracked_update.is_some() || scheme_update.is_some() || force {
                        cadence.record_poll(Instant::now());
                    }
                    let (snap_opt, pids, needs_sck_recheck) =
                        poller(tracked_update, scheme_update, interacted, force);
                    if needs_sck_recheck {
                        cadence.schedule_sck_recheck(Instant::now(), SCK_MISS_RECHECK_DELAY);
                    }

                    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                    if guard.stop_requested {
                        return;
                    }
                    guard.tracked_pids = pids;
                    if let Some(snap) = snap_opt {
                        guard.latest_snapshot = Some(snap);
                    }
                }
            })
            .ok();
        Self { shared, worker }
    }
}

impl Drop for MacosWindowTopologyMonitor {
    fn drop(&mut self) {
        self.stop();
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
        let (lock, cvar) = &*self.shared;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if guard.stop_requested {
            return;
        }
        guard.tracked_apps = app_ids.to_vec();
        guard.tracked_dirty = true;
        guard.force_poll = true;
        cvar.notify_all();
    }

    fn set_display_scheme(&mut self, scheme: WindowDisplaySchemeMode) -> Result<(), String> {
        let (lock, cvar) = &*self.shared;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.stop_requested {
            guard.display_scheme = scheme;
            guard.scheme_dirty = true;
            guard.force_poll = true;
            cvar.notify_all();
        }
        Ok(())
    }

    fn notify_user_interaction(&mut self) {
        let (lock, cvar) = &*self.shared;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.stop_requested {
            guard.interaction_seq = guard.interaction_seq.wrapping_add(1);
            cvar.notify_all();
        }
    }

    fn poll_topology(&mut self) -> Option<WindowTopologySnapshot> {
        let (lock, _) = &*self.shared;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if guard.stop_requested {
            return None;
        }
        guard.latest_snapshot.take()
    }

    fn tracked_app_pids(&self) -> Vec<u32> {
        let (lock, _) = &*self.shared;
        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        guard.tracked_pids.clone()
    }

    fn stop(&mut self) {
        #[cfg(target_os = "macos")]
        let _ = crate::window_mode::window_ops::bump_close_queue_generation();
        {
            let (lock, cvar) = &*self.shared;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            guard.stop_requested = true;
            guard.tracked_apps.clear();
            guard.tracked_pids.clear();
            guard.latest_snapshot = None;
            cvar.notify_all();
        }
        // STAB-P0-4：严禁在媒体主循环同步 `join()` 正在执行 AX/SCK 的工作线程；已结束则收割，否则安全 detach。
        if let Some(handle) = self.worker.take() {
            if handle.is_finished() {
                let _ = handle.join();
            }
        }
    }
}
