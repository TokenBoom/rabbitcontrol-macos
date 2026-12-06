use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use rc_audio::{AppAudioFilter, DEFAULT_CHANNELS, DEFAULT_SAMPLE_RATE};

use super::hal_helpers::{
    AudioStreamBasicDescription, K_AUDIO_FORMAT_FLAG_IS_FLOAT,
    K_AUDIO_FORMAT_FLAG_IS_NON_INTERLEAVED,
};
use super::process_tap::AtomicAsbdSnapshot;
use super::{
    bundle_id_matches, extract_stereo_f32_from_buffers, extract_stereo_f32_from_buffers_no_alloc,
    parse_macos_version_at_least, AllZeroFallbackSentinel, AppAudioPipeline, AppAudioShared,
    AsyncFallbackSlot, FallbackPoll, MacOsAppAudioCapture, RawPcmSpec, ALL_ZERO_FALLBACK_THRESHOLD,
    FRAMES_PER_20MS_48K, SILENCE_PEAK_THRESHOLD, SILENCE_STREAK_SKIP_AFTER,
};

#[test]
fn resampler_48k_passthrough_and_44100_to_48k_and_96k_to_48k() {
    // 1. 48 kHz 直通：正好 960 立体声帧 -> 1 帧 20ms (1920 i16)
    let mut pipe = AppAudioPipeline::new();
    let left = vec![0.5f32; FRAMES_PER_20MS_48K];
    let right = vec![-0.5f32; FRAMES_PER_20MS_48K];
    let produced = pipe.push_stereo_f32(&left, &right, 48_000.0);
    assert_eq!(produced, 1);
    let frame = pipe.pop_frame().expect("48k frame");
    assert_eq!(frame.sample_rate, DEFAULT_SAMPLE_RATE);
    assert_eq!(frame.channels, DEFAULT_CHANNELS);
    assert_eq!(frame.samples.len(), FRAMES_PER_20MS_48K * 2);
    assert!(frame.samples[0] > 16_000);
    assert!(frame.samples[1] < -16_000);

    // 2. 44.1 kHz -> 48 kHz 重采样：推入 100ms（4410 帧）应产出 ~5 帧 20ms @ 48kHz
    let mut pipe_44 = AppAudioPipeline::new();
    let n44 = 4_410usize;
    let l44: Vec<f32> = (0..n44).map(|i| ((i as f32) * 0.05).sin() * 0.4).collect();
    let r44: Vec<f32> = (0..n44).map(|i| ((i as f32) * 0.05).cos() * 0.4).collect();
    let produced_44 = pipe_44.push_stereo_f32(&l44, &r44, 44_100.0);
    assert!(
        (4..=5).contains(&produced_44),
        "expected 4..=5 frames for 100ms @ 44.1kHz, got {produced_44}"
    );
    while let Some(f) = pipe_44.pop_frame() {
        assert_eq!(f.sample_rate, 48_000);
        assert_eq!(f.channels, 2);
        assert_eq!(f.samples.len(), FRAMES_PER_20MS_48K * 2);
    }

    // 3. 96 kHz -> 48 kHz 降采样：推入 1920 帧 (20ms) 应产出 1 帧 20ms @ 48kHz
    let mut pipe_96 = AppAudioPipeline::new();
    let l96 = vec![0.25f32; FRAMES_PER_20MS_48K * 2];
    let r96 = vec![0.25f32; FRAMES_PER_20MS_48K * 2];
    let produced_96 = pipe_96.push_stereo_f32(&l96, &r96, 96_000.0);
    assert_eq!(produced_96, 1);
}

#[test]
fn digital_silence_gate_skips_after_8_consecutive_silent_frames() {
    let mut pipe = AppAudioPipeline::new();
    let silent = vec![SILENCE_PEAK_THRESHOLD * 0.5; FRAMES_PER_20MS_48K];

    // 前 8 帧静音保留（<= 8 帧不跳过）
    for _ in 0..SILENCE_STREAK_SKIP_AFTER {
        assert_eq!(pipe.push_stereo_f32(&silent, &silent, 48_000.0), 1);
        assert!(pipe.pop_frame().is_some());
    }
    assert_eq!(pipe.skipped_silent_frames(), 0);

    // 第 9、10、11 帧静音必须跳过编码
    for _ in 0..3 {
        assert_eq!(pipe.push_stereo_f32(&silent, &silent, 48_000.0), 0);
        assert!(pipe.pop_frame().is_none());
    }
    assert_eq!(pipe.skipped_silent_frames(), 3);

    // 一旦有声音恢复，立即输出且时间戳保持单调（跳过 3 帧后的 PTS = (8 + 3) * 20_000 us = 220_000 us）
    let loud = vec![0.3f32; FRAMES_PER_20MS_48K];
    assert_eq!(pipe.push_stereo_f32(&loud, &loud, 48_000.0), 1);
    let resumed = pipe.pop_frame().expect("resumed loud frame");
    assert_eq!(resumed.timestamp_us, 11 * 20_000);
}

#[test]
fn all_zero_fallback_sentinel_trips_only_on_1500ms_active_zeros() {
    let mut sentinel = AllZeroFallbackSentinel::new();

    // 目标 App 未在活跃输出（静默等待期）：即使持续 3 秒全零也绝不误触发回退
    for _ in 0..150 {
        assert!(!sentinel.observe(0.0, Duration::from_millis(20), false));
    }
    assert!(!sentinel.is_tripped());

    // 活跃输出期：1.48s 全零尚未达阈值
    for _ in 0..74 {
        assert!(!sentinel.observe(0.0, Duration::from_millis(20), true));
    }
    assert!(!sentinel.is_tripped());

    // 达到 1.50s 首次触发一次回退
    assert!(sentinel.observe(0.0, Duration::from_millis(20), true));
    assert!(sentinel.is_tripped());
    assert_eq!(ALL_ZERO_FALLBACK_THRESHOLD, Duration::from_millis(1_500));
    // 触发后不再重复返回 true
    assert!(!sentinel.observe(0.0, Duration::from_millis(100), true));
}

#[test]
fn all_zero_fallback_sentinel_never_trips_after_seen_nonzero() {
    let mut sentinel = AllZeroFallbackSentinel::new();

    // 活跃期未满阈值时收到非零音频，说明 Process Tap 已有权限并正常工作
    for _ in 0..40 {
        assert!(!sentinel.observe(0.0, Duration::from_millis(20), true));
    }
    assert!(!sentinel.observe(0.02, Duration::from_millis(20), true));
    assert!(sentinel.seen_nonzero());

    // 此后即便目标应用暂停播放且保持 CoreAudio 输出活跃持续 5 秒全零，也绝不误触发回退
    for _ in 0..250 {
        assert!(!sentinel.observe(0.0, Duration::from_millis(20), true));
    }
    assert!(!sentinel.is_tripped());
}

#[test]
fn atomic_asbd_snapshot_lock_free_read_write() {
    let initial = AudioStreamBasicDescription::default();
    let snap = AtomicAsbdSnapshot::new(initial);
    let spec0 = snap.try_load_spec().expect("initial spec");
    assert!((spec0.sample_rate - 48_000.0).abs() < 1e-6);
    assert_eq!(spec0.channels, 2);
    assert!(spec0.is_float);

    let updated = AudioStreamBasicDescription {
        m_sample_rate: 44_100.0,
        m_format_flags: K_AUDIO_FORMAT_FLAG_IS_FLOAT | K_AUDIO_FORMAT_FLAG_IS_NON_INTERLEAVED,
        m_channels_per_frame: 2,
        m_bits_per_channel: 32,
        ..AudioStreamBasicDescription::default()
    };
    snap.store(updated);
    let spec1 = snap.try_load_spec().expect("updated spec");
    assert!((spec1.sample_rate - 44_100.0).abs() < 1e-6);
    assert!(spec1.is_non_interleaved);
}

#[test]
fn rt_ingest_never_blocks_when_contended_and_drains_cleanly() {
    let shared = AppAudioShared::new();
    let left = vec![0.4f32; FRAMES_PER_20MS_48K];
    let right = vec![-0.4f32; FRAMES_PER_20MS_48K];

    // 模拟消费线程持锁期间，RT IOProc 调用必须立即非阻塞返回 false（丢块绝不阻塞）
    {
        let _ring_guard = shared.rt_ring.lock().unwrap();
        let start = Instant::now();
        let ok = shared.try_ingest_stereo_f32_rt(&left, &right, 48_000.0, true);
        assert!(!ok);
        assert!(start.elapsed() < Duration::from_millis(50));
    }

    // 锁释放后，RT 推入并由消费线程 drain，可正常弹出 48kHz 20ms PCM 帧
    assert!(shared.try_ingest_stereo_f32_rt(&left, &right, 48_000.0, true));
    assert!(!shared.fallback_requested.load(Ordering::Acquire));
    shared.drain_rt_ring_to_pipeline();
    let frame = shared
        .pipeline
        .lock()
        .unwrap()
        .pop_frame()
        .expect("drained frame");
    assert_eq!(frame.sample_rate, DEFAULT_SAMPLE_RATE);
    assert_eq!(frame.samples.len(), FRAMES_PER_20MS_48K * 2);
}

#[test]
fn extract_stereo_f32_no_alloc_respects_preallocated_capacity() {
    let mut left = Vec::with_capacity(4);
    let mut right = Vec::with_capacity(4);
    let orig_l_cap = left.capacity();
    let orig_r_cap = right.capacity();

    let src: Vec<u8> = [0.1f32, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8]
        .iter()
        .flat_map(|v| v.to_ne_bytes())
        .collect();
    let spec = RawPcmSpec {
        sample_rate: 48_000.0,
        is_float: true,
        is_signed_int: false,
        is_non_interleaved: true,
        is_big_endian: false,
        channels: 2,
        bits_per_channel: 32,
    };
    extract_stereo_f32_from_buffers_no_alloc(&[&src, &src], spec, &mut left, &mut right);
    assert_eq!(left.len(), 4);
    assert_eq!(right.len(), 4);
    assert_eq!(left.capacity(), orig_l_cap);
    assert_eq!(right.capacity(), orig_r_cap);
}

#[test]
fn async_fallback_slot_does_not_block_poll_while_worker_runs() {
    let mut slot = AsyncFallbackSlot::spawn("test-audio-fallback", || {
        std::thread::sleep(Duration::from_millis(120));
        Ok(42usize)
    })
    .expect("spawn slot");

    let poll_start = Instant::now();
    assert!(matches!(slot.try_poll(), FallbackPoll::Pending));
    assert!(
        poll_start.elapsed() < Duration::from_millis(30),
        "try_poll must never block caller thread"
    );

    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match slot.try_poll() {
            FallbackPoll::Pending => {
                assert!(Instant::now() < deadline, "fallback worker timed out");
                std::thread::sleep(Duration::from_millis(10));
            }
            FallbackPoll::Ready(val) => {
                assert_eq!(val, 42);
                break;
            }
            FallbackPoll::Failed(err) => panic!("unexpected fallback failure: {err}"),
        }
    }
    slot.join_on_stop();
}

#[test]
fn resampler_guards_non_finite_sample_rates_without_poisoning_phase() {
    let mut pipe = AppAudioPipeline::new();
    let chunk = vec![0.25f32; FRAMES_PER_20MS_48K];

    // 传入 NaN / +Inf / -Inf 不得使 resample_phase 永久中毒
    for bad_sr in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let produced = pipe.push_stereo_f32(&chunk, &chunk, bad_sr);
        assert_eq!(produced, 1);
        assert!(pipe.pop_frame().is_some());
    }

    // 随后切回 44.1 kHz 重采样仍必须正常产出帧
    let l44 = vec![0.3f32; 4_410];
    let r44 = vec![-0.3f32; 4_410];
    let produced_44 = pipe.push_stereo_f32(&l44, &r44, 44_100.0);
    assert!(
        (4..=5).contains(&produced_44),
        "expected 4..=5 frames after non-finite sample rates, got {produced_44}"
    );
}

#[test]
fn bundle_id_matching_handles_exact_prefix_and_wechat_helpers() {
    let targets = vec![
        "com.tencent.xinWeChat".to_string(),
        "com.google.Chrome".to_string(),
    ];
    assert!(bundle_id_matches("com.tencent.xinWeChat", &targets));
    assert!(bundle_id_matches("com.tencent.xinWeChat.helper", &targets));
    assert!(bundle_id_matches("com.tencent.WeChatAppEx", &targets));
    assert!(bundle_id_matches("com.tencent.weixin.player", &targets));
    assert!(bundle_id_matches(
        "com.google.Chrome.helper.renderer",
        &targets
    ));

    // 不得误匹配无点号分隔的前缀碰撞
    assert!(!bundle_id_matches("com.google.ChromeCanary", &targets));
    assert!(!bundle_id_matches("com.apple.Safari", &targets));
    assert!(!bundle_id_matches("", &targets));
}

#[test]
fn macos_version_parser_checks_14_2_threshold() {
    assert!(!parse_macos_version_at_least("13.6.5", 14, 2));
    assert!(!parse_macos_version_at_least("14.1.2", 14, 2));
    assert!(parse_macos_version_at_least("14.2", 14, 2));
    assert!(parse_macos_version_at_least("14.2.1", 14, 2));
    assert!(parse_macos_version_at_least("15.3.1", 14, 2));
    assert!(parse_macos_version_at_least("26.0", 14, 2));
    assert!(!parse_macos_version_at_least("invalid", 14, 2));
}

#[test]
fn extract_stereo_f32_supports_non_interleaved_and_interleaved_formats() {
    let mut left = Vec::new();
    let mut right = Vec::new();

    // 非交错 Float32
    let l_bytes: Vec<u8> = [0.25f32, -0.5f32]
        .iter()
        .flat_map(|v| v.to_ne_bytes())
        .collect();
    let r_bytes: Vec<u8> = [0.75f32, -0.25f32]
        .iter()
        .flat_map(|v| v.to_ne_bytes())
        .collect();
    let spec_f32_ni = RawPcmSpec {
        sample_rate: 48_000.0,
        is_float: true,
        is_signed_int: false,
        is_non_interleaved: true,
        is_big_endian: false,
        channels: 2,
        bits_per_channel: 32,
    };
    extract_stereo_f32_from_buffers(&[&l_bytes, &r_bytes], spec_f32_ni, &mut left, &mut right);
    assert_eq!(left, vec![0.25, -0.5]);
    assert_eq!(right, vec![0.75, -0.25]);

    // 交错 Int16
    let i16_bytes: Vec<u8> = [16_384i16, -16_384i16]
        .iter()
        .flat_map(|v| v.to_ne_bytes())
        .collect();
    let spec_i16 = RawPcmSpec {
        sample_rate: 48_000.0,
        is_float: false,
        is_signed_int: true,
        is_non_interleaved: false,
        is_big_endian: false,
        channels: 2,
        bits_per_channel: 16,
    };
    extract_stereo_f32_from_buffers(&[&i16_bytes], spec_i16, &mut left, &mut right);
    assert_eq!(left.len(), 1);
    assert!((left[0] - 0.5).abs() < 1e-4);
    assert!((right[0] + 0.5).abs() < 1e-4);
}

#[test]
fn empty_app_audio_filter_is_rejected() {
    let empty = AppAudioFilter::default();
    let res = MacOsAppAudioCapture::new(&empty);
    assert!(res.is_err());
}

#[test]
fn empty_drain_skips_rt_ring_lock_and_nonzero_marks_sentinel_flag() {
    let shared = AppAudioShared::new();
    assert_eq!(shared.rt_ring_buffered_frames.load(Ordering::Acquire), 0);
    assert_eq!(shared.pipeline_queued_frames.load(Ordering::Acquire), 0);
    assert!(!shared.sentinel_seen_nonzero());

    // Holding rt_ring lock while rt_ring_buffered_frames == 0:
    // drain_rt_ring_to_pipeline MUST NOT touch rt_ring lock (otherwise this would deadlock).
    {
        let _ring_guard = shared.rt_ring.lock().unwrap();
        shared.drain_rt_ring_to_pipeline();
    }

    // Push nonzero RT frame -> rt_ring_buffered_frames > 0 and sentinel_seen_nonzero == true.
    let left = vec![0.25f32; FRAMES_PER_20MS_48K];
    let right = vec![-0.25f32; FRAMES_PER_20MS_48K];
    assert!(shared.try_ingest_stereo_f32_rt(&left, &right, 48_000.0, true));
    assert_eq!(
        shared.rt_ring_buffered_frames.load(Ordering::Acquire),
        FRAMES_PER_20MS_48K
    );
    assert!(
        shared.sentinel_seen_nonzero(),
        "nonzero RT frame must set sentinel_seen_nonzero to disable 100ms output polling"
    );

    // Drain updates both atomic counters accurately.
    shared.drain_rt_ring_to_pipeline();
    assert_eq!(shared.rt_ring_buffered_frames.load(Ordering::Acquire), 0);
    assert_eq!(shared.pipeline_queued_frames.load(Ordering::Acquire), 1);
}

#[test]
fn sysctl_build_parent_pid_map_contains_current_process() {
    let map = super::hal_helpers::build_parent_pid_map();
    let my_pid = std::process::id() as i32;
    let ppid = map
        .get(&my_pid)
        .copied()
        .expect("KERN_PROC_ALL sysctl map must contain current process PID");
    assert!(ppid >= 1, "expected valid parent PID >= 1, got {ppid}");
    assert!(
        map.len() > 1,
        "expected process table map to contain multiple processes"
    );
}
