//! 单应用代理系统光标几何形状分类与去重转发（从 `events.rs` 拆出，遵守单文件 1200 行上限）。

#![deny(unsafe_code)]
#![deny(missing_docs)]

use rc_ui::display_ctrl::base64_decode;
use rc_ui::session_bridge::SessionUpdate;

use crate::state::AppState;

/// 根据 `CursorShapeState` 的热点归一化位置与可选 RGBA8 非透明包围盒推断 macOS 代理系统光标名称（UX-P0-6）。
#[must_use]
pub(crate) fn classify_cursor_shape_kind(
    visible: bool,
    has_custom_shape: bool,
    width: u32,
    height: u32,
    hotspot_x: i32,
    hotspot_y: i32,
    rgba_b64: Option<&str>,
) -> &'static str {
    if !visible || !has_custom_shape || width == 0 || height == 0 {
        return "arrow";
    }
    let hx = (hotspot_x.clamp(0, width as i32) as f32) / (width as f32);
    let hy = (hotspot_y.clamp(0, height as i32) as f32) / (height as f32);

    if hy <= 0.28 {
        if hx <= 0.28 {
            return "arrow";
        }
        if hx <= 0.54 {
            return "pointing_hand";
        }
    }

    if (0.30..=0.70).contains(&hx) && (0.30..=0.70).contains(&hy) {
        let mut bbox_w = width;
        let mut bbox_h = height;
        let mut corners_empty_center_cross = false;
        if let Some(b64) = rgba_b64 {
            if let Some(bytes) = base64_decode(b64) {
                let expected = (width as usize)
                    .saturating_mul(height as usize)
                    .saturating_mul(4);
                if bytes.len() == expected && expected > 0 {
                    let (mut min_x, mut min_y, mut max_x, mut max_y) = (width, height, 0u32, 0u32);
                    for y in 0..height {
                        for x in 0..width {
                            let idx = ((y as usize) * (width as usize) + (x as usize)) * 4 + 3;
                            if bytes[idx] > 24 {
                                min_x = min_x.min(x);
                                min_y = min_y.min(y);
                                max_x = max_x.max(x);
                                max_y = max_y.max(y);
                            }
                        }
                    }
                    if max_x >= min_x && max_y >= min_y {
                        bbox_w = max_x - min_x + 1;
                        bbox_h = max_y - min_y + 1;
                        let alpha_at = |x: u32, y: u32| -> u8 {
                            bytes[((y as usize) * (width as usize) + (x as usize)) * 4 + 3]
                        };
                        let cx = (min_x + max_x) / 2;
                        let cy = (min_y + max_y) / 2;
                        let hpx =
                            (hotspot_x.clamp(0, (width - 1) as i32) as u32).clamp(min_x, max_x);
                        let hpy =
                            (hotspot_y.clamp(0, (height - 1) as i32) as u32).clamp(min_y, max_y);
                        let has_vert_arms = (alpha_at(cx, min_y) > 24 || alpha_at(hpx, min_y) > 24)
                            && (alpha_at(cx, max_y) > 24 || alpha_at(hpx, max_y) > 24);
                        let has_horiz_arms = (alpha_at(min_x, cy) > 24
                            || alpha_at(min_x, hpy) > 24)
                            && (alpha_at(max_x, cy) > 24 || alpha_at(max_x, hpy) > 24);
                        corners_empty_center_cross = bbox_w >= 7
                            && bbox_h >= 7
                            && alpha_at(min_x, min_y) <= 24
                            && alpha_at(max_x, min_y) <= 24
                            && alpha_at(min_x, max_y) <= 24
                            && alpha_at(max_x, max_y) <= 24
                            && has_vert_arms
                            && has_horiz_arms;
                    }
                }
            }
        }
        let ratio = (bbox_w as f32) / (bbox_h.max(1) as f32);
        if ratio >= 1.35 {
            return "resize_lr";
        }
        if ratio <= 0.55 {
            return "ibeam";
        }
        if ratio <= 0.78 {
            return "resize_ud";
        }
        if corners_empty_center_cross {
            return "crosshair";
        }
    }

    "arrow"
}

/// 将 `SessionUpdate::CursorShapeState` 按 `shape_id` 缓存分类并去重转发至对应 `sid` 会话的活跃单应用代理进程（UX-P0-6）。
pub(crate) fn forward_cursor_shape_to_proxies(st: &AppState, sid: u64, upd: &SessionUpdate) {
    if sid == 0 {
        return;
    }
    let SessionUpdate::CursorShapeState {
        visible,
        has_custom_shape,
        shape_id,
        width,
        height,
        hotspot_x,
        hotspot_y,
        rgba_b64,
        ..
    } = upd
    else {
        return;
    };
    if !st.dock_proxies.has_active_proxies_for_session(sid) {
        return;
    }
    let kind_to_send: Option<&'static str> = {
        let mut caches = st
            .window_mode
            .caches
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let cache = caches.entry_mut(sid);
        let resolved = if !*visible || !*has_custom_shape {
            "arrow"
        } else if *shape_id != 0 {
            if let Some(&cached) = cache.cursor_kind_by_shape_id.get(shape_id) {
                cached
            } else {
                let kind = classify_cursor_shape_kind(
                    *visible,
                    *has_custom_shape,
                    *width,
                    *height,
                    *hotspot_x,
                    *hotspot_y,
                    rgba_b64.as_deref(),
                );
                if cache.cursor_kind_by_shape_id.len() >= 64 {
                    cache.cursor_kind_by_shape_id.clear();
                }
                cache.cursor_kind_by_shape_id.insert(*shape_id, kind);
                kind
            }
        } else {
            classify_cursor_shape_kind(
                *visible,
                *has_custom_shape,
                *width,
                *height,
                *hotspot_x,
                *hotspot_y,
                rgba_b64.as_deref(),
            )
        };
        if cache.last_forwarded_cursor_kind == Some(resolved) {
            None
        } else {
            cache.last_forwarded_cursor_kind = Some(resolved);
            Some(resolved)
        }
    };
    if let Some(kind) = kind_to_send {
        st.dock_proxies.forward_cursor_shape_for_session(sid, kind);
    }
}
