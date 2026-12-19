//! macOS 客户端平台钩子（显示器管理、硬件采集、代理探针、电源防休眠、安全锁屏与预分配渲染表面）。

use std::any::Any;
#[cfg(target_os = "macos")]
use std::sync::OnceLock;
use std::time::Instant;

use rc_client_core::platform::{
    ClientPlatformHooks, DesktopUnlockOutcome, DeviceHardwareInfo, DisplayModeSessionGuard,
    HardwareRendererOutput, PlatformDisplayInfo, PlatformDisplayMode, PreallocatedRenderSurface,
    VirtualDisplayCapability,
};
use rc_client_core::proxy::ProxyConfig;
use rc_input::InputInjector;
use rc_types::Resolution;

#[cfg(target_os = "macos")]
use crate::input_activity::InputActivityInjector;
#[cfg(target_os = "macos")]
use crate::sys_info::{
    collect_macos_device_hardware_info, parse_scutil_proxy_output, resolve_primary_mac_address,
};

#[cfg(target_os = "macos")]
struct MacosDisplayModeGuardWrapper(rc_capture_macos::DisplayModeGuard);

#[cfg(target_os = "macos")]
impl DisplayModeSessionGuard for MacosDisplayModeGuardWrapper {
    fn original_resolution(&self) -> Resolution {
        self.0.original_resolution()
    }

    fn switch_to(
        &mut self,
        target_w: u32,
        target_h: u32,
    ) -> std::result::Result<Resolution, String> {
        self.0.switch_to(target_w, target_h)
    }

    fn restore(&mut self) {
        self.0.restore();
    }
}

pub(crate) struct MacosClientPlatformHooks;

impl ClientPlatformHooks for MacosClientPlatformHooks {
    fn promote_current_thread_qos(&self) {
        #[cfg(target_os = "macos")]
        rc_capture_macos::promote_current_thread_qos();
    }

    fn begin_latency_critical_activity(
        &self,
        reason: &str,
        interactive: bool,
    ) -> Option<Box<dyn Any + Send>> {
        #[cfg(target_os = "macos")]
        {
            Some(Box::new(rc_capture_macos::LatencyCriticalActivity::begin(
                reason,
                interactive,
            )))
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (reason, interactive);
            None
        }
    }

    fn main_display_logical_resolution(&self) -> Option<Resolution> {
        #[cfg(target_os = "macos")]
        {
            rc_capture_macos::main_display_logical_resolution()
        }
        #[cfg(not(target_os = "macos"))]
        {
            None
        }
    }

    fn main_display_backing_resolution(&self) -> Option<Resolution> {
        #[cfg(target_os = "macos")]
        {
            rc_capture_macos::main_display_backing_resolution()
        }
        #[cfg(not(target_os = "macos"))]
        {
            None
        }
    }

    fn display_native_resolution(&self, display_id: Option<u32>) -> Option<Resolution> {
        #[cfg(target_os = "macos")]
        {
            rc_capture_macos::display_native_resolution(display_id)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = display_id;
            None
        }
    }

    fn list_main_display_modes(&self) -> Vec<PlatformDisplayMode> {
        #[cfg(target_os = "macos")]
        {
            rc_capture_macos::list_main_display_modes()
                .into_iter()
                .map(|m| PlatformDisplayMode {
                    width: m.width,
                    height: m.height,
                    is_hidpi: m.is_hidpi,
                })
                .collect()
        }
        #[cfg(not(target_os = "macos"))]
        {
            Vec::new()
        }
    }

    fn capture_display_mode_guard(&self) -> Option<Box<dyn DisplayModeSessionGuard>> {
        #[cfg(target_os = "macos")]
        {
            rc_capture_macos::DisplayModeGuard::capture_current().map(|g| {
                Box::new(MacosDisplayModeGuardWrapper(g)) as Box<dyn DisplayModeSessionGuard>
            })
        }
        #[cfg(not(target_os = "macos"))]
        {
            None
        }
    }

    fn capture_wallpaper_jpeg(&self, max_width: u32, max_height: u32) -> Option<Vec<u8>> {
        #[cfg(target_os = "macos")]
        {
            rc_capture_macos::main_display_wallpaper_jpeg(max_width, max_height)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (max_width, max_height);
            None
        }
    }

    fn lock_screen_now(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            rc_capture_macos::lock_screen_now()
        }
        #[cfg(not(target_os = "macos"))]
        {
            false
        }
    }

    fn current_app_version(&self) -> String {
        env!("CARGO_PKG_VERSION").to_string()
    }

    fn wake_display_if_asleep(&self) -> std::result::Result<Option<Box<dyn Any + Send>>, String> {
        #[cfg(target_os = "macos")]
        {
            rc_capture_macos::wake_display_if_asleep(
                "RabbitControl 被控会话唤醒显示器",
                std::time::Duration::from_millis(2500),
            )
            .map(|opt| opt.map(|guard| Box::new(guard) as Box<dyn Any + Send>))
        }
        #[cfg(not(target_os = "macos"))]
        {
            Ok(None)
        }
    }

    fn is_display_asleep(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            rc_capture_macos::is_display_asleep(None)
        }
        #[cfg(not(target_os = "macos"))]
        {
            false
        }
    }

    fn is_screen_locked(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            rc_capture_macos::is_screen_locked()
        }
        #[cfg(not(target_os = "macos"))]
        {
            false
        }
    }

    fn is_login_window_session(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            rc_capture_macos::is_login_window_session()
        }
        #[cfg(not(target_os = "macos"))]
        {
            false
        }
    }

    fn current_system_username(&self) -> Option<String> {
        #[cfg(target_os = "macos")]
        {
            rc_capture_macos::current_system_username()
        }
        #[cfg(not(target_os = "macos"))]
        {
            None
        }
    }

    fn supports_desktop_unlock(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            rc_input_macos::is_accessibility_trusted()
        }
        #[cfg(not(target_os = "macos"))]
        {
            false
        }
    }

    fn verify_system_password(
        &self,
        username: Option<&str>,
        password: &str,
    ) -> std::result::Result<bool, String> {
        #[cfg(target_os = "macos")]
        {
            rc_capture_macos::verify_system_password(username, password)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (username, password);
            Err("system password verification is only supported on macOS".to_string())
        }
    }

    fn unlock_desktop_screen(
        &self,
        username: Option<&str>,
        password: &str,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> DesktopUnlockOutcome {
        #[cfg(target_os = "macos")]
        {
            use std::sync::atomic::Ordering;
            use std::time::Duration;

            if cancel.load(Ordering::Acquire) {
                return DesktopUnlockOutcome::Failed("解锁已取消".to_string());
            }
            if rc_capture_macos::is_login_window_session() {
                // P0-1：LoginWindow 阶段可能聚焦在明文用户名输入框或头像列表，严禁盲注密码。
                return DesktopUnlockOutcome::Failed(
                    "当前处于系统登录前界面（LoginWindow），请点击「进入完整桌面」手动登录"
                        .to_string(),
                );
            }
            let is_locked = rc_capture_macos::is_screen_locked;
            if !is_locked() {
                return DesktopUnlockOutcome::AlreadyUnlocked;
            }
            if !rc_input_macos::is_accessibility_trusted() {
                return DesktopUnlockOutcome::Failed(
                    "被控端缺少辅助功能权限，无法远程输入密码解锁".to_string(),
                );
            }
            // Stage 1: 先经原生 OpenDirectory 校验系统密码，密码错误绝不触碰键盘或触发锁屏惩罚。
            match rc_capture_macos::verify_system_password(username, password) {
                Ok(true) => {}
                Ok(false) => return DesktopUnlockOutcome::InvalidPassword,
                Err(err) => return DesktopUnlockOutcome::Failed(err),
            }
            if cancel.load(Ordering::Acquire) {
                return DesktopUnlockOutcome::Failed("解锁已取消".to_string());
            }
            if !is_locked() {
                return DesktopUnlockOutcome::AlreadyUnlocked;
            }

            // Stage 2: 唤醒可能熄屏的显示器（持有 RAII 断言直到解锁流程退出）。
            let _wake_guard = rc_capture_macos::wake_display_if_asleep(
                "RabbitControl 远程密码解锁桌面",
                Duration::from_millis(2000),
            );
            if cancel.load(Ordering::Acquire) {
                return DesktopUnlockOutcome::Failed("解锁已取消".to_string());
            }
            if !is_locked() {
                return DesktopUnlockOutcome::AlreadyUnlocked;
            }

            // Stage 3: 向 Aqua 锁屏界面投递唤醒键 + 清空残留 + 密码 + Return。
            match rc_input_macos::type_password_into_lock_screen(password, cancel, is_locked) {
                Ok(rc_input_macos::LockScreenTypeOutcome::AlreadyUnlocked) => {
                    return DesktopUnlockOutcome::AlreadyUnlocked;
                }
                Ok(rc_input_macos::LockScreenTypeOutcome::Cancelled) => {
                    return DesktopUnlockOutcome::Failed("解锁已取消".to_string());
                }
                Ok(rc_input_macos::LockScreenTypeOutcome::Submitted) => {}
                Err(err) => return DesktopUnlockOutcome::Failed(err),
            }

            // Stage 4: 轮询确认物理桌面解锁完成（上限 4.5s，每 100ms 复检一次）。
            let deadline = Instant::now() + Duration::from_millis(4500);
            while Instant::now() < deadline {
                if cancel.load(Ordering::Acquire) {
                    return DesktopUnlockOutcome::Failed("解锁已取消".to_string());
                }
                if !is_locked() {
                    return DesktopUnlockOutcome::Unlocked;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            if !is_locked() {
                DesktopUnlockOutcome::Unlocked
            } else {
                DesktopUnlockOutcome::Failed(
                    "密码已核验，但未能自动聚焦锁屏输入框，请点击「进入完整桌面」手动解锁"
                        .to_string(),
                )
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (username, password, cancel);
            DesktopUnlockOutcome::Failed("desktop unlock is only supported on macOS".to_string())
        }
    }

    fn set_privacy_curtain(
        &self,
        mode: &str,
        preset: &str,
        custom_image_bytes: Option<&[u8]>,
    ) -> std::result::Result<(), String> {
        #[cfg(target_os = "macos")]
        {
            rc_capture_macos::set_privacy_curtain(mode, preset, custom_image_bytes)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (mode, preset, custom_image_bytes);
            Err("privacy curtain is only supported on macOS".to_string())
        }
    }

    fn clear_privacy_curtain(&self) {
        #[cfg(target_os = "macos")]
        rc_capture_macos::clear_privacy_curtain();
    }

    fn set_host_system_muted(&self, muted: bool) -> std::result::Result<bool, String> {
        #[cfg(target_os = "macos")]
        {
            rc_audio_macos::set_host_system_muted(muted)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = muted;
            Err("host system audio mute is only supported on macOS".to_string())
        }
    }

    fn restore_host_system_audio(&self) {
        #[cfg(target_os = "macos")]
        rc_audio_macos::restore_host_system_audio();
    }

    fn clear_host_audio_snapshot(&self) {
        #[cfg(target_os = "macos")]
        rc_audio_macos::clear_host_audio_snapshot();
    }

    fn list_displays(&self) -> Vec<PlatformDisplayInfo> {
        #[cfg(target_os = "macos")]
        {
            rc_capture_macos::list_online_displays()
                .into_iter()
                .map(|d| PlatformDisplayInfo {
                    id: d.id,
                    name: d.name,
                    width: d.width,
                    height: d.height,
                    origin_x: d.origin_x,
                    origin_y: d.origin_y,
                    is_main: d.is_main,
                    is_virtual: d.is_virtual,
                })
                .collect()
        }
        #[cfg(not(target_os = "macos"))]
        {
            Vec::new()
        }
    }

    fn virtual_display_capability(&self) -> VirtualDisplayCapability {
        #[cfg(target_os = "macos")]
        {
            if rc_capture_macos::is_login_window_session() {
                return VirtualDisplayCapability::Unavailable {
                    detail:
                        "macOS 当前处于系统登录前界面（LoginWindow），需登录后才能创建虚拟显示器"
                            .to_string(),
                };
            }
            if rc_capture_macos::is_screen_locked() {
                return VirtualDisplayCapability::Unavailable {
                    detail: "macOS 当前处于锁屏状态，请先解锁本机后再尝试启用虚拟显示器"
                        .to_string(),
                };
            }
            if rc_capture_macos::is_virtual_display_supported() {
                VirtualDisplayCapability::Ready
            } else {
                VirtualDisplayCapability::Unavailable {
                    detail: "当前 macOS 版本未导出 CGVirtualDisplay 能力，无法自动创建虚拟显示器"
                        .to_string(),
                }
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            VirtualDisplayCapability::Unsupported
        }
    }

    fn create_virtual_display(
        &self,
        width: u32,
        height: u32,
        hidpi: bool,
    ) -> std::result::Result<PlatformDisplayInfo, String> {
        #[cfg(target_os = "macos")]
        {
            rc_capture_macos::create_virtual_display(width, height, hidpi).map(|d| {
                PlatformDisplayInfo {
                    id: d.id,
                    name: d.name,
                    width: d.width,
                    height: d.height,
                    origin_x: d.origin_x,
                    origin_y: d.origin_y,
                    is_main: d.is_main,
                    is_virtual: d.is_virtual,
                }
            })
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (width, height, hidpi);
            Err("virtual display is only supported on macOS".to_string())
        }
    }

    fn destroy_virtual_display(&self, display_id: u32) -> bool {
        #[cfg(target_os = "macos")]
        {
            rc_capture_macos::destroy_virtual_display(display_id)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = display_id;
            false
        }
    }

    fn destroy_all_virtual_displays(&self) {
        #[cfg(target_os = "macos")]
        rc_capture_macos::destroy_all_virtual_displays();
    }

    fn create_main_display_injector(&self) -> Option<Box<dyn InputInjector>> {
        #[cfg(target_os = "macos")]
        {
            rc_input_macos::InputBridge::for_main_display()
                .ok()
                .map(|b| Box::new(InputActivityInjector::new(b)) as Box<dyn InputInjector>)
        }
        #[cfg(not(target_os = "macos"))]
        {
            None
        }
    }

    fn create_hardware_renderer(
        &self,
        width: u32,
        height: u32,
        session_start: Instant,
        preallocated: Option<&PreallocatedRenderSurface>,
    ) -> std::result::Result<HardwareRendererOutput, String> {
        #[cfg(target_os = "macos")]
        {
            let metal_cfg = rc_render_macos::MetalRendererConfig {
                size: (width, height),
                vsync: false,
                session_start: Some(session_start),
                cursor_compositing: true,
                async_present: true,
                ..Default::default()
            };
            let metal = match preallocated {
                Some(surface) => {
                    let raw = surface.raw_ptr() as *mut std::ffi::c_void;
                    rc_render_macos::MetalRenderer::from_raw_layer(raw, metal_cfg)
                        .map_err(|e| e.to_string())?
                }
                None => {
                    rc_render_macos::MetalRenderer::new(metal_cfg).map_err(|e| e.to_string())?
                }
            };
            let layer_addr = metal.layer_ptr() as usize;
            Ok(HardwareRendererOutput {
                renderer: Box::new(metal),
                layer_addr,
                label: "metal",
            })
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (width, height, session_start, preallocated);
            Err("Metal renderer is only supported on macOS".to_string())
        }
    }

    fn resolve_system_proxy(&self) -> Option<ProxyConfig> {
        #[cfg(target_os = "macos")]
        {
            let out = std::process::Command::new("/usr/sbin/scutil")
                .arg("--proxy")
                .output()
                .ok()?;
            if !out.status.success() {
                return None;
            }
            let stdout = String::from_utf8_lossy(&out.stdout);
            parse_scutil_proxy_output(&stdout)
        }
        #[cfg(not(target_os = "macos"))]
        {
            None
        }
    }

    fn primary_mac_address(&self) -> Option<String> {
        #[cfg(target_os = "macos")]
        {
            resolve_primary_mac_address()
        }
        #[cfg(not(target_os = "macos"))]
        {
            None
        }
    }

    fn device_hardware_info(&self) -> DeviceHardwareInfo {
        #[cfg(target_os = "macos")]
        {
            static DEVICE_HARDWARE_INFO_CACHE: OnceLock<DeviceHardwareInfo> = OnceLock::new();
            DEVICE_HARDWARE_INFO_CACHE
                .get_or_init(collect_macos_device_hardware_info)
                .clone()
        }
        #[cfg(not(target_os = "macos"))]
        {
            DeviceHardwareInfo::default()
        }
    }

    fn poll_host_cursor_shape(&self) -> Option<rc_client_core::platform::HostCursorSnapshot> {
        #[cfg(target_os = "macos")]
        {
            rc_capture_macos::poll_host_cursor_shape().map(|c| {
                rc_client_core::platform::HostCursorSnapshot {
                    visible: c.visible,
                    shape_id: c.shape_id,
                    width: c.width,
                    height: c.height,
                    hotspot_x: c.hotspot_x,
                    hotspot_y: c.hotspot_y,
                    scale_pct: c.scale_pct,
                    bgra: c.bgra,
                }
            })
        }
        #[cfg(not(target_os = "macos"))]
        {
            None
        }
    }

    fn display_max_refresh_hz(&self, display_id: Option<u32>) -> Option<u32> {
        #[cfg(target_os = "macos")]
        {
            rc_capture_macos::display_max_refresh_hz(display_id)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = display_id;
            None
        }
    }
}
