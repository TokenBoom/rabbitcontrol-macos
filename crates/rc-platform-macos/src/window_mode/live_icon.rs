//! 单并发动态 Dock 图标抓取与纯 Rust 玻璃托盘去背归一化算法。
//!
//! 借鉴自 MIT 协议项目 OpenUU（`Copyright (c) 2026 onekb`，`LiveDockIconExtractor.swift`）：
//! - 全进程单并发（`<= 1` 互斥锁保护）SCK 截取 Dock Tile，避免与全屏采集争用 `replayd`；
//! - 纯 Rust 实现 8 角点采样 + 四边 4-邻域 BFS 剥离半透明玻璃托盘背景 +
//!   1px 抗锯齿边缘柔化 + 紧密裁剪校验 + 82% 主体居中 `128×128` PNG 归一化；
//! - Dock 自动隐藏、无辅助功能权限或 SCK 截屏不可用时，无缝回退 `NSWorkspace.icon(forFile:)`。

#![allow(unsafe_code)]
#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::undocumented_unsafe_blocks)]
#![deny(missing_docs)]

use std::collections::VecDeque;

#[cfg(not(target_os = "macos"))]
use rc_client_core::window_platform::LiveWindowIcon;

use crate::window_mode::ax_lookup::AxRect;
use crate::window_mode::catalog::encode_rgba_to_png;

/// 归一化输出画布中图标主体占比（82%，与 `NSRunningApplication.icon` 视觉比例一致）。
pub const ICON_NORMALIZED_BODY_RATIO: f64 = 0.82;

/// Dock 图标栏中运行中应用 Tile 元数据（供 4 级匹配与单测复用）。
#[derive(Debug, Clone, PartialEq)]
pub struct DockTileInfo {
    /// Tile 标题（`kAXTitle`）。
    pub title: String,
    /// Tile 指向的应用包路径（`kAXURL`）。
    pub bundle_path: Option<String>,
    /// Tile 全局逻辑矩形（`kAXPosition` + `kAXSize`）。
    pub frame: AxRect,
}

fn is_generic_helper_name(value: &str, primary_app_name: &str) -> bool {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower == "wechatappex" || lower == "wechatappex helper" {
        return true;
    }
    !primary_app_name.is_empty() && trimmed.eq_ignore_ascii_case(primary_app_name.trim())
}

/// 4 级优先级 Dock Tile 匹配（避免误命中宿主主应用自身的 Dock Tile）。
#[must_use]
pub fn match_dock_tile<'a>(
    tiles: &'a [DockTileInfo],
    window_title: &str,
    app_name: &str,
    app_localized_name: &str,
    app_bundle_path: Option<&str>,
    primary_app_name: &str,
    primary_bundle_path: Option<&str>,
) -> Option<&'a DockTileInfo> {
    if tiles.is_empty() {
        return None;
    }

    let mut candidates: Vec<&str> = Vec::new();
    for raw in [window_title, app_localized_name, app_name] {
        let trimmed = raw.trim();
        if !is_generic_helper_name(trimmed, primary_app_name)
            && !candidates.iter().any(|c| c.eq_ignore_ascii_case(trimmed))
        {
            candidates.push(trimmed);
        }
    }

    let is_diff_from_primary = match (app_bundle_path, primary_bundle_path) {
        (Some(a), Some(p)) => a != p,
        (Some(_), None) => true,
        (None, _) => false,
    };

    // Tier 1：标题精确匹配 + bundlePath 精确匹配。
    if let Some(app_path) = app_bundle_path {
        if !candidates.is_empty() {
            if let Some(hit) = tiles.iter().find(|t| {
                t.bundle_path.as_deref() == Some(app_path)
                    && candidates.iter().any(|c| c.eq_ignore_ascii_case(&t.title))
            }) {
                return Some(hit);
            }
        }
    }

    // Tier 2：非通用标题精确匹配（跳过主应用自身 Tile）。
    if !candidates.is_empty() {
        if let Some(hit) = tiles.iter().find(|t| {
            if t.title.is_empty() {
                return false;
            }
            if is_diff_from_primary
                && primary_bundle_path.is_some()
                && t.bundle_path.as_deref() == primary_bundle_path
            {
                return false;
            }
            candidates.iter().any(|c| c.eq_ignore_ascii_case(&t.title))
        }) {
            return Some(hit);
        }
    }

    // Tier 3：同 Helper bundlePath 内标题包含匹配。
    if let Some(app_path) = app_bundle_path {
        if !candidates.is_empty() {
            if let Some(hit) = tiles.iter().find(|t| {
                if t.bundle_path.as_deref() != Some(app_path) || t.title.is_empty() {
                    return false;
                }
                let tl = t.title.to_ascii_lowercase();
                candidates.iter().any(|c| {
                    let cl = c.to_ascii_lowercase();
                    cl.contains(&tl) || tl.contains(&cl)
                })
            }) {
                return Some(hit);
            }
        }
    }

    // Tier 4：同 Helper bundlePath 下唯一运行中的 Tile。
    if is_diff_from_primary {
        if let Some(app_path) = app_bundle_path {
            let mut same = tiles
                .iter()
                .filter(|t| t.bundle_path.as_deref() == Some(app_path));
            if let (Some(first), None) = (same.next(), same.next()) {
                return Some(first);
            }
        }
    }

    None
}

/// 根据 Dock 停靠方向（底/左/右）提取图标正方形区域，并校验屏幕上可见比例 `>= 80%`。
#[must_use]
pub fn compute_visible_icon_square(tile_frame: AxRect, display_bounds: AxRect) -> Option<AxRect> {
    if tile_frame.width < 20.0 || tile_frame.height < 20.0 {
        return None;
    }
    let icon_square = if tile_frame.height >= tile_frame.width {
        let side = tile_frame.width;
        AxRect::new(tile_frame.min_x(), tile_frame.min_y(), side, side)
    } else if tile_frame.mid_x() < display_bounds.mid_x() {
        let side = tile_frame.height;
        AxRect::new(tile_frame.max_x() - side, tile_frame.min_y(), side, side)
    } else {
        let side = tile_frame.height;
        AxRect::new(tile_frame.min_x(), tile_frame.min_y(), side, side)
    };

    let visible = icon_square.intersection(display_bounds)?;
    let total = icon_square.area().max(1.0);
    if (visible.area() / total) < 0.80 {
        return None;
    }
    Some(icon_square)
}

#[inline]
fn read_unpremul(pixels: &[u8], w: usize, x: usize, y: usize) -> (i32, i32, i32, i32) {
    let idx = (y * w + x) * 4;
    let a = i32::from(pixels[idx + 3]);
    if a == 0 {
        return (0, 0, 0, 0);
    }
    let r = (i32::from(pixels[idx]) * 255 / a).min(255);
    let g = (i32::from(pixels[idx + 1]) * 255 / a).min(255);
    let b = (i32::from(pixels[idx + 2]) * 255 / a).min(255);
    (r, g, b, a)
}

/// 纯 Rust 8 角点采样 + 四边 4-邻域 BFS 剥离玻璃托盘背景 + 1px 边缘柔化 + 82% 居中归一化。
///
/// 输入 `premultiplied_rgba` 为预乘 RGBA8 像素缓冲（宽高须 `>= 24`）；
/// 输出为直通（unpremultiplied）RGBA8 的 `target_size × target_size` 图像缓冲。
#[must_use]
pub fn strip_dock_backdrop_and_normalize_rgba(
    premultiplied_rgba: &[u8],
    width: u32,
    height: u32,
    target_size: u32,
) -> Option<Vec<u8>> {
    let w = width as usize;
    let h = height as usize;
    let t = target_size as usize;
    if w < 24 || h < 24 || t < 16 || premultiplied_rgba.len() != w.checked_mul(h)?.checked_mul(4)? {
        return None;
    }

    let mut pixels = premultiplied_rgba.to_vec();

    // 1. 8 角点采样（底部 4 点优先捕获玻璃托盘背景，顶部 4 点作为兜底）。
    let corner_coords = [
        (1usize, h - 2),
        (2, h - 2),
        (w - 2, h - 2),
        (w - 3, h - 2),
        (1, 1),
        (2, 1),
        (w - 2, 1),
        (w - 3, 1),
    ];
    let non_transparent: Vec<(i32, i32, i32, i32)> = corner_coords
        .iter()
        .map(|&(x, y)| read_unpremul(&pixels, w, x, y))
        .filter(|p| p.3 > 16)
        .collect();

    if !non_transparent.is_empty() {
        let bottom_samples: Vec<(i32, i32, i32, i32)> = corner_coords[..4]
            .iter()
            .map(|&(x, y)| read_unpremul(&pixels, w, x, y))
            .filter(|p| p.3 > 16)
            .collect();
        let ref_samples = if bottom_samples.is_empty() {
            &non_transparent
        } else {
            &bottom_samples
        };
        let n = ref_samples.len() as i32;
        let ref_r = ref_samples.iter().map(|p| p.0).sum::<i32>() / n;
        let ref_g = ref_samples.iter().map(|p| p.1).sum::<i32>() / n;
        let ref_b = ref_samples.iter().map(|p| p.2).sum::<i32>() / n;
        let ref_a = ref_samples.iter().map(|p| p.3).sum::<i32>() / n;

        let max_spread = ref_samples
            .iter()
            .map(|p| {
                (p.0 - ref_r).abs()
                    + (p.1 - ref_g).abs()
                    + (p.2 - ref_b).abs()
                    + (p.3 - ref_a).abs()
            })
            .max()
            .unwrap_or(999);

        let should_flood_strip = ref_a < 225 || max_spread <= 60;
        if should_flood_strip {
            let mut visited = vec![0u8; w * h];
            let mut queue = VecDeque::with_capacity(w * 4 + h * 4);
            let mut removed_positions = Vec::new();

            let is_shelf = |pixels: &[u8], x: usize, y: usize| -> bool {
                let (r, g, b, a) = read_unpremul(pixels, w, x, y);
                if a <= 20 {
                    return true;
                }
                let color_dist = (r - ref_r).abs() + (g - ref_g).abs() + (b - ref_b).abs();
                if ref_a <= 205 && a <= (ref_a + 32).min(195) && color_dist <= 105 {
                    return true;
                }
                (a - ref_a).abs() <= 38 && color_dist <= 78
            };

            let try_enqueue = |x: usize,
                               y: usize,
                               pixels: &[u8],
                               visited: &mut [u8],
                               queue: &mut VecDeque<usize>| {
                let pos = y * w + x;
                if visited[pos] == 0 && is_shelf(pixels, x, y) {
                    visited[pos] = 1;
                    queue.push_back(pos);
                }
            };

            for x in 0..w {
                try_enqueue(x, 0, &pixels, &mut visited, &mut queue);
                try_enqueue(x, h - 1, &pixels, &mut visited, &mut queue);
            }
            for y in 0..h {
                try_enqueue(0, y, &pixels, &mut visited, &mut queue);
                try_enqueue(w - 1, y, &pixels, &mut visited, &mut queue);
            }

            // 2. 四边 4-邻域 BFS 漫水剥离托盘背景。
            while let Some(pos) = queue.pop_front() {
                removed_positions.push(pos);
                let x = pos % w;
                let y = pos / w;
                if x > 0 {
                    try_enqueue(x - 1, y, &pixels, &mut visited, &mut queue);
                }
                if x + 1 < w {
                    try_enqueue(x + 1, y, &pixels, &mut visited, &mut queue);
                }
                if y > 0 {
                    try_enqueue(x, y - 1, &pixels, &mut visited, &mut queue);
                }
                if y + 1 < h {
                    try_enqueue(x, y + 1, &pixels, &mut visited, &mut queue);
                }
            }

            for pos in removed_positions {
                let idx = pos * 4;
                pixels[idx] = 0;
                pixels[idx + 1] = 0;
                pixels[idx + 2] = 0;
                pixels[idx + 3] = 0;
            }

            // 3. 1px 抗锯齿边缘柔化。
            for y in 1..(h - 1) {
                for x in 1..(w - 1) {
                    let pos = y * w + x;
                    if visited[pos] != 0 {
                        continue;
                    }
                    let touches_bg = visited[pos - 1] == 1
                        || visited[pos + 1] == 1
                        || visited[pos - w] == 1
                        || visited[pos + w] == 1;
                    if !touches_bg {
                        continue;
                    }
                    let (r, g, b, a) = read_unpremul(&pixels, w, x, y);
                    if ref_a <= 205 && a < 220 {
                        let color_dist = (r - ref_r).abs() + (g - ref_g).abs() + (b - ref_b).abs();
                        if color_dist < 95 {
                            let scale = (f64::from(color_dist) / 95.0).clamp(0.0, 1.0);
                            let idx = pos * 4;
                            pixels[idx] = (f64::from(pixels[idx]) * scale) as u8;
                            pixels[idx + 1] = (f64::from(pixels[idx + 1]) * scale) as u8;
                            pixels[idx + 2] = (f64::from(pixels[idx + 2]) * scale) as u8;
                            pixels[idx + 3] = (f64::from(pixels[idx + 3]) * scale) as u8;
                        }
                    }
                }
            }
        }
    }

    // 4. 计算有效图标轮廓紧密外接框与非空白合理性校验。
    let mut min_x = w;
    let mut min_y = h;
    let mut max_x = 0usize;
    let mut max_y = 0usize;
    let mut has_any = false;
    let mut min_lum = 255i32;
    let mut max_lum = 0i32;
    let mut visible_count = 0usize;

    for y in 0..h {
        for x in 0..w {
            let idx = (y * w + x) * 4;
            let a = i32::from(pixels[idx + 3]);
            if a < 32 {
                continue;
            }
            has_any = true;
            visible_count += 1;
            min_x = min_x.min(x);
            max_x = max_x.max(x);
            min_y = min_y.min(y);
            max_y = max_y.max(y);
            let denom = (a * 1000 / 255).max(1);
            let lum = (i32::from(pixels[idx]) * 299
                + i32::from(pixels[idx + 1]) * 587
                + i32::from(pixels[idx + 2]) * 114)
                / denom;
            min_lum = min_lum.min(lum);
            max_lum = max_lum.max(lum);
        }
    }

    if !has_any {
        return None;
    }
    let box_w = max_x - min_x + 1;
    let box_h = max_y - min_y + 1;
    let min_box_w = ((w as f64) * 0.35) as usize;
    let min_box_h = ((h as f64) * 0.35) as usize;
    if visible_count < (w * h) / 10
        || box_w < min_box_w
        || box_h < min_box_h
        || (max_lum - min_lum) < 8
    {
        return None;
    }

    // 5. 82% 占比双线性重采样居中绘入 `target_size × target_size` 画布并反预乘输出直通 RGBA8。
    let size_f = t as f64;
    let body_max = size_f * ICON_NORMALIZED_BODY_RATIO;
    let scale = (body_max / (box_w as f64)).min(body_max / (box_h as f64));
    let draw_w = (box_w as f64) * scale;
    let draw_h = (box_h as f64) * scale;
    let offset_x = (size_f - draw_w) * 0.5;
    let offset_y = (size_f - draw_h) * 0.5;

    let mut out = vec![0u8; t * t * 4];
    for dy in 0..t {
        let yf = (dy as f64 + 0.5 - offset_y) / scale;
        if yf < 0.0 || yf >= box_h as f64 {
            continue;
        }
        let sy = (yf - 0.5).clamp(0.0, (box_h - 1) as f64);
        let y0 = sy.floor() as usize;
        let y1 = (y0 + 1).min(box_h - 1);
        let fy = sy - (y0 as f64);

        for dx in 0..t {
            let xf = (dx as f64 + 0.5 - offset_x) / scale;
            if xf < 0.0 || xf >= box_w as f64 {
                continue;
            }
            let sx = (xf - 0.5).clamp(0.0, (box_w - 1) as f64);
            let x0 = sx.floor() as usize;
            let x1 = (x0 + 1).min(box_w - 1);
            let fx = sx - (x0 as f64);

            let i00 = ((min_y + y0) * w + (min_x + x0)) * 4;
            let i10 = ((min_y + y0) * w + (min_x + x1)) * 4;
            let i01 = ((min_y + y1) * w + (min_x + x0)) * 4;
            let i11 = ((min_y + y1) * w + (min_x + x1)) * 4;

            let w00 = (1.0 - fx) * (1.0 - fy);
            let w10 = fx * (1.0 - fy);
            let w01 = (1.0 - fx) * fy;
            let w11 = fx * fy;

            let mut pr = [0.0f64; 4];
            for c in 0..4 {
                pr[c] = f64::from(pixels[i00 + c]) * w00
                    + f64::from(pixels[i10 + c]) * w10
                    + f64::from(pixels[i01 + c]) * w01
                    + f64::from(pixels[i11 + c]) * w11;
            }
            let a = pr[3].round().clamp(0.0, 255.0) as u8;
            let dst = (dy * t + dx) * 4;
            if a == 0 {
                continue;
            }
            let a_f = f64::from(a);
            out[dst] = ((pr[0] * 255.0) / a_f).round().clamp(0.0, 255.0) as u8;
            out[dst + 1] = ((pr[1] * 255.0) / a_f).round().clamp(0.0, 255.0) as u8;
            out[dst + 2] = ((pr[2] * 255.0) / a_f).round().clamp(0.0, 255.0) as u8;
            out[dst + 3] = a;
        }
    }

    Some(out)
}

/// 执行纯 Rust 托盘去背与 `128×128` 归一化并编码为 PNG 字节流。
#[must_use]
pub fn strip_dock_backdrop_to_png(
    premultiplied_rgba: &[u8],
    width: u32,
    height: u32,
    target_size: u32,
) -> Option<Vec<u8>> {
    let normalized =
        strip_dock_backdrop_and_normalize_rgba(premultiplied_rgba, width, height, target_size)?;
    encode_rgba_to_png(&normalized, target_size, target_size).ok()
}

#[cfg(target_os = "macos")]
#[path = "live_icon_macos.rs"]
mod imp;

#[cfg(target_os = "macos")]
pub use imp::{capture_live_window_icon, AsyncLiveIconCoordinator};

#[cfg(not(target_os = "macos"))]
/// 非 macOS 平台上的空动态图标桩。
pub fn capture_live_window_icon(
    _window_id: u32,
    _app_id: &str,
) -> Result<Option<LiveWindowIcon>, String> {
    Ok(None)
}
