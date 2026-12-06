//! macOS Accessibility (`AXUIElement`) 四路并集窗口查找与精确匹配。
//!
//! 借鉴自 MIT 协议项目 OpenUU（`Copyright (c) 2026 onekb`，`AXWindowLookup.swift`）：
//! - 四路并集枚举：`kAXWindows` ∪ `kAXChildren(Window)` ∪ `kAXMainWindow` ∪ `kAXFocusedWindow`
//!   （以 `CFEqual` 去重），覆盖未聚焦/最小化/浮动 `NSPanel`/Qt 预览窗；
//! - `find(pid, wid, frame)` 仅允许 `_AXUIElementGetWindow` 精确命中或 4 边 `< 3pt` 命中，
//!   **严禁回退 `windows[0]` 或 `kAXMainWindow`**；
//! - `focused_window_id(pid)` 严格只查 `kAXFocusedWindow`（绝不回退 `kAXMainWindow`），
//!   供安全关窗 `Cmd+W` 前置校验使用。

#![deny(unsafe_code)]
#![deny(missing_docs)]

#[cfg(target_os = "macos")]
#[path = "ax_lookup_macos.rs"]
mod imp;

#[cfg(target_os = "macos")]
#[path = "cg_windows_macos.rs"]
mod cg_imp;

#[cfg(target_os = "macos")]
pub use cg_imp::{
    cg_bounds, cg_window_info_single, has_other_normal_on_screen_window, is_window_on_screen,
    list_cg_windows,
};
#[cfg(target_os = "macos")]
pub use imp::{
    activate_process, all_windows, ax_bool_attr, ax_element_list_attr, ax_is_process_trusted,
    ax_string_attr, ax_url_path_attr, classify_window_subrole, find, focused_or_main_window_id,
    focused_window_id, frame, has_close_button, is_app_hidden, is_minimized, is_sheet_window,
    is_size_settable, is_standard_or_dialog_window, press_close_button, raise, set_app_hidden,
    set_position, set_size, title, unminimize, window_id, AxElement, AX_MESSAGING_TIMEOUT_SECS,
};

#[cfg(not(target_os = "macos"))]
/// 非 macOS 平台上的无权限查询桩。
#[must_use]
pub fn ax_is_process_trusted() -> bool {
    false
}

/// AX 严格四边匹配容差（逻辑点，严格小于 `3.0pt`）。
pub const AX_FRAME_MATCH_TOLERANCE_PT: f64 = 3.0;

/// 跨平台逻辑矩形（左上角原点，与 CoreGraphics / SCK / AX 坐标一致）。
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct AxRect {
    /// 左上角 X 坐标（点）。
    pub x: f64,
    /// 左上角 Y 坐标（点）。
    pub y: f64,
    /// 宽度（点）。
    pub width: f64,
    /// 高度（点）。
    pub height: f64,
}

impl AxRect {
    /// 构造逻辑矩形。
    #[must_use]
    pub const fn new(x: f64, y: f64, width: f64, height: f64) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    /// 矩形左边界 X。
    #[must_use]
    pub fn min_x(self) -> f64 {
        self.x
    }

    /// 矩形上边界 Y。
    #[must_use]
    pub fn min_y(self) -> f64 {
        self.y
    }

    /// 矩形右边界 X。
    #[must_use]
    pub fn max_x(self) -> f64 {
        self.x + self.width
    }

    /// 矩形下边界 Y。
    #[must_use]
    pub fn max_y(self) -> f64 {
        self.y + self.height
    }

    /// 矩形中心 X。
    #[must_use]
    pub fn mid_x(self) -> f64 {
        self.x + self.width * 0.5
    }

    /// 矩形中心 Y。
    #[must_use]
    pub fn mid_y(self) -> f64 {
        self.y + self.height * 0.5
    }

    /// 面积（宽或高非正时为 `0.0`）。
    #[must_use]
    pub fn area(self) -> f64 {
        if self.is_empty() {
            0.0
        } else {
            self.width * self.height
        }
    }

    /// 是否为空矩形（宽或高 `<= 0`）。
    #[must_use]
    pub fn is_empty(self) -> bool {
        self.width <= 0.0 || self.height <= 0.0
    }

    /// 判断点 `(px, py)` 是否落在矩形内。
    #[must_use]
    pub fn contains_point(self, px: f64, py: f64) -> bool {
        !self.is_empty()
            && px >= self.min_x()
            && px <= self.max_x()
            && py >= self.min_y()
            && py <= self.max_y()
    }

    /// 返回按 `(dx, dy)` 内缩（负值为外扩）后的矩形。
    #[must_use]
    pub fn inset_by(self, dx: f64, dy: f64) -> Self {
        Self {
            x: self.x + dx,
            y: self.y + dy,
            width: (self.width - 2.0 * dx).max(0.0),
            height: (self.height - 2.0 * dy).max(0.0),
        }
    }

    /// 计算与另一个矩形的交集，无交集时返回 `None`。
    #[must_use]
    pub fn intersection(self, other: Self) -> Option<Self> {
        if self.is_empty() || other.is_empty() {
            return None;
        }
        let x1 = self.min_x().max(other.min_x());
        let y1 = self.min_y().max(other.min_y());
        let x2 = self.max_x().min(other.max_x());
        let y2 = self.max_y().min(other.max_y());
        if x2 > x1 && y2 > y1 {
            Some(Self::new(x1, y1, x2 - x1, y2 - y1))
        } else {
            None
        }
    }

    /// 严格四边（`min_x`、`min_y`、`width`、`height`）容差匹配（严格 `< tolerance`）。
    #[must_use]
    pub fn matches_within_pt(self, other: Self, tolerance: f64) -> bool {
        (self.x - other.x).abs() < tolerance
            && (self.y - other.y).abs() < tolerance
            && (self.width - other.width).abs() < tolerance
            && (self.height - other.height).abs() < tolerance
    }
}

/// 纯 Rust AX 窗口候选描述（用于可单测的严格匹配核心）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AxWindowCandidate {
    /// 通过 `_AXUIElementGetWindow` 提取的精确窗口 ID（缺失时为 `None`）。
    pub window_id: Option<u32>,
    /// 通过 `kAXPosition` + `kAXSize` 读取的逻辑矩形（不可读时为 `None`）。
    pub frame: Option<AxRect>,
}

/// 严格匹配 AX 窗口候选索引（先精确 `window_id`，再严格 4 边 `< 3pt`；严禁回退 `windows[0]`）。
#[must_use]
pub fn match_window_candidate(
    candidates: &[AxWindowCandidate],
    target_wid: u32,
    target_frame: Option<AxRect>,
) -> Option<usize> {
    if target_wid != 0 {
        if let Some(idx) = candidates
            .iter()
            .position(|c| c.window_id == Some(target_wid))
        {
            return Some(idx);
        }
    }
    let expected = target_frame?;
    candidates.iter().position(|c| {
        c.frame
            .is_some_and(|f| f.matches_within_pt(expected, AX_FRAME_MATCH_TOLERANCE_PT))
    })
}

/// `CGWindowListCopyWindowInfo` 单条窗口信息快照（与 Z-order 顺序一致，索引越小越靠前）。
#[derive(Debug, Clone, PartialEq)]
pub struct CgWindowRecord {
    /// `kCGWindowNumber`。
    pub window_id: u32,
    /// `kCGWindowOwnerPID`。
    pub owner_pid: i32,
    /// `kCGWindowLayer`。
    pub layer: i32,
    /// `kCGWindowAlpha`。
    pub alpha: f64,
    /// `kCGWindowBounds`。
    pub bounds: AxRect,
    /// `kCGWindowName`。
    pub name: String,
    /// `kCGWindowOwnerName`。
    pub owner_name: String,
    /// `kCGWindowMemoryUsage`。
    pub memory_usage: i64,
}
