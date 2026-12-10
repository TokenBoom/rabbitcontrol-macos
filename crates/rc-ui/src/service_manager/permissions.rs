//! macOS 系统服务共享目录单用户 `U:wheel 0700/0600` 权限模型、启动期全树自愈与守护进程日志轮转。
//!
//! 全模块 `#![deny(unsafe_code)]`，使用稳定版 `std::os::unix::fs::lchown` 与 `O_NOFOLLOW`
//! 彻底消除 `staff (gid 20)` / `2770` / `0660` 多用户暴露面与符号链接提权风险。

#![deny(unsafe_code)]

use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use crate::config_paths;

/// 系统后台服务绑定桌面用户 UID 的环境变量名（由 `root:wheel 0644` launchd plist 注入）。
pub const ENV_SERVICE_OWNER_UID: &str = "RC_SERVICE_OWNER_UID";

/// root 守护进程（`rc-daemon`）专属 launchd 日志目录（归属 `root:wheel 0700`，普通用户零访问）。
pub const MACOS_SYSTEM_LOG_DIR: &str = "/Library/Logs/RabbitControl";

/// `rc-daemon` 单个 launchd 标准输出/错误日志文件的轮转阈值（8 MiB，保留 `.1` 备份，总计 ≤ 16 MiB）。
pub const MAX_DAEMON_LAUNCHD_LOG_BYTES: u64 = 8 * 1024 * 1024;

/// 严格私有文件权限位（零组/其他权限）。
pub const PRIVATE_FILE_MODE: u32 = 0o600;

/// 严格私有目录权限位（零 `setgid`、零组/其他权限）。
pub const PRIVATE_DIR_MODE: u32 = 0o700;

/// macOS `open(2)` `O_NOFOLLOW | O_NONBLOCK` 标志位常量（拒绝末端符号链接与 FIFO 永久阻塞）。
#[cfg(target_os = "macos")]
pub const MACOS_O_NOFOLLOW_NONBLOCK: i32 = 0x0100 | 0x0004;

/// 解析当前系统后台服务绑定的非 root 桌面用户 UID。
///
/// 优先级：
/// 1. `RC_SERVICE_OWNER_UID` 环境变量（拒绝 `0` 与非法文本）；
/// 2. 存量旧 plist 回退：检查 `system_config_dir()` 非符号链接目录属主 `uid > 0`。
pub fn resolve_service_owner_uid() -> Option<u32> {
    if let Some(raw) = std::env::var_os(ENV_SERVICE_OWNER_UID) {
        if let Ok(uid) = raw.to_string_lossy().trim().parse::<u32>() {
            if uid > 0 {
                return Some(uid);
            }
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let sys_dir = config_paths::system_config_dir();
        if let Ok(meta) = fs::symlink_metadata(&sys_dir) {
            if !meta.file_type().is_symlink() && meta.file_type().is_dir() && meta.uid() > 0 {
                return Some(meta.uid());
            }
        }
    }
    None
}

/// 当 root 进程在系统托管目录内创建新文件、目录或 Socket 时，使用 `lchown` 将其原子归属为 `U:wheel`（gid `0`）。
///
/// 普通用户写盘时 `meta.uid() != 0` 直接早退，绝不触发 `EPERM`。
pub fn sync_shared_system_ownership(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if !config_paths::is_shared_system_path(path) {
            return;
        }
        let Ok(meta) = fs::symlink_metadata(path) else {
            return;
        };
        if meta.uid() != 0 {
            return;
        }
        let Some(owner_uid) = resolve_service_owner_uid() else {
            return;
        };
        let _ = std::os::unix::fs::lchown(path, Some(owner_uid), Some(0));
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

#[cfg(unix)]
fn is_managed_private_dir(dir: &Path) -> bool {
    if dir.starts_with(config_paths::config_dir())
        || dir.starts_with(config_paths::user_config_dir())
    {
        return true;
    }
    config_paths::is_shared_system_path(dir)
}

#[cfg(unix)]
fn reject_symlink_ancestors_within_managed(dir: &Path) -> Result<(), String> {
    let mut cursor = Some(dir);
    while let Some(cur) = cursor {
        if !is_managed_private_dir(cur) {
            break;
        }
        if let Ok(meta) = fs::symlink_metadata(cur) {
            if meta.file_type().is_symlink() {
                return Err(format!("拒绝穿透托管符号链接目录: {}", cur.display()));
            }
        }
        cursor = cur.parent();
    }
    Ok(())
}

/// 确保私有目录存在并具备严格 `0700` 权限与正确属主（拒绝符号链接，绝不篡改 `/tmp` 等外部既有目录权限）。
pub fn ensure_private_dir(dir: &Path) -> Result<(), String> {
    if dir.as_os_str().is_empty() {
        return Ok(());
    }

    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(format!("拒绝使用符号链接作为私有目录: {}", dir.display()));
            }
            if !meta.file_type().is_dir() {
                return Err(format!("目标路径不是目录: {}", dir.display()));
            }
            #[cfg(unix)]
            if is_managed_private_dir(dir) {
                reject_symlink_ancestors_within_managed(dir)?;
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(dir, fs::Permissions::from_mode(PRIVATE_DIR_MODE));
                sync_shared_system_ownership(dir);
            }
            return Ok(());
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(format!("检查目录失败 {}: {err}", dir.display()));
        }
    }

    let mut missing = Vec::new();
    let mut cursor = Some(dir);
    while let Some(cur) = cursor {
        if cur.as_os_str().is_empty() {
            break;
        }
        match fs::symlink_metadata(cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    #[cfg(unix)]
                    let reject = is_managed_private_dir(cur);
                    #[cfg(not(unix))]
                    let reject = false;
                    if reject {
                        return Err(format!("拒绝穿透托管符号链接目录: {}", cur.display()));
                    }
                }
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                missing.push(cur.to_path_buf());
                cursor = cur.parent();
            }
            Err(err) => {
                return Err(format!("检查父目录失败 {}: {err}", cur.display()));
            }
        }
    }

    for sub in missing.into_iter().rev() {
        #[cfg(unix)]
        let create_res = {
            use std::os::unix::fs::DirBuilderExt;
            fs::DirBuilder::new().mode(PRIVATE_DIR_MODE).create(&sub)
        };
        #[cfg(not(unix))]
        let create_res = fs::create_dir(&sub);

        match create_res {
            Ok(()) => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = fs::set_permissions(&sub, fs::Permissions::from_mode(PRIVATE_DIR_MODE));
                    sync_shared_system_ownership(&sub);
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                let meta = fs::symlink_metadata(&sub)
                    .map_err(|e| format!("检查并发创建目录失败 {}: {e}", sub.display()))?;
                if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                    return Err(format!("目标路径不是合法目录: {}", sub.display()));
                }
                #[cfg(unix)]
                if is_managed_private_dir(&sub) {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = fs::set_permissions(&sub, fs::Permissions::from_mode(PRIVATE_DIR_MODE));
                    sync_shared_system_ownership(&sub);
                }
            }
            Err(err) => {
                return Err(format!("创建目录失败 {}: {err}", sub.display()));
            }
        }
    }
    Ok(())
}

/// 写盘后对单个文件或单层目录执行幂等权限收紧（`0600`/`0700`）与 root 侧属主归属同步。
///
/// 供 `rc-daemon` / LoginWindow `rc-host-agent` 在调用上游写盘接口后做零竞争兜底收口。
pub fn tighten_path_mode_and_owner(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let Ok(meta) = fs::symlink_metadata(path) else {
            return;
        };
        if meta.file_type().is_symlink() {
            return;
        }
        let target_mode = if meta.file_type().is_dir() {
            PRIVATE_DIR_MODE
        } else {
            PRIVATE_FILE_MODE
        };
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(target_mode));
        sync_shared_system_ownership(path);
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

/// 递归收紧单个目录及其直接子项的权限与属主（跳过所有符号链接，供 `certs/` 等子目录写后兜底）。
pub fn tighten_dir_tree_shallow(dir: &Path) {
    tighten_path_mode_and_owner(dir);
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        tighten_path_mode_and_owner(&entry.path());
    }
}

/// 启动期权限树自愈结果统计（供日志与单测验证）。
#[derive(Default, Clone, PartialEq, Eq)]
pub struct HardenTreeReport {
    /// 收紧的目录数量。
    pub hardened_dirs: usize,
    /// 收紧的常规文件与 Socket 数量。
    pub hardened_files: usize,
    /// 发现并移除的非法符号链接数量。
    pub removed_symlinks: usize,
    /// 修复前是否检测到遗留的宽松 group/other 权限位（`mode & 0o077 != 0`）。
    pub had_legacy_permissive_mode: bool,
    /// 是否因冷启动且检测到历史宽松权限而轮换了 `ipc.secret`。
    pub rotated_ipc_secret: bool,
    /// 若本轮执行了 `ipc.secret` 轮换，记录轮换前的旧密钥（仅用于向抢跑启动的旧 Agent 发送 `RestartForUpgrade`）。
    pub rotated_previous_secret: Option<String>,
}

impl std::fmt::Debug for HardenTreeReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HardenTreeReport")
            .field("hardened_dirs", &self.hardened_dirs)
            .field("hardened_files", &self.hardened_files)
            .field("removed_symlinks", &self.removed_symlinks)
            .field(
                "had_legacy_permissive_mode",
                &self.had_legacy_permissive_mode,
            )
            .field("rotated_ipc_secret", &self.rotated_ipc_secret)
            .field(
                "rotated_previous_secret",
                &self
                    .rotated_previous_secret
                    .as_deref()
                    .map(|_| "[REDACTED]"),
            )
            .finish()
    }
}

/// 对系统配置根目录树执行无符号链接递归权限自愈（收敛为 `owner_uid:0`、`0700`/`0600`）。
///
/// - 绝不跟随任何符号链接；发现目录内存在符号链接直接删除（系统配置目录不允许符号链接）。
/// - 当 `rotate_secret_if_permissive == true`（例如刚开机冷启动）且检测到目录树或 `ipc.secret`
///   曾存在宽松组/其他权限位（`mode & 0o077 != 0`）时，自动删除旧 `run/ipc.secret` 以强制轮换。
/// - 桌面热升级时传入 `rotate_secret_if_permissive = false`，仅立即收紧权限位而不撕裂在途 Agent。
pub fn harden_config_tree_at(
    root: &Path,
    owner_uid: Option<u32>,
    rotate_secret_if_permissive: bool,
) -> HardenTreeReport {
    let mut report = HardenTreeReport::default();
    let Ok(root_meta) = fs::symlink_metadata(root) else {
        return report;
    };
    if root_meta.file_type().is_symlink() || !root_meta.file_type().is_dir() {
        return report;
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let is_root = rc_platform_macos::current_effective_uid() == Some(0);
        let effective_owner = owner_uid.filter(|&uid| uid > 0);
        let mut stack: Vec<PathBuf> = vec![root.to_path_buf()];
        const MAX_VISITED_ENTRIES: usize = 4096;
        let mut visited: usize = 0;

        while let Some(dir) = stack.pop() {
            visited += 1;
            if visited > MAX_VISITED_ENTRIES {
                break;
            }
            let Ok(meta) = fs::symlink_metadata(&dir) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                if dir != root && fs::remove_file(&dir).is_ok() {
                    report.removed_symlinks += 1;
                }
                continue;
            }
            if !meta.file_type().is_dir() {
                continue;
            }
            let cur_mode = meta.permissions().mode() & 0o7777;
            if (cur_mode & 0o077) != 0 || (cur_mode & 0o6000) != 0 {
                report.had_legacy_permissive_mode = true;
            }
            if is_root {
                let target_uid = effective_owner.unwrap_or(0);
                if meta.uid() != target_uid || meta.gid() != 0 {
                    let _ = std::os::unix::fs::lchown(&dir, Some(target_uid), Some(0));
                }
            }
            if cur_mode != PRIVATE_DIR_MODE {
                let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(PRIVATE_DIR_MODE));
                report.hardened_dirs += 1;
            }

            let Ok(rd) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in rd.flatten() {
                visited += 1;
                if visited > MAX_VISITED_ENTRIES {
                    break;
                }
                let path = entry.path();
                let Ok(emeta) = fs::symlink_metadata(&path) else {
                    continue;
                };
                if emeta.file_type().is_symlink() {
                    if fs::remove_file(&path).is_ok() {
                        report.removed_symlinks += 1;
                    }
                    continue;
                }
                if emeta.file_type().is_dir() {
                    stack.push(path);
                    continue;
                }
                let fmode = emeta.permissions().mode() & 0o7777;
                if (fmode & 0o077) != 0 || (fmode & 0o6000) != 0 {
                    report.had_legacy_permissive_mode = true;
                }
                if is_root {
                    let target_uid = effective_owner.unwrap_or(0);
                    if emeta.uid() != target_uid || emeta.gid() != 0 {
                        let _ = std::os::unix::fs::lchown(&path, Some(target_uid), Some(0));
                    }
                }
                if fmode != PRIVATE_FILE_MODE {
                    let _ =
                        fs::set_permissions(&path, fs::Permissions::from_mode(PRIVATE_FILE_MODE));
                    report.hardened_files += 1;
                }
            }
        }

        if rotate_secret_if_permissive && report.had_legacy_permissive_mode {
            let secret_path = root.join("run/ipc.secret");
            if let Ok(smeta) = fs::symlink_metadata(&secret_path) {
                if !smeta.file_type().is_dir() {
                    let prev_secret = crate::service_ipc::read_ipc_secret(&secret_path).ok();
                    if fs::remove_file(&secret_path).is_ok() {
                        report.rotated_ipc_secret = true;
                        report.rotated_previous_secret = prev_secret;
                    }
                }
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (owner_uid, rotate_secret_if_permissive);
    }

    report
}

/// 对 `rc-daemon` 专属 launchd 日志文件执行安全有界轮转（`O_NOFOLLOW` 防 symlink，超 `max_bytes` 备份 `.1` 并原地截断归零）。
///
/// 因 launchd 以 `O_APPEND` 打开 `StandardOutPath`/`StandardErrorPath`，原地截断后当前运行中的
/// stdout/stderr 文件描述符会立即从偏移 0 继续追加写入，无稀疏空洞且无需重启进程。
pub fn rotate_launchd_log_if_oversized(log_path: &Path, max_bytes: u64) -> bool {
    if max_bytes == 0 {
        return false;
    }
    let Ok(meta) = fs::symlink_metadata(log_path) else {
        return false;
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_file() || meta.len() < max_bytes {
        return false;
    }

    let mut read_opts = OpenOptions::new();
    read_opts.read(true).write(true);
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        read_opts.custom_flags(MACOS_O_NOFOLLOW_NONBLOCK);
    }
    let Ok(mut file) = read_opts.open(log_path) else {
        return false;
    };
    let Ok(fmeta) = file.metadata() else {
        return false;
    };
    if !fmeta.file_type().is_file() || fmeta.len() < max_bytes {
        return false;
    }

    let mut backup_os = log_path.as_os_str().to_os_string();
    backup_os.push(".1");
    let backup_path = PathBuf::from(backup_os);
    if let Ok(bak_meta) = fs::symlink_metadata(&backup_path) {
        if bak_meta.file_type().is_symlink() || bak_meta.file_type().is_dir() {
            return false;
        }
    }

    let tmp_name = format!(
        ".{}.rot.{}.tmp",
        log_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("daemon.log"),
        std::process::id()
    );
    let tmp_backup = log_path
        .parent()
        .map(|p| p.join(&tmp_name))
        .unwrap_or_else(|| PathBuf::from(&tmp_name));
    let _ = fs::remove_file(&tmp_backup);

    let mut bak_opts = OpenOptions::new();
    bak_opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        bak_opts.mode(PRIVATE_FILE_MODE);
    }
    if let Ok(mut bak_file) = bak_opts.open(&tmp_backup) {
        let mut buf = [0u8; 64 * 1024];
        let mut copied: u64 = 0;
        let mut copy_ok = true;
        while copied < max_bytes {
            let to_read = ((max_bytes - copied) as usize).min(buf.len());
            match file.read(&mut buf[..to_read]) {
                Ok(0) => break,
                Ok(n) => {
                    if bak_file.write_all(&buf[..n]).is_err() {
                        copy_ok = false;
                        break;
                    }
                    copied += n as u64;
                }
                Err(_) => {
                    copy_ok = false;
                    break;
                }
            }
        }
        if copy_ok {
            let _ = bak_file.sync_all();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ =
                    fs::set_permissions(&tmp_backup, fs::Permissions::from_mode(PRIVATE_FILE_MODE));
            }
            let _ = fs::rename(&tmp_backup, &backup_path);
        } else {
            let _ = fs::remove_file(&tmp_backup);
        }
    }

    if file.set_len(0).is_ok() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(log_path, fs::Permissions::from_mode(PRIVATE_FILE_MODE));
        }
        true
    } else {
        false
    }
}

/// 批量检查并轮转 `log_dir` 下 `daemon.stdout.log` 与 `daemon.stderr.log`。
pub fn rotate_daemon_launchd_logs_in(log_dir: &Path, max_bytes: u64) {
    for name in ["daemon.stdout.log", "daemon.stderr.log"] {
        let _ = rotate_launchd_log_if_oversized(&log_dir.join(name), max_bytes);
    }
}

/// 在系统临时目录中以高熵随机名 + 原子 `0700` 创建一次性暂存目录（防止 `/tmp` 预置符号链接抢注）。
#[cfg(any(target_os = "macos", test))]
pub(super) fn create_secure_staging_dir(prefix: &str) -> Result<PathBuf, String> {
    use rand::rngs::OsRng;
    use rand::RngCore;

    let mut rand_bytes = [0u8; 8];
    OsRng.fill_bytes(&mut rand_bytes);
    let suffix = crate::service_ipc::encode_hex_lower(&rand_bytes);
    let dir = std::env::temp_dir().join(format!("{prefix}-{}-{suffix}", std::process::id()));

    #[cfg(unix)]
    let create_res = {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new().mode(PRIVATE_DIR_MODE).create(&dir)
    };
    #[cfg(not(unix))]
    let create_res = fs::create_dir(&dir);
    create_res.map_err(|e| format!("创建安全暂存目录失败 {}: {e}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(PRIVATE_DIR_MODE));
    }
    Ok(dir)
}

/// 以 `create_new + 0o600` 在暂存目录中原子写入单个暂存文件（拒绝覆盖既有文件或符号链接）。
#[cfg(any(target_os = "macos", test))]
pub(super) fn write_staged_file_0600(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(PRIVATE_FILE_MODE);
    }
    let mut file = opts
        .open(path)
        .map_err(|e| format!("创建暂存文件失败 {}: {e}", path.display()))?;
    file.write_all(bytes)
        .map_err(|e| format!("写入暂存文件失败 {}: {e}", path.display()))?;
    file.sync_all()
        .map_err(|e| format!("落盘暂存文件失败 {}: {e}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(PRIVATE_FILE_MODE));
    }
    Ok(())
}

/// 构造系统级后台服务安装的提权 Shell 脚本（零 `:20`、`2770`、`660`，先 `bootout` 再轮换密钥并全深度收紧 `U:wheel 0700/0600`）。
#[cfg(any(target_os = "macos", test))]
#[allow(clippy::too_many_arguments)]
pub(super) fn build_install_privilege_script(
    target_uid: u32,
    sys_cfg: &Path,
    daemon_log_dir: &Path,
    user_cfg: &Path,
    tmp_daemon: &Path,
    tmp_agent: &Path,
    fresh_install: bool,
) -> String {
    use super::plist::{render_launchctl_bootstrap_with_retry, render_launchctl_wait_unloaded};
    use super::{
        shell_quote_posix, AGENT_LABEL, AGENT_PLIST_PATH, DAEMON_LABEL, DAEMON_PLIST_PATH,
    };

    let run_dir = sys_cfg.join("run");
    let certs_dir = sys_cfg.join("certs");
    let log_dir = sys_cfg.join("logs");
    let manual_stop = run_dir.join("manual-stop");
    let marker = sys_cfg.join(config_paths::SERVICE_MANAGED_MARKER);
    let ipc_secret = run_dir.join("ipc.secret");
    let open_perm_check = run_dir.join("open-perm-check");

    let copy_files = ["server.json", "auth.json", "prefs.json"]
        .into_iter()
        .filter_map(|name| {
            let src = user_cfg.join(name);
            let dst = sys_cfg.join(name);
            let src_q = shell_quote_posix(&src.to_string_lossy());
            let dst_q = shell_quote_posix(&dst.to_string_lossy());
            if src.is_file() {
                if fresh_install {
                    Some(format!(
                        "if [ -f {src} ] && [ ! -L {src} ]; then rm -f {dst}; cp -P {src} {dst}; fi",
                        src = src_q,
                        dst = dst_q,
                    ))
                } else {
                    Some(format!(
                        "if [ -f {src} ] && [ ! -L {src} ]; then if [ -L {dst} ]; then rm -f {dst}; fi; if [ ! -e {dst} ]; then cp -P {src} {dst}; fi; fi",
                        src = src_q,
                        dst = dst_q,
                    ))
                }
            } else if fresh_install && name == "auth.json" {
                Some(format!("rm -f {dst}", dst = dst_q))
            } else {
                None
            }
        })
        .collect::<Vec<_>>()
        .join("; ");

    let user_certs = user_cfg.join("certs");
    let copy_certs = if user_certs.is_dir() {
        let src_q = shell_quote_posix(&user_certs.to_string_lossy());
        let dst_q = shell_quote_posix(&certs_dir.to_string_lossy());
        if fresh_install {
            format!(
                concat!(
                    "if [ -d {src} ] && [ ! -L {src} ]; then ",
                    "if [ -L {dst} ]; then rm -f {dst}; fi; ",
                    "mkdir -p {dst} && find {dst} -maxdepth 1 -type l -delete 2>/dev/null || true && ",
                    "cp -RP {src}/. {dst}/; fi"
                ),
                src = src_q,
                dst = dst_q,
            )
        } else {
            format!(
                concat!(
                    "if [ -d {src} ] && [ ! -L {src} ]; then ",
                    "if [ -L {dst} ]; then rm -f {dst}; fi; ",
                    "mkdir -p {dst} && find {dst} -maxdepth 1 -type l -delete 2>/dev/null || true; ",
                    "if [ ! -e {dst_meta} ]; then cp -RP {src}/. {dst}/; fi; fi"
                ),
                src = src_q,
                dst = dst_q,
                dst_meta = shell_quote_posix(&certs_dir.join("device_cert.pem").to_string_lossy()),
            )
        }
    } else {
        String::new()
    };

    let user_privacy = user_cfg.join("privacy");
    let sys_privacy = sys_cfg.join("privacy");
    let copy_privacy = if user_privacy.is_dir() {
        format!(
            concat!(
                "if [ -d {src} ] && [ ! -L {src} ]; then ",
                "if [ -L {dst} ]; then rm -f {dst}; fi; ",
                "mkdir -p {dst} && find {dst} -maxdepth 1 -type l -delete 2>/dev/null || true; ",
                "cp -RP {src}/. {dst}/ 2>/dev/null || true; fi"
            ),
            src = shell_quote_posix(&user_privacy.to_string_lossy()),
            dst = shell_quote_posix(&sys_privacy.to_string_lossy()),
        )
    } else {
        String::new()
    };

    let legacy_launchd_logs = [
        "daemon.stdout.log",
        "daemon.stderr.log",
        "agent.stdout.log",
        "agent.stderr.log",
    ]
    .into_iter()
    .map(|f| shell_quote_posix(&log_dir.join(f).to_string_lossy()))
    .collect::<Vec<_>>()
    .join(" ");

    let stale_socks = ["daemon.sock", "agent.sock", "gui.sock"]
        .into_iter()
        .map(|f| shell_quote_posix(&run_dir.join(f).to_string_lossy()))
        .collect::<Vec<_>>()
        .join(" ");

    format!(
        concat!(
            "set -e; ",
            "TARGET_UID={target_uid}; ",
            "id -un \"$TARGET_UID\" >/dev/null 2>&1 || {{ echo 'invalid target uid' >&2; exit 1; }}; ",
            "for p in {tmp_daemon} {tmp_agent}; do ",
            "if [ ! -f \"$p\" ] || [ -L \"$p\" ] || [ \"$(stat -f '%u' \"$p\")\" != \"$TARGET_UID\" ]; then ",
            "echo 'refusing untrusted staged plist' >&2; exit 1; fi; done; ",
            "launchctl bootout system/{daemon_label} >/dev/null 2>&1 || true; ",
            "launchctl bootout \"gui/$TARGET_UID/{agent_label}\" >/dev/null 2>&1 || true; ",
            "{wait_daemon_unloaded}; ",
            "{wait_agent_unloaded}; ",
            "for d in {sys_cfg} {run_dir} {certs_dir} {log_dir} {daemon_log_dir}; do ",
            "if [ -L \"$d\" ]; then rm -f \"$d\"; fi; done; ",
            "mkdir -p {sys_cfg} {run_dir} {certs_dir} {log_dir} {daemon_log_dir}; ",
            "find {sys_cfg} -type l -delete 2>/dev/null || true; ",
            "find {daemon_log_dir} -type l -delete 2>/dev/null || true; ",
            "{copy_files} ",
            "{copy_certs} ",
            "{copy_privacy} ",
            "rm -f {manual_stop} {marker} {ipc_secret} {open_perm_check} {stale_socks} {legacy_launchd_logs}; ",
            "printf '1\\n' > {marker}; ",
            "find {sys_cfg} -type l -delete 2>/dev/null || true; ",
            "chown -Rh \"$TARGET_UID:0\" {sys_cfg}; ",
            "chmod -RN {sys_cfg} 2>/dev/null || true; ",
            "find {sys_cfg} -type d -exec chmod 700 {{}} +; ",
            "find {sys_cfg} -type f -exec chmod 600 {{}} +; ",
            "chown -Rh root:wheel {daemon_log_dir}; ",
            "chmod -RN {daemon_log_dir} 2>/dev/null || true; ",
            "chmod 700 {daemon_log_dir}; ",
            "find {daemon_log_dir} -type f -exec chmod 600 {{}} +; ",
            "cp -P {tmp_daemon} {daemon_plist}; ",
            "cp -P {tmp_agent} {agent_plist}; ",
            "chown -h root:wheel {daemon_plist} {agent_plist}; ",
            "chmod 644 {daemon_plist} {agent_plist}; ",
            "{bootstrap_daemon}; ",
            "{bootstrap_agent}"
        ),
        target_uid = target_uid,
        sys_cfg = shell_quote_posix(&sys_cfg.to_string_lossy()),
        run_dir = shell_quote_posix(&run_dir.to_string_lossy()),
        certs_dir = shell_quote_posix(&certs_dir.to_string_lossy()),
        log_dir = shell_quote_posix(&log_dir.to_string_lossy()),
        daemon_log_dir = shell_quote_posix(&daemon_log_dir.to_string_lossy()),
        copy_files = if copy_files.is_empty() {
            String::new()
        } else {
            format!("{copy_files};")
        },
        copy_certs = if copy_certs.is_empty() {
            String::new()
        } else {
            format!("{copy_certs};")
        },
        copy_privacy = if copy_privacy.is_empty() {
            String::new()
        } else {
            format!("{copy_privacy};")
        },
        manual_stop = shell_quote_posix(&manual_stop.to_string_lossy()),
        marker = shell_quote_posix(&marker.to_string_lossy()),
        ipc_secret = shell_quote_posix(&ipc_secret.to_string_lossy()),
        open_perm_check = shell_quote_posix(&open_perm_check.to_string_lossy()),
        stale_socks = stale_socks,
        legacy_launchd_logs = legacy_launchd_logs,
        tmp_daemon = shell_quote_posix(&tmp_daemon.to_string_lossy()),
        tmp_agent = shell_quote_posix(&tmp_agent.to_string_lossy()),
        daemon_plist = shell_quote_posix(DAEMON_PLIST_PATH),
        agent_plist = shell_quote_posix(AGENT_PLIST_PATH),
        daemon_label = DAEMON_LABEL,
        agent_label = AGENT_LABEL,
        wait_daemon_unloaded = render_launchctl_wait_unloaded(&format!("system/{DAEMON_LABEL}")),
        wait_agent_unloaded =
            render_launchctl_wait_unloaded(&format!("\"gui/$TARGET_UID/{AGENT_LABEL}\"")),
        bootstrap_daemon = render_launchctl_bootstrap_with_retry(
            "system",
            &format!("system/{DAEMON_LABEL}"),
            &shell_quote_posix(DAEMON_PLIST_PATH),
        ),
        bootstrap_agent = render_launchctl_bootstrap_with_retry(
            "\"gui/$TARGET_UID\"",
            &format!("\"gui/$TARGET_UID/{AGENT_LABEL}\""),
            &shell_quote_posix(AGENT_PLIST_PATH),
        ),
    )
}

/// 构造系统级后台服务卸载的提权 Shell 脚本（精确使用调用用户 UID/GID 回迁用户态并彻底清理系统目录残留）。
#[cfg(any(target_os = "macos", test))]
pub(super) fn build_uninstall_privilege_script(
    target_uid: u32,
    target_gid: u32,
    sys_cfg: &Path,
    daemon_log_dir: &Path,
    user_cfg: &Path,
) -> String {
    use super::plist::render_launchctl_wait_unloaded;
    use super::{
        shell_quote_posix, AGENT_LABEL, AGENT_PLIST_PATH, DAEMON_LABEL, DAEMON_PLIST_PATH,
    };

    let marker = sys_cfg.join(config_paths::SERVICE_MANAGED_MARKER);
    let sys_certs = sys_cfg.join("certs");
    let usr_certs = user_cfg.join("certs");
    let sys_privacy = sys_cfg.join("privacy");
    let usr_privacy = user_cfg.join("privacy");

    let restore_certs = format!(
        concat!(
            "if [ -L {usr_certs} ]; then rm -f {usr_certs}; fi; ",
            "if [ ! -L {usr_certs} ]; then ",
            "if [ ! -f {sys_cert_pem} ] || [ -L {sys_cert_pem} ]; then rm -f {usr_cert_pem} {usr_cert_meta}; fi; ",
            "if [ ! -f {sys_cert_meta} ] || [ -L {sys_cert_meta} ]; then rm -f {usr_cert_meta}; fi; ",
            "fi; ",
            "if [ -d {sys_certs} ] && [ ! -L {sys_certs} ]; then ",
            "mkdir -p {usr_certs} && ",
            "find {usr_certs} -maxdepth 1 -type l -delete 2>/dev/null || true && ",
            "cp -RP {sys_certs}/. {usr_certs}/ && ",
            "chown -Rh \"$TARGET_UID:$TARGET_GID\" {usr_certs} && chmod 700 {usr_certs} && ",
            "find {usr_certs} -maxdepth 1 -type f ! -type l -exec chmod 600 {{}} +; fi"
        ),
        sys_certs = shell_quote_posix(&sys_certs.to_string_lossy()),
        usr_certs = shell_quote_posix(&usr_certs.to_string_lossy()),
        sys_cert_pem = shell_quote_posix(&sys_certs.join("device_cert.pem").to_string_lossy()),
        sys_cert_meta =
            shell_quote_posix(&sys_certs.join("device_cert_meta.json").to_string_lossy()),
        usr_cert_pem = shell_quote_posix(&usr_certs.join("device_cert.pem").to_string_lossy()),
        usr_cert_meta =
            shell_quote_posix(&usr_certs.join("device_cert_meta.json").to_string_lossy()),
    );

    let restore_privacy = format!(
        concat!(
            "if [ -d {sys_privacy} ] && [ ! -L {sys_privacy} ]; then ",
            "if [ -L {usr_privacy} ]; then rm -f {usr_privacy}; fi; ",
            "mkdir -p {usr_privacy} && ",
            "find {usr_privacy} -maxdepth 1 -type l -delete 2>/dev/null || true && ",
            "cp -RP {sys_privacy}/. {usr_privacy}/ 2>/dev/null || true && ",
            "chown -Rh \"$TARGET_UID:$TARGET_GID\" {usr_privacy} && chmod 700 {usr_privacy} && ",
            "find {usr_privacy} -maxdepth 1 -type f ! -type l -exec chmod 600 {{}} +; fi"
        ),
        sys_privacy = shell_quote_posix(&sys_privacy.to_string_lossy()),
        usr_privacy = shell_quote_posix(&usr_privacy.to_string_lossy()),
    );

    let restore_user_cfg = ["server.json", "auth.json", "prefs.json"]
        .into_iter()
        .map(|name| {
            let sys_f = sys_cfg.join(name);
            let usr_f = user_cfg.join(name);
            let sys_q = shell_quote_posix(&sys_f.to_string_lossy());
            let usr_q = shell_quote_posix(&usr_f.to_string_lossy());
            if name == "auth.json" {
                format!(
                    "if [ -f {sys_f} ] && [ ! -L {sys_f} ]; then rm -f {usr_f}; cp -P {sys_f} {usr_f} && chown -h \"$TARGET_UID:$TARGET_GID\" {usr_f} && chmod 600 {usr_f}; else rm -f {usr_f}; fi",
                    sys_f = sys_q,
                    usr_f = usr_q,
                )
            } else {
                format!(
                    "if [ -f {sys_f} ] && [ ! -L {sys_f} ]; then rm -f {usr_f}; cp -P {sys_f} {usr_f} && chown -h \"$TARGET_UID:$TARGET_GID\" {usr_f} && chmod 600 {usr_f}; fi",
                    sys_f = sys_q,
                    usr_f = usr_q,
                )
            }
        })
        .collect::<Vec<_>>()
        .join("; ");

    let cleanup_sys_entries = [
        "server.json",
        "auth.json",
        "prefs.json",
        "hardware-caps-cache.json",
        "certs",
        "run",
        "wallpapers",
        "privacy",
        "terminal-fonts",
        "logs",
    ]
    .into_iter()
    .map(|name| shell_quote_posix(&sys_cfg.join(name).to_string_lossy()))
    .collect::<Vec<_>>()
    .join(" ");

    format!(
        concat!(
            "set -e; ",
            "TARGET_UID={target_uid}; TARGET_GID={target_gid}; ",
            "id -un \"$TARGET_UID\" >/dev/null 2>&1 || {{ echo 'invalid target uid' >&2; exit 1; }}; ",
            "if [ -L {user_cfg} ]; then echo 'refusing symlink user config dir' >&2; exit 1; fi; ",
            "mkdir -p {user_cfg}; ",
            "chown -h \"$TARGET_UID:$TARGET_GID\" {user_cfg}; ",
            "chmod 700 {user_cfg}; ",
            "launchctl bootout \"gui/$TARGET_UID/{agent_label}\" >/dev/null 2>&1 || true; ",
            "launchctl bootout system/{daemon_label} >/dev/null 2>&1 || true; ",
            "{wait_agent_unloaded}; ",
            "{wait_daemon_unloaded}; ",
            "{restore_user_cfg}; ",
            "{restore_certs}; ",
            "{restore_privacy}; ",
            "rm -f {agent_plist} {daemon_plist} {marker}; ",
            "rm -rf {cleanup_sys_entries} {daemon_log_dir}; ",
            "rmdir {sys_cfg} 2>/dev/null || true"
        ),
        target_uid = target_uid,
        target_gid = target_gid,
        user_cfg = shell_quote_posix(&user_cfg.to_string_lossy()),
        restore_user_cfg = restore_user_cfg,
        restore_certs = restore_certs,
        restore_privacy = restore_privacy,
        agent_label = AGENT_LABEL,
        daemon_label = DAEMON_LABEL,
        wait_agent_unloaded =
            render_launchctl_wait_unloaded(&format!("\"gui/$TARGET_UID/{AGENT_LABEL}\"")),
        wait_daemon_unloaded = render_launchctl_wait_unloaded(&format!("system/{DAEMON_LABEL}")),
        agent_plist = shell_quote_posix(AGENT_PLIST_PATH),
        daemon_plist = shell_quote_posix(DAEMON_PLIST_PATH),
        marker = shell_quote_posix(&marker.to_string_lossy()),
        cleanup_sys_entries = cleanup_sys_entries,
        daemon_log_dir = shell_quote_posix(&daemon_log_dir.to_string_lossy()),
        sys_cfg = shell_quote_posix(&sys_cfg.to_string_lossy()),
    )
}
