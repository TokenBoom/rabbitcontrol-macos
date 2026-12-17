//! `DisplayLinkPacer` 与 `DisplayLinkPhaseController` 外置单测（仅 `window-bench`）。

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
