//! CoreAudio HAL 属性查询、进程树展开与 macOS 14.2+ Process Tap 动态符号加载辅助模块。
//!
//! 本模块隔离所有 CoreAudio HAL 只读查询、`sysctl KERN_PROC_ALL` 进程树展开与动态符号加载，
//! 供 [`super::process_tap`] 与 [`super::sck_app`] 复用。
//!
//! 参考自 MIT 协议开源项目 [onekb/OpenUU](https://github.com/onekb/OpenUU)
//! （`HostAudioStreamer.swift`, `Copyright (c) 2026 onekb`）。

#![allow(unsafe_code)]
#![deny(clippy::undocumented_unsafe_blocks)]
#![deny(missing_docs)]

use std::collections::{HashMap, HashSet};
use std::ffi::{c_void, CStr};
use std::ptr;
use std::sync::OnceLock;

use objc2::runtime::AnyClass;
use objc2_foundation::NSString;

use rc_audio::codec::DEFAULT_SAMPLE_RATE;
use rc_audio::AppAudioFilter;

use super::{bundle_id_matches, parse_macos_version_at_least};

pub(crate) type OSStatus = i32;
pub(crate) type AudioObjectID = u32;
pub(crate) type AudioObjectPropertySelector = u32;
pub(crate) type AudioObjectPropertyScope = u32;
pub(crate) type AudioObjectPropertyElement = u32;
pub(crate) type AudioDeviceIOProcID = *mut c_void;

pub(crate) type AudioObjectPropertyListenerProc = unsafe extern "C" fn(
    in_object_id: AudioObjectID,
    in_number_addresses: u32,
    in_addresses: *const AudioObjectPropertyAddress,
    in_client_data: *mut c_void,
) -> OSStatus;

pub(crate) type CreateProcessTapFn =
    unsafe extern "C" fn(*const c_void, *mut AudioObjectID) -> OSStatus;
pub(crate) type DestroyProcessTapFn = unsafe extern "C" fn(AudioObjectID) -> OSStatus;

pub(crate) const K_AUDIO_OBJECT_UNKNOWN: AudioObjectID = 0;
pub(crate) const K_AUDIO_OBJECT_SYSTEM_OBJECT: AudioObjectID = 1;
pub(crate) const K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL: AudioObjectPropertyScope =
    u32::from_be_bytes(*b"glob");
pub(crate) const K_AUDIO_OBJECT_PROPERTY_SCOPE_INPUT: AudioObjectPropertyScope =
    u32::from_be_bytes(*b"inpt");
pub(crate) const K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN: AudioObjectPropertyElement = 0;

pub(crate) const K_AUDIO_HARDWARE_PROPERTY_DEFAULT_OUTPUT_DEVICE: AudioObjectPropertySelector =
    u32::from_be_bytes(*b"dOut");
pub(crate) const K_AUDIO_HARDWARE_PROPERTY_PROCESS_OBJECT_LIST: AudioObjectPropertySelector =
    u32::from_be_bytes(*b"prs#");
pub(crate) const K_AUDIO_PROCESS_PROPERTY_PID: AudioObjectPropertySelector =
    u32::from_be_bytes(*b"ppid");
pub(crate) const K_AUDIO_PROCESS_PROPERTY_BUNDLE_ID: AudioObjectPropertySelector =
    u32::from_be_bytes(*b"pbid");
pub(crate) const K_AUDIO_PROCESS_PROPERTY_IS_RUNNING_OUTPUT: AudioObjectPropertySelector =
    u32::from_be_bytes(*b"piro");
pub(crate) const K_AUDIO_TAP_PROPERTY_UID: AudioObjectPropertySelector =
    u32::from_be_bytes(*b"tuid");
pub(crate) const K_AUDIO_TAP_PROPERTY_FORMAT: AudioObjectPropertySelector =
    u32::from_be_bytes(*b"tfmt");
pub(crate) const K_AUDIO_DEVICE_PROPERTY_STREAM_FORMAT: AudioObjectPropertySelector =
    u32::from_be_bytes(*b"sfmt");
pub(crate) const K_AUDIO_DEVICE_PROPERTY_NOMINAL_SAMPLE_RATE: AudioObjectPropertySelector =
    u32::from_be_bytes(*b"nsrt");

pub(crate) const K_AUDIO_FORMAT_LINEAR_PCM: u32 = u32::from_be_bytes(*b"lpcm");
pub(crate) const K_AUDIO_FORMAT_FLAG_IS_FLOAT: u32 = 1 << 0;
pub(crate) const K_AUDIO_FORMAT_FLAG_IS_BIG_ENDIAN: u32 = 1 << 1;
pub(crate) const K_AUDIO_FORMAT_FLAG_IS_SIGNED_INTEGER: u32 = 1 << 2;
pub(crate) const K_AUDIO_FORMAT_FLAG_IS_NON_INTERLEAVED: u32 = 1 << 5;

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct AudioObjectPropertyAddress {
    pub(crate) m_selector: AudioObjectPropertySelector,
    pub(crate) m_scope: AudioObjectPropertyScope,
    pub(crate) m_element: AudioObjectPropertyElement,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct AudioStreamBasicDescription {
    pub(crate) m_sample_rate: f64,
    pub(crate) m_format_id: u32,
    pub(crate) m_format_flags: u32,
    pub(crate) m_bytes_per_packet: u32,
    pub(crate) m_frames_per_packet: u32,
    pub(crate) m_bytes_per_frame: u32,
    pub(crate) m_channels_per_frame: u32,
    pub(crate) m_bits_per_channel: u32,
    pub(crate) m_reserved: u32,
}

impl Default for AudioStreamBasicDescription {
    fn default() -> Self {
        Self {
            m_sample_rate: f64::from(DEFAULT_SAMPLE_RATE),
            m_format_id: K_AUDIO_FORMAT_LINEAR_PCM,
            m_format_flags: K_AUDIO_FORMAT_FLAG_IS_FLOAT,
            m_bytes_per_packet: 8,
            m_frames_per_packet: 1,
            m_bytes_per_frame: 8,
            m_channels_per_frame: 2,
            m_bits_per_channel: 32,
            m_reserved: 0,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct AudioBuffer {
    pub(crate) m_number_channels: u32,
    pub(crate) m_data_byte_size: u32,
    pub(crate) m_data: *mut c_void,
}

#[repr(C)]
pub(crate) struct AudioBufferList {
    pub(crate) m_number_buffers: u32,
    pub(crate) m_buffers: [AudioBuffer; 1],
}

pub(crate) mod raw {
    use super::*;

    #[link(name = "CoreAudio", kind = "framework")]
    extern "C" {
        pub(crate) fn AudioObjectGetPropertyDataSize(
            in_object_id: AudioObjectID,
            in_address: *const AudioObjectPropertyAddress,
            in_qualifier_data_size: u32,
            in_qualifier_data: *const c_void,
            out_data_size: *mut u32,
        ) -> OSStatus;

        pub(crate) fn AudioObjectGetPropertyData(
            in_object_id: AudioObjectID,
            in_address: *const AudioObjectPropertyAddress,
            in_qualifier_data_size: u32,
            in_qualifier_data: *const c_void,
            io_data_size: *mut u32,
            out_data: *mut c_void,
        ) -> OSStatus;

        pub(crate) fn AudioObjectAddPropertyListener(
            in_object_id: AudioObjectID,
            in_address: *const AudioObjectPropertyAddress,
            in_listener: AudioObjectPropertyListenerProc,
            in_client_data: *mut c_void,
        ) -> OSStatus;

        pub(crate) fn AudioObjectRemovePropertyListener(
            in_object_id: AudioObjectID,
            in_address: *const AudioObjectPropertyAddress,
            in_listener: AudioObjectPropertyListenerProc,
            in_client_data: *mut c_void,
        ) -> OSStatus;

        pub(crate) fn AudioHardwareCreateAggregateDevice(
            in_description: *const c_void,
            out_device_id: *mut AudioObjectID,
        ) -> OSStatus;

        pub(crate) fn AudioHardwareDestroyAggregateDevice(in_device_id: AudioObjectID) -> OSStatus;

        pub(crate) fn AudioDeviceCreateIOProcIDWithBlock(
            out_io_proc_id: *mut AudioDeviceIOProcID,
            in_device: AudioObjectID,
            in_dispatch_queue: *mut c_void,
            in_io_block: *const c_void,
        ) -> OSStatus;

        pub(crate) fn AudioDeviceDestroyIOProcID(
            in_device: AudioObjectID,
            in_io_proc_id: AudioDeviceIOProcID,
        ) -> OSStatus;

        pub(crate) fn AudioDeviceStart(
            in_device: AudioObjectID,
            in_proc_id: AudioDeviceIOProcID,
        ) -> OSStatus;

        pub(crate) fn AudioDeviceStop(
            in_device: AudioObjectID,
            in_proc_id: AudioDeviceIOProcID,
        ) -> OSStatus;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        pub(crate) fn CFRelease(cf: *const c_void);
    }
}

pub(crate) struct TapSymbols {
    pub(crate) create_process_tap: CreateProcessTapFn,
    pub(crate) destroy_process_tap: DestroyProcessTapFn,
}

pub(crate) fn resolve_tap_symbols() -> Option<&'static TapSymbols> {
    static SYMS: OnceLock<Option<TapSymbols>> = OnceLock::new();
    SYMS.get_or_init(|| {
        if !macos_version_at_least_14_2() {
            return None;
        }
        let tap_cls_name = CStr::from_bytes_with_nul(b"CATapDescription\0").ok()?;
        AnyClass::get(tap_cls_name)?;

        let core_audio_path = CStr::from_bytes_with_nul(
            b"/System/Library/Frameworks/CoreAudio.framework/CoreAudio\0",
        )
        .ok()?;
        let create_name = CStr::from_bytes_with_nul(b"AudioHardwareCreateProcessTap\0").ok()?;
        let destroy_name = CStr::from_bytes_with_nul(b"AudioHardwareDestroyProcessTap\0").ok()?;

        // SAFETY: 使用系统绝对路径以 `RTLD_LAZY | RTLD_NOLOAD` 获取已链接的 CoreAudio 框架句柄。
        let handle = unsafe {
            libc::dlopen(
                core_audio_path.as_ptr(),
                libc::RTLD_LAZY | libc::RTLD_NOLOAD,
            )
        };
        let lookup = if handle.is_null() {
            libc::RTLD_DEFAULT
        } else {
            handle
        };
        // SAFETY: 合法 NUL 结尾 C 字符串查找 CoreAudio 14.2+ 导出符号。
        let create_sym = unsafe { libc::dlsym(lookup, create_name.as_ptr()) };
        // SAFETY: 同上。
        let destroy_sym = unsafe { libc::dlsym(lookup, destroy_name.as_ptr()) };
        if create_sym.is_null() || destroy_sym.is_null() {
            return None;
        }
        // SAFETY: 函数签名与 `CoreAudio/AudioHardwareTapping.h` 声明一致。
        let create_process_tap =
            unsafe { std::mem::transmute::<*mut c_void, CreateProcessTapFn>(create_sym) };
        // SAFETY: 同上。
        let destroy_process_tap =
            unsafe { std::mem::transmute::<*mut c_void, DestroyProcessTapFn>(destroy_sym) };
        Some(TapSymbols {
            create_process_tap,
            destroy_process_tap,
        })
    })
    .as_ref()
}

fn macos_version_at_least_14_2() -> bool {
    let Ok(key) = CStr::from_bytes_with_nul(b"kern.osproductversion\0") else {
        return false;
    };
    let mut buf = [0u8; 64];
    let mut len = buf.len();
    // SAFETY: `kern.osproductversion` 为只读 sysctl 字符串查询，写入 `buf[..len]`。
    let rc = unsafe {
        libc::sysctlbyname(
            key.as_ptr(),
            buf.as_mut_ptr().cast::<c_void>(),
            &mut len,
            ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || len == 0 {
        return false;
    }
    let slice = &buf[..len.min(buf.len())];
    let text = match slice.iter().position(|&b| b == 0) {
        Some(pos) => std::str::from_utf8(&slice[..pos]).unwrap_or(""),
        None => std::str::from_utf8(slice).unwrap_or(""),
    };
    parse_macos_version_at_least(text, 14, 2)
}

/// 运行期检测当前系统是否支持 macOS 14.2+ CoreAudio Process Tap。
pub(crate) fn is_process_tap_supported() -> bool {
    resolve_tap_symbols().is_some()
}

/// macOS 64-bit (`arm64` & `x86_64`) `<sys/sysctl.h>` `struct kinfo_proc` 稳定 ABI 视图。
///
/// 布局由 macOS SDK `<sys/sysctl.h>` 保证：`sizeof(kinfo_proc) == 648`、`align == 8`、
/// `offsetof(kp_proc.p_pid) == 40`、`offsetof(kp_eproc.e_ppid) == 560`。
#[repr(C, align(8))]
struct KinfoProcRaw([u8; 648]);

const KINFO_PROC_PID_OFFSET: usize = 40;
const KINFO_PROC_PPID_OFFSET: usize = 560;
const _: () = assert!(std::mem::size_of::<KinfoProcRaw>() == 648);
const _: () = assert!(std::mem::align_of::<KinfoProcRaw>() == 8);

impl KinfoProcRaw {
    #[inline]
    fn pid(&self) -> i32 {
        i32::from_ne_bytes([
            self.0[KINFO_PROC_PID_OFFSET],
            self.0[KINFO_PROC_PID_OFFSET + 1],
            self.0[KINFO_PROC_PID_OFFSET + 2],
            self.0[KINFO_PROC_PID_OFFSET + 3],
        ])
    }

    #[inline]
    fn ppid(&self) -> i32 {
        i32::from_ne_bytes([
            self.0[KINFO_PROC_PPID_OFFSET],
            self.0[KINFO_PROC_PPID_OFFSET + 1],
            self.0[KINFO_PROC_PPID_OFFSET + 2],
            self.0[KINFO_PROC_PPID_OFFSET + 3],
        ])
    }
}

/// 枚举进程父子关系图（`pid -> ppid`），通过单次 `sysctl(KERN_PROC_ALL)` 批量读取内核进程表，
/// 彻底替代 500–800 次逐 PID `proc_pidinfo` 系统调用循环（Host P2-3）。
pub(crate) fn build_parent_pid_map() -> HashMap<i32, i32> {
    let mut mib: [libc::c_int; 4] = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_ALL, 0];
    let elem_size = std::mem::size_of::<KinfoProcRaw>();
    for _ in 0..3 {
        let mut bytes_needed: libc::size_t = 0;
        // SAFETY: `mib` 为合法的 4 元素 `KERN_PROC_ALL` sysctl 路径，传空缓冲仅查询所需字节数。
        let rc = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                mib.len() as libc::c_uint,
                ptr::null_mut(),
                &mut bytes_needed,
                ptr::null_mut(),
                0,
            )
        };
        if rc != 0 || bytes_needed == 0 {
            return HashMap::new();
        }
        // 预留 +25%（至少 16 槽）余量，避免进程表微小波动触发 ENOMEM 重试。
        let estimated = (bytes_needed / elem_size).saturating_add(16);
        let capacity = estimated.saturating_add(estimated / 4);
        let mut procs: Vec<KinfoProcRaw> = Vec::with_capacity(capacity);
        let mut actual_bytes: libc::size_t = capacity.saturating_mul(elem_size);
        // SAFETY: `procs` 已预分配 `actual_bytes` 字节 8 字节对齐可写缓冲，与 `struct kinfo_proc` ABI 严格一致。
        let rc2 = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                mib.len() as libc::c_uint,
                procs.as_mut_ptr().cast::<c_void>(),
                &mut actual_bytes,
                ptr::null_mut(),
                0,
            )
        };
        if rc2 != 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::ENOMEM) {
                continue;
            }
            return HashMap::new();
        }
        let count = (actual_bytes / elem_size).min(capacity);
        // SAFETY: `sysctl` 返回 0 并已向 `procs[..count]` 完整写入 `count` 个 `kinfo_proc`。
        unsafe { procs.set_len(count) };
        let mut map = HashMap::with_capacity(count);
        for info in &procs {
            let pid = info.pid();
            if pid > 0 {
                map.insert(pid, info.ppid());
            }
        }
        return map;
    }
    HashMap::new()
}

/// 从给定根 PID 集合向下展开所有子孙 Helper PID（最多 8 层祖先回溯，排除自身 PID）。
pub(crate) fn expand_pid_tree(root_pids: &[u32]) -> HashSet<i32> {
    let my_pid = std::process::id() as i32;
    let mut matched: HashSet<i32> = root_pids
        .iter()
        .filter_map(|&p| i32::try_from(p).ok())
        .filter(|&p| p > 1 && p != my_pid)
        .collect();
    if matched.is_empty() {
        return matched;
    }
    let ppid_map = build_parent_pid_map();
    for &candidate in ppid_map.keys() {
        if candidate <= 1 || candidate == my_pid || matched.contains(&candidate) {
            continue;
        }
        let mut cur = candidate;
        for _ in 0..8 {
            if matched.contains(&cur) {
                matched.insert(candidate);
                break;
            }
            match ppid_map.get(&cur).copied() {
                Some(parent) if parent > 1 && parent != cur => cur = parent,
                _ => break,
            }
        }
    }
    matched
}

fn list_all_audio_process_objects() -> Vec<AudioObjectID> {
    let addr = AudioObjectPropertyAddress {
        m_selector: K_AUDIO_HARDWARE_PROPERTY_PROCESS_OBJECT_LIST,
        m_scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
        m_element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
    };
    let mut size: u32 = 0;
    // SAFETY: 查询全局音频进程对象列表字节大小，`addr` 与 `size` 均指向栈上有效变量。
    let st = unsafe {
        raw::AudioObjectGetPropertyDataSize(
            K_AUDIO_OBJECT_SYSTEM_OBJECT,
            &addr,
            0,
            ptr::null(),
            &mut size,
        )
    };
    let elem = std::mem::size_of::<AudioObjectID>() as u32;
    if st != 0 || size < elem {
        return Vec::new();
    }
    let count = (size / elem) as usize;
    let mut ids = vec![0u32; count];
    // SAFETY: `ids` 已分配 `count * sizeof(AudioObjectID)` 字节，与 `size` 一致。
    let st2 = unsafe {
        raw::AudioObjectGetPropertyData(
            K_AUDIO_OBJECT_SYSTEM_OBJECT,
            &addr,
            0,
            ptr::null(),
            &mut size,
            ids.as_mut_ptr().cast::<c_void>(),
        )
    };
    if st2 != 0 {
        return Vec::new();
    }
    ids.truncate((size / elem) as usize);
    ids
}

fn read_process_object_pid(obj_id: AudioObjectID) -> Option<i32> {
    let addr = AudioObjectPropertyAddress {
        m_selector: K_AUDIO_PROCESS_PROPERTY_PID,
        m_scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
        m_element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
    };
    let mut pid: libc::pid_t = 0;
    let mut size = std::mem::size_of::<libc::pid_t>() as u32;
    // SAFETY: `addr`、`size`、`pid` 均为栈上有效指针。
    let st = unsafe {
        raw::AudioObjectGetPropertyData(
            obj_id,
            &addr,
            0,
            ptr::null(),
            &mut size,
            (&mut pid as *mut libc::pid_t).cast::<c_void>(),
        )
    };
    (st == 0 && pid > 0).then_some(pid)
}

pub(crate) fn read_object_cfstring(
    obj_id: AudioObjectID,
    selector: AudioObjectPropertySelector,
) -> Option<String> {
    let addr = AudioObjectPropertyAddress {
        m_selector: selector,
        m_scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
        m_element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
    };
    let mut cf_str: *const c_void = ptr::null();
    let mut size = std::mem::size_of::<*const c_void>() as u32;
    // SAFETY: CoreAudio `CFStringRef` 属性按 Copy 规则返回 +1 retain，下方立即转换并 `CFRelease`。
    let st = unsafe {
        raw::AudioObjectGetPropertyData(
            obj_id,
            &addr,
            0,
            ptr::null(),
            &mut size,
            (&mut cf_str as *mut *const c_void).cast::<c_void>(),
        )
    };
    if st != 0 || cf_str.is_null() {
        return None;
    }
    // SAFETY: `cf_str` 是非空有效 `CFStringRef`（与 `NSString` toll-free bridged），转换后立刻释放。
    let result = unsafe {
        let ns: &NSString = &*(cf_str.cast::<NSString>());
        let s = ns.to_string();
        raw::CFRelease(cf_str);
        s
    };
    Some(result)
}

pub(crate) fn read_process_is_running_output(obj_id: AudioObjectID) -> bool {
    let addr = AudioObjectPropertyAddress {
        m_selector: K_AUDIO_PROCESS_PROPERTY_IS_RUNNING_OUTPUT,
        m_scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
        m_element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
    };
    let mut running: u32 = 0;
    let mut size = std::mem::size_of::<u32>() as u32;
    // SAFETY: `addr`、`size`、`running` 均为栈上有效变量，长度 4 字节。
    let st = unsafe {
        raw::AudioObjectGetPropertyData(
            obj_id,
            &addr,
            0,
            ptr::null(),
            &mut size,
            (&mut running as *mut u32).cast::<c_void>(),
        )
    };
    st == 0 && running != 0
}

pub(crate) fn resolve_matching_audio_process_objects(
    filter: &AppAudioFilter,
) -> Vec<AudioObjectID> {
    let my_pid = std::process::id() as i32;
    let matching_pids = expand_pid_tree(&filter.pids);
    let mut out = Vec::new();
    for obj_id in list_all_audio_process_objects() {
        let pid = read_process_object_pid(obj_id).unwrap_or(0);
        if pid == my_pid {
            continue;
        }
        if pid > 0 && matching_pids.contains(&pid) {
            out.push(obj_id);
            continue;
        }
        if let Some(bid) = read_object_cfstring(obj_id, K_AUDIO_PROCESS_PROPERTY_BUNDLE_ID) {
            if bundle_id_matches(&bid, &filter.app_ids) {
                out.push(obj_id);
            }
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

pub(crate) fn read_stream_asbd(
    device_id: AudioObjectID,
    tap_id: AudioObjectID,
) -> AudioStreamBasicDescription {
    let dev_addr = AudioObjectPropertyAddress {
        m_selector: K_AUDIO_DEVICE_PROPERTY_STREAM_FORMAT,
        m_scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_INPUT,
        m_element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
    };
    let mut asbd = AudioStreamBasicDescription::default();
    let mut size = std::mem::size_of::<AudioStreamBasicDescription>() as u32;
    // SAFETY: 查询聚合设备输入流 ASBD，`asbd` 栈内存与 `size` 匹配。
    let st = unsafe {
        raw::AudioObjectGetPropertyData(
            device_id,
            &dev_addr,
            0,
            ptr::null(),
            &mut size,
            (&mut asbd as *mut AudioStreamBasicDescription).cast::<c_void>(),
        )
    };
    if st == 0 && asbd.m_format_id == K_AUDIO_FORMAT_LINEAR_PCM && asbd.m_channels_per_frame > 0 {
        return asbd;
    }

    let tap_addr = AudioObjectPropertyAddress {
        m_selector: K_AUDIO_TAP_PROPERTY_FORMAT,
        m_scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
        m_element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
    };
    let mut tap_size = std::mem::size_of::<AudioStreamBasicDescription>() as u32;
    // SAFETY: 回退查询 Tap 流 ASBD。
    let st2 = unsafe {
        raw::AudioObjectGetPropertyData(
            tap_id,
            &tap_addr,
            0,
            ptr::null(),
            &mut tap_size,
            (&mut asbd as *mut AudioStreamBasicDescription).cast::<c_void>(),
        )
    };
    if st2 == 0 && asbd.m_format_id == K_AUDIO_FORMAT_LINEAR_PCM && asbd.m_channels_per_frame > 0 {
        return asbd;
    }
    AudioStreamBasicDescription::default()
}

pub(crate) fn read_nominal_sample_rate(device_id: AudioObjectID) -> Option<f64> {
    let addr = AudioObjectPropertyAddress {
        m_selector: K_AUDIO_DEVICE_PROPERTY_NOMINAL_SAMPLE_RATE,
        m_scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
        m_element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
    };
    let mut rate: f64 = 0.0;
    let mut size = std::mem::size_of::<f64>() as u32;
    // SAFETY: 查询设备标称采样率（`f64`）。
    let st = unsafe {
        raw::AudioObjectGetPropertyData(
            device_id,
            &addr,
            0,
            ptr::null(),
            &mut size,
            (&mut rate as *mut f64).cast::<c_void>(),
        )
    };
    (st == 0 && rate.is_finite() && (8_000.0..=192_000.0).contains(&rate)).then_some(rate)
}

/// 从 CoreAudio IOProc 传入的 `AudioBufferList` 提取全部有效字节切片写入调用方栈数组（零堆分配）。
///
/// 返回实际写入 `out` 的切片数量（最多 `out.len()`）。
///
/// # Safety
/// `abl_ptr` 必须在返回切片存活期内指向完整初始化的 `AudioBufferList` 及其关联数据缓冲。
pub(crate) unsafe fn extract_abl_slices_into(
    abl_ptr: *const AudioBufferList,
    out: &mut [&[u8]],
) -> usize {
    if out.is_empty() {
        return 0;
    }
    // SAFETY: 调用方保证 `abl_ptr` 指向合法初始化的 `AudioBufferList`。
    let num_buffers = unsafe { ptr::addr_of!((*abl_ptr).m_number_buffers).read() } as usize;
    let base_ptr = abl_ptr.cast::<u8>();
    // SAFETY: `m_buffers` 是同一结构体成员。
    let offset = unsafe { (ptr::addr_of!((*abl_ptr).m_buffers) as usize) - (abl_ptr as usize) };
    // SAFETY: `base_ptr.add(offset)` 指向 `AudioBuffer` 数组首元素。
    let first = unsafe { base_ptr.add(offset).cast::<AudioBuffer>() };
    // SAFETY: `num_buffers` 由 CoreAudio HAL 保证有效。
    let buffers = unsafe { std::slice::from_raw_parts(first, num_buffers.min(out.len())) };
    let mut count = 0usize;
    for b in buffers {
        if !b.m_data.is_null() && b.m_data_byte_size > 0 {
            // SAFETY: `b.m_data` 在 IOProc 回调期间指向长度为 `b.m_data_byte_size` 的有效只读内存。
            let slice = unsafe {
                std::slice::from_raw_parts(b.m_data.cast::<u8>(), b.m_data_byte_size as usize)
            };
            out[count] = slice;
            count += 1;
        }
    }
    count
}
