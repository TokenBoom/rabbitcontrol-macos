//! 动态单应用窗口编码器构造入口与 E6 自检隔离缓存单测（红队 M-P1-1）。

#[cfg(target_os = "macos")]
use super::*;
#[cfg(target_os = "macos")]
use rc_encode::{Codec, Encoder, EncoderConfig, Preset};
#[cfg(target_os = "macos")]
use rc_types::{Error, Resolution};

#[cfg(target_os = "macos")]
static E6_TEST_GUARD: Mutex<()> = Mutex::new(());

#[cfg(target_os = "macos")]
fn lock_e6_test_guard() -> std::sync::MutexGuard<'static, ()> {
    E6_TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(target_os = "macos")]
fn snapshot_fullscreen_cache_keys() -> Vec<E6CacheKey> {
    let cache = E6_VERIFIED_KEYS.get_or_init(|| Mutex::new(Vec::new()));
    cache.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// `new_for_window` 同样在触碰任何 FFI 前严格执行 E1/E2/编解码/偶分辨率校验。
#[cfg(target_os = "macos")]
#[test]
fn new_for_window_rejects_invalid_configs_before_ffi() {
    let b_frames = VtEncoder::new_for_window(EncoderConfig {
        b_frames: 1,
        ..EncoderConfig::default()
    })
    .unwrap_err();
    assert!(matches!(&b_frames, Error::InvalidConfig(msg) if msg.contains("b_frames")));

    let low_latency = VtEncoder::new_for_window(EncoderConfig {
        low_latency: false,
        ..EncoderConfig::default()
    })
    .unwrap_err();
    assert!(matches!(&low_latency, Error::InvalidConfig(msg) if msg.contains("low_latency")));

    let av1 = VtEncoder::new_for_window(EncoderConfig {
        codec: Codec::Av1,
        ..EncoderConfig::default()
    })
    .unwrap_err();
    assert!(matches!(&av1, Error::InvalidConfig(_)));

    let odd = VtEncoder::new_for_window(EncoderConfig {
        resolution: Resolution::new(843, 611),
        ..EncoderConfig::default()
    })
    .unwrap_err();
    assert!(matches!(&odd, Error::InvalidConfig(msg) if msg.contains("偶数")));
}

/// 动态窗口配置档键按 `(codec, high_profile, llrc, speed_over_quality)` 精确区分，
/// 且对任意同规格动态宽高保持一致。
#[cfg(target_os = "macos")]
#[test]
fn e6_profile_key_ignores_window_size_but_distinguishes_encoder_profile() {
    let win_a = EncoderConfig {
        codec: Codec::H264,
        resolution: Resolution::new(842, 610),
        fps: 60,
        preset: Preset::Balanced,
        ..EncoderConfig::default()
    };
    let win_b = EncoderConfig {
        resolution: Resolution::new(1124, 738),
        ..win_a
    };
    assert_eq!(e6_profile_key(&win_a), e6_profile_key(&win_b));

    let hevc = EncoderConfig {
        codec: Codec::Hevc,
        ..win_a
    };
    assert_ne!(e6_profile_key(&win_a), e6_profile_key(&hevc));

    let high_quality = EncoderConfig {
        preset: Preset::HighQuality,
        ..win_a
    };
    assert_ne!(e6_profile_key(&win_a), e6_profile_key(&high_quality));

    // 120fps 关闭 LLRC，与 60fps LLRC 配置档必须严格区分。
    let hi_fps = EncoderConfig { fps: 120, ..win_a };
    assert_ne!(e6_profile_key(&win_a), e6_profile_key(&hi_fps));
}

/// 全屏缓存已有同 `(codec, high_profile, llrc, speed_over_quality)` 验证记录时，
/// 动态窗口任意偶尺寸直接命中跳过自检，且不污染全屏 `E6_VERIFIED_KEYS`。
#[cfg(target_os = "macos")]
#[test]
fn fullscreen_e6_entry_warms_window_profile_without_mutating_fullscreen_cache() {
    let _guard = lock_e6_test_guard();
    let fs_cfg = EncoderConfig {
        codec: Codec::Hevc,
        resolution: Resolution::new(1920, 1080),
        fps: 60,
        preset: Preset::HighQuality,
        ..EncoderConfig::default()
    };
    let fs_key = e6_cache_key(&fs_cfg);
    e6_cache_insert(fs_key);
    let before = snapshot_fullscreen_cache_keys();

    let win_cfg = EncoderConfig {
        resolution: Resolution::new(736, 512),
        ..fs_cfg
    };
    assert!(
        e6_window_profile_verified(e6_profile_key(&win_cfg)),
        "全屏同配置档已验证时动态窗口必须直接命中跳过 E6 自检"
    );
    let diff_preset = EncoderConfig {
        preset: Preset::Fast,
        ..win_cfg
    };
    assert_ne!(e6_profile_key(&win_cfg), e6_profile_key(&diff_preset));
    assert_eq!(
        snapshot_fullscreen_cache_keys(),
        before,
        "查询窗口配置档绝不得修改全屏 E6_VERIFIED_KEYS"
    );
}

/// 大量动态窗口尺寸构造（模拟拖拽每 75ms 变化）绝不向 `E6_VERIFIED_KEYS` 写入任何条目，
/// 不会挤出全屏 64 个常用分辨率槽位（红队 M-P1-1）。
#[cfg(target_os = "macos")]
#[test]
fn new_for_window_never_pollutes_or_evicts_fullscreen_e6_cache() {
    let _guard = lock_e6_test_guard();
    // 预先填满全屏缓存的哨兵分辨率条目，确保随后动态窗口构造绝不会将其挤出。
    let sentinel_cfg = EncoderConfig {
        codec: Codec::H264,
        resolution: Resolution::new(2560, 1440),
        fps: 60,
        preset: Preset::Fast,
        ..EncoderConfig::default()
    };
    let sentinel_key = e6_cache_key(&sentinel_cfg);
    e6_cache_insert(sentinel_key);
    let before = snapshot_fullscreen_cache_keys();

    // 连续构造多组不同动态窗口分辨率（含小弹窗 128x128 与拖拽过程非标偶宽高）。
    let dynamic_sizes = [(842, 610), (918, 654), (1026, 712), (128, 128), (640, 480)];
    for (w, h) in dynamic_sizes {
        let cfg = EncoderConfig {
            codec: Codec::H264,
            resolution: Resolution::new(w, h),
            fps: 60,
            preset: Preset::Fast,
            ..EncoderConfig::default()
        };
        let enc = new_window_encoder(cfg)
            .unwrap_or_else(|e| panic!("new_window_encoder({w}x{h}) 失败: {e}"));
        assert!(enc.capabilities().hardware);
        let dyn_key = e6_cache_key(&cfg);
        assert!(
            !e6_cache_contains(dyn_key),
            "动态窗口分辨率 {w}x{h} 严禁写入全屏 E6_VERIFIED_KEYS"
        );
    }

    let after = snapshot_fullscreen_cache_keys();
    assert_eq!(
        after, before,
        "动态窗口编码器构造必须保持全屏 E6_VERIFIED_KEYS 完全不变"
    );
    assert!(
        e6_cache_contains(sentinel_key),
        "全屏常用分辨率哨兵槽位不得被动态窗口挤出"
    );
}

/// P0-2 回归测试：动态窗口编码器在 Resize、阴影裁剪与小弹窗尺寸变化时自动重建会话并强插 IDR，
/// 绝不因新尺寸 `CVPixelBuffer` 永久返回 `InvalidFrame`，且全屏缓存零污染。
#[cfg(target_os = "macos")]
#[test]
fn window_encoder_dynamically_reconfigures_on_resize_and_pipelined_submit() {
    let _guard = lock_e6_test_guard();
    let before = snapshot_fullscreen_cache_keys();
    let cfg = EncoderConfig {
        codec: Codec::H264,
        resolution: Resolution::new(640, 480),
        fps: 60,
        preset: Preset::Fast,
        ..EncoderConfig::default()
    };
    let mut enc = new_window_encoder(cfg).expect("new_window_encoder(640x480)");

    let make_frame = |buf: &ffi::TestPixelBuffer, ts_us: u32| CapturedFrame {
        seq: rc_types::CaptureSeq(0),
        texture: FrameTexture::CVPixelBuffer(buf.as_opaque_ptr()),
        timestamp: Timestamp(ts_us),
        dirty: None,
        is_repeat: false,
        resource_guard: None,
    };

    // 1. 初始 640x480 同步编码
    let buf_init = ffi::make_pixel_buffer(640, 480).expect("640x480 pixel buffer");
    let f0 = enc
        .encode(&make_frame(&buf_init, 10_000), false, Timestamp(500_000))
        .expect("initial 640x480 encode");
    assert!(f0.is_keyframe);

    // 2. 动态 Resize 至 842x610：自动重建会话并强制产出带参数集的 IDR
    let buf_resized = ffi::make_pixel_buffer(842, 610).expect("842x610 pixel buffer");
    let f1 = enc
        .encode(&make_frame(&buf_resized, 30_000), false, Timestamp(530_000))
        .expect("dynamic resized 842x610 encode");
    assert!(f1.is_keyframe, "动态 Resize 后首帧必须强制 IDR");
    assert_eq!(enc.cfg.resolution, Resolution::new(842, 610));

    // 3. 异步流水线在途状态下切换至小弹窗/阴影裁剪尺寸 128x96：不丢旧 token 且新帧强插 IDR
    let buf_popup = ffi::make_pixel_buffer(128, 96).expect("128x96 pixel buffer");
    enc.submit_encode(
        101,
        &make_frame(&buf_resized, 50_000),
        false,
        Timestamp(550_000),
    )
    .expect("submit 842x610");
    enc.submit_encode(
        102,
        &make_frame(&buf_popup, 70_000),
        false,
        Timestamp(570_000),
    )
    .expect("submit dynamic 128x96 while 101 in flight");
    assert_eq!(enc.cfg.resolution, Resolution::new(128, 96));

    let mut saw_101 = false;
    let mut saw_102_idr = false;
    let deadline = Instant::now() + Duration::from_secs(2);
    while (!saw_101 || !saw_102_idr) && Instant::now() < deadline {
        if let Some((tok, res)) = enc
            .recv_encoded(Duration::from_millis(50))
            .expect("recv_encoded")
        {
            if tok == 101 {
                saw_101 = true;
            } else if tok == 102 {
                let encoded = res.expect("128x96 frame should encode cleanly");
                assert!(encoded.is_keyframe, "小弹窗切换后首帧必须强制 IDR");
                saw_102_idr = true;
            }
        }
    }
    assert!(saw_101, "切换前在途 token 101 必须被排空归还");
    assert!(saw_102_idr, "新尺寸 token 102 必须产出 IDR");
    assert_eq!(enc.in_flight_count(), 0);

    // 4. 非法奇数宽高仍必须被拒（InvalidFrame）
    let buf_odd = ffi::make_pixel_buffer(129, 96).expect("129x96 odd pixel buffer");
    let odd_err = enc
        .encode(&make_frame(&buf_odd, 90_000), false, Timestamp(590_000))
        .unwrap_err();
    assert!(matches!(odd_err, Error::InvalidFrame(_)));

    assert_eq!(
        snapshot_fullscreen_cache_keys(),
        before,
        "动态重建会话绝不得污染全屏 E6_VERIFIED_KEYS"
    );
}

/// P0-2 防退化：全屏 `VtEncoder::new` 严守 M9 尺寸强校验，绝不因窗口动态重建能力而放宽。
#[cfg(target_os = "macos")]
#[test]
fn fullscreen_encoder_still_rejects_mismatched_pixel_buffer_m9() {
    let _guard = lock_e6_test_guard();
    let cfg = EncoderConfig {
        codec: Codec::H264,
        resolution: Resolution::new(644, 484),
        fps: 60,
        preset: Preset::Fast,
        ..EncoderConfig::default()
    };
    let mut enc = VtEncoder::new(cfg).expect("fullscreen VtEncoder::new");
    let wrong_buf = ffi::make_pixel_buffer(842, 610).expect("842x610 pixel buffer");
    let frame = CapturedFrame {
        seq: rc_types::CaptureSeq(0),
        texture: FrameTexture::CVPixelBuffer(wrong_buf.as_opaque_ptr()),
        timestamp: Timestamp(10_000),
        dirty: None,
        is_repeat: false,
        resource_guard: None,
    };
    let err = enc.encode(&frame, false, Timestamp(500_000)).unwrap_err();
    assert!(matches!(err, Error::InvalidFrame(ref msg) if msg.contains("M9")));
}

/// B2 像素密度感知 `MinAllowedFrameQP` 全链路测试：
/// 1. 窗口流 `new_for_window` 初始化、手动/自动切码率与动态 Resize（含活跃运动 QP +3 偏置）均严格按新尺寸计算；
/// 2. 全屏 `VtEncoder::new` 保持原有 3K 参考档位完全不变。
#[cfg(target_os = "macos")]
#[test]
fn window_encoder_uses_pixel_density_min_qp_across_init_bitrate_and_resize() {
    let _guard = lock_e6_test_guard();
    let win_cfg = EncoderConfig {
        codec: Codec::H264,
        resolution: Resolution::new(2048, 1536),
        fps: 60,
        bitrate_bps: 14_000_000,
        preset: Preset::Fast,
        ..EncoderConfig::default()
    };
    let mut win_enc = VtEncoder::new_for_window(win_cfg).expect("new_for_window(2048x1536@14M)");
    // 2048x1536 @ 14M -> eq 24.48M -> QP 21（全屏同码率为 24）
    assert_eq!(win_enc.motion_qp.target_qp(), 21);
    assert_eq!(win_enc.session.debug_last_min_qp(), 21);

    // 手动切至 30M -> 2048x1536 @ 30M -> eq 52.45M -> QP 16
    win_enc.set_bitrate_manual(30_000_000).expect("manual 30M");
    assert_eq!(win_enc.motion_qp.target_qp(), 16);
    assert_eq!(win_enc.session.debug_last_min_qp(), 16);

    // 触发运动自适应 +3 偏置（16 -> 19），随后动态 Resize 到 3840x2160（base=21，带偏置=24），
    // 验证 reconfigure_window_resolution 严格以 new_res 计算 QP，不倒挂旧尺寸。
    for _ in 0..4 {
        let plan = win_enc.motion_qp.plan_frame(None, false);
        win_enc.motion_qp.commit_frame(plan, true);
    }
    assert_eq!(win_enc.motion_qp.active_offset(), 3);
    assert_eq!(win_enc.motion_qp.target_qp(), 19);

    win_enc
        .reconfigure_window_resolution(Resolution::new(3840, 2160))
        .expect("reconfigure to 3840x2160");
    assert_eq!(win_enc.motion_qp.target_qp(), 24);
    assert_eq!(win_enc.session.debug_last_min_qp(), 24);

    // 切回 14M 并缩小至 1024x768 -> eq 56M -> QP 16（14M 顺带清零 motion offset）
    win_enc.set_bitrate(14_000_000).expect("auto 14M");
    assert_eq!(win_enc.motion_qp.target_qp(), 24);
    assert_eq!(win_enc.session.debug_last_min_qp(), 24);
    win_enc
        .reconfigure_window_resolution(Resolution::new(1024, 768))
        .expect("reconfigure to 1024x768");
    assert_eq!(win_enc.motion_qp.target_qp(), 16);
    assert_eq!(win_enc.session.debug_last_min_qp(), 16);

    // 对照：全屏 VtEncoder::new 在 1024x768 @ 14M 下仍严格保持原全屏 QP 24
    let fs_cfg = EncoderConfig {
        codec: Codec::H264,
        resolution: Resolution::new(1024, 768),
        fps: 60,
        bitrate_bps: 14_000_000,
        preset: Preset::Fast,
        ..EncoderConfig::default()
    };
    let fs_enc = VtEncoder::new(fs_cfg).expect("fullscreen VtEncoder::new(1024x768@14M)");
    assert_eq!(fs_enc.motion_qp.target_qp(), 24);
    assert_eq!(fs_enc.session.debug_last_min_qp(), 24);
}

#[cfg(target_os = "macos")]
#[test]
fn software_window_encoder_rejects_non_h264_and_never_pollutes_window_e6_cache() {
    let _guard = lock_e6_test_guard();
    E6_VERIFIED_KEYS
        .get_or_init(|| Mutex::new(Vec::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    E6_VERIFIED_WINDOW_PROFILES
        .get_or_init(|| Mutex::new(Vec::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();

    // 软编窗口模式仅允许 H.264，HEVC/AV1 必须拒绝
    for codec in [Codec::Hevc, Codec::Av1] {
        let cfg = EncoderConfig {
            codec,
            resolution: Resolution::new(640, 480),
            fps: 60,
            bitrate_bps: 4_000_000,
            preset: Preset::Fast,
            ..EncoderConfig::default()
        };
        assert!(VtEncoder::new_for_window_with_hardware_policy(cfg, false).is_err());
    }

    let sw_cfg = EncoderConfig {
        codec: Codec::H264,
        resolution: Resolution::new(800, 600),
        fps: 60,
        bitrate_bps: 4_000_000,
        preset: Preset::Fast,
        ..EncoderConfig::default()
    };
    let mut sw_enc = VtEncoder::new_for_window_with_hardware_policy(sw_cfg, false)
        .expect("H.264 software window encoder must construct");
    assert!(!sw_enc.capabilities().hardware);
    assert!(!e6_window_profile_verified(e6_profile_key(&sw_cfg)));

    // 动态 Resize（跨 LLRC 阈值）仍不得写入硬件 E6 窗口配置档缓存
    sw_enc
        .reconfigure_window_resolution(Resolution::new(2560, 1440))
        .expect("software window encoder resize must succeed");
    assert!(!sw_enc.capabilities().hardware);
    let win_cache_len = E6_VERIFIED_WINDOW_PROFILES
        .get_or_init(|| Mutex::new(Vec::new()))
        .lock()
        .unwrap()
        .len();
    assert_eq!(
        win_cache_len, 0,
        "software window encoder must never write into hardware E6_VERIFIED_WINDOW_PROFILES"
    );
}
