//! ScreenCaptureKit 单应用音频采集后端（`SCContentFilter::initWithDisplay_includingApplications_exceptingWindows`）。
//!
//! 适用于不静音宿主机、macOS < 14.2、或 CoreAudio Process Tap 未授权/全零回退场景；
//! 复用既有屏幕录制 TCC 权限，排除自身进程 PID，视频配置压至最小 `2×2 @ 1fps`，
//! 音频固定 48 kHz 立体声。
//!
//! SCK 单应用过滤机制参考自 MIT 协议开源项目
//! [onekb/OpenUU](https://github.com/onekb/OpenUU)（`HostAudioStreamer.swift`,
//! `Copyright (c) 2026 onekb`）。

#![allow(unsafe_code)]
#![deny(clippy::undocumented_unsafe_blocks)]
#![deny(missing_docs)]

use std::ffi::c_void;
use std::ptr::{self, NonNull};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{define_class, msg_send, AnyThread, DefinedClass};
use objc2_core_media::{CMSampleBuffer, CMTime, CMTimeFlags};
use objc2_foundation::{NSArray, NSError, NSObject, NSObjectProtocol};
use objc2_screen_capture_kit::{
    SCContentFilter, SCDisplay, SCRunningApplication, SCShareableContent, SCStream,
    SCStreamConfiguration, SCStreamDelegate, SCStreamOutput, SCStreamOutputType, SCWindow,
};

use rc_audio::codec::{DEFAULT_CHANNELS, DEFAULT_SAMPLE_RATE};
use rc_audio::AppAudioFilter;

use super::hal_helpers::expand_pid_tree;
use super::{bundle_id_matches, extract_stereo_f32_from_buffers, AppAudioShared, RawPcmSpec};

const K_AUDIO_FORMAT_LINEAR_PCM: u32 = u32::from_be_bytes(*b"lpcm");
const K_AUDIO_FORMAT_FLAG_IS_FLOAT: u32 = 1 << 0;
const K_AUDIO_FORMAT_FLAG_IS_BIG_ENDIAN: u32 = 1 << 1;
const K_AUDIO_FORMAT_FLAG_IS_SIGNED_INTEGER: u32 = 1 << 2;
const K_AUDIO_FORMAT_FLAG_IS_NON_INTERLEAVED: u32 = 1 << 5;
const K_CM_SAMPLE_BUFFER_FLAG_ASSURE_16_BYTE_ALIGNMENT: u32 = 1 << 0;

mod raw {
    use std::ffi::c_void;

    pub type OSStatus = i32;

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct AudioStreamBasicDescription {
        pub m_sample_rate: f64,
        pub m_format_id: u32,
        pub m_format_flags: u32,
        pub m_bytes_per_packet: u32,
        pub m_frames_per_packet: u32,
        pub m_bytes_per_frame: u32,
        pub m_channels_per_frame: u32,
        pub m_bits_per_channel: u32,
        pub m_reserved: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct AudioBuffer {
        pub m_number_channels: u32,
        pub m_data_byte_size: u32,
        pub m_data: *mut c_void,
    }

    #[repr(C)]
    pub struct AudioBufferList {
        pub m_number_buffers: u32,
        pub m_buffers: [AudioBuffer; 1],
    }

    #[link(name = "CoreMedia", kind = "framework")]
    extern "C" {
        pub fn CMSampleBufferGetFormatDescription(sbuf: *const c_void) -> *const c_void;

        pub fn CMAudioFormatDescriptionGetStreamBasicDescription(
            desc: *const c_void,
        ) -> *const AudioStreamBasicDescription;

        pub fn CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
            sbuf: *const c_void,
            buffer_list_size_needed_out: *mut usize,
            buffer_list_out: *mut AudioBufferList,
            buffer_list_size: usize,
            block_buffer_structure_allocator: *const c_void,
            block_buffer_block_allocator: *const c_void,
            flags: u32,
            block_buffer_out: *mut *const c_void,
        ) -> OSStatus;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        pub fn CFRelease(cf: *const c_void);
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        pub fn CGMainDisplayID() -> u32;
    }
}

struct RetainedCf(*const c_void);

impl Drop for RetainedCf {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` 是由 CoreMedia Create/Retain 规则返回的非空 CF 对象，仅释放一次。
            unsafe { raw::CFRelease(self.0) };
        }
    }
}

struct SckAppHandlerIvars {
    shared: Arc<AppAudioShared>,
    scratch: Mutex<(Vec<f32>, Vec<f32>)>,
}

define_class!(
    // SAFETY:
    // - 超类 NSObject 无额外子类化约束；
    // - 不实现自定义 Drop；
    // - ivars 为 `Arc<AppAudioShared>` 与 `Mutex<(Vec<f32>, Vec<f32>)>`，线程安全。
    #[unsafe(super(NSObject))]
    #[name = "RcAppAudioSckStreamHandler"]
    #[ivars = SckAppHandlerIvars]
    struct RcAppAudioSckStreamHandler;

    unsafe impl NSObjectProtocol for RcAppAudioSckStreamHandler {}

    unsafe impl SCStreamOutput for RcAppAudioSckStreamHandler {
        #[allow(non_snake_case)]
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        unsafe fn stream_didOutputSampleBuffer_ofType(
            &self,
            _stream: &SCStream,
            sample_buffer: &CMSampleBuffer,
            r#type: SCStreamOutputType,
        ) {
            if r#type != SCStreamOutputType::Audio {
                return;
            }
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let mut guard = self
                    .ivars()
                    .scratch
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let (ref mut left, ref mut right) = *guard;
                if let Some(sample_rate) =
                    decode_sample_buffer_to_stereo_f32(sample_buffer, left, right)
                {
                    if !left.is_empty() {
                        self.ivars().shared.ingest_stereo_f32(
                            left,
                            right,
                            sample_rate,
                            false,
                            true,
                        );
                    }
                }
            }));
        }
    }

    unsafe impl SCStreamDelegate for RcAppAudioSckStreamHandler {
        #[allow(non_snake_case)]
        #[unsafe(method(stream:didStopWithError:))]
        unsafe fn stream_didStopWithError(&self, _stream: &SCStream, error: &NSError) {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                eprintln!(
                    "[rc-audio-macos] SCK app audio stream stopped with error: {}",
                    error.localizedDescription()
                );
                self.ivars().shared.mark_backend_stopped();
            }));
        }
    }
);

impl RcAppAudioSckStreamHandler {
    fn new(shared: Arc<AppAudioShared>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(SckAppHandlerIvars {
            shared,
            scratch: Mutex::new((Vec::with_capacity(2048), Vec::with_capacity(2048))),
        });
        // SAFETY: 新分配实例调用超类 `init` 返回 +1 `Retained`。
        unsafe { msg_send![super(this), init] }
    }
}

unsafe fn audio_buffers_from_storage(abl_storage: &[usize]) -> Option<&[raw::AudioBuffer]> {
    let storage_bytes = abl_storage
        .len()
        .checked_mul(std::mem::size_of::<usize>())?;
    if storage_bytes < std::mem::size_of::<raw::AudioBufferList>() {
        return None;
    }
    let base_ptr = abl_storage.as_ptr().cast::<u8>();
    let abl_ptr = base_ptr.cast::<raw::AudioBufferList>();
    // SAFETY: `storage_bytes >= size_of::<AudioBufferList>()`，调用方保证头字段已初始化。
    let num_buffers = unsafe { ptr::addr_of!((*abl_ptr).m_number_buffers).read() } as usize;
    // SAFETY: `m_buffers` 位于同一结构体分配内。
    let buffers_offset =
        unsafe { (ptr::addr_of!((*abl_ptr).m_buffers) as usize).checked_sub(abl_ptr as usize)? };
    let elem_bytes = num_buffers.checked_mul(std::mem::size_of::<raw::AudioBuffer>())?;
    let required_bytes = buffers_offset.checked_add(elem_bytes)?;
    if required_bytes > storage_bytes {
        return None;
    }
    // SAFETY: `buffers_offset` 已校验在 `abl_storage` 范围内且满足对齐。
    let first_buf_ptr = unsafe { base_ptr.add(buffers_offset).cast::<raw::AudioBuffer>() };
    // SAFETY: 已校验切片长度在有效初始化内存范围内。
    Some(unsafe { std::slice::from_raw_parts(first_buf_ptr, num_buffers) })
}

fn decode_sample_buffer_to_stereo_f32(
    sample_buffer: &CMSampleBuffer,
    left_out: &mut Vec<f32>,
    right_out: &mut Vec<f32>,
) -> Option<f64> {
    left_out.clear();
    right_out.clear();
    let sbuf_ptr = ptr::addr_of!(*sample_buffer).cast::<c_void>();

    // SAFETY: `sbuf_ptr` 在回调期间指向有效的 `CMSampleBuffer`。
    let fmt_desc = unsafe { raw::CMSampleBufferGetFormatDescription(sbuf_ptr) };
    if fmt_desc.is_null() {
        return None;
    }
    // SAFETY: `fmt_desc` 在 `sample_buffer` 存活期内有效。
    let asbd_ptr = unsafe { raw::CMAudioFormatDescriptionGetStreamBasicDescription(fmt_desc) };
    if asbd_ptr.is_null() {
        return None;
    }
    // SAFETY: `asbd_ptr` 指向 CoreMedia 管理的只读 `AudioStreamBasicDescription`。
    let asbd = unsafe { *asbd_ptr };
    if asbd.m_format_id != K_AUDIO_FORMAT_LINEAR_PCM || asbd.m_channels_per_frame == 0 {
        return None;
    }
    let spec = RawPcmSpec {
        sample_rate: asbd.m_sample_rate,
        is_float: (asbd.m_format_flags & K_AUDIO_FORMAT_FLAG_IS_FLOAT) != 0,
        is_signed_int: (asbd.m_format_flags & K_AUDIO_FORMAT_FLAG_IS_SIGNED_INTEGER) != 0,
        is_non_interleaved: (asbd.m_format_flags & K_AUDIO_FORMAT_FLAG_IS_NON_INTERLEAVED) != 0,
        is_big_endian: (asbd.m_format_flags & K_AUDIO_FORMAT_FLAG_IS_BIG_ENDIAN) != 0,
        channels: asbd.m_channels_per_frame,
        bits_per_channel: asbd.m_bits_per_channel,
    };

    let mut size_needed: usize = 0;
    // SAFETY: 首次传 null 查询 `AudioBufferList` 所需字节数。
    let size_status = unsafe {
        raw::CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
            sbuf_ptr,
            &mut size_needed,
            ptr::null_mut(),
            0,
            ptr::null(),
            ptr::null(),
            0,
            ptr::null_mut(),
        )
    };
    if size_status != 0 || size_needed < std::mem::size_of::<raw::AudioBufferList>() {
        return None;
    }

    const STACK_ABL_WORDS: usize = 16;
    let word_size = std::mem::size_of::<usize>();
    let word_count = size_needed.div_ceil(word_size);
    let mut stack_abl = [0usize; STACK_ABL_WORDS];
    let mut heap_abl = Vec::new();
    let abl_storage: &mut [usize] = if word_count <= STACK_ABL_WORDS {
        &mut stack_abl[..word_count]
    } else {
        heap_abl.resize(word_count, 0);
        &mut heap_abl[..word_count]
    };
    let alloc_bytes = word_count * word_size;
    let abl_ptr = abl_storage.as_mut_ptr().cast::<raw::AudioBufferList>();

    let mut block_buffer_raw: *const c_void = ptr::null();
    // SAFETY: `abl_ptr` 指向满足对齐且长度 `>= size_needed` 的缓冲区；`block_buffer_raw` 随后由 `RetainedCf` 管理。
    let get_status = unsafe {
        raw::CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
            sbuf_ptr,
            ptr::null_mut(),
            abl_ptr,
            alloc_bytes,
            ptr::null(),
            ptr::null(),
            K_CM_SAMPLE_BUFFER_FLAG_ASSURE_16_BYTE_ALIGNMENT,
            &mut block_buffer_raw,
        )
    };
    let _block_guard = RetainedCf(block_buffer_raw);
    if get_status != 0 {
        return None;
    }

    // SAFETY: `get_status == 0` 保证 `abl_storage` 已填充有效 `AudioBufferList`。
    let audio_buffers = unsafe { audio_buffers_from_storage(abl_storage) }?;
    let mut slices = Vec::with_capacity(audio_buffers.len());
    for ab in audio_buffers {
        if !ab.m_data.is_null() && ab.m_data_byte_size > 0 {
            // SAFETY: `ab.m_data` 在 `_block_guard` 存活期内有效。
            let slice = unsafe {
                std::slice::from_raw_parts(ab.m_data.cast::<u8>(), ab.m_data_byte_size as usize)
            };
            slices.push(slice);
        }
    }
    extract_stereo_f32_from_buffers(&slices, spec, left_out, right_out);
    Some(spec.sample_rate)
}

fn fetch_display_and_matching_apps(
    filter: &AppAudioFilter,
    timeout: Duration,
) -> Result<(Retained<SCDisplay>, Retained<NSArray<SCRunningApplication>>), String> {
    let (tx, rx) = std::sync::mpsc::channel();
    let block = block2::RcBlock::new(
        move |content: *mut SCShareableContent, error: *mut NSError| {
            let result = if !error.is_null() {
                // SAFETY: 回调期间 `error` 有效。
                Err(unsafe { &*error }.localizedDescription().to_string())
            } else {
                match NonNull::new(content) {
                    Some(ptr) => {
                        // SAFETY: 回调期间 `content` 有效，`retain` 升级为 +1 所有权。
                        unsafe { Retained::retain(ptr.as_ptr()) }
                            .ok_or_else(|| "retain SCShareableContent failed".to_string())
                    }
                    None => Err("SCShareableContent returned null".to_string()),
                }
            };
            let _ = tx.send(result);
        },
    );

    // SAFETY: completion handler block 签名与 ObjC 方法声明匹配。
    unsafe {
        SCShareableContent::getShareableContentExcludingDesktopWindows_onScreenWindowsOnly_completionHandler(
            false,
            false,
            &block,
        );
    }

    let content = rx
        .recv_timeout(timeout)
        .map_err(|_| "timed out fetching SCShareableContent for app audio".to_string())??;

    // SAFETY: `CGMainDisplayID` 为无参纯查询。
    let main_display_id = unsafe { raw::CGMainDisplayID() };
    // SAFETY: `displays` 为纯属性 getter。
    let displays = unsafe { content.displays() }.to_vec();
    let display = displays
        .iter()
        .find(|d| {
            // SAFETY: `displayID` 为纯属性 getter。
            unsafe { d.displayID() == main_display_id }
        })
        .cloned()
        .or_else(|| displays.into_iter().next())
        .ok_or_else(|| "no shareable display found for SCK app audio".to_string())?;

    let my_pid = std::process::id() as i32;
    let matching_pids = expand_pid_tree(&filter.pids);

    // SAFETY: `applications` 为纯属性 getter。
    let all_apps = unsafe { content.applications() }.to_vec();
    let matched: Vec<Retained<SCRunningApplication>> = all_apps
        .into_iter()
        .filter(|app| {
            // SAFETY: `processID` 与 `bundleIdentifier` 为纯只读属性 getter。
            let pid = unsafe { app.processID() };
            if pid == my_pid {
                return false;
            }
            if matching_pids.contains(&pid) {
                return true;
            }
            // SAFETY: `bundleIdentifier` 返回有效 `NSString`。
            let bid = unsafe { app.bundleIdentifier() }.to_string();
            bundle_id_matches(&bid, &filter.app_ids)
        })
        .collect();

    if matched.is_empty() {
        return Err("no matching running applications found for SCK app audio".to_string());
    }

    let matched_array = NSArray::from_retained_slice(&matched);
    Ok((display, matched_array))
}

/// SCK 单应用纯音频采集引擎。
pub(crate) struct SckAppAudioEngine {
    stream: Retained<SCStream>,
    _handler: Retained<RcAppAudioSckStreamHandler>,
    _queue: dispatch2::DispatchRetained<dispatch2::DispatchQueue>,
    stopped: bool,
}

// SAFETY: `SckAppAudioEngine` 仅以独占所有权随 `MacOsAppAudioCapture` 跨线程移动，
// 对外方法通过 `&mut self` 串行访问，ObjC 释放线程安全。
unsafe impl Send for SckAppAudioEngine {}

impl SckAppAudioEngine {
    pub(crate) fn start(
        filter: &AppAudioFilter,
        shared: Arc<AppAudioShared>,
    ) -> Result<Self, String> {
        let (display, target_apps) =
            fetch_display_and_matching_apps(filter, Duration::from_secs(3))?;
        let empty_windows: Retained<NSArray<SCWindow>> = NSArray::new();

        // SAFETY: `alloc` + `initWithDisplay:includingApplications:exceptingWindows:` 标准构造。
        let sc_filter = unsafe {
            let allocated = SCContentFilter::alloc();
            SCContentFilter::initWithDisplay_includingApplications_exceptingWindows(
                allocated,
                &display,
                &target_apps,
                &empty_windows,
            )
        };

        // SAFETY: `SCStreamConfiguration::new` 及各属性 setter 均为官方标准配置接口。
        let config = unsafe {
            let cfg = SCStreamConfiguration::new();
            cfg.setCapturesAudio(true);
            cfg.setExcludesCurrentProcessAudio(true);
            cfg.setSampleRate(DEFAULT_SAMPLE_RATE as isize);
            cfg.setChannelCount(isize::from(DEFAULT_CHANNELS));
            cfg.setWidth(2);
            cfg.setHeight(2);
            cfg.setShowsCursor(false);
            cfg.setQueueDepth(3);
            cfg.setMinimumFrameInterval(CMTime {
                value: 1,
                timescale: 1,
                flags: CMTimeFlags::Valid,
                epoch: 0,
            });
            cfg
        };

        let handler = RcAppAudioSckStreamHandler::new(Arc::clone(&shared));
        // SAFETY: `sc_filter`、`config`、`handler` 有效，结构体字段顺序保证 `stream` 先于 `handler` 释放。
        let stream = unsafe {
            let allocated = SCStream::alloc();
            SCStream::initWithFilter_configuration_delegate(
                allocated,
                &sc_filter,
                &config,
                Some(ProtocolObject::from_ref(&*handler)),
            )
        };

        let attr = dispatch2::DispatchQueueAttr::with_qos_class(
            dispatch2::DispatchQueueAttr::SERIAL,
            dispatch2::DispatchQoS::UserInteractive,
            0,
        );
        let queue = dispatch2::DispatchQueue::new("rc.audio.sck.app_capture", Some(&attr));

        // SAFETY: 仅注册音频输出到串行队列。
        unsafe {
            stream
                .addStreamOutput_type_sampleHandlerQueue_error(
                    ProtocolObject::from_ref(&*handler),
                    SCStreamOutputType::Audio,
                    Some(&queue),
                )
                .map_err(|e| {
                    format!(
                        "addStreamOutput(Audio) for app audio failed: {}",
                        e.localizedDescription()
                    )
                })?;
        }

        let (start_tx, start_rx) = std::sync::mpsc::channel();
        let start_block = block2::RcBlock::new(move |error: *mut NSError| {
            let err_msg = if error.is_null() {
                None
            } else {
                // SAFETY: 回调期间 `error` 有效。
                Some(unsafe { &*error }.localizedDescription().to_string())
            };
            let _ = start_tx.send(err_msg);
        });
        // SAFETY: block 签名与 `startCaptureWithCompletionHandler:` 匹配。
        unsafe { stream.startCaptureWithCompletionHandler(Some(&start_block)) };

        match start_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(None) => {}
            Ok(Some(msg)) => {
                return Err(format!("SCStream app audio startCapture failed: {msg}"));
            }
            Err(_) => {
                // SAFETY: 超时后显式停止避免后台流泄漏。
                unsafe { stream.stopCaptureWithCompletionHandler(None) };
                return Err("timed out waiting for SCStream app audio startCapture".to_string());
            }
        }

        Ok(Self {
            stream,
            _handler: handler,
            _queue: queue,
            stopped: false,
        })
    }

    pub(crate) fn stop(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;
        // SAFETY: 官方无回调停止接口。
        unsafe { self.stream.stopCaptureWithCompletionHandler(None) };
    }
}

impl Drop for SckAppAudioEngine {
    fn drop(&mut self) {
        self.stop();
    }
}
