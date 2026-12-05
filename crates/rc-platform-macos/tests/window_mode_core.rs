//! `rc-platform-macos::window_mode` 外置单测：私有符号守卫、主线程有界派发、AX 严格匹配、
//! 三层 PID 归属链、SCK 500ms 缓存与窗口缩放/关窗/虚拟屏迁移规则。

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use rc_client_core::display_ctrl::{MIN_WINDOW_RESIZE_HEIGHT, MIN_WINDOW_RESIZE_WIDTH};
use rc_platform_macos::window_mode::ax_lookup::{
    match_window_candidate, AxRect, AxWindowCandidate,
};
use rc_platform_macos::window_mode::catalog::{
    canonical_shared_bundle_id, is_excluded_app_bundle, is_excluded_input_method_bundle,
    resolve_pid_attribution, should_include_running_app, RunningAppSnapshot, WECHAT_BUNDLE_ID,
};
use rc_platform_macos::window_mode::main_thread::{
    clamp_main_thread_timeout, run_on_main_thread_bounded, MainThreadCancelToken,
    MainThreadDispatchError, MAX_MAIN_THREAD_TIMEOUT,
};
use rc_platform_macos::window_mode::private_apis::{
    current_space_snapshot, is_valid_absolute_framework_path, space_ids_for_window,
    DisplaySpacesDescriptor, ManagedSpaceEntry, SpaceSnapshot, APPLICATION_SERVICES_FRAMEWORK_PATH,
    K_CGS_FULL_SCREEN_SPACE_TYPE, SKYLIGHT_FRAMEWORK_PATH,
};
use rc_platform_macos::window_mode::sck_cache::{
    ScWindowInfo, SckCachePolicy, SCK_CONTENT_CACHE_TTL,
};
use rc_platform_macos::window_mode::window_ops::{
    migrate_app_windows_with_primary_guard, plan_close_steps, plan_rescue_placement,
    plan_window_resize, CloseStep, ResizePlan,
};

#[test]
fn private_api_absolute_path_validation() {
    assert!(is_valid_absolute_framework_path(SKYLIGHT_FRAMEWORK_PATH));
    assert!(is_valid_absolute_framework_path(
        APPLICATION_SERVICES_FRAMEWORK_PATH
    ));
    assert!(!is_valid_absolute_framework_path("SkyLight.framework"));
    assert!(!is_valid_absolute_framework_path(
        "/System/Library/../usr/lib/fake.dylib"
    ));
    assert!(!is_valid_absolute_framework_path("/tmp/fake.dylib"));
    assert!(!is_valid_absolute_framework_path(""));
}

#[test]
fn cgs_space_snapshot_guards_zero_cid_and_empty_ghost_spaces() {
    assert!(SpaceSnapshot::from_descriptors(0, &[]).is_none());

    let snap = SpaceSnapshot::from_descriptors(
        42,
        &[DisplaySpacesDescriptor {
            current_space_id: Some(10),
            spaces: vec![
                ManagedSpaceEntry {
                    space_id: 10,
                    space_type: 0,
                },
                ManagedSpaceEntry {
                    space_id: 11,
                    space_type: 0,
                },
                ManagedSpaceEntry {
                    space_id: 12,
                    space_type: K_CGS_FULL_SCREEN_SPACE_TYPE,
                },
            ],
        }],
    )
    .expect("valid cid must construct snapshot");

    let empty_ghost = HashSet::new();
    assert!(!snap.is_window_off_space(&empty_ghost));
    assert!(!snap.is_window_on_active_space(&empty_ghost));
    assert!(!snap.is_window_full_screen_only(&empty_ghost));

    let active_only = HashSet::from([10u64]);
    assert!(snap.is_window_on_active_space(&active_only));
    assert!(!snap.is_window_off_space(&active_only));

    let inactive_desktop = HashSet::from([11u64]);
    assert!(snap.is_window_off_space(&inactive_desktop));
    assert!(!snap.is_window_full_screen_only(&inactive_desktop));

    let fullscreen_only = HashSet::from([12u64]);
    assert!(snap.is_window_off_space(&fullscreen_only));
    assert!(snap.is_window_full_screen_only(&fullscreen_only));

    // 在无头或 cid==0 下安全降级返回 None/空集合，不发生 SIGSEGV。
    assert!(space_ids_for_window(100, 0).is_empty());
    assert!(space_ids_for_window(0, 42).is_empty());
    let _ = current_space_snapshot();
}

#[test]
fn main_thread_bounded_clamps_timeout_and_honors_cancel() {
    assert_eq!(
        clamp_main_thread_timeout(Duration::from_secs(5)),
        MAX_MAIN_THREAD_TIMEOUT
    );
    assert_eq!(
        clamp_main_thread_timeout(Duration::from_millis(120)),
        Duration::from_millis(120)
    );

    let token = MainThreadCancelToken::new();
    token.cancel();
    let res =
        run_on_main_thread_bounded(Duration::from_millis(200), Some(token.as_atomic()), || {
            42usize
        });
    assert_eq!(res, Err(MainThreadDispatchError::Cancelled));

    // 从后台线程派发到未泵送的主队列必须在超时内安全返回 Timeout，绝不发生 ABBA 死锁。
    let handle = std::thread::spawn(|| {
        let start = Instant::now();
        let res = run_on_main_thread_bounded(Duration::from_millis(80), None, || 7u32);
        (res, start.elapsed())
    });
    let (res, elapsed) = handle.join().expect("worker thread must not panic");
    assert!(
        matches!(res, Ok(7) | Err(MainThreadDispatchError::Timeout)),
        "unexpected result: {res:?}"
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "bounded main thread dispatch blocked too long: {elapsed:?}"
    );
}

#[test]
fn ax_window_match_is_strict_and_never_falls_back_to_windows_zero() {
    let candidates = vec![
        AxWindowCandidate {
            window_id: Some(100),
            frame: Some(AxRect::new(0.0, 0.0, 800.0, 600.0)),
        },
        AxWindowCandidate {
            window_id: Some(200),
            frame: Some(AxRect::new(100.0, 120.0, 400.0, 300.0)),
        },
        AxWindowCandidate {
            window_id: None,
            frame: Some(AxRect::new(300.0, 200.0, 500.0, 400.0)),
        },
    ];

    // 1. 精确 window_id 优先命中
    assert_eq!(match_window_candidate(&candidates, 200, None), Some(1));

    // 2. 缺失 _AXUIElementGetWindow 时，严格四边 < 3pt 命中
    assert_eq!(
        match_window_candidate(
            &candidates,
            999,
            Some(AxRect::new(302.5, 198.0, 498.5, 402.0))
        ),
        Some(2)
    );

    // 3. 任意一边 >= 3pt 必须拒绝，绝不回退 candidates[0]
    assert_eq!(
        match_window_candidate(
            &candidates,
            999,
            Some(AxRect::new(303.0, 200.0, 500.0, 400.0))
        ),
        None
    );
    assert_eq!(match_window_candidate(&candidates, 999, None), None);
}

#[test]
fn three_layer_pid_attribution_covers_alias_8hop_and_orphan_app_bundle() {
    assert!(is_excluded_input_method_bundle(
        "com.apple.inputmethod.SCIM"
    ));

    let shared = HashSet::from([WECHAT_BUNDLE_ID.to_string(), "com.example.App".to_string()]);
    assert_eq!(
        canonical_shared_bundle_id("com.tencent.xinWeChat.WeChatAppEx", &shared).as_deref(),
        Some(WECHAT_BUNDLE_ID)
    );
    assert_eq!(
        canonical_shared_bundle_id("com.example.App.Renderer", &shared).as_deref(),
        Some("com.example.App")
    );
    assert_eq!(
        canonical_shared_bundle_id("com.apple.inputmethod.TCIM", &shared),
        None
    );

    let running = vec![
        RunningAppSnapshot {
            pid: 100,
            bundle_id: "com.example.App".to_string(),
            localized_name: "Example".to_string(),
            bundle_path: Some("/Applications/Example.app".to_string()),
            is_hidden: false,
            is_regular: true,
        },
        RunningAppSnapshot {
            pid: 500,
            bundle_id: WECHAT_BUNDLE_ID.to_string(),
            localized_name: "微信".to_string(),
            bundle_path: Some("/Applications/WeChat.app".to_string()),
            is_hidden: false,
            is_regular: true,
        },
        RunningAppSnapshot {
            pid: 999,
            bundle_id: "com.example.App".to_string(),
            localized_name: "Self".to_string(),
            bundle_path: None,
            is_hidden: false,
            is_regular: true,
        },
    ];

    // 构造 9 层进程链：100 <- 101 <- ... <- 108 (8跳内命中) <- 109 (第9跳超出上限)
    let mut ppid_map = HashMap::new();
    for p in 101..=109 {
        ppid_map.insert(p, p - 1);
    }
    // launchd 孤儿 Helper（ppid == 1）
    ppid_map.insert(200, 1);
    ppid_map.insert(501, 1);
    ppid_map.insert(600, 1);

    let exec_paths = HashMap::from([
        (
            200,
            "/Applications/Example.app/Contents/Helpers/ExampleHelper".to_string(),
        ),
        (
            501,
            "/Library/Application Support/WeChat/RadiumWMPF.app/Contents/MacOS/RadiumWMPF"
                .to_string(),
        ),
        (600, "/usr/libexec/unrelated".to_string()),
    ]);

    let resolved = resolve_pid_attribution(999, &shared, &running, &ppid_map, &exec_paths);
    assert!(!resolved.contains_key(&999), "self PID must be excluded");
    assert_eq!(
        resolved.get(&100).map(String::as_str),
        Some("com.example.App")
    );
    assert_eq!(
        resolved.get(&108).map(String::as_str),
        Some("com.example.App")
    );
    assert!(!resolved.contains_key(&109), "depth > 8 must not match");
    assert_eq!(
        resolved.get(&200).map(String::as_str),
        Some("com.example.App"),
        "ppid==1 orphan inside .app/ must match"
    );
    assert_eq!(
        resolved.get(&501).map(String::as_str),
        Some(WECHAT_BUNDLE_ID),
        "WeChat helper executable signature must match"
    );
    assert!(!resolved.contains_key(&600));
}

#[test]
fn sck_cache_policy_enforces_500ms_ttl_and_scope_widening() {
    let mut cache = SckCachePolicy::new();
    let t0 = Instant::now();
    let wins = vec![
        ScWindowInfo {
            window_id: 1,
            pid: 100,
            bundle_id: "com.example.App".to_string(),
            app_name: "Example".to_string(),
            title: "Main".to_string(),
            frame: AxRect::new(0.0, 0.0, 800.0, 600.0),
            layer: 0,
            is_on_screen: true,
        },
        ScWindowInfo {
            window_id: 2,
            pid: 100,
            bundle_id: "com.example.App".to_string(),
            app_name: "Example".to_string(),
            title: "OffSpace".to_string(),
            frame: AxRect::new(0.0, 0.0, 600.0, 500.0),
            layer: 0,
            is_on_screen: false,
        },
    ];

    cache.store(t0, false, wins);
    // 500ms 内命中全量，且可过滤服务仅在屏查询
    let on_screen = cache
        .try_get(t0 + Duration::from_millis(200), true, false)
        .expect("cache should hit");
    assert_eq!(on_screen.len(), 1);
    assert_eq!(on_screen[0].window_id, 1);

    // 强制刷新绕过缓存
    assert!(cache
        .try_get(t0 + Duration::from_millis(100), true, true)
        .is_none());

    // 到达 500ms TTL 过期
    assert!(cache
        .try_get(t0 + SCK_CONTENT_CACHE_TTL, true, false)
        .is_none());

    // 仅在屏缓存不能满足全量查询
    cache.store(t0 + Duration::from_secs(1), true, vec![]);
    assert!(cache
        .try_get(t0 + Duration::from_millis(1100), false, false)
        .is_none());
}

#[test]
fn window_ops_resize_close_and_primary_guarded_migration() {
    let disp = AxRect::new(0.0, 0.0, 1440.0, 900.0);

    // layer > 25 拒绝缩放
    assert!(plan_window_resize(
        101,
        true,
        AxRect::new(100.0, 100.0, 400.0, 300.0),
        500,
        400,
        None,
        None,
        Some(disp),
    )
    .is_err());

    // kAXSize 不可写拒绝缩放
    assert!(plan_window_resize(
        0,
        false,
        AxRect::new(100.0, 100.0, 400.0, 300.0),
        500,
        400,
        None,
        None,
        Some(disp),
    )
    .is_err());

    // 变化 < 4pt 忽略
    assert_eq!(
        plan_window_resize(
            0,
            true,
            AxRect::new(100.0, 100.0, 400.0, 300.0),
            403,
            302,
            None,
            None,
            Some(disp),
        )
        .unwrap(),
        ResizePlan::NoOp
    );

    // 低于 160x120 强制钳制，且溢出屏幕右边/底边时先移 kAXPosition 再设 kAXSize
    let plan = plan_window_resize(
        0,
        true,
        AxRect::new(1300.0, 800.0, 200.0, 150.0),
        100,
        80,
        None,
        None,
        Some(disp),
    )
    .unwrap();
    assert_eq!(
        plan,
        ResizePlan::Apply {
            move_position_first: Some((1280.0, 780.0)),
            set_size: (
                f64::from(MIN_WINDOW_RESIZE_WIDTH),
                f64::from(MIN_WINDOW_RESIZE_HEIGHT)
            ),
        }
    );

    // 安全关窗步骤：未校验到焦点匹配时绝不包含 Cmd+W
    assert_eq!(
        plan_close_steps(false, true, false),
        vec![CloseStep::EscapePreview]
    );
    assert_eq!(
        plan_close_steps(true, false, false),
        vec![CloseStep::PressCloseButton]
    );
    assert_eq!(
        plan_close_steps(true, false, true),
        vec![CloseStep::PressCloseButton, CloseStep::CommandWIfFocused]
    );

    // 虚拟屏迁移铁律：主窗迁入失败时绝不迁任何子窗
    let mut visited = Vec::new();
    let moved_fail = migrate_app_windows_with_primary_guard(10, &[20, 30], |wid| {
        visited.push(wid);
        false
    });
    assert_eq!(moved_fail, 0);
    assert_eq!(visited, vec![10]);

    visited.clear();
    let moved_ok = migrate_app_windows_with_primary_guard(10, &[20, 30], |wid| {
        visited.push(wid);
        true
    });
    assert_eq!(moved_ok, 3);
    assert_eq!(visited, vec![10, 20, 30]);

    // 屏外超大窗口救回主屏安全区
    let (resized, (tx, ty)) =
        plan_rescue_placement(AxRect::new(5000.0, 5000.0, 2400.0, 1600.0), disp, 0);
    assert!(resized.is_some());
    assert!(tx >= 24.0 && ty >= 44.0);
}

#[cfg(target_os = "macos")]
#[test]
fn macos_sysctl_ppid_map_and_proc_pidpath_find_current_process() {
    use rc_platform_macos::window_mode::catalog::{executable_path_for_pid, snapshot_ppid_map};

    let my_pid = std::process::id() as i32;
    let map = snapshot_ppid_map();
    let ppid = map
        .get(&my_pid)
        .copied()
        .expect("current test process must exist in sysctl KERN_PROC_ALL");
    assert!(ppid > 0, "parent pid must be positive, got {ppid}");

    let exec_path = executable_path_for_pid(my_pid).expect("proc_pidpath must return path");
    assert!(!exec_path.is_empty());
}

#[test]
fn excluded_app_bundles_and_running_app_filter_reject_self_and_system_daemons() {
    for rejected in [
        "com.rabbitcontrol",
        "com.rabbitcontrol.dev",
        "com.rabbitcontrol.dockproxy.slot0",
        "com.RabbitControl.App",
        "com.apple.dock",
        "com.apple.controlcenter",
        "com.apple.WindowManager",
        "com.apple.windowmanager",
        "com.apple.notificationcenterui",
        "com.apple.SystemUIServer",
        "com.apple.Spotlight",
        "com.apple.loginwindow",
        "com.apple.ScreenSaver.Engine",
        "com.apple.wallpaper.agent",
        "com.apple.Wallpaper",
        "com.apple.universalcontrol",
        "com.apple.AccessibilityVisualsAgent",
        "com.apple.CoreLocationAgent",
        "com.apple.Siri",
        "com.apple.TextInputMenuAgent",
        "com.apple.TextInputSwitcher",
        "com.apple.OSDUIHelper",
        "com.apple.ViewBridgeAuxiliary",
        "com.apple.screencaptureui",
        "com.apple.SecurityAgent",
        "com.apple.UserNotificationCenter",
        "com.apple.wifi.WiFiAgent",
        "com.apple.AirPlayUIAgent",
        "com.apple.ControlStrip",
        "com.apple.inputmethod.SCIM",
        "com.sogou.inputmethod.sogou",
    ] {
        assert!(
            is_excluded_app_bundle(rejected),
            "expected bundle to be excluded: {rejected}"
        );
    }

    for accepted in [
        "com.apple.finder",
        "com.apple.Terminal",
        "com.google.Chrome",
        "com.tencent.xinWeChat",
    ] {
        assert!(
            !is_excluded_app_bundle(accepted),
            "expected user app bundle to be accepted: {accepted}"
        );
    }

    let make_app = |pid: i32, bundle_id: &str, is_regular: bool| RunningAppSnapshot {
        pid,
        bundle_id: bundle_id.to_string(),
        localized_name: bundle_id.to_string(),
        bundle_path: None,
        is_hidden: false,
        is_regular,
    };

    // 自身 PID、系统 PID、RabbitControl 与 Dock 均必须被拒
    assert!(!should_include_running_app(
        &make_app(1, "com.apple.finder", true),
        999,
        1
    ));
    assert!(!should_include_running_app(
        &make_app(999, "com.apple.finder", true),
        999,
        1
    ));
    assert!(!should_include_running_app(
        &make_app(500, "com.rabbitcontrol.dev", true),
        999,
        2
    ));
    assert!(!should_include_running_app(
        &make_app(501, "com.apple.dock", false),
        999,
        2
    ));

    // 非 regular：拒绝所有 com.apple.* 辅助进程（即使有窗口），仅放行有窗口的第三方应用
    assert!(!should_include_running_app(
        &make_app(502, "com.apple.SomeSystemHelper", false),
        999,
        3
    ));
    assert!(!should_include_running_app(
        &make_app(503, "com.example.MenuBarTool", false),
        999,
        0
    ));
    assert!(should_include_running_app(
        &make_app(504, "com.example.MenuBarTool", false),
        999,
        1
    ));

    // 常规用户应用（含 Finder/Terminal/Chrome/WeChat）放行
    assert!(should_include_running_app(
        &make_app(505, "com.apple.finder", true),
        999,
        0
    ));
    assert!(should_include_running_app(
        &make_app(506, "com.tencent.xinWeChat", true),
        999,
        1
    ));
}
