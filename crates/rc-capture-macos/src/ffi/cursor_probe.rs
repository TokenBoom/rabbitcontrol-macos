//! macOS 系统鼠标光标可见性与形状探测（AppKit `NSCursor` + CoreGraphics）。
//!
//! 供智能鼠标模式（`"smart"`）低频轮询当前系统光标形状（箭头 / I-Beam / 手型 / 调整大小等），
//! 经控制通道同步给远端 Metal 渲染器本地叠加，避免被控端录屏烧录光标。

use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use objc2::encode::{Encoding, RefEncode};
use objc2::msg_send;
use objc2::runtime::{AnyClass, AnyObject};
use objc2_core_foundation::{CFString, CGPoint, CGRect, CGSize};

use crate::HostCursorInfo;

/// 不透明 CoreGraphics `CGImage` 标记类型，用于匹配 `-[NSImage CGImageForProposedRect:context:hints:]`
/// 的 `^{CGImage=}` ObjC 运行时编码校验。
#[repr(C)]
struct CGImageOpaque {
    _private: [u8; 0],
}

// SAFETY: `CGImageOpaque` 为零大小不透明结构体，指针编码精确对应 CoreGraphics `CGImageRef` (`^{CGImage=}`)。
unsafe impl RefEncode for CGImageOpaque {
    const ENCODING_REF: Encoding = Encoding::Pointer(&Encoding::Struct("CGImage", &[]));
}

/// `kCGImageAlphaPremultipliedFirst` (2) | `kCGBitmapByteOrder32Little` (2 << 12) = BGRA8 premultiplied.
const BITMAP_INFO_BGRA8_PREMUL: u32 = 2 | (2 << 12);

/// 光标位图宽高防御上限（与核心层 `MAX_CURSOR_DIM = 512` 对齐）。
const MAX_CURSOR_DIM: usize = 512;

/// `kCGInterpolationHigh = 3`，用于多倍 Representation 下采样到精确 2× 位图时保持边缘锐度。
const INTERPOLATION_QUALITY_HIGH: i32 = 3;

/// 非主线程异步派发光标探测到 `_dispatch_main_q` 的单次有界等待预算。
///
/// 保持短超时（120ms），确保被控端停机时 `HostSystemProbeWorker::drop` 的 `h.join()`
/// 绝不会因主队列停止泵送而长时间阻塞。
pub(crate) const CURSOR_PROBE_WAIT_TIMEOUT: Duration = Duration::from_millis(120);

/// 主线程事件循环未响应（如 CLI / `cargo test` 无 AppKit runloop 或主线程卡顿）导致超时后的退避冷却时长（毫秒）。
pub(crate) const CURSOR_PROBE_TIMEOUT_BACKOFF_MS: u64 = 1_000;

extern "C" {
    fn pthread_main_np() -> i32;
    static _dispatch_main_q: c_void;
    fn dispatch_async_f(
        queue: *const c_void,
        context: *mut c_void,
        work: extern "C" fn(*mut c_void),
    );
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGCursorIsVisible() -> u8;
    fn CGColorSpaceCreateWithName(name: &CFString) -> *mut c_void;
    fn CGColorSpaceCreateDeviceRGB() -> *mut c_void;
    fn CGColorSpaceRelease(space: *mut c_void);
    fn CGImageGetWidth(image: *const CGImageOpaque) -> usize;
    fn CGImageGetHeight(image: *const CGImageOpaque) -> usize;
    fn CGBitmapContextCreate(
        data: *mut c_void,
        width: usize,
        height: usize,
        bits_per_component: usize,
        bytes_per_row: usize,
        space: *const c_void,
        bitmap_info: u32,
    ) -> *mut c_void;
    fn CGContextSetInterpolationQuality(ctx: *mut c_void, quality: i32);
    fn CGContextDrawImage(ctx: *mut c_void, rect: CGRect, image: *const CGImageOpaque);
    fn CGContextRelease(ctx: *mut c_void);
}

struct ColorSpaceGuard(NonNull<c_void>);

impl Drop for ColorSpaceGuard {
    fn drop(&mut self) {
        // SAFETY: `self.0` 由 `CGColorSpaceCreateWithName` / `CGColorSpaceCreateDeviceRGB` 返回 +1 所有权引用，此处配对释放。
        unsafe { CGColorSpaceRelease(self.0.as_ptr()) };
    }
}

/// 优先构造 `kCGColorSpaceSRGB` 色彩空间，极端失败时回退 `DeviceRGB`（返回 +1 所有权交由 [`ColorSpaceGuard`] 托管）。
fn create_srgb_color_space() -> Option<ColorSpaceGuard> {
    // SAFETY: `super::raw::kCGColorSpaceSRGB` 为 CoreGraphics 只读静态 CFString 常量；
    // `CGColorSpaceCreateWithName` 与 `CGColorSpaceCreateDeviceRGB` 均按 Create Rule 返回 +1 引用并由 `ColorSpaceGuard::drop` 配对释放。
    let ptr = unsafe {
        let srgb = super::raw::kCGColorSpaceSRGB
            .map(|name| CGColorSpaceCreateWithName(name))
            .unwrap_or(std::ptr::null_mut());
        if !srgb.is_null() {
            srgb
        } else {
            CGColorSpaceCreateDeviceRGB()
        }
    };
    NonNull::new(ptr).map(ColorSpaceGuard)
}

struct BitmapContextGuard(NonNull<c_void>);

impl Drop for BitmapContextGuard {
    fn drop(&mut self) {
        // SAFETY: `self.0` 由 `CGBitmapContextCreate` 返回 +1 所有权引用，此处配对释放。
        unsafe { CGContextRelease(self.0.as_ptr()) };
    }
}

/// 将 CoreGraphics `kCGImageAlphaPremultipliedFirst | kCGBitmapByteOrder32Little` 预乘 BGRA8
/// 原地还原为直通 alpha BGRA8（与 `rc-render-macos` Metal 光标着色器匹配）。
pub(crate) fn unpremultiply_bgra_in_place(bgra: &mut [u8]) {
    for px in bgra.as_chunks_mut::<4>().0 {
        let a = px[3];
        if a == 0 {
            px[0] = 0;
            px[1] = 0;
            px[2] = 0;
        } else if a < 255 {
            let a16 = u16::from(a);
            let half = a16 / 2;
            px[0] = ((u16::from(px[0]) * 255 + half) / a16).min(255) as u8;
            px[1] = ((u16::from(px[1]) * 255 + half) / a16).min(255) as u8;
            px[2] = ((u16::from(px[2]) * 255 + half) / a16).min(255) as u8;
        }
    }
}

/// 检查直通 BGRA8 像素缓冲是否包含至少一个非零 alpha 像素。
///
/// 若所有像素 `alpha == 0`（如宿主设置空白透明占位光标或后台图像尚未绘制），
/// 上层绝不可将其作为 `visible = true` 的自定义光标下发，否则对端智能鼠标会变隐形。
pub(crate) fn has_visible_alpha(bgra: &[u8]) -> bool {
    bgra.as_chunks::<4>().0.iter().any(|px| px[3] > 0)
}

/// 构造表示当前被控端光标不可见的 [`HostCursorInfo`]。
fn hidden_cursor_info() -> HostCursorInfo {
    HostCursorInfo {
        visible: false,
        shape_id: 0,
        width: 0,
        height: 0,
        hotspot_x: 0,
        hotspot_y: 0,
        scale_pct: 0,
        bgra: Vec::new(),
    }
}

/// 组装 [`HostCursorInfo`]：全透明位图直接收敛为 `visible = false, shape_id = 0`。
pub(crate) fn finalize_cursor_info(
    width: u32,
    height: u32,
    hotspot_x: i32,
    hotspot_y: i32,
    scale_pct: u16,
    bgra: Vec<u8>,
) -> HostCursorInfo {
    if width == 0 || height == 0 || !has_visible_alpha(&bgra) {
        return hidden_cursor_info();
    }
    let shape_id = fnv1a_cursor_shape_id(width, height, hotspot_x, hotspot_y, scale_pct, &bgra);
    HostCursorInfo {
        visible: true,
        shape_id,
        width,
        height,
        hotspot_x,
        hotspot_y,
        scale_pct,
        bgra,
    }
}

/// 结合 `CGCursorIsVisible()` 与 `NSCursor` 位图探测结果收敛最终可见性：
///
/// 现代 macOS 上已弃用的 `CGCursorIsVisible()` 可能偶发误报 `0`；只要 `NSCursor` 能提取到
/// 有效且非全透明的光标位图，就绝不因 `cg_visible == false` 将其隐藏。仅当 `NSCursor`
/// 未返回有效非透明位图且 `!cg_visible`（或位图本身全透明）时，才返回 `visible = false`。
pub(crate) fn resolve_cursor_visibility(
    cg_visible: bool,
    info: Option<HostCursorInfo>,
) -> Option<HostCursorInfo> {
    match info {
        Some(cursor) => Some(cursor),
        None if !cg_visible => Some(hidden_cursor_info()),
        None => None,
    }
}

/// 基于尺寸、热点、逻辑缩放百分比与 BGRA 像素计算稳定的非零 64 位 FNV-1a 光标形状指纹。
pub(crate) fn fnv1a_cursor_shape_id(
    width: u32,
    height: u32,
    hotspot_x: i32,
    hotspot_y: i32,
    scale_pct: u16,
    bgra: &[u8],
) -> u64 {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0100_0000_01b3;

    let mut hash = OFFSET_BASIS;
    for byte in width
        .to_le_bytes()
        .into_iter()
        .chain(height.to_le_bytes())
        .chain(hotspot_x.to_le_bytes())
        .chain(hotspot_y.to_le_bytes())
        .chain(scale_pct.to_le_bytes())
        .chain(bgra.iter().copied())
    {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(PRIME);
    }
    if hash == 0 {
        1
    } else {
        hash
    }
}

/// 基于 `NSImage.size`（逻辑点）与 `CGImage` 物理像素尺寸推导归一化光标位图尺寸与 `scale_pct`：
/// - 若任一轴物理/逻辑像素比 `>= 1.5`（如 Retina 2×，或系统光标 5×/10× Representation），
///   统一归一化为精确 `2×`（`scale_pct = 200`），避免小逻辑尺寸 Retina 光标（如 Terminal.app
///   `9×18 pt / 18×36 px` I-Beam）被前端误判为 1× 而放大一倍，同时也阻止 5×/10× Rep 膨胀；
/// - 若原图即 `1×`（`< 1.5`），按精确 `1×`（`scale_pct = 100`）输出；
/// - 若目标尺寸超 `MAX_CURSOR_DIM`，按比例压回安全上限并重算实际 `scale_pct`。
pub(crate) fn compute_cursor_target_dims_and_scale(
    img_w_pt: f64,
    img_h_pt: f64,
    cg_w_px: usize,
    cg_h_px: usize,
) -> Option<(u32, u32, u16)> {
    if !img_w_pt.is_finite()
        || !img_h_pt.is_finite()
        || img_w_pt < 1.0
        || img_h_pt < 1.0
        || img_w_pt > 4096.0
        || img_h_pt > 4096.0
        || cg_w_px == 0
        || cg_h_px == 0
        || cg_w_px > 4096
        || cg_h_px > 4096
    {
        return None;
    }
    let ratio_x = (cg_w_px as f64) / img_w_pt;
    let ratio_y = (cg_h_px as f64) / img_h_pt;
    let desired_scale = if ratio_x >= 1.5 || ratio_y >= 1.5 {
        2.0
    } else {
        1.0
    };
    let mut target_w = (img_w_pt * desired_scale).round().max(1.0);
    let mut target_h = (img_h_pt * desired_scale).round().max(1.0);
    let max_dim = MAX_CURSOR_DIM as f64;
    let mut effective_scale = desired_scale;
    if target_w > max_dim || target_h > max_dim {
        let fit = (max_dim / target_w).min(max_dim / target_h);
        target_w = (target_w * fit).round().clamp(1.0, max_dim);
        target_h = (target_h * fit).round().clamp(1.0, max_dim);
        effective_scale = (target_w / img_w_pt).min(target_h / img_h_pt);
    }
    let scale_pct = (effective_scale * 100.0).round().clamp(50.0, 800.0) as u16;
    Some((target_w as u32, target_h as u32, scale_pct))
}

/// 将点坐标热点按 `NSImage` 点尺寸与实际 `CGImage` 像素尺寸比例换算并钳制到 `[0, dim - 1]`。
pub(crate) fn scale_hotspot_to_pixels(hotspot_pt: f64, image_pt_dim: f64, pixel_dim: u32) -> i32 {
    if pixel_dim == 0 {
        return 0;
    }
    let scaled = if hotspot_pt.is_finite() && image_pt_dim.is_finite() && image_pt_dim > 0.0 {
        (hotspot_pt * (f64::from(pixel_dim) / image_pt_dim)).round()
    } else if hotspot_pt.is_finite() {
        hotspot_pt.round()
    } else {
        0.0
    };
    let max_idx = (pixel_dim - 1) as i64;
    (scaled as i64).clamp(0, max_idx) as i32
}

/// 光标探测主线程异步派发的跳过原因（用于纯 Rust 门控/退避状态机离线单测）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CursorProbeSkipReason {
    /// 已有在途探测尚未在主线程执行完毕，禁止重复向 `_dispatch_main_q` 堆积。
    InFlight,
    /// 前次派发等待主线程超时，正处于退避冷却窗口内。
    Backoff,
}

/// 光标探测主线程派发的无锁门控与退避状态机。
///
/// - `in_flight` 配合 [`CursorProbePermit`] 的 `Drop` 守卫，保证任意时刻最多只有 1 个
///   异步探测任务在 `_dispatch_main_q` 中排队或执行；即便等待线程超时返回或发生 panic，
///   只要主队列尚未消费该任务，`in_flight` 保持为 `true`，杜绝每 40ms 重复堆积风暴与泄漏；
/// - `backoff_until_ms` 记录无主循环/主线程卡顿超时后的冷却截止时间（单调毫秒），
///   超时后至少冷却 `backoff_ms` 再尝试重新派发；主线程实际响应完成后由 `record_success()`
///   立即解除退避。
#[derive(Debug)]
pub(crate) struct CursorProbeGate {
    in_flight: AtomicBool,
    backoff_until_ms: AtomicU64,
    backoff_ms: u64,
}

impl CursorProbeGate {
    /// 创建门控状态机，`backoff_ms` 为超时后的最小冷却毫秒数。
    pub(crate) const fn new(backoff_ms: u64) -> Self {
        Self {
            in_flight: AtomicBool::new(false),
            backoff_until_ms: AtomicU64::new(0),
            backoff_ms,
        }
    }

    /// 尝试抢占唯一在途许可；若处于退避期或已有在途任务则返回跳过原因。
    pub(crate) fn try_acquire(
        &self,
        now_ms: u64,
    ) -> Result<CursorProbePermit<'_>, CursorProbeSkipReason> {
        let until = self.backoff_until_ms.load(Ordering::Acquire);
        if until != 0 && now_ms < until {
            return Err(CursorProbeSkipReason::Backoff);
        }
        if self
            .in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(CursorProbeSkipReason::InFlight);
        }
        Ok(CursorProbePermit { gate: self })
    }

    /// 记录一次主线程等待超时，推进单调不倒退的退避冷却截止时间。
    pub(crate) fn record_timeout(&self, now_ms: u64) {
        let until = now_ms.saturating_add(self.backoff_ms).max(1);
        self.backoff_until_ms.fetch_max(until, Ordering::Release);
    }

    /// 记录主线程成功完成一次采样，立即清除退避冷却标记。
    pub(crate) fn record_success(&self) {
        self.backoff_until_ms.store(0, Ordering::Release);
    }

    /// 查询当前是否存在在途探测任务（测试与诊断用）。
    #[cfg(test)]
    pub(crate) fn is_in_flight(&self) -> bool {
        self.in_flight.load(Ordering::Acquire)
    }
}

/// 光标探测在途 RAII 守卫：无论正常完成、提前返回还是 panic unwind，离开作用域必释放 `in_flight`。
#[derive(Debug)]
pub(crate) struct CursorProbePermit<'a> {
    gate: &'a CursorProbeGate,
}

impl Drop for CursorProbePermit<'_> {
    fn drop(&mut self) {
        self.gate.in_flight.store(false, Ordering::Release);
    }
}

static CURSOR_PROBE_GATE: CursorProbeGate = CursorProbeGate::new(CURSOR_PROBE_TIMEOUT_BACKOFF_MS);
static CURSOR_PROBE_EPOCH: OnceLock<Instant> = OnceLock::new();

fn monotonic_ms() -> u64 {
    let epoch = CURSOR_PROBE_EPOCH.get_or_init(Instant::now);
    epoch.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
}

/// 必须在 macOS 主线程调用：在 `autoreleasepool` 内完成全部 AppKit `NSCursor` / `NSImage` /
/// `CGImageForProposedRect` 访问与 BGRA8 像素拷贝，仅返回纯 Rust [`Option<HostCursorInfo>`]，
/// 绝不跨线程传递任何 ObjC/CF 裸指针。
fn sample_cursor_on_main_thread() -> Option<HostCursorInfo> {
    let sampled = objc2::rc::autoreleasepool(|_| {
        let ns_cursor_cls = AnyClass::get(c"NSCursor")?;
        // SAFETY: 当前位于 macOS 主线程；`currentSystemCursor` / `currentCursor` 为 `NSCursor` 类方法，
        // 返回 autoreleased `NSCursor*`（或 null），存活于外层 `autoreleasepool`。
        let cursor: *mut AnyObject = unsafe {
            let sys: *mut AnyObject = msg_send![ns_cursor_cls, currentSystemCursor];
            if sys.is_null() {
                msg_send![ns_cursor_cls, currentCursor]
            } else {
                sys
            }
        };
        if cursor.is_null() {
            return None;
        }

        // SAFETY: `cursor` 非空且为有效的 `NSCursor*`；`image` / `hotSpot` 为标准只读属性（主线程调用）。
        let (image, hot_spot): (*mut AnyObject, CGPoint) =
            unsafe { (msg_send![cursor, image], msg_send![cursor, hotSpot]) };
        if image.is_null() {
            return None;
        }

        // SAFETY: `image` 非空且为有效的 `NSImage*`（主线程调用）。
        let img_size: CGSize = unsafe { msg_send![image, size] };
        if !img_size.width.is_finite()
            || !img_size.height.is_finite()
            || img_size.width <= 0.0
            || img_size.height <= 0.0
        {
            return None;
        }

        let mut proposed_rect = CGRect::new(CGPoint::new(0.0, 0.0), img_size);
        // SAFETY: `proposed_rect` 为栈上有效 `CGRect`，`context`/`hints` 允许传 null，
        // 返回非保留的 `CGImageRef`（在当前主线程 `autoreleasepool` 与 `image` 存活期内有效）。
        let cg_image: *const CGImageOpaque = unsafe {
            msg_send![
                image,
                CGImageForProposedRect: std::ptr::addr_of_mut!(proposed_rect),
                context: std::ptr::null_mut::<AnyObject>(),
                hints: std::ptr::null::<AnyObject>()
            ]
        };
        if cg_image.is_null() {
            return None;
        }

        // SAFETY: `cg_image` 非空且指向有效的 `CGImageRef`。
        let (cg_w, cg_h) = unsafe { (CGImageGetWidth(cg_image), CGImageGetHeight(cg_image)) };
        let (width, height, scale_pct) =
            compute_cursor_target_dims_and_scale(img_size.width, img_size.height, cg_w, cg_h)?;
        let w_usize = width as usize;
        let h_usize = height as usize;
        let bytes_per_row = w_usize.checked_mul(4)?;
        let total_bytes = bytes_per_row.checked_mul(h_usize)?;
        let mut bgra = vec![0u8; total_bytes];

        let color_space = create_srgb_color_space()?;
        // SAFETY: `bgra` 缓冲区长度 `total_bytes == bytes_per_row * h_usize` 且在 `ctx` 生命周期内固定不变，
        // `color_space` 为有效的 sRGB/RGB 色彩空间，`BITMAP_INFO_BGRA8_PREMUL` 为 CoreGraphics 支持的 32 位 BGRA 布局。
        let ctx_ptr = unsafe {
            CGBitmapContextCreate(
                bgra.as_mut_ptr().cast::<c_void>(),
                w_usize,
                h_usize,
                8,
                bytes_per_row,
                color_space.0.as_ptr(),
                BITMAP_INFO_BGRA8_PREMUL,
            )
        };
        let ctx = BitmapContextGuard(NonNull::new(ctx_ptr)?);
        let draw_rect = CGRect::new(
            CGPoint::new(0.0, 0.0),
            CGSize::new(width as f64, height as f64),
        );
        // SAFETY: `ctx` 与 `cg_image` 均有效，`INTERPOLATION_QUALITY_HIGH` 为合法插值枚举，`draw_rect` 为有限宽高矩形。
        unsafe {
            CGContextSetInterpolationQuality(ctx.0.as_ptr(), INTERPOLATION_QUALITY_HIGH);
            CGContextDrawImage(ctx.0.as_ptr(), draw_rect, cg_image);
        }
        drop(ctx);
        drop(color_space);

        unpremultiply_bgra_in_place(&mut bgra);
        let hotspot_x = scale_hotspot_to_pixels(hot_spot.x, img_size.width, width);
        let hotspot_y = scale_hotspot_to_pixels(hot_spot.y, img_size.height, height);
        Some(finalize_cursor_info(
            width, height, hotspot_x, hotspot_y, scale_pct, bgra,
        ))
    });

    // SAFETY: `CGCursorIsVisible` 为无参 CoreGraphics 只读查询函数。
    let cg_visible = unsafe { CGCursorIsVisible() != 0 };
    resolve_cursor_visibility(cg_visible, sampled)
}

/// 探测当前 macOS 系统光标可见性与直通 BGRA8 像素形状快照。
///
/// - 所有 AppKit `NSCursor` / `NSImage` / `CGImageForProposedRect` 访问均严格限定在 macOS 主线程执行：
///   主线程调用时直接内联执行；后台线程调用时通过 `dispatch_async_f(&_dispatch_main_q, ...)` 异步派发
///   并做短有界等待（[`CURSOR_PROBE_WAIT_TIMEOUT`]），禁止 `dispatch_sync` 以防 ABBA 死锁；
/// - 通过 [`CURSOR_PROBE_GATE`] 的原子 `in_flight` 守卫与超时退避机制防止主线程卡顿或无主事件循环时
///   重复堆积主队列任务；
/// - 优先检查 `NSCursor.currentSystemCursor` / `currentCursor`；仅当未提取到有效非透明位图
///   且 `CGCursorIsVisible() == 0`（或位图全透明）时才返回 `visible = false, shape_id = 0`；
/// - 非图形桌面 / Headless 会话或主线程未响应时安全返回 `None`。
pub(crate) fn poll_host_cursor_shape() -> Option<HostCursorInfo> {
    // SAFETY: `pthread_main_np` 是 macOS 线程安全的无参查询函数。
    if unsafe { pthread_main_np() } != 0 {
        return sample_cursor_on_main_thread();
    }

    let Ok(permit) = CURSOR_PROBE_GATE.try_acquire(monotonic_ms()) else {
        return None;
    };

    struct AsyncCursorWork {
        _permit: CursorProbePermit<'static>,
        done: Arc<(Mutex<Option<Option<HostCursorInfo>>>, Condvar)>,
    }

    extern "C" fn cursor_probe_trampoline(ctx: *mut c_void) {
        // SAFETY: `ctx` 是下方 `Box::into_raw` 移交所有权的堆对象，由本主线程回调唯一接管并在结束后安全释放。
        let work = unsafe { Box::from_raw(ctx.cast::<AsyncCursorWork>()) };
        let res =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(sample_cursor_on_main_thread))
                .unwrap_or(None);

        CURSOR_PROBE_GATE.record_success();
        let (lock, cvar) = &*work.done;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some(res);
        cvar.notify_all();
        drop(guard);
        // `work._permit` 随 `work` 析构释放 `in_flight`。
        drop(work);
    }

    let done: Arc<(Mutex<Option<Option<HostCursorInfo>>>, Condvar)> =
        Arc::new((Mutex::new(None), Condvar::new()));
    let boxed = Box::new(AsyncCursorWork {
        _permit: permit,
        done: Arc::clone(&done),
    });
    let ctx = Box::into_raw(boxed).cast::<c_void>();
    // SAFETY: `_dispatch_main_q` 是 libdispatch 全局主队列符号；`ctx` 指向堆分配对象，
    // 所有权转移给主线程回调 `cursor_probe_trampoline`。
    unsafe {
        dispatch_async_f(
            std::ptr::addr_of!(_dispatch_main_q),
            ctx,
            cursor_probe_trampoline,
        );
    }

    let (lock, cvar) = &*done;
    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    let deadline = Instant::now() + CURSOR_PROBE_WAIT_TIMEOUT;
    while guard.is_none() {
        let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
            drop(guard);
            CURSOR_PROBE_GATE.record_timeout(monotonic_ms());
            return None;
        };
        let (g, wait_res) = cvar
            .wait_timeout(guard, rem)
            .unwrap_or_else(|e| e.into_inner());
        guard = g;
        if wait_res.timed_out() && guard.is_none() {
            drop(guard);
            CURSOR_PROBE_GATE.record_timeout(monotonic_ms());
            return None;
        }
    }
    guard.take().flatten()
}
