#![deny(unsafe_code)]

use std::fs;
use std::time::{SystemTime, UNIX_EPOCH};

use rc_ui::service_ipc::compute_file_sha256;
use rc_ui::updater::UpdatePackageVerifier;
use rc_ui::updater_macos::{
    compiled_app_version, register_macos_update_hooks, verify_update_package_for_install,
    MacosUpdatePackageVerifier,
};

fn unique_temp_dir(tag: &str) -> std::path::PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir =
        std::env::temp_dir().join(format!("rc-ui-upd-m7-{tag}-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

#[test]
fn verifier_rejects_invalid_sha_downgrade_tampered_and_corrupt_dmg() {
    let dir = unique_temp_dir("fail-closed");
    let fake_dmg = dir.join("rc-test.dmg");
    fs::write(&fake_dmg, b"not-a-real-dmg-image-payload").expect("write fake dmg");
    let actual_sha = compute_file_sha256(&fake_dmg).expect("compute sha256");

    // 1. 非法 SHA-256 摘要直接拒绝。
    let err = verify_update_package_for_install(&fake_dmg, "not-hex", "99.0.0")
        .expect_err("invalid sha256 must fail");
    assert!(err.contains("SHA-256"), "unexpected error: {err}");

    // 2. 同版本或降级版本号在挂载 DMG 之前直接拒绝（fail-closed 防回滚）。
    let cur = compiled_app_version();
    let err = verify_update_package_for_install(&fake_dmg, &actual_sha, &cur)
        .expect_err("same version must fail monotonicity");
    assert!(err.contains("拒绝降级"), "unexpected error: {err}");

    let err = verify_update_package_for_install(&fake_dmg, &actual_sha, "0.0.1")
        .expect_err("downgrade version must fail monotonicity");
    assert!(err.contains("拒绝降级"), "unexpected error: {err}");

    // 3. SHA-256 不匹配拒绝。
    let wrong_sha = "0".repeat(64);
    let err = verify_update_package_for_install(&fake_dmg, &wrong_sha, "99.0.0")
        .expect_err("mismatched sha256 must fail");
    assert!(err.contains("SHA-256"), "unexpected error: {err}");

    // 4. 符号链接拒绝（防 TOCTOU）。
    #[cfg(unix)]
    {
        let link_path = dir.join("rc-link.dmg");
        std::os::unix::fs::symlink(&fake_dmg, &link_path).expect("create symlink");
        let err = verify_update_package_for_install(&link_path, &actual_sha, "99.0.0")
            .expect_err("symlink package must fail");
        assert!(
            err.contains("普通文件") || err.contains("符号链接") || err.contains("打开"),
            "unexpected error: {err}"
        );
    }

    // 5. 摘要匹配但内容非合法签名的 DMG 在 macOS 上挂载/验签失败。
    #[cfg(target_os = "macos")]
    {
        let verifier = MacosUpdatePackageVerifier;
        let err = verifier
            .verify_package(&fake_dmg, &actual_sha, "99.0.0")
            .expect_err("corrupt dmg must fail hdiutil mount");
        assert!(err.contains("挂载 DMG 失败"), "unexpected error: {err}");
    }

    // 6. 幂等注册更新钩子与更新包验签器不 panic。
    let _ = register_macos_update_hooks();
    assert!(!register_macos_update_hooks());

    let _ = fs::remove_dir_all(&dir);
}
