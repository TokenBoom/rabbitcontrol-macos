//! macOS POSIX 进程身份、Unix Domain Socket 对端凭证查询与双 fd 事件等待封装。
//!
//! 将唯一必要的 `libc::getpeereid` / `libc::geteuid` / `libc::getegid` / `libc::poll` 调用收敛在
//! 平台适配层，确保 `rc-ui` 控制面、IPC 与系统服务保持 100% `#![deny(unsafe_code)]`。

#![allow(unsafe_code)]
#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::undocumented_unsafe_blocks)]

/// 双文件描述符 `poll(2)` 监听等待事件结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PollAcceptEvent {
    /// 监听套接字（`listener_fd`）可读，存在待接受的新连接。
    Ready,
    /// 唤醒通道（`wake_fd`）收到唤醒字节或对端关闭（`POLLIN` / `POLLHUP` / 错误）。
    Woken,
    /// 等待超时或被信号中断（`EINTR`），调用方应复查停机标志后继续。
    Timeout,
}

/// 返回当前进程有效用户 UID（仅 Unix 平台可用，非 Unix 返回 `None`）。
pub fn current_effective_uid() -> Option<u32> {
    #[cfg(target_os = "macos")]
    {
        // SAFETY: `geteuid` 无指针参数、无线程安全隐患且永不失败。
        Some(unsafe { libc::geteuid() })
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

/// 返回当前进程有效主组 GID（仅 Unix 平台可用，非 Unix 返回 `None`）。
pub fn current_effective_gid() -> Option<u32> {
    #[cfg(target_os = "macos")]
    {
        // SAFETY: `getegid` 无指针参数、无线程安全隐患且永不失败。
        Some(unsafe { libc::getegid() })
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

/// 查询已连接 Unix Domain Socket 对端进程的有效 UID（基于 macOS 内核 `getpeereid` / `LOCAL_PEERCRED`）。
#[cfg(unix)]
pub fn unix_stream_peer_uid(stream: &std::os::unix::net::UnixStream) -> std::io::Result<u32> {
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::io::AsRawFd;

        let mut euid: libc::uid_t = 0;
        let mut egid: libc::gid_t = 0;
        // SAFETY: `stream` 在本调用期间持续存活，fd 有效；`euid` 与 `egid` 为可写栈变量。
        let rc = unsafe { libc::getpeereid(stream.as_raw_fd(), &mut euid, &mut egid) };
        if rc == 0 {
            Ok(euid)
        } else {
            Err(std::io::Error::last_os_error())
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = stream;
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "unix_stream_peer_uid is only implemented on macOS",
        ))
    }
}

/// 在监听套接字与唤醒通道两个文件描述符上阻塞等待可读事件（用于消除 IPC `accept` 忙轮询）。
///
/// - 优先检查 `wake_fd`（`POLLIN | POLLHUP | POLLERR | POLLNVAL`），保证停机唤醒即时响应；
/// - 若 `listener_fd` 仅上报 `POLLERR | POLLNVAL | POLLHUP` 且无 `POLLIN`，返回错误触发调用方退避防空转；
/// - `EINTR` 与等待超时统一映射为 `Ok(PollAcceptEvent::Timeout)`，便于外层立即复查停机标志。
#[cfg(unix)]
pub fn poll_two_fds_readable(
    listener_fd: std::os::unix::io::BorrowedFd<'_>,
    wake_fd: std::os::unix::io::BorrowedFd<'_>,
    timeout_ms: i32,
) -> std::io::Result<PollAcceptEvent> {
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::io::AsRawFd;

        let mut fds = [
            libc::pollfd {
                fd: listener_fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: wake_fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];

        // SAFETY: `fds` 为长度 2 的有效栈数组，两个 `BorrowedFd` 在本调用期间均保持打开且有效；
        // `libc::poll` 仅读写这 2 个 `pollfd` 元素并按 `timeout_ms` 阻塞等待。
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout_ms) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                return Ok(PollAcceptEvent::Timeout);
            }
            return Err(err);
        }
        if rc == 0 {
            return Ok(PollAcceptEvent::Timeout);
        }

        let wake_mask = libc::POLLIN | libc::POLLHUP | libc::POLLERR | libc::POLLNVAL;
        if (fds[1].revents & wake_mask) != 0 {
            return Ok(PollAcceptEvent::Woken);
        }
        if (fds[0].revents & libc::POLLIN) != 0 {
            return Ok(PollAcceptEvent::Ready);
        }
        let listener_err_mask = libc::POLLERR | libc::POLLNVAL | libc::POLLHUP;
        if (fds[0].revents & listener_err_mask) != 0 {
            return Err(std::io::Error::other(format!(
                "listener fd poll error revents=0x{:x}",
                fds[0].revents
            )));
        }
        Ok(PollAcceptEvent::Timeout)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (listener_fd, wake_fd, timeout_ms);
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "poll_two_fds_readable is only implemented on macOS",
        ))
    }
}

/// 以独立会话（`setsid()`）和空标准流（`/dev/null`）在后台拉起脱离控制终端的守护子进程。
#[cfg(unix)]
pub fn spawn_detached_command(
    exe: &std::path::Path,
    args: &[&str],
    env_overrides: &[(&str, &str)],
) -> std::io::Result<()> {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    let mut cmd = Command::new(exe);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for &(k, v) in env_overrides {
        cmd.env(k, v);
    }
    // SAFETY: `libc::setsid()` 为 POSIX async-signal-safe 系统调用，在 fork 后 exec 前脱离控制终端，
    // 防止 CLI 退出或 SIGHUP 误杀常驻 `rcctl daemon`。
    unsafe {
        cmd.pre_exec(|| {
            let _ = libc::setsid();
            Ok(())
        });
    }
    cmd.spawn()?;
    Ok(())
}
