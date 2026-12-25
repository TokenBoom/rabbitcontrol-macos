//! macOS 远程重启 / 关机本地置顶倒计时确认弹窗（AppKit `NSPanel`）。
//!
//! 仅允许极小受控 `unsafe` 边界（全部强制 `// SAFETY:` 证明与 `#![deny(clippy::undocumented_unsafe_blocks)]`），
//! 严禁反向依赖 `rc-ui`：用户点击「立即执行」或「取消」时通过调用方注入的回调通知宿主并唤醒主循环。

#![allow(unsafe_code)]
#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::undocumented_unsafe_blocks)]
#![deny(missing_docs)]

use std::sync::Arc;

use rc_client_core::platform::PowerActionKind;

/// 本机用户在倒计时确认窗上的交互决定。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PowerPromptDecision {
    /// 用户点击「立即重启 / 立即关机」。
    ConfirmNow {
        /// 关联的远程电源请求 ID。
        request_id: String,
    },
    /// 用户点击「取消」或按下 Esc。
    Cancel {
        /// 关联的远程电源请求 ID。
        request_id: String,
    },
}

/// 确认窗交互回调类型（由调用方注入，可在其内部入队并调用 `wake_agent_app_loop()`）。
pub type PowerPromptCallback = Arc<dyn Fn(PowerPromptDecision) + Send + Sync>;

/// 格式化倒计时确认窗标题与正文文案（纯函数，供测试与渲染共用）。
#[must_use]
pub fn format_power_prompt_copy(
    requester_label: &str,
    action: PowerActionKind,
    remaining_secs: u16,
) -> (String, String, &'static str) {
    let action_zh = match action {
        PowerActionKind::Reboot => "重启",
        PowerActionKind::Shutdown => "关机",
    };
    let clean_req = requester_label.trim();
    let from = if clean_req.is_empty() {
        "同账号远程设备"
    } else {
        clean_req
    };
    let title = format!("远程{action_zh}提醒");
    let body = format!(
        "设备「{from}」请求{action_zh}此电脑，将在 {remaining_secs} 秒后自动执行。\n请及时保存未保存的工作，或点击下方「取消」。"
    );
    let confirm_btn = match action {
        PowerActionKind::Reboot => "立即重启",
        PowerActionKind::Shutdown => "立即关机",
    };
    (title, body, confirm_btn)
}

#[cfg(target_os = "macos")]
mod imp {
    use super::*;

    use std::cell::RefCell;
    use std::ffi::c_void;
    use std::panic::{catch_unwind, AssertUnwindSafe};

    use objc2::rc::{autoreleasepool, Retained};
    use objc2::runtime::{AnyObject, Sel};
    use objc2::{define_class, msg_send, sel, DefinedClass, MainThreadOnly, Message};
    use objc2_app_kit::{
        NSApplication, NSBackingStoreType, NSBezelStyle, NSButton, NSColor, NSFont, NSPanel,
        NSScreen, NSTextField, NSWindowCollectionBehavior, NSWindowStyleMask,
    };
    use objc2_core_foundation::{CGPoint, CGRect, CGSize};
    use objc2_foundation::{MainThreadMarker, NSObject, NSObjectProtocol, NSString};

    extern "C" {
        static _dispatch_main_q: c_void;
        fn dispatch_async_f(
            queue: *const c_void,
            context: *mut c_void,
            work: extern "C" fn(*mut c_void),
        );
        fn pthread_main_np() -> libc::c_int;
    }

    fn dispatch_to_main_async<F>(f: F)
    where
        F: FnOnce(MainThreadMarker) + Send + 'static,
    {
        // SAFETY: `pthread_main_np()` is a thread-safe Darwin libc query with no preconditions.
        if unsafe { pthread_main_np() != 0 } {
            // SAFETY: `pthread_main_np() != 0` guarantees we are currently executing on the macOS main thread.
            let mtm = unsafe { MainThreadMarker::new_unchecked() };
            autoreleasepool(|_| {
                let _ = catch_unwind(AssertUnwindSafe(|| f(mtm)));
            });
            return;
        }

        extern "C" fn trampoline(ctx: *mut c_void) {
            if ctx.is_null() {
                return;
            }
            // SAFETY: `ctx` was produced by `Box::into_raw` below and is reclaimed exactly once here.
            let job: Box<Box<dyn FnOnce(MainThreadMarker) + Send>> =
                unsafe { Box::from_raw(ctx.cast()) };
            // SAFETY: `dispatch_async_f` on `&_dispatch_main_q` always runs `trampoline` on the main thread.
            let mtm = unsafe { MainThreadMarker::new_unchecked() };
            autoreleasepool(|_| {
                let _ = catch_unwind(AssertUnwindSafe(|| job(mtm)));
            });
        }

        let boxed: Box<Box<dyn FnOnce(MainThreadMarker) + Send>> = Box::new(Box::new(f));
        let raw = Box::into_raw(boxed).cast::<c_void>();
        // SAFETY: `&_dispatch_main_q` is the process-global main queue symbol; `raw` is exclusively owned by `trampoline`.
        unsafe {
            dispatch_async_f(&raw const _dispatch_main_q, raw, trampoline);
        }
    }

    struct PromptActionIvars {
        request_id: String,
        on_decision: PowerPromptCallback,
    }

    define_class!(
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        #[ivars = PromptActionIvars]
        struct PowerPromptTarget;

        unsafe impl NSObjectProtocol for PowerPromptTarget {}

        impl PowerPromptTarget {
            #[unsafe(method(onConfirmNow:))]
            fn on_confirm_now(&self, _sender: Option<&AnyObject>) {
                // Keep `self` alive across `dismiss_on_main` (which drops `ActivePrompt._target`).
                let _self_guard = self.retain();
                let ivars = self.ivars();
                let req_id = ivars.request_id.clone();
                let cb = Arc::clone(&ivars.on_decision);
                dismiss_on_main(Some(&req_id));
                let _ = catch_unwind(AssertUnwindSafe(move || {
                    cb(PowerPromptDecision::ConfirmNow { request_id: req_id });
                }));
            }

            #[unsafe(method(onCancel:))]
            fn on_cancel(&self, _sender: Option<&AnyObject>) {
                // Keep `self` alive across `dismiss_on_main` (which drops `ActivePrompt._target`).
                let _self_guard = self.retain();
                let ivars = self.ivars();
                let req_id = ivars.request_id.clone();
                let cb = Arc::clone(&ivars.on_decision);
                dismiss_on_main(Some(&req_id));
                let _ = catch_unwind(AssertUnwindSafe(move || {
                    cb(PowerPromptDecision::Cancel { request_id: req_id });
                }));
            }
        }
    );

    impl PowerPromptTarget {
        fn new(
            mtm: MainThreadMarker,
            request_id: String,
            on_decision: PowerPromptCallback,
        ) -> Retained<Self> {
            let this = mtm.alloc::<Self>().set_ivars(PromptActionIvars {
                request_id,
                on_decision,
            });
            // SAFETY: Superclass `NSObject::init` is valid on a freshly allocated instance with initialized ivars.
            unsafe { msg_send![super(this), init] }
        }
    }

    struct ActivePrompt {
        request_id: String,
        requester_label: String,
        action: PowerActionKind,
        panel: Retained<NSPanel>,
        body_label: Retained<NSTextField>,
        confirm_btn: Retained<NSButton>,
        cancel_btn: Retained<NSButton>,
        _target: Retained<PowerPromptTarget>,
    }

    thread_local! {
        static ACTIVE_PROMPT: RefCell<Option<ActivePrompt>> = const { RefCell::new(None) };
    }

    fn dismiss_on_main(expected_request_id: Option<&str>) {
        ACTIVE_PROMPT.with(|slot| {
            let mut guard = slot.borrow_mut();
            let should_close = match (&*guard, expected_request_id) {
                (Some(active), Some(req_id)) => active.request_id == req_id,
                (Some(_), None) => true,
                (None, _) => false,
            };
            if should_close {
                if let Some(active) = guard.take() {
                    // SAFETY: Clearing button targets (`None`) before `orderOut` and dropping `_target`
                    // prevents any dangling weak target pointer on AppKit controls.
                    unsafe {
                        active.confirm_btn.setTarget(None);
                        active.cancel_btn.setTarget(None);
                    }
                    active.panel.orderOut(None);
                }
            }
        });
    }

    fn show_on_main(
        mtm: MainThreadMarker,
        request_id: String,
        requester_label: String,
        action: PowerActionKind,
        countdown_secs: u16,
        on_decision: PowerPromptCallback,
    ) {
        dismiss_on_main(None);

        let _app = NSApplication::sharedApplication(mtm);
        let (title_str, body_str, confirm_str) =
            format_power_prompt_copy(&requester_label, action, countdown_secs);

        let width = 420.0_f64;
        let height = 180.0_f64;
        let rect = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(width, height));
        let mask = NSWindowStyleMask::Titled | NSWindowStyleMask::NonactivatingPanel;
        let panel = NSPanel::initWithContentRect_styleMask_backing_defer(
            NSPanel::alloc(mtm),
            rect,
            mask,
            NSBackingStoreType::Buffered,
            false,
        );
        panel.setTitle(&NSString::from_str(&title_str));
        // Floating above normal windows (`NSStatusWindowLevel` = 25) across all Spaces/Fullscreen.
        panel.setLevel(25);
        panel.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::FullScreenAuxiliary,
        );
        panel.setHidesOnDeactivate(false);
        panel.setFloatingPanel(true);

        if let Some(screen) = NSScreen::mainScreen(mtm) {
            let vf = screen.visibleFrame();
            let x = vf.origin.x + (vf.size.width - width) * 0.5;
            let y = vf.origin.y + (vf.size.height - height) * 0.58;
            panel.setFrameOrigin(CGPoint::new(x, y));
        }

        let target = PowerPromptTarget::new(mtm, request_id.clone(), on_decision);

        let title_label = NSTextField::labelWithString(&NSString::from_str(&title_str), mtm);
        title_label.setFrame(CGRect::new(
            CGPoint::new(22.0, 126.0),
            CGSize::new(width - 44.0, 26.0),
        ));
        title_label.setFont(Some(&NSFont::boldSystemFontOfSize(15.0)));

        let body_label = NSTextField::wrappingLabelWithString(&NSString::from_str(&body_str), mtm);
        body_label.setFrame(CGRect::new(
            CGPoint::new(22.0, 58.0),
            CGSize::new(width - 44.0, 62.0),
        ));
        body_label.setFont(Some(&NSFont::systemFontOfSize(13.0)));
        body_label.setTextColor(Some(&NSColor::secondaryLabelColor()));

        let confirm_sel: Sel = sel!(onConfirmNow:);
        let cancel_sel: Sel = sel!(onCancel:);

        // SAFETY: `target` is retained in `ActivePrompt._target` for the lifetime of `panel`,
        // and `onConfirmNow:` / `onCancel:` are valid selectors defined on `PowerPromptTarget`.
        let confirm_btn = unsafe {
            NSButton::buttonWithTitle_target_action(
                &NSString::from_str(confirm_str),
                Some(&target),
                Some(confirm_sel),
                mtm,
            )
        };
        confirm_btn.setBezelStyle(NSBezelStyle::Push);
        confirm_btn.setFrame(CGRect::new(
            CGPoint::new(width - 118.0, 16.0),
            CGSize::new(96.0, 32.0),
        ));

        // SAFETY: `target` is retained in `ActivePrompt._target` for the lifetime of `panel`.
        let cancel_btn = unsafe {
            NSButton::buttonWithTitle_target_action(
                &NSString::from_str("取消"),
                Some(&target),
                Some(cancel_sel),
                mtm,
            )
        };
        cancel_btn.setBezelStyle(NSBezelStyle::Push);
        cancel_btn.setKeyEquivalent(&NSString::from_str("\x1b"));
        cancel_btn.setFrame(CGRect::new(
            CGPoint::new(width - 222.0, 16.0),
            CGSize::new(92.0, 32.0),
        ));

        if let Some(content_view) = panel.contentView() {
            content_view.addSubview(&title_label);
            content_view.addSubview(&body_label);
            content_view.addSubview(&cancel_btn);
            content_view.addSubview(&confirm_btn);
        }

        panel.orderFrontRegardless();

        ACTIVE_PROMPT.with(|slot| {
            *slot.borrow_mut() = Some(ActivePrompt {
                request_id,
                requester_label,
                action,
                panel,
                body_label,
                confirm_btn,
                cancel_btn,
                _target: target,
            });
        });
    }

    fn update_on_main(request_id: &str, remaining_secs: u16) {
        ACTIVE_PROMPT.with(|slot| {
            let guard = slot.borrow();
            if let Some(active) = guard.as_ref() {
                if active.request_id == request_id {
                    let (_, body_str, _) = format_power_prompt_copy(
                        &active.requester_label,
                        active.action,
                        remaining_secs,
                    );
                    active
                        .body_label
                        .setStringValue(&NSString::from_str(&body_str));
                }
            }
        });
    }

    pub(super) fn show(
        request_id: String,
        requester_label: String,
        action: PowerActionKind,
        countdown_secs: u16,
        on_decision: PowerPromptCallback,
    ) {
        dispatch_to_main_async(move |mtm| {
            show_on_main(
                mtm,
                request_id,
                requester_label,
                action,
                countdown_secs,
                on_decision,
            );
        });
    }

    pub(super) fn update(request_id: String, remaining_secs: u16) {
        dispatch_to_main_async(move |_mtm| {
            update_on_main(&request_id, remaining_secs);
        });
    }

    pub(super) fn dismiss(request_id: Option<String>) {
        dispatch_to_main_async(move |_mtm| {
            dismiss_on_main(request_id.as_deref());
        });
    }
}

/// 在 macOS 主线程弹出置顶倒计时确认窗（非阻塞派发）。
pub fn show_power_confirm_prompt(
    request_id: String,
    requester_label: String,
    action: PowerActionKind,
    countdown_secs: u16,
    on_decision: PowerPromptCallback,
) {
    #[cfg(target_os = "macos")]
    imp::show(
        request_id,
        requester_label,
        action,
        countdown_secs,
        on_decision,
    );
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (
            request_id,
            requester_label,
            action,
            countdown_secs,
            on_decision,
        );
    }
}

/// 更新正在展示的倒计时确认窗剩余秒数（非阻塞派发到主线程）。
pub fn update_power_confirm_countdown(request_id: &str, remaining_secs: u16) {
    #[cfg(target_os = "macos")]
    imp::update(request_id.to_string(), remaining_secs);
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (request_id, remaining_secs);
    }
}

/// 关闭指定或当前活跃的倒计时确认窗（非阻塞派发到主线程）。
pub fn dismiss_power_confirm_prompt(request_id: Option<&str>) {
    #[cfg(target_os = "macos")]
    imp::dismiss(request_id.map(str::to_string));
    #[cfg(not(target_os = "macos"))]
    {
        let _ = request_id;
    }
}
