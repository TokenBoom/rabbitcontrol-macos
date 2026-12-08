//! ScreenCaptureKit 色彩空间与 YCbCr 矩阵统一配置与只读诊断快照辅助（Issue #23）。
//!
//! 集中收口全屏采集（[`super::make_configuration`]）与单窗采集（[`super::window_stream::make_window_configuration`]）
//! 对 `SCStreamConfiguration::colorSpaceName` 与 `colorMatrix` 的读写操作，避免两端色彩配置漂移。

use std::ptr::null;

use objc2::rc::Retained;
use objc2_core_foundation::CFString;
use objc2_screen_capture_kit::SCStreamConfiguration;
use rc_types::Resolution;

use crate::window_sck::shadow_crop::WindowCaptureKind;

use super::{make_configuration, raw, window_stream::make_window_configuration};

/// 单份 `SCStreamConfiguration` 的只读色彩配置快照（供跨 crate 诊断与契约校验）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SckColorConfigSnapshot {
    /// 读回的 `SCStreamConfiguration::colorSpaceName`（未设置时为 `None`）。
    pub color_space_name: Option<String>,
    /// 读回的 `SCStreamConfiguration::colorMatrix`（未设置时为 `None`）。
    pub color_matrix: Option<String>,
}

/// 全屏与全部单窗类别采集配置的色彩快照汇总。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SckColorConfigSnapshots {
    /// 全屏桌面采集配置快照（`'420v'`）。
    pub fullscreen: SckColorConfigSnapshot,
    /// 普通应用窗口采集配置快照（`'420v'`）。
    pub normal_window: SckColorConfigSnapshot,
    /// 自定义浮动弹窗首帧采集配置快照（`32BGRA`）。
    pub custom_popover: SckColorConfigSnapshot,
    /// 原生菜单弹窗首帧采集配置快照（`32BGRA`）。
    pub native_menu: SckColorConfigSnapshot,
}

/// 为 `SCStreamConfiguration` 显式绑定 sRGB 输出色彩空间（与渲染端 `CAMetalLayer` 及 QOI 静帧补帧同源）。
pub(super) fn configure_srgb_colorspace(config: &SCStreamConfiguration) {
    // SAFETY: 纯属性 setter；`kCGColorSpaceSRGB` 为 CoreGraphics 只读静态 CFString 常量。
    unsafe {
        if let Some(srgb) = raw::kCGColorSpaceSRGB {
            config.setColorSpaceName(srgb);
        }
    }
}

/// 为 `'420v'` / `'420f'` NV12 采集配置显式绑定 BT.709 YCbCr 转换矩阵（符合 Apple `SCStream.h` 规范）。
pub(super) fn configure_bt709_ycbcr_matrix(config: &SCStreamConfiguration) {
    // SAFETY: 纯属性 setter；`kCGDisplayStreamYCbCrMatrix_ITU_R_709_2` 为 CoreGraphics 只读静态 CFString 常量。
    unsafe {
        if let Some(bt709) = raw::kCGDisplayStreamYCbCrMatrix_ITU_R_709_2 {
            config.setColorMatrix(bt709);
        }
    }
}

/// 清除 `SCStreamConfiguration::colorMatrix`（切回 `32BGRA` 像素格式或回滚时复归默认 `NULL`）。
pub(super) fn clear_color_matrix(config: &SCStreamConfiguration) {
    // SAFETY: `SCStreamConfiguration.colorMatrix` 为 `@property(nonatomic, assign) CFStringRef`，
    // 传入 `NULL` 等价于未配置 YCbCr 矩阵（`32BGRA` 模式的合法默认状态）。
    unsafe {
        let _: () = objc2::msg_send![config, setColorMatrix: null::<CFString>()];
    }
}

/// 读取 `SCStreamConfiguration::colorMatrix` 的原始 `CFStringRef` 指针（供配置切换失败回滚配对恢复）。
pub(super) fn read_raw_color_matrix(config: &SCStreamConfiguration) -> *const CFString {
    // SAFETY: `config` 为有效 `SCStreamConfiguration`，`colorMatrix` 为只读 `assign` 属性，
    // 本模块仅写入 `NULL` 或 `'static` CoreGraphics 静态常量，返回指针在进程生命周期内有效。
    unsafe { objc2::msg_send![config, colorMatrix] }
}

/// 恢复此前通过 [`read_raw_color_matrix`] 快照的原始 `colorMatrix` 指针（`NULL` 或 `'static` 常量）。
pub(super) fn restore_raw_color_matrix(
    config: &SCStreamConfiguration,
    raw_matrix: *const CFString,
) {
    // SAFETY: `raw_matrix` 来自同一配置对象通过 `read_raw_color_matrix` 保存的 `NULL` 或 `'static`
    // CoreGraphics 只读常量指针，满足 `setColorMatrix:` 对 `assign` `CFStringRef` 的生命周期要求。
    unsafe {
        let _: () = objc2::msg_send![config, setColorMatrix: raw_matrix];
    }
}

/// 安全读回 `SCStreamConfiguration::colorSpaceName`（属性默认 `NULL` 时返回 `None`，避免 `objc2` 非空解包 panic）。
pub(super) fn read_config_color_space_name(config: &SCStreamConfiguration) -> Option<String> {
    // SAFETY: `config` 为有效 `SCStreamConfiguration`；`colorSpaceName` 为 `assign` 属性且本模块仅写入
    // `NULL` 或 `'static` CoreGraphics 常量，不会悬垂；`objc2` `NoneFamily` 对非空返回值执行 retain 并由 `Retained::drop` 配平释放。
    let raw_name: Option<Retained<CFString>> = unsafe { objc2::msg_send![config, colorSpaceName] };
    raw_name.map(|s| s.to_string())
}

/// 安全读回 `SCStreamConfiguration::colorMatrix`（属性默认 `NULL` 时返回 `None`，避免 `objc2` 非空解包 panic）。
pub(super) fn read_config_color_matrix(config: &SCStreamConfiguration) -> Option<String> {
    // SAFETY: `config` 为有效 `SCStreamConfiguration`；`colorMatrix` 为 `assign` 属性且本模块仅写入
    // `NULL` 或 `'static` CoreGraphics 常量，不会悬垂；`objc2` `NoneFamily` 对非空返回值执行 retain 并由 `Retained::drop` 配平释放。
    let raw_matrix: Option<Retained<CFString>> = unsafe { objc2::msg_send![config, colorMatrix] };
    raw_matrix.map(|s| s.to_string())
}

fn snapshot_config(config: &SCStreamConfiguration) -> SckColorConfigSnapshot {
    SckColorConfigSnapshot {
        color_space_name: read_config_color_space_name(config),
        color_matrix: read_config_color_matrix(config),
    }
}

/// 构造默认参数下的全屏与单窗 `SCStreamConfiguration` 并返回只读色彩快照（不启动采集流、不触发 TCC 权限）。
pub(crate) fn inspect_sck_color_config_snapshots() -> SckColorConfigSnapshots {
    let res = Resolution::new(1920, 1080);
    SckColorConfigSnapshots {
        fullscreen: snapshot_config(&make_configuration(res, 60, false)),
        normal_window: snapshot_config(&make_window_configuration(
            res,
            60,
            WindowCaptureKind::Normal,
        )),
        custom_popover: snapshot_config(&make_window_configuration(
            res,
            60,
            WindowCaptureKind::CustomPopover,
        )),
        native_menu: snapshot_config(&make_window_configuration(
            res,
            60,
            WindowCaptureKind::NativeMenu,
        )),
    }
}
