//! 基准探针窗遥测数据结构、UDP 接收守卫、编码与全链路守恒账本及 S1 Y 平面诊断比对。

use std::collections::HashMap;
use std::net::{SocketAddr, UdpSocket};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Deserialize;

use super::TargetKeyEvent;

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

    pub(super) fn record_enc_ok(&mut self, in_window: bool, elapsed_ms: u64) {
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

pub(super) struct BenchTargetGuard {
    child: Child,
}

impl BenchTargetGuard {
    pub(super) fn spawn(
        bin: &Path,
        mode: &str,
        fps: u32,
        udp_addr: SocketAddr,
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

pub(super) struct UdpRxGuard {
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

/// 绑定本地回环 UDP 套接字并启动探针窗遥测接收线程。
pub(super) fn spawn_target_udp_rx(
) -> Result<(SocketAddr, Arc<Mutex<TargetTelemetry>>, UdpRxGuard), String> {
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

    let udp_guard = UdpRxGuard {
        stop: stop_udp,
        handle: Some(udp_thread),
    };
    Ok((udp_addr, telemetry, udp_guard))
}
