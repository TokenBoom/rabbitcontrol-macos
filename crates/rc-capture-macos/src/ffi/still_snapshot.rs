//! 按需静帧 `CVPixelBuffer` → `Rgba8` `CpuFrame` 转换（零热路径拷贝开销）。
//!
//! - 高刷动态采集中仅保留 `Arc<PixelBufferHandle>` 引用；
//! - 仅当控制端确认静止并由 `HostStillRefineController::should_collect_snapshot` 放行后，
//!   才在本模块内只读锁定 `CVPixelBuffer` 并转换为紧密排列的 `PixelFormat::Rgba8` `CpuFrame`。

use std::sync::{Arc, Mutex};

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
        stride: width * 4,
        data,
    })
}

/// 将行步幅为 `stride` 的 `BGRA8` 缓冲转换为紧密排列的 `RGBA8`。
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
        for (s, d) in s_row.chunks_exact(4).zip(d_row.chunks_exact_mut(4)) {
            d[0] = s[2];
            d[1] = s[1];
            d[2] = s[0];
            d[3] = s[3];
        }
    }
    Some(out)
}

/// 将双平面 NV12（Y + 交错 UV）按与 Metal `fs_nv12_video` / `fs_nv12_full` 完全一致的
/// BT.709 系数转换为紧密排列的 `RGBA8`。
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
    const Y_VIDEO_SCALE: f32 = 255.0 / 219.0;
    const UV_VIDEO_SCALE: f32 = 255.0 / 224.0;

    for row in 0..height {
        let y_row = &y_plane[row * y_stride..row * y_stride + width];
        let uv_y = (row / 2).min(uv_height - 1);
        let uv_row = &uv_plane[uv_y * uv_stride..uv_y * uv_stride + uv_width * 2];
        let dst_row = &mut out[row * out_row_bytes..(row + 1) * out_row_bytes];

        for (col, dst) in dst_row.chunks_exact_mut(4).enumerate() {
            let y_val = f32::from(y_row[col]);
            let uv_x = (col / 2).min(uv_width - 1) * 2;
            let u_val = f32::from(uv_row[uv_x]);
            let v_val = f32::from(uv_row[uv_x + 1]);

            let (yy, cb, cr) = if full_range {
                (y_val, u_val - 128.0, v_val - 128.0)
            } else {
                (
                    (y_val - 16.0) * Y_VIDEO_SCALE,
                    (u_val - 128.0) * UV_VIDEO_SCALE,
                    (v_val - 128.0) * UV_VIDEO_SCALE,
                )
            };
            dst[0] = (yy + 1.5748 * cr).round().clamp(0.0, 255.0) as u8;
            dst[1] = (yy - 0.1873 * cb - 0.4681 * cr).round().clamp(0.0, 255.0) as u8;
            dst[2] = (yy + 1.8556 * cb).round().clamp(0.0, 255.0) as u8;
            dst[3] = 255;
        }
    }
    Some(out)
}
