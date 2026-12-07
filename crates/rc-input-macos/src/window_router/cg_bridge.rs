//! 单应用窗口静默输入路由器的 CoreGraphics / AXUIElement FFI 桥接层。
//!
//! 隔离全部 macOS 原生窗口查询、光标归位、进程激活、四路并集 AX 抬窗、精确关窗与 CGEvent 投递
//! （`post_to_pid` / `HID`），使 `window_router::mod` 保持 100% 安全 Rust 并可脱离真机权限离线单测。
//!
//! 静默输入防坑策略参考自 MIT 协议开源项目
//! [onekb/OpenUU](https://github.com/onekb/OpenUU)（`InputInjector.swift`,
//! `Copyright (c) 2026 onekb`）。

#![allow(unsafe_code)]
#![deny(clippy::undocumented_unsafe_blocks)]
#![deny(missing_docs)]

use std::ffi::{c_char, c_void, CStr};
use std::ptr;
use std::sync::{Once, OnceLock};
use std::time::{Duration, Instant};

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
use crate::ffi::{new_line_scroll_event, new_pixel_scroll_event};
use crate::window_router::geometry::{is_transient_floating_popover, other_mouse_button_number};
use crate::window_router::{WindowRect, WindowTargetInfo};
use rc_input::MouseButton;

/// `CGWindowListOption`: 仅包含指定 `window_id`。
const K_CG_WINDOW_LIST_OPTION_INCLUDING_WINDOW: u32 = 1 << 3;
/// `CGWindowListOption`: 仅在屏窗口。
const K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY: u32 = 1 << 0;
/// `CGWindowListOption`: 排除桌面元素。
const K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS: u32 = 1 << 4;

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
        pub(super) fn CFDictionaryGetValue(dict: CFDictionaryRef, key: *const c_void) -> CFTypeRef;
    }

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

/// 进程内常驻只读 `CFStringRef` 包装，用于热点字典键与 AX 属性名零分配复用。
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

static_cf_key!(cf_key_owner_pid, "kCGWindowOwnerPID");
static_cf_key!(cf_key_layer, "kCGWindowLayer");
static_cf_key!(cf_key_alpha, "kCGWindowAlpha");
static_cf_key!(cf_key_number, "kCGWindowNumber");
static_cf_key!(cf_key_bounds, "kCGWindowBounds");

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

pub(crate) use crate::window_router::geometry::{
    KeyPostTarget, TargetFocusStatus, WindowMouseEventKind, WindowMousePost, WindowScrollPost,
};

/// 窗口静默输入路由器的底层操作系统交互抽象（生产为 [`CgWindowSystemOps`]，测试可注入假桩）。
pub(crate) trait WindowSystemOps: Send {
    fn resolve_window(&self, window_id: u32) -> Option<WindowTargetInfo>;
    fn topmost_window_at_point(&self, x: f64, y: f64, target_pid: i32) -> Option<WindowTargetInfo>;
    /// 返回按 Z 序排列的候选在屏窗口列表（上限 `MAX_OCCLUSION_SNAPSHOT_WINDOWS`）；
    /// 默认返回 `None`，供离线测试桩无缝回退至 [`Self::topmost_window_at_point`]。
    fn snapshot_onscreen_windows(&self, _target_pid: i32) -> Option<Vec<WindowTargetInfo>> {
        None
    }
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
    fn activate_and_focus_specific_window(
        &mut self,
        pid: i32,
        window_id: u32,
        raw_frame: WindowRect,
        layer: i32,
    ) -> TargetFocusStatus;
    fn close_specific_remote_window(
        &mut self,
        pid: i32,
        window_id: u32,
        raw_frame: WindowRect,
        layer: i32,
    ) -> bool;
    fn settle_sleep(&mut self, duration: Duration);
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

/// 查询目标进程当前是否存在可见瞬时浮动弹窗或上下文菜单（供后台光标归还定时线程直接复用）。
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
    let key_pid = cf_key_owner_pid();
    let key_layer = cf_key_layer();
    let key_alpha = cf_key_alpha();
    for idx in 0..list.len() {
        let Some(dict) = dict_at(&list, idx) else {
            continue;
        };
        if read_dict_i32(&dict, key_pid) != Some(pid) {
            continue;
        }
        let layer = read_dict_i32(&dict, key_layer).unwrap_or(0);
        if !(1..=105).contains(&layer) {
            continue;
        }
        if let Some(alpha) = read_dict_f64(&dict, key_alpha) {
            if alpha <= 0.01 {
                continue;
            }
        }
        let Some(bounds) = read_dict_bounds(&dict) else {
            continue;
        };
        if is_transient_floating_popover(layer, bounds.width, bounds.height) {
            return true;
        }
    }
    false
}

/// 按 Z 序采集在屏候选窗口（支持可选坐标命中过滤与最大条数上限）。
fn collect_onscreen_candidates(
    target_pid: i32,
    point: Option<(f64, f64)>,
    limit: usize,
) -> Option<Vec<WindowTargetInfo>> {
    let list = copy_window_info_list(
        K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY | K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS,
        0,
    )?;
    let (key_layer, key_alpha, key_num, key_pid) = (
        cf_key_layer(),
        cf_key_alpha(),
        cf_key_number(),
        cf_key_owner_pid(),
    );
    let mut out = Vec::with_capacity((list.len() as usize).min(limit));
    for idx in 0..list.len() {
        if out.len() >= limit {
            break;
        }
        let Some(dict) = dict_at(&list, idx) else {
            continue;
        };
        let layer = read_dict_i32(&dict, key_layer).unwrap_or(0);
        let pid = read_dict_i32(&dict, key_pid).unwrap_or(0);
        let alpha = read_dict_f64(&dict, key_alpha).unwrap_or(1.0);
        let Some(bounds) = read_dict_bounds(&dict) else {
            continue;
        };
        if !super::geometry::is_topmost_hit_candidate(layer, pid, target_pid, alpha, bounds) {
            continue;
        }
        if let Some((x, y)) = point {
            if !bounds.contains(x, y) {
                continue;
            }
        }
        let wid = read_dict_u32(&dict, key_num).unwrap_or(0);
        if wid != 0 {
            out.push(WindowTargetInfo {
                window_id: wid,
                pid,
                raw_frame: bounds,
                layer,
            });
        }
    }
    Some(out)
}

/// 查询当前系统物理指针的全局桌面坐标（供 `CgWindowSystemOps` 与 `CursorRestoreWorker` 共用）。
pub(crate) fn query_current_cursor_position() -> Option<(f64, f64)> {
    let src = CGEventSource::new(CGEventSourceStateID::CombinedSessionState).ok()?;
    let ev = CGEvent::new(src).ok()?;
    let p = ev.location();
    (p.x.is_finite() && p.y.is_finite()).then_some((p.x, p.y))
}

/// 将宿主机物理光标静默归位至 `(x, y)` 并重新关联硬件鼠标。
pub(crate) fn warp_cursor_and_associate(x: f64, y: f64) {
    // SAFETY: 纯数值坐标传入 CoreGraphics 光标定位与关联接口，无指针借用。
    unsafe {
        let _ = raw::CGWarpMouseCursorPosition(CGPoint { x, y });
        let _ = raw::CGAssociateMouseAndMouseCursorPosition(1);
    }
}

/// 将窗口鼠标事件与 5 键枚举映射为 CoreGraphics 事件类型、按钮枚举与 `MOUSE_EVENT_BUTTON_NUMBER`（P1-3）。
pub(crate) fn window_mouse_cg_mapping(
    kind: WindowMouseEventKind,
    button: MouseButton,
) -> (CGEventType, CGMouseButton, Option<i64>) {
    use MouseButton as B;
    use WindowMouseEventKind as K;
    match (kind, button) {
        (K::Moved, _) => (CGEventType::MouseMoved, CGMouseButton::Left, None),
        (K::Down, B::Left) => (CGEventType::LeftMouseDown, CGMouseButton::Left, None),
        (K::Up, B::Left) => (CGEventType::LeftMouseUp, CGMouseButton::Left, None),
        (K::Dragged, B::Left) => (CGEventType::LeftMouseDragged, CGMouseButton::Left, None),
        (K::Down, B::Right) => (CGEventType::RightMouseDown, CGMouseButton::Right, None),
        (K::Up, B::Right) => (CGEventType::RightMouseUp, CGMouseButton::Right, None),
        (K::Dragged, B::Right) => (CGEventType::RightMouseDragged, CGMouseButton::Right, None),
        (k, b) => {
            let ev = match k {
                K::Down => CGEventType::OtherMouseDown,
                K::Up => CGEventType::OtherMouseUp,
                K::Dragged => CGEventType::OtherMouseDragged,
                K::Moved => CGEventType::MouseMoved,
            };
            (ev, CGMouseButton::Center, other_mouse_button_number(b))
        }
    }
}

impl WindowSystemOps for CgWindowSystemOps {
    fn resolve_window(&self, window_id: u32) -> Option<WindowTargetInfo> {
        if window_id == 0 {
            return None;
        }
        let list = copy_window_info_list(K_CG_WINDOW_LIST_OPTION_INCLUDING_WINDOW, window_id)?;
        let dict = dict_at(&list, 0)?;
        let pid = read_dict_i32(&dict, cf_key_owner_pid())?;
        if pid <= 0 {
            return None;
        }
        let raw_frame = read_dict_bounds(&dict)?;
        let layer = read_dict_i32(&dict, cf_key_layer()).unwrap_or(0);
        Some(WindowTargetInfo {
            window_id,
            pid,
            raw_frame,
            layer,
        })
    }

    fn topmost_window_at_point(&self, x: f64, y: f64, target_pid: i32) -> Option<WindowTargetInfo> {
        collect_onscreen_candidates(target_pid, Some((x, y)), 1)?
            .into_iter()
            .next()
    }

    fn snapshot_onscreen_windows(&self, target_pid: i32) -> Option<Vec<WindowTargetInfo>> {
        collect_onscreen_candidates(
            target_pid,
            None,
            super::geometry::MAX_OCCLUSION_SNAPSHOT_WINDOWS,
        )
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
        query_current_cursor_position()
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
        ax_activate_and_raise_specific_window(pid, window_id, raw_frame)
    }

    fn activate_and_focus_specific_window(
        &mut self,
        pid: i32,
        window_id: u32,
        raw_frame: WindowRect,
        layer: i32,
    ) -> TargetFocusStatus {
        ax_activate_and_focus_specific_window(pid, window_id, raw_frame, layer)
    }

    fn close_specific_remote_window(
        &mut self,
        pid: i32,
        window_id: u32,
        raw_frame: WindowRect,
        layer: i32,
    ) -> bool {
        ax_close_specific_remote_window(&self.source, pid, window_id, raw_frame, layer)
    }

    fn settle_sleep(&mut self, duration: Duration) {
        if !duration.is_zero() {
            std::thread::sleep(duration);
        }
    }

    fn post_mouse(&mut self, req: WindowMousePost) -> Result<(), InputError> {
        let (event_type, cg_button, other_btn_num) = window_mouse_cg_mapping(req.kind, req.button);

        let event = CGEvent::new_mouse_event(
            self.source.clone(),
            event_type,
            CGPoint { x: req.x, y: req.y },
            cg_button,
        )
        .map_err(|_| InputError::EventCreateFailed("window_mouse"))?;

        if let Some(btn_num) = other_btn_num {
            event.set_integer_value_field(EventField::MOUSE_EVENT_BUTTON_NUMBER, btn_num);
        }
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
        // 显式清空事件修饰位，避免私源残留修饰状态将 Unicode 文本误转为系统/应用快捷键吞掉。
        down.set_flags(CGEventFlags::empty());
        up.set_flags(CGEventFlags::empty());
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

fn dict_lookup(dict: &CFDictionary<CFString, CFType>, key: CFStringRef) -> Option<CFType> {
    // SAFETY: `dict` 与静态 `key` 均为有效 CoreFoundation 引用；返回借用指针立即按 get 规则 retain。
    let raw_val = unsafe { raw::CFDictionaryGetValue(dict.as_concrete_TypeRef(), key.cast()) };
    if raw_val.is_null() {
        return None;
    }
    // SAFETY: `raw_val` 非空且为字典持有的有效 `CFTypeRef`。
    Some(unsafe { CFType::wrap_under_get_rule(raw_val) })
}

fn read_dict_i32(dict: &CFDictionary<CFString, CFType>, key: CFStringRef) -> Option<i32> {
    dict_lookup(dict, key)?.downcast::<CFNumber>()?.to_i32()
}

fn read_dict_u32(dict: &CFDictionary<CFString, CFType>, key: CFStringRef) -> Option<u32> {
    dict_lookup(dict, key)?
        .downcast::<CFNumber>()?
        .to_i64()
        .and_then(|v| u32::try_from(v).ok())
}

fn read_dict_f64(dict: &CFDictionary<CFString, CFType>, key: CFStringRef) -> Option<f64> {
    dict_lookup(dict, key)?.downcast::<CFNumber>()?.to_f64()
}

fn read_dict_bounds(dict: &CFDictionary<CFString, CFType>) -> Option<WindowRect> {
    let bounds_dict = dict_lookup(dict, cf_key_bounds())?.downcast::<CFDictionary>()?;
    let mut rect = CGRect::new(&CGPoint::new(0.0, 0.0), &CGSize::new(0.0, 0.0));
    // SAFETY: `bounds_dict` 是有效 `CFDictionaryRef`，`rect` 是有效栈上可写 `CGRect`。
    let ok = unsafe {
        raw::CGRectMakeWithDictionaryRepresentation(bounds_dict.as_concrete_TypeRef(), &mut rect)
    };
    ok.then(|| {
        WindowRect::new(
            rect.origin.x,
            rect.origin.y,
            rect.size.width,
            rect.size.height,
        )
    })
}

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

/// 进程内仅执行一次：对全局系统根 `AXUIElementCreateSystemWide()` 设置默认 0.25s IPC 超时。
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

/// 创建目标进程 `AXUIElement` 并立即强制配置 0.25s IPC 超时（STAB-P0-4）。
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

/// 四路并集枚举进程全部 AX 窗口（`AXWindows` ∪ `AXChildren(AXWindow)` ∪ `AXMainWindow` ∪ `AXFocusedWindow`）。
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

/// 精确查找目标窗口 AX 元素（先短路径精确匹配 `window_id`，未命中才查询 frame 做严格 4 边 `< 3pt` 匹配，绝不回退 `windows[0]`）。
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

/// 在 `AXRaise` 之前激活目标进程至前台（`AXFrontmost` + `_SLPSSetFrontProcessWithOptions` + `NSRunningApplication::activate`）。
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
fn ax_activate_and_raise_specific_window(pid: i32, window_id: u32, raw_frame: WindowRect) -> bool {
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
fn ax_activate_and_focus_specific_window(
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
        // 目标进程为前台但兄弟窗仍持有焦点（或无焦点窗），禁止盲发 HID Cmd+W，改走定向关窗。
        TargetFocusStatus::FallbackToSpecificClose
    } else {
        TargetFocusStatus::NotTargetProcess
    }
}

/// 对微信无边框预览窗或非焦点目标窗执行安全定向关窗（优先 `AXCloseButton` -> 确认前台后 `Esc`）。
fn ax_close_specific_remote_window(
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
