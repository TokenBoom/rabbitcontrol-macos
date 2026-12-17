//! `SCStreamFrameInfoDirtyRects` 解析、坐标映射、面积比计算与有界脏区合并。

use std::ffi::c_void;
use std::ptr::NonNull;

use objc2::runtime::AnyObject;
use objc2_core_foundation::{CFArray, CFDictionary, CFType, CGRect};
use objc2_core_media::CMSampleBuffer;
use objc2_foundation::NSValue;
use objc2_screen_capture_kit::SCStreamFrameInfoDirtyRects;

use rc_types::{Rect, Resolution};

use super::raw;
use super::stream_handler::with_sample_attachment_dict;

/// 单帧及邮箱合并保留的真实脏区矩形上限；超过上限时自动收敛为精确包围盒，
/// 兼顾 Tile 级静帧无损补帧精度与回调零膨胀约束。
pub(crate) const MAX_DIRTY_RECTS: usize = 16;

/// 栈上定容真实脏区列表（上限 [`MAX_DIRTY_RECTS`]）：在 ScreenCaptureKit 回调与邮箱合并路径实现零堆分配。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DirtyRectBuf {
    rects: [Rect; MAX_DIRTY_RECTS],
    len: u8,
}

impl DirtyRectBuf {
    #[inline]
    pub(crate) const fn empty() -> Self {
        Self {
            rects: [Rect {
                x: 0,
                y: 0,
                width: 0,
                height: 0,
            }; MAX_DIRTY_RECTS],
            len: 0,
        }
    }

    #[inline]
    pub(crate) fn from_single(r: Rect) -> Self {
        let mut out = Self::empty();
        if !r.is_empty() {
            out.rects[0] = r;
            out.len = 1;
        }
        out
    }

    #[inline]
    pub(crate) fn as_slice(&self) -> &[Rect] {
        &self.rects[..usize::from(self.len)]
    }

    #[inline]
    pub(crate) fn push_unique(&mut self, r: Rect) -> bool {
        let len = usize::from(self.len);
        if self.rects[..len].contains(&r) {
            return true;
        }
        if len < MAX_DIRTY_RECTS {
            self.rects[len] = r;
            self.len += 1;
            true
        } else {
            false
        }
    }
}

/// 从 `SCStreamFrameInfoDirtyRects` 数组元素中解码一个 `CGRect`（兼容 `NSValue` 与 `CFDictionary`）。
pub(super) fn decode_dirty_rect_element(elem_ptr: NonNull<c_void>) -> Option<CGRect> {
    // SAFETY: `elem_ptr` 来自存活中的 `CFArray`，指向合法 CF/ObjC 对象。
    let cf_elem: &CFType = unsafe { elem_ptr.cast::<CFType>().as_ref() };
    if let Some(rect_dict) = cf_elem.downcast_ref::<CFDictionary>() {
        let mut rect = CGRect::ZERO;
        // SAFETY: `rect_dict` 为有效 CFDictionary，`rect` 为有效栈指针。
        if unsafe { raw::CGRectMakeWithDictionaryRepresentation(rect_dict, &mut rect) } {
            return Some(rect);
        }
        return None;
    }
    // SAFETY: 所有 CoreFoundation 对象均是合法 ObjC 对象（toll-free bridged），
    // `downcast_ref::<NSValue>()` 通过运行时 `isKindOfClass:` 安全验证。
    let obj_elem: &AnyObject = unsafe { elem_ptr.cast::<AnyObject>().as_ref() };
    let ns_val = obj_elem.downcast_ref::<NSValue>()?;
    if let Some(rect) = ns_val.get_rect() {
        return Some(rect);
    }
    // 若系统以不同 struct tag（例如 CGRect vs _NSRect）封装，检查编码后再按 CGRect 读取。
    if ns_val
        .encoding()
        .is_some_and(|enc| enc.starts_with("{CGRect=") || enc.starts_with("{_NSRect="))
    {
        // SAFETY: 已在上面验证 objCType 编码为 `{CGRect=...}` 或 `{_NSRect=...}`，
        // 与 64 位 macOS 上 `CGRect` 内存布局完全一致。
        return Some(unsafe { ns_val.get::<CGRect>() });
    }
    None
}

/// 判断一个 `CGRect` 是否具有正面积（有限且宽高均大于 0）。
pub(super) fn rect_has_positive_area(rect: CGRect) -> bool {
    rect.size.width.is_finite()
        && rect.size.height.is_finite()
        && rect.size.width > 0.0
        && rect.size.height > 0.0
}

/// `SCStreamFrameInfoDirtyRects` 汇总结果（零堆分配）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct DirtyRectStats {
    /// 至少存在一个正面积脏区（或存在无法解析的元素需要保守放行）。
    pub(super) has_change: bool,
    /// 所有可解析正面积脏区的累计面积（若存在无法解析元素则为 `None`，保守按全帧处理）。
    pub(super) total_area: Option<f64>,
    /// 所有可解析正面积脏区的最大右/下边界（用于自动识别脏区坐标是输出像素还是 Retina backing 像素）。
    pub(super) max_extent: (f64, f64),
    /// 所有可解析正面积脏区的精确包围盒 `(min_x, min_y, max_x, max_y)`。
    pub(super) union_bbox: Option<(f64, f64, f64, f64)>,
    /// 有界原始脏区坐标缓存（`[0..raw_rect_count]` 有效；`overflowed == true` 时收敛为 `union_bbox`）。
    pub(super) raw_rects: [(f64, f64, f64, f64); MAX_DIRTY_RECTS],
    /// 已记录的有效原始脏区数量（`0..=MAX_DIRTY_RECTS`）。
    pub(super) raw_rect_count: usize,
    /// 是否超出 [`MAX_DIRTY_RECTS`] 上限（为 `true` 时收敛为精确包围盒）。
    pub(super) overflowed: bool,
}

/// 从样本附件字典解析 `SCStreamFrameInfoDirtyRects` 统计信息与有界真实脏区列表：
/// - `None`：附件缺失或不是数组（无法证明无变化，调用方保守放行并按全帧处理）；
/// - `Some(stats)`：`stats.has_change == false` 表示空数组或全零面积（静屏微扰动，可跳过）。
pub(super) fn dirty_rect_stats_from_dict(dict: &CFDictionary) -> Option<DirtyRectStats> {
    // SAFETY: SCStreamFrameInfoDirtyRects 是 ScreenCaptureKit 导出的 &'static NSString，
    // NSString 与 CFString toll-free bridged，指针可直接作为 CFDictionary 的键。
    let key: *const c_void = unsafe { std::ptr::addr_of!(*SCStreamFrameInfoDirtyRects) }.cast();
    // SAFETY: `dict` 是有效的 `CFDictionary`，`key` 为有效键，返回值在 `dict` 存活期内有效。
    let raw_value = unsafe { dict.value(key) };
    let value_ptr = NonNull::new(raw_value.cast_mut())?;
    // SAFETY: 字典内非空附件值是 CFType 对象，存活期受 `dict` 保护；
    // `downcast_ref::<CFArray>()` 覆盖 `NSArray`（toll-free bridged）。
    let rects: &CFArray = unsafe { value_ptr.cast::<CFType>().as_ref() }.downcast_ref()?;
    let count = rects.count();
    if count <= 0 {
        return Some(DirtyRectStats {
            has_change: false,
            total_area: Some(0.0),
            max_extent: (0.0, 0.0),
            union_bbox: None,
            raw_rects: [(0.0, 0.0, 0.0, 0.0); MAX_DIRTY_RECTS],
            raw_rect_count: 0,
            overflowed: false,
        });
    }
    let mut total_area = 0.0f64;
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = 0.0f64;
    let mut max_y = 0.0f64;
    let mut has_change = false;
    let mut has_unknown = false;
    let mut raw_rects = [(0.0, 0.0, 0.0, 0.0); MAX_DIRTY_RECTS];
    let mut raw_rect_count = 0usize;
    let mut overflowed = false;
    for i in 0..count {
        // SAFETY: `0 <= i < count`，元素指针在 `rects` 存活期内有效。
        let raw_elem = unsafe { rects.value_at_index(i) };
        let Some(elem_ptr) = NonNull::new(raw_elem.cast_mut()) else {
            has_change = true;
            has_unknown = true;
            continue;
        };
        let Some(rect) = decode_dirty_rect_element(elem_ptr) else {
            has_change = true;
            has_unknown = true;
            continue;
        };
        if !rect.origin.x.is_finite() || !rect.origin.y.is_finite() {
            has_change = true;
            has_unknown = true;
            continue;
        }
        if rect_has_positive_area(rect) {
            has_change = true;
            let x0 = rect.origin.x.max(0.0);
            let y0 = rect.origin.y.max(0.0);
            let x1 = (rect.origin.x + rect.size.width).max(0.0);
            let y1 = (rect.origin.y + rect.size.height).max(0.0);
            if x1.is_finite() && y1.is_finite() && x1 > x0 && y1 > y0 {
                total_area += (x1 - x0) * (y1 - y0);
                min_x = min_x.min(x0);
                min_y = min_y.min(y0);
                max_x = max_x.max(x1);
                max_y = max_y.max(y1);
                if !overflowed {
                    let candidate = (x0, y0, x1, y1);
                    if !raw_rects[..raw_rect_count].contains(&candidate) {
                        if raw_rect_count < MAX_DIRTY_RECTS {
                            raw_rects[raw_rect_count] = candidate;
                            raw_rect_count += 1;
                        } else {
                            overflowed = true;
                        }
                    }
                }
            }
        }
    }
    let union_bbox = if min_x.is_finite() && min_y.is_finite() && max_x > min_x && max_y > min_y {
        let union_bbox_area = (max_x - min_x) * (max_y - min_y);
        if union_bbox_area.is_finite() {
            total_area = total_area.min(union_bbox_area);
        }
        Some((min_x, min_y, max_x, max_y))
    } else {
        None
    };
    Some(DirtyRectStats {
        has_change,
        total_area: (!has_unknown).then_some(total_area),
        max_extent: (max_x, max_y),
        union_bbox,
        raw_rects,
        raw_rect_count,
        overflowed,
    })
}

/// 将单个原始浮点脏区 `(x0, y0, x1, y1)` 从源坐标系 `src_res` 映射到输出像素坐标系 `out_res`，
/// 采用保守外扩取整（左/上 `floor`、右/下 `ceil`）并严格裁剪到 `[0, out_res]` 边界内。
///
/// 映射后宽高任一为 0（如完全越界）或输入非法时返回 `None`。
pub(crate) fn map_raw_rect_to_output(
    x0: f64,
    y0: f64,
    x1: f64,
    y1: f64,
    src_res: Resolution,
    out_res: Resolution,
) -> Option<Rect> {
    if src_res.width == 0
        || src_res.height == 0
        || out_res.width == 0
        || out_res.height == 0
        || !x0.is_finite()
        || !y0.is_finite()
        || !x1.is_finite()
        || !y1.is_finite()
        || x1 <= x0
        || y1 <= y0
    {
        return None;
    }
    let sx = f64::from(out_res.width) / f64::from(src_res.width);
    let sy = f64::from(out_res.height) / f64::from(src_res.height);
    let out_w = f64::from(out_res.width);
    let out_h = f64::from(out_res.height);
    let ox0 = (x0 * sx).floor().clamp(0.0, out_w) as u32;
    let oy0 = (y0 * sy).floor().clamp(0.0, out_h) as u32;
    let ox1 = (x1 * sx).ceil().clamp(0.0, out_w) as u32;
    let oy1 = (y1 * sy).ceil().clamp(0.0, out_h) as u32;
    if ox1 > ox0 && oy1 > oy0 {
        Some(Rect::new(ox0, oy0, ox1 - ox0, oy1 - oy0))
    } else {
        None
    }
}

/// 邮箱覆写旧帧时合并两帧的真实脏区列表（不丢失首帧脏区）：
/// - 任一帧脏区未知（`None` 或为空）时保守退回 `None`（按全帧失效处理）；
/// - 两帧均有精确脏区时去重并集；若总数不超过 [`MAX_DIRTY_RECTS`] 则逐项保留，
///   超限时收敛为包含全部脏区的精确最小包围盒，绝不退回 `(0, 0)` 假矩形。
pub(crate) fn merge_dirty_rects(
    prev: Option<DirtyRectBuf>,
    next: Option<DirtyRectBuf>,
) -> Option<DirtyRectBuf> {
    let (prev, next) = match (prev, next) {
        (Some(a), Some(b)) if !a.as_slice().is_empty() && !b.as_slice().is_empty() => (a, b),
        _ => return None,
    };
    let mut merged = DirtyRectBuf::empty();
    let mut overflowed = false;
    let mut bbox: Option<Rect> = None;
    for &r in prev.as_slice().iter().chain(next.as_slice().iter()) {
        if r.is_empty() {
            continue;
        }
        bbox = Some(match bbox {
            Some(acc) => acc.union(&r),
            None => r,
        });
        if !overflowed && !merged.push_unique(r) {
            overflowed = true;
        }
    }
    if overflowed {
        bbox.map(DirtyRectBuf::from_single)
    } else if merged.as_slice().is_empty() {
        None
    } else {
        Some(merged)
    }
}

/// 将 `DirtyRectStats` 统一换算为：
/// 1. 供码控使用的脏区面积占比 `dirty_ratio`（`0.0..=1.0`）；
/// 2. 经输出像素坐标系（及必要时的 backing 像素回退映射）裁剪后的有界真实脏区列表（上限 [`MAX_DIRTY_RECTS`]，
///    超限时收敛为精确最小包围盒）。
///
/// 真机实测表明 ScreenCaptureKit 的 `SCStreamFrameInfoDirtyRects` 在配置了自定义 `width`/`height`
/// 的下采样流（如 `1512×982` / `2816×1824`）中直接以输出像素坐标系 `output_res` 上报；仅当原始矩形坐标
/// 明显超出 `output_res`（`> 1.05×`）且 `backing_res` 有效时才按 `backing_res -> output_res` 比例回退缩放，
/// 既避免把已为输出像素的脏区误缩 `output_res / backing_res`（导致右侧动区漏失效与面积低估），
/// 又兼容旧版系统可能上报 backing 坐标的情形。
pub(super) fn compute_dirty_info(
    stats: Option<DirtyRectStats>,
    output_res: Resolution,
    backing_res: Resolution,
) -> (Option<f32>, Option<DirtyRectBuf>) {
    let Some(stats) = stats else {
        return (None, None);
    };
    let Some(area) = stats.total_area else {
        return (None, None);
    };
    if !area.is_finite() || area <= 0.0 || output_res.width == 0 || output_res.height == 0 {
        return (None, None);
    }
    let has_larger_backing = backing_res.width >= output_res.width
        && backing_res.height >= output_res.height
        && (backing_res.width > output_res.width || backing_res.height > output_res.height);
    let exceeds_output = stats.max_extent.0 > f64::from(output_res.width) * 1.05
        || stats.max_extent.1 > f64::from(output_res.height) * 1.05;
    let src_res = if exceeds_output && has_larger_backing {
        backing_res
    } else {
        output_res
    };
    let denom = f64::from(src_res.width) * f64::from(src_res.height);
    if denom <= 0.0 {
        return (None, None);
    }
    let ratio = Some((area / denom).clamp(0.0, 1.0) as f32);

    let dirty_rects = if stats.overflowed {
        stats
            .union_bbox
            .and_then(|(x0, y0, x1, y1)| {
                map_raw_rect_to_output(x0, y0, x1, y1, src_res, output_res)
            })
            .map(DirtyRectBuf::from_single)
    } else {
        let mut rects = DirtyRectBuf::empty();
        for &(x0, y0, x1, y1) in &stats.raw_rects[..stats.raw_rect_count] {
            if let Some(mapped) = map_raw_rect_to_output(x0, y0, x1, y1, src_res, output_res) {
                let _ = rects.push_unique(mapped);
            }
        }
        (!rects.as_slice().is_empty()).then_some(rects)
    };
    (ratio, dirty_rects)
}

/// 兼容既有单测：仅返回 `dirty_ratio`。
#[cfg(test)]
pub(super) fn compute_dirty_ratio(
    stats: Option<DirtyRectStats>,
    output_res: Resolution,
    backing_res: Resolution,
) -> Option<f32> {
    compute_dirty_info(stats, output_res, backing_res).0
}

/// 检查样本附件字典中的 `SCStreamFrameInfoDirtyRects` 是否表明有真实画面变动：
/// - `None`：附件缺失或不是数组（无法证明无变化，调用方应保守放行）；
/// - `Some(false)`：附件存在且为空数组，或全部矩形面积均为 0（静态微扰动，可跳过）；
/// - `Some(true)`：至少存在一个正面积脏区（或存在无法解析的元素），必须放行。
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn dirty_rects_from_dict(dict: &CFDictionary) -> Option<bool> {
    dirty_rect_stats_from_dict(dict).map(|s| s.has_change)
}

/// 读取 `CMSampleBuffer` 的 `SCStreamFrameInfoDirtyRects` 判定是否应放行（仅非空/缺失时放行）。
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn dirty_rects_indicate_change(sb: &CMSampleBuffer) -> bool {
    with_sample_attachment_dict(sb, dirty_rects_from_dict)
        .flatten()
        .unwrap_or(true)
}

#[cfg(feature = "bench-metrics")]
pub(super) fn bench_debug_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("RC_BENCH_DEBUG").is_some())
}

/// 格式化 `SCStreamFrameInfoDirtyRects` 调试日志行（将内部两点坐标 `(x0, y0, x1, y1)` 换算为 `(x, y, w×h)`）。
#[cfg(feature = "bench-metrics")]
pub(super) fn format_dirty_rects_debug_line(
    stats: Option<&DirtyRectStats>,
    output_res: Resolution,
    backing_res: Resolution,
) -> String {
    let Some(s) = stats else {
        return format!(
            "[rc-capture-macos] dirty_rects=None passed=true out={}x{} backing={}x{}",
            output_res.width, output_res.height, backing_res.width, backing_res.height
        );
    };
    let mut rects_desc = String::new();
    let show = s.raw_rect_count.min(4);
    for (idx, &(x0, y0, x1, y1)) in s.raw_rects[..show].iter().enumerate() {
        if idx > 0 {
            rects_desc.push(',');
        }
        let w = (x1 - x0).max(0.0);
        let h = (y1 - y0).max(0.0);
        use std::fmt::Write as _;
        let _ = write!(rects_desc, "({x0:.1},{y0:.1},{w:.1}x{h:.1})");
    }
    let area_desc = match s.total_area {
        Some(a) => format!("{a:.1}"),
        None => "unknown".to_string(),
    };
    format!(
        "[rc-capture-macos] dirty_rects count={} overflow={} total_area={} passed={} rects=[{}] out={}x{} backing={}x{}",
        s.raw_rect_count,
        s.overflowed,
        area_desc,
        s.has_change,
        rects_desc,
        output_res.width,
        output_res.height,
        backing_res.width,
        backing_res.height
    )
}

/// 在 `bench-metrics` + `RC_BENCH_DEBUG` 下打印 `Complete` 帧的 `SCStreamFrameInfoDirtyRects`
/// 汇总与前 4 个脏区 `(x, y, w×h)` 坐标及输出/backing 分辨率上下文，直接复用已解析结果避免二次遍历 `CFArray`。
#[cfg(feature = "bench-metrics")]
pub(super) fn log_dirty_rects_debug(
    stats: Option<&DirtyRectStats>,
    output_res: Resolution,
    backing_res: Resolution,
) {
    eprintln!(
        "{}",
        format_dirty_rects_debug_line(stats, output_res, backing_res)
    );
}

#[cfg(all(test, feature = "bench-metrics"))]
mod debug_format_tests {
    use super::*;

    #[test]
    fn format_dirty_rects_debug_converts_endpoints_to_width_and_height() {
        let mut raw_rects = [(0.0, 0.0, 0.0, 0.0); MAX_DIRTY_RECTS];
        raw_rects[0] = (1502.0, 972.0, 1512.0, 982.0);
        let stats = DirtyRectStats {
            has_change: true,
            total_area: Some(100.0),
            max_extent: (1512.0, 982.0),
            union_bbox: Some((1502.0, 972.0, 1512.0, 982.0)),
            raw_rects,
            raw_rect_count: 1,
            overflowed: false,
        };
        let line = format_dirty_rects_debug_line(
            Some(&stats),
            Resolution::new(1512, 982),
            Resolution::new(3024, 1964),
        );
        assert!(
            line.contains("rects=[(1502.0,972.0,10.0x10.0)]"),
            "line={line}"
        );
        assert!(!line.contains("1512.0x982.0"), "line={line}");
    }
}
