//! `rc-platform-macos::window_mode` 外置单测：四态拓扑状态机、纯 Rust 动态图标 BFS 去背与
//! `128×128` 归一化、通知横幅正则时间戳清洗/边沿去重/DND 兜底及平台钩子注册。

use std::collections::HashMap;
use std::io::Cursor;
use std::time::{Duration, Instant};

use rc_client_core::display_ctrl::{WindowKind, WindowTopologyState};
use rc_client_core::window_platform::{window_platform_hooks, WindowPlatformHooks};
use rc_platform_macos::window_mode::ax_lookup::AxRect;
use rc_platform_macos::window_mode::live_icon::{
    compute_visible_icon_square, match_dock_tile, strip_dock_backdrop_and_normalize_rgba,
    strip_dock_backdrop_to_png, DockTileInfo,
};
use rc_platform_macos::window_mode::notif_badge::{
    badge_increased, is_timestamp_text, parse_badge_count, parse_banner_fields,
    NotifBadgeStateMachine, RawBannerWindow, BANNER_FINGERPRINT_EXPIRY,
};
use rc_platform_macos::window_mode::topology::{
    compute_display_scale_factor, compute_display_scale_factor_2d, resolve_window_scale_factor,
    DisplayScaleEntry, ObservedWindow, PollCadenceScheduler, SckMissRetryTracker, TopologyEngine,
    MAX_SCK_MISS_RETRIES, NORMAL_POLL_INTERVAL,
};
use rc_platform_macos::{register_all, MacosWindowPlatformHooks};

fn make_observed(wid: u32, bundle: &str, layer: i32, frame: AxRect) -> ObservedWindow {
    ObservedWindow {
        window_id: wid,
        pid: 1000,
        raw_bundle_id: bundle.to_string(),
        canonical_bundle_id: bundle.to_string(),
        app_name: "微信".to_string(),
        title: if wid == 1 {
            "微信".to_string()
        } else {
            format!("Win {wid}")
        },
        frame,
        layer,
        z_rank: wid as i32,
        scale_factor: 200,
        resizable: layer == 0,
        is_standard_ax: layer == 0,
        is_sheet_ax: false,
        is_minimized: false,
        is_off_space: false,
        memory_usage: 65_536,
        is_focused_or_main: false,
    }
}

#[test]
fn poll_cadence_scheduler_750ms_and_three_stage_interaction_burst() {
    let mut sched = PollCadenceScheduler::new();
    let t0 = Instant::now();
    assert!(sched.should_poll(t0));
    assert!(!sched.should_poll(t0 + Duration::from_millis(300)));
    assert!(sched.should_poll(t0 + NORMAL_POLL_INTERVAL));

    let t1 = t0 + NORMAL_POLL_INTERVAL + Duration::from_millis(10);
    sched.on_user_interaction(t1);
    assert!(!sched.should_poll(t1 + Duration::from_millis(20)));
    assert!(sched.should_poll(t1 + Duration::from_millis(45)));
    assert!(!sched.should_poll(t1 + Duration::from_millis(100)));
    assert!(sched.should_poll(t1 + Duration::from_millis(140)));
    assert!(!sched.should_poll(t1 + Duration::from_millis(200)));
    assert!(sched.should_poll(t1 + Duration::from_millis(260)));
    assert!(!sched.should_poll(t1 + Duration::from_millis(400)));
}

#[test]
fn poll_cadence_scheduler_never_starves_under_continuous_mouse_move_and_drains_overshot_slots() {
    let mut sched = PollCadenceScheduler::new();
    let t0 = Instant::now();
    assert!(sched.should_poll(t0));

    // 模拟 60Hz+ 持续鼠标移动（每 15ms 触发一次 on_user_interaction）：
    // 第一个 45ms 补扫槽绝不可被持续推迟饿死！
    sched.on_user_interaction(t0);
    sched.on_user_interaction(t0 + Duration::from_millis(15));
    sched.on_user_interaction(t0 + Duration::from_millis(30));
    assert!(
        sched.should_poll(t0 + Duration::from_millis(45)),
        "持续 15ms 间隔交互不得饿死最早已排入的 45ms 补扫槽"
    );

    // 慢 XPC 一次跨过 45ms 与 140ms 两个槽位：rposition 必须一并排空，杜绝紧跟背靠背双扫
    let t2 = t0 + Duration::from_millis(500);
    sched.on_user_interaction(t2);
    assert!(sched.should_poll(t2 + Duration::from_millis(150)));
    assert!(
        !sched.should_poll(t2 + Duration::from_millis(155)),
        "跨过两槽后 rposition 应一次性排空，不得紧跟 5ms 双扫"
    );
    assert!(sched.should_poll(t2 + Duration::from_millis(260)));

    // schedule_sck_recheck 有序插入且去重
    let t3 = t2 + Duration::from_millis(500);
    sched.schedule_sck_recheck(t3, Duration::from_millis(80));
    sched.schedule_sck_recheck(t3, Duration::from_millis(85));
    assert!(!sched.should_poll(t3 + Duration::from_millis(60)));
    assert!(sched.should_poll(t3 + Duration::from_millis(80)));
    assert!(!sched.should_poll(t3 + Duration::from_millis(90)));

    // record_poll 必须排空已到期补扫槽，防止强制/脏标重扫后紧跟 0ms 双扫
    let t4 = t3 + Duration::from_millis(500);
    sched.on_user_interaction(t4);
    sched.record_poll(t4 + Duration::from_millis(100));
    assert!(
        !sched.should_poll(t4 + Duration::from_millis(100)),
        "record_poll 后已过期的 45ms 补扫槽必须被排空，不得立即 0ms 双扫"
    );
    assert!(sched.should_poll(t4 + Duration::from_millis(140)));
}

#[test]
fn sck_miss_retry_tracker_forces_refresh_and_caps_unshareable_window_at_three_retries() {
    use std::collections::HashSet;

    let mut tracker = SckMissRetryTracker::default();
    let expected: HashSet<u32> = [100, 200].into_iter().collect();
    let sc_stale: HashSet<u32> = [100].into_iter().collect();
    let sc_fresh: HashSet<u32> = [100, 200].into_iter().collect();

    // 1) 首扫 200（新右键菜单）缺失 -> 需要 force_refresh；强刷后出现 -> 立即放行 fast_sig 提交
    assert!(tracker.needs_force_refresh(&expected, &sc_stale));
    assert!(!tracker.reconcile_after_sck(&expected, &sc_fresh));

    // 2) 若 200 持续缺失（不可共享辅助窗），前 MAX_SCK_MISS_RETRIES(3) 次阻止 fast_sig 提交；
    //    第 4 次不再强刷也不再阻止提交（0 无限 XPC 风暴）
    for attempt in 0..MAX_SCK_MISS_RETRIES {
        assert!(
            tracker.needs_force_refresh(&expected, &sc_stale),
            "第 {} 次缺失应触发 force_refresh",
            attempt + 1
        );
        assert!(
            tracker.reconcile_after_sck(&expected, &sc_stale),
            "第 {} 次仍缺失应阻止提交 fast_sig",
            attempt + 1
        );
    }
    assert!(
        !tracker.needs_force_refresh(&expected, &sc_stale),
        "达上限后不得再无限 force_refresh"
    );
    assert!(
        !tracker.reconcile_after_sck(&expected, &sc_stale),
        "达上限后必须放行 fast_sig 提交避免风暴"
    );

    // 3) 容量溢出（257 个缺失窗口 > 256 上限）也必须在 MAX_SCK_MISS_RETRIES 后终止，绝不无限风暴
    let mut overflow_tracker = SckMissRetryTracker::default();
    let expected_257: HashSet<u32> = (1..=257).collect();
    let empty_sc: HashSet<u32> = HashSet::new();
    for _ in 0..MAX_SCK_MISS_RETRIES {
        assert!(overflow_tracker.needs_force_refresh(&expected_257, &empty_sc));
        assert!(overflow_tracker.reconcile_after_sck(&expected_257, &empty_sc));
    }
    assert!(
        !overflow_tracker.needs_force_refresh(&expected_257, &empty_sc),
        "超过 256 容量上限的未追踪窗口绝不可导致无限 force_refresh 风暴"
    );
    assert!(
        !overflow_tracker.reconcile_after_sck(&expected_257, &empty_sc),
        "超过 256 容量上限后必须停止阻塞 fast_sig 提交"
    );
}

#[test]
fn topology_engine_classifies_windows_overlay_preview_and_four_states() {
    let mut engine = TopologyEngine::new();
    let bundle = "com.tencent.xinWeChat";
    engine.set_tracked_apps(&[bundle.to_string()]);

    let main_w = make_observed(1, bundle, 0, AxRect::new(100.0, 100.0, 900.0, 700.0));
    let mut secondary_w = make_observed(2, bundle, 0, AxRect::new(200.0, 140.0, 500.0, 420.0));
    secondary_w.title = "图片查看器".to_string();
    let big_popover = make_observed(3, bundle, 3, AxRect::new(300.0, 300.0, 320.0, 260.0));
    let hover_preview = make_observed(4, bundle, 3, AxRect::new(420.0, 340.0, 120.0, 120.0));
    let ctx_menu = make_observed(5, bundle, 101, AxRect::new(260.0, 260.0, 120.0, 180.0));
    let mut off_space_w = make_observed(6, bundle, 0, AxRect::new(0.0, 0.0, 700.0, 520.0));
    off_space_w.is_off_space = true;

    let out = engine.step(
        &[
            main_w.clone(),
            secondary_w.clone(),
            big_popover,
            hover_preview,
            ctx_menu,
            off_space_w,
        ],
        true,
    );
    let snap = out.snapshot.expect("initial topology must publish");
    let by_id: HashMap<u32, _> = snap.windows.iter().map(|w| (w.window_id, w)).collect();

    assert_eq!(by_id[&1].kind, WindowKind::Main);
    assert_eq!(by_id[&1].state, WindowTopologyState::Normal);
    assert_eq!(by_id[&2].kind, WindowKind::Secondary);
    assert_eq!(by_id[&3].kind, WindowKind::Popover);
    assert!(!by_id[&3].is_overlay_preview);
    assert_eq!(by_id[&4].kind, WindowKind::Popover);
    assert!(
        by_id[&4].is_overlay_preview,
        "smaller sibling popover on same parent must be flagged as overlay preview"
    );
    assert_eq!(by_id[&5].kind, WindowKind::Menu);
    assert!(!by_id[&5].is_overlay_preview);
    assert_eq!(by_id[&6].state, WindowTopologyState::OffSpace);

    // 测试最小化单例预览窗在内容区点击后自动触发 unminimize
    let mut min_preview = secondary_w.clone();
    min_preview.is_minimized = true;
    let out_min1 = engine.step(&[main_w.clone(), min_preview.clone()], false);
    assert!(out_min1.windows_to_unminimize.is_empty());
    let snap_min = out_min1.snapshot.expect("minimized transition publishes");
    assert_eq!(
        snap_min
            .windows
            .iter()
            .find(|w| w.window_id == 2)
            .unwrap()
            .state,
        WindowTopologyState::Minimized
    );

    engine.record_content_area_click(bundle);
    let out_min2 = engine.step(&[main_w.clone(), min_preview], false);
    assert_eq!(out_min2.windows_to_unminimize, vec![2]);

    // 测试本地停流压制与 Z-order 复现自动解除压制
    engine.suppress_window(2, bundle, secondary_w.frame, &secondary_w.title, 65_536);
    let mut main_front = main_w.clone();
    main_front.z_rank = 1;
    let mut sec_behind = secondary_w.clone();
    sec_behind.z_rank = 5;
    let out_sup = engine.step(&[main_front.clone(), sec_behind], false);
    let snap_sup = out_sup.snapshot.expect("suppressed state publishes");
    assert_eq!(
        snap_sup
            .windows
            .iter()
            .find(|w| w.window_id == 2)
            .unwrap()
            .state,
        WindowTopologyState::Suppressed
    );

    // Z-order 提到主窗之前 -> 自动解除压制恢复 Normal
    let mut sec_front = secondary_w;
    sec_front.z_rank = 0;
    let out_unsup = engine.step(&[main_front, sec_front], false);
    let snap_unsup = out_unsup.snapshot.expect("unsuppress publishes");
    assert_eq!(
        snap_unsup
            .windows
            .iter()
            .find(|w| w.window_id == 2)
            .unwrap()
            .state,
        WindowTopologyState::Normal
    );
}

#[test]
fn live_icon_bfs_strips_translucent_dock_shelf_and_normalizes_128_png() {
    let w = 160u32;
    let h = 160u32;
    let mut buf = vec![0u8; (w * h * 4) as usize];

    // 填充半透明玻璃托盘背景（unpremul RGB=(210, 215, 225), alpha=150 -> premul）
    let shelf_a: u8 = 150;
    let shelf_r = ((210u16 * u16::from(shelf_a)) / 255) as u8;
    let shelf_g = ((215u16 * u16::from(shelf_a)) / 255) as u8;
    let shelf_b = ((225u16 * u16::from(shelf_a)) / 255) as u8;
    for px in buf.as_chunks_mut::<4>().0 {
        px[0] = shelf_r;
        px[1] = shelf_g;
        px[2] = shelf_b;
        px[3] = shelf_a;
    }

    // 在中心绘制 96×96 不透明渐变图标（覆盖面积 > 10% 且亮度差 >= 8）
    for y in 32..128 {
        for x in 32..128 {
            let idx = ((y * w + x) * 4) as usize;
            buf[idx] = ((x - 32) * 2).min(255) as u8;
            buf[idx + 1] = 180;
            buf[idx + 2] = 60;
            buf[idx + 3] = 255;
        }
    }

    let rgba128 = strip_dock_backdrop_and_normalize_rgba(&buf, w, h, 128)
        .expect("valid icon silhouette must strip and normalize");
    assert_eq!(rgba128.len(), 128 * 128 * 4);

    // 四个角必须是完全透明的（82% 居中留边 + 玻璃托盘已剥离）
    for (cx, cy) in [(0usize, 0usize), (127, 0), (0, 127), (127, 127)] {
        assert_eq!(
            rgba128[(cy * 128 + cx) * 4 + 3],
            0,
            "corner ({cx},{cy}) must be transparent"
        );
    }
    // 画布正中心必须保留不透明图标主体
    assert_eq!(rgba128[(64 * 128 + 64) * 4 + 3], 255);

    // 校验 PNG 编码与解码闭环
    let png_bytes =
        strip_dock_backdrop_to_png(&buf, w, h, 128).expect("normalized icon must encode PNG");
    let decoder = png::Decoder::new(Cursor::new(&png_bytes));
    let reader = decoder.read_info().expect("must be valid PNG");
    assert_eq!(reader.info().width, 128);
    assert_eq!(reader.info().height, 128);

    // 纯空白/单色托盘必须被合理性检查拦截返回 None
    let blank = vec![0u8; (64 * 64 * 4) as usize];
    assert!(strip_dock_backdrop_and_normalize_rgba(&blank, 64, 64, 128).is_none());
}

#[test]
fn dock_tile_geometry_and_four_tier_matching() {
    let disp = AxRect::new(0.0, 0.0, 1440.0, 900.0);
    // 底部 Dock
    let bottom_sq =
        compute_visible_icon_square(AxRect::new(400.0, 830.0, 60.0, 68.0), disp).unwrap();
    assert_eq!(bottom_sq, AxRect::new(400.0, 830.0, 60.0, 60.0));
    // 自动隐藏到屏幕外的 Dock 拒绝截取
    assert!(compute_visible_icon_square(AxRect::new(400.0, 895.0, 60.0, 68.0), disp).is_none());

    let tiles = vec![
        DockTileInfo {
            title: "微信".to_string(),
            bundle_path: Some("/Applications/WeChat.app".to_string()),
            frame: AxRect::new(200.0, 830.0, 60.0, 68.0),
        },
        DockTileInfo {
            title: "京东购物".to_string(),
            bundle_path: Some("/Applications/WeChat.app/Contents/WeChatAppEx.app".to_string()),
            frame: AxRect::new(270.0, 830.0, 60.0, 68.0),
        },
    ];
    let hit = match_dock_tile(
        &tiles,
        "京东购物",
        "WeChatAppEx",
        "WeChatAppEx",
        Some("/Applications/WeChat.app/Contents/WeChatAppEx.app"),
        "微信",
        Some("/Applications/WeChat.app"),
    )
    .expect("should match helper tile");
    assert_eq!(hit.title, "京东购物");
}

#[test]
fn notif_badge_timestamp_regex_edge_dedup_and_dnd_fallback() {
    for ts in [
        "now",
        "现在",
        "刚刚",
        "昨天",
        "yesterday",
        "1分钟前",
        "12 分钟前",
        "2小时前",
        "3天前",
        "5m ago",
        "2h",
        "10:38",
        "上午10:38",
        "下午 3:05",
        "10:38 AM",
    ] {
        assert!(is_timestamp_text(ts), "expected timestamp: {ts}");
    }
    for msg in ["下午茶点什么", "验证码 1234", "项目进度更新"] {
        assert!(!is_timestamp_text(msg), "should not be timestamp: {msg}");
    }

    assert_eq!(parse_badge_count("99+"), Some(99));
    assert!(badge_increased("", "1"));
    assert!(badge_increased("2", "5"));
    assert!(!badge_increased("5", "5"));
    assert!(!badge_increased("5", ""));

    let (title, sub, body) = parse_banner_fields(
        "微信",
        &[
            "微信".to_string(),
            "张三".to_string(),
            "刚刚".to_string(),
            "晚上一起吃饭吗".to_string(),
        ],
        "",
    );
    assert_eq!(title, "张三");
    assert_eq!(sub, "");
    assert_eq!(body, "晚上一起吃饭吗");

    let mut sm = NotifBadgeStateMachine::new();
    sm.set_watched_apps(HashMap::from([(
        "com.tencent.xinWeChat".to_string(),
        vec!["微信".to_string(), "WeChat".to_string()],
    )]));

    let t0 = Instant::now();
    let stale_banner = RawBannerWindow {
        subrole: "AXNotificationCenterBanner".to_string(),
        height: 84.0,
        description: "微信".to_string(),
        texts: vec![
            "张三".to_string(),
            "旧消息".to_string(),
            "1分钟前".to_string(),
        ],
    };
    let sidebar = RawBannerWindow {
        subrole: "AXNotificationCenter".to_string(),
        height: 900.0,
        description: "微信".to_string(),
        texts: vec!["侧边栏".to_string()],
    };

    // 首扫建基线：不转发陈旧横幅，并过滤侧边栏
    assert!(sm
        .process_banners(&[stale_banner, sidebar], t0, 1000)
        .is_empty());

    // 新横幅到达 -> 立即触发一次
    let live_banner = RawBannerWindow {
        subrole: "AXNotificationCenterBanner".to_string(),
        height: 88.0,
        description: "微信".to_string(),
        texts: vec![
            "李四".to_string(),
            "新消息来了".to_string(),
            "现在".to_string(),
        ],
    };
    let first = sm.process_banners(
        std::slice::from_ref(&live_banner),
        t0 + Duration::from_secs(2),
        3000,
    );
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].title, "李四");
    assert_eq!(first[0].body, "新消息来了");

    // 同一横幅时间戳跳动为 "1分钟前" 且仍在屏 -> 续期去重不重发
    let mut ticking = live_banner.clone();
    ticking.texts[2] = "1分钟前".to_string();
    assert!(sm
        .process_banners(&[ticking], t0 + Duration::from_secs(40), 41_000)
        .is_empty());

    // 离屏 10s 内再现 -> 仍在 30s 窗口内不重发
    assert!(sm
        .process_banners(&[], t0 + Duration::from_secs(42), 43_000)
        .is_empty());
    assert!(sm
        .process_banners(
            std::slice::from_ref(&live_banner),
            t0 + Duration::from_secs(50),
            51_000
        )
        .is_empty());

    // 离屏满 30s 后过期 -> 同文案再次弹出可正常触发
    assert!(sm
        .process_banners(&[], t0 + Duration::from_secs(52), 53_000)
        .is_empty());
    let after_expiry = sm.process_banners(
        &[live_banner],
        t0 + Duration::from_secs(52) + BANNER_FINGERPRINT_EXPIRY,
        90_000,
    );
    assert_eq!(after_expiry.len(), 1);

    // DND 角标增长兜底：首次建立基线不发兜底通知，后续增长且距上次横幅 > 2.5s 触发兜底通知
    let t_badge = t0 + Duration::from_secs(100);
    let (b1, n1) = sm.process_dock_badges(
        &HashMap::from([("com.tencent.xinWeChat".to_string(), "1".to_string())]),
        t_badge,
        101_000,
    );
    assert_eq!(b1.len(), 1);
    assert_eq!(b1[0].count, Some(1));
    assert!(n1.is_empty());

    let (b2, n2) = sm.process_dock_badges(
        &HashMap::from([("com.tencent.xinWeChat".to_string(), "3".to_string())]),
        t_badge + Duration::from_secs(5),
        106_000,
    );
    assert_eq!(b2.len(), 1);
    assert_eq!(b2[0].count, Some(3));
    assert_eq!(n2.len(), 1);
}

#[test]
fn register_all_exposes_window_platform_hooks_and_wave2b_slots() {
    register_all();
    let hooks = window_platform_hooks().expect("register_all must register WindowPlatformHooks");
    assert_eq!(hooks.max_window_streams(), 8);
    assert!(hooks.supports_unicode_text_input());
    assert!(hooks.supports_app_audio());
    assert!(hooks.supports_window_notifications());
    assert!(hooks.supports_window_file_drop());
    assert_eq!(hooks.supports_window_virtual_display(), Some(true));

    let direct = MacosWindowPlatformHooks::new();
    assert!(direct.create_topology_monitor().is_some());
    #[cfg(target_os = "macos")]
    {
        // P0-4：独立拖出监听器工厂固定返回 None，拖出检测唯一收口至输入路由器防重复传输与隐私外泄。
        assert!(direct.create_drag_out_monitor().is_none());
        let router = direct.create_window_input_router();
        if rc_platform_macos::window_mode::ax_lookup::ax_is_process_trusted() {
            assert!(router.is_some());
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        assert!(direct.create_window_input_router().is_none());
        assert!(direct.create_drag_out_monitor().is_none());
    }
}

#[test]
fn display_scale_factor_resolves_retina_external_and_main_fallback() {
    assert_eq!(compute_display_scale_factor(1512, 3024), 200);
    assert_eq!(compute_display_scale_factor(1920, 1920), 100);
    assert_eq!(compute_display_scale_factor(0, 1920), 100);
    assert_eq!(compute_display_scale_factor(1920, 960), 100);

    let displays = vec![
        DisplayScaleEntry {
            bounds: AxRect::new(0.0, 0.0, 1512.0, 982.0),
            scale_factor: 200,
            is_main: true,
        },
        DisplayScaleEntry {
            bounds: AxRect::new(1512.0, 0.0, 1920.0, 1080.0),
            scale_factor: 100,
            is_main: false,
        },
    ];

    // 完全位于 2x Retina 主屏内
    assert_eq!(
        resolve_window_scale_factor(AxRect::new(100.0, 100.0, 800.0, 600.0), &displays),
        200
    );
    // 完全位于 1x 外接屏内
    assert_eq!(
        resolve_window_scale_factor(AxRect::new(1700.0, 120.0, 900.0, 700.0), &displays),
        100
    );
    // 跨屏窗口按最大重叠面积归属：大部分在 1x 外接屏
    assert_eq!(
        resolve_window_scale_factor(AxRect::new(1412.0, 100.0, 600.0, 500.0), &displays),
        100
    );
    // 跨屏窗口按最大重叠面积归属：大部分在 2x Retina 主屏
    assert_eq!(
        resolve_window_scale_factor(AxRect::new(1012.0, 100.0, 600.0, 500.0), &displays),
        200
    );
    // 屏外窗口回退主屏 scale_factor (200)
    assert_eq!(
        resolve_window_scale_factor(AxRect::new(-4000.0, -4000.0, 400.0, 300.0), &displays),
        200
    );
    // 空显示器列表安全回退默认 100
    assert_eq!(
        resolve_window_scale_factor(AxRect::new(100.0, 100.0, 400.0, 300.0), &[]),
        100
    );
}

#[test]
fn display_scale_factor_rotated_4k_portrait_computes_200_percent() {
    // 90°/270° 旋转 4K 竖屏：CGDisplay::bounds() 返回 1080×1920 逻辑点，CGDisplayMode 返回未旋转 3840×2160 像素。
    assert_eq!(compute_display_scale_factor_2d(1080, 1920, 3840, 2160), 200);
    // 正常横屏 4K 2× 与 1× 旋转竖屏均保持准确。
    assert_eq!(compute_display_scale_factor_2d(1920, 1080, 3840, 2160), 200);
    assert_eq!(compute_display_scale_factor_2d(1080, 1920, 1920, 1080), 100);
}

#[test]
fn fast_signature_changes_when_display_scale_changes_in_place_without_moving_window() {
    use rc_platform_macos::window_mode::ax_lookup::CgWindowRecord;
    use rc_platform_macos::window_mode::topology::push_window_fast_signature_entry;

    let win = CgWindowRecord {
        window_id: 701,
        owner_pid: 42,
        owner_name: "Demo".to_string(),
        name: "Doc".to_string(),
        bounds: AxRect::new(100.0, 100.0, 800.0, 600.0),
        layer: 0,
        alpha: 1.0,
        memory_usage: 1024,
    };
    let scales_1x = vec![DisplayScaleEntry {
        bounds: AxRect::new(0.0, 0.0, 1920.0, 1080.0),
        scale_factor: 100,
        is_main: true,
    }];
    let scales_2x = vec![DisplayScaleEntry {
        bounds: AxRect::new(0.0, 0.0, 1920.0, 1080.0),
        scale_factor: 200,
        is_main: true,
    }];

    let mut sig_1x = Vec::new();
    push_window_fast_signature_entry(&mut sig_1x, &win, &scales_1x);
    let mut sig_1x_repeat = Vec::new();
    push_window_fast_signature_entry(&mut sig_1x_repeat, &win, &scales_1x);
    let mut sig_2x = Vec::new();
    push_window_fast_signature_entry(&mut sig_2x, &win, &scales_2x);

    assert_eq!(
        sig_1x, sig_1x_repeat,
        "缩放不变时快速签名必须稳定一致以保持零开销短路"
    );
    assert_ne!(
        sig_1x, sig_2x,
        "窗口坐标尺寸未变但显示器原地切换 1×→2× 时，快速签名必须变化以触发拓扑刷新"
    );
}
