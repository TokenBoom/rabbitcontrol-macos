//! macOS 桌面后台服务（`rc-daemon` / `rc-host-agent`）共存协同客户端。
//!
//! 直接复用既有 `daemon.sock`（单点 Refresh Token 轮换）与 `agent.sock`（单信令长连接与跨进程 P2P UDP 租约），
//! 彻底消除 CLI 与桌面端之间的令牌重放吊销、信令互踢与 UDP 探测端口冲突；未安装后台服务时平滑回退独立配置。

use std::io::Read;
#[cfg(unix)]
use std::io::{BufRead, BufReader, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use rc_client_core::auth_client::{
    load_auth_session, AuthClientError, AuthHttpClient, StoredAuthSession,
};
use rc_client_core::cert_manager::CertManager;
use rc_client_core::config_paths;
use rc_client_core::server_config::{self, ServerConfig, ServerConnectionState};
use rc_client_core::session_bridge::SessionMtlsBundle;
use rc_client_core::signal_client::{self, ConnectGrant};
use rc_ctl_core::error::{CtlError, CtlErrorCode};
use rc_ctl_core::hooks::{ConnectGrantRequest, DeviceSummary, ResolvedConnectTarget};
use rc_session::auth::OwnerTicketSigner;
use serde::{Deserialize, Serialize};

const DESKTOP_IPC_MAX_LINE_BYTES: usize = 256 * 1024;
const UDP_LEASE_TTL_MS: u64 = 30_000;
const UDP_LEASE_RENEW_INTERVAL: Duration = Duration::from_secs(10);
const UDP_LEASE_IPC_TIMEOUT: Duration = Duration::from_millis(800);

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
    ConnectGrantEx {
        grant: Box<ConnectGrant>,
        #[serde(default)]
        local_udp_outbound_interface: Option<rc_client_core::net_iface::LocalInterface>,
    },
    ServerStatus(Box<rc_client_core::server_config::ServerStatusSnapshot>),
    P2pUdpPortLease {
        lease_id: u64,
    },
    LanAddrs {
        #[serde(default)]
        addrs: Vec<String>,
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
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // O_NOFOLLOW (0x0100) | O_NONBLOCK (0x0004) 消除 symlink/FIFO TOCTOU。
        opts.custom_flags(0x0104);
    }
    let file = opts
        .open(path)
        .map_err(|e| format!("打开桌面 IPC 密钥失败: {e}"))?;
    let opened_meta = file
        .metadata()
        .map_err(|e| format!("读取桌面 IPC 密钥属性失败: {e}"))?;
    if !opened_meta.file_type().is_file() {
        return Err("桌面 IPC 密钥不是普通文件".to_string());
    }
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
    call_desktop_socket_with_secret_path(
        socket_path,
        &config_paths::ipc_secret_path(),
        req,
        timeout,
    )
}

#[cfg(unix)]
fn call_desktop_socket_with_secret_path(
    socket_path: &Path,
    secret_path: &Path,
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
    let secret = read_desktop_secret(secret_path)?;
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

#[cfg(not(unix))]
fn call_desktop_socket_with_secret_path(
    _socket_path: &Path,
    _secret_path: &Path,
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

    // `req.mode`（"control" / "watch_only"）在会话握手层通过 `UiSessionConfig.watch_only` 强制执行，
    // 信令路由模式保持 `"auto"` 以避免与媒体路由策略语义错位。
    let timeout_ms = req.timeout_ms.clamp(2_000, 15_000);
    let reply = call_desktop_socket(
        &agent_sock,
        serde_json::json!({
            "op": "request_connect",
            "target_id": req.target_device_id,
            "timeout_ms": timeout_ms,
            "force_relay": false,
            "takeover": req.takeover,
            "connection_mode": "auto",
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
        DesktopIpcReply::ConnectGrantEx {
            mut grant,
            local_udp_outbound_interface,
        } => {
            grant.local_udp_outbound_interface = local_udp_outbound_interface;
            *grant
        }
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

    // 仅将本机 `rc-host-agent` 局域网发现缓存命中的显式地址写入 `lan_direct_addrs`（与 rc-ui 对齐）；
    // `grant.peer_lan_addrs` 继续经 `relay_grant` 交由 `session_bridge/routing.rs` 执行跨公网站点与同网段安全门禁过滤，
    // 绝不提前提升至 `lan_direct_addrs` 绕过跨站保护或挤占前 4 个 Happy Eyeballs 槽位。
    let cached_lan_addrs = lookup_cached_lan_addrs_at(
        &agent_sock,
        &config_paths::ipc_secret_path(),
        &grant.target_id,
    );
    let lan_direct_addrs = parse_valid_lan_addrs(&cached_lan_addrs);

    // UDP 探测端口租约已接入 Core RAII `set_external_udp_port_hold_hook`，仅在打洞/复探窗口按需持有并自动释放。
    Ok(Some(ResolvedConnectTarget {
        connect_addr: SocketAddr::from(([0, 0, 0, 0], 0)),
        relay_grant: Some(grant),
        mtls_config,
        owner_grant,
        owner_signer,
        lan_direct_addrs,
        self_device_id: Some(cert_meta.device_id),
        self_device_name: Some("rcctl-macos".to_string()),
        udp_port_lease_id: None,
    }))
}

/// 查询指定 `agent.sock` 中与 `target_device_id` 匹配的本地局域网缓存地址（旧版服务报错或超时静默回退空列表）。
pub fn lookup_cached_lan_addrs_at(
    sock_path: &Path,
    secret_path: &Path,
    target_device_id: &str,
) -> Vec<String> {
    let did = target_device_id.trim();
    if did.is_empty() {
        return Vec::new();
    }
    match call_desktop_socket_with_secret_path(
        sock_path,
        secret_path,
        serde_json::json!({
            "op": "lookup_lan_addrs",
            "target_device_id": did,
        }),
        Duration::from_millis(500),
    ) {
        Ok(DesktopIpcReply::LanAddrs { addrs }) => addrs,
        _ => Vec::new(),
    }
}

/// 解析并去重有效非零端口局域网候选地址（保持原优先级顺序，过滤畸形条目与端口 0）。
pub fn parse_valid_lan_addrs(raw_addrs: &[String]) -> Vec<SocketAddr> {
    let mut parsed: Vec<SocketAddr> = Vec::new();
    for raw in raw_addrs {
        if let Ok(addr) = raw.trim().parse::<SocketAddr>() {
            if addr.port() != 0 && !parsed.contains(&addr) {
                parsed.push(addr);
            }
        }
    }
    parsed
}

fn is_lease_gone_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    msg.contains("不存在")
        || msg.contains("已过期")
        || msg.contains("无效租约")
        || lower.contains("not found")
        || lower.contains("expired")
        || lower.contains("unknown lease")
}

struct CtlUdpPortLeaseGuard {
    sock_path: PathBuf,
    secret_path: PathBuf,
    lease_id: u64,
    stop_state: Arc<(Mutex<bool>, Condvar)>,
    renew_thread: Mutex<Option<JoinHandle<()>>>,
}

impl CtlUdpPortLeaseGuard {
    fn try_spawn(
        sock_path: PathBuf,
        secret_path: PathBuf,
        lease_id: u64,
        lease_ttl_ms: u64,
        renew_interval: Duration,
    ) -> Option<Self> {
        let interval = renew_interval.max(Duration::from_millis(10));
        let stop_state = Arc::new((Mutex::new(false), Condvar::new()));
        let stop_bg = Arc::clone(&stop_state);
        let sock_bg = sock_path.clone();
        let secret_bg = secret_path.clone();
        let jh = match std::thread::Builder::new()
            .name(format!("rcctl-udp-lease-{lease_id}"))
            .spawn(move || {
                let (lock, cv) = &*stop_bg;
                loop {
                    let deadline = Instant::now() + interval;
                    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                    loop {
                        if *guard {
                            return;
                        }
                        let rem = deadline.saturating_duration_since(Instant::now());
                        if rem.is_zero() {
                            break;
                        }
                        let (next_guard, wait_res) = cv
                            .wait_timeout(guard, rem)
                            .unwrap_or_else(|e| e.into_inner());
                        guard = next_guard;
                        if *guard {
                            return;
                        }
                        if wait_res.timed_out() {
                            break;
                        }
                    }
                    drop(guard);
                    match call_desktop_socket_with_secret_path(
                        &sock_bg,
                        &secret_bg,
                        serde_json::json!({
                            "op": "renew_p2p_udp_port",
                            "lease_id": lease_id,
                            "lease_ttl_ms": lease_ttl_ms,
                        }),
                        UDP_LEASE_IPC_TIMEOUT,
                    ) {
                        Ok(DesktopIpcReply::Ok) | Ok(DesktopIpcReply::P2pUdpPortLease { .. }) => {}
                        Ok(DesktopIpcReply::Error { message }) if is_lease_gone_error(&message) => {
                            break;
                        }
                        // 瞬时忙碌或超时保留剩余 TTL 窗口，等待下一周期重试而非提前放弃租约。
                        Ok(_) | Err(_) => {}
                    }
                }
            }) {
            Ok(jh) => jh,
            Err(_) => {
                // 续期线程创建失败时 fail-closed 立即归还已申请租约，避免未续期租约 30s 后被回收。
                let _ = call_desktop_socket_with_secret_path(
                    &sock_path,
                    &secret_path,
                    serde_json::json!({
                        "op": "release_p2p_udp_port",
                        "lease_id": lease_id,
                    }),
                    UDP_LEASE_IPC_TIMEOUT,
                );
                return None;
            }
        };
        Some(Self {
            sock_path,
            secret_path,
            lease_id,
            stop_state,
            renew_thread: Mutex::new(Some(jh)),
        })
    }
}

impl Drop for CtlUdpPortLeaseGuard {
    fn drop(&mut self) {
        let (lock, cv) = &*self.stop_state;
        {
            let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
            *stopped = true;
            cv.notify_all();
        }
        if let Some(jh) = self
            .renew_thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = jh.join();
        }
        let _ = call_desktop_socket_with_secret_path(
            &self.sock_path,
            &self.secret_path,
            serde_json::json!({
                "op": "release_p2p_udp_port",
                "lease_id": self.lease_id,
            }),
            UDP_LEASE_IPC_TIMEOUT,
        );
    }
}

/// 向指定 `agent.sock` 申请跨进程 P2P UDP 探测端口 RAII 租约（供默认钩子与集成测试共用）。
pub fn acquire_udp_port_lease_guard_at(
    sock_path: &Path,
    secret_path: &Path,
    port: u16,
    lease_ttl_ms: u64,
    renew_interval: Duration,
) -> Option<Box<dyn std::any::Any + Send + Sync>> {
    if port == 0 || std::fs::symlink_metadata(sock_path).is_err() {
        return None;
    }
    match call_desktop_socket_with_secret_path(
        sock_path,
        secret_path,
        serde_json::json!({
            "op": "acquire_p2p_udp_port",
            "port": port,
            "lease_ttl_ms": lease_ttl_ms,
        }),
        UDP_LEASE_IPC_TIMEOUT,
    ) {
        Ok(DesktopIpcReply::P2pUdpPortLease { lease_id }) => CtlUdpPortLeaseGuard::try_spawn(
            sock_path.to_path_buf(),
            secret_path.to_path_buf(),
            lease_id,
            lease_ttl_ms,
            renew_interval,
        )
        .map(|g| Box::new(g) as Box<dyn std::any::Any + Send + Sync>),
        _ => None,
    }
}

/// 在 `rcctl` 启动时注册 Core RAII 跨进程 P2P UDP 端口租约钩子：
/// 仅在打洞或运行期 P2P 复探窗口按需借用并自动续期，退化 Relay 或完成后立即归还。
pub fn register_external_udp_port_hold_hook() {
    signal_client::set_external_udp_port_hold_hook(Some(Arc::new(|port| {
        let sock_path = config_paths::agent_socket_path();
        let secret_path = config_paths::ipc_secret_path();
        acquire_udp_port_lease_guard_at(
            &sock_path,
            &secret_path,
            port,
            UDP_LEASE_TTL_MS,
            UDP_LEASE_RENEW_INTERVAL,
        )
    })));
}

/// 主动归还显式传入的跨进程 P2P UDP 探测端口租约（兜底旧调用路径）。
pub fn release_p2p_udp_port_lease(lease_id: u64) {
    let _ = call_desktop_socket(
        &config_paths::agent_socket_path(),
        serde_json::json!({
            "op": "release_p2p_udp_port",
            "lease_id": lease_id,
        }),
        UDP_LEASE_IPC_TIMEOUT,
    );
}
