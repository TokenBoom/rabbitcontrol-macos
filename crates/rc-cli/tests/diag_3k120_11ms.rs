#![cfg(all(target_os = "macos", feature = "bench-metrics"))]
#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::undocumented_unsafe_blocks)]

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rc_capture::{CaptureBackend, CapturedFrame, DisplayInfo, FrameTexture, InvalidationReason};
use rc_decode_vt::{VtDecoder, VtDecoderConfig};
use rc_encode::{Codec, Encoder, EncoderConfig, Preset};
use rc_input::{InputCapture, InputEvent, InputInjector};
use rc_net::quic::{max_media_payload, Identity, QuicEndpoint, QuicTransport, DEFAULT_MTU};
use rc_net::{NetConfig, NetEvent, NetStats, Role, Transport};
use rc_pipeline::{DiffMode, PipelineConfig};
use rc_proto::MediaHeader;
use rc_render_macos::MetalOffscreenSink;
use rc_session::proto::{ByeReason, ControlMessage, SessionParams};
use rc_session::{
    AutoApprover, ClientAuthConfig, ClientSession, ClientSessionConfig, HostAuthConfig,
    HostSession, HostSessionConfig, SessionClock, SessionState, ToolPermissions,
};
use rc_trace::{Mark, Outcome};
use rc_types::{CaptureSeq, DisplayId, Resolution, Result as RcResult, Timestamp};

mod common;

mod ufo_pool {
    #![allow(unsafe_code)]

    use std::ffi::c_void;
    use std::ptr::NonNull;
    use std::sync::Arc;

    use objc2_core_foundation::{
        kCFTypeDictionaryKeyCallBacks, kCFTypeDictionaryValueCallBacks, CFBoolean, CFDictionary,
        CFRetained, CFString,
    };
    use objc2_core_video::{
        kCVPixelBufferIOSurfacePropertiesKey, kCVPixelBufferMetalCompatibilityKey,
        kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange, kCVReturnSuccess, CVPixelBuffer,
        CVPixelBufferCreate, CVPixelBufferGetBaseAddressOfPlane,
        CVPixelBufferGetBytesPerRowOfPlane, CVPixelBufferGetHeightOfPlane,
        CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress,
    };

    struct OwnedBuffer(#[allow(dead_code)] CFRetained<CVPixelBuffer>);
    // SAFETY: CVPixelBuffer 池构造完成后变为只读共享，CFRetained 引用计数线程安全。
    unsafe impl Send for OwnedBuffer {}
    // SAFETY: 池构造完成后只读访问，不做可变写入。
    unsafe impl Sync for OwnedBuffer {}

    #[derive(Clone)]
    pub(super) struct PoolFrame {
        pub ptr: *mut c_void,
        pub guard: Arc<dyn std::any::Any + Send + Sync>,
    }

    // SAFETY: `ptr` 指向由 `guard` (`Arc<OwnedBuffer>`) 保活的只读 `CVPixelBuffer`。
    unsafe impl Send for PoolFrame {}

    fn iosurface_metal_attrs() -> Result<CFRetained<CFDictionary>, String> {
        // SAFETY: 读取 CoreVideo 只读静态 CFString 键指针。
        let (io_key, metal_key) = unsafe {
            (
                kCVPixelBufferIOSurfacePropertiesKey,
                kCVPixelBufferMetalCompatibilityKey,
            )
        };
        // SAFETY: 空 CFDictionary 作为 IOSurfaceProperties 合法传入。
        let empty_dict = unsafe {
            CFDictionary::new(
                None,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                0,
                &kCFTypeDictionaryKeyCallBacks,
                &kCFTypeDictionaryValueCallBacks,
            )
        }
        .ok_or("创建空 IOSurface 属性字典失败")?;
        let metal_true = CFBoolean::new(true);
        let keys: [*const c_void; 2] = [
            io_key as *const CFString as *const c_void,
            metal_key as *const CFString as *const c_void,
        ];
        let values: [*const c_void; 2] = [
            CFRetained::as_ptr(&empty_dict)
                .as_ptr()
                .cast_const()
                .cast::<c_void>(),
            metal_true as *const CFBoolean as *const c_void,
        ];
        // SAFETY: keys/values 与回调表在调用期有效，构造 +1 CFDictionary。
        unsafe {
            CFDictionary::new(
                None,
                keys.as_ptr() as *mut *const c_void,
                values.as_ptr() as *mut *const c_void,
                2,
                &kCFTypeDictionaryKeyCallBacks,
                &kCFTypeDictionaryValueCallBacks,
            )
        }
        .ok_or_else(|| "创建 PixelBuffer 属性字典失败".to_string())
    }

    #[inline]
    fn cell_hash(cx: usize, cy: usize) -> u32 {
        let mut x = (cx as u32)
            .wrapping_mul(0x9E37_79B1)
            .wrapping_add((cy as u32).wrapping_mul(0x85EB_CA77));
        x ^= x >> 15;
        x = x.wrapping_mul(0x2C1B_3C6D);
        x ^ (x >> 12)
    }

    pub(super) fn build_ufo_stars_pool(
        width: u32,
        height: u32,
        pool_len: usize,
    ) -> Result<Vec<PoolFrame>, String> {
        let attrs = iosurface_metal_attrs()?;
        let mut pool = Vec::with_capacity(pool_len);
        let w = width as usize;

        for frame_idx in 0..pool_len {
            let mut out: *mut CVPixelBuffer = std::ptr::null_mut();
            // SAFETY: out 为有效出参，attrs 在调用期有效，尺寸为偶数。
            let rv = unsafe {
                CVPixelBufferCreate(
                    None,
                    w,
                    height as usize,
                    kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
                    Some(&attrs),
                    NonNull::from(&mut out),
                )
            };
            if rv != kCVReturnSuccess {
                return Err(format!("CVPixelBufferCreate 失败: CVReturn={rv}"));
            }
            let buf_ptr = NonNull::new(out).ok_or("CVPixelBufferCreate 返回空指针")?;
            // SAFETY: Create 成功时 out 为 +1 所有权引用。
            let buf = unsafe { CFRetained::from_raw(buf_ptr) };

            // SAFETY: Lock/Unlock 成对执行，初始化后此缓冲只读。
            let lock_rv =
                unsafe { CVPixelBufferLockBaseAddress(&buf, CVPixelBufferLockFlags::empty()) };
            if lock_rv != kCVReturnSuccess {
                return Err(format!(
                    "CVPixelBufferLockBaseAddress 失败: CVReturn={lock_rv}"
                ));
            }

            let shift_x = frame_idx * 16;
            let shift_y = frame_idx * 4;
            // SAFETY: 锁定期间 Y/UV 平面按 CoreVideo 上报的 stride 与行数合法可写。
            unsafe {
                let y_base = CVPixelBufferGetBaseAddressOfPlane(&buf, 0).cast::<u8>();
                let y_stride = CVPixelBufferGetBytesPerRowOfPlane(&buf, 0);
                let y_rows = CVPixelBufferGetHeightOfPlane(&buf, 0);

                for y in 0..y_rows {
                    let row = std::slice::from_raw_parts_mut(y_base.add(y * y_stride), w);
                    row.fill(16); // 真黑背景

                    let sy = y + shift_y;
                    let lane = sy % 240;
                    // 清晰 HUD 横条纹 + 标尺刻度
                    if lane == 10 || lane == 11 || lane == 58 {
                        for x in (0..w).step_by(2) {
                            row[x] = 220;
                            if x + 1 < w {
                                row[x + 1] = 220;
                            }
                        }
                    } else if lane >= 18 && lane < 50 {
                        // 锐利移动条形图块（模拟 UFO Test 高对比 HUD）
                        let bar_offset = (frame_idx * 32) % 256;
                        for (x, px) in row.iter_mut().enumerate() {
                            let gx = (x + bar_offset) % 256;
                            if gx < 4 || (gx >= 32 && gx < 64) {
                                *px = 235;
                            } else if gx >= 96 && gx < 112 && ((x + y) & 1) == 0 {
                                *px = 210;
                            }
                        }
                    } else {
                        // 高密度锐利 1-3px 星空（每个 20x20 单元格内随机放置 1-3px 高亮星点）
                        let cy = sy / 20;
                        let ly = sy % 20;
                        if ly < 3 {
                            let cells_x = w.div_ceil(20) + 2;
                            for cx_screen in 0..cells_x {
                                let world_cx = cx_screen + (shift_x / 20);
                                let h = cell_hash(world_cx, cy);
                                if (h & 3) != 0 {
                                    let ox = ((h >> 2) % 17) as usize;
                                    let oy = ((h >> 7) % 3) as usize;
                                    let size = ((h >> 10) % 3) as usize + 1;
                                    if ly >= oy && ly < oy + size {
                                        let px_start = world_cx * 20 + ox;
                                        if px_start >= shift_x {
                                            let sx_screen = px_start - shift_x;
                                            let luma = if (h & 16) != 0 { 235u8 } else { 195u8 };
                                            for dx in 0..size {
                                                let xx = sx_screen + dx;
                                                if xx < w {
                                                    row[xx] = luma;
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }

                let uv_base = CVPixelBufferGetBaseAddressOfPlane(&buf, 1).cast::<u8>();
                let uv_stride = CVPixelBufferGetBytesPerRowOfPlane(&buf, 1);
                let uv_rows = CVPixelBufferGetHeightOfPlane(&buf, 1);
                for y in 0..uv_rows {
                    let row = std::slice::from_raw_parts_mut(uv_base.add(y * uv_stride), w & !1);
                    let sy = y * 2 + shift_y;
                    let lane = sy % 240;
                    if lane >= 18 && lane < 50 {
                        // 彩色 HUD 车道交替（青 / 黄）
                        let (cb, cr) = if ((sy / 240) & 1) == 0 {
                            (170u8, 60u8)
                        } else {
                            (60u8, 180u8)
                        };
                        for pair in row.chunks_exact_mut(2) {
                            pair[0] = cb;
                            pair[1] = cr;
                        }
                    } else {
                        row.fill(128); // 中性黑/白星点
                    }
                }

                CVPixelBufferUnlockBaseAddress(&buf, CVPixelBufferLockFlags::empty());
            }

            let raw_ptr = CFRetained::as_ptr(&buf).as_ptr().cast::<c_void>();
            let guard: Arc<dyn std::any::Any + Send + Sync> = Arc::new(OwnedBuffer(buf));
            pool.push(PoolFrame {
                ptr: raw_ptr,
                guard,
            });
        }
        Ok(pool)
    }
}

struct UfoCaptureBackend {
    info: DisplayInfo,
    pool: Vec<ufo_pool::PoolFrame>,
    origin: Instant,
    interval: Duration,
    next_due: Instant,
    seq: u64,
}

impl UfoCaptureBackend {
    fn new(width: u32, height: u32, fps: u32, origin: Instant) -> Result<Self, String> {
        let even = Resolution::new(width, height).to_even();
        let pool = ufo_pool::build_ufo_stars_pool(even.width, even.height, 8)?;
        let interval = Duration::from_secs_f64(1.0 / f64::from(fps.max(1)));
        Ok(Self {
            info: DisplayInfo {
                id: DisplayId(0),
                resolution: even,
                scale: 1.0,
                hdr: false,
            },
            pool,
            origin,
            interval,
            next_due: Instant::now(),
            seq: 0,
        })
    }
}

impl CaptureBackend for UfoCaptureBackend {
    fn next_frame(&mut self, timeout: Duration) -> RcResult<Option<CapturedFrame>> {
        let now = Instant::now();
        let limit = now + timeout;
        if self.next_due > limit {
            if timeout > Duration::from_micros(200) {
                thread::sleep(timeout - Duration::from_micros(150));
            }
            return Ok(None);
        }
        while Instant::now() < self.next_due {
            let rem = self.next_due.saturating_duration_since(Instant::now());
            if rem > Duration::from_millis(2) {
                thread::sleep(rem - Duration::from_micros(1_200));
            } else {
                std::hint::spin_loop();
            }
        }
        let now_fire = Instant::now();
        self.next_due += self.interval;
        if self.next_due + self.interval < now_fire {
            self.next_due = now_fire + self.interval;
        }
        let idx = (self.seq as usize) % self.pool.len();
        let frame = &self.pool[idx];
        let ts_us = self.origin.elapsed().as_micros().min(u128::from(u32::MAX)) as u32;
        self.seq = self.seq.saturating_add(1);
        Ok(Some(CapturedFrame {
            texture: FrameTexture::CVPixelBuffer(frame.ptr),
            timestamp: Timestamp(ts_us),
            dirty: None,
            seq: CaptureSeq(self.seq),
            is_repeat: false,
            resource_guard: Some(Arc::clone(&frame.guard)),
        }))
    }

    fn display_info(&self) -> DisplayInfo {
        self.info.clone()
    }

    fn poll_invalidation(&mut self) -> Option<InvalidationReason> {
        None
    }

    fn rebuild(&mut self) -> RcResult<()> {
        Ok(())
    }
}

struct NoopInjector;
impl InputInjector for NoopInjector {
    fn inject(&mut self, _events: &[InputEvent]) -> RcResult<()> {
        Ok(())
    }
    fn set_screen_size(&mut self, _w: u32, _h: u32) {}
}

struct IdleInputCapture;
impl InputCapture for IdleInputCapture {
    fn next_events(&mut self, _timeout: Duration) -> RcResult<Vec<InputEvent>> {
        Ok(Vec::new())
    }
}

#[derive(Clone, Copy)]
struct ProxyConfig {
    one_way_delay: Duration,
    jitter_us: u64,
    rate_limit_bps: u64,
}

struct ProxyStats {
    fwd: AtomicU64,
    drop: AtomicU64,
}

struct UdpNetProxy {
    client_facing_addr: SocketAddr,
    stats: Arc<ProxyStats>,
    stop: Arc<AtomicBool>,
    handles: Vec<thread::JoinHandle<()>>,
}

#[derive(Eq, PartialEq)]
struct ScheduledPkt {
    due: Instant,
    seq: u64,
    to_client: bool,
    data: Vec<u8>,
}

impl Ord for ScheduledPkt {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.due
            .cmp(&other.due)
            .then_with(|| self.seq.cmp(&other.seq))
    }
}

impl PartialOrd for ScheduledPkt {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl UdpNetProxy {
    fn spawn(host_addr: SocketAddr, cfg: ProxyConfig) -> Self {
        let client_sock = UdpSocket::bind("127.0.0.1:0").expect("bind client proxy sock");
        let host_sock = UdpSocket::bind("127.0.0.1:0").expect("bind host proxy sock");
        client_sock
            .set_read_timeout(Some(Duration::from_millis(2)))
            .expect("client sock timeout");
        host_sock
            .set_read_timeout(Some(Duration::from_millis(2)))
            .expect("host sock timeout");

        let client_facing_addr = client_sock.local_addr().expect("client proxy local_addr");
        let client_sock_tx = client_sock.try_clone().expect("clone client sock");
        let host_sock_tx = host_sock.try_clone().expect("clone host sock");

        let stop = Arc::new(AtomicBool::new(false));
        let stats = Arc::new(ProxyStats {
            fwd: AtomicU64::new(0),
            drop: AtomicU64::new(0),
        });
        let client_peer: Arc<Mutex<Option<SocketAddr>>> = Arc::new(Mutex::new(None));
        let (tx, rx) = mpsc::channel::<ScheduledPkt>();
        let seq_gen = Arc::new(AtomicU64::new(0));

        // 1) Client -> Host RX thread
        let h_c2h = {
            let stop = Arc::clone(&stop);
            let client_peer = Arc::clone(&client_peer);
            let tx = tx.clone();
            let seq_gen = Arc::clone(&seq_gen);
            let stats = Arc::clone(&stats);
            thread::Builder::new()
                .name("diag-proxy-c2h".into())
                .spawn(move || {
                    let mut buf = [0u8; 65_535];
                    let mut rng: u64 = 0x1234_5678_9ABC_DEF1;
                    while !stop.load(Ordering::Relaxed) {
                        match client_sock.recv_from(&mut buf) {
                            Ok((n, from)) => {
                                {
                                    let mut g = client_peer.lock().unwrap();
                                    if g.is_none() {
                                        *g = Some(from);
                                    }
                                }
                                let jitter = if cfg.jitter_us > 0 {
                                    rng ^= rng << 13;
                                    rng ^= rng >> 7;
                                    rng ^= rng << 17;
                                    Duration::from_micros(rng % (cfg.jitter_us + 1))
                                } else {
                                    Duration::ZERO
                                };
                                let due = Instant::now() + cfg.one_way_delay + jitter;
                                stats.fwd.fetch_add(1, Ordering::Relaxed);
                                let _ = tx.send(ScheduledPkt {
                                    due,
                                    seq: seq_gen.fetch_add(1, Ordering::Relaxed),
                                    to_client: false,
                                    data: buf[..n].to_vec(),
                                });
                            }
                            Err(e)
                                if e.kind() == std::io::ErrorKind::WouldBlock
                                    || e.kind() == std::io::ErrorKind::TimedOut => {}
                            Err(_) => return,
                        }
                    }
                })
                .expect("spawn c2h")
        };

        // 2) Host -> Client RX thread (applies wire rate limit + bounded 64 KiB tail-drop queue)
        let h_h2c = {
            let stop = Arc::clone(&stop);
            let tx = tx.clone();
            let seq_gen = Arc::clone(&seq_gen);
            let stats = Arc::clone(&stats);
            thread::Builder::new()
                .name("diag-proxy-h2c".into())
                .spawn(move || {
                    const WIRE_QUEUE_CAP_BYTES: usize = 64 * 1024;
                    let mut buf = [0u8; 65_535];
                    let mut rng: u64 = 0xCAFE_BABE_DEAD_BEEF;
                    let mut next_tx_free = Instant::now();
                    while !stop.load(Ordering::Relaxed) {
                        match host_sock.recv_from(&mut buf) {
                            Ok((n, _from)) => {
                                let now = Instant::now();
                                let depart = if cfg.rate_limit_bps > 0 {
                                    let backlog_bytes = ((next_tx_free
                                        .saturating_duration_since(now)
                                        .as_secs_f64()
                                        * cfg.rate_limit_bps as f64)
                                        / 8.0)
                                        as usize;
                                    if backlog_bytes + n > WIRE_QUEUE_CAP_BYTES {
                                        stats.drop.fetch_add(1, Ordering::Relaxed);
                                        continue;
                                    }
                                    let ser = Duration::from_secs_f64(
                                        (n as f64 * 8.0) / cfg.rate_limit_bps as f64,
                                    );
                                    let d = next_tx_free.max(now) + ser;
                                    next_tx_free = d;
                                    d
                                } else {
                                    now
                                };
                                let jitter = if cfg.jitter_us > 0 {
                                    rng ^= rng << 13;
                                    rng ^= rng >> 7;
                                    rng ^= rng << 17;
                                    Duration::from_micros(rng % (cfg.jitter_us + 1))
                                } else {
                                    Duration::ZERO
                                };
                                let due = depart + cfg.one_way_delay + jitter;
                                stats.fwd.fetch_add(1, Ordering::Relaxed);
                                let _ = tx.send(ScheduledPkt {
                                    due,
                                    seq: seq_gen.fetch_add(1, Ordering::Relaxed),
                                    to_client: true,
                                    data: buf[..n].to_vec(),
                                });
                            }
                            Err(e)
                                if e.kind() == std::io::ErrorKind::WouldBlock
                                    || e.kind() == std::io::ErrorKind::TimedOut => {}
                            Err(_) => return,
                        }
                    }
                })
                .expect("spawn h2c")
        };

        // 3) Unified TX scheduler heap thread
        let h_tx = {
            let stop = Arc::clone(&stop);
            let client_peer = Arc::clone(&client_peer);
            thread::Builder::new()
                .name("diag-proxy-tx".into())
                .spawn(move || {
                    let mut heap: BinaryHeap<Reverse<ScheduledPkt>> = BinaryHeap::new();
                    while !stop.load(Ordering::Relaxed) {
                        while let Ok(pkt) = rx.try_recv() {
                            heap.push(Reverse(pkt));
                        }
                        let now = Instant::now();
                        while let Some(Reverse(top)) = heap.peek() {
                            if top.due <= now {
                                let Reverse(pkt) = heap.pop().unwrap();
                                if pkt.to_client {
                                    if let Some(cl) = *client_peer.lock().unwrap() {
                                        let _ = client_sock_tx.send_to(&pkt.data, cl);
                                    }
                                } else {
                                    let _ = host_sock_tx.send_to(&pkt.data, host_addr);
                                }
                            } else {
                                break;
                            }
                        }
                        let wait = heap
                            .peek()
                            .map(|Reverse(top)| {
                                top.due
                                    .saturating_duration_since(Instant::now())
                                    .min(Duration::from_millis(2))
                            })
                            .unwrap_or(Duration::from_millis(2));
                        if !wait.is_zero() {
                            if let Ok(pkt) = rx.recv_timeout(wait) {
                                heap.push(Reverse(pkt));
                            }
                        }
                    }
                })
                .expect("spawn proxy tx")
        };

        Self {
            client_facing_addr,
            stats,
            stop,
            handles: vec![h_c2h, h_h2c, h_tx],
        }
    }
}

impl Drop for UdpNetProxy {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for h in self.handles.drain(..) {
            let _ = h.join();
        }
    }
}

#[derive(Default, Clone)]
struct SpySnapshot {
    net: NetStats,
    tx_dropped_datagrams: u64,
    tx_queued_bytes: usize,
    rx_arrived: u64,
    rx_nacks: u64,
    idr_retries: u64,
    acked_idr_seqs: HashSet<u32>,
    received_idr_seqs: HashSet<u32>,
}

struct SpyTransport {
    inner: QuicTransport,
    snap: Arc<Mutex<SpySnapshot>>,
    is_client: bool,
}

impl SpyTransport {
    fn update_snap(&self) {
        let mut g = self.snap.lock().unwrap();
        g.net = self.inner.stats();
        g.tx_dropped_datagrams = self.inner.tx_dropped_datagrams();
        g.tx_queued_bytes = self.inner.tx_queued_bytes();
        if let Some((arr, nacks)) = self.inner.rx_loss_counters() {
            g.rx_arrived = arr;
            g.rx_nacks = nacks;
        }
    }
}

impl Transport for SpyTransport {
    fn send_datagram(&mut self, data: &[u8]) -> RcResult<()> {
        let res = self.inner.send_datagram(data);
        self.update_snap();
        res
    }

    fn send_reliable(&mut self, data: &[u8]) -> RcResult<()> {
        if self.is_client {
            if let Ok(ControlMessage::IdrRequest { attempt, .. }) = ControlMessage::decode(data) {
                if attempt > 1 {
                    self.snap.lock().unwrap().idr_retries += 1;
                }
            }
        }
        let res = self.inner.send_reliable(data);
        self.update_snap();
        res
    }

    fn send_reliable_urgent(&mut self, data: &[u8]) -> RcResult<()> {
        let res = self.inner.send_reliable_urgent(data);
        self.update_snap();
        res
    }

    fn poll(&mut self, timeout: Duration) -> RcResult<Vec<NetEvent>> {
        let evs = self.inner.poll(timeout)?;
        if self.is_client {
            let mut g = self.snap.lock().unwrap();
            for ev in &evs {
                match ev {
                    NetEvent::Reliable(b) => {
                        if let Ok(ControlMessage::IdrAck { seq }) = ControlMessage::decode(b) {
                            g.acked_idr_seqs.insert(seq);
                        }
                    }
                    NetEvent::Datagram(b) => {
                        if let Ok((hdr, _)) = MediaHeader::parse_datagram(b) {
                            if hdr.frame_kind == rc_types::FrameKind::Idr {
                                g.received_idr_seqs.insert(hdr.seq.0);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        self.update_snap();
        Ok(evs)
    }

    fn stats(&self) -> NetStats {
        let s = self.inner.stats();
        self.snap.lock().unwrap().net = s;
        s
    }

    fn set_pacing_rate(&mut self, bps: u64) {
        self.inner.set_pacing_rate(bps);
        self.update_snap();
    }

    fn tx_queued_bytes(&self) -> usize {
        self.inner.tx_queued_bytes()
    }

    fn tx_dropped_datagrams(&self) -> u64 {
        self.inner.tx_dropped_datagrams()
    }

    fn rx_loss_counters(&self) -> Option<(u64, u64)> {
        self.inner.rx_loss_counters()
    }

    fn tx_loss_rate(&self) -> f32 {
        self.inner.tx_loss_rate()
    }

    fn send_datagrams_batch(&mut self, datagrams: &[Vec<u8>]) -> RcResult<usize> {
        let r = self.inner.send_datagrams_batch(datagrams);
        self.update_snap();
        r
    }

    fn send_datagrams_owned(&mut self, datagrams: Vec<Vec<u8>>) -> RcResult<usize> {
        let r = self.inner.send_datagrams_owned(datagrams);
        self.update_snap();
        r
    }

    fn reliable_tx_queued_len(&self) -> usize {
        self.inner.reliable_tx_queued_len()
    }

    fn has_live_rtt(&self) -> bool {
        self.inner.has_live_rtt()
    }

    fn wake_handle(&self) -> Option<Arc<dyn Fn() + Send + Sync>> {
        self.inner.wake_handle()
    }

    fn max_media_payload_hint(&self) -> Option<usize> {
        self.inner.max_media_payload_hint()
    }
}

fn percentile_f64(vals: &mut [f64], p: f64) -> f64 {
    if vals.is_empty() {
        return 0.0;
    }
    vals.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let idx = ((vals.len() - 1) as f64 * p / 100.0).round() as usize;
    vals[idx.min(vals.len() - 1)]
}

fn run_part1_isolated_encoder(bitrate_bps: u32) {
    let origin = Instant::now();
    let pool = ufo_pool::build_ufo_stars_pool(3024, 1964, 8).expect("ufo pool");
    let cfg = EncoderConfig {
        codec: Codec::Hevc,
        resolution: Resolution::new(3024, 1964),
        fps: 120,
        bitrate_bps,
        gop_len: 0,
        preset: Preset::Balanced,
    };
    let mut enc = rc_encode_vt::new_encoder(cfg).expect("VtEncoder init");

    let mut idr_bytes: Vec<usize> = Vec::new();
    let mut p_bytes: Vec<usize> = Vec::new();
    let mut enc_ms: Vec<f64> = Vec::with_capacity(120);

    for i in 0..120u64 {
        let f = &pool[(i as usize) % pool.len()];
        let ts_us = (i as u32) * 8_333;
        let frame = CapturedFrame {
            texture: FrameTexture::CVPixelBuffer(f.ptr),
            timestamp: Timestamp(ts_us),
            dirty: None,
            seq: CaptureSeq(i + 1),
            is_repeat: false,
            resource_guard: Some(Arc::clone(&f.guard)),
        };
        let t0 = Instant::now();
        let out = enc
            .encode(&frame, i == 0, Timestamp(ts_us + 45_000))
            .expect("vt encode");
        enc_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        if out.is_keyframe {
            idr_bytes.push(out.data.len());
        } else {
            p_bytes.push(out.data.len());
        }
    }
    let _ = origin.elapsed();
    let idr_kib = idr_bytes.first().copied().unwrap_or(0) as f64 / 1024.0;
    let p_avg_kib = if p_bytes.is_empty() {
        0.0
    } else {
        (p_bytes.iter().sum::<usize>() as f64 / p_bytes.len() as f64) / 1024.0
    };
    let p_min_kib = p_bytes.iter().copied().min().unwrap_or(0) as f64 / 1024.0;
    let p_max_kib = p_bytes.iter().copied().max().unwrap_or(0) as f64 / 1024.0;
    let p50 = percentile_f64(&mut enc_ms, 50.0);
    let p95 = percentile_f64(&mut enc_ms, 95.0);
    println!(
        "[Part1 VT Isolated] target={} Mbps | IDR={:.1} KiB | P avg/min/max={:.1}/{:.1}/{:.1} KiB | enc P50/P95={:.2}/{:.2} ms",
        bitrate_bps / 1_000_000,
        idr_kib,
        p_avg_kib,
        p_min_kib,
        p_max_kib,
        p50,
        p95
    );
}

fn run_part2_scenario(label: &str, session_id: u64, bitrate_bps: u32, proxy_cfg: ProxyConfig) {
    let tls = common::test_tls();
    let ident =
        Identity::from_pem(&tls.server_cert_pem, &tls.server_key_pem).expect("ephemeral test cert");
    let certs = Identity::certs_from_pem(&tls.ca_cert_pem).expect("ephemeral test ca certs");

    let host_ep = QuicEndpoint::new(
        &NetConfig::new(Role::Host, "127.0.0.1:0".parse().unwrap()),
        &ident,
    )
    .expect("host ep");
    let host_addr = host_ep.local_addr().expect("host addr");
    let proxy = UdpNetProxy::spawn(host_addr, proxy_cfg);

    let client_ep = QuicEndpoint::new_client(&NetConfig::new(
        Role::Controller,
        "127.0.0.1:0".parse().unwrap(),
    ))
    .expect("client ep");

    let accepter = thread::spawn(move || host_ep.accept(Duration::from_secs(5)).expect("accept"));
    let client_quic = client_ep
        .connect(
            proxy.client_facing_addr,
            &certs,
            common::TEST_SERVER_NAME,
            Duration::from_secs(5),
        )
        .expect("connect");
    let host_quic = accepter.join().expect("accepter");

    let host_snap = Arc::new(Mutex::new(SpySnapshot::default()));
    let client_snap = Arc::new(Mutex::new(SpySnapshot::default()));

    let origin = Instant::now();
    let clock: SessionClock =
        Arc::new(move || origin.elapsed().as_micros().min(u128::from(u32::MAX)) as u32);

    let pcfg = PipelineConfig {
        resolution: Resolution::new(3024, 1964),
        fps: 120,
        bitrate_bps,
        prefer_hardware: true,
        target_latency_us: 22_000,
        trace_capacity: 16_384,
        diff: DiffMode::TrustPlatform,
        clock_origin_us: Some(0),
        codec: Codec::Hevc,
        async_decode: true,
        max_packet_payload: max_media_payload(DEFAULT_MTU),
        ..PipelineConfig::default()
    };

    let capture = UfoCaptureBackend::new(3024, 1964, 120, origin).expect("ufo capture");
    let enc =
        rc_encode_vt::new_encoder(rc_pipeline::default_encoder_config(&pcfg)).expect("VtEncoder");
    let dec = VtDecoder::new(VtDecoderConfig {
        codec: Codec::Hevc,
        max_resolution: Resolution::new(4096, 4096),
        ..VtDecoderConfig::default()
    })
    .expect("VtDecoder");
    let sink = MetalOffscreenSink::new((3024, 1964), Some(origin)).expect("MetalOffscreenSink");

    let params = SessionParams {
        width: 3024,
        height: 1964,
        fps: 120,
        bitrate_bps,
    };

    let mut host = HostSession::with_parts(
        HostSessionConfig {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            mtu: DEFAULT_MTU,
            caps: params,
            pipeline: PipelineConfig {
                async_decode: false,
                ..pcfg.clone()
            },
            handshake_timeout: Duration::from_secs(5),
            injector: Box::new(NoopInjector),
            pace_capture: false,
            auth: HostAuthConfig::default(),
            approver: Box::new(AutoApprover),
            tool_permissions: ToolPermissions::all_allowed(),
        },
        Box::new(SpyTransport {
            inner: host_quic,
            snap: Arc::clone(&host_snap),
            is_client: false,
        }),
        Box::new(capture),
        Box::new(enc),
        Arc::clone(&clock),
    )
    .expect("HostSession::with_parts");

    let mut client = ClientSession::with_parts(
        ClientSessionConfig {
            peer_addr: proxy.client_facing_addr,
            mtu: DEFAULT_MTU,
            requested: params,
            session_id,
            pipeline: pcfg,
            connect_timeout: Duration::from_secs(5),
            handshake_timeout: Duration::from_secs(5),
            capture: Box::new(IdleInputCapture),
            input_window: rc_input::DEFAULT_WINDOW,
            auth: ClientAuthConfig::default(),
        },
        Box::new(SpyTransport {
            inner: client_quic,
            snap: Arc::clone(&client_snap),
            is_client: true,
        }),
        Box::new(dec),
        Box::new(sink),
        Arc::clone(&clock),
    )
    .expect("ClientSession::with_parts");

    let hs_thread = thread::spawn(move || {
        host.handshake().expect("host handshake");
        host
    });
    client.handshake().expect("client handshake");
    let mut host = hs_thread.join().expect("hs_thread");
    assert_eq!(host.state(), SessionState::Streaming);
    assert_eq!(client.state(), SessionState::Streaming);

    let stop_host = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop_host);
    let host_thread = thread::spawn(move || {
        let summary = host
            .run(&mut || stop_flag.load(Ordering::Relaxed))
            .expect("host run");
        (summary, host)
    });

    let run_dur = Duration::from_secs(4);
    let stream_start = Instant::now();
    let end_at = stream_start + run_dur;
    while Instant::now() < end_at {
        client
            .tick(Duration::from_millis(2), Instant::now())
            .expect("client tick");
    }
    let elapsed_s = stream_start.elapsed().as_secs_f64().max(0.001);

    let obs = client.observations(run_dur.as_micros() as u64, None);
    let ctrl_trace_sum = client.pipeline().trace().summary();
    let ctrl_displayed = client.pipeline().displayed();
    let mut e2e_samples: Vec<f64> = client
        .pipeline()
        .trace()
        .frames()
        .iter()
        .filter(|f| f.outcome() == Some(Outcome::Displayed))
        .filter_map(|f| {
            let cap = f.at(Mark::Captured)?.0;
            let pres = f.at(Mark::Presented)?.0;
            Some(pres.saturating_sub(cap) as f64 / 1000.0)
        })
        .collect();
    let e2e_p50_ms = percentile_f64(&mut e2e_samples, 50.0);

    let client_summary = client.close(ByeReason::Normal).expect("client close");
    thread::sleep(Duration::from_millis(200));
    stop_host.store(true, Ordering::Relaxed);
    let (host_summary, host) = host_thread.join().expect("host thread");

    let h_snap = host_snap.lock().unwrap().clone();
    let c_snap = client_snap.lock().unwrap().clone();
    let proxy_fwd = proxy.stats.fwd.load(Ordering::Relaxed);
    let proxy_drop = proxy.stats.drop.load(Ordering::Relaxed);
    let host_idr_reqs = host.idr_requests_received();
    let fec_active = host.fec_active();
    let fec_loss = host.fec_smoothed_loss();

    // Cross-reference acked IDR seqs against displayed frames to approximate resolved_by_idr
    let displayed_seqs: HashSet<u32> = obs
        .frames
        .iter()
        .filter(|f| f.outcome == Some(Outcome::Displayed))
        .map(|f| f.seq.0)
        .collect();
    let resolved_by_idr = c_snap
        .acked_idr_seqs
        .iter()
        .filter(|seq| displayed_seqs.contains(seq) || c_snap.received_idr_seqs.contains(seq))
        .count();

    let rx_total = c_snap.rx_arrived + c_snap.rx_nacks;
    let rx_loss_pct = if rx_total > 0 {
        c_snap.rx_nacks as f64 * 100.0 / rx_total as f64
    } else {
        0.0
    };
    let bytes_recv_mbps = (c_snap.net.bytes_recv as f64 * 8.0) / (elapsed_s * 1_000_000.0);

    // Also include host trace summary for completeness
    let host_trace_sum = host.pipeline().trace().summary();
    let _ = (&host_trace_sum, &client_summary);

    println!("\n=== Scenario {label} ({elapsed_s:.2}s, target={} Mbps, delay={:.1}ms one-way, jitter={}us, wire_cap={} Mbps) ===",
        bitrate_bps / 1_000_000,
        proxy_cfg.one_way_delay.as_secs_f64() * 1000.0,
        proxy_cfg.jitter_us,
        proxy_cfg.rate_limit_bps / 1_000_000,
    );
    println!(
        "  1. Host Pipeline: captured={}, encoded={}, sched_drop(stale={}/repeat={}/budget={}), datagrams_sent={}, fec_active={}, fec_loss={:.4}",
        host_summary.captured,
        host_summary.frames_encoded,
        host_summary.dropped_stale,
        host_summary.dropped_repeat,
        host_summary.dropped_budget,
        host_summary.datagrams_sent,
        fec_active,
        fec_loss
    );
    println!(
        "  2. Host QUIC/Pacer: tx_dropped_datagrams={}, tx_queued_bytes={}, cwnd_kib={:.1}, pacing_mbps={:.2}, rtt_ms={:.2}, proxy_fwd={}, proxy_drop={}",
        h_snap.tx_dropped_datagrams,
        h_snap.tx_queued_bytes,
        h_snap.net.cwnd_bytes as f64 / 1024.0,
        h_snap.net.pacing_rate_bps as f64 / 1_000_000.0,
        h_snap.net.rtt_us as f64 / 1000.0,
        proxy_fwd,
        proxy_drop
    );
    println!(
        "  3. Client Network: bytes_recv_mbps={:.2}, rx_arrived={}, rx_nacks={}, rx_loss_pct={:.2}%, client_rtt_ms={:.2}",
        bytes_recv_mbps,
        c_snap.rx_arrived,
        c_snap.rx_nacks,
        rx_loss_pct,
        c_snap.net.rtt_us as f64 / 1000.0
    );
    println!(
        "  4. Client Pipeline & Trace: displayed={}, fps={:.1}, e2e_p50_ms={:.2}, trace_displayed={}, trace_lost_in_net={}, trace_dropped_stale={}, trace_decode_err={}, trace_unfinished={}",
        ctrl_displayed,
        ctrl_displayed as f64 / elapsed_s,
        e2e_p50_ms,
        ctrl_trace_sum.displayed,
        ctrl_trace_sum.lost_in_network,
        ctrl_trace_sum.dropped_stale,
        ctrl_trace_sum.decode_errors,
        ctrl_trace_sum.unfinished
    );
    println!(
        "  5. Client IDR Controller: idr_requests_sent={}, idr_acks_received={}, idr_retries={}, resolved_by_idr={}, watchdog_fires={}, host_idr_reqs_received={}",
        obs.idr_requests,
        obs.idr_acks,
        c_snap.idr_retries,
        resolved_by_idr,
        obs.watchdog_fires,
        host_idr_reqs
    );
    let _ = HashMap::<u32, u32>::new();
}

#[test]
#[ignore = "Stage 0 diagnostic: 3024x1964@120 HEVC over 11ms QUIC proxy"]
fn diag_3k120_11ms() {
    println!("=== PART 1: Isolated VtEncoder UFO-Stars Probe (3024x1964@120 HEVC Balanced) ===");
    run_part1_isolated_encoder(30_000_000);
    run_part1_isolated_encoder(36_000_000);

    println!("\n=== PART 2: Production HostSession + ClientSession over QuicEndpoint + UdpNetProxy (4s each) ===");
    run_part2_scenario(
        "S-A",
        101,
        30_000_000,
        ProxyConfig {
            one_way_delay: Duration::from_micros(5_500),
            jitter_us: 0,
            rate_limit_bps: 0,
        },
    );
    run_part2_scenario(
        "S-B",
        102,
        36_000_000,
        ProxyConfig {
            one_way_delay: Duration::from_micros(5_500),
            jitter_us: 0,
            rate_limit_bps: 0,
        },
    );
    run_part2_scenario(
        "S-C",
        103,
        30_000_000,
        ProxyConfig {
            one_way_delay: Duration::from_micros(5_500),
            jitter_us: 3_000,
            rate_limit_bps: 0,
        },
    );
    run_part2_scenario(
        "S-D",
        104,
        30_000_000,
        ProxyConfig {
            one_way_delay: Duration::from_micros(5_500),
            jitter_us: 0,
            rate_limit_bps: 25_000_000,
        },
    );
}
