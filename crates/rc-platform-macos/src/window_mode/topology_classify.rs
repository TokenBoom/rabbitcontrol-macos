//! 窗口拓扑分类规则、调度节拍、父窗归属与覆盖预览判定（纯 Rust，由 [`super`] 挂载）。

#![deny(unsafe_code)]
#![deny(missing_docs)]

use std::time::{Duration, Instant};

use crate::window_mode::ax_lookup::AxRect;

/// 常态拓扑轮询周期（750ms）。
pub const NORMAL_POLL_INTERVAL: Duration = Duration::from_millis(750);

/// 交互后三段补扫偏移（45ms / 140ms / 260ms）。
pub const POST_INTERACTION_RESCAN_DELAYS_MS: [u64; 3] = [45, 140, 260];

/// 允许作为可采集弹窗/菜单捕获的最高 `windowLayer`（排除 `kCGDraggingWindowLevel = 500`）。
pub const MAX_CAPTURABLE_POPOVER_LAYER: i32 = 400;

/// 菜单层判定阈值（`NSMenu` 层级通常为 `101`）。
pub const MENU_WINDOW_MIN_LAYER: i32 = 100;

/// 最小化窗口状态记录（用于检测单例预览窗复用并自动 unminimize）。
#[derive(Debug, Clone, PartialEq)]
pub struct MinimizedWindowState {
    /// 所属标准应用 Bundle ID。
    pub bundle_id: String,
    /// 记录时的窗口边界。
    pub last_frame: AxRect,
    /// 记录时的窗口标题。
    pub last_title: String,
    /// 记录时的窗口内存占用。
    pub last_memory_usage: i64,
    /// 最小化时刻的交互序号。
    pub minimized_at_interaction_seq: u64,
    /// 最小化时刻该应用的内容区点击序号。
    pub minimized_at_content_click_seq: u64,
}

/// 本地停流压制窗口状态记录（用于检测 Z-order 复现或交互复用并解除压制）。
#[derive(Debug, Clone, PartialEq)]
pub struct SuppressedWindowState {
    /// 所属标准应用 Bundle ID。
    pub bundle_id: String,
    /// 是否已在 Z-order 中观测到落于同应用其他活跃窗之后。
    pub seen_behind_active_window: bool,
    /// 压制时的窗口边界。
    pub last_frame: AxRect,
    /// 压制时的窗口标题。
    pub last_title: String,
    /// 压制时的窗口内存占用。
    pub last_memory_usage: i64,
    /// 压制时刻的交互序号。
    pub suppressed_at_interaction_seq: u64,
    /// 压制时刻该应用的内容区点击序号。
    pub suppressed_at_content_click_seq: u64,
}

/// 单个输入窗口观测数据（用于纯 Rust 拓扑状态机计算与确定性外置单测）。
#[derive(Debug, Clone, PartialEq)]
pub struct ObservedWindow {
    /// 窗口唯一 ID。
    pub window_id: u32,
    /// 所属进程 PID。
    pub pid: i32,
    /// 原始进程 Bundle ID。
    pub raw_bundle_id: String,
    /// 归属后的标准共享应用 Bundle ID。
    pub canonical_bundle_id: String,
    /// 应用可读名称。
    pub app_name: String,
    /// 窗口标题。
    pub title: String,
    /// 逻辑边界。
    pub frame: AxRect,
    /// 窗口层级。
    pub layer: i32,
    /// Z-order 排名（越小越靠前）。
    pub z_rank: i32,
    /// 缩放密度百分比（`100` / `200`）。
    pub scale_factor: u16,
    /// 是否可调整尺寸。
    pub resizable: bool,
    /// 是否经 AX 确认为标准/对话框窗口。
    pub is_standard_ax: bool,
    /// 是否经 AX 确认为 `AXSheet`。
    pub is_sheet_ax: bool,
    /// 是否处于最小化状态。
    pub is_minimized: bool,
    /// 是否位于非激活 Space（已过滤 `spaces == []` 幽灵窗）。
    pub is_off_space: bool,
    /// 窗口内存占用（用于最小化/压制单例窗复用检测）。
    pub memory_usage: i64,
    /// 当前是否成为所属进程的焦点/主窗。
    pub is_focused_or_main: bool,
}

/// 突发补扫槽去重间距（小于此间隔的两个相邻补扫槽合并，防背靠背双扫）。
const BURST_DEDUP_WINDOW: Duration = Duration::from_millis(20);
/// 突发补扫队列最大长度上限。
const MAX_BURST_DEADLINES: usize = 4;
/// 单个 `CGWindow` 缺失于 `SCShareableContent` 时的最大有界重试次数（防永久不可共享辅助窗无限 XPC 风暴）。
pub const MAX_SCK_MISS_RETRIES: u8 = 3;
/// `SckMissRetryTracker` 追踪表最大容量（按当前在屏窗口集合实时 `retain` 裁剪）。
const MAX_SCK_MISS_TRACKED_WINDOWS: usize = 256;

/// `SCShareableContent` 缺失新窗口的有界重试状态机（纯数据结构，零平台依赖）：
/// - 防止 500ms `sck_cache` 陈旧缓存或 SCK 瞬态滞后毒化 `fast_sig`；
/// - 单窗超过 [`MAX_SCK_MISS_RETRIES`] 次后放行 `fast_sig` 提交，杜绝不可共享辅助窗无限刷新风暴。
#[derive(Debug, Default, Clone)]
pub struct SckMissRetryTracker {
    retries: std::collections::HashMap<u32, u8>,
}

impl SckMissRetryTracker {
    /// 清空追踪状态（如切换追踪应用列表时）。
    pub fn clear(&mut self) {
        self.retries.clear();
    }

    /// 裁剪已离开在屏预期集合的窗口，并判断是否至少存在一个未达重试上限且在容量内的缺失窗口需要立即 `force_refresh`。
    pub fn needs_force_refresh(
        &mut self,
        expected_wids: &std::collections::HashSet<u32>,
        sc_wids: &std::collections::HashSet<u32>,
    ) -> bool {
        self.retries.retain(|wid, _| expected_wids.contains(wid));
        expected_wids.iter().any(|wid| {
            if sc_wids.contains(wid) {
                return false;
            }
            match self.retries.get(wid).copied() {
                Some(count) => count < MAX_SCK_MISS_RETRIES,
                None => self.retries.len() < MAX_SCK_MISS_TRACKED_WINDOWS,
            }
        })
    }

    /// 在（可能已强刷后的）最新 `sc_wids` 上更新重试计数，返回是否仍存在未超上限的缺失窗口（`true` 表示本拍不得提交 `fast_sig`）。
    pub fn reconcile_after_sck(
        &mut self,
        expected_wids: &std::collections::HashSet<u32>,
        sc_wids: &std::collections::HashSet<u32>,
    ) -> bool {
        self.retries.retain(|wid, _| expected_wids.contains(wid));
        let mut has_pending_miss = false;
        for &wid in expected_wids {
            if sc_wids.contains(&wid) {
                self.retries.remove(&wid);
            } else {
                let cur = self.retries.get(&wid).copied().unwrap_or(0);
                if cur < MAX_SCK_MISS_RETRIES
                    && (self.retries.contains_key(&wid)
                        || self.retries.len() < MAX_SCK_MISS_TRACKED_WINDOWS)
                {
                    self.retries.insert(wid, cur.saturating_add(1));
                    has_pending_miss = true;
                }
            }
        }
        has_pending_miss
    }
}

/// 交互补扫调度器（750ms 常态 + 45/140/260ms 交互三段补扫）。
#[derive(Debug, Clone, Default)]
pub struct PollCadenceScheduler {
    last_poll_at: Option<Instant>,
    burst_deadlines: Vec<Instant>,
}

impl PollCadenceScheduler {
    /// 创建默认调度器。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 登记一次用户交互，排入 45ms / 140ms / 260ms 三段补扫时刻；
    /// 严格保留已早于 `now + 45ms` 的待触发槽位，杜绝 60–120Hz `MouseMove` 持续推迟饿死拓扑轮询。
    pub fn on_user_interaction(&mut self, now: Instant) {
        let first_new = now + Duration::from_millis(POST_INTERACTION_RESCAN_DELAYS_MS[0]);
        let earliest_pending = self
            .burst_deadlines
            .first()
            .copied()
            .filter(|&d| d < first_new);
        self.burst_deadlines.clear();
        if let Some(earliest) = earliest_pending {
            self.burst_deadlines.push(earliest);
        }
        for ms in POST_INTERACTION_RESCAN_DELAYS_MS {
            let candidate = now + Duration::from_millis(ms);
            let too_close = self.burst_deadlines.last().is_some_and(|&prev| {
                candidate.saturating_duration_since(prev) < BURST_DEDUP_WINDOW
            });
            if !too_close && self.burst_deadlines.len() < MAX_BURST_DEADLINES {
                self.burst_deadlines.push(candidate);
            }
        }
    }

    /// 追加一次有界短延迟补扫（用于 `SCShareableContent` 瞬态滞后于 `CGWindowList` 时的 80ms 复查）。
    pub fn schedule_sck_recheck(&mut self, now: Instant, delay: Duration) {
        let target = now + delay;
        if self.burst_deadlines.iter().any(|&d| {
            let diff = if d >= target {
                d.saturating_duration_since(target)
            } else {
                target.saturating_duration_since(d)
            };
            diff < BURST_DEDUP_WINDOW
        }) {
            return;
        }
        self.burst_deadlines.push(target);
        self.burst_deadlines.sort_unstable();
        self.burst_deadlines.truncate(MAX_BURST_DEADLINES);
    }

    /// 判断 `now` 时刻是否应当执行一次轮询；若是则消耗全部已到期补扫槽（`rposition` 防慢 XPC 后背靠背双扫）并刷新计时。
    pub fn should_poll(&mut self, now: Instant) -> bool {
        if let Some(pos) = self.burst_deadlines.iter().rposition(|&d| now >= d) {
            self.burst_deadlines.drain(..=pos);
            self.last_poll_at = Some(now);
            return true;
        }
        match self.last_poll_at {
            None => {
                self.last_poll_at = Some(now);
                true
            }
            Some(prev) if now.saturating_duration_since(prev) >= NORMAL_POLL_INTERVAL => {
                self.last_poll_at = Some(now);
                true
            }
            Some(_) => false,
        }
    }

    /// 记录一次已执行的轮询时刻（排空已到期补扫槽并刷新常态节拍，避免强制/脏标重扫后紧跟 0ms 双扫）。
    pub fn record_poll(&mut self, now: Instant) {
        if let Some(pos) = self.burst_deadlines.iter().rposition(|&d| now >= d) {
            self.burst_deadlines.drain(..=pos);
        }
        self.last_poll_at = Some(now);
    }

    /// 返回距离 `now` 最近的下一次应轮询时刻（供后台拓扑线程精准 `Condvar::wait_timeout`）。
    #[must_use]
    pub fn next_poll_at(&self, now: Instant) -> Instant {
        let normal_due = match self.last_poll_at {
            None => now,
            Some(prev) => prev + NORMAL_POLL_INTERVAL,
        };
        match self.burst_deadlines.first().copied() {
            Some(burst) => burst.min(normal_due),
            None => normal_due,
        }
    }
}

/// 判定矩形是否满足可采集浮动弹窗/菜单最小尺寸（兼容 ~52×26pt 右键菜单）。
#[must_use]
pub fn is_capturable_popover_frame(frame: AxRect) -> bool {
    frame.width >= 42.0 && frame.height >= 22.0 && (frame.width >= 50.0 || frame.height >= 36.0)
}

/// 判断窗口是否为主/次普通应用窗（含置顶大预览窗与 AX 标准窗/跨 Space 正常窗）。
#[must_use]
pub fn is_normal_app_window(win: &ObservedWindow) -> bool {
    if win.frame.width < 140.0 || win.frame.height < 120.0 {
        return false;
    }
    if win.layer == 0 {
        return true;
    }
    if win.layer > 0 && win.layer <= 25 {
        if win.is_standard_ax || win.is_off_space {
            return true;
        }
        if win.frame.width >= 520.0 && win.frame.height >= 480.0 {
            return true;
        }
    }
    false
}

/// 判断窗口是否属于主 Bundle 进程（而非 `AppEx`/Helper 子进程）。
#[must_use]
pub fn is_main_bundle_process_window(raw_bundle_id: &str, canonical_bundle_id: &str) -> bool {
    !raw_bundle_id.is_empty()
        && !raw_bundle_id.to_ascii_lowercase().contains("appex")
        && raw_bundle_id == canonical_bundle_id
}

/// 计算单帧 `is_overlay_preview`：当同父窗存在面积显著更大的其他 `Popover` 时，
/// 较小的浮动悬停预览窗（如表情/贴纸悬停预览）判定为覆盖预览窗（控制端置 `ignoresMouseEvents = true`）。
#[must_use]
pub fn detect_overlay_preview(
    candidate: &ObservedWindow,
    parent_id: Option<u32>,
    same_parent_popovers: &[&ObservedWindow],
) -> bool {
    if parent_id.is_none()
        || is_normal_app_window(candidate)
        || candidate.layer >= MENU_WINDOW_MIN_LAYER
    {
        return false;
    }
    let cand_area = candidate.frame.area();
    if cand_area <= 0.0 {
        return false;
    }
    same_parent_popovers.iter().any(|other| {
        if other.window_id == candidate.window_id {
            return false;
        }
        let other_area = other.frame.area();
        let strictly_larger = other_area > cand_area * 1.15
            && other.frame.width >= candidate.frame.width * 0.9
            && other.frame.height >= candidate.frame.height * 0.9;
        strictly_larger && candidate.layer >= other.layer
    })
}

/// 确定浮动弹窗/菜单的锚点父窗口 ID。
#[must_use]
pub fn resolve_popover_anchor_id(
    popover_frame: AxRect,
    candidates: &[&ObservedWindow],
    last_interacted_wid: u32,
    fallback_primary_id: u32,
) -> u32 {
    if candidates.is_empty() {
        return fallback_primary_id;
    }
    let ox = popover_frame.min_x();
    let oy = popover_frame.min_y();
    let cx = popover_frame.mid_x();
    let cy = popover_frame.mid_y();

    if last_interacted_wid != 0 {
        if let Some(interacted) = candidates
            .iter()
            .find(|c| c.window_id == last_interacted_wid)
        {
            let expanded = interacted.frame.inset_by(-140.0, -140.0);
            if expanded.contains_point(ox, oy) || expanded.contains_point(cx, cy) {
                return interacted.window_id;
            }
        }
    }

    let mut sorted: Vec<&ObservedWindow> = candidates.to_vec();
    sorted.sort_by_key(|c| c.z_rank);
    if let Some(hit) = sorted.into_iter().find(|c| {
        let expanded = c.frame.inset_by(-80.0, -80.0);
        expanded.contains_point(ox, oy) || expanded.contains_point(cx, cy)
    }) {
        return hit.window_id;
    }

    if last_interacted_wid != 0
        && candidates
            .iter()
            .any(|c| c.window_id == last_interacted_wid)
    {
        return last_interacted_wid;
    }
    fallback_primary_id
}

pub(super) fn pick_preferred_primary_window<'a>(
    candidates: &[&'a ObservedWindow],
    canonical_bundle_id: &str,
) -> Option<&'a ObservedWindow> {
    candidates.iter().copied().max_by(|a, b| {
        let a_main = is_main_bundle_process_window(&a.raw_bundle_id, canonical_bundle_id);
        let b_main = is_main_bundle_process_window(&b.raw_bundle_id, canonical_bundle_id);
        a_main
            .cmp(&b_main)
            .then_with(|| {
                let a_exact = !a.app_name.is_empty() && a.title.trim() == a.app_name.trim();
                let b_exact = !b.app_name.is_empty() && b.title.trim() == b.app_name.trim();
                a_exact.cmp(&b_exact)
            })
            .then_with(|| {
                a.frame
                    .area()
                    .partial_cmp(&b.frame.area())
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
    })
}
