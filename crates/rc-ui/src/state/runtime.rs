use std::net::SocketAddr;
use std::sync::Arc;

use rc_ui::host_bridge::{
    self, ActiveControllerSession, HostApprovalPrompt, HostHandle, HostUpdate,
};
use rc_ui::server_config::{ServerConfig, ServerStatusSnapshot};
use rc_ui::service_ipc::AgentSnapshot;
use rc_ui::signal_client::SignalClientHandle;

/// 被控端实时状态快照（供前端 P2「允许控制本机」卡片与审批弹窗渲染）。
#[derive(Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostStatusSnapshot {
    /// 被控端服务是否已启用并处于监听/服务中。
    pub enabled: bool,
    /// 实际绑定的监听地址（如 `"[::]:9901"` 或 `"0.0.0.0:9901"`）。
    pub listen_addr: Option<String>,
    /// 展示给对端的连接地址（未指定地址已替换为探测到的局域网 IPv4 / 全球单播或 ULA IPv6）。
    pub display_addr: Option<String>,
    /// 当前生效的访问密码（临时验证码或自定义密码；空串表示无密码）。
    pub password: String,
    /// 是否为用户自定义密码（`false` 时为自动生成的临时验证码，断开后自动刷新）。
    pub custom_password: bool,
    /// 当前被控端后端标签（如 `"auto"` / `"sck+videotoolbox"` / `"fake"`）。
    pub backend: String,
    /// 当前已连接的控制端地址（未连接时为 `None`）。
    pub connected_peer: Option<String>,
    /// 当前待机主审批的连接请求（无待审批请求时为 `None`）。
    pub pending_approval: Option<HostApprovalPrompt>,
}

impl std::fmt::Debug for HostStatusSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostStatusSnapshot")
            .field("enabled", &self.enabled)
            .field("listen_addr", &self.listen_addr)
            .field("display_addr", &self.display_addr)
            .field("password", &"[REDACTED]")
            .field("custom_password", &self.custom_password)
            .field("backend", &self.backend)
            .field("connected_peer", &self.connected_peer)
            .field("pending_approval", &self.pending_approval)
            .finish()
    }
}

impl HostStatusSnapshot {
    /// 由后台 `rc-host-agent` 快照转换为前台渲染所需的状态结构。
    pub fn from_agent_snapshot(snap: AgentSnapshot) -> Self {
        Self {
            enabled: snap.enabled,
            listen_addr: snap.listen_addr,
            display_addr: snap.display_addr,
            password: snap.password,
            custom_password: snap.custom_password,
            backend: snap.backend,
            connected_peer: snap.connected_peer,
            pending_approval: snap.pending_approval,
        }
    }
}

/// 被控端运行时状态（持有唯一活动 [`HostHandle`] 与可观测快照字段）。
pub struct HostRuntime {
    /// 当前活动被控端服务句柄（未启用时为 `None`）。
    pub handle: Option<HostHandle>,
    /// 是否允许本机被远程控制（含同账号本人自控总门控，默认 `true`，随自身 `DeviceStatusChanged` 热同步）。
    pub allow_owner_control: bool,
    /// 是否允许非同账号他人的远程协助（为 `false` 时，即使仅本人自控监听运行，UI「允许远程协助」仍显示关闭）。
    pub allow_remote_assist: bool,
    /// 实际绑定的监听地址。
    pub listen_addr: Option<String>,
    /// 展示给对端的局域网地址。
    pub display_addr: Option<String>,
    /// 当前生效的访问密码（空串表示无密码）。
    pub password: String,
    /// 是否为用户自定义密码（`false` 时在控制端断开后自动刷新临时验证码）。
    pub custom_password: bool,
    /// 当前被控端后端标签。
    pub backend: String,
    /// 当前已连接的控制端地址。
    pub connected_peer: Option<String>,
    /// 当前待机主审批的连接请求。
    pub pending_approval: Option<HostApprovalPrompt>,
    /// 当前正在控制本机的活跃控制端会话摘要列表。
    pub active_controllers: Vec<ActiveControllerSession>,
}

impl HostRuntime {
    /// 构造默认被控端运行时（未启动，预生成 8 位临时验证码）。
    pub fn new() -> Self {
        Self {
            handle: None,
            allow_owner_control: true,
            allow_remote_assist: false,
            listen_addr: None,
            display_addr: None,
            password: host_bridge::generate_temp_code(),
            custom_password: false,
            backend: String::new(),
            connected_peer: None,
            pending_approval: None,
            active_controllers: Vec::new(),
        }
    }

    /// 导出当前被控端状态快照。
    pub fn snapshot(&self) -> HostStatusSnapshot {
        HostStatusSnapshot {
            enabled: self.handle.is_some() && self.allow_remote_assist,
            listen_addr: self.listen_addr.clone(),
            display_addr: self.display_addr.clone(),
            password: self.password.clone(),
            custom_password: self.custom_password,
            backend: self.backend.clone(),
            connected_peer: self.connected_peer.clone(),
            pending_approval: self.pending_approval.clone(),
        }
    }

    /// 将从磁盘 `prefs.json` 加载的 `custom_host_password` fail-closed 同步到 `HostRuntime`。
    ///
    /// 若历史配置含不合规弱口令或切回临时码模式且当前为自定义/空密码，立即重新生成 8 位随机临时验证码。
    pub(crate) fn apply_loaded_custom_host_password(
        &mut self,
        custom_pw: Option<&str>,
        log_context: &str,
    ) {
        match rc_ui::host_password::sanitize_loaded_custom_host_password(custom_pw) {
            rc_ui::host_password::LoadedHostPassword::Custom(pw) => {
                self.password = pw;
                self.custom_password = true;
            }
            rc_ui::host_password::LoadedHostPassword::Passwordless => {
                self.password.clear();
                self.custom_password = true;
            }
            rc_ui::host_password::LoadedHostPassword::TempCode => {
                if self.custom_password || self.password.is_empty() {
                    self.password = host_bridge::generate_temp_code();
                }
                self.custom_password = false;
            }
            rc_ui::host_password::LoadedHostPassword::RejectedFallback(reason) => {
                eprintln!(
                    "[rc-ui] {log_context}检测到历史 custom_host_password 不满足安全要求（{reason}），已 fail-closed 回退为随机 8 位临时验证码"
                );
                if self.custom_password || self.password.is_empty() {
                    self.password = host_bridge::generate_temp_code();
                }
                self.custom_password = false;
            }
        }
    }

    /// 将实际监听地址格式化为对端可直连的展示地址（委托 `host_bridge::format_display_addr`：
    /// 未指定地址按「局域网 IPv4 → GUA/ULA IPv6 → 回环」回退，并自动解包 `::ffff:`）。
    pub fn format_display_addr(actual: SocketAddr) -> String {
        host_bridge::format_display_addr(actual)
    }

    /// 将后台轮询到的 [`HostUpdate`] 折算入运行时状态；返回 `true` 表示收到了 `Stopped`。
    ///
    /// 临时验证码由被控端工作线程在会话结束后原子轮换并通过 [`HostUpdate::PasswordRotated`] 上报（M7）。
    pub fn apply_update(&mut self, upd: &HostUpdate) -> bool {
        match upd {
            HostUpdate::Listening {
                listen_addr,
                display_addr,
                backend,
            } => {
                self.listen_addr = Some(listen_addr.clone());
                self.display_addr = Some(display_addr.clone());
                self.backend = backend.clone();
                self.connected_peer = None;
                self.pending_approval = None;
                self.active_controllers.clear();
                false
            }
            HostUpdate::ApprovalRequested(prompt) => {
                self.pending_approval = Some(prompt.clone());
                false
            }
            HostUpdate::ApprovalCancelled { generation } => {
                if self
                    .pending_approval
                    .as_ref()
                    .is_some_and(|p| p.generation == *generation)
                {
                    self.pending_approval = None;
                }
                false
            }
            HostUpdate::ClientConnected { remote_addr } => {
                self.connected_peer = Some(remote_addr.clone());
                self.pending_approval = None;
                false
            }
            HostUpdate::OwnerConnected {
                caller_device_id,
                remote_addr,
            } => {
                self.connected_peer =
                    Some(format!("我的设备 ({caller_device_id}) · {remote_addr}"));
                self.pending_approval = None;
                false
            }
            HostUpdate::ClientDisconnected { .. } => {
                self.connected_peer = None;
                self.pending_approval = None;
                false
            }
            HostUpdate::PasswordRotated { password } => {
                if !self.custom_password {
                    self.password = password.clone();
                    self.custom_password = false;
                }
                false
            }
            HostUpdate::ActiveControllersChanged { controllers } => {
                self.active_controllers = controllers.clone();
                false
            }
            HostUpdate::Stopped => {
                self.allow_remote_assist = false;
                self.listen_addr = None;
                self.display_addr = None;
                self.connected_peer = None;
                self.pending_approval = None;
                self.active_controllers.clear();
                self.backend.clear();
                true
            }
            HostUpdate::Error { .. } => {
                self.pending_approval = None;
                false
            }
        }
    }
}

impl Default for HostRuntime {
    fn default() -> Self {
        Self::new()
    }
}

/// 信令与中继服务器运行时状态（单一锁协调配置、客户端句柄、状态快照、代次与停机标记，H2 + H8）。
pub struct ServerRuntime {
    /// 本地持久化的信令/中继服务器配置。
    pub config: ServerConfig,
    /// 当前活动的信令服务器长连接句柄（以 `Arc` 共享，避免 `request_connect` 阻塞期间持锁）。
    pub signal_client: Option<Arc<SignalClientHandle>>,
    /// 最近一次信令服务器连接状态快照。
    pub last_status: ServerStatusSnapshot,
    /// 配置变更代次（每次保存新配置递增，防止旧代次后台持久化覆盖新配置）。
    pub config_epoch: u64,
    /// 应用停机标记（置位后禁止再派生新的信令客户端线程）。
    pub shutting_down: bool,
}

impl ServerRuntime {
    /// 由初始服务器配置构造运行时状态。
    pub fn new(initial_config: ServerConfig) -> Self {
        let last_status = initial_config.disabled_snapshot();
        Self {
            config: initial_config,
            signal_client: None,
            last_status,
            config_epoch: 0,
            shutting_down: false,
        }
    }

    /// 获取当前最新状态快照（优先读取活动 `SignalClientHandle::status()`）。
    pub fn current_status(&self) -> ServerStatusSnapshot {
        if let Some(client) = self.signal_client.as_ref() {
            return client.status();
        }
        self.last_status.clone()
    }

    /// 仅当快照版本号不低于当前已记录版本号时更新 `last_status`；返回是否接受本次更新。
    pub fn apply_status_snapshot(&mut self, snap: &ServerStatusSnapshot) -> bool {
        if snap.revision < self.last_status.revision {
            return false;
        }
        self.last_status = snap.clone();
        true
    }
}

/// 客户端首次启动双阶强门禁状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AppGateState {
    /// 未配置服务器（`!server_config.is_configured()`）。
    Unconfigured,
    /// 已配置服务器但未登录。
    Unauthenticated,
    /// 已登录但必须修改初始密码（`must_change_password == true`）。
    PasswordChangeRequired,
    /// 已登录且已就绪。
    Authenticated,
}

/// 门禁快照中的当前登录用户信息。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GateUserInfo {
    /// 用户 UUID。
    pub id: String,
    /// 登录邮箱。
    pub email: String,
    /// 显示昵称。
    pub display_name: String,
    /// 用户角色（`"admin"` / `"user"`）。
    pub role: String,
    /// 是否必须先修改密码。
    pub must_change_password: bool,
}

/// 门禁快照中的本机设备 mTLS 证书状态。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GateCertStatus {
    /// 本机设备证书是否已签发且本地文件完整可用。
    pub issued: bool,
    /// 证书序列号（小写十六进制）。
    pub serial_hex: Option<String>,
    /// 证书过期时间戳（Unix 秒）。
    pub expires_at_unix_sec: Option<u64>,
}

/// 面向前端 IPC 的首启双阶门禁与认证状态快照（`get_gate_status` / `gate://status`）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GateStatusSnapshot {
    /// 当前门禁阶段。
    pub gate: AppGateState,
    /// 服务器是否已配置并启用。
    pub server_configured: bool,
    /// 服务器主机名或 IP。
    pub server_host: String,
    /// HTTP/HTTPS API 端口。
    pub api_port: u16,
    /// 信令端口。
    pub signal_port: u16,
    /// 中继端口。
    pub relay_port: u16,
    /// API 通信是否启用 HTTPS。
    pub use_https: bool,
    /// 锚定的 Root CA SHA-256 指纹。
    pub ca_fingerprint_sha256: Option<String>,
    /// 服务端是否开放自助注册。
    pub allow_registration: bool,
    /// 当前登录用户信息（未登录时为 `None`）。
    pub user: Option<GateUserInfo>,
    /// 本机设备证书状态。
    pub cert_status: Option<GateCertStatus>,
    /// 本机 9 位设备码。
    pub device_id: Option<String>,
    /// 本机格式化 9 位设备码（`"604 928 235"`）。
    pub device_id_formatted: Option<String>,
}
