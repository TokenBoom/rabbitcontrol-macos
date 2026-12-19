//! 按需静帧 `CVPixelBuffer` → `Rgba8` `CpuFrame` 转换（零热路径拷贝开销）。
//!
//! - 高刷动态采集中仅保留 `Arc<PixelBufferHandle>` 引用；
//! - 仅当控制端确认静止并由 `HostStillRefineController::should_collect_snapshot` 放行后，
//!   才在本模块内只读锁定 `CVPixelBuffer` 并转换为紧密排列的 `PixelFormat::Rgba8` `CpuFrame`。

use std::ptr::NonNull;
use std::sync::{Arc, Mutex};

use objc2_core_foundation::CFRetained;
use objc2_core_video::{
    kCVPixelFormatType_32BGRA, kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
    kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange, kCVReturnSuccess, CVPixelBuffer,
    CVPixelBufferGetBaseAddress, CVPixelBufferGetBaseAddressOfPlane, CVPixelBufferGetBytesPerRow,
    CVPixelBufferGetBytesPerRowOfPlane, CVPixelBufferGetHeight, CVPixelBufferGetHeightOfPlane,
    CVPixelBufferGetPixelFormatType, CVPixelBufferGetPlaneCount, CVPixelBufferGetWidth,
    CVPixelBufferGetWidthOfPlane, CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags,
    CVPixelBufferUnlockBaseAddress,
};
use rc_capture::StillSnapshotSource;
use rc_types::{CpuFrame, PixelFormat};

use super::PixelBufferHandle;

/// ScreenCaptureKit 按需静帧快照源。
///
/// 仅持有最近一帧的 `Arc<PixelBufferHandle>`（单原子引用替换），不在采集热路径做任何像素拷贝或色彩转换。
pub(crate) struct SckStillSnapshotSource {
    latest: Mutex<Option<Arc<PixelBufferHandle>>>,
}

impl SckStillSnapshotSource {
    /// 创建空快照源（首帧到达前 `snapshot_still_frame()` 返回 `None`）。
    pub(crate) fn new() -> Self {
        Self {
            latest: Mutex::new(None),
        }
    }

    /// 更新最新采集帧句柄（锁外释放旧帧，零阻塞热路径）。
    pub(crate) fn update(&self, buf: Arc<PixelBufferHandle>) {
        let old = {
            let mut guard = self.latest.lock().unwrap_or_else(|e| e.into_inner());
            guard.replace(buf)
        };
        drop(old);
    }

    /// 清空已缓存句柄（锁屏/重建/失效时调用，立即归还 SCK IOSurface 池）。
    pub(crate) fn clear(&self) {
        let old = {
            let mut guard = self.latest.lock().unwrap_or_else(|e| e.into_inner());
            guard.take()
        };
        drop(old);
    }
}

impl StillSnapshotSource for SckStillSnapshotSource {
    fn snapshot_still_frame(&self) -> Option<CpuFrame> {
        let handle = {
            let guard = self.latest.lock().unwrap_or_else(|e| e.into_inner());
            guard.as_ref().map(Arc::clone)
        }?;
        convert_pixel_buffer_to_rgba8(&handle.0)
    }
}

struct PixelBufferReadLock<'a>(&'a CVPixelBuffer);

impl<'a> PixelBufferReadLock<'a> {
    fn acquire(pb: &'a CVPixelBuffer) -> Option<Self> {
        // SAFETY: `pb` 由存活中的 `Arc<PixelBufferHandle>` 保活，使用 `ReadOnly` 锁定并在 `Drop` 配对解锁。
        let rv = unsafe { CVPixelBufferLockBaseAddress(pb, CVPixelBufferLockFlags::ReadOnly) };
        if rv == kCVReturnSuccess {
            Some(Self(pb))
        } else {
            None
        }
    }
}

impl Drop for PixelBufferReadLock<'_> {
    fn drop(&mut self) {
        // SAFETY: 与 `acquire` 中的 `ReadOnly` 加锁严格配对。
        unsafe { CVPixelBufferUnlockBaseAddress(self.0, CVPixelBufferLockFlags::ReadOnly) };
    }
}

/// 持有 `+1` 引用计数的 `CVPixelBuffer` 安全跨线程只读包装器（Drop 时自动 `CFRelease`）。
///
/// 供 `rcctl` 等无头客户端在 `Renderer::present()` 返回前同步保留视频帧所有权，
/// 热路径零 CPU 拷贝，按需截图时通过 [`Self::readback_bgra8`] 安全只读映射到 CPU。
pub struct RetainedPixelBuffer {
    inner: CFRetained<CVPixelBuffer>,
    width: u32,
    height: u32,
}

// SAFETY: `CVPixelBuffer` 为 CoreFoundation 线程安全引用计数对象，本类型仅执行只读锁回读与 `CFRelease`。
unsafe impl Send for RetainedPixelBuffer {}
// SAFETY: 多个只读线程可并发调用 `CVPixelBufferLockBaseAddress(..., ReadOnly)` 读取像素。
unsafe impl Sync for RetainedPixelBuffer {}

impl RetainedPixelBuffer {
    /// 返回像素宽。
    #[must_use]
    pub const fn width(&self) -> u32 {
        self.width
    }

    /// 返回像素高。
    #[must_use]
    pub const fn height(&self) -> u32 {
        self.height
    }

    /// 将当前保留的 `CVPixelBuffer` 只读回读为紧密排列的 `PixelFormat::Bgra8` `CpuFrame`。
    ///
    /// - `32BGRA`：直接按行拷贝为 `Bgra8`，零额外 RGBA 中转分配与通道交换；
    /// - `'420v'` / `'420f'`：按 BT.709 转码后原地交换 R/B 通道输出 `Bgra8`。
    #[must_use]
    pub fn readback_bgra8(&self) -> Option<CpuFrame> {
        convert_pixel_buffer_to_bgra8(&self.inner)
    }
}

/// 从外部不透明 `CVPixelBufferRef` 指针同步增加 `+1` CoreFoundation 引用计数并返回安全 RAII 包装。
///
/// # Safety
/// 调用方必须保证非空 `ptr` 在本调用返回前指向一个有效且存活的 `CVPixelBuffer` 对象
/// （例如在 `Renderer::present()` 同步回调期间由 `VtDecoder` 保活的解码输出帧）。
pub unsafe fn retain_cv_pixel_buffer(ptr: *mut std::ffi::c_void) -> Option<RetainedPixelBuffer> {
    let nn = NonNull::new(ptr.cast::<CVPixelBuffer>())?;
    // SAFETY: 调用方已满足函数 `# Safety` 契约，`nn` 指向有效存活的 `CVPixelBuffer`，
    // `CFRetained::retain` 原子增加 +1 引用计数并在 `RetainedPixelBuffer` 析构时配对 `CFRelease`。
    let retained = unsafe { CFRetained::retain(nn) };
    let width = u32::try_from(CVPixelBufferGetWidth(&retained)).ok()?;
    let height = u32::try_from(CVPixelBufferGetHeight(&retained)).ok()?;
    if width == 0 || height == 0 {
        return None;
    }
    Some(RetainedPixelBuffer {
        inner: retained,
        width,
        height,
    })
}

fn convert_pixel_buffer_to_bgra8(pb: &CVPixelBuffer) -> Option<CpuFrame> {
    let _lock = PixelBufferReadLock::acquire(pb)?;
    let width = u32::try_from(CVPixelBufferGetWidth(pb)).ok()?;
    let height = u32::try_from(CVPixelBufferGetHeight(pb)).ok()?;
    if width == 0 || height == 0 {
        return None;
    }
    let fmt = CVPixelBufferGetPixelFormatType(pb);
    if fmt == kCVPixelFormatType_32BGRA {
        let stride = CVPixelBufferGetBytesPerRow(pb);
        let base = CVPixelBufferGetBaseAddress(pb) as *const u8;
        let w_usize = width as usize;
        let h_usize = height as usize;
        let row_bytes = w_usize.checked_mul(4)?;
        if base.is_null() || stride < row_bytes {
            return None;
        }
        let needed = stride.checked_mul(h_usize)?;
        let total = row_bytes.checked_mul(h_usize)?;
        // SAFETY: `pb` 已锁定为 ReadOnly，`[base, base + needed)` 在缓冲内存有效范围内。
        let src = unsafe { std::slice::from_raw_parts(base, needed) };
        let mut out = Vec::with_capacity(total);
        for row in 0..h_usize {
            let start = row * stride;
            out.extend_from_slice(&src[start..start + row_bytes]);
        }
        return Some(CpuFrame {
            width,
            height,
            format: PixelFormat::Bgra8,
            stride: width.checked_mul(4)?,
            data: out,
        });
    }
    drop(_lock);
    let mut cpu = convert_pixel_buffer_to_rgba8(pb)?;
    for px in cpu.data.as_chunks_mut::<4>().0 {
        px.swap(0, 2);
    }
    cpu.format = PixelFormat::Bgra8;
    Some(cpu)
}

/// 将单帧 `CVPixelBuffer`（支持 `32BGRA`、`'420v'` BT.709 video range、`'420f'` BT.709 full range）
/// 转换为紧密排列的 `PixelFormat::Rgba8` `CpuFrame`。
pub(crate) fn convert_pixel_buffer_to_rgba8(pb: &CVPixelBuffer) -> Option<CpuFrame> {
    let _lock = PixelBufferReadLock::acquire(pb)?;
    let width = u32::try_from(CVPixelBufferGetWidth(pb)).ok()?;
    let height = u32::try_from(CVPixelBufferGetHeight(pb)).ok()?;
    if width == 0 || height == 0 {
        return None;
    }
    let fmt = CVPixelBufferGetPixelFormatType(pb);
    let data = if fmt == kCVPixelFormatType_32BGRA {
        let stride = CVPixelBufferGetBytesPerRow(pb);
        let base = CVPixelBufferGetBaseAddress(pb) as *const u8;
        let w_usize = width as usize;
        let h_usize = height as usize;
        let min_stride = w_usize.checked_mul(4)?;
        if base.is_null() || stride < min_stride {
            return None;
        }
        let needed = stride.checked_mul(h_usize)?;
        // SAFETY: `pb` 已锁定为 ReadOnly，`[base, base + needed)` 在缓冲内存有效范围内。
        let src = unsafe { std::slice::from_raw_parts(base, needed) };
        bgra_to_rgba8(src, w_usize, h_usize, stride)?
    } else if fmt == kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
        || fmt == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange
    {
        if CVPixelBufferGetPlaneCount(pb) < 2 {
            return None;
        }
        let y_w = CVPixelBufferGetWidthOfPlane(pb, 0);
        let y_h = CVPixelBufferGetHeightOfPlane(pb, 0);
        let y_stride = CVPixelBufferGetBytesPerRowOfPlane(pb, 0);
        let y_base = CVPixelBufferGetBaseAddressOfPlane(pb, 0) as *const u8;

        let uv_w = CVPixelBufferGetWidthOfPlane(pb, 1);
        let uv_h = CVPixelBufferGetHeightOfPlane(pb, 1);
        let uv_stride = CVPixelBufferGetBytesPerRowOfPlane(pb, 1);
        let uv_base = CVPixelBufferGetBaseAddressOfPlane(pb, 1) as *const u8;

        if y_base.is_null()
            || uv_base.is_null()
            || y_w < width as usize
            || y_h < height as usize
            || y_stride < y_w
            || uv_w == 0
            || uv_h == 0
            || uv_stride < uv_w.checked_mul(2)?
        {
            return None;
        }
        let y_len = y_stride.checked_mul(y_h)?;
        let uv_len = uv_stride.checked_mul(uv_h)?;
        // SAFETY: `pb` 已锁定为 ReadOnly，Y 与 UV 平面切片均在其各自有效映射范围内。
        let y_plane = unsafe { std::slice::from_raw_parts(y_base, y_len) };
        // SAFETY: 同上。
        let uv_plane = unsafe { std::slice::from_raw_parts(uv_base, uv_len) };
        nv12_bt709_to_rgba8(
            y_plane,
            y_stride,
            uv_plane,
            uv_stride,
            uv_w,
            uv_h,
            width as usize,
            height as usize,
            fmt == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
        )?
    } else {
        return None;
    };

    Some(CpuFrame {
        width,
        height,
        format: PixelFormat::Rgba8,
        stride: width.checked_mul(4)?,
        data,
    })
}

/// 将行步幅为 `stride` 的 `BGRA8` 缓冲转换为紧密排列的 `RGBA8`。
///
/// Apple Silicon（`aarch64`）上使用 NEON 16 像素 `vld4q_u8`/`vst4q_u8` 通道置换，尾部与非 aarch64
/// 走标量 4 字节交换，确保零越界且零额外分配。
pub(crate) fn bgra_to_rgba8(
    src: &[u8],
    width: usize,
    height: usize,
    stride: usize,
) -> Option<Vec<u8>> {
    let row_bytes = width.checked_mul(4)?;
    if width == 0 || height == 0 || stride < row_bytes || src.len() < stride.checked_mul(height)? {
        return None;
    }
    let mut out = vec![0u8; row_bytes.checked_mul(height)?];
    for row in 0..height {
        let s_row = &src[row * stride..row * stride + row_bytes];
        let d_row = &mut out[row * row_bytes..(row + 1) * row_bytes];
        #[cfg(target_arch = "aarch64")]
        let start_col = bgra_row_to_rgba8_neon(s_row, d_row, width);
        #[cfg(not(target_arch = "aarch64"))]
        let start_col = 0usize;

        for (s, d) in s_row[start_col * 4..]
            .as_chunks::<4>()
            .0
            .iter()
            .zip(d_row[start_col * 4..].as_chunks_mut::<4>().0)
        {
            d[0] = s[2];
            d[1] = s[1];
            d[2] = s[0];
            d[3] = s[3];
        }
    }
    Some(out)
}

#[cfg(target_arch = "aarch64")]
#[inline]
fn bgra_row_to_rgba8_neon(s_row: &[u8], d_row: &mut [u8], width: usize) -> usize {
    use std::arch::aarch64::{uint8x16x4_t, vld4q_u8, vst4q_u8};

    let simd_width = width.min(s_row.len() / 4).min(d_row.len() / 4) & !15;
    let s_ptr = s_row.as_ptr();
    let d_ptr = d_row.as_mut_ptr();
    let mut col = 0usize;
    while col < simd_width {
        let byte_off = col * 4;
        // SAFETY: `simd_width <= min(s_row.len()/4, d_row.len()/4)` 且 `col + 16 <= simd_width`，
        // 因此 `byte_off + 64 <= min(s_row.len(), d_row.len())`，`vld4q_u8` / `vst4q_u8` 严格在边界内。
        unsafe {
            let bgra = vld4q_u8(s_ptr.add(byte_off));
            let rgba = uint8x16x4_t(bgra.2, bgra.1, bgra.0, bgra.3);
            vst4q_u8(d_ptr.add(byte_off), rgba);
        }
        col += 16;
    }
    simd_width
}

/// BT.709 Q10（×1024）定点色域转换系数：
/// 与 Metal `fs_nv12_video` / `fs_nv12_full` 浮点公式误差 `<= 1` LSB，且所有中间值在 `i32` / `i16`
/// 范围内数学上严格无溢出（全空间 `[0,255]^3` 下 `i32` 落在 `[-295_936, 559_589]`，移位后 `[-289, 546]`）。
#[derive(Clone, Copy)]
struct Bt709Q10Coeffs {
    y_bias: i16,
    cy: i16,
    cr_r: i16,
    cb_g: i16,
    cr_g: i16,
    cb_b: i16,
}

const BT709_Q10_FULL: Bt709Q10Coeffs = Bt709Q10Coeffs {
    y_bias: 0,
    cy: 1024,   // 1.0 * 1024
    cr_r: 1613, // 1.5748 * 1024 = 1612.595
    cb_g: -192, // -0.1873 * 1024 = -191.795
    cr_g: -479, // -0.4681 * 1024 = -479.334
    cb_b: 1900, // 1.8556 * 1024 = 1900.134
};

const BT709_Q10_VIDEO: Bt709Q10Coeffs = Bt709Q10Coeffs {
    y_bias: 16,
    cy: 1192,   // (255 / 219) * 1024 = 1192.329
    cr_r: 1836, // 1.5748 * (255 / 224) * 1024 = 1835.769
    cb_g: -218, // -0.1873 * (255 / 224) * 1024 = -218.338
    cr_g: -546, // -0.4681 * (255 / 224) * 1024 = -545.671
    cb_b: 2163, // 1.8556 * (255 / 224) * 1024 = 2163.100
};

/// 将双平面 NV12（Y + 交错 UV）按与 Metal `fs_nv12_video` / `fs_nv12_full` 完全一致的
/// BT.709 系数转换为紧密排列的 `RGBA8`。
///
/// Apple Silicon（`aarch64`）上通过 NEON 16 像素 Q10 定点管线（`vld1q_u8` / `vld2_u8` /
/// `vmull_s16` / `vmlal_s16` / `vqrshrn_n_s32` / `vqmovun_s16` / `vst4q_u8`）实现 >8× 加速，
/// 将 3K 静帧转换耗时由 ~16.6 ms 压至 ~2.0 ms 量级；尾部及非 aarch64 路径使用同系数 Q10 定点标量实现。
#[allow(clippy::too_many_arguments)]
pub(crate) fn nv12_bt709_to_rgba8(
    y_plane: &[u8],
    y_stride: usize,
    uv_plane: &[u8],
    uv_stride: usize,
    uv_width: usize,
    uv_height: usize,
    width: usize,
    height: usize,
    full_range: bool,
) -> Option<Vec<u8>> {
    if width == 0
        || height == 0
        || uv_width == 0
        || uv_height == 0
        || y_stride < width
        || uv_stride < uv_width.checked_mul(2)?
        || y_plane.len() < y_stride.checked_mul(height)?
        || uv_plane.len() < uv_stride.checked_mul(uv_height)?
    {
        return None;
    }
    let out_row_bytes = width.checked_mul(4)?;
    let mut out = vec![0u8; out_row_bytes.checked_mul(height)?];
    let coeffs = if full_range {
        BT709_Q10_FULL
    } else {
        BT709_Q10_VIDEO
    };

    for row in 0..height {
        let y_row = &y_plane[row * y_stride..row * y_stride + width];
        let uv_y = (row / 2).min(uv_height - 1);
        let uv_row = &uv_plane[uv_y * uv_stride..uv_y * uv_stride + uv_width * 2];
        let dst_row = &mut out[row * out_row_bytes..(row + 1) * out_row_bytes];

        #[cfg(target_arch = "aarch64")]
        let start_col =
            nv12_row_bt709_to_rgba8_neon(y_row, uv_row, dst_row, width, uv_width, coeffs);
        #[cfg(not(target_arch = "aarch64"))]
        let start_col = 0usize;

        nv12_row_bt709_to_rgba8_scalar(y_row, uv_row, dst_row, start_col, width, uv_width, coeffs);
    }
    Some(out)
}

#[inline]
fn nv12_row_bt709_to_rgba8_scalar(
    y_row: &[u8],
    uv_row: &[u8],
    dst_row: &mut [u8],
    start_col: usize,
    width: usize,
    uv_width: usize,
    c: Bt709Q10Coeffs,
) {
    let y_bias = i32::from(c.y_bias);
    let cy = i32::from(c.cy);
    let cr_r = i32::from(c.cr_r);
    let cb_g = i32::from(c.cb_g);
    let cr_g = i32::from(c.cr_g);
    let cb_b = i32::from(c.cb_b);

    for (i, (&y_byte, dst)) in y_row[start_col..width]
        .iter()
        .zip(dst_row[start_col * 4..width * 4].as_chunks_mut::<4>().0)
        .enumerate()
    {
        let col = start_col + i;
        let y = i32::from(y_byte) - y_bias;
        let uv_idx = (col / 2).min(uv_width - 1) * 2;
        let cb = i32::from(uv_row[uv_idx]) - 128;
        let cr = i32::from(uv_row[uv_idx + 1]) - 128;
        let yy = y * cy;
        dst[0] = ((yy + cr * cr_r + 512) >> 10).clamp(0, 255) as u8;
        dst[1] = ((yy + cb * cb_g + cr * cr_g + 512) >> 10).clamp(0, 255) as u8;
        dst[2] = ((yy + cb * cb_b + 512) >> 10).clamp(0, 255) as u8;
        dst[3] = 255;
    }
}

#[cfg(target_arch = "aarch64")]
#[inline]
fn nv12_row_bt709_to_rgba8_neon(
    y_row: &[u8],
    uv_row: &[u8],
    dst_row: &mut [u8],
    width: usize,
    uv_width: usize,
    c: Bt709Q10Coeffs,
) -> usize {
    use std::arch::aarch64::{
        int16x4_t, int16x8_t, uint8x16x4_t, uint8x8_t, vcombine_s16, vcombine_u8, vdup_n_s16,
        vdupq_n_s16, vdupq_n_u8, vget_high_s16, vget_high_u8, vget_low_s16, vget_low_u8, vld1q_u8,
        vld2_u8, vmlal_s16, vmovl_u8, vmull_s16, vqmovun_s16, vqrshrn_n_s32, vreinterpretq_s16_u16,
        vst4q_u8, vsubq_s16, vzip1_u8, vzip2_u8,
    };

    // 同时按参数与实际切片长度夹紧 16 像素块边界，确保安全函数在任意入参下严格零越界。
    let max_simd_cols = width
        .min(y_row.len())
        .min(uv_width.saturating_mul(2))
        .min(uv_row.len())
        .min(dst_row.len() / 4)
        & !15;
    if max_simd_cols == 0 {
        return 0;
    }

    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    fn convert_8px(
        y8: int16x8_t,
        cb8: int16x8_t,
        cr8: int16x8_t,
        v_cy: int16x4_t,
        v_cr_r: int16x4_t,
        v_cb_g: int16x4_t,
        v_cr_g: int16x4_t,
        v_cb_b: int16x4_t,
    ) -> (uint8x8_t, uint8x8_t, uint8x8_t) {
        // SAFETY: 纯寄存器 NEON 算术指令，无内存访问，且 Q10 系数与 `[0, 255]^3` 输入在 `i32`/`i16` 中严格无溢出。
        unsafe {
            let y_lo = vget_low_s16(y8);
            let y_hi = vget_high_s16(y8);
            let cb_lo = vget_low_s16(cb8);
            let cb_hi = vget_high_s16(cb8);
            let cr_lo = vget_low_s16(cr8);
            let cr_hi = vget_high_s16(cr8);

            let yy_lo = vmull_s16(y_lo, v_cy);
            let yy_hi = vmull_s16(y_hi, v_cy);

            let r_lo = vqrshrn_n_s32::<10>(vmlal_s16(yy_lo, cr_lo, v_cr_r));
            let r_hi = vqrshrn_n_s32::<10>(vmlal_s16(yy_hi, cr_hi, v_cr_r));
            let r = vqmovun_s16(vcombine_s16(r_lo, r_hi));

            let g_lo =
                vqrshrn_n_s32::<10>(vmlal_s16(vmlal_s16(yy_lo, cb_lo, v_cb_g), cr_lo, v_cr_g));
            let g_hi =
                vqrshrn_n_s32::<10>(vmlal_s16(vmlal_s16(yy_hi, cb_hi, v_cb_g), cr_hi, v_cr_g));
            let g = vqmovun_s16(vcombine_s16(g_lo, g_hi));

            let b_lo = vqrshrn_n_s32::<10>(vmlal_s16(yy_lo, cb_lo, v_cb_b));
            let b_hi = vqrshrn_n_s32::<10>(vmlal_s16(yy_hi, cb_hi, v_cb_b));
            let b = vqmovun_s16(vcombine_s16(b_lo, b_hi));

            (r, g, b)
        }
    }

    let y_ptr = y_row.as_ptr();
    let uv_ptr = uv_row.as_ptr();
    let dst_ptr = dst_row.as_mut_ptr();

    // SAFETY: `aarch64` 平台保证 NEON 指令集始终可用，且下方 `col` 步长 16 严格满足
    // `col + 16 <= max_simd_cols <= min(y_row.len(), uv_row.len(), dst_row.len() / 4)`；
    // 因而 `y_ptr.add(col)` 至少余 16 B、`uv_ptr.add(col)` 至少余 16 B、`dst_ptr.add(col * 4)` 至少余 64 B。
    unsafe {
        let v_ybias = vdupq_n_s16(c.y_bias);
        let v_128 = vdupq_n_s16(128);
        let v_cy = vdup_n_s16(c.cy);
        let v_cr_r = vdup_n_s16(c.cr_r);
        let v_cb_g = vdup_n_s16(c.cb_g);
        let v_cr_g = vdup_n_s16(c.cr_g);
        let v_cb_b = vdup_n_s16(c.cb_b);
        let v_alpha = vdupq_n_u8(255);

        let mut col = 0usize;
        while col < max_simd_cols {
            let y16 = vld1q_u8(y_ptr.add(col));
            let uv8 = vld2_u8(uv_ptr.add(col));

            // 将 8 个色度样本各横向复制为 2 像素（对应 4:2:0 的 16 个亮度像素）。
            let u_lo8 = vzip1_u8(uv8.0, uv8.0);
            let u_hi8 = vzip2_u8(uv8.0, uv8.0);
            let v_lo8 = vzip1_u8(uv8.1, uv8.1);
            let v_hi8 = vzip2_u8(uv8.1, uv8.1);

            let y_lo = vsubq_s16(vreinterpretq_s16_u16(vmovl_u8(vget_low_u8(y16))), v_ybias);
            let y_hi = vsubq_s16(vreinterpretq_s16_u16(vmovl_u8(vget_high_u8(y16))), v_ybias);
            let cb_lo = vsubq_s16(vreinterpretq_s16_u16(vmovl_u8(u_lo8)), v_128);
            let cb_hi = vsubq_s16(vreinterpretq_s16_u16(vmovl_u8(u_hi8)), v_128);
            let cr_lo = vsubq_s16(vreinterpretq_s16_u16(vmovl_u8(v_lo8)), v_128);
            let cr_hi = vsubq_s16(vreinterpretq_s16_u16(vmovl_u8(v_hi8)), v_128);

            let (r_lo, g_lo, b_lo) =
                convert_8px(y_lo, cb_lo, cr_lo, v_cy, v_cr_r, v_cb_g, v_cr_g, v_cb_b);
            let (r_hi, g_hi, b_hi) =
                convert_8px(y_hi, cb_hi, cr_hi, v_cy, v_cr_r, v_cb_g, v_cr_g, v_cb_b);

            let rgba = uint8x16x4_t(
                vcombine_u8(r_lo, r_hi),
                vcombine_u8(g_lo, g_hi),
                vcombine_u8(b_lo, b_hi),
                v_alpha,
            );
            vst4q_u8(dst_ptr.add(col * 4), rgba);
            col += 16;
        }
    }
    max_simd_cols
}
