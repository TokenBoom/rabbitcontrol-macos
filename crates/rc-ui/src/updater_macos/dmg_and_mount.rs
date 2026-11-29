//! DMG 路径白名单校验、私有暂存复制与只读挂载校验。

use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
#[cfg(target_os = "macos")]
use std::process::{Command, Stdio};
#[cfg(target_os = "macos")]
use std::thread;
#[cfg(target_os = "macos")]
use std::time::Duration;

use sha2::{Digest, Sha256};

use crate::updater::{constant_time_eq_hex, is_valid_sha256_hex, MAX_UPDATE_PACKAGE_BYTES};

#[cfg(target_os = "macos")]
use super::install_and_verify::{
    check_version_monotonicity, resolve_installed_version_floor, verify_candidate_app_codesign,
};
#[cfg(target_os = "macos")]
use super::read_app_bundle_version;
use super::{
    create_private_dir_0700, current_exe_app_bundle, open_regular_file_no_follow, random_hex8,
};

/// 校验目标 `.app` 路径格式是否安全合法（绝对路径、无控制字符、无 `..`、以 `.app` 结尾且非根或 `/Applications`）。
pub fn validate_target_app_path(path: &Path) -> Result<(), String> {
    let raw = path
        .to_str()
        .ok_or_else(|| "目标应用路径不是合法 UTF-8".to_string())?;
    if raw.chars().any(|c| c.is_control()) {
        return Err("目标应用路径包含非法控制字符".to_string());
    }
    if !path.is_absolute() {
        return Err("目标应用路径必须为绝对路径".to_string());
    }
    for comp in path.components() {
        if matches!(comp, Component::ParentDir | Component::CurDir) {
            return Err("目标应用路径包含非法相对路径段".to_string());
        }
    }
    let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
        return Err("目标应用路径缺少文件名".to_string());
    };
    if !name.ends_with(".app") || name == ".app" {
        return Err("目标应用路径必须以 .app 结尾".to_string());
    }
    if path.parent().is_none() || path == Path::new("/Applications") {
        return Err("目标应用路径不合法".to_string());
    }
    Ok(())
}

/// 校验 `rc-daemon`（root 权限）允许替换的目标路径白名单：
/// 仅允许替换当前 `rc-daemon` 所属 `.app` Bundle 或 `/Applications/RabbitControl.app`，
/// 防止即使本机低权限进程拿到 IPC 密钥也无法覆写系统任意路径。
pub fn validate_daemon_target_app_path(requested: &Path) -> Result<PathBuf, String> {
    validate_target_app_path(requested)?;
    let requested_canon = canonicalize_app_target(requested)?;
    let mut allowed: Vec<PathBuf> = Vec::new();
    if let Ok(p) = canonicalize_app_target(Path::new("/Applications/RabbitControl.app")) {
        allowed.push(p);
    }
    if let Some(own) = current_exe_app_bundle() {
        if let Ok(p) = canonicalize_app_target(&own) {
            allowed.push(p);
        }
    }
    if allowed.iter().any(|a| a == &requested_canon) {
        Ok(requested_canon)
    } else {
        Err(format!(
            "拒绝替换非白名单路径（仅允许更新当前已安装的 RabbitControl.app）: {}",
            requested.display()
        ))
    }
}

/// 校验 `rc-daemon`（root 权限）接受的输入 DMG 路径：
/// 必须位于受信任临时目录（`/tmp` / `/private/tmp` / `/var/folders` / `/private/var/folders`）且文件名为 `rc-*.dmg`，
/// 防止非特权用户借由 root 守护进程探测任意系统敏感文件。
pub fn validate_daemon_dmg_path(dmg_path: &Path) -> Result<PathBuf, String> {
    let raw = dmg_path
        .to_str()
        .ok_or_else(|| "安装包路径不是合法 UTF-8".to_string())?;
    if raw.chars().any(|c| c.is_control()) || !dmg_path.is_absolute() {
        return Err("安装包路径格式无效".to_string());
    }
    for comp in dmg_path.components() {
        if matches!(comp, Component::ParentDir | Component::CurDir) {
            return Err("安装包路径包含非法相对路径段".to_string());
        }
    }
    let Some(file_name) = dmg_path.file_name().and_then(|s| s.to_str()) else {
        return Err("安装包缺少文件名".to_string());
    };
    let lower_name = file_name.to_ascii_lowercase();
    if !lower_name.starts_with("rc-") || !lower_name.ends_with(".dmg") {
        return Err("仅允许从受控临时更新安装包（rc-*.dmg）执行升级".to_string());
    }
    let parent = dmg_path
        .parent()
        .ok_or_else(|| "安装包路径缺少父目录".to_string())?;
    let canon_parent = fs::canonicalize(parent)
        .map_err(|e| format!("解析安装包父目录失败 {}: {e}", parent.display()))?;
    let allowed_roots = [
        Path::new("/tmp"),
        Path::new("/private/tmp"),
        Path::new("/var/folders"),
        Path::new("/private/var/folders"),
    ];
    if !allowed_roots
        .iter()
        .any(|root| canon_parent.starts_with(root))
    {
        return Err("仅允许从系统临时目录中的更新包执行升级".to_string());
    }
    Ok(canon_parent.join(file_name))
}

fn canonicalize_app_target(path: &Path) -> Result<PathBuf, String> {
    let parent = path
        .parent()
        .ok_or_else(|| "目标应用路径缺少父目录".to_string())?;
    let name = path
        .file_name()
        .ok_or_else(|| "目标应用路径缺少文件名".to_string())?;
    let canon_parent = fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
    Ok(canon_parent.join(name))
}

/// 将外部传入的 DMG 安全复制到原子 `0700` 私有临时目录并同步计算校验 SHA-256（防 TOCTOU 与 FIFO 阻塞，且绝不泄露文件真实摘要）。
#[cfg(any(target_os = "macos", test))]
pub(super) fn copy_dmg_to_private_staging_and_verify(
    src_dmg: &Path,
    expected_sha256: &str,
) -> Result<(PathBuf, PathBuf), String> {
    if !is_valid_sha256_hex(expected_sha256) {
        return Err("期望 SHA-256 摘要格式无效".to_string());
    }
    let (mut src, meta_len) = open_regular_file_no_follow(src_dmg)?;
    if meta_len == 0 || meta_len > MAX_UPDATE_PACKAGE_BYTES {
        return Err("安装包体积异常".to_string());
    }

    let staging_dir = std::env::temp_dir().join(format!(
        "rc-dmg-stage-{}-{}",
        std::process::id(),
        random_hex8()
    ));
    create_private_dir_0700(&staging_dir)?;
    let staged_dmg = staging_dir.join("package.dmg");

    let copy_res = (|| -> Result<(), String> {
        let mut dst_opts = OpenOptions::new();
        dst_opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            dst_opts.mode(0o600);
        }
        let mut dst = dst_opts
            .open(&staged_dmg)
            .map_err(|e| format!("创建隔离副本失败: {e}"))?;
        let mut hasher = Sha256::new();
        let mut buf = [0u8; 64 * 1024];
        let mut total = 0u64;
        loop {
            let n = src
                .read(&mut buf)
                .map_err(|e| format!("读取安装包失败: {e}"))?;
            if n == 0 {
                break;
            }
            total = total.saturating_add(n as u64);
            if total > MAX_UPDATE_PACKAGE_BYTES {
                return Err("安装包体积超出 200 MiB 安全上限".to_string());
            }
            hasher.update(&buf[..n]);
            dst.write_all(&buf[..n])
                .map_err(|e| format!("写入隔离副本失败: {e}"))?;
        }
        dst.sync_all()
            .map_err(|e| format!("落盘隔离副本失败: {e}"))?;
        if total == 0 {
            return Err("安装包为空文件".to_string());
        }
        let actual = crate::service_ipc::encode_hex_lower(&hasher.finalize());
        if !constant_time_eq_hex(&actual, expected_sha256) {
            return Err("安装包 SHA-256 校验失败（摘要不匹配）".to_string());
        }
        Ok(())
    })();

    if let Err(e) = copy_res {
        let _ = fs::remove_dir_all(&staging_dir);
        return Err(e);
    }

    Ok((staging_dir, staged_dmg))
}

#[cfg(target_os = "macos")]
pub(super) struct DmgMountGuard {
    mount_point: PathBuf,
}

#[cfg(target_os = "macos")]
impl DmgMountGuard {
    /// 在已有的 `0700` 私有 `staging_dir` 内原子创建挂载点并只读挂载 DMG。
    pub(super) fn attach_in(staging_dir: &Path, dmg_path: &Path) -> Result<Self, String> {
        let mount_point = staging_dir.join("mnt");
        create_private_dir_0700(&mount_point)?;

        let out = Command::new("/usr/bin/hdiutil")
            .args([
                "attach",
                "-nobrowse",
                "-readonly",
                "-noverify",
                "-noautoopen",
                "-mountpoint",
            ])
            .arg(&mount_point)
            .arg(dmg_path)
            .output()
            .map_err(|e| {
                let _ = fs::remove_dir_all(&mount_point);
                format!("调用 hdiutil 挂载 DMG 失败: {e}")
            })?;

        if !out.status.success() {
            let _ = fs::remove_dir_all(&mount_point);
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            return Err(format!("挂载 DMG 失败: {stderr}"));
        }

        Ok(Self { mount_point })
    }

    pub(super) fn path(&self) -> &Path {
        &self.mount_point
    }
}

#[cfg(target_os = "macos")]
impl Drop for DmgMountGuard {
    fn drop(&mut self) {
        for attempt in 0..2 {
            let status = Command::new("/usr/bin/hdiutil")
                .args(["detach", "-force"])
                .arg(&self.mount_point)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            if status.is_ok_and(|s| s.success()) {
                break;
            }
            if attempt == 0 {
                thread::sleep(Duration::from_millis(200));
            }
        }
        let _ = fs::remove_dir_all(&self.mount_point);
    }
}

/// 校验挂载后的 DMG 内容（目录完整性 + 严格版本防降级 + `codesign -R` 证书叶钉扎），返回 `(app_path, verified_leaf_sha1, candidate_version)`。
#[cfg(target_os = "macos")]
pub(super) fn locate_and_verify_app_in_mount(
    mount_point: &Path,
    target_app_path: &Path,
    current_app_bundle: Option<&Path>,
) -> Result<(PathBuf, &'static str, String), String> {
    let app_path = mount_point.join("RabbitControl.app");
    let meta = fs::symlink_metadata(&app_path)
        .map_err(|_| "DMG 镜像内未找到 RabbitControl.app".to_string())?;
    if !meta.file_type().is_dir() {
        return Err("DMG 镜像内的 RabbitControl.app 不是有效目录".to_string());
    }
    let plist_path = app_path.join("Contents/Info.plist");
    let plist_meta = fs::symlink_metadata(&plist_path)
        .map_err(|_| "更新包缺少 Contents/Info.plist".to_string())?;
    if !plist_meta.file_type().is_file() {
        return Err("更新包 Contents/Info.plist 非普通文件".to_string());
    }
    let macos_dir = app_path.join("Contents/MacOS");
    for required in ["rc-daemon", "rc-host-agent"] {
        let p = macos_dir.join(required);
        let m =
            fs::symlink_metadata(&p).map_err(|_| format!("更新包缺少核心可执行文件 {required}"))?;
        if !m.file_type().is_file() {
            return Err(format!("更新包 {required} 非普通文件"));
        }
    }

    let candidate_ver = read_app_bundle_version(&app_path)
        .ok_or_else(|| "更新包 Info.plist 缺少有效的 CFBundleShortVersionString".to_string())?;
    let floor_ver = resolve_installed_version_floor(target_app_path, current_app_bundle)?;
    check_version_monotonicity(&candidate_ver, Some(&floor_ver))?;

    let verified_leaf = verify_candidate_app_codesign(&app_path, current_app_bundle)?;
    Ok((app_path, verified_leaf, candidate_ver))
}
