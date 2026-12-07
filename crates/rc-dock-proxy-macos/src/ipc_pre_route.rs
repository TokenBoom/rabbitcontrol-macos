//! 有界预路由视频流首帧缓存：消除 `rc-ui-poller` 0–20ms 轮询空窗期 `NoRoute` 静默丢弃菜单唯一首帧 IDR。
//!
//! 100% 安全 Rust，纯内存数据结构，受帧数、字节数、全局流数与 TTL 四重有界约束。

#![deny(unsafe_code)]

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use crate::ipc_proto::{encode_video_frame_parts, PendingBuffer, VIDEO_FLAG_KEYFRAME};
use crate::ipc_queue::{ChildChannel, VideoEnqueueOutcome};

/// 预路由缓存全局最多追踪的 `(session_id, stream_id)` 槽位数。
pub const PRE_ROUTE_MAX_STREAMS: usize = 32;
/// 单条预路由流最多缓存的压缩帧数（覆盖首帧 IDR + 少量紧随 P 帧）。
pub const PRE_ROUTE_MAX_FRAMES: usize = 8;
/// 单条预路由流最大字节上限（2 MiB）。
pub const PRE_ROUTE_MAX_BYTES: usize = 2 * 1024 * 1024;
/// 预路由槽位生存期（2 秒，超时自动淘汰杜绝残留）。
pub const PRE_ROUTE_TTL: Duration = Duration::from_secs(2);

/// 暂存于预路由队列中的单帧压缩视频载荷。
#[derive(Debug, Clone)]
pub(crate) struct PreRoutePacket {
    pub(crate) codec: u8,
    pub(crate) flags: u8,
    pub(crate) explicit_dims: Option<(u16, u16)>,
    pub(crate) timestamp_us: u64,
    pub(crate) data: Vec<u8>,
}

impl PreRoutePacket {
    #[inline]
    pub(crate) const fn is_keyframe(&self) -> bool {
        (self.flags & VIDEO_FLAG_KEYFRAME) != 0
    }
}

/// 单条 `(session_id, stream_id)` 的有界预路由首帧队列。
#[derive(Debug)]
pub(crate) struct PreRouteStreamBuffer {
    pub(crate) frames: VecDeque<PreRoutePacket>,
    total_bytes: usize,
    updated_at: Instant,
    /// 是否因缺首 IDR、单帧超限或队列满载发生参考链断裂（绑定路由时将触发 `mark_window_broken` + 锁外请求 IDR）。
    pub(crate) broken: bool,
}

impl PreRouteStreamBuffer {
    fn new(now: Instant) -> Self {
        Self {
            frames: VecDeque::new(),
            total_bytes: 0,
            updated_at: now,
            broken: false,
        }
    }

    fn push(&mut self, pkt: PreRoutePacket, now: Instant) {
        self.updated_at = now;
        let pkt_bytes = pkt.data.len();
        if pkt.is_keyframe() {
            self.frames.clear();
            self.total_bytes = 0;
            if pkt_bytes > PRE_ROUTE_MAX_BYTES {
                self.broken = true;
                return;
            }
            self.broken = false;
            self.total_bytes = pkt_bytes;
            self.frames.push_back(pkt);
            return;
        }
        if self.broken || self.frames.is_empty() {
            self.broken = true;
            return;
        }
        if self.frames.len() >= PRE_ROUTE_MAX_FRAMES
            || self.total_bytes.saturating_add(pkt_bytes) > PRE_ROUTE_MAX_BYTES
        {
            self.frames.clear();
            self.total_bytes = 0;
            self.broken = true;
            return;
        }
        self.total_bytes += pkt_bytes;
        self.frames.push_back(pkt);
    }
}

/// 全局有界预路由视频流缓存表。
#[derive(Debug, Default)]
pub(crate) struct PreRouteBufferTable {
    slots: HashMap<(u64, u8), PreRouteStreamBuffer>,
}

impl PreRouteBufferTable {
    /// 推入一帧尚未绑定路由的压缩视频载荷（自动淘汰过期与超容最旧槽位）。
    pub(crate) fn push_at(
        &mut self,
        session_id: u64,
        stream_id: u8,
        pkt: PreRoutePacket,
        now: Instant,
    ) {
        if stream_id == 0 {
            return;
        }
        self.evict_expired_at(now);
        let key = (session_id, stream_id);
        if !self.slots.contains_key(&key) && self.slots.len() >= PRE_ROUTE_MAX_STREAMS {
            if let Some(&oldest_key) = self
                .slots
                .iter()
                .min_by_key(|(_, buf)| buf.updated_at)
                .map(|(k, _)| k)
            {
                self.slots.remove(&oldest_key);
            }
        }
        self.slots
            .entry(key)
            .or_insert_with(|| PreRouteStreamBuffer::new(now))
            .push(pkt, now);
    }

    /// 取出指定流的未过期预路由缓冲（若已过 TTL 则丢弃返回 `None`）。
    pub(crate) fn take_fresh_at(
        &mut self,
        session_id: u64,
        stream_id: u8,
        now: Instant,
    ) -> Option<PreRouteStreamBuffer> {
        let buf = self.slots.remove(&(session_id, stream_id))?;
        if now.saturating_duration_since(buf.updated_at) > PRE_ROUTE_TTL {
            return None;
        }
        Some(buf)
    }

    /// 清理所有超过 [`PRE_ROUTE_TTL`] 的过期槽位。
    pub(crate) fn evict_expired_at(&mut self, now: Instant) {
        self.slots
            .retain(|_, buf| now.saturating_duration_since(buf.updated_at) <= PRE_ROUTE_TTL);
    }

    /// 移除单条流预路由槽位。
    pub(crate) fn remove(&mut self, session_id: u64, stream_id: u8) {
        self.slots.remove(&(session_id, stream_id));
    }

    /// 移除指定会话的全部预路由槽位。
    pub(crate) fn remove_session(&mut self, session_id: u64) {
        self.slots.retain(|&(sid, _), _| sid != session_id);
    }

    /// 清空全部预路由槽位。
    pub(crate) fn clear(&mut self) {
        self.slots.clear();
    }
}

/// 将已取出的预路由缓冲按 FIFO 顺序冲刷至活跃 `ChildChannel`，返回是否需要触发断链补发 IDR。
pub(crate) fn flush_pre_route_to_channel(
    pre_buf: PreRouteStreamBuffer,
    ch: &ChildChannel,
    window_id: u32,
    fallback_dims: (u16, u16),
) -> bool {
    if pre_buf.broken {
        ch.mark_window_broken(window_id);
        return true;
    }
    let mut need_idr = false;
    for pkt in pre_buf.frames {
        let pkt_dims = pkt.explicit_dims.unwrap_or(fallback_dims);
        let outcome = ch.send_video_lazy(window_id, pkt.is_keyframe(), || {
            encode_video_frame_parts(
                pkt.codec,
                pkt.flags,
                pkt_dims.0,
                pkt_dims.1,
                window_id,
                pkt.timestamp_us,
                &pkt.data,
            )
        });
        if outcome == VideoEnqueueOutcome::ChainBrokenNow {
            need_idr = true;
        }
    }
    need_idr
}

/// 将已取出的预路由缓冲按 FIFO 顺序冲刷至冷启动 `PendingBuffer`，返回是否需要触发断链补发 IDR。
pub(crate) fn flush_pre_route_to_pending(
    pre_buf: PreRouteStreamBuffer,
    pending: &mut PendingBuffer,
    window_id: u32,
    fallback_dims: (u16, u16),
) -> bool {
    if pre_buf.broken {
        pending.mark_window_broken(window_id);
        return true;
    }
    let mut need_idr = false;
    for pkt in pre_buf.frames {
        let pkt_dims = pkt.explicit_dims.unwrap_or(fallback_dims);
        let was_broken = pending.is_window_broken(window_id);
        let ok = pending.push_video_lazy(window_id, pkt.is_keyframe(), || {
            encode_video_frame_parts(
                pkt.codec,
                pkt.flags,
                pkt_dims.0,
                pkt_dims.1,
                window_id,
                pkt.timestamp_us,
                &pkt.data,
            )
        });
        if !ok && !was_broken && pending.is_window_broken(window_id) {
            need_idr = true;
        }
    }
    need_idr
}

#[cfg(test)]
mod tests {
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
}
