//! P0-5 离线已知答案反例：对照 `compute_s6_wakeup_breakdown` 旧选择口径与唯一唤醒/输入/光学帧号严格判定。
//! 纯 Rust 虚拟时间，不触碰屏幕、鼠标、权限、网络、睡眠、真实视频或 `unsafe`。

use std::collections::BTreeSet;

use rc_render_macos::barcode::BarcodePayload;

use super::super::{
    report_helpers::compute_s6_wakeup_breakdown, PendingPresentMeta, PresentedObservation,
};

const IDLE_MIN: u64 = 2_500_000;
const D12: [u64; 12] = [8_333; 12];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Att(u64, u64, [u64; 2], u64); // (wid, iid, [last_vis, cap_idle], emit)

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Obs(u64, [Option<u64>; 2], Option<u16>, [u64; 7]); // (id, [wid, iid], fid, [recv..pres])

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Fail {
    AmbiguousPresent,
    BadStage,
    Reuse,
    NoBc,
    FirstLost,
    NoId,
    Cross,
    NoMatch,
    Idle(u64),
    FirstSlow(u64),
    NoRamp,
    RampSlow(u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GateErr {
    Samples(usize, usize),
    Attempt(u64, Fail),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Rep(u64, [Option<u64>; 4], Option<[u64; 7]>, Option<Fail>); // (wid, [first,vis,ramp,span], st, fail)

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Summary {
    expected: usize,
    reps: Vec<Rep>,
    hits: [usize; 3],        // [first_hits, ramp_hits, passed]
    worst: [Option<u64>; 2], // [worst_first, worst_ramp]
    reordered: usize,
    contaminated: Option<u64>,
}

impl Summary {
    fn gate(&self) -> Result<(), GateErr> {
        if self.expected == 0 || self.reps.len() != self.expected {
            return Err(GateErr::Samples(self.reps.len(), self.expected));
        }
        if let Some(w) = self.contaminated {
            return Err(GateErr::Attempt(w, Fail::Cross));
        }
        let bad = self.reps.iter().find_map(|r| r.3.map(|f| (r.0, f)));
        bad.map_or(Ok(()), |(w, f)| Err(GateErr::Attempt(w, f)))
    }
}

fn legacy(obs: &[Obs], emits: &[u64]) -> (Vec<u64>, Vec<u64>, Option<String>) {
    let to_p = |o: &Obs| PresentedObservation {
        presented_us: o.3[6],
        meta: PendingPresentMeta {
            barcode: o.2.map(|frame_id| BarcodePayload {
                frame_id,
                event_seq: o.1[1].unwrap_or(0) as u16,
                cursor_x: 640,
                cursor_y: 360,
            }),
            event_recv_us: (o.3[0] > 0).then_some(o.3[0]),
            src_presented_us: (o.3[2] > 0).then_some(o.3[2]),
            sck_cb_us: o.3[3],
            encode_done_us: o.3[4],
            decode_done_us: o.3[5],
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
    let raw: Vec<_> = obs.iter().map(to_p).collect();
    compute_s6_wakeup_breakdown(&raw, emits, 120)
}

fn eval_one(a: &Att, sorted: &[Obs], uo: &mut BTreeSet<u64>, uf: &mut BTreeSet<u16>) -> Rep {
    use Fail as F;
    let last_observed = sorted
        .iter()
        .rev()
        .find(|o| o.3[6] < a.3)
        .map_or(0, |o| o.3[6]);
    let origin = a.2[0].max(a.2[1]).max(last_observed);
    let idle = a.3.saturating_sub(origin);
    if a.3 < origin || idle < IDLE_MIN {
        return Rep(a.0, [None; 4], None, Some(F::Idle(idle)));
    }
    let stages = |ts: [u64; 7]| {
        let (mut prev, mut out) = (a.3, [0u64; 7]);
        for (s, cur) in out.iter_mut().zip(ts) {
            *s = cur.checked_sub(prev).filter(|_| prev > 0 && cur > 0)?;
            prev = cur;
        }
        Some(out)
    };
    let (win, mut fail, mut vis, mut hit) =
        (a.3..=a.3.saturating_add(1_000_000), F::NoMatch, None, None);
    // 同一上屏时刻无法证明先后，不能用排序时的帧号或回调顺序消解冲突。
    if sorted.windows(2).any(|pair| {
        let t = pair[0].3[6];
        win.contains(&t) && pair[1].3[6] == t
    }) {
        return Rep(a.0, [None; 4], None, Some(F::AmbiguousPresent));
    }
    for o in sorted.iter().filter(|o| win.contains(&o.3[6])) {
        match (o.1, o.2.filter(|&f| f > 0)) {
            ([None, _] | [_, None], _) => fail = fail.min(F::NoId),
            ([Some(w), _], _) if w != a.0 => fail = fail.min(F::Cross),
            // 首个候选前的记录也要验码，后续输入不能掩盖缺码或重用。
            (_, None) => fail = fail.min(F::NoBc),
            (_, Some(id)) if uf.contains(&id) || uo.contains(&o.0) => fail = fail.min(F::Reuse),
            ([Some(_), Some(i)], Some(id)) => {
                vis.get_or_insert(o.3[6] - a.3);
                if i != a.1 {
                    fail = fail.min(F::FirstLost);
                    continue;
                }
                if let Some(st) = stages(o.3) {
                    if matches!(fail, F::NoMatch | F::Cross) {
                        hit = Some((o, id, st));
                    }
                    break;
                }
                fail = fail.min(F::BadStage);
            }
        }
    }
    let Some((first, fid0, st)) = hit else {
        return Rep(a.0, [None, vis, None, None], None, Some(fail));
    };
    let f_us = first.3[6] - a.3;
    uo.insert(first.0);
    uf.insert(fid0);
    let mut seq = vec![first.3[6]];
    // 从首个上屏开始取连续样本，缺失或无效的中间记录不能拼接成一个完整窗口。
    for o in sorted
        .iter()
        .filter(|o| win.contains(&o.3[6]) && o.3[6] > first.3[6])
    {
        if o.1[0].is_some_and(|w| w != a.0) {
            continue;
        }
        let (p, last) = (o.3[6], seq[seq.len() - 1]);
        let ok = o.1[0] == Some(a.0) && o.1[1].is_some() && p > last;
        let mono = ok && stages(o.3).is_some();
        let fid =
            o.2.filter(|&id| mono && id > 0 && !uo.contains(&o.0) && !uf.contains(&id));
        if let Some(f) = fid {
            uo.insert(o.0);
            uf.insert(f);
            seq.push(p);
        } else {
            break;
        }
    }
    let ok_w = |w: &&[u64]| w[12] > w[0] && u128::from(w[12] - w[0]) * 108 <= 12_000_000;
    let (ramp, span) = seq
        .windows(13)
        .find(ok_w)
        .map_or((None, None), |w| (Some(w[12] - a.3), Some(w[12] - w[0])));
    let res = match (f_us <= 30_000, ramp) {
        (false, _) => Some(F::FirstSlow(f_us)),
        (true, None) => Some(F::NoRamp),
        (true, Some(m)) if m > 200_000 => Some(F::RampSlow(m)),
        _ => None,
    };
    Rep(a.0, [Some(f_us), vis, ramp, span], Some(st), res)
}

fn eval_round(atts: &[Att], raw: &[Obs], expected: usize) -> Summary {
    let (mut s, mut max_p) = (Summary::default(), 0u64);
    s.expected = expected;
    for o in raw {
        s.reordered += usize::from(o.3[6] < max_p);
        max_p = max_p.max(o.3[6]);
    }
    let mut sorted = raw.to_vec();
    sorted.sort_by_key(|o| (o.3[6], o.2.unwrap_or(u16::MAX), o.0));
    let (mut uo, mut uf) = (BTreeSet::new(), BTreeSet::new());
    for a in atts {
        // 保留本轮可匹配样本的诊断值，但整轮混入其他唤醒的残帧时不放行。
        if sorted.iter().any(|o| {
            (a.3..=a.3.saturating_add(1_000_000)).contains(&o.3[6])
                && o.1[0].is_some_and(|w| w != a.0)
        }) {
            s.contaminated.get_or_insert(a.0);
        }
        let r = eval_one(a, &sorted, &mut uo, &mut uf);
        s.hits[0] += usize::from(r.1[0].is_some_and(|v| v <= 30_000));
        s.hits[1] += usize::from(r.1[2].is_some_and(|v| v <= 200_000));
        s.hits[2] += usize::from(r.3.is_none());
        for (slot, val) in s.worst.iter_mut().zip([r.1[0], r.1[2]]) {
            *slot = (*slot).max(val);
        }
        s.reps.push(r);
    }
    s
}

fn att(w: u64, emit: u64, idle: u64) -> Att {
    Att(w, w * 1_000 + 1, [emit - idle; 2], emit)
}

fn obs(id: u64, ids: [u64; 3], emit: u64, pres: u64) -> Obs {
    let (d, mut ts) = (pres.saturating_sub(emit) / 7, [pres; 7]);
    for (i, s) in ts[..6].iter_mut().enumerate() {
        *s = emit + d * (i as u64 + 1);
    }
    let nz = |v: u64| (v > 0).then_some(v);
    let fid = u16::try_from(ids[2]).ok().filter(|&f| f > 0);
    Obs(id, [nz(ids[0]), nz(ids[1])], fid, ts)
}

fn burst(a: &Att, id0: u64, fid0: u16, lat: u64, dts: &[u64]) -> Vec<Obs> {
    let mut t = a.3 + lat;
    let mut v = vec![obs(id0, [a.0, a.1, u64::from(fid0)], a.3, t)];
    for (i, &dt) in dts.iter().enumerate() {
        let k = (i + 1) as u64;
        t += dt;
        v.push(obs(id0 + k, [a.0, a.1 + k, u64::from(fid0) + k], a.3, t));
    }
    v
}

fn one(a: Att, o: &[Obs]) -> Rep {
    eval_round(&[a], o, 1).reps.remove(0)
}

#[test]
fn p0_5_legacy_no_id_and_first_input_loss() {
    use Fail as F;
    let a = att(1, 3_000_000, IDLE_MIN);
    let mut no_id = burst(&a, 1, 100, 16_000, &D12);
    no_id.iter_mut().for_each(|o| o.1 = [None, None]);
    assert_eq!(legacy(&no_id, &[a.3]).0, vec![16_000]);
    let r0 = one(a, &no_id);
    assert!(r0.1[0].is_none() && r0.3 == Some(F::NoId) && one(a, &[]).3 == Some(F::NoMatch));
    let mut lost = burst(&a, 20, 120, 14_000, &[8_333; 13]);
    lost.remove(0);
    let l = legacy(&lost, &[a.3]);
    assert!(l.0 == [22_333] && l.1 == [47_332]);
    let s1 = eval_round(&[a], &lost, 1);
    assert_eq!((s1.reps[0].1[0], s1.reps[0].1[1]), (None, Some(22_333)));
    assert_eq!(s1.gate(), Err(GateErr::Attempt(1, F::FirstLost)));
}

#[test]
fn p0_5_out_of_order_and_previous_round_residue() {
    let a1 = att(1, 3_000_000, IDLE_MIN);
    let b = burst(&a1, 1, 200, 15_000, &D12);
    let mut ooo = vec![b[1], b[2], b[3], b[4], b[0], b[5], b[7], b[6]];
    ooo.extend_from_slice(&b[8..]);
    let (lf, lr, _) = legacy(&ooo, &[a1.3]);
    assert_eq!((lf, lr), (vec![23_333], vec![48_332]));
    let so = eval_round(&[a1], &ooo, 1);
    let r = &so.reps[0];
    assert_eq!((so.gate(), so.reordered), (Ok(()), 2));
    assert_eq!((r.1[0], r.1[2]), (Some(15_000), Some(114_996)));
    let (a2, a3) = (att(2, 7_000_000, IDLE_MIN), att(3, 11_000_000, IDLE_MIN));
    let mut res = vec![obs(50, [1, 1_099, 250], a2.3, a2.3 + 6_000)];
    res.extend(burst(&a2, 60, 260, 19_000, &D12));
    res.push(obs(90, [2, 2_099, 290], a3.3, a3.3 + 7_000));
    assert_eq!(legacy(&res, &[a2.3, a3.3]).0, vec![6_000, 7_000]);
    let sr = eval_round(&[a2, a3], &res, 2);
    assert_eq!((sr.reps[0].1[0], sr.reps[0].3), (Some(19_000), None));
    assert_eq!(sr.reps[1].3, Some(Fail::Cross));
    assert_eq!(sr.gate(), Err(GateErr::Attempt(2, Fail::Cross)));
}

#[test]
fn p0_5_missing_barcode_and_reuse_rejected() {
    use Fail as F;
    let a1 = att(1, 3_000_000, IDLE_MIN);
    let mut no_bc = burst(&a1, 1, 300, 15_000, &D12);
    no_bc.iter_mut().for_each(|o| o.2 = None);
    assert!(legacy(&no_bc, &[a1.3]).0 == [15_000] && one(a1, &no_bc).3 == Some(F::NoBc));
    let a2 = att(2, 3_002_000, IDLE_MIN);
    let mut sh = burst(&a1, 100, 350, 15_000, &D12);
    assert_eq!(legacy(&sh, &[a1.3, a2.3]).0, vec![15_000, 13_000]);
    sh.push(obs(199, [a2.0, a2.1, 350], a2.3, a2.3 + 18_000));
    let sr = eval_round(&[a1, a2], &sh, 2);
    assert_eq!((sr.reps[0].3, sr.reps[1].3), (None, Some(F::Reuse)));
    let mut dup = burst(&a1, 200, 400, 15_000, &[5_000; 12]);
    dup.iter_mut().for_each(|o| o.2 = Some(400));
    assert!(legacy(&dup, &[a1.3]).1 == [30_000] && one(a1, &dup).3 == Some(F::NoRamp));
}

#[test]
fn p0_5_idle_2500ms_first_30ms_and_ramp_200ms_boundaries() {
    use Fail as F;
    let a = |id, idle| att(id, 5_000_000, idle);
    let f = |x: Att, l: u64, d: &[u64]| one(x, &burst(&x, 1, 500, l, d)).3;
    let mut a1 = a(1, 3_000_000);
    a1.2[1] = a1.3 - (IDLE_MIN - 1);
    let o1 = burst(&a1, 1, 500, 15_000, &D12);
    assert!(legacy(&o1, &[a1.3]).0 == [15_000] && one(a1, &o1).3 == Some(F::Idle(2_499_999)));
    assert_eq!(f(a(2, 1_357_000), 15_000, &D12), Some(F::Idle(1_357_000)));
    assert_eq!(f(a(3, IDLE_MIN), 30_000, &D12), None);
    assert_eq!(f(a(4, IDLE_MIN), 30_001, &D12), Some(F::FirstSlow(30_001)));
    let mut dts = [8_333; 13];
    dts[0] = 75_000;
    dts[9..].fill(8_334);
    let a5 = a(5, IDLE_MIN);
    let r5 = one(a5, &burst(&a5, 1, 500, 25_000, &dts));
    assert_eq!((r5.3, r5.1[2]), (None, Some(200_000)));
    dts[0] = 75_001;
    assert_eq!(f(a(6, IDLE_MIN), 25_000, &dts), Some(F::RampSlow(200_001)));
}

#[test]
fn p0_5_ramp_100fps_and_burst_vs_12_interval_108fps() {
    use Fail as F;
    let a = att(1, 3_000_000, IDLE_MIN);
    let o100 = burst(&a, 1, 600, 15_000, &[10_000; 14]);
    assert!(legacy(&o100, &[a.3]).1 == [45_000] && one(a, &o100).3 == Some(F::NoRamp));
    let mut bd = [20_000; 15];
    bd[..3].fill(8_000);
    let ob = burst(&a, 30, 630, 15_000, &bd);
    assert!(legacy(&ob, &[a.3]).1 == [39_000] && one(a, &ob).3 == Some(F::NoRamp));
    let (mut ok12, mut bad12) = ([9_259; 12], [9_259; 12]);
    ok12[9..].fill(9_260);
    bad12[8..].fill(9_260);
    let r108 = one(a, &burst(&a, 60, 660, 15_000, &ok12));
    assert!(r108.3.is_none() && r108.1[2] == Some(126_111) && r108.1[3] == Some(111_111));
    assert!(12_000_000.0 / (r108.1[3].unwrap() as f64) >= 108.0);
    assert!(one(a, &burst(&a, 80, 680, 15_000, &bad12)).3 == Some(F::NoRamp));
    let mut sl = [8_333; 14];
    sl[..2].fill(25_000);
    let mut osl = burst(&a, 100, 700, 15_000, &sl);
    assert_eq!(one(a, &osl).1[2], Some(164_996));
    osl[6].2 = None;
    assert_eq!(one(a, &osl).3, Some(F::NoRamp));
}

#[test]
fn p0_5_clean_six_control_worst_and_dropped_event_self_check() {
    use {Fail as F, GateErr as G};
    let lats = [14_000, 18_000, 22_000, 26_000, 16_000, 20_000];
    let (mut atts, mut all) = (Vec::with_capacity(6), Vec::new());
    for (i, &lat) in lats.iter().enumerate() {
        let (id, k) = ((i + 1) as u64, i as u64);
        let a = att(id, 3_000_000 + k * 4_000_000, IDLE_MIN + k * 100_000);
        all.extend(burst(&a, id * 100, (id as u16) * 50, lat, &D12));
        atts.push(a);
    }
    let emits: Vec<u64> = atts.iter().map(|a| a.3).collect();
    let (lf, lr, note) = legacy(&all, &emits);
    assert_eq!((lf, lr.len()), (lats.to_vec(), 6));
    assert!(note.is_some_and(|n| n.contains("n=6")));
    let ok = eval_round(&atts, &all, 6);
    assert!(ok.gate().is_ok() && ok.hits == [6, 6, 6] && ok.worst == [Some(26_000), Some(125_996)]);
    for (r, &lat) in ok.reps.iter().zip(&lats) {
        assert_eq!((r.1[0], r.1[1]), (Some(lat), Some(lat)));
        assert_eq!(r.2.map(|st| st.iter().sum::<u64>()), Some(lat));
    }
    let drop = |id: u64| {
        let mut v = all.clone();
        v.retain(|o| o.0 != id);
        eval_round(&atts, &v, 6)
    };
    assert!(eval_round(&atts[..5], &all, 6).gate() == Err(G::Samples(5, 6)));
    let (sdf, sdt) = (drop(300), drop(412));
    assert!(sdf.hits[0] == 5 && sdf.gate() == Err(G::Attempt(3, F::FirstLost)));
    assert!(sdt.hits[1] == 5 && sdt.gate() == Err(G::Attempt(4, F::NoRamp)));
    let mut bs = all;
    let t2 = bs.iter_mut().find(|o| o.0 == 200).unwrap();
    t2.3[5] = t2.3[4] - 1;
    assert!(eval_round(&atts, &bs, 6).gate() == Err(G::Attempt(2, F::BadStage)));
}

#[test]
fn p0_5_reject_polluted_idle_wrong_first_and_broken_ramp() {
    let a = att(2, 4_000_000, IDLE_MIN);
    let clean = burst(&a, 10, 200, 15_000, &[8_333; 13]);
    let pass = |v: &[Obs]| eval_round(&[a], v, 1).gate().is_ok();
    assert!(pass(&clean));
    let mut before = clean.clone();
    before.push(obs(1, [1, 1000, 101], a.3 - 120_000, a.3 - 100_000));
    let mut wrong = clean.clone();
    wrong.push(obs(2, [a.0, a.1 + 1, 102], a.3, a.3 + 10_000));
    let mut hole = clean.clone();
    hole[6].2 = None;
    let mut stale = clean.clone();
    stale[6].3[3] = a.3 - 1;
    let mut corrupt = clean.clone();
    corrupt.insert(0, obs(3, [a.0, a.1, 0], a.3, a.3 + 5_000));
    assert_eq!(
        [before, wrong, hole, stale, corrupt].map(|v| pass(&v)),
        [false; 5]
    );
}

#[test]
fn p0_5_reject_later_input_without_barcode_before_first_match() {
    let a = att(2, 4_000_000, IDLE_MIN);
    let mut v = burst(&a, 10, 200, 15_000, &D12);
    assert!(eval_round(&[a], &v, 1).gate().is_ok());
    v.insert(0, obs(3, [a.0, a.1 + 1, 0], a.3, a.3 + 5_000));
    assert_eq!(
        eval_round(&[a], &v, 1).gate(),
        Err(GateErr::Attempt(a.0, Fail::NoBc))
    );
}

#[test]
fn p0_5_first_present_must_be_unambiguous_in_both_callback_orders() {
    let a = att(2, 4_000_000, IDLE_MIN);
    let clean = burst(&a, 10, 200, 15_000, &D12);
    let first = clean[0];
    let extra = |ids| obs(30, ids, a.3, first.3[6]);
    let conflicts = [
        extra([a.0, a.1 + 1, 0]),
        extra([a.0, 0, 250]),
        first,
        extra([a.0, a.1 + 1, 250]),
    ];
    assert!(eval_round(&[a], &clean, 1).gate().is_ok());
    let accepted = conflicts.map(|o| {
        [0, clean.len()].map(|index| {
            let mut samples = clean.clone();
            samples.insert(index, o);
            eval_round(&[a], &samples, 1).gate().is_ok()
        })
    });
    assert_eq!(accepted, [[false; 2]; 4]);
}
