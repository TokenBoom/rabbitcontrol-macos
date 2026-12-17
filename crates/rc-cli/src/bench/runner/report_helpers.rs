//! 基准环境快照、场景摘要打印、轨迹插值与报告聚合辅助函数。

use std::collections::{BTreeSet, HashMap};
use std::process::Command;

use rc_capture_macos::host_time_us;
use rc_render_macos::media_time_us;
use rc_types::Resolution;

use super::super::keyboard::{populate_keyboard_report, KeyboardBenchState};
use super::super::mouse::{populate_mouse_report, MouseBenchState};
use super::super::stats::{
    compute_pacing_metrics, histogram_1ms_from_us, CaptureSection, DistStats, EnvSnapshot,
    KeyboardMetrics, MouseMetrics, ScenarioReport, SnappinessSection, SystemMetrics,
};
use super::codec_and_render::{BenchEncodeLedger, BenchFullChainLedger, TargetPacket};
use super::{BenchSuite, PresentedObservation, StepEvent, TargetKeyEvent};

pub(in crate::bench) fn collect_env_snapshot(res: Resolution, runs: u32) -> EnvSnapshot {
    let chip = command_stdout("sysctl", &["-n", "machdep.cpu.brand_string"])
        .unwrap_or_else(|| "Apple Silicon".to_string());
    let os_version =
        command_stdout("sw_vers", &["-productVersion"]).unwrap_or_else(|| "macOS".to_string());
    let git_commit = option_env!("RC_CLI_GIT_COMMIT")
        .filter(|s| !s.is_empty() && *s != "unknown")
        .map(str::to_string)
        .or_else(|| command_stdout("git", &["rev-parse", "--short", "HEAD"]))
        .unwrap_or_else(|| "unknown".to_string());
    let power_source = command_stdout("pmset", &["-g", "batt"])
        .and_then(|s| s.lines().next().map(str::to_string))
        .unwrap_or_else(|| "unknown".to_string());
    let clock_delta_us = (host_time_us() as i128 - i128::from(media_time_us())) as i64;

    EnvSnapshot {
        chip,
        os_version,
        resolution: format!("{}x{}", res.width, res.height),
        git_commit,
        power_source,
        clock_domain: "CMClockGetHostTimeClock/CACurrentMediaTime".to_string(),
        clock_delta_us,
        runs_per_scenario: runs,
    }
}

fn command_stdout(cmd: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(cmd).args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!s.is_empty()).then_some(s)
}

pub(super) fn print_scenario_summary(s: &ScenarioReport) {
    eprintln!(
        "  [{}] cap={} bc={} pres={} avg={:.1}fps 1%Low={:.1}fps jitter={:.2}ms hitch={:.1}ms/s A1={:.2}ms A2={:.2}ms A3={:.2}ms i2p_p50={}",
        s.id,
        s.capture.captured_frames,
        s.capture.barcode_decoded_frames,
        s.pacing.presented_frames,
        s.pacing.avg_fps,
        s.pacing.low_1pct_fps,
        s.pacing.ifi_jitter_ms,
        s.pacing.hitch_ms_per_s,
        s.capture.stimulus_to_pts_ms.p50,
        s.capture.pts_to_callback_ms.p50,
        s.capture.mailbox_wait_ms.p50,
        s.snappiness
            .step_i2p_ms
            .as_ref()
            .map_or("-".into(), |d| format!("{:.2}ms", d.p50)),
    );
}

pub(in crate::bench) fn interpolate_track(
    drag_pts: &[(u64, f64, f64)],
    ts: u64,
) -> Option<(f64, f64)> {
    let idx = drag_pts.partition_point(|p| p.0 <= ts);
    if idx > 0 && idx < drag_pts.len() {
        let (t0, x0, y0) = drag_pts[idx - 1];
        let (t1, x1, y1) = drag_pts[idx];
        if t1 > t0 && ts - t0 <= 40_000 && t1 - ts <= 40_000 {
            let frac = (ts - t0) as f64 / (t1 - t0) as f64;
            Some((x0 + (x1 - x0) * frac, y0 + (y1 - y0) * frac))
        } else {
            None
        }
    } else if idx > 0 {
        let (t0, x0, y0) = drag_pts[idx - 1];
        (ts.saturating_sub(t0) <= 40_000).then_some((x0, y0))
    } else {
        None
    }
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(super) fn build_scenario_report(
    suite: BenchSuite,
    id: &str,
    fps: u32,
    duration_s: f64,
    captured_frames: u64,
    decoded_frames: u64,
    barcode_decoded_frames: u64,
    skipped_source_frames: u64,
    mailbox_overwrites: u64,
    a1_samples: &[u64],
    a2_samples: &[u64],
    a3_samples: &[u64],
    a4_samples: &[u64],
    obs_list: &[PresentedObservation],
    steps: &[StepEvent],
    drag_pts: &[(u64, f64, f64)],
    wakeup_ts: &[u64],
    key_events: &[TargetKeyEvent],
    mouse_state: &MouseBenchState,
    kb_state: &KeyboardBenchState,
    ttff_stats: Option<DistStats>,
) -> ScenarioReport {
    build_scenario_report_with_extras(
        suite,
        id,
        fps,
        duration_s,
        captured_frames,
        decoded_frames,
        barcode_decoded_frames,
        skipped_source_frames,
        mailbox_overwrites,
        a1_samples,
        a2_samples,
        a3_samples,
        a4_samples,
        obs_list,
        steps,
        drag_pts,
        wakeup_ts,
        key_events,
        mouse_state,
        kb_state,
        ttff_stats,
        None,
        None,
        None,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_scenario_report_with_extras(
    suite: BenchSuite,
    id: &str,
    fps: u32,
    duration_s: f64,
    captured_frames: u64,
    decoded_frames: u64,
    barcode_decoded_frames: u64,
    skipped_source_frames: u64,
    mailbox_overwrites: u64,
    a1_samples: &[u64],
    a2_samples: &[u64],
    a3_samples: &[u64],
    a4_samples: &[u64],
    obs_list: &[PresentedObservation],
    steps: &[StepEvent],
    drag_pts: &[(u64, f64, f64)],
    wakeup_ts: &[u64],
    key_events: &[TargetKeyEvent],
    mouse_state: &MouseBenchState,
    kb_state: &KeyboardBenchState,
    ttff_stats: Option<DistStats>,
    telemetry_by_frame_id: Option<&HashMap<u16, TargetPacket>>,
    src_presented_ts: Option<&[u64]>,
    encode_ledger: Option<&BenchEncodeLedger>,
    full_chain_ledger: Option<&BenchFullChainLedger>,
) -> ScenarioReport {
    let presented_us: Vec<u64> = obs_list.iter().map(|o| o.presented_us).collect();
    let frame_ids: Vec<Option<u16>> = obs_list
        .iter()
        .map(|o| o.meta.barcode.map(|b| b.frame_id))
        .collect();

    let pacing = compute_pacing_metrics(&presented_us, &frame_ids, fps, duration_s);

    let e2e_samples: Vec<u64> = obs_list
        .iter()
        .filter_map(|o| {
            o.meta
                .src_presented_us
                .and_then(|src| o.presented_us.checked_sub(src))
        })
        .collect();

    let mut snappiness = SnappinessSection {
        e2e_presented_ms: (!e2e_samples.is_empty()).then(|| DistStats::from_us(&e2e_samples)),
        ..Default::default()
    };

    let mut notes = Vec::new();
    let mut mouse = MouseMetrics::default();
    let mut keyboard = KeyboardMetrics::default();
    let system = SystemMetrics {
        ttff_ms: ttff_stats,
        ..Default::default()
    };
    match suite {
        BenchSuite::S4StepI2p | BenchSuite::S9MouseQuicE2e => {
            let mut i2p_us = Vec::new();
            let mut inj_to_app = Vec::new();
            let mut app_to_src = Vec::new();
            for st in steps {
                if let Some(hit) = obs_list.iter().find(|o| {
                    o.presented_us >= st.emit_us
                        && o.meta.barcode.is_some_and(|bc| {
                            bc.cursor_x.abs_diff(st.target_x) <= 3
                                && bc.cursor_y.abs_diff(st.target_y) <= 3
                        })
                }) {
                    i2p_us.push(hit.presented_us - st.emit_us);
                    if let Some(ev_us) = hit.meta.event_recv_us {
                        if ev_us >= st.emit_us {
                            inj_to_app.push(ev_us - st.emit_us);
                        }
                        if let Some(src_us) = hit.meta.src_presented_us {
                            if src_us >= ev_us {
                                app_to_src.push(src_us - ev_us);
                            }
                        }
                    }
                }
            }
            if !i2p_us.is_empty() {
                snappiness.step_i2p_ms = Some(DistStats::from_us(&i2p_us));
            } else {
                notes
                    .push("S4 未匹配到阶跃坐标命中帧（请检查辅助功能权限及前台探针窗状态）".into());
            }
            if !inj_to_app.is_empty() {
                snappiness.inject_to_app_ms = Some(DistStats::from_us(&inj_to_app));
            }
            if !app_to_src.is_empty() {
                snappiness.app_to_src_present_ms = Some(DistStats::from_us(&app_to_src));
            }
        }
        BenchSuite::S5DragTrack => {
            let mut spatial_px = Vec::new();
            let mut equiv_ms = Vec::new();
            let mut outlier_dbg: Vec<(f64, u64, f64, f64, u16, u16, u16)> = Vec::new();
            let t_warmup = drag_pts.first().map_or(0, |p| p.0 + 500_000);
            let t_end = drag_pts.last().map_or(u64::MAX, |p| p.0);
            for o in obs_list {
                if o.presented_us < t_warmup || o.presented_us > t_end {
                    continue;
                }
                let Some(bc) = o.meta.barcode else {
                    continue;
                };
                if bc.event_seq == 0 {
                    continue;
                }
                // 在拖动轨迹时间表里线性插值查本地光标理想位置。
                if let Some((lx, ly)) = interpolate_track(drag_pts, o.presented_us) {
                    let dx = lx - f64::from(bc.cursor_x);
                    let dy = ly - f64::from(bc.cursor_y);
                    let dist = (dx * dx + dy * dy).sqrt();
                    spatial_px.push(dist);
                    equiv_ms.push((dist / 1200.0) * 1000.0);
                    outlier_dbg.push((
                        dist,
                        o.presented_us,
                        lx,
                        ly,
                        bc.cursor_x,
                        bc.cursor_y,
                        bc.event_seq,
                    ));
                }
            }
            if !spatial_px.is_empty() {
                let d_lag = DistStats::from_ms(&equiv_ms);
                let d_spatial = DistStats::from_ms(&spatial_px);
                if d_spatial.p95 > 120.0 {
                    outlier_dbg
                        .sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
                    for (dist, ts, lx, ly, cx, cy, seq) in outlier_dbg.iter().take(3) {
                        eprintln!(
                            "[bench S5 outlier] dist={dist:.1}px ts={ts} ideal=({lx:.1},{ly:.1}) barcode=({cx},{cy}) seq={seq}"
                        );
                    }
                }
                snappiness.lag_jitter_ms = Some((d_lag.p95 - d_lag.p50).max(0.0));
                snappiness.drag_spatial_lag_px = Some(d_spatial);
                snappiness.drag_equiv_lag_ms = Some(d_lag);
            } else {
                notes.push("S5 未收集到连续拖动有效轨迹样本".into());
            }
        }
        BenchSuite::S6IdleWakeup => {
            let (first_us, ramp_us, breakdown_note) = if let Some(by_fid) = telemetry_by_frame_id {
                compute_s6_wakeup_breakdown_strict(
                    obs_list,
                    by_fid,
                    src_presented_ts.unwrap_or(&[]),
                    wakeup_ts,
                    fps,
                )
            } else {
                compute_s6_wakeup_breakdown(obs_list, wakeup_ts, fps)
            };
            if !first_us.is_empty() {
                snappiness.wakeup_first_frame_ms = Some(DistStats::from_us(&first_us));
            }
            if !ramp_us.is_empty() {
                snappiness.wakeup_ramp_ms = Some(DistStats::from_us(&ramp_us));
            }
            if let Some(note) = breakdown_note {
                notes.push(note);
            }
        }
        BenchSuite::S1StaticIdle => {
            notes.push(
                "S1 静屏零编码测试：抑制同屏 Metal 上屏，避免 WindowServer 同屏合成自唤醒 SCK"
                    .into(),
            );
            if let Some(l) = encode_ledger {
                notes.push(format!(
                    "S1 编码守恒账本: submit_ok={} submit_err={} enc_ok={} (in_win={} late_drain={}) enc_err={} enc_aborted={} unfinished={} decoded={} conserved={} | first_4s={} after_4s={} offsets_ms={:?}",
                    l.submit_ok,
                    l.submit_err,
                    l.total_encoded_ok(),
                    l.enc_ok_in_win,
                    l.enc_ok_late_drain,
                    l.enc_err,
                    l.enc_aborted,
                    l.enc_unfinished,
                    decoded_frames,
                    l.is_conserved(),
                    l.enc_ok_first_4s,
                    l.enc_ok_after_4s,
                    l.first_16_frame_offsets_ms,
                ));
            }
        }
        BenchSuite::S2Motion60 | BenchSuite::S3Motion120 => {
            if let Some(fc) = full_chain_ledger {
                notes.push(format!(
                    "全链路增量账本: src_presented={} src_zero_present_drops={} pacer_mode={} | sck(cb={} non_complete={} empty_dirty={} overwrites={} delivered={}) dedup_drops={} cap_slot_overwrites={} | enc(submit={} ok={} err={}) dec_ok={} | rx(drawables={} superseded={} no_drawable={} zero_present={} obs={})",
                    fc.src_presented,
                    fc.src_dropped_zero_present,
                    fc.pacer_mode.as_str(),
                    fc.sck_callbacks,
                    fc.sck_filtered_non_complete,
                    fc.sck_filtered_empty_dirty,
                    fc.sck_overwrites,
                    fc.sck_delivered,
                    fc.same_screen_dedup_drops,
                    fc.cap_slot_overwrites,
                    fc.enc_submit_ok,
                    fc.enc_ok,
                    fc.enc_err,
                    fc.dec_ok,
                    fc.rx_presented_drawables,
                    fc.rx_superseded_frames,
                    fc.rx_no_drawable_drops,
                    fc.rx_zero_present_drops,
                    fc.rx_obs_count,
                ));
            }
        }
        _ => {}
    }
    populate_mouse_report(
        suite,
        obs_list,
        drag_pts,
        mouse_state,
        &mut snappiness,
        &mut mouse,
        &mut notes,
    );
    populate_keyboard_report(obs_list, key_events, kb_state, &mut keyboard, &mut notes);

    let encoded_frames = if suite == BenchSuite::S1StaticIdle {
        encode_ledger.map_or(decoded_frames, BenchEncodeLedger::total_encoded_ok)
    } else {
        obs_list.len() as u64
    };
    let encoded_fps = encoded_frames as f64 / duration_s.max(0.001);

    ScenarioReport {
        id: id.to_string(),
        target_fps: fps,
        duration_s,
        runs_merged: 1,
        iqr_warning: false,
        encoded_frames,
        encoded_fps,
        capture: CaptureSection {
            captured_frames,
            barcode_decoded_frames,
            skipped_source_frames,
            mailbox_overwrites,
            stimulus_to_pts_ms: DistStats::from_us(a1_samples),
            pts_to_callback_ms: DistStats::from_us(a2_samples),
            mailbox_wait_ms: DistStats::from_us(a3_samples),
            capture_to_encode_ms: DistStats::from_us(a4_samples),
            stimulus_to_pts_hist_1ms: histogram_1ms_from_us(a1_samples),
        },
        snappiness,
        mouse,
        keyboard,
        system,
        pacing,
        notes,
    }
}

pub(super) fn compute_s6_wakeup_breakdown(
    obs_list: &[PresentedObservation],
    wakeup_ts: &[u64],
    fps: u32,
) -> (Vec<u64>, Vec<u64>, Option<String>) {
    let mut first_us = Vec::new();
    let mut ramp_us = Vec::new();
    let mut trig_to_inj = Vec::new();
    let mut inj_to_src = Vec::new();
    let mut src_to_cb = Vec::new();
    let mut cb_to_enc = Vec::new();
    let mut enc_to_dec = Vec::new();
    let mut dec_to_pres = Vec::new();
    let target_dt_us = (1_000_000 / u64::from(fps.max(1))) * 5 / 4; // 1.25T

    for &t_emit in wakeup_ts {
        let first_pos = obs_list.iter().position(|o| {
            o.presented_us >= t_emit
                && o.presented_us - t_emit <= 1_000_000
                && o.meta.event_recv_us.is_some_and(|er| er >= t_emit)
        });
        if let Some(start_idx) = first_pos {
            let first_obs = &obs_list[start_idx];
            first_us.push(first_obs.presented_us - t_emit);
            if let Some(er) = first_obs.meta.event_recv_us {
                if er >= t_emit {
                    trig_to_inj.push(er - t_emit);
                }
                if let Some(sp) = first_obs.meta.src_presented_us {
                    if sp >= er {
                        inj_to_src.push(sp - er);
                    }
                    if first_obs.meta.sck_cb_us >= sp {
                        src_to_cb.push(first_obs.meta.sck_cb_us - sp);
                    }
                }
            }
            if first_obs.meta.sck_cb_us > 0
                && first_obs.meta.encode_done_us >= first_obs.meta.sck_cb_us
            {
                cb_to_enc.push(first_obs.meta.encode_done_us - first_obs.meta.sck_cb_us);
            }
            if first_obs.meta.encode_done_us > 0
                && first_obs.meta.decode_done_us >= first_obs.meta.encode_done_us
            {
                enc_to_dec.push(first_obs.meta.decode_done_us - first_obs.meta.encode_done_us);
            }
            if first_obs.meta.decode_done_us > 0
                && first_obs.presented_us >= first_obs.meta.decode_done_us
            {
                dec_to_pres.push(first_obs.presented_us - first_obs.meta.decode_done_us);
            }
            // 连续 3 个满足 Δ_i <= 1.25T 的第 1 帧作为爬坡完成点。
            let slice = &obs_list[start_idx..];
            let mut streak = 0u32;
            for w in slice.windows(2) {
                if w[1].presented_us - w[0].presented_us <= target_dt_us {
                    streak += 1;
                    if streak >= 3 {
                        ramp_us.push(w[1].presented_us - t_emit);
                        break;
                    }
                } else {
                    streak = 0;
                }
            }
        }
    }

    let note = if !trig_to_inj.is_empty() {
        let s1 = DistStats::from_us(&trig_to_inj);
        let s2 = DistStats::from_us(&inj_to_src);
        let s3 = DistStats::from_us(&src_to_cb);
        let s4 = DistStats::from_us(&cb_to_enc);
        let s5 = DistStats::from_us(&enc_to_dec);
        let s6 = DistStats::from_us(&dec_to_pres);
        Some(format!(
            "S6 唤醒分段拆解 (n={}): trigger->inj_app P50={:.2}ms/P95={:.2}ms, inj_app->src_pres P50={:.2}ms/P95={:.2}ms, src_pres->sck_cb P50={:.2}ms/P95={:.2}ms, sck_cb->enc_done P50={:.2}ms/P95={:.2}ms, enc->dec P50={:.2}ms/P95={:.2}ms, dec->pres P50={:.2}ms/P95={:.2}ms",
            s1.count,
            s1.p50,
            s1.p95,
            s2.p50,
            s2.p95,
            s3.p50,
            s3.p95,
            s4.p50,
            s4.p95,
            s5.p50,
            s5.p95,
            s6.p50,
            s6.p95
        ))
    } else {
        None
    };

    (first_us, ramp_us, note)
}

/// 严格版 S6 唤醒首帧与爬坡拆解（P0-5）：
/// - 按 `presented_us` 稳定排序，拒绝跨轮复用同一 `frame_id`；
/// - 核查每轮真实静屏空档（对比 2,500ms 门槛）与静屏期间意外源帧数；
/// - 仅当接收上屏帧的 `bc.event_seq == pkt.wakeup_first_event_seq` 且 `wakeup_first_recv_us >= t_emit`
///   时计入严格首帧各阶段拆解；若首帧丢失（`bc.event_seq != wakeup_first_event_seq`），仅计独立可见首帧耗时，
///   严禁拿后续事件的 `src_presented_us/presented_us` 与 `wakeup_first_recv_us` 跨帧相减伪造延迟；
/// - 爬坡要求连续 12 个无缺口帧间隔（`frame_id` 严格递增 1）且窗口均帧率 ≥ `0.9 * fps`。
pub(super) fn compute_s6_wakeup_breakdown_strict(
    obs_list: &[PresentedObservation],
    by_frame_id: &HashMap<u16, TargetPacket>,
    src_presented_ts: &[u64],
    wakeup_ts: &[u64],
    fps: u32,
) -> (Vec<u64>, Vec<u64>, Option<String>) {
    const IDLE_MIN_US: u64 = 2_500_000;
    const RAMP_INTERVALS: usize = 12;

    let mut sorted: Vec<&PresentedObservation> = obs_list.iter().collect();
    sorted.sort_by_key(|o| o.presented_us);
    let mut src_sorted: Vec<u64> = src_presented_ts
        .iter()
        .copied()
        .filter(|&t| t > 0)
        .collect();
    src_sorted.sort_unstable();

    let mut strict_first_us = Vec::new();
    let mut visible_first_us = Vec::new();
    let mut ramp_us = Vec::new();
    let mut trig_to_inj = Vec::new();
    let mut inj_to_src = Vec::new();
    let mut src_to_cb = Vec::new();
    let mut cb_to_enc = Vec::new();
    let mut enc_to_dec = Vec::new();
    let mut dec_to_pres = Vec::new();
    let mut idle_gaps_us = Vec::new();
    let mut short_idle_rounds = 0u64;
    let mut first_frame_lost_count = 0u64;
    let mut ambiguous_rounds = 0u64;
    let mut unmatched_rounds = 0u64;
    let mut unexpected_idle_frames = 0u64;
    let mut used_fids = BTreeSet::<u16>::new();
    let mut used_epochs = BTreeSet::<u32>::new();

    let min_ramp_fps = f64::from(fps.max(1)) * 0.9;
    let target_dt_us = (1_000_000 / u64::from(fps.max(1))) * 5 / 4; // 1.25T

    for (round_idx, &t_emit) in wakeup_ts.iter().enumerate() {
        let next_t_emit = wakeup_ts.get(round_idx + 1).copied();
        // 核查本轮唤醒前的真实静屏空档（源端与接收端分别取最后一个 < t_emit 的上屏时刻，全部轮次统一校验）。
        let last_rx_before = sorted
            .iter()
            .rev()
            .find(|o| o.presented_us < t_emit)
            .map_or(0, |o| o.presented_us);
        let last_src_before = src_sorted
            .iter()
            .rev()
            .copied()
            .find(|&t| t < t_emit)
            .unwrap_or(0);
        let origin = last_rx_before.max(last_src_before);
        if origin > 0 && t_emit > origin {
            let gap = t_emit - origin;
            idle_gaps_us.push(gap);
            if gap < IDLE_MIN_US {
                short_idle_rounds += 1;
            }
            if round_idx > 0 {
                let prev_emit = wakeup_ts[round_idx - 1];
                // 上轮连发 1.0s + 80ms 续绘，1.5s 后至本轮 t_emit 之间若出现源帧即属静屏期意外唤醒帧。
                let quiet_start = prev_emit.saturating_add(1_500_000);
                if quiet_start < t_emit {
                    unexpected_idle_frames += src_sorted
                        .iter()
                        .filter(|&&t| t > quiet_start && t < t_emit)
                        .count() as u64;
                }
            }
        }

        let win_end = next_t_emit.map_or(t_emit.saturating_add(1_000_000), |nt| {
            t_emit.saturating_add(1_000_000).min(nt.saturating_sub(1))
        });
        let first_pos = sorted.iter().position(|o| {
            if o.presented_us < t_emit || o.presented_us > win_end {
                return false;
            }
            let Some(bc) = o.meta.barcode else {
                return false;
            };
            if used_fids.contains(&bc.frame_id) {
                return false;
            }
            // 若 by_frame_id 中存在该帧遥测，绝不允许用 meta_ok 绕过已消费的 wakeup_epoch 约束。
            match by_frame_id.get(&bc.frame_id) {
                Some(p) => {
                    (p.wakeup_epoch == 0 || !used_epochs.contains(&p.wakeup_epoch))
                        && (p.wakeup_first_recv_us >= t_emit || p.event_recv_us >= t_emit)
                }
                None => o.meta.event_recv_us.is_some_and(|er| er >= t_emit),
            }
        });

        let Some(start_idx) = first_pos else {
            unmatched_rounds += 1;
            continue;
        };

        let first_obs = sorted[start_idx];
        let first_pres_us = first_obs.presented_us;
        // 同一 presented_us 出现多条候选记录时先后不可证，显式判歧义拒绝依赖回调顺序。
        let same_pres_count = sorted
            .iter()
            .filter(|o| o.presented_us == first_pres_us)
            .count();
        if same_pres_count > 1 {
            ambiguous_rounds += 1;
            continue;
        }
        let Some(bc) = first_obs.meta.barcode else {
            unmatched_rounds += 1;
            continue;
        };
        used_fids.insert(bc.frame_id);
        let vis_dt = first_pres_us - t_emit;
        visible_first_us.push(vis_dt);

        let pkt_opt = by_frame_id.get(&bc.frame_id);
        let round_epoch = pkt_opt
            .filter(|p| p.wakeup_epoch > 0 && p.wakeup_first_recv_us >= t_emit)
            .map(|p| p.wakeup_epoch);
        let exact_first_match = pkt_opt.is_some_and(|p| {
            p.is_wakeup_first_frame
                && p.wakeup_epoch > 0
                && !used_epochs.contains(&p.wakeup_epoch)
                && p.wakeup_first_event_seq > 0
                && bc.event_seq == p.wakeup_first_event_seq
                && p.wakeup_first_recv_us >= t_emit
        });

        if exact_first_match {
            let pkt = pkt_opt.expect("checked above");
            used_epochs.insert(pkt.wakeup_epoch);
            strict_first_us.push(vis_dt);
            let er = pkt.wakeup_first_recv_us;
            trig_to_inj.push(er - t_emit);
            if pkt.src_presented_us >= er {
                inj_to_src.push(pkt.src_presented_us - er);
            }
            if first_obs.meta.sck_cb_us >= pkt.src_presented_us && pkt.src_presented_us > 0 {
                src_to_cb.push(first_obs.meta.sck_cb_us - pkt.src_presented_us);
            }
            if first_obs.meta.sck_cb_us > 0
                && first_obs.meta.encode_done_us >= first_obs.meta.sck_cb_us
            {
                cb_to_enc.push(first_obs.meta.encode_done_us - first_obs.meta.sck_cb_us);
            }
            if first_obs.meta.encode_done_us > 0
                && first_obs.meta.decode_done_us >= first_obs.meta.encode_done_us
            {
                enc_to_dec.push(first_obs.meta.decode_done_us - first_obs.meta.encode_done_us);
            }
            if first_obs.meta.decode_done_us > 0 && first_pres_us >= first_obs.meta.decode_done_us {
                dec_to_pres.push(first_pres_us - first_obs.meta.decode_done_us);
            }
        } else {
            // 即便首帧丢失，若该 epoch 已确认归属本轮仍须消费，防止后续轮次盗用。
            if let Some(ep) = round_epoch {
                used_epochs.insert(ep);
            }
            first_frame_lost_count += 1;
        }

        // 严格无缺口爬坡判定：限定在本轮 `[t_emit, win_end]` 且同 `wakeup_epoch` 内，
        // 连续 RAMP_INTERVALS 个相邻间隔满足 frame_id 递增 1（模 65_534）、Δ_i <= 1.25T 且窗口均帧率 >= 0.9*fps。
        let slice = &sorted[start_idx..];
        let mut streak = 0usize;
        for i in 1..slice.len() {
            let prev = slice[i - 1];
            let cur = slice[i];
            if cur.presented_us > win_end {
                break;
            }
            let same_epoch = match (
                round_epoch,
                cur.meta.barcode.and_then(|b| by_frame_id.get(&b.frame_id)),
            ) {
                (Some(ep), Some(p)) if p.wakeup_epoch > 0 => p.wakeup_epoch == ep,
                _ => true,
            };
            if !same_epoch {
                break;
            }
            let fid_contiguous = match (prev.meta.barcode, cur.meta.barcode) {
                (Some(a), Some(b)) => {
                    let expected = if a.frame_id >= 65_534 {
                        1
                    } else {
                        a.frame_id + 1
                    };
                    b.frame_id == expected
                }
                _ => false,
            };
            let dt = cur.presented_us.saturating_sub(prev.presented_us);
            if fid_contiguous && dt > 0 && dt <= target_dt_us {
                streak += 1;
                if streak >= RAMP_INTERVALS {
                    let win_start_t = slice[i - RAMP_INTERVALS].presented_us;
                    let span_us = cur.presented_us.saturating_sub(win_start_t);
                    if span_us > 0 {
                        let win_fps = (RAMP_INTERVALS as f64) * 1_000_000.0 / (span_us as f64);
                        if win_fps >= min_ramp_fps {
                            ramp_us.push(cur.presented_us - t_emit);
                            break;
                        }
                    }
                }
            } else {
                streak = 0;
            }
        }
    }

    let idle_summary = if !idle_gaps_us.is_empty() {
        let g = DistStats::from_us(&idle_gaps_us);
        format!(
            "idle_gap P50={:.1}ms/min={:.1}ms short_idle={short_idle_rounds} unexpected_idle_src={unexpected_idle_frames}",
            g.p50, g.min
        )
    } else {
        format!("idle_gap=N/A short_idle={short_idle_rounds} unexpected_idle_src={unexpected_idle_frames}")
    };

    let vis_summary = if !visible_first_us.is_empty() {
        let v = DistStats::from_us(&visible_first_us);
        format!(
            "visible_first P50={:.2}ms/P95={:.2}ms(n={})",
            v.p50, v.p95, v.count
        )
    } else {
        "visible_first=N/A".to_string()
    };

    let note = if !trig_to_inj.is_empty() {
        let s1 = DistStats::from_us(&trig_to_inj);
        let s2 = DistStats::from_us(&inj_to_src);
        let s3 = DistStats::from_us(&src_to_cb);
        let s4 = DistStats::from_us(&cb_to_enc);
        let s5 = DistStats::from_us(&enc_to_dec);
        let s6 = DistStats::from_us(&dec_to_pres);
        Some(format!(
            "S6 严格唤醒拆解 (exact={}/{} lost_first={} ambiguous={} unmatched={}): trigger->inj_app P50={:.2}ms/P95={:.2}ms, inj_app->src_pres P50={:.2}ms/P95={:.2}ms, src_pres->sck_cb P50={:.2}ms/P95={:.2}ms, sck_cb->enc_done P50={:.2}ms/P95={:.2}ms, enc->dec P50={:.2}ms/P95={:.2}ms, dec->pres P50={:.2}ms/P95={:.2}ms; {vis_summary}; {idle_summary}",
            s1.count,
            wakeup_ts.len(),
            first_frame_lost_count,
            ambiguous_rounds,
            unmatched_rounds,
            s1.p50,
            s1.p95,
            s2.p50,
            s2.p95,
            s3.p50,
            s3.p95,
            s4.p50,
            s4.p95,
            s5.p50,
            s5.p95,
            s6.p50,
            s6.p95
        ))
    } else {
        Some(format!(
            "S6 严格唤醒拆解 (exact=0/{} lost_first={} ambiguous={} unmatched={}): {vis_summary}; {idle_summary}",
            wakeup_ts.len(),
            first_frame_lost_count,
            ambiguous_rounds,
            unmatched_rounds
        ))
    };

    // 主指标 `wakeup_first_frame_ms` 仅采信严格命中首帧；若全丢首帧则为空并在 notes 明示 lost_first。
    (strict_first_us, ramp_us, note)
}
