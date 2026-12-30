use super::*;
use crate::ffi;
use rc_types::{CpuFrame, PixelFormat};

/// 构造指向测试像素缓冲的 DecodedFrame（借用指针；缓冲由测试持有存活）。
fn cv_frame(
    buf: &objc2_core_foundation::CFRetained<objc2_core_video::CVPixelBuffer>,
    w: u32,
    h: u32,
) -> DecodedFrame {
    DecodedFrame {
        texture: FrameTexture::CVPixelBuffer(ffi::test_support::as_opaque_ptr(buf)),
        decode_done_ts: Timestamp(0),
        width: w,
        height: h,
    }
}

fn cpu_frame(w: u32, h: u32) -> DecodedFrame {
    let stride = w * 4;
    DecodedFrame {
        texture: FrameTexture::Cpu(CpuFrame {
            width: w,
            height: h,
            format: PixelFormat::Bgra8,
            stride,
            data: vec![0; stride as usize * h as usize],
        }),
        decode_done_ts: Timestamp(0),
        width: w,
        height: h,
    }
}

/// D7（状态部分）：光标状态缓存 + 可见性 + 合成开关。纯状态机，无 GPU。
#[test]
fn cursor_state_cache_and_visibility_updates() {
    let mut state = RendererState {
        size: (64, 64),
        vsync: false,
        cursor: CursorState::default(),
        cursor_compositing: true,
    };
    // 默认：原点、可见（真实桌面会话常见初始状态）。
    assert_eq!(state.cursor.pos, (0, 0));
    assert!(state.cursor.visible);
    assert!(state.cursor_compositing, "合成开关默认开");

    state.cursor = CursorState {
        pos: (10, 20),
        visible: true,
    };
    assert_eq!(state.cursor.pos, (10, 20));
    assert!(state.cursor.visible);

    // 覆盖更新（缓存语义）+ 可见性切换。
    state.cursor = CursorState {
        pos: (30, 40),
        visible: false,
    };
    assert_eq!(state.cursor.pos, (30, 40));
    assert!(!state.cursor.visible, "隐藏光标后 visible 必须为 false");

    // 合成开关独立于可见性。
    state.cursor_compositing = false;
    assert!(!state.cursor_compositing);
}

/// resize：非法尺寸（任一边为 0）拒绝且不改变状态；合法尺寸更新为
/// 物理像素。纯状态机，无 GPU。
#[test]
fn resize_validates_physical_pixels_gpu_free() {
    let mut state = RendererState {
        size: (800, 600),
        vsync: false,
        cursor: CursorState::default(),
        cursor_compositing: true,
    };
    let err = state.apply_resize((0, 600)).expect_err("零宽必须被拒绝");
    assert!(
        matches!(err, Error::InvalidConfig(ref msg) if msg.contains("size")),
        "应返回指明 size 的 InvalidConfig，实际 {err:?}"
    );
    assert_eq!(state.size, (800, 600), "失败的 resize 不得改变尺寸");

    state.apply_resize((3840, 2160)).expect("合法尺寸必须成功");
    assert_eq!(
        state.size,
        (3840, 2160),
        "resize 直接采用物理像素（不做 DPI 换算）"
    );
}

/// D7 形状缓存：同 id 不重传 GPU、换 id 才重传；非法形状被拒绝且
/// 不改变缓存。离屏（无窗口），需要 Metal 设备。
#[test]
fn cursor_shape_cache_uploads_once_per_shape() {
    let mut r = MetalRenderer::new(MetalRendererConfig {
        size: (64, 64),
        ..MetalRendererConfig::default()
    })
    .expect("需要可用的 Metal 设备（无窗口）");
    assert_eq!(r.cursor_shape_id(), None);
    assert_eq!(r.cursor_shape_uploads(), 0);

    let arrow = solid_shape(1, 8, 8, (0, 0), [0, 0, 255, 255]);
    r.set_cursor_shape(&arrow).expect("合法形状必须成功");
    assert_eq!(r.cursor_shape_id(), Some(1));
    assert_eq!(r.cursor_shape_uploads(), 1, "首次设置 = 一次 GPU 上传");

    // 同 id 重复设置：形状缓存命中，不重传。
    r.set_cursor_shape(&arrow).expect("同 id 必须命中缓存");
    r.set_cursor_shape(&arrow).expect("同 id 必须命中缓存");
    assert_eq!(r.cursor_shape_uploads(), 1, "同 id 不得重传 GPU");

    // 换 id（系统换光标样式）：重传一次。
    let beam = solid_shape(2, 8, 8, (0, 0), [255, 0, 0, 255]);
    r.set_cursor_shape(&beam).expect("新 id 必须重传");
    assert_eq!(r.cursor_shape_id(), Some(2));
    assert_eq!(r.cursor_shape_uploads(), 2);

    // 注：非法形状在 CursorShape::new 构造期即被拒（无非法实例可造，
    // 见 rc-render cursor::tests::shape_validation_rejects_invalid）；
    // 渲染器侧的 validate() 调用是防御性的第二道闸。

    // 通过 `dyn Renderer` trait 对象调用必须同样生效（`session_bridge` 经 `Box<dyn Renderer>` 下发）。
    let hand = solid_shape(3, 8, 8, (1, 1), [0, 255, 0, 255]);
    {
        let trait_obj: &mut dyn Renderer = &mut r;
        trait_obj
            .set_cursor_shape(&hand)
            .expect("dyn Renderer::set_cursor_shape 必须上传新形状");
        trait_obj.set_cursor_compositing(false);
    }
    assert_eq!(r.cursor_shape_id(), Some(3));
    assert_eq!(r.cursor_shape_uploads(), 3);
    assert!(!r.cursor_compositing_enabled());
    (&mut r as &mut dyn Renderer).set_cursor_compositing(true);
    assert!(r.cursor_compositing_enabled());
}

/// D7 真实混合（GPU 像素级证明）：黑底视频帧 + 白色不透明光标 →
/// 光标矩形内为白、矩形外为黑；alpha 混合 + 半透明 + 越界裁剪全部
/// 用回读像素断言。渲染走与生产相同的 `encode_frame`（视频 quad +
/// 光标叠加），只是目标是可回读纹理（见 test_support 文档）。
#[test]
fn cursor_overlay_composites_on_gpu_readback() {
    let mut r = MetalRenderer::new(MetalRendererConfig {
        size: (32, 32),
        ..MetalRendererConfig::default()
    })
    .expect("需要可用的 Metal 设备（无窗口）");

    // 视频帧：纯黑（BGRA (0,0,0,255)）。
    let frame_buf = ffi::test_support::pixel_buffer_bgra_filled(32, 32, [0, 0, 0, 255]);
    // 光标：4x4 全白不透明，热点 (2,2) → pos (16,16) 时矩形 [14,18)²。
    r.set_cursor_shape(&solid_shape(1, 4, 4, (2, 2), [255, 255, 255, 255]))
        .expect("上传形状");
    r.set_cursor((16, 16), true);

    let px = |data: &[u8], x: usize, y: usize| {
        let i = (y * 32 + x) * 4;
        (data[i], data[i + 1], data[i + 2], data[i + 3]) // BGRA
    };

    // 1) 不透明光标：矩形内白、外黑。
    let out = {
        let overlay = r.cursor_overlay();
        ffi::test_support::render_to_bgra_readback(&r.core_guard().gpu, &frame_buf, overlay)
            .expect("回读渲染失败")
    };
    assert_eq!(px(&out, 15, 15), (255, 255, 255, 255), "光标中心必须是白色");
    assert_eq!(px(&out, 14, 14), (255, 255, 255, 255), "矩形左上角");
    assert_eq!(
        px(&out, 17, 17),
        (255, 255, 255, 255),
        "矩形右下角（不含 18）"
    );
    assert_eq!(
        px(&out, 13, 15),
        (0, 0, 0, 255),
        "矩形外必须是黑（视频原样）"
    );
    assert_eq!(px(&out, 18, 15), (0, 0, 0, 255), "矩形右边界外");
    assert_eq!(px(&out, 0, 0), (0, 0, 0, 255), "角落");

    // 2) 半透明光标（alpha=128）：SourceOver 混合 → ~50% 灰。
    r.set_cursor_shape(&solid_shape(2, 4, 4, (2, 2), [255, 255, 255, 128]))
        .expect("上传半透明形状");
    let out = {
        let overlay = r.cursor_overlay();
        ffi::test_support::render_to_bgra_readback(&r.core_guard().gpu, &frame_buf, overlay)
            .expect("回读渲染失败")
    };
    let (b, g, rd, a) = px(&out, 15, 15);
    // 128/255 ≈ 0.502 → 255 * 0.502 ≈ 128。
    assert!(
        (120..=136).contains(&b) && (120..=136).contains(&g) && (120..=136).contains(&rd),
        "半透明混合应为 ~50% 灰，实际 BGRA=({b},{g},{rd},{a})"
    );
    assert_eq!(a, 255, "目标 alpha 保持不透明");

    // 3) 越界裁剪：pos (0,0)（热点 (2,2)）→ 矩形 [-2,2)²，可见 [0,2)²；
    //    形状只有右下 2x2 落在目标内，且不拉伸。
    r.set_cursor_shape(&solid_shape(3, 4, 4, (2, 2), [255, 255, 255, 255]))
        .expect("上传裁剪测试形状");
    r.set_cursor((0, 0), true);
    let out = {
        let overlay = r.cursor_overlay();
        ffi::test_support::render_to_bgra_readback(&r.core_guard().gpu, &frame_buf, overlay)
            .expect("回读渲染失败")
    };
    assert_eq!(
        px(&out, 0, 0),
        (255, 255, 255, 255),
        "裁剪后剩余 2x2 仍要画出"
    );
    assert_eq!(px(&out, 1, 1), (255, 255, 255, 255));
    assert_eq!(px(&out, 2, 0), (0, 0, 0, 255), "2x2 之外必须是黑");
    assert_eq!(px(&out, 0, 2), (0, 0, 0, 255));

    // 4) 完全在目标外 → overlay None（不绘制），全部黑。
    r.set_cursor((-100, -100), true);
    assert!(r.cursor_overlay().is_none(), "完全越界不得产生绘制");

    // 5) 隐藏光标 / 关合成 → None。
    r.set_cursor((16, 16), false);
    assert!(r.cursor_overlay().is_none(), "隐藏光标不得产生绘制");
    r.set_cursor((16, 16), true);
    r.set_cursor_compositing(false);
    assert!(r.cursor_overlay().is_none(), "合成关不得产生绘制");
    r.set_cursor_compositing(true);

    // 6) 未设置形状时 present 仍成功（无叠加）。
    let mut r2 = MetalRenderer::new(MetalRendererConfig {
        size: (64, 64),
        ..MetalRendererConfig::default()
    })
    .expect("需要可用的 Metal 设备");
    r2.set_cursor((10, 10), true);
    assert!(r2.cursor_overlay().is_none(), "无形状时不得产生绘制");
}

/// 构造单色方形光标形状（测试辅助）。
fn solid_shape(id: u64, w: u32, h: u32, hotspot: (u32, u32), bgra: [u8; 4]) -> CursorShape {
    CursorShape::new(id, w, h, hotspot, bgra.repeat((w * h) as usize)).expect("合法形状")
}

/// D1 + D8：离屏 layer 上 BGRA 帧零拷贝 present 冒烟；返回时间戳在
/// 「调用前采样 ~ 调用后采样」窗口内（打点在返回后，不在入口）。
#[test]
fn offscreen_present_bgra_smoke_timestamp_after_call() {
    let mut r = MetalRenderer::new(MetalRendererConfig {
        size: (64, 64),
        ..MetalRendererConfig::default()
    })
    .expect("需要可用的 Metal 设备（无窗口）");

    // D2：初始 vsync 关，layer 真值也是关。
    assert!(!r.vsync());
    assert!(
        !r.core_guard().gpu.display_sync_enabled(),
        "layer.displaySyncEnabled 初始必须为 false"
    );

    let buf = ffi::test_support::pixel_buffer_bgra(64, 64);
    let before = Timestamp::since(r.session_start(), Instant::now());
    let ts = r
        .present(cv_frame(&buf, 64, 64))
        .expect("离屏 present 应成功");
    let after = Timestamp::since(r.session_start(), Instant::now());

    assert_eq!(r.present_count(), 1);
    assert!(
        ts >= before && ts <= after,
        "D8: 呈现时间戳 {ts:?} 必须落在调用窗口 [{before:?}, {after:?}] 内（返回后打点）"
    );
}

/// NV12（'420v'，SCK / VideoToolbox 的真实输出格式）零拷贝路径 +
/// resize 物理像素落到 layer 真值。
#[test]
fn offscreen_present_nv12_and_resize_physical_pixels() {
    let mut r = MetalRenderer::new(MetalRendererConfig {
        size: (320, 180),
        ..MetalRendererConfig::default()
    })
    .expect("需要可用的 Metal 设备（无窗口）");

    let buf = ffi::test_support::pixel_buffer_nv12(320, 180);
    let ts = r
        .present(cv_frame(&buf, 320, 180))
        .expect("NV12 零拷贝 present 应成功");
    assert!(ts >= Timestamp(0));
    assert_eq!(r.present_count(), 1);

    // resize：物理像素直落 drawableSize（不走 points/backingScale 换算）。
    r.resize((1280, 720)).expect("合法 resize");
    assert_eq!(r.size(), (1280, 720));
    assert_eq!(
        r.core_guard().gpu.drawable_size(),
        (1280, 720),
        "drawableSize 必须等于物理像素"
    );

    // vsync 开关落到 layer 真值（D2 语义可翻转，仅诊断/对比测试才打开）。
    r.set_vsync(true);
    assert!(r.vsync());
    assert!(r.core_guard().gpu.display_sync_enabled());
    r.set_vsync(false);
    assert!(!r.core_guard().gpu.display_sync_enabled());
}

/// D1 错误路径：CPU 帧被明确拒绝（不偷偷走 CPU 上传），状态不变。
#[test]
fn present_rejects_cpu_frame_without_state_change() {
    let mut r = MetalRenderer::new(MetalRendererConfig {
        size: (64, 64),
        ..MetalRendererConfig::default()
    })
    .expect("需要可用的 Metal 设备（无窗口）");

    let err = r.present(cpu_frame(64, 64)).expect_err("CPU 帧必须被拒绝");
    assert!(
        matches!(err, Error::InvalidFrame(ref msg) if msg.contains("CVPixelBuffer")),
        "应返回指明零拷贝路径的 InvalidFrame，实际 {err:?}"
    );
    assert_eq!(r.present_count(), 0, "失败的 present 不计入呈现次数");
}

/// 错误路径：声明的帧尺寸与 CVPixelBuffer 实际尺寸不一致 → InvalidFrame。
#[test]
fn present_rejects_declared_size_mismatch() {
    let mut r = MetalRenderer::new(MetalRendererConfig {
        size: (64, 64),
        ..MetalRendererConfig::default()
    })
    .expect("需要可用的 Metal 设备（无窗口）");

    let buf = ffi::test_support::pixel_buffer_bgra(64, 64);
    // 声明 320x180，实际 64x64。
    let err = r
        .present(cv_frame(&buf, 320, 180))
        .expect_err("尺寸不一致必须被拒绝");
    assert!(
        matches!(err, Error::InvalidFrame(ref msg) if msg.contains("不一致")),
        "应返回尺寸不一致的 InvalidFrame，实际 {err:?}"
    );
    assert_eq!(r.present_count(), 0);
}

/// 真机（D2 + 预算）：离屏 layer、vsync 关，连续 present 300 帧。
///
/// # 两段量分开测（本机实测结论，见 concerns）
/// - **present 调用成本**（wrap + 编码 + presentDrawable + commit，
///   drawable 在计时窗口外预取）：等价 Windows `Present(0)` 的调用耗时，
///   是 D2 能控制的段，断言 P50 ≤ 2ms；
/// - **完整路径**（含 nextDrawable）：离屏（不挂窗口）layer 的 drawable
///   回收按合成器节奏进行（本机 120Hz XDR ≈ 8.3ms/枚，与
///   displaySyncEnabled 无关——该开关只作用于挂到窗口上的层），
///   因此这一段只如实输出数字、不做 ≤2ms 断言；挂窗口后的完整路径
///   ≤2ms 断言在 `tests/window_present.rs`（真实 NSWindow，`window-bench`
///   feature——NSWindow 是 MainThreadOnly，只有 harness=false 的
///   `fn main` 在主线程；本机实测 P50=0.347ms）。
///
/// `--nocapture` 输出两段的 P50/P90/P99/max。
#[test]
#[ignore = "requires macOS + GPU session"]
fn present_with_vsync_off_under_2ms() {
    let mut r = MetalRenderer::new(MetalRendererConfig {
        size: (1920, 1080),
        ..MetalRendererConfig::default()
    })
    .expect("需要可用的 Metal 设备");
    assert!(
        !r.core_guard().gpu.display_sync_enabled(),
        "vsync 必须关（D2）"
    );

    // 真实路径：NV12 1080p（SCK / VideoToolbox 输出格式）零拷贝采样。
    let buf = ffi::test_support::pixel_buffer_nv12(1920, 1080);
    let frame = cv_frame(&buf, 1920, 1080);

    // 预热 30 帧（drawable 池 / 驱动首次提交路径），不计时。
    for _ in 0..30 {
        r.present(frame.clone()).expect("预热 present 失败");
    }

    const N: usize = 300;

    // 段 A：present 调用成本（drawable 预取，流水线模式）。
    let ptr = ffi::test_support::as_opaque_ptr(&buf);
    let mut drawable = r.core_guard().gpu.next_drawable().expect("预取 drawable");
    let mut call_ms = Vec::with_capacity(N);
    for _ in 0..N {
        let t0 = Instant::now();
        {
            let mut core = r.core_guard();
            let (src, keep) = core.gpu.wrap_buffer(ptr, (1920, 1080)).expect("wrap 失败");
            core.gpu
                .draw_present_commit(&drawable, src, keep, None, false)
                .expect("present 失败");
        }
        call_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        // 下一帧的 drawable 在计时窗口外预取（nextDrawable 可能等
        // CoreAnimation 回收，不属于 present 调用本身的成本）。
        drawable = r.core_guard().gpu.next_drawable().expect("预取 drawable");
    }
    call_ms.sort_by(|a, b| a.partial_cmp(b).expect("无 NaN"));
    let call_p50 = call_ms[N / 2];
    let call_p90 = call_ms[(N * 90) / 100];
    let call_p99 = call_ms[(N * 99) / 100];
    let call_max = call_ms[N - 1];
    println!(
        "present 调用(vsync off, 1080p NV12, {N} 帧, drawable 预取): \
         P50={call_p50:.3}ms P90={call_p90:.3}ms P99={call_p99:.3}ms max={call_max:.3}ms"
    );
    assert!(
        call_p50 <= 2.0,
        "present 调用 P50={call_p50:.3}ms 超过 2ms 呈现预算（任务卡 T05 / D2）"
    );

    // 段 B：完整路径（含 nextDrawable）—— 只输出，不断言（离屏层的
    // drawable 回收按合成器节奏，见本测试文档与 concerns）。
    let mut full_ms = Vec::with_capacity(N);
    for _ in 0..N {
        let t0 = Instant::now();
        r.present(frame.clone()).expect("计时 present 失败");
        full_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    full_ms.sort_by(|a, b| a.partial_cmp(b).expect("无 NaN"));
    println!(
        "present 完整路径(含 nextDrawable, {N} 帧): P50={:.3}ms P90={:.3}ms \
         P99={:.3}ms max={:.3}ms（离屏 drawable 回收 = 合成器节奏，预期 ~8.3ms@120Hz）",
        full_ms[N / 2],
        full_ms[(N * 90) / 100],
        full_ms[(N * 99) / 100],
        full_ms[N - 1]
    );
}

#[test]
fn still_overlay_is_lazily_allocated_until_first_tile() {
    let mut r = MetalRenderer::new(MetalRendererConfig {
        size: (16, 16),
        ..MetalRendererConfig::default()
    })
    .expect("需要 Metal 设备");
    assert!(
        !r.core_guard().gpu.has_still_overlay_texture(),
        "初始应惰性未分配"
    );

    let buf = ffi::test_support::pixel_buffer_bgra_filled(16, 16, [10, 20, 30, 255]);
    r.present(cv_frame(&buf, 16, 16)).expect("present");
    r.invalidate_still_tiles(&[Rect::new(0, 0, 4, 4)]);
    r.clear_still_tiles();
    assert!(
        !r.core_guard().gpu.has_still_overlay_texture(),
        "常态动态帧 + clear/invalidate 不得提前分配叠加纹理"
    );
}

#[test]
fn still_overlay_composites_rgba8_and_bgra8_and_clears_without_ghosting() {
    let mut r = MetalRenderer::new(MetalRendererConfig {
        size: (16, 16),
        ..MetalRendererConfig::default()
    })
    .expect("需要 Metal 设备");
    let base_bgra = [10u8, 20, 30, 255];
    let buf = ffi::test_support::pixel_buffer_bgra_filled(16, 16, base_bgra);
    r.present(cv_frame(&buf, 16, 16)).expect("present base");

    let pixel_at = |pixels: &[u8], x: usize, y: usize| -> [u8; 4] {
        let i = (y * 16 + x) * 4;
        [pixels[i], pixels[i + 1], pixels[i + 2], pixels[i + 3]]
    };

    // 1) Rgba8 tile 上传到 (2, 2, 4, 4) -> GPU 回读（BGRA）应精确匹配且边界无暗边。
    let rgba_tile = [200u8, 100, 50, 255].repeat(4 * 4);
    r.apply_still_tile(&StillTilePatch {
        stream_epoch: 1,
        base_frame_seq: 1,
        rect: Rect::new(2, 2, 4, 4),
        format: PixelFormat::Rgba8,
        pixels: rgba_tile,
    })
    .expect("apply Rgba8 tile");
    assert!(r.core_guard().gpu.has_still_overlay_texture());
    assert!(r.core_guard().has_still_overlay);

    let fb = {
        let core = r.core_guard();
        ffi::test_support::render_to_bgra_readback_with_still(
            &core.gpu,
            &buf,
            None,
            core.has_still_overlay,
        )
        .expect("readback 1")
    };
    assert_eq!(pixel_at(&fb, 3, 3), [50, 100, 200, 255]);
    assert_eq!(
        pixel_at(&fb, 1, 2),
        base_bgra,
        "nearest 采样紧邻边界不得混合出暗边"
    );
    assert_eq!(pixel_at(&fb, 0, 0), base_bgra);

    // 2) Bgra8 tile 上传到 (8, 8, 4, 4)。
    let bgra_tile = [40u8, 120, 220, 255].repeat(4 * 4);
    r.apply_still_tile(&StillTilePatch {
        stream_epoch: 1,
        base_frame_seq: 1,
        rect: Rect::new(8, 8, 4, 4),
        format: PixelFormat::Bgra8,
        pixels: bgra_tile,
    })
    .expect("apply Bgra8 tile");

    let fb2 = {
        let core = r.core_guard();
        ffi::test_support::render_to_bgra_readback_with_still(
            &core.gpu,
            &buf,
            None,
            core.has_still_overlay,
        )
        .expect("readback 2")
    };
    assert_eq!(pixel_at(&fb2, 3, 3), [50, 100, 200, 255]);
    assert_eq!(pixel_at(&fb2, 9, 9), [40, 120, 220, 255]);

    // 3) 局部失效 (2, 2, 4, 4)：该块回退视频底座，(8, 8) 块仍保留。
    r.invalidate_still_tiles(&[Rect::new(2, 2, 4, 4)]);
    let fb3 = {
        let core = r.core_guard();
        ffi::test_support::render_to_bgra_readback_with_still(
            &core.gpu,
            &buf,
            None,
            core.has_still_overlay,
        )
        .expect("readback 3")
    };
    assert_eq!(pixel_at(&fb3, 3, 3), base_bgra);
    assert_eq!(pixel_at(&fb3, 9, 9), [40, 120, 220, 255]);

    // 4) O(1) clear_still_tiles 后立即恢复视频底座，且再次进入静止时旧块不幽灵重现。
    r.clear_still_tiles();
    assert!(!r.core_guard().has_still_overlay);
    let fb4 = {
        let core = r.core_guard();
        ffi::test_support::render_to_bgra_readback_with_still(
            &core.gpu,
            &buf,
            None,
            core.has_still_overlay,
        )
        .expect("readback 4")
    };
    assert_eq!(pixel_at(&fb4, 9, 9), base_bgra);

    r.apply_still_tile(&StillTilePatch {
        stream_epoch: 1,
        base_frame_seq: 2,
        rect: Rect::new(0, 0, 2, 2),
        format: PixelFormat::Rgba8,
        pixels: [10u8, 250, 30, 255].repeat(2 * 2),
    })
    .expect("re-enter stillness");
    let fb5 = {
        let core = r.core_guard();
        ffi::test_support::render_to_bgra_readback_with_still(
            &core.gpu,
            &buf,
            None,
            core.has_still_overlay,
        )
        .expect("readback 5")
    };
    assert_eq!(pixel_at(&fb5, 0, 0), [30, 250, 10, 255]);
    assert_eq!(pixel_at(&fb5, 9, 9), base_bgra, "旧静帧块不得幽灵残留");

    // 5) 超过 MAX_TRACKED_DIRTY_RECTS (64) 后退回带状全图清零，同样零幽灵残留。
    for idx in 0..70u32 {
        let x = idx % 16;
        let y = (idx / 16) % 16;
        r.apply_still_tile(&StillTilePatch {
            stream_epoch: 1,
            base_frame_seq: 3,
            rect: Rect::new(x, y, 1, 1),
            format: PixelFormat::Rgba8,
            pixels: vec![240, 20, 20, 255],
        })
        .expect("upload >64 dirty rects");
    }
    r.clear_still_tiles();
    r.apply_still_tile(&StillTilePatch {
        stream_epoch: 1,
        base_frame_seq: 4,
        rect: Rect::new(15, 15, 1, 1),
        format: PixelFormat::Rgba8,
        pixels: vec![10, 20, 250, 255],
    })
    .expect("re-enter after overflow clear");
    let fb6 = {
        let core = r.core_guard();
        ffi::test_support::render_to_bgra_readback_with_still(
            &core.gpu,
            &buf,
            None,
            core.has_still_overlay,
        )
        .expect("readback 6")
    };
    assert_eq!(pixel_at(&fb6, 15, 15), [250, 20, 10, 255]);
    assert_eq!(
        pixel_at(&fb6, 2, 2),
        base_bgra,
        "超过 64 脏矩形退回带状清零后不得幽灵残留"
    );
}

#[test]
fn still_overlay_rejects_invalid_patches_without_allocating() {
    let mut r = MetalRenderer::new(MetalRendererConfig {
        size: (16, 16),
        ..MetalRendererConfig::default()
    })
    .expect("需要 Metal 设备");

    let bad_cases = [
        StillTilePatch {
            stream_epoch: 1,
            base_frame_seq: 1,
            rect: Rect::new(0, 0, 0, 4),
            format: PixelFormat::Rgba8,
            pixels: vec![],
        },
        StillTilePatch {
            stream_epoch: 1,
            base_frame_seq: 1,
            rect: Rect::new(0, 0, 2, 2),
            format: PixelFormat::Nv12,
            pixels: vec![0; 16],
        },
        StillTilePatch {
            stream_epoch: 1,
            base_frame_seq: 1,
            rect: Rect::new(14, 14, 4, 4),
            format: PixelFormat::Rgba8,
            pixels: vec![0; 64],
        },
        StillTilePatch {
            stream_epoch: 1,
            base_frame_seq: 1,
            rect: Rect::new(0, 0, 2, 2),
            format: PixelFormat::Rgba8,
            pixels: vec![0; 12],
        },
    ];

    for bad in &bad_cases {
        let err = r.apply_still_tile(bad).unwrap_err();
        assert!(
            matches!(err, Error::InvalidFrame(_)),
            "unexpected err: {err:?}"
        );
    }
    assert!(!r.core_guard().gpu.has_still_overlay_texture());
}

#[test]
fn async_present_validates_synchronously_and_coalesces_bursts_without_blocking() {
    let mut r = MetalRenderer::new(MetalRendererConfig {
        size: (64, 64),
        async_present: true,
        ..MetalRendererConfig::default()
    })
    .expect("需要可用的 Metal 设备");

    // 非法 CPU 帧和尺寸不匹配帧仍须同步返回 InvalidFrame。
    assert!(matches!(
        r.present(cpu_frame(64, 64)),
        Err(Error::InvalidFrame(_))
    ));
    let buf = ffi::test_support::pixel_buffer_nv12(64, 64);
    assert!(matches!(
        r.present(cv_frame(&buf, 128, 64)),
        Err(Error::InvalidFrame(_))
    ));
    assert_eq!(r.present_count(), 0);

    // 连续高速突发提交 20 帧：present 调用绝不被离屏 layer ~8.3ms nextDrawable 回收阻塞。
    let t0 = Instant::now();
    for _ in 0..20 {
        r.present(cv_frame(&buf, 64, 64))
            .expect("异步 present 应成功");
    }
    let elapsed = t0.elapsed();
    assert_eq!(r.present_count(), 20);
    assert!(
        elapsed < Duration::from_millis(50),
        "20 帧异步 present 应非阻塞快速返回（实际 {elapsed:?}，若同步等 20 次离屏 nextDrawable 会 >120ms）"
    );
    assert!(
        r.superseded_present_count() > 0,
        "高速突发提交下 1-slot 邮箱应合并未上屏旧帧"
    );

    // 并发 resize / set_vsync / apply_still_tile 必须通过邮箱串行到 `rc-metal-present` 线程，绝不死锁或阻塞。
    let t_ops = Instant::now();
    r.resize((128, 128)).expect("async resize 应成功");
    assert_eq!(r.size(), (128, 128));
    r.set_vsync(true);
    assert!(r.vsync());
    r.set_vsync(false);
    assert!(!r.vsync());
    let patch = StillTilePatch {
        stream_epoch: 1,
        base_frame_seq: 1,
        rect: Rect::new(0, 0, 8, 8),
        format: PixelFormat::Rgba8,
        pixels: [120u8, 130, 140, 255].repeat(8 * 8),
    };
    r.apply_still_tile(&patch)
        .expect("async apply_still_tile 应非阻塞成功");
    assert!(
        t_ops.elapsed() < Duration::from_millis(50),
        "async resize/set_vsync/apply_still_tile 耗时过长: {:?}",
        t_ops.elapsed()
    );
    // Drop 应干净退出并回收 `rc-metal-present` 线程。
    drop(r);
}

#[test]
fn anti_burst_pacer_absorbs_early_bursts_without_delaying_wakeup_or_60fps() {
    let mut p = AntiBurstPacer::new(120);
    let t0 = Instant::now();
    // 首帧零等待
    assert_eq!(p.compute_wait(t0), Duration::ZERO);
    // 紧邻 5.5ms 早到突发帧：补齐至 ~8.33ms（等待 ~2.83ms，不超过半周期 4.16ms）
    let w_early = p.compute_wait(t0 + Duration::from_micros(5_500));
    assert!(w_early >= Duration::from_micros(2_700) && w_early <= Duration::from_micros(3_000));
    // 60fps 流（间隔 16.67ms >= 2T）：零等待重锚
    assert_eq!(
        p.compute_wait(t0 + Duration::from_micros(30_000)),
        Duration::ZERO
    );
    // 极端连发（0.5ms 后立即到）：等待严格封顶 <= T/2 (~4.16ms)
    let w_cap = p.compute_wait(t0 + Duration::from_micros(30_500));
    assert!(w_cap <= Duration::from_micros(4_200));

    // 晚到帧（dt = 15.5ms，介于 T 与 2T 之间）必须以真实提交时刻重锚，
    // 紧随其后 5.5ms 追赶突发帧仍须得到间隔保护，避免撞进同一扫描周期。
    let t_late_base = t0 + Duration::from_micros(100_000);
    assert_eq!(p.compute_wait(t_late_base), Duration::ZERO);
    let t_late = t_late_base + Duration::from_micros(15_500);
    assert_eq!(p.compute_wait(t_late), Duration::ZERO);
    let w_catchup = p.compute_wait(t_late + Duration::from_micros(5_500));
    assert!(
        w_catchup >= Duration::from_micros(2_700) && w_catchup <= Duration::from_micros(3_000),
        "晚到帧后的紧邻追赶突发应等待 ~2.83ms，实际 {w_catchup:?}"
    );
}

#[test]
fn async_present_does_not_contend_with_core_lock_held_by_gpu_commit() {
    let mut r = MetalRenderer::new(MetalRendererConfig {
        size: (64, 64),
        vsync: false,
        async_present: true,
        retain_last_frame: true,
        ..MetalRendererConfig::default()
    })
    .expect("需要 Metal 设备");
    let buf = ffi::test_support::pixel_buffer_bgra_filled(64, 64, [20, 40, 60, 255]);

    // 模拟后台 `rc-metal-present` 线程在冷 GPU 唤醒时持续持有 `self.core.lock()` 50ms：
    // 异步 `present()` 必须完全不碰 `self.core.lock()`，在 < 10ms 内非阻塞返回且更新保留末帧。
    let core_clone = std::sync::Arc::clone(&r.core);
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let holder = std::thread::spawn(move || {
        let _guard = core_clone.lock().unwrap_or_else(|e| e.into_inner());
        let _ = held_tx.send(());
        let _ = release_rx.recv_timeout(Duration::from_secs(2));
    });
    held_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("holder acquired core lock");

    let t0 = Instant::now();
    r.present(cv_frame(&buf, 64, 64))
        .expect("async present must succeed while core lock is held");
    let elapsed = t0.elapsed();
    assert!(
        elapsed < Duration::from_millis(10),
        "async present must not block on core.lock() (elapsed={elapsed:?})"
    );
    assert!(
        r.has_retained_last_frame(),
        "async present must update last_frame_slot without waiting for core.lock()"
    );

    let _ = release_tx.send(());
    holder.join().expect("holder join");

    // 释放 core 锁后，apply_still_tile 必须能读取 last_frame_slot 并正常重呈。
    let patch = StillTilePatch {
        stream_epoch: 1,
        base_frame_seq: 1,
        rect: Rect::new(0, 0, 8, 8),
        format: PixelFormat::Rgba8,
        pixels: [100u8, 120, 140, 255].repeat(8 * 8),
    };
    r.apply_still_tile(&patch)
        .expect("apply_still_tile must read async last_frame_slot");
    drop(r);
}
