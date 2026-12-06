use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use super::{
    parse_journal_json, recover_from_journal_at, remove_journal, serialize_journal_json,
    write_journal_atomic, SavedMuteMap,
};

static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

fn unique_test_journal_path(label: &str) -> PathBuf {
    let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir()
        .join(format!(
            "rc-audio-mute-test-{}-{seq}-{label}",
            std::process::id()
        ))
        .join("host-audio-mute-recovery.json")
}

#[test]
fn journal_json_roundtrip_and_atomic_write_and_remove() {
    let mut saved: SavedMuteMap = HashMap::new();
    saved.insert(42, vec![(0, 0)]);
    saved.insert(108, vec![(1, 0), (2, 1)]);

    let json = serialize_journal_json(&saved);
    let parsed = parse_journal_json(&json).expect("valid journal json");
    assert_eq!(parsed, saved);

    let path = unique_test_journal_path("roundtrip");
    write_journal_atomic(&path, &saved).expect("atomic write");
    assert!(path.exists());

    let content = fs::read_to_string(&path).expect("read back");
    assert_eq!(parse_journal_json(&content), Some(saved));

    remove_journal(&path);
    assert!(!path.exists());
    // Idempotent removal when already gone.
    remove_journal(&path);
    if let Some(dir) = path.parent() {
        let _ = fs::remove_dir_all(dir);
    }
}

#[test]
fn startup_recovery_restores_saved_devices_and_removes_stale_journal() {
    let path = unique_test_journal_path("recover-ok");
    let mut saved: SavedMuteMap = HashMap::new();
    saved.insert(55, vec![(0, 0)]);
    saved.insert(77, vec![(1, 1), (2, 0)]);
    write_journal_atomic(&path, &saved).expect("write journal");

    let mut applied: Vec<(u32, u32, u32)> = Vec::new();
    let mut fallback_called = false;
    let recovered = recover_from_journal_at(
        &path,
        |dev, el, val| {
            applied.push((dev, el, val));
            Ok(())
        },
        || fallback_called = true,
    );
    assert!(recovered);
    assert!(!fallback_called);
    assert!(
        !path.exists(),
        "stale journal must be removed after recovery"
    );
    applied.sort_unstable();
    assert_eq!(applied, vec![(55, 0, 0), (77, 1, 1), (77, 2, 0)]);

    // Second startup sees no journal -> no-op.
    assert!(!recover_from_journal_at(
        &path,
        |_, _, _| panic!("must not run when journal is absent"),
        || panic!("must not fallback when journal is absent"),
    ));
    if let Some(dir) = path.parent() {
        let _ = fs::remove_dir_all(dir);
    }
}

#[test]
fn startup_recovery_falls_back_to_default_output_unmute_when_device_id_changed_after_reboot() {
    let path = unique_test_journal_path("recover-fallback");
    let mut saved: SavedMuteMap = HashMap::new();
    saved.insert(999, vec![(0, 0)]);
    write_journal_atomic(&path, &saved).expect("write journal");

    let mut fallback_called = false;
    let recovered = recover_from_journal_at(
        &path,
        |_dev, _el, _val| Err("device id reassigned after reboot".to_string()),
        || fallback_called = true,
    );
    assert!(recovered);
    assert!(
        fallback_called,
        "must unmute current default output device when saved AudioObjectID is stale"
    );
    assert!(!path.exists());
    if let Some(dir) = path.parent() {
        let _ = fs::remove_dir_all(dir);
    }
}

#[test]
fn startup_recovery_cleans_up_malformed_journal_without_panicking() {
    let path = unique_test_journal_path("malformed");
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("mkdir");
    }
    fs::write(&path, "{not-valid-json").expect("write malformed");

    let recovered = recover_from_journal_at(
        &path,
        |_, _, _| Ok(()),
        || panic!("malformed journal must not trigger fallback"),
    );
    assert!(!recovered);
    assert!(!path.exists(), "malformed journal must be cleaned up");
    if let Some(dir) = path.parent() {
        let _ = fs::remove_dir_all(dir);
    }
}
