//! 单应用窗口静默输入路由器的 CoreGraphics / AXUIElement FFI 桥接层。
//!
//! 隔离全部 macOS 原生窗口查询、光标归位、AX 抬窗与 CGEvent 投递（`post_to_pid` / `HID`），
//! 使 `window_router::mod` 保持 100% 安全 Rust 并可脱离真机权限离线单测。
//!
//! 静默输入防坑策略参考自 MIT 协议开源项目
//! [onekb/OpenUU](https://github.com/onekb/OpenUU)（`InputInjector.swift`,
//! `Copyright (c) 2026 onekb`）。

#![allow(unsafe_code)]
#![deny(clippy::undocumented_unsafe_blocks)]
#![deny(missing_docs)]

use std::ffi::{c_void, CStr};
use std::ptr;
use std::sync::OnceLock;
use std::time::Instant;

use core_foundation::array::{CFArray, CFArrayRef};
use core_foundation::base::{CFRelease, CFType, CFTypeRef, TCFType};
use core_foundation::boolean::CFBoolean;
use core_foundation::dictionary::{CFDictionary, CFDictionaryRef};
use core_foundation::number::CFNumber;
use core_foundation::string::{CFString, CFStringRef};
use core_graphics::display::{CGDirectDisplayID, CGDisplay};
use core_graphics::event::{
    CGEvent, CGEventFlags, CGEventTapLocation, CGEventType, CGMouseButton, EventField,
};
use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
use core_graphics::geometry::{CGPoint, CGRect, CGSize};
use foreign_types::ForeignType;

use crate::error::InputError;
use crate::event::PointerButtonKind;
use crate::ffi::{new_line_scroll_event, new_pixel_scroll_event};
use crate::window_router::{WindowRect, WindowTargetInfo};

/// `CGWindowListOption`: 仅包含指定 `window_id`。
const K_CG_WINDOW_LIST_OPTION_INCLUDING_WINDOW: u32 = 1 << 3;
/// `CGWindowListOption`: 仅在屏窗口。
const K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY: u32 = 1 << 0;
/// `CGWindowListOption`: 排除桌面元素。
const K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS: u32 = 1 << 4;

type AXUIElementRef = *mut c_void;
type AXError = i32;
type AxGetWindowFn = unsafe extern "C" fn(AXUIElementRef, *mut u32) -> AXError;

mod raw {
    use super::*;

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        pub(super) fn CGWindowListCopyWindowInfo(
            option: u32,
            relative_to_window: u32,
        ) -> CFArrayRef;

        pub(super) fn CGRectMakeWithDictionaryRepresentation(
            dict: CFDictionaryRef,
            rect: *mut CGRect,
        ) -> bool;

        pub(super) fn CGWarpMouseCursorPosition(new_cursor_position: CGPoint) -> i32;

        pub(super) fn CGAssociateMouseAndMouseCursorPosition(connected: u32) -> i32;

        pub(super) fn CGEventSourceSetLocalEventsSuppressionInterval(
            source: *mut c_void,
            seconds: f64,
        );

        pub(super) fn CGEventSetLocation(event: *mut c_void, location: CGPoint);

        pub(super) fn CGEventPostToPid(pid: libc::pid_t, event: *mut c_void);
    }

    #[link(name = "ApplicationServices", kind = "framework")]
    extern "C" {
        pub(super) fn AXUIElementCreateApplication(pid: libc::pid_t) -> AXUIElementRef;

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
    }
}

/// 窗口鼠标投递参数（供 [`WindowSystemOps`] 抽象消费）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct WindowMousePost {
    pub(crate) kind: WindowMouseEventKind,
    pub(crate) button: PointerButtonKind,
    pub(crate) x: f64,
    pub(crate) y: f64,
    pub(crate) click_state: i64,
    pub(crate) event_number: Option<i64>,
    pub(crate) delta_x: i64,
    pub(crate) delta_y: i64,
    pub(crate) modifiers: u64,
}

/// 鼠标事件子类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WindowMouseEventKind {
    Moved,
    Down,
    Up,
    Dragged,
}

/// 滚轮投递参数。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct WindowScrollPost {
    pub(crate) x: f64,
    pub(crate) y: f64,
    pub(crate) dx: i32,
    pub(crate) dy: i32,
    pub(crate) is_pixel: bool,
    pub(crate) modifiers: u64,
}

/// 键盘投递目标。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KeyPostTarget {
    /// 静默投递到目标进程 PID（`CGEventPostToPid`）。
    Pid(i32),
    /// 投递到全局 HID 事件 tap（系统快捷键、弹窗 `Esc`、`Cmd+W` 或非静默模式）。
    HidTap,
}

/// 窗口静默输入路由器的底层操作系统交互抽象（生产为 [`CgWindowSystemOps`]，测试可注入假桩）。
pub(crate) trait WindowSystemOps: Send {
    fn resolve_window(&self, window_id: u32) -> Option<WindowTargetInfo>;
    fn topmost_window_at_point(&self, x: f64, y: f64) -> Option<WindowTargetInfo>;
    fn target_app_has_open_floating_popover(&self, pid: i32) -> bool;
    fn virtual_display_bounds(&self, display_id: u32) -> Option<WindowRect>;
    fn main_display_bounds(&self) -> WindowRect;
    fn current_cursor_position(&self) -> Option<(f64, f64)>;
    fn warp_cursor(&mut self, x: f64, y: f64);
    fn raise_window_for_pid(
        &mut self,
        pid: i32,
        window_id: u32,
        raw_frame: WindowRect,
        layer: i32,
    ) -> bool;
    fn post_mouse(&mut self, req: WindowMousePost) -> Result<(), InputError>;
    fn post_scroll(&mut self, req: WindowScrollPost) -> Result<(), InputError>;
    fn post_key(
        &mut self,
        keycode: u16,
        pressed: bool,
        is_modifier: bool,
        flags: u64,
        target: KeyPostTarget,
    ) -> Result<(), InputError>;
    fn post_unicode_utf16(
        &mut self,
        utf16_chunk: &[u16],
        target: KeyPostTarget,
    ) -> Result<(), InputError>;
    fn now(&self) -> Instant;
}

/// 生产环境 CoreGraphics + AXUIElement 窗口系统操作实现。
pub struct CgWindowSystemOps {
    source: CGEventSource,
}

// SAFETY: `CGEventSource` 是 CoreFoundation 引用计数对象（`CFRetain`/`CFRelease` 线程安全），
// Quartz Event Services 与 AXUIElement 只经 `&mut self` 串行调用，跨线程移交独占所有权安全。
unsafe impl Send for CgWindowSystemOps {}

impl CgWindowSystemOps {
    /// 构造私有 `CGEventSource`（`local_events_suppression_interval = 0.0`）。
    pub(crate) fn new() -> Result<Self, InputError> {
        let source = CGEventSource::new(CGEventSourceStateID::Private)
            .map_err(|_| InputError::SourceCreateFailed)?;
        // SAFETY: `source` 为刚创建的合法 `CGEventSourceRef`，`0.0` 为合法的秒级抑制间隔。
        unsafe {
            raw::CGEventSourceSetLocalEventsSuppressionInterval(source.as_ptr().cast(), 0.0);
        }
        Ok(Self { source })
    }
}

/// 查询目标进程当前是否存在可见浮动弹窗或上下文菜单（供后台光标归还定时线程直接复用）。
pub(crate) fn query_target_app_has_open_floating_popover(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    let Some(list) = copy_window_info_list(
        K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY | K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS,
        0,
    ) else {
        return false;
    };
    for idx in 0..list.len() {
        let Some(dict) = dict_at(&list, idx) else {
            continue;
        };
        if read_dict_i32(&dict, "kCGWindowOwnerPID") != Some(pid) {
            continue;
        }
        let layer = read_dict_i32(&dict, "kCGWindowLayer").unwrap_or(0);
        if !(1..=1000).contains(&layer) {
            continue;
        }
        if let Some(alpha) = read_dict_f64(&dict, "kCGWindowAlpha") {
            if alpha <= 0.01 {
                continue;
            }
        }
        let Some(bounds) = read_dict_bounds(&dict) else {
            continue;
        };
        if layer >= 100 {
            if bounds.width >= 42.0
                && bounds.height >= 22.0
                && (bounds.width >= 50.0 || bounds.height >= 36.0)
            {
                return true;
            }
        } else if bounds.width >= 84.0 && bounds.height >= 48.0 {
            return true;
        }
    }
    false
}

/// 将宿主机物理光标静默归位至 `(x, y)` 并重新关联硬件鼠标。
pub(crate) fn warp_cursor_and_associate(x: f64, y: f64) {
    // SAFETY: 纯数值坐标传入 CoreGraphics 光标定位与关联接口，无指针借用。
    unsafe {
        let _ = raw::CGWarpMouseCursorPosition(CGPoint { x, y });
        let _ = raw::CGAssociateMouseAndMouseCursorPosition(1);
    }
}

impl WindowSystemOps for CgWindowSystemOps {
    fn resolve_window(&self, window_id: u32) -> Option<WindowTargetInfo> {
        if window_id == 0 {
            return None;
        }
        let list = copy_window_info_list(K_CG_WINDOW_LIST_OPTION_INCLUDING_WINDOW, window_id)?;
        let dict = dict_at(&list, 0)?;
        let pid = read_dict_i32(&dict, "kCGWindowOwnerPID")?;
        if pid <= 0 {
            return None;
        }
        let raw_frame = read_dict_bounds(&dict)?;
        let layer = read_dict_i32(&dict, "kCGWindowLayer").unwrap_or(0);
        Some(WindowTargetInfo {
            window_id,
            pid,
            raw_frame,
            layer,
        })
    }

    fn topmost_window_at_point(&self, x: f64, y: f64) -> Option<WindowTargetInfo> {
        let list = copy_window_info_list(
            K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY | K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS,
            0,
        )?;
        for idx in 0..list.len() {
            let Some(dict) = dict_at(&list, idx) else {
                continue;
            };
            let layer = read_dict_i32(&dict, "kCGWindowLayer").unwrap_or(0);
            if !(0..=105).contains(&layer) {
                continue;
            }
            if let Some(alpha) = read_dict_f64(&dict, "kCGWindowAlpha") {
                if alpha <= 0.01 {
                    continue;
                }
            }
            let Some(bounds) = read_dict_bounds(&dict) else {
                continue;
            };
            if !bounds.contains(x, y) {
                continue;
            }
            let wid = read_dict_u32(&dict, "kCGWindowNumber").unwrap_or(0);
            let pid = read_dict_i32(&dict, "kCGWindowOwnerPID").unwrap_or(0);
            if wid != 0 && pid > 0 {
                return Some(WindowTargetInfo {
                    window_id: wid,
                    pid,
                    raw_frame: bounds,
                    layer,
                });
            }
        }
        None
    }

    fn target_app_has_open_floating_popover(&self, pid: i32) -> bool {
        query_target_app_has_open_floating_popover(pid)
    }

    fn virtual_display_bounds(&self, display_id: u32) -> Option<WindowRect> {
        if display_id == 0 {
            return None;
        }
        let disp = CGDisplay::new(display_id as CGDirectDisplayID);
        let bounds = disp.bounds();
        if bounds.size.width <= 0.0 || bounds.size.height <= 0.0 || disp.display_mode().is_none() {
            return None;
        }
        Some(WindowRect::new(
            bounds.origin.x,
            bounds.origin.y,
            bounds.size.width,
            bounds.size.height,
        ))
    }

    fn main_display_bounds(&self) -> WindowRect {
        let b = CGDisplay::main().bounds();
        WindowRect::new(b.origin.x, b.origin.y, b.size.width, b.size.height)
    }

    fn current_cursor_position(&self) -> Option<(f64, f64)> {
        let src = CGEventSource::new(CGEventSourceStateID::CombinedSessionState).ok()?;
        let ev = CGEvent::new(src).ok()?;
        let p = ev.location();
        (p.x.is_finite() && p.y.is_finite()).then_some((p.x, p.y))
    }

    fn warp_cursor(&mut self, x: f64, y: f64) {
        warp_cursor_and_associate(x, y);
    }

    fn raise_window_for_pid(
        &mut self,
        pid: i32,
        window_id: u32,
        raw_frame: WindowRect,
        layer: i32,
    ) -> bool {
        if pid <= 0 || window_id == 0 || layer > 25 {
            return false;
        }
        ax_raise_specific_window(pid, window_id, raw_frame)
    }

    fn post_mouse(&mut self, req: WindowMousePost) -> Result<(), InputError> {
        let (event_type, cg_button) = match (req.kind, req.button) {
            (WindowMouseEventKind::Moved, _) => (CGEventType::MouseMoved, CGMouseButton::Left),
            (WindowMouseEventKind::Down, PointerButtonKind::Left) => {
                (CGEventType::LeftMouseDown, CGMouseButton::Left)
            }
            (WindowMouseEventKind::Up, PointerButtonKind::Left) => {
                (CGEventType::LeftMouseUp, CGMouseButton::Left)
            }
            (WindowMouseEventKind::Dragged, PointerButtonKind::Left) => {
                (CGEventType::LeftMouseDragged, CGMouseButton::Left)
            }
            (WindowMouseEventKind::Down, PointerButtonKind::Right) => {
                (CGEventType::RightMouseDown, CGMouseButton::Right)
            }
            (WindowMouseEventKind::Up, PointerButtonKind::Right) => {
                (CGEventType::RightMouseUp, CGMouseButton::Right)
            }
            (WindowMouseEventKind::Dragged, PointerButtonKind::Right) => {
                (CGEventType::RightMouseDragged, CGMouseButton::Right)
            }
            (WindowMouseEventKind::Down, PointerButtonKind::Middle) => {
                (CGEventType::OtherMouseDown, CGMouseButton::Center)
            }
            (WindowMouseEventKind::Up, PointerButtonKind::Middle) => {
                (CGEventType::OtherMouseUp, CGMouseButton::Center)
            }
            (WindowMouseEventKind::Dragged, PointerButtonKind::Middle) => {
                (CGEventType::OtherMouseDragged, CGMouseButton::Center)
            }
        };

        let event = CGEvent::new_mouse_event(
            self.source.clone(),
            event_type,
            CGPoint { x: req.x, y: req.y },
            cg_button,
        )
        .map_err(|_| InputError::EventCreateFailed("window_mouse"))?;

        event.set_integer_value_field(EventField::MOUSE_EVENT_CLICK_STATE, req.click_state);
        if let Some(ev_num) = req.event_number {
            event.set_integer_value_field(EventField::MOUSE_EVENT_NUMBER, ev_num);
        }
        if matches!(
            req.kind,
            WindowMouseEventKind::Moved | WindowMouseEventKind::Dragged
        ) {
            event.set_integer_value_field(EventField::MOUSE_EVENT_DELTA_X, req.delta_x);
            event.set_integer_value_field(EventField::MOUSE_EVENT_DELTA_Y, req.delta_y);
        }
        event.set_flags(CGEventFlags::from_bits_retain(req.modifiers));
        event.post(CGEventTapLocation::HID);
        Ok(())
    }

    fn post_scroll(&mut self, req: WindowScrollPost) -> Result<(), InputError> {
        let event = if req.is_pixel {
            new_pixel_scroll_event(self.source.clone(), req.dy, req.dx)
        } else {
            new_line_scroll_event(self.source.clone(), req.dx, req.dy)
        }
        .map_err(|_| InputError::EventCreateFailed("window_scroll"))?;
        // SAFETY: `event.as_ptr()` 为刚创建的合法 `CGEventRef`，坐标为纯值类型。
        unsafe {
            raw::CGEventSetLocation(event.as_ptr().cast(), CGPoint { x: req.x, y: req.y });
        }
        event.set_flags(CGEventFlags::from_bits_retain(req.modifiers));
        event.post(CGEventTapLocation::HID);
        Ok(())
    }

    fn post_key(
        &mut self,
        keycode: u16,
        pressed: bool,
        is_modifier: bool,
        flags: u64,
        target: KeyPostTarget,
    ) -> Result<(), InputError> {
        let event = CGEvent::new_keyboard_event(self.source.clone(), keycode, pressed)
            .map_err(|_| InputError::EventCreateFailed("window_key"))?;
        if is_modifier {
            event.set_type(CGEventType::FlagsChanged);
        }
        event.set_flags(CGEventFlags::from_bits_retain(flags));
        match target {
            KeyPostTarget::Pid(pid) if pid > 0 => {
                // SAFETY: `event.as_ptr()` 为合法 `CGEventRef`，`pid > 0` 为目标进程 PID。
                unsafe {
                    raw::CGEventPostToPid(pid as libc::pid_t, event.as_ptr().cast());
                }
            }
            _ => event.post(CGEventTapLocation::HID),
        }
        Ok(())
    }

    fn post_unicode_utf16(
        &mut self,
        utf16_chunk: &[u16],
        target: KeyPostTarget,
    ) -> Result<(), InputError> {
        if utf16_chunk.is_empty() {
            return Ok(());
        }
        let down = CGEvent::new_keyboard_event(self.source.clone(), 0, true)
            .map_err(|_| InputError::EventCreateFailed("window_unicode_down"))?;
        let up = CGEvent::new_keyboard_event(self.source.clone(), 0, false)
            .map_err(|_| InputError::EventCreateFailed("window_unicode_up"))?;
        down.set_string_from_utf16_unchecked(utf16_chunk);
        up.set_string_from_utf16_unchecked(utf16_chunk);
        match target {
            KeyPostTarget::Pid(pid) if pid > 0 => {
                // SAFETY: `down`/`up` 均为有效 `CGEventRef`，`pid > 0`。
                unsafe {
                    raw::CGEventPostToPid(pid as libc::pid_t, down.as_ptr().cast());
                    raw::CGEventPostToPid(pid as libc::pid_t, up.as_ptr().cast());
                }
            }
            _ => {
                down.post(CGEventTapLocation::HID);
                up.post(CGEventTapLocation::HID);
            }
        }
        Ok(())
    }

    fn now(&self) -> Instant {
        Instant::now()
    }
}

fn copy_window_info_list(option: u32, relative_to: u32) -> Option<CFArray<CFType>> {
    // SAFETY: `CGWindowListCopyWindowInfo` 返回拥有型 `CFArrayRef`（或 NULL），
    // 下方立刻交由 `CFArray::wrap_under_create_rule` RAII 释放。
    let arr_ref = unsafe { raw::CGWindowListCopyWindowInfo(option, relative_to) };
    if arr_ref.is_null() {
        return None;
    }
    // SAFETY: `arr_ref` 非空且按 Create/Copy 规则拥有一次 retain。
    Some(unsafe { CFArray::<CFType>::wrap_under_create_rule(arr_ref) })
}

fn dict_at(list: &CFArray<CFType>, idx: isize) -> Option<CFDictionary<CFString, CFType>> {
    let item = list.get(idx)?;
    item.downcast::<CFDictionary>().map(|raw_dict| {
        let dict_ref = raw_dict.as_concrete_TypeRef();
        // SAFETY: `dict_ref` 为有效 `CFDictionaryRef`，`wrap_under_get_rule` 增加 retain 计数。
        unsafe { CFDictionary::<CFString, CFType>::wrap_under_get_rule(dict_ref) }
    })
}

fn read_dict_i32(dict: &CFDictionary<CFString, CFType>, key: &str) -> Option<i32> {
    let k = CFString::new(key);
    let val = dict.find(&k)?;
    val.downcast::<CFNumber>()?.to_i32()
}

fn read_dict_u32(dict: &CFDictionary<CFString, CFType>, key: &str) -> Option<u32> {
    let k = CFString::new(key);
    let val = dict.find(&k)?;
    let n = val.downcast::<CFNumber>()?;
    n.to_i64().and_then(|v| u32::try_from(v).ok())
}

fn read_dict_f64(dict: &CFDictionary<CFString, CFType>, key: &str) -> Option<f64> {
    let k = CFString::new(key);
    let val = dict.find(&k)?;
    val.downcast::<CFNumber>()?.to_f64()
}

fn read_dict_bounds(dict: &CFDictionary<CFString, CFType>) -> Option<WindowRect> {
    let k = CFString::new("kCGWindowBounds");
    let val = dict.find(&k)?;
    let bounds_dict = val.downcast::<CFDictionary>()?;
    let mut rect = CGRect {
        origin: CGPoint { x: 0.0, y: 0.0 },
        size: CGSize {
            width: 0.0,
            height: 0.0,
        },
    };
    // SAFETY: `bounds_dict` 是有效 `CFDictionaryRef`，`rect` 是有效栈上可写 `CGRect`。
    let ok = unsafe {
        raw::CGRectMakeWithDictionaryRepresentation(bounds_dict.as_concrete_TypeRef(), &mut rect)
    };
    if !ok {
        return None;
    }
    Some(WindowRect::new(
        rect.origin.x,
        rect.origin.y,
        rect.size.width,
        rect.size.height,
    ))
}

fn resolve_ax_get_window_fn() -> Option<AxGetWindowFn> {
    static FN_CACHE: OnceLock<Option<AxGetWindowFn>> = OnceLock::new();
    *FN_CACHE.get_or_init(|| {
        let app_services_path = CStr::from_bytes_with_nul(
            b"/System/Library/Frameworks/ApplicationServices.framework/ApplicationServices\0",
        )
        .ok()?;
        let sym_name = CStr::from_bytes_with_nul(b"_AXUIElementGetWindow\0").ok()?;
        // SAFETY: 使用绝对系统路径以 `RTLD_LAZY | RTLD_NOLOAD` 句柄解析官方框架符号，不卸载句柄。
        let handle = unsafe {
            libc::dlopen(
                app_services_path.as_ptr(),
                libc::RTLD_LAZY | libc::RTLD_NOLOAD,
            )
        };
        let lookup_handle = if handle.is_null() {
            libc::RTLD_DEFAULT
        } else {
            handle
        };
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

struct OwnedCf(CFTypeRef);

impl Drop for OwnedCf {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` 是 Create/Copy 规则返回的拥有型非空 CF 引用，仅释放一次。
            unsafe { CFRelease(self.0) };
        }
    }
}

/// 仅对精确匹配 `window_id` 的 AX 窗口取消最小化并置前（绝不盲抬 `windows[0]`）。
fn ax_raise_specific_window(pid: i32, window_id: u32, _raw_frame: WindowRect) -> bool {
    let Some(ax_get_win) = resolve_ax_get_window_fn() else {
        return false;
    };
    // SAFETY: `pid > 0` 由调用方保证，`AXUIElementCreateApplication` 返回拥有型引用。
    let app_el = unsafe { raw::AXUIElementCreateApplication(pid as libc::pid_t) };
    if app_el.is_null() {
        return false;
    }
    let _app_guard = OwnedCf(app_el.cast());

    let attr_windows = CFString::new("AXWindows");
    let mut windows_val: CFTypeRef = ptr::null();
    // SAFETY: `app_el` 与 `attr_windows` 均有效，`windows_val` 接收 Copy 规则所有权。
    let err = unsafe {
        raw::AXUIElementCopyAttributeValue(
            app_el,
            attr_windows.as_concrete_TypeRef(),
            &mut windows_val,
        )
    };
    if err != 0 || windows_val.is_null() {
        return false;
    }
    // SAFETY: `windows_val` 为 `AXWindows` 返回的拥有型 `CFArrayRef`。
    let arr = unsafe { CFArray::<CFType>::wrap_under_create_rule(windows_val as CFArrayRef) };
    for idx in 0..arr.len() {
        let Some(item) = arr.get(idx) else {
            continue;
        };
        let win_el = item.as_CFTypeRef() as AXUIElementRef;
        let mut matched_id: u32 = 0;
        // SAFETY: `win_el` 为数组内存活的 `AXUIElementRef`，`matched_id` 为有效栈变量。
        let id_err = unsafe { ax_get_win(win_el, &mut matched_id) };
        if id_err == 0 && matched_id == window_id {
            let attr_min = CFString::new("AXMinimized");
            let attr_main = CFString::new("AXMain");
            let attr_focused = CFString::new("AXFocused");
            let action_raise = CFString::new("AXRaise");
            let cf_false = CFBoolean::false_value();
            let cf_true = CFBoolean::true_value();
            // SAFETY: `win_el` 与各属性名/布尔值均在本作用域内存活有效。
            unsafe {
                let _ = raw::AXUIElementSetAttributeValue(
                    win_el,
                    attr_min.as_concrete_TypeRef(),
                    cf_false.as_CFTypeRef(),
                );
                let _ = raw::AXUIElementSetAttributeValue(
                    win_el,
                    attr_main.as_concrete_TypeRef(),
                    cf_true.as_CFTypeRef(),
                );
                let _ = raw::AXUIElementSetAttributeValue(
                    win_el,
                    attr_focused.as_concrete_TypeRef(),
                    cf_true.as_CFTypeRef(),
                );
                let _ = raw::AXUIElementPerformAction(win_el, action_raise.as_concrete_TypeRef());
            }
            return true;
        }
    }
    false
}
