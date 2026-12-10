//! 远控会话建连请求与响应 DTO（从 `commands/session.rs` 抽离，并为含密字段实现脱敏 `Debug`）。

use std::fmt;

/// `open_session` 默认优先硬件后端。
fn default_prefer_hardware() -> bool {
    true
}

/// `open_session` 默认开启剪贴板与音频。
pub(super) fn default_true() -> bool {
    true
}

/// 前端发起远控会话的请求负载。
#[derive(Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenSessionRequest {
    /// 对端地址（M2 直连格式 `ip:port`，如 `"127.0.0.1:9901"`，或 9 位设备码）。
    pub target: String,
    /// 可选访问密码（对端被控端启用密码鉴权时传入）。
    #[serde(default)]
    pub password: Option<String>,
    /// 观看模式（`true` 时只读不注入输入，T21 U9）。
    #[serde(default)]
    pub watch_only: bool,
    /// 请求宽度（像素；未传时使用默认占位，实际以 Welcome 裁定为准）。
    #[serde(default)]
    pub width: Option<u32>,
    /// 请求高度（像素；未传时使用默认占位，实际以 Welcome 裁定为准）。
    #[serde(default)]
    pub height: Option<u32>,
    /// 请求帧率（fps；未传时从持久化的 `AppPrefs.fps` 读取）。
    #[serde(default)]
    pub fps: Option<u32>,
    /// 请求码率（bps；未传时从持久化的 `AppPrefs.bitrate_bps` 读取）。
    #[serde(default)]
    pub bitrate_bps: Option<u32>,
    /// 优先硬件后端（VT 解码 + Metal 呈现）。
    #[serde(default = "default_prefer_hardware")]
    pub prefer_hardware: bool,
    /// 是否启用双向剪贴板同步（默认 `true`）。
    #[serde(default = "default_true")]
    pub clipboard_enabled: bool,
    /// 是否启用远端音频流（默认 `true`）。
    #[serde(default = "default_true")]
    pub audio_enabled: bool,
    /// 对端设备名称（用于 S1 窗标题、主窗控制状态与壁纸快照归档）。
    #[serde(default)]
    pub device_name: Option<String>,
    /// 是否强制通过 TCP 中继连接（忽略 P2P 直连）。
    #[serde(default)]
    pub force_relay: bool,
    /// 连接路由模式（`"auto"` / `"p2p_only"` / `"tcp_relay"`；未传时读取持久化偏好）。
    #[serde(default)]
    pub connection_mode: Option<String>,
    /// 后台静默工具会话模式（`true` 时仅建立底层传输会话，不弹出 S1 远程桌面窗口，供 W2/W3/W4 工具按需静默建连）。
    #[serde(default)]
    pub headless: bool,
    /// 历史兼容字段（全路径强制 mTLS 1.3，反序列化容忍旧版前端传入）。
    #[serde(default)]
    #[allow(dead_code)]
    pub encrypt_connection: Option<bool>,
    /// 是否显式接管正在控制目标设备的同账号其他控制端会话（默认 `false`）。
    #[serde(default)]
    pub takeover: bool,
    /// 本次无头建连是否专由「应用窗口选择器」发起（仅此时才允许接管未绑定的选择器槽位与空闲自动收口，绝不误伤并发远程更新或 W2/W3/W4 工具会话）。
    #[serde(default)]
    pub for_window_picker: bool,
}

impl fmt::Debug for OpenSessionRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenSessionRequest")
            .field("target", &self.target)
            .field("password", &self.password.as_deref().map(|_| "[REDACTED]"))
            .field("watch_only", &self.watch_only)
            .field("width", &self.width)
            .field("height", &self.height)
            .field("fps", &self.fps)
            .field("bitrate_bps", &self.bitrate_bps)
            .field("prefer_hardware", &self.prefer_hardware)
            .field("clipboard_enabled", &self.clipboard_enabled)
            .field("audio_enabled", &self.audio_enabled)
            .field("device_name", &self.device_name)
            .field("force_relay", &self.force_relay)
            .field("connection_mode", &self.connection_mode)
            .field("headless", &self.headless)
            .field("encrypt_connection", &self.encrypt_connection)
            .field("takeover", &self.takeover)
            .field("for_window_picker", &self.for_window_picker)
            .finish()
    }
}

/// `open_session` 成功返回结果（携带目标会话 `sessionId`、对应 S1 窗口 label 及是否复用已有会话）。
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenSessionResult {
    /// 稳定会话槽位 ID（贯穿自动重连与热升级）。
    pub session_id: u64,
    /// 对应的 S1 会话窗口 label（`"session-{session_id}"`）。
    pub window_label: String,
    /// 是否复用了已存在的同设备会话（聚焦、唤醒重连或无头热升级）。
    pub reused: bool,
}
