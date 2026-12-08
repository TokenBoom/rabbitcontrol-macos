//! VideoToolbox HEVC 硬件编码能力真机探针（冷路径只读、进程级缓存）。

#[cfg(target_os = "macos")]
use std::sync::OnceLock;

/// 探测当前设备是否支持与真实管线规格一致的 VideoToolbox HEVC 硬件编码（进程级 `OnceLock` 缓存）。
///
/// - 首次调用在后台能力预热线程（`rc-hw-caps-probe`）执行一次零帧 `VTCompressionSession` 创建与
///   同步销毁，绝不派生常驻销毁线程、零 TCC 权限弹窗；
/// - 后续调用为 1ns 原子读，绝不阻塞建连与编码热路径；
/// - 非 macOS 目标恒返回 `false`。
pub fn supports_hardware_hevc_encode() -> bool {
    #[cfg(target_os = "macos")]
    {
        static HW_HEVC_ENCODE_SUPPORTED: OnceLock<bool> = OnceLock::new();
        *HW_HEVC_ENCODE_SUPPORTED.get_or_init(crate::ffi::probe_hardware_hevc_encode_raw)
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}
