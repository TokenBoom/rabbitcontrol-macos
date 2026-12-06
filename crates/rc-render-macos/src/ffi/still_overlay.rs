//! 静帧无损补帧 GPU RGBA8 叠加层（D10 / Phase 3 Wave B2）。
//!
//! 仅在首次收到 [`StillTilePatch`] 时惰性创建 `RGBA8Unorm` 纹理；
//! 常态动态画面下 `has_still_overlay == false`，零显存分配、零 GPU 采样、零拷贝。

#![allow(unsafe_code)]

use std::ptr::NonNull;

use objc2_core_foundation::CFRetained;
use objc2_core_video::CVPixelBuffer;
use objc2_metal::{
    MTLDevice, MTLOrigin, MTLPixelFormat, MTLRegion, MTLSize, MTLStorageMode, MTLTexture,
    MTLTextureDescriptor, MTLTextureUsage,
};
use rc_types::{PixelFormat, Rect};

use super::{CursorDraw, FrameKeepAlive, FrameSource, GpuContext, MetalTexture};

/// 脏矩形追踪上限：常规静帧补帧仅更新十余个 128×128 Tile，清零时仅精准清除已写入矩形（<0.15ms）；
/// 若累计上传超过此数量则退回分段整屏清零，避免列表无限增长。
const MAX_TRACKED_DIRTY_RECTS: usize = 64;

/// 复用全零缓冲上限（256 KiB）：所有清零均按带状分块复写，绝不分配 23.75 MiB 整屏临时缓冲。
const MAX_ZERO_BUF_BYTES: usize = 256 * 1024;

/// 静帧无损叠加纹理（惰性创建，RGBA8Unorm）。
pub(crate) struct StillOverlayPlane {
    /// 与画面等尺寸的 RGBA8Unorm 叠加纹理（未覆盖像素 alpha = 0）。
    pub(crate) texture: MetalTexture,
    pub(crate) width: u32,
    pub(crate) height: u32,
    /// 自上次清零后已写入非零像素的矩形列表（用于 `clear_still_tiles` 后的 O(dirty) 精准清零）。
    uploaded_rects: Vec<Rect>,
    /// 新建/重建纹理或脏矩形溢出后需要执行一次带状全图清零。
    full_clear_required: bool,
    /// 可复用全零缓冲（恒全 0，容量有界，消除每清一次 23.75 MiB 堆分配与页错误）。
    zero_buf: Vec<u8>,
    /// 可复用 BGRA→RGBA 通道重排缓冲（单 Tile ~64 KiB，消除每片堆分配）。
    swizzle_buf: Vec<u8>,
}

#[inline]
fn rect_contains(outer: Rect, inner: Rect) -> bool {
    let outer_x1 = outer.x.saturating_add(outer.width);
    let outer_y1 = outer.y.saturating_add(outer.height);
    let inner_x1 = inner.x.saturating_add(inner.width);
    let inner_y1 = inner.y.saturating_add(inner.height);
    outer.x <= inner.x && outer.y <= inner.y && outer_x1 >= inner_x1 && outer_y1 >= inner_y1
}

/// 用可复用有界全零缓冲把纹理内 `rect`（自动裁剪到纹理边界）按带状清零。
fn zero_rect_banded(
    texture: &MetalTexture,
    tex_width: u32,
    tex_height: u32,
    rect: Rect,
    zero_buf: &mut Vec<u8>,
) {
    let x0 = rect.x.min(tex_width);
    let y0 = rect.y.min(tex_height);
    let x1 = rect.x.saturating_add(rect.width).min(tex_width);
    let y1 = rect.y.saturating_add(rect.height).min(tex_height);
    let cw = x1.saturating_sub(x0) as usize;
    let ch = y1.saturating_sub(y0) as usize;
    if cw == 0 || ch == 0 {
        return;
    }
    let row_bytes = cw * 4;
    let band_rows = (MAX_ZERO_BUF_BYTES / row_bytes).max(1).min(ch);
    let needed = band_rows * row_bytes;
    if zero_buf.len() < needed {
        zero_buf.resize(needed, 0);
    }
    let mut y_off = 0usize;
    while y_off < ch {
        let rows = (ch - y_off).min(band_rows);
        let region = MTLRegion {
            origin: MTLOrigin {
                x: x0 as usize,
                y: y0 as usize + y_off,
                z: 0,
            },
            size: MTLSize {
                width: cw,
                height: rows,
                depth: 1,
            },
        };
        // SAFETY: zero_buf.len() >= rows * row_bytes 且 [x0..x1, y0+y_off..y0+y_off+rows] 严格在纹理边界内。
        unsafe {
            texture.replaceRegion_mipmapLevel_withBytes_bytesPerRow(
                region,
                0,
                NonNull::from(zero_buf.as_slice()).cast(),
                row_bytes,
            )
        };
        y_off += rows;
    }
}

impl FrameKeepAlive {
    /// 借出底层源 `CVPixelBuffer` 引用（用于静态屏补帧时的即时重呈现）。
    pub(crate) fn buffer(&self) -> &CFRetained<CVPixelBuffer> {
        match self {
            FrameKeepAlive::Bgra { _buffer, .. } | FrameKeepAlive::Nv12 { _buffer, .. } => _buffer,
        }
    }
}

impl GpuContext {
    /// 静帧叠加纹理是否已在 GPU 分配（单测验证惰性分配用）。
    #[cfg(test)]
    pub(crate) fn has_still_overlay_texture(&self) -> bool {
        self.still_overlay.is_some()
    }

    /// 记住最近一次成功呈现的帧（仅在 `retain_last_frame == true` 时保留 +1 `CVPixelBuffer` 引用，零像素拷贝）。
    pub(crate) fn remember_last_frame(
        &mut self,
        buffer: CFRetained<CVPixelBuffer>,
        size: (u32, u32),
    ) {
        if !self.retain_last_frame {
            return;
        }
        self.last_frame = Some((buffer, size));
    }

    /// 最近一次呈现帧的像素尺寸（未呈现过任何帧时为 `None`）。
    pub(crate) fn last_frame_size(&self) -> Option<(u32, u32)> {
        self.last_frame.as_ref().map(|(_, size)| *size)
    }

    /// 标记叠加纹理已逻辑清空（O(1)，不做任何 GPU 上传；下次 `upload_still_tile` 再按需清零）。
    pub(crate) fn mark_still_overlay_cleared(&mut self) {
        self.still_overlay_needs_clear = true;
    }

    /// 惰性创建或按新画面尺寸重建静帧 RGBA8 叠加纹理。
    fn ensure_still_overlay(&mut self, width: u32, height: u32) -> Result<(), String> {
        let w = width.max(1);
        let h = height.max(1);
        if let Some(plane) = &self.still_overlay {
            if plane.width == w && plane.height == h {
                return Ok(());
            }
        }
        // SAFETY: pixel format RGBA8Unorm、非零尺寸、mipmapped=false 均为合法入参。
        let desc = unsafe {
            MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                MTLPixelFormat::RGBA8Unorm,
                w as usize,
                h as usize,
                false,
            )
        };
        desc.setUsage(MTLTextureUsage::ShaderRead);
        let device = self.backend.device();
        desc.setStorageMode(if device.hasUnifiedMemory() {
            MTLStorageMode::Shared
        } else {
            MTLStorageMode::Managed
        });
        let texture = device
            .newTextureWithDescriptor(&desc)
            .ok_or_else(|| "静帧叠加纹理创建失败（设备异常）".to_string())?;
        self.still_overlay = Some(StillOverlayPlane {
            texture,
            width: w,
            height: h,
            uploaded_rects: Vec::with_capacity(16),
            full_clear_required: true,
            zero_buf: Vec::new(),
            swizzle_buf: Vec::new(),
        });
        self.still_overlay_needs_clear = true;
        Ok(())
    }

    /// 把静帧叠加纹理清零（alpha=0，仅在新建或从 clear 恢复并写入新 tile 时调用）：
    /// - 新建/重建纹理或脏区溢出时执行带状全图清零（零 23.75 MiB 整图分配）；
    /// - 常规 `clear_still_tiles()` 后仅精准清零上次写入过的脏矩形，且跳过被 `incoming_rect` 完全覆盖的区域。
    fn zero_still_overlay_if_needed(&mut self, incoming_rect: Option<Rect>) {
        if !self.still_overlay_needs_clear {
            return;
        }
        if let Some(plane) = &mut self.still_overlay {
            if plane.full_clear_required {
                let full = Rect::new(0, 0, plane.width, plane.height);
                zero_rect_banded(
                    &plane.texture,
                    plane.width,
                    plane.height,
                    full,
                    &mut plane.zero_buf,
                );
                plane.uploaded_rects.clear();
                plane.full_clear_required = false;
            } else {
                for rect in plane.uploaded_rects.drain(..) {
                    if incoming_rect.is_some_and(|inc| rect_contains(inc, rect)) {
                        continue;
                    }
                    zero_rect_banded(
                        &plane.texture,
                        plane.width,
                        plane.height,
                        rect,
                        &mut plane.zero_buf,
                    );
                }
            }
        }
        self.still_overlay_needs_clear = false;
    }

    /// 上传一个无损静帧 tile 到 RGBA8 叠加纹理的 `rect` 区域。
    pub(crate) fn upload_still_tile(
        &mut self,
        rect: Rect,
        format: PixelFormat,
        pixels: &[u8],
        canvas_size: (u32, u32),
    ) -> Result<(), String> {
        // 先行校验格式、非空在界矩形与像素长度，避免任何错误输入提前污染清空标记或触发越界上传。
        if !matches!(format, PixelFormat::Rgba8 | PixelFormat::Bgra8) {
            return Err(format!("静帧叠加仅支持 Rgba8/Bgra8，收到 {format:?}"));
        }
        let cw = canvas_size.0.max(1);
        let ch = canvas_size.1.max(1);
        if rect.width == 0
            || rect.height == 0
            || rect.x.checked_add(rect.width).map_or(true, |x1| x1 > cw)
            || rect.y.checked_add(rect.height).map_or(true, |y1| y1 > ch)
        {
            return Err(format!(
                "静帧叠加矩形越界或为空: {rect:?} (canvas {cw}x{ch})"
            ));
        }
        let expected_bytes = (rect.width as usize)
            .checked_mul(rect.height as usize)
            .and_then(|px| px.checked_mul(4))
            .ok_or_else(|| "静帧叠加尺寸字节数溢出".to_string())?;
        if pixels.len() != expected_bytes {
            return Err(format!(
                "静帧叠加像素字节数不匹配: 实际 {} != 期望 {expected_bytes}",
                pixels.len()
            ));
        }

        self.ensure_still_overlay(cw, ch)?;
        self.zero_still_overlay_if_needed(Some(rect));

        let plane = self
            .still_overlay
            .as_mut()
            .ok_or_else(|| "静帧叠加纹理缺失".to_string())?;

        // 统一转为 RGBA8（`still_overlay` 固定 RGBA8Unorm），复用 `swizzle_buf` 避免每片堆分配。
        let upload_bytes: &[u8] = match format {
            PixelFormat::Rgba8 => pixels,
            PixelFormat::Bgra8 => {
                plane.swizzle_buf.clear();
                plane.swizzle_buf.reserve(pixels.len());
                for px in pixels.chunks_exact(4) {
                    plane
                        .swizzle_buf
                        .extend_from_slice(&[px[2], px[1], px[0], px[3]]);
                }
                plane.swizzle_buf.as_slice()
            }
            _ => unreachable!("validated above"),
        };

        let region = MTLRegion {
            origin: MTLOrigin {
                x: rect.x as usize,
                y: rect.y as usize,
                z: 0,
            },
            size: MTLSize {
                width: rect.width as usize,
                height: rect.height as usize,
                depth: 1,
            },
        };
        let row_bytes = rect.width as usize * 4;
        // SAFETY: 入口已校验 rect 非空且落在纹理边界内、upload_bytes.len() == width*height*4，
        // 指针在调用期间保持有效且不可变，bytesPerRow == width*4。
        unsafe {
            plane
                .texture
                .replaceRegion_mipmapLevel_withBytes_bytesPerRow(
                    region,
                    0,
                    NonNull::from(upload_bytes).cast(),
                    row_bytes,
                )
        };
        const MAX_RETAINED_SWIZZLE_CAP: usize = 512 * 1024;
        if plane.swizzle_buf.capacity() > MAX_RETAINED_SWIZZLE_CAP {
            plane.swizzle_buf = Vec::new();
        }
        if !plane.full_clear_required && !plane.uploaded_rects.contains(&rect) {
            if plane.uploaded_rects.len() < MAX_TRACKED_DIRTY_RECTS {
                plane.uploaded_rects.push(rect);
            } else {
                plane.uploaded_rects.clear();
                plane.full_clear_required = true;
            }
        }
        Ok(())
    }

    /// 把一组矩形区域在静帧叠加纹理里清零（alpha=0，露出底层视频流）。
    pub(crate) fn invalidate_still_tiles(&mut self, rects: &[Rect]) {
        if self.still_overlay_needs_clear {
            return;
        }
        let Some(plane) = &mut self.still_overlay else {
            return;
        };
        for &rect in rects {
            zero_rect_banded(
                &plane.texture,
                plane.width,
                plane.height,
                rect,
                &mut plane.zero_buf,
            );
            if !plane.full_clear_required {
                plane
                    .uploaded_rects
                    .retain(|&uploaded| !rect_contains(rect, uploaded));
            }
        }
    }

    /// 使用保留的上一帧立即重呈现一次（让静态屏幕上的补帧 tile 无需等下一视频帧即可生效）。
    pub(crate) fn re_present_last_frame(
        &mut self,
        cursor: Option<CursorDraw>,
        has_still_overlay: bool,
    ) -> Result<(), String> {
        let Some((buffer, size)) = self.last_frame.clone() else {
            return Ok(());
        };
        let (source, keep): (FrameSource, FrameKeepAlive) =
            self.wrap_retained_buffer(buffer, size)?;
        self.draw_and_present(source, keep, cursor, has_still_overlay)
    }
}
