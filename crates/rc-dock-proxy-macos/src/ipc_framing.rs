//! UDS 套接字描述符安全属性配置与 5 字节定长头帧读写辅助（从 `ipc.rs` 拆出以保持单文件 `<= 1,200` 行）。

use std::io::{self, Read, Write};
use std::os::fd::RawFd;
use std::os::unix::net::UnixStream;

use crate::ipc_proto::{IPC_FRAME_HEADER_LEN, SOCKET_BUF_BYTES};

/// 强制为套接字 fd 设置 `FD_CLOEXEC`、`SO_NOSIGPIPE = 1`（macOS）及 `2 MiB` 收发缓冲区。
pub fn configure_ipc_socket_fd(fd: RawFd) -> io::Result<()> {
    set_fd_cloexec(fd)?;
    set_socket_buffers_and_nosigpipe(fd);
    Ok(())
}

/// 为文件描述符强制置位 `FD_CLOEXEC`（红队 M-P0-1：杜绝子进程 #2 继承子进程 #1 的 UDS fd）。
pub fn set_fd_cloexec(fd: RawFd) -> io::Result<()> {
    // SAFETY: `fd` 为调用方传入的合法打开文件描述符，`F_GETFD`/`F_SETFD` 仅修改该 fd 的标志位。
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: 同上，为已查询标志位追加 `FD_CLOEXEC`。
    let rc = unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// 查询指定文件描述符是否已设置 `FD_CLOEXEC`（供外部集成测试断言）。
pub fn fd_has_cloexec(fd: RawFd) -> io::Result<bool> {
    // SAFETY: `fd` 为调用方持有的有效文件描述符，`F_GETFD` 为只读查询。
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((flags & libc::FD_CLOEXEC) != 0)
}

fn set_socket_buffers_and_nosigpipe(fd: RawFd) {
    #[cfg(target_os = "macos")]
    {
        let one: libc::c_int = 1;
        // SAFETY: `fd` 为合法套接字，`&one` 指向有效的 `c_int`，长度匹配。
        let _ = unsafe {
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_NOSIGPIPE,
                (&raw const one).cast::<libc::c_void>(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
    }
    let buf_sz: libc::c_int = SOCKET_BUF_BYTES;
    // SAFETY: `fd` 为合法套接字，`&buf_sz` 指向有效的 `c_int`，设置内核发送缓冲区大小。
    let _ = unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_SNDBUF,
            (&raw const buf_sz).cast::<libc::c_void>(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    // SAFETY: 同上，设置内核接收缓冲区大小。
    let _ = unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_RCVBUF,
            (&raw const buf_sz).cast::<libc::c_void>(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
}

pub(crate) fn write_all_framed(stream: &mut UnixStream, data: &[u8]) -> io::Result<()> {
    let mut written = 0usize;
    while written < data.len() {
        match stream.write(&data[written..]) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "UDS socket closed while writing",
                ));
            }
            Ok(n) => written += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn read_exact_framed(stream: &mut UnixStream, buf: &mut [u8]) -> io::Result<()> {
    let mut offset = 0usize;
    while offset < buf.len() {
        match stream.read(&mut buf[offset..]) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "UDS socket EOF",
                ));
            }
            Ok(n) => offset += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

pub(crate) fn read_next_frame(
    stream: &mut UnixStream,
    max_payload: usize,
) -> io::Result<(u8, Vec<u8>)> {
    let mut header = [0u8; IPC_FRAME_HEADER_LEN];
    read_exact_framed(stream, &mut header)?;
    let kind = header[0];
    let len = u32::from_le_bytes([header[1], header[2], header[3], header[4]]) as usize;
    if len > max_payload {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("UDS frame length {len} exceeds limit {max_payload}"),
        ));
    }
    let mut payload = vec![0u8; len];
    if len > 0 {
        read_exact_framed(stream, &mut payload)?;
    }
    Ok((kind, payload))
}
