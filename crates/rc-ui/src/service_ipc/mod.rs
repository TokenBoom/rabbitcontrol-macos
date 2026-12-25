//! 本地后台服务（`rc-daemon` / `rc-host-agent`）与控制端 GUI 之间的安全 IPC 协议。
//!
//! 通信介质：Unix Domain Socket（`$run_dir/agent.sock`、`daemon.sock`），每条消息为单行 JSON，
//! 并附带由后台服务生成的 256-bit 随机十六进制共享密钥（`run/ipc.secret`）做常量时间校验，
//! 防止同机低权限进程冒充控制指令。非 Unix 平台提供零开销编译占位桩。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};

use crate::host_bridge::HostApprovalPrompt;
use crate::net_iface::LocalInterface;
use crate::permissions::PermissionSnapshot;
use crate::server_config::ServerStatusSnapshot;
use crate::signal_client::{
    ActiveControllerSummary, ConnectGrant, DeviceStatusEvent, DeviceWolCapabilityEvent,
    PowerActionAckResult, TcpPunchCoordIncoming, WolAckResult,
};
use crate::tcp_p2p::{TcpProbeError, TcpProbeOutcome};
use crate::ui_error::UiError;

/// 单条 IPC 请求/响应最大行字节数（256 KiB，防止异常写入耗尽内存）。
pub const MAX_IPC_LINE_BYTES: usize = 256 * 1024;

/// 共享 IPC 密钥随机字节长度（32 字节 = 64 位小写 hex）。
pub const IPC_SECRET_BYTES: usize = 32;

/// 后台被控服务当前所处会话类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceSessionType {
    /// macOS 登录窗口会话（密码登录前，仅限本人自控或显式固定密码）。
    LoginWindow,
    /// macOS 已登录桌面会话（拥有完整屏幕录制与辅助功能上下文）。
    Aqua,
    /// 未安装系统服务时由前台 GUI 内嵌托管的独立模式。
    Standalone,
}

fn default_true_bool() -> bool {
    true
}

/// 活跃控制端会话摘要 DTO（用于 `MyDeviceEntry.activeControllers` 与 `"signal://device-control-state"`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActiveControllerEntry {
    /// 控制端会话唯一标识。
    pub session_id: String,
    /// 控制端 9 位设备 ID（未知时为空串）。
    #[serde(default)]
    pub controller_device_id: String,
    /// 控制端显示名称 / 主机名。
    #[serde(default)]
    pub controller_device_name: String,
    /// 控制端操作系统标识。
    #[serde(default)]
    pub controller_os: String,
    /// 是否为同账号本人自控。
    #[serde(default)]
    pub is_owner: bool,
    /// 当前会话模式（`"remote_control"` / `"watch_only"` / `"tools"`）。
    #[serde(default)]
    pub mode: String,
    /// 建立连接的 Unix 毫秒时间戳。
    #[serde(default)]
    pub connected_at_ms: u64,
}

impl From<ActiveControllerSummary> for ActiveControllerEntry {
    fn from(s: ActiveControllerSummary) -> Self {
        Self {
            session_id: s.session_id,
            controller_device_id: s.controller_device_id,
            controller_device_name: s.controller_device_name,
            controller_os: s.controller_os,
            is_owner: s.is_owner,
            mode: s.mode,
            connected_at_ms: s.connected_at_ms,
        }
    }
}

/// 同账号设备控制状态变更事件载荷（对应 `"signal://device-control-state"`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceControlStateEvent {
    /// 目标被控设备 9 位设备 ID。
    pub device_id: String,
    /// 该设备当前活跃控制端会话列表。
    #[serde(default)]
    pub active_controllers: Vec<ActiveControllerEntry>,
}

/// 后台 `rc-host-agent` 暴露给前台 GUI 与状态栏菜单的状态快照。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentSnapshot {
    /// 「允许远程协助」开关当前状态（仅本人自控监听运行但未开放他人协助时为 `false`）。
    pub enabled: bool,
    /// 他人远程协助本机时是否允许文件互传（默认 `true` 兼容旧版快照）。
    #[serde(default = "default_true_bool")]
    pub allow_assist_file_transfer: bool,
    /// 被控端监听/信令循环是否在运行中。
    pub host_running: bool,
    /// 实际绑定的监听地址。
    pub listen_addr: Option<String>,
    /// 展示给对端的局域网直连地址。
    pub display_addr: Option<String>,
    /// 当前生效访问密码（临时验证码或自定义密码）。
    pub password: String,
    /// 是否为用户自定义密码。
    pub custom_password: bool,
    /// 当前视频后端标签（如 `"sck+videotoolbox"` / `"loginwindow"` / `"degraded"`）。
    pub backend: String,
    /// 当前已连接控制端描述。
    pub connected_peer: Option<String>,
    /// 当前待审批连接请求。
    pub pending_approval: Option<HostApprovalPrompt>,
    /// 当前本机 9 位设备码。
    pub device_id: Option<String>,
    /// 信令服务是否在线。
    pub signal_online: bool,
    /// 后台 Agent 运行所在会话类型。
    pub session_type: ServiceSessionType,
    /// 是否因缺少系统权限而处于受限降级状态。
    pub degraded_permissions: bool,
    /// 后台 Agent 实测系统权限快照。
    pub permissions: PermissionSnapshot,
    /// 后台信令当前 UPnP / NAT-PMP 自动端口映射状态（旧版本快照缺省为 `None`）。
    #[serde(default)]
    pub upnp_status: Option<rc_client_core::upnp::UpnpStatus>,
    /// 当前正在控制本机的活跃控制端会话摘要列表（旧版本快照缺省为空）。
    #[serde(default)]
    pub active_controllers: Vec<rc_client_core::host_bridge::ActiveControllerSession>,
}

impl std::fmt::Debug for AgentSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentSnapshot")
            .field("enabled", &self.enabled)
            .field(
                "allow_assist_file_transfer",
                &self.allow_assist_file_transfer,
            )
            .field("host_running", &self.host_running)
            .field("listen_addr", &self.listen_addr)
            .field("display_addr", &self.display_addr)
            .field("password", &"[REDACTED]")
            .field("custom_password", &self.custom_password)
            .field("backend", &self.backend)
            .field("connected_peer", &self.connected_peer)
            .field("pending_approval", &self.pending_approval)
            .field("device_id", &self.device_id)
            .field("signal_online", &self.signal_online)
            .field("session_type", &self.session_type)
            .field("degraded_permissions", &self.degraded_permissions)
            .field("permissions", &self.permissions)
            .field("upnp_status", &self.upnp_status)
            .field("active_controllers", &self.active_controllers)
            .finish()
    }
}

/// 前台 GUI 或状态栏发往后台服务的请求消息。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ServiceRequest {
    /// 存活探针。
    Ping,
    /// 查询后台被控服务完整快照。
    GetSnapshot,
    /// 开启或关闭「允许他人远程协助」。
    SetRemoteAssist {
        /// 是否允许非同账号他人协助。
        enabled: bool,
    },
    /// 热更新「被远程协助时允许文件互传」策略（不中断当前会话，即时作用于运行中的被控端）。
    SetAssistFileTransfer {
        /// 是否允许他人远程协助本机时使用 W2 文件传输通道。
        enabled: bool,
    },
    /// 更新访问密码（`None` 或空串表示无密码/仅机主审批；临时验证码刷新请调用 `RotateTempCode`）。
    SetPassword {
        /// 新自定义密码；`None` 或空串表示仅机主审批无密码模式。
        password: Option<String>,
    },
    /// 立即刷新 8 位临时验证码。
    RotateTempCode,
    /// 请求 `rc-daemon` 统一串行刷新并返回有效登录会话（消除多进程单次 Refresh Token 重放）。
    EnsureAccessToken {
        /// 若调用方刚因某个旧 Access Token 收到 `401`，传入以便 `rc-daemon` 判断是否已由其他线程刷新过。
        failed_token: Option<String>,
    },
    /// 响应待审批连接请求。
    RespondApproval {
        /// 审批代次。
        generation: u64,
        /// `true` 放行，`false` 拒绝。
        accept: bool,
    },
    /// 主动断开当前正在控制本机的远端会话。
    DisconnectClient,
    /// 通知后台重新加载 `server.json` / `auth.json` / `certs` 并重连信令。
    RefreshAuthAndCerts,
    /// 通知后台重新加载 `prefs.json` 中的偏好配置。
    ReloadPrefs,
    /// 请求打开或激活前台控制端主界面。
    OpenMainGui,
    /// 通过后台信令长连接发起出站连接坐标申请（避免前台重复建立信令连接自踢）。
    RequestConnect {
        /// 目标 9 位设备码。
        target_id: String,
        /// 超时毫秒数。
        timeout_ms: u64,
        /// 是否强制走纯中继（`relay_alloc` → `relay_ready`，跳过双方 LAN 宽限与 UDP P2P 打洞）。
        #[serde(default)]
        force_relay: bool,
        /// 是否显式接管正在控制目标设备的同账号其他控制端会话（`takeover`）。
        #[serde(default)]
        takeover: bool,
        /// 可选连接模式标识（`"auto"` / `"p2p_only"` / `"tcp_relay"`；旧进程缺省为 `None`）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        connection_mode: Option<String>,
    },
    /// 单次非阻塞发送 `connect_cancel` 信令帧，通知服务端与被控端立即中止挂起的建连竞赛。
    CancelConnect {
        /// 会话标识。
        session_id: String,
        /// 可选目标 9 位设备码。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_id: Option<String>,
    },
    /// 查询后台信令长连接当前是否经由显式代理建立（用于代理模式阻断物理网卡旁路）。
    GetSignalProxyActive,
    /// 查询后台局域网发现缓存中与目标 9 位设备码匹配的直连候选地址列表（供 `rcctl` 等同机客户端复用）。
    LookupLanAddrs {
        /// 目标 9 位设备码。
        target_device_id: String,
    },
    /// 通过后台信令凭证发起一次短连接 `TcpProbe` 外网地址探测（支持绑定物理出向网卡）。
    ProbeTcpExternalAddr {
        /// 可选物理出向网卡句柄（`None` 表示跟随默认路由）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        outbound_iface: Option<LocalInterface>,
        /// 超时毫秒数（服务端夹紧至 `200..=4_000`）。
        timeout_ms: u64,
    },
    /// 原子执行「发送 `tcp_punch_offer` + 等待匹配 `(session_id, nonce)` 的 `tcp_punch_coord`」。
    ExchangeTcpPunchCoord {
        /// 目标 9 位设备码。
        target_id: String,
        /// 会话标识。
        session_id: String,
        /// 本端外网 TCP 候选地址列表。
        public_tcp_addrs: Vec<String>,
        /// 本端局域网 TCP 候选地址列表。
        lan_tcp_addrs: Vec<String>,
        /// 本轮打洞尝试唯一标识。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        nonce: Option<String>,
        /// 超时毫秒数（服务端夹紧至 `200..=5_000`）。
        timeout_ms: u64,
    },
    /// 请求同账号目标被控端远程断开指定控制端会话或全部活跃控制端会话（`force_disconnect_request`）。
    ForceDisconnectRemoteDevice {
        /// 目标 9 位设备 ID。
        device_id: String,
        /// 可选指定断开的控制端设备 ID。
        #[serde(default)]
        controller_device_id: Option<String>,
        /// 可选指定断开的会话 ID。
        #[serde(default)]
        session_id: Option<String>,
    },
    /// 查询后台信令服务实时状态快照。
    GetServerStatus,
    /// 排空后台信令连接收到的设备状态变更事件队列（供代理模式 GUI 实时刷新侧栏与 P3）。
    DrainDeviceStatusEvents,
    /// 排空后台信令连接收到的同账号设备控制状态变更事件队列（`device_control_state_changed`）。
    DrainControlStateEvents,
    /// 执行「整体退出」：写 `manual-stop` 标记并优雅关闭 agent 与 daemon。
    QuitAll,
    /// 检测到磁盘二进制已更新时请求平滑重启：不写 `manual-stop` 优雅退出，由 `launchd` 拉起新版（或前台主窗可见时自拉起）。
    RestartForUpgrade,
    /// 新版本前台控制端已启动并接管 `gui.sock` 时，通知旧版本前台优雅退场（绝不再次拉起新进程）。
    ExitForUpgradeTakeover,
    /// 请求 root `rc-daemon` 独立复核 DMG 的 SHA-256 与代码签名证书钉扎，并原子替换已安装的 `RabbitControl.app`。
    InstallVerifiedUpdate {
        /// 本地待验证安装的 DMG 路径。
        dmg_path: String,
        /// 期望的 64 位小写 SHA-256 十六进制摘要。
        expected_sha256: String,
        /// 请求替换的目标 `.app` 路径（由 `rc-daemon` 按白名单独立复核）。
        target_app_path: String,
    },
    /// 请求后台立刻重新检查系统权限快照。
    TriggerPermissionCheck,
    /// 通过后台信令长连接发起 Wake-on-LAN 远程开机请求。
    RequestWol {
        /// 目标 9 位设备码。
        target_device_id: String,
        /// 超时毫秒数。
        timeout_ms: u64,
    },
    /// 查询后台信令连接缓存的同账号设备 `wol_capable` 状态映射。
    GetWolCapableSnapshot,
    /// 排空后台信令连接收到的设备 Wake-on-LAN 能力增量事件批次。
    DrainDeviceWolEvents,
    /// 向后台 `rc-host-agent` 申请临时暂停并借用指定本地 UDP 探测端口的租约（供跨进程 P2P 打洞/直连复用）。
    AcquireP2pUdpPort {
        /// 需要借用的本地 UDP 端口号。
        port: u16,
        /// 租约有效期（毫秒，服务端将按 `5_000..=60_000` 夹紧）。
        lease_ttl_ms: u64,
    },
    /// 续期已持有的跨进程 P2P UDP 端口租约。
    RenewP2pUdpPort {
        /// `AcquireP2pUdpPort` 返回的租约 ID。
        lease_id: u64,
        /// 续期后的租约有效期（毫秒）。
        lease_ttl_ms: u64,
    },
    /// 主动释放跨进程 P2P UDP 端口租约并立即恢复后台 UDP 探测槽位。
    ReleaseP2pUdpPort {
        /// `AcquireP2pUdpPort` 返回的租约 ID。
        lease_id: u64,
    },
    /// 主动断开指定或全部活跃控制端远控连接。
    DisconnectControllers {
        /// 目标会话 ID；`None` 表示断开当前全部活跃远控连接。
        #[serde(default)]
        session_id: Option<String>,
    },
    /// 通知已运行的前台 GUI（仅限 Aqua 桌面会话）弹出/刷新「本机被控中」悬浮状态窗口。
    ShowControlledPanel,
    /// 查询后台守护服务（`rc-daemon`）当前更新安装状态（用于在 120s IPC 超时后对账真实结果，消除状态分叉）。
    GetInstallUpdateStatus,
    /// 通知后台 `rc-host-agent` 非阻塞重载磁盘硬件编解码能力缓存（空闲且磁盘缺失时异步重检，绝不阻塞热路径）。
    ReloadHardwareCaps,
    /// 请求 root `rc-daemon` 以固定 argv `/sbin/shutdown` 执行系统重启或关机（仅由 `rc-daemon` 受理）。
    ExecutePowerAction {
        /// 动作类型（严格白名单 `"reboot"` | `"shutdown"`）。
        action: String,
        /// 是否请求强制关闭阻塞应用。
        #[serde(default)]
        force: bool,
    },
    /// 通过后台信令长连接向同账号目标在线设备发起远程重启 / 关机指令。
    RequestPowerAction {
        /// 目标 9 位设备码。
        target_device_id: String,
        /// 动作类型（`"reboot"` | `"shutdown"`）。
        action: String,
        /// 请求的倒计时秒数（`0..=300`）。
        #[serde(default)]
        delay_secs: u16,
        /// 是否强制关闭阻塞应用。
        #[serde(default)]
        force: bool,
        /// 超时毫秒数。
        timeout_ms: u64,
    },
    /// 通过后台信令长连接取消在途远程重启 / 关机倒计时。
    CancelPowerAction {
        /// 目标 9 位设备码。
        target_device_id: String,
        /// 请求唯一标识。
        request_id: String,
    },
    /// 查询后台信令连接缓存的同账号设备 `power_control_capable` 状态映射。
    GetPowerCapableSnapshot,
    /// 排空后台信令连接收到的设备电源能力增量与控制端电源状态更新事件批次。
    DrainPowerEvents,
}

impl std::fmt::Debug for ServiceRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ping => f.write_str("Ping"),
            Self::GetSnapshot => f.write_str("GetSnapshot"),
            Self::SetRemoteAssist { enabled } => f
                .debug_struct("SetRemoteAssist")
                .field("enabled", enabled)
                .finish(),
            Self::SetAssistFileTransfer { enabled } => f
                .debug_struct("SetAssistFileTransfer")
                .field("enabled", enabled)
                .finish(),
            Self::SetPassword { password } => f
                .debug_struct("SetPassword")
                .field("password", &password.as_deref().map(|_| "[REDACTED]"))
                .finish(),
            Self::RotateTempCode => f.write_str("RotateTempCode"),
            Self::EnsureAccessToken { failed_token } => f
                .debug_struct("EnsureAccessToken")
                .field(
                    "failed_token",
                    &failed_token.as_deref().map(|_| "[REDACTED]"),
                )
                .finish(),
            Self::RespondApproval { generation, accept } => f
                .debug_struct("RespondApproval")
                .field("generation", generation)
                .field("accept", accept)
                .finish(),
            Self::DisconnectClient => f.write_str("DisconnectClient"),
            Self::RefreshAuthAndCerts => f.write_str("RefreshAuthAndCerts"),
            Self::ReloadPrefs => f.write_str("ReloadPrefs"),
            Self::ReloadHardwareCaps => f.write_str("ReloadHardwareCaps"),
            Self::OpenMainGui => f.write_str("OpenMainGui"),
            Self::RequestConnect {
                target_id,
                timeout_ms,
                force_relay,
                takeover,
                connection_mode,
            } => f
                .debug_struct("RequestConnect")
                .field("target_id", target_id)
                .field("timeout_ms", timeout_ms)
                .field("force_relay", force_relay)
                .field("takeover", takeover)
                .field("connection_mode", connection_mode)
                .finish(),
            Self::CancelConnect {
                session_id,
                target_id,
            } => f
                .debug_struct("CancelConnect")
                .field("session_id", session_id)
                .field("target_id", target_id)
                .finish(),
            Self::GetSignalProxyActive => f.write_str("GetSignalProxyActive"),
            Self::LookupLanAddrs { target_device_id } => f
                .debug_struct("LookupLanAddrs")
                .field("target_device_id", target_device_id)
                .finish(),
            Self::ProbeTcpExternalAddr {
                outbound_iface,
                timeout_ms,
            } => f
                .debug_struct("ProbeTcpExternalAddr")
                .field("outbound_iface", outbound_iface)
                .field("timeout_ms", timeout_ms)
                .finish(),
            Self::ExchangeTcpPunchCoord {
                target_id,
                session_id,
                public_tcp_addrs,
                lan_tcp_addrs,
                nonce,
                timeout_ms,
            } => f
                .debug_struct("ExchangeTcpPunchCoord")
                .field("target_id", target_id)
                .field("session_id", session_id)
                .field("public_tcp_addrs", public_tcp_addrs)
                .field("lan_tcp_addrs", lan_tcp_addrs)
                .field("nonce", nonce)
                .field("timeout_ms", timeout_ms)
                .finish(),
            Self::ForceDisconnectRemoteDevice {
                device_id,
                controller_device_id,
                session_id,
            } => f
                .debug_struct("ForceDisconnectRemoteDevice")
                .field("device_id", device_id)
                .field("controller_device_id", controller_device_id)
                .field("session_id", session_id)
                .finish(),
            Self::GetServerStatus => f.write_str("GetServerStatus"),
            Self::DrainDeviceStatusEvents => f.write_str("DrainDeviceStatusEvents"),
            Self::DrainControlStateEvents => f.write_str("DrainControlStateEvents"),
            Self::QuitAll => f.write_str("QuitAll"),
            Self::RestartForUpgrade => f.write_str("RestartForUpgrade"),
            Self::ExitForUpgradeTakeover => f.write_str("ExitForUpgradeTakeover"),
            Self::InstallVerifiedUpdate {
                dmg_path,
                expected_sha256,
                target_app_path,
            } => f
                .debug_struct("InstallVerifiedUpdate")
                .field("dmg_path", dmg_path)
                .field("expected_sha256", expected_sha256)
                .field("target_app_path", target_app_path)
                .finish(),
            Self::TriggerPermissionCheck => f.write_str("TriggerPermissionCheck"),
            Self::RequestWol {
                target_device_id,
                timeout_ms,
            } => f
                .debug_struct("RequestWol")
                .field("target_device_id", target_device_id)
                .field("timeout_ms", timeout_ms)
                .finish(),
            Self::GetWolCapableSnapshot => f.write_str("GetWolCapableSnapshot"),
            Self::DrainDeviceWolEvents => f.write_str("DrainDeviceWolEvents"),
            Self::AcquireP2pUdpPort { port, lease_ttl_ms } => f
                .debug_struct("AcquireP2pUdpPort")
                .field("port", port)
                .field("lease_ttl_ms", lease_ttl_ms)
                .finish(),
            Self::RenewP2pUdpPort {
                lease_id,
                lease_ttl_ms,
            } => f
                .debug_struct("RenewP2pUdpPort")
                .field("lease_id", lease_id)
                .field("lease_ttl_ms", lease_ttl_ms)
                .finish(),
            Self::ReleaseP2pUdpPort { lease_id } => f
                .debug_struct("ReleaseP2pUdpPort")
                .field("lease_id", lease_id)
                .finish(),
            Self::DisconnectControllers { session_id } => f
                .debug_struct("DisconnectControllers")
                .field("session_id", session_id)
                .finish(),
            Self::ShowControlledPanel => f.write_str("ShowControlledPanel"),
            Self::GetInstallUpdateStatus => f.write_str("GetInstallUpdateStatus"),
            Self::ExecutePowerAction { action, force } => f
                .debug_struct("ExecutePowerAction")
                .field("action", action)
                .field("force", force)
                .finish(),
            Self::RequestPowerAction {
                target_device_id,
                action,
                delay_secs,
                force,
                timeout_ms,
            } => f
                .debug_struct("RequestPowerAction")
                .field("target_device_id", target_device_id)
                .field("action", action)
                .field("delay_secs", delay_secs)
                .field("force", force)
                .field("timeout_ms", timeout_ms)
                .finish(),
            Self::CancelPowerAction {
                target_device_id,
                request_id,
            } => f
                .debug_struct("CancelPowerAction")
                .field("target_device_id", target_device_id)
                .field("request_id", request_id)
                .finish(),
            Self::GetPowerCapableSnapshot => f.write_str("GetPowerCapableSnapshot"),
            Self::DrainPowerEvents => f.write_str("DrainPowerEvents"),
        }
    }
}

/// 后台守护服务（`rc-daemon`）最近一次更新安装的实时状态。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum DaemonUpdateInstallStatus {
    /// 当前无进行中或最近一次更新安装记录。
    #[default]
    Idle,
    /// 后台守护服务正在校验并安装指定 SHA-256 的安装包。
    Running {
        /// 正在安装的 DMG SHA-256（小写十六进制）。
        expected_sha256: String,
        /// 任务启动时的 Unix 秒时间戳。
        started_at_unix_sec: u64,
    },
    /// 指定 SHA-256 的安装包已成功完成原子替换。
    Succeeded {
        /// 已安装完成的 DMG SHA-256（小写十六进制）。
        expected_sha256: String,
    },
    /// 指定 SHA-256 的安装包安装失败。
    Failed {
        /// 安装失败的 DMG SHA-256（小写十六进制）。
        expected_sha256: String,
        /// 人类可读失败原因。
        message: String,
    },
}

/// 后台服务返回的 IPC 响应消息。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ServiceResponse {
    /// 通用成功应答。
    Ok,
    /// `Ping` 存活应答。
    Pong {
        /// 服务端进程 PID。
        pid: u32,
        /// 服务端当前会话类型。
        session_type: ServiceSessionType,
        /// 服务端进程启动时自身可执行文件的 SHA-256 十六进制指纹（旧版本后台缺省为 `None`）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        binary_sha256: Option<String>,
        /// 服务端进程启动时缓存的应用版本号（旧版本进程缺省为 `None`）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        app_version: Option<String>,
    },
    /// 状态快照应答。
    Snapshot(Box<AgentSnapshot>),
    /// 密码变更或临时验证码刷新应答。
    PasswordChanged {
        /// 最新生效密码。
        password: String,
        /// 是否为自定义密码。
        custom_password: bool,
    },
    /// 出站连接信令坐标应答（无物理出向网卡附加字段时沿用旧变体保持升级过渡期 100% 兼容）。
    ConnectGrant(Box<ConnectGrant>),
    /// 出站连接信令坐标扩展应答（显式补传被 `#[serde(skip)]` 跳过的 `local_udp_outbound_interface`）。
    ConnectGrantEx {
        /// 基础连接坐标与令牌。
        grant: Box<ConnectGrant>,
        /// 后台持久化 UDP 探测绑定的物理出向网卡句柄（Fake-IP TUN 绕行必需）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        local_udp_outbound_interface: Option<LocalInterface>,
    },
    /// 后台信令当前是否处于显式出站代理模式。
    SignalProxyActive {
        /// 是否激活代理。
        active: bool,
    },
    /// 后台局域网发现缓存命中的直连候选地址列表（`ip:port`）。
    LanAddrs {
        /// 候选直连地址列表（去重）。
        #[serde(default)]
        addrs: Vec<String>,
    },
    /// 短连接 `TcpProbe` 外网探测结果。
    TcpProbeResult {
        /// 探测成功结果。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        outcome: Option<TcpProbeOutcome>,
        /// 探测失败错误。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<TcpProbeError>,
    },
    /// TCP P2P 打洞协调消息应答。
    TcpPunchCoord(Box<TcpPunchCoordIncoming>),
    /// 后台信令服务器状态快照。
    ServerStatus(Box<ServerStatusSnapshot>),
    /// 后台信令连接收到的设备状态变更事件批次。
    DeviceStatusEvents(Vec<DeviceStatusEvent>),
    /// 后台信令连接收到的同账号设备控制状态变更事件批次。
    ControlStateEvents {
        /// 增量事件列表。
        events: Vec<DeviceControlStateEvent>,
    },
    /// 后台信令连接收到的设备 Wake-on-LAN 能力增量事件批次。
    DeviceWolEvents {
        /// 增量事件列表。
        events: Vec<DeviceWolCapabilityEvent>,
    },
    /// 后台信令缓存的同账号设备 `wol_capable` 映射快照。
    WolCapableSnapshot {
        /// `device_id -> wol_capable` 映射表。
        devices: HashMap<String, bool>,
    },
    /// 服务端返回的 Wake-on-LAN 远程开机结果。
    WolAck(Box<WolAckResult>),
    /// 远程开机请求失败的结构化错误。
    WolError(Box<UiError>),
    /// 最新有效的认证登录会话快照（由 `rc-daemon` 单点刷新返回）。
    AuthSession(Box<crate::auth_client::StoredAuthSession>),
    /// Refresh Token 已被吊销或需重新登录。
    ReloginRequired {
        /// 需要重新登录的原因。
        message: String,
    },
    /// 跨进程 P2P UDP 端口租约申请成功应答。
    P2pUdpPortLease {
        /// 后台 `rc-host-agent` 分配的租约唯一 ID。
        lease_id: u64,
    },
    /// 断开活跃控制端连接应答。
    ControllersDisconnected {
        /// 是否命中并触发了至少一个活跃控制端连接断开。
        disconnected: bool,
    },
    /// 后台守护服务当前更新安装状态快照应答。
    InstallUpdateStatus(DaemonUpdateInstallStatus),
    /// 远程电源指令受理确认结果。
    PowerActionAck(Box<PowerActionAckResult>),
    /// 远程电源指令失败的结构化错误。
    PowerActionError(Box<UiError>),
    /// 后台信令缓存的同账号设备 `power_control_capable` 映射快照。
    PowerCapableSnapshot {
        /// `device_id -> power_control_capable` 映射表。
        devices: HashMap<String, bool>,
    },
    /// 后台信令排空的电源能力变更与控制端状态更新事件批次。
    PowerEvents(PowerEventsBatch),
    /// 请求被拒绝或执行失败。
    Error {
        /// 人类可读错误原因。
        message: String,
    },
}

impl std::fmt::Debug for ServiceResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ok => f.write_str("Ok"),
            Self::Pong {
                pid,
                session_type,
                binary_sha256,
                app_version,
            } => f
                .debug_struct("Pong")
                .field("pid", pid)
                .field("session_type", session_type)
                .field("binary_sha256", binary_sha256)
                .field("app_version", app_version)
                .finish(),
            Self::Snapshot(snap) => f.debug_tuple("Snapshot").field(snap).finish(),
            Self::PasswordChanged {
                password: _,
                custom_password,
            } => f
                .debug_struct("PasswordChanged")
                .field("password", &"[REDACTED]")
                .field("custom_password", custom_password)
                .finish(),
            Self::ConnectGrant(grant) => f.debug_tuple("ConnectGrant").field(grant).finish(),
            Self::ConnectGrantEx {
                grant,
                local_udp_outbound_interface,
            } => f
                .debug_struct("ConnectGrantEx")
                .field("grant", grant)
                .field("local_udp_outbound_interface", local_udp_outbound_interface)
                .finish(),
            Self::SignalProxyActive { active } => f
                .debug_struct("SignalProxyActive")
                .field("active", active)
                .finish(),
            Self::LanAddrs { addrs } => f.debug_struct("LanAddrs").field("addrs", addrs).finish(),
            Self::TcpProbeResult { outcome, error } => f
                .debug_struct("TcpProbeResult")
                .field("outcome", outcome)
                .field("error", error)
                .finish(),
            Self::TcpPunchCoord(coord) => f.debug_tuple("TcpPunchCoord").field(coord).finish(),
            Self::ServerStatus(status) => f.debug_tuple("ServerStatus").field(status).finish(),
            Self::DeviceStatusEvents(events) => {
                f.debug_tuple("DeviceStatusEvents").field(events).finish()
            }
            Self::ControlStateEvents { events } => f
                .debug_struct("ControlStateEvents")
                .field("events", events)
                .finish(),
            Self::DeviceWolEvents { events } => f
                .debug_struct("DeviceWolEvents")
                .field("events", events)
                .finish(),
            Self::WolCapableSnapshot { devices } => f
                .debug_struct("WolCapableSnapshot")
                .field("devices", devices)
                .finish(),
            Self::WolAck(ack) => f.debug_tuple("WolAck").field(ack).finish(),
            Self::WolError(err) => f.debug_tuple("WolError").field(err).finish(),
            Self::AuthSession(_) => f.debug_tuple("AuthSession").field(&"[REDACTED]").finish(),
            Self::ReloginRequired { message } => f
                .debug_struct("ReloginRequired")
                .field("message", message)
                .finish(),
            Self::P2pUdpPortLease { lease_id } => f
                .debug_struct("P2pUdpPortLease")
                .field("lease_id", lease_id)
                .finish(),
            Self::ControllersDisconnected { disconnected } => f
                .debug_struct("ControllersDisconnected")
                .field("disconnected", disconnected)
                .finish(),
            Self::InstallUpdateStatus(status) => {
                f.debug_tuple("InstallUpdateStatus").field(status).finish()
            }
            Self::PowerActionAck(ack) => f.debug_tuple("PowerActionAck").field(ack).finish(),
            Self::PowerActionError(err) => f.debug_tuple("PowerActionError").field(err).finish(),
            Self::PowerCapableSnapshot { devices } => f
                .debug_struct("PowerCapableSnapshot")
                .field("devices", devices)
                .finish(),
            Self::PowerEvents(batch) => f.debug_tuple("PowerEvents").field(batch).finish(),
            Self::Error { message } => f.debug_struct("Error").field("message", message).finish(),
        }
    }
}

/// 带共享密钥鉴权信封的单条 IPC 请求。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IpcEnvelope {
    /// 与 `ipc.secret` 一致的共享密钥。
    pub secret: String,
    /// 实际请求载荷。
    pub req: ServiceRequest,
}

impl std::fmt::Debug for IpcEnvelope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IpcEnvelope")
            .field("secret", &"[REDACTED]")
            .field("req", &self.req)
            .finish()
    }
}

/// 常量时间校验客户端传入密钥是否与预期密钥一致。
pub fn verify_secret(expected: &str, provided: &str) -> bool {
    let a = expected.as_bytes();
    let b = provided.as_bytes();
    if a.is_empty() || a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub(crate) fn encode_hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

/// 流式计算指定路径文件的 SHA-256（64 位小写十六进制）；文件不存在或不可读时返回 `None`。
pub fn compute_file_sha256(path: &Path) -> Option<String> {
    use sha2::{Digest, Sha256};
    use std::io::{BufReader, Read};

    let file = std::fs::File::open(path).ok()?;
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Some(encode_hex_lower(&hasher.finalize()))
}

static CURRENT_EXE_SHA256: OnceLock<Option<String>> = OnceLock::new();

/// 在指定 `OnceLock` 槽位中首次采样并固定可执行文件 SHA-256（供启动期缓存与单测验证快照不可变性）。
pub fn resolve_cached_exe_sha256_in<F>(
    slot: &OnceLock<Option<String>>,
    resolve_exe: F,
) -> Option<String>
where
    F: FnOnce() -> Option<PathBuf>,
{
    slot.get_or_init(|| resolve_exe().and_then(|p| compute_file_sha256(&p)))
        .clone()
}

/// 返回当前进程可执行文件在启动期首次采样并固定的 SHA-256 指纹；无法定位或读取时返回 `None`。
///
/// 使用 `OnceLock` 锁定启动期快照，防止 `.app` 被热替换后错算磁盘新文件的哈希。
pub fn current_exe_sha256() -> Option<String> {
    resolve_cached_exe_sha256_in(&CURRENT_EXE_SHA256, || std::env::current_exe().ok())
}

/// 读取现有 IPC 共享密钥，或以安全随机源生成新密钥并写入 `path`。
///
/// 统一使用严格 `0600` 文件权限与 `0700` 父目录权限（root 写入系统目录时自动 `lchown` 归属绑定用户 `U:wheel`），
/// 彻底避免同机其他普通用户读取本地服务密钥；读取阶段附加 `O_NOFOLLOW` 拒绝符号链接。
pub fn read_or_create_ipc_secret(path: &Path) -> Result<String, String> {
    if let Ok(existing) = read_ipc_secret(path) {
        return Ok(existing);
    }

    use rand::rngs::OsRng;
    use rand::RngCore;
    use std::fs::OpenOptions;
    use std::io::Write;
    let mut raw = [0u8; IPC_SECRET_BYTES];
    OsRng.fill_bytes(&mut raw);
    let hex = encode_hex_lower(&raw);

    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            crate::service_manager::permissions::ensure_private_dir(parent)
                .map_err(|e| format!("创建 IPC 运行时目录失败 {}: {e}", parent.display()))?;
        }
    }

    let mut suffix = [0u8; 8];
    OsRng.fill_bytes(&mut suffix);
    let suffix_hex = encode_hex_lower(&suffix);
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("ipc.secret");
    let tmp_name = format!(".{file_name}.tmp.{}.{suffix_hex}", std::process::id());
    let tmp_path = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(tmp_name),
        _ => PathBuf::from(tmp_name),
    };
    #[cfg(unix)]
    let mode = crate::service_manager::permissions::PRIVATE_FILE_MODE;

    let write_res = (|| -> std::io::Result<()> {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(mode);
        }
        let mut file = opts.open(&tmp_path)?;
        file.write_all(format!("{hex}\n").as_bytes())?;
        file.sync_all()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(mode));
            crate::service_manager::permissions::sync_shared_system_ownership(&tmp_path);
        }
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!(
            "写入 IPC 临时密钥失败 {}: {err}",
            tmp_path.display()
        ));
    }

    // 使用 hard_link 原子抢占目标路径（仅当目标不存在时成功），彻底消除并发进程启动时的密钥脑裂；
    // 若已有同名文件但校验发现为空、损坏或为符号链接，则原子覆盖修复。
    match std::fs::hard_link(&tmp_path, path) {
        Ok(()) => {
            let _ = std::fs::remove_file(&tmp_path);
            Ok(hex)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => match read_ipc_secret(path) {
            Ok(existing) => {
                let _ = std::fs::remove_file(&tmp_path);
                Ok(existing)
            }
            Err(_) => {
                // 使用跨进程文件锁串行化损坏密钥自愈，避免两个进程并发 rename 各自保留不同内存密钥。
                let _repair_lock = match crate::file_lock::acquire_file_lock_or_err(
                    path,
                    std::time::Duration::from_secs(3),
                ) {
                    Ok(g) => g,
                    Err(err) => {
                        let _ = std::fs::remove_file(&tmp_path);
                        return Err(format!("获取 IPC 密钥修复锁失败 {}: {err}", path.display()));
                    }
                };
                if let Ok(repaired) = read_ipc_secret(path) {
                    let _ = std::fs::remove_file(&tmp_path);
                    return Ok(repaired);
                }
                if let Err(err) = std::fs::rename(&tmp_path, path) {
                    let _ = std::fs::remove_file(&tmp_path);
                    return Err(format!("修复损坏的 IPC 密钥失败 {}: {err}", path.display()));
                }
                Ok(hex)
            }
        },
        Err(_) => {
            let res = std::fs::rename(&tmp_path, path);
            if let Err(err) = res {
                let _ = std::fs::remove_file(&tmp_path);
                return Err(format!("原子落盘 IPC 密钥失败 {}: {err}", path.display()));
            }
            Ok(hex)
        }
    }
}

/// 读取并校验现有 IPC 共享密钥（至少 32 位十六进制字符，拒绝符号链接、非普通文件与超大文件）。
pub fn read_ipc_secret(path: &Path) -> Result<String, String> {
    use std::fs::OpenOptions;
    use std::io::Read;

    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            return Err(format!(
                "拒绝读取非常规文件或符号链接 IPC 密钥 {}",
                path.display()
            ));
        }
    }

    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(crate::service_manager::permissions::MACOS_O_NOFOLLOW_NONBLOCK);
    }
    let file = opts
        .open(path)
        .map_err(|e| format!("读取 IPC 密钥失败 {}: {e}", path.display()))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("读取 IPC 密钥属性失败 {}: {e}", path.display()))?;
    if !meta.file_type().is_file() {
        return Err(format!("IPC 密钥路径不是普通文件 {}", path.display()));
    }
    let mut raw = String::new();
    file.take(4096)
        .read_to_string(&mut raw)
        .map_err(|e| format!("读取 IPC 密钥内容失败 {}: {e}", path.display()))?;
    let trimmed = raw.trim();
    if trimmed.len() < 32 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("IPC 密钥格式无效或长度不足 {}", path.display()));
    }
    Ok(trimmed.to_string())
}

/// 校验 Unix Domain Socket 对端有效 UID 是否在授权主体集合内（fail-closed）。
///
/// - 用户态独立模式（`is_shared_system == false`）：仅允许与本进程相同 UID；
/// - 系统后台服务模式（`is_shared_system == true`）：仅允许 `root (0)` 或系统服务绑定的唯一桌面用户 `U`；
///   其余所有同机本地用户一律拒绝，构成共享密钥之外的第二道内核级防线。
pub(crate) fn is_peer_uid_authorized(
    peer_uid: u32,
    my_uid: u32,
    is_shared_system: bool,
    service_owner_uid: Option<u32>,
) -> bool {
    if !is_shared_system {
        return peer_uid == my_uid;
    }
    if peer_uid == 0 {
        return true;
    }
    service_owner_uid.is_some_and(|owner| owner > 0 && peer_uid == owner)
}

impl ServiceResponse {
    /// 打包 [`ConnectGrant`] 为 IPC 响应：当存在 `local_udp_outbound_interface` 时使用 `ConnectGrantEx`
    /// 显式跨进程传递，否则保持原 `ConnectGrant` 变体以兼容旧版本对端。
    pub fn from_connect_grant(grant: ConnectGrant) -> Self {
        let iface = grant.local_udp_outbound_interface.clone();
        if iface.is_some() {
            Self::ConnectGrantEx {
                grant: Box::new(grant),
                local_udp_outbound_interface: iface,
            }
        } else {
            Self::ConnectGrant(Box::new(grant))
        }
    }

    /// 从 `ConnectGrant` 或 `ConnectGrantEx` 响应中解包并还原 `local_udp_outbound_interface`。
    pub fn into_connect_grant(self) -> Option<ConnectGrant> {
        match self {
            Self::ConnectGrant(grant) => Some(*grant),
            Self::ConnectGrantEx {
                mut grant,
                local_udp_outbound_interface,
            } => {
                grant.local_udp_outbound_interface = local_udp_outbound_interface;
                Some(*grant)
            }
            _ => None,
        }
    }
}

pub mod power;
pub mod signaling_proxy;
mod transport;

pub use power::{validate_power_action_wire, PowerEventsBatch};
pub use signaling_proxy::AgentIpcSignalingProxy;
pub use transport::{is_unix_socket_listening, IpcClient, IpcServer};

#[cfg(test)]
mod tests;
