//! E6 启动自检解码验证：`VTDecompressionSession` 把编码器产出的一帧 Annex-B 码流真解码回来。

use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use objc2_core_foundation::CFRetained;
use objc2_core_media::{
    kCMBlockBufferAlwaysCopyDataFlag, CMBlockBuffer, CMFormatDescription, CMSampleBuffer,
    CMSampleTimingInfo, CMTime, CMTimeFlags, CMVideoFormatDescriptionCreateFromH264ParameterSets,
    CMVideoFormatDescriptionCreateFromHEVCParameterSets,
};
use objc2_core_video::{CVPixelBuffer, CVPixelBufferGetHeight, CVPixelBufferGetWidth};

use crate::annexb;

use super::raw::{self, lock, OSStatus, VtDecompressionOutputCallbackRecord, CMTIME_INVALID};

/// 一次解码的结果状态（解码邮箱）。回调线程写入，验证线程消费。
enum DecodeState {
    /// 尚无输出。
    Pending,
    /// 回调已到达：OSStatus +（有输出帧时）在回调内直接读出的尺寸。
    Done(OSStatus, Option<(u32, u32)>),
}

/// 解码回调与验证线程共享的邮箱。
struct DecodeShared {
    state: Mutex<DecodeState>,
    cond: Condvar,
}

// SAFETY: 与压缩邮箱（Shared）同理：全部可变访问都在 state 这个 Mutex 里，
// 邮箱载荷是纯数据（OSStatus + 尺寸），无跨线程共享的 CF 对象。
unsafe impl Send for DecodeShared {}
// SAFETY: 同上——共享前提是所有访问都在 Mutex 内。
unsafe impl Sync for DecodeShared {}

/// VT 解码输出回调（VideoToolbox 内部队列上执行）：只读取结果并投递邮箱，
/// 绝不 panic（跨 C 边界 unwind 是未定义行为）。
///
/// 刻意**不 retain** 解码输出缓冲：它属于解码会话的内部对象池，读取尺寸
/// 这类同步只读操作在回调内完成，解码器拥有的对象绝不越过回调边界——
/// 验证语义（解码成功 + 尺寸一致）不受影响。
unsafe extern "C" fn vt_decode_callback(
    decompression_output_refcon: *mut c_void,
    _source_frame_refcon: *mut c_void,
    status: OSStatus,
    _info_flags: u32,
    image_buffer: *mut CVPixelBuffer,
    _presentation_time_stamp: CMTime,
    _presentation_duration: CMTime,
) {
    // SAFETY: refcon 是 Create 时传入的 `Arc::as_ptr(&shared)`，指向
    // DecodeSessionGuard.shared 的堆内层分配。存活期由 guard 的 Drop 顺序
    // 保证：WaitForAsynchronousFrames + Invalidate（不再有新回调）+ 锁屏障
    // 都先于 Arc 释放，因此这里的解引用不可能悬垂。
    let shared = unsafe { &*(decompression_output_refcon as *const DecodeShared) };
    let state = match NonNull::new(image_buffer) {
        // SAFETY: 回调契约保证 image_buffer 在回调期间有效；as_ref 借用
        // 不延长寿命，两个 getter 都是同步只读调用。
        Some(buf) => {
            // SAFETY: 见上——指针来自回调契约，借用只在本块内存活。
            let buffer = unsafe { buf.as_ref() };
            DecodeState::Done(
                status,
                Some((
                    CVPixelBufferGetWidth(buffer) as u32,
                    CVPixelBufferGetHeight(buffer) as u32,
                )),
            )
        }
        None => DecodeState::Done(status, None),
    };
    let mut guard = lock(&shared.state);
    *guard = state;
    drop(guard);
    shared.cond.notify_one();
}

/// 拥有 `VTDecompressionSession`（RAII：Drop 时等异步帧 → Invalidate →
/// 锁屏障 → CFRelease，与 [`CompressionSession`] 的回收顺序同理）。
struct DecodeSessionGuard {
    /// +1 的会话引用（VTDecompressionSessionCreate 返回）。
    session: NonNull<c_void>,
    /// 回调邮箱（refcon 指向其堆分配）。
    shared: Arc<DecodeShared>,
}

impl Drop for DecodeSessionGuard {
    fn drop(&mut self) {
        // SAFETY: session 是 Create 返回的 +1 引用。顺序：
        // 1. WaitForAsynchronousFrames：等在途回调执行完；
        // 2. Invalidate：返回后不再有新回调；
        // 3. 锁屏障：等正在执行的回调离开临界区；
        // 4. CFRelease 会话，随后字段逆序释放（shared 的 Arc 最后）。
        unsafe {
            raw::VTDecompressionSessionWaitForAsynchronousFrames(self.session.as_ptr());
            raw::VTDecompressionSessionInvalidate(self.session.as_ptr());
            drop(lock(&self.shared.state));
            raw::CFRelease(self.session.as_ptr().cast_const());
        }
    }
}

/// E6 解码验证：把一帧 Annex-B H.264 码流交给 `VTDecompressionSession`
/// **真解码**，验证「解码成功 + 输出尺寸与编码配置一致」。
///
/// 这是契约 §7.2 E6「编一帧假数据并解码验证」的后半句：结构校验
///（Annex-B 可解析、含 SPS/PPS、是 IDR）证明码流形态对，本函数证明
/// VideoToolbox 自己的解码器能把这帧解回来——花屏类故障（参数集与 slice
/// 不匹配、码流损坏）在构造期暴露，而不是上线后由用户眼睛发现。
///
/// 步骤：提取 SPS/PPS 建 `CMVideoFormatDescription` → Annex-B 重排回
/// AVCC → `CMBlockBuffer` → `CMSampleBuffer` → 解码 + 有界等待回调 →
/// 校验输出尺寸。
pub(crate) fn decode_verify_annexb_for(
    codec: rc_encode::Codec,
    data: &[u8],
    expected_width: u32,
    expected_height: u32,
    wait: Duration,
) -> Result<(), String> {
    let is_hevc = match codec {
        rc_encode::Codec::Hevc => true,
        rc_encode::Codec::H264 => false,
        rc_encode::Codec::Av1 => {
            return Err("E6 Annex-B 解码自检仅适用于 H.264 / HEVC，不支持 AV1".to_string());
        }
    };
    // 1. 提取参数集，建格式描述。
    let parameter_sets: Vec<&[u8]> = annexb::nal_payloads_for(is_hevc, data)
        .into_iter()
        .filter(|(kind, _)| {
            if is_hevc {
                matches!(*kind, 32..=34)
            } else {
                *kind == 7 || *kind == 8
            }
        })
        .map(|(_, payload)| payload)
        .collect();
    if parameter_sets.is_empty() {
        return Err(if is_hevc {
            "自检码流里找不到 HEVC VPS/SPS/PPS（nal_unit_type 32/33/34）".to_string()
        } else {
            "自检码流里找不到 SPS/PPS（nal_unit_type 7/8）".to_string()
        });
    }
    let mut pointers: Vec<NonNull<u8>> = parameter_sets
        .iter()
        .map(|payload| NonNull::from(*payload).cast::<u8>())
        .collect();
    let sizes: Vec<usize> = parameter_sets.iter().map(|payload| payload.len()).collect();
    let mut desc_out: *const CMFormatDescription = std::ptr::null();
    // SAFETY: pointers/sizes 指向栈上 Vec（调用期间存活），参数集切片由
    // parameter_sets 保活；desc_out 是本栈帧的合法出参。nal 头长度 4 =
    // 我们生成的 AVCC/HVCC 长度前缀宽度，两者必须一致。
    let status = unsafe {
        if is_hevc {
            CMVideoFormatDescriptionCreateFromHEVCParameterSets(
                None,
                pointers.len(),
                NonNull::from(pointers.as_mut_slice()).cast(),
                NonNull::from(sizes.as_slice()).cast(),
                4,
                None,
                NonNull::from(&mut desc_out),
            )
        } else {
            CMVideoFormatDescriptionCreateFromH264ParameterSets(
                None,
                pointers.len(),
                NonNull::from(pointers.as_mut_slice()).cast(),
                NonNull::from(sizes.as_slice()).cast(),
                4,
                NonNull::from(&mut desc_out),
            )
        }
    };
    if status != 0 {
        return Err(format!(
            "CMVideoFormatDescriptionCreateFromParameterSets({codec:?}) 失败: OSStatus {status}"
        ));
    }
    // SAFETY: Create 成功（status==0）时 desc_out 是 +1 所有权引用
    //（CM_RETURNS_RETAINED_PARAMETER）。
    let desc = NonNull::new(desc_out as *mut CMFormatDescription)
        .map(|ptr| unsafe { CFRetained::from_raw(ptr) })
        .ok_or_else(|| {
            "CMVideoFormatDescriptionCreateFromH264ParameterSets 返回 0 但描述为空".to_string()
        })?;

    // 2. Annex-B → AVCC（4 字节长度前缀），包进 CMBlockBuffer。
    // 坑：blockAllocator 传 NULL 是「默认分配器」，CMBlockBuffer 释放时会
    // 用 free() 释放我们传入的内存块（真机上实测为双重释放 → SIGABRT）。
    // 必须传 kCFAllocatorNull（「不释放」语义），数据由 AlwaysCopyDataFlag
    // 拷贝进 CM 自有内存，avcc 的生命周期从此与块缓冲无关。
    let avcc = annexb::to_length_prefixed(data, 4)
        .ok_or_else(|| "自检码流重排回 AVCC 失败".to_string())?;
    // SAFETY: 只读 extern static 常量（框架加载时初始化、永不释放）。
    let null_allocator = unsafe { objc2_core_foundation::kCFAllocatorNull }
        .ok_or_else(|| "kCFAllocatorNull 常量缺失".to_string())?;
    let mut block_out: *mut CMBlockBuffer = std::ptr::null_mut();
    // SAFETY: memory_block 指向 avcc（同步调用期间存活），Null 分配器承诺
    // CMBlockBuffer 释放时不动它；AlwaysCopyDataFlag 让 CoreMedia 把字节
    // 拷进自有内存；structure_allocator 用系统默认；custom_block_source 为
    // null（无自定义释放回调）；block_out 是本栈帧的合法出参。
    let status = unsafe {
        CMBlockBuffer::create_with_memory_block(
            None,
            avcc.as_ptr().cast_mut().cast::<c_void>(),
            avcc.len(),
            Some(null_allocator),
            std::ptr::null(),
            0,
            avcc.len(),
            kCMBlockBufferAlwaysCopyDataFlag,
            NonNull::from(&mut block_out),
        )
    };
    if status != 0 || block_out.is_null() {
        return Err(format!(
            "CMBlockBufferCreateWithMemoryBlock 失败: OSStatus {status}"
        ));
    }
    // SAFETY: 上面已判空；Create 成功时 block_out 是 +1 所有权引用。
    let block = unsafe { CFRetained::from_raw(NonNull::new_unchecked(block_out)) };

    // 3. CMSampleBuffer（1 个样本 + 1 条 timing；尺寸表允许缺省）。
    let timing = [CMSampleTimingInfo {
        duration: CMTIME_INVALID,
        presentationTimeStamp: CMTime {
            epoch: 0,
            flags: CMTimeFlags::Valid,
            value: 0,
            timescale: 600,
        },
        decodeTimeStamp: CMTIME_INVALID,
    }];
    let mut sample_out: *mut CMSampleBuffer = std::ptr::null_mut();
    // SAFETY: block/desc 是自有引用（存活于本函数栈）；timing 指向栈数组；
    // sample_size_array 为 null 且对应 entries=0（尺寸未知，对解码合法）；
    // sample_out 是本栈帧的合法出参。
    let status = unsafe {
        CMSampleBuffer::create_ready(
            None,
            Some(&block),
            Some(&desc),
            1,
            1,
            timing.as_ptr(),
            0,
            std::ptr::null(),
            NonNull::from(&mut sample_out),
        )
    };
    if status != 0 || sample_out.is_null() {
        return Err(format!("CMSampleBufferCreateReady 失败: OSStatus {status}"));
    }
    // SAFETY: 上面已判空；Create 成功时 sample_out 是 +1 所有权引用。
    let sample = unsafe { CFRetained::from_raw(NonNull::new_unchecked(sample_out)) };

    // 4. 建解码会话（回调邮箱 refcon → Arc 堆地址）。
    let shared = Arc::new(DecodeShared {
        state: Mutex::new(DecodeState::Pending),
        cond: Condvar::new(),
    });
    let callback_record = VtDecompressionOutputCallbackRecord {
        callback: vt_decode_callback,
        refcon: Arc::as_ptr(&shared) as *mut c_void,
    };
    let mut session_out: *mut c_void = std::ptr::null_mut();
    // SAFETY: desc 是刚建的合法视频格式描述（CMFormatDescription 对视频
    // 内容即 CMVideoFormatDescription，指针重解释合法）；decoder_spec/
    // attributes 传 null = 系统默认解码器（硬解优先，软件兜底）；callback
    // record 指向栈上存活的合法结构（Create 按值拷贝其内容）；session_out
    // 是本栈帧合法出参。
    let status = unsafe {
        raw::VTDecompressionSessionCreate(
            std::ptr::null(),
            CFRetained::as_ptr(&desc)
                .as_ptr()
                .cast::<c_void>()
                .cast_const(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::addr_of!(callback_record),
            std::ptr::addr_of_mut!(session_out),
        )
    };
    if status != 0 || session_out.is_null() {
        return Err(format!(
            "VTDecompressionSessionCreate 失败: OSStatus {status}"
        ));
    }
    // SAFETY: 上面已判空；Create 成功时 session_out 是 +1 所有权引用。
    // guard 持有它：本函数任何退出路径（含 Err）都会先等回调、再 Invalidate。
    let guard = DecodeSessionGuard {
        // SAFETY: session_out 判空在先，new_unchecked 的前置条件成立。
        session: unsafe { NonNull::new_unchecked(session_out) },
        shared,
    };

    // 5. 解码并提交（decodeFlags=0：回调恰在本帧到达一次）。
    let mut info_flags: u32 = 0;
    // SAFETY: 会话由 guard 持有；sample 是自有引用；info_flags 是合法
    // 出参；sourceFrameRefcon 传 null（回调里用不上）。
    let status = unsafe {
        raw::VTDecompressionSessionDecodeFrame(
            guard.session.as_ptr(),
            CFRetained::as_ptr(&sample).as_ptr().cast::<c_void>(),
            0,
            std::ptr::null_mut(),
            std::ptr::addr_of_mut!(info_flags),
        )
    };
    if status != 0 {
        return Err(format!(
            "VTDecompressionSessionDecodeFrame 失败: OSStatus {status}"
        ));
    }

    // 6. 有界等待回调（绝不无限阻塞，与 encode 的等待语义对称）。
    let deadline = Instant::now()
        .checked_add(wait)
        .unwrap_or_else(|| Instant::now() + Duration::from_secs(1));
    let mut state = lock(&guard.shared.state);
    loop {
        match std::mem::replace(&mut *state, DecodeState::Pending) {
            DecodeState::Done(status, Some((width, height))) => {
                drop(state);
                if status != 0 {
                    return Err(format!("解码回调携带错误状态: OSStatus {status}"));
                }
                // 解码成功：输出必须是期望尺寸的视频缓冲（宽度/高度与
                // 编码配置一致——参数集与 slice 不匹配的码流在这里现形）。
                if width != expected_width || height != expected_height {
                    return Err(format!(
                        "解码输出 {width}x{height} != 编码配置 {expected_width}x{expected_height}（码流参数集与配置不符）"
                    ));
                }
                return Ok(());
            }
            DecodeState::Done(status, None) => {
                drop(state);
                return Err(format!(
                    "解码回调没有交出输出帧（成功但不产帧是编码输出损坏的形态）: OSStatus {status}"
                ));
            }
            DecodeState::Pending => {}
        }
        let now = Instant::now();
        if now >= deadline {
            return Err("等待解码输出超时（回调未到达）".to_string());
        }
        let (next_state, _) = guard
            .shared
            .cond
            .wait_timeout(state, deadline - now)
            .unwrap_or_else(|e| e.into_inner());
        state = next_state;
    }
}
