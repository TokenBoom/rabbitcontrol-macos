//! 5 字节定长头 UDS 双向 IPC 服务端与客户端（零主线程视频快路径 + `FD_CLOEXEC` + 安全门禁）。
//!
//! 关键安全与性能设计（红队 M-P0-1 / M-P0-3，参考 OpenUU `DockProxyIPC.swift`）：
//! - Socket 路径：`$TMPDIR/rc-dock-<parent_pid>.sock`，UTF-8 `>= 100B` 降级 `/tmp/rc-dock-<uid>-<parent_pid>.sock`；
//! - 全部监听、接受与连接套接字强制 `FD_CLOEXEC`、`0600` 权限、`SO_NOSIGPIPE = 1`、`2 MiB` 收发缓冲；
//! - 子进程握手第一帧强制校验 `ipc_protocol_version` 与 `parent_exe_sha256`，不匹配即立刻拒连；
//! - [`DockProxyIpcServer`] 持有原子 `client_locked` 与 `watch_only`，收到交互/写控制帧前原子拦截丢弃；
//! - [`DockProxyIpcServer::forward_video_packet_fast`] 仅持短锁将编码帧推入子进程独立写线程，零主线程跳转。

use std::collections::HashMap;
use std::io;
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
pub use crate::ipc_framing::{configure_ipc_socket_fd, fd_has_cloexec, set_fd_cloexec};
pub(crate) use crate::ipc_framing::{read_next_frame, write_all_framed};
use crate::ipc_pre_route::{
    flush_pre_route_to_channel, flush_pre_route_to_pending, PreRouteBufferTable, PreRoutePacket,
};
pub use crate::ipc_pre_route::{
    PRE_ROUTE_MAX_BYTES, PRE_ROUTE_MAX_FRAMES, PRE_ROUTE_MAX_STREAMS, PRE_ROUTE_TTL,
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
use crate::manager_session::{decode_proxy_key, DEFAULT_SESSION_ID};

/// 单条子进程每个窗口最多排队的压缩视频帧上限（与 `PENDING_VIDEO_FRAMES_PER_WINDOW` 对齐，避免冷启动截断 GOP；
/// 满载时绝不阻塞或静默丢单帧 P 帧，而是整链清空并置位 `broken_windows` 触发立即补发 IDR）。
pub const CHILD_VIDEO_QUEUE_PER_WINDOW_CAP: usize = 64;

/// 握手前读超时（防恶意/僵死连接在完成 `Hello` 前永久泄漏 `rc-dock-ipc-rx` 读线程）。
pub const PRE_HELLO_READ_TIMEOUT: Duration = Duration::from_secs(2);

/// 父进程 `spawn` 与子进程快速 `Hello` 之间等待 `confirm_expected_child_pid` 的有界上限。
const EXPECTED_PID_BIND_WAIT: Duration = Duration::from_millis(500);

/// 子进程完成 `Hello` 握手后的连接回调类型。
pub type ChildConnectedCb = Arc<dyn Fn(&str, u32) + Send + Sync>;

/// 子进程断开连接后的回调类型。
pub type ChildDisconnectedCb = Arc<dyn Fn(&str, u64) + Send + Sync>;

/// 服务端收到合法控制消息后的回调类型。
pub type ServerControlMsgCb = Arc<dyn Fn(&str, ProxyToParentControl) + Send + Sync>;

/// 视频队列溢出导致某窗口参考链新断裂时的回调类型：`(window_id, stream_id)`。
pub type VideoChainBrokenCb = Arc<dyn Fn(u32, u8) + Send + Sync>;

/// 按会话路由的视频参考链断裂回调类型：`(session_id, window_id, stream_id)`。
pub type SessionVideoChainBrokenCb = Arc<dyn Fn(u64, u32, u8) + Send + Sync>;

/// 服务端收到子进程事件时的回调集合。
#[derive(Default)]
pub struct IpcServerCallbacks {
    /// 子进程通过 `Hello` 握手校验并完成冷启动队列冲刷后回调 `(app_key, pid)`。
    pub on_child_connected: Option<ChildConnectedCb>,
    /// 子进程断开（EOF/错误）后回调 `(app_key, generation)`。
    pub on_child_disconnected: Option<ChildDisconnectedCb>,
    /// 子进程发来合法且通过安全门禁的控制消息后回调 `(app_key, msg)`。
    pub on_control_message: Option<ServerControlMsgCb>,
    /// 某窗口视频写队列因满载断链需要立即补发 IDR 时回调 `(window_id, stream_id)`（单会话兼容）。
    pub on_video_chain_broken: Option<VideoChainBrokenCb>,
    /// 多会话场景下某窗口视频写队列满载断链时回调 `(session_id, window_id, stream_id)`（优先于 `on_video_chain_broken`）。
    pub on_session_video_chain_broken: Option<SessionVideoChainBrokenCb>,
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

type StreamRouteTarget = (String, u32, (u16, u16));

#[derive(Default)]
struct ServerRoutingState {
    channels_by_app: HashMap<String, Arc<ChildChannel>>,
    pending_by_app: HashMap<String, PendingBuffer>,
    /// `(session_id, window_id) -> proxy_key` 路由表，隔离多设备同名窗口 ID。
    route_by_window: HashMap<(u64, u32), String>,
    /// `(session_id, stream_id) -> (proxy_key, window_id, (width, height))` 视频快路径路由表。
    route_by_stream: HashMap<(u64, u8), StreamRouteTarget>,
    /// 有界预路由视频流首帧缓存：吸收 `rc-ui-poller` 0–20ms 空窗期内早到的首帧 IDR。
    pre_route_by_stream: PreRouteBufferTable,
    /// 按 `session_id` 隔离的观看只读原子门禁表（rx 热路径持 `Arc<AtomicBool>` 零锁检查，消除输入/视频锁竞争）。
    watch_only_by_session: HashMap<u64, Arc<AtomicBool>>,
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

    /// 设置指定会话的观看只读门禁（每会话独立 `Arc<AtomicBool>`，互不影响其他并发设备）。
    pub fn set_session_watch_only(&self, session_id: u64, watch_only: bool) {
        if session_id == DEFAULT_SESSION_ID {
            self.shared.watch_only.store(watch_only, Ordering::Release);
        }
        let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        st.watch_only_by_session
            .entry(session_id)
            .or_insert_with(|| Arc::new(AtomicBool::new(watch_only)))
            .store(watch_only, Ordering::Release);
    }

    /// 清除指定会话的观看只读门禁记录（会话彻底拆除后调用；同时对已摘除的旧 `Arc<AtomicBool>` 置 `true` 实行 fail-closed）。
    pub fn clear_session_watch_only(&self, session_id: u64) {
        if session_id == DEFAULT_SESSION_ID {
            self.shared.watch_only.store(false, Ordering::Release);
        }
        let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(flag) = st.watch_only_by_session.remove(&session_id) {
            flag.store(true, Ordering::Release);
        }
        st.pre_route_by_stream.remove_session(session_id);
    }

    /// 绑定窗口路由与视频流路由（默认单会话兼容入口）。
    pub fn bind_window_route(
        &self,
        window_id: u32,
        stream_id: u8,
        app_key: &str,
        dims: (u16, u16),
    ) {
        self.bind_window_route_for_session(DEFAULT_SESSION_ID, window_id, stream_id, app_key, dims);
    }

    /// 绑定指定会话的窗口路由与视频流路由（同时原子冲刷该流预路由首帧缓存）；
    /// 若预路由期间发生参考链断裂需请求 IDR，则在释放内部锁后触发断链回调。
    pub fn bind_window_route_for_session(
        &self,
        session_id: u64,
        window_id: u32,
        stream_id: u8,
        app_key: &str,
        dims: (u16, u16),
    ) {
        let need_idr = self
            .bind_window_route_for_session_no_cb(session_id, window_id, stream_id, app_key, dims);
        if need_idr && stream_id > 0 {
            if let Some(cb) = &self.shared.callbacks.on_session_video_chain_broken {
                cb(session_id, window_id, stream_id);
            } else if let Some(cb) = &self.shared.callbacks.on_video_chain_broken {
                cb(window_id, stream_id);
            }
        }
    }

    /// 绑定窗口与流路由的无回调内核（供持外层 `Coordinator::inner` 锁的调用方使用，彻底杜绝同线程自死锁）。
    ///
    /// 返回 `true` 表示预路由期间参考链断裂，调用方应在释放外层锁后发送 `WindowRequestIdr { reason: 0 }`。
    pub(crate) fn bind_window_route_for_session_no_cb(
        &self,
        session_id: u64,
        window_id: u32,
        stream_id: u8,
        app_key: &str,
        dims: (u16, u16),
    ) -> bool {
        let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        st.route_by_window
            .insert((session_id, window_id), app_key.to_string());
        let mut replaced_sids: Vec<u8> = Vec::new();
        st.route_by_stream.retain(|&(sid, s), (_, wid, _)| {
            let drop_old = sid == session_id && *wid == window_id && s != stream_id;
            if drop_old {
                replaced_sids.push(s);
            }
            !drop_old
        });
        for old_sid in replaced_sids {
            st.pre_route_by_stream.remove(session_id, old_sid);
        }

        // 先于向 `route_by_stream` 暴露该流，在单向叶锁序 (`shared.state -> ChildChannel::queue`) 内
        // 原子冲刷预路由首帧缓存，数学上杜绝与并发实时 P 帧发生乱序。
        let mut need_idr = false;
        if stream_id > 0 {
            if let Some(pre_buf) =
                st.pre_route_by_stream
                    .take_fresh_at(session_id, stream_id, Instant::now())
            {
                if let Some(ch) = st.channels_by_app.get(app_key).cloned() {
                    need_idr = flush_pre_route_to_channel(pre_buf, &ch, window_id, dims);
                } else {
                    let pending = st.pending_by_app.entry(app_key.to_string()).or_default();
                    need_idr = flush_pre_route_to_pending(pre_buf, pending, window_id, dims);
                }
            }
            st.route_by_stream.insert(
                (session_id, stream_id),
                (app_key.to_string(), window_id, dims),
            );
        }
        need_idr
    }

    /// 解除默认单会话指定窗口及其流路由（单会话兼容入口）。
    pub fn unbind_window_route(&self, window_id: u32) {
        self.unbind_window_route_for_session(DEFAULT_SESSION_ID, window_id);
    }

    /// 解除指定会话的窗口及其流路由，并同步清理冷启动缓冲与活跃通道队列中的 `video_by_window` / `broken_windows`。
    pub fn unbind_window_route_for_session(&self, session_id: u64, window_id: u32) {
        let channel_to_clean = {
            let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            let ch = if let Some(app_key) = st.route_by_window.remove(&(session_id, window_id)) {
                if let Some(pending) = st.pending_by_app.get_mut(&app_key) {
                    pending.remove_window(window_id);
                }
                st.channels_by_app.get(&app_key).cloned()
            } else {
                None
            };
            let mut removed_sids: Vec<u8> = Vec::new();
            st.route_by_stream.retain(|&(sid, s), (_, wid, _)| {
                let drop_it = sid == session_id && *wid == window_id;
                if drop_it {
                    removed_sids.push(s);
                }
                !drop_it
            });
            for s in removed_sids {
                st.pre_route_by_stream.remove(session_id, s);
            }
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
            let mut removed_stream_keys: Vec<(u64, u8)> = Vec::new();
            st.route_by_stream.retain(|&key, (k, _, _)| {
                let keep = k != app_key;
                if !keep {
                    removed_stream_keys.push(key);
                }
                keep
            });
            for (sid, s) in removed_stream_keys {
                st.pre_route_by_stream.remove(sid, s);
            }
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
                let mut removed_stream_keys: Vec<(u64, u8)> = Vec::new();
                st.route_by_stream.retain(|&key, (k, _, _)| {
                    let keep = k != app_key;
                    if !keep {
                        removed_stream_keys.push(key);
                    }
                    keep
                });
                for (sid, s) in removed_stream_keys {
                    st.pre_route_by_stream.remove(sid, s);
                }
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
        let mut removed_stream_keys: Vec<(u64, u8)> = Vec::new();
        st.route_by_stream.retain(|&key, (k, _, _)| {
            let keep = k != app_key;
            if !keep {
                removed_stream_keys.push(key);
            }
            keep
        });
        for (sid, s) in removed_stream_keys {
            st.pre_route_by_stream.remove(sid, s);
        }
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

    /// 仅向属于指定 `session_id` 的已连接代理进程广播一条控制帧（严防跨设备串台）。
    pub fn broadcast_control_for_session(&self, session_id: u64, msg: &ParentToProxyControl) {
        let Ok(encoded) = encode_control_frame(msg) else {
            return;
        };
        let channels: Vec<Arc<ChildChannel>> = {
            let st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            st.channels_by_app
                .iter()
                .filter(|(k, _)| decode_proxy_key(k).0 == session_id)
                .map(|(_, ch)| Arc::clone(ch))
                .collect()
        };
        for ch in channels {
            let _ = ch.send_control_bytes(encoded.clone());
        }
    }

    /// 零主线程视频快路径：单次持锁同时完成 `(session_id, stream_id / window_id)` 路由查询与断链判定，
    /// 仅确认入队时才编码帧载荷，彻底避免对无路由、断链态或溢出丢弃帧做全帧编码与拷贝。
    #[allow(clippy::too_many_arguments)]
    fn forward_video_parts_internal(
        &self,
        session_id: u64,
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
                    (Some(stream_id), None) => {
                        let route_hit = st
                            .route_by_stream
                            .get(&(session_id, stream_id))
                            .filter(|(_, wid, _)| {
                                st.route_by_window.contains_key(&(session_id, *wid))
                            })
                            .cloned();
                        let Some((key, wid, route_dims)) = route_hit else {
                            // 暂存至有界预路由首帧缓存，消除 `rc-ui-poller` 0–20ms 轮询空窗期丢失唯一首帧 IDR，
                            // 同时保持返回 `NoRoute` 兼容既有契约与单测。
                            if stream_id > 0 {
                                st.pre_route_by_stream.push_at(
                                    session_id,
                                    stream_id,
                                    PreRoutePacket {
                                        codec,
                                        flags,
                                        explicit_dims,
                                        timestamp_us,
                                        data: data.to_vec(),
                                    },
                                    Instant::now(),
                                );
                            }
                            return VideoForwardOutcome::NoRoute;
                        };
                        (
                            key,
                            wid,
                            explicit_dims.unwrap_or(route_dims),
                            Some(stream_id),
                        )
                    }
                    (known_sid, Some(wid)) => {
                        let Some(key) = st.route_by_window.get(&(session_id, wid)).cloned() else {
                            return VideoForwardOutcome::NoRoute;
                        };
                        let stream_id = known_sid.or_else(|| {
                            st.route_by_stream
                                .iter()
                                .find_map(|(&(rsid, s), (_, w, _))| {
                                    (rsid == session_id && *w == wid).then_some(s)
                                })
                        });
                        (key, wid, explicit_dims.unwrap_or((0, 0)), stream_id)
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
            if let Some(stream_id) = stream_id_opt.filter(|&s| s > 0) {
                if let Some(cb) = &self.shared.callbacks.on_session_video_chain_broken {
                    cb(session_id, window_id, stream_id);
                } else if let Some(cb) = &self.shared.callbacks.on_video_chain_broken {
                    cb(window_id, stream_id);
                }
            }
        }
        outcome
    }

    /// 零主线程视频快路径：直接按 `pkt.window_id` 查找默认单会话目标子进程并推入其独立写线程。
    pub fn forward_video_packet_detailed(
        &self,
        pkt: &EncodedVideoPacket,
        known_stream_id: Option<u8>,
    ) -> VideoForwardOutcome {
        self.forward_video_packet_detailed_for_session(DEFAULT_SESSION_ID, pkt, known_stream_id)
    }

    /// 零主线程视频快路径：按 `(session_id, pkt.window_id)` 查找目标子进程并推入其独立写线程。
    pub fn forward_video_packet_detailed_for_session(
        &self,
        session_id: u64,
        pkt: &EncodedVideoPacket,
        known_stream_id: Option<u8>,
    ) -> VideoForwardOutcome {
        self.forward_video_parts_internal(
            session_id,
            known_stream_id,
            Some(pkt.window_id),
            pkt.codec,
            pkt.flags,
            Some((pkt.width, pkt.height)),
            pkt.timestamp_us,
            &pkt.data,
        )
    }

    /// 零主线程视频快路径：直接按 `pkt.window_id` 查找目标子进程并推入其独立写线程（单会话兼容入口）。
    pub fn forward_video_packet_fast(&self, pkt: &EncodedVideoPacket) -> bool {
        self.forward_video_packet_detailed(pkt, None) == VideoForwardOutcome::Forwarded
    }

    /// 直接消费核心会话回调的 [`WindowEncodedFrame`]（单会话兼容入口）。
    pub fn forward_window_frame_fast(&self, frame: WindowEncodedFrame) -> bool {
        self.forward_window_frame_fast_for_session(DEFAULT_SESSION_ID, frame)
    }

    /// 按 `session_id` 直接消费核心会话回调的 [`WindowEncodedFrame`]，单次持锁查路由并延迟编码转发至对应子进程。
    pub fn forward_window_frame_fast_for_session(
        &self,
        session_id: u64,
        frame: WindowEncodedFrame,
    ) -> bool {
        self.forward_video_parts_internal(
            session_id,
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
            st.pre_route_by_stream.clear();
            st.watch_only_by_session.clear();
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
                return expected_pid == peer_pid;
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

    let mut bound_identity: Option<(String, u64, u64, Arc<AtomicBool>)> = None;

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
                shared
                    .state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .expected_children
                    .remove(&(app_key.clone(), generation));
                break;
            };
            if configure_ipc_socket_fd(write_stream.as_raw_fd()).is_err() {
                shared
                    .state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .expected_children
                    .remove(&(app_key.clone(), generation));
                break;
            }
            // 使用内核校验的 `peer_pid`，彻底忽略子进程自报的 `Hello.pid`。
            let Ok(channel) = ChildChannel::spawn(&app_key, generation, peer_pid, write_stream)
            else {
                shared
                    .state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .expected_children
                    .remove(&(app_key.clone(), generation));
                break;
            };
            let (accepted, prev_channel, broken_streams, app_sid, session_watch_only_flag) = {
                let mut st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                // 在同一临界区内原子移交 `expected_children -> channels_by_app`，杜绝中间代次空窗被误清理。
                let auth_still_valid = !shared.require_child_auth.load(Ordering::Acquire)
                    || st
                        .expected_children
                        .remove(&(app_key.clone(), generation))
                        .is_some();
                let (app_sid, _) = decode_proxy_key(&app_key);
                if !auth_still_valid
                    || st
                        .channels_by_app
                        .get(&app_key)
                        .is_some_and(|existing| generation < existing.generation)
                {
                    (
                        false,
                        None,
                        Vec::new(),
                        app_sid,
                        Arc::new(AtomicBool::new(true)),
                    )
                } else {
                    // 关键防交错：在将 `channel` 暴露进 `channels_by_app` 之前，先在持锁临界区内
                    // 把冷启动 `pending` 完整预灌进 `channel`，彻底杜绝实时视频帧插队到冷启动 IDR 之前！
                    let broken_wids = if let Some(pending) = st.pending_by_app.remove(&app_key) {
                        channel.seed_pending_before_publish(pending)
                    } else {
                        Vec::new()
                    };
                    let broken_streams: Vec<(u64, u32, u8)> = broken_wids
                        .into_iter()
                        .filter_map(|wid| {
                            st.route_by_stream
                                .iter()
                                .find_map(|(&(rsid, stream_id), (_, w, _))| {
                                    (rsid == app_sid && *w == wid && stream_id > 0)
                                        .then_some((app_sid, wid, stream_id))
                                })
                        })
                        .collect();
                    let watch_flag = Arc::clone(
                        st.watch_only_by_session
                            .entry(app_sid)
                            .or_insert_with(|| Arc::new(AtomicBool::new(false))),
                    );
                    let prev = st
                        .channels_by_app
                        .insert(app_key.clone(), Arc::clone(&channel));
                    (true, prev, broken_streams, app_sid, watch_flag)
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
            if let Some(cb) = &shared.callbacks.on_session_video_chain_broken {
                for (rsid, wid, stream_id) in broken_streams {
                    cb(rsid, wid, stream_id);
                }
            } else if let Some(cb) = &shared.callbacks.on_video_chain_broken {
                for (_, wid, stream_id) in broken_streams {
                    cb(wid, stream_id);
                }
            }
            bound_identity = Some((
                app_key.clone(),
                generation,
                app_sid,
                session_watch_only_flag,
            ));
            if let Some(cb) = &shared.callbacks.on_child_connected {
                cb(&app_key, peer_pid);
            }
            continue;
        }

        // 红队 M-P0-3：写/交互类消息入口纯原子无锁校验 `!client_locked && !session_watch_only`（零互斥竞争）。
        if msg.is_write_or_interaction() {
            let session_watch_only = match &bound_identity {
                Some((_, _, app_sid, watch_flag)) => {
                    watch_flag.load(Ordering::Acquire)
                        || (*app_sid == DEFAULT_SESSION_ID
                            && shared.watch_only.load(Ordering::Acquire))
                }
                None => shared.watch_only.load(Ordering::Acquire),
            };
            if shared.client_locked.load(Ordering::Acquire) || session_watch_only {
                shared
                    .dropped_by_security_gate
                    .fetch_add(1, Ordering::AcqRel);
                continue;
            }
        }

        if let Some((app_key, _, _, _)) = &bound_identity {
            if let Some(cb) = &shared.callbacks.on_control_message {
                cb(app_key, msg);
            }
        }
    }

    if let Some((app_key, generation, _, _)) = bound_identity {
        let removed_ch = {
            let mut st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            let should_remove = st
                .channels_by_app
                .get(&app_key)
                .is_some_and(|cur| cur.generation == generation);
            if should_remove {
                st.channels_by_app.remove(&app_key)
            } else {
                None
            }
        };
        if let Some(ch) = removed_ch {
            ch.close();
        }
        if let Some(cb) = &shared.callbacks.on_child_disconnected {
            cb(&app_key, generation);
        }
    }
    let _ = read_stream.shutdown(std::net::Shutdown::Both);
}
