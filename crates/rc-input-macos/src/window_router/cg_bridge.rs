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

use std::ffi::c_void;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use core_foundation::array::{CFArray, CFArrayRef};
use core_foundation::base::{CFType, CFTypeRef, TCFType};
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
use crate::ffi::{
    current_caps_lock_state, new_line_scroll_event, new_pixel_scroll_event, CapsLockBackend,
    IokitCapsLockBackend,
};
use crate::window_router::ax_ops::{
    ax_activate_and_focus_specific_window, ax_activate_and_raise_specific_window,
    ax_close_specific_remote_window,
};
use crate::window_router::geometry::{is_transient_floating_popover, other_mouse_button_number};
use crate::window_router::{WindowRect, WindowTargetInfo};
use rc_input::MouseButton;

/// `CGWindowListOption`: 仅包含指定 `window_id`。
const K_CG_WINDOW_LIST_OPTION_INCLUDING_WINDOW: u32 = 1 << 3;
/// `CGWindowListOption`: 仅在屏窗口。
const K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY: u32 = 1 << 0;
/// `CGWindowListOption`: 排除桌面元素。
const K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS: u32 = 1 << 4;

mod raw {
    use super::*;

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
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
    /// 只读查询本机 CapsLock 当前锁定态（默认 `false`，供离线测试桩覆盖）。
    fn get_caps_lock_state(&self) -> bool {
        false
    }
    /// 将本机 CapsLock 硬件态设为 `enabled`（默认 `Ok(())`，供离线测试桩覆盖）。
    fn set_caps_lock_state(&mut self, _enabled: bool) -> Result<(), InputError> {
        Ok(())
    }
    fn now(&self) -> Instant;
}

/// 生产环境 CoreGraphics + AXUIElement 窗口系统操作实现。
pub struct CgWindowSystemOps {
    source: CGEventSource,
    caps_lock: IokitCapsLockBackend,
}

// SAFETY: `CGEventSource` 是 CoreFoundation 引用计数对象（`CFRetain`/`CFRelease` 线程安全），
// Quartz Event Services、IOKit 与 AXUIElement 只经 `&mut self` 串行调用，跨线程移交独占所有权安全。
unsafe impl Send for CgWindowSystemOps {}

impl CgWindowSystemOps {
    /// 构造私有 `CGEventSource`（`local_events_suppression_interval = 0.0`）与惰性 IOKit CapsLock 后端。
    pub(crate) fn new() -> Result<Self, InputError> {
        let source = CGEventSource::new(CGEventSourceStateID::Private)
            .map_err(|_| InputError::SourceCreateFailed)?;
        // SAFETY: `source` 为刚创建的合法 `CGEventSourceRef`，`0.0` 为合法的秒级抑制间隔。
        unsafe {
            raw::CGEventSourceSetLocalEventsSuppressionInterval(source.as_ptr().cast(), 0.0);
        }
        Ok(Self {
            source,
            caps_lock: IokitCapsLockBackend::new(),
        })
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

    fn get_caps_lock_state(&self) -> bool {
        current_caps_lock_state()
    }

    fn set_caps_lock_state(&mut self, enabled: bool) -> Result<(), InputError> {
        self.caps_lock.set_caps_lock(enabled)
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
