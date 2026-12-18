//! `rc-cli client`：控制端子命令（T18）——connect 被控端，跑完整会话，
//! 组装 [`rc_session::report::SessionReport`] 并按 Gate 决定 exit code。
//!
//! 流向约定（S1）：进度/摘要只进 stderr；JSON 只进 `--report` 文件或
//! stdout。驱动循环照 `ClientSession::run` 的形态**手工展开**——run 的
//! 注释明确要求循环外的手工循环照此每拍调用 `pump_probes`；展开是为了
//! 首帧计时（Endpoint 创建之前 → 首帧上屏，坑 3）与 `--reconnect-at`
//! 演练的到点触发。循环内兼负会话钟纪元检测：T17 全新重建（session_id
//! 变更）即重锚归零（修复卡 C-1，会话层契约「驱动器负责把注入钟归零」）。
//! 会话机制全在 rc-session，本文件只接线（薄壳纪律）。

use std::fs;
use std::path::Path;
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rc_pipeline::{DiffMode, PipelineConfig};
use rc_session::proto::{ByeReason, SessionParams};
use rc_session::report::{FrameObservation, SessionConfigSnapshot, SessionReport};
use rc_session::testkit::{ScriptedCapture, ScriptedClipboard};
use rc_session::{
    ClientSession, ClientSessionConfig, ClipboardBackend, ReconnectOutcome, SessionClock,
    SessionClock64, SessionState,
};

use super::{BackendMode, CliResult, ClientArgs, ClipboardMode, InputMode};

/// run 循环的常规 poll 预算（照 ClientSession::run 的分档）。
const RUN_POLL_BUDGET: Duration = Duration::from_millis(1);
/// 空闲拍放宽的 poll 预算（client 无 wait_event，靠 poll 预算承担等待）。
const RUN_IDLE_POLL_BUDGET: Duration = Duration::from_millis(10);
/// Reconnecting 退避等待的最大睡眠粒度（照 run 的 RUN_RECONNECT_SLEEP）。
const RUN_RECONNECT_SLEEP: Duration = Duration::from_millis(20);

/// 空输入捕获（`--input-mode none`：不发输入）。
struct IdleCapture;

impl rc_input::InputCapture for IdleCapture {
    fn next_events(&mut self, _timeout: Duration) -> rc_types::Result<Vec<rc_input::InputEvent>> {
        Ok(Vec::new())
    }
}

/// 可重锚的 32-bit 媒体域会话钟（修复卡 C-1 + 三域时钟无饱和）：从锚点 `origin` 起算的 µs 读数，
/// 按模 2^32 回绕而不饱和在 `u32::MAX`；控制面/超时由单调 64-bit `SessionClock64` 承担。
fn reanchorable_clock(origin: Instant) -> (SessionClock, Arc<Mutex<Instant>>) {
    let anchor = Arc::new(Mutex::new(origin));
    let clock: SessionClock = {
        let anchor = Arc::clone(&anchor);
        Arc::new(move || {
            let a = *anchor.lock().expect("会话钟锚点锁");
            (a.elapsed().as_micros() as u64) as u32
        })
    };
    (clock, anchor)
}

/// 单调永不饱和的 64-bit 控制面时钟（看门狗、断线退避、探针节拍专用，不受重锚影响）。
fn make_monotonic_clock64(origin: Instant) -> SessionClock64 {
    Arc::new(move || u64::try_from(origin.elapsed().as_micros()).unwrap_or(u64::MAX))
}

/// 与会话纪元共享锚点的 64-bit 探针域时钟（跨端探针时标专用）。
fn reanchorable_probe_clock64(anchor: Arc<Mutex<Instant>>) -> SessionClock64 {
    Arc::new(move || {
        let a = *anchor.lock().expect("会话钟锚点锁");
        u64::try_from(a.elapsed().as_micros()).unwrap_or(u64::MAX)
    })
}

/// fps 分母（修复卡 C-3）：首帧时刻 → 窗口收口时刻的实际测量窗长（µs）。
/// 无首帧（零上屏）退回请求时长——fps 分子为 0，分母取值不影响判定，
/// 只求报告字段不退化。
fn measurement_duration_us(
    first_frame: Option<Instant>,
    window_close: Instant,
    requested: Duration,
) -> u64 {
    match first_frame {
        Some(f) => u64::try_from(window_close.duration_since(f).as_micros()).unwrap_or(u64::MAX),
        None => u64::try_from(requested.as_micros()).unwrap_or(u64::MAX),
    }
}

/// 剔除排空期上屏帧（修复卡 C-3 分子侧）：`window_end_us` 是驱动循环
/// 收口那一刻的会话钟读数（当前纪元；重建换新 trace，观测帧必同纪元），
/// close() 排空期才呈现的帧 presented_us 严格晚于它。无 presented 打点
/// 的帧（未结/网络丢失）保留——它们计入各自结局桶，本就不进 fps 分子。
/// 返回被剔除的排空期上屏帧数，供调用方同步扣减 `obs.total_displayed`。
fn drop_drain_frames(frames: &mut Vec<FrameObservation>, window_end_us: u32) -> u64 {
    let mut dropped = 0u64;
    let end_ts = rc_types::Timestamp(window_end_us);
    frames.retain(|f| {
        let keep = f
            .presented_us
            .is_none_or(|p| rc_types::Timestamp(p).wrapping_diff_us(end_ts) <= 0);
        if !keep {
            dropped += 1;
        }
        keep
    });
    dropped
}

/// 执行 `client` 子命令：计时起点（Endpoint 创建之前）→ connect →
/// 驱动会话（scripted 输入经会话内输入泵；--reconnect-at 到点触发 T17
/// 重连）→ duration 到时发 Bye 正常关闭 → 组装 SessionReport →
/// stderr 摘要 + 报告落盘。Gate 通过 SUCCESS，未通过 FAILURE
/// （loopback.rs 的模式）。
pub fn run(args: &ClientArgs) -> CliResult<ExitCode> {
    // ── 证书（默认构建必须显式传入 --server-cert；仅 --features dev-cert 允许回退开发证书）──
    #[cfg(feature = "dev-cert")]
    let server_cert = match &args.server_cert {
        Some(p) => {
            fs::read_to_string(p).map_err(|e| format!("无法读服务端证书 {}: {e}", p.display()))?
        }
        None => rc_session::dev_cert::dev_server_cert_pem().to_string(),
    };
    #[cfg(not(feature = "dev-cert"))]
    let server_cert = {
        let cert_path = args.server_cert.as_deref().ok_or_else(|| {
            "未启用 dev-cert 特性，请显式传入 --server-cert 指定服务端信任证书（或本地调试时使用 --features dev-cert 编译）".to_string()
        })?;
        fs::read_to_string(cert_path)
            .map_err(|e| format!("无法读服务端证书 {}: {e}", cert_path.display()))?
    };

    // ── 输入捕获（scripted 默认；real 仅 macOS）──
    let capture: Box<dyn rc_input::InputCapture> = match args.input_mode {
        InputMode::None => Box::new(IdleCapture),
        InputMode::Scripted => Box::new(ScriptedCapture::standard()),
        #[cfg(target_os = "macos")]
        InputMode::Real => Box::new(
            rc_input_macos::CgCapture::new()
                .map_err(|e| format!("CG 输入捕获初始化失败（需输入监控权限）: {e}"))?,
        ),
        #[cfg(not(target_os = "macos"))]
        InputMode::Real => {
            return Err("--input-mode real 仅 macOS 支持（其他平台用 scripted/none）".into())
        }
    };

    // ── 剪贴板后端前置校验（on 模式启动即校验，非 macOS 不做静默空操作；
    //    scripted 模式待握手后再构造，确保 500ms 延迟从 Streaming 开始起算）──
    let mut prebuilt_clipboard = match args.clipboard {
        ClipboardMode::Off | ClipboardMode::Scripted => None,
        ClipboardMode::On => Some(build_real_clipboard_backend()?),
    };

    // ── 会话配置（管线模板：握手后以裁定值覆盖，实际后端由工厂选）──
    let pipeline = PipelineConfig {
        resolution: args.resolution,
        fps: args.fps,
        bitrate_bps: 8_000_000,
        prefer_hardware: args.backend != BackendMode::Fake,
        target_latency_us: 22_000,
        trace_capacity: 4096,
        diff: DiffMode::TrustPlatform,
        clock_origin_us: None,
        // 模板默认预算；控制端不分片，此字段对 client 侧无效。
        max_packet_payload: rc_pipeline::MAX_PAYLOAD,
        ..PipelineConfig::default()
    };
    let session_id = rc_session::generate_session_id();
    let cfg = ClientSessionConfig {
        peer_addr: args.connect,
        mtu: rc_session::DEFAULT_SESSION_MTU,
        requested: SessionParams {
            width: args.resolution.width,
            height: args.resolution.height,
            fps: args.fps,
            bitrate_bps: 8_000_000,
        },
        session_id,
        pipeline,
        connect_timeout: Duration::from_secs(10),
        handshake_timeout: Duration::from_secs(10),
        capture,
        input_window: rc_input::DEFAULT_WINDOW,
        auth: rc_session::ClientAuthConfig {
            password: args.password.clone(),
            ..rc_session::ClientAuthConfig::default()
        },
    };

    #[cfg(target_os = "macos")]
    let _activity = {
        rc_capture_macos::promote_current_thread_qos();
        rc_capture_macos::LatencyCriticalActivity::begin("RabbitControl client", true)
    };

    // ── 计时起点：Endpoint 创建之前（坑 3 写死的口径）──
    let t0 = Instant::now();
    // 会话钟 = 可变锚点（修复卡 C-1，对齐 host 侧 ClockOrigin 模式）：
    // 初始锚 t0（client 域标记与 connect 计时同轴）；T17 全新重建时驱动
    // 循环重锚（见循环内纪元检测）。会话层契约（client_session 的
    // on_bye_refresh 与重建路径注释）写明「驱动器负责把注入钟归零」：
    // Bye(Refresh) 把 next_attempt_at_us 锚到 0，正是依赖重锚后新纪元
    // 读数 ≈0 才能零退避立即到点。旧实现锚死 t0 从不重锚——钟读数单调
    // 爬到 u32::MAX（约 71.6 分钟）后冻结，看门狗/探测/退避全部停摆。
    let (clock, clock_anchor) = reanchorable_clock(t0);
    let clock_reader = Arc::clone(&clock);
    let clock64 = make_monotonic_clock64(t0);
    let probe_clock64 = reanchorable_probe_clock64(Arc::clone(&clock_anchor));

    // ── 管线工厂：fake / real（VT 解码 + Metal 呈现）/ auto 降级 ──
    let backend_label: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let factory = {
        let label = Arc::clone(&backend_label);
        let mode = args.backend;
        Box::new(
            move |pcfg: &PipelineConfig| -> rc_types::Result<rc_pipeline::ControllerPipeline> {
                let mut hw_cfg = pcfg.clone();
                hw_cfg.prefer_hardware = true;
                match mode {
                    BackendMode::Fake => {
                        *label.lock().expect("label lock") = "fake".into();
                        fake_controller_stack(pcfg)
                    }
                    BackendMode::Real | BackendMode::Auto => match real_controller_stack(&hw_cfg) {
                        Ok((p, l)) => {
                            *label.lock().expect("label lock") = l.clone();
                            if mode == BackendMode::Auto {
                                eprintln!("rc-cli client: 后端 {l}（真后端优先）");
                            }
                            Ok(p)
                        }
                        Err(e) if mode == BackendMode::Auto => {
                            eprintln!("rc-cli client: 真后端不可用（{e}），降级假后端");
                            *label.lock().expect("label lock") = "fake(降级)".into();
                            fake_controller_stack(pcfg)
                        }
                        Err(e) => Err(e),
                    },
                }
            },
        )
    };

    // ── 组装客户端会话（纯客户端模式，不加载任何服务端/开发私钥）──
    let mut client = ClientSession::new_client_only(cfg, &server_cert, &args.server_name, clock)
        .map_err(|e| format!("client 会话构造失败: {e}"))?;
    client.set_clock64(Arc::clone(&clock64));
    client.set_probe_clock64(probe_clock64);
    let _ = client.set_reconnect(rc_session::ReconnectConfig {
        backoff_jitter_seed: rc_session::generate_session_id(),
        ..rc_session::ReconnectConfig::default()
    });
    client.set_pipeline_factory_for(factory);

    eprintln!(
        "client 连接中：{}（{}x{} @ {}fps，输入={}{}）",
        args.connect,
        args.resolution.width,
        args.resolution.height,
        args.fps,
        input_label(args.input_mode),
        args.reconnect_at
            .map(|d| format!("，{} 后断线演练重连", hum(&d)))
            .unwrap_or_default(),
    );

    client
        .connect_and_handshake()
        .map_err(|e| format!("connect/握手失败: {e}"))?;
    let backend = backend_label.lock().expect("label lock").clone();
    let negotiated = client.negotiated().expect("握手完成即有裁定值");
    eprintln!(
        "client 已连接：后端={backend}，裁定 {}x{} @ {}fps，session_id={session_id}",
        negotiated.width, negotiated.height, negotiated.fps,
    );

    // ── 剪贴板显式启用（CB1：Off 不调用 enable_clipboard）──
    match args.clipboard {
        ClipboardMode::Off => {}
        ClipboardMode::On => {
            if let Some(cb) = prebuilt_clipboard.take() {
                client.enable_clipboard(cb);
            }
        }
        ClipboardMode::Scripted => {
            client.enable_clipboard(Box::new(ScriptedClipboard::standard()));
        }
    }

    // ── 驱动循环（照 ClientSession::run 手工展开；见模块文档）──
    let duration = args.duration;
    let mut last_busy = true;
    let mut first_frame_us: Option<u64> = None;
    // 首帧的墙钟时刻（修复卡 C-3：fps 测量窗从首帧起算，与 first_frame_us
    // 同一拍捕获）。
    let mut first_frame_at: Option<Instant> = None;
    let mut reconnect_triggered = false;
    // 纪元判据（修复卡 C-1）：session_id 只在「全新重建」时变更——
    // Bye(Refresh)（on_bye_refresh 自增）与 resume 被拒降级（先自增再补
    // 全新 Hello）两处，是驱动器可见的最早重建信号。
    let mut epoch_sid = session_id;
    while client.state() != SessionState::Closed && t0.elapsed() < duration {
        match client.state() {
            SessionState::Streaming => {
                let now_us = (clock64)();
                client
                    .pump_probes(now_us)
                    .map_err(|e| format!("client 探测泵失败: {e}"))?;
                client
                    .start_bw_probe(now_us)
                    .map_err(|e| format!("client 带宽粗测发起失败: {e}"))?;
                let budget = if last_busy {
                    RUN_POLL_BUDGET
                } else {
                    RUN_IDLE_POLL_BUDGET
                };
                let r = client
                    .tick(budget, Instant::now())
                    .map_err(|e| format!("client 会话运行失败: {e}"))?;
                if r.closed.is_some() {
                    break; // Bye 已在 tick 内完成停机
                }
                last_busy = r.busy;
                // 首帧计时（口径：t0 = Endpoint 创建之前）。
                if first_frame_us.is_none() && client.pipeline().displayed() > 0 {
                    first_frame_at = Some(Instant::now());
                    first_frame_us =
                        Some(u64::try_from(t0.elapsed().as_micros()).unwrap_or(u64::MAX));
                }
                // --reconnect-at 到点主动断开传输层，触发 T17 退避重连。
                if let Some(at) = args.reconnect_at {
                    if !reconnect_triggered && t0.elapsed() >= at {
                        reconnect_triggered = true;
                        eprintln!(
                            "client 重连演练：{} 到点主动断开（T17 自动退避重连）",
                            hum(&at)
                        );
                        client.on_disconnected((clock64)());
                    }
                }
            }
            SessionState::Reconnecting => {
                let outcome = client
                    .tick_reconnect((clock64)())
                    .map_err(|e| format!("client 重连驱动失败: {e}"))?;
                match outcome {
                    ReconnectOutcome::Waiting { next_attempt_in_ms } => {
                        let nap =
                            Duration::from_millis(next_attempt_in_ms).min(RUN_RECONNECT_SLEEP);
                        std::thread::sleep(nap);
                    }
                    ReconnectOutcome::Resumed | ReconnectOutcome::Rebuilt => {
                        on_reconnect_clipboard(&mut client, &outcome);
                    }
                    ReconnectOutcome::Connecting | ReconnectOutcome::GaveUp => {}
                }
            }
            // Init/Connected/Detached 不是驱动循环可达态（client 不进 Detached）。
            _ => break,
        }
        // ── 纪元检测（修复卡 C-1）：会话重建即重锚会话钟。────────
        // 覆盖两类拍内迁移：Streaming 拍的 Bye(Refresh)（重锚后下一拍
        // tick_reconnect 的零退避 now>=0 立即成立）与 Reconnecting 拍的
        // resume 被拒降级（重锚发生在 Welcome(Rebuilt) 之前，重建后的
        // 看门狗 arm / 探测样本全部落在新纪元）。resume 命中（管线复用）
        // 不改会话号——不重锚，纪元延续，recovery_ms 才能跨断线测得。
        if client.session_id() != epoch_sid {
            epoch_sid = client.session_id();
            *clock_anchor.lock().expect("会话钟锚点锁") = Instant::now();
            eprintln!("client 会话重建：session_id={epoch_sid}，会话钟纪元归零");
        }
    }
    // ── 测量窗收口（修复卡 C-3，fps 口径两端一致）────────────────
    // 声明口径（report.rs / rc-loopback「fps 分母 = 测量时长、不含排空」）
    // 下，旧实现两头各偏一边：分母是自 t0 起算的 --duration（含建连/握手
    // 死区——首帧前无帧可上屏，只会线性压低 fps），分子却含 close() 排空
    // 期上屏的帧。对齐口径：分母 = 首帧时刻 → 收口时刻的实际窗长；分子 =
    // 窗口内上屏的帧（收口后才呈现的排空帧被剔除，见 drop_drain_frames）。
    // window_end_us 必须在 close() 之前读：排空期呈现的帧 presented_us
    // 严格晚于它（当前纪元单调），而窗口内的帧严格早于它。
    let window_close = Instant::now();
    let window_end_us = (clock_reader)();

    // 正常收尾：到时未收 Bye 则主动 Bye（S6 停机由会话层完成）。
    if client.state() != SessionState::Closed {
        client
            .close(ByeReason::Normal)
            .map_err(|e| format!("client 优雅关闭失败: {e}"))?;
    }

    // ── 报告组装（铁律 4：观测全部来自会话记账，组装不读钟——窗口
    //    收口量是驱动器（组合根）注入的观测，与 connect_to_first_frame
    //    同一模式）──
    let duration_us = measurement_duration_us(first_frame_at, window_close, duration);
    let mut obs = client.observations(duration_us, first_frame_us);
    let dropped_drain = drop_drain_frames(&mut obs.frames, window_end_us);
    if let Some(total) = obs.total_displayed.as_mut() {
        *total = total.saturating_sub(dropped_drain);
    }
    let snapshot = SessionConfigSnapshot {
        resolution: rc_types::Resolution::new(negotiated.width, negotiated.height),
        fps: negotiated.fps,
        duration_s: duration.as_secs_f64(),
        backend,
        connect_addr: args.connect,
        input_mode: input_label(args.input_mode),
    };
    let report = SessionReport::from_observations(&snapshot, &obs);

    // ── stderr 摘要（照 loopback 的完成行）──
    let gate = report.gate();
    eprintln!(
        "client 完成：Gate {}（首帧 {}ms，p50 {:.1}ms，p99 {:.1}ms，displayed {:.1}fps，输入单向 p50 {}ms，队列深度峰值 {}，重连恢复 {:?}）",
        if gate.passed { "通过" } else { "未通过" },
        match report.connect_to_first_frame_ms() {
            Some(ms) => format!("{ms:.0}"),
            None => "null".to_string(),
        },
        report.latency_p50_ms(),
        report.latency_p99_ms(),
        report.displayed_fps(),
        match report.input_one_way_p50_ms() {
            Some(ms) => format!("{ms:.2}"),
            None => "null".to_string(),
        },
        obs.max_reassembly_depth,
        obs.reconnect.recovery_ms,
    );
    for failure in &gate.failures {
        eprintln!("  失败项：{failure}");
    }

    write_report(args, &report.to_json())?;

    if gate.passed {
        Ok(ExitCode::SUCCESS)
    } else {
        Ok(ExitCode::FAILURE)
    }
}

/// fake 控制端栈：FakeDecoder + FakeRenderer（分辨率对齐裁定值）。
fn fake_controller_stack(
    pcfg: &PipelineConfig,
) -> rc_types::Result<rc_pipeline::ControllerPipeline> {
    let decoder = rc_decode::FakeDecoder::new(rc_decode::FakeDecoderConfig {
        resolution: pcfg.resolution,
        ..rc_decode::FakeDecoderConfig::default()
    })?;
    let renderer = rc_render::FakeRenderer::new(rc_render::FakeRendererConfig {
        size: (pcfg.resolution.width, pcfg.resolution.height),
        ..rc_render::FakeRendererConfig::default()
    })?;
    rc_pipeline::ControllerPipeline::with_backends(
        pcfg.clone(),
        Box::new(decoder),
        Box::new(renderer),
    )
}

/// 真后端 client 半链：VideoToolbox 解码 + Metal 呈现（会弹真窗口），
/// 任一降级报错。
fn real_controller_stack(
    hw_cfg: &PipelineConfig,
) -> rc_types::Result<(rc_pipeline::ControllerPipeline, String)> {
    let (decoder, dl) = rc_pipeline::select_decoder_labeled(hw_cfg)?;
    let (renderer, rl) = rc_pipeline::select_renderer_labeled(hw_cfg)?;
    if dl != "videotoolbox" || rl != "metal" {
        return Err(rc_types::Error::InvalidConfig(format!(
            "real 后端要求 videotoolbox+metal，实际 {dl}+{rl}"
        )));
    }
    let pipeline =
        rc_pipeline::ControllerPipeline::with_backends(hw_cfg.clone(), decoder, renderer)?;
    Ok((pipeline, format!("{dl}+{rl}")))
}

/// 构造真实平台剪贴板后端（仅在已注册平台提供者如 macOS 时可用）。
fn build_real_clipboard_backend() -> CliResult<Box<dyn ClipboardBackend>> {
    rc_session::create_system_clipboard().map_err(|e| format!("macOS 剪贴板后端初始化失败: {e}"))
}

/// L1：重连恢复或重建后仅重置剪贴板纪元态（保留原后端与累计 `ClipboardStats`）。
fn on_reconnect_clipboard(client: &mut ClientSession, outcome: &ReconnectOutcome) {
    if matches!(
        outcome,
        ReconnectOutcome::Resumed | ReconnectOutcome::Rebuilt
    ) {
        client.reset_clipboard_epoch();
    }
}

/// 输入模式的报告标签。
fn input_label(mode: InputMode) -> &'static str {
    match mode {
        InputMode::None => "none",
        InputMode::Scripted => "scripted",
        InputMode::Real => "real",
    }
}

/// 时长的人读形式（stderr 摘要用）。
fn hum(d: &Duration) -> String {
    format!("{}ms", d.as_millis())
}

/// 报告输出：`--report <path>` 写文件，`--report -` 或省略写 stdout（S1）。
fn write_report(args: &ClientArgs, json: &str) -> CliResult<()> {
    match args.report.as_deref() {
        Some(path) if path != Path::new("-") => fs::write(path, format!("{json}\n"))
            .map_err(|e| format!("无法写报告文件 {}: {e}", path.display())),
        _ => {
            println!("{json}");
            Ok(())
        }
    }
}

// ─────────────────────────────────────────────────────────────────
// 测试：驱动器侧纪元与 fps 口径机制的单元锁（离线，无网络、无会话）
// ─────────────────────────────────────────────────────────────────

#[cfg(test)]
#[path = "client_tests.rs"]
mod tests;
