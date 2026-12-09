//! macOS CapsLock 锁定态只读查询与 IOKit 硬件设置后端（FFI 收口）。
//!
//! # 设计约束
//! - **零热路径 Mach IPC**：[`current_caps_lock_state`] 与 [`IokitCapsLockBackend::get_caps_lock`]
//!   走 `CGEventSourceFlagsState(kCGEventSourceStateHIDSystemState)`（~50ns 共享内存读），
//!   不打开 `IOHIDSystem`，可在 AppKit 主线程与高频敲键热路径安全调用；
//! - **写操作惰性建连与安全 FFI**：仅在真正需要翻转/对齐 CapsLock 时打开并缓存单个
//!   `IOHIDSystem` (`kIOHIDParamConnectType = 1`) 句柄；使用 `libc::mach_task_self()`、
//!   显式判空 `IOServiceMatching` 与 `service != 0`、以 `u8 (0/1)` 跨 FFI 传递布尔量并在
//!   `Drop` 中 `IOServiceClose` 防止句柄泄漏。

#![allow(unsafe_code)]

use std::ffi::{c_char, c_void};

use core_graphics::event_source::CGEventSourceStateID;

use crate::error::InputError;

/// `CGEventFlags::CGEventFlagAlphaShift`（`0x0001_0000`）。
pub(crate) const CG_EVENT_FLAG_ALPHA_SHIFT: u64 = 0x0001_0000;

/// `IOKit/hidsystem/IOHIDShared.h`：`kIOHIDParamConnectType = 1`。
const K_IO_HID_PARAM_CONNECT_TYPE: u32 = 1;

/// `IOKit/hidsystem/IOHIDParameter.h`：`kIOHIDCapsLockState = 1`。
const K_IO_HID_CAPS_LOCK_STATE: i32 = 1;

/// `mach/kern_return.h`：`KERN_SUCCESS = 0`。
const KERN_SUCCESS: i32 = 0;

mod raw {
    use super::{c_char, c_void, CGEventSourceStateID};

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        pub(super) fn CGEventSourceFlagsState(state: CGEventSourceStateID) -> u64;
    }

    #[link(name = "IOKit", kind = "framework")]
    extern "C" {
        pub(super) fn IOServiceMatching(name: *const c_char) -> *mut c_void;
        pub(super) fn IOServiceGetMatchingService(main_port: u32, matching: *mut c_void) -> u32;
        pub(super) fn IOServiceOpen(
            service: u32,
            owning_task: u32,
            conn_type: u32,
            connect: *mut u32,
        ) -> i32;
        pub(super) fn IOServiceClose(connect: u32) -> i32;
        pub(super) fn IOObjectRelease(object: u32) -> i32;
        pub(super) fn IOHIDSetModifierLockState(handle: u32, selector: i32, state: u8) -> i32;
        #[cfg(test)]
        pub(super) fn IOHIDGetModifierLockState(handle: u32, selector: i32, state: *mut u8) -> i32;
    }
}

/// 只读查询本机 macOS 当前 CapsLock（`AlphaShift`）锁定态。
///
/// 走 `CGEventSourceFlagsState(kCGEventSourceStateHIDSystemState)`（~50ns 内存读，无 Mach IPC），
/// 可在 AppKit 主线程、窗口获焦回调与按键热路径安全调用。
#[must_use]
pub fn current_caps_lock_state() -> bool {
    // SAFETY: `CGEventSourceFlagsState` 为无副作用纯查询 C API，传入标准枚举 `HIDSystemState`。
    let flags = unsafe { raw::CGEventSourceFlagsState(CGEventSourceStateID::HIDSystemState) };
    (flags & CG_EVENT_FLAG_ALPHA_SHIFT) != 0
}

/// 可注入测试的 macOS CapsLock 后端抽象。
pub(crate) trait CapsLockBackend: Send {
    /// 快速查询系统当前 CapsLock 状态（`None` 表示无外部状态来源，沿用软件态）。
    fn get_caps_lock(&self) -> Option<bool>;

    /// 将系统 CapsLock 硬件态设为 `enabled`。
    fn set_caps_lock(&mut self, enabled: bool) -> Result<(), InputError>;
}

/// 生产实现：只读走 `CGEventSourceFlagsState`（零 Mach IPC），写入惰性打开 `IOHIDSystem` 并复用连接。
#[derive(Debug, Default)]
pub(crate) struct IokitCapsLockBackend {
    connect: u32,
}

impl IokitCapsLockBackend {
    pub(crate) fn new() -> Self {
        Self { connect: 0 }
    }

    fn close_connect(&mut self) {
        if self.connect != 0 {
            // SAFETY: `self.connect` 是本结构先前通过 `IOServiceOpen` 获得的非零有效连接，仅关闭一次。
            unsafe {
                let _ = raw::IOServiceClose(self.connect);
            }
            self.connect = 0;
        }
    }

    fn ensure_connect(&mut self) -> Result<u32, InputError> {
        if self.connect != 0 {
            return Ok(self.connect);
        }
        // SAFETY: `c"IOHIDSystem"` 为以 NUL 结尾的静态 ASCII C 字符串；返回值可能为 NULL，下步立即判空。
        let matching = unsafe { raw::IOServiceMatching(c"IOHIDSystem".as_ptr()) };
        if matching.is_null() {
            return Err(InputError::EventCreateFailed("iokit_matching"));
        }
        // SAFETY: `matching` 非空且由 `IOServiceGetMatchingService` 消费（CF_RELEASES_ARGUMENT）；
        // `0` 为 `kIOMainPortDefault`（兼容 macOS 12–15+）。
        let service = unsafe { raw::IOServiceGetMatchingService(0, matching) };
        if service == 0 {
            return Err(InputError::EventCreateFailed("iokit_hid_service"));
        }
        let mut connect: u32 = 0;
        // SAFETY: `service != 0`，`libc::mach_task_self()` 为当前任务端口，`connect` 为合法输出栈槽；
        // 无论 `IOServiceOpen` 成功与否，立即 `IOObjectRelease(service)` 防止服务句柄泄漏。
        let kr = unsafe {
            #[allow(deprecated)]
            let task = libc::mach_task_self();
            let ret = raw::IOServiceOpen(service, task, K_IO_HID_PARAM_CONNECT_TYPE, &mut connect);
            let _ = raw::IOObjectRelease(service);
            ret
        };
        if kr != KERN_SUCCESS || connect == 0 {
            return Err(InputError::EventCreateFailed("iokit_hid_open"));
        }
        self.connect = connect;
        Ok(connect)
    }

    #[cfg(test)]
    pub(crate) fn query_iokit_lock_state(&mut self) -> Result<bool, InputError> {
        let conn = self.ensure_connect()?;
        let mut raw_state: u8 = 0;
        // SAFETY: `conn` 为已打开的有效 `io_connect_t`，`raw_state` 为合法 `*mut u8` 栈槽（避免 `*mut bool` UB）。
        let kr = unsafe {
            raw::IOHIDGetModifierLockState(conn, K_IO_HID_CAPS_LOCK_STATE, &mut raw_state)
        };
        if kr != KERN_SUCCESS {
            return Err(InputError::EventCreateFailed("iokit_caps_get"));
        }
        Ok(raw_state != 0)
    }
}

impl CapsLockBackend for IokitCapsLockBackend {
    fn get_caps_lock(&self) -> Option<bool> {
        Some(current_caps_lock_state())
    }

    fn set_caps_lock(&mut self, enabled: bool) -> Result<(), InputError> {
        let state_u8 = u8::from(enabled);
        let conn = self.ensure_connect()?;
        // SAFETY: `conn` 为已打开的有效 `IOHIDSystem` 连接，`state_u8` 仅为 `0` 或 `1`。
        let kr =
            unsafe { raw::IOHIDSetModifierLockState(conn, K_IO_HID_CAPS_LOCK_STATE, state_u8) };
        if kr == KERN_SUCCESS {
            return Ok(());
        }
        // 连接可能因系统休眠/WindowServer 重启失效：关闭并重连重试一次。
        self.close_connect();
        let conn2 = self.ensure_connect()?;
        // SAFETY: `conn2` 为新打开的有效 `IOHIDSystem` 连接，`state_u8` 仅为 `0` 或 `1`。
        let kr2 =
            unsafe { raw::IOHIDSetModifierLockState(conn2, K_IO_HID_CAPS_LOCK_STATE, state_u8) };
        if kr2 == KERN_SUCCESS {
            Ok(())
        } else {
            self.close_connect();
            Err(InputError::EventCreateFailed("iokit_caps_set"))
        }
    }
}

impl Drop for IokitCapsLockBackend {
    fn drop(&mut self) {
        self.close_connect();
    }
}

#[cfg(test)]
#[derive(Debug, Default)]
pub(crate) struct FakeCapsLockState {
    pub(crate) current: bool,
    pub(crate) fail_set: bool,
    pub(crate) set_calls: Vec<bool>,
}

#[cfg(test)]
#[derive(Debug, Clone)]
pub(crate) struct FakeCapsLockBackend {
    pub(crate) inner: std::sync::Arc<std::sync::Mutex<FakeCapsLockState>>,
}

#[cfg(test)]
impl FakeCapsLockBackend {
    pub(crate) fn new(initial: bool) -> Self {
        Self {
            inner: std::sync::Arc::new(std::sync::Mutex::new(FakeCapsLockState {
                current: initial,
                fail_set: false,
                set_calls: Vec::new(),
            })),
        }
    }

    pub(crate) fn failing(initial: bool) -> Self {
        Self {
            inner: std::sync::Arc::new(std::sync::Mutex::new(FakeCapsLockState {
                current: initial,
                fail_set: true,
                set_calls: Vec::new(),
            })),
        }
    }

    pub(crate) fn set_external(&self, enabled: bool) {
        self.inner.lock().unwrap().current = enabled;
    }

    pub(crate) fn state(&self) -> bool {
        self.inner.lock().unwrap().current
    }

    pub(crate) fn set_calls(&self) -> Vec<bool> {
        self.inner.lock().unwrap().set_calls.clone()
    }
}

#[cfg(test)]
impl CapsLockBackend for FakeCapsLockBackend {
    fn get_caps_lock(&self) -> Option<bool> {
        Some(self.inner.lock().unwrap().current)
    }

    fn set_caps_lock(&mut self, enabled: bool) -> Result<(), InputError> {
        let mut g = self.inner.lock().unwrap();
        g.set_calls.push(enabled);
        if g.fail_set {
            return Err(InputError::EventCreateFailed("fake_caps_set_failed"));
        }
        g.current = enabled;
        Ok(())
    }
}

#[cfg(test)]
#[path = "caps_lock_tests.rs"]
mod tests;
