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
use crate::permissions::PermissionSnapshot;
use crate::server_config::ServerStatusSnapshot;
use crate::signal_client::{
    ActiveControllerSummary, ConnectGrant, DeviceStatusEvent, DeviceWolCapabilityEvent,
    WolAckResult,
};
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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

/// 前台 GUI 或状态栏发往后台服务的请求消息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
}

/// 后台服务返回的 IPC 响应消息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
    /// 出站连接信令坐标应答。
    ConnectGrant(Box<ConnectGrant>),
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
    /// 请求被拒绝或执行失败。
    Error {
        /// 人类可读错误原因。
        message: String,
    },
}

/// 带共享密钥鉴权信封的单条 IPC 请求。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IpcEnvelope {
    /// 与 `ipc.secret` 一致的共享密钥。
    pub secret: String,
    /// 实际请求载荷。
    pub req: ServiceRequest,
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
                let _repair_lock =
                    crate::config_paths::acquire_file_lock(path, std::time::Duration::from_secs(3));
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

#[cfg(unix)]
mod imp {
    use super::*;
    use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
    use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    const MAX_INFLIGHT_IPC: usize = 16;
    const EXCLUSIVE_BIND_RETRY_WINDOW: Duration = Duration::from_millis(500);
    const EXCLUSIVE_BIND_RETRY_INTERVAL: Duration = Duration::from_millis(100);

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum SocketProbeState {
        AbsentOrStale,
        Live,
        AccessError,
    }

    fn probe_socket_state(socket_path: &Path) -> Result<SocketProbeState, String> {
        let meta = match std::fs::symlink_metadata(socket_path) {
            Ok(m) => m,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                return Ok(SocketProbeState::AbsentOrStale)
            }
            Err(e) => {
                return Err(format!(
                    "检查既有 Unix Socket 失败 {}: {e}",
                    socket_path.display()
                ));
            }
        };
        if meta.file_type().is_dir() {
            return Err(format!(
                "socket 路径被目录占用，拒绝绑定: {}",
                socket_path.display()
            ));
        }
        // 不跟随符号链接探测，避免指向外部 socket；后续原子 rename 将直接覆盖链接本身。
        if !meta.file_type().is_socket() {
            return Ok(SocketProbeState::AbsentOrStale);
        }
        match UnixStream::connect(socket_path) {
            Ok(stream) => {
                drop(stream);
                Ok(SocketProbeState::Live)
            }
            Err(e) if matches!(e.kind(), ErrorKind::ConnectionRefused | ErrorKind::NotFound) => {
                Ok(SocketProbeState::AbsentOrStale)
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                Ok(SocketProbeState::Live)
            }
            Err(_) => Ok(SocketProbeState::AccessError),
        }
    }

    /// 探测指定 Unix Domain Socket 路径当前是否存在存活监听者（不跟随符号链接）。
    pub fn is_unix_socket_listening(socket_path: &Path) -> bool {
        matches!(probe_socket_state(socket_path), Ok(SocketProbeState::Live))
    }

    struct InflightGuard(Arc<AtomicUsize>);
    impl Drop for InflightGuard {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::AcqRel);
        }
    }

    /// 本地 Unix Domain Socket IPC 服务端。
    pub struct IpcServer {
        socket_path: PathBuf,
        sock_id: Option<(u64, u64)>,
        stop: Arc<AtomicBool>,
        inflight: Arc<AtomicUsize>,
        join: Option<JoinHandle<()>>,
    }

    impl IpcServer {
        /// 在 `socket_path` 启动单线非阻塞 accept 轮询的 IPC 服务端（原子绑定 `0600` Socket + 对端 UID 内核级校验）。
        pub fn bind<F>(socket_path: PathBuf, secret: String, handler: F) -> Result<Self, String>
        where
            F: Fn(ServiceRequest) -> ServiceResponse + Send + Sync + 'static,
        {
            Self::bind_internal(socket_path, secret, handler, false)
        }

        /// 以非抢占模式绑定 IPC 服务端：若目标路径当前已有存活监听者（经短重试窗口仍在线），
        /// 拒绝覆盖并返回错误，防止误启动或重复进程顶掉运行中的系统守护进程。
        pub fn bind_exclusive<F>(
            socket_path: PathBuf,
            secret: String,
            handler: F,
        ) -> Result<Self, String>
        where
            F: Fn(ServiceRequest) -> ServiceResponse + Send + Sync + 'static,
        {
            Self::bind_internal(socket_path, secret, handler, true)
        }

        fn bind_internal<F>(
            socket_path: PathBuf,
            secret: String,
            handler: F,
            reject_live_peer: bool,
        ) -> Result<Self, String>
        where
            F: Fn(ServiceRequest) -> ServiceResponse + Send + Sync + 'static,
        {
            use rand::rngs::OsRng;
            use rand::RngCore;

            if let Some(parent) = socket_path.parent() {
                if !parent.as_os_str().is_empty() {
                    crate::service_manager::permissions::ensure_private_dir(parent)
                        .map_err(|e| format!("创建 socket 目录失败 {}: {e}", parent.display()))?;
                }
            }
            if let Ok(meta) = std::fs::symlink_metadata(&socket_path) {
                if meta.file_type().is_dir() {
                    return Err(format!(
                        "socket 路径被目录占用，拒绝绑定: {}",
                        socket_path.display()
                    ));
                }
            }

            if reject_live_peer {
                let deadline = Instant::now() + EXCLUSIVE_BIND_RETRY_WINDOW;
                loop {
                    match probe_socket_state(&socket_path)? {
                        SocketProbeState::AbsentOrStale => break,
                        SocketProbeState::Live => {
                            if Instant::now() >= deadline {
                                return Err(format!(
                                    "已有活跃的本地服务正在监听 {}，拒绝覆盖",
                                    socket_path.display()
                                ));
                            }
                            thread::sleep(EXCLUSIVE_BIND_RETRY_INTERVAL);
                        }
                        SocketProbeState::AccessError => {
                            return Err(format!(
                                "无法探测既有 Unix Socket {} 的存活状态，已拒绝覆盖",
                                socket_path.display()
                            ));
                        }
                    }
                }
            }

            let sock_mode = crate::service_manager::permissions::PRIVATE_FILE_MODE;
            let mut rand_suffix = [0u8; 4];
            OsRng.fill_bytes(&mut rand_suffix);
            let file_name = socket_path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("ipc.sock");
            let tmp_name = format!(
                ".{file_name}.tmp.{}.{}",
                std::process::id(),
                encode_hex_lower(&rand_suffix)
            );
            let tmp_sock = socket_path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .map(|p| p.join(&tmp_name))
                .unwrap_or_else(|| PathBuf::from(&tmp_name));

            // macOS sockaddr_un.sun_path 上限 104 字节：路径允许时先在同目录以随机临时名 bind + 0600 + lchown，
            // 再原子 rename 上线，彻底消除 umask 暴露窗口与先删后绑断连间隙。
            let listener = if tmp_sock.as_os_str().len() <= 100 {
                let listener = UnixListener::bind(&tmp_sock).map_err(|e| {
                    format!("绑定临时 Unix Socket 失败 {}: {e}", tmp_sock.display())
                })?;
                let _ =
                    std::fs::set_permissions(&tmp_sock, std::fs::Permissions::from_mode(sock_mode));
                crate::service_manager::permissions::sync_shared_system_ownership(&tmp_sock);
                if let Err(e) = std::fs::rename(&tmp_sock, &socket_path) {
                    let _ = std::fs::remove_file(&tmp_sock);
                    return Err(format!(
                        "原子发布 Unix Socket 失败 {}: {e}",
                        socket_path.display()
                    ));
                }
                listener
            } else {
                if std::fs::symlink_metadata(&socket_path).is_ok() {
                    let _ = std::fs::remove_file(&socket_path);
                }
                let listener = UnixListener::bind(&socket_path)
                    .map_err(|e| format!("绑定 Unix Socket 失败 {}: {e}", socket_path.display()))?;
                let _ = std::fs::set_permissions(
                    &socket_path,
                    std::fs::Permissions::from_mode(sock_mode),
                );
                crate::service_manager::permissions::sync_shared_system_ownership(&socket_path);
                listener
            };

            let sock_id = std::fs::symlink_metadata(&socket_path)
                .ok()
                .map(|m| (m.dev(), m.ino()));
            listener
                .set_nonblocking(true)
                .map_err(|e| format!("设置 Unix Socket 非阻塞失败: {e}"))?;

            let is_shared_system = crate::config_paths::is_shared_system_path(&socket_path);
            let cached_owner_uid = if is_shared_system {
                crate::service_manager::permissions::resolve_service_owner_uid()
            } else {
                None
            };
            let stop = Arc::new(AtomicBool::new(false));
            let stop_bg = Arc::clone(&stop);
            let handler = Arc::new(handler);
            let secret = Arc::new(secret);
            let inflight = Arc::new(AtomicUsize::new(0));
            let inflight_bg = Arc::clone(&inflight);
            let sock_clone = socket_path.clone();

            let join = thread::Builder::new()
                .name(format!(
                    "rc-ipc-{}",
                    sock_clone
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("srv")
                ))
                .spawn(move || {
                    while !stop_bg.load(Ordering::Acquire) {
                        match listener.accept() {
                            Ok((mut stream, _addr)) => {
                                let reserved = {
                                    let mut cur = inflight_bg.load(Ordering::Acquire);
                                    loop {
                                        if cur >= MAX_INFLIGHT_IPC {
                                            break false;
                                        }
                                        match inflight_bg.compare_exchange_weak(
                                            cur,
                                            cur + 1,
                                            Ordering::AcqRel,
                                            Ordering::Acquire,
                                        ) {
                                            Ok(_) => break true,
                                            Err(observed) => cur = observed,
                                        }
                                    }
                                };
                                if !reserved {
                                    if let Ok(mut busy) =
                                        serde_json::to_vec(&ServiceResponse::Error {
                                            message: "本地服务并发请求过多，请稍后重试".to_string(),
                                        })
                                    {
                                        busy.push(b'\n');
                                        let _ = stream.write_all(&busy);
                                    }
                                    continue;
                                }
                                let guard = InflightGuard(Arc::clone(&inflight_bg));
                                let sec = Arc::clone(&secret);
                                let h = Arc::clone(&handler);
                                if let Err(_e) = thread::Builder::new()
                                    .name("rc-ipc-worker".to_string())
                                    .spawn(move || {
                                        let _guard = guard;
                                        handle_client_stream(
                                            stream,
                                            sec.as_str(),
                                            is_shared_system,
                                            cached_owner_uid,
                                            h.as_ref(),
                                        );
                                    })
                                {
                                    // 线程创建失败时 guard 随闭包丢弃自动归还计数。
                                }
                            }
                            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                                thread::sleep(Duration::from_millis(4));
                            }
                            Err(_) => {
                                thread::sleep(Duration::from_millis(50));
                            }
                        }
                    }
                })
                .map_err(|e| format!("启动 IPC 服务线程失败: {e}"))?;

            Ok(Self {
                socket_path,
                sock_id,
                stop,
                inflight,
                join: Some(join),
            })
        }

        /// 检查磁盘上 `socket_path` 当前的 `(dev, ino)` 是否仍与本实例绑定时一致。
        pub fn is_socket_inode_intact(&self) -> bool {
            let Some(expected_id) = self.sock_id else {
                return false;
            };
            std::fs::symlink_metadata(&self.socket_path)
                .ok()
                .map(|m| (m.dev(), m.ino()))
                == Some(expected_id)
        }

        /// 主动停止监听线程、短暂等待在途响应写回并清理 socket 文件（仅当 inode 仍属于本实例时才删除）。
        pub fn stop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(handle) = self.join.take() {
                let _ = handle.join();
            }
            if let Some(expected_id) = self.sock_id {
                let matches = std::fs::symlink_metadata(&self.socket_path)
                    .ok()
                    .map(|m| (m.dev(), m.ino()))
                    == Some(expected_id);
                if matches {
                    let _ = std::fs::remove_file(&self.socket_path);
                }
            }
            let deadline = std::time::Instant::now() + Duration::from_millis(150);
            while self.inflight.load(Ordering::Acquire) > 0 && std::time::Instant::now() < deadline
            {
                thread::sleep(Duration::from_millis(5));
            }
        }
    }

    impl Drop for IpcServer {
        fn drop(&mut self) {
            self.stop();
        }
    }

    fn verify_peer_credentials(
        stream: &UnixStream,
        is_shared_system: bool,
        cached_owner_uid: Option<u32>,
    ) -> Result<(), String> {
        #[cfg(target_os = "macos")]
        {
            let peer_uid = rc_platform_macos::unix_stream_peer_uid(stream)
                .map_err(|e| format!("无法校验 IPC 对端身份: {e}"))?;
            let my_uid = rc_platform_macos::current_effective_uid()
                .ok_or_else(|| "无法获取当前进程有效 UID".to_string())?;
            let owner_uid = if is_shared_system {
                cached_owner_uid
                    .or_else(crate::service_manager::permissions::resolve_service_owner_uid)
            } else {
                None
            };
            if is_peer_uid_authorized(peer_uid, my_uid, is_shared_system, owner_uid) {
                Ok(())
            } else {
                Err("IPC 对端身份未授权".to_string())
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (stream, is_shared_system, cached_owner_uid);
            Ok(())
        }
    }

    fn handle_client_stream<F>(
        mut stream: UnixStream,
        expected_secret: &str,
        is_shared_system: bool,
        cached_owner_uid: Option<u32>,
        handler: &F,
    ) where
        F: Fn(ServiceRequest) -> ServiceResponse,
    {
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(15)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(15)));

        if let Err(message) = verify_peer_credentials(&stream, is_shared_system, cached_owner_uid) {
            if let Ok(mut bytes) = serde_json::to_vec(&ServiceResponse::Error { message }) {
                bytes.push(b'\n');
                let _ = stream.write_all(&bytes);
                let _ = stream.flush();
            }
            return;
        }

        let Ok(cloned) = stream.try_clone() else {
            return;
        };
        let mut reader = BufReader::new(cloned.take((MAX_IPC_LINE_BYTES + 1) as u64));
        let mut line = String::new();
        let response = match reader.read_line(&mut line) {
            Ok(0) => return,
            Ok(n) if n > MAX_IPC_LINE_BYTES => ServiceResponse::Error {
                message: "IPC 请求体过大".to_string(),
            },
            Ok(_) => match serde_json::from_str::<IpcEnvelope>(line.trim_end()) {
                Ok(env) => {
                    if !verify_secret(expected_secret, &env.secret) {
                        ServiceResponse::Error {
                            message: "IPC 鉴权失败".to_string(),
                        }
                    } else {
                        handler(env.req)
                    }
                }
                Err(e) => ServiceResponse::Error {
                    message: format!("IPC 请求解析失败: {e}"),
                },
            },
            Err(e) => ServiceResponse::Error {
                message: format!("IPC 读取失败: {e}"),
            },
        };

        if let Ok(mut bytes) = serde_json::to_vec(&response) {
            bytes.push(b'\n');
            let _ = stream.write_all(&bytes);
            let _ = stream.flush();
        }
    }

    /// 本地 Unix Domain Socket IPC 客户端。
    pub struct IpcClient;

    impl IpcClient {
        /// 向指定 Unix Socket 发送单次 IPC 请求并等待响应。
        pub fn call(
            socket_path: &Path,
            secret_path: &Path,
            req: ServiceRequest,
            timeout: Duration,
        ) -> Result<ServiceResponse, String> {
            let secret = read_ipc_secret(secret_path)?;
            Self::call_with_secret(socket_path, &secret, req, timeout)
        }

        /// 使用内存中的共享密钥向指定 Unix Socket 发送单次 IPC 请求。
        pub fn call_with_secret(
            socket_path: &Path,
            secret: &str,
            req: ServiceRequest,
            timeout: Duration,
        ) -> Result<ServiceResponse, String> {
            let mut stream = UnixStream::connect(socket_path)
                .map_err(|e| format!("连接本地服务失败 {}: {e}", socket_path.display()))?;
            let _ = stream.set_read_timeout(Some(timeout));
            let _ = stream.set_write_timeout(Some(timeout));

            let envelope = IpcEnvelope {
                secret: secret.to_string(),
                req,
            };
            let mut payload =
                serde_json::to_vec(&envelope).map_err(|e| format!("序列化 IPC 请求失败: {e}"))?;
            payload.push(b'\n');
            stream
                .write_all(&payload)
                .map_err(|e| format!("发送 IPC 请求失败: {e}"))?;
            stream
                .flush()
                .map_err(|e| format!("刷新 IPC 请求失败: {e}"))?;

            let mut reader = BufReader::new(stream.take((MAX_IPC_LINE_BYTES + 1) as u64));
            let mut line = String::new();
            let n = reader
                .read_line(&mut line)
                .map_err(|e| format!("读取 IPC 响应失败: {e}"))?;
            if n == 0 {
                return Err("本地服务提前关闭连接".to_string());
            }
            if n > MAX_IPC_LINE_BYTES {
                return Err("本地服务响应体积超限".to_string());
            }
            serde_json::from_str::<ServiceResponse>(line.trim_end())
                .map_err(|e| format!("解析 IPC 响应失败: {e}"))
        }
    }
}

#[cfg(not(unix))]
mod imp {
    use super::*;
    use std::path::PathBuf;
    use std::time::Duration;

    /// 探测指定 Unix Domain Socket 路径当前是否存在存活监听者（非 Unix 平台恒返回 `false`）。
    pub fn is_unix_socket_listening(_socket_path: &Path) -> bool {
        false
    }

    /// 非 Unix 平台 IPC 服务端占位桩。
    pub struct IpcServer;

    impl IpcServer {
        /// 非 Unix 平台暂不支持 Unix Domain Socket IPC。
        pub fn bind<F>(_socket_path: PathBuf, _secret: String, _handler: F) -> Result<Self, String>
        where
            F: Fn(ServiceRequest) -> ServiceResponse + Send + Sync + 'static,
        {
            Err("当前平台暂不支持本地后台服务 Unix Socket IPC".to_string())
        }

        /// 非 Unix 平台暂不支持 Unix Domain Socket IPC。
        pub fn bind_exclusive<F>(
            _socket_path: PathBuf,
            _secret: String,
            _handler: F,
        ) -> Result<Self, String>
        where
            F: Fn(ServiceRequest) -> ServiceResponse + Send + Sync + 'static,
        {
            Err("当前平台暂不支持本地后台服务 Unix Socket IPC".to_string())
        }

        /// 非 Unix 平台占位 inode 校验。
        pub fn is_socket_inode_intact(&self) -> bool {
            true
        }

        /// 占位停止方法。
        pub fn stop(&mut self) {}
    }

    /// 非 Unix 平台 IPC 客户端占位桩。
    pub struct IpcClient;

    impl IpcClient {
        /// 非 Unix 平台返回平台不支持错误。
        pub fn call(
            _socket_path: &Path,
            _secret_path: &Path,
            _req: ServiceRequest,
            _timeout: Duration,
        ) -> Result<ServiceResponse, String> {
            Err("当前平台暂不支持本地后台服务 Unix Socket IPC".to_string())
        }

        /// 非 Unix 平台返回平台不支持错误。
        pub fn call_with_secret(
            _socket_path: &Path,
            _secret: &str,
            _req: ServiceRequest,
            _timeout: Duration,
        ) -> Result<ServiceResponse, String> {
            Err("当前平台暂不支持本地后台服务 Unix Socket IPC".to_string())
        }
    }
}

pub use imp::{is_unix_socket_listening, IpcClient, IpcServer};

#[cfg(test)]
mod tests;
