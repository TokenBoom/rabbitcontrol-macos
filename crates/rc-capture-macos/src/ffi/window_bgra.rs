//! 单应用窗口采集的 CoreGraphics 窗口元数据查询与 CoreVideo `32BGRA` 阴影裁剪/幽灵壳 FFI 桥接。
//!
//! 部分透明阴影裁剪与幽灵壳像素检测流程借鉴自 OpenUU（MIT License, Copyright (c) 2026 onekb）。
//! 与 [`super::window_stream`] 配合使用，将全部 `unsafe` 严格收敛在 `crate::ffi` 模块内。

use std::ffi::c_void;
use std::ptr::NonNull;

use objc2_core_foundation::{
    kCFTypeDictionaryKeyCallBacks, kCFTypeDictionaryValueCallBacks, CFArray, CFBoolean,
    CFDictionary, CFNumber, CFRetained, CFString, CFType, CGRect,
};
use objc2_core_video::{
    kCVPixelBufferHeightKey, kCVPixelBufferIOSurfacePropertiesKey,
    kCVPixelBufferPixelFormatTypeKey, kCVPixelBufferWidthKey, kCVPixelFormatType_32BGRA,
    kCVReturnSuccess, CVBuffer, CVPixelBuffer, CVPixelBufferCreate, CVPixelBufferGetBaseAddress,
    CVPixelBufferGetBytesPerRow, CVPixelBufferGetHeight, CVPixelBufferGetPixelFormatType,
    CVPixelBufferGetWidth, CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferPool,
    CVPixelBufferUnlockBaseAddress,
};
use rc_types::Resolution;

use crate::window_sck::shadow_crop::{
    analyze_bgra_shadow_margin, crop_and_scale_bgra_into, has_visible_bgra_pixels,
    AlphaTrimDecision, PixelCropRect, WindowDispatchQos,
};

use super::{raw, PixelBufferHandle};

/// `kCGWindowListOptionIncludingWindow`（CGWindow.h：`1 << 3`）。
const K_CG_WINDOW_LIST_OPTION_INCLUDING_WINDOW: u32 = 1 << 3;
/// `QOS_CLASS_USER_INTERACTIVE`（pthread/qos.h：`0x21`）。
const QOS_CLASS_USER_INTERACTIVE: u32 = 0x21;
/// `QOS_CLASS_USER_INITIATED`（pthread/qos.h：`0x19`）。
const QOS_CLASS_USER_INITIATED: u32 = 0x19;

mod cg_raw {
    use objc2_core_foundation::{CFArray, CFString};

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        pub static kCGWindowBounds: Option<&'static CFString>;
        pub static kCGWindowLayer: Option<&'static CFString>;
        pub static kCGWindowIsOnscreen: Option<&'static CFString>;

        pub fn CGWindowListCopyWindowInfo(option: u32, relative_to_window: u32) -> *const CFArray;
    }
}

/// CoreGraphics 查询到的单窗元数据快照（零 AppKit 主线程依赖）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct CgWindowInfo {
    /// 窗口逻辑原点 X（全局 CoreGraphics 点坐标）。
    pub origin_x: f64,
    /// 窗口逻辑原点 Y（全局 CoreGraphics 点坐标）。
    pub origin_y: f64,
    /// 窗口逻辑宽度（点）。
    pub logical_width: f64,
    /// 窗口逻辑高度（点）。
    pub logical_height: f64,
    /// 窗口层级（`0` 为普通窗，`> 0` 为浮动弹窗/菜单）。
    pub layer: i32,
    /// 窗口当前是否在屏幕上（最小化或位于其他 Space 时为 `false`）。
    pub is_onscreen: bool,
}

/// 同步查询指定 `CGWindowID` 是否存在及其逻辑尺寸、层级与在屏状态。
///
/// 返回 `None` 表示窗口已关闭或不存在。
pub(crate) fn query_cg_window_info(window_id: u32) -> Option<CgWindowInfo> {
    // SAFETY: 纯 CoreGraphics 只读查询，返回 +1 retain 的 CFArrayRef 或 null；下方立即交由 CFRetained 托管释放。
    let arr_ptr = unsafe {
        cg_raw::CGWindowListCopyWindowInfo(K_CG_WINDOW_LIST_OPTION_INCLUDING_WINDOW, window_id)
    };
    let arr_nonnull = NonNull::new(arr_ptr.cast_mut())?;
    // SAFETY: CGWindowListCopyWindowInfo 遵循 Create/Copy 规则返回 +1 所有权 CFArray。
    let array: CFRetained<CFArray> = unsafe { CFRetained::from_raw(arr_nonnull) };
    if array.count() <= 0 {
        return None;
    }
    // SAFETY: 已确认 count > 0，索引 0 合法；返回值在 array 存活期内有效。
    let raw_dict = unsafe { array.value_at_index(0) };
    let dict_ptr = NonNull::new(raw_dict.cast_mut())?;
    // SAFETY: 非空数组元素为 CFType 对象，经 downcast_ref 运行时校验为 CFDictionary。
    let dict: &CFDictionary = unsafe { dict_ptr.cast::<CFType>().as_ref() }.downcast_ref()?;

    let mut rect = CGRect::default();
    // SAFETY: kCGWindowBounds 是 CoreGraphics 静态常量 CFString；读取只读键无副作用。
    if let Some(bounds_key) = unsafe { cg_raw::kCGWindowBounds } {
        let key: *const c_void = (bounds_key as *const CFString).cast();
        // SAFETY: dict 有效、key 为有效 CFString 指针。
        let raw_bounds = unsafe { dict.value(key) };
        if let Some(bounds_ptr) = NonNull::new(raw_bounds.cast_mut()) {
            // SAFETY: 非空字典值为 CFType，downcast_ref 运行时校验为 CFDictionary。
            let bounds_val: &CFType = unsafe { bounds_ptr.cast::<CFType>().as_ref() };
            if let Some(bounds_dict) = bounds_val.downcast_ref::<CFDictionary>() {
                // SAFETY: bounds_dict 有效、rect 为栈上可写出参。
                let _ = unsafe {
                    raw::CGRectMakeWithDictionaryRepresentation(
                        bounds_dict as *const CFDictionary,
                        &mut rect,
                    )
                };
            }
        }
    }

    let mut layer = 0i32;
    // SAFETY: kCGWindowLayer 是 CoreGraphics 静态常量 CFString。
    if let Some(layer_key) = unsafe { cg_raw::kCGWindowLayer } {
        let key: *const c_void = (layer_key as *const CFString).cast();
        // SAFETY: dict 与 key 均有效。
        let raw_layer = unsafe { dict.value(key) };
        if let Some(layer_ptr) = NonNull::new(raw_layer.cast_mut()) {
            // SAFETY: 非空值为 CFType，经 downcast_ref 运行时校验为 CFNumber。
            let layer_val: &CFType = unsafe { layer_ptr.cast::<CFType>().as_ref() };
            if let Some(num) = layer_val.downcast_ref::<CFNumber>() {
                layer = num.as_i32().unwrap_or(0);
            }
        }
    }

    let mut is_onscreen = false;
    // SAFETY: kCGWindowIsOnscreen 是 CoreGraphics 静态常量 CFString。
    if let Some(onscreen_key) = unsafe { cg_raw::kCGWindowIsOnscreen } {
        let key: *const c_void = (onscreen_key as *const CFString).cast();
        // SAFETY: dict 与 key 均有效。
        let raw_onscreen = unsafe { dict.value(key) };
        if let Some(onscreen_ptr) = NonNull::new(raw_onscreen.cast_mut()) {
            // SAFETY: 非空值为 CFType，经 downcast_ref 运行时校验为 CFBoolean。
            let onscreen_val: &CFType = unsafe { onscreen_ptr.cast::<CFType>().as_ref() };
            if let Some(flag) = onscreen_val.downcast_ref::<CFBoolean>() {
                is_onscreen = flag.value();
            }
        }
    }

    Some(CgWindowInfo {
        origin_x: rect.origin.x,
        origin_y: rect.origin.y,
        logical_width: rect.size.width,
        logical_height: rect.size.height,
        layer,
        is_onscreen,
    })
}

/// 将当前窗口采集线程设置为目标 QoS（非焦点窗与弹窗使用 `USER_INITIATED`，避免抢占全屏）。
pub(crate) fn set_current_thread_window_qos(qos: WindowDispatchQos) {
    let class = match qos {
        WindowDispatchQos::UserInteractive => QOS_CLASS_USER_INTERACTIVE,
        WindowDispatchQos::UserInitiated => QOS_CLASS_USER_INITIATED,
    };
    // SAFETY: 仅作用于当前线程，class 为有效 pthread QoS 常量，相对优先级 0 合法。
    unsafe {
        let _ = raw::pthread_set_qos_class_self_np(class, 0);
    }
}

/// 对单帧 `CVPixelBuffer` 做 `32BGRA` 可见性与阴影外框检测的结果。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum BgraInspectResult {
    /// 非 `32BGRA` 格式（如 `'420v'`），无需 BGRA 幽灵壳与阴影分析。
    NotBgra,
    /// 16×12 网格全部像素 `alpha < 16`，属透明空幽灵壳，应直接丢弃。
    GhostShell,
    /// 可见 `32BGRA` 帧，附带首帧阴影裁剪决策（非首帧固定为 `NoTrim`）。
    Visible(AlphaTrimDecision),
}

struct ReadLockGuard<'a>(&'a CVPixelBuffer);

impl<'a> ReadLockGuard<'a> {
    fn lock(pb: &'a CVPixelBuffer) -> Option<Self> {
        // SAFETY: `pb` 由存活的 `PixelBufferHandle` 保活，以 `ReadOnly` 锁定并在 Drop 配对解锁。
        let rv = unsafe { CVPixelBufferLockBaseAddress(pb, CVPixelBufferLockFlags::ReadOnly) };
        if rv == kCVReturnSuccess {
            Some(Self(pb))
        } else {
            None
        }
    }
}

impl Drop for ReadLockGuard<'_> {
    fn drop(&mut self) {
        // SAFETY: 与 `ReadLockGuard::lock` 严格配对解锁。
        unsafe { CVPixelBufferUnlockBaseAddress(self.0, CVPixelBufferLockFlags::ReadOnly) };
    }
}

struct WriteLockGuard<'a>(&'a CVPixelBuffer);

impl<'a> WriteLockGuard<'a> {
    fn lock(pb: &'a CVPixelBuffer) -> Option<Self> {
        // SAFETY: `pb` 为本函数独占新分配的 `CVPixelBuffer`，以读写标志 0 锁定并在 Drop 配对解锁。
        let rv = unsafe { CVPixelBufferLockBaseAddress(pb, CVPixelBufferLockFlags(0)) };
        if rv == kCVReturnSuccess {
            Some(Self(pb))
        } else {
            None
        }
    }
}

impl Drop for WriteLockGuard<'_> {
    fn drop(&mut self) {
        // SAFETY: 与 `WriteLockGuard::lock` 严格配对解锁。
        unsafe { CVPixelBufferUnlockBaseAddress(self.0, CVPixelBufferLockFlags(0)) };
    }
}

/// 只读检查 `32BGRA` `CVPixelBuffer` 是否为全透明幽灵壳，并在首帧执行透明阴影裁剪分析。
pub(crate) fn inspect_bgra_pixel_buffer(
    handle: &PixelBufferHandle,
    logical_width: f32,
    logical_height: f32,
    fallback_scale: f32,
    run_shadow_trim: bool,
) -> BgraInspectResult {
    let pb = &*handle.0;
    if CVPixelBufferGetPixelFormatType(pb) != kCVPixelFormatType_32BGRA {
        return BgraInspectResult::NotBgra;
    }
    let Some(_guard) = ReadLockGuard::lock(pb) else {
        return BgraInspectResult::Visible(AlphaTrimDecision::NoTrim);
    };
    let base = CVPixelBufferGetBaseAddress(pb) as *const u8;
    let width = CVPixelBufferGetWidth(pb);
    let height = CVPixelBufferGetHeight(pb);
    let bpr = CVPixelBufferGetBytesPerRow(pb);
    let Some(total_len) = bpr.checked_mul(height) else {
        return BgraInspectResult::Visible(AlphaTrimDecision::NoTrim);
    };
    if base.is_null() || width == 0 || height == 0 {
        return BgraInspectResult::GhostShell;
    }
    // SAFETY: `pb` 已加 ReadOnly 锁，`[base, base + bpr * height)` 在有效映射内存内。
    let slice = unsafe { std::slice::from_raw_parts(base, total_len) };
    if !has_visible_bgra_pixels(slice, width, height, bpr) {
        return BgraInspectResult::GhostShell;
    }
    let decision = if run_shadow_trim {
        analyze_bgra_shadow_margin(
            slice,
            width,
            height,
            bpr,
            logical_width,
            logical_height,
            fallback_scale,
        )
    } else {
        AlphaTrimDecision::NoTrim
    };
    BgraInspectResult::Visible(decision)
}

/// 可复用 `32BGRA` IOSurface 像素缓冲池（用于自定义弹窗 CPU 裁剪回退路径，避免逐帧重建字典与表面）。
pub(crate) struct BgraCropPool {
    pool: CFRetained<CVPixelBufferPool>,
    resolution: Resolution,
}

// SAFETY: `CVPixelBufferPool` 是线程安全 CoreFoundation 对象，由单一 `WindowSckBackend` 独占持有与释放。
unsafe impl Send for BgraCropPool {}

impl BgraCropPool {
    /// 按目标裁剪输出分辨率创建 `32BGRA` + IOSurface 支撑的 `CVPixelBufferPool`。
    pub(crate) fn new(resolution: Resolution) -> Option<Self> {
        if resolution.width == 0 || resolution.height == 0 {
            return None;
        }
        // SAFETY: 空字典参数全为合法静态回调与 0 条目。
        let empty_iosurface_dict = unsafe {
            CFDictionary::new(
                None,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                0,
                &kCFTypeDictionaryKeyCallBacks,
                &kCFTypeDictionaryValueCallBacks,
            )
        }?;
        let width_num = CFNumber::new_i32(i32::try_from(resolution.width).ok()?);
        let height_num = CFNumber::new_i32(i32::try_from(resolution.height).ok()?);
        let fmt_num = CFNumber::new_i32(kCVPixelFormatType_32BGRA as i32);

        // SAFETY: 以下 4 个键均为 CoreVideo 只读静态 CFString 常量。
        let keys: [*const c_void; 4] = unsafe {
            [
                (kCVPixelBufferWidthKey as *const CFString).cast(),
                (kCVPixelBufferHeightKey as *const CFString).cast(),
                (kCVPixelBufferPixelFormatTypeKey as *const CFString).cast(),
                (kCVPixelBufferIOSurfacePropertiesKey as *const CFString).cast(),
            ]
        };
        let values: [*const c_void; 4] = [
            (&*width_num as *const CFNumber).cast(),
            (&*height_num as *const CFNumber).cast(),
            (&*fmt_num as *const CFNumber).cast(),
            (&*empty_iosurface_dict as *const CFDictionary).cast(),
        ];
        // SAFETY: 栈上 4 条有效 CFString -> CFType 映射，使用标准 CFType retain/release 回调。
        let pb_attrs = unsafe {
            CFDictionary::new(
                None,
                keys.as_ptr() as *mut *const c_void,
                values.as_ptr() as *mut *const c_void,
                4,
                &kCFTypeDictionaryKeyCallBacks,
                &kCFTypeDictionaryValueCallBacks,
            )
        }?;
        let mut raw_pool: *mut CVPixelBufferPool = std::ptr::null_mut();
        // SAFETY: `pb_attrs` 有效，`raw_pool` 为栈上可写出参；返回 0 时写入 +1 retain 池句柄。
        let rv = unsafe {
            CVPixelBufferPool::create(None, None, Some(&pb_attrs), NonNull::from(&mut raw_pool))
        };
        if rv != kCVReturnSuccess {
            return None;
        }
        let nonnull = NonNull::new(raw_pool)?;
        // SAFETY: `CVPixelBufferPool::create` 按 Create 规则返回 +1 所有权引用。
        let pool = unsafe { CFRetained::from_raw(nonnull) };
        Some(Self { pool, resolution })
    }

    pub(crate) fn resolution(&self) -> Resolution {
        self.resolution
    }

    fn allocate_buffer(&self) -> Option<CFRetained<CVPixelBuffer>> {
        let mut raw_pb: *mut CVPixelBuffer = std::ptr::null_mut();
        // SAFETY: `self.pool` 有效，`raw_pb` 为栈上可写出参；成功时按 Create 规则返回 +1 引用。
        let rv = unsafe {
            CVPixelBufferPool::create_pixel_buffer(None, &self.pool, NonNull::from(&mut raw_pb))
        };
        if rv != kCVReturnSuccess {
            return None;
        }
        let nonnull = NonNull::new(raw_pb)?;
        // SAFETY: `CVPixelBufferPoolCreatePixelBuffer` 返回 +1 所有权引用，交给 `CFRetained` 托管。
        Some(unsafe { CFRetained::from_raw(nonnull) })
    }
}

fn create_standalone_bgra_buffer(dst_w: usize, dst_h: usize) -> Option<CFRetained<CVPixelBuffer>> {
    // 构造 `{ kCVPixelBufferIOSurfacePropertiesKey: {} }` 以便新缓冲由 IOSurface 支撑，直通 VideoToolbox 硬件编码。
    // SAFETY: 空字典参数全为合法静态回调与 0 条目。
    let empty_iosurface_dict = unsafe {
        CFDictionary::new(
            None,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            0,
            &kCFTypeDictionaryKeyCallBacks,
            &kCFTypeDictionaryValueCallBacks,
        )
    }?;
    // SAFETY: `kCVPixelBufferIOSurfacePropertiesKey` 是 CoreVideo 静态常量 CFString。
    let key_ptr: *const c_void =
        unsafe { (kCVPixelBufferIOSurfacePropertiesKey as *const CFString).cast() };
    let val_ptr: *const c_void = (&*empty_iosurface_dict as *const CFDictionary).cast();
    let keys = [key_ptr];
    let values = [val_ptr];
    // SAFETY: 栈上 1 条有效 CFString -> CFDictionary 映射，使用标准 CFType retain/release 回调。
    let attrs = unsafe {
        CFDictionary::new(
            None,
            keys.as_ptr() as *mut *const c_void,
            values.as_ptr() as *mut *const c_void,
            1,
            &kCFTypeDictionaryKeyCallBacks,
            &kCFTypeDictionaryValueCallBacks,
        )
    }?;

    let mut raw_dst: *mut CVPixelBuffer = std::ptr::null_mut();
    // SAFETY: `attrs` 有效，`raw_dst` 为合法可写出参；返回 0 时写入 +1 retain 的 `CVPixelBufferRef`。
    let rv = unsafe {
        CVPixelBufferCreate(
            None,
            dst_w,
            dst_h,
            kCVPixelFormatType_32BGRA,
            Some(&attrs),
            NonNull::from(&mut raw_dst),
        )
    };
    if rv != kCVReturnSuccess {
        return None;
    }
    let dst_nonnull = NonNull::new(raw_dst)?;
    // SAFETY: `CVPixelBufferCreate` 按 Create 规则返回 +1 所有权引用，立即由 `CFRetained` 托管。
    Some(unsafe { CFRetained::from_raw(dst_nonnull) })
}

/// 按 `crop` 裁剪 `32BGRA` 像素缓冲并写入复用的 IOSurface `CVPixelBufferPool` 缓冲（目标尺寸 `dst_res`）。
///
/// 池内每帧独立分配避免与异步 `VtEncoder` 在途编码帧发生写入竞争，并透传色彩附件；
/// 若池创建失败则自动回退到单次 `CVPixelBufferCreate`。
pub(crate) fn crop_bgra_pixel_buffer_with_pool(
    pool_slot: &mut Option<BgraCropPool>,
    src: &PixelBufferHandle,
    crop: PixelCropRect,
    dst_res: Resolution,
) -> Option<PixelBufferHandle> {
    let src_pb = &*src.0;
    if CVPixelBufferGetPixelFormatType(src_pb) != kCVPixelFormatType_32BGRA {
        return None;
    }
    let dst_w = dst_res.width as usize;
    let dst_h = dst_res.height as usize;
    if dst_w == 0 || dst_h == 0 {
        return None;
    }

    if pool_slot
        .as_ref()
        .map_or(true, |p| p.resolution() != dst_res)
    {
        *pool_slot = BgraCropPool::new(dst_res);
    }
    let dst_pb = pool_slot
        .as_ref()
        .and_then(BgraCropPool::allocate_buffer)
        .or_else(|| create_standalone_bgra_buffer(dst_w, dst_h))?;

    let ok = {
        let _src_lock = ReadLockGuard::lock(src_pb)?;
        let _dst_lock = WriteLockGuard::lock(&dst_pb)?;
        let src_base = CVPixelBufferGetBaseAddress(src_pb) as *const u8;
        let dst_base = CVPixelBufferGetBaseAddress(&dst_pb) as *mut u8;
        let src_w = CVPixelBufferGetWidth(src_pb);
        let src_h = CVPixelBufferGetHeight(src_pb);
        let src_bpr = CVPixelBufferGetBytesPerRow(src_pb);
        let dst_bpr = CVPixelBufferGetBytesPerRow(&dst_pb);
        let (Some(src_len), Some(dst_len)) =
            (src_bpr.checked_mul(src_h), dst_bpr.checked_mul(dst_h))
        else {
            return None;
        };
        if src_base.is_null() || dst_base.is_null() {
            return None;
        }
        // SAFETY: `src_pb` 已加只读锁，`[src_base, src_base + src_len)` 在有效映射内存内。
        let src_slice = unsafe { std::slice::from_raw_parts(src_base, src_len) };
        // SAFETY: `dst_pb` 为本函数独占且已加写锁，`[dst_base, dst_base + dst_len)` 在有效映射内存内。
        let dst_slice = unsafe { std::slice::from_raw_parts_mut(dst_base, dst_len) };
        crop_and_scale_bgra_into(
            src_slice, src_w, src_h, src_bpr, crop, dst_slice, dst_w, dst_h, dst_bpr,
        )
    };
    if !ok {
        return None;
    }
    CVBuffer::propagate_attachments(src_pb, &dst_pb);
    Some(PixelBufferHandle(dst_pb))
}

/// 按 `crop` 裁剪 `32BGRA` 像素缓冲并写入新分配的 IOSurface 支撑 `CVPixelBuffer`（目标尺寸 `dst_res`）。
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn crop_bgra_pixel_buffer(
    src: &PixelBufferHandle,
    crop: PixelCropRect,
    dst_res: Resolution,
) -> Option<PixelBufferHandle> {
    let mut temp_pool = None;
    crop_bgra_pixel_buffer_with_pool(&mut temp_pool, src, crop, dst_res)
}
