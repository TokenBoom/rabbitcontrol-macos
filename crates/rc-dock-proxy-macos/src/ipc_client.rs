//! `--dock-proxy` 子进程侧 UDS IPC 客户端（自动附带 `FD_CLOEXEC` 与 `Hello` 版本/SHA 握手）。

use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;

use crate::ipc::{configure_ipc_socket_fd, read_next_frame, write_all_framed};
use crate::ipc_proto::{
    decode_control_payload, decode_video_payload, encode_control_frame, EncodedVideoPacket,
    ParentToProxyControl, ProxyToParentControl, CONTROL_FRAME_KIND, IPC_PROTOCOL_VERSION,
    MAX_CHILD_READ_BYTES, VIDEO_FRAME_KIND,
};

const CLIENT_WRITE_QUEUE_CAP: usize = 512;

enum ClientOutgoingFrame {
    Control(Vec<u8>),
    Shutdown,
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
    tx: mpsc::SyncSender<ClientOutgoingFrame>,
    shutdown_stream: Mutex<Option<UnixStream>>,
    stopped: Arc<AtomicBool>,
    raw_fd: RawFd,
}

impl DockProxyIpcClient {
    /// 连接到父进程 UDS 套接字，强制置 `FD_CLOEXEC` 并立即发送带版本与 SHA 校验的 `Hello` 帧。
    pub fn connect(
        socket_path: &Path,
        app_key: String,
        generation: u64,
        parent_exe_sha256: String,
        callbacks: IpcClientCallbacks,
    ) -> io::Result<Self> {
        Self::connect_with_protocol_version(
            socket_path,
            app_key,
            generation,
            IPC_PROTOCOL_VERSION,
            parent_exe_sha256,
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
        let mut read_stream = UnixStream::connect(socket_path)?;
        let raw_fd = read_stream.as_raw_fd();
        configure_ipc_socket_fd(raw_fd)?;
        let mut write_stream = read_stream.try_clone()?;
        configure_ipc_socket_fd(write_stream.as_raw_fd())?;
        let shutdown_clone = read_stream.try_clone()?;
        configure_ipc_socket_fd(shutdown_clone.as_raw_fd())?;

        let (tx, rx) = mpsc::sync_channel::<ClientOutgoingFrame>(CLIENT_WRITE_QUEUE_CAP);
        let stopped = Arc::new(AtomicBool::new(false));

        // 写线程：保证 `Hello` 严格早于所有后续输入/控制消息发出。
        let hello = ProxyToParentControl::Hello {
            app_key,
            generation,
            pid: std::process::id(),
            ipc_protocol_version,
            parent_exe_sha256,
        };
        let hello_bytes = encode_control_frame(&hello)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let _ = tx.try_send(ClientOutgoingFrame::Control(hello_bytes));

        let stopped_w = Arc::clone(&stopped);
        let _ = thread::Builder::new()
            .name("rc-dock-client-tx".to_string())
            .spawn(move || {
                while let Ok(item) = rx.recv() {
                    let bytes = match item {
                        ClientOutgoingFrame::Control(b) => b,
                        ClientOutgoingFrame::Shutdown => break,
                    };
                    if write_all_framed(&mut write_stream, &bytes).is_err() {
                        break;
                    }
                }
                let _ = write_stream.shutdown(std::net::Shutdown::Both);
                let _ = stopped_w.load(Ordering::Acquire);
            });

        let stopped_r = Arc::clone(&stopped);
        let _ = thread::Builder::new()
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
            });

        Ok(Self {
            tx,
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

    /// 异步发送控制消息给父进程。
    pub fn send_control(&self, msg: &ProxyToParentControl) -> bool {
        if self.stopped.load(Ordering::Acquire) {
            return false;
        }
        let Ok(encoded) = encode_control_frame(msg) else {
            return false;
        };
        self.tx
            .try_send(ClientOutgoingFrame::Control(encoded))
            .is_ok()
    }

    /// 主动断开与父进程的连接并停止收发线程。
    pub fn stop(&self) {
        if self.stopped.swap(true, Ordering::AcqRel) {
            return;
        }
        let _ = self.tx.try_send(ClientOutgoingFrame::Shutdown);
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
