//! macOS 应用静态图标提取与启动/退出桥接（由 [`super`] 按 macOS 挂载）。

#![allow(unsafe_code)]
#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::undocumented_unsafe_blocks)]
#![deny(missing_docs)]

use std::collections::HashSet;
use std::ffi::{c_char, c_void, CStr};

use base64::Engine as _;
use objc2::msg_send;
use objc2::runtime::{AnyClass, AnyObject, Bool};
use objc2_core_foundation::{CFString, CGPoint, CGRect, CGSize};
use objc2_foundation::NSString;
use rc_client_core::display_ctrl::{
    RemoteAppIcon, MAX_APP_ICONS_PER_REQUEST, MAX_APP_ICONS_RESPONSE_BYTES,
};

use super::imp::resolve_shared_pid_to_bundle_map;
use super::{
    compute_app_icon_meta_hash, encode_rgba_to_png, is_excluded_app_bundle, APP_ICON_TARGET_SIZE,
};
use crate::window_mode::ax_lookup;
use crate::window_mode::main_thread::run_on_main_thread_default;

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    static kCGColorSpaceSRGB: Option<&'static CFString>;
    fn CGColorSpaceCreateWithName(name: &CFString) -> *mut c_void;
    fn CGColorSpaceCreateDeviceRGB() -> *mut c_void;
    fn CGColorSpaceRelease(space: *mut c_void);
    fn CGBitmapContextCreate(
        data: *mut c_void,
        width: usize,
        height: usize,
        bits_per_component: usize,
        bytes_per_row: usize,
        space: *mut c_void,
        bitmap_info: u32,
    ) -> *mut c_void;
    fn CGContextDrawImage(ctx: *mut c_void, rect: CGRect, image: *const c_void);
    fn CGContextRelease(ctx: *mut c_void);
}

#[link(name = "AppKit", kind = "framework")]
extern "C" {}

pub(super) unsafe fn nsstring_to_rust(ptr: *mut AnyObject) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    // SAFETY: 调用方保证 `ptr` 为有效 `NSString*`，`UTF8String` 返回当前 autoreleasepool 有效的 C 串。
    let cptr: *const c_char = unsafe { msg_send![ptr, UTF8String] };
    if cptr.is_null() {
        return None;
    }
    // SAFETY: `cptr` 为非空 NUL 结尾 UTF-8 字符串。
    Some(
        unsafe { CStr::from_ptr(cptr) }
            .to_string_lossy()
            .into_owned(),
    )
}

unsafe fn ns_image_to_straight_rgba(ns_image: *mut AnyObject, target_size: u32) -> Option<Vec<u8>> {
    if ns_image.is_null() || target_size == 0 {
        return None;
    }
    let sz = target_size as usize;
    let mut rect = CGRect::new(
        CGPoint::new(0.0, 0.0),
        CGSize::new(f64::from(target_size), f64::from(target_size)),
    );
    // SAFETY: `ns_image` 非空，在主线程取 `CGImageForProposedRect:context:hints:`。
    let cg_img: *const c_void = unsafe {
        msg_send![
            ns_image,
            CGImageForProposedRect: &mut rect,
            context: std::ptr::null_mut::<AnyObject>(),
            hints: std::ptr::null_mut::<AnyObject>()
        ]
    };
    if cg_img.is_null() {
        return None;
    }
    // SAFETY: 优先创建 `kCGColorSpaceSRGB` 色彩空间（失败时回退 `DeviceRGB`），均按 Create Rule 返回 +1 引用并随后成对释放。
    let color_space = unsafe {
        let srgb = kCGColorSpaceSRGB
            .map(|name| CGColorSpaceCreateWithName(name))
            .unwrap_or(std::ptr::null_mut());
        if !srgb.is_null() {
            srgb
        } else {
            CGColorSpaceCreateDeviceRGB()
        }
    };
    if color_space.is_null() {
        return None;
    }
    let mut pixels = vec![0u8; sz * sz * 4];
    let bitmap_info = 1u32 | (4u32 << 12);
    // SAFETY: `pixels` 长度精确等于 `sz * sz * 4`。
    let ctx = unsafe {
        CGBitmapContextCreate(
            pixels.as_mut_ptr().cast::<c_void>(),
            sz,
            sz,
            8,
            sz * 4,
            color_space,
            bitmap_info,
        )
    };
    if ctx.is_null() {
        // SAFETY: 成对释放色彩空间。
        unsafe { CGColorSpaceRelease(color_space) };
        return None;
    }
    let draw_rect = CGRect::new(
        CGPoint::new(0.0, 0.0),
        CGSize::new(f64::from(target_size), f64::from(target_size)),
    );
    // SAFETY: `ctx` 与 `cg_img` 均有效。
    unsafe {
        CGContextDrawImage(ctx, draw_rect, cg_img);
        CGContextRelease(ctx);
        CGColorSpaceRelease(color_space);
    }
    for chunk in pixels.as_chunks_mut::<4>().0 {
        let a = u16::from(chunk[3]);
        if a > 0 && a < 255 {
            chunk[0] = ((u16::from(chunk[0]) * 255) / a).min(255) as u8;
            chunk[1] = ((u16::from(chunk[1]) * 255) / a).min(255) as u8;
            chunk[2] = ((u16::from(chunk[2]) * 255) / a).min(255) as u8;
        }
    }
    Some(pixels)
}

/// 按进程 PID 提取回退图标（主线程 `NSWorkspace.iconForFile:` / `NSRunningApplication.icon`），返回 PNG 字节。
pub(crate) fn fallback_process_icon_png(pid: i32) -> Option<Vec<u8>> {
    if pid <= 1 {
        return None;
    }
    let rgba = run_on_main_thread_default(move || {
        let app_cls = AnyClass::get(c"NSRunningApplication")?;
        // SAFETY: 主线程查找运行中应用。
        let app: *mut AnyObject =
            unsafe { msg_send![app_cls, runningApplicationWithProcessIdentifier: pid] };
        if app.is_null() {
            return None;
        }
        // SAFETY: 读取应用 `bundleURL.path`。
        let url_obj: *mut AnyObject = unsafe { msg_send![app, bundleURL] };
        let mut img: *mut AnyObject = std::ptr::null_mut();
        if !url_obj.is_null() {
            // SAFETY: 主线程调用 `NSWorkspace.sharedWorkspace.iconForFile:`。
            let path_obj: *mut AnyObject = unsafe { msg_send![url_obj, path] };
            if !path_obj.is_null() {
                if let Some(ws_cls) = AnyClass::get(c"NSWorkspace") {
                    // SAFETY: 公开 AppKit API。
                    let ws: *mut AnyObject = unsafe { msg_send![ws_cls, sharedWorkspace] };
                    if !ws.is_null() {
                        // SAFETY: `path_obj` 为有效 `NSString*`。
                        img = unsafe { msg_send![ws, iconForFile: path_obj] };
                    }
                }
            }
        }
        if img.is_null() {
            // SAFETY: 回退 `NSRunningApplication.icon`。
            img = unsafe { msg_send![app, icon] };
        }
        // SAFETY: 位于主线程，`img` 非空时为有效 `NSImage*`。
        unsafe { ns_image_to_straight_rgba(img, APP_ICON_TARGET_SIZE) }
    })
    .ok()??;
    encode_rgba_to_png(&rgba, APP_ICON_TARGET_SIZE, APP_ICON_TARGET_SIZE).ok()
}

/// 批量抓取静态应用图标（严格限制每批 `<= 8` 且载荷 `<= 160 KiB`）。
pub fn fetch_app_icons(app_ids: &[String]) -> Result<Vec<RemoteAppIcon>, String> {
    let capped: Vec<String> = app_ids
        .iter()
        .filter(|id| !id.is_empty() && !is_excluded_app_bundle(id))
        .take(MAX_APP_ICONS_PER_REQUEST)
        .cloned()
        .collect();
    if capped.is_empty() {
        return Ok(Vec::new());
    }

    let rgba_results: Vec<(String, Option<String>, Option<Vec<u8>>)> =
        run_on_main_thread_default(move || {
            let ws_cls = AnyClass::get(c"NSWorkspace");
            let ws: *mut AnyObject = ws_cls
                .map(|cls| {
                    // SAFETY: 主线程调用公开 `NSWorkspace.sharedWorkspace`。
                    unsafe { msg_send![cls, sharedWorkspace] }
                })
                .unwrap_or(std::ptr::null_mut());
            let mut rows = Vec::with_capacity(capped.len());
            for app_id in capped {
                let ns_bid = NSString::from_str(&app_id);
                let mut bundle_path = None;
                let mut img: *mut AnyObject = std::ptr::null_mut();
                if !ws.is_null() {
                    // SAFETY: 主线程调用 `URLForApplicationWithBundleIdentifier:`。
                    let url_obj: *mut AnyObject =
                        unsafe { msg_send![ws, URLForApplicationWithBundleIdentifier: &*ns_bid] };
                    if !url_obj.is_null() {
                        // SAFETY: 主线程读取 `NSURL.path` 并转为 Rust 字符串。
                        let path_obj: *mut AnyObject = unsafe { msg_send![url_obj, path] };
                        // SAFETY: `path_obj` 为刚取出的 `NSString*`（可为空，函数内判空）。
                        bundle_path = unsafe { nsstring_to_rust(path_obj) };
                        if !path_obj.is_null() {
                            // SAFETY: 主线程读取文件图标。
                            img = unsafe { msg_send![ws, iconForFile: path_obj] };
                        }
                    }
                }
                let rgba = if !img.is_null() {
                    // SAFETY: 位于主线程且 `img` 非空。
                    unsafe { ns_image_to_straight_rgba(img, APP_ICON_TARGET_SIZE) }
                } else {
                    None
                };
                rows.push((app_id, bundle_path, rgba));
            }
            rows
        })
        .map_err(|e| e.to_string())?;

    let mut out = Vec::with_capacity(rgba_results.len());
    let mut total_bytes: usize = 0;
    for (app_id, bundle_path, rgba_opt) in rgba_results {
        let Some(rgba) = rgba_opt else {
            continue;
        };
        let Ok(png_bytes) = encode_rgba_to_png(&rgba, APP_ICON_TARGET_SIZE, APP_ICON_TARGET_SIZE)
        else {
            continue;
        };
        let png_base64 = base64::engine::general_purpose::STANDARD.encode(&png_bytes);
        let estimated = png_base64.len() + app_id.len() + 128;
        if total_bytes.saturating_add(estimated) > MAX_APP_ICONS_RESPONSE_BYTES {
            break;
        }
        total_bytes += estimated;
        out.push(RemoteAppIcon {
            icon_hash: compute_app_icon_meta_hash(&app_id, bundle_path.as_deref()),
            app_id,
            mime: "image/png".to_string(),
            png_base64,
        });
    }
    Ok(out)
}

/// 唤起或启动指定 Bundle ID 的应用（取消隐藏、恢复最小化窗口、无可见层-0窗时发送 reopen）。
pub fn launch_or_reopen_app(app_id: &str) -> Result<Option<i32>, String> {
    if app_id.is_empty() || is_excluded_app_bundle(app_id) {
        return Err("无效的应用 Bundle ID".to_string());
    }
    let target = app_id.to_string();
    let pid_opt = run_on_main_thread_default(move || {
        let cls = AnyClass::get(c"NSRunningApplication")?;
        let ns_bid = NSString::from_str(&target);
        // SAFETY: 主线程按 Bundle ID 查询运行中应用数组。
        let arr: *mut AnyObject =
            unsafe { msg_send![cls, runningApplicationsWithBundleIdentifier: &*ns_bid] };
        if arr.is_null() {
            return None;
        }
        // SAFETY: `arr` 为有效 `NSArray`。
        let count: usize = unsafe { msg_send![arr, count] };
        if count == 0 {
            return None;
        }
        // SAFETY: `0 < count`。
        let app: *mut AnyObject = unsafe { msg_send![arr, objectAtIndex: 0usize] };
        if app.is_null() {
            return None;
        }
        // SAFETY: 位于主线程，`app` 为有效 `NSRunningApplication*`，读取只读属性并在隐藏时 `unhide`。
        let pid: i32 = unsafe {
            let is_hidden: bool = msg_send![app, isHidden];
            if is_hidden {
                let _: () = msg_send![app, unhide];
            }
            msg_send![app, processIdentifier]
        };
        Some(pid)
    })
    .map_err(|e| e.to_string())?;

    if let Some(pid) = pid_opt {
        ax_lookup::activate_process(pid, 0);
        if ax_lookup::ax_is_process_trusted() {
            let mut shared = HashSet::new();
            shared.insert(app_id.to_string());
            let pid_map = resolve_shared_pid_to_bundle_map(&shared);
            for (&cand_pid, mapped) in &pid_map {
                if mapped == app_id {
                    for ax_win in ax_lookup::all_windows(cand_pid) {
                        if ax_lookup::is_minimized(&ax_win) {
                            let _ = ax_lookup::unminimize(&ax_win);
                            ax_lookup::raise(&ax_win);
                        }
                    }
                }
            }
        }
        let has_layer0 = ax_lookup::list_cg_windows(true)
            .into_iter()
            .any(|w| w.owner_pid == pid && w.layer == 0 && w.alpha > 0.01);
        if !has_layer0 {
            let _ = std::process::Command::new("/usr/bin/open")
                .arg("-b")
                .arg(app_id)
                .status();
        }
        return Ok(Some(pid));
    }

    let status = std::process::Command::new("/usr/bin/open")
        .arg("-b")
        .arg(app_id)
        .status()
        .map_err(|e| format!("启动应用 {app_id} 失败: {e}"))?;
    if !status.success() {
        return Err(format!("启动应用 {app_id} 返回非零退出码: {status}"));
    }
    Ok(None)
}

/// 优雅请求退出指定应用（仅在 `quit_app == true` 时调用）。
pub fn terminate_app_gracefully(app_id: &str) -> Result<(), String> {
    if app_id.is_empty() || is_excluded_app_bundle(app_id) {
        return Err("无效的应用 Bundle ID".to_string());
    }
    let target = app_id.to_string();
    run_on_main_thread_default(move || {
        let Some(cls) = AnyClass::get(c"NSRunningApplication") else {
            return;
        };
        let ns_bid = NSString::from_str(&target);
        // SAFETY: 主线程按 Bundle ID 查找运行中应用并调用 `terminate`。
        let arr: *mut AnyObject =
            unsafe { msg_send![cls, runningApplicationsWithBundleIdentifier: &*ns_bid] };
        if arr.is_null() {
            return;
        }
        // SAFETY: `arr` 为有效 `NSArray`。
        let count: usize = unsafe { msg_send![arr, count] };
        for i in 0..count {
            // SAFETY: `i < count`。
            let app: *mut AnyObject = unsafe { msg_send![arr, objectAtIndex: i] };
            if !app.is_null() {
                // SAFETY: 公开 AppKit 优雅退出方法。
                let _: Bool = unsafe { msg_send![app, terminate] };
            }
        }
    })
    .map_err(|e| e.to_string())
}
