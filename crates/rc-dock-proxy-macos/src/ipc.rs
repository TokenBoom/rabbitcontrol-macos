//! 5 字节定长头 UDS 双向 IPC 服务端与客户端（零主线程视频快路径 + `FD_CLOEXEC` + 安全门禁）。
//!
//! 关键安全与性能设计（红队 M-P0-1 / M-P0-3，参考 OpenUU `DockProxyIPC.swift`）：
//! - Socket 路径：`$TMPDIR/rc-dock-<parent_pid>.sock`，UTF-8 `>= 100B` 降级 `/tmp/rc-dock-<uid>-<parent_pid>.sock`；
//! - 全部监听、接受与连接套接字强制 `FD_CLOEXEC`、`0600` 权限、`SO_NOSIGPIPE = 1`、`2 MiB` 收发缓冲；
//! - 子进程握手第一帧强制校验 `ipc_protocol_version` 与 `parent_exe_sha256`，不匹配即立刻拒连；
//! - [`DockProxyIpcServer`] 持有原子 `client_locked` 与 `watch_only`，收到交互/写控制帧前原子拦截丢弃；
//! - [`DockProxyIpcServer::forward_video_packet_fast`] 仅持短锁将编码帧推入子进程独立写线程，零主线程跳转。

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};

use rc_session::WindowEncodedFrame;

pub use crate::ipc_client::{DockProxyIpcClient, IpcClientCallbacks};
pub use crate::ipc_proto::{
    codec_from_wire, codec_to_wire, decode_control_payload, decode_video_payload,
    encode_control_frame, encode_frame, encode_video_frame, EncodedVideoPacket,
    ParentToProxyControl, ParentToProxyWindowSpec, PendingBuffer, ProxyInputPayload,
    ProxyToParentControl, CONTROL_FRAME_KIND, IPC_FRAME_HEADER_LEN, IPC_PROTOCOL_VERSION,
    MAX_CHILD_READ_BYTES, MAX_PARENT_READ_BYTES, PENDING_CONTROL_CAP,
    PENDING_VIDEO_FRAMES_PER_WINDOW, SOCKET_BUF_BYTES, VIDEO_FLAG_KEYFRAME, VIDEO_FRAME_KIND,
    VIDEO_HEADER_LEN, WIRE_CODEC_AV1, WIRE_CODEC_H264, WIRE_CODEC_HEVC,
};

/// 单条子进程每个窗口最多排队的压缩视频帧上限（与 `PENDING_VIDEO_FRAMES_PER_WINDOW` 对齐，避免冷启动截断 GOP；
/// 满载时绝不阻塞或静默丢单帧 P 帧，而是整链清空并置位 `broken_windows` 触发立即补发 IDR）。
pub const CHILD_VIDEO_QUEUE_PER_WINDOW_CAP: usize = 64;

/// 计算 UDS 路径：默认 `$TMPDIR/rc-dock-<parent_pid>.sock`，若 UTF-8 长度 `>= 100B` 则降级
/// `/tmp/rc-dock-<uid>-<parent_pid>.sock` 以严格适配 macOS `sockaddr_un.sun_path`（104B）。
#[must_use]
pub fn resolve_socket_path(parent_pid: u32) -> PathBuf {
    let uid = current_uid();
    resolve_socket_path_in(&std::env::temp_dir(), uid, parent_pid)
}

/// 可注入基础临时目录与 UID 的 UDS 路径计算纯函数（供单元测试验证长度降级分支）。
#[must_use]
pub fn resolve_socket_path_in(base_tmp: &Path, uid: u32, parent_pid: u32) -> PathBuf {
    let candidate = base_tmp.join(format!("rc-dock-{parent_pid}.sock"));
    if candidate.to_string_lossy().len() < 100 {
        candidate
    } else {
        PathBuf::from(format!("/tmp/rc-dock-{uid}-{parent_pid}.sock"))
    }
}

fn current_uid() -> u32 {
    // SAFETY: `libc::getuid()` 无前置条件且线程安全，总是返回当前进程真实 UID。
    unsafe { libc::getuid() }
}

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

/// 单窗口视频帧推入 [`ChannelQueue`] 后的结果（区分正常入队、关闭与参考链断裂）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoEnqueueOutcome {
    /// 已顺序入队。
    Enqueued,
    /// 写通道已关闭。
    Closed,
    /// 本次非关键帧触发队列满载断链（已整链清空并标记 `broken_windows`，调用方应立即请求新 IDR）。
    ChainBrokenNow,
    /// 该窗口已处于断链等待 IDR 态，非关键帧已静默丢弃。
    DroppedWhileBroken,
}

/// 视频快路径转发结果（供服务端区分「无路由」与「参考链断裂」）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoForwardOutcome {
    /// 已命中路由并成功投递或进入冷启动缓冲。
    Forwarded,
    /// 尚无对应窗口或流路由。
    NoRoute,
    /// 命中路由但触发队列满载断链（已清空残缺 P 帧并触发断链回调）。
    ChainBrokenNow,
    /// 命中路由但该窗口已处于断链等待 IDR 态或通道已关闭，帧已静默丢弃。
    Dropped,
}

/// 子进程写线程内部队列：控制帧无阻塞高优先队列 + 按 `window_id` 隔离的有界保链视频帧队列。
#[derive(Debug, Default)]
pub struct ChannelQueue {
    /// 控制帧优先队列（永不因视频积压被丢弃，且始终优先于视频帧写出）。
    control: VecDeque<Vec<u8>>,
    /// 按 `window_id` 隔离的有界视频队列（单窗 ≤ [`CHILD_VIDEO_QUEUE_PER_WINDOW_CAP`] 帧）。
    video_by_window: HashMap<u32, VecDeque<Vec<u8>>>,
    /// 多窗公平轮询出队序列（仅包含当前非空的 `window_id`）。
    video_window_order: VecDeque<u32>,
    /// 已因溢出或冷启动断链需要等待新 IDR 恢复的窗口集合。
    broken_windows: HashSet<u32>,
    closed: bool,
}

impl ChannelQueue {
    /// 新建空通道队列。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 推入一条控制帧（通道关闭时返回 `false`）。
    pub fn push_control(&mut self, bytes: Vec<u8>) -> bool {
        if self.closed {
            return false;
        }
        self.control.push_back(bytes);
        true
    }

    /// 显式将指定窗口标记为参考链断裂，并清空该窗所有待发残缺 P 帧。
    pub fn mark_window_broken(&mut self, window_id: u32) {
        self.video_by_window.remove(&window_id);
        self.video_window_order.retain(|&wid| wid != window_id);
        self.broken_windows.insert(window_id);
    }

    /// 查询指定窗口当前是否处于断链等待 IDR 态。
    #[must_use]
    pub fn is_window_broken(&self, window_id: u32) -> bool {
        self.broken_windows.contains(&window_id)
    }

    /// 推入一条视频帧：
    /// - IDR：清除断链标记并清空该窗旧积压后入队；
    /// - 非关键帧：若已断链则立即丢弃；若满载则整链清空、标记断链并返回 [`VideoEnqueueOutcome::ChainBrokenNow`]。
    pub fn push_video(
        &mut self,
        window_id: u32,
        is_keyframe: bool,
        bytes: Vec<u8>,
    ) -> VideoEnqueueOutcome {
        if self.closed {
            return VideoEnqueueOutcome::Closed;
        }
        if is_keyframe {
            self.broken_windows.remove(&window_id);
            let was_empty = !self.video_by_window.contains_key(&window_id);
            let q = self.video_by_window.entry(window_id).or_default();
            q.clear();
            q.push_back(bytes);
            if was_empty {
                self.video_window_order.push_back(window_id);
            }
            return VideoEnqueueOutcome::Enqueued;
        }
        if self.broken_windows.contains(&window_id) {
            return VideoEnqueueOutcome::DroppedWhileBroken;
        }
        let is_full = self
            .video_by_window
            .get(&window_id)
            .is_some_and(|q| q.len() >= CHILD_VIDEO_QUEUE_PER_WINDOW_CAP);
        if is_full {
            self.mark_window_broken(window_id);
            return VideoEnqueueOutcome::ChainBrokenNow;
        }
        let was_empty = !self.video_by_window.contains_key(&window_id);
        let q = self.video_by_window.entry(window_id).or_default();
        q.push_back(bytes);
        if was_empty {
            self.video_window_order.push_back(window_id);
        }
        VideoEnqueueOutcome::Enqueued
    }

    /// 将冷启动 [`PendingBuffer`] 原子排入本通道队列（在通道挂入路由表前执行，杜绝实况帧插队）。
    ///
    /// 若 `PendingBuffer` 中某窗口已断链或入队时溢出，则在 [`ChannelQueue`] 中同步标记该窗断链，
    /// 返回所有需要立即补发 IDR 的 `window_id` 列表。
    pub fn drain_pending(&mut self, pending: PendingBuffer) -> Vec<u32> {
        if self.closed {
            return Vec::new();
        }
        let (controls, windows, broken) = pending.drain_parts_with_broken();
        for frame_bytes in controls {
            let _ = self.push_control(frame_bytes);
        }
        let mut newly_broken: Vec<u32> = broken.iter().copied().collect();
        for wid in &broken {
            self.mark_window_broken(*wid);
        }
        for (wid, frames) in windows {
            if broken.contains(&wid) {
                continue;
            }
            if frames.len() > CHILD_VIDEO_QUEUE_PER_WINDOW_CAP {
                self.mark_window_broken(wid);
                newly_broken.push(wid);
                continue;
            }
            for frame_bytes in frames {
                let is_key = frame_bytes
                    .get(IPC_FRAME_HEADER_LEN + 1)
                    .is_some_and(|flags| (*flags & VIDEO_FLAG_KEYFRAME) != 0);
                if matches!(
                    self.push_video(wid, is_key, frame_bytes),
                    VideoEnqueueOutcome::ChainBrokenNow
                ) {
                    newly_broken.push(wid);
                    break;
                }
            }
        }
        newly_broken.sort_unstable();
        newly_broken.dedup();
        newly_broken
    }

    /// 按「控制帧绝对优先、多窗视频公平轮询」取出下一条待写出的完整帧字节。
    pub fn pop_next(&mut self) -> Option<Vec<u8>> {
        if let Some(ctrl) = self.control.pop_front() {
            return Some(ctrl);
        }
        while let Some(wid) = self.video_window_order.pop_front() {
            if let Some(q) = self.video_by_window.get_mut(&wid) {
                if let Some(frame) = q.pop_front() {
                    if q.is_empty() {
                        self.video_by_window.remove(&wid);
                    } else {
                        self.video_window_order.push_back(wid);
                    }
                    return Some(frame);
                }
                self.video_by_window.remove(&wid);
            }
        }
        None
    }

    /// 当前是否有待写出的控制帧或视频帧。
    #[must_use]
    pub fn has_pending(&self) -> bool {
        !self.control.is_empty() || !self.video_window_order.is_empty()
    }
}

/// 发往单个子进程的异步写通道（独立写线程，零阻塞视频接收回调，控制帧绝对优先）。
struct ChildChannel {
    generation: u64,
    pid: u32,
    queue: Arc<(Mutex<ChannelQueue>, Condvar)>,
    shutdown_stream: Mutex<Option<UnixStream>>,
    closed: AtomicBool,
}

impl ChildChannel {
    fn spawn(
        app_key: &str,
        generation: u64,
        pid: u32,
        mut write_stream: UnixStream,
    ) -> io::Result<Arc<Self>> {
        let shutdown_clone = write_stream.try_clone()?;
        configure_ipc_socket_fd(shutdown_clone.as_raw_fd())?;
        let queue = Arc::new((Mutex::new(ChannelQueue::default()), Condvar::new()));
        let ch = Arc::new(Self {
            generation,
            pid,
            queue: Arc::clone(&queue),
            shutdown_stream: Mutex::new(Some(shutdown_clone)),
            closed: AtomicBool::new(false),
        });
        let ch_weak = Arc::downgrade(&ch);
        let safe_prefix: String = app_key.chars().filter(|&c| c != '\0').take(12).collect();
        let thread_name = format!("rc-dock-tx-{safe_prefix}");
        let _ = thread::Builder::new().name(thread_name).spawn(move || {
            let (lock, cvar) = &*queue;
            loop {
                let bytes = {
                    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                    while !guard.has_pending() && !guard.closed {
                        guard = cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
                    }
                    if guard.closed {
                        break;
                    }
                    let Some(frame) = guard.pop_next() else {
                        continue;
                    };
                    frame
                };
                if write_all_framed(&mut write_stream, &bytes).is_err() {
                    if let Some(strong) = ch_weak.upgrade() {
                        strong.close();
                    }
                    break;
                }
            }
            let _ = write_stream.shutdown(std::net::Shutdown::Both);
        });
        Ok(ch)
    }

    fn send_control_bytes(&self, bytes: Vec<u8>) -> bool {
        if self.closed.load(Ordering::Acquire) {
            return false;
        }
        let (lock, cvar) = &*self.queue;
        let ok = {
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            guard.push_control(bytes)
        };
        if ok {
            cvar.notify_one();
        }
        ok
    }

    fn send_video_bytes(
        &self,
        window_id: u32,
        is_keyframe: bool,
        bytes: Vec<u8>,
    ) -> VideoEnqueueOutcome {
        if self.closed.load(Ordering::Acquire) {
            return VideoEnqueueOutcome::Closed;
        }
        let (lock, cvar) = &*self.queue;
        let outcome = {
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            guard.push_video(window_id, is_keyframe, bytes)
        };
        if outcome == VideoEnqueueOutcome::Enqueued {
            cvar.notify_one();
        }
        outcome
    }

    fn seed_pending_before_publish(&self, pending: PendingBuffer) -> Vec<u32> {
        let (lock, cvar) = &*self.queue;
        let (broken, has_pending) = {
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            let broken = guard.drain_pending(pending);
            let has_pending = guard.has_pending();
            (broken, has_pending)
        };
        if has_pending {
            cvar.notify_one();
        }
        broken
    }

    fn close(&self) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        let (lock, cvar) = &*self.queue;
        {
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            guard.closed = true;
            guard.control.clear();
            guard.video_by_window.clear();
            guard.video_window_order.clear();
            guard.broken_windows.clear();
        }
        cvar.notify_all();
        if let Some(stream) = self
            .shutdown_stream
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
    }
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

struct ServerShared {
    expected_protocol_version: u32,
    expected_parent_exe_sha256: String,
    client_locked: Arc<AtomicBool>,
    watch_only: Arc<AtomicBool>,
    stopped: AtomicBool,
    rejected_handshakes: AtomicU64,
    dropped_by_security_gate: AtomicU64,
    callbacks: IpcServerCallbacks,
    state: Mutex<ServerRoutingState>,
}

#[derive(Default)]
struct ServerRoutingState {
    channels_by_app: HashMap<String, Arc<ChildChannel>>,
    pending_by_app: HashMap<String, PendingBuffer>,
    /// `window_id -> app_key` 路由表。
    route_by_window: HashMap<u32, String>,
    /// `stream_id -> (app_key, window_id, (width, height))` 视频快路径路由表。
    route_by_stream: HashMap<u8, (String, u32, (u16, u16))>,
}

/// 主进程（`rc-ui`）侧 UDS IPC 服务端。
pub struct DockProxyIpcServer {
    socket_path: PathBuf,
    listen_fd: RawFd,
    shared: Arc<ServerShared>,
    accept_thread: Mutex<Option<JoinHandle<()>>>,
}

impl DockProxyIpcServer {
    /// 在指定路径启动 UDS 监听服务端（`0600`、`FD_CLOEXEC`、`SO_NOSIGPIPE`、`2 MiB` 缓冲）。
    pub fn bind(
        socket_path: PathBuf,
        expected_parent_exe_sha256: String,
        client_locked: Arc<AtomicBool>,
        watch_only: Arc<AtomicBool>,
        callbacks: IpcServerCallbacks,
    ) -> io::Result<Self> {
        let _ = std::fs::remove_file(&socket_path);
        let listener = UnixListener::bind(&socket_path)?;
        let listen_fd = listener.as_raw_fd();
        configure_ipc_socket_fd(listen_fd)?;
        std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600))?;

        let shared = Arc::new(ServerShared {
            expected_protocol_version: IPC_PROTOCOL_VERSION,
            expected_parent_exe_sha256,
            client_locked,
            watch_only,
            stopped: AtomicBool::new(false),
            rejected_handshakes: AtomicU64::new(0),
            dropped_by_security_gate: AtomicU64::new(0),
            callbacks,
            state: Mutex::new(ServerRoutingState::default()),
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

    /// 解除指定窗口及其流路由并清理该窗口的冷启动视频缓冲。
    pub fn unbind_window_route(&self, window_id: u32) {
        let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(app_key) = st.route_by_window.remove(&window_id) {
            if let Some(pending) = st.pending_by_app.get_mut(&app_key) {
                pending.remove_window(window_id);
            }
        }
        st.route_by_stream
            .retain(|_, (_, wid, _)| *wid != window_id);
    }

    /// 移除并关闭指定应用的子进程通道及其冷启动缓冲。
    pub fn remove_app_channel(&self, app_key: &str) {
        let ch = {
            let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            st.pending_by_app.remove(app_key);
            st.route_by_window.retain(|_, k| k != app_key);
            st.route_by_stream.retain(|_, (k, _, _)| k != app_key);
            st.channels_by_app.remove(app_key)
        };
        if let Some(channel) = ch {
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

    /// 发送控制帧至目标应用；若子进程尚未完成 `Hello` 握手则自动暂存至 [`PendingBuffer`]。
    pub fn send_control(&self, app_key: &str, msg: &ParentToProxyControl) {
        let Ok(encoded) = encode_control_frame(msg) else {
            return;
        };
        let channel = {
            let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ch) = st.channels_by_app.get(app_key) {
                Some(Arc::clone(ch))
            } else {
                st.pending_by_app
                    .entry(app_key.to_string())
                    .or_default()
                    .push_control(encoded);
                return;
            }
        };
        if let Some(ch) = channel {
            let _ = ch.send_control_bytes(encoded);
        }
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

    /// 零主线程视频快路径：直接按 `pkt.window_id` 查找目标子进程并推入其独立写线程（或冷启动 `PendingBuffer`）。
    ///
    /// 返回 [`VideoForwardOutcome`] 区分无路由、成功投递、新触发断链与断链丢弃。
    pub fn forward_video_packet_detailed(
        &self,
        pkt: &EncodedVideoPacket,
        known_stream_id: Option<u8>,
    ) -> VideoForwardOutcome {
        let encoded = encode_video_frame(pkt);
        let is_key = pkt.is_keyframe();
        let (channel_and_bytes, stream_id_opt, pending_outcome) = {
            let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(app_key) = st.route_by_window.get(&pkt.window_id).cloned() else {
                return VideoForwardOutcome::NoRoute;
            };
            let resolved_stream_id = known_stream_id.or_else(|| {
                st.route_by_stream
                    .iter()
                    .find_map(|(&sid, (_, wid, _))| (*wid == pkt.window_id).then_some(sid))
            });
            if let Some(ch) = st.channels_by_app.get(&app_key) {
                (Some((Arc::clone(ch), encoded)), resolved_stream_id, None)
            } else {
                let pending = st.pending_by_app.entry(app_key).or_default();
                let was_broken = pending.is_window_broken(pkt.window_id);
                let ok = pending.push_video(pkt.window_id, is_key, encoded);
                let outcome = if ok {
                    VideoForwardOutcome::Forwarded
                } else if !was_broken && pending.is_window_broken(pkt.window_id) {
                    VideoForwardOutcome::ChainBrokenNow
                } else {
                    VideoForwardOutcome::Dropped
                };
                (None, resolved_stream_id, Some(outcome))
            }
        };

        let outcome = if let Some((ch, bytes)) = channel_and_bytes {
            match ch.send_video_bytes(pkt.window_id, is_key, bytes) {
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
                cb(pkt.window_id, sid);
            }
        }
        outcome
    }

    /// 零主线程视频快路径：直接按 `pkt.window_id` 查找目标子进程并推入其独立写线程（或冷启动 `PendingBuffer`）。
    ///
    /// 返回 `true` 表示已命中路由并成功投递或进入冷启动缓冲，`false` 表示尚无对应窗口路由或因断链丢弃。
    pub fn forward_video_packet_fast(&self, pkt: &EncodedVideoPacket) -> bool {
        self.forward_video_packet_detailed(pkt, None) == VideoForwardOutcome::Forwarded
    }

    /// 直接消费核心会话回调的 [`WindowEncodedFrame`] 并走零主线程视频快路径转发至对应子进程。
    pub fn forward_window_frame_fast(&self, frame: WindowEncodedFrame) -> bool {
        let route_info = {
            let st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            st.route_by_stream.get(&frame.stream_id).cloned()
        };
        let Some((_app_key, window_id, (width, height))) = route_info else {
            return false;
        };
        let pkt = EncodedVideoPacket {
            codec: codec_to_wire(frame.codec),
            flags: if frame.is_idr { VIDEO_FLAG_KEYFRAME } else { 0 },
            width,
            height,
            window_id,
            timestamp_us: frame.frame_seq.0,
            data: frame.data,
        };
        self.forward_video_packet_detailed(&pkt, Some(frame.stream_id))
            == VideoForwardOutcome::Forwarded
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
            st.channels_by_app.drain().map(|(_, ch)| ch).collect()
        };
        for ch in channels {
            ch.close();
        }
        // 连接一次自身以唤醒阻塞中的 accept() 循环。
        let _ = UnixStream::connect(&self.socket_path);
        let _ = std::fs::remove_file(&self.socket_path);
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

fn handle_client_connection(mut read_stream: UnixStream, shared: Arc<ServerShared>) {
    let mut bound_identity: Option<(String, u64)> = None;

    while !shared.stopped.load(Ordering::Acquire) {
        let Ok((kind, payload)) = read_next_frame(&mut read_stream, MAX_PARENT_READ_BYTES) else {
            break;
        };
        if kind != CONTROL_FRAME_KIND {
            continue;
        }
        let Ok(msg) = decode_control_payload::<ProxyToParentControl>(&payload) else {
            continue;
        };

        if bound_identity.is_none() {
            let ProxyToParentControl::Hello {
                app_key,
                generation,
                pid,
                ipc_protocol_version,
                parent_exe_sha256,
            } = msg
            else {
                shared.rejected_handshakes.fetch_add(1, Ordering::AcqRel);
                break;
            };
            let version_ok = ipc_protocol_version == shared.expected_protocol_version;
            let sha_ok = !shared.expected_parent_exe_sha256.is_empty()
                && parent_exe_sha256 == shared.expected_parent_exe_sha256;
            if app_key.is_empty() || !version_ok || !sha_ok {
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
            let Ok(channel) = ChildChannel::spawn(&app_key, generation, pid, write_stream) else {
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
                cb(&app_key, pid);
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
