//! macOS 后台服务代理模式下的跨进程 [`SessionSignalingProxy`] 实现。
//!
//! 当 GUI 进程通过 `rc-host-agent` 维护信令长连接（`UiSessionConfig.signal_client == None`）时，
//! 本代理经本地受权 UDS IPC 转发：
//! - `is_proxy_active`（短超时 300ms 查询，失败回退检查本机出站代理配置）；
//! - `probe_tcp_external_addr` 与 `exchange_tcp_punch_coord`（在调用线程上以 25ms 可中断切片等待
//!   UDS 响应，零额外线程，取消时立即关闭 Socket 返回）；
//! - `request_relay`（运行期 P2P→Relay 降级令牌续签）；
//! - `send_connect_cancel`（有界并发的非阻塞后台单次尽力投递，绝不阻塞退出路径且绝不重试）。

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use crate::config_paths;
use crate::debug_log::P2pFailCause;
use crate::net_iface::LocalInterface;
use crate::proxy;
use crate::session_bridge::SessionSignalingProxy;
use crate::signal_client::{ConnectGrant, TcpPunchCoordIncoming};
use crate::tcp_p2p::{TcpProbeError, TcpProbeOutcome};

use super::{IpcClient, ServiceRequest, ServiceResponse};

const PROXY_ACTIVE_QUERY_TIMEOUT: Duration = Duration::from_millis(300);
const CANCEL_CONNECT_IPC_TIMEOUT: Duration = Duration::from_millis(250);
const MAX_INFLIGHT_CANCEL_IPC: usize = 8;
const MAX_TCP_PROBE_IPC_MS: u64 = 4_000;
const MAX_TCP_COORD_IPC_MS: u64 = 5_000;
const MAX_RELAY_RENEW_IPC_MS: u64 = 10_000;

static INFLIGHT_CANCEL_IPC: AtomicUsize = AtomicUsize::new(0);

struct CancelInflightGuard;
impl Drop for CancelInflightGuard {
    fn drop(&mut self) {
        INFLIGHT_CANCEL_IPC.fetch_sub(1, Ordering::AcqRel);
    }
}

fn try_reserve_cancel_ipc_slot() -> Option<CancelInflightGuard> {
    let mut cur = INFLIGHT_CANCEL_IPC.load(Ordering::Acquire);
    loop {
        if cur >= MAX_INFLIGHT_CANCEL_IPC {
            return None;
        }
        match INFLIGHT_CANCEL_IPC.compare_exchange_weak(
            cur,
            cur + 1,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => return Some(CancelInflightGuard),
            Err(observed) => cur = observed,
        }
    }
}

fn duration_to_clamped_ms(timeout: Duration, min_ms: u64, max_ms: u64) -> u64 {
    u64::try_from(timeout.as_millis())
        .unwrap_or(u64::MAX)
        .clamp(min_ms, max_ms)
}

/// 通过 `rc-host-agent` 本地 UDS IPC 代理信令能力的跨进程桥接实现。
#[derive(Clone, Debug)]
pub struct AgentIpcSignalingProxy {
    socket_path: Option<PathBuf>,
    secret_path: Option<PathBuf>,
}

impl AgentIpcSignalingProxy {
    /// 构造默认指向当前配置目录下 `rc-host-agent` UDS 的代理句柄。
    pub fn default_agent() -> Self {
        Self {
            socket_path: None,
            secret_path: None,
        }
    }

    /// 构造指向显式 `(socket_path, secret_path)` 的代理句柄（供集成测试直连内存/临时 `IpcServer`）。
    pub fn with_paths(socket_path: PathBuf, secret_path: PathBuf) -> Self {
        Self {
            socket_path: Some(socket_path),
            secret_path: Some(secret_path),
        }
    }

    fn resolve_paths(&self) -> (PathBuf, PathBuf) {
        let sock = self
            .socket_path
            .clone()
            .unwrap_or_else(config_paths::agent_socket_path);
        let secret = self
            .secret_path
            .clone()
            .unwrap_or_else(config_paths::ipc_secret_path);
        (sock, secret)
    }

    fn call_cancellable(
        &self,
        req: ServiceRequest,
        ipc_timeout: Duration,
        cancel: &AtomicBool,
    ) -> Result<ServiceResponse, String> {
        let (sock, secret) = self.resolve_paths();
        IpcClient::call_cancellable(&sock, &secret, req, ipc_timeout, cancel)
    }
}

impl SessionSignalingProxy for AgentIpcSignalingProxy {
    fn is_proxy_active(&self) -> bool {
        let (sock, secret) = self.resolve_paths();
        match IpcClient::call(
            &sock,
            &secret,
            ServiceRequest::GetSignalProxyActive,
            PROXY_ACTIVE_QUERY_TIMEOUT,
        ) {
            Ok(ServiceResponse::SignalProxyActive { active }) => active,
            _ => proxy::resolve_effective_proxy(&proxy::active_proxy_config())
                .ok()
                .flatten()
                .is_some(),
        }
    }

    fn probe_tcp_external_addr(
        &self,
        outbound_iface: Option<&LocalInterface>,
        timeout: Duration,
        cancel: &AtomicBool,
    ) -> Result<TcpProbeOutcome, TcpProbeError> {
        if cancel.load(Ordering::Acquire) {
            return Err(TcpProbeError {
                cause: P2pFailCause::CancelledByUser,
                message: "TcpProbe 已取消".to_string(),
            });
        }
        if timeout.is_zero() {
            return Err(TcpProbeError {
                cause: P2pFailCause::TcpProbeFailed,
                message: "TcpProbe 预算耗尽".to_string(),
            });
        }
        let timeout_ms = duration_to_clamped_ms(timeout, 200, MAX_TCP_PROBE_IPC_MS);
        let ipc_timeout = Duration::from_millis(timeout_ms) + Duration::from_millis(600);
        let req = ServiceRequest::ProbeTcpExternalAddr {
            outbound_iface: outbound_iface.cloned(),
            timeout_ms,
        };
        match self.call_cancellable(req, ipc_timeout, cancel) {
            Ok(ServiceResponse::TcpProbeResult {
                outcome: Some(out), ..
            }) => Ok(out),
            Ok(ServiceResponse::TcpProbeResult {
                error: Some(err), ..
            }) => Err(err),
            Ok(ServiceResponse::Error { message }) => Err(TcpProbeError {
                cause: P2pFailCause::TcpProbeFailed,
                message,
            }),
            Ok(other) => Err(TcpProbeError {
                cause: P2pFailCause::TcpProbeFailed,
                message: format!("后台服务返回异常 TcpProbe 应答: {other:?}"),
            }),
            Err(message) => Err(TcpProbeError {
                cause: if cancel.load(Ordering::Acquire) {
                    P2pFailCause::CancelledByUser
                } else {
                    P2pFailCause::TcpProbeFailed
                },
                message,
            }),
        }
    }

    fn exchange_tcp_punch_coord(
        &self,
        target_id: &str,
        session_id: &str,
        public_tcp_addrs: Vec<String>,
        lan_tcp_addrs: Vec<String>,
        nonce: Option<&str>,
        timeout: Duration,
        cancel: &AtomicBool,
    ) -> Result<TcpPunchCoordIncoming, String> {
        if cancel.load(Ordering::Acquire) {
            return Err("TCP P2P 协调已取消".to_string());
        }
        if timeout.is_zero() {
            return Err("等待服务端 tcp_punch_coord 超时".to_string());
        }
        let timeout_ms = duration_to_clamped_ms(timeout, 200, MAX_TCP_COORD_IPC_MS);
        let ipc_timeout = Duration::from_millis(timeout_ms) + Duration::from_millis(800);
        let req = ServiceRequest::ExchangeTcpPunchCoord {
            target_id: target_id.to_string(),
            session_id: session_id.to_string(),
            public_tcp_addrs,
            lan_tcp_addrs,
            nonce: nonce.map(str::to_string),
            timeout_ms,
        };
        match self.call_cancellable(req, ipc_timeout, cancel)? {
            ServiceResponse::TcpPunchCoord(coord) => Ok(*coord),
            ServiceResponse::Error { message } => Err(message),
            other => Err(format!("后台服务返回异常 TCP 打洞协调应答: {other:?}")),
        }
    }

    fn request_relay(&self, target_id: &str, timeout: Duration) -> Result<ConnectGrant, String> {
        if timeout.is_zero() {
            return Err("续签中继令牌超时".to_string());
        }
        let timeout_ms = duration_to_clamped_ms(timeout, 500, MAX_RELAY_RENEW_IPC_MS);
        let ipc_timeout = Duration::from_millis(timeout_ms) + Duration::from_secs(2);
        let (sock, secret) = self.resolve_paths();
        let req = ServiceRequest::RequestConnect {
            target_id: target_id.to_string(),
            timeout_ms,
            force_relay: true,
            takeover: false,
            connection_mode: Some("tcp_relay".to_string()),
        };
        match IpcClient::call(&sock, &secret, req, ipc_timeout)? {
            resp @ (ServiceResponse::ConnectGrant(_) | ServiceResponse::ConnectGrantEx { .. }) => {
                resp.into_connect_grant()
                    .ok_or_else(|| "解析续签中继应答失败".to_string())
            }
            ServiceResponse::Error { message } => Err(message),
            other => Err(format!("后台服务返回异常中继续签应答: {other:?}")),
        }
    }

    fn send_connect_cancel(&self, session_id: &str, target_id: Option<String>) {
        let sid = session_id.trim();
        if sid.is_empty() {
            return;
        }
        let (sock, secret) = self.resolve_paths();
        let req = ServiceRequest::CancelConnect {
            session_id: sid.to_string(),
            target_id: target_id
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
        };
        // 有界并发的单次非阻塞尽力投递，绝不阻塞会话退出路径且绝不重试或积累无限后台线程。
        let Some(slot_guard) = try_reserve_cancel_ipc_slot() else {
            return;
        };
        let _ = thread::Builder::new()
            .name("rc-sig-cancel-ipc".to_string())
            .spawn(move || {
                let _guard = slot_guard;
                let _ = IpcClient::call(&sock, &secret, req, CANCEL_CONNECT_IPC_TIMEOUT);
            });
    }
}
