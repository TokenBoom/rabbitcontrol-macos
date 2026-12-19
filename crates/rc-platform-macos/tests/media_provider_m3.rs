#![cfg(target_os = "macos")]
#![deny(unsafe_code)]

use rc_client_core::codec_selector::HardwareCapsCacheKey;
use rc_encode::Codec;
use rc_pipeline::{CodecAccelerationEvidence, CodecAttemptPolicy, PipelineConfig};
use rc_types::Resolution;

#[test]
fn macos_media_provider_fingerprint_and_window_encoder_for_attempt_end_to_end() {
    rc_platform_macos::register_all();

    assert_eq!(
        rc_client_core::platform::current_app_version(),
        env!("CARGO_PKG_VERSION"),
        "MacosClientPlatformHooks::current_app_version must report macOS workspace version instead of core version"
    );

    let fp1 =
        rc_pipeline::platform_hardware_cache_fingerprint().expect("macOS fingerprint must be Some");
    let fp2 = rc_pipeline::platform_hardware_cache_fingerprint()
        .expect("macOS fingerprint must be deterministic");
    assert_eq!(fp1, fp2);
    assert!(!fp1.0.is_empty() && !fp1.0.starts_with("macos-unknown-"));
    assert!(!fp1.1.is_empty() && fp1.1 != std::env::consts::OS);
    assert!(fp1.0.contains(std::env::consts::ARCH));

    // HardwareCapsCacheKey 端到端消费 macOS 指纹（不得退回默认占位）
    let cache_key = HardwareCapsCacheKey::current_default();
    assert_eq!(cache_key.gpu_id, fp1.0);
    assert_eq!(cache_key.driver_version, fp1.1);

    // AV1 窗口编码必须被拒绝
    let av1_cfg = PipelineConfig {
        codec: Codec::Av1,
        resolution: Resolution::new(640, 480),
        ..PipelineConfig::default()
    };
    assert!(rc_pipeline::select_window_encoder_for_attempt(
        &av1_cfg,
        &CodecAttemptPolicy::auto(true)
    )
    .is_err());

    // 先采样本机真实硬件编码能力，兼容 Apple Silicon 真机与无硬件编码的 macOS CI VM
    let hw_h264 = rc_encode_vt::supports_hardware_h264_encode();
    let hw_hevc = rc_encode_vt::supports_hardware_hevc_encode();

    let h264_cfg = PipelineConfig {
        codec: Codec::H264,
        resolution: Resolution::new(640, 480),
        ..PipelineConfig::default()
    };
    if hw_h264 {
        let created_hw = rc_pipeline::select_window_encoder_for_attempt(
            &h264_cfg,
            &CodecAttemptPolicy::auto(true),
        )
        .expect("macOS H.264 window encoder (require_hardware=true) must succeed");
        assert_eq!(created_hw.label, "videotoolbox-window");
        assert_eq!(
            created_hw.acceleration,
            CodecAccelerationEvidence::VerifiedHardware
        );

        let created_auto = rc_pipeline::select_window_encoder_for_attempt(
            &h264_cfg,
            &CodecAttemptPolicy::auto(false),
        )
        .expect("macOS H.264 window encoder (auto) must succeed");
        assert_eq!(created_auto.label, "videotoolbox-window");
        assert_eq!(
            created_auto.acceleration,
            CodecAccelerationEvidence::VerifiedHardware
        );
    } else {
        assert!(rc_pipeline::select_window_encoder_for_attempt(
            &h264_cfg,
            &CodecAttemptPolicy::auto(true),
        )
        .is_err());
        let created_sw = rc_pipeline::select_window_encoder_for_attempt(
            &h264_cfg,
            &CodecAttemptPolicy::auto(false),
        )
        .expect("H.264 window encoder must fall back to software when require_hardware=false");
        assert_eq!(created_sw.label, "videotoolbox-window-sw");
        assert_eq!(created_sw.acceleration, CodecAccelerationEvidence::Software);
    }

    // HEVC 软探针负缓存拦截与 bypass_soft_probe_cache = true 放行验证
    let hevc_cfg = PipelineConfig {
        codec: Codec::Hevc,
        resolution: Resolution::new(640, 480),
        ..PipelineConfig::default()
    };
    rc_encode_vt::record_hardware_hevc_encode_probe_result(false);
    let rejected_by_cache =
        rc_pipeline::select_window_encoder_for_attempt(&hevc_cfg, &CodecAttemptPolicy::auto(true));
    assert!(
        rejected_by_cache.is_err(),
        "HEVC window encoder must honor negative soft probe cache when bypass=false"
    );

    let manual_bypass = CodecAttemptPolicy {
        bypass_soft_probe_cache: true,
        ..CodecAttemptPolicy::auto(true)
    };
    if hw_hevc {
        let created_hevc =
            rc_pipeline::select_window_encoder_for_attempt(&hevc_cfg, &manual_bypass)
                .expect("HEVC window encoder must bypass negative probe cache on manual override");
        assert_eq!(created_hevc.label, "videotoolbox-window");
        assert_eq!(
            created_hevc.acceleration,
            CodecAccelerationEvidence::VerifiedHardware
        );
        assert!(
            rc_encode_vt::supports_hardware_hevc_encode(),
            "successful HEVC window encoder creation must restore positive probe cache"
        );
    } else {
        assert!(
            rc_pipeline::select_window_encoder_for_attempt(&hevc_cfg, &manual_bypass).is_err(),
            "HEVC window encoder must stay rejected when hardware HEVC is unavailable"
        );
        assert!(!rc_encode_vt::supports_hardware_hevc_encode());
    }
}
