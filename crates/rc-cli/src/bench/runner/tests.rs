use super::*;

#[test]
fn s6_wakeup_breakdown_records_substages_in_note() {
    let wakeup_ts = vec![1_000_000, 3_500_000];
    let obs = vec![
        PresentedObservation {
            presented_us: 1_045_000,
            meta: PendingPresentMeta {
                barcode: None,
                src_presented_us: Some(1_020_000),
                event_recv_us: Some(1_002_000),
                sck_cb_us: 1_026_000,
                encode_done_us: 1_030_000,
                decode_done_us: 1_032_000,
                click_down_seq: 0,
                click_count: 0,
                scroll_seq: 0,
                key_down_seq: 0,
                key_up_seq: 0,
                last_key_mods: 0,
                key_is_down: false,
                key_recv_us: None,
            },
        },
        PresentedObservation {
            presented_us: 3_550_000,
            meta: PendingPresentMeta {
                barcode: None,
                src_presented_us: Some(3_522_000),
                event_recv_us: Some(3_503_000),
                sck_cb_us: 3_528_000,
                encode_done_us: 3_533_000,
                decode_done_us: 3_535_000,
                click_down_seq: 0,
                click_count: 0,
                scroll_seq: 0,
                key_down_seq: 0,
                key_up_seq: 0,
                last_key_mods: 0,
                key_is_down: false,
                key_recv_us: None,
            },
        },
    ];
    let (first_us, _ramp_us, note) = compute_s6_wakeup_breakdown(&obs, &wakeup_ts, 120);
    assert_eq!(first_us, vec![45_000, 50_000]);
    let note = note.expect("breakdown note");
    assert!(note.contains("trigger->inj_app"));
    assert!(note.contains("inj_app->src_pres"));
    assert!(note.contains("src_pres->sck_cb"));
    assert!(note.contains("sck_cb->enc_done"));
    assert!(note.contains("enc->dec"));
    assert!(note.contains("dec->pres"));
    assert!(note.contains("n=2"));
}

mod p0_3_static_counts;
mod p0_4_frame_ledger;
mod p0_5_wakeup_match;
