//! 单场景采集 → 编码 → 解码 → Metal 呈现主循环与探针窗遥测收集。

use std::collections::HashMap;
use std::net::UdpSocket;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use rc_capture::{CaptureBackend, CapturedFrame};
use rc_capture_macos::{
    promote_current_thread_qos, read_pixel_buffer_y_region, CaptureFrameTiming, SckBackend,
    SckConfig,
};
use rc_decode::{DecodeOutput, Decoder};
use rc_decode_vt::{VtDecoder, VtDecoderConfig};
use rc_encode::{Codec, EncodedFrame, Encoder, EncoderConfig, Preset};
use rc_encode_vt::VtEncoder;
use rc_input_macos::{Injector, InputEvent};
use rc_render::Renderer;
use rc_render_macos::barcode::{
    decode_barcode_y, BarcodePayload, BARCODE_HEIGHT, BARCODE_OFFSET_X, BARCODE_OFFSET_Y,
    BARCODE_WIDTH,
};
use rc_render_macos::{media_time_us, MetalRenderer, PresentTimingSample};
use rc_types::{Resolution, Timestamp};
use serde::Deserialize;

use super::super::keyboard::{drive_keyboard_scenario, KeyboardBenchState};
use super::super::mouse::{drive_mouse_scenario, MouseBenchState};
use super::super::stats::ScenarioReport;
use super::super::system::{
    drive_mixed_workflow, measure_cold_start_ttff, run_standalone_system_scenario,
};
use super::report_helpers::build_scenario_report;
use super::{BenchSuite, PendingPresentMeta, PresentedObservation, StepEvent, TargetKeyEvent};

/// 探针窗 UDP 回传的真实上屏记录。
#[derive(Debug, Clone, Copy, Deserialize)]
struct TargetPacket {
    frame_id: u16,
    src_presented_us: u64,
    event_seq: u16,
    event_recv_us: u64,
    #[serde(default)]
    click_down_seq: u32,
    #[serde(default)]
    click_count: u16,
    #[serde(default)]
    scroll_seq: u32,
    #[serde(default)]
    key_down_seq: u32,
    #[serde(default)]
    key_up_seq: u32,
    #[serde(default)]
    last_key_mods: u8,
    #[serde(default)]
    key_is_down: bool,
    #[serde(default)]
    key_recv_us: u64,
}

#[derive(Debug, Clone, Deserialize)]
struct TargetKeyUdp {
    kind: String,
    keycode: u16,
    mods: u8,
    down: bool,
    recv_us: u64,
}

#[derive(Default)]
struct TargetTelemetry {
    by_frame_id: HashMap<u16, TargetPacket>,
    by_event_seq: HashMap<u16, TargetPacket>,
    key_events: Vec<TargetKeyEvent>,
    packets_seen: u64,
}

struct BenchTargetGuard {
    child: Child,
}

impl BenchTargetGuard {
    fn spawn(
        bin: &Path,
        mode: &str,
        fps: u32,
        udp_addr: std::net::SocketAddr,
    ) -> Result<Self, String> {
        let child = Command::new(bin)
            .args([
                "--mode",
                mode,
                "--fps",
                &fps.to_string(),
                "--udp-report",
                &udp_addr.to_string(),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("启动 bench_target ({}) 失败：{e}", bin.display()))?;
        Ok(Self { child })
    }
}

impl Drop for BenchTargetGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct CapturedBenchFrame {
    frame: CapturedFrame,
    timing: CaptureFrameTiming,
    barcode: Option<BarcodePayload>,
}

struct InflightMeta {
    barcode: Option<BarcodePayload>,
    capture_timing: CaptureFrameTiming,
    encode_start_us: u64,
}

pub(super) fn run_single_scenario(
    suite: BenchSuite,
    res: Resolution,
    target_bin: &Path,
    renderer: &mut MetalRenderer,
    duration_override: Option<Duration>,
) -> Result<ScenarioReport, String> {
    if matches!(
        suite,
        BenchSuite::S14AudioPipeline | BenchSuite::S15ClipboardSync
    ) {
        return run_standalone_system_scenario(suite, duration_override);
    }

    let ttff_stats = if suite == BenchSuite::S16MixedWorkflowTtff {
        Some(measure_cold_start_ttff(res, target_bin, renderer)?)
    } else {
        None
    };

    let (id, mode, fps, default_dur) = match suite {
        BenchSuite::S1StaticIdle => ("S1-static-idle", "static", 60, Duration::from_secs(12)),
        BenchSuite::S2Motion60 => ("S2-motion-60", "anim", 60, Duration::from_secs(15)),
        BenchSuite::S3Motion120 => ("S3-motion-120", "anim", 120, Duration::from_secs(15)),
        BenchSuite::S4StepI2p => ("S4-step-i2p", "interactive", 120, Duration::from_secs(18)),
        BenchSuite::S5DragTrack => ("S5-drag-track", "interactive", 120, Duration::from_secs(12)),
        BenchSuite::S6IdleWakeup => ("S6-idle-wakeup", "wakeup", 120, Duration::from_secs(24)),
        BenchSuite::S7MouseClickDrag => (
            "S7-mouse-click-drag",
            "interactive",
            120,
            Duration::from_secs(16),
        ),
        BenchSuite::S8MouseWheel => (
            "S8-mouse-wheel",
            "interactive",
            120,
            Duration::from_secs(12),
        ),
        BenchSuite::S9MouseQuicE2e => (
            "S9-mouse-quic-e2e",
            "interactive",
            120,
            Duration::from_secs(14),
        ),
        BenchSuite::S10MousePolling1khz => (
            "S10-mouse-polling-1khz",
            "interactive",
            120,
            Duration::from_secs(8),
        ),
        BenchSuite::S11MouseCursorSync => (
            "S11-mouse-cursor-sync",
            "interactive",
            120,
            Duration::from_secs(14),
        ),
        BenchSuite::S12KeyTypingQuic => (
            "S12-key-typing-quic",
            "interactive",
            120,
            Duration::from_secs(14),
        ),
        BenchSuite::S13KeyChordsHold => (
            "S13-key-chords-hold",
            "interactive",
            120,
            Duration::from_secs(12),
        ),
        BenchSuite::S16MixedWorkflowTtff => (
            "S16-mixed-workflow-ttff",
            "interactive",
            120,
            Duration::from_secs(12),
        ),
        BenchSuite::All
        | BenchSuite::Core
        | BenchSuite::Mouse
        | BenchSuite::Keyboard
        | BenchSuite::System
        | BenchSuite::S14AudioPipeline
        | BenchSuite::S15ClipboardSync => unreachable!(),
    };
    let duration = duration_override.unwrap_or(default_dur);

    // 绑定 UDP 接收来自 bench_target 的真实上屏时间戳。
    let udp_sock =
        UdpSocket::bind("127.0.0.1:0").map_err(|e| format!("绑定 UDP 接收端口失败：{e}"))?;
    udp_sock
        .set_read_timeout(Some(Duration::from_millis(50)))
        .map_err(|e| format!("设置 UDP 超时失败：{e}"))?;
    let udp_addr = udp_sock
        .local_addr()
        .map_err(|e| format!("读取 UDP 地址失败：{e}"))?;

    let telemetry = Arc::new(Mutex::new(TargetTelemetry::default()));
    let stop_udp = Arc::new(AtomicBool::new(false));
    let telemetry_udp = Arc::clone(&telemetry);
    let stop_udp_rx = Arc::clone(&stop_udp);
    let udp_thread = std::thread::Builder::new()
        .name("rc-bench-udp-rx".into())
        .spawn(move || {
            let mut buf = [0u8; 512];
            while !stop_udp_rx.load(Ordering::Relaxed) {
                match udp_sock.recv_from(&mut buf) {
                    Ok((n, _)) => {
                        if let Ok(kev) = serde_json::from_slice::<TargetKeyUdp>(&buf[..n]) {
                            if kev.kind == "key" {
                                let mut t = telemetry_udp.lock().unwrap_or_else(|e| e.into_inner());
                                t.key_events.push(TargetKeyEvent {
                                    keycode: kev.keycode,
                                    mods: kev.mods,
                                    down: kev.down,
                                    recv_us: kev.recv_us,
                                });
                                continue;
                            }
                        }
                        if let Ok(pkt) = serde_json::from_slice::<TargetPacket>(&buf[..n]) {
                            let mut t = telemetry_udp.lock().unwrap_or_else(|e| e.into_inner());
                            t.packets_seen += 1;
                            t.by_frame_id.insert(pkt.frame_id, pkt);
                            if pkt.event_seq > 0 {
                                t.by_event_seq.entry(pkt.event_seq).or_insert(pkt);
                            }
                        }
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) => {}
                    Err(_) => break,
                }
            }
        })
        .map_err(|e| format!("启动 UDP 接收线程失败：{e}"))?;

    let _target_guard = BenchTargetGuard::spawn(target_bin, mode, fps, udp_addr)?;

    // 等待探针窗上屏第一帧再启动管线。
    let wait_deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < wait_deadline {
        if telemetry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .packets_seen
            > 0
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    if suite == BenchSuite::S1StaticIdle {
        // 等待 macOS 窗口激活/切换动画彻底收敛，再开始统计静屏零编码基线。
        std::thread::sleep(Duration::from_millis(1200));
    }

    let origin_us = media_time_us();
    let mut capture = SckBackend::new_for_bench(
        SckConfig {
            display: 0,
            fps,
            resolution: Some(res),
            origin_us: Some(origin_us),
            ..SckConfig::default()
        },
        true,
    )
    .map_err(|e| format!("初始化基准 SckBackend 失败：{e}"))?;

    let bitrate_bps = if fps >= 90 { 20_000_000 } else { 10_000_000 };
    let mut encoder = VtEncoder::new(EncoderConfig {
        codec: Codec::H264,
        resolution: res,
        fps,
        bitrate_bps,
        b_frames: 0,
        gop_len: 0,
        preset: Preset::Fastest,
        low_latency: true,
    })
    .map_err(|e| format!("初始化基准 VtEncoder 失败：{e}"))?;

    let mut decoder = VtDecoder::new(VtDecoderConfig::default())
        .map_err(|e| format!("初始化 VtDecoder 失败：{e}"))?;

    let pending_presents = Arc::new(Mutex::new(HashMap::<u64, PendingPresentMeta>::new()));
    let presented_obs = Arc::new(Mutex::new(Vec::<PresentedObservation>::new()));
    let pending_cb = Arc::clone(&pending_presents);
    let obs_cb = Arc::clone(&presented_obs);
    renderer.set_present_timing_sink(Some(Arc::new(move |sample: PresentTimingSample| {
        let meta = pending_cb
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&sample.frame_tag);
        if sample.presented_us == 0 {
            return;
        }
        if let Some(meta) = meta {
            obs_cb
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(PresentedObservation {
                    presented_us: sample.presented_us,
                    meta,
                });
        }
    })));

    // 采集统计容器。
    let mut a1_samples = Vec::new();
    let mut a2_samples = Vec::new();
    let mut a3_samples = Vec::new();
    let mut a4_samples = Vec::new();
    let mut captured_count = 0u64;
    let mut decoded_count = 0u64;
    let mut barcode_decoded_frames = 0u64;
    let mut skipped_source_frames = 0u64;
    let mut last_a1_frame_id: Option<u16> = None;

    // 单槽最新帧交接通道，保证采集线程与编解码线程解耦。
    let cap_slot = Arc::new((Mutex::new(None::<CapturedBenchFrame>), Condvar::new()));
    let cap_stop = Arc::new(AtomicBool::new(false));
    let cap_slot_prod = Arc::clone(&cap_slot);
    let cap_stop_prod = Arc::clone(&cap_stop);

    let (step_tx, step_rx) = std::sync::mpsc::channel::<StepEvent>();
    let drag_points = Arc::new(Mutex::new(Vec::<(u64, f64, f64)>::new()));
    let wakeup_triggers = Arc::new(Mutex::new(Vec::<u64>::new()));
    let mouse_state = Arc::new(MouseBenchState::default());
    let kb_state = Arc::new(KeyboardBenchState::default());

    let inj_stop = Arc::new(AtomicBool::new(false));
    let mut injector_opt = if matches!(
        suite,
        BenchSuite::S4StepI2p | BenchSuite::S5DragTrack | BenchSuite::S6IdleWakeup
    ) {
        Some(Injector::for_main_display().map_err(|e| format!("初始化输入注入器失败：{e}"))?)
    } else {
        None
    };

    let is_mouse_suite = matches!(
        suite,
        BenchSuite::S7MouseClickDrag
            | BenchSuite::S8MouseWheel
            | BenchSuite::S9MouseQuicE2e
            | BenchSuite::S10MousePolling1khz
            | BenchSuite::S11MouseCursorSync
    );
    let is_kb_suite = matches!(
        suite,
        BenchSuite::S12KeyTypingQuic | BenchSuite::S13KeyChordsHold
    );
    let is_mixed_suite = suite == BenchSuite::S16MixedWorkflowTtff;

    let run_start = Instant::now();
    let actual_duration = std::thread::scope(|scope| -> Result<f64, String> {
        let cap_handle = scope.spawn(|| -> u64 {
            promote_current_thread_qos();
            while !cap_stop_prod.load(Ordering::Relaxed) {
                match capture.next_frame(Duration::from_millis(20)) {
                    Ok(Some(frame)) => {
                        let timing = capture.last_frame_timing().unwrap_or_default();
                        let read_w = BARCODE_OFFSET_X + BARCODE_WIDTH;
                        let read_h = BARCODE_OFFSET_Y + BARCODE_HEIGHT;
                        let barcode = read_pixel_buffer_y_region(&frame, read_w, read_h)
                            .ok()
                            .and_then(|(w, h, y)| {
                                if w <= BARCODE_OFFSET_X || h <= BARCODE_OFFSET_Y {
                                    return None;
                                }
                                decode_barcode_y(
                                    &y[BARCODE_OFFSET_Y * w + BARCODE_OFFSET_X..],
                                    w,
                                    w - BARCODE_OFFSET_X,
                                    h - BARCODE_OFFSET_Y,
                                )
                            });
                        let (lock, cvar) = &*cap_slot_prod;
                        let mut slot = lock.lock().unwrap_or_else(|e| e.into_inner());
                        *slot = Some(CapturedBenchFrame {
                            frame,
                            timing,
                            barcode,
                        });
                        cvar.notify_one();
                    }
                    Ok(None) => {}
                    Err(_) => break,
                }
            }
            capture.mailbox_overwrites()
        });

        let inj_stop_th = Arc::clone(&inj_stop);
        let drag_pts_th = Arc::clone(&drag_points);
        let wakeup_th = Arc::clone(&wakeup_triggers);
        let mouse_state_th = Arc::clone(&mouse_state);
        let mouse_handle = if is_mouse_suite {
            let step_tx_m = step_tx.clone();
            Some(scope.spawn(move || -> Result<(), String> {
                drive_mouse_scenario(
                    suite,
                    res,
                    duration,
                    &inj_stop_th,
                    &step_tx_m,
                    &drag_pts_th,
                    &mouse_state_th,
                )
            }))
        } else {
            None
        };
        let kb_stop_th = Arc::clone(&inj_stop);
        let mouse_state_kb = Arc::clone(&mouse_state);
        let kb_state_th = Arc::clone(&kb_state);
        let kb_handle = if is_kb_suite {
            Some(scope.spawn(move || -> Result<(), String> {
                drive_keyboard_scenario(suite, &kb_stop_th, &mouse_state_kb, &kb_state_th)
            }))
        } else {
            None
        };
        let mixed_stop_th = Arc::clone(&inj_stop);
        let drag_pts_mix = Arc::clone(&drag_points);
        let mouse_state_mix = Arc::clone(&mouse_state);
        let kb_state_mix = Arc::clone(&kb_state);
        let mixed_handle = if is_mixed_suite {
            Some(scope.spawn(move || -> Result<(), String> {
                drive_mixed_workflow(
                    res,
                    &mixed_stop_th,
                    &drag_pts_mix,
                    &mouse_state_mix,
                    &kb_state_mix,
                )
            }))
        } else {
            None
        };
        let inj_stop_inj = Arc::clone(&inj_stop);
        let drag_pts_inj = Arc::clone(&drag_points);
        let inj_handle = if let Some(mut injector) = injector_opt.take() {
            Some(scope.spawn(move || {
                let cx = f64::from(res.width) * 0.5;
                let cy = f64::from(res.height) * 0.5;
                match suite {
                    BenchSuite::S4StepI2p => {
                        let mut rng = 0x9e37_79b9_7f4a_7c15u64;
                        let mut toggle = false;
                        // 先归位，避免首跳重合。
                        let _ = injector.inject(InputEvent::PointerMove {
                            x: cx - 180.0,
                            y: cy,
                        });
                        std::thread::sleep(Duration::from_millis(250));
                        while !inj_stop_inj.load(Ordering::Relaxed) {
                            toggle = !toggle;
                            let tx = if toggle { cx + 160.0 } else { cx - 160.0 };
                            let ty = if toggle { cy + 80.0 } else { cy - 80.0 };
                            let emit_us = media_time_us();
                            let _ = injector.inject(InputEvent::PointerMove { x: tx, y: ty });
                            let _ = step_tx.send(StepEvent {
                                emit_us,
                                target_x: tx.round() as u16,
                                target_y: ty.round() as u16,
                            });
                            rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
                            let jitter_ms = 150 + ((rng >> 32) % 201);
                            std::thread::sleep(Duration::from_millis(jitter_ms));
                        }
                    }
                    BenchSuite::S5DragTrack => {
                        let radius = 160.0f64;
                        let omega = 1200.0 / radius; // 1200 px/s
                        let start = Instant::now();
                        let tick = Duration::from_micros(8_333);
                        let mut step = 0u64;
                        while !inj_stop_inj.load(Ordering::Relaxed) {
                            let elapsed_s = start.elapsed().as_secs_f64();
                            let angle = omega * elapsed_s;
                            let x = cx + radius * angle.cos();
                            let y = cy + radius * angle.sin();
                            let t_us = media_time_us();
                            let _ = injector.inject(InputEvent::PointerMove { x, y });
                            {
                                let mut pts =
                                    drag_pts_inj.lock().unwrap_or_else(|e| e.into_inner());
                                if pts.len() >= 4096 {
                                    pts.remove(0);
                                }
                                pts.push((t_us, x, y));
                            }
                            step += 1;
                            let next = start + tick * (step as u32);
                            if let Some(d) = next.checked_duration_since(Instant::now()) {
                                std::thread::sleep(d);
                            }
                        }
                    }
                    BenchSuite::S6IdleWakeup => {
                        let mut round = 0u32;
                        while !inj_stop_inj.load(Ordering::Relaxed) {
                            std::thread::sleep(Duration::from_millis(2500));
                            if inj_stop_inj.load(Ordering::Relaxed) {
                                break;
                            }
                            round += 1;
                            let base_x = if round % 2 == 0 {
                                cx - 140.0
                            } else {
                                cx + 140.0
                            };
                            let emit_us = media_time_us();
                            wakeup_th
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .push(emit_us);
                            for k in 0..120u32 {
                                if inj_stop_inj.load(Ordering::Relaxed) {
                                    break;
                                }
                                let x =
                                    base_x + f64::from(k) * if round % 2 == 0 { 2.0 } else { -2.0 };
                                let _ = injector.inject(InputEvent::PointerMove { x, y: cy });
                                std::thread::sleep(Duration::from_micros(8_333));
                            }
                        }
                    }
                    _ => {}
                }
            }))
        } else {
            drop(step_tx);
            None
        };

        let mut token_seq = 1u64;
        let mut present_tag = 1u64;
        let mut in_flight: HashMap<u64, InflightMeta> = HashMap::new();
        let mut first_frame = true;
        let mut prev_frame_id: Option<u16> = None;
        let mut carried: Option<(u64, EncodedFrame, u64)> = None;

        while let Some(rem) = duration.checked_sub(run_start.elapsed()) {
            if rem <= Duration::from_millis(250) {
                inj_stop.store(true, Ordering::Release);
            }
            if rem.is_zero() {
                break;
            }
            let mut did_work = false;

            // 1) 非阻塞排空全部已就绪编码帧（含上一拍 VT 唤醒帧），按序解码保参考链；暂缓调用 `present`，
            //    先让 Step 2 把刚采集的新帧提交进 VT 编码硬件并行处理。
            let mut ready_batch: Vec<(u64, EncodedFrame, u64)> = Vec::with_capacity(2);
            if let Some(item) = carried.take() {
                ready_batch.push(item);
            }
            loop {
                match encoder.recv_encoded(Duration::ZERO) {
                    Ok(Some((tok, Ok(encoded)))) => {
                        ready_batch.push((tok, encoded, media_time_us()));
                    }
                    Ok(Some((tok, Err(_)))) => {
                        in_flight.remove(&tok);
                        encoder.request_idr();
                    }
                    Ok(None) => break,
                    Err(_) => {
                        in_flight.clear();
                        encoder.request_idr();
                        break;
                    }
                }
            }
            let mut last_present = None;
            if !ready_batch.is_empty() {
                did_work = true;
                for (tok, encoded, encode_done_us) in ready_batch {
                    let Some(meta) = in_flight.remove(&tok) else {
                        continue;
                    };
                    match decoder.decode(&encoded.data, encoded.kind, Timestamp(u32::MAX)) {
                        Ok(DecodeOutput::Frame(decoded)) => {
                            let decode_done_us = media_time_us();
                            decoded_count += 1;
                            let (pkt_opt, ev_recv) = if let Some(bc) = meta.barcode {
                                let t = telemetry.lock().unwrap_or_else(|e| e.into_inner());
                                let pkt = t.by_frame_id.get(&bc.frame_id).copied();
                                let ev_recv =
                                    pkt.map(|p| p.event_recv_us).filter(|&v| v > 0).or_else(|| {
                                        t.by_event_seq
                                            .get(&bc.event_seq)
                                            .map(|p| p.event_recv_us)
                                            .filter(|&v| v > 0)
                                    });
                                (pkt, ev_recv)
                            } else {
                                (None, None)
                            };
                            let src_presented_us = pkt_opt.map(|p| p.src_presented_us);

                            if let Some(src_us) = src_presented_us {
                                let frame_id = meta.barcode.map(|b| b.frame_id);
                                let is_fresh_s6 = suite != BenchSuite::S6IdleWakeup
                                    || (frame_id != last_a1_frame_id
                                        && meta.capture_timing.pts_us.saturating_sub(src_us)
                                            <= 200_000);
                                if is_fresh_s6 {
                                    a1_samples
                                        .push(meta.capture_timing.pts_us.saturating_sub(src_us));
                                    a4_samples.push(meta.encode_start_us.saturating_sub(src_us));
                                }
                                if let Some(fid) = frame_id {
                                    last_a1_frame_id = Some(fid);
                                }
                            }
                            a2_samples.push(meta.capture_timing.pts_to_callback_us());
                            a3_samples.push(meta.capture_timing.mailbox_wait_us());

                            if suite != BenchSuite::S1StaticIdle {
                                let pending_meta = PendingPresentMeta {
                                    barcode: meta.barcode,
                                    src_presented_us,
                                    event_recv_us: ev_recv,
                                    sck_cb_us: meta.capture_timing.callback_us,
                                    encode_done_us,
                                    decode_done_us,
                                    click_down_seq: pkt_opt.map_or(0, |p| p.click_down_seq),
                                    click_count: pkt_opt.map_or(0, |p| p.click_count),
                                    scroll_seq: pkt_opt.map_or(0, |p| p.scroll_seq),
                                    key_down_seq: pkt_opt.map_or(0, |p| p.key_down_seq),
                                    key_up_seq: pkt_opt.map_or(0, |p| p.key_up_seq),
                                    last_key_mods: pkt_opt.map_or(0, |p| p.last_key_mods),
                                    key_is_down: pkt_opt.is_some_and(|p| p.key_is_down),
                                    key_recv_us: pkt_opt.map(|p| p.key_recv_us).filter(|&v| v > 0),
                                };
                                last_present = Some((decoded, pending_meta));
                            }
                        }
                        Ok(DecodeOutput::Nothing) => {}
                        Ok(DecodeOutput::NeedKeyframe) | Err(_) => {
                            encoder.request_idr();
                        }
                    }
                }
            }

            // 2) 每轮最多从采集单槽取 1 帧先提交 VT 编码（在 `renderer.present()` 之前启动硬件并行编码）。
            if in_flight.len() < 2 {
                let next_cap = {
                    let (lock, _) = &*cap_slot;
                    let mut slot = lock.lock().unwrap_or_else(|e| e.into_inner());
                    slot.take()
                };
                if let Some(item) = next_cap {
                    did_work = true;
                    captured_count += 1;
                    if let Some(bc) = item.barcode {
                        barcode_decoded_frames += 1;
                        if let Some(prev) = prev_frame_id {
                            let diff = bc.frame_id.wrapping_sub(prev);
                            if diff > 1 && diff < 1000 {
                                skipped_source_frames += u64::from(diff - 1);
                            }
                        }
                        prev_frame_id = Some(bc.frame_id);
                    }
                    let encode_start_us = media_time_us();
                    let tok = token_seq;
                    token_seq += 1;
                    let deadline = Timestamp(item.frame.timestamp.0.saturating_add(100_000));
                    if encoder
                        .submit_encode(tok, &item.frame, first_frame, deadline)
                        .is_ok()
                    {
                        first_frame = false;
                        in_flight.insert(
                            tok,
                            InflightMeta {
                                barcode: item.barcode,
                                capture_timing: item.timing,
                                encode_start_us,
                            },
                        );
                    }
                }
            }

            // 2.5) 提交编码后再上屏最后一帧已解码输出，避免 `nextDrawable()` 拖慢下一帧编码提交。
            if let Some((decoded, pending_meta)) = last_present {
                let tag = present_tag;
                present_tag = present_tag.wrapping_add(1);
                pending_presents
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(tag, pending_meta);
                renderer.set_next_frame_tag(tag);
                let _ = renderer.present(decoded);
            }

            // 3) 无推进时精确等待：
            //    - in_flight < 2：等 cap_slot Condvar（新采集帧 <0.05ms 唤醒；in_flight==1 时上限 1ms 及时回访 Step 1 收割 VT）
            //    - in_flight >= 2：等 VT recv_encoded(<=1ms)（VT 回调 Condvar 立刻唤醒）
            if !did_work {
                let Some(rem_wait) = duration.checked_sub(run_start.elapsed()) else {
                    break;
                };
                if rem_wait.is_zero() {
                    break;
                }
                if in_flight.len() < 2 {
                    let wait_ms = if in_flight.is_empty() { 10 } else { 1 };
                    let (lock, cvar) = &*cap_slot;
                    let slot = lock.lock().unwrap_or_else(|e| e.into_inner());
                    if slot.is_none() {
                        let _ = cvar
                            .wait_timeout(slot, rem_wait.min(Duration::from_millis(wait_ms)))
                            .unwrap_or_else(|e| e.into_inner());
                    }
                } else {
                    match encoder.recv_encoded(rem_wait.min(Duration::from_millis(1))) {
                        Ok(Some((tok, Ok(encoded)))) => {
                            carried = Some((tok, encoded, media_time_us()));
                        }
                        Ok(Some((tok, Err(_)))) => {
                            in_flight.remove(&tok);
                            encoder.request_idr();
                        }
                        Ok(None) => {}
                        Err(_) => {
                            in_flight.clear();
                            encoder.request_idr();
                        }
                    }
                }
            }
        }

        inj_stop.store(true, Ordering::Release);
        cap_stop.store(true, Ordering::Release);
        cap_slot.1.notify_all();
        if let Some(h) = mouse_handle {
            h.join()
                .map_err(|_| "鼠标基准激励线程 panic".to_string())??;
        }
        if let Some(h) = kb_handle {
            h.join()
                .map_err(|_| "键盘基准激励线程 panic".to_string())??;
        }
        if let Some(h) = mixed_handle {
            h.join()
                .map_err(|_| "混合并发激励线程 panic".to_string())??;
        }
        if let Some(h) = inj_handle {
            let _ = h.join();
        }
        let overwrites = cap_handle.join().unwrap_or(0);
        let _ = overwrites;
        Ok(run_start.elapsed().as_secs_f64())
    })?;

    // 等待最后在途 `addPresentedHandler` 回调落袋。
    std::thread::sleep(Duration::from_millis(40));
    renderer.set_present_timing_sink(None);
    stop_udp.store(true, Ordering::Release);
    let _ = udp_thread.join();

    let mailbox_overwrites = capture.mailbox_overwrites();
    drop(capture);

    let obs_list = presented_obs
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let steps: Vec<StepEvent> = step_rx.try_iter().collect();
    let drag_pts = drag_points
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let wakeup_ts = wakeup_triggers
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let key_events = telemetry
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .key_events
        .clone();

    Ok(build_scenario_report(
        suite,
        id,
        fps,
        actual_duration,
        captured_count,
        decoded_count,
        barcode_decoded_frames,
        skipped_source_frames,
        mailbox_overwrites,
        &a1_samples,
        &a2_samples,
        &a3_samples,
        &a4_samples,
        &obs_list,
        &steps,
        &drag_pts,
        &wakeup_ts,
        &key_events,
        &mouse_state,
        &kb_state,
        ttff_stats,
    ))
}
