//! macOS 桌面后台服务（`rc-daemon` / `rc-host-agent`）共存协同客户端。
//!
//! 直接复用既有 `daemon.sock`（单点 Refresh Token 轮换）与 `agent.sock`（单信令长连接与跨进程 P2P UDP 租约），
//! 彻底消除 CLI 与桌面端之间的令牌重放吊销、信令互踢与 UDP 探测端口冲突；未安装后台服务时平滑回退独立配置。

use std::collections::HashMap;
use std::io::Read;
#[cfg(unix)]
use std::io::{BufRead, BufReader, Write};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use rc_client_core::auth_client::{
    load_auth_session, AuthClientError, AuthHttpClient, StoredAuthSession,
};
use rc_client_core::cert_manager::CertManager;
use rc_client_core::config_paths;
use rc_client_core::server_config::{self, ServerConfig, ServerConnectionState};
use rc_client_core::session_bridge::SessionMtlsBundle;
use rc_client_core::signal_client::ConnectGrant;
use rc_ctl_core::error::{CtlError, CtlErrorCode};
use rc_ctl_core::hooks::{ConnectGrantRequest, DeviceSummary, ResolvedConnectTarget};
use rc_session::auth::OwnerTicketSigner;
use serde::{Deserialize, Serialize};

const DESKTOP_IPC_MAX_LINE_BYTES: usize = 256 * 1024;
const UDP_LEASE_TTL_MS: u64 = 30_000;
const UDP_LEASE_RENEW_INTERVAL: Duration = Duration::from_secs(10);

type LeaseStopSignal = Arc<(Mutex<bool>, Condvar)>;

static UDP_LEASE_RENEWERS: OnceLock<Mutex<HashMap<u64, LeaseStopSignal>>> = OnceLock::new();

fn lease_renewers() -> &'static Mutex<HashMap<u64, LeaseStopSignal>> {
    UDP_LEASE_RENEWERS.get_or_init(|| Mutex::new(HashMap::new()))
}

#[derive(Serialize)]
struct DesktopIpcEnvelope<'a> {
    secret: &'a str,
    req: serde_json::Value,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum DesktopIpcReply {
    Ok,
    Pong {
        pid: u32,
    },
    AuthSession(Box<StoredAuthSession>),
    ConnectGrant(Box<ConnectGrant>),
    ServerStatus(Box<rc_client_core::server_config::ServerStatusSnapshot>),
    P2pUdpPortLease {
        lease_id: u64,
    },
    ReloginRequired {
        message: String,
    },
    Error {
        message: String,
    },
    #[serde(other)]
    Other,
}

fn read_desktop_secret(path: &Path) -> Result<String, String> {
    let meta = std::fs::symlink_metadata(path)
        .map_err(|e| format!("无法访问桌面 IPC 密钥 ({}): {e}", path.display()))?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err("拒绝读取符号链接或非普通文件 IPC 密钥".to_string());
    }
    let file = std::fs::File::open(path).map_err(|e| format!("打开桌面 IPC 密钥失败: {e}"))?;
    let mut raw = String::new();
    file.take(4096)
        .read_to_string(&mut raw)
        .map_err(|e| format!("读取桌面 IPC 密钥失败: {e}"))?;
    let trimmed = raw.trim();
    if trimmed.len() < 32 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("桌面 IPC 密钥格式无效".to_string());
    }
    Ok(trimmed.to_string())
}

#[cfg(unix)]
fn is_desktop_peer_uid_authorized(peer_uid: u32) -> bool {
    let my_uid = rc_platform_macos::current_effective_uid();
    if my_uid == Some(peer_uid) {
        return true;
    }
    if config_paths::is_service_managed() {
        if peer_uid == 0 {
            return true;
        }
        if let Some(owner) = config_paths::resolve_service_owner_uid() {
            if owner > 0 && peer_uid == owner {
                return true;
            }
        }
    }
    false
}

#[cfg(unix)]
fn call_desktop_socket(
    socket_path: &Path,
    req: serde_json::Value,
    timeout: Duration,
) -> Result<DesktopIpcReply, String> {
    use std::os::unix::fs::FileTypeExt;
    use std::os::unix::net::UnixStream;

    let meta = std::fs::symlink_metadata(socket_path)
        .map_err(|e| format!("桌面服务未运行 ({}): {e}", socket_path.display()))?;
    if meta.file_type().is_symlink() || !meta.file_type().is_socket() {
        return Err("桌面 IPC 路径不是有效 Unix Socket".to_string());
    }
    let secret = read_desktop_secret(&config_paths::ipc_secret_path())?;
    let mut stream = UnixStream::connect(socket_path)
        .map_err(|e| format!("连接桌面服务失败 ({}): {e}", socket_path.display()))?;

    // 在发送桌面 ipc.secret 前，强制核验对端有效 UID 属于当前用户或受托管系统服务主体（fail-closed）。
    let peer_uid = rc_platform_macos::unix_stream_peer_uid(&stream)
        .map_err(|e| format!("查询桌面服务对端 UID 失败: {e}"))?;
    if !is_desktop_peer_uid_authorized(peer_uid) {
        return Err(format!(
            "桌面服务 socket 对端 UID({peer_uid}) 未授权，拒绝发送 IPC 密钥"
        ));
    }

    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));

    let env = DesktopIpcEnvelope {
        secret: &secret,
        req,
    };
    let mut payload = serde_json::to_vec(&env).map_err(|e| format!("序列化 IPC 请求失败: {e}"))?;
    payload.push(b'\n');
    stream
        .write_all(&payload)
        .and_then(|_| stream.flush())
        .map_err(|e| format!("发送桌面 IPC 请求失败: {e}"))?;

    let mut reader = BufReader::new(stream.take((DESKTOP_IPC_MAX_LINE_BYTES + 1) as u64));
    let mut line = String::new();
    let n = reader
        .read_line(&mut line)
        .map_err(|e| format!("读取桌面 IPC 响应失败: {e}"))?;
    if n == 0 {
        return Err("桌面服务提前关闭连接".to_string());
    }
    if n > DESKTOP_IPC_MAX_LINE_BYTES {
        return Err("桌面服务响应超出上限".to_string());
    }
    serde_json::from_str::<DesktopIpcReply>(line.trim_end())
        .map_err(|e| format!("解析桌面 IPC 响应失败: {e}"))
}

#[cfg(not(unix))]
fn call_desktop_socket(
    _socket_path: &Path,
    _req: serde_json::Value,
    _timeout: Duration,
) -> Result<DesktopIpcReply, String> {
    Err("桌面 Unix Socket IPC 仅支持 Unix 平台".to_string())
}

fn load_desktop_server_config() -> ServerConfig {
    let path = config_paths::config_dir().join("server.json");
    server_config::load_from_path(&path)
}

fn load_valid_auth_session(
    failed_token: Option<&str>,
) -> Result<(Option<StoredAuthSession>, bool), CtlError> {
    let daemon_sock = config_paths::daemon_socket_path();
    if let Ok(reply) = call_desktop_socket(
        &daemon_sock,
        serde_json::json!({
            "op": "ensure_access_token",
            "failed_token": failed_token,
        }),
        Duration::from_secs(6),
    ) {
        return match reply {
            DesktopIpcReply::AuthSession(sess) => Ok((Some(*sess), true)),
            DesktopIpcReply::ReloginRequired { message } => {
                Err(CtlError::new(CtlErrorCode::AuthRequired, message))
            }
            DesktopIpcReply::Error { message } => {
                Err(CtlError::new(CtlErrorCode::AuthRequired, message))
            }
            _ => Ok((None, true)),
        };
    }

    // 桌面后台未运行时只读回退到本地 auth.json（绝不自行轮换 Refresh Token 防与后台冲突）。
    let auth_path = config_paths::config_dir().join("auth.json");
    Ok((load_auth_session(&auth_path), false))
}

fn is_gui_socket_alive() -> bool {
    matches!(
        call_desktop_socket(
            &config_paths::gui_socket_path(),
            serde_json::json!({ "op": "ping" }),
            Duration::from_millis(250),
        ),
        Ok(DesktopIpcReply::Pong { .. })
    )
}

fn map_auth_api_error(context: &str, err: AuthClientError) -> CtlError {
    if err.is_unauthorized() || err.is_password_change_required() {
        CtlError::new(CtlErrorCode::AuthRequired, format!("{context}: {err}"))
    } else {
        CtlError::new(CtlErrorCode::NetworkError, format!("{context}: {err}"))
    }
}

/// 将服务端/桌面后台连接拒绝文案归一化为结构化错误码（`TARGET_BUSY` = 退出码 14）。
pub fn classify_connect_error(message: String) -> CtlError {
    let lower = message.to_ascii_lowercase();
    if lower.contains("target_in_session")
        || lower.contains("peer_busy")
        || message.contains("正在被控制")
        || message.contains("正被")
        || message.contains("占用")
        || lower.contains("busy")
        || lower.contains("already controlled")
    {
        return CtlError::new(CtlErrorCode::TargetBusy, message);
    }
    if lower.contains("remote_control_disabled")
        || lower.contains("assist_disabled")
        || message.contains("不允许远程控制")
        || message.contains("未开启远程协助")
    {
        return CtlError::new(CtlErrorCode::ControlDenied, message);
    }
    if message.contains("未登录")
        || message.contains("请先登录")
        || message.contains("重新登录")
        || lower.contains("unauthorized")
        || lower.contains("not logged in")
    {
        return CtlError::new(CtlErrorCode::AuthRequired, message);
    }
    CtlError::new(CtlErrorCode::NetworkError, message)
}

/// 返回本机 macOS 桌面后台服务的协同状态诊断信息（供 `rcctl doctor` 输出）。
#[must_use]
pub fn desktop_service_status() -> serde_json::Value {
    let daemon_pid = call_desktop_socket(
        &config_paths::daemon_socket_path(),
        serde_json::json!({ "op": "ping" }),
        Duration::from_millis(300),
    )
    .ok()
    .and_then(|r| match r {
        DesktopIpcReply::Pong { pid } => Some(pid),
        _ => None,
    });

    let agent_status = call_desktop_socket(
        &config_paths::agent_socket_path(),
        serde_json::json!({ "op": "get_server_status" }),
        Duration::from_millis(400),
    )
    .ok()
    .and_then(|r| match r {
        DesktopIpcReply::ServerStatus(s) => Some(*s),
        _ => None,
    });

    let gui_running = is_gui_socket_alive();
    let connected = daemon_pid.is_some() || agent_status.is_some();
    serde_json::json!({
        "connected": connected,
        "mode": if connected { "macos_service" } else { "standalone" },
        "service_managed": config_paths::is_service_managed(),
        "daemon_pid": daemon_pid,
        "gui_running": gui_running,
        "signal_state": agent_status.as_ref().map(|s| format!("{:?}", s.state)),
        "device_id": agent_status.as_ref().and_then(|s| s.device_id.clone()),
    })
}

/// 通过本机登录态与 HTTPS API 列出同账号下的所有设备（含 401 单次刷新重试与活跃控制端摘要）。
pub fn list_account_devices() -> Result<Vec<DeviceSummary>, CtlError> {
    let cfg = load_desktop_server_config();
    if !cfg.is_configured() {
        return Ok(Vec::new());
    }
    let (Some(auth), via_daemon) = load_valid_auth_session(None)? else {
        return Ok(Vec::new());
    };
    let client = AuthHttpClient::from_server_config(&cfg).map_err(|e| {
        CtlError::new(
            CtlErrorCode::NetworkError,
            format!("初始化认证客户端失败: {e}"),
        )
    })?;

    let devices = match client.list_my_devices(&auth.access_token) {
        Ok(list) => list,
        Err(err) if err.is_unauthorized() && via_daemon => {
            // 令牌刚过期/被轮换：通过 rc-daemon 传入 failed_token 单次刷新并重试一次。
            let (Some(refreshed), _) = load_valid_auth_session(Some(&auth.access_token))? else {
                return Err(CtlError::new(
                    CtlErrorCode::AuthRequired,
                    "登录态已失效，请在桌面端重新登录",
                ));
            };
            client
                .list_my_devices(&refreshed.access_token)
                .map_err(|e| map_auth_api_error("拉取同账号设备列表失败", e))?
        }
        Err(err) => return Err(map_auth_api_error("拉取同账号设备列表失败", err)),
    };

    Ok(devices
        .into_iter()
        .filter(|d| !d.disabled)
        .map(|d| {
            let display_name = if !d.alias.trim().is_empty() {
                d.alias.clone()
            } else if !d.hostname.trim().is_empty() {
                d.hostname.clone()
            } else {
                d.formatted_id.clone()
            };
            DeviceSummary {
                device_id: d.device_id,
                alias: (!d.alias.trim().is_empty()).then_some(d.alias),
                name: display_name,
                os: d.os,
                online: d.online,
                source: "account".to_string(),
                allow_remote_control: d.allow_remote_control,
                active_controllers: d.active_controllers,
            }
        })
        .collect())
}

/// 通过本机 `rc-host-agent` 申请 9 位设备码建连坐标、`SessionMtlsBundle`、`OwnerTicket` 与自动续期 UDP 租约。
pub fn request_connect_grant(
    req: &ConnectGrantRequest,
) -> Result<Option<ResolvedConnectTarget>, CtlError> {
    let agent_sock = config_paths::agent_socket_path();
    let agent_alive = matches!(
        call_desktop_socket(
            &agent_sock,
            serde_json::json!({ "op": "ping" }),
            Duration::from_millis(300),
        ),
        Ok(DesktopIpcReply::Pong { .. })
    );
    if !agent_alive {
        if is_gui_socket_alive() {
            return Err(CtlError::new(
                CtlErrorCode::HostSignalOwnedByGui,
                "RabbitControl 前台桌面 GUI 正在独立占用信令连接；请在设置中启用系统级后台服务，或关闭前台 GUI 后重试",
            ));
        }
        return Ok(None);
    }

    // 若后台信令恰处于切网重连 `Connecting` 窗口，短等最多 3 秒待其就绪。
    let wait_deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < wait_deadline {
        let state = call_desktop_socket(
            &agent_sock,
            serde_json::json!({ "op": "get_server_status" }),
            Duration::from_millis(300),
        )
        .ok()
        .and_then(|r| match r {
            DesktopIpcReply::ServerStatus(s) => Some(s.state),
            _ => None,
        });
        if state != Some(ServerConnectionState::Connecting) {
            break;
        }
        std::thread::sleep(Duration::from_millis(150));
    }

    let timeout_ms = req.timeout_ms.clamp(2_000, 15_000);
    let reply = call_desktop_socket(
        &agent_sock,
        serde_json::json!({
            "op": "request_connect",
            "target_id": req.target_device_id,
            "timeout_ms": timeout_ms,
            "force_relay": false,
            "takeover": req.takeover,
        }),
        Duration::from_millis(timeout_ms + 2_000),
    )
    .map_err(|e| {
        CtlError::new(
            CtlErrorCode::NetworkError,
            format!("向桌面服务申请连接失败: {e}"),
        )
    })?;

    let grant = match reply {
        DesktopIpcReply::ConnectGrant(g) => *g,
        DesktopIpcReply::Error { message } => return Err(classify_connect_error(message)),
        other => {
            return Err(CtlError::new(
                CtlErrorCode::NetworkError,
                format!("桌面服务返回异常连接应答: {other:?}"),
            ));
        }
    };

    let cfg = load_desktop_server_config();
    let (Some(auth_session), _) = load_valid_auth_session(None)? else {
        return Err(CtlError::new(
            CtlErrorCode::AuthRequired,
            "未检测到有效登录态，请先在 RabbitControl 中完成账号登录",
        ));
    };
    let certs_dir = config_paths::config_dir().join("certs");
    let cert_mgr = CertManager::load_or_init(certs_dir).map_err(|e| {
        CtlError::new(
            CtlErrorCode::CredentialUnavailable,
            format!("加载本机设备证书管理器失败: {e}"),
        )
    })?;

    let ca_cert_pem = cfg
        .ca_cert_pem
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            CtlError::new(
                CtlErrorCode::AuthRequired,
                "桌面服务缺少服务器 Root CA 证书配置，请先在 RabbitControl 中登录配置服务器",
            )
        })?
        .to_string();

    let (cert_pem, cert_meta) = cert_mgr.load_device_cert().ok_or_else(|| {
        CtlError::new(
            CtlErrorCode::AuthRequired,
            "未找到本机设备 mTLS 证书，请先在 RabbitControl 中完成账号登录",
        )
    })?;
    if !cert_meta
        .user_id
        .eq_ignore_ascii_case(auth_session.user_id.trim())
    {
        return Err(CtlError::new(
            CtlErrorCode::AuthRequired,
            "设备证书与当前登录账号不一致，请在桌面端刷新登录状态",
        ));
    }
    if let Some(ref cached_did) = cfg.cached_device_id {
        if cert_meta.device_id != *cached_did {
            return Err(CtlError::new(
                CtlErrorCode::AuthRequired,
                "设备证书与当前设备码不匹配，请在桌面端刷新设备证书",
            ));
        }
    }
    let key_pem = cert_mgr.tls_key_pem().map_err(|e| {
        CtlError::new(
            CtlErrorCode::CredentialUnavailable,
            format!("读取设备 TLS 私钥失败: {e}"),
        )
    })?;

    let expected_peer_user_id = if grant.is_owner_connection {
        Some(cert_meta.user_id.clone())
    } else {
        None
    };

    let mtls_config = SessionMtlsBundle {
        ca_cert_pem,
        cert_pem,
        key_pem,
        local_user_id: cert_meta.user_id.clone(),
        expected_peer_device_id: Some(grant.target_id.clone()),
        expected_peer_user_id,
    };

    let owner_grant = grant.owner_grant.clone();
    let owner_signer: Option<Arc<dyn OwnerTicketSigner>> = match &owner_grant {
        Some(og) if grant.is_owner_connection => {
            let signer = cert_mgr
                .create_owner_ticket_signer(og.clone())
                .map_err(|e| {
                    CtlError::new(
                        CtlErrorCode::AuthRequired,
                        format!("构造同账号自控 Ed25519 签名器失败: {e}"),
                    )
                })?;
            Some(Arc::new(signer) as Arc<dyn OwnerTicketSigner>)
        }
        _ => None,
    };

    let udp_port_lease_id = grant.local_udp_port.and_then(|port| {
        call_desktop_socket(
            &agent_sock,
            serde_json::json!({
                "op": "acquire_p2p_udp_port",
                "port": port,
                "lease_ttl_ms": UDP_LEASE_TTL_MS,
            }),
            Duration::from_millis(800),
        )
        .ok()
        .and_then(|r| match r {
            DesktopIpcReply::P2pUdpPortLease { lease_id } => {
                start_udp_lease_renewer(lease_id);
                Some(lease_id)
            }
            _ => None,
        })
    });

    let lan_direct_addrs: Vec<SocketAddr> = grant
        .peer_lan_addrs
        .iter()
        .filter_map(|s| s.parse::<SocketAddr>().ok())
        .collect();

    Ok(Some(ResolvedConnectTarget {
        connect_addr: SocketAddr::from(([0, 0, 0, 0], 0)),
        relay_grant: Some(grant),
        mtls_config,
        owner_grant,
        owner_signer,
        lan_direct_addrs,
        self_device_id: Some(cert_meta.device_id),
        self_device_name: Some("rcctl-macos".to_string()),
        udp_port_lease_id,
    }))
}

fn start_udp_lease_renewer(lease_id: u64) {
    let signal = Arc::new((Mutex::new(false), Condvar::new()));
    {
        let mut map = lease_renewers().lock().unwrap_or_else(|e| e.into_inner());
        map.insert(lease_id, Arc::clone(&signal));
    }
    let _ = std::thread::Builder::new()
        .name(format!("rcctl-udp-lease-{lease_id}"))
        .spawn(move || loop {
            let (lock, cv) = &*signal;
            let g = lock.lock().unwrap_or_else(|e| e.into_inner());
            if *g {
                break;
            }
            let (g, _) = cv
                .wait_timeout(g, UDP_LEASE_RENEW_INTERVAL)
                .unwrap_or_else(|e| e.into_inner());
            if *g {
                break;
            }
            drop(g);
            let renewed = matches!(
                call_desktop_socket(
                    &config_paths::agent_socket_path(),
                    serde_json::json!({
                        "op": "renew_p2p_udp_port",
                        "lease_id": lease_id,
                        "lease_ttl_ms": UDP_LEASE_TTL_MS,
                    }),
                    Duration::from_secs(1),
                ),
                Ok(DesktopIpcReply::Ok) | Ok(DesktopIpcReply::P2pUdpPortLease { .. })
            );
            if !renewed {
                break;
            }
        });
}

/// 停止续期并主动归还向本机 `rc-host-agent` 租借的跨进程 P2P UDP 探测端口租约。
pub fn release_p2p_udp_port_lease(lease_id: u64) {
    let removed = {
        let mut map = lease_renewers().lock().unwrap_or_else(|e| e.into_inner());
        map.remove(&lease_id)
    };
    if let Some(sig) = removed {
        let mut stopped = sig.0.lock().unwrap_or_else(|e| e.into_inner());
        *stopped = true;
        sig.1.notify_all();
    }
    let _ = call_desktop_socket(
        &config_paths::agent_socket_path(),
        serde_json::json!({
            "op": "release_p2p_udp_port",
            "lease_id": lease_id,
        }),
        Duration::from_secs(1),
    );
}
