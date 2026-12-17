//! 主屏 `CVDisplayLink` 锁相节拍器（仅 `window-bench` feature，不进入默认发布构建）。
//!
//! 供 `tests/bench_target.rs` 在 `Mode::Anim` 下对齐主屏真实硬件 VSync 边沿，
//! 消除软件睡眠时钟与显示器扫描周期之间的相位拍频（S3 120Hz 108fps 滑拍问题）。
//!
//! # 生命周期与线程安全（防 UAF / 防 ABBA 死锁）
//! - 绑定主屏：`CVDisplayLinkCreateWithCGDisplay(CGMainDisplayID(), ...)`，避免多屏
//!   `CreateWithActiveCGDisplays` 绑定到未知外接屏；
//! - 回调上下文通过 `Arc::into_raw` 传入，仅在 `CVDisplayLinkSetOutputCallback == 0`
//!   成功后由 [`DisplayLinkPacer`] 持有（失败立刻 `Arc::from_raw` 回收）；
//! - 回调仅持内部短锁递增单调计数并 `Condvar::notify_all()`，无 panic（poison-safe）；
//! - `Drop` 严格遵循**绝不持回调锁**调用 `CVDisplayLinkStop` → `CVDisplayLinkRelease`
//!   → `Arc::from_raw` 回收顺序。

use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

type CvDisplayLinkOutputCallback = unsafe extern "C" fn(
    display_link: *mut c_void,
    in_now: *const c_void,
    in_output_time: *const c_void,
    flags_in: u64,
    flags_out: *mut u64,
    user_info: *mut c_void,
) -> i32;

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGMainDisplayID() -> u32;
}

#[link(name = "CoreVideo", kind = "framework")]
extern "C" {
    fn CVDisplayLinkCreateWithCGDisplay(display_id: u32, display_link_out: *mut *mut c_void)
        -> i32;
    fn CVDisplayLinkSetOutputCallback(
        display_link: *mut c_void,
        callback: CvDisplayLinkOutputCallback,
        user_info: *mut c_void,
    ) -> i32;
    fn CVDisplayLinkStart(display_link: *mut c_void) -> i32;
    fn CVDisplayLinkStop(display_link: *mut c_void) -> i32;
    fn CVDisplayLinkRelease(display_link: *mut c_void);
}

#[derive(Default)]
struct CallbackState {
    tick: Mutex<u64>,
    cvar: Condvar,
}

/// CoreVideo 高优先级线程上的 VSync 回调。
///
/// 严禁在 `extern "C"` 边界内 panic 或调用任何重型阻塞逻辑。
unsafe extern "C" fn display_link_callback(
    _display_link: *mut c_void,
    _in_now: *const c_void,
    _in_output_time: *const c_void,
    _flags_in: u64,
    _flags_out: *mut u64,
    user_info: *mut c_void,
) -> i32 {
    if user_info.is_null() {
        return 0;
    }
    // SAFETY: `user_info` 是 `DisplayLinkPacer::new_main_display` 通过 `Arc::into_raw`
    // 构造的合法指针；`DisplayLinkPacer::drop` 严格先完成 `CVDisplayLinkStop` 与
    // `CVDisplayLinkRelease`（确保不会再有并发或后续回调）后才调用 `Arc::from_raw` 回收。
    // 回调体内仅使用 poison-safe `lock` 与 `wrapping_add`，绝不会 unwind 跨越 FFI 边界。
    let ctx = unsafe { &*(user_info as *const CallbackState) };
    let mut tick = ctx.tick.lock().unwrap_or_else(|e| e.into_inner());
    *tick = tick.wrapping_add(1);
    ctx.cvar.notify_all();
    0
}

/// 绑定主屏的 `CVDisplayLink` 锁相节拍器。
pub struct DisplayLinkPacer {
    link: NonNull<c_void>,
    ctx: Arc<CallbackState>,
    ctx_raw: *const CallbackState,
    started: bool,
    last_seen: AtomicU64,
}

// SAFETY: `CVDisplayLink` API（Start/Stop/Release）由 CoreVideo 保证线程安全；
// `ctx` 为 `Arc<CallbackState>`、`ctx_raw` 仅在 `Drop` 回收、`last_seen` 为原子变量，
// 因而整体所有权可安全跨线程移交（`Send`）。
unsafe impl Send for DisplayLinkPacer {}

impl DisplayLinkPacer {
    /// 创建绑定到主显示器（`CGMainDisplayID()`）的 `CVDisplayLink` 节拍器（初始未启动）。
    pub fn new_main_display() -> Result<Self, String> {
        // SAFETY: `CGMainDisplayID` 无前置条件，返回当前主显示器 ID（无头环境下可能为 0）。
        let display_id = unsafe { CGMainDisplayID() };
        if display_id == 0 {
            return Err("CGMainDisplayID 返回 0（无可用主显示器）".to_string());
        }

        let mut raw_link: *mut c_void = std::ptr::null_mut();
        // SAFETY: `raw_link` 是有效可写栈指针，成功后 CoreVideo 返回 +1 拥有权的 `CVDisplayLinkRef`。
        let ret = unsafe { CVDisplayLinkCreateWithCGDisplay(display_id, &mut raw_link) };
        if ret != 0 {
            return Err(format!(
                "CVDisplayLinkCreateWithCGDisplay(display={display_id}) 失败: CVReturn={ret}"
            ));
        }
        let Some(link) = NonNull::new(raw_link) else {
            return Err("CVDisplayLinkCreateWithCGDisplay 返回空句柄".to_string());
        };

        let ctx = Arc::new(CallbackState::default());
        let ctx_raw = Arc::into_raw(Arc::clone(&ctx));

        // SAFETY: `link` 为刚创建的合法 `CVDisplayLinkRef`；`display_link_callback` 符合
        // `CVDisplayLinkOutputCallback` ABI；`ctx_raw` 拥有 1 份强引用，若本调用失败立刻回收。
        let cb_ret = unsafe {
            CVDisplayLinkSetOutputCallback(
                link.as_ptr(),
                display_link_callback,
                ctx_raw as *mut c_void,
            )
        };
        if cb_ret != 0 {
            // SAFETY: 注册回调失败，CoreVideo 不会调用 `display_link_callback`，立刻配平回收。
            unsafe {
                drop(Arc::from_raw(ctx_raw));
                CVDisplayLinkRelease(link.as_ptr());
            }
            return Err(format!(
                "CVDisplayLinkSetOutputCallback 失败: CVReturn={cb_ret}"
            ));
        }

        Ok(Self {
            link,
            ctx,
            ctx_raw,
            started: false,
            last_seen: AtomicU64::new(0),
        })
    }

    /// 启动 `CVDisplayLink` 硬件 VSync 回调。
    pub fn start(&mut self) -> Result<(), String> {
        if self.started {
            return Ok(());
        }
        // SAFETY: `self.link` 为合法存活的 `CVDisplayLinkRef`，且回调已注册。
        let ret = unsafe { CVDisplayLinkStart(self.link.as_ptr()) };
        if ret != 0 {
            return Err(format!("CVDisplayLinkStart 失败: CVReturn={ret}"));
        }
        self.started = true;
        Ok(())
    }

    /// 停止 `CVDisplayLink` 硬件 VSync 回调（幂等；绝不持回调锁调用）。
    pub fn stop(&mut self) {
        if !self.started {
            return;
        }
        // SAFETY: `self.link` 合法有效，且本方法不持有 `self.ctx.tick` 锁，避免与回调线程 ABBA 死锁。
        unsafe {
            CVDisplayLinkStop(self.link.as_ptr());
        }
        self.started = false;
    }

    /// 将本地已消费游标对齐到当前最新 tick，便于在预热结束后从下一次新鲜 VSync 边沿起步。
    pub fn sync_tick(&self) {
        let current = *self.ctx.tick.lock().unwrap_or_else(|e| e.into_inner());
        self.last_seen.store(current, Ordering::Relaxed);
    }

    /// 有界等待下一次 VSync tick；超时或未启动返回 `None`（防止无头 macOS VM 永久阻塞）。
    pub fn wait_tick(&self, timeout: Duration) -> Option<u64> {
        if !self.started {
            return None;
        }
        let deadline = Instant::now() + timeout;
        let mut guard = self.ctx.tick.lock().unwrap_or_else(|e| e.into_inner());
        let seen = self.last_seen.load(Ordering::Relaxed);
        while *guard == seen {
            let rem = deadline.checked_duration_since(Instant::now())?;
            if rem.is_zero() {
                return None;
            }
            let (g, wait_res) = self
                .ctx
                .cvar
                .wait_timeout(guard, rem)
                .unwrap_or_else(|e| e.into_inner());
            guard = g;
            if *guard != seen {
                break;
            }
            if wait_res.timed_out() {
                return None;
            }
        }
        let current = *guard;
        self.last_seen.store(current, Ordering::Relaxed);
        Some(current)
    }
}

impl Drop for DisplayLinkPacer {
    fn drop(&mut self) {
        // 严格顺序（全程绝不持 `self.ctx.tick` 锁）：
        // 1. Stop（等待任何在途回调彻底退出）；
        // 2. Release（释放 CoreVideo 对象）；
        // 3. `Arc::from_raw` 回收传给回调的强引用。
        self.stop();
        // SAFETY: `self.link` 已停止，不会再触发回调；按 CoreVideo 契约配平 Create 的 +1 引用。
        unsafe {
            CVDisplayLinkRelease(self.link.as_ptr());
        }
        // SAFETY: `CVDisplayLinkStop` 与 `CVDisplayLinkRelease` 均已返回，保证 `ctx_raw` 不再被读取。
        unsafe {
            drop(Arc::from_raw(self.ctx_raw));
        }
    }
}

/// 相位累加器单拍决策。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PacerDecision {
    /// 立刻呈现本拍预绘好的帧。
    Emit,
    /// 本次硬件 VSync 周期跳过呈现（如 120Hz 显示器驱动 60fps 目标）。
    Skip,
    /// 硬件 VSync 停摆或持续低于 `0.85 * target_fps`，切换回软件时钟兜底。
    FallbackToSoftware,
}

/// 纯 Rust 时间步长相位累加器与 ProMotion 启动爬坡宽限控制器。
///
/// - 使用实测时间步长 `dt * target_fps` 驱动目标帧率（120Hz→120fps 稳定 1:1 锁相，
///   120Hz→60fps 稳定 2:1 锁相）；
/// - 启动前 `500ms` 为 ProMotion 刷新率爬坡宽限期（允许 24/60Hz → 120Hz 过渡）；
/// - 稳定 `500ms` 后若连续 `30` 拍实测回调率 `< 0.85 * target_fps`（例如外接 60Hz 屏跑 120fps），
///   才触发 [`PacerDecision::FallbackToSoftware`]。
#[derive(Debug, Clone)]
pub struct DisplayLinkPhaseController {
    target_fps: u32,
    started_at: Option<Instant>,
    last_tick_at: Option<Instant>,
    phase: f64,
    low_rate_streak: u32,
    timeout_streak: u32,
}

impl DisplayLinkPhaseController {
    /// ProMotion 刷新率启动爬坡宽限时长。
    pub const PROMOTION_WARMUP_GRACE: Duration = Duration::from_millis(500);
    /// 宽限期满后触发软件兜底所需的连续低频拍数。
    pub const LOW_RATE_STREAK_LIMIT: u32 = 30;
    /// 连续超时达到该次数后永久切回软件时钟（单次 50ms 抖动容错，无头 VM 150ms 内快速回退）。
    pub const TIMEOUT_STREAK_LIMIT: u32 = 3;
    /// 低于目标帧率该比例视为回调频率不足。
    const LOW_RATE_RATIO: f64 = 0.85;
    /// 单拍步进达到该值直接 1:1 锁相（容忍 119.88Hz vs 120.0Hz 亚毫秒漂移）。
    const ONE_TO_ONE_STEP_THRESHOLD: f64 = 0.95;
    /// 触发呈现的相位门槛。
    const EMIT_PHASE_THRESHOLD: f64 = 0.85;

    /// 创建指定目标帧率的相位控制器。
    pub fn new(target_fps: u32) -> Self {
        Self {
            target_fps: target_fps.max(1),
            started_at: None,
            last_tick_at: None,
            phase: 0.0,
            low_rate_streak: 0,
            timeout_streak: 0,
        }
    }

    /// `wait_tick` 超时处理：容忍偶发 1–2 次短超时（先推帧保活），连续 3 次超时触发软件兜底。
    pub fn on_timeout(&mut self) -> PacerDecision {
        self.timeout_streak = self.timeout_streak.saturating_add(1);
        if self.timeout_streak >= Self::TIMEOUT_STREAK_LIMIT {
            PacerDecision::FallbackToSoftware
        } else {
            PacerDecision::Emit
        }
    }

    /// 收到一次硬件 VSync tick 时计算本拍决策。
    pub fn on_tick(&mut self, now: Instant) -> PacerDecision {
        self.timeout_streak = 0;
        let Some(prev) = self.last_tick_at else {
            self.started_at = Some(now);
            self.last_tick_at = Some(now);
            self.phase = 0.0;
            self.low_rate_streak = 0;
            return PacerDecision::Emit;
        };
        self.last_tick_at = Some(now);

        let dt_s = now.saturating_duration_since(prev).as_secs_f64();
        let target_f = f64::from(self.target_fps);
        let max_allowed_dt_s = 1.0 / (Self::LOW_RATE_RATIO * target_f);

        let warmed_up = self
            .started_at
            .is_some_and(|s| now.saturating_duration_since(s) >= Self::PROMOTION_WARMUP_GRACE);

        if warmed_up {
            if dt_s > max_allowed_dt_s {
                self.low_rate_streak = self.low_rate_streak.saturating_add(1);
                if self.low_rate_streak >= Self::LOW_RATE_STREAK_LIMIT {
                    return PacerDecision::FallbackToSoftware;
                }
            } else {
                self.low_rate_streak = 0;
            }
        } else {
            self.low_rate_streak = 0;
        }

        // 长停顿（> 1.5 个目标帧周期）直接重锚，避免相位积压导致后续连发撞帧。
        if dt_s > 1.5 / target_f {
            self.phase = 0.0;
            return PacerDecision::Emit;
        }

        let step = dt_s * target_f;
        if step >= Self::ONE_TO_ONE_STEP_THRESHOLD {
            // 119.88Hz / 120Hz 驱动 120fps 等近 1:1 场景直接锁相不丢拍。
            self.phase = 0.0;
            return PacerDecision::Emit;
        }

        self.phase += step;
        if self.phase >= Self::EMIT_PHASE_THRESHOLD {
            // 保留负相位余数（如 105fps on 120Hz 的 -0.125），确保非整除目标帧率精确守恒。
            self.phase = (self.phase - 1.0).clamp(-0.5, Self::EMIT_PHASE_THRESHOLD - 0.01);
            PacerDecision::Emit
        } else {
            PacerDecision::Skip
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_link_pacer_lifecycle_is_bounded_and_safe() {
        let Ok(mut pacer) = DisplayLinkPacer::new_main_display() else {
            // 无头 CI 环境无主显示器时优雅跳过，避免误红。
            return;
        };
        if pacer.start().is_err() {
            return;
        }
        pacer.sync_tick();
        // 有界 50ms 等待：真机有屏通常 ~8-17ms 返回 Some，无头虚拟屏最多等 50ms 返回 None，绝不挂死。
        let start = Instant::now();
        let _tick = pacer.wait_tick(Duration::from_millis(50));
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "wait_tick 必须在有界时间内返回"
        );
        pacer.stop();
        // 再次调用 stop 幂等，且 Drop 不发生死锁或 UAF。
        pacer.stop();
        drop(pacer);
    }

    #[test]
    fn phase_controller_handles_promotion_ramp_60_on_120_and_60hz_fallback() {
        let base = Instant::now();

        // 1) 120Hz ProMotion 启动前 5 帧 60Hz 爬坡，随后稳定 119.88Hz：绝不误切软件兜底且 1:1 全出帧。
        let mut ctrl_120 = DisplayLinkPhaseController::new(120);
        let mut t = base;
        assert_eq!(ctrl_120.on_tick(t), PacerDecision::Emit);
        for _ in 0..5 {
            t += Duration::from_micros(16_667);
            assert_eq!(ctrl_120.on_tick(t), PacerDecision::Emit);
        }
        for _ in 0..120 {
            t += Duration::from_micros(8_342); // 119.88Hz
            assert_eq!(ctrl_120.on_tick(t), PacerDecision::Emit);
        }

        // 2) 120Hz 显示器驱动 60fps 目标：精确 2:1 锁相（一半 Emit、一半 Skip），0 回退。
        let mut ctrl_60 = DisplayLinkPhaseController::new(60);
        let mut t60 = base;
        let mut emits = 0usize;
        let mut skips = 0usize;
        for _ in 0..100 {
            match ctrl_60.on_tick(t60) {
                PacerDecision::Emit => emits += 1,
                PacerDecision::Skip => skips += 1,
                PacerDecision::FallbackToSoftware => panic!("60fps on 120Hz 不应回退"),
            }
            t60 += Duration::from_micros(8_333);
        }
        assert_eq!(emits, 50);
        assert_eq!(skips, 50);

        // 3) 60Hz 外接屏跑 120fps 目标：前 500ms 宽限期不回退，期满后连续 30 拍触发 FallbackToSoftware。
        let mut ctrl_low = DisplayLinkPhaseController::new(120);
        let mut t_low = base;
        assert_eq!(ctrl_low.on_tick(t_low), PacerDecision::Emit);
        let mut fallback_at: Option<Duration> = None;
        for _ in 0..100 {
            t_low += Duration::from_micros(16_667);
            if ctrl_low.on_tick(t_low) == PacerDecision::FallbackToSoftware {
                fallback_at = Some(t_low.duration_since(base));
                break;
            }
        }
        let fb = fallback_at.expect("60Hz 跑 120fps 必须在宽限期满后回退");
        assert!(
            fb >= DisplayLinkPhaseController::PROMOTION_WARMUP_GRACE,
            "回退发生在宽限期内: {fb:?}"
        );
        assert!(fb < Duration::from_millis(1_100), "回退耗时过长: {fb:?}");

        // 4) 非整除目标帧率（105fps on 120Hz）：保留负相位余数，800 拍精确产出 ~700 帧（7/8）。
        let mut ctrl_105 = DisplayLinkPhaseController::new(105);
        let mut t105 = base;
        let mut emits_105 = 0usize;
        for _ in 0..800 {
            match ctrl_105.on_tick(t105) {
                PacerDecision::Emit => emits_105 += 1,
                PacerDecision::Skip => {}
                PacerDecision::FallbackToSoftware => panic!("105fps on 120Hz 不应回退"),
            }
            t105 += Duration::from_micros(8_333);
        }
        assert!(
            (695..=705).contains(&emits_105),
            "105fps on 120Hz 期望 ~700 emits/800 ticks, got {emits_105}"
        );

        // 5) 超时容错：偶发 1–2 次超时保活不误退，正常 tick 清零计数，连续 3 次超时触发软件兜底。
        assert_eq!(ctrl_120.on_timeout(), PacerDecision::Emit);
        assert_eq!(ctrl_120.on_timeout(), PacerDecision::Emit);
        t += Duration::from_micros(8_333);
        assert_eq!(ctrl_120.on_tick(t), PacerDecision::Emit);
        assert_eq!(ctrl_120.on_timeout(), PacerDecision::Emit);
        assert_eq!(ctrl_120.on_timeout(), PacerDecision::Emit);
        assert_eq!(ctrl_120.on_timeout(), PacerDecision::FallbackToSoftware);
    }
}
