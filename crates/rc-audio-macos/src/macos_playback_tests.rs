use super::*;
use rc_audio::codec::{DEFAULT_CHANNELS, DEFAULT_SAMPLE_RATE, SAMPLES_PER_CHANNEL_20MS};

#[test]
fn rejects_invalid_player_parameters() {
    assert!(MacOsAudioPlayer::new(0, 2).is_err());
    assert!(MacOsAudioPlayer::new(4_000, 2).is_err());
    assert!(MacOsAudioPlayer::new(MIN_AUDIO_SAMPLE_RATE - 1, 2).is_err());
    assert!(MacOsAudioPlayer::new(MAX_AUDIO_SAMPLE_RATE + 1, 2).is_err());
    assert!(MacOsAudioPlayer::new(u32::MAX, 2).is_err());
    assert!(MacOsAudioPlayer::new(48_000, 0).is_err());
    assert!(MacOsAudioPlayer::new(48_000, 3).is_err());
}

#[test]
fn audio_queue_player_push_silence_mute_and_clean_drop() {
    // 在无音频硬件的极简 CI 环境下，AudioQueueNewOutput / AudioQueueStart 可能返回错误；
    // 有音频输出设备的 macOS 主机上会完整验证建队、推送静音帧、静音切换、满池不阻塞与干净 Drop。
    let Ok(mut player) = MacOsAudioPlayer::new(DEFAULT_SAMPLE_RATE, DEFAULT_CHANNELS) else {
        return;
    };
    assert!(!player.is_muted());
    player.set_muted(true);
    assert!(player.is_muted());

    let silence = PcmFrame {
        sample_rate: DEFAULT_SAMPLE_RATE,
        channels: DEFAULT_CHANNELS,
        timestamp_us: 0,
        samples: vec![0i16; SAMPLES_PER_CHANNEL_20MS * usize::from(DEFAULT_CHANNELS)],
    };

    // 连续推送 6 帧（超过 4 缓冲池深度），验证满池丢弃不阻塞。
    for i in 0..6u32 {
        let mut f = silence.clone();
        f.timestamp_us = i * 20_000;
        if let Err(err) = player.push_frame(&f) {
            // 无物理/虚拟音频设备的无头环境在 AudioQueueStart 时可能报错，跳过硬件启动断言。
            if err.contains("AudioQueueStart") {
                return;
            }
            panic!("unexpected AudioQueue push_frame error: {err}");
        }
    }

    player.set_muted(false);
    assert!(!player.is_muted());
    player.stop();
    assert!(player.push_frame(&silence).is_err());
}

#[test]
fn playback_shared_lock_free_mask_tracks_free_and_disposed_slots() {
    let shared = PlaybackShared::new();
    let mut taken = Vec::new();
    while let Some(idx) = shared.pop_free_buffer() {
        taken.push(idx);
    }
    assert_eq!(taken, vec![0, 1, 2, 3]);
    assert!(shared.pop_free_buffer().is_none());

    // Return slot 2 via lock-free return path.
    shared.return_free_buffer(2);
    assert_eq!(shared.pop_free_buffer(), Some(2));
    assert!(shared.pop_free_buffer().is_none());

    // Once disposed, returns become no-ops.
    shared.disposed.store(true, Ordering::Release);
    shared.return_free_buffer(1);
    assert!(shared.pop_free_buffer().is_none());
}
