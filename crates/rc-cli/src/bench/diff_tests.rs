use super::*;
use crate::bench::stats::{DistStats, PacingMetrics, SnappinessSection};

fn sample_report(p50_ms: f64, low_1pct: f64, hitch: f64) -> BenchReport {
    BenchReport {
        schema_version: 1,
        scenarios: vec![ScenarioReport {
            id: "S3-motion-120".into(),
            target_fps: 120,
            snappiness: SnappinessSection {
                e2e_presented_ms: Some(DistStats {
                    count: 100,
                    p50: p50_ms,
                    ..Default::default()
                }),
                ..Default::default()
            },
            pacing: PacingMetrics {
                avg_fps: 118.0,
                low_1pct_fps: low_1pct,
                hitch_ms_per_s: hitch,
                ..Default::default()
            },
            ..Default::default()
        }],
        ..Default::default()
    }
}

#[test]
fn diff_catches_pseudo_optimization_with_low_fps_drop_or_hitch_spike() {
    let base = sample_report(17.5, 102.0, 2.0);
    let pseudo_opt = sample_report(15.0, 92.0, 9.5);
    let res = compare_reports(&base, &pseudo_opt);
    assert!(res.has_regression);
    assert!(res.summary_text.contains("REGRESSION"));
    assert!(res.summary_text.contains("1%Low下降>3fps"));
    assert!(res.summary_text.contains("Hitch上升>5ms/s"));
}

#[test]
fn diff_passes_true_improvement() {
    let base = sample_report(17.5, 102.0, 4.0);
    let better = sample_report(14.8, 112.0, 1.2);
    let res = compare_reports(&base, &better);
    assert!(!res.has_regression);
    assert!(res.summary_text.contains("OK"));
}

#[test]
fn diff_detects_mouse_click_regression() {
    let mk = |click_p50: f64| BenchReport {
        schema_version: 1,
        scenarios: vec![ScenarioReport {
            id: "S7-mouse-click-drag".into(),
            target_fps: 120,
            mouse: crate::bench::stats::MouseMetrics {
                click_i2p_ms: Some(DistStats {
                    count: 20,
                    p50: click_p50,
                    ..Default::default()
                }),
                ..Default::default()
            },
            pacing: PacingMetrics {
                avg_fps: 118.0,
                low_1pct_fps: 95.0,
                hitch_ms_per_s: 2.0,
                ..Default::default()
            },
            ..Default::default()
        }],
        ..Default::default()
    };
    let res = compare_reports(&mk(22.0), &mk(27.5));
    assert!(res.has_regression);
    assert!(res.summary_text.contains("主延迟P50劣化>2ms"));
}

#[test]
fn diff_detects_keyboard_and_ttff_regression() {
    let mk = |key_p50: f64, ttff_p50: f64| BenchReport {
        schema_version: 1,
        scenarios: vec![
            ScenarioReport {
                id: "S12-key-typing-quic".into(),
                target_fps: 120,
                keyboard: crate::bench::stats::KeyboardMetrics {
                    key_i2p_ms: Some(DistStats {
                        count: 20,
                        p50: key_p50,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                ..Default::default()
            },
            ScenarioReport {
                id: "S16-mixed-workflow-ttff".into(),
                target_fps: 120,
                system: crate::bench::stats::SystemMetrics {
                    ttff_ms: Some(DistStats {
                        count: 5,
                        p50: ttff_p50,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let res = compare_reports(&mk(25.0, 140.0), &mk(29.0, 180.0));
    assert!(res.has_regression);
    assert!(res.summary_text.contains("主延迟P50劣化>2ms"));
}
