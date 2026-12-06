use super::*;
use objc2_core_foundation::{
    kCFTypeDictionaryKeyCallBacks, kCFTypeDictionaryValueCallBacks, CFBoolean, CFDictionary,
};
use objc2_core_video::CVPixelBufferCreate;

/// 构造「Metal 兼容」的像素缓冲属性字典：
/// `kCVPixelBufferIOSurfacePropertiesKey = {}` +
/// `kCVPixelBufferMetalCompatibilityKey = true`。
///
/// 无属性创建的缓冲不是 Metal 兼容的 IOSurface 后备，
/// `CVMetalTextureCacheCreateTextureFromImage` 会返回 -6660。
/// 构造方式与 rc-encode-vt 的 `require_hardware_dictionary` 同一套。
fn metal_compatible_attributes() -> CFRetained<CFDictionary> {
    // SAFETY: 只对 extern static 做一次读取（SDK 常量，框架加载即初始化、
    // 永不释放，读取无数据竞争）。
    let io_key = unsafe { objc2_core_video::kCVPixelBufferIOSurfacePropertiesKey };
    // SAFETY: 同上。
    let metal_key = unsafe { objc2_core_video::kCVPixelBufferMetalCompatibilityKey };

    // 空字典 = 默认 IOSurface 属性。
    let empty_keys: [*const c_void; 0] = [];
    let empty_values: [*const c_void; 0] = [];
    // SAFETY: 空数组、num_values=0、回调为 SDK 常量。
    let io_props = unsafe {
        CFDictionary::new(
            None,
            empty_keys.as_ptr() as *mut *const c_void,
            empty_values.as_ptr() as *mut *const c_void,
            0,
            &kCFTypeDictionaryKeyCallBacks,
            &kCFTypeDictionaryValueCallBacks,
        )
    }
    .expect("创建 IOSurface 属性字典失败");

    // CFBoolean::new 返回 SDK 单例的 &'static 引用，可直接取指针。
    let metal_true = CFBoolean::new(true);
    let keys: [*const c_void; 2] = [
        io_key as *const _ as *const c_void,
        metal_key as *const _ as *const c_void,
    ];
    let values: [*const c_void; 2] = [
        CFRetained::as_ptr(&io_props)
            .as_ptr()
            .cast_const()
            .cast::<c_void>(),
        metal_true as *const CFBoolean as *const c_void,
    ];
    // SAFETY: keys/values 指向栈上数组的 2 个合法指针，在调用期间存活；
    // key 为 SDK 常量 CFString、value 为不可变单例 CFBoolean / 字典，
    // CF 类型回调（retain/release）对三者均正确。
    let attrs = unsafe {
        CFDictionary::new(
            None,
            keys.as_ptr() as *mut *const c_void,
            values.as_ptr() as *mut *const c_void,
            2,
            &kCFTypeDictionaryKeyCallBacks,
            &kCFTypeDictionaryValueCallBacks,
        )
    };
    attrs.expect("创建 Metal 兼容属性字典失败")
}

/// 创建 w×h 的 'BGRA' CVPixelBuffer（内容未初始化；离屏冒烟不校验像素）。
pub(crate) fn pixel_buffer_bgra(w: usize, h: usize) -> CFRetained<CVPixelBuffer> {
    let attrs = metal_compatible_attributes();
    let mut out: *mut CVPixelBuffer = std::ptr::null_mut();
    // SAFETY: out 是本栈上的合法出参指针；attrs 在调用期间存活。
    let rv = unsafe {
        CVPixelBufferCreate(
            None,
            w,
            h,
            kCVPixelFormatType_32BGRA,
            Some(&attrs),
            NonNull::from(&mut out),
        )
    };
    assert_eq!(
        rv, kCVReturnSuccess,
        "CVPixelBufferCreate(BGRA) 失败: CVReturn={rv}"
    );
    // SAFETY: rv == Success 时 out 指向 +1 的新缓冲。
    unsafe { CFRetained::from_raw(NonNull::new(out).expect("成功时非空")) }
}

/// 创建 w×h 的 'BGRA' CVPixelBuffer 并填充单色 `bgra`（D7 回读测试用：
/// 视频帧内容已知，才能断言光标叠加后的混合结果）。
///
/// CPU 写入只发生在测试支撑里（生产呈现路径不 LockBaseAddress，D1）。
pub(crate) fn pixel_buffer_bgra_filled(
    w: usize,
    h: usize,
    bgra: [u8; 4],
) -> CFRetained<CVPixelBuffer> {
    let buffer = pixel_buffer_bgra(w, h);
    use objc2_core_video::{
        CVPixelBufferGetBaseAddress, CVPixelBufferGetBytesPerRow, CVPixelBufferLockBaseAddress,
        CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress,
    };
    // SAFETY: buffer 是合法存活的 CVPixelBuffer；空 flags 是唯一合法值；
    // lock/unlock 配对，期间做一次 CPU 写入。
    let lock = unsafe { CVPixelBufferLockBaseAddress(&buffer, CVPixelBufferLockFlags::empty()) };
    assert_eq!(
        lock, kCVReturnSuccess,
        "CVPixelBufferLockBaseAddress 失败: CVReturn={lock}"
    );
    // GetBaseAddress / GetBytesPerRow 是绑定层安全函数（只读）。
    let base = CVPixelBufferGetBaseAddress(&buffer);
    let stride = CVPixelBufferGetBytesPerRow(&buffer);
    assert!(!base.is_null(), "单平面缓冲的 base address 不应为空");
    for row in 0..h {
        // SAFETY: base 指向 stride*h 的可写内存；row*stride+offset 在
        // 缓冲范围内（CoreVideo 保证 stride >= w*4）。
        let row_ptr: *mut u8 = unsafe { base.byte_add(row * stride) }.cast();
        for col in 0..w {
            // SAFETY: 同上，col*4+4 <= w*4 <= stride。
            unsafe {
                std::ptr::copy_nonoverlapping(bgra.as_ptr(), row_ptr.byte_add(col * 4), 4);
            }
        }
    }
    // SAFETY: 与上面的 lock 配对（只解一次锁）。
    let unlock =
        unsafe { CVPixelBufferUnlockBaseAddress(&buffer, CVPixelBufferLockFlags::empty()) };
    assert_eq!(
        unlock, kCVReturnSuccess,
        "CVPixelBufferUnlockBaseAddress 失败: CVReturn={unlock}"
    );
    buffer
}

/// 把一帧渲染到**离屏 BGRA 纹理**并回读像素（D7 验证专用）。
///
/// 与生产路径走**同一套编码序列**（`GpuContext::encode_frame`：视频
/// quad + 可选光标叠加），只是渲染目标是可回读纹理而非 drawable——
/// drawable 是 framebufferOnly 的，回读必须换目标。CPU 回读只发生在
/// 测试支撑里（生产路径禁止，D1）。
pub(crate) fn render_to_bgra_readback(
    gpu: &GpuContext,
    buf: &CFRetained<CVPixelBuffer>,
    overlay: Option<CursorDraw>,
) -> Result<Vec<u8>, String> {
    render_to_bgra_readback_with_still(gpu, buf, overlay, false)
}

/// 同 [`render_to_bgra_readback`]，额外允许控制是否启用静帧无损叠加层。
pub(crate) fn render_to_bgra_readback_with_still(
    gpu: &GpuContext,
    buf: &CFRetained<CVPixelBuffer>,
    overlay: Option<CursorDraw>,
    has_still_overlay: bool,
) -> Result<Vec<u8>, String> {
    let w = CVPixelBufferGetWidth(buf);
    let h = CVPixelBufferGetHeight(buf);
    // SAFETY: 同 upload_cursor 的 descriptor 论证（w/h 来自合法缓冲）。
    let desc = unsafe {
        MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
            MTLPixelFormat::BGRA8Unorm,
            w,
            h,
            false,
        )
    };
    // setter 是绑定层安全方法。
    desc.setUsage(MTLTextureUsage::RenderTarget.union(MTLTextureUsage::ShaderRead));
    let device = gpu.backend.device();
    desc.setStorageMode(if device.hasUnifiedMemory() {
        MTLStorageMode::Shared
    } else {
        MTLStorageMode::Managed
    });
    // newTextureWithDescriptor 是绑定层安全方法。
    let target = device
        .newTextureWithDescriptor(&desc)
        .ok_or_else(|| "回读纹理创建失败（设备异常）".to_string())?;

    // 与 draw_present_commit 相同的通道设置，只是目标换成回读纹理。
    let (source, keep) = gpu.wrap_buffer(as_opaque_ptr(buf), (w as u32, h as u32))?;
    let pass = MTLRenderPassDescriptor::renderPassDescriptor();
    // SAFETY: 索引 0 在 colorAttachments 有效范围内（系统固定 4 个槽位）。
    let att = unsafe { pass.colorAttachments().objectAtIndexedSubscript(0) };
    att.setTexture(Some(&*target));
    att.setLoadAction(MTLLoadAction::Clear);
    att.setStoreAction(MTLStoreAction::Store);
    att.setClearColor(MTLClearColor {
        red: 0.0,
        green: 0.0,
        blue: 0.0,
        alpha: 1.0,
    });
    let cmd = gpu
        .backend
        .queue()
        .commandBuffer()
        .ok_or_else(|| "commandBuffer 创建失败".to_string())?;
    let enc = cmd
        .renderCommandEncoderWithDescriptor(&pass)
        .ok_or_else(|| "renderCommandEncoder 创建失败".to_string())?;
    gpu.encode_frame(&enc, &source, &overlay, has_still_overlay);
    // endEncoding 是绑定层安全方法。
    enc.endEncoding();
    // commit / waitUntilCompleted 是绑定层安全方法。
    cmd.commit();
    cmd.waitUntilCompleted();
    // 完成后 source / keep 才能释放（CoreVideo 要求包装活到 GPU 用完）。
    drop(source);
    drop(keep);

    let mut out = vec![0u8; w * h * 4];
    let region = MTLRegion {
        origin: MTLOrigin { x: 0, y: 0, z: 0 },
        size: MTLSize {
            width: w,
            height: h,
            depth: 1,
        },
    };
    // SAFETY: out.len() == w*h*4 与区域尺寸一致；bytesPerRow == w*4；
    // 指针在调用期间有效。
    unsafe {
        target.getBytes_bytesPerRow_fromRegion_mipmapLevel(
            NonNull::from(out.as_mut_slice()).cast(),
            w * 4,
            region,
            0,
        )
    };
    Ok(out)
}

/// 创建 w×h 的 '420v'（NV12 video range）双平面 CVPixelBuffer。
pub(crate) fn pixel_buffer_nv12(w: usize, h: usize) -> CFRetained<CVPixelBuffer> {
    let attrs = metal_compatible_attributes();
    let mut out: *mut CVPixelBuffer = std::ptr::null_mut();
    // SAFETY: 同上。
    let rv = unsafe {
        CVPixelBufferCreate(
            None,
            w,
            h,
            kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
            Some(&attrs),
            NonNull::from(&mut out),
        )
    };
    assert_eq!(
        rv, kCVReturnSuccess,
        "CVPixelBufferCreate(420v) 失败: CVReturn={rv}"
    );
    // SAFETY: 同上。
    unsafe { CFRetained::from_raw(NonNull::new(out).expect("成功时非空")) }
}

/// CFRetained 的裸指针视图（塞进 FrameTexture::CVPixelBuffer 用）。
pub(crate) fn as_opaque_ptr(buf: &CFRetained<CVPixelBuffer>) -> *mut c_void {
    CFRetained::as_ptr(buf).as_ptr().cast()
}
