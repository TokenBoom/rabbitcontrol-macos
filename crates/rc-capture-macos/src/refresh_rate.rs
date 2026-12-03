//! 显示器最高刷新率 5 级同步降级链的纯逻辑判定与归一化辅助。
//!
//! 全部函数均无 `unsafe`、无平台依赖，供 macOS FFI 层与跨平台离线单测共用。

/// 刷新率归一化下界（Hz）。
pub const MIN_REFRESH_HZ: u32 = 24;

/// 刷新率归一化上界（Hz）。
pub const MAX_REFRESH_HZ: u32 = 380;

/// 5 级降级链全链路失败时的安全兜底刷新率（Hz，绝不返回 `None` 误回退到 380fps）。
pub const SAFE_FALLBACK_REFRESH_HZ: u32 = 60;

/// CoreVideo `<CoreVideo/CVBase.h>` 中 `kCVTimeIsIndefinite` 标志位（`1 << 0`）。
pub const K_CV_TIME_IS_INDEFINITE: i32 = 1 << 0;

/// CoreVideo `CVTime` C ABI 布局（对应 `<CoreVideo/CVBase.h>`）。
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CvTime {
    /// 分子（时钟滴答数，`int64_t timeValue`）。
    pub time_value: i64,
    /// 分母（每秒滴答数，`int32_t timeScale`）。
    pub time_scale: i32,
    /// 标志位（`int32_t flags`，包含 [`K_CV_TIME_IS_INDEFINITE`]）。
    pub flags: i32,
}

/// 将浮点刷新率（Hz）校验并归一化为 `24..=380` 整数；非有限值或 `< 24.0` 返回 `None`。
pub(crate) fn normalize_refresh_hz_f64(raw_hz: f64) -> Option<u32> {
    if !raw_hz.is_finite() || raw_hz < f64::from(MIN_REFRESH_HZ) {
        return None;
    }
    let rounded = raw_hz.round();
    if !rounded.is_finite() || rounded < f64::from(MIN_REFRESH_HZ) {
        return None;
    }
    Some(rounded.clamp(f64::from(MIN_REFRESH_HZ), f64::from(MAX_REFRESH_HZ)) as u32)
}

/// 将整型刷新率（Hz）校验并归一化为 `24..=380`；小于 `24` 返回 `None`。
pub(crate) fn normalize_refresh_hz_u32(hz: u32) -> Option<u32> {
    (hz >= MIN_REFRESH_HZ).then(|| hz.clamp(MIN_REFRESH_HZ, MAX_REFRESH_HZ))
}

/// 从 CoreVideo `CVDisplayLinkGetNominalOutputVideoRefreshPeriod` 返回的 `CVTime` 推导刷新率（Hz）。
pub(crate) fn refresh_hz_from_cv_time(period: CvTime) -> Option<u32> {
    if (period.flags & K_CV_TIME_IS_INDEFINITE) != 0
        || period.time_value <= 0
        || period.time_scale <= 0
    {
        return None;
    }
    let hz = f64::from(period.time_scale) / (period.time_value as f64);
    normalize_refresh_hz_f64(hz)
}

/// 从匹配当前逻辑尺寸的所有显示模式刷新率中挑选合法最大值（`24..=380`）。
pub(crate) fn max_refresh_hz_from_modes(rates: &[f64]) -> Option<u32> {
    rates
        .iter()
        .copied()
        .filter_map(normalize_refresh_hz_f64)
        .max()
}

/// 5 级同步显示器刷新率降级链（纯函数，便于离线全覆盖单测）：
///
/// 1. **Tier 1**：当前 `CGDisplayModeGetRefreshRate`（有限且 `>= 24.0`，四舍五入并钳位 `24..=380`）；
/// 2. **Tier 2**：本进程持有的虚拟显示器 `HeldVirtualDisplay` 实际激活刷新率（`>= 24`，钳位 `24..=380`）；
/// 3. **Tier 3**：CoreVideo `CVDisplayLinkGetNominalOutputVideoRefreshPeriod` 名义帧周期推导刷新率；
/// 4. **Tier 4**：`CGDisplayCopyAllDisplayModes` 中与当前逻辑尺寸一致模式的最大合法刷新率；
/// 5. **Tier 5**：安全兜底 `60` Hz（[`SAFE_FALLBACK_REFRESH_HZ`]）。
pub fn resolve_refresh_hz_fallback(
    current_mode_hz: Option<f64>,
    virtual_display_hz: Option<u32>,
    cv_nominal_period: Option<CvTime>,
    matching_mode_rates: &[f64],
) -> u32 {
    if let Some(hz) = current_mode_hz.and_then(normalize_refresh_hz_f64) {
        return hz;
    }
    if let Some(hz) = virtual_display_hz.and_then(normalize_refresh_hz_u32) {
        return hz;
    }
    if let Some(hz) = cv_nominal_period.and_then(refresh_hz_from_cv_time) {
        return hz;
    }
    if let Some(hz) = max_refresh_hz_from_modes(matching_mode_rates) {
        return hz;
    }
    SAFE_FALLBACK_REFRESH_HZ
}
