//! macOS `CGWindowListCopyWindowInfo` 封装与单窗可见性/边界查询（由 [`super`] 按 macOS 挂载）。

#![allow(unsafe_code)]
#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::undocumented_unsafe_blocks)]
#![deny(missing_docs)]

use std::ffi::{c_char, c_void, CString};

use objc2_core_foundation::{CGPoint, CGRect, CGSize};

use super::{AxRect, CgWindowRecord};

const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
const K_CF_NUMBER_SINT64_TYPE: isize = 4;
const K_CF_NUMBER_FLOAT64_TYPE: isize = 6;
const K_CG_WINDOW_LIST_OPTION_ALL: u32 = 0;
const K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY: u32 = 1 << 0;
const K_CG_WINDOW_LIST_OPTION_INCLUDING_WINDOW: u32 = 1 << 3;
const K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS: u32 = 1 << 4;

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFRelease(cf: *const c_void);
    fn CFGetTypeID(cf: *const c_void) -> usize;
    fn CFArrayGetTypeID() -> usize;
    fn CFArrayGetCount(arr: *const c_void) -> isize;
    fn CFArrayGetValueAtIndex(arr: *const c_void, idx: isize) -> *const c_void;
    fn CFDictionaryGetTypeID() -> usize;
    fn CFDictionaryGetValue(dict: *const c_void, key: *const c_void) -> *const c_void;
    fn CFNumberGetTypeID() -> usize;
    fn CFNumberGetValue(number: *const c_void, the_type: isize, value_ptr: *mut c_void) -> bool;
    fn CFStringGetTypeID() -> usize;
    fn CFStringCreateWithCString(
        allocator: *const c_void,
        c_str: *const c_char,
        encoding: u32,
    ) -> *const c_void;
    fn CFStringGetLength(s: *const c_void) -> isize;
    fn CFStringGetMaximumSizeForEncoding(length: isize, encoding: u32) -> isize;
    fn CFStringGetCString(
        s: *const c_void,
        buffer: *mut c_char,
        buffer_size: isize,
        encoding: u32,
    ) -> u8;
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGWindowListCopyWindowInfo(option: u32, relative_to_window: u32) -> *const c_void;
    fn CGRectMakeWithDictionaryRepresentation(dict: *const c_void, rect: *mut CGRect) -> bool;
}

struct CfOwned(*const c_void);

impl Drop for CfOwned {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` 拥有 +1 CoreFoundation 引用，Drop 成对释放。
            unsafe { CFRelease(self.0) };
        }
    }
}

fn make_cf_string(s: &str) -> Option<CfOwned> {
    let cstr = CString::new(s).ok()?;
    // SAFETY: `cstr` 合法 NUL 结尾，UTF-8 编码常量有效。
    let ptr = unsafe {
        CFStringCreateWithCString(std::ptr::null(), cstr.as_ptr(), K_CF_STRING_ENCODING_UTF8)
    };
    if ptr.is_null() {
        None
    } else {
        Some(CfOwned(ptr))
    }
}

fn cf_string_to_rust(ptr: *const c_void) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    // SAFETY: 先校验类型确为 `CFStringRef`。
    if unsafe { CFGetTypeID(ptr) != CFStringGetTypeID() } {
        return None;
    }
    // SAFETY: `ptr` 已确认为有效 `CFStringRef`，查询 UTF-16 长度与最大 UTF-8 字节容量。
    let max_size = unsafe {
        let len = CFStringGetLength(ptr);
        CFStringGetMaximumSizeForEncoding(len, K_CF_STRING_ENCODING_UTF8)
    };
    if max_size < 0 {
        return None;
    }
    let mut buf = vec![0u8; (max_size as usize) + 1];
    // SAFETY: `buf` 容量至少 `max_size + 1`。
    let ok = unsafe {
        CFStringGetCString(
            ptr,
            buf.as_mut_ptr().cast::<c_char>(),
            buf.len() as isize,
            K_CF_STRING_ENCODING_UTF8,
        )
    };
    if ok == 0 {
        return None;
    }
    let nul = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    Some(String::from_utf8_lossy(&buf[..nul]).into_owned())
}

fn dict_number_i64(dict: *const c_void, key: &CfOwned) -> Option<i64> {
    // SAFETY: `dict` 与 `key.0` 有效；随后校验非空且为 `CFNumberRef`。
    let val = unsafe { CFDictionaryGetValue(dict, key.0) };
    if val.is_null() {
        return None;
    }
    // SAFETY: `val` 非空，校验其类型为 `CFNumberRef`。
    if unsafe { CFGetTypeID(val) != CFNumberGetTypeID() } {
        return None;
    }
    let mut out: i64 = 0;
    // SAFETY: `out` 为合法 `i64` 栈内存。
    let ok = unsafe {
        CFNumberGetValue(
            val,
            K_CF_NUMBER_SINT64_TYPE,
            std::ptr::addr_of_mut!(out).cast::<c_void>(),
        )
    };
    ok.then_some(out)
}

fn dict_number_f64(dict: *const c_void, key: &CfOwned) -> Option<f64> {
    // SAFETY: `dict` 与 `key.0` 有效；随后校验非空且为 `CFNumberRef`。
    let val = unsafe { CFDictionaryGetValue(dict, key.0) };
    if val.is_null() {
        return None;
    }
    // SAFETY: `val` 非空，校验其类型为 `CFNumberRef`。
    if unsafe { CFGetTypeID(val) != CFNumberGetTypeID() } {
        return None;
    }
    let mut out: f64 = 0.0;
    // SAFETY: `out` 为合法 `f64` 栈内存。
    let ok = unsafe {
        CFNumberGetValue(
            val,
            K_CF_NUMBER_FLOAT64_TYPE,
            std::ptr::addr_of_mut!(out).cast::<c_void>(),
        )
    };
    ok.then_some(out)
}

fn parse_cg_window_list(raw_arr: *const c_void) -> Vec<CgWindowRecord> {
    if raw_arr.is_null() {
        return Vec::new();
    }
    let _guard = CfOwned(raw_arr);
    // SAFETY: 确认 `raw_arr` 确为 `CFArrayRef`。
    if unsafe { CFGetTypeID(raw_arr) != CFArrayGetTypeID() } {
        return Vec::new();
    }
    let (
        Some(k_num),
        Some(k_pid),
        Some(k_layer),
        Some(k_alpha),
        Some(k_bounds),
        Some(k_name),
        Some(k_owner),
        Some(k_mem),
    ) = (
        make_cf_string("kCGWindowNumber"),
        make_cf_string("kCGWindowOwnerPID"),
        make_cf_string("kCGWindowLayer"),
        make_cf_string("kCGWindowAlpha"),
        make_cf_string("kCGWindowBounds"),
        make_cf_string("kCGWindowName"),
        make_cf_string("kCGWindowOwnerName"),
        make_cf_string("kCGWindowMemoryUsage"),
    )
    else {
        return Vec::new();
    };

    // SAFETY: 已确认为 `CFArrayRef`。
    let count = unsafe { CFArrayGetCount(raw_arr) };
    let mut out = Vec::with_capacity(count.max(0) as usize);
    for idx in 0..count {
        // SAFETY: `0 <= idx < count`。
        let dict = unsafe { CFArrayGetValueAtIndex(raw_arr, idx) };
        if dict.is_null() {
            continue;
        }
        // SAFETY: `dict` 非空，校验其为 `CFDictionaryRef`。
        if unsafe { CFGetTypeID(dict) != CFDictionaryGetTypeID() } {
            continue;
        }
        let wid = dict_number_i64(dict, &k_num)
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(0);
        if wid == 0 {
            continue;
        }
        let owner_pid = dict_number_i64(dict, &k_pid)
            .and_then(|v| i32::try_from(v).ok())
            .unwrap_or(0);
        let layer = dict_number_i64(dict, &k_layer)
            .and_then(|v| i32::try_from(v).ok())
            .unwrap_or(-1);
        let alpha = dict_number_f64(dict, &k_alpha).unwrap_or(1.0);
        let memory_usage = dict_number_i64(dict, &k_mem).unwrap_or(0);

        // SAFETY: `dict` 与 `k_bounds` 有效，提取 `CFDictionaryRef` 并解析 `CGRect`。
        let bounds_dict = unsafe { CFDictionaryGetValue(dict, k_bounds.0) };
        let mut cg_rect = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(0.0, 0.0));
        let bounds = if !bounds_dict.is_null() {
            // SAFETY: `bounds_dict` 非空，先校验为 `CFDictionaryRef` 再解析 `CGRect`。
            let ok = unsafe {
                CFGetTypeID(bounds_dict) == CFDictionaryGetTypeID()
                    && CGRectMakeWithDictionaryRepresentation(bounds_dict, &mut cg_rect)
            };
            if ok {
                AxRect::new(
                    cg_rect.origin.x,
                    cg_rect.origin.y,
                    cg_rect.size.width,
                    cg_rect.size.height,
                )
            } else {
                AxRect::default()
            }
        } else {
            AxRect::default()
        };

        // SAFETY: `dict` 与 `k_name`/`k_owner` 均为有效 CoreFoundation 引用。
        let (name_raw, owner_raw) = unsafe {
            (
                CFDictionaryGetValue(dict, k_name.0),
                CFDictionaryGetValue(dict, k_owner.0),
            )
        };
        let name = cf_string_to_rust(name_raw).unwrap_or_default();
        let owner_name = cf_string_to_rust(owner_raw).unwrap_or_default();

        out.push(CgWindowRecord {
            window_id: wid,
            owner_pid,
            layer,
            alpha,
            bounds,
            name,
            owner_name,
            memory_usage,
        });
    }
    out
}

/// 枚举 `CGWindowListCopyWindowInfo` 窗口列表（按 Z-order 从前到后排序）。
pub fn list_cg_windows(on_screen_only: bool) -> Vec<CgWindowRecord> {
    let opt = if on_screen_only {
        K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY | K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS
    } else {
        K_CG_WINDOW_LIST_OPTION_ALL | K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS
    };
    // SAFETY: `CGWindowListCopyWindowInfo` 为公开线程安全 CoreGraphics API，返回 +1 `CFArrayRef`。
    let raw = unsafe { CGWindowListCopyWindowInfo(opt, 0) };
    parse_cg_window_list(raw)
}

/// 查询单个 `window_id` 的实时 `CGWindowRecord`。
pub fn cg_window_info_single(window_id: u32) -> Option<CgWindowRecord> {
    if window_id == 0 {
        return None;
    }
    // SAFETY: 公开 CoreGraphics API，按 `optionIncludingWindow` 查询单窗。
    let raw =
        unsafe { CGWindowListCopyWindowInfo(K_CG_WINDOW_LIST_OPTION_INCLUDING_WINDOW, window_id) };
    parse_cg_window_list(raw).into_iter().next()
}

/// 查询单个窗口是否仍在屏幕上可见（`alpha > 0.01`）。
pub fn is_window_on_screen(window_id: u32) -> bool {
    if window_id == 0 {
        return false;
    }
    let opt = K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY | K_CG_WINDOW_LIST_OPTION_INCLUDING_WINDOW;
    // SAFETY: 公开 CoreGraphics API。
    let raw = unsafe { CGWindowListCopyWindowInfo(opt, window_id) };
    parse_cg_window_list(raw)
        .into_iter()
        .next()
        .is_some_and(|w| w.alpha > 0.01)
}

/// 查询单个窗口实时 `CGWindowBounds`。
pub fn cg_bounds(window_id: u32) -> Option<AxRect> {
    cg_window_info_single(window_id).map(|w| w.bounds)
}

/// 检查 `pid` 是否除 `excluding_wid` 外还存在其他可见普通窗口。
pub fn has_other_normal_on_screen_window(pid: i32, excluding_wid: u32) -> bool {
    if pid <= 0 {
        return false;
    }
    list_cg_windows(true).into_iter().any(|w| {
        w.owner_pid == pid
            && w.window_id != excluding_wid
            && w.alpha > 0.01
            && (0..=25).contains(&w.layer)
            && w.bounds.width >= 140.0
            && w.bounds.height >= 120.0
    })
}
