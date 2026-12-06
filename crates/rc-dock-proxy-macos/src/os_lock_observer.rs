//! macOS 控制端系统锁屏 / 休眠 / 会话切离监听器（SEC-P0-3）。
//!
//! 订阅：
//! - `NSDistributedNotificationCenter`: `com.apple.screenIsLocked`、`com.apple.screenIsUnlocked`
//! - `NSWorkspace.sharedWorkspace.notificationCenter`:
//!   `NSWorkspaceWillSleepNotification`、`NSWorkspaceDidWakeNotification`、
//!   `NSWorkspaceSessionDidResignActiveNotification`、
//!   `NSWorkspaceSessionDidBecomeActiveNotification`
//!
//! 全程包裹在 `objc2::rc::autoreleasepool` 中，零 `RefCell`，`Drop` 时自动注销全部观察者。

use std::sync::Arc;
#[cfg(target_os = "macos")]
use std::sync::Mutex;

/// macOS 锁屏 / 休眠 / 唤醒通知的分类动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OsLockNotificationAction {
    /// 屏幕已锁定、系统即将休眠或用户会话切离后台（须立即冻结代理写门禁并抑制远端通知）。
    Lock,
    /// 屏幕已解锁或用户会话重新激活（解除 OS 锁屏态）。
    Unlock,
    /// 系统唤醒：须查询 `CGSessionCopyCurrentDictionary()` 实时核验 `CGSSessionScreenIsLocked`
    /// 与 `kCGSessionOnConsoleKey`，仅在确认未锁屏且位于控制台时才解除锁定态。
    CheckLockOnWake,
}

/// 将 macOS 分布式通知或 `NSWorkspace` 通知名称映射为控制端 OS 锁屏/休眠动作。
///
/// - `Some(Lock)`: 屏幕已锁定、系统即将休眠或用户会话切离后台；
/// - `Some(Unlock)`: 屏幕已解锁或用户会话重新激活；
/// - `Some(CheckLockOnWake)`: 系统从休眠唤醒（适配关闭唤醒密码场景，需核验实时锁屏状态）；
/// - `None`: 无关通知。
#[must_use]
pub fn classify_os_lock_notification(name: &str) -> Option<OsLockNotificationAction> {
    match name {
        "com.apple.screenIsLocked"
        | "NSWorkspaceWillSleepNotification"
        | "NSWorkspaceSessionDidResignActiveNotification" => Some(OsLockNotificationAction::Lock),
        "com.apple.screenIsUnlocked" | "NSWorkspaceSessionDidBecomeActiveNotification" => {
            Some(OsLockNotificationAction::Unlock)
        }
        "NSWorkspaceDidWakeNotification" => Some(OsLockNotificationAction::CheckLockOnWake),
        _ => None,
    }
}

/// 结合通知动作与唤醒时控制台解锁探针计算是否应触发锁屏状态回调：
/// - `Lock` -> `Some(true)`；
/// - `Unlock` -> `Some(false)`；
/// - `CheckLockOnWake` -> 仅当 `is_unlocked_on_console()` 为 `true` 时返回 `Some(false)`，
///   否则返回 `None`（保持当前锁定态，避免锁屏唤醒误解冻）。
#[must_use]
pub fn resolve_os_lock_notification(
    action: OsLockNotificationAction,
    is_unlocked_on_console: impl FnOnce() -> bool,
) -> Option<bool> {
    match action {
        OsLockNotificationAction::Lock => Some(true),
        OsLockNotificationAction::Unlock => Some(false),
        OsLockNotificationAction::CheckLockOnWake => is_unlocked_on_console().then_some(false),
    }
}

/// 控制端 macOS 系统锁屏/休眠事件回调类型（参数 `true` 表示进入锁定/休眠态，`false` 表示解锁恢复）。
pub type OsLockCallback = Arc<dyn Fn(bool) + Send + Sync>;

#[cfg(target_os = "macos")]
mod macos_impl {
    use std::ffi::c_void;
    use std::ptr::NonNull;
    use std::sync::Arc;

    use block2::RcBlock;
    use objc2::rc::{autoreleasepool, Retained};
    use objc2::runtime::{AnyObject, NSObjectProtocol, ProtocolObject};
    use objc2::{class, msg_send};
    use objc2_app_kit::NSWorkspace;
    use objc2_core_foundation::{CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType};
    use objc2_foundation::{NSNotification, NSNotificationCenter, NSString};

    use super::{classify_os_lock_notification, resolve_os_lock_notification, OsLockCallback};

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGSessionCopyCurrentDictionary() -> *const CFDictionary;
    }

    /// 从 `CFDictionary` 安全读取布尔标志键（兼容 `CFBoolean` 与 `CFNumber != 0`）。
    fn dict_bool_flag(dict: &CFDictionary, key_name: &str) -> bool {
        let key = CFString::from_str(key_name);
        let key_ptr: *const c_void = CFRetained::as_ptr(&key).as_ptr().cast();
        // SAFETY: `dict` 为有效 `CFDictionary`，`key_ptr` 为有效 `CFString` 键，返回值由 `dict` 持有。
        let raw_val = unsafe { dict.value(key_ptr) };
        let Some(val_ptr) = NonNull::new(raw_val.cast_mut()) else {
            return false;
        };
        // SAFETY: 非空字典值是合法 CF 对象且存活期受 `dict` 保护；以下 downcast 经 CFGetTypeID 校验。
        let cf_val: &CFType = unsafe { val_ptr.cast::<CFType>().as_ref() };
        if let Some(b) = cf_val.downcast_ref::<CFBoolean>() {
            return b.as_bool();
        }
        if let Some(n) = cf_val.downcast_ref::<CFNumber>() {
            return n
                .as_i64()
                .map(|v| v != 0)
                .or_else(|| n.as_f64().map(|v| v != 0.0))
                .unwrap_or(false);
        }
        false
    }

    /// 实时查询当前 macOS 图形会话是否确认处于未锁屏且位于活动控制台态。
    ///
    /// 注意：CoreGraphics `CGSession.h` 中 `#define kCGSessionOnConsoleKey CFSTR("kCGSSessionOnConsoleKey")`。
    fn is_session_unlocked_on_console() -> bool {
        // SAFETY: 无参纯查询函数，遵循 CoreFoundation Copy Rule（非空时拥有 +1 引用）。
        let raw_dict = unsafe { CGSessionCopyCurrentDictionary() };
        let Some(dict_ptr) = NonNull::new(raw_dict.cast_mut()) else {
            return false;
        };
        // SAFETY: `raw_dict` 非空且遵循 Copy Rule，交由 `CFRetained` 保证任何路径退出均执行 `CFRelease`。
        let dict: CFRetained<CFDictionary> = unsafe { CFRetained::from_raw(dict_ptr) };
        let screen_locked = dict_bool_flag(&dict, "CGSSessionScreenIsLocked");
        let on_console = dict_bool_flag(&dict, "kCGSSessionOnConsoleKey");
        !screen_locked && on_console
    }

    pub(super) struct MacOsObserverTokens {
        distributed_center: Retained<NSNotificationCenter>,
        distributed_tokens: Vec<Retained<ProtocolObject<dyn NSObjectProtocol>>>,
        workspace_center: Retained<NSNotificationCenter>,
        workspace_tokens: Vec<Retained<ProtocolObject<dyn NSObjectProtocol>>>,
    }

    // SAFETY: `NSNotificationCenter` 与注册返回的观察者 token 仅在初始化与 `Drop` 注销时访问，
    // 且由外层 `Mutex` 串行保护，符合 Apple Foundation `NSNotificationCenter` 线程安全契约。
    unsafe impl Send for MacOsObserverTokens {}

    fn register_notification(
        center: &NSNotificationCenter,
        notif_name: &'static str,
        callback: &OsLockCallback,
    ) -> Retained<ProtocolObject<dyn NSObjectProtocol>> {
        let action = classify_os_lock_notification(notif_name);
        let cb = Arc::clone(callback);
        let block = RcBlock::new(move |_notif: NonNull<NSNotification>| {
            autoreleasepool(|_| {
                if let Some(act) = action {
                    if let Some(locked) =
                        resolve_os_lock_notification(act, is_session_unlocked_on_console)
                    {
                        cb(locked);
                    }
                }
            });
        });
        let ns_name = NSString::from_str(notif_name);
        // SAFETY: `ns_name` 为有效 `NSString`，`block` 为堆上 `RcBlock`，`object`/`queue` 为 `None`
        // 表示监听全部发布者并在发布线程同步派发；返回的不透明观察者对象由调用方持有直至 `removeObserver:`。
        unsafe {
            center.addObserverForName_object_queue_usingBlock(
                Some(&ns_name),
                None::<&AnyObject>,
                None,
                &block,
            )
        }
    }

    pub(super) fn install_observers(callback: OsLockCallback) -> MacOsObserverTokens {
        autoreleasepool(|_| {
            // SAFETY: `NSDistributedNotificationCenter` 是 Foundation 公开子类且继承自 `NSNotificationCenter`，
            // `defaultCenter` 返回全局单例对象。
            let distributed_center: Retained<NSNotificationCenter> = unsafe {
                let cls = class!(NSDistributedNotificationCenter);
                msg_send![cls, defaultCenter]
            };
            let distributed_names = ["com.apple.screenIsLocked", "com.apple.screenIsUnlocked"];
            let mut distributed_tokens = Vec::with_capacity(distributed_names.len());
            for name in distributed_names {
                distributed_tokens.push(register_notification(
                    &distributed_center,
                    name,
                    &callback,
                ));
            }

            let workspace_center = NSWorkspace::sharedWorkspace().notificationCenter();
            let workspace_names = [
                "NSWorkspaceWillSleepNotification",
                "NSWorkspaceDidWakeNotification",
                "NSWorkspaceSessionDidResignActiveNotification",
                "NSWorkspaceSessionDidBecomeActiveNotification",
            ];
            let mut workspace_tokens = Vec::with_capacity(workspace_names.len());
            for name in workspace_names {
                workspace_tokens.push(register_notification(&workspace_center, name, &callback));
            }

            MacOsObserverTokens {
                distributed_center,
                distributed_tokens,
                workspace_center,
                workspace_tokens,
            }
        })
    }

    pub(super) fn remove_observers(tokens: MacOsObserverTokens) {
        autoreleasepool(|_| {
            for token in tokens.distributed_tokens {
                let obj: &AnyObject = token.as_ref();
                // SAFETY: `token` 确为经 `distributed_center.addObserverForName:...` 注册返回的观察者。
                unsafe {
                    tokens.distributed_center.removeObserver(obj);
                }
            }
            for token in tokens.workspace_tokens {
                let obj: &AnyObject = token.as_ref();
                // SAFETY: `token` 确为经 `workspace_center.addObserverForName:...` 注册返回的观察者。
                unsafe {
                    tokens.workspace_center.removeObserver(obj);
                }
            }
        });
    }
}

/// 控制端 macOS 系统锁屏/休眠事件 RAII 监听器（`Drop` 或调用 [`Self::stop`] 自动注销）。
pub struct OsLockObserver {
    #[cfg(target_os = "macos")]
    tokens: Mutex<Option<macos_impl::MacOsObserverTokens>>,
}

impl OsLockObserver {
    /// 注册 macOS 锁屏/休眠/会话切离通知监听并返回 RAII 句柄。
    #[must_use]
    pub fn start(on_lock_changed: OsLockCallback) -> Self {
        #[cfg(target_os = "macos")]
        {
            let tokens = macos_impl::install_observers(on_lock_changed);
            Self {
                tokens: Mutex::new(Some(tokens)),
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = on_lock_changed;
            Self {}
        }
    }

    /// 幂等注销全部系统通知观察者。
    pub fn stop(&self) {
        #[cfg(target_os = "macos")]
        {
            if let Some(tokens) = self.tokens.lock().unwrap_or_else(|e| e.into_inner()).take() {
                macos_impl::remove_observers(tokens);
            }
        }
    }
}

impl Drop for OsLockObserver {
    fn drop(&mut self) {
        self.stop();
    }
}
