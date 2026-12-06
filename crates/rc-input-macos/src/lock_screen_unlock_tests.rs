use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use super::{
    ascii_to_macos_keycode, type_password_with_poster, LockScreenTypeOutcome, LockScreenTypeTiming,
};
use crate::error::InputError;
use crate::keymap::{virtual_keycode, Key};
use crate::plan::{EventPoster, PlannedEvent};

fn kc(key: Key) -> u16 {
    virtual_keycode(key).unwrap()
}

#[derive(Default)]
struct RecordingPoster {
    events: Vec<PlannedEvent>,
    unicode_chunks: Vec<Vec<u16>>,
}

impl EventPoster for RecordingPoster {
    fn post(&mut self, planned: &PlannedEvent) -> Result<(), InputError> {
        self.events.push(*planned);
        Ok(())
    }

    fn post_unicode_utf16_chunk(&mut self, utf16_chunk: &[u16]) -> Result<(), InputError> {
        self.unicode_chunks.push(utf16_chunk.to_vec());
        Ok(())
    }
}

fn zero_timing() -> LockScreenTypeTiming {
    LockScreenTypeTiming {
        wake_ui_wait: Duration::ZERO,
        poll_step: Duration::ZERO,
        after_clear_wait: Duration::ZERO,
        inter_key_delay: Duration::ZERO,
    }
}

#[test]
fn all_printable_ascii_characters_map_to_valid_macos_keycodes() {
    for byte in 0x20u8..=0x7Eu8 {
        let ch = char::from(byte);
        let mapped = ascii_to_macos_keycode(ch);
        assert!(
            mapped.is_some(),
            "printable ASCII char {:?} (0x{byte:02x}) must map to a macOS keycode",
            ch
        );
    }
    assert_eq!(ascii_to_macos_keycode('a'), Some((kc(Key::A), false)));
    assert_eq!(ascii_to_macos_keycode('A'), Some((kc(Key::A), true)));
    assert_eq!(ascii_to_macos_keycode('!'), Some((kc(Key::Digit1), true)));
    assert_eq!(ascii_to_macos_keycode('中'), None);
}

#[test]
fn type_password_aborts_immediately_if_already_unlocked() {
    let mut poster = RecordingPoster::default();
    let cancel = AtomicBool::new(false);
    let res = type_password_with_poster(&mut poster, "Ab1!", &cancel, || false, zero_timing())
        .expect("should not error");
    assert_eq!(res, LockScreenTypeOutcome::AlreadyUnlocked);
    assert!(poster.events.is_empty());
    assert!(poster.unicode_chunks.is_empty());
}

#[test]
fn type_password_aborts_if_cancelled_or_unlocked_mid_flight() {
    let mut poster = RecordingPoster::default();
    let cancel = AtomicBool::new(true);
    let res = type_password_with_poster(&mut poster, "Ab1!", &cancel, || true, zero_timing())
        .expect("should not error");
    assert_eq!(res, LockScreenTypeOutcome::Cancelled);
    assert!(poster.events.is_empty());

    // 模拟在唤醒/清空后第 4 次锁屏检查时已解锁：不得发送 Return。
    let cancel2 = AtomicBool::new(false);
    let checks = AtomicUsize::new(0);
    let res2 = type_password_with_poster(
        &mut poster,
        "abcdefgh",
        &cancel2,
        || checks.fetch_add(1, Ordering::AcqRel) < 3,
        zero_timing(),
    )
    .expect("should not error");
    assert_eq!(res2, LockScreenTypeOutcome::AlreadyUnlocked);
    assert!(!poster.events.iter().any(|ev| matches!(
        ev,
        PlannedEvent::Key { keycode, .. } if *keycode == kc(Key::Return)
    )));
}

#[test]
fn type_password_emits_wake_clear_shifted_ascii_unicode_and_return() {
    let mut poster = RecordingPoster::default();
    let cancel = AtomicBool::new(false);
    let res = type_password_with_poster(&mut poster, "aB!密", &cancel, || true, zero_timing())
        .expect("type password succeeds");
    assert_eq!(res, LockScreenTypeOutcome::Submitted);
    assert_eq!(poster.unicode_chunks, vec![vec!['密' as u16]]);
    // 首事件为唤醒 Shift 按下，末事件为 Return 抬起。
    assert_eq!(
        poster.events.first(),
        Some(&PlannedEvent::Key {
            keycode: kc(Key::LeftShift),
            pressed: true,
        })
    );
    assert_eq!(
        poster.events.last(),
        Some(&PlannedEvent::Key {
            keycode: kc(Key::Return),
            pressed: false,
        })
    );
}
