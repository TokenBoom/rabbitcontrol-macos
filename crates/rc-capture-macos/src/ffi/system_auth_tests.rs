use super::*;

#[test]
fn filter_valid_login_username_rejects_pseudo_and_control_names() {
    assert_eq!(filter_valid_login_username("yii").as_deref(), Some("yii"));
    assert_eq!(
        filter_valid_login_username("  alice.dev  ").as_deref(),
        Some("alice.dev")
    );
    assert!(filter_valid_login_username("").is_none());
    assert!(filter_valid_login_username("   ").is_none());
    assert!(filter_valid_login_username("root").is_none());
    assert!(filter_valid_login_username("ROOT").is_none());
    assert!(filter_valid_login_username("_windowserver").is_none());
    assert!(filter_valid_login_username("loginwindow").is_none());
    assert!(filter_valid_login_username("bad\0user").is_none());
    assert!(filter_valid_login_username("bad user").is_none());
    assert!(filter_valid_login_username(&"a".repeat(129)).is_none());
}

#[test]
fn sanitize_keychain_account_validates_bounds_and_control_chars() {
    assert_eq!(
        sanitize_keychain_account("  dev-123456789 ").as_deref(),
        Some("dev-123456789")
    );
    assert!(sanitize_keychain_account("").is_none());
    assert!(sanitize_keychain_account("   ").is_none());
    assert!(sanitize_keychain_account("bad\nkey").is_none());
    assert!(sanitize_keychain_account("bad\0key").is_none());
    assert!(sanitize_keychain_account(&"x".repeat(257)).is_none());
}

#[test]
fn verify_system_password_rejects_empty_and_oversized_without_error() {
    assert_eq!(verify_system_password(None, ""), Ok(false));
    assert_eq!(
        verify_system_password(None, &"p".repeat(MAX_PASSWORD_BYTES + 1)),
        Ok(false)
    );
}

#[test]
fn current_system_username_is_non_pseudo_when_logged_in() {
    if let Some(name) = current_system_username() {
        assert!(!name.is_empty());
        assert_ne!(name.to_ascii_lowercase(), "root");
        assert_ne!(name.to_ascii_lowercase(), "_windowserver");
        assert_ne!(name.to_ascii_lowercase(), "loginwindow");
    }
}
