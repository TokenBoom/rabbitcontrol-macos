//! H.264 裸流的封装转换与 NAL 结构解析。
//!
//! 纯函数、无 unsafe、无平台依赖 —— 在任何目标上都可以单元测试。
//!
//! # 为什么需要它
//! VideoToolbox 的压缩输出是 **AVCC 风格**：NAL 之间用长度前缀分隔，
//! SPS/PPS 放在 `CMVideoFormatDescription` 里而不在裸流中（SDK 头文件里
//! 没有 Annex-B 输出开关，见 `ffi` 模块的说明）。而本项目管线统一消费
//! Annex-B（`EncoderCaps::bitstream_format` 声明什么，解码端就按什么解析，
//! 两者不能混用），所以输出侧必须做一次 AVCC → Annex-B 的重排。
//!
//! 转换是防御式的：输入若已经是 Annex-B（起始码开头）则按 Annex-B 规整
//! 直通，不假设某个 macOS 版本的输出细节。

/// Annex-B 起始码（4 字节形式）。
pub(crate) const ANNEXB_START_CODE: [u8; 4] = [0x00, 0x00, 0x00, 0x01];

/// 输入裸流的源封装格式（[`normalize_to_annexb`] 的判定结果）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SourceFormat {
    /// 长度前缀分隔的 NAL（VideoToolbox 的默认输出形态）。
    Avcc,
    /// 起始码分隔的 NAL。
    AnnexB,
}

/// `pos` 处是否是 Annex-B 起始码；是则返回其长度（4 或 3 字节形式）。
pub(crate) fn start_code_len_at(buf: &[u8], pos: usize) -> Option<usize> {
    let rest = buf.get(pos..)?;
    if rest.len() >= 4 && rest[0] == 0 && rest[1] == 0 && rest[2] == 0 && rest[3] == 1 {
        Some(4)
    } else if rest.len() >= 3 && rest[0] == 0 && rest[1] == 0 && rest[2] == 1 {
        Some(3)
    } else {
        None
    }
}

/// NAL 头字节的 `nal_unit_type`（H.264：低 5 位；HEVC：`(header >> 1) & 0x3f`）。
pub(crate) const fn nal_unit_type_for(is_hevc: bool, header: u8) -> u8 {
    if is_hevc {
        (header >> 1) & 0x3f
    } else {
        header & 0x1f
    }
}

/// 判定该 NAL 类型是否为关键帧（IDR / IRAP）。
#[inline]
pub(crate) const fn is_keyframe_nal(is_hevc: bool, nal_type: u8) -> bool {
    if is_hevc {
        nal_type >= 16 && nal_type <= 21
    } else {
        nal_type == 5
    }
}

/// 扫描 Annex-B 流，按编解码器规则返回其中全部 NAL 的 `nal_unit_type` 序列。
pub(crate) fn nal_unit_types_for(is_hevc: bool, annexb: &[u8]) -> Vec<u8> {
    let mut types = Vec::new();
    let mut pos = 0;
    while pos < annexb.len() {
        match start_code_len_at(annexb, pos) {
            Some(code_len) => {
                let header_pos = pos + code_len;
                if let Some(&header) = annexb.get(header_pos) {
                    types.push(nal_unit_type_for(is_hevc, header));
                }
                pos = header_pos + 1;
            }
            None => {
                if pos + 2 < annexb.len() && annexb[pos + 2] > 1 {
                    pos += 3;
                } else {
                    pos += 1;
                }
            }
        }
    }
    types
}

/// 扫描 Annex-B 流，返回其中全部 NAL 的 nal_unit_type 序列（H.264）。
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn nal_unit_types(annexb: &[u8]) -> Vec<u8> {
    nal_unit_types_for(false, annexb)
}

/// 按编解码器判定 Annex-B 流是否含关键帧 slice。
pub(crate) fn is_idr_for(is_hevc: bool, annexb: &[u8]) -> bool {
    nal_unit_types_for(is_hevc, annexb)
        .into_iter()
        .any(|t| is_keyframe_nal(is_hevc, t))
}

/// 是否含 IDR slice（H.264 nal_unit_type == 5）。
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn is_idr(annexb: &[u8]) -> bool {
    is_idr_for(false, annexb)
}

/// 扫描 Annex-B 流，按编解码器返回 `(nal_unit_type, 载荷切片)` 序列。
pub(crate) fn nal_payloads_for(is_hevc: bool, annexb: &[u8]) -> Vec<(u8, &[u8])> {
    let mut out = Vec::new();
    let mut pos = 0;
    while pos < annexb.len() {
        match start_code_len_at(annexb, pos) {
            Some(code_len) => {
                let payload_start = pos + code_len;
                let mut next = payload_start;
                while next < annexb.len() {
                    if next + 2 < annexb.len() && annexb[next + 2] > 1 {
                        next += 3;
                        continue;
                    }
                    if start_code_len_at(annexb, next).is_some() {
                        break;
                    }
                    next += 1;
                }
                if let Some((header, payload)) = annexb
                    .get(payload_start..next)
                    .and_then(|s| s.split_first().map(|(h, _)| (*h, s)))
                {
                    if !is_hevc || payload.len() >= 2 {
                        out.push((nal_unit_type_for(is_hevc, header), payload));
                    }
                }
                pos = next;
            }
            None => {
                if pos + 2 < annexb.len() && annexb[pos + 2] > 1 {
                    pos += 3;
                } else {
                    pos += 1;
                }
            }
        }
    }
    out
}

/// 扫描 Annex-B 流，按 `(nal_unit_type, 载荷切片)` 逐 NAL 返回（H.264）。
pub(crate) fn nal_payloads(annexb: &[u8]) -> Vec<(u8, &[u8])> {
    nal_payloads_for(false, annexb)
}

/// Annex-B → AVCC：每个 NAL 的起始码替换为 `length_size` 字节大端长度前缀。
///
/// [`to_length_prefixed`] 是 [`convert_avcc`](normalize_to_annexb) 的逆变换：
/// E6 解码验证把本 crate 输出的 Annex-B 帧重排回 VideoToolbox 解码器期望的
/// 长度前缀形态。输入必须以起始码开头且含至少一个非空 NAL，长度前缀
/// 越界（超过 `length_size` 字节可表示的范围）返回 `None`。
pub(crate) fn to_length_prefixed(annexb: &[u8], length_size: usize) -> Option<Vec<u8>> {
    if length_size == 0 || length_size > 8 {
        return None;
    }
    let nals = nal_payloads(annexb);
    if nals.is_empty() {
        return None;
    }
    let max_len: u128 = (1u128 << (8 * length_size)) - 1;
    let mut out = Vec::with_capacity(annexb.len());
    for (_, payload) in nals {
        let len = payload.len() as u128;
        if len > max_len {
            return None;
        }
        let bytes = len.to_be_bytes();
        out.extend_from_slice(&bytes[(16 - length_size)..]);
        out.extend_from_slice(payload);
    }
    Some(out)
}

/// 是否同时含 SPS（7）与 PPS（8）—— 一帧可独立解码的前提。
/// Annex-B 流是否同时包含完整参数集（H.264: SPS+PPS；HEVC: VPS+SPS+PPS）。
pub(crate) fn has_parameter_sets_for(is_hevc: bool, annexb: &[u8]) -> bool {
    let types = nal_unit_types_for(is_hevc, annexb);
    if is_hevc {
        types.contains(&32) && types.contains(&33) && types.contains(&34)
    } else {
        types.contains(&7) && types.contains(&8)
    }
}

/// 把输入裸流规整成 4 字节起始码的 Annex-B。
///
/// 判定顺序：**严格 AVCC 优先，再尝试 Annex-B**。
///
/// 为什么不能先查 `00 00 01` 起始码：VideoToolbox 输出 4 字节大端长度前缀 AVCC，
/// 任何长度落在 `256..=511`（`0x00000100..=0x000001FF`）的 NAL（如静屏/低纹理
/// P 帧，例如 328 字节 `00 00 01 48`）其前 3 字节恰好等于 Annex-B 3 字节起始码
/// `00 00 01`。若先按起始码判定，会把第 4 字节 `0x48` 当成损坏的 NAL 头灌给解码器。
/// 严格 AVCC 校验要求所有 NAL 长度之和**精确等于 `input.len()`**，只有在严格 AVCC
/// 不成立（或为单字节 4 字节起始码 `[00 00 00 01 XX]`）时才走 Annex-B 规整。
///
/// 返回 `None` 表示输入既非合法 AVCC 也非合法 Annex-B（长度越界 / 空 NAL），
/// 此时绝不能把可疑字节发给解码端。
pub(crate) fn normalize_to_annexb(
    input: &[u8],
    length_size: usize,
) -> Option<(Vec<u8>, SourceFormat)> {
    if length_size == 0 || length_size > 8 {
        return None;
    }
    if input.is_empty() {
        return None;
    }
    if let Some(converted) = convert_avcc(input, length_size) {
        return Some((converted, SourceFormat::Avcc));
    }
    if start_code_len_at(input, 0).is_some() {
        let normalized = normalize_annexb(input)?;
        Some((normalized, SourceFormat::AnnexB))
    } else {
        None
    }
}

/// Annex-B 输入的规整：按起始码切分，统一重发 4 字节起始码。
fn normalize_annexb(input: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len());
    let mut pos = 0;
    while pos < input.len() {
        let code_len = start_code_len_at(input, pos)?;
        let payload_start = pos + code_len;
        // 载荷延伸到下一个起始码（或流尾）。
        let mut next = payload_start;
        while next < input.len() {
            if next + 2 < input.len() && input[next + 2] > 1 {
                next += 3;
                continue;
            }
            if start_code_len_at(input, next).is_some() {
                break;
            }
            next += 1;
        }
        let payload = input.get(payload_start..next)?;
        if payload.is_empty() {
            // 起始码后没有任何字节：不是合法 NAL 序列。
            return None;
        }
        out.extend_from_slice(&ANNEXB_START_CODE);
        out.extend_from_slice(payload);
        pos = next;
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

/// 严格 AVCC 预检：O(NAL 个数) 校验长度前缀结构并判定是否含 IDR（type 5），
/// 同时返回输出 Annex-B 体（不含外插 SPS/PPS）的精确字节数。
///
/// 与 [`convert_avcc`] 采用完全相同的严格判定规则：不合法或疑似 Annex-B 返回 `None`。
pub(crate) fn inspect_avcc_for(
    is_hevc: bool,
    input: &[u8],
    length_size: usize,
) -> Option<(bool, usize)> {
    if length_size == 0 || length_size > 8 || input.is_empty() {
        return None;
    }
    if length_size == 4 && input.len() == 5 && input.starts_with(&ANNEXB_START_CODE) {
        return None;
    }
    let mut pos = 0usize;
    let mut is_idr_frame = false;
    let mut annexb_body_len = 0usize;
    while pos < input.len() {
        let len_bytes = input.get(pos..pos + length_size)?;
        let mut nal_len = 0usize;
        for &b in len_bytes {
            nal_len = (nal_len << 8) | b as usize;
        }
        if nal_len == 0 {
            return None;
        }
        let payload_start = pos.checked_add(length_size)?;
        let end = payload_start.checked_add(nal_len)?;
        let header = *input.get(payload_start)?;
        if end > input.len() {
            return None;
        }
        if is_keyframe_nal(is_hevc, nal_unit_type_for(is_hevc, header)) {
            is_idr_frame = true;
        }
        annexb_body_len = annexb_body_len.checked_add(4)?.checked_add(nal_len)?;
        pos = end;
    }
    if annexb_body_len == 0 {
        None
    } else {
        Some((is_idr_frame, annexb_body_len))
    }
}

/// 单次分配、单次拷贝把已通过 [`inspect_avcc_for`] 校验的 AVCC 字节流（及可选前置 SPS/PPS）
/// 写入 Annex-B 缓冲。
///
/// 调用前须确保 `input` 已由 `inspect_avcc_for(is_hevc, input, length_size)` 返回 `Some((_, body_len))`。
pub(crate) fn write_avcc_as_annexb(
    input: &[u8],
    length_size: usize,
    parameter_sets: &[&[u8]],
    body_len: usize,
) -> Vec<u8> {
    let ps_len: usize = parameter_sets.iter().map(|p| 4 + p.len()).sum();
    let mut out = Vec::with_capacity(ps_len + body_len);
    for ps in parameter_sets {
        out.extend_from_slice(&ANNEXB_START_CODE);
        out.extend_from_slice(ps);
    }
    let mut pos = 0usize;
    while pos < input.len() {
        let mut nal_len = 0usize;
        for &b in &input[pos..pos + length_size] {
            nal_len = (nal_len << 8) | b as usize;
        }
        let payload_start = pos + length_size;
        let end = payload_start + nal_len;
        out.extend_from_slice(&ANNEXB_START_CODE);
        out.extend_from_slice(&input[payload_start..end]);
        pos = end;
    }
    out
}

/// 严格 AVCC 输入转换：`[长度前缀][NAL]...` → `[起始码][NAL]...`。
///
/// 要求所有 NAL 长度均为正且严格拼满整个 `input`；不做流中途 `00 00 01`
/// 猜测（否则长度在 `256..=511` 的后续 NAL 会被误判为 3 字节起始码）。
fn convert_avcc(input: &[u8], length_size: usize) -> Option<Vec<u8>> {
    // 5 字节的 `[00, 00, 00, 01, X]` 优先视为 4 字节起始码的 Annex-B 单字节 NAL。
    if length_size == 4 && input.len() == 5 && input.starts_with(&ANNEXB_START_CODE) {
        return None;
    }
    let mut out = Vec::with_capacity(input.len());
    let mut pos = 0;
    while pos < input.len() {
        let len_bytes = input.get(pos..pos + length_size)?;
        let mut nal_len = 0usize;
        for &b in len_bytes {
            nal_len = (nal_len << 8) | b as usize;
        }
        if nal_len == 0 {
            // 长度为 0 的“NAL”必然是误读的前缀（比如把起始码读成了长度）。
            return None;
        }
        let end = pos.checked_add(length_size)?.checked_add(nal_len)?;
        let payload = input.get(pos + length_size..end)?;
        out.extend_from_slice(&ANNEXB_START_CODE);
        out.extend_from_slice(payload);
        pos = end;
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

#[cfg(test)]
#[path = "annexb_tests.rs"]
mod tests;
