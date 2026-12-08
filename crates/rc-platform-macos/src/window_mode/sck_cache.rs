//! `SCShareableContent` 500ms 单点串行缓存与按需 Dock Tile 截屏封装（红队 M-P1-2）。
//!
//! 全屏视频流与多窗拓扑轮询共享同一 `replayd` XPC 通道；若多个调用方高频或并发调用
//! `SCShareableContent.excludingDesktopWindows`，极易惊扰全屏采集帧节拍并导致 Hitch。
//! 本模块使用全局单点互斥锁串行化查询，并在 `500ms` 窗口内复用最近快照。

#![allow(unsafe_code)]
#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::undocumented_unsafe_blocks)]
#![deny(missing_docs)]

use std::time::{Duration, Instant};

use crate::window_mode::ax_lookup::AxRect;

/// `SCShareableContent` 单点缓存有效期（红队 M-P1-2 要求 `500ms`）。
pub const SCK_CONTENT_CACHE_TTL: Duration = Duration::from_millis(500);

/// `SCShareableContent` 单次异步 XPC 超时上限。
pub const SCK_CONTENT_QUERY_TIMEOUT: Duration = Duration::from_millis(2500);

/// 从 `SCWindow` 提取的纯 Rust 窗口快照项（线程安全，不持有 ObjC 指针）。
#[derive(Debug, Clone, PartialEq)]
pub struct ScWindowInfo {
    /// `SCWindow.windowID`（即 `CGWindowID`）。
    pub window_id: u32,
    /// 所属进程 PID。
    pub pid: i32,
    /// 所属应用 Bundle ID。
    pub bundle_id: String,
    /// 所属应用可读名称。
    pub app_name: String,
    /// 窗口标题。
    pub title: String,
    /// 逻辑坐标边界（左上角原点）。
    pub frame: AxRect,
    /// 窗口层级（`windowLayer`）。
    pub layer: i32,
    /// 是否处于当前屏幕可见状态。
    pub is_on_screen: bool,
}

/// 纯 Rust 缓存决策器（供核心缓存与外置确定性单测复用）。
#[derive(Debug, Default)]
pub struct SckCachePolicy {
    epoch: u64,
    last_fetched: Option<Instant>,
    last_on_screen_only: bool,
    windows: Vec<ScWindowInfo>,
}

impl SckCachePolicy {
    /// 创建空缓存状态。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 返回当前缓存代次（每次 [`Self::invalidate`] 单调递增，用于拒绝失效前在途 XPC 的陈旧回填）。
    #[must_use]
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// 尝试在 `now` 时刻命中有效缓存；若 `force_refresh` 为真或已超 500ms 或需求更宽（需全 Space 但缓存仅含 on-screen），返回 `None`。
    #[must_use]
    pub fn try_get(
        &self,
        now: Instant,
        on_screen_only: bool,
        force_refresh: bool,
    ) -> Option<Vec<ScWindowInfo>> {
        if force_refresh {
            return None;
        }
        let fetched = self.last_fetched?;
        if now.saturating_duration_since(fetched) >= SCK_CONTENT_CACHE_TTL {
            return None;
        }
        // 全量缓存（on_screen_only == false）可同时满足仅在屏与全量查询；
        // 仅在屏缓存（on_screen_only == true）不可满足全量查询。
        if !on_screen_only && self.last_on_screen_only {
            return None;
        }
        if on_screen_only && !self.last_on_screen_only {
            return Some(
                self.windows
                    .iter()
                    .filter(|w| w.is_on_screen)
                    .cloned()
                    .collect(),
            );
        }
        Some(self.windows.clone())
    }

    /// 写入新快照。
    pub fn store(&mut self, now: Instant, on_screen_only: bool, windows: Vec<ScWindowInfo>) {
        self.last_fetched = Some(now);
        self.last_on_screen_only = on_screen_only;
        self.windows = windows;
    }

    /// 仅当当前代次仍等于 `expected_epoch` 时写入快照，避免无锁 XPC 期间发生 `invalidate()` 后
    /// 将迁移前 1× 旧坐标快照反写进 500ms 缓存。
    pub fn store_if_epoch(
        &mut self,
        expected_epoch: u64,
        now: Instant,
        on_screen_only: bool,
        windows: Vec<ScWindowInfo>,
    ) -> bool {
        if self.epoch != expected_epoch {
            return false;
        }
        self.store(now, on_screen_only, windows);
        true
    }

    /// 清空缓存并递增代次（供窗口迁移/救回、会话停止或单元测试重置）。
    pub fn invalidate(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        self.last_fetched = None;
        self.windows.clear();
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use std::ffi::c_void;
    use std::ptr::NonNull;
    use std::sync::{mpsc, Mutex, OnceLock};

    use objc2::rc::Retained;
    use objc2::runtime::{AnyClass, AnyObject, Bool};
    use objc2::{msg_send, sel, AnyThread};
    use objc2_core_foundation::{CFString, CGPoint, CGRect, CGSize};
    use objc2_foundation::NSError;
    use objc2_screen_capture_kit::{
        SCContentFilter, SCShareableContent, SCStreamConfiguration, SCWindow,
    };

    use super::*;

    static GLOBAL_CACHE: OnceLock<Mutex<SckCachePolicy>> = OnceLock::new();
    /// 单飞窗口枚举 XPC 串行锁：保留红队 M-P1-2 单点串行语义，但与 `GLOBAL_CACHE` 严格拆离，
    /// 确保 `GLOBAL_CACHE` 绝不跨 2.5s XPC 持锁，且 `invalidate_shareable_content_cache()` 恒为 O(1) 无阻塞。
    /// 锁序：`FETCH_SERIAL_LOCK -> GLOBAL_CACHE`（`invalidate_shareable_content_cache` 仅取 `GLOBAL_CACHE`）。
    static FETCH_SERIAL_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    /// 独立截屏串行锁（P1-9）：与窗口列表缓存锁彻底拆分，避免 4s 截屏 XPC 阻塞拓扑 `get_shareable_windows`。
    static SCREENSHOT_SERIAL_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

    fn cache_lock() -> &'static Mutex<SckCachePolicy> {
        GLOBAL_CACHE.get_or_init(|| Mutex::new(SckCachePolicy::new()))
    }

    fn fetch_serial_lock() -> &'static Mutex<()> {
        FETCH_SERIAL_LOCK.get_or_init(|| Mutex::new(()))
    }

    fn screenshot_lock() -> &'static Mutex<()> {
        SCREENSHOT_SERIAL_LOCK.get_or_init(|| Mutex::new(()))
    }

    /// 跨线程移交的 RAII `CGImageRef` 拥有权包装（P1-9）。
    ///
    /// 即使接收方超时丢弃 `Receiver`，迟到回调 `tx.send(Some(owned))` 失败时也会立即调用
    /// `Drop::drop` 触发 `CGImageRelease`，彻底杜绝 `CGImage` 永久泄漏。
    pub(crate) struct OwnedCgImage(*const c_void);

    // SAFETY: `CGImageRef` 为不可变 CoreFoundation 引用计数对象，`CGImageRelease` 线程安全，
    // 本包装保证唯一所有权并在 `Drop` 中精确释放一次。
    unsafe impl Send for OwnedCgImage {}

    impl OwnedCgImage {
        /// # Safety
        /// `raw` 必须为回调期间有效的非空 `CGImageRef`。
        unsafe fn retain_from_raw(raw: *const c_void) -> Option<Self> {
            if raw.is_null() {
                return None;
            }
            // SAFETY: 调用方保证 `raw` 为有效非空 `CGImageRef`，`CFRetain` 获取 +1 所有权。
            unsafe { CFRetain(raw) };
            Some(Self(raw))
        }

        fn as_ptr(&self) -> *const c_void {
            self.0
        }
    }

    impl Drop for OwnedCgImage {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: 与 `CFRetain` 成对释放且仅执行一次。
                unsafe { CGImageRelease(self.0) };
                self.0 = std::ptr::null();
            }
        }
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFRetain(cf: *const c_void) -> *const c_void;
        #[cfg(test)]
        fn CFGetRetainCount(cf: *const c_void) -> isize;
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        static kCGColorSpaceSRGB: Option<&'static CFString>;
        fn CGImageGetWidth(image: *const c_void) -> usize;
        fn CGImageGetHeight(image: *const c_void) -> usize;
        fn CGImageRelease(image: *const c_void);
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
        #[cfg(test)]
        fn CGBitmapContextCreateImage(ctx: *mut c_void) -> *const c_void;
        fn CGContextDrawImage(ctx: *mut c_void, rect: CGRect, image: *const c_void);
        fn CGContextRelease(ctx: *mut c_void);
    }

    /// 供外置单测验证 P1-9：`OwnedCgImage` 在接收端超时丢弃后经 `tx.send` 失败立即释放 `CGImage`（零泄漏），
    /// 且截屏锁与窗口列表缓存锁完全解耦。
    #[cfg(test)]
    pub(crate) fn verify_owned_cg_image_drop_and_lock_split() -> Result<(), String> {
        // 1. 截屏锁持锁期间仍可无阻塞获取窗口列表缓存锁
        let _shot_guard = screenshot_lock().lock().unwrap_or_else(|e| e.into_inner());
        let cache_try = cache_lock().try_lock();
        if cache_try.is_err() {
            return Err("cache_lock was blocked while screenshot_lock was held".to_string());
        }
        drop(cache_try);

        // 2. 创建 1x1 真实 CGImage，构造 OwnedCgImage (+1 retain) 后向已关闭 channel 发送，
        //    确认发送失败后引用计数精确回落，零泄漏。
        // SAFETY: 创建临时 RGB 色彩空间与 1x1 位图上下文，成对释放。
        unsafe {
            let space = CGColorSpaceCreateDeviceRGB();
            if space.is_null() {
                return Err("CGColorSpaceCreateDeviceRGB returned null".to_string());
            }
            let mut px = [255u8; 4];
            // kCGImageAlphaPremultipliedLast = 1
            let ctx =
                CGBitmapContextCreate(px.as_mut_ptr().cast::<c_void>(), 1, 1, 8, 4, space, 1u32);
            if ctx.is_null() {
                CGColorSpaceRelease(space);
                return Err("CGBitmapContextCreate returned null".to_string());
            }
            let img = CGBitmapContextCreateImage(ctx);
            CGContextRelease(ctx);
            CGColorSpaceRelease(space);
            if img.is_null() {
                return Err("CGBitmapContextCreateImage returned null".to_string());
            }
            let base_rc = CFGetRetainCount(img);
            let (tx, rx) = mpsc::channel::<Option<OwnedCgImage>>();
            drop(rx); // 模拟主调线程 1.5s 超时丢弃 rx
            let owned = OwnedCgImage::retain_from_raw(img);
            let elevated_rc = CFGetRetainCount(img);
            let send_res = tx.send(owned);
            let was_err = send_res.is_err();
            drop(send_res);
            let after_drop_rc = CFGetRetainCount(img);
            CGImageRelease(img);
            if !was_err {
                return Err("send on closed channel unexpectedly succeeded".to_string());
            }
            if elevated_rc != base_rc + 1 || after_drop_rc != base_rc {
                return Err(format!(
                    "unexpected retain count transitions: base={base_rc}, elevated={elevated_rc}, after_drop={after_drop_rc}"
                ));
            }
            Ok(())
        }
    }

    fn fetch_raw_content(
        exclude_desktop: bool,
        on_screen_only: bool,
    ) -> Result<Retained<SCShareableContent>, String> {
        if cfg!(test) {
            return Err("测试环境下跳过 SCShareableContent 真实 XPC".to_string());
        }
        let (tx, rx) = mpsc::channel();
        let block = block2::RcBlock::new(
            move |content: *mut SCShareableContent, error: *mut NSError| {
                let res = if !error.is_null() {
                    // SAFETY: 回调期间 `error` 有效，读取本地化描述字符串。
                    let desc = unsafe { (&*error).localizedDescription().to_string() };
                    Err(format!("SCShareableContent 查询失败: {desc}"))
                } else if let Some(ptr) = NonNull::new(content) {
                    // SAFETY: 回调借用指针非空，经 `Retained::retain` 升级为 +1 强引用。
                    unsafe { Retained::retain(ptr.as_ptr()) }
                        .ok_or_else(|| "retain SCShareableContent 失败".to_string())
                } else {
                    Err("SCShareableContent 返回空指针".to_string())
                };
                let _ = tx.send(res);
            },
        );
        // SAFETY: completionHandler block 签名与 ObjC API 严格匹配。
        unsafe {
            SCShareableContent::getShareableContentExcludingDesktopWindows_onScreenWindowsOnly_completionHandler(
                exclude_desktop,
                on_screen_only,
                &block,
            );
        }
        rx.recv_timeout(SCK_CONTENT_QUERY_TIMEOUT)
            .map_err(|_| "获取 SCShareableContent 超时".to_string())?
    }

    fn extract_windows(content: &SCShareableContent) -> Vec<ScWindowInfo> {
        // SAFETY: `windows` 为只读数组 getter。
        let wins = unsafe { content.windows() }.to_vec();
        let mut out = Vec::with_capacity(wins.len());
        for w in wins {
            // SAFETY: 均为 `SCWindow` 与 `SCRunningApplication` 的只读属性 getter。
            unsafe {
                let window_id = w.windowID();
                let frame = w.frame();
                let layer = w.windowLayer() as i32;
                let is_on_screen = w.isOnScreen();
                let title = w.title().map(|s| s.to_string()).unwrap_or_default();
                let (pid, bundle_id, app_name) = match w.owningApplication() {
                    Some(app) => (
                        app.processID(),
                        app.bundleIdentifier().to_string(),
                        app.applicationName().to_string(),
                    ),
                    None => (0, String::new(), String::new()),
                };
                out.push(ScWindowInfo {
                    window_id,
                    pid,
                    bundle_id,
                    app_name,
                    title,
                    frame: AxRect::new(
                        frame.origin.x,
                        frame.origin.y,
                        frame.size.width,
                        frame.size.height,
                    ),
                    layer,
                    is_on_screen,
                });
            }
        }
        out
    }

    /// 经由 500ms 全局单点串行缓存获取共享窗口列表。
    ///
    /// 并发与低延迟不变量：
    /// - 命中缓存时仅短暂读取 `GLOBAL_CACHE`，无需等待在途 XPC；
    /// - 未命中时经 `FETCH_SERIAL_LOCK` 串行化 XPC（M-P1-2），并在发起 `fetch_raw_content` 前释放 `GLOBAL_CACHE`；
    /// - 回填时通过 `store_if_epoch` 校验代次，防止在途 1× 旧快照覆盖窗口迁移/救回期间触发的 `invalidate()`。
    pub fn get_shareable_windows(
        on_screen_only: bool,
        force_refresh: bool,
    ) -> Result<Vec<ScWindowInfo>, String> {
        {
            let guard = cache_lock().lock().unwrap_or_else(|e| e.into_inner());
            if let Some(hit) = guard.try_get(Instant::now(), on_screen_only, force_refresh) {
                return Ok(hit);
            }
        }
        let _fetch_guard = fetch_serial_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let epoch_before = {
            let guard = cache_lock().lock().unwrap_or_else(|e| e.into_inner());
            if let Some(hit) = guard.try_get(Instant::now(), on_screen_only, force_refresh) {
                return Ok(hit);
            }
            guard.epoch()
        };
        let content = fetch_raw_content(true, on_screen_only)?;
        let windows = extract_windows(&content);
        {
            let mut guard = cache_lock().lock().unwrap_or_else(|e| e.into_inner());
            let _ = guard.store_if_epoch(
                epoch_before,
                Instant::now(),
                on_screen_only,
                windows.clone(),
            );
        }
        Ok(windows)
    }

    /// 主动失效全局 `SCShareableContent` 缓存（仅短暂持有 `GLOBAL_CACHE`，绝不等待 2.5s XPC）。
    pub fn invalidate_shareable_content_cache() {
        let mut guard = cache_lock().lock().unwrap_or_else(|e| e.into_inner());
        guard.invalidate();
    }

    /// 供单元测试验证：`FETCH_SERIAL_LOCK` 持有期间（模拟在途 2.5s XPC），
    /// `invalidate_shareable_content_cache()` 仍可立即无阻塞递增缓存代次并阻断陈旧回填。
    #[cfg(test)]
    pub(crate) fn verify_invalidate_nonblocking_during_xpc_fetch() -> Result<(), String> {
        let _fetch_guard = fetch_serial_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let epoch_before = {
            let mut guard = cache_lock().lock().unwrap_or_else(|e| e.into_inner());
            guard.store(Instant::now(), false, Vec::new());
            guard.epoch()
        };
        invalidate_shareable_content_cache();
        let mut guard = cache_lock()
            .try_lock()
            .map_err(|_| "cache_lock blocked while fetch_serial_lock was held".to_string())?;
        if guard.epoch() == epoch_before {
            return Err("invalidate_shareable_content_cache did not bump epoch".to_string());
        }
        if guard.store_if_epoch(epoch_before, Instant::now(), false, Vec::new()) {
            return Err("stale pre-invalidation snapshot unexpectedly wrote back".to_string());
        }
        if guard.try_get(Instant::now(), false, false).is_some() {
            return Err(
                "cache unexpectedly returned stale snapshot after invalidation".to_string(),
            );
        }
        Ok(())
    }

    /// 使用 `SCScreenshotManager`（macOS 14+）按需单并发截取 Dock Tile 区域为预乘 RGBA8 像素缓冲。
    pub fn capture_dock_tile_premultiplied_rgba(
        icon_square: AxRect,
    ) -> Option<(Vec<u8>, u32, u32)> {
        if cfg!(test) {
            return None;
        }
        // P1-9：前移 macOS 14+ `SCScreenshotManager` 与选择器检测，在触碰任何 macOS 14+ 配置 setter 前快速降级，
        // 彻底避免 macOS 13 未识别选择器崩溃。
        let mgr_cls = AnyClass::get(c"SCScreenshotManager")?;
        // SAFETY: 运行期校验 `respondsToSelector:` 兼容 macOS 13 降级。
        let supported: Bool = unsafe {
            msg_send![
                mgr_cls,
                respondsToSelector: sel!(captureImageWithFilter:configuration:completionHandler:)
            ]
        };
        if !supported.as_bool() {
            return None;
        }

        // P1-9：使用独立截屏串行锁，绝不占用 `GLOBAL_CACHE` 阻塞拓扑 `get_shareable_windows`。
        let _serial = screenshot_lock().lock().unwrap_or_else(|e| e.into_inner());
        let content = fetch_raw_content(false, true).ok()?;
        // SAFETY: 读取只读窗口数组并筛选 `com.apple.dock` 窗口。
        let mut dock_wins: Vec<Retained<SCWindow>> = unsafe { content.windows() }
            .to_vec()
            .into_iter()
            .filter(|w| unsafe {
                let bid_ok = w
                    .owningApplication()
                    .is_some_and(|a| a.bundleIdentifier().to_string() == "com.apple.dock");
                let f = w.frame();
                bid_ok && f.size.width >= 40.0 && f.size.height >= 40.0
            })
            .collect();
        if dock_wins.is_empty() {
            return None;
        }
        dock_wins.sort_by(|a, b| {
            // SAFETY: 读取 `windowLayer` 与 `frame`。
            let (al, af, bl, bf) =
                unsafe { (a.windowLayer(), a.frame(), b.windowLayer(), b.frame()) };
            let a_bar = al == 20;
            let b_bar = bl == 20;
            b_bar.cmp(&a_bar).then_with(|| {
                let ar = AxRect::new(af.origin.x, af.origin.y, af.size.width, af.size.height);
                let br = AxRect::new(bf.origin.x, bf.origin.y, bf.size.width, bf.size.height);
                let a_area = ar.intersection(icon_square).map_or(0.0, AxRect::area);
                let b_area = br.intersection(icon_square).map_or(0.0, AxRect::area);
                b_area
                    .partial_cmp(&a_area)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
        });
        let dock_win = dock_wins.first()?;
        // SAFETY: 读取 `frame` 只读属性。
        let dock_frame = unsafe { dock_win.frame() };
        let dock_local_bounds =
            AxRect::new(0.0, 0.0, dock_frame.size.width, dock_frame.size.height);
        let raw_local = AxRect::new(
            icon_square.x - dock_frame.origin.x,
            icon_square.y - dock_frame.origin.y,
            icon_square.width,
            icon_square.height,
        );
        let local_rect = raw_local.intersection(dock_local_bounds)?;
        if local_rect.width < 20.0 || local_rect.height < 20.0 {
            return None;
        }

        let target_px = (local_rect.width.max(local_rect.height) * 2.0)
            .round()
            .clamp(128.0, 256.0) as usize;

        // SAFETY: `SCStreamConfiguration::new` 与各 setter 均为公开 ScreenCaptureKit API。
        let cfg = unsafe { SCStreamConfiguration::new() };
        // SAFETY: 设置截屏配置项；`setIgnoreShadowsSingleWindow:` 仅在 `respondsToSelector:` 为真时调用。
        unsafe {
            cfg.setSourceRect(CGRect::new(
                CGPoint::new(local_rect.x, local_rect.y),
                CGSize::new(local_rect.width, local_rect.height),
            ));
            cfg.setWidth(target_px);
            cfg.setHeight(target_px);
            cfg.setScalesToFit(true);
            cfg.setShowsCursor(false);
            cfg.setCapturesAudio(false);
            if let Some(srgb) = kCGColorSpaceSRGB {
                cfg.setColorSpaceName(srgb);
            }
            let cfg_obj: &AnyObject = &*Retained::as_ptr(&cfg).cast::<AnyObject>();
            let has_ignore_shadow: Bool =
                msg_send![cfg_obj, respondsToSelector: sel!(setIgnoreShadowsSingleWindow:)];
            if has_ignore_shadow.as_bool() {
                cfg.setIgnoreShadowsSingleWindow(true);
            }
        }

        // SAFETY: 通过 `desktopIndependentWindow:` 创建单窗过滤器。
        let filter = unsafe {
            SCContentFilter::initWithDesktopIndependentWindow(SCContentFilter::alloc(), dock_win)
        };

        let (tx, rx) = mpsc::channel::<Option<OwnedCgImage>>();
        let block = block2::RcBlock::new(move |cg_img: *const c_void, error: *mut NSError| {
            let owned = if error.is_null() && !cg_img.is_null() {
                // SAFETY: 回调期间 `cg_img` 非空有效，`OwnedCgImage` 持有 +1 引用并在 Drop 自动 `CGImageRelease`。
                unsafe { OwnedCgImage::retain_from_raw(cg_img) }
            } else {
                None
            };
            let _ = tx.send(owned);
        });
        let filter_ptr: *const SCContentFilter = Retained::as_ptr(&filter);
        let cfg_ptr: *const SCStreamConfiguration = Retained::as_ptr(&cfg);
        let block_ptr: *const c_void = (&*block as *const block2::Block<_>).cast();
        // SAFETY: 已检查 `respondsToSelector:`，参数与 `SCScreenshotManager` 公开签名一致。
        unsafe {
            let _: () = msg_send![
                mgr_cls,
                captureImageWithFilter: filter_ptr.cast::<AnyObject>(),
                configuration: cfg_ptr.cast::<AnyObject>(),
                completionHandler: block_ptr
            ];
        }
        let owned = rx.recv_timeout(Duration::from_millis(1500)).ok()??;
        // SAFETY: `owned` 持有有效 +1 `CGImageRef`，离开本作用域时自动 `CGImageRelease`。
        unsafe { cg_image_to_premultiplied_rgba(owned.as_ptr()) }
    }

    unsafe fn cg_image_to_premultiplied_rgba(cg_img: *const c_void) -> Option<(Vec<u8>, u32, u32)> {
        if cg_img.is_null() {
            return None;
        }
        // SAFETY: `cg_img` 非空有效，查询图像像素宽高。
        let (w, h) = unsafe { (CGImageGetWidth(cg_img), CGImageGetHeight(cg_img)) };
        if w < 24 || h < 24 {
            return None;
        }
        // SAFETY: 优先创建 `kCGColorSpaceSRGB` 色彩空间（失败时回退 `DeviceRGB`），均按 Create Rule 返回 +1 引用并在下方成对释放。
        let space = unsafe {
            let srgb = kCGColorSpaceSRGB
                .map(|name| CGColorSpaceCreateWithName(name))
                .unwrap_or(std::ptr::null_mut());
            if !srgb.is_null() {
                srgb
            } else {
                CGColorSpaceCreateDeviceRGB()
            }
        };
        if space.is_null() {
            return None;
        }
        let mut pixels = vec![0u8; w * h * 4];
        let bitmap_info = 1u32 | (4u32 << 12);
        // SAFETY: `pixels` 容量严格匹配 `w * h * 4`。
        let ctx = unsafe {
            CGBitmapContextCreate(
                pixels.as_mut_ptr().cast::<c_void>(),
                w,
                h,
                8,
                w * 4,
                space,
                bitmap_info,
            )
        };
        if ctx.is_null() {
            // SAFETY: 成对释放。
            unsafe { CGColorSpaceRelease(space) };
            return None;
        }
        let rect = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(w as f64, h as f64));
        // SAFETY: `ctx` 与 `cg_img` 均有效。
        unsafe {
            CGContextDrawImage(ctx, rect, cg_img);
            CGContextRelease(ctx);
            CGColorSpaceRelease(space);
        }
        Some((pixels, w as u32, h as u32))
    }
}

#[cfg(target_os = "macos")]
pub use imp::{
    capture_dock_tile_premultiplied_rgba, get_shareable_windows, invalidate_shareable_content_cache,
};
#[cfg(all(test, target_os = "macos"))]
pub(crate) use imp::{
    verify_invalidate_nonblocking_during_xpc_fetch, verify_owned_cg_image_drop_and_lock_split,
};

#[cfg(not(target_os = "macos"))]
/// 非 macOS 平台上的空窗口查询桩。
pub fn get_shareable_windows(
    _on_screen_only: bool,
    _force_refresh: bool,
) -> Result<Vec<ScWindowInfo>, String> {
    Ok(Vec::new())
}

#[cfg(not(target_os = "macos"))]
/// 非 macOS 平台上的空缓存失效桩。
pub fn invalidate_shareable_content_cache() {}
