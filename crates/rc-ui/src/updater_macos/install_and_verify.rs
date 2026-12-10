//! 版本防降级、codesign 证书钉扎复核、原子替换与升级后重启调度。

use std::fs::{self, File};
#[cfg(target_os = "macos")]
use std::io::Write;
use std::path::{Path, PathBuf};
#[cfg(target_os = "macos")]
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::config_paths;
use crate::service_ipc::{DaemonUpdateInstallStatus, IpcClient, ServiceRequest, ServiceResponse};
use crate::service_manager;
#[cfg(target_os = "macos")]
use crate::service_manager::APP_BUNDLE_ID;
use crate::updater::{is_newer_version, SemVer};

#[cfg(target_os = "macos")]
use super::dmg_and_mount::{
    copy_dmg_to_private_staging_and_verify, locate_and_verify_app_in_mount,
    validate_target_app_path, DmgMountGuard,
};
use super::dmg_and_mount::{validate_daemon_dmg_path, validate_daemon_target_app_path};
#[cfg(target_os = "macos")]
use super::{
    create_private_dir_0700, current_exe_app_bundle, DEV_CERT_LEAF_SHA1, RELEASE_CERT_LEAF_SHA1,
};
use super::{
    is_running_as_host_agent, random_hex8, read_app_bundle_version, resolve_target_app_bundle,
    STANDALONE_PRE_RESTART_HOOK,
};

/// 构造供 macOS Security.framework `codesign --verify -R` 直接求值的显式内联证书叶钉扎表达式。
///
/// 必须带前导 `=`（否则 `codesign -R` 会将参数当作文件路径解析！）。
/// 相比解析 `codesign -dvv` 文本输出，`-R '=...'` 由系统内核/Security.framework 对真实 CMS 证书叶做密码学
/// 核验，彻底免疫 `or always`、多分支 designated requirement、CWD 文件注入或 `Authority=` 文本伪造攻击。
pub fn build_codesign_requirement(identifier: &str, leaf_sha1: &str) -> String {
    format!("=identifier \"{identifier}\" and certificate leaf = H\"{leaf_sha1}\"")
}

/// 返回当前运行二进制自身编译期固化版本号（不可被外部篡改的防降级下界）。
pub fn compiled_app_version() -> String {
    let compile_v = env!("RC_APP_VERSION")
        .trim()
        .trim_start_matches(['v', 'V'])
        .trim();
    if !compile_v.is_empty() {
        return compile_v.to_string();
    }
    env!("CARGO_PKG_VERSION")
        .trim()
        .trim_start_matches(['v', 'V'])
        .trim()
        .to_string()
}

/// 计算已安装版本防降级下界：取目标 `.app` 磁盘 `Info.plist`、当前运行 `.app` `Info.plist` 与
/// 编译期固化版本三者中的最高合法 SemVer；若目标 `.app` 存在但其 `Info.plist` 损坏无法解析则 fail-closed 报错。
pub fn resolve_installed_version_floor(
    target_app_path: &Path,
    current_app_bundle: Option<&Path>,
) -> Result<String, String> {
    let mut best: Option<(SemVer, String)> = None;
    let mut consider = |raw: String| {
        if let Some(sv) = SemVer::parse(&raw) {
            let replace = match &best {
                Some((cur_sv, _)) => sv > *cur_sv,
                None => true,
            };
            if replace {
                best = Some((sv, raw));
            }
        }
    };

    if target_app_path.exists() {
        let on_disk = read_app_bundle_version(target_app_path).ok_or_else(|| {
            "现有应用 Info.plist 缺失或版本字段无效，拒绝执行降级风险安装".to_string()
        })?;
        if SemVer::parse(&on_disk).is_none() {
            return Err(format!(
                "现有应用版本号无法解析（{on_disk}），拒绝执行降级风险安装"
            ));
        }
        consider(on_disk);
    }
    if let Some(cur) = current_app_bundle {
        if let Some(v) = read_app_bundle_version(cur) {
            consider(v);
        }
    }
    consider(compiled_app_version());

    best.map(|(_, s)| s)
        .ok_or_else(|| "无法确定当前已安装版本下界，已拒绝安装".to_string())
}

/// 校验候选版本相对当前已安装版本满足严格升级单调性（防官方旧版签名包回滚降级攻击，无法解析时 fail-closed）。
pub fn check_version_monotonicity(
    candidate_version: &str,
    installed_version: Option<&str>,
) -> Result<(), String> {
    if SemVer::parse(candidate_version).is_none() {
        return Err(format!("更新包版本号无效: {candidate_version}"));
    }
    if let Some(installed) = installed_version {
        if SemVer::parse(installed).is_none() {
            return Err(format!("已安装版本号无效（{installed}），已拒绝安装"));
        }
        if !is_newer_version(candidate_version, installed) {
            return Err(format!(
                "拒绝降级或重复安装：目标版本 v{candidate_version} 不高于已安装版本 v{installed}"
            ));
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn verify_codesign_requirement(path: &Path, identifier: &str, leaf_sha1: &str, deep: bool) -> bool {
    let req = build_codesign_requirement(identifier, leaf_sha1);
    let mut cmd = Command::new("/usr/bin/codesign");
    cmd.arg("--verify");
    if deep {
        cmd.arg("--deep");
    }
    cmd.args(["--strict", "-R", &req]).arg(path);
    cmd.stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// 根据当前运行的应用包自身已验证签名，计算允许的证书叶 SHA-1 列表：
/// - 永远允许官方发布证书 `RELEASE_CERT_LEAF_SHA1`；
/// - 仅当当前运行中的 `.app` 自身通过 `codesign -R` 证实为 `DEV_CERT_LEAF_SHA1` 时，才额外允许 dev-to-dev 自测。
#[cfg(target_os = "macos")]
fn allowed_leaf_sha1s(current_app_bundle: Option<&Path>) -> Vec<&'static str> {
    let mut list = vec![RELEASE_CERT_LEAF_SHA1];
    if let Some(cur) = current_app_bundle {
        if verify_codesign_requirement(cur, APP_BUNDLE_ID, DEV_CERT_LEAF_SHA1, true) {
            list.push(DEV_CERT_LEAF_SHA1);
        }
    }
    list
}

/// 对候选用 `.app` 及其内嵌 `rc-daemon` / `rc-host-agent` 执行 macOS 原生 `codesign -R` 密码学证书叶钉扎校验。
///
/// 校验通过后返回命中的受信任证书叶 SHA-1（供后续 root 脚本二次复核复用）。
#[cfg(target_os = "macos")]
pub(super) fn verify_candidate_app_codesign(
    candidate_app: &Path,
    current_app_bundle: Option<&Path>,
) -> Result<&'static str, String> {
    let daemon_bin = candidate_app.join("Contents/MacOS/rc-daemon");
    let agent_bin = candidate_app.join("Contents/MacOS/rc-host-agent");
    let daemon_id = format!("{APP_BUNDLE_ID}.daemon");
    let agent_id = format!("{APP_BUNDLE_ID}.agent");

    for leaf in allowed_leaf_sha1s(current_app_bundle) {
        let app_ok = verify_codesign_requirement(candidate_app, APP_BUNDLE_ID, leaf, true);
        let daemon_ok = verify_codesign_requirement(&daemon_bin, &daemon_id, leaf, false);
        let agent_ok = verify_codesign_requirement(&agent_bin, &agent_id, leaf, false);
        if app_ok && daemon_ok && agent_ok {
            return Ok(leaf);
        }
    }
    Err("更新包或其后台服务组件未通过官方证书钉扎校验（codesign -R），已拒绝安装".to_string())
}

/// 原子替换应用的目录级 RAII 守卫：默认退出时清理暂存目录；若回滚旧版本也失败则置 `keep = true` 保留 `.bak` 防止丢应用。
pub(crate) struct StageDirGuard {
    path: PathBuf,
    keep: bool,
}

impl StageDirGuard {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self { path, keep: false }
    }

    pub(crate) fn keep_dir(&mut self) {
        self.keep = true;
    }
}

impl Drop for StageDirGuard {
    fn drop(&mut self) {
        if !self.keep {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

/// 可注入 rename 原语的双重失败安全替换状态机：仅在「替换失败且回滚同样失败」时令 `stage_guard` 保留旧版备份目录。
pub(crate) fn swap_staged_app_with_rollback<FRename>(
    staging_new: &Path,
    target_app_path: &Path,
    backup_old: &Path,
    had_existing: bool,
    stage_guard: &mut StageDirGuard,
    mut rename_fn: FRename,
) -> Result<(), String>
where
    FRename: FnMut(&Path, &Path) -> std::io::Result<()>,
{
    if had_existing {
        if let Err(e) = rename_fn(target_app_path, backup_old) {
            return Err(format!("备份旧版应用失败（可能缺少目录写权限）: {e}"));
        }
    }

    if let Err(replace_err) = rename_fn(staging_new, target_app_path) {
        if had_existing {
            if let Err(rollback_err) = rename_fn(backup_old, target_app_path) {
                stage_guard.keep_dir();
                return Err(format!(
                    "原子替换目标应用失败（{replace_err}），且回滚旧版本亦失败（{rollback_err}）；已保留旧版本备份于 {}，请手动恢复",
                    backup_old.display()
                ));
            }
        }
        return Err(format!(
            "原子替换目标应用失败（已回滚旧版本）: {replace_err}"
        ));
    }

    Ok(())
}

/// 使用 `ditto` 在目标父目录原子暂存并替换目标 `.app`（root 安装时使用 root-only `0700` 暂存目录 + 收紧归属与权限 + 二次 `codesign -R` 复核 + 验签后 `xattr -drs` + 失败自动回滚）。
#[cfg(target_os = "macos")]
fn atomic_replace_app_bundle(
    verified_src_app: &Path,
    target_app_path: &Path,
    current_app_bundle: Option<&Path>,
    harden_root_ownership: bool,
) -> Result<(), String> {
    validate_target_app_path(target_app_path)?;
    let parent = target_app_path
        .parent()
        .ok_or_else(|| "目标应用缺少父目录".to_string())?;
    let suffix = format!("{}.{}", std::process::id(), random_hex8());
    let stage_dir = parent.join(format!(".rc-upd-stage.{suffix}"));
    create_private_dir_0700(&stage_dir)?;
    let mut stage_guard = StageDirGuard::new(stage_dir.clone());
    let staging_new = stage_dir.join("RabbitControl.app");
    let backup_old = stage_dir.join("RabbitControl.app.bak");

    let mut ditto_cmd = Command::new("/usr/bin/ditto");
    if harden_root_ownership {
        ditto_cmd.arg("--noacl");
    }
    let ditto = ditto_cmd
        .arg(verified_src_app)
        .arg(&staging_new)
        .output()
        .map_err(|e| format!("复制更新包到应用目录失败: {e}"))?;
    if !ditto.status.success() {
        let stderr = String::from_utf8_lossy(&ditto.stderr).trim().to_string();
        return Err(format!("复制更新包到应用目录失败: {stderr}"));
    }

    if harden_root_ownership {
        let chown = Command::new("/usr/sbin/chown")
            .args(["-Rh", "root:wheel"])
            .arg(&staging_new)
            .output()
            .map_err(|e| format!("设置应用归属 root:wheel 失败: {e}"))?;
        if !chown.status.success() {
            let stderr = String::from_utf8_lossy(&chown.stderr).trim().to_string();
            return Err(format!("设置应用归属 root:wheel 失败: {stderr}"));
        }
        // 显式清除可能继承的 ACL（macOS 上 ACL 优先于 POSIX 权限位），并剥离 setuid/setgid 与组/其他写权限。
        let _ = Command::new("/bin/chmod")
            .arg("-RN")
            .arg(&staging_new)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let chmod = Command::new("/bin/chmod")
            .args(["-R", "ug-s,go-w"])
            .arg(&staging_new)
            .output()
            .map_err(|e| format!("收紧应用目录写权限失败: {e}"))?;
        if !chmod.status.success() {
            let stderr = String::from_utf8_lossy(&chmod.stderr).trim().to_string();
            return Err(format!("收紧应用目录写权限失败: {stderr}"));
        }
    }

    // 先完成副本二次签名与证书叶钉扎复核，通过后再以 `-s`（不跟随符号链接）清除 quarantine 扩展属性。
    verify_candidate_app_codesign(&staging_new, current_app_bundle)
        .map_err(|e| format!("复制后的更新包二次签名复核失败: {e}"))?;
    let _ = Command::new("/usr/bin/xattr")
        .args(["-drs", "com.apple.quarantine"])
        .arg(&staging_new)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();

    let had_existing = fs::symlink_metadata(target_app_path).is_ok();
    swap_staged_app_with_rollback(
        &staging_new,
        target_app_path,
        &backup_old,
        had_existing,
        &mut stage_guard,
        |from, to| fs::rename(from, to),
    )
}

fn install_verified_dmg_internal(
    dmg_path: &Path,
    expected_sha256: &str,
    target_app_path: &Path,
    harden_root_ownership: bool,
) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        validate_target_app_path(target_app_path)?;
        let (staging_dir, staged_dmg) =
            copy_dmg_to_private_staging_and_verify(dmg_path, expected_sha256)?;
        struct CleanupDir(PathBuf);
        impl Drop for CleanupDir {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _stage_guard = CleanupDir(staging_dir.clone());

        let mount = DmgMountGuard::attach_in(&staging_dir, &staged_dmg)?;
        let current_bundle = current_exe_app_bundle();
        let (src_app, _leaf, _ver) = locate_and_verify_app_in_mount(
            mount.path(),
            target_app_path,
            current_bundle.as_deref(),
        )?;
        atomic_replace_app_bundle(
            &src_app,
            target_app_path,
            current_bundle.as_deref(),
            harden_root_ownership,
        )
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (
            dmg_path,
            expected_sha256,
            target_app_path,
            harden_root_ownership,
        );
        Err("当前仅支持在 macOS 上安装 DMG 更新包".to_string())
    }
}

/// 在本进程内直接验证并原子安装 DMG 到 `target_app_path`。
pub fn install_verified_dmg_direct(
    dmg_path: &Path,
    expected_sha256: &str,
    target_app_path: &Path,
) -> Result<(), String> {
    install_verified_dmg_internal(dmg_path, expected_sha256, target_app_path, false)
}

/// 供 root `rc-daemon` 响应 `ServiceRequest::InstallVerifiedUpdate` 时调用：
/// 严格执行目标路径白名单 + 临时 DMG 路径白名单 + 隔离复制重算 SHA-256 + 版本防降级 + `chown root:wheel` + `chmod go-w` + `codesign -R` 钉扎 + 原子替换。
pub fn install_verified_dmg_from_daemon(
    dmg_path: &Path,
    expected_sha256: &str,
    requested_target_app: &Path,
) -> Result<(), String> {
    let allowed_target = validate_daemon_target_app_path(requested_target_app)?;
    let allowed_dmg = validate_daemon_dmg_path(dmg_path)?;
    install_verified_dmg_internal(&allowed_dmg, expected_sha256, &allowed_target, true)
}

/// 检测当前进程是否可以在不提权的情况下直接替换 `target_app_path`。
///
/// 不仅探测父目录可写性，若 `target_app_path` 已存在（例如先前经 root/osascript 安装为 `root:wheel 0755`），
/// 还会核验其自身及 `Contents` 均归属当前有效 UID 且具备所有者写权限；否则返回 `false`，交由 Path C 管理员提权替换，
/// 避免 `rename(2)` 跨父目录移动 `root:wheel` 目录时触发 `EACCES`。
fn can_replace_app_directly(target_app_path: &Path) -> bool {
    let Some(parent) = target_app_path.parent() else {
        return false;
    };
    let probe = parent.join(format!(
        ".rc-write-probe-{}-{}",
        std::process::id(),
        random_hex8()
    ));
    let my_uid_opt: Option<u32> = match File::create(&probe) {
        Ok(f) => {
            #[cfg(unix)]
            let uid = {
                use std::os::unix::fs::MetadataExt;
                f.metadata().ok().map(|m| m.uid())
            };
            #[cfg(not(unix))]
            let uid = None;
            drop(f);
            let _ = fs::remove_file(&probe);
            uid
        }
        Err(_) => return false,
    };

    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let Some(my_uid) = my_uid_opt else {
            return false;
        };
        if let Ok(meta) = fs::symlink_metadata(target_app_path) {
            if meta.uid() != my_uid || (meta.mode() & 0o200) == 0 {
                return false;
            }
            if meta.file_type().is_dir() {
                if let Ok(contents_meta) = fs::symlink_metadata(target_app_path.join("Contents")) {
                    if contents_meta.uid() != my_uid || (contents_meta.mode() & 0o200) == 0 {
                        return false;
                    }
                }
            }
        }
        true
    }
    #[cfg(not(unix))]
    {
        let _ = my_uid_opt;
        true
    }
}

/// 在独立前台模式下，当目标目录（如 `/Applications`）需要管理员权限时，先完成全部 SHA-256 与
/// 证书钉扎校验并暂存 `.app`，再弹出一次 macOS 管理员授权；提权后的 root 脚本先复制到 root-owned `0700`
/// 目录并在 root 上下文中重新执行 `codesign --verify --deep --strict -R` 复核（彻底消除密码输入窗口期 TOCTOU）
/// 后再原子替换目标应用。
#[cfg(target_os = "macos")]
fn install_verified_dmg_via_osascript(
    dmg_path: &Path,
    expected_sha256: &str,
    target_app_path: &Path,
) -> Result<(), String> {
    validate_target_app_path(target_app_path)?;
    let (staging_dir, staged_dmg) =
        copy_dmg_to_private_staging_and_verify(dmg_path, expected_sha256)?;
    struct CleanupDir(PathBuf);
    impl Drop for CleanupDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let _stage_guard = CleanupDir(staging_dir.clone());

    let mount = DmgMountGuard::attach_in(&staging_dir, &staged_dmg)?;
    let current_bundle = current_exe_app_bundle();
    let (src_app, verified_leaf, expected_ver) =
        locate_and_verify_app_in_mount(mount.path(), target_app_path, current_bundle.as_deref())?;

    let verified_copy = staging_dir.join("RabbitControl.app");
    let ditto = Command::new("/usr/bin/ditto")
        .arg(&src_app)
        .arg(&verified_copy)
        .output()
        .map_err(|e| format!("暂存更新应用失败: {e}"))?;
    if !ditto.status.success() {
        return Err("暂存更新应用失败".to_string());
    }
    drop(mount);

    let target_parent = target_app_path
        .parent()
        .ok_or_else(|| "目标应用缺少父目录".to_string())?;
    let verified_copy_str = verified_copy.to_string_lossy();
    let target_parent_str = target_parent.to_string_lossy();
    let target_app_str = target_app_path.to_string_lossy();
    if verified_copy_str.chars().any(|c| c.is_control())
        || target_parent_str.chars().any(|c| c.is_control())
        || target_app_str.chars().any(|c| c.is_control())
    {
        return Err("更新安装路径包含非法控制字符".to_string());
    }

    let (_shell_cmd, script) = build_osascript_install_script(
        &verified_copy_str,
        &target_parent_str,
        &target_app_str,
        &expected_ver,
        verified_leaf,
    );

    // 经 stdin 传入脚本而非 `-e` argv，避免在授权弹窗期间通过 `ps` 暴露暂存路径。
    let mut child = Command::new("/usr/bin/osascript")
        .arg("-")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("调用系统管理员授权失败: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(script.as_bytes())
            .map_err(|e| format!("写入管理员授权脚本失败: {e}"))?;
    }
    let out = child
        .wait_with_output()
        .map_err(|e| format!("等待系统管理员授权失败: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        if stderr.contains("-128") || stderr.to_ascii_lowercase().contains("cancel") {
            return Err("用户已取消管理员授权".to_string());
        }
        return Err(format!("管理员授权替换应用失败: {stderr}"));
    }
    Ok(())
}

/// 定位目标 `.app` Bundle 内的前台 GUI 主二进制路径（优先 `RabbitControl`，开发期回退 `rc-ui`）。
pub fn resolve_gui_binary_in_bundle(target_app_path: &Path) -> Option<PathBuf> {
    let macos_dir = target_app_path.join("Contents/MacOS");
    for name in ["RabbitControl", "rc-ui"] {
        let candidate = macos_dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// 探测运行中的前台 `gui.sock`，若其启动指纹与磁盘新版 GUI 不一致则下发 `RestartForUpgrade`。
///
/// - 若 `gui.sock` 不存在、未运行或指纹已一致，则静默返回 `false`。
/// - 若已向旧前台下发升级重启通知（含返回 `Ok` / `active_session_busy` / 退出断连），返回 `true`。
pub fn notify_gui_restart_if_outdated(
    gui_sock: &Path,
    secret_path: &Path,
    disk_gui_sha: Option<&str>,
) -> bool {
    let Some(disk_sha) = disk_gui_sha.filter(|s| !s.is_empty()) else {
        return false;
    };
    if !gui_sock.exists() {
        return false;
    }
    let Ok(ServiceResponse::Pong { binary_sha256, .. }) = IpcClient::call(
        gui_sock,
        secret_path,
        ServiceRequest::Ping,
        Duration::from_millis(350),
    ) else {
        return false;
    };

    if !service_manager::needs_binary_upgrade(binary_sha256.as_deref(), disk_sha) {
        return false;
    }

    let _ = IpcClient::call(
        gui_sock,
        secret_path,
        ServiceRequest::RestartForUpgrade,
        Duration::from_secs(2),
    );
    true
}

/// 异步触发升级后重启（先短暂等待 650ms，确保 `UpdateStatus(Restarting)` 线帧送达控制端或 UI）。
fn schedule_post_install_restart(
    target_app_path: PathBuf,
    used_daemon: bool,
    is_remote_headless: bool,
) {
    let _ = thread::Builder::new()
        .name("rc-updater-restart".to_string())
        .spawn(move || {
            thread::sleep(Duration::from_millis(650));
            if used_daemon {
                let secret_path = config_paths::ipc_secret_path();
                let agent_sock = config_paths::agent_socket_path();
                let daemon_sock = config_paths::daemon_socket_path();
                // 必须先通知 rc-daemon 升级退出，再通知 rc-host-agent 优雅退出（触发 ByeReason::SessionSwitching）；
                // 避免在 rc-host-agent 进程内调用时因自身先退出导致 daemon.sock 通知丢失。
                if daemon_sock.exists() {
                    let _ = IpcClient::call(
                        &daemon_sock,
                        &secret_path,
                        ServiceRequest::RestartForUpgrade,
                        Duration::from_secs(2),
                    );
                }
                if is_remote_headless {
                    let gui_sock = config_paths::gui_socket_path();
                    let disk_gui_sha = resolve_gui_binary_in_bundle(&target_app_path)
                        .and_then(|p| crate::service_ipc::compute_file_sha256(&p));
                    if is_running_as_host_agent() {
                        // 在 rc-host-agent 进程内先通知 gui.sock 收口旧前台，再令自身退出重起，防止自我退出打断 IPC。
                        let _ = notify_gui_restart_if_outdated(
                            &gui_sock,
                            &secret_path,
                            disk_gui_sha.as_deref(),
                        );
                        if agent_sock.exists() {
                            let _ = IpcClient::call(
                                &agent_sock,
                                &secret_path,
                                ServiceRequest::RestartForUpgrade,
                                Duration::from_secs(2),
                            );
                        }
                    } else {
                        if agent_sock.exists() {
                            let _ = IpcClient::call(
                                &agent_sock,
                                &secret_path,
                                ServiceRequest::RestartForUpgrade,
                                Duration::from_secs(2),
                            );
                        }
                        let _ = notify_gui_restart_if_outdated(
                            &gui_sock,
                            &secret_path,
                            disk_gui_sha.as_deref(),
                        );
                    }
                    return;
                }
                if agent_sock.exists() {
                    let _ = IpcClient::call(
                        &agent_sock,
                        &secret_path,
                        ServiceRequest::RestartForUpgrade,
                        Duration::from_secs(2),
                    );
                }
                spawn_detached_relaunch(&target_app_path);
                std::process::exit(0);
            }

            // 若由 rc-host-agent 直接执行（daemon.sock 异常缺席），先收口旧前台 GUI（如有），再重启 agent 自身。
            if is_running_as_host_agent() {
                let secret_path = config_paths::ipc_secret_path();
                let agent_sock = config_paths::agent_socket_path();
                if is_remote_headless {
                    let gui_sock = config_paths::gui_socket_path();
                    let disk_gui_sha = resolve_gui_binary_in_bundle(&target_app_path)
                        .and_then(|p| crate::service_ipc::compute_file_sha256(&p));
                    let _ = notify_gui_restart_if_outdated(
                        &gui_sock,
                        &secret_path,
                        disk_gui_sha.as_deref(),
                    );
                }
                if agent_sock.exists() {
                    let _ = IpcClient::call(
                        &agent_sock,
                        &secret_path,
                        ServiceRequest::RestartForUpgrade,
                        Duration::from_secs(2),
                    );
                }
                return;
            }

            // 独立模式（rc-ui 单进程）：先调用平滑停机回调向对端发送 ByeReason::SessionSwitching，再拉起新版退出。
            if let Some(hook) = STANDALONE_PRE_RESTART_HOOK.get() {
                hook();
            }
            spawn_detached_relaunch(&target_app_path);
            std::process::exit(0);
        });
}

/// 分离拉起指定 `.app` Bundle（`sleep 0.7; open -n`），供当前进程退出后交接窗口与进程。
pub fn spawn_detached_relaunch(target_app_path: &Path) {
    #[cfg(target_os = "macos")]
    {
        let q_app = service_manager::shell_quote_posix(&target_app_path.to_string_lossy());
        let cmd = format!("sleep 0.7; /usr/bin/open -n {q_app}");
        let _ = Command::new("/bin/sh")
            .args(["-c", &cmd])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = target_app_path;
    }
}

/// 校验已安装系统服务模式下的 `rc-daemon` 更新就绪状态（fail-closed，绝不降权回退）。
pub fn check_daemon_update_readiness(
    installed: bool,
    daemon_running: bool,
    daemon_sock_exists: bool,
) -> Result<(), String> {
    if !installed || daemon_running {
        return Ok(());
    }
    if !daemon_sock_exists {
        return Err(
            "系统级后台守护服务（rc-daemon）当前未运行，已拒绝降权替换应用；请先在「设置 → 常规」点击「修复并重载服务」恢复后台服务后再试"
                .to_string(),
        );
    }
    Err(
        "系统级后台守护服务（rc-daemon）通信异常（本地 socket 无响应），已拒绝降权替换应用；请先在「设置 → 常规」点击「修复并重载服务」恢复后台服务后再试"
            .to_string(),
    )
}

/// 将 `rc-daemon` 更新 IPC 连接错误转换为包含明确恢复指引的可读提示。
pub fn format_daemon_update_ipc_error(err: &str) -> String {
    if err.contains("Connection refused")
        || err.contains("No such file")
        || err.contains("连接本地服务失败")
    {
        return format!(
            "系统级后台守护服务（rc-daemon）连接失败，已拒绝降权替换应用；请先在「设置 → 常规」点击「修复并重载服务」恢复后台服务后再试（详情: {err}）"
        );
    }
    err.to_string()
}

/// 构造 `osascript` 管理员提权替换脚本与原始 shell 命令（供生产与离线单测断言 `KEEP_STAGE=1` 备份保护及引号转义）。
#[cfg(target_os = "macos")]
pub(crate) fn build_osascript_install_script(
    verified_copy_str: &str,
    target_parent_str: &str,
    target_app_str: &str,
    expected_ver: &str,
    verified_leaf: &str,
) -> (String, String) {
    let q_src = service_manager::shell_quote_posix(verified_copy_str);
    let q_parent = service_manager::shell_quote_posix(target_parent_str);
    let q_dst = service_manager::shell_quote_posix(target_app_str);
    let q_ver = service_manager::shell_quote_posix(expected_ver);
    let q_req_app = service_manager::shell_quote_posix(&build_codesign_requirement(
        APP_BUNDLE_ID,
        verified_leaf,
    ));
    let q_req_daemon = service_manager::shell_quote_posix(&build_codesign_requirement(
        &format!("{APP_BUNDLE_ID}.daemon"),
        verified_leaf,
    ));
    let q_req_agent = service_manager::shell_quote_posix(&build_codesign_requirement(
        &format!("{APP_BUNDLE_ID}.agent"),
        verified_leaf,
    ));
    let shell_cmd = format!(
        "set -e; \
         KEEP_STAGE=0; \
         ROOT_STAGE=$(/usr/bin/mktemp -d {q_parent}/.rc-root-upd.XXXXXX); \
         trap 'if [ \"$KEEP_STAGE\" = \"0\" ]; then /bin/rm -rf \"$ROOT_STAGE\"; fi' EXIT; \
         /bin/chmod 0700 \"$ROOT_STAGE\"; \
         /usr/bin/ditto --noacl {q_src} \"$ROOT_STAGE/RabbitControl.app\"; \
         /usr/sbin/chown -Rh root:wheel \"$ROOT_STAGE/RabbitControl.app\"; \
         /bin/chmod -RN \"$ROOT_STAGE/RabbitControl.app\" 2>/dev/null || true; \
         /bin/chmod -R ug-s,go-w \"$ROOT_STAGE/RabbitControl.app\"; \
         /usr/bin/codesign --verify --deep --strict -R {q_req_app} \"$ROOT_STAGE/RabbitControl.app\"; \
         /usr/bin/codesign --verify --strict -R {q_req_daemon} \"$ROOT_STAGE/RabbitControl.app/Contents/MacOS/rc-daemon\"; \
         /usr/bin/codesign --verify --strict -R {q_req_agent} \"$ROOT_STAGE/RabbitControl.app/Contents/MacOS/rc-host-agent\"; \
         VER=$(/usr/bin/plutil -extract CFBundleShortVersionString raw -o - \"$ROOT_STAGE/RabbitControl.app/Contents/Info.plist\"); \
         VER=${{VER#v}}; VER=${{VER#V}}; \
         [ \"$VER\" = {q_ver} ]; \
         /usr/bin/xattr -drs com.apple.quarantine \"$ROOT_STAGE/RabbitControl.app\" 2>/dev/null || true; \
         if [ -e {q_dst} ] || [ -L {q_dst} ]; then /bin/mv {q_dst} \"$ROOT_STAGE/RabbitControl.app.bak\"; fi; \
         if ! /bin/mv \"$ROOT_STAGE/RabbitControl.app\" {q_dst}; then \
           if [ -e \"$ROOT_STAGE/RabbitControl.app.bak\" ] || [ -L \"$ROOT_STAGE/RabbitControl.app.bak\" ]; then \
             if ! /bin/mv \"$ROOT_STAGE/RabbitControl.app.bak\" {q_dst}; then \
               KEEP_STAGE=1; \
               echo \"rollback failed, backup preserved at $ROOT_STAGE/RabbitControl.app.bak\" >&2; \
             fi; \
           fi; \
           exit 1; \
         fi"
    );
    let escaped_applescript = shell_cmd.replace('\\', "\\\\").replace('"', "\\\"");
    let script =
        format!("do shell script \"{escaped_applescript}\" with administrator privileges\n");
    (shell_cmd, script)
}

/// 判定 IPC 报错是否属于读写超时（覆盖 macOS `SO_RCVTIMEO` `EAGAIN` 及统一超时前缀）。
pub(crate) fn is_ipc_timeout_error(err: &str) -> bool {
    err.contains("读取 IPC 响应超时")
        || err.contains("发送 IPC 请求超时")
        || err.contains("刷新 IPC 请求超时")
        || err.contains("TimedOut")
        || err.contains("WouldBlock")
        || err.contains("Resource temporarily unavailable")
}

/// 当 `InstallVerifiedUpdate` 120s IPC 超时后，向 `rc-daemon` 轮询 `GetInstallUpdateStatus` 对账真实安装结果，消除状态分叉。
pub(crate) fn reconcile_daemon_install_status_with<F>(
    expected_sha256: &str,
    original_err: &str,
    max_wait: Duration,
    poll_interval: Duration,
    mut query_status: F,
) -> Result<(), String>
where
    F: FnMut() -> Result<ServiceResponse, String>,
{
    let target_sha = expected_sha256.to_ascii_lowercase();
    let poll_step = poll_interval.max(Duration::from_millis(1));
    let start = Instant::now();
    loop {
        match query_status() {
            Ok(ServiceResponse::InstallUpdateStatus(DaemonUpdateInstallStatus::Succeeded {
                expected_sha256: sha,
            })) if sha.eq_ignore_ascii_case(&target_sha) => return Ok(()),
            Ok(ServiceResponse::InstallUpdateStatus(DaemonUpdateInstallStatus::Failed {
                expected_sha256: sha,
                message,
            })) if sha.eq_ignore_ascii_case(&target_sha) => return Err(message),
            Ok(ServiceResponse::InstallUpdateStatus(DaemonUpdateInstallStatus::Running {
                expected_sha256: sha,
                ..
            })) if sha.eq_ignore_ascii_case(&target_sha) => {
                let Some(remaining) = max_wait.checked_sub(start.elapsed()) else {
                    return Err(
                        "后台守护服务仍在安装更新，请稍后确认版本状态，切勿重复触发安装"
                            .to_string(),
                    );
                };
                if remaining.is_zero() {
                    return Err(
                        "后台守护服务仍在安装更新，请稍后确认版本状态，切勿重复触发安装"
                            .to_string(),
                    );
                }
                thread::sleep(remaining.min(poll_step));
            }
            // 旧版 rc-daemon（不识别 GetInstallUpdateStatus 返回 Error/Ok）、Idle、SHA 不匹配或非超时通信故障：立即回退原超时错误。
            Ok(_) | Err(_) => return Err(format_daemon_update_ipc_error(original_err)),
        }
    }
}

/// 统一执行已校验安装包的安装与可选重启。
pub fn install_verified_update(
    package_path: &Path,
    expected_sha256: &str,
    restart_after: bool,
    is_remote_headless: bool,
) -> Result<(), String> {
    let target_app = resolve_target_app_bundle();
    let svc_status = service_manager::query_service_status();
    let daemon_sock = config_paths::daemon_socket_path();
    let secret_path = config_paths::ipc_secret_path();

    // 路径 A：已安装系统级后台服务 → 严格仅允许交由 root rc-daemon 复核并维持 root:wheel 归属，daemon 离线时 fail-closed，严禁降权回退。
    if svc_status.installed {
        check_daemon_update_readiness(
            svc_status.installed,
            svc_status.daemon_running,
            daemon_sock.exists(),
        )?;
        let norm_sha = expected_sha256.to_ascii_lowercase();
        let call_res = IpcClient::call(
            &daemon_sock,
            &secret_path,
            ServiceRequest::InstallVerifiedUpdate {
                dmg_path: package_path.to_string_lossy().to_string(),
                expected_sha256: norm_sha.clone(),
                target_app_path: target_app.to_string_lossy().to_string(),
            },
            Duration::from_secs(120),
        );
        match call_res {
            Ok(ServiceResponse::Ok) => {
                if restart_after {
                    schedule_post_install_restart(target_app, true, is_remote_headless);
                }
                return Ok(());
            }
            Ok(ServiceResponse::Error { message }) => return Err(message),
            Ok(other) => {
                return Err(format!("后台守护服务返回异常更新响应: {other:?}"));
            }
            Err(ipc_err) => {
                if is_ipc_timeout_error(&ipc_err) {
                    reconcile_daemon_install_status_with(
                        &norm_sha,
                        &ipc_err,
                        Duration::from_secs(60),
                        Duration::from_secs(1),
                        || {
                            IpcClient::call(
                                &daemon_sock,
                                &secret_path,
                                ServiceRequest::GetInstallUpdateStatus,
                                Duration::from_secs(3),
                            )
                        },
                    )?;
                    if restart_after {
                        schedule_post_install_restart(target_app, true, is_remote_headless);
                    }
                    return Ok(());
                }
                return Err(format_daemon_update_ipc_error(&ipc_err));
            }
        }
    }

    // 路径 B：独立模式且目标父目录与既有应用均归属当前用户可直接替换 → 本进程直接验证并原子替换。
    if can_replace_app_directly(&target_app) {
        install_verified_dmg_direct(package_path, expected_sha256, &target_app)?;
        if restart_after {
            schedule_post_install_restart(target_app, false, is_remote_headless);
        }
        return Ok(());
    }

    // 路径 C：独立模式且目标目录需要管理员权限。
    if is_remote_headless {
        return Err(
            "被控端未安装系统级后台服务且当前应用目录需要管理员权限，请在被控端「设置 → 常规」安装系统级后台服务后再远程更新"
                .to_string(),
        );
    }

    #[cfg(target_os = "macos")]
    {
        install_verified_dmg_via_osascript(package_path, expected_sha256, &target_app)?;
        if restart_after {
            schedule_post_install_restart(target_app, false, false);
        }
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        Err("当前仅支持在 macOS 上执行自动更新".to_string())
    }
}
