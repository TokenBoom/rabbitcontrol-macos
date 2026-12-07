//! macOS 四态窗口拓扑状态机、快速签名过滤与 `WindowTopologyMonitor` 实现。
//!
//! 借鉴自 MIT 协议项目 OpenUU（`Copyright (c) 2026 onekb`，`MultiWindowCaptureManager.swift`）：
//! - 常态 **750ms** 巡检 + 用户交互后 **45ms / 140ms / 260ms** 三段补扫；
//! - `CGWindowList` fast-path 签名比对 + `SCShareableContent` 500ms 单点串行缓存；
//! - 完整窗口分类（`Main` / `Secondary` / `Popover` / `Menu` / `Sheet` + `is_overlay_preview`
//!   同父窗大窗对比判定）与父窗归属；
//! - 四态生命周期：`Normal` / `Minimized`（含单例预览窗自动 unminimize）/
//!   `Suppressed`（本地停流压制与 Z-order 复现）/ `OffSpace`（严格过滤 `spaces == []` 幽灵窗）。

#![deny(unsafe_code)]
#![deny(missing_docs)]

use std::collections::{HashMap, HashSet};

use rc_client_core::display_ctrl::{
    WindowKind, WindowTopologyItem, WindowTopologyState, DEFAULT_WINDOW_SCALE_FACTOR,
};
use rc_client_core::window_platform::WindowTopologySnapshot;

use crate::window_mode::ax_lookup::AxRect;
use crate::window_mode::window_ops::is_untitled_or_preview_singleton_title;

#[path = "topology_classify.rs"]
mod classify;

#[path = "topology_monitor.rs"]
mod monitor;

use classify::pick_preferred_primary_window;
pub use classify::{
    detect_overlay_preview, is_capturable_popover_frame, is_main_bundle_process_window,
    is_normal_app_window, resolve_popover_anchor_id, MinimizedWindowState, ObservedWindow,
    PollCadenceScheduler, SckMissRetryTracker, SuppressedWindowState, MAX_CAPTURABLE_POPOVER_LAYER,
    MAX_SCK_MISS_RETRIES, MENU_WINDOW_MIN_LAYER, NORMAL_POLL_INTERVAL,
    POST_INTERACTION_RESCAN_DELAYS_MS,
};
#[cfg(target_os = "macos")]
pub(crate) use monitor::poll_initial_windows_for_app;
pub use monitor::{
    compute_display_scale_factor, compute_display_scale_factor_2d, merge_omitted_cg_windows,
    push_window_fast_signature_entry, resolve_window_scale_factor, should_query_sck_on_screen_only,
    should_refresh_pid_map, DisplayScaleEntry, MacosWindowTopologyMonitor,
    PID_MAP_REFRESH_INTERVAL,
};

/// 纯 Rust 四态拓扑状态机（无 OS 依赖，支持外置单测覆盖全部状态转换）。
#[derive(Debug, Default)]
pub struct TopologyEngine {
    shared_apps: HashSet<String>,
    primary_window_by_bundle: HashMap<String, u32>,
    minimized_windows: HashMap<u32, MinimizedWindowState>,
    suppressed_windows: HashMap<u32, SuppressedWindowState>,
    last_interacted_window_id: u32,
    interaction_seq: u64,
    content_click_seq_by_bundle: HashMap<String, u64>,
    last_signature: Vec<i64>,
    last_items: Vec<WindowTopologyItem>,
    revision: u64,
}

/// 单步拓扑更新产出（含可选新快照与需要宿主执行自动恢复的窗口 ID 列表）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TopologyStepOutput {
    /// 若拓扑较上次有实质变化则返回新快照，否则 `None`。
    pub snapshot: Option<WindowTopologySnapshot>,
    /// 本轮检测到被交互复用、需要宿主机自动 `unminimize + raise` 的窗口 ID 列表。
    pub windows_to_unminimize: Vec<u32>,
}

impl TopologyEngine {
    /// 创建空拓扑状态机。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 更新当前追踪的共享应用集合。
    pub fn set_tracked_apps(&mut self, app_ids: &[String]) {
        self.shared_apps = app_ids.iter().filter(|s| !s.is_empty()).cloned().collect();
        self.primary_window_by_bundle
            .retain(|k, _| self.shared_apps.contains(k));
        self.minimized_windows
            .retain(|_, v| self.shared_apps.contains(&v.bundle_id));
        self.suppressed_windows
            .retain(|_, v| self.shared_apps.contains(&v.bundle_id));
        self.content_click_seq_by_bundle
            .retain(|k, _| self.shared_apps.contains(k));
        self.last_signature.clear();
    }

    /// 记录用户交互（递增交互序号并更新最近交互窗口）。
    pub fn record_user_interaction(&mut self, window_id: u32) {
        if window_id != 0 {
            self.last_interacted_window_id = window_id;
        }
        self.interaction_seq = self.interaction_seq.wrapping_add(1);
    }

    /// 记录指定共享应用内容区点击（用于唤醒最小化/压制的单例预览窗）。
    pub fn record_content_area_click(&mut self, bundle_id: &str) {
        let entry = self
            .content_click_seq_by_bundle
            .entry(bundle_id.to_string())
            .or_insert(0);
        *entry = entry.wrapping_add(1);
    }

    /// 将指定窗口标记为本地停流压制（`Suppressed`）。
    pub fn suppress_window(
        &mut self,
        window_id: u32,
        bundle_id: &str,
        frame: AxRect,
        title: &str,
        memory_usage: i64,
    ) {
        let content_seq = self
            .content_click_seq_by_bundle
            .get(bundle_id)
            .copied()
            .unwrap_or(0);
        self.suppressed_windows.insert(
            window_id,
            SuppressedWindowState {
                bundle_id: bundle_id.to_string(),
                seen_behind_active_window: false,
                last_frame: frame,
                last_title: title.to_string(),
                last_memory_usage: memory_usage,
                suppressed_at_interaction_seq: self.interaction_seq,
                suppressed_at_content_click_seq: content_seq,
            },
        );
        self.last_signature.clear();
    }

    /// 检查快速签名是否与上轮完全一致（一致时可跳过 `SCShareableContent` 查询）。
    #[must_use]
    pub fn matches_fast_signature(&self, sig: &[i64]) -> bool {
        !sig.is_empty() && !self.last_items.is_empty() && self.last_signature == sig
    }

    /// 保存最新快速签名。
    pub fn update_fast_signature(&mut self, sig: Vec<i64>) {
        self.last_signature = sig;
    }

    /// 返回当前最小化窗口表（只读）。
    #[must_use]
    pub fn minimized_windows(&self) -> &HashMap<u32, MinimizedWindowState> {
        &self.minimized_windows
    }

    /// 返回当前压制窗口表（只读）。
    #[must_use]
    pub fn suppressed_windows(&self) -> &HashMap<u32, SuppressedWindowState> {
        &self.suppressed_windows
    }

    /// 返回当前按应用记录的内容区点击计数表（只读，供单测验证退场/取消追踪清理）。
    #[must_use]
    pub fn content_click_seq_by_bundle(&self) -> &HashMap<String, u64> {
        &self.content_click_seq_by_bundle
    }

    /// 基于一轮观测窗口执行四态转换、分类、父窗归属与差异发布。
    pub fn step(&mut self, observed: &[ObservedWindow], force_publish: bool) -> TopologyStepOutput {
        if self.shared_apps.is_empty() {
            self.minimized_windows.clear();
            self.suppressed_windows.clear();
            self.primary_window_by_bundle.clear();
            self.content_click_seq_by_bundle.clear();
            if self.last_items.is_empty() && !force_publish {
                return TopologyStepOutput {
                    snapshot: None,
                    windows_to_unminimize: Vec::new(),
                };
            }
            self.last_items.clear();
            self.revision = self.revision.saturating_add(1);
            return TopologyStepOutput {
                snapshot: Some(WindowTopologySnapshot {
                    revision: self.revision,
                    windows: Vec::new(),
                }),
                windows_to_unminimize: Vec::new(),
            };
        }

        let existing_ids: HashSet<u32> = observed.iter().map(|w| w.window_id).collect();
        self.suppressed_windows
            .retain(|wid, _| existing_ids.contains(wid));

        let windows_to_unminimize = self.reconcile_minimized(observed);
        self.reconcile_suppressed(observed);

        let eligible: Vec<&ObservedWindow> = observed
            .iter()
            .filter(|w| {
                if !self.shared_apps.contains(&w.canonical_bundle_id) {
                    return false;
                }
                if is_normal_app_window(w) {
                    return true;
                }
                w.layer > 0
                    && w.layer < MAX_CAPTURABLE_POPOVER_LAYER
                    && is_capturable_popover_frame(w.frame)
            })
            .collect();

        let mut normal_by_bundle: HashMap<&str, Vec<&ObservedWindow>> = HashMap::new();
        for &w in &eligible {
            if is_normal_app_window(w) {
                normal_by_bundle
                    .entry(w.canonical_bundle_id.as_str())
                    .or_default()
                    .push(w);
            }
        }
        self.elect_primary_windows(&normal_by_bundle);

        let items = self.build_topology_items(&eligible, &normal_by_bundle, &windows_to_unminimize);

        let changed = force_publish || items != self.last_items;
        let snapshot = if changed {
            self.last_items = items.clone();
            self.revision = self.revision.saturating_add(1);
            Some(WindowTopologySnapshot {
                revision: self.revision,
                windows: items,
            })
        } else {
            None
        };

        TopologyStepOutput {
            snapshot,
            windows_to_unminimize,
        }
    }

    fn reconcile_minimized(&mut self, observed: &[ObservedWindow]) -> Vec<u32> {
        let mut seen_minimized = HashSet::new();
        let mut windows_to_unminimize = Vec::new();
        for w in observed {
            if !w.is_minimized {
                continue;
            }
            let primary_id = self
                .primary_window_by_bundle
                .get(&w.canonical_bundle_id)
                .copied();
            let content_seq = self
                .content_click_seq_by_bundle
                .get(&w.canonical_bundle_id)
                .copied()
                .unwrap_or(0);
            if let Some(prev) = self.minimized_windows.get_mut(&w.window_id) {
                let frame_changed = !prev.last_frame.is_empty()
                    && !w.frame.is_empty()
                    && frame_shifted(w.frame, prev.last_frame);
                let title_changed = !w.title.is_empty() && w.title != prev.last_title;
                let mem_changed = w.memory_usage > 0
                    && prev.last_memory_usage > 0
                    && (w.memory_usage - prev.last_memory_usage).abs() > 4096;
                let is_secondary = primary_id.is_some_and(|pid| pid != w.window_id);
                let preview_clicked = is_secondary
                    && is_untitled_or_preview_singleton_title(&w.title, &w.app_name)
                    && content_seq > prev.minimized_at_content_click_seq;
                let interacted = self.interaction_seq > prev.minimized_at_interaction_seq;
                if (interacted
                    && (frame_changed || title_changed || mem_changed || w.is_focused_or_main))
                    || preview_clicked
                {
                    windows_to_unminimize.push(w.window_id);
                    self.minimized_windows.remove(&w.window_id);
                } else {
                    if w.memory_usage > 0 && prev.last_memory_usage == 0 {
                        prev.last_memory_usage = w.memory_usage;
                    }
                    seen_minimized.insert(w.window_id);
                }
            } else {
                self.minimized_windows.insert(
                    w.window_id,
                    MinimizedWindowState {
                        bundle_id: w.canonical_bundle_id.clone(),
                        last_frame: w.frame,
                        last_title: w.title.clone(),
                        last_memory_usage: w.memory_usage,
                        minimized_at_interaction_seq: self.interaction_seq,
                        minimized_at_content_click_seq: content_seq,
                    },
                );
                seen_minimized.insert(w.window_id);
            }
        }
        self.minimized_windows
            .retain(|wid, _| seen_minimized.contains(wid));
        windows_to_unminimize
    }

    fn reconcile_suppressed(&mut self, observed: &[ObservedWindow]) {
        let mut min_active_z_by_bundle: HashMap<&str, i32> = HashMap::new();
        for w in observed {
            if is_normal_app_window(w)
                && !w.is_minimized
                && !self.suppressed_windows.contains_key(&w.window_id)
            {
                let entry = min_active_z_by_bundle
                    .entry(w.canonical_bundle_id.as_str())
                    .or_insert(i32::MAX);
                if w.z_rank < *entry {
                    *entry = w.z_rank;
                }
            }
        }
        let mut unsuppressed = Vec::new();
        for w in observed {
            let Some(state) = self.suppressed_windows.get_mut(&w.window_id) else {
                continue;
            };
            let frame_changed =
                !state.last_frame.is_empty() && frame_shifted(w.frame, state.last_frame);
            let title_changed = !w.title.is_empty() && w.title != state.last_title;
            let interacted = self.interaction_seq > state.suppressed_at_interaction_seq;
            let mem_changed = interacted
                && w.memory_usage > 0
                && state.last_memory_usage > 0
                && (w.memory_usage - state.last_memory_usage).abs() > 4096;
            let primary_id = self
                .primary_window_by_bundle
                .get(&w.canonical_bundle_id)
                .copied();
            let is_secondary = primary_id.is_some_and(|pid| pid != w.window_id);
            let content_seq = self
                .content_click_seq_by_bundle
                .get(&w.canonical_bundle_id)
                .copied()
                .unwrap_or(0);
            let preview_clicked = is_secondary
                && is_untitled_or_preview_singleton_title(&w.title, &w.app_name)
                && content_seq > state.suppressed_at_content_click_seq;

            if frame_changed
                || title_changed
                || mem_changed
                || preview_clicked
                || (interacted && w.is_focused_or_main)
            {
                unsuppressed.push(w.window_id);
                continue;
            }
            if is_normal_app_window(w) {
                if let Some(&active_rank) =
                    min_active_z_by_bundle.get(w.canonical_bundle_id.as_str())
                {
                    if w.z_rank > active_rank {
                        state.seen_behind_active_window = true;
                        state.last_frame = w.frame;
                        state.last_title = w.title.clone();
                        if w.memory_usage > 0 {
                            state.last_memory_usage = w.memory_usage;
                        }
                    } else if state.seen_behind_active_window {
                        unsuppressed.push(w.window_id);
                    }
                }
            }
        }
        for wid in unsuppressed {
            self.suppressed_windows.remove(&wid);
        }
    }

    fn elect_primary_windows(&mut self, normal_by_bundle: &HashMap<&str, Vec<&ObservedWindow>>) {
        self.primary_window_by_bundle
            .retain(|bid, _| normal_by_bundle.contains_key(bid.as_str()));
        for (&bid, cands) in normal_by_bundle {
            let keep_cur = self
                .primary_window_by_bundle
                .get(bid)
                .and_then(|&pid| cands.iter().find(|w| w.window_id == pid).copied());
            let should_elect = match keep_cur {
                Some(cur) => {
                    !is_main_bundle_process_window(&cur.raw_bundle_id, bid)
                        && cands
                            .iter()
                            .any(|w| is_main_bundle_process_window(&w.raw_bundle_id, bid))
                }
                None => true,
            };
            if should_elect {
                if let Some(best) = pick_preferred_primary_window(cands, bid) {
                    self.primary_window_by_bundle
                        .insert(bid.to_string(), best.window_id);
                }
            }
        }
    }

    fn build_topology_items(
        &self,
        eligible: &[&ObservedWindow],
        normal_by_bundle: &HashMap<&str, Vec<&ObservedWindow>>,
        windows_to_unminimize: &[u32],
    ) -> Vec<WindowTopologyItem> {
        let frame_by_id: HashMap<u32, AxRect> =
            eligible.iter().map(|w| (w.window_id, w.frame)).collect();
        let mut parent_by_wid: HashMap<u32, Option<u32>> = HashMap::with_capacity(eligible.len());
        let mut popovers_by_parent: HashMap<u32, Vec<&ObservedWindow>> = HashMap::new();

        for &w in eligible {
            let primary_id = self
                .primary_window_by_bundle
                .get(&w.canonical_bundle_id)
                .copied()
                .unwrap_or(w.window_id);
            let is_normal = is_normal_app_window(w);
            let is_main = is_normal && w.window_id == primary_id;
            let parent_id = if is_main {
                None
            } else if !is_normal {
                let cands = normal_by_bundle
                    .get(w.canonical_bundle_id.as_str())
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let anchor = resolve_popover_anchor_id(
                    w.frame,
                    cands,
                    self.last_interacted_window_id,
                    primary_id,
                );
                if w.layer < MENU_WINDOW_MIN_LAYER {
                    popovers_by_parent.entry(anchor).or_default().push(w);
                }
                Some(anchor)
            } else {
                Some(primary_id)
            };
            parent_by_wid.insert(w.window_id, parent_id);
        }

        let mut items: Vec<WindowTopologyItem> = eligible
            .iter()
            .map(|&w| {
                let primary_id = self
                    .primary_window_by_bundle
                    .get(&w.canonical_bundle_id)
                    .copied()
                    .unwrap_or(w.window_id);
                let is_normal = is_normal_app_window(w);
                let is_main = is_normal && w.window_id == primary_id;
                let parent_window_id = parent_by_wid.get(&w.window_id).copied().flatten();
                let kind = if is_main {
                    WindowKind::Main
                } else if w.is_sheet_ax {
                    WindowKind::Sheet
                } else if is_normal {
                    WindowKind::Secondary
                } else if w.layer >= MENU_WINDOW_MIN_LAYER {
                    WindowKind::Menu
                } else {
                    WindowKind::Popover
                };
                let state = if self.suppressed_windows.contains_key(&w.window_id) {
                    WindowTopologyState::Suppressed
                } else if w.is_minimized && !windows_to_unminimize.contains(&w.window_id) {
                    WindowTopologyState::Minimized
                } else if w.is_off_space {
                    WindowTopologyState::OffSpace
                } else {
                    WindowTopologyState::Normal
                };
                let anchor_frame = parent_window_id
                    .and_then(|pid| frame_by_id.get(&pid).copied())
                    .or_else(|| frame_by_id.get(&primary_id).copied())
                    .unwrap_or(w.frame);
                let (rel_x, rel_y) = if is_main {
                    (0, 0)
                } else {
                    (
                        (w.frame.x - anchor_frame.x).round() as i32,
                        (w.frame.y - anchor_frame.y).round() as i32,
                    )
                };
                let siblings = parent_window_id
                    .and_then(|pid| popovers_by_parent.get(&pid))
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let is_overlay_preview = detect_overlay_preview(w, parent_window_id, siblings);

                WindowTopologyItem {
                    window_id: w.window_id,
                    stream_id: 0,
                    app_id: w.canonical_bundle_id.clone(),
                    parent_window_id,
                    kind,
                    state,
                    rel_x,
                    rel_y,
                    rel_w: w.frame.width.round().max(1.0) as u32,
                    rel_h: w.frame.height.round().max(1.0) as u32,
                    scale_factor: if w.scale_factor == 0 {
                        DEFAULT_WINDOW_SCALE_FACTOR
                    } else {
                        w.scale_factor
                    },
                    title: if w.title.is_empty() {
                        w.app_name.clone()
                    } else {
                        w.title.clone()
                    },
                    z_order: -w.z_rank,
                    resizable: w.resizable && is_normal,
                    is_overlay_preview,
                    live_icon_hash: None,
                    content_inset: None,
                }
            })
            .collect();

        items.sort_by_key(|i| i.window_id);
        items
    }
}

fn frame_shifted(a: AxRect, b: AxRect) -> bool {
    (a.width - b.width).abs() > 2.0
        || (a.height - b.height).abs() > 2.0
        || (a.x - b.x).abs() > 2.0
        || (a.y - b.y).abs() > 2.0
}
