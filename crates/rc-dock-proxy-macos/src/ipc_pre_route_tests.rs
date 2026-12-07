use super::*;
use crate::ipc_proto::WIRE_CODEC_HEVC;

fn mk_pkt(seq: u64, is_idr: bool, len: usize) -> PreRoutePacket {
    PreRoutePacket {
        codec: WIRE_CODEC_HEVC,
        flags: if is_idr { VIDEO_FLAG_KEYFRAME } else { 0 },
        explicit_dims: Some((320, 240)),
        timestamp_us: seq,
        data: vec![0xAA; len],
    }
}

#[test]
fn pre_route_table_buffers_fifo_and_enforces_broken_caps_ttl_and_cleanups() {
    let mut table = PreRouteBufferTable::default();
    let t0 = Instant::now();

    // 1. IDR + P 严格保序暂存
    table.push_at(1, 7, mk_pkt(10, true, 64), t0);
    table.push_at(1, 7, mk_pkt(11, false, 32), t0 + Duration::from_millis(5));
    let buf = table
        .take_fresh_at(1, 7, t0 + Duration::from_millis(10))
        .expect("buffered");
    assert!(!buf.broken);
    assert_eq!(buf.frames.len(), 2);
    assert!(buf.frames[0].is_keyframe());
    assert_eq!(buf.frames[0].timestamp_us, 10);
    assert_eq!(buf.frames[1].timestamp_us, 11);

    // 2. 孤立 P 帧置 broken，不缓存残缺帧
    table.push_at(1, 8, mk_pkt(20, false, 32), t0);
    let broken_buf = table
        .take_fresh_at(1, 8, t0 + Duration::from_millis(10))
        .expect("broken slot");
    assert!(broken_buf.broken);
    assert!(broken_buf.frames.is_empty());

    // 3. 超出帧数上限（> PRE_ROUTE_MAX_FRAMES）置 broken 清空
    table.push_at(1, 9, mk_pkt(30, true, 32), t0);
    for i in 1..=PRE_ROUTE_MAX_FRAMES as u64 {
        table.push_at(1, 9, mk_pkt(30 + i, false, 32), t0);
    }
    let overflow_buf = table.take_fresh_at(1, 9, t0).expect("overflow slot");
    assert!(overflow_buf.broken);
    assert!(overflow_buf.frames.is_empty());

    // 4. TTL 过期后 take_fresh_at 返回 None
    table.push_at(1, 10, mk_pkt(40, true, 32), t0);
    assert!(table
        .take_fresh_at(1, 10, t0 + PRE_ROUTE_TTL + Duration::from_millis(1))
        .is_none());

    // 5. 全局流上限 PRE_ROUTE_MAX_STREAMS 淘汰最旧槽位
    for s in 1..=(PRE_ROUTE_MAX_STREAMS as u8 + 4) {
        table.push_at(
            2,
            s,
            mk_pkt(u64::from(s), true, 16),
            t0 + Duration::from_millis(u64::from(s)),
        );
    }
    assert!(table.slots.len() <= PRE_ROUTE_MAX_STREAMS);
    assert!(table
        .take_fresh_at(2, 1, t0 + Duration::from_millis(50))
        .is_none());

    // 6. remove_session / clear 彻底清空
    table.push_at(1, 11, mk_pkt(50, true, 16), t0);
    table.remove_session(2);
    assert!(table
        .take_fresh_at(2, PRE_ROUTE_MAX_STREAMS as u8 + 4, t0)
        .is_none());
    assert!(table.take_fresh_at(1, 11, t0).is_some());
    table.push_at(3, 12, mk_pkt(60, true, 16), t0);
    table.clear();
    assert!(table.slots.is_empty());
}
