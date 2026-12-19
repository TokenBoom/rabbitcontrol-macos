//! macOS VideoToolbox `CVPixelBuffer` 同步 Retain 与按需 CPU `BGRA8` 回读。
//!
//! 生命周期不变量：
//! - `VtDecoder` 返回的 `FrameTexture::CVPixelBuffer(*mut c_void)` 仅在 `Renderer::present()` 同步返回前存活；
//! - [`retain_macos_decoded_frame`] 在 `present()` 返回前同步调用 `CFRetain` 构造拥有 `+1` 引用计数的
//!   [`rc_capture_macos::RetainedPixelBuffer`]，热路径零 CPU 拷贝，彻底消除异步截图回读的 UAF 风险；
//! - 后续截图线程仅通过纯安全接口 [`rc_capture_macos::RetainedPixelBuffer::readback_bgra8`] 映射像素。

use std::sync::Arc;

use rc_capture::FrameTexture;
use rc_ctl_core::frame_sink::BgraImage;
use rc_ctl_core::hooks::{CpuRetainedFrame, RetainedFrame};
use rc_decode::DecodedFrame;
use rc_types::{CpuFrame, PixelFormat};

#[cfg(target_os = "macos")]
struct MacosRetainedCvFrame(rc_capture_macos::RetainedPixelBuffer);

#[cfg(target_os = "macos")]
impl RetainedFrame for MacosRetainedCvFrame {
    fn width(&self) -> u32 {
        self.0.width()
    }

    fn height(&self) -> u32 {
        self.0.height()
    }

    fn readback_bgra(&self) -> Result<BgraImage, String> {
        let cpu = self.0.readback_bgra8().ok_or_else(|| {
            "CVPixelBuffer 只读回读失败（不支持的像素格式或锁定失败）".to_string()
        })?;
        cpu_frame_to_bgra(cpu)
    }
}

/// 在 `Renderer::present()` 返回前同步保留 macOS 解码帧所有权。
pub fn retain_macos_decoded_frame(frame: &DecodedFrame) -> Result<Arc<dyn RetainedFrame>, String> {
    match &frame.texture {
        FrameTexture::Cpu(_) => Ok(Arc::new(CpuRetainedFrame(frame.clone()))),
        #[cfg(target_os = "macos")]
        FrameTexture::CVPixelBuffer(ptr) => {
            #[allow(unsafe_code)]
            // SAFETY: 本函数仅由 `HeadlessSinkRenderer::present()` 在 `ControllerPipeline` 渲染回调内同步调用，
            // 此时 `VtDecoder::last_output` 仍持有底层 `CVPixelBuffer` 的有效引用；
            // `retain_cv_pixel_buffer` 立即增加 +1 引用计数并交由 `RetainedPixelBuffer` RAII 释放。
            let retained = unsafe { rc_capture_macos::retain_cv_pixel_buffer(*ptr) }
                .ok_or_else(|| "保留 CVPixelBuffer 引用失败（空句柄或无效尺寸）".to_string())?;
            Ok(Arc::new(MacosRetainedCvFrame(retained)))
        }
        #[cfg(not(target_os = "macos"))]
        _ => Err("当前目标平台不支持 CVPixelBuffer 帧保留".to_string()),
    }
}

/// 将 CPU 帧（`Bgra8` 或 `Rgba8`）转换为紧密 `BgraImage`。
pub fn cpu_frame_to_bgra(cpu: CpuFrame) -> Result<BgraImage, String> {
    let w = cpu.width as usize;
    let h = cpu.height as usize;
    if w == 0 || h == 0 {
        return Err("回读帧尺寸为零".to_string());
    }
    let row_bytes = w
        .checked_mul(4)
        .ok_or_else(|| "回读帧宽度溢出".to_string())?;
    let total_bytes = row_bytes
        .checked_mul(h)
        .ok_or_else(|| "回读帧像素总量溢出".to_string())?;
    let stride = cpu.stride as usize;
    let needed = stride
        .checked_mul(h)
        .ok_or_else(|| "回读帧 stride 溢出".to_string())?;
    if stride < row_bytes || cpu.data.len() < needed {
        return Err("回读帧缓冲与步幅不匹配".to_string());
    }
    if cpu.format == PixelFormat::Bgra8 && stride == row_bytes && cpu.data.len() == total_bytes {
        return Ok(BgraImage {
            width: cpu.width,
            height: cpu.height,
            data: cpu.data,
        });
    }
    let mut out = Vec::with_capacity(total_bytes);
    match cpu.format {
        PixelFormat::Bgra8 => {
            for row in 0..h {
                let start = row * stride;
                out.extend_from_slice(&cpu.data[start..start + row_bytes]);
            }
        }
        PixelFormat::Rgba8 => {
            for row in 0..h {
                let start = row * stride;
                for px in cpu.data[start..start + row_bytes].as_chunks::<4>().0 {
                    out.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
                }
            }
        }
        other => {
            return Err(format!("不支持的回读像素格式: {other:?}"));
        }
    }
    Ok(BgraImage {
        width: cpu.width,
        height: cpu.height,
        data: out,
    })
}
