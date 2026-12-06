//! UDS IPC 安全原语：私有 `0700` 套接字目录、内核对端身份校验（`getpeereid` + `LOCAL_PEERPID`）、
//! 256-bit 随机子进程认证令牌（恒定时间比对）与死 PID 过期文件清扫。

use std::fs::OpenOptions;
use std::io;
use std::os::fd::RawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// 父进程向 `--dock-proxy` 子进程传递 256-bit 随机认证令牌的环境变量名（严禁走 CLI `argv`）。
pub const RC_DOCK_PROXY_AUTH_TOKEN_ENV: &str = "RC_DOCK_PROXY_AUTH_TOKEN";

/// 返回当前进程真实 UID。
#[must_use]
pub(crate) fn current_uid() -> u32 {
    // SAFETY: `libc::getuid()` 无前置条件且线程安全，总是返回当前进程真实 UID。
    unsafe { libc::getuid() }
}

/// 生成 256-bit（32 字节）加密安全随机认证令牌（64 字符小写十六进制）。
#[must_use]
pub fn generate_auth_token() -> String {
    let mut bytes = [0u8; 32];
    fill_random_bytes(&mut bytes);
    let mut hex = String::with_capacity(64);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

#[cfg(target_os = "macos")]
fn fill_random_bytes(dst: &mut [u8]) {
    // SAFETY: `dst.as_mut_ptr()` 指向有效可写内存，长度为 `dst.len()`，`arc4random_buf` 为 macOS CSPRNG。
    unsafe {
        libc::arc4random_buf(dst.as_mut_ptr().cast::<libc::c_void>(), dst.len());
    }
}

#[cfg(not(target_os = "macos"))]
fn fill_random_bytes(dst: &mut [u8]) {
    use std::io::Read as _;
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        if f.read_exact(dst).is_ok() {
            return;
        }
    }
    // 兜底：两段 UUID v4 字节拼接（仅在无 /dev/urandom 的异常沙箱中触发）。
    let u1 = uuid::Uuid::new_v4();
    let u2 = uuid::Uuid::new_v4();
    dst[..16].copy_from_slice(u1.as_bytes());
    dst[16..].copy_from_slice(u2.as_bytes());
}

/// 恒定时间字节切片比对（防时序侧信道泄露子进程认证令牌）。
#[must_use]
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff: u8 = 0;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    std::hint::black_box(diff) == 0
}

/// 检查目标 PID 是否已不存在（`kill(pid, 0)` 返回 `ESRCH`）。
#[must_use]
pub fn is_pid_dead(pid: u32) -> bool {
    if pid == 0 || pid > i32::MAX as u32 {
        return false;
    }
    // SAFETY: `kill(pid, 0)` 不发送任何信号，仅向内核查询该 PID 是否存活。
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if rc == 0 {
        return false;
    }
    io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

/// 计算 UDS 路径：优先置于私有 `0700` 目录 `$TMPDIR/rc-dock-ipc-<uid>/rc-dock-<parent_pid>.sock`，
/// 若 UTF-8 长度 `>= 100B` 则降级至 `/tmp/rc-d-<uid>/rc-dock-<parent_pid>.sock`（绝不直接置于全局可写 `/tmp`）。
#[must_use]
pub fn resolve_socket_path(parent_pid: u32) -> PathBuf {
    let uid = current_uid();
    resolve_socket_path_in(&std::env::temp_dir(), uid, parent_pid)
}

/// 可注入基础临时目录与 UID 的 UDS 路径计算纯函数（供单元测试验证私有子目录与长度降级分支）。
#[must_use]
pub fn resolve_socket_path_in(base_tmp: &Path, uid: u32, parent_pid: u32) -> PathBuf {
    let candidate = base_tmp
        .join(format!("rc-dock-ipc-{uid}"))
        .join(format!("rc-dock-{parent_pid}.sock"));
    if candidate.to_string_lossy().len() < 100 {
        candidate
    } else {
        PathBuf::from(format!("/tmp/rc-d-{uid}/rc-dock-{parent_pid}.sock"))
    }
}

/// 创建并强校验私有 `0700` 套接字父目录：
/// - 拒绝将套接字直接绑定到全局可写目录（如 `/tmp`、`/private/tmp`）；
/// - 校验 `symlink_metadata` 确认其非符号链接、为真实目录、属主为当前 `getuid()`；
/// - 强制收紧目录权限为 `0700`，彻底消除目录级 TOCTOU 窗口。
pub fn ensure_private_socket_dir(dir: &Path) -> io::Result<()> {
    if dir == Path::new("/tmp") || dir == Path::new("/private/tmp") {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "refusing to bind UDS directly in world-writable directory: {}",
                dir.display()
            ),
        ));
    }

    let uid = current_uid();
    match std::fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("UDS parent is not a real directory: {}", dir.display()),
                ));
            }
            if meta.uid() != uid {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "UDS parent {} owned by uid {}, expected {}",
                        dir.display(),
                        meta.uid(),
                        uid
                    ),
                ));
            }
            let mode = meta.mode() & 0o7777;
            if mode != 0o700 {
                std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if let Some(grandparent) = dir.parent() {
                if !grandparent.as_os_str().is_empty() && !grandparent.exists() {
                    std::fs::create_dir_all(grandparent)?;
                }
            }
            let mut builder = std::fs::DirBuilder::new();
            builder.mode(0o700);
            match builder.create(dir) {
                Ok(()) => {}
                Err(create_err) if create_err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(create_err) => return Err(create_err),
            }
            let meta = std::fs::symlink_metadata(dir)?;
            if meta.file_type().is_symlink() || !meta.is_dir() || meta.uid() != uid {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "UDS parent failed post-create validation: {}",
                        dir.display()
                    ),
                ));
            }
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        }
        Err(e) => return Err(e),
    }

    // 二次校验：防止 canonical 路径落回全局可写 /private/tmp 根目录本身。
    if let Ok(canon) = std::fs::canonicalize(dir) {
        if canon == Path::new("/tmp") || canon == Path::new("/private/tmp") {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "UDS parent canonicalizes to world-writable /tmp",
            ));
        }
    }
    Ok(())
}

/// 校验 UDS 对端内核凭证：`getpeereid(fd) == getuid()` 且 `LOCAL_PEERPID` 返回真实对端 PID。
#[cfg(target_os = "macos")]
pub fn verify_peer_credentials(fd: RawFd) -> io::Result<(u32, u32)> {
    let expected_uid = current_uid();
    let mut euid: libc::uid_t = libc::uid_t::MAX;
    let mut egid: libc::gid_t = libc::gid_t::MAX;
    // SAFETY: `fd` 为已接受的合法 UDS 套接字，`&mut euid` / `&mut egid` 为有效可写栈指针。
    let rc_eid = unsafe { libc::getpeereid(fd, &raw mut euid, &raw mut egid) };
    if rc_eid != 0 {
        return Err(io::Error::last_os_error());
    }
    if euid != expected_uid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("UDS peer euid {euid} does not match expected uid {expected_uid}"),
        ));
    }

    let mut peer_pid: libc::pid_t = 0;
    let mut pid_len = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
    // SAFETY: `fd` 为已接受的合法 UDS 套接字，`SOL_LOCAL` + `LOCAL_PEERPID` 写入栈上 `peer_pid`。
    let rc_pid = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_LOCAL,
            libc::LOCAL_PEERPID,
            (&raw mut peer_pid).cast::<libc::c_void>(),
            &raw mut pid_len,
        )
    };
    if rc_pid != 0 {
        return Err(io::Error::last_os_error());
    }
    if pid_len as usize != std::mem::size_of::<libc::pid_t>() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "unexpected LOCAL_PEERPID length: {pid_len} (expected {})",
                std::mem::size_of::<libc::pid_t>()
            ),
        ));
    }
    if peer_pid <= 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("invalid LOCAL_PEERPID value: {peer_pid}"),
        ));
    }
    Ok((euid, peer_pid as u32))
}

/// 非 macOS 平台对端凭证校验回退（仅用于跨平台编译检查）。
#[cfg(not(target_os = "macos"))]
pub fn verify_peer_credentials(_fd: RawFd) -> io::Result<(u32, u32)> {
    Ok((current_uid(), std::process::id()))
}

/// 清扫目录中已退出死 PID 遗留的 `rc-dock-<dead_pid>.sock` 文件，返回清扫数量。
pub fn sweep_stale_socket_files(dir: &Path) -> usize {
    let Ok(dir_meta) = std::fs::symlink_metadata(dir) else {
        return 0;
    };
    if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
        return 0;
    }
    let my_pid = std::process::id();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut removed = 0usize;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Some(pid_str) = name_str
            .strip_prefix("rc-dock-")
            .and_then(|s| s.strip_suffix(".sock"))
        else {
            continue;
        };
        let Ok(pid) = pid_str.parse::<u32>() else {
            continue;
        };
        if pid == my_pid || !is_pid_dead(pid) {
            continue;
        }
        let path = entry.path();
        if let Ok(meta) = std::fs::symlink_metadata(&path) {
            if !meta.is_dir() && std::fs::remove_file(&path).is_ok() {
                removed += 1;
            }
        }
    }
    removed
}

/// 启动期清扫遗留临时文件：
/// 1. `tmp_dir` 下已退出死 PID 遗留的 `rc-wdrop-<dead_pid>-*.part`；
/// 2. `tmp_dir/rc-notif-icons/*.png` 中修改时间早于 `max_notif_icon_age` 的过期图标。
pub fn sweep_stale_temp_artifacts(tmp_dir: &Path, max_notif_icon_age: Duration) -> usize {
    let mut removed = 0usize;
    let my_pid = std::process::id();

    if let Ok(entries) = std::fs::read_dir(tmp_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if !name_str.ends_with(".part") {
                continue;
            }
            let Some(rest) = name_str.strip_prefix("rc-wdrop-") else {
                continue;
            };
            let Some((pid_str, _)) = rest.split_once('-') else {
                continue;
            };
            let Ok(pid) = pid_str.parse::<u32>() else {
                continue;
            };
            if pid == my_pid || !is_pid_dead(pid) {
                continue;
            }
            let path = entry.path();
            if let Ok(meta) = std::fs::symlink_metadata(&path) {
                if !meta.is_dir() && std::fs::remove_file(&path).is_ok() {
                    removed += 1;
                }
            }
        }
    }

    let notif_dir = tmp_dir.join("rc-notif-icons");
    if let Ok(dir_meta) = std::fs::symlink_metadata(&notif_dir) {
        if !dir_meta.file_type().is_symlink() && dir_meta.is_dir() {
            let now = SystemTime::now();
            if let Ok(entries) = std::fs::read_dir(&notif_dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    let is_png = path
                        .extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case("png"));
                    if !is_png {
                        continue;
                    }
                    let Ok(meta) = std::fs::symlink_metadata(&path) else {
                        continue;
                    };
                    if meta.file_type().is_symlink() || meta.is_dir() {
                        continue;
                    }
                    let is_stale = meta
                        .modified()
                        .ok()
                        .and_then(|mtime| now.duration_since(mtime).ok())
                        .is_some_and(|age| age >= max_notif_icon_age);
                    if is_stale && std::fs::remove_file(&path).is_ok() {
                        removed += 1;
                    }
                }
            }
        }
    }

    removed
}

/// 按默认 `$TMPDIR` 与 1 小时通知图标阈值清扫历史临时产物（供 `DockProxyCoordinator` 启动期调用）。
pub fn sweep_default_temp_artifacts() -> usize {
    sweep_stale_temp_artifacts(&std::env::temp_dir(), Duration::from_secs(3600))
}

/// 安全移除普通文件或断开的套接字（不跟随符号链接，绝不删除目录）。
pub(crate) fn remove_file_no_follow(path: &Path) {
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if !meta.is_dir() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// 确认路径指向非符号链接的普通文件后再安全删除（防止符号链接攻击）。
pub(crate) fn remove_regular_file_only(path: &Path) {
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if !meta.file_type().is_symlink() && meta.is_file() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// 以 `O_NOFOLLOW` + `create_new(true)` 打开目标写入文件（用于验证或安全写入场景）。
#[allow(dead_code)]
pub(crate) fn create_new_no_follow(path: &Path) -> io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
}
