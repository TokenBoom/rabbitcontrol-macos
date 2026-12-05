//! Metal MSL 着色器编译与五条渲染管线状态构建（BGRA / NV12 Video / NV12 Full / 光标 / 静帧锐化）。

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_foundation::{NSError, NSString};
use objc2_metal::{
    MTLBlendFactor, MTLDevice, MTLFunction, MTLLibrary, MTLPixelFormat,
    MTLRenderPipelineDescriptor, MTLRenderPipelineState,
};

use crate::shader;

/// 渲染管线的四个状态（同一份 MSL 编译出的 fragment 组合）。
pub(super) struct Pipelines {
    /// BGRA 直通。
    pub(super) bgra: Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
    /// NV12 video range（'420v'，SCK / VideoToolbox 的常规输出）。
    pub(super) nv12_video: Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
    /// NV12 full range（'420f'）。
    pub(super) nv12_full: Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
    /// 光标本地叠加（D7）：直通 alpha 采样 + SourceAlpha 混合。
    pub(super) cursor: Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
    /// 静帧无损补帧叠加（D10）：RGBA8Unorm 最近邻采样 + SourceAlpha 混合。
    pub(super) still_overlay: Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
}

/// NSError → 可读字符串（管线创建失败的定位信息）。
pub(super) fn nserror_message(err: &NSError) -> String {
    // localizedDescription 在绑定层是安全方法（纯属性 getter）；
    // NSString 实现了 Display。
    err.localizedDescription().to_string()
}

pub(super) fn build_pipelines(device: &ProtocolObject<dyn MTLDevice>) -> Result<Pipelines, String> {
    // 运行时编译 shader 源码（构造期一次，几 ms 量级，不进呈现路径）。
    let source = NSString::from_str(shader::MSL_SOURCE);
    // newLibraryWithSource / newFunctionWithName 是绑定层安全方法。
    let library: Retained<ProtocolObject<dyn MTLLibrary>> = device
        .newLibraryWithSource_options_error(&source, None)
        .map_err(|e| format!("shader 编译失败: {}", nserror_message(&e)))?;
    let function = |name: &str| -> Result<Retained<ProtocolObject<dyn MTLFunction>>, String> {
        library
            .newFunctionWithName(&NSString::from_str(name))
            .ok_or_else(|| format!("着色器函数不存在: {name}"))
    };
    let vs = function("vs_quad")?;
    let fs_bgra = function("fs_bgra")?;
    let fs_nv12_video = function("fs_nv12_video")?;
    let fs_nv12_full = function("fs_nv12_full")?;
    let vs_cursor = function("vs_cursor")?;
    let fs_cursor = function("fs_cursor")?;
    let fs_still_overlay = function("fs_still_overlay")?;

    let make = |vertex: &Retained<ProtocolObject<dyn MTLFunction>>,
                fragment: &Retained<ProtocolObject<dyn MTLFunction>>,
                blending: bool|
     -> Result<Retained<ProtocolObject<dyn MTLRenderPipelineState>>, String> {
        // 预先借出协议对象引用（setXxxFunction 要 Option<&ProtocolObject<..>>）。
        let vs_ref: &ProtocolObject<dyn MTLFunction> = vertex;
        let fs_ref: &ProtocolObject<dyn MTLFunction> = fragment;
        let desc = MTLRenderPipelineDescriptor::new();
        desc.setVertexFunction(Some(vs_ref));
        desc.setFragmentFunction(Some(fs_ref));
        // SAFETY: 索引 0 在 colorAttachments 有效范围内（系统固定 4 个槽位）。
        let color0 = unsafe { desc.colorAttachments().objectAtIndexedSubscript(0) };
        // 与 layer.pixelFormat 一致（BGRA8Unorm）。
        color0.setPixelFormat(MTLPixelFormat::BGRA8Unorm);
        if blending {
            // D7 光标叠加：直通 alpha 的 SourceOver 混合。
            // rgb: src.rgb * src.a + dst.rgb * (1 - src.a)；
            // alpha 通道用 One / OneMinusSourceAlpha（目标已不透明时保持
            // 不透明——alpha 不做平方衰减）。
            color0.setBlendingEnabled(true);
            color0.setSourceRGBBlendFactor(MTLBlendFactor::SourceAlpha);
            color0.setDestinationRGBBlendFactor(MTLBlendFactor::OneMinusSourceAlpha);
            color0.setSourceAlphaBlendFactor(MTLBlendFactor::One);
            color0.setDestinationAlphaBlendFactor(MTLBlendFactor::OneMinusSourceAlpha);
        }
        device
            .newRenderPipelineStateWithDescriptor_error(&desc)
            .map_err(|e| format!("渲染管线创建失败: {}", nserror_message(&e)))
    };

    Ok(Pipelines {
        bgra: make(&vs, &fs_bgra, false)?,
        nv12_video: make(&vs, &fs_nv12_video, false)?,
        nv12_full: make(&vs, &fs_nv12_full, false)?,
        // 光标管线：独立 vs（矩形经 vertex bytes 传入）+ alpha 混合。
        cursor: make(&vs_cursor, &fs_cursor, true)?,
        // 静帧无损补帧叠加管线：全屏 quad + RGBA8Unorm 最近邻采样 + alpha 混合。
        still_overlay: make(&vs, &fs_still_overlay, true)?,
    })
}
