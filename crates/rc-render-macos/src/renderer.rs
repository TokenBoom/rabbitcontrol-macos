//! [`Renderer`](rc_render::Renderer) 的 Metal 实现。
//!
//! 本文件是纯 Rust 的编排层：状态机 + D8 打点 + 错误映射，所有 ObjC/CF
//! 调用都在 [`crate::ffi`]（那里集中了全部 `unsafe`）。

use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use rc_capture::FrameTexture;
use rc_decode::DecodedFrame;
use rc_render::cursor::{cursor_rect, CursorShape};
use rc_render::{Renderer, StillTilePatch};
use rc_types::{Error, PixelFormat, Rect, Result, Timestamp};

use crate::ffi::{CursorDraw, GpuContext, GpuInitOptions, RetainedPixelBuffer};
use rc_render::CursorState;

/// 纯状态机：D2/D7 与 resize 的语义不依赖 GPU，可无 GPU 单测。
#[derive(Debug)]
struct RendererState {
    /// 呈现目标尺寸（物理像素）。
    size: (u32, u32),
    /// vsync 开关。初始必须为关（D2）。
    vsync: bool,
    /// 光标状态缓存（D7 的位置 / 可见性部分）。
    cursor: CursorState,
    /// 光标合成开关（D7）：false = 只画视频，不叠加光标。
    cursor_compositing: bool,
}

impl RendererState {
    /// resize 校验 + 更新。非法尺寸（任一边为 0）拒绝且不改变状态。
    fn apply_resize(&mut self, size: (u32, u32)) -> Result<()> {
        if size.0 == 0 || size.1 == 0 {
            return Err(Error::InvalidConfig(format!(
                "render: size must be non-zero (physical pixels), requested {size:?}, current {:?}",
                self.size
            )));
        }
        self.size = size;
        Ok(())
    }
}

/// Metal 渲染器配置。
#[derive(Debug, Clone)]
pub struct MetalRendererConfig {
    /// 呈现目标初始尺寸（**物理像素**，即 `drawableSize`）。
    pub size: (u32, u32),
    /// vsync 初始状态。默认必须为关（D2：开 vsync 每帧 +16.7ms）。
    pub vsync: bool,
    /// 会话起点（D8 打点基准）。`None` = 渲染器构造时刻。
    /// 会话层应注入真实会话起点，让返回的时间戳与端到端延迟测量同轴。
    pub session_start: Option<Instant>,
    /// 光标合成开关初始状态（D7）。真实混合在渲染管线里做。
    pub cursor_compositing: bool,
    /// 是否启用独立 `rc-metal-present` 1-slot 最新帧异步呈现线程：
    /// 将 `CAMetalLayer::nextDrawable()` 移出解码线程（`rc-ctrl-decode`），彻底消除 60Hz/VSync 或
    /// 合成器回收偶发抖动导致的解码队列积压与 0% 丢包 IDR 风暴；同时在 `nextDrawable()` 返回后自动
    /// 切换为期间到达的最新解码帧。默认 `false` 保持单测/离屏微基准同步语义，生产端启用 `true`。
    pub async_present: bool,
    /// 是否在每次呈现后保留最近一帧 `CVPixelBuffer` 强引用（供静帧无损补帧 `still_overlay` 重呈现）。
    /// 默认 `true` 保持全屏行为不变；窗口代理模式不启用 `still_overlay`，应置 `false` 避免常驻末帧显存。
    pub retain_last_frame: bool,
    /// `CAMetalLayer.maximumDrawableCount`（范围自动钳位到 `2..=3`，默认 `3` 维持高刷三缓冲，
    /// 瞬态弹出层/菜单可设为 `2` 降低显存占用）。
    pub maximum_drawable_count: usize,
    /// 是否复用进程级共享 Metal 资源束（`MTLDevice` / `MTLCommandQueue` / 编译后 `Pipelines` /
    /// `CVMetalTextureCache`）。默认 `false` 保持全屏/单测隔离；`--dock-proxy` 多窗口模式置 `true`
    /// 避免每次开窗在 AppKit 主线程重复编译 5 条 MSL 着色器。
    pub share_process_gpu: bool,
}

impl Default for MetalRendererConfig {
    /// 1080p、vsync 关（D2）、会话起点 = 构造时刻、光标合成开、默认同步呈现、保留末帧、3 缓冲、独享 GPU 资源。
    fn default() -> Self {
        MetalRendererConfig {
            size: (1920, 1080),
            vsync: false,
            session_start: None,
            cursor_compositing: true,
            async_present: false,
            retain_last_frame: true,
            maximum_drawable_count: 3,
            share_process_gpu: false,
        }
    }
}

impl MetalRendererConfig {
    /// 校验配置。非法项以 [`Error::InvalidConfig`] 返回，信息含字段名。
    pub fn validate(&self) -> Result<()> {
        if self.size.0 == 0 || self.size.1 == 0 {
            return Err(Error::InvalidConfig(
                "render: size must be non-zero".to_string(),
            ));
        }
        Ok(())
    }
}

/// `vsync = false` 下的轻量防突发节拍平滑器（纯 Rust，零分配、零锁）。
///
/// 在不开启 `displaySyncEnabled = true`（避免 macOS WindowServer 合成管线吃掉 +19–27ms 延迟）
/// 的前提下，吸收编码/网络/解码链路带来的早到突发帧（两帧间隔过近 `< T` 撞进同一扫描周期
/// 导致 `presentedTime == 0` 丢弃与 `7.5ms` 亚周期抖动）：
/// - 空闲/首帧/唤醒（距上帧 `>= 2T`）：0ms 立即放行，不增加任何首帧/跟手延迟；
/// - 正常或略晚到达（`now >= prev + T`）：0ms 立即放行并软锚定；
/// - 过早紧贴前帧到达（`now < prev + T`）：最多等待 `min(prev + T - now, T / 2)` 错开同一 VSync。
#[derive(Debug, Clone)]
pub(crate) struct AntiBurstPacer {
    fps: u32,
    period: Duration,
    next_slot: Option<Instant>,
}

impl AntiBurstPacer {
    pub(crate) fn new(fps: u32) -> Self {
        let clamped = fps.clamp(30, 480);
        let period = Duration::from_nanos(1_000_000_000 / u64::from(clamped));
        Self {
            fps: clamped,
            period,
            next_slot: None,
        }
    }

    pub(crate) fn fps(&self) -> u32 {
        self.fps
    }

    pub(crate) fn compute_wait(&mut self, now: Instant) -> Duration {
        let Some(prev) = self.next_slot else {
            self.next_slot = Some(now);
            return Duration::ZERO;
        };
        if now.saturating_duration_since(prev) >= self.period.saturating_mul(2) {
            self.next_slot = Some(now);
            return Duration::ZERO;
        }
        let target = prev + self.period;
        if now < target {
            let max_wait = self.period / 2;
            let wait = (target - now).min(max_wait);
            self.next_slot = Some(now + wait);
            wait
        } else {
            // 晚到帧以真实提交时刻 `now` 重锚，绝不把 `next_slot` 锚在过去，
            // 否则紧随其后的追赶突发帧会被误判为无需等待而撞进同一扫描周期。
            self.next_slot = Some(now);
            Duration::ZERO
        }
    }

    pub(crate) fn reset(&mut self) {
        self.next_slot = None;
    }
}

fn pace_sleep_until(target: Instant) {
    loop {
        let now = Instant::now();
        if now >= target {
            return;
        }
        let rem = target - now;
        if rem > Duration::from_micros(300) {
            std::thread::sleep(rem - Duration::from_micros(300));
        } else {
            std::hint::spin_loop();
        }
    }
}

struct RendererCore {
    gpu: GpuContext,
    state: RendererState,
    /// 是否正在叠加静帧无损补帧纹理（D10；常态 false 时零采样、零显存分配）。
    has_still_overlay: bool,
}

impl RendererCore {
    /// 按指定物理像素视口尺寸构造光标叠加参数（D7）。
    fn cursor_overlay_for(&self, viewport: (u32, u32)) -> Option<CursorDraw> {
        if !self.state.cursor_compositing || !self.state.cursor.visible {
            return None;
        }
        if viewport.0 == 0 || viewport.1 == 0 {
            return None;
        }
        let plane = self.gpu.cursor_plane()?;
        let rect = cursor_rect(
            plane.size(),
            plane.hotspot(),
            self.state.cursor.pos,
            viewport,
        )?;
        Some(CursorDraw::new(plane, &rect, viewport))
    }

    /// 构造本次 present 的光标叠加参数（D7，同步路径使用 `state.size`）。
    fn cursor_overlay(&self) -> Option<CursorDraw> {
        self.cursor_overlay_for(self.state.size)
    }
}

struct QueuedPresentFrame {
    buffer: RetainedPixelBuffer,
    dims: (u32, u32),
    /// `Some(tag)` 表示真实解码视频帧；`None` 表示静帧补丁重呈现（不向 `bench-metrics` 重复上报上屏样本）。
    #[cfg(feature = "bench-metrics")]
    frame_tag: Option<u64>,
}

#[derive(Default)]
struct AsyncMailbox {
    latest: Option<QueuedPresentFrame>,
    pending_drawable_size: Option<(u32, u32)>,
    pending_display_sync: Option<bool>,
    last_error: Option<String>,
    stop: bool,
    worker_exited: bool,
}

/// RAII 退出守卫：即使 `rc-metal-present` 意外 panic 展开也能置位 `worker_exited = true`，防止 D6 静默黑屏。
struct WorkerExitGuard(Arc<(Mutex<AsyncMailbox>, Condvar)>);

impl Drop for WorkerExitGuard {
    fn drop(&mut self) {
        let (lock, _) = &*self.0;
        let mut mb = lock.lock().unwrap_or_else(|e| e.into_inner());
        mb.worker_exited = true;
    }
}

struct AsyncPresentWorker {
    mailbox: Arc<(Mutex<AsyncMailbox>, Condvar)>,
    superseded_frames: Arc<AtomicU64>,
    handle: Option<JoinHandle<()>>,
}

impl AsyncPresentWorker {
    fn spawn(
        core: Arc<Mutex<RendererCore>>,
        diag: Arc<rc_render::RenderDiagCounters>,
    ) -> Result<Self> {
        let layer = core
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .gpu
            .clone_layer();
        let mailbox = Arc::new((Mutex::new(AsyncMailbox::default()), Condvar::new()));
        let superseded_frames = Arc::new(AtomicU64::new(0));
        let mb_w = Arc::clone(&mailbox);
        let sup_w = Arc::clone(&superseded_frames);
        let core_w = Arc::clone(&core);
        let diag_w = Arc::clone(&diag);

        let handle = std::thread::Builder::new()
            .name("rc-metal-present".into())
            .spawn(move || {
                let _exit_guard = WorkerExitGuard(Arc::clone(&mb_w));
                crate::ffi::promote_present_thread_qos();
                loop {
                    let (pending_size, pending_vsync, frame_opt) = {
                        let (lock, cv) = &*mb_w;
                        let mut mb = lock.lock().unwrap_or_else(|e| e.into_inner());
                        while mb.latest.is_none()
                            && mb.pending_drawable_size.is_none()
                            && mb.pending_display_sync.is_none()
                            && !mb.stop
                        {
                            mb = cv.wait(mb).unwrap_or_else(|e| e.into_inner());
                        }
                        if mb.stop {
                            break;
                        }
                        (
                            mb.pending_drawable_size.take(),
                            mb.pending_display_sync.take(),
                            mb.latest.take(),
                        )
                    };

                    // 整拍包在独立 `autoreleasepool` 中，杜绝后台无 RunLoop 线程累积 Objective-C 自动释放对象。
                    let stopped = crate::ffi::with_autoreleasepool(|| {
                        // 唯一操作 `CAMetalLayer` 的线程：先在 `nextDrawable` 之前应用待生效尺寸与 VSync 属性。
                        if let Some(size) = pending_size {
                            layer.set_drawable_size(size);
                        }
                        if let Some(on) = pending_vsync {
                            layer.set_display_sync(on);
                        }
                        let Some(mut frame) = frame_opt else {
                            return false;
                        };

                        // 在锁外获取 drawable：即使遇到 60Hz/VSync 或 WindowServer 回收等待，
                        // 也不阻塞解码线程、缩放、光标更新或最新帧投递。
                        let Some(drawable) = layer.next_drawable() else {
                            diag_w.no_drawable_drops.fetch_add(1, Ordering::Relaxed);
                            let (lock, _) = &*mb_w;
                            let mut mb = lock.lock().unwrap_or_else(|e| e.into_inner());
                            mb.last_error = Some(
                                "nextDrawable 返回空（层不可见 / drawableSize 为 0 / 设备异常）"
                                    .to_string(),
                            );
                            return false;
                        };

                        // Latest-frame-wins：若等待 `nextDrawable()` 期间到达了更新的解码帧，直接切换渲染最新帧。
                        {
                            let (lock, _) = &*mb_w;
                            let mut mb = lock.lock().unwrap_or_else(|e| e.into_inner());
                            if mb.stop {
                                return true;
                            }
                            if let Some(newer) = mb.latest.take() {
                                frame = newer;
                                sup_w.fetch_add(1, Ordering::Relaxed);
                                diag_w.superseded_frames.fetch_add(1, Ordering::Relaxed);
                            }
                        }

                        // 按当前 drawable 实际纹理尺寸投影光标，避免并发 resize 后出现投影错位。
                        let viewport = crate::ffi::drawable_size_of(&drawable);
                        // 仅短暂持有核心锁（~0.08ms）完成纹理包装与 Metal commit。
                        let res = {
                            let mut guard = core_w.lock().unwrap_or_else(|e| e.into_inner());
                            let overlay = guard.cursor_overlay_for(viewport);
                            let has_still = guard.has_still_overlay;
                            match guard
                                .gpu
                                .wrap_retained_pixel_buffer(frame.buffer, frame.dims)
                            {
                                Ok((source, keep)) => {
                                    #[cfg(feature = "bench-metrics")]
                                    let r = guard.gpu.draw_present_commit_with_tag(
                                        &drawable,
                                        source,
                                        keep,
                                        overlay,
                                        has_still,
                                        frame.frame_tag,
                                    );
                                    #[cfg(not(feature = "bench-metrics"))]
                                    let r = guard.gpu.draw_present_commit(
                                        &drawable, source, keep, overlay, has_still,
                                    );
                                    r
                                }
                                Err(e) => Err(e),
                            }
                        };
                        match res {
                            Ok(()) => {
                                diag_w.presented_drawables.fetch_add(1, Ordering::Relaxed);
                            }
                            Err(msg) => {
                                let (lock, _) = &*mb_w;
                                let mut mb = lock.lock().unwrap_or_else(|e| e.into_inner());
                                mb.last_error = Some(msg);
                            }
                        }
                        false
                    });
                    if stopped {
                        break;
                    }
                }
            })
            .map_err(|e| Error::InvalidConfig(format!("render async worker spawn: {e}")))?;

        Ok(Self {
            mailbox,
            superseded_frames,
            handle: Some(handle),
        })
    }
}

impl Drop for AsyncPresentWorker {
    fn drop(&mut self) {
        {
            let (lock, cv) = &*self.mailbox;
            let mut mb = lock.lock().unwrap_or_else(|e| e.into_inner());
            mb.stop = true;
            mb.latest = None;
            cv.notify_one();
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Metal 呈现器：离屏 `CAMetalLayer` + `CVMetalTextureCache` 零拷贝采样。
///
/// 延迟红线见 crate 文档（D1/D2/D6/D7/D8）。
pub struct MetalRenderer {
    /// 必须声明在 `last_frame_slot` 与 `core` 之前：Drop 按字段声明顺序先停止并 join `rc-metal-present` 线程，
    /// 再释放 `last_frame_slot` 归还 `CVPixelBuffer`，最后释放 `GpuContext` 并 `flush_texture_cache`。
    async_worker: Option<AsyncPresentWorker>,
    /// 异步呈现模式专用最近一帧保留槽（仅短持 O(1) 纳秒锁，与后台 GPU `draw_present_commit` 彻底解耦）。
    last_frame_slot: Mutex<Option<(RetainedPixelBuffer, (u32, u32))>>,
    core: Arc<Mutex<RendererCore>>,
    /// 构造期冻结的是否保留末帧配置（异步 `present()` 无锁读）。
    retain_last_frame: bool,
    /// 与 `GpuContext` 共享的帧 tag 原子变量（无锁 `Release`/`Acquire`，仅 `bench-metrics`）。
    #[cfg(feature = "bench-metrics")]
    next_frame_tag: Arc<AtomicU64>,
    /// 本地镜像的 vsync 开关（免去 `present()` 热路径多余加锁，并在异步模式下作为主状态真值）。
    vsync: bool,
    /// D7 形状缓存统计：GPU 上传次数（同 id 命中不计数；纹理本体缓存在
    /// [`GpuContext`] 里，随其 Send 声明一起存活）。
    cursor_shape_uploads: u64,
    /// D8 打点基准（会话时钟原点）。
    session_start: Instant,
    /// 成功呈现次数。
    presents: u64,
    /// 最近一次 present 调用的耗时（微秒，诊断用）。
    last_present_cost_us: u64,
    /// 可选 `vsync=false` 轻量防突发节拍平滑器（默认 `None`，不引入同步睡眠延迟）。
    pacer: Option<AntiBurstPacer>,
    /// 跨线程无锁渲染诊断计数器（供控制端 1Hz 帧级对账日志采样）。
    diag_counters: Arc<rc_render::RenderDiagCounters>,
}

impl MetalRenderer {
    fn from_gpu(gpu: GpuContext, cfg: MetalRendererConfig) -> Result<Self> {
        let session_start = cfg.session_start.unwrap_or_else(Instant::now);
        let vsync = cfg.vsync;
        let retain_last_frame = cfg.retain_last_frame;
        #[cfg(feature = "bench-metrics")]
        let next_frame_tag = gpu.next_frame_tag_arc();
        let diag_counters = Arc::new(rc_render::RenderDiagCounters::default());
        let core = Arc::new(Mutex::new(RendererCore {
            gpu,
            state: RendererState {
                size: cfg.size,
                vsync,
                cursor: CursorState::default(),
                cursor_compositing: cfg.cursor_compositing,
            },
            has_still_overlay: false,
        }));
        let async_worker = if cfg.async_present {
            Some(AsyncPresentWorker::spawn(
                Arc::clone(&core),
                Arc::clone(&diag_counters),
            )?)
        } else {
            None
        };
        Ok(MetalRenderer {
            async_worker,
            last_frame_slot: Mutex::new(None),
            core,
            retain_last_frame,
            #[cfg(feature = "bench-metrics")]
            next_frame_tag,
            vsync,
            cursor_shape_uploads: 0,
            session_start,
            presents: 0,
            last_present_cost_us: 0,
            pacer: None,
            diag_counters,
        })
    }

    /// 创建离屏渲染器（`CAMetalLayer` 不挂任何窗口，可无窗口测试）。
    ///
    /// 失败（无 Metal 设备、shader 编译失败等）返回 [`Error::InvalidConfig`]
    /// —— 构造期失败属于环境/配置问题，重建同配置不会好转，视为致命。
    pub fn new(cfg: MetalRendererConfig) -> Result<Self> {
        cfg.validate()?;
        let gpu_opts = GpuInitOptions {
            size: cfg.size,
            vsync: cfg.vsync,
            retain_last_frame: cfg.retain_last_frame,
            maximum_drawable_count: cfg.maximum_drawable_count,
            share_process_gpu: cfg.share_process_gpu,
        };
        let gpu = GpuContext::new_offscreen_with_options(gpu_opts)
            .map_err(|msg| Error::InvalidConfig(format!("render init: {msg}")))?;
        Self::from_gpu(gpu, cfg)
    }

    /// NSView / 窗口路径（可选构造，不进单测）：采用调用方已配置好的
    /// `CAMetalLayer`。
    ///
    /// # Safety-ish 契约（无 unsafe 代码，但指针契约在调用方）
    /// `layer` 必须指向合法存活的 `CAMetalLayer` 实例（典型来源：
    /// `NSView.wantsLayer = true` 后的 `view.layer`，或宿主 App 自建的
    /// Metal layer）。本渲染器 retain 一份强引用；调用方对 layer 的所有权
    /// 不受影响，layer 必须在渲染器存活期间保持 attach 状态。
    /// 尺寸语义同 [`MetalRenderer::new`]：**物理像素**（Retina 上由调用方
    /// 按 `bounds × backingScaleFactor` 换算，坑 6）。
    pub fn from_raw_layer(layer: *mut c_void, cfg: MetalRendererConfig) -> Result<Self> {
        cfg.validate()?;
        let gpu_opts = GpuInitOptions {
            size: cfg.size,
            vsync: cfg.vsync,
            retain_last_frame: cfg.retain_last_frame,
            maximum_drawable_count: cfg.maximum_drawable_count,
            share_process_gpu: cfg.share_process_gpu,
        };
        let gpu = GpuContext::adopt_layer_with_options(layer, gpu_opts)
            .map_err(|msg| Error::InvalidConfig(format!("render adopt layer: {msg}")))?;
        Self::from_gpu(gpu, cfg)
    }

    /// 借出内部 `CAMetalLayer` 指针（NSView 路径挂视图用）。
    ///
    /// 借用语义：调用方不得释放 / 改引用计数；layer 存活期由本渲染器保证。
    pub fn layer_ptr(&self) -> *mut c_void {
        self.core
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .gpu
            .layer_ptr()
    }

    /// 当前呈现目标尺寸（物理像素；同步模式读回 layer 真值，异步模式读主状态以免跨线程访问 `CAMetalLayer`）。
    pub fn size(&self) -> (u32, u32) {
        let core = self.core.lock().unwrap_or_else(|e| e.into_inner());
        if self.async_worker.is_some() {
            core.state.size
        } else {
            core.gpu.drawable_size()
        }
    }

    /// 当前 vsync 开关状态（D2：初始必须为关；同步模式读回 layer 真值，异步模式读主状态）。
    pub fn vsync(&self) -> bool {
        if self.async_worker.is_some() {
            self.vsync
        } else {
            self.core
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .gpu
                .display_sync_enabled()
        }
    }

    /// 光标状态缓存（最近一次 `set_cursor` 的快照，D7）。
    pub fn cursor(&self) -> CursorState {
        self.core
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .state
            .cursor
    }

    /// 当前缓存的形状 id（D7 形状缓存）；从未设置过形状则 `None`。
    pub fn cursor_shape_id(&self) -> Option<u64> {
        self.core
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .gpu
            .cursor_shape_id()
    }

    /// 形状缓存的 GPU 上传次数（D7）：同 id 重复设置不重传、不计数；
    /// 换 id（系统换光标样式）才 +1。
    pub fn cursor_shape_uploads(&self) -> u64 {
        self.cursor_shape_uploads
    }

    /// 设置 / 更新光标形状（D7 形状缓存 + GPU 纹理）。
    ///
    /// - 同 id（且尺寸 / 热点一致）命中缓存：不重传 GPU；
    /// - 新 id：上传一次 BGRA 纹理，之后每次 present 直接采样；
    /// - 形状非法（零尺寸 / 像素长度不符 / 热点越界）返回
    ///   [`Error::InvalidConfig`] 且不改变当前缓存。
    ///
    /// 位置与可见性经 [`Renderer::set_cursor`] 独立更新——光标移动从不
    /// 触碰像素数据（延迟感知为 0）。
    pub fn set_cursor_shape(&mut self, shape: &CursorShape) -> Result<()> {
        // 校验失败在 upload 之前抛出，当前缓存保持不变。
        shape.validate()?;
        let uploaded = self
            .core
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .gpu
            .set_cursor_shape(shape)
            .map_err(|msg| Error::Capture {
                recoverable: true,
                msg: format!("render cursor upload: {msg}"),
            })?;
        if uploaded {
            self.cursor_shape_uploads += 1;
        }
        Ok(())
    }

    /// 光标合成开关（D7）：false = present 只画视频、不叠加光标。
    pub fn cursor_compositing_enabled(&self) -> bool {
        self.core
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .state
            .cursor_compositing
    }

    /// 开 / 关光标合成（D7 的合成开关）。
    pub fn set_cursor_compositing(&mut self, on: bool) {
        self.core
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .state
            .cursor_compositing = on;
    }

    /// 成功呈现次数。
    pub fn present_count(&self) -> u64 {
        self.presents
    }

    /// 异步呈现模式下被最新帧覆盖丢弃的未上屏旧帧计数（诊断/基准用）。
    pub fn superseded_present_count(&self) -> u64 {
        self.async_worker
            .as_ref()
            .map_or(0, |w| w.superseded_frames.load(Ordering::Relaxed))
    }

    /// 最近一次 present 调用耗时（微秒，诊断 / 真机测试用）。
    pub fn last_present_cost_us(&self) -> u64 {
        self.last_present_cost_us
    }

    /// D8 打点基准（会话时钟原点）。
    pub fn session_start(&self) -> Instant {
        self.session_start
    }

    /// 开启或关闭 `vsync = false` 下的轻量防突发节拍平滑器（传 `None` 关闭）。
    pub fn set_pacing_fps(&mut self, fps: Option<u32>) {
        self.pacer = fps.filter(|&f| f > 0).map(AntiBurstPacer::new);
    }

    /// 当前已启用的轻量防突发节拍平滑频率（`None` 表示关闭）。
    pub fn pacing_fps(&self) -> Option<u32> {
        self.pacer.as_ref().map(AntiBurstPacer::fps)
    }

    /// 初始化时从 `CAMetalLayer` 读回的色彩空间名称（期望 `"kCGColorSpaceSRGB"`）。
    pub fn colorspace_name(&self) -> Option<String> {
        self.core
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .gpu
            .colorspace_name()
            .map(str::to_string)
    }

    /// 初始化时从 `CAMetalLayer` 读回的 `maximumDrawableCount`（2 或 3）。
    pub fn maximum_drawable_count(&self) -> usize {
        self.core
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .gpu
            .maximum_drawable_count()
    }

    /// 当前是否持有已保留的最近一帧 `CVPixelBuffer`（`retain_last_frame = false` 时恒为 `false`）。
    pub fn has_retained_last_frame(&self) -> bool {
        if self.async_worker.is_some() {
            self.last_frame_slot
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_some()
        } else {
            self.core
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .gpu
                .has_retained_last_frame()
        }
    }

    /// 是否正在复用进程级共享 Metal 资源束（`share_process_gpu = true`）。
    pub fn is_using_shared_gpu(&self) -> bool {
        self.core
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .gpu
            .is_using_shared_gpu()
    }

    /// 判断两个渲染器是否共享完全相同的底层 `MTLDevice` / `MTLCommandQueue` / `CVMetalTextureCache` / `Pipelines`。
    pub fn shares_gpu_resources_with(&self, other: &Self) -> bool {
        let a = self
            .core
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .gpu
            .resource_ptrs();
        let b = other
            .core
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .gpu
            .resource_ptrs();
        a == b
    }

    /// 注册真实 GPU 扫描上屏时间戳回调（仅 `bench-metrics`，生产构建屏蔽）。
    #[cfg(feature = "bench-metrics")]
    pub fn set_present_timing_sink(&mut self, sink: Option<crate::ffi::PresentTimingSink>) {
        if sink.is_none() {
            // 解除基准接收器时清空尚未提交的异步待呈现旧帧，防止跨场景/TTFF 轮次串帧。
            if let Some(worker) = self.async_worker.as_ref() {
                let (lock, _) = &*worker.mailbox;
                lock.lock().unwrap_or_else(|e| e.into_inner()).latest = None;
            }
        }
        self.core
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .gpu
            .set_present_timing_sink(sink);
    }

    /// 设置下一次 `present` 关联的帧 tag（仅 `bench-metrics`，供 `addPresentedHandler` 回传对账，无锁写入）。
    #[cfg(feature = "bench-metrics")]
    pub fn set_next_frame_tag(&self, tag: u64) {
        self.next_frame_tag.store(tag, Ordering::Release);
    }
}

impl Renderer for MetalRenderer {
    fn present(&mut self, frame: DecodedFrame) -> Result<Timestamp> {
        // D1 零拷贝：先校验 CVPixelBuffer 变体，非法帧直接拒收，不触发节拍等待或污染 pacer 状态。
        let FrameTexture::CVPixelBuffer(ptr) = frame.texture else {
            return Err(Error::InvalidFrame(format!(
                "rc-render-macos 只支持 CVPixelBuffer 零拷贝路径（D1），收到 {:?}",
                frame.texture
            )));
        };

        if !self.vsync {
            if let Some(pacer) = self.pacer.as_mut() {
                let now = Instant::now();
                let wait = pacer.compute_wait(now);
                if !wait.is_zero() {
                    pace_sleep_until(now + wait);
                }
            }
        }
        let call_start = Instant::now();

        if let Some(worker) = self.async_worker.as_ref() {
            let dims = (frame.width, frame.height);
            // 锁外完成 CoreVideo 尺寸/格式校验与 +1 retain，且异步热路径完全不触碰 `self.core.lock()`，
            // 避免后台 `rc-metal-present` 冷唤醒 `draw_present_commit` 反向阻塞 `rc-ctrl-decode` 线程。
            let retained =
                crate::ffi::retain_and_validate_buffer(ptr, dims).map_err(Error::InvalidFrame)?;
            if self.retain_last_frame {
                let prev = self
                    .last_frame_slot
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .replace((retained.clone(), dims));
                // 在锁外释放旧 `CVPixelBuffer` 引用，避免 `CFRelease` 延长持锁时间。
                drop(prev);
            }
            #[cfg(feature = "bench-metrics")]
            let frame_tag = Some(self.next_frame_tag.load(Ordering::Acquire));
            let queued = QueuedPresentFrame {
                buffer: retained,
                dims,
                #[cfg(feature = "bench-metrics")]
                frame_tag,
            };
            let prev_err = {
                let (lock, cv) = &*worker.mailbox;
                let mut mb = lock.lock().unwrap_or_else(|e| e.into_inner());
                if mb.worker_exited {
                    return Err(Error::Capture {
                        recoverable: true,
                        msg: "render present: async worker exited".to_string(),
                    });
                }
                let err = mb.last_error.take();
                if mb.latest.replace(queued).is_some() {
                    worker.superseded_frames.fetch_add(1, Ordering::Relaxed);
                    self.diag_counters
                        .superseded_frames
                        .fetch_add(1, Ordering::Relaxed);
                }
                cv.notify_one();
                err
            };
            let done = Instant::now();
            self.presents += 1;
            self.last_present_cost_us =
                u64::try_from(call_start.elapsed().as_micros()).unwrap_or(0);
            if let Some(msg) = prev_err {
                return Err(Error::Capture {
                    recoverable: true,
                    msg: format!("render present: {msg}"),
                });
            }
            return Ok(Timestamp::wrapping_since(self.session_start, done));
        }

        // 同步路径（离屏/微基准默认）：直接在调用线程完成纹理包装与呈现。
        {
            let mut core = self.core.lock().unwrap_or_else(|e| e.into_inner());
            let (source, keep) = core
                .gpu
                .wrap_buffer(ptr, (frame.width, frame.height))
                .map_err(Error::InvalidFrame)?;
            let frame_buf = core.gpu.retains_last_frame().then(|| keep.buffer().clone());
            let overlay = core.cursor_overlay();
            let has_still = core.has_still_overlay;
            core.gpu
                .draw_and_present(source, keep, overlay, has_still)
                .map_err(|msg| Error::Capture {
                    recoverable: true,
                    msg: format!("render present: {msg}"),
                })?;
            if let Some(buf) = frame_buf {
                core.gpu
                    .remember_last_frame(buf, (frame.width, frame.height));
            }
        }

        // D8：打点在 present 调用返回之后（commit 返回 ≠ 上屏完成，与
        // Windows Present(0) 返回时刻语义一致；在入口打点会偏小）。
        let done = Instant::now();
        self.presents += 1;
        self.diag_counters
            .presented_drawables
            .fetch_add(1, Ordering::Relaxed);
        self.last_present_cost_us = u64::try_from(call_start.elapsed().as_micros()).unwrap_or(0);
        Ok(Timestamp::wrapping_since(self.session_start, done))
    }

    fn resize(&mut self, size: (u32, u32)) -> Result<()> {
        {
            let mut core = self.core.lock().unwrap_or_else(|e| e.into_inner());
            // 先校验：非法尺寸不得改变任何状态。
            core.state.apply_resize(size)?;
            if self.async_worker.is_none() {
                core.gpu.set_drawable_size(size);
            } else {
                // 异步模式下 `CAMetalLayer.setDrawableSize` 由呈现线程应用，
                // 此处先行线程安全刷新 `CVMetalTextureCache`，释放旧尺寸纹理映射。
                core.gpu.flush_texture_cache();
            }
        }
        if let Some(worker) = self.async_worker.as_ref() {
            let (lock, cv) = &*worker.mailbox;
            let mut mb = lock.lock().unwrap_or_else(|e| e.into_inner());
            mb.pending_drawable_size = Some(size);
            cv.notify_one();
        }
        Ok(())
    }

    fn set_vsync(&mut self, on: bool) {
        self.vsync = on;
        {
            let mut core = self.core.lock().unwrap_or_else(|e| e.into_inner());
            core.state.vsync = on;
            if self.async_worker.is_none() {
                core.gpu.set_display_sync(on);
            }
        }
        if let Some(worker) = self.async_worker.as_ref() {
            let (lock, cv) = &*worker.mailbox;
            let mut mb = lock.lock().unwrap_or_else(|e| e.into_inner());
            mb.pending_display_sync = Some(on);
            cv.notify_one();
        }
        if let Some(pacer) = self.pacer.as_mut() {
            pacer.reset();
        }
    }

    fn set_pacing_fps(&mut self, fps: Option<u32>) {
        MetalRenderer::set_pacing_fps(self, fps);
    }

    fn set_cursor(&mut self, pos: (i32, i32), visible: bool) {
        // D7：只缓存位置 / 可见性（不触碰像素数据）——present 时按当下值
        // 本地叠加，光标位置滞后为 0。
        self.core
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .state
            .cursor = CursorState { pos, visible };
    }

    fn set_cursor_shape(&mut self, shape: &CursorShape) -> Result<()> {
        MetalRenderer::set_cursor_shape(self, shape)
    }

    fn set_cursor_compositing(&mut self, on: bool) {
        MetalRenderer::set_cursor_compositing(self, on);
    }

    fn apply_still_tile(&mut self, patch: &StillTilePatch) -> Result<()> {
        let async_last_frame = if self.async_worker.is_some() {
            self.last_frame_slot
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
        } else {
            None
        };
        let async_re_present = {
            let mut core = self.core.lock().unwrap_or_else(|e| e.into_inner());
            let canvas = if self.async_worker.is_some() {
                async_last_frame
                    .as_ref()
                    .map(|(_, dims)| *dims)
                    .unwrap_or(core.state.size)
            } else {
                core.gpu.last_frame_size().unwrap_or(core.state.size)
            };
            validate_still_tile_patch(patch, canvas)?;
            core.gpu
                .upload_still_tile(patch.rect, patch.format, &patch.pixels, canvas)
                .map_err(|msg| Error::Capture {
                    recoverable: true,
                    msg: format!("render still overlay upload: {msg}"),
                })?;
            core.has_still_overlay = true;
            if self.async_worker.is_some() {
                // 异步模式下绝不在调用线程触碰 `CAMetalLayer::nextDrawable()`（避免 ABBA 死锁与乱序提交），
                // 使用锁外已克隆的最近帧经邮箱交由 `rc-metal-present` 重呈现。
                async_last_frame
            } else {
                // 静态屏下视频不会立刻推送新帧，用已保留的上一帧尽力重呈现一次。
                let cursor = core.cursor_overlay();
                let _ = core.gpu.re_present_last_frame(cursor, true);
                None
            }
        };
        if let (Some(worker), Some((buffer, dims))) = (self.async_worker.as_ref(), async_re_present)
        {
            let (lock, cv) = &*worker.mailbox;
            let mut mb = lock.lock().unwrap_or_else(|e| e.into_inner());
            // 若邮箱里已有更新的视频帧待呈，不以旧底座覆盖——新帧上屏时会自动采样刚上传的 `still_overlay`。
            if mb.latest.is_none() && !mb.stop {
                mb.latest = Some(QueuedPresentFrame {
                    buffer,
                    dims,
                    #[cfg(feature = "bench-metrics")]
                    frame_tag: None,
                });
                cv.notify_one();
            }
        }
        Ok(())
    }

    fn invalidate_still_tiles(&mut self, rects: &[Rect]) {
        let mut core = self.core.lock().unwrap_or_else(|e| e.into_inner());
        if !core.has_still_overlay || rects.is_empty() {
            return;
        }
        core.gpu.invalidate_still_tiles(rects);
    }

    fn clear_still_tiles(&mut self) {
        let mut core = self.core.lock().unwrap_or_else(|e| e.into_inner());
        core.has_still_overlay = false;
        core.gpu.mark_still_overlay_cleared();
    }

    fn diag_counters(&self) -> Option<Arc<rc_render::RenderDiagCounters>> {
        Some(Arc::clone(&self.diag_counters))
    }
}

/// 校验静帧补丁（矩形非空/不越界、格式为 Rgba8/Bgra8、像素字节数精确匹配）。
fn validate_still_tile_patch(patch: &StillTilePatch, canvas: (u32, u32)) -> Result<()> {
    if patch.rect.width == 0 || patch.rect.height == 0 {
        return Err(Error::InvalidFrame(format!(
            "still tile rect must be non-empty, got {:?}",
            patch.rect
        )));
    }
    if !matches!(patch.format, PixelFormat::Rgba8 | PixelFormat::Bgra8) {
        return Err(Error::InvalidFrame(format!(
            "still tile requires Rgba8/Bgra8, got {:?}",
            patch.format
        )));
    }
    let Some(x_end) = patch.rect.x.checked_add(patch.rect.width) else {
        return Err(Error::InvalidFrame("still tile rect x overflow".into()));
    };
    let Some(y_end) = patch.rect.y.checked_add(patch.rect.height) else {
        return Err(Error::InvalidFrame("still tile rect y overflow".into()));
    };
    if x_end > canvas.0 || y_end > canvas.1 {
        return Err(Error::InvalidFrame(format!(
            "still tile {:?} out of canvas bounds {canvas:?}",
            patch.rect
        )));
    }
    let expected = (patch.rect.width as usize)
        .checked_mul(patch.rect.height as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| Error::InvalidFrame("still tile byte length overflow".into()))?;
    if patch.pixels.len() != expected {
        return Err(Error::InvalidFrame(format!(
            "still tile pixel len {} != expected {expected}",
            patch.pixels.len()
        )));
    }
    Ok(())
}

impl MetalRenderer {
    #[cfg(test)]
    fn cursor_overlay(&self) -> Option<CursorDraw> {
        self.core
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cursor_overlay()
    }

    #[cfg(test)]
    fn core_guard(&self) -> std::sync::MutexGuard<'_, RendererCore> {
        self.core.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// 零拷贝离屏 Metal 渲染接收端：将解码输出的 `CVPixelBuffer` 经 `CVMetalTextureCache`
/// 采样绘制到私有离屏 `MTLTexture` 并 `commit` 到 GPU 命令队列（不走 `CAMetalLayer::nextDrawable` /
/// 合成器 120Hz 节拍，专为高于显示刷新率（120/240/380fps）的真实 GPU 全链路吞吐测量设计）。
pub struct MetalOffscreenSink {
    gpu: GpuContext,
    size: (u32, u32),
    session_start: Instant,
    presents: u64,
}

impl MetalOffscreenSink {
    /// 创建离屏 GPU 渲染接收端。
    pub fn new(size: (u32, u32), session_start: Option<Instant>) -> Result<Self> {
        if size.0 == 0 || size.1 == 0 {
            return Err(Error::InvalidConfig(
                "offscreen sink: size must be non-zero".to_string(),
            ));
        }
        let mut gpu = GpuContext::new_offscreen(size, false).map_err(Error::InvalidConfig)?;
        gpu.ensure_offscreen_target(size)
            .map_err(Error::InvalidConfig)?;
        Ok(Self {
            gpu,
            size,
            session_start: session_start.unwrap_or_else(Instant::now),
            presents: 0,
        })
    }

    /// 累计已提交 GPU 绘制的帧数。
    pub fn presents(&self) -> u64 {
        self.presents
    }
}

impl Renderer for MetalOffscreenSink {
    fn present(&mut self, frame: DecodedFrame) -> Result<Timestamp> {
        let FrameTexture::CVPixelBuffer(ptr) = frame.texture else {
            return Err(Error::InvalidFrame(format!(
                "MetalOffscreenSink 只支持 CVPixelBuffer 零拷贝路径，收到 {:?}",
                frame.texture
            )));
        };
        if (frame.width, frame.height) != self.size && frame.width > 0 && frame.height > 0 {
            self.resize((frame.width, frame.height))?;
        }
        let (source, keep) = self
            .gpu
            .wrap_buffer(ptr, (frame.width, frame.height))
            .map_err(Error::InvalidFrame)?;
        self.gpu
            .draw_to_offscreen_target(source, keep, false)
            .map_err(|msg| Error::Capture {
                recoverable: true,
                msg: format!("offscreen present: {msg}"),
            })?;
        self.presents += 1;
        Ok(Timestamp::wrapping_since(
            self.session_start,
            Instant::now(),
        ))
    }

    fn resize(&mut self, size: (u32, u32)) -> Result<()> {
        if size.0 == 0 || size.1 == 0 {
            return Err(Error::InvalidConfig(
                "offscreen sink: size must be non-zero".to_string(),
            ));
        }
        if size != self.size {
            self.gpu
                .ensure_offscreen_target(size)
                .map_err(Error::InvalidConfig)?;
            self.size = size;
        }
        Ok(())
    }

    fn set_vsync(&mut self, _on: bool) {}

    fn set_cursor(&mut self, _pos: (i32, i32), _visible: bool) {}
}

// ─────────────────────────────────────────────────────────────────────────────
// 测试
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[path = "renderer_tests.rs"]
mod tests;
