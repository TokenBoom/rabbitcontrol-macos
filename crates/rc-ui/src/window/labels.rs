//! 动态多会话窗口标签解析、IPC 会话权威归属校验与窗口集合查询辅助。
//!
//! 职责边界：
//! - 将旧版静态单标签（`"session"` / `"terminal"` / `"transfer"` / `"portmap"`）升级为
//!   强类型 [`WindowLabel`]（`session-{sid}` / `terminal-{sid}` / `transfer-{sid}` / `portmap-{sid}`）；
//! - 严格区分「同一 `sid` 的关联窗口存活」（决定单路会话降级无头或断连）与
//!   「全局辅助窗口存活」（决定 Dock 图标 / 前台收口 / 单实例忙碌）；
//! - 提供 `resolve_command_session_id`：会话绑定窗以其窗口标签 `sid` 为权威值，防跨窗越权/串台。

use tauri::{AppHandle, Manager, WebviewWindow};

use crate::state::AppState;

/// 会话级窗口默认与最小逻辑尺寸（与 `window/mod.rs` 对齐）。
pub(crate) const SESSION_DEFAULT_W: f64 = 1160.0;
pub(crate) const SESSION_DEFAULT_H: f64 = 760.0;
pub(crate) const SESSION_MIN_W: f64 = 640.0;
pub(crate) const SESSION_MIN_H: f64 = 440.0;

/// 强类型多会话窗口标签。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum WindowLabel {
    /// 主窗口 `"main"`。
    Main,
    /// W1 设置窗口 `"settings"`（全局唯一）。
    Settings,
    /// S1 远控桌面会话窗口 `"session-{sid}"`。
    Session(u64),
    /// W2 文件传输窗口 `"transfer-{sid}"`。
    Transfer(u64),
    /// W3 远程终端窗口 `"terminal-{sid}"`。
    Terminal(u64),
    /// W4 端口映射窗口 `"portmap-{sid}"`。
    PortMap(u64),
}

impl WindowLabel {
    /// 解析 Tauri 窗口 label 字符串；无法识别的标签返回 `None`。
    pub(crate) fn parse(label: &str) -> Option<Self> {
        if label == "main" {
            return Some(Self::Main);
        }
        if label == "settings" {
            return Some(Self::Settings);
        }
        if let Some(rest) = label.strip_prefix("session-") {
            return parse_nonzero_sid(rest).map(Self::Session);
        }
        if let Some(rest) = label.strip_prefix("transfer-") {
            return parse_nonzero_sid(rest).map(Self::Transfer);
        }
        if let Some(rest) = label.strip_prefix("terminal-") {
            return parse_nonzero_sid(rest).map(Self::Terminal);
        }
        if let Some(rest) = label.strip_prefix("portmap-") {
            return parse_nonzero_sid(rest).map(Self::PortMap);
        }
        None
    }

    /// 序列化为 Tauri 窗口 label 字符串。
    pub(crate) fn to_label_string(self) -> String {
        match self {
            Self::Main => "main".to_string(),
            Self::Settings => "settings".to_string(),
            Self::Session(sid) => format!("session-{sid}"),
            Self::Transfer(sid) => format!("transfer-{sid}"),
            Self::Terminal(sid) => format!("terminal-{sid}"),
            Self::PortMap(sid) => format!("portmap-{sid}"),
        }
    }

    /// 若该窗口绑定特定远控会话，返回其 `sid`；`"main"` 与 `"settings"` 返回 `None`。
    pub(crate) const fn sid(self) -> Option<u64> {
        match self {
            Self::Main | Self::Settings => None,
            Self::Session(sid) | Self::Transfer(sid) | Self::Terminal(sid) | Self::PortMap(sid) => {
                Some(sid)
            }
        }
    }

    /// 是否属于远控会话或其附属工具窗口（S1 / W2 / W3 / W4）。
    pub(crate) const fn is_session_or_tool(self) -> bool {
        self.sid().is_some()
    }

    /// 是否属于前台辅助子窗口（W1 / S1 / W2 / W3 / W4，排除主窗口 `"main"`）。
    pub(crate) const fn is_auxiliary(self) -> bool {
        !matches!(self, Self::Main)
    }

    /// 构造页面相对 URL（会话与工具窗口统一透传 `?sid={sid}`）。
    pub(crate) fn url(self, watch_only: bool) -> String {
        match self {
            Self::Main => "index.html".to_string(),
            Self::Settings => "settings.html".to_string(),
            Self::Session(sid) => {
                if watch_only {
                    format!("session.html?sid={sid}&watch=1")
                } else {
                    format!("session.html?sid={sid}")
                }
            }
            Self::Transfer(sid) => format!("transfer.html?sid={sid}"),
            Self::Terminal(sid) => format!("terminal.html?sid={sid}"),
            Self::PortMap(sid) => format!("portmap.html?sid={sid}"),
        }
    }

    /// 格式化窗口标题（带设备名便于 macOS 多窗切换一眼区分）。
    pub(crate) fn format_title(self, device_name: &str) -> String {
        let trimmed = device_name.trim();
        match self {
            Self::Main => "RabbitControl".to_string(),
            Self::Settings => "设置".to_string(),
            Self::Session(_) => {
                if trimmed.is_empty() {
                    "远程桌面".to_string()
                } else {
                    format!("{trimmed} — 显示屏1")
                }
            }
            Self::Transfer(_) => {
                if trimmed.is_empty() {
                    "文件传输".to_string()
                } else {
                    format!("文件传输 · {trimmed}")
                }
            }
            Self::Terminal(_) => {
                if trimmed.is_empty() {
                    "终端远控".to_string()
                } else {
                    format!("终端远控 · {trimmed}")
                }
            }
            Self::PortMap(_) => {
                if trimmed.is_empty() {
                    "端口映射".to_string()
                } else {
                    format!("端口映射 · {trimmed}")
                }
            }
        }
    }

    /// 窗口默认尺寸、最小尺寸与是否允许缩放。
    pub(crate) const fn geometry(self) -> (f64, f64, f64, f64, bool) {
        match self {
            Self::Main => (1000.0, 660.0, 820.0, 540.0, true),
            Self::Settings => (660.0, 640.0, 660.0, 640.0, false),
            Self::Transfer(_) => (1400.0, 860.0, 1120.0, 720.0, true),
            Self::Terminal(_) => (960.0, 640.0, 680.0, 460.0, true),
            Self::PortMap(_) => (1280.0, 780.0, 960.0, 600.0, true),
            Self::Session(_) => (
                SESSION_DEFAULT_W,
                SESSION_DEFAULT_H,
                SESSION_MIN_W,
                SESSION_MIN_H,
                true,
            ),
        }
    }

    /// 是否需要透明 WebView（仅 S1 会话窗需透出底层零拷贝 `CAMetalLayer`）。
    pub(crate) const fn is_transparent(self) -> bool {
        matches!(self, Self::Session(_))
    }
}

#[inline]
fn parse_nonzero_sid(raw: &str) -> Option<u64> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    raw.parse::<u64>().ok().filter(|&v| v > 0)
}

/// 从调用窗口 label 与显式传入的 `explicit_sid` 权威解析目标会话 ID：
/// - 若调用方是会话绑定窗（`session-{w_sid}` / `terminal-{w_sid}` / `transfer-{w_sid}` / `portmap-{w_sid}`）：
///   `w_sid` 为权威值；若同时传入不匹配的 `explicit_sid`，直接 fail-closed 报错拒绝（防跨窗越权/串台）；
/// - 若调用方是 `"main"`：必须显式传入非零 `explicit_sid`（若为 `None` 且当前恰有唯一活跃会话，仅在显式允许兜底的只读场景外一律拒绝盲猜）。
pub(crate) fn resolve_command_session_id_from_label(
    window_label: &str,
    explicit_sid: Option<u64>,
) -> Result<u64, String> {
    if let Some(parsed) = WindowLabel::parse(window_label) {
        if let Some(w_sid) = parsed.sid() {
            if let Some(arg_sid) = explicit_sid {
                if arg_sid != 0 && arg_sid != w_sid {
                    return Err(format!(
                        "会话归属校验失败：窗口 {window_label} 禁止操作其他会话 {arg_sid}"
                    ));
                }
            }
            return Ok(w_sid);
        }
    }
    match explicit_sid {
        Some(sid) if sid > 0 => Ok(sid),
        _ => Err("缺少目标会话标识 sessionId".to_string()),
    }
}

/// 从 Tauri `WebviewWindow` 与可选 `explicit_sid` 权威解析目标 `sid`。
pub(crate) fn resolve_command_session_id(
    window: &WebviewWindow,
    explicit_sid: Option<u64>,
) -> Result<u64, String> {
    resolve_command_session_id_from_label(window.label(), explicit_sid)
}

/// 无堆分配从 S1 窗口 label 解析 `sid`（专供 `send_input_event` 120Hz+ 高频快路径使用）。
#[inline]
pub(crate) fn parse_session_window_sid_fast(label: &str) -> Option<u64> {
    let rest = label.strip_prefix("session-")?;
    parse_nonzero_sid(rest)
}

/// 判断指定 `sid` 除 `excluding_label` 外是否仍有其他关联窗口（S1/W2/W3/W4）或属于该 `sid` 的活跃单应用代理。
pub(crate) fn has_other_windows_for_session(
    app: &AppHandle,
    state: &AppState,
    sid: u64,
    excluding_label: &str,
) -> bool {
    let has_win = app.webview_windows().keys().any(|label| {
        label != excluding_label
            && WindowLabel::parse(label).is_some_and(|wl| wl.sid() == Some(sid))
    });
    if has_win {
        return true;
    }
    state.dock_proxies.has_active_proxies_for_session(sid)
}

/// 判断全局是否存在任意 S1 会话窗、W2/W3/W4 工具窗或活跃单应用代理（供单实例忙碌与自更新门控使用）。
pub(crate) fn has_any_session_or_tool_window(app: &AppHandle, state: &AppState) -> bool {
    let has_win = app
        .webview_windows()
        .keys()
        .any(|label| WindowLabel::parse(label).is_some_and(WindowLabel::is_session_or_tool));
    has_win || state.dock_proxies.has_active_proxies()
}

/// 判断除 `excluding_label` 外全局是否仍有任意辅助子窗口（W1/S1/W2/W3/W4）或活跃单应用代理。
pub(crate) fn has_other_auxiliary_windows(
    app: &AppHandle,
    state: &AppState,
    excluding_label: &str,
) -> bool {
    let has_win = app.webview_windows().keys().any(|label| {
        label != excluding_label && WindowLabel::parse(label).is_some_and(WindowLabel::is_auxiliary)
    });
    has_win || state.dock_proxies.has_active_proxies()
}

/// 判断全局是否仍有任意辅助子窗口（W1/S1/W2/W3/W4）或活跃单应用代理。
pub(crate) fn has_any_auxiliary_window(app: &AppHandle, state: &AppState) -> bool {
    has_other_auxiliary_windows(app, state, "")
}

/// 在主线程关闭属于指定 `sid` 的全部会话/工具子窗口。
pub(crate) fn close_windows_for_session(app: &AppHandle, sid: u64) {
    let app_main = app.clone();
    let _ = app.run_on_main_thread(move || {
        let targets: Vec<WebviewWindow> = app_main
            .webview_windows()
            .into_iter()
            .filter(|(label, _)| WindowLabel::parse(label).is_some_and(|wl| wl.sid() == Some(sid)))
            .map(|(_, win)| win)
            .collect();
        for win in targets {
            let _ = win.destroy();
        }
    });
}

/// 在主线程关闭全部动态 S1/W2/W3/W4 远控及工具子窗口（保留 W1 设置窗口，用于登出、切服等场景，P0-2）。
pub(crate) fn close_all_session_and_tool_windows(app: &AppHandle) {
    let app_main = app.clone();
    let _ = app.run_on_main_thread(move || {
        let targets: Vec<WebviewWindow> = app_main
            .webview_windows()
            .into_iter()
            .filter(|(label, _)| {
                WindowLabel::parse(label).is_some_and(WindowLabel::is_session_or_tool)
            })
            .map(|(_, win)| win)
            .collect();
        for win in targets {
            let _ = win.destroy();
        }
    });
}

/// 在主线程关闭全部动态子窗口（含 W1 设置、全部 S1/W2/W3/W4，用于客户端安全锁定与退出清理，P0-2）。
pub(crate) fn close_all_child_windows(app: &AppHandle) {
    let app_main = app.clone();
    let _ = app.run_on_main_thread(move || {
        let targets: Vec<WebviewWindow> = app_main
            .webview_windows()
            .into_iter()
            .filter(|(label, _)| WindowLabel::parse(label).is_some_and(WindowLabel::is_auxiliary))
            .map(|(_, win)| win)
            .collect();
        for win in targets {
            let _ = win.destroy();
        }
    });
}

/// 枚举当前所有已打开的 S1 会话窗口及其 `(sid, WebviewWindow)`。
pub(crate) fn open_session_windows(app: &AppHandle) -> Vec<(u64, WebviewWindow)> {
    app.webview_windows()
        .into_iter()
        .filter_map(|(label, win)| match WindowLabel::parse(&label) {
            Some(WindowLabel::Session(sid)) => Some((sid, win)),
            _ => None,
        })
        .collect()
}
