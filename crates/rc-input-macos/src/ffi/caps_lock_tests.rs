use super::*;
use crate::ffi::CgPoster;
use crate::plan::PlannedEvent;
use core_graphics::event::{CGEventFlags, CGEventType};

#[test]
fn fake_caps_lock_backend_tracks_reads_writes_and_failure_mode() {
    let mut ok_backend = FakeCapsLockBackend::new(false);
    assert_eq!(ok_backend.get_caps_lock(), Some(false));
    ok_backend.set_caps_lock(true).unwrap();
    assert_eq!(ok_backend.get_caps_lock(), Some(true));
    assert_eq!(ok_backend.set_calls(), vec![true]);

    let mut fail_backend = FakeCapsLockBackend::failing(true);
    assert!(fail_backend.set_caps_lock(false).is_err());
    assert!(fail_backend.state());
    assert_eq!(fail_backend.set_calls(), vec![false]);
}

#[test]
fn current_caps_lock_state_is_safe_and_non_panicking() {
    let _ = current_caps_lock_state();
}

/// 真机硬件验证（需在 `./scripts/macos-dev-run.sh test rc-input-macos -- --ignored --nocapture` 下执行）：
/// 1. 验证 `IokitCapsLockBackend` 真实读写并翻转 macOS `kIOHIDCapsLockState`；
/// 2. 验证 `CgPoster` 在 CapsLock 开启时构造的 `Private` 源 `KeyA` 携带 `CGEventFlagAlphaShift`；
/// 3. 无论断言是否通过，RAII guard 必将本机 CapsLock 还原回测试前的原始状态。
#[test]
#[ignore = "mutates real macOS CapsLock hardware state; run via scripts/macos-dev-run.sh"]
fn iokit_caps_lock_roundtrip_and_private_poster_alpha_shift_real_machine() {
    let _guard = crate::rm_lock::REAL_MACHINE
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut backend = IokitCapsLockBackend::new();
    let initial = backend
        .query_iokit_lock_state()
        .expect("IOHIDGetModifierLockState must succeed on macOS");

    struct RestoreGuard {
        initial: bool,
    }
    impl Drop for RestoreGuard {
        fn drop(&mut self) {
            let mut b = IokitCapsLockBackend::new();
            let _ = b.set_caps_lock(self.initial);
        }
    }
    let _restore = RestoreGuard { initial };

    let toggled = !initial;
    backend
        .set_caps_lock(toggled)
        .expect("IOHIDSetModifierLockState must succeed");
    assert_eq!(
        backend
            .query_iokit_lock_state()
            .expect("query after toggle"),
        toggled,
        "IOHIDGetModifierLockState must reflect toggled CapsLock immediately"
    );

    // 验证 CgPoster 对 0x39 down/up 与 Private 源 KeyA 的 AlphaShift 随动
    let mut poster = CgPoster::new().expect("CgPoster::new");
    let _ = poster
        .sync_caps_lock_state(Some(true))
        .expect("sync_caps_lock_state(true)");
    let key_a_on = poster
        .build_cg_event(&PlannedEvent::Key {
            keycode: 0x00,
            pressed: true,
        })
        .unwrap()
        .expect("KeyA must build event");
    assert_eq!(key_a_on.get_type() as u32, CGEventType::KeyDown as u32);
    assert_ne!(
        key_a_on.get_flags().bits() & CGEventFlags::CGEventFlagAlphaShift.bits(),
        0,
        "Private-source KeyA must carry CGEventFlagAlphaShift when CapsLock is ON"
    );

    // pressed=false for CapsLock (0x39) is an idempotent no-op
    assert!(poster
        .build_cg_event(&PlannedEvent::Key {
            keycode: 0x39,
            pressed: false,
        })
        .unwrap()
        .is_none());

    // pressed=true for CapsLock (0x39) flips true -> false via IOKit
    let ev_flip = poster
        .build_cg_event(&PlannedEvent::Key {
            keycode: 0x39,
            pressed: true,
        })
        .unwrap();
    assert!(ev_flip.is_none(), "IOKit success path returns Ok(None)");
    let key_a_off = poster
        .build_cg_event(&PlannedEvent::Key {
            keycode: 0x00,
            pressed: true,
        })
        .unwrap()
        .expect("KeyA must build event");
    assert_eq!(
        key_a_off.get_flags().bits() & CGEventFlags::CGEventFlagAlphaShift.bits(),
        0,
        "Private-source KeyA must clear CGEventFlagAlphaShift immediately after CapsLock turns OFF"
    );
}
