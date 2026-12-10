use super::{
    sanitize_loaded_custom_host_password, validate_custom_host_password, LoadedHostPassword,
    MAX_CUSTOM_HOST_PASSWORD_LEN, MIN_CUSTOM_HOST_PASSWORD_LEN,
};

#[test]
fn validate_accepts_none_empty_and_boundary_lengths() {
    assert_eq!(validate_custom_host_password(None), Ok(None));
    assert_eq!(validate_custom_host_password(Some(String::new())), Ok(None));

    let min_pw = "Abcd1234".to_string();
    assert_eq!(min_pw.len(), MIN_CUSTOM_HOST_PASSWORD_LEN);
    assert_eq!(
        validate_custom_host_password(Some(min_pw.clone())),
        Ok(Some(min_pw))
    );

    let max_pw = "A".repeat(MAX_CUSTOM_HOST_PASSWORD_LEN);
    assert_eq!(
        validate_custom_host_password(Some(max_pw.clone())),
        Ok(Some(max_pw))
    );

    let symbols_pw = "!@#$_-+=~9876".to_string();
    assert_eq!(
        validate_custom_host_password(Some(symbols_pw.clone())),
        Ok(Some(symbols_pw))
    );
}

#[test]
fn validate_rejects_short_long_whitespace_control_and_non_ascii_in_order() {
    let err_1 = validate_custom_host_password(Some("1".to_string())).unwrap_err();
    assert!(err_1.contains("至少为 8"), "unexpected error: {err_1}");

    let err_7 = validate_custom_host_password(Some("1234567".to_string())).unwrap_err();
    assert!(err_7.contains("至少为 8"), "unexpected error: {err_7}");

    let err_65 = validate_custom_host_password(Some("A".repeat(MAX_CUSTOM_HOST_PASSWORD_LEN + 1)))
        .unwrap_err();
    assert!(err_65.contains("不能超过 64"), "unexpected error: {err_65}");

    let err_spaces = validate_custom_host_password(Some("   ".to_string())).unwrap_err();
    assert!(
        err_spaces.contains("空白"),
        "unexpected error: {err_spaces}"
    );

    let err_inner_space = validate_custom_host_password(Some("abcd 1234".to_string())).unwrap_err();
    assert!(
        err_inner_space.contains("空白"),
        "unexpected error: {err_inner_space}"
    );

    // 控制字符优先级高于空白与长度（例如 "\n" 同时是控制字符与空白字符，必须命中控制字符规则）
    let err_ctrl_nl = validate_custom_host_password(Some("abcd\n1234".to_string())).unwrap_err();
    assert!(
        err_ctrl_nl.contains("控制字符"),
        "unexpected error: {err_ctrl_nl}"
    );

    let err_ctrl_nul = validate_custom_host_password(Some("abcd\x001234".to_string())).unwrap_err();
    assert!(
        err_ctrl_nul.contains("控制字符"),
        "unexpected error: {err_ctrl_nul}"
    );

    let err_non_ascii =
        validate_custom_host_password(Some("密码12345678".to_string())).unwrap_err();
    assert!(
        err_non_ascii.contains("英文字母"),
        "unexpected error: {err_non_ascii}"
    );
}

#[test]
fn sanitize_loaded_classifies_all_four_states_and_never_leaks_plaintext() {
    assert_eq!(
        sanitize_loaded_custom_host_password(None),
        LoadedHostPassword::TempCode
    );
    assert_eq!(
        sanitize_loaded_custom_host_password(Some("")),
        LoadedHostPassword::Passwordless
    );
    assert_eq!(
        sanitize_loaded_custom_host_password(Some("Secret#2026")),
        LoadedHostPassword::Custom("Secret#2026".to_string())
    );

    for bad in [
        "1",
        "SAVED42",
        "   ",
        "abcd 1234",
        "bad\tpass",
        "中文密码1234",
    ] {
        match sanitize_loaded_custom_host_password(Some(bad)) {
            LoadedHostPassword::RejectedFallback(reason) => {
                assert!(!reason.is_empty());
                assert!(
                    !reason.contains(bad),
                    "reason must not echo plaintext password: {reason}"
                );
            }
            other => panic!("expected RejectedFallback for {bad:?}, got {other:?}"),
        }
    }
}
