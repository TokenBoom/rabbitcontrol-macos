use tauri::{AppHandle, Manager};

use crate::commands;
use crate::state::AppState;

/// 主窗口关闭按钮点击时的上下文输入（纯数据，便于跨平台确定性单元测试）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MainWindowCloseContext {
    /// 是否运行在 macOS 平台。
    pub is_macos: bool,
    /// 应用是否已进入完全退出流程（`quitting == true`）。
    pub is_quitting: bool,
    /// 是否处于系统服务代理模式（顶部菜单栏由后台 `rc-host-agent` 持有）。
    pub is_service_proxy: bool,
    /// 用户偏好「关闭窗口时隐藏到菜单栏」（独立模式下生效）。
    pub close_to_tray: bool,
    /// 当前是否仍有活跃出站远控会话或可见辅助子窗口（`session` / `terminal` / `transfer` / `portmap` / `settings`）。
    pub has_active_session_or_tools: bool,
}

/// 点击主窗口关闭按钮时的动作决策。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MainWindowCloseAction {
    /// 正常放行关闭（非 macOS、正在退出、或独立模式下未开启隐藏到托盘）。
    NormalClose,
    /// 隐藏主窗口并将前台应用切换为 `ActivationPolicy::Accessory`（仅保留顶部菜单栏图标，隐藏 Dock 图标）。
    HideAndAccessory,
    /// 仅隐藏主窗口并保持 `ActivationPolicy::Regular`（仍有活跃远控/工具窗口，待最后一个子窗口销毁时再收口）。
    HideOnlyKeepDock,
    /// 代理模式下无活跃会话/工具窗口：直接优雅退出前台 GUI 进程（不写 `manual-stop`、不停后台服务）。
    QuitForeground,
}

/// 纯逻辑决策：计算主窗口 `WindowEvent::CloseRequested` 应执行的动作。
pub(crate) fn decide_main_window_close_action(
    ctx: MainWindowCloseContext,
) -> MainWindowCloseAction {
    if !ctx.is_macos || ctx.is_quitting {
        return MainWindowCloseAction::NormalClose;
    }
    if ctx.is_service_proxy {
        if ctx.has_active_session_or_tools {
            MainWindowCloseAction::HideOnlyKeepDock
        } else {
            MainWindowCloseAction::QuitForeground
        }
    } else if ctx.has_active_session_or_tools {
        // 独立模式下只要仍有活跃远控会话、辅助子窗口或单应用 Dock 代理运行，关闭主窗仅隐藏主窗保 Dock，
        // 防止 `close_to_tray=false` 时销毁最后一个 WebView 触发 `ExitRequested` 误杀代理窗。
        MainWindowCloseAction::HideOnlyKeepDock
    } else if !ctx.close_to_tray {
        MainWindowCloseAction::NormalClose
    } else {
        MainWindowCloseAction::HideAndAccessory
    }
}

/// 纯逻辑决策：当 Tauri 触发 `RunEvent::ExitRequested` 时，是否因仍有活跃单应用代理而阻止进程隐式退出。
#[must_use]
pub(crate) fn should_prevent_exit_for_active_proxies(
    code: Option<i32>,
    is_quitting: bool,
    has_active_proxies: bool,
) -> bool {
    code.is_none() && !is_quitting && has_active_proxies
}

/// 辅助子窗口（`session` / `terminal` / `transfer` / `portmap` / `settings`）销毁后的收口上下文。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ChildWindowDestroyedContext {
    /// 是否运行在 macOS 平台。
    pub is_macos: bool,
    /// 应用是否已进入完全退出流程。
    pub is_quitting: bool,
    /// 是否处于系统服务代理模式。
    pub is_service_proxy: bool,
    /// 用户偏好「关闭窗口时隐藏到菜单栏」。
    pub close_to_tray: bool,
    /// 主窗口当前是否处于隐藏到托盘/菜单栏状态。
    pub main_hidden_to_tray: bool,
    /// 除刚销毁窗口外，是否还有其他辅助子窗口（`session` / `terminal` / `transfer` / `portmap` / `settings`）或活跃出站远控会话存在。
    pub has_other_session_or_tool_windows: bool,
}

/// 远控/工具子窗口销毁后的 Dock / 前台收口动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChildWindowDestroyedAction {
    /// 保持现状（仍有其他子窗口、主窗口未隐藏、或未开启隐藏到托盘）。
    NoOp,
    /// 独立模式最后一个子窗口销毁且主窗口仍隐藏：切回 `ActivationPolicy::Accessory` 隐藏 Dock 图标。
    SwitchToAccessory,
    /// 代理模式最后一个子窗口销毁且主窗口仍隐藏：优雅退出前台 GUI 进程（保留后台菜单栏图标）。
    QuitForeground,
}

/// 纯逻辑决策：当远控或工具子窗口销毁时，判断是否需要收口 Dock 图标或退出前台进程。
pub(crate) fn decide_child_window_destroyed_action(
    ctx: ChildWindowDestroyedContext,
) -> ChildWindowDestroyedAction {
    if !ctx.is_macos
        || ctx.is_quitting
        || !ctx.main_hidden_to_tray
        || ctx.has_other_session_or_tool_windows
    {
        return ChildWindowDestroyedAction::NoOp;
    }
    if ctx.is_service_proxy || !ctx.close_to_tray {
        // 代理模式或独立模式（未开启最小化到托盘且主窗曾因活跃代理/工具而被暂隐）在最后一个子窗/代理关闭后退出前台，
        // 杜绝无可见窗口的隐身前台进程永久滞留（LIFE-P1-1）。
        ChildWindowDestroyedAction::QuitForeground
    } else {
        ChildWindowDestroyedAction::SwitchToAccessory
    }
}

/// macOS `RunEvent::Reopen` 事件的上下文输入。
#[cfg(any(target_os = "macos", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ReopenContext {
    /// 系统报告当前是否存在可见窗口。
    pub has_visible_windows: bool,
    /// `"main"` 主窗口实例是否存在。
    pub main_exists: bool,
    /// `"main"` 主窗口当前是否可见。
    pub main_visible: bool,
    /// `"main"` 主窗口当前是否最小化。
    pub main_minimized: bool,
    /// `"main"` 主窗口是否处于隐藏到托盘/菜单栏状态。
    pub main_hidden_to_tray: bool,
}

/// macOS `RunEvent::Reopen` 动作决策。
#[cfg(any(target_os = "macos", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReopenAction {
    /// 无需切回主窗口（主窗口本就可见且未最小化/隐藏）。
    NoOp,
    /// 恢复 `ActivationPolicy::Regular` 并显示前置主窗口。
    ShowAndFocusMainRegular,
}

/// 纯逻辑决策：判断是否应在 `RunEvent::Reopen` 时恢复并前置主窗口。
#[cfg(any(target_os = "macos", test))]
pub(crate) fn decide_reopen_action(ctx: ReopenContext) -> ReopenAction {
    let main_needs_restore =
        ctx.main_exists && (!ctx.main_visible || ctx.main_minimized || ctx.main_hidden_to_tray);
    if !ctx.has_visible_windows || main_needs_restore {
        ReopenAction::ShowAndFocusMainRegular
    } else {
        ReopenAction::NoOp
    }
}

/// 当辅助子窗口（`session` / `terminal` / `transfer` / `portmap` / `settings`）销毁后，
/// 若主窗口仍处于隐藏态且已无任何剩余子窗口或活跃远控会话，按当前模式执行 Dock / 前台进程收口。
pub(crate) fn finalize_after_child_window_destroyed(ah: &AppHandle, destroyed_label: &str) {
    let st = ah.state::<AppState>();
    let close_to_tray = st
        .prefs
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .close_to_tray;
    let main_win = ah.get_webview_window("main");
    let main_exists = main_win.is_some();
    let main_visible = main_win.is_some_and(|w| w.is_visible().unwrap_or(false));
    let main_hidden_to_tray = main_exists && st.is_main_hidden_to_tray() && !main_visible;
    let action = decide_child_window_destroyed_action(ChildWindowDestroyedContext {
        is_macos: cfg!(target_os = "macos"),
        is_quitting: st.is_quitting(),
        is_service_proxy: st.is_service_proxy(),
        close_to_tray,
        main_hidden_to_tray,
        has_other_session_or_tool_windows: commands::has_other_auxiliary_windows(
            ah,
            destroyed_label,
        ) || st.has_outbound_session_activity(),
    });
    match action {
        ChildWindowDestroyedAction::NoOp => {}
        ChildWindowDestroyedAction::SwitchToAccessory => {
            #[cfg(target_os = "macos")]
            {
                let _ = ah.set_activation_policy(tauri::ActivationPolicy::Accessory);
            }
        }
        ChildWindowDestroyedAction::QuitForeground => {
            st.mark_quitting();
            commands::stop_gui_ipc(&st);
            ah.exit(0);
        }
    }
}
