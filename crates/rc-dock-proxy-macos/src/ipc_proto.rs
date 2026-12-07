//! 5 字节定长头 UDS 线协议消息定义、二进制视频快路径编解码与冷启动 [`PendingBuffer`]。
//!
//! 协议设计与冷启动缓冲参考自 MIT 协议项目 OpenUU (`Copyright (c) 2026 onekb`)，
//! 并按 RabbitControl 红队审计要求扩展了 `ipc_protocol_version`、`parent_exe_sha256`
//! 握手校验与安全写操作判定。

#![deny(unsafe_code)]

use std::collections::{HashMap, HashSet};

use rc_client_core::display_ctrl::{WindowContentInset, WindowKind};
use rc_encode::Codec;
use rc_input::{InputEvent, MouseButton};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

/// UDS 控制面与视频快路径协议版本号（父子握手必须严格一致，防止跨版本撕裂）。
pub const IPC_PROTOCOL_VERSION: u32 = 1;

/// 帧类型字节：二进制低延迟视频帧（18B 定长头 + Annex-B / OBU 载荷）。
pub const VIDEO_FRAME_KIND: u8 = 1;

/// 帧类型字节：双向 UTF-8 JSON 控制帧。
pub const CONTROL_FRAME_KIND: u8 = 2;

/// 5 字节帧头长度：`[kind: u8][len: u32 LE]`。
pub const IPC_FRAME_HEADER_LEN: usize = 5;

/// 二进制视频帧载荷定长头长度（18 字节）。
///
/// 布局：`[codec: u8][flags: u8][width: u16 LE][height: u16 LE][window_id: u32 LE][timestamp_us: u64 LE]`。
pub const VIDEO_HEADER_LEN: usize = 18;

/// 视频帧标志位：bit 0 = IDR 关键帧。
pub const VIDEO_FLAG_KEYFRAME: u8 = 1 << 0;

/// 父进程（主 `rc-ui`）单帧读取上限：16 MiB。
pub const MAX_PARENT_READ_BYTES: usize = 16 * 1024 * 1024;

/// 子进程（`--dock-proxy`）单帧读取上限：32 MiB。
pub const MAX_CHILD_READ_BYTES: usize = 32 * 1024 * 1024;

/// 套接字收发缓冲区目标大小：2 MiB。
pub const SOCKET_BUF_BYTES: i32 = 2 * 1024 * 1024;

/// 冷启动 `PendingBuffer` 最多缓存的控制帧数量。
pub const PENDING_CONTROL_CAP: usize = 256;

/// 冷启动 `PendingBuffer` 每窗口最多缓存的压缩视频帧数量（与 `CHILD_VIDEO_QUEUE_PER_WINDOW_CAP` 严格对齐，避免冷启动冲刷截断 GOP）。
pub const PENDING_VIDEO_FRAMES_PER_WINDOW: usize = 64;

/// 编解码器线格式枚举字节：H.264。
pub const WIRE_CODEC_H264: u8 = 0;

/// 编解码器线格式枚举字节：HEVC / H.265。
pub const WIRE_CODEC_HEVC: u8 = 1;

/// 编解码器线格式枚举字节：AV1。
pub const WIRE_CODEC_AV1: u8 = 2;

/// 将核心 [`Codec`] 编码为 1 字节视频头字段。
#[must_use]
pub const fn codec_to_wire(codec: Codec) -> u8 {
    match codec {
        Codec::H264 => WIRE_CODEC_H264,
        Codec::Hevc => WIRE_CODEC_HEVC,
        Codec::Av1 => WIRE_CODEC_AV1,
    }
}

/// 将 1 字节视频头字段还原为核心 [`Codec`]。
#[must_use]
pub const fn codec_from_wire(raw: u8) -> Option<Codec> {
    match raw {
        WIRE_CODEC_H264 => Some(Codec::H264),
        WIRE_CODEC_HEVC => Some(Codec::Hevc),
        WIRE_CODEC_AV1 => Some(Codec::Av1),
        _ => None,
    }
}

/// 跨 UDS 二进制视频快路径传输的压缩帧包（零 JSON 序列化开销）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedVideoPacket {
    /// 编码格式字节（[`WIRE_CODEC_H264`] / [`WIRE_CODEC_HEVC`] / [`WIRE_CODEC_AV1`]）。
    pub codec: u8,
    /// 标志位（bit 0 = [`VIDEO_FLAG_KEYFRAME`]）。
    pub flags: u8,
    /// 帧逻辑或编码宽度（像素，0 表示沿用流尺寸）。
    pub width: u16,
    /// 帧逻辑或编码高度（像素，0 表示沿用流尺寸）。
    pub height: u16,
    /// 目标远端窗口 ID。
    pub window_id: u32,
    /// 采集/呈现时间戳（微秒）。
    pub timestamp_us: u64,
    /// 原始 Annex-B / OBU 压缩码流字节。
    pub data: Vec<u8>,
}

impl EncodedVideoPacket {
    /// 判断本帧是否为 IDR 关键帧。
    #[inline]
    #[must_use]
    pub const fn is_keyframe(&self) -> bool {
        (self.flags & VIDEO_FLAG_KEYFRAME) != 0
    }

    /// 还原对应的 [`Codec`] 枚举。
    #[inline]
    #[must_use]
    pub const fn codec_enum(&self) -> Option<Codec> {
        codec_from_wire(self.codec)
    }
}

/// 编码通用 5 字节头帧：`[kind: u8][len: u32 LE][payload]`。
#[must_use]
pub fn encode_frame(kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(IPC_FRAME_HEADER_LEN + payload.len());
    out.push(kind);
    let len_u32 = u32::try_from(payload.len()).unwrap_or(u32::MAX);
    out.extend_from_slice(&len_u32.to_le_bytes());
    out.extend_from_slice(payload);
    out
}

/// 按拆散字段直接编码二进制视频快路径帧（5B 帧头 + 18B 视频头 + 压缩码流，零 JSON、零中间包分配）。
#[must_use]
pub fn encode_video_frame_parts(
    codec: u8,
    flags: u8,
    width: u16,
    height: u16,
    window_id: u32,
    timestamp_us: u64,
    data: &[u8],
) -> Vec<u8> {
    let payload_len = VIDEO_HEADER_LEN + data.len();
    let mut out = Vec::with_capacity(IPC_FRAME_HEADER_LEN + payload_len);
    out.push(VIDEO_FRAME_KIND);
    let len_u32 = u32::try_from(payload_len).unwrap_or(u32::MAX);
    out.extend_from_slice(&len_u32.to_le_bytes());
    out.push(codec);
    out.push(flags);
    out.extend_from_slice(&width.to_le_bytes());
    out.extend_from_slice(&height.to_le_bytes());
    out.extend_from_slice(&window_id.to_le_bytes());
    out.extend_from_slice(&timestamp_us.to_le_bytes());
    out.extend_from_slice(data);
    out
}

/// 编码二进制视频快路径帧（5B 帧头 + 18B 视频头 + 压缩码流，零 JSON）。
#[must_use]
pub fn encode_video_frame(pkt: &EncodedVideoPacket) -> Vec<u8> {
    encode_video_frame_parts(
        pkt.codec,
        pkt.flags,
        pkt.width,
        pkt.height,
        pkt.window_id,
        pkt.timestamp_us,
        &pkt.data,
    )
}

/// 从 `VIDEO_FRAME_KIND` 的载荷切片中解析 18B 定长头与压缩码流。
#[must_use]
pub fn decode_video_payload(payload: &[u8]) -> Option<EncodedVideoPacket> {
    if payload.len() < VIDEO_HEADER_LEN {
        return None;
    }
    let codec = payload[0];
    let flags = payload[1];
    let width = u16::from_le_bytes([payload[2], payload[3]]);
    let height = u16::from_le_bytes([payload[4], payload[5]]);
    let window_id = u32::from_le_bytes([payload[6], payload[7], payload[8], payload[9]]);
    let timestamp_us = u64::from_le_bytes([
        payload[10],
        payload[11],
        payload[12],
        payload[13],
        payload[14],
        payload[15],
        payload[16],
        payload[17],
    ]);
    let data = payload[VIDEO_HEADER_LEN..].to_vec();
    Some(EncodedVideoPacket {
        codec,
        flags,
        width,
        height,
        window_id,
        timestamp_us,
        data,
    })
}

/// 将任意可序列化控制消息编码为 5B 头 UTF-8 JSON 帧。
pub fn encode_control_frame<T: Serialize>(msg: &T) -> Result<Vec<u8>, serde_json::Error> {
    let json = serde_json::to_vec(msg)?;
    Ok(encode_frame(CONTROL_FRAME_KIND, &json))
}

/// 解析 `CONTROL_FRAME_KIND` 的 UTF-8 JSON 载荷。
pub fn decode_control_payload<T: DeserializeOwned>(payload: &[u8]) -> Result<T, serde_json::Error> {
    serde_json::from_slice(payload)
}

/// 父进程向代理子进程同步的单个窗口拓扑描述。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ParentToProxyWindowSpec {
    /// 远端窗口唯一 ID（macOS `CGWindowID`）。
    pub window_id: u32,
    /// 绑定的多流媒体通道 ID（`1..=255`；最小化/暂未建流时为 `0`）。
    pub stream_id: u8,
    /// 窗口标题。
    pub title: String,
    /// 窗口语义类型（主窗/次级窗/弹窗/菜单/Sheet）。
    pub kind: WindowKind,
    /// 所属父窗口 ID（弹窗/菜单关联父窗时非 `None`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_window_id: Option<u32>,
    /// 相对父窗或参考原点的逻辑 X（点）。
    pub rel_x: i32,
    /// 相对父窗或参考原点的逻辑 Y（点）。
    pub rel_y: i32,
    /// 窗口逻辑宽度（点）。
    pub width: u32,
    /// 窗口逻辑高度（点）。
    pub height: u32,
    /// 缩放百分比（`100` = 1.0x，`200` = 2.0x）。
    pub scale_factor: u16,
    /// 是否允许用户拖拽调整尺寸。
    pub resizable: bool,
    /// 是否为二级悬停预览窗（需置 `.popUpMenu` + `ignoresMouseEvents = true`）。
    pub is_overlay_preview: bool,
    /// 主窗初始建议屏幕 X（AppKit 左下角坐标）。
    pub suggested_origin_x: f32,
    /// 主窗初始建议屏幕 Y（AppKit 左下角坐标）。
    pub suggested_origin_y: f32,
    /// 可选自定义弹窗阴影裁剪内容区域。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_inset: Option<WindowContentInset>,
    /// 远端窗口当前是否处于最小化态（对应 `WindowTopologyState::Minimized`）。
    #[serde(default)]
    pub minimized: bool,
    /// 同应用窗口层级 Z 序（越大越靠前，用于 `FocusWindows` 确定性叠放）。
    #[serde(default)]
    pub z_order: i32,
}

/// 同步给独立代理进程的安全状态摘要（驱动顶栏安全盾按钮、下拉菜单与锁屏解锁入口）。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ProxySecurityState {
    /// 当前生效防窥模式（`"off"` | `"privacy"` | `"black"`）。
    #[serde(default)]
    pub privacy_mode: String,
    /// 当前防窥预设 ID（`"preset-1"`..`"preset-6"` | `"custom"`）。
    #[serde(default)]
    pub privacy_preset: String,
    /// 被控端是否支持物理隐私幕布。
    #[serde(default)]
    pub privacy_supported: bool,
    /// 被控端本机扬声器是否处于静音运行状态。
    #[serde(default)]
    pub host_muted: bool,
    /// 远控结束时是否自动恢复被控端声音设置。
    #[serde(default)]
    pub restore_audio_on_exit: bool,
    /// 远控结束时是否自动锁定被控端屏幕。
    #[serde(default)]
    pub lock_on_exit: bool,
    /// 链路传输模式展示文案（如 `"UDP LAN"` / `"UDP P2P"` / `"mTLS 中继"`）。
    #[serde(default)]
    pub transport_label: String,
    /// 对端设备证书指纹摘要（可选）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_fingerprint: Option<String>,
    /// 本会话是否允许在被控端锁屏时直接输入密码解锁（仅本人账号自控且被控端具备权限时为 `true`）。
    #[serde(default)]
    pub can_desktop_unlock: bool,
}

impl ProxySecurityState {
    /// 规范化防窥模式字符串（仅接受 `"privacy"` / `"black"`，其余回退 `"off"`）。
    #[must_use]
    pub fn normalized_privacy_mode(&self) -> &'static str {
        match self.privacy_mode.as_str() {
            "privacy" => "privacy",
            "black" => "black",
            _ => "off",
        }
    }

    /// 对齐远程桌面「需关注」规则：防窥模式为关闭且未开启断开自动锁屏。
    #[must_use]
    pub fn needs_attention(&self) -> bool {
        self.normalized_privacy_mode() == "off" && !self.lock_on_exit
    }
}

/// 父进程（`rc-ui`）发往 `--dock-proxy` 子进程的控制消息。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ParentToProxyControl {
    /// 握手成功后的初始状态同步。
    SyncInitialState {
        /// 当前会话是否处于观看只读模式。
        watch_only: bool,
        /// 远端音频是否静音。
        audio_muted: bool,
        /// 是否显示调试 HUD。
        debug_hud: bool,
        /// 当前安全状态摘要（防窥模式 / 被控静音 / 断开自动锁屏 / 链路加密 / 本人解锁能力）。
        #[serde(default)]
        security: ProxySecurityState,
    },
    /// 新增或更新单个共享窗口的拓扑规格。
    WindowTopologyItem {
        /// 窗口规格快照。
        spec: ParentToProxyWindowSpec,
    },
    /// 关闭并销毁指定窗口（同时触发 GPU 管线 `Drop` 释放）。
    CloseWindow {
        /// 目标远端窗口 ID。
        window_id: u32,
    },
    /// 置前聚焦全部或指定窗口。
    FocusWindows {
        /// 指定要置前的窗口 ID，`None` 表示聚焦应用主窗。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        window_id: Option<u32>,
    },
    /// 动态切换观看只读模式（开启时子进程立即释放全部已按键鼠并禁发交互）。
    SetWatchOnly {
        /// 是否只读观看模式。
        watch_only: bool,
    },
    /// 更新远端光标形状。
    CursorUpdate {
        /// 光标名称（如 `"arrow"`、`"ibeam"`、`"pointing_hand"`）。
        cursor_kind: String,
    },
    /// 开关调试统计 HUD。
    SetDebugHud {
        /// 是否开启。
        enabled: bool,
    },
    /// 同步音频静音按钮状态。
    SetAudioMuted {
        /// 是否静音。
        muted: bool,
    },
    /// 更新 Dock 图标右上角未读红点角标文案。
    UpdateBadge {
        /// 红点文本（`None` 或空串表示清除）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        badge_label: Option<String>,
    },
    /// 更新合成后的 Dock 应用图标（PNG Base64）。
    UpdateIcon {
        /// 512x512 合成图标 PNG Base64 字符串。
        png_base64: String,
    },
    /// 通知代理进程：远端窗口开始了文件拖出流。
    DragOutStarted {
        /// 文件传输 ID。
        blob_id: u64,
        /// 来源远端窗口 ID。
        window_id: u32,
        /// 文件名。
        filename: String,
        /// 文件总字节数。
        total_bytes: u64,
    },
    /// 更新拖出文件下载进度（驱动非激活 HUD）。
    DragOutProgress {
        /// 文件传输 ID。
        blob_id: u64,
        /// 已接收字节数。
        received_bytes: u64,
        /// 文件总字节数。
        total_bytes: u64,
    },
    /// 拖出文件已完成接收并落盘到主进程临时路径。
    DragOutCompleted {
        /// 文件传输 ID。
        blob_id: u64,
        /// 文件名。
        filename: String,
        /// 已落盘临时文件绝对路径。
        file_path: String,
        /// 文件总字节数。
        total_bytes: u64,
    },
    /// 拖出文件传输失败或被取消。
    DragOutFailed {
        /// 文件传输 ID。
        blob_id: u64,
        /// 失败/取消原因。
        error: String,
    },
    /// 请求向目标 PID 让渡 macOS 14+ 激活权。
    YieldActivation {
        /// 目标进程 PID。
        target_pid: i32,
    },
    /// 通知代理窗口当前底层会话是否处于断线重连态（驱动重连提示横幅/遮罩）。
    SetReconnecting {
        /// 是否处于重连中。
        active: bool,
        /// 当前重试次数。
        attempt: u32,
        /// 最大重试次数。
        max_attempts: u32,
    },
    /// 通知代理窗口被控端主机是否已锁屏（避免误以为画面卡死）。
    SetHostScreenLocked {
        /// 被控端是否锁屏。
        locked: bool,
    },
    /// 同步最新安全状态摘要（防窥模式 / 被控静音 / 断开自动锁屏 / 链路加密 / 本人解锁能力）。
    SetSecurityState {
        /// 最新安全状态快照。
        security: ProxySecurityState,
    },
    /// 命令代理进程立即释放键鼠并优雅退出。
    Terminate,
}

/// 代理进程发回主进程的输入事件 JSON 载荷（与 [`InputEvent`] 无损互转）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "input_kind", rename_all = "snake_case")]
pub enum ProxyInputPayload {
    /// 归一化绝对坐标移动（`0..=65535`）。
    MouseMove {
        /// 归一化 X。
        x: u16,
        /// 归一化 Y。
        y: u16,
    },
    /// 鼠标按键按下/抬起（`0=Left, 1=Right, 2=Middle, 3=X1, 4=X2`）。
    MouseButton {
        /// 按键编号。
        button: u8,
        /// `true` = 按下，`false` = 抬起。
        pressed: bool,
    },
    /// 行级滚轮事件。
    MouseWheel {
        /// 滚动行数增量。
        delta: i16,
        /// 是否水平滚动。
        horizontal: bool,
    },
    /// 触控板像素级连续滚轮事件。
    MouseWheelPixel {
        /// 水平像素增量。
        dx: i16,
        /// 垂直像素增量。
        dy: i16,
    },
    /// Set 1 扫描码键盘事件。
    Key {
        /// Set 1 扫描码（E0 键为 `0xE0xx`）。
        scancode: u16,
        /// `true` = 按下，`false` = 抬起。
        pressed: bool,
        /// 修饰键位掩码（对齐 `rc_input::batch::modifier_bits`）。
        modifiers: u8,
    },
    /// 心跳/同步事件。
    Sync,
}

impl ProxyInputPayload {
    /// 从核心 [`InputEvent`] 构造线载荷。
    #[must_use]
    pub const fn from_input_event(ev: InputEvent) -> Self {
        match ev {
            InputEvent::MouseMove { x, y } => Self::MouseMove { x, y },
            InputEvent::MouseButton { button, pressed } => Self::MouseButton {
                button: button as u8,
                pressed,
            },
            InputEvent::MouseWheel { delta, horizontal } => Self::MouseWheel { delta, horizontal },
            InputEvent::MouseWheelPixel { dx, dy } => Self::MouseWheelPixel { dx, dy },
            InputEvent::Key {
                scancode,
                pressed,
                modifiers,
            } => Self::Key {
                scancode,
                pressed,
                modifiers,
            },
            InputEvent::Sync => Self::Sync,
        }
    }

    /// 还原为核心 [`InputEvent`]；遇到非法鼠标按钮编号时返回 `None`。
    #[must_use]
    pub const fn to_input_event(self) -> Option<InputEvent> {
        match self {
            Self::MouseMove { x, y } => Some(InputEvent::MouseMove { x, y }),
            Self::MouseButton { button, pressed } => {
                let btn = match button {
                    0 => MouseButton::Left,
                    1 => MouseButton::Right,
                    2 => MouseButton::Middle,
                    3 => MouseButton::X1,
                    4 => MouseButton::X2,
                    _ => return None,
                };
                Some(InputEvent::MouseButton {
                    button: btn,
                    pressed,
                })
            }
            Self::MouseWheel { delta, horizontal } => {
                Some(InputEvent::MouseWheel { delta, horizontal })
            }
            Self::MouseWheelPixel { dx, dy } => Some(InputEvent::MouseWheelPixel { dx, dy }),
            Self::Key {
                scancode,
                pressed,
                modifiers,
            } => Some(InputEvent::Key {
                scancode,
                pressed,
                modifiers,
            }),
            Self::Sync => Some(InputEvent::Sync),
        }
    }
}

/// `--dock-proxy` 子进程发往父进程（`rc-ui`）的控制消息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProxyToParentControl {
    /// 首条握手认证消息（校验协议版本、父进程可执行文件 SHA-256 与 256-bit 随机子进程令牌）。
    Hello {
        /// 应用标识键（通常为 `app_id`）。
        app_key: String,
        /// 槽位启动代际号。
        generation: u64,
        /// 子进程自报 PID（服务端以内核 `LOCAL_PEERPID` 为准，忽略自报值）。
        pid: u32,
        /// UDS 协议版本号（须等于 [`IPC_PROTOCOL_VERSION`]）。
        ipc_protocol_version: u32,
        /// 子进程启动时记录的父进程可执行文件 SHA-256 指纹。
        parent_exe_sha256: String,
        /// 父进程经环境变量下发的每子进程 256-bit 随机认证令牌（64 字符十六进制）。
        #[serde(default)]
        auth_token: String,
    },
    /// 转发键鼠输入事件（受 `client_locked` 与 `watch_only` 门禁控制）。
    Input {
        /// 目标远端窗口 ID。
        window_id: u32,
        /// 标准化输入事件载荷。
        event: ProxyInputPayload,
    },
    /// 转发本地 IME 提交的 Unicode 文本（受 `client_locked` 与 `watch_only` 门禁控制）。
    UnicodeText {
        /// 目标远端窗口 ID。
        window_id: u32,
        /// 已提交的 UTF-8 文本。
        text: String,
    },
    /// 请求调整远端窗口逻辑尺寸（受 `client_locked` 与 `watch_only` 门禁控制）。
    ResizeWindow {
        /// 目标远端窗口 ID。
        window_id: u32,
        /// 目标逻辑宽度（点）。
        width: u32,
        /// 目标逻辑高度（点）。
        height: u32,
    },
    /// 请求在被控端聚焦该窗口（受 `client_locked` 与 `watch_only` 门禁控制）。
    FocusWindow {
        /// 目标远端窗口 ID。
        window_id: u32,
    },
    /// 本地代理窗口失去焦点（非写操作，用于即时释放该会话的出站剪贴板焦点门控）。
    BlurWindow {
        /// 失焦的远端窗口 ID。
        window_id: u32,
    },
    /// 请求在被控端安全关闭指定远端窗口（拦截 `Cmd+W` 走此路径；受门禁控制）。
    CloseRemoteWindow {
        /// 目标远端窗口 ID。
        window_id: u32,
    },
    /// 本地用户关闭了代理窗口（通知主进程清理映射或关闭流）。
    WindowClosedByUser {
        /// 被关闭的远端窗口 ID。
        window_id: u32,
    },
    /// 本地向远端窗口拖入一个或多个常规文件（受 `client_locked` 与 `watch_only` 门禁控制）。
    FileDrop {
        /// 目标远端窗口 ID。
        window_id: u32,
        /// 目标窗口逻辑 X 坐标。
        x: i32,
        /// 目标窗口逻辑 Y 坐标。
        y: i32,
        /// 已过滤的本地常规文件绝对路径列表。
        file_paths: Vec<String>,
    },
    /// 取消正在接收的远端拖出文件流。
    CancelIncomingDrop {
        /// 传输 ID。
        blob_id: u64,
    },
    /// 点击悬浮栏静音切换按钮。
    ToggleAudioMute,
    /// `Cmd+V` 粘贴快捷键前触发剪贴板同步刷新。
    BeforePasteShortcut,
    /// 点击 Dock 图标触发 Reopen。
    ReopenRequested,
    /// 请求唤起主控面板。
    OpenMainPanel,
    /// 首个正常窗口已上屏呈现。
    FirstWindowShown {
        /// 窗口 ID。
        window_id: u32,
    },
    /// 通知主进程某窗口流已成功解码 IDR（闭环 `IdrController`）。
    IdrDecoded {
        /// 流 ID。
        stream_id: u8,
        /// 已解码帧序。
        frame_seq: u64,
    },
    /// 请求主进程向被控端补发单窗 IDR。
    RequestIdr {
        /// 流 ID。
        stream_id: u8,
        /// 原因码。
        reason: u8,
    },
    /// 请求将指定代理窗口分离回主控制面板呈现。
    DetachWindow {
        /// 目标远端窗口 ID。
        window_id: u32,
    },
    /// 请求退出对应的远端应用（受 `client_locked` 与 `watch_only` 门禁控制）。
    QuitRemoteApp,
    /// 从代理顶栏安全菜单或系统菜单切换被控端防窥模式（`"off"` | `"privacy"` | `"black"`）。
    SetPrivacyMode {
        /// 目标防窥模式。
        mode: String,
    },
    /// 请求唤起主面板并打开隐私屏保样式配置（内置预设/自定义图片）。
    OpenPrivacyStyleConfig,
    /// 从代理安全菜单切换被控端本机静音运行。
    ToggleHostMute,
    /// 从代理安全菜单切换远控结束后自动锁屏。
    ToggleLockOnExit,
    /// 从代理安全菜单请求立即锁定被控端屏幕。
    LockRemoteScreenNow,
    /// 点击锁屏横幅「输入密码解锁」：唤起主面板聚焦本人密码解锁输入框（密码绝不经过代理 UDS）。
    OpenDesktopUnlock,
    /// 代理进程即将退出。
    WillTerminate,
}

impl ProxyToParentControl {
    /// 判断本控制消息是否属于会被 `client_locked` 或 `watch_only` 强制拦截的交互/写操作（红队 M-P0-3）。
    #[must_use]
    pub const fn is_write_or_interaction(&self) -> bool {
        matches!(
            self,
            Self::Input { .. }
                | Self::UnicodeText { .. }
                | Self::ResizeWindow { .. }
                | Self::FocusWindow { .. }
                | Self::CloseRemoteWindow { .. }
                | Self::WindowClosedByUser { .. }
                | Self::FileDrop { .. }
                | Self::CancelIncomingDrop { .. }
                | Self::BeforePasteShortcut
                | Self::QuitRemoteApp
                | Self::SetPrivacyMode { .. }
                | Self::OpenPrivacyStyleConfig
                | Self::ToggleHostMute
                | Self::ToggleLockOnExit
                | Self::LockRemoteScreenNow
                | Self::OpenDesktopUnlock
        )
    }
}

/// 冷启动阶段（子进程尚未完成 `Hello` 握手前）按应用缓存待发控制帧与视频帧。
///
/// 约束：
/// - 控制帧上限 [`PENDING_CONTROL_CAP`]（256 条）；
/// - 每窗口视频帧上限 [`PENDING_VIDEO_FRAMES_PER_WINDOW`]（64 帧），遇到新 IDR 时自动清空该窗旧帧并解除断链标记；
/// - 非关键帧溢出时绝不保留残缺 GOP，而是清空该窗旧帧并标记 `broken_windows`，后续 P 帧全部静默丢弃直至新 IDR 到达。
#[derive(Debug, Default)]
pub struct PendingBuffer {
    control_frames: Vec<Vec<u8>>,
    video_frames_by_window: HashMap<u32, Vec<Vec<u8>>>,
    broken_windows: HashSet<u32>,
}

/// 冷启动缓冲拆分消费结果：`(控制帧列表, 按窗口 ID 排序的视频帧列表)`。
pub type DrainedPendingFrames = (Vec<Vec<u8>>, Vec<(u32, Vec<Vec<u8>>)>);

/// 冷启动缓冲完整拆分消费结果（含断链窗口集合）：`(控制帧列表, 按窗口 ID 排序的视频帧列表, 断链窗口集合)`。
pub type DrainedPendingWithBroken = (Vec<Vec<u8>>, Vec<(u32, Vec<Vec<u8>>)>, HashSet<u32>);

impl PendingBuffer {
    /// 新建空缓冲。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 推入一条已编码控制帧；达到上限 256 时静默丢弃并返回 `false`。
    pub fn push_control(&mut self, encoded_frame: Vec<u8>) -> bool {
        if self.control_frames.len() >= PENDING_CONTROL_CAP {
            return false;
        }
        self.control_frames.push(encoded_frame);
        true
    }

    /// 延迟编码推入视频帧：仅在确认不处于断链/溢出态时调用 `encode` 闭包，避免对丢弃帧做无效全帧拷贝。
    pub fn push_video_lazy<F>(&mut self, window_id: u32, is_keyframe: bool, encode: F) -> bool
    where
        F: FnOnce() -> Vec<u8>,
    {
        if is_keyframe {
            self.broken_windows.remove(&window_id);
            let entry = self.video_frames_by_window.entry(window_id).or_default();
            entry.clear();
            entry.push(encode());
            return true;
        }
        if self.broken_windows.contains(&window_id) {
            return false;
        }
        let Some(entry) = self.video_frames_by_window.get_mut(&window_id) else {
            self.broken_windows.insert(window_id);
            return false;
        };
        if entry.is_empty() || entry.len() >= PENDING_VIDEO_FRAMES_PER_WINDOW {
            entry.clear();
            self.broken_windows.insert(window_id);
            return false;
        }
        entry.push(encode());
        true
    }

    /// 推入一条已编码视频帧；若为 IDR 则清空该窗历史帧并恢复健康态；
    /// 若非关键帧在首 IDR 到达前到来、处于断链态或超过上限，则清空该窗帧、标记断链并返回 `false`。
    pub fn push_video(
        &mut self,
        window_id: u32,
        is_keyframe: bool,
        encoded_frame: Vec<u8>,
    ) -> bool {
        self.push_video_lazy(window_id, is_keyframe, || encoded_frame)
    }

    /// 显式将指定窗口标记为参考链断裂并清空其已缓冲的残缺 P 帧（如预路由缓冲断链交接时）。
    pub fn mark_window_broken(&mut self, window_id: u32) {
        self.video_frames_by_window.remove(&window_id);
        self.broken_windows.insert(window_id);
    }

    /// 清理指定窗口的缓冲视频帧及断链标记（窗口关闭时调用）。
    pub fn remove_window(&mut self, window_id: u32) {
        self.video_frames_by_window.remove(&window_id);
        self.broken_windows.remove(&window_id);
    }

    /// 查询指定窗口当前是否因溢出处于参考链断裂态。
    #[must_use]
    pub fn is_window_broken(&self, window_id: u32) -> bool {
        self.broken_windows.contains(&window_id)
    }

    /// 当前已缓存的控制帧数量。
    #[must_use]
    pub fn control_len(&self) -> usize {
        self.control_frames.len()
    }

    /// 当前某窗口已缓存的视频帧数量。
    #[must_use]
    pub fn video_len(&self, window_id: u32) -> usize {
        self.video_frames_by_window
            .get(&window_id)
            .map_or(0, Vec::len)
    }

    /// 按「控制帧列表 + 各窗口有序视频帧列表 + 断链窗口集合」完整拆分消费全部缓冲帧。
    #[must_use]
    pub fn drain_parts_with_broken(self) -> DrainedPendingWithBroken {
        let mut windows: Vec<(u32, Vec<Vec<u8>>)> = self
            .video_frames_by_window
            .into_iter()
            .filter(|(wid, frames)| !self.broken_windows.contains(wid) && !frames.is_empty())
            .collect();
        windows.sort_by_key(|(wid, _)| *wid);
        (self.control_frames, windows, self.broken_windows)
    }

    /// 按「控制帧列表 + 各窗口有序视频帧列表」拆分消费全部缓冲帧（保留窗口归属以便分别入队）。
    #[must_use]
    pub fn drain_parts(self) -> DrainedPendingFrames {
        let (controls, windows, _broken) = self.drain_parts_with_broken();
        (controls, windows)
    }

    /// 按「控制帧优先，随后各窗口视频帧」顺序消费全部缓冲帧。
    #[must_use]
    pub fn drain_all(self) -> Vec<Vec<u8>> {
        let (controls, windows) = self.drain_parts();
        let video_count: usize = windows.iter().map(|(_, v)| v.len()).sum();
        let mut out = Vec::with_capacity(controls.len() + video_count);
        out.extend(controls);
        for (_, frames) in windows {
            out.extend(frames);
        }
        out
    }
}
