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

/// 静帧无损叠加纹理（惰性创建，RGBA8Unorm）。
pub(crate) struct StillOverlayPlane {
    /// 与画面等尺寸的 RGBA8Unorm 叠加纹理（未覆盖像素 alpha = 0）。
    pub(crate) texture: MetalTexture,
    pub(crate) width: u32,
    pub(crate) height: u32,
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

    /// 记住最近一次成功呈现的帧（仅保留 +1 `CVPixelBuffer` 引用，零像素拷贝）。
    pub(crate) fn remember_last_frame(
        &mut self,
        buffer: CFRetained<CVPixelBuffer>,
        size: (u32, u32),
    ) {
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
        desc.setStorageMode(if self.device.hasUnifiedMemory() {
            MTLStorageMode::Shared
        } else {
            MTLStorageMode::Managed
        });
        let texture = self
            .device
            .newTextureWithDescriptor(&desc)
            .ok_or_else(|| "静帧叠加纹理创建失败（设备异常）".to_string())?;
        self.still_overlay = Some(StillOverlayPlane {
            texture,
            width: w,
            height: h,
        });
        self.still_overlay_needs_clear = true;
        Ok(())
    }

    /// 把静帧叠加纹理整张清零（alpha=0，仅在新建或从 clear 恢复并写入新 tile 时调用）。
    fn zero_still_overlay_if_needed(&mut self) {
        if !self.still_overlay_needs_clear {
            return;
        }
        if let Some(plane) = &self.still_overlay {
            let w = plane.width as usize;
            let h = plane.height as usize;
            let zeros = vec![0u8; w * h * 4];
            let region = MTLRegion {
                origin: MTLOrigin { x: 0, y: 0, z: 0 },
                size: MTLSize {
                    width: w,
                    height: h,
                    depth: 1,
                },
            };
            // SAFETY: zeros.len() == w*h*4 与整张纹理尺寸及 bytesPerRow=w*4 严格匹配，指针调用期有效。
            unsafe {
                plane
                    .texture
                    .replaceRegion_mipmapLevel_withBytes_bytesPerRow(
                        region,
                        0,
                        NonNull::from(zeros.as_slice()).cast(),
                        w * 4,
                    )
            };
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
        self.ensure_still_overlay(canvas_size.0, canvas_size.1)?;
        self.zero_still_overlay_if_needed();

        let plane = self
            .still_overlay
            .as_ref()
            .ok_or_else(|| "静帧叠加纹理缺失".to_string())?;

        // 统一转为 RGBA8（`still_overlay` 固定 RGBA8Unorm）。
        let swizzled: Vec<u8>;
        let upload_bytes: &[u8] = match format {
            PixelFormat::Rgba8 => pixels,
            PixelFormat::Bgra8 => {
                let mut out = Vec::with_capacity(pixels.len());
                for px in pixels.chunks_exact(4) {
                    out.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
                }
                swizzled = out;
                &swizzled
            }
            other => {
                return Err(format!("静帧叠加仅支持 Rgba8/Bgra8，收到 {other:?}"));
            }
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
        // SAFETY: 调用方已校验 rect 落在纹理边界内且 upload_bytes.len() == width*height*4，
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
        Ok(())
    }

    /// 把一组矩形区域在静帧叠加纹理里清零（alpha=0，露出底层视频流）。
    pub(crate) fn invalidate_still_tiles(&mut self, rects: &[Rect]) {
        if self.still_overlay_needs_clear {
            return;
        }
        let Some(plane) = &self.still_overlay else {
            return;
        };
        for rect in rects {
            let x0 = rect.x.min(plane.width);
            let y0 = rect.y.min(plane.height);
            let x1 = rect.x.saturating_add(rect.width).min(plane.width);
            let y1 = rect.y.saturating_add(rect.height).min(plane.height);
            let cw = x1.saturating_sub(x0);
            let ch = y1.saturating_sub(y0);
            if cw == 0 || ch == 0 {
                continue;
            }
            let zeros = vec![0u8; cw as usize * ch as usize * 4];
            let region = MTLRegion {
                origin: MTLOrigin {
                    x: x0 as usize,
                    y: y0 as usize,
                    z: 0,
                },
                size: MTLSize {
                    width: cw as usize,
                    height: ch as usize,
                    depth: 1,
                },
            };
            // SAFETY: zeros.len() == cw*ch*4，且 [x0..x1, y0..y1] 已裁剪在纹理尺寸之内。
            unsafe {
                plane
                    .texture
                    .replaceRegion_mipmapLevel_withBytes_bytesPerRow(
                        region,
                        0,
                        NonNull::from(zeros.as_slice()).cast(),
                        cw as usize * 4,
                    )
            };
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
