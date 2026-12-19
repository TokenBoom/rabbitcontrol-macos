//! 进程级 VideoToolbox E6 自检缓存（全屏缓存与动态窗口配置档缓存严格隔离）。

use std::sync::{Mutex, OnceLock};

use rc_encode::EncoderConfig;

use crate::{ffi, speed_over_quality_for};

/// 进程级 E6 自检缓存键：按 `(codec, high_profile, llrc, speed_over_quality, width, height)`
/// 精确区分不同编码器规格与分辨率，消除同配置热重连时重复创建临时解码会话带来的 30–70ms 开销。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct E6CacheKey {
    pub(crate) codec: rc_encode::Codec,
    pub(crate) high_profile: bool,
    pub(crate) llrc: bool,
    pub(crate) speed_over_quality: bool,
    pub(crate) width: u32,
    pub(crate) height: u32,
}

const MAX_E6_CACHE_ENTRIES: usize = 64;

pub(crate) static E6_VERIFIED_KEYS: OnceLock<Mutex<Vec<E6CacheKey>>> = OnceLock::new();

/// 动态窗口 E6 自检配置档键：仅按 `(codec, high_profile, llrc, speed_over_quality)` 去重，
/// 不含动态宽高，避免拖拽缩放每 75ms 触发一次 30–70ms 解码自检，同时与全屏缓存
/// [`E6_VERIFIED_KEYS`] 严格隔离，绝不挤出全屏常用分辨率槽位（红队 M-P1-1）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct E6ProfileKey {
    pub(crate) codec: rc_encode::Codec,
    pub(crate) high_profile: bool,
    pub(crate) llrc: bool,
    pub(crate) speed_over_quality: bool,
}

const MAX_E6_WINDOW_PROFILE_ENTRIES: usize = 32;

pub(crate) static E6_VERIFIED_WINDOW_PROFILES: OnceLock<Mutex<Vec<E6ProfileKey>>> = OnceLock::new();

pub(crate) fn e6_cache_key(cfg: &EncoderConfig) -> E6CacheKey {
    let high_profile = cfg.codec == rc_encode::Codec::H264;
    E6CacheKey {
        codec: cfg.codec,
        high_profile,
        llrc: ffi::use_low_latency_rate_control(
            cfg.resolution.width,
            cfg.resolution.height,
            cfg.fps,
        ),
        speed_over_quality: speed_over_quality_for(cfg),
        width: cfg.resolution.width,
        height: cfg.resolution.height,
    }
}

pub(crate) fn e6_profile_key(cfg: &EncoderConfig) -> E6ProfileKey {
    let full = e6_cache_key(cfg);
    E6ProfileKey {
        codec: full.codec,
        high_profile: full.high_profile,
        llrc: full.llrc,
        speed_over_quality: full.speed_over_quality,
    }
}

pub(crate) fn e6_cache_contains(key: E6CacheKey) -> bool {
    let cache = E6_VERIFIED_KEYS.get_or_init(|| Mutex::new(Vec::new()));
    cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(&key)
}

pub(crate) fn e6_cache_insert(key: E6CacheKey) {
    let cache = E6_VERIFIED_KEYS.get_or_init(|| Mutex::new(Vec::new()));
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    if !guard.contains(&key) {
        if guard.len() >= MAX_E6_CACHE_ENTRIES {
            guard.remove(0);
        }
        guard.push(key);
    }
}

/// 查询动态窗口配置档 `(codec, high_profile, llrc, speed_over_quality)` 是否已通过 E6 自检。
///
/// 先查独立窗口配置档缓存，未命中再只读检查全屏 [`E6_VERIFIED_KEYS`] 是否已有同配置档验证记录；
/// 两把锁绝不同时持有，无死锁风险，且不修改全屏缓存。
pub(crate) fn e6_window_profile_verified(profile: E6ProfileKey) -> bool {
    let window_cache = E6_VERIFIED_WINDOW_PROFILES.get_or_init(|| Mutex::new(Vec::new()));
    if window_cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(&profile)
    {
        return true;
    }
    let fullscreen_cache = E6_VERIFIED_KEYS.get_or_init(|| Mutex::new(Vec::new()));
    fullscreen_cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .any(|k| {
            k.codec == profile.codec
                && k.high_profile == profile.high_profile
                && k.llrc == profile.llrc
                && k.speed_over_quality == profile.speed_over_quality
        })
}

/// 将已通过 E6 自检的动态窗口配置档写入独立缓存，**绝不写入**全局全屏 [`E6_VERIFIED_KEYS`]。
pub(crate) fn e6_window_profile_insert(profile: E6ProfileKey) {
    let cache = E6_VERIFIED_WINDOW_PROFILES.get_or_init(|| Mutex::new(Vec::new()));
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    if !guard.contains(&profile) {
        if guard.len() >= MAX_E6_WINDOW_PROFILE_ENTRIES {
            guard.remove(0);
        }
        guard.push(profile);
    }
}
