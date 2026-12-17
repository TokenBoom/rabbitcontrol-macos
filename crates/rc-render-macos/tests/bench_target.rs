//! 光学视觉条码闭环基准探针（`window-bench` + `bench-metrics`，harness = false，零 `unsafe`）。
//!
//! 铺满主屏绘制受控测试画面与左上角 Y 平面条码（`frame_id` / `event_seq` /
//! `cursor_x` / `cursor_y`），并通过 `MTLDrawable::addPresentedHandler` 捕获
//! 真实硬件扫描上屏时刻 `src_presented_us`，经 UDP 回传给 `rc-cli bench`。

#[cfg(not(all(
    target_os = "macos",
    feature = "window-bench",
    feature = "bench-metrics"
)))]
fn main() {
    eprintln!("bench_target 仅在 macOS + --features \"window-bench bench-metrics\" 下可用");
}

#[cfg(all(
    target_os = "macos",
    feature = "window-bench",
    feature = "bench-metrics"
))]
fn main() {
    use std::collections::VecDeque;
    use std::net::{SocketAddr, UdpSocket};
    use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, AtomicU8, Ordering};
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::{Duration, Instant};

    use rc_decode::DecodedFrame;
    use rc_render::Renderer;
    use rc_render_macos::barcode::{
        encode_barcode_y, BarcodePayload, BARCODE_HEIGHT, BARCODE_WIDTH,
    };
    use rc_render_macos::{
        media_time_us, window_bench, MetalRenderer, MetalRendererConfig, PresentTimingSample,
    };

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Mode {
        Anim,
        Static,
        Interactive,
        Wakeup,
    }

    #[derive(Clone, Copy, Default)]
    struct WakeState {
        event_gen: u64,
        is_sleeping: bool,
        wakeup_epoch: u32,
        wakeup_first_event_seq: u16,
        wakeup_first_recv_us: u64,
    }

    #[derive(Clone, Copy)]
    struct FrameMeta {
        frame_id: u16,
        event_seq: u16,
        cursor_x: u16,
        cursor_y: u16,
        event_recv_us: u64,
        wakeup_epoch: u32,
        wakeup_first_event_seq: u16,
        wakeup_first_recv_us: u64,
        is_wakeup_first_frame: bool,
        click_down_seq: u32,
        click_count: u16,
        is_dragging: bool,
        scroll_seq: u32,
        scroll_accum_tenths: i32,
        key_down_seq: u32,
        key_up_seq: u32,
        last_keycode: u16,
        last_key_mods: u8,
        key_is_down: bool,
        key_recv_us: u64,
    }

    let mut mode = Mode::Anim;
    let mut fps: u32 = 60;
    let mut udp_target: Option<SocketAddr> = None;

    // harness=false 的手动工具没有自动用例。仅响应 nextest 的枚举，避免打开全屏窗口。
    if std::env::args().skip(1).eq(["--list", "--format", "terse"])
        || std::env::args()
            .skip(1)
            .eq(["--list", "--format", "terse", "--ignored"])
    {
        return;
    }
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--mode" => {
                let val = args.next().unwrap_or_default();
                mode = match val.as_str() {
                    "anim" => Mode::Anim,
                    "static" => Mode::Static,
                    "interactive" => Mode::Interactive,
                    "wakeup" => Mode::Wakeup,
                    other => {
                        eprintln!("bench_target: 未知 --mode {other}");
                        std::process::exit(2);
                    }
                };
            }
            "--fps" => {
                fps = args
                    .next()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(60)
                    .clamp(1, 240);
            }
            "--udp-report" => {
                let raw = args.next().unwrap_or_default();
                udp_target = Some(raw.parse::<SocketAddr>().unwrap_or_else(|e| {
                    eprintln!("bench_target: 无效 --udp-report {raw}: {e}");
                    std::process::exit(2);
                }));
            }
            other => {
                eprintln!("bench_target: 未知参数 {other}");
                std::process::exit(2);
            }
        }
    }

    let mtm = objc2::MainThreadMarker::new().expect("bench_target main 必须在主线程");
    let (win, size) =
        window_bench::fullscreen_window_with_metal_layer(mtm).expect("创建全屏探针窗失败");
    win.set_level(25);
    win.set_ignores_mouse_events(false);
    win.set_accepts_mouse_moved(true);

    {
        use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy};
        let app = NSApplication::sharedApplication(mtm);
        app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
        #[allow(deprecated)]
        app.activateIgnoringOtherApps(true);
    }
    win.make_key_and_order_front();

    // 共享输入事件原子状态与唤醒条件变量。
    let packed_input = Arc::new(AtomicU64::new(0));
    let event_recv_us = Arc::new(AtomicU64::new(0));
    let click_down_seq = Arc::new(AtomicU32::new(0));
    let last_click_count = Arc::new(AtomicU32::new(0));
    let is_dragging = Arc::new(AtomicBool::new(false));
    let scroll_seq = Arc::new(AtomicU32::new(0));
    let scroll_accum_tenths = Arc::new(AtomicI32::new(0));
    let key_down_seq = Arc::new(AtomicU32::new(0));
    let key_up_seq = Arc::new(AtomicU32::new(0));
    let last_keycode = Arc::new(AtomicU32::new(0));
    let last_key_mods = Arc::new(AtomicU32::new(0));
    let key_is_down = Arc::new(AtomicBool::new(false));
    let key_event_recv_us = Arc::new(AtomicU64::new(0));
    let wake_pair = Arc::new((Mutex::new(WakeState::default()), Condvar::new()));

    let key_udp_sock = udp_target.and_then(|addr| {
        UdpSocket::bind("127.0.0.1:0")
            .ok()
            .map(|s| (Arc::new(s), addr))
    });

    let _key_monitor = if mode == Mode::Interactive {
        let kd_c = Arc::clone(&key_down_seq);
        let ku_c = Arc::clone(&key_up_seq);
        let kc_c = Arc::clone(&last_keycode);
        let km_c = Arc::clone(&last_key_mods);
        let kdown_c = Arc::clone(&key_is_down);
        let krecv_c = Arc::clone(&key_event_recv_us);
        let wake_k = Arc::clone(&wake_pair);
        let udp_k = key_udp_sock.clone();
        window_bench::install_keyboard_monitor(
            mtm,
            Arc::new(move |kev: window_bench::BenchKeyEvent| {
                let now_us = media_time_us();
                kc_c.store(u32::from(kev.keycode), Ordering::Relaxed);
                km_c.store(u32::from(kev.mod_bits), Ordering::Relaxed);
                krecv_c.store(now_us, Ordering::Relaxed);
                let seq = match kev.kind {
                    window_bench::BenchKeyKind::KeyDown => {
                        kdown_c.store(true, Ordering::Relaxed);
                        kd_c.fetch_add(1, Ordering::Relaxed) + 1
                    }
                    window_bench::BenchKeyKind::KeyUp => {
                        kdown_c.store(false, Ordering::Relaxed);
                        ku_c.fetch_add(1, Ordering::Relaxed) + 1
                    }
                    window_bench::BenchKeyKind::FlagsChanged => kd_c.load(Ordering::Relaxed),
                };
                if let Some((ref sock, addr)) = udp_k {
                    let is_down = kev.kind == window_bench::BenchKeyKind::KeyDown;
                    let is_up = kev.kind == window_bench::BenchKeyKind::KeyUp;
                    let line = format!(
                        "{{\"kind\":\"key\",\"seq\":{},\"keycode\":{},\"mods\":{},\"down\":{},\"up\":{},\"recv_us\":{}}}\n",
                        seq, kev.keycode, kev.mod_bits, is_down, is_up, now_us
                    );
                    let _ = sock.send_to(line.as_bytes(), addr);
                }
                let (lock, cvar) = &*wake_k;
                let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
                g.event_gen = g.event_gen.wrapping_add(1);
                cvar.notify_one();
            }),
        )
    } else {
        None
    };

    let _monitor = if matches!(mode, Mode::Interactive | Mode::Wakeup) {
        let packed_clone = Arc::clone(&packed_input);
        let recv_clone = Arc::clone(&event_recv_us);
        let click_seq_c = Arc::clone(&click_down_seq);
        let click_cnt_c = Arc::clone(&last_click_count);
        let dragging_c = Arc::clone(&is_dragging);
        let scroll_seq_c = Arc::clone(&scroll_seq);
        let scroll_accum_c = Arc::clone(&scroll_accum_tenths);
        let wake_clone = Arc::clone(&wake_pair);
        let next_seq = Arc::new(AtomicU64::new(1));
        window_bench::install_local_mouse_monitor(
            mtm,
            f64::from(size.1),
            Arc::new(move |ev: window_bench::BenchMouseEvent| {
                let now_us = media_time_us();
                match ev.kind {
                    window_bench::BenchMouseKind::LeftDown => {
                        click_seq_c.fetch_add(1, Ordering::Relaxed);
                        click_cnt_c.store(ev.click_count.max(0) as u32, Ordering::Relaxed);
                        dragging_c.store(true, Ordering::Relaxed);
                    }
                    window_bench::BenchMouseKind::LeftDragged => {
                        dragging_c.store(true, Ordering::Relaxed);
                    }
                    window_bench::BenchMouseKind::LeftUp => {
                        dragging_c.store(false, Ordering::Relaxed);
                    }
                    window_bench::BenchMouseKind::ScrollWheel { delta_y } => {
                        scroll_seq_c.fetch_add(1, Ordering::Relaxed);
                        let dt = (delta_y * 10.0).round() as i32;
                        scroll_accum_c.fetch_add(dt, Ordering::Relaxed);
                    }
                    window_bench::BenchMouseKind::Moved => {}
                }
                // 避免 16 位回绕产出 0（报告侧将 event_seq == 0 视为无事件）。
                let seq = ((next_seq.fetch_add(1, Ordering::Relaxed) % 65_535) + 1) as u16;
                let cx = ev.x.round().clamp(0.0, f64::from(u16::MAX)) as u16;
                let cy = ev.y.round().clamp(0.0, f64::from(u16::MAX)) as u16;
                let packed = (u64::from(seq) << 32) | (u64::from(cx) << 16) | u64::from(cy);
                recv_clone.store(now_us, Ordering::Relaxed);
                packed_clone.store(packed, Ordering::Release);
                let (lock, cvar) = &*wake_clone;
                let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
                g.event_gen = g.event_gen.wrapping_add(1);
                if g.is_sleeping {
                    g.is_sleeping = false;
                    g.wakeup_epoch = g.wakeup_epoch.wrapping_add(1);
                    g.wakeup_first_event_seq = seq;
                    g.wakeup_first_recv_us = now_us;
                }
                cvar.notify_one();
            }),
        )
    } else {
        None
    };

    let layer_ptr = win.layer_ptr() as usize;
    let render_handle = std::thread::Builder::new()
        .name("rc-bench-target-render".into())
        .spawn(move || {
            let mut renderer = MetalRenderer::from_raw_layer(
                layer_ptr as *mut _,
                MetalRendererConfig {
                    size,
                    // 保持 vsync=false，避免与上层接收小窗同屏合成时触发 macOS ProMotion
                    // VSync 滑拍（实测 fullscreen vsync=true 仅 108–109fps）；由下方网格锚定
                    // 节拍器严格按目标帧率推进。
                    vsync: false,
                    ..MetalRendererConfig::default()
                },
            )
            .expect("探针 MetalRenderer 创建失败");

            const PACER_MODE_SW_TIMER: u8 = 0;
            const PACER_MODE_DISPLAYLINK: u8 = 1;
            const PACER_MODE_SW_FALLBACK: u8 = 2;

            let dropped_zero_present = Arc::new(AtomicU64::new(0));
            let pacer_mode = Arc::new(AtomicU8::new(if mode == Mode::Anim {
                PACER_MODE_SW_FALLBACK
            } else {
                PACER_MODE_SW_TIMER
            }));

            let meta_ring = Arc::new(Mutex::new(VecDeque::<FrameMeta>::with_capacity(64)));
            if let Some(addr) = udp_target {
                let sock = UdpSocket::bind("127.0.0.1:0").expect("绑定探针 UDP 失败");
                let ring_cb = Arc::clone(&meta_ring);
                let dropped_zero_cb = Arc::clone(&dropped_zero_present);
                let pacer_mode_cb = Arc::clone(&pacer_mode);
                renderer.set_present_timing_sink(Some(Arc::new(
                    move |sample: PresentTimingSample| {
                        let meta = {
                            let mut ring = ring_cb.lock().unwrap_or_else(|e| e.into_inner());
                            ring.iter()
                                .position(|m| u64::from(m.frame_id) == sample.frame_tag)
                                .and_then(|idx| ring.remove(idx))
                        };
                        if sample.presented_us == 0 {
                            if meta.is_some() {
                                dropped_zero_cb.fetch_add(1, Ordering::Relaxed);
                            }
                            return;
                        }
                        if let Some(m) = meta {
                            let dzp = dropped_zero_cb.load(Ordering::Relaxed);
                            let pm = match pacer_mode_cb.load(Ordering::Acquire) {
                                PACER_MODE_DISPLAYLINK => "displaylink",
                                PACER_MODE_SW_FALLBACK => "sw_fallback",
                                _ => "sw_timer",
                            };
                            let line = format!(
                                "{{\"frame_id\":{},\"src_presented_us\":{},\"event_seq\":{},\"cursor_x\":{},\"cursor_y\":{},\"event_recv_us\":{},\"wakeup_epoch\":{},\"wakeup_first_event_seq\":{},\"wakeup_first_recv_us\":{},\"is_wakeup_first_frame\":{},\"dropped_zero_present\":{},\"pacer_mode\":\"{}\",\"click_down_seq\":{},\"click_count\":{},\"is_dragging\":{},\"scroll_seq\":{},\"scroll_accum_tenths\":{},\"key_down_seq\":{},\"key_up_seq\":{},\"last_keycode\":{},\"last_key_mods\":{},\"key_is_down\":{},\"key_recv_us\":{}}}\n",
                                m.frame_id,
                                sample.presented_us,
                                m.event_seq,
                                m.cursor_x,
                                m.cursor_y,
                                m.event_recv_us,
                                m.wakeup_epoch,
                                m.wakeup_first_event_seq,
                                m.wakeup_first_recv_us,
                                m.is_wakeup_first_frame,
                                dzp,
                                pm,
                                m.click_down_seq,
                                m.click_count,
                                m.is_dragging,
                                m.scroll_seq,
                                m.scroll_accum_tenths,
                                m.key_down_seq,
                                m.key_up_seq,
                                m.last_keycode,
                                m.last_key_mods,
                                m.key_is_down,
                                m.key_recv_us
                            );
                            let _ = sock.send_to(line.as_bytes(), addr);
                        }
                    },
                )));
            }

            let make_frame = |src: &window_bench::BenchFrameSource| {
                let (w, h) = src.size();
                DecodedFrame {
                    texture: rc_capture::FrameTexture::CVPixelBuffer(src.ptr()),
                    decode_done_ts: rc_types::Timestamp(0),
                    width: w,
                    height: h,
                }
            };

            let ring: Vec<_> = (0..4)
                .map(|_| {
                    window_bench::BenchFrameSource::nv12(size.0, size.1)
                        .expect("创建探针 NV12 帧源失败")
                })
                .collect();

            if mode == Mode::Static {
                let warmup_code = encode_barcode_y(BarcodePayload::default());
                for src in &ring {
                    src.paint_bench_frame(
                        &warmup_code,
                        BARCODE_WIDTH,
                        BARCODE_HEIGHT,
                        None,
                        None,
                        None,
                    )
                    .expect("静止模式预热绘制失败");
                    renderer.set_next_frame_tag(0);
                    renderer.present(make_frame(src)).expect("present 失败");
                    std::thread::sleep(Duration::from_millis(20));
                }

                let payload = BarcodePayload {
                    frame_id: 1,
                    ..BarcodePayload::default()
                };
                let barcode = encode_barcode_y(payload);
                ring[0]
                    .paint_bench_frame(&barcode, BARCODE_WIDTH, BARCODE_HEIGHT, None, None, None)
                    .expect("绘制静止探针帧失败");
                {
                    let mut q = meta_ring.lock().unwrap_or_else(|e| e.into_inner());
                    q.push_back(FrameMeta {
                        frame_id: 1,
                        event_seq: 0,
                        cursor_x: 0,
                        cursor_y: 0,
                        event_recv_us: 0,
                        wakeup_epoch: 0,
                        wakeup_first_event_seq: 0,
                        wakeup_first_recv_us: 0,
                        is_wakeup_first_frame: false,
                        click_down_seq: 0,
                        click_count: 0,
                        is_dragging: false,
                        scroll_seq: 0,
                        scroll_accum_tenths: 0,
                        key_down_seq: 0,
                        key_up_seq: 0,
                        last_keycode: 0,
                        last_key_mods: 0,
                        key_is_down: false,
                        key_recv_us: 0,
                    });
                }
                renderer.set_next_frame_tag(1);
                renderer.present(make_frame(&ring[0])).expect("present 失败");
                loop {
                    std::thread::sleep(Duration::from_secs(1));
                }
            }

            // 预热帧，稳定 drawable 池与 Metal 管线。
            let warmup_code = encode_barcode_y(BarcodePayload::default());
            for src in &ring {
                src.paint_bench_frame(&warmup_code, BARCODE_WIDTH, BARCODE_HEIGHT, None, None, None)
                    .expect("预热绘制失败");
                renderer.set_next_frame_tag(0);
                renderer.present(make_frame(src)).expect("预热 present 失败");
            }

            let tick = Duration::from_nanos(1_000_000_000 / u64::from(fps));
            let mut next_tick = Instant::now();
            let mut frame_counter: u64 = 1;
            let mut last_event_gen = 0u64;
            let mut wakeup_until: Option<Instant> = None;
            let mut cur_wakeup_epoch = 0u32;
            let mut cur_wakeup_first_seq = 0u16;
            let mut cur_wakeup_first_recv = 0u64;
            let mut next_frame_is_wakeup_first = false;

            if mode == Mode::Wakeup {
                // 发一帧初始静态帧让 SCK 完成首帧捕获并随后进入静止 0 编码状态。
                let init_code = encode_barcode_y(BarcodePayload {
                    frame_id: 1,
                    ..BarcodePayload::default()
                });
                ring[0]
                    .paint_bench_frame(
                        &init_code,
                        BARCODE_WIDTH,
                        BARCODE_HEIGHT,
                        None,
                        None,
                        None,
                    )
                    .expect("首帧绘制失败");
                {
                    let mut q = meta_ring.lock().unwrap_or_else(|e| e.into_inner());
                    q.push_back(FrameMeta {
                        frame_id: 1,
                        event_seq: 0,
                        cursor_x: 0,
                        cursor_y: 0,
                        event_recv_us: 0,
                        wakeup_epoch: 0,
                        wakeup_first_event_seq: 0,
                        wakeup_first_recv_us: 0,
                        is_wakeup_first_frame: false,
                        click_down_seq: 0,
                        click_count: 0,
                        is_dragging: false,
                        scroll_seq: 0,
                        scroll_accum_tenths: 0,
                        key_down_seq: 0,
                        key_up_seq: 0,
                        last_keycode: 0,
                        last_key_mods: 0,
                        key_is_down: false,
                        key_recv_us: 0,
                    });
                }
                renderer.set_next_frame_tag(1);
                renderer.present(make_frame(&ring[0])).expect("present 失败");
                frame_counter = 2;
            }

            let mut dl_pacer = if mode == Mode::Anim {
                match window_bench::DisplayLinkPacer::new_main_display().and_then(|mut p| {
                    p.start()?;
                    p.sync_tick();
                    Ok(p)
                }) {
                    Ok(p) => {
                        pacer_mode.store(PACER_MODE_DISPLAYLINK, Ordering::Release);
                        Some(p)
                    }
                    Err(_) => {
                        pacer_mode.store(PACER_MODE_SW_FALLBACK, Ordering::Release);
                        None
                    }
                }
            } else {
                None
            };
            let mut phase_ctrl = window_bench::DisplayLinkPhaseController::new(fps);

            loop {
                if mode == Mode::Anim {
                    // P0-4 预绘降抖：在等待下一次主屏 VSync 之前完成 CPU 条码与移动条绘制，
                    // VSync 唤醒后仅执行 `renderer.present()`（~0.1ms），避免软件时钟与硬件扫描拍频滑拍。
                    let frame_id = ((frame_counter % 65_534) + 1) as u16;
                    let payload = BarcodePayload {
                        frame_id,
                        event_seq: 0,
                        cursor_x: 0,
                        cursor_y: 0,
                    };
                    let barcode = encode_barcode_y(payload);
                    let src = &ring[(frame_counter.saturating_sub(1) as usize) % ring.len()];
                    src.paint_bench_frame(
                        &barcode,
                        BARCODE_WIDTH,
                        BARCODE_HEIGHT,
                        None,
                        Some(frame_counter),
                        None,
                    )
                    .expect("绘制探针帧失败");

                    if dl_pacer.is_some() {
                        loop {
                            let tick_opt = dl_pacer
                                .as_ref()
                                .expect("checked Some")
                                .wait_tick(Duration::from_millis(50));
                            let decision = match tick_opt {
                                Some(_) => phase_ctrl.on_tick(Instant::now()),
                                None => phase_ctrl.on_timeout(),
                            };
                            match decision {
                                window_bench::PacerDecision::Emit => break,
                                window_bench::PacerDecision::Skip => continue,
                                window_bench::PacerDecision::FallbackToSoftware => {
                                    dl_pacer = None;
                                    pacer_mode.store(PACER_MODE_SW_FALLBACK, Ordering::Release);
                                    next_tick = Instant::now() + tick;
                                    break;
                                }
                            }
                        }
                    } else {
                        wait_until(next_tick);
                        next_tick += tick;
                        let now = Instant::now();
                        if next_tick + tick < now {
                            next_tick = now + tick;
                        }
                    }

                    {
                        let mut q = meta_ring.lock().unwrap_or_else(|e| e.into_inner());
                        if q.len() >= 64 {
                            q.pop_front();
                        }
                        q.push_back(FrameMeta {
                            frame_id,
                            event_seq: 0,
                            cursor_x: 0,
                            cursor_y: 0,
                            event_recv_us: 0,
                            wakeup_epoch: 0,
                            wakeup_first_event_seq: 0,
                            wakeup_first_recv_us: 0,
                            is_wakeup_first_frame: false,
                            click_down_seq: 0,
                            click_count: 0,
                            is_dragging: false,
                            scroll_seq: 0,
                            scroll_accum_tenths: 0,
                            key_down_seq: 0,
                            key_up_seq: 0,
                            last_keycode: 0,
                            last_key_mods: 0,
                            key_is_down: false,
                            key_recv_us: 0,
                        });
                    }
                    renderer.set_next_frame_tag(u64::from(frame_id));
                    renderer.present(make_frame(src)).expect("present 失败");
                    frame_counter = frame_counter.wrapping_add(1);
                    continue;
                }
                if mode == Mode::Wakeup {
                    const WAKEUP_TAIL_MS: u64 = 80;
                    let active = wakeup_until.is_some_and(|dl| Instant::now() < dl);
                    if !active {
                        let (lock, cvar) = &*wake_pair;
                        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
                        let slept = if g.event_gen == last_event_gen {
                            g.is_sleeping = true;
                            g.wakeup_first_event_seq = 0;
                            g.wakeup_first_recv_us = 0;
                            while g.event_gen == last_event_gen {
                                g = cvar.wait(g).unwrap_or_else(|e| e.into_inner());
                            }
                            true
                        } else {
                            false
                        };
                        last_event_gen = g.event_gen;
                        cur_wakeup_epoch = g.wakeup_epoch;
                        cur_wakeup_first_seq = g.wakeup_first_event_seq;
                        cur_wakeup_first_recv = g.wakeup_first_recv_us;
                        // 仅从真正休眠态唤醒后的唯一首帧打标，防止第 2 帧因尚未收到事件 #2 复刻首事件序号而掩盖丢首帧。
                        next_frame_is_wakeup_first = slept && cur_wakeup_first_seq > 0;
                        wakeup_until = Some(Instant::now() + Duration::from_millis(WAKEUP_TAIL_MS));
                    } else {
                        // 活跃连发期严格按 `next_tick` 节拍推进，防止 <2ms 连调 `present()` 撞进同一 VSync 丢弃唤醒首帧。
                        wait_until(next_tick);
                        next_frame_is_wakeup_first = false;
                        let (lock, _) = &*wake_pair;
                        let g = lock.lock().unwrap_or_else(|e| e.into_inner());
                        if g.event_gen != last_event_gen {
                            last_event_gen = g.event_gen;
                            cur_wakeup_epoch = g.wakeup_epoch;
                            cur_wakeup_first_seq = g.wakeup_first_event_seq;
                            cur_wakeup_first_recv = g.wakeup_first_recv_us;
                            wakeup_until =
                                Some(Instant::now() + Duration::from_millis(WAKEUP_TAIL_MS));
                        }
                    }
                } else if mode == Mode::Interactive {
                    let (lock, cvar) = &*wake_pair;
                    let g = lock.lock().unwrap_or_else(|e| e.into_inner());
                    if g.event_gen != last_event_gen {
                        last_event_gen = g.event_gen;
                    } else if let Some(wait_dur) = next_tick.checked_duration_since(Instant::now())
                    {
                        let (g2, _) = cvar
                            .wait_timeout(g, wait_dur)
                            .unwrap_or_else(|e| e.into_inner());
                        if g2.event_gen != last_event_gen {
                            last_event_gen = g2.event_gen;
                        }
                    }
                }
                next_tick = Instant::now() + tick;

                let packed = packed_input.load(Ordering::Acquire);
                let recv_us = event_recv_us.load(Ordering::Relaxed);
                let cur_click_seq = click_down_seq.load(Ordering::Relaxed);
                let cur_click_cnt = last_click_count.load(Ordering::Relaxed).min(u32::from(u16::MAX)) as u16;
                let cur_dragging = is_dragging.load(Ordering::Relaxed);
                let cur_scroll_seq = scroll_seq.load(Ordering::Relaxed);
                let cur_scroll_tenths = scroll_accum_tenths.load(Ordering::Relaxed);
                let cur_kd_seq = key_down_seq.load(Ordering::Relaxed);
                let cur_ku_seq = key_up_seq.load(Ordering::Relaxed);
                let cur_kc = last_keycode.load(Ordering::Relaxed).min(u32::from(u16::MAX)) as u16;
                let cur_km = last_key_mods.load(Ordering::Relaxed).min(255) as u8;
                let cur_kdown = key_is_down.load(Ordering::Relaxed);
                let cur_krecv = key_event_recv_us.load(Ordering::Relaxed);
                let event_seq = ((packed >> 32) & 0xffff) as u16;
                let cursor_x = ((packed >> 16) & 0xffff) as u16;
                let cursor_y = (packed & 0xffff) as u16;

                let frame_id = ((frame_counter % 65_534) + 1) as u16;
                let payload = BarcodePayload {
                    frame_id,
                    event_seq,
                    cursor_x,
                    cursor_y,
                };
                let barcode = encode_barcode_y(payload);
                let cursor_opt = Some((u32::from(cursor_x), u32::from(cursor_y)));
                let anim_opt = None;
                let band_opt = if mode == Mode::Interactive {
                    let span = (size.1 as i32 - 220).max(120);
                    let band_y = (400i32 + cur_scroll_tenths * 2 + ((cur_kd_seq + cur_ku_seq) as i32) * 19).rem_euclid(span) as u32 + 120;
                    let luma = if cur_dragging {
                        225u8
                    } else if cur_kdown {
                        205u8
                    } else if ((cur_click_seq + cur_kd_seq + cur_ku_seq) & 1) == 1 {
                        185u8
                    } else {
                        120u8
                    };
                    Some((band_y, luma))
                } else {
                    None
                };

                let src = &ring[(frame_counter as usize) % ring.len()];
                src.paint_bench_frame(
                    &barcode,
                    BARCODE_WIDTH,
                    BARCODE_HEIGHT,
                    cursor_opt,
                    anim_opt,
                    band_opt,
                )
                .expect("绘制探针帧失败");

                {
                    let mut q = meta_ring.lock().unwrap_or_else(|e| e.into_inner());
                    if q.len() >= 64 {
                        q.pop_front();
                    }
                    q.push_back(FrameMeta {
                        frame_id,
                        event_seq,
                        cursor_x,
                        cursor_y,
                        event_recv_us: recv_us,
                        wakeup_epoch: cur_wakeup_epoch,
                        wakeup_first_event_seq: cur_wakeup_first_seq,
                        wakeup_first_recv_us: cur_wakeup_first_recv,
                        is_wakeup_first_frame: next_frame_is_wakeup_first,
                        click_down_seq: cur_click_seq,
                        click_count: cur_click_cnt,
                        is_dragging: cur_dragging,
                        scroll_seq: cur_scroll_seq,
                        scroll_accum_tenths: cur_scroll_tenths,
                        key_down_seq: cur_kd_seq,
                        key_up_seq: cur_ku_seq,
                        last_keycode: cur_kc,
                        last_key_mods: cur_km,
                        key_is_down: cur_kdown,
                        key_recv_us: cur_krecv,
                    });
                }
                renderer.set_next_frame_tag(u64::from(frame_id));
                renderer.present(make_frame(src)).expect("present 失败");
                frame_counter = frame_counter.wrapping_add(1);
            }
        })
        .expect("创建探针渲染线程失败");

    {
        use objc2_app_kit::NSApplication;
        NSApplication::sharedApplication(mtm).run();
    }
    let _ = render_handle.join();
}

#[cfg(all(
    target_os = "macos",
    feature = "window-bench",
    feature = "bench-metrics"
))]
fn wait_until(target: std::time::Instant) {
    use std::time::{Duration, Instant};
    let now = Instant::now();
    if target <= now {
        return;
    }
    let rem = target - now;
    if rem > Duration::from_millis(2) {
        std::thread::sleep(rem - Duration::from_millis(2));
    }
    while Instant::now() < target {
        std::hint::spin_loop();
    }
}
