use std::net::SocketAddr;
use std::sync::Arc;

use super::commands::{
    apply_audio_settings_to_cache, send_session_audio_muted,
    sync_window_mode_audio_from_desktop_mute,
};
use super::events::{
    apply_virtual_display_error_state, apply_window_mode_capabilities_state,
    classify_cursor_shape_kind, is_window_mode_update, mute_audio_if_idle_tools_only,
    on_session_attached, on_session_ended_terminal_state, reset_window_mode_for_new_connect_state,
};
use super::persist_window_display_scheme_blocking_for_device;
use crate::state::tests::insert_active_session_for_test;
use crate::state::{ActiveSession, ActiveSessionMeta, AppState};
use rc_ui::app_prefs;
use rc_ui::display_ctrl::{WindowAudioMode, WindowDisplaySchemeMode, WindowModeCapabilities};
use rc_ui::session_bridge::{SessionHandle, SessionUpdate, UiSessionConfig};

#[test]
fn cursor_shape_classifier_maps_standard_cursor_geometries() {
    use base64::Engine as _;

    // 1) 不可见或无自定义形状 -> arrow。
    assert_eq!(
        classify_cursor_shape_kind(false, true, 32, 32, 16, 16, None),
        "arrow"
    );
    assert_eq!(
        classify_cursor_shape_kind(true, false, 32, 32, 16, 16, None),
        "arrow"
    );
    // 2) 左上热点 -> arrow；顶部偏中热点 -> pointing_hand。
    assert_eq!(
        classify_cursor_shape_kind(true, true, 32, 32, 4, 4, None),
        "arrow"
    );
    assert_eq!(
        classify_cursor_shape_kind(true, true, 32, 32, 12, 3, None),
        "pointing_hand"
    );
    // 3) 居中热点 + 细竖条 RGBA -> ibeam。
    let mut ibeam = vec![0u8; 32 * 32 * 4];
    for y in 4..28 {
        for x in 14..18 {
            ibeam[(y * 32 + x) * 4 + 3] = 255;
        }
    }
    let ibeam_b64 = base64::engine::general_purpose::STANDARD.encode(&ibeam);
    assert_eq!(
        classify_cursor_shape_kind(true, true, 32, 32, 16, 16, Some(&ibeam_b64)),
        "ibeam"
    );
    // 4) 居中热点 + 横宽 RGBA -> resize_lr。
    let mut resize_lr = vec![0u8; 32 * 32 * 4];
    for y in 12..20 {
        for x in 4..28 {
            resize_lr[(y * 32 + x) * 4 + 3] = 255;
        }
    }
    let lr_b64 = base64::engine::general_purpose::STANDARD.encode(&resize_lr);
    assert_eq!(
        classify_cursor_shape_kind(true, true, 32, 32, 16, 16, Some(&lr_b64)),
        "resize_lr"
    );
    // 5) 居中热点 + 十字像素（四角透明）-> crosshair。
    let mut cross = vec![0u8; 32 * 32 * 4];
    for i in 6..26 {
        cross[(16 * 32 + i) * 4 + 3] = 255;
        cross[(i * 32 + 16) * 4 + 3] = 255;
    }
    let cross_b64 = base64::engine::general_purpose::STANDARD.encode(&cross);
    assert_eq!(
        classify_cursor_shape_kind(true, true, 32, 32, 16, 16, Some(&cross_b64)),
        "crosshair"
    );
}

#[test]
fn mode_p1_decisions_and_fast_window_input_path_work_without_session_lock() {
    use crate::window::should_downgrade_session_window_on_close;
    use rc_input::InputEvent;

    // MODE-P1-1：有其他工具窗或单应用代理且非显式锁屏断连时降级回 tools_only。
    assert!(should_downgrade_session_window_on_close(None, true));
    assert!(should_downgrade_session_window_on_close(Some(false), true));
    assert!(!should_downgrade_session_window_on_close(Some(true), true));
    assert!(!should_downgrade_session_window_on_close(None, false));

    // PERF-P2-3：持有 sessions / entry.state 粗锁期间，单应用窗口输入快路径仍可零阻塞执行。
    let state = AppState::new_for_test();
    let handle = Arc::new(SessionHandle::spawn(UiSessionConfig {
        connect_addr: SocketAddr::from(([127, 0, 0, 1], 1)),
        tools_only: true,
        ..Default::default()
    }));
    let active = ActiveSession::new(88, handle, false);
    let entry = insert_active_session_for_test(&state, active);

    let _hold_registry = state.sessions.write().unwrap();
    let _hold_entry = entry.state.lock().unwrap();
    state.send_window_input_fast(88, 101, InputEvent::MouseMove { x: 32000, y: 18000 });
    state.send_window_unicode_text_fast(88, 101, "你好".to_string());
}

#[test]
fn user_audio_unmute_survives_downgrade_and_reupgrade_without_idle_mute_clobber() {
    let state = AppState::new_for_test();
    let handle = Arc::new(SessionHandle::spawn(UiSessionConfig {
        connect_addr: SocketAddr::from(([127, 0, 0, 1], 1)),
        tools_only: true,
        ..Default::default()
    }));
    let mut active = ActiveSession::new(99, handle, false);
    active.meta.tools_only = true;
    active.meta.media_active = false;
    active.meta.audio_enabled = false;
    let saved_meta = active.meta.clone();
    let entry = insert_active_session_for_test(&state, active);
    entry.save_last_params(false, saved_meta);

    // P1-1：watch_only 下切换本地音频开关时绝不覆盖用户保存的 mute_host 偏好。
    {
        let mut caches = state.window_mode.caches.lock().unwrap();
        let cache = caches.entry_mut(99);
        cache.mute_host = true;
        apply_audio_settings_to_cache(cache, true, false, false, WindowAudioMode::Muted);
        assert!(!cache.audio_enabled);
        assert!(
            cache.mute_host,
            "watch_only local mute toggle must preserve saved mute_host preference"
        );
        apply_audio_settings_to_cache(cache, false, true, false, WindowAudioMode::SharedAppsOnly);
        assert!(cache.audio_enabled);
        assert!(!cache.mute_host);
    }

    // P1-3：桌面静音 -> 降级单应用 -> 单应用侧取消静音 -> 再热升级回桌面，必须保留未静音态。
    send_session_audio_muted(&state, 99, false);
    {
        let slot = entry.state.lock().unwrap();
        let active_ref = slot.active.as_ref().expect("active session");
        assert!(active_ref.meta.audio_enabled);
        let reupgrade_effective =
            active_ref.meta.audio_enabled && state.window_mode.is_audio_enabled_for_session(99);
        assert!(
            reupgrade_effective,
            "re-upgrading to desktop after proxy unmute must keep audio enabled"
        );
        assert!(
            slot.last_session_params
                .as_ref()
                .expect("last_session_params")
                .1
                .audio_enabled
        );
    }

    // 自动空闲静音（mute_audio_if_idle_tools_only）绝不可覆盖用户音频偏好。
    assert!(!state.dock_proxies.has_active_proxies_for_session(99));
    mute_audio_if_idle_tools_only(&state, 99);
    {
        let slot = entry.state.lock().unwrap();
        assert!(
            slot.active
                .as_ref()
                .expect("active session")
                .meta
                .audio_enabled
        );
        assert!(
            slot.last_session_params
                .as_ref()
                .expect("last_session_params")
                .1
                .audio_enabled
        );
    }
}

#[test]
fn p1_4_capabilities_false_resets_replayed_for_handle_gen_for_same_sid_replay() {
    let state = AppState::new_for_test();
    state
        .window_mode
        .track_desired_app_for_session(77, "com.apple.Notes");

    let supported = WindowModeCapabilities {
        supports_window_mode: true,
        supports_app_audio: true,
        ..WindowModeCapabilities::default()
    };
    let unsupported = WindowModeCapabilities::default();

    // 1. 首次收到 supports_window_mode=true -> 记录 replayed_for_handle_gen = Some((77, 1))。
    assert!(apply_window_mode_capabilities_state(
        &state,
        77,
        1,
        Some("dev-1".to_string()),
        false,
        supported
    ));
    assert_eq!(
        state
            .window_mode
            .caches
            .lock()
            .unwrap()
            .get(77)
            .unwrap()
            .replayed_for_handle_gen,
        Some((77, 1))
    );

    // 2. Host 锁屏或纯 IP ReconnectOutcome::Rebuilt 收到 supports_window_mode=false -> 清零 replayed_for_handle_gen。
    assert!(!apply_window_mode_capabilities_state(
        &state,
        77,
        1,
        Some("dev-1".to_string()),
        false,
        unsupported
    ));
    assert_eq!(
        state
            .window_mode
            .caches
            .lock()
            .unwrap()
            .get(77)
            .unwrap()
            .replayed_for_handle_gen,
        None
    );

    // 3. Host 解锁或重连恢复后同 sid 再次收到 supports_window_mode=true -> 必须重新触发重放并写回 Some((77, 2))。
    assert!(apply_window_mode_capabilities_state(
        &state,
        77,
        2,
        Some("dev-1".to_string()),
        false,
        supported
    ));
    assert_eq!(
        state
            .window_mode
            .caches
            .lock()
            .unwrap()
            .get(77)
            .unwrap()
            .replayed_for_handle_gen,
        Some((77, 2))
    );
}

#[test]
fn second_capabilities_in_same_gen_does_not_retrigger_auto_list_apps() {
    let state = AppState::new_for_test();
    let caps_vd_false = WindowModeCapabilities {
        supports_window_mode: true,
        max_window_streams: 4,
        supports_window_virtual_display: Some(false),
        ..WindowModeCapabilities::default()
    };
    let caps_vd_true = WindowModeCapabilities {
        supports_window_virtual_display: Some(true),
        ..caps_vd_false
    };

    // 首次能力上线且 apps 为空 -> 自动发一次 WindowListAppsReq。
    assert!(apply_window_mode_capabilities_state(
        &state,
        81,
        1,
        Some("win-1".to_string()),
        false,
        caps_vd_false,
    ));
    // 同一 (sid, handle_gen) 内二次收到动态刷新的 Capabilities(Some(true))（即使 apps 仍空）-> 绝不重复自动拉取防乒乓。
    assert!(!apply_window_mode_capabilities_state(
        &state,
        81,
        1,
        Some("win-1".to_string()),
        false,
        caps_vd_true,
    ));

    // 锁屏清零后解锁或重连新 handle_gen -> 恢复自动拉取一次。
    assert!(!apply_window_mode_capabilities_state(
        &state,
        81,
        1,
        Some("win-1".to_string()),
        false,
        WindowModeCapabilities::default(),
    ));
    assert!(apply_window_mode_capabilities_state(
        &state,
        81,
        1,
        Some("win-1".to_string()),
        false,
        caps_vd_true,
    ));
    assert!(apply_window_mode_capabilities_state(
        &state,
        81,
        2,
        Some("win-1".to_string()),
        false,
        caps_vd_true,
    ));
}

#[test]
fn p1_2_desktop_set_audio_muted_syncs_window_mode_cache_and_promotes_muted_mode() {
    let state = AppState::new_for_test();
    let handle = Arc::new(SessionHandle::spawn(UiSessionConfig {
        connect_addr: SocketAddr::from(([127, 0, 0, 1], 1)),
        tools_only: false,
        ..Default::default()
    }));

    // 另一路会话（sid=99）切静音绝不污染 sid=10 的独立缓存。
    {
        let mut caches = state.window_mode.caches.lock().unwrap();
        let c10 = caches.entry_mut(10);
        c10.audio_enabled = true;
        c10.audio_mode = WindowAudioMode::Muted;
    }
    sync_window_mode_audio_from_desktop_mute(&state, 99, &handle, false, true);
    assert!(state.window_mode.is_audio_enabled_for_session(10));
    assert!(!state.window_mode.is_audio_enabled_for_session(99));

    // 1. sid=10 桌面端静音 -> 同步 sid=10 缓存 audio_enabled = false。
    sync_window_mode_audio_from_desktop_mute(&state, 10, &handle, false, true);
    assert!(!state.window_mode.is_audio_enabled_for_session(10));

    // 2. sid=10 桌面端取消静音 -> audio_enabled = true，且将 Muted 提升为 SharedAppsOnly。
    sync_window_mode_audio_from_desktop_mute(&state, 10, &handle, false, false);
    {
        let caches = state.window_mode.caches.lock().unwrap();
        let cache = caches.get(10).unwrap();
        assert!(cache.audio_enabled);
        assert_eq!(cache.audio_mode, WindowAudioMode::SharedAppsOnly);
    }
}

#[test]
fn b4_display_scheme_persistence_atomic_intent_prevents_clobber_and_preserves_service_prefs() {
    use rc_ui::app_prefs::AppPrefs;

    let state = AppState::new_for_test();
    let dir = std::env::temp_dir().join(format!(
        "rc-ui-b4-prefs-test-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let prefs_path = dir.join("prefs.json");

    let disk_seed = AppPrefs {
        lock_on_exit: true,
        window_display_scheme: "physical_screen".to_string(),
        ..AppPrefs::default()
    };
    app_prefs::save_to_path(&prefs_path, &disk_seed).expect("seed disk prefs");
    state.set_service_proxy(true);

    let seq1 = state
        .window_mode
        .record_display_scheme_pref_intent(WindowDisplaySchemeMode::VirtualDisplay);
    let seq2 = state
        .window_mode
        .record_display_scheme_pref_intent(WindowDisplaySchemeMode::PhysicalScreen);
    assert!(seq2 > seq1);

    assert!(persist_window_display_scheme_blocking_for_device(
        &state,
        Some(&prefs_path),
        None,
        seq2
    ));
    assert!(!persist_window_display_scheme_blocking_for_device(
        &state,
        Some(&prefs_path),
        None,
        seq1
    ));

    let loaded = app_prefs::load_from_path(&prefs_path);
    assert_eq!(loaded.window_display_scheme, "physical_screen");
    assert!(
        loaded.lock_on_exit,
        "service-managed 重载合并必须保留磁盘上其他并发字段"
    );

    let seq3 = state
        .window_mode
        .record_display_scheme_pref_intent(WindowDisplaySchemeMode::VirtualDisplay);
    assert!(persist_window_display_scheme_blocking_for_device(
        &state,
        Some(&prefs_path),
        None,
        seq3
    ));
    assert_eq!(
        app_prefs::load_from_path(&prefs_path).window_display_scheme,
        "virtual_display"
    );
    assert_eq!(
        state.prefs.lock().unwrap().window_display_scheme,
        "virtual_display"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn b3_4_virtual_display_error_reverts_window_mode_and_rolls_back_pref_without_blocking_fullscreen()
{
    assert!(!is_window_mode_update(
        &SessionUpdate::VirtualDisplayError {
            message: "quota exceeded".to_string()
        }
    ));

    let state = AppState::new_for_test();
    let handle = Arc::new(SessionHandle::spawn(UiSessionConfig {
        connect_addr: SocketAddr::from(([127, 0, 0, 1], 1)),
        tools_only: true,
        ..Default::default()
    }));
    let mut active = ActiveSession::new(88, handle, false);
    let active_gen = active.handle_gen;
    active.set_meta(ActiveSessionMeta {
        device_key: "mac-mini-1".to_string(),
        ..Default::default()
    });
    insert_active_session_for_test(&state, active);

    {
        let mut caches = state.window_mode.caches.lock().unwrap();
        let cache = caches.entry_mut(88);
        cache.session_id = Some(88);
        cache.display_scheme = WindowDisplaySchemeMode::PhysicalScreen;
    }
    assert!(apply_virtual_display_error_state(&state, 88, active_gen).is_none());

    let seq_virt = state
        .window_mode
        .record_display_scheme_pref_intent(WindowDisplaySchemeMode::VirtualDisplay);
    {
        let mut caches = state.window_mode.caches.lock().unwrap();
        let cache = caches.entry_mut(88);
        cache.display_scheme = WindowDisplaySchemeMode::VirtualDisplay;
        cache.window_mode_vd_requested = true;
    }
    assert!(apply_virtual_display_error_state(&state, 87, active_gen).is_none());
    assert!(apply_virtual_display_error_state(&state, 88, active_gen + 1).is_none());
    assert_eq!(
        state
            .window_mode
            .caches
            .lock()
            .unwrap()
            .get(88)
            .unwrap()
            .display_scheme,
        WindowDisplaySchemeMode::VirtualDisplay
    );

    let dir = std::env::temp_dir().join(format!(
        "rc-ui-b3-4-rollback-test-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let prefs_path = dir.join("prefs.json");
    let mut seed_prefs = rc_ui::app_prefs::AppPrefs {
        window_display_scheme: "virtual_display".to_string(),
        ..Default::default()
    };
    app_prefs::save_to_path(&prefs_path, &seed_prefs).expect("seed virtual_display on disk");
    *state.prefs.lock().unwrap() = seed_prefs.clone();

    let (dev_key, snap) = apply_virtual_display_error_state(&state, 88, active_gen)
        .expect("should revert virtual display runtime state");
    assert_eq!(dev_key.as_deref(), Some("mac-mini-1"));
    assert_eq!(snap.display_scheme, WindowDisplaySchemeMode::PhysicalScreen);
    assert!(
        !state
            .window_mode
            .caches
            .lock()
            .unwrap()
            .get(88)
            .unwrap()
            .window_mode_vd_requested
    );
    // 瞬态 VirtualDisplayError 仅回退当前会话运行态并置位 vd_auto_suppressed，绝不覆写已持久化的偏好意图与磁盘文件。
    assert!(
        state
            .window_mode
            .caches
            .lock()
            .unwrap()
            .get(88)
            .unwrap()
            .vd_auto_suppressed
    );
    assert_eq!(
        state
            .window_mode
            .resolve_display_scheme_for_prefs(&rc_ui::app_prefs::AppPrefs::default(), ""),
        super::ResolvedDisplayScheme {
            scheme: WindowDisplaySchemeMode::VirtualDisplay,
            explicit: true,
        }
    );
    assert_eq!(
        app_prefs::load_from_path(&prefs_path).window_display_scheme,
        "virtual_display"
    );

    // 验证按设备隔离持久化：mac-mini-1 切到 virtual_display 不影响 macbook-pro-1，且旧 seq 无法覆盖新 seq。
    let seq_mini_v = state.window_mode.next_device_display_scheme_seq();
    {
        let mut caches = state.window_mode.caches.lock().unwrap();
        caches.record_device_scheme_intent(
            "mac-mini-1",
            seq_mini_v,
            WindowDisplaySchemeMode::VirtualDisplay,
        );
    }
    let seq_mini_p = state.window_mode.next_device_display_scheme_seq();
    {
        let mut caches = state.window_mode.caches.lock().unwrap();
        caches.record_device_scheme_intent(
            "mac-mini-1",
            seq_mini_p,
            WindowDisplaySchemeMode::PhysicalScreen,
        );
    }
    assert!(
        !persist_window_display_scheme_blocking_for_device(
            &state,
            Some(&prefs_path),
            Some("mac-mini-1"),
            seq_mini_v
        ),
        "过期 seq 必须跳过写盘，绝不覆盖更新意图"
    );
    assert!(persist_window_display_scheme_blocking_for_device(
        &state,
        Some(&prefs_path),
        Some("mac-mini-1"),
        seq_mini_p
    ));
    let loaded = app_prefs::load_from_path(&prefs_path);
    assert_eq!(
        loaded.window_display_scheme_for_device("mac-mini-1"),
        Some("physical_screen")
    );
    assert_eq!(
        loaded.window_display_scheme_for_device("macbook-pro-1"),
        None,
        "写入 mac-mini-1 绝不能污染其他设备偏好"
    );
    assert_eq!(
        state
            .window_mode
            .resolve_display_scheme_for_prefs(&loaded, "mac-mini-1"),
        super::ResolvedDisplayScheme {
            scheme: WindowDisplaySchemeMode::PhysicalScreen,
            explicit: true,
        }
    );
    assert_eq!(
        state
            .window_mode
            .resolve_display_scheme_for_prefs(&loaded, "macbook-pro-1"),
        super::ResolvedDisplayScheme {
            scheme: WindowDisplaySchemeMode::PhysicalScreen,
            explicit: false,
        }
    );

    seed_prefs.window_display_scheme = "physical_screen".to_string();
    seed_prefs.lock_on_exit = true;
    app_prefs::save_to_path(&prefs_path, &seed_prefs).expect("update disk lock_on_exit");
    state.set_service_proxy(true);
    let seq_noop = state
        .window_mode
        .record_display_scheme_pref_intent(WindowDisplaySchemeMode::PhysicalScreen);
    assert!(persist_window_display_scheme_blocking_for_device(
        &state,
        Some(&prefs_path),
        None,
        seq_noop
    ));
    assert!(state.prefs.lock().unwrap().lock_on_exit);
    assert!(seq_virt > 0);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn b4_on_session_attached_applies_saved_display_scheme_and_preserves_same_device_rescue_on_reconnect(
) {
    let state = AppState::new_for_test();
    let handle = Arc::new(SessionHandle::spawn(UiSessionConfig {
        connect_addr: SocketAddr::from(([127, 0, 0, 1], 1)),
        tools_only: true,
        ..Default::default()
    }));

    // 1. 新会话连接：注入持久化偏好 VirtualDisplay 并初始化 sid = 10 独立缓存。
    on_session_attached(
        &state,
        &handle,
        false,
        10,
        "dev-a",
        "Mac mini",
        false,
        true,
        "preset-1".to_string(),
        super::ResolvedDisplayScheme {
            scheme: WindowDisplaySchemeMode::VirtualDisplay,
            explicit: true,
        },
    );
    assert_eq!(
        state
            .window_mode
            .caches
            .lock()
            .unwrap()
            .get(10)
            .unwrap()
            .display_scheme,
        WindowDisplaySchemeMode::VirtualDisplay
    );

    // 2. 用户在本会话打开应用后点击紧急救窗（rescue_to_main = true：仅改本次 cache 为 PhysicalScreen，不改 prefs）
    state
        .window_mode
        .track_desired_app_for_session(10, "com.apple.Safari");
    state
        .window_mode
        .caches
        .lock()
        .unwrap()
        .entry_mut(10)
        .display_scheme = WindowDisplaySchemeMode::PhysicalScreen;

    // 3. 同槽位同设备自动重连（sid = 10 不变）：保留本次救窗后的 PhysicalScreen，避免重连把救回的窗口再次拉进虚拟屏。
    on_session_attached(
        &state,
        &handle,
        false,
        10,
        "dev-a",
        "Mac mini",
        false,
        true,
        "preset-1".to_string(),
        super::ResolvedDisplayScheme {
            scheme: WindowDisplaySchemeMode::VirtualDisplay,
            explicit: true,
        },
    );
    assert_eq!(
        state
            .window_mode
            .caches
            .lock()
            .unwrap()
            .get(10)
            .unwrap()
            .display_scheme,
        WindowDisplaySchemeMode::PhysicalScreen
    );

    // 4. 并发打开第 2 台设备（sid = 12）时，两台设备各自维护独立缓存互不覆盖！
    on_session_attached(
        &state,
        &handle,
        false,
        12,
        "dev-b",
        "Mac Studio",
        false,
        true,
        "preset-1".to_string(),
        super::ResolvedDisplayScheme {
            scheme: WindowDisplaySchemeMode::VirtualDisplay,
            explicit: true,
        },
    );
    {
        let caches = state.window_mode.caches.lock().unwrap();
        assert_eq!(caches.get(10).unwrap().device_key.as_deref(), Some("dev-a"));
        assert_eq!(
            caches.get(10).unwrap().display_scheme,
            WindowDisplaySchemeMode::PhysicalScreen
        );
        assert_eq!(caches.get(12).unwrap().device_key.as_deref(), Some("dev-b"));
        assert_eq!(
            caches.get(12).unwrap().display_scheme,
            WindowDisplaySchemeMode::VirtualDisplay
        );
    }

    // 5. 仅清理 sid = 10 时，sid = 12 完整保留不受影响。
    let _ = reset_window_mode_for_new_connect_state(&state, 10);
    {
        let caches = state.window_mode.caches.lock().unwrap();
        assert!(caches.get(10).is_none());
        assert_eq!(caches.get(12).unwrap().device_key.as_deref(), Some("dev-b"));
        assert_eq!(
            caches.get(12).unwrap().display_scheme,
            WindowDisplaySchemeMode::VirtualDisplay
        );
    }
}

#[test]
fn fullscreen_virtual_display_error_does_not_clobber_persisted_window_display_scheme() {
    let state = AppState::new_for_test();
    let dir = std::env::temp_dir().join(format!(
        "rc-ui-fs-vd-err-guard-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let prefs_path = dir.join("prefs.json");
    let seed_prefs = rc_ui::app_prefs::AppPrefs {
        window_display_scheme: "virtual_display".to_string(),
        ..Default::default()
    };
    app_prefs::save_to_path(&prefs_path, &seed_prefs).expect("seed virtual_display");
    *state.prefs.lock().unwrap() = seed_prefs;
    let seq_before = state
        .window_mode
        .record_display_scheme_pref_intent(WindowDisplaySchemeMode::VirtualDisplay);

    let handle = Arc::new(SessionHandle::spawn(UiSessionConfig {
        connect_addr: SocketAddr::from(([127, 0, 0, 1], 1)),
        tools_only: false,
        ..Default::default()
    }));
    on_session_attached(
        &state,
        &handle,
        false,
        55,
        "dev-fs",
        "Mac mini",
        false,
        true,
        "preset-1".to_string(),
        super::ResolvedDisplayScheme {
            scheme: WindowDisplaySchemeMode::VirtualDisplay,
            explicit: true,
        },
    );
    let mut active = ActiveSession::new(55, handle, false);
    let active_gen = active.handle_gen;
    active.set_meta(ActiveSessionMeta {
        device_key: "dev-fs".to_string(),
        tools_only: false,
        ..Default::default()
    });
    insert_active_session_for_test(&state, active);

    assert!(
        apply_virtual_display_error_state(&state, 55, active_gen).is_none(),
        "fullscreen VirtualDisplayError must not trigger window-mode fallback"
    );
    assert_eq!(
        state
            .window_mode
            .caches
            .lock()
            .unwrap()
            .get(55)
            .unwrap()
            .display_scheme,
        WindowDisplaySchemeMode::VirtualDisplay
    );
    assert_eq!(
        state.window_mode.latest_display_scheme_pref_intent(),
        (seq_before, WindowDisplaySchemeMode::VirtualDisplay)
    );
    assert_eq!(
        app_prefs::load_from_path(&prefs_path).window_display_scheme,
        "virtual_display"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn multi_session_concurrent_window_mode_isolates_caches_proxies_and_picker() {
    use rc_ui::display_ctrl::{WindowKind, WindowTopologyItem, WindowTopologyState};

    let state = AppState::new_for_test();
    let h1 = Arc::new(SessionHandle::spawn(UiSessionConfig {
        connect_addr: SocketAddr::from(([127, 0, 0, 1], 1)),
        tools_only: true,
        ..Default::default()
    }));
    let h2 = Arc::new(SessionHandle::spawn(UiSessionConfig {
        connect_addr: SocketAddr::from(([127, 0, 0, 1], 1)),
        tools_only: true,
        ..Default::default()
    }));
    on_session_attached(
        &state,
        &h1,
        false,
        1,
        "dev-1",
        "MacBook A",
        false,
        true,
        "preset-1".to_string(),
        super::ResolvedDisplayScheme {
            scheme: WindowDisplaySchemeMode::PhysicalScreen,
            explicit: false,
        },
    );
    on_session_attached(
        &state,
        &h2,
        true,
        2,
        "dev-2",
        "Mac Studio B",
        false,
        true,
        "preset-2".to_string(),
        super::ResolvedDisplayScheme {
            scheme: WindowDisplaySchemeMode::VirtualDisplay,
            explicit: true,
        },
    );
    let mut a1 = ActiveSession::new(1, h1, false);
    a1.meta.device_key = "dev-1".to_string();
    let mut a2 = ActiveSession::new(2, h2, true);
    a2.meta.device_key = "dev-2".to_string();
    insert_active_session_for_test(&state, a1);
    insert_active_session_for_test(&state, a2);

    // 两台设备并发打开同名 app_id 与同号 window_id，互不干扰。
    let item = |wid: u32, app: &str| WindowTopologyItem {
        window_id: wid,
        stream_id: 1,
        app_id: app.to_string(),
        parent_window_id: None,
        kind: WindowKind::Main,
        state: WindowTopologyState::Normal,
        rel_x: 0,
        rel_y: 0,
        rel_w: 800,
        rel_h: 600,
        scale_factor: 200,
        title: app.to_string(),
        z_order: 1,
        resizable: true,
        is_overlay_preview: false,
        live_icon_hash: None,
        content_inset: None,
    };
    state
        .window_mode
        .track_desired_app_for_session(1, "com.apple.Notes");
    state
        .window_mode
        .track_desired_app_for_session(2, "com.apple.Notes");
    state
        .dock_proxies
        .handle_topology_update_for_session(1, 1, &[item(100, "com.apple.Notes")])
        .expect("sid 1 topology");
    state
        .dock_proxies
        .handle_topology_update_for_session(2, 1, &[item(100, "com.apple.Notes")])
        .expect("sid 2 topology");

    let snap1 = state
        .window_mode
        .snapshot_for_session(&state.dock_proxies, 1);
    let snap2 = state
        .window_mode
        .snapshot_for_session(&state.dock_proxies, 2);
    assert_eq!(snap1.session_id, Some(1));
    assert_eq!(snap1.active_apps, vec!["com.apple.Notes".to_string()]);
    assert!(!snap1.watch_only);
    assert_eq!(snap2.session_id, Some(2));
    assert_eq!(snap2.active_apps, vec!["com.apple.Notes".to_string()]);
    assert!(snap2.watch_only);

    // 选择器切到 sid=2 时，结束 sid=1 绝不能关闭 sid=2 的选择器或清理 sid=2 的代理。
    assert_eq!(state.window_mode.set_picker_open(true, Some(1)), None);
    assert_eq!(state.window_mode.set_picker_open(true, Some(2)), Some(1));
    assert!(state.window_mode.is_picker_open_for_session(2));

    let (had1, ended1) = on_session_ended_terminal_state(&state, 1);
    assert!(had1);
    assert_eq!(ended1.session_id, Some(1));
    assert!(ended1.active_apps.is_empty());
    assert!(!state.dock_proxies.has_active_proxies_for_session(1));
    assert!(state.dock_proxies.has_active_proxies_for_session(2));
    assert!(state.window_mode.is_picker_open_for_session(2));
    assert_eq!(
        state
            .window_mode
            .snapshot_for_session(&state.dock_proxies, 2)
            .desired_apps,
        vec!["com.apple.Notes".to_string()]
    );

    // P0-1 回归：对仍在线的只读会话 sid=2 调用 close_all_proxies_for_session_silent 必须关闭其代理，
    // 但完整保留 watch_only=true 与会话设备名，绝不发生安全降级或元数据丢失。
    assert!(state.dock_proxies.close_all_proxies_for_session_silent(2));
    assert!(!state.dock_proxies.has_active_proxies_for_session(2));
    assert!(
        state.dock_proxies.is_watch_only_for_session(2),
        "P0-1: close_all_proxies_for_session_silent must preserve watch_only gate"
    );
    assert_eq!(
        state
            .dock_proxies
            .remote_device_name_for_session(2)
            .as_deref(),
        Some("Mac Studio B")
    );

    // P1-3 回归：处于 OPEN_UNBOUND 态时，旧目标 sid=1 的 set_picker_open(false, Some(1)) 绝不误关新选择器；
    // bind_unbound_picker_to_session(2) 则可原子完成绑定。
    state.window_mode.set_picker_open(true, None);
    assert!(state.window_mode.is_picker_open());
    assert_eq!(state.window_mode.set_picker_open(false, Some(1)), Some(1));
    assert!(
        state.window_mode.is_picker_open(),
        "P1-3: closing stale sid=1 must not close OPEN_UNBOUND picker"
    );
    state.window_mode.bind_unbound_picker_to_session(2);
    assert!(state.window_mode.is_picker_open_for_session(2));
}

#[test]
fn strategy2_auto_display_scheme_handles_ordering_windows_explicit_and_suppression() {
    use super::{reconcile_auto_display_scheme, ResolvedDisplayScheme, WindowModeCache};

    let mac_caps = WindowModeCapabilities {
        supports_window_mode: true,
        max_window_streams: 8,
        supports_window_virtual_display: Some(true),
        ..WindowModeCapabilities::default()
    };
    let win_caps = WindowModeCapabilities {
        supports_window_mode: true,
        max_window_streams: 8,
        supports_window_virtual_display: Some(false),
        ..WindowModeCapabilities::default()
    };
    let legacy_caps = WindowModeCapabilities {
        supports_window_mode: true,
        max_window_streams: 8,
        supports_window_virtual_display: None,
        ..WindowModeCapabilities::default()
    };

    // 1) 顺序 A：DisplayConfig(1x) 先到 -> Caps(macOS Some(true)) 后到 -> 自动切 VirtualDisplay。
    let mut c1 = WindowModeCache {
        host_display_hidpi: Some(false),
        ..WindowModeCache::default()
    };
    assert!(!reconcile_auto_display_scheme(&mut c1, false));
    c1.capabilities_received = true;
    c1.capabilities = mac_caps;
    assert!(reconcile_auto_display_scheme(&mut c1, false));
    assert_eq!(c1.display_scheme, WindowDisplaySchemeMode::VirtualDisplay);
    assert!(!c1.display_scheme_explicit);

    // 1b) 1x 显示器换成 2x Retina（host_display_hidpi=Some(true)）且未开窗 -> 自动回 PhysicalScreen。
    c1.host_display_hidpi = Some(true);
    assert!(reconcile_auto_display_scheme(&mut c1, false));
    assert_eq!(c1.display_scheme, WindowDisplaySchemeMode::PhysicalScreen);

    // 2) 顺序 B：Caps(macOS Some(true)) 先到 -> DisplayConfig(1x) 后到 -> 自动切 VirtualDisplay。
    let mut c2 = WindowModeCache {
        capabilities_received: true,
        capabilities: mac_caps,
        ..WindowModeCache::default()
    };
    assert!(!reconcile_auto_display_scheme(&mut c2, false));
    c2.host_display_hidpi = Some(false);
    assert!(reconcile_auto_display_scheme(&mut c2, false));
    assert_eq!(c2.display_scheme, WindowDisplaySchemeMode::VirtualDisplay);

    // 3) Windows 宿主机（Some(false)）：即便 1x 且 cache 初始误处 VirtualDisplay，也必须收敛回 PhysicalScreen。
    let mut c_win = WindowModeCache {
        display_scheme: WindowDisplaySchemeMode::VirtualDisplay,
        display_scheme_explicit: true,
        window_mode_vd_requested: true,
        capabilities_received: true,
        capabilities: win_caps,
        host_display_hidpi: Some(false),
        ..WindowModeCache::default()
    };
    assert!(reconcile_auto_display_scheme(&mut c_win, false));
    assert_eq!(
        c_win.display_scheme,
        WindowDisplaySchemeMode::PhysicalScreen
    );
    assert!(!c_win.window_mode_vd_requested);

    // 4) 老版本宿主（None）：保守不自动强切。
    let mut c_legacy = WindowModeCache {
        capabilities_received: true,
        capabilities: legacy_caps,
        host_display_hidpi: Some(false),
        ..WindowModeCache::default()
    };
    assert!(!reconcile_auto_display_scheme(&mut c_legacy, false));
    assert_eq!(
        c_legacy.display_scheme,
        WindowDisplaySchemeMode::PhysicalScreen
    );

    // 5) 用户显式选过 PhysicalScreen、本会话报错/救窗抑制、已开窗或 watch_only 时均禁止自动切入。
    for (desc, mut cache, watch_only) in [
        (
            "explicit",
            WindowModeCache {
                display_scheme_explicit: true,
                capabilities_received: true,
                capabilities: mac_caps,
                host_display_hidpi: Some(false),
                ..WindowModeCache::default()
            },
            false,
        ),
        (
            "vd_auto_suppressed",
            WindowModeCache {
                vd_auto_suppressed: true,
                capabilities_received: true,
                capabilities: mac_caps,
                host_display_hidpi: Some(false),
                ..WindowModeCache::default()
            },
            false,
        ),
        (
            "has_open_app",
            WindowModeCache {
                desired_open_apps: vec!["com.apple.Safari".to_string()],
                capabilities_received: true,
                capabilities: mac_caps,
                host_display_hidpi: Some(false),
                ..WindowModeCache::default()
            },
            false,
        ),
        (
            "watch_only",
            WindowModeCache {
                capabilities_received: true,
                capabilities: mac_caps,
                host_display_hidpi: Some(false),
                ..WindowModeCache::default()
            },
            true,
        ),
    ] {
        assert!(
            !reconcile_auto_display_scheme(&mut cache, watch_only),
            "case {desc} must not auto-switch to VirtualDisplay"
        );
        assert_eq!(
            cache.display_scheme,
            WindowDisplaySchemeMode::PhysicalScreen
        );
    }

    // 6) resolve_display_scheme_for_prefs：未按设备显式保存的旧 prefs.json（默认 physical_screen）返回 explicit=false；
    //    已按设备保存的返回 explicit=true。
    let state = AppState::new_for_test();
    let mut prefs = rc_ui::app_prefs::AppPrefs::default();
    assert_eq!(
        state
            .window_mode
            .resolve_display_scheme_for_prefs(&prefs, "mac-mini-1"),
        ResolvedDisplayScheme {
            scheme: WindowDisplaySchemeMode::PhysicalScreen,
            explicit: false,
        }
    );
    prefs.set_window_display_scheme_for_device("mac-mini-1", "physical_screen");
    assert_eq!(
        state
            .window_mode
            .resolve_display_scheme_for_prefs(&prefs, "mac-mini-1"),
        ResolvedDisplayScheme {
            scheme: WindowDisplaySchemeMode::PhysicalScreen,
            explicit: true,
        }
    );

    // 7) Defect 2/3 回归：
    //    - 仅由 reconcile_auto_display_scheme 自动切换为 VirtualDisplay 时 display_scheme_auto == true；
    //    - 懒创建的 entry_mut（即使 default_display_scheme == VirtualDisplay）绝不误报 display_scheme_auto == true；
    //    - rebind_intent(PhysicalScreen) 推进 seq 取消旧目录写盘，但不将匿名会话误标为 explicit=true。
    assert!(c2.display_scheme_auto);
    assert!(!c1.display_scheme_auto);
    assert!(!c_win.display_scheme_auto);

    let (rt_vd, coord_vd) = super::WindowModeRuntime::new_with_coordinator(
        false,
        WindowDisplaySchemeMode::VirtualDisplay,
        None,
    );
    {
        let mut caches = rt_vd.caches.lock().unwrap();
        let _ = caches.entry_mut(99);
    }
    assert!(
        !rt_vd.snapshot_for_session(&coord_vd, 99).display_scheme_auto,
        "lazy entry_mut with legacy default VirtualDisplay must not falsely report display_scheme_auto"
    );

    let seq_rebind = state
        .window_mode
        .record_display_scheme_rebind_intent(WindowDisplaySchemeMode::PhysicalScreen);
    assert!(seq_rebind > 0);
    assert_eq!(
        state
            .window_mode
            .resolve_display_scheme_for_prefs(&rc_ui::app_prefs::AppPrefs::default(), ""),
        ResolvedDisplayScheme {
            scheme: WindowDisplaySchemeMode::PhysicalScreen,
            explicit: false,
        }
    );
}
