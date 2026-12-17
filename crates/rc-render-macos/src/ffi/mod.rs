//! Metal / CoreVideo / QuartzCore 的 FFI 边界。
//!
//! 本 crate 的**全部 `unsafe` 都集中在这个模块**：
//! - 设备 / 离屏 `CAMetalLayer` / 命令队列 / `CVMetalTextureCache` 的创建；
//! - `CVPixelBuffer` → `CVMetalTexture` → `MTLTexture` 的零拷贝包装（D1）；
//! - 渲染管线（MSL 着色器：NV12→BGRA 转换在 GPU shader 里做）；
//! - 「编码 → presentDrawable → commit → 完成回调释放源」的呈现链（D8）。
//!
//! 对外（`renderer.rs`）只暴露**安全**的包装方法，每个 `unsafe` 块都带
//! `// SAFETY:` 注释。本模块的存在使 crate 其余部分可以 `deny(unsafe_code)`。
//!
//! # 线程模型
//! [`GpuContext`] 声明 `Send`（同 `rc-capture-macos` 的 `StreamHandles` 约定）：
//! 对象随渲染器一起被**移动**（所有权移交），访问始终发生在持有 `&mut self`
//! 的单一线程上（`Renderer: Send` 的使用约定），不存在并发访问；ObjC/CF 的
//! release 本身线程安全。

// 见模块文档：本模块是 crate 内唯一允许 unsafe 的地方。
#![allow(unsafe_code)]

use std::ffi::c_void;
use std::ptr::NonNull;
#[cfg(feature = "bench-metrics")]
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
#[cfg(feature = "bench-metrics")]
use std::sync::{Arc, Mutex};

use block2::RcBlock;
use objc2::rc::{autoreleasepool, Retained};
use objc2::runtime::ProtocolObject;
use objc2_core_foundation::{CFRetained, CGSize};
use objc2_core_graphics::{kCGColorSpaceSRGB, CGColorSpace};
#[cfg(test)]
use objc2_core_video::kCVPixelFormatType_32BGRA;
#[cfg(any(test, feature = "window-bench"))]
use objc2_core_video::{kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange, kCVReturnSuccess};
use objc2_core_video::{
    CVMetalTexture, CVPixelBuffer, CVPixelBufferGetHeight, CVPixelBufferGetHeightOfPlane,
    CVPixelBufferGetPixelFormatType, CVPixelBufferGetPlaneCount, CVPixelBufferGetWidth,
    CVPixelBufferGetWidthOfPlane,
};
use objc2_metal::{
    MTLClearColor, MTLCommandBuffer, MTLCommandEncoder, MTLCommandQueue, MTLDevice, MTLDrawable,
    MTLLoadAction, MTLOrigin, MTLPixelFormat, MTLPrimitiveType, MTLRegion, MTLRenderCommandEncoder,
    MTLRenderPassDescriptor, MTLSize, MTLStorageMode, MTLStoreAction, MTLTexture,
    MTLTextureDescriptor, MTLTextureUsage,
};
use objc2_quartz_core::{CAMetalDrawable, CAMetalLayer};
use rc_render::cursor::CursorShape;

use crate::shader::CursorUniforms;

mod still_overlay;
use still_overlay::StillOverlayPlane;

mod pipelines;
mod shared;
mod types;

use shared::GpuBackend;
#[cfg(feature = "bench-metrics")]
pub(crate) use types::media_time_us;
#[cfg(feature = "bench-metrics")]
use types::{cf_time_to_us, DrawablePresentedBlock};
pub(crate) use types::{
    drawable_size_of, promote_present_thread_qos, retain_and_validate_buffer, with_autoreleasepool,
    CursorDraw, CursorPlane, FrameKeepAlive, FrameSource, RetainedPixelBuffer, SharedMetalLayer,
};
use types::{fourcc, MetalDrawable, MetalTexture, PresentDoneBlock, FMT_420F, FMT_420V, FMT_BGRA};
#[cfg(feature = "bench-metrics")]
pub use types::{PresentTimingSample, PresentTimingSink};

/// [`GpuContext`] 构造参数（物理像素尺寸、vsync、末帧保留、drawable 缓冲上限与进程级共享开关）。
#[derive(Debug, Clone, Copy)]
pub(crate) struct GpuInitOptions {
    pub(crate) size: (u32, u32),
    pub(crate) vsync: bool,
    pub(crate) retain_last_frame: bool,
    pub(crate) maximum_drawable_count: usize,
    pub(crate) share_process_gpu: bool,
}

/// 拥有 Metal 呈现所需的全部系统对象（或复用进程级共享 GPU 资源束）。
///
/// 窗口级独立资源（`CAMetalLayer` / `render_pass` / `cursor_plane` / `still_overlay` /
/// `last_frame` / `offscreen_target`）严格归本上下文所有；底层 `MTLDevice` /
/// `MTLCommandQueue` / `Pipelines` / `CVMetalTextureCache` 按配置选择独享或进程级共享。
pub(crate) struct GpuContext {
    backend: GpuBackend,
    layer: Retained<CAMetalLayer>,
    /// 预配置的渲染通道描述符，热路径只更新 target texture 与 loadAction，避免每帧分配对象。
    render_pass: Retained<MTLRenderPassDescriptor>,
    /// 是否保留最近一帧 `CVPixelBuffer`（`still_overlay` 静态补帧重呈现用；窗口代理模式置 `false` 省显存）。
    retain_last_frame: bool,
    /// 初始化后从 `CAMetalLayer` 读回的实际 `maximumDrawableCount` 快照（2 或 3）。
    maximum_drawable_count: usize,
    /// 初始化后从 `CAMetalLayer` 读回的实际色彩空间名称快照（期望 `kCGColorSpaceSRGB`）。
    colorspace_name: Option<String>,
    /// D7 形状缓存：当前光标纹理（同 id 不重传）。放在这里（而非渲染器）
    /// 是为了搭 [`GpuContext`] 既有的 Send 声明便车——光标纹理只在本
    /// 上下文内存活，不单独穿越线程边界。
    cursor_plane: Option<CursorPlane>,
    /// D10 静帧无损叠加纹理（仅首次 `apply_still_tile` 时惰性分配）。
    still_overlay: Option<StillOverlayPlane>,
    /// 逻辑清空标志：`clear_still_tiles` O(1) 置 true，下次写入新 tile 时才真正清零 GPU 纹理。
    still_overlay_needs_clear: bool,
    /// 最近一次成功呈现帧的 +1 retain 引用（仅 `retain_last_frame == true` 时保留）。
    last_frame: Option<(CFRetained<CVPixelBuffer>, (u32, u32))>,
    /// 离屏基准渲染目标纹理（仅 [`MetalOffscreenSink`] 按需创建，复用同一设备与管线）。
    offscreen_target: Option<MetalTexture>,
    /// 是否已注册真实上屏回调（无回调时热路径跳过 `Mutex` 加锁，仅 `bench-metrics` 启用）。
    #[cfg(feature = "bench-metrics")]
    has_present_sink: AtomicBool,
    /// 真实上屏回调接收器（仅 `bench-metrics` 启用）。
    #[cfg(feature = "bench-metrics")]
    present_sink: Arc<Mutex<Option<PresentTimingSink>>>,
    /// 下一次 `draw_present_commit` 关联的帧 tag（仅 `bench-metrics` 启用）。
    #[cfg(feature = "bench-metrics")]
    next_frame_tag: Arc<AtomicU64>,
}

// SAFETY: 这组对象随 MetalRenderer 一起被移动（Send = 跨线程移交所有权）。
// 访问始终发生在持有 &mut self 的单一线程上（Renderer: Send 的使用约定），
// 不存在并发访问；释放（Drop）发生在最终 owning 线程，ObjC/CF 的 release
// 是线程安全的。同 rc-capture-macos 的 StreamHandles。
unsafe impl Send for GpuContext {}

impl Drop for GpuContext {
    fn drop(&mut self) {
        // 先释放本窗口独立 GPU 资源，再 flush `CVMetalTextureCache` 回收未引用的纹理映射。
        // 若 `backend` 为 `GpuBackend::Shared`，进程级共享的 `MTLCommandQueue` / `Pipelines` /
        // `CVMetalTextureCache` 不会被销毁。
        self.last_frame = None;
        self.cursor_plane = None;
        self.still_overlay = None;
        self.offscreen_target = None;
        self.backend.flush_texture_cache();
    }
}

impl GpuContext {
    /// 创建离屏上下文（默认全屏配置：`retain_last_frame = true`, `maximum_drawable_count = 3`, `share_process_gpu = false`）。
    pub(crate) fn new_offscreen(size: (u32, u32), vsync: bool) -> Result<Self, String> {
        Self::new_offscreen_with_options(GpuInitOptions {
            size,
            vsync,
            retain_last_frame: true,
            maximum_drawable_count: 3,
            share_process_gpu: false,
        })
    }

    /// 按显式参数创建离屏上下文：`CAMetalLayer` 不挂任何 NSView/NSWindow 也能 `nextDrawable`。
    pub(crate) fn new_offscreen_with_options(opts: GpuInitOptions) -> Result<Self, String> {
        // CAMetalLayer 继承 CALayer 的 +layer 类方法（生成 +1 实例，安全方法）。
        let layer = CAMetalLayer::layer();
        Self::init(layer, opts)
    }

    /// 采用调用方已有的 `CAMetalLayer`（NSView / 窗口路径，可选构造）。
    ///
    /// `layer` 指向调用方保持存活的 `CAMetalLayer` 实例；本上下文 retain
    /// 一份强引用，调用方对 layer 的所有权不受影响。
    pub(crate) fn adopt_layer_with_options(
        layer: *mut c_void,
        opts: GpuInitOptions,
    ) -> Result<Self, String> {
        if layer.is_null() {
            return Err("layer 指针为空".to_string());
        }
        // SAFETY: 调用方契约保证指针指向合法存活的 CAMetalLayer（或子类）；
        // retain 升级为 +1 强引用（返回 None 仅当对象正在销毁）。
        let layer = unsafe { Retained::retain(layer.cast::<CAMetalLayer>()) }
            .ok_or_else(|| "retain CAMetalLayer 失败".to_string())?;
        Self::init(layer, opts)
    }

    /// 公共初始化：设备/队列/纹理缓存/管线（独享或进程共享）与 layer 色彩空间和低延迟属性配置。
    fn init(layer: Retained<CAMetalLayer>, opts: GpuInitOptions) -> Result<Self, String> {
        let backend = GpuBackend::acquire(opts.share_process_gpu)?;
        let device = backend.device();
        let clamped_drawables = opts.maximum_drawable_count.clamp(2, 3);

        // layer 配置：BGRA8 后备缓冲、显式 sRGB 色彩空间（MEDIA-P1-1）、物理像素 drawableSize、
        // 2..=3 个 drawable（常规窗 3 缓冲支撑 120–380fps 平滑吞吐，瞬态弹出层可用 2 缓冲降显存）、
        // framebufferOnly=true（drawable 只作渲染目标，性能更优）、
        // opaque=true（免除合成器与桌面背景的整窗 alpha 混合）、
        // allowsNextDrawableTimeout=true（遮挡/最小化时保证 D6 可恢复返回 None 而非死锁）、
        // presentsWithTransaction=false（禁止隐式 CATransaction 同步阻塞）、
        // displaySyncEnabled（D2：false = Present(0) 等价，不等 vblank）。
        layer.setDevice(Some(device));
        layer.setPixelFormat(MTLPixelFormat::BGRA8Unorm);

        // MEDIA-P1-1：显式绑定 kCGColorSpaceSRGB，防止 macOS WindowServer 将 colorspace == nil
        // 的 CAMetalLayer 按原生 Display P3 宽色域直接解释 sRGB/BT.709 输出导致画面过饱和。
        // SAFETY: `kCGColorSpaceSRGB` 为 CoreGraphics SDK 常量 CFString，进程生命周期内恒有效。
        let srgb_name = unsafe { kCGColorSpaceSRGB };
        let srgb_cs = CGColorSpace::with_name(Some(srgb_name))
            .ok_or_else(|| "CGColorSpaceCreateWithName(kCGColorSpaceSRGB) 失败".to_string())?;
        layer.setColorspace(Some(&srgb_cs));
        // `srgb_cs`（`CFRetained<CGColorSpace>`）在作用域结束时自动 CFRelease，与 create +1 严格配平；
        // `CAMetalLayer::setColorspace:` 内部会自行 CFRetain。
        drop(srgb_cs);

        layer.setDrawableSize(CGSize {
            width: opts.size.0 as f64,
            height: opts.size.1 as f64,
        });
        layer.setMaximumDrawableCount(clamped_drawables);
        layer.setFramebufferOnly(true);
        layer.setOpaque(true);
        layer.setAllowsNextDrawableTimeout(true);
        layer.setPresentsWithTransaction(false);
        layer.setDisplaySyncEnabled(opts.vsync);

        let maximum_drawable_count = layer.maximumDrawableCount();
        let colorspace_name = layer
            .colorspace()
            .and_then(|cs| CGColorSpace::name(Some(&cs)))
            .map(|name| name.to_string());

        // 预建渲染通道描述符：视频全屏 quad 覆盖整个 drawable 时用 DontCare，
        // 若启用 letterbox/pillarbox 则用 Clear + 黑色清屏（由热路径按需切换 loadAction）。
        let render_pass = MTLRenderPassDescriptor::new();
        // SAFETY: 索引 0 在 colorAttachments 有效范围内（系统固定 4 个槽位）。
        let att = unsafe { render_pass.colorAttachments().objectAtIndexedSubscript(0) };
        att.setLoadAction(MTLLoadAction::DontCare);
        att.setStoreAction(MTLStoreAction::Store);
        att.setClearColor(MTLClearColor {
            red: 0.0,
            green: 0.0,
            blue: 0.0,
            alpha: 1.0,
        });

        Ok(GpuContext {
            backend,
            layer,
            render_pass,
            retain_last_frame: opts.retain_last_frame,
            maximum_drawable_count,
            colorspace_name,
            cursor_plane: None,
            still_overlay: None,
            still_overlay_needs_clear: false,
            last_frame: None,
            offscreen_target: None,
            #[cfg(feature = "bench-metrics")]
            has_present_sink: AtomicBool::new(false),
            #[cfg(feature = "bench-metrics")]
            present_sink: Arc::new(Mutex::new(None)),
            #[cfg(feature = "bench-metrics")]
            next_frame_tag: Arc::new(AtomicU64::new(0)),
        })
    }

    /// 注册真实扫描上屏回调（仅 `bench-metrics`）。
    #[cfg(feature = "bench-metrics")]
    pub(crate) fn set_present_timing_sink(&self, sink: Option<PresentTimingSink>) {
        self.has_present_sink
            .store(sink.is_some(), Ordering::Release);
        let mut guard = self.present_sink.lock().unwrap_or_else(|e| e.into_inner());
        *guard = sink;
    }

    /// 设置下一次 `present` 关联的帧 tag（仅 `bench-metrics`）。
    #[cfg(feature = "bench-metrics")]
    pub(crate) fn set_next_frame_tag(&self, tag: u64) {
        self.next_frame_tag.store(tag, Ordering::Relaxed);
    }

    /// 读取当前待关联帧 tag（供异步呈现路径在入队时精确快照，仅 `bench-metrics`）。
    #[cfg(feature = "bench-metrics")]
    pub(crate) fn current_next_frame_tag(&self) -> u64 {
        self.next_frame_tag.load(Ordering::Relaxed)
    }

    /// 克隆一份 `CAMetalLayer` 句柄供异步呈现线程锁外调用 `nextDrawable()`。
    pub(crate) fn clone_layer(&self) -> SharedMetalLayer {
        SharedMetalLayer(self.layer.clone())
    }

    /// 当前 drawable 尺寸（物理像素，`drawableSize` 的单位）。
    pub(crate) fn drawable_size(&self) -> (u32, u32) {
        let s = self.layer.drawableSize();
        (s.width.round() as u32, s.height.round() as u32)
    }

    /// 设置 drawable 尺寸（物理像素），并刷新 `CVMetalTextureCache` 释放旧尺寸纹理缓存项。调用方保证非零。
    pub(crate) fn set_drawable_size(&self, size: (u32, u32)) {
        // 绑定层安全方法（纯属性赋值）。
        self.layer.setDrawableSize(CGSize {
            width: size.0 as f64,
            height: size.1 as f64,
        });
        self.backend.flush_texture_cache();
    }

    /// 线程安全刷新 `CVMetalTextureCache`（resize 与 teardown 时调用）。
    pub(crate) fn flush_texture_cache(&self) {
        self.backend.flush_texture_cache();
    }

    /// 是否保留最近一次呈现帧的 `CVPixelBuffer`（`false` 时避免窗口模式常驻末帧显存）。
    pub(crate) fn retains_last_frame(&self) -> bool {
        self.retain_last_frame
    }

    /// 当前是否持有已保留的最近一帧 `CVPixelBuffer`。
    pub(crate) fn has_retained_last_frame(&self) -> bool {
        self.last_frame.is_some()
    }

    /// 初始化时从 `CAMetalLayer` 读回的色彩空间名称（如 `"kCGColorSpaceSRGB"`）。
    pub(crate) fn colorspace_name(&self) -> Option<&str> {
        self.colorspace_name.as_deref()
    }

    /// 初始化时从 `CAMetalLayer` 读回的 `maximumDrawableCount`（2 或 3）。
    pub(crate) fn maximum_drawable_count(&self) -> usize {
        self.maximum_drawable_count
    }

    /// 是否正在复用进程级共享 Metal 资源束（`SharedGpuState`）。
    pub(crate) fn is_using_shared_gpu(&self) -> bool {
        self.backend.is_shared()
    }

    /// 导出底层 `(device, queue, cache, bgra_pipeline)` 地址用于共享断言。
    pub(crate) fn resource_ptrs(&self) -> (usize, usize, usize, usize) {
        self.backend.resource_ptrs()
    }

    /// vsync 开关（`displaySyncEnabled`，D2）。
    ///
    /// 保持 `maximumDrawableCount = 3`：实测 macOS 120Hz ProMotion 下 `maximumDrawableCount = 2`
    /// 因 WindowServer 回收 drawable 的合成期略超 1 拍（~9.1ms），连续提交每 ~10 帧滑拍 1 次
    /// （109 fps / 1% Low 掉到 60 fps），因此无论是否开 VSync 均保留三缓冲。
    pub(crate) fn set_display_sync(&self, on: bool) {
        // 绑定层安全方法。
        self.layer.setDisplaySyncEnabled(on);
    }

    /// 读回 layer 的 `displaySyncEnabled`（测试用真值断言）。
    pub(crate) fn display_sync_enabled(&self) -> bool {
        self.layer.displaySyncEnabled()
    }

    /// 读回 layer 配置快照 `(maximumDrawableCount, allowsNextDrawableTimeout, presentsWithTransaction, isOpaque)`（测试用）。
    #[cfg(test)]
    pub(crate) fn layer_low_latency_flags(&self) -> (usize, bool, bool, bool) {
        (
            self.layer.maximumDrawableCount(),
            self.layer.allowsNextDrawableTimeout(),
            self.layer.presentsWithTransaction(),
            self.layer.isOpaque(),
        )
    }

    /// 取一个 drawable（可能阻塞：池空时等 CoreAnimation 回收）。
    ///
    /// 拆出来是为了让真机测试能把「drawable 获取」与「present 调用」
    /// 分开计时（见 `renderer.rs` 的 `present_with_vsync_off_under_2ms`）。
    pub(crate) fn next_drawable(&self) -> Option<MetalDrawable> {
        self.layer.nextDrawable()
    }

    /// 借出 layer 指针（NSView 路径挂视图用）。
    ///
    /// 借用语义：调用方不得释放 / 修改引用计数；layer 存活期由本上下文
    /// （即 `MetalRenderer`）保证。
    pub(crate) fn layer_ptr(&self) -> *mut c_void {
        Retained::as_ptr(&self.layer).cast_mut().cast::<c_void>()
    }

    /// 设置 / 更新光标形状（D7 形状缓存 + GPU 纹理上传）。
    ///
    /// 返回 `true` = 本次新上传了一次纹理；`false` = 形状缓存命中
    /// （同 id 且尺寸 / 热点一致），未触碰 GPU。调用方（渲染器）据此
    /// 维护上传计数。
    pub(crate) fn set_cursor_shape(&mut self, shape: &CursorShape) -> Result<bool, String> {
        if let Some(plane) = &self.cursor_plane {
            if plane.matches(shape) {
                return Ok(false); // 形状缓存命中：同 id 不重传。
            }
        }
        let (w, h) = (shape.width(), shape.height());
        // SAFETY: descriptor 构造只创建描述对象；unsafe 标记来自绑定层对
        // width/height 不做边界检查的保守约定——此处是 CursorShape::validate
        // 校验过的非零 u32 光标位图尺寸。
        let desc = unsafe {
            MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                MTLPixelFormat::BGRA8Unorm,
                w as usize,
                h as usize,
                false,
            )
        };
        // setter 是绑定层安全方法（纯属性赋值）。
        desc.setUsage(MTLTextureUsage::ShaderRead);
        // 统一内存（Apple Silicon）用 Shared；离散 GPU（Intel 机型）用
        // Managed，replaceRegion 负责同步 CPU → GPU。
        let device = self.backend.device();
        desc.setStorageMode(if device.hasUnifiedMemory() {
            MTLStorageMode::Shared
        } else {
            MTLStorageMode::Managed
        });
        // newTextureWithDescriptor 是绑定层安全方法（返回 None = 创建失败）。
        let texture = device
            .newTextureWithDescriptor(&desc)
            .ok_or_else(|| "光标纹理创建失败（设备异常）".to_string())?;

        let region = MTLRegion {
            origin: MTLOrigin { x: 0, y: 0, z: 0 },
            size: MTLSize {
                width: w as usize,
                height: h as usize,
                depth: 1,
            },
        };
        // SAFETY: shape 已通过 validate（bgra.len() == w*h*4）；指针指向
        // 合法存活数据且在调用期间不变；bytesPerRow == w*4 与区域宽度一致。
        unsafe {
            texture.replaceRegion_mipmapLevel_withBytes_bytesPerRow(
                region,
                0,
                NonNull::from(shape.bgra()).cast(),
                w as usize * 4,
            )
        };
        self.cursor_plane = Some(CursorPlane {
            id: shape.id(),
            texture,
            width: w,
            height: h,
            hotspot: shape.hotspot(),
        });
        Ok(true)
    }

    /// 当前缓存的形状 id（D7 形状缓存）；从未上传过形状则 `None`。
    pub(crate) fn cursor_shape_id(&self) -> Option<u64> {
        self.cursor_plane.as_ref().map(CursorPlane::id)
    }

    /// 借出当前光标形状平面（构造叠加绘制用）。
    pub(crate) fn cursor_plane(&self) -> Option<&CursorPlane> {
        self.cursor_plane.as_ref()
    }

    /// 将已 retain 的跨线程 [`RetainedPixelBuffer`] 零拷贝包装为 Metal 采样纹理。
    pub(crate) fn wrap_retained_pixel_buffer(
        &self,
        buffer: RetainedPixelBuffer,
        declared: (u32, u32),
    ) -> Result<(FrameSource, FrameKeepAlive), String> {
        self.wrap_retained_buffer(buffer.0, declared)
    }

    /// 记住已 retain 的跨线程最近一帧（供静帧无损补帧即时重呈现使用）。
    pub(crate) fn remember_retained_last_frame(
        &mut self,
        buffer: RetainedPixelBuffer,
        size: (u32, u32),
    ) {
        self.remember_last_frame(buffer.0, size);
    }

    /// 克隆最近一次呈现帧的跨线程强引用（供异步 `apply_still_tile` 经邮箱重呈现，不阻塞调用线程）。
    pub(crate) fn clone_last_frame_retained(&self) -> Option<(RetainedPixelBuffer, (u32, u32))> {
        self.last_frame
            .as_ref()
            .map(|(buf, dims)| (RetainedPixelBuffer(buf.clone()), *dims))
    }

    /// 把 `CVPixelBuffer`（裸指针，借用）零拷贝包装成采样纹理（D1）。
    ///
    /// - `declared` 是 `DecodedFrame` 声明的宽高，与缓冲实际值不一致时报错；
    /// - 返回编码用的纹理与必须活到 GPU 完成的引用集合；
    /// - 支持的格式：'BGRA'（32BGRA）、'420v'、'420f'，其余报错。
    pub(crate) fn wrap_buffer(
        &self,
        raw: *mut c_void,
        declared: (u32, u32),
    ) -> Result<(FrameSource, FrameKeepAlive), String> {
        if raw.is_null() {
            return Err("CVPixelBuffer 指针为空".to_string());
        }
        // SAFETY: 调用方（解码器契约）保证指针指向合法存活的 CVPixelBuffer；
        // retain 升级为 +1 强引用，使源在本次 present 的 GPU 工作完成前不会被
        // 回收（非空已在上面检查，CFRetained::retain 对非空指针返回 +1 引用）。
        let buffer: CFRetained<CVPixelBuffer> = {
            let nn: NonNull<CVPixelBuffer> =
                NonNull::new(raw.cast()).ok_or_else(|| "CVPixelBuffer 指针为空".to_string())?;
            // SAFETY: nn 非空且指向合法 CVPixelBuffer（调用方契约）。
            unsafe { CFRetained::retain(nn) }
        };
        self.wrap_retained_buffer(buffer, declared)
    }

    /// 把已 retain 的 `CVPixelBuffer` 零拷贝包装成采样纹理。
    pub(crate) fn wrap_retained_buffer(
        &self,
        buffer: CFRetained<CVPixelBuffer>,
        declared: (u32, u32),
    ) -> Result<(FrameSource, FrameKeepAlive), String> {
        // 以下 getter 均为绑定层安全函数（只读，引用由 CFRetained 保证存活）。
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
            FMT_BGRA => {
                let (tex, cv) =
                    self.cache_texture(&buffer, MTLPixelFormat::BGRA8Unorm, actual.0, actual.1, 0)?;
                let keep = FrameKeepAlive::Bgra {
                    _buffer: buffer,
                    _plane0: cv,
                };
                Ok((FrameSource::Bgra { texture: tex }, keep))
            }
            FMT_420V | FMT_420F => {
                // 双平面校验：'420x' 必须是 2 平面 planar 缓冲。
                let planes = CVPixelBufferGetPlaneCount(&buffer);
                if planes < 2 {
                    return Err(format!(
                        "NV12 缓冲平面数异常: {} (期望 >= 2), fourcc='{}'",
                        planes,
                        fourcc(fmt)
                    ));
                }
                // luma = plane 0（原尺寸，R8Unorm）；chroma = plane 1（半宽半高，
                // RG8Unorm）—— 平面尺寸按 CoreVideo 上报取，不用 w/2 推算
                // （奇数分辨率时两者不同）。
                let cw = CVPixelBufferGetWidthOfPlane(&buffer, 1) as u32;
                let ch = CVPixelBufferGetHeightOfPlane(&buffer, 1) as u32;
                let (luma_tex, luma_cv) =
                    self.cache_texture(&buffer, MTLPixelFormat::R8Unorm, actual.0, actual.1, 0)?;
                let (chroma_tex, chroma_cv) =
                    self.cache_texture(&buffer, MTLPixelFormat::RG8Unorm, cw, ch, 1)?;
                let keep = FrameKeepAlive::Nv12 {
                    _buffer: buffer,
                    _luma: luma_cv,
                    _chroma: chroma_cv,
                };
                Ok((
                    FrameSource::Nv12 {
                        luma: luma_tex,
                        chroma: chroma_tex,
                        full_range: fmt == FMT_420F,
                    },
                    keep,
                ))
            }
            other => Err(format!(
                "不支持的 CVPixelBuffer 格式 fourcc='{}' (0x{other:08x}); \
                 支持 'BGRA' / '420v' / '420f'",
                fourcc(other)
            )),
        }
    }

    /// 单平面包装：CVMetalTextureCacheCreateTextureFromImage + 取 MTLTexture。
    fn cache_texture(
        &self,
        buffer: &CVPixelBuffer,
        pixel_format: MTLPixelFormat,
        width: u32,
        height: u32,
        plane: usize,
    ) -> Result<(MetalTexture, CFRetained<CVMetalTexture>), String> {
        self.backend
            .cache_texture(buffer, pixel_format, width, height, plane)
    }

    /// 编码一次全屏绘制并 present（D8：commit 返回后才回到调用方打点）。
    ///
    /// `overlay` 是 D7 光标本地叠加（`None` = 不叠加：合成关 / 光标隐藏 /
    /// 完全在目标外）。
    ///
    /// `source` / `keep` / `overlay` 被移动进命令缓冲的完成回调：GPU 用完
    /// 源纹理后才释放 `CVMetalTexture` 包装、`CVPixelBuffer` 的 retain 与
    /// 光标纹理引用。
    ///
    /// 失败（nextDrawable 为空等 device-lost 类）以 `Err(String)` 上抛，
    /// 由 `renderer.rs` 映射为可恢复错误（D6）。
    pub(crate) fn draw_and_present(
        &mut self,
        source: FrameSource,
        keep: FrameKeepAlive,
        overlay: Option<CursorDraw>,
        has_still_overlay: bool,
    ) -> Result<(), String> {
        autoreleasepool(|_| {
            // 离屏 layer 也能取 drawable；为空通常是层不可见 / 尺寸为 0 /
            // 设备异常 —— 对应 Windows 侧「窗口最小化时 Present 失败」的可恢复路径。
            let drawable = self.next_drawable().ok_or_else(|| {
                "nextDrawable 返回空（层不可见 / drawableSize 为 0 / 设备异常）".to_string()
            })?;
            self.draw_present_commit(&drawable, source, keep, overlay, has_still_overlay)
        })
    }

    /// present 调用本体（drawable 已由调用方取得）：编码一次全屏绘制 +
    /// 可选光标叠加（D7）、`presentDrawable`、`commit`（D8：commit 返回后
    /// 才回到调用方打点）。
    ///
    /// 拆出 drawable 获取，让真机测试可以只对「present 调用」计时
    /// （等价 Windows `Present(0)` 的调用成本），不被离屏层的
    /// drawable 回收节奏污染（见测试文档）。
    ///
    /// `source` / `keep` / `overlay` 被移动进命令缓冲的完成回调：GPU 用完
    /// 源纹理后才释放（同 [`GpuContext::draw_and_present`]）。
    ///
    /// 失败（编码器拿不到等 device-lost 类）以 `Err(String)` 上抛，
    /// 由 `renderer.rs` 映射为可恢复错误（D6）。
    /// 编码并附着释放回调：返回尚未 `commit` 的 `MTLCommandBuffer`（供 drawable 与离屏目标共用）。
    fn prepare_render_cmd(
        &mut self,
        target_tex: &ProtocolObject<dyn MTLTexture>,
        source: FrameSource,
        keep: FrameKeepAlive,
        overlay: Option<CursorDraw>,
        has_still_overlay: bool,
    ) -> Result<Retained<ProtocolObject<dyn MTLCommandBuffer>>, String> {
        // SAFETY: 索引 0 在 colorAttachments 有效范围内（系统固定 4 个槽位）。
        let att = unsafe {
            self.render_pass
                .colorAttachments()
                .objectAtIndexedSubscript(0)
        };
        att.setTexture(Some(target_tex));
        att.setLoadAction(load_action_for_video_quad(true));

        let cmd = self
            .backend
            .queue()
            .commandBuffer()
            .ok_or_else(|| "commandBuffer 创建失败（设备异常）".to_string())?;
        let enc_opt = cmd.renderCommandEncoderWithDescriptor(&self.render_pass);
        // 编码器已拷贝通道描述符，立即清除 descriptor 对本帧目标纹理的强引用。
        att.setTexture(None);
        let enc = enc_opt.ok_or_else(|| "renderCommandEncoder 创建失败（设备异常）".to_string())?;

        self.encode_frame(&enc, &source, &overlay, has_still_overlay);
        enc.endEncoding();

        let release = std::cell::Cell::new(Some((source, keep, overlay)));
        let block: PresentDoneBlock =
            RcBlock::new(move |_buf: NonNull<ProtocolObject<dyn MTLCommandBuffer>>| {
                drop(release.take());
            });
        // SAFETY: block 是刚创建的合法 RcBlock，指针在调用期间有效；Metal 按
        // ObjC 约定拷贝 handler block，随后 RcBlock 的释放不影响回调。
        unsafe { cmd.addCompletedHandler(NonNull::from(&*block).as_ptr()) };
        Ok(cmd)
    }

    pub(crate) fn draw_present_commit(
        &mut self,
        drawable: &MetalDrawable,
        source: FrameSource,
        keep: FrameKeepAlive,
        overlay: Option<CursorDraw>,
        has_still_overlay: bool,
    ) -> Result<(), String> {
        #[cfg(feature = "bench-metrics")]
        let tag = Some(self.next_frame_tag.load(Ordering::Relaxed));
        #[cfg(not(feature = "bench-metrics"))]
        let tag = None;
        self.draw_present_commit_inner(drawable, source, keep, overlay, has_still_overlay, tag)
    }

    #[cfg(feature = "bench-metrics")]
    pub(crate) fn draw_present_commit_with_tag(
        &mut self,
        drawable: &MetalDrawable,
        source: FrameSource,
        keep: FrameKeepAlive,
        overlay: Option<CursorDraw>,
        has_still_overlay: bool,
        emit_tag: Option<u64>,
    ) -> Result<(), String> {
        self.draw_present_commit_inner(drawable, source, keep, overlay, has_still_overlay, emit_tag)
    }

    fn draw_present_commit_inner(
        &mut self,
        drawable: &MetalDrawable,
        source: FrameSource,
        keep: FrameKeepAlive,
        overlay: Option<CursorDraw>,
        has_still_overlay: bool,
        #[cfg_attr(not(feature = "bench-metrics"), allow(unused_variables))] emit_tag: Option<u64>,
    ) -> Result<(), String> {
        autoreleasepool(|_| {
            let cmd = self.prepare_render_cmd(
                &drawable.texture(),
                source,
                keep,
                overlay,
                has_still_overlay,
            )?;
            let drawable_ref: &ProtocolObject<dyn MTLDrawable> = drawable.as_ref();
            #[cfg(feature = "bench-metrics")]
            if let Some(frame_tag) = emit_tag {
                if self.has_present_sink.load(Ordering::Acquire) {
                    let sink_opt = self
                        .present_sink
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone();
                    if let Some(sink) = sink_opt {
                        let submit_us = media_time_us();
                        let block: DrawablePresentedBlock = RcBlock::new(
                            move |presented: NonNull<ProtocolObject<dyn MTLDrawable>>| {
                                // SAFETY: Metal 保证回调期间 `presented` 指向有效的存活 MTLDrawable。
                                let d = unsafe { presented.as_ref() };
                                let presented_us = cf_time_to_us(d.presentedTime());
                                let drawable_id = d.drawableID() as u64;
                                sink(PresentTimingSample {
                                    frame_tag,
                                    submit_us,
                                    presented_us,
                                    drawable_id,
                                });
                            },
                        );
                        // SAFETY: `block` 为刚创建的有效 RcBlock，Metal 内部按 ObjC 约定拷贝保留至上屏完成。
                        unsafe {
                            drawable_ref.addPresentedHandler(NonNull::from(&*block).as_ptr())
                        };
                    }
                }
            }
            cmd.presentDrawable(drawable_ref);
            // commit 立即返回（不等待 GPU）；present 返回后由 renderer.rs 打点（D8）。
            cmd.commit();
            Ok(())
        })
    }

    /// 初始化或重建私有 GPU 离屏 BGRA8 渲染目标纹理（用于无窗口 VSync 限制的高帧率吞吐基准）。
    pub(crate) fn ensure_offscreen_target(&mut self, size: (u32, u32)) -> Result<(), String> {
        let w = size.0.max(1) as usize;
        let h = size.1.max(1) as usize;
        // SAFETY: pixel format BGRA8Unorm、非零尺寸、mipmapped=false 均为合法入参。
        let desc = unsafe {
            MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                MTLPixelFormat::BGRA8Unorm,
                w,
                h,
                false,
            )
        };
        desc.setUsage(MTLTextureUsage::RenderTarget);
        desc.setStorageMode(MTLStorageMode::Private);
        let tex = self
            .backend
            .device()
            .newTextureWithDescriptor(&desc)
            .ok_or_else(|| "创建离屏 Metal 渲染目标纹理失败".to_string())?;
        self.offscreen_target = Some(tex);
        Ok(())
    }

    /// 零拷贝绘制到私有离屏 `MTLTexture` 并 commit（真实 NV12→BGRA GPU 执行，不经合成器限帧）。
    pub(crate) fn draw_to_offscreen_target(
        &mut self,
        source: FrameSource,
        keep: FrameKeepAlive,
        has_still_overlay: bool,
    ) -> Result<(), String> {
        let Some(target) = self.offscreen_target.clone() else {
            return Err("离屏 Metal 目标纹理未初始化".to_string());
        };
        autoreleasepool(|_| {
            let cmd = self.prepare_render_cmd(&target, source, keep, None, has_still_overlay)?;
            cmd.commit();
            Ok(())
        })
    }

    /// 编码一帧的绘制序列：视频全屏 quad → 可选静帧无损叠加（D10）→ 可选光标本地叠加（D7）。
    ///
    /// 光标矩形由 CPU 侧「当下」缓存位置算出（vertex bytes），不进视频
    /// 管线；叠加在视频之后、同一渲染通道内（blend: SourceAlpha /
    /// OneMinusSourceAlpha，管线在 [`build_pipelines`] 里配）。
    pub(crate) fn encode_frame(
        &self,
        enc: &ProtocolObject<dyn MTLRenderCommandEncoder>,
        source: &FrameSource,
        overlay: &Option<CursorDraw>,
        has_still_overlay: bool,
    ) {
        let pipelines = self.backend.pipelines();
        match source {
            FrameSource::Bgra { .. } => enc.setRenderPipelineState(&pipelines.bgra),
            FrameSource::Nv12 {
                full_range: false, ..
            } => enc.setRenderPipelineState(&pipelines.nv12_video),
            FrameSource::Nv12 {
                full_range: true, ..
            } => enc.setRenderPipelineState(&pipelines.nv12_full),
        }
        match source {
            FrameSource::Bgra { texture } => {
                // SAFETY: 索引 0 在 fragment 纹理表有效范围内（管线只用 1 个槽位）。
                unsafe { enc.setFragmentTexture_atIndex(Some(&**texture), 0) };
            }
            FrameSource::Nv12 { luma, chroma, .. } => {
                // SAFETY: 索引 0 在 fragment 纹理表有效范围内（管线只用 2 个槽位）。
                unsafe { enc.setFragmentTexture_atIndex(Some(&**luma), 0) };
                // SAFETY: 索引 1 在 fragment 纹理表有效范围内（管线只用 2 个槽位）。
                unsafe { enc.setFragmentTexture_atIndex(Some(&**chroma), 1) };
            }
        }
        // 全屏 quad 由 vertex_id 在着色器内展开（无顶点缓冲）。
        // SAFETY: 顶点数 4 与 TriangleStrip 的 quad 拓扑一致；着色器只消费
        // vertex_id，没有绑定任何顶点缓冲，不存在越界访问。
        unsafe {
            enc.drawPrimitives_vertexStart_vertexCount(MTLPrimitiveType::TriangleStrip, 0, 4)
        };

        // D10：静帧无损补帧叠加（在视频 quad 之上、光标之下；无静帧叠加时零开销跳过）。
        if has_still_overlay && !self.still_overlay_needs_clear {
            if let Some(still) = &self.still_overlay {
                enc.setRenderPipelineState(&pipelines.still_overlay);
                // SAFETY: 索引 0 在 fragment 纹理表有效范围内（管线只用 1 个槽位）。
                unsafe { enc.setFragmentTexture_atIndex(Some(&*still.texture), 0) };
                // SAFETY: 顶点数 4 与 vs_quad TriangleStrip 拓扑一致，无顶点缓冲依赖。
                unsafe {
                    enc.drawPrimitives_vertexStart_vertexCount(
                        MTLPrimitiveType::TriangleStrip,
                        0,
                        4,
                    )
                };
            }
        }

        // D7：光标本地叠加（视频 quad 之后）。
        if let Some(cur) = overlay {
            enc.setRenderPipelineState(&pipelines.cursor);
            // SAFETY: 索引 0 在 fragment 纹理表有效范围内（光标管线只用 1 个槽位）。
            unsafe { enc.setFragmentTexture_atIndex(Some(&*cur.texture), 0) };
            // SAFETY: bytes 指向栈上合法的 CursorUniforms（#[repr(C)]，
            // 32 字节，与 MSL 侧 float4×2 布局一致），length 与结构尺寸一致；
            // 索引 0 是 vs_cursor 声明的唯一 vertex buffer（[[buffer(0)]]）。
            unsafe {
                enc.setVertexBytes_length_atIndex(
                    NonNull::from(&cur.uniforms).cast(),
                    std::mem::size_of::<CursorUniforms>(),
                    0,
                )
            };
            // SAFETY: 顶点数 4 与 TriangleStrip 的 quad 拓扑一致；vs_cursor 只
            // 消费 vertex_id 与 buffer(0)，无顶点缓冲越界；光标矩形可能与视频
            // quad 部分重叠，混合在 tile 内存里完成（无需中间纹理）。
            unsafe {
                enc.drawPrimitives_vertexStart_vertexCount(MTLPrimitiveType::TriangleStrip, 0, 4)
            };
        }
    }
}

/// 根据视频 quad 是否完整覆盖整个 drawable 选择通道 `MTLLoadAction`：
/// - 完整覆盖且不透明时返回 `DontCare`，免去 Apple Silicon TBDR 冗余 tile 清屏；
/// - 若存在 letterbox / pillarbox 黑边暴露区域则返回 `Clear`。
pub(crate) fn load_action_for_video_quad(covers_full_drawable: bool) -> MTLLoadAction {
    if covers_full_drawable {
        MTLLoadAction::DontCare
    } else {
        MTLLoadAction::Clear
    }
}

#[cfg(test)]
mod tests;

// ─────────────────────────────────────────────────────────────────────────────
// 渲染管线：运行时编译 MSL，三个 fragment 组合
// ─────────────────────────────────────────────────────────────────────────────

// ─────────────────────────────────────────────────────────────────────────────
// 测试支撑：构造真实 CVPixelBuffer（单测用，渲染路径不碰 CPU 像素）
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
pub(crate) mod test_support;

// ─────────────────────────────────────────────────────────────────────────────
// 真实窗口基准（`window-bench` feature）：NSWindow/NSView + 帧源的安全封装
// ─────────────────────────────────────────────────────────────────────────────

/// 主屏 `CVDisplayLink` 锁相节拍器（仅 `window-bench` feature）。
#[cfg(all(target_os = "macos", feature = "window-bench"))]
pub(crate) mod display_link;

/// 真实窗口基准的安全封装（`window-bench` feature）。
///
/// 供 `tests/window_present.rs`（harness = false，`fn main` 在主线程——
/// NSWindow 是 MainThreadOnly 类型，libtest 的测试体永远不在主线程）
/// 使用。unsafe 全部留在本模块（ffi 边界），对外只暴露安全 API。
///
/// # 用途
/// 挂真实窗口后测**完整 present 路径**（含 `nextDrawable`）的调用成本
/// 与 60fps×60s soak——离屏 layer 的 drawable 回收按合成器节奏（本机
/// 120Hz XDR ≈ 8.3ms/枚），不挂窗口测不出真实路径。
#[cfg(all(target_os = "macos", feature = "window-bench"))]
pub mod window_bench;
