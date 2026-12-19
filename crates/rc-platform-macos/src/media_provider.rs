//! macOS 硬件媒体后端提供者（ScreenCaptureKit / VideoToolbox / Metal / CGEvent）。

use rc_capture::CaptureBackend;
use rc_decode::Decoder;
use rc_encode::Encoder;
#[cfg(target_os = "macos")]
use rc_encode::{BitstreamFormat, Codec};
#[cfg(target_os = "macos")]
use rc_pipeline::{
    ChromaSubsampling, CodecAccelerationEvidence, CodecDirection, CodecEvidence,
    CodecRestrictionReason, LatencyTier,
};
use rc_pipeline::{
    CodecAttemptPolicy, CodecCapability, CodecEvidenceSnapshot, CreatedDecoder, CreatedEncoder,
    PipelineConfig, PlatformMediaProvider, RefinementCapability, WindowCaptureConfig,
};
use rc_render::Renderer;
#[cfg(target_os = "macos")]
use rc_types::Resolution;
use rc_types::Result;

pub(crate) struct MacosMediaProvider;

impl PlatformMediaProvider for MacosMediaProvider {
    fn host_clock_us(&self) -> Option<u64> {
        #[cfg(target_os = "macos")]
        {
            Some(rc_capture_macos::host_time_us())
        }
        #[cfg(not(target_os = "macos"))]
        {
            None
        }
    }

    fn promote_current_thread_qos(&self) {
        #[cfg(target_os = "macos")]
        rc_capture_macos::promote_current_thread_qos();
    }

    fn create_capture(
        &self,
        cfg: &PipelineConfig,
    ) -> Result<(Box<dyn CaptureBackend>, &'static str)> {
        #[cfg(target_os = "macos")]
        {
            let sck = rc_capture_macos::new_backend(rc_capture_macos::SckConfig {
                display: 0,
                display_id: cfg.display_id,
                shows_cursor: cfg.shows_cursor,
                fps: cfg.fps,
                resolution: Some(cfg.resolution.to_even()),
                origin_us: cfg.clock_origin_us,
            })
            .map_err(|err| {
                if matches!(err, rc_types::Error::Capture { .. })
                    && !rc_capture_macos::is_login_window_session()
                    && !rc_capture_macos::PermissionStatus::check_screen_recording()
                {
                    rc_types::Error::Capture {
                        recoverable: false,
                        msg: format!("缺少 macOS 屏幕录制权限 (TCC): {err}"),
                    }
                } else {
                    err
                }
            })?;
            Ok((Box::new(sck), "sck"))
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = cfg;
            Err(rc_types::Error::InvalidConfig(
                "SCK capture is only supported on macOS".into(),
            ))
        }
    }

    fn create_window_capture(
        &self,
        window_id: u32,
        cfg: &WindowCaptureConfig,
    ) -> Result<Box<dyn CaptureBackend>> {
        #[cfg(target_os = "macos")]
        {
            let backend = rc_capture_macos::create_window_sck_backend(window_id, cfg)?;
            Ok(Box::new(backend))
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (window_id, cfg);
            Err(rc_types::Error::InvalidConfig(
                "SCK window capture is only supported on macOS".into(),
            ))
        }
    }

    fn create_encoder(&self, cfg: &PipelineConfig) -> Result<(Box<dyn Encoder>, &'static str)> {
        let created = self.create_encoder_for_attempt(cfg, &CodecAttemptPolicy::auto(true))?;
        Ok((created.encoder, created.label))
    }

    fn create_encoder_for_attempt(
        &self,
        cfg: &PipelineConfig,
        policy: &CodecAttemptPolicy,
    ) -> Result<CreatedEncoder> {
        #[cfg(target_os = "macos")]
        {
            match cfg.codec {
                Codec::Hevc => {
                    if !policy.bypass_soft_probe_cache
                        && !rc_encode_vt::supports_hardware_hevc_encode()
                    {
                        return Err(rc_types::Error::Encoder(
                            "当前 macOS 设备不支持 VideoToolbox HEVC 硬件编码".into(),
                        ));
                    }
                    let enc_cfg = rc_pipeline::default_encoder_config(cfg);
                    let enc = rc_encode_vt::VtEncoder::new(enc_cfg)?;
                    rc_encode_vt::record_hardware_hevc_encode_probe_result(true);
                    Ok(CreatedEncoder {
                        encoder: Box::new(enc),
                        label: "videotoolbox",
                        acceleration: CodecAccelerationEvidence::VerifiedHardware,
                    })
                }
                Codec::H264 => {
                    let enc_cfg = rc_pipeline::default_encoder_config(cfg);
                    if policy.require_hardware {
                        let enc = rc_encode_vt::VtEncoder::new(enc_cfg)?;
                        rc_encode_vt::record_hardware_h264_encode_probe_result(true);
                        Ok(CreatedEncoder {
                            encoder: Box::new(enc),
                            label: "videotoolbox",
                            acceleration: CodecAccelerationEvidence::VerifiedHardware,
                        })
                    } else {
                        // 末位 H.264 兼容兜底：优先尝试硬编，若当前无硬件编码器则平滑落回系统 H.264 软编。
                        match rc_encode_vt::VtEncoder::new(enc_cfg) {
                            Ok(enc) => {
                                rc_encode_vt::record_hardware_h264_encode_probe_result(true);
                                Ok(CreatedEncoder {
                                    encoder: Box::new(enc),
                                    label: "videotoolbox",
                                    acceleration: CodecAccelerationEvidence::VerifiedHardware,
                                })
                            }
                            Err(_) => {
                                let enc = rc_encode_vt::VtEncoder::new_with_hardware_policy(
                                    enc_cfg, false,
                                )?;
                                Ok(CreatedEncoder {
                                    encoder: Box::new(enc),
                                    label: "videotoolbox-sw",
                                    acceleration: CodecAccelerationEvidence::Software,
                                })
                            }
                        }
                    }
                }
                Codec::Av1 => Err(rc_types::Error::InvalidConfig(
                    "macOS VideoToolbox 不支持 AV1 硬件编码（仅支持 H.264 与 HEVC/H.265）".into(),
                )),
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (cfg, policy);
            Err(rc_types::Error::InvalidConfig(
                "VideoToolbox encoder is only supported on macOS".into(),
            ))
        }
    }

    fn create_window_encoder(
        &self,
        cfg: &PipelineConfig,
    ) -> Result<(Box<dyn Encoder>, &'static str)> {
        let created =
            self.create_window_encoder_for_attempt(cfg, &CodecAttemptPolicy::auto(true))?;
        Ok((created.encoder, created.label))
    }

    fn create_window_encoder_for_attempt(
        &self,
        cfg: &PipelineConfig,
        policy: &CodecAttemptPolicy,
    ) -> Result<CreatedEncoder> {
        #[cfg(target_os = "macos")]
        {
            match cfg.codec {
                Codec::Hevc => {
                    if !policy.bypass_soft_probe_cache
                        && !rc_encode_vt::supports_hardware_hevc_encode()
                    {
                        return Err(rc_types::Error::Encoder(
                            "当前 macOS 设备不支持 VideoToolbox HEVC 硬件编码".into(),
                        ));
                    }
                    let enc_cfg = rc_pipeline::default_encoder_config(cfg);
                    let enc = rc_encode_vt::VtEncoder::new_for_window(enc_cfg)?;
                    rc_encode_vt::record_hardware_hevc_encode_probe_result(true);
                    Ok(CreatedEncoder {
                        encoder: Box::new(enc),
                        label: "videotoolbox-window",
                        acceleration: CodecAccelerationEvidence::VerifiedHardware,
                    })
                }
                Codec::H264 => {
                    let enc_cfg = rc_pipeline::default_encoder_config(cfg);
                    if policy.require_hardware {
                        let enc = rc_encode_vt::VtEncoder::new_for_window(enc_cfg)?;
                        rc_encode_vt::record_hardware_h264_encode_probe_result(true);
                        Ok(CreatedEncoder {
                            encoder: Box::new(enc),
                            label: "videotoolbox-window",
                            acceleration: CodecAccelerationEvidence::VerifiedHardware,
                        })
                    } else {
                        match rc_encode_vt::VtEncoder::new_for_window(enc_cfg) {
                            Ok(enc) => {
                                rc_encode_vt::record_hardware_h264_encode_probe_result(true);
                                Ok(CreatedEncoder {
                                    encoder: Box::new(enc),
                                    label: "videotoolbox-window",
                                    acceleration: CodecAccelerationEvidence::VerifiedHardware,
                                })
                            }
                            Err(_) => {
                                let enc =
                                    rc_encode_vt::VtEncoder::new_for_window_with_hardware_policy(
                                        enc_cfg, false,
                                    )?;
                                Ok(CreatedEncoder {
                                    encoder: Box::new(enc),
                                    label: "videotoolbox-window-sw",
                                    acceleration: CodecAccelerationEvidence::Software,
                                })
                            }
                        }
                    }
                }
                Codec::Av1 => Err(rc_types::Error::InvalidConfig(
                    "macOS VideoToolbox 不支持 AV1 硬件编码（仅支持 H.264 与 HEVC/H.265）".into(),
                )),
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (cfg, policy);
            Err(rc_types::Error::InvalidConfig(
                "VideoToolbox window encoder is only supported on macOS".into(),
            ))
        }
    }

    fn hardware_cache_fingerprint(&self) -> Option<(String, String)> {
        #[cfg(target_os = "macos")]
        {
            Some(crate::sys_info::macos_hardware_cache_fingerprint())
        }
        #[cfg(not(target_os = "macos"))]
        {
            None
        }
    }

    fn create_decoder(&self, cfg: &PipelineConfig) -> Result<(Box<dyn Decoder>, &'static str)> {
        let created = self.create_decoder_for_attempt(cfg, &CodecAttemptPolicy::auto(false))?;
        Ok((created.decoder, created.label))
    }

    fn create_decoder_for_attempt(
        &self,
        cfg: &PipelineConfig,
        policy: &CodecAttemptPolicy,
    ) -> Result<CreatedDecoder> {
        #[cfg(target_os = "macos")]
        {
            let (bitstream_format, min_max_res, hw_eligible, acceleration) = match cfg.codec {
                Codec::H264 => {
                    let hw_declared = rc_decode_vt::supports_hardware_decode(Codec::H264);
                    // VideoToolbox H.264 会话未强制 RequireHardwareAcceleratedVideoDecoder，允许系统软解兜底；
                    // 静态声明不充当本次会话硬解证据，诚实上报 Unverified / Software。
                    let accel = if hw_declared {
                        CodecAccelerationEvidence::Unverified
                    } else {
                        CodecAccelerationEvidence::Software
                    };
                    (
                        BitstreamFormat::AnnexB,
                        Resolution::new(4096, 4096),
                        hw_declared,
                        accel,
                    )
                }
                Codec::Hevc => {
                    let hw_declared = rc_decode_vt::supports_hardware_decode(Codec::Hevc);
                    let accel = if hw_declared {
                        CodecAccelerationEvidence::Unverified
                    } else {
                        CodecAccelerationEvidence::Software
                    };
                    (
                        BitstreamFormat::AnnexB,
                        Resolution::new(5120, 4096),
                        hw_declared,
                        accel,
                    )
                }
                Codec::Av1 => {
                    if !rc_decode_vt::supports_hardware_av1_decode() {
                        return Err(rc_types::Error::Decoder(
                            "macOS VideoToolbox 当前设备不支持 AV1 硬件解码".into(),
                        ));
                    }
                    (
                        BitstreamFormat::Obu,
                        Resolution::new(5120, 4096),
                        true,
                        CodecAccelerationEvidence::VerifiedHardware,
                    )
                }
            };
            if policy.require_hardware && !hw_eligible {
                return Err(rc_types::Error::Decoder(format!(
                    "当前尝试策略要求 {} 硬件解码，但本机 macOS VideoToolbox 无对应硬件解码支持",
                    cfg.codec.as_str()
                )));
            }
            let dec = rc_decode_vt::new_decoder(rc_decode_vt::VtDecoderConfig {
                codec: cfg.codec,
                bitstream_format,
                max_resolution: Resolution::new(
                    cfg.resolution.width.max(min_max_res.width),
                    cfg.resolution.height.max(min_max_res.height),
                ),
            })
            .map_err(|e| match e {
                rc_types::Error::Decoder(msg) => rc_types::Error::Decoder(msg),
                other => rc_types::Error::Decoder(format!("vt decoder init: {other}")),
            })?;
            Ok(CreatedDecoder {
                decoder: Box::new(dec),
                label: "videotoolbox",
                acceleration,
            })
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (cfg, policy);
            Err(rc_types::Error::InvalidConfig(
                "VideoToolbox decoder is only supported on macOS".into(),
            ))
        }
    }

    fn supports_hevc(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            rc_encode_vt::supports_hardware_hevc_encode()
        }
        #[cfg(not(target_os = "macos"))]
        {
            false
        }
    }

    fn supports_hevc_encode(&self) -> bool {
        self.supports_hevc()
    }

    fn supports_hevc_decode(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            rc_decode_vt::supports_hardware_decode(Codec::Hevc)
        }
        #[cfg(not(target_os = "macos"))]
        {
            false
        }
    }

    fn prepare_forced_reprobe(&self) {
        rc_encode_vt::reset_hardware_encode_probe_caches();
    }

    fn codec_evidence_snapshot(&self) -> CodecEvidenceSnapshot {
        #[cfg(target_os = "macos")]
        {
            const REV: u64 = 1;
            let hevc_max = rc_encode_vt::max_resolution_for(Codec::Hevc);
            let h264_max = rc_encode_vt::max_resolution_for(Codec::H264);
            // 严格硬编判定：零帧探针（含 LLRC=true/false 双复核）确认不支持时直接上报 Unsupported，
            // 禁止以 Unknown/Software 放行；H.264 同样走真机零帧探针消除虚拟机假阳性。
            let hevc_enc = if rc_encode_vt::supports_hardware_hevc_encode() {
                CodecEvidence::supported(
                    CodecDirection::Encode,
                    Codec::Hevc,
                    CodecAccelerationEvidence::VerifiedHardware,
                    REV,
                )
                .with_confirmed_max_dims(hevc_max.width, hevc_max.height)
            } else {
                CodecEvidence::unsupported(
                    CodecDirection::Encode,
                    Codec::Hevc,
                    CodecRestrictionReason::NoImplementation,
                    REV,
                )
            };
            let h264_enc = if rc_encode_vt::supports_hardware_h264_encode() {
                CodecEvidence::supported(
                    CodecDirection::Encode,
                    Codec::H264,
                    CodecAccelerationEvidence::VerifiedHardware,
                    REV,
                )
                .with_confirmed_max_dims(h264_max.width, h264_max.height)
            } else {
                CodecEvidence::unsupported(
                    CodecDirection::Encode,
                    Codec::H264,
                    CodecRestrictionReason::NoImplementation,
                    REV,
                )
            };
            let av1_enc = CodecEvidence::unsupported(
                CodecDirection::Encode,
                Codec::Av1,
                CodecRestrictionReason::NoImplementation,
                REV,
            );

            // 严格硬解判定：统一以 VTIsHardwareDecodeSupported(fourcc) 为准，
            // 不支持硬解时直接上报 Unsupported，绝不以 Software 放行（H.264 软兜底由 Core 末位兜底承接）。
            let av1_dec = if rc_decode_vt::supports_hardware_av1_decode() {
                CodecEvidence::supported(
                    CodecDirection::Decode,
                    Codec::Av1,
                    CodecAccelerationEvidence::VerifiedHardware,
                    REV,
                )
            } else {
                CodecEvidence::unsupported(
                    CodecDirection::Decode,
                    Codec::Av1,
                    CodecRestrictionReason::NoImplementation,
                    REV,
                )
            };
            let hevc_dec = if rc_decode_vt::supports_hardware_decode(Codec::Hevc) {
                CodecEvidence::supported(
                    CodecDirection::Decode,
                    Codec::Hevc,
                    CodecAccelerationEvidence::DeclaredHardware,
                    REV,
                )
            } else {
                CodecEvidence::unsupported(
                    CodecDirection::Decode,
                    Codec::Hevc,
                    CodecRestrictionReason::NoImplementation,
                    REV,
                )
            };
            let h264_dec = if rc_decode_vt::supports_hardware_decode(Codec::H264) {
                CodecEvidence::supported(
                    CodecDirection::Decode,
                    Codec::H264,
                    CodecAccelerationEvidence::DeclaredHardware,
                    REV,
                )
            } else {
                CodecEvidence::unsupported(
                    CodecDirection::Decode,
                    Codec::H264,
                    CodecRestrictionReason::NoImplementation,
                    REV,
                )
            };

            CodecEvidenceSnapshot {
                encode: vec![av1_enc, hevc_enc, h264_enc],
                decode: vec![av1_dec, hevc_dec, h264_dec],
                revision: REV,
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            CodecEvidenceSnapshot::default()
        }
    }

    fn codec_evidence_snapshot_with_caps(
        &self,
        _encode_caps: &[CodecCapability],
        _decode_caps: &[CodecCapability],
    ) -> CodecEvidenceSnapshot {
        self.codec_evidence_snapshot()
    }

    fn encode_capabilities(&self) -> Vec<CodecCapability> {
        #[cfg(target_os = "macos")]
        {
            // Apple VideoToolbox 仅在零帧探针确认硬件编码支持时才上报对应格式；绝不虚报 AV1 或无硬件设备。
            let mut caps = Vec::with_capacity(2);
            if rc_encode_vt::supports_hardware_hevc_encode() {
                caps.push(CodecCapability {
                    codec: Codec::Hevc,
                    hardware: true,
                    max_width: 5120,
                    max_height: 2880,
                    max_pixel_rate: 750_000_000,
                    screen_content_tools: false,
                    chroma: ChromaSubsampling::Yuv420,
                    latency_tier: LatencyTier::UltraLow,
                });
            }
            if rc_encode_vt::supports_hardware_h264_encode() {
                caps.push(CodecCapability {
                    codec: Codec::H264,
                    hardware: true,
                    max_width: 4096,
                    max_height: 2304,
                    max_pixel_rate: 280_000_000,
                    screen_content_tools: false,
                    chroma: ChromaSubsampling::Yuv420,
                    latency_tier: LatencyTier::UltraLow,
                });
            }
            caps
        }
        #[cfg(not(target_os = "macos"))]
        {
            Vec::new()
        }
    }

    fn decode_capabilities(&self) -> Vec<CodecCapability> {
        #[cfg(target_os = "macos")]
        {
            let mut caps = Vec::with_capacity(3);
            if rc_decode_vt::supports_hardware_av1_decode() {
                caps.push(CodecCapability {
                    codec: Codec::Av1,
                    hardware: true,
                    max_width: 5120,
                    max_height: 2880,
                    max_pixel_rate: 500_000_000,
                    screen_content_tools: true,
                    chroma: ChromaSubsampling::Yuv420,
                    latency_tier: LatencyTier::Low,
                });
            }
            if rc_decode_vt::supports_hardware_decode(Codec::Hevc) {
                caps.push(CodecCapability {
                    codec: Codec::Hevc,
                    hardware: true,
                    max_width: 5120,
                    max_height: 2880,
                    max_pixel_rate: 750_000_000,
                    screen_content_tools: false,
                    chroma: ChromaSubsampling::Yuv420,
                    latency_tier: LatencyTier::UltraLow,
                });
            }
            if rc_decode_vt::supports_hardware_decode(Codec::H264) {
                caps.push(CodecCapability {
                    codec: Codec::H264,
                    hardware: true,
                    max_width: 4096,
                    max_height: 2304,
                    max_pixel_rate: 280_000_000,
                    screen_content_tools: false,
                    chroma: ChromaSubsampling::Yuv420,
                    latency_tier: LatencyTier::UltraLow,
                });
            }
            caps
        }
        #[cfg(not(target_os = "macos"))]
        {
            Vec::new()
        }
    }

    fn refinement_capability(&self) -> RefinementCapability {
        // Phase 3 Wave B2：macOS 受控端已就绪静帧无损补帧能力：
        // - SCK 仍维持 NV12/420v 零拷贝热路径，仅在停帧时按需把保留帧转 Rgba8 编码 QOI；
        // - `true_rgb_capture: false` 如实反映视频源为 NV12 转出而非原生 4:4:4 RGB。
        RefinementCapability {
            supported: true,
            true_rgb_capture: false,
            formats: vec!["qoi".into()],
        }
    }

    fn create_renderer(&self, cfg: &PipelineConfig) -> Result<(Box<dyn Renderer>, &'static str)> {
        #[cfg(target_os = "macos")]
        {
            let mcfg = rc_render_macos::MetalRendererConfig {
                size: (cfg.resolution.width, cfg.resolution.height),
                vsync: false,
                session_start: None,
                cursor_compositing: true,
                async_present: true,
                ..Default::default()
            };
            let renderer = rc_render_macos::MetalRenderer::new(mcfg)?;
            Ok((Box::new(renderer), "metal"))
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = cfg;
            Err(rc_types::Error::InvalidConfig(
                "Metal renderer is only supported on macOS".into(),
            ))
        }
    }

    fn supports_host_clock_wrap(&self) -> bool {
        cfg!(target_os = "macos")
    }

    fn supports_client_clock_wrap(&self) -> bool {
        cfg!(target_os = "macos")
    }
}
