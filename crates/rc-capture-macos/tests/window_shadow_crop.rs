//! 单应用窗口采集纯算法外部集成测试：幽灵壳检测、透明阴影裁剪、毛玻璃热切、
//! 偶对齐与最小 `128×128` 弹窗缩放、Resize 阈值、代际过滤、QoS/queueDepth 与定时状态机。

use std::time::Duration;

use rc_capture_macos::window_sck::shadow_crop::{
    analyze_bgra_shadow_margin, classify_window_capture_kind, compute_idle_refine_timestamp_us,
    compute_window_encode_resolution, crop_and_scale_bgra_into, ensure_minimum_encode_dimensions,
    ensure_minimum_encode_dimensions_capped, has_visible_bgra_pixels,
    resolve_effective_window_layer, select_geometry_poll_interval, select_window_dispatch_qos,
    should_accept_window_frame, should_trigger_scale_change, should_trigger_window_resize,
    AlphaTrimDecision, IdleRefineState, PixelCropRect, ScreenshotFallbackState, WindowCaptureKind,
    WindowDispatchQos, ACTIVE_GEOMETRY_POLL_INTERVAL_MS, IDLE_GEOMETRY_BACKOFF_AFTER_MS,
    IDLE_GEOMETRY_POLL_INTERVAL_MS, MAX_WINDOW_ENCODE_LONG_EDGE, MINIMIZED_CLOSE_POLL_INTERVAL_MS,
    NORMAL_WINDOW_QUEUE_DEPTH, POPOVER_MIN_ENCODE_DIM, POPOVER_WINDOW_QUEUE_DEPTH,
};
use rc_types::Resolution;

fn make_bgra_canvas(width: usize, height: usize, stride: usize, fill: [u8; 4]) -> Vec<u8> {
    assert!(stride >= width * 4);
    let mut buf = vec![0u8; stride * height];
    for y in 0..height {
        for x in 0..width {
            let off = y * stride + x * 4;
            buf[off..off + 4].copy_from_slice(&fill);
        }
    }
    buf
}

#[test]
fn window_capture_kind_and_qos_isolation_match_red_team_mp1_2() {
    let normal = classify_window_capture_kind(false, 0);
    assert_eq!(normal, WindowCaptureKind::Normal);
    assert!(!normal.is_floating_popover());
    assert!(!normal.uses_bgra_alpha_probe());
    assert!(normal.initial_should_be_opaque());
    assert_eq!(normal.queue_depth(), NORMAL_WINDOW_QUEUE_DEPTH);
    assert_eq!(normal.queue_depth(), 4);

    // 0 < layer < 100：自定义弹窗走 32BGRA + shouldBeOpaque=false + queueDepth=3
    let custom_popover = classify_window_capture_kind(true, 3);
    assert_eq!(custom_popover, WindowCaptureKind::CustomPopover);
    assert!(custom_popover.is_floating_popover());
    assert!(custom_popover.uses_bgra_alpha_probe());
    assert!(!custom_popover.initial_should_be_opaque());
    assert_eq!(custom_popover.queue_depth(), POPOVER_WINDOW_QUEUE_DEPTH);
    assert_eq!(custom_popover.queue_depth(), 3);

    // layer >= 100（如 NSMenu layer=101）：首帧同样走 32BGRA + shouldBeOpaque=false 透明阴影裁剪后热切 '420v' 零拷贝 + queueDepth=3
    let native_menu = classify_window_capture_kind(true, 101);
    assert_eq!(native_menu, WindowCaptureKind::NativeMenu);
    assert!(native_menu.is_floating_popover());
    assert!(native_menu.uses_bgra_alpha_probe());
    assert!(!native_menu.initial_should_be_opaque());
    assert_eq!(native_menu.queue_depth(), 3);

    // 非焦点窗与所有弹窗均降档 UserInitiated，仅焦点普通窗允许 UserInteractive
    assert_eq!(
        select_window_dispatch_qos(false, false),
        WindowDispatchQos::UserInitiated
    );
    assert_eq!(
        select_window_dispatch_qos(true, true),
        WindowDispatchQos::UserInitiated
    );
    assert_eq!(
        select_window_dispatch_qos(true, false),
        WindowDispatchQos::UserInitiated
    );
    assert_eq!(
        select_window_dispatch_qos(false, true),
        WindowDispatchQos::UserInteractive
    );
}

#[test]
fn ghost_shell_detection_filters_transparent_and_accepts_visible_pixels() {
    let w = 160;
    let h = 120;
    let stride = w * 4 + 16; // 故意带行对齐 padding

    // 全部 alpha = 0（或 alpha = 15 < 16）判定为幽灵壳
    let zero_alpha = make_bgra_canvas(w, h, stride, [10, 20, 30, 0]);
    assert!(!has_visible_bgra_pixels(&zero_alpha, w, h, stride));

    let faint_alpha = make_bgra_canvas(w, h, stride, [255, 255, 255, 15]);
    assert!(!has_visible_bgra_pixels(&faint_alpha, w, h, stride));

    // 在网格采样点放入 alpha = 16 即视为可见
    let mut visible = faint_alpha;
    let sample_x = (w / 16) / 2;
    let sample_y = (h / 12) / 2;
    visible[sample_y * stride + sample_x * 4 + 3] = 16;
    assert!(has_visible_bgra_pixels(&visible, w, h, stride));

    // 畸形输入防御：不 panic 返回 false
    assert!(!has_visible_bgra_pixels(&[], 0, 0, 0));
    assert!(!has_visible_bgra_pixels(&[255; 16], 10, 10, 40));
}

#[test]
fn shadow_margin_trim_computes_exact_pixel_crop_and_logical_content_inset() {
    // 模拟 2x Retina 下逻辑 200x150（物理 400x300）弹窗，四周带透明柔和阴影（alpha=30）
    let w = 400usize;
    let h = 300usize;
    let stride = w * 4 + 32;
    let mut buf = make_bgra_canvas(w, h, stride, [0, 0, 0, 30]);

    // 内部真实内容区域：left=20, right=20, top=16, bottom=24 → 360x260（均为偶数）
    for y in 16..(h - 24) {
        for x in 20..(w - 20) {
            let off = y * stride + x * 4;
            buf[off..off + 4].copy_from_slice(&[240, 240, 240, 255]);
        }
    }

    let decision = analyze_bgra_shadow_margin(&buf, w, h, stride, 200.0, 150.0, 2.0);
    match decision {
        AlphaTrimDecision::Crop {
            pixel_crop,
            content_inset,
        } => {
            assert_eq!(
                pixel_crop,
                PixelCropRect {
                    x: 20,
                    y: 16,
                    width: 360,
                    height: 260,
                }
            );
            assert!((content_inset.x - 10.0).abs() < 1e-3);
            assert!((content_inset.y - 8.0).abs() < 1e-3);
            assert!((content_inset.width - 180.0).abs() < 1e-3);
            assert!((content_inset.height - 130.0).abs() < 1e-3);
        }
        other => panic!("期望检测到阴影裁剪，实际 {other:?}"),
    }

    // 1x 外接屏同像素（logical == 400x300）时 content_inset 按 1x 比例输出
    let decision_1x = analyze_bgra_shadow_margin(&buf, w, h, stride, 400.0, 300.0, 1.0);
    match decision_1x {
        AlphaTrimDecision::Crop { content_inset, .. } => {
            assert!((content_inset.x - 20.0).abs() < 1e-3);
            assert!((content_inset.y - 16.0).abs() < 1e-3);
            assert!((content_inset.width - 360.0).abs() < 1e-3);
            assert!((content_inset.height - 260.0).abs() < 1e-3);
        }
        other => panic!("期望 1x 裁剪决策，实际 {other:?}"),
    }
}

#[test]
fn vibrancy_translucent_popover_switches_to_opaque_when_margin_under_4px() {
    let w = 240usize;
    let h = 180usize;
    let stride = w * 4;
    // 无透明外框（边缘即 alpha = 210 >= 64），且中心毛玻璃半透明（alpha = 210 < 245）
    let vibrancy = make_bgra_canvas(w, h, stride, [200, 200, 200, 210]);
    assert_eq!(
        analyze_bgra_shadow_margin(&vibrancy, w, h, stride, 120.0, 90.0, 2.0),
        AlphaTrimDecision::SwitchToOpaque
    );

    // 无透明外框且中心完全不透明（alpha = 255 >= 245）→ NoTrim
    let solid = make_bgra_canvas(w, h, stride, [200, 200, 200, 255]);
    assert_eq!(
        analyze_bgra_shadow_margin(&solid, w, h, stride, 120.0, 90.0, 2.0),
        AlphaTrimDecision::NoTrim
    );
}

#[test]
fn minimum_encode_dimensions_enforces_even_and_popover_128_upscale() {
    // 奇数正常窗向下偶对齐
    let normal = ensure_minimum_encode_dimensions(843, 611, false);
    assert_eq!(normal, Resolution::new(842, 610));
    assert!(normal.is_even());

    // 极小正常窗不强制 128，但至少 2x2 偶数
    assert_eq!(
        ensure_minimum_encode_dimensions(1, 1, false),
        Resolution::new(2, 2)
    );

    // 小弹窗（60x30）等比放大至短边 >= 128 且保持 2:1 宽高比与偶数
    let small_pop = ensure_minimum_encode_dimensions(60, 30, true);
    assert!(small_pop.is_even());
    assert!(small_pop.width >= POPOVER_MIN_ENCODE_DIM);
    assert!(small_pop.height >= POPOVER_MIN_ENCODE_DIM);
    assert_eq!(small_pop, Resolution::new(256, 128));

    // 单边偏小的弹窗（300x50）等比放大并保持偶数
    let wide_pop = ensure_minimum_encode_dimensions(300, 50, true);
    assert!(wide_pop.is_even());
    assert!(wide_pop.height >= 128);
    assert!(wide_pop.width >= 768);

    // `compute_window_encode_resolution` 验证 1x / 2x 与 max_long_edge 夹紧
    let retina_capped = compute_window_encode_resolution(1800.0, 1200.0, 2.0, 2560, false);
    assert!(retina_capped.is_even());
    assert!(retina_capped.width <= 2560 && retina_capped.height <= 2560);
    assert_eq!(retina_capped, Resolution::new(2560, 1706));

    let ext_1x = compute_window_encode_resolution(1201.0, 801.0, 1.0, 2560, false);
    assert_eq!(ext_1x, Resolution::new(1200, 800));
}

#[test]
fn resize_threshold_and_generation_filter_reject_stale_or_mismatched_frames() {
    assert!(!should_trigger_window_resize(
        (800.0, 600.0),
        (802.0, 601.5),
        false
    ));
    assert!(should_trigger_window_resize(
        (800.0, 600.0),
        (802.5, 600.0),
        false
    ));
    assert!(!should_trigger_window_resize(
        (800.0, 600.0),
        (30.0, 30.0),
        false
    ));
    assert!(should_trigger_window_resize(
        (100.0, 40.0),
        (44.0, 24.0),
        true
    ));

    let expected = Resolution::new(1024, 768);
    assert!(should_accept_window_frame(5, 5, 1024, 768, expected));
    // 旧代际残帧必须丢弃
    assert!(!should_accept_window_frame(4, 5, 1024, 768, expected));
    // 同代际但尺寸失配的残帧必须丢弃
    assert!(!should_accept_window_frame(5, 5, 800, 600, expected));
}

#[test]
fn crop_and_scale_bgra_copies_exact_and_upscales_small_popovers() {
    // 1) 1:1 裁剪拷贝验证
    let src_w = 10usize;
    let src_h = 8usize;
    let src_bpr = src_w * 4 + 8;
    let mut src = vec![0u8; src_bpr * src_h];
    for y in 0..src_h {
        for x in 0..src_w {
            let off = y * src_bpr + x * 4;
            src[off] = x as u8;
            src[off + 1] = y as u8;
            src[off + 2] = 0xAA;
            src[off + 3] = 0xFF;
        }
    }
    let crop = PixelCropRect {
        x: 2,
        y: 1,
        width: 4,
        height: 4,
    };
    let mut dst = vec![0u8; 4 * 4 * 4];
    assert!(crop_and_scale_bgra_into(
        &src, src_w, src_h, src_bpr, crop, &mut dst, 4, 4, 16
    ));
    assert_eq!(&dst[0..4], &[2, 1, 0xAA, 0xFF]);
    assert_eq!(
        &dst[(3 * 4 + 3) * 4..(3 * 4 + 3) * 4 + 4],
        &[5, 4, 0xAA, 0xFF]
    );

    // 2) 2x 放大（模拟极小裁剪区放大至 >= 128）
    let mut dst_up = vec![0u8; 8 * 8 * 4];
    assert!(crop_and_scale_bgra_into(
        &src,
        src_w,
        src_h,
        src_bpr,
        crop,
        &mut dst_up,
        8,
        8,
        32
    ));
    assert_eq!(&dst_up[0..4], &[2, 1, 0xAA, 0xFF]);
    assert_eq!(
        &dst_up[(7 * 8 + 7) * 4..(7 * 8 + 7) * 4 + 4],
        &[5, 4, 0xAA, 0xFF]
    );
}

#[test]
fn screenshot_fallback_and_idle_refine_state_machines_are_deterministic() {
    // 140ms / 450ms 首帧截图兜底
    let mut shot = ScreenshotFallbackState::new();
    assert!(!shot.poll_due(Duration::from_millis(139)));
    assert_eq!(
        shot.time_until_next(Duration::from_millis(100)),
        Some(Duration::from_millis(40))
    );
    assert!(shot.poll_due(Duration::from_millis(140)));
    assert!(!shot.poll_due(Duration::from_millis(449)));
    assert!(shot.poll_due(Duration::from_millis(450)));
    assert!(!shot.poll_due(Duration::from_millis(1000)));
    assert_eq!(shot.time_until_next(Duration::from_millis(1000)), None);

    // 首帧提前到达后立即取消后续截图兜底
    let mut shot2 = ScreenshotFallbackState::new();
    shot2.mark_frame_delivered();
    assert!(!shot2.poll_due(Duration::from_millis(500)));
    assert_eq!(shot2.time_until_next(Duration::from_millis(0)), None);

    // 非弹窗停动 180ms 单次锐化；弹窗禁用
    let mut refine = IdleRefineState::new(false);
    refine.on_real_frame(100);
    assert!(!refine.poll_due(279));
    assert_eq!(refine.time_until_due(250), Some(Duration::from_millis(30)));
    assert!(refine.poll_due(280));
    // 单次消费后绝不重复触发
    assert!(!refine.poll_due(500));

    let mut popover_refine = IdleRefineState::new(true);
    popover_refine.on_real_frame(100);
    assert!(!popover_refine.poll_due(1000));
}

#[test]
fn effective_window_layer_prefers_sc_layer_and_ignores_negative_z_order() {
    // P0-3 回归：拓扑层传入负 z_order（如 -2）绝不得覆盖真实 SCWindow::windowLayer()（如 3），
    // 确保自定义浮动弹窗正确进入 CustomPopover（32BGRA 幽灵壳过滤 + 透明阴影裁剪）。
    let wechat_popover = resolve_effective_window_layer(3, -2);
    assert_eq!(wechat_popover, 3);
    assert_eq!(
        classify_window_capture_kind(true, wechat_popover),
        WindowCaptureKind::CustomPopover
    );
    assert!(classify_window_capture_kind(true, wechat_popover).uses_bgra_alpha_probe());

    // 原生 NSMenu (layer = 101) 即使 cfg 为负值仍保持 NativeMenu
    let native_menu = resolve_effective_window_layer(101, -1);
    assert_eq!(native_menu, 101);
    assert_eq!(
        classify_window_capture_kind(true, native_menu),
        WindowCaptureKind::NativeMenu
    );

    // sc_layer == 0 且 cfg 为负值时归一化为 0（普通窗口），不误用负数
    assert_eq!(resolve_effective_window_layer(0, -5), 0);
    assert_eq!(
        classify_window_capture_kind(false, resolve_effective_window_layer(0, -5)),
        WindowCaptureKind::Normal
    );

    // 仅当 sc_layer <= 0 且 cfg > 0 时回退 cfg
    assert_eq!(resolve_effective_window_layer(0, 8), 8);
    assert_eq!(resolve_effective_window_layer(-1, 8), 8);
}

#[test]
fn idle_refine_timestamp_uses_fresh_session_clock_and_stays_strictly_monotonic() {
    // 停动 180ms 后应采用当前会话相对时钟 now_rel（而非 last + 16ms 导致落后 ~164ms 被判 Stale）
    assert_eq!(
        compute_idle_refine_timestamp_us(1_000_000, 1_180_000),
        1_180_000
    );
    // 若 now_rel 恰好等于或略小于 last_emitted_ts_us，保证严格单调递增（+1us）
    assert_eq!(
        compute_idle_refine_timestamp_us(1_180_000, 1_180_000),
        1_180_001
    );
    assert_eq!(
        compute_idle_refine_timestamp_us(1_180_500, 1_180_000),
        1_180_501
    );
    // 跨 u32::MAX 回绕边界按模 2^32 连续推进，绝不饱和锁死在 u32::MAX
    assert_eq!(compute_idle_refine_timestamp_us(u32::MAX, u32::MAX), 0);
    assert_eq!(
        compute_idle_refine_timestamp_us(u32::MAX - 50_000, 130_000),
        130_000
    );
    assert_eq!(
        compute_idle_refine_timestamp_us(u32::MAX - 50_000, u32::MAX - 60_000),
        u32::MAX - 49_999
    );
}

#[test]
fn slim_wide_popover_clamps_long_edge_to_max_long_edge_and_4096() {
    // MEDIA-P0-2：1000x24pt 宽扁弹窗短边放大到 128 时，原算法会算出 5334x128 溢出 H.264 4096 上限；
    // 必须强制偶对齐夹紧到 max_long_edge.min(4096) 且短边保持 >= 128。
    let slim_default_cap = ensure_minimum_encode_dimensions(1000, 24, true);
    assert!(slim_default_cap.is_even());
    assert_eq!(slim_default_cap.height, POPOVER_MIN_ENCODE_DIM);
    assert_eq!(slim_default_cap.width, MAX_WINDOW_ENCODE_LONG_EDGE);

    let slim_2560 = compute_window_encode_resolution(1000.0, 24.0, 1.0, 2560, true);
    assert!(slim_2560.is_even());
    assert_eq!(slim_2560, Resolution::new(2560, 128));

    let slim_2x_uncapped = compute_window_encode_resolution(1000.0, 24.0, 2.0, 0, true);
    assert!(slim_2x_uncapped.is_even());
    assert_eq!(slim_2x_uncapped, Resolution::new(4096, 128));

    let slim_5k_cap = compute_window_encode_resolution(1000.0, 24.0, 2.0, 5120, true);
    assert!(slim_5k_cap.is_even());
    assert_eq!(slim_5k_cap, Resolution::new(4096, 128));

    // 竖向极细条（24x1000pt）同理夹紧高度 <= max_long_edge.min(4096)。
    let slim_tall = ensure_minimum_encode_dimensions_capped(24, 1000, true, 2561);
    assert!(slim_tall.is_even());
    assert_eq!(slim_tall, Resolution::new(128, 2560));
}

#[test]
fn downscaled_1x_popover_shadow_margin_reports_accurate_logical_content_inset() {
    // MEDIA-P2-2：1x 屏上大弹窗被下采样（logical 1000x600pt → buffer 500x300px，scale=0.5），
    // scale_x/scale_y 不得被 .max(1.0) 截断，应按真实 0.5 还原逻辑 content_inset。
    let w = 500usize;
    let h = 300usize;
    let stride = w * 4;
    let mut buf = make_bgra_canvas(w, h, stride, [0, 0, 0, 20]);
    for y in 10..(h - 10) {
        for x in 20..(w - 20) {
            let off = y * stride + x * 4;
            buf[off..off + 4].copy_from_slice(&[200, 200, 200, 255]);
        }
    }
    match analyze_bgra_shadow_margin(&buf, w, h, stride, 1000.0, 600.0, 1.0) {
        AlphaTrimDecision::Crop {
            pixel_crop,
            content_inset,
        } => {
            assert_eq!(
                pixel_crop,
                PixelCropRect {
                    x: 20,
                    y: 10,
                    width: 460,
                    height: 280,
                }
            );
            assert!((content_inset.x - 40.0).abs() < 1e-3);
            assert!((content_inset.y - 20.0).abs() < 1e-3);
            assert!((content_inset.width - 920.0).abs() < 1e-3);
            assert!((content_inset.height - 560.0).abs() < 1e-3);
        }
        other => panic!("期望检测到下采样弹窗阴影裁剪，实际 {other:?}"),
    }
}

#[test]
fn scale_change_threshold_and_idle_geometry_backoff_and_unminimize_one_shot() {
    // 1x ↔ 2x 跨屏缩放检测（阈值 > 0.05）
    assert!(!should_trigger_scale_change(2.0, 2.04));
    assert!(should_trigger_scale_change(1.0, 2.0));
    assert!(should_trigger_scale_change(2.0, 1.0));
    assert!(!should_trigger_scale_change(2.0, f32::NAN));

    // 静态窗几何轮询退避：活跃 75ms → 静默 >= 500ms 退避 300ms → 最小化 500ms
    assert_eq!(
        select_geometry_poll_interval(false, Duration::from_millis(0)),
        Duration::from_millis(ACTIVE_GEOMETRY_POLL_INTERVAL_MS)
    );
    assert_eq!(
        select_geometry_poll_interval(
            false,
            Duration::from_millis(IDLE_GEOMETRY_BACKOFF_AFTER_MS - 1)
        ),
        Duration::from_millis(ACTIVE_GEOMETRY_POLL_INTERVAL_MS)
    );
    assert_eq!(
        select_geometry_poll_interval(false, Duration::from_millis(IDLE_GEOMETRY_BACKOFF_AFTER_MS)),
        Duration::from_millis(IDLE_GEOMETRY_POLL_INTERVAL_MS)
    );
    assert_eq!(
        select_geometry_poll_interval(true, Duration::from_millis(0)),
        Duration::from_millis(MINIMIZED_CLOSE_POLL_INTERVAL_MS)
    );

    // 静态取消最小化单次截图补帧：首帧早已交付，arm_one_shot 后到点触发一次；若新帧先到则自动取消
    let mut shot = ScreenshotFallbackState::new();
    shot.mark_frame_delivered();
    assert_eq!(shot.time_until_next(Duration::from_secs(10)), None);
    shot.arm_one_shot(Duration::from_secs(10), Duration::from_millis(140));
    assert_eq!(
        shot.time_until_next(Duration::from_secs(10)),
        Some(Duration::from_millis(140))
    );
    assert!(!shot.poll_due(Duration::from_millis(10_139)));
    assert!(shot.poll_due(Duration::from_millis(10_140)));
    assert!(!shot.poll_due(Duration::from_millis(11_000)));

    // 若补帧触发前收到实时帧，mark_frame_delivered 自动取消 one-shot
    shot.arm_one_shot(Duration::from_secs(20), Duration::from_millis(140));
    shot.mark_frame_delivered();
    assert!(!shot.poll_due(Duration::from_millis(20_500)));
}

#[test]
fn native_menu_deep_asymmetric_shadow_margin_and_corner_pixel_exact_crop() {
    // 模拟 macOS 15/26/27 原生 NSMenu（2x Retina，逻辑 360x280 -> 物理 720x560）：
    // 四周含 >40% 深留白 + 下偏更深阴影（alpha=80 < 96），菜单本体仅占 (x=290..430, y=130..310)，
    // 即 left=290 (40.3%), right=290 (40.3%), top=130, bottom=250 (44.6%) -> 140x180 像素（逻辑 70x90 pt）。
    let w = 720usize;
    let h = 560usize;
    let stride = w * 4;
    let mut buf = make_bgra_canvas(w, h, stride, [0, 0, 0, 0]);
    // 模拟菜单外围深投影（alpha=80 仍低于新阈值 96，必须被完整裁掉）
    for y in 110..340 {
        for x in 270..450 {
            let off = y * stride + x * 4;
            buf[off..off + 4].copy_from_slice(&[0, 0, 0, 80]);
        }
    }
    // 菜单真实内容本体（140x180 像素，含 3px 非对齐角部边界像素验证 Pass 2 精确收敛）
    for y in 131..309 {
        for x in 291..429 {
            let off = y * stride + x * 4;
            buf[off..off + 4].copy_from_slice(&[245, 245, 245, 235]);
        }
    }
    // 在粗扫网格外 3px 角部边缘放不透明像素：(289, 129) 与 (430, 310) -> 精确包围盒 289..=430 (142), 129..=310 (182)
    buf[129 * stride + 289 * 4 + 3] = 240;
    buf[310 * stride + 430 * 4 + 3] = 240;

    match analyze_bgra_shadow_margin(&buf, w, h, stride, 360.0, 280.0, 2.0) {
        AlphaTrimDecision::Crop {
            pixel_crop,
            content_inset,
        } => {
            assert_eq!(
                pixel_crop,
                PixelCropRect {
                    x: 289,
                    y: 129,
                    width: 142,
                    height: 182,
                }
            );
            assert!((content_inset.x - 144.5).abs() < 1e-3);
            assert!((content_inset.y - 64.5).abs() < 1e-3);
            assert!((content_inset.width - 71.0).abs() < 1e-3);
            assert!((content_inset.height - 91.0).abs() < 1e-3);
        }
        other => panic!("期望完整裁掉 >40% 深阴影与非对称底部阴影，实际 {other:?}"),
    }

    // 极淡半透明浮层（全帧 alpha=50 < 96）不得误判裁剪，应安全回退 SwitchToOpaque。
    let faint = make_bgra_canvas(200, 160, 200 * 4, [200, 200, 200, 50]);
    assert_eq!(
        analyze_bgra_shadow_margin(&faint, 200, 160, 200 * 4, 100.0, 80.0, 2.0),
        AlphaTrimDecision::SwitchToOpaque
    );
}
