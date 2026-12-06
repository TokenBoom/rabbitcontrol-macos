//! macOS `AXUIElement` 原生四路并集枚举、精确匹配与窗口操作 FFI（由 [`super`] 按 macOS 挂载）。

#![allow(unsafe_code)]
#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::undocumented_unsafe_blocks)]
#![deny(missing_docs)]

use std::ffi::{c_char, c_void, CString};
use std::ptr::NonNull;
use std::sync::{Once, OnceLock};

use objc2::msg_send;
use objc2::runtime::{AnyClass, AnyObject};
use objc2_core_foundation::{CGPoint, CGSize};

use super::{match_window_candidate, AxRect, AxWindowCandidate};
use crate::window_mode::main_thread::run_on_main_thread_default;
use crate::window_mode::private_apis;

const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
const K_CF_NUMBER_SINT32_TYPE: isize = 3;
const K_AX_VALUE_CGPOINT_TYPE: u32 = 1;
const K_AX_VALUE_CGSIZE_TYPE: u32 = 2;

/// 所有 `AXUIElement` 跨进程 IPC 强制超时（0.25s，STAB-P0-4 防无响应进程阻塞轮询）。
pub const AX_MESSAGING_TIMEOUT_SECS: f32 = 0.25;

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXIsProcessTrusted() -> u8;
    fn AXUIElementGetTypeID() -> usize;
    fn AXUIElementCreateApplication(pid: i32) -> *const c_void;
    fn AXUIElementCreateSystemWide() -> *const c_void;
    fn AXUIElementSetMessagingTimeout(element: *const c_void, timeout_in_seconds: f32) -> i32;
    fn AXUIElementCopyAttributeValue(
        element: *const c_void,
        attribute: *const c_void,
        value: *mut *const c_void,
    ) -> i32;
    fn AXUIElementSetAttributeValue(
        element: *const c_void,
        attribute: *const c_void,
        value: *const c_void,
    ) -> i32;
    fn AXUIElementIsAttributeSettable(
        element: *const c_void,
        attribute: *const c_void,
        settable: *mut u8,
    ) -> i32;
    fn AXUIElementPerformAction(element: *const c_void, action: *const c_void) -> i32;
    fn AXValueGetTypeID() -> usize;
    fn AXValueCreate(the_type: u32, value_ptr: *const c_void) -> *const c_void;
    fn AXValueGetValue(value: *const c_void, the_type: u32, value_ptr: *mut c_void) -> u8;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    static kCFBooleanTrue: *const c_void;
    static kCFBooleanFalse: *const c_void;
    fn CFRetain(cf: *const c_void) -> *const c_void;
    fn CFRelease(cf: *const c_void);
    fn CFEqual(cf1: *const c_void, cf2: *const c_void) -> u8;
    fn CFGetTypeID(cf: *const c_void) -> usize;
    fn CFArrayGetTypeID() -> usize;
    fn CFArrayGetCount(arr: *const c_void) -> isize;
    fn CFArrayGetValueAtIndex(arr: *const c_void, idx: isize) -> *const c_void;
    fn CFBooleanGetTypeID() -> usize;
    fn CFBooleanGetValue(b: *const c_void) -> u8;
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
    fn CFURLGetTypeID() -> usize;
    fn CFURLCopyFileSystemPath(url: *const c_void, path_style: isize) -> *const c_void;
}

#[link(name = "AppKit", kind = "framework")]
extern "C" {}

struct CfOwned(*const c_void);

impl Drop for CfOwned {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` 拥有 +1 CoreFoundation 引用，Drop 成对释放。
            unsafe { CFRelease(self.0) };
        }
    }
}

/// 拥有 +1 引用的 macOS `AXUIElementRef` 安全 RAII 包装。
pub struct AxElement {
    ptr: NonNull<c_void>,
}

// SAFETY: `AXUIElementRef` 是 CoreFoundation 跨进程 Mach 句柄，支持任意线程安全调用与 `CFRelease`。
unsafe impl Send for AxElement {}

impl Clone for AxElement {
    fn clone(&self) -> Self {
        // SAFETY: `self.ptr` 指向有效 `AXUIElementRef`，`CFRetain` 递增引用计数。
        unsafe { CFRetain(self.ptr.as_ptr()) };
        Self { ptr: self.ptr }
    }
}

impl Drop for AxElement {
    fn drop(&mut self) {
        // SAFETY: 本包装持有 +1 引用，Drop 成对释放。
        unsafe { CFRelease(self.ptr.as_ptr()) };
    }
}

impl PartialEq for AxElement {
    fn eq(&self, other: &Self) -> bool {
        // SAFETY: 两者均为有效非空 `CFTypeRef`。
        unsafe { CFEqual(self.ptr.as_ptr(), other.ptr.as_ptr()) != 0 }
    }
}

impl Eq for AxElement {}

/// 进程内仅执行一次：对全局系统根 `AXUIElementCreateSystemWide()` 设置默认 0.25s IPC 超时（STAB-P0-4）。
fn ensure_system_wide_ax_timeout() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        // SAFETY: `AXUIElementCreateSystemWide` 返回 +1 拥有的全局系统根引用或 null。
        let sys = unsafe { AXUIElementCreateSystemWide() };
        if !sys.is_null() {
            let _guard = CfOwned(sys);
            // SAFETY: `sys` 为有效非空 `AXUIElementRef`，设置进程级默认 AX IPC 超时。
            unsafe {
                let _ = AXUIElementSetMessagingTimeout(sys, AX_MESSAGING_TIMEOUT_SECS);
            }
        }
    });
}

impl AxElement {
    /// 返回底层裸 `AXUIElementRef` 指针（不转移所有权）。
    #[must_use]
    pub fn as_ptr(&self) -> *const c_void {
        self.ptr.as_ptr()
    }

    /// 为指定进程 PID 创建顶层应用 `AXUIElement`，并立即设置 0.25s IPC 超时（STAB-P0-4）。
    #[must_use]
    pub fn application(pid: i32) -> Option<Self> {
        if pid <= 0 {
            return None;
        }
        ensure_system_wide_ax_timeout();
        // SAFETY: `AXUIElementCreateApplication` 返回 +1 拥有的 `AXUIElementRef` 或 null。
        let ptr = unsafe { AXUIElementCreateApplication(pid) };
        let non_null = NonNull::new(ptr.cast_mut())?;
        // SAFETY: `non_null` 为刚创建的有效 `AXUIElementRef`，0.25s 超时防止挂起应用阻塞调用线程。
        unsafe {
            let _ = AXUIElementSetMessagingTimeout(non_null.as_ptr(), AX_MESSAGING_TIMEOUT_SECS);
        }
        Some(Self { ptr: non_null })
    }

    fn from_retained(ptr: *const c_void) -> Option<Self> {
        if ptr.is_null() {
            return None;
        }
        // SAFETY: 校验 `ptr` 确为 `AXUIElementRef` 后接管所有权，否则释放避免泄漏。
        if unsafe { CFGetTypeID(ptr) != AXUIElementGetTypeID() } {
            // SAFETY: `ptr` 为调用方转交的 +1 引用。
            unsafe { CFRelease(ptr) };
            return None;
        }
        ensure_system_wide_ax_timeout();
        let non_null = NonNull::new(ptr.cast_mut())?;
        // SAFETY: `non_null` 为有效 `AXUIElementRef`，统一设置 0.25s IPC 超时防止无响应目标阻塞。
        unsafe {
            let _ = AXUIElementSetMessagingTimeout(non_null.as_ptr(), AX_MESSAGING_TIMEOUT_SECS);
        }
        Some(Self { ptr: non_null })
    }

    fn from_borrowed(ptr: *const c_void) -> Option<Self> {
        if ptr.is_null() {
            return None;
        }
        // SAFETY: 仅在确认类型匹配后执行 `CFRetain`。
        if unsafe { CFGetTypeID(ptr) != AXUIElementGetTypeID() } {
            return None;
        }
        // SAFETY: `ptr` 指向有效 `AXUIElementRef`，递增引用计数获取独立所有权。
        unsafe { CFRetain(ptr) };
        ensure_system_wide_ax_timeout();
        let non_null = NonNull::new(ptr.cast_mut())?;
        // SAFETY: `non_null` 为有效 `AXUIElementRef`，统一设置 0.25s IPC 超时防止无响应目标阻塞。
        unsafe {
            let _ = AXUIElementSetMessagingTimeout(non_null.as_ptr(), AX_MESSAGING_TIMEOUT_SECS);
        }
        Some(Self { ptr: non_null })
    }
}

struct StaticCfString(*const c_void);

// SAFETY: 不可变静态 `CFStringRef` 创建后永不释放，跨线程只读安全。
unsafe impl Send for StaticCfString {}
// SAFETY: 同上。
unsafe impl Sync for StaticCfString {}

fn intern_static_cf_string(
    slot: &'static OnceLock<Option<StaticCfString>>,
    literal: &'static str,
) -> Option<*const c_void> {
    slot.get_or_init(|| {
        let owned = make_cf_string(literal)?;
        let ptr = owned.0;
        std::mem::forget(owned);
        Some(StaticCfString(ptr))
    })
    .as_ref()
    .map(|s| s.0)
}

enum CfStringArg {
    Borrowed(*const c_void),
    Owned(CfOwned),
}

impl CfStringArg {
    fn as_ptr(&self) -> *const c_void {
        match self {
            Self::Borrowed(p) => *p,
            Self::Owned(o) => o.0,
        }
    }
}

fn cached_cf_string(s: &str) -> Option<CfStringArg> {
    macro_rules! static_key {
        ($lit:literal) => {{
            static SLOT: OnceLock<Option<StaticCfString>> = OnceLock::new();
            intern_static_cf_string(&SLOT, $lit).map(CfStringArg::Borrowed)
        }};
    }
    match s {
        "AXWindows" => static_key!("AXWindows"),
        "AXChildren" => static_key!("AXChildren"),
        "AXRole" => static_key!("AXRole"),
        "AXMainWindow" => static_key!("AXMainWindow"),
        "AXFocusedWindow" => static_key!("AXFocusedWindow"),
        "AXSubrole" => static_key!("AXSubrole"),
        "AXMinimized" => static_key!("AXMinimized"),
        "AXSize" => static_key!("AXSize"),
        "AXCloseButton" => static_key!("AXCloseButton"),
        "AXTitle" => static_key!("AXTitle"),
        "AXPosition" => static_key!("AXPosition"),
        "AXMain" => static_key!("AXMain"),
        "AXFocused" => static_key!("AXFocused"),
        "AXRaise" => static_key!("AXRaise"),
        "AXEnabled" => static_key!("AXEnabled"),
        "AXPress" => static_key!("AXPress"),
        "AXFrontmost" => static_key!("AXFrontmost"),
        "AXHidden" => static_key!("AXHidden"),
        "AXURL" => static_key!("AXURL"),
        "AXStatusLabel" => static_key!("AXStatusLabel"),
        "AXValue" => static_key!("AXValue"),
        "AXDescription" => static_key!("AXDescription"),
        "AXIsApplicationRunning" => static_key!("AXIsApplicationRunning"),
        _ => make_cf_string(s).map(CfStringArg::Owned),
    }
}

fn make_cf_string(s: &str) -> Option<CfOwned> {
    let cstr = CString::new(s).ok()?;
    // SAFETY: `cstr` 合法 NUL 结尾，UTF-8 编码有效。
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

fn copy_attr_raw(el: &AxElement, attr: &str) -> Option<CfOwned> {
    let key = cached_cf_string(attr)?;
    let mut out: *const c_void = std::ptr::null();
    // SAFETY: `el` 与 `key` 均为有效 CoreFoundation 引用，`out` 接收 +1 引用。
    let err = unsafe { AXUIElementCopyAttributeValue(el.as_ptr(), key.as_ptr(), &mut out) };
    if err == 0 && !out.is_null() {
        Some(CfOwned(out))
    } else {
        None
    }
}

/// 无弹窗查询当前进程是否拥有辅助功能权限。
pub fn ax_is_process_trusted() -> bool {
    // SAFETY: 无参纯查询函数，不触发系统权限弹窗。
    unsafe { AXIsProcessTrusted() != 0 }
}

/// 读取指定 AX 字符串属性。
pub fn ax_string_attr(el: &AxElement, attr: &str) -> Option<String> {
    let raw = copy_attr_raw(el, attr)?;
    cf_string_to_rust(raw.0)
}

/// 读取指定 AX 布尔属性。
pub fn ax_bool_attr(el: &AxElement, attr: &str) -> Option<bool> {
    let raw = copy_attr_raw(el, attr)?;
    // SAFETY: 先检查 `CFBooleanGetTypeID` 再读取布尔值。
    if unsafe { CFGetTypeID(raw.0) == CFBooleanGetTypeID() } {
        // SAFETY: 已确认类型为 `CFBooleanRef`。
        return Some(unsafe { CFBooleanGetValue(raw.0) != 0 });
    }
    // SAFETY: 兼容 `CFNumberRef` 形式布尔值。
    if unsafe { CFGetTypeID(raw.0) == CFNumberGetTypeID() } {
        let mut val: i32 = 0;
        // SAFETY: `val` 为合法 `i32` 栈内存。
        let ok = unsafe {
            CFNumberGetValue(
                raw.0,
                K_CF_NUMBER_SINT32_TYPE,
                std::ptr::addr_of_mut!(val).cast::<c_void>(),
            )
        };
        if ok {
            return Some(val != 0);
        }
    }
    None
}

/// 读取指定 AX URL 属性的文件系统路径（POSIX 风格）。
pub fn ax_url_path_attr(el: &AxElement, attr: &str) -> Option<String> {
    let raw = copy_attr_raw(el, attr)?;
    // SAFETY: 先验证 `CFURLGetTypeID`。
    if unsafe { CFGetTypeID(raw.0) != CFURLGetTypeID() } {
        return None;
    }
    // SAFETY: `kCFURLPOSIXPathStyle == 0`，返回 +1 拥有的 `CFStringRef`。
    let path_cf = unsafe { CFURLCopyFileSystemPath(raw.0, 0) };
    if path_cf.is_null() {
        return None;
    }
    let guard = CfOwned(path_cf);
    cf_string_to_rust(guard.0)
}

/// 读取指定 AX 子元素列表属性（如 `AXChildren` / `AXWindows`）。
pub fn ax_element_list_attr(el: &AxElement, attr: &str) -> Vec<AxElement> {
    let Some(raw) = copy_attr_raw(el, attr) else {
        return Vec::new();
    };
    // SAFETY: 先校验 `CFArrayGetTypeID`。
    if unsafe { CFGetTypeID(raw.0) != CFArrayGetTypeID() } {
        return Vec::new();
    }
    // SAFETY: 已确认为 `CFArrayRef`。
    let count = unsafe { CFArrayGetCount(raw.0) };
    let mut out = Vec::with_capacity(count.max(0) as usize);
    for idx in 0..count {
        // SAFETY: `0 <= idx < count`。
        let item = unsafe { CFArrayGetValueAtIndex(raw.0, idx) };
        if let Some(child) = AxElement::from_borrowed(item) {
            out.push(child);
        }
    }
    out
}

/// 读取元素对应 `CGWindowID`（经 `_AXUIElementGetWindow`）。
pub fn window_id(el: &AxElement) -> Option<u32> {
    // SAFETY: `el.as_ptr()` 为有效 `AXUIElementRef`。
    unsafe { private_apis::ax_element_window_id(el.as_ptr()) }
}

/// 四路并集枚举进程全部 AX 窗口（`kAXWindows` ∪ `kAXChildren(Window)` ∪ `kAXMainWindow` ∪ `kAXFocusedWindow`，`CFEqual` 去重）。
pub fn all_windows(pid: i32) -> Vec<AxElement> {
    let Some(app) = AxElement::application(pid) else {
        return Vec::new();
    };
    let mut list = ax_element_list_attr(&app, "AXWindows");

    for child in ax_element_list_attr(&app, "AXChildren") {
        if ax_string_attr(&child, "AXRole").as_deref() == Some("AXWindow")
            && !list.iter().any(|existing| existing == &child)
        {
            list.push(child);
        }
    }

    for attr in ["AXMainWindow", "AXFocusedWindow"] {
        if let Some(raw) = copy_attr_raw(&app, attr) {
            let ptr = raw.0;
            std::mem::forget(raw);
            if let Some(el) = AxElement::from_retained(ptr) {
                if !list.iter().any(|existing| existing == &el) {
                    list.push(el);
                }
            }
        }
    }
    list
}

/// 严格查找 `window_id` 对应的 AX 窗口（优先精确 `window_id` 短路，避免多余的 `frame` 查询；
/// 未命中时才按严格 4 边 `< 3pt` 匹配，绝不回退 `windows[0]`）。
pub fn find(pid: i32, target_wid: u32, target_frame: Option<AxRect>) -> Option<AxElement> {
    let list = all_windows(pid);
    if list.is_empty() {
        return None;
    }
    if target_wid != 0 {
        for el in &list {
            if window_id(el) == Some(target_wid) {
                return Some(el.clone());
            }
        }
    }
    let expected = target_frame?;
    let candidates: Vec<AxWindowCandidate> = list
        .iter()
        .map(|el| AxWindowCandidate {
            window_id: None,
            frame: frame(el),
        })
        .collect();
    let idx = match_window_candidate(&candidates, 0, Some(expected))?;
    Some(list[idx].clone())
}

/// 严格仅返回 `kAXFocusedWindow` 的窗口 ID（绝不回退 `kAXMainWindow`）。
pub fn focused_window_id(pid: i32) -> Option<u32> {
    let app = AxElement::application(pid)?;
    let raw = copy_attr_raw(&app, "AXFocusedWindow")?;
    let ptr = raw.0;
    std::mem::forget(raw);
    let el = AxElement::from_retained(ptr)?;
    window_id(&el)
}

/// 优先返回 `kAXFocusedWindow`，缺失时回退 `kAXMainWindow` 的窗口 ID。
pub fn focused_or_main_window_id(pid: i32) -> Option<u32> {
    let app = AxElement::application(pid)?;
    for attr in ["AXFocusedWindow", "AXMainWindow"] {
        if let Some(raw) = copy_attr_raw(&app, attr) {
            let ptr = raw.0;
            std::mem::forget(raw);
            if let Some(el) = AxElement::from_retained(ptr) {
                if let Some(wid) = window_id(&el) {
                    return Some(wid);
                }
            }
        }
    }
    None
}

/// 单次读取 `AXSubrole` 同时判定 `(is_standard_or_dialog, is_sheet)`，避免拓扑巡检重复跨进程查询（STAB-P0-4）。
pub fn classify_window_subrole(el: &AxElement) -> (bool, bool) {
    let subrole = ax_string_attr(el, "AXSubrole");
    let is_sheet = subrole.as_deref() == Some("AXSheet");
    let is_std =
        matches!(subrole.as_deref(), Some("AXStandardWindow" | "AXDialog")) || has_close_button(el);
    (is_std, is_sheet)
}

/// 判断是否为标准窗口或对话框（或带关闭按钮的可交互子窗）。
pub fn is_standard_or_dialog_window(el: &AxElement) -> bool {
    classify_window_subrole(el).0
}

/// 判断是否为模态表单窗口（`AXSheet`）。
pub fn is_sheet_window(el: &AxElement) -> bool {
    ax_string_attr(el, "AXSubrole").as_deref() == Some("AXSheet")
}

/// 判断目标进程当前是否处于 `Cmd+H` 隐藏态（`AXHidden == true`）。
pub fn is_app_hidden(pid: i32) -> bool {
    let Some(app) = AxElement::application(pid) else {
        return false;
    };
    ax_bool_attr(&app, "AXHidden").unwrap_or(false)
}

/// 切换目标进程 `AXHidden` 隐藏状态（用于安全救窗/解除隐藏）。
pub fn set_app_hidden(pid: i32, hidden: bool) -> bool {
    let Some(app) = AxElement::application(pid) else {
        return false;
    };
    set_bool_attr(&app, "AXHidden", hidden)
}

/// 判断窗口是否处于最小化状态。
pub fn is_minimized(el: &AxElement) -> bool {
    ax_bool_attr(el, "AXMinimized").unwrap_or(false)
}

/// 检查窗口的 `kAXSize` 属性是否可写。
pub fn is_size_settable(el: &AxElement) -> bool {
    let Some(key) = cached_cf_string("AXSize") else {
        return false;
    };
    let mut settable: u8 = 0;
    // SAFETY: `el` 与 `key` 有效，`settable` 为合法输出缓冲。
    let err = unsafe { AXUIElementIsAttributeSettable(el.as_ptr(), key.as_ptr(), &mut settable) };
    err == 0 && settable != 0
}

/// 检查窗口是否存在可用的关闭按钮（`kAXCloseButton`）。
pub fn has_close_button(el: &AxElement) -> bool {
    copy_attr_raw(el, "AXCloseButton").is_some()
}

/// 读取窗口标题（`kAXTitle`）。
pub fn title(el: &AxElement) -> Option<String> {
    ax_string_attr(el, "AXTitle")
}

/// 读取窗口逻辑边界（`kAXPosition` + `kAXSize`）。
pub fn frame(el: &AxElement) -> Option<AxRect> {
    let pos_raw = copy_attr_raw(el, "AXPosition")?;
    let size_raw = copy_attr_raw(el, "AXSize")?;
    // SAFETY: 先校验两个对象均为 `AXValueRef`。
    if unsafe {
        CFGetTypeID(pos_raw.0) != AXValueGetTypeID()
            || CFGetTypeID(size_raw.0) != AXValueGetTypeID()
    } {
        return None;
    }
    let mut pt = CGPoint::new(0.0, 0.0);
    let mut sz = CGSize::new(0.0, 0.0);
    // SAFETY: 已校验 `AXValueRef` 类型，`pt`/`sz` 布局与 CoreGraphics 一致。
    let ok_pos = unsafe {
        AXValueGetValue(
            pos_raw.0,
            K_AX_VALUE_CGPOINT_TYPE,
            std::ptr::addr_of_mut!(pt).cast::<c_void>(),
        )
    };
    // SAFETY: 同上。
    let ok_size = unsafe {
        AXValueGetValue(
            size_raw.0,
            K_AX_VALUE_CGSIZE_TYPE,
            std::ptr::addr_of_mut!(sz).cast::<c_void>(),
        )
    };
    (ok_pos != 0 && ok_size != 0).then(|| AxRect::new(pt.x, pt.y, sz.width, sz.height))
}

fn set_bool_attr(el: &AxElement, attr: &str, value: bool) -> bool {
    let Some(key) = cached_cf_string(attr) else {
        return false;
    };
    // SAFETY: `kCFBooleanTrue`/`kCFBooleanFalse` 为系统静态 CoreFoundation 常量。
    let cf_val = unsafe {
        if value {
            kCFBooleanTrue
        } else {
            kCFBooleanFalse
        }
    };
    // SAFETY: `el`、`key`、`cf_val` 均有效。
    unsafe { AXUIElementSetAttributeValue(el.as_ptr(), key.as_ptr(), cf_val) == 0 }
}

/// 设置窗口左上角逻辑位置（`kAXPosition`）。
pub fn set_position(el: &AxElement, x: f64, y: f64) -> bool {
    let Some(key) = cached_cf_string("AXPosition") else {
        return false;
    };
    let pt = CGPoint::new(x, y);
    // SAFETY: `pt` 指向合法 `CGPoint`，返回 +1 拥有的 `AXValueRef`。
    let val = unsafe {
        AXValueCreate(
            K_AX_VALUE_CGPOINT_TYPE,
            std::ptr::addr_of!(pt).cast::<c_void>(),
        )
    };
    if val.is_null() {
        return false;
    }
    let guard = CfOwned(val);
    // SAFETY: `el`、`key`、`guard.0` 均有效。
    unsafe { AXUIElementSetAttributeValue(el.as_ptr(), key.as_ptr(), guard.0) == 0 }
}

/// 设置窗口逻辑尺寸（`kAXSize`）。
pub fn set_size(el: &AxElement, width: f64, height: f64) -> bool {
    let Some(key) = cached_cf_string("AXSize") else {
        return false;
    };
    let sz = CGSize::new(width, height);
    // SAFETY: `sz` 指向合法 `CGSize`，返回 +1 拥有的 `AXValueRef`。
    let val = unsafe {
        AXValueCreate(
            K_AX_VALUE_CGSIZE_TYPE,
            std::ptr::addr_of!(sz).cast::<c_void>(),
        )
    };
    if val.is_null() {
        return false;
    }
    let guard = CfOwned(val);
    // SAFETY: `el`、`key`、`guard.0` 均有效。
    unsafe { AXUIElementSetAttributeValue(el.as_ptr(), key.as_ptr(), guard.0) == 0 }
}

/// 取消窗口最小化（`AXMinimized = false`）。
pub fn unminimize(el: &AxElement) -> bool {
    set_bool_attr(el, "AXMinimized", false)
}

/// 置前并聚焦指定 AX 窗口。
pub fn raise(el: &AxElement) {
    let _ = set_bool_attr(el, "AXMinimized", false);
    let _ = set_bool_attr(el, "AXMain", true);
    let _ = set_bool_attr(el, "AXFocused", true);
    if let Some(action) = cached_cf_string("AXRaise") {
        // SAFETY: `el` 与 `action` 均有效。
        let _ = unsafe { AXUIElementPerformAction(el.as_ptr(), action.as_ptr()) };
    }
}

/// 点击窗口自身的 AX 关闭按钮（`kAXCloseButton` -> `kAXPress`）。
pub fn press_close_button(el: &AxElement) -> bool {
    let Some(raw) = copy_attr_raw(el, "AXCloseButton") else {
        return false;
    };
    let ptr = raw.0;
    std::mem::forget(raw);
    let Some(btn) = AxElement::from_retained(ptr) else {
        return false;
    };
    if ax_bool_attr(&btn, "AXEnabled") == Some(false) {
        return false;
    }
    let Some(action) = cached_cf_string("AXPress") else {
        return false;
    };
    // SAFETY: `btn` 与 `action` 均有效。
    unsafe { AXUIElementPerformAction(btn.as_ptr(), action.as_ptr()) == 0 }
}

/// 激活指定进程至前台（先解除隐藏 + `AXFrontmost` + 私有 `_SLPSSetFrontProcessWithOptions(0x200)`，再主线程 `NSRunningApplication::activate` 兜底）。
pub fn activate_process(pid: i32, window_id: u32) {
    if pid <= 1 {
        return;
    }
    if let Some(app) = AxElement::application(pid) {
        let _ = set_bool_attr(&app, "AXHidden", false);
        let _ = set_bool_attr(&app, "AXFrontmost", true);
    }
    let _ = private_apis::set_front_process_with_options(pid, window_id);

    let _ = run_on_main_thread_default(move || {
        let Some(cls) = AnyClass::get(c"NSRunningApplication") else {
            return;
        };
        // SAFETY: 主线程调用公开 AppKit 类方法查找运行中应用。
        let app: *mut AnyObject =
            unsafe { msg_send![cls, runningApplicationWithProcessIdentifier: pid] };
        if app.is_null() {
            return;
        }
        // SAFETY: `app` 非空且在主线程 autoreleasepool 内有效。
        let _: bool = unsafe { msg_send![app, activateWithOptions: 3usize] };
    });
}
