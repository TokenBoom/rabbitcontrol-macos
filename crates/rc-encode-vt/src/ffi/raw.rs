//! VideoToolbox / CoreFoundation / pthread QoS 的裸 FFI 声明、属性键枚举、
//! 回调共享邮箱与测试像素缓冲辅助。

use std::ffi::{c_char, c_void, CStr};
use std::ptr::NonNull;
use std::sync::{Condvar, Mutex, MutexGuard, OnceLock};

use objc2_core_foundation::{
    kCFTypeDictionaryKeyCallBacks, kCFTypeDictionaryValueCallBacks, CFBoolean, CFDictionary,
    CFRetained, CFString,
};
use objc2_core_media::{CMSampleBuffer, CMTime, CMTimeFlags};
use objc2_core_video::{
    kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange, CVPixelBuffer, CVPixelBufferCreate,
    CVPixelBufferGetHeight, CVPixelBufferGetWidth,
};

#[cfg(test)]
use super::latency_diag;
use super::EncodeError;

/// `OSStatus`（CFBase.h：`typedef int32_t OSStatus`）。core-media 绑定把它
/// 保持为 crate 私有，这里自行定义同名别名。
pub(crate) type OSStatus = i32;

// ─────────────────────────────────────────────────────────────────────────────
// 提交线程 QoS（pthread/qos.h，macOS 10.10+，libSystem）
// ─────────────────────────────────────────────────────────────────────────────

/// `QOS_CLASS_USER_INTERACTIVE`（pthread/qos.h：`0x21`）。
const QOS_CLASS_USER_INTERACTIVE: i32 = 0x21;
/// `QOS_CLASS_UNSPECIFIED`（pthread/qos.h：`0x00`）。
const QOS_CLASS_UNSPECIFIED: i32 = 0x00;

/// pthread QoS C API 声明（pthread/qos.h）。
mod qos_raw {
    /// `pthread_t`（不透明指针）。
    type PthreadT = *mut super::c_void;
    // SAFETY: 声明与 pthread/qos.h 逐字对应；链接 libSystem（C 运行时，
    // macOS 10.10+ 全系统可用）。
    extern "C" {
        pub fn pthread_self() -> PthreadT;
        pub fn pthread_get_qos_class_np(
            thread: PthreadT,
            qos_class: *mut i32,
            relative_priority: *mut i32,
        ) -> i32;
        pub fn pthread_set_qos_class_self_np(qos_class: i32, relative_priority: i32) -> i32;
    }
}

/// 每个编码线程仅抬升一次 QoS 到 `USER_INTERACTIVE`（消除每帧 3 次 pthread 系统调用开销）。
pub(super) fn promote_thread_qos_once() {
    use std::cell::Cell;
    thread_local! {
        static PROMOTED: Cell<bool> = const { Cell::new(false) };
    }
    PROMOTED.with(|flag| {
        if flag.get() {
            return;
        }
        flag.set(true);
        let mut class: i32 = QOS_CLASS_UNSPECIFIED;
        let mut priority: i32 = 0;
        // SAFETY: 两个出参指向本栈帧合法内存；pthread_self 返回当前线程句柄。
        let ok = unsafe {
            qos_raw::pthread_get_qos_class_np(qos_raw::pthread_self(), &mut class, &mut priority)
        };
        if ok == 0 && class >= QOS_CLASS_USER_INTERACTIVE {
            return;
        }
        // SAFETY: 只作用于当前线程；USER_INTERACTIVE 与 priority 0 是合法入参。
        unsafe {
            qos_raw::pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0);
        }
    });
}

/// `kCMVideoCodecType_H264`（'avc1'，CMFormatDescription.h）。FourCharCode = u32。
pub(super) const K_CM_VIDEO_CODEC_TYPE_H264: u32 = 0x61766331;
/// `kCMVideoCodecType_HEVC`（'hvc1'，CMFormatDescription.h）。FourCharCode = u32。
pub(super) const K_CM_VIDEO_CODEC_TYPE_HEVC: u32 = 0x68766331;

/// `kVTEncodeInfo_FrameDropped`（VTErrors.h：`1UL << 1`）。
pub(super) const K_VTENCODE_INFO_FRAME_DROPPED: u32 = 1 << 1;

/// `kVTPropertyNotSupportedErr`（VTErrors.h）：属性被当前编码器拒绝。
pub(super) const K_VT_PROPERTY_NOT_SUPPORTED_ERR: OSStatus = -12900;

/// `'420v'`（NV12 video range）—— 与 SCK 采集侧约定一致的输入格式（M5）。
pub(crate) const PIXEL_FORMAT_420V: u32 = kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;

/// `kCMTimeInvalid`：flags 为空（不含 Valid）即非数值时间（用于 `duration` / `decodeTimeStamp`）。
pub(super) const CMTIME_INVALID: CMTime = CMTime {
    epoch: 0,
    value: 0,
    timescale: 0,
    flags: CMTimeFlags::empty(),
};

// ─────────────────────────────────────────────────────────────────────────────
// VideoToolbox C API 声明（VTCompressionSession.h / VTSession.h）
// ─────────────────────────────────────────────────────────────────────────────

/// 压缩输出回调签名（VTCompressionSession.h：`typedef void (*VTCompressionOutputCallback)`）。
pub(super) type VtOutputCallbackFn = unsafe extern "C" fn(
    output_callback_refcon: *mut c_void,
    source_frame_refcon: *mut c_void,
    status: OSStatus,
    info_flags: u32,
    sample_buffer: *mut CMSampleBuffer,
);

/// 解码输出回调签名（VTDecompressionSession.h：
/// `typedef void (*VTDecompressionOutputCallback)`）。按 C 惯例
/// `CVImageBufferRef` 重解释为 `CVPixelBuffer`（H.264 解码输出的真身）。
pub(super) type VtDecodeCallbackFn = unsafe extern "C" fn(
    decompression_output_refcon: *mut c_void,
    source_frame_refcon: *mut c_void,
    status: OSStatus,
    info_flags: u32,
    image_buffer: *mut CVPixelBuffer,
    presentation_time_stamp: CMTime,
    presentation_duration: CMTime,
);

/// `VTDecompressionOutputCallbackRecord`（按值传给 `VTDecompressionSessionCreate`）。
#[repr(C)]
pub(super) struct VtDecompressionOutputCallbackRecord {
    /// 回调函数指针（本实现恒为 `Some`）。
    pub(super) callback: VtDecodeCallbackFn,
    /// 回调 refcon（指向 `Arc<DecodeShared>` 的堆分配）。
    pub(super) refcon: *mut c_void,
}

// 属性键与函数的裸声明。会话句柄按 C 惯例用 `*mut c_void`（指向不透明结构）。
// SAFETY: 声明与 VideoToolbox 头文件逐字对应；链接 VideoToolbox 框架。
#[link(name = "VideoToolbox", kind = "framework")]
extern "C" {
    // —— 属性键（CFStringRef 常量，永不指向无效内存但按 C 头文件是可空指针类型）——
    pub(super) static kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder:
        Option<&'static CFString>;
    pub(super) static kVTVideoEncoderSpecification_EnableLowLatencyRateControl:
        Option<&'static CFString>;
    pub(super) static kVTCompressionPropertyKey_RealTime: Option<&'static CFString>;
    pub(super) static kVTCompressionPropertyKey_ProfileLevel: Option<&'static CFString>;
    pub(super) static kVTProfileLevel_H264_High_AutoLevel: Option<&'static CFString>;
    pub(super) static kVTProfileLevel_HEVC_Main_AutoLevel: Option<&'static CFString>;
    pub(super) static kVTCompressionPropertyKey_AllowFrameReordering: Option<&'static CFString>;
    pub(super) static kVTCompressionPropertyKey_MaxKeyFrameInterval: Option<&'static CFString>;
    pub(super) static kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration:
        Option<&'static CFString>;
    pub(super) static kVTCompressionPropertyKey_MaxFrameDelayCount: Option<&'static CFString>;
    pub(super) static kVTCompressionPropertyKey_AverageBitRate: Option<&'static CFString>;
    pub(super) static kVTCompressionPropertyKey_DataRateLimits: Option<&'static CFString>;
    pub(super) static kVTCompressionPropertyKey_ExpectedFrameRate: Option<&'static CFString>;
    pub(super) static kVTCompressionPropertyKey_Quality: Option<&'static CFString>;
    pub(super) static kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality:
        Option<&'static CFString>;
    pub(super) static kVTCompressionPropertyKey_MaximizePowerEfficiency: Option<&'static CFString>;
    pub(super) static kVTCompressionPropertyKey_ColorPrimaries: Option<&'static CFString>;
    pub(super) static kVTCompressionPropertyKey_TransferFunction: Option<&'static CFString>;
    pub(super) static kVTCompressionPropertyKey_YCbCrMatrix: Option<&'static CFString>;
    pub(super) static kVTEncodeFrameOptionKey_ForceKeyFrame: Option<&'static CFString>;

    // —— 会话函数 ——
    pub(super) fn VTCompressionSessionCreate(
        allocator: *const c_void,
        width: i32,
        height: i32,
        codec_type: u32,
        encoder_specification: *const c_void,
        source_image_buffer_attributes: *const c_void,
        compressed_data_allocator: *const c_void,
        output_callback: Option<VtOutputCallbackFn>,
        output_callback_refcon: *mut c_void,
        compression_session_out: *mut *mut c_void,
    ) -> OSStatus;
    /// 在 VTSession.h；`VTCompressionSessionRef` 可安全重解释为 `VTSessionRef`。
    pub(super) fn VTSessionSetProperty(
        session: *mut c_void,
        property_key: *const CFString,
        property_value: *const c_void,
    ) -> OSStatus;
    pub(super) fn VTCompressionSessionEncodeFrame(
        session: *mut c_void,
        image_buffer: *mut c_void,
        presentation_time_stamp: CMTime,
        duration: CMTime,
        frame_properties: *const c_void,
        source_frame_refcon: *mut c_void,
        info_flags_out: *mut u32,
    ) -> OSStatus;
    pub(super) fn VTCompressionSessionPrepareToEncodeFrames(session: *mut c_void) -> OSStatus;
    pub(super) fn VTCompressionSessionInvalidate(session: *mut c_void);

    // —— 解码会话（E6 解码验证）——
    pub(super) fn VTDecompressionSessionCreate(
        allocator: *const c_void,
        video_format_description: *const c_void,
        decoder_specification: *const c_void,
        image_buffer_attributes: *const c_void,
        output_callback: *const VtDecompressionOutputCallbackRecord,
        session_out: *mut *mut c_void,
    ) -> OSStatus;
    pub(super) fn VTDecompressionSessionDecodeFrame(
        session: *mut c_void,
        sample_buffer: *mut c_void,
        decode_flags: u32,
        source_frame_refcon: *mut c_void,
        info_flags_out: *mut u32,
    ) -> OSStatus;
    pub(super) fn VTDecompressionSessionWaitForAsynchronousFrames(session: *mut c_void)
        -> OSStatus;
    pub(super) fn VTDecompressionSessionInvalidate(session: *mut c_void);
}

// SAFETY: CoreFoundation 的 CFRelease，同样按 C 头文件声明（CFBase.h）。
#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    pub(super) fn CFRelease(cf: *const c_void);
}

/// 属性键枚举：把 extern static 的 unsafe 读取集中到 [`VtKey::get`] 一处。
#[derive(Debug, Clone, Copy)]
pub(super) enum VtKey {
    /// RealTime（M6/E2）。
    RealTime,
    /// ProfileLevel。
    ProfileLevel,
    /// H.264 High AutoLevel 档位值。
    ProfileLevelH264HighAutoLevel,
    /// HEVC Main AutoLevel 档位值。
    ProfileLevelHevcMainAutoLevel,
    /// AllowFrameReordering（E1）。
    AllowFrameReordering,
    /// MaxKeyFrameInterval（无限 GOP）。
    MaxKeyFrameInterval,
    /// MaxKeyFrameIntervalDuration。
    MaxKeyFrameIntervalDuration,
    /// MaxFrameDelayCount（E3）。
    MaxFrameDelayCount,
    /// AverageBitRate。
    AverageBitRate,
    /// DataRateLimits（1 秒硬峰值码率上限 `1.35× ceiling`，严格低于核心层 Pacer `2.0×`）。
    DataRateLimits,
    /// ExpectedFrameRate。
    ExpectedFrameRate,
    /// Quality（感知质量提示，Optional/best-effort；见构造期真机实测注释）。
    Quality,
    /// PrioritizeEncodingSpeedOverQuality（预设微调）。
    PrioritizeEncodingSpeedOverQuality,
    /// MaximizePowerEfficiency（显式关闭省电降频）。
    MaximizePowerEfficiency,
    /// ColorPrimaries（显式写入 BT.709 VUI）。
    ColorPrimaries,
    /// TransferFunction（显式写入 BT.709 VUI）。
    TransferFunction,
    /// YCbCrMatrix（显式写入 BT.709 VUI，与 SCK 及 Metal shader 对齐）。
    YCbCrMatrix,
    /// 帧选项：ForceKeyFrame（按需 IDR）。
    ForceKeyFrame,
}

impl VtKey {
    /// 键名（错误信息与诊断用）。
    pub(super) fn name(self) -> &'static str {
        match self {
            VtKey::RealTime => "kVTCompressionPropertyKey_RealTime",
            VtKey::ProfileLevel => "kVTCompressionPropertyKey_ProfileLevel",
            VtKey::ProfileLevelH264HighAutoLevel => "kVTProfileLevel_H264_High_AutoLevel",
            VtKey::ProfileLevelHevcMainAutoLevel => "kVTProfileLevel_HEVC_Main_AutoLevel",
            VtKey::AllowFrameReordering => "kVTCompressionPropertyKey_AllowFrameReordering",
            VtKey::MaxKeyFrameInterval => "kVTCompressionPropertyKey_MaxKeyFrameInterval",
            VtKey::MaxKeyFrameIntervalDuration => {
                "kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration"
            }
            VtKey::MaxFrameDelayCount => "kVTCompressionPropertyKey_MaxFrameDelayCount",
            VtKey::AverageBitRate => "kVTCompressionPropertyKey_AverageBitRate",
            VtKey::DataRateLimits => "kVTCompressionPropertyKey_DataRateLimits",
            VtKey::ExpectedFrameRate => "kVTCompressionPropertyKey_ExpectedFrameRate",
            VtKey::Quality => "kVTCompressionPropertyKey_Quality",
            VtKey::PrioritizeEncodingSpeedOverQuality => {
                "kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality"
            }
            VtKey::MaximizePowerEfficiency => "kVTCompressionPropertyKey_MaximizePowerEfficiency",
            VtKey::ColorPrimaries => "kVTCompressionPropertyKey_ColorPrimaries",
            VtKey::TransferFunction => "kVTCompressionPropertyKey_TransferFunction",
            VtKey::YCbCrMatrix => "kVTCompressionPropertyKey_YCbCrMatrix",
            VtKey::ForceKeyFrame => "kVTEncodeFrameOptionKey_ForceKeyFrame",
        }
    }

    /// 读取对应的 CFString 常量。缺失视为安装损坏（这些常量自 macOS
    /// 10.8/10.9 起就存在，正常运行不可能拿不到）—— 此时返回 `Err`
    /// （错误经构造/编码路径上报），而不是 panic。
    pub(super) fn get(self) -> Result<&'static CFString, String> {
        // SAFETY: 只对 extern static 做一次读取（拿 CFString 引用，不写）；
        // 这些 SDK 常量在框架加载时初始化、永不释放，读取无数据竞争。
        let value = unsafe {
            match self {
                VtKey::RealTime => kVTCompressionPropertyKey_RealTime,
                VtKey::ProfileLevel => kVTCompressionPropertyKey_ProfileLevel,
                VtKey::ProfileLevelH264HighAutoLevel => kVTProfileLevel_H264_High_AutoLevel,
                VtKey::ProfileLevelHevcMainAutoLevel => kVTProfileLevel_HEVC_Main_AutoLevel,
                VtKey::AllowFrameReordering => kVTCompressionPropertyKey_AllowFrameReordering,
                VtKey::MaxKeyFrameInterval => kVTCompressionPropertyKey_MaxKeyFrameInterval,
                VtKey::MaxKeyFrameIntervalDuration => {
                    kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration
                }
                VtKey::MaxFrameDelayCount => kVTCompressionPropertyKey_MaxFrameDelayCount,
                VtKey::AverageBitRate => kVTCompressionPropertyKey_AverageBitRate,
                VtKey::DataRateLimits => kVTCompressionPropertyKey_DataRateLimits,
                VtKey::ExpectedFrameRate => kVTCompressionPropertyKey_ExpectedFrameRate,
                VtKey::Quality => kVTCompressionPropertyKey_Quality,
                VtKey::PrioritizeEncodingSpeedOverQuality => {
                    kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality
                }
                VtKey::MaximizePowerEfficiency => kVTCompressionPropertyKey_MaximizePowerEfficiency,
                VtKey::ColorPrimaries => kVTCompressionPropertyKey_ColorPrimaries,
                VtKey::TransferFunction => kVTCompressionPropertyKey_TransferFunction,
                VtKey::YCbCrMatrix => kVTCompressionPropertyKey_YCbCrMatrix,
                VtKey::ForceKeyFrame => kVTEncodeFrameOptionKey_ForceKeyFrame,
            }
        };
        value.ok_or_else(|| format!("VideoToolbox SDK 常量缺失: {}", self.name()))
    }
}

/// Darwin `RTLD_DEFAULT`（`<dlfcn.h>`），供运行期按需探测可选 VideoToolbox 属性键符号。
const RTLD_DEFAULT: *mut c_void = (-2isize) as *mut c_void;

// SAFETY: `dlsym` 为 libSystem 标准 C 运行时符号，跨全部支持的 macOS 13+ 版本可用。
extern "C" {
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
}

/// 通过 `dlsym(RTLD_DEFAULT, ...)` 运行期解析可选 `CFStringRef` 符号（避免硬链接 macOS 15+ 符号
/// 破坏 `minimumSystemVersion = 13.0` 兼容性）。
///
/// # Safety
/// `symbol` 必须是 VideoToolbox 导出的只读 `const CFStringRef` 全局常量符号名，且由可信静态表项提供。
unsafe fn lookup_optional_vt_cfstring(symbol: &'static CStr) -> Option<*const CFString> {
    // SAFETY: `symbol` 为以 `\0` 结尾的 `'static CStr`；VideoToolbox 已通过 `#[link]` 加载。
    // 若符号存在，其地址对应 `const CFStringRef` 全局变量，使用 `read_unaligned` 读出只读 `CFString` 指针。
    unsafe {
        let sym_addr = dlsym(RTLD_DEFAULT, symbol.as_ptr().cast::<c_char>());
        if sym_addr.is_null() {
            return None;
        }
        let cf_ptr = std::ptr::read_unaligned(sym_addr.cast::<*const CFString>());
        if cf_ptr.is_null() {
            None
        } else {
            Some(cf_ptr)
        }
    }
}

/// `kVTCompressionPropertyKey_MinAllowedFrameQP`（macOS 13.0+ 可选符号，缺失时返回 `None`）。
pub(crate) fn optional_min_allowed_frame_qp_key() -> Option<*const CFString> {
    static KEY: OnceLock<Option<usize>> = OnceLock::new();
    const SYM: &CStr = c"kVTCompressionPropertyKey_MinAllowedFrameQP";
    let cached = KEY.get_or_init(|| {
        // SAFETY: `kVTCompressionPropertyKey_MinAllowedFrameQP` 为 VideoToolbox `const CFStringRef` 导出符号。
        unsafe { lookup_optional_vt_cfstring(SYM) }.map(|p| p as usize)
    });
    cached.map(|addr| addr as *const CFString)
}

/// `kVTCompressionPropertyKey_SpatialAdaptiveQPLevel`（macOS 15.0+ 可选符号，缺失时返回 `None`）。
pub(crate) fn optional_spatial_adaptive_qp_level_key() -> Option<*const CFString> {
    static KEY: OnceLock<Option<usize>> = OnceLock::new();
    const SYM: &CStr = c"kVTCompressionPropertyKey_SpatialAdaptiveQPLevel";
    let cached = KEY.get_or_init(|| {
        // SAFETY: `kVTCompressionPropertyKey_SpatialAdaptiveQPLevel` 为 VideoToolbox `const CFStringRef` 导出符号。
        unsafe { lookup_optional_vt_cfstring(SYM) }.map(|p| p as usize)
    });
    cached.map(|addr| addr as *const CFString)
}

/// `kVTCompressionPropertyKey_AllowOpenGOP`（macOS 10.14+ 可选符号，缺失时返回 `None`）。
pub(crate) fn optional_allow_open_gop_key() -> Option<*const CFString> {
    static KEY: OnceLock<Option<usize>> = OnceLock::new();
    const SYM: &CStr = c"kVTCompressionPropertyKey_AllowOpenGOP";
    let cached = KEY.get_or_init(|| {
        // SAFETY: `kVTCompressionPropertyKey_AllowOpenGOP` 为 VideoToolbox `const CFStringRef` 导出符号。
        unsafe { lookup_optional_vt_cfstring(SYM) }.map(|p| p as usize)
    });
    cached.map(|addr| addr as *const CFString)
}

// ─────────────────────────────────────────────────────────────────────────────
// 输出邮箱：回调线程 → 等待线程
// ─────────────────────────────────────────────────────────────────────────────

/// 一次编码的结果状态。回调写入，等待线程消费。
pub(super) enum CallbackState {
    /// 尚无输出。
    Empty,
    /// 输出就绪（回调里已 retain +1 的 sample buffer）。
    Ready(CFRetained<CMSampleBuffer>),
    /// 编码失败（status != 0，或成功但没有任何输出）。
    Failed(OSStatus),
    /// 编码器主动丢帧（`kVTEncodeInfo_FrameDropped`，RealTime 过载时出现）。
    Dropped,
}

/// 回调与等待线程共享的邮箱（同时服务同步 `encode` 与 2-deep 流水线编码）。
pub(super) struct SharedState {
    pub(super) sync: CallbackState,
    pub(super) pipelined: std::collections::VecDeque<(usize, CallbackState)>,
    /// 会话已进入销毁流程：迟到回调持锁看到 `true` 后直接放弃写入并返回，不唤醒等待方。
    pub(super) closed: bool,
}

/// 回调与等待线程共享的邮箱。
pub(super) struct Shared {
    pub(super) state: Mutex<SharedState>,
    pub(super) cond: Condvar,
}

// SAFETY: Shared 的全部可变访问都在 state 这个 Mutex 里；CallbackState 持有
// 的 CF 对象（CMSampleBuffer）本身线程安全（retain/release 线程安全，
// 且我们从不并发读取其内容——只在持有锁的线程上提取）。
unsafe impl Send for Shared {}
// SAFETY: 同上——Sync 的共享前提是所有访问都在 Mutex 内，CF 对象的
// retain/release 本身线程安全。
unsafe impl Sync for Shared {}

/// 锁状态邮箱（容忍中毒：回调线程绝不 panic，中毒只可能来自等待线程的
/// bug，此时继续消费状态比 panic 传播更安全）。压缩与解码两个邮箱共用。
pub(super) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// VT 压缩输出回调。运行在 VideoToolbox 内部队列上：只 retain + 投递邮箱，
/// 绝不做重活、绝不 panic（跨 C 边界 unwind 是未定义行为）。
pub(super) unsafe extern "C" fn vt_output_callback(
    output_callback_refcon: *mut c_void,
    source_frame_refcon: *mut c_void,
    status: OSStatus,
    info_flags: u32,
    sample_buffer: *mut CMSampleBuffer,
) {
    #[cfg(test)]
    latency_diag::mark_callback();
    // SAFETY: refcon 是会话创建时传入的 `Arc::as_ptr(&shared)`，指向
    // CompressionSession.shared 的堆内层分配。存活期由 CompressionSession
    // 或其异步销毁线程持有的 Arc 克隆保证：
    // - 正常路径：先 Invalidate（不再有新回调）→ 锁屏障（等在途回调离开临界区）→ CFRelease → 释放 Arc；
    // - 超时分离：分离的销毁线程持续持有 Arc 直到 OS 解锁并完成 Invalidate/CFRelease；
    // - 并发上限 / spawn 失败：刻意 `mem::forget` Arc 守住零 UAF 底线。
    // 因此这里的解引用不可能悬垂。
    let shared = unsafe { &*(output_callback_refcon as *const Shared) };
    let state = if status == 0 {
        match NonNull::new(sample_buffer) {
            Some(sb) => {
                // SAFETY: 回调契约保证 sample_buffer 在回调期间有效；
                // retain(+1) 升级为自有引用，随邮箱状态移动/释放。
                CallbackState::Ready(unsafe { CFRetained::retain(sb) })
            }
            None if info_flags & K_VTENCODE_INFO_FRAME_DROPPED != 0 => CallbackState::Dropped,
            None => CallbackState::Failed(0),
        }
    } else {
        CallbackState::Failed(status)
    };
    let mut guard = lock(&shared.state);
    if guard.closed {
        drop(guard);
        drop(state);
        return;
    }
    if source_frame_refcon.is_null() {
        guard.sync = state;
    } else {
        guard
            .pipelined
            .push_back((source_frame_refcon as usize, state));
    }
    drop(guard);
    shared.cond.notify_one();
}

/// 拥有型 CVPixelBuffer（`CVPixelBufferCreate` +1），供 E6 自检与真机测试。
pub(crate) struct TestPixelBuffer(CFRetained<CVPixelBuffer>);

impl TestPixelBuffer {
    /// 不透明句柄（与 SCK 交付给 [`rc_capture::FrameTexture::CVPixelBuffer`]
    /// 的形态一致）。
    pub(crate) fn as_opaque_ptr(&self) -> *mut c_void {
        CFRetained::as_ptr(&self.0).as_ptr().cast()
    }
}

/// 创建一块内容未定义（无需初始化，编码只验证会话可用性）的 '420v' 像素缓冲。
///
/// 注意：这里**不** LockBaseAddress 写内容——零拷贝路径不碰 CPU 像素。
pub(crate) fn make_pixel_buffer(width: u32, height: u32) -> Result<TestPixelBuffer, String> {
    let mut out: *mut CVPixelBuffer = std::ptr::null_mut();
    // SAFETY: out 是合法出参（addr_of_mut 规避 &mut 别名）；分配器与属性
    // 传 None 合法（使用系统默认分配器、无附加属性）。NonNull::from 对
    // 栈上 &mut 是无条件非空的（不可能 panic）。
    let status = unsafe {
        CVPixelBufferCreate(
            None,
            width as usize,
            height as usize,
            PIXEL_FORMAT_420V,
            None,
            // SAFETY: &mut out 是本栈帧上的唯一可变借用，满足 NonNull 出参要求；
            // CVPixelBufferCreate 同步返回后借用即结束。
            NonNull::from(&mut out),
        )
    };
    if status != 0 {
        return Err(format!(
            "CVPixelBufferCreate({width}x{height}) 失败: CVReturn {status}"
        ));
    }
    match NonNull::new(out) {
        // SAFETY: Create 成功后 out 是 +1 所有权引用（CM_RETURNS_RETAINED_PARAMETER）。
        Some(ptr) => Ok(TestPixelBuffer(unsafe { CFRetained::from_raw(ptr) })),
        None => Err("CVPixelBufferCreate 成功但返回空缓冲".to_string()),
    }
}

/// `(width, height)`。句柄校验（尺寸核对、M9 防线）用（省略无用的 pixel format 查询）。
#[inline]
pub(crate) fn pixel_buffer_dimensions(ptr: *mut c_void) -> (u32, u32) {
    // SAFETY: 调用方（lib.rs::encode）已校验句柄非空，且处在 FrameTexture
    // 的存活窗口内（下一次采集前有效），这里只做同步读取。
    let buffer = unsafe { &*(ptr as *const CVPixelBuffer) };
    (
        CVPixelBufferGetWidth(buffer) as u32,
        CVPixelBufferGetHeight(buffer) as u32,
    )
}

/// 属性设置结果检查：OSStatus 0 = 成功。
pub(super) fn check_status(status: OSStatus, label: &str) -> Result<(), String> {
    if status == 0 {
        return Ok(());
    }
    let hint = if status == K_VT_PROPERTY_NOT_SUPPORTED_ERR {
        "（属性不被当前编码器支持）"
    } else {
        ""
    };
    Err(format!("设置 {label} 失败: OSStatus {status}{hint}"))
}

/// 构造编码器规格字典（`RequireHardwareAcceleratedVideoEncoder` + `EnableLowLatencyRateControl`）。
///
/// 当 `require_hardware == true` 时强制要求硬件编码器（传 null 规格时 VT 只是「优先」硬件，
/// 个别系统状态下仍可能静默落回软件编码器；显式设置可保证硬件不可用即构造失败）；
/// 仅当 H.264 末位软件兼容兜底传入 `require_hardware == false` 时，省略强制硬件键以允许系统软件编码器。
/// 当 `low_latency_rc == true` 时同时开启 VideoToolbox 低延迟码控模式。常量缺失（安装损坏）返回 `Err`。
pub(super) fn encoder_specification_dictionary_with_hw(
    require_hardware: bool,
    low_latency_rc: bool,
) -> Result<CFRetained<CFDictionary>, String> {
    // SAFETY: 只对 extern static 做一次读取（拿 CFString 引用，不写）；
    // SDK 常量在框架加载时初始化、永不释放，读取无数据竞争。
    let (req_hw_key, low_latency_key) = unsafe {
        (
            kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder,
            kVTVideoEncoderSpecification_EnableLowLatencyRateControl,
        )
    };
    let low_latency_key = low_latency_key.ok_or_else(|| {
        "VideoToolbox SDK 常量缺失: kVTVideoEncoderSpecification_EnableLowLatencyRateControl"
            .to_string()
    })?;
    let llrc = CFBoolean::new(low_latency_rc);
    if !require_hardware {
        let keys = [low_latency_key as *const CFString as *const c_void];
        let values = [llrc as *const CFBoolean as *const c_void];
        // SAFETY: keys/values 指向栈上数组的 1 个合法指针；key 为静态 SDK CFString，
        // value 为不可变单例 CFBoolean，CFDictionary 回调正确且长度为 1。
        let dict = unsafe {
            CFDictionary::new(
                None,
                keys.as_ptr() as *mut *const c_void,
                values.as_ptr() as *mut *const c_void,
                1,
                &kCFTypeDictionaryKeyCallBacks,
                &kCFTypeDictionaryValueCallBacks,
            )
        };
        return dict
            .ok_or_else(|| "创建编码器规格字典（EnableLowLatencyRateControl）失败".to_string());
    }
    let req_hw_key = req_hw_key.ok_or_else(|| {
        "VideoToolbox SDK 常量缺失: kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder"
            .to_string()
    })?;
    let hw = CFBoolean::new(true);
    let keys = [
        req_hw_key as *const CFString as *const c_void,
        low_latency_key as *const CFString as *const c_void,
    ];
    let values = [
        hw as *const CFBoolean as *const c_void,
        llrc as *const CFBoolean as *const c_void,
    ];
    // SAFETY: keys/values 指向栈上数组的 2 个合法指针；key 为 SDK 常量
    // CFString、hw/llrc 为不可变单例 CFBoolean，CF 类型回调（retain/release）
    // 对二者均正确，条目数与数组长度一致。
    let dict = unsafe {
        CFDictionary::new(
            None,
            keys.as_ptr() as *mut *const c_void,
            values.as_ptr() as *mut *const c_void,
            2,
            &kCFTypeDictionaryKeyCallBacks,
            &kCFTypeDictionaryValueCallBacks,
        )
    };
    dict.ok_or_else(|| {
        "创建编码器规格字典（RequireHardware + EnableLowLatencyRateControl）失败".to_string()
    })
}

/// 构造一次性 `kVTEncodeFrameOptionKey_ForceKeyFrame = true` 帧选项字典。
pub(super) fn force_keyframe_dictionary() -> Result<CFRetained<CFDictionary>, EncodeError> {
    let key = VtKey::ForceKeyFrame.get().map_err(EncodeError::Failed)?;
    let value = CFBoolean::new(true);
    let keys = [key as *const CFString as *const c_void];
    let values = [value as *const CFBoolean as *const c_void];
    // SAFETY: keys/values 指向栈上数组的 1 个合法指针；key 为 SDK 常量
    // CFString、value 为不可变单例 CFBoolean，CF 类型回调（retain/release）
    // 对二者均正确。
    let dict = unsafe {
        CFDictionary::new(
            None,
            keys.as_ptr() as *mut *const c_void,
            values.as_ptr() as *mut *const c_void,
            1,
            &kCFTypeDictionaryKeyCallBacks,
            &kCFTypeDictionaryValueCallBacks,
        )
    };
    dict.ok_or_else(|| EncodeError::Failed("创建 ForceKeyFrame 帧选项字典失败".to_string()))
}
