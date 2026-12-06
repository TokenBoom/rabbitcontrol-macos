//! 进程级共享与独享 Metal GPU 资源束（`MTLDevice` / `MTLCommandQueue` / 编译期 `Pipelines` / `CVMetalTextureCache`）。
//!
//! 针对 `--dock-proxy` 多窗与瞬态弹出层场景（PERF-P1-5）：
//! 多个 [`GpuContext`](super::GpuContext) 可通过 [`OnceLock`] 复用进程内唯一一份已编译的
//! 5 条 MSL 渲染管线、`MTLCommandQueue` 与线程安全加锁保护的 `CVMetalTextureCache`，
//! 避免每次建窗在 AppKit 主线程重复编译着色器或创建独立命令队列与纹理缓存；
//! 窗口缩放与销毁时仅对 `CVMetalTextureCache` 执行线程安全 `CVMetalTextureCacheFlush(cache, 0)`，
//! 绝不销毁共享的进程级 GPU 资源。

#![allow(unsafe_code)]

use std::ptr::NonNull;
use std::sync::{Mutex, OnceLock};

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_core_foundation::CFRetained;
use objc2_core_video::{
    kCVReturnSuccess, CVMetalTexture, CVMetalTextureCache, CVMetalTextureGetTexture, CVPixelBuffer,
    CVReturn,
};
use objc2_metal::{MTLCommandQueue, MTLCreateSystemDefaultDevice, MTLDevice, MTLPixelFormat};

use super::pipelines::{build_pipelines, Pipelines};
use super::types::MetalTexture;

/// 进程级惰性初始化的 Metal 共享资源束。
pub(super) struct SharedGpuState {
    device: Retained<ProtocolObject<dyn MTLDevice>>,
    queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    /// 经轻量 `Mutex` 串行化 `create_texture_from_image` 与 `flush(0)`，
    /// 确保多窗口线程并发访问或 resize/teardown 时严格线程安全。
    cache: Mutex<CFRetained<CVMetalTextureCache>>,
    pipelines: Pipelines,
}

// SAFETY: Metal 规范保证 `MTLDevice`、`MTLCommandQueue` 及不可变 `MTLRenderPipelineState` 跨线程安全；
// `CVMetalTextureCache` 通过内部 `Mutex` 严格串行化 `create_texture_from_image` 与 `flush(0)`。
unsafe impl Send for SharedGpuState {}
// SAFETY: 同上，全部可变共享状态均由内部 `Mutex` 同步。
unsafe impl Sync for SharedGpuState {}

impl SharedGpuState {
    /// 构造一份新的 Metal 资源束（设备 + 命令队列 + `CVMetalTextureCache` + 5 条已编译管线）。
    pub(super) fn create() -> Result<Self, String> {
        let device =
            MTLCreateSystemDefaultDevice().ok_or_else(|| "无可用 Metal 设备".to_string())?;
        let queue = device
            .newCommandQueue()
            .ok_or_else(|| "newCommandQueue 失败".to_string())?;

        let mut cache_out: *mut CVMetalTextureCache = std::ptr::null_mut();
        // SAFETY: `cache_out` 是本栈合法出参指针；`device` 引用有效；返回值非 Success 时不写入出参。
        let rv: CVReturn = unsafe {
            CVMetalTextureCache::create(None, None, &device, None, NonNull::from(&mut cache_out))
        };
        if rv != kCVReturnSuccess {
            return Err(format!("CVMetalTextureCacheCreate 失败: CVReturn={rv}"));
        }
        // SAFETY: `rv == kCVReturnSuccess` 时 `cache_out` 指向 +1 所有权的新 `CVMetalTextureCache`。
        let cache =
            unsafe { CFRetained::from_raw(NonNull::new(cache_out).ok_or("cache 出参为空")?) };

        let pipelines = build_pipelines(&device)?;

        Ok(Self {
            device,
            queue,
            cache: Mutex::new(cache),
            pipelines,
        })
    }

    /// 获取或首次惰性初始化进程级全局共享资源束。
    pub(super) fn global() -> Result<&'static Self, String> {
        static SHARED: OnceLock<Result<SharedGpuState, String>> = OnceLock::new();
        match SHARED.get_or_init(Self::create) {
            Ok(state) => Ok(state),
            Err(err) => Err(err.clone()),
        }
    }

    #[inline]
    pub(super) fn device(&self) -> &ProtocolObject<dyn MTLDevice> {
        &self.device
    }

    #[inline]
    pub(super) fn queue(&self) -> &ProtocolObject<dyn MTLCommandQueue> {
        &self.queue
    }

    #[inline]
    pub(super) fn pipelines(&self) -> &Pipelines {
        &self.pipelines
    }

    /// 线程安全执行单平面零拷贝包装：`CVMetalTextureCacheCreateTextureFromImage` + 取 `MTLTexture`。
    pub(super) fn cache_texture(
        &self,
        buffer: &CVPixelBuffer,
        pixel_format: MTLPixelFormat,
        width: u32,
        height: u32,
        plane: usize,
    ) -> Result<(MetalTexture, CFRetained<CVMetalTexture>), String> {
        let mut tex_out: *mut CVMetalTexture = std::ptr::null_mut();
        let rv = {
            let cache_guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            // SAFETY: `tex_out` 是本栈合法出参指针；`cache_guard` 与 `buffer` 引用有效；
            // `plane`/尺寸与像素格式已由调用方按 CoreVideo 实际平面布局校验。
            unsafe {
                CVMetalTextureCache::create_texture_from_image(
                    None,
                    &cache_guard,
                    buffer,
                    None,
                    pixel_format,
                    width as usize,
                    height as usize,
                    plane,
                    NonNull::from(&mut tex_out),
                )
            }
        };
        if rv != kCVReturnSuccess {
            return Err(format!(
                "CVMetalTextureCacheCreateTextureFromImage 失败: CVReturn={rv} \
                 (plane={plane}, {width}x{height}, 非法或非 IOSurface/Metal 兼容缓冲?)"
            ));
        }
        // SAFETY: `rv == kCVReturnSuccess` 时 `tex_out` 指向 +1 的新 `CVMetalTexture`。
        let cv =
            unsafe { CFRetained::from_raw(NonNull::new(tex_out).ok_or("texture 出参为空")?) };
        let texture = CVMetalTextureGetTexture(&cv)
            .ok_or_else(|| "CVMetalTextureGetTexture 返回空".to_string())?;
        Ok((texture, cv))
    }

    /// 线程安全刷新 `CVMetalTextureCache`，释放已无引用的 IOSurface 纹理映射。
    pub(super) fn flush_texture_cache(&self) {
        let cache_guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        cache_guard.flush(0);
    }

    /// 导出 `(device, queue, cache, bgra_pipeline)` 底层指针地址，用于验证两渲染器是否共享同一进程级资源束。
    pub(super) fn resource_ptrs(&self) -> (usize, usize, usize, usize) {
        let cache_guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        (
            Retained::as_ptr(&self.device) as usize,
            Retained::as_ptr(&self.queue) as usize,
            CFRetained::as_ptr(&cache_guard).as_ptr() as usize,
            Retained::as_ptr(&self.pipelines.bgra) as usize,
        )
    }
}

/// [`GpuContext`](super::GpuContext) 持有的底层 GPU 资源所有权形态。
pub(super) enum GpuBackend {
    /// 进程级共享资源束：窗口销毁时仅 flush 纹理缓存，不销毁设备/队列/着色器/缓存本体。
    Shared(&'static SharedGpuState),
    /// 单渲染器独享资源束（默认模式，保持与既有单测和全屏渲染器完全一致的隔离语义）。
    Owned(Box<SharedGpuState>),
}

impl GpuBackend {
    pub(super) fn acquire(share_process_gpu: bool) -> Result<Self, String> {
        if share_process_gpu {
            Ok(Self::Shared(SharedGpuState::global()?))
        } else {
            Ok(Self::Owned(Box::new(SharedGpuState::create()?)))
        }
    }

    #[inline]
    fn state(&self) -> &SharedGpuState {
        match self {
            Self::Shared(s) => s,
            Self::Owned(s) => s,
        }
    }

    #[inline]
    pub(super) fn device(&self) -> &ProtocolObject<dyn MTLDevice> {
        self.state().device()
    }

    #[inline]
    pub(super) fn queue(&self) -> &ProtocolObject<dyn MTLCommandQueue> {
        self.state().queue()
    }

    #[inline]
    pub(super) fn pipelines(&self) -> &Pipelines {
        self.state().pipelines()
    }

    #[inline]
    pub(super) fn cache_texture(
        &self,
        buffer: &CVPixelBuffer,
        pixel_format: MTLPixelFormat,
        width: u32,
        height: u32,
        plane: usize,
    ) -> Result<(MetalTexture, CFRetained<CVMetalTexture>), String> {
        self.state()
            .cache_texture(buffer, pixel_format, width, height, plane)
    }

    #[inline]
    pub(super) fn flush_texture_cache(&self) {
        self.state().flush_texture_cache();
    }

    #[inline]
    pub(super) fn is_shared(&self) -> bool {
        matches!(self, Self::Shared(_))
    }

    #[inline]
    pub(super) fn resource_ptrs(&self) -> (usize, usize, usize, usize) {
        self.state().resource_ptrs()
    }
}
