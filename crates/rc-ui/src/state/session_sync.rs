use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};

use rc_ui::app_prefs::ConnectionMode;
use rc_ui::input_bridge::UiInputEvent;
use rc_ui::metal_attach::Frame;
use rc_ui::session_bridge::{LayerLease, SessionHandle, SessionInputHandle, SessionUpdate};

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

/// 缓存的被控端锁屏、采集挂起与远程密码解锁能力状态快照。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CachedHostScreenState {
    /// 被控端当前是否处于系统锁屏界面。
    pub locked: bool,
    /// 被控端屏幕采集当前是否处于挂起/待恢复态。
    pub capture_suspended: bool,
    /// 被控端当前是否处于登录前界面（macOS `LoginWindow`）。
    pub login_window: bool,
    /// 当前被控端系统登录用户名（Aqua 锁屏展示用）。
    pub username: Option<String>,
    /// 被控端当前是否具备通过密码直接解锁物理桌面的平台能力。
    pub supports_desktop_unlock: bool,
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
#[derive(Clone, Default, PartialEq, Eq)]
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
    /// 本次无头会话是否由单应用窗口选择器发起（用于区分应用选择器无头会话与 W2/W3/W4 或后台远程更新无头会话）。
    pub picker_owned: bool,
    /// 本次会话是否开启端到端 mTLS 加密握手。
    pub encrypt_connection: bool,
    /// 当前会话实际 negotiated 是否激活了 mTLS/E2EE。
    pub mtls_active: bool,
    /// 对端设备证书 SHA-256 指纹（启用 mTLS 时由握手提取）。
    pub peer_cert_fingerprint: Option<String>,
    /// 握手是否已成功协商。
    pub connected: bool,
    /// 协商后的传输方式标签（`"UDP LAN"` / `"UDP P2P"` / `"TCP P2P"` / `"TCP Relay"`）。
    pub transport: Option<String>,
    /// 当前会话由被控端下发的工具通道权限状态。
    pub tool_permissions: ToolPermissionsSnapshot,
}

impl std::fmt::Debug for ActiveSessionMeta {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ActiveSessionMeta")
            .field("target", &self.target)
            .field("device_key", &self.device_key)
            .field("device_name", &self.device_name)
            .field("relay_target_id", &self.relay_target_id)
            .field("password", &self.password.as_deref().map(|_| "[REDACTED]"))
            .field("width", &self.width)
            .field("height", &self.height)
            .field("fps", &self.fps)
            .field("bitrate_bps", &self.bitrate_bps)
            .field("prefer_hardware", &self.prefer_hardware)
            .field("clipboard_enabled", &self.clipboard_enabled)
            .field("audio_enabled", &self.audio_enabled)
            .field("force_relay", &self.force_relay)
            .field("connection_mode", &self.connection_mode)
            .field("media_active", &self.media_active)
            .field("phase", &self.phase)
            .field("tools_only", &self.tools_only)
            .field("picker_owned", &self.picker_owned)
            .field("encrypt_connection", &self.encrypt_connection)
            .field("mtls_active", &self.mtls_active)
            .field("peer_cert_fingerprint", &self.peer_cert_fingerprint)
            .field("connected", &self.connected)
            .field("transport", &self.transport)
            .field("tool_permissions", &self.tool_permissions)
            .finish()
    }
}

/// 面向主窗前端展示的当前活动会话只读状态快照（`list_active_sessions` / `get_active_session_info` / `session://active-list`）。
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ActiveSessionInfo {
    /// 稳定会话槽位 ID（`0` 表示无绑定会话；绑定窗口 `session-{sessionId}` / `terminal-{sessionId}` 等）。
    pub session_id: u64,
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
    /// 当前会话远端音频接收开关（用于 S1 窗口重建或快照同步时保持静音态）。
    pub audio_enabled: bool,
    /// 当前会话双向剪贴板开关（用于 S1 窗口重建或快照同步）。
    pub clipboard_enabled: bool,
}

impl ActiveSessionInfo {
    /// 返回空会话（未控制任何设备）快照。
    pub fn inactive() -> Self {
        Self::default()
    }

    /// 返回绑定指定 `session_id` 的非活动态快照。
    pub fn inactive_for_sid(session_id: u64) -> Self {
        Self {
            session_id,
            ..Self::default()
        }
    }

    /// 由保存的会话元数据构造自动重连中快照。
    pub fn reconnecting_from_meta(
        session_id: u64,
        watch_only: bool,
        meta: &ActiveSessionMeta,
    ) -> Self {
        Self {
            session_id,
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
            audio_enabled: meta.audio_enabled,
            clipboard_enabled: meta.clipboard_enabled,
        }
    }

    /// 由保存的会话元数据构造信令/安全协商中快照。
    pub fn connecting_from_meta(
        session_id: u64,
        watch_only: bool,
        meta: &ActiveSessionMeta,
    ) -> Self {
        Self {
            session_id,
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
            audio_enabled: meta.audio_enabled,
            clipboard_enabled: meta.clipboard_enabled,
        }
    }
}

pub struct ActiveSession<H = Arc<SessionHandle>> {
    /// 进程内稳定会话槽位 ID（贯穿自动重连与热升级，绑定 `session-{id}` 窗口）。
    pub id: u64,
    /// 本次 `SessionHandle::spawn` 的唯一单调代际号（每次重连/新建递增，与 `id` 组成 `(sid, handle_gen)` 彻底防 ABA，P0-5）。
    pub handle_gen: u64,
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
    /// 最近一次前端上报的 CSS 逻辑像素矩形 `(x, y, width, height)`，供 `ScaleFactorChanged` 跨 DPI 重算。
    pub last_css_stage_rect: Option<(f64, f64, f64, f64)>,
    /// 握手裁定的远端视频分辨率 `(width, height)`；用于 aspect-fit 视口与指针归一化对齐。
    pub video_size: Option<(u32, u32)>,
    /// 无锁打包的远端视频分辨率 `(width << 32) | height`，供输入快路径读取。
    pub video_size_packed: Arc<AtomicU64>,
    /// 当前活动会话是否已触发过 W4 持久化端口映射自动恢复。
    pub portmaps_restored: bool,
    /// 最近一次收到的被控端锁屏、采集挂起与桌面解锁能力快照（供晚挂载 S1 与单应用窗口同步）。
    pub host_screen_state: Option<CachedHostScreenState>,
    /// 待在 `DesktopUnlockResult { ok: true, already_unlocked: false }` 确认后才写入钥匙串的 `(device_key, password)`。
    pub pending_desktop_remember: Option<(zeroize::Zeroizing<String>, zeroize::Zeroizing<String>)>,
    /// 当前是否有一笔桌面密码解锁请求（手动或钥匙串一键）正在进行中，防并发覆盖 `pending_desktop_remember`。
    pub desktop_unlock_in_flight: bool,
    /// 当前是否有一笔钥匙串静默桌面解锁正在进行中。
    pub desktop_unlock_auto_in_flight: bool,
    /// 单调递增桌面解锁操作代际号（防自动解锁读钥匙串间隙竞态）。
    pub desktop_unlock_seq: u64,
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
    /// 最近一次协商成功状态（含 `local_ip`/`remote_ip`/`backend`/`mtls_active`，供 S1 晚挂载重放）。
    pub last_negotiated: Option<SessionUpdate>,
    /// 最近一次低频网络与 NAT 诊断快照（供 S1 晚挂载重放；重连时清空）。
    pub last_network_diagnostics: Option<SessionUpdate>,
    /// 最近一次被控端显示器/编码能力配置（M1：供 S1 晚挂载重放，防快速局域网连接丢 HiDPI/HEVC/AV1 能力）。
    pub last_display_config: Option<SessionUpdate>,
    /// 最近一次 `codec_choice_v1` 编解码能力与切换状态快照（供 S1 晚挂载重放）。
    pub last_codec_choice_state: Option<SessionUpdate>,
    /// 最近一次被控端隐私遮罩状态（供 S1 晚挂载重放）。
    pub last_privacy_state: Option<SessionUpdate>,
    /// 最近一次被控端静音状态（供 S1 晚挂载重放）。
    pub last_host_mute_state: Option<SessionUpdate>,
    /// 最近一次被控端鼠标模式状态（供 S1 晚挂载重放）。
    pub last_mouse_mode_state: Option<SessionUpdate>,
    /// 最近一次被控端显示器列表（供 S1 晚挂载重放）。
    pub last_displays_state: Option<SessionUpdate>,
    /// 最近一次被控端光标形状/可见状态（供 S1 晚挂载重放）。
    pub last_cursor_shape_state: Option<SessionUpdate>,
    /// 按 `shape_id` 有界缓存最近 64 个光标 RGBA8 Base64 数据（供重复 `shape_id` 时重放 S1 快照）。
    pub last_cursor_shape_rgba: Vec<(u64, String)>,
    /// 最近一次被控端单应用窗口模式能力快照（供多会话下非当前 owner 切换接管单应用模式时复用）。
    pub last_window_mode_caps: Option<rc_ui::display_ctrl::WindowModeCapabilities>,
    /// 会话控制端元数据。
    pub meta: ActiveSessionMeta,
}

impl<H> ActiveSession<H> {
    /// 构造新建活动会话（初始未挂载、未断开；`handle_gen` 默认等于 `id` 兼容历史测试构造）。
    #[allow(dead_code)]
    pub fn new(id: u64, handle: H, watch_only: bool) -> Self {
        Self::with_handle_gen(id, id, handle, watch_only)
    }

    /// 构造带显式 `(id, handle_gen)` 的新建活动会话。
    pub fn with_handle_gen(id: u64, handle_gen: u64, handle: H, watch_only: bool) -> Self {
        Self {
            id,
            handle_gen,
            handle,
            watch_only,
            disconnecting: false,
            layer_state: LayerAttachment::None,
            last_stage_frame: None,
            last_css_stage_rect: None,
            video_size: None,
            video_size_packed: Arc::new(AtomicU64::new(0)),
            portmaps_restored: false,
            host_screen_state: None,
            pending_desktop_remember: None,
            desktop_unlock_in_flight: false,
            desktop_unlock_auto_in_flight: false,
            desktop_unlock_seq: 0,
            terminal_lock_state: TerminalLockStateSnapshot::default(),
            terminal_cooldown_until: None,
            pending_terminal_remember: None,
            terminal_auto_unlock_in_flight: false,
            terminal_unlock_seq: 0,
            last_negotiated: None,
            last_network_diagnostics: None,
            last_display_config: None,
            last_codec_choice_state: None,
            last_privacy_state: None,
            last_host_mute_state: None,
            last_mouse_mode_state: None,
            last_displays_state: None,
            last_cursor_shape_state: None,
            last_cursor_shape_rgba: Vec::new(),
            last_window_mode_caps: None,
            meta: ActiveSessionMeta::default(),
        }
    }

    /// 清理待确认记住的桌面解锁密码（Drop 时经 `Zeroizing` 自动擦除内存）。
    pub fn clear_pending_desktop_remember(&mut self) {
        self.pending_desktop_remember = None;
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

    /// 缓存最新光标状态及 `shape_id -> rgba_b64` 像素（若重复复用同一 `shape_id` 而无新像素则自动补齐以供 S1 重放）。
    pub fn cache_cursor_shape_state(&mut self, mut upd: SessionUpdate) {
        if let SessionUpdate::CursorShapeState {
            shape_id,
            ref mut rgba_b64,
            ..
        } = upd
        {
            if shape_id != 0 {
                if let Some(b64) = rgba_b64.as_ref() {
                    if let Some(pos) = self
                        .last_cursor_shape_rgba
                        .iter()
                        .position(|(id, _)| *id == shape_id)
                    {
                        self.last_cursor_shape_rgba.remove(pos);
                    }
                    if self.last_cursor_shape_rgba.len() >= 64 {
                        self.last_cursor_shape_rgba.remove(0);
                    }
                    self.last_cursor_shape_rgba.push((shape_id, b64.clone()));
                } else if let Some((_, cached)) = self
                    .last_cursor_shape_rgba
                    .iter()
                    .find(|(id, _)| *id == shape_id)
                {
                    *rgba_b64 = Some(cached.clone());
                }
            }
        }
        self.last_cursor_shape_state = Some(upd);
    }

    /// 导出前端展示所需的会话状态快照。
    pub fn info(&self) -> ActiveSessionInfo {
        if self.disconnecting {
            return ActiveSessionInfo::inactive_for_sid(self.id);
        }
        ActiveSessionInfo {
            session_id: self.id,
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
            audio_enabled: self.meta.audio_enabled,
            clipboard_enabled: self.meta.clipboard_enabled,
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

    /// 在收到 `Negotiated` 且持有硬件 `LayerLease` 时进入 `Attaching` 态，返回主线程挂载参数 `(sid, handle_gen, lease, frame)`。
    pub fn begin_attach(
        &mut self,
        lease: LayerLease,
        fallback_frame: Frame,
    ) -> Option<(u64, u64, LayerLease, Frame)> {
        if self.disconnecting || !self.layer_state.is_none() {
            return None;
        }
        self.layer_state = LayerAttachment::Attaching(lease.clone());
        let frame = self.effective_layer_frame(fallback_frame);
        Some((self.id, self.handle_gen, lease, frame))
    }

    /// 关闭 S1 窗口但保留底层无头工具会话时，将图层状态复位为 `None` 并返回待主线程摘除的 `LayerLease`。
    pub fn reset_layer_for_headless(&mut self) -> Option<LayerLease> {
        self.last_css_stage_rect = None;
        let prev = std::mem::replace(&mut self.layer_state, LayerAttachment::None);
        match prev {
            LayerAttachment::Attached(lease) | LayerAttachment::Attaching(lease) => Some(lease),
            LayerAttachment::None => None,
        }
    }
}

/// 主线程执行 `attach_layer` 前复核：仅当 `sid` 仍为当前未断开会话且处于 `Attaching(lease)`
/// 时返回本次挂载应使用的最新等比物理 `Frame`；否则返回 `None` 跳过挂载。
#[cfg(test)]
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
#[cfg(test)]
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

/// 单次会话已转发但尚未释放的 DOM 键鼠按压状态追踪器（仅键/按钮事件触碰，移动/滚轮零开销）。
#[derive(Debug, Default)]
pub struct HeldInputTracker {
    pressed_keys: Vec<String>,
    pressed_buttons_mask: u8,
}

fn is_modifier_dom_code(code: &str) -> bool {
    matches!(
        code,
        "ControlLeft"
            | "ControlRight"
            | "ShiftLeft"
            | "ShiftRight"
            | "AltLeft"
            | "AltRight"
            | "MetaLeft"
            | "MetaRight"
    )
}

fn modifier_flags_from_codes(codes: &[String]) -> (bool, bool, bool, bool) {
    let mut ctrl = false;
    let mut shift = false;
    let mut alt = false;
    let mut meta = false;
    for c in codes {
        match c.as_str() {
            "ControlLeft" | "ControlRight" => ctrl = true,
            "ShiftLeft" | "ShiftRight" => shift = true,
            "AltLeft" | "AltRight" => alt = true,
            "MetaLeft" | "MetaRight" => meta = true,
            _ => {}
        }
    }
    (ctrl, shift, alt, meta)
}

impl HeldInputTracker {
    /// 上限防极端异常注入无界增长（物理键盘并发按压远小于 32 键）。
    const MAX_TRACKED_KEYS: usize = 32;

    /// 记录键/鼠标按钮按下或抬起状态（排除锁存键 `CapsLock` 及空键码）。
    pub fn record_ui_input(&mut self, ev: &UiInputEvent) {
        match ev {
            UiInputEvent::Key { code, pressed, .. } => {
                if code.is_empty() || code == "CapsLock" {
                    return;
                }
                if *pressed {
                    if !self.pressed_keys.iter().any(|k| k == code)
                        && self.pressed_keys.len() < Self::MAX_TRACKED_KEYS
                    {
                        self.pressed_keys.push(code.clone());
                    }
                } else {
                    self.pressed_keys.retain(|k| k != code);
                }
            }
            UiInputEvent::MouseButton { button, pressed } => {
                if *button <= 4 {
                    let bit = 1u8 << *button;
                    if *pressed {
                        self.pressed_buttons_mask |= bit;
                    } else {
                        self.pressed_buttons_mask &= !bit;
                    }
                }
            }
            UiInputEvent::MouseMove { .. } | UiInputEvent::MouseWheel { .. } => {}
        }
    }

    /// 排空全部仍处于按下态的鼠标键与键盘键（先鼠标/普通键、后修饰键，逐位递减修饰快照）。
    pub fn drain_release_events(&mut self) -> Vec<UiInputEvent> {
        let mut out = Vec::new();
        let mask = self.pressed_buttons_mask;
        self.pressed_buttons_mask = 0;
        if mask != 0 {
            for btn in 0u8..=4 {
                if (mask & (1u8 << btn)) != 0 {
                    out.push(UiInputEvent::MouseButton {
                        button: btn,
                        pressed: false,
                    });
                }
            }
        }
        if self.pressed_keys.is_empty() {
            return out;
        }
        let keys = std::mem::take(&mut self.pressed_keys);
        let mut normal = Vec::new();
        let mut mods = Vec::new();
        for code in keys {
            if is_modifier_dom_code(&code) {
                mods.push(code);
            } else {
                normal.push(code);
            }
        }
        let (ctrl, shift, alt, meta) = modifier_flags_from_codes(&mods);
        for code in normal {
            out.push(UiInputEvent::Key {
                code,
                pressed: false,
                ctrl,
                shift,
                alt,
                meta,
            });
        }
        while let Some(code) = mods.pop() {
            let (ctrl, shift, alt, meta) = modifier_flags_from_codes(&mods);
            out.push(UiInputEvent::Key {
                code,
                pressed: false,
                ctrl,
                shift,
                alt,
                meta,
            });
        }
        out
    }
}

/// 独立于 `SessionEntry::state` 的高频键鼠输入快路径目标句柄（供 `send_input_event` 与单应用代理输入无锁/低锁直达队列）。
#[derive(Clone)]
pub struct ActiveInputTarget {
    /// 对应活动会话槽位 ID `ActiveSession::id`。
    pub sid: u64,
    /// 对应本次 `SessionHandle::spawn` 代际号 `ActiveSession::handle_gen`（防重连 ABA）。
    pub handle_gen: u64,
    /// 轻量可克隆会话输入句柄（内部直接推入 `BoundedInputQueue` 并按需唤醒发送传输）。
    pub input: SessionInputHandle,
    /// 指向活动 `SessionHandle` 的弱引用（用于单应用窗口键鼠/IME 快路径直投，绕开 `AppState::session` 粗锁，PERF-P2-3）。
    pub window_session: Weak<SessionHandle>,
    /// 无锁打包的远端视频分辨率 `(width << 32) | height`。
    pub video_size_packed: Arc<AtomicU64>,
    /// 镜像观看模式标志（供快捷键 tap 与按压追踪无锁判定，脱离 `AppState::session` 粗锁）。
    pub watch_only: Arc<AtomicBool>,
    /// 当前会话仍处于按下态的 DOM 键鼠集合（仅在 Key/MouseButton 时短持锁更新）。
    pub held: Arc<Mutex<HeldInputTracker>>,
}

impl ActiveInputTarget {
    /// 读取最新远端视频分辨率。
    #[inline]
    pub fn video_size(&self) -> Option<(u32, u32)> {
        unpack_video_size(self.video_size_packed.load(Ordering::Acquire))
    }

    /// 同步更新镜像观看模式标志。
    #[inline]
    pub fn set_watch_only(&self, enabled: bool) {
        self.watch_only.store(enabled, Ordering::Release);
    }

    /// 仅对 Key / MouseButton 记录按压态（MouseMove / MouseWheel 零锁直返）。
    #[inline]
    pub fn record_ui_input(&self, ev: &UiInputEvent) {
        if matches!(
            ev,
            UiInputEvent::MouseMove { .. } | UiInputEvent::MouseWheel { .. }
        ) {
            return;
        }
        if self.watch_only.load(Ordering::Acquire) || !self.input.is_running() {
            return;
        }
        self.held
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .record_ui_input(ev);
    }

    /// 在仍允许发送输入时排空全部按住键鼠并补发配对抬起事件（用于切入 `watch_only` 前零竞态收口）。
    pub fn release_all_held(&self) {
        let events = self
            .held
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain_release_events();
        if events.is_empty() {
            return;
        }
        let video_size = self.video_size();
        for ev in &events {
            let _ = self.input.send_ui_input(ev, video_size);
        }
    }

    /// 低锁直投原生按键扫描码（供 macOS `SystemShortcutTap` 回调使用，绝不触碰 `AppState::session` 粗锁）。
    #[inline]
    pub fn send_native_key(&self, scancode: u16, pressed: bool, modifiers: u8) {
        if self.watch_only.load(Ordering::Acquire) || !self.input.is_running() {
            return;
        }
        self.input.send_input(rc_input::InputEvent::Key {
            scancode,
            pressed,
            modifiers,
        });
    }

    /// 低锁直投单应用窗口键鼠输入事件（绕开 `AppState::session` 粗锁，PERF-P2-3）。
    #[inline]
    pub fn send_window_input(&self, window_id: u32, ev: rc_input::InputEvent) {
        if window_id == 0 || self.watch_only.load(Ordering::Acquire) || !self.input.is_running() {
            return;
        }
        if let Some(session) = self.window_session.upgrade() {
            session.send_window_input_fast(window_id, ev);
        }
    }

    /// 低锁直投单应用窗口本地 IME Unicode 文本（绕开 `AppState::session` 粗锁）。
    #[inline]
    pub fn send_window_unicode_text(&self, window_id: u32, text: String) {
        if self.watch_only.load(Ordering::Acquire) || !self.input.is_running() || text.is_empty() {
            return;
        }
        if let Some(session) = self.window_session.upgrade() {
            session.send_window_unicode_text(window_id, text);
        }
    }
}

impl ActiveSession<Arc<SessionHandle>> {
    /// 提取用于高频键鼠输入的轻量目标句柄（脱离 `AppState::session` 锁）。
    pub fn input_target(&self) -> ActiveInputTarget {
        ActiveInputTarget {
            sid: self.id,
            handle_gen: self.handle_gen,
            input: self.handle.input_handle(),
            window_session: Arc::downgrade(&self.handle),
            video_size_packed: Arc::clone(&self.video_size_packed),
            watch_only: Arc::new(AtomicBool::new(self.watch_only)),
            held: Arc::new(Mutex::new(HeldInputTracker::default())),
        }
    }
}

/// 主线程执行 `sync_layer_frame` 前复核：仅当 `sid` 仍为当前未断开会话且 `lease` 仍已挂载时返回 `true`。
#[cfg(test)]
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
#[cfg(test)]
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
#[cfg(test)]
pub fn clear_session_snapshot_locked(snapshot_slot: &Mutex<Option<(u64, SessionUpdate)>>) {
    *snapshot_slot.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// 在已持有 `session` 锁的前提下记录当前活动会话的最新状态快照（U-H2 / U-H3）。
#[cfg(test)]
pub fn record_session_update_locked(
    snapshot_slot: &Mutex<Option<(u64, SessionUpdate)>>,
    sid: u64,
    upd: SessionUpdate,
) {
    *snapshot_slot.lock().unwrap_or_else(|e| e.into_inner()) = Some((sid, upd));
}

/// 若当前无活动会话，原子清空残留的会话快照（供 `open_session_window` 打开新窗口前调用，U-H2）。
#[cfg(test)]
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

/// `session_snapshot` 返回的辅助会话状态缓存（供 S1 晚挂载重放）。
#[derive(Debug, Clone, Default)]
pub struct CachedSessionAuxUpdates {
    /// 最近一次屏幕锁定/挂起状态（仅当为锁定或挂起时有值）。
    pub screen_state: Option<CachedHostScreenState>,
    /// 最近一次协商成功状态（含 `local_ip`/`remote_ip`/`backend`）。
    pub negotiated: Option<SessionUpdate>,
    /// 最近一次低频网络与 NAT 诊断快照。
    pub network_diagnostics: Option<SessionUpdate>,
    /// 最近一次被控端显示器/编码能力配置。
    pub display_config: Option<SessionUpdate>,
    /// 最近一次 `codec_choice_v1` 编解码能力与切换状态快照。
    pub codec_choice_state: Option<SessionUpdate>,
    /// 最近一次被控端隐私遮罩状态。
    pub privacy_state: Option<SessionUpdate>,
    /// 最近一次被控端静音状态。
    pub host_mute_state: Option<SessionUpdate>,
    /// 最近一次被控端鼠标模式状态。
    pub mouse_mode_state: Option<SessionUpdate>,
    /// 最近一次被控端显示器列表。
    pub displays_state: Option<SessionUpdate>,
    /// 最近一次被控端光标形状/可见状态。
    pub cursor_shape_state: Option<SessionUpdate>,
}

impl CachedSessionAuxUpdates {
    /// 是否存在任一需要向晚挂载 S1 窗口重放的辅助状态事件。
    pub fn has_any_replayable(&self) -> bool {
        self.screen_state.is_some()
            || self.negotiated.is_some()
            || self.display_config.is_some()
            || self.codec_choice_state.is_some()
            || self.network_diagnostics.is_some()
            || self.privacy_state.is_some()
            || self.host_mute_state.is_some()
            || self.mouse_mode_state.is_some()
            || self.displays_state.is_some()
            || self.cursor_shape_state.is_some()
    }
}

/// 在单次 `session -> last_session_update` 锁内原子读取当前活动会话的状态快照与缓存辅助状态。
///
/// 若当前无活动会话或会话已进入 `disconnecting`，返回 `(None, CachedSessionAuxUpdates::default())`。
pub fn current_session_snapshot_and_aux<H>(
    session_slot: &Mutex<Option<ActiveSession<H>>>,
    snapshot_slot: &Mutex<Option<(u64, SessionUpdate)>>,
) -> (Option<SessionUpdate>, CachedSessionAuxUpdates) {
    let guard = session_slot.lock().unwrap_or_else(|e| e.into_inner());
    let Some(active) = guard.as_ref() else {
        return (None, CachedSessionAuxUpdates::default());
    };
    if active.disconnecting {
        return (None, CachedSessionAuxUpdates::default());
    }
    let snap = snapshot_slot
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .filter(|(snap_sid, _)| *snap_sid == active.id)
        .map(|(_, upd)| upd.clone());
    let aux = CachedSessionAuxUpdates {
        screen_state: active
            .host_screen_state
            .clone()
            .filter(|s| s.locked || s.capture_suspended || s.login_window),
        negotiated: active.last_negotiated.clone(),
        network_diagnostics: active.last_network_diagnostics.clone(),
        display_config: active.last_display_config.clone(),
        codec_choice_state: active.last_codec_choice_state.clone(),
        privacy_state: active.last_privacy_state.clone(),
        host_mute_state: active.last_host_mute_state.clone(),
        mouse_mode_state: active.last_mouse_mode_state.clone(),
        displays_state: active.last_displays_state.clone(),
        cursor_shape_state: active.last_cursor_shape_state.clone(),
    };
    (snap, aux)
}

/// 在单次 `session -> last_session_update` 锁内原子读取当前活动会话的状态快照与缓存的被控端锁屏/挂起状态。
///
/// 若当前无活动会话或会话已进入 `disconnecting`，返回 `(None, None)`，避免双锁竞态或向已断开会话重放陈旧状态。
#[cfg_attr(not(test), allow(dead_code))]
pub fn current_session_snapshot_and_screen_state<H>(
    session_slot: &Mutex<Option<ActiveSession<H>>>,
    snapshot_slot: &Mutex<Option<(u64, SessionUpdate)>>,
) -> (Option<SessionUpdate>, Option<(bool, bool)>) {
    let (snap, aux) = current_session_snapshot_and_aux(session_slot, snapshot_slot);
    (
        snap,
        aux.screen_state.map(|s| (s.locked, s.capture_suspended)),
    )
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
