//! ScreenCaptureKit / 系统权限的 FFI 边界。
//!
//! 本 crate 的**全部 `unsafe` 都集中在这个模块**：
//! - 权限相关的 C 函数（`CGPreflightScreenCaptureAccess` 等）在这里声明与包装；
//! - ScreenCaptureKit 的 ObjC 调用链（`SCShareableContent` 枚举 → `SCContentFilter`
//!   → `SCStream` 构建与启动）在这里完成；
//! - 帧回调类（`RcSckStreamHandler`，实现 `SCStreamOutput` + `SCStreamDelegate`）
//!   在 `stream_handler` 子模块定义，回调里只做轻量提取并把事件投递进最新帧优先单槽邮箱（坑 6）。
//!
//! 对外（`sck.rs` / `permission.rs`）只暴露**安全**的包装函数与类型，
//! 每个 `unsafe` 块都带 `// SAFETY:` 注释。
//!
//! 本模块的存在使 crate 其余部分可以 `deny(unsafe_code)`。

// 见模块文档：本模块是 crate 内唯一允许 unsafe 的地方。
#![allow(unsafe_code)]

mod color_config;
mod cursor_probe;
mod dirty_rects;
mod display_power;
mod display_power_helpers;
pub(crate) mod privacy_and_virtual;
pub(crate) mod still_snapshot;
mod stream_handler;
pub(crate) mod system_auth;
pub(crate) mod window_bgra;
pub(crate) mod window_stream;

pub(crate) use color_config::inspect_sck_color_config_snapshots;
pub use color_config::{SckColorConfigSnapshot, SckColorConfigSnapshots};
pub(crate) use cursor_probe::poll_host_cursor_shape;
#[cfg(test)]
use cursor_probe::{
    compute_cursor_target_dims_and_scale, finalize_cursor_info, fnv1a_cursor_shape_id,
    has_visible_alpha, resolve_cursor_visibility, scale_hotspot_to_pixels,
    unpremultiply_bgra_in_place, CursorProbeGate, CursorProbeSkipReason,
    CURSOR_PROBE_TIMEOUT_BACKOFF_MS, CURSOR_PROBE_WAIT_TIMEOUT,
};
pub(crate) use still_snapshot::SckStillSnapshotSource;

#[cfg(test)]
use dirty_rects::{
    compute_dirty_info, compute_dirty_ratio, dirty_rect_stats_from_dict, dirty_rects_from_dict,
    dirty_rects_indicate_change, map_raw_rect_to_output, DirtyRectBuf, DirtyRectStats,
    MAX_DIRTY_RECTS,
};

#[cfg(test)]
use display_power::{
    dict_bool_flag, evaluate_displays_asleep, is_headless_zero_display_state, sanitize_wake_reason,
    DEFAULT_WAKE_REASON, MAX_WAKE_REASON_UTF16_LEN,
};
pub(crate) use display_power::{display_backing_resolution, display_backing_scale_for_rect};
pub(crate) use display_power::{
    display_max_refresh_hz, display_native_resolution, is_display_asleep, is_screen_locked,
    list_main_display_modes, lock_screen_now, main_display_backing_resolution, main_display_id,
    main_display_logical_resolution, main_display_wallpaper_jpeg, promote_current_thread_qos,
    wake_display_if_asleep, DisplayModeGuard, DisplayWakeAssertion, LatencyCriticalActivity,
};
#[cfg(test)]
pub(crate) use display_power::{has_lock_screen_symbol, select_display_scale_for_window};

#[cfg(test)]
use stream_handler::{frame_status, ControlEvent};
pub(crate) use stream_handler::{
    host_time_us, minimum_frame_interval_us, FrameEvent, FrameMailbox, FramePayload,
};
use stream_handler::{nserror_message, RcSckStreamHandler};

use std::ffi::c_void;
use std::ptr::NonNull;
#[cfg(test)]
use std::sync::{Arc, Mutex};
use std::time::Duration;
#[cfg(test)]
use std::time::Instant;

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::AnyThread;
use objc2_core_foundation::CFRetained;
#[cfg(test)]
use objc2_core_foundation::{
    kCFTypeDictionaryKeyCallBacks, kCFTypeDictionaryValueCallBacks, CFArray, CFBoolean, CFNumber,
    CFString, CGRect,
};
#[cfg(test)]
use objc2_core_media::CMSampleBuffer;
use objc2_core_media::{CMTime, CMTimeFlags};
use objc2_core_video::{
    kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange, CVPixelBuffer, CVPixelBufferGetBytesPerRow,
    CVPixelBufferGetHeight, CVPixelBufferGetPixelFormatType, CVPixelBufferGetWidth,
};
#[cfg(test)]
use objc2_foundation::NSValue;
use objc2_foundation::{NSArray, NSError};
#[cfg(feature = "bench-metrics")]
use objc2_screen_capture_kit::SCRunningApplication;
use objc2_screen_capture_kit::{
    SCContentFilter, SCDisplay, SCShareableContent, SCStream, SCStreamConfiguration,
    SCStreamOutputType, SCWindow,
};
#[cfg(test)]
use objc2_screen_capture_kit::{
    SCFrameStatus, SCStreamFrameInfoDirtyRects, SCStreamFrameInfoStatus,
};

#[cfg(test)]
use rc_types::Rect;
use rc_types::Resolution;

// ─────────────────────────────────────────────────────────────────────────────
// C 函数声明（权限三件套，M1/M2/M3）
// ─────────────────────────────────────────────────────────────────────────────

mod raw {
    use super::c_void;
    use objc2_core_foundation::{CFArray, CFDictionary, CFString};

    // CGWindow.h / CGDirectDisplay.h / CGDisplayConfiguration.h
    // 与 core-graphics crate 链接同一个 CoreGraphics 框架。
    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        pub static kCGDisplayShowDuplicateLowResolutionModes: Option<&'static CFString>;
        pub static kCGDisplayStreamYCbCrMatrix_ITU_R_709_2: Option<&'static CFString>;
        pub static kCGColorSpaceSRGB: Option<&'static CFString>;

        pub fn CGPreflightScreenCaptureAccess() -> bool;
        pub fn CGRequestScreenCaptureAccess() -> bool;
        pub fn CGGetOnlineDisplayList(
            max_displays: u32,
            online_displays: *mut u32,
            display_count: *mut u32,
        ) -> i32;
        pub fn CGDisplayIsAsleep(display: u32) -> i32;
        pub fn CGDisplayIsOnline(display: u32) -> i32;
        pub fn CGDisplayIsInMirrorSet(display: u32) -> i32;
        pub fn CGDisplayRotation(display: u32) -> f64;
        pub fn CGSessionCopyCurrentDictionary() -> *const CFDictionary;

        pub fn CGDisplayCopyAllDisplayModes(
            display: u32,
            options: *const CFDictionary,
        ) -> *mut CFArray;
        pub fn CGDisplayCopyDisplayMode(display: u32) -> *mut c_void;
        pub fn CGDisplayModeGetWidth(mode: *const c_void) -> usize;
        pub fn CGDisplayModeGetHeight(mode: *const c_void) -> usize;
        pub fn CGDisplayModeGetPixelWidth(mode: *const c_void) -> usize;
        pub fn CGDisplayModeGetPixelHeight(mode: *const c_void) -> usize;
        pub fn CGDisplayModeGetRefreshRate(mode: *const c_void) -> f64;
        pub fn CGDisplayModeGetIOFlags(mode: *const c_void) -> u32;
        pub fn CGDisplayModeIsUsableForDesktopGUI(mode: *const c_void) -> bool;

        pub fn CGBeginDisplayConfiguration(config: *mut *mut c_void) -> i32;
        pub fn CGConfigureDisplayWithDisplayMode(
            config: *mut c_void,
            display: u32,
            mode: *const c_void,
            options: *const c_void,
        ) -> i32;
        pub fn CGCompleteDisplayConfiguration(config: *mut c_void, option: u32) -> i32;
        pub fn CGCancelDisplayConfiguration(config: *mut c_void) -> i32;
        pub fn CGRectMakeWithDictionaryRepresentation(
            dict: *const CFDictionary,
            rect: *mut objc2_core_foundation::CGRect,
        ) -> bool;
        #[cfg(test)]
        pub fn CGRectCreateDictionaryRepresentation(
            rect: objc2_core_foundation::CGRect,
        ) -> *const CFDictionary;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        pub fn CFRelease(cf: *const c_void);
        pub fn CFDataCreateMutable(allocator: *const c_void, capacity: isize) -> *mut c_void;
        pub fn CFDataGetLength(the_data: *const c_void) -> isize;
        pub fn CFDataGetBytePtr(the_data: *const c_void) -> *const u8;
    }

    // CoreVideo/CVDisplayLink.h：同步读取内置 ProMotion/Retina 屏名义刷新周期，零 AppKit 依赖、零 TCC 弹窗。
    #[link(name = "CoreVideo", kind = "framework")]
    extern "C" {
        pub fn CVDisplayLinkCreateWithCGDisplay(
            display_id: u32,
            display_link_out: *mut *mut c_void,
        ) -> i32;
        pub fn CVDisplayLinkGetNominalOutputVideoRefreshPeriod(
            display_link: *mut c_void,
        ) -> crate::refresh_rate::CvTime;
        pub fn CVDisplayLinkRelease(display_link: *mut c_void);
    }

    extern "C" {
        pub fn pthread_set_qos_class_self_np(qos_class: u32, relative_priority: i32) -> i32;
        pub fn dlopen(path: *const std::ffi::c_char, mode: std::ffi::c_int) -> *mut c_void;
        pub fn dlsym(handle: *mut c_void, symbol: *const std::ffi::c_char) -> *mut c_void;
        pub fn dlclose(handle: *mut c_void) -> std::ffi::c_int;
    }

    #[link(name = "ImageIO", kind = "framework")]
    extern "C" {
        pub static kCGImageSourceCreateThumbnailFromImageAlways: Option<&'static CFString>;
        pub static kCGImageSourceThumbnailMaxPixelSize: Option<&'static CFString>;
        pub static kCGImageSourceCreateThumbnailWithTransform: Option<&'static CFString>;
        pub static kCGImageDestinationLossyCompressionQuality: Option<&'static CFString>;

        pub fn CGImageSourceCreateWithURL(
            url: *const c_void,
            options: *const c_void,
        ) -> *mut c_void;
        pub fn CGImageSourceCreateThumbnailAtIndex(
            isrc: *const c_void,
            index: usize,
            options: *const c_void,
        ) -> *mut c_void;
        pub fn CGImageDestinationCreateWithData(
            data: *mut c_void,
            image_type: *const CFString,
            count: usize,
            options: *const c_void,
        ) -> *mut c_void;
        pub fn CGImageDestinationAddImage(
            idst: *mut c_void,
            image: *const c_void,
            properties: *const c_void,
        );
        pub fn CGImageDestinationFinalize(idst: *mut c_void) -> bool;
    }

    #[link(name = "AppKit", kind = "framework")]
    extern "C" {}

    // AXUIElement.h：`Boolean AXIsProcessTrusted(void)`（10.4+）。
    // Boolean == unsigned char == u8。注意这个变体**没有 options 参数、绝不弹窗**。
    #[link(name = "ApplicationServices", kind = "framework")]
    extern "C" {
        pub fn AXIsProcessTrusted() -> u8;
    }

    // IOHIDLib.h（10.15+）：
    //   IOHIDAccessType IOHIDCheckAccess(IOHIDRequestType requestType)
    // IOHIDRequestType: PostEvent=0, ListenEvent=1（输入监控是 ListenEvent）。
    // IOHIDAccessType:  Granted=0, Denied=1, Unknown=2。C enum 按 int 传。
    //
    // IOPMLib.h：
    //   IOReturn IOPMAssertionDeclareUserActivity(CFStringRef AssertionName,
    //                                             IOPMUserActiveType userType,
    //                                             IOPMAssertionID *AssertionID)
    //   IOReturn IOPMAssertionRelease(IOPMAssertionID AssertionID)
    #[link(name = "IOKit", kind = "framework")]
    extern "C" {
        pub fn IOHIDCheckAccess(request_type: i32) -> i32;
        pub fn IOPMAssertionDeclareUserActivity(
            assertion_name: *const CFString,
            user_type: u32,
            assertion_id: *mut u32,
        ) -> i32;
        pub fn IOPMAssertionRelease(assertion_id: u32) -> i32;
    }
}

const K_IOHID_REQUEST_TYPE_LISTEN_EVENT: i32 = 1;
const K_IOHID_ACCESS_TYPE_GRANTED: i32 = 0;

/// M1：检测屏幕录制权限，**不弹窗**（`CGPreflightScreenCaptureAccess`）。
pub(crate) fn preflight_screen_capture_access() -> bool {
    // SAFETY: 纯查询函数，无前置条件、无副作用（不会触发 TCC 弹窗）。
    unsafe { raw::CGPreflightScreenCaptureAccess() }
}

/// 请求屏幕录制权限：首次调用会弹系统授权对话框，**之后不再弹**（坑 3）。
pub(crate) fn request_screen_capture_access() -> bool {
    // SAFETY: 纯权限请求；返回值表示当前是否已授权。
    unsafe { raw::CGRequestScreenCaptureAccess() }
}

/// M2：检测辅助功能权限，**不弹窗**（`AXIsProcessTrusted()` 无 options 变体）。
pub(crate) fn ax_is_process_trusted() -> bool {
    // SAFETY: 无参纯查询；Boolean(0/1) 转 bool。
    unsafe { raw::AXIsProcessTrusted() != 0 }
}

/// M3：检测输入监控权限，**不弹窗**（`IOHIDCheckAccess(kIOHIDRequestTypeListenEvent)`）。
pub(crate) fn iohid_check_input_monitoring() -> bool {
    // SAFETY: 纯查询；参数是合法枚举值 ListenEvent。
    unsafe {
        raw::IOHIDCheckAccess(K_IOHID_REQUEST_TYPE_LISTEN_EVENT) == K_IOHID_ACCESS_TYPE_GRANTED
    }
}

/// 拥有型 `CVPixelBuffer` 引用（CFRetained，+1）。
///
/// 这是 [`rc_capture::FrameTexture::CVPixelBuffer`] 背后的真身：
/// 抽象层拿到的 `*mut c_void` 指向这里持有的对象。
pub(crate) struct PixelBufferHandle(pub(crate) CFRetained<CVPixelBuffer>);

// SAFETY: CVPixelBuffer 是 CoreVideo 的线程安全对象（文档只要求访问 base
// address 时加锁，我们从不锁着读 CPU 数据——零拷贝路径不碰像素）。
// 这里持有的是 +1 retain，跨线程移动、在任意线程 Drop 释放都是安全的。
unsafe impl Send for PixelBufferHandle {}

// SAFETY: 本包装仅在 Drop 时调用原子引用计数 CFRelease，且不提供可变内部状态，
// 多线程通过 Arc 共享保活守卫并在最后一个引用 Drop 时释放完全线程安全。
unsafe impl Sync for PixelBufferHandle {}

impl PixelBufferHandle {
    /// 暴露给抽象层的**不透明**句柄（不转移所有权；存活期由本 wrapper 决定）。
    pub(crate) fn as_opaque_ptr(&self) -> *mut c_void {
        CFRetained::as_ptr(&self.0).as_ptr().cast()
    }

    /// `(width, height, bytes_per_row, pixel_format)`。
    ///
    /// 供首帧校验（格式必须是 '420v'）与真机测试核对逻辑分辨率（M9）。
    pub(crate) fn info(&self) -> (u32, u32, u32, u32) {
        // 这些是 objc2-core-video 生成的安全包装（内部已完成 unsafe 调用），
        // 传入的引用由 CFRetained 保证有效存活。
        (
            CVPixelBufferGetWidth(&self.0) as u32,
            CVPixelBufferGetHeight(&self.0) as u32,
            CVPixelBufferGetBytesPerRow(&self.0) as u32,
            CVPixelBufferGetPixelFormatType(&self.0),
        )
    }
}

/// SCK 内部 IOSurface 缓冲池深度（`SCStreamConfiguration::queueDepth`）。
///
/// 注意：它不是会增加排队延迟的发送缓冲（实际排队深度由最新帧优先单槽邮箱
/// [`FrameMailbox`]（深度 1，丢旧保新）与 `HostPipeline` 的 `cap_tx(1)` 严格封顶），
/// 而是 SCK 分配 `CVPixelBuffer` 的底层对象池容量。
/// 当前最大并发保活总数为「`SckStillSnapshotSource` 静帧引用(1) + 邮箱单槽(1) +
/// `cap_tx`(1) + `VtEncoder` 异步在途(`3` @120fps) = 6」，
/// 设为 Apple `SCStreamConfiguration::queueDepth` 文档推荐上限 `8`，留出 `2` 块空闲表面供 SCK 合成器双缓冲周转。
pub(crate) const SCK_SURFACE_POOL_DEPTH: isize = 8;

/// `'420v'` 四字符码（`kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange`，
/// 即 NV12 video range）。M5：SCK 配置与首帧校验共用的期望值。
pub(crate) const PIXEL_FORMAT_420V: u32 = kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;

// ─────────────────────────────────────────────────────────────────────────────
// 显示器枚举
// ─────────────────────────────────────────────────────────────────────────────

/// 一个可采集显示器的快照（plain 数据 + 建 filter 用的 SCDisplay 强引用）。
///
/// 只在建流调用栈上存活，不进入 [`SckBackend`](crate::sck::SckBackend)，
/// 因此无需 Send。
pub(crate) struct DisplaySnapshot {
    /// CGDirectDisplayID。
    pub display_id: u32,
    /// 物理分辨率（像素）。
    pub backing: Resolution,
    /// 物理分辨率 / 逻辑分辨率（Retina 为 2.0）。
    pub scale: f32,
    /// 建 SCContentFilter 用的强引用。
    display: Retained<SCDisplay>,
    /// 需要从采集中排除的隐私幕布 `SCWindow` 列表（被控端防窥模式激活时生效）。
    privacy_windows: Vec<Retained<SCWindow>>,
    /// 当前进程对应的 `SCRunningApplication`（仅 `bench-metrics` 排除自渲染窗用）。
    #[cfg(feature = "bench-metrics")]
    self_app: Option<Retained<SCRunningApplication>>,
    /// 当前进程所属的 `SCWindow` 列表（`self_app` 缺失时的窗口级排除兜底）。
    #[cfg(feature = "bench-metrics")]
    self_windows: Vec<Retained<SCWindow>>,
}

/// 按真实物理像素宽度与逻辑点宽度计算显示器缩放倍数（Retina 通常为 `2.0`，非 Retina 为 `1.0`）。
pub(crate) fn compute_display_scale(backing_w: u32, logical_w: u32) -> f32 {
    if logical_w > 0 && backing_w >= logical_w {
        (backing_w as f32 / logical_w as f32).max(1.0)
    } else {
        1.0
    }
}

/// 枚举所有可采集显示器（异步获取 `SCShareableContent`，坑 5）。
pub(crate) fn enumerate_displays() -> Result<Vec<DisplaySnapshot>, String> {
    let content = fetch_shareable_content(Duration::from_secs(3))?;
    // SAFETY: displays 是纯属性 getter。
    let displays = unsafe { content.displays() };
    let excluded_privacy_ids = privacy_and_virtual::privacy_excluded_window_ids();
    let privacy_windows: Vec<Retained<SCWindow>> = if excluded_privacy_ids.is_empty() {
        Vec::new()
    } else {
        // SAFETY: windows/windowID 均为只读属性 getter。
        unsafe { content.windows() }
            .to_vec()
            .into_iter()
            .filter(|w| excluded_privacy_ids.contains(&unsafe { w.windowID() }))
            .collect()
    };
    #[cfg(feature = "bench-metrics")]
    let (self_app, self_windows) = {
        let self_pid = std::process::id() as i32;
        // SAFETY: applications 是纯属性 getter；processID 为只读 pid_t getter。
        let app = unsafe { content.applications() }
            .to_vec()
            .into_iter()
            .find(|app| unsafe { app.processID() } == self_pid);
        // SAFETY: windows/owningApplication/processID 均为只读属性 getter。
        let wins: Vec<Retained<SCWindow>> = unsafe { content.windows() }
            .to_vec()
            .into_iter()
            .filter(|w| unsafe {
                w.owningApplication()
                    .is_some_and(|owner| owner.processID() == self_pid)
            })
            .collect();
        (app, wins)
    };
    // to_vec 是 objc2-foundation 的安全方法（逐个 retain 后返回 Vec）。
    Ok(displays
        .to_vec()
        .into_iter()
        .map(|display| {
            // SAFETY: width/height/frame/displayID 均为纯 getter。
            unsafe {
                let display_id = display.displayID();
                let frame = display.frame();
                let logical_w = frame.size.width.round().max(1.0) as u32;
                let logical_h = frame.size.height.round().max(1.0) as u32;
                let fallback_backing = Resolution::new(
                    (display.width() as u32).max(logical_w).max(2),
                    (display.height() as u32).max(logical_h).max(2),
                )
                .to_even();
                // `SCDisplay.width()/height()` 返回逻辑点尺寸而非物理像素，
                // 必须通过 `CGDisplayCopyDisplayMode` 获取真实 backing 像素后再推导 scale（M8）。
                let backing = display_backing_resolution(display_id).unwrap_or(fallback_backing);
                let scale = compute_display_scale(backing.width, logical_w);
                DisplaySnapshot {
                    display_id,
                    backing,
                    scale,
                    display,
                    privacy_windows: privacy_windows.clone(),
                    #[cfg(feature = "bench-metrics")]
                    self_app: self_app.clone(),
                    #[cfg(feature = "bench-metrics")]
                    self_windows: self_windows.clone(),
                }
            }
        })
        .collect())
}

/// 异步获取 `SCShareableContent`，转成同步等待（带超时）。
pub(super) fn fetch_shareable_content(
    timeout: Duration,
) -> Result<Retained<SCShareableContent>, String> {
    let (tx, rx) = std::sync::mpsc::channel();
    let block = block2::RcBlock::new(
        move |content: *mut SCShareableContent, error: *mut NSError| {
            let result = if !error.is_null() {
                // SAFETY: 完成回调保证 error 在回调期间有效；只做同步读取。
                Err(nserror_message(unsafe { &*error }))
            } else {
                match NonNull::new(content) {
                    Some(ptr) => {
                        // SAFETY: 回调期间指针有效；retain 把 +0 借用升级为 +1
                        // 强引用（无论调用方是否移交所有权，这都是正确语义）。
                        // 返回 None 仅当指针为 null（上面已排除）。
                        unsafe { Retained::retain(ptr.as_ptr()) }
                            .ok_or_else(|| "retain SCShareableContent 失败".to_string())
                    }
                    None => Err("SCShareableContent 为空".to_string()),
                }
            };
            // 捕获的 Sender 是 Send + Sync：block 被 ObjC 拷贝后在任意系统队列
            // 上恰好调用一次，线程上是安全的。
            let _ = tx.send(result);
        },
    );
    // SAFETY: block 签名与 completionHandler:（content, error）匹配。
    unsafe {
        SCShareableContent::getShareableContentExcludingDesktopWindows_onScreenWindowsOnly_completionHandler(
            true,
            false,
            &block,
        );
    }
    rx.recv_timeout(timeout)
        .map_err(|_| "获取 SCShareableContent 超时".to_string())?
}

// ─────────────────────────────────────────────────────────────────────────────
// 建流：filter + configuration + stream + start
// ─────────────────────────────────────────────────────────────────────────────

/// 拥有 SCStream 全套对象（stream、handler、queue）。
///
/// 字段顺序即 Drop 顺序：stream 先释放（释放过程中回调仍可能进来，此时
/// handler 还活着），handler 与 queue 随后释放。
pub(crate) struct StreamHandles {
    stream: Retained<SCStream>,
    /// SCStream 的 delegate 是 unretained 的 —— 这个强引用让它活到 stream 之后。
    _handler: Retained<RcSckStreamHandler>,
    _queue: dispatch2::DispatchRetained<dispatch2::DispatchQueue>,
}

// SAFETY: 这组对象随 SckBackend 一起被移动（Send = 跨线程移交所有权）。
// 访问始终发生在持有 &mut self 的单一线程上（CaptureBackend: Send 的使用
// 约定），不存在并发访问；释放（Drop）发生在最终 owning 线程，ObjC 的
// release 是线程安全的。
unsafe impl Send for StreamHandles {}

impl Drop for StreamHandles {
    fn drop(&mut self) {
        // M8：SCStream 停止后不可复用 —— 丢弃前显式 stop（异步，不等待），
        // 随后字段按声明顺序释放 stream 本体。
        // SAFETY: completion 传 None 合法（只是不要回调）。
        unsafe { self.stream.stopCaptureWithCompletionHandler(None) };
    }
}

/// 组装 `SCStreamConfiguration`（M5/M7/M9 全部在这里落实）。
fn make_configuration(
    target: Resolution,
    fps: u32,
    shows_cursor: bool,
) -> Retained<SCStreamConfiguration> {
    // SAFETY: new 是无参构造。
    let config = unsafe { SCStreamConfiguration::new() };
    // M5：'420v' + sRGB + BT.709，与单窗采集、静帧 QOI 补帧、VT VUI 及 Metal `kCGColorSpaceSRGB` 严格对齐。
    // SAFETY: 纯属性 setter。
    unsafe { config.setPixelFormat(PIXEL_FORMAT_420V) };
    color_config::configure_bt709_ycbcr_matrix(&config);
    color_config::configure_srgb_colorspace(&config);
    // M7：默认关闭光标（远端由输入层单独绘制光标）；当控制端选择「使用被控端鼠标」时开启。
    // SAFETY: 纯属性 setter。
    unsafe { config.setShowsCursor(shows_cursor) };
    // 显式关闭音频采集，避免 SCK 维护额外音频管线与回调开销。
    // SAFETY: 纯属性 setter。
    unsafe { config.setCapturesAudio(false) };
    // M9：输出逻辑分辨率 —— Retina 2x 屏上等价于把 2x 帧下采样到 1x，
    // 不把 2x 分辨率喂给编码器（带宽翻倍）；显式启用 scalesToFit 确保
    // 目标分辨率小于物理分辨率时由 GPU 等比缩放填满画幅而非左上角 1:1 裁切。
    // SAFETY: 纯属性 setter。
    unsafe {
        config.setWidth(target.width as usize);
        config.setHeight(target.height as usize);
        config.setScalesToFit(true);
    }
    // minimumFrameInterval：<120fps 保留 10% vsync 抖动容差，>=120fps 传 kCMTimeZero
    // 放行原生高刷节拍避免 ProMotion VSync 抖动被 SCK 误丢（见 minimum_frame_interval_us）；
    // 静止画面下回调仍不触发（契约 C1）。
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
    // SCK 底层 IOSurface 池容量（见 SCK_SURFACE_POOL_DEPTH 注释，必须严格大于
    // 消费侧保活环 + 回调通道之和，避免池耗尽卡死出帧）。
    // SAFETY: 纯属性 setter。
    unsafe { config.setQueueDepth(SCK_SURFACE_POOL_DEPTH) };
    // macOS 14+ 提示系统跳过全屏 Alpha 合成，降低 SCK 像素拷贝开销；macOS 13 自动跳过。
    // SAFETY: `config` 为刚创建的合法 `SCStreamConfiguration` 实例，调用前已通过 `respondsToSelector:` 校验。
    unsafe {
        let responds: bool =
            objc2::msg_send![&*config, respondsToSelector: objc2::sel!(setShouldBeOpaque:)];
        if responds {
            config.setShouldBeOpaque(true);
        }
    }
    config
}

/// 组装 `SCContentFilter`（捕获整块显示器，含桌面与 Dock，并自动排除防窥隐私幕布窗口）。
fn make_filter(display: &DisplaySnapshot) -> Retained<SCContentFilter> {
    let excluded: Retained<NSArray<SCWindow>> = if display.privacy_windows.is_empty() {
        NSArray::new()
    } else {
        NSArray::from_retained_slice(&display.privacy_windows)
    };
    // SAFETY: alloc + initWithDisplay:excludingWindows: 标准构造；
    // display 与 excluded 均为有效强引用。
    unsafe {
        let allocated = SCContentFilter::alloc();
        SCContentFilter::initWithDisplay_excludingWindows(allocated, &display.display, &excluded)
    }
}

/// 组装排除本进程窗口的 `SCContentFilter`（仅 `bench-metrics` 用，避免自渲染呈现场导致桌面反馈）。
///
/// 优先使用 `excludingWindows` 显式剔除同 PID 窗口（即便无 Dock 图标或窗口刚创建也精确生效），
/// 若暂无可见 `SCWindow` 再回退到 `excludingApplications`。
#[cfg(feature = "bench-metrics")]
fn make_filter_excluding_self(display: &DisplaySnapshot) -> Retained<SCContentFilter> {
    if std::env::var_os("RC_BENCH_DEBUG").is_some() {
        eprintln!(
            "[rc-capture-macos] bench filter: self_windows={} self_app={}",
            display.self_windows.len(),
            display.self_app.is_some()
        );
    }
    if !display.self_windows.is_empty() {
        let excluded_wins: Retained<NSArray<SCWindow>> =
            NSArray::from_retained_slice(&display.self_windows);
        // SAFETY: alloc + initWithDisplay:excludingWindows: 标准构造，display 与 excluded_wins 有效。
        unsafe {
            let allocated = SCContentFilter::alloc();
            SCContentFilter::initWithDisplay_excludingWindows(
                allocated,
                &display.display,
                &excluded_wins,
            )
        }
    } else if let Some(app) = &display.self_app {
        let excluded_apps: Retained<NSArray<SCRunningApplication>> = NSArray::from_slice(&[&**app]);
        let empty_wins: Retained<NSArray<SCWindow>> = NSArray::new();
        // SAFETY: alloc + initWithDisplay:excludingApplications:exceptingWindows: 标准构造，
        // display、excluded_apps、empty_wins 均为有效的强引用 ObjC 对象。
        unsafe {
            let allocated = SCContentFilter::alloc();
            SCContentFilter::initWithDisplay_excludingApplications_exceptingWindows(
                allocated,
                &display.display,
                &excluded_apps,
                &empty_wins,
            )
        }
    } else {
        eprintln!(
            "[rc-capture-macos] bench warning: self_windows and self_app are both empty; capturing unfiltered display"
        );
        make_filter(display)
    }
}

/// 创建 SCK 帧回调专用的高优先级串行队列（`QOS_CLASS_USER_INTERACTIVE` + 每帧自动释放池）。
fn create_sck_callback_queue() -> dispatch2::DispatchRetained<dispatch2::DispatchQueue> {
    let attr = dispatch2::DispatchQueueAttr::with_autorelease_frequency(
        dispatch2::DispatchQueueAttr::SERIAL,
        dispatch2::DispatchAutoReleaseFrequency::WORK_ITEM,
    );
    let attr = dispatch2::DispatchQueueAttr::with_qos_class(
        Some(&attr),
        dispatch2::DispatchQoS::UserInteractive,
        0,
    );
    dispatch2::DispatchQueue::new("rc.capture.sck.frames", Some(&attr))
}

/// 带 `exclude_self` 选项构建 SCStream（`exclude_self` 仅在 `bench-metrics` 下生效）。
///
/// 调用方（`sck.rs`）保证 `display` 是本次调用栈上刚枚举出来的快照。
pub(crate) fn build_stream_with_options(
    display: &DisplaySnapshot,
    target: Resolution,
    fps: u32,
    exclude_self: bool,
    shows_cursor: bool,
    diag: std::sync::Arc<rc_capture::CaptureDiagCounters>,
) -> Result<(StreamHandles, FrameMailbox), String> {
    #[cfg(feature = "bench-metrics")]
    let filter = if exclude_self {
        make_filter_excluding_self(display)
    } else {
        make_filter(display)
    };
    #[cfg(not(feature = "bench-metrics"))]
    let filter = {
        let _ = exclude_self;
        make_filter(display)
    };
    let config = make_configuration(target, fps, shows_cursor);
    let mailbox = FrameMailbox::new();
    let real_backing = display_backing_resolution(display.display_id).unwrap_or(display.backing);
    let handler = RcSckStreamHandler::new(mailbox.clone(), target, real_backing, diag);

    // SAFETY: initWithFilter:configuration:delegate: 标准构造。delegate 参数是
    // unretained 的 —— StreamHandles 持有 handler 强引用且比 stream 活得久
    // （见字段顺序注释），生命周期安全。
    let stream = unsafe {
        let allocated = SCStream::alloc();
        SCStream::initWithFilter_configuration_delegate(
            allocated,
            &filter,
            &config,
            Some(ProtocolObject::from_ref(&*handler)),
        )
    };

    // 坑 6：帧回调走独立串行高优先级（UserInteractive）queue，不占用主队列 / 全局队列。
    let queue = create_sck_callback_queue();
    // SAFETY: handler 实现了 SCStreamOutput；sample handler queue 为我们创建的
    // 串行队列，回调串行到达，满足协议的线程要求。
    unsafe {
        stream
            .addStreamOutput_type_sampleHandlerQueue_error(
                ProtocolObject::from_ref(&*handler),
                SCStreamOutputType::Screen,
                Some(&queue),
            )
            .map_err(|e| nserror_message(&e))?;
    }

    // 启动并等待完成回调（拿 NSError 描述，例如权限被拒）。
    let (start_tx, start_rx) = std::sync::mpsc::channel();
    let start_block = block2::RcBlock::new(move |error: *mut NSError| {
        let message = if error.is_null() {
            None
        } else {
            // SAFETY: 完成回调保证 error 在回调期间有效；只做同步读取。
            Some(nserror_message(unsafe { &*error }))
        };
        // 捕获的 Sender 是 Send + Sync，回调恰好在某个系统队列上调用一次。
        let _ = start_tx.send(message);
    });
    // SAFETY: block 签名与 startCaptureWithCompletionHandler:（*mut NSError）匹配。
    unsafe { stream.startCaptureWithCompletionHandler(Some(&start_block)) };
    match start_rx.recv_timeout(Duration::from_secs(5)) {
        Ok(None) => {}
        Ok(Some(message)) => {
            return Err(format!("startCapture 失败: {message}"));
        }
        Err(_) => return Err("等待 startCapture 完成回调超时".to_string()),
    }

    Ok((
        StreamHandles {
            stream,
            _handler: handler,
            _queue: queue,
        },
        mailbox,
    ))
}

/// 只读锁定 `'420v'` `CVPixelBuffer` 并拷贝左上角最多 `max_w × max_h` 像素的 Y 平面亮度数据（仅 `bench-metrics`）。
#[cfg(feature = "bench-metrics")]
pub(crate) fn read_pixel_buffer_y_region(
    buf_ptr: *const c_void,
    max_w: usize,
    max_h: usize,
) -> Result<(usize, usize, Vec<u8>), String> {
    use objc2_core_video::{
        kCVReturnSuccess, CVPixelBufferGetBaseAddressOfPlane, CVPixelBufferGetBytesPerRowOfPlane,
        CVPixelBufferGetHeightOfPlane, CVPixelBufferGetWidthOfPlane, CVPixelBufferLockBaseAddress,
        CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress,
    };
    if buf_ptr.is_null() {
        return Err("CVPixelBuffer 指针为空".to_string());
    }
    if max_w == 0 || max_h == 0 {
        return Err("读取区域宽高必须大于 0".to_string());
    }
    // SAFETY: 调用方传入的指针来自存活中的 `CapturedFrame`（`resource_guard` 保活），
    // 指向有效 `CVPixelBuffer`。采用 `ReadOnly` 锁定并在退出前配对解锁。
    let pb: &CVPixelBuffer = unsafe { &*(buf_ptr.cast::<CVPixelBuffer>()) };
    // SAFETY: `pb` 指向已保活的有效 `CVPixelBuffer`，`ReadOnly` 标志合法且下方配对解锁。
    let rv = unsafe { CVPixelBufferLockBaseAddress(pb, CVPixelBufferLockFlags::ReadOnly) };
    if rv != kCVReturnSuccess {
        return Err(format!("CVPixelBufferLockBaseAddress(ReadOnly) 失败: {rv}"));
    }
    let plane_w = CVPixelBufferGetWidthOfPlane(pb, 0);
    let plane_h = CVPixelBufferGetHeightOfPlane(pb, 0);
    let stride = CVPixelBufferGetBytesPerRowOfPlane(pb, 0);
    let base = CVPixelBufferGetBaseAddressOfPlane(pb, 0) as *const u8;
    if base.is_null() || plane_w == 0 || plane_h == 0 || stride < plane_w {
        // SAFETY: 与上方 ReadOnly 加锁配对解锁。
        unsafe { CVPixelBufferUnlockBaseAddress(pb, CVPixelBufferLockFlags::ReadOnly) };
        return Err("CVPixelBuffer Y 平面无效或未就绪".to_string());
    }
    let w = plane_w.min(max_w);
    let h = plane_h.min(max_h);
    let mut out = vec![0u8; w * h];
    for row in 0..h {
        // SAFETY: row < plane_h 且 w <= plane_w <= stride，源切片位于已锁定的平面 0 内存内。
        let src = unsafe { std::slice::from_raw_parts(base.add(row * stride), w) };
        out[row * w..(row + 1) * w].copy_from_slice(src);
    }
    // SAFETY: 与上方 ReadOnly 加锁配对解锁。
    unsafe { CVPixelBufferUnlockBaseAddress(pb, CVPixelBufferLockFlags::ReadOnly) };
    Ok((w, h, out))
}

#[cfg(test)]
mod color_config_tests;
#[cfg(test)]
mod tests;
