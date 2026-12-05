//! macOS POSIX 进程身份与 Unix Domain Socket 对端凭证查询辅助（极简安全封装）。
//!
//! 将唯一必要的 `libc::getpeereid` / `libc::geteuid` / `libc::getegid` 调用收敛在平台适配层，
//! 确保 `rc-ui` 控制面、IPC 与系统服务保持 100% `#![deny(unsafe_code)]`。

#![allow(unsafe_code)]
#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::undocumented_unsafe_blocks)]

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
