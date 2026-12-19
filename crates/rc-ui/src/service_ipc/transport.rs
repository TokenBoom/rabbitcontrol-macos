//! Unix Domain Socket IPC 服务端与客户端传输实现（macOS 采用 `poll(2)` + 唤醒管道事件驱动，零 `unsafe`）。

use std::path::{Path, PathBuf};
use std::time::Duration;

use super::{ServiceRequest, ServiceResponse};

#[cfg(unix)]
mod imp {
    use super::super::{
        encode_hex_lower, read_ipc_secret, verify_secret, IpcEnvelope, MAX_IPC_LINE_BYTES,
    };
    use super::*;
    use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
    use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::thread::{self, JoinHandle};
    use std::time::Instant;

    const MAX_INFLIGHT_IPC: usize = 16;
    const EXCLUSIVE_BIND_RETRY_WINDOW: Duration = Duration::from_millis(500);
    const EXCLUSIVE_BIND_RETRY_INTERVAL: Duration = Duration::from_millis(100);
    #[cfg(target_os = "macos")]
    const IPC_ACCEPT_POLL_TIMEOUT_MS: i32 = 5_000;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum SocketProbeState {
        AbsentOrStale,
        Live,
        AccessError,
    }

    fn probe_socket_state(socket_path: &Path) -> Result<SocketProbeState, String> {
        let meta = match std::fs::symlink_metadata(socket_path) {
            Ok(m) => m,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                return Ok(SocketProbeState::AbsentOrStale)
            }
            Err(e) => {
                return Err(format!(
                    "检查既有 Unix Socket 失败 {}: {e}",
                    socket_path.display()
                ));
            }
        };
        if meta.file_type().is_dir() {
            return Err(format!(
                "socket 路径被目录占用，拒绝绑定: {}",
                socket_path.display()
            ));
        }
        // 不跟随符号链接探测，避免指向外部 socket；后续原子 rename 将直接覆盖链接本身。
        if !meta.file_type().is_socket() {
            return Ok(SocketProbeState::AbsentOrStale);
        }
        match UnixStream::connect(socket_path) {
            Ok(stream) => {
                drop(stream);
                Ok(SocketProbeState::Live)
            }
            Err(e) if matches!(e.kind(), ErrorKind::ConnectionRefused | ErrorKind::NotFound) => {
                Ok(SocketProbeState::AbsentOrStale)
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                Ok(SocketProbeState::Live)
            }
            Err(_) => Ok(SocketProbeState::AccessError),
        }
    }

    /// 探测指定 Unix Domain Socket 路径当前是否存在存活监听者（不跟随符号链接）。
    pub fn is_unix_socket_listening(socket_path: &Path) -> bool {
        matches!(probe_socket_state(socket_path), Ok(SocketProbeState::Live))
    }

    struct InflightGuard(Arc<AtomicUsize>);
    impl Drop for InflightGuard {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::AcqRel);
        }
    }

    struct AcceptLoopContext<F> {
        stop_bg: Arc<AtomicBool>,
        inflight_bg: Arc<AtomicUsize>,
        secret: Arc<String>,
        is_shared_system: bool,
        cached_owner_uid: Option<u32>,
        handler: Arc<F>,
    }

    fn dispatch_accepted_stream<F>(mut stream: UnixStream, ctx: &AcceptLoopContext<F>)
    where
        F: Fn(ServiceRequest) -> ServiceResponse + Send + Sync + 'static,
    {
        let reserved = {
            let mut cur = ctx.inflight_bg.load(Ordering::Acquire);
            loop {
                if cur >= MAX_INFLIGHT_IPC {
                    break false;
                }
                match ctx.inflight_bg.compare_exchange_weak(
                    cur,
                    cur + 1,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => break true,
                    Err(observed) => cur = observed,
                }
            }
        };
        if !reserved {
            if let Ok(mut busy) = serde_json::to_vec(&ServiceResponse::Error {
                message: "本地服务并发请求过多，请稍后重试".to_string(),
            }) {
                busy.push(b'\n');
                let _ = stream.write_all(&busy);
            }
            return;
        }
        let guard = InflightGuard(Arc::clone(&ctx.inflight_bg));
        let sec = Arc::clone(&ctx.secret);
        let h = Arc::clone(&ctx.handler);
        let is_shared_system = ctx.is_shared_system;
        let cached_owner_uid = ctx.cached_owner_uid;
        if let Err(_e) = thread::Builder::new()
            .name("rc-ipc-worker".to_string())
            .spawn(move || {
                let _guard = guard;
                handle_client_stream(
                    stream,
                    sec.as_str(),
                    is_shared_system,
                    cached_owner_uid,
                    h.as_ref(),
                );
            })
        {
            // 线程创建失败时 guard 随闭包丢弃自动归还计数。
        }
    }

    #[cfg(target_os = "macos")]
    fn run_accept_loop<F>(
        listener: UnixListener,
        mut wake_rx: UnixStream,
        ctx: AcceptLoopContext<F>,
    ) where
        F: Fn(ServiceRequest) -> ServiceResponse + Send + Sync + 'static,
    {
        use std::os::unix::io::AsFd;

        while !ctx.stop_bg.load(Ordering::Acquire) {
            match rc_platform_macos::poll_two_fds_readable(
                listener.as_fd(),
                wake_rx.as_fd(),
                IPC_ACCEPT_POLL_TIMEOUT_MS,
            ) {
                Ok(rc_platform_macos::PollAcceptEvent::Woken) => {
                    if ctx.stop_bg.load(Ordering::Acquire) {
                        break;
                    }
                    // 排空唤醒管道避免虚假字节触发忙等；若对端意外关闭则短退避防空转。
                    let mut drain = [0u8; 64];
                    let mut saw_eof = false;
                    loop {
                        match wake_rx.read(&mut drain) {
                            Ok(0) => {
                                saw_eof = true;
                                break;
                            }
                            Ok(_) => continue,
                            Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                            Err(_) => {
                                saw_eof = true;
                                break;
                            }
                        }
                    }
                    if saw_eof && !ctx.stop_bg.load(Ordering::Acquire) {
                        thread::sleep(Duration::from_millis(50));
                    }
                }
                Ok(rc_platform_macos::PollAcceptEvent::Ready) => {
                    while !ctx.stop_bg.load(Ordering::Acquire) {
                        match listener.accept() {
                            Ok((stream, _addr)) => dispatch_accepted_stream(stream, &ctx),
                            Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                            Err(_) => {
                                thread::sleep(Duration::from_millis(50));
                                break;
                            }
                        }
                    }
                }
                Ok(rc_platform_macos::PollAcceptEvent::Timeout) => {}
                Err(_) => {
                    thread::sleep(Duration::from_millis(50));
                }
            }
        }
    }

    #[cfg(not(target_os = "macos"))]
    fn run_accept_loop<F>(listener: UnixListener, _wake_rx: UnixStream, ctx: AcceptLoopContext<F>)
    where
        F: Fn(ServiceRequest) -> ServiceResponse + Send + Sync + 'static,
    {
        while !ctx.stop_bg.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((stream, _addr)) => dispatch_accepted_stream(stream, &ctx),
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(4));
                }
                Err(_) => {
                    thread::sleep(Duration::from_millis(50));
                }
            }
        }
    }

    /// 本地 Unix Domain Socket IPC 服务端。
    pub struct IpcServer {
        socket_path: PathBuf,
        sock_id: Option<(u64, u64)>,
        stop: Arc<AtomicBool>,
        wake_tx: Option<UnixStream>,
        inflight: Arc<AtomicUsize>,
        join: Option<JoinHandle<()>>,
    }

    impl IpcServer {
        /// 在 `socket_path` 启动事件驱动 IPC 服务端（原子绑定 `0600` Socket + 对端 UID 内核级校验）。
        pub fn bind<F>(socket_path: PathBuf, secret: String, handler: F) -> Result<Self, String>
        where
            F: Fn(ServiceRequest) -> ServiceResponse + Send + Sync + 'static,
        {
            Self::bind_internal(socket_path, secret, handler, false)
        }

        /// 以非抢占模式绑定 IPC 服务端：若目标路径当前已有存活监听者（经短重试窗口仍在线），
        /// 拒绝覆盖并返回错误，防止误启动或重复进程顶掉运行中的系统守护进程。
        pub fn bind_exclusive<F>(
            socket_path: PathBuf,
            secret: String,
            handler: F,
        ) -> Result<Self, String>
        where
            F: Fn(ServiceRequest) -> ServiceResponse + Send + Sync + 'static,
        {
            Self::bind_internal(socket_path, secret, handler, true)
        }

        fn bind_internal<F>(
            socket_path: PathBuf,
            secret: String,
            handler: F,
            reject_live_peer: bool,
        ) -> Result<Self, String>
        where
            F: Fn(ServiceRequest) -> ServiceResponse + Send + Sync + 'static,
        {
            use rand::rngs::OsRng;
            use rand::RngCore;

            if let Some(parent) = socket_path.parent() {
                if !parent.as_os_str().is_empty() {
                    crate::service_manager::permissions::ensure_private_dir(parent)
                        .map_err(|e| format!("创建 socket 目录失败 {}: {e}", parent.display()))?;
                }
            }
            if let Ok(meta) = std::fs::symlink_metadata(&socket_path) {
                if meta.file_type().is_dir() {
                    return Err(format!(
                        "socket 路径被目录占用，拒绝绑定: {}",
                        socket_path.display()
                    ));
                }
            }

            if reject_live_peer {
                let deadline = Instant::now() + EXCLUSIVE_BIND_RETRY_WINDOW;
                loop {
                    match probe_socket_state(&socket_path)? {
                        SocketProbeState::AbsentOrStale => break,
                        SocketProbeState::Live => {
                            if Instant::now() >= deadline {
                                return Err(format!(
                                    "已有活跃的本地服务正在监听 {}，拒绝覆盖",
                                    socket_path.display()
                                ));
                            }
                            thread::sleep(EXCLUSIVE_BIND_RETRY_INTERVAL);
                        }
                        SocketProbeState::AccessError => {
                            return Err(format!(
                                "无法探测既有 Unix Socket {} 的存活状态，已拒绝覆盖",
                                socket_path.display()
                            ));
                        }
                    }
                }
            }

            let (wake_rx, wake_tx) =
                UnixStream::pair().map_err(|e| format!("创建 IPC 唤醒管道失败: {e}"))?;
            wake_rx
                .set_nonblocking(true)
                .map_err(|e| format!("设置 IPC 唤醒读端非阻塞失败: {e}"))?;
            wake_tx
                .set_nonblocking(true)
                .map_err(|e| format!("设置 IPC 唤醒写端非阻塞失败: {e}"))?;

            let sock_mode = crate::service_manager::permissions::PRIVATE_FILE_MODE;
            let mut rand_suffix = [0u8; 4];
            OsRng.fill_bytes(&mut rand_suffix);
            let file_name = socket_path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("ipc.sock");
            let tmp_name = format!(
                ".{file_name}.tmp.{}.{}",
                std::process::id(),
                encode_hex_lower(&rand_suffix)
            );
            let tmp_sock = socket_path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .map(|p| p.join(&tmp_name))
                .unwrap_or_else(|| PathBuf::from(&tmp_name));

            // macOS sockaddr_un.sun_path 上限 104 字节：路径允许时先在同目录以随机临时名 bind + 0600 + lchown，
            // 再原子 rename 上线，彻底消除 umask 暴露窗口与先删后绑断连间隙。
            let listener = if tmp_sock.as_os_str().len() <= 100 {
                let listener = UnixListener::bind(&tmp_sock).map_err(|e| {
                    format!("绑定临时 Unix Socket 失败 {}: {e}", tmp_sock.display())
                })?;
                let _ =
                    std::fs::set_permissions(&tmp_sock, std::fs::Permissions::from_mode(sock_mode));
                crate::service_manager::permissions::sync_shared_system_ownership(&tmp_sock);
                if let Err(e) = std::fs::rename(&tmp_sock, &socket_path) {
                    let _ = std::fs::remove_file(&tmp_sock);
                    return Err(format!(
                        "原子发布 Unix Socket 失败 {}: {e}",
                        socket_path.display()
                    ));
                }
                listener
            } else {
                if std::fs::symlink_metadata(&socket_path).is_ok() {
                    let _ = std::fs::remove_file(&socket_path);
                }
                let listener = UnixListener::bind(&socket_path)
                    .map_err(|e| format!("绑定 Unix Socket 失败 {}: {e}", socket_path.display()))?;
                let _ = std::fs::set_permissions(
                    &socket_path,
                    std::fs::Permissions::from_mode(sock_mode),
                );
                crate::service_manager::permissions::sync_shared_system_ownership(&socket_path);
                listener
            };

            let sock_id = std::fs::symlink_metadata(&socket_path)
                .ok()
                .map(|m| (m.dev(), m.ino()));
            listener
                .set_nonblocking(true)
                .map_err(|e| format!("设置 Unix Socket 非阻塞失败: {e}"))?;

            let is_shared_system = crate::config_paths::is_shared_system_path(&socket_path);
            let cached_owner_uid = if is_shared_system {
                crate::service_manager::permissions::resolve_service_owner_uid()
            } else {
                None
            };
            let stop = Arc::new(AtomicBool::new(false));
            let stop_bg = Arc::clone(&stop);
            let handler = Arc::new(handler);
            let secret = Arc::new(secret);
            let inflight = Arc::new(AtomicUsize::new(0));
            let inflight_bg = Arc::clone(&inflight);
            let sock_clone = socket_path.clone();

            let join = thread::Builder::new()
                .name(format!(
                    "rc-ipc-{}",
                    sock_clone
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("srv")
                ))
                .spawn(move || {
                    run_accept_loop(
                        listener,
                        wake_rx,
                        AcceptLoopContext {
                            stop_bg,
                            inflight_bg,
                            secret,
                            is_shared_system,
                            cached_owner_uid,
                            handler,
                        },
                    );
                })
                .map_err(|e| format!("启动 IPC 服务线程失败: {e}"))?;

            Ok(Self {
                socket_path,
                sock_id,
                stop,
                wake_tx: Some(wake_tx),
                inflight,
                join: Some(join),
            })
        }

        /// 检查磁盘上 `socket_path` 当前的 `(dev, ino)` 是否仍与本实例绑定时一致。
        pub fn is_socket_inode_intact(&self) -> bool {
            let Some(expected_id) = self.sock_id else {
                return false;
            };
            std::fs::symlink_metadata(&self.socket_path)
                .ok()
                .map(|m| (m.dev(), m.ino()))
                == Some(expected_id)
        }

        /// 主动停止监听线程、短暂等待在途响应写回并清理 socket 文件（仅当 inode 仍属于本实例时才删除）。
        pub fn stop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(mut tx) = self.wake_tx.take() {
                let _ = tx.write_all(&[1u8]);
                drop(tx);
            }
            if let Some(handle) = self.join.take() {
                let _ = handle.join();
            }
            if let Some(expected_id) = self.sock_id {
                let matches = std::fs::symlink_metadata(&self.socket_path)
                    .ok()
                    .map(|m| (m.dev(), m.ino()))
                    == Some(expected_id);
                if matches {
                    let _ = std::fs::remove_file(&self.socket_path);
                }
            }
            let deadline = Instant::now() + Duration::from_millis(150);
            while self.inflight.load(Ordering::Acquire) > 0 && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
        }
    }

    impl Drop for IpcServer {
        fn drop(&mut self) {
            self.stop();
        }
    }

    fn verify_peer_credentials(
        stream: &UnixStream,
        is_shared_system: bool,
        cached_owner_uid: Option<u32>,
    ) -> Result<(), String> {
        #[cfg(target_os = "macos")]
        {
            let peer_uid = rc_platform_macos::unix_stream_peer_uid(stream)
                .map_err(|e| format!("无法校验 IPC 对端身份: {e}"))?;
            let my_uid = rc_platform_macos::current_effective_uid()
                .ok_or_else(|| "无法获取当前进程有效 UID".to_string())?;
            let owner_uid = if is_shared_system {
                cached_owner_uid
                    .or_else(crate::service_manager::permissions::resolve_service_owner_uid)
            } else {
                None
            };
            if super::super::is_peer_uid_authorized(peer_uid, my_uid, is_shared_system, owner_uid) {
                Ok(())
            } else {
                Err("IPC 对端身份未授权".to_string())
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (stream, is_shared_system, cached_owner_uid);
            Ok(())
        }
    }

    fn handle_client_stream<F>(
        mut stream: UnixStream,
        expected_secret: &str,
        is_shared_system: bool,
        cached_owner_uid: Option<u32>,
        handler: &F,
    ) where
        F: Fn(ServiceRequest) -> ServiceResponse,
    {
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(15)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(15)));

        if let Err(message) = verify_peer_credentials(&stream, is_shared_system, cached_owner_uid) {
            if let Ok(mut bytes) = serde_json::to_vec(&ServiceResponse::Error { message }) {
                bytes.push(b'\n');
                let _ = stream.write_all(&bytes);
                let _ = stream.flush();
            }
            return;
        }

        let Ok(cloned) = stream.try_clone() else {
            return;
        };
        let mut reader = BufReader::new(cloned.take((MAX_IPC_LINE_BYTES + 1) as u64));
        let mut line = String::new();
        let response = match reader.read_line(&mut line) {
            Ok(0) => return,
            Ok(n) if n > MAX_IPC_LINE_BYTES => ServiceResponse::Error {
                message: "IPC 请求体过大".to_string(),
            },
            Ok(_) => match serde_json::from_str::<IpcEnvelope>(line.trim_end()) {
                Ok(env) => {
                    if !verify_secret(expected_secret, &env.secret) {
                        ServiceResponse::Error {
                            message: "IPC 鉴权失败".to_string(),
                        }
                    } else {
                        handler(env.req)
                    }
                }
                Err(e) => ServiceResponse::Error {
                    message: format!("IPC 请求解析失败: {e}"),
                },
            },
            Err(e) => ServiceResponse::Error {
                message: format!("IPC 读取失败: {e}"),
            },
        };

        if let Ok(mut bytes) = serde_json::to_vec(&response) {
            bytes.push(b'\n');
            let _ = stream.write_all(&bytes);
            let _ = stream.flush();
        }
    }

    /// 本地 Unix Domain Socket IPC 客户端。
    pub struct IpcClient;

    impl IpcClient {
        /// 向指定 Unix Socket 发送单次 IPC 请求并等待响应。
        pub fn call(
            socket_path: &Path,
            secret_path: &Path,
            req: ServiceRequest,
            timeout: Duration,
        ) -> Result<ServiceResponse, String> {
            let secret = read_ipc_secret(secret_path)?;
            Self::call_with_secret(socket_path, &secret, req, timeout)
        }

        /// 向指定 Unix Socket 发送单次 IPC 请求并在当前线程以可中断切片等待响应（零额外线程，取消时立即关闭 Socket）。
        pub fn call_cancellable(
            socket_path: &Path,
            secret_path: &Path,
            req: ServiceRequest,
            timeout: Duration,
            cancel: &AtomicBool,
        ) -> Result<ServiceResponse, String> {
            if cancel.load(Ordering::Acquire) {
                return Err("操作已取消".to_string());
            }
            let secret = read_ipc_secret(secret_path)?;
            Self::call_with_secret_cancellable(socket_path, &secret, req, timeout, cancel)
        }

        /// 使用内存中的共享密钥向指定 Unix Socket 发送单次可中断 IPC 请求（零额外线程）。
        pub fn call_with_secret_cancellable(
            socket_path: &Path,
            secret: &str,
            req: ServiceRequest,
            timeout: Duration,
            cancel: &AtomicBool,
        ) -> Result<ServiceResponse, String> {
            if cancel.load(Ordering::Acquire) {
                return Err("操作已取消".to_string());
            }
            let deadline = Instant::now() + timeout;
            let mut stream = UnixStream::connect(socket_path)
                .map_err(|e| format!("连接本地服务失败 {}: {e}", socket_path.display()))?;
            let write_timeout = timeout
                .min(Duration::from_secs(2))
                .max(Duration::from_millis(50));
            let _ = stream.set_write_timeout(Some(write_timeout));

            if cancel.load(Ordering::Acquire) {
                return Err("操作已取消".to_string());
            }
            let envelope = IpcEnvelope {
                secret: secret.to_string(),
                req,
            };
            let mut payload =
                serde_json::to_vec(&envelope).map_err(|e| format!("序列化 IPC 请求失败: {e}"))?;
            payload.push(b'\n');
            stream.write_all(&payload).map_err(|e| {
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) {
                    format!("发送 IPC 请求超时: {e}")
                } else {
                    format!("发送 IPC 请求失败: {e}")
                }
            })?;
            stream.flush().map_err(|e| {
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) {
                    format!("刷新 IPC 请求超时: {e}")
                } else {
                    format!("刷新 IPC 请求失败: {e}")
                }
            })?;

            let slice = Duration::from_millis(25);
            let _ = stream.set_read_timeout(Some(slice));
            let mut resp_buf: Vec<u8> = Vec::with_capacity(512);
            let mut chunk = [0u8; 4096];
            loop {
                if cancel.load(Ordering::Acquire) {
                    return Err("操作已取消".to_string());
                }
                let rem = deadline.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    return Err("读取 IPC 响应超时".to_string());
                }
                if rem < slice {
                    let _ = stream.set_read_timeout(Some(rem));
                }
                match stream.read(&mut chunk) {
                    Ok(0) => {
                        if resp_buf.is_empty() {
                            return Err("本地服务提前关闭连接".to_string());
                        }
                        break;
                    }
                    Ok(n) => {
                        if resp_buf.len().saturating_add(n) > MAX_IPC_LINE_BYTES + 1 {
                            return Err("本地服务响应体积超限".to_string());
                        }
                        resp_buf.extend_from_slice(&chunk[..n]);
                        if resp_buf.contains(&b'\n') {
                            break;
                        }
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                        ) =>
                    {
                        continue;
                    }
                    Err(e) => {
                        return Err(format!("读取 IPC 响应失败: {e}"));
                    }
                }
            }
            let line_end = resp_buf
                .iter()
                .position(|&b| b == b'\n')
                .unwrap_or(resp_buf.len());
            if line_end > MAX_IPC_LINE_BYTES {
                return Err("本地服务响应体积超限".to_string());
            }
            let line = std::str::from_utf8(&resp_buf[..line_end])
                .map_err(|e| format!("IPC 响应 UTF-8 解码失败: {e}"))?;
            serde_json::from_str::<ServiceResponse>(line.trim_end())
                .map_err(|e| format!("解析 IPC 响应失败: {e}"))
        }

        /// 使用内存中的共享密钥向指定 Unix Socket 发送单次 IPC 请求。
        pub fn call_with_secret(
            socket_path: &Path,
            secret: &str,
            req: ServiceRequest,
            timeout: Duration,
        ) -> Result<ServiceResponse, String> {
            let mut stream = UnixStream::connect(socket_path)
                .map_err(|e| format!("连接本地服务失败 {}: {e}", socket_path.display()))?;
            let _ = stream.set_read_timeout(Some(timeout));
            let _ = stream.set_write_timeout(Some(timeout));

            let envelope = IpcEnvelope {
                secret: secret.to_string(),
                req,
            };
            let mut payload =
                serde_json::to_vec(&envelope).map_err(|e| format!("序列化 IPC 请求失败: {e}"))?;
            payload.push(b'\n');
            stream.write_all(&payload).map_err(|e| {
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) {
                    format!("发送 IPC 请求超时: {e}")
                } else {
                    format!("发送 IPC 请求失败: {e}")
                }
            })?;
            stream.flush().map_err(|e| {
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) {
                    format!("刷新 IPC 请求超时: {e}")
                } else {
                    format!("刷新 IPC 请求失败: {e}")
                }
            })?;

            let mut reader = BufReader::new(stream.take((MAX_IPC_LINE_BYTES + 1) as u64));
            let mut line = String::new();
            let n = reader.read_line(&mut line).map_err(|e| {
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) {
                    format!("读取 IPC 响应超时: {e}")
                } else {
                    format!("读取 IPC 响应失败: {e}")
                }
            })?;
            if n == 0 {
                return Err("本地服务提前关闭连接".to_string());
            }
            if n > MAX_IPC_LINE_BYTES {
                return Err("本地服务响应体积超限".to_string());
            }
            serde_json::from_str::<ServiceResponse>(line.trim_end())
                .map_err(|e| format!("解析 IPC 响应失败: {e}"))
        }
    }
}

#[cfg(not(unix))]
mod imp {
    use super::*;

    /// 探测指定 Unix Domain Socket 路径当前是否存在存活监听者（非 Unix 平台恒返回 `false`）。
    pub fn is_unix_socket_listening(_socket_path: &Path) -> bool {
        false
    }

    /// 非 Unix 平台 IPC 服务端占位桩。
    pub struct IpcServer;

    impl IpcServer {
        /// 非 Unix 平台暂不支持 Unix Domain Socket IPC。
        pub fn bind<F>(_socket_path: PathBuf, _secret: String, _handler: F) -> Result<Self, String>
        where
            F: Fn(ServiceRequest) -> ServiceResponse + Send + Sync + 'static,
        {
            Err("当前平台暂不支持本地后台服务 Unix Socket IPC".to_string())
        }

        /// 非 Unix 平台暂不支持 Unix Domain Socket IPC。
        pub fn bind_exclusive<F>(
            _socket_path: PathBuf,
            _secret: String,
            _handler: F,
        ) -> Result<Self, String>
        where
            F: Fn(ServiceRequest) -> ServiceResponse + Send + Sync + 'static,
        {
            Err("当前平台暂不支持本地后台服务 Unix Socket IPC".to_string())
        }

        /// 非 Unix 平台占位 inode 校验。
        pub fn is_socket_inode_intact(&self) -> bool {
            true
        }

        /// 占位停止方法。
        pub fn stop(&mut self) {}
    }

    /// 非 Unix 平台 IPC 客户端占位桩。
    pub struct IpcClient;

    impl IpcClient {
        /// 非 Unix 平台返回平台不支持错误。
        pub fn call(
            _socket_path: &Path,
            _secret_path: &Path,
            _req: ServiceRequest,
            _timeout: Duration,
        ) -> Result<ServiceResponse, String> {
            Err("当前平台暂不支持本地后台服务 Unix Socket IPC".to_string())
        }

        /// 非 Unix 平台返回平台不支持错误。
        pub fn call_cancellable(
            _socket_path: &Path,
            _secret_path: &Path,
            _req: ServiceRequest,
            _timeout: Duration,
            _cancel: &std::sync::atomic::AtomicBool,
        ) -> Result<ServiceResponse, String> {
            Err("当前平台暂不支持本地后台服务 Unix Socket IPC".to_string())
        }

        /// 非 Unix 平台返回平台不支持错误。
        pub fn call_with_secret_cancellable(
            _socket_path: &Path,
            _secret: &str,
            _req: ServiceRequest,
            _timeout: Duration,
            _cancel: &std::sync::atomic::AtomicBool,
        ) -> Result<ServiceResponse, String> {
            Err("当前平台暂不支持本地后台服务 Unix Socket IPC".to_string())
        }

        /// 非 Unix 平台返回平台不支持错误。
        pub fn call_with_secret(
            _socket_path: &Path,
            _secret: &str,
            _req: ServiceRequest,
            _timeout: Duration,
        ) -> Result<ServiceResponse, String> {
            Err("当前平台暂不支持本地后台服务 Unix Socket IPC".to_string())
        }
    }
}

pub use imp::{is_unix_socket_listening, IpcClient, IpcServer};
