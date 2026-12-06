use super::labels::{
    parse_session_window_sid_fast, resolve_command_session_id_from_label, WindowLabel,
};
use super::{
    compute_cascaded_window_origin, compute_fit_session_window_size,
    compute_optimal_main_window_size, ToolWindow, SESSION_TOOLBAR_HEIGHT,
};

fn assert_stage_aspect_matches(win_w: f64, win_h: f64, video_w: u32, video_h: u32) {
    let stage_w = win_w;
    let stage_h = win_h - SESSION_TOOLBAR_HEIGHT;
    assert!(stage_h > 0.0, "stage_h 应大于 0: win=({win_w}, {win_h})");
    let aspect = f64::from(video_w) / f64::from(video_h);
    let err_w = (stage_w - stage_h * aspect).abs();
    let err_h = (stage_h - stage_w / aspect).abs();
    assert!(
        err_w < 1.5 && err_h < 1.5,
        "黑边误差过大: win=({win_w}, {win_h}), stage=({stage_w}, {stage_h}), video={video_w}x{video_h}, err_w={err_w:.3}, err_h={err_h:.3}"
    );
}

#[test]
fn parse_accepts_all_known_kinds() {
    for (raw, expected) in [
        ("settings", ToolWindow::Settings),
        ("transfer", ToolWindow::Transfer),
        ("terminal", ToolWindow::Terminal),
        ("portmap", ToolWindow::PortMap),
        ("session", ToolWindow::Session),
    ] {
        assert_eq!(ToolWindow::parse(raw), Some(expected), "kind={raw}");
    }
}

#[test]
fn parse_rejects_unknown_kind() {
    assert_eq!(ToolWindow::parse(""), None);
    assert_eq!(ToolWindow::parse("settings "), None);
    assert_eq!(ToolWindow::parse("unknown"), None);
}

#[test]
fn terminal_window_title_and_geometry_match_manager_spec() {
    let wl = WindowLabel::Terminal(1);
    assert_eq!(wl.format_title(""), "终端远控");
    assert_eq!(wl.format_title("Studio Mac"), "终端远控 · Studio Mac");
    assert_eq!(wl.geometry(), (960.0, 640.0, 680.0, 460.0, true));
}

#[test]
fn session_window_title_and_format_match_spec() {
    let wl = WindowLabel::Session(1);
    assert_eq!(wl.format_title(""), "远程桌面");
    assert_eq!(wl.format_title("Studio Mac"), "Studio Mac — 显示屏1");
    assert_eq!(wl.format_title("  MacBook Pro  "), "MacBook Pro — 显示屏1");
    assert_eq!(wl.format_title("   "), "远程桌面");
}

#[test]
fn window_labels_and_urls_are_unique() {
    let all = [
        WindowLabel::Settings,
        WindowLabel::Transfer(7),
        WindowLabel::Terminal(7),
        WindowLabel::PortMap(7),
        WindowLabel::Session(7),
    ];
    for i in 0..all.len() {
        for j in (i + 1)..all.len() {
            assert_ne!(
                all[i].to_label_string(),
                all[j].to_label_string(),
                "label 重复"
            );
            assert_ne!(all[i].url(false), all[j].url(false), "url 重复");
        }
    }
}

#[test]
fn settings_window_is_fixed_size() {
    let (w, h, min_w, min_h, resizable) = WindowLabel::Settings.geometry();
    assert!(!resizable, "设置窗口不可调整大小");
    assert_eq!(
        (w, h),
        (min_w, min_h),
        "固定尺寸窗口的默认尺寸应等于最小尺寸"
    );
    assert_eq!((w, h), (660.0, 640.0));
}

#[test]
fn resizable_windows_have_min_not_exceeding_default() {
    for wl in [
        WindowLabel::Transfer(1),
        WindowLabel::Terminal(1),
        WindowLabel::PortMap(1),
        WindowLabel::Session(1),
    ] {
        let (w, h, min_w, min_h, resizable) = wl.geometry();
        assert!(resizable, "{wl:?} 应可调整大小");
        assert!(min_w <= w && min_h <= h, "{wl:?} 最小尺寸不得超过默认尺寸");
    }
}

#[test]
fn session_window_url_reflects_watch_only_flag() {
    assert_eq!(WindowLabel::Session(42).url(false), "session.html?sid=42");
    assert_eq!(
        WindowLabel::Session(42).url(true),
        "session.html?sid=42&watch=1"
    );
}

#[test]
fn session_window_enables_transparency_for_metal_underlay() {
    assert!(WindowLabel::Session(1).is_transparent());
    for wl in [
        WindowLabel::Settings,
        WindowLabel::Transfer(1),
        WindowLabel::Terminal(1),
        WindowLabel::PortMap(1),
    ] {
        assert!(!wl.is_transparent(), "{wl:?} 不应开启透明窗口");
    }
}

#[test]
fn session_window_geometry_matches_adaptive_defaults() {
    let (w, h, min_w, min_h, resizable) = WindowLabel::Session(1).geometry();
    assert_eq!(
        (w, h, min_w, min_h, resizable),
        (1160.0, 760.0, 640.0, 440.0, true)
    );
}

#[test]
fn optimal_main_window_size_adapts_across_monitors() {
    // 标准笔记本 / 1080p：目标 1000×660 且不超过 78%
    for (mw, mh) in [(1440.0, 900.0), (1512.0, 982.0), (1920.0, 1080.0)] {
        let (w, h) = compute_optimal_main_window_size(mw, mh);
        assert_eq!((w, h), (1000.0, 660.0), "monitor={mw}x{mh}");
        assert!(w <= mw * 0.78 && h <= mh * 0.78);
    }

    // 2K / 4K 大屏：小幅提升至 1120×720，克制不过大
    for (mw, mh) in [(2560.0, 1440.0), (3840.0, 2160.0)] {
        let (w, h) = compute_optimal_main_window_size(mw, mh);
        assert_eq!((w, h), (1120.0, 720.0), "monitor={mw}x{mh}");
    }

    // 紧凑屏（1280×720 / 1366×768）：<= 82%×80%，保底 >= 820×540
    for (mw, mh) in [(1280.0, 720.0), (1366.0, 768.0)] {
        let (w, h) = compute_optimal_main_window_size(mw, mh);
        assert!(w >= 820.0 && w <= mw * 0.82, "monitor={mw}x{mh}, w={w}");
        assert!(h >= 540.0 && h <= mh * 0.80, "monitor={mw}x{mh}, h={h}");
    }

    // 超小显示器：绝不超过显示器自身尺寸
    let (w, h) = compute_optimal_main_window_size(700.0, 500.0);
    assert!(w <= 700.0 && h <= 500.0, "tiny monitor got ({w}, {h})");

    // 异常值安全回退 1000×660
    for (mw, mh) in [
        (0.0, 900.0),
        (1512.0, -10.0),
        (f64::NAN, 982.0),
        (f64::INFINITY, 982.0),
    ] {
        assert_eq!(
            compute_optimal_main_window_size(mw, mh),
            (1000.0, 660.0),
            "invalid monitor={mw}x{mh}"
        );
    }
}

#[test]
fn fit_session_initial_mbp14_exact_zero_black_bars() {
    let (w, h) =
        compute_fit_session_window_size(1512, 982, 1512.0, 982.0, None, SESSION_TOOLBAR_HEIGHT);
    assert_eq!((w, h), (1166.0, 805.0));
    assert_stage_aspect_matches(w, h, 1512, 982);
}

#[test]
fn fit_session_initial_across_aspects_and_monitors() {
    let cases = [
        // 16:9 跨不同显示器
        (1920, 1080, 1512.0, 982.0),
        (1920, 1080, 1920.0, 1080.0),
        (1920, 1080, 1280.0, 720.0),
        // 21:9 超宽屏
        (2560, 1080, 1512.0, 982.0),
        (2560, 1080, 1280.0, 720.0),
        (2560, 1080, 2560.0, 1440.0),
        // 4K 视频在 4K 与笔记本屏幕
        (3840, 2160, 3840.0, 2160.0),
        (3840, 2160, 1512.0, 982.0),
        // 小分辨率视频（需放大以满足 min_h=440）
        (640, 360, 1512.0, 982.0),
    ];

    for (vw, vh, mw, mh) in cases {
        let (w, h) = compute_fit_session_window_size(vw, vh, mw, mh, None, SESSION_TOOLBAR_HEIGHT);
        assert!(
            w >= 640.0 && w <= mw * 0.88,
            "case={vw}x{vh} on {mw}x{mh}, w={w}"
        );
        assert!(
            h >= 440.0 && h <= mh * 0.86,
            "case={vw}x{vh} on {mw}x{mh}, h={h}"
        );
        assert_stage_aspect_matches(w, h, vw, vh);

        // 幂等性：再次执行「一键消除黑边」不应漂移
        let (w2, h2) =
            compute_fit_session_window_size(vw, vh, mw, mh, Some((w, h)), SESSION_TOOLBAR_HEIGHT);
        assert_eq!(
            (w2, h2),
            (w, h),
            "repeat fit drifted for {vw}x{vh} on {mw}x{mh}"
        );
    }
}

#[test]
fn fit_session_eliminates_pillarbox_black_bars() {
    // 1512×982 视频放在过宽的 1280×748 窗口（stage=1280×700，左右有黑边）
    let (w, h) = compute_fit_session_window_size(
        1512,
        982,
        1512.0,
        982.0,
        Some((1280.0, 748.0)),
        SESSION_TOOLBAR_HEIGHT,
    );
    // 应保留高度 748，收窄宽度至 ~1078
    assert_eq!(h, 748.0);
    assert!((w - 1078.0).abs() <= 1.0, "got w={w}");
    assert_stage_aspect_matches(w, h, 1512, 982);
}

#[test]
fn fit_session_pillarbox_below_min_width_grows_height() {
    // 4:3 视频在矮宽窗口 900×448（stage_h=400，400*4/3=533 < min_w=640）
    let (w, h) = compute_fit_session_window_size(
        1600,
        1200,
        1920.0,
        1080.0,
        Some((900.0, 448.0)),
        SESSION_TOOLBAR_HEIGHT,
    );
    assert!(w >= 640.0, "w={w} 低于最小宽度");
    assert!(h > 448.0 && h <= 1080.0 * 0.86, "h={h} 应增大以保最小宽度");
    assert_stage_aspect_matches(w, h, 1600, 1200);
}

#[test]
fn fit_session_eliminates_letterbox_black_bars() {
    // 16:9 视频放在过高的 960×780 窗口（stage=960×732，上下有黑边）
    let (w, h) = compute_fit_session_window_size(
        1920,
        1080,
        1920.0,
        1080.0,
        Some((960.0, 780.0)),
        SESSION_TOOLBAR_HEIGHT,
    );
    // 应保持宽 ~960，收窄高度至 960/(16/9)+48 = 588
    assert!((w - 960.0).abs() <= 1.0, "got w={w}");
    assert_eq!(h, 588.0);
    assert_stage_aspect_matches(w, h, 1920, 1080);
}

#[test]
fn fit_session_letterbox_below_min_height_grows_width() {
    // 21:9 视频在窄高窗口 700×640（700/2.37+48 = 343 < min_h=440）
    let (w, h) = compute_fit_session_window_size(
        2560,
        1080,
        1920.0,
        1080.0,
        Some((700.0, 640.0)),
        SESSION_TOOLBAR_HEIGHT,
    );
    assert!(h >= 440.0, "h={h} 低于最小高度");
    assert!(w > 700.0 && w <= 1920.0 * 0.88, "w={w} 应增大以保最小高度");
    assert_stage_aspect_matches(w, h, 2560, 1080);
}

#[test]
fn fit_session_reclamps_oversized_current_window_preserving_aspect() {
    let (w, h) = compute_fit_session_window_size(
        1920,
        1080,
        1280.0,
        720.0,
        Some((2400.0, 1600.0)),
        SESSION_TOOLBAR_HEIGHT,
    );
    assert!(w <= 1280.0 * 0.88 && h <= 720.0 * 0.86, "({w}, {h})");
    assert_stage_aspect_matches(w, h, 1920, 1080);
}

#[test]
fn fit_session_handles_invalid_inputs_safely() {
    let (w, h) = compute_fit_session_window_size(0, 0, 1512.0, 982.0, None, SESSION_TOOLBAR_HEIGHT);
    assert!(w.is_finite() && h.is_finite() && w >= 640.0 && h >= 440.0);

    let (w2, h2) = compute_fit_session_window_size(
        1920,
        1080,
        f64::NAN,
        -1.0,
        Some((f64::INFINITY, 0.0)),
        f64::NAN,
    );
    assert!(w2.is_finite() && h2.is_finite() && w2 >= 640.0 && h2 >= 440.0);
    assert_stage_aspect_matches(w2, h2, 1920, 1080);
}

#[test]
fn child_window_sets_distinguish_settings_from_remote_tools() {
    assert!(!WindowLabel::Settings.is_session_or_tool());
    assert!(WindowLabel::Settings.is_auxiliary());
    for wl in [
        WindowLabel::Session(1),
        WindowLabel::Transfer(2),
        WindowLabel::Terminal(3),
        WindowLabel::PortMap(4),
    ] {
        assert!(wl.is_session_or_tool());
        assert!(wl.is_auxiliary());
        let s = wl.to_label_string();
        assert_eq!(WindowLabel::parse(&s), Some(wl));
    }
    assert!(!WindowLabel::Main.is_auxiliary());
    assert_eq!(WindowLabel::parse("session-0"), None);
    assert_eq!(WindowLabel::parse("session-abc"), None);
    assert_eq!(WindowLabel::parse("controlled"), None);
    assert_eq!(parse_session_window_sid_fast("session-9"), Some(9));
    assert_eq!(parse_session_window_sid_fast("terminal-9"), None);
}

#[test]
fn resolve_command_session_id_enforces_window_authority_and_cascade_clamping() {
    assert_eq!(
        resolve_command_session_id_from_label("session-5", None),
        Ok(5)
    );
    assert_eq!(
        resolve_command_session_id_from_label("terminal-5", Some(5)),
        Ok(5)
    );
    // 跨窗越权访问其他会话必须 fail-closed 拒绝。
    assert!(resolve_command_session_id_from_label("session-5", Some(6)).is_err());
    assert!(resolve_command_session_id_from_label("transfer-5", Some(9)).is_err());
    // 主窗必须显式传非零 sid。
    assert_eq!(
        resolve_command_session_id_from_label("main", Some(3)),
        Ok(3)
    );
    assert!(resolve_command_session_id_from_label("main", None).is_err());
    assert!(resolve_command_session_id_from_label("main", Some(0)).is_err());

    // P2-1：多路 S1 窗口级联偏移并钳制在显示器边界内。
    let (x0, y0) =
        compute_cascaded_window_origin(100.0, 100.0, 800.0, 600.0, 0.0, 0.0, 1440.0, 900.0, 0);
    let (x1, y1) =
        compute_cascaded_window_origin(100.0, 100.0, 800.0, 600.0, 0.0, 0.0, 1440.0, 900.0, 1);
    assert_eq!((x0, y0), (100.0, 100.0));
    assert_eq!((x1, y1), (128.0, 128.0));
    let (xc, yc) =
        compute_cascaded_window_origin(700.0, 400.0, 800.0, 600.0, 0.0, 0.0, 1440.0, 900.0, 3);
    assert!(xc + 800.0 <= 1440.0 && yc + 600.0 <= 900.0);
}
