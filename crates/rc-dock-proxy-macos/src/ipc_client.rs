//! `--dock-proxy` 子进程侧 UDS IPC 客户端（自动附带 `FD_CLOEXEC`、`Hello` 令牌/版本/SHA 握手与双层防丢键写队列）。

use std::collections::{HashMap, VecDeque};
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::ipc::{configure_ipc_socket_fd, read_next_frame, write_all_framed};
use crate::ipc_proto::{
    decode_control_payload, decode_video_payload, encode_control_frame, EncodedVideoPacket,
    ParentToProxyControl, ProxyInputPayload, ProxyToParentControl, CONTROL_FRAME_KIND,
    IPC_PROTOCOL_VERSION, MAX_CHILD_READ_BYTES, VIDEO_FRAME_KIND,
};
use crate::ipc_security::RC_DOCK_PROXY_AUTH_TOKEN_ENV;

/// 高优先可靠控制队列上限（极端失控场景下保护内存，但远大于普通交互峰值且永不被鼠标移动挤占）。
pub const HIGH_PRIORITY_QUEUE_CAP: usize = 4096;

/// 子进程双层出站写队列：
/// - 高优先可靠控制层（`Hello` / `Key` / `MouseButton` / `Close` / `RequestIdr` / `IdrDecoded` /
///   `FocusWindow` / `BeforePasteShortcut` / `WillTerminate` 等，绝不因高频鼠标/滚轮洪峰丢弃）；
/// - 可合并指针层（每 `window_id` 仅保留最新 `MouseMove` 坐标与累加 `MouseWheelPixel` 像素增量）。
#[derive(Debug, Default)]
pub struct ClientTxQueue {
    high_priority: VecDeque<Vec<u8>>,
    pending_mouse_move: HashMap<u32, (u16, u16)>,
    mouse_move_order: VecDeque<u32>,
    pending_wheel_pixel: HashMap<u32, (i32, i32)>,
    wheel_pixel_order: VecDeque<u32>,
    draining: bool,
    in_flight_high_priority: bool,
    tx_exited: bool,
    closed: bool,
}

impl ClientTxQueue {
    /// 新建空双层写队列。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 按消息语义推入高优先可靠队列或可合并指针队列。
    pub fn push_control(&mut self, msg: &ProxyToParentControl) -> bool {
        if self.closed || self.draining {
            return false;
        }
        match msg {
            ProxyToParentControl::Input {
                window_id,
                event: ProxyInputPayload::MouseMove { x, y },
            } => {
                if !self.pending_mouse_move.contains_key(window_id) {
                    self.mouse_move_order.push_back(*window_id);
                }
                self.pending_mouse_move.insert(*window_id, (*x, *y));
                true
            }
            ProxyToParentControl::Input {
                window_id,
                event: ProxyInputPayload::MouseWheelPixel { dx, dy },
            } => {
                if *dx == 0 && *dy == 0 {
                    return true;
                }
                if let Some((acc_dx, acc_dy)) = self.pending_wheel_pixel.get_mut(window_id) {
                    *acc_dx = acc_dx.saturating_add(i32::from(*dx));
                    *acc_dy = acc_dy.saturating_add(i32::from(*dy));
                } else {
                    self.wheel_pixel_order.push_back(*window_id);
                    self.pending_wheel_pixel
                        .insert(*window_id, (i32::from(*dx), i32::from(*dy)));
                }
                true
            }
            other => {
                // 若收到指针离窗信号 `Sync`，先丢弃该窗尚未写出的旧 `MouseMove` 并清理顺序队列，避免离窗后旧坐标乱序补发。
                if let ProxyToParentControl::Input {
                    window_id,
                    event: ProxyInputPayload::Sync,
                } = other
                {
                    self.pending_mouse_move.remove(window_id);
                    self.mouse_move_order.retain(|&wid| wid != *window_id);
                }
                // 若点击/滚轮/按键/拖放/聚焦前该窗口有尚未写出的最新鼠标坐标或像素滚轮，
                // 在保证为本条高优先控制帧预留至少 1 个空槽的前提下先冲刷进高优先层以保证落点与因果顺序精确。
                let flush_move_wid = match other {
                    ProxyToParentControl::Input {
                        window_id,
                        event:
                            ProxyInputPayload::MouseButton { .. }
                            | ProxyInputPayload::MouseWheel { .. }
                            | ProxyInputPayload::Key { .. },
                    }
                    | ProxyToParentControl::FileDrop { window_id, .. }
                    | ProxyToParentControl::FocusWindow { window_id } => Some(*window_id),
                    _ => None,
                };
                if let Some(wid) = flush_move_wid {
                    self.flush_mouse_move_for_window(wid);
                }
                let flush_wheel_wid = match other {
                    ProxyToParentControl::Input {
                        window_id,
                        event: ProxyInputPayload::Key { .. } | ProxyInputPayload::MouseButton { .. },
                    } => Some(*window_id),
                    _ => None,
                };
                if let Some(wid) = flush_wheel_wid {
                    self.flush_wheel_pixel_for_window(wid);
                }
                let Ok(encoded) = encode_control_frame(other) else {
                    return false;
                };
                self.push_high_priority_bytes(encoded)
            }
        }
    }

    /// 直接推入已编码高优先帧（用于首帧 `Hello` 保证严格排在队首）。
    pub fn push_high_priority_bytes(&mut self, bytes: Vec<u8>) -> bool {
        if self.closed || self.draining || self.high_priority.len() >= HIGH_PRIORITY_QUEUE_CAP {
            return false;
        }
        self.high_priority.push_back(bytes);
        true
    }

    fn flush_mouse_move_for_window(&mut self, window_id: u32) {
        if self.high_priority.len() + 1 >= HIGH_PRIORITY_QUEUE_CAP {
            return;
        }
        if let Some((x, y)) = self.pending_mouse_move.remove(&window_id) {
            self.mouse_move_order.retain(|&wid| wid != window_id);
            let mv = ProxyToParentControl::Input {
                window_id,
                event: ProxyInputPayload::MouseMove { x, y },
            };
            if let Ok(encoded) = encode_control_frame(&mv) {
                self.high_priority.push_back(encoded);
            }
        }
    }

    fn flush_wheel_pixel_for_window(&mut self, window_id: u32) {
        while self.high_priority.len() + 1 < HIGH_PRIORITY_QUEUE_CAP {
            let Some((acc_dx, acc_dy)) = self.pending_wheel_pixel.remove(&window_id) else {
                self.wheel_pixel_order.retain(|&wid| wid != window_id);
                return;
            };
            if acc_dx == 0 && acc_dy == 0 {
                self.wheel_pixel_order.retain(|&wid| wid != window_id);
                return;
            }
            let step_dx = acc_dx.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
            let step_dy = acc_dy.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
            let rem_dx = acc_dx - i32::from(step_dx);
            let rem_dy = acc_dy - i32::from(step_dy);
            let msg = ProxyToParentControl::Input {
                window_id,
                event: ProxyInputPayload::MouseWheelPixel {
                    dx: step_dx,
                    dy: step_dy,
                },
            };
            if let Ok(encoded) = encode_control_frame(&msg) {
                self.high_priority.push_back(encoded);
            }
            if rem_dx != 0 || rem_dy != 0 {
                self.pending_wheel_pixel.insert(window_id, (rem_dx, rem_dy));
            } else {
                self.wheel_pixel_order.retain(|&wid| wid != window_id);
                return;
            }
        }
    }

    /// 当前是否有待写出消息。
    #[must_use]
    pub fn has_pending(&self) -> bool {
        !self.high_priority.is_empty()
            || !self.pending_mouse_move.is_empty()
            || !self.pending_wheel_pixel.is_empty()
    }

    /// 返回当前高优先可靠控制队列积压数。
    #[must_use]
    pub fn high_priority_len(&self) -> usize {
        self.high_priority.len()
    }

    /// 返回当前待发合并 `MouseMove` 窗口数。
    #[must_use]
    pub fn pending_mouse_move_len(&self) -> usize {
        self.pending_mouse_move.len()
    }

    /// 返回当前待发合并 `MouseWheelPixel` 窗口数。
    #[must_use]
    pub fn pending_wheel_pixel_len(&self) -> usize {
        self.pending_wheel_pixel.len()
    }

    /// 按「高优先可靠控制绝对优先 -> 最新鼠标移动 -> 累加像素滚轮」取出下一帧待写出字节。
    pub fn pop_next(&mut self) -> Option<Vec<u8>> {
        self.pop_next_with_priority().map(|(bytes, _)| bytes)
    }

    /// 内部取帧：返回 `(已编码帧字节, 是否为高优先可靠控制帧)`。
    fn pop_next_with_priority(&mut self) -> Option<(Vec<u8>, bool)> {
        if let Some(bytes) = self.high_priority.pop_front() {
            return Some((bytes, true));
        }
        while let Some(wid) = self.mouse_move_order.pop_front() {
            if let Some((x, y)) = self.pending_mouse_move.remove(&wid) {
                let msg = ProxyToParentControl::Input {
                    window_id: wid,
                    event: ProxyInputPayload::MouseMove { x, y },
                };
                if let Ok(encoded) = encode_control_frame(&msg) {
                    return Some((encoded, false));
                }
            }
        }
        while let Some(wid) = self.wheel_pixel_order.pop_front() {
            if let Some((acc_dx, acc_dy)) = self.pending_wheel_pixel.remove(&wid) {
                if acc_dx == 0 && acc_dy == 0 {
                    continue;
                }
                let step_dx = acc_dx.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
                let step_dy = acc_dy.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
                let rem_dx = acc_dx - i32::from(step_dx);
                let rem_dy = acc_dy - i32::from(step_dy);
                if rem_dx != 0 || rem_dy != 0 {
                    self.pending_wheel_pixel.insert(wid, (rem_dx, rem_dy));
                    self.wheel_pixel_order.push_back(wid);
                }
                let msg = ProxyToParentControl::Input {
                    window_id: wid,
                    event: ProxyInputPayload::MouseWheelPixel {
                        dx: step_dx,
                        dy: step_dy,
                    },
                };
                if let Ok(encoded) = encode_control_frame(&msg) {
                    return Some((encoded, false));
                }
            }
        }
        None
    }

    /// 标记进入退出排空模式：拒绝新消息入队，保留既有 `high_priority` 队列等待写线程排空。
    pub fn begin_drain(&mut self) {
        self.draining = true;
        self.pending_mouse_move.clear();
        self.mouse_move_order.clear();
        self.pending_wheel_pixel.clear();
        self.wheel_pixel_order.clear();
    }

    /// 高优先可靠控制队列是否已完全排空（且无正在 `write_all` 的在途高优先帧）。
    #[must_use]
    pub fn is_high_priority_drained(&self) -> bool {
        self.high_priority.is_empty() && !self.in_flight_high_priority
    }

    /// 关闭队列并清空全部挂起帧。
    pub fn close(&mut self) {
        self.closed = true;
        self.draining = true;
        self.high_priority.clear();
        self.pending_mouse_move.clear();
        self.mouse_move_order.clear();
        self.pending_wheel_pixel.clear();
        self.wheel_pixel_order.clear();
    }
}

/// 代理子进程收到视频帧时的回调类型。
pub type ClientVideoPacketCb = Arc<dyn Fn(EncodedVideoPacket) + Send + Sync>;

/// 代理子进程收到父进程控制消息时的回调类型。
pub type ClientControlMsgCb = Arc<dyn Fn(ParentToProxyControl) + Send + Sync>;

/// 代理子进程连接断开时的回调类型。
pub type ClientDisconnectedCb = Arc<dyn Fn() + Send + Sync>;

/// 代理子进程（`--dock-proxy`）侧 UDS IPC 客户端回调集合。
#[derive(Default)]
pub struct IpcClientCallbacks {
    /// 收到二进制视频快路径帧时回调（直接在读线程触发，无主线程跳转）。
    pub on_video_packet: Option<ClientVideoPacketCb>,
    /// 收到父进程下发的控制消息时回调。
    pub on_control_message: Option<ClientControlMsgCb>,
    /// 与父进程连接断开（EOF / 错误）时回调。
    pub on_disconnected: Option<ClientDisconnectedCb>,
}

/// 代理子进程（`--dock-proxy`）侧 UDS 客户端。
pub struct DockProxyIpcClient {
    tx_queue: Arc<(Mutex<ClientTxQueue>, Condvar)>,
    shutdown_stream: Mutex<Option<UnixStream>>,
    stopped: Arc<AtomicBool>,
    raw_fd: RawFd,
}

impl DockProxyIpcClient {
    /// 连接到父进程 UDS 套接字，强制置 `FD_CLOEXEC`，自动从环境变量 `RC_DOCK_PROXY_AUTH_TOKEN`
    /// 读取认证令牌并立即发送 `Hello` 握手帧。
    pub fn connect(
        socket_path: &Path,
        app_key: String,
        generation: u64,
        parent_exe_sha256: String,
        callbacks: IpcClientCallbacks,
    ) -> io::Result<Self> {
        let auth_token = std::env::var(RC_DOCK_PROXY_AUTH_TOKEN_ENV).unwrap_or_default();
        Self::connect_with_options(
            socket_path,
            app_key,
            generation,
            IPC_PROTOCOL_VERSION,
            parent_exe_sha256,
            auth_token,
            callbacks,
        )
    }

    /// 显式指定认证令牌连接父进程（供并行集成测试免环境变量竞争使用）。
    pub fn connect_with_auth_token(
        socket_path: &Path,
        app_key: String,
        generation: u64,
        parent_exe_sha256: String,
        auth_token: String,
        callbacks: IpcClientCallbacks,
    ) -> io::Result<Self> {
        Self::connect_with_options(
            socket_path,
            app_key,
            generation,
            IPC_PROTOCOL_VERSION,
            parent_exe_sha256,
            auth_token,
            callbacks,
        )
    }

    /// 指定协议版本连接父进程（供集成测试验证版本不匹配拒连）。
    pub fn connect_with_protocol_version(
        socket_path: &Path,
        app_key: String,
        generation: u64,
        ipc_protocol_version: u32,
        parent_exe_sha256: String,
        callbacks: IpcClientCallbacks,
    ) -> io::Result<Self> {
        let auth_token = std::env::var(RC_DOCK_PROXY_AUTH_TOKEN_ENV).unwrap_or_default();
        Self::connect_with_options(
            socket_path,
            app_key,
            generation,
            ipc_protocol_version,
            parent_exe_sha256,
            auth_token,
            callbacks,
        )
    }

    /// 全参数连接入口（支持显式协议版本与 256-bit 认证令牌）。
    pub fn connect_with_options(
        socket_path: &Path,
        app_key: String,
        generation: u64,
        ipc_protocol_version: u32,
        parent_exe_sha256: String,
        auth_token: String,
        callbacks: IpcClientCallbacks,
    ) -> io::Result<Self> {
        let mut read_stream = UnixStream::connect(socket_path)?;
        let raw_fd = read_stream.as_raw_fd();
        configure_ipc_socket_fd(raw_fd)?;
        let mut write_stream = read_stream.try_clone()?;
        configure_ipc_socket_fd(write_stream.as_raw_fd())?;
        let shutdown_clone = read_stream.try_clone()?;
        configure_ipc_socket_fd(shutdown_clone.as_raw_fd())?;

        let tx_queue = Arc::new((Mutex::new(ClientTxQueue::new()), Condvar::new()));
        let stopped = Arc::new(AtomicBool::new(false));

        // 写线程启动前压入 `Hello`，确保其严格早于所有后续输入/控制消息发出。
        let hello = ProxyToParentControl::Hello {
            app_key,
            generation,
            pid: std::process::id(),
            ipc_protocol_version,
            parent_exe_sha256,
            auth_token,
        };
        let hello_bytes = encode_control_frame(&hello)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        {
            let (lock, _) = &*tx_queue;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            let _ = guard.push_high_priority_bytes(hello_bytes);
        }

        let tx_for_thread = Arc::clone(&tx_queue);
        let stopped_w = Arc::clone(&stopped);
        let _tx_handle = thread::Builder::new()
            .name("rc-dock-client-tx".to_string())
            .spawn(move || {
                let (lock, cvar) = &*tx_for_thread;
                loop {
                    let (bytes, was_hp) = {
                        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                        while !guard.has_pending() && !guard.closed {
                            if guard.draining && guard.is_high_priority_drained() {
                                cvar.notify_all();
                            }
                            guard = cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
                        }
                        if guard.closed {
                            break;
                        }
                        let Some((frame, is_hp)) = guard.pop_next_with_priority() else {
                            continue;
                        };
                        if is_hp {
                            guard.in_flight_high_priority = true;
                        }
                        (frame, is_hp)
                    };
                    let write_res = write_all_framed(&mut write_stream, &bytes);
                    if was_hp {
                        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                        guard.in_flight_high_priority = false;
                        if guard.draining && guard.high_priority.is_empty() {
                            cvar.notify_all();
                        }
                    }
                    if write_res.is_err() {
                        break;
                    }
                }
                {
                    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                    guard.in_flight_high_priority = false;
                    guard.tx_exited = true;
                    cvar.notify_all();
                }
                let _ = write_stream.shutdown(std::net::Shutdown::Both);
                let _ = stopped_w.load(Ordering::Acquire);
            })?;

        let stopped_r = Arc::clone(&stopped);
        let _rx_handle = thread::Builder::new()
            .name("rc-dock-client-rx".to_string())
            .spawn(move || {
                while !stopped_r.load(Ordering::Acquire) {
                    let Ok((kind, payload)) =
                        read_next_frame(&mut read_stream, MAX_CHILD_READ_BYTES)
                    else {
                        break;
                    };
                    if kind == VIDEO_FRAME_KIND {
                        if let Some(pkt) = decode_video_payload(&payload) {
                            if let Some(cb) = &callbacks.on_video_packet {
                                cb(pkt);
                            }
                        }
                    } else if kind == CONTROL_FRAME_KIND {
                        if let Ok(msg) = decode_control_payload::<ParentToProxyControl>(&payload) {
                            if let Some(cb) = &callbacks.on_control_message {
                                #[cfg(target_os = "macos")]
                                objc2::rc::autoreleasepool(|_| {
                                    cb(msg);
                                });
                                #[cfg(not(target_os = "macos"))]
                                cb(msg);
                            }
                        }
                    }
                }
                let _ = read_stream.shutdown(std::net::Shutdown::Both);
                if !stopped_r.load(Ordering::Acquire) {
                    if let Some(cb) = &callbacks.on_disconnected {
                        cb();
                    }
                }
            })
            .inspect_err(|_err| {
                stopped.store(true, Ordering::Release);
                {
                    let (lock, cvar) = &*tx_queue;
                    lock.lock().unwrap_or_else(|e| e.into_inner()).close();
                    cvar.notify_all();
                }
                let _ = shutdown_clone.shutdown(std::net::Shutdown::Both);
            })?;

        Ok(Self {
            tx_queue,
            shutdown_stream: Mutex::new(Some(shutdown_clone)),
            stopped,
            raw_fd,
        })
    }

    /// 返回客户端原始套接字 fd（供单测验证 `FD_CLOEXEC`）。
    #[must_use]
    pub const fn raw_fd(&self) -> RawFd {
        self.raw_fd
    }

    /// 异步发送控制消息给父进程（高优先可靠层永不被鼠标移动洪峰挤占；指针移动/像素滚轮自动合并）。
    pub fn send_control(&self, msg: &ProxyToParentControl) -> bool {
        if self.stopped.load(Ordering::Acquire) {
            return false;
        }
        let (lock, cvar) = &*self.tx_queue;
        let ok = {
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            guard.push_control(msg)
        };
        if ok {
            cvar.notify_one();
        }
        ok
    }

    /// 退出前有界排空高优先可靠控制队列（如 `DetachWindow` / `WillTerminate`），随后调用 [`Self::stop`] 断开连接。
    ///
    /// 置 `draining = true` 拒绝新消息入队（不清空既有 `high_priority` 队列），唤醒 `rc-dock-client-tx`
    /// 并在条件变量上最多等待 `timeout` 直至所有高优先控制帧写入套接字完成。
    pub fn flush_and_stop(&self, timeout: Duration) {
        if self.stopped.load(Ordering::Acquire) {
            return;
        }
        let deadline = Instant::now() + timeout;
        let (lock, cvar) = &*self.tx_queue;
        {
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            guard.begin_drain();
            cvar.notify_all();
            while !guard.is_high_priority_drained() && !guard.closed && !guard.tx_exited {
                let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                    break;
                };
                if remaining.is_zero() {
                    break;
                }
                let (next_guard, wait_res) = cvar
                    .wait_timeout(guard, remaining)
                    .unwrap_or_else(|e| e.into_inner());
                guard = next_guard;
                if wait_res.timed_out() {
                    break;
                }
            }
        }
        self.stop();
    }

    /// 主动断开与父进程的连接并停止收发线程。
    pub fn stop(&self) {
        if self.stopped.swap(true, Ordering::AcqRel) {
            return;
        }
        let (lock, cvar) = &*self.tx_queue;
        {
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            guard.close();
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

impl Drop for DockProxyIpcClient {
    fn drop(&mut self) {
        self.stop();
    }
}
