use super::*;

fn has_parameter_sets(annexb: &[u8]) -> bool {
    has_parameter_sets_for(false, annexb)
}

fn prepend_parameter_sets(data: &mut Vec<u8>, parameter_sets: &[&[u8]]) {
    let mut with_ps =
        Vec::with_capacity(data.len() + parameter_sets.iter().map(|p| p.len() + 4).sum::<usize>());
    for ps in parameter_sets {
        with_ps.extend_from_slice(&ANNEXB_START_CODE);
        with_ps.extend_from_slice(ps);
    }
    with_ps.append(data);
    *data = with_ps;
}

fn inspect_avcc(input: &[u8], length_size: usize) -> Option<(bool, usize)> {
    inspect_avcc_for(false, input, length_size)
}

/// SPS / PPS / IDR slice 的合成 NAL（头字节 0x67 / 0x68 / 0x65 + 载荷）。
fn nal(header: u8, payload: &[u8]) -> Vec<u8> {
    let mut v = vec![header];
    v.extend_from_slice(payload);
    v
}

fn annexb_stream(nals: &[Vec<u8>]) -> Vec<u8> {
    let mut v = Vec::new();
    for n in nals {
        v.extend_from_slice(&ANNEXB_START_CODE);
        v.extend_from_slice(n);
    }
    v
}

fn avcc_stream(nals: &[Vec<u8>]) -> Vec<u8> {
    let mut v = Vec::new();
    for n in nals {
        v.extend_from_slice(&(n.len() as u32).to_be_bytes());
        v.extend_from_slice(n);
    }
    v
}

/// AVCC 输入：长度前缀全部替换为起始码，来源标记为 Avcc。
#[test]
fn converts_length_prefixed_avcc_input() {
    let sps = nal(0x67, &[1, 2, 3]);
    let pps = nal(0x68, &[4, 5]);
    let idr = nal(0x65, &[9; 16]);
    let input = avcc_stream(&[sps.clone(), pps.clone(), idr.clone()]);

    let (out, fmt) = normalize_to_annexb(&input, 4).expect("合法 AVCC 必须转换成功");
    assert_eq!(fmt, SourceFormat::Avcc);
    assert_eq!(out, annexb_stream(&[sps, pps, idr]));
    // 结构可解析：SPS、PPS、IDR 顺序出现。
    assert_eq!(nal_unit_types(&out), vec![7, 8, 5]);
}

/// 已经是 Annex-B 的输入：直通规整（3 字节起始码升为 4 字节），来源标记 Annex-B。
#[test]
fn passthrough_normalizes_annexb_input() {
    let idr = nal(0x65, &[7; 8]);
    let p = nal(0x41, &[1]);

    // 4 字节起始码：输出与输入逐字节一致。
    let input4 = annexb_stream(&[idr.clone(), p.clone()]);
    let (out4, fmt4) = normalize_to_annexb(&input4, 4).expect("Annex-B 必须直通");
    assert_eq!(fmt4, SourceFormat::AnnexB);
    assert_eq!(out4, input4);

    // 3 字节起始码：规整为 4 字节。
    let mut input3 = Vec::new();
    input3.extend_from_slice(&[0x00, 0x00, 0x01]);
    input3.extend_from_slice(&idr);
    let (out3, fmt3) = normalize_to_annexb(&input3, 4).expect("3 字节起始码也是合法 Annex-B");
    assert_eq!(fmt3, SourceFormat::AnnexB);
    assert_eq!(out3, annexb_stream(&[idr]));
}

/// 关键帧与参数集判定：IDR=5 判关键帧；SPS+PPS 齐备才算可独立解码。
#[test]
fn detects_idr_and_parameter_sets() {
    let idr_stream = annexb_stream(&[nal(0x67, &[1]), nal(0x68, &[1]), nal(0x65, &[2; 4])]);
    assert!(is_idr(&idr_stream));
    assert!(has_parameter_sets(&idr_stream));

    let p_stream = annexb_stream(&[nal(0x41, &[1])]);
    assert!(!is_idr(&p_stream), "非 IDR slice（type 1）不能判为关键帧");
    assert!(!has_parameter_sets(&p_stream), "缺 SPS/PPS 必须能被发现");

    // 只有 SPS 没有 PPS：参数集不齐。
    let sps_only = annexb_stream(&[nal(0x67, &[1]), nal(0x41, &[1])]);
    assert!(!has_parameter_sets(&sps_only));
}

/// 畸形输入必须返回 None，绝不能产出可疑码流：
/// - 长度前缀越界（声明长度超过剩余字节）；
/// - 长度前缀为 0（把起始码误读成长度的典型形态）；
/// - 非法 length_size；
/// - 空输入。
#[test]
fn rejects_malformed_input() {
    // 声明长度 64，实际只剩 4 字节。
    let truncated = {
        let mut v = 64u32.to_be_bytes().to_vec();
        v.extend_from_slice(&[0x65, 1, 2, 3]);
        v
    };
    assert!(normalize_to_annexb(&truncated, 4).is_none());

    // 长度前缀为 0。
    let zero_len = {
        let mut v = 0u32.to_be_bytes().to_vec();
        v.extend_from_slice(&[0x65, 1]);
        v
    };
    assert!(normalize_to_annexb(&zero_len, 4).is_none());

    assert!(
        normalize_to_annexb(&[0x65, 1], 0).is_none(),
        "length_size=0 非法"
    );
    assert!(
        normalize_to_annexb(&[0x65, 1], 9).is_none(),
        "length_size>8 非法"
    );
    assert!(normalize_to_annexb(&[], 4).is_none(), "空输入非法");
}

/// 参数集前插只动头部：原有 NAL 逐字节保留在其后。
#[test]
fn prepends_parameter_sets_in_order() {
    let sps = nal(0x67, &[1]);
    let pps = nal(0x68, &[2]);
    let idr = nal(0x65, &[3]);
    let mut body = annexb_stream(std::slice::from_ref(&idr));

    prepend_parameter_sets(&mut body, &[&sps, &pps]);
    assert_eq!(body, annexb_stream(&[sps, pps, idr]));
    assert_eq!(nal_unit_types(&body), vec![7, 8, 5]);
    assert!(has_parameter_sets(&body));
}

/// 逐 NAL 提取：类型与载荷一一对应，载荷不含起始码、含头字节。
#[test]
fn extracts_nal_payloads_with_types() {
    let sps = nal(0x67, &[1, 2]);
    let pps = nal(0x68, &[3]);
    let idr = nal(0x65, &[9; 12]);
    let stream = annexb_stream(&[sps.clone(), pps.clone(), idr.clone()]);

    let payloads = nal_payloads(&stream);
    assert_eq!(
        payloads,
        vec![
            (7u8, sps.as_slice()),
            (8u8, pps.as_slice()),
            (5u8, idr.as_slice())
        ],
        "(类型, 载荷) 必须与输入 NAL 逐个对应"
    );
    // 3 字节起始码同样可解析（规整前的流也能直接提取）。
    let mut stream3 = Vec::new();
    stream3.extend_from_slice(&[0x00, 0x00, 0x01]);
    stream3.extend_from_slice(&idr);
    assert_eq!(nal_payloads(&stream3), vec![(5u8, idr.as_slice())]);
    // 空流与不含起始码的字节：返回空（不越界、不产假 NAL）。
    assert!(nal_payloads(&[]).is_empty());
    assert!(nal_payloads(&[0x65, 1, 2]).is_empty());
}

/// Annex-B → AVCC 是 convert_avcc 的逆变换：往返（AVCC → Annex-B → AVCC）
/// 必须无损；畸形输入（无 NAL、非法 length_size）返回 None。
#[test]
fn converts_annexb_back_to_length_prefixed() {
    let sps = nal(0x67, &[1, 2, 3]);
    let pps = nal(0x68, &[4, 5]);
    let idr = nal(0x65, &[7; 16]);
    let original = avcc_stream(&[sps.clone(), pps.clone(), idr.clone()]);

    let (annexb, _) = normalize_to_annexb(&original, 4).expect("AVCC → Annex-B 必须成功");
    let back = to_length_prefixed(&annexb, 4).expect("Annex-B → AVCC 必须成功");
    assert_eq!(back, original, "往返必须逐字节还原（逆变换无损）");

    // 非默认长度前缀（2 字节）同样支持。
    let short = to_length_prefixed(&annexb, 2).expect("2 字节长度前缀合法");
    let mut expected = Vec::new();
    for n in [&sps, &pps, &idr] {
        expected.extend_from_slice(&(n.len() as u16).to_be_bytes());
        expected.extend_from_slice(n);
    }
    assert_eq!(short, expected);

    // 畸形输入：无起始码（不是 Annex-B）、空流、非法 length_size。
    assert!(
        to_length_prefixed(&original, 4).is_none(),
        "长度前缀输入不是 Annex-B"
    );
    assert!(to_length_prefixed(&[], 4).is_none());
    assert!(to_length_prefixed(&annexb, 0).is_none());
    assert!(to_length_prefixed(&annexb, 9).is_none());
}

/// 回归测试：长度在 256..=511 的 4 字节 AVCC NAL（前缀 `00 00 01 XX`，如 328 字节
/// `00 00 01 48`）绝不能被误判为 3 字节 Annex-B 起始码导致 `XX` 变成损坏 NAL 头。
#[test]
fn avcc_nal_length_256_to_511_not_misclassified_as_annexb() {
    // 1) 单 NAL：328 字节（0x00000148）P-slice（头 0x21）
    let p_slice = nal(0x21, &[0xE0; 327]);
    assert_eq!(p_slice.len(), 328);
    let single_avcc = avcc_stream(std::slice::from_ref(&p_slice));
    assert_eq!(&single_avcc[..4], &[0x00, 0x00, 0x01, 0x48]);

    let (out, fmt) = normalize_to_annexb(&single_avcc, 4).expect("328 字节 AVCC 必须成功转换");
    assert_eq!(fmt, SourceFormat::Avcc);
    assert_eq!(out, annexb_stream(std::slice::from_ref(&p_slice)));
    assert_eq!(nal_unit_types(&out), vec![1]);

    // 2) 多 NAL：首 NAL 正常，次 NAL 长度 300（0x0000012C）也不能被中途误判
    let sei = nal(0x06, &[1, 2, 3]);
    let p_mid = nal(0x41, &[0xAB; 299]);
    assert_eq!(p_mid.len(), 300);
    let multi_avcc = avcc_stream(&[sei.clone(), p_mid.clone()]);
    let (out2, fmt2) = normalize_to_annexb(&multi_avcc, 4).expect("多 NAL AVCC 必须成功转换");
    assert_eq!(fmt2, SourceFormat::Avcc);
    assert_eq!(out2, annexb_stream(&[sei, p_mid]));
    assert_eq!(nal_unit_types(&out2), vec![6, 1]);
}

#[test]
fn fast_avcc_path_matches_reference_for_idr_and_p_frames() {
    let sps = nal(0x67, &[1, 2, 3]);
    let pps = nal(0x68, &[4, 5]);
    let idr = nal(0x65, &[9; 24]);
    let p = nal(0x41, &[7; 327]);

    let idr_avcc = avcc_stream(std::slice::from_ref(&idr));
    let (is_idr_flag, body_len) = inspect_avcc(&idr_avcc, 4).expect("IDR AVCC 合法");
    assert!(is_idr_flag);
    assert_eq!(body_len, idr_avcc.len());
    let fast_idr = write_avcc_as_annexb(&idr_avcc, 4, &[&sps, &pps], body_len);
    let (mut ref_idr, _) = normalize_to_annexb(&idr_avcc, 4).unwrap();
    prepend_parameter_sets(&mut ref_idr, &[&sps, &pps]);
    assert_eq!(fast_idr, ref_idr);

    let p_avcc = avcc_stream(std::slice::from_ref(&p));
    let (is_p_idr, p_body_len) = inspect_avcc(&p_avcc, 4).expect("P AVCC 合法");
    assert!(!is_p_idr);
    assert_eq!(p_body_len, p_avcc.len());
    let fast_p = write_avcc_as_annexb(&p_avcc, 4, &[], p_body_len);
    let (ref_p, _) = normalize_to_annexb(&p_avcc, 4).unwrap();
    assert_eq!(fast_p, ref_p);

    // Annex-B 输入不被 inspect_avcc 误认
    let annexb_single = annexb_stream(std::slice::from_ref(&idr));
    assert!(inspect_avcc(&annexb_single, 4).is_none());
    assert!(inspect_avcc(&[0x00, 0x00, 0x00, 0x01, 0x65], 4).is_none());
}
