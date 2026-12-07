//! macOS 单应用无缝窗口模式平台钩子实现（Wave 2A）。
//!
//! 整合被控端窗口发现、三层多进程/Helper 归属、AX 四路并集查找、四态拓扑引擎、
//! 安全缩放/关窗、动态 Dock 图标去背与系统通知/角标监听，并向 `rabbitcontrol-core`
//! 注入 [`MacosWindowPlatformHooks`]（[`WindowPlatformHooks`]）。
//!
//! 开源合规说明：窗口拓扑状态机、AX 查找、动态 Dock 图标剥离与通知/角标监听设计参考自
//! MIT 协议项目 OpenUU（`Copyright (c) 2026 onekb`）。

#![deny(missing_docs)]
#![deny(clippy::undocumented_unsafe_blocks)]

use std::path::Path;
use std::sync::OnceLock;

use rc_client_core::display_ctrl::{
    RemoteAppIcon, RemoteAppInfo, WindowDisplaySchemeMode, WindowTopologyItem,
};
use rc_client_core::window_platform::{
    LiveWindowIcon, WindowDragOutMonitor, WindowNotificationBadgeMonitor, WindowPlatformHooks,
    WindowSilentInputRouter, WindowTopologyMonitor,
};

/// AX 四路并集窗口查找与精确匹配。
pub mod ax_lookup;
/// 应用枚举、三层 PID/Helper 归属链与静态图标抓取。
pub mod catalog;
/// 窗口静默输入路由、CarbonCore 拖出监听与安全非阻塞文件投递适配。
pub mod input_and_drop;
/// 单并发动态 Dock 图标抓取与纯 Rust 玻璃托盘去背算法。
pub mod live_icon;
/// 主线程有界可取消派发器（红队 M-P0-5 死锁防线）。
pub mod main_thread;
/// 系统通知横幅与 Dock 未读红点角标监听。
pub mod notif_badge;
/// 私有符号绝对路径安全加载与 CGS Space 查询封装（红队 M-P1-4）。
pub mod private_apis;
/// `SCShareableContent` 500ms 单点串行缓存。
pub mod sck_cache;
/// 四态窗口拓扑状态机与 `WindowTopologyMonitor` 实现。
pub mod topology;
/// 窗口安全缩放、聚焦、安全关窗与虚拟屏迁移/紧急救窗操作。
pub mod window_ops;

pub use window_ops::{bump_close_queue_generation, recover_window_mode_on_startup};

/// macOS 平台允许的最大并发窗口视频流数量。
pub const MACOS_MAX_WINDOW_STREAMS: u8 = 8;

/// Wave 2B 静默窗口输入路由器工厂回调类型（待 `rc-input-macos` 接入）。
pub type WindowInputRouterFactory =
    Box<dyn Fn() -> Option<Box<dyn WindowSilentInputRouter>> + Send + Sync>;

/// Wave 2B 远端窗口文件拖出监听器工厂回调类型（待 `rc-input-macos` CarbonCore Pasteboard 接入）。
pub type WindowDragOutMonitorFactory =
    Box<dyn Fn() -> Option<Box<dyn WindowDragOutMonitor>> + Send + Sync>;

static INPUT_ROUTER_FACTORY: OnceLock<WindowInputRouterFactory> = OnceLock::new();
static DRAG_OUT_MONITOR_FACTORY: OnceLock<WindowDragOutMonitorFactory> = OnceLock::new();

/// 注册 Wave 2B 窗口静默输入路由器工厂槽位（幂等，仅首次生效）。
pub fn register_window_input_router_factory(factory: WindowInputRouterFactory) -> bool {
    INPUT_ROUTER_FACTORY.set(factory).is_ok()
}

/// 注册 Wave 2B 远端窗口文件拖出监听器工厂槽位（幂等，仅首次生效）。
pub fn register_drag_out_monitor_factory(factory: WindowDragOutMonitorFactory) -> bool {
    DRAG_OUT_MONITOR_FACTORY.set(factory).is_ok()
}

/// macOS 单应用无缝窗口模式 [`WindowPlatformHooks`] 宿主总成。
#[derive(Debug, Default)]
pub struct MacosWindowPlatformHooks;

impl MacosWindowPlatformHooks {
    /// 构造 [`MacosWindowPlatformHooks`]。
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

fn is_active_desktop_session() -> bool {
    #[cfg(target_os = "macos")]
    {
        // LoginWindow / 锁屏状态下严格禁用单应用窗口模式（红队红线）。
        !rc_capture_macos::is_screen_locked()
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

impl WindowPlatformHooks for MacosWindowPlatformHooks {
    fn supports_window_mode(&self) -> bool {
        is_active_desktop_session()
    }

    fn max_window_streams(&self) -> u8 {
        if cfg!(target_os = "macos") {
            MACOS_MAX_WINDOW_STREAMS
        } else {
            0
        }
    }

    fn supports_unicode_text_input(&self) -> bool {
        cfg!(target_os = "macos")
    }

    fn supports_app_audio(&self) -> bool {
        cfg!(target_os = "macos")
    }

    fn supports_window_notifications(&self) -> bool {
        cfg!(target_os = "macos")
    }

    fn supports_window_file_drop(&self) -> bool {
        cfg!(target_os = "macos")
    }

    fn supports_window_virtual_display(&self) -> Option<bool> {
        Some(cfg!(target_os = "macos"))
    }

    fn list_apps(&self) -> Result<Vec<RemoteAppInfo>, String> {
        catalog::list_remote_apps()
    }

    fn get_app_icons(&self, app_ids: &[String]) -> Result<Vec<RemoteAppIcon>, String> {
        catalog::fetch_app_icons(app_ids)
    }

    fn capture_live_window_icon(
        &self,
        window_id: u32,
        app_id: &str,
    ) -> Result<Option<LiveWindowIcon>, String> {
        live_icon::capture_live_window_icon(window_id, app_id)
    }

    fn open_or_launch_app(
        &self,
        app_id: &str,
        display_scheme: WindowDisplaySchemeMode,
    ) -> Result<Vec<WindowTopologyItem>, String> {
        #[cfg(target_os = "macos")]
        {
            let _ = catalog::launch_or_reopen_app(app_id)?;
            sck_cache::invalidate_shareable_content_cache();

            // 虚拟屏迁窗统一由 `rabbitcontrol-core` 的 `dispatch.rs` 按确切 `window_virtual_display_id`
            // 调度，此处严禁重复迁窗（Host P1-6）。
            Ok(topology::poll_initial_windows_for_app(
                app_id,
                display_scheme,
            ))
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (app_id, display_scheme);
            Err("window mode is only supported on macOS".to_string())
        }
    }

    fn close_app(&self, app_id: &str, quit_app: bool) -> Result<(), String> {
        #[cfg(target_os = "macos")]
        {
            let _ = window_ops::rescue_app_windows_to_main(app_id);
            if quit_app {
                catalog::terminate_app_gracefully(app_id)?;
            }
            Ok(())
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (app_id, quit_app);
            Ok(())
        }
    }

    fn create_topology_monitor(&self) -> Option<Box<dyn WindowTopologyMonitor>> {
        #[cfg(target_os = "macos")]
        {
            Some(Box::new(topology::MacosWindowTopologyMonitor::new()))
        }
        #[cfg(not(target_os = "macos"))]
        {
            None
        }
    }

    fn resize_window(
        &self,
        window_id: u32,
        width: u32,
        height: u32,
        x: Option<i32>,
        y: Option<i32>,
    ) -> Result<(), String> {
        #[cfg(target_os = "macos")]
        {
            window_ops::resize_window(window_id, width, height, x, y)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (window_id, width, height, x, y);
            Err("window resize is only supported on macOS".to_string())
        }
    }

    fn focus_window(&self, window_id: u32) -> Result<(), String> {
        #[cfg(target_os = "macos")]
        {
            window_ops::focus_window(window_id)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = window_id;
            Err("window focus is only supported on macOS".to_string())
        }
    }

    fn close_window_safely(&self, window_id: u32) -> Result<bool, String> {
        #[cfg(target_os = "macos")]
        {
            window_ops::close_window_safely(window_id)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = window_id;
            Err("window close is only supported on macOS".to_string())
        }
    }

    fn move_app_windows_to_virtual_display(
        &self,
        app_id: &str,
        display_id: u32,
    ) -> Result<usize, String> {
        #[cfg(target_os = "macos")]
        {
            window_ops::move_app_windows_to_virtual_display(app_id, display_id)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (app_id, display_id);
            Err("virtual display window migration is only supported on macOS".to_string())
        }
    }

    fn rescue_app_windows_to_main(&self, app_id: &str) -> Result<usize, String> {
        #[cfg(target_os = "macos")]
        {
            window_ops::rescue_app_windows_to_main(app_id)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = app_id;
            Ok(0)
        }
    }

    fn rescue_all_windows_to_main(&self) -> Result<usize, String> {
        #[cfg(target_os = "macos")]
        {
            window_ops::rescue_all_windows_to_main()
        }
        #[cfg(not(target_os = "macos"))]
        {
            Ok(0)
        }
    }

    fn rescue_windows_from_virtual_display(&self, display_id: u32) -> Result<usize, String> {
        #[cfg(target_os = "macos")]
        {
            window_ops::rescue_windows_from_virtual_display(display_id)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = display_id;
            Ok(0)
        }
    }

    fn create_notification_badge_monitor(&self) -> Option<Box<dyn WindowNotificationBadgeMonitor>> {
        #[cfg(target_os = "macos")]
        {
            Some(Box::new(notif_badge::MacosNotificationBadgeMonitor::new()))
        }
        #[cfg(not(target_os = "macos"))]
        {
            None
        }
    }

    fn create_window_input_router(&self) -> Option<Box<dyn WindowSilentInputRouter>> {
        if let Some(factory) = INPUT_ROUTER_FACTORY.get() {
            return factory();
        }
        input_and_drop::create_default_window_input_router()
    }

    fn create_drag_out_monitor(&self) -> Option<Box<dyn WindowDragOutMonitor>> {
        if let Some(factory) = DRAG_OUT_MONITOR_FACTORY.get() {
            return factory();
        }
        input_and_drop::create_default_drag_out_monitor()
    }

    fn deliver_dropped_file_to_window(
        &self,
        window_id: u32,
        x: i32,
        y: i32,
        file_path: &Path,
    ) -> Result<(), String> {
        input_and_drop::deliver_dropped_file_to_window(window_id, x, y, file_path)
    }

    fn deliver_dropped_file_to_window_named(
        &self,
        window_id: u32,
        x: f32,
        y: f32,
        temp_path: &Path,
        original_filename: &str,
    ) -> Result<(), String> {
        input_and_drop::deliver_dropped_file_to_window_named(
            window_id,
            x,
            y,
            temp_path,
            original_filename,
        )
    }
}
