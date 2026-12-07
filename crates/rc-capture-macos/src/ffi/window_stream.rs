//! 单应用窗口级 ScreenCaptureKit FFI 封装（`SCContentFilter(desktopIndependentWindow:)`、
//! 动态 `updateConfiguration`、`SCScreenshotManager` 首帧兜底与无锁代际门控）。
//!
//! 部分窗口级配置与首帧兜底流程借鉴自 OpenUU（MIT License, Copyright (c) 2026 onekb）。
//! 与全屏 [`super::build_stream_with_options`] 完全平行隔离，零触碰既有全屏 `SckBackend` 热路径。

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use objc2::rc::Retained;
use objc2::runtime::{AnyClass, ProtocolObject};
use objc2::{define_class, msg_send, sel, AnyThread, DefinedClass};
use objc2_core_foundation::{CFString, CGPoint, CGRect, CGSize};
use objc2_core_media::{CMSampleBuffer, CMTime, CMTimeFlags};
use objc2_core_video::{kCVImageBufferYCbCrMatrix_ITU_R_709_2, kCVPixelFormatType_32BGRA};
use objc2_foundation::{NSError, NSObject, NSObjectProtocol};
use objc2_screen_capture_kit::{
    SCCaptureResolutionType, SCContentFilter, SCFrameStatus, SCPresenterOverlayAlertSetting,
    SCScreenshotManager, SCShareableContent, SCStream, SCStreamConfiguration, SCStreamDelegate,
    SCStreamOutput, SCStreamOutputType, SCWindow,
};
use rc_pipeline::RectF;
use rc_types::Resolution;

use crate::window_sck::shadow_crop::{
    should_accept_window_frame, WindowCaptureKind, WindowDispatchQos,
};

use super::stream_handler::{
    frame_status_from_dict, host_time_us, image_buffer, minimum_frame_interval_us, nserror_message,
    pts_us, with_sample_attachment_dict,
};
#[cfg(test)]
pub(crate) use super::window_bgra::crop_bgra_pixel_buffer;
pub(crate) use super::window_bgra::{
    crop_bgra_pixel_buffer_with_pool, inspect_bgra_pixel_buffer, query_cg_window_info,
    set_current_thread_window_qos, BgraCropPool, BgraInspectResult,
};
use super::{fetch_shareable_content, raw, PixelBufferHandle, PIXEL_FORMAT_420V};

mod cg_colorspace_raw {
    use super::CFString;

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        pub static kCGColorSpaceSRGB: Option<&'static CFString>;
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 代际门控（红队 M-P1-1：Resize 期间零残余失配帧进入管线）
// ─────────────────────────────────────────────────────────────────────────────

#[inline]
fn pack_resolution(res: Resolution) -> u64 {
    (u64::from(res.width) << 32) | u64::from(res.height)
}

#[inline]
fn unpack_resolution(packed: u64) -> Resolution {
    Resolution::new((packed >> 32) as u32, (packed & 0xFFFF_FFFF) as u32)
}

/// 回调队列与消费线程共享的无锁配置代际门控。
pub(crate) struct WindowConfigGate {
    generation: AtomicU64,
    expected_dims: AtomicU64,
    updating: AtomicBool,
}

impl WindowConfigGate {
    /// 以初始期望采集分辨率创建代际 1 的门控。
    pub(crate) fn new(initial: Resolution) -> Self {
        Self {
            generation: AtomicU64::new(1),
            expected_dims: AtomicU64::new(pack_resolution(initial)),
            updating: AtomicBool::new(false),
        }
    }

    /// 读取当前 `(generation, expected_resolution, is_updating)` 快照。
    pub(crate) fn snapshot(&self) -> (u64, Resolution, bool) {
        let updating = self.updating.load(Ordering::Acquire);
        let gen = self.generation.load(Ordering::Acquire);
        let res = unpack_resolution(self.expected_dims.load(Ordering::Acquire));
        (gen, res, updating)
    }

    /// 进入配置切换过渡态：冻结旧帧放行、推进代际号并更新期望采集分辨率。
    pub(crate) fn begin_reconfigure(&self, next_capture_res: Resolution) -> u64 {
        self.updating.store(true, Ordering::Release);
        self.expected_dims
            .store(pack_resolution(next_capture_res), Ordering::Release);
        self.generation.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// 退出配置切换过渡态，允许与新代际/新分辨率严格匹配的回调帧通过。
    pub(crate) fn finish_reconfigure(&self) {
        self.updating.store(false, Ordering::Release);
    }

    /// 当前配置代际号。
    pub(crate) fn current_generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 单窗邮箱与事件
// ─────────────────────────────────────────────────────────────────────────────

/// 单窗视频帧载荷（携带回调采集时刻的配置代际号）。
pub(crate) struct WindowFramePayload<B = PixelBufferHandle> {
    /// 已 +1 retain 的像素缓冲。
    pub(crate) buffer: B,
    /// `CMSampleBuffer` PTS（微秒）。
    pub(crate) pts_us: u64,
    /// 回调入箱时通过校验的配置代际号。
    pub(crate) generation: u64,
}

/// 单窗控制事件（独立控制槽，绝不被新视频帧覆写）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WindowControlEvent {
    /// `SCFrameStatus::Suspended`（窗口最小化或会话挂起）。
    Suspended,
    /// `streamDidBecomeInactive:`（目标窗口已关闭或不可用）。
    StreamInactive,
    /// `streamDidBecomeActive:`（目标窗口恢复活跃）。
    StreamActive,
    /// `stream:didStopWithError:`（流停止，需区分窗口关闭/锁屏/权限撤销）。
    Stopped {
        /// `NSError` 可读描述。
        message: String,
    },
}

/// 窗口回调 → `WindowSckBackend::next_frame` 事件。
#[allow(clippy::large_enum_variant)]
pub(crate) enum WindowFrameEvent<B = PixelBufferHandle> {
    /// 校验通过的最新视频帧。
    Frame(WindowFramePayload<B>),
    /// 控制事件。
    Control(WindowControlEvent),
}

struct WindowMailboxInner<B> {
    control: Option<WindowControlEvent>,
    latest_frame: Option<WindowFramePayload<B>>,
}

/// 单窗「最新帧优先」单槽邮箱（控制事件与视频帧严格分槽，且支持 Resize 时一键清空残帧）。
pub(crate) struct WindowFrameMailbox<B = PixelBufferHandle>(
    Arc<(Mutex<WindowMailboxInner<B>>, Condvar)>,
);

impl<B> Clone for WindowFrameMailbox<B> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl<B> WindowFrameMailbox<B> {
    /// 创建空邮箱。
    pub(crate) fn new() -> Self {
        Self(Arc::new((
            Mutex::new(WindowMailboxInner {
                control: None,
                latest_frame: None,
            }),
            Condvar::new(),
        )))
    }

    /// 投递最新视频帧（锁外立即释放被覆盖旧帧，返回是否发生覆盖）。
    pub(crate) fn push_frame(&self, frame: WindowFramePayload<B>) -> bool {
        let (lock, cvar) = &*self.0;
        let displaced = {
            let mut inner = lock.lock().unwrap_or_else(|e| e.into_inner());
            inner.latest_frame.replace(frame)
        };
        let overwritten = displaced.is_some();
        cvar.notify_one();
        drop(displaced);
        overwritten
    }

    /// 投递控制事件（高优先级 `Stopped` 不会被低优先级 `Suspended`/`StreamActive` 降级）。
    pub(crate) fn push_control(&self, event: WindowControlEvent) {
        let (lock, cvar) = &*self.0;
        {
            let mut inner = lock.lock().unwrap_or_else(|e| e.into_inner());
            let should_write = !matches!(
                (&inner.control, &event),
                (
                    Some(WindowControlEvent::Stopped { .. }),
                    WindowControlEvent::Suspended | WindowControlEvent::StreamActive
                )
            );
            if should_write {
                inner.control = Some(event);
            }
        }
        cvar.notify_one();
    }

    /// 清空尚未消费的旧视频帧（用于 Resize 过渡期立刻丢弃旧尺寸残帧并归还 SCK IOSurface）。
    pub(crate) fn clear_pending_frame(&self) {
        let (lock, _) = &*self.0;
        let stale = {
            let mut inner = lock.lock().unwrap_or_else(|e| e.into_inner());
            inner.latest_frame.take()
        };
        drop(stale);
    }

    fn take_ready(inner: &mut WindowMailboxInner<B>) -> Option<WindowFrameEvent<B>> {
        if let Some(ctrl) = inner.control.take() {
            return Some(WindowFrameEvent::Control(ctrl));
        }
        inner.latest_frame.take().map(WindowFrameEvent::Frame)
    }

    /// 阻塞等待下一条事件（控制事件优先），超时返回 `None`。
    pub(crate) fn recv_timeout(&self, timeout: Duration) -> Option<WindowFrameEvent<B>> {
        let (lock, cvar) = &*self.0;
        let mut inner = lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ev) = Self::take_ready(&mut inner) {
            return Some(ev);
        }
        if timeout.is_zero() {
            return None;
        }
        let deadline = Instant::now().checked_add(timeout);
        loop {
            let (guard, timed_out) = match deadline {
                Some(dl) => {
                    let now = Instant::now();
                    if now >= dl {
                        return None;
                    }
                    let (g, res) = cvar
                        .wait_timeout(inner, dl - now)
                        .unwrap_or_else(|e| e.into_inner());
                    (g, res.timed_out())
                }
                None => (cvar.wait(inner).unwrap_or_else(|e| e.into_inner()), false),
            };
            inner = guard;
            if let Some(ev) = Self::take_ready(&mut inner) {
                return Some(ev);
            }
            if timed_out {
                return None;
            }
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 单窗 SCStreamOutput + SCStreamDelegate 回调类
// ─────────────────────────────────────────────────────────────────────────────

struct WindowHandlerIvars {
    mailbox: WindowFrameMailbox,
    gate: Arc<WindowConfigGate>,
    diag: Arc<rc_capture::CaptureDiagCounters>,
}

define_class!(
    // SAFETY:
    // - 超类 NSObject 无子类化要求且本类不实现 Drop；
    // - ivars 全部为线程安全 Send + Sync 容器（WindowFrameMailbox / Arc<WindowConfigGate> / Arc<CaptureDiagCounters>），
    //   在串行 sampleHandlerQueue 与 delegate 回调中安全访问。
    #[unsafe(super(NSObject))]
    #[name = "RcWindowSckStreamHandler"]
    #[ivars = WindowHandlerIvars]
    struct RcWindowSckStreamHandler;

    unsafe impl NSObjectProtocol for RcWindowSckStreamHandler {}

    unsafe impl SCStreamOutput for RcWindowSckStreamHandler {
        #[allow(non_snake_case)]
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        unsafe fn stream_didOutputSampleBuffer_ofType(
            &self,
            _stream: &SCStream,
            sample_buffer: &CMSampleBuffer,
            r#type: SCStreamOutputType,
        ) {
            if r#type != SCStreamOutputType::Screen {
                return;
            }
            let ivars = self.ivars();
            ivars.diag.callbacks_total.fetch_add(1, Ordering::Relaxed);
            let Some(status) =
                with_sample_attachment_dict(sample_buffer, frame_status_from_dict).flatten()
            else {
                ivars
                    .diag
                    .filtered_non_complete
                    .fetch_add(1, Ordering::Relaxed);
                return;
            };
            match status {
                SCFrameStatus::Complete => {}
                SCFrameStatus::Suspended => {
                    ivars
                        .diag
                        .filtered_non_complete
                        .fetch_add(1, Ordering::Relaxed);
                    ivars.mailbox.push_control(WindowControlEvent::Suspended);
                    return;
                }
                _ => {
                    ivars
                        .diag
                        .filtered_non_complete
                        .fetch_add(1, Ordering::Relaxed);
                    return;
                }
            }
            let (gen, expected_res, updating) = ivars.gate.snapshot();
            if updating {
                // `updateConfiguration` 过渡期直接静默丢弃残帧，绝不送入编码器（红队 M-P1-1）。
                return;
            }
            let Some(buffer) = image_buffer(sample_buffer) else {
                ivars
                    .diag
                    .filtered_non_complete
                    .fetch_add(1, Ordering::Relaxed);
                return;
            };
            let (buf_w, buf_h, _, _) = buffer.info();
            if !should_accept_window_frame(gen, gen, buf_w, buf_h, expected_res) {
                // 尺寸与当前配置代际期望不符的残余帧静默丢弃并立即释放 CVPixelBuffer。
                return;
            }
            let pts = pts_us(sample_buffer).unwrap_or_else(host_time_us);
            if ivars.mailbox.push_frame(WindowFramePayload {
                buffer,
                pts_us: pts,
                generation: gen,
            }) {
                ivars
                    .diag
                    .mailbox_overwrites
                    .fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    unsafe impl SCStreamDelegate for RcWindowSckStreamHandler {
        #[allow(non_snake_case)]
        #[unsafe(method(stream:didStopWithError:))]
        unsafe fn stream_didStopWithError(&self, _stream: &SCStream, error: &NSError) {
            let message = nserror_message(error);
            self.ivars()
                .mailbox
                .push_control(WindowControlEvent::Stopped { message });
        }

        #[allow(non_snake_case)]
        #[unsafe(method(streamDidBecomeInactive:))]
        unsafe fn streamDidBecomeInactive(&self, _stream: &SCStream) {
            self.ivars()
                .mailbox
                .push_control(WindowControlEvent::StreamInactive);
        }

        #[allow(non_snake_case)]
        #[unsafe(method(streamDidBecomeActive:))]
        unsafe fn streamDidBecomeActive(&self, _stream: &SCStream) {
            self.ivars()
                .mailbox
                .push_control(WindowControlEvent::StreamActive);
        }
    }
);

impl RcWindowSckStreamHandler {
    fn new(
        mailbox: WindowFrameMailbox,
        gate: Arc<WindowConfigGate>,
        diag: Arc<rc_capture::CaptureDiagCounters>,
    ) -> Retained<Self> {
        let this = Self::alloc().set_ivars(WindowHandlerIvars {
            mailbox,
            gate,
            diag,
        });
        // SAFETY: this 为刚 alloc 出的本类实例，调用 NSObject::init 完成初始化并移交 +1 所有权。
        unsafe { msg_send![super(this), init] }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 单窗建流、热更新配置与 SCScreenshotManager 首帧兜底
// ─────────────────────────────────────────────────────────────────────────────

/// 建流期查窗失败的分类。
pub(crate) enum WindowOpenError {
    /// 目标窗口在 CoreGraphics / SCK 中均已消失（对应不可恢复 `WindowClosed`）。
    Closed(String),
    /// 权限/系统瞬态错误（如锁屏、超时、SCK 报错）。
    Other(String),
}

/// 建流成功返回的单窗初始元数据。
pub(crate) struct OpenedWindowMeta {
    /// `SCContentFilter::pointPixelScale` 读出的窗口缩放倍数（`>= 1.0`）。
    pub point_pixel_scale: f32,
    /// 窗口逻辑原点坐标（全局点坐标）。
    pub origin: (f64, f64),
    /// 窗口逻辑尺寸（点）。
    pub logical_size: (f64, f64),
    /// 生效窗口层级。
    pub window_layer: i32,
    /// 单窗采集类别。
    pub kind: WindowCaptureKind,
    /// 初始采集输出分辨率（偶对齐 + 小弹窗 `>= 128×128`）。
    pub capture_resolution: Resolution,
}

/// 拥有单窗 `SCStream` 全套原生句柄（含 `filter` / `config`，支持热更新与首帧截图兜底）。
///
/// 字段声明顺序即 Drop 顺序：`stream` 先于 `_handler` 与 `_queue` 释放，保证回调期间 delegate 存活。
pub(crate) struct WindowStreamHandles {
    stream: Retained<SCStream>,
    filter: Retained<SCContentFilter>,
    config: Retained<SCStreamConfiguration>,
    _handler: Retained<RcWindowSckStreamHandler>,
    _queue: dispatch2::DispatchRetained<dispatch2::DispatchQueue>,
}

// SAFETY: 本结构体随 WindowSckBackend（CaptureBackend: Send）移交所有权并在单一 owning 线程独占访问；
// ObjC/CF 对象的 release 线程安全。
unsafe impl Send for WindowStreamHandles {}

impl Drop for WindowStreamHandles {
    fn drop(&mut self) {
        // SAFETY: 异步停流，completionHandler 传 None 合法。
        unsafe { self.stream.stopCaptureWithCompletionHandler(None) };
    }
}

impl WindowStreamHandles {
    /// 读取底层 `SCContentFilter::pointPixelScale` 当前实时缩放倍率（跨 1x/2x 屏拖动时自动更新）。
    pub(crate) fn current_point_pixel_scale(&self) -> f32 {
        read_filter_point_pixel_scale(&self.filter)
    }

    /// 动态更新采集分辨率；当 `reset_bgra_probe == true`（自定义弹窗 Resize）时同步复位
    /// `sourceRect = CGRect::ZERO`、`32BGRA` 与 `shouldBeOpaque = false` 以便重新分析透明阴影边界。
    pub(crate) fn update_dimensions_and_reset_probe(
        &self,
        res: Resolution,
        reset_bgra_probe: bool,
    ) -> Result<(), String> {
        // SAFETY: `self.config` 为本流独占的合法 `SCStreamConfiguration`，仅在 owning 线程修改。
        unsafe {
            self.config.setWidth(res.width as usize);
            self.config.setHeight(res.height as usize);
            if reset_bgra_probe {
                let has_source_rect: bool =
                    msg_send![&*self.config, respondsToSelector: sel!(setSourceRect:)];
                if has_source_rect {
                    self.config.setSourceRect(CGRect::ZERO);
                }
                self.config.setPixelFormat(kCVPixelFormatType_32BGRA);
                let has_opaque: bool =
                    msg_send![&*self.config, respondsToSelector: sel!(setShouldBeOpaque:)];
                if has_opaque {
                    self.config.setShouldBeOpaque(false);
                }
            }
        }
        self.apply_updated_configuration()
    }

    /// 自定义弹窗首帧分析完成后切换为 GPU 零拷贝 `'420v'` + BT.709 + `shouldBeOpaque = true`；
    /// 若携带 `gpu_crop = Some((content_inset, dst_res))` 且系统支持 `setSourceRect:`，同步开启
    /// GPU 源矩形裁剪并更新输出尺寸。返回 `Ok(true)` 表示切换生效，`Ok(false)` 表示无 `setSourceRect:`
    /// 需保留 CPU 裁剪池回退。
    pub(crate) fn switch_to_nv12_opaque(
        &self,
        gpu_crop: Option<(RectF, Resolution)>,
    ) -> Result<bool, String> {
        // SAFETY: 读取只读 getter 与 macOS 静态常量；所有可选选择器先用 `respondsToSelector:` 校验。
        let (prev_w, prev_h, prev_fmt, prev_opaque, prev_rect, has_source_rect, has_opaque) = unsafe {
            let has_sr: bool = msg_send![&*self.config, respondsToSelector: sel!(setSourceRect:)];
            let has_op: bool =
                msg_send![&*self.config, respondsToSelector: sel!(setShouldBeOpaque:)];
            let prev_rect = if has_sr {
                self.config.sourceRect()
            } else {
                CGRect::ZERO
            };
            let prev_op = if has_op {
                self.config.shouldBeOpaque()
            } else {
                false
            };
            (
                self.config.width(),
                self.config.height(),
                self.config.pixelFormat(),
                prev_op,
                prev_rect,
                has_sr,
                has_op,
            )
        };

        if let Some((inset, dst_res)) = gpu_crop {
            if !has_source_rect
                || !inset.x.is_finite()
                || !inset.y.is_finite()
                || !inset.width.is_finite()
                || !inset.height.is_finite()
                || inset.width <= 0.0
                || inset.height <= 0.0
            {
                return Ok(false);
            }
            let rect = CGRect::new(
                CGPoint::new(f64::from(inset.x.max(0.0)), f64::from(inset.y.max(0.0))),
                CGSize::new(f64::from(inset.width), f64::from(inset.height)),
            );
            // SAFETY: 已校验 `setSourceRect:` 与 `setShouldBeOpaque:` 选择器存在；常量为只读静态 CFString。
            unsafe {
                self.config.setSourceRect(rect);
                self.config.setWidth(dst_res.width as usize);
                self.config.setHeight(dst_res.height as usize);
                self.config.setPixelFormat(PIXEL_FORMAT_420V);
                self.config
                    .setColorMatrix(kCVImageBufferYCbCrMatrix_ITU_R_709_2);
                if has_opaque {
                    self.config.setShouldBeOpaque(true);
                }
            }
            match self.apply_updated_configuration() {
                Ok(()) => Ok(true),
                Err(err) => {
                    // 回滚配置确保 CPU 裁剪回退路径与 SCStream 实际配置严格一致。
                    // SAFETY: 恢复上方保存的合法旧配置。
                    unsafe {
                        self.config.setSourceRect(prev_rect);
                        self.config.setWidth(prev_w);
                        self.config.setHeight(prev_h);
                        self.config.setPixelFormat(prev_fmt);
                        if has_opaque {
                            self.config.setShouldBeOpaque(prev_opaque);
                        }
                    }
                    Err(err)
                }
            }
        } else {
            // SAFETY: 已校验可选选择器存在；`kCVImageBufferYCbCrMatrix_ITU_R_709_2` 为只读静态 CFString。
            unsafe {
                if has_source_rect {
                    self.config.setSourceRect(CGRect::ZERO);
                }
                self.config.setPixelFormat(PIXEL_FORMAT_420V);
                self.config
                    .setColorMatrix(kCVImageBufferYCbCrMatrix_ITU_R_709_2);
                if has_opaque {
                    self.config.setShouldBeOpaque(true);
                }
            }
            match self.apply_updated_configuration() {
                Ok(()) => Ok(true),
                Err(err) => {
                    // 回滚配置确保后续重试或回退路径与 SCStream 实际配置严格一致。
                    // SAFETY: 恢复上方保存的合法旧配置。
                    unsafe {
                        if has_source_rect {
                            self.config.setSourceRect(prev_rect);
                        }
                        self.config.setPixelFormat(prev_fmt);
                        if has_opaque {
                            self.config.setShouldBeOpaque(prev_opaque);
                        }
                    }
                    Err(err)
                }
            }
        }
    }

    fn apply_updated_configuration(&self) -> Result<(), String> {
        let (tx, rx) = std::sync::mpsc::channel();
        let block = block2::RcBlock::new(move |error: *mut NSError| {
            let msg = if error.is_null() {
                None
            } else {
                // SAFETY: 回调期间 error 有效，仅同步读取本地化描述。
                Some(nserror_message(unsafe { &*error }))
            };
            let _ = tx.send(msg);
        });
        // SAFETY: `self.stream` 与 `self.config` 有效，block 签名与 completionHandler 匹配。
        unsafe {
            self.stream
                .updateConfiguration_completionHandler(&self.config, Some(&block));
        }
        match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(None) => Ok(()),
            Ok(Some(msg)) => Err(format!("SCStream updateConfiguration 失败: {msg}")),
            Err(_) => Err("等待 SCStream updateConfiguration 完成超时".to_string()),
        }
    }

    /// 清洗 `SCScreenshotManager` 补拍帧的 PTS：
    /// - 过滤 `kCMTimeZero`（`Some(0)`）、过期（`>= 10ms`）与未来/异时钟域异常值；
    /// - 异常时统一回退至新鲜 `CMClockGetHostTimeClock` 微秒值，杜绝 `rc-sched` 22ms `Stale` 丢首帧。
    #[inline]
    pub(crate) fn sanitize_screenshot_pts_us(raw_pts: Option<u64>, now_host_us: u64) -> u64 {
        raw_pts
            .filter(|&p| p > 0 && now_host_us.abs_diff(p) < 10_000)
            .unwrap_or(now_host_us)
    }

    /// 通过 macOS 14+ `SCScreenshotManager` 补拍单张首帧（macOS 13 或失败时静默返回 `None`）。
    pub(crate) fn capture_screenshot_fallback(
        &self,
        timeout: Duration,
    ) -> Option<(PixelBufferHandle, u64)> {
        let cls = AnyClass::get(c"SCScreenshotManager")?;
        // SAFETY: 只读查询类是否响应 macOS 14+ 类方法选择器。
        let responds: bool = unsafe {
            msg_send![
                cls,
                respondsToSelector: sel!(captureSampleBufferWithFilter:configuration:completionHandler:)
            ]
        };
        if !responds {
            return None;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let block = block2::RcBlock::new(
            move |sample_buf: *mut CMSampleBuffer, error: *mut NSError| {
                let extracted = if !error.is_null() || sample_buf.is_null() {
                    None
                } else {
                    // SAFETY: 回调期间 sample_buf 有效且非空；image_buffer 内部 retain +1 返回拥有型句柄。
                    let sb = unsafe { &*sample_buf };
                    image_buffer(sb).map(|buf| {
                        let pts = Self::sanitize_screenshot_pts_us(pts_us(sb), host_time_us());
                        (buf, pts)
                    })
                };
                let _ = tx.send(extracted);
            },
        );
        // SAFETY: 已确认 SCScreenshotManager 类及方法存在，filter/config 有效，block 签名匹配。
        unsafe {
            SCScreenshotManager::captureSampleBufferWithFilter_configuration_completionHandler(
                &self.filter,
                &self.config,
                Some(&block),
            );
        }
        let wait = timeout.min(Duration::from_millis(500));
        rx.recv_timeout(wait).ok().flatten()
    }
}

fn create_window_callback_queue(
    window_id: u32,
    qos: WindowDispatchQos,
) -> dispatch2::DispatchRetained<dispatch2::DispatchQueue> {
    let attr = dispatch2::DispatchQueueAttr::with_autorelease_frequency(
        dispatch2::DispatchQueueAttr::SERIAL,
        dispatch2::DispatchAutoReleaseFrequency::WORK_ITEM,
    );
    let dispatch_qos = match qos {
        WindowDispatchQos::UserInteractive => dispatch2::DispatchQoS::UserInteractive,
        WindowDispatchQos::UserInitiated => dispatch2::DispatchQoS::UserInitiated,
    };
    let attr = dispatch2::DispatchQueueAttr::with_qos_class(Some(&attr), dispatch_qos, 0);
    let label = format!("rc.capture.window.{window_id}");
    dispatch2::DispatchQueue::new(&label, Some(&attr))
}

fn make_window_configuration(
    capture_res: Resolution,
    fps: u32,
    kind: WindowCaptureKind,
) -> Retained<SCStreamConfiguration> {
    // SAFETY: 无参标准构造。
    let config = unsafe { SCStreamConfiguration::new() };
    let use_bgra = kind.uses_bgra_alpha_probe();
    // SAFETY: 纯属性 setter；常量均为 CoreGraphics 静态只读 CFString。
    unsafe {
        config.setWidth(capture_res.width as usize);
        config.setHeight(capture_res.height as usize);
        config.setScalesToFit(true);
        config.setShowsCursor(false);
        config.setCapturesAudio(false);
        config.setQueueDepth(kind.queue_depth());
        if use_bgra {
            config.setPixelFormat(kCVPixelFormatType_32BGRA);
        } else {
            config.setPixelFormat(PIXEL_FORMAT_420V);
            if let Some(bt709) = raw::kCGDisplayStreamYCbCrMatrix_ITU_R_709_2 {
                config.setColorMatrix(bt709);
            }
        }
        if let Some(srgb) = cg_colorspace_raw::kCGColorSpaceSRGB {
            config.setColorSpaceName(srgb);
        }
    }

    let interval_us = minimum_frame_interval_us(fps);
    let min_interval = if interval_us == 0 {
        CMTime {
            epoch: 0,
            flags: CMTimeFlags::Valid,
            value: 0,
            timescale: 1,
        }
    } else {
        CMTime {
            epoch: 0,
            flags: CMTimeFlags::Valid,
            value: interval_us,
            timescale: 1_000_000,
        }
    };
    // SAFETY: 纯属性 setter。
    unsafe { config.setMinimumFrameInterval(min_interval) };

    // macOS 14.0+ / 14.2+ 窗口级属性全部按 `respondsToSelector:` 动态检测，兼容 macOS 13。
    // SAFETY: `config` 为刚构造的有效 `SCStreamConfiguration` 实例，每项 setter 均先通过 `respondsToSelector:` 校验。
    unsafe {
        let has_cap_res: bool =
            msg_send![&*config, respondsToSelector: sel!(setCaptureResolution:)];
        if has_cap_res {
            config.setCaptureResolution(SCCaptureResolutionType::Best);
        }
        let has_ignore_shadows: bool =
            msg_send![&*config, respondsToSelector: sel!(setIgnoreShadowsSingleWindow:)];
        if has_ignore_shadows {
            config.setIgnoreShadowsSingleWindow(true);
        }
        let has_ignore_clip: bool =
            msg_send![&*config, respondsToSelector: sel!(setIgnoreGlobalClipSingleWindow:)];
        if has_ignore_clip {
            config.setIgnoreGlobalClipSingleWindow(true);
        }
        let has_opaque: bool = msg_send![&*config, respondsToSelector: sel!(setShouldBeOpaque:)];
        if has_opaque {
            config.setShouldBeOpaque(kind.initial_should_be_opaque());
        }
        let has_privacy_alert: bool = msg_send![
            &*config,
            respondsToSelector: sel!(setPresenterOverlayPrivacyAlertSetting:)
        ];
        if has_privacy_alert {
            config.setPresenterOverlayPrivacyAlertSetting(SCPresenterOverlayAlertSetting::Never);
        }
        let has_child_windows: bool =
            msg_send![&*config, respondsToSelector: sel!(setIncludeChildWindows:)];
        if has_child_windows {
            config.setIncludeChildWindows(false);
        }
    }

    config
}

fn read_filter_point_pixel_scale(filter: &SCContentFilter) -> f32 {
    // SAFETY: `filter` 有效，调用前用 `respondsToSelector:` 校验 macOS 14+ `pointPixelScale`。
    let raw_scale = unsafe {
        let responds: bool = msg_send![filter, respondsToSelector: sel!(pointPixelScale)];
        if responds {
            filter.pointPixelScale()
        } else {
            1.0
        }
    };
    if raw_scale.is_finite() && raw_scale >= 1.0 {
        raw_scale
    } else {
        1.0
    }
}

/// 多窗连续建流共享 `SCShareableContent` 的短 TTL 缓存时长（400ms）。
pub(crate) const SHAREABLE_CONTENT_CACHE_TTL: Duration = Duration::from_millis(400);

/// 轻量短 TTL 缓存容器（用于多窗并发打开复用 `SCShareableContent`，避免重复 WindowServer IPC）。
///
/// 附带 `epoch` 写入代数守卫：若锁外 XPC 执行期间并发发生了 [`Self::invalidate`]，
/// 旧请求返回后经 [`Self::insert_if_epoch`] 拒绝脏回写，防止把迁窗前的旧 1× 快照写回污染 400ms 缓存。
pub(crate) struct ShareableContentCache<T> {
    ttl: Duration,
    epoch: u64,
    entry: Option<(T, Instant)>,
}

impl<T: Clone> ShareableContentCache<T> {
    pub(crate) fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            epoch: 0,
            entry: None,
        }
    }

    pub(crate) fn epoch(&self) -> u64 {
        self.epoch
    }

    pub(crate) fn get_if_fresh(&self, now: Instant) -> Option<T> {
        let (ref val, fetched_at) = self.entry.as_ref()?;
        if now.saturating_duration_since(*fetched_at) < self.ttl {
            Some(val.clone())
        } else {
            None
        }
    }

    #[cfg(test)]
    pub(crate) fn insert(&mut self, value: T, now: Instant) {
        self.entry = Some((value, now));
    }

    /// 仅当当前代数仍等于请求发起前的 `expected_epoch` 时才落盘缓存，防并发 `invalidate()` 后脏回写。
    pub(crate) fn insert_if_epoch(&mut self, expected_epoch: u64, value: T, now: Instant) -> bool {
        if self.epoch == expected_epoch {
            self.entry = Some((value, now));
            true
        } else {
            false
        }
    }

    pub(crate) fn invalidate(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        self.entry = None;
    }

    /// 获取未过期缓存或在未命中 / `force_refresh == true` 时调用 `fetch` 刷新。
    /// 返回 `(value, from_cache)`。
    #[cfg(test)]
    pub(crate) fn get_or_fetch_at<E>(
        &mut self,
        now: Instant,
        force_refresh: bool,
        fetch: impl FnOnce() -> Result<T, E>,
    ) -> Result<(T, bool), E> {
        if !force_refresh {
            if let Some(val) = self.get_if_fresh(now) {
                return Ok((val, true));
            }
        }
        let fresh = fetch()?;
        self.insert(fresh.clone(), now);
        Ok((fresh, false))
    }
}

#[derive(Clone)]
struct SendShareableContent(Retained<SCShareableContent>);

// SAFETY: `SCShareableContent` 是不可变的 ScreenCaptureKit 快照对象，其 `retain`/`release`
// 与只读 `windows()`/`displays()` 属性读取均线程安全，由外部 `Mutex` 串行化缓存访问。
unsafe impl Send for SendShareableContent {}

static SHAREABLE_CONTENT_CACHE: OnceLock<Mutex<ShareableContentCache<SendShareableContent>>> =
    OnceLock::new();

fn shareable_content_cache_lock() -> &'static Mutex<ShareableContentCache<SendShareableContent>> {
    SHAREABLE_CONTENT_CACHE
        .get_or_init(|| Mutex::new(ShareableContentCache::new(SHAREABLE_CONTENT_CACHE_TTL)))
}

/// 立即清空单窗建流复用的 400ms `SCShareableContent` 缓存（窗口跨物理屏/虚拟屏迁移后必调，防止命中旧 1× 快照）。
pub(crate) fn invalidate_shareable_content_cache() {
    if let Some(cache) = SHAREABLE_CONTENT_CACHE.get() {
        cache.lock().unwrap_or_else(|e| e.into_inner()).invalidate();
    }
}

fn fetch_shareable_content_cached(
    timeout: Duration,
    force_refresh: bool,
) -> Result<(Retained<SCShareableContent>, bool), String> {
    let cache = shareable_content_cache_lock();
    let epoch_before = {
        let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        if !force_refresh {
            if let Some(val) = guard.get_if_fresh(Instant::now()) {
                return Ok((val.0, true));
            }
        }
        guard.epoch()
    };
    // 锁外执行同步等待的 SCShareableContent IPC，避免阻塞同进程其余窗口建流线程；
    // 回写前校验 `epoch_before`，若期间并发发生了 `invalidate_shareable_content_cache()` 则丢弃脏回写。
    let fresh = fetch_shareable_content(timeout)?;
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    let _ = guard.insert_if_epoch(
        epoch_before,
        SendShareableContent(fresh.clone()),
        Instant::now(),
    );
    Ok((fresh, false))
}

fn find_sc_window(content: &SCShareableContent, window_id: u32) -> Option<Retained<SCWindow>> {
    // SAFETY: `windows` 为只读属性 getter；`windowID` 为纯 getter。
    unsafe { content.windows() }
        .to_vec()
        .into_iter()
        .find(|w| unsafe { w.windowID() } == window_id)
}

/// 构建并启动单应用窗口 `SCStream`。
///
/// 严格先建 `SCContentFilter::initWithDesktopIndependentWindow(&sc_window)` 再读
/// `filter.pointPixelScale` 推导 1x/2x 实际采集像素分辨率。
#[allow(clippy::too_many_arguments)]
pub(crate) fn open_window_stream(
    window_id: u32,
    target_fps: u32,
    max_long_edge: u32,
    cfg_is_floating_popover: bool,
    cfg_window_layer: i32,
    is_focused: bool,
    force_refresh: bool,
    diag: Arc<rc_capture::CaptureDiagCounters>,
) -> Result<
    (
        WindowStreamHandles,
        WindowFrameMailbox,
        Arc<WindowConfigGate>,
        OpenedWindowMeta,
    ),
    WindowOpenError,
> {
    let (content, from_cache) =
        fetch_shareable_content_cached(Duration::from_secs(3), force_refresh).map_err(|msg| {
            if query_cg_window_info(window_id).is_none() {
                WindowOpenError::Closed(format!("窗口 {window_id} 已关闭且枚举失败: {msg}"))
            } else {
                WindowOpenError::Other(msg)
            }
        })?;
    let mut sc_window = find_sc_window(&content, window_id);
    if sc_window.is_none() && from_cache {
        // 新弹出的窗口可能晚于 400ms 缓存快照出现：命中缓存未查到时强制刷新一次避免误判缺失。
        if let Ok((fresh_content, _)) = fetch_shareable_content_cached(Duration::from_secs(3), true)
        {
            sc_window = find_sc_window(&fresh_content, window_id);
        }
    }

    let Some(sc_window) = sc_window else {
        if query_cg_window_info(window_id).is_none() {
            return Err(WindowOpenError::Closed(format!(
                "目标窗口 {window_id} 不存在或已关闭"
            )));
        }
        return Err(WindowOpenError::Other(format!(
            "SCShareableContent 暂未发现窗口 {window_id}"
        )));
    };

    // 先确保 CoreGraphics WindowServer CGS 连接已初始化，避免 headless/CLI 进程触发 `CGS_REQUIRE_INIT` 中止。
    let _ = super::main_display_id();
    // 先建 desktopIndependentWindow filter，再读 pointPixelScale（适配 1x 外接屏与 2x Retina 屏）。
    // SAFETY: 标准 `alloc` + `initWithDesktopIndependentWindow:` 构造，`sc_window` 有效。
    let filter = unsafe {
        let allocated = SCContentFilter::alloc();
        SCContentFilter::initWithDesktopIndependentWindow(allocated, &sc_window)
    };
    let point_pixel_scale = read_filter_point_pixel_scale(&filter);

    // SAFETY: `frame` 与 `windowLayer` 为纯只读属性 getter。
    let (frame_rect, sc_layer) = unsafe { (sc_window.frame(), sc_window.windowLayer() as i32) };
    let effective_layer =
        crate::window_sck::shadow_crop::resolve_effective_window_layer(sc_layer, cfg_window_layer);
    let kind = crate::window_sck::shadow_crop::classify_window_capture_kind(
        cfg_is_floating_popover,
        effective_layer,
    );
    let logical_w = frame_rect.size.width.max(2.0);
    let logical_h = frame_rect.size.height.max(2.0);
    let capture_res = crate::window_sck::shadow_crop::compute_window_encode_resolution(
        logical_w,
        logical_h,
        point_pixel_scale,
        max_long_edge,
        kind.is_floating_popover(),
    );

    let config = make_window_configuration(capture_res, target_fps, kind);
    let mailbox = WindowFrameMailbox::new();
    let gate = Arc::new(WindowConfigGate::new(capture_res));
    let handler = RcWindowSckStreamHandler::new(mailbox.clone(), Arc::clone(&gate), diag);

    // SAFETY: `filter`/`config` 有效；`delegate` 为 unretained，由 `WindowStreamHandles` 持有强引用且晚于 `stream` 释放。
    let stream = unsafe {
        let allocated = SCStream::alloc();
        SCStream::initWithFilter_configuration_delegate(
            allocated,
            &filter,
            &config,
            Some(ProtocolObject::from_ref(&*handler)),
        )
    };

    let qos = crate::window_sck::shadow_crop::select_window_dispatch_qos(
        kind.is_floating_popover(),
        is_focused,
    );
    let queue = create_window_callback_queue(window_id, qos);
    // SAFETY: `handler` 实现 `SCStreamOutput`，`queue` 为我们创建的串行队列。
    unsafe {
        stream
            .addStreamOutput_type_sampleHandlerQueue_error(
                ProtocolObject::from_ref(&*handler),
                SCStreamOutputType::Screen,
                Some(&queue),
            )
            .map_err(|e| WindowOpenError::Other(nserror_message(&e)))?;
    }

    let (start_tx, start_rx) = std::sync::mpsc::channel();
    let start_block = block2::RcBlock::new(move |error: *mut NSError| {
        let msg = if error.is_null() {
            None
        } else {
            // SAFETY: 完成回调保证 error 在回调期间有效，仅做同步读取。
            Some(nserror_message(unsafe { &*error }))
        };
        let _ = start_tx.send(msg);
    });
    // SAFETY: block 签名与 `startCaptureWithCompletionHandler:` 匹配。
    unsafe { stream.startCaptureWithCompletionHandler(Some(&start_block)) };
    match start_rx.recv_timeout(Duration::from_secs(5)) {
        Ok(None) => {}
        Ok(Some(msg)) => {
            if query_cg_window_info(window_id).is_none() {
                return Err(WindowOpenError::Closed(format!(
                    "窗口 {window_id} 启动采集前已关闭: {msg}"
                )));
            }
            return Err(WindowOpenError::Other(format!(
                "单窗 startCapture 失败: {msg}"
            )));
        }
        Err(_) => {
            // SAFETY: 启动超时后显式请求停止采集，防止悬空 SCStream 残留在窗口服务（P2-11）。
            unsafe { stream.stopCaptureWithCompletionHandler(None) };
            return Err(WindowOpenError::Other(
                "等待单窗 startCapture 完成回调超时".to_string(),
            ));
        }
    }

    let handles = WindowStreamHandles {
        stream,
        filter,
        config,
        _handler: handler,
        _queue: queue,
    };
    let meta = OpenedWindowMeta {
        point_pixel_scale,
        origin: (frame_rect.origin.x, frame_rect.origin.y),
        logical_size: (logical_w, logical_h),
        window_layer: effective_layer,
        kind,
        capture_resolution: capture_res,
    };
    Ok((handles, mailbox, gate, meta))
}
