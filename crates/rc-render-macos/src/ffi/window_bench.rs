pub use super::display_link::{DisplayLinkPacer, DisplayLinkPhaseController, PacerDecision};
use super::*;
use objc2::MainThreadMarker;
use objc2::MainThreadOnly;
use objc2_app_kit::{NSBackingStoreType, NSView, NSWindow, NSWindowStyleMask};
use objc2_core_foundation::{CGPoint, CGRect};

/// 测试窗口 + 挂在其 `contentView` 上的 Metal layer。
///
/// 注意：`Retained<NSWindow>` 的 Drop（dealloc）按 AppKit 约定应在
/// 主线程——基准结束时应调用 [`BenchWindow::leak`] 故意泄漏（进程
/// 随即退出，由 OS 回收全部资源），不要让它自然 Drop。
pub struct BenchWindow {
    _window: Retained<NSWindow>,
    _view: Retained<NSView>,
    _layer: Retained<CAMetalLayer>,
}

impl BenchWindow {
    /// 借出 layer 裸指针（借用语义；交给
    /// [`MetalRenderer::from_raw_layer`](crate::MetalRenderer::from_raw_layer)
    /// retain 成强引用）。
    pub fn layer_ptr(&self) -> *mut c_void {
        Retained::as_ptr(&self._layer).cast_mut().cast::<c_void>()
    }

    /// 故意泄漏整个窗口（见类型文档：dealloc 留给进程退出）。
    pub fn leak(self) {
        std::mem::forget(self);
    }

    /// 设置窗口是否忽略鼠标事件（基准接收端小窗开启透传，避免拦截注入点击）。
    #[cfg(feature = "bench-metrics")]
    pub fn set_ignores_mouse_events(&self, ignores: bool) {
        self._window.setIgnoresMouseEvents(ignores);
    }

    /// 设置窗口是否接收 `MouseMoved` 事件（探针窗开启后用于 `B1/B2/B3` 本地监控）。
    #[cfg(feature = "bench-metrics")]
    pub fn set_accepts_mouse_moved(&self, accepts: bool) {
        self._window.setAcceptsMouseMovedEvents(accepts);
    }

    /// 设置窗口层级（用于盖住系统菜单栏时钟与确保小号接收窗不被探针窗遮挡）。
    #[cfg(feature = "bench-metrics")]
    pub fn set_level(&self, level: isize) {
        self._window.setLevel(level);
    }

    /// 将探针窗设为 key window 并置前显示。
    #[cfg(feature = "bench-metrics")]
    pub fn make_key_and_order_front(&self) {
        self._window.makeKeyAndOrderFront(None);
    }
}

/// 创建指定逻辑坐标与尺寸的无边框窗口，挂载 `CAMetalLayer`（`bench-metrics` 接收端呈现场用）。
#[cfg(feature = "bench-metrics")]
pub fn window_with_metal_layer_at(
    mtm: MainThreadMarker,
    origin: (f64, f64),
    size: (u32, u32),
) -> Result<BenchWindow, String> {
    let content_rect = CGRect::new(
        CGPoint::new(origin.0, origin.1),
        CGSize::new(size.0 as f64, size.1 as f64),
    );
    // SAFETY: 标准 NSWindow 初始化，mtm 保证位于主线程，参数均为值类型。
    let window = unsafe {
        NSWindow::initWithContentRect_styleMask_backing_defer(
            NSWindow::alloc(mtm),
            content_rect,
            NSWindowStyleMask::Borderless,
            NSBackingStoreType::Buffered,
            false,
        )
    };
    let view: Retained<NSView> = window
        .contentView()
        .ok_or_else(|| "window.contentView 为空".to_string())?;
    let layer = CAMetalLayer::layer();
    view.setWantsLayer(true);
    view.setLayer(Some(layer.as_ref()));
    window.orderFrontRegardless();
    Ok(BenchWindow {
        _window: window,
        _view: view,
        _layer: layer,
    })
}

/// 探针窗捕获到的鼠标事件类型（仅 `bench-metrics`）。
#[cfg(feature = "bench-metrics")]
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum BenchMouseKind {
    /// 光标移动。
    Moved,
    /// 左键按下。
    LeftDown,
    /// 左键按住拖拽。
    LeftDragged,
    /// 左键抬起。
    LeftUp,
    /// 滚轮滚动（行/像素增量，`delta_y` 来自 `scrollingDeltaY` 或 `deltaY`）。
    ScrollWheel {
        /// 垂直滚动增量（正值语义同 AppKit `scrollingDeltaY`）。
        delta_y: f64,
    },
}

/// 探针窗收到的鼠标事件快照（仅 `bench-metrics`）。
#[cfg(feature = "bench-metrics")]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BenchMouseEvent {
    /// 事件种类。
    pub kind: BenchMouseKind,
    /// 左上角逻辑 X 坐标（点）。
    pub x: f64,
    /// 左上角逻辑 Y 坐标（点）。
    pub y: f64,
    /// AppKit 系统连续点击计数（用于双击识别统计）。
    pub click_count: isize,
}

/// 本地/全局鼠标事件监听器守卫（仅 `bench-metrics`，`Drop` 时自动卸载）。
#[cfg(feature = "bench-metrics")]
pub struct MouseMonitorGuard {
    monitors: Vec<Retained<objc2::runtime::AnyObject>>,
}

#[cfg(feature = "bench-metrics")]
impl Drop for MouseMonitorGuard {
    fn drop(&mut self) {
        for m in &self.monitors {
            // SAFETY: 每个 `monitor` 均由 `NSEvent` addLocal/GlobalMonitor 返回且尚未卸载。
            unsafe { objc2_app_kit::NSEvent::removeMonitor(m) };
        }
    }
}

#[cfg(feature = "bench-metrics")]
fn dispatch_mouse_event(
    ev: &objc2_app_kit::NSEvent,
    screen_height: f64,
    on_event: &dyn Fn(BenchMouseEvent),
) {
    use objc2_app_kit::{NSEvent, NSEventType};
    let pt = NSEvent::mouseLocation();
    let x = pt.x.max(0.0);
    let y = (screen_height - pt.y).max(0.0);
    let ev_type = ev.r#type();
    let (kind, click_count) = if ev_type == NSEventType::LeftMouseDown {
        (BenchMouseKind::LeftDown, ev.clickCount())
    } else if ev_type == NSEventType::LeftMouseDragged {
        (BenchMouseKind::LeftDragged, ev.clickCount())
    } else if ev_type == NSEventType::LeftMouseUp {
        (BenchMouseKind::LeftUp, ev.clickCount())
    } else if ev_type == NSEventType::ScrollWheel {
        let dy = ev.scrollingDeltaY();
        let delta_y = if dy != 0.0 { dy } else { ev.deltaY() };
        (BenchMouseKind::ScrollWheel { delta_y }, 0)
    } else {
        (BenchMouseKind::Moved, 0)
    };
    on_event(BenchMouseEvent {
        kind,
        x,
        y,
        click_count,
    });
}

/// 安装鼠标监听（`MouseMoved | LeftMouseDown | LeftMouseDragged | LeftMouseUp | ScrollWheel` 并关闭合并），
/// 同时挂本地与全局监视器防止窗口失焦或底层窗抢命中时丢事件。
#[cfg(feature = "bench-metrics")]
pub fn install_local_mouse_monitor(
    _mtm: MainThreadMarker,
    screen_height: f64,
    on_event: std::sync::Arc<dyn Fn(BenchMouseEvent) + Send + Sync>,
) -> Option<MouseMonitorGuard> {
    use objc2::runtime::AnyObject;
    use objc2_app_kit::{NSEvent, NSEventMask};

    NSEvent::setMouseCoalescingEnabled(false);

    let mask = NSEventMask::MouseMoved
        | NSEventMask::LeftMouseDown
        | NSEventMask::LeftMouseDragged
        | NSEventMask::LeftMouseUp
        | NSEventMask::ScrollWheel;
    let on_local = std::sync::Arc::clone(&on_event);
    let local_block: RcBlock<dyn Fn(NonNull<NSEvent>) -> *mut NSEvent> =
        RcBlock::new(move |ev_ptr: NonNull<NSEvent>| -> *mut NSEvent {
            // SAFETY: AppKit 保证回调期间 `ev_ptr` 指向有效 NSEvent 对象。
            let ev = unsafe { ev_ptr.as_ref() };
            dispatch_mouse_event(ev, screen_height, on_local.as_ref());
            ev_ptr.as_ptr()
        });
    // SAFETY: `mask` 合法、`local_block` 为有效 RcBlock 且返回值原样透传 `NSEvent` 指针。
    let local_mon: Option<Retained<AnyObject>> =
        unsafe { NSEvent::addLocalMonitorForEventsMatchingMask_handler(mask, &local_block) };

    let global_block: RcBlock<dyn Fn(NonNull<NSEvent>)> =
        RcBlock::new(move |ev_ptr: NonNull<NSEvent>| {
            // SAFETY: AppKit 保证回调期间 `ev_ptr` 指向有效 NSEvent 对象。
            let ev = unsafe { ev_ptr.as_ref() };
            dispatch_mouse_event(ev, screen_height, on_event.as_ref());
        });
    let global_mon: Option<Retained<AnyObject>> =
        NSEvent::addGlobalMonitorForEventsMatchingMask_handler(mask, &global_block);

    let mut monitors = Vec::with_capacity(2);
    if let Some(m) = local_mon {
        monitors.push(m);
    }
    if let Some(m) = global_mon {
        monitors.push(m);
    }
    if monitors.is_empty() {
        None
    } else {
        Some(MouseMonitorGuard { monitors })
    }
}

/// 探针窗捕获到的键盘事件类型（仅 `bench-metrics`）。
#[cfg(feature = "bench-metrics")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BenchKeyKind {
    /// 普通按键按下。
    KeyDown,
    /// 普通按键抬起。
    KeyUp,
    /// 修饰键状态变化（Shift/Ctrl/Option/Command）。
    FlagsChanged,
}

/// 探针窗捕获到的键盘事件快照（仅 `bench-metrics`）。
#[cfg(feature = "bench-metrics")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BenchKeyEvent {
    /// 事件种类。
    pub kind: BenchKeyKind,
    /// macOS 虚拟键码（`NSEvent::keyCode()`）。
    pub keycode: u16,
    /// 当前修饰键掩码：bit0=Shift, bit1=Control, bit2=Option, bit3=Command。
    pub mod_bits: u8,
}

#[cfg(feature = "bench-metrics")]
fn parse_bench_key_event(ev: &objc2_app_kit::NSEvent) -> Option<BenchKeyEvent> {
    use objc2_app_kit::{NSEventModifierFlags, NSEventType};
    let t = ev.r#type();
    let kind = if t == NSEventType::KeyDown {
        BenchKeyKind::KeyDown
    } else if t == NSEventType::KeyUp {
        BenchKeyKind::KeyUp
    } else if t == NSEventType::FlagsChanged {
        BenchKeyKind::FlagsChanged
    } else {
        return None;
    };
    let flags = ev.modifierFlags();
    let mut mod_bits = 0u8;
    if flags.contains(NSEventModifierFlags::Shift) {
        mod_bits |= 1 << 0;
    }
    if flags.contains(NSEventModifierFlags::Control) {
        mod_bits |= 1 << 1;
    }
    if flags.contains(NSEventModifierFlags::Option) {
        mod_bits |= 1 << 2;
    }
    if flags.contains(NSEventModifierFlags::Command) {
        mod_bits |= 1 << 3;
    }
    Some(BenchKeyEvent {
        kind,
        keycode: ev.keyCode(),
        mod_bits,
    })
}

/// 安装键盘事件监视器（`KeyDown | KeyUp | FlagsChanged`），本地监视器吞掉 `KeyDown`/`KeyUp` 防提示音，
/// 同时挂全局监视器避免窗口切焦瞬态漏帧。
#[cfg(feature = "bench-metrics")]
pub fn install_keyboard_monitor(
    _mtm: MainThreadMarker,
    on_key: std::sync::Arc<dyn Fn(BenchKeyEvent) + Send + Sync>,
) -> Option<MouseMonitorGuard> {
    use objc2::runtime::AnyObject;
    use objc2_app_kit::{NSEvent, NSEventMask};

    let mask = NSEventMask::KeyDown | NSEventMask::KeyUp | NSEventMask::FlagsChanged;
    let on_local = std::sync::Arc::clone(&on_key);
    let local_block: RcBlock<dyn Fn(NonNull<NSEvent>) -> *mut NSEvent> =
        RcBlock::new(move |ev_ptr: NonNull<NSEvent>| -> *mut NSEvent {
            // SAFETY: AppKit 保证回调期间 `ev_ptr` 指向有效 NSEvent 对象。
            let ev = unsafe { ev_ptr.as_ref() };
            if let Some(kev) = parse_bench_key_event(ev) {
                on_local(kev);
                if kev.kind != BenchKeyKind::FlagsChanged {
                    return std::ptr::null_mut();
                }
            }
            ev_ptr.as_ptr()
        });
    // SAFETY: `mask` 合法、`local_block` 为有效 RcBlock，吞键时返回 NULL 属 AppKit 文档约定。
    let local_mon: Option<Retained<AnyObject>> =
        unsafe { NSEvent::addLocalMonitorForEventsMatchingMask_handler(mask, &local_block) };

    let global_block: RcBlock<dyn Fn(NonNull<NSEvent>)> =
        RcBlock::new(move |ev_ptr: NonNull<NSEvent>| {
            // SAFETY: AppKit 保证回调期间 `ev_ptr` 指向有效 NSEvent 对象。
            let ev = unsafe { ev_ptr.as_ref() };
            if let Some(kev) = parse_bench_key_event(ev) {
                on_key(kev);
            }
        });
    let global_mon: Option<Retained<AnyObject>> =
        NSEvent::addGlobalMonitorForEventsMatchingMask_handler(mask, &global_block);

    let mut monitors = Vec::with_capacity(2);
    if let Some(m) = local_mon {
        monitors.push(m);
    }
    if let Some(m) = global_mon {
        monitors.push(m);
    }
    if monitors.is_empty() {
        None
    } else {
        Some(MouseMonitorGuard { monitors })
    }
}

/// 创建铺满主屏的无边框窗口（隐私幕布，`tests/curtain.rs` 用）。
///
/// 与 [`window_with_metal_layer`] 的差别只有 contentRect：取
/// `NSScreen.mainScreen().frame()`（逻辑点；Retina 物理像素由窗口
/// 服务器按 contentsScale 处理，幕布只关心覆盖与逐帧变化）。
/// 返回窗口句柄 + 主屏尺寸（点）——渲染器 `cfg.size` 用它，
/// layer 的 drawableSize 由 `GpuContext::init` 按 cfg 设置。
pub fn fullscreen_window_with_metal_layer(
    mtm: MainThreadMarker,
) -> Result<(BenchWindow, (u32, u32)), String> {
    use objc2_app_kit::NSScreen;
    let screen = NSScreen::mainScreen(mtm).ok_or_else(|| "mainScreen 为空".to_string())?;
    // frame 是安全属性 getter，返回值类型（CGRect）拷贝走。
    let rect = screen.frame();
    // SAFETY: 标准 NSWindow 全屏初始化，mtm 保证位于主线程，参数均为值类型。
    let window = unsafe {
        NSWindow::initWithContentRect_styleMask_backing_defer(
            NSWindow::alloc(mtm),
            rect,
            NSWindowStyleMask::Borderless,
            NSBackingStoreType::Buffered,
            false,
        )
    };
    let view: Retained<NSView> = window
        .contentView()
        .ok_or_else(|| "window.contentView 为空".to_string())?;
    let layer = CAMetalLayer::layer();
    // 与 window_with_metal_layer 同构：wantsLayer + setLayer 安全方法。
    view.setWantsLayer(true);
    view.setLayer(Some(layer.as_ref()));
    window.orderFrontRegardless();
    let size = (rect.size.width as u32, rect.size.height as u32);
    Ok((
        BenchWindow {
            _window: window,
            _view: view,
            _layer: layer,
        },
        size,
    ))
}

/// 创建真实（无边框）窗口，把新建的 `CAMetalLayer` 挂到其
/// `contentView` 上并立即显示（`orderFrontRegardless`，不要求进程
/// 激活）。返回窗口句柄 + layer 裸指针。
///
/// 需要窗口服务器（GUI 会话）。`mtm` 必须来自主线程（NSWindow 是
/// MainThreadOnly 类型——AppKit 契约，绑定层用 MainThreadMarker 编码）。
pub fn window_with_metal_layer(
    mtm: MainThreadMarker,
    size: (u32, u32),
) -> Result<BenchWindow, String> {
    let content_rect = CGRect::new(
        CGPoint::new(64.0, 64.0),
        CGSize::new(size.0 as f64, size.1 as f64),
    );
    // SAFETY: 标准 NSWindow 初始化：对 alloc 出的实例做首次 init，
    // 参数全是值类型（无别名 / 所有权陷阱），返回 +1 强引用；
    // Borderless + Buffered + 不延迟创建是窗口基准的常规组合。
    // mtm 保证本调用发生在主线程（AppKit 的 MainThreadOnly 契约）。
    let window = unsafe {
        NSWindow::initWithContentRect_styleMask_backing_defer(
            NSWindow::alloc(mtm),
            content_rect,
            NSWindowStyleMask::Borderless,
            NSBackingStoreType::Buffered,
            false,
        )
    };
    let view: Retained<NSView> = window
        .contentView()
        .ok_or_else(|| "window.contentView 为空".to_string())?;
    let layer = CAMetalLayer::layer();
    // wantsLayer + setLayer 是绑定层安全方法（属性赋值；setLayer 内部
    // retain，view 持有 layer）。CAMetalLayer isa CALayer，as_ref 上转。
    view.setWantsLayer(true);
    view.setLayer(Some(layer.as_ref()));
    // orderFrontRegardless 是绑定层安全方法：不等激活直接显示。
    window.orderFrontRegardless();
    Ok(BenchWindow {
        _window: window,
        _view: view,
        _layer: layer,
    })
}

/// 基准用的 NV12（'420v'）帧源：Metal 兼容 CVPixelBuffer 的持有者。
///
/// VideoToolbox / SCK 的真实输出格式；`ptr()` 借出裸指针塞进
/// [`FrameTexture::CVPixelBuffer`](rc_capture::FrameTexture::CVPixelBuffer)
/// （present 期间由渲染器 +1 retain；本持有者必须活过最后一次 present）。
pub struct BenchFrameSource {
    _buf: CFRetained<CVPixelBuffer>,
    width: u32,
    height: u32,
    /// UV 平面是否已初始化（IOSurface 内容不确定，不能靠读值判定）。
    uv_init: std::cell::Cell<bool>,
}

impl BenchFrameSource {
    /// 创建 w×h 的 '420v' 双平面缓冲（内容未初始化——吞吐基准不校验像素）。
    pub fn nv12(w: u32, h: u32) -> Result<Self, String> {
        use objc2_core_foundation::{
            kCFTypeDictionaryKeyCallBacks, kCFTypeDictionaryValueCallBacks, CFBoolean, CFDictionary,
        };
        use objc2_core_video::CVPixelBufferCreate;

        // Metal 兼容属性（IOSurface 后备；无属性创建的缓冲
        // CVMetalTextureCacheCreateTextureFromImage 会返回 -6660）。
        // SAFETY: 只对 extern static 做一次读取（SDK 常量）。
        let io_key = unsafe { objc2_core_video::kCVPixelBufferIOSurfacePropertiesKey };
        // SAFETY: 同上。
        let metal_key = unsafe { objc2_core_video::kCVPixelBufferMetalCompatibilityKey };
        let empty_keys: [*const c_void; 0] = [];
        let empty_values: [*const c_void; 0] = [];
        // SAFETY: 空数组、num_values=0、回调为 SDK 常量。
        let io_props = unsafe {
            CFDictionary::new(
                None,
                empty_keys.as_ptr() as *mut *const c_void,
                empty_values.as_ptr() as *mut *const c_void,
                0,
                &kCFTypeDictionaryKeyCallBacks,
                &kCFTypeDictionaryValueCallBacks,
            )
        }
        .ok_or_else(|| "创建 IOSurface 属性字典失败".to_string())?;
        let metal_true = CFBoolean::new(true);
        let keys: [*const c_void; 2] = [
            io_key as *const _ as *const c_void,
            metal_key as *const _ as *const c_void,
        ];
        let values: [*const c_void; 2] = [
            CFRetained::as_ptr(&io_props)
                .as_ptr()
                .cast_const()
                .cast::<c_void>(),
            metal_true as *const CFBoolean as *const c_void,
        ];
        // SAFETY: keys/values 指向栈上数组的 2 个合法指针，调用期间存活；
        // key 为 SDK 常量、value 为不可变单例 / 字典，CF 回调正确。
        let attrs = unsafe {
            CFDictionary::new(
                None,
                keys.as_ptr() as *mut *const c_void,
                values.as_ptr() as *mut *const c_void,
                2,
                &kCFTypeDictionaryKeyCallBacks,
                &kCFTypeDictionaryValueCallBacks,
            )
        }
        .ok_or_else(|| "创建 Metal 兼容属性字典失败".to_string())?;

        let mut out: *mut CVPixelBuffer = std::ptr::null_mut();
        // SAFETY: out 是本栈上的合法出参指针；attrs 在调用期间存活。
        let rv = unsafe {
            CVPixelBufferCreate(
                None,
                w as usize,
                h as usize,
                kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
                Some(&attrs),
                NonNull::from(&mut out),
            )
        };
        if rv != kCVReturnSuccess {
            return Err(format!("CVPixelBufferCreate(420v) 失败: CVReturn={rv}"));
        }
        // SAFETY: rv == Success 时 out 指向 +1 的新缓冲。
        let buf = unsafe {
            CFRetained::from_raw(NonNull::new(out).ok_or_else(|| "出参为空".to_string())?)
        };
        Ok(BenchFrameSource {
            _buf: buf,
            width: w,
            height: h,
            uv_init: std::cell::Cell::new(false),
        })
    }

    /// 借出缓冲裸指针（塞进 `FrameTexture::CVPixelBuffer`；借用语义）。
    pub fn ptr(&self) -> *mut c_void {
        CFRetained::as_ptr(&self._buf).as_ptr().cast()
    }

    /// 帧尺寸 `(width, height)`。
    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// 幕布测试图案：纯黑底 + 移动灰块 + 帧计数闪烁块（低熵，Y 平面）。
    ///
    /// M1 Gate 真机终验的内容源（`tests/curtain.rs`）：每帧都有真实
    /// 像素变化（SCK 依赖 damage 才回调），但熵极低 → 小 NAL，编码段
    /// 测的是管线而不是内容码率。首帧顺带把 UV 平面初始化为中性 128
    /// （`CVPixelBufferCreate` 不清零）。
    pub fn paint_test_pattern(&self, frame: u64) -> Result<(), String> {
        self.with_locked_planes(|y_base, y_stride, w, h, uv_base, uv_stride, first| {
            // Y 平面：黑底（video range 16）。整帧重涂（≤2MB memset），
            // 保证上一帧的灰块痕迹不留。
            for row in 0..h {
                // SAFETY: `y_base` 来自已锁定的平面 0，`row < h` 且 `w <= y_stride`。
                unsafe { std::ptr::write_bytes(y_base.add(row * y_stride), 16, w) };
            }
            // 移动灰块 64×64（Y=180），轨迹互质不重复。
            let bw = 64usize;
            let bh = 64usize;
            let x = (frame as usize * 13) % (w - bw);
            let y = (frame as usize * 7) % (h - bh);
            for row in 0..bh {
                // SAFETY: `x + bw <= w <= y_stride` 且 `y + row < h`。
                unsafe { std::ptr::write_bytes(y_base.add((y + row) * y_stride + x), 180, bw) };
            }
            // 帧计数块 16×16：灰度随帧号变（保证每帧 damage，与灰块位置无关）。
            let cval: u8 = 60 + (frame % 128) as u8;
            for row in 0..16usize {
                // SAFETY: `8 + 16 <= w <= y_stride` 且 `row + 8 < h`。
                unsafe { std::ptr::write_bytes(y_base.add((row + 8) * y_stride + 8), cval, 16) };
            }
            if first {
                // UV 平面（w/2 × h/2 交错）：中性色度 128，一次性。
                for row in 0..(h / 2) {
                    // SAFETY: `uv_base` 来自已锁定的平面 1，`row < h/2` 且 `w <= uv_stride`。
                    unsafe { std::ptr::write_bytes(uv_base.add(row * uv_stride), 128, w) };
                }
            }
        })
    }

    /// 纯黑静止（静态画面 gate：零像素变化）。
    pub fn paint_black(&self) -> Result<(), String> {
        self.with_locked_planes(|y_base, y_stride, w, h, uv_base, uv_stride, first| {
            for row in 0..h {
                // SAFETY: `y_base` 来自已锁定的 NV12 平面 0，`row < h` 且 `w <= y_stride`。
                unsafe { std::ptr::write_bytes(y_base.add(row * y_stride), 16, w) };
            }
            if first {
                for row in 0..(h / 2) {
                    // SAFETY: `uv_base` 来自已锁定的 NV12 平面 1，`row < h/2` 且 `w <= uv_stride`。
                    unsafe { std::ptr::write_bytes(uv_base.add(row * uv_stride), 128, w) };
                }
            }
        })
    }

    /// 基准探针帧绘制：黑底 + 左上角 Y 平面条码 + 可选高亮光标块 + 可选运动灰块 + 可选刺激横带（仅 `bench-metrics`）。
    #[cfg(feature = "bench-metrics")]
    pub fn paint_bench_frame(
        &self,
        barcode_y: &[u8],
        barcode_w: usize,
        barcode_h: usize,
        cursor: Option<(u32, u32)>,
        anim_frame: Option<u64>,
        extra_band: Option<(u32, u8)>,
    ) -> Result<(), String> {
        if barcode_y.len() < barcode_w * barcode_h {
            return Err("barcode_y 缓冲长度不足".to_string());
        }
        self.with_locked_planes(|y_base, y_stride, w, h, uv_base, uv_stride, first| {
            for row in 0..h {
                // SAFETY: `y_base` 来自已锁定的平面 0，`row < h` 且 `w <= y_stride`。
                unsafe { std::ptr::write_bytes(y_base.add(row * y_stride), 16, w) };
            }
            if let Some((band_y, luma)) = extra_band {
                let bw = 200usize.min(w);
                let bh = 24usize.min(h);
                if w >= bw && h >= bh {
                    let min_y =
                        (crate::barcode::BARCODE_OFFSET_Y + crate::barcode::BARCODE_HEIGHT + 16)
                            .min(h - bh);
                    let y0 = (band_y as usize).clamp(min_y, h - bh);
                    let x0 = (w - bw) / 2;
                    for row in 0..bh {
                        // SAFETY: `x0 + bw <= w <= y_stride` 且 `y0 + row < h`。
                        unsafe {
                            std::ptr::write_bytes(y_base.add((y0 + row) * y_stride + x0), luma, bw)
                        };
                    }
                }
            }
            if let Some(frame) = anim_frame {
                let bw = 64usize.min(w);
                let bh = 64usize.min(h);
                if w > bw && h > bh {
                    let x = (frame as usize * 13) % (w - bw);
                    let y = (frame as usize * 7) % (h - bh);
                    for row in 0..bh {
                        // SAFETY: `x + bw <= w <= y_stride` 且 `y + row < h`。
                        unsafe {
                            std::ptr::write_bytes(y_base.add((y + row) * y_stride + x), 180, bw)
                        };
                    }
                }
            }
            if let Some((cx, cy)) = cursor {
                let bw = 32usize.min(w);
                let bh = 32usize.min(h);
                let x0 = (cx as usize)
                    .saturating_sub(bw / 2)
                    .min(w.saturating_sub(bw));
                let y0 = (cy as usize)
                    .saturating_sub(bh / 2)
                    .min(h.saturating_sub(bh));
                for row in 0..bh {
                    // SAFETY: `x0 + bw <= w <= y_stride` 且 `y0 + row < h`。
                    unsafe {
                        std::ptr::write_bytes(y_base.add((y0 + row) * y_stride + x0), 210, bw)
                    };
                }
            }
            let off_x = crate::barcode::BARCODE_OFFSET_X.min(w.saturating_sub(1));
            let off_y = crate::barcode::BARCODE_OFFSET_Y.min(h.saturating_sub(1));
            let copy_w = barcode_w.min(w.saturating_sub(off_x));
            let copy_h = barcode_h.min(h.saturating_sub(off_y));
            for row in 0..copy_h {
                let src = &barcode_y[row * barcode_w..row * barcode_w + copy_w];
                // SAFETY: `off_y + row < h` 且 `off_x + copy_w <= w <= y_stride`，目标已锁定。
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        src.as_ptr(),
                        y_base.add((off_y + row) * y_stride + off_x),
                        copy_w,
                    )
                };
            }
            if first {
                for row in 0..(h / 2) {
                    // SAFETY: `uv_base` 来自已锁定的平面 1，`row < h/2` 且 `w <= uv_stride`。
                    unsafe { std::ptr::write_bytes(uv_base.add(row * uv_stride), 128, w) };
                }
            }
        })
    }

    /// 锁双平面 → 回调（基址/步长/尺寸）→ 解锁。回调内不做除指针写外
    /// 的任何 FFI；`first` 表示本缓冲首次写入（UV 初始化判定）。
    fn with_locked_planes(
        &self,
        f: impl FnOnce(*mut u8, usize, usize, usize, *mut u8, usize, bool),
    ) -> Result<(), String> {
        use objc2_core_video::{
            CVPixelBufferGetBaseAddressOfPlane, CVPixelBufferGetBytesPerRowOfPlane,
            CVPixelBufferGetHeightOfPlane, CVPixelBufferGetWidthOfPlane,
            CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress,
        };
        let buf = &self._buf;
        // SAFETY: buf 是本源持有的合法 CVPixelBuffer；lock/unlock 配对，
        // flags=empty（读写锁）；plane 0/1 是 '420v' 双平面布局的合法下标。
        let rv = unsafe { CVPixelBufferLockBaseAddress(buf, CVPixelBufferLockFlags::empty()) };
        if rv != kCVReturnSuccess {
            return Err(format!("CVPixelBufferLockBaseAddress 失败: CVReturn={rv}"));
        }
        // 这些 getter 在绑定层是安全函数（同步只读）。
        let y_base = CVPixelBufferGetBaseAddressOfPlane(buf, 0) as *mut u8;
        let uv_base = CVPixelBufferGetBaseAddressOfPlane(buf, 1) as *mut u8;
        let y_stride = CVPixelBufferGetBytesPerRowOfPlane(buf, 0);
        let uv_stride = CVPixelBufferGetBytesPerRowOfPlane(buf, 1);
        let w = CVPixelBufferGetWidthOfPlane(buf, 0);
        let h = CVPixelBufferGetHeightOfPlane(buf, 0);
        if y_base.is_null() || uv_base.is_null() {
            // SAFETY: 与上面的 lock 配对。
            unsafe { CVPixelBufferUnlockBaseAddress(buf, CVPixelBufferLockFlags::empty()) };
            return Err("CVPixelBuffer 平面基址为空".to_string());
        }
        // 首帧判定用显式标志（IOSurface 初始内容不确定，不能读值猜）。
        let first = !self.uv_init.get();
        f(y_base, y_stride, w, h, uv_base, uv_stride, first);
        if first {
            self.uv_init.set(true);
        }
        // SAFETY: 与 lock 配对，写完再解锁。
        unsafe { CVPixelBufferUnlockBaseAddress(buf, CVPixelBufferLockFlags::empty()) };
        Ok(())
    }
}
