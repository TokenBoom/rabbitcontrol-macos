use super::*;

#[test]
fn keep_awake_duration_parsing_and_manager_lifecycle() {
    assert_eq!(parse_keep_awake_duration_secs("never").unwrap(), None);
    assert_eq!(parse_keep_awake_duration_secs("10m").unwrap(), Some(600));
    assert_eq!(parse_keep_awake_duration_secs("30m").unwrap(), Some(1_800));
    assert_eq!(parse_keep_awake_duration_secs("1h").unwrap(), Some(3_600));
    assert!(parse_keep_awake_duration_secs("2h").is_err());

    let mgr = KeepAwakeManager::new();
    assert_eq!(mgr.active_mode(), "never");
    assert!(mgr.apply_mode("invalid").is_err());
    assert_eq!(mgr.active_mode(), "never");

    mgr.apply_mode("10m").expect("apply 10m keep awake");
    assert_eq!(mgr.active_mode(), "10m");
    mgr.apply_mode("never").expect("disable keep awake");
    assert_eq!(mgr.active_mode(), "never");
}

#[test]
fn autostart_program_args_and_plist_render_and_file_ops() {
    let app_exe = PathBuf::from("/Applications/RabbitControl.app/Contents/MacOS/RabbitControl");
    assert_eq!(
        resolve_autostart_program_args_from_exe(&app_exe),
        vec![
            "/usr/bin/open".to_string(),
            "-a".to_string(),
            "/Applications/RabbitControl.app".to_string()
        ]
    );

    let raw_exe = PathBuf::from("/usr/local/bin/rc-ui");
    assert_eq!(
        resolve_autostart_program_args_from_exe(&raw_exe),
        vec!["/usr/local/bin/rc-ui".to_string()]
    );

    let xml = render_autostart_plist(
        &[
            "/usr/bin/open".to_string(),
            "-a".to_string(),
            "/Applications/Rabbit&Control.app".to_string(),
        ],
        None,
    );
    assert!(xml.contains(AUTOSTART_LABEL));
    assert!(xml.contains("<key>RunAtLoad</key>\n    <true/>"));
    assert!(xml.contains("<key>KeepAlive</key>\n    <false/>"));
    assert!(xml.contains("Rabbit&amp;Control.app"));

    let base = std::env::temp_dir().join(format!(
        "rc-ui-autostart-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let plist = base.join("LaunchAgents/com.rabbitcontrol.autostart.plist");
    apply_autostart_at_path(true, &plist, &["/usr/bin/open".to_string()], false)
        .expect("write autostart plist");
    assert!(plist.is_file());
    let saved = std::fs::read_to_string(&plist).unwrap();
    assert!(saved.contains(AUTOSTART_LABEL));

    apply_autostart_at_path(false, &plist, &[], false).expect("remove autostart plist");
    assert!(!plist.exists());
    // Idempotent when already removed.
    apply_autostart_at_path(false, &plist, &[], false).expect("idempotent remove");

    let _ = std::fs::remove_dir_all(&base);
}
