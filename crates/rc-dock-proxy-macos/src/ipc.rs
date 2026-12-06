//! 5 字节定长头 UDS 双向 IPC 服务端与客户端（零主线程视频快路径 + `FD_CLOEXEC` + 安全门禁）。
//!
//! 关键安全与性能设计（红队 M-P0-1 / M-P0-3，参考 OpenUU `DockProxyIPC.swift`）：
//! - Socket 路径：`$TMPDIR/rc-dock-<parent_pid>.sock`，UTF-8 `>= 100B` 降级 `/tmp/rc-dock-<uid>-<parent_pid>.sock`；
//! - 全部监听、接受与连接套接字强制 `FD_CLOEXEC`、`0600` 权限、`SO_NOSIGPIPE = 1`、`2 MiB` 收发缓冲；
//! - 子进程握手第一帧强制校验 `ipc_protocol_version` 与 `parent_exe_sha256`，不匹配即立刻拒连；
//! - [`DockProxyIpcServer`] 持有原子 `client_locked` 与 `watch_only`，收到交互/写控制帧前原子拦截丢弃；
//! - [`DockProxyIpcServer::forward_video_packet_fast`] 仅持短锁将编码帧推入子进程独立写线程，零主线程跳转。

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rc_session::WindowEncodedFrame;

pub use crate::ipc_client::{
    ClientTxQueue, DockProxyIpcClient, IpcClientCallbacks, HIGH_PRIORITY_QUEUE_CAP,
};
pub use crate::ipc_proto::{
    codec_from_wire, codec_to_wire, decode_control_payload, decode_video_payload,
    encode_control_frame, encode_frame, encode_video_frame, encode_video_frame_parts,
    EncodedVideoPacket, ParentToProxyControl, ParentToProxyWindowSpec, PendingBuffer,
    ProxyInputPayload, ProxySecurityState, ProxyToParentControl, CONTROL_FRAME_KIND,
    IPC_FRAME_HEADER_LEN, IPC_PROTOCOL_VERSION, MAX_CHILD_READ_BYTES, MAX_PARENT_READ_BYTES,
    PENDING_CONTROL_CAP, PENDING_VIDEO_FRAMES_PER_WINDOW, SOCKET_BUF_BYTES, VIDEO_FLAG_KEYFRAME,
    VIDEO_FRAME_KIND, VIDEO_HEADER_LEN, WIRE_CODEC_AV1, WIRE_CODEC_H264, WIRE_CODEC_HEVC,
};
use crate::ipc_queue::ChildChannel;
pub use crate::ipc_queue::{
    ChannelQueue, VideoEnqueueOutcome, VideoForwardOutcome, CHILD_CONTROL_QUEUE_CAP,
};
use crate::ipc_security::remove_file_no_follow;
pub use crate::ipc_security::{
    constant_time_eq, ensure_private_socket_dir, generate_auth_token, resolve_socket_path,
    resolve_socket_path_in, sweep_default_temp_artifacts, sweep_stale_socket_files,
    sweep_stale_temp_artifacts, verify_peer_credentials, RC_DOCK_PROXY_AUTH_TOKEN_ENV,
};

/// 单条子进程每个窗口最多排队的压缩视频帧上限（与 `PENDING_VIDEO_FRAMES_PER_WINDOW` 对齐，避免冷启动截断 GOP；
/// 满载时绝不阻塞或静默丢单帧 P 帧，而是整链清空并置位 `broken_windows` 触发立即补发 IDR）。
pub const CHILD_VIDEO_QUEUE_PER_WINDOW_CAP: usize = 64;

/// 握手前读超时（防恶意/僵死连接在完成 `Hello` 前永久泄漏 `rc-dock-ipc-rx` 读线程）。
pub const PRE_HELLO_READ_TIMEOUT: Duration = Duration::from_secs(2);

/// 父进程 `spawn` 与子进程快速 `Hello` 之间等待 `confirm_expected_child_pid` 的有界上限。
const EXPECTED_PID_BIND_WAIT: Duration = Duration::from_millis(500);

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

/// 子进程完成 `Hello` 握手后的连接回调类型。
pub type ChildConnectedCb = Arc<dyn Fn(&str, u32) + Send + Sync>;

/// 子进程断开连接后的回调类型。
pub type ChildDisconnectedCb = Arc<dyn Fn(&str, u64) + Send + Sync>;

/// 服务端收到合法控制消息后的回调类型。
pub type ServerControlMsgCb = Arc<dyn Fn(&str, ProxyToParentControl) + Send + Sync>;

/// 视频队列溢出导致某窗口参考链新断裂时的回调类型：`(window_id, stream_id)`。
pub type VideoChainBrokenCb = Arc<dyn Fn(u32, u8) + Send + Sync>;

/// 服务端收到子进程事件时的回调集合。
#[derive(Default)]
pub struct IpcServerCallbacks {
    /// 子进程通过 `Hello` 握手校验并完成冷启动队列冲刷后回调 `(app_key, pid)`。
    pub on_child_connected: Option<ChildConnectedCb>,
    /// 子进程断开（EOF/错误）后回调 `(app_key, generation)`。
    pub on_child_disconnected: Option<ChildDisconnectedCb>,
    /// 子进程发来合法且通过安全门禁的控制消息后回调 `(app_key, msg)`。
    pub on_control_message: Option<ServerControlMsgCb>,
    /// 某窗口视频写队列因满载断链需要立即补发 IDR 时回调 `(window_id, stream_id)`。
    pub on_video_chain_broken: Option<VideoChainBrokenCb>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExpectedPidState {
    Spawning,
    Spawned(u32),
}

struct ExpectedChildAuth {
    auth_token: String,
    pid_state: ExpectedPidState,
}

struct ServerShared {
    expected_protocol_version: u32,
    expected_parent_exe_sha256: String,
    client_locked: Arc<AtomicBool>,
    watch_only: Arc<AtomicBool>,
    require_child_auth: AtomicBool,
    stopped: AtomicBool,
    rejected_handshakes: AtomicU64,
    dropped_by_security_gate: AtomicU64,
    callbacks: IpcServerCallbacks,
    state: Mutex<ServerRoutingState>,
    auth_cvar: Condvar,
}

#[derive(Default)]
struct ServerRoutingState {
    channels_by_app: HashMap<String, Arc<ChildChannel>>,
    pending_by_app: HashMap<String, PendingBuffer>,
    /// `window_id -> app_key` 路由表。
    route_by_window: HashMap<u32, String>,
    /// `stream_id -> (app_key, window_id, (width, height))` 视频快路径路由表。
    route_by_stream: HashMap<u8, (String, u32, (u16, u16))>,
    /// `(app_key, generation) -> ExpectedChildAuth` 预登记子进程令牌与预期内核 PID。
    expected_children: HashMap<(String, u64), ExpectedChildAuth>,
}

/// 主进程（`rc-ui`）侧 UDS IPC 服务端。
pub struct DockProxyIpcServer {
    socket_path: PathBuf,
    listen_fd: RawFd,
    shared: Arc<ServerShared>,
    accept_thread: Mutex<Option<JoinHandle<()>>>,
}

impl DockProxyIpcServer {
    /// 在私有 `0700` 目录内启动 UDS 监听服务端（`0600`、`FD_CLOEXEC`、`SO_NOSIGPIPE`、`2 MiB` 缓冲，
    /// 并自动清扫同目录中已退出死 PID 遗留的 `.sock` 文件）。
    pub fn bind(
        socket_path: PathBuf,
        expected_parent_exe_sha256: String,
        client_locked: Arc<AtomicBool>,
        watch_only: Arc<AtomicBool>,
        callbacks: IpcServerCallbacks,
    ) -> io::Result<Self> {
        let Some(parent_dir) = socket_path.parent().filter(|p| !p.as_os_str().is_empty()) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "UDS socket path must have a private parent directory",
            ));
        };
        ensure_private_socket_dir(parent_dir)?;
        let _ = sweep_stale_socket_files(parent_dir);
        remove_file_no_follow(&socket_path);

        let listener = UnixListener::bind(&socket_path)?;
        let listen_fd = listener.as_raw_fd();
        configure_ipc_socket_fd(listen_fd)?;
        std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600))?;

        let shared = Arc::new(ServerShared {
            expected_protocol_version: IPC_PROTOCOL_VERSION,
            expected_parent_exe_sha256,
            client_locked,
            watch_only,
            require_child_auth: AtomicBool::new(true),
            stopped: AtomicBool::new(false),
            rejected_handshakes: AtomicU64::new(0),
            dropped_by_security_gate: AtomicU64::new(0),
            callbacks,
            state: Mutex::new(ServerRoutingState::default()),
            auth_cvar: Condvar::new(),
        });

        let accept_shared = Arc::clone(&shared);
        let handle = thread::Builder::new()
            .name("rc-dock-ipc-accept".to_string())
            .spawn(move || accept_loop(listener, accept_shared))?;

        Ok(Self {
            socket_path,
            listen_fd,
            shared,
            accept_thread: Mutex::new(Some(handle)),
        })
    }

    /// 开关「每子进程 256-bit 令牌 + 预期 PID」严格校验（默认开启；仅用于无子进程模拟单测显式关闭）。
    pub fn set_require_child_auth(&self, require: bool) {
        self.shared
            .require_child_auth
            .store(require, Ordering::Release);
    }

    /// 在 `spawn` 子进程前预登记 `(app_key, generation)` 对应的 256-bit 随机认证令牌。
    pub fn prepare_expected_child(&self, app_key: &str, generation: u64, auth_token: String) {
        let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        st.expected_children.insert(
            (app_key.to_string(), generation),
            ExpectedChildAuth {
                auth_token,
                pid_state: ExpectedPidState::Spawning,
            },
        );
    }

    /// 在 `spawn` 成功后立即绑定该子进程的内核真实 PID 并唤醒等待握手校验的读线程。
    pub fn confirm_expected_child_pid(&self, app_key: &str, generation: u64, expected_pid: u32) {
        {
            let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = st
                .expected_children
                .get_mut(&(app_key.to_string(), generation))
            {
                entry.pid_state = ExpectedPidState::Spawned(expected_pid);
            }
        }
        self.shared.auth_cvar.notify_all();
    }

    /// 一次性登记 `(app_key, generation, auth_token, expected_pid)`（供集成测试与进程内客户端校验使用）。
    pub fn register_expected_child(
        &self,
        app_key: &str,
        generation: u64,
        auth_token: String,
        expected_pid: u32,
    ) {
        {
            let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            st.expected_children.insert(
                (app_key.to_string(), generation),
                ExpectedChildAuth {
                    auth_token,
                    pid_state: ExpectedPidState::Spawned(expected_pid),
                },
            );
        }
        self.shared.auth_cvar.notify_all();
    }

    /// 吊销指定 `(app_key, generation)` 的预期子进程认证登记（用于 spawn 失败或预握手回收）。
    pub fn revoke_expected_child(&self, app_key: &str, generation: u64) {
        {
            let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            st.expected_children
                .remove(&(app_key.to_string(), generation));
        }
        self.shared.auth_cvar.notify_all();
    }

    /// 返回当前监听的 UDS 文件路径。
    #[must_use]
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// 返回监听套接字的原始文件描述符（用于测试验证 `FD_CLOEXEC`）。
    #[must_use]
    pub const fn listen_raw_fd(&self) -> RawFd {
        self.listen_fd
    }

    /// 返回被拒绝的非法握手次数（协议版本或 `parent_exe_sha256` 不匹配）。
    #[must_use]
    pub fn rejected_handshakes(&self) -> u64 {
        self.shared.rejected_handshakes.load(Ordering::Acquire)
    }

    /// 返回被 `client_locked` / `watch_only` 安全门禁静默丢弃的控制帧计数。
    #[must_use]
    pub fn dropped_by_security_gate(&self) -> u64 {
        self.shared.dropped_by_security_gate.load(Ordering::Acquire)
    }

    /// 绑定窗口路由与视频流路由（供视频快路径零主线程转发使用）。
    pub fn bind_window_route(
        &self,
        window_id: u32,
        stream_id: u8,
        app_key: &str,
        dims: (u16, u16),
    ) {
        let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        st.route_by_window.insert(window_id, app_key.to_string());
        if stream_id > 0 {
            st.route_by_stream
                .insert(stream_id, (app_key.to_string(), window_id, dims));
        }
    }

    /// 解除指定窗口及其流路由，并同步清理冷启动缓冲与活跃通道队列中的 `video_by_window` / `broken_windows`。
    pub fn unbind_window_route(&self, window_id: u32) {
        let channel_to_clean = {
            let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            let ch = if let Some(app_key) = st.route_by_window.remove(&window_id) {
                if let Some(pending) = st.pending_by_app.get_mut(&app_key) {
                    pending.remove_window(window_id);
                }
                st.channels_by_app.get(&app_key).cloned()
            } else {
                None
            };
            st.route_by_stream
                .retain(|_, (_, wid, _)| *wid != window_id);
            ch
        };
        if let Some(ch) = channel_to_clean {
            ch.remove_window(window_id);
        }
    }

    /// 移除并关闭指定应用的子进程通道及其冷启动缓冲与预登记令牌。
    pub fn remove_app_channel(&self, app_key: &str) {
        let ch = {
            let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            st.pending_by_app.remove(app_key);
            st.route_by_window.retain(|_, k| k != app_key);
            st.route_by_stream.retain(|_, (k, _, _)| k != app_key);
            st.expected_children.retain(|(k, _), _| k != app_key);
            st.channels_by_app.remove(app_key)
        };
        self.shared.auth_cvar.notify_all();
        if let Some(channel) = ch {
            channel.close();
        }
    }

    /// 按代次安全终止并拆除指定应用的子进程通道，杜绝迟到拆除代次 `G` 误杀更新代次 `G+1`：
    /// 1. 仅从 `expected_children` 移除 `(app_key, generation)`；
    /// 2. 仅当 `channels_by_app[app_key].generation == generation` 时发送 `Terminate` 并移除关闭该通道；
    /// 3. 仅当不存在代次 `g > generation` 的活跃通道或 `expected_children` 登记时，才清理
    ///    `pending_by_app[app_key]`、`route_by_window` 与 `route_by_stream`。
    pub fn terminate_and_remove_app_channel_for_generation(&self, app_key: &str, generation: u64) {
        let ch_to_close = {
            let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            st.expected_children
                .remove(&(app_key.to_string(), generation));

            let matched_ch = if st
                .channels_by_app
                .get(app_key)
                .is_some_and(|ch| ch.generation == generation)
            {
                st.channels_by_app.remove(app_key)
            } else {
                None
            };

            let has_newer_channel = st
                .channels_by_app
                .get(app_key)
                .is_some_and(|ch| ch.generation > generation);
            let has_newer_expected = st
                .expected_children
                .keys()
                .any(|(k, g)| k == app_key && *g > generation);

            if !has_newer_channel && !has_newer_expected {
                st.pending_by_app.remove(app_key);
                st.route_by_window.retain(|_, k| k != app_key);
                st.route_by_stream.retain(|_, (k, _, _)| k != app_key);
            }
            matched_ch
        };
        self.shared.auth_cvar.notify_all();
        if let Some(channel) = ch_to_close {
            if let Ok(encoded) = encode_control_frame(&ParentToProxyControl::Terminate) {
                let _ = channel.send_control_bytes(encoded);
            }
            channel.close();
        }
    }

    /// 仅当该应用当前已无活跃通道时，清理其冷启动缓冲与路由（供 `on_child_disconnected` 调用，避免误清更新代次）。
    pub fn clear_app_routes_if_absent(&self, app_key: &str) {
        let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.channels_by_app.contains_key(app_key) {
            return;
        }
        st.pending_by_app.remove(app_key);
        st.route_by_window.retain(|_, k| k != app_key);
        st.route_by_stream.retain(|_, (k, _, _)| k != app_key);
    }

    /// 查询某应用当前是否存在冷启动待发缓冲（供回归单测校验无 `pending_by_app` 泄漏）。
    #[must_use]
    pub fn has_pending_for(&self, app_key: &str) -> bool {
        let st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        st.pending_by_app.contains_key(app_key)
    }

    /// 查询某应用当前已连接子进程的 PID。
    #[must_use]
    pub fn child_pid(&self, app_key: &str) -> Option<u32> {
        let st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        st.channels_by_app.get(app_key).map(|ch| ch.pid)
    }

    /// 仅当目标应用当前存在已连接且 PID 匹配的存活通道时发送控制帧，绝不向 `pending_by_app` 写入残留条目。
    pub fn send_control_if_connected_pid(
        &self,
        app_key: &str,
        expected_pid: u32,
        msg: &ParentToProxyControl,
    ) -> bool {
        let Ok(encoded) = encode_control_frame(msg) else {
            return false;
        };
        let channel = {
            let st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            st.channels_by_app
                .get(app_key)
                .filter(|ch| ch.pid == expected_pid)
                .cloned()
        };
        channel.is_some_and(|ch| ch.send_control_bytes(encoded))
    }

    /// 发送控制帧至目标应用并返回是否成功投递或进入冷启动缓冲。
    pub fn send_control_checked(&self, app_key: &str, msg: &ParentToProxyControl) -> bool {
        let Ok(encoded) = encode_control_frame(msg) else {
            return false;
        };
        let channel = {
            let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ch) = st.channels_by_app.get(app_key) {
                Some(Arc::clone(ch))
            } else {
                return st
                    .pending_by_app
                    .entry(app_key.to_string())
                    .or_default()
                    .push_control(encoded);
            }
        };
        channel.is_some_and(|ch| ch.send_control_bytes(encoded))
    }

    /// 发送控制帧至目标应用；若子进程尚未完成 `Hello` 握手则自动暂存至 [`PendingBuffer`]。
    pub fn send_control(&self, app_key: &str, msg: &ParentToProxyControl) {
        let _ = self.send_control_checked(app_key, msg);
    }

    /// 向当前所有已连接代理进程广播一条控制帧。
    pub fn broadcast_control(&self, msg: &ParentToProxyControl) {
        let Ok(encoded) = encode_control_frame(msg) else {
            return;
        };
        let channels: Vec<Arc<ChildChannel>> = {
            let st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            st.channels_by_app.values().cloned().collect()
        };
        for ch in channels {
            let _ = ch.send_control_bytes(encoded.clone());
        }
    }

    /// 零主线程视频快路径：单次持锁同时完成路由查询与断链判定，仅确认入队时才编码帧载荷，
    /// 彻底避免对无路由、断链态或溢出丢弃帧做全帧编码与拷贝。
    #[allow(clippy::too_many_arguments)]
    fn forward_video_parts_internal(
        &self,
        stream_lookup: Option<u8>,
        explicit_window_id: Option<u32>,
        codec: u8,
        flags: u8,
        explicit_dims: Option<(u16, u16)>,
        timestamp_us: u64,
        data: &[u8],
    ) -> VideoForwardOutcome {
        let is_key = (flags & VIDEO_FLAG_KEYFRAME) != 0;
        let (channel_opt, window_id, dims, stream_id_opt, pending_outcome) = {
            let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            let (app_key, window_id, dims, resolved_stream_id) =
                match (stream_lookup, explicit_window_id) {
                    (Some(sid), None) => {
                        let Some((key, wid, route_dims)) = st.route_by_stream.get(&sid).cloned()
                        else {
                            return VideoForwardOutcome::NoRoute;
                        };
                        if !st.route_by_window.contains_key(&wid) {
                            return VideoForwardOutcome::NoRoute;
                        }
                        (key, wid, explicit_dims.unwrap_or(route_dims), Some(sid))
                    }
                    (known_sid, Some(wid)) => {
                        let Some(key) = st.route_by_window.get(&wid).cloned() else {
                            return VideoForwardOutcome::NoRoute;
                        };
                        let sid = known_sid.or_else(|| {
                            st.route_by_stream
                                .iter()
                                .find_map(|(&s, (_, w, _))| (*w == wid).then_some(s))
                        });
                        (key, wid, explicit_dims.unwrap_or((0, 0)), sid)
                    }
                    (None, None) => return VideoForwardOutcome::NoRoute,
                };

            if let Some(ch) = st.channels_by_app.get(&app_key) {
                (
                    Some(Arc::clone(ch)),
                    window_id,
                    dims,
                    resolved_stream_id,
                    None,
                )
            } else {
                let pending = st.pending_by_app.entry(app_key).or_default();
                let was_broken = pending.is_window_broken(window_id);
                let ok = pending.push_video_lazy(window_id, is_key, || {
                    encode_video_frame_parts(
                        codec,
                        flags,
                        dims.0,
                        dims.1,
                        window_id,
                        timestamp_us,
                        data,
                    )
                });
                let outcome = if ok {
                    VideoForwardOutcome::Forwarded
                } else if !was_broken && pending.is_window_broken(window_id) {
                    VideoForwardOutcome::ChainBrokenNow
                } else {
                    VideoForwardOutcome::Dropped
                };
                (None, window_id, dims, resolved_stream_id, Some(outcome))
            }
        };

        let outcome = if let Some(ch) = channel_opt {
            match ch.send_video_lazy(window_id, is_key, || {
                encode_video_frame_parts(
                    codec,
                    flags,
                    dims.0,
                    dims.1,
                    window_id,
                    timestamp_us,
                    data,
                )
            }) {
                VideoEnqueueOutcome::Enqueued => VideoForwardOutcome::Forwarded,
                VideoEnqueueOutcome::ChainBrokenNow => VideoForwardOutcome::ChainBrokenNow,
                VideoEnqueueOutcome::DroppedWhileBroken | VideoEnqueueOutcome::Closed => {
                    VideoForwardOutcome::Dropped
                }
            }
        } else {
            pending_outcome.unwrap_or(VideoForwardOutcome::Dropped)
        };

        if outcome == VideoForwardOutcome::ChainBrokenNow {
            if let (Some(cb), Some(sid)) = (
                &self.shared.callbacks.on_video_chain_broken,
                stream_id_opt.filter(|&s| s > 0),
            ) {
                cb(window_id, sid);
            }
        }
        outcome
    }

    /// 零主线程视频快路径：直接按 `pkt.window_id` 查找目标子进程并推入其独立写线程（或冷启动 `PendingBuffer`）。
    ///
    /// 返回 [`VideoForwardOutcome`] 区分无路由、成功投递、新触发断链与断链丢弃。
    pub fn forward_video_packet_detailed(
        &self,
        pkt: &EncodedVideoPacket,
        known_stream_id: Option<u8>,
    ) -> VideoForwardOutcome {
        self.forward_video_parts_internal(
            known_stream_id,
            Some(pkt.window_id),
            pkt.codec,
            pkt.flags,
            Some((pkt.width, pkt.height)),
            pkt.timestamp_us,
            &pkt.data,
        )
    }

    /// 零主线程视频快路径：直接按 `pkt.window_id` 查找目标子进程并推入其独立写线程（或冷启动 `PendingBuffer`）。
    ///
    /// 返回 `true` 表示已命中路由并成功投递或进入冷启动缓冲，`false` 表示尚无对应窗口路由或因断链丢弃。
    pub fn forward_video_packet_fast(&self, pkt: &EncodedVideoPacket) -> bool {
        self.forward_video_packet_detailed(pkt, None) == VideoForwardOutcome::Forwarded
    }

    /// 直接消费核心会话回调的 [`WindowEncodedFrame`]，单次持锁查路由并延迟编码转发至对应子进程。
    pub fn forward_window_frame_fast(&self, frame: WindowEncodedFrame) -> bool {
        self.forward_video_parts_internal(
            Some(frame.stream_id),
            None,
            codec_to_wire(frame.codec),
            if frame.is_idr { VIDEO_FLAG_KEYFRAME } else { 0 },
            None,
            frame.frame_seq.0,
            &frame.data,
        ) == VideoForwardOutcome::Forwarded
    }

    /// 停止监听、关闭全部子通道并移除 UDS 文件。
    pub fn stop(&self) {
        if self.shared.stopped.swap(true, Ordering::AcqRel) {
            return;
        }
        let channels: Vec<Arc<ChildChannel>> = {
            let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            st.pending_by_app.clear();
            st.route_by_window.clear();
            st.route_by_stream.clear();
            st.expected_children.clear();
            st.channels_by_app.drain().map(|(_, ch)| ch).collect()
        };
        self.shared.auth_cvar.notify_all();
        for ch in channels {
            ch.close();
        }
        // 连接一次自身以唤醒阻塞中的 accept() 循环。
        let _ = UnixStream::connect(&self.socket_path);
        remove_file_no_follow(&self.socket_path);
        if let Some(handle) = self
            .accept_thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = handle.join();
        }
    }
}

impl Drop for DockProxyIpcServer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn accept_loop(listener: UnixListener, shared: Arc<ServerShared>) {
    let raw_fd = listener.as_raw_fd();
    while !shared.stopped.load(Ordering::Acquire) {
        let mut pfd = libc::pollfd {
            fd: raw_fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `pfd` 为栈上合法 `pollfd`，监听已打开的 `raw_fd`，50ms 超时保证 `stop()`
        // 即使在外部删除/替换 socket 路径时也能有界退出而不死等。
        let rc = unsafe { libc::poll(&mut pfd, 1, 50) };
        if rc == 0 {
            continue;
        }
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if shared.stopped.load(Ordering::Acquire) {
            break;
        }
        match listener.accept() {
            Ok((stream, _addr)) => {
                if shared.stopped.load(Ordering::Acquire) {
                    let _ = stream.shutdown(std::net::Shutdown::Both);
                    break;
                }
                if configure_ipc_socket_fd(stream.as_raw_fd()).is_err() {
                    let _ = stream.shutdown(std::net::Shutdown::Both);
                    continue;
                }
                let shared_for_conn = Arc::clone(&shared);
                let _ = thread::Builder::new()
                    .name("rc-dock-ipc-rx".to_string())
                    .spawn(move || handle_client_connection(stream, shared_for_conn));
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
}

fn verify_expected_child_auth(
    shared: &ServerShared,
    app_key: &str,
    generation: u64,
    auth_token: &str,
    peer_pid: u32,
) -> bool {
    if !shared.require_child_auth.load(Ordering::Acquire) {
        return true;
    }
    if auth_token.len() < 32 {
        return false;
    }
    let key = (app_key.to_string(), generation);
    let deadline = Instant::now() + EXPECTED_PID_BIND_WAIT;
    let mut st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        if shared.stopped.load(Ordering::Acquire) {
            return false;
        }
        let Some(expected) = st.expected_children.get(&key) else {
            return false;
        };
        if !constant_time_eq(auth_token.as_bytes(), expected.auth_token.as_bytes()) {
            return false;
        }
        match expected.pid_state {
            ExpectedPidState::Spawned(expected_pid) => {
                if expected_pid != peer_pid {
                    return false;
                }
                st.expected_children.remove(&key);
                return true;
            }
            ExpectedPidState::Spawning => {
                let now = Instant::now();
                if now >= deadline {
                    return false;
                }
                let wait_for = deadline.saturating_duration_since(now);
                let (guard, timeout) = shared
                    .auth_cvar
                    .wait_timeout(st, wait_for)
                    .unwrap_or_else(|e| e.into_inner());
                st = guard;
                if timeout.timed_out() {
                    if let Some(exp) = st.expected_children.get(&key) {
                        if matches!(exp.pid_state, ExpectedPidState::Spawned(p) if p == peer_pid)
                            && constant_time_eq(auth_token.as_bytes(), exp.auth_token.as_bytes())
                        {
                            st.expected_children.remove(&key);
                            return true;
                        }
                    }
                    return false;
                }
            }
        }
    }
}

fn handle_client_connection(mut read_stream: UnixStream, shared: Arc<ServerShared>) {
    // 握手前强制 2s 读超时，杜绝恶意/僵死连接在未完成 Hello 前永久泄漏 rx 线程。
    let _ = read_stream.set_read_timeout(Some(PRE_HELLO_READ_TIMEOUT));

    // SEC-P0-1：强校验内核对端 UID (`getpeereid == getuid()`) 并提取真实 OS PID (`LOCAL_PEERPID`)。
    let Ok((_peer_uid, peer_pid)) = verify_peer_credentials(read_stream.as_raw_fd()) else {
        shared.rejected_handshakes.fetch_add(1, Ordering::AcqRel);
        let _ = read_stream.shutdown(std::net::Shutdown::Both);
        return;
    };

    let mut bound_identity: Option<(String, u64)> = None;

    while !shared.stopped.load(Ordering::Acquire) {
        let Ok((kind, payload)) = read_next_frame(&mut read_stream, MAX_PARENT_READ_BYTES) else {
            if bound_identity.is_none() && !shared.stopped.load(Ordering::Acquire) {
                shared.rejected_handshakes.fetch_add(1, Ordering::AcqRel);
            }
            break;
        };
        if kind != CONTROL_FRAME_KIND {
            if bound_identity.is_none() {
                shared.rejected_handshakes.fetch_add(1, Ordering::AcqRel);
                break;
            }
            continue;
        }
        let Ok(msg) = decode_control_payload::<ProxyToParentControl>(&payload) else {
            if bound_identity.is_none() {
                shared.rejected_handshakes.fetch_add(1, Ordering::AcqRel);
                break;
            }
            continue;
        };

        if bound_identity.is_none() {
            let ProxyToParentControl::Hello {
                app_key,
                generation,
                pid: _self_reported_pid,
                ipc_protocol_version,
                parent_exe_sha256,
                auth_token,
            } = msg
            else {
                shared.rejected_handshakes.fetch_add(1, Ordering::AcqRel);
                break;
            };
            let version_ok = ipc_protocol_version == shared.expected_protocol_version;
            let sha_ok = !shared.expected_parent_exe_sha256.is_empty()
                && constant_time_eq(
                    parent_exe_sha256.as_bytes(),
                    shared.expected_parent_exe_sha256.as_bytes(),
                );
            if app_key.is_empty() || !version_ok || !sha_ok {
                shared.rejected_handshakes.fetch_add(1, Ordering::AcqRel);
                break;
            }
            if !verify_expected_child_auth(&shared, &app_key, generation, &auth_token, peer_pid) {
                shared.rejected_handshakes.fetch_add(1, Ordering::AcqRel);
                break;
            }
            // 校验代次单调性：迟到的旧代次握手不得覆写或关闭已连接的新代次通道。
            {
                let st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(existing) = st.channels_by_app.get(&app_key) {
                    if generation < existing.generation {
                        shared.rejected_handshakes.fetch_add(1, Ordering::AcqRel);
                        break;
                    }
                }
            }
            let Ok(write_stream) = read_stream.try_clone() else {
                break;
            };
            if configure_ipc_socket_fd(write_stream.as_raw_fd()).is_err() {
                break;
            }
            // 使用内核校验的 `peer_pid`，彻底忽略子进程自报的 `Hello.pid`。
            let Ok(channel) = ChildChannel::spawn(&app_key, generation, peer_pid, write_stream)
            else {
                break;
            };
            let (accepted, prev_channel, broken_streams) = {
                let mut st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                if st
                    .channels_by_app
                    .get(&app_key)
                    .is_some_and(|existing| generation < existing.generation)
                {
                    (false, None, Vec::new())
                } else {
                    // 关键防交错：在将 `channel` 暴露进 `channels_by_app` 之前，先在持锁临界区内
                    // 把冷启动 `pending` 完整预灌进 `channel`，彻底杜绝实时视频帧插队到冷启动 IDR 之前！
                    let broken_wids = if let Some(pending) = st.pending_by_app.remove(&app_key) {
                        channel.seed_pending_before_publish(pending)
                    } else {
                        Vec::new()
                    };
                    let broken_streams: Vec<(u32, u8)> = broken_wids
                        .into_iter()
                        .filter_map(|wid| {
                            st.route_by_stream.iter().find_map(|(&sid, (_, w, _))| {
                                (*w == wid && sid > 0).then_some((wid, sid))
                            })
                        })
                        .collect();
                    let prev = st
                        .channels_by_app
                        .insert(app_key.clone(), Arc::clone(&channel));
                    (true, prev, broken_streams)
                }
            };
            if !accepted {
                channel.close();
                shared.rejected_handshakes.fetch_add(1, Ordering::AcqRel);
                break;
            }
            // 认证通过：清除握手前 2s 读超时进入长连接态。
            let _ = read_stream.set_read_timeout(None);
            if let Some(prev) = prev_channel {
                prev.close();
            }
            if let Some(cb) = &shared.callbacks.on_video_chain_broken {
                for (wid, sid) in broken_streams {
                    cb(wid, sid);
                }
            }
            bound_identity = Some((app_key.clone(), generation));
            if let Some(cb) = &shared.callbacks.on_child_connected {
                cb(&app_key, peer_pid);
            }
            continue;
        }

        // 红队 M-P0-3：写/交互类消息入口强制原子校验 `!client_locked && !watch_only`。
        if msg.is_write_or_interaction()
            && (shared.client_locked.load(Ordering::Acquire)
                || shared.watch_only.load(Ordering::Acquire))
        {
            shared
                .dropped_by_security_gate
                .fetch_add(1, Ordering::AcqRel);
            continue;
        }

        if let Some((app_key, _)) = &bound_identity {
            if let Some(cb) = &shared.callbacks.on_control_message {
                cb(app_key, msg);
            }
        }
    }

    if let Some((app_key, generation)) = bound_identity {
        let mut st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let should_remove = st
            .channels_by_app
            .get(&app_key)
            .is_some_and(|cur| cur.generation == generation);
        if should_remove {
            if let Some(ch) = st.channels_by_app.remove(&app_key) {
                ch.close();
            }
        }
        drop(st);
        if let Some(cb) = &shared.callbacks.on_child_disconnected {
            cb(&app_key, generation);
        }
    }
    let _ = read_stream.shutdown(std::net::Shutdown::Both);
}
