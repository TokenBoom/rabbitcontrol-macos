//! `rc-cli probe`：采集/编码/解码后端探测。
//!
//! macOS 上通过 preflight 权限 API（零弹窗）与 `rc-pipeline` 编解码工厂如实探测
//! ScreenCaptureKit 权限与 VideoToolbox 硬件编解码可用性，同时保留 `fake-loopback`
//! 兜底条目；其他平台优雅退回 `fake-loopback`。

use std::process::ExitCode;

use super::{CliResult, ProbeArgs};

/// 平台权限探测明细（目前用于 macOS 三重授权，其他平台为 `None`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CapturePermissions {
    screen_recording: bool,
    accessibility: bool,
    input_monitoring: bool,
}

/// 采集后端探测结果。
#[derive(Debug, Clone, PartialEq, Eq)]
struct CaptureProbe {
    available: bool,
    backend: String,
    reason: Option<String>,
    permissions: Option<CapturePermissions>,
}

/// 编码 / 解码后端探测条目。
#[derive(Debug, Clone, PartialEq, Eq)]
struct CodecProbe {
    codec: String,
    hardware: bool,
    backend: String,
    available: bool,
}

/// 完整探测报告（数据模型平台无关，与 JSON/文本渲染逻辑解耦）。
#[derive(Debug, Clone, PartialEq, Eq)]
struct ProbeReport {
    capture: CaptureProbe,
    encoders: Vec<CodecProbe>,
    decoders: Vec<CodecProbe>,
    platform: &'static str,
    arch: &'static str,
    core_build_info: rc_client_core::version::CoreBuildInfo,
}

/// 执行 `probe` 子命令。探测本身不会失败（兜底假后端恒可用）。
pub fn run(args: &ProbeArgs) -> CliResult<ExitCode> {
    let report = probe_backends();
    if args.json {
        println!("{}", render_json(&report));
    } else {
        println!("{}", render_human(&report));
    }
    Ok(ExitCode::SUCCESS)
}

/// 探测当前平台的采集与编解码后端。
///
/// 按铁律 5，`#[cfg(target_os = "macos")]` 只集中在本探测工厂内，
/// 其余业务逻辑与 JSON/文本格式化均保持平台无关。
fn probe_backends() -> ProbeReport {
    let fake_codec = || CodecProbe {
        codec: "h264".to_string(),
        hardware: false,
        backend: "fake-loopback".to_string(),
        available: true,
    };

    #[cfg(target_os = "macos")]
    {
        // 绝不启动 SCStream、绝不触发系统权限弹窗：只走 preflight API。
        let perms = rc_capture_macos::PermissionStatus::check();
        let reason = (!perms.screen_recording)
            .then(|| "screen recording permission not granted".to_string());
        let capture = CaptureProbe {
            available: perms.screen_recording,
            backend: "sck".to_string(),
            reason,
            permissions: Some(CapturePermissions {
                screen_recording: perms.screen_recording,
                accessibility: perms.accessibility,
                input_monitoring: perms.input_monitoring,
            }),
        };

        let h264_cfg = rc_pipeline::PipelineConfig {
            codec: rc_encode::Codec::H264,
            prefer_hardware: true,
            ..rc_pipeline::PipelineConfig::default()
        };
        let hevc_cfg = rc_pipeline::PipelineConfig {
            codec: rc_encode::Codec::Hevc,
            prefer_hardware: true,
            ..rc_pipeline::PipelineConfig::default()
        };
        let av1_cfg = rc_pipeline::PipelineConfig {
            codec: rc_encode::Codec::Av1,
            prefer_hardware: true,
            ..rc_pipeline::PipelineConfig::default()
        };
        let vt_h264_encoder_ok = matches!(
            rc_pipeline::select_encoder_labeled(&h264_cfg),
            Ok((_, "videotoolbox"))
        );
        let vt_hevc_encoder_ok = matches!(
            rc_pipeline::select_encoder_labeled(&hevc_cfg),
            Ok((_, "videotoolbox"))
        );
        let vt_h264_decoder_ok = matches!(
            rc_pipeline::select_hardware_decoder_labeled(&h264_cfg),
            Ok((_, "videotoolbox"))
        );
        let vt_hevc_decoder_ok = matches!(
            rc_pipeline::select_hardware_decoder_labeled(&hevc_cfg),
            Ok((_, "videotoolbox"))
        );
        let vt_av1_decoder_ok = matches!(
            rc_pipeline::select_hardware_decoder_labeled(&av1_cfg),
            Ok((_, "videotoolbox"))
        );

        ProbeReport {
            capture,
            // Apple VideoToolbox 仅提供 H.264 与 HEVC 硬件编码，绝不虚报 AV1 硬编。
            encoders: vec![
                CodecProbe {
                    codec: "h264".to_string(),
                    hardware: true,
                    backend: "videotoolbox".to_string(),
                    available: vt_h264_encoder_ok,
                },
                CodecProbe {
                    codec: "hevc".to_string(),
                    hardware: true,
                    backend: "videotoolbox".to_string(),
                    available: vt_hevc_encoder_ok,
                },
                fake_codec(),
            ],
            decoders: vec![
                CodecProbe {
                    codec: "h264".to_string(),
                    hardware: true,
                    backend: "videotoolbox".to_string(),
                    available: vt_h264_decoder_ok,
                },
                CodecProbe {
                    codec: "hevc".to_string(),
                    hardware: true,
                    backend: "videotoolbox".to_string(),
                    available: vt_hevc_decoder_ok,
                },
                CodecProbe {
                    codec: "av1".to_string(),
                    hardware: true,
                    backend: "videotoolbox".to_string(),
                    available: vt_av1_decoder_ok,
                },
                fake_codec(),
            ],
            platform: platform(),
            arch: arch(),
            core_build_info: rc_client_core::version::core_build_info(),
        }
    }

    #[cfg(not(target_os = "macos"))]
    {
        ProbeReport {
            capture: CaptureProbe {
                available: true,
                backend: "fake-loopback".to_string(),
                reason: None,
                permissions: None,
            },
            encoders: vec![fake_codec()],
            decoders: vec![fake_codec()],
            platform: platform(),
            arch: arch(),
            core_build_info: rc_client_core::version::core_build_info(),
        }
    }
}

/// 当前平台名（与任务卡示例一致的小写字符串）。
fn platform() -> &'static str {
    if cfg!(target_os = "windows") {
        "windows"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(target_os = "linux") {
        "linux"
    } else {
        "unknown"
    }
}

/// 当前架构名。
fn arch() -> &'static str {
    if cfg!(target_arch = "x86_64") {
        "x86_64"
    } else if cfg!(target_arch = "aarch64") {
        "aarch64"
    } else {
        "unknown"
    }
}

/// 最小 JSON 字符串转义，返回带引号的合法 JSON 字符串字面量。
fn json_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// 渲染编解码后端 JSON 数组（无尾逗号）。
fn render_codec_array(items: &[CodecProbe]) -> String {
    if items.is_empty() {
        return "[]".to_string();
    }
    let entries: Vec<String> = items
        .iter()
        .map(|item| {
            format!(
                "    {{ \"codec\": {}, \"hardware\": {}, \"backend\": {}, \"available\": {} }}",
                json_string(&item.codec),
                item.hardware,
                json_string(&item.backend),
                item.available,
            )
        })
        .collect();
    format!("[\n{}\n  ]", entries.join(",\n"))
}

fn capture_tcc_ui_error(perms: CapturePermissions) -> Option<rc_client_core::ui_error::UiError> {
    use rc_client_core::ui_error::{codes, resolve_ui_error, ErrorPlatform};
    let code = if !perms.screen_recording {
        codes::PLATFORM_MACOS_SCREEN_RECORDING_DENIED
    } else if !perms.accessibility {
        codes::PLATFORM_MACOS_ACCESSIBILITY_DENIED
    } else if !perms.input_monitoring {
        codes::PLATFORM_MACOS_INPUT_MONITORING_DENIED
    } else {
        return None;
    };
    Some(resolve_ui_error(
        code,
        ErrorPlatform::Macos,
        &[],
        None,
        None,
    ))
}

fn render_ui_error_json(ui: &rc_client_core::ui_error::UiError) -> String {
    format!(
        "{{ \"code\": {}, \"title\": {}, \"message\": {}, \"suggestion\": {}, \"severity\": {}, \"presentation\": {}, \"action\": {}, \"retryable\": {} }}",
        json_string(&ui.code),
        json_string(&ui.title),
        json_string(&ui.message),
        json_string(&ui.suggestion),
        json_string(ui.severity.as_str()),
        json_string(ui.presentation.as_str()),
        json_string(ui.action.as_str()),
        ui.retryable,
    )
}

/// 机器可读 JSON 输出（手写拼接，不引入 serde）。
fn render_json(report: &ProbeReport) -> String {
    let mut capture_fields = vec![
        format!("\"available\": {}", report.capture.available),
        format!("\"backend\": {}", json_string(&report.capture.backend)),
    ];
    if let Some(reason) = &report.capture.reason {
        capture_fields.push(format!("\"reason\": {}", json_string(reason)));
    }
    if let Some(perms) = report.capture.permissions {
        capture_fields.push(format!(
            "\"permissions\": {{ \"screen_recording\": {}, \"accessibility\": {}, \"input_monitoring\": {} }}",
            perms.screen_recording, perms.accessibility, perms.input_monitoring
        ));
        if let Some(ui_err) = capture_tcc_ui_error(perms) {
            capture_fields.push(format!("\"ui_error\": {}", render_ui_error_json(&ui_err)));
        }
    }
    let capture_json = format!("{{ {} }}", capture_fields.join(", "));

    let cbi = &report.core_build_info;
    let core_build_info_json = format!(
        "{{ \"coreVersion\": {}, \"gitCommit\": {}, \"buildTimestamp\": {}, \"sessionProtocolVersion\": {}, \"punchVersion\": {}, \"beaconVersion\": {}, \"abiVersion\": {} }}",
        json_string(cbi.core_version),
        json_string(cbi.git_commit),
        json_string(cbi.build_timestamp),
        cbi.session_protocol_version,
        cbi.punch_version,
        cbi.beacon_version,
        cbi.abi_version,
    );

    format!(
        concat!(
            "{{\n",
            "  \"capture\": {capture},\n",
            "  \"encoders\": {encoders},\n",
            "  \"decoders\": {decoders},\n",
            "  \"platform\": {platform},\n",
            "  \"arch\": {arch},\n",
            "  \"core_build_info\": {core_build_info}\n",
            "}}"
        ),
        capture = capture_json,
        encoders = render_codec_array(&report.encoders),
        decoders = render_codec_array(&report.decoders),
        platform = json_string(report.platform),
        arch = json_string(report.arch),
        core_build_info = core_build_info_json,
    )
}

fn yes_no(v: bool) -> &'static str {
    if v {
        "yes"
    } else {
        "no"
    }
}

/// 人类可读输出。
fn render_human(report: &ProbeReport) -> String {
    let mut lines = Vec::new();
    lines.push("RabbitControl 后端探测".to_string());
    lines.push(format!("platform : {} ({})", report.platform, report.arch));
    lines.push(format!(
        "core     : {} (commit {}, session_proto={}, punch={}, beacon={}, abi={})",
        report.core_build_info.core_version,
        report.core_build_info.git_commit,
        report.core_build_info.session_protocol_version,
        report.core_build_info.punch_version,
        report.core_build_info.beacon_version,
        report.core_build_info.abi_version,
    ));

    let mut capture_line = format!(
        "capture  : available={}  backend={}",
        yes_no(report.capture.available),
        report.capture.backend
    );
    if let Some(reason) = &report.capture.reason {
        capture_line.push_str(&format!("  reason={reason}"));
    }
    lines.push(capture_line);

    if let Some(perms) = report.capture.permissions {
        lines.push(format!(
            "  permissions: screen_recording={}  accessibility={}  input_monitoring={}",
            yes_no(perms.screen_recording),
            yes_no(perms.accessibility),
            yes_no(perms.input_monitoring),
        ));
        if let Some(ui_err) = capture_tcc_ui_error(perms) {
            lines.push(format!(
                "  hint       : [{}] {} — {}",
                ui_err.code, ui_err.title, ui_err.suggestion
            ));
        }
    }

    lines.push("encoders :".to_string());
    for enc in &report.encoders {
        lines.push(format!(
            "  - codec={}  hardware={}  backend={}  available={}",
            enc.codec,
            yes_no(enc.hardware),
            enc.backend,
            yes_no(enc.available),
        ));
    }

    lines.push("decoders :".to_string());
    for dec in &report.decoders {
        lines.push(format!(
            "  - codec={}  hardware={}  backend={}  available={}",
            dec.codec,
            yes_no(dec.hardware),
            dec.backend,
            yes_no(dec.available),
        ));
    }

    lines.join("\n")
}

#[cfg(test)]
#[path = "probe_tests.rs"]
mod tests;
