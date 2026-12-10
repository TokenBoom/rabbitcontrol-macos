//! `rc-host-agent` 跨进程单实例互斥锁（三态 `flock`）、双会话平稳交接与非绑定用户静默待机。
//!
//! - 全模块 `#![deny(unsafe_code)]`，使用稳定版 `std::fs::File::try_lock()` 内核咨询锁，
//!   进程崩溃或被 `SIGKILL` 时由内核自动释放；正常退出仅 `unlock()`，绝不 `remove_file` 避免 POSIX `flock` inode 竞态。
//! - 精确区分「已有活跃实例持锁（`Contended`）」、「冷启动权限自愈短暂竞态（`TransientPermissionDenied`）」与
//!   「符号链接/目录占用/持续权限异常（`Fatal`）」，防止文件系统异常被吞成静默待机黑洞。

use std::fs::{self, File, OpenOptions};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rc_ui::config_paths;
use rc_ui::service_ipc::is_unix_socket_listening;
use rc_ui::service_manager::permissions;

/// 系统共享目录下当前进程身份归属判定结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AgentUserAuth {
    /// 允许接管（非共享系统目录、`LoginWindow (root)` 或绑定桌面用户 `U`）。
    Authorized,
    /// 非绑定桌面用户在快速用户切换期间拉起的 LaunchAgent，必须静默待机不触碰共享目录。
    UnauthorizedNonOwner { euid: u32, owner_uid: u32 },
}

/// 纯逻辑判定当前 `rc-host-agent` 用户身份是否允许访问共享运行目录。
pub(crate) fn classify_agent_user_authorization(
    is_shared_system: bool,
    euid: Option<u32>,
    service_owner_uid: Option<u32>,
) -> AgentUserAuth {
    if !is_shared_system {
        return AgentUserAuth::Authorized;
    }
    let Some(uid) = euid else {
        return AgentUserAuth::Authorized;
    };
    if uid == 0 {
        return AgentUserAuth::Authorized;
    }
    if let Some(owner) = service_owner_uid.filter(|&o| o > 0) {
        if uid != owner {
            return AgentUserAuth::UnauthorizedNonOwner {
                euid: uid,
                owner_uid: owner,
            };
        }
    }
    AgentUserAuth::Authorized
}

/// 针对当前进程执行非绑定用户判定（兼容旧版缺失 `RC_SERVICE_OWNER_UID` 的 plist，通过目录属主回退）。
pub(crate) fn current_process_agent_user_auth(agent_sock: &Path) -> AgentUserAuth {
    let is_shared = config_paths::is_shared_system_path(agent_sock);
    let euid = rc_platform_macos::current_effective_uid();
    let owner_uid = if is_shared {
        permissions::resolve_service_owner_uid()
    } else {
        None
    };
    classify_agent_user_authorization(is_shared, euid, owner_uid)
}

/// 返回单实例锁文件路径（`$run_dir/agent.lock`）。
pub(crate) fn agent_lock_path() -> PathBuf {
    config_paths::run_dir().join("agent.lock")
}

/// 跨进程单实例 `flock` 守卫（析构仅释放内核锁，绝不删除锁文件防 inode 竞态）。
pub(crate) struct AgentLockGuard {
    file: File,
}

impl Drop for AgentLockGuard {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// 单次尝试获取 `agent.lock` 的四态结果（避免把致命文件系统错误吞成「锁竞争」）。
pub(crate) enum AgentLockAttempt {
    /// 成功持有内核独占锁。
    Acquired(AgentLockGuard),
    /// 锁正被同机另一活跃 `rc-host-agent` 持有（`TryLockError::WouldBlock`）。
    Contended,
    /// 仅限系统共享目录冷启动期间的瞬态 `PermissionDenied`（有界宽限重试，超时升级为 `Fatal`）。
    TransientPermissionDenied(String),
    /// 不可忽略的文件系统异常（符号链接/目录占用/持续权限错误/其他 OS 错误）。
    Fatal(String),
}

fn is_permission_denied_parent_error(parent: &Path, err_msg: &str) -> bool {
    if err_msg.contains("Permission denied") || err_msg.contains("os error 13") {
        return true;
    }
    let mut cursor = Some(parent);
    while let Some(cur) = cursor {
        if cur.as_os_str().is_empty() {
            break;
        }
        match fs::symlink_metadata(cur) {
            Err(e) if e.kind() == ErrorKind::PermissionDenied => return true,
            Err(e) if e.kind() == ErrorKind::NotFound => cursor = cur.parent(),
            _ => break,
        }
    }
    false
}

/// 单次非阻塞尝试获取 `$run_dir/agent.lock` 的独占内核锁（不跟随符号链接、拒绝目录/FIFO）。
pub(crate) fn try_acquire_agent_lock(lock_path: &Path) -> AgentLockAttempt {
    let is_shared = config_paths::is_shared_system_path(lock_path);

    if let Some(parent) = lock_path.parent() {
        if !parent.as_os_str().is_empty() {
            match fs::symlink_metadata(parent) {
                Ok(_) => {}
                Err(e) if e.kind() == ErrorKind::PermissionDenied && is_shared => {
                    return AgentLockAttempt::TransientPermissionDenied(format!(
                        "访问运行目录权限暂不可用 {}: {e}",
                        parent.display()
                    ));
                }
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => {
                    return AgentLockAttempt::Fatal(format!(
                        "检查运行目录失败 {}: {e}",
                        parent.display()
                    ));
                }
            }
            if let Err(err) = permissions::ensure_private_dir(parent) {
                if is_shared && is_permission_denied_parent_error(parent, &err) {
                    return AgentLockAttempt::TransientPermissionDenied(err);
                }
                return AgentLockAttempt::Fatal(err);
            }
        }
    }

    match fs::symlink_metadata(lock_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                return AgentLockAttempt::Fatal(format!(
                    "拒绝使用符号链接或非常规文件作为单实例锁: {}",
                    lock_path.display()
                ));
            }
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) if e.kind() == ErrorKind::PermissionDenied && is_shared => {
            return AgentLockAttempt::TransientPermissionDenied(format!(
                "读取单实例锁属性权限暂不可用 {}: {e}",
                lock_path.display()
            ));
        }
        Err(e) => {
            return AgentLockAttempt::Fatal(format!(
                "检查单实例锁失败 {}: {e}",
                lock_path.display()
            ));
        }
    }

    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(permissions::PRIVATE_FILE_MODE);
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(permissions::MACOS_O_NOFOLLOW_NONBLOCK);
    }

    let file = match opts.open(lock_path) {
        Ok(opened) => opened,
        Err(e) if e.kind() == ErrorKind::PermissionDenied && is_shared => {
            return AgentLockAttempt::TransientPermissionDenied(format!(
                "打开单实例锁权限暂不可用 {}: {e}",
                lock_path.display()
            ));
        }
        Err(e) => {
            return AgentLockAttempt::Fatal(format!(
                "打开单实例锁失败 {}: {e}",
                lock_path.display()
            ));
        }
    };

    let meta = match file.metadata() {
        Ok(m) => m,
        Err(e) => {
            return AgentLockAttempt::Fatal(format!(
                "读取已打开单实例锁属性失败 {}: {e}",
                lock_path.display()
            ));
        }
    };
    if !meta.file_type().is_file() {
        return AgentLockAttempt::Fatal(format!(
            "单实例锁目标不是普通文件: {}",
            lock_path.display()
        ));
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = file.set_permissions(fs::Permissions::from_mode(permissions::PRIVATE_FILE_MODE));
        permissions::sync_shared_system_ownership(lock_path);
    }

    match file.try_lock() {
        Ok(()) => AgentLockAttempt::Acquired(AgentLockGuard { file }),
        Err(std::fs::TryLockError::WouldBlock) => AgentLockAttempt::Contended,
        Err(std::fs::TryLockError::Error(e)) => {
            AgentLockAttempt::Fatal(format!("加锁单实例锁失败 {}: {e}", lock_path.display()))
        }
    }
}

/// 可取消短切片睡眠：在等待 `duration` 期间按 `slice` 轮询 `stop_flag` 与可选 `manual-stop` 标记。
///
/// 返回 `true` 表示收到停机信号提前唤醒；`false` 表示自然睡满 `duration`。
pub(crate) fn sleep_cancelable(
    duration: Duration,
    stop_flag: &AtomicBool,
    manual_stop_path: Option<&Path>,
    slice: Duration,
) -> bool {
    let check_cancelled =
        || stop_flag.load(Ordering::Acquire) || manual_stop_path.is_some_and(Path::exists);
    if check_cancelled() {
        return true;
    }
    let Some(deadline) = Instant::now().checked_add(duration) else {
        return false;
    };
    let step = slice.max(Duration::from_millis(5));
    while !check_cancelled() {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return false;
        };
        if remaining.is_zero() {
            return false;
        }
        std::thread::sleep(remaining.min(step));
    }
    true
}

/// 单实例待机轮询节拍配置（生产与确定性单元测试各自传入合适窗口）。
#[derive(Debug, Clone, Copy)]
pub(crate) struct StandbyConfig {
    /// 切换交接高速探测窗口（LoginWindow ↔ Aqua / 升级接管）。
    pub(crate) fast_handoff_window: Duration,
    /// 高速交接窗口内的探测间隔。
    pub(crate) fast_poll_interval: Duration,
    /// 超过交接窗口后的低频静默待机探测间隔。
    pub(crate) slow_poll_interval: Duration,
    /// 睡眠取消切片长度（决定 `SIGTERM` / `manual-stop` 最大退出响应延迟）。
    pub(crate) sleep_slice: Duration,
    /// 冷启动权限自愈瞬态 `PermissionDenied` 最大容忍宽限。
    pub(crate) permission_grace_window: Duration,
    /// 非 `RC_DAEMON_MODE` 手动启动遇锁冲突时的最大交接等待窗口。
    pub(crate) non_daemon_max_wait: Duration,
}

impl StandbyConfig {
    pub(crate) const fn production() -> Self {
        Self {
            fast_handoff_window: Duration::from_secs(5),
            fast_poll_interval: Duration::from_millis(100),
            slow_poll_interval: Duration::from_secs(1),
            sleep_slice: Duration::from_millis(150),
            permission_grace_window: Duration::from_secs(5),
            non_daemon_max_wait: Duration::from_secs(3),
        }
    }
}

/// 单实例互斥获取结果。
pub(crate) enum AgentLockOutcome {
    /// 已取得本机唯一活跃 `rc-host-agent` 身份。
    Acquired(AgentLockGuard),
    /// 待机等待期间收到 `SIGTERM` 或 `manual-stop`，应以退出码 `0` 优雅退出。
    StandbyExited,
}

/// 获取 `agent.lock` 单实例独占权；若已有活跃实例（含旧版无锁 `agent.sock` 监听者）则进入双阶段可取消待机。
pub(crate) fn acquire_agent_instance_lock_or_standby(
    lock_path: &Path,
    agent_sock: &Path,
    manual_stop_path: &Path,
    stop_flag: &AtomicBool,
    is_daemon_mode: bool,
    cfg: StandbyConfig,
) -> Result<AgentLockOutcome, String> {
    let started_at = Instant::now();
    let mut perm_denied_since: Option<Instant> = None;
    let mut logged_standby = false;

    loop {
        if stop_flag.load(Ordering::Acquire) || manual_stop_path.exists() {
            return Ok(AgentLockOutcome::StandbyExited);
        }

        match try_acquire_agent_lock(lock_path) {
            AgentLockAttempt::Acquired(guard) => {
                // 跨版本升级兼容：即使拿到新锁，仍探测是否存在尚未退出的旧版无锁 agent.sock 监听者。
                if !is_unix_socket_listening(agent_sock) {
                    return Ok(AgentLockOutcome::Acquired(guard));
                }
                drop(guard);
                perm_denied_since = None;
                if !is_daemon_mode && started_at.elapsed() >= cfg.non_daemon_max_wait {
                    return Err(format!(
                        "已有活跃的旧版 rc-host-agent 正在监听 {}，拒绝重复接管",
                        agent_sock.display()
                    ));
                }
                if !logged_standby && started_at.elapsed() >= cfg.fast_handoff_window {
                    eprintln!(
                        "[rc-host-agent] 检测到同机已有活跃实例监听 {}，进入低频待机模式等待接管或 SIGTERM",
                        agent_sock.display()
                    );
                    logged_standby = true;
                }
                let wait = if started_at.elapsed() < cfg.fast_handoff_window {
                    cfg.fast_poll_interval
                } else {
                    cfg.slow_poll_interval
                };
                if sleep_cancelable(wait, stop_flag, Some(manual_stop_path), cfg.sleep_slice) {
                    return Ok(AgentLockOutcome::StandbyExited);
                }
            }
            AgentLockAttempt::Contended => {
                perm_denied_since = None;
                if !is_daemon_mode && started_at.elapsed() >= cfg.non_daemon_max_wait {
                    return Err("已有活跃的 rc-host-agent 实例正在运行，拒绝重复接管".to_string());
                }
                if !logged_standby && started_at.elapsed() >= cfg.fast_handoff_window {
                    eprintln!(
                        "[rc-host-agent] 检测到同机已有活跃实例持有 {}，进入低频待机模式等待接管或 SIGTERM",
                        lock_path.display()
                    );
                    logged_standby = true;
                }
                let wait = if started_at.elapsed() < cfg.fast_handoff_window {
                    cfg.fast_poll_interval
                } else {
                    cfg.slow_poll_interval
                };
                if sleep_cancelable(wait, stop_flag, Some(manual_stop_path), cfg.sleep_slice) {
                    return Ok(AgentLockOutcome::StandbyExited);
                }
            }
            AgentLockAttempt::TransientPermissionDenied(err) => {
                let since = *perm_denied_since.get_or_insert_with(Instant::now);
                if since.elapsed() >= cfg.permission_grace_window {
                    return Err(err);
                }
                if sleep_cancelable(
                    cfg.fast_poll_interval,
                    stop_flag,
                    Some(manual_stop_path),
                    cfg.sleep_slice,
                ) {
                    return Ok(AgentLockOutcome::StandbyExited);
                }
            }
            AgentLockAttempt::Fatal(err) => return Err(err),
        }
    }
}

/// 启动期短退避可取消重试（吸收冷启动阶段 `rc-daemon` 权限自愈瞬间竞态）。
pub(crate) fn retry_startup_op_cancelable<T, F>(
    stop_flag: &AtomicBool,
    manual_stop_path: &Path,
    delays: &[Duration],
    mut op: F,
) -> Result<Option<T>, String>
where
    F: FnMut() -> Result<T, String>,
{
    let mut attempt = 0usize;
    loop {
        if stop_flag.load(Ordering::Acquire) || manual_stop_path.exists() {
            return Ok(None);
        }
        match op() {
            Ok(v) => return Ok(Some(v)),
            Err(err) => {
                let Some(&delay) = delays.get(attempt) else {
                    return Err(err);
                };
                attempt += 1;
                if sleep_cancelable(
                    delay,
                    stop_flag,
                    Some(manual_stop_path),
                    Duration::from_millis(100),
                ) {
                    return Ok(None);
                }
            }
        }
    }
}

/// `RC_DAEMON_MODE=1` 下遇不可恢复致命启动错误时，先进行可取消冷却退避再返回是否应以非零码退出。
///
/// 返回 `true` 表示冷却期间收到停机信号应以 `0` 干净退出；`false` 表示冷却结束应 `exit(1)`。
pub(crate) fn fatal_startup_cooldown_cancelled(
    is_daemon_mode: bool,
    stop_flag: &AtomicBool,
    manual_stop_path: &Path,
    cooldown: Duration,
) -> bool {
    if !is_daemon_mode {
        return false;
    }
    sleep_cancelable(
        cooldown,
        stop_flag,
        Some(manual_stop_path),
        Duration::from_millis(150),
    )
}
