//! 原生代理窗口几何状态机、拖拽吸附、弹窗定位及 macOS `NSWindow` 生命周期编排。
//!
//! 设计参考自 MIT 协议项目 OpenUU (`ProxyWindowController.swift`, `Copyright (c) 2026 onekb`)：
//! - 拖拽 Resize `75ms` 节流 + 松手 `700ms` 防回弹保护 + `280ms` 左上角锚定比例吸附（差 `> 0.015` 且非 1:1 匹配）；
//! - 子弹窗/菜单 CG（左上原点）→ AppKit（左下原点）坐标换算 + `visibleFrame` `6pt` 屏内钳位；
//! - 普通弹窗 `.floating` (level 3)，二级悬停预览窗 (`is_overlay_preview`) `.popUpMenu` (level 101) + `ignoresMouseEvents = true`；
//! - 父窗移动联动所有子弹窗、父窗关闭级联销毁所有子弹窗并立即 `Drop` 每窗独立 `VtDecoder` + `MetalRenderer`。

use rc_client_core::display_ctrl::WindowKind;

pub use crate::ime_view::Rect2D;

/// 拖拽 Live Resize 向远端发送 `WindowResizeReq` 的节流间隔（毫秒）。
pub const LIVE_RESIZE_THROTTLE_MS: u64 = 75;

/// 拖拽松手后忽略远端旧帧尺寸回弹的保护窗口（毫秒）。
pub const POST_RESIZE_PROTECT_MS: u64 = 700;

/// 拖拽松手后等待远端回新尺寸、再决定是否比例吸附的延迟（毫秒）。
pub const ASPECT_SNAP_DELAY_MS: u64 = 280;

/// 本地窗口与远端逻辑尺寸在宽/高均不超过此容差（点）时视为 1:1 匹配，无需比例吸附。
pub const ASPECT_SNAP_TOLERANCE_PT: f64 = 6.0;

/// 宽高比差异超过此阈值（`0.015`）才触发左上角锚定比例吸附。
pub const ASPECT_SNAP_RATIO_THRESHOLD: f64 = 0.015;

/// 子弹窗/菜单相对屏幕 `visibleFrame` 四周保留的最小安全边距（点）。
pub const POPOVER_SCREEN_MARGIN_PT: f64 = 6.0;

/// 窗口视觉层级语义分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowLevelKind {
    /// 普通应用主窗/次级窗（`NSNormalWindowLevel = 0`，`ignoresMouseEvents = false`）。
    Normal,
    /// 浮动弹窗/右键菜单/模态 Sheet（`NSFloatingWindowLevel = 3`，`hidesOnDeactivate = true`）。
    FloatingPopover,
    /// 二级悬停覆盖预览窗（`NSPopUpMenuWindowLevel = 101`，`ignoresMouseEvents = true`）。
    OverlayPreview,
}

impl WindowLevelKind {
    /// 从窗口类型与二级悬停标记推导层级分类。
    #[must_use]
    pub const fn from_spec(kind: WindowKind, is_overlay_preview: bool) -> Self {
        let is_floating = matches!(
            kind,
            WindowKind::Popover | WindowKind::Menu | WindowKind::Sheet
        ) || is_overlay_preview;
        if !is_floating {
            Self::Normal
        } else if is_overlay_preview {
            Self::OverlayPreview
        } else {
            Self::FloatingPopover
        }
    }

    /// 对应的 macOS AppKit `NSWindowLevel` 整数值。
    #[must_use]
    pub const fn macos_window_level(self) -> isize {
        match self {
            Self::Normal => 0,
            Self::FloatingPopover => 3,
            Self::OverlayPreview => 101,
        }
    }

    /// 是否应设置 `ignoresMouseEvents = true`。
    #[must_use]
    pub const fn ignores_mouse_events(self) -> bool {
        matches!(self, Self::OverlayPreview)
    }

    /// 是否应设置 `hidesOnDeactivate = true`。
    #[must_use]
    pub const fn hides_on_deactivate(self) -> bool {
        !matches!(self, Self::Normal)
    }
}

/// 单窗拖拽 Resize 节流、防回弹保护与比例吸附状态机（纯 Rust，可离线确定性单测）。
#[derive(Debug, Clone, Default)]
pub struct ResizeGuardState {
    is_live_resizing: bool,
    last_resize_sent_ms: Option<u64>,
    last_resize_ended_ms: Option<u64>,
    remote_logical_size: (f64, f64),
}

impl ResizeGuardState {
    /// 新建状态机（给定初始远端逻辑尺寸）。
    #[must_use]
    pub const fn new(remote_w: f64, remote_h: f64) -> Self {
        Self {
            is_live_resizing: false,
            last_resize_sent_ms: None,
            last_resize_ended_ms: None,
            remote_logical_size: (remote_w, remote_h),
        }
    }

    /// 开始拖拽调整尺寸。
    pub fn on_start_live_resize(&mut self) {
        self.is_live_resizing = true;
    }

    /// 拖拽过程中判定当前时刻是否允许发送 `WindowResizeReq`（`75ms` 节流）。
    pub fn should_send_live_resize(&mut self, now_ms: u64) -> bool {
        if !self.is_live_resizing {
            return false;
        }
        if let Some(prev) = self.last_resize_sent_ms {
            if now_ms.saturating_sub(prev) < LIVE_RESIZE_THROTTLE_MS {
                return false;
            }
        }
        self.last_resize_sent_ms = Some(now_ms);
        true
    }

    /// 结束拖拽调整尺寸并开启 `700ms` 防回弹保护期。
    pub fn on_end_live_resize(&mut self, now_ms: u64) {
        self.is_live_resizing = false;
        self.last_resize_ended_ms = Some(now_ms);
    }

    /// 更新远端最新逻辑尺寸。
    pub fn set_remote_logical_size(&mut self, width: f64, height: f64) {
        self.remote_logical_size = (width.max(50.0), height.max(50.0));
    }

    /// 获取当前记录的远端逻辑尺寸。
    #[must_use]
    pub const fn remote_logical_size(&self) -> (f64, f64) {
        self.remote_logical_size
    }

    /// 判断当前是否处于拖拽中或松手后 `700ms` 防回弹保护期内。
    #[must_use]
    pub fn is_protected_from_remote_rebound(&self, now_ms: u64) -> bool {
        if self.is_live_resizing {
            return true;
        }
        self.last_resize_ended_ms
            .is_some_and(|ended| now_ms.saturating_sub(ended) < POST_RESIZE_PROTECT_MS)
    }

    /// 计算拖拽松手 `280ms` 后是否需要左上角锚定比例吸附。
    ///
    /// - 若正在拖拽或远端尺寸无效：返回 `None`；
    /// - 若宽高均已在 `6pt` 内匹配远端尺寸：返回 `None`（1:1 清晰显示）；
    /// - 若 `|local_aspect - remote_aspect| <= 0.015`：返回 `None`；
    /// - 否则保持宽度（高度超出屏幕可见高度 `-20pt` 时反推宽度）并严格锚定窗口左上角 `(minX, maxY)`。
    #[must_use]
    pub fn compute_aspect_snap_frame(
        &self,
        current_frame: Rect2D,
        visible_screen: Option<Rect2D>,
    ) -> Option<Rect2D> {
        if self.is_live_resizing {
            return None;
        }
        let (rw, rh) = self.remote_logical_size;
        if rw <= 10.0 || rh <= 10.0 || current_frame.width <= 1.0 || current_frame.height <= 1.0 {
            return None;
        }
        if (current_frame.width - rw).abs() <= ASPECT_SNAP_TOLERANCE_PT
            && (current_frame.height - rh).abs() <= ASPECT_SNAP_TOLERANCE_PT
        {
            return None;
        }
        let remote_aspect = rw / rh;
        let local_aspect = current_frame.width / current_frame.height.max(1.0);
        if (local_aspect - remote_aspect).abs() <= ASPECT_SNAP_RATIO_THRESHOLD {
            return None;
        }
        let mut fitted_w = current_frame.width;
        let mut fitted_h = (fitted_w / remote_aspect).round();
        if let Some(vf) = visible_screen {
            let max_h = (vf.height - 20.0).max(200.0);
            if fitted_h > max_h {
                fitted_h = max_h;
                fitted_w = (fitted_h * remote_aspect).round();
            }
        }
        let top_y = current_frame.max_y();
        Some(Rect2D::new(
            current_frame.x,
            top_y - fitted_h,
            fitted_w,
            fitted_h,
        ))
    }
}

/// 将相对父窗左上角的 CG 逻辑偏移 `(rel_x, rel_y)` 换算为 AppKit 左下角坐标系矩形，
/// 并在 `visible_screen` 内保留 `6pt` 安全边距进行钳位。
#[must_use]
pub fn compute_popover_frame(
    parent_frame: Rect2D,
    rel_x: f64,
    rel_y: f64,
    size: (f64, f64),
    visible_screen: Option<Rect2D>,
) -> Rect2D {
    let target_w = size.0.max(50.0);
    let target_h = size.1.max(50.0);
    let raw_x = parent_frame.x + rel_x;
    let raw_y = parent_frame.max_y() - rel_y - target_h;
    let Some(vf) = visible_screen else {
        return Rect2D::new(raw_x, raw_y, target_w, target_h);
    };
    let margin = POPOVER_SCREEN_MARGIN_PT;
    let w = target_w.min((vf.width - margin * 2.0).max(50.0));
    let h = target_h.min((vf.height - margin * 2.0).max(50.0));
    let min_x = vf.x + margin;
    let max_x = (vf.max_x() - w - margin).max(min_x);
    let min_y = vf.y + margin;
    let max_y = (vf.max_y() - h - margin).max(min_y);
    let cx = raw_x.clamp(min_x, max_x);
    let cy = raw_y.clamp(min_y, max_y);
    Rect2D::new(cx, cy, w, h)
}

// ─────────────────────────────────────────────────────────────────────────────
// macOS 原生 `NSApplication(.regular)` + `NSWindow` + `WindowVideoPipeline` 运行时
// ─────────────────────────────────────────────────────────────────────────────

/// 从后台线程（如 `kqueue` 父进程退出看门狗或 UDS EOF）安全请求停止代理 `NSApplication` 主循环。
///
/// 使用 `stop(None)` + 投递空 `ApplicationDefined` 事件正常退出 `app.run()`（而非 `terminate(None)` 直接 `exit(0)`），
/// 确保 `app.run()` 之后的释键、停 GPU 管线与槽位目录清理完整执行。
pub fn request_proxy_app_terminate() {
    #[cfg(target_os = "macos")]
    {
        use block2::RcBlock;
        use objc2::rc::Retained;
        use objc2::runtime::AnyObject;
        use objc2::{class, msg_send, MainThreadMarker};
        use objc2_app_kit::{NSApplication, NSEvent, NSEventModifierFlags, NSEventType};
        use objc2_core_foundation::CGPoint;
        use objc2_foundation::NSOperationQueue;

        let block = RcBlock::new(|| {
            if let Some(mtm) = MainThreadMarker::new() {
                let app = NSApplication::sharedApplication(mtm);
                app.stop(None);
                // 投递一条空系统事件立即唤醒正在阻塞的 RunLoop，使 `app.run()` 立刻返回。
                // SAFETY: 位于主线程，向 AppKit 标准工厂方法传入空 `ApplicationDefined` 事件参数。
                let wake: Option<Retained<NSEvent>> = unsafe {
                    msg_send![
                        class!(NSEvent),
                        otherEventWithType: NSEventType::ApplicationDefined,
                        location: CGPoint::new(0.0, 0.0),
                        modifierFlags: NSEventModifierFlags::empty(),
                        timestamp: 0.0f64,
                        windowNumber: 0isize,
                        context: std::ptr::null::<AnyObject>(),
                        subtype: 0i16,
                        data1: 0isize,
                        data2: 0isize,
                    ]
                };
                if let Some(ev) = wake {
                    app.postEvent_atStart(&ev, true);
                }
            }
        });
        let main_q = NSOperationQueue::mainQueue();
        // SAFETY: 向主队列派发无捕获停止闭包，在主线程调用 `NSApp.stop:` 与唤醒事件。
        unsafe {
            main_q.addOperationWithBlock(&block);
        }
    }
}

/// 运行 `--dock-proxy` 原生 macOS AppKit 会话直至父进程终止或 UDS 断开。
#[cfg(target_os = "macos")]
pub(crate) fn run_proxy_appkit_session(args: &crate::proxy_main::ProxyLaunchArgs) -> i32 {
    crate::proxy_window_appkit::run_proxy_appkit_session(args)
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn run_proxy_appkit_session(_args: &crate::proxy_main::ProxyLaunchArgs) -> i32 {
    0
}
