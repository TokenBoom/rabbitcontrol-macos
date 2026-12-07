//! Item 5A 回归测试：`window_pipeline` 共享 GPU/弹出层配置、低延迟滞后丢弃（P2-2）、
//! 首帧成功门控与 worker 退出处理（P2-5）、解码错误彻底重置（STAB-P0-12）及非阻塞后台回收（STAB-P0-11）。

#![cfg(target_os = "macos")]

use std::ffi::c_void;
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use objc2::rc::Retained;
use objc2_quartz_core::CAMetalLayer;
use rc_dock_proxy_macos::ipc::{EncodedVideoPacket, VIDEO_FLAG_KEYFRAME, WIRE_CODEC_HEVC};
use rc_dock_proxy_macos::window_pipeline::{
    evaluate_present_outcome, PresentOutcomeAction, WindowDecodeQueue, WindowPipelineOptions,
    WindowVideoPipeline, DEFAULT_WINDOW_PACING_FPS, LOW_LATENCY_SHED_MAX_AGE,
    LOW_LATENCY_SHED_MIN_FRAMES, POPOVER_PACING_FPS,
};

fn make_pkt(window_id: u32, seq: u64, is_idr: bool) -> EncodedVideoPacket {
    EncodedVideoPacket {
        codec: WIRE_CODEC_HEVC,
        flags: if is_idr { VIDEO_FLAG_KEYFRAME } else { 0 },
        width: 1280,
        height: 720,
        window_id,
        timestamp_us: seq,
        data: vec![0, 0, 0, 1, if is_idr { 0x26 } else { 0x02 }, seq as u8],
    }
}

#[test]
fn window_pipeline_options_configure_shared_gpu_drawables_and_pacing() {
    let normal = WindowPipelineOptions::normal_window();
    assert!(!normal.is_popover);
    assert_eq!(normal.effective_maximum_drawable_count(), 3);
    assert_eq!(
        normal.effective_pacing_fps(),
        Some(DEFAULT_WINDOW_PACING_FPS)
    );
    let normal_cfg = normal.build_metal_renderer_config((1280, 720));
    assert!(!normal_cfg.retain_last_frame);
    assert!(normal_cfg.share_process_gpu);
    assert_eq!(normal_cfg.maximum_drawable_count, 3);
    assert!(normal_cfg.async_present);
    assert!(!normal_cfg.vsync);
    assert!(!normal_cfg.cursor_compositing);

    let popover = WindowPipelineOptions::popover();
    assert!(popover.is_popover);
    assert_eq!(popover.effective_maximum_drawable_count(), 2);
    assert_eq!(popover.effective_pacing_fps(), Some(POPOVER_PACING_FPS));
    let popover_cfg = popover.build_metal_renderer_config((320, 240));
    assert!(!popover_cfg.retain_last_frame);
    assert!(popover_cfg.share_process_gpu);
    assert_eq!(popover_cfg.maximum_drawable_count, 2);
    assert!(!popover_cfg.async_present);

    let custom = WindowPipelineOptions {
        is_popover: false,
        pacing_fps: Some(90),
    };
    assert_eq!(custom.effective_pacing_fps(), Some(90));

    let disabled_pacer = WindowPipelineOptions {
        is_popover: false,
        pacing_fps: Some(0),
    };
    assert_eq!(disabled_pacer.effective_pacing_fps(), None);
}

#[test]
fn window_decode_queue_low_latency_shedding_triggers_only_in_steady_state_over_thresholds() {
    assert_eq!(LOW_LATENCY_SHED_MIN_FRAMES, 16);
    assert_eq!(LOW_LATENCY_SHED_MAX_AGE, Duration::from_millis(120));

    let base = Instant::now();
    let mut q = WindowDecodeQueue::new();

    // 1. 首个 IDR 尚未解码（非稳态）：即使积压 >16 帧且年龄 >120ms 也不提前误杀冷启动链。
    q.enqueue_at(make_pkt(1, 1, true), base);
    let _ = q.pop_front(); // 模拟刚出队尚未解码完成
    for i in 0..20u64 {
        q.enqueue_at(
            make_pkt(1, 2 + i, false),
            base + Duration::from_millis(i * 10),
        );
    }
    assert!(!q.is_steady_state());
    assert_eq!(q.len(), 20);
    assert!(!q.is_awaiting_idr());
    assert!(!q.shed_stale_backlog_at(base + Duration::from_millis(250)));
    assert_eq!(q.len(), 20);

    // 2. 进入稳态（IDR 已解码）：<=16 帧即使 >120ms 也不丢弃；>16 帧但年龄 <=120ms 也不丢弃。
    q.clear();
    q.enqueue_at(make_pkt(1, 100, true), base);
    let _ = q.pop_front();
    q.mark_idr_decoded();
    assert!(q.is_steady_state());

    for i in 0..16u64 {
        q.enqueue_at(
            make_pkt(1, 101 + i, false),
            base + Duration::from_millis(i * 10),
        );
    }
    assert_eq!(q.len(), 16);
    assert!(!q.shed_stale_backlog_at(base + Duration::from_millis(500)));
    assert_eq!(q.len(), 16);

    // 第 17 帧在队首年龄刚好 <= 120ms 到达：不触发丢弃。
    q.enqueue_at(make_pkt(1, 117, false), base + Duration::from_millis(120));
    assert_eq!(q.len(), 17);
    assert!(!q.is_awaiting_idr());
    assert!(!q.has_pending_idr_request());

    // 第 18 帧在队首年龄 > 120ms 到达（>16 非 IDR 帧且最老帧年龄 121ms）：立即断链清空并请求新 IDR！
    q.enqueue_at(make_pkt(1, 118, false), base + Duration::from_millis(121));
    assert!(q.is_empty(), "stale P-frame backlog must be cleared");
    assert!(q.is_awaiting_idr());
    assert!(!q.is_steady_state());
    assert!(q.take_pending_idr_request());

    // 3. 新 IDR 到达立即恢复；若队首仍是新 IDR（尚未解码出队），即使超过 120ms 也不应丢弃该 IDR。
    let t_rec = base + Duration::from_millis(300);
    q.enqueue_at(make_pkt(1, 200, true), t_rec);
    q.mark_idr_decoded(); // 即便此前已标记稳态，队首为 IDR 时也绝不误删。
    for i in 1..=20u64 {
        q.enqueue_at(
            make_pkt(1, 200 + i, false),
            t_rec + Duration::from_millis(150),
        );
    }
    assert_eq!(q.len(), 21);
    assert!(!q.is_awaiting_idr());

    // 4. 唤醒前主动复查 `shed_stale_backlog_at`：即便没有新帧到达，积压已超 16 帧且老于 120ms 也会立刻断链。
    let _ = q.pop_front(); // 弹出 IDR，余下 20 帧非 IDR
    assert_eq!(q.len(), 20);
    assert!(q.shed_stale_backlog_at(t_rec + Duration::from_millis(300)));
    assert!(q.is_empty());
    assert!(q.is_awaiting_idr());
    assert!(q.take_pending_idr_request());
}

#[test]
fn evaluate_present_outcome_gates_first_frame_and_flags_worker_exit() {
    let mut notified = false;

    // 瞬态呈现失败（如遮挡导致 nextDrawable 返回空）绝不触发首帧通知。
    assert_eq!(
        evaluate_present_outcome(Err("render present: nextDrawable 返回空"), &mut notified),
        PresentOutcomeAction::TransientErrorKeepPlaceholder
    );
    assert!(!notified);

    // 异步呈现线程异常退出时报告恢复动作，且仍不误报首帧。
    assert_eq!(
        evaluate_present_outcome(Err("render present: async worker exited"), &mut notified),
        PresentOutcomeAction::WorkerExitedRecover
    );
    assert!(!notified);

    // 真正成功呈现后触发唯一一次首帧通知，后续成功返回 Subsequent。
    assert_eq!(
        evaluate_present_outcome(Ok(()), &mut notified),
        PresentOutcomeAction::PresentedFirstFrame
    );
    assert!(notified);
    assert_eq!(
        evaluate_present_outcome(Ok(()), &mut notified),
        PresentOutcomeAction::PresentedSubsequent
    );
    assert!(notified);
}

#[test]
fn window_video_pipeline_nonblocking_stop_reaper_and_decode_error_reset() {
    let layer = CAMetalLayer::layer();
    let layer_ptr = Retained::as_ptr(&layer).cast_mut().cast::<c_void>();

    let (idr_req_tx, idr_req_rx) = mpsc::channel::<(u32, u8)>();
    let pipe = WindowVideoPipeline::spawn_with_options(
        42,
        layer_ptr,
        (256, 256),
        WindowPipelineOptions::popover(),
        None,
        None,
        Some(Arc::new(move |wid, reason| {
            let _ = idr_req_tx.send((wid, reason));
        })),
    )
    .expect("spawn popover WindowVideoPipeline on offscreen CAMetalLayer");

    assert!(!pipe.is_stop_requested());

    // 投喂损坏的伪 IDR 码流触发解码错误分支（STAB-P0-12）：
    // 必须重置 VtDecoder 与 active_codec、标记队列断链并发出 RequestIdr(reason = 2) 或 (reason = 0)，绝不卡死。
    pipe.enqueue(EncodedVideoPacket {
        codec: WIRE_CODEC_HEVC,
        flags: VIDEO_FLAG_KEYFRAME,
        width: 256,
        height: 256,
        window_id: 42,
        timestamp_us: 1000,
        data: vec![0, 0, 0, 1, 0x26, 0xFF, 0xDE, 0xAD, 0xBE, 0xEF],
    });
    let (wid, reason) = idr_req_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("decode failure must trigger IDR request after decoder reset");
    assert_eq!(wid, 42);
    assert!(
        reason == 0 || reason == 2,
        "unexpected IDR request reason: {reason}"
    );

    // 验证非阻塞停机信号立即可见。
    pipe.request_stop_nonblocking();
    assert!(pipe.is_stop_requested());

    // 验证 drop_in_background 立即返回，绝不阻塞调用线程。
    let t0 = Instant::now();
    pipe.drop_in_background();
    assert!(
        t0.elapsed() < Duration::from_millis(50),
        "drop_in_background must return immediately without blocking main thread"
    );

    // 连续创建并后台回收多个管线（覆盖共享 GPU 复用 + 有界后台回收器）。
    let burst_start = Instant::now();
    for idx in 0..4u32 {
        let extra_layer = CAMetalLayer::layer();
        let ptr = Retained::as_ptr(&extra_layer).cast_mut().cast::<c_void>();
        let p = WindowVideoPipeline::spawn_with_options(
            100 + idx,
            ptr,
            (128, 128),
            if idx % 2 == 0 {
                WindowPipelineOptions::normal_window()
            } else {
                WindowPipelineOptions::popover()
            },
            None,
            None,
            None,
        )
        .expect("spawn burst pipeline");
        p.drop_in_background();
    }
    assert!(
        burst_start.elapsed() < Duration::from_secs(2),
        "burst spawn + background drop should stay fast with shared GPU state"
    );
}
