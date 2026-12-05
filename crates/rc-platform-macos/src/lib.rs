//! RabbitControl macOS 平台能力总成。
//!
//! 统一将 macOS 原生硬件后端（ScreenCaptureKit、VideoToolbox、Metal、
//! CGEvent、AudioQueue、Carbon Pasteboard 与显示器控制）注册至
//! [`rabbitcontrol-core`](rc_pipeline) 对应的抽象提供者槽位。

#![deny(missing_docs)]
#![deny(unsafe_code)]

use std::any::Any;
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use rc_capture::CaptureBackend;
use rc_client_core::platform::{
    ClientPlatformHooks, DeviceHardwareInfo, DisplayModeSessionGuard, HardwareRendererOutput,
    PlatformDisplayInfo, PlatformDisplayMode, PreallocatedRenderSurface,
};
use rc_client_core::proxy::{ProxyConfig, ProxyMode, ProxyProtocol};
use rc_decode::Decoder;
use rc_encode::{BitstreamFormat, Codec, Encoder};
use rc_input::InputInjector;
use rc_pipeline::{
    ChromaSubsampling, CodecCapability, LatencyTier, PipelineConfig, PlatformMediaProvider,
    RefinementCapability,
};
use rc_render::Renderer;
use rc_types::{Resolution, Result};

mod mdns_macos;
mod net_iface_macos;
mod unix_cred;

#[cfg(unix)]
pub use unix_cred::unix_stream_peer_uid;
pub use unix_cred::{current_effective_gid, current_effective_uid};

struct MacosMediaProvider;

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

    fn create_encoder(&self, cfg: &PipelineConfig) -> Result<(Box<dyn Encoder>, &'static str)> {
        #[cfg(target_os = "macos")]
        {
            match cfg.codec {
                Codec::H264 | Codec::Hevc => {
                    let enc =
                        rc_encode_vt::VtEncoder::new(rc_pipeline::default_encoder_config(cfg))?;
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
        cfg!(target_os = "macos")
    }

    fn encode_capabilities(&self) -> Vec<CodecCapability> {
        #[cfg(target_os = "macos")]
        {
            // Apple VideoToolbox 仅支持 HEVC 与 H.264 硬件编码，绝不虚报 AV1 硬编。
            vec![
                CodecCapability {
                    codec: Codec::Hevc,
                    hardware: true,
                    max_width: 5120,
                    max_height: 2880,
                    max_pixel_rate: 750_000_000,
                    screen_content_tools: false,
                    chroma: ChromaSubsampling::Yuv420,
                    latency_tier: LatencyTier::UltraLow,
                },
                CodecCapability {
                    codec: Codec::H264,
                    hardware: true,
                    max_width: 4096,
                    max_height: 2304,
                    max_pixel_rate: 280_000_000,
                    screen_content_tools: false,
                    chroma: ChromaSubsampling::Yuv420,
                    latency_tier: LatencyTier::UltraLow,
                },
            ]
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

#[cfg(target_os = "macos")]
struct MacosDisplayModeGuardWrapper(rc_capture_macos::DisplayModeGuard);

#[cfg(target_os = "macos")]
impl DisplayModeSessionGuard for MacosDisplayModeGuardWrapper {
    fn original_resolution(&self) -> Resolution {
        self.0.original_resolution()
    }

    fn switch_to(
        &mut self,
        target_w: u32,
        target_h: u32,
    ) -> std::result::Result<Resolution, String> {
        self.0.switch_to(target_w, target_h)
    }

    fn restore(&mut self) {
        self.0.restore();
    }
}

struct MacosClientPlatformHooks;

impl ClientPlatformHooks for MacosClientPlatformHooks {
    fn promote_current_thread_qos(&self) {
        #[cfg(target_os = "macos")]
        rc_capture_macos::promote_current_thread_qos();
    }

    fn begin_latency_critical_activity(
        &self,
        reason: &str,
        interactive: bool,
    ) -> Option<Box<dyn Any + Send>> {
        #[cfg(target_os = "macos")]
        {
            Some(Box::new(rc_capture_macos::LatencyCriticalActivity::begin(
                reason,
                interactive,
            )))
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (reason, interactive);
            None
        }
    }

    fn main_display_logical_resolution(&self) -> Option<Resolution> {
        #[cfg(target_os = "macos")]
        {
            rc_capture_macos::main_display_logical_resolution()
        }
        #[cfg(not(target_os = "macos"))]
        {
            None
        }
    }

    fn main_display_backing_resolution(&self) -> Option<Resolution> {
        #[cfg(target_os = "macos")]
        {
            rc_capture_macos::main_display_backing_resolution()
        }
        #[cfg(not(target_os = "macos"))]
        {
            None
        }
    }

    fn display_native_resolution(&self, display_id: Option<u32>) -> Option<Resolution> {
        #[cfg(target_os = "macos")]
        {
            rc_capture_macos::display_native_resolution(display_id)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = display_id;
            None
        }
    }

    fn list_main_display_modes(&self) -> Vec<PlatformDisplayMode> {
        #[cfg(target_os = "macos")]
        {
            rc_capture_macos::list_main_display_modes()
                .into_iter()
                .map(|m| PlatformDisplayMode {
                    width: m.width,
                    height: m.height,
                    is_hidpi: m.is_hidpi,
                })
                .collect()
        }
        #[cfg(not(target_os = "macos"))]
        {
            Vec::new()
        }
    }

    fn capture_display_mode_guard(&self) -> Option<Box<dyn DisplayModeSessionGuard>> {
        #[cfg(target_os = "macos")]
        {
            rc_capture_macos::DisplayModeGuard::capture_current().map(|g| {
                Box::new(MacosDisplayModeGuardWrapper(g)) as Box<dyn DisplayModeSessionGuard>
            })
        }
        #[cfg(not(target_os = "macos"))]
        {
            None
        }
    }

    fn capture_wallpaper_jpeg(&self, max_width: u32, max_height: u32) -> Option<Vec<u8>> {
        #[cfg(target_os = "macos")]
        {
            rc_capture_macos::main_display_wallpaper_jpeg(max_width, max_height)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (max_width, max_height);
            None
        }
    }

    fn lock_screen_now(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            rc_capture_macos::lock_screen_now()
        }
        #[cfg(not(target_os = "macos"))]
        {
            false
        }
    }

    fn wake_display_if_asleep(&self) -> std::result::Result<Option<Box<dyn Any + Send>>, String> {
        #[cfg(target_os = "macos")]
        {
            rc_capture_macos::wake_display_if_asleep(
                "RabbitControl 被控会话唤醒显示器",
                std::time::Duration::from_millis(2500),
            )
            .map(|opt| opt.map(|guard| Box::new(guard) as Box<dyn Any + Send>))
        }
        #[cfg(not(target_os = "macos"))]
        {
            Ok(None)
        }
    }

    fn is_display_asleep(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            rc_capture_macos::is_display_asleep(None)
        }
        #[cfg(not(target_os = "macos"))]
        {
            false
        }
    }

    fn is_screen_locked(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            rc_capture_macos::is_screen_locked()
        }
        #[cfg(not(target_os = "macos"))]
        {
            false
        }
    }

    fn current_system_username(&self) -> Option<String> {
        #[cfg(target_os = "macos")]
        {
            rc_capture_macos::current_system_username()
        }
        #[cfg(not(target_os = "macos"))]
        {
            None
        }
    }

    fn verify_system_password(
        &self,
        username: Option<&str>,
        password: &str,
    ) -> std::result::Result<bool, String> {
        #[cfg(target_os = "macos")]
        {
            rc_capture_macos::verify_system_password(username, password)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (username, password);
            Err("system password verification is only supported on macOS".to_string())
        }
    }

    fn set_privacy_curtain(
        &self,
        mode: &str,
        preset: &str,
        custom_image_bytes: Option<&[u8]>,
    ) -> std::result::Result<(), String> {
        #[cfg(target_os = "macos")]
        {
            rc_capture_macos::set_privacy_curtain(mode, preset, custom_image_bytes)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (mode, preset, custom_image_bytes);
            Err("privacy curtain is only supported on macOS".to_string())
        }
    }

    fn clear_privacy_curtain(&self) {
        #[cfg(target_os = "macos")]
        rc_capture_macos::clear_privacy_curtain();
    }

    fn set_host_system_muted(&self, muted: bool) -> std::result::Result<bool, String> {
        #[cfg(target_os = "macos")]
        {
            rc_audio_macos::set_host_system_muted(muted)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = muted;
            Err("host system audio mute is only supported on macOS".to_string())
        }
    }

    fn restore_host_system_audio(&self) {
        #[cfg(target_os = "macos")]
        rc_audio_macos::restore_host_system_audio();
    }

    fn clear_host_audio_snapshot(&self) {
        #[cfg(target_os = "macos")]
        rc_audio_macos::clear_host_audio_snapshot();
    }

    fn list_displays(&self) -> Vec<PlatformDisplayInfo> {
        #[cfg(target_os = "macos")]
        {
            rc_capture_macos::list_online_displays()
                .into_iter()
                .map(|d| PlatformDisplayInfo {
                    id: d.id,
                    name: d.name,
                    width: d.width,
                    height: d.height,
                    origin_x: d.origin_x,
                    origin_y: d.origin_y,
                    is_main: d.is_main,
                    is_virtual: d.is_virtual,
                })
                .collect()
        }
        #[cfg(not(target_os = "macos"))]
        {
            Vec::new()
        }
    }

    fn create_virtual_display(
        &self,
        width: u32,
        height: u32,
        hidpi: bool,
    ) -> std::result::Result<PlatformDisplayInfo, String> {
        #[cfg(target_os = "macos")]
        {
            rc_capture_macos::create_virtual_display(width, height, hidpi).map(|d| {
                PlatformDisplayInfo {
                    id: d.id,
                    name: d.name,
                    width: d.width,
                    height: d.height,
                    origin_x: d.origin_x,
                    origin_y: d.origin_y,
                    is_main: d.is_main,
                    is_virtual: d.is_virtual,
                }
            })
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (width, height, hidpi);
            Err("virtual display is only supported on macOS".to_string())
        }
    }

    fn destroy_virtual_display(&self, display_id: u32) -> bool {
        #[cfg(target_os = "macos")]
        {
            rc_capture_macos::destroy_virtual_display(display_id)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = display_id;
            false
        }
    }

    fn destroy_all_virtual_displays(&self) {
        #[cfg(target_os = "macos")]
        rc_capture_macos::destroy_all_virtual_displays();
    }

    fn create_main_display_injector(&self) -> Option<Box<dyn InputInjector>> {
        #[cfg(target_os = "macos")]
        {
            rc_input_macos::InputBridge::for_main_display()
                .ok()
                .map(|b| Box::new(InputActivityInjector::new(b)) as Box<dyn InputInjector>)
        }
        #[cfg(not(target_os = "macos"))]
        {
            None
        }
    }

    fn create_hardware_renderer(
        &self,
        width: u32,
        height: u32,
        session_start: Instant,
        preallocated: Option<&PreallocatedRenderSurface>,
    ) -> std::result::Result<HardwareRendererOutput, String> {
        #[cfg(target_os = "macos")]
        {
            let metal_cfg = rc_render_macos::MetalRendererConfig {
                size: (width, height),
                vsync: false,
                session_start: Some(session_start),
                cursor_compositing: true,
                async_present: true,
            };
            let metal = match preallocated {
                Some(surface) => {
                    let raw = surface.raw_ptr() as *mut std::ffi::c_void;
                    rc_render_macos::MetalRenderer::from_raw_layer(raw, metal_cfg)
                        .map_err(|e| e.to_string())?
                }
                None => {
                    rc_render_macos::MetalRenderer::new(metal_cfg).map_err(|e| e.to_string())?
                }
            };
            let layer_addr = metal.layer_ptr() as usize;
            Ok(HardwareRendererOutput {
                renderer: Box::new(metal),
                layer_addr,
                label: "metal",
            })
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (width, height, session_start, preallocated);
            Err("Metal renderer is only supported on macOS".to_string())
        }
    }

    fn resolve_system_proxy(&self) -> Option<ProxyConfig> {
        #[cfg(target_os = "macos")]
        {
            let out = std::process::Command::new("/usr/sbin/scutil")
                .arg("--proxy")
                .output()
                .ok()?;
            if !out.status.success() {
                return None;
            }
            let stdout = String::from_utf8_lossy(&out.stdout);
            parse_scutil_proxy_output(&stdout)
        }
        #[cfg(not(target_os = "macos"))]
        {
            None
        }
    }

    fn primary_mac_address(&self) -> Option<String> {
        #[cfg(target_os = "macos")]
        {
            resolve_primary_mac_address()
        }
        #[cfg(not(target_os = "macos"))]
        {
            None
        }
    }

    fn device_hardware_info(&self) -> DeviceHardwareInfo {
        #[cfg(target_os = "macos")]
        {
            static DEVICE_HARDWARE_INFO_CACHE: OnceLock<DeviceHardwareInfo> = OnceLock::new();
            DEVICE_HARDWARE_INFO_CACHE
                .get_or_init(collect_macos_device_hardware_info)
                .clone()
        }
        #[cfg(not(target_os = "macos"))]
        {
            DeviceHardwareInfo::default()
        }
    }

    fn poll_host_cursor_shape(&self) -> Option<rc_client_core::platform::HostCursorSnapshot> {
        #[cfg(target_os = "macos")]
        {
            rc_capture_macos::poll_host_cursor_shape().map(|c| {
                rc_client_core::platform::HostCursorSnapshot {
                    visible: c.visible,
                    shape_id: c.shape_id,
                    width: c.width,
                    height: c.height,
                    hotspot_x: c.hotspot_x,
                    hotspot_y: c.hotspot_y,
                    scale_pct: c.scale_pct,
                    bgra: c.bgra,
                }
            })
        }
        #[cfg(not(target_os = "macos"))]
        {
            None
        }
    }

    fn display_max_refresh_hz(&self, display_id: Option<u32>) -> Option<u32> {
        #[cfg(target_os = "macos")]
        {
            rc_capture_macos::display_max_refresh_hz(display_id)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = display_id;
            None
        }
    }
}

#[cfg(target_os = "macos")]
fn run_stdout_trimmed(bin: &str, args: &[&str]) -> Option<String> {
    let out = std::process::Command::new(bin).args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(target_os = "macos")]
fn resolve_primary_mac_address() -> Option<String> {
    let default_if = std::process::Command::new("/sbin/route")
        .args(["-n", "get", "default"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| parse_default_route_interface(&String::from_utf8_lossy(&o.stdout)));

    if let Some(ref iface) = default_if {
        if let Some(out) = run_stdout_trimmed("/usr/sbin/networksetup", &["-getmacaddress", iface])
        {
            if let Some(mac) = parse_networksetup_mac_output(&out) {
                return Some(mac);
            }
        }
        if let Some(out) = run_stdout_trimmed("/sbin/ifconfig", &[iface]) {
            if let Some(mac) = parse_ifconfig_mac(&out) {
                return Some(mac);
            }
        }
    }

    if let Some(ports_out) =
        run_stdout_trimmed("/usr/sbin/networksetup", &["-listallhardwareports"])
    {
        if let Some(mac) = parse_networksetup_hardware_ports_mac(&ports_out, default_if.as_deref())
        {
            return Some(mac);
        }
    }

    let all_out = run_stdout_trimmed("/sbin/ifconfig", &["-a"])?;
    parse_ifconfig_all_primary_mac(&all_out, default_if.as_deref())
}

#[cfg(target_os = "macos")]
fn collect_macos_device_hardware_info() -> DeviceHardwareInfo {
    let cpu_model = run_stdout_trimmed("/usr/sbin/sysctl", &["-n", "machdep.cpu.brand_string"])
        .map(|s| parse_sysctl_cpu_brand(&s))
        .unwrap_or_default();
    let total_memory_mb = run_stdout_trimmed("/usr/sbin/sysctl", &["-n", "hw.memsize"])
        .map(|s| parse_sysctl_memsize_mb(&s))
        .unwrap_or(0);
    let os_version = run_stdout_trimmed("/usr/bin/sw_vers", &["-productVersion"])
        .map(|s| parse_sw_vers_product_version(&s))
        .unwrap_or_default();
    let profiler_json = run_stdout_trimmed(
        "/usr/sbin/system_profiler",
        &["SPDisplaysDataType", "-json"],
    );
    let gpu_model = resolve_macos_gpu_model(profiler_json.as_deref(), &cpu_model);
    let mac_address = resolve_primary_mac_address().unwrap_or_default();

    DeviceHardwareInfo {
        cpu_model,
        mac_address,
        total_memory_mb,
        os_version,
        gpu_model,
    }
    .sanitized()
}

/// 清洗并解析 `sysctl -n machdep.cpu.brand_string` 输出的 CPU 型号字符串。
pub fn parse_sysctl_cpu_brand(output: &str) -> String {
    output
        .chars()
        .filter(|&ch| !ch.is_control() && ch != '\0')
        .collect::<String>()
        .trim()
        .to_string()
}

/// 解析 `sysctl -n hw.memsize` 输出的字节数并换算为 MiB（除以 `1048576`）。
pub fn parse_sysctl_memsize_mb(output: &str) -> u64 {
    output
        .trim()
        .parse::<u64>()
        .ok()
        .map(|bytes| bytes / 1_048_576)
        .unwrap_or(0)
}

/// 清洗并解析 `sw_vers -productVersion` 输出的 macOS 版本号（如 `"27.2"` / `"15.3"`）。
pub fn parse_sw_vers_product_version(output: &str) -> String {
    output
        .chars()
        .filter(|&ch| !ch.is_control() && ch != '\0')
        .collect::<String>()
        .trim()
        .to_string()
}

/// 解析 `system_profiler SPDisplaysDataType -json` 输出中的 GPU Chipset Model（优先 `sppci_model`，回退 `_name`）。
pub fn parse_system_profiler_gpu_model(json_output: &str) -> Option<String> {
    let val: serde_json::Value = serde_json::from_str(json_output).ok()?;
    let displays = val.get("SPDisplaysDataType")?.as_array()?;
    let mut models: Vec<String> = Vec::new();

    for entry in displays {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        if let Some(dev_type) = obj.get("sppci_device_type").and_then(|v| v.as_str()) {
            if dev_type != "spdisplays_gpu" {
                continue;
            }
        }
        let raw_model = obj
            .get("sppci_model")
            .and_then(|v| v.as_str())
            .or_else(|| obj.get("_name").and_then(|v| v.as_str()));
        if let Some(model) = raw_model {
            let cleaned = parse_sysctl_cpu_brand(model);
            if !cleaned.is_empty() && !models.contains(&cleaned) {
                models.push(cleaned);
            }
        }
    }

    if models.is_empty() {
        None
    } else {
        Some(models.join(" / "))
    }
}

/// 结合 `system_profiler` JSON 与 CPU 型号推导 macOS 显卡型号：
/// 优先采用 `system_profiler` 提取的 Chipset Model；失败时仅对 Apple Silicon（统一内存 GPU）回落至 `cpu_model`，其余返回空串。
pub fn resolve_macos_gpu_model(profiler_json: Option<&str>, cpu_model: &str) -> String {
    if let Some(gpu) = profiler_json.and_then(parse_system_profiler_gpu_model) {
        return gpu;
    }
    let trimmed_cpu = parse_sysctl_cpu_brand(cpu_model);
    if trimmed_cpu.to_ascii_lowercase().starts_with("apple ") {
        return trimmed_cpu;
    }
    String::new()
}

/// 解析 macOS `scutil --proxy` 标准输出中的系统代理设置。
///
/// 仅提取顶层字典中已启用的代理项，按 `SOCKS5` → `HTTPS (HTTP CONNECT)` → `HTTP` 优先级返回首个
/// 经 [`ProxyConfig::validate`] 校验合法的代理端点；未启用或解析失败时返回 `None`，交由核心层环境变量兜底。
pub fn parse_scutil_proxy_output(output: &str) -> Option<ProxyConfig> {
    let mut top_level: HashMap<&str, &str> = HashMap::new();
    let mut brace_depth: usize = 0;

    for raw_line in output.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if line == "}" {
            brace_depth = brace_depth.saturating_sub(1);
            continue;
        }
        if line.ends_with('{') {
            brace_depth = brace_depth.saturating_add(1);
            continue;
        }
        if brace_depth == 1 {
            if let Some((k, v)) = line.split_once(':') {
                let key = k.trim();
                let val = v.trim();
                if !key.is_empty() {
                    top_level.insert(key, val);
                }
            }
        }
    }

    let candidates: [(&str, &str, &str, ProxyProtocol); 3] = [
        (
            "SOCKSEnable",
            "SOCKSProxy",
            "SOCKSPort",
            ProxyProtocol::Socks5,
        ),
        (
            "HTTPSEnable",
            "HTTPSProxy",
            "HTTPSPort",
            ProxyProtocol::Http,
        ),
        ("HTTPEnable", "HTTPProxy", "HTTPPort", ProxyProtocol::Http),
    ];

    for (enable_key, host_key, port_key, protocol) in candidates {
        let enabled = top_level
            .get(enable_key)
            .is_some_and(|v| v.trim() == "1" || v.eq_ignore_ascii_case("true"));
        if !enabled {
            continue;
        }
        let Some(raw_host) = top_level.get(host_key).map(|v| v.trim()) else {
            continue;
        };
        let Some(raw_port) = top_level.get(port_key).map(|v| v.trim()) else {
            continue;
        };
        let Ok(port) = raw_port.parse::<u16>() else {
            continue;
        };
        if raw_host.is_empty() || port == 0 {
            continue;
        }
        let cfg = ProxyConfig {
            mode: ProxyMode::Manual,
            protocol: Some(protocol),
            host: raw_host.to_string(),
            port,
            username: None,
            password: None,
        };
        if cfg.validate().is_ok() {
            return Some(cfg);
        }
    }

    None
}

/// 校验 macOS 网络接口名是否安全（防命令行标志注入与非法字符）。
fn is_valid_interface_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 32
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

/// 解析 macOS `route -n get default` 输出中的默认路由网络接口名（如 `"en0"`）。
pub fn parse_default_route_interface(output: &str) -> Option<String> {
    for raw_line in output.lines() {
        let line = raw_line.trim();
        if let Some(rest) = line.strip_prefix("interface:") {
            let iface = rest.trim();
            if is_valid_interface_name(iface) {
                return Some(iface.to_string());
            }
        }
    }
    None
}

/// 判断 MAC 地址是否为 macOS 26/27 非特权 `ifconfig` 返回的 Wi-Fi 隐私保护占位假 MAC（`02:00:00:00:00:00`）。
///
/// 仅精确拦截 `02:00:00:00:00:00` / `02-00-00-00-00-00`（不依赖 `normalize_mac_addr`，避免新版 `core` 拦截后出现逻辑互斥），
/// 放行其他合法单播 MAC（如 `02:11:22:33:44:55`）。
pub fn is_placeholder_mac(mac: &str) -> bool {
    let trimmed = mac.trim();
    let sep = if trimmed.contains(':') {
        ':'
    } else if trimmed.contains('-') {
        '-'
    } else {
        return false;
    };
    let mut parts = trimmed.split(sep);
    let mut bytes = [0u8; 6];
    for slot in &mut bytes {
        let Some(part) = parts.next() else {
            return false;
        };
        if part.len() != 2 || !part.bytes().all(|b| b.is_ascii_hexdigit()) {
            return false;
        }
        let Ok(val) = u8::from_str_radix(part, 16) else {
            return false;
        };
        *slot = val;
    }
    parts.next().is_none() && bytes == [0x02, 0x00, 0x00, 0x00, 0x00, 0x00]
}

/// 解析 `/usr/sbin/networksetup -getmacaddress <iface>` 输出中的合法非占位单播 MAC 地址
/// （如 `Ethernet Address: f8:4d:89:81:29:c0 (Device: en0)`），归一化为小写 `aa:bb:cc:dd:ee:ff`。
pub fn parse_networksetup_mac_output(output: &str) -> Option<String> {
    for raw_line in output.lines() {
        let line = raw_line.trim();
        let Some((key, rest)) = line.split_once(':') else {
            continue;
        };
        if !key.trim().eq_ignore_ascii_case("Ethernet Address") {
            continue;
        }
        let Some(raw_mac) = rest.split_whitespace().next() else {
            continue;
        };
        if let Some(norm) = rc_client_core::wol::normalize_mac_addr(raw_mac) {
            if !is_placeholder_mac(&norm) {
                return Some(norm);
            }
        }
    }
    None
}

/// 解析 `/usr/sbin/networksetup -listallhardwareports` 输出中的合法非占位单播 MAC 地址：
/// 1. 优先匹配 `preferred_if`（默认路由接口，如 `en0`）；
/// 2. 否则按最小序号 `en<N>` 顺序返回首个合法非占位单播 MAC。
pub fn parse_networksetup_hardware_ports_mac(
    output: &str,
    preferred_if: Option<&str>,
) -> Option<String> {
    struct PortEntry {
        name: String,
        mac: String,
    }

    let mut entries: Vec<PortEntry> = Vec::new();
    let mut cur_device: Option<String> = None;
    let mut cur_mac: Option<String> = None;

    let flush =
        |entries: &mut Vec<PortEntry>, device: &mut Option<String>, mac: &mut Option<String>| {
            if let (Some(name), Some(addr)) = (device.take(), mac.take()) {
                entries.push(PortEntry { name, mac: addr });
            } else {
                *device = None;
                *mac = None;
            }
        };

    for raw_line in output.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with("VLAN Configurations") {
            flush(&mut entries, &mut cur_device, &mut cur_mac);
            continue;
        }
        let Some((key, rest)) = line.split_once(':') else {
            continue;
        };
        let key_trimmed = key.trim();
        if key_trimmed.eq_ignore_ascii_case("Hardware Port") {
            flush(&mut entries, &mut cur_device, &mut cur_mac);
        } else if key_trimmed.eq_ignore_ascii_case("Device") {
            let iface = rest.trim();
            if is_valid_interface_name(iface) {
                cur_device = Some(iface.to_string());
            }
        } else if key_trimmed.eq_ignore_ascii_case("Ethernet Address") {
            if let Some(raw_mac) = rest.split_whitespace().next() {
                if let Some(norm) = rc_client_core::wol::normalize_mac_addr(raw_mac) {
                    if !is_placeholder_mac(&norm) {
                        cur_mac = Some(norm);
                    }
                }
            }
        }
    }
    flush(&mut entries, &mut cur_device, &mut cur_mac);

    if let Some(pref) = preferred_if {
        if let Some(hit) = entries.iter().find(|e| e.name == pref) {
            return Some(hit.mac.clone());
        }
    }

    let mut en_candidates: Vec<(u32, &str)> = entries
        .iter()
        .filter_map(|e| {
            let idx = parse_en_interface_index(&e.name)?;
            Some((idx, e.mac.as_str()))
        })
        .collect();
    en_candidates.sort_by_key(|&(idx, _)| idx);
    en_candidates.first().map(|&(_, mac)| mac.to_string())
}

/// 解析单个接口 `ifconfig <iface>` 输出中的合法单播 MAC 地址并经核心层归一化为小写 `aa:bb:cc:dd:ee:ff`。
///
/// 自动过滤 macOS 26/27 非特权 `ifconfig` 返回的隐私打码占位 MAC（`02:00:00:00:00:00`）。
pub fn parse_ifconfig_mac(output: &str) -> Option<String> {
    for raw_line in output.lines() {
        let line = raw_line.trim();
        let mut parts = line.split_whitespace();
        let Some(key) = parts.next() else {
            continue;
        };
        if key == "ether" || key == "lladdr" {
            if let Some(raw_mac) = parts.next() {
                if let Some(norm) = rc_client_core::wol::normalize_mac_addr(raw_mac) {
                    if !is_placeholder_mac(&norm) {
                        return Some(norm);
                    }
                }
            }
        }
    }
    None
}

/// 解析物理以太网/Wi-Fi 接口名 `en<N>` 的数字序号，用于回退选择主网卡。
fn parse_en_interface_index(name: &str) -> Option<u32> {
    let rest = name.strip_prefix("en")?;
    if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    rest.parse::<u32>().ok()
}

/// 从 `ifconfig -a` 全量输出中提取主网卡合法单播 MAC 地址：
/// 1. 优先采用 `preferred_if`（默认路由接口，如 `en0`）上的合法单播 MAC；
/// 2. 若默认路由为无以太网 MAC 的隧道接口（如 VPN `utun*`），回退至 `status: active` 的最小序号 `en<N>`；
/// 3. 仍无匹配时回退至任意带合法单播 MAC 的最小序号 `en<N>`（排除 `lo*`/`awdl*`/`llw*`/`utun*` 等虚拟接口）。
pub fn parse_ifconfig_all_primary_mac(output: &str, preferred_if: Option<&str>) -> Option<String> {
    struct IfaceEntry {
        name: String,
        mac: String,
        active: bool,
    }

    let mut entries: Vec<IfaceEntry> = Vec::new();
    let mut cur_name: Option<String> = None;
    let mut cur_mac: Option<String> = None;
    let mut cur_active = false;

    let flush = |entries: &mut Vec<IfaceEntry>,
                 name: &mut Option<String>,
                 mac: &mut Option<String>,
                 active: &mut bool| {
        if let (Some(n), Some(m)) = (name.take(), mac.take()) {
            entries.push(IfaceEntry {
                name: n,
                mac: m,
                active: *active,
            });
        } else {
            *name = None;
            *mac = None;
        }
        *active = false;
    };

    for raw_line in output.lines() {
        let is_header = !raw_line.starts_with(char::is_whitespace) && raw_line.contains(':');
        if is_header {
            flush(&mut entries, &mut cur_name, &mut cur_mac, &mut cur_active);
            if let Some((ifname, _)) = raw_line.split_once(':') {
                let trimmed = ifname.trim();
                if is_valid_interface_name(trimmed) {
                    cur_name = Some(trimmed.to_string());
                }
            }
            continue;
        }
        if cur_name.is_none() {
            continue;
        }
        let trimmed = raw_line.trim();
        if cur_mac.is_none() {
            if let Some(mac) = parse_ifconfig_mac(trimmed) {
                cur_mac = Some(mac);
            }
        }
        if let Some(status_val) = trimmed.strip_prefix("status:") {
            if status_val.trim().eq_ignore_ascii_case("active") {
                cur_active = true;
            }
        }
    }
    flush(&mut entries, &mut cur_name, &mut cur_mac, &mut cur_active);

    if let Some(pref) = preferred_if {
        if let Some(hit) = entries.iter().find(|e| e.name == pref) {
            return Some(hit.mac.clone());
        }
    }

    let mut en_candidates: Vec<(u32, bool, &str)> = entries
        .iter()
        .filter_map(|e| {
            let idx = parse_en_interface_index(&e.name)?;
            Some((idx, e.active, e.mac.as_str()))
        })
        .collect();
    en_candidates.sort_by_key(|&(idx, active, _)| (!active, idx));
    en_candidates.first().map(|&(_, _, mac)| mac.to_string())
}

#[cfg(target_os = "macos")]
enum AsyncInjectOp {
    Event(rc_input::InputEvent),
    SetScreenSize(u32, u32),
    SetScreenBounds(f64, f64, u32, u32),
}

#[cfg(target_os = "macos")]
struct AsyncInjectState {
    queue: std::collections::VecDeque<AsyncInjectOp>,
    closed: bool,
}

#[cfg(target_os = "macos")]
const MAX_ASYNC_INPUT_QUEUE: usize = 4096;

/// 非阻塞输入注入包装：将真机 `CGEventPost` WindowServer Mach IPC 卸载到专用
/// `QOS_CLASS_USER_INTERACTIVE` 后台线程，防止窗口拖拽期间 `CGEventPost` 同步阻塞
/// `HostSession::tick()` 120Hz 视频采集/编码/发包循环；队尾连续 `MouseMove` 原地合并，
/// 按钮/按键/滚轮与屏幕尺寸更新严格保序，Drop 时优雅排空收尾事件（不丢松键/松鼠）。
#[cfg(target_os = "macos")]
enum InputActivityInjector<I: InputInjector + Send + 'static = rc_input_macos::InputBridge> {
    Async {
        state: Arc<(std::sync::Mutex<AsyncInjectState>, std::sync::Condvar)>,
        worker: Option<std::thread::JoinHandle<()>>,
    },
    Sync(I),
}

#[cfg(target_os = "macos")]
impl<I: InputInjector + Send + 'static> InputActivityInjector<I> {
    fn new(bridge: I) -> Self {
        let state = Arc::new((
            std::sync::Mutex::new(AsyncInjectState {
                queue: std::collections::VecDeque::with_capacity(64),
                closed: false,
            }),
            std::sync::Condvar::new(),
        ));
        let bridge_handoff = Arc::new(std::sync::Mutex::new(Some(bridge)));
        let worker_state = Arc::clone(&state);
        let worker_handoff = Arc::clone(&bridge_handoff);
        match std::thread::Builder::new()
            .name("rc-input-inject".to_string())
            .spawn(move || {
                rc_capture_macos::promote_current_thread_qos();
                let Some(mut bridge) = worker_handoff
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take()
                else {
                    return;
                };
                let mut local_ops = Vec::with_capacity(64);
                let mut event_batch = Vec::with_capacity(32);
                loop {
                    {
                        let (lock, cv) = &*worker_state;
                        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                        while guard.queue.is_empty() && !guard.closed {
                            guard = cv.wait(guard).unwrap_or_else(|e| e.into_inner());
                        }
                        if guard.queue.is_empty() && guard.closed {
                            break;
                        }
                        local_ops.extend(guard.queue.drain(..));
                    }
                    for op in local_ops.drain(..) {
                        match op {
                            AsyncInjectOp::Event(ev) => {
                                if matches!(ev, rc_input::InputEvent::MouseMove { .. })
                                    && matches!(
                                        event_batch.last(),
                                        Some(rc_input::InputEvent::MouseMove { .. })
                                    )
                                {
                                    *event_batch.last_mut().expect("non-empty") = ev;
                                } else {
                                    event_batch.push(ev);
                                }
                            }
                            AsyncInjectOp::SetScreenSize(w, h) => {
                                if !event_batch.is_empty() {
                                    let _ = bridge.inject(&event_batch);
                                    event_batch.clear();
                                }
                                bridge.set_screen_size(w, h);
                            }
                            AsyncInjectOp::SetScreenBounds(ox, oy, w, h) => {
                                if !event_batch.is_empty() {
                                    let _ = bridge.inject(&event_batch);
                                    event_batch.clear();
                                }
                                bridge.set_screen_bounds(ox, oy, w, h);
                            }
                        }
                    }
                    if !event_batch.is_empty() {
                        let _ = bridge.inject(&event_batch);
                        event_batch.clear();
                    }
                }
            }) {
            Ok(worker) => Self::Async {
                state,
                worker: Some(worker),
            },
            Err(_) => {
                let bridge = bridge_handoff
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take()
                    .expect("spawn failed before worker could take bridge");
                Self::Sync(bridge)
            }
        }
    }
}

#[cfg(target_os = "macos")]
impl<I: InputInjector + Send + 'static> Drop for InputActivityInjector<I> {
    fn drop(&mut self) {
        if let Self::Async { state, worker } = self {
            let (lock, cv) = &**state;
            {
                let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                guard.closed = true;
            }
            cv.notify_one();
            if let Some(handle) = worker.take() {
                let _ = handle.join();
            }
        }
    }
}

#[cfg(target_os = "macos")]
impl<I: InputInjector + Send + 'static> InputInjector for InputActivityInjector<I> {
    fn inject(&mut self, events: &[rc_input::InputEvent]) -> Result<()> {
        if events.is_empty() {
            return Ok(());
        }
        rc_capture_macos::notify_input_activity();
        match self {
            Self::Async { state, .. } => {
                let (lock, cv) = &**state;
                let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                for ev in events {
                    let is_move = matches!(ev, rc_input::InputEvent::MouseMove { .. });
                    let is_release = matches!(
                        ev,
                        rc_input::InputEvent::Key { pressed: false, .. }
                            | rc_input::InputEvent::MouseButton { pressed: false, .. }
                    );
                    if is_move
                        && matches!(
                            guard.queue.back(),
                            Some(AsyncInjectOp::Event(rc_input::InputEvent::MouseMove { .. }))
                        )
                    {
                        *guard.queue.back_mut().expect("non-empty") = AsyncInjectOp::Event(*ev);
                        continue;
                    }
                    if guard.queue.len() >= MAX_ASYNC_INPUT_QUEUE {
                        if is_move {
                            continue;
                        }
                        // 仅允许淘汰滚轮或「紧邻下一项仍为 MouseMove」的冗余移动，绝不删按钮前定位移动，
                        // 且松键/松鼠释放事件永不丢弃（防止卡键/卡拖拽）。
                        let evict_idx =
                            guard.queue.iter().enumerate().find_map(|(i, op)| match op {
                                AsyncInjectOp::Event(
                                    rc_input::InputEvent::MouseWheel { .. }
                                    | rc_input::InputEvent::MouseWheelPixel { .. },
                                ) => Some(i),
                                AsyncInjectOp::Event(rc_input::InputEvent::MouseMove {
                                    ..
                                }) if matches!(
                                    guard.queue.get(i + 1),
                                    Some(AsyncInjectOp::Event(
                                        rc_input::InputEvent::MouseMove { .. }
                                    ))
                                ) =>
                                {
                                    Some(i)
                                }
                                _ => None,
                            });
                        if let Some(pos) = evict_idx {
                            guard.queue.remove(pos);
                        } else if !is_release {
                            continue;
                        }
                    }
                    guard.queue.push_back(AsyncInjectOp::Event(*ev));
                }
                drop(guard);
                cv.notify_one();
                Ok(())
            }
            Self::Sync(bridge) => bridge.inject(events),
        }
    }

    fn set_screen_size(&mut self, w: u32, h: u32) {
        match self {
            Self::Async { state, .. } => {
                let (lock, cv) = &**state;
                {
                    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                    if matches!(guard.queue.back(), Some(AsyncInjectOp::SetScreenSize(..))) {
                        *guard.queue.back_mut().expect("non-empty") =
                            AsyncInjectOp::SetScreenSize(w, h);
                    } else {
                        guard.queue.push_back(AsyncInjectOp::SetScreenSize(w, h));
                    }
                }
                cv.notify_one();
            }
            Self::Sync(bridge) => bridge.set_screen_size(w, h),
        }
    }

    fn set_screen_bounds(&mut self, origin_x: f64, origin_y: f64, w: u32, h: u32) {
        match self {
            Self::Async { state, .. } => {
                let (lock, cv) = &**state;
                {
                    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                    if matches!(guard.queue.back(), Some(AsyncInjectOp::SetScreenBounds(..))) {
                        *guard.queue.back_mut().expect("non-empty") =
                            AsyncInjectOp::SetScreenBounds(origin_x, origin_y, w, h);
                    } else {
                        guard
                            .queue
                            .push_back(AsyncInjectOp::SetScreenBounds(origin_x, origin_y, w, h));
                    }
                }
                cv.notify_one();
            }
            Self::Sync(bridge) => bridge.set_screen_bounds(origin_x, origin_y, w, h),
        }
    }
}

/// 幂等注册全部 macOS 硬件提供者与原生钩子（应在主程序/Agent/CLI 入口最早阶段调用）。
pub fn register_all() {
    let _ = rc_pipeline::register_platform_provider(Arc::new(MacosMediaProvider));
    let _ = rc_audio_macos::register();
    let _ = rc_clipboard_macos::register();
    let _ = rc_client_core::platform::register_platform_hooks(Arc::new(MacosClientPlatformHooks));
    net_iface_macos::register();
    mdns_macos::register();
}

#[cfg(test)]
mod tests;
