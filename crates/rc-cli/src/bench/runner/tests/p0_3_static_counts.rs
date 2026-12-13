//! P0-3 离线已知答案反例：对照 `build_scenario_report` 旧 S1 口径与虚拟时间编码事件账本。
//! 纯 Rust 虚拟时间，不触碰屏幕、鼠标、权限、真实视频、墙钟或平台热路径。

use std::collections::BTreeMap;

use super::super::{report_helpers::build_scenario_report, BenchSuite};
use crate::bench::keyboard::KeyboardBenchState;
use crate::bench::mouse::MouseBenchState;
use crate::bench::stats::ScenarioReport;

const WIN_END: u64 = 12_000_000;
const WIN_S: f64 = 12.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ev {
    SubOk(u64, u64),
    SubErr(u64, u64),
    EncOk(u64, u64),
    EncErr(u64, u64),
    DecOk(u64, u64),
    DecDrop(u64, u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    SubErr,
    Fly(u64),
    EncErr,
    Enc(u64, Option<bool>),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Ledger {
    sub: u64,
    sub_ok: u64,
    sub_err: u64,
    enc_in: u64,
    enc_late: u64,
    enc_ok: u64,
    enc_err: u64,
    in_flight: u64,
    dec_ok: u64,
    dec_miss: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LedgerErr {
    BadId(u64),
    SubAfterWin(u64),
    DupSub(u64),
    DupEnc(u64),
    DupDec(u64),
    NoSub(u64),
    GapId(u64),
    AfterSubErr(u64),
    NoEncOk(u64),
    TimeBack(u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GateErr {
    NotConserved(&'static str),
    InFlight(u64),
    NonZeroEnc(u64),
    Failed(u64, u64),
}

fn reduce(events: &[Ev], win_end: u64) -> Result<Ledger, LedgerErr> {
    use LedgerErr as E;
    let mut frames: BTreeMap<u64, Stage> = BTreeMap::new();
    for &ev in events {
        match ev {
            Ev::SubOk(id, t) | Ev::SubErr(id, t) => {
                if id == 0 {
                    return Err(E::BadId(id));
                }
                if t > win_end {
                    return Err(E::SubAfterWin(id));
                }
                let st = if matches!(ev, Ev::SubOk(..)) {
                    Stage::Fly(t)
                } else {
                    Stage::SubErr
                };
                if frames.insert(id, st).is_some() {
                    return Err(E::DupSub(id));
                }
            }
            Ev::EncOk(id, t) | Ev::EncErr(id, t) => {
                let st = frames.get_mut(&id).ok_or(E::NoSub(id))?;
                match *st {
                    Stage::SubErr => return Err(E::AfterSubErr(id)),
                    Stage::Fly(sub_t) if t < sub_t => return Err(E::TimeBack(id)),
                    Stage::Fly(_) => {
                        *st = match ev {
                            Ev::EncOk(..) => Stage::Enc(t, None),
                            _ => Stage::EncErr,
                        };
                    }
                    Stage::EncErr | Stage::Enc(..) => return Err(E::DupEnc(id)),
                }
            }
            Ev::DecOk(id, t) | Ev::DecDrop(id, t) => {
                let st = frames.get_mut(&id).ok_or(E::NoSub(id))?;
                match *st {
                    Stage::Enc(et, None) if t < et => return Err(E::TimeBack(id)),
                    Stage::Enc(et, None) => {
                        *st = Stage::Enc(et, Some(matches!(ev, Ev::DecOk(..))));
                    }
                    Stage::Enc(_, Some(_)) => return Err(E::DupDec(id)),
                    _ => return Err(E::NoEncOk(id)),
                }
            }
        }
    }
    for (idx, &id) in frames.keys().enumerate() {
        if id != idx as u64 + 1 {
            return Err(E::GapId(idx as u64 + 1));
        }
    }
    let mut l = Ledger::default();
    for &st in frames.values() {
        l.sub += 1;
        match st {
            Stage::SubErr => l.sub_err += 1,
            Stage::Fly(_) => (l.sub_ok, l.in_flight) = (l.sub_ok + 1, l.in_flight + 1),
            Stage::EncErr => (l.sub_ok, l.enc_err) = (l.sub_ok + 1, l.enc_err + 1),
            Stage::Enc(t, dec) => {
                (l.sub_ok, l.enc_ok) = (l.sub_ok + 1, l.enc_ok + 1);
                l.enc_in += u64::from(t <= win_end);
                l.enc_late += u64::from(t > win_end);
                l.dec_ok += u64::from(dec == Some(true));
                l.dec_miss += u64::from(dec != Some(true));
            }
        }
    }
    Ok(l)
}

fn check_gate(l: &Ledger) -> Result<(), GateErr> {
    use GateErr as G;
    for (ok, part) in [
        (l.sub == l.sub_ok + l.sub_err, "submit"),
        (l.sub_ok == l.enc_ok + l.enc_err + l.in_flight, "encode"),
        (l.enc_ok == l.enc_in + l.enc_late, "window"),
        (l.enc_ok == l.dec_ok + l.dec_miss, "decode"),
    ] {
        if !ok {
            return Err(G::NotConserved(part));
        }
    }
    match (l.in_flight, l.enc_ok, l.sub_err, l.enc_err) {
        (n, _, _, _) if n > 0 => Err(G::InFlight(n)),
        (_, n, _, _) if n > 0 => Err(G::NonZeroEnc(n)),
        (_, _, s, e) if s > 0 || e > 0 => Err(G::Failed(s, e)),
        _ => Ok(()),
    }
}

fn run_case(events: &[Ev]) -> (Ledger, ScenarioReport) {
    let l = reduce(events, WIN_END).unwrap();
    let (ms, ks) = (MouseBenchState::default(), KeyboardBenchState::default());
    let rep = build_scenario_report(
        BenchSuite::S1StaticIdle,
        "S1-static-idle",
        60,
        WIN_S,
        l.sub,
        l.dec_ok,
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
        &ms,
        &ks,
        None,
    );
    (l, rep)
}

fn assert_legacy_zero(r: &ScenarioReport) {
    assert_eq!(r.encoded_frames, 0);
    assert_eq!(r.encoded_fps.to_bits(), 0.0_f64.to_bits());
}

fn frame_ev(id: u64, t: u64, ok: bool) -> [Ev; 3] {
    let d = if ok {
        Ev::DecOk(id, t + 4_000)
    } else {
        Ev::DecDrop(id, t + 4_000)
    };
    [Ev::SubOk(id, t), Ev::EncOk(id, t + 2_000), d]
}

fn ok_frames(n: u64) -> Vec<Ev> {
    (1..=n)
        .flat_map(|i| frame_ev(i, i * 100_000, true))
        .collect()
}

#[test]
fn p0_3_same_decoded_count_diverges_from_actual_encoded_outputs() {
    let a = ok_frames(3);
    let mut b = a.clone();
    for i in 4..=5 {
        b.extend(frame_ev(i, i * 100_000, false));
    }
    let mut c = frame_ev(1, 100_000, false).to_vec();
    c.extend([Ev::SubOk(2, 200_000), Ev::EncOk(2, 202_000)]);
    let ((la, ra), (lb, rb), (lc, rc)) = (run_case(&a), run_case(&b), run_case(&c));
    assert_eq!((la.dec_ok, lb.dec_ok), (3, 3));
    assert_eq!((ra.encoded_frames, rb.encoded_frames), (3, 3));
    assert_eq!(ra.encoded_fps.to_bits(), rb.encoded_fps.to_bits());
    assert_eq!((lb.enc_ok, lb.enc_ok - rb.encoded_frames), (5, 2));
    assert_eq!(rb.capture.captured_frames, 5);
    assert_eq!(rb.pacing.presented_frames, 0);
    assert_legacy_zero(&rc);
    assert_eq!((lc.enc_ok, lc.enc_ok - rc.encoded_frames), (2, 2));
    assert_eq!(check_gate(&lc), Err(GateErr::NonZeroEnc(2)));
}

#[test]
fn p0_3_submit_and_encode_failures_are_accounted_not_encoded() {
    use Ev::{EncErr, SubErr, SubOk};
    let mut mixed = ok_frames(1);
    mixed.extend(frame_ev(2, 100_000, false));
    mixed.extend([SubErr(3, 150_000), SubOk(4, 200_000), EncErr(4, 203_000)]);
    let (lm, rm) = run_case(&mixed);
    assert_eq!((lm.sub, lm.sub_ok, lm.sub_err), (4, 3, 1));
    assert_eq!((lm.enc_ok, lm.enc_err, lm.in_flight), (2, 1, 0));
    assert_eq!((rm.encoded_frames, lm.enc_ok - rm.encoded_frames), (1, 1));
    assert_eq!(check_gate(&lm), Err(GateErr::NonZeroEnc(2)));
    let (lf, rf) = run_case(&[SubErr(1, 50_000), SubOk(2, 100_000), EncErr(2, 103_000)]);
    assert_legacy_zero(&rf);
    assert_eq!(lf.enc_ok, 0);
    assert_eq!(check_gate(&lf), Err(GateErr::Failed(1, 1)));
}

#[test]
fn p0_3_late_async_encode_after_window_exposes_legacy_zero_blindspot() {
    use Ev::{DecDrop, EncOk, SubOk};
    let (l1, r1) = run_case(&[
        SubOk(1, 11_990_000),
        EncOk(1, WIN_END),
        DecDrop(1, WIN_END + 5_000),
        SubOk(2, 11_995_000),
        EncOk(2, WIN_END + 1),
        SubOk(3, WIN_END),
        EncOk(3, WIN_END + 40_000),
        DecDrop(3, WIN_END + 45_000),
    ]);
    assert_eq!((l1.enc_in, l1.enc_late, l1.enc_ok), (1, 2, 3));
    assert_legacy_zero(&r1);
    assert_eq!(l1.enc_ok - r1.encoded_frames, 3);
    assert_eq!(check_gate(&l1), Err(GateErr::NonZeroEnc(3)));
    let (l2, r2) = run_case(&[SubOk(1, 11_998_000), EncOk(1, WIN_END + 15_000)]);
    assert_legacy_zero(&r2);
    assert_eq!((l2.enc_in, l2.enc_late), (0, 1));
    assert_eq!(check_gate(&l2), Err(GateErr::NonZeroEnc(1)));
}

#[test]
fn p0_3_unfinished_in_flight_frames_cannot_be_treated_as_zero() {
    let (lu, rep) = run_case(&[Ev::SubOk(1, 11_990_000), Ev::SubOk(2, 11_996_000)]);
    assert_eq!((lu.sub_ok, lu.enc_ok, lu.in_flight), (2, 0, 2));
    assert_legacy_zero(&rep);
    assert_eq!(check_gate(&lu), Err(GateErr::InFlight(2)));
}

#[test]
fn p0_3_duplicate_or_missing_frame_ids_are_rejected() {
    use Ev::{DecDrop, DecOk, EncErr, EncOk, SubErr, SubOk};
    use LedgerErr as E;
    let bad = |t: &[Ev], e: E| assert_eq!(reduce(t, WIN_END), Err(e));
    bad(&[SubOk(0, 1)], E::BadId(0));
    bad(&[SubOk(1, WIN_END + 1)], E::SubAfterWin(1));
    bad(&[SubOk(1, 1), SubOk(1, 2)], E::DupSub(1));
    bad(&[SubOk(1, 1), SubErr(1, 2)], E::DupSub(1));
    bad(&[SubOk(1, 1), EncOk(1, 2), EncOk(1, 3)], E::DupEnc(1));
    bad(&[SubOk(1, 1), EncOk(1, 2), EncErr(1, 3)], E::DupEnc(1));
    let d = [SubOk(1, 1), EncOk(1, 2), DecOk(1, 3), DecDrop(1, 4)];
    bad(&d, E::DupDec(1));
    bad(&[EncOk(9, 2)], E::NoSub(9));
    bad(&[SubErr(1, 1), EncOk(1, 2)], E::AfterSubErr(1));
    bad(&[SubOk(1, 1), DecOk(1, 3)], E::NoEncOk(1));
    bad(&[SubOk(1, 1), EncErr(1, 2), DecOk(1, 3)], E::NoEncOk(1));
    bad(&[SubOk(1, 1), SubOk(3, 2)], E::GapId(2));
    bad(&[SubOk(2, 1)], E::GapId(1));
    bad(&[SubOk(1, 2), EncOk(1, 1)], E::TimeBack(1));
    bad(&[SubOk(1, 1), EncOk(1, 3), DecOk(1, 2)], E::TimeBack(1));
}

#[test]
fn p0_3_blank_and_all_success_controls_match_and_gate_accurately() {
    let (empty, r0) = run_case(&[]);
    assert_eq!(empty, Ledger::default());
    assert_eq!(r0.id, "S1-static-idle");
    assert_eq!(r0.capture.captured_frames, 0);
    assert_eq!(r0.pacing.presented_frames, 0);
    assert_legacy_zero(&r0);
    assert_eq!(check_gate(&empty), Ok(()));
    let (full, r36) = run_case(&ok_frames(36));
    assert_eq!((full.sub, full.enc_in, full.enc_late), (36, 36, 0));
    assert_eq!((full.enc_ok, full.dec_ok, full.in_flight), (36, 36, 0));
    assert_eq!(r36.encoded_frames, full.enc_ok);
    assert!((r36.encoded_fps - 3.0).abs() < 1e-12);
    assert_eq!(check_gate(&full), Err(GateErr::NonZeroEnc(36)));
}

#[test]
fn p0_3_conservation_gate_rejects_tampered_counts_and_dropped_events() {
    use GateErr as G;
    let base = ok_frames(3);
    let ok = reduce(&base, WIN_END).unwrap();
    let (mut b_sub, mut b_enc, mut b_win, mut b_dec) = (ok, ok, ok, ok);
    (b_sub.sub, b_enc.enc_ok, b_enc.enc_in, b_enc.dec_ok) = (4, 2, 2, 2);
    (b_win.enc_in, b_dec.dec_ok) = (2, 4);
    assert_eq!(check_gate(&b_sub), Err(G::NotConserved("submit")));
    assert_eq!(check_gate(&b_enc), Err(G::NotConserved("encode")));
    assert_eq!(check_gate(&b_win), Err(G::NotConserved("window")));
    assert_eq!(check_gate(&b_dec), Err(G::NotConserved("decode")));
    let mut drop_enc = base.clone();
    drop_enc.retain(|e| !matches!(e, Ev::EncOk(2, _)));
    assert_eq!(reduce(&drop_enc, WIN_END), Err(LedgerErr::NoEncOk(2)));
    let mut drop_both = base;
    drop_both.retain(|e| !matches!(e, Ev::EncOk(2, _) | Ev::DecOk(2, _)));
    let partial = reduce(&drop_both, WIN_END).unwrap();
    assert_eq!(partial.in_flight, 1);
    assert_eq!(check_gate(&partial), Err(GateErr::InFlight(1)));
}
