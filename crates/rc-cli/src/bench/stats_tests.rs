use super::*;

#[test]
fn uniform_120hz_pacing_has_zero_jitter_and_full_lock() {
    let step_us = 8_333u64;
    let presented: Vec<u64> = (0..=240).map(|i| 1_000_000 + i * step_us).collect();
    let ids: Vec<Option<u16>> = (1..=241).map(|i| Some(i as u16)).collect();
    let m = compute_pacing_metrics(&presented, &ids, 120, 2.0);
    assert!(m.avg_fps >= 119.0 && m.avg_fps <= 121.0);
    assert!(m.low_1pct_fps >= 119.0);
    assert!(m.ifi_jitter_ms < 0.05);
    assert_eq!(m.hitch_ms_per_s, 0.0);
    assert!((m.cadence_lock_pct - 100.0).abs() < 1e-6);
}

#[test]
fn sawtooth_cadence_triggers_high_jitter_and_low_lock() {
    // 8.33ms / 16.67ms 交替：均值 ~80fps，但相邻帧间隔剧烈抖动 8.33ms。
    let mut presented = vec![1_000_000u64];
    for i in 0..120 {
        let dt = if i % 2 == 0 { 8_333 } else { 16_667 };
        presented.push(presented.last().unwrap() + dt);
    }
    let ids = vec![None; presented.len()];
    let m = compute_pacing_metrics(&presented, &ids, 120, 1.5);
    assert!((m.ifi_jitter_ms - 8.334).abs() < 0.05);
    assert!(m.hitch_ms_per_s > 100.0);
    assert!(m.cadence_lock_pct < 55.0);
}

#[test]
fn single_50ms_hitch_shows_up_in_low_1pct_and_hitch_rate() {
    let mut presented = vec![1_000_000u64];
    for i in 0..120 {
        let dt = if i == 30 || i == 90 { 50_000 } else { 16_667 };
        presented.push(presented.last().unwrap() + dt);
    }
    let ids = vec![None; presented.len()];
    let m = compute_pacing_metrics(&presented, &ids, 60, 2.0);
    assert!(
        m.low_1pct_fps < 30.0,
        "expected low_1pct_fps < 30.0, got {}",
        m.low_1pct_fps
    );
    assert!(m.low_0_1pct_fps < 25.0);
    // 阈值 = 1.5 * 16.667 = 25ms -> 2 次 50ms 产生 50ms hitch / 2s = 25 ms/s
    assert!((m.hitch_ms_per_s - 25.0).abs() < 1.0);
}

#[test]
fn dist_stats_empty_and_nominal() {
    let empty = DistStats::from_us(&[]);
    assert_eq!(empty.count, 0);
    assert_eq!(empty.p50, 0.0);

    let d = DistStats::from_us(&[5_000, 10_000, 15_000, 20_000, 25_000]);
    assert_eq!(d.count, 5);
    assert!((d.min - 5.0).abs() < 1e-6);
    assert!((d.p50 - 15.0).abs() < 1e-6);
    assert!((d.max - 25.0).abs() < 1e-6);
    assert!((d.iqr - 10.0).abs() < 1e-6);
}

#[test]
fn histogram_caps_overflow_bucket_at_30() {
    let h = histogram_1ms_from_us(&[500, 1_200, 1_900, 45_000]);
    assert_eq!(h.get(&0), Some(&1));
    assert_eq!(h.get(&1), Some(&2));
    assert_eq!(h.get(&30), Some(&1));
}

#[test]
fn merge_scenario_runs_picks_median_and_flags_high_iqr() {
    let make = |p50_ms: f64| ScenarioReport {
        id: "S4-step-i2p".into(),
        target_fps: 60,
        snappiness: SnappinessSection {
            step_i2p_ms: Some(DistStats {
                count: 10,
                p50: p50_ms,
                ..Default::default()
            }),
            ..Default::default()
        },
        ..Default::default()
    };
    let merged = merge_scenario_runs(&[make(14.0), make(22.0), make(16.0)]).unwrap();
    assert_eq!(merged.runs_merged, 3);
    assert!((merged.snappiness.step_i2p_ms.unwrap().p50 - 16.0).abs() < 1e-6);
    assert!(merged.iqr_warning);

    let tight = merge_scenario_runs(&[make(15.0), make(15.4), make(15.2)]).unwrap();
    assert!(!tight.iqr_warning);
}

#[test]
fn mouse_metrics_backward_compatible_and_mergeable() {
    let legacy_json = r#"{
        "id": "S2-motion-60",
        "target_fps": 60,
        "duration_s": 10.0,
        "runs_merged": 1,
        "iqr_warning": false,
        "encoded_frames": 600,
        "encoded_fps": 60.0,
        "capture": {
            "captured_frames": 600,
            "skipped_source_frames": 0,
            "mailbox_overwrites": 0,
            "stimulus_to_pts_ms": {"count":0,"min":0,"p50":0,"p95":0,"p99":0,"max":0,"mean":0,"iqr":0},
            "pts_to_callback_ms": {"count":0,"min":0,"p50":0,"p95":0,"p99":0,"max":0,"mean":0,"iqr":0},
            "mailbox_wait_ms": {"count":0,"min":0,"p50":0,"p95":0,"p99":0,"max":0,"mean":0,"iqr":0},
            "capture_to_encode_ms": {"count":0,"min":0,"p50":0,"p95":0,"p99":0,"max":0,"mean":0,"iqr":0},
            "stimulus_to_pts_hist_1ms": {}
        },
        "snappiness": {},
        "pacing": {"presented_frames":0,"duration_s":10,"avg_fps":0,"low_1pct_fps":0,"low_0_1pct_fps":0,"ifi_p50_ms":0,"ifi_p95_ms":0,"ifi_p99_ms":0,"ifi_max_ms":0,"ifi_jitter_ms":0,"hitch_ms_per_s":0,"cadence_lock_pct":0,"sustained_drop_pct":0},
        "notes": []
    }"#;
    let parsed: ScenarioReport = serde_json::from_str(legacy_json).expect("legacy json");
    assert_eq!(parsed.mouse, MouseMetrics::default());

    let m = |p50: f64| ScenarioReport {
        id: "S7-mouse-click-drag".into(),
        mouse: MouseMetrics {
            click_i2p_ms: Some(DistStats {
                count: 10,
                p50,
                ..Default::default()
            }),
            ..Default::default()
        },
        ..Default::default()
    };
    let merged = merge_scenario_runs(&[m(26.0), m(22.0), m(24.0)]).unwrap();
    assert!((merged.mouse.click_i2p_ms.unwrap().p50 - 24.0).abs() < 1e-6);
    assert_eq!(parsed.keyboard, KeyboardMetrics::default());
    assert_eq!(parsed.system, SystemMetrics::default());

    let kb = |key_p50: f64| ScenarioReport {
        id: "S12-key-typing-quic".into(),
        keyboard: KeyboardMetrics {
            key_i2p_ms: Some(DistStats {
                count: 20,
                p50: key_p50,
                ..Default::default()
            }),
            ..Default::default()
        },
        ..Default::default()
    };
    let merged_kb = merge_scenario_runs(&[kb(30.0), kb(24.0), kb(27.0)]).unwrap();
    assert!((merged_kb.keyboard.key_i2p_ms.unwrap().p50 - 27.0).abs() < 1e-6);
}
