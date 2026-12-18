//! macOS 物理防窥隐私幕布（AppKit `NSWindow` + `NSWindowSharingNone` + SCK 窗口排除）
//! 与虚拟显示器管理（CoreGraphics `CGVirtualDisplay` + 多屏枚举）。
//!
//! 所有 `unsafe` FFI 均附 `// SAFETY:` 说明。

use std::ffi::{c_char, c_void};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use objc2::msg_send;
use objc2::runtime::{AnyClass, AnyObject, Bool};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_foundation::NSString;

use super::display_power::{
    copy_all_display_modes, duplicate_low_res_modes_options, mode_metrics, CfOwned,
    K_CG_CONFIGURE_FOR_SESSION,
};
use super::raw;

/// 在线显示器信息（物理屏或虚拟屏）。
#[derive(Debug, Clone, PartialEq)]
pub struct OnlineDisplayInfo {
    /// macOS `CGDirectDisplayID`。
    pub id: u32,
    /// 可读显示器名称。
    pub name: String,
    /// 逻辑宽度（点）。
    pub width: u32,
    /// 逻辑高度（点）。
    pub height: u32,
    /// 全局坐标原点 X。
    pub origin_x: f64,
    /// 全局坐标原点 Y。
    pub origin_y: f64,
    /// 是否为主显示器。
    pub is_main: bool,
    /// 是否为本进程创建的虚拟显示器。
    pub is_virtual: bool,
}

// ─────────────────────────────────────────────────────────────────────────────
// SCK 隐私幕布排除窗口 ID 注册表
// ─────────────────────────────────────────────────────────────────────────────

static PRIVACY_EXCLUDED_WIDS: OnceLock<Mutex<Vec<u32>>> = OnceLock::new();

fn excluded_wids_lock() -> &'static Mutex<Vec<u32>> {
    PRIVACY_EXCLUDED_WIDS.get_or_init(|| Mutex::new(Vec::new()))
}

/// 返回当前需要从 ScreenCaptureKit 采集中排除的隐私幕布 `CGWindowID` 列表。
pub(crate) fn privacy_excluded_window_ids() -> Vec<u32> {
    excluded_wids_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

fn set_privacy_excluded_window_ids(ids: Vec<u32>) {
    *excluded_wids_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = ids;
}

// ─────────────────────────────────────────────────────────────────────────────
// 主线程安全派发辅助（防同线程死锁）
// ─────────────────────────────────────────────────────────────────────────────

extern "C" {
    fn pthread_main_np() -> i32;
    static _dispatch_main_q: c_void;
    fn dispatch_async_f(
        queue: *const c_void,
        context: *mut c_void,
        work: extern "C" fn(*mut c_void),
    );
}

/// 在主线程安全执行 AppKit 闭包：
/// - 已在主线程时直接同步执行；
/// - 非主线程时通过堆分配 `Arc<(Mutex<Option<R>>, Condvar)>` + `dispatch_async_f` 派发并带 2s 有界等待，
///   避免在 `LoginWindow` / `rc-cli` / 停机退出（主队列已停止泵送）时发生永久 ABBA 死锁或栈指针悬空。
fn run_on_main_thread_bounded<R: Send + 'static, F: FnOnce() -> R + Send + 'static>(
    f: F,
) -> Result<R, String> {
    use std::sync::{Arc, Condvar};
    use std::time::Duration;

    // SAFETY: `pthread_main_np` 是 macOS 线程安全的无参查询函数。
    let is_main = unsafe { pthread_main_np() } != 0;
    if is_main {
        return Ok(objc2::rc::autoreleasepool(|_| f()));
    }

    struct AsyncWork<R, F> {
        func: Option<F>,
        done: Arc<(Mutex<Option<R>>, Condvar)>,
    }
    extern "C" fn trampoline<R: Send + 'static, F: FnOnce() -> R + Send + 'static>(
        ctx: *mut c_void,
    ) {
        // SAFETY: `ctx` 是下方 `Box::into_raw` 移交所有权的堆对象，由本回调唯一接管并在结束后安全释放。
        let mut work = unsafe { Box::from_raw(ctx.cast::<AsyncWork<R, F>>()) };
        let res = objc2::rc::autoreleasepool(|_| work.func.take().map(|f| f()));
        let (lock, cvar) = &*work.done;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        *guard = res;
        cvar.notify_all();
    }

    let done: Arc<(Mutex<Option<R>>, Condvar)> = Arc::new((Mutex::new(None), Condvar::new()));
    let boxed = Box::new(AsyncWork {
        func: Some(f),
        done: Arc::clone(&done),
    });
    let ctx = Box::into_raw(boxed).cast::<c_void>();
    // SAFETY: `_dispatch_main_q` 是 libdispatch 全局主队列符号；`ctx` 指向堆分配对象，所有权转移给 `trampoline`。
    unsafe {
        dispatch_async_f(
            std::ptr::addr_of!(_dispatch_main_q),
            ctx,
            trampoline::<R, F>,
        );
    }

    let (lock, cvar) = &*done;
    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while guard.is_none() {
        let Some(rem) = deadline.checked_duration_since(std::time::Instant::now()) else {
            return Err("主线程 AppKit 事件循环未响应（可能处于无桌面/停机阶段）".to_string());
        };
        let (g, wait_res) = cvar
            .wait_timeout(guard, rem)
            .unwrap_or_else(|e| e.into_inner());
        guard = g;
        if wait_res.timed_out() && guard.is_none() {
            return Err("主线程 AppKit 事件循环未响应（可能处于无桌面/停机阶段）".to_string());
        }
    }
    Ok(guard.take().expect("guarded result must be Some"))
}

// ─────────────────────────────────────────────────────────────────────────────
// AppKit 物理防窥隐私幕布（NSWindow + NSWindowSharingNone）
// ─────────────────────────────────────────────────────────────────────────────

struct RawObjcPtr(*mut AnyObject);
// SAFETY: 内部指针仅在主线程解引用与释放（通过 `run_on_main_thread_sync` 串行保护）。
unsafe impl Send for RawObjcPtr {}

static CURTAIN_WINDOWS: OnceLock<Mutex<Vec<RawObjcPtr>>> = OnceLock::new();

fn curtain_windows_lock() -> &'static Mutex<Vec<RawObjcPtr>> {
    CURTAIN_WINDOWS.get_or_init(|| Mutex::new(Vec::new()))
}

fn preset_colors(preset: &str) -> (f64, f64, f64, &'static str) {
    match preset {
        "preset-2" => (0.09, 0.11, 0.16, "深邃星空 · 远程隐私保护中"),
        "preset-3" => (0.06, 0.15, 0.13, "静谧森绿 · 远程隐私保护中"),
        "preset-4" => (0.14, 0.10, 0.22, "极光紫夜 · 远程隐私保护中"),
        "preset-5" => (0.13, 0.13, 0.14, "极简石墨 · 远程隐私保护中"),
        "preset-6" => (0.02, 0.02, 0.03, "纯黑防窥 · 远程隐私保护中"),
        _ => (0.07, 0.14, 0.28, "守护深蓝 · 远程隐私保护中"),
    }
}

/// 在主线程清理所有现存隐私幕布窗口。
fn clear_curtain_windows_on_main() {
    let old = {
        let mut guard = curtain_windows_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *guard)
    };
    set_privacy_excluded_window_ids(Vec::new());
    for RawObjcPtr(ptr) in old {
        if !ptr.is_null() {
            // SAFETY: `ptr` 是之前 retain 持有的有效 `NSWindow*`，当前位于主线程。
            unsafe {
                let _: () = msg_send![ptr, orderOut: std::ptr::null_mut::<AnyObject>()];
                let _: () = msg_send![ptr, close];
                let _: () = msg_send![ptr, release];
            }
        }
    }
}

/// 开启或更新被控端物理防窥隐私幕布（遮挡全部显示器但对 SCK 采集不可见）。
pub(crate) fn set_privacy_curtain(
    mode: &str,
    preset: &str,
    custom_image_bytes: Option<&[u8]>,
) -> Result<(), String> {
    let mode_owned = mode.to_string();
    let preset_owned = preset.to_string();
    let img_owned = custom_image_bytes.map(|b| b.to_vec());

    run_on_main_thread_bounded(move || {
        clear_curtain_windows_on_main();
        if mode_owned == "off" {
            return Ok(());
        }

        let Some(ns_screen_cls) = AnyClass::get(c"NSScreen") else {
            return Err("AppKit NSScreen 不可用".to_string());
        };
        let Some(ns_window_cls) = AnyClass::get(c"NSWindow") else {
            return Err("AppKit NSWindow 不可用".to_string());
        };
        let Some(ns_color_cls) = AnyClass::get(c"NSColor") else {
            return Err("AppKit NSColor 不可用".to_string());
        };

        // SAFETY: `[NSScreen screens]` 返回有效 `NSArray<NSScreen*>`（主线程调用）。
        let screens: *mut AnyObject = unsafe { msg_send![ns_screen_cls, screens] };
        if screens.is_null() {
            return Err("未检测到可用屏幕".to_string());
        }
        // SAFETY: `screens` 非空且为 NSArray。
        let count: usize = unsafe { msg_send![screens, count] };
        if count == 0 {
            return Err("未检测到可用屏幕".to_string());
        }

        let (r, g, b, caption) = if mode_owned == "black" {
            (0.0, 0.0, 0.0, "")
        } else {
            preset_colors(&preset_owned)
        };

        // SAFETY: `colorWithSRGBRed:green:blue:alpha:` 返回有效 autoreleased `NSColor*`。
        let bg_color: *mut AnyObject = unsafe {
            msg_send![
                ns_color_cls,
                colorWithSRGBRed: r,
                green: g,
                blue: b,
                alpha: 1.0f64
            ]
        };

        // 可选加载自定义图片 NSImage（一次构造复用给全部显示器）。
        let custom_ns_image: *mut AnyObject = if mode_owned == "privacy" {
            if let Some(ref bytes) = img_owned {
                if !bytes.is_empty() {
                    if let (Some(ns_data_cls), Some(ns_image_cls)) =
                        (AnyClass::get(c"NSData"), AnyClass::get(c"NSImage"))
                    {
                        // SAFETY: `bytes.as_ptr()` 在 `dataWithBytes:length:` 拷贝期间有效。
                        let ns_data: *mut AnyObject = unsafe {
                            msg_send![
                                ns_data_cls,
                                dataWithBytes: bytes.as_ptr().cast::<c_void>(),
                                length: bytes.len()
                            ]
                        };
                        if !ns_data.is_null() {
                            // SAFETY: `alloc` + `initWithData:` 标准 NSImage 构造；后续在函数末尾 release。
                            unsafe {
                                let alloc_img: *mut AnyObject = msg_send![ns_image_cls, alloc];
                                msg_send![alloc_img, initWithData: ns_data]
                            }
                        } else {
                            std::ptr::null_mut()
                        }
                    } else {
                        std::ptr::null_mut()
                    }
                } else {
                    std::ptr::null_mut()
                }
            } else {
                std::ptr::null_mut()
            }
        } else {
            std::ptr::null_mut()
        };

        let mut created_windows: Vec<RawObjcPtr> = Vec::with_capacity(count);
        let mut excluded_wids: Vec<u32> = Vec::with_capacity(count);

        for i in 0..count {
            // SAFETY: `i < count`，`objectAtIndex:` 返回有效 `NSScreen*`。
            let screen: *mut AnyObject = unsafe { msg_send![screens, objectAtIndex: i] };
            if screen.is_null() {
                continue;
            }
            // SAFETY: `frame` 返回屏幕 CGRect。
            let frame: CGRect = unsafe { msg_send![screen, frame] };

            // NSWindowStyleMaskBorderless = 0, NSBackingStoreBuffered = 2
            // SAFETY: 主线程构造无边框缓冲 NSWindow；返回 +1 强引用归 `created_windows` 所有。
            let win: *mut AnyObject = unsafe {
                let alloc_win: *mut AnyObject = msg_send![ns_window_cls, alloc];
                msg_send![
                    alloc_win,
                    initWithContentRect: frame,
                    styleMask: 0usize,
                    backing: 2usize,
                    defer: Bool::NO
                ]
            };
            if win.is_null() {
                continue;
            }

            // SAFETY: 对有效 `NSWindow*` 设置窗口属性、防截屏标志与全空间置顶行为。
            unsafe {
                let _: () = msg_send![win, setReleasedWhenClosed: Bool::NO];
                let _: () = msg_send![win, setOpaque: Bool::YES];
                let _: () = msg_send![win, setHasShadow: Bool::NO];
                let _: () = msg_send![win, setIgnoresMouseEvents: Bool::YES];
                // NSWindowSharingNone = 0：阻止常规系统截屏捕获幕布。
                let _: () = msg_send![win, setSharingType: 0usize];
                // NSScreenSaverWindowLevel = 1000：覆盖菜单栏、Dock 与所有常规窗口。
                let _: () = msg_send![win, setLevel: 1000isize];
                // CanJoinAllSpaces (1<<0) | Stationary (1<<4) | FullScreenAuxiliary (1<<8)
                let _: () = msg_send![win, setCollectionBehavior: (1usize << 0) | (1usize << 4) | (1usize << 8)];
                if !bg_color.is_null() {
                    let _: () = msg_send![win, setBackgroundColor: bg_color];
                }
                let _: () = msg_send![win, setFrame: frame, display: Bool::YES];

                let content_view: *mut AnyObject = msg_send![win, contentView];
                let bounds = CGRect::new(CGPoint::new(0.0, 0.0), frame.size);
                if !content_view.is_null() {
                    if !custom_ns_image.is_null() {
                        if let Some(iv_cls) = AnyClass::get(c"NSImageView") {
                            let iv_alloc: *mut AnyObject = msg_send![iv_cls, alloc];
                            let iv: *mut AnyObject = msg_send![iv_alloc, initWithFrame: bounds];
                            if !iv.is_null() {
                                let _: () = msg_send![iv, setImage: custom_ns_image];
                                // NSImageScaleProportionallyUpOrDown = 3
                                let _: () = msg_send![iv, setImageScaling: 3usize];
                                let _: () = msg_send![content_view, addSubview: iv];
                                let _: () = msg_send![iv, release];
                            }
                        }
                    } else if !caption.is_empty() {
                        if let (Some(tf_cls), Some(font_cls)) =
                            (AnyClass::get(c"NSTextField"), AnyClass::get(c"NSFont"))
                        {
                            let label_w = (frame.size.width * 0.8).clamp(320.0, 720.0);
                            let label_h = 84.0;
                            let label_rect = CGRect::new(
                                CGPoint::new(
                                    (frame.size.width - label_w) * 0.5,
                                    (frame.size.height - label_h) * 0.5,
                                ),
                                CGSize::new(label_w, label_h),
                            );
                            let tf_alloc: *mut AnyObject = msg_send![tf_cls, alloc];
                            let tf: *mut AnyObject = msg_send![tf_alloc, initWithFrame: label_rect];
                            if !tf.is_null() {
                                let ns_str = NSString::from_str(&format!(
                                    "{caption}\nRabbitControl 正在进行远程控制，屏幕内容已受保护"
                                ));
                                let _: () = msg_send![tf, setStringValue: &*ns_str];
                                let _: () = msg_send![tf, setBezeled: Bool::NO];
                                let _: () = msg_send![tf, setDrawsBackground: Bool::NO];
                                let _: () = msg_send![tf, setEditable: Bool::NO];
                                let _: () = msg_send![tf, setSelectable: Bool::NO];
                                // NSTextAlignmentCenter = 1
                                let _: () = msg_send![tf, setAlignment: 1isize];
                                let white: *mut AnyObject = msg_send![ns_color_cls, whiteColor];
                                if !white.is_null() {
                                    let _: () = msg_send![tf, setTextColor: white];
                                }
                                let font: *mut AnyObject =
                                    msg_send![font_cls, systemFontOfSize: 22.0f64];
                                if !font.is_null() {
                                    let _: () = msg_send![tf, setFont: font];
                                }
                                let _: () = msg_send![content_view, addSubview: tf];
                                let _: () = msg_send![tf, release];
                            }
                        }
                    }
                }

                let _: () = msg_send![win, orderFrontRegardless];
                let wid: isize = msg_send![win, windowNumber];
                if wid > 0 {
                    excluded_wids.push(wid as u32);
                }
            }

            created_windows.push(RawObjcPtr(win));
        }

        if !custom_ns_image.is_null() {
            // SAFETY: 配对释放上面 `alloc`/`initWithData:` 持有的 +1 `NSImage*`（`NSImageView` 已自行 retain）。
            unsafe {
                let _: () = msg_send![custom_ns_image, release];
            }
        }

        set_privacy_excluded_window_ids(excluded_wids);
        *curtain_windows_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = created_windows;
        Ok(())
    })?
}

/// 关闭并销毁全部物理防窥隐私幕布窗口（幂等）。
pub(crate) fn clear_privacy_curtain() {
    let has_any = !curtain_windows_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_empty()
        || !privacy_excluded_window_ids().is_empty();
    if !has_any {
        return;
    }
    if let Err(err) = run_on_main_thread_bounded(clear_curtain_windows_on_main) {
        eprintln!("[rc-capture-macos] 清理隐私幕布超时/跳过: {err}");
        set_privacy_excluded_window_ids(Vec::new());
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// CoreGraphics 多屏枚举 + 虚拟显示器（CGVirtualDisplay）
// ─────────────────────────────────────────────────────────────────────────────

struct HeldVirtualDisplay {
    display_id: u32,
    name: String,
    width: u32,
    height: u32,
    refresh_hz: u32,
    obj: *mut AnyObject,
    _queue: dispatch2::DispatchRetained<dispatch2::DispatchQueue>,
}

// SAFETY: `CGVirtualDisplay` ObjC 对象受 `VIRTUAL_DISPLAYS` 互斥锁保护，仅在创建与销毁（`release`）时访问。
unsafe impl Send for HeldVirtualDisplay {}

impl Drop for HeldVirtualDisplay {
    fn drop(&mut self) {
        if !self.obj.is_null() {
            // SAFETY: `self.obj` 为创建时持有的 +1 `CGVirtualDisplay*` 强引用，Drop 时精确配对 release。
            unsafe {
                let _: () = msg_send![self.obj, release];
            }
            self.obj = std::ptr::null_mut();
        }
    }
}

static VIRTUAL_DISPLAYS: OnceLock<Mutex<Vec<HeldVirtualDisplay>>> = OnceLock::new();

fn virtual_displays_lock() -> &'static Mutex<Vec<HeldVirtualDisplay>> {
    VIRTUAL_DISPLAYS.get_or_init(|| Mutex::new(Vec::new()))
}

/// 查询本进程持有的虚拟显示器实际激活刷新率（Hz，短锁读取，不跨 FFI 持锁）。
pub(crate) fn virtual_display_refresh_hz(display_id: u32) -> Option<u32> {
    virtual_displays_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .find(|v| v.display_id == display_id)
        .map(|v| v.refresh_hz)
}

/// 检测当前 macOS 运行时是否导出创建 `CGVirtualDisplay` 所需的全部 CoreGraphics/Foundation 类。
///
/// 纯 ObjC 运行时类表只读查询，零锁、零副作用、零 TCC 权限弹窗。
pub(crate) fn is_virtual_display_supported() -> bool {
    AnyClass::get(c"CGVirtualDisplayDescriptor").is_some()
        && AnyClass::get(c"CGVirtualDisplaySettings").is_some()
        && AnyClass::get(c"CGVirtualDisplayMode").is_some()
        && AnyClass::get(c"CGVirtualDisplay").is_some()
        && AnyClass::get(c"NSArray").is_some()
        && AnyClass::get(c"NSMutableArray").is_some()
}

/// 校验并偶数对齐单个在线显示器的逻辑尺寸；过滤无头态 `kCGNullDirectDisplay(0)` 及 `< 2×2` 占位屏。
pub(super) fn sanitize_online_display_bounds(
    id: u32,
    width: f64,
    height: f64,
) -> Option<(u32, u32)> {
    if id == 0 || !width.is_finite() || !height.is_finite() || width < 2.0 || height < 2.0 {
        return None;
    }
    let w = (width.round() as u32) & !1;
    let h = (height.round() as u32) & !1;
    (w >= 2 && h >= 2).then_some((w, h))
}

/// 纯选择逻辑：将 `CGGetActiveDisplayList` 与 `CGGetOnlineDisplayList` 探测结果归并为待枚举显示器 ID 列表。
///
/// - 当 `active_ids` 为 `Ok(non_empty)` 时直接沿用，避免刚创建的虚拟屏在未进入活跃表前过早通过可见性检查；
/// - 当 `active_ids` 为 `Ok([])` 时仅回退采集处于休眠态且非镜像从屏的在线物理显示器（`asleep && !mirror_slave`），
///   确保物理屏息屏走原有唤醒路径而不误判为无头 0 屏，同时保持真正无显示器连接的无头 Mac 返回空列表；
/// - 当 `active_ids` 为 `Err(())` 时优先回退全部非镜像从屏的在线显示器，最后再兜底 `main_id != 0`。
pub(super) fn select_online_display_ids(
    active_ids: Result<Vec<u32>, ()>,
    online_entries: &[(u32, bool, bool)],
    main_id: u32,
) -> Vec<u32> {
    match active_ids {
        Ok(ids) if !ids.is_empty() => ids,
        Ok(_) => online_entries
            .iter()
            .filter(|&&(id, is_asleep, is_mirror_slave)| id != 0 && is_asleep && !is_mirror_slave)
            .map(|&(id, _, _)| id)
            .collect(),
        Err(()) => {
            let online: Vec<u32> = online_entries
                .iter()
                .filter(|&&(id, _, is_mirror_slave)| id != 0 && !is_mirror_slave)
                .map(|&(id, _, _)| id)
                .collect();
            if !online.is_empty() {
                online
            } else if main_id != 0 {
                vec![main_id]
            } else {
                Vec::new()
            }
        }
    }
}

/// 惰性查询 `CGGetOnlineDisplayList`（仅在 `active_displays()` 为空或失败时调用，正常亮屏热路径零开销）。
fn query_online_display_entries() -> Vec<(u32, bool, bool)> {
    const MAX_ONLINE_DISPLAYS: usize = 32;
    let mut ids = [0u32; MAX_ONLINE_DISPLAYS];
    let mut count = 0u32;
    // SAFETY: `ids` 容量为 `MAX_ONLINE_DISPLAYS`，`count` 为有效栈出参，纯只读 CoreGraphics 查询。
    let status = unsafe {
        raw::CGGetOnlineDisplayList(MAX_ONLINE_DISPLAYS as u32, ids.as_mut_ptr(), &mut count)
    };
    if status != 0 || count == 0 {
        return Vec::new();
    }
    let n = (count as usize).min(MAX_ONLINE_DISPLAYS);
    let mut entries = Vec::with_capacity(n);
    for &id in &ids[..n] {
        if id == 0 {
            continue;
        }
        // SAFETY: `id` 来自系统返回的在线显示器列表，`CGDisplayIsAsleep` 为纯只读查询。
        let is_asleep = unsafe { raw::CGDisplayIsAsleep(id) != 0 };
        let is_mirror_slave = core_graphics::display::CGDisplay::new(id).mirrors_display() != 0;
        entries.push((id, is_asleep, is_mirror_slave));
    }
    entries
}

/// 枚举当前全部在线显示器（含物理屏与本进程创建的虚拟屏）。
pub(crate) fn list_online_displays() -> Vec<OnlineDisplayInfo> {
    let main_id = core_graphics::display::CGDisplay::main().id;
    let active_res = core_graphics::display::CGDisplay::active_displays().map_err(|_| ());
    let active_ids = match &active_res {
        Ok(ids) if !ids.is_empty() => select_online_display_ids(active_res, &[], main_id),
        _ => {
            let online_entries = query_online_display_entries();
            select_online_display_ids(active_res, &online_entries, main_id)
        }
    };
    let virt_names: std::collections::HashMap<u32, String> = virtual_displays_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .map(|v| (v.display_id, v.name.clone()))
        .collect();

    let mut out = Vec::with_capacity(active_ids.len());
    let mut display_ordinal = 0usize;
    for &id in &active_ids {
        let disp = core_graphics::display::CGDisplay::new(id);
        let bounds = disp.bounds();
        let Some((w, h)) =
            sanitize_online_display_bounds(id, bounds.size.width, bounds.size.height)
        else {
            continue;
        };
        display_ordinal += 1;
        let is_main = main_id != 0 && id == main_id;
        let (is_virtual, name) = if let Some(vname) = virt_names.get(&id) {
            (true, vname.clone())
        } else if is_main {
            (false, format!("显示屏{display_ordinal} (主屏)"))
        } else {
            (false, format!("显示屏{display_ordinal}"))
        };
        out.push(OnlineDisplayInfo {
            id,
            name,
            width: w,
            height: h,
            origin_x: bounds.origin.x,
            origin_y: bounds.origin.y,
            is_main,
            is_virtual,
        });
    }
    // 主屏置顶，其后保持虚拟屏/副屏顺序。
    out.sort_by_key(|d| (!d.is_main, d.is_virtual, d.id));
    out
}

/// 规划虚拟显示器通告的刷新率列表（首位为默认激活档，并附带 `60.0` / `120.0` 候选模式）。
pub(crate) fn virtual_display_refresh_modes(requested_hz: Option<f64>) -> Vec<f64> {
    let valid_req = requested_hz.filter(|hz| hz.is_finite() && (24.0..=240.0).contains(hz));
    match valid_req {
        Some(hz) if (hz - 60.0).abs() >= 0.01 => vec![hz, 60.0],
        _ => vec![60.0, 120.0],
    }
}

/// 创建一个新的 macOS 虚拟显示器（默认通告 60Hz / 120Hz 模式，借助 CoreGraphics `CGVirtualDisplay`）。
pub(crate) fn create_virtual_display(
    width: u32,
    height: u32,
    hidpi: bool,
) -> Result<OnlineDisplayInfo, String> {
    create_virtual_display_with_refresh(width, height, hidpi, None)
}

/// 虚拟显示器 HiDPI 模式候选决策结果（纯逻辑，跨平台可测）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VirtualDisplayModeChoice {
    /// 命中目标逻辑尺寸的 2× HiDPI 模式（索引，刷新率 Hz）。
    HiDpi2x { index: usize, refresh_hz: u32 },
    /// 系统未生成 2× 模式时，回退至目标逻辑尺寸的 1× 模式（防止停留在 `max_w×max_h @ 1×` 极小 UI）。
    Logical1xFallback { index: usize, refresh_hz: u32 },
}

/// 纯函数：从 `CGDisplayCopyAllDisplayModes` 指标列表 `(w, h, pw, ph, refresh_hz)` 中为虚拟屏择优模式：
/// - 优先选择精确匹配 `w == logical_w && h == logical_h && pw == logical_w*2 && ph == logical_h*2` 的 2× HiDPI 模式
///   （优先命中 `preferred_hz`，否则选最高刷新率）；
/// - 若不存在 2× 模式，则选择精确匹配 `(logical_w, logical_h, logical_w, logical_h)` 的 1× 回退模式。
pub(crate) fn select_virtual_display_target_mode(
    candidates: &[(u32, u32, u32, u32, u32)],
    logical_w: u32,
    logical_h: u32,
    preferred_hz: f64,
) -> Option<VirtualDisplayModeChoice> {
    let target_pw = logical_w.saturating_mul(2);
    let target_ph = logical_h.saturating_mul(2);
    let matches_pref = |hz: u32| -> bool {
        hz > 0 && preferred_hz.is_finite() && (f64::from(hz) - preferred_hz).abs() <= 2.0
    };

    let mut best_2x: Option<(usize, u32, bool)> = None;
    let mut best_1x: Option<(usize, u32, bool)> = None;

    for (idx, &(w, h, pw, ph, hz)) in candidates.iter().enumerate() {
        if w != logical_w || h != logical_h {
            continue;
        }
        let pref = matches_pref(hz);
        if pw == target_pw && ph == target_ph {
            match best_2x {
                Some((_, best_hz, best_pref)) if (best_pref, best_hz) >= (pref, hz) => {}
                _ => best_2x = Some((idx, hz, pref)),
            }
        } else if pw == logical_w && ph == logical_h {
            match best_1x {
                Some((_, best_hz, best_pref)) if (best_pref, best_hz) >= (pref, hz) => {}
                _ => best_1x = Some((idx, hz, pref)),
            }
        }
    }

    if let Some((index, refresh_hz, _)) = best_2x {
        Some(VirtualDisplayModeChoice::HiDpi2x { index, refresh_hz })
    } else {
        best_1x.map(
            |(index, refresh_hz, _)| VirtualDisplayModeChoice::Logical1xFallback {
                index,
                refresh_hz,
            },
        )
    }
}

/// 通过事务式 CoreGraphics Display Configuration API 将指定显示器切换至目标 `CGDisplayModeRef`。
///
/// 仅对本登录会话生效（`kCGConfigureForSession`），失败时调用 `CGCancelDisplayConfiguration` 释放事务。
unsafe fn apply_cg_display_mode_for_session(
    display_id: u32,
    target_mode: *const c_void,
) -> Result<(), i32> {
    let mut config: *mut c_void = std::ptr::null_mut();
    // SAFETY: `config` 为栈上合法出参指针。
    let begin_status = unsafe { raw::CGBeginDisplayConfiguration(&mut config) };
    if begin_status != 0 || config.is_null() {
        return Err(begin_status);
    }
    // SAFETY: `config` 为有效事务句柄，`target_mode` 由调用方持有的 `CFArray` 保活。
    let cfg_status = unsafe {
        raw::CGConfigureDisplayWithDisplayMode(config, display_id, target_mode, std::ptr::null())
    };
    if cfg_status != 0 {
        // SAFETY: 事务配置失败必须取消释放 `CGDisplayConfigRef`。
        let _ = unsafe { raw::CGCancelDisplayConfiguration(config) };
        return Err(cfg_status);
    }
    // SAFETY: 事务已配置完成，仅当前会话生效。
    let complete_status =
        unsafe { raw::CGCompleteDisplayConfiguration(config, K_CG_CONFIGURE_FOR_SESSION) };
    if complete_status != 0 {
        return Err(complete_status);
    }
    Ok(())
}

/// 在 `CGVirtualDisplay::applySettings:` 成功后，通过有界短重试（最多 16 次 × 40ms，最长 600ms 睡眠）枚举并激活
/// 真正的 `logical_w × logical_h @ 2×` HiDPI 显示模式；若系统极端不支持 2× 且默认落在了
/// `max_w × max_h @ 1×`，则显式回退至 `logical_w × logical_h @ 1×` 防止极小 UI。
///
/// 返回实际激活的刷新率（若发生了模式切换且模式上报了正刷新率）。
fn activate_virtual_display_hidpi_mode(
    display_id: u32,
    logical_w: u32,
    logical_h: u32,
    preferred_hz: f64,
) -> Option<f64> {
    const MAX_ATTEMPTS: usize = 16;
    const RETRY_DELAY: Duration = Duration::from_millis(40);
    let target_pw = logical_w.saturating_mul(2);
    let target_ph = logical_h.saturating_mul(2);

    for attempt in 0..MAX_ATTEMPTS {
        // 读取当前生效显示模式，若已是精确 2× HiDPI 且刷新率吻合则幂等短路。
        // SAFETY: 纯只读查询当前显示模式，返回 +1 引用由 `CfOwned` 配对释放。
        let cur_metrics = CfOwned::from_raw(unsafe { raw::CGDisplayCopyDisplayMode(display_id) })
            .and_then(|cur| mode_metrics(cur.as_ptr()));
        if let Some((cw, ch, cpw, cph, chz, _)) = cur_metrics {
            let hz_ok = chz == 0
                || !preferred_hz.is_finite()
                || (f64::from(chz) - preferred_hz).abs() <= 2.0;
            if cw == logical_w && ch == logical_h && cpw == target_pw && cph == target_ph && hz_ok {
                return (chz > 0).then_some(f64::from(chz));
            }
        }

        let opts = duplicate_low_res_modes_options();
        if let Some(modes) = copy_all_display_modes(display_id, opts.as_deref()) {
            let count = modes.count();
            let mut raw_modes: Vec<*const c_void> = Vec::with_capacity(count.max(0) as usize);
            let mut candidates: Vec<(u32, u32, u32, u32, u32)> =
                Vec::with_capacity(count.max(0) as usize);
            for i in 0..count {
                // SAFETY: `i < count`，`modes` 在本作用域内全程保活。
                let raw_mode = unsafe { modes.value_at_index(i) };
                if raw_mode.is_null() {
                    continue;
                }
                if let Some((w, h, pw, ph, hz, _)) = mode_metrics(raw_mode) {
                    raw_modes.push(raw_mode);
                    candidates.push((w, h, pw, ph, hz));
                }
            }

            match select_virtual_display_target_mode(
                &candidates,
                logical_w,
                logical_h,
                preferred_hz,
            ) {
                Some(VirtualDisplayModeChoice::HiDpi2x { index, refresh_hz }) => {
                    // 若当前已是同分辨率同刷新率的 2× 模式则直接完成。
                    if cur_metrics.is_some_and(|(cw, ch, cpw, cph, chz, _)| {
                        cw == logical_w
                            && ch == logical_h
                            && cpw == target_pw
                            && cph == target_ph
                            && (refresh_hz == 0 || chz == refresh_hz)
                    }) {
                        return (refresh_hz > 0).then_some(f64::from(refresh_hz));
                    }
                    // SAFETY: `index < raw_modes.len()`，`modes` CFArray 在调用期间保活。
                    match unsafe { apply_cg_display_mode_for_session(display_id, raw_modes[index]) }
                    {
                        Ok(()) => return (refresh_hz > 0).then_some(f64::from(refresh_hz)),
                        Err(status) => {
                            eprintln!(
                                "[rc-capture-macos] 虚拟屏 {display_id} 激活 {logical_w}x{logical_h}@2x 模式失败 (attempt {attempt}): CGError {status}"
                            );
                        }
                    }
                }
                Some(VirtualDisplayModeChoice::Logical1xFallback { index, refresh_hz })
                    if attempt + 1 == MAX_ATTEMPTS =>
                {
                    // 最终尝试仍未发现 2× 模式：若当前落在了 3840x2160@1x（尺寸 != logical），显式回退至 logical@1x。
                    let needs_fallback = cur_metrics
                        .is_none_or(|(cw, ch, _, _, _, _)| cw != logical_w || ch != logical_h);
                    if needs_fallback {
                        // SAFETY: `index < raw_modes.len()`，`modes` CFArray 在调用期间保活。
                        if let Err(status) = unsafe {
                            apply_cg_display_mode_for_session(display_id, raw_modes[index])
                        } {
                            eprintln!(
                                "[rc-capture-macos] 虚拟屏 {display_id} 回退 {logical_w}x{logical_h}@1x 模式失败: CGError {status}"
                            );
                        } else {
                            eprintln!(
                                "[rc-capture-macos] 虚拟屏 {display_id} 在 {MAX_ATTEMPTS} 次重试后未找到 {logical_w}x{logical_h}@2x 模式，已回退 1× 模式"
                            );
                            return (refresh_hz > 0).then_some(f64::from(refresh_hz));
                        }
                    }
                }
                _ => {}
            }
        }

        if attempt + 1 < MAX_ATTEMPTS {
            std::thread::sleep(RETRY_DELAY);
        }
    }
    None
}

/// 创建一个指定目标刷新率的 macOS 虚拟显示器（若高刷模式被系统拒绝则自动回退 `60.0Hz`）。
pub(crate) fn create_virtual_display_with_refresh(
    width: u32,
    height: u32,
    hidpi: bool,
    requested_refresh_hz: Option<f64>,
) -> Result<OnlineDisplayInfo, String> {
    let w = width.clamp(640, 3840) & !1;
    let h = height.clamp(480, 2160) & !1;
    let refresh_modes = virtual_display_refresh_modes(requested_refresh_hz);

    let Some(desc_cls) = AnyClass::get(c"CGVirtualDisplayDescriptor") else {
        return Err("当前 macOS 系统未导出 CGVirtualDisplayDescriptor".to_string());
    };
    let Some(settings_cls) = AnyClass::get(c"CGVirtualDisplaySettings") else {
        return Err("当前 macOS 系统未导出 CGVirtualDisplaySettings".to_string());
    };
    let Some(mode_cls) = AnyClass::get(c"CGVirtualDisplayMode") else {
        return Err("当前 macOS 系统未导出 CGVirtualDisplayMode".to_string());
    };
    let Some(vdisp_cls) = AnyClass::get(c"CGVirtualDisplay") else {
        return Err("当前 macOS 系统未导出 CGVirtualDisplay".to_string());
    };
    let Some(ns_array_cls) = AnyClass::get(c"NSArray") else {
        return Err("Foundation NSArray 不可用".to_string());
    };
    let Some(ns_mut_array_cls) = AnyClass::get(c"NSMutableArray") else {
        return Err("Foundation NSMutableArray 不可用".to_string());
    };

    static NEXT_VDISP_SERIAL: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);

    let serial_num = {
        let guard = virtual_displays_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if guard.len() >= 4 {
            return Err("最多同时创建 4 个虚拟显示器".to_string());
        }
        NEXT_VDISP_SERIAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    };
    let vname = format!("虚拟显示屏 {serial_num}");

    let queue =
        dispatch2::DispatchQueue::new("rc.virtual.display", dispatch2::DispatchQueueAttr::SERIAL);
    let queue_ptr = (&*queue as *const dispatch2::DispatchQueue).cast::<AnyObject>();

    let (max_w, max_h) = if hidpi {
        (w.saturating_mul(2).min(7680), h.saturating_mul(2).min(4320))
    } else {
        (w, h)
    };

    // SAFETY: 以下 ObjC 消息调用均针对 Apple CoreGraphics `CGVirtualDisplay*` 运行时类；
    // 整体包裹在 `autoreleasepool` 中，且所有 alloc/init 返回的 +1 对象均配对 release，绝不泄漏。
    let (vdisp_obj, mut activated_refresh_hz, hidpi_applied): (*mut AnyObject, f64, bool) =
        objc2::rc::autoreleasepool(|_| unsafe {
            let ns_name = NSString::from_str(&vname);
            let desc_alloc: *mut AnyObject = msg_send![desc_cls, alloc];
            let desc: *mut AnyObject = msg_send![desc_alloc, init];
            if desc.is_null() {
                return Err("构造 CGVirtualDisplayDescriptor 失败".to_string());
            }
            let _: () = msg_send![desc, setName: &*ns_name];
            let _: () = msg_send![desc, setMaxPixelsWide: max_w];
            let _: () = msg_send![desc, setMaxPixelsHigh: max_h];
            let _: () = msg_send![desc, setSizeInMillimeters: CGSize::new(597.0, 336.0)];
            let _: () = msg_send![desc, setProductID: 0x0100u32.wrapping_add(serial_num)];
            let _: () = msg_send![desc, setVendorID: 0x1E6Du32];
            let _: () = msg_send![desc, setSerialNum: serial_num];
            let _: () = msg_send![desc, setQueue: queue_ptr];

            let vd_alloc: *mut AnyObject = msg_send![vdisp_cls, alloc];
            let vd: *mut AnyObject = msg_send![vd_alloc, initWithDescriptor: desc];
            let _: () = msg_send![desc, release];
            if vd.is_null() {
                return Err("系统拒绝创建 CGVirtualDisplay（可能受当前会话/权限限制）".to_string());
            }

            // Apple `CGVirtualDisplayMode` 声明的是物理像素维度，开 `hiDPI = 1` 时由系统减半合成 2× 逻辑模式；
            // 因此 `hidpi == true` 必须声明 `(max_w, max_h)`（如 `3840×2160`）以产出 `1920×1080@2×`，
            // 同时附带 `(w, h, 60.0)` 兜底模式防止不支持 HiDPI 的极端环境陷入 `3840×2160@1×`。
            let primary_mode_w = if hidpi { max_w } else { w };
            let primary_mode_h = if hidpi { max_h } else { h };
            let cap = refresh_modes.len() + usize::from(hidpi);
            let modes_arr: *mut AnyObject = msg_send![ns_mut_array_cls, arrayWithCapacity: cap];
            for hz in &refresh_modes {
                let mode_alloc: *mut AnyObject = msg_send![mode_cls, alloc];
                let mode: *mut AnyObject = msg_send![
                    mode_alloc,
                    initWithWidth: primary_mode_w,
                    height: primary_mode_h,
                    refreshRate: *hz
                ];
                if !mode.is_null() {
                    let _: () = msg_send![modes_arr, addObject: mode];
                    let _: () = msg_send![mode, release];
                }
            }
            if hidpi && (max_w != w || max_h != h) {
                let fb_alloc: *mut AnyObject = msg_send![mode_cls, alloc];
                let fb_mode: *mut AnyObject = msg_send![
                    fb_alloc,
                    initWithWidth: w,
                    height: h,
                    refreshRate: 60.0f64
                ];
                if !fb_mode.is_null() {
                    let _: () = msg_send![modes_arr, addObject: fb_mode];
                    let _: () = msg_send![fb_mode, release];
                }
            }
            let mode_count: usize = msg_send![modes_arr, count];
            if mode_count == 0 {
                let _: () = msg_send![vd, release];
                return Err("构造 CGVirtualDisplayMode 失败".to_string());
            }

            let settings_alloc: *mut AnyObject = msg_send![settings_cls, alloc];
            let settings: *mut AnyObject = msg_send![settings_alloc, init];
            if settings.is_null() {
                let _: () = msg_send![vd, release];
                return Err("构造 CGVirtualDisplaySettings 失败".to_string());
            }
            let _: () = msg_send![settings, setHiDPI: if hidpi { 1u32 } else { 0u32 }];
            let _: () = msg_send![settings, setModes: modes_arr];
            let mut applied: Bool = msg_send![vd, applySettings: settings];
            let mut applied_hz: f64 = refresh_modes.first().copied().unwrap_or(60.0);
            let mut used_hidpi = hidpi;

            // 回退梯队 1（HiDPI）：若系统/GPU 仅拒绝高刷或多模式，先重试单一 `(max_w, max_h, 60.0)` 保留 2× HiDPI。
            if !applied.as_bool() && hidpi {
                let hi_alloc: *mut AnyObject = msg_send![mode_cls, alloc];
                let hi_mode: *mut AnyObject = msg_send![
                    hi_alloc,
                    initWithWidth: max_w,
                    height: max_h,
                    refreshRate: 60.0f64
                ];
                if !hi_mode.is_null() {
                    let hi_arr: *mut AnyObject = msg_send![ns_array_cls, arrayWithObject: hi_mode];
                    let _: () = msg_send![settings, setHiDPI: 1u32];
                    let _: () = msg_send![settings, setModes: hi_arr];
                    applied = msg_send![vd, applySettings: settings];
                    if applied.as_bool() {
                        applied_hz = 60.0;
                        used_hidpi = true;
                    }
                    let _: () = msg_send![hi_mode, release];
                }
            }

            // 回退梯队 2：兜底单一 `(w, h, 60.0)` 1× 模式（保证虚拟屏在低规格 GPU 下仍可正常创建）。
            if !applied.as_bool() && (hidpi || refresh_modes.len() > 1) {
                let fb_alloc: *mut AnyObject = msg_send![mode_cls, alloc];
                let fb_mode: *mut AnyObject = msg_send![
                    fb_alloc,
                    initWithWidth: w,
                    height: h,
                    refreshRate: 60.0f64
                ];
                if !fb_mode.is_null() {
                    let fb_arr: *mut AnyObject = msg_send![ns_array_cls, arrayWithObject: fb_mode];
                    let _: () = msg_send![settings, setHiDPI: 0u32];
                    let _: () = msg_send![settings, setModes: fb_arr];
                    applied = msg_send![vd, applySettings: settings];
                    if applied.as_bool() {
                        applied_hz = 60.0;
                        used_hidpi = false;
                    }
                    let _: () = msg_send![fb_mode, release];
                }
            }

            let _: () = msg_send![settings, release];
            if !applied.as_bool() {
                let _: () = msg_send![vd, release];
                return Err("应用虚拟显示器分辨率配置失败".to_string());
            }
            Ok((vd, applied_hz, used_hidpi))
        })?;

    // SAFETY: `vdisp_obj` 非空且为有效 `CGVirtualDisplay*`。
    let display_id: u32 = unsafe { msg_send![vdisp_obj, displayID] };
    if display_id == 0 {
        // SAFETY: 释放无效实例。
        unsafe {
            let _: () = msg_send![vdisp_obj, release];
        }
        return Err("虚拟显示器未分配有效 CGDirectDisplayID".to_string());
    }

    if hidpi_applied && (max_w != w || max_h != h) {
        if let Some(switched_hz) =
            activate_virtual_display_hidpi_mode(display_id, w, h, activated_refresh_hz)
        {
            activated_refresh_hz = switched_hz;
        }
    }

    let recorded_refresh_hz = crate::refresh_rate::normalize_refresh_hz_f64(activated_refresh_hz)
        .unwrap_or(crate::refresh_rate::SAFE_FALLBACK_REFRESH_HZ);

    // 全部模式激活结束后再读取最终 `CGDisplay::bounds()`，确保 `OnlineDisplayInfo` 与系统真实逻辑边界 100% 一致。
    let bounds = core_graphics::display::CGDisplay::new(display_id).bounds();
    let final_w = if bounds.size.width.is_finite() && bounds.size.width >= 2.0 {
        (bounds.size.width.round() as u32) & !1
    } else {
        w
    };
    let final_h = if bounds.size.height.is_finite() && bounds.size.height >= 2.0 {
        (bounds.size.height.round() as u32) & !1
    } else {
        h
    };
    let is_main = display_id == core_graphics::display::CGDisplay::main().id;
    let info = OnlineDisplayInfo {
        id: display_id,
        name: vname.clone(),
        width: final_w,
        height: final_h,
        origin_x: bounds.origin.x,
        origin_y: bounds.origin.y,
        is_main,
        is_virtual: true,
    };

    virtual_displays_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(HeldVirtualDisplay {
            display_id,
            name: vname,
            width: final_w,
            height: final_h,
            refresh_hz: recorded_refresh_hz,
            obj: vdisp_obj,
            _queue: queue,
        });

    let _ = (c"", std::mem::size_of::<c_char>());
    Ok(info)
}

/// 销毁指定的虚拟显示器；存在并销毁返回 `true`。
pub(crate) fn destroy_virtual_display(display_id: u32) -> bool {
    let mut guard = virtual_displays_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(pos) = guard.iter().position(|v| v.display_id == display_id) {
        let removed = guard.remove(pos);
        drop(guard);
        let _ = (removed.width, removed.height);
        drop(removed);
        true
    } else {
        false
    }
}

/// 销毁本进程创建的全部虚拟显示器（幂等）。
pub(crate) fn destroy_all_virtual_displays() {
    let items = {
        let mut guard = virtual_displays_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *guard)
    };
    drop(items);
}
