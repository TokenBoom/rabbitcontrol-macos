//! [`Renderer`](rc_render::Renderer) 的 Metal 实现。
//!
//! 本文件是纯 Rust 的编排层：状态机 + D8 打点 + 错误映射，所有 ObjC/CF
//! 调用都在 [`crate::ffi`]（那里集中了全部 `unsafe`）。

use std::ffi::c_void;
use std::time::{Duration, Instant};

use rc_capture::FrameTexture;
use rc_decode::DecodedFrame;
use rc_render::cursor::{cursor_rect, CursorShape};
use rc_render::{Renderer, StillTilePatch};
use rc_types::{Error, PixelFormat, Rect, Result, Timestamp};

use crate::ffi::{CursorDraw, GpuContext};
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
}

impl Default for MetalRendererConfig {
    /// 1080p、vsync 关（D2）、会话起点 = 构造时刻、光标合成开。
    fn default() -> Self {
        MetalRendererConfig {
            size: (1920, 1080),
            vsync: false,
            session_start: None,
            cursor_compositing: true,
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
    period: Duration,
    next_slot: Option<Instant>,
}

impl AntiBurstPacer {
    pub(crate) fn new(fps: u32) -> Self {
        let clamped = fps.clamp(30, 480);
        let period = Duration::from_nanos(1_000_000_000 / u64::from(clamped));
        Self {
            period,
            next_slot: None,
        }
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

/// Metal 呈现器：离屏 `CAMetalLayer` + `CVMetalTextureCache` 零拷贝采样。
///
/// 延迟红线见 crate 文档（D1/D2/D6/D7/D8）。
pub struct MetalRenderer {
    gpu: GpuContext,
    state: RendererState,
    /// D7 形状缓存统计：GPU 上传次数（同 id 命中不计数；纹理本体缓存在
    /// [`GpuContext`] 里，随其 Send 声明一起存活）。
    cursor_shape_uploads: u64,
    /// D8 打点基准（会话时钟原点）。
    session_start: Instant,
    /// 成功呈现次数。
    presents: u64,
    /// 最近一次 present 调用的耗时（微秒，诊断用）。
    last_present_cost_us: u64,
    /// 是否正在叠加静帧无损补帧纹理（D10；常态 false 时零采样、零显存分配）。
    has_still_overlay: bool,
    /// 可选 `vsync=false` 轻量防突发节拍平滑器（默认 `None`，不干扰裸吞吐基准）。
    pacer: Option<AntiBurstPacer>,
}

impl MetalRenderer {
    /// 创建离屏渲染器（`CAMetalLayer` 不挂任何窗口，可无窗口测试）。
    ///
    /// 失败（无 Metal 设备、shader 编译失败等）返回 [`Error::InvalidConfig`]
    /// —— 构造期失败属于环境/配置问题，重建同配置不会好转，视为致命。
    pub fn new(cfg: MetalRendererConfig) -> Result<Self> {
        cfg.validate()?;
        let gpu = GpuContext::new_offscreen(cfg.size, cfg.vsync)
            .map_err(|msg| Error::InvalidConfig(format!("render init: {msg}")))?;
        let session_start = cfg.session_start.unwrap_or_else(Instant::now);
        Ok(MetalRenderer {
            gpu,
            state: RendererState {
                size: cfg.size,
                vsync: cfg.vsync,
                cursor: CursorState::default(),
                cursor_compositing: cfg.cursor_compositing,
            },
            cursor_shape_uploads: 0,
            session_start,
            presents: 0,
            last_present_cost_us: 0,
            has_still_overlay: false,
            pacer: None,
        })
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
        let gpu = GpuContext::adopt_layer(layer, cfg.size, cfg.vsync)
            .map_err(|msg| Error::InvalidConfig(format!("render adopt layer: {msg}")))?;
        let session_start = cfg.session_start.unwrap_or_else(Instant::now);
        Ok(MetalRenderer {
            gpu,
            state: RendererState {
                size: cfg.size,
                vsync: cfg.vsync,
                cursor: CursorState::default(),
                cursor_compositing: cfg.cursor_compositing,
            },
            cursor_shape_uploads: 0,
            session_start,
            presents: 0,
            last_present_cost_us: 0,
            has_still_overlay: false,
            pacer: None,
        })
    }

    /// 借出内部 `CAMetalLayer` 指针（NSView 路径挂视图用）。
    ///
    /// 借用语义：调用方不得释放 / 改引用计数；layer 存活期由本渲染器保证。
    pub fn layer_ptr(&self) -> *mut c_void {
        self.gpu.layer_ptr()
    }

    /// 当前呈现目标尺寸（物理像素；读回 layer 的 `drawableSize` 真值）。
    pub fn size(&self) -> (u32, u32) {
        self.gpu.drawable_size()
    }

    /// 当前 vsync 开关状态（D2：初始必须为关；读回 layer 真值）。
    pub fn vsync(&self) -> bool {
        self.gpu.display_sync_enabled()
    }

    /// 光标状态缓存（最近一次 `set_cursor` 的快照，D7）。
    pub fn cursor(&self) -> CursorState {
        self.state.cursor
    }

    /// 当前缓存的形状 id（D7 形状缓存）；从未设置过形状则 `None`。
    pub fn cursor_shape_id(&self) -> Option<u64> {
        self.gpu.cursor_shape_id()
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
        self.state.cursor_compositing
    }

    /// 开 / 关光标合成（D7 的合成开关）。
    pub fn set_cursor_compositing(&mut self, on: bool) {
        self.state.cursor_compositing = on;
    }

    /// 成功呈现次数。
    pub fn present_count(&self) -> u64 {
        self.presents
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
    ///
    /// 设为 `Some(120)` 可在不开启系统 VSync（避免 +19–27ms WindowServer 排队延迟）的前提下，
    /// 抑制紧邻 `< 8.33ms` 突发帧在合成器互踩导致的 `presentedTime == 0` 丢帧与亚周期抖动；
    /// 对 60fps 流（间隔 ~16.7ms）零等待。
    pub fn set_pacing_fps(&mut self, fps: Option<u32>) {
        self.pacer = fps.filter(|&f| f > 0).map(AntiBurstPacer::new);
    }

    /// 注册真实 GPU 扫描上屏时间戳回调（仅 `bench-metrics`，生产构建屏蔽）。
    #[cfg(feature = "bench-metrics")]
    pub fn set_present_timing_sink(&mut self, sink: Option<crate::ffi::PresentTimingSink>) {
        self.gpu.set_present_timing_sink(sink);
    }

    /// 设置下一次 `present` 关联的帧 tag（仅 `bench-metrics`，供 `addPresentedHandler` 回传对账）。
    #[cfg(feature = "bench-metrics")]
    pub fn set_next_frame_tag(&self, tag: u64) {
        self.gpu.set_next_frame_tag(tag);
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

        if !self.state.vsync {
            if let Some(pacer) = self.pacer.as_mut() {
                let now = Instant::now();
                let wait = pacer.compute_wait(now);
                if !wait.is_zero() {
                    pace_sleep_until(now + wait);
                }
            }
        }
        let call_start = Instant::now();

        // 包装失败 = 帧本身的问题（格式 / 尺寸 / 非 Metal 兼容）→ InvalidFrame。
        let (source, keep) = self
            .gpu
            .wrap_buffer(ptr, (frame.width, frame.height))
            .map_err(Error::InvalidFrame)?;
        let frame_buf = keep.buffer().clone();

        // D7：光标本地叠加——用「当下」缓存的位置算矩形（不进视频管线，
        // 位置滞后为 0）；合成关 / 光标隐藏 / 无形状 / 完全在目标外 → None。
        let overlay = self.cursor_overlay();

        // 呈现失败 = device-lost 类（nextDrawable 空 / 命令缓冲失败）→
        // 可恢复错误（D6）：上层重建渲染器后继续，绝不 panic。
        self.gpu
            .draw_and_present(source, keep, overlay, self.has_still_overlay)
            .map_err(|msg| Error::Capture {
                recoverable: true,
                msg: format!("render present: {msg}"),
            })?;
        self.gpu
            .remember_last_frame(frame_buf, (frame.width, frame.height));

        // D8：打点在 present 调用返回之后（commit 返回 ≠ 上屏完成，与
        // Windows Present(0) 返回时刻语义一致；在入口打点会偏小）。
        let done = Instant::now();
        self.presents += 1;
        self.last_present_cost_us = u64::try_from(call_start.elapsed().as_micros()).unwrap_or(0);
        Ok(Timestamp::since(self.session_start, done))
    }

    fn resize(&mut self, size: (u32, u32)) -> Result<()> {
        // 先校验：非法尺寸不得改变任何状态。
        self.state.apply_resize(size)?;
        self.gpu.set_drawable_size(size);
        Ok(())
    }

    fn set_vsync(&mut self, on: bool) {
        self.state.vsync = on;
        self.gpu.set_display_sync(on);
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
        self.state.cursor = CursorState { pos, visible };
    }

    fn set_cursor_shape(&mut self, shape: &CursorShape) -> Result<()> {
        MetalRenderer::set_cursor_shape(self, shape)
    }

    fn set_cursor_compositing(&mut self, on: bool) {
        MetalRenderer::set_cursor_compositing(self, on);
    }

    fn apply_still_tile(&mut self, patch: &StillTilePatch) -> Result<()> {
        let canvas = self.gpu.last_frame_size().unwrap_or(self.state.size);
        validate_still_tile_patch(patch, canvas)?;
        self.gpu
            .upload_still_tile(patch.rect, patch.format, &patch.pixels, canvas)
            .map_err(|msg| Error::Capture {
                recoverable: true,
                msg: format!("render still overlay upload: {msg}"),
            })?;
        self.has_still_overlay = true;
        // 静态屏下视频不会立刻推送新帧，用已保留的上一帧尽力重呈现一次。
        let cursor = self.cursor_overlay();
        let _ = self.gpu.re_present_last_frame(cursor, true);
        Ok(())
    }

    fn invalidate_still_tiles(&mut self, rects: &[Rect]) {
        if !self.has_still_overlay || rects.is_empty() {
            return;
        }
        self.gpu.invalidate_still_tiles(rects);
    }

    fn clear_still_tiles(&mut self) {
        self.has_still_overlay = false;
        self.gpu.mark_still_overlay_cleared();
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
    /// 构造本次 present 的光标叠加参数（D7）。
    ///
    /// 合成关 / 光标隐藏 / 未设置形状 / 形状完全在呈现目标外 → `None`；
    /// 部分越界时 [`cursor_rect`] 给出裁剪后的可见矩形（边缘不拉伸）。
    fn cursor_overlay(&self) -> Option<CursorDraw> {
        if !self.state.cursor_compositing || !self.state.cursor.visible {
            return None;
        }
        let plane = self.gpu.cursor_plane()?;
        let rect = cursor_rect(
            plane.size(),
            plane.hotspot(),
            self.state.cursor.pos,
            self.state.size,
        )?;
        Some(CursorDraw::new(plane, &rect, self.state.size))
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
        Ok(Timestamp::since(self.session_start, Instant::now()))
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
