//! 应用状态管理（T21 API 契约 §6 / `08-ui-design.md` §6.0 & §8.1）。
//!
//! 持有当前唯一活动会话（代际号 + `SessionHandle` + `CAMetalLayer` 保活租约状态机 +
//! 最新 stage 物理矩形）以及 §6.0 mock 设备表单一数据源。
//!
//! 全模块 `#![deny(unsafe_code)]`：通过 [`rc_ui::session_bridge::LayerLease`] 持有底层
//! 渲染器强引用，确保任意派发到主线程的 `attach_layer` / `sync_layer_frame` / `detach_layer`
//! 闭包执行时 `CAMetalLayer` 必然存活；通过会话代际号 `id` 防止旧会话闭包误操作新会话。

#![deny(unsafe_code)]

use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use rc_ui::app_prefs::{self, AppPrefs, ConnectionMode};
use rc_ui::auth_client::{self, AuthMaintainerHandle, AuthSessionManager};
use rc_ui::cert_manager::{self, CertManager};
use rc_ui::host_bridge::{
    self, ActiveControllerSession, HostApprovalPrompt, HostHandle, HostUpdate,
};
use rc_ui::input_bridge::UiInputEvent;
use rc_ui::lan_discovery::{self, LanDiscoveryHandle};
use rc_ui::metal_attach::Frame;
use rc_ui::server_config::{self, ServerConfig, ServerStatusSnapshot};
use rc_ui::service_ipc::AgentSnapshot;
use rc_ui::session_bridge::{LayerLease, SessionHandle, SessionInputHandle, SessionUpdate};
use rc_ui::signal_client::SignalClientHandle;
use rc_ui::ui_error::UiError;

/// §6.0 侧栏设备条目（IPC 序列化字段与 `mock.js` 保持一致）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceEntry {
    /// 路由用设备标识（非展示文案）。
    pub id: &'static str,
    /// 展示名称（逐字取自 `08-ui-design.md` §6.0）。
    pub name: &'static str,
    /// 设备类型（`"windows"` / `"mac"`）。
    pub kind: &'static str,
    /// Lucide 图标名（`"app-window"` / `"laptop"`）。
    pub icon: &'static str,
    /// 在线状态。
    pub online: bool,
    /// 是否本机。
    pub is_local: bool,
}

/// `CAMetalLayer` 在 `"session"` 窗口 `NSView` 上的挂载状态机。
#[derive(Debug, Clone, Default)]
pub enum LayerAttachment {
    /// 未挂载（假后端、尚未收到 `Negotiated`、挂载失败或已摘除）。
    #[default]
    None,
    /// 已派发主线程 `attach_layer` 闭包，等待执行结果；持有租约保活渲染器。
    Attaching(LayerLease),
    /// 主线程 `attach_layer` 已成功返回；持有租约保活渲染器。
    Attached(LayerLease),
}

impl LayerAttachment {
    /// 是否处于未挂载状态。
    pub fn is_none(&self) -> bool {
        matches!(self, Self::None)
    }

    /// 取出当前持有的保活租约（用于摘除），并将状态复位为 [`Self::None`]。
    pub fn take_lease(&mut self) -> Option<LayerLease> {
        match std::mem::replace(self, Self::None) {
            Self::None => None,
            Self::Attaching(lease) | Self::Attached(lease) => Some(lease),
        }
    }

    /// 若已确认挂载，返回租约副本（供 `sync_layer_frame` 保活）。
    pub fn attached_lease(&self) -> Option<LayerLease> {
        match self {
            Self::Attached(lease) => Some(lease.clone()),
            Self::None | Self::Attaching(_) => None,
        }
    }

    /// 当前是否正处于对 `lease` 的待挂载状态。
    pub fn is_attaching(&self, lease: &LayerLease) -> bool {
        matches!(self, Self::Attaching(cur) if cur.same_layer(lease))
    }

    /// 当前是否已确认挂载 `lease`。
    pub fn is_attached(&self, lease: &LayerLease) -> bool {
        matches!(self, Self::Attached(cur) if cur.same_layer(lease))
    }
}

/// 主线程完成 `attach_layer` 尝试后的状态收敛结论。
#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CompleteAttachOutcome {
    /// 挂载成功且会话仍有效；若期间 `stage_rect` 更新过矩形，则携带最新 `Frame` 供主线程补同步。
    Attached {
        /// 若在 `attach_layer` 执行间隙收到新的 stage 矩形，则立即同步该值。
        updated_frame: Option<Frame>,
    },
    /// 窗口缺失 / `ns_view()` 失败 / `attach_layer` 返回错误，已回滚为未挂载。
    Failed,
    /// `attach_layer` 执行期间会话已被断开或替换，主线程须立刻 `detach_layer` 避免残留子层。
    MustDetachNow,
}

/// 当前活动会话状态（泛型 `H` 默认为 [`SessionHandle`]，便于无窗口状态机回归单测）。
/// 当前会话生效的工具通道权限快照（IPC `camelCase`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolPermissionsSnapshot {
    /// 是否允许使用 W2 文件传输通道。
    pub allow_file_transfer: bool,
    /// 是否允许使用 W3 远程终端通道。
    pub allow_terminal: bool,
    /// 是否允许使用 W4 端口映射通道。
    pub allow_port_map: bool,
}

impl Default for ToolPermissionsSnapshot {
    fn default() -> Self {
        Self {
            allow_file_transfer: true,
            allow_terminal: true,
            allow_port_map: true,
        }
    }
}

impl From<rc_session::ToolPermissions> for ToolPermissionsSnapshot {
    fn from(p: rc_session::ToolPermissions) -> Self {
        Self {
            allow_file_transfer: p.allow_file_transfer,
            allow_terminal: p.allow_terminal,
            allow_port_map: p.allow_port_map,
        }
    }
}

/// W3 远程终端锁屏验证状态快照（IPC `camelCase`）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalLockStateSnapshot {
    /// 当前是否要求输入系统密码后才可使用 W3 远程终端。
    pub required: bool,
    /// 本会话内是否已完成系统密码验证（或本就在未锁屏下连接/已物理解锁）。
    pub unlocked: bool,
    /// 被控端当前桌面用户名（LoginWindow 阶段可能为 `None`）。
    pub username: Option<String>,
    /// 失败次数触发退避冷却时，剩余等待秒数（`0` 表示可立即提交）。
    pub retry_after_secs: u32,
    /// 本机登录钥匙串中是否已存有该设备的系统密码。
    pub has_saved_password: bool,
    /// 当前会话设备键（用于清除钥匙串记住条目）。
    pub device_key: Option<String>,
    /// 当前会话是否允许使用远程终端（非 Owner 远程协助固定为 `false`）。
    pub allow_terminal: bool,
}

impl Default for TerminalLockStateSnapshot {
    fn default() -> Self {
        Self {
            required: false,
            unlocked: false,
            username: None,
            retry_after_secs: 0,
            has_saved_password: false,
            device_key: None,
            allow_terminal: true,
        }
    }
}

/// 当前活动远控会话的控制端元数据（用于主窗状态显示、壁纸归档与中继热切换）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ActiveSessionMeta {
    /// 原始连接目标（`ip:port` 或 9 位设备码）。
    pub target: String,
    /// 用于 `device_snapshots` 与壁纸缓存的规范化设备键。
    pub device_key: String,
    /// 设备显示名称。
    pub device_name: String,
    /// 可用于安全中转重连的 9 位设备码（若已知）。
    pub relay_target_id: Option<String>,
    /// 本次会话重连参数（切换安全中转开关时复用）。
    pub password: Option<String>,
    /// 请求画面宽度。
    pub width: u32,
    /// 请求画面高度。
    pub height: u32,
    /// 请求目标帧率。
    pub fps: u32,
    /// 请求目标码率（bps）。
    pub bitrate_bps: u32,
    /// 是否优先硬件编解码。
    pub prefer_hardware: bool,
    /// 是否启用双向剪贴板同步。
    pub clipboard_enabled: bool,
    /// 是否启用远端音频。
    pub audio_enabled: bool,
    /// 是否强制走中继。
    pub force_relay: bool,
    /// 本次会话连接路由模式（`Auto` / `P2pOnly` / `TcpRelay`）。
    pub connection_mode: ConnectionMode,
    /// 当前是否处于桌面媒体活跃渲染态（纯工具模式或降级无头时为 `false`）。
    pub media_active: bool,
    /// 当前会话阶段（`"connecting"` / `"connected"` / `"reconnecting"`）。
    pub phase: String,
    /// 是否为纯工具无头会话（未开启视频采集/解码管线）。
    pub tools_only: bool,
    /// 本次会话是否开启端到端 mTLS 加密握手。
    pub encrypt_connection: bool,
    /// 当前会话实际 negotiated 是否激活了 mTLS/E2EE。
    pub mtls_active: bool,
    /// 对端设备证书 SHA-256 指纹（启用 mTLS 时由握手提取）。
    pub peer_cert_fingerprint: Option<String>,
    /// 握手是否已成功协商。
    pub connected: bool,
    /// 协商后的传输方式标签（`"UDP LAN"` / `"UDP P2P"` / `"Relay"`）。
    pub transport: Option<String>,
    /// 当前会话由被控端下发的工具通道权限状态。
    pub tool_permissions: ToolPermissionsSnapshot,
}

/// 面向主窗前端展示的当前活动会话只读状态快照（`get_active_session_info` / `session://active-state`）。
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ActiveSessionInfo {
    /// 当前是否存在未断开的活动会话。
    pub active: bool,
    /// 原始连接目标。
    pub target: Option<String>,
    /// 规范化设备键。
    pub device_key: Option<String>,
    /// 设备名称。
    pub device_name: Option<String>,
    /// 是否观看模式。
    pub watch_only: bool,
    /// 是否已完成握手并正在远控中。
    pub connected: bool,
    /// 当前传输方式标签。
    pub transport: Option<String>,
    /// 是否已启用强制中继模式。
    pub force_relay: bool,
    /// 当前是否处于桌面媒体渲染活跃态。
    pub media_active: bool,
    /// 当前会话阶段（`"connecting"` / `"connected"` / `"reconnecting"` / `""`）。
    pub phase: String,
    /// 当前会话连接路由模式（`"auto"` / `"p2p_only"` / `"tcp_relay"`）。
    pub connection_mode: ConnectionMode,
    /// 本次会话是否启用端到端 mTLS 加密。
    pub encrypt_connection: bool,
    /// 当前握手实际激活的 mTLS 状态。
    pub mtls_active: bool,
    /// 对端设备证书 SHA-256 指纹。
    pub peer_cert_fingerprint: Option<String>,
    /// 当前会话生效的工具通道权限（供主窗/会话窗/文件传输窗实时门控）。
    pub tool_permissions: ToolPermissionsSnapshot,
}

impl ActiveSessionInfo {
    /// 返回空会话（未控制任何设备）快照。
    pub fn inactive() -> Self {
        Self::default()
    }

    /// 由保存的会话元数据构造自动重连中快照。
    pub fn reconnecting_from_meta(watch_only: bool, meta: &ActiveSessionMeta) -> Self {
        Self {
            active: true,
            target: (!meta.target.is_empty()).then(|| meta.target.clone()),
            device_key: (!meta.device_key.is_empty()).then(|| meta.device_key.clone()),
            device_name: (!meta.device_name.is_empty()).then(|| meta.device_name.clone()),
            watch_only,
            connected: false,
            transport: None,
            force_relay: meta.force_relay,
            media_active: meta.media_active,
            phase: "reconnecting".to_string(),
            connection_mode: meta.connection_mode,
            encrypt_connection: meta.encrypt_connection,
            mtls_active: false,
            peer_cert_fingerprint: None,
            tool_permissions: meta.tool_permissions,
        }
    }

    /// 由保存的会话元数据构造信令/安全协商中快照。
    pub fn connecting_from_meta(watch_only: bool, meta: &ActiveSessionMeta) -> Self {
        Self {
            active: true,
            target: (!meta.target.is_empty()).then(|| meta.target.clone()),
            device_key: (!meta.device_key.is_empty()).then(|| meta.device_key.clone()),
            device_name: (!meta.device_name.is_empty()).then(|| meta.device_name.clone()),
            watch_only,
            connected: false,
            transport: None,
            force_relay: meta.force_relay,
            media_active: !meta.tools_only,
            phase: "connecting".to_string(),
            connection_mode: meta.connection_mode,
            encrypt_connection: meta.encrypt_connection,
            mtls_active: false,
            peer_cert_fingerprint: None,
            tool_permissions: meta.tool_permissions,
        }
    }
}

/// 自动重连任务活跃令牌 RAII 守卫：退出时仅通过 `compare_exchange(token, 0)` 释放自身所有权，
/// 绝不误清已被后代重连任务接管的活跃令牌。
pub struct AutoReconnectActiveGuard {
    active: Arc<AtomicU64>,
    token: u64,
}

impl AutoReconnectActiveGuard {
    /// 读取本守卫持有的单调递增任务令牌（仅供测试断言）。
    #[cfg(test)]
    pub fn token(&self) -> u64 {
        self.token
    }
}

impl Drop for AutoReconnectActiveGuard {
    fn drop(&mut self) {
        let _ = self
            .active
            .compare_exchange(self.token, 0, Ordering::AcqRel, Ordering::Acquire);
    }
}

pub struct ActiveSession<H = SessionHandle> {
    /// 进程内单调递增会话代际号，防止旧会话的主线程闭包误操作新会话。
    pub id: u64,
    /// 后台会话线程句柄（Drop 时自动发 `Disconnect` 并 join）。
    pub handle: H,
    /// 是否观看模式（只读，不注入输入）。
    pub watch_only: bool,
    /// 是否已发起 `Disconnect`（幂等防重入，并阻止后续挂载/尺寸同步）。
    pub disconnecting: bool,
    /// `CAMetalLayer` 挂载状态与保活租约。
    pub layer_state: LayerAttachment,
    /// 最近一次前端上报并换算为物理像素的 stage 矩形（原始 stage 容器，未裁切黑边）。
    pub last_stage_frame: Option<Frame>,
    /// 握手裁定的远端视频分辨率 `(width, height)`；用于 aspect-fit 视口与指针归一化对齐。
    pub video_size: Option<(u32, u32)>,
    /// 无锁打包的远端视频分辨率 `(width << 32) | height`，供输入快路径读取。
    pub video_size_packed: Arc<AtomicU64>,
    /// 当前活动会话是否已触发过 W4 持久化端口映射自动恢复。
    pub portmaps_restored: bool,
    /// 最近一次收到的被控端锁屏与采集挂起状态 `(locked, capture_suspended)`（供晚挂载 S1 窗口同步）。
    pub host_screen_state: Option<(bool, bool)>,
    /// W3 远程终端锁屏密码验证状态快照。
    pub terminal_lock_state: TerminalLockStateSnapshot,
    /// 若失败次数触发冷却退避，记录本地单调截止时刻（每次查询按当前时刻动态计算剩余秒数）。
    pub terminal_cooldown_until: Option<std::time::Instant>,
    /// 待在 `TerminalUnlockResult { ok: true }` 确认后才写入钥匙串的 `(device_key, password)`。
    /// 两者均使用 `Zeroizing<String>` 托管，析构/拆解字段时自动擦除堆内存，无需为 `ActiveSession` 手写 `Drop`。
    pub pending_terminal_remember: Option<(zeroize::Zeroizing<String>, zeroize::Zeroizing<String>)>,
    /// 当前是否有一笔静默自动填充（钥匙串）校验正在进行中。
    pub terminal_auto_unlock_in_flight: bool,
    /// 单调递增终端解锁操作代际号：防止自动解锁异步读钥匙串间隙被手动提交或状态切换竞争复用。
    pub terminal_unlock_seq: u64,
    /// 会话控制端元数据。
    pub meta: ActiveSessionMeta,
}

impl<H> ActiveSession<H> {
    /// 构造新建活动会话（初始未挂载、未断开）。
    pub fn new(id: u64, handle: H, watch_only: bool) -> Self {
        Self {
            id,
            handle,
            watch_only,
            disconnecting: false,
            layer_state: LayerAttachment::None,
            last_stage_frame: None,
            video_size: None,
            video_size_packed: Arc::new(AtomicU64::new(0)),
            portmaps_restored: false,
            host_screen_state: None,
            terminal_lock_state: TerminalLockStateSnapshot::default(),
            terminal_cooldown_until: None,
            pending_terminal_remember: None,
            terminal_auto_unlock_in_flight: false,
            terminal_unlock_seq: 0,
            meta: ActiveSessionMeta::default(),
        }
    }

    /// 设置或清除终端密码防爆破冷却截止时刻。
    pub fn set_terminal_cooldown(&mut self, retry_after_secs: u32, now: std::time::Instant) {
        if retry_after_secs > 0 {
            self.terminal_cooldown_until =
                Some(now + std::time::Duration::from_secs(u64::from(retry_after_secs)));
            self.terminal_lock_state.retry_after_secs = retry_after_secs;
        } else {
            self.terminal_cooldown_until = None;
            self.terminal_lock_state.retry_after_secs = 0;
        }
    }

    /// 按指定时刻计算当前会话的终端锁屏验证状态快照（动态递减冷却剩余秒数）。
    pub fn terminal_lock_snapshot_at(&self, now: std::time::Instant) -> TerminalLockStateSnapshot {
        let mut snap = self.terminal_lock_state.clone();
        snap.allow_terminal = self.meta.tool_permissions.allow_terminal;
        snap.retry_after_secs = match self.terminal_cooldown_until {
            Some(until) if until > now => {
                let rem = until.saturating_duration_since(now);
                let secs = rem
                    .as_secs()
                    .saturating_add(u64::from(rem.subsec_nanos() > 0));
                u32::try_from(secs).unwrap_or(u32::MAX)
            }
            _ => 0,
        };
        snap
    }

    /// 清空并擦除内存中的待记忆终端系统密码。
    pub fn clear_pending_terminal_remember(&mut self) {
        let _ = self.pending_terminal_remember.take();
    }

    /// 写入会话元数据。
    pub fn set_meta(&mut self, meta: ActiveSessionMeta) {
        self.meta = meta;
    }

    /// 导出前端展示所需的会话状态快照。
    pub fn info(&self) -> ActiveSessionInfo {
        if self.disconnecting {
            return ActiveSessionInfo::inactive();
        }
        ActiveSessionInfo {
            active: true,
            target: (!self.meta.target.is_empty()).then(|| self.meta.target.clone()),
            device_key: (!self.meta.device_key.is_empty()).then(|| self.meta.device_key.clone()),
            device_name: (!self.meta.device_name.is_empty()).then(|| self.meta.device_name.clone()),
            watch_only: self.watch_only,
            connected: self.meta.connected,
            transport: self.meta.transport.clone(),
            force_relay: self.meta.force_relay,
            media_active: self.meta.media_active,
            phase: self.meta.phase.clone(),
            connection_mode: self.meta.connection_mode,
            encrypt_connection: self.meta.encrypt_connection,
            mtls_active: self.meta.mtls_active,
            peer_cert_fingerprint: self.meta.peer_cert_fingerprint.clone(),
            tool_permissions: self.meta.tool_permissions,
        }
    }

    /// 记录握手裁定的远端视频分辨率。
    pub fn set_video_size(&mut self, width: u32, height: u32) {
        if width > 0 && height > 0 {
            self.video_size = Some((width, height));
            self.video_size_packed
                .store(pack_video_size(width, height), Ordering::Release);
        }
    }

    /// 计算当前应同步给 `CAMetalLayer` 与 `MetalRenderer` 的等比居中物理矩形。
    pub fn effective_layer_frame(&self, fallback: Frame) -> Frame {
        let stage = self.last_stage_frame.unwrap_or(fallback);
        match self.video_size {
            Some((vw, vh)) if vw > 0 && vh > 0 => stage.fit_aspect(vw, vh),
            _ => stage,
        }
    }

    /// 计算传给 `SessionCommand::StageRect`（进而设置 `CAMetalLayer.drawableSize`）的上界裁剪尺寸：
    /// 当窗口物理分辨率超过远端视频分辨率时按视频宽高钳制，避免 Retina 屏按 2x 放大低清远端纹理（4x GPU 填充开销）。
    pub fn capped_stage_rect_size(&self, effective: Frame) -> (u32, u32) {
        let phys_w = effective.width.round() as u32;
        let phys_h = effective.height.round() as u32;
        cap_drawable_size_to_video(phys_w, phys_h, self.video_size)
    }

    /// 在收到 `Negotiated` 且持有硬件 `LayerLease` 时进入 `Attaching` 态，返回主线程挂载参数。
    pub fn begin_attach(
        &mut self,
        lease: LayerLease,
        fallback_frame: Frame,
    ) -> Option<(u64, LayerLease, Frame)> {
        if self.disconnecting || !self.layer_state.is_none() {
            return None;
        }
        self.layer_state = LayerAttachment::Attaching(lease.clone());
        let frame = self.effective_layer_frame(fallback_frame);
        Some((self.id, lease, frame))
    }

    /// 关闭 S1 窗口但保留底层无头工具会话时，将图层状态复位为 `None` 并返回待主线程摘除的 `LayerLease`。
    pub fn reset_layer_for_headless(&mut self) -> Option<LayerLease> {
        let prev = std::mem::replace(&mut self.layer_state, LayerAttachment::None);
        match prev {
            LayerAttachment::Attached(lease) | LayerAttachment::Attaching(lease) => Some(lease),
            LayerAttachment::None => None,
        }
    }
}

/// 主线程执行 `attach_layer` 前复核：仅当 `sid` 仍为当前未断开会话且处于 `Attaching(lease)`
/// 时返回本次挂载应使用的最新等比物理 `Frame`；否则返回 `None` 跳过挂载。
#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
pub fn should_attach_on_main_thread<H>(
    slot: &Mutex<Option<ActiveSession<H>>>,
    sid: u64,
    lease: &LayerLease,
    fallback_frame: Frame,
) -> Option<Frame> {
    let guard = slot.lock().unwrap_or_else(|e| e.into_inner());
    let active = guard.as_ref()?;
    if active.id == sid && !active.disconnecting && active.layer_state.is_attaching(lease) {
        Some(active.effective_layer_frame(fallback_frame))
    } else {
        None
    }
}

/// 主线程完成 `attach_layer` 后收敛状态机：
/// - `attach_ok == false`：若仍为同一会话且处于 `Attaching`，回滚为 `LayerAttachment::None`，
///   确保后续 `teardown_session` 不会对未挂载的 layer 派发 `detach_layer`；
/// - `attach_ok == true` 且会话仍有效：转入 `LayerAttachment::Attached(lease)`；
/// - `attach_ok == true` 但会话在挂载期间已被断开/替换：返回 [`CompleteAttachOutcome::MustDetachNow`]，
///   由主线程在持有 `lease` 期间立刻 `detach_layer`。
pub fn complete_attach_on_main_thread<H>(
    slot: &Mutex<Option<ActiveSession<H>>>,
    sid: u64,
    lease: LayerLease,
    attached_frame: Frame,
    attach_ok: bool,
) -> CompleteAttachOutcome {
    let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
    if !attach_ok {
        if let Some(active) = guard.as_mut() {
            if active.id == sid && active.layer_state.is_attaching(&lease) {
                active.layer_state = LayerAttachment::None;
            }
        }
        return CompleteAttachOutcome::Failed;
    }

    if let Some(active) = guard.as_mut() {
        if active.id == sid && !active.disconnecting && active.layer_state.is_attaching(&lease) {
            active.layer_state = LayerAttachment::Attached(lease);
            let updated_frame = active
                .last_stage_frame
                .map(|_| active.effective_layer_frame(attached_frame))
                .filter(|f| *f != attached_frame);
            return CompleteAttachOutcome::Attached { updated_frame };
        }
    }

    CompleteAttachOutcome::MustDetachNow
}

/// 将 `drawableSize` 上限钳制到远端视频源分辨率，保持长宽比。
///
/// Cocoa `NSView.frame` 仍使用 `effective` 逻辑/物理视口（由 `CAMetalLayer` 合成拉伸填充视口），
/// 仅 `MetalRenderer::resize` 所需的底层 `drawableSize` 不需要超过源视频像素数。
pub fn cap_drawable_size_to_video(
    width: u32,
    height: u32,
    video_size: Option<(u32, u32)>,
) -> (u32, u32) {
    if width == 0 || height == 0 {
        return (width, height);
    }
    let Some((vw, vh)) = video_size else {
        return (width, height);
    };
    if vw == 0 || vh == 0 || (width <= vw && height <= vh) {
        return (width, height);
    }
    let scale = (f64::from(vw) / f64::from(width)).min(f64::from(vh) / f64::from(height));
    let capped_w = (f64::from(width) * scale).round().max(1.0) as u32;
    let capped_h = (f64::from(height) * scale).round().max(1.0) as u32;
    (capped_w.min(vw), capped_h.min(vh))
}

#[inline]
pub fn pack_video_size(width: u32, height: u32) -> u64 {
    (u64::from(width) << 32) | u64::from(height)
}

#[inline]
pub fn unpack_video_size(packed: u64) -> Option<(u32, u32)> {
    if packed == 0 {
        return None;
    }
    let w = (packed >> 32) as u32;
    let h = packed as u32;
    (w > 0 && h > 0).then_some((w, h))
}

/// 独立于 `AppState::session` 的高频键鼠输入快路径目标句柄（供 `send_input_event` 无锁/低锁直达队列）。
#[derive(Clone)]
pub struct ActiveInputTarget {
    /// 对应活动会话代际号 `ActiveSession::id`。
    pub sid: u64,
    /// 轻量可克隆会话输入句柄（内部直接推入 `BoundedInputQueue` 并按需唤醒发送传输）。
    pub input: SessionInputHandle,
    /// 无锁打包的远端视频分辨率 `(width << 32) | height`。
    pub video_size_packed: Arc<AtomicU64>,
}

impl ActiveInputTarget {
    /// 读取最新远端视频分辨率。
    #[inline]
    pub fn video_size(&self) -> Option<(u32, u32)> {
        unpack_video_size(self.video_size_packed.load(Ordering::Acquire))
    }
}

impl ActiveSession<SessionHandle> {
    /// 提取用于高频键鼠输入的轻量目标句柄（脱离 `AppState::session` 锁）。
    pub fn input_target(&self) -> ActiveInputTarget {
        ActiveInputTarget {
            sid: self.id,
            input: self.handle.input_handle(),
            video_size_packed: Arc::clone(&self.video_size_packed),
        }
    }
}

/// 处理 `stage_rect`：更新 `last_stage_frame`、按视频宽高比算出等比居中视口并转发会话命令，
/// 在已确认挂载时返回 `(sid, LayerLease, effective_frame)` 供主线程安全同步 `CALayer` frame。
#[cfg(test)]
pub fn prepare_stage_rect<H>(
    slot: &Mutex<Option<ActiveSession<H>>>,
    frame: Frame,
    send_stage_rect: impl FnOnce(&H, Frame),
) -> Option<(u64, LayerLease, Frame)> {
    let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
    let active = guard.as_mut()?;
    if active.disconnecting {
        return None;
    }
    active.last_stage_frame = Some(frame);
    let effective = active.effective_layer_frame(frame);
    send_stage_rect(&active.handle, effective);
    active
        .layer_state
        .attached_lease()
        .map(|lease| (active.id, lease, effective))
}

/// 与 [`prepare_stage_rect`] 语义相同，但回调直接接收按远端视频分辨率钳制后的 `(cap_w, cap_h)` 供 `SessionCommand::StageRect` 使用。
pub fn prepare_stage_rect_capped<H>(
    slot: &Mutex<Option<ActiveSession<H>>>,
    frame: Frame,
    send_stage_rect: impl FnOnce(&H, u32, u32),
) -> Option<(u64, LayerLease, Frame)> {
    let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
    let active = guard.as_mut()?;
    if active.disconnecting {
        return None;
    }
    active.last_stage_frame = Some(frame);
    let effective = active.effective_layer_frame(frame);
    let (cap_w, cap_h) = active.capped_stage_rect_size(effective);
    send_stage_rect(&active.handle, cap_w, cap_h);
    active
        .layer_state
        .attached_lease()
        .map(|lease| (active.id, lease, effective))
}

/// 主线程执行 `sync_layer_frame` 前复核：仅当 `sid` 仍为当前未断开会话且 `lease` 仍已挂载时返回 `true`。
pub fn should_sync_layer_on_main_thread<H>(
    slot: &Mutex<Option<ActiveSession<H>>>,
    sid: u64,
    lease: &LayerLease,
) -> bool {
    let guard = slot.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .as_ref()
        .is_some_and(|a| a.id == sid && !a.disconnecting && a.layer_state.is_attached(lease))
}

/// 发起 `SessionCommand::Disconnect`：
/// - 幂等标记 `disconnecting = true`；
/// - 若存在待挂载/已挂载的 `LayerLease`，将其移交调用方在主线程先 `detach_layer`（期间租约保活
///   `MetalRenderer`，即使并发 `open_session` 替换并 drop 旧会话也不会 UAF），再按 `sid` 核对发送
///   `Disconnect`；
/// - 否则在持锁期间直接发送 `Disconnect`。
#[cfg_attr(not(test), allow(dead_code))]
pub fn begin_disconnect<H>(
    slot: &Mutex<Option<ActiveSession<H>>>,
    send_disconnect_now: impl FnOnce(&H),
) -> Option<(u64, LayerLease)> {
    let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
    let active = guard.as_mut()?;
    if active.disconnecting {
        return None;
    }
    active.disconnecting = true;
    if let Some(lease) = active.layer_state.take_lease() {
        Some((active.id, lease))
    } else {
        send_disconnect_now(&active.handle);
        None
    }
}

/// 主线程 `detach_layer` 完成后按代际号 `sid` 发送 `Disconnect`：
/// 若并发 `open_session` 已将槽位替换为新会话（`active.id != sid`），返回 `false` 且绝不误断新会话。
pub fn finish_disconnect_on_main_thread<H>(
    slot: &Mutex<Option<ActiveSession<H>>>,
    sid: u64,
    send_disconnect: impl FnOnce(&H),
) -> bool {
    let guard = slot.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(active) = guard.as_ref() {
        if active.id == sid {
            send_disconnect(&active.handle);
            return true;
        }
    }
    false
}

/// 在已持有 `session` 锁的前提下清空最近一次会话状态快照（U-H2 / U-H3）。
pub fn clear_session_snapshot_locked(snapshot_slot: &Mutex<Option<(u64, SessionUpdate)>>) {
    *snapshot_slot.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// 在已持有 `session` 锁的前提下记录当前活动会话的最新状态快照（U-H2 / U-H3）。
pub fn record_session_update_locked(
    snapshot_slot: &Mutex<Option<(u64, SessionUpdate)>>,
    sid: u64,
    upd: SessionUpdate,
) {
    *snapshot_slot.lock().unwrap_or_else(|e| e.into_inner()) = Some((sid, upd));
}

/// 若当前无活动会话，原子清空残留的会话快照（供 `open_session_window` 打开新窗口前调用，U-H2）。
pub fn clear_session_snapshot_if_idle<H>(
    session_slot: &Mutex<Option<ActiveSession<H>>>,
    snapshot_slot: &Mutex<Option<(u64, SessionUpdate)>>,
) {
    let guard = session_slot.lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_none() {
        clear_session_snapshot_locked(snapshot_slot);
    }
}

/// 读取当前活动会话的状态快照（U-H2 / U-H3）：
/// - 若 `session_slot` 为 `None`，始终返回 `None`（绝不向新窗口返回旧会话的 `Ended`）；
/// - 若存在活动会话，仅当快照代际号与当前 `active.id` 匹配时返回。
#[cfg_attr(not(test), allow(dead_code))]
pub fn current_session_snapshot<H>(
    session_slot: &Mutex<Option<ActiveSession<H>>>,
    snapshot_slot: &Mutex<Option<(u64, SessionUpdate)>>,
) -> Option<SessionUpdate> {
    let guard = session_slot.lock().unwrap_or_else(|e| e.into_inner());
    let active = guard.as_ref()?;
    let snap = snapshot_slot.lock().unwrap_or_else(|e| e.into_inner());
    snap.as_ref()
        .filter(|(snap_sid, _)| *snap_sid == active.id)
        .map(|(_, upd)| upd.clone())
}

/// 在单次 `session -> last_session_update` 锁内原子读取当前活动会话的状态快照与缓存的被控端锁屏/挂起状态。
///
/// 若当前无活动会话或会话已进入 `disconnecting`，返回 `(None, None)`，避免双锁竞态或向已断开会话重放陈旧状态。
pub fn current_session_snapshot_and_screen_state<H>(
    session_slot: &Mutex<Option<ActiveSession<H>>>,
    snapshot_slot: &Mutex<Option<(u64, SessionUpdate)>>,
) -> (Option<SessionUpdate>, Option<(bool, bool)>) {
    let guard = session_slot.lock().unwrap_or_else(|e| e.into_inner());
    let Some(active) = guard.as_ref() else {
        return (None, None);
    };
    if active.disconnecting {
        return (None, None);
    }
    let snap = snapshot_slot
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .filter(|(snap_sid, _)| *snap_sid == active.id)
        .map(|(_, upd)| upd.clone());
    let screen_state = active
        .host_screen_state
        .filter(|(locked, suspended)| *locked || *suspended);
    (snap, screen_state)
}

/// 轮询器发射 `"session://update"` 与 W2/W3/W4 工具事件前复核代际号（U-H3 + H11）：
/// - 槽位仍为同一会话（`active.id == sid`）：允许发射；
/// - 槽位已空（`None`）：仅当本批次确实由轮询器自身观察到 `SessionUpdate::Ended`（`saw_ended == true`）
///   并原子摘除时才允许发射该终态批次；若 `saw_ended == false`（说明 `disconnect_active_session`
///   已先清理槽位并发射了终端退出与清空映射事件），必须返回 `false` 防止陈旧 `Output` / 非空
///   `portmap://update` 复活已销毁状态；
/// - 槽位已被更新的会话替换（`active.id != sid`）：恒返回 `false`。
#[cfg_attr(not(test), allow(dead_code))]
pub fn should_emit_session_updates<H>(
    session_slot: &Mutex<Option<ActiveSession<H>>>,
    sid: u64,
    saw_ended: bool,
) -> bool {
    let guard = session_slot.lock().unwrap_or_else(|e| e.into_inner());
    match guard.as_ref() {
        Some(active) => active.id == sid,
        None => saw_ended,
    }
}

/// 在单次 `session` 锁内校验 `sid` 仍归属当前会话并返回待发射的最新 `ActiveSessionInfo`。
///
/// 避免轮询循环先释放 `session` 锁、后发射预快照导致的 `watch_only` 竞态覆盖。
pub fn resolve_session_update_emit<H>(
    session_slot: &Mutex<Option<ActiveSession<H>>>,
    sid: u64,
    saw_ended: bool,
    emit_active_state: bool,
) -> (bool, Option<ActiveSessionInfo>) {
    let guard = session_slot.lock().unwrap_or_else(|e| e.into_inner());
    match guard.as_ref() {
        Some(active) if active.id == sid => (true, emit_active_state.then(|| active.info())),
        Some(_) => (false, None),
        None => (
            saw_ended,
            (saw_ended && emit_active_state).then(ActiveSessionInfo::inactive),
        ),
    }
}

/// 被控端实时状态快照（供前端 P2「允许控制本机」卡片与审批弹窗渲染）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostStatusSnapshot {
    /// 被控端服务是否已启用并处于监听/服务中。
    pub enabled: bool,
    /// 实际绑定的监听地址（如 `"0.0.0.0:9901"`）。
    pub listen_addr: Option<String>,
    /// 展示给对端的连接地址（`0.0.0.0` 已替换为探测到的局域网 IPv4）。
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

    /// 将实际监听地址格式化为对端可直连的展示地址（`0.0.0.0` 替换为本机局域网 IPv4）。
    pub fn format_display_addr(actual: SocketAddr) -> String {
        if actual.ip().is_unspecified() {
            let ip = lan_discovery::detect_local_lan_ipv4().unwrap_or(Ipv4Addr::LOCALHOST);
            format!("{ip}:{}", actual.port())
        } else {
            actual.to_string()
        }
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

/// Tauri 全局托管应用状态。
pub struct AppState {
    /// 当前唯一活动会话。
    pub session: Mutex<Option<ActiveSession>>,
    /// 高频键鼠输入快路径目标（与 `AppState::session`、`prefs`、`server`、`auth` 锁解耦）。
    pub active_input: Mutex<Option<ActiveInputTarget>>,
    /// `prefs.client_lock_enabled` 的无锁镜像，供输入快路径零锁校验安全锁定状态。
    pub client_locked: AtomicBool,
    /// `gate_state() == Authenticated` 的无锁镜像，供输入快路径避免每次鼠标移动争用 `server`/`auth` 锁。
    pub input_gate_ok: AtomicBool,
    /// 最近一次会话状态更新快照，附带会话代际号 `sid`（Review M8 + U-H2 / U-H3：
    /// 锁序恒为 `session -> last_session_update`，防旧会话快照串台或泄露过期 `Ended`）。
    pub last_session_update: Mutex<Option<(u64, SessionUpdate)>>,
    /// 绑定 `session_open_epoch` 的最近一次不可恢复会话终态错误（供晚挂载 S1 窗口通过 `session_snapshot` 补领失败面板）。
    pub last_terminal_error: Mutex<Option<(u64, String, Option<UiError>)>>,
    /// 会话打开代次计数器（H9：`open_session` 与 `disconnect_active_session` 递增，
    /// 使在途 `request_connect` 在被更新请求或关窗取消后自动作废）。
    pub session_open_epoch: AtomicU64,
    /// 当前正在执行信令/安全协商的会话代次（`0` 表示无在途协商）。
    pub connecting_epoch: AtomicU64,
    /// 记录最近一次由 `close_session_window` 主动关闭的代次，避免异步 `WindowEvent::Destroyed` 二次递增 `session_open_epoch` 或误杀新会话窗。
    pub programmatic_close_epoch: AtomicU64,
    /// 本机被控端运行时状态（一体化 All-in-One 模式）。
    pub host: Mutex<HostRuntime>,
    /// 局域网多播发现后台线程句柄。
    pub lan: Mutex<Option<LanDiscoveryHandle>>,
    /// 信令与中继服务器运行时状态（单一互斥锁协调配置/客户端/快照/代次/停机标记）。
    pub server: Mutex<ServerRuntime>,
    /// 串行化 `server.json` 磁盘写入的专用锁（锁序恒为 `server_io_lock -> server`，不持 `server` 锁做 I/O）。
    pub server_io_lock: Mutex<()>,
    /// 应用级偏好设置（远程协助持久化开关、画质/帧率/分辨率记忆、设备壁纸快照）。
    pub prefs: Mutex<AppPrefs>,
    /// 串行化 `prefs.json` 磁盘写入的专用锁（锁序恒为 `prefs_io_lock -> prefs`）。
    pub prefs_io_lock: Mutex<()>,
    /// 认证会话、Refresh Token 自动轮换与设备证书生命周期管理器。
    pub auth: Arc<AuthSessionManager>,
    /// 后台令牌轮换与证书续签维护线程句柄。
    pub auth_maintainer: Mutex<Option<AuthMaintainerHandle>>,
    /// 服务端是否开放自助注册（默认 `true`，由探测与拉取认证配置更新）。
    pub allow_registration: Mutex<bool>,
    /// 控制端 GUI 是否处于后台系统服务代理模式（连接 `agent.sock` 单点托管）。
    pub service_proxy_active: AtomicBool,
    /// 安装或卸载系统服务迁移存储目录期间的互斥锁（防止 poller 误将迁移中的目录清理当成被踢下线）。
    pub service_transition_lock: Mutex<()>,
    /// 用户是否主动触发「整体退出 / 彻底退出」（为 `true` 时关闭主窗口不再隐藏到菜单栏）。
    pub quitting: AtomicBool,
    /// 主窗口当前是否因点击关闭按钮而处于隐藏到托盘/菜单栏状态（区别于最小化到 Dock）。
    pub main_hidden_to_tray: AtomicBool,
    /// 当前是否由 `--controlled-panel` 轻量拉起且主窗口尚未被用户主动打开（远控全断开后自动退出收口）。
    pub controlled_panel_only: AtomicBool,
    /// 前台 GUI 单实例唤醒用 `gui.sock` IPC 服务句柄（供 `rc-host-agent` 直接唤起已运行主窗口）。
    pub gui_ipc: Mutex<Option<rc_ui::service_ipc::IpcServer>>,
    /// macOS 系统快捷键主动拦截器（开启「发送系统快捷键到被控端」且 S1 窗口获焦时生效）。
    #[cfg(target_os = "macos")]
    pub shortcut_tap: Mutex<Option<rc_input_macos::SystemShortcutTap>>,
    /// 最近一次建立的活动会话连接参数（供 `ByeReason::SessionSwitching` / 自动重连 / 切换模式复用，不含口令出参）。
    pub last_session_params: Mutex<Option<(bool, ActiveSessionMeta)>>,
    /// 自动重连退避期唤醒信号（切网恢复或用户点击「立即重试」时递增序列并通知条件变量）。
    pub auto_reconnect_wake: Arc<(Mutex<u64>, Condvar)>,
    /// 当前活跃自动重连任务的单调递增令牌（`0` 表示空闲，非零为任务专属 `task_token`）。
    pub auto_reconnect_active: Arc<AtomicU64>,
    /// 自动重连任务令牌单调递增序列。
    pub auto_reconnect_token_seq: AtomicU64,
    /// 当前活跃自动重连任务绑定的 `session_open_epoch`（用于区分在途旧代次与当前代次）。
    pub auto_reconnect_epoch: AtomicU64,
    /// 当前自动重连任务的最新状态 `(epoch, attempt, reason)`（供 `session_snapshot` 与 `focus_session_window` 补发，同时串行化抢占）。
    pub auto_reconnect_status: Mutex<Option<(u64, u32, String)>>,
    /// 当前连续自动重连已消耗的尝试次数（每次收到 `Negotiated` 或用户发起新连接/断开后清零）。
    pub auto_reconnect_attempts: AtomicU32,
    /// 本机网络路由切换监测器句柄（随 `AppState` 生命周期驻留并在退出时干净回收）。
    pub network_monitor: Mutex<Option<rc_ui::network_monitor::NetworkMonitorHandle>>,
    /// 最近一次拉取到的 GitHub Release 元数据缓存（供检查更新、自更新与远程更新复用）。
    pub latest_release: Mutex<Option<rc_ui::updater::ReleaseInfo>>,
    /// 当前是否已有本机自更新后台任务在执行（单任务防重入）。
    pub self_update_running: Arc<AtomicBool>,
    /// 本机自更新取消标志。
    pub self_update_cancel: Arc<AtomicBool>,
    /// 当前活动会话对端被控端上报的版本与更新能力元数据（绑定会话代际号 `sid`）。
    pub host_version: Mutex<Option<(u64, rc_ui::updater::RemoteHostVersion)>>,
    /// W3 终端密码登录钥匙串异步串行工作器。
    pub keychain: rc_ui::keychain::KeychainWorker,
    /// 单调递增会话代际号分配器（从 1 开始）。
    next_session_id: AtomicU64,
    /// §6.0 mock 设备表（侧栏 3 台）。
    devices: Vec<DeviceEntry>,
    /// 未收录 DOM `KeyboardEvent.code` 的静默丢弃计数（T21 §6）。
    dropped_unmapped_keys: AtomicU64,
    /// 测试隔离临时目录（Drop 时清理）。
    test_temp_dir: Option<PathBuf>,
}

impl Drop for AppState {
    fn drop(&mut self) {
        if let Some(mut mon) = self
            .network_monitor
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            mon.stop();
        }
        if let Some(mut srv) = self
            .gui_ipc
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            srv.stop();
        }
        #[cfg(target_os = "macos")]
        {
            let _ = self
                .shortcut_tap
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
        }
        if let Some(mut handle) = self
            .auth_maintainer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            handle.stop();
        }
        if let Some(ref dir) = self.test_temp_dir {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

impl AppState {
    /// 构造默认应用状态（空会话 + 预生成临时验证码的被控端运行时 + 加载本地服务器配置 + 应用偏好 + 认证与证书管理器）。
    pub fn new() -> Self {
        let initial_server_cfg =
            server_config::load_from_path(&server_config::default_config_path());
        let initial_prefs = app_prefs::load_from_path(&app_prefs::default_prefs_path());
        rc_ui::proxy::set_global_proxy_config(initial_prefs.proxy.clone());
        Self::with_initial_configs_and_paths(
            initial_server_cfg,
            initial_prefs,
            auth_client::default_auth_path(),
            cert_manager::default_certs_dir(),
            None,
        )
    }

    /// 以显式传入的初始配置与偏好构造 `AppState`（供生产入口与确定性单测复用）。
    #[allow(dead_code)]
    pub fn with_initial_configs(initial_server_cfg: ServerConfig, initial_prefs: AppPrefs) -> Self {
        Self::with_initial_configs_and_paths(
            initial_server_cfg,
            initial_prefs,
            auth_client::default_auth_path(),
            cert_manager::default_certs_dir(),
            None,
        )
    }

    /// 以显式传入的初始配置、偏好、认证凭据路径及证书目录构造 `AppState`。
    pub fn with_initial_configs_and_paths(
        initial_server_cfg: ServerConfig,
        initial_prefs: AppPrefs,
        auth_path: PathBuf,
        certs_dir: PathBuf,
        test_temp_dir: Option<PathBuf>,
    ) -> Self {
        let mut host_rt = HostRuntime::new();
        if let Some(ref pw) = initial_prefs.custom_host_password {
            host_rt.password = pw.clone();
            host_rt.custom_password = true;
        }
        let cert_mgr = Arc::new(CertManager::load_or_init(certs_dir).unwrap_or_else(|err| {
            eprintln!("[rc-ui] 初始化设备证书目录失败，将回退临时目录：{err}");
            let fallback =
                std::env::temp_dir().join(format!("rc-certs-fallback-{}", std::process::id()));
            CertManager::load_or_init(fallback).expect("init fallback CertManager")
        }));
        let auth = Arc::new(AuthSessionManager::new(
            initial_server_cfg.clone(),
            auth_path,
            cert_mgr,
        ));
        let initial_locked = initial_prefs.client_lock_enabled;
        let initial_gate_ok = initial_server_cfg.is_configured()
            && auth
                .current_session()
                .is_some_and(|sess| !sess.must_change_password);
        Self {
            session: Mutex::new(None),
            active_input: Mutex::new(None),
            client_locked: AtomicBool::new(initial_locked),
            input_gate_ok: AtomicBool::new(initial_gate_ok),
            last_session_update: Mutex::new(None),
            last_terminal_error: Mutex::new(None),
            session_open_epoch: AtomicU64::new(0),
            connecting_epoch: AtomicU64::new(0),
            programmatic_close_epoch: AtomicU64::new(0),
            host: Mutex::new(host_rt),
            lan: Mutex::new(None),
            server: Mutex::new(ServerRuntime::new(initial_server_cfg)),
            server_io_lock: Mutex::new(()),
            prefs: Mutex::new(initial_prefs),
            prefs_io_lock: Mutex::new(()),
            auth,
            auth_maintainer: Mutex::new(None),
            allow_registration: Mutex::new(true),
            service_proxy_active: AtomicBool::new(false),
            service_transition_lock: Mutex::new(()),
            quitting: AtomicBool::new(false),
            main_hidden_to_tray: AtomicBool::new(false),
            controlled_panel_only: AtomicBool::new(false),
            gui_ipc: Mutex::new(None),
            #[cfg(target_os = "macos")]
            shortcut_tap: Mutex::new(None),
            last_session_params: Mutex::new(None),
            auto_reconnect_wake: Arc::new((Mutex::new(0), Condvar::new())),
            auto_reconnect_active: Arc::new(AtomicU64::new(0)),
            auto_reconnect_token_seq: AtomicU64::new(0),
            auto_reconnect_epoch: AtomicU64::new(0),
            auto_reconnect_status: Mutex::new(None),
            auto_reconnect_attempts: AtomicU32::new(0),
            network_monitor: Mutex::new(None),
            latest_release: Mutex::new(None),
            self_update_running: Arc::new(AtomicBool::new(false)),
            self_update_cancel: Arc::new(AtomicBool::new(false)),
            host_version: Mutex::new(None),
            keychain: rc_ui::keychain::KeychainWorker::new(),
            next_session_id: AtomicU64::new(1),
            devices: default_mock_devices(),
            dropped_unmapped_keys: AtomicU64::new(0),
            test_temp_dir,
        }
    }

    /// 供单元测试使用的隔离构造器（不读取 `$HOME/.config/rabbitcontrol/` 中的用户配置）。
    #[cfg(test)]
    pub fn new_for_test() -> Self {
        use rand::rngs::OsRng;
        use rand::RngCore;
        let mut suffix = [0u8; 8];
        OsRng.fill_bytes(&mut suffix);
        let hex: String = suffix.iter().map(|b| format!("{b:02x}")).collect();
        let temp_dir = std::env::temp_dir().join(format!("rc-ui-appstate-test-{hex}"));
        let auth_path = temp_dir.join("auth.json");
        let certs_dir = temp_dir.join("certs");
        Self::with_initial_configs_and_paths(
            ServerConfig::default(),
            AppPrefs::default(),
            auth_path,
            certs_dir,
            Some(temp_dir),
        )
    }

    /// 判断是否处于后台系统服务代理模式。
    pub fn is_service_proxy(&self) -> bool {
        self.service_proxy_active.load(Ordering::Acquire)
    }

    /// 切换后台系统服务代理模式标志。
    pub fn set_service_proxy(&self, active: bool) {
        self.service_proxy_active.store(active, Ordering::Release);
    }

    /// 判断是否已触发完全退出（关闭窗口不应再隐藏到菜单栏）。
    pub fn is_quitting(&self) -> bool {
        self.quitting.load(Ordering::Acquire)
    }

    /// 标记应用进入完全退出流程。
    pub fn mark_quitting(&self) {
        self.quitting.store(true, Ordering::Release);
    }

    /// 判断主窗口当前是否处于点击红叉后隐藏到托盘/菜单栏的状态。
    pub fn is_main_hidden_to_tray(&self) -> bool {
        self.main_hidden_to_tray.load(Ordering::Acquire)
    }

    /// 更新主窗口「隐藏到托盘/菜单栏」状态标记。
    pub fn set_main_hidden_to_tray(&self, hidden: bool) {
        self.main_hidden_to_tray.store(hidden, Ordering::Release);
    }

    /// 判断当前是否为仅展示「本机被控中」悬浮窗的轻量前台进程模式。
    pub fn is_controlled_panel_only(&self) -> bool {
        self.controlled_panel_only.load(Ordering::Acquire)
    }

    /// 设置或清除「仅展示被控状态浮窗」轻量前台模式标志。
    pub fn set_controlled_panel_only(&self, only: bool) {
        self.controlled_panel_only.store(only, Ordering::Release);
    }

    /// 判断当前是否存在活跃出站远控会话（已建立、协商中或自动重连中）。
    pub fn has_outbound_session_activity(&self) -> bool {
        let has_session = self
            .session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some();
        has_session || self.is_connecting_current_epoch() || self.is_auto_reconnect_active()
    }

    /// 切换用户态/系统托管模式后，同步将认证存储、证书目录、服务器配置与偏好切换至当前激活目录。
    pub fn rebind_storage_to_active_paths(&self) {
        let cfg_dir_cfg = server_config::load_from_path(&server_config::default_config_path());
        let new_certs_dir = cert_manager::default_certs_dir();
        let cert_mgr = Arc::new(
            CertManager::load_or_init(new_certs_dir).unwrap_or_else(|err| {
                eprintln!("[rc-ui] 重绑设备证书目录失败，回退临时目录：{err}");
                let fallback =
                    std::env::temp_dir().join(format!("rc-certs-fallback-{}", std::process::id()));
                CertManager::load_or_init(fallback).expect("init fallback CertManager")
            }),
        );
        self.auth.update_server_config(cfg_dir_cfg.clone());
        let _ = self
            .auth
            .rebind_storage(auth_client::default_auth_path(), cert_mgr);

        {
            let _io = self
                .server_io_lock
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut rt = self.server.lock().unwrap_or_else(|e| e.into_inner());
            rt.config = cfg_dir_cfg;
            rt.config_epoch = rt.config_epoch.wrapping_add(1);
            rt.last_status = rt.config.disabled_snapshot();
        }

        {
            let _io = self.prefs_io_lock.lock().unwrap_or_else(|e| e.into_inner());
            let loaded_prefs = app_prefs::load_from_path(&app_prefs::default_prefs_path());
            rc_ui::proxy::set_global_proxy_config(loaded_prefs.proxy.clone());
            let custom_pw = loaded_prefs.custom_host_password.clone();
            let allow_assist = loaded_prefs.allow_remote_assist;
            let locked = loaded_prefs.client_lock_enabled;
            *self.prefs.lock().unwrap_or_else(|e| e.into_inner()) = loaded_prefs;
            self.client_locked.store(locked, Ordering::Release);
            let mut host = self.host.lock().unwrap_or_else(|e| e.into_inner());
            if host.handle.is_none() {
                host.allow_remote_assist = allow_assist;
                if let Some(pw) = custom_pw {
                    host.password = pw;
                    host.custom_password = true;
                } else {
                    host.custom_password = false;
                }
            }
        }
        self.sync_input_gates();
    }

    /// 设置当前高频输入快路径目标。
    pub fn set_active_input(&self, target: ActiveInputTarget) {
        *self.active_input.lock().unwrap_or_else(|e| e.into_inner()) = Some(target);
    }

    /// 清空高频输入快路径目标。
    pub fn clear_active_input(&self) {
        *self.active_input.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// 若当前输入快路径目标仍绑定指定会话 `sid`，则原子清空（避免误伤新建会话）。
    pub fn clear_active_input_if_sid(&self, sid: u64) {
        let mut guard = self.active_input.lock().unwrap_or_else(|e| e.into_inner());
        if guard.as_ref().is_some_and(|t| t.sid == sid) {
            *guard = None;
        }
    }

    /// 同步刷新无锁输入门禁镜像原子位（从状态切换边界与后台同步线程调用，绝不在鼠标热路径调用）。
    pub fn sync_input_gates(&self) {
        let locked = self
            .prefs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .client_lock_enabled;
        self.client_locked.store(locked, Ordering::Release);
        let authed = self.gate_state() == AppGateState::Authenticated;
        self.input_gate_ok.store(authed, Ordering::Release);
    }

    /// 高频键鼠输入快路径：
    /// 1) 原子检查 `client_locked` 与 `input_gate_ok`（零 `prefs`/`server`/`auth` 锁争用；仅在门禁未就绪时回退慢路径给出准确报错）；
    /// 2) 仅短持独立 `active_input` 锁克隆 [`ActiveInputTarget`] 并立即放锁（与 `AppState::session` 彻底解耦）；
    /// 3) 直接投递至 [`SessionInputHandle`] 并按需计数未收录键码。
    pub fn send_input_fast(&self, ev: &UiInputEvent) -> Result<(), String> {
        if self.client_locked.load(Ordering::Acquire) {
            return Err("客户端已锁定，请先输入安全密码解锁".to_string());
        }
        if !self.input_gate_ok.load(Ordering::Acquire) {
            self.require_unlocked()?;
            self.require_authenticated()?;
            self.input_gate_ok.store(true, Ordering::Release);
        }
        let target = {
            let guard = self.active_input.lock().unwrap_or_else(|e| e.into_inner());
            guard.clone()
        };
        let Some(target) = target else {
            return Ok(());
        };
        let unmapped_key = target.input.send_ui_input(ev, target.video_size());
        if unmapped_key {
            let _ = self.record_dropped_key();
        }
        Ok(())
    }

    /// 计算当前门禁阶段。
    pub fn gate_state(&self) -> AppGateState {
        let configured = self
            .server
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .config
            .is_configured();
        if !configured {
            return AppGateState::Unconfigured;
        }
        match self.auth.current_session() {
            None => AppGateState::Unauthenticated,
            Some(sess) if sess.must_change_password => AppGateState::PasswordChangeRequired,
            Some(_) => AppGateState::Authenticated,
        }
    }

    /// 严格校验当前门禁必须处于 [`AppGateState::Authenticated`]，否则返回明确中文拒绝提示。
    pub fn require_authenticated(&self) -> Result<(), String> {
        match self.gate_state() {
            AppGateState::Authenticated => Ok(()),
            AppGateState::Unconfigured => Err("请先配置并连接 RabbitControl 服务器".to_string()),
            AppGateState::Unauthenticated => Err("请先登录 RabbitControl 账号".to_string()),
            AppGateState::PasswordChangeRequired => {
                Err("首次登录必须修改密码后才能继续使用".to_string())
            }
        }
    }

    /// 校验客户端当前未处于「安全锁定」状态；已锁定时拒绝修改设置或发起远控操作。
    pub fn require_unlocked(&self) -> Result<(), String> {
        let locked = self
            .prefs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .client_lock_enabled;
        if locked {
            Err("客户端已锁定，请先输入安全密码解锁".to_string())
        } else {
            Ok(())
        }
    }

    /// 导出当前本机设备证书状态快照。
    pub fn cert_status(&self) -> GateCertStatus {
        match self.auth.cert_manager().load_device_cert_metadata() {
            Some(meta) => GateCertStatus {
                issued: true,
                serial_hex: Some(meta.serial_hex),
                expires_at_unix_sec: Some(meta.expires_at_unix_sec),
            },
            None => GateCertStatus {
                issued: false,
                serial_hex: None,
                expires_at_unix_sec: None,
            },
        }
    }

    /// 导出前端展示所需的首启双阶门禁状态快照。
    pub fn gate_status_snapshot(&self) -> GateStatusSnapshot {
        let (cfg, srv_snap) = {
            let rt = self.server.lock().unwrap_or_else(|e| e.into_inner());
            (rt.config.clone(), rt.current_status())
        };
        let gate = if !cfg.is_configured() {
            AppGateState::Unconfigured
        } else {
            match self.auth.current_session() {
                None => AppGateState::Unauthenticated,
                Some(sess) if sess.must_change_password => AppGateState::PasswordChangeRequired,
                Some(_) => AppGateState::Authenticated,
            }
        };
        let user = self.auth.current_session().map(|sess| GateUserInfo {
            id: sess.user_id,
            email: sess.email,
            display_name: sess.display_name,
            role: sess.role,
            must_change_password: sess.must_change_password,
        });
        let allow_registration = *self
            .allow_registration
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let device_id = srv_snap.device_id.or(cfg.cached_device_id.clone());
        let device_id_formatted = device_id.as_deref().map(server_config::format_device_id);
        GateStatusSnapshot {
            gate,
            server_configured: cfg.is_configured(),
            server_host: cfg.server_host,
            api_port: cfg.api_port,
            signal_port: cfg.signal_port,
            relay_port: cfg.relay_port,
            use_https: cfg.use_https,
            ca_fingerprint_sha256: cfg.ca_fingerprint_sha256,
            allow_registration,
            user,
            cert_status: Some(self.cert_status()),
            device_id,
            device_id_formatted,
        }
    }

    /// 唤醒处于自动重连退避期的后台任务（切网恢复或用户点击「立即重试」时调用）。
    pub fn wake_auto_reconnect(&self) {
        let (lock, cv) = &*self.auto_reconnect_wake;
        let mut seq = lock.lock().unwrap_or_else(|e| e.into_inner());
        *seq = seq.wrapping_add(1);
        cv.notify_all();
    }

    /// 当前会话代次是否正处于活跃自动重连中。
    pub fn is_auto_reconnect_active(&self) -> bool {
        self.auto_reconnect_active.load(Ordering::Acquire) != 0
            && self.auto_reconnect_epoch.load(Ordering::Acquire)
                == self.session_open_epoch.load(Ordering::Acquire)
    }

    /// 抢占当前会话代次的自动重连任务令牌；若同代次已有活跃任务或当前代次已过期则返回 `None`。
    /// 若槽位中残留旧代次正在退出的任务令牌，则直接接管为新令牌（旧守卫退出时 CAS 自动失败，绝不误清）。
    pub fn try_acquire_auto_reconnect(
        &self,
        expected_epoch: u64,
        initial_attempt: u32,
        initial_reason: String,
    ) -> Option<AutoReconnectActiveGuard> {
        let mut status_guard = self
            .auto_reconnect_status
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if self.session_open_epoch.load(Ordering::Acquire) != expected_epoch {
            return None;
        }
        let mut my_token = self
            .auto_reconnect_token_seq
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(1);
        if my_token == 0 {
            my_token = self
                .auto_reconnect_token_seq
                .fetch_add(1, Ordering::Relaxed)
                .wrapping_add(1);
        }
        loop {
            let cur = self.auto_reconnect_active.load(Ordering::Acquire);
            if cur == 0 {
                self.auto_reconnect_epoch
                    .store(expected_epoch, Ordering::Release);
                if self
                    .auto_reconnect_active
                    .compare_exchange(0, my_token, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    break;
                }
            } else {
                let cur_ep = self.auto_reconnect_epoch.load(Ordering::Acquire);
                if cur_ep == expected_epoch {
                    return None;
                }
                if self.session_open_epoch.load(Ordering::Acquire) != expected_epoch {
                    return None;
                }
                self.auto_reconnect_epoch
                    .store(expected_epoch, Ordering::Release);
                if self
                    .auto_reconnect_active
                    .compare_exchange(cur, my_token, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    break;
                }
            }
        }
        *status_guard = Some((expected_epoch, initial_attempt, initial_reason));
        Some(AutoReconnectActiveGuard {
            active: Arc::clone(&self.auto_reconnect_active),
            token: my_token,
        })
    }

    /// 更新当前自动重连任务的最新尝试次数与原因。
    pub fn update_auto_reconnect_status(&self, epoch: u64, attempt: u32, reason: String) {
        let mut guard = self
            .auto_reconnect_status
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if self.session_open_epoch.load(Ordering::Acquire) == epoch {
            *guard = Some((epoch, attempt, reason));
        }
    }

    /// 读取当前会话代次的自动重连尝试次数与原因（供 `session_snapshot` / `focus_session_window` 补发）。
    pub fn current_auto_reconnect_status(&self, max_attempts: u32) -> (u32, String) {
        let cur_epoch = self.session_open_epoch.load(Ordering::Acquire);
        let guard = self
            .auto_reconnect_status
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some((ep, attempt, ref reason)) = *guard {
            if ep == cur_epoch {
                return (attempt.clamp(1, max_attempts.max(1)), reason.clone());
            }
        }
        let attempts = self.auto_reconnect_attempts.load(Ordering::Acquire);
        (
            attempts.clamp(1, max_attempts.max(1)),
            "网络中断，正在自动重连".to_string(),
        )
    }

    /// 当前会话代次是否处于信令/安全协商期。
    pub fn is_connecting_current_epoch(&self) -> bool {
        let cur = self.session_open_epoch.load(Ordering::Acquire);
        cur != 0 && self.connecting_epoch.load(Ordering::Acquire) == cur
    }

    /// 原子清零指定代次的信令/安全协商期标记（仅匹配 `epoch` 时归零，防旧请求误清新一代次）。
    pub fn clear_connecting_epoch(&self, epoch: u64) {
        let _ =
            self.connecting_epoch
                .compare_exchange(epoch, 0, Ordering::AcqRel, Ordering::Acquire);
    }

    /// 在当前代次仍等于 `epoch` 时记录不可恢复终态错误（供晚加载 S1 窗口通过 `session_snapshot` 补领失败面板）。
    #[cfg(test)]
    pub fn record_terminal_error_if_epoch(&self, epoch: u64, reason: String) {
        self.record_terminal_error_with_ui_if_epoch(epoch, reason, None);
    }

    /// 在当前代次仍等于 `epoch` 时记录带结构化 [`UiError`] 的不可恢复终态错误。
    pub fn record_terminal_error_with_ui_if_epoch(
        &self,
        epoch: u64,
        reason: String,
        ui_error: Option<UiError>,
    ) {
        let mut guard = self
            .last_terminal_error
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if self.session_open_epoch.load(Ordering::Acquire) == epoch {
            *guard = Some((epoch, reason, ui_error));
        }
    }

    /// 清空已记录的会话终态错误。
    pub fn clear_terminal_error(&self) {
        *self
            .last_terminal_error
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// 获取当前活动会话状态只读快照（未连接或已发起断开时返回 `active: false`；自动重连中返回 `reconnecting` 快照；信令协商期返回 `connecting` 快照）。
    pub fn active_session_info(&self) -> ActiveSessionInfo {
        let slot = self.session.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(active) = slot.as_ref() {
            return active.info();
        }
        drop(slot);
        if self.is_auto_reconnect_active() {
            if let Some((watch_only, ref meta)) = *self
                .last_session_params
                .lock()
                .unwrap_or_else(|e| e.into_inner())
            {
                return ActiveSessionInfo::reconnecting_from_meta(watch_only, meta);
            }
        }
        if self.is_connecting_current_epoch() {
            if let Some((watch_only, ref meta)) = *self
                .last_session_params
                .lock()
                .unwrap_or_else(|e| e.into_inner())
            {
                return ActiveSessionInfo::connecting_from_meta(watch_only, meta);
            }
        }
        ActiveSessionInfo::inactive()
    }

    /// 分配下一个唯一的会话代际号。
    pub fn next_session_id(&self) -> u64 {
        self.next_session_id.fetch_add(1, Ordering::Relaxed)
    }

    /// 返回 §6.0 mock 设备列表副本。
    pub fn devices(&self) -> Vec<DeviceEntry> {
        self.devices.clone()
    }

    /// 记录一次未收录键码静默丢弃并返回累计值。
    pub fn record_dropped_key(&self) -> u64 {
        self.dropped_unmapped_keys.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// 读取累计丢弃的未收录键码次数。
    #[cfg(test)]
    pub fn dropped_keys_count(&self) -> u64 {
        self.dropped_unmapped_keys.load(Ordering::Relaxed)
    }
}

impl Default for AppState {
    fn default() -> Self {
        Self::new()
    }
}

/// `08-ui-design.md` §6.0 侧栏 3 台 mock 设备（逐字对齐 `mock.js`）。
fn default_mock_devices() -> Vec<DeviceEntry> {
    vec![
        DeviceEntry {
            id: "desktop-q5q8e8r",
            name: "DESKTOP-Q5Q8E8R",
            kind: "windows",
            icon: "app-window",
            online: true,
            is_local: false,
        },
        DeviceEntry {
            id: "yii-mbp",
            name: "yii's MacBook Pro",
            kind: "mac",
            icon: "laptop",
            online: true,
            is_local: false,
        },
        DeviceEntry {
            id: "yii-mac-mini",
            name: "Y 的 Mac mini",
            kind: "mac",
            icon: "laptop",
            online: true,
            is_local: false,
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;

    use rc_render::Renderer;
    use rc_ui::session_bridge::SessionCommand;

    struct DropSpyRenderer {
        dropped: Arc<AtomicBool>,
    }

    impl Renderer for DropSpyRenderer {
        fn present(
            &mut self,
            _frame: rc_decode::DecodedFrame,
        ) -> rc_types::Result<rc_types::Timestamp> {
            Ok(rc_types::Timestamp(0))
        }

        fn resize(&mut self, _size: (u32, u32)) -> rc_types::Result<()> {
            Ok(())
        }

        fn set_vsync(&mut self, _on: bool) {}

        fn set_cursor(&mut self, _pos: (i32, i32), _visible: bool) {}
    }

    impl Drop for DropSpyRenderer {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::SeqCst);
        }
    }

    #[derive(Default)]
    struct FakeSessionHandle {
        commands: Mutex<Vec<SessionCommand>>,
    }

    impl FakeSessionHandle {
        fn send(&self, cmd: SessionCommand) {
            self.commands.lock().unwrap().push(cmd);
        }

        fn commands(&self) -> Vec<SessionCommand> {
            self.commands.lock().unwrap().clone()
        }
    }

    fn make_lease(addr: usize) -> (LayerLease, Arc<AtomicBool>) {
        let dropped = Arc::new(AtomicBool::new(false));
        let renderer: Arc<Mutex<Box<dyn Renderer>>> =
            Arc::new(Mutex::new(Box::new(DropSpyRenderer {
                dropped: Arc::clone(&dropped),
            })));
        let lease = LayerLease::from_renderer(renderer, addr).expect("non-zero addr");
        (lease, dropped)
    }

    fn sample_frame(w: f64, h: f64) -> Frame {
        Frame {
            x: 0.0,
            y: 0.0,
            width: w,
            height: h,
        }
    }

    #[test]
    fn default_devices_match_spec_6_0() {
        let state = AppState::new_for_test();
        let devices = state.devices();
        assert_eq!(devices.len(), 3);
        assert_eq!(devices[0].name, "DESKTOP-Q5Q8E8R");
        assert_eq!(devices[1].name, "yii's MacBook Pro");
        assert_eq!(devices[2].name, "Y 的 Mac mini");
        assert!(devices.iter().all(|d| d.online && !d.is_local));
    }

    #[test]
    fn dropped_key_counter_increments() {
        let state = AppState::new_for_test();
        assert_eq!(state.dropped_keys_count(), 0);
        assert_eq!(state.record_dropped_key(), 1);
        assert_eq!(state.record_dropped_key(), 2);
        assert_eq!(state.dropped_keys_count(), 2);
    }

    #[test]
    fn with_initial_configs_restores_saved_custom_host_password() {
        let state = AppState::with_initial_configs(
            ServerConfig::default(),
            AppPrefs {
                custom_host_password: Some("SAVED42".to_string()),
                ..Default::default()
            },
        );
        let snap = state.host.lock().unwrap().snapshot();
        assert!(snap.custom_password);
        assert_eq!(snap.password, "SAVED42");
    }

    /// 回归测试（Issue 1a）：主线程 `attach_layer` 失败（如窗口不存在 / `ns_view()` 失败 /
    /// `attach_layer` 返回 `Err`）后，状态必须回滚为 `LayerAttachment::None`，
    /// 后续 teardown 不得对未挂载的 layer 派发 `detach_layer`。
    #[test]
    fn failed_attach_resets_layer_state_so_teardown_skips_detach() {
        let slot: Mutex<Option<ActiveSession<FakeSessionHandle>>> = Mutex::new(Some(
            ActiveSession::new(1, FakeSessionHandle::default(), false),
        ));
        let (lease, dropped) = make_lease(0x1001);
        let fallback = sample_frame(1920.0, 1080.0);

        let (sid, attach_lease, frame) = slot
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .begin_attach(lease, fallback)
            .expect("begin_attach should succeed");
        assert_eq!(sid, 1);

        let effective = should_attach_on_main_thread(&slot, sid, &attach_lease, frame)
            .expect("active session should proceed to attach");
        assert_eq!(effective, fallback);

        let outcome = complete_attach_on_main_thread(&slot, sid, attach_lease, effective, false);
        assert_eq!(outcome, CompleteAttachOutcome::Failed);

        // teardown 取出 old session：layer_state 应为空，不需要派发 detach_layer。
        let mut old = slot.lock().unwrap().take().unwrap();
        assert!(old.layer_state.take_lease().is_none());
        drop(old);
        assert!(dropped.load(Ordering::SeqCst));
    }

    /// 回归测试（Issue 1c）：主线程 `attach_layer` 执行间隙若会话被并发替换或关闭，
    /// `complete_attach_on_main_thread` 必须返回 `MustDetachNow`，同时租约保活渲染器直到摘除结束。
    #[test]
    fn concurrent_replacement_during_attach_requests_immediate_detach_with_live_lease() {
        let slot: Mutex<Option<ActiveSession<FakeSessionHandle>>> = Mutex::new(Some(
            ActiveSession::new(1, FakeSessionHandle::default(), false),
        ));
        let (lease, dropped) = make_lease(0x1002);
        let fallback = sample_frame(1280.0, 720.0);

        let (sid, attach_lease, frame) = slot
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .begin_attach(lease, fallback)
            .unwrap();
        let effective = should_attach_on_main_thread(&slot, sid, &attach_lease, frame).unwrap();

        // 模拟主线程正在执行 attach_layer 时，并发 open_session 替换并 drop 了旧会话。
        let old = slot
            .lock()
            .unwrap()
            .replace(ActiveSession::new(2, FakeSessionHandle::default(), false))
            .unwrap();
        drop(old);
        assert!(
            !dropped.load(Ordering::SeqCst),
            "主线程闭包持有 attach_lease 期间底层渲染器必须保持存活"
        );

        let outcome =
            complete_attach_on_main_thread(&slot, sid, attach_lease.clone(), effective, true);
        assert_eq!(outcome, CompleteAttachOutcome::MustDetachNow);
        assert!(
            !dropped.load(Ordering::SeqCst),
            "立刻执行 detach_layer 前底层渲染器仍须存活"
        );

        // 主线程立刻 detach_layer 完成后释放租约。
        drop(attach_lease);
        assert!(dropped.load(Ordering::SeqCst));
    }

    /// 回归测试（Issue 2）：`stage_rect` 与 `attach_layer_on_main_thread` 排队后若并发发生
    /// `teardown_session` 并释放旧 `ActiveSession`，排队闭包仍通过 `LayerLease` 保活底层渲染器，
    /// 且在主线程复核 `sid` 失败后跳过 `sync_layer_frame` / `attach_layer`。
    #[test]
    fn queued_main_thread_ops_keep_layer_alive_and_skip_after_teardown() {
        // 场景 A：已挂载后排队 stage_rect，随后 teardown。
        let slot: Mutex<Option<ActiveSession<FakeSessionHandle>>> = Mutex::new(Some(
            ActiveSession::new(1, FakeSessionHandle::default(), false),
        ));
        let (lease_a, dropped_a) = make_lease(0x2001);
        let frame = sample_frame(1920.0, 1080.0);
        let (sid_a, attach_lease_a, _) = slot
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .begin_attach(lease_a, frame)
            .unwrap();
        assert_eq!(
            complete_attach_on_main_thread(&slot, sid_a, attach_lease_a, frame, true),
            CompleteAttachOutcome::Attached {
                updated_frame: None
            }
        );

        let (sync_sid, sync_lease, _) =
            prepare_stage_rect(&slot, sample_frame(800.0, 600.0), |_, _| {})
                .expect("attached session should schedule sync");

        // 并发 teardown 移出并 drop 旧会话。
        let old = slot.lock().unwrap().take().unwrap();
        drop(old);
        assert!(
            !dropped_a.load(Ordering::SeqCst),
            "排队中的 sync_layer_frame 闭包持有 LayerLease，渲染器不得提前释放"
        );
        assert!(
            !should_sync_layer_on_main_thread(&slot, sync_sid, &sync_lease),
            "旧会话已摘除，主线程必须跳过 sync_layer_frame"
        );
        drop(sync_lease);
        assert!(dropped_a.load(Ordering::SeqCst));

        // 场景 B：begin_attach 排队后尚未执行即发生 teardown。
        let (lease_b, dropped_b) = make_lease(0x2002);
        *slot.lock().unwrap() = Some(ActiveSession::new(2, FakeSessionHandle::default(), false));
        let (sid_b, queued_attach_lease, queued_frame) = slot
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .begin_attach(lease_b, frame)
            .unwrap();
        let old_b = slot.lock().unwrap().take().unwrap();
        drop(old_b);
        assert!(
            !dropped_b.load(Ordering::SeqCst),
            "排队中的 attach_layer 闭包持有 LayerLease，渲染器不得提前释放"
        );
        assert!(
            should_attach_on_main_thread(&slot, sid_b, &queued_attach_lease, queued_frame)
                .is_none(),
            "旧会话已摘除，主线程必须跳过 attach_layer"
        );
        drop(queued_attach_lease);
        assert!(dropped_b.load(Ordering::SeqCst));
    }

    /// 回归测试（Issue 3）：`session_command(Disconnect)` 在主线程 `detach_layer` 排队期间
    /// 遭遇并发 `open_session`：
    /// 1) 旧会话的 `MetalRenderer` 在 `detach_layer` 执行前必须保持存活（无 UAF）；
    /// 2) 主线程闭包随后核对 `sid` 发现已切换为新会话，绝不向新会话误发 `Disconnect`。
    #[test]
    fn disconnect_race_with_open_session_prevents_uaf_and_wrong_session_disconnect() {
        let slot: Mutex<Option<ActiveSession<FakeSessionHandle>>> = Mutex::new(Some(
            ActiveSession::new(1, FakeSessionHandle::default(), false),
        ));
        let (lease_1, dropped_1) = make_lease(0x3001);
        let frame = sample_frame(1920.0, 1080.0);

        let (sid_1, attach_lease_1, _) = slot
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .begin_attach(lease_1, frame)
            .unwrap();
        assert_eq!(
            complete_attach_on_main_thread(&slot, sid_1, attach_lease_1, frame, true),
            CompleteAttachOutcome::Attached {
                updated_frame: None
            }
        );

        // 1) UI 触发 Disconnect：取出租约并排队主线程 detach。
        let (disc_sid, disc_lease) =
            begin_disconnect(&slot, |h| h.send(SessionCommand::Disconnect))
                .expect("attached session should defer disconnect until main-thread detach");
        assert_eq!(disc_sid, 1);

        // 2) 在主线程 detach 闭包执行之前，并发 open_session 替换槽位并 drop 旧会话。
        let old_session = slot
            .lock()
            .unwrap()
            .replace(ActiveSession::new(2, FakeSessionHandle::default(), false))
            .unwrap();
        assert!(old_session.layer_state.is_none());
        drop(old_session);

        // 关键断言 1：旧会话被 drop 后，由于主线程闭包仍持有 disc_lease，旧渲染器必须存活（无 UAF）。
        assert!(
            !dropped_1.load(Ordering::SeqCst),
            "detach_layer 执行前旧渲染器必须由 disc_lease 保活"
        );

        // 3) 主线程闭包执行 detach_layer 后调用 finish_disconnect_on_main_thread(sid = 1)。
        let sent = finish_disconnect_on_main_thread(&slot, disc_sid, |h| {
            h.send(SessionCommand::Disconnect)
        });
        assert!(
            !sent,
            "槽位已切换为新会话（id=2），旧 Disconnect 闭包不得向新会话发 Disconnect"
        );

        // 关键断言 2：新会话（id=2）未收到任何 Disconnect 命令。
        let guard = slot.lock().unwrap();
        let new_session = guard.as_ref().unwrap();
        assert_eq!(new_session.id, 2);
        assert!(new_session.handle.commands().is_empty());
        drop(guard);

        // 4) 主线程闭包释放 disc_lease，旧渲染器干净析构。
        drop(disc_lease);
        assert!(dropped_1.load(Ordering::SeqCst));
    }

    /// 正常路径（无并发替换）：`Disconnect` 在主线程完成 `detach_layer` 后正确发给原会话。
    #[test]
    fn disconnect_without_replacement_sends_to_matching_session() {
        let slot: Mutex<Option<ActiveSession<FakeSessionHandle>>> = Mutex::new(Some(
            ActiveSession::new(7, FakeSessionHandle::default(), false),
        ));
        let (lease, dropped) = make_lease(0x3002);
        let frame = sample_frame(1920.0, 1080.0);

        let (sid, attach_lease, _) = slot
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .begin_attach(lease, frame)
            .unwrap();
        assert_eq!(
            complete_attach_on_main_thread(&slot, sid, attach_lease, frame, true),
            CompleteAttachOutcome::Attached {
                updated_frame: None
            }
        );

        let (disc_sid, disc_lease) =
            begin_disconnect(&slot, |h| h.send(SessionCommand::Disconnect)).unwrap();
        assert_eq!(disc_sid, 7);

        // 重复调用 Disconnect 必须幂等忽略。
        assert!(begin_disconnect(&slot, |h| h.send(SessionCommand::Disconnect)).is_none());

        let sent = finish_disconnect_on_main_thread(&slot, disc_sid, |h| {
            h.send(SessionCommand::Disconnect)
        });
        assert!(sent);
        assert_eq!(
            slot.lock().unwrap().as_ref().unwrap().handle.commands(),
            vec![SessionCommand::Disconnect]
        );

        drop(disc_lease);
        assert!(dropped.load(Ordering::SeqCst));
    }

    #[test]
    fn host_runtime_tracks_updates_and_rotates_temp_code_on_disconnect() {
        let mut rt = HostRuntime::new();
        rt.allow_remote_assist = true;
        assert!(!rt.custom_password);
        assert_eq!(rt.password.len(), host_bridge::TEMP_CODE_LEN);
        let initial_code = rt.password.clone();

        assert!(!rt.apply_update(&HostUpdate::Listening {
            listen_addr: "0.0.0.0:9901".to_string(),
            display_addr: "192.168.1.10:9901".to_string(),
            backend: "auto".to_string(),
        }));
        let snap = rt.snapshot();
        assert_eq!(snap.listen_addr.as_deref(), Some("0.0.0.0:9901"));
        assert_eq!(snap.display_addr.as_deref(), Some("192.168.1.10:9901"));
        assert_eq!(snap.backend, "auto");

        let prompt = HostApprovalPrompt {
            generation: 3,
            session_id: 99,
            remote_addr: "192.168.1.20:51234".to_string(),
            requested_res: "1920x1080".to_string(),
            requested_fps: 60,
            password_verified: true,
        };
        assert!(!rt.apply_update(&HostUpdate::ApprovalRequested(prompt.clone())));
        assert_eq!(rt.pending_approval, Some(prompt.clone()));

        // 不匹配的代次取消不应清除当前待审批请求。
        assert!(!rt.apply_update(&HostUpdate::ApprovalCancelled { generation: 2 }));
        assert_eq!(rt.pending_approval, Some(prompt));

        // 匹配代次取消应清除。
        assert!(!rt.apply_update(&HostUpdate::ApprovalCancelled { generation: 3 }));
        assert!(rt.pending_approval.is_none());

        // 连接建立后记录 peer，工作线程推送 PasswordRotated 更新临时验证码；ClientDisconnected 不再在轮询侧重复轮换。
        assert!(!rt.apply_update(&HostUpdate::ClientConnected {
            remote_addr: "192.168.1.20:51234".to_string(),
        }));
        assert_eq!(rt.connected_peer.as_deref(), Some("192.168.1.20:51234"));

        let rotated_code = "ABCD2345".to_string();
        assert_ne!(rotated_code, initial_code);
        assert!(!rt.apply_update(&HostUpdate::PasswordRotated {
            password: rotated_code.clone(),
        }));
        assert_eq!(rt.password, rotated_code);
        assert!(!rt.custom_password);

        assert!(!rt.apply_update(&HostUpdate::ClientDisconnected {
            reason: "控制端已断开".to_string(),
        }));
        assert!(rt.connected_peer.is_none());
        assert_eq!(rt.password, rotated_code);

        // 设置自定义密码后，断开或迟到的 PasswordRotated 均不得覆盖自定义密码。
        rt.password = "MyCustomPass!9".to_string();
        rt.custom_password = true;
        assert!(!rt.apply_update(&HostUpdate::PasswordRotated {
            password: "STALE999".to_string(),
        }));
        assert!(!rt.apply_update(&HostUpdate::ClientDisconnected {
            reason: "控制端已断开".to_string(),
        }));
        assert_eq!(rt.password, "MyCustomPass!9");
        assert!(rt.custom_password);

        // Stopped 应清空监听与连接字段并返回 true。
        assert!(rt.apply_update(&HostUpdate::Stopped));
        assert!(rt.listen_addr.is_none());
        assert!(rt.display_addr.is_none());
        assert!(rt.backend.is_empty());
    }

    #[test]
    fn server_runtime_rejects_stale_status_revisions() {
        let cfg = ServerConfig::default();
        let mut rt = ServerRuntime::new(cfg.clone());
        let initial_rev = rt.last_status.revision;
        assert!(initial_rev > 0);

        let mut stale = cfg.disabled_snapshot();
        stale.revision = initial_rev.saturating_sub(1);
        stale.server_host = "stale.example.com".to_string();
        assert!(!rt.apply_status_snapshot(&stale));
        assert_eq!(rt.last_status.revision, initial_rev);
        assert_ne!(rt.last_status.server_host, "stale.example.com");

        let mut fresh = cfg.disabled_snapshot();
        fresh.server_host = "fresh.example.com".to_string();
        assert!(fresh.revision > initial_rev);
        assert!(rt.apply_status_snapshot(&fresh));
        assert_eq!(rt.last_status.server_host, "fresh.example.com");
    }

    /// 回归测试（U-H2 / U-H3）：
    /// 1) 无活动会话（`session == None`）时，`current_session_snapshot` 绝不返回残留的 `Ended`；
    /// 2) 活动会话切为新代际号 `sid = 2` 后，旧代际号 `sid = 1` 的快照不被返回，且
    ///    `should_emit_session_updates(..., 1)` 返回 `false` 阻止旧事件污染新会话；
    /// 3) `clear_session_snapshot_if_idle` 仅在无活动会话时清空快照，不影响活动会话。
    #[test]
    fn session_snapshot_guards_stale_ended_and_cross_generation_updates() {
        let session_slot: Mutex<Option<ActiveSession<FakeSessionHandle>>> = Mutex::new(None);
        let snap_slot: Mutex<Option<(u64, SessionUpdate)>> = Mutex::new(None);

        // 即使快照槽残留旧会话的 Ended，无活动会话时也必须返回 None（U-H2）。
        record_session_update_locked(
            &snap_slot,
            1,
            SessionUpdate::Ended {
                reason: "旧会话已结束".to_string(),
                recoverable: false,
                ui_error: None,
            },
        );
        assert_eq!(current_session_snapshot(&session_slot, &snap_slot), None);

        // open_session_window 在无活动会话时调用 clear_session_snapshot_if_idle 应彻底清空。
        clear_session_snapshot_if_idle(&session_slot, &snap_slot);
        assert!(snap_slot.lock().unwrap().is_none());

        // 启动新会话 sid = 2，但假设快照里仍存在 sid = 1 的更新：代际号不匹配必须过滤。
        *session_slot.lock().unwrap() =
            Some(ActiveSession::new(2, FakeSessionHandle::default(), false));
        record_session_update_locked(
            &snap_slot,
            1,
            SessionUpdate::Ended {
                reason: "过期事件".to_string(),
                recoverable: false,
                ui_error: None,
            },
        );
        assert_eq!(current_session_snapshot(&session_slot, &snap_slot), None);
        assert!(
            !should_emit_session_updates(&session_slot, 1, false),
            "旧会话 sid=1 不得向新会话 sid=2 发射事件"
        );
        assert!(
            !should_emit_session_updates(&session_slot, 1, true),
            "旧会话 sid=1 即便携带 Ended 也不得污染新会话 sid=2"
        );
        assert!(
            should_emit_session_updates(&session_slot, 2, false),
            "当前活动会话 sid=2 应允许发射事件"
        );

        // 记录 sid = 2 的更新后，current_session_snapshot 正常返回，且 clear_if_idle 不误清。
        let connecting = SessionUpdate::Connecting {
            phase: rc_ui::session_bridge::ConnectPhase::Connecting,
            watch_only: true,
        };
        record_session_update_locked(&snap_slot, 2, connecting.clone());
        assert_eq!(
            current_session_snapshot(&session_slot, &snap_slot),
            Some(connecting.clone())
        );
        clear_session_snapshot_if_idle(&session_slot, &snap_slot);
        assert_eq!(
            current_session_snapshot(&session_slot, &snap_slot),
            Some(connecting)
        );
    }

    /// 回归测试（H11）：当 `disconnect_active_session` 已清空会话槽（`slot == None`）时，
    /// 后台轮询器在 `saw_ended == false` 的陈旧批次必须被阻止发射（避免复活死终端或旧端口映射），
    /// 而轮询器自身观察到 `SessionUpdate::Ended` 并摘除会话的终态批次（`saw_ended == true`）允许发射。
    #[test]
    fn should_emit_session_updates_blocks_stale_non_ended_when_slot_cleared() {
        let session_slot: Mutex<Option<ActiveSession<FakeSessionHandle>>> = Mutex::new(None);
        assert!(
            !should_emit_session_updates(&session_slot, 42, false),
            "槽位已清空且 saw_ended=false 时不得发射陈旧非终态事件"
        );
        assert!(
            should_emit_session_updates(&session_slot, 42, true),
            "槽位已清空且 saw_ended=true 时应允许发射本批次终态事件"
        );
    }

    #[test]
    fn current_session_snapshot_and_screen_state_atomic_guards() {
        let session_slot: Mutex<Option<ActiveSession<FakeSessionHandle>>> = Mutex::new(None);
        let snap_slot: Mutex<Option<(u64, SessionUpdate)>> = Mutex::new(None);

        assert_eq!(
            current_session_snapshot_and_screen_state(&session_slot, &snap_slot),
            (None, None)
        );

        let mut active = ActiveSession::new(7, FakeSessionHandle::default(), false);
        active.host_screen_state = Some((true, true));
        *session_slot.lock().unwrap() = Some(active);

        let connecting = SessionUpdate::Connecting {
            phase: rc_ui::session_bridge::ConnectPhase::Connecting,
            watch_only: false,
        };
        record_session_update_locked(&snap_slot, 7, connecting.clone());
        assert_eq!(
            current_session_snapshot_and_screen_state(&session_slot, &snap_slot),
            (Some(connecting.clone()), Some((true, true)))
        );

        // Once disconnecting=true, both snapshot and screen_state must be suppressed atomically.
        session_slot.lock().unwrap().as_mut().unwrap().disconnecting = true;
        assert_eq!(
            current_session_snapshot_and_screen_state(&session_slot, &snap_slot),
            (None, None)
        );

        // Non-locked & non-suspended state returns None for replay screen_state.
        let mut active2 = ActiveSession::new(8, FakeSessionHandle::default(), false);
        active2.host_screen_state = Some((false, false));
        *session_slot.lock().unwrap() = Some(active2);
        record_session_update_locked(&snap_slot, 8, connecting.clone());
        assert_eq!(
            current_session_snapshot_and_screen_state(&session_slot, &snap_slot),
            (Some(connecting), None)
        );
    }

    #[test]
    fn active_session_info_exposes_media_phase_and_connection_mode() {
        let inactive = ActiveSessionInfo::inactive();
        assert!(!inactive.active);
        assert!(!inactive.media_active);
        assert!(inactive.phase.is_empty());
        assert_eq!(inactive.connection_mode, ConnectionMode::Auto);

        let mut active = ActiveSession::new(9, FakeSessionHandle::default(), false);
        active.set_meta(ActiveSessionMeta {
            target: "604928235".to_string(),
            device_key: "604928235".to_string(),
            device_name: "Studio Mac".to_string(),
            media_active: false,
            tools_only: true,
            phase: "connecting".to_string(),
            connection_mode: ConnectionMode::P2pOnly,
            ..Default::default()
        });
        let info = active.info();
        assert!(info.active);
        assert!(!info.media_active);
        assert_eq!(info.phase, "connecting");
        assert_eq!(info.connection_mode, ConnectionMode::P2pOnly);

        let serialized = serde_json::to_value(&info).expect("serialize ActiveSessionInfo");
        assert_eq!(serialized["mediaActive"], serde_json::json!(false));
        assert_eq!(serialized["phase"], serde_json::json!("connecting"));
        assert_eq!(serialized["connectionMode"], serde_json::json!("p2p_only"));

        // Reconnecting snapshot falls back to last_session_params while auto_reconnect_active is non-zero at current epoch.
        let app_state = AppState::new_for_test();
        *app_state.last_session_params.lock().unwrap() = Some((false, active.meta.clone()));
        assert!(!app_state.active_session_info().active);

        app_state.auto_reconnect_active.store(1, Ordering::Release);
        let reconn = app_state.active_session_info();
        assert!(reconn.active);
        assert!(!reconn.connected);
        assert_eq!(reconn.phase, "reconnecting");
        assert_eq!(reconn.connection_mode, ConnectionMode::P2pOnly);
        assert!(!reconn.media_active);

        // wake_auto_reconnect increments wake sequence monotonically.
        let before = *app_state.auto_reconnect_wake.0.lock().unwrap();
        app_state.wake_auto_reconnect();
        let after = *app_state.auto_reconnect_wake.0.lock().unwrap();
        assert_eq!(after, before.wrapping_add(1));
    }

    #[test]
    fn auto_reconnect_active_guard_token_cas_does_not_clobber_successor() {
        let state = AppState::new_for_test();
        state.session_open_epoch.store(1, Ordering::Release);

        // Task A acquires token for epoch 1.
        let guard_a = state
            .try_acquire_auto_reconnect(1, 1, "网络中断".to_string())
            .expect("Task A should acquire epoch 1");
        let token_a = guard_a.token();
        assert_ne!(token_a, 0);
        assert!(state.is_auto_reconnect_active());

        // Same-epoch duplicate acquisition must be rejected.
        assert!(state
            .try_acquire_auto_reconnect(1, 1, "重复".to_string())
            .is_none());

        // Epoch advances to 2 (e.g. user reconnected or switched mode) while Task A is still unwinding.
        state.session_open_epoch.store(2, Ordering::Release);
        assert!(
            !state.is_auto_reconnect_active(),
            "old epoch token must not report active for new epoch 2"
        );

        // Task B for epoch 2 takes over cleanly even before Task A drops.
        let guard_b = state
            .try_acquire_auto_reconnect(2, 1, "新会话断开".to_string())
            .expect("Task B should take over stale token");
        let token_b = guard_b.token();
        assert!(token_b > token_a);
        assert_eq!(state.auto_reconnect_active.load(Ordering::Acquire), token_b);
        assert!(state.is_auto_reconnect_active());

        // Task A finally exits and drops its guard: CAS(token_a -> 0) must NOT clobber Task B.
        drop(guard_a);
        assert_eq!(
            state.auto_reconnect_active.load(Ordering::Acquire),
            token_b,
            "stale Task A drop must not clear Task B token"
        );
        assert!(state.is_auto_reconnect_active());

        // Task B exits and drops its guard: CAS(token_b -> 0) clears cleanly.
        drop(guard_b);
        assert_eq!(state.auto_reconnect_active.load(Ordering::Acquire), 0);
        assert!(!state.is_auto_reconnect_active());
    }

    #[test]
    fn active_session_info_reports_connecting_during_signaling_negotiation() {
        let state = AppState::new_for_test();
        let epoch = state.session_open_epoch.fetch_add(1, Ordering::AcqRel) + 1;

        let headless_meta = ActiveSessionMeta {
            target: "604928235".to_string(),
            device_key: "604928235".to_string(),
            device_name: "Studio Mac".to_string(),
            tools_only: true,
            media_active: false,
            phase: "connecting".to_string(),
            connection_mode: ConnectionMode::Auto,
            ..Default::default()
        };
        *state.last_session_params.lock().unwrap() = Some((false, headless_meta));
        assert!(!state.active_session_info().active);

        // Entering signaling negotiation sets connecting_epoch = current epoch.
        state.connecting_epoch.store(epoch, Ordering::Release);
        let info = state.active_session_info();
        assert!(info.active);
        assert!(!info.connected);
        assert_eq!(info.phase, "connecting");
        assert!(
            !info.media_active,
            "tools_only=true must yield media_active=false"
        );
        assert_eq!(info.target.as_deref(), Some("604928235"));
        assert_eq!(info.device_key.as_deref(), Some("604928235"));
        assert_eq!(info.device_name.as_deref(), Some("Studio Mac"));
        assert_eq!(info.connection_mode, ConnectionMode::Auto);

        // Desktop meta sets media_active=true.
        state
            .last_session_params
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .1
            .tools_only = false;
        let desktop_info = state.active_session_info();
        assert!(desktop_info.active);
        assert!(desktop_info.media_active);
        assert_eq!(desktop_info.phase, "connecting");

        // Clearing connecting_epoch restores inactive when slot is None.
        state.clear_connecting_epoch(epoch);
        assert!(!state.active_session_info().active);
    }

    #[test]
    fn terminal_lock_state_snapshot_defaults_and_camel_case_serialization() {
        let snap = TerminalLockStateSnapshot::default();
        assert!(!snap.required);
        assert!(!snap.unlocked);
        assert!(snap.allow_terminal);
        let json = serde_json::to_value(&snap).expect("serialize TerminalLockStateSnapshot");
        assert_eq!(json["required"], serde_json::Value::Bool(false));
        assert_eq!(json["unlocked"], serde_json::Value::Bool(false));
        assert_eq!(json["retryAfterSecs"], serde_json::Value::Number(0.into()));
        assert_eq!(json["hasSavedPassword"], serde_json::Value::Bool(false));
        assert_eq!(json["allowTerminal"], serde_json::Value::Bool(true));

        let mut active = ActiveSession::new(10, FakeSessionHandle::default(), false);
        active.pending_terminal_remember = Some((
            zeroize::Zeroizing::new("604928235".to_string()),
            zeroize::Zeroizing::new("secret-pw".to_string()),
        ));
        active.clear_pending_terminal_remember();
        assert!(active.pending_terminal_remember.is_none());

        let t0 = std::time::Instant::now();
        active.set_terminal_cooldown(30, t0);
        assert_eq!(active.terminal_lock_snapshot_at(t0).retry_after_secs, 30);
        assert_eq!(
            active
                .terminal_lock_snapshot_at(t0 + std::time::Duration::from_secs(12))
                .retry_after_secs,
            18
        );
        assert_eq!(
            active
                .terminal_lock_snapshot_at(
                    t0 + std::time::Duration::from_secs(12) + std::time::Duration::from_millis(500)
                )
                .retry_after_secs,
            18
        );
        assert_eq!(
            active
                .terminal_lock_snapshot_at(t0 + std::time::Duration::from_secs(30))
                .retry_after_secs,
            0
        );
    }

    #[test]
    fn cap_drawable_size_to_video_caps_hi_dpi_stage_rect_to_video_resolution() {
        // Retina 2x 物理容器 (3024x1890) 渲染 1920x1080 等比视口（16:9 fit => 3024x1701）
        // 必须上限钳制至远端源分辨率 (1920, 1080)，避免 2.48x~4x 浪费 GPU 填充。
        assert_eq!(
            cap_drawable_size_to_video(3024, 1701, Some((1920, 1080))),
            (1920, 1080)
        );
        // 窗口小于视频源分辨率时不放大（保持实际物理像素尺寸）。
        assert_eq!(
            cap_drawable_size_to_video(1280, 720, Some((1920, 1080))),
            (1280, 720)
        );
        // 未协商视频尺寸时原样透传。
        assert_eq!(cap_drawable_size_to_video(2560, 1440, None), (2560, 1440));
    }

    #[test]
    fn send_input_fast_dispatches_without_blocking_on_session_prefs_or_server_locks() {
        let state = AppState::new_for_test();
        state.client_locked.store(false, Ordering::Release);
        state.input_gate_ok.store(true, Ordering::Release);

        let handle = SessionHandle::spawn(rc_ui::session_bridge::UiSessionConfig {
            connect_addr: SocketAddr::from(([127, 0, 0, 1], 1)),
            tools_only: true,
            ..Default::default()
        });
        let active = ActiveSession::new(77, handle, false);
        state.set_active_input(active.input_target());
        active.handle.set_watch_only(true);
        drop(active);

        // 模拟其他后台线程/IPC 正在长期占用 session、prefs、server 三把锁：
        // send_input_fast 仍必须在零阻塞下完成门禁检查与分发。
        let _sess_g = state.session.lock().unwrap();
        let _prefs_g = state.prefs.lock().unwrap();
        let _srv_g = state.server.lock().unwrap();

        let res = state.send_input_fast(&UiInputEvent::MouseMove {
            x: 100.0,
            y: 100.0,
            stage_w: 800.0,
            stage_h: 600.0,
        });
        assert!(res.is_ok());

        // 锁定时原子快路径立即拦截，不回落慢路径触碰 prefs 锁。
        state.client_locked.store(true, Ordering::Release);
        let locked_err = state
            .send_input_fast(&UiInputEvent::MouseMove {
                x: 10.0,
                y: 10.0,
                stage_w: 800.0,
                stage_h: 600.0,
            })
            .expect_err("client_locked=true 必须拒收输入");
        assert!(locked_err.contains("已锁定"));
    }
}
