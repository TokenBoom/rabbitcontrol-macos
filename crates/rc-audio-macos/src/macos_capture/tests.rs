use super::*;
use rc_audio::codec::SAMPLES_PER_CHANNEL_20MS;

const STEREO_CHUNK_SAMPLES_48K: usize = SAMPLES_PER_CHANNEL_20MS * (DEFAULT_CHANNELS as usize);

#[test]
fn extracts_non_interleaved_float32_stereo() {
    let left_samples: [f32; 4] = [0.0, 0.5, -0.5, 1.0];
    let right_samples: [f32; 4] = [-1.0, 0.25, f32::NAN, 1.5];
    let mut left_bytes = Vec::new();
    let mut right_bytes = Vec::new();
    for s in left_samples {
        left_bytes.extend_from_slice(&s.to_ne_bytes());
    }
    for s in right_samples {
        right_bytes.extend_from_slice(&s.to_ne_bytes());
    }

    let spec = PcmFormatSpec {
        sample_rate: DEFAULT_SAMPLE_RATE,
        is_float: true,
        is_signed_int: false,
        is_non_interleaved: true,
        is_big_endian: false,
        channels: 2,
        bits_per_channel: 32,
    };
    let mut out = Vec::new();
    extract_stereo_i16_from_buffers(&[&left_bytes, &right_bytes], spec, &mut out);
    assert_eq!(out.len(), 8);
    assert_eq!(out[0], 0);
    assert_eq!(out[1], i16::MIN);
    assert!((out[2] - 16_384).abs() <= 1);
    assert!((out[3] - 8_192).abs() <= 1);
    assert!((out[4] + 16_384).abs() <= 1);
    assert_eq!(out[5], 0); // NaN clamped safely to 0
    assert_eq!(out[6], i16::MAX);
    assert_eq!(out[7], i16::MAX); // +1.5 clamped to +1.0 -> i16::MAX
}

#[test]
fn extracts_interleaved_int16_and_mono_float32() {
    let interleaved_i16: [i16; 4] = [100, -200, 300, -400];
    let mut raw_i16 = Vec::new();
    for s in interleaved_i16 {
        raw_i16.extend_from_slice(&s.to_ne_bytes());
    }
    let spec_i16 = PcmFormatSpec {
        sample_rate: DEFAULT_SAMPLE_RATE,
        is_float: false,
        is_signed_int: true,
        is_non_interleaved: false,
        is_big_endian: false,
        channels: 2,
        bits_per_channel: 16,
    };
    let mut out_i16 = Vec::new();
    extract_stereo_i16_from_buffers(&[&raw_i16], spec_i16, &mut out_i16);
    assert_eq!(out_i16, vec![100, -200, 300, -400]);

    // Mono interleaved Float32 upmixes cleanly to stereo.
    let mono_f32: [f32; 2] = [0.5, -0.5];
    let mut raw_f32 = Vec::new();
    for s in mono_f32 {
        raw_f32.extend_from_slice(&s.to_ne_bytes());
    }
    let spec_mono = PcmFormatSpec {
        sample_rate: DEFAULT_SAMPLE_RATE,
        is_float: true,
        is_signed_int: false,
        is_non_interleaved: false,
        is_big_endian: false,
        channels: 1,
        bits_per_channel: 32,
    };
    let mut out_mono = Vec::new();
    extract_stereo_i16_from_buffers(&[&raw_f32], spec_mono, &mut out_mono);
    assert_eq!(out_mono.len(), 4);
    assert_eq!(out_mono[0], out_mono[1]);
    assert_eq!(out_mono[2], out_mono[3]);
    assert!((out_mono[0] - 16_384).abs() <= 1);
    assert!((out_mono[2] + 16_384).abs() <= 1);
}

#[test]
fn chunker_emits_20ms_frames_and_drops_oldest_over_cap() {
    let mut chunker = AudioChunker::new(DEFAULT_SAMPLE_RATE, DEFAULT_CHANNELS);
    // 推送 10 帧数据（超出 8 帧上限），前 2 帧应被丢弃，保留最后 8 帧。
    for frame_idx in 0..10i16 {
        let chunk = vec![frame_idx + 1; STEREO_CHUNK_SAMPLES_48K];
        chunker.push_samples(&chunk);
    }

    let mut received = Vec::new();
    while let Some(f) = chunker.pop_frame() {
        received.push(f);
    }
    assert_eq!(received.len(), MAX_QUEUED_FRAMES);
    // 第 0、1 帧被挤出，最早剩下的应该是 frame_idx == 2（采样值 3，时间戳 40_000µs）。
    assert_eq!(received[0].samples.len(), STEREO_CHUNK_SAMPLES_48K);
    assert_eq!(received[0].samples[0], 3);
    assert_eq!(received[0].timestamp_us, 40_000);
    assert_eq!(received[7].samples[0], 10);
    assert_eq!(received[7].timestamp_us, 180_000);
}

#[test]
fn audio_buffer_list_multi_buffer_offset_extraction_with_two_buffers() {
    let mut left_data = [0x11u8, 0x22, 0x33, 0x44];
    let mut right_data = [0x55u8, 0x66, 0x77, 0x88];

    let mut probe_abl = raw::AudioBufferList {
        m_number_buffers: 2,
        m_buffers: [raw::AudioBuffer {
            m_number_channels: 1,
            m_data_byte_size: 4,
            m_data: left_data.as_mut_ptr().cast::<c_void>(),
        }],
    };
    let base_addr = ptr::addr_of!(probe_abl) as usize;
    let buffers_offset = (ptr::addr_of!(probe_abl.m_buffers) as usize) - base_addr;
    let total_bytes = buffers_offset + 2 * std::mem::size_of::<raw::AudioBuffer>();
    let word_size = std::mem::size_of::<usize>();
    let mut storage = vec![0usize; total_bytes.div_ceil(word_size)];

    // SAFETY: `storage` 满足 `AudioBufferList` 与后续 2 个 `AudioBuffer` 的对齐与长度要求，
    // 仅在本测试内按字节偏移写入两个合法条目。
    unsafe {
        let base = storage.as_mut_ptr().cast::<u8>();
        ptr::write(base.cast::<u32>(), 2u32);
        let bufs = base.add(buffers_offset).cast::<raw::AudioBuffer>();
        ptr::write(
            bufs,
            raw::AudioBuffer {
                m_number_channels: 1,
                m_data_byte_size: left_data.len() as u32,
                m_data: left_data.as_mut_ptr().cast::<c_void>(),
            },
        );
        ptr::write(
            bufs.add(1),
            raw::AudioBuffer {
                m_number_channels: 1,
                m_data_byte_size: right_data.len() as u32,
                m_data: right_data.as_mut_ptr().cast::<c_void>(),
            },
        );
    }
    probe_abl.m_number_buffers = 0; // silence unused mut warning if any
    let _ = probe_abl;

    // SAFETY: `storage` 已按 C `AudioBufferList` 布局完整写入 2 个 `AudioBuffer`。
    let extracted =
        unsafe { audio_buffers_from_storage(&storage) }.expect("num_buffers=2 must succeed");
    assert_eq!(extracted.len(), 2);
    assert_eq!(extracted[0].m_number_channels, 1);
    assert_eq!(extracted[0].m_data_byte_size, 4);
    assert_eq!(extracted[0].m_data, left_data.as_mut_ptr().cast::<c_void>());
    assert_eq!(extracted[1].m_number_channels, 1);
    assert_eq!(extracted[1].m_data_byte_size, 4);
    assert_eq!(
        extracted[1].m_data,
        right_data.as_mut_ptr().cast::<c_void>()
    );

    // Out-of-bounds `m_number_buffers` must return None safely.
    // SAFETY: `storage` 头部足够容纳 `u32` 写入，此处故意写入越界计数验证边界检查。
    unsafe {
        ptr::write(storage.as_mut_ptr().cast::<u32>(), 3u32);
    }
    // SAFETY: 头部已初始化为越界计数，helper 须拒绝越界访问并返回 None。
    assert!(unsafe { audio_buffers_from_storage(&storage) }.is_none());
}

#[test]
fn pcm_format_spec_and_chunker_propagate_44100hz_and_fallback_invalid_rates() {
    let make_asbd = |rate: f64| raw::AudioStreamBasicDescription {
        m_sample_rate: rate,
        m_format_id: K_AUDIO_FORMAT_LINEAR_PCM,
        m_format_flags: K_AUDIO_FORMAT_FLAG_IS_FLOAT | K_AUDIO_FORMAT_FLAG_IS_NON_INTERLEAVED,
        m_bytes_per_packet: 4,
        m_frames_per_packet: 1,
        m_bytes_per_frame: 4,
        m_channels_per_frame: 2,
        m_bits_per_channel: 32,
        m_reserved: 0,
    };

    let spec_44k = PcmFormatSpec::from_asbd(&make_asbd(44_100.0)).expect("valid 44.1 kHz ASBD");
    assert_eq!(spec_44k.sample_rate, 44_100);

    // Non-finite or out-of-range sample rates fall back to DEFAULT_SAMPLE_RATE.
    for bad_rate in [0.0, 4_000.0, 7_999.0, 192_001.0, f64::NAN, f64::INFINITY] {
        let spec = PcmFormatSpec::from_asbd(&make_asbd(bad_rate)).expect("fallback ASBD");
        assert_eq!(
            spec.sample_rate, DEFAULT_SAMPLE_RATE,
            "bad rate {bad_rate:?} must fall back to DEFAULT_SAMPLE_RATE"
        );
    }

    // Propagate 44.1 kHz into AudioChunker: 20ms stereo = 882 samples/ch = 1764 samples total.
    let mut chunker = AudioChunker::new(DEFAULT_SAMPLE_RATE, DEFAULT_CHANNELS);
    let samples_44k_20ms = (44_100 / 50) as usize * 2;
    assert_eq!(samples_44k_20ms, 882 * 2);

    // Push 2 full 20ms stereo frames + 100 trailing samples at 44.1 kHz.
    let input = vec![1234i16; samples_44k_20ms * 2 + 100];
    chunker.push_samples_with_rate(spec_44k.sample_rate, &input);

    let f0 = chunker.pop_frame().expect("first 44.1 kHz 20ms frame");
    let f1 = chunker.pop_frame().expect("second 44.1 kHz 20ms frame");
    assert!(chunker.pop_frame().is_none());

    assert_eq!(f0.sample_rate, 44_100);
    assert_eq!(f0.channels, 2);
    assert_eq!(f0.samples.len(), 882 * 2);
    assert_eq!(f0.timestamp_us, 0);

    assert_eq!(f1.sample_rate, 44_100);
    assert_eq!(f1.channels, 2);
    assert_eq!(f1.samples.len(), 882 * 2);
    assert_eq!(f1.timestamp_us, 20_000);
}

#[test]
fn capture_shared_condvar_wakes_on_emit_and_stop() {
    let shared = Arc::new(CaptureShared::new(DEFAULT_SAMPLE_RATE, DEFAULT_CHANNELS));
    let producer = Arc::clone(&shared);

    let handle = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(5));
        let samples = vec![42i16; STEREO_CHUNK_SAMPLES_48K];
        let mut guard = producer.chunker.lock().unwrap_or_else(|e| e.into_inner());
        let emitted = guard.push_samples(&samples);
        drop(guard);
        if emitted > 0 {
            producer.cond.notify_one();
        }
    });

    let frame = shared
        .recv_frame_timeout(Duration::from_millis(500))
        .expect("condvar must wake promptly on emitted frame");
    assert_eq!(frame.samples.len(), STEREO_CHUNK_SAMPLES_48K);
    assert_eq!(frame.samples[0], 42);
    handle.join().expect("producer thread must not panic");

    // Stop wakes waiter cleanly with None.
    let stopper = Arc::clone(&shared);
    let stop_handle = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(5));
        let mut guard = stopper.chunker.lock().unwrap_or_else(|e| e.into_inner());
        guard.mark_stopped();
        drop(guard);
        stopper.cond.notify_all();
    });
    assert!(shared
        .recv_frame_timeout(Duration::from_millis(500))
        .is_none());
    stop_handle.join().expect("stopper thread must not panic");
}

#[test]
fn chunker_stamps_monotonic_20ms_timestamps_under_1024_sample_bursts() {
    let mut chunker = AudioChunker::new(DEFAULT_SAMPLE_RATE, DEFAULT_CHANNELS);
    // CoreAudio/SCK 常见回调为每声道 1024 采样（21.33ms @ 48kHz，交错 2048 个 i16）。
    let burst = vec![7i16; 1024 * usize::from(DEFAULT_CHANNELS)];
    let mut timestamps = Vec::new();
    for _ in 0..16 {
        chunker.push_samples(&burst);
        while let Some(frame) = chunker.pop_frame() {
            assert_eq!(frame.samples.len(), STEREO_CHUNK_SAMPLES_48K);
            timestamps.push(frame.timestamp_us);
        }
    }
    assert_eq!(timestamps.len(), 17);
    for (idx, ts) in timestamps.iter().enumerate() {
        assert_eq!(*ts, (idx as u32) * 20_000);
    }
}

#[test]
fn capture_shared_is_stopped_transitions_after_mark_stopped() {
    let shared = CaptureShared::new(DEFAULT_SAMPLE_RATE, DEFAULT_CHANNELS);
    assert!(!shared.is_stopped());
    {
        let mut guard = shared.chunker.lock().unwrap_or_else(|e| e.into_inner());
        guard.mark_stopped();
    }
    assert!(shared.is_stopped());
}
