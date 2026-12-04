//! 显示器面板原生像素分辨率查询的纯逻辑判定（`kDisplayModeNativeFlag`）。
//!
//! 全部函数均无 `unsafe`、无平台依赖，供 macOS CoreGraphics FFI 层与跨平台离线单测共用。

use rc_types::Resolution;

/// `<IOKit/graphics/IOGraphicsTypes.h>` 中 `kDisplayModeValidFlag`（`0x0000_0001`）。
pub const K_DISPLAY_MODE_VALID_FLAG: u32 = 0x0000_0001;

/// `<IOKit/graphics/IOGraphicsTypes.h>` 中 `kDisplayModeDefaultFlag`（`0x0000_0004`）。
pub const K_DISPLAY_MODE_DEFAULT_FLAG: u32 = 0x0000_0004;

/// `<IOKit/graphics/IOGraphicsTypes.h>` 中 `kDisplayModeInterlacedFlag`（`0x0000_0040`）。
pub const K_DISPLAY_MODE_INTERLACED_FLAG: u32 = 0x0000_0040;

/// `<IOKit/graphics/IOGraphicsTypes.h>` 中 `kDisplayModeNativeFlag`（`0x0200_0000`）。
pub const K_DISPLAY_MODE_NATIVE_FLAG: u32 = 0x0200_0000;

/// 从 `CGDisplayCopyAllDisplayModes` 提取的单条显示模式原生属性候选项。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DisplayModeNativeCandidate {
    /// 模式帧缓冲像素宽度（`CGDisplayModeGetPixelWidth`，非逻辑点宽度）。
    pub pixel_width: u32,
    /// 模式帧缓冲像素高度（`CGDisplayModeGetPixelHeight`，非逻辑点高度）。
    pub pixel_height: u32,
    /// CoreGraphics / IOKit 显示模式标志位（`CGDisplayModeGetIOFlags`）。
    pub io_flags: u32,
    /// 是否适合桌面 GUI 使用（`CGDisplayModeIsUsableForDesktopGUI`）。
    pub usable_for_desktop: bool,
}

/// 从显示器全部枚举模式中筛选出面板原生像素分辨率（已按偶数对齐）。
///
/// 判定规则：
/// - 仅采纳同时具备 `kDisplayModeValidFlag` 与 `kDisplayModeNativeFlag`、且非隔行扫描
///   （`!kDisplayModeInterlacedFlag`）、像素宽高均 `>= 2` 的模式；
/// - 存在多条原生模式（如双模屏或不同刷新率/HiDPI 副本）时，按
///   `(usable_for_desktop, u64 pixel_area, is_default, pixel_width, pixel_height)` 确定性择优，
///   消除数组枚举顺序依赖；
/// - 无匹配项（如无原生标志的转接器、虚拟屏或空列表）时返回 `None`。
pub fn select_native_panel_resolution(
    candidates: &[DisplayModeNativeCandidate],
) -> Option<Resolution> {
    candidates
        .iter()
        .copied()
        .filter(|c| {
            (c.io_flags & K_DISPLAY_MODE_VALID_FLAG) != 0
                && (c.io_flags & K_DISPLAY_MODE_NATIVE_FLAG) != 0
                && (c.io_flags & K_DISPLAY_MODE_INTERLACED_FLAG) == 0
                && c.pixel_width >= 2
                && c.pixel_height >= 2
        })
        .max_by_key(|c| {
            let area = u64::from(c.pixel_width).saturating_mul(u64::from(c.pixel_height));
            let is_default = (c.io_flags & K_DISPLAY_MODE_DEFAULT_FLAG) != 0;
            (
                c.usable_for_desktop,
                area,
                is_default,
                c.pixel_width,
                c.pixel_height,
            )
        })
        .map(|c| Resolution::new(c.pixel_width, c.pixel_height).to_even())
        .filter(|r| r.width >= 2 && r.height >= 2)
}

/// 按 CoreGraphics `CGDisplayRotation` 角度（度）对齐面板分辨率朝向。
///
/// `CGDisplayModeGetPixelWidth/Height` 返回未旋转的硬件模式像素尺寸；当显示器处于
/// 90° 或 270° 竖屏旋转态时交换宽高，使其与屏幕逻辑边界及采集帧方向一致。
pub fn apply_display_rotation(res: Resolution, rotation_degrees: f64) -> Resolution {
    if !rotation_degrees.is_finite() {
        return res;
    }
    let norm = (rotation_degrees.round() as i64).rem_euclid(360);
    if norm == 90 || norm == 270 {
        Resolution::new(res.height, res.width)
    } else {
        res
    }
}
