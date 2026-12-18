//! 显示控制面纯辅助函数（零 `unsafe`、零视频采集热路径依赖）。
//!
//! 承载壁纸缩略图体积阈值选择（A8）与分辨率切换有界轮询（A9），便于确定性单元测试并保持 `display_power.rs` 精简。

#![deny(unsafe_code)]

use std::time::{Duration, Instant};

use rc_types::Resolution;

/// 桌面壁纸缩略图 JPEG 允许的最大字节上限（60 KiB，与首轮重编阈值保持一致以消除 48–60 KiB 无谓二次重编）。
pub(crate) const MAX_WALLPAPER_JPEG_BYTES: usize = 60 * 1024;

/// 首轮壁纸缩略图编码质量。
const INITIAL_WALLPAPER_JPEG_QUALITY: f64 = 0.72;

/// 体积超上限后降级二次编码的边长上限与质量。
const RETRY_WALLPAPER_MAX_PX: u32 = 480;
const RETRY_WALLPAPER_JPEG_QUALITY: f64 = 0.50;

/// 编码壁纸缩略图：首轮在 `<= 60 KiB` 内直接返回，仅超上限时降尺寸/质量二次编码；仍超限或为空则返回 `None`。
pub(crate) fn select_wallpaper_jpeg_with<F>(initial_max_px: u32, mut encode: F) -> Option<Vec<u8>>
where
    F: FnMut(u32, f64) -> Option<Vec<u8>>,
{
    let mut jpeg = encode(initial_max_px, INITIAL_WALLPAPER_JPEG_QUALITY)?;
    if jpeg.len() > MAX_WALLPAPER_JPEG_BYTES {
        let retry_max_px = initial_max_px.min(RETRY_WALLPAPER_MAX_PX);
        jpeg = encode(retry_max_px, RETRY_WALLPAPER_JPEG_QUALITY)?;
    }
    if jpeg.len() > MAX_WALLPAPER_JPEG_BYTES || jpeg.is_empty() {
        return None;
    }
    Some(jpeg)
}

/// 分辨率切换后以有界步长轮询主显示器逻辑分辨率：按 `.to_even()` 归一化匹配 `(target_w, target_h)` 立即返回，超时返回最新观测值。
pub(crate) fn wait_for_logical_resolution_with<F>(
    target_w: u32,
    target_h: u32,
    max_wait: Duration,
    step: Duration,
    mut query: F,
) -> Option<Resolution>
where
    F: FnMut() -> Option<Resolution>,
{
    let target = Resolution::new(target_w, target_h).to_even();
    let poll_step = step.max(Duration::from_millis(1));
    let start = Instant::now();
    let mut last = query();
    while last.map(|r| r.to_even()) != Some(target) {
        let Some(remaining) = max_wait.checked_sub(start.elapsed()) else {
            break;
        };
        if remaining.is_zero() {
            break;
        }
        std::thread::sleep(remaining.min(poll_step));
        last = query();
    }
    last
}

/// CoreGraphics `kCGErrorSuccess`。
pub(super) const K_CG_ERROR_SUCCESS: i32 = 0;

/// 根据在线显示器休眠表、主屏 ID 与主屏兜底状态综合判定当前是否处于熄屏休眠。
pub(super) fn evaluate_displays_asleep(
    online: &[(u32, bool)],
    main_id: u32,
    main_fallback_asleep: bool,
) -> bool {
    if online.is_empty() {
        return main_fallback_asleep;
    }
    let main_asleep = online
        .iter()
        .find(|&&(id, _)| id == main_id)
        .map(|&(_, asleep)| asleep)
        .unwrap_or(false);
    let all_asleep = online.iter().all(|&(_, asleep)| asleep);
    main_asleep || all_asleep
}

/// 判断 CoreGraphics 在线显示器查询是否处于明确的“无任何在线显示器（无头态）”，
/// 避免将无显示器连接误判为物理显示器休眠。
pub(super) fn is_headless_zero_display_state(
    cg_status: i32,
    online_count: u32,
    main_id: u32,
) -> bool {
    cg_status == K_CG_ERROR_SUCCESS && online_count == 0 && main_id == 0
}

#[cfg(test)]
#[path = "display_power_helpers_tests.rs"]
mod tests;
