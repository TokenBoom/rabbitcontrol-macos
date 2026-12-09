#[cfg(feature = "dev-cert")]
use super::dev_cert_warning;
use super::{
    build_host_session, drive_tray_session, fake_stack, make_session_clock, reanchor_pending_clock,
    ApprovalMode, BackendMode, ClipboardMode, ClockOrigin, HostArgs, InjectMode, WallCapture,
};
use crate::ephemeral_cert::{ephemeral_tls, EPHEMERAL_SERVER_NAME};
use rc_capture::CaptureBackend as _;
use rc_pipeline::host::datagram_header;
use rc_pipeline::{DiffMode, PipelineConfig};
use rc_session::auth::{ApprovalRequest, ApprovalVerdict, ConnectionApprover};
use rc_session::proto::{ByeReason, SessionParams};
use rc_session::testkit::ScriptedCapture;
use rc_session::{AutoApprover, ClientSession, ClientSessionConfig, StopReason};
use std::net::SocketAddr;
#[cfg(feature = "dev-cert")]
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn addr(s: &str) -> SocketAddr {
    s.parse().expect("合法 SocketAddr")
}

/// 永不表决的审批器（用于回归测试 `--approval-timeout` 超时拒连路径）。
struct NeverApprover;

impl ConnectionApprover for NeverApprover {
    fn submit(&mut self, _req: &ApprovalRequest) {}
    fn poll_verdict(&mut self) -> Option<ApprovalVerdict> {
        None
    }
    fn cancel(&mut self) {}
}

fn tiny_host_args(approval_timeout: Duration) -> HostArgs {
    HostArgs {
        listen: addr("127.0.0.1:0"),
        backend: BackendMode::Fake,
        resolution: rc_types::Resolution::new(64, 64),
        fps: 60,
        bitrate_bps: 8_000_000,
        duration: Some(Duration::from_secs(5)),
        static_content: true,
        inject_mode: InjectMode::Record,
        cert: None,
        key: None,
        password: None,
        clipboard: ClipboardMode::Off,
        tray: true,
        approval: Some(ApprovalMode::Prompt),
        approval_timeout,
        report: None,
    }
}

fn build_test_client(peer_addr: SocketAddr) -> ClientSession {
    let pcfg = tiny_pcfg();
    let cfg = ClientSessionConfig {
        peer_addr,
        mtu: rc_session::DEFAULT_SESSION_MTU,
        requested: SessionParams {
            width: pcfg.resolution.width,
            height: pcfg.resolution.height,
            fps: pcfg.fps,
            bitrate_bps: pcfg.bitrate_bps,
        },
        session_id: 99,
        pipeline: pcfg,
        connect_timeout: Duration::from_secs(5),
        handshake_timeout: Duration::from_secs(5),
        capture: Box::new(ScriptedCapture::from_timeline(Vec::new()).expect("空时间线")),
        input_window: rc_input::DEFAULT_WINDOW,
        auth: rc_session::ClientAuthConfig::default(),
    };
    let t0 = Instant::now();
    let clock: rc_session::SessionClock =
        Arc::new(move || u32::try_from(t0.elapsed().as_micros()).unwrap_or(u32::MAX));
    let tls = ephemeral_tls();
    ClientSession::new_client_only(cfg, &tls.ca_cert_pem, EPHEMERAL_SERVER_NAME, clock)
        .expect("测试 ClientSession 构造")
}

/// fake 栈的最小配置（64×64 @ 60fps 单包帧；字段照 run() 的模板）。
fn tiny_pcfg() -> PipelineConfig {
    PipelineConfig {
        resolution: rc_types::Resolution::new(64, 64),
        fps: 60,
        bitrate_bps: 8_000_000,
        prefer_hardware: false,
        target_latency_us: 22_000,
        trace_capacity: 64,
        diff: DiffMode::TrustPlatform,
        clock_origin_us: None,
        max_packet_payload: rc_pipeline::MAX_PAYLOAD,
        ..PipelineConfig::default()
    }
}

/// 修复卡D-3：内嵌开发证书（--cert/--key 未成对提供）+ 非环回监听
/// 必须给出醒目警告（点明「不构成安全边界」）；环回地址（v4/v6）
/// 或成对提供了自有证书时不警告；只提供一半仍警告（另一半回退
/// 开发证书）。
#[cfg(feature = "dev-cert")]
#[test]
fn dev_cert_warning_only_for_non_loopback_without_own_cert() {
    // 环回（v4 / v6）+ 开发证书：本机调试场景，不警告。
    for a in ["127.0.0.1:9901", "127.0.0.1:0", "[::1]:9901"] {
        assert!(
            dev_cert_warning(&addr(a), None, None).is_none(),
            "环回 {a} 不应警告"
        );
    }
    // 非环回（任意地址 / 局域网 / v6 任意）+ 开发证书：必须警告。
    for a in ["0.0.0.0:9901", "192.168.1.10:9901", "[::]:9901"] {
        let msg =
            dev_cert_warning(&addr(a), None, None).unwrap_or_else(|| panic!("非环回 {a} 必须警告"));
        assert!(msg.contains("不构成安全边界"), "文案要点明风险：{msg}");
        assert!(msg.contains(a), "文案应带上监听地址 {a}：{msg}");
    }
    // 成对提供了 --cert/--key：自有证书，不警告。
    let p = Path::new("/tmp/rc-cert.pem");
    assert!(dev_cert_warning(&addr("0.0.0.0:9901"), Some(p), Some(p)).is_none());
    // 只提供一半（另一半回退开发证书）：仍警告。
    assert!(dev_cert_warning(&addr("0.0.0.0:9901"), Some(p), None).is_some());
    assert!(dev_cert_warning(&addr("0.0.0.0:9901"), None, Some(p)).is_some());
}

/// 修复卡 C-4：WallCapture 的帧时间戳严格跟随**传入锚点**的轴
///（next_frame 调用前后夹逼，误差 < 1ms 级；注入假构造验证换轴
/// 行为）。锚点共享的另一侧（ClockOrigin::Fake）由 fake_stack_anchored
/// 的单变量传递保证——同一次采样既进本包装也返回给调用方。
#[test]
fn wall_capture_timestamps_follow_shared_anchor() {
    let inner = rc_capture::FakeBackend::new(rc_capture::FakeBackendConfig {
        display: rc_capture::DisplayInfo {
            id: rc_types::DisplayId(0),
            resolution: rc_types::Resolution::new(64, 64),
            scale: 1.0,
            hdr: false,
        },
        fps: 60,
        content: rc_capture::FakeContent::Dynamic,
        dirty_rect: None,
    })
    .expect("假采集后端构造");
    let anchor = Instant::now();
    let mut cap = WallCapture {
        inner: Box::new(inner),
        anchor,
    };
    let lo = anchor.elapsed().as_micros() as u64;
    let frame = cap
        .next_frame(Duration::from_millis(100))
        .expect("采集不失败")
        .expect("动态内容立即出帧");
    let hi = anchor.elapsed().as_micros() as u64;
    let ts = u64::from(frame.timestamp.0);
    assert!(
        ts + 1_000 >= lo && ts <= hi + 1_000,
        "帧时间戳 {ts}µs 应落在传入锚点轴的 [{}, {}]（±1ms）内",
        lo.saturating_sub(1_000),
        hi + 1_000
    );
}

/// 修复卡 C-4：fake_stack 必须用**传入的**锚点换算帧时间戳，不得在
/// 栈内二次采样 `Instant::now()`——传入 3 秒前的旧锚点，首帧数据报
/// 头的 capture_ts 必须落在旧锚点的轴上（≈3s；二次采样会得到 ≈0）。
#[test]
fn fake_stack_capture_axis_uses_passed_anchor() {
    let anchor = Instant::now() - Duration::from_secs(3);
    let mut stack = fake_stack(&tiny_pcfg(), false, anchor).expect("fake 栈构造");
    let deadline = Instant::now() + Duration::from_millis(2_000);
    let mut capture_ts = None;
    while Instant::now() < deadline {
        stack.wait_event(Duration::from_millis(50));
        if let Some(datagrams) = stack.tick(0).expect("tick") {
            if let Some(first) = datagrams.first() {
                let h = datagram_header(first).expect("帧头解析");
                capture_ts = Some(h.capture_ts.0);
                break;
            }
        }
    }
    stack.stop_capture();
    let ts = u64::from(capture_ts.expect("2s 内应产出首帧数据报"));
    assert!(
        (2_500_000..=3_600_000).contains(&ts),
        "capture_ts {ts}µs 应落在传入旧锚点的轴上（≈3s）——栈内二次采样会得到 ≈0"
    );
}

/// T22 评审回归 1a：握手/审批阶段（`ClockOrigin::Pending`）会话钟必须持续推进，
/// 不得冻结在 0；管线工厂重锚为 `Fake` 后读数归零重算。
#[test]
fn pending_session_clock_advances_and_reanchors() {
    let origin = Arc::new(Mutex::new(ClockOrigin::Pending(
        Instant::now() - Duration::from_millis(60),
    )));
    let clock = make_session_clock(Arc::clone(&origin));
    let t1 = clock();
    assert!(
        t1 >= 50_000,
        "Pending 阶段会话钟应随墙钟推进（实测 {t1}µs）"
    );
    std::thread::sleep(Duration::from_millis(15));
    let t2 = clock();
    assert!(
        t2 > t1,
        "Pending 阶段会话钟应单调递增（t1={t1}µs, t2={t2}µs）"
    );

    // 模拟管线工厂重锚到新 Instant。
    *origin.lock().expect("origin lock") = ClockOrigin::Fake(Instant::now());
    let t3 = clock();
    assert!(
        t3 < t2,
        "管线工厂重锚后会话钟应从新锚点起算（t3={t3}µs, t2={t2}µs）"
    );
}

/// T22 评审回归 1b：`build_host_session` 在审批超时（250ms < handshake_timeout 10s）
/// 时必须经会话钟触发 `Welcome{Rejected}`（而非卡满 10s 后落入 Timeout 兜底）。
#[test]
fn build_host_session_approval_timeout_sends_welcome_rejected() {
    let args = tiny_host_args(Duration::from_millis(250));
    let tls = ephemeral_tls();
    let mut built = build_host_session(
        &args,
        args.listen,
        &tls.server_cert_pem,
        &tls.server_key_pem,
        Box::new(NeverApprover),
    )
    .expect("host 会话构造");
    let listen = built.host.local_addr().expect("local_addr");

    let client_handle = std::thread::spawn(move || {
        let mut client = build_test_client(listen);
        client.connect_and_handshake()
    });

    let started = Instant::now();
    let host_res = built.host.accept_and_handshake(Duration::from_secs(5));
    let elapsed = started.elapsed();

    assert!(
        elapsed < Duration::from_secs(3),
        "250ms 审批超时应在远小于 10s 握手超时内结束（实测 {elapsed:?}）"
    );
    match host_res {
        Err(rc_types::Error::Protocol { msg, .. }) => {
            assert!(
                msg.contains("authentication rejected"),
                "应返回审批拒绝错误（含 Welcome{{Rejected}}），实际：{msg}"
            );
        }
        other => panic!("审批超时应触发 Welcome{{Rejected}} 协议拒绝，实际：{other:?}"),
    }

    let client_res = client_handle.join().expect("client 线程不 panic");
    assert!(client_res.is_err(), "client 应收到审批拒绝结果而非握手成功");
}

/// T22 评审回归 3：握手刚成功进入 `Streaming` 时若退出信号已置位，
/// 进入 `host.run(&mut || true)` 必须立即触发 U7 优雅停机并向 client 发送 `Bye(Normal)`。
#[test]
fn accepted_session_with_immediate_stop_sends_bye_normal() {
    let args = tiny_host_args(Duration::from_secs(5));
    let tls = ephemeral_tls();
    let mut built = build_host_session(
        &args,
        args.listen,
        &tls.server_cert_pem,
        &tls.server_key_pem,
        Box::new(AutoApprover),
    )
    .expect("host 会话构造");
    let listen = built.host.local_addr().expect("local_addr");

    let (client_ready_tx, client_ready_rx) = std::sync::mpsc::channel();
    let client_handle = std::thread::spawn(move || {
        let mut client = build_test_client(listen);
        client.connect_and_handshake().expect("client 握手应成功");
        let _ = client_ready_tx.send(());
        let deadline = Instant::now() + Duration::from_secs(3);
        client
            .run(&mut || Instant::now() >= deadline)
            .expect("client run 应正常收尾")
    });

    built
        .host
        .accept_and_handshake(Duration::from_secs(5))
        .expect("host 握手应成功");
    client_ready_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("client 应完成握手进入 Streaming");

    // 模拟 accepted == true 且 worker_quit 同时变为 true：进入 host.run 立即触发 stop()。
    let host_summary = built
        .host
        .run(&mut || true)
        .expect("host 立即停机应返回 Ok");
    assert_eq!(host_summary.stop_reason, StopReason::Requested);
    assert_eq!(built.host.state(), rc_session::SessionState::Closed);

    let client_summary = client_handle.join().expect("client 线程不 panic");
    assert_eq!(
        client_summary.stop_reason,
        StopReason::ByeReceived(ByeReason::Normal),
        "client 应收到 U7 优雅停机发出的 Bye(Normal)"
    );
}

/// M6 回归：托盘空等超过 71.6 分钟（`u32::MAX` µs）时 `Pending` 32-bit 媒体域时钟按模 2^32 回绕
/// 而不再饱和卡死在 `u32::MAX`；每轮 accept 分片前调用 `reanchor_pending_clock` 仍会将其重锚回 ≈0，
/// 且不覆盖已锚定的 `Fake`/`HostClock`。
#[test]
fn reanchor_pending_clock_clears_saturated_idle_clock() {
    let origin = Arc::new(Mutex::new(ClockOrigin::Pending(
        Instant::now() - Duration::from_secs(5_000),
    )));
    let clock = make_session_clock(Arc::clone(&origin));
    let wrapped = clock();
    assert_ne!(
        wrapped,
        u32::MAX,
        "空等 5000s (>71.6min) 的 Pending 32-bit 时钟应回绕而非饱和到 u32::MAX"
    );
    assert!(
        wrapped >= 500_000_000,
        "回绕后的读数应落于 5000s mod 2^32 附近（实测 {wrapped}µs）"
    );

    reanchor_pending_clock(&origin);
    let after = clock();
    assert!(
        after < 100_000,
        "reanchor_pending_clock 后时钟应回到 ≈0（实测 {after}µs）"
    );

    // 已进入 Fake 态时重锚为空操作，不得破坏帧时间戳同轴零点。
    let old_fake = Instant::now() - Duration::from_secs(2);
    *origin.lock().expect("origin lock") = ClockOrigin::Fake(old_fake);
    reanchor_pending_clock(&origin);
    assert!(
        clock() >= 1_500_000,
        "Fake 态不应被 reanchor_pending_clock 重置"
    );
}

/// H7 回归：客户端非优雅断开进入 `Detached` 且保持窗口到期（`DetachOutcome::TornDown`）时，
/// `drive_tray_session` 必须立刻退出并收尾到 `Closed`（而非像 `host.run` 那样无限滞留在 Detached），
/// 释放监听地址后外层托盘循环可顺利接收下一位客户端。
#[test]
fn drive_tray_session_breaks_on_torn_down_and_accepts_next_client() {
    let args = tiny_host_args(Duration::from_secs(5));
    let tls = ephemeral_tls();
    let mut built1 = build_host_session(
        &args,
        args.listen,
        &tls.server_cert_pem,
        &tls.server_key_pem,
        Box::new(AutoApprover),
    )
    .expect("首轮 host 会话构造");
    built1
        .host
        .set_reconnect(rc_session::ReconnectConfig {
            resume_ttl: Duration::from_millis(80),
            ..rc_session::ReconnectConfig::default()
        })
        .expect("设置短 resume_ttl");
    let listen = built1.host.local_addr().expect("local_addr");

    let client1 = std::thread::spawn(move || {
        let mut c = build_test_client(listen);
        c.connect_and_handshake().expect("client1 握手应成功");
        // 不发 Bye 直接丢弃连接，模拟客户端异常断线。
        drop(c);
    });

    built1
        .host
        .accept_and_handshake(Duration::from_secs(5))
        .expect("host1 握手应成功");
    client1.join().expect("client1 线程不 panic");

    // 触发 Detached，验证 drive_tray_session 在 resume_ttl 过期后因 TornDown 立刻返回。
    let detached_at = built1.host.monotonic_now_us();
    built1.host.on_disconnected(detached_at);
    assert_eq!(built1.host.state(), rc_session::SessionState::Detached);

    let started = Instant::now();
    let summary1 = drive_tray_session(&mut built1.host, || false, |_| {})
        .expect("drive_tray_session 应在 TornDown 后正常收尾");
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "TornDown 后应迅速退出（实测 {:?}）",
        started.elapsed()
    );
    assert_eq!(built1.host.state(), rc_session::SessionState::Closed);
    assert_eq!(summary1.stop_reason, StopReason::Requested);
    drop(built1);

    // 模拟外层托盘循环重新构造会话并接受下一位客户端（使用临时端口避免 OS 端口释放抖动）。
    let mut built2 = build_host_session(
        &args,
        args.listen,
        &tls.server_cert_pem,
        &tls.server_key_pem,
        Box::new(AutoApprover),
    )
    .expect("次轮 host 会话构造");
    let listen2 = built2.host.local_addr().expect("local_addr2");
    let client2 = std::thread::spawn(move || {
        let mut c = build_test_client(listen2);
        c.connect_and_handshake().expect("client2 握手应成功");
        c.close(ByeReason::Normal).expect("client2 优雅关闭");
    });
    built2
        .host
        .accept_and_handshake(Duration::from_secs(5))
        .expect("host2 应正常接收下一位客户端");
    let summary2 =
        drive_tray_session(&mut built2.host, || false, |_| {}).expect("host2 收到 Bye 后正常退出");
    assert_eq!(
        summary2.stop_reason,
        StopReason::ByeReceived(ByeReason::Normal)
    );
    client2.join().expect("client2 线程不 panic");
}
