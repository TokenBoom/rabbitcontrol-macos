// 纯解析函数的单元测试。跑子进程的 CLI 测试在 tests/cli.rs：assert_cmd
// 依赖的 `CARGO_BIN_EXE_rc-cli` 环境变量只对集成测试注入。
use super::{parse_clipboard_mode, parse_duration, parse_resolution, ClipboardMode};
use std::time::Duration;

#[test]
fn parse_resolution_accepts_wxh() {
    let r = parse_resolution("1920x1080").expect("1920x1080 必须合法");
    assert_eq!((r.width, r.height), (1920, 1080));
    assert_eq!(
        (parse_resolution("64x64").expect("64x64 必须合法").width),
        64
    );
}

#[test]
fn parse_resolution_rejects_invalid() {
    for bad in [
        "abc",
        "0x0",
        "1920",
        "x1080",
        "1920x",
        "1920x1080x2",
        "-1x100",
    ] {
        assert!(
            parse_resolution(bad).is_err(),
            "{bad:?} 必须被拒绝，实际 {:?}",
            parse_resolution(bad)
        );
    }
}

#[test]
fn parse_duration_accepts_s_and_ms() {
    assert_eq!(
        parse_duration("60s").expect("60s 必须合法"),
        Duration::from_secs(60)
    );
    assert_eq!(
        parse_duration("500ms").expect("500ms 必须合法"),
        Duration::from_millis(500)
    );
    assert_eq!(
        parse_duration("3s").expect("3s 必须合法"),
        Duration::from_secs(3)
    );
}

#[test]
fn parse_duration_rejects_negative() {
    for bad in ["-1s", "-100ms", "1m", "500", "s", "ms", "1.5s"] {
        assert!(
            parse_duration(bad).is_err(),
            "{bad:?} 必须被拒绝，实际 {:?}",
            parse_duration(bad)
        );
    }
}

#[test]
fn parse_clipboard_mode_accepts_valid_and_rejects_invalid() {
    assert_eq!(parse_clipboard_mode("off"), Ok(ClipboardMode::Off));
    assert_eq!(parse_clipboard_mode("on"), Ok(ClipboardMode::On));
    assert_eq!(
        parse_clipboard_mode("scripted"),
        Ok(ClipboardMode::Scripted)
    );
    for bad in ["", "true", "false", "real", "ON"] {
        assert!(
            parse_clipboard_mode(bad).is_err(),
            "{bad:?} 必须被拒绝，实际 {:?}",
            parse_clipboard_mode(bad)
        );
    }
}
