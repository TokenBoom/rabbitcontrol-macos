//! `prefs_general_tests` 单元测试。

use std::path::Path;

use rc_ui::app_prefs::{self};

use crate::state::AppState;

use crate::commands::prefs_general::{
    general_prefs_snapshot_from_prefs, is_macos_package_bundle, is_osascript_user_canceled,
    normalize_picked_dir_path, open_transfer_storage_dir_blocking, save_general_prefs_to_path,
    validate_transfer_dir_writable, GeneralPrefsPatch,
};
use crate::commands::tools_file::file_list_local_inner;

#[test]
fn general_prefs_file_transfer_dir_save_validate_and_fallback() {
    let base = std::env::temp_dir().join(format!(
        "rc-ui-general-transfer-dir-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let custom_dir = base.join("custom_downloads");
    let missing_dir = base.join("does_not_exist");
    let regular_file = base.join("not_a_dir.txt");
    let prefs_path = base.join("prefs.json");
    std::fs::create_dir_all(&custom_dir).expect("create custom_dir");
    std::fs::write(&regular_file, b"hello").expect("create regular_file");

    let state = AppState::new_for_test();
    let initial = general_prefs_snapshot_from_prefs(&state.prefs.lock().unwrap());
    assert!(initial.file_transfer_dir_is_default);
    assert!(!initial.file_transfer_dir.is_empty());

    // 1) Custom writable directory persists cleanly.
    let saved = save_general_prefs_to_path(
        &state,
        GeneralPrefsPatch {
            close_to_tray: Some(false),
            file_transfer_dir: Some(format!("{}/", custom_dir.display())),
            allow_wol: Some(true),
            ..Default::default()
        },
        &prefs_path,
    )
    .expect("saving writable custom dir should succeed");
    assert!(!saved.close_to_tray);
    assert!(saved.allow_wol);
    assert!(!saved.file_transfer_dir_is_default);
    assert_eq!(saved.file_transfer_dir, custom_dir.to_string_lossy());
    let on_disk = app_prefs::load_from_path(&prefs_path);
    assert_eq!(on_disk.resolved_file_transfer_dir(), custom_dir);
    assert!(!on_disk.close_to_tray);
    assert!(on_disk.allow_wol);

    // 2) Missing custom directory is rejected without modifying prefs.json or state.prefs.
    let err_missing = save_general_prefs_to_path(
        &state,
        GeneralPrefsPatch {
            close_to_tray: Some(true),
            file_transfer_dir: Some(missing_dir.to_string_lossy().into_owned()),
            allow_wol: Some(false),
            ..Default::default()
        },
        &prefs_path,
    )
    .unwrap_err();
    assert!(
        err_missing.contains("不存在"),
        "unexpected error: {err_missing}"
    );
    assert_eq!(
        state.prefs.lock().unwrap().resolved_file_transfer_dir(),
        custom_dir
    );
    assert!(!app_prefs::load_from_path(&prefs_path).close_to_tray);
    assert!(app_prefs::load_from_path(&prefs_path).allow_wol);

    // 3) Regular file path is rejected without modifying prefs.json.
    let err_file = save_general_prefs_to_path(
        &state,
        GeneralPrefsPatch {
            close_to_tray: None,
            file_transfer_dir: Some(regular_file.to_string_lossy().into_owned()),
            allow_wol: None,
            ..Default::default()
        },
        &prefs_path,
    )
    .unwrap_err();
    assert!(
        err_file.contains("不是有效文件夹"),
        "unexpected error: {err_file}"
    );
    assert_eq!(
        app_prefs::load_from_path(&prefs_path).resolved_file_transfer_dir(),
        custom_dir
    );

    // 4) Empty string resets back to default directory and allow_wol can be toggled off.
    let reset = save_general_prefs_to_path(
        &state,
        GeneralPrefsPatch {
            close_to_tray: None,
            file_transfer_dir: Some(String::new()),
            allow_wol: Some(false),
            ..Default::default()
        },
        &prefs_path,
    )
    .expect("resetting file_transfer_dir to default should succeed");
    assert!(reset.file_transfer_dir_is_default);
    assert!(!reset.allow_wol);
    assert!(!app_prefs::load_from_path(&prefs_path).allow_wol);
    assert_eq!(
        reset.file_transfer_dir,
        app_prefs::default_file_transfer_dir().to_string_lossy()
    );

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn validate_transfer_dir_writable_creates_default_and_cleans_probe() {
    let base = std::env::temp_dir().join(format!(
        "rc-ui-validate-dir-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let auto_dir = base.join("default_nested/Download");
    assert!(!auto_dir.exists());

    // Missing non-default must fail without creating.
    assert!(validate_transfer_dir_writable(&auto_dir, false).is_err());
    assert!(!auto_dir.exists());

    // Missing default auto-creates, verifies writability, and leaves no probe file behind.
    validate_transfer_dir_writable(&auto_dir, true).expect("default dir should auto-create");
    assert!(auto_dir.is_dir());
    let leftover: Vec<_> = std::fs::read_dir(&auto_dir)
        .unwrap()
        .filter_map(Result::ok)
        .collect();
    assert!(
        leftover.is_empty(),
        "probe file must be cleaned up, found: {leftover:?}"
    );

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn file_list_local_inner_resolves_configured_default_and_falls_back_when_deleted() {
    let base = std::env::temp_dir().join(format!(
        "rc-ui-list-local-default-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let default_dir = base.join("auto_default_download");
    let custom_dir = base.join("custom_folder");
    std::fs::create_dir_all(&custom_dir).expect("create custom_dir");
    std::fs::write(custom_dir.join("sample.txt"), b"ok").expect("create sample file");

    // 1) Default missing dir is auto-created and listed when path is None / whitespace.
    let listed_default = file_list_local_inner(None, Some((&default_dir, true)))
        .expect("missing default dir should be auto-created and listed");
    assert!(default_dir.is_dir());
    assert_eq!(
        std::fs::canonicalize(&listed_default.path).unwrap(),
        std::fs::canonicalize(&default_dir).unwrap()
    );

    // 2) Existing custom dir is listed when path is empty/whitespace.
    let listed_custom = file_list_local_inner(Some("   ".to_string()), Some((&custom_dir, false)))
        .expect("existing custom dir should be listed");
    assert!(listed_custom.entries.iter().any(|e| e.name == "sample.txt"));

    // 3) Externally deleted custom dir gracefully falls back to default_home_dir().
    let deleted_custom = base.join("deleted_custom");
    let listed_fallback = file_list_local_inner(None, Some((&deleted_custom, false)))
        .expect("deleted custom dir should fall back to home dir");
    assert!(!deleted_custom.exists());
    assert_eq!(
        std::fs::canonicalize(&listed_fallback.path).unwrap(),
        std::fs::canonicalize(rc_tools::default_home_dir()).unwrap()
    );

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn osascript_cancel_detection_and_path_normalization_helpers() {
    assert!(is_osascript_user_canceled(
        "execution error: User canceled. (-128)"
    ));
    assert!(is_osascript_user_canceled("22:55: execution error: (-128)"));
    assert!(is_osascript_user_canceled("User Cancelled by operator"));
    assert!(!is_osascript_user_canceled(
        "execution error: /Volumes/disk-128/Downloads wasn't found. (-43)"
    ));
    assert!(!is_osascript_user_canceled(
        "execution error: File wasn't found. (-43)"
    ));
    assert!(!is_osascript_user_canceled(""));

    assert_eq!(
        normalize_picked_dir_path("/Users/demo/Downloads/\n"),
        Some("/Users/demo/Downloads".to_string())
    );
    assert_eq!(
        normalize_picked_dir_path("/Users/demo/My Folder///\r\n"),
        Some("/Users/demo/My Folder".to_string())
    );
    assert_eq!(normalize_picked_dir_path("/\n"), Some("/".to_string()));
    assert_eq!(normalize_picked_dir_path("///\n"), Some("/".to_string()));
    assert_eq!(normalize_picked_dir_path("   \n"), None);
}

#[test]
fn macos_package_bundle_rejection_and_open_missing_custom_dir() {
    assert!(is_macos_package_bundle(Path::new(
        "/Applications/Safari.app"
    )));
    assert!(is_macos_package_bundle(Path::new("/Applications/Demo.APP")));
    assert!(is_macos_package_bundle(Path::new("/tmp/Installer.Pkg")));
    assert!(is_macos_package_bundle(Path::new("/tmp/My.workflow")));
    assert!(is_macos_package_bundle(Path::new("/tmp/Test.scptd")));
    assert!(is_macos_package_bundle(Path::new("/tmp/Ext.appex")));
    assert!(!is_macos_package_bundle(Path::new("/Users/demo/Downloads")));
    assert!(!is_macos_package_bundle(Path::new("/Users/demo/app")));

    let base = std::env::temp_dir().join(format!(
        "rc-ui-bundle-guard-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let fake_app = base.join("Fake.app");
    let missing_custom = base.join("unmounted_volume");
    std::fs::create_dir_all(&fake_app).expect("create fake .app dir");

    let val_err = validate_transfer_dir_writable(&fake_app, false).unwrap_err();
    assert!(val_err.contains("应用程序包"), "unexpected err: {val_err}");

    let open_bundle_err = open_transfer_storage_dir_blocking(&fake_app, false).unwrap_err();
    assert!(
        open_bundle_err.contains("应用程序包"),
        "unexpected err: {open_bundle_err}"
    );

    #[cfg(unix)]
    {
        let link_to_app = base.join("DownloadsLink");
        std::os::unix::fs::symlink(&fake_app, &link_to_app).expect("create symlink to .app");
        let sym_val_err = validate_transfer_dir_writable(&link_to_app, false).unwrap_err();
        assert!(
            sym_val_err.contains("应用程序包"),
            "symlink to .app must be rejected: {sym_val_err}"
        );
        let sym_open_err = open_transfer_storage_dir_blocking(&link_to_app, false).unwrap_err();
        assert!(
            sym_open_err.contains("应用程序包"),
            "symlink to .app must not be opened: {sym_open_err}"
        );
    }

    // Missing custom directory must return error without creating it.
    let open_missing_err = open_transfer_storage_dir_blocking(&missing_custom, false).unwrap_err();
    assert!(
        open_missing_err.contains("不存在"),
        "unexpected err: {open_missing_err}"
    );
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn general_prefs_autostart_and_keep_awake_mode_persist_and_reject_invalid() {
    let base = std::env::temp_dir().join(format!(
        "rc-ui-general-autostart-awake-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::create_dir_all(&base).expect("create temp base");
    let prefs_path = base.join("prefs.json");
    let state = AppState::new_for_test();

    let init = general_prefs_snapshot_from_prefs(&state.prefs.lock().unwrap());
    assert!(!init.autostart);
    assert_eq!(init.keep_awake_mode, "never");

    let saved = save_general_prefs_to_path(
        &state,
        GeneralPrefsPatch {
            autostart: Some(true),
            keep_awake_mode: Some("30m".to_string()),
            ..Default::default()
        },
        &prefs_path,
    )
    .expect("valid autostart & keep_awake_mode must persist");
    assert!(saved.autostart);
    assert_eq!(saved.keep_awake_mode, "30m");

    let on_disk = app_prefs::load_from_path(&prefs_path);
    assert!(on_disk.autostart);
    assert_eq!(on_disk.keep_awake_mode, "30m");

    let err = save_general_prefs_to_path(
        &state,
        GeneralPrefsPatch {
            autostart: Some(false),
            keep_awake_mode: Some("2h".to_string()),
            ..Default::default()
        },
        &prefs_path,
    )
    .unwrap_err();
    assert!(
        err.contains("2h") || err.contains("无效"),
        "unexpected err: {err}"
    );

    let disk_after_err = app_prefs::load_from_path(&prefs_path);
    assert!(disk_after_err.autostart);
    assert_eq!(disk_after_err.keep_awake_mode, "30m");

    let reverted = save_general_prefs_to_path(
        &state,
        GeneralPrefsPatch {
            autostart: Some(false),
            keep_awake_mode: Some("never".to_string()),
            ..Default::default()
        },
        &prefs_path,
    )
    .expect("reverting to never/false must succeed");
    assert!(!reverted.autostart);
    assert_eq!(reverted.keep_awake_mode, "never");
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn general_prefs_debug_log_toggle_persists_and_updates_runtime_flag() {
    let base = std::env::temp_dir().join(format!(
        "rc-general-prefs-debug-log-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let _ = std::fs::create_dir_all(&base);
    let prefs_path = base.join("prefs.json");
    let state = AppState::new();

    let init = general_prefs_snapshot_from_prefs(&app_prefs::AppPrefs::default());
    assert!(!init.debug_log_enabled);
    assert!(!init.debug_log_dir.is_empty());

    let saved = save_general_prefs_to_path(
        &state,
        GeneralPrefsPatch {
            debug_log_enabled: Some(true),
            ..Default::default()
        },
        &prefs_path,
    )
    .expect("enabling debug_log_enabled must succeed");
    assert!(saved.debug_log_enabled);
    assert!(app_prefs::load_from_path(&prefs_path).debug_log_enabled);

    let reverted = save_general_prefs_to_path(
        &state,
        GeneralPrefsPatch {
            debug_log_enabled: Some(false),
            ..Default::default()
        },
        &prefs_path,
    )
    .expect("disabling debug_log_enabled must succeed");
    assert!(!reverted.debug_log_enabled);
    assert!(!app_prefs::load_from_path(&prefs_path).debug_log_enabled);
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn c5_sanitize_app_prefs_for_ui_strips_all_secret_fields() {
    use crate::commands::server_prefs::sanitize_app_prefs_for_ui;

    let mut prefs = app_prefs::AppPrefs::default();
    prefs.proxy.host = "127.0.0.1".to_string();
    prefs.proxy.password = Some("SENTINEL_PROXY_PW".to_string());
    prefs.custom_host_password = Some("SENTINEL_CUSTOM_HOST_PW".to_string());
    prefs.client_lock_enabled = true;
    prefs.client_lock_salt_hex = Some("SENTINEL_LOCK_SALT".to_string());
    prefs.client_lock_hash_hex = Some("SENTINEL_LOCK_HASH".to_string());
    prefs.fps = 60;
    prefs.allow_remote_assist = true;

    let sanitized = sanitize_app_prefs_for_ui(prefs);
    assert!(sanitized.proxy.password.is_none());
    assert!(sanitized.custom_host_password.is_none());
    assert!(sanitized.client_lock_salt_hex.is_none());
    assert!(sanitized.client_lock_hash_hex.is_none());
    // 非敏感字段必须完整保留
    assert_eq!(sanitized.proxy.host, "127.0.0.1");
    assert!(sanitized.client_lock_enabled);
    assert_eq!(sanitized.fps, 60);
    assert!(sanitized.allow_remote_assist);
}
