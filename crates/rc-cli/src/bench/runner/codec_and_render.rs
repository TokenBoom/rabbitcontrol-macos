//! 单场景采集 → 编码 → 解码 → Metal 呈现主循环与探针窗遥测收集。

use std::collections::{HashMap, VecDeque};
use std::net::UdpSocket;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use rc_capture::{CaptureBackend, CapturedFrame};
use rc_capture_macos::{
    promote_current_thread_qos, read_pixel_buffer_y_region, CaptureFrameTiming, SckBackend,
    SckConfig,
};
use rc_decode::{DecodeOutput, DecodeSubmitStatus, Decoder};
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
use super::report_helpers::build_scenario_report_with_extras;
use super::{BenchSuite, PendingPresentMeta, PresentedObservation, StepEvent, TargetKeyEvent};

/// 探针窗节拍器运行模式（P0-4 UDP 遥测上报，零分配 `Copy` 枚举）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum TargetPacerMode {
    Displaylink,
    SwFallback,
    SwTimer,
    #[default]
    #[serde(other)]
    Unknown,
}

impl TargetPacerMode {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Displaylink => "displaylink",
            Self::SwFallback => "sw_fallback",
            Self::SwTimer => "sw_timer",
            Self::Unknown => "unknown",
        }
    }
}

/// 探针窗 UDP 回传的真实上屏记录。
#[derive(Debug, Clone, Copy, Default, Deserialize)]
pub(super) struct TargetPacket {
    pub(super) frame_id: u16,
    pub(super) src_presented_us: u64,
    pub(super) event_seq: u16,
    pub(super) event_recv_us: u64,
    #[serde(default)]
    pub(super) wakeup_epoch: u32,
    #[serde(default)]
    pub(super) wakeup_first_event_seq: u16,
    #[serde(default)]
    pub(super) wakeup_first_recv_us: u64,
    #[serde(default)]
    pub(super) is_wakeup_first_frame: bool,
    #[serde(default)]
    pub(super) dropped_zero_present: u64,
    #[serde(default)]
    pub(super) pacer_mode: TargetPacerMode,
    #[serde(default)]
    pub(super) click_down_seq: u32,
    #[serde(default)]
    pub(super) click_count: u16,
    #[serde(default)]
    pub(super) scroll_seq: u32,
    #[serde(default)]
    pub(super) key_down_seq: u32,
    #[serde(default)]
    pub(super) key_up_seq: u32,
    #[serde(default)]
    pub(super) last_key_mods: u8,
    #[serde(default)]
    pub(super) key_is_down: bool,
    #[serde(default)]
    pub(super) key_recv_us: u64,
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
pub(super) struct TargetTelemetry {
    pub(super) by_frame_id: HashMap<u16, TargetPacket>,
    pub(super) by_event_seq: HashMap<u16, TargetPacket>,
    pub(super) src_presented_ts: Vec<u64>,
    pub(super) src_zero_present_samples: Vec<(u64, u64)>,
    pub(super) latest_pacer_mode: TargetPacerMode,
    pub(super) key_events: Vec<TargetKeyEvent>,
    pub(super) packets_seen: u64,
}

/// P0-4：单场景全链路增量守恒账本（源端 / 采集端 / 编解码端 / 接收呈现端，全部取本轮窗口增量）。
#[derive(Debug, Clone, Default)]
pub(super) struct BenchFullChainLedger {
    pub(super) src_presented: u64,
    pub(super) src_dropped_zero_present: u64,
    pub(super) pacer_mode: TargetPacerMode,
    pub(super) sck_callbacks: u64,
    pub(super) sck_filtered_non_complete: u64,
    pub(super) sck_filtered_empty_dirty: u64,
    pub(super) sck_overwrites: u64,
    pub(super) sck_delivered: u64,
    pub(super) same_screen_dedup_drops: u64,
    pub(super) cap_slot_overwrites: u64,
    pub(super) enc_submit_ok: u64,
    pub(super) enc_ok: u64,
    pub(super) enc_err: u64,
    pub(super) dec_ok: u64,
    pub(super) rx_presented_drawables: u64,
    pub(super) rx_superseded_frames: u64,
    pub(super) rx_no_drawable_drops: u64,
    pub(super) rx_zero_present_drops: u64,
    pub(super) rx_obs_count: u64,
}

/// 按 `[start_us, end_us]` 过滤探针窗样本，返回 `(src_presented_in_win, dropped_zero_present_delta)`，
/// 彻底剔除预热期与收尾尾帧计数污染。
pub(super) fn compute_src_window_stats(
    samples: &[(u64, u64)],
    start_us: u64,
    end_us: u64,
) -> (u64, u64) {
    let mut pre_win_max = 0u64;
    let mut in_win_count = 0u64;
    let mut in_win_max: Option<u64> = None;
    for &(ts, dzp) in samples {
        if ts < start_us {
            pre_win_max = pre_win_max.max(dzp);
        } else if ts <= end_us {
            in_win_count += 1;
            in_win_max = Some(in_win_max.map_or(dzp, |m| m.max(dzp)));
        }
    }
    let delta = in_win_max.map_or(0, |m| m.saturating_sub(pre_win_max));
    (in_win_count, delta)
}

/// 单场景异步编码器完整守恒账本（P0-3：覆盖全部 3 处 `recv_encoded` 与异常重置路径）。
///
/// 守恒不变量：`submit_ok == enc_ok_in_win + enc_ok_late_drain + enc_err + enc_aborted + enc_unfinished`。
#[derive(Debug, Clone, Default)]
pub(super) struct BenchEncodeLedger {
    pub(super) submit_ok: u64,
    pub(super) submit_err: u64,
    pub(super) enc_ok_in_win: u64,
    pub(super) enc_ok_late_drain: u64,
    pub(super) enc_err: u64,
    pub(super) enc_aborted: u64,
    pub(super) enc_unfinished: u64,
    pub(super) enc_ok_first_4s: u64,
    pub(super) enc_ok_after_4s: u64,
    pub(super) first_16_frame_offsets_ms: Vec<u64>,
}

impl BenchEncodeLedger {
    pub(super) fn total_encoded_ok(&self) -> u64 {
        self.enc_ok_in_win.saturating_add(self.enc_ok_late_drain)
    }

    pub(super) fn is_conserved(&self) -> bool {
        self.submit_ok
            == self
                .enc_ok_in_win
                .saturating_add(self.enc_ok_late_drain)
                .saturating_add(self.enc_err)
                .saturating_add(self.enc_aborted)
                .saturating_add(self.enc_unfinished)
    }

    fn record_enc_ok(&mut self, in_window: bool, elapsed_ms: u64) {
        if in_window {
            self.enc_ok_in_win += 1;
        } else {
            self.enc_ok_late_drain += 1;
        }
        if elapsed_ms < 4_000 {
            self.enc_ok_first_4s += 1;
        } else {
            self.enc_ok_after_4s += 1;
        }
        if self.first_16_frame_offsets_ms.len() < 16 {
            self.first_16_frame_offsets_ms.push(elapsed_ms);
        }
    }
}

/// 在相同坐标空间上逐字节比对前后两帧 Y 平面（整帧及本帧全部真实脏区切片），
/// 严格保证 `dirty_rect_changed => full_y_changed`，不因脏区坐标/顺序变动误报，也不截断 >4 个脏区。
pub(super) fn diff_y_plane_and_dirty_rects(
    prev: Option<(usize, usize, &[u8])>,
    cur_w: usize,
    cur_h: usize,
    cur_y: &[u8],
    rects: &[rc_types::Rect],
) -> (bool, bool) {
    let Some((prev_w, prev_h, prev_y)) = prev else {
        return (true, true);
    };
    if prev_w != cur_w || prev_h != cur_h || prev_y.len() != cur_y.len() {
        return (true, true);
    }
    let full_y_changed = prev_y != cur_y;
    if !full_y_changed {
        return (false, false);
    }
    if rects.is_empty() {
        return (true, true);
    }
    let mut dirty_rect_changed = false;
    'outer: for &r in rects {
        let x0 = (r.x as usize).min(cur_w);
        let y0 = (r.y as usize).min(cur_h);
        let x1 = (r.x as usize).saturating_add(r.width as usize).min(cur_w);
        let y1 = (r.y as usize).saturating_add(r.height as usize).min(cur_h);
        for row in y0..y1 {
            let row_start = row.saturating_mul(cur_w);
            let s = row_start.saturating_add(x0).min(cur_y.len());
            let e = row_start.saturating_add(x1).min(cur_y.len());
            if s < e && prev_y[s..e] != cur_y[s..e] {
                dirty_rect_changed = true;
                break 'outer;
            }
        }
    }
    (full_y_changed, dirty_rect_changed)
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
            let mut buf = [0u8; 2048];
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
                            if pkt.src_presented_us > 0 {
                                t.src_presented_ts.push(pkt.src_presented_us);
                                t.src_zero_present_samples
                                    .push((pkt.src_presented_us, pkt.dropped_zero_present));
                            }
                            if pkt.pacer_mode != TargetPacerMode::Unknown {
                                t.latest_pacer_mode = pkt.pacer_mode;
                            }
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

    struct UdpRxGuard {
        stop: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }
    impl Drop for UdpRxGuard {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }
    let udp_guard = UdpRxGuard {
        stop: Arc::clone(&stop_udp),
        handle: Some(udp_thread),
    };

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
    let rx_zero_present_drops = Arc::new(AtomicU64::new(0));
    let pending_cb = Arc::clone(&pending_presents);
    let obs_cb = Arc::clone(&presented_obs);
    let rx_zero_cb = Arc::clone(&rx_zero_present_drops);
    renderer.set_present_timing_sink(Some(Arc::new(move |sample: PresentTimingSample| {
        let meta = pending_cb
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&sample.frame_tag);
        if sample.presented_us == 0 {
            if meta.is_some() {
                rx_zero_cb.fetch_add(1, Ordering::Relaxed);
            }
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

    // 与生产默认保持一致：关闭同步 `AntiBurstPacer` 等待，由异步 1-slot 呈现线程解耦解码与上屏。
    renderer.set_pacing_fps(None);

    // 采集统计容器。
    let mut captured_count = 0u64;
    let mut barcode_decoded_frames = 0u64;
    let mut skipped_source_frames = 0u64;
    let dedup_same_screen_anim = matches!(suite, BenchSuite::S2Motion60 | BenchSuite::S3Motion120);

    // 单槽最新帧交接通道，保证采集线程与编解码线程解耦。
    let cap_slot = Arc::new((Mutex::new(None::<CapturedBenchFrame>), Condvar::new()));
    let cap_stop = Arc::new(AtomicBool::new(false));
    let cap_slot_prod = Arc::clone(&cap_slot);
    let cap_stop_prod = Arc::clone(&cap_stop);

    // 编码线程 → 解码呈现线程有界通道（与生产 ControllerPipeline async_decode 同构，解除单线程阻塞与吞帧）。
    let (dec_tx, dec_rx) = mpsc::sync_channel::<(EncodedFrame, InflightMeta, u64)>(3);
    let need_idr_from_dec = Arc::new(AtomicBool::new(false));
    let need_idr_dec_tx = Arc::clone(&need_idr_from_dec);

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

    type DecodeThreadStats = (u64, Vec<u64>, Vec<u64>, Vec<u64>, Vec<u64>);

    let render_diag_before = renderer
        .diag_counters()
        .map(|c| c.snapshot())
        .unwrap_or_default();
    let cap_diag_before = capture
        .diag_counters()
        .map(|c| c.snapshot())
        .unwrap_or_default();
    let run_start_media_us = media_time_us();
    let run_start = Instant::now();
    let s1_debug_pixel_hash =
        suite == BenchSuite::S1StaticIdle && std::env::var_os("RC_BENCH_DEBUG").is_some();
    struct ScopeRunOutput {
        actual_duration: f64,
        run_end_media_us: u64,
        cap_diag_after: rc_capture::CaptureDiagSnapshot,
        cap_slot_overwrites: u64,
        same_screen_dedup_drops: u64,
        enc_ledger: BenchEncodeLedger,
        dec_stats: DecodeThreadStats,
    }

    let scope_res = std::thread::scope(|scope| -> Result<ScopeRunOutput, String> {
        let cap_handle = scope.spawn(|| -> (rc_capture::CaptureDiagSnapshot, u64, u64) {
            promote_current_thread_qos();
            let mut last_anim_fid: Option<u16> = None;
            let mut slot_overwrites = 0u64;
            let mut same_screen_dedup_drops = 0u64;
            let mut prev_s1_full_y: Option<(usize, usize, Vec<u8>)> = None;
            let mut s1_dbg_seq = 0u64;
            while !cap_stop_prod.load(Ordering::Relaxed) {
                match capture.next_frame(Duration::from_millis(20)) {
                    Ok(Some(frame)) => {
                        let timing = capture.last_frame_timing().unwrap_or_default();
                        if s1_debug_pixel_hash {
                            s1_dbg_seq += 1;
                            // 严禁读 `CapturedFrame::dirty`（它是 (0,0) 等面积假矩形）；必须读真实 `capture.last_dirty_rects()`。
                            let dirty_rects = capture.last_dirty_rects().to_vec();
                            if let Ok((pw, ph, full_y)) =
                                read_pixel_buffer_y_region(&frame, usize::MAX, usize::MAX)
                            {
                                let prev_ref = prev_s1_full_y
                                    .as_ref()
                                    .map(|(w, h, buf)| (*w, *h, buf.as_slice()));
                                let (full_y_changed, dirty_rect_changed) =
                                    diff_y_plane_and_dirty_rects(
                                        prev_ref,
                                        pw,
                                        ph,
                                        &full_y,
                                        &dirty_rects,
                                    );
                                eprintln!(
                                    "[bench S1 pixel-diag] frame={} t_ms={} plane={}x{} dirty_cnt={} rects={:?} full_y_changed={} dirty_rect_changed={}",
                                    s1_dbg_seq,
                                    run_start.elapsed().as_millis(),
                                    pw,
                                    ph,
                                    dirty_rects.len(),
                                    dirty_rects.iter().take(4).collect::<Vec<_>>(),
                                    full_y_changed,
                                    dirty_rect_changed,
                                );
                                prev_s1_full_y = Some((pw, ph, full_y));
                            }
                        }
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
                        if dedup_same_screen_anim {
                            if let Some(bc) = barcode {
                                // 单机同屏测试时接收小窗 present 会额外唤醒 WindowServer 导致 SCK
                                // 对同一源帧二次回调（实测 148fps）；双机无此现象，按 frame_id 去重剔除自唤醒伪影。
                                if last_anim_fid == Some(bc.frame_id) {
                                    same_screen_dedup_drops += 1;
                                    continue;
                                }
                                last_anim_fid = Some(bc.frame_id);
                            }
                        }
                        let (lock, cvar) = &*cap_slot_prod;
                        let mut slot = lock.lock().unwrap_or_else(|e| e.into_inner());
                        if slot.is_some() {
                            slot_overwrites += 1;
                        }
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
            // 在采集循环退出的瞬间立刻快照 SCK 诊断计数，彻底排除后续编码排空/解码 join/40ms 尾等待
            // 期间 SCStream 仍在无人消费的单槽邮箱上空转造成的虚假 `sck_callbacks` / `sck_overwrites`。
            let cap_diag_end = capture
                .diag_counters()
                .map(|c| c.snapshot())
                .unwrap_or_default();
            (cap_diag_end, slot_overwrites, same_screen_dedup_drops)
        });

        // 独立解码线程：使用 VtDecoder 2-deep 流水线异步解码，交由 `MetalRenderer` 1-slot 异步呈现线程解耦上屏。
        let telemetry_dec = Arc::clone(&telemetry);
        let pending_presents_dec = Arc::clone(&pending_presents);
        let renderer: &mut MetalRenderer = &mut *renderer;
        let dec_pres_handle = scope.spawn(move || -> DecodeThreadStats {
            promote_current_thread_qos();
            let mut a1_samples = Vec::new();
            let mut a2_samples = Vec::new();
            let mut a3_samples = Vec::new();
            let mut a4_samples = Vec::new();
            let mut decoded_count = 0u64;
            let mut last_a1_frame_id: Option<u16> = None;
            let mut present_tag = 1u64;
            let mut dec_tok = 1u64;
            let mut dec_in_flight: VecDeque<(u64, InflightMeta, u64)> = VecDeque::with_capacity(2);
            let mut rx_closed = false;

            let mut handle_decoded =
                |res: rc_types::Result<DecodeOutput>,
                 meta: InflightMeta,
                 encode_done_us: u64,
                 renderer: &mut MetalRenderer| {
                    match res {
                        Ok(DecodeOutput::Frame(decoded)) => {
                            let decode_done_us = media_time_us();
                            decoded_count += 1;
                            let (pkt_opt, ev_recv) = if let Some(bc) = meta.barcode {
                                let t = telemetry_dec.lock().unwrap_or_else(|e| e.into_inner());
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
                                let tag = present_tag;
                                present_tag = present_tag.wrapping_add(1);
                                pending_presents_dec
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .insert(tag, pending_meta);
                                renderer.set_next_frame_tag(tag);
                                let _ = renderer.present(decoded);
                            }
                        }
                        Ok(DecodeOutput::Nothing) => {}
                        Ok(DecodeOutput::NeedKeyframe) | Err(_) => {
                            need_idr_dec_tx.store(true, Ordering::Release);
                        }
                    }
                };

            let mut rx_closed_at: Option<Instant> = None;

            loop {
                let mut did_work = false;
                // 1) 非阻塞收割全部已就绪 2-deep 解码帧并按序上屏。
                while !dec_in_flight.is_empty() {
                    match decoder.recv_decoded(Duration::ZERO) {
                        Ok(Some((tok, res))) => {
                            did_work = true;
                            if let Some(pos) = dec_in_flight.iter().position(|(t, _, _)| *t == tok)
                            {
                                if let Some((_, meta, enc_us)) = dec_in_flight.remove(pos) {
                                    handle_decoded(res, meta, enc_us, renderer);
                                }
                            }
                            // 若底层 VtDecoder 因超时/瞬态失败重置会话，立即清空僵尸 token 防死锁或退出挂死。
                            if decoder.in_flight_count() == 0 && !dec_in_flight.is_empty() {
                                dec_in_flight.clear();
                            }
                        }
                        Ok(None) => break,
                        Err(_) => {
                            dec_in_flight.clear();
                            let _ = decoder.flush();
                            need_idr_dec_tx.store(true, Ordering::Release);
                            break;
                        }
                    }
                }

                // 2) 非阻塞拉取编码帧提交至 2-deep 解码流水线。
                while !rx_closed
                    && (!decoder.supports_pipelined_decode() || dec_in_flight.len() < 2)
                {
                    match dec_rx.try_recv() {
                        Ok((encoded, meta, enc_us)) => {
                            did_work = true;
                            if decoder.supports_pipelined_decode() {
                                let tok = dec_tok;
                                dec_tok = dec_tok.wrapping_add(1);
                                match decoder.submit_decode(
                                    tok,
                                    &encoded.data,
                                    encoded.kind,
                                    Timestamp(u32::MAX),
                                ) {
                                    Ok(DecodeSubmitStatus::Submitted) => {
                                        dec_in_flight.push_back((tok, meta, enc_us));
                                    }
                                    Ok(DecodeSubmitStatus::NeedKeyframe) | Err(_) => {
                                        if decoder.in_flight_count() == 0 {
                                            dec_in_flight.clear();
                                        }
                                        need_idr_dec_tx.store(true, Ordering::Release);
                                    }
                                }
                            } else {
                                let res = decoder.decode(
                                    &encoded.data,
                                    encoded.kind,
                                    Timestamp(u32::MAX),
                                );
                                handle_decoded(res, meta, enc_us, renderer);
                                break;
                            }
                        }
                        Err(mpsc::TryRecvError::Empty) => break,
                        Err(mpsc::TryRecvError::Disconnected) => {
                            rx_closed = true;
                            rx_closed_at.get_or_insert_with(Instant::now);
                            break;
                        }
                    }
                }

                if rx_closed
                    && (dec_in_flight.is_empty()
                        || rx_closed_at.is_some_and(|t| t.elapsed() >= Duration::from_millis(200)))
                {
                    break;
                }

                if !did_work {
                    if !dec_in_flight.is_empty() {
                        let wait = if dec_in_flight.len() < 2 && !rx_closed {
                            Duration::from_micros(250)
                        } else {
                            Duration::from_millis(2)
                        };
                        match decoder.recv_decoded(wait) {
                            Ok(Some((tok, res))) => {
                                if let Some(pos) =
                                    dec_in_flight.iter().position(|(t, _, _)| *t == tok)
                                {
                                    if let Some((_, meta, enc_us)) = dec_in_flight.remove(pos) {
                                        handle_decoded(res, meta, enc_us, renderer);
                                    }
                                }
                                if decoder.in_flight_count() == 0 && !dec_in_flight.is_empty() {
                                    dec_in_flight.clear();
                                }
                            }
                            Ok(None) => {}
                            Err(_) => {
                                dec_in_flight.clear();
                                let _ = decoder.flush();
                                need_idr_dec_tx.store(true, Ordering::Release);
                            }
                        }
                    } else {
                        match dec_rx.recv_timeout(Duration::from_millis(5)) {
                            Ok((encoded, meta, enc_us)) => {
                                if decoder.supports_pipelined_decode() {
                                    let tok = dec_tok;
                                    dec_tok = dec_tok.wrapping_add(1);
                                    match decoder.submit_decode(
                                        tok,
                                        &encoded.data,
                                        encoded.kind,
                                        Timestamp(u32::MAX),
                                    ) {
                                        Ok(DecodeSubmitStatus::Submitted) => {
                                            dec_in_flight.push_back((tok, meta, enc_us));
                                        }
                                        Ok(DecodeSubmitStatus::NeedKeyframe) | Err(_) => {
                                            if decoder.in_flight_count() == 0 {
                                                dec_in_flight.clear();
                                            }
                                            need_idr_dec_tx.store(true, Ordering::Release);
                                        }
                                    }
                                } else {
                                    let res = decoder.decode(
                                        &encoded.data,
                                        encoded.kind,
                                        Timestamp(u32::MAX),
                                    );
                                    handle_decoded(res, meta, enc_us, renderer);
                                }
                            }
                            Err(mpsc::RecvTimeoutError::Timeout) => {}
                            Err(mpsc::RecvTimeoutError::Disconnected) => {
                                rx_closed = true;
                                rx_closed_at.get_or_insert_with(Instant::now);
                            }
                        }
                    }
                }
            }

            let _ = decoder.flush();
            (
                decoded_count,
                a1_samples,
                a2_samples,
                a3_samples,
                a4_samples,
            )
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
                        let tick = Duration::from_micros(8_333);
                        while !inj_stop_inj.load(Ordering::Relaxed) {
                            // 探针末次事件后续绘 80ms + 硬件扫描 ~10ms，等 2900ms 确保真实静屏空档稳定 >=2750ms（>2500ms 门槛）；
                            // 分片 20ms 轮询 `inj_stop_inj`，避免测试收尾时阻塞 `join()` 达 2.9s 拉高 `actual_duration`。
                            let sleep_end = Instant::now() + Duration::from_millis(2900);
                            while Instant::now() < sleep_end {
                                if inj_stop_inj.load(Ordering::Relaxed) {
                                    break;
                                }
                                let rem = sleep_end.saturating_duration_since(Instant::now());
                                std::thread::sleep(rem.min(Duration::from_millis(20)));
                            }
                            if inj_stop_inj.load(Ordering::Relaxed) {
                                break;
                            }
                            round += 1;
                            let base_x = if round.is_multiple_of(2) {
                                cx - 140.0
                            } else {
                                cx + 140.0
                            };
                            let burst_start = Instant::now();
                            let emit_us = media_time_us();
                            wakeup_th
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .push(emit_us);
                            for k in 0..120u32 {
                                if inj_stop_inj.load(Ordering::Relaxed) {
                                    break;
                                }
                                let x = base_x
                                    + f64::from(k)
                                        * if round.is_multiple_of(2) { 2.0 } else { -2.0 };
                                let _ = injector.inject(InputEvent::PointerMove { x, y: cy });
                                // 采用绝对截止节拍防止 120 次 sleep 漂移拉长连发期侵占下轮静屏空档。
                                let next = burst_start + tick * (k + 1);
                                if let Some(d) = next.checked_duration_since(Instant::now()) {
                                    std::thread::sleep(d);
                                }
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

        // 与生产 HostPipeline 对齐：>=120fps 采用 3-deep 编码流水线，<120fps 采用 2-deep。
        let max_enc_in_flight: usize = if fps >= 120 { 3 } else { 2 };
        let mut token_seq = 1u64;
        let mut in_flight: HashMap<u64, InflightMeta> = HashMap::new();
        let mut enc_ledger = BenchEncodeLedger::default();
        let mut first_frame = true;
        let mut prev_frame_id: Option<u16> = None;

        while let Some(rem) = duration.checked_sub(run_start.elapsed()) {
            if rem <= Duration::from_millis(250) {
                inj_stop.store(true, Ordering::Release);
            }
            if rem.is_zero() {
                break;
            }
            if need_idr_from_dec.swap(false, Ordering::AcqRel) {
                encoder.request_idr();
            }
            let mut did_work = false;

            // 1) 非阻塞排空全部已就绪编码帧并送入独立解码/呈现线程。
            let mut dec_disconnected = false;
            loop {
                match encoder.recv_encoded(Duration::ZERO) {
                    Ok(Some((tok, Ok(encoded)))) => {
                        did_work = true;
                        if let Some(meta) = in_flight.remove(&tok) {
                            enc_ledger.record_enc_ok(true, run_start.elapsed().as_millis() as u64);
                            if dec_tx.send((encoded, meta, media_time_us())).is_err() {
                                dec_disconnected = true;
                                break;
                            }
                        }
                    }
                    Ok(Some((tok, Err(_)))) => {
                        did_work = true;
                        if in_flight.remove(&tok).is_some() {
                            enc_ledger.enc_err += 1;
                        }
                        encoder.request_idr();
                    }
                    Ok(None) => break,
                    Err(_) => {
                        enc_ledger.enc_aborted += in_flight.len() as u64;
                        in_flight.clear();
                        encoder.request_idr();
                        break;
                    }
                }
            }
            if dec_disconnected {
                break;
            }

            // 2) 从采集单槽取帧提交 VT 异步编码（上限 max_enc_in_flight，不阻塞于解码或 nextDrawable）。
            while in_flight.len() < max_enc_in_flight {
                let next_cap = {
                    let (lock, _) = &*cap_slot;
                    let mut slot = lock.lock().unwrap_or_else(|e| e.into_inner());
                    slot.take()
                };
                let Some(item) = next_cap else {
                    break;
                };
                did_work = true;
                captured_count += 1;
                if let Some(bc) = item.barcode {
                    barcode_decoded_frames += 1;
                    if let Some(prev) = prev_frame_id {
                        // bench_target 的 frame_id 在 1..=65_534 闭环递增，按模 65_534 求差避免回绕多计 2 帧。
                        let diff = if bc.frame_id >= prev {
                            bc.frame_id - prev
                        } else {
                            65_534u16.saturating_sub(prev).saturating_add(bc.frame_id)
                        };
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
                    enc_ledger.submit_ok += 1;
                    first_frame = false;
                    in_flight.insert(
                        tok,
                        InflightMeta {
                            barcode: item.barcode,
                            capture_timing: item.timing,
                            encode_start_us,
                        },
                    );
                } else {
                    enc_ledger.submit_err += 1;
                }
            }

            // 3) 无推进时短等：与生产 HostPipeline encode_loop 对齐（有在途帧优先由 VT 回调即时唤醒）。
            if !did_work {
                let Some(rem_wait) = duration.checked_sub(run_start.elapsed()) else {
                    break;
                };
                if rem_wait.is_zero() {
                    break;
                }
                if !in_flight.is_empty() {
                    let wait = if in_flight.len() < max_enc_in_flight {
                        Duration::from_micros(250)
                    } else {
                        Duration::from_millis(2)
                    };
                    match encoder.recv_encoded(rem_wait.min(wait)) {
                        Ok(Some((tok, Ok(encoded)))) => {
                            if let Some(meta) = in_flight.remove(&tok) {
                                enc_ledger
                                    .record_enc_ok(true, run_start.elapsed().as_millis() as u64);
                                if dec_tx.send((encoded, meta, media_time_us())).is_err() {
                                    break;
                                }
                            }
                        }
                        Ok(Some((tok, Err(_)))) => {
                            if in_flight.remove(&tok).is_some() {
                                enc_ledger.enc_err += 1;
                            }
                            encoder.request_idr();
                        }
                        Ok(None) => {}
                        Err(_) => {
                            enc_ledger.enc_aborted += in_flight.len() as u64;
                            in_flight.clear();
                            encoder.request_idr();
                        }
                    }
                } else {
                    let (lock, cvar) = &*cap_slot;
                    let slot = lock.lock().unwrap_or_else(|e| e.into_inner());
                    if slot.is_none() {
                        let _ = cvar
                            .wait_timeout(slot, rem_wait.min(Duration::from_millis(5)))
                            .unwrap_or_else(|e| e.into_inner());
                    }
                }
            }
        }

        let run_end_media_us = media_time_us();
        inj_stop.store(true, Ordering::Release);
        cap_stop.store(true, Ordering::Release);
        cap_slot.1.notify_all();
        // 排空已在途编码帧再关闭解码通道（使用 try_send 避免收尾阶段超 drain_dl 阻塞）。
        let drain_dl = Instant::now() + Duration::from_millis(100);
        while !in_flight.is_empty() && Instant::now() < drain_dl {
            match encoder.recv_encoded(Duration::from_millis(5)) {
                Ok(Some((tok, Ok(encoded)))) => {
                    if let Some(meta) = in_flight.remove(&tok) {
                        enc_ledger.record_enc_ok(false, run_start.elapsed().as_millis() as u64);
                        if matches!(
                            dec_tx.try_send((encoded, meta, media_time_us())),
                            Err(mpsc::TrySendError::Disconnected(_))
                        ) {
                            break;
                        }
                    }
                }
                Ok(Some((tok, Err(_)))) => {
                    if in_flight.remove(&tok).is_some() {
                        enc_ledger.enc_err += 1;
                    }
                }
                Ok(None) => {}
                Err(_) => {
                    enc_ledger.enc_aborted += in_flight.len() as u64;
                    in_flight.clear();
                    break;
                }
            }
        }
        enc_ledger.enc_unfinished = in_flight.len() as u64;
        drop(dec_tx);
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
        let (cap_diag_end, slot_overwrites, same_screen_dedup_drops) =
            cap_handle.join().unwrap_or_default();
        let dec_stats = dec_pres_handle
            .join()
            .map_err(|_| "基准解码呈现线程 panic".to_string())?;
        Ok(ScopeRunOutput {
            actual_duration: run_start.elapsed().as_secs_f64(),
            run_end_media_us,
            cap_diag_after: cap_diag_end,
            cap_slot_overwrites: slot_overwrites,
            same_screen_dedup_drops,
            enc_ledger,
            dec_stats,
        })
    });

    // 等待最后在途 `addPresentedHandler` 回调落袋，并无论成败均恢复渲染器状态与回收 UDP 线程。
    std::thread::sleep(Duration::from_millis(40));
    renderer.set_present_timing_sink(None);
    renderer.set_pacing_fps(None);
    drop(udp_guard);

    let ScopeRunOutput {
        actual_duration,
        run_end_media_us,
        cap_diag_after,
        cap_slot_overwrites,
        same_screen_dedup_drops,
        enc_ledger,
        dec_stats,
    } = scope_res?;
    let (decoded_count, a1_samples, a2_samples, a3_samples, a4_samples) = dec_stats;

    let render_diag_after = renderer
        .diag_counters()
        .map(|c| c.snapshot())
        .unwrap_or_default();

    let sck_overwrites = cap_diag_after
        .mailbox_overwrites
        .saturating_sub(cap_diag_before.mailbox_overwrites);
    let mailbox_overwrites = sck_overwrites.saturating_add(cap_slot_overwrites);
    drop(capture);

    let mut obs_list = presented_obs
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
    let (
        key_events,
        by_frame_id_snap,
        src_presented_ts_snap,
        src_zero_samples_snap,
        latest_pacer_mode,
    ) = {
        let t = telemetry.lock().unwrap_or_else(|e| e.into_inner());
        (
            t.key_events.clone(),
            t.by_frame_id.clone(),
            t.src_presented_ts.clone(),
            t.src_zero_present_samples.clone(),
            t.latest_pacer_mode,
        )
    };
    let (src_presented_in_win, src_dropped_zero_present) =
        compute_src_window_stats(&src_zero_samples_snap, run_start_media_us, run_end_media_us);
    let full_chain_ledger = BenchFullChainLedger {
        src_presented: src_presented_in_win,
        src_dropped_zero_present,
        pacer_mode: latest_pacer_mode,
        sck_callbacks: cap_diag_after
            .callbacks_total
            .saturating_sub(cap_diag_before.callbacks_total),
        sck_filtered_non_complete: cap_diag_after
            .filtered_non_complete
            .saturating_sub(cap_diag_before.filtered_non_complete),
        sck_filtered_empty_dirty: cap_diag_after
            .filtered_empty_dirty
            .saturating_sub(cap_diag_before.filtered_empty_dirty),
        sck_overwrites,
        sck_delivered: cap_diag_after
            .delivered_frames
            .saturating_sub(cap_diag_before.delivered_frames),
        same_screen_dedup_drops,
        cap_slot_overwrites,
        enc_submit_ok: enc_ledger.submit_ok,
        enc_ok: enc_ledger.total_encoded_ok(),
        enc_err: enc_ledger.enc_err,
        dec_ok: decoded_count,
        rx_presented_drawables: render_diag_after
            .presented_drawables
            .saturating_sub(render_diag_before.presented_drawables),
        rx_superseded_frames: render_diag_after
            .superseded_frames
            .saturating_sub(render_diag_before.superseded_frames),
        rx_no_drawable_drops: render_diag_after
            .no_drawable_drops
            .saturating_sub(render_diag_before.no_drawable_drops),
        rx_zero_present_drops: rx_zero_present_drops.load(Ordering::Relaxed),
        rx_obs_count: obs_list.len() as u64,
    };
    // 事后回填（backfill）：补齐因 UDP 遥测晚到 1–2ms 导致解码瞬间查不到 `src_presented_us / event_recv_us` 的观察记录；
    // 严格要求回填时间戳 `<= obs.presented_us`，防止长跑回绕或条码误码将未来帧时刻错填到旧帧。
    for obs in &mut obs_list {
        if let Some(bc) = obs.meta.barcode {
            if let Some(pkt) = by_frame_id_snap.get(&bc.frame_id) {
                if obs.meta.src_presented_us.is_none()
                    && pkt.src_presented_us > 0
                    && pkt.src_presented_us <= obs.presented_us
                {
                    obs.meta.src_presented_us = Some(pkt.src_presented_us);
                }
                if obs.meta.event_recv_us.is_none()
                    && pkt.event_recv_us > 0
                    && pkt.event_recv_us <= obs.presented_us
                {
                    obs.meta.event_recv_us = Some(pkt.event_recv_us);
                }
            }
        }
    }

    Ok(build_scenario_report_with_extras(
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
        Some(&by_frame_id_snap),
        Some(&src_presented_ts_snap),
        Some(&enc_ledger),
        Some(&full_chain_ledger),
    ))
}
