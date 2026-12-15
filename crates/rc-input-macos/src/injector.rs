//! 输入注入器（仅 macOS）。
//!
//! [`Injector`] = 权限预检 + 坐标钳制 + 投递。泛型 [`EventPoster`] 让
//! 未授权环境（CI、单测）也能用假投递器验证全部逻辑，只有真投递
//! （`#[ignore]` 的 [`inject_moves_cursor`]）需要辅助功能授权。

use crate::error::InputError;
use crate::event::InputEvent;
use crate::ffi::CgPoster;
use crate::plan::{self, EventPoster, ScreenBounds};

/// 把远控端输入事件注入本机的注入器。
///
/// # 权限前置（T12 M2）
/// `CGEventPost` 未授权时**静默丢弃事件**（不报错）。因此 [`Injector::new`]
/// 构造时先 `AXIsProcessTrusted()` 预检，未授权返回 [`InputError::NotTrusted`]
/// （附系统设置路径），绝不静默失败。授权在系统设置里打开后**必须重启
/// 进程**才生效（macOS 限制，T12 M4）。
///
/// # 用法
/// ```no_run
/// # fn demo() -> Result<(), rc_input_macos::InputError> {
/// let mut inj = rc_input_macos::Injector::new()?;
/// inj.inject(rc_input_macos::InputEvent::PointerMove { x: 100.0, y: 100.0 })?;
/// # Ok(())
/// # }
/// ```
pub struct Injector<P: EventPoster = CgPoster> {
    poster: P,
    screen: ScreenBounds,
}

impl Injector<CgPoster> {
    /// 生产构造：辅助功能预检 → `CGEventSource`（Private 独立状态表）→
    /// 屏幕联合边界。
    ///
    /// 未授权时立即返回 [`InputError::NotTrusted`]，不会创建任何 CG 资源。
    pub fn new() -> Result<Self, InputError> {
        if !crate::ffi::ax_is_process_trusted() {
            return Err(InputError::NotTrusted);
        }
        let poster = CgPoster::new()?;
        let screen = crate::ffi::screen_bounds();
        Ok(Self { poster, screen })
    }

    /// 生产构造（主显示器模式）：辅助功能预检 → `CGEventSource`（Private 独立状态表）→
    /// 主显示器边界（`CGDisplay::main().bounds()`）。
    ///
    /// 与 `rc-capture-macos` 默认采集主显示器（`display = 0`）严格对齐，多显示器下
    /// 不会把主屏归一化坐标映射到包含副屏的联合边界。
    pub fn for_main_display() -> Result<Self, InputError> {
        if !crate::ffi::ax_is_process_trusted() {
            return Err(InputError::NotTrusted);
        }
        let poster = CgPoster::new()?;
        let screen = crate::ffi::main_display_bounds();
        Ok(Self { poster, screen })
    }
}

impl<P: EventPoster> Injector<P> {
    /// 显式组装（测试 / 上层已自行检测过授权时用）。
    ///
    /// `trusted = false` 时立即返回 [`InputError::NotTrusted`]——这是
    /// 未授权错误路径的可测入口：不创建 CG 资源、不投递任何事件。
    pub fn from_parts(poster: P, screen: ScreenBounds, trusted: bool) -> Result<Self, InputError> {
        if !trusted {
            return Err(InputError::NotTrusted);
        }
        Ok(Self { poster, screen })
    }

    /// 当前使用的屏幕边界（坐标钳制依据，构造时采样）。
    ///
    /// 注意：热插拔显示器后边界可能过期，上层应重建注入器或调用 [`Self::set_screen_bounds`]。
    pub fn screen_bounds(&self) -> ScreenBounds {
        self.screen
    }

    /// 更新坐标钳制使用的屏幕边界（例如分辨率动态切换后）。
    pub fn set_screen_bounds(&mut self, bounds: ScreenBounds) {
        self.screen = bounds;
    }

    /// 查询底层投递器报告的当前真实光标全局坐标（若可用）。
    pub(crate) fn current_cursor_position(&self) -> Option<(f64, f64)> {
        self.poster.current_cursor_position()
    }

    /// 注入一条输入事件：翻译（坐标钳制 + 滚动取整 + 键码映射）→ 投递。
    pub fn inject(&mut self, event: InputEvent) -> Result<(), InputError> {
        let planned = plan::plan(&event, self.screen)?;
        self.poster.post(&planned)
    }

    /// 直接注入 UTF-8 Unicode 文本（供控制端本地 IME 直打）。
    ///
    /// 按最多 16 个 UTF-16 code units 且严守有效码点边界分片（绝不劈开 4 字节 Emoji 的
    /// surrogate pair），每片构造 `virtualKey = 0` 的 keyDown + keyUp 并通过
    /// `CGEventKeyboardSetUnicodeString` 投递。
    pub fn inject_unicode_text(&mut self, text: &str) -> Result<(), InputError> {
        for chunk in plan::split_utf16_chunks(text, plan::MAX_CG_UNICODE_UTF16_UNITS) {
            self.poster.post_unicode_utf16_chunk(&chunk)?;
        }
        Ok(())
    }

    /// 幂等对齐或查询被控端 CapsLock 状态（透传至底层 [`EventPoster::sync_caps_lock`]）。
    pub fn sync_caps_lock(&mut self, enabled: Option<bool>) -> Result<Option<bool>, InputError> {
        self.poster.sync_caps_lock(enabled)
    }

    /// 释放当前保持按下的全部鼠标键、普通键与瞬时修饰键（绝不重置 `CapsLock`）。
    pub fn release_all_held(&mut self) -> Result<(), InputError> {
        self.poster.release_all_held()
    }
}

#[cfg(test)]
#[path = "injector_tests.rs"]
mod tests;
