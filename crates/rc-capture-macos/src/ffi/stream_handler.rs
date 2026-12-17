//! ScreenCaptureKit 帧回调委托（`RcSckStreamHandler`）、最新帧优先单槽邮箱与 `CMSampleBuffer` 提取。

use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use objc2::rc::Retained;
use objc2::{define_class, msg_send, AnyThread, DefinedClass};
use objc2_core_foundation::{CFDictionary, CFNumber, CFType};
use objc2_core_media::{CMClock, CMSampleBuffer, CMTime, CMTimeFlags};
use objc2_foundation::{NSError, NSObject, NSObjectProtocol};
use objc2_screen_capture_kit::{
    SCFrameStatus, SCStream, SCStreamDelegate, SCStreamFrameInfoStatus, SCStreamOutput,
    SCStreamOutputType,
};

use rc_types::Resolution;

#[cfg(feature = "bench-metrics")]
use super::dirty_rects::{bench_debug_enabled, log_dirty_rects_debug};
use super::dirty_rects::{
    compute_dirty_info, dirty_rect_stats_from_dict, merge_dirty_rects, DirtyRectBuf,
};
use super::PixelBufferHandle;

// ─────────────────────────────────────────────────────────────────────────────
// 最新帧优先单槽邮箱、事件与负载
// ─────────────────────────────────────────────────────────────────────────────

/// 单帧视频载荷。
///
/// 泛型参数 `B` 默认为 [`PixelBufferHandle`]，仅在纯 Rust 单测中替换为轻量桩类型，
/// 用来验证「丢旧保新」与旧帧立刻 Drop 归还缓冲池的语义。
pub(crate) struct FramePayload<B = PixelBufferHandle> {
    /// 已 +1 retain 的像素缓冲，Drop 时立即归还 SCK IOSurface 池。
    pub(crate) buffer: B,
    /// CMSampleBuffer 的 presentation timestamp，微秒（契约 C2 的原始来源）。
    pub(crate) pts_us: u64,
    /// 本帧 `SCStreamFrameInfoDirtyRects` 累计脏区面积占比（`0.0..=1.0`，无法解析时为 `None` 按全帧处理）。
    pub(crate) dirty_ratio: Option<f32>,
    /// 本帧经坐标映射与边界裁剪后的真实脏区列表（上限 [`super::dirty_rects::MAX_DIRTY_RECTS`]，超限时收敛为精确包围盒；
    /// 缺失或存在无法解析元素时为 `None`，供上层保守按全帧失效处理）。
    pub(crate) dirty_rects: Option<DirtyRectBuf>,
    /// 帧回调入口采样时刻（微秒，与 PTS 同域；仅 `bench-metrics` 启用）。
    #[cfg(feature = "bench-metrics")]
    pub(crate) callback_us: u64,
}

/// 控制事件（与最新视频帧分槽保存，绝不被新视频帧覆写）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ControlEvent {
    /// SCFrameStatus == Suspended（锁屏 / 会话挂起）。
    Suspended,
    /// `stream:didStopWithError:`（权限被撤销等，M10）。绝不 panic，只上报。
    Stopped {
        /// NSError 的可读描述。
        message: String,
    },
}

/// 帧回调 → `next_frame` 的事件。
#[allow(clippy::large_enum_variant)]
pub(crate) enum FrameEvent<B = PixelBufferHandle> {
    /// 一帧最新内容：retain 过的 CVPixelBuffer + 内容变化时刻（PTS，微秒）。
    Frame(FramePayload<B>),
    /// SCFrameStatus == Suspended（锁屏 / 会话挂起）。
    Suspended,
    /// `stream:didStopWithError:`（权限被撤销等，M10）。绝不 panic，只上报。
    Stopped {
        /// NSError 的可读描述。
        message: String,
    },
}

/// [`FrameMailbox`] 的内部双槽状态：控制事件槽与最新视频帧槽完全分离。
struct MailboxInner<B> {
    control: Option<ControlEvent>,
    latest_frame: Option<FramePayload<B>>,
    #[cfg(feature = "bench-metrics")]
    overwrites: u64,
}

/// 线程安全的「最新帧优先单槽邮箱」。
///
/// 替代 FIFO `sync_channel`：
/// - 消费端短暂滞后时，新帧直接覆写 `latest_frame` 并在锁外立刻 Drop 被覆盖的旧
///   `PixelBufferHandle`（即刻 `CFRelease` 归还 SCK IOSurface 池），避免旧帧排队
///   导致的采集交接延迟上升；
/// - 控制事件（`Suspended` / `Stopped`）存入独立控制槽，优先级高于视频帧，绝不被
///   新到达的视频帧覆写；
/// - 双槽均空时消费端通过 `Condvar::wait_timeout` 零自旋等待。
pub(crate) struct FrameMailbox<B = PixelBufferHandle>(Arc<(Mutex<MailboxInner<B>>, Condvar)>);

impl<B> Clone for FrameMailbox<B> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl<B> FrameMailbox<B> {
    /// 创建空邮箱。
    pub(crate) fn new() -> Self {
        Self(Arc::new((
            Mutex::new(MailboxInner {
                control: None,
                latest_frame: None,
                #[cfg(feature = "bench-metrics")]
                overwrites: 0,
            }),
            Condvar::new(),
        )))
    }

    /// 投递最新视频帧：合并被覆写旧帧的脏区占比（防止大场景切换帧被后续微小闪烁帧覆盖导致漏升码率）
    /// 与真实脏区坐标列表（防止首帧局部变化被覆盖丢失），随后直接覆写 `latest_frame`、
    /// 在锁外立即 Drop 旧帧并唤醒等待者。返回 `true` 表示覆盖了尚未被消费的旧帧。
    pub(crate) fn push_frame(&self, mut frame: FramePayload<B>) -> bool {
        let (lock, cvar) = &*self.0;
        let displaced = {
            let mut inner = lock.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(prev) = inner.latest_frame.as_mut() {
                frame.dirty_ratio = match (prev.dirty_ratio, frame.dirty_ratio) {
                    (Some(a), Some(b)) => Some((a + b).min(1.0)),
                    _ => None,
                };
                frame.dirty_rects = merge_dirty_rects(prev.dirty_rects.take(), frame.dirty_rects);
            }
            let old = inner.latest_frame.replace(frame);
            #[cfg(feature = "bench-metrics")]
            if old.is_some() {
                inner.overwrites = inner.overwrites.saturating_add(1);
            }
            old
        };
        let overwritten = displaced.is_some();
        // 在锁外唤醒消费者并立即释放被覆盖的旧帧，避免唤醒后立即在互斥锁上碰撞，
        // 同时第一时间归还 SCK IOSurface 池。
        cvar.notify_one();
        drop(displaced);
        overwritten
    }

    /// 已被新帧覆写丢弃的旧帧累计次数（仅 `bench-metrics` 启用）。
    #[cfg(feature = "bench-metrics")]
    pub(crate) fn overwrites(&self) -> u64 {
        let (lock, _) = &*self.0;
        lock.lock().unwrap_or_else(|e| e.into_inner()).overwrites
    }

    /// 投递控制事件（`Suspended` / `Stopped`）：写入独立控制槽，绝不被新视频帧覆写，并在锁外唤醒等待者。
    ///
    /// 若控制槽已有更致命的 `Stopped`，不会被后续 `Suspended` 降级。
    pub(crate) fn push_control(&self, event: ControlEvent) {
        let (lock, cvar) = &*self.0;
        {
            let mut inner = lock.lock().unwrap_or_else(|e| e.into_inner());
            let should_write = !matches!(
                (&inner.control, &event),
                (Some(ControlEvent::Stopped { .. }), ControlEvent::Suspended)
            );
            if should_write {
                inner.control = Some(event);
            }
        }
        cvar.notify_one();
    }

    /// 取出下一条就绪事件：有控制事件优先返回控制事件，否则 `take()` 最新视频帧。
    fn take_ready(inner: &mut MailboxInner<B>) -> Option<FrameEvent<B>> {
        if let Some(ctrl) = inner.control.take() {
            return Some(match ctrl {
                ControlEvent::Suspended => FrameEvent::Suspended,
                ControlEvent::Stopped { message } => FrameEvent::Stopped { message },
            });
        }
        inner.latest_frame.take().map(FrameEvent::Frame)
    }

    /// 等待下一条事件（控制事件优先，否则取最新视频帧）；超时返回 `None`。
    pub(crate) fn recv_timeout(&self, timeout: Duration) -> Option<FrameEvent<B>> {
        let (lock, cvar) = &*self.0;
        let mut inner = lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(event) = Self::take_ready(&mut inner) {
            return Some(event);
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
            if let Some(event) = Self::take_ready(&mut inner) {
                return Some(event);
            }
            if timed_out {
                return None;
            }
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// CMSampleBuffer 提取（帧回调里的轻量路径）
// ─────────────────────────────────────────────────────────────────────────────

/// 读取 `CMSampleBuffer` 第 0 个样本附件字典并执行只读提取。
///
/// 在 ScreenCaptureKit 中，`SCStreamFrameInfoStatus` / `SCStreamFrameInfoDirtyRects`
/// 等均存放在 `CMSampleBufferGetSampleAttachmentsArray(sb, false)` 返回数组的第 0 个
/// `CFDictionary` 里，而不是 sample buffer 顶层附件。
pub(super) fn with_sample_attachment_dict<T>(
    sb: &CMSampleBuffer,
    f: impl FnOnce(&CFDictionary) -> T,
) -> Option<T> {
    // SAFETY: sb 是有效的 CMSampleBuffer；create_if_necessary = false 只查询
    // 已有附件数组而不修改 sample buffer，返回值已被绑定层 retain。
    let attachments = unsafe { sb.sample_attachments_array(false) }?;
    if attachments.count() <= 0 {
        return None;
    }
    // SAFETY: 已确认 count > 0，索引 0 合法；取出的指针在 attachments 存活期内有效。
    let raw_dict = unsafe { attachments.value_at_index(0) };
    let dict_ptr = NonNull::new(raw_dict.cast_mut())?;
    // SAFETY: sample attachments array 的非空元素为 CFType 对象，存活期受
    // attachments 保护；随后 downcast_ref 通过 CFGetTypeID 在运行时校验其为 CFDictionary。
    let dict: &CFDictionary = unsafe { dict_ptr.cast::<CFType>().as_ref() }.downcast_ref()?;
    Some(f(dict))
}

/// 从样本附件字典读取帧状态（`SCStreamFrameInfoStatus`）。
pub(super) fn frame_status_from_dict(dict: &CFDictionary) -> Option<SCFrameStatus> {
    // SAFETY: SCStreamFrameInfoStatus 是 ScreenCaptureKit 导出的 &'static NSString，
    // NSString 与 CFString toll-free bridged，指针可直接作为 CFDictionary 的键。
    let key: *const c_void = unsafe { std::ptr::addr_of!(*SCStreamFrameInfoStatus) }.cast();
    // SAFETY: dict 是有效的 CFDictionary，key 为有效的 CFString/NSString 键；
    // 返回值由 dict 持有，在 attachments 存活期内有效。
    let raw_value = unsafe { dict.value(key) };
    let value_ptr = NonNull::new(raw_value.cast_mut())?;
    // SAFETY: 字典内非空附件值是 CFType 对象，存活期受 dict 保护；
    // 随后 downcast_ref 通过 CFGetTypeID 在运行时校验其为 CFNumber。
    let number: &CFNumber = unsafe { value_ptr.cast::<CFType>().as_ref() }.downcast_ref()?;

    // SCFrameStatus 的底层就是 NSInteger 枚举值（Complete=0, Idle=1, Blank=2,
    // Suspended=3, Started=4, Stopped=5）。
    let status = number.as_isize()?;
    Some(SCFrameStatus(status))
}

/// 读取 SCK 附加在 sample buffer 上的帧状态（`SCStreamFrameInfoStatus`）。
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn frame_status(sb: &CMSampleBuffer) -> Option<SCFrameStatus> {
    with_sample_attachment_dict(sb, frame_status_from_dict).flatten()
}

/// `CMTime` 换算成微秒。无效时间（flags 无 Valid 或 timescale 为 0）返回 None。
fn cmtime_to_us(t: CMTime) -> Option<u64> {
    if !t.flags.contains(CMTimeFlags::Valid) || t.timescale == 0 {
        return None;
    }
    // i128 中间量避免 value * 1e6 溢出（mach 时间戳的 value 可以很大）。
    let us = (t.value as i128) * 1_000_000 / (t.timescale as i128);
    u64::try_from(us).ok()
}

/// PTS 换算成微秒。无效时间（flags 无 Valid 或 timescale 为 0）返回 None。
pub(super) fn pts_us(sb: &CMSampleBuffer) -> Option<u64> {
    // SAFETY: 纯 getter，无副作用。
    cmtime_to_us(unsafe { sb.presentation_time_stamp() })
}

/// 读取 `CMClockGetHostTimeClock()` 当前时刻（微秒），与 ScreenCaptureKit
/// `CMSampleBuffer` 的 PTS 处于**完全相同的单调时钟域**。
pub(crate) fn host_time_us() -> u64 {
    // SAFETY: CMClockGetHostTimeClock 返回系统全局单调主机时钟；time() 为纯只读查询。
    let t = unsafe {
        let clock = CMClock::host_time_clock();
        clock.time()
    };
    cmtime_to_us(t).unwrap_or(0)
}

/// 计算传给 `SCStreamConfiguration::setMinimumFrameInterval` 的帧间隔（微秒）。
///
/// - `fps >= 120`：返回 `0`（由调用方映射为 `kCMTimeZero`），直接放行显示器原生高刷 VSync 节拍；
///   真机实测若设为 `8_333µs`（120Hz 零容差），ProMotion 提前到达的 VSync 会被 SCK 丢弃，
///   导致 `S3-motion-120` 掉至 `91.7fps`（`skipped=323`, `hitch=91.7ms/s`）；
/// - `fps < 120`：取标称间隔的 90%（`900_000 / fps`）：
///   - 60fps → `15_000µs`（严格落在 120Hz `8.33ms` / 80Hz `12.5ms` 与 60Hz `16.67ms` 之间，
///     既挡掉 ProMotion 8.33ms/12.5ms 倍频/微扰帧，又保留 `1.67ms` 抖动容差，实测 `S2` 锁定 ~61fps）；
///   - 30fps → `30_000µs`（保留 `3.33ms` 抖动容差）。
pub(crate) fn minimum_frame_interval_us(fps: u32) -> i64 {
    if fps >= 120 {
        return 0;
    }
    let fps = i64::from(fps.max(1));
    (900_000 / fps).max(1)
}

/// 取出 sample buffer 里的像素缓冲（retain +1，交给 [`PixelBufferHandle`]）。
pub(super) fn image_buffer(sb: &CMSampleBuffer) -> Option<PixelBufferHandle> {
    // SAFETY: 纯 getter；返回的 CVImageBuffer 已被绑定层 retain。
    let buffer = unsafe { sb.image_buffer() }?;
    Some(PixelBufferHandle(buffer))
}

/// NSError → 可读字符串。
pub(super) fn nserror_message(err: &NSError) -> String {
    // localizedDescription 在绑定层是安全方法（纯属性 getter）。
    // NSString 实现了 Display，to_string() 是安全方法。
    err.localizedDescription().to_string()
}

// ─────────────────────────────────────────────────────────────────────────────
// 帧回调类：实现 SCStreamOutput（帧）+ SCStreamDelegate（M10 错误停止）
// ─────────────────────────────────────────────────────────────────────────────

// 回调侧不做 PTS 节拍过滤。
//
// 曾按「距上一放行帧 ≥ 标称间隔 87.5%」过滤 ProMotion 中间拍，真机实测
// 反而把采集打到 48fps：SCK 在 60fps 内容下的实际到达节拍是 8.33/16.67ms
// **交替**，两个 8.33ms 连拍后再来一帧时，距上一放行帧已累计 25ms 的
// 「假间隔」——过滤器把它当 60Hz 双拍放行，节拍被拉长到 25ms 周期。
// 多余供给（~70fps）交给调度器的预算门（R1 丢到达帧）在真机全链里
// 实测更优：0 预算丢帧时 displayed 72fps、P50 14.3ms，双达标。
// （过滤函数 `should_emit_pts` / `callback_min_spacing_us` 已删除；
// 如需重加，必须先修交替拍累计间隔的判定基准。）

pub(super) struct HandlerIvars {
    mailbox: FrameMailbox,
    output_res: Resolution,
    backing_res: Resolution,
    diag: Arc<rc_capture::CaptureDiagCounters>,
}

define_class!(
    // SAFETY:
    // - 超类 NSObject 没有子类化要求。
    // - 本类不实现 Drop。
    // - ivars（FrameMailbox 与不可变分辨率）只在构造线程写入，在 SCStream 的串行 sample handler
    //   queue 与 delegate queue 上通过内部 Mutex + Condvar 并发访问；
    //   FrameMailbox 本身是 Send + Sync。
    #[unsafe(super(NSObject))]
    #[name = "RcSckStreamHandler"]
    #[ivars = HandlerIvars]
    pub(super) struct RcSckStreamHandler;

    unsafe impl NSObjectProtocol for RcSckStreamHandler {}

    unsafe impl SCStreamOutput for RcSckStreamHandler {
        // 方法名必须与协议声明的选择器部分一致（non_snake_case 是刻意的）。
        #[allow(non_snake_case)]
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        unsafe fn stream_didOutputSampleBuffer_ofType(
            &self,
            _stream: &SCStream,
            sample_buffer: &CMSampleBuffer,
            r#type: SCStreamOutputType,
        ) {
            // 坑 6：本回调运行在 SCStream 的独立串行 dispatch queue 上。
            // 只做指针/整数级提取并投递单槽邮箱，绝不做重活。
            if r#type != SCStreamOutputType::Screen {
                return;
            }
            let ivars = self.ivars();
            ivars
                .diag
                .callbacks_total
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let Some((status, dirty_stats)) = with_sample_attachment_dict(sample_buffer, |dict| {
                let status = frame_status_from_dict(dict)?;
                let stats = match status {
                    SCFrameStatus::Complete => {
                        let s = dirty_rect_stats_from_dict(dict);
                        #[cfg(feature = "bench-metrics")]
                        if bench_debug_enabled() {
                            log_dirty_rects_debug(s.as_ref(), ivars.output_res, ivars.backing_res);
                        }
                        s
                    }
                    _ => None,
                };
                Some((status, stats))
            })
            .flatten() else {
                ivars
                    .diag
                    .filtered_non_complete
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                return;
            };
            match status {
                SCFrameStatus::Complete => {
                    if dirty_stats.is_some_and(|s| !s.has_change) {
                        // SCStreamFrameInfoDirtyRects 存在且为空 / 零面积：
                        // 静屏微扰动，不接触像素直接按 Idle 跳过（契约 C1）。
                        ivars
                            .diag
                            .filtered_empty_dirty
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        return;
                    }
                }
                SCFrameStatus::Suspended => {
                    // 锁屏/挂起：上报 SessionLocked 语义，入独立控制槽，由上层决定重建。
                    ivars
                        .diag
                        .filtered_non_complete
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    ivars.mailbox.push_control(ControlEvent::Suspended);
                    return;
                }
                // Idle/Blank/Started/Stopped：没有新内容 —— 不产帧（契约 C1，
                // 静止画面下采集侧 CPU 占用必须接近 0）。
                _ => {
                    ivars
                        .diag
                        .filtered_non_complete
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    return;
                }
            }
            let pts = pts_us(sample_buffer).unwrap_or(0);
            #[cfg(feature = "bench-metrics")]
            let callback_us = host_time_us();
            let Some(buffer) = image_buffer(sample_buffer) else {
                ivars
                    .diag
                    .filtered_non_complete
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                return;
            };
            let (dirty_ratio, dirty_rects) =
                compute_dirty_info(dirty_stats, ivars.output_res, ivars.backing_res);
            // 最新帧优先：直接覆写单槽，被覆盖的旧 CVPixelBuffer 立刻 Drop 归还 SCK 池，
            // 绝不阻塞回调队列。
            if ivars.mailbox.push_frame(FramePayload {
                buffer,
                pts_us: pts,
                dirty_ratio,
                dirty_rects,
                #[cfg(feature = "bench-metrics")]
                callback_us,
            }) {
                ivars
                    .diag
                    .mailbox_overwrites
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        }
    }

    unsafe impl SCStreamDelegate for RcSckStreamHandler {
        #[allow(non_snake_case)]
        #[unsafe(method(stream:didStopWithError:))]
        unsafe fn stream_didStopWithError(&self, _stream: &SCStream, error: &NSError) {
            // M10：权限被撤销等致命停止在这里上报（AccessLost 语义），
            // 绝不 panic —— 回调线程 panic 会直接杀掉进程。
            let message = nserror_message(error);
            self.ivars()
                .mailbox
                .push_control(ControlEvent::Stopped { message });
        }
    }
);

// 构造方法放在 define_class! 之外：纯 Rust 辅助函数，不暴露给 ObjC。
impl RcSckStreamHandler {
    pub(super) fn new(
        mailbox: FrameMailbox,
        output_res: Resolution,
        backing_res: Resolution,
        diag: Arc<rc_capture::CaptureDiagCounters>,
    ) -> Retained<Self> {
        let this = Self::alloc().set_ivars(HandlerIvars {
            mailbox,
            output_res,
            backing_res,
            diag,
        });
        // SAFETY: this 是 alloc 出来的本类实例，调用超类 init 完成 NSObject
        // 初始化并移交所有权（返回 +1 的 Retained）。
        unsafe { msg_send![super(this), init] }
    }
}
