//! 单应用窗口静默输入路由器的 AXUIElement / 进程激活辅助 FFI 模块。
//!
//! 从 `cg_bridge.rs` 拆分独立维护，隔离全部 `AXUIElement` / `SkyLight` / `NSRunningApplication`
//! 跨进程窗口聚焦、抬窗与安全定向关窗逻辑（统一强制 0.25s IPC 超时）。

#![allow(unsafe_code)]
#![deny(clippy::undocumented_unsafe_blocks)]
#![deny(missing_docs)]

use std::ffi::{c_char, c_void, CStr};
use std::ptr;
use std::sync::{Once, OnceLock};
use std::time::Duration;

use core_foundation::array::{CFArray, CFArrayRef};
use core_foundation::base::{CFRelease, CFType, CFTypeRef, TCFType};
use core_foundation::boolean::CFBoolean;
use core_foundation::string::{CFString, CFStringRef};
use core_graphics::event::{CGEvent, CGEventTapLocation};
use core_graphics::event_source::CGEventSource;
use core_graphics::geometry::{CGPoint, CGSize};

use crate::window_router::geometry::TargetFocusStatus;
use crate::window_router::WindowRect;

/// 所有 `AXUIElement` 跨进程 IPC 强制超时（0.25s，防止无响应应用拖垮输入线程）。
const AX_MESSAGING_TIMEOUT_SECS: f32 = 0.25;
/// AX 严格四边匹配容差（逻辑点）。
const AX_FRAME_MATCH_TOLERANCE_PT: f64 = 3.0;
const K_AX_VALUE_CGPOINT_TYPE: u32 = 1;
const K_AX_VALUE_CGSIZE_TYPE: u32 = 2;
const K_CPS_USER_GENERATED: u32 = 0x200;
/// `NSApplicationActivateIgnoringOtherApps`（仅激活目标应用，不拉起其全部无关窗口）。
const NS_APP_ACTIVATE_IGNORING_OTHER_APPS: usize = 1 << 1;

type AXUIElementRef = *mut c_void;
type AXError = i32;
type AxGetWindowFn = unsafe extern "C" fn(AXUIElementRef, *mut u32) -> AXError;
type GetProcessForPidFn = unsafe extern "C" fn(i32, *mut [u32; 2]) -> i32;
type SetFrontProcessWithOptionsFn = unsafe extern "C" fn(*const [u32; 2], u32, u32) -> i32;

#[derive(Clone, Copy)]
struct FrontProcessSyms {
    get_psn: GetProcessForPidFn,
    set_front: SetFrontProcessWithOptionsFn,
}

mod raw {
    use super::*;

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        pub(super) fn CFRetain(cf: CFTypeRef) -> CFTypeRef;
        pub(super) fn CFEqual(cf1: CFTypeRef, cf2: CFTypeRef) -> u8;
        pub(super) fn CFGetTypeID(cf: CFTypeRef) -> usize;
        pub(super) fn CFArrayGetTypeID() -> usize;
        pub(super) fn CFBooleanGetTypeID() -> usize;
        pub(super) fn CFBooleanGetValue(b: CFTypeRef) -> u8;
        pub(super) fn CFStringGetTypeID() -> usize;
    }

    #[link(name = "ApplicationServices", kind = "framework")]
    extern "C" {
        pub(super) fn AXUIElementGetTypeID() -> usize;
        pub(super) fn AXUIElementCreateApplication(pid: libc::pid_t) -> AXUIElementRef;
        pub(super) fn AXUIElementCreateSystemWide() -> AXUIElementRef;
        pub(super) fn AXUIElementSetMessagingTimeout(
            element: AXUIElementRef,
            timeout_in_seconds: f32,
        ) -> AXError;
        pub(super) fn AXUIElementGetPid(element: AXUIElementRef, pid: *mut libc::pid_t) -> AXError;
        pub(super) fn AXUIElementCopyAttributeValue(
            element: AXUIElementRef,
            attribute: CFStringRef,
            value: *mut CFTypeRef,
        ) -> AXError;
        pub(super) fn AXUIElementSetAttributeValue(
            element: AXUIElementRef,
            attribute: CFStringRef,
            value: CFTypeRef,
        ) -> AXError;
        pub(super) fn AXUIElementPerformAction(
            element: AXUIElementRef,
            action: CFStringRef,
        ) -> AXError;
        pub(super) fn AXValueGetTypeID() -> usize;
        pub(super) fn AXValueGetValue(
            value: CFTypeRef,
            the_type: u32,
            value_ptr: *mut c_void,
        ) -> u8;
    }

    #[link(name = "AppKit", kind = "framework")]
    extern "C" {}

    #[link(name = "objc", kind = "dylib")]
    extern "C" {
        pub(super) fn objc_getClass(name: *const c_char) -> *mut c_void;
        pub(super) fn sel_registerName(name: *const c_char) -> *mut c_void;
        pub(super) fn objc_autoreleasePoolPush() -> *mut c_void;
        pub(super) fn objc_autoreleasePoolPop(pool: *mut c_void);
        pub(super) fn objc_msgSend();
    }
}

struct StaticCfKey(CFStringRef);

// SAFETY: 不可变静态 `CFStringRef` 一旦初始化即永不释放、全线程只读安全。
unsafe impl Send for StaticCfKey {}
// SAFETY: 同上。
unsafe impl Sync for StaticCfKey {}

fn intern_cf_key(slot: &'static OnceLock<StaticCfKey>, literal: &'static str) -> CFStringRef {
    slot.get_or_init(|| {
        let cf = CFString::new(literal);
        let ptr = cf.as_concrete_TypeRef();
        std::mem::forget(cf);
        StaticCfKey(ptr)
    })
    .0
}

macro_rules! static_cf_key {
    ($fn_name:ident, $lit:literal) => {
        fn $fn_name() -> CFStringRef {
            static KEY: OnceLock<StaticCfKey> = OnceLock::new();
            intern_cf_key(&KEY, $lit)
        }
    };
}

static_cf_key!(cf_ax_windows, "AXWindows");
static_cf_key!(cf_ax_children, "AXChildren");
static_cf_key!(cf_ax_role, "AXRole");
static_cf_key!(cf_ax_main_window, "AXMainWindow");
static_cf_key!(cf_ax_focused_window, "AXFocusedWindow");
static_cf_key!(cf_ax_focused_app, "AXFocusedApplication");
static_cf_key!(cf_ax_minimized, "AXMinimized");
static_cf_key!(cf_ax_main, "AXMain");
static_cf_key!(cf_ax_focused, "AXFocused");
static_cf_key!(cf_ax_raise, "AXRaise");
static_cf_key!(cf_ax_frontmost, "AXFrontmost");
static_cf_key!(cf_ax_hidden, "AXHidden");
static_cf_key!(cf_ax_close_button, "AXCloseButton");
static_cf_key!(cf_ax_enabled, "AXEnabled");
static_cf_key!(cf_ax_press, "AXPress");
static_cf_key!(cf_ax_subrole, "AXSubrole");
static_cf_key!(cf_ax_position, "AXPosition");
static_cf_key!(cf_ax_size, "AXSize");

fn open_system_framework(path: &'static [u8]) -> *mut c_void {
    let Ok(cpath) = CStr::from_bytes_with_nul(path) else {
        return ptr::null_mut();
    };
    // SAFETY: 使用系统绝对路径先以 `RTLD_LAZY | RTLD_NOLOAD` 零副作用探测已映射镜像。
    let handle = unsafe { libc::dlopen(cpath.as_ptr(), libc::RTLD_LAZY | libc::RTLD_NOLOAD) };
    if !handle.is_null() {
        return handle;
    }
    // SAFETY: 回退至按需本地加载官方系统框架，不卸载句柄。
    unsafe { libc::dlopen(cpath.as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL) }
}

fn resolve_ax_get_window_fn() -> Option<AxGetWindowFn> {
    static FN_CACHE: OnceLock<Option<AxGetWindowFn>> = OnceLock::new();
    *FN_CACHE.get_or_init(|| {
        let handle = open_system_framework(
            b"/System/Library/Frameworks/ApplicationServices.framework/ApplicationServices\0",
        );
        let lookup_handle = if handle.is_null() {
            libc::RTLD_DEFAULT
        } else {
            handle
        };
        let sym_name = c"_AXUIElementGetWindow";
        // SAFETY: `sym_name` 为合法 NUL 结尾 C 字符串，`dlsym` 返回可为空函数地址。
        let sym = unsafe { libc::dlsym(lookup_handle, sym_name.as_ptr()) };
        if sym.is_null() {
            None
        } else {
            // SAFETY: `_AXUIElementGetWindow` 的 ABI 签名为 `AXError(AXUIElementRef, CGWindowID*)`。
            Some(unsafe { std::mem::transmute::<*mut c_void, AxGetWindowFn>(sym) })
        }
    })
}

fn resolve_front_process_syms() -> Option<FrontProcessSyms> {
    static CACHE: OnceLock<Option<FrontProcessSyms>> = OnceLock::new();
    *CACHE.get_or_init(|| {
        let app_svc = open_system_framework(
            b"/System/Library/Frameworks/ApplicationServices.framework/ApplicationServices\0",
        );
        let skylight = open_system_framework(
            b"/System/Library/PrivateFrameworks/SkyLight.framework/SkyLight\0",
        );
        if app_svc.is_null() || skylight.is_null() {
            return None;
        }
        let s1_name = c"GetProcessForPID";
        let s2_name = c"_SLPSSetFrontProcessWithOptions";
        // SAFETY: 系统框架句柄与 C 字符串均合法。
        let s1 = unsafe { libc::dlsym(app_svc, s1_name.as_ptr()) };
        // SAFETY: 同上。
        let s2 = unsafe { libc::dlsym(skylight, s2_name.as_ptr()) };
        if s1.is_null() || s2.is_null() {
            return None;
        }
        // SAFETY: 两个 macOS 符号的 C ABI 与对应函数指针类型严格一致。
        Some(unsafe {
            FrontProcessSyms {
                get_psn: std::mem::transmute::<*mut c_void, GetProcessForPidFn>(s1),
                set_front: std::mem::transmute::<*mut c_void, SetFrontProcessWithOptionsFn>(s2),
            }
        })
    })
}

struct OwnedCf(CFTypeRef);

impl OwnedCf {
    fn as_ax(&self) -> AXUIElementRef {
        self.0 as AXUIElementRef
    }
}

impl Drop for OwnedCf {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` 是 Create/Copy 规则返回的拥有型非空 CF 引用，仅释放一次。
            unsafe { CFRelease(self.0) };
        }
    }
}

fn ensure_system_wide_ax_timeout() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        // SAFETY: `AXUIElementCreateSystemWide` 返回 +1 拥有的全局系统根引用或 null。
        let sys_el = unsafe { raw::AXUIElementCreateSystemWide() };
        if !sys_el.is_null() {
            let _guard = OwnedCf(sys_el.cast());
            // SAFETY: `sys_el` 为有效非空 `AXUIElementRef`。
            unsafe {
                let _ = raw::AXUIElementSetMessagingTimeout(sys_el, AX_MESSAGING_TIMEOUT_SECS);
            }
        }
    });
}

fn create_application_ax(pid: i32) -> Option<OwnedCf> {
    if pid <= 0 {
        return None;
    }
    ensure_system_wide_ax_timeout();
    // SAFETY: `pid > 0`，`AXUIElementCreateApplication` 返回 +1 拥有的引用或 null。
    let app_el = unsafe { raw::AXUIElementCreateApplication(pid as libc::pid_t) };
    if app_el.is_null() {
        return None;
    }
    // SAFETY: `app_el` 非空有效，`0.25s` 防止挂起/无响应进程阻塞输入调度线程。
    unsafe {
        let _ = raw::AXUIElementSetMessagingTimeout(app_el, AX_MESSAGING_TIMEOUT_SECS);
    }
    Some(OwnedCf(app_el.cast()))
}

fn ax_copy_attr(el: AXUIElementRef, attr: CFStringRef) -> Option<OwnedCf> {
    let mut val: CFTypeRef = ptr::null();
    // SAFETY: `el` 与 `attr` 均有效，`val` 接收 Copy 规则 +1 所有权。
    let err = unsafe { raw::AXUIElementCopyAttributeValue(el, attr, &mut val) };
    if err == 0 && !val.is_null() {
        // SAFETY: 若返回子对象为 `AXUIElementRef`，统一配置 0.25s IPC 超时防止无响应阻塞。
        unsafe {
            if raw::CFGetTypeID(val) == raw::AXUIElementGetTypeID() {
                let _ =
                    raw::AXUIElementSetMessagingTimeout(val.cast_mut(), AX_MESSAGING_TIMEOUT_SECS);
            }
        }
        Some(OwnedCf(val))
    } else {
        None
    }
}

fn ax_copy_string_attr(el: AXUIElementRef, attr: CFStringRef) -> Option<String> {
    let raw_val = ax_copy_attr(el, attr)?;
    // SAFETY: 先校验 `CFStringGetTypeID`。
    if unsafe { raw::CFGetTypeID(raw_val.0) != raw::CFStringGetTypeID() } {
        return None;
    }
    // SAFETY: 已确认 `raw_val.0` 为 `CFStringRef`，按 get 规则借用读取内容。
    let cf_str = unsafe { CFString::wrap_under_get_rule(raw_val.0 as CFStringRef) };
    Some(cf_str.to_string())
}

fn ax_copy_bool_attr(el: AXUIElementRef, attr: CFStringRef) -> Option<bool> {
    let raw_val = ax_copy_attr(el, attr)?;
    // SAFETY: 先校验 `CFBooleanGetTypeID`。
    if unsafe { raw::CFGetTypeID(raw_val.0) != raw::CFBooleanGetTypeID() } {
        return None;
    }
    // SAFETY: 已确认类型为 `CFBooleanRef`。
    Some(unsafe { raw::CFBooleanGetValue(raw_val.0) != 0 })
}

fn ax_window_id(el: AXUIElementRef) -> Option<u32> {
    let ax_get_win = resolve_ax_get_window_fn()?;
    let mut wid: u32 = 0;
    // SAFETY: `el` 为有效 `AXUIElementRef`，`wid` 为合法栈变量。
    let err = unsafe { ax_get_win(el, &mut wid) };
    (err == 0 && wid != 0).then_some(wid)
}

fn ax_window_frame(el: AXUIElementRef) -> Option<WindowRect> {
    let pos_raw = ax_copy_attr(el, cf_ax_position())?;
    let size_raw = ax_copy_attr(el, cf_ax_size())?;
    // SAFETY: 先校验两者均为 `AXValueRef`。
    if unsafe {
        raw::CFGetTypeID(pos_raw.0) != raw::AXValueGetTypeID()
            || raw::CFGetTypeID(size_raw.0) != raw::AXValueGetTypeID()
    } {
        return None;
    }
    let mut pt = CGPoint::new(0.0, 0.0);
    let mut sz = CGSize::new(0.0, 0.0);
    // SAFETY: 已验证类型，`pt` 布局与 `CGPoint` 一致。
    let ok_pos = unsafe {
        raw::AXValueGetValue(
            pos_raw.0,
            K_AX_VALUE_CGPOINT_TYPE,
            ptr::addr_of_mut!(pt).cast::<c_void>(),
        )
    };
    // SAFETY: 同上，`sz` 布局与 `CGSize` 一致。
    let ok_sz = unsafe {
        raw::AXValueGetValue(
            size_raw.0,
            K_AX_VALUE_CGSIZE_TYPE,
            ptr::addr_of_mut!(sz).cast::<c_void>(),
        )
    };
    (ok_pos != 0 && ok_sz != 0).then(|| WindowRect::new(pt.x, pt.y, sz.width, sz.height))
}

fn push_unique_ax_element(out: &mut Vec<OwnedCf>, candidate: OwnedCf) {
    // SAFETY: 校验 `candidate` 确为 `AXUIElementRef`。
    if unsafe { raw::CFGetTypeID(candidate.0) != raw::AXUIElementGetTypeID() } {
        return;
    }
    for existing in out.iter() {
        // SAFETY: `existing.0` 与 `candidate.0` 均为有效非空 `CFTypeRef`。
        if unsafe { raw::CFEqual(existing.0, candidate.0) != 0 } {
            return;
        }
    }
    out.push(candidate);
}

fn collect_ax_array_elements(el: AXUIElementRef, attr: CFStringRef) -> Vec<OwnedCf> {
    let Some(raw_arr) = ax_copy_attr(el, attr) else {
        return Vec::new();
    };
    // SAFETY: 校验返回值为 `CFArrayRef`。
    if unsafe { raw::CFGetTypeID(raw_arr.0) != raw::CFArrayGetTypeID() } {
        return Vec::new();
    }
    // SAFETY: `raw_arr.0` 已确认为 `CFArrayRef`，按 get 规则遍历并逐项 retain。
    let arr = unsafe { CFArray::<CFType>::wrap_under_get_rule(raw_arr.0 as CFArrayRef) };
    let mut out = Vec::with_capacity(arr.len().max(0) as usize);
    for idx in 0..arr.len() {
        let Some(item) = arr.get(idx) else {
            continue;
        };
        let raw_item = item.as_CFTypeRef();
        if raw_item.is_null() {
            continue;
        }
        // SAFETY: 仅在确认类型为 `AXUIElementRef` 后 retain 获取独立所有权并设 0.25s 超时。
        if unsafe { raw::CFGetTypeID(raw_item) == raw::AXUIElementGetTypeID() } {
            // SAFETY: `raw_item` 为有效 `AXUIElementRef`。
            unsafe {
                raw::CFRetain(raw_item);
                let _ = raw::AXUIElementSetMessagingTimeout(
                    raw_item.cast_mut(),
                    AX_MESSAGING_TIMEOUT_SECS,
                );
            }
            out.push(OwnedCf(raw_item));
        }
    }
    out
}

fn collect_all_ax_windows(app_el: AXUIElementRef) -> Vec<OwnedCf> {
    let mut list = Vec::new();
    for el in collect_ax_array_elements(app_el, cf_ax_windows()) {
        push_unique_ax_element(&mut list, el);
    }
    for child in collect_ax_array_elements(app_el, cf_ax_children()) {
        if ax_copy_string_attr(child.as_ax(), cf_ax_role()).as_deref() == Some("AXWindow") {
            push_unique_ax_element(&mut list, child);
        }
    }
    for attr in [cf_ax_main_window(), cf_ax_focused_window()] {
        if let Some(el) = ax_copy_attr(app_el, attr) {
            push_unique_ax_element(&mut list, el);
        }
    }
    list
}

fn find_specific_ax_window(
    app_el: AXUIElementRef,
    window_id: u32,
    raw_frame: WindowRect,
) -> Option<OwnedCf> {
    let list = collect_all_ax_windows(app_el);
    if list.is_empty() {
        return None;
    }
    if window_id != 0 {
        for el in &list {
            if ax_window_id(el.as_ax()) == Some(window_id) {
                // SAFETY: `el.0` 为有效 `AXUIElementRef`，递增引用计数返回独立所有权。
                unsafe { raw::CFRetain(el.0) };
                return Some(OwnedCf(el.0));
            }
        }
    }
    if raw_frame.width <= 0.0 || raw_frame.height <= 0.0 {
        return None;
    }
    for el in list {
        if let Some(f) = ax_window_frame(el.as_ax()) {
            let matched = (f.x - raw_frame.x).abs() < AX_FRAME_MATCH_TOLERANCE_PT
                && (f.y - raw_frame.y).abs() < AX_FRAME_MATCH_TOLERANCE_PT
                && (f.width - raw_frame.width).abs() < AX_FRAME_MATCH_TOLERANCE_PT
                && (f.height - raw_frame.height).abs() < AX_FRAME_MATCH_TOLERANCE_PT;
            if matched {
                return Some(el);
            }
        }
    }
    None
}

fn activate_ns_running_app_ignoring_others(pid: i32) {
    if pid <= 1 || cfg!(test) {
        return;
    }
    // SAFETY: Apple 文档明确 `NSRunningApplication` 为线程安全类；在独立 autoreleasepool 内发送公开选择器。
    unsafe {
        let pool = raw::objc_autoreleasePoolPush();
        let cls = raw::objc_getClass(c"NSRunningApplication".as_ptr());
        if !cls.is_null() {
            let sel_find =
                raw::sel_registerName(c"runningApplicationWithProcessIdentifier:".as_ptr());
            let sel_activate = raw::sel_registerName(c"activateWithOptions:".as_ptr());
            let msg_find: unsafe extern "C" fn(*mut c_void, *mut c_void, i32) -> *mut c_void =
                std::mem::transmute(raw::objc_msgSend as *const ());
            let app = msg_find(cls, sel_find, pid);
            if !app.is_null() {
                let msg_act: unsafe extern "C" fn(*mut c_void, *mut c_void, usize) -> u8 =
                    std::mem::transmute(raw::objc_msgSend as *const ());
                let _ = msg_act(app, sel_activate, NS_APP_ACTIVATE_IGNORING_OTHER_APPS);
            }
        }
        raw::objc_autoreleasePoolPop(pool);
    }
}

fn activate_process_before_raise(app_el: AXUIElementRef, pid: i32, window_id: u32) {
    let cf_true = CFBoolean::true_value();
    let cf_false = CFBoolean::false_value();
    // SAFETY: `app_el` 与静态属性键/布尔常量均有效。
    unsafe {
        let _ = raw::AXUIElementSetAttributeValue(app_el, cf_ax_hidden(), cf_false.as_CFTypeRef());
        let _ =
            raw::AXUIElementSetAttributeValue(app_el, cf_ax_frontmost(), cf_true.as_CFTypeRef());
    }
    if !cfg!(test) {
        if let Some(syms) = resolve_front_process_syms() {
            let mut psn = [0u32; 2];
            // SAFETY: `psn` 为 8 字节栈缓冲。
            let rc = unsafe { (syms.get_psn)(pid, &mut psn) };
            if rc == 0 && (psn[0] != 0 || psn[1] != 0) {
                // SAFETY: `psn` 已由 `GetProcessForPID` 初始化，`K_CPS_USER_GENERATED` 为合法标志位。
                let _ = unsafe { (syms.set_front)(&psn, window_id, K_CPS_USER_GENERATED) };
            }
        }
    }
    activate_ns_running_app_ignoring_others(pid);
}

fn raise_ax_window_element(win_el: AXUIElementRef) {
    let cf_false = CFBoolean::false_value();
    let cf_true = CFBoolean::true_value();
    // SAFETY: `win_el` 与各静态属性键/布尔常量均有效。
    unsafe {
        let _ =
            raw::AXUIElementSetAttributeValue(win_el, cf_ax_minimized(), cf_false.as_CFTypeRef());
        let _ = raw::AXUIElementSetAttributeValue(win_el, cf_ax_main(), cf_true.as_CFTypeRef());
        let _ = raw::AXUIElementSetAttributeValue(win_el, cf_ax_focused(), cf_true.as_CFTypeRef());
        let _ = raw::AXUIElementPerformAction(win_el, cf_ax_raise());
    }
}

fn query_frontmost_pid() -> Option<i32> {
    // SAFETY: `AXUIElementCreateSystemWide` 返回拥有型系统根元素引用。
    let sys_el = unsafe { raw::AXUIElementCreateSystemWide() };
    if sys_el.is_null() {
        return None;
    }
    let _sys_guard = OwnedCf(sys_el.cast());
    // SAFETY: 配置 0.25s 超时防止系统服务卡顿阻塞输入线程。
    unsafe {
        let _ = raw::AXUIElementSetMessagingTimeout(sys_el, AX_MESSAGING_TIMEOUT_SECS);
    }
    let focused_app = ax_copy_attr(sys_el, cf_ax_focused_app())?;
    let mut pid: libc::pid_t = 0;
    // SAFETY: `focused_app` 为有效 `AXUIElementRef`，`pid` 为合法栈槽。
    let err = unsafe { raw::AXUIElementGetPid(focused_app.as_ax(), &mut pid) };
    (err == 0 && pid > 0).then_some(pid as i32)
}

fn query_focused_window_id(app_el: AXUIElementRef) -> Option<u32> {
    let focused = ax_copy_attr(app_el, cf_ax_focused_window())?;
    ax_window_id(focused.as_ax())
}

fn is_frameless_preview_window(win_el: AXUIElementRef, layer: i32) -> bool {
    let has_close_btn = ax_copy_attr(win_el, cf_ax_close_button()).is_some();
    if has_close_btn {
        return false;
    }
    if layer > 0 {
        return true;
    }
    ax_copy_string_attr(win_el, cf_ax_subrole()).as_deref() != Some("AXStandardWindow")
}

/// 激活目标进程并按四路并集精确抬起 `window_id`（STAB-P0-7）。
pub(super) fn ax_activate_and_raise_specific_window(
    pid: i32,
    window_id: u32,
    raw_frame: WindowRect,
) -> bool {
    let Some(app_guard) = create_application_ax(pid) else {
        return false;
    };
    activate_process_before_raise(app_guard.as_ax(), pid, window_id);
    let Some(win_guard) = find_specific_ax_window(app_guard.as_ax(), window_id, raw_frame) else {
        return false;
    };
    raise_ax_window_element(win_guard.as_ax());
    true
}

/// 激活并精确聚焦目标窗口，供 `Cmd+W` 决定走 HID 快捷键还是安全定向关窗（UX-P0-2 / P1-3）。
pub(super) fn ax_activate_and_focus_specific_window(
    pid: i32,
    window_id: u32,
    raw_frame: WindowRect,
    layer: i32,
) -> TargetFocusStatus {
    let Some(app_guard) = create_application_ax(pid) else {
        return TargetFocusStatus::NotTargetProcess;
    };
    activate_process_before_raise(app_guard.as_ax(), pid, window_id);
    let win_guard = find_specific_ax_window(app_guard.as_ax(), window_id, raw_frame);
    let frameless_preview = win_guard
        .as_ref()
        .is_some_and(|w| is_frameless_preview_window(w.as_ax(), layer));
    if let Some(ref w) = win_guard {
        raise_ax_window_element(w.as_ax());
    }

    let mut frontmost = false;
    for attempt in 0..4 {
        if attempt == 1 || attempt == 2 {
            std::thread::sleep(Duration::from_millis(15));
        }
        frontmost = query_frontmost_pid() == Some(pid);
        if !frontmost {
            continue;
        }
        if frameless_preview {
            return TargetFocusStatus::FallbackToSpecificClose;
        }
        if query_focused_window_id(app_guard.as_ax()) == Some(window_id) {
            return TargetFocusStatus::TargetWindowFocused;
        }
    }
    if frontmost {
        TargetFocusStatus::FallbackToSpecificClose
    } else {
        TargetFocusStatus::NotTargetProcess
    }
}

/// 对微信无边框预览窗或非焦点目标窗执行安全定向关窗（优先 `AXCloseButton` -> 确认前台后 `Esc`）。
pub(super) fn ax_close_specific_remote_window(
    source: &CGEventSource,
    pid: i32,
    window_id: u32,
    raw_frame: WindowRect,
    layer: i32,
) -> bool {
    let Some(app_guard) = create_application_ax(pid) else {
        return false;
    };
    let Some(win_guard) = find_specific_ax_window(app_guard.as_ax(), window_id, raw_frame) else {
        return false;
    };

    if let Some(btn) = ax_copy_attr(win_guard.as_ax(), cf_ax_close_button()) {
        if ax_copy_bool_attr(btn.as_ax(), cf_ax_enabled()) != Some(false) {
            // SAFETY: `btn` 与静态 `AXPress` 均有效。
            let err = unsafe { raw::AXUIElementPerformAction(btn.as_ax(), cf_ax_press()) };
            if err == 0 {
                return true;
            }
        }
    }

    if is_frameless_preview_window(win_guard.as_ax(), layer) {
        activate_process_before_raise(app_guard.as_ax(), pid, window_id);
        raise_ax_window_element(win_guard.as_ax());
        std::thread::sleep(Duration::from_millis(25));
        if query_frontmost_pid() == Some(pid) {
            if let (Ok(down), Ok(up)) = (
                CGEvent::new_keyboard_event(source.clone(), 53, true),
                CGEvent::new_keyboard_event(source.clone(), 53, false),
            ) {
                down.post(CGEventTapLocation::HID);
                up.post(CGEventTapLocation::HID);
                return true;
            }
        }
    }
    false
}
