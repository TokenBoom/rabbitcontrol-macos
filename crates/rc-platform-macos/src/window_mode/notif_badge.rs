//! macOS 系统通知横幅与 Dock 未读红点角标监听（独立低优先级后台线程）。
//!
//! 借鉴自 MIT 协议项目 OpenUU（`Copyright (c) 2026 onekb`，`NotificationBadgeMonitor.swift`）：
//! - 每次轮询前置校验 `AXIsProcessTrusted()`（未授权静默跳过、不弹窗）；
//! - 每 **2s** 轮询 `com.apple.dock` `"AXStatusLabel"`（含免打扰 DND 期间角标增长兜底推送）；
//! - 每 **1.2s** 轮询 `com.apple.notificationcenterui` 通知横幅 AX 窗口 DFS（`max_depth = 9`，
//!   过滤 `subrole == "AXNotificationCenter"` 与 `height > 500` 侧边栏，正则清洗动态时间戳，
//!   首扫建基线边沿去重、持续展示自动续期、离屏 30s 过期）。

#![deny(unsafe_code)]
#![deny(missing_docs)]

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use rc_client_core::window_platform::{WindowBadgePayload, WindowNotificationPayload};
use regex::Regex;

#[path = "notif_badge_monitor.rs"]
mod monitor;

pub use monitor::{
    insert_bounded_url_bundle_cache, MacosNotificationBadgeMonitor, MAX_URL_BUNDLE_CACHE_ENTRIES,
};

/// Dock 角标轮询间隔（2s）。
pub const DOCK_BADGE_POLL_INTERVAL: Duration = Duration::from_secs(2);

/// NotificationCenter 横幅轮询间隔（1.2s）。
pub const NOTIF_BANNER_POLL_INTERVAL: Duration = Duration::from_millis(1200);

/// AX 横幅文本 DFS 最大深度。
pub const MAX_BANNER_DFS_DEPTH: usize = 9;

/// 过滤整屏通知中心侧边栏的高度上限（点）。
pub const MAX_BANNER_WINDOW_HEIGHT: f64 = 500.0;

/// 离屏后横幅指纹过期时长（30s）。
pub const BANNER_FINGERPRINT_EXPIRY: Duration = Duration::from_secs(30);

/// DND 角标增长兜底抑制窗口（若最近 2.5s 内刚捕获同应用真实横幅则不重复兜底）。
pub const DND_FALLBACK_SUPPRESS_WINDOW: Duration = Duration::from_millis(2500);

/// 单条从 NotificationCenter AX 窗口提取的原始横幅数据（纯 Rust 可单测）。
#[derive(Debug, Clone, PartialEq)]
pub struct RawBannerWindow {
    /// 窗口 `kAXSubrole`。
    pub subrole: String,
    /// 窗口逻辑高度（点）。
    pub height: f64,
    /// 窗口 `kAXDescription`。
    pub description: String,
    /// DFS 采集到的 `AXStaticText` 文本列表。
    pub texts: Vec<String>,
}

/// 正则判定动态相对/时钟时间戳文案（清洗后可避免跳动的 `"1分钟前"` 反复触发通知）。
#[must_use]
pub fn is_timestamp_text(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower == "now"
        || lower == "yesterday"
        || trimmed == "现在"
        || trimmed == "刚刚"
        || trimmed == "昨天"
    {
        return true;
    }

    static RE_ZH_REL: OnceLock<Regex> = OnceLock::new();
    static RE_EN_REL: OnceLock<Regex> = OnceLock::new();
    static RE_CLOCK: OnceLock<Regex> = OnceLock::new();

    let re_zh = RE_ZH_REL
        .get_or_init(|| Regex::new(r"^\d+\s*(秒|分钟|小时|天|周|个月)前$").expect("valid regex"));
    if re_zh.is_match(trimmed) {
        return true;
    }

    let re_en = RE_EN_REL.get_or_init(|| {
        Regex::new(r"^\d+\s*(s|sec|secs|m|min|mins|h|hr|hrs|d|w)(\s+ago)?$").expect("valid regex")
    });
    if re_en.is_match(&lower) {
        return true;
    }

    let re_clock = RE_CLOCK.get_or_init(|| {
        Regex::new(r"^(上午|下午|凌晨|中午|晚上)?\s*\d{1,2}:\d{2}(\s*(am|pm))?$")
            .expect("valid regex")
    });
    re_clock.is_match(&lower)
}

/// 从角标文本中提取数字未读计数（如 `"12"` / `"99+"` -> `Some(12)` / `Some(99)`）。
#[must_use]
pub fn parse_badge_count(label: &str) -> Option<u32> {
    let digits: String = label.chars().filter(char::is_ascii_digit).collect();
    if digits.is_empty() {
        None
    } else {
        digits.parse::<u32>().ok()
    }
}

/// 判断未读角标是否发生增长（供宿主开启免打扰时的兜底通知触发）。
#[must_use]
pub fn badge_increased(old_badge: &str, new_badge: &str) -> bool {
    if new_badge.trim().is_empty() {
        return false;
    }
    if old_badge.trim().is_empty() {
        return true;
    }
    let old_num = parse_badge_count(old_badge).unwrap_or(0);
    let new_num = parse_badge_count(new_badge).unwrap_or(0);
    new_num > old_num
}

/// 清洗时间戳并解析通知横幅的 `(title, subtitle, body)`。
#[must_use]
pub fn parse_banner_fields(
    app_name: &str,
    texts: &[String],
    fallback_desc: &str,
) -> (String, String, String) {
    let filtered: Vec<&str> = texts
        .iter()
        .map(String::as_str)
        .filter(|t| !is_timestamp_text(t))
        .collect();

    if filtered.len() >= 3 {
        if filtered[0].eq_ignore_ascii_case(app_name) {
            return (
                filtered[1].to_string(),
                String::new(),
                filtered[2..].join(" "),
            );
        }
        return (
            filtered[0].to_string(),
            filtered[1].to_string(),
            filtered[2..].join(" "),
        );
    }
    if filtered.len() == 2 {
        return (
            filtered[0].to_string(),
            String::new(),
            filtered[1].to_string(),
        );
    }
    if filtered.len() == 1 {
        return (app_name.to_string(), String::new(), filtered[0].to_string());
    }
    (
        app_name.to_string(),
        String::new(),
        fallback_desc.trim().to_string(),
    )
}

fn deduplicate_ordered(items: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in items {
        let trimmed = item.trim();
        if !trimmed.is_empty() && trimmed.chars().count() <= 400 && seen.insert(trimmed.to_string())
        {
            out.push(trimmed.to_string());
        }
    }
    out
}

/// 纯 Rust 通知横幅边沿去重与 Dock 角标 DND 兜底状态机（无 OS 依赖、100% 确定性可测）。
#[derive(Debug, Default)]
pub struct NotifBadgeStateMachine {
    watched_apps: HashMap<String, Vec<String>>,
    last_badge_by_bundle: HashMap<String, String>,
    last_banner_time_by_bundle: HashMap<String, Instant>,
    recent_banner_fingerprints: HashMap<String, Instant>,
    active_banner_fingerprints: HashSet<String>,
    has_completed_initial_banner_scan: bool,
}

impl NotifBadgeStateMachine {
    /// 创建空状态机。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 返回当前监听的应用别名表（只读）。
    #[must_use]
    pub fn watched_apps(&self) -> &HashMap<String, Vec<String>> {
        &self.watched_apps
    }

    /// 更新当前监听的共享应用集合及其可读别名。
    pub fn set_watched_apps(&mut self, watched: HashMap<String, Vec<String>>) {
        self.watched_apps = watched;
        self.last_badge_by_bundle
            .retain(|bid, _| self.watched_apps.contains_key(bid));
        self.last_banner_time_by_bundle
            .retain(|bid, _| self.watched_apps.contains_key(bid));
    }

    /// 重置状态（停止/重启时调用）。
    pub fn reset(&mut self) {
        self.last_badge_by_bundle.clear();
        self.last_banner_time_by_bundle.clear();
        self.recent_banner_fingerprints.clear();
        self.active_banner_fingerprints.clear();
        self.has_completed_initial_banner_scan = false;
    }

    /// 处理一轮 Dock 角标观测，产出角标更新及可选 DND 兜底通知。
    pub fn process_dock_badges(
        &mut self,
        observed_badges: &HashMap<String, String>,
        now: Instant,
        timestamp_ms: u64,
    ) -> (Vec<WindowBadgePayload>, Vec<WindowNotificationPayload>) {
        let mut badge_events = Vec::new();
        let mut fallback_notifs = Vec::new();

        let mut bundle_ids: Vec<&String> = self.watched_apps.keys().collect();
        bundle_ids.sort();

        for bid in bundle_ids {
            let aliases = &self.watched_apps[bid];
            let new_badge = observed_badges
                .get(bid)
                .map(|s| s.trim().to_string())
                .unwrap_or_default();
            let old_opt = self.last_badge_by_bundle.get(bid).cloned();
            if old_opt.as_deref() == Some(new_badge.as_str()) {
                continue;
            }
            self.last_badge_by_bundle
                .insert(bid.clone(), new_badge.clone());
            badge_events.push(WindowBadgePayload {
                app_id: bid.clone(),
                badge_label: if new_badge.is_empty() {
                    None
                } else {
                    Some(new_badge.clone())
                },
                count: parse_badge_count(&new_badge),
            });

            if let Some(old) = old_opt {
                if badge_increased(&old, &new_badge) {
                    let suppressed_by_recent_banner =
                        self.last_banner_time_by_bundle.get(bid).is_some_and(|&ts| {
                            now.saturating_duration_since(ts) <= DND_FALLBACK_SUPPRESS_WINDOW
                        });
                    if !suppressed_by_recent_banner {
                        let app_name = aliases.first().cloned().unwrap_or_else(|| bid.clone());
                        let body = format!("收到新消息（未读 {new_badge}）");
                        let fingerprint = format!("{bid}|dnd_badge|{new_badge}|{timestamp_ms}");
                        fallback_notifs.push(WindowNotificationPayload {
                            app_id: bid.clone(),
                            window_id: None,
                            title: app_name,
                            subtitle: None,
                            body,
                            fingerprint,
                            timestamp_ms,
                        });
                    }
                }
            }
        }

        (badge_events, fallback_notifs)
    }

    /// 处理一轮 NotificationCenter 横幅观测（首扫建基线、在屏续期、离屏 30s 过期）。
    pub fn process_banners(
        &mut self,
        banners: &[RawBannerWindow],
        now: Instant,
        timestamp_ms: u64,
    ) -> Vec<WindowNotificationPayload> {
        let is_initial_scan = !self.has_completed_initial_banner_scan;
        self.has_completed_initial_banner_scan = true;

        let mut currently_visible = HashSet::new();
        let mut emitted = Vec::new();

        for win in banners {
            if win.subrole == "AXNotificationCenter" || win.height > MAX_BANNER_WINDOW_HEIGHT {
                continue;
            }
            let mut combined = String::new();
            combined.push_str(&win.description);
            combined.push(' ');
            combined.push_str(&win.subrole);
            for t in &win.texts {
                combined.push(' ');
                combined.push_str(t);
            }
            let Some((bundle_id, app_name)) = self.match_watched_app(&combined) else {
                continue;
            };

            let cleaned_texts = deduplicate_ordered(&win.texts);
            if cleaned_texts.is_empty() && win.description.trim().is_empty() {
                continue;
            }

            let (title, subtitle, body) =
                parse_banner_fields(&app_name, &cleaned_texts, &win.description);
            if title.is_empty() && body.is_empty() {
                continue;
            }

            let fingerprint = format!("{bundle_id}|{title}|{subtitle}|{body}");
            currently_visible.insert(fingerprint.clone());

            let is_recent = self
                .recent_banner_fingerprints
                .get(&fingerprint)
                .is_some_and(|&ts| now.saturating_duration_since(ts) < BANNER_FINGERPRINT_EXPIRY);
            if is_initial_scan
                || self.active_banner_fingerprints.contains(&fingerprint)
                || is_recent
            {
                self.recent_banner_fingerprints.insert(fingerprint, now);
                continue;
            }

            self.recent_banner_fingerprints
                .insert(fingerprint.clone(), now);
            self.last_banner_time_by_bundle
                .insert(bundle_id.clone(), now);
            emitted.push(WindowNotificationPayload {
                app_id: bundle_id,
                window_id: None,
                title,
                subtitle: if subtitle.is_empty() {
                    None
                } else {
                    Some(subtitle)
                },
                body,
                fingerprint,
                timestamp_ms,
            });
        }

        self.active_banner_fingerprints = currently_visible.clone();
        self.recent_banner_fingerprints.retain(|key, ts| {
            currently_visible.contains(key)
                || now.saturating_duration_since(*ts) < BANNER_FINGERPRINT_EXPIRY
        });

        emitted
    }

    fn match_watched_app(&self, combined: &str) -> Option<(String, String)> {
        let combined_lower = combined.to_ascii_lowercase();
        for (bid, aliases) in &self.watched_apps {
            for alias in aliases {
                if alias.is_empty() {
                    continue;
                }
                if combined.contains(alias.as_str())
                    || combined_lower.contains(&alias.to_ascii_lowercase())
                {
                    let display_name = aliases.first().cloned().unwrap_or_else(|| alias.clone());
                    return Some((bid.clone(), display_name));
                }
            }
        }
        None
    }
}
