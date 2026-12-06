//! Wave 2B 集成与接线单测：`rc-platform-macos` 窗口静默输入/拖出适配器、安全非阻塞文件投递、
//! 显式窗口编码器选择、拓扑 PID 缓存与单并发异步动态图标抓取。

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rc_client_core::display_ctrl::WindowTopologyState;
use rc_client_core::window_platform::{
    LiveWindowIcon, WindowPlatformHooks, WindowTopologyMonitor, WindowTopologySnapshot,
};
use rc_encode::Codec;
use rc_pipeline::PipelineConfig;
use rc_platform_macos::window_mode::ax_lookup::{AxRect, CgWindowRecord};
use rc_platform_macos::window_mode::input_and_drop::{
    copy_dropped_file_to_dir, copy_dropped_file_to_dir_named, copy_dropped_file_to_dir_with_limit,
    create_default_drag_out_monitor, sanitize_dropped_filename, unique_drop_destination,
};
#[cfg(target_os = "macos")]
use rc_platform_macos::window_mode::live_icon::AsyncLiveIconCoordinator;
use rc_platform_macos::window_mode::notif_badge::{
    insert_bounded_url_bundle_cache, MAX_URL_BUNDLE_CACHE_ENTRIES,
};
use rc_platform_macos::window_mode::topology::{
    merge_omitted_cg_windows, should_query_sck_on_screen_only, should_refresh_pid_map,
    DisplayScaleEntry, MacosWindowTopologyMonitor, ObservedWindow, TopologyEngine,
    PID_MAP_REFRESH_INTERVAL,
};
use rc_platform_macos::window_mode::window_ops::{
    bump_close_queue_generation, current_close_queue_generation, is_close_generation_current,
    read_rescue_journal, reconcile_migrated_after_rescue, write_rescue_journal_atomic,
    MigratedWindowRecord, RescueOutcome,
};
use rc_platform_macos::{register_all, MacosWindowPlatformHooks};

fn unique_temp_dir(prefix: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!(
        "{prefix}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ))
}

#[test]
fn sanitize_dropped_filename_strips_traversal_and_control_chars() {
    assert_eq!(
        sanitize_dropped_filename(Path::new("/tmp/foo/report.pdf")),
        "report.pdf"
    );
    assert_eq!(sanitize_dropped_filename(Path::new("..")), "dropped_file");
    assert_eq!(
        sanitize_dropped_filename(Path::new("a\nb\rc.txt")),
        "abc.txt"
    );
}

#[test]
fn copy_dropped_file_to_dir_copies_regular_file_and_deduplicates_name() {
    let root = unique_temp_dir("rc-plat-drop-test");
    let src_dir = root.join("src");
    let dst_dir = root.join("dst");
    fs::create_dir_all(&src_dir).expect("create src dir");

    let src_file = src_dir.join("notes.txt");
    fs::write(&src_file, b"hello wave 2b").expect("write src");

    let first = copy_dropped_file_to_dir(&src_file, &dst_dir).expect("copy first");
    assert_eq!(
        first.file_name().and_then(|n| n.to_str()),
        Some("notes.txt")
    );
    assert_eq!(fs::read(&first).expect("read first"), b"hello wave 2b");

    let second = copy_dropped_file_to_dir(&src_file, &dst_dir).expect("copy second");
    assert_eq!(
        second.file_name().and_then(|n| n.to_str()),
        Some("notes (1).txt")
    );
    assert_eq!(fs::read(&second).expect("read second"), b"hello wave 2b");

    // 确认 unique_drop_destination 避开已存在的两份文件。
    let third = unique_drop_destination(&dst_dir, "notes.txt");
    assert_eq!(
        third.file_name().and_then(|n| n.to_str()),
        Some("notes (2).txt")
    );

    // 拒绝目录作为投递源。
    assert!(copy_dropped_file_to_dir(&src_dir, &dst_dir).is_err());

    let _ = fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn copy_dropped_file_blocks_symlink_dest_dir_dangling_symlink_and_overflow_overwrite() {
    use std::os::unix::fs::symlink;

    let root = unique_temp_dir("rc-plat-drop-sec");
    let src_dir = root.join("src");
    let real_dst = root.join("real_dst");
    let symlink_dst = root.join("symlink_dst");
    let victim_target = root.join("victim_must_not_be_created.txt");
    fs::create_dir_all(&src_dir).expect("create src dir");
    fs::create_dir_all(&real_dst).expect("create real_dst");
    symlink(&real_dst, &symlink_dst).expect("create dir symlink");

    let src_file = src_dir.join("secret.txt");
    fs::write(&src_file, b"payload").expect("write src");

    // 1. 接收目录本身为符号链接必须直接拒绝（P0-5）
    assert!(
        copy_dropped_file_to_dir(&src_file, &symlink_dst).is_err(),
        "symlink dest_dir must be rejected"
    );

    // 2. 接收目录中存在指向任意外部路径的悬空符号链接：严禁跟随写入，必须顺延至 secret (1).txt
    let dangling_link = real_dst.join("secret.txt");
    symlink(&victim_target, &dangling_link).expect("create dangling symlink");
    let written = copy_dropped_file_to_dir(&src_file, &real_dst).expect("copy skipping symlink");
    assert_eq!(
        written.file_name().and_then(|n| n.to_str()),
        Some("secret (1).txt")
    );
    assert!(
        !victim_target.exists(),
        "dangling symlink target must NEVER be created or written"
    );
    assert_eq!(fs::read(&written).expect("read copied"), b"payload");

    // 3. 重名后缀超上限必须返回 Err 绝不静默覆盖既有文件（P0-5）
    let limited_dst = root.join("limited");
    let p0 = copy_dropped_file_to_dir_with_limit(&src_file, &limited_dst, 2).expect("slot 0");
    let p1 = copy_dropped_file_to_dir_with_limit(&src_file, &limited_dst, 2).expect("slot 1");
    let p2 = copy_dropped_file_to_dir_with_limit(&src_file, &limited_dst, 2).expect("slot 2");
    assert_eq!(p0.file_name().and_then(|n| n.to_str()), Some("secret.txt"));
    assert_eq!(
        p1.file_name().and_then(|n| n.to_str()),
        Some("secret (1).txt")
    );
    assert_eq!(
        p2.file_name().and_then(|n| n.to_str()),
        Some("secret (2).txt")
    );

    let src_v2 = src_dir.join("secret.txt");
    fs::write(&src_v2, b"OVERWRITE_ATTEMPT").expect("overwrite src");
    assert!(
        copy_dropped_file_to_dir_with_limit(&src_v2, &limited_dst, 2).is_err(),
        "exceeding suffix limit must return Err instead of overwriting"
    );
    assert_eq!(fs::read(&p0).unwrap(), b"payload");
    assert_eq!(fs::read(&p1).unwrap(), b"payload");
    assert_eq!(fs::read(&p2).unwrap(), b"payload");

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn drag_out_monitor_factory_is_none_by_default_preventing_dual_polling() {
    // P0-4：独立拖出监视器默认返回 None，由 MacosWindowInputRouter 独占避免双轮询与宿主机隐私外泄。
    assert!(create_default_drag_out_monitor().is_none());
    let hooks = MacosWindowPlatformHooks::new();
    assert!(hooks.create_drag_out_monitor().is_none());
}

#[cfg(target_os = "macos")]
#[test]
fn explicit_window_encoder_and_fullscreen_encoder_are_isolated_without_tls() {
    register_all();
    let cfg = PipelineConfig {
        prefer_hardware: true,
        codec: Codec::H264,
        resolution: rc_types::Resolution::new(640, 480),
        fps: 60,
        ..PipelineConfig::default()
    };
    let (_win_enc, win_label) =
        rc_pipeline::select_window_encoder_labeled(&cfg).expect("select_window_encoder_labeled");
    assert_eq!(win_label, "videotoolbox-window");

    let (_fs_enc, fs_label) =
        rc_pipeline::select_encoder_labeled(&cfg).expect("select_encoder_labeled");
    assert_eq!(fs_label, "videotoolbox");

    // 跨线程同样走显式入口而非 TLS 提示
    let handle = std::thread::spawn(move || {
        let (_, lbl) = rc_pipeline::select_window_encoder_labeled(&cfg).expect("cross-thread win");
        lbl
    });
    assert_eq!(handle.join().unwrap(), "videotoolbox-window");
}

#[test]
fn topology_pid_map_cache_skips_heavy_refresh_when_window_pids_unchanged() {
    let t0 = Instant::now();
    let seen: HashSet<i32> = [100, 200].into_iter().collect();
    let same: HashSet<i32> = [100].into_iter().collect();
    let with_new: HashSet<i32> = [100, 300].into_iter().collect();

    // 首次无缓存必须刷新
    assert!(should_refresh_pid_map(false, true, None, t0, &same, &seen));
    // force=true 必须刷新
    assert!(should_refresh_pid_map(
        true,
        false,
        Some(t0),
        t0,
        &same,
        &seen
    ));
    // 稳态无新窗口 PID 时直接复用缓存，跳过 NSWorkspace/sysctl/proc_pidpath
    assert!(!should_refresh_pid_map(
        false,
        false,
        Some(t0),
        t0 + Duration::from_secs(60),
        &same,
        &seen
    ));
    // 一旦有新 PID 产生窗口立刻刷新捕获新 Helper
    assert!(should_refresh_pid_map(
        false,
        false,
        Some(t0),
        t0 + Duration::from_millis(50),
        &with_new,
        &seen
    ));
    // pid_map 为空时超过保鲜间隔触发重试
    assert!(should_refresh_pid_map(
        false,
        true,
        Some(t0),
        t0 + PID_MAP_REFRESH_INTERVAL,
        &same,
        &seen
    ));
}

#[cfg(target_os = "macos")]
#[test]
fn async_live_icon_coordinator_is_non_blocking_and_enforces_single_concurrency() {
    let active = Arc::new(AtomicUsize::new(0));
    let max_active = Arc::new(AtomicUsize::new(0));
    let active_cb = Arc::clone(&active);
    let max_cb = Arc::clone(&max_active);

    let coord = AsyncLiveIconCoordinator::spawn(move |wid, app_id| {
        let cur = active_cb.fetch_add(1, Ordering::AcqRel) + 1;
        max_cb.fetch_max(cur, Ordering::AcqRel);
        std::thread::sleep(Duration::from_millis(90));
        active_cb.fetch_sub(1, Ordering::AcqRel);
        Some(LiveWindowIcon {
            window_id: wid,
            app_id: app_id.to_string(),
            live_icon_hash: format!("hash-{wid}"),
            mime: "image/png".to_string(),
            png_bytes: vec![1, 2, 3, 4],
        })
    });

    // 首次调用必须立返 None（< 15ms），绝不阻塞媒体主循环
    let start = Instant::now();
    assert!(coord.poll_or_enqueue(10, "com.example.app").is_none());
    assert!(coord.poll_or_enqueue(10, "com.example.app").is_none());
    assert!(coord.poll_or_enqueue(11, "com.example.app").is_none());
    assert!(
        start.elapsed() < Duration::from_millis(20),
        "poll_or_enqueue must return non-blockingly"
    );

    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if let Some(icon) = coord.poll_or_enqueue(10, "com.example.app") {
            assert_eq!(icon.window_id, 10);
            assert_eq!(icon.live_icon_hash, "hash-10");
            break;
        }
        assert!(Instant::now() < deadline, "live icon worker timed out");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        max_active.load(Ordering::Acquire),
        1,
        "live icon capture concurrency must strictly be <= 1"
    );
}

#[test]
fn stab_p0_4_topology_monitor_polls_in_background_and_drops_without_blocking() {
    let poll_calls = Arc::new(AtomicUsize::new(0));
    let calls_cb = Arc::clone(&poll_calls);

    let mut mon = MacosWindowTopologyMonitor::spawn_with_poller(move |tracked, _scheme, _, _| {
        let rev = calls_cb.fetch_add(1, Ordering::AcqRel) as u64 + 1;
        std::thread::sleep(Duration::from_millis(80));
        let pids = if tracked.is_some() || rev > 0 {
            vec![4242]
        } else {
            Vec::new()
        };
        (
            Some(WindowTopologySnapshot {
                revision: rev,
                windows: Vec::new(),
            }),
            pids,
        )
    });

    mon.set_tracked_apps(&["com.example.demo".to_string()]);
    // poll_topology 必须立返不阻塞 80ms
    let start = Instant::now();
    let _ = mon.poll_topology();
    assert!(
        start.elapsed() < Duration::from_millis(15),
        "poll_topology must be strictly non-blocking"
    );

    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if let Some(snap) = mon.poll_topology() {
            assert!(snap.revision >= 1);
            assert_eq!(mon.tracked_app_pids(), vec![4242]);
            break;
        }
        assert!(
            Instant::now() < deadline,
            "background topology poll timed out"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    // 触发新一轮慢速轮询并立即 Drop：严禁阻塞媒体主循环等待后台 80ms 睡眠结束。
    mon.set_tracked_apps(&["com.example.other".to_string()]);
    std::thread::sleep(Duration::from_millis(15));
    let drop_start = Instant::now();
    drop(mon);
    assert!(
        drop_start.elapsed() < Duration::from_millis(30),
        "Drop must not block media loop waiting for in-flight AX/SCK poll"
    );
}

#[test]
fn stab_p0_5_minimized_and_cmd_h_hidden_windows_are_merged_and_never_torn_down() {
    assert!(should_query_sck_on_screen_only(true, false));
    assert!(!should_query_sck_on_screen_only(true, true));
    assert!(!should_query_sck_on_screen_only(false, false));

    let cg_all = vec![
        CgWindowRecord {
            window_id: 101,
            owner_pid: 500,
            layer: 0,
            alpha: 1.0,
            bounds: AxRect::new(10.0, 20.0, 800.0, 600.0),
            name: "Minimized Doc".to_string(),
            owner_name: "DemoApp".to_string(),
            memory_usage: 1024,
        },
        CgWindowRecord {
            window_id: 102,
            owner_pid: 501,
            layer: 0,
            alpha: 1.0,
            bounds: AxRect::new(40.0, 40.0, 700.0, 500.0),
            name: "Hidden App Window".to_string(),
            owner_name: "HiddenApp".to_string(),
            memory_usage: 2048,
        },
        CgWindowRecord {
            window_id: 103,
            owner_pid: 500,
            layer: 0,
            alpha: 1.0,
            bounds: AxRect::new(100.0, 100.0, 600.0, 400.0),
            name: "OffSpace Window".to_string(),
            owner_name: "DemoApp".to_string(),
            memory_usage: 512,
        },
    ];
    let pid_map: HashMap<i32, String> = [
        (500, "com.example.demo".to_string()),
        (501, "com.example.hidden".to_string()),
    ]
    .into_iter()
    .collect();
    let visible_ids = HashSet::new();
    let off_space_ids: HashSet<u32> = [103].into_iter().collect();
    let hidden_pids: HashSet<i32> = [501].into_iter().collect();
    let ax_meta: HashMap<u32, (bool, bool, bool, bool, bool)> =
        [(101, (true, true, false, true, false))]
            .into_iter()
            .collect();
    let z_rank = HashMap::new();
    let scales = [DisplayScaleEntry {
        bounds: AxRect::new(0.0, 0.0, 1920.0, 1080.0),
        scale_factor: 200,
        is_main: true,
    }];

    // SCK 漏掉这 3 个窗口后，merge_omitted_cg_windows 必须完整补回
    let mut observed: Vec<ObservedWindow> = Vec::new();
    merge_omitted_cg_windows(
        &mut observed,
        &cg_all,
        &pid_map,
        &visible_ids,
        &off_space_ids,
        &hidden_pids,
        &ax_meta,
        &z_rank,
        &scales,
        false,
    );
    assert_eq!(observed.len(), 3);

    let mut engine = TopologyEngine::new();
    engine.set_tracked_apps(&[
        "com.example.demo".to_string(),
        "com.example.hidden".to_string(),
    ]);
    let snap = engine.step(&observed, true).snapshot.expect("snapshot");
    assert_eq!(snap.windows.len(), 3);
    let by_id: HashMap<u32, WindowTopologyState> = snap
        .windows
        .iter()
        .map(|w| (w.window_id, w.state))
        .collect();
    assert_eq!(by_id.get(&101), Some(&WindowTopologyState::Minimized));
    assert_eq!(by_id.get(&102), Some(&WindowTopologyState::Minimized));
    assert_eq!(by_id.get(&103), Some(&WindowTopologyState::OffSpace));
}

#[test]
fn drop_p1_2_named_copy_preserves_original_filename_instead_of_part() {
    let root = unique_temp_dir("rc-plat-drop-named");
    let src_dir = root.join("src");
    let dst_dir = root.join("dst");
    fs::create_dir_all(&src_dir).unwrap();

    let temp_part = src_dir.join("transfer-999.part");
    fs::write(&temp_part, b"pdf-content").unwrap();

    let saved = copy_dropped_file_to_dir_named(
        &temp_part,
        &dst_dir,
        Some("../../Quarterly Report.pdf"),
        10,
    )
    .expect("named copy");
    assert_eq!(
        saved.file_name().and_then(|n| n.to_str()),
        Some("Quarterly Report.pdf")
    );
    assert_eq!(fs::read(&saved).unwrap(), b"pdf-content");

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn host_p1_6_rescue_journal_verify_before_discard_and_close_queue_generation() {
    let root = unique_temp_dir("rc-rescue-journal");
    let journal = root.join("virtual_display_rescue.json");
    let records = vec![
        MigratedWindowRecord {
            window_id: 11,
            app_id: "com.a".to_string(),
            pid: 1001,
            virtual_display_id: 7,
        },
        MigratedWindowRecord {
            window_id: 12,
            app_id: "com.a".to_string(),
            pid: 1001,
            virtual_display_id: 7,
        },
        MigratedWindowRecord {
            window_id: 13,
            app_id: "com.b".to_string(),
            pid: 1002,
            virtual_display_id: 8,
        },
    ];
    write_rescue_journal_atomic(&journal, &records).expect("write journal");
    assert_eq!(read_rescue_journal(&journal), records);

    // 验证成功才移除，窗口已关闭则清理，失败条目严格保留供后续重试。
    let mut map: HashMap<u32, MigratedWindowRecord> =
        records.into_iter().map(|r| (r.window_id, r)).collect();
    let rescued = reconcile_migrated_after_rescue(&mut map, &[11, 12, 13], |wid| match wid {
        11 => RescueOutcome::Rescued,
        12 => RescueOutcome::WindowGone,
        _ => RescueOutcome::Failed,
    });
    assert_eq!(rescued, 1);
    assert!(!map.contains_key(&11));
    assert!(!map.contains_key(&12));
    assert!(map.contains_key(&13), "failed rescue must be retained");

    // 写入空清单后自动移除日志文件
    write_rescue_journal_atomic(&journal, &[]).expect("clear journal");
    assert!(!journal.exists());

    // 会话抢占递增代数后旧代数立即失效
    let gen_before = current_close_queue_generation();
    assert!(is_close_generation_current(gen_before));
    let gen_after = bump_close_queue_generation();
    assert!(gen_after > gen_before);
    assert!(!is_close_generation_current(gen_before));
    assert!(is_close_generation_current(gen_after));

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn host_p2_1_and_track_c_p1_4_bound_url_cache_and_prune_content_clicks() {
    let mut cache = HashMap::new();
    let watched: HashMap<String, Vec<String>> =
        [("com.keep".to_string(), vec!["Keep".to_string()])]
            .into_iter()
            .collect();
    insert_bounded_url_bundle_cache(
        &mut cache,
        &watched,
        "/Applications/Keep.app".to_string(),
        "com.keep".to_string(),
    );
    for idx in 0..(MAX_URL_BUNDLE_CACHE_ENTRIES + 32) {
        insert_bounded_url_bundle_cache(
            &mut cache,
            &watched,
            format!("/Applications/Other{idx}.app"),
            format!("com.other.{idx}"),
        );
    }
    assert!(cache.len() <= MAX_URL_BUNDLE_CACHE_ENTRIES);
    assert_eq!(
        cache.get("/Applications/Keep.app").map(String::as_str),
        Some("com.keep")
    );

    let mut engine = TopologyEngine::new();
    engine.set_tracked_apps(&["com.a".to_string(), "com.b".to_string()]);
    engine.record_content_area_click("com.a");
    engine.record_content_area_click("com.b");
    assert_eq!(engine.content_click_seq_by_bundle().len(), 2);

    engine.set_tracked_apps(&["com.a".to_string()]);
    assert!(engine.content_click_seq_by_bundle().contains_key("com.a"));
    assert!(!engine.content_click_seq_by_bundle().contains_key("com.b"));

    engine.set_tracked_apps(&[]);
    assert!(engine.content_click_seq_by_bundle().is_empty());
}
