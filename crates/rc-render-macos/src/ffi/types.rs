//! Metal / CoreVideo / QuartzCore 零拷贝帧包装、光标平面与呈现时序类型。

use std::ffi::c_void;
use std::ptr::NonNull;
#[cfg(feature = "bench-metrics")]
use std::sync::Arc;

use block2::RcBlock;
use objc2::rc::{autoreleasepool, Retained};
use objc2::runtime::ProtocolObject;
#[cfg(feature = "bench-metrics")]
use objc2_core_foundation::CFTimeInterval;
use objc2_core_foundation::{CFRetained, CGSize};
use objc2_core_video::{
    kCVPixelFormatType_32BGRA, kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
    kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange, CVMetalTexture, CVPixelBuffer,
    CVPixelBufferGetHeight, CVPixelBufferGetPixelFormatType, CVPixelBufferGetPlaneCount,
    CVPixelBufferGetWidth,
};
#[cfg(feature = "bench-metrics")]
use objc2_metal::MTLDrawable;
use objc2_metal::{MTLCommandBuffer, MTLTexture};
#[cfg(feature = "bench-metrics")]
use objc2_quartz_core::CACurrentMediaTime;
use objc2_quartz_core::{CAMetalDrawable, CAMetalLayer};
use rc_render::cursor::{CursorRect, CursorShape};

use crate::shader::CursorUniforms;

/// Metal 纹理的强引用（`CVMetalTextureGetTexture` 的产物）。
pub(super) type MetalTexture = Retained<ProtocolObject<dyn MTLTexture>>;

/// Metal drawable 的强引用（`nextDrawable` 的产物）。
pub(super) type MetalDrawable = Retained<ProtocolObject<dyn CAMetalDrawable>>;

/// 跨线程传递的 `+1` 强引用 `CVPixelBuffer`（供异步 1-slot 最新帧呈现线程使用）。
///
/// 底层为不可变 GPU IOSurface / CoreFoundation 引用计数对象，跨线程移交与释放线程安全。
pub(crate) struct RetainedPixelBuffer(pub(super) CFRetained<CVPixelBuffer>);

impl Clone for RetainedPixelBuffer {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

// SAFETY: `CVPixelBuffer` 由 CoreFoundation 线程安全引用计数管理，且本渲染路径只做只读 GPU 采样，
// 不修改 CPU 像素数据；跨线程移交与任意线程 release 均安全。
unsafe impl Send for RetainedPixelBuffer {}

/// 提升专用 `rc-metal-present` 线程至 `QOS_CLASS_USER_INTERACTIVE`（P 核低唤醒抖动）。
pub(crate) fn promote_present_thread_qos() {
    extern "C" {
        fn pthread_set_qos_class_self_np(qos_class: u32, relative_priority: i32) -> i32;
    }
    const QOS_CLASS_USER_INTERACTIVE: u32 = 0x21;
    // SAFETY: 仅修改当前线程调度 QoS，无指针解引用或内存风险。
    let _ = unsafe { pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0) };
}

/// 在独立 `autoreleasepool` 中执行闭包（避免无 RunLoop 的后台 Rust 线程累积 Objective-C 自动释放对象）。
pub(crate) fn with_autoreleasepool<R>(f: impl FnOnce() -> R) -> R {
    autoreleasepool(|_| f())
}

/// 跨线程移交的 `CAMetalLayer` 强引用（异步模式下由专用 `rc-metal-present` 线程独占全部 `CAMetalLayer` 调用）。
pub(crate) struct SharedMetalLayer(pub(super) Retained<CAMetalLayer>);

// SAFETY: `CAMetalLayer` 为线程安全引用计数的 Objective-C 对象；异步模式下所有 `nextDrawable` /
// `setDrawableSize` / `setDisplaySyncEnabled` 调用均严格收口于单一专用 `rc-metal-present` 线程，
// 杜绝跨线程并发操作 `CAMetalLayer`。
unsafe impl Send for SharedMetalLayer {}

impl SharedMetalLayer {
    /// 获取下一枚 drawable（调用方需在外层或本方法内具备 `autoreleasepool`）。
    pub(crate) fn next_drawable(&self) -> Option<MetalDrawable> {
        autoreleasepool(|_| self.0.nextDrawable())
    }

    /// 在专用呈现线程应用待生效的物理像素 `drawableSize`（位于 `nextDrawable` 之前）。
    pub(crate) fn set_drawable_size(&self, size: (u32, u32)) {
        self.0.setDrawableSize(CGSize {
            width: size.0 as f64,
            height: size.1 as f64,
        });
    }

    /// 在专用呈现线程应用待生效的 `displaySyncEnabled`（位于 `nextDrawable` 之前）。
    pub(crate) fn set_display_sync(&self, on: bool) {
        self.0.setDisplaySyncEnabled(on);
    }
}

/// 读取已取得 drawable 底层纹理的实际物理像素尺寸，避免异步 `resize` 后光标投影与旧 drawable 尺寸错位。
pub(crate) fn drawable_size_of(drawable: &MetalDrawable) -> (u32, u32) {
    let tex = drawable.texture();
    (tex.width() as u32, tex.height() as u32)
}

/// 同步校验并 `+1` retain 源 `CVPixelBuffer`（纯 CoreVideo 只读检查，无需持有 `GpuContext` 锁）。
///
/// 用于异步 1-slot 呈现路径在 `present()` 入口同步暴露 `InvalidFrame`（空指针、尺寸不符、
/// 不支持的像素格式或异常平面数），同时确保 `VtDecoder` 复用 `last_output` 槽位前已完成强引用保活。
pub(crate) fn retain_and_validate_buffer(
    raw: *mut c_void,
    declared: (u32, u32),
) -> Result<RetainedPixelBuffer, String> {
    if raw.is_null() {
        return Err("CVPixelBuffer 指针为空".to_string());
    }
    let nn: NonNull<CVPixelBuffer> =
        NonNull::new(raw.cast()).ok_or_else(|| "CVPixelBuffer 指针为空".to_string())?;
    // SAFETY: 调用方契约保证指针指向合法存活的 CVPixelBuffer；retain 升级为 +1 强引用。
    let buffer: CFRetained<CVPixelBuffer> = unsafe { CFRetained::retain(nn) };
    let actual = (
        CVPixelBufferGetWidth(&buffer) as u32,
        CVPixelBufferGetHeight(&buffer) as u32,
    );
    if actual != declared {
        return Err(format!(
            "帧尺寸不一致: DecodedFrame 声明 {declared:?}, CVPixelBuffer 实际 {actual:?}"
        ));
    }
    let fmt = CVPixelBufferGetPixelFormatType(&buffer);
    match fmt {
        FMT_BGRA => {}
        FMT_420V | FMT_420F => {
            let planes = CVPixelBufferGetPlaneCount(&buffer);
            if planes < 2 {
                return Err(format!(
                    "NV12 缓冲平面数异常: {} (期望 >= 2), fourcc='{}'",
                    planes,
                    fourcc(fmt)
                ));
            }
        }
        other => {
            return Err(format!(
                "不支持的 CVPixelBuffer 格式 fourcc='{}' (0x{other:08x}); \
                 支持 'BGRA' / '420v' / '420f'",
                fourcc(other)
            ));
        }
    }
    Ok(RetainedPixelBuffer(buffer))
}

/// 命令缓冲完成回调的 block 类型（释放本帧源引用）。
pub(super) type PresentDoneBlock = RcBlock<dyn Fn(NonNull<ProtocolObject<dyn MTLCommandBuffer>>)>;

/// Drawable 扫描上屏回调的 block 类型（仅 `bench-metrics`）。
#[cfg(feature = "bench-metrics")]
pub(super) type DrawablePresentedBlock = RcBlock<dyn Fn(NonNull<ProtocolObject<dyn MTLDrawable>>)>;

/// 读取与 `MTLDrawable::presentedTime()` / SCK PTS 同域的当前主机时钟（微秒，仅 `bench-metrics`）。
#[cfg(feature = "bench-metrics")]
pub(crate) fn media_time_us() -> u64 {
    cf_time_to_us(CACurrentMediaTime())
}

#[cfg(feature = "bench-metrics")]
pub(super) fn cf_time_to_us(sec: CFTimeInterval) -> u64 {
    if sec.is_finite() && sec > 0.0 {
        (sec * 1_000_000.0).round() as u64
    } else {
        0
    }
}

/// 单帧 Metal GPU 真实扫描上屏样本（由 `MTLDrawable::addPresentedHandler` 回调产出，仅 `bench-metrics`）。
#[cfg(feature = "bench-metrics")]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PresentTimingSample {
    /// 调用方在 `present` 前通过 `set_next_frame_tag` 关联的帧标识。
    pub frame_tag: u64,
    /// 调用 `presentDrawable` 前的主机微秒时钟。
    pub submit_us: u64,
    /// `MTLDrawable::presentedTime()` 换算为主机微秒时钟（若被跳过则为 `0`）。
    pub presented_us: u64,
    /// `MTLDrawable::drawableID()` 单调序号。
    pub drawable_id: u64,
}

/// 真实上屏回调接收器（仅 `bench-metrics`）。
#[cfg(feature = "bench-metrics")]
pub type PresentTimingSink = Arc<dyn Fn(PresentTimingSample) + Send + Sync>;

/// 呈现一帧所需的 GPU 纹理（由 [`GpuContext::wrap_buffer`] 产出）。
///
/// 全程不触碰 CPU 像素（D1：禁止 CPU 回读）。变体对应不同的像素格式与
/// 着色器路径。
pub(crate) enum FrameSource {
    /// 单平面 BGRA：直接采样（passthrough 着色器）。
    Bgra {
        /// plane 0 包装出的纹理。
        texture: MetalTexture,
    },
    /// 双平面 NV12（'420v' / '420f'）：shader 里做 BT.709 转换。
    Nv12 {
        /// luma（plane 0，R8Unorm）。
        luma: MetalTexture,
        /// chroma（plane 1，RG8Unorm）。
        chroma: MetalTexture,
        /// '420f'（full range）为 true；矩阵不同。
        full_range: bool,
    },
}

/// 必须活到 GPU 用完源纹理的引用集合（零堆分配内联持有）。
///
/// CoreVideo 要求 `CVMetalTexture` 包装在 MTLTexture 使用期间保持存活；
/// `CVPixelBuffer`（IOSurface 的持有者）同理。两者随命令缓冲的完成回调
/// 一并释放（见 [`GpuContext::draw_and_present`]）。
pub(crate) enum FrameKeepAlive {
    /// 单平面 BGRA：持有源 `CVPixelBuffer` 与 plane 0 纹理包装。
    Bgra {
        /// present 期间对源像素缓冲的 +1 retain。
        _buffer: CFRetained<CVPixelBuffer>,
        /// plane 0 的 `CVMetalTexture` 包装。
        _plane0: CFRetained<CVMetalTexture>,
    },
    /// 双平面 NV12：持有源 `CVPixelBuffer` 与 luma/chroma 两枚纹理包装。
    Nv12 {
        /// present 期间对源像素缓冲的 +1 retain。
        _buffer: CFRetained<CVPixelBuffer>,
        /// luma（plane 0）的 `CVMetalTexture` 包装。
        _luma: CFRetained<CVMetalTexture>,
        /// chroma（plane 1）的 `CVMetalTexture` 包装。
        _chroma: CFRetained<CVMetalTexture>,
    },
}

// ─────────────────────────────────────────────────────────────────────────────
// D7 光标：形状缓存（GPU 纹理）+ 单次叠加绘制
// ─────────────────────────────────────────────────────────────────────────────

/// 光标形状的 GPU 缓存项（D7 形状缓存）。
///
/// 由 [`GpuContext::upload_cursor`] 上传一次，之后每次呈现直接复用；
/// 只有形状 id 变化（系统换光标样式）才重新上传。
pub(crate) struct CursorPlane {
    /// 形状 id（缓存键）。
    pub(super) id: u64,
    /// 形状纹理（BGRA8Unorm，ShaderRead）。
    pub(super) texture: MetalTexture,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) hotspot: (u32, u32),
}

impl CursorPlane {
    /// 是否可以继续缓存复用（同 id 且尺寸 / 热点一致）。
    ///
    /// id 相同但尺寸不同视为不匹配（防御调用方 id 复用错误）：走重新上传。
    pub(crate) fn matches(&self, shape: &CursorShape) -> bool {
        self.id == shape.id()
            && self.width == shape.width()
            && self.height == shape.height()
            && self.hotspot == shape.hotspot()
    }

    /// 形状 id。
    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    /// 形状尺寸 `(width, height)`（像素）。
    pub(crate) fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// 热点（形状内偏移）。
    pub(crate) fn hotspot(&self) -> (u32, u32) {
        self.hotspot
    }
}

/// 一次呈现里的光标叠加绘制参数（由渲染器按「当下」光标状态构造）。
pub(crate) struct CursorDraw {
    /// 光标纹理（克隆 [`CursorPlane`] 的强引用，随命令缓冲完成回调释放）。
    pub(super) texture: MetalTexture,
    /// 顶点参数（NDC 矩形 + uv 子矩形，已含越界裁剪）。
    pub(super) uniforms: CursorUniforms,
}

impl CursorDraw {
    /// 由缓存的形状平面 + 裁剪后的可见矩形构造叠加绘制。
    ///
    /// `rect` 来自 [`rc_render::cursor::cursor_rect`]（像素坐标系，原点
    /// 左上、y 向下）；这里转成 NDC（y 向上）：
    /// `x' = x / vw * 2 - 1`、`y' = 1 - 2 * y / vh`。
    pub(crate) fn new(plane: &CursorPlane, rect: &CursorRect, viewport: (u32, u32)) -> Self {
        let (vw, vh) = (viewport.0 as f32, viewport.1 as f32);
        let (px0, py0, px1, py1) = rect.px;
        let (u0, v0, u1, v1) = rect.uv; // v0 = 上、v1 = 下（uv 原点左上，v 向下）
        CursorDraw {
            texture: plane.texture.clone(),
            uniforms: CursorUniforms {
                // (x_left, y_bottom, x_right, y_top)
                rect: [
                    px0 / vw * 2.0 - 1.0,
                    1.0 - 2.0 * py1 / vh,
                    px1 / vw * 2.0 - 1.0,
                    1.0 - 2.0 * py0 / vh,
                ],
                // (u_left, v_bottom, u_right, v_top)：v_bottom 是较大的 v
                uv: [u0, v1, u1, v0],
            },
        }
    }
}

/// 四字符码转可读字符串（错误信息用）。
pub(super) fn fourcc(fmt: u32) -> String {
    let bytes = fmt.to_be_bytes();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// 支持的 CVPixelBuffer 格式（本地大写常量：绑定层的 k 前缀常量进 match
/// 模式会触发 non_upper_case_globals 告警）。
pub(super) const FMT_BGRA: u32 = kCVPixelFormatType_32BGRA;
/// '420v'（NV12 video range，SCK / VideoToolbox 常规输出）。
pub(super) const FMT_420V: u32 = kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;
/// '420f'（NV12 full range）。
pub(super) const FMT_420F: u32 = kCVPixelFormatType_420YpCbCr8BiPlanarFullRange;
