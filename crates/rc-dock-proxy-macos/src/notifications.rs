//! 主进程 `UNUserNotificationCenter` 远端应用系统通知推送与点击抢焦（含防误弹主窗原子抑制窗口）。
//!
//! 设计参考自 MIT 协议项目 OpenUU (`ClientNotificationManager.swift`, `Copyright (c) 2026 onekb`)，
//! 并按红队审计 M-P0-2 要求严格落实：
//! - 强守卫 [`is_bundled_app`]：非 `.app` bundle（如 `cargo test` / CLI 裸进程）静默跳过所有
//!   `UNUserNotificationCenter` 调用，彻底防止 ObjC `NSInternalInconsistencyException` 崩溃；
//! - 启动期尽早注册 `UNUserNotificationCenterDelegate`；
//! - 点击通知回调在 `usernoted` XPC 线程**同步置位 `AtomicU64` 截止时间戳**，暴露
//!   [`is_notification_reopen_suppressed`] 供 `rc-ui` `RunEvent::Reopen` 抑制主窗弹出，
//!   随后切回主线程触发 [`crate::manager::DockProxyCoordinator::activate_and_focus`] 直达对应代理窗。

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::manager::DockProxyCoordinator;

/// 点击远端通知后抑制 `rc-ui` 主窗 `RunEvent::Reopen` 弹出的默认原子时间窗（毫秒）。
pub const NOTIFICATION_REOPEN_SUPPRESS_MS: u64 = 2_500;

/// 点击通知时的回调签名（单会话兼容）：`(app_id, window_id, fallback_app_name)`。
pub type NotificationClickCallback = Arc<dyn Fn(String, Option<u32>, String) + Send + Sync>;

/// 多会话场景下点击通知时的回调签名：`(session_id, app_id, window_id, fallback_app_name)`。
pub type SessionNotificationClickCallback =
    Arc<dyn Fn(u64, String, Option<u32>, String) + Send + Sync>;

/// 发往系统通知中心的远端通知请求载荷。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteNotificationRequest {
    /// 来源远控会话 ID（`0` 表示单会话兼容路径；多设备模式填真实 `sid` 供点击精准回焦）。
    pub session_id: u64,
    /// 所属远端应用唯一标识（如 `"com.tencent.xinWeChat"`）。
    pub app_id: String,
    /// 可选关联远端窗口 ID。
    pub window_id: Option<u32>,
    /// 应用展示名（用于副标题与兜底标题）。
    pub app_name: String,
    /// 通知主标题。
    pub title: String,
    /// 可选通知副标题。
    pub subtitle: Option<String>,
    /// 通知正文。
    pub body: String,
    /// 可选通知右侧附件图标 PNG 字节。
    pub icon_png: Option<Vec<u8>>,
}

type PendingClickPayload = (u64, String, Option<u32>, String);

static REOPEN_SUPPRESS_UNTIL_MS: AtomicU64 = AtomicU64::new(0);
static NOTIFICATIONS_ENABLED: AtomicBool = AtomicBool::new(true);
static CLICK_CALLBACK: OnceLock<Mutex<Option<SessionNotificationClickCallback>>> = OnceLock::new();
static UNOPENED_APP_CLICK_CALLBACK: OnceLock<Mutex<Option<SessionNotificationClickCallback>>> =
    OnceLock::new();
static PENDING_CLICK: OnceLock<Mutex<Option<PendingClickPayload>>> = OnceLock::new();

fn click_callback_slot() -> &'static Mutex<Option<SessionNotificationClickCallback>> {
    CLICK_CALLBACK.get_or_init(|| Mutex::new(None))
}

fn unopened_click_callback_slot() -> &'static Mutex<Option<SessionNotificationClickCallback>> {
    UNOPENED_APP_CLICK_CALLBACK.get_or_init(|| Mutex::new(None))
}

fn pending_click_slot() -> &'static Mutex<Option<PendingClickPayload>> {
    PENDING_CLICK.get_or_init(|| Mutex::new(None))
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// 在 XPC 回调线程或测试中同步写入防弹主窗截止时间戳（单调取大，绝不缩短现有窗口）。
pub fn mark_notification_clicked_at(now_ms: u64, duration_ms: u64) {
    let deadline = now_ms.saturating_add(duration_ms);
    let _ = REOPEN_SUPPRESS_UNTIL_MS.fetch_max(deadline, Ordering::AcqRel);
}

/// 使用当前系统时间同步置位防弹主窗截止时间戳（`+NOTIFICATION_REOPEN_SUPPRESS_MS`）。
pub fn mark_notification_clicked_now() {
    mark_notification_clicked_at(now_epoch_ms(), NOTIFICATION_REOPEN_SUPPRESS_MS);
}

/// 判定在给定时刻 `now_ms` 是否仍处于点击通知后的主窗 Reopen 抑制期内（供单测确定性断言）。
#[must_use]
pub fn is_notification_reopen_suppressed_at(now_ms: u64) -> bool {
    let until = REOPEN_SUPPRESS_UNTIL_MS.load(Ordering::Acquire);
    until > 0 && now_ms < until
}

/// 供 `rc-ui` `RunEvent::Reopen` 查询：当前是否应抑制主控制面板弹出（无锁原子读取）。
#[must_use]
pub fn is_notification_reopen_suppressed() -> bool {
    is_notification_reopen_suppressed_at(now_epoch_ms())
}

/// 清零防弹主窗抑制时间戳（供测试隔离或显式重置使用）。
pub fn clear_notification_reopen_suppression() {
    REOPEN_SUPPRESS_UNTIL_MS.store(0, Ordering::Release);
}

/// 开关本地系统通知推送能力。
pub fn set_notifications_enabled(enabled: bool) {
    NOTIFICATIONS_ENABLED.store(enabled, Ordering::Release);
}

/// 查询当前是否允许推送远端系统通知。
#[must_use]
pub fn notifications_enabled() -> bool {
    NOTIFICATIONS_ENABLED.load(Ordering::Acquire)
}

/// 强守卫：检查当前进程是否以合法 `.app` Bundle（带 `CFBundleIdentifier`）身份运行。
///
/// 在 `cargo test`、`rc-cli` 或未打包裸二进制中恒返回 `false`，避免调用
/// `UNUserNotificationCenter::currentNotificationCenter()` 触发 macOS ObjC 异常崩溃。
#[must_use]
pub fn is_bundled_app() -> bool {
    #[cfg(target_os = "macos")]
    {
        use objc2_foundation::NSBundle;

        objc2::rc::autoreleasepool(|_| {
            let bundle = NSBundle::mainBundle();
            let has_id = bundle.bundleIdentifier().is_some();
            let is_app = bundle
                .bundleURL()
                .pathExtension()
                .is_some_and(|ext| ext.to_string().eq_ignore_ascii_case("app"));
            has_id && is_app
        })
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

/// 主进程启动期调用（单会话兼容）：绑定点击通知回调并在 `.app` 环境下注册 `UNUserNotificationCenterDelegate`。
pub fn configure_on_launch(on_click: NotificationClickCallback) {
    configure_on_launch_for_sessions(Arc::new(move |_sid, app_id, window_id, name| {
        on_click(app_id, window_id, name);
    }));
}

/// 主进程启动期调用（多会话感知）：绑定带 `session_id` 的点击通知回调并注册系统通知代理。
pub fn configure_on_launch_for_sessions(on_click: SessionNotificationClickCallback) {
    {
        let mut slot = click_callback_slot()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *slot = Some(on_click);
    }
    flush_pending_click_if_any();
    #[cfg(target_os = "macos")]
    appkit_notif::configure_center_delegate_if_bundled();
}

/// 注册/更新「点击尚未打开独立代理的应用通知」时的可选兜底回调（单会话兼容）。
pub fn set_unopened_app_click_callback(cb: Option<NotificationClickCallback>) {
    let wrapped: Option<SessionNotificationClickCallback> = cb.map(|inner| {
        let f: SessionNotificationClickCallback =
            Arc::new(move |_sid, app_id, window_id, name| inner(app_id, window_id, name));
        f
    });
    set_unopened_app_click_callback_for_sessions(wrapped);
}

/// 注册/更新多会话场景下「点击尚未打开独立代理的应用通知」时的可选兜底回调。
pub fn set_unopened_app_click_callback_for_sessions(cb: Option<SessionNotificationClickCallback>) {
    *unopened_click_callback_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = cb;
}

/// 便捷入口：启动期将通知点击回调绑定至 [`DockProxyCoordinator::activate_and_focus_for_session`]，
/// 自动守卫 `client_locked`，并在代理尚未打开时触发已注册的 `on_unopened_app_clicked` 兜底回调。
pub fn configure_with_coordinator(coordinator: Arc<DockProxyCoordinator>) {
    configure_on_launch_for_sessions(Arc::new(
        move |session_id, app_id, window_id, fallback_name| {
            if coordinator.is_client_locked() {
                return;
            }
            if !coordinator.activate_and_focus_for_session(session_id, &app_id, window_id) {
                let fallback_cb = unopened_click_callback_slot()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                if let Some(cb) = fallback_cb {
                    cb(session_id, app_id, window_id, fallback_name);
                }
            }
        },
    ));
}

/// 启动期同时绑定 [`DockProxyCoordinator`] 与未打开代理应用点击兜底回调（单会话兼容）。
pub fn configure_with_coordinator_and_fallback(
    coordinator: Arc<DockProxyCoordinator>,
    on_unopened_app_clicked: Option<NotificationClickCallback>,
) {
    set_unopened_app_click_callback(on_unopened_app_clicked);
    configure_with_coordinator(coordinator);
}

/// 启动期同时绑定 [`DockProxyCoordinator`] 与多会话感知的未打开代理应用点击兜底回调。
pub fn configure_with_coordinator_for_sessions(
    coordinator: Arc<DockProxyCoordinator>,
    on_unopened_app_clicked: Option<SessionNotificationClickCallback>,
) {
    set_unopened_app_click_callback_for_sessions(on_unopened_app_clicked);
    configure_with_coordinator(coordinator);
}

/// 投递一条远端应用通知横幅（非 `.app` 环境或已禁用时静默跳过，零异常）。
pub fn present_remote_notification(req: RemoteNotificationRequest) {
    if !notifications_enabled() || !is_bundled_app() {
        return;
    }
    #[cfg(target_os = "macos")]
    appkit_notif::present_notification_macos(req);
    #[cfg(not(target_os = "macos"))]
    let _ = req;
}

/// 模拟或处理一次通知点击（单会话兼容入口，`session_id = 0`）。
pub fn handle_notification_click_event(
    app_id: String,
    window_id: Option<u32>,
    fallback_app_name: String,
) {
    handle_notification_click_event_for_session(0, app_id, window_id, fallback_app_name);
}

/// 模拟或处理一次带 `session_id` 的通知点击：同步置位防弹主窗原子时间窗并分发点击回调。
pub fn handle_notification_click_event_for_session(
    session_id: u64,
    app_id: String,
    window_id: Option<u32>,
    fallback_app_name: String,
) {
    if app_id.is_empty() {
        return;
    }
    mark_notification_clicked_now();
    let cb = click_callback_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    if let Some(handler) = cb {
        handler(session_id, app_id, window_id, fallback_app_name);
    } else {
        *pending_click_slot()
            .lock()
            .unwrap_or_else(|e| e.into_inner()) =
            Some((session_id, app_id, window_id, fallback_app_name));
    }
}

fn flush_pending_click_if_any() {
    let pending = pending_click_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take();
    let cb = click_callback_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    if let (Some((sid, app_id, window_id, name)), Some(handler)) = (pending, cb) {
        handler(sid, app_id, window_id, name);
    }
}

#[cfg(target_os = "macos")]
mod appkit_notif {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::OnceLock;

    use block2::RcBlock;
    use objc2::rc::{autoreleasepool, Retained};
    use objc2::runtime::{AnyObject, Bool, NSObject, NSObjectProtocol, ProtocolObject};
    use objc2::{define_class, msg_send, AnyThread};
    use objc2_foundation::{NSDictionary, NSError, NSOperationQueue, NSString, NSURL};
    use objc2_user_notifications::{
        UNAuthorizationOptions, UNMutableNotificationContent, UNNotification,
        UNNotificationAttachment, UNNotificationDismissActionIdentifier,
        UNNotificationPresentationOptions, UNNotificationRequest, UNNotificationResponse,
        UNNotificationSound, UNUserNotificationCenter, UNUserNotificationCenterDelegate,
    };

    use super::{
        handle_notification_click_event_for_session, is_bundled_app, mark_notification_clicked_now,
        RemoteNotificationRequest,
    };

    static DELEGATE_REGISTERED: AtomicBool = AtomicBool::new(false);
    static AUTH_REQUESTED: AtomicBool = AtomicBool::new(false);

    struct SendableDelegate(Retained<RcNotificationDelegate>);
    // SAFETY: `RcNotificationDelegate` 无可变状态，仅作为 `UNUserNotificationCenter.delegate` 静态保活。
    unsafe impl Send for SendableDelegate {}
    // SAFETY: 同上。
    unsafe impl Sync for SendableDelegate {}

    static DELEGATE_HOLDER: OnceLock<SendableDelegate> = OnceLock::new();

    define_class!(
        #[unsafe(super(NSObject))]
        #[name = "RcDockProxyNotificationDelegate"]
        struct RcNotificationDelegate;

        unsafe impl NSObjectProtocol for RcNotificationDelegate {}

        unsafe impl UNUserNotificationCenterDelegate for RcNotificationDelegate {
            #[unsafe(method(userNotificationCenter:willPresentNotification:withCompletionHandler:))]
            fn will_present(
                &self,
                _center: &UNUserNotificationCenter,
                _notification: &UNNotification,
                completion_handler: &block2::DynBlock<dyn Fn(UNNotificationPresentationOptions)>,
            ) {
                let opts = UNNotificationPresentationOptions::Banner
                    | UNNotificationPresentationOptions::Sound
                    | UNNotificationPresentationOptions::List;
                completion_handler.call((opts,));
            }

            #[unsafe(method(userNotificationCenter:didReceiveNotificationResponse:withCompletionHandler:))]
            fn did_receive_response(
                &self,
                _center: &UNUserNotificationCenter,
                response: &UNNotificationResponse,
                completion_handler: &block2::DynBlock<dyn Fn()>,
            ) {
                // SAFETY: `UNNotificationDismissActionIdentifier` 为系统静态只读常量。
                let dismiss_id = unsafe { UNNotificationDismissActionIdentifier };
                if response.actionIdentifier().isEqualToString(dismiss_id) {
                    completion_handler.call(());
                    return;
                }

                let user_info = response.notification().request().content().userInfo();
                let session_id = extract_dict_string(&user_info, "session_id")
                    .parse::<u64>()
                    .unwrap_or(0);
                let app_id = extract_dict_string(&user_info, "app_id");
                let app_name = extract_dict_string(&user_info, "app_name");
                let wid_str = extract_dict_string(&user_info, "window_id");
                let window_id = wid_str.parse::<u32>().ok();

                if !app_id.is_empty() {
                    // 红队 M-P0-2：必须在 `usernoted` XPC 线程同步置位截止时间戳，
                    // 抢在主线程 `RunEvent::Reopen` / `applicationDidBecomeActive` 之前压制主窗弹出！
                    mark_notification_clicked_now();
                }

                let block = RcBlock::new(move || {
                    if !app_id.is_empty() {
                        handle_notification_click_event_for_session(
                            session_id,
                            app_id.clone(),
                            window_id,
                            app_name.clone(),
                        );
                    }
                });
                let main_q = NSOperationQueue::mainQueue();
                // SAFETY: 切回主线程执行点击抢焦回调。
                unsafe {
                    main_q.addOperationWithBlock(&block);
                }
                completion_handler.call(());
            }
        }
    );

    impl RcNotificationDelegate {
        fn new() -> Retained<Self> {
            // SAFETY: 继承自 `NSObject`，调用标准 `init`。
            unsafe { msg_send![Self::alloc(), init] }
        }
    }

    fn extract_dict_string(dict: &NSDictionary<AnyObject, AnyObject>, key: &str) -> String {
        let k = NSString::from_str(key);
        let key_obj: &AnyObject = k.as_ref();
        dict.objectForKey(key_obj)
            .and_then(|v| v.downcast_ref::<NSString>().map(ToString::to_string))
            .unwrap_or_default()
    }

    pub(super) fn configure_center_delegate_if_bundled() {
        if !is_bundled_app() || DELEGATE_REGISTERED.swap(true, Ordering::AcqRel) {
            return;
        }
        autoreleasepool(|_| {
            let holder =
                DELEGATE_HOLDER.get_or_init(|| SendableDelegate(RcNotificationDelegate::new()));
            let center = UNUserNotificationCenter::currentNotificationCenter();
            center.setDelegate(Some(ProtocolObject::from_ref(&*holder.0)));
            // 启动期即主动申请通知授权，避免首条远端通知在授权完成前被系统静默丢弃。
            request_auth_if_needed(&center);
        });
    }

    fn request_auth_if_needed(center: &UNUserNotificationCenter) {
        if AUTH_REQUESTED.swap(true, Ordering::AcqRel) {
            return;
        }
        let opts = UNAuthorizationOptions::Alert
            | UNAuthorizationOptions::Sound
            | UNAuthorizationOptions::Badge;
        let handler = RcBlock::new(|_granted: Bool, _err: *mut NSError| {});
        center.requestAuthorizationWithOptions_completionHandler(opts, &handler);
    }

    pub(super) fn present_notification_macos(req: RemoteNotificationRequest) {
        if !is_bundled_app() {
            return;
        }
        autoreleasepool(|_| {
            configure_center_delegate_if_bundled();
            let center = UNUserNotificationCenter::currentNotificationCenter();
            request_auth_if_needed(&center);

            let content = UNMutableNotificationContent::new();
            let title_text = if req.title.trim().is_empty() {
                req.app_name.as_str()
            } else {
                req.title.as_str()
            };
            content.setTitle(&NSString::from_str(title_text));
            if let Some(sub) = req.subtitle.as_deref().filter(|s| !s.trim().is_empty()) {
                content.setSubtitle(&NSString::from_str(sub));
            } else if !req.app_name.is_empty() && title_text != req.app_name {
                content.setSubtitle(&NSString::from_str(&req.app_name));
            }
            let body_text = if req.body.trim().is_empty() {
                "新消息"
            } else {
                req.body.as_str()
            };
            content.setBody(&NSString::from_str(body_text));
            content.setSound(Some(&UNNotificationSound::defaultSound()));

            let k_session_id = NSString::from_str("session_id");
            let k_app_id = NSString::from_str("app_id");
            let k_app_name = NSString::from_str("app_name");
            let k_window_id = NSString::from_str("window_id");
            let v_session_id = NSString::from_str(&req.session_id.to_string());
            let v_app_id = NSString::from_str(&req.app_id);
            let v_app_name = NSString::from_str(&req.app_name);
            let v_window_id =
                NSString::from_str(&req.window_id.map(|w| w.to_string()).unwrap_or_default());
            let keys: [&NSString; 4] = [&k_session_id, &k_app_id, &k_app_name, &k_window_id];
            let vals: [&NSString; 4] = [&v_session_id, &v_app_id, &v_app_name, &v_window_id];
            let user_info = NSDictionary::from_slices(&keys, &vals);
            // SAFETY: `user_info` 键值均为纯 `NSString`，满足 `UNMutableNotificationContent::setUserInfo:` plist 约束。
            unsafe {
                let raw_ptr: *const NSDictionary<NSString, NSString> = &*user_info;
                let any_dict: &NSDictionary<AnyObject, AnyObject> =
                    &*raw_ptr.cast::<NSDictionary<AnyObject, AnyObject>>();
                content.setUserInfo(any_dict);
            }

            if let Some(png_bytes) = req.icon_png.as_deref() {
                let icon_dir = std::env::temp_dir().join("rc-notif-icons");
                if std::fs::create_dir_all(&icon_dir).is_ok() {
                    let icon_file = icon_dir.join(format!("{}.png", uuid::Uuid::new_v4()));
                    if std::fs::write(&icon_file, png_bytes).is_ok() {
                        let url = NSURL::fileURLWithPath(&NSString::from_str(
                            &icon_file.to_string_lossy(),
                        ));
                        let att_id = NSString::from_str("icon");
                        // SAFETY: `url` 为刚刚写入的合法 PNG 本地文件 URL。
                        match unsafe {
                            UNNotificationAttachment::attachmentWithIdentifier_URL_options_error(
                                &att_id, &url, None,
                            )
                        } {
                            Ok(attachment) => {
                                let arr =
                                    objc2_foundation::NSArray::from_slice(&[attachment.as_ref()]);
                                content.setAttachments(&arr);
                            }
                            Err(_) => {
                                // 附件构造失败时立即清理临时 PNG，避免残留 `$TMPDIR/rc-notif-icons/*.png`。
                                let _ = std::fs::remove_file(&icon_file);
                            }
                        }
                    }
                }
            }

            let req_id = NSString::from_str(&format!("rc-{}-{}", req.app_id, uuid::Uuid::new_v4()));
            let request = UNNotificationRequest::requestWithIdentifier_content_trigger(
                &req_id, &content, None,
            );
            let handler = RcBlock::new(|_err: *mut NSError| {});
            center.addNotificationRequest_withCompletionHandler(&request, Some(&handler));
        });
    }
}
