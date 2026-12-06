//! macOS 14.2+ CoreAudio Process Tap 单应用音频采集后端（`CATapMutedWhenTapped`）。
//!
//! - 使用 `CATapDescription::initStereoMixdownOfProcesses:` + `CATapMutedWhenTapped` + 私有
//!   `AudioHardwareCreateAggregateDevice` + `AudioDeviceCreateIOProcIDWithBlock` 捕获指定进程树
//!   输出音频并在硬件层仅静音目标应用；
//! - 监听 `kAudioHardwarePropertyProcessObjectList` 在 App/Helper 首次出声或新子进程发声时懒激活/重建，
//!   监听 `kAudioHardwarePropertyDefaultOutputDevice` / `kAudioDevicePropertyNominalSampleRate` /
//!   `kAudioDevicePropertyStreamFormat` 实时适配采样率并重采样至 48 kHz 立体声 `i16`；
//! - 严格遵循 `Drop` 销毁顺序：停 IOProc → 销毁 IOProc → `AudioHardwareDestroyAggregateDevice` →
//!   `AudioHardwareDestroyProcessTap`；绝不调用 `macos_host_mute`。
//!
//! CoreAudio Process Tap 机制参考自 MIT 协议开源项目
//! [onekb/OpenUU](https://github.com/onekb/OpenUU)（`HostAudioStreamer.swift`,
//! `Copyright (c) 2026 onekb`）。

#![allow(unsafe_code)]
#![deny(clippy::undocumented_unsafe_blocks)]
#![deny(missing_docs)]

use std::ffi::{c_void, CStr};
use std::ptr;
use std::sync::atomic::{fence, AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use block2::RcBlock;
use objc2::msg_send;
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject};
use objc2_foundation::{NSArray, NSDictionary, NSNumber, NSString};

use rc_audio::AppAudioFilter;

use super::hal_helpers::{
    extract_abl_slices_into, raw, read_nominal_sample_rate, read_object_cfstring,
    read_process_is_running_output, read_stream_asbd, resolve_matching_audio_process_objects,
    resolve_tap_symbols, AudioBufferList, AudioDeviceIOProcID, AudioObjectID,
    AudioObjectPropertyAddress, AudioStreamBasicDescription, OSStatus, TapSymbols,
    K_AUDIO_DEVICE_PROPERTY_NOMINAL_SAMPLE_RATE, K_AUDIO_DEVICE_PROPERTY_STREAM_FORMAT,
    K_AUDIO_FORMAT_FLAG_IS_BIG_ENDIAN, K_AUDIO_FORMAT_FLAG_IS_FLOAT,
    K_AUDIO_FORMAT_FLAG_IS_NON_INTERLEAVED, K_AUDIO_FORMAT_FLAG_IS_SIGNED_INTEGER,
    K_AUDIO_HARDWARE_PROPERTY_DEFAULT_OUTPUT_DEVICE, K_AUDIO_HARDWARE_PROPERTY_PROCESS_OBJECT_LIST,
    K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN, K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
    K_AUDIO_OBJECT_PROPERTY_SCOPE_INPUT, K_AUDIO_OBJECT_SYSTEM_OBJECT, K_AUDIO_OBJECT_UNKNOWN,
    K_AUDIO_TAP_PROPERTY_UID,
};
use super::{extract_stereo_f32_from_buffers_no_alloc, AppAudioShared, RawPcmSpec};

const CATAP_MUTED_WHEN_TAPPED: isize = 2;

/// RT 回调预分配的立体声暂存容量（帧数），单次 CoreAudio IOProc 绝不触发堆扩容。
const RT_SCRATCH_CAPACITY_FRAMES: usize = 8_192;

/// 无锁顺序锁（Seqlock）快照：后台线程更新 ASBD，RT IOProc 非阻塞只读，零锁竞争零堆分配。
pub(crate) struct AtomicAsbdSnapshot {
    seq: AtomicU64,
    sample_rate_bits: AtomicU64,
    format_flags: AtomicU32,
    channels: AtomicU32,
    bits_per_channel: AtomicU32,
}

impl AtomicAsbdSnapshot {
    pub(crate) fn new(asbd: AudioStreamBasicDescription) -> Self {
        Self {
            seq: AtomicU64::new(0),
            sample_rate_bits: AtomicU64::new(asbd.m_sample_rate.to_bits()),
            format_flags: AtomicU32::new(asbd.m_format_flags),
            channels: AtomicU32::new(asbd.m_channels_per_frame),
            bits_per_channel: AtomicU32::new(asbd.m_bits_per_channel),
        }
    }

    /// 仅由单一后台管理线程调用更新格式快照。
    pub(crate) fn store(&self, asbd: AudioStreamBasicDescription) {
        self.seq.fetch_add(1, Ordering::AcqRel);
        self.sample_rate_bits
            .store(asbd.m_sample_rate.to_bits(), Ordering::Relaxed);
        self.format_flags
            .store(asbd.m_format_flags, Ordering::Relaxed);
        self.channels
            .store(asbd.m_channels_per_frame, Ordering::Relaxed);
        self.bits_per_channel
            .store(asbd.m_bits_per_channel, Ordering::Relaxed);
        self.seq.fetch_add(1, Ordering::Release);
    }

    /// 供 RT IOProc 调用的无锁非阻塞读取；若后台线程正在写入则立即返回 `None`（丢弃该块绝不自旋阻塞）。
    pub(crate) fn try_load_spec(&self) -> Option<RawPcmSpec> {
        let s1 = self.seq.load(Ordering::Acquire);
        if (s1 & 1) != 0 {
            return None;
        }
        let sample_rate = f64::from_bits(self.sample_rate_bits.load(Ordering::Relaxed));
        let flags = self.format_flags.load(Ordering::Relaxed);
        let channels = self.channels.load(Ordering::Relaxed);
        let bits_per_channel = self.bits_per_channel.load(Ordering::Relaxed);
        fence(Ordering::Acquire);
        let s2 = self.seq.load(Ordering::Relaxed);
        if s1 != s2 {
            return None;
        }
        Some(RawPcmSpec {
            sample_rate,
            is_float: (flags & K_AUDIO_FORMAT_FLAG_IS_FLOAT) != 0,
            is_signed_int: (flags & K_AUDIO_FORMAT_FLAG_IS_SIGNED_INTEGER) != 0,
            is_non_interleaved: (flags & K_AUDIO_FORMAT_FLAG_IS_NON_INTERLEAVED) != 0,
            is_big_endian: (flags & K_AUDIO_FORMAT_FLAG_IS_BIG_ENDIAN) != 0,
            channels,
            bits_per_channel,
        })
    }
}

struct TapSignal {
    needs_refresh: AtomicBool,
    format_dirty: AtomicBool,
    shutdown: AtomicBool,
    mu: Mutex<()>,
    cond: Condvar,
}

impl TapSignal {
    fn new() -> Self {
        Self {
            needs_refresh: AtomicBool::new(false),
            format_dirty: AtomicBool::new(false),
            shutdown: AtomicBool::new(false),
            mu: Mutex::new(()),
            cond: Condvar::new(),
        }
    }

    fn notify_refresh(&self) {
        self.needs_refresh.store(true, Ordering::Release);
        let _g = self.mu.lock().unwrap_or_else(|e| e.into_inner());
        self.cond.notify_all();
    }

    fn notify_format_dirty(&self) {
        self.format_dirty.store(true, Ordering::Release);
        let _g = self.mu.lock().unwrap_or_else(|e| e.into_inner());
        self.cond.notify_all();
    }
}

unsafe extern "C" fn system_property_listener(
    _obj_id: AudioObjectID,
    _num_addrs: u32,
    _addrs: *const AudioObjectPropertyAddress,
    client_data: *mut c_void,
) -> OSStatus {
    if !client_data.is_null() {
        // SAFETY: `client_data` 指向 `ProcessTapEngine` 存活期间固定的 `Arc<TapSignal>` 指针，
        // 卸载 listener 后才释放；本回调只写原子位并唤醒条件变量，绝不重入 CoreAudio HAL。
        let signal = unsafe { &*(client_data.cast::<TapSignal>()) };
        signal.notify_refresh();
    }
    0
}

unsafe extern "C" fn device_format_listener(
    _obj_id: AudioObjectID,
    _num_addrs: u32,
    _addrs: *const AudioObjectPropertyAddress,
    client_data: *mut c_void,
) -> OSStatus {
    if !client_data.is_null() {
        // SAFETY: `client_data` 指向 `ActiveTap` 存活期间固定的 `TapSignal`，卸载 listener 后才释放。
        let signal = unsafe { &*(client_data.cast::<TapSignal>()) };
        signal.notify_format_dirty();
    }
    0
}

type IoBlockFn =
    dyn Fn(*const c_void, *const c_void, *const c_void, *mut c_void, *const c_void) + 'static;

struct ActiveTap {
    tap_id: AudioObjectID,
    agg_id: AudioObjectID,
    io_proc_id: AudioDeviceIOProcID,
    _io_block: RcBlock<IoBlockFn>,
    live_asbd: Arc<AtomicAsbdSnapshot>,
    target_output_active: Arc<AtomicBool>,
    tracked_objects: Vec<AudioObjectID>,
    signal_ptr: *const TapSignal,
    format_listeners_installed: bool,
}

// SAFETY: `ActiveTap` 仅在单条 `ProcessTapEngine` 后台管理线程上创建、更新与销毁，
// 所有底层句柄在 `Drop` 中严格按停 IOProc → 销毁 IOProc → DestroyAggregateDevice → DestroyProcessTap 顺序释放。
unsafe impl Send for ActiveTap {}

impl ActiveTap {
    fn create(
        syms: &'static TapSymbols,
        process_objects: Vec<AudioObjectID>,
        shared: Arc<AppAudioShared>,
        signal_ptr: *const TapSignal,
    ) -> Result<Self, String> {
        objc2::rc::autoreleasepool(|_| {
            Self::create_inner(syms, process_objects, shared, signal_ptr)
        })
    }

    fn create_inner(
        syms: &'static TapSymbols,
        process_objects: Vec<AudioObjectID>,
        shared: Arc<AppAudioShared>,
        signal_ptr: *const TapSignal,
    ) -> Result<Self, String> {
        let tap_cls_name = CStr::from_bytes_with_nul(b"CATapDescription\0")
            .map_err(|_| "invalid class name".to_string())?;
        let uuid_cls_name =
            CStr::from_bytes_with_nul(b"NSUUID\0").map_err(|_| "invalid class name".to_string())?;
        let tap_cls = AnyClass::get(tap_cls_name)
            .ok_or_else(|| "CATapDescription class unavailable".to_string())?;
        let uuid_cls =
            AnyClass::get(uuid_cls_name).ok_or_else(|| "NSUUID class unavailable".to_string())?;

        let nums: Vec<Retained<NSNumber>> = process_objects
            .iter()
            .map(|&id| NSNumber::new_u32(id))
            .collect();
        let proc_array = NSArray::from_retained_slice(&nums);

        // SAFETY: 按 `CATapDescription.h` 声明分配并配置 `CATapDescription` 属性。
        let (tap_desc, uuid_str) = unsafe {
            let alloc_desc: *mut AnyObject = msg_send![tap_cls, alloc];
            let raw_desc: *mut AnyObject =
                msg_send![alloc_desc, initStereoMixdownOfProcesses: &*proc_array];
            let desc = Retained::from_raw(raw_desc)
                .ok_or_else(|| "initStereoMixdownOfProcesses returned nil".to_string())?;
            let name = NSString::from_str("RabbitControl App Audio Tap");
            let uuid: Retained<AnyObject> = msg_send![uuid_cls, UUID];
            let uuid_ns: Retained<NSString> = msg_send![&*uuid, UUIDString];
            let _: () = msg_send![&*desc, setName: &*name];
            let _: () = msg_send![&*desc, setUUID: &*uuid];
            let _: () = msg_send![&*desc, setPrivate: true];
            let _: () = msg_send![&*desc, setMuteBehavior: CATAP_MUTED_WHEN_TAPPED];
            (desc, uuid_ns.to_string())
        };

        let mut tap_id: AudioObjectID = K_AUDIO_OBJECT_UNKNOWN;
        // SAFETY: `tap_desc` 为有效 `CATapDescription*`，`tap_id` 为栈上输出槽。
        let tap_err =
            unsafe { (syms.create_process_tap)(Retained::as_ptr(&tap_desc).cast(), &mut tap_id) };
        if tap_err != 0 || tap_id == K_AUDIO_OBJECT_UNKNOWN {
            return Err(format!(
                "AudioHardwareCreateProcessTap failed (OSStatus={tap_err})"
            ));
        }

        let tap_uid =
            read_object_cfstring(tap_id, K_AUDIO_TAP_PROPERTY_UID).unwrap_or(uuid_str.clone());
        let agg_uid = format!("com.rabbitcontrol.aggtap.{uuid_str}");

        let sub_tap_dict = build_sub_tap_dict(&tap_uid);
        let agg_dict = build_aggregate_dict(&agg_uid, &sub_tap_dict);

        let mut agg_id: AudioObjectID = K_AUDIO_OBJECT_UNKNOWN;
        // SAFETY: `agg_dict` 为 `NSDictionary`（与 `CFDictionaryRef` toll-free bridged），`agg_id` 为输出槽。
        let agg_err = unsafe {
            raw::AudioHardwareCreateAggregateDevice(
                Retained::as_ptr(&agg_dict).cast::<c_void>(),
                &mut agg_id,
            )
        };
        if agg_err != 0 || agg_id == K_AUDIO_OBJECT_UNKNOWN {
            // SAFETY: 聚合设备创建失败，立即释放已创建的 `tap_id`。
            unsafe {
                let _ = (syms.destroy_process_tap)(tap_id);
            }
            return Err(format!(
                "AudioHardwareCreateAggregateDevice failed (OSStatus={agg_err})"
            ));
        }

        let initial_asbd = read_stream_asbd(agg_id, tap_id);
        let live_asbd = Arc::new(AtomicAsbdSnapshot::new(initial_asbd));
        let initial_output_active = process_objects
            .iter()
            .any(|&obj| read_process_is_running_output(obj));
        let target_output_active = Arc::new(AtomicBool::new(initial_output_active));
        let cb_asbd = Arc::clone(&live_asbd);
        let cb_output_active = Arc::clone(&target_output_active);
        let cb_shared = Arc::clone(&shared);
        let scratch = Mutex::new((
            Vec::<f32>::with_capacity(RT_SCRATCH_CAPACITY_FRAMES),
            Vec::<f32>::with_capacity(RT_SCRATCH_CAPACITY_FRAMES),
        ));

        // 实时音频 IOProc 回调硬红线（P0-1）：
        // 1. 严禁调用任何 CoreAudio HAL API（防 AudioDeviceStop ↔ IOProc ABBA 死锁）；
        // 2. 严禁阻塞获取任何互斥锁（全部采用无锁原子或 `try_lock`，冲突即丢块）；
        // 3. 严禁堆分配（栈上切片数组 + 预分配 scratch + 固定容量 RT 环形缓冲）。
        let io_block = RcBlock::new(
            move |_in_now: *const c_void,
                  in_input_data: *const c_void,
                  _in_input_time: *const c_void,
                  _out_output_data: *mut c_void,
                  _in_output_time: *const c_void| {
                if in_input_data.is_null() {
                    return;
                }
                let abl_ptr = in_input_data.cast::<AudioBufferList>();
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let Some(spec) = cb_asbd.try_load_spec() else {
                        return;
                    };
                    let mut slice_buf: [&[u8]; 16] = [&[]; 16];
                    // SAFETY: `abl_ptr` 在 CoreAudio IOProc 回调期间指向有效的 `AudioBufferList`。
                    let slice_count = unsafe { extract_abl_slices_into(abl_ptr, &mut slice_buf) };
                    if slice_count == 0 {
                        return;
                    }
                    let Ok(mut guard) = scratch.try_lock() else {
                        return;
                    };
                    let (ref mut left, ref mut right) = *guard;
                    extract_stereo_f32_from_buffers_no_alloc(
                        &slice_buf[..slice_count],
                        spec,
                        left,
                        right,
                    );
                    if !left.is_empty() {
                        let any_active = cb_output_active.load(Ordering::Acquire);
                        let _ = cb_shared.try_ingest_stereo_f32_rt(
                            left,
                            right,
                            spec.sample_rate,
                            any_active,
                        );
                    }
                }));
            },
        );

        let mut io_proc_id: AudioDeviceIOProcID = ptr::null_mut();
        // SAFETY: `io_block` 签名严格匹配 `AudioDeviceIOBlock`，且本结构体持有 `io_block`
        // 直到 `AudioDeviceDestroyIOProcID` 完成后才释放。
        let io_err = unsafe {
            raw::AudioDeviceCreateIOProcIDWithBlock(
                &mut io_proc_id,
                agg_id,
                ptr::null_mut(),
                (&*io_block as *const block2::Block<IoBlockFn>).cast::<c_void>(),
            )
        };
        if io_err != 0 || io_proc_id.is_null() {
            // SAFETY: 失败清理严格先 DestroyAggregateDevice 再 DestroyProcessTap。
            unsafe {
                let _ = raw::AudioHardwareDestroyAggregateDevice(agg_id);
                let _ = (syms.destroy_process_tap)(tap_id);
            }
            return Err(format!(
                "AudioDeviceCreateIOProcIDWithBlock failed (OSStatus={io_err})"
            ));
        }

        // SAFETY: `agg_id` 与 `io_proc_id` 均为有效句柄。
        let start_err = unsafe { raw::AudioDeviceStart(agg_id, io_proc_id) };
        if start_err != 0 {
            // SAFETY: 启动失败严格按 DestroyIOProcID -> DestroyAggregateDevice -> DestroyProcessTap 回收。
            unsafe {
                let _ = raw::AudioDeviceDestroyIOProcID(agg_id, io_proc_id);
                let _ = raw::AudioHardwareDestroyAggregateDevice(agg_id);
                let _ = (syms.destroy_process_tap)(tap_id);
            }
            return Err(format!("AudioDeviceStart failed (OSStatus={start_err})"));
        }

        let mut active = Self {
            tap_id,
            agg_id,
            io_proc_id,
            _io_block: io_block,
            live_asbd,
            target_output_active,
            tracked_objects: process_objects,
            signal_ptr,
            format_listeners_installed: false,
        };
        active.install_format_listeners();
        Ok(active)
    }

    fn install_format_listeners(&mut self) {
        if self.format_listeners_installed || self.signal_ptr.is_null() {
            return;
        }
        let rate_addr = AudioObjectPropertyAddress {
            m_selector: K_AUDIO_DEVICE_PROPERTY_NOMINAL_SAMPLE_RATE,
            m_scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
            m_element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
        };
        let fmt_addr = AudioObjectPropertyAddress {
            m_selector: K_AUDIO_DEVICE_PROPERTY_STREAM_FORMAT,
            m_scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_INPUT,
            m_element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
        };
        // SAFETY: `self.agg_id` 有效，`self.signal_ptr` 在本对象 `Drop` 移除 listener 之前保持固定有效。
        unsafe {
            let _ = raw::AudioObjectAddPropertyListener(
                self.agg_id,
                &rate_addr,
                device_format_listener,
                self.signal_ptr.cast_mut().cast::<c_void>(),
            );
            let _ = raw::AudioObjectAddPropertyListener(
                self.agg_id,
                &fmt_addr,
                device_format_listener,
                self.signal_ptr.cast_mut().cast::<c_void>(),
            );
        }
        self.format_listeners_installed = true;
    }

    fn remove_format_listeners(&mut self) {
        if !self.format_listeners_installed {
            return;
        }
        self.format_listeners_installed = false;
        let rate_addr = AudioObjectPropertyAddress {
            m_selector: K_AUDIO_DEVICE_PROPERTY_NOMINAL_SAMPLE_RATE,
            m_scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
            m_element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
        };
        let fmt_addr = AudioObjectPropertyAddress {
            m_selector: K_AUDIO_DEVICE_PROPERTY_STREAM_FORMAT,
            m_scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_INPUT,
            m_element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
        };
        // SAFETY: 按与注册一致的参数卸载监听器。
        unsafe {
            let _ = raw::AudioObjectRemovePropertyListener(
                self.agg_id,
                &rate_addr,
                device_format_listener,
                self.signal_ptr.cast_mut().cast::<c_void>(),
            );
            let _ = raw::AudioObjectRemovePropertyListener(
                self.agg_id,
                &fmt_addr,
                device_format_listener,
                self.signal_ptr.cast_mut().cast::<c_void>(),
            );
        }
    }

    fn refresh_format(&self) {
        let mut asbd = read_stream_asbd(self.agg_id, self.tap_id);
        if let Some(rate) = read_nominal_sample_rate(self.agg_id) {
            asbd.m_sample_rate = rate;
        }
        self.live_asbd.store(asbd);
    }

    /// 仅在非 RT `rc-audio-process-tap` 后台线程刷新目标应用输出活跃状态并写入原子位供 IOProc 无锁读取。
    fn refresh_output_active(&self) {
        let any_active = self
            .tracked_objects
            .iter()
            .any(|&obj| read_process_is_running_output(obj));
        self.target_output_active
            .store(any_active, Ordering::Release);
    }
}

impl Drop for ActiveTap {
    fn drop(&mut self) {
        self.remove_format_listeners();
        if self.agg_id != K_AUDIO_OBJECT_UNKNOWN {
            if !self.io_proc_id.is_null() {
                // SAFETY: 按 CoreAudio 规范先停止 IO 再销毁 IOProcID。
                unsafe {
                    let _ = raw::AudioDeviceStop(self.agg_id, self.io_proc_id);
                    let _ = raw::AudioDeviceDestroyIOProcID(self.agg_id, self.io_proc_id);
                }
                self.io_proc_id = ptr::null_mut();
            }
            // SAFETY: 严格先销毁 AggregateDevice 再销毁 ProcessTap。
            unsafe {
                let _ = raw::AudioHardwareDestroyAggregateDevice(self.agg_id);
            }
            self.agg_id = K_AUDIO_OBJECT_UNKNOWN;
        }
        if self.tap_id != K_AUDIO_OBJECT_UNKNOWN {
            if let Some(syms) = resolve_tap_symbols() {
                // SAFETY: 聚合设备已销毁，安全释放 ProcessTap。
                unsafe {
                    let _ = (syms.destroy_process_tap)(self.tap_id);
                }
            }
            self.tap_id = K_AUDIO_OBJECT_UNKNOWN;
        }
    }
}

fn build_sub_tap_dict(tap_uid: &str) -> Retained<NSDictionary<NSString, AnyObject>> {
    let k_uid = NSString::from_str("uid");
    let k_drift = NSString::from_str("drift");
    let v_uid = NSString::from_str(tap_uid);
    let v_drift = NSNumber::new_i32(1);

    let keys: [&NSString; 2] = [&*k_uid, &*k_drift];
    let vals: [&AnyObject; 2] = [v_uid.as_ref(), v_drift.as_ref()];
    NSDictionary::from_slices(&keys, &vals)
}

fn build_aggregate_dict(
    agg_uid: &str,
    sub_tap: &NSDictionary<NSString, AnyObject>,
) -> Retained<NSDictionary<NSString, AnyObject>> {
    let k_name = NSString::from_str("name");
    let k_uid = NSString::from_str("uid");
    let k_private = NSString::from_str("private");
    let k_autostart = NSString::from_str("tapautostart");
    let k_taps = NSString::from_str("taps");

    let v_name = NSString::from_str("RabbitControl App Audio Tap Device");
    let v_uid = NSString::from_str(agg_uid);
    let v_private = NSNumber::new_i32(1);
    let v_autostart = NSNumber::new_i32(1);
    let sub_ref: &AnyObject = sub_tap.as_ref();
    let v_taps = NSArray::from_slice(&[sub_ref]);

    let keys: [&NSString; 5] = [&*k_name, &*k_uid, &*k_private, &*k_autostart, &*k_taps];
    let vals: [&AnyObject; 5] = [
        v_name.as_ref(),
        v_uid.as_ref(),
        v_private.as_ref(),
        v_autostart.as_ref(),
        v_taps.as_ref(),
    ];
    NSDictionary::from_slices(&keys, &vals)
}

/// CoreAudio Process Tap 管理器：持有系统属性监听与后台动态刷新线程，退出时严格同步清理。
pub(crate) struct ProcessTapEngine {
    signal: Arc<TapSignal>,
    worker: Option<JoinHandle<()>>,
    stopped: bool,
}

impl ProcessTapEngine {
    /// 启动单应用 Process Tap 引擎：若目标应用已在出声则立刻建 Tap，否则挂起监听待首次出声懒激活。
    pub(crate) fn start(
        filter: AppAudioFilter,
        shared: Arc<AppAudioShared>,
    ) -> Result<Self, String> {
        let syms = resolve_tap_symbols()
            .ok_or_else(|| "CoreAudio Process Tap requires macOS 14.2+".to_string())?;
        let signal = Arc::new(TapSignal::new());
        let signal_ptr = Arc::as_ptr(&signal);

        let initial_objs = resolve_matching_audio_process_objects(&filter);
        let initial_tap = if initial_objs.is_empty() {
            None
        } else {
            Some(ActiveTap::create(
                syms,
                initial_objs,
                Arc::clone(&shared),
                signal_ptr,
            )?)
        };

        let bg_signal = Arc::clone(&signal);
        let bg_shared = Arc::clone(&shared);
        let worker = thread::Builder::new()
            .name("rc-audio-process-tap".to_string())
            .spawn(move || {
                Self::run_worker(syms, filter, bg_shared, bg_signal, initial_tap);
            })
            .map_err(|e| format!("failed to spawn process tap worker: {e}"))?;

        Ok(Self {
            signal,
            worker: Some(worker),
            stopped: false,
        })
    }

    fn run_worker(
        syms: &'static TapSymbols,
        filter: AppAudioFilter,
        shared: Arc<AppAudioShared>,
        signal: Arc<TapSignal>,
        mut active: Option<ActiveTap>,
    ) {
        let signal_ptr = Arc::as_ptr(&signal);
        let proc_list_addr = AudioObjectPropertyAddress {
            m_selector: K_AUDIO_HARDWARE_PROPERTY_PROCESS_OBJECT_LIST,
            m_scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
            m_element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
        };
        let default_out_addr = AudioObjectPropertyAddress {
            m_selector: K_AUDIO_HARDWARE_PROPERTY_DEFAULT_OUTPUT_DEVICE,
            m_scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
            m_element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
        };
        // SAFETY: 注册系统级属性监听，`signal_ptr` 在本线程返回并移除 listener 前始终存活有效。
        unsafe {
            let _ = raw::AudioObjectAddPropertyListener(
                K_AUDIO_OBJECT_SYSTEM_OBJECT,
                &proc_list_addr,
                system_property_listener,
                signal_ptr.cast_mut().cast::<c_void>(),
            );
            let _ = raw::AudioObjectAddPropertyListener(
                K_AUDIO_OBJECT_SYSTEM_OBJECT,
                &default_out_addr,
                system_property_listener,
                signal_ptr.cast_mut().cast::<c_void>(),
            );
        }

        while !signal.shutdown.load(Ordering::Acquire) {
            if signal.format_dirty.swap(false, Ordering::AcqRel) {
                if let Some(ref tap) = active {
                    tap.refresh_format();
                }
            }
            if signal.needs_refresh.swap(false, Ordering::AcqRel) {
                let matched = resolve_matching_audio_process_objects(&filter);
                let current_objs = active
                    .as_ref()
                    .map(|t| t.tracked_objects.as_slice())
                    .unwrap_or(&[]);
                if matched.as_slice() != current_objs {
                    // 先销毁旧 Tap（内部严格遵循 DestroyAggregateDevice → DestroyProcessTap）。
                    active = None;
                    if !matched.is_empty() {
                        match ActiveTap::create(syms, matched, Arc::clone(&shared), signal_ptr) {
                            Ok(new_tap) => active = Some(new_tap),
                            Err(err) => {
                                eprintln!(
                                    "[rc-audio-macos] Process Tap rebuild failed ({err}); requesting SCK fallback"
                                );
                                shared.fallback_requested.store(true, Ordering::Release);
                                break;
                            }
                        }
                    }
                } else if let Some(ref tap) = active {
                    tap.refresh_format();
                }
            }

            let need_output_poll = active.is_some() && !shared.sentinel_seen_nonzero();
            if need_output_poll {
                if let Some(ref tap) = active {
                    tap.refresh_output_active();
                }
            }

            let wait_dur = if need_output_poll {
                Duration::from_millis(100)
            } else {
                Duration::from_millis(500)
            };
            let guard = signal.mu.lock().unwrap_or_else(|e| e.into_inner());
            if signal.shutdown.load(Ordering::Acquire)
                || signal.needs_refresh.load(Ordering::Acquire)
                || signal.format_dirty.load(Ordering::Acquire)
            {
                continue;
            }
            let _ = signal
                .cond
                .wait_timeout(guard, wait_dur)
                .unwrap_or_else(|e| e.into_inner());
        }

        // 先移除系统级属性监听，再销毁 ActiveTap（严格按序释放 HAL 资源）。
        // SAFETY: 卸载上方注册的两个系统级监听器，`signal_ptr` 仍有效。
        unsafe {
            let _ = raw::AudioObjectRemovePropertyListener(
                K_AUDIO_OBJECT_SYSTEM_OBJECT,
                &proc_list_addr,
                system_property_listener,
                signal_ptr.cast_mut().cast::<c_void>(),
            );
            let _ = raw::AudioObjectRemovePropertyListener(
                K_AUDIO_OBJECT_SYSTEM_OBJECT,
                &default_out_addr,
                system_property_listener,
                signal_ptr.cast_mut().cast::<c_void>(),
            );
        }
        drop(active);
    }

    /// 非阻塞触发后台管理线程停止（绝不在调用线程 `join()`），用于异步回退先导唤醒。
    pub(crate) fn request_stop_nonblocking(&self) {
        self.signal.shutdown.store(true, Ordering::Release);
        let _g = self.signal.mu.lock().unwrap_or_else(|e| e.into_inner());
        self.signal.cond.notify_all();
    }

    pub(crate) fn stop(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;
        self.request_stop_nonblocking();
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for ProcessTapEngine {
    fn drop(&mut self) {
        self.stop();
    }
}
