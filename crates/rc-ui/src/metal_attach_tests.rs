use super::*;

#[test]
fn physical_frame_to_layer_rect_handles_1x_and_2x_retina_with_toolbar_offset() {
    // 1x 屏幕、1280x800 窗口、顶部 48pt 工具栏、非翻转（AppKit 默认 bottom-left 原点）：
    // stage 占下方 (0, 48, 1280, 752) → CoreAnimation 坐标应为 (0, 0, 1280, 752)。
    let frame_1x = Frame {
        x: 0.0,
        y: 48.0,
        width: 1280.0,
        height: 752.0,
    };
    let (x, y, w, h) = physical_frame_to_layer_rect(frame_1x, 1.0, 800.0, false);
    assert!((x - 0.0).abs() < 1e-9);
    assert!((y - 0.0).abs() < 1e-9);
    assert!((w - 1280.0).abs() < 1e-9);
    assert!((h - 752.0).abs() < 1e-9);

    // 2x Retina 屏幕、同一 1280x800 逻辑窗口：
    // `stage_rect` 传入物理像素 (0, 96, 2560, 1504)，必须除以 2.0 回到逻辑点 (0, 0, 1280, 752)。
    let frame_2x = Frame {
        x: 0.0,
        y: 96.0,
        width: 2560.0,
        height: 1504.0,
    };
    let (x, y, w, h) = physical_frame_to_layer_rect(frame_2x, 2.0, 800.0, false);
    assert!((x - 0.0).abs() < 1e-9);
    assert!((y - 0.0).abs() < 1e-9);
    assert!((w - 1280.0).abs() < 1e-9);
    assert!((h - 752.0).abs() < 1e-9);

    // 2x Retina + 局域内嵌矩形（非翻转）：CSS (10, 48, 600, 400) → 物理 (20, 96, 1200, 800)，
    // AppKit Y = 800 - (48 + 400) = 352。
    let inset_2x = Frame {
        x: 20.0,
        y: 96.0,
        width: 1200.0,
        height: 800.0,
    };
    let (x, y, w, h) = physical_frame_to_layer_rect(inset_2x, 2.0, 800.0, false);
    assert!((x - 10.0).abs() < 1e-9);
    assert!((y - 352.0).abs() < 1e-9);
    assert!((w - 600.0).abs() < 1e-9);
    assert!((h - 400.0).abs() < 1e-9);
}

#[test]
fn physical_frame_to_layer_rect_handles_flipped_and_degenerate_inputs() {
    // 已翻转坐标系（top-left 原点）：保留 pt_y，不做翻转。
    let frame_2x = Frame {
        x: 20.0,
        y: 96.0,
        width: 2520.0,
        height: 1504.0,
    };
    let (x, y, w, h) = physical_frame_to_layer_rect(frame_2x, 2.0, 800.0, true);
    assert!((x - 10.0).abs() < 1e-9);
    assert!((y - 48.0).abs() < 1e-9);
    assert!((w - 1260.0).abs() < 1e-9);
    assert!((h - 752.0).abs() < 1e-9);

    // 非法 scale（0 / 负 / NaN / Inf）回退 1.0，绝不产生 NaN 或 Inf。
    for bad_scale in [0.0, -2.0, f64::NAN, f64::INFINITY] {
        let (x, y, w, h) = physical_frame_to_layer_rect(
            Frame {
                x: 0.0,
                y: 48.0,
                width: 1280.0,
                height: 752.0,
            },
            bad_scale,
            800.0,
            false,
        );
        assert!(x.is_finite() && y.is_finite() && w.is_finite() && h.is_finite());
        assert!((y - 0.0).abs() < 1e-9);
        assert!((w - 1280.0).abs() < 1e-9);
        assert!((h - 752.0).abs() < 1e-9);
    }

    // super_height 为 0（尚未完成首轮布局）时不产出负偏移。
    let (_, y, _, _) = physical_frame_to_layer_rect(frame_2x, 2.0, 0.0, false);
    assert!((y - 0.0).abs() < 1e-9);
}

#[cfg(target_os = "macos")]
#[test]
fn non_main_thread_calls_are_rejected_before_touching_pointers() {
    let frame = Frame {
        x: 0.0,
        y: 0.0,
        width: 100.0,
        height: 100.0,
    };
    let handle = std::thread::spawn(move || {
        // SAFETY: 非主线程分支在校验 `MainThreadMarker::new()` 时即提前返回，绝不解引用指针。
        let attach_err = unsafe { attach_layer(std::ptr::null_mut(), std::ptr::null_mut(), frame) };
        assert!(
            attach_err.unwrap_err().contains("必须在主线程调用"),
            "非主线程 attach_layer 必须被拦下"
        );

        // SAFETY: 同上，非主线程提前返回，不解引用指针。
        let sync_err = unsafe { sync_layer_frame(std::ptr::null_mut(), frame) };
        assert!(
            sync_err.unwrap_err().contains("必须在主线程调用"),
            "非主线程 sync_layer_frame 必须被拦下"
        );

        // SAFETY: 非主线程安全 no-op，不解引用指针。
        unsafe { detach_layer(std::ptr::null_mut()) };

        let dock_err = install_dock_menu_handler(Arc::new(|_| {}));
        assert!(
            dock_err.unwrap_err().contains("必须在主线程调用"),
            "非主线程 install_dock_menu_handler 必须被拦下"
        );
    });
    handle.join().expect("worker thread should not panic");
}

#[test]
fn update_dock_menu_devices_stores_snapshot_cleanly() {
    update_dock_menu_devices(vec![DockDeviceItem {
        id: "dev-1".to_string(),
        name: "Studio Mac".to_string(),
        target: "604928235".to_string(),
        display_label: "显示屏1 (Built-in Retina Display)".to_string(),
        online: true,
        requires_password: true,
    }]);
    let snapshot = dock_devices_slot().lock().unwrap().clone();
    assert_eq!(snapshot.len(), 1);
    assert_eq!(snapshot[0].name, "Studio Mac");
    assert_eq!(snapshot[0].target, "604928235");
    assert!(snapshot[0].online);
    assert!(snapshot[0].requires_password);
    update_dock_menu_devices(Vec::new());
}
