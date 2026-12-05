//! macOS 私有符号绝对路径安全加载与 CGS Space 查询封装（红队 M-P1-4）。
//!
//! 本模块借鉴并改写自 MIT 协议项目 OpenUU（`Copyright (c) 2026 onekb`），
//! 并针对 Hardened Runtime Library Validation 与无头/单测环境做了加固：
//! - 全部 `dlopen` 严格使用绝对系统框架路径，优先 `RTLD_LAZY | RTLD_NOLOAD`，
//!   回退 `RTLD_LAZY | RTLD_LOCAL`；
//! - 所有 CGS 调用强制守卫 `cid != 0` 且在 `cfg(test)` 或无 WindowServer 会话时
//!   直接安全降级为 `None`/空集合，绝不发生 `SIGSEGV`；
//! - 每个私有符号缺失时均向调用方返回 `None`/`false`，交由公开 API 路径降级处理。

#![allow(unsafe_code)]
#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::undocumented_unsafe_blocks)]
#![deny(missing_docs)]

use std::collections::HashSet;

#[cfg(target_os = "macos")]
#[path = "private_apis_macos.rs"]
mod imp;

/// SkyLight 私有框架绝对路径（兼容 Hardened Runtime Library Validation）。
pub const SKYLIGHT_FRAMEWORK_PATH: &str =
    "/System/Library/PrivateFrameworks/SkyLight.framework/SkyLight";

/// ApplicationServices 系统框架绝对路径。
pub const APPLICATION_SERVICES_FRAMEWORK_PATH: &str =
    "/System/Library/Frameworks/ApplicationServices.framework/ApplicationServices";

/// CoreGraphics 系统框架绝对路径。
pub const CORE_GRAPHICS_FRAMEWORK_PATH: &str =
    "/System/Library/Frameworks/CoreGraphics.framework/CoreGraphics";

/// `_SLPSSetFrontProcessWithOptions` 用户主动触发标志（`kCPSUserGenerated`）。
pub const K_CPS_USER_GENERATED: u32 = 0x200;

/// CGS `CGSCopySpacesForWindows` 全空间查询掩码（`kCGSAllSpacesMask`）。
pub const K_CGS_ALL_SPACES_MASK: i32 = 0x7;

/// macOS Managed Space 类型：全屏 Space（`type == 4`）。
pub const K_CGS_FULL_SCREEN_SPACE_TYPE: i64 = 4;

/// 私有符号可用性探测摘要（供诊断与单测验证）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PrivateApiAvailability {
    /// `_AXUIElementGetWindow` 是否成功加载。
    pub ax_get_window: bool,
    /// `GetProcessForPID` + `_SLPSSetFrontProcessWithOptions` 是否成功加载。
    pub slps_front_process: bool,
    /// `CGSMainConnectionID` + `CGSCopyManagedDisplaySpaces` + `CGSCopySpacesForWindows` 是否成功加载。
    pub cgs_spaces: bool,
    /// 当前进程环境是否允许发起 CGS WindowServer RPC（`cfg(test)` 与无图形会话下为 `false`）。
    pub cgs_calls_allowed: bool,
}

/// 单个 Managed Space 条目（用于纯 Rust 解析与单测验证）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedSpaceEntry {
    /// Space ID（`ManagedSpaceID`）。
    pub space_id: u64,
    /// Space 类型（`4` 表示全屏 Space）。
    pub space_type: i64,
}

/// 单个显示器的 Managed Spaces 描述（用于纯 Rust 快照构建）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplaySpacesDescriptor {
    /// 当前激活 Space ID。
    pub current_space_id: Option<u64>,
    /// 该显示器关联的全部 Space 列表。
    pub spaces: Vec<ManagedSpaceEntry>,
}

/// WindowServer Managed Spaces 快照。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpaceSnapshot {
    /// CGS 主连接 ID（始终保证非零）。
    pub connection_id: u32,
    /// 当前处于激活状态的 Space ID 集合。
    pub active_space_ids: HashSet<u64>,
    /// 当前处于非激活状态的 Space ID 集合（含其他桌面与全屏 Space）。
    pub inactive_space_ids: HashSet<u64>,
    /// 全部全屏 Space ID 集合（`type == 4`）。
    pub full_screen_space_ids: HashSet<u64>,
}

impl SpaceSnapshot {
    /// 从已解析的显示器 Space 描述构造 [`SpaceSnapshot`]；若 `connection_id == 0` 返回 `None`。
    #[must_use]
    pub fn from_descriptors(
        connection_id: u32,
        displays: &[DisplaySpacesDescriptor],
    ) -> Option<Self> {
        if connection_id == 0 {
            return None;
        }
        let mut active = HashSet::new();
        let mut all = HashSet::new();
        let mut full_screen = HashSet::new();

        for disp in displays {
            if let Some(cur) = disp.current_space_id {
                if cur != 0 {
                    active.insert(cur);
                }
            }
            for sp in &disp.spaces {
                if sp.space_id != 0 {
                    all.insert(sp.space_id);
                    if sp.space_type == K_CGS_FULL_SCREEN_SPACE_TYPE {
                        full_screen.insert(sp.space_id);
                    }
                }
            }
        }
        let inactive = all.difference(&active).copied().collect();
        Some(Self {
            connection_id,
            active_space_ids: active,
            inactive_space_ids: inactive,
            full_screen_space_ids: full_screen,
        })
    }

    /// 严格判定窗口是否位于非激活 Space；`spaces == []` 的幽灵/缓冲池窗口恒返回 `false`。
    #[must_use]
    pub fn is_window_off_space(&self, window_spaces: &HashSet<u64>) -> bool {
        if window_spaces.is_empty() {
            return false;
        }
        window_spaces
            .iter()
            .any(|id| self.inactive_space_ids.contains(id))
    }

    /// 判定窗口是否仅存在于全屏 Space 中（`spaces` 非空且全部属于 `full_screen_space_ids`）。
    #[must_use]
    pub fn is_window_full_screen_only(&self, window_spaces: &HashSet<u64>) -> bool {
        !window_spaces.is_empty()
            && window_spaces
                .iter()
                .all(|id| self.full_screen_space_ids.contains(id))
    }

    /// 判定窗口是否出现在当前激活 Space 上；`spaces == []` 恒返回 `false`。
    #[must_use]
    pub fn is_window_on_active_space(&self, window_spaces: &HashSet<u64>) -> bool {
        if window_spaces.is_empty() {
            return false;
        }
        window_spaces
            .iter()
            .any(|id| self.active_space_ids.contains(id))
    }
}

/// 校验动态库加载路径是否为绝对路径（Hardened Runtime 防路径劫持守卫）。
#[must_use]
pub fn is_valid_absolute_framework_path(path: &str) -> bool {
    path.starts_with("/System/Library/")
        && !path.contains("..")
        && !path.contains('\0')
        && path.len() > "/System/Library/".len()
}

/// 探测私有符号与 CGS 环境可用性（纯只读、无副作用）。
#[must_use]
pub fn probe_private_api_availability() -> PrivateApiAvailability {
    #[cfg(target_os = "macos")]
    {
        imp::availability()
    }
    #[cfg(not(target_os = "macos"))]
    {
        PrivateApiAvailability::default()
    }
}

/// 通过 `_AXUIElementGetWindow` 提取 `AXUIElementRef` 对应的 `CGWindowID`；符号缺失或失败返回 `None`。
///
/// # Safety
/// 当 `element` 非空时，调用方必须保证它指向有效的 `AXUIElementRef`。
#[cfg(target_os = "macos")]
pub unsafe fn ax_element_window_id(element: *const std::ffi::c_void) -> Option<u32> {
    imp::ax_element_window_id(element)
}

/// 通过 `GetProcessForPID` + `_SLPSSetFrontProcessWithOptions(..., 0x200)` 强制前台激活指定进程与窗口。
///
/// 不可用或失败时返回 `false`，调用方应回退至公开 `NSRunningApplication::activate` + `AXFrontmost`。
#[must_use]
pub fn set_front_process_with_options(pid: i32, window_id: u32) -> bool {
    #[cfg(target_os = "macos")]
    {
        imp::set_front_process_with_options(pid, window_id)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (pid, window_id);
        false
    }
}

/// 获取当前 WindowServer Managed Spaces 快照（强守卫 `cid != 0`，`cfg(test)` 与无头环境返回 `None`）。
#[must_use]
pub fn current_space_snapshot() -> Option<SpaceSnapshot> {
    #[cfg(target_os = "macos")]
    {
        imp::current_space_snapshot()
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

/// 查询指定窗口当前所属的 Managed Space ID 集合（强守卫 `window_id != 0 && connection_id != 0`）。
#[must_use]
pub fn space_ids_for_window(window_id: u32, connection_id: u32) -> HashSet<u64> {
    #[cfg(target_os = "macos")]
    {
        imp::space_ids_for_window(window_id, connection_id)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (window_id, connection_id);
        HashSet::new()
    }
}
