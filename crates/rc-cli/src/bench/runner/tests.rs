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

#[test]
fn s6_wakeup_strict_matches_exact_first_and_rejects_cross_frame_subtraction() {
    use super::codec_and_render::TargetPacket;
    use super::report_helpers::compute_s6_wakeup_breakdown_strict;
    use rc_render_macos::barcode::BarcodePayload;
    use std::collections::HashMap;

    let make_obs =
        |fid: u16, ev_seq: u16, recv_us: u64, src_us: u64, pres_us: u64| PresentedObservation {
            presented_us: pres_us,
            meta: PendingPresentMeta {
                barcode: Some(BarcodePayload {
                    frame_id: fid,
                    event_seq: ev_seq,
                    cursor_x: 100,
                    cursor_y: 100,
                }),
                src_presented_us: Some(src_us),
                event_recv_us: Some(recv_us),
                sck_cb_us: src_us + 2_000,
                encode_done_us: src_us + 4_000,
                decode_done_us: src_us + 6_000,
                click_down_seq: 0,
                click_count: 0,
                scroll_seq: 0,
                key_down_seq: 0,
                key_up_seq: 0,
                last_key_mods: 0,
                key_is_down: false,
                key_recv_us: None,
            },
        };

    let mut by_fid = HashMap::<u16, TargetPacket>::new();
    let mut obs = Vec::new();
    let mut src_ts = Vec::new();

    // 轮次 1（t_emit = 3_000_000）：首帧精确命中（event_seq == wakeup_first_event_seq == 10），随后连续 12 帧无缺口达标爬坡。
    let emit1 = 3_000_000u64;
    for k in 0..14u16 {
        let fid = 100 + k;
        let ev_seq = 10 + k;
        let recv_us = emit1 + 2_000 + u64::from(k) * 8_333;
        let src_us = recv_us + 6_000;
        let pres_us = src_us + 8_000;
        by_fid.insert(
            fid,
            TargetPacket {
                frame_id: fid,
                src_presented_us: src_us,
                event_seq: ev_seq,
                event_recv_us: recv_us,
                wakeup_epoch: 1,
                wakeup_first_event_seq: 10,
                wakeup_first_recv_us: emit1 + 2_000,
                is_wakeup_first_frame: k == 0,
                ..TargetPacket::default()
            },
        );
        src_ts.push(src_us);
        obs.push(make_obs(fid, ev_seq, recv_us, src_us, pres_us));
    }

    // 轮次 2（t_emit = 7_000_000，距上轮末帧 > 2,800ms 真实静屏）：首帧（is_wakeup_first_frame=true）丢失，
    // 第 2 帧即使仍复刻 wakeup_first_event_seq=100 但 is_wakeup_first_frame=false，也绝不可伪装成慢首帧，必须记 lost_first=1。
    let emit2 = 7_000_000u64;
    let fid2 = 201u16;
    let recv2_first = emit2 + 2_000;
    let recv2_second = emit2 + 10_333;
    let src2 = recv2_second + 6_000;
    let pres2 = src2 + 8_000;
    by_fid.insert(
        fid2,
        TargetPacket {
            frame_id: fid2,
            src_presented_us: src2,
            event_seq: 100,
            event_recv_us: recv2_first,
            wakeup_epoch: 2,
            wakeup_first_event_seq: 100,
            wakeup_first_recv_us: recv2_first,
            is_wakeup_first_frame: false,
            ..TargetPacket::default()
        },
    );
    src_ts.push(src2);
    obs.push(make_obs(fid2, 100, recv2_first, src2, pres2));

    // 轮次 3（t_emit = 11_000_000）：相同 presented_us 出现两条记录（先后不可证），必须判 ambiguous=1（且不跨轮窃取爬坡）。
    let emit3 = 11_000_000u64;
    for (fid, ev_seq, is_first) in [(300u16, 200u16, true), (301u16, 201u16, false)] {
        let recv_us = emit3 + 2_000;
        let src_us = recv_us + 6_000;
        let pres_us = src_us + 8_000;
        by_fid.insert(
            fid,
            TargetPacket {
                frame_id: fid,
                src_presented_us: src_us,
                event_seq: ev_seq,
                event_recv_us: recv_us,
                wakeup_epoch: 3,
                wakeup_first_event_seq: 200,
                wakeup_first_recv_us: recv_us,
                is_wakeup_first_frame: is_first,
                ..TargetPacket::default()
            },
        );
        src_ts.push(src_us);
        obs.push(make_obs(fid, ev_seq, recv_us, src_us, pres_us));
    }

    // 故意打乱上屏观察列表顺序，验证内部稳定排序与歧义判定与顺序无关。
    obs.reverse();

    let (first_us, ramp_us, note) =
        compute_s6_wakeup_breakdown_strict(&obs, &by_fid, &src_ts, &[emit1, emit2, emit3], 120);
    assert_eq!(first_us, vec![16_000]);
    assert_eq!(ramp_us.len(), 1);
    let note = note.expect("strict note");
    assert!(note.contains("exact=1/3"), "note={note}");
    assert!(note.contains("lost_first=1"), "note={note}");
    assert!(note.contains("ambiguous=1"), "note={note}");
    assert!(note.contains("short_idle=0"), "note={note}");
    assert!(note.contains("unexpected_idle_src=0"), "note={note}");
}

#[test]
fn s1_static_report_uses_real_encode_ledger_and_conserves_counts() {
    use super::super::keyboard::KeyboardBenchState;
    use super::super::mouse::MouseBenchState;
    use super::codec_and_render::BenchEncodeLedger;
    use super::report_helpers::build_scenario_report_with_extras;
    use super::BenchSuite;

    let ledger = BenchEncodeLedger {
        submit_ok: 7,
        submit_err: 1,
        enc_ok_in_win: 4,
        enc_ok_late_drain: 1,
        enc_err: 1,
        enc_aborted: 0,
        enc_unfinished: 1,
        enc_ok_first_4s: 4,
        enc_ok_after_4s: 1,
        first_16_frame_offsets_ms: vec![120, 500, 1200, 3100, 4200],
    };
    assert!(ledger.is_conserved());

    // 即使解码成功数（decoded=3）与真实编码产出（5）不一致，S1 报告必须以真实编码产出为准且保留总时长分母。
    let rep = build_scenario_report_with_extras(
        BenchSuite::S1StaticIdle,
        "S1-static-idle",
        60,
        12.0,
        8,
        3,
        0,
        0,
        0,
        &[],
        &[],
        &[],
        &[],
        &[],
        &[],
        &[],
        &[],
        &[],
        &MouseBenchState::default(),
        &KeyboardBenchState::default(),
        None,
        None,
        None,
        Some(&ledger),
        None,
    );
    assert_eq!(rep.encoded_frames, 5);
    assert!((rep.encoded_fps - (5.0 / 12.0)).abs() < 1e-6);
    let note = rep
        .notes
        .iter()
        .find(|n| n.contains("S1 编码守恒账本"))
        .expect("ledger note");
    assert!(
        note.contains("enc_ok=5 (in_win=4 late_drain=1)"),
        "note={note}"
    );
    assert!(note.contains("decoded=3"), "note={note}");
    assert!(note.contains("conserved=true"), "note={note}");
    assert!(note.contains("first_4s=4 after_4s=1"), "note={note}");
}

#[test]
fn s1_diff_y_plane_prevents_rect_shift_false_positive_and_checks_beyond_4_rects() {
    use super::codec_and_render::diff_y_plane_and_dirty_rects;
    use rc_types::Rect;

    let (w, h) = (16usize, 16usize);
    let base = vec![0x20u8; w * h];

    // 1) 像素全同、脏区坐标变动或顺序变化：绝不可误报 dirty_rect_changed=true。
    let (full_same, dirty_same) =
        diff_y_plane_and_dirty_rects(Some((w, h, &base)), w, h, &base, &[Rect::new(10, 0, 6, 4)]);
    assert_eq!((full_same, dirty_same), (false, false));

    // 2) 第 5 个脏区像素变化、前 4 个不变：不截断 >4 脏区，必须准确报 (true, true)。
    let mut changed_5th = base.clone();
    changed_5th[12 * w + 12] = 0xEE;
    let five_rects = [
        Rect::new(0, 0, 2, 2),
        Rect::new(3, 0, 2, 2),
        Rect::new(6, 0, 2, 2),
        Rect::new(9, 0, 2, 2),
        Rect::new(12, 12, 2, 2),
    ];
    let (full_5th, dirty_5th) =
        diff_y_plane_and_dirty_rects(Some((w, h, &base)), w, h, &changed_5th, &five_rects);
    assert_eq!((full_5th, dirty_5th), (true, true));

    // 3) 变化落在脏区之外：full_y_changed=true 但 dirty_rect_changed=false。
    let (full_out, dirty_out) = diff_y_plane_and_dirty_rects(
        Some((w, h, &base)),
        w,
        h,
        &changed_5th,
        &[Rect::new(0, 0, 4, 4)],
    );
    assert_eq!((full_out, dirty_out), (true, false));
}

#[test]
fn s3_full_chain_ledger_diffs_warmup_zero_present_and_formats_all_stages() {
    use super::super::keyboard::KeyboardBenchState;
    use super::super::mouse::MouseBenchState;
    use super::codec_and_render::{
        compute_src_window_stats, BenchFullChainLedger, TargetPacerMode, TargetPacket,
    };
    use super::report_helpers::build_scenario_report_with_extras;
    use super::BenchSuite;

    // 1) 探针窗 UDP JSON 扩展字段反序列化（含未知/缺省兜底）。
    let p_dl: TargetPacket = serde_json::from_str(
        r#"{"frame_id":10,"src_presented_us":5000000,"event_seq":0,"event_recv_us":0,"dropped_zero_present":3,"pacer_mode":"displaylink"}"#,
    )
    .expect("parse displaylink packet");
    assert_eq!(p_dl.dropped_zero_present, 3);
    assert_eq!(p_dl.pacer_mode, TargetPacerMode::Displaylink);

    let p_fb: TargetPacket = serde_json::from_str(
        r#"{"frame_id":11,"src_presented_us":5008333,"event_seq":0,"event_recv_us":0,"pacer_mode":"sw_fallback"}"#,
    )
    .expect("parse sw_fallback packet");
    assert_eq!(p_fb.pacer_mode, TargetPacerMode::SwFallback);

    let p_unk: TargetPacket = serde_json::from_str(
        r#"{"frame_id":12,"src_presented_us":5016666,"event_seq":0,"event_recv_us":0,"pacer_mode":"future_mode"}"#,
    )
    .expect("parse unknown pacer_mode");
    assert_eq!(p_unk.pacer_mode, TargetPacerMode::Unknown);

    // 2) 窗口时间差分：严格剔除预热期（< start）的 2 次零上屏与收尾（> end）的 5 次零上屏。
    let samples = [
        (100_000, 1),
        (900_000, 2),
        (1_000_000, 2),
        (2_000_000, 3),
        (3_000_000, 5),
        (4_500_000, 10),
    ];
    let (src_in_win, dzp_delta) = compute_src_window_stats(&samples, 1_000_000, 3_500_000);
    assert_eq!(src_in_win, 3);
    assert_eq!(dzp_delta, 3); // 5 - 2

    // 3) S3 报告 notes 必须完整输出四阶段全链路增量账本。
    let fc = BenchFullChainLedger {
        src_presented: 1800,
        src_dropped_zero_present: 1,
        pacer_mode: TargetPacerMode::Displaylink,
        sck_callbacks: 1805,
        sck_filtered_non_complete: 2,
        sck_filtered_empty_dirty: 1,
        sck_overwrites: 0,
        sck_delivered: 1802,
        same_screen_dedup_drops: 4,
        cap_slot_overwrites: 1,
        enc_submit_ok: 1797,
        enc_ok: 1796,
        enc_err: 0,
        dec_ok: 1796,
        rx_presented_drawables: 1795,
        rx_superseded_frames: 1,
        rx_no_drawable_drops: 0,
        rx_zero_present_drops: 2,
        rx_obs_count: 1793,
    };
    let rep = build_scenario_report_with_extras(
        BenchSuite::S3Motion120,
        "S3-motion-120",
        120,
        15.0,
        1797,
        1796,
        1797,
        3,
        1,
        &[],
        &[],
        &[],
        &[],
        &[],
        &[],
        &[],
        &[],
        &[],
        &MouseBenchState::default(),
        &KeyboardBenchState::default(),
        None,
        None,
        None,
        None,
        Some(&fc),
    );
    let note = rep
        .notes
        .iter()
        .find(|n| n.contains("全链路增量账本"))
        .expect("full chain ledger note");
    assert!(
        note.contains("src_presented=1800 src_zero_present_drops=1 pacer_mode=displaylink"),
        "note={note}"
    );
    assert!(
        note.contains("sck(cb=1805 non_complete=2 empty_dirty=1 overwrites=0 delivered=1802) dedup_drops=4 cap_slot_overwrites=1"),
        "note={note}"
    );
    assert!(
        note.contains("enc(submit=1797 ok=1796 err=0) dec_ok=1796"),
        "note={note}"
    );
    assert!(
        note.contains("rx(drawables=1795 superseded=1 no_drawable=0 zero_present=2 obs=1793)"),
        "note={note}"
    );
}

mod p0_3_static_counts;
mod p0_4_frame_ledger;
mod p0_5_wakeup_match;
