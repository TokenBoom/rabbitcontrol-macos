//! RabbitControl macOS 平台能力总成。
//!
//! 统一将 macOS 原生硬件后端（ScreenCaptureKit、VideoToolbox、Metal、
//! CGEvent、AudioQueue、Carbon Pasteboard 与显示器控制）注册至
//! [`rabbitcontrol-core`](rc_pipeline) 对应的抽象提供者槽位。

#![deny(missing_docs)]
#![deny(unsafe_code)]

use std::sync::Arc;

mod input_activity;
mod mdns_macos;
mod media_provider;
mod net_iface_macos;
mod platform_hooks;
/// macOS 远程重启/关机原生 AppKit 置顶倒计时确认窗。
pub mod power_prompt;
mod sys_info;
mod unix_cred;
/// 单应用无缝窗口模式 macOS 宿主发现、拓扑、AX 操控、动态图标与通知/角标模块。
pub mod window_mode;

#[cfg(all(test, target_os = "macos"))]
use input_activity::InputActivityInjector;
use media_provider::MacosMediaProvider;
use platform_hooks::MacosClientPlatformHooks;

pub use sys_info::{
    is_placeholder_mac, parse_default_route_interface, parse_ifconfig_all_primary_mac,
    parse_ifconfig_mac, parse_networksetup_hardware_ports_mac, parse_networksetup_mac_output,
    parse_scutil_proxy_output, parse_sw_vers_product_version, parse_sysctl_cpu_brand,
    parse_sysctl_memsize_mb, parse_system_profiler_gpu_model, resolve_macos_gpu_model,
};
pub use unix_cred::{current_effective_gid, current_effective_uid, PollAcceptEvent};
#[cfg(unix)]
pub use unix_cred::{poll_two_fds_readable, spawn_detached_command, unix_stream_peer_uid};
pub use window_mode::{recover_window_mode_on_startup, MacosWindowPlatformHooks};

/// 启动阶段恢复上次异常退出遗留的宿主机系统静音状态（转发至 `rc-audio-macos`，STAB-P0-9）。
pub fn recover_host_audio_mute_on_startup() {
    rc_audio_macos::recover_host_audio_mute_on_startup();
}

/// 同步更新进程内 VideoToolbox HEVC 硬件编码探针缓存（供后台 Agent 磁盘重载后避免退回未探测态）。
pub fn sync_hardware_hevc_encode_probe_cache(supported: bool) {
    rc_encode_vt::record_hardware_hevc_encode_probe_result(supported);
}

/// 同步更新进程内 VideoToolbox HEVC 与 H.264 硬件编码探针缓存（避免磁盘重载后 H.264 退回未探测态）。
pub fn sync_hardware_encode_probe_caches(hevc_hw: bool, h264_hw: bool) {
    rc_encode_vt::record_hardware_hevc_encode_probe_result(hevc_hw);
    rc_encode_vt::record_hardware_h264_encode_probe_result(h264_hw);
}

/// 幂等注册全部 macOS 硬件提供者与原生钩子（应在主程序/Agent/CLI 入口最早阶段调用）。
pub fn register_all() {
    let _ = rc_pipeline::register_platform_provider(Arc::new(MacosMediaProvider));
    let _ = rc_audio_macos::register();
    let _ = rc_clipboard_macos::register();
    let _ = rc_client_core::platform::register_platform_hooks(Arc::new(MacosClientPlatformHooks));
    let _ = rc_client_core::window_platform::register_window_platform_hooks(Arc::new(
        MacosWindowPlatformHooks::new(),
    ));
    net_iface_macos::register();
    mdns_macos::register();
}

#[cfg(test)]
mod power_prompt_tests;
#[cfg(test)]
mod tests;
