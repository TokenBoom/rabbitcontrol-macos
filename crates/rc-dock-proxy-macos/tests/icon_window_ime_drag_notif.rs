//! 图标合成器、窗口拖拽吸附、弹窗屏内钳位、IME/防卡键、双向拖放与本地通知抑制窗口单测。

use std::io::Cursor;
use std::sync::{mpsc, Arc};

use rc_client_core::display_ctrl::WindowKind;
use rc_dock_proxy_macos::drag_drop::{
    atomic_swap_placeholder, filter_valid_drag_in_paths, resolve_unique_destination,
    sanitize_drop_filename, should_trigger_drag_out, DragOutCoordinatorState, DragOutPhase,
    FINDER_CANCEL_GRACE_MS, HUD_REVEAL_DEBOUNCE_MS,
};
use rc_dock_proxy_macos::icon_compositor::{
    composite_dock_icon_png, write_composited_icon_file, COMPOSITED_ICON_SIZE,
};
use rc_dock_proxy_macos::ime_view::{
    compute_ime_candidate_rect, is_cmd_w_shortcut, is_non_text_control_vk,
    macos_modifiers_to_rc_bits, macos_vk_to_set1_scancode, normalize_view_point_to_u16,
    should_bypass_ime, should_trigger_before_paste_shortcut, PressedInputTracker, Rect2D,
};
use rc_dock_proxy_macos::ipc::ProxyInputPayload;
use rc_dock_proxy_macos::notifications::{
    clear_notification_reopen_suppression, configure_on_launch, handle_notification_click_event,
    is_bundled_app, is_notification_reopen_suppressed, is_notification_reopen_suppressed_at,
    mark_notification_clicked_at, present_remote_notification, RemoteNotificationRequest,
};
use rc_dock_proxy_macos::proxy_window::{
    compute_popover_frame, ResizeGuardState, WindowLevelKind, LIVE_RESIZE_THROTTLE_MS,
    POPOVER_SCREEN_MARGIN_PT, POST_RESIZE_PROTECT_MS,
};

fn make_solid_png(width: u32, height: u32, rgba: [u8; 4]) -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, width, height);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut w = enc.write_header().expect("png header");
        let mut pixels = Vec::with_capacity((width * height * 4) as usize);
        for _ in 0..(width * height) {
            pixels.extend_from_slice(&rgba);
        }
        w.write_image_data(&pixels).expect("png data");
    }
    out
}

#[test]
fn icon_compositor_outputs_512_png_with_bottom_right_badge_and_clear_top_right() {
    // 128x128 透明背景底图，方便精确验证只有右下角绘制了品牌角标且右上角未被遮挡。
    let transparent_128 = make_solid_png(128, 128, [0, 0, 0, 0]);
    let out_png = composite_dock_icon_png(Some(&transparent_128), None).expect("composite png");

    let decoder = png::Decoder::new(Cursor::new(&out_png));
    let mut reader = decoder.read_info().expect("read composited png");
    let mut raw = vec![0u8; reader.output_buffer_size().unwrap_or(0)];
    let info = reader
        .next_frame(&mut raw)
        .expect("decode composited frame");
    assert_eq!(info.width, COMPOSITED_ICON_SIZE);
    assert_eq!(info.height, COMPOSITED_ICON_SIZE);

    let pixel_alpha = |x: u32, y: u32| -> u8 {
        let idx = ((y * info.width + x) * 4 + 3) as usize;
        raw[idx]
    };
    // 右上角（macOS 系统红点区）必须保持透明无遮挡。
    assert_eq!(pixel_alpha(460, 40), 0);
    // 右下角品牌角标中心必须完全不透明。
    assert!(pixel_alpha(400, 400) > 240);

    // 缺失远端图标时仍产出合法 512x512 兜底合成图标并可安全写盘。
    let fallback_png = composite_dock_icon_png(None, None).expect("fallback composite");
    let tmp_dir = std::env::temp_dir().join(format!("rc-icon-test-{}", uuid::Uuid::new_v4()));
    let written = write_composited_icon_file(&tmp_dir, "com.wechat/bad:key", &fallback_png)
        .expect("write icon file");
    assert!(written.exists());
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn resize_guard_throttle_rebound_protection_and_top_left_aspect_snap() {
    let mut guard = ResizeGuardState::new(1000.0, 500.0); // 2:1 aspect
    assert!(!guard.is_protected_from_remote_rebound(1000));

    // 75ms 拖拽节流校验。
    guard.on_start_live_resize();
    assert!(guard.is_protected_from_remote_rebound(1000));
    assert!(guard.should_send_live_resize(1000));
    assert!(!guard.should_send_live_resize(1000 + LIVE_RESIZE_THROTTLE_MS - 1));
    assert!(guard.should_send_live_resize(1000 + LIVE_RESIZE_THROTTLE_MS));

    // 松手 700ms 防回弹保护期校验。
    guard.on_end_live_resize(2000);
    assert!(guard.is_protected_from_remote_rebound(2000 + POST_RESIZE_PROTECT_MS - 1));
    assert!(!guard.is_protected_from_remote_rebound(2000 + POST_RESIZE_PROTECT_MS));

    let screen = Some(Rect2D::new(0.0, 0.0, 1920.0, 1080.0));
    // 1:1 匹配（1.0pt 容差内）无需吸附。
    assert!(guard
        .compute_aspect_snap_frame(Rect2D::new(100.0, 200.0, 1001.0, 499.0), screen)
        .is_none());

    // 宽高比差异 <= 0.015 无需吸附。
    assert!(guard
        .compute_aspect_snap_frame(Rect2D::new(100.0, 200.0, 800.0, 400.0), screen)
        .is_none());

    // 宽高比严重失真（800x600 vs 2:1）必须平滑吸附至 800x400 且严格锚定左上角 (minX=100, maxY=800)！
    let current = Rect2D::new(100.0, 200.0, 800.0, 600.0);
    let snapped = guard
        .compute_aspect_snap_frame(current, screen)
        .expect("must snap distorted aspect");
    assert_eq!(snapped.x, 100.0);
    assert!((snapped.max_y() - current.max_y()).abs() < 0.01);
    assert_eq!(snapped.width, 800.0);
    assert_eq!(snapped.height, 400.0);
}

#[test]
fn popover_cg_to_appkit_conversion_clamping_and_window_levels() {
    let parent = Rect2D::new(100.0, 200.0, 800.0, 600.0); // top_y = 800
    let screen = Some(Rect2D::new(0.0, 0.0, 1440.0, 900.0));

    // 正常偏移：rel_x=50, rel_y=40, size=(200, 100) -> x=150, y=800-40-100=660。
    let placed = compute_popover_frame(parent, 50.0, 40.0, (200.0, 100.0), screen);
    assert_eq!(placed, Rect2D::new(150.0, 660.0, 200.0, 100.0));

    // 超出屏幕右/下边界时严格钳位在 6pt 安全边距内。
    let clamped = compute_popover_frame(parent, 2000.0, 2000.0, (300.0, 200.0), screen);
    assert_eq!(clamped.x, 1440.0 - 300.0 - POPOVER_SCREEN_MARGIN_PT);
    assert_eq!(clamped.y, POPOVER_SCREEN_MARGIN_PT);

    // 窗口层级与鼠标透传规则校验。
    let normal = WindowLevelKind::from_spec(WindowKind::Main, false);
    assert_eq!(normal.macos_window_level(), 0);
    assert!(!normal.ignores_mouse_events());

    let pop = WindowLevelKind::from_spec(WindowKind::Popover, false);
    assert_eq!(pop.macos_window_level(), 3);
    assert!(!pop.ignores_mouse_events());
    assert!(pop.hides_on_deactivate());

    let preview = WindowLevelKind::from_spec(WindowKind::Popover, true);
    assert_eq!(preview.macos_window_level(), 101);
    assert!(preview.ignores_mouse_events());
}

#[test]
fn ime_routing_cmd_w_intercept_and_anti_stuck_key_tracker() {
    // 小键盘 Enter -> Return (0x1C)，Cmd+小键盘0 -> 主键盘0 (0x0B)。
    assert_eq!(macos_vk_to_set1_scancode(76, false), Some(0x1C));
    assert_eq!(macos_vk_to_set1_scancode(82, true), Some(0x0B));
    assert_eq!(macos_vk_to_set1_scancode(13, true), Some(0x11)); // W

    // Cmd+W 与 Shift+Cmd+W 命中远端安全关窗拦截。
    let cmd_only = macos_modifiers_to_rc_bits(false, false, false, true);
    let shift_cmd = macos_modifiers_to_rc_bits(true, false, false, true);
    let ctrl_only = macos_modifiers_to_rc_bits(false, true, false, false);
    assert!(is_cmd_w_shortcut(13, cmd_only));
    assert!(is_cmd_w_shortcut(13, shift_cmd));
    assert!(!is_cmd_w_shortcut(13, ctrl_only));
    assert!(!is_cmd_w_shortcut(0, cmd_only));

    // IME 路由：普通字母走 IME，控制键在无 marked text 时直发、有 marked text 时留给 IME（如中文拼音退格）。
    assert!(is_non_text_control_vk(51)); // Backspace
    assert!(should_bypass_ime(51, false, false));
    assert!(!should_bypass_ime(51, false, true));
    assert!(!should_bypass_ime(0, false, false)); // A
    assert!(should_bypass_ime(0, true, true)); // Cmd+A

    // 粘贴快捷键即时剪贴板同步：Cmd+V / Ctrl+V 首次按下触发，长按连发与非 V 键均过滤。
    assert!(should_trigger_before_paste_shortcut(9, true, false)); // Cmd+V / Ctrl+V 首次按下
    assert!(!should_trigger_before_paste_shortcut(9, true, true)); // 长按连发过滤
    assert!(!should_trigger_before_paste_shortcut(9, false, false)); // 无修饰键 V
    assert!(!should_trigger_before_paste_shortcut(8, true, false)); // Cmd+C / Ctrl+C

    // 坐标归一化（AppKit 左下原点 -> rc-input 左上原点 0..=65535）。
    assert_eq!(
        normalize_view_point_to_u16(0.0, 100.0, 200.0, 100.0),
        (0, 0)
    );
    assert_eq!(
        normalize_view_point_to_u16(200.0, 0.0, 200.0, 100.0),
        (65535, 65535)
    );

    // 候选框跟随上次点击坐标。
    let wf = Rect2D::new(100.0, 100.0, 500.0, 400.0);
    let r = compute_ime_candidate_rect(wf, Some((250.0, 300.0)), (10.0, 10.0));
    assert_eq!(r.x, 250.0);
    assert_eq!(r.y, 282.0);

    // 防卡键追踪器：失焦/退出一次性补发全部配对抬起事件并清零状态。
    let mut tracker = PressedInputTracker::new();
    tracker.record_mouse_button(0, true);
    tracker.record_key(0x1E, true, cmd_only);
    tracker.record_key(0xE05B, true, cmd_only);
    assert!(tracker.has_any_pressed());
    let releases = tracker.release_all();
    assert!(!tracker.has_any_pressed());
    assert_eq!(
        releases,
        vec![
            ProxyInputPayload::MouseButton {
                button: 0,
                pressed: false,
            },
            ProxyInputPayload::Key {
                scancode: 0x1E,
                pressed: false,
                modifiers: 0,
            },
            ProxyInputPayload::Key {
                scancode: 0xE05B,
                pressed: false,
                modifiers: 0,
            },
        ]
    );
}

#[test]
fn drag_drop_filters_placeholder_swap_and_grace_windows() {
    let dir = std::env::temp_dir().join(format!("rc-drop-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("create drop test dir");
    let sub_dir = dir.join("folder");
    std::fs::create_dir_all(&sub_dir).expect("create subdir");
    let regular_file = dir.join("hello.txt");
    std::fs::write(&regular_file, b"hello").expect("write file");

    // 排除目录、弹窗与自拖自放。
    let paths = vec![regular_file.clone(), sub_dir.clone()];
    assert_eq!(
        filter_valid_drag_in_paths(&paths, false, false),
        vec![regular_file.clone()]
    );
    assert!(filter_valid_drag_in_paths(&paths, true, false).is_empty());
    assert!(filter_valid_drag_in_paths(&paths, false, true).is_empty());

    // bounds.inset(2, 2) 边界判定。
    assert!(!should_trigger_drag_out(50.0, 50.0, 200.0, 200.0));
    assert!(should_trigger_drag_out(1.0, 50.0, 200.0, 200.0));
    assert!(should_trigger_drag_out(199.0, 50.0, 200.0, 200.0));

    // 重名消歧与原子替换占位文件。
    assert_eq!(
        resolve_unique_destination(&dir, "hello.txt"),
        dir.join("hello (2).txt")
    );
    let placeholder = dir.join("hello.txt.downloading");
    std::fs::write(&placeholder, b"").expect("write placeholder");
    let inbox = dir.join("inbox_payload.bin");
    std::fs::write(&inbox, b"payload-data").expect("write inbox");
    let final_path = atomic_swap_placeholder(Some(&placeholder), &inbox, "hello.txt", &dir)
        .expect("atomic swap");
    assert!(!placeholder.exists());
    assert_eq!(final_path, dir.join("hello (2).txt"));
    assert_eq!(
        std::fs::read(&final_path).expect("read final"),
        b"payload-data"
    );

    // 180ms HUD 去抖 + 600ms Finder 取消宽限期。
    let mut state = DragOutCoordinatorState::new();
    state.register_started(1, "big.zip", 10_000, 1000);
    state.claim_for_drag_out(1);
    assert!(!state.should_reveal_hud(1, 1000 + HUD_REVEAL_DEBOUNCE_MS - 1));
    assert!(state.should_reveal_hud(1, 1000 + HUD_REVEAL_DEBOUNCE_MS));
    state.update_progress(1, 5_000, 10_000, 1000 + HUD_REVEAL_DEBOUNCE_MS);
    assert_eq!(state.visible_hud_records().len(), 1);
    assert_eq!(state.record(1).unwrap().phase, DragOutPhase::Transferring);

    // 600ms 内不取消，满 600ms 且无占位时取消。
    assert!(state
        .evaluate_cancel_grace(&[1], true, 2000, 2000 + FINDER_CANCEL_GRACE_MS - 1)
        .is_empty());
    assert_eq!(
        state.evaluate_cancel_grace(&[1], true, 2000, 2000 + FINDER_CANCEL_GRACE_MS),
        vec![1]
    );
    // 一旦挂载了 `.downloading` 占位文件，即使过了 600ms 也绝不取消！
    state.attach_placeholder(1, dir.join("big.zip.downloading"), None);
    assert!(state
        .evaluate_cancel_grace(&[1], true, 2000, 2000 + FINDER_CANCEL_GRACE_MS + 100)
        .is_empty());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn notification_bundle_guard_and_reopen_suppression_window() {
    // 测试二进制并非 `.app` bundle：强守卫必须返回 false，投递通知静默跳过绝不崩溃！
    assert!(!is_bundled_app());
    present_remote_notification(RemoteNotificationRequest {
        session_id: 0,
        app_id: "com.tencent.xinWeChat".to_string(),
        window_id: Some(88),
        app_name: "微信".to_string(),
        title: "张三".to_string(),
        subtitle: None,
        body: "测试消息".to_string(),
        icon_png: None,
    });

    // 原子时间窗单调校验。
    clear_notification_reopen_suppression();
    assert!(!is_notification_reopen_suppressed_at(10_000));
    mark_notification_clicked_at(10_000, 2_500);
    assert!(is_notification_reopen_suppressed_at(10_000));
    assert!(is_notification_reopen_suppressed_at(12_499));
    assert!(!is_notification_reopen_suppressed_at(12_500));

    // 点击通知事件：同步置位防弹主窗时间窗并回调激活处理器。
    clear_notification_reopen_suppression();
    let (tx, rx) = mpsc::channel::<(String, Option<u32>, String)>();
    configure_on_launch(Arc::new(move |app_id, wid, name| {
        let _ = tx.send((app_id, wid, name));
    }));
    handle_notification_click_event(
        "com.tencent.xinWeChat".to_string(),
        Some(88),
        "微信".to_string(),
    );
    assert!(is_notification_reopen_suppressed());
    let (app_id, wid, name) = rx.try_recv().expect("click callback invoked");
    assert_eq!(app_id, "com.tencent.xinWeChat");
    assert_eq!(wid, Some(88));
    assert_eq!(name, "微信");
    clear_notification_reopen_suppression();
}

#[test]
fn drag_drop_sanitizes_path_traversal_filenames_and_cleans_failed_transfers() {
    // 1. 路径穿越与非法文件名全量清洗回归校验（P0-6）。
    assert_eq!(sanitize_drop_filename("/tmp/evil"), "evil");
    assert_eq!(sanitize_drop_filename("../../../etc/passwd"), "passwd");
    assert_eq!(sanitize_drop_filename("..\\..\\evil.sh"), "evil.sh");
    assert_eq!(sanitize_drop_filename(".."), "file.bin");
    assert_eq!(sanitize_drop_filename("."), "file.bin");
    assert_eq!(sanitize_drop_filename("a/b/.."), "file.bin");
    assert_eq!(sanitize_drop_filename("/"), "file.bin");
    assert_eq!(sanitize_drop_filename(".bashrc"), "bashrc");
    assert_eq!(sanitize_drop_filename("..hidden.txt"), "hidden.txt");
    assert_eq!(sanitize_drop_filename("bad\0name\r\n.txt"), "badname.txt");
    assert_eq!(sanitize_drop_filename("报告 (2026).pdf"), "报告 (2026).pdf");

    let dir = std::env::temp_dir().join(format!("rc-drop-sec-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("create dir");
    let mut state = DragOutCoordinatorState::new();

    for malicious in [
        "/tmp/evil",
        "../../../etc/passwd",
        "..\\..\\Windows\\win.ini",
        "..",
        ".ssh",
        "foo/bar/..",
        "a\0b.txt",
    ] {
        let dest = resolve_unique_destination(&dir, malicious);
        assert_eq!(
            dest.parent(),
            Some(dir.as_path()),
            "resolved destination {dest:?} must stay strictly inside target dir for {malicious:?}"
        );
        let desc = state.register_started(100, malicious, 128, 1000);
        assert!(!desc.filename.contains('/'));
        assert!(!desc.filename.contains('\\'));
        assert!(!desc.filename.contains('\0'));
        assert!(!desc.filename.starts_with('.'));
        state.remove_record(100);
    }

    // 2. 失败路径清理 placeholder + inbox_completed_path，并支持定时从 HUD 移除（P1-11）。
    let placeholder = dir.join("movie.mp4.downloading");
    let inbox = dir.join("inbox-movie.mp4");
    std::fs::write(&placeholder, b"").expect("write placeholder");
    std::fs::write(&inbox, b"partial-bytes").expect("write inbox");

    state.register_started(202, "movie.mp4", 4096, 1000);
    state.claim_for_drag_out(202);
    state.attach_placeholder(202, placeholder.clone(), Some(vec![1, 2, 3, 4]));
    let _ = state.mark_completed(202, inbox.clone(), 4096, 1500);
    // 重新挂回占位与 inbox 模拟失败前场景：
    let mut state2 = DragOutCoordinatorState::new();
    state2.register_started(303, "movie.mp4", 4096, 1000);
    state2.claim_for_drag_out(303);
    let _ = state2.mark_completed(303, inbox.clone(), 4096, 1200);
    let _ = state2.attach_placeholder(303, placeholder.clone(), Some(vec![9, 8, 7]));
    assert!(placeholder.exists());
    assert!(inbox.exists());
    assert_eq!(state2.visible_hud_records().len(), 1);

    let cleanup = state2
        .mark_failed(303)
        .expect("mark_failed returns cleanup info");
    assert_eq!(cleanup.1, Some(vec![9, 8, 7]));
    assert!(!placeholder.exists(), "placeholder must be deleted on fail");
    assert!(!inbox.exists(), "inbox file must be deleted on fail");
    assert_eq!(state2.record(303).unwrap().phase, DragOutPhase::Failed);
    // 失败提示到时移除后不再永驻 HUD 与 records。
    assert!(state2.remove_failed_record(303));
    assert!(state2.record(303).is_none());
    assert!(state2.visible_hud_records().is_empty());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn pressed_input_tracker_releases_cmd_keypad_by_raw_vk_when_cmd_released_first() {
    let cmd_mod = macos_modifiers_to_rc_bits(false, false, false, true);
    let mut tracker = PressedInputTracker::new();

    // 按下 Cmd + 小键盘 '+' (vk=69, is_shortcut=true -> 主键盘 '=' 0x0D)。
    let sc_down = macos_vk_to_set1_scancode(69, true).expect("cmd+keypad plus");
    assert_eq!(sc_down, 0x0D);
    tracker.record_vk_down(69, sc_down, cmd_mod);
    assert!(tracker.is_key_pressed(0x0D));

    // 用户先松开 Cmd，再松开小键盘 '+' (此时 is_shortcut=false，若按表重算会得到 0x4E 而非 0x0D！)。
    assert_eq!(macos_vk_to_set1_scancode(69, false), Some(0x4E));
    let sc_up = tracker
        .release_vk_up(69, 0)
        .expect("must release original scancode recorded at keyDown");
    assert_eq!(sc_up, 0x0D);
    assert!(!tracker.is_key_pressed(0x0D));
    assert!(!tracker.has_any_pressed());
}

#[test]
fn dock_proxy_caps_lock_flags_changed_dedups_emits_edge_pulse_and_never_sticks() {
    use rc_dock_proxy_macos::ime_view::{resolve_modifier_flag_change_events, PressedInputTracker};
    use rc_dock_proxy_macos::ipc::ProxyInputPayload;

    const KVK_CAPS_LOCK: u16 = 0x39;
    const GENERIC_CAPS_LOCK: usize = 1 << 16;
    const GENERIC_SHIFT: usize = 1 << 17;

    let mut tracker = PressedInputTracker::new();
    // 窗口获焦时从 OS 播种 CapsLock = false
    tracker.set_caps_lock_state(Some(false));

    // 1. 中文输入法短按 CapsLock：AlphaShift 维持 0 -> 去重返回空列表，不误发给远端
    assert!(resolve_modifier_flag_change_events(KVK_CAPS_LOCK, 0, &mut tracker).is_empty());
    assert_eq!(tracker.caps_lock_state(), Some(false));
    assert!(!tracker.is_key_pressed(rc_input::KEY_SCANCODE_CAPS_LOCK));

    // 2. 长按开启 CapsLock：false -> true 展开为 [Key(0x3A, true), Key(0x3A, false)]
    let on_events = resolve_modifier_flag_change_events(
        KVK_CAPS_LOCK,
        GENERIC_CAPS_LOCK | GENERIC_SHIFT,
        &mut tracker,
    );
    assert_eq!(
        on_events,
        vec![
            ProxyInputPayload::Key {
                scancode: rc_input::KEY_SCANCODE_CAPS_LOCK,
                pressed: true,
                modifiers: rc_input::batch::modifier_bits::LEFT_SHIFT,
            },
            ProxyInputPayload::Key {
                scancode: rc_input::KEY_SCANCODE_CAPS_LOCK,
                pressed: false,
                modifiers: rc_input::batch::modifier_bits::LEFT_SHIFT,
            },
        ]
    );
    assert_eq!(tracker.caps_lock_state(), Some(true));
    // CapsLock 绝不进入 pressed_keys / has_any_pressed
    assert!(!tracker.is_key_pressed(rc_input::KEY_SCANCODE_CAPS_LOCK));
    assert!(!tracker.has_any_pressed());

    // 3. 重复同态 true 事件 -> 去重
    assert!(
        resolve_modifier_flag_change_events(KVK_CAPS_LOCK, GENERIC_CAPS_LOCK, &mut tracker)
            .is_empty()
    );

    // 4. 关闭 CapsLock：true -> false 再次展开为边沿脉冲
    let off_events = resolve_modifier_flag_change_events(KVK_CAPS_LOCK, 0, &mut tracker);
    assert_eq!(
        off_events,
        vec![
            ProxyInputPayload::Key {
                scancode: rc_input::KEY_SCANCODE_CAPS_LOCK,
                pressed: true,
                modifiers: 0,
            },
            ProxyInputPayload::Key {
                scancode: rc_input::KEY_SCANCODE_CAPS_LOCK,
                pressed: false,
                modifiers: 0,
            },
        ]
    );
    assert_eq!(tracker.caps_lock_state(), Some(false));

    // 5. 失焦 / watch_only 触发 release_all()：同时按住普通键 0x1E 与 CapsLock=true 时，
    //    仅释放普通键 0x1E、绝不补发 0x3A 抬起，并重置 caps_lock_state = None
    tracker.set_caps_lock_state(Some(true));
    tracker.record_key(0x1E, true, 0);
    let released = tracker.release_all();
    assert_eq!(
        released,
        vec![ProxyInputPayload::Key {
            scancode: 0x1E,
            pressed: false,
            modifiers: 0,
        }]
    );
    assert_eq!(tracker.caps_lock_state(), None);

    // 6. 未播种（None）态下收到 CapsLock 翻转：建立基线并产出单次边沿脉冲，不卡键
    let unseeded_events =
        resolve_modifier_flag_change_events(KVK_CAPS_LOCK, GENERIC_CAPS_LOCK, &mut tracker);
    assert_eq!(unseeded_events.len(), 2);
    assert_eq!(tracker.caps_lock_state(), Some(true));
    assert!(!tracker.is_key_pressed(rc_input::KEY_SCANCODE_CAPS_LOCK));

    // 7. 即使合成/快捷键路径调用 resolve_key_up_scancode(0x39, is_shortcut=true)，绝不产生 0x3A
    assert_eq!(
        rc_dock_proxy_macos::ime_view::resolve_key_up_scancode(
            &mut tracker,
            KVK_CAPS_LOCK,
            true,
            rc_input::batch::modifier_bits::LEFT_GUI,
        ),
        None
    );
}
