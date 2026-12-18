use super::*;
use rc_encode::{Codec, FakeEncoder};

/// E1/E2：违反延迟红线的配置在构造期被拒，错误信息指明字段——
/// 校验发生在触碰任何 FFI 之前，无 GPU 也能跑。
#[cfg(target_os = "macos")]
#[test]
fn new_rejects_latency_violations_e1_e2() {
    let b_frames = VtEncoder::new(EncoderConfig {
        b_frames: 2,
        ..EncoderConfig::default()
    })
    .unwrap_err();
    assert!(
        matches!(&b_frames, Error::InvalidConfig(msg) if msg.contains("b_frames")),
        "E1：b_frames != 0 必须被拒，实际 {b_frames:?}"
    );

    let low_latency = VtEncoder::new(EncoderConfig {
        low_latency: false,
        ..EncoderConfig::default()
    })
    .unwrap_err();
    assert!(
        matches!(&low_latency, Error::InvalidConfig(msg) if msg.contains("low_latency")),
        "E2：low_latency = false 必须被拒，实际 {low_latency:?}"
    );

    let zero_fps = VtEncoder::new(EncoderConfig {
        fps: 0,
        ..EncoderConfig::default()
    })
    .unwrap_err();
    assert!(
        matches!(&zero_fps, Error::InvalidConfig(msg) if msg.contains("fps")),
        "fps = 0 必须被拒，实际 {zero_fps:?}"
    );
}

/// 本后端的支持范围：AV1（非 H.264/HEVC）与奇数分辨率在构造期被拒（同样不碰 FFI）。
#[cfg(target_os = "macos")]
#[test]
fn new_rejects_unsupported_codec_and_odd_resolution() {
    let av1 = VtEncoder::new(EncoderConfig {
        codec: Codec::Av1,
        ..EncoderConfig::default()
    })
    .unwrap_err();
    assert!(
        matches!(&av1, Error::InvalidConfig(msg) if msg.contains("av1") || msg.contains("H.264")),
        "AV1 超出本后端支持范围，实际 {av1:?}"
    );

    let odd = VtEncoder::new(EncoderConfig {
        resolution: rc_types::Resolution::new(1921, 1081),
        ..EncoderConfig::default()
    })
    .unwrap_err();
    assert!(
        matches!(&odd, Error::InvalidConfig(msg) if msg.contains("偶数")),
        "奇数分辨率（YUV 4:2:0 不支持）必须被拒，实际 {odd:?}"
    );
}

/// caps 声明与实现严格一致：硬件 H.264、Annex-B（输出侧确实做了
/// AVCC → Annex-B 重排）、High Profile（CABAC + 8×8 DCT，与会话 ProfileLevel 一致）。
#[test]
fn caps_declare_hardware_h264_annexb_high() {
    let caps = caps_for(&EncoderConfig::default());
    assert_eq!(caps.codec, Codec::H264);
    assert!(caps.hardware, "VideoToolbox 是硬件编码器");
    assert_eq!(
        caps.bitstream_format,
        BitstreamFormat::AnnexB,
        "caps 声明什么，解码端就按什么解析——输出侧重排后必须声明 Annex-B"
    );
    assert_eq!(caps.profiles, &[100], "profile idc 100 = High Profile");
}

/// AV1 非本后端硬件编码能力：绝不虚报 hardware=true 或 Annex-B，且分辨率上限为 0×0。
#[test]
fn caps_for_av1_does_not_claim_hardware_support() {
    let caps = caps_for(&EncoderConfig {
        codec: Codec::Av1,
        ..EncoderConfig::default()
    });
    assert_eq!(caps.codec, Codec::Av1);
    assert!(!caps.hardware, "VideoToolbox 不得虚报 AV1 硬件编码");
    assert_eq!(caps.bitstream_format, BitstreamFormat::Obu);
    assert_eq!(caps.max_resolution, Resolution::new(0, 0));
    assert!(caps.profiles.is_empty());
}

#[test]
fn content_adaptive_rate_controller_backs_off_on_small_dirty_and_attacks_instantly() {
    let cfg = EncoderConfig {
        codec: Codec::Hevc,
        resolution: Resolution::new(2560, 1662),
        fps: 60,
        bitrate_bps: 14_000_000,
        ..EncoderConfig::default()
    };
    let mut ctrl = ContentAdaptiveRateController::new(&cfg);
    assert_eq!(ctrl.active_bps(), 14_000_000);

    // 1) 无脏区信息（None）保持 100% ceiling，不误限流全帧压测
    for i in 0..30u32 {
        assert_eq!(ctrl.on_frame(None, i * 16_667, false), None);
    }
    assert_eq!(ctrl.active_bps(), 14_000_000);

    // 2) 连续小脏区（~2% 屏幕，如终端打字/光标）经过 600ms hold 与 500ms 冷却后回落（约 0.25× = 3.5M），
    //    不发生暴力 QP 抽搐，且显著低于 14M 天花板
    let small_dirty = Some(rc_types::Rect::new(0, 0, 360, 240));
    let mut ts = 500_000u32;
    for _ in 0..480 {
        ts = ts.wrapping_add(16_667);
        let _ = ctrl.on_frame(small_dirty, ts, false);
    }
    assert!(
        ctrl.active_bps() <= 4_200_000 && ctrl.active_bps() >= 2_500_000,
        "expected gentle backoff (~25% ceiling = 3.5M), got {}",
        ctrl.active_bps()
    );

    // 2b) 显式零变动 Rect(0,0,0,0) 与 None 严格区分：绝不触发 100% 满载尖峰，且稀疏低帧率（10fps）下温和收敛至 ~0.20× (2.8M)
    let zero_dirty = Some(rc_types::Rect::new(0, 0, 0, 0));
    for _ in 0..80 {
        ts = ts.wrapping_add(100_000); // 10fps VFR
        let _ = ctrl.on_frame(zero_dirty, ts, false);
    }
    assert!(
        ctrl.active_bps() <= 3_400_000 && ctrl.active_bps() >= 2_500_000,
        "zero-dirty sparse VFR must stay smoothly decayed (~20% ceiling = 2.8M), got {}",
        ctrl.active_bps()
    );

    // 3) 突然大幅拖动/滚动（脏区 > 20%）：单帧即时拉满至 14 Mbps
    ts = ts.wrapping_add(16_667);
    let full_dirty = Some(rc_types::Rect::new(0, 0, 2000, 1400));
    assert_eq!(ctrl.on_frame(full_dirty, ts, false), Some(14_000_000));
    assert_eq!(ctrl.active_bps(), 14_000_000);

    // 4) 衰减后外部拥塞下调上限（14M -> 10.5M）绝不把已衰减码率暴冲回 10.5M
    for _ in 0..480 {
        ts = ts.wrapping_add(16_667);
        let _ = ctrl.on_frame(small_dirty, ts, false);
    }
    let decayed = ctrl.active_bps();
    assert!(decayed <= 4_200_000);
    let (planned, need_vt) = ctrl.plan_ceiling_change(10_500_000);
    assert_eq!(planned, decayed);
    assert!(!need_vt);
    ctrl.commit_ceiling_change(10_500_000, planned);
    assert_eq!(ctrl.active_bps(), decayed);

    // 5) 外部上限压到比当前 active_bps 还低（1.5M）时立即钳制并下发
    let (clamped, need_vt_clamp) = ctrl.plan_ceiling_change(1_500_000);
    assert_eq!(clamped, 1_500_000);
    assert!(need_vt_clamp);
    ctrl.commit_ceiling_change(1_500_000, clamped);
    assert_eq!(ctrl.active_bps(), 1_500_000);

    // 6) 高刷 240fps 下 10 帧（41.7ms < 600ms hold）短暂停顿不得误触发衰减
    let hi_fps_cfg = EncoderConfig {
        codec: Codec::Hevc,
        resolution: Resolution::new(2464, 1600),
        fps: 240,
        bitrate_bps: 14_000_000,
        ..EncoderConfig::default()
    };
    let mut hi_ctrl = ContentAdaptiveRateController::new(&hi_fps_cfg);
    let mut hts = 0u32;
    for _ in 0..10 {
        hts = hts.wrapping_add(4_167);
        assert_eq!(hi_ctrl.on_frame(small_dirty, hts, false), None);
    }
    assert_eq!(hi_ctrl.active_bps(), 14_000_000);

    // 7) u32::MAX 时间戳饱和长会话下仍可通过帧数冷却兜底正常衰减
    for _ in 0..480 {
        let _ = hi_ctrl.on_frame(small_dirty, u32::MAX, false);
    }
    assert!(
        hi_ctrl.active_bps() <= 4_200_000,
        "expected saturated-ts fallback decay, got {}",
        hi_ctrl.active_bps()
    );

    // 8) >=20% 脏区（典型代码编辑器局部滚屏/面板切换）应单帧即时恢复 100% 满码率；
    // 且 allow_decay = false 时不触发向下衰减，仅放行即时拉升。
    let scroll_22_pct = Some(rc_types::Rect::new(0, 0, 1200, 740)); // ~22.5% of 2464x1600
    assert_eq!(
        hi_ctrl.on_frame_with_decay(scroll_22_pct, 1_000_000, false, false),
        Some(14_000_000)
    );
    assert_eq!(hi_ctrl.active_bps(), 14_000_000);
    for i in 0..120u32 {
        assert_eq!(
            hi_ctrl.on_frame_with_decay(small_dirty, 1_000_000 + (i + 1) * 16_667, false, false),
            None
        );
    }
    assert_eq!(hi_ctrl.active_bps(), 14_000_000);

    // 9) reset_manual_ceiling（手动切档）必须立即解除衰减锁定，将 active_bps 与 ceiling_bps 同步重置，
    //    且清除连续低变动计数（后续从头重新计时 600ms hold）。
    for i in 0..150u32 {
        let _ = hi_ctrl.on_frame(small_dirty, 10_000_000 + i * 16_667, false);
    }
    assert!(hi_ctrl.active_bps() < 14_000_000);
    hi_ctrl.reset_manual_ceiling(30_000_000);
    assert_eq!(hi_ctrl.ceiling_bps(), 30_000_000);
    assert_eq!(hi_ctrl.active_bps(), 30_000_000);
    // 刚手动切换后 5 帧（<12 帧 / <600ms）不得立刻衰减
    for i in 0..5u32 {
        assert_eq!(
            hi_ctrl.on_frame(small_dirty, 13_000_000 + i * 16_667, false),
            None
        );
    }
    assert_eq!(hi_ctrl.active_bps(), 30_000_000);

    // 10) plan_frame_change + commit_frame_change(false)：FFI 写入失败时绝不提交 active_bps 变更，防止状态脱节
    let mut ts_sync = 20_000_000u32;
    for _ in 0..100 {
        ts_sync = ts_sync.wrapping_add(16_667);
        let plan = hi_ctrl.plan_frame_change(small_dirty, ts_sync, false, true);
        if let Some(candidate) = plan.next_bps {
            assert!(candidate < 30_000_000);
            hi_ctrl.commit_frame_change(plan, false);
            assert_eq!(
                hi_ctrl.active_bps(),
                30_000_000,
                "FFI 失败时 active_bps 不得提前变更"
            );
            // 重试相同规划并在 FFI 成功时提交
            let retry_plan = hi_ctrl.plan_frame_change(small_dirty, ts_sync + 16_667, false, true);
            let next_bps = retry_plan.next_bps.expect("未提交失败后下次仍应规划衰减");
            hi_ctrl.commit_frame_change(retry_plan, true);
            assert_eq!(hi_ctrl.active_bps(), next_bps);
            break;
        }
        hi_ctrl.commit_frame_change(plan, true);
    }
}

#[cfg(target_os = "macos")]
#[test]
fn speed_over_quality_reflects_all_five_presets_explicitly() {
    for (preset, expected) in [
        (Preset::Fastest, true),
        (Preset::Fast, true),
        (Preset::Balanced, true),
        (Preset::HighQuality, false),
        (Preset::Slowest, false),
    ] {
        let h264 = EncoderConfig {
            codec: Codec::H264,
            preset,
            ..EncoderConfig::default()
        };
        let hevc = EncoderConfig {
            codec: Codec::Hevc,
            preset,
            ..EncoderConfig::default()
        };
        assert_eq!(speed_over_quality_for(&h264), expected, "H264 {preset:?}");
        assert_eq!(speed_over_quality_for(&hevc), expected, "HEVC {preset:?}");
    }
    let hevc_balanced = EncoderConfig {
        codec: Codec::Hevc,
        preset: Preset::Balanced,
        ..EncoderConfig::default()
    };
    let hevc_hq = EncoderConfig {
        codec: Codec::Hevc,
        preset: Preset::HighQuality,
        ..EncoderConfig::default()
    };
    assert!(speed_over_quality_for(&hevc_balanced));
    assert!(!speed_over_quality_for(&hevc_hq));
}

/// 与 FakeEncoder 的 trait 一致性对照：两条管线的码流形态一致
/// （Annex-B / H.264 / baseline），调用方可以无差别消费；
/// 唯一刻意的差别是硬件标志（软件假路径 vs VT 硬件路径）。
#[test]
fn caps_shape_matches_fake_encoder() {
    // 显式经 trait 调用：不依赖父模块的（平台门控）导入。
    let fake = rc_encode::Encoder::capabilities(
        &FakeEncoder::new(EncoderConfig::default()).expect("假编码器配置合法"),
    );
    let vt = caps_for(&EncoderConfig::default());
    assert_eq!(
        vt.bitstream_format, fake.bitstream_format,
        "两条管线必须同为 Annex-B（Annex-B 与 AVCC 不能混用）"
    );
    assert_eq!(vt.codec, fake.codec);
    assert!(fake.profiles.contains(&66));
    assert!(!fake.hardware, "假编码器是软件路径");
    assert!(vt.hardware, "VT 是硬件路径");
}

/// 真机测试：需要 macOS + 可用的 VideoToolbox 编码器（不依赖屏幕采集
/// 权限——输入是自建的像素缓冲）。
#[cfg(target_os = "macos")]
mod real_machine {
    use super::super::*;
    use rc_capture::{CapturedFrame, FrameTexture};
    use rc_types::{CaptureSeq, Timestamp};
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    /// 串行化真机测试：避免多个硬件编码会话并发争用媒体引擎、污染
    /// 全局 `latency_diag` 与延迟基线。
    static REAL_MACHINE_LOCK: Mutex<()> = Mutex::new(());

    /// T12 真机验收：验证 `kVTCompressionPropertyKey_RealTime` 确实生效。
    ///
    /// 方法（按任务卡注释）：编码 300 帧，统计从输入到输出的延迟分布；
    /// 未设标志时 VT 按文件转码优化，P50 会 > 30ms；设了应 < 12ms。
    /// 顺带抽检动态行为：首帧 IDR、`request_idr` 下一帧生效、码率可调。
    #[test]
    #[ignore = "requires macOS + 真实 VideoToolbox 编码器（真机延迟验收，T12）"]
    fn videotoolbox_realtime_flag_is_set() {
        let _serial = REAL_MACHINE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _ = crate::ffi::latency_diag::take();
        let mut encoder =
            VtEncoder::new(EncoderConfig::default()).expect("构造（含 E6 启动自检）必须成功");
        let buffer = crate::ffi::make_pixel_buffer(1920, 1080).expect("创建测试像素缓冲");

        let mut samples_ms: Vec<f64> = Vec::with_capacity(300);
        let mut keyframe_count = 0usize;
        // 按 60fps 节奏提交：与帧时间戳（16_667µs/帧）和会话
        // ExpectedFrameRate=60 一致——真实管线（SCK 采集 → 编码）就是
        // 这条节奏。背靠背 ~107fps 提交会让 PTS 谎报节奏、码控按 60fps
        // 误判，测得的是突发吞吐延迟而非稳态单帧延迟。
        let frame_period = Duration::from_nanos(16_666_667);
        let mut next_submit = Instant::now() + frame_period;
        for i in 0u32..300 {
            let ts = Timestamp(i * 16_667);
            let frame = CapturedFrame {
                texture: FrameTexture::CVPixelBuffer(buffer.as_opaque_ptr()),
                timestamp: ts,
                dirty: None,
                seq: CaptureSeq(u64::from(i)),
                is_repeat: false,
                resource_guard: None,
            };
            let started = Instant::now();
            let out = encoder
                .encode(&frame, false, Timestamp(ts.0.saturating_add(50_000)))
                .unwrap_or_else(|e| panic!("第 {i} 帧编码失败（预算 50ms）: {e}"));
            samples_ms.push(started.elapsed().as_secs_f64() * 1000.0);
            if out.is_keyframe {
                keyframe_count += 1;
            }
            // 睡到下一个 60fps 提交点（睡眠在采样之后，不污染延迟测量；
            // 偶发超睡由 next_submit 累计对齐吸收，超时则立即提交）。
            if let Some(sleep) = next_submit.checked_duration_since(Instant::now()) {
                std::thread::sleep(sleep);
            }
            next_submit += frame_period;

            if i == 0 {
                assert!(
                    out.is_keyframe,
                    "首个正式帧必须是 IDR（解码端依赖它建参考）"
                );
            }
            if i == 150 {
                encoder.request_idr();
                encoder
                    .set_bitrate(6_000_000)
                    .expect("动态码率调整必须成功");
            }
            if i == 151 {
                assert!(out.is_keyframe, "request_idr 后下一帧必须是关键帧");
            }
        }

        samples_ms.sort_by(|a, b| a.partial_cmp(b).expect("延迟样本均为有限值"));
        let p50 = samples_ms[samples_ms.len() / 2];
        let p95 = samples_ms[(samples_ms.len() * 95) / 100];
        // 真机诊断输出：验收数字直接可见（--ignored 运行时才打印）。
        eprintln!(
            "VideoToolbox 1080p 输入→输出延迟（300 帧）：P50 = {p50:.2}ms, P95 = {p95:.2}ms, min = {:.2}ms, max = {:.2}ms",
            samples_ms[0],
            samples_ms[samples_ms.len() - 1]
        );

        // —— 延迟分解（cfg(test) 探针，ffi::latency_diag）——
        // 若本次构造执行了 E6 自检（记录数多于正式帧数），跳过第 0 条 E6 帧；四段按最短对齐。
        let marks = crate::ffi::latency_diag::take();
        let total_marks = marks
            .submitted
            .len()
            .min(marks.callback.len())
            .min(marks.woken.len())
            .min(marks.returned.len());
        let start_idx = usize::from(total_marks > 300);
        let n = total_marks.saturating_sub(start_idx);
        let seg_ms = |a: std::time::Instant, b: std::time::Instant| {
            b.checked_duration_since(a)
                .unwrap_or_default()
                .as_secs_f64()
                * 1000.0
        };
        let mut vt_ms: Vec<f64> = Vec::with_capacity(n);
        let mut wake_ms: Vec<f64> = Vec::with_capacity(n);
        let mut extract_ms: Vec<f64> = Vec::with_capacity(n);
        for r in start_idx..(start_idx + n) {
            vt_ms.push(seg_ms(marks.submitted[r], marks.callback[r]));
            wake_ms.push(seg_ms(marks.callback[r], marks.woken[r]));
            extract_ms.push(seg_ms(marks.woken[r], marks.returned[r]));
        }
        let report = |name: &str, xs: &mut Vec<f64>| {
            if xs.is_empty() {
                return;
            }
            xs.sort_by(|a, b| a.partial_cmp(b).expect("延迟样本均为有限值"));
            eprintln!(
                "  {name}: P50 = {:.2}ms, P95 = {:.2}ms, min = {:.2}ms, max = {:.2}ms",
                xs[xs.len() / 2],
                xs[xs.len() * 95 / 100],
                xs[0],
                xs[xs.len() - 1]
            );
        };
        eprintln!(
            "  300 帧中关键帧 = {keyframe_count}（首帧 + request_idr@150 各 1，超出即语义异常）"
        );
        report("submit→callback（VT 内部）", &mut vt_ms);
        report("callback→唤醒（线程切换）", &mut wake_ms);
        report("唤醒→返回（提取+重排）", &mut extract_ms);
        // 相邻回调到达间隔：若 VT 以固定节拍投递输出，会在这里显形。
        let mut cadence_ms: Vec<f64> = Vec::with_capacity(n.saturating_sub(1));
        for r in (start_idx + 1)..(start_idx + n) {
            cadence_ms.push(seg_ms(marks.callback[r - 1], marks.callback[r]));
        }
        report("相邻 callback 间隔（投递节拍）", &mut cadence_ms);
        // 总延迟直方图（1ms 桶，>20ms 归并）：分布形态（单峰/双峰）可见。
        let mut hist: std::collections::BTreeMap<u64, usize> = std::collections::BTreeMap::new();
        for s in &samples_ms {
            *hist.entry((*s as u64).min(20)).or_default() += 1;
        }
        eprintln!("  总延迟直方图（1ms 桶，20 = ≥20ms 归并）：{hist:?}");
        assert!(
            p50 < 12.0,
            "输入→输出延迟 P50 = {p50:.2}ms ≥ 12ms：kVTCompressionPropertyKey_RealTime 可能未生效（未设时 P50 通常 > 30ms；本次 P95 = {p95:.2}ms）"
        );
    }

    /// E3 实证：`kVTCompressionPropertyKey_MaxFrameDelayCount = 0` 在本机
    /// 编码器上的原始设置结果。
    ///
    /// 构造路径只容忍「成功(0)」与 `kVTPropertyNotSupportedErr(-12900)`两种
    /// 结果（其余状态码 = 构造失败）。Apple Silicon 硬件 H.264 编码器对该
    /// 属性一律不支持的声明过去只有代码注释佐证——本测试把它变成真机上的
    /// 可观测事实：跑出任何第三种状态码都说明容忍范围写错了。零输出延迟
    /// 本身不依赖该属性设置成功：由结构保证（严格单帧在途 + 每次提交前
    /// 清空邮箱，见 ffi 模块 E3 注释），300 帧逐帧同步等待的延迟测试
    ///（`videotoolbox_realtime_flag_is_set`）隐式验证了这一点。
    #[test]
    #[ignore = "requires macOS + 真实 VideoToolbox 编码器（E3 属性实证，T12）"]
    fn max_frame_delay_property_status_on_this_device() {
        let _serial = REAL_MACHINE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut encoder = VtEncoder::new(EncoderConfig::default())
            .expect("构造（含 E6 自检：编码 + 解码验证）必须成功");
        let status = encoder
            .session
            .probe_max_frame_delay_zero_status()
            .expect("属性键常量自 macOS 10.8 起存在，不可能缺失");
        // 真机诊断输出：本机编码器对该属性的态度直接可见（--ignored 运行时打印）。
        eprintln!("MaxFrameDelayCount=0 在本机的原始 OSStatus = {status}");
        assert!(
            status == 0 || status == -12900,
            "E3 容忍范围外的结果：OSStatus {status}（0 = 设置成功，-12900 = \
             kVTPropertyNotSupportedErr；其它状态码必须让构造失败，不该被容忍）"
        );
    }

    /// 无限 GOP 真机回归：`gop_len = 0` 下连续 300 帧（首帧后全部
    /// `force_idr = false`）必须只产生 1 个 IDR（仅首帧），不自动周期性插
    /// 关键帧；随后显式 `force_idr = true` 仍可立即触发 IDR。
    #[test]
    #[ignore = "requires macOS + 真实 VideoToolbox 编码器（无限 GOP 真机回归）"]
    fn infinite_gop_emits_only_initial_and_forced_idr() {
        let _serial = REAL_MACHINE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let cfg = EncoderConfig {
            gop_len: 0,
            ..EncoderConfig::default()
        };
        let mut encoder = VtEncoder::new(cfg).expect("构造（含 E6 启动自检）必须成功");
        let buffer = crate::ffi::make_pixel_buffer(1920, 1080).expect("创建测试像素缓冲");

        let mut idr_indices: Vec<u32> = Vec::new();
        for i in 0u32..300 {
            let ts = Timestamp(i * 16_667);
            let frame = CapturedFrame {
                texture: FrameTexture::CVPixelBuffer(buffer.as_opaque_ptr()),
                timestamp: ts,
                dirty: None,
                seq: CaptureSeq(u64::from(i)),
                is_repeat: false,
                resource_guard: None,
            };
            let out = encoder
                .encode(&frame, false, Timestamp(ts.0.saturating_add(50_000)))
                .unwrap_or_else(|e| panic!("第 {i} 帧编码失败: {e}"));
            if out.is_keyframe {
                idr_indices.push(i);
            }
        }

        let ts_forced = Timestamp(300 * 16_667);
        let forced_frame = CapturedFrame {
            texture: FrameTexture::CVPixelBuffer(buffer.as_opaque_ptr()),
            timestamp: ts_forced,
            dirty: None,
            seq: CaptureSeq(300),
            is_repeat: false,
            resource_guard: None,
        };
        let forced_out = encoder
            .encode(
                &forced_frame,
                true,
                Timestamp(ts_forced.0.saturating_add(50_000)),
            )
            .expect("第 300 帧显式 force_idr 编码必须成功");

        eprintln!(
            "无限 GOP 300 帧真机回归：IDR 数量 = {}（帧号 {idr_indices:?}），第 300 帧 force_idr = {}",
            idr_indices.len(),
            forced_out.is_keyframe
        );
        assert_eq!(
            idr_indices,
            vec![0],
            "gop_len=0（无限 GOP）300 帧内不应自动插入关键帧，仅首帧应为 IDR"
        );
        assert!(
            forced_out.is_keyframe,
            "显式 force_idr=true 必须立即触发 IDR"
        );
    }

    #[test]
    #[ignore = "requires macOS + 真实 VideoToolbox 编码器（运行期 dlsym 与动态 MinAllowedFrameQP 验证）"]
    fn min_allowed_frame_qp_and_spatial_aq_runtime_status_on_this_device() {
        let _serial = REAL_MACHINE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        for (codec, w, h, fps, expect_llrc) in [
            (rc_encode::Codec::Hevc, 3024u32, 1964u32, 120u32, false),
            (rc_encode::Codec::Hevc, 1920, 1080, 60, true),
            (rc_encode::Codec::H264, 1920, 1080, 60, true),
        ] {
            let mut enc = VtEncoder::new(EncoderConfig {
                codec,
                resolution: Resolution::new(w, h),
                fps,
                bitrate_bps: 14_000_000,
                ..EncoderConfig::default()
            })
            .expect("VtEncoder::new");
            let st_14m = enc
                .session
                .debug_set_min_allowed_frame_qp_status(14_000_000);
            let st_60m = enc
                .session
                .debug_set_min_allowed_frame_qp_status(60_000_000);
            let st_back = enc
                .session
                .debug_set_min_allowed_frame_qp_status(14_000_000);
            let st_saqp = if !expect_llrc {
                enc.session.debug_disable_spatial_adaptive_qp_status()
            } else {
                None
            };
            eprintln!(
                "VT runtime status ({codec:?} {w}x{h}@{fps}, llrc={expect_llrc}): MinQP 14M={st_14m:?} -> 60M={st_60m:?} -> 14M={st_back:?}, SAQP_dis={st_saqp:?}"
            );
            assert_eq!(st_14m, Some(0));
            assert_eq!(st_60m, Some(0));
            assert_eq!(st_back, Some(0));
            if !expect_llrc && crate::ffi::optional_spatial_adaptive_qp_level_key().is_some() {
                assert_eq!(st_saqp, Some(0));
            }
            enc.set_bitrate(60_000_000).expect("set_bitrate 60M");
            enc.set_bitrate(14_000_000).expect("set_bitrate 14M");
        }
    }

    /// 2-deep 流水线编码真机回归：验证 `supports_pipelined_encode`、双帧在途、
    /// `resource_guard` 在提取后释放、以及 FIFO 输出顺序与首帧 IDR。
    #[test]
    #[ignore = "requires macOS + 真实 VideoToolbox 编码器（2-deep 流水线真机验证）"]
    fn pipelined_encode_2deep_preserves_order_and_drops_guards() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        struct GuardDropCounter(Arc<AtomicUsize>);
        impl Drop for GuardDropCounter {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }

        let _serial = REAL_MACHINE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut encoder = VtEncoder::new(EncoderConfig::default()).expect("构造 VtEncoder");
        assert!(encoder.supports_pipelined_encode());
        assert_eq!(encoder.in_flight_count(), 0);

        let buffer = crate::ffi::make_pixel_buffer(1920, 1080).expect("创建测试像素缓冲");
        let drops = Arc::new(AtomicUsize::new(0));

        for seq in 0u64..2 {
            let ts = Timestamp((seq as u32) * 16_667);
            let frame = CapturedFrame {
                texture: FrameTexture::CVPixelBuffer(buffer.as_opaque_ptr()),
                timestamp: ts,
                dirty: None,
                seq: CaptureSeq(seq),
                is_repeat: false,
                resource_guard: Some(Arc::new(GuardDropCounter(Arc::clone(&drops)))),
            };
            encoder
                .submit_encode(seq + 100, &frame, false, Timestamp(ts.0 + 100_000))
                .expect("submit_encode 应成功");
            drop(frame);
        }
        assert_eq!(encoder.in_flight_count(), 2);
        assert_eq!(
            drops.load(Ordering::SeqCst),
            0,
            "在途期间 resource_guard 必须保持存活"
        );

        // 第 3 帧在途满 2 时必须被拒（铁律 1）。
        let extra = CapturedFrame {
            texture: FrameTexture::CVPixelBuffer(buffer.as_opaque_ptr()),
            timestamp: Timestamp(50_000),
            dirty: None,
            seq: CaptureSeq(2),
            is_repeat: false,
            resource_guard: None,
        };
        assert!(
            encoder
                .submit_encode(102, &extra, false, Timestamp(150_000))
                .is_err(),
            "超过 2-deep 上限必须拒绝提交"
        );

        let (first_tok, first_frame) = encoder
            .recv_encoded(Duration::from_secs(1))
            .expect("recv 1")
            .expect("first frame ready");
        let first_frame = first_frame.expect("first frame ok");
        assert_eq!(first_tok, 100);
        assert!(first_frame.is_keyframe, "首个正式帧必须是 IDR");
        assert_eq!(encoder.in_flight_count(), 1);
        assert_eq!(drops.load(Ordering::SeqCst), 1);

        let (second_tok, second_frame) = encoder
            .recv_encoded(Duration::from_secs(1))
            .expect("recv 2")
            .expect("second frame ready");
        let second_frame = second_frame.expect("second frame ok");
        assert_eq!(second_tok, 101);
        assert!(!second_frame.is_keyframe, "第二帧应为 P 帧");
        assert_eq!(encoder.in_flight_count(), 0);
        assert_eq!(drops.load(Ordering::SeqCst), 2);
    }
}

#[cfg(target_os = "macos")]
mod e6_cache_tests {
    use super::super::*;

    #[test]
    fn e6_cache_key_distinguishes_llrc_profile_and_resolution() {
        let h264_60 = EncoderConfig {
            codec: rc_encode::Codec::H264,
            resolution: Resolution::new(1920, 1080),
            fps: 60,
            ..EncoderConfig::default()
        };
        let h264_120 = EncoderConfig {
            fps: 120,
            ..h264_60
        };
        let hevc_60 = EncoderConfig {
            codec: rc_encode::Codec::Hevc,
            ..h264_60
        };
        let hevc_120 = EncoderConfig {
            fps: 120,
            ..hevc_60
        };
        let hevc_4k_120 = EncoderConfig {
            resolution: Resolution::new(3840, 2160),
            ..hevc_120
        };

        let h264_hq = EncoderConfig {
            preset: Preset::HighQuality,
            ..h264_60
        };
        let hevc_hq = EncoderConfig {
            preset: Preset::HighQuality,
            ..hevc_120
        };
        let hevc_fastest = EncoderConfig {
            preset: Preset::Fastest,
            ..hevc_120
        };

        assert_ne!(e6_cache_key(&h264_60), e6_cache_key(&h264_120));
        assert_ne!(e6_cache_key(&h264_60), e6_cache_key(&h264_hq));
        assert_ne!(e6_cache_key(&hevc_60), e6_cache_key(&hevc_120));
        assert_eq!(e6_cache_key(&hevc_120), e6_cache_key(&hevc_fastest));
        assert_ne!(e6_cache_key(&hevc_120), e6_cache_key(&hevc_hq));
        assert_ne!(e6_cache_key(&hevc_120), e6_cache_key(&hevc_4k_120));
        assert_ne!(e6_cache_key(&h264_120), e6_cache_key(&hevc_120));
    }

    #[test]
    fn validate_supported_respects_per_codec_resolution_caps() {
        let cfg_h264_5k = EncoderConfig {
            codec: rc_encode::Codec::H264,
            resolution: Resolution::new(5120, 2880),
            fps: 60,
            ..EncoderConfig::default()
        };
        let err =
            validate_supported(&cfg_h264_5k).expect_err("H.264 超过 4096x4096 应在构造前被拒");
        assert!(matches!(err, Error::InvalidConfig(_)));

        let cfg_hevc_5k = EncoderConfig {
            codec: rc_encode::Codec::Hevc,
            resolution: Resolution::new(5120, 2880),
            fps: 60,
            ..EncoderConfig::default()
        };
        assert!(
            validate_supported(&cfg_hevc_5k).is_ok(),
            "HEVC 应放行 5K Studio Display (5120x2880)"
        );

        let cfg_hevc_over_8k = EncoderConfig {
            codec: rc_encode::Codec::Hevc,
            resolution: Resolution::new(8194, 4320),
            fps: 60,
            ..EncoderConfig::default()
        };
        assert!(matches!(
            validate_supported(&cfg_hevc_over_8k),
            Err(Error::InvalidConfig(_))
        ));

        // 公开只读查询 max_resolution_for 与内部 caps_for 严格一致
        for codec in [
            rc_encode::Codec::H264,
            rc_encode::Codec::Hevc,
            rc_encode::Codec::Av1,
        ] {
            let probe_cfg = EncoderConfig {
                codec,
                ..EncoderConfig::default()
            };
            assert_eq!(
                max_resolution_for(codec),
                caps_for(&probe_cfg).max_resolution
            );
        }
        assert_eq!(
            max_resolution_for(rc_encode::Codec::H264),
            Resolution::new(4096, 4096)
        );
        assert_eq!(
            max_resolution_for(rc_encode::Codec::Hevc),
            Resolution::new(8192, 4320)
        );
        assert_eq!(
            max_resolution_for(rc_encode::Codec::Av1),
            Resolution::new(0, 0)
        );
    }

    #[test]
    fn motion_adaptive_qp_boosts_on_sustained_motion_and_snaps_back_in_one_frame() {
        let cfg = EncoderConfig {
            resolution: Resolution::new(1920, 1080),
            bitrate_bps: 30_000_000, // base MinAllowedFrameQP = 21 (> 14M)
            ..EncoderConfig::default()
        };
        let mut ctrl = MotionAdaptiveQpController::new(&cfg);
        assert_eq!(ctrl.active_offset(), 0);
        assert_eq!(ctrl.target_qp(), 21);

        let large_dirty = Some(rc_types::Rect::new(0, 0, 1920, 400)); // ~37% >= 30%
        let mid_dirty = Some(rc_types::Rect::new(0, 0, 1920, 216)); // 20% ∈ [15%, 30%)
        let calm_dirty = Some(rc_types::Rect::new(0, 0, 200, 100)); // ~1% < 15%

        // 前 3 帧大面积运动尚未达到 4 帧阈值，保持 +0
        for i in 0..3 {
            let plan = ctrl.plan_frame(large_dirty, false);
            assert_eq!(plan.target_qp, None, "第 {i} 帧不应提前升 QP");
            ctrl.commit_frame(plan, true);
            assert_eq!(ctrl.active_offset(), 0);
        }

        // 第 4 帧大面积运动达标 -> 上浮 +3 (21 -> 24)
        let plan4 = ctrl.plan_frame(large_dirty, false);
        assert_eq!(plan4.target_qp, Some(24));
        // 若 FFI 写入失败（applied=false），active_offset 不得脱节漂移
        ctrl.commit_frame(plan4, false);
        assert_eq!(ctrl.active_offset(), 0);

        // 下一次重算成功后真正落盘 +3
        let plan_ok = ctrl.plan_frame(large_dirty, false);
        assert_eq!(plan_ok.target_qp, Some(24));
        ctrl.commit_frame(plan_ok, true);
        assert_eq!(ctrl.active_offset(), 3);
        assert_eq!(ctrl.target_qp(), 24);

        // 中等运动 [0.15, 0.30) 滞回带内保持 +3，不频繁来回切换
        let plan_mid = ctrl.plan_frame(mid_dirty, false);
        assert_eq!(plan_mid.target_qp, None);
        ctrl.commit_frame(plan_mid, true);
        assert_eq!(ctrl.active_offset(), 3);

        // 冷静小脏区 (< 0.15) 1 帧立刻回退 +0 (24 -> 21)
        let plan_calm = ctrl.plan_frame(calm_dirty, false);
        assert_eq!(plan_calm.target_qp, Some(21));
        ctrl.commit_frame(plan_calm, true);
        assert_eq!(ctrl.active_offset(), 0);
        assert_eq!(ctrl.target_qp(), 21);

        // 再次连击 4 帧 `None`（视为 1.0 全屏运动）触发 +3，随后 `force_idr` 1 帧归零
        for _ in 0..4 {
            let p = ctrl.plan_frame(None, false);
            ctrl.commit_frame(p, true);
        }
        assert_eq!(ctrl.active_offset(), 3);
        assert_eq!(ctrl.preview_target_qp_for_ceiling(60_000_000), 19);
        assert_eq!(ctrl.preview_target_qp_for_ceiling(14_000_000), 24);
        let plan_idr = ctrl.plan_frame(None, true);
        assert_eq!(plan_idr.target_qp, Some(21));
        ctrl.commit_frame(plan_idr, true);
        assert_eq!(ctrl.active_offset(), 0);

        // 码率 <= 14 Mbps 时即使连续大运动也绝不上浮 QP
        ctrl.sync_ceiling(14_000_000);
        for _ in 0..8 {
            let p = ctrl.plan_frame(None, false);
            assert_eq!(p.target_qp, None);
            ctrl.commit_frame(p, true);
            assert_eq!(ctrl.active_offset(), 0);
        }
    }

    #[test]
    fn dynamic_motion_qp_is_disabled_for_high_refresh_or_in_flight_pipeline() {
        assert!(allow_dynamic_motion_qp(60, 0));
        assert!(allow_dynamic_motion_qp(30, 0));
        assert!(!allow_dynamic_motion_qp(60, 1));
        assert!(!allow_dynamic_motion_qp(60, 2));
        assert!(!allow_dynamic_motion_qp(90, 0));
        assert!(!allow_dynamic_motion_qp(120, 0));
        assert!(!allow_dynamic_motion_qp(120, 3));
    }

    #[test]
    fn full_screen_motion_resets_low_demand_streak_even_when_decay_is_gated() {
        let cfg = EncoderConfig {
            codec: rc_encode::Codec::Hevc,
            resolution: Resolution::new(1920, 1080),
            fps: 120,
            bitrate_bps: 20_000_000,
            ..EncoderConfig::default()
        };
        let mut ctrl = ContentAdaptiveRateController::new(&cfg);
        let small = Some(rc_types::Rect::new(0, 0, 16, 16));
        let full = None;

        // 11 帧低变动累积（未达 12 帧触发衰减），总时长超过 600ms。
        for i in 0..11u32 {
            let plan = ctrl.plan_frame_change(small, i * 100_000, false, true);
            assert_eq!(plan.next_bps, None);
            ctrl.commit_frame_change(plan, true);
        }

        // 在途满载期间（allow_decay = false）发生全屏运动，必须清空 low_demand_streak。
        let motion_plan = ctrl.plan_frame_change(full, 1_100_000, false, false);
        assert_eq!(motion_plan.next_bps, None);
        ctrl.commit_frame_change(motion_plan, true);

        // 随后首帧低变动（即使 allow_decay = true）绝不能立刻穿透 600ms/12 帧保持窗触发衰减。
        let after_motion = ctrl.plan_frame_change(small, 1_200_000, false, true);
        assert_eq!(
            after_motion.next_bps, None,
            "全屏运动（即使 in_flight>0）必须重置低变动累积，不得在下帧立刻衰减"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn ave_boost_refresh_frame_limit_tracks_expected_fps_cliff_margin() {
        // 阶梯首位 99_999 -> 3 * 99_999 - 2_000 = 297_997 帧（120fps 连续 ~41.4 分钟）
        assert_eq!(
            crate::ffi::boost_refresh_frame_limit(99_999, 120),
            Some(297_997)
        );
        assert_eq!(
            crate::ffi::boost_refresh_frame_limit(99_999, 60),
            Some(297_997)
        );
        // 回退至 1_000 -> 3 * 1_000 - 2_000 = 1_000 帧
        assert_eq!(
            crate::ffi::boost_refresh_frame_limit(1_000, 60),
            Some(1_000)
        );
        // 未高于标称帧率（含 LLRC=true 或 fps==0 防御夹紧至 1）-> None（无需刷新）
        assert_eq!(crate::ffi::boost_refresh_frame_limit(60, 60), None);
        assert_eq!(crate::ffi::boost_refresh_frame_limit(120, 120), None);
        assert_eq!(crate::ffi::boost_refresh_frame_limit(1, 0), None);
        // 阶梯严格降序且全部大于常见刷新率
        assert!(crate::ffi::VT_AVE_BOOST_EXPECTED_FPS_LADDER
            .windows(2)
            .all(|w| w[0] > w[1]));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn deferred_bitrate_update_policy_respects_idle_deadline_and_single_retry() {
        let t0 = Instant::now();
        let pending = PendingBitrateUpdate {
            bps: 24_000_000,
            manual: false,
            queued_at: t0,
            deferred_frames: 0,
            retried_after_err: false,
        };
        // 1) in_flight == 0 始终立刻落盘（含 recv_encoded 路径 allow_deadline_force=false）
        assert!(should_flush_pending_bitrate(pending, 0, t0, false));
        assert!(!should_request_idle_drain_for_bitrate(pending, 0, t0));
        // 2) in_flight > 0 且未到上限：延迟推迟，不阻塞 AVE
        assert!(!should_flush_pending_bitrate(pending, 1, t0, true));
        assert!(!should_request_idle_drain_for_bitrate(pending, 1, t0));
        // 3) recv_encoded 路径即使到达帧数/时长上限也不得在 in_flight > 0 时强刷
        let overdue = PendingBitrateUpdate {
            deferred_frames: MAX_DEFERRED_BITRATE_FRAMES,
            ..pending
        };
        assert!(!should_flush_pending_bitrate(overdue, 1, t0, false));
        // 4) submit_encode 路径到达帧数上限（12 帧）或 100ms 上限时触发排空/兜底落盘，防饥饿
        assert!(should_flush_pending_bitrate(overdue, 1, t0, true));
        assert!(should_request_idle_drain_for_bitrate(overdue, 1, t0));
        assert!(should_flush_pending_bitrate(
            pending,
            1,
            t0 + MAX_DEFERRED_BITRATE_AGE,
            true
        ));
        assert!(should_request_idle_drain_for_bitrate(
            pending,
            1,
            t0 + MAX_DEFERRED_BITRATE_AGE
        ));
        // 5) 手动切码率（manual=true）：严禁在 in_flight > 0 强刷，立即请求短排空至 in_flight == 0 落盘
        let manual_pending = PendingBitrateUpdate {
            manual: true,
            deferred_frames: MAX_DEFERRED_BITRATE_FRAMES,
            ..pending
        };
        assert!(!should_flush_pending_bitrate(
            manual_pending,
            1,
            t0 + MAX_DEFERRED_BITRATE_AGE,
            true
        ));
        assert!(should_request_idle_drain_for_bitrate(manual_pending, 1, t0));
        assert!(should_flush_pending_bitrate(manual_pending, 0, t0, false));
        assert!(!should_request_idle_drain_for_bitrate(
            manual_pending,
            0,
            t0
        ));
        // 6) FFI 失败后的单次兜底重试仅在 in_flight == 0 间隙执行且不再阻塞提交
        let retry_pending = PendingBitrateUpdate {
            deferred_frames: MAX_DEFERRED_BITRATE_FRAMES,
            retried_after_err: true,
            ..pending
        };
        assert!(!should_flush_pending_bitrate(
            retry_pending,
            1,
            t0 + MAX_DEFERRED_BITRATE_AGE,
            true
        ));
        assert!(!should_request_idle_drain_for_bitrate(
            retry_pending,
            1,
            t0 + MAX_DEFERRED_BITRATE_AGE
        ));
        assert!(should_flush_pending_bitrate(retry_pending, 0, t0, false));

        // 7) 内容自适应上浮码率在连续 120fps 满载（in_flight > 0）下最多推迟 12 帧即强制回拉，杜绝永久卡死低码率
        assert!(should_apply_adaptive_attack(0, 0));
        assert!(!should_apply_adaptive_attack(1, 0));
        assert!(!should_apply_adaptive_attack(
            2,
            MAX_DEFERRED_BITRATE_FRAMES - 1
        ));
        assert!(should_apply_adaptive_attack(2, MAX_DEFERRED_BITRATE_FRAMES));
    }

    #[test]
    fn rate_and_motion_controllers_track_dynamic_window_resolution_updates() {
        let cfg = EncoderConfig {
            codec: rc_encode::Codec::H264,
            resolution: Resolution::new(400, 300),
            fps: 60,
            bitrate_bps: 30_000_000,
            ..EncoderConfig::default()
        };
        let mut rate = ContentAdaptiveRateController::new(&cfg);
        let mut motion = MotionAdaptiveQpController::new(&cfg);

        // Small initial window (400x300 = 120k px) clamps to H.264 minimum floor (1.2 Mbps).
        assert_eq!(rate.crisp_text_floor_bps(), 1_200_000);

        // After resizing window to 2560x1440 (3.686M px), floor tracks upward to ~3.686 Mbps.
        let resized = Resolution::new(2560, 1440);
        rate.update_resolution(resized);
        motion.update_resolution(resized);
        assert_eq!(rate.crisp_text_floor_bps(), 3_686_400);

        // A 400x300 dirty rect is 100% of original window, but only ~3.25% of 2560x1440 -> must NOT trigger motion QP boost.
        let small_for_resized = Some(rc_types::Rect::new(0, 0, 400, 300));
        for _ in 0..8 {
            let plan = motion.plan_frame(small_for_resized, false);
            motion.commit_frame(plan, true);
        }
        assert_eq!(motion.active_offset(), 0);

        // Shrinking back to 640x480 drops floor back to 1.2 Mbps and makes 400x300 (>30%) trigger boost.
        let shrunk = Resolution::new(640, 480);
        rate.update_resolution(shrunk);
        motion.update_resolution(shrunk);
        assert_eq!(rate.crisp_text_floor_bps(), 1_200_000);
        for _ in 0..4 {
            let plan = motion.plan_frame(small_for_resized, false);
            motion.commit_frame(plan, true);
        }
        assert_eq!(motion.active_offset(), 3);
    }
}

#[test]
fn supports_hardware_hevc_encode_is_idempotent_across_calls() {
    let first = crate::supports_hardware_hevc_encode();
    let second = crate::supports_hardware_hevc_encode();
    assert_eq!(first, second);
    #[cfg(not(target_os = "macos"))]
    assert!(!first);
}

#[test]
fn encode_budget_and_done_ts_handle_u32_wraparound() {
    let capture_ts = rc_types::Timestamp(u32::MAX - 10_000);
    let deadline_ts = rc_types::Timestamp(capture_ts.0.wrapping_add(22_000));
    assert_eq!(capture_ts.wrapping_budget_us(deadline_ts), 22_000);
    // 过期截止（跨回绕倒退）预算归 0
    let expired_ts = rc_types::Timestamp(u32::MAX - 15_000);
    assert_eq!(capture_ts.wrapping_budget_us(expired_ts), 0);
    // encode_done_ts 按模 2^32 推进不饱和
    let done_ts = rc_types::Timestamp(capture_ts.0.wrapping_add(15_000));
    assert_eq!(done_ts, rc_types::Timestamp(4_999));
}
