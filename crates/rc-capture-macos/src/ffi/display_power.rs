//! 主显示器分辨率/显示模式枚举与切换、桌面壁纸缩略图、App Nap 抑制、
//! 锁屏与显示器休眠/IOKit 唤醒管理。

use std::collections::BTreeMap;
use std::ffi::{c_void, CStr};
use std::ptr::NonNull;
use std::time::{Duration, Instant};

use objc2::msg_send;
use objc2::rc::{autoreleasepool, Retained};
use objc2::runtime::{AnyClass, AnyObject};
use objc2_core_foundation::{
    kCFTypeDictionaryKeyCallBacks, kCFTypeDictionaryValueCallBacks, CFArray, CFBoolean,
    CFDictionary, CFNumber, CFRetained, CFString, CFType,
};

use rc_types::Resolution;

use super::raw;

const fn cstr_from_bytes(bytes: &'static [u8]) -> &'static CStr {
    match CStr::from_bytes_with_nul(bytes) {
        Ok(s) => s,
        Err(_) => panic!("C string literal must be NUL-terminated with no interior NULs"),
    }
}

macro_rules! cstr {
    ($lit:literal) => {{
        const C: &'static CStr = cstr_from_bytes(concat!($lit, "\0").as_bytes());
        C
    }};
}

const K_CG_ERROR_SUCCESS: i32 = 0;
const K_IO_RETURN_SUCCESS: i32 = 0;
const K_IOPM_USER_ACTIVE_LOCAL: u32 = 0;
const MAX_ONLINE_DISPLAYS: usize = 32;
const MAX_DISPLAY_WAKE_WAIT: Duration = Duration::from_secs(5);
const DISPLAY_WAKE_POLL_INTERVAL: Duration = Duration::from_millis(50);
pub(super) const DEFAULT_WAKE_REASON: &str = "RabbitControl Display Wake";
pub(super) const MAX_WAKE_REASON_UTF16_LEN: usize = 128;

/// `kCGConfigureForSession`（CGDisplayConfiguration.h = 1）：仅当前登录会话生效。
pub(super) const K_CG_CONFIGURE_FOR_SESSION: u32 = 1;

const NS_ACTIVITY_IDLE_DISPLAY_SLEEP_DISABLED: u64 = 1 << 40;
const NS_ACTIVITY_IDLE_SYSTEM_SLEEP_DISABLED: u64 = 1 << 20;
const NS_ACTIVITY_USER_INITIATED: u64 = 0x00FF_FFFF | NS_ACTIVITY_IDLE_SYSTEM_SLEEP_DISABLED;
const NS_ACTIVITY_LATENCY_CRITICAL: u64 = 0x00FF_0000_0000;
const QOS_CLASS_USER_INTERACTIVE: u32 = 0x21;

const RTLD_LAZY: std::ffi::c_int = 0x1;
const LOGIN_FRAMEWORK_PATH: &std::ffi::CStr =
    cstr_from_bytes(b"/System/Library/PrivateFrameworks/login.framework/Versions/Current/login\0");

/// 主显示器 CGDirectDisplayID（用于把配置里的 display=0 映射到主屏）。
pub(crate) fn main_display_id() -> u32 {
    // SAFETY: 纯查询，无前置条件。
    unsafe { core_graphics::display::CGMainDisplayID() }
}

/// 查询主显示器逻辑分辨率（单位：点，向下取偶以匹配 YUV 4:2:0 / 编码器要求）。
///
/// 使用 CoreGraphics `CGDisplay::main().bounds()` 同步查询，不触发任何 TCC 权限弹窗，
/// 返回值与 ScreenCaptureKit `display = 0`（主显示器）的逻辑坐标系完全一致。
pub(crate) fn main_display_logical_resolution() -> Option<Resolution> {
    let bounds = core_graphics::display::CGDisplay::main().bounds();
    let w = bounds.size.width;
    let h = bounds.size.height;
    if !w.is_finite() || !h.is_finite() || w < 2.0 || h < 2.0 {
        return None;
    }
    let res = Resolution::new(w.round() as u32, h.round() as u32).to_even();
    (res.width >= 2 && res.height >= 2).then_some(res)
}

/// 查询主显示器的合成帧缓冲像素分辨率（backing pixels，向下取偶以匹配 YUV 4:2:0 / 编码器要求）。
///
/// 优先使用 `CGDisplay::main().display_mode()` 的 `pixel_width/pixel_height` 获取 WindowServer 当前
/// 合成帧缓冲像素（例如 14" MBP `3024×1964`；注意在 HiDPI 超采样或非整数缩放档位下可能大于面板原生像素，
/// 若需尽力查询面板原生像素上限请使用 [`display_native_resolution`]），不可用时回退至 `pixels_wide/pixels_high`；
/// 全程同步查询 CoreGraphics，绝不触发任何 TCC 权限弹窗。
pub(crate) fn main_display_backing_resolution() -> Option<Resolution> {
    let display = core_graphics::display::CGDisplay::main();
    let (w, h) = match display.display_mode() {
        Some(mode) if mode.pixel_width() >= 2 && mode.pixel_height() >= 2 => {
            (mode.pixel_width(), mode.pixel_height())
        }
        _ => (display.pixels_wide(), display.pixels_high()),
    };
    let w = u32::try_from(w).ok()?;
    let h = u32::try_from(h).ok()?;
    if w < 2 || h < 2 {
        return None;
    }
    let res = Resolution::new(w, h).to_even();
    (res.width >= 2 && res.height >= 2).then_some(res)
}

/// 纯函数：从在线显示器 `(origin_x, origin_y, width, height, backing_scale)` 列表中选出包含窗口中心点
/// 或与窗口相交面积最大的显示器缩放倍率（供跨 1×↔2× 屏边沿重建与单测共用）。
pub(crate) fn select_display_scale_for_window(
    displays: &[(f64, f64, f64, f64, f32)],
    origin_x: f64,
    origin_y: f64,
    width: f64,
    height: f64,
) -> Option<f32> {
    if !origin_x.is_finite() || !origin_y.is_finite() || !width.is_finite() || !height.is_finite() {
        return None;
    }
    let w = width.max(1.0);
    let h = height.max(1.0);
    let cx = origin_x + w * 0.5;
    let cy = origin_y + h * 0.5;
    let win_right = origin_x + w;
    let win_bottom = origin_y + h;

    let mut best_overlap: Option<(f64, f32)> = None;
    for &(dx, dy, dw, dh, scale) in displays {
        if !dx.is_finite()
            || !dy.is_finite()
            || !dw.is_finite()
            || !dh.is_finite()
            || dw < 2.0
            || dh < 2.0
            || !scale.is_finite()
            || scale < 1.0
        {
            continue;
        }
        let d_right = dx + dw;
        let d_bottom = dy + dh;
        // 优先命中包含窗口中心点的显示器，避免贴边时被邻屏干扰。
        if cx >= dx && cx < d_right && cy >= dy && cy < d_bottom {
            return Some(scale);
        }
        let ix = (win_right.min(d_right) - origin_x.max(dx)).max(0.0);
        let iy = (win_bottom.min(d_bottom) - origin_y.max(dy)).max(0.0);
        let overlap = ix * iy;
        if overlap > 0.0 && best_overlap.is_none_or(|(best, _)| overlap > best) {
            best_overlap = Some((overlap, scale));
        }
    }
    best_overlap.map(|(_, s)| s)
}

/// 同步查询指定窗口矩形所在在线显示器的真实 backing 缩放倍率（纯 CoreGraphics 查询，零 AppKit / 零 XPC）。
pub(crate) fn display_backing_scale_for_rect(
    origin_x: f64,
    origin_y: f64,
    width: f64,
    height: f64,
) -> Option<f32> {
    let active_ids = match core_graphics::display::CGDisplay::active_displays() {
        Ok(ids) if !ids.is_empty() => ids,
        _ => vec![core_graphics::display::CGDisplay::main().id],
    };
    let mut displays = Vec::with_capacity(active_ids.len());
    for id in active_ids {
        let disp = core_graphics::display::CGDisplay::new(id);
        let bounds = disp.bounds();
        let lw = bounds.size.width;
        let lh = bounds.size.height;
        if !lw.is_finite() || !lh.is_finite() || lw < 2.0 || lh < 2.0 {
            continue;
        }
        let pw = match disp.display_mode() {
            Some(mode) if mode.pixel_width() >= 2 => mode.pixel_width(),
            _ => disp.pixels_wide(),
        };
        if pw < 2 {
            continue;
        }
        let scale = (pw as f64 / lw) as f32;
        if scale.is_finite() && scale >= 1.0 {
            displays.push((bounds.origin.x, bounds.origin.y, lw, lh, scale));
        }
    }
    select_display_scale_for_window(&displays, origin_x, origin_y, width, height)
}

// ─────────────────────────────────────────────────────────────────────────────
// 显示模式枚举与动态切换（Item #4）+ 桌面壁纸缩略图（Item #6）
// ─────────────────────────────────────────────────────────────────────────────

/// 通用 +1 所有权 CF 对象 RAII 包装，确保任何分支退出都释放 CFRelease。
pub(super) struct CfOwned(NonNull<c_void>);

impl CfOwned {
    pub(super) fn from_raw(ptr: *mut c_void) -> Option<Self> {
        NonNull::new(ptr).map(Self)
    }

    pub(super) fn as_ptr(&self) -> *mut c_void {
        self.0.as_ptr()
    }
}

impl Drop for CfOwned {
    fn drop(&mut self) {
        // SAFETY: self.0 由 Create/Copy 规则拥有 +1 引用，此处配对 CFRelease。
        unsafe { raw::CFRelease(self.0.as_ptr().cast_const()) };
    }
}

/// CoreVideo `CVDisplayLinkRef` RAII 守卫，确保任何路径退出均执行 `CVDisplayLinkRelease`。
struct CvDisplayLinkOwned(NonNull<c_void>);

impl CvDisplayLinkOwned {
    fn create_for_display(display_id: u32) -> Option<Self> {
        let mut link: *mut c_void = std::ptr::null_mut();
        // SAFETY: `link` 为合法出参指针；返回 0（`kCVReturnSuccess`）且非空时调用方拥有 +1 引用，
        // 交由 `CvDisplayLinkOwned::drop` 配对 `CVDisplayLinkRelease`。
        let status = unsafe { raw::CVDisplayLinkCreateWithCGDisplay(display_id, &mut link) };
        if status != 0 {
            return None;
        }
        NonNull::new(link).map(Self)
    }

    fn nominal_output_video_refresh_period(&self) -> crate::refresh_rate::CvTime {
        // SAFETY: `self.0` 为存活中的有效 `CVDisplayLinkRef`，纯只读名义刷新周期查询。
        unsafe { raw::CVDisplayLinkGetNominalOutputVideoRefreshPeriod(self.0.as_ptr()) }
    }
}

impl Drop for CvDisplayLinkOwned {
    fn drop(&mut self) {
        // SAFETY: `self.0` 由 `CVDisplayLinkCreateWithCGDisplay` 拥有 +1 引用，此处配对释放。
        unsafe { raw::CVDisplayLinkRelease(self.0.as_ptr()) };
    }
}

/// 同步查询指定显示器（`None` 为主屏）的真实最高刷新率（Hz，5 级降级链，零 AppKit 依赖、零 TCC 弹窗）。
///
/// 依次尝试：
/// 1. `CGDisplayCopyDisplayMode` → `CGDisplayModeGetRefreshRate`；
/// 2. 进程持有的虚拟显示器 `HeldVirtualDisplay` 实际激活刷新率；
/// 3. `CVDisplayLinkCreateWithCGDisplay` → `CVDisplayLinkGetNominalOutputVideoRefreshPeriod`；
/// 4. `CGDisplayCopyAllDisplayModes(target_id, null)` 中匹配当前逻辑宽高的最大刷新率；
/// 5. 安全兜底 `Some(60)`（绝不返回 `None` 导致上层回退 380fps）。
pub(crate) fn display_max_refresh_hz(display_id: Option<u32>) -> Option<u32> {
    use crate::refresh_rate::{
        normalize_refresh_hz_f64, normalize_refresh_hz_u32, refresh_hz_from_cv_time,
        resolve_refresh_hz_fallback,
    };

    let target_id = display_id.unwrap_or_else(main_display_id);
    // `kCGNullDirectDisplay == 0` 绝不是有效显示器 ID，避免 CoreVideo 静默回落到主屏。
    if target_id == 0 {
        return Some(crate::refresh_rate::SAFE_FALLBACK_REFRESH_HZ);
    }

    // Tier 1：CGDisplayCopyDisplayMode → CGDisplayModeGetRefreshRate（同时抓取当前逻辑宽高留给 Tier 4）。
    // SAFETY: 纯只读查询当前显示模式，遵循 Copy Rule（+1 或 null），交由 CfOwned 自动释放。
    let cur_mode = CfOwned::from_raw(unsafe { raw::CGDisplayCopyDisplayMode(target_id) });
    let (tier1_rate, cur_dims) = match cur_mode.as_ref() {
        Some(mode) => {
            // SAFETY: `mode.as_ptr()` 为有效 `CGDisplayModeRef`，以下均为纯只读属性查询。
            let (rate, w, h) = unsafe {
                (
                    raw::CGDisplayModeGetRefreshRate(mode.as_ptr()),
                    raw::CGDisplayModeGetWidth(mode.as_ptr()),
                    raw::CGDisplayModeGetHeight(mode.as_ptr()),
                )
            };
            (Some(rate), (w > 0 && h > 0).then_some((w, h)))
        }
        None => (None, None),
    };
    if let Some(hz) = tier1_rate.and_then(normalize_refresh_hz_f64) {
        return Some(hz);
    }

    // Tier 2：本进程持有的虚拟显示器记录的实际激活刷新率。
    if let Some(hz) = super::privacy_and_virtual::virtual_display_refresh_hz(target_id)
        .and_then(normalize_refresh_hz_u32)
    {
        return Some(hz);
    }

    // 若既非本进程虚拟屏、`CGDisplayCopyDisplayMode` 也返回 null，说明目标显示器离线或 ID 无效；
    // 跳过 CVDisplayLink（防止其对无效 ID 静默回落到主屏刷新率），直接走 Tier 5 安全兜底 60Hz。
    if cur_mode.is_none() {
        return Some(crate::refresh_rate::SAFE_FALLBACK_REFRESH_HZ);
    }

    // Tier 3：CoreVideo CVDisplayLink 名义刷新周期（覆盖 ProMotion / Retina 返回 0.0 的情况）。
    let cv_period = CvDisplayLinkOwned::create_for_display(target_id)
        .map(|link| link.nominal_output_video_refresh_period());
    if let Some(hz) = cv_period.and_then(refresh_hz_from_cv_time) {
        return Some(hz);
    }

    // Tier 4：扫描 CGDisplayCopyAllDisplayModes(target_id, null) 中匹配当前逻辑尺寸的最大刷新率。
    let mut matching_rates = Vec::new();
    if let Some((cur_w, cur_h)) = cur_dims {
        if let Some(modes) = copy_all_display_modes(target_id, None) {
            let count = modes.count();
            for i in 0..count {
                // SAFETY: `i < count` 在合法范围内，`modes` 在循环期间保活。
                let raw_mode = unsafe { modes.value_at_index(i) };
                if raw_mode.is_null() {
                    continue;
                }
                // SAFETY: `raw_mode` 为 `modes` 数组持有的有效 `CGDisplayModeRef`。
                let (w, h, rate) = unsafe {
                    (
                        raw::CGDisplayModeGetWidth(raw_mode),
                        raw::CGDisplayModeGetHeight(raw_mode),
                        raw::CGDisplayModeGetRefreshRate(raw_mode),
                    )
                };
                if w == cur_w && h == cur_h {
                    matching_rates.push(rate);
                }
            }
        }
    }

    // Tier 4 汇总 + Tier 5 安全兜底 60Hz。
    Some(resolve_refresh_hz_fallback(
        tier1_rate,
        None,
        cv_period,
        &matching_rates,
    ))
}

/// 构造 `{ kCGDisplayShowDuplicateLowResolutionModes: kCFBooleanTrue }` 选项字典。
pub(super) fn duplicate_low_res_modes_options() -> Option<CFRetained<CFDictionary>> {
    // SAFETY: 读取框架导出的只读 extern static CFString 常量指针。
    let key = unsafe { raw::kCGDisplayShowDuplicateLowResolutionModes }?;
    let val = CFBoolean::new(true);
    let keys = [key as *const CFString as *const c_void];
    let values = [val as *const CFBoolean as *const c_void];
    // SAFETY: keys/values 为 1 个元素长的有效指针数组，key/val 均为 CF 对象。
    unsafe {
        CFDictionary::new(
            None,
            keys.as_ptr() as *mut *const c_void,
            values.as_ptr() as *mut *const c_void,
            1,
            &kCFTypeDictionaryKeyCallBacks,
            &kCFTypeDictionaryValueCallBacks,
        )
    }
}

pub(super) fn copy_all_display_modes(
    display_id: u32,
    opts: Option<&CFDictionary>,
) -> Option<CFRetained<CFArray>> {
    let opts_ptr = opts
        .map(|d| d as *const CFDictionary)
        .unwrap_or_else(std::ptr::null);
    // SAFETY: opts_ptr 为 null 或有效 CFDictionary；返回值为 +1 retained CFArray（可为 null）。
    let ptr = unsafe { raw::CGDisplayCopyAllDisplayModes(display_id, opts_ptr) };
    // SAFETY: CGDisplayCopyAllDisplayModes 遵循 Copy Rule，非空时返回 +1 所有权引用。
    NonNull::new(ptr).map(|nn| unsafe { CFRetained::from_raw(nn) })
}

pub(super) type DisplayModeMetrics = (u32, u32, u32, u32, u32, bool);

pub(super) fn mode_metrics(mode: *const c_void) -> Option<DisplayModeMetrics> {
    // SAFETY: mode 为有效 CGDisplayModeRef，以下均为纯只读属性查询。
    let usable = unsafe { raw::CGDisplayModeIsUsableForDesktopGUI(mode) };
    if !usable {
        return None;
    }
    // SAFETY: 同上，mode 有效。
    let (w, h, pw, ph, hz_raw) = unsafe {
        (
            raw::CGDisplayModeGetWidth(mode),
            raw::CGDisplayModeGetHeight(mode),
            raw::CGDisplayModeGetPixelWidth(mode),
            raw::CGDisplayModeGetPixelHeight(mode),
            raw::CGDisplayModeGetRefreshRate(mode),
        )
    };
    let w = u32::try_from(w).ok()?;
    let h = u32::try_from(h).ok()?;
    let pw = u32::try_from(pw).ok()?;
    let ph = u32::try_from(ph).ok()?;
    let refresh_hz = if hz_raw.is_finite() && hz_raw > 0.0 {
        hz_raw.round() as u32
    } else {
        0
    };
    let is_hidpi = pw > w;
    Some((w, h, pw, ph, refresh_hz, is_hidpi))
}

/// 查询指定显示器的当前合成帧缓冲像素分辨率（backing pixels，优先读取 `CGDisplayCopyDisplayMode`，回退 `CGDisplay::pixels_wide/high`）。
pub(crate) fn display_backing_resolution(display_id: u32) -> Option<Resolution> {
    // SAFETY: 纯只读查询当前显示模式，返回 +1 所有权 CF 对象或 null，交由 CfOwned 自动释放。
    let mode_ptr = unsafe { raw::CGDisplayCopyDisplayMode(display_id) };
    if let Some(mode) = CfOwned::from_raw(mode_ptr) {
        // SAFETY: mode 为有效 CGDisplayModeRef。
        let (pw, ph) = unsafe {
            (
                raw::CGDisplayModeGetPixelWidth(mode.as_ptr()),
                raw::CGDisplayModeGetPixelHeight(mode.as_ptr()),
            )
        };
        if let (Ok(w), Ok(h)) = (u32::try_from(pw), u32::try_from(ph)) {
            if w >= 2 && h >= 2 {
                return Some(Resolution::new(w, h).to_even());
            }
        }
    }
    let cg_disp = core_graphics::display::CGDisplay::new(display_id);
    let w = u32::try_from(cg_disp.pixels_wide()).ok()?;
    let h = u32::try_from(cg_disp.pixels_high()).ok()?;
    if w < 2 || h < 2 {
        return None;
    }
    Some(Resolution::new(w, h).to_even())
}

/// 同步查询指定显示器（`None` 表示主显示器）面板的原生像素分辨率（基于 `kDisplayModeNativeFlag`，零 AppKit、零 TCC 弹窗）。
///
/// 仅作尽力而为（best-effort）查询：
/// - 在 `display_id == Some(0)`、离线/失效显示器、镜像组（`CGDisplayIsInMirrorSet`）、
///   虚拟显示器或缺失原生标志的设备上返回 `None`，调用方应回退至 [`main_display_backing_resolution`]；
/// - 若显示器处于 90°/270° 旋转态（`CGDisplayRotation`），同步交换宽高使其与当前桌面朝向一致。
pub(crate) fn display_native_resolution(display_id: Option<u32>) -> Option<Resolution> {
    let target_id = display_id.unwrap_or_else(main_display_id);
    if target_id == 0 {
        return None;
    }
    // SAFETY: 纯只读 CoreGraphics 显示器在线与镜像组查询（boolean_t 非零为真），零 AppKit/TCC 依赖。
    let (is_online, is_mirrored) = unsafe {
        (
            raw::CGDisplayIsOnline(target_id) != 0,
            raw::CGDisplayIsInMirrorSet(target_id) != 0,
        )
    };
    if !is_online || is_mirrored {
        return None;
    }

    let opts = duplicate_low_res_modes_options();
    let modes = copy_all_display_modes(target_id, opts.as_deref()).or_else(|| {
        opts.as_ref().and_then(|_| {
            // SAFETY: 仅在显示器仍在线时回退无 options 重试，避免对刚离线/销毁 ID 发双次 WindowServer IPC。
            if unsafe { raw::CGDisplayIsOnline(target_id) != 0 } {
                copy_all_display_modes(target_id, None)
            } else {
                None
            }
        })
    })?;

    let count = modes.count();
    let mut candidates = Vec::with_capacity(usize::try_from(count.max(0)).unwrap_or(0));
    for i in 0..count {
        // SAFETY: `i < count` 在合法范围内，`modes` 在循环期间保活。
        let raw_mode = unsafe { modes.value_at_index(i) };
        if raw_mode.is_null() {
            continue;
        }
        // SAFETY: `raw_mode` 为 `modes` 数组持有的有效 `CGDisplayModeRef`，以下均为只读属性查询。
        let (pw, ph, io_flags, usable) = unsafe {
            (
                raw::CGDisplayModeGetPixelWidth(raw_mode),
                raw::CGDisplayModeGetPixelHeight(raw_mode),
                raw::CGDisplayModeGetIOFlags(raw_mode),
                raw::CGDisplayModeIsUsableForDesktopGUI(raw_mode),
            )
        };
        if let (Ok(pixel_width), Ok(pixel_height)) = (u32::try_from(pw), u32::try_from(ph)) {
            candidates.push(crate::native_panel::DisplayModeNativeCandidate {
                pixel_width,
                pixel_height,
                io_flags,
                usable_for_desktop: usable,
            });
        }
    }
    let res = crate::native_panel::select_native_panel_resolution(&candidates)?;
    // SAFETY: 纯只读 CoreGraphics 显示器旋转角度查询，零 AppKit/TCC 依赖。
    let rotation = unsafe { raw::CGDisplayRotation(target_id) };
    Some(crate::native_panel::apply_display_rotation(res, rotation))
}

/// 枚举主显示器可用桌面显示模式（960..=3840 × 600..=2160，去重偏好 HiDPI 与高刷）。
pub(crate) fn list_main_display_modes() -> Vec<crate::DisplayModePreset> {
    let display_id = main_display_id();
    if display_id == 0 {
        return Vec::new();
    }
    let opts = duplicate_low_res_modes_options();
    let Some(modes) = copy_all_display_modes(display_id, opts.as_deref()) else {
        return Vec::new();
    };

    // SAFETY: 纯查询当前显示模式，返回值遵循 Copy Rule（+1 或 null）。
    let cur_mode = CfOwned::from_raw(unsafe { raw::CGDisplayCopyDisplayMode(display_id) });
    let cur_dims = cur_mode.as_ref().and_then(|m| {
        // SAFETY: m.as_ptr() 为有效 CGDisplayModeRef。
        let (w, h) = unsafe {
            (
                raw::CGDisplayModeGetWidth(m.as_ptr()),
                raw::CGDisplayModeGetHeight(m.as_ptr()),
            )
        };
        Some((u32::try_from(w).ok()?, u32::try_from(h).ok()?))
    });

    let mut dedup: BTreeMap<(u32, u32), crate::DisplayModePreset> = BTreeMap::new();
    let count = modes.count();
    for i in 0..count {
        // SAFETY: i < count 在合法范围内；modes 在整个循环内保活。
        let raw_mode = unsafe { modes.value_at_index(i) };
        if raw_mode.is_null() {
            continue;
        }
        let Some((w, h, pw, ph, refresh_hz, is_hidpi)) = mode_metrics(raw_mode) else {
            continue;
        };
        if !(960..=3840).contains(&w) || !(600..=2160).contains(&h) {
            continue;
        }
        let candidate = crate::DisplayModePreset {
            width: w,
            height: h,
            pixel_width: pw,
            pixel_height: ph,
            refresh_hz,
            is_hidpi,
            is_current: cur_dims == Some((w, h)),
        };
        match dedup.get(&(w, h)) {
            Some(existing)
                if (existing.is_hidpi, existing.refresh_hz)
                    >= (candidate.is_hidpi, candidate.refresh_hz) => {}
            _ => {
                dedup.insert((w, h), candidate);
            }
        }
    }

    let mut result: Vec<crate::DisplayModePreset> = dedup.into_values().collect();
    result.sort_by(|a, b| b.width.cmp(&a.width).then_with(|| b.height.cmp(&a.height)));
    result
}

/// 主显示器显示模式 RAII 守卫：切换分辨率并在退出/Drop 时自动恢复原始模式。
pub(crate) struct DisplayModeGuard {
    display_id: u32,
    original_mode: NonNull<c_void>,
    original_res: Resolution,
    modified: bool,
}

// SAFETY: CGDisplayModeRef 是 CoreGraphics 不可变 CF 对象（CFRetain/CFRelease 线程安全），
// DisplayModeGuard 独占其 +1 所有权，且所有可变操作仅经 `&mut self` 进行。
unsafe impl Send for DisplayModeGuard {}

impl DisplayModeGuard {
    /// 捕获主显示器当前显示模式（失败返回 `None`）。
    pub(crate) fn capture_current() -> Option<Self> {
        let display_id = main_display_id();
        // SAFETY: CGDisplayCopyDisplayMode 返回 +1 所有权引用或 null。
        let mode_ptr = NonNull::new(unsafe { raw::CGDisplayCopyDisplayMode(display_id) })?;
        // SAFETY: mode_ptr 为有效 CGDisplayModeRef。
        let (w, h) = unsafe {
            (
                raw::CGDisplayModeGetWidth(mode_ptr.as_ptr()),
                raw::CGDisplayModeGetHeight(mode_ptr.as_ptr()),
            )
        };
        let original_res = main_display_logical_resolution().or_else(|| {
            let w = u32::try_from(w).ok()?;
            let h = u32::try_from(h).ok()?;
            let r = Resolution::new(w, h).to_even();
            (r.width >= 2 && r.height >= 2).then_some(r)
        });
        let Some(original_res) = original_res else {
            // SAFETY: mode_ptr 拥有 +1 引用，失败分支立即释放。
            unsafe { raw::CFRelease(mode_ptr.as_ptr().cast_const()) };
            return None;
        };
        Some(Self {
            display_id,
            original_mode: mode_ptr,
            original_res,
            modified: false,
        })
    }

    /// 捕获时记录的主显示器原始逻辑分辨率。
    pub(crate) fn original_resolution(&self) -> Resolution {
        self.original_res
    }

    /// 切换主显示器到匹配 `(target_w, target_h)` 的最佳可用模式（偏好 HiDPI 与高刷）。
    pub(crate) fn switch_to(&mut self, target_w: u32, target_h: u32) -> Result<Resolution, String> {
        let opts = duplicate_low_res_modes_options();
        let modes = copy_all_display_modes(self.display_id, opts.as_deref())
            .ok_or_else(|| "CGDisplayCopyAllDisplayModes 返回空".to_string())?;

        let mut best: Option<(*const c_void, DisplayModeMetrics)> = None;
        let count = modes.count();
        for i in 0..count {
            // SAFETY: i < count，modes 在整个函数期间保活。
            let raw_mode = unsafe { modes.value_at_index(i) };
            if raw_mode.is_null() {
                continue;
            }
            let Some(metrics) = mode_metrics(raw_mode) else {
                continue;
            };
            let (w, h, _pw, _ph, refresh_hz, is_hidpi) = metrics;
            if w != target_w || h != target_h {
                continue;
            }
            match best {
                Some((_, (_, _, _, _, best_hz, best_hidpi)))
                    if (best_hidpi, best_hz) >= (is_hidpi, refresh_hz) => {}
                _ => best = Some((raw_mode, metrics)),
            }
        }
        let (target_mode, best_metrics) =
            best.ok_or_else(|| format!("未找到可用的显示模式 {target_w}x{target_h}"))?;

        // 幂等短路：当前显示模式已与最佳目标模式完全一致（逻辑/物理分辨率、刷新率、HiDPI 状态全同）时，
        // 直接返回逻辑分辨率，避免无意义的 CGDisplaySetDisplayMode 闪屏与 120ms 阻塞。
        // SAFETY: 纯只读查询当前显示模式，返回 +1 引用或 null，由 CfOwned 配对 CFRelease。
        let cur_mode = CfOwned::from_raw(unsafe { raw::CGDisplayCopyDisplayMode(self.display_id) });
        if let Some(cur) = cur_mode.as_ref() {
            if mode_metrics(cur.as_ptr()) == Some(best_metrics) {
                return Ok(Resolution::new(best_metrics.0, best_metrics.1).to_even());
            }
        }

        let mut config: *mut c_void = std::ptr::null_mut();
        // SAFETY: config 是合法出参。
        let begin_status = unsafe { raw::CGBeginDisplayConfiguration(&mut config) };
        if begin_status != 0 || config.is_null() {
            return Err(format!(
                "CGBeginDisplayConfiguration 失败: CGError {begin_status}"
            ));
        }

        // SAFETY: config 为有效事务句柄；target_mode 在 modes CFArray 存活期内有效。
        let cfg_status = unsafe {
            raw::CGConfigureDisplayWithDisplayMode(
                config,
                self.display_id,
                target_mode,
                std::ptr::null(),
            )
        };
        if cfg_status != 0 {
            // SAFETY: 配置失败必须取消事务释放 CGDisplayConfigRef。
            let _ = unsafe { raw::CGCancelDisplayConfiguration(config) };
            return Err(format!(
                "CGConfigureDisplayWithDisplayMode({target_w}x{target_h}) 失败: CGError {cfg_status}"
            ));
        }

        // SAFETY: 事务已配置，1 = kCGConfigureForSession（仅本会话生效）。
        let complete_status =
            unsafe { raw::CGCompleteDisplayConfiguration(config, K_CG_CONFIGURE_FOR_SESSION) };
        if complete_status != 0 {
            return Err(format!(
                "CGCompleteDisplayConfiguration 失败: CGError {complete_status}"
            ));
        }
        self.modified = true;

        // 以有界步长快速轮询等待 WindowServer 生效目标逻辑分辨率，避免固定 120ms 盲等。
        super::display_power_helpers::wait_for_logical_resolution_with(
            target_w,
            target_h,
            Duration::from_millis(200),
            Duration::from_millis(10),
            main_display_logical_resolution,
        )
        .ok_or_else(|| "切换显示模式后无法读取主显示器逻辑分辨率".to_string())
    }

    /// 恢复为捕获时的原始显示模式（幂等）。
    pub(crate) fn restore(&mut self) {
        if !self.modified {
            return;
        }
        let mut config: *mut c_void = std::ptr::null_mut();
        // SAFETY: config 是合法出参。
        let begin_status = unsafe { raw::CGBeginDisplayConfiguration(&mut config) };
        if begin_status == 0 && !config.is_null() {
            // SAFETY: config 与 self.original_mode 均有效。
            let cfg_status = unsafe {
                raw::CGConfigureDisplayWithDisplayMode(
                    config,
                    self.display_id,
                    self.original_mode.as_ptr(),
                    std::ptr::null(),
                )
            };
            if cfg_status == 0 {
                // SAFETY: 事务已配置，1 = kCGConfigureForSession。
                let _ = unsafe {
                    raw::CGCompleteDisplayConfiguration(config, K_CG_CONFIGURE_FOR_SESSION)
                };
            } else {
                // SAFETY: 配置失败取消事务释放句柄。
                let _ = unsafe { raw::CGCancelDisplayConfiguration(config) };
            }
        }
        self.modified = false;
    }
}

impl Drop for DisplayModeGuard {
    fn drop(&mut self) {
        self.restore();
        // SAFETY: original_mode 由 CGDisplayCopyDisplayMode 返回 +1 所有权，此处配对释放。
        unsafe { raw::CFRelease(self.original_mode.as_ptr().cast_const()) };
    }
}

/// 编码一张 CGImageSource 缩略图到 JPEG 字节流。
fn encode_thumbnail_jpeg(
    image_source: *const c_void,
    max_px: u32,
    quality: f64,
) -> Option<Vec<u8>> {
    // SAFETY: 读取 ImageIO 只读 extern static CFString 键常量。
    let (always_key, max_px_key, transform_key, quality_key) = unsafe {
        (
            raw::kCGImageSourceCreateThumbnailFromImageAlways?,
            raw::kCGImageSourceThumbnailMaxPixelSize?,
            raw::kCGImageSourceCreateThumbnailWithTransform?,
            raw::kCGImageDestinationLossyCompressionQuality?,
        )
    };
    let bool_true = CFBoolean::new(true);
    let max_px_num = CFNumber::new_i32(i32::try_from(max_px.max(1)).unwrap_or(i32::MAX));
    let thumb_keys = [
        always_key as *const CFString as *const c_void,
        max_px_key as *const CFString as *const c_void,
        transform_key as *const CFString as *const c_void,
    ];
    let thumb_vals = [
        bool_true as *const CFBoolean as *const c_void,
        &*max_px_num as *const CFNumber as *const c_void,
        bool_true as *const CFBoolean as *const c_void,
    ];
    // SAFETY: thumb_keys/thumb_vals 为 3 个合法 CF 对象指针。
    let thumb_opts = unsafe {
        CFDictionary::new(
            None,
            thumb_keys.as_ptr() as *mut *const c_void,
            thumb_vals.as_ptr() as *mut *const c_void,
            3,
            &kCFTypeDictionaryKeyCallBacks,
            &kCFTypeDictionaryValueCallBacks,
        )
    }?;
    // SAFETY: image_source 与 thumb_opts 均合法，返回 +1 CGImageRef 或 null。
    let thumb_img = CfOwned::from_raw(unsafe {
        raw::CGImageSourceCreateThumbnailAtIndex(
            image_source,
            0,
            &*thumb_opts as *const CFDictionary as *const c_void,
        )
    })?;

    // SAFETY: 创建可变 CFData（容量 0 = 按需增长，返回 +1 所有权）。
    let cf_data = CfOwned::from_raw(unsafe { raw::CFDataCreateMutable(std::ptr::null(), 0) })?;
    let jpeg_uti = CFString::from_str("public.jpeg");
    // SAFETY: cf_data 与 jpeg_uti 均有效，count = 1。
    let dest = CfOwned::from_raw(unsafe {
        raw::CGImageDestinationCreateWithData(cf_data.as_ptr(), &*jpeg_uti, 1, std::ptr::null())
    })?;

    let quality_num = CFNumber::new_f64(quality);
    let dest_keys = [quality_key as *const CFString as *const c_void];
    let dest_vals = [&*quality_num as *const CFNumber as *const c_void];
    // SAFETY: dest_keys/dest_vals 为 1 个合法 CF 对象指针。
    let dest_props = unsafe {
        CFDictionary::new(
            None,
            dest_keys.as_ptr() as *mut *const c_void,
            dest_vals.as_ptr() as *mut *const c_void,
            1,
            &kCFTypeDictionaryKeyCallBacks,
            &kCFTypeDictionaryValueCallBacks,
        )
    }?;

    // SAFETY: dest、thumb_img、dest_props 均有效。
    unsafe {
        raw::CGImageDestinationAddImage(
            dest.as_ptr(),
            thumb_img.as_ptr().cast_const(),
            &*dest_props as *const CFDictionary as *const c_void,
        );
        if !raw::CGImageDestinationFinalize(dest.as_ptr()) {
            return None;
        }
    }

    // SAFETY: finalize 成功后从 cf_data 读取字节切片（存活期覆盖本次拷贝）。
    let len = unsafe { raw::CFDataGetLength(cf_data.as_ptr().cast_const()) };
    if len <= 0 {
        return None;
    }
    // SAFETY: len > 0 时 CFDataGetBytePtr 返回至少 len 字节的可读连续内存。
    let ptr = unsafe { raw::CFDataGetBytePtr(cf_data.as_ptr().cast_const()) };
    if ptr.is_null() {
        return None;
    }
    // SAFETY: ptr 非空且长度为 len。
    let slice = unsafe { std::slice::from_raw_parts(ptr, len as usize) };
    Some(slice.to_vec())
}

/// 读取当前主显示器桌面壁纸并生成低体积 JPEG 缩略图（零 TCC 弹窗）。
pub(crate) fn main_display_wallpaper_jpeg(max_width: u32, max_height: u32) -> Option<Vec<u8>> {
    if max_width == 0 || max_height == 0 {
        return None;
    }
    let image_source = autoreleasepool(|_| -> Option<CfOwned> {
        let ws_cls = AnyClass::get(cstr!("NSWorkspace"))?;
        let screen_cls = AnyClass::get(cstr!("NSScreen"))?;
        // SAFETY: NSWorkspace.sharedWorkspace 是标准类方法，返回共享实例。
        let ws: Option<Retained<AnyObject>> = unsafe { msg_send![ws_cls, sharedWorkspace] };
        let ws = ws?;

        // SAFETY: NSScreen.mainScreen 是标准类方法，无参可返回 nil。
        let main_screen: Option<Retained<AnyObject>> = unsafe { msg_send![screen_cls, mainScreen] };
        let screen = match main_screen {
            Some(s) => s,
            None => {
                // SAFETY: NSScreen.screens 是标准类方法，返回 NSArray<NSScreen *>。
                let screens: Option<Retained<AnyObject>> =
                    unsafe { msg_send![screen_cls, screens] };
                let screens = screens?;
                // SAFETY: NSArray.firstObject 返回首个元素或 nil。
                let first: Option<Retained<AnyObject>> =
                    unsafe { msg_send![&*screens, firstObject] };
                first?
            }
        };

        // SAFETY: desktopImageURLForScreen: 接收有效 NSScreen*，返回 NSURL*（toll-free CFURLRef）或 nil。
        let url: Option<Retained<AnyObject>> =
            unsafe { msg_send![&*ws, desktopImageURLForScreen: &*screen] };
        let url = url?;

        // SAFETY: url 为 toll-free bridged CFURLRef，返回 +1 CGImageSourceRef 或 null。
        CfOwned::from_raw(unsafe {
            raw::CGImageSourceCreateWithURL(
                (&*url as *const AnyObject).cast::<c_void>(),
                std::ptr::null(),
            )
        })
    })?;

    let initial_max_px = max_width.max(max_height).max(1);
    super::display_power_helpers::select_wallpaper_jpeg_with(initial_max_px, |max_px, quality| {
        encode_thumbnail_jpeg(image_source.as_ptr().cast_const(), max_px, quality)
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// App Nap 抑制与实时线程 QoS 提升（维持 120fps 不被后台节流）
// ─────────────────────────────────────────────────────────────────────────────

/// RAII 声明高优先级实时会话活动，防止 macOS App Nap 在长时 120fps 运行期间
/// 降低定时器与采集/编解码线程调度优先级。
pub(crate) struct LatencyCriticalActivity {
    retained: Option<(Retained<AnyObject>, Retained<AnyObject>)>,
}

// SAFETY: `NSProcessInfo` 是线程安全的，`beginActivityWithOptions:reason:` 返回的
// activity token 仅用于最终配对调用 `endActivity:`，可在创建或工作线程安全持有并 Drop。
unsafe impl Send for LatencyCriticalActivity {}
// SAFETY: 仅持有不可变 Foundation 对象句柄且无内部可变共享状态，Drop 需要独占 `&mut self`。
unsafe impl Sync for LatencyCriticalActivity {}

impl LatencyCriticalActivity {
    pub(crate) fn begin(reason: &str, keep_display_awake: bool) -> Self {
        let mut options = NS_ACTIVITY_USER_INITIATED | NS_ACTIVITY_LATENCY_CRITICAL;
        if keep_display_awake {
            options |= NS_ACTIVITY_IDLE_DISPLAY_SLEEP_DISABLED;
        }
        let sanitized = reason.replace('\0', " ");
        let Ok(c_reason) = std::ffi::CString::new(sanitized) else {
            return Self { retained: None };
        };
        let retained = autoreleasepool(|_| -> Option<(Retained<AnyObject>, Retained<AnyObject>)> {
            let pi_cls = AnyClass::get(cstr!("NSProcessInfo"))?;
            let ns_cls = AnyClass::get(cstr!("NSString"))?;
            // SAFETY: `NSProcessInfo.processInfo` 返回进程级单例。
            let info: Option<Retained<AnyObject>> = unsafe { msg_send![pi_cls, processInfo] };
            let info = info?;
            // SAFETY: `c_reason` 为合法 NUL 结尾 UTF-8 字符串，返回自动释放 NSString。
            let ns_reason: Option<Retained<AnyObject>> =
                unsafe { msg_send![ns_cls, stringWithUTF8String: c_reason.as_ptr()] };
            let ns_reason = ns_reason?;
            // SAFETY: `options` 为 `NSActivityOptions` (u64)，`ns_reason` 为非空 NSString*。
            let token: Option<Retained<AnyObject>> = unsafe {
                msg_send![&*info, beginActivityWithOptions: options, reason: &*ns_reason]
            };
            let token = token?;
            Some((info, token))
        });
        Self { retained }
    }
}

impl Drop for LatencyCriticalActivity {
    fn drop(&mut self) {
        if let Some((info, token)) = self.retained.take() {
            autoreleasepool(|_| {
                // SAFETY: `info` 与 `token` 来自成对的 `beginActivityWithOptions:reason:`。
                unsafe {
                    let _: () = msg_send![&*info, endActivity: &*token];
                }
            });
        }
    }
}

/// 将当前操作系统线程提升至 `QOS_CLASS_USER_INTERACTIVE`（`0x21`）。
pub(crate) fn promote_current_thread_qos() {
    // SAFETY: `pthread_set_qos_class_self_np` 对任意用户态 pthread 均为安全系统调用，
    // 传入合法 `QOS_CLASS_USER_INTERACTIVE`（0x21）与相对优先级 0。
    let _ = unsafe { raw::pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0) };
}

/// 检查系统 `login.framework` 是否导出 `SACLockScreenImmediate`（仅解析符号，不锁屏）。
#[cfg(test)]
pub(crate) fn has_lock_screen_symbol() -> bool {
    // SAFETY: `LOGIN_FRAMEWORK_PATH` 与 `cstr!("SACLockScreenImmediate")` 为静态 NUL 结尾 C 字符串；
    // 若 `dlopen` 返回非空句柄则配对调用 `dlclose`，绝不解引用或调用目标函数指针。
    unsafe {
        let handle = raw::dlopen(LOGIN_FRAMEWORK_PATH.as_ptr(), RTLD_LAZY);
        if handle.is_null() {
            return false;
        }
        let sym = raw::dlsym(handle, cstr!("SACLockScreenImmediate").as_ptr());
        let ok = !sym.is_null();
        let _ = raw::dlclose(handle);
        ok
    }
}

/// 动态加载并调用零参锁屏符号；框架或符号不可用时诚实返回 `false`（绝不误用 `pmset displaysleepnow` 伪报成功）。
///
/// # Safety
/// 若 `framework_path` 中存在 `symbol`，其导出 ABI 必须为 `extern "C" fn()`。
pub(super) unsafe fn lock_screen_with_symbol(
    framework_path: &std::ffi::CStr,
    symbol: &std::ffi::CStr,
) -> bool {
    // SAFETY: `framework_path` 与 `symbol` 为有效 NUL 结尾 C 字符串；调用方保证匹配符号 ABI 为 `extern "C" fn()`，且非空句柄必配对 `dlclose`。
    unsafe {
        let handle = raw::dlopen(framework_path.as_ptr(), RTLD_LAZY);
        if handle.is_null() {
            return false;
        }
        let sym = raw::dlsym(handle, symbol.as_ptr());
        let invoked = if !sym.is_null() {
            let lock_fn: extern "C" fn() = std::mem::transmute(sym);
            lock_fn();
            true
        } else {
            false
        };
        let _ = raw::dlclose(handle);
        invoked
    }
}

/// 立即锁定当前 macOS 登录会话屏幕（调用 `SACLockScreenImmediate`；不可用时诚实返回 `false`，绝不以仅熄屏的 `pmset displaysleepnow` 伪报成功）。
pub(crate) fn lock_screen_now() -> bool {
    // SAFETY: `LOGIN_FRAMEWORK_PATH` 中的 `SACLockScreenImmediate` 为 Apple `login.framework` 零参 `extern "C" fn()`。
    unsafe { lock_screen_with_symbol(LOGIN_FRAMEWORK_PATH, cstr!("SACLockScreenImmediate")) }
}

// ─────────────────────────────────────────────────────────────────────────────
// 显示器休眠检测、锁屏检测与 IOKit 亮屏唤醒（TokenBoom/rabbitcontrol-macos#2）
// ─────────────────────────────────────────────────────────────────────────────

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

/// 查询指定显示器或当前在线主显示器是否处于休眠/熄屏状态。
pub(crate) fn is_display_asleep(display_id: Option<u32>) -> bool {
    if let Some(id) = display_id {
        // SAFETY: `CGDisplayIsAsleep` 为 CoreGraphics 纯只读查询函数，无副作用。
        return unsafe { raw::CGDisplayIsAsleep(id) != 0 };
    }

    let main_id = main_display_id();
    let mut ids = [0u32; MAX_ONLINE_DISPLAYS];
    let mut count = 0u32;
    // SAFETY: `ids` 容量为 `MAX_ONLINE_DISPLAYS`，`count` 为有效栈出参。
    let status = unsafe {
        raw::CGGetOnlineDisplayList(MAX_ONLINE_DISPLAYS as u32, ids.as_mut_ptr(), &mut count)
    };
    if is_headless_zero_display_state(status, count, main_id) {
        return false;
    }
    if status != K_CG_ERROR_SUCCESS || count == 0 {
        // SAFETY: `CGDisplayIsAsleep` 为 CoreGraphics 纯只读查询函数。
        return unsafe { raw::CGDisplayIsAsleep(main_id) != 0 };
    }

    let n = (count as usize).min(MAX_ONLINE_DISPLAYS);
    let mut states = [(0u32, false); MAX_ONLINE_DISPLAYS];
    for i in 0..n {
        let id = ids[i];
        // SAFETY: `id` 来自系统返回的在线显示器列表，`CGDisplayIsAsleep` 为纯只读查询。
        let asleep = unsafe { raw::CGDisplayIsAsleep(id) != 0 };
        states[i] = (id, asleep);
    }
    // SAFETY: `main_id` 为主显示器 ID，`CGDisplayIsAsleep` 为纯只读查询。
    let main_fallback = unsafe { raw::CGDisplayIsAsleep(main_id) != 0 };
    evaluate_displays_asleep(&states[..n], main_id, main_fallback)
}

/// 从 `CFDictionary` 安全读取布尔标志键（兼容 `CFBoolean` 与 `CFNumber != 0`）。
pub(super) fn dict_bool_flag(dict: &CFDictionary, key_name: &str) -> bool {
    let key = CFString::from_str(key_name);
    let key_ptr: *const c_void = CFRetained::as_ptr(&key).as_ptr().cast();
    // SAFETY: `dict` 为有效 `CFDictionary`，`key_ptr` 为有效 `CFString` 键，返回值由 `dict` 持有。
    let raw_val = unsafe { dict.value(key_ptr) };
    let Some(val_ptr) = NonNull::new(raw_val.cast_mut()) else {
        return false;
    };
    // SAFETY: 非空字典值是合法 CF 对象且存活期受 `dict` 保护；以下 downcast 经 CFGetTypeID 校验。
    let cf_val: &CFType = unsafe { val_ptr.cast::<CFType>().as_ref() };
    if let Some(b) = cf_val.downcast_ref::<CFBoolean>() {
        return b.as_bool();
    }
    if let Some(n) = cf_val.downcast_ref::<CFNumber>() {
        return n
            .as_i64()
            .map(|v| v != 0)
            .or_else(|| n.as_f64().map(|v| v != 0.0))
            .unwrap_or(false);
    }
    false
}

/// 查询当前 macOS 图形会话是否处于锁屏状态（`CGSessionCopyCurrentDictionary` → `CGSSessionScreenIsLocked`）。
pub(crate) fn is_screen_locked() -> bool {
    // SAFETY: 无参纯查询函数，遵循 CoreFoundation Copy Rule（非空时拥有 +1 引用）。
    let raw_dict = unsafe { raw::CGSessionCopyCurrentDictionary() };
    let Some(dict_ptr) = NonNull::new(raw_dict.cast_mut()) else {
        return false;
    };
    // SAFETY: `raw_dict` 非空且遵循 Copy Rule，交由 `CFRetained` 保证任何路径退出均执行 `CFRelease`。
    let dict: CFRetained<CFDictionary> = unsafe { CFRetained::from_raw(dict_ptr) };
    dict_bool_flag(&dict, "CGSSessionScreenIsLocked")
}

/// 清洗并截断唤醒声明原因字符串（替换 NUL/控制字符，按 UTF-16 长度 ≤ 128 截断，空串回退默认值）。
pub(crate) fn sanitize_wake_reason(reason: &str) -> String {
    let cleaned: String = reason
        .chars()
        .map(|c| if c == '\0' || c.is_control() { ' ' } else { c })
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return DEFAULT_WAKE_REASON.to_string();
    }
    let mut out = String::new();
    let mut utf16_len = 0usize;
    for ch in trimmed.chars() {
        let ch_len = ch.len_utf16();
        if utf16_len + ch_len > MAX_WAKE_REASON_UTF16_LEN {
            break;
        }
        out.push(ch);
        utf16_len += ch_len;
    }
    if out.is_empty() {
        DEFAULT_WAKE_REASON.to_string()
    } else {
        out
    }
}

/// IOKit `IOPMAssertionDeclareUserActivity` RAII 守卫（`Send`，不可复制）。
///
/// `Drop` 时若 `assertion_id != 0` 自动调用 `IOPMAssertionRelease` 并将 ID 置零。
#[derive(Debug)]
pub(crate) struct DisplayWakeAssertion {
    pub(super) assertion_id: u32,
}

impl DisplayWakeAssertion {
    /// 构造内部 RAII 守卫（`assertion_id == 0` 表示空操作）。
    pub(super) fn new(assertion_id: u32) -> Self {
        Self { assertion_id }
    }
}

impl Drop for DisplayWakeAssertion {
    fn drop(&mut self) {
        let id = std::mem::replace(&mut self.assertion_id, 0);
        if id != 0 {
            // SAFETY: `id` 来自 `IOPMAssertionDeclareUserActivity` 成功返回的有效 `IOPMAssertionID`，
            // 本结构独占其所有权并在 Drop 时至多释放一次。
            let _ = unsafe { raw::IOPMAssertionRelease(id) };
        }
    }
}

/// 若显示器处于休眠态，通过 IOKit `IOPMAssertionDeclareUserActivity` 触发亮屏并按 50ms 步进有界等待。
pub(crate) fn wake_display_if_asleep(
    reason: &str,
    max_wait: Duration,
) -> Result<Option<DisplayWakeAssertion>, String> {
    if !is_display_asleep(None) {
        return Ok(None);
    }

    let sanitized = sanitize_wake_reason(reason);
    let cf_reason = CFString::from_str(&sanitized);
    let mut assertion_id: u32 = 0;

    // SAFETY: `cf_reason` 为有效非空 `CFString`（长度 ≤ 128），`K_IOPM_USER_ACTIVE_LOCAL = 0` 为合法枚举，
    // `assertion_id` 为有效栈出参；成功时由下方 `DisplayWakeAssertion` 立即接管释放责任。
    let ret = unsafe {
        raw::IOPMAssertionDeclareUserActivity(
            &*cf_reason as *const CFString,
            K_IOPM_USER_ACTIVE_LOCAL,
            &mut assertion_id,
        )
    };
    if ret != K_IO_RETURN_SUCCESS {
        tracing::warn!(
            io_return = ret,
            reason = %sanitized,
            "IOPMAssertionDeclareUserActivity 唤醒显示器失败"
        );
        return Err(format!(
            "IOPMAssertionDeclareUserActivity 失败: IOReturn 0x{:08x} ({ret})",
            ret as u32
        ));
    }

    // 立即包装进 RAII 守卫，保证即便后续提前返回或 panic 也能正确释放 assertion。
    let assertion = DisplayWakeAssertion::new(assertion_id);
    let bounded_wait = max_wait.min(MAX_DISPLAY_WAKE_WAIT);
    let start = Instant::now();
    let mut awake = !is_display_asleep(None);
    while !awake {
        let Some(remaining) = bounded_wait.checked_sub(start.elapsed()) else {
            break;
        };
        if remaining.is_zero() {
            break;
        }
        std::thread::sleep(remaining.min(DISPLAY_WAKE_POLL_INTERVAL));
        awake = !is_display_asleep(None);
    }

    let elapsed_ms = start.elapsed().as_millis();
    let locked = is_screen_locked();
    if awake {
        tracing::info!(
            elapsed_ms,
            screen_locked = locked,
            assertion_id = assertion.assertion_id,
            "macOS 显示器已唤醒"
        );
    } else {
        tracing::warn!(
            elapsed_ms,
            max_wait_ms = bounded_wait.as_millis(),
            screen_locked = locked,
            assertion_id = assertion.assertion_id,
            "等待 macOS 显示器唤醒超时（可能仍处于熄屏/合盖或锁屏状态）"
        );
    }
    Ok(Some(assertion))
}
