//! 单窗口独立硬件视频解码与 Metal 呈现管线（`rc-decode-vt` + `rc-render-macos`）。
//!
//! 关键生命周期与低延迟保证：
//! - 每个共享窗口独享一个 [`VtDecoder`] + [`MetalRenderer`]（绑定该窗 `NSView` 上的 `CAMetalLayer`），
//!   不与全屏流或其他窗口共享解码状态；
//! - 独立解码线程使用 1-slot 覆盖邮箱（非关键帧拥塞时直接覆盖丢旧，关键帧/IDR 永不被覆盖），
//!   避免解码瞬时抖动反压 UDS 读线程；
//! - 窗口关闭时立即 `Drop` [`WindowVideoPipeline`]：停解码线程并同步 `join()` → 释放 `VtDecoder` →
//!   释放 `MetalRenderer`（确定性回收 `CVMetalTextureCache` 与 `CAMetalLayer` 引用）。

#![cfg(target_os = "macos")]

use std::ffi::c_void;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rc_decode::{DecodeOutput, Decoder};
use rc_decode_vt::{VtDecoder, VtDecoderConfig};
use rc_encode::{BitstreamFormat, Codec};
use rc_render::Renderer;
use rc_render_macos::{MetalRenderer, MetalRendererConfig};
use rc_types::{FrameKind, Resolution, Timestamp};

use crate::ipc::{codec_from_wire, EncodedVideoPacket};

struct MailboxState {
    stop: bool,
    pending_idr: Option<EncodedVideoPacket>,
    pending_delta: Option<EncodedVideoPacket>,
}

/// 单窗口独立硬解 + Metal 呈现管线句柄。
pub(crate) struct WindowVideoPipeline {
    mailbox: Arc<(Mutex<MailboxState>, Condvar)>,
    worker: Option<JoinHandle<()>>,
}

impl WindowVideoPipeline {
    /// 绑定主线程创建的 `CAMetalLayer` 裸指针并启动单窗独立硬解呈现线程。
    ///
    /// # Safety 契约
    /// `layer_ptr` 必须指向合法且已挂载到窗口视图树上的 `CAMetalLayer`（`MetalRenderer::from_raw_layer`
    /// 会对其 retain 强引用）。
    pub(crate) fn spawn(
        window_id: u32,
        layer_ptr: *mut c_void,
        initial_phys_size: (u32, u32),
        on_idr_decoded: Option<Arc<dyn Fn(u32, u64) + Send + Sync>>,
        on_request_idr: Option<Arc<dyn Fn(u32, u8) + Send + Sync>>,
    ) -> Result<Self, String> {
        let size = (initial_phys_size.0.max(2), initial_phys_size.1.max(2));
        let cfg = MetalRendererConfig {
            size,
            vsync: false,
            session_start: Some(Instant::now()),
            cursor_compositing: false,
            async_present: true,
        };
        let mut renderer = MetalRenderer::from_raw_layer(layer_ptr, cfg)
            .map_err(|e| format!("init window MetalRenderer({window_id}): {e}"))?;

        let mailbox = Arc::new((
            Mutex::new(MailboxState {
                stop: false,
                pending_idr: None,
                pending_delta: None,
            }),
            Condvar::new(),
        ));
        let mb_worker = Arc::clone(&mailbox);

        let worker = thread::Builder::new()
            .name(format!("rc-win-dec-{window_id}"))
            .spawn(move || {
                let mut active_codec: Option<Codec> = None;
                let mut decoder: Option<VtDecoder> = None;
                let mut logical_clock_us: u32 = 100_000;
                let mut current_render_size = size;
                let mut last_idr_req_at: Option<Instant> = None;

                loop {
                    let pkt = {
                        let (lock, cv) = &*mb_worker;
                        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                        while !st.stop && st.pending_idr.is_none() && st.pending_delta.is_none() {
                            st = cv.wait(st).unwrap_or_else(|e| e.into_inner());
                        }
                        if st.stop {
                            break;
                        }
                        if let Some(idr) = st.pending_idr.take() {
                            idr
                        } else if let Some(delta) = st.pending_delta.take() {
                            delta
                        } else {
                            continue;
                        }
                    };

                    let codec = codec_from_wire(pkt.codec).unwrap_or(Codec::H264);
                    if active_codec != Some(codec) || decoder.is_none() {
                        let bitstream_format = match codec {
                            Codec::H264 | Codec::Hevc => BitstreamFormat::AnnexB,
                            Codec::Av1 => BitstreamFormat::Obu,
                        };
                        let dec_cfg = VtDecoderConfig {
                            codec,
                            bitstream_format,
                            max_resolution: Resolution::new(4096, 4096),
                        };
                        match VtDecoder::new(dec_cfg) {
                            Ok(dec) => {
                                decoder = Some(dec);
                                active_codec = Some(codec);
                            }
                            Err(_) => continue,
                        }
                    }

                    let Some(dec) = decoder.as_mut() else {
                        continue;
                    };
                    let kind = if pkt.is_keyframe() {
                        FrameKind::Idr
                    } else {
                        FrameKind::P
                    };
                    logical_clock_us = logical_clock_us.wrapping_add(50_000);
                    let deadline_ts = Timestamp(logical_clock_us);

                    match dec.decode(&pkt.data, kind, deadline_ts) {
                        Ok(DecodeOutput::Frame(decoded)) => {
                            let target_sz = (decoded.width.max(2), decoded.height.max(2));
                            if target_sz != current_render_size
                                && renderer.resize(target_sz).is_ok()
                            {
                                current_render_size = target_sz;
                            }
                            let _ = renderer.present(decoded);
                            if pkt.is_keyframe() {
                                if let Some(cb) = &on_idr_decoded {
                                    cb(window_id, pkt.timestamp_us);
                                }
                            }
                        }
                        Ok(DecodeOutput::NeedKeyframe) => {
                            let should_req = last_idr_req_at
                                .map_or(true, |t| t.elapsed() >= Duration::from_millis(250));
                            if should_req {
                                last_idr_req_at = Some(Instant::now());
                                if let Some(cb) = &on_request_idr {
                                    cb(window_id, 1);
                                }
                            }
                        }
                        Ok(DecodeOutput::Nothing) => {}
                        Err(_) => {
                            let _ = dec.flush();
                            let should_req = last_idr_req_at
                                .map_or(true, |t| t.elapsed() >= Duration::from_millis(250));
                            if should_req {
                                last_idr_req_at = Some(Instant::now());
                                if let Some(cb) = &on_request_idr {
                                    cb(window_id, 2);
                                }
                            }
                        }
                    }
                }
                // 明确在此线程退出前先销毁解码器再销毁渲染器（释放 GPU 资源）。
                drop(decoder);
                drop(renderer);
            })
            .map_err(|e| format!("spawn window decode thread({window_id}): {e}"))?;

        Ok(Self {
            mailbox,
            worker: Some(worker),
        })
    }

    /// 推入一帧压缩视频包（非阻塞：IDR 独占槽位永不被 P 帧覆盖，P 帧保留最新）。
    pub(crate) fn enqueue(&self, pkt: EncodedVideoPacket) {
        let (lock, cv) = &*self.mailbox;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        if st.stop {
            return;
        }
        if pkt.is_keyframe() {
            st.pending_idr = Some(pkt);
            st.pending_delta = None;
        } else {
            st.pending_delta = Some(pkt);
        }
        cv.notify_one();
    }
}

impl Drop for WindowVideoPipeline {
    fn drop(&mut self) {
        {
            let (lock, cv) = &*self.mailbox;
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            st.stop = true;
            st.pending_idr = None;
            st.pending_delta = None;
            cv.notify_all();
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

/// 等待超时工具（保留给未来单窗帧节拍诊断用）。
#[allow(dead_code)]
pub(crate) const DECODE_POLL_SLICE: Duration = Duration::from_millis(8);
