//! RabbitControl 的 macOS 采集后端（任务卡 T12）。
//!
//! # 组成
//! - [`sck::SckBackend`]：ScreenCaptureKit 实现的
//!   [`CaptureBackend`](rc_capture::CaptureBackend)，工厂入口
//!   [`new_backend`]；
//! - [`permission`]：三重授权（屏幕录制 / 辅助功能 / 输入监控）的检测与
//!   引导，不弹窗、变更后提示重启进程；
//! - [`ffi`]：全部 `unsafe` 集中于此（ObjC 调用链与 C 权限函数），
//!   其余模块 `deny(unsafe_code)`。
//!
//! # 设计要点（对应 T12 的 M 条目）
//! - M5：`pixelFormat = '420v'`（NV12）—— SCK 交付的 `CVPixelBuffer` 与
//!   VideoToolbox 之间零拷贝（`rc-encode-vt` 直接吃句柄）；
//! - M7：`showsCursor = false`，光标由输入层单独绘制；
//! - M8：`SCStream` 停止后不可复用，`rebuild` 一律新建实例；
//! - M9：Retina 2x 输出逻辑分辨率（GPU 下采样，见 [`sck::SckConfig`]）；
//! - M10：权限撤销经 `stream:didStopWithError:` 上报为
//!   [`InvalidationReason::AccessLost`](rc_capture::InvalidationReason)，
//!   绝不 panic。
//!
//! # 契约
//! - C1（静止）：SCK 只在内容变化时回调，静止时 `next_frame` 超时返回
//!   `Ok(None)`；
//! - C2（时间戳）：帧时间戳取 CMSampleBuffer 的 PTS（内容变化时刻），
//!   首帧为原点；
//! - C4/C5：失效原因映射 `recoverable` 标志，`rebuild` 幂等。
//!
//! 非 macOS 目标上本 crate 编译为空壳（依赖与模块全部 cfg 门控），
//! 保证 workspace 在任何平台都能构建。

#![deny(missing_docs)]
#![deny(unsafe_code)]
#![deny(unsafe_op_in_unsafe_fn)]
// 每个 unsafe 块必须有 // SAFETY: 注释 —— 只对 ffi 模块有实际约束。
#![deny(clippy::undocumented_unsafe_blocks)]

#[cfg(target_os = "macos")]
pub mod ffi;
pub mod native_panel;
#[cfg(target_os = "macos")]
pub mod permission;
pub mod refresh_rate;
#[cfg(target_os = "macos")]
pub mod sck;
pub mod window_sck;

pub use native_panel::{
    apply_display_rotation, select_native_panel_resolution, DisplayModeNativeCandidate,
    K_DISPLAY_MODE_DEFAULT_FLAG, K_DISPLAY_MODE_INTERLACED_FLAG, K_DISPLAY_MODE_NATIVE_FLAG,
    K_DISPLAY_MODE_VALID_FLAG,
};

#[cfg(target_os = "macos")]
pub use permission::{PermissionKind, PermissionStatus};
pub use refresh_rate::{
    resolve_refresh_hz_fallback, CvTime, K_CV_TIME_IS_INDEFINITE, MAX_REFRESH_HZ, MIN_REFRESH_HZ,
    SAFE_FALLBACK_REFRESH_HZ,
};
#[cfg(all(target_os = "macos", feature = "bench-metrics"))]
pub use sck::CaptureFrameTiming;
#[cfg(target_os = "macos")]
pub use sck::{SckBackend, SckConfig};
#[cfg(target_os = "macos")]
pub use window_sck::{create_window_sck_backend, WindowSckBackend};

/// 工厂：按配置创建 ScreenCaptureKit 采集后端。
///
/// 典型用法：
///
/// ```no_run
/// # #[cfg(target_os = "macos")]
/// # fn main() -> rc_types::Result<()> {
/// // 1. 先查三项授权（不弹窗）；缺则引导，全部具备才建流。
/// let status = rc_capture_macos::PermissionStatus::check();
/// if !status.all_granted() {
///     rc_capture_macos::PermissionStatus::open_settings(
///         &status,
///         rc_capture_macos::PermissionKind::ScreenRecording,
///     )?;
/// }
/// // 2. 建流（等用户重启进程授权生效后）。
/// let mut backend = rc_capture_macos::new_backend(rc_capture_macos::SckConfig::default())?;
/// # Ok(())
/// # }
/// # #[cfg(not(target_os = "macos"))]
/// # fn main() {}
/// ```
#[cfg(target_os = "macos")]
pub fn new_backend(config: SckConfig) -> rc_types::Result<SckBackend> {
    SckBackend::new(config)
}

/// 读取与 ScreenCaptureKit `CMSampleBuffer` PTS 同域的系统主机时钟（微秒）。
///
/// 供管线层在启动采集前采样会话零点并传入 [`SckConfig::origin_us`]，确保
/// `Captured` 与下游 `Diffed` / `EncodeDone` / `Presented` 处于完全一致的单调时间轴。
#[cfg(target_os = "macos")]
pub fn host_time_us() -> u64 {
    ffi::host_time_us()
}

/// 通知采集层发生了远端用户输入事件（用于 Sparse-120 `60fps_clamped` 节流的 0ms 瞬时旁路）。
///
/// 非 macOS 平台为零开销空操作。
pub fn notify_input_activity() {
    #[cfg(target_os = "macos")]
    {
        sck::notify_input_activity();
    }
}

/// 查询当前主显示器的逻辑分辨率（单位：点，已按偶数对齐）。
///
/// 同步查询 `CGDisplay::main().bounds()`，不触发屏幕录制权限弹窗；供被控端在握手阶段
/// 按主显示器真实宽高比设定协商上界，消除 ScreenCaptureKit 黑边与光标坐标偏移。
#[cfg(target_os = "macos")]
pub fn main_display_logical_resolution() -> Option<rc_types::Resolution> {
    ffi::main_display_logical_resolution()
}

/// 查询当前主显示器的合成帧缓冲像素分辨率（backing pixels，已按偶数对齐）。
///
/// 优先同步查询 `CGDisplay::main().display_mode()` 的 `pixel_width/pixel_height`（不可用时回退至
/// `pixels_wide()/pixels_high()`），不触发屏幕录制权限弹窗。
///
/// **注意**：返回值描述的是 WindowServer 当前合成帧缓冲尺寸，在 HiDPI 超采样或非整数缩放档位下
/// （例如 2K/4K 屏开启「看起来像 2560×1440」时为 `5120×2880`）可能大于面板原生像素；
/// 如需尽力查询物理面板原生像素上限，请使用 [`main_display_native_resolution`] 或 [`display_native_resolution`]。
#[cfg(target_os = "macos")]
pub fn main_display_backing_resolution() -> Option<rc_types::Resolution> {
    ffi::main_display_backing_resolution()
}

/// 同步查询指定显示器的合成帧缓冲像素分辨率（backing pixels，已按偶数对齐，零 AppKit、零 TCC 弹窗）。
///
/// 非 macOS 平台返回 `None`。
pub fn display_backing_resolution(display_id: u32) -> Option<rc_types::Resolution> {
    #[cfg(target_os = "macos")]
    {
        ffi::display_backing_resolution(display_id)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = display_id;
        None
    }
}

/// 同步查询指定显示器（`None` 表示主显示器）面板的原生像素分辨率（已按偶数对齐并匹配当前旋转朝向，零 AppKit、零 TCC 弹窗）。
///
/// 基于 CoreGraphics `CGDisplayCopyAllDisplayModes` 与 `kDisplayModeNativeFlag` 做尽力而为（best-effort）判定：
/// - 可区分真实 5K 面板与 2K/4K 面板上的 HiDPI 超采样帧缓冲（含系统自带缩放与 BetterDisplay 缩放模式注入）；
/// - 90°/270° 旋转竖屏按 `CGDisplayRotation` 对齐返回竖屏宽高；
/// - 在离线/无效显示器、镜像组（`CGDisplayIsInMirrorSet`）、虚拟显示器、EDID 覆写、无原生标志转接器或
///   非 macOS 平台上返回 `None`，调用方应回退至 [`main_display_backing_resolution`]。
pub fn display_native_resolution(display_id: Option<u32>) -> Option<rc_types::Resolution> {
    #[cfg(target_os = "macos")]
    {
        ffi::display_native_resolution(display_id)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = display_id;
        None
    }
}

/// 同步查询主显示器面板的原生像素分辨率（[`display_native_resolution`]`(None)` 快捷入口）。
pub fn main_display_native_resolution() -> Option<rc_types::Resolution> {
    display_native_resolution(None)
}

/// 同步查询指定显示器（`None` 表示主显示器）的最高刷新率（Hz，5 级降级链）。
///
/// 全程纯 CoreGraphics / CoreVideo 同步调用，零 AppKit 主线程依赖、零 TCC 权限弹窗，
/// 可安全运行于 `LoginWindow`、`rc-host-agent`、`rc-cli` 与任意后台线程；
/// macOS 上始终返回 `24..=380` 区间内的有效值（兜底 `Some(60)`），非 macOS 返回 `None`。
pub fn display_max_refresh_hz(display_id: Option<u32>) -> Option<u32> {
    #[cfg(target_os = "macos")]
    {
        ffi::display_max_refresh_hz(display_id)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = display_id;
        None
    }
}

/// 主显示器可用桌面显示模式预设（已去重、优先 HiDPI 与高刷）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayModePreset {
    /// 逻辑宽度（点）。
    pub width: u32,
    /// 逻辑高度（点）。
    pub height: u32,
    /// 物理像素宽度。
    pub pixel_width: u32,
    /// 物理像素高度。
    pub pixel_height: u32,
    /// 刷新率（Hz，未知时为 `0`）。
    pub refresh_hz: u32,
    /// 是否为 HiDPI 模式（`pixel_width > width`）。
    pub is_hidpi: bool,
    /// 是否为当前激活分辨率。
    pub is_current: bool,
}

/// 枚举主显示器可用桌面显示模式（960..=3840 × 600..=2160，按 `(width, height)` 降序）。
///
/// 非 macOS 平台返回空列表。
pub fn list_main_display_modes() -> Vec<DisplayModePreset> {
    #[cfg(target_os = "macos")]
    {
        ffi::list_main_display_modes()
    }
    #[cfg(not(target_os = "macos"))]
    {
        Vec::new()
    }
}

/// 主显示器显示模式 RAII 守卫：切换分辨率并在 [`Drop`] 时恢复原始模式。
pub struct DisplayModeGuard {
    #[cfg(target_os = "macos")]
    inner: ffi::DisplayModeGuard,
    #[cfg(not(target_os = "macos"))]
    original: rc_types::Resolution,
}

impl DisplayModeGuard {
    /// 捕获主显示器当前显示模式；失败或非 macOS 平台返回 `None`。
    pub fn capture_current() -> Option<Self> {
        #[cfg(target_os = "macos")]
        {
            ffi::DisplayModeGuard::capture_current().map(|inner| Self { inner })
        }
        #[cfg(not(target_os = "macos"))]
        {
            None
        }
    }

    /// 捕获时记录的原始逻辑分辨率。
    pub fn original_resolution(&self) -> rc_types::Resolution {
        #[cfg(target_os = "macos")]
        {
            self.inner.original_resolution()
        }
        #[cfg(not(target_os = "macos"))]
        {
            self.original
        }
    }

    /// 切换主显示器到匹配 `(target_w, target_h)` 的最佳可用模式，返回切换后的逻辑分辨率。
    pub fn switch_to(
        &mut self,
        target_w: u32,
        target_h: u32,
    ) -> Result<rc_types::Resolution, String> {
        #[cfg(target_os = "macos")]
        {
            self.inner.switch_to(target_w, target_h)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (target_w, target_h);
            Err("display mode switching is only supported on macOS".to_string())
        }
    }

    /// 恢复为捕获时的原始显示模式（幂等）。
    pub fn restore(&mut self) {
        #[cfg(target_os = "macos")]
        {
            self.inner.restore();
        }
    }
}

impl Drop for DisplayModeGuard {
    fn drop(&mut self) {
        self.restore();
    }
}

/// 获取主显示器桌面壁纸的低体积 JPEG 缩略图（零 TCC 弹窗）。
///
/// 非 macOS 平台固定返回 `None`。
pub fn main_display_wallpaper_jpeg(max_width: u32, max_height: u32) -> Option<Vec<u8>> {
    #[cfg(target_os = "macos")]
    {
        ffi::main_display_wallpaper_jpeg(max_width, max_height)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (max_width, max_height);
        None
    }
}

/// RAII 实时会话活动声明：持有期间阻止 macOS App Nap 与后台降频节流。
///
/// 非 macOS 平台为零开销空操作。
pub struct LatencyCriticalActivity {
    #[cfg(target_os = "macos")]
    _inner: ffi::LatencyCriticalActivity,
}

#[cfg(not(target_os = "macos"))]
impl Drop for LatencyCriticalActivity {
    fn drop(&mut self) {}
}

impl LatencyCriticalActivity {
    /// 开始一项高优先级实时活动；在返回的 guard 被 Drop 时自动结束。
    pub fn begin(reason: &str, keep_display_awake: bool) -> Self {
        #[cfg(target_os = "macos")]
        {
            Self {
                _inner: ffi::LatencyCriticalActivity::begin(reason, keep_display_awake),
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (reason, keep_display_awake);
            Self {}
        }
    }
}

/// 将当前工作线程提升到用户交互实时调度等级（macOS `QOS_CLASS_USER_INTERACTIVE`）。
///
/// 非 macOS 平台为零开销空操作。
pub fn promote_current_thread_qos() {
    #[cfg(target_os = "macos")]
    {
        ffi::promote_current_thread_qos();
    }
}

/// 查询当前 macOS 桌面会话用户名（过滤 `root` / `loginwindow` 等系统伪账号）。
///
/// 非 macOS 平台返回 `None`。
pub fn current_system_username() -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        ffi::system_auth::current_system_username()
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

/// 使用原生 OpenDirectory 校验 macOS 系统登录密码（**绝不解锁物理屏幕**）。
///
/// 非 macOS 平台返回 `Err`。
pub fn verify_system_password(username: Option<&str>, password: &str) -> Result<bool, String> {
    #[cfg(target_os = "macos")]
    {
        ffi::system_auth::verify_system_password(username, password)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (username, password);
        Err("system password verification is only supported on macOS".to_string())
    }
}

/// 将设备对应的被控端系统密码写入（或更新）本机登录钥匙串。
///
/// 非 macOS 平台返回 `Err`。
pub fn keychain_save_terminal_password(device_key: &str, password: &str) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        ffi::system_auth::keychain_save_terminal_password(device_key, password)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (device_key, password);
        Err("keychain storage is only supported on macOS".to_string())
    }
}

/// 从本机登录钥匙串读取设备对应的被控端系统密码。
///
/// 非 macOS 平台返回 `Ok(None)`。
pub fn keychain_load_terminal_password(device_key: &str) -> Result<Option<String>, String> {
    #[cfg(target_os = "macos")]
    {
        ffi::system_auth::keychain_load_terminal_password(device_key)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = device_key;
        Ok(None)
    }
}

/// 从本机登录钥匙串删除设备对应的被控端系统密码（不存在视为成功）。
///
/// 非 macOS 平台直接返回 `Ok(())`。
pub fn keychain_delete_terminal_password(device_key: &str) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        ffi::system_auth::keychain_delete_terminal_password(device_key)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = device_key;
        Ok(())
    }
}

/// 从本机登录钥匙串批量清空全部已记忆的被控端系统密码（用于登出 / 切号 / 一键清空）。
///
/// 非 macOS 平台直接返回 `Ok(())`。
pub fn keychain_delete_all_terminal_passwords() -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        ffi::system_auth::keychain_delete_all_terminal_passwords()
    }
    #[cfg(not(target_os = "macos"))]
    {
        Ok(())
    }
}

/// 检查本机登录钥匙串是否存有该设备的已记忆密码（仅查属性，绝不触发读取密文弹窗）。
///
/// 非 macOS 平台固定返回 `false`。
pub fn keychain_has_terminal_password(device_key: &str) -> bool {
    #[cfg(target_os = "macos")]
    {
        ffi::system_auth::keychain_has_terminal_password(device_key)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = device_key;
        false
    }
}

/// 将指定 `service` / `account` 的通用密码写入（或更新）本机登录钥匙串（`WhenUnlockedThisDeviceOnly`）。
pub fn keychain_save_generic_password(
    service: &str,
    account: &str,
    password: &str,
) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        ffi::system_auth::keychain_save_generic_password(service, account, password)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (service, account, password);
        Err("keychain storage is only supported on macOS".to_string())
    }
}

/// 从本机登录钥匙串读取指定 `service` / `account` 的通用密码。
pub fn keychain_load_generic_password(
    service: &str,
    account: &str,
) -> Result<Option<String>, String> {
    #[cfg(target_os = "macos")]
    {
        ffi::system_auth::keychain_load_generic_password(service, account)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (service, account);
        Ok(None)
    }
}

/// 从本机登录钥匙串删除指定 `service` / `account` 的通用密码（不存在视为成功）。
pub fn keychain_delete_generic_password(service: &str, account: &str) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        ffi::system_auth::keychain_delete_generic_password(service, account)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (service, account);
        Ok(())
    }
}

/// 判断当前进程是否运行在交互式本机 Aqua 图形会话（排除 SSH / LoginWindow / 无头后台）。
pub fn is_aqua_gui_session() -> bool {
    #[cfg(target_os = "macos")]
    {
        ffi::system_auth::is_aqua_gui_session()
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

/// 持有 `+1` 引用计数的 macOS `CVPixelBuffer` 安全跨线程只读包装器。
#[cfg(target_os = "macos")]
pub use ffi::still_snapshot::{retain_cv_pixel_buffer, RetainedPixelBuffer};

/// 立即锁定当前 macOS 桌面会话（仅 macOS 有效，非 macOS 平台返回 `false`）。
pub fn lock_screen_now() -> bool {
    #[cfg(target_os = "macos")]
    {
        ffi::lock_screen_now()
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

/// 查询指定显示器或当前在线主显示器是否处于熄屏/休眠状态。
///
/// - `Some(id)`：查询指定 `CGDirectDisplayID`；
/// - `None`：通过 `CGGetOnlineDisplayList` 检查在线显示器，若主显示器休眠或全部在线显示器休眠则返回 `true`；
/// - 非 macOS 平台固定返回 `false`。
pub fn is_display_asleep(display_id: Option<u32>) -> bool {
    #[cfg(target_os = "macos")]
    {
        ffi::is_display_asleep(display_id)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = display_id;
        false
    }
}

/// 查询当前 macOS 图形会话是否处于锁屏状态（`CGSSessionScreenIsLocked`）。
///
/// 非 macOS 平台固定返回 `false`。
pub fn is_screen_locked() -> bool {
    #[cfg(target_os = "macos")]
    {
        ffi::is_screen_locked()
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

/// 查询当前进程是否处于 macOS 登录前会话（`LoginWindow`）。
///
/// 非 macOS 平台固定返回 `false`。
pub fn is_login_window_session() -> bool {
    #[cfg(target_os = "macos")]
    {
        ffi::system_auth::is_login_window_session()
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

/// macOS IOKit 显示器唤醒用户活动声明的 RAII 守卫（`IOPMAssertionDeclareUserActivity`）。
///
/// 持有期间维持唤醒声明，`Drop` 时自动调用 `IOPMAssertionRelease` 释放，确保断开后系统可恢复正常熄屏策略。
/// 非 macOS 平台为零开销空操作。
#[derive(Debug)]
pub struct DisplayWakeAssertion {
    #[cfg(target_os = "macos")]
    _inner: ffi::DisplayWakeAssertion,
}

#[cfg(not(target_os = "macos"))]
impl Drop for DisplayWakeAssertion {
    fn drop(&mut self) {}
}

/// 若显示器处于熄屏/休眠状态，通过 IOKit `IOPMAssertionDeclareUserActivity` 唤醒亮屏并有界等待生效。
///
/// - 若显示器已唤醒（`!is_display_asleep(None)`），零延迟立即返回 `Ok(None)`；
/// - 若已触发唤醒，返回 `Ok(Some(DisplayWakeAssertion))`（调用方在会话结束或不再需要时 Drop 释放）；
/// - `max_wait` 会在内部封顶在安全上限（5 秒）内，按 50ms 步进轮询直至亮屏或超时；
/// - 非 macOS 平台固定返回 `Ok(None)`。
pub fn wake_display_if_asleep(
    reason: &str,
    max_wait: std::time::Duration,
) -> Result<Option<DisplayWakeAssertion>, String> {
    #[cfg(target_os = "macos")]
    {
        ffi::wake_display_if_asleep(reason, max_wait)
            .map(|opt| opt.map(|inner| DisplayWakeAssertion { _inner: inner }))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (reason, max_wait);
        Ok(None)
    }
}

/// 在线显示器描述（物理屏或虚拟屏）。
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
    /// 全局桌面坐标原点 X。
    pub origin_x: f64,
    /// 全局桌面坐标原点 Y。
    pub origin_y: f64,
    /// 是否为主显示器。
    pub is_main: bool,
    /// 是否为本进程创建的虚拟显示器。
    pub is_virtual: bool,
}

/// 开启或更新被控端物理防窥隐私幕布（遮挡全部物理屏且对 SCK 采集排除）。
pub fn set_privacy_curtain(
    mode: &str,
    preset: &str,
    custom_image_bytes: Option<&[u8]>,
) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        ffi::privacy_and_virtual::set_privacy_curtain(mode, preset, custom_image_bytes)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (mode, preset, custom_image_bytes);
        Err("privacy curtain is only supported on macOS".to_string())
    }
}

/// 关闭并销毁被控端全部物理防窥隐私幕布窗口（幂等）。
pub fn clear_privacy_curtain() {
    #[cfg(target_os = "macos")]
    {
        ffi::privacy_and_virtual::clear_privacy_curtain();
    }
}

/// 枚举当前全部在线显示器（含物理屏与本进程创建的虚拟屏）。
pub fn list_online_displays() -> Vec<OnlineDisplayInfo> {
    #[cfg(target_os = "macos")]
    {
        ffi::privacy_and_virtual::list_online_displays()
            .into_iter()
            .map(|d| OnlineDisplayInfo {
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

/// 宿主系统当前鼠标光标的可见性与直通 BGRA8 像素形状快照（用于智能鼠标模式）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostCursorInfo {
    /// 光标当前是否可见（隐藏时 `shape_id == 0` 且 `bgra` 为空）。
    pub visible: bool,
    /// 基于尺寸、热点与 BGRA 像素计算的稳定非零内容哈希（隐藏时为 `0`）。
    pub shape_id: u64,
    /// 光标位图宽度（像素）。
    pub width: u32,
    /// 光标位图高度（像素）。
    pub height: u32,
    /// 热点 X 偏移（像素，相对左上角）。
    pub hotspot_x: i32,
    /// 热点 Y 偏移（像素，相对左上角）。
    pub hotspot_y: i32,
    /// 光标逻辑缩放百分比（`100` = 1×，`200` = 2× Retina，`0` = 隐藏/未知）。
    pub scale_pct: u16,
    /// 紧密排列的 BGRA8 直通 alpha 像素数据（`width * height * 4` 字节）。
    pub bgra: Vec<u8>,
}

/// 探测当前宿主系统光标可见性与像素形状快照（仅 macOS 有效，非 macOS 返回 `None`）。
pub fn poll_host_cursor_shape() -> Option<HostCursorInfo> {
    #[cfg(target_os = "macos")]
    {
        ffi::poll_host_cursor_shape()
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

/// 检测当前 macOS 运行时是否支持创建 `CGVirtualDisplay` 虚拟显示器（纯只读查询，零副作用、零 TCC 弹窗）。
///
/// 非 macOS 平台固定返回 `false`。
pub fn is_virtual_display_supported() -> bool {
    #[cfg(target_os = "macos")]
    {
        ffi::privacy_and_virtual::is_virtual_display_supported()
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

/// 创建一个 macOS 虚拟显示器。
pub fn create_virtual_display(
    width: u32,
    height: u32,
    hidpi: bool,
) -> Result<OnlineDisplayInfo, String> {
    #[cfg(target_os = "macos")]
    {
        ffi::privacy_and_virtual::create_virtual_display(width, height, hidpi).map(|d| {
            OnlineDisplayInfo {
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

/// 创建一个指定刷新率的 macOS 虚拟显示器（不支持目标刷新率时自动回退 60Hz）。
pub fn create_virtual_display_with_refresh(
    width: u32,
    height: u32,
    hidpi: bool,
    refresh_hz: f64,
) -> Result<OnlineDisplayInfo, String> {
    #[cfg(target_os = "macos")]
    {
        ffi::privacy_and_virtual::create_virtual_display_with_refresh(
            width,
            height,
            hidpi,
            Some(refresh_hz),
        )
        .map(|d| OnlineDisplayInfo {
            id: d.id,
            name: d.name,
            width: d.width,
            height: d.height,
            origin_x: d.origin_x,
            origin_y: d.origin_y,
            is_main: d.is_main,
            is_virtual: d.is_virtual,
        })
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (width, height, hidpi, refresh_hz);
        Err("virtual display is only supported on macOS".to_string())
    }
}

/// 销毁指定的虚拟显示器。
pub fn destroy_virtual_display(display_id: u32) -> bool {
    #[cfg(target_os = "macos")]
    {
        ffi::privacy_and_virtual::destroy_virtual_display(display_id)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = display_id;
        false
    }
}

/// 销毁本进程创建的全部虚拟显示器（幂等）。
pub fn destroy_all_virtual_displays() {
    #[cfg(target_os = "macos")]
    {
        ffi::privacy_and_virtual::destroy_all_virtual_displays();
    }
}

/// 立即清空单窗采集流复用的 400ms `SCShareableContent` 缓存（窗口跨物理屏/虚拟屏迁移后调用，防止命中旧 1× 快照）。
///
/// 非 macOS 平台为零开销空操作。
pub fn invalidate_window_shareable_content_cache() {
    #[cfg(target_os = "macos")]
    {
        ffi::window_stream::invalidate_shareable_content_cache();
    }
}

/// 从已采集的 `CVPixelBuffer` 读取左上角最多 `max_w × max_h` 像素的 Y 平面亮度切片（仅 `bench-metrics`）。
///
/// 返回 `(实际宽, 实际高, 连续 Y 字节)`；非 `CVPixelBuffer` 纹理返回显式错误。
#[cfg(all(target_os = "macos", feature = "bench-metrics"))]
pub fn read_pixel_buffer_y_region(
    frame: &rc_capture::CapturedFrame,
    max_w: usize,
    max_h: usize,
) -> Result<(usize, usize, Vec<u8>), String> {
    match &frame.texture {
        rc_capture::FrameTexture::CVPixelBuffer(ptr) => {
            ffi::read_pixel_buffer_y_region(ptr.cast_const(), max_w, max_h)
        }
        other => Err(format!(
            "仅支持 CVPixelBuffer 纹理读取 Y 平面，实际收到: {other:?}"
        )),
    }
}

/// 采集端统一输出的色彩空间名称（与渲染端 `CAMetalLayer` 的 `kCGColorSpaceSRGB` 严格同源）。
pub const CAPTURE_COLOR_SPACE_NAME: &str = "kCGColorSpaceSRGB";

#[cfg(target_os = "macos")]
pub use ffi::{SckColorConfigSnapshot, SckColorConfigSnapshots};

/// 读取全屏与单窗 `SCStreamConfiguration` 的只读色彩配置快照（供跨 crate 诊断与契约校验）。
///
/// 仅构造配置对象并读回属性，不启动采集流、不触发 macOS 屏幕录制权限弹窗。
#[cfg(target_os = "macos")]
pub fn inspect_sck_color_config_snapshots() -> SckColorConfigSnapshots {
    ffi::inspect_sck_color_config_snapshots()
}

#[cfg(test)]
mod tests;
