//! macOS 硬件媒体后端提供者（ScreenCaptureKit / VideoToolbox / Metal / CGEvent）。

use rc_capture::CaptureBackend;
use rc_decode::Decoder;
use rc_encode::Encoder;
#[cfg(target_os = "macos")]
use rc_encode::{BitstreamFormat, Codec};
#[cfg(target_os = "macos")]
use rc_pipeline::{ChromaSubsampling, LatencyTier};
use rc_pipeline::{
    CodecCapability, PipelineConfig, PlatformMediaProvider, RefinementCapability,
    WindowCaptureConfig,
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
        #[cfg(target_os = "macos")]
        {
            match cfg.codec {
                Codec::Hevc if !rc_encode_vt::supports_hardware_hevc_encode() => {
                    Err(rc_types::Error::Encoder(
                        "当前 macOS 设备不支持 VideoToolbox HEVC 硬件编码".into(),
                    ))
                }
                Codec::H264 | Codec::Hevc => {
                    let enc_cfg = rc_pipeline::default_encoder_config(cfg);
                    let enc = rc_encode_vt::VtEncoder::new(enc_cfg)?;
                    Ok((Box::new(enc), "videotoolbox"))
                }
                Codec::Av1 => Err(rc_types::Error::InvalidConfig(
                    "macOS VideoToolbox 不支持 AV1 硬件编码（仅支持 H.264 与 HEVC/H.265）".into(),
                )),
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = cfg;
            Err(rc_types::Error::InvalidConfig(
                "VideoToolbox encoder is only supported on macOS".into(),
            ))
        }
    }

    fn create_window_encoder(
        &self,
        cfg: &PipelineConfig,
    ) -> Result<(Box<dyn Encoder>, &'static str)> {
        #[cfg(target_os = "macos")]
        {
            match cfg.codec {
                Codec::Hevc if !rc_encode_vt::supports_hardware_hevc_encode() => {
                    Err(rc_types::Error::Encoder(
                        "当前 macOS 设备不支持 VideoToolbox HEVC 硬件编码".into(),
                    ))
                }
                Codec::H264 | Codec::Hevc => {
                    let enc_cfg = rc_pipeline::default_encoder_config(cfg);
                    let enc = rc_encode_vt::new_window_encoder(enc_cfg)?;
                    Ok((Box::new(enc), "videotoolbox-window"))
                }
                Codec::Av1 => Err(rc_types::Error::InvalidConfig(
                    "macOS VideoToolbox 不支持 AV1 硬件编码（仅支持 H.264 与 HEVC/H.265）".into(),
                )),
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = cfg;
            Err(rc_types::Error::InvalidConfig(
                "VideoToolbox window encoder is only supported on macOS".into(),
            ))
        }
    }

    fn create_decoder(&self, cfg: &PipelineConfig) -> Result<(Box<dyn Decoder>, &'static str)> {
        #[cfg(target_os = "macos")]
        {
            let (bitstream_format, min_max_res) = match cfg.codec {
                Codec::H264 => (BitstreamFormat::AnnexB, Resolution::new(4096, 4096)),
                Codec::Hevc => (BitstreamFormat::AnnexB, Resolution::new(5120, 4096)),
                Codec::Av1 => {
                    if !rc_decode_vt::supports_hardware_av1_decode() {
                        return Err(rc_types::Error::Decoder(
                            "macOS VideoToolbox 当前设备不支持 AV1 硬件解码".into(),
                        ));
                    }
                    (BitstreamFormat::Obu, Resolution::new(5120, 4096))
                }
            };
            let dec = rc_decode_vt::new_decoder(rc_decode_vt::VtDecoderConfig {
                codec: cfg.codec,
                bitstream_format,
                max_resolution: Resolution::new(
                    cfg.resolution.width.max(min_max_res.width),
                    cfg.resolution.height.max(min_max_res.height),
                ),
            })?;
            Ok((Box::new(dec), "videotoolbox"))
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = cfg;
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

    fn encode_capabilities(&self) -> Vec<CodecCapability> {
        #[cfg(target_os = "macos")]
        {
            // Apple VideoToolbox 仅在真机探针确认支持 HEVC 硬编时才上报 HEVC；绝不虚报 AV1 或不支持设备的 HEVC。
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
}
