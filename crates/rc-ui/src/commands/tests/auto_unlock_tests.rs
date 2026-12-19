use std::sync::{mpsc, Arc};

use rc_ui::auto_unlock::AutoDesktopUnlockSurface;
use rc_ui::session_bridge::{SessionHandle, SessionUpdate, UiSessionConfig};

use crate::commands::auto_unlock::{
    deliver_password_verify_result, resolve_auto_unlock_surface, session_cred_keys,
};
use crate::is_cacheable_session_snapshot;
use crate::state::{
    ActiveSession, ActiveSessionMeta, AppState, PendingPasswordVerify, SessionEntry,
    SessionTargetIdentity,
};

#[test]
fn resolve_auto_unlock_surface_distinguishes_desktop_window_mode_and_tools_only() {
    let state = AppState::default();
    assert_eq!(
        resolve_auto_unlock_surface(&state, 1, false),
        AutoDesktopUnlockSurface::Desktop
    );
    assert_eq!(
        resolve_auto_unlock_surface(&state, 1, true),
        AutoDesktopUnlockSurface::ToolsOnly
    );

    let _ = state.window_mode.set_picker_open(true, Some(1));
    assert_eq!(
        resolve_auto_unlock_surface(&state, 1, true),
        AutoDesktopUnlockSurface::WindowMode
    );
    // 另一路纯工具会话不受会话 1 的应用选择器影响
    assert_eq!(
        resolve_auto_unlock_surface(&state, 2, true),
        AutoDesktopUnlockSurface::ToolsOnly
    );
    let _ = state.window_mode.set_picker_open(false, Some(1));
    assert_eq!(
        resolve_auto_unlock_surface(&state, 1, true),
        AutoDesktopUnlockSurface::ToolsOnly
    );
}

#[test]
fn session_cred_keys_prefers_canonical_relay_id_and_preserves_legacy_fallback() {
    let handle = Arc::new(SessionHandle::spawn(UiSessionConfig {
        tools_only: true,
        mtls_config: Some(
            crate::state::multi_session_tests::ephemeral_test_mtls_bundle("604928235"),
        ),
        ..Default::default()
    }));
    let mut active = ActiveSession::with_handle_gen(1, 10, handle, false);
    active.set_meta(ActiveSessionMeta {
        target: "192.168.1.8:9901".to_string(),
        device_key: "lan:mac-mini-01".to_string(),
        relay_target_id: Some("604-928-235".to_string()),
        ..Default::default()
    });
    let (canonical, legacy) = session_cred_keys(&active).expect("valid cred keys");
    assert_eq!(canonical, "604928235");
    assert_eq!(legacy.as_deref(), Some("lan:mac-mini-01"));
}

#[test]
fn deliver_password_verify_result_guards_handle_gen_against_stale_replies() {
    let state = AppState::default();
    let entry = SessionEntry::new(9, &state.clipboard_broker, SessionTargetIdentity::default());
    let (tx, rx) = mpsc::sync_channel(1);
    {
        let mut slot = entry.state.lock().unwrap();
        slot.pending_password_verify = Some(PendingPasswordVerify { handle_gen: 42, tx });
    }

    // 错代次回复必须被忽略，不能消耗等待器
    deliver_password_verify_result(&entry, 41, false, true, Some("stale".to_string()), 0);
    assert!(rx.try_recv().is_err());

    // 匹配代次回复立即送达并清空等待器
    deliver_password_verify_result(&entry, 42, true, false, None, 0);
    let reply = rx.try_recv().expect("expected matching verify reply");
    assert!(reply.ok);
    assert!(!reply.invalid_password);
    assert!(entry
        .state
        .lock()
        .unwrap()
        .pending_password_verify
        .is_none());
}

#[test]
fn deliver_password_verify_result_drops_orphaned_timeout_replies_before_new_waiter() {
    let state = AppState::default();
    let entry = SessionEntry::new(
        10,
        &state.clipboard_broker,
        SessionTargetIdentity::default(),
    );
    let (tx, rx) = mpsc::sync_channel(1);
    {
        let mut slot = entry.state.lock().unwrap();
        slot.orphaned_verify_replies = 1;
        slot.pending_password_verify = Some(PendingPasswordVerify { handle_gen: 42, tx });
    }

    // 超时后晚到的旧 ok=true 回复必须被孤立计数吞掉，不能误放行后续新密码
    deliver_password_verify_result(&entry, 42, true, false, None, 0);
    assert!(rx.try_recv().is_err());
    assert_eq!(entry.state.lock().unwrap().orphaned_verify_replies, 0);

    // 下一条真正属于新请求的回复正常送达
    deliver_password_verify_result(&entry, 42, false, true, Some("wrong".to_string()), 0);
    let reply = rx.try_recv().expect("expected second verify reply");
    assert!(!reply.ok);
    assert!(reply.invalid_password);
}

#[test]
fn verify_system_password_result_is_excluded_from_lifecycle_snapshot_cache() {
    assert!(!is_cacheable_session_snapshot(
        &SessionUpdate::VerifySystemPasswordResult {
            ok: true,
            invalid_password: false,
            error: None,
            retry_after_secs: 0,
        }
    ));
}
