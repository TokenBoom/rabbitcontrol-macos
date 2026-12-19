//! macOS Unix Domain Socket 本地 IPC 传输（`0700`/`0600` 原子发布 + 双向 `getpeereid` 校验 + 排他文件锁防双开）。

use std::io::{BufReader, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use rc_ctl_core::error::{CtlError, CtlErrorCode};
use rc_ctl_core::ipc::{read_bounded_line, LocalIpcTransport, MAX_IPC_LINE_BYTES};

const MAX_IPC_CONNS: usize = 32;

/// macOS 原生 Unix Domain Socket IPC 实现（全安全 Rust，零 `unsafe`）。
#[derive(Debug, Default)]
pub struct MacosUdsIpc;

impl MacosUdsIpc {
    /// 返回守护监听 socket 路径（`<config_dir>/daemon.sock`）。
    #[must_use]
    pub fn socket_path(config_dir: &Path) -> PathBuf {
        config_dir.join("daemon.sock")
    }

    /// 返回单实例排他锁文件路径（`<config_dir>/daemon.lock`）。
    #[must_use]
    pub fn lock_path(config_dir: &Path) -> PathBuf {
        config_dir.join("daemon.lock")
    }
}

#[cfg(unix)]
fn verify_same_uid_peer(stream: &std::os::unix::net::UnixStream) -> bool {
    match (
        rc_platform_macos::current_effective_uid(),
        rc_platform_macos::unix_stream_peer_uid(stream),
    ) {
        (Some(expected), Ok(peer)) => peer == expected,
        _ => false,
    }
}

#[cfg(unix)]
fn ensure_private_config_dir(config_dir: &Path) -> Result<(), CtlError> {
    use std::os::unix::fs::PermissionsExt;

    if let Ok(meta) = std::fs::symlink_metadata(config_dir) {
        if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
            return Err(CtlError::new(
                CtlErrorCode::IoError,
                format!("拒绝使用符号链接或非目录配置路径: {}", config_dir.display()),
            ));
        }
    } else {
        std::fs::create_dir_all(config_dir)
            .map_err(|e| CtlError::new(CtlErrorCode::IoError, format!("创建配置目录失败: {e}")))?;
    }
    let meta = std::fs::symlink_metadata(config_dir)
        .map_err(|e| CtlError::new(CtlErrorCode::IoError, format!("检查配置目录失败: {e}")))?;
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return Err(CtlError::new(
            CtlErrorCode::IoError,
            format!("配置路径不是合法目录: {}", config_dir.display()),
        ));
    }
    std::fs::set_permissions(config_dir, std::fs::Permissions::from_mode(0o700)).map_err(|e| {
        CtlError::new(
            CtlErrorCode::IoError,
            format!("收紧配置目录权限 0700 失败 ({}): {e}", config_dir.display()),
        )
    })
}

#[cfg(unix)]
impl LocalIpcTransport for MacosUdsIpc {
    fn round_trip(
        &self,
        config_dir: &Path,
        line: &str,
        timeout: Duration,
    ) -> Result<String, CtlError> {
        use std::os::unix::fs::FileTypeExt;
        use std::os::unix::net::UnixStream;

        let sock_path = Self::socket_path(config_dir);
        let meta = match std::fs::symlink_metadata(&sock_path) {
            Ok(m) => m,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                return Err(CtlError::new(
                    CtlErrorCode::DaemonNotRunning,
                    format!("守护尚未启动（未找到 {}）", sock_path.display()),
                ));
            }
            Err(e) => {
                return Err(CtlError::new(
                    CtlErrorCode::IoError,
                    format!("检查守护 socket 失败: {e}"),
                ));
            }
        };
        if meta.file_type().is_symlink() || !meta.file_type().is_socket() {
            return Err(CtlError::new(
                CtlErrorCode::IoError,
                format!("拒绝连接非 Unix Socket 或符号链接: {}", sock_path.display()),
            ));
        }

        let mut stream = UnixStream::connect(&sock_path).map_err(|e| {
            if matches!(e.kind(), ErrorKind::ConnectionRefused | ErrorKind::NotFound) {
                CtlError::new(
                    CtlErrorCode::DaemonNotRunning,
                    format!("守护未在监听 ({}): {e}", sock_path.display()),
                )
            } else {
                CtlError::new(CtlErrorCode::IoError, format!("连接守护 socket 失败: {e}"))
            }
        })?;

        // 写出任何包含 ipc.secret 的字节之前，强制校验服务端对端 UID 与当前进程一致（fail-closed）。
        if !verify_same_uid_peer(&stream) {
            return Err(CtlError::new(
                CtlErrorCode::AuthRequired,
                "守护 socket 对端 UID 不匹配，拒绝发送本地凭据",
            ));
        }

        let _ = stream.set_read_timeout(Some(timeout));
        let _ = stream.set_write_timeout(Some(timeout));

        stream
            .write_all(format!("{line}\n").as_bytes())
            .and_then(|_| stream.flush())
            .map_err(|e| {
                CtlError::new(CtlErrorCode::IoError, format!("写入守护请求失败: {e}"))
                    .with_side_effect_possible(true)
            })?;

        let mut reader = BufReader::new(stream);
        read_bounded_line(&mut reader, MAX_IPC_LINE_BYTES)
            .map_err(|e| e.with_side_effect_possible(true))?
            .ok_or_else(|| {
                CtlError::new(CtlErrorCode::IoError, "守护提前关闭连接")
                    .with_side_effect_possible(true)
            })
    }

    fn serve_loop(
        &self,
        config_dir: &Path,
        stop: Arc<AtomicBool>,
        handler: Arc<dyn Fn(String) -> String + Send + Sync>,
    ) -> Result<(), CtlError> {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        use std::os::unix::io::AsFd;
        use std::os::unix::net::{UnixListener, UnixStream};

        ensure_private_config_dir(config_dir)?;

        // `acquire_file_lock` 内部自动附加 `.lock` 后缀，传入 `daemon` 对齐 `lock_path()` = `daemon.lock`。
        let lock_base = config_dir.join("daemon");
        let _lock_guard =
            rc_client_core::config_paths::acquire_file_lock(&lock_base, Duration::from_millis(200))
                .ok_or_else(|| {
                    CtlError::new(
                        CtlErrorCode::DeviceAlreadyConnected,
                        "已有存活的 rcctl daemon 正在运行",
                    )
                })?;

        let sock_path = Self::socket_path(config_dir);
        if let Ok(meta) = std::fs::symlink_metadata(&sock_path) {
            if meta.file_type().is_dir() {
                return Err(CtlError::new(
                    CtlErrorCode::IoError,
                    format!("socket 路径被目录占用: {}", sock_path.display()),
                ));
            }
        }

        // 先在同目录绑定短名临时 socket（短于 `daemon.sock` 防触及 macOS 104B `SUN_LEN`）、收紧 0600 权限后再原子 rename 发布。
        let tmp_sock = config_dir.join(format!(
            ".d.s.{}",
            rc_ctl_core::ipc::generate_hex_token_32()
                .get(..4)
                .unwrap_or("0000")
        ));
        let _ = std::fs::remove_file(&tmp_sock);
        let listener = UnixListener::bind(&tmp_sock).map_err(|e| {
            CtlError::new(
                CtlErrorCode::IoError,
                format!("绑定临时 Unix Socket 失败 ({}): {e}", tmp_sock.display()),
            )
        })?;
        if let Err(e) = std::fs::set_permissions(&tmp_sock, std::fs::Permissions::from_mode(0o600))
        {
            drop(listener);
            let _ = std::fs::remove_file(&tmp_sock);
            return Err(CtlError::new(
                CtlErrorCode::IoError,
                format!("设置 Unix Socket 0600 权限失败: {e}"),
            ));
        }
        if let Err(e) = std::fs::rename(&tmp_sock, &sock_path) {
            drop(listener);
            let _ = std::fs::remove_file(&tmp_sock);
            return Err(CtlError::new(
                CtlErrorCode::IoError,
                format!("原子发布 Unix Socket 失败: {e}"),
            ));
        }
        let bound_id = std::fs::symlink_metadata(&sock_path)
            .ok()
            .map(|m| (m.dev(), m.ino()));
        listener
            .set_nonblocking(true)
            .map_err(|e| CtlError::new(CtlErrorCode::IoError, format!("设置非阻塞失败: {e}")))?;

        let (_wake_tx, wake_rx) = UnixStream::pair().map_err(|e| {
            CtlError::new(
                CtlErrorCode::IoError,
                format!("创建 poll 唤醒管道失败: {e}"),
            )
        })?;
        let _ = wake_rx.set_nonblocking(true);

        let active_conns = Arc::new(AtomicUsize::new(0));
        let inflight = Arc::new((Mutex::new(0usize), Condvar::new()));

        while !stop.load(Ordering::Acquire) {
            // 使用内核 `poll(2)` 阻塞等待（200ms 周期复查 stop），消除忙等空转。
            match rc_platform_macos::poll_two_fds_readable(listener.as_fd(), wake_rx.as_fd(), 200) {
                Ok(rc_platform_macos::PollAcceptEvent::Ready) => loop {
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    match listener.accept() {
                        Ok((stream, _)) => {
                            if !verify_same_uid_peer(&stream) {
                                drop(stream);
                                continue;
                            }
                            if active_conns.fetch_add(1, Ordering::AcqRel) >= MAX_IPC_CONNS {
                                active_conns.fetch_sub(1, Ordering::AcqRel);
                                drop(stream);
                                continue;
                            }
                            {
                                let mut n = inflight.0.lock().unwrap_or_else(|e| e.into_inner());
                                *n += 1;
                            }
                            let h = Arc::clone(&handler);
                            let active_bg = Arc::clone(&active_conns);
                            let inflight_bg = Arc::clone(&inflight);
                            let spawned = std::thread::Builder::new()
                                .name("rcctl-uds-conn".to_string())
                                .spawn(move || {
                                    struct Guard(Arc<AtomicUsize>, Arc<(Mutex<usize>, Condvar)>);
                                    impl Drop for Guard {
                                        fn drop(&mut self) {
                                            self.0.fetch_sub(1, Ordering::AcqRel);
                                            let mut n =
                                                self.1 .0.lock().unwrap_or_else(|e| e.into_inner());
                                            *n = n.saturating_sub(1);
                                            self.1 .1.notify_all();
                                        }
                                    }
                                    let _guard = Guard(active_bg, inflight_bg);
                                    let _ = stream.set_nonblocking(false);
                                    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
                                    let _ = stream.set_write_timeout(Some(Duration::from_secs(65)));
                                    let Ok(mut writer) = stream.try_clone() else {
                                        return;
                                    };
                                    let mut reader = BufReader::new(stream);
                                    if let Ok(Some(req_line)) =
                                        read_bounded_line(&mut reader, MAX_IPC_LINE_BYTES)
                                    {
                                        let resp = h(req_line);
                                        let _ = writer.write_all(format!("{resp}\n").as_bytes());
                                        let _ = writer.flush();
                                    }
                                });
                            if spawned.is_err() {
                                active_conns.fetch_sub(1, Ordering::AcqRel);
                                let mut n = inflight.0.lock().unwrap_or_else(|e| e.into_inner());
                                *n = n.saturating_sub(1);
                                inflight.1.notify_all();
                            }
                        }
                        Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                        Err(e)
                            if matches!(
                                e.kind(),
                                ErrorKind::Interrupted | ErrorKind::ConnectionAborted
                            ) =>
                        {
                            continue;
                        }
                        Err(_) => {
                            std::thread::sleep(Duration::from_millis(50));
                            break;
                        }
                    }
                },
                Ok(rc_platform_macos::PollAcceptEvent::Timeout)
                | Ok(rc_platform_macos::PollAcceptEvent::Woken) => {}
                Err(_) => {
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        }

        // 仅当磁盘路径仍指向本进程绑定的 (dev, ino) 时才清理，绝不误删新实例 socket。
        if let Some(expected_id) = bound_id {
            if let Ok(cur) = std::fs::symlink_metadata(&sock_path) {
                if (cur.dev(), cur.ino()) == expected_id {
                    let _ = std::fs::remove_file(&sock_path);
                }
            }
        }

        // 等待在途请求（含 Stop 响应）刷盘退出，上限 2 秒。
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut n = inflight.0.lock().unwrap_or_else(|e| e.into_inner());
        while *n > 0 {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            let (next, _) = inflight
                .1
                .wait_timeout(n, rem)
                .unwrap_or_else(|e| e.into_inner());
            n = next;
        }
        Ok(())
    }
}

#[cfg(not(unix))]
impl LocalIpcTransport for MacosUdsIpc {
    fn round_trip(
        &self,
        _config_dir: &Path,
        _line: &str,
        _timeout: Duration,
    ) -> Result<String, CtlError> {
        Err(CtlError::new(
            CtlErrorCode::Unsupported,
            "MacosUdsIpc 仅支持 Unix 平台",
        ))
    }

    fn serve_loop(
        &self,
        _config_dir: &Path,
        _stop: Arc<AtomicBool>,
        _handler: Arc<dyn Fn(String) -> String + Send + Sync>,
    ) -> Result<(), CtlError> {
        Err(CtlError::new(
            CtlErrorCode::Unsupported,
            "MacosUdsIpc 仅支持 Unix 平台",
        ))
    }
}
