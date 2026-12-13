//! P0-4 离线已知答案反例：对照 `compute_pacing_metrics` 旧口径与 120 Hz 虚拟时间帧账本。
//! 纯 Rust 虚拟时间，不触碰屏幕、鼠标、权限、网络、睡眠、真实视频或 `unsafe`。

use std::collections::BTreeMap;

use crate::bench::stats::{compute_pacing_metrics, PacingMetrics};

const W0: u64 = 1_000_000;
const W1: u64 = 2_000_000;
const LAT: u64 = 6_000;

fn src_us(i: u64) -> u64 {
    W0 + i * 1_000_000 / 120
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Loss {
    Sck,
    Slot,
    Pres,
    Unk,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ev {
    Src(u64, u64),
    Loss(u64, Loss, u64),
    Fly(u64),
    Rx(Option<u64>, u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GateErr {
    Conserve,
    Anom(u64),
    Fly(u64),
    Loss(u64),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Ledger {
    src: u64,
    pres: u64,
    fly: [u64; 3],    // [lead, trail, late_after_win]
    loss: [u64; 4],   // [Sck, Slot, Pres, Unk]
    raw_ow: [u64; 4], // [Sck, Slot, Pres, Unk]
    dup: [u64; 2],    // [src, rx]
    unk: [u64; 2],    // [rx, loss]
    bad: [u64; 3],    // [src, rx, loss]
    gaps: [u64; 2],   // [probe, rx_seq]
    reordered: u64,
    restored: Vec<(u64, u64)>,
}

impl Ledger {
    fn verify(&self) -> Result<(), GateErr> {
        let sum = |a: &[u64]| a.iter().sum::<u64>();
        let (lost, t, n) = (sum(&self.loss), self.fly[1], self.restored.len() as u64);
        if self.src == 0 || self.src != self.pres + t + lost || self.pres != n || self.fly[2] > t {
            return Err(GateErr::Conserve);
        }
        let anom = sum(&self.dup) + sum(&self.unk) + sum(&self.bad) + self.gaps[0];
        match (anom, self.fly[1], lost) {
            (n, _, _) if n > 0 => Err(GateErr::Anom(n)),
            (_, n, _) if n > 0 => Err(GateErr::Fly(n)),
            (_, _, n) if n > 0 => Err(GateErr::Loss(n)),
            _ if self.gaps[1] != 0
                || self
                    .restored
                    .windows(2)
                    .any(|w| w[0].0 >= w[1].0 || w[0].1 >= w[1].1) =>
            {
                Err(GateErr::Anom(1))
            }
            _ => Ok(()),
        }
    }
}

fn pacing_of(pairs: &[(u64, u64)]) -> PacingMetrics {
    let ts: Vec<u64> = pairs.iter().map(|&(t, _)| t).collect();
    let ids: Vec<Option<u16>> = pairs.iter().map(|&(_, s)| u16::try_from(s).ok()).collect();
    compute_pacing_metrics(&ts, &ids, 120, 1.0)
}

fn s3_ok(m: &PacingMetrics) -> bool {
    m.avg_fps >= 115.0
        && m.low_1pct_fps >= 95.0
        && m.ifi_jitter_ms <= 3.0
        && m.hitch_ms_per_s <= 15.0
        && m.cadence_lock_pct >= 95.0
}

fn reconcile(events: &[Ev]) -> Ledger {
    let mut fm: BTreeMap<u64, (u64, Option<Loss>, bool, Vec<u64>)> = BTreeMap::new();
    let (mut l, mut max_rx) = (Ledger::default(), 0u64);
    for &ev in events {
        if let Ev::Src(s, t) = ev {
            if s == 0 || t == 0 {
                l.bad[0] += 1;
            } else if let Some(prev_t) = fm.get(&s).map(|r| r.0) {
                (l.dup[0], l.bad[0]) = (l.dup[0] + 1, l.bad[0] + u64::from(prev_t != t));
            } else {
                fm.insert(s, (t, None, false, Vec::new()));
            }
        }
    }
    for &ev in events {
        match ev {
            Ev::Src(..) => {}
            Ev::Loss(seq, st, t) => {
                l.raw_ow[st as usize] += 1;
                match fm.get_mut(&seq) {
                    None => l.unk[1] += 1,
                    Some(r) if t == 0 || t < r.0 => l.bad[2] += 1,
                    Some(r) => r.1 = Some(r.1.map_or(st, |o| o.min(st))),
                }
            }
            Ev::Fly(s) => match fm.get_mut(&s) {
                Some(r) if r.2 => l.bad[1] += 1,
                Some(r) => r.2 = true,
                None => l.unk[1] += 1,
            },
            Ev::Rx(_, 0) => l.bad[1] += 1,
            Ev::Rx(seq, t) => {
                l.reordered += u64::from(t < max_rx);
                max_rx = max_rx.max(t);
                match seq.map(|s| fm.get_mut(&s)) {
                    None => l.bad[1] += 1,
                    Some(None) => l.unk[0] += 1,
                    Some(Some(r)) if t < r.0 => l.bad[1] += 1,
                    Some(Some(r)) => r.3.push(t),
                }
            }
        }
    }
    let mut prev: Option<u64> = None;
    for (seq, (src_t, loss, fly, mut rxs)) in fm {
        rxs.sort_unstable();
        let dup_rx = rxs.len().saturating_sub(1) as u64;
        // 窗前提交的帧也可能在窗内呈现。先查结案冲突，再按源时刻分组。
        if fly && (loss.is_some() || rxs.first().is_some_and(|t| *t < W1)) {
            l.bad[1] += 1;
        }
        if !(W0..W1).contains(&src_t) {
            if loss.is_some() {
                l.bad[1] += rxs.len() as u64;
            } else if let Some(&f) = rxs.first() {
                l.fly[0] += u64::from(src_t < W0 && (W0..W1).contains(&f));
                l.dup[1] += dup_rx;
            }
            continue;
        }
        l.gaps[0] += prev.replace(seq).map_or(0, |p| seq.saturating_sub(p + 1));
        l.src += 1;
        match (loss, rxs.first().copied(), fly) {
            (Some(st), _, _) => {
                l.bad[1] += rxs.len() as u64;
                l.loss[st as usize] += 1;
            }
            (None, Some(f), _) if f < W1 => {
                (l.dup[1], l.pres) = (l.dup[1] + dup_rx, l.pres + 1);
                l.restored.push((f, seq));
            }
            (None, Some(_), _) => {
                l.dup[1] += dup_rx;
                l.fly[1] += 1;
                l.fly[2] += 1;
            }
            (None, None, true) => l.fly[1] += 1,
            (None, None, false) => l.loss[Loss::Unk as usize] += 1,
        }
    }
    l.restored.sort_unstable();
    for w in l.restored.windows(2) {
        l.gaps[1] += w[1].1.saturating_sub(w[0].1 + 1);
    }
    l
}

fn clean_120hz(base: u64) -> Vec<Ev> {
    let mut v = Vec::with_capacity(240);
    for i in 0..120u64 {
        let (s, t) = (base + i, src_us(i));
        v.extend([Ev::Src(s, t), Ev::Rx(Some(s), t + LAT)]);
    }
    v
}

#[test]
fn p0_4_pacing_denominators_and_seq_blindspots() {
    let pm = |t: &[u64], id: &[Option<u16>], d| compute_pacing_metrics(t, id, 120, d);
    let near = |a: f64, b: f64, e: f64| (a - b).abs() < e;
    let p120: Vec<u64> = (0..120).map(|i| src_us(i) + LAT).collect();
    let i100: Vec<Option<u16>> = (1..=100u16).map(Some).collect();
    let af = |d| pm(&p120[..100], &i100, d).avg_fps;
    assert!(near(af(1.0), 100.0, 1e-6) && af(0.0) > 121.0 && near(af(1.25), 80.0, 1e-6));
    let mut p100 = p120[..100].to_vec();
    p100[50..].iter_mut().for_each(|t| *t += 16_667);
    let hf = |d| pm(&p100, &i100, d).hitch_ms_per_s;
    assert!(near(hf(1.0), 12.5, 0.05) && hf(0.0) > 14.5 && near(hf(1.25), 10.0, 0.05));
    let mk = |f: fn(u64) -> Option<u16>| (0..120u64).map(f).collect::<Vec<_>>();
    let md = pm(&p120, &mk(|i| Some((i / 2 + 1) as u16)), 1.0);
    let mg = pm(&p120, &mk(|i| Some((i * 2 + 1) as u16)), 1.0);
    let mn = pm(&p120, &[None; 120], 1.0);
    let sp = mk(|i| (i & 1 == 0).then_some((i * 2 + 1) as u16));
    let ms = pm(&p120, &sp, 1.0);
    for m in [&md, &mg, &mn, &ms] {
        assert!(near(m.avg_fps, 120.0, 1e-6) && m.low_1pct_fps >= 119.9);
        assert!(m.ifi_jitter_ms < 0.01 && m.hitch_ms_per_s.abs() < 1e-12);
    }
    assert!(md.cadence_lock_pct < 55.0 && mg.cadence_lock_pct.abs() < 1e-12);
    assert!(mn.cadence_lock_pct > 99.9 && ms.cadence_lock_pct > 99.9 && s3_ok(&ms));
}

#[test]
fn p0_4_earliest_loss_and_non_additive_overwrites() {
    use Loss as L;
    let mut evs = clean_120hz(1);
    evs.retain(|e| !matches!(e, Ev::Rx(Some(s), _) if (10..=14).contains(s)));
    for (s, xs) in [
        (10, &[L::Sck, L::Sck][..]),
        (11, &[L::Pres, L::Slot, L::Sck]),
        (12, &[L::Pres, L::Slot, L::Slot]),
        (13, &[L::Pres, L::Pres]),
    ] {
        evs.extend(xs.iter().map(|&st| Ev::Loss(s, st, src_us(s - 1) + 2_000)));
    }
    let l = reconcile(&evs);
    assert!(l.gaps[1] + l.raw_ow[..3].iter().sum::<u64>() > l.loss.iter().sum::<u64>());
    assert_eq!((l.src, l.pres, l.gaps[1]), (120, 115, 5));
    assert_eq!((l.loss, l.raw_ow), ([2, 1, 1, 1], [3, 3, 4, 0]));
    assert_eq!(l.verify(), Err(GateErr::Loss(5)));
}

#[test]
fn p0_4_out_of_order_callbacks_restore_presented_timeline() {
    let mut evs: Vec<Ev> = (0..120u64).map(|i| Ev::Src(i + 1, src_us(i))).collect();
    let mut rxs: Vec<(u64, u64)> = (0..120u64).map(|i| (src_us(i) + LAT, i + 1)).collect();
    for i in [10usize, 40, 80] {
        rxs.swap(i, i + 1);
    }
    let raw = pacing_of(&rxs);
    assert!(!s3_ok(&raw) && raw.low_1pct_fps < 70.0 && raw.ifi_jitter_ms > 8.0);
    evs.extend(rxs.into_iter().map(|(t, s)| Ev::Rx(Some(s), t)));
    let l = reconcile(&evs);
    assert_eq!((l.verify(), l.pres, l.reordered), (Ok(()), 120, 3));
    let fixed = pacing_of(&l.restored);
    assert!(s3_ok(&fixed) && fixed.ifi_jitter_ms < 0.01 && fixed.hitch_ms_per_s.abs() < 1e-12);
}

#[test]
fn p0_4_inflight_and_unknown_duplicate_reports_separated() {
    let mut evs = clean_120hz(10);
    evs.retain(|e| !matches!(e, Ev::Rx(Some(128 | 129), _)));
    evs.extend([
        Ev::Src(9, W0 - 8_333),
        Ev::Rx(Some(9), W0 + 1_500),
        Ev::Rx(Some(128), W1 + 1_000),
        Ev::Fly(129),
        Ev::Src(20, src_us(10)),
        Ev::Rx(Some(25), src_us(15) + LAT + 100),
        Ev::Rx(Some(999), 1_500_000),
        Ev::Loss(998, Loss::Sck, 1_500_000),
    ]);
    let l = reconcile(&evs);
    assert_eq!((l.src, l.pres, l.fly, l.dup), (120, 118, [1, 2, 1], [1, 1]));
    assert_eq!((l.unk, l.verify()), ([1, 1], Err(GateErr::Anom(4))));
}

#[test]
fn p0_4_corrupt_obs_and_lost_probe_never_become_success() {
    let mut evs = clean_120hz(1);
    evs.retain(|e| !matches!(e, Ev::Src(10, _) | Ev::Rx(Some(20 | 30 | 40 | 60), _)));
    evs.extend([
        Ev::Src(0, W0),
        Ev::Rx(None, src_us(19) + LAT),
        Ev::Rx(Some(30), 0),
        Ev::Rx(Some(40), src_us(39) - 100),
        Ev::Loss(50, Loss::Sck, src_us(49) + 1_000),
        Ev::Loss(60, Loss::Slot, src_us(59) - 10),
    ]);
    let l = reconcile(&evs);
    assert_eq!((l.src, l.pres, l.gaps[0], l.unk), (119, 114, 1, [1, 0]));
    assert_eq!((l.loss, l.bad), ([1, 0, 0, 4], [1, 4, 1]));
    assert_eq!(l.verify(), Err(GateErr::Anom(8)));
}

#[test]
fn p0_4_clean_120hz_control_and_verifier_self_check() {
    use GateErr as G;
    let base = clean_120hz(1);
    let mut ok = reconcile(&base);
    assert_eq!((ok.verify(), ok.src, ok.pres), (Ok(()), 120, 120));
    assert!(s3_ok(&pacing_of(&ok.restored)));
    let run = |f: fn(&Ev) -> bool| {
        let mut v = base.clone();
        v.retain(f);
        reconcile(&v)
    };
    let ver = |f: fn(&Ev) -> bool| run(f).verify();
    assert_eq!(ver(|e| !matches!(e, Ev::Rx(Some(60), _))), Err(G::Loss(1)));
    assert_eq!(ver(|e| !matches!(e, Ev::Src(60, _))), Err(G::Anom(2)));
    let bad_p = run(|e| !matches!(e, Ev::Rx(Some(50 | 51 | 90 | 91), _)));
    assert!(!s3_ok(&pacing_of(&bad_p.restored)));
    let (mut b1, mut b2, mut b3, mut b4) = (ok.clone(), ok.clone(), ok.clone(), ok.clone());
    (b1.src, b2.pres, b3.loss[0], b4.fly[2]) = (121, 119, 1, 1);
    let bads = [b1, b2, b3, b4];
    assert!(bads.iter().all(|b| b.verify() == Err(G::Conserve)));
    (ok.pres, ok.fly[1]) = (119, 1);
    ok.restored.pop();
    assert_eq!(ok.verify(), Err(G::Fly(1)));
}

#[test]
fn p0_4_reject_empty_contradictory_or_reversed_ledger() {
    let mut swapped = clean_120hz(1);
    for event in &mut swapped {
        if let Ev::Rx(Some(s), t) = event {
            *t = src_us(*s - 1) + 8_333;
            if matches!(*s, 10 | 11) {
                *s = 21 - *s;
            }
        }
    }
    let reversed = reconcile(&swapped);
    assert!(s3_ok(&pacing_of(&reversed.restored)));
    let mut both = clean_120hz(1);
    both.push(Ev::Fly(5));
    let mut gap = reconcile(&clean_120hz(1));
    gap.gaps[1] = 1;
    assert_eq!(
        [reconcile(&[]), reconcile(&both), reversed, gap].map(|l| l.verify().is_ok()),
        [false; 4]
    );
}

#[test]
fn p0_4_reject_contradictory_inflight_before_source_window() {
    let mut v = clean_120hz(10);
    v.extend([Ev::Src(9, W0 - 8_333), Ev::Rx(Some(9), W0 + 1_500)]);
    let lead = reconcile(&v);
    assert_eq!((lead.fly, lead.verify()), ([1, 0, 0], Ok(())));
    v.push(Ev::Fly(9));
    assert_eq!(reconcile(&v).verify(), Err(GateErr::Anom(1)));
}
