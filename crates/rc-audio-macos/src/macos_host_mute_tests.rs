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

#[test]
fn follow_default_output_device_snapshots_mutes_new_device_and_preserves_original_on_repeat() {
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::sync::Mutex;

    let path = unique_test_journal_path("follow-switch");
    let saved = Mutex::new(HashMap::new());
    let hw_state = RefCell::new(HashMap::from([((100, 0), 0), ((200, 0), 0)]));

    let dev1 = super::follow_default_output_device_with(
        &saved,
        &path,
        || Ok(100),
        |_| vec![0],
        |d, e| hw_state.borrow().get(&(d, e)).copied(),
        |d, e, v| {
            hw_state.borrow_mut().insert((d, e), v);
            Ok(())
        },
    )
    .expect("mute device 100");
    assert_eq!(dev1, 100);
    assert_eq!(hw_state.borrow().get(&(100, 0)), Some(&1));

    // 默认输出切换至耳机设备 200：自动快照原值 0、写入静音 1，且持久化 journal 同时包含 100 与 200
    let dev2 = super::follow_default_output_device_with(
        &saved,
        &path,
        || Ok(200),
        |_| vec![0],
        |d, e| hw_state.borrow().get(&(d, e)).copied(),
        |d, e, v| {
            hw_state.borrow_mut().insert((d, e), v);
            Ok(())
        },
    )
    .expect("mute device 200");
    assert_eq!(dev2, 200);
    assert_eq!(hw_state.borrow().get(&(200, 0)), Some(&1));

    // 再次切回设备 100（此时硬件已被静音为 1）：不得覆盖首次快照的原始未静音值 0！
    let _ = super::follow_default_output_device_with(
        &saved,
        &path,
        || Ok(100),
        |_| vec![0],
        |d, e| hw_state.borrow().get(&(d, e)).copied(),
        |d, e, v| {
            hw_state.borrow_mut().insert((d, e), v);
            Ok(())
        },
    )
    .expect("re-mute device 100");

    let map = saved.lock().unwrap();
    assert_eq!(map.get(&100), Some(&vec![(0, 0)]));
    assert_eq!(map.get(&200), Some(&vec![(0, 0)]));
    let journal = fs::read_to_string(&path).expect("journal exists");
    let parsed = parse_journal_json(&journal).expect("parse journal");
    assert_eq!(parsed.get(&100), Some(&vec![(0, 0)]));
    assert_eq!(parsed.get(&200), Some(&vec![(0, 0)]));
    drop(map);

    // 退出恢复：所有会话期间切过的设备（100 和 200）全部恢复至原始状态 0，且恢复日志被清理
    super::restore_saved_audio_with(&saved, &path, |d, e, v| {
        hw_state.borrow_mut().insert((d, e), v);
        Ok(())
    });
    assert_eq!(hw_state.borrow().get(&(100, 0)), Some(&0));
    assert_eq!(hw_state.borrow().get(&(200, 0)), Some(&0));
    assert!(saved.lock().unwrap().is_empty());
    assert!(!path.exists(), "journal must be removed after restore");

    // 迟到唤醒保护：HOST_MUTE_ACTIVE == false 时绝不调用 HAL 也不重创恢复日志
    let inactive = std::sync::atomic::AtomicBool::new(false);
    let mut hal_called = false;
    let res = super::handle_follow_wakeup_with(
        &inactive,
        &saved,
        &path,
        || {
            hal_called = true;
            Ok(300)
        },
        |_| vec![0],
        |_, _| Some(0),
        |_, _, _| Ok(()),
    )
    .expect("inactive wakeup must return Ok(None)");
    assert_eq!(res, None);
    assert!(!hal_called, "inactive wakeup must not touch HAL");
    assert!(!path.exists(), "inactive wakeup must not recreate journal");

    if let Some(dir) = path.parent() {
        let _ = fs::remove_dir_all(dir);
    }
}
