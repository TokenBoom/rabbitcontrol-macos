//! VideoToolbox HEVC 硬件编码能力真机探针（冷路径只读、可刷新代次防覆盖原子快照）。

#[cfg(target_os = "macos")]
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(target_os = "macos")]
use std::sync::Mutex;

#[cfg(target_os = "macos")]
const STATE_MASK: u64 = 0b11;
#[cfg(target_os = "macos")]
const EPOCH_SHIFT: u32 = 2;
#[cfg(target_os = "macos")]
const PROBE_UNPROBED: u64 = 0;
#[cfg(target_os = "macos")]
const PROBE_UNSUPPORTED: u64 = 1;
#[cfg(target_os = "macos")]
const PROBE_SUPPORTED: u64 = 2;

/// 打包 `(epoch << 2) | state`：代次单调递增，避免并发重置/手动成功结果被迟到的旧探测写回覆盖。
#[cfg(target_os = "macos")]
static HW_HEVC_ENCODE_STATE: AtomicU64 = AtomicU64::new(PROBE_UNPROBED);
#[cfg(target_os = "macos")]
static HW_HEVC_PROBE_LOCK: Mutex<()> = Mutex::new(());

#[cfg(target_os = "macos")]
#[inline]
fn pack_state(epoch: u64, state: u64) -> u64 {
    (epoch << EPOCH_SHIFT) | (state & STATE_MASK)
}

#[cfg(target_os = "macos")]
fn advance_state(next_state: u64) {
    let mut cur = HW_HEVC_ENCODE_STATE.load(Ordering::Acquire);
    loop {
        let next_epoch = (cur >> EPOCH_SHIFT).wrapping_add(1);
        let next = pack_state(next_epoch, next_state);
        match HW_HEVC_ENCODE_STATE.compare_exchange_weak(
            cur,
            next,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => break,
            Err(actual) => cur = actual,
        }
    }
}

/// 探测当前设备是否支持与真实管线规格一致的 VideoToolbox HEVC 硬件编码（可刷新原子缓存）。
///
/// - 首次调用或用户显式重检后在后台能力预热线程（`rc-hw-caps-probe`）执行一次零帧
///   `VTCompressionSession` 创建与同步销毁，绝不派生常驻销毁线程、零 TCC 权限弹窗；
/// - 后续调用为 1ns 原子读，绝不阻塞建连与编码热路径；
/// - 使用代次 CAS 回写结果，若探测期间并发发生重置或手动尝试成功，绝不以旧探测结果回滚覆盖；
/// - 非 macOS 目标恒返回 `false`。
pub fn supports_hardware_hevc_encode() -> bool {
    #[cfg(target_os = "macos")]
    {
        let fast = HW_HEVC_ENCODE_STATE.load(Ordering::Acquire);
        match fast & STATE_MASK {
            PROBE_SUPPORTED => return true,
            PROBE_UNSUPPORTED => return false,
            _ => {}
        }
        let _guard = HW_HEVC_PROBE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let observed = HW_HEVC_ENCODE_STATE.load(Ordering::Acquire);
        match observed & STATE_MASK {
            PROBE_SUPPORTED => return true,
            PROBE_UNSUPPORTED => return false,
            _ => {}
        }
        let epoch = observed >> EPOCH_SHIFT;
        let supported = crate::ffi::probe_hardware_hevc_encode_raw();
        let next = pack_state(
            epoch,
            if supported {
                PROBE_SUPPORTED
            } else {
                PROBE_UNSUPPORTED
            },
        );
        // 仅在代次仍为探测起点且仍处于 UNPROBED 时落盘，避免覆盖并发 reset 或手动成功记录
        let _ = HW_HEVC_ENCODE_STATE.compare_exchange(
            observed,
            next,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
        supported
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

/// 清理进程内 HEVC 硬编探针缓存，供强制重检（`prepare_forced_reprobe`）使用（零阻塞代次原子写）。
pub fn reset_hardware_hevc_encode_probe_cache() {
    #[cfg(target_os = "macos")]
    {
        advance_state(PROBE_UNPROBED);
    }
}

/// 在手动尝试真实创建 HEVC 硬件编码器成功后主动更新探针快照（零阻塞代次原子写）。
pub fn record_hardware_hevc_encode_probe_result(supported: bool) {
    #[cfg(target_os = "macos")]
    {
        advance_state(if supported {
            PROBE_SUPPORTED
        } else {
            PROBE_UNSUPPORTED
        });
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = supported;
    }
}
