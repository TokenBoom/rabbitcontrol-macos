use super::*;
use crate::bench::runner::PendingPresentMeta;
use rc_render_macos::barcode::BarcodePayload;

fn obs(presented_us: u64, cx: u16, cy: u16) -> PresentedObservation {
    PresentedObservation {
        presented_us,
        meta: PendingPresentMeta {
            barcode: Some(BarcodePayload {
                frame_id: 1,
                cursor_x: cx,
                cursor_y: cy,
                event_seq: 1,
            }),
            src_presented_us: None,
            event_recv_us: None,
            sck_cb_us: 0,
            encode_done_us: 0,
            decode_done_us: 0,
            click_down_seq: 0,
            click_count: 0,
            scroll_seq: 0,
            key_down_seq: 0,
            key_up_seq: 0,
            last_key_mods: 0,
            key_is_down: false,
            key_recv_us: None,
        },
    }
}

#[test]
fn settle_and_accuracy_excludes_late_settling_transition_frames() {
    let stops = vec![StopTargetEvent {
        stop_us: 1_000_000,
        hold_end_us: 1_240_000,
        expected_x: 500.0,
        expected_y: 400.0,
    }];
    let observations = vec![
        obs(1_050_000, 200, 400), // +50ms: still mid-sweep (300px off)
        obs(1_100_000, 100, 400), // +100ms: past 95ms margin, still settling (400px off)
        obs(1_115_000, 500, 400), // +115ms: settled (0px)
        obs(1_150_000, 501, 400), // +150ms: steady-state (1px)
    ];
    let (settle, errs) = compute_settle_and_accuracy(&observations, &stops);
    assert_eq!(settle, vec![115_000]);
    assert_eq!(errs, vec![0.0, 1.0]);
}

#[test]
fn settle_and_accuracy_still_reports_persistent_steady_state_offset() {
    let stops = vec![StopTargetEvent {
        stop_us: 2_000_000,
        hold_end_us: 2_240_000,
        expected_x: 500.0,
        expected_y: 400.0,
    }];
    let observations = vec![
        obs(2_100_000, 510, 400), // +100ms: <140ms fallback
        obs(2_160_000, 510, 400), // +160ms: persistent 10px bug must surface
    ];
    let (settle, errs) = compute_settle_and_accuracy(&observations, &stops);
    assert!(settle.is_empty());
    assert_eq!(errs, vec![10.0]);
}
