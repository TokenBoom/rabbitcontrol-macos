//! macOS 窗口安全缩放、聚焦、安全关窗与虚拟屏迁移/紧急救窗操作。
//!
//! 借鉴自 MIT 协议项目 OpenUU（`Copyright (c) 2026 onekb`，`AXWindowLookup.swift` /
//! `MultiWindowCaptureManager.swift`）：
//! - `resize_window`：仅放行 `layer <= 25` 且 `kAXSize` 可写窗口；最小 `160×120`；
//!   变化 `< 4pt` 忽略；溢出显示区时先移 `kAXPosition` 再设 `kAXSize`；
//! - `close_window_safely`：无边框单例预览窗先激活发 `Esc` 校验 → `AXCloseButton` →
//!   严格校验 `kAXFocusedWindow == wid`（绝不回退 `kAXMainWindow`）后才允许 `Cmd+W`；
//! - 虚拟屏迁移严守「仅主窗迁入成功才迁子窗」铁律，提供 `rescue_all_windows_to_main`
//!   与屏外窗口自动救回主屏安全区能力。

#![deny(unsafe_code)]
#![deny(missing_docs)]

use rc_client_core::display_ctrl::{MIN_WINDOW_RESIZE_HEIGHT, MIN_WINDOW_RESIZE_WIDTH};

use crate::window_mode::ax_lookup::AxRect;

#[cfg(target_os = "macos")]
#[path = "window_ops_macos.rs"]
mod imp;

#[cfg(target_os = "macos")]
pub(crate) use imp::rescue_offscreen_window_to_physical;
#[cfg(target_os = "macos")]
pub use imp::{
    close_window_safely, focus_window, move_app_windows_to_virtual_display,
    rescue_all_windows_to_main, rescue_app_windows_to_main, resize_window,
};

/// 允许通过 `resize_window` 缩放的最大窗口层级（含普通窗与置顶预览窗，排除弹窗/菜单）。
pub const MAX_RESIZABLE_WINDOW_LAYER: i32 = 25;

/// 忽略微小抖动缩放的阈值（逻辑点）。
pub const MIN_RESIZE_DELTA_PT: f64 = 4.0;

/// 窗口缩放规划输出（纯 Rust 可单测）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ResizePlan {
    /// 尺寸与位置变化均 `< 4pt`，跳过无意义 AX 写入。
    NoOp,
    /// 执行缩放；若 `move_position_first` 为 `Some`，必须先写 `kAXPosition` 再写 `kAXSize`。
    Apply {
        /// 需前置调整的目标左上角坐标（显式指定或防溢出回退）。
        move_position_first: Option<(f64, f64)>,
        /// 目标逻辑尺寸（已钳制 `>= 160×120`）。
        set_size: (f64, f64),
    },
}

/// 纯 Rust 缩放前置校验与防溢出规划器。
#[allow(clippy::too_many_arguments)]
pub fn plan_window_resize(
    layer: i32,
    size_settable: bool,
    current_frame: AxRect,
    req_width: u32,
    req_height: u32,
    req_x: Option<i32>,
    req_y: Option<i32>,
    display_bounds: Option<AxRect>,
) -> Result<ResizePlan, String> {
    if !(0..=MAX_RESIZABLE_WINDOW_LAYER).contains(&layer) {
        return Err(format!(
            "窗口层级 layer={layer} 超出允许缩放范围 0..={MAX_RESIZABLE_WINDOW_LAYER}"
        ));
    }
    if !size_settable {
        return Err("目标窗口 kAXSize 属性不可写".to_string());
    }

    let mut target_w = f64::from(req_width.max(MIN_WINDOW_RESIZE_WIDTH));
    let mut target_h = f64::from(req_height.max(MIN_WINDOW_RESIZE_HEIGHT));
    let mut target_x = req_x.map(f64::from).unwrap_or(current_frame.x);
    let mut target_y = req_y.map(f64::from).unwrap_or(current_frame.y);

    if let Some(disp) = display_bounds {
        if !disp.is_empty() {
            target_w = target_w.min(disp.width.max(f64::from(MIN_WINDOW_RESIZE_WIDTH)));
            target_h = target_h.min(disp.height.max(f64::from(MIN_WINDOW_RESIZE_HEIGHT)));
            if target_x + target_w > disp.max_x() {
                target_x = (disp.max_x() - target_w).max(disp.min_x());
            }
            if target_y + target_h > disp.max_y() {
                target_y = (disp.max_y() - target_h).max(disp.min_y());
            }
            if target_x < disp.min_x() {
                target_x = disp.min_x();
            }
            if target_y < disp.min_y() {
                target_y = disp.min_y();
            }
        }
    }

    let size_changed = (target_w - current_frame.width).abs() >= MIN_RESIZE_DELTA_PT
        || (target_h - current_frame.height).abs() >= MIN_RESIZE_DELTA_PT;
    let pos_changed = (target_x - current_frame.x).abs() >= MIN_RESIZE_DELTA_PT
        || (target_y - current_frame.y).abs() >= MIN_RESIZE_DELTA_PT;

    if !size_changed && !pos_changed {
        return Ok(ResizePlan::NoOp);
    }

    let move_position_first = if pos_changed {
        Some((target_x, target_y))
    } else {
        None
    };

    Ok(ResizePlan::Apply {
        move_position_first,
        set_size: (target_w, target_h),
    })
}

/// 安全关窗步骤枚举（供纯 Rust 决策机与真机关窗共用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseStep {
    /// 激活窗口并发送 `Esc`（仅用于无关闭按钮的无边框单例预览窗）。
    EscapePreview,
    /// 按下窗口自身 `AXCloseButton`。
    PressCloseButton,
    /// 仅当严格校验 `kAXFocusedWindow == target_wid` 时发送 `Cmd+W`。
    CommandWIfFocused,
}

/// 生成安全关窗的有序步骤序列（纯 Rust 可单测）。
#[must_use]
pub fn plan_close_steps(
    has_close_button: bool,
    is_borderless_preview: bool,
    focused_matches_target: bool,
) -> Vec<CloseStep> {
    let mut steps = Vec::with_capacity(3);
    if is_borderless_preview {
        steps.push(CloseStep::EscapePreview);
    }
    if has_close_button {
        steps.push(CloseStep::PressCloseButton);
    }
    if focused_matches_target {
        steps.push(CloseStep::CommandWIfFocused);
    }
    steps
}

/// 判断给定窗口标题是否属于微信/系统无标题单例预览窗（供最小化自动恢复与安全关窗复用）。
#[must_use]
pub fn is_untitled_or_preview_singleton_title(raw_title: &str, app_name: &str) -> bool {
    let trimmed = raw_title.trim();
    if trimmed.is_empty() {
        return true;
    }
    if !app_name.is_empty() && trimmed == app_name.trim() {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    lower == "wechat"
        || trimmed == "微信"
        || trimmed == "预览"
        || trimmed == "图片查看"
        || trimmed == "图片查看器"
}

/// 计算指定显示器的救窗安全区域（避开菜单栏与边缘）。
#[must_use]
pub fn compute_display_safe_area(display: AxRect) -> AxRect {
    AxRect::new(
        display.min_x() + 24.0,
        display.min_y() + 44.0,
        (display.width - 48.0).max(200.0),
        (display.height - 68.0).max(160.0),
    )
}

/// 判断窗口是否至少 25% 面积或中心点落在给定显示器矩形内。
#[must_use]
pub fn is_window_on_display(win_frame: AxRect, display: AxRect) -> bool {
    if win_frame.is_empty() || display.is_empty() {
        return false;
    }
    if display.contains_point(win_frame.mid_x(), win_frame.mid_y()) {
        return true;
    }
    let win_area = win_frame.area().max(1.0);
    win_frame
        .intersection(display)
        .is_some_and(|inter| inter.area() / win_area >= 0.25)
}

/// 规划将屏外/虚拟屏窗口救回目标显示器安全区的新尺寸（可选）与级联位置。
#[must_use]
pub fn plan_rescue_placement(
    win_frame: AxRect,
    anchor_display: AxRect,
    cascade_index: usize,
) -> (Option<(f64, f64)>, (f64, f64)) {
    let safe = compute_display_safe_area(anchor_display);
    let mut target_w = win_frame.width.max(f64::from(MIN_WINDOW_RESIZE_WIDTH));
    let mut target_h = win_frame.height.max(f64::from(MIN_WINDOW_RESIZE_HEIGHT));
    let resized = if target_w > safe.width || target_h > safe.height {
        target_w = target_w.min(safe.width);
        target_h = target_h.min(safe.height);
        Some((target_w, target_h))
    } else {
        None
    };

    let cascade = f64::from((cascade_index % 8) as u32) * 28.0;
    let max_x = (safe.max_x() - target_w).max(safe.min_x());
    let max_y = (safe.max_y() - target_h).max(safe.min_y());
    let target_x = (safe.min_x() + 60.0 + cascade).clamp(safe.min_x(), max_x);
    let target_y = (safe.min_y() + 40.0 + cascade).clamp(safe.min_y(), max_y);
    (resized, (target_x, target_y))
}

/// 纯 Rust 虚拟屏批量迁移决策器（严守「仅主窗迁入成功才迁子窗」铁律）。
///
/// `move_fn(window_id)` 返回该窗口是否已成功迁入虚拟屏。
pub fn migrate_app_windows_with_primary_guard<F>(
    primary_window_id: u32,
    child_window_ids: &[u32],
    mut move_fn: F,
) -> usize
where
    F: FnMut(u32) -> bool,
{
    if primary_window_id == 0 {
        return 0;
    }
    if !move_fn(primary_window_id) {
        return 0;
    }
    let mut moved = 1usize;
    for &cid in child_window_ids {
        if cid != 0 && cid != primary_window_id && move_fn(cid) {
            moved += 1;
        }
    }
    moved
}
