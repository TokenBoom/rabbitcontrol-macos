//! macOS 私有符号绝对路径加载与 CGS Space FFI 实现（由 [`super`] 按 `cfg(target_os = "macos")` 挂载）。

#![allow(unsafe_code)]
#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::undocumented_unsafe_blocks)]
#![deny(missing_docs)]

use std::collections::HashSet;
use std::ffi::{c_char, c_int, c_void, CString};
use std::sync::OnceLock;

use super::{
    is_valid_absolute_framework_path, DisplaySpacesDescriptor, ManagedSpaceEntry,
    PrivateApiAvailability, SpaceSnapshot, APPLICATION_SERVICES_FRAMEWORK_PATH,
    CORE_GRAPHICS_FRAMEWORK_PATH, K_CGS_ALL_SPACES_MASK, K_CPS_USER_GENERATED,
    SKYLIGHT_FRAMEWORK_PATH,
};

type AxGetWindowFn = unsafe extern "C" fn(*const c_void, *mut u32) -> i32;
type GetProcessForPidFn = unsafe extern "C" fn(i32, *mut [u32; 2]) -> i32;
type SetFrontProcessWithOptionsFn = unsafe extern "C" fn(*const [u32; 2], u32, u32) -> i32;
type CgsMainConnectionIdFn = unsafe extern "C" fn() -> u32;
type CgsCopyManagedDisplaySpacesFn = unsafe extern "C" fn(u32) -> *const c_void;
type CgsCopySpacesForWindowsFn = unsafe extern "C" fn(u32, i32, *const c_void) -> *const c_void;

#[derive(Clone, Copy)]
struct FrontProcessSyms {
    get_psn: GetProcessForPidFn,
    set_front: SetFrontProcessWithOptionsFn,
}

#[derive(Clone, Copy)]
struct CgsSpaceSyms {
    main_conn: CgsMainConnectionIdFn,
    copy_display_spaces: CgsCopyManagedDisplaySpacesFn,
    copy_spaces_for_windows: CgsCopySpacesForWindowsFn,
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFRelease(cf: *const c_void);
    fn CFGetTypeID(cf: *const c_void) -> usize;
    fn CFArrayGetTypeID() -> usize;
    fn CFArrayGetCount(arr: *const c_void) -> isize;
    fn CFArrayGetValueAtIndex(arr: *const c_void, idx: isize) -> *const c_void;
    fn CFArrayCreate(
        allocator: *const c_void,
        values: *const *const c_void,
        num_values: isize,
        callbacks: *const c_void,
    ) -> *const c_void;
    fn CFDictionaryGetTypeID() -> usize;
    fn CFDictionaryGetValue(dict: *const c_void, key: *const c_void) -> *const c_void;
    fn CFNumberGetTypeID() -> usize;
    fn CFNumberCreate(
        allocator: *const c_void,
        the_type: isize,
        value_ptr: *const c_void,
    ) -> *const c_void;
    fn CFNumberGetValue(number: *const c_void, the_type: isize, value_ptr: *mut c_void) -> bool;
    fn CFStringCreateWithCString(
        allocator: *const c_void,
        c_str: *const c_char,
        encoding: u32,
    ) -> *const c_void;
    static kCFTypeArrayCallBacks: c_void;
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGSessionCopyCurrentDictionary() -> *const c_void;
}

const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
const K_CF_NUMBER_SINT32_TYPE: isize = 3;
const K_CF_NUMBER_SINT64_TYPE: isize = 4;

struct CfOwned(*const c_void);

impl Drop for CfOwned {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` 由 Create/Copy 语义持有 +1 引用，Drop 时成对释放。
            unsafe { CFRelease(self.0) };
        }
    }
}

fn open_system_framework(path: &str) -> *mut c_void {
    if !is_valid_absolute_framework_path(path) {
        return std::ptr::null_mut();
    }
    let Ok(cpath) = CString::new(path) else {
        return std::ptr::null_mut();
    };
    // SAFETY: `cpath` 为合法 NUL 结尾系统绝对路径，先用 RTLD_NOLOAD 零副作用探测已映射镜像。
    let loaded = unsafe { libc::dlopen(cpath.as_ptr(), libc::RTLD_LAZY | libc::RTLD_NOLOAD) };
    if !loaded.is_null() {
        return loaded;
    }
    // SAFETY: 同上；回退至 RTLD_LAZY | RTLD_LOCAL 按需加载系统框架。
    unsafe { libc::dlopen(cpath.as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL) }
}

fn resolve_symbol(handle: *mut c_void, name: &str) -> *mut c_void {
    if handle.is_null() {
        return std::ptr::null_mut();
    }
    let Ok(cname) = CString::new(name) else {
        return std::ptr::null_mut();
    };
    // SAFETY: `handle` 来自本进程有效的 `dlopen` 返回值，`cname` 合法 NUL 结尾。
    unsafe { libc::dlsym(handle, cname.as_ptr()) }
}

fn ax_get_window_sym() -> Option<AxGetWindowFn> {
    static CACHE: OnceLock<Option<AxGetWindowFn>> = OnceLock::new();
    *CACHE.get_or_init(|| {
        let handle = open_system_framework(APPLICATION_SERVICES_FRAMEWORK_PATH);
        let sym = resolve_symbol(handle, "_AXUIElementGetWindow");
        if sym.is_null() {
            return None;
        }
        // SAFETY: 符号 `_AXUIElementGetWindow` 的 macOS ABI 签名为 `(AXUIElementRef, *mut CGWindowID) -> AXError`。
        Some(unsafe { std::mem::transmute::<*mut c_void, AxGetWindowFn>(sym) })
    })
}

fn front_process_syms() -> Option<FrontProcessSyms> {
    static CACHE: OnceLock<Option<FrontProcessSyms>> = OnceLock::new();
    *CACHE.get_or_init(|| {
        let app_svc = open_system_framework(APPLICATION_SERVICES_FRAMEWORK_PATH);
        let skylight = open_system_framework(SKYLIGHT_FRAMEWORK_PATH);
        let s1 = resolve_symbol(app_svc, "GetProcessForPID");
        let s2 = resolve_symbol(skylight, "_SLPSSetFrontProcessWithOptions");
        if s1.is_null() || s2.is_null() {
            return None;
        }
        // SAFETY: 两个符号的 macOS C ABI 签名与类型别名严格一致。
        Some(unsafe {
            FrontProcessSyms {
                get_psn: std::mem::transmute::<*mut c_void, GetProcessForPidFn>(s1),
                set_front: std::mem::transmute::<*mut c_void, SetFrontProcessWithOptionsFn>(s2),
            }
        })
    })
}

fn cgs_space_syms() -> Option<CgsSpaceSyms> {
    static CACHE: OnceLock<Option<CgsSpaceSyms>> = OnceLock::new();
    *CACHE.get_or_init(|| {
        for path in [
            SKYLIGHT_FRAMEWORK_PATH,
            CORE_GRAPHICS_FRAMEWORK_PATH,
            APPLICATION_SERVICES_FRAMEWORK_PATH,
        ] {
            let handle = open_system_framework(path);
            let s1 = resolve_symbol(handle, "CGSMainConnectionID");
            let s2 = resolve_symbol(handle, "CGSCopyManagedDisplaySpaces");
            let s3 = resolve_symbol(handle, "CGSCopySpacesForWindows");
            if !s1.is_null() && !s2.is_null() && !s3.is_null() {
                // SAFETY: 三个 CGS 私有符号 ABI 与类型别名一致。
                return Some(unsafe {
                    CgsSpaceSyms {
                        main_conn: std::mem::transmute::<*mut c_void, CgsMainConnectionIdFn>(s1),
                        copy_display_spaces: std::mem::transmute::<
                            *mut c_void,
                            CgsCopyManagedDisplaySpacesFn,
                        >(s2),
                        copy_spaces_for_windows: std::mem::transmute::<
                            *mut c_void,
                            CgsCopySpacesForWindowsFn,
                        >(s3),
                    }
                });
            }
        }
        None
    })
}

pub(super) fn cgs_calls_allowed() -> bool {
    if cfg!(test) {
        return false;
    }
    if std::env::var_os("RC_DISABLE_PRIVATE_CGS").is_some_and(|v| v == "1") {
        return false;
    }
    // SAFETY: `CGSessionCopyCurrentDictionary` 为无参公开查询，无图形会话时返回 null。
    let dict = unsafe { CGSessionCopyCurrentDictionary() };
    if dict.is_null() {
        return false;
    }
    let _guard = CfOwned(dict);
    true
}

pub(super) fn availability() -> PrivateApiAvailability {
    PrivateApiAvailability {
        ax_get_window: ax_get_window_sym().is_some(),
        slps_front_process: front_process_syms().is_some(),
        cgs_spaces: cgs_space_syms().is_some(),
        cgs_calls_allowed: cgs_calls_allowed(),
    }
}

pub(super) fn ax_element_window_id(element: *const c_void) -> Option<u32> {
    if element.is_null() {
        return None;
    }
    let sym = ax_get_window_sym()?;
    let mut wid: u32 = 0;
    // SAFETY: `element` 非空且由调用方保证为有效 `AXUIElementRef`；`wid` 指向有效栈内存。
    let err = unsafe { sym(element, &mut wid) };
    if err == 0 && wid != 0 {
        Some(wid)
    } else {
        None
    }
}

pub(super) fn set_front_process_with_options(pid: i32, window_id: u32) -> bool {
    if pid <= 1 || cfg!(test) {
        return false;
    }
    let Some(syms) = front_process_syms() else {
        return false;
    };
    let mut psn = [0u32; 2];
    // SAFETY: `psn` 指向合法的 8 字节 `ProcessSerialNumber` 缓冲。
    let rc = unsafe { (syms.get_psn)(pid, &mut psn) };
    if rc != 0 || (psn[0] == 0 && psn[1] == 0) {
        return false;
    }
    // SAFETY: `psn` 已由 `GetProcessForPID` 初始化，`K_CPS_USER_GENERATED` 为合法选项位。
    let set_rc = unsafe { (syms.set_front)(&psn, window_id, K_CPS_USER_GENERATED) };
    set_rc == 0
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

fn cf_number_to_i64(val: *const c_void) -> Option<i64> {
    if val.is_null() {
        return None;
    }
    // SAFETY: `val` 非空，`CFGetTypeID` 与 `CFNumberGetTypeID` 均安全读取类型标签。
    if unsafe { CFGetTypeID(val) != CFNumberGetTypeID() } {
        return None;
    }
    let mut out: i64 = 0;
    // SAFETY: 已确认 `val` 为 `CFNumberRef`，`out` 指向合法 `i64` 缓冲。
    let ok = unsafe {
        CFNumberGetValue(
            val,
            K_CF_NUMBER_SINT64_TYPE,
            std::ptr::addr_of_mut!(out).cast::<c_void>(),
        )
    };
    if ok {
        Some(out)
    } else {
        None
    }
}

fn cf_dict_get(dict: *const c_void, key: &CfOwned) -> *const c_void {
    if dict.is_null() {
        return std::ptr::null();
    }
    // SAFETY: 先检查 `dict` 为 `CFDictionaryRef`，`key.0` 为有效 `CFStringRef`。
    if unsafe { CFGetTypeID(dict) != CFDictionaryGetTypeID() } {
        return std::ptr::null();
    }
    // SAFETY: 已确认类型有效。
    unsafe { CFDictionaryGetValue(dict, key.0) }
}

pub(super) fn current_space_snapshot() -> Option<SpaceSnapshot> {
    if !cgs_calls_allowed() {
        return None;
    }
    let syms = cgs_space_syms()?;
    // SAFETY: 已通过 `cgs_calls_allowed()` 校验存在 WindowServer 会话。
    let cid = unsafe { (syms.main_conn)() };
    if cid == 0 {
        return None;
    }
    // SAFETY: 已强守卫 `cid != 0`；返回 +1 拥有的 `CFArrayRef`（或 null）。
    let raw_arr = unsafe { (syms.copy_display_spaces)(cid) };
    if raw_arr.is_null() {
        return None;
    }
    let _arr_guard = CfOwned(raw_arr);
    // SAFETY: 确认 `raw_arr` 确为 `CFArrayRef`。
    if unsafe { CFGetTypeID(raw_arr) != CFArrayGetTypeID() } {
        return None;
    }

    let key_current = make_cf_string("Current Space")?;
    let key_managed_id = make_cf_string("ManagedSpaceID")?;
    let key_spaces = make_cf_string("Spaces")?;
    let key_type = make_cf_string("type")?;

    // SAFETY: `raw_arr` 已确认为 `CFArrayRef`。
    let count = unsafe { CFArrayGetCount(raw_arr) };
    let mut descriptors = Vec::with_capacity(count.max(0) as usize);

    for idx in 0..count {
        // SAFETY: `0 <= idx < count`。
        let disp_dict = unsafe { CFArrayGetValueAtIndex(raw_arr, idx) };
        if disp_dict.is_null() {
            continue;
        }
        let cur_dict = cf_dict_get(disp_dict, &key_current);
        let current_space_id = cf_number_to_i64(cf_dict_get(cur_dict, &key_managed_id))
            .and_then(|v| u64::try_from(v).ok())
            .filter(|&v| v != 0);

        let mut spaces = Vec::new();
        let spaces_arr = cf_dict_get(disp_dict, &key_spaces);
        // SAFETY: 先校验非空与 `CFArrayGetTypeID`。
        if !spaces_arr.is_null() && unsafe { CFGetTypeID(spaces_arr) == CFArrayGetTypeID() } {
            // SAFETY: 已确认 `spaces_arr` 为有效 `CFArrayRef`。
            let sp_count = unsafe { CFArrayGetCount(spaces_arr) };
            for s_idx in 0..sp_count {
                // SAFETY: `0 <= s_idx < sp_count`。
                let sp_dict = unsafe { CFArrayGetValueAtIndex(spaces_arr, s_idx) };
                let sp_id = cf_number_to_i64(cf_dict_get(sp_dict, &key_managed_id))
                    .and_then(|v| u64::try_from(v).ok())
                    .unwrap_or(0);
                if sp_id != 0 {
                    let sp_type = cf_number_to_i64(cf_dict_get(sp_dict, &key_type)).unwrap_or(0);
                    spaces.push(ManagedSpaceEntry {
                        space_id: sp_id,
                        space_type: sp_type,
                    });
                }
            }
        }
        descriptors.push(DisplaySpacesDescriptor {
            current_space_id,
            spaces,
        });
    }

    SpaceSnapshot::from_descriptors(cid, &descriptors)
}

pub(super) fn space_ids_for_window(window_id: u32, connection_id: u32) -> HashSet<u64> {
    let mut out = HashSet::new();
    if window_id == 0 || connection_id == 0 || !cgs_calls_allowed() {
        return out;
    }
    let Some(syms) = cgs_space_syms() else {
        return out;
    };
    let wid_i32 = window_id as i32;
    // SAFETY: `wid_i32` 指向合法栈上 `i32`，创建 +1 拥有的 `CFNumberRef`。
    let num = unsafe {
        CFNumberCreate(
            std::ptr::null(),
            K_CF_NUMBER_SINT32_TYPE,
            std::ptr::addr_of!(wid_i32).cast::<c_void>(),
        )
    };
    if num.is_null() {
        return out;
    }
    let _num_guard = CfOwned(num);
    let values = [num];
    // SAFETY: `values` 含 1 个有效 `CFNumberRef`，`kCFTypeArrayCallBacks` 为系统常量。
    let query = unsafe {
        CFArrayCreate(
            std::ptr::null(),
            values.as_ptr(),
            1,
            std::ptr::addr_of!(kCFTypeArrayCallBacks),
        )
    };
    if query.is_null() {
        return out;
    }
    let _query_guard = CfOwned(query);

    // SAFETY: 已强守卫 `connection_id != 0` 且 `query` 为合法单元素 `CFArrayRef`。
    let raw_arr = unsafe {
        (syms.copy_spaces_for_windows)(connection_id, K_CGS_ALL_SPACES_MASK as c_int, query)
    };
    if raw_arr.is_null() {
        return out;
    }
    let _arr_guard = CfOwned(raw_arr);
    // SAFETY: 校验返回值确为 `CFArrayRef`。
    if unsafe { CFGetTypeID(raw_arr) != CFArrayGetTypeID() } {
        return out;
    }
    // SAFETY: 已确认 `raw_arr` 为有效 `CFArrayRef`。
    let count = unsafe { CFArrayGetCount(raw_arr) };
    for idx in 0..count {
        // SAFETY: `0 <= idx < count`。
        let elem = unsafe { CFArrayGetValueAtIndex(raw_arr, idx) };
        if let Some(id) = cf_number_to_i64(elem).and_then(|v| u64::try_from(v).ok()) {
            if id != 0 {
                out.insert(id);
            }
        }
    }
    out
}
