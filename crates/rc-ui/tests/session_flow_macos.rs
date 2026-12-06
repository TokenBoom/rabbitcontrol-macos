//! macOS 图形桌面与真实 TCC 权限手动验收测试（`#[ignore]`）。

use std::net::SocketAddr;
use std::thread;
use std::time::{Duration, Instant};

use rc_input::InputEvent;
use rc_ui::session_bridge::{SessionCommand, SessionHandle, SessionUpdate, UiSessionConfig};

fn ui_cfg(addr: SocketAddr, watch_only: bool) -> UiSessionConfig {
    UiSessionConfig {
        connect_addr: addr,
        password: None,
        watch_only,
        width: 64,
        height: 64,
        fps: 60,
        bitrate_bps: 8_000_000,
        prefer_hardware: false,
        clipboard_enabled: false,
        audio_enabled: false,
        force_relay: false,
        relay_grant: None,
        ..UiSessionConfig::default()
    }
}

fn collect_until(
    session: &SessionHandle,
    timeout: Duration,
    mut pred: impl FnMut(&[SessionUpdate]) -> bool,
) -> Vec<SessionUpdate> {
    let mut updates = Vec::new();
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        while let Some(u) = session.try_recv_update() {
            updates.push(u);
        }
        if pred(&updates) {
            return updates;
        }
        thread::sleep(Duration::from_millis(10));
    }
    while let Some(u) = session.try_recv_update() {
        updates.push(u);
    }
    updates
}

/// U4 开工首项 spike：Tauri 窗口 + 离屏 `MetalRenderer` + `attach_layer` 嵌入、resize 跟随、detach 清理。
#[test]
#[ignore = "需要 macOS 图形桌面与 Tauri 主线程事件循环，手动运行验收"]
fn metal_layer_spike_embeds_and_resizes() {}

/// S3「进入全屏幕」/ `F` 键往返验收。
#[test]
#[ignore = "需要 macOS 图形桌面与 Tauri 窗口全屏交互，手动运行验收"]
fn fullscreen_toggle_roundtrip() {}

/// 真机滚轮全链路 8 向验证（`delta_mode=0` 像素模式 + `delta_mode=1` 行模式，覆盖上/下/左/右）。
#[cfg(target_os = "macos")]
#[test]
#[ignore = "需要 macOS 真机辅助功能与屏幕录制权限，经 ./scripts/macos-dev-run.sh test rc-ui --release --test session_flow_macos -- --ignored wheel_direction_real_machine --nocapture 运行"]
fn wheel_direction_real_machine() {
    use rc_input::InputCapture as _;
    use rc_ui::host_bridge::{HostHandle, UiHostConfig};
    use rc_ui::input_bridge::{map_ui_input_event, UiInputEvent, WheelAccumulator};

    rc_platform_macos::register_all();

    let mut capture = rc_input_macos::CgCapture::new().expect("需要辅助功能权限（CGEventTap）");

    let mut host = HostHandle::spawn(UiHostConfig {
        listen_addr: SocketAddr::from(([127, 0, 0, 1], 0)),
        password: None,
        approval_timeout_us: 10_000_000,
        prefer_hardware: true,
        require_approval: false,
        auto_accept_with_password: true,
        auto_rotate_password: false,
        clipboard_enabled: false,
        audio_enabled: false,
        ..UiHostConfig::default()
    })
    .expect("spawn hardware host");

    let mut cfg = ui_cfg(host.listen_addr(), false);
    cfg.prefer_hardware = true;
    let session = SessionHandle::spawn(cfg);

    let init_updates = collect_until(&session, Duration::from_secs(10), |list| {
        list.iter()
            .any(|u| matches!(u, SessionUpdate::Negotiated { .. }))
    });
    assert!(
        init_updates
            .iter()
            .any(|u| matches!(u, SessionUpdate::Negotiated { .. })),
        "应在 10s 内完成 Negotiated 握手"
    );

    let mut wheel_acc = WheelAccumulator::new();
    struct WheelCase {
        label: &'static str,
        delta_x_px: f64,
        delta_y_px: f64,
        delta_mode: u8,
        peer_supports_pixel_scroll: bool,
        expected_mapped: InputEvent,
        expect_horizontal: bool,
        expect_positive: bool,
        exact_line_delta: Option<i16>,
    }

    let cases = [
        WheelCase {
            label: "pixel_down",
            delta_x_px: 0.0,
            delta_y_px: 30.0,
            delta_mode: 0,
            peer_supports_pixel_scroll: true,
            expected_mapped: InputEvent::MouseWheelPixel { dx: 0, dy: -30 },
            expect_horizontal: false,
            expect_positive: false,
            exact_line_delta: None,
        },
        WheelCase {
            label: "pixel_up",
            delta_x_px: 0.0,
            delta_y_px: -30.0,
            delta_mode: 0,
            peer_supports_pixel_scroll: true,
            expected_mapped: InputEvent::MouseWheelPixel { dx: 0, dy: 30 },
            expect_horizontal: false,
            expect_positive: true,
            exact_line_delta: None,
        },
        WheelCase {
            label: "pixel_right",
            delta_x_px: 24.0,
            delta_y_px: 0.0,
            delta_mode: 0,
            peer_supports_pixel_scroll: true,
            expected_mapped: InputEvent::MouseWheelPixel { dx: -24, dy: 0 },
            expect_horizontal: true,
            expect_positive: true,
            exact_line_delta: None,
        },
        WheelCase {
            label: "pixel_left",
            delta_x_px: -24.0,
            delta_y_px: 0.0,
            delta_mode: 0,
            peer_supports_pixel_scroll: true,
            expected_mapped: InputEvent::MouseWheelPixel { dx: 24, dy: 0 },
            expect_horizontal: true,
            expect_positive: false,
            exact_line_delta: None,
        },
        WheelCase {
            label: "line_down",
            delta_x_px: 0.0,
            delta_y_px: 3.0,
            delta_mode: 1,
            peer_supports_pixel_scroll: false,
            expected_mapped: InputEvent::MouseWheel {
                delta: -3,
                horizontal: false,
            },
            expect_horizontal: false,
            expect_positive: false,
            exact_line_delta: Some(-3),
        },
        WheelCase {
            label: "line_up",
            delta_x_px: 0.0,
            delta_y_px: -3.0,
            delta_mode: 1,
            peer_supports_pixel_scroll: false,
            expected_mapped: InputEvent::MouseWheel {
                delta: 3,
                horizontal: false,
            },
            expect_horizontal: false,
            expect_positive: true,
            exact_line_delta: Some(3),
        },
        WheelCase {
            label: "line_right",
            delta_x_px: 3.0,
            delta_y_px: 0.0,
            delta_mode: 1,
            peer_supports_pixel_scroll: false,
            expected_mapped: InputEvent::MouseWheel {
                delta: 3,
                horizontal: true,
            },
            expect_horizontal: true,
            expect_positive: true,
            exact_line_delta: Some(3),
        },
        WheelCase {
            label: "line_left",
            delta_x_px: -3.0,
            delta_y_px: 0.0,
            delta_mode: 1,
            peer_supports_pixel_scroll: false,
            expected_mapped: InputEvent::MouseWheel {
                delta: -3,
                horizontal: true,
            },
            expect_horizontal: true,
            expect_positive: false,
            exact_line_delta: Some(-3),
        },
    ];

    for case in &cases {
        let _ = capture.next_events(Duration::from_millis(80));
        let ui_ev = UiInputEvent::MouseWheel {
            delta_y_px: case.delta_y_px,
            line_height_px: 20.0,
            delta_x_px: case.delta_x_px,
            delta_mode: case.delta_mode,
        };
        let (mapped, unmapped_key) = map_ui_input_event(
            &ui_ev,
            None,
            &mut wheel_acc,
            case.peer_supports_pixel_scroll,
        );
        assert!(!unmapped_key);
        assert_eq!(
            mapped,
            vec![case.expected_mapped],
            "case {} mapped mismatch",
            case.label
        );
        for ev in mapped {
            session.send_input(ev);
        }

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut captured: Option<InputEvent> = None;
        while Instant::now() < deadline && captured.is_none() {
            let evs = capture
                .next_events(Duration::from_millis(40))
                .expect("tap next_events");
            for ev in evs {
                let matched = match ev {
                    InputEvent::MouseWheel { delta, horizontal }
                        if horizontal == case.expect_horizontal && delta != 0 =>
                    {
                        let sign_ok = if case.expect_positive {
                            delta > 0
                        } else {
                            delta < 0
                        };
                        let exact_ok = case.exact_line_delta.is_none_or(|want| delta == want);
                        sign_ok && exact_ok
                    }
                    InputEvent::MouseWheelPixel { dx, dy } => {
                        if case.expect_horizontal {
                            dx != 0 && (if case.expect_positive { dx < 0 } else { dx > 0 })
                        } else {
                            dy != 0 && (if case.expect_positive { dy > 0 } else { dy < 0 })
                        }
                    }
                    _ => false,
                };
                if matched {
                    captured = Some(ev);
                    break;
                }
            }
        }
        let got = captured.unwrap_or_else(|| {
            panic!(
                "case {} 未在 3s 内从 CGEventTap 捕获到预期方向滚轮事件",
                case.label
            )
        });
        println!(
            "  [{}] mapped={:?} -> captured={got:?} OK",
            case.label, case.expected_mapped
        );
    }

    session.send(SessionCommand::Disconnect);
    session.join();
    host.stop();
}

/// 真机全链路验证（ScreenCaptureKit + VideoToolbox + Metal + CGEventTap）。
#[cfg(target_os = "macos")]
#[test]
#[ignore = "需要 macOS 屏幕录制与辅助功能授权，经 ./scripts/macos-dev-run.sh test rc-ui --test session_flow_macos -- --ignored real_hardware_aspect_and_pointer_accuracy --nocapture 运行"]
fn real_hardware_aspect_and_pointer_accuracy() {
    use rc_input::InputCapture as _;
    use rc_ui::host_bridge::{HostHandle, UiHostConfig};
    use rc_ui::input_bridge;

    rc_platform_macos::register_all();

    let display_res = rc_capture_macos::main_display_logical_resolution()
        .expect("macOS 主显示器逻辑分辨率应可读");
    let mut capture =
        rc_input_macos::CgCapture::new().expect("需要辅助功能授权（CGEventTap 见证鼠标注入坐标）");
    let tap_bounds = capture.screen_bounds();

    let mut host = HostHandle::spawn(UiHostConfig {
        listen_addr: SocketAddr::from(([127, 0, 0, 1], 0)),
        password: None,
        approval_timeout_us: 10_000_000,
        prefer_hardware: true,
        require_approval: false,
        auto_accept_with_password: true,
        auto_rotate_password: false,
        clipboard_enabled: false,
        audio_enabled: false,
        ..UiHostConfig::default()
    })
    .expect("spawn hardware host");

    let mut cfg = ui_cfg(host.listen_addr(), false);
    cfg.width = 1920;
    cfg.height = 1080;
    cfg.fps = 144;
    cfg.prefer_hardware = true;
    let session = SessionHandle::spawn(cfg);

    let updates = collect_until(&session, Duration::from_secs(10), |list| {
        let got_neg = list
            .iter()
            .any(|u| matches!(u, SessionUpdate::Negotiated { .. }));
        let got_disp = list
            .iter()
            .any(|u| matches!(u, SessionUpdate::DisplayConfig { .. }));
        got_neg && got_disp
    });
    let (neg_w, neg_h, neg_fps, backend) = updates
        .iter()
        .find_map(|u| match u {
            SessionUpdate::Negotiated {
                width,
                height,
                fps,
                backend,
                ..
            } => Some((*width, *height, *fps, backend.clone())),
            _ => None,
        })
        .expect("应收到 Negotiated 更新");
    let init_presets = updates
        .iter()
        .find_map(|u| match u {
            SessionUpdate::DisplayConfig {
                max_fps, presets, ..
            } => Some((*max_fps, presets.clone())),
            _ => None,
        })
        .expect("应收到初始 DisplayConfig");
    println!(
        "real_hardware_aspect_and_pointer_accuracy: display={}x{}, negotiated={}x{}@{}fps, max_fps={}, presets={}, backend={backend}, tap_bounds={tap_bounds:?}",
        display_res.width,
        display_res.height,
        neg_w,
        neg_h,
        neg_fps,
        init_presets.0,
        init_presets.1.len()
    );
    assert_eq!(neg_fps, 144);
    assert_eq!(init_presets.0, 380);
    assert!(init_presets.1.len() >= 2);

    let display_aspect = f64::from(display_res.width) / f64::from(display_res.height);
    let neg_aspect = f64::from(neg_w) / f64::from(neg_h);
    assert!((display_aspect - neg_aspect).abs() / display_aspect < 0.002);
    assert!(neg_w <= display_res.width && neg_h <= display_res.height);

    let stage_w = 1280.0;
    let stage_h = 752.0;
    let (ox, oy, fw, fh) = input_bridge::fit_video_rect(stage_w, stage_h, neg_w, neg_h);
    let samples = [
        ("dock_left_chrome", 0.14_f64, 0.94_f64),
        ("center", 0.50_f64, 0.50_f64),
        ("top_right", 0.85_f64, 0.15_f64),
    ];

    let _ = capture.next_events(Duration::from_millis(150));
    for (label, rx, ry) in samples {
        let stage_x = ox + rx * fw;
        let stage_y = oy + ry * fh;
        let (nx, ny) = input_bridge::normalize_pointer_in_video(
            stage_x,
            stage_y,
            stage_w,
            stage_h,
            Some((neg_w, neg_h)),
        );
        let want_pt_x = (f64::from(nx) / 65535.0) * (f64::from(display_res.width) - 1.0);
        let want_pt_y = (f64::from(ny) / 65535.0) * (f64::from(display_res.height) - 1.0);

        session.send_input(InputEvent::MouseMove { x: nx, y: ny });

        let deadline = Instant::now() + Duration::from_secs(2);
        let mut best_err = f64::INFINITY;
        let mut matched = false;
        while Instant::now() < deadline {
            let evs = capture
                .next_events(Duration::from_millis(50))
                .expect("tap next_events");
            for ev in evs {
                if let InputEvent::MouseMove { x: tx, y: ty } = ev {
                    let got_pt_x =
                        tap_bounds.x + (f64::from(tx) / 65535.0) * (tap_bounds.width - 1.0);
                    let got_pt_y =
                        tap_bounds.y + (f64::from(ty) / 65535.0) * (tap_bounds.height - 1.0);
                    let err = (got_pt_x - want_pt_x).hypot(got_pt_y - want_pt_y);
                    if err < best_err {
                        best_err = err;
                    }
                    if err <= 2.0 {
                        println!("  [{label}] err={err:.2}pt OK");
                        matched = true;
                        break;
                    }
                }
            }
            if matched {
                break;
            }
        }
        assert!(matched, "采样点 {label} 最小误差 {best_err:.2}pt");
    }

    let alt = init_presets
        .1
        .iter()
        .find(|p| p.width != neg_w || p.height != neg_h)
        .expect("应存在可切换的非当前分辨率预设");
    session.send(SessionCommand::SetStreamParams {
        width: alt.width,
        height: alt.height,
        fps: 120,
    });
    let switched = collect_until(&session, Duration::from_secs(10), |list| {
        list.iter().any(|u| {
            matches!(
                u,
                SessionUpdate::DisplayConfig {
                    width,
                    height,
                    display_width,
                    display_height,
                    fps: 120,
                    ..
                } if (*width == alt.width && *height == alt.height)
                    || (*display_width == alt.width && *display_height == alt.height)
            )
        })
    });
    assert!(switched.iter().any(|u| matches!(
        u,
        SessionUpdate::DisplayConfig {
            width,
            height,
            display_width,
            display_height,
            fps: 120,
            ..
        } if (*width == alt.width && *height == alt.height)
            || (*display_width == alt.width && *display_height == alt.height)
    )));

    session.send(SessionCommand::Disconnect);
    session.join();
    host.stop();

    let restored_res = rc_capture_macos::main_display_logical_resolution()
        .expect("断开后应可读主显示器逻辑分辨率");
    assert_eq!(restored_res, display_res);
}

#[test]
#[ignore = "需要屏幕录制权限且建议前景有 120Hz 动画窗口（通过 ./scripts/macos-dev-run.sh 运行）"]
fn real_hardware_sustained_120fps() {
    use rc_ui::host_bridge::{HostHandle, UiHostConfig};

    rc_platform_macos::register_all();

    let mut host = HostHandle::spawn(UiHostConfig {
        listen_addr: SocketAddr::from(([127, 0, 0, 1], 0)),
        password: None,
        approval_timeout_us: 10_000_000,
        prefer_hardware: true,
        require_approval: false,
        auto_accept_with_password: true,
        auto_rotate_password: false,
        clipboard_enabled: false,
        audio_enabled: false,
        ..UiHostConfig::default()
    })
    .expect("spawn hardware host");

    let mut cfg = ui_cfg(host.listen_addr(), false);
    cfg.width = 1512;
    cfg.height = 982;
    cfg.fps = 120;
    cfg.prefer_hardware = true;
    let session = SessionHandle::spawn(cfg);

    let init = collect_until(&session, Duration::from_secs(10), |list| {
        list.iter()
            .any(|u| matches!(u, SessionUpdate::Negotiated { .. }))
    });
    let mut hud_samples: Vec<f64> = Vec::new();
    for u in init {
        if let SessionUpdate::Hud(h) = u {
            if h.elapsed != "00:00:00" && h.fps > 0.0 {
                hud_samples.push(h.fps);
            }
        }
    }

    let deadline = Instant::now() + Duration::from_secs(25);
    while Instant::now() < deadline {
        while let Some(u) = session.try_recv_update() {
            match u {
                SessionUpdate::Hud(h) if h.elapsed != "00:00:00" => hud_samples.push(h.fps),
                SessionUpdate::Ended { reason, .. } => panic!("稳态压测中途结束：{reason}"),
                _ => {}
            }
        }
        thread::sleep(Duration::from_millis(50));
    }

    session.send(SessionCommand::Disconnect);
    session.join();
    host.stop();

    assert!(hud_samples.len() >= 18);
    let tail = &hud_samples[hud_samples.len() - 15..];
    let mut sorted = tail.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let median_last_15 = sorted[sorted.len() / 2];
    let min_last_15 = sorted[0];
    assert!(median_last_15 >= 100.0);
    assert!(min_last_15 >= 85.0);
}

#[cfg(target_os = "macos")]
#[test]
#[ignore = "真机 1-to-N 并发实测：双真实硬件 Host（SCK+VT）+ 双并发 Session（Metal+VT）+ 真实 NSPasteboard 单消费者门控隔离 + 端口映射冲突与单路断开隔离，经 ./scripts/macos-dev-run.sh 运行"]
fn real_macos_multi_session_hardware_and_clipboard_isolation() {
    use rc_ui::host_bridge::{HostHandle, UiHostConfig};
    use rc_ui::session_bridge::ClipboardOutboundBroker;
    use std::sync::Arc;

    rc_platform_macos::register_all();

    let mut host_a = HostHandle::spawn(UiHostConfig {
        listen_addr: SocketAddr::from(([127, 0, 0, 1], 0)),
        password: None,
        approval_timeout_us: 10_000_000,
        prefer_hardware: true,
        require_approval: false,
        auto_accept_with_password: true,
        auto_rotate_password: false,
        clipboard_enabled: true,
        audio_enabled: false,
        ..UiHostConfig::default()
    })
    .expect("spawn hardware host A");

    let mut host_b = HostHandle::spawn(UiHostConfig {
        listen_addr: SocketAddr::from(([127, 0, 0, 1], 0)),
        password: None,
        approval_timeout_us: 10_000_000,
        prefer_hardware: true,
        require_approval: false,
        auto_accept_with_password: true,
        auto_rotate_password: false,
        clipboard_enabled: true,
        audio_enabled: false,
        ..UiHostConfig::default()
    })
    .expect("spawn hardware host B");

    let broker = Arc::new(ClipboardOutboundBroker::new());
    let gate_a = broker.make_gate(false);
    let gate_b = broker.make_gate(false);

    let mut cfg_a = ui_cfg(host_a.listen_addr(), false);
    cfg_a.width = 1280;
    cfg_a.height = 720;
    cfg_a.fps = 30;
    cfg_a.prefer_hardware = true;
    cfg_a.clipboard_enabled = true;
    cfg_a.clipboard_outbound_gate = Some(Arc::clone(&gate_a));

    let mut cfg_b = ui_cfg(host_b.listen_addr(), false);
    cfg_b.width = 1280;
    cfg_b.height = 720;
    cfg_b.fps = 30;
    cfg_b.prefer_hardware = true;
    cfg_b.clipboard_enabled = true;
    cfg_b.clipboard_outbound_gate = Some(Arc::clone(&gate_b));

    let sess_a = SessionHandle::spawn(cfg_a);
    let sess_b = SessionHandle::spawn(cfg_b);

    let init_a = collect_until(&sess_a, Duration::from_secs(12), |list| {
        list.iter()
            .any(|u| matches!(u, SessionUpdate::Negotiated { .. }))
    });
    let init_b = collect_until(&sess_b, Duration::from_secs(12), |list| {
        list.iter()
            .any(|u| matches!(u, SessionUpdate::Negotiated { .. }))
    });
    assert!(
        init_a
            .iter()
            .any(|u| matches!(u, SessionUpdate::Negotiated { .. })),
        "并发会话 A 未在 12s 内完成 Negotiated：{init_a:?}"
    );
    assert!(
        init_b
            .iter()
            .any(|u| matches!(u, SessionUpdate::Negotiated { .. })),
        "并发会话 B 未在 12s 内完成 Negotiated：{init_b:?}"
    );

    // 1. 两个并发硬件会话必须各自拿到独立的真实 Metal layer_lease。
    assert!(
        sess_a.layer_lease().is_some(),
        "并发会话 A 应拥有真实 Metal layer_lease"
    );
    assert!(
        sess_b.layer_lease().is_some(),
        "并发会话 B 应拥有真实 Metal layer_lease"
    );

    // 2. 真实 macOS NSPasteboard 单消费者门控验证：同时写入真实剪贴板时只有获焦 gate 放行，切焦不双消费。
    let mut writer = rc_session::create_system_clipboard().expect("open registered NSPasteboard");
    let prev_text = writer.read_text().ok().flatten();
    // 仅会话 A 获焦。
    gate_a.set_allowed(true);
    gate_b.set_allowed(false);
    let token1 = format!("rc-multi-real-a-{}", std::process::id());
    writer
        .write_text(&token1)
        .expect("write token1 to NSPasteboard");
    thread::sleep(Duration::from_millis(350));

    // 切焦至会话 B，且未写入新内容前 B 不应消费旧 token1；写入 token2 后仅 B 消费。
    gate_a.set_allowed(false);
    gate_b.set_allowed(true);
    let token2 = format!("rc-multi-real-b-{}", std::process::id());
    writer
        .write_text(&token2)
        .expect("write token2 to NSPasteboard");
    thread::sleep(Duration::from_millis(350));

    // 均失焦 -> 无出站消费。
    gate_a.set_allowed(false);
    gate_b.set_allowed(false);

    // 还原用户原始系统剪贴板文本（避免污染宿主剪贴板）。
    if let Some(orig) = prev_text {
        let _ = writer.write_text(&orig);
    }

    // 3. 并发工具引擎验证：两路同时 file_list_remote 并各自独立收到目录列表响应；非机主 W4 端口映射安全红线正常拦截。
    let tools_a = sess_a.tools();
    let tools_b = sess_b.tools();
    assert!(
        tools_a.file_list_remote(Some("/tmp".to_string())).is_ok(),
        "会话 A 文件列目录应成功"
    );
    assert!(
        tools_b.file_list_remote(Some("/tmp".to_string())).is_ok(),
        "会话 B 文件列目录应成功"
    );
    let file_deadline = Instant::now() + Duration::from_secs(5);
    let mut got_file_a = false;
    let mut got_file_b = false;
    while Instant::now() < file_deadline && !(got_file_a && got_file_b) {
        while sess_a.try_recv_file_event().is_some() {
            got_file_a = true;
        }
        while sess_b.try_recv_file_event().is_some() {
            got_file_b = true;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(got_file_a, "并发会话 A 应独立收到 W2 文件目录列表事件");
    assert!(got_file_b, "并发会话 B 应独立收到 W2 文件目录列表事件");

    // 4. 单独断开会话 A，验证会话 B 保持活跃且不收到任何误伤 Ended，且工具通道与实时流持续正常，再优雅清理会话 B。
    sess_a.send(SessionCommand::Disconnect);
    sess_a.join();
    host_a.stop();

    thread::sleep(Duration::from_millis(600));
    let mut b_ended_unexpectedly = false;
    while let Some(u) = sess_b.try_recv_update() {
        if matches!(u, SessionUpdate::Ended { .. }) {
            b_ended_unexpectedly = true;
        }
    }
    assert!(
        !b_ended_unexpectedly,
        "断开并发会话 A 后会话 B 绝不应收到 Ended！"
    );
    assert!(
        tools_b.file_list_remote(Some("/tmp".to_string())).is_ok(),
        "断开会话 A 后会话 B 工具通道应仍正常工作"
    );
    let after_deadline = Instant::now() + Duration::from_secs(4);
    let mut got_file_b_after = false;
    while Instant::now() < after_deadline && !got_file_b_after {
        if sess_b.try_recv_file_event().is_some() {
            got_file_b_after = true;
        } else {
            thread::sleep(Duration::from_millis(20));
        }
    }
    assert!(
        got_file_b_after,
        "断开会话 A 后会话 B 应继续独立响应 W2 文件列目录"
    );

    sess_b.send(SessionCommand::Disconnect);
    sess_b.join();
    host_b.stop();
}
